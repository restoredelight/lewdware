//! How long edits take on a large pack, to check that the gpui port can apply them synchronously
//! on the UI thread (`design/editor-model.md`, section 1).
//!
//! Ignored by default: it's a measurement, not a check. Run with
//! `cargo test -p pack-editor-core --release timing -- --ignored --nocapture`.
//!
//! The first few times (the pool round trip, a bare write, reads) go through `spawn_blocking` and
//! a pool checkout, as imports and saves do; the edits go through a `Session`, as the editor's do.

use std::time::{Duration, Instant};

use rusqlite::Transaction;
use shared::behaviour::editor as behaviour_editor;

use super::*;

const MEDIA: u64 = 10_000;
const TAGS: u64 = 100;
const TAGS_PER_FILE: u64 = 3;
const RUNS: usize = 5;

async fn large_pack(dir: &Path) -> Arc<MediaPack> {
    let pack = new_test_pack(&dir.join("big.lwpack"), dir, "Big").await;
    pack.db_execute(|mut conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for tag in 0..TAGS {
            tx.execute(
                "INSERT INTO tags (name) VALUES (?)",
                params![format!("tag-{tag}")],
            )?;
        }
        for media in 0..MEDIA {
            // One byte each, back to back after the header (set below).
            let id: u64 = tx.query_row(
                "INSERT INTO media (file_name, file_type, width, height, transparent, hash,
                                    \"offset\", length)
                 VALUES (?, 'image', 640, 480, 0, ?, ?, 1) RETURNING id",
                params![
                    format!("file-{media}"),
                    blake3::hash(&media.to_le_bytes()).as_bytes(),
                    64 + media,
                ],
                |row| row.get(0),
            )?;
            for k in 0..TAGS_PER_FILE {
                tx.execute(
                    "INSERT INTO media_tags (media_id, tag_id) VALUES (?, ?)",
                    params![id, (media * 7 + k * 13) % TAGS + 1],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();
    let end = 64 + MEDIA;
    fs::OpenOptions::new()
        .write(true)
        .open(pack.path().unwrap())
        .unwrap()
        .set_len(end)
        .unwrap();
    *pack.file.tail.lock().await = end;

    let mut session = pack.session();
    session
        .edit(BehaviourAction::new("Enable", |tx: &Transaction<'_>| {
            behaviour_editor::set_timeline_enabled(tx, true)
        }))
        .unwrap();
    for n in 0..8 {
        session
            .edit(BehaviourAction::new(
                "Add stage",
                move |tx: &Transaction<'_>| {
                    behaviour_editor::add_stage(tx, None, None, &format!("Stage {n}")).map(|_| ())
                },
            ))
            .unwrap();
    }
    drop(session);
    pack
}

fn report(name: &str, mut times: Vec<Duration>) {
    times.sort();
    let median = times[times.len() / 2];
    let worst = *times.last().unwrap();
    println!("{name:<40} median {median:>10.2?}   worst {worst:>10.2?}");
}

async fn time<F, Fut>(name: &str, mut run: F)
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut times = Vec::new();
    for i in 0..RUNS {
        let start = Instant::now();
        run(i).await;
        times.push(start.elapsed());
    }
    report(name, times);
}

#[test]
#[ignore]
fn timing() {
    smol::block_on(async {
        // `TIMING_DIR` puts the pack on a real disk; /tmp is often tmpfs, where fsync costs nothing.
        let dir = match std::env::var_os("TIMING_DIR") {
            Some(base) => tempfile::tempdir_in(base).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let start = Instant::now();
        let pack = large_pack(dir.path()).await;
        println!(
            "{MEDIA} files, {TAGS} tags, {} tag links, built in {:.1?}\n",
            MEDIA * TAGS_PER_FILE,
            start.elapsed()
        );
        let stage = behaviour_editor::stages(&pack.db_pool.get().unwrap()).unwrap()[3]
            .id
            .clone();
        let all: Vec<u64> = (1..=MEDIA).collect();

        time("pool round trip (no SQL)", |_| {
            let pack = &pack;
            async move {
                pack.db_execute(|_| Ok(())).await.unwrap();
            }
        })
        .await;

        time("empty write transaction", |_| {
            let pack = &pack;
            async move {
                pack.db_execute(|mut conn| {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    tx.execute("UPDATE editor_state SET singleton = singleton WHERE 0", [])?;
                    tx.commit()?;
                    Ok(())
                })
                .await
                .unwrap();
            }
        })
        .await;

        time("one-row write, no history", |i| {
            let pack = &pack;
            async move {
                pack.db_execute(move |conn| {
                    conn.execute(
                        "UPDATE media SET source_url = ? WHERE id = 1",
                        params![format!("u{i}")],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
            }
        })
        .await;

        time("history status", |_| {
            let pack = &pack;
            async move {
                pack.history_status().await.unwrap();
            }
        })
        .await;

        time("read timeline", |_| {
            let pack = &pack;
            async move {
                pack.behaviour_query(behaviour_editor::timeline)
                    .await
                    .unwrap();
            }
        })
        .await;

        time("list all files", |_| {
            let pack = &pack;
            async move {
                pack.get_files().await.unwrap();
            }
        })
        .await;

        // Edits, through `Session`: a changeset observer, and a re-read of the files an edit touched
        // into its index.
        let mut session = crate::session::Session::open(pack.clone()).unwrap();
        let sync_time = |name: &str, run: &mut dyn FnMut(usize)| {
            let mut times = Vec::new();
            for i in 0..RUNS {
                let start = Instant::now();
                run(i);
                times.push(start.elapsed());
            }
            report(name, times);
        };
        sync_time("session: open (index every file)", &mut |_| {
            crate::session::Session::open(pack.clone()).unwrap();
        });
        sync_time("session: set timeline label", &mut |i| {
            session
                .edit(BehaviourAction::new(
                    "Rename",
                    move |tx: &Transaction<'_>| {
                        behaviour_editor::set_timeline_label(tx, Some(&format!("Run {i}")))
                    },
                ))
                .unwrap();
        });
        sync_time("session: add stage", &mut |i| {
            session
                .edit(BehaviourAction::new("Add", move |tx: &Transaction<'_>| {
                    behaviour_editor::add_stage(tx, None, None, &format!("Extra {i}")).map(|_| ())
                }))
                .unwrap();
        });
        sync_time("session: set stage label", &mut |i| {
            let stage = stage.clone();
            session
                .edit(BehaviourAction::new(
                    "Rename",
                    move |tx: &Transaction<'_>| {
                        behaviour_editor::set_stage_label(tx, &stage, &format!("Session {i}"))
                    },
                ))
                .unwrap();
        });
        sync_time("session: tag one file", &mut |i| {
            session
                .add_tag_to_files(&[2], &format!("session-{i}"))
                .unwrap();
        });
        sync_time("session: rename a tag on ~300 files", &mut |i| {
            let from = if i == 0 {
                "tag-2".to_string()
            } else {
                format!("s-renamed-{}", i - 1)
            };
            session
                .rename_tag(&from, &format!("s-renamed-{i}"))
                .unwrap();
        });
        sync_time("session: undo + redo (one-file tag)", &mut |_| {
            session.undo().unwrap();
            session.redo().unwrap();
        });
        sync_time("session: tag every file (bulk)", &mut |i| {
            session
                .add_tag_to_files(&all, &format!("s-bulk-{i}"))
                .unwrap();
        });
    })
}

/// What a save costs on a 10,000-file pack with real-sized thumbnails (in the pack), with the
/// phases logged (`design/pack-storage.md`, "Later: autosave"). Run with
/// `TIMING_DIR=~/.cache cargo test -p pack-editor-core --release save_timing -- --ignored --nocapture`.
#[test]
#[ignore]
fn save_timing() {
    smol::block_on(async {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .try_init();
        let dir = match std::env::var_os("TIMING_DIR") {
            Some(base) => tempfile::tempdir_in(base).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let pack = large_pack(dir.path()).await;
        // Thumbnails of the size the Feetware pack's average (~1.7 KB), each after its file's byte,
        // as an import lays them out. They're in the pack, not the index, so their content doesn't
        // matter here: only that the index records them.
        const THUMBNAIL: u64 = 1700;
        pack.db_execute(|mut conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE media SET \"offset\" = 64 + (id - 1) * (1 + ?1), thumbnail_length = ?1",
                params![THUMBNAIL],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
        let end = 64 + MEDIA * (1 + THUMBNAIL);
        fs::OpenOptions::new()
            .write(true)
            .open(pack.path().unwrap())
            .unwrap()
            .set_len(end)
            .unwrap();
        *pack.file.tail.lock().await = end;
        pack.mark_unsaved();
        let start = Instant::now();
        pack.save().await.unwrap();
        println!("first save {:.1?}", start.elapsed());

        let mut times = Vec::new();
        for i in 0..RUNS {
            pack.db_execute(move |conn| {
                conn.execute(
                    "UPDATE media SET source_url = ? WHERE id = 1",
                    params![format!("u{i}")],
                )?;
                Ok(())
            })
            .await
            .unwrap();
            pack.mark_unsaved();
            let start = Instant::now();
            pack.save().await.unwrap();
            times.push(start.elapsed());
        }
        report("save after a one-row edit", times);
        let header = pack.file.header().clone();
        println!(
            "index {:.1} MB, pack {:.1} MB",
            header.index_length as f64 / 1e6,
            std::fs::metadata(pack.path.as_ref().unwrap())
                .unwrap()
                .len() as f64
                / 1e6
        );

        // The same pack edited without the editor, as `lw pack` will (`design/lw-pack.md`, 11c).
        let path = pack.path().unwrap().to_path_buf();
        pack.close().await;
        drop(pack);
        let (mut opens, mut edits, mut commits) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..RUNS {
            let start = Instant::now();
            let edit = crate::pack::PackEdit::open(&path, dir.path(), Default::default()).unwrap();
            opens.push(start.elapsed());
            let start = Instant::now();
            ops::add_tag_to_files(&edit.store(), &[1], &format!("lw-{i}")).unwrap();
            edits.push(start.elapsed());
            let start = Instant::now();
            edit.commit().await.unwrap();
            commits.push(start.elapsed());
        }
        report("lw: open", opens);
        report("lw: tag one file", edits);
        report("lw: commit", commits);
    })
}
