//! Append saves, compaction, clearing garbage, and what a crash at each step leaves on disk
//! (`design/pack-storage.md`, plan steps 3 and 4).

use std::{
    collections::BTreeMap,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use shared::pack::{open_for_writing, read_index, ReadError, HEADER_SIZE};
use tempfile::{tempdir, TempDir};

use super::*;
use crate::pack::{
    failpoints::{self, Step},
    save::committed_end,
    working_copy,
};

/// Each media id in the committed index, with its offset.
fn offsets(path: &Path) -> BTreeMap<u64, u64> {
    let (_, index) = read_index(fs::File::open(path).unwrap()).unwrap();
    let runtime = runtime_index(&index);
    let mut statement = runtime.prepare("SELECT id, \"offset\" FROM media").unwrap();
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    rows
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

fn file_contains(path: &Path, needle: &[u8]) -> bool {
    fs::read(path)
        .unwrap()
        .windows(needle.len())
        .any(|window| window == needle)
}

const A: &[u8] = &[0xa1; 3000];
const B: &[u8] = &[0xb2; 5000];
const C: &[u8] = &[0xc3; 7000];

/// A pack with A and B committed, then edited in the working copy: C added, B deleted (so undo
/// can still bring it back) and the pack renamed. Saving it commits {A, C}.
struct Scenario {
    _tmp: TempDir,
    data: TempDir,
    path: PathBuf,
    pack: Arc<MediaPack>,
    a: u64,
    b: u64,
    c: u64,
}

impl Scenario {
    async fn new() -> Self {
        let tmp = tempdir().unwrap();
        let data = tempdir().unwrap();
        let path = tmp.path().join("scenario.lwpack");
        let pack = new_test_pack(&path, data.path(), "Before").await;
        let a = insert_staged_audio(&pack, A).await;
        let b = insert_staged_audio(&pack, B).await;
        pack.save().await.unwrap();

        let c = insert_staged_audio(&pack, C).await;
        pack.session().remove_files(&[b]).unwrap();
        pack.session()
            .set_metadata(MetadataField::Title("After".into()))
            .unwrap();
        Self {
            _tmp: tmp,
            data,
            path,
            pack,
            a,
            b,
            c,
        }
    }

    fn old(&self) -> BTreeMap<u64, Vec<u8>> {
        BTreeMap::from([(self.a, A.to_vec()), (self.b, B.to_vec())])
    }

    fn new_state(&self) -> BTreeMap<u64, Vec<u8>> {
        BTreeMap::from([(self.a, A.to_vec()), (self.c, C.to_vec())])
    }
}

/// Copies the pack and the editor's data folder the way a crash at this instant would leave
/// them, into `into`. Lock files are left out: a crashed process holds no locks. Working copies
/// are keyed by the pack's path, so the pack's moves to the copy's key.
fn crash_image(pack: &Path, data: &Path, into: &Path) {
    let copy = into.join("pack.lwpack");
    fs::copy(pack, &copy).unwrap();
    let image = into.join("data");
    copy_dir(data, &image);
    fs::rename(
        working_copy::saved_dir(&image, pack),
        working_copy::saved_dir(&image, &copy),
    )
    .unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else if entry.path().extension().is_none_or(|ext| ext != "lock") {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// What a reader should find in the pack after a crash at some step.
#[derive(Debug, Clone, Copy)]
enum Expect {
    /// The commit from before the save.
    Old,
    /// The save's commit.
    New,
    /// A torn header: readers refuse it, and a writer repairs it to the save's commit.
    Torn,
}

const APPEND_CRASHES: &[(Step, Expect)] = &[
    (Step::MediaWritten, Expect::Old),
    (Step::IndexWritten, Expect::Old),
    (Step::IndexSynced, Expect::Old),
    (Step::HeaderTorn, Expect::Torn),
    (Step::HeaderWritten, Expect::New),
];

/// Everything before the rename happens in a temporary file, which leaves the pack alone.
const COMPACTION_CRASHES: &[(Step, Expect)] = &[
    (Step::MediaWritten, Expect::Old),
    (Step::IndexWritten, Expect::Old),
    (Step::IndexSynced, Expect::Old),
    (Step::HeaderTorn, Expect::Old),
    (Step::HeaderWritten, Expect::Old),
    (Step::Renamed, Expect::New),
];

/// Crashes a save of [`Scenario`] at `step` and checks what's left:
///
/// - a reader sees exactly the old pack or the new one (or, for a torn header, refuses it until
///   the editor has repaired it);
/// - the editor reopens the crashed state with the edits intact and every live file readable, and
///   saving it then commits the new pack;
/// - the process that hit the failure saves again correctly.
async fn crash_at(step: Step, expect: Expect) {
    let scenario = Scenario::new().await;
    let image = tempdir().unwrap();
    failpoints::arm(&scenario.path, step, {
        let (pack, data, into) = (
            scenario.path.clone(),
            scenario.data.path().to_path_buf(),
            image.path().to_path_buf(),
        );
        move || crash_image(&pack, &data, &into)
    });
    let error = scenario
        .pack
        .save()
        .await
        .expect_err("the failpoint stops the save");
    assert!(format!("{error:#}").contains("failpoint"), "{error:#}");

    let crashed = image.path().join("pack.lwpack");
    assert!(crashed.exists(), "{step:?} was never reached");
    let label = format!("append crashed at {step:?}");
    match expect {
        Expect::Old => {
            let (header, media) = engine_view(&crashed).unwrap();
            assert_eq!((header.seq, media), (1, scenario.old()), "{label}");
        }
        Expect::New => {
            let (header, media) = engine_view(&crashed).unwrap();
            assert_eq!((header.seq, media), (2, scenario.new_state()), "{label}");
        }
        Expect::Torn => {
            assert!(
                matches!(engine_view(&crashed), Err(ReadError::DamagedHeader)),
                "{label}"
            );
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&crashed)
                .unwrap();
            assert!(open_for_writing(&mut file).unwrap().repaired, "{label}");
            let (header, media) = engine_view(&crashed).unwrap();
            assert_eq!((header.seq, media), (2, scenario.new_state()), "{label}");
        }
    }

    // The editor picks the crashed state up with the draft intact.
    let reopened = Arc::new(
        MediaPack::open(crashed.clone(), &image.path().join("data"))
            .await
            .unwrap(),
    );
    assert_eq!(reopened.title(), "After", "{label}");
    assert!(!reopened.is_saved(), "{label}");
    let view = reopened.get_view().unwrap();
    assert_eq!(
        view.get_file_data(scenario.a).await.unwrap().0,
        A,
        "{label}"
    );
    assert_eq!(
        view.get_file_data(scenario.c).await.unwrap().0,
        C,
        "{label}"
    );
    reopened.save().await.unwrap();
    assert_eq!(
        engine_view(&crashed).unwrap().1,
        scenario.new_state(),
        "{label}: saving after reopening"
    );
    reopened.close().await;

    // The failing process itself carries on.
    scenario.pack.save().await.unwrap();
    assert_eq!(
        engine_view(&scenario.path).unwrap().1,
        scenario.new_state(),
        "{label}: saving again in the same process"
    );
    scenario.pack.close().await;
}

/// Crashes a compaction of [`Scenario`] at `step`, after its save and with an unsaved rename
/// pending, and checks what's left:
///
/// - a reader sees the saved pack, at its old offsets or its new ones, never anything else;
/// - the editor reopens the crashed state with the draft intact (after the rename, its working
///   copy still records the old offsets, and reopening takes in the ones the compaction stashed),
///   and saving it commits the draft;
/// - before the rename, the process that hit the failure carries on and compacts again.
async fn compaction_crash_at(step: Step, expect: Expect) {
    let scenario = Scenario::new().await;
    scenario.pack.save().await.unwrap();
    scenario
        .pack
        .session()
        .set_metadata(MetadataField::Title("Draft".into()))
        .unwrap();
    let image = tempdir().unwrap();
    failpoints::arm(&scenario.path, step, {
        let (pack, data, into) = (
            scenario.path.clone(),
            scenario.data.path().to_path_buf(),
            image.path().to_path_buf(),
        );
        move || crash_image(&pack, &data, &into)
    });
    let error = scenario
        .pack
        .compact(CompactWhen::Always, |_, _| {})
        .await
        .expect_err("the failpoint stops the compaction");
    assert!(format!("{error:#}").contains("failpoint"), "{error:#}");

    let crashed = image.path().join("pack.lwpack");
    assert!(crashed.exists(), "{step:?} was never reached");
    let label = format!("compaction crashed at {step:?}");
    let (header, media) = engine_view(&crashed).unwrap();
    let seq = match expect {
        Expect::Old => 2,
        Expect::New => 3,
        Expect::Torn => unreachable!("compaction writes its header in a temporary file"),
    };
    assert_eq!((header.seq, media), (seq, scenario.new_state()), "{label}");
    if matches!(expect, Expect::New) {
        assert_eq!(file_len(&crashed), header.index_end(), "{label}: compacted");
        // B, which undo could still bring back, was carried in after the committed media.
        assert_eq!(
            header.index_offset,
            HEADER_SIZE as u64 + (A.len() + C.len() + B.len()) as u64,
            "{label}: compacted"
        );
    }

    let reopened = Arc::new(
        MediaPack::open(crashed.clone(), &image.path().join("data"))
            .await
            .unwrap(),
    );
    assert_eq!(reopened.title(), "Draft", "{label}");
    assert!(!reopened.is_saved(), "{label}");
    let view = reopened.get_view().unwrap();
    assert_eq!(
        view.get_file_data(scenario.a).await.unwrap().0,
        A,
        "{label}"
    );
    assert_eq!(
        view.get_file_data(scenario.c).await.unwrap().0,
        C,
        "{label}"
    );
    reopened.save().await.unwrap();
    assert_eq!(
        engine_view(&crashed).unwrap().1,
        scenario.new_state(),
        "{label}: saving after reopening"
    );
    assert_eq!(reopened.metadata().title, "Draft");
    reopened.close().await;

    // After the rename, only a failpoint can fail: the sync's result is reported at the end.
    if step != Step::Renamed {
        compact(&scenario.pack).await;
        assert_eq!(
            engine_view(&scenario.path).unwrap().1,
            scenario.new_state(),
            "{label}: compacting again in the same process"
        );
        assert!(
            !scenario.pack.is_saved(),
            "{label}: the draft is still a draft"
        );
    }
    scenario.pack.close().await;
}

#[test]
fn a_crash_at_any_step_of_an_append_leaves_the_old_pack_or_the_new_one() {
    smol::block_on(async {
        for &(step, expect) in APPEND_CRASHES {
            crash_at(step, expect).await;
        }
    })
}

#[test]
fn a_crash_at_any_step_of_a_compaction_leaves_the_pack_compacted_or_not() {
    smol::block_on(async {
        for &(step, expect) in COMPACTION_CRASHES {
            compaction_crash_at(step, expect).await;
        }
    })
}

#[test]
fn an_append_leaves_committed_media_where_it_was() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        let before = offsets(&scenario.path);
        let committed_end = committed_end(&scenario.pack.header.read().unwrap());
        let len_before = file_len(&scenario.path);

        scenario.pack.save().await.unwrap();

        let after = offsets(&scenario.path);
        assert_eq!(after[&scenario.a], before[&scenario.a]);
        assert_eq!(
            after[&scenario.c], committed_end,
            "new media goes at the committed end"
        );
        assert!(file_len(&scenario.path) > len_before);
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
        // Deleted, but undo can bring it back, so its bytes are still there.
        assert!(file_contains(&scenario.path, B));
        scenario.pack.close().await;
    })
}

/// The point of not copying deleted media out on an append: undo reads it straight back from the
/// pack, and the next save points the index at it where it already is.
#[test]
fn undoing_a_deletion_after_an_append_reads_the_bytes_from_the_pack() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        let b_offset = offsets(&scenario.path)[&scenario.b];
        scenario.pack.save().await.unwrap();

        // Undo the rename, then the deletion.
        scenario.pack.session().undo().unwrap();
        scenario.pack.session().undo().unwrap();
        let view = scenario.pack.get_view().unwrap();
        assert_eq!(view.get_file_data(scenario.b).await.unwrap().0, B);

        scenario.pack.save().await.unwrap();
        assert_eq!(offsets(&scenario.path)[&scenario.b], b_offset);
        assert_eq!(engine_view(&scenario.path).unwrap().1[&scenario.b], B);
        scenario.pack.close().await;
    })
}

/// Deleted media undo can still restore isn't committed, but the working copy needs it, so a
/// compaction carries it into the new file after the committed media.
#[test]
fn a_compaction_carries_deleted_media_that_undo_can_still_restore() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        compact(&scenario.pack).await;
        let header = engine_view(&scenario.path).unwrap().0;
        assert_eq!(
            header.index_offset,
            HEADER_SIZE as u64 + (A.len() + C.len() + B.len()) as u64,
            "committed media, then B, then the index"
        );
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());

        scenario.pack.session().undo().unwrap();
        scenario.pack.session().undo().unwrap();
        let view = scenario.pack.get_view().unwrap();
        assert_eq!(view.get_file_data(scenario.b).await.unwrap().0, B);
        scenario.pack.save().await.unwrap();
        assert_eq!(engine_view(&scenario.path).unwrap().1[&scenario.b], B);
        scenario.pack.close().await;
    })
}

/// A running session reads the pack through a handle it opened once, with the offsets from the
/// index it read then. Appends never move what it reads, and a compaction replaces the file
/// rather than writing over it, so the session keeps reading the right bytes either way.
#[test]
fn a_reader_keeps_its_view_through_appends_and_a_compaction() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        let mut reader = fs::File::open(&scenario.path).unwrap();
        let b_offset = offsets(&scenario.path)[&scenario.b];
        let read_b = |reader: &mut fs::File| {
            let mut bytes = vec![0; B.len()];
            reader.seek(SeekFrom::Start(b_offset)).unwrap();
            reader.read_exact(&mut bytes).unwrap();
            bytes
        };

        scenario.pack.save().await.unwrap();
        assert_eq!(read_b(&mut reader), B, "after an append");

        compact(&scenario.pack).await;
        let mut replaced = fs::File::open(&scenario.path).unwrap();
        assert_ne!(read_b(&mut replaced), B, "the compacted file has moved B");
        assert_eq!(read_b(&mut reader), B, "after a compaction");
        scenario.pack.close().await;
    })
}

/// Saves never move media, however much garbage piles up. Shedding it is compaction's job, which
/// an idle editor only does once there's enough of it.
#[test]
fn saves_append_and_idle_compaction_waits_for_enough_garbage() {
    smol::block_on(async {
        // Big enough files that the index is a small part of the pack, as in real packs.
        const SIZE: usize = 512 * 1024;
        let tmp = tempdir().unwrap();
        let data = tempdir().unwrap();
        let path = tmp.path().join("threshold.lwpack");
        let pack = new_test_pack(&path, data.path(), "Threshold").await;
        let mut ids = Vec::new();
        for value in 0..4u8 {
            ids.push(insert_staged_audio(&pack, &vec![value; SIZE]).await);
        }
        pack.set_pack_data("edit", vec![0]).unwrap();
        pack.save().await.unwrap();
        let first = offsets(&path);

        // Garbage is now just the first index: not worth it.
        pack.set_pack_data("edit", vec![1]).unwrap();
        pack.save().await.unwrap();
        assert_eq!(
            pack.compact(CompactWhen::Idle, |_, _| {}).await.unwrap(),
            Compacted::NotNeeded
        );
        assert_eq!(pack.header.read().unwrap().seq, 2);

        // Half the media deleted: the save still appends. While undo can bring it back, it isn't
        // garbage; once history goes, idle compaction is worth it.
        pack.session().remove_files(&[ids[0], ids[1]]).unwrap();
        pack.save().await.unwrap();
        assert_eq!(
            pack.compact(CompactWhen::Idle, |_, _| {}).await.unwrap(),
            Compacted::NotNeeded
        );
        drop_history(&pack).await;
        let header = pack.header.read().unwrap().clone();
        assert_eq!(header.seq, 3);
        assert_eq!(
            offsets(&path)[&ids[2]],
            first[&ids[2]],
            "appended: nothing moved"
        );
        // Where the first index was, straight after the media: the second is still in force until
        // this one's header, so it went before it.
        assert_eq!(header.index_offset, HEADER_SIZE as u64 + 4 * SIZE as u64);

        assert_eq!(
            pack.compact(CompactWhen::Idle, |_, _| {}).await.unwrap(),
            Compacted::Done
        );
        let header = pack.header.read().unwrap().clone();
        assert_eq!(header.seq, 4);
        assert_eq!(header.index_offset, HEADER_SIZE as u64 + 2 * SIZE as u64);
        assert_eq!(file_len(&path), header.index_end());
        let view = engine_view(&path).unwrap().1;
        assert_eq!(
            view.keys().copied().collect::<Vec<_>>(),
            vec![ids[2], ids[3]]
        );
        pack.close().await;
    })
}

/// Autosave commits often, so idle compaction only counts garbage that still takes disk space:
/// punched out, it waits for close; zeroed (FAT, exFAT, shares), it compacts as before.
#[test]
fn idle_compaction_leaves_punched_garbage_for_close() {
    smol::block_on(async {
        const SIZE: usize = 512 * 1024;
        for zeros_only in [false, true] {
            let tmp = tempdir().unwrap();
            let data = tempdir().unwrap();
            let path = tmp.path().join("punched.lwpack");
            let pack = new_test_pack(&path, data.path(), "Punched").await;
            pack.garbage.lock().unwrap().zeros_only = zeros_only;
            let mut ids = Vec::new();
            for value in 0..4u8 {
                ids.push(insert_staged_audio(&pack, &vec![value; SIZE]).await);
            }
            pack.save().await.unwrap();
            pack.session().remove_files(&[ids[0], ids[1]]).unwrap();
            drop_history(&pack).await;
            // This commit clears the deleted media.
            pack.set_pack_data("edit", vec![1]).unwrap();
            pack.save().await.unwrap();
            let punched = pack.punched_before(u64::MAX);
            if zeros_only {
                assert_eq!(punched, 0);
            } else if punched == 0 {
                eprintln!("can't punch holes here; skipping the punched half");
                pack.close().await;
                continue;
            }
            let expected = if zeros_only {
                Compacted::Done
            } else {
                Compacted::NotNeeded
            };
            assert_eq!(
                pack.compact(CompactWhen::Idle, |_, _| {}).await.unwrap(),
                expected,
                "zeros_only: {zeros_only}"
            );
            if !zeros_only {
                assert_eq!(
                    pack.compact(CompactWhen::Closing, |_, _| {}).await.unwrap(),
                    Compacted::Done
                );
            }
            assert_eq!(
                pack.punched_before(u64::MAX),
                0,
                "a compaction starts afresh"
            );
            pack.close().await;
        }
    })
}

/// A torn header is repaired on open. Garbage is worked out afresh from the index each time, so
/// nothing about the repair needs special handling: the next save appends as usual.
///
/// Saved first: a header only tears while a commit writes it, and the file ends with that
/// commit's trailer then, which is what the repair reads.
#[test]
fn a_repaired_header_still_saves_by_appending() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        scenario
            .pack
            .session()
            .set_metadata(MetadataField::Title("Draft".into()))
            .unwrap();
        scenario.pack.close().await;
        let Scenario {
            _tmp,
            data,
            path,
            pack,
            a,
            c,
            ..
        } = scenario;
        drop(pack);
        let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(8)).unwrap();
        file.write_all(&[0xff; 8]).unwrap();
        drop(file);

        let reopened = Arc::new(MediaPack::open(path.clone(), data.path()).await.unwrap());
        let before = reopened.header.read().unwrap().clone();
        reopened.save().await.unwrap();
        let header = reopened.header.read().unwrap().clone();
        assert_eq!(header.seq, before.seq + 1);
        assert!(header.index_offset >= before.index_end(), "appended");
        let media = engine_view(&path).unwrap().1;
        assert_eq!(media.keys().copied().collect::<Vec<_>>(), vec![a, c]);
        reopened.close().await;
    })
}

/// A compaction that fails (a full disk, here) leaves the pack exactly as it was, and nothing
/// beside it.
#[test]
fn a_failed_compaction_leaves_the_pack_as_it_was() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        let before = fs::read(&scenario.path).unwrap();
        failpoints::arm_failing_with(&scenario.path, Step::MediaWritten, || {
            std::io::Error::from_raw_os_error(libc::ENOSPC)
        });
        scenario
            .pack
            .compact(CompactWhen::Always, |_, _| {})
            .await
            .unwrap_err();

        assert_eq!(fs::read(&scenario.path).unwrap(), before);
        let leftovers = fs::read_dir(scenario.path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".rewrite-"))
            .collect::<Vec<_>>();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        compact(&scenario.pack).await;
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
        scenario.pack.close().await;
    })
}

/// A save never waits for a compaction: it cancels it, and the compaction leaves the pack alone.
#[test]
fn a_save_cancels_a_running_compaction() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        let before = fs::read(&scenario.path).unwrap();
        scenario
            .pack
            .session()
            .set_metadata(MetadataField::Title("Later".into()))
            .unwrap();

        let (started_tx, started_rx) = futures::channel::oneshot::channel::<()>();
        let started_tx = std::sync::Mutex::new(Some(started_tx));
        let gate = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let compaction = scenario.pack.compact(CompactWhen::Always, {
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
        let save = async {
            started_rx.await.unwrap();
            assert_eq!(fs::read(&scenario.path).unwrap(), before);
            let save = scenario.pack.save();
            let release = async {
                // The save cancels the compaction before it waits for the lock.
                futures_lite::future::yield_now().await;
                let (released, wake) = &*gate;
                *released.lock().unwrap() = true;
                wake.notify_all();
            };
            let (saved, ()) = futures::join!(save, release);
            saved
        };
        let (compacted, saved) = futures::join!(compaction, save);
        assert_eq!(compacted.unwrap(), Compacted::Cancelled);
        saved.unwrap();
        let (header, media) = engine_view(&scenario.path).unwrap();
        assert_eq!((header.seq, media), (3, scenario.new_state()));
        assert!(scenario.pack.is_saved());
        scenario.pack.close().await;
    })
}

/// Compaction works from the committed pack: unsaved edits stay unsaved, and the pack says what
/// it said before.
#[test]
fn compaction_leaves_unsaved_edits_unsaved() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        // Committed: A and C, with B and the first index as garbage. Draft: C deleted, renamed.
        scenario.pack.save().await.unwrap();
        scenario.pack.session().remove_files(&[scenario.c]).unwrap();
        scenario
            .pack
            .session()
            .set_metadata(MetadataField::Title("Draft".into()))
            .unwrap();
        compact(&scenario.pack).await;
        assert!(!scenario.pack.is_saved());
        assert_eq!(scenario.pack.title(), "Draft");
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
        // Undo can still bring C back from where the compaction moved it.
        scenario.pack.session().undo().unwrap();
        scenario.pack.session().undo().unwrap();
        let view = scenario.pack.get_view().unwrap();
        assert_eq!(view.get_file_data(scenario.c).await.unwrap().0, C);
        scenario.pack.save().await.unwrap();
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
        scenario.pack.close().await;
    })
}

/// Closing is usually the step before a pack is shared, so a compaction after it keeps almost
/// nothing.
#[test]
fn compacting_after_close_leaves_only_the_live_pack() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        scenario.pack.close().await;
        assert_eq!(
            scenario
                .pack
                .compact(CompactWhen::Closing, |_, _| {})
                .await
                .unwrap(),
            Compacted::Done
        );
        let header = engine_view(&scenario.path).unwrap().0;
        assert_eq!(
            header.index_offset,
            HEADER_SIZE as u64 + (A.len() + C.len()) as u64
        );
        assert_eq!(file_len(&scenario.path), header.index_end());
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
        assert_eq!(
            scenario
                .pack
                .compact(CompactWhen::Closing, |_, _| {})
                .await
                .unwrap(),
            Compacted::NotNeeded,
            "nothing more to drop"
        );
    })
}

/// A failed save cuts off only the index it wrote, at the end of the last append: the media
/// imported since the last commit, which is past the committed end, stays.
#[test]
fn a_failed_save_is_cut_off_at_the_tail_and_keeps_uncommitted_media() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        let committed = scenario.pack.header.read().unwrap().clone();
        failpoints::arm(&scenario.path, Step::IndexSynced, || {});
        scenario.pack.save().await.unwrap_err();

        assert_eq!(*scenario.pack.header.read().unwrap(), committed);
        assert_eq!(
            file_len(&scenario.path),
            committed.index_end() + C.len() as u64,
            "what the failed save appended is cut off, and C is kept"
        );
        let view = scenario.pack.get_view().unwrap();
        assert_eq!(view.get_file_data(scenario.c).await.unwrap().0, C);
        assert!(!scenario.pack.is_saved());

        scenario.pack.save().await.unwrap();
        let (header, media) = engine_view(&scenario.path).unwrap();
        assert_eq!(header.seq, committed.seq + 1);
        assert_eq!(header.index_offset, committed.index_end() + C.len() as u64);
        assert_eq!(media, scenario.new_state());
        scenario.pack.close().await;
    })
}

/// A failure after the header write (its final sync, say) may still have committed. The next
/// append must start after what the disk's header names, not the header in memory.
#[test]
fn a_save_that_fails_after_its_header_lands_continues_from_the_disk() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        failpoints::arm(&scenario.path, Step::HeaderWritten, || {});
        scenario.pack.save().await.unwrap_err();
        let on_disk = engine_view(&scenario.path).unwrap().0;
        assert_eq!(on_disk.seq, 2);
        assert_eq!(*scenario.pack.header.read().unwrap(), on_disk);

        scenario.pack.save().await.unwrap();
        let (header, media) = engine_view(&scenario.path).unwrap();
        assert_eq!(header.seq, 3);
        assert!(header.index_offset >= on_disk.index_end());
        assert_eq!(media, scenario.new_state());
        scenario.pack.close().await;
    })
}

#[test]
fn opening_removes_a_rewrite_a_crash_left_beside_the_pack() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.close().await;
        let abandoned = scenario
            .path
            .with_file_name(".scenario.lwpack.rewrite-abc123");
        let unrelated = scenario.path.with_file_name(".other.lwpack.rewrite-abc123");
        fs::write(&abandoned, b"half a pack").unwrap();
        fs::write(&unrelated, b"someone else's").unwrap();
        let Scenario {
            _tmp,
            data,
            path,
            pack,
            ..
        } = scenario;
        drop(pack);

        let reopened = Arc::new(MediaPack::open(path, data.path()).await.unwrap());
        assert!(!abandoned.exists());
        assert!(unrelated.exists(), "only this pack's rewrites");
        reopened.close().await;
    })
}

// ── Clearing garbage (plan step 4) ──

/// Whether every byte of `[start, end)` in the pack reads as zero.
fn zeroed(path: &Path, start: u64, end: u64) -> bool {
    let bytes = fs::read(path).unwrap();
    bytes[start as usize..end as usize].iter().all(|&b| b == 0)
}

/// An append replaces the committed index, and nothing reads the old one once the new header is
/// on disk, so it's cleared straight away. A compaction starts a new file, and the save after it
/// clears that file's index in turn.
#[test]
fn each_commit_clears_the_index_it_replaced() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        for round in 0..3 {
            let previous = scenario.pack.header.read().unwrap().clone();
            assert!(!zeroed(
                &scenario.path,
                previous.index_offset,
                previous.index_end()
            ));
            scenario
                .pack
                .session()
                .set_metadata(MetadataField::Title(format!("Round {round}")))
                .unwrap();
            scenario.pack.save().await.unwrap();
            assert!(
                zeroed(&scenario.path, previous.index_offset, previous.index_end()),
                "round {round}"
            );
            assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
            if round == 1 {
                compact(&scenario.pack).await;
            }
        }
        scenario.pack.close().await;
    })
}

/// Deleted media stays in the pack while undo can bring it back, and goes once the editor closes
/// and takes its history with it. What the committed index still references stays regardless,
/// even when the working copy has deleted it since.
#[test]
fn closing_clears_deleted_media_but_not_what_is_committed() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        assert!(
            file_contains(&scenario.path, B),
            "undo can still restore it"
        );

        // Deleted, but not saved: the committed index still has it.
        scenario.pack.session().remove_files(&[scenario.a]).unwrap();
        scenario.pack.close().await;

        assert!(!file_contains(&scenario.path, B));
        assert!(file_contains(&scenario.path, A));
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
        // Clearing doesn't change the file's logical size, only its content.
        let header = engine_view(&scenario.path).unwrap().0;
        assert_eq!(file_len(&scenario.path), header.index_end());
        drop(scenario.pack);

        // The draft (A deleted) is still there to reopen, and saves cleanly.
        let reopened = Arc::new(
            MediaPack::open(scenario.path.clone(), scenario.data.path())
                .await
                .unwrap(),
        );
        assert!(!reopened.is_saved());
        reopened.save().await.unwrap();
        assert_eq!(
            engine_view(&scenario.path).unwrap().1,
            BTreeMap::from([(scenario.c, C.to_vec())])
        );
        reopened.close().await;
    })
}

/// Deleting without saving creates no garbage: the deleted media is still committed.
#[test]
fn closing_without_saving_leaves_committed_deletions_alone() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.close().await;
        assert!(file_contains(&scenario.path, B));
        assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.old());
    })
}

/// A pack that's only opened and closed isn't written to, even with garbage in it: that waits for
/// the next commit.
#[test]
fn opening_and_closing_without_a_commit_leaves_the_file_untouched() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        // Leave garbage behind (the previous index is cleared, but an unsaved draft isn't), then
        // drop the draft's history by reopening.
        scenario.pack.close_and_discard().await;
        drop(scenario.pack);

        let before = fs::read(&scenario.path).unwrap();
        let modified = fs::metadata(&scenario.path).unwrap().modified().unwrap();
        let reopened = Arc::new(
            MediaPack::open(scenario.path.clone(), scenario.data.path())
                .await
                .unwrap(),
        );
        reopened.close().await;
        assert_eq!(fs::read(&scenario.path).unwrap(), before);
        assert_eq!(
            fs::metadata(&scenario.path).unwrap().modified().unwrap(),
            modified
        );
    })
}

/// Garbage from before this session (a crash between a commit and its clearing, say) is cleared
/// by the session's first commit.
#[test]
fn the_first_commit_of_a_session_clears_older_garbage() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        let header = scenario.pack.header.read().unwrap().clone();
        let expected = scenario.new_state();
        scenario.pack.close().await;
        drop(scenario.pack);

        // Put garbage back where B was, as an editor that crashed before clearing would leave it.
        let b_offset = {
            let bytes = fs::read(&scenario.path).unwrap();
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(&scenario.path)
                .unwrap();
            // B's bytes are zeros now; find the zero run between A and C.
            let a_at = offsets(&scenario.path)[&scenario.a] as usize;
            let start = a_at + A.len();
            assert!(bytes[start..start + B.len()].iter().all(|&b| b == 0));
            file.seek(SeekFrom::Start(start as u64)).unwrap();
            file.write_all(B).unwrap();
            start as u64
        };
        assert!(file_contains(&scenario.path, B));

        let reopened = Arc::new(
            MediaPack::open(scenario.path.clone(), scenario.data.path())
                .await
                .unwrap(),
        );
        reopened
            .session()
            .set_metadata(MetadataField::Title("Later".into()))
            .unwrap();
        reopened.save().await.unwrap();
        assert!(zeroed(&scenario.path, b_offset, b_offset + B.len() as u64));
        assert!(zeroed(
            &scenario.path,
            header.index_offset,
            header.index_end()
        ));
        assert_eq!(engine_view(&scenario.path).unwrap().1, expected);
        reopened.close().await;
    })
}

// ── Imports straight into the pack (`design/pack-storage.md`, plan step 7) ──────────────────

/// Imports `bytes` the way the import pipeline does: an encoded file handed to the pack.
async fn import(pack: &MediaPack, name: &str, bytes: &[u8]) -> Result<u64> {
    let path = pack.dir().join(format!("encoded-{name}"));
    fs::write(&path, bytes).unwrap();
    let encoded = shared::encode::EncodedFile {
        info: FileInfo::Audio { duration: 1.0 },
        thumbnail: None,
        path: path.clone(),
        artists: vec![],
        source_url: None,
    };
    let added = pack
        .add_file(encoded, Path::new(name), blake3::hash(bytes))
        .await?;
    assert!(
        !path.exists(),
        "the encoded copy goes once it's in the pack"
    );
    Ok(added.expect("new content").id)
}

/// Where the working copy has media `id` in the pack.
async fn place(pack: &MediaPack, id: u64) -> (u64, u64) {
    pack.db_execute(move |conn| {
        Ok(conn.query_row(
            "SELECT \"offset\", length FROM media WHERE id = ?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    })
    .await
    .unwrap()
}

const D: &[u8] = &[0xd4; 6000];
const E: &[u8] = &[0xe5; 4000];

#[test]
fn an_import_goes_into_the_pack_at_once_and_a_save_leaves_it_there() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        let end = committed_end(&scenario.pack.header.read().unwrap());

        let d = import(&scenario.pack, "d.opus", D).await.unwrap();
        assert_eq!(place(&scenario.pack, d).await, (end, D.len() as u64));
        assert_eq!(file_len(&scenario.path), end + D.len() as u64);
        assert!(!engine_view(&scenario.path).unwrap().1.contains_key(&d));
        let view = scenario.pack.get_view().unwrap();
        assert_eq!(view.get_file_data(d).await.unwrap().0, D);

        scenario.pack.save().await.unwrap();
        assert_eq!(offsets(&scenario.path)[&d], end, "the save didn't move it");
        assert_eq!(engine_view(&scenario.path).unwrap().1[&d], D);
        scenario.pack.close().await;
    })
}

/// The bytes are appended and synced before the working copy records them. A crash between the
/// two loses that one import and nothing else, and the next append writes over its bytes.
#[test]
fn a_crash_between_an_imports_bytes_and_its_row_loses_only_that_import() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        let image = tempdir().unwrap();
        failpoints::arm(&scenario.path, Step::MediaAppended, {
            let (pack, data, into) = (
                scenario.path.clone(),
                scenario.data.path().to_path_buf(),
                image.path().to_path_buf(),
            );
            move || crash_image(&pack, &data, &into)
        });
        let error = import(&scenario.pack, "d.opus", D).await.unwrap_err();
        assert!(format!("{error:#}").contains("failpoint"), "{error:#}");

        let crashed = image.path().join("pack.lwpack");
        let reopened = Arc::new(
            MediaPack::open(crashed.clone(), &image.path().join("data"))
                .await
                .unwrap(),
        );
        let ids: Vec<u64> = reopened
            .get_files()
            .await
            .unwrap()
            .iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(ids, vec![scenario.a, scenario.c]);
        let end = committed_end(&reopened.header.read().unwrap());
        let e = import(&reopened, "e.opus", E).await.unwrap();
        assert_eq!(
            place(&reopened, e).await.0,
            end,
            "written over the lost import"
        );
        reopened.save().await.unwrap();
        let mut expected = scenario.new_state();
        expected.insert(e, E.to_vec());
        assert_eq!(engine_view(&crashed).unwrap().1, expected);
        reopened.close().await;

        // The process that hit the failure carries on the same way.
        let e = import(&scenario.pack, "e.opus", E).await.unwrap();
        assert_eq!(
            place(&scenario.pack, e).await.0,
            committed_end(&scenario.pack.header.read().unwrap())
        );
        scenario.pack.close().await;
    })
}

/// An import that isn't saved yet is in the pack, so a compaction carries it into the new file.
/// If the editor stops between the rename and taking in the new offsets, reopening applies the
/// ones the compaction stashed.
#[test]
fn a_compaction_carries_unsaved_imports_even_through_a_crash_after_its_rename() {
    smol::block_on(async {
        for crash in [false, true] {
            let scenario = Scenario::new().await;
            scenario.pack.save().await.unwrap();
            let d = import(&scenario.pack, "d.opus", D).await.unwrap();
            let image = tempdir().unwrap();
            if crash {
                failpoints::arm(&scenario.path, Step::Renamed, {
                    let (pack, data, into) = (
                        scenario.path.clone(),
                        scenario.data.path().to_path_buf(),
                        image.path().to_path_buf(),
                    );
                    move || crash_image(&pack, &data, &into)
                });
                scenario
                    .pack
                    .compact(CompactWhen::Always, |_, _| {})
                    .await
                    .unwrap_err();
            } else {
                compact(&scenario.pack).await;
            }
            let (pack, owned) = if crash {
                let crashed = image.path().join("pack.lwpack");
                let reopened = Arc::new(
                    MediaPack::open(crashed, &image.path().join("data"))
                        .await
                        .unwrap(),
                );
                (None, Some(reopened))
            } else {
                (Some(&scenario.pack), None)
            };
            let pack = pack.or(owned.as_ref()).unwrap();
            let header = pack.header.read().unwrap().clone();
            assert_eq!(header.seq, 3, "crash {crash}");
            // Committed A and C, then the uncommitted B (undo can restore it) and D, then the index.
            assert_eq!(
                header.index_offset,
                HEADER_SIZE as u64 + (A.len() + C.len() + B.len() + D.len()) as u64,
                "crash {crash}"
            );
            let view = pack.get_view().unwrap();
            assert_eq!(view.get_file_data(d).await.unwrap().0, D, "crash {crash}");
            pack.save().await.unwrap();
            let path = pack.path().unwrap().to_path_buf();
            assert_eq!(engine_view(&path).unwrap().1[&d], D, "crash {crash}");
            pack.close().await;
            if let Some(owned) = owned {
                drop(owned);
                scenario.pack.close().await;
            }
        }
    })
}

/// A commit whose header landed but whose working-copy update didn't (a crash right after the
/// header write) leaves rows for media imported while it ran, which its index doesn't have.
/// Reopening takes the commit in without losing them.
#[test]
fn an_import_made_during_a_save_survives_a_crash_after_its_header() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data = tempdir().unwrap();
        let path = tmp.path().join("during.lwpack");
        let pack = new_test_pack(&path, data.path(), "During").await;
        let a = import(&pack, "a.opus", A).await.unwrap();
        pack.save().await.unwrap();
        pack.session()
            .set_metadata(MetadataField::Title("Renamed".into()))
            .unwrap();

        let (exported_tx, exported_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        failpoints::observe(&path, Step::MediaWritten, move || {
            exported_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        let image = tempdir().unwrap();
        failpoints::arm(&path, Step::HeaderWritten, {
            let (pack, data, into) = (
                path.clone(),
                data.path().to_path_buf(),
                image.path().to_path_buf(),
            );
            move || crash_image(&pack, &data, &into)
        });
        let save = smol::spawn({
            let pack = pack.clone();
            async move { pack.save().await }
        });
        blocking::unblock(move || exported_rx.recv().unwrap()).await;
        let e = import(&pack, "e.opus", E).await.unwrap();
        release_tx.send(()).unwrap();
        save.await.unwrap_err();

        let crashed = image.path().join("pack.lwpack");
        let (header, committed) = engine_view(&crashed).unwrap();
        assert_eq!(header.seq, 2);
        assert_eq!(committed.keys().copied().collect::<Vec<_>>(), vec![a]);
        let reopened = Arc::new(
            MediaPack::open(crashed.clone(), &image.path().join("data"))
                .await
                .unwrap(),
        );
        assert!(!reopened.discarded_stale_draft());
        let view = reopened.get_view().unwrap();
        assert_eq!(view.get_file_data(e).await.unwrap().0, E);
        reopened.save().await.unwrap();
        assert_eq!(engine_view(&crashed).unwrap().1[&e], E);
        reopened.close().await;
        pack.close().await;
    })
}

/// Throwing a draft away throws away what it imported: cut off past the committed end.
#[test]
fn discarding_a_draft_cuts_off_what_it_imported() {
    smol::block_on(async {
        let scenario = Scenario::new().await;
        scenario.pack.save().await.unwrap();
        let committed = scenario.pack.header.read().unwrap().clone();
        import(&scenario.pack, "d.opus", D).await.unwrap();
        assert!(file_contains(&scenario.path, D));
        scenario.pack.close_and_discard().await;
        assert_eq!(file_len(&scenario.path), committed.index_end());
        assert!(!file_contains(&scenario.path, D));
        assert_eq!(engine_view(&scenario.path).unwrap().0, committed);
    })
}

/// An untitled draft has a pack of its own in its folder, which imports go into and recovery
/// reads from. Its first save commits there and moves that file into place.
#[test]
fn an_untitled_draft_imports_into_its_own_pack_and_its_first_save_moves_it() {
    smol::block_on(async {
        let (tmp, data) = (tempdir().unwrap(), tempdir().unwrap());
        let draft = Arc::new(
            MediaPack::new_unsaved(data.path(), "Untitled", None)
                .await
                .unwrap(),
        );
        let id = draft.draft_id().unwrap();
        let d = import(&draft, "d.opus", D).await.unwrap();
        assert_eq!(place(&draft, d).await, (HEADER_SIZE as u64, D.len() as u64));
        let draft_file = draft.dir().join("draft.lwpack");
        assert!(file_contains(&draft_file, D));
        draft.close().await;
        drop(draft);

        let recovered = Arc::new(MediaPack::recover_unsaved(data.path(), id).await.unwrap());
        let view = recovered.get_view().unwrap();
        assert_eq!(view.get_file_data(d).await.unwrap().0, D);
        let e = import(&recovered, "e.opus", E).await.unwrap();
        assert_eq!(
            place(&recovered, e).await.0,
            HEADER_SIZE as u64 + D.len() as u64
        );

        let path = tmp.path().join("first.lwpack");
        let saved = recovered.save_as(&path, |_, _| {}).await.unwrap().unwrap();
        recovered.close().await;
        drop(recovered);
        assert!(!draft_file.exists(), "moved, not copied");
        let (header, media) = engine_view(&path).unwrap();
        assert_eq!(header.seq, 1);
        assert_eq!(offsets(&path)[&d], HEADER_SIZE as u64, "nothing moved");
        assert_eq!(media[&d], D);
        assert_eq!(media[&e], E);
        assert!(saved.is_saved());
        saved.close().await;
    })
}
