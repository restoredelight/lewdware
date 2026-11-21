//! The save pipeline: committing the working copy, compaction, and recovery.

use std::sync::{Condvar, Mutex};

use shared::pack::{read_index, Metadata, HEADER_SIZE};
use tempfile::tempdir;

use super::*;
use shared::encode::EncodedFile;
use std::{
    io::{Seek, SeekFrom, Write},
    time::Duration,
};

#[test]
fn draft_lock_blocks_concurrent_recovery_and_normal_close_preserves_the_draft() {
    smol::block_on(async {
        let data = tempdir().unwrap();
        let pack = Arc::new(
            MediaPack::new_unsaved(data.path(), "Locked draft", None)
                .await
                .unwrap(),
        );
        let id = pack.draft_id().unwrap();
        let dir = pack.dir().to_path_buf();
        let lock_path = draft_lock_path(data.path(), id);

        assert!(lock_path.is_file());
        assert!(!dir.join(".lock").exists());

        assert!(MediaPack::recover_unsaved(data.path(), id).await.is_err());
        assert!(MediaPack::remove_recoverable_draft(data.path(), id).is_err());
        assert!(dir.join("index.db").is_file());

        pack.close().await;
        drop(pack);
        assert!(dir.join("index.db").is_file());
        assert!(!lock_path.exists());

        let recovered = Arc::new(MediaPack::recover_unsaved(data.path(), id).await.unwrap());
        assert!(lock_path.is_file());
        recovered.close_and_discard().await;
        drop(recovered);
        assert!(!dir.exists());
        assert!(!lock_path.exists());
    })
}

#[test]
fn an_untitled_draft_is_titled_after_its_file_at_the_first_save() {
    smol::block_on(async {
        let output = tempdir().unwrap();
        let data = tempdir().unwrap();
        let pack = Arc::new(
            MediaPack::new_unsaved(data.path(), UNTITLED_TITLE, None)
                .await
                .unwrap(),
        );
        let id = pack.draft_id().unwrap();
        assert!(pack.path().is_none());
        assert!(pack.dir().ends_with(id.to_string()));
        assert_eq!(pack.name(), None);

        let destination = output.path().join("first-save.lwpack");
        let opened = pack
            .save_as(&destination, |_, _| {})
            .await
            .unwrap()
            .unwrap();
        assert_eq!(opened.draft_id(), None);
        assert_eq!(opened.title(), "first-save");
        let name = opened.name().expect("named at the first save");
        assert!(name.as_str().starts_with("first-save-"), "{name}");
        assert_eq!(opened.path(), Some(destination.as_path()));
        assert!(destination.is_file());
    })
}

#[test]
fn destinationless_pack_can_be_recovered_from_its_working_directory() {
    smol::block_on(async {
        let data = tempdir().unwrap();
        let pack = Arc::new(
            MediaPack::new_unsaved(data.path(), "Crash draft", None)
                .await
                .unwrap(),
        );
        let id = pack.draft_id().unwrap();
        pack.close().await;
        drop(pack);

        let recovered = Arc::new(MediaPack::recover_unsaved(data.path(), id).await.unwrap());
        assert_eq!(recovered.title(), "Crash draft");
        assert_eq!(recovered.draft_id().unwrap(), id);
        assert!(recovered.path().is_none());
        assert!(!recovered.is_saved());
    })
}

#[test]
fn save_and_reopen_preserves_metadata() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "My Pack").await;
        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);

        let pack2 = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        assert_eq!(pack2.title(), "My Pack");
        assert!(pack2.is_saved());
    })
}

#[test]
fn granular_metadata_edits_are_independent_undo_entries() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("metadata-fields.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Original").await;

        pack.session()
            .set_metadata(MetadataField::Title("Renamed".into()))
            .unwrap();
        pack.session()
            .set_metadata(MetadataField::Creator(Some("Creator".into())))
            .unwrap();
        assert_eq!(pack.metadata().title, "Renamed");
        assert_eq!(pack.metadata().creator.as_deref(), Some("Creator"));

        pack.session().undo().unwrap();
        assert_eq!(pack.metadata().title, "Renamed");
        assert_eq!(pack.metadata().creator, None);

        pack.session().undo().unwrap();
        assert_eq!(pack.metadata().title, "Original");
    })
}

/// Starts `pack`'s next save on a task of its own and returns once it has exported its index.
/// The save waits there until the returned sender is sent to (or dropped).
async fn save_paused_after_export(
    pack: &Arc<MediaPack>,
    path: &Path,
) -> (smol::Task<Result<()>>, std::sync::mpsc::Sender<()>) {
    let (exported_tx, exported_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    crate::pack::failpoints::observe(
        path,
        crate::pack::failpoints::Step::MediaWritten,
        move || {
            exported_tx.send(()).unwrap();
            let _ = release_rx.recv();
        },
    );
    let save = smol::spawn({
        let pack = pack.clone();
        async move { pack.save().await }
    });
    blocking::unblock(move || exported_rx.recv().unwrap()).await;
    (save, release_tx)
}

/// Pauses `pack`'s next save just after it has exported its index, runs `edit` there (while the
/// save, on a task of its own, waits), and finishes the save.
async fn edit_after_export<F, Fut>(pack: &Arc<MediaPack>, path: &Path, edit: F)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (save, release) = save_paused_after_export(pack, path).await;
    edit().await;
    release.send(()).unwrap();
    save.await.unwrap();
}

#[test]
fn an_edit_after_the_export_stays_out_of_that_commit_and_dirty() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("snapshot.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Before snapshot").await;
        insert_staged_audio(&pack, &vec![7; 2 * 1024 * 1024]).await;

        edit_after_export(&pack, &pack_path, || async {
            // Never refused or held up: a save holds nothing an edit needs.
            pack.set_metadata(&Metadata {
                title: "Edited while saving".into(),
                ..Default::default()
            })
            .unwrap();
        })
        .await;

        assert!(
            !pack.is_saved(),
            "an edit after the export must remain dirty"
        );
        assert_eq!(pack.title(), "Edited while saving");
        let (_, db_buf) = read_index(fs::File::open(&pack_path).unwrap()).unwrap();
        let db_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(db_file.path(), db_buf).unwrap();
        let connection = rusqlite::Connection::open(db_file.path()).unwrap();
        assert_eq!(
            Metadata::read(&connection).unwrap().title,
            "Before snapshot"
        );

        // The next save commits it.
        pack.save().await.unwrap();
        assert!(pack.is_saved());
        assert_eq!(engine_view(&pack_path).unwrap().1.len(), 1);
        let (_, db_buf) = read_index(fs::File::open(&pack_path).unwrap()).unwrap();
        std::fs::write(db_file.path(), db_buf).unwrap();
        let connection = rusqlite::Connection::open(db_file.path()).unwrap();
        assert_eq!(
            Metadata::read(&connection).unwrap().title,
            "Edited while saving"
        );
    })
}

#[test]
fn a_file_imported_after_the_export_waits_for_the_next_save() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("staged.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Staged").await;
        let first = insert_staged_audio(&pack, &[1; 5000]).await;
        let mut late = None;
        edit_after_export(&pack, &pack_path, || async {
            late = Some(insert_staged_audio(&pack, &[2; 7000]).await);
            pack.mark_unsaved();
        })
        .await;
        let late = late.unwrap();

        // Committed without it. Its bytes went in before the index, and clearing the save's
        // garbage left them alone: the working copy still has them.
        assert!(!pack.is_saved());
        let (header, committed) = engine_view(&pack_path).unwrap();
        assert_eq!(committed.keys().copied().collect::<Vec<_>>(), vec![first]);
        let offset: u64 = pack
            .db_execute(move |conn| {
                Ok(
                    conn.query_row("SELECT \"offset\" FROM media WHERE id = ?", [late], |row| {
                        row.get(0)
                    })?,
                )
            })
            .await
            .unwrap();
        assert!(offset < header.index_offset);
        let view = pack.get_view().unwrap();
        assert_eq!(view.get_file_data(late).await.unwrap().0, vec![2; 7000]);

        pack.save().await.unwrap();
        assert!(pack.is_saved());
        let committed = engine_view(&pack_path).unwrap().1;
        assert_eq!(committed[&first], vec![1; 5000]);
        assert_eq!(committed[&late], vec![2; 7000]);
    })
}

#[test]
fn removing_media_during_save_keeps_undo_bytes_alive() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("snapshot-remove.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Snapshot remove").await;
        let bytes = vec![9; 2 * 1024 * 1024];
        let path = pack.dir.join("snapshot-remove.opus");
        async_fs::write(&path, &bytes).await.unwrap();
        let media = pack
            .add_file(
                EncodedFile {
                    info: FileInfo::Audio { duration: 1.0 },
                    thumbnail: None,
                    path: path.clone(),
                    artists: vec![],
                    source_url: None,
                },
                Path::new("snapshot-remove.wav"),
                blake3::hash(&bytes),
            )
            .await
            .unwrap()
            .unwrap();

        edit_after_export(&pack, &pack_path, || async {
            pack.session().remove_files(&[media.id]).unwrap();
        })
        .await;

        assert!(!pack.is_saved());
        pack.session().undo().unwrap();
        let (restored, _) = pack
            .get_view()
            .unwrap()
            .get_file_data(media.id)
            .await
            .unwrap();
        assert_eq!(restored, bytes);
    })
}

#[test]
fn a_compaction_does_not_block_archive_previews_while_copying() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("generation-preview.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Generation preview").await;
        let first = insert_staged_audio(&pack, &[1; 1024]).await;
        let second_bytes = vec![2; 2 * 1024 * 1024];
        let second = insert_staged_audio(&pack, &second_bytes).await;
        pack.save().await.unwrap();
        pack.session().remove_files(&[first]).unwrap();
        pack.save().await.unwrap();

        let view = pack.get_view().unwrap();
        let (started_tx, started_rx) = futures::channel::oneshot::channel();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let save = pack.compact(CompactWhen::Always, {
            let started_tx = started_tx.clone();
            let gate = gate.clone();
            move |_, _| {
                if let Some(tx) = started_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                    let (released, wake) = &*gate;
                    let mut released = released.lock().unwrap();
                    while !*released {
                        released = wake.wait(released).unwrap();
                    }
                }
            }
        });
        let preview = async {
            timeout(Duration::from_secs(10), started_rx)
                .await
                .expect("the compaction reports progress while it copies")
                .unwrap();
            let result = timeout(Duration::from_secs(1), view.get_file_data(second)).await;
            let (released, wake) = &*gate;
            *released.lock().unwrap() = true;
            wake.notify_all();
            let data = result
                .expect("preview should read the old generation while the new one is written")
                .unwrap()
                .0;
            assert_eq!(data, second_bytes);
        };
        let (compacted, ()) = futures::join!(save, preview);
        assert_eq!(compacted.unwrap(), Compacted::Done);
    })
}

/// A compaction writes only what's live, back to back from the header in the order it was in,
/// then the index: the pack ends up exactly as big as its contents.
#[test]
fn a_compaction_writes_only_live_media_contiguously_in_order() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("rewrite.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Rewrite").await;
        let contents: Vec<Vec<u8>> = (0..8u8)
            .map(|value| vec![value; 1024 + value as usize * 127])
            .collect();
        let mut ids = Vec::new();
        for content in &contents {
            ids.push(insert_staged_audio(&pack, content).await);
        }
        pack.save().await.unwrap();
        pack.session().remove_files(&[ids[1], ids[4]]).unwrap();
        pack.save().await.unwrap();
        // Otherwise undo could bring the deleted files back, and the compaction would keep them.
        drop_history(&pack).await;
        compact(&pack).await;

        let (header, index) = read_index(fs::File::open(&pack_path).unwrap()).unwrap();
        let live: Vec<usize> = (0..contents.len()).filter(|i| *i != 1 && *i != 4).collect();
        let live_bytes: u64 = live.iter().map(|&i| contents[i].len() as u64).sum();
        assert_eq!(header.index_offset, HEADER_SIZE as u64 + live_bytes);
        assert_eq!(
            fs::metadata(&pack_path).unwrap().len(),
            header.index_end(),
            "no garbage left"
        );
        let runtime = runtime_index(&index);
        let mut expected_offset = HEADER_SIZE as u64;
        for &i in &live {
            let offset: u64 = runtime
                .query_row(
                    "SELECT \"offset\" FROM media WHERE id = ?",
                    [ids[i]],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(offset, expected_offset, "file {i}");
            expected_offset += contents[i].len() as u64;
        }
        pack.close().await;
        drop(pack);

        let reopened = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        let view = reopened.get_view().unwrap();
        for &i in &live {
            assert_eq!(view.get_file_data(ids[i]).await.unwrap().0, contents[i]);
        }
    })
}

#[test]
fn file_content_survives_save_and_reopen() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let content = b"raw audio bytes for testing";

        let pack = new_test_pack(&pack_path, data_dir.path(), "Test").await;
        let file_id = insert_staged_audio(&pack, content).await;
        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);

        let pack2 = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        let view = pack2.get_view().unwrap();
        let (data, _) = view.get_file_data(file_id).await.unwrap();
        assert_eq!(data.as_slice(), content.as_slice());
    })
}

#[test]
fn unsaved_recovery_reads_metadata_from_the_working_database() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Original Name").await;
        pack.set_metadata(&Metadata {
            title: "Modified Name".to_string(),
            ..Default::default()
        })
        .unwrap();
        // Drop without calling save(): the working copy has work to commit, so it stays.
        pack.close().await;
        drop(pack);

        let pack2 = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        assert_eq!(pack2.title(), "Modified Name");
        assert!(!pack2.is_saved());
    })
}

#[test]
fn unsaved_recovery_tolerates_an_interrupted_in_place_archive_tail() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("interrupted-in-place.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Interrupted in place").await;
        let bytes = b"media remains before the damaged database tail";
        let media_id = insert_staged_audio(&pack, bytes).await;
        pack.save().await.unwrap();
        pack.set_pack_data("unsaved", vec![1]).unwrap();

        let index_offset = pack.header.read().unwrap().index_offset;
        fs::OpenOptions::new()
            .write(true)
            .open(&pack_path)
            .unwrap()
            .set_len(index_offset)
            .unwrap();
        pack.close().await;
        drop(pack);

        let reopened = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        assert!(!reopened.is_saved());
        assert_eq!(
            reopened
                .get_view()
                .unwrap()
                .get_file_data(media_id)
                .await
                .unwrap()
                .0,
            bytes
        );
    })
}

#[test]
fn unsaved_recovery_tolerates_a_readable_but_corrupt_archive_index() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("corrupt-in-place-index.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Corrupt in-place index").await;
        let bytes = b"media remains valid before the overwritten database";
        let media_id = insert_staged_audio(&pack, bytes).await;
        pack.save().await.unwrap();
        pack.set_pack_data("unsaved", vec![1]).unwrap();

        let (index_offset, index_length) = {
            let header = pack.header.read().unwrap();
            (header.index_offset, header.index_length)
        };
        let mut archive = fs::OpenOptions::new().write(true).open(&pack_path).unwrap();
        archive.seek(SeekFrom::Start(index_offset)).unwrap();
        archive
            .write_all(&vec![0xa5; index_length as usize])
            .unwrap();
        archive.sync_data().unwrap();
        pack.close().await;
        drop(pack);

        let reopened = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        assert!(!reopened.is_saved());
        assert_eq!(
            reopened
                .get_view()
                .unwrap()
                .get_file_data(media_id)
                .await
                .unwrap()
                .0,
            bytes
        );
    })
}

#[test]
fn metadata_needs_no_separate_recovery_file() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Original Name").await;
        pack.save().await.unwrap();
        pack.set_metadata(&Metadata {
            title: "Modified Name".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(!pack.dir().join("Metadata").exists());
        pack.close().await;
        drop(pack);

        let recovered = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        assert_eq!(recovered.title(), "Modified Name");
        assert!(!recovered.is_saved());
    })
}

#[test]
fn staged_file_recoverable_before_save() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let content = b"critical data that must survive a crash";

        let pack = new_test_pack(&pack_path, data_dir.path(), "Test").await;
        let file_id = insert_staged_audio(&pack, content).await;
        // Drop without saving — simulates crash before or during save.
        // The staging file and DB row (path-based) are intact.
        pack.close().await;
        drop(pack);

        let pack2 = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        let view = pack2.get_view().unwrap();
        let (data, _) = view.get_file_data(file_id).await.unwrap();
        assert_eq!(data.as_slice(), content.as_slice());
    })
}

#[test]
fn all_files_survive_multi_file_save_and_reopen() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let payloads: &[&[u8]] = &[b"file one", b"file two", b"file three"];

        let pack = new_test_pack(&pack_path, data_dir.path(), "Multi").await;
        let mut ids = Vec::new();
        for payload in payloads {
            ids.push(insert_staged_audio(&pack, payload).await);
        }
        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);

        let pack2 = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        let view = pack2.get_view().unwrap();
        for (i, expected) in payloads.iter().enumerate() {
            let (data, _) = view.get_file_data(ids[i]).await.unwrap();
            assert_eq!(data.as_slice(), *expected);
        }
    })
}

// Exercises compact generation layout after scattered deletions. Varying
// content and lengths expose a bad run boundary, offset, or truncation.
#[test]
fn deleting_files_then_resaving_preserves_surviving_content() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Compaction").await;

        let contents: Vec<Vec<u8>> = (0..24u8)
            .map(|i| {
                let len = 200 + (i as usize) * 53;
                (0..len).map(|b| i.wrapping_add(b as u8)).collect()
            })
            .collect();

        let mut ids = Vec::new();
        for content in &contents {
            ids.push(insert_staged_audio(&pack, content).await);
        }

        // First save: embeds everything contiguously, no gaps yet.
        pack.save().await.unwrap();

        // Delete a scattered subset (near the start, middle, and end) so the
        // writer has to shift several contiguous runs by different amounts.
        let deleted_indices = [2usize, 3, 9, 15, 20];
        let deleted_ids: Vec<u64> = deleted_indices.iter().map(|&i| ids[i]).collect();
        pack.session().remove_files(&deleted_ids).unwrap();

        // The save appends; the compaction after it leaves no gaps (with history gone, so it has
        // no deleted media to keep for undo).
        pack.save().await.unwrap();
        drop_history(&pack).await;
        compact(&pack).await;
        let expected_index_offset = HEADER_SIZE as u64
            + contents
                .iter()
                .enumerate()
                .filter(|(index, _)| !deleted_indices.contains(index))
                .map(|(_, content)| content.len() as u64)
                .sum::<u64>();
        assert_eq!(
            pack.header.read().unwrap().index_offset,
            expected_index_offset,
            "a compaction must leave no gaps between embedded media"
        );
        pack.close().await;
        drop(pack);

        let pack2 = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        let view = pack2.get_view().unwrap();

        for (i, content) in contents.iter().enumerate() {
            if deleted_indices.contains(&i) {
                continue;
            }
            let (data, _) = view.get_file_data(ids[i]).await.unwrap();
            assert_eq!(
                &data, content,
                "content mismatch for surviving file index {i}"
            );
        }
    })
}

// Exercises the sequential newly-staged-file layout: varying lengths expose
// any bad cumulative offset or truncation before the snapshot tail is written.
#[test]
fn many_new_files_survive_sequential_first_save() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "NewFiles").await;

        let contents: Vec<Vec<u8>> = (0..40u8)
            .map(|i| {
                let len = 150 + (i as usize) * 41;
                (0..len).map(|b| i.wrapping_add(b as u8)).collect()
            })
            .collect();

        let mut ids = Vec::new();
        for content in &contents {
            ids.push(insert_staged_audio(&pack, content).await);
        }

        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);

        let pack2 = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        let view = pack2.get_view().unwrap();

        for (i, content) in contents.iter().enumerate() {
            let (data, _) = view.get_file_data(ids[i]).await.unwrap();
            assert_eq!(&data, content, "content mismatch for new file index {i}");
        }
    })
}

// Diagnostic stress test: many files, then a large scattered deletion, then a
// re-save - matching the scale where a "save spinner freezes near the end"
// report came from. Wrapped in a timeout so a hang fails the test instead of
// hanging the suite.
#[test]
fn stress_large_pack_resave_does_not_hang() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Stress").await;

        let n = 3065usize;
        let mut ids = Vec::new();
        for i in 0..n {
            let content = vec![(i % 256) as u8; 40 + (i % 50)];
            ids.push(insert_staged_audio(&pack, &content).await);
        }

        timeout(std::time::Duration::from_secs(30), pack.save())
            .await
            .expect("first save timed out (hang)")
            .unwrap();

        // Scatter deletions every 7th file, matching the "delete scattered files"
        // scenario the parallel gap-closing loop is meant for.
        let deleted: Vec<u64> = (0..n).step_by(7).map(|i| ids[i]).collect();
        pack.session().remove_files(&deleted).unwrap();

        timeout(std::time::Duration::from_secs(30), pack.save())
            .await
            .expect("second save timed out (hang)")
            .unwrap();
    })
}

// Same idea but with bigger per-file content (to stretch out per-job I/O
// duration and widen any race window) and repeated save/delete cycles (to
// surface anything that only shows up after the parallel machinery has run
// several times in the same process).
#[test]
fn stress_repeated_cycles_with_larger_files_does_not_hang() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "StressBig").await;

        let n = 600usize;
        let mut ids = Vec::new();
        for i in 0..n {
            // 1KB to ~1.5MB, varying, to widen per-job I/O duration.
            let len = 1024 + (i * 2503) % (1536 * 1024);
            let content = vec![(i % 256) as u8; len];
            ids.push(insert_staged_audio(&pack, &content).await);
        }

        for cycle in 0..5 {
            timeout(std::time::Duration::from_secs(60), pack.save())
                .await
                .unwrap_or_else(|_| panic!("save timed out (hang) on cycle {cycle}"))
                .unwrap();

            // Delete a scattered ~10% of whatever remains.
            let remaining = timeout(std::time::Duration::from_secs(10), pack.get_files())
                .await
                .unwrap()
                .unwrap();
            if remaining.len() < 20 {
                break;
            }
            let to_delete: Vec<u64> = remaining.iter().step_by(9).map(|f| f.id).collect();
            pack.session().remove_files(&to_delete).unwrap();
        }
        let _ = ids;
    })
}

#[test]
fn an_imported_file_survives_pack_drop_and_leftovers_are_swept_on_reopen() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("leases.lwpack");
        let pack = new_test_pack(&pack_path, data_dir.path(), "Leases").await;

        let encoded_path = pack.dir.join("referenced.opus");
        async_fs::write(&encoded_path, b"referenced").await.unwrap();
        let media = pack
            .add_file(
                EncodedFile {
                    info: FileInfo::Audio { duration: 1.0 },
                    thumbnail: None,
                    path: encoded_path.clone(),
                    artists: vec![],
                    source_url: None,
                },
                Path::new("referenced.wav"),
                blake3::hash(b"referenced"),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            !encoded_path.exists(),
            "the encoded copy goes into the pack"
        );

        // An upload that stopped half-way.
        let abandoned_staging = pack.dir.join("pack-editor-upload-abandoned");
        async_fs::create_dir(&abandoned_staging).await.unwrap();
        async_fs::write(abandoned_staging.join("partial.opus"), b"partial")
            .await
            .unwrap();

        drop(pack);

        let reopened = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        assert!(!abandoned_staging.exists());
        assert_eq!(reopened.get_files().await.unwrap()[0].id, media.id);
        assert_eq!(
            reopened
                .get_view()
                .unwrap()
                .get_file_data(media.id)
                .await
                .unwrap()
                .0,
            b"referenced"
        );
    })
}

/// Save As writes the working copy as it is, unsaved edits and all, into a fresh pack with only
/// its live media, back to back. The pack it was opened from stays at its last commit.
#[test]
fn save_as_writes_the_live_media_back_to_back_and_leaves_the_original() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let path = tmp.path().join("original.lwpack");
        let copy = tmp.path().join("copy.lwpack");
        let pack = new_test_pack(&path, data_dir.path(), "Original").await;
        let a = insert_staged_audio(&pack, &[0xa; 3000]).await;
        let b = insert_staged_audio(&pack, &[0xb; 5000]).await;
        pack.save().await.unwrap();
        let original = engine_view(&path).unwrap();
        // Unsaved: B deleted (undo could still bring it back), C imported.
        pack.session().remove_files(&[b]).unwrap();
        let c = insert_staged_audio(&pack, &[0xc; 2000]).await;

        let saved_as = pack.save_as(&copy, |_, _| {}).await.unwrap().unwrap();
        pack.close_and_discard().await;

        let (header, media) = engine_view(&copy).unwrap();
        assert_eq!(media.keys().copied().collect::<Vec<_>>(), vec![a, c]);
        assert_eq!(media[&a], vec![0xa; 3000]);
        assert_eq!(media[&c], vec![0xc; 2000]);
        assert_eq!(header.index_offset, HEADER_SIZE as u64 + 3000 + 2000);
        assert_eq!(fs::metadata(&copy).unwrap().len(), header.index_end());
        assert_eq!(engine_view(&path).unwrap(), original);
        assert!(saved_as.is_saved());
        saved_as.close().await;
    })
}
