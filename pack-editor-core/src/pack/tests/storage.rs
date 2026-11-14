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
    pack: MediaPack,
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
        pack.save(|_, _| {}).await.unwrap();

        let c = insert_staged_audio(&pack, C).await;
        pack.remove_files(vec![b]).await.unwrap();
        pack.set_metadata_name("After".into(), "Rename".into())
            .await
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
        .save(|_, _| {})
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
    let reopened = MediaPack::open(crashed.clone(), &image.path().join("data"))
        .await
        .unwrap();
    assert_eq!(reopened.name(), "After", "{label}");
    assert!(!reopened.is_saved().await, "{label}");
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
    reopened.save(|_, _| {}).await.unwrap();
    assert_eq!(
        engine_view(&crashed).unwrap().1,
        scenario.new_state(),
        "{label}: saving after reopening"
    );
    reopened.close().await;

    // The failing process itself carries on.
    scenario.pack.save(|_, _| {}).await.unwrap();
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
///   copy records the old offsets, which reopening rebuilds from the new index), and saving it
///   commits the draft;
/// - before the rename, the process that hit the failure carries on and compacts again.
async fn compaction_crash_at(step: Step, expect: Expect) {
    let scenario = Scenario::new().await;
    scenario.pack.save(|_, _| {}).await.unwrap();
    scenario
        .pack
        .set_metadata_name("Draft".into(), "Rename".into())
        .await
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
        assert!(!file_contains(&crashed, B), "{label}: compacted");
    }

    let reopened = MediaPack::open(crashed.clone(), &image.path().join("data"))
        .await
        .unwrap();
    assert_eq!(reopened.name(), "Draft", "{label}");
    assert!(!reopened.is_saved().await, "{label}");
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
    reopened.save(|_, _| {}).await.unwrap();
    assert_eq!(
        engine_view(&crashed).unwrap().1,
        scenario.new_state(),
        "{label}: saving after reopening"
    );
    assert_eq!(reopened.metadata().name, "Draft");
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
            !scenario.pack.is_saved().await,
            "{label}: the draft is still a draft"
        );
    }
    scenario.pack.close().await;
}

#[tokio::test]
async fn a_crash_at_any_step_of_an_append_leaves_the_old_pack_or_the_new_one() {
    for &(step, expect) in APPEND_CRASHES {
        crash_at(step, expect).await;
    }
}

#[tokio::test]
async fn a_crash_at_any_step_of_a_compaction_leaves_the_pack_compacted_or_not() {
    for &(step, expect) in COMPACTION_CRASHES {
        compaction_crash_at(step, expect).await;
    }
}

#[tokio::test]
async fn an_append_leaves_committed_media_where_it_was() {
    let scenario = Scenario::new().await;
    let before = offsets(&scenario.path);
    let committed_end = committed_end(&scenario.pack.header.read().unwrap());
    let len_before = file_len(&scenario.path);

    scenario.pack.save(|_, _| {}).await.unwrap();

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
}

/// The point of not copying deleted media out on an append: undo reads it straight back from the
/// pack, and the next save points the index at it where it already is.
#[tokio::test]
async fn undoing_a_deletion_after_an_append_reads_the_bytes_from_the_pack() {
    let scenario = Scenario::new().await;
    let b_offset = offsets(&scenario.path)[&scenario.b];
    scenario.pack.save(|_, _| {}).await.unwrap();

    // Undo the rename, then the deletion.
    scenario.pack.undo().await.unwrap();
    scenario.pack.undo().await.unwrap();
    let view = scenario.pack.get_view().unwrap();
    assert_eq!(view.get_file_data(scenario.b).await.unwrap().0, B);

    scenario.pack.save(|_, _| {}).await.unwrap();
    assert_eq!(offsets(&scenario.path)[&scenario.b], b_offset);
    assert_eq!(engine_view(&scenario.path).unwrap().1[&scenario.b], B);
    scenario.pack.close().await;
}

/// A compaction drops deleted media from the pack, so it copies out what undo can still restore.
#[tokio::test]
async fn a_compaction_copies_out_deleted_media_that_undo_can_still_restore() {
    let scenario = Scenario::new().await;
    scenario.pack.save(|_, _| {}).await.unwrap();
    compact(&scenario.pack).await;
    assert!(!file_contains(&scenario.path, B), "the compaction drops it");
    assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());

    scenario.pack.undo().await.unwrap();
    scenario.pack.undo().await.unwrap();
    let view = scenario.pack.get_view().unwrap();
    assert_eq!(view.get_file_data(scenario.b).await.unwrap().0, B);
    scenario.pack.save(|_, _| {}).await.unwrap();
    assert_eq!(engine_view(&scenario.path).unwrap().1[&scenario.b], B);
    scenario.pack.close().await;
}

/// A running session reads the pack through a handle it opened once, with the offsets from the
/// index it read then. Appends never move what it reads, and a compaction replaces the file
/// rather than writing over it, so the session keeps reading the right bytes either way.
#[tokio::test]
async fn a_reader_keeps_its_view_through_appends_and_a_compaction() {
    let scenario = Scenario::new().await;
    let mut reader = fs::File::open(&scenario.path).unwrap();
    let b_offset = offsets(&scenario.path)[&scenario.b];
    let read_b = |reader: &mut fs::File| {
        let mut bytes = vec![0; B.len()];
        reader.seek(SeekFrom::Start(b_offset)).unwrap();
        reader.read_exact(&mut bytes).unwrap();
        bytes
    };

    scenario.pack.save(|_, _| {}).await.unwrap();
    assert_eq!(read_b(&mut reader), B, "after an append");

    compact(&scenario.pack).await;
    assert!(!file_contains(&scenario.path, B));
    assert_eq!(read_b(&mut reader), B, "after a compaction");
    scenario.pack.close().await;
}

/// Saves only ever append, however much garbage piles up. Shedding it is compaction's job, which
/// an idle editor only does once there's enough of it.
#[tokio::test]
async fn saves_append_and_idle_compaction_waits_for_enough_garbage() {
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
    pack.set_pack_data("edit", vec![0]).await.unwrap();
    pack.save(|_, _| {}).await.unwrap();
    let first = offsets(&path);

    // Garbage is now just the first index: not worth it.
    pack.set_pack_data("edit", vec![1]).await.unwrap();
    pack.save(|_, _| {}).await.unwrap();
    assert_eq!(
        pack.compact(CompactWhen::Idle, |_, _| {}).await.unwrap(),
        Compacted::NotNeeded
    );
    assert_eq!(pack.header.read().unwrap().seq, 2);

    // Half the media deleted: the save still appends, and now idle compaction is worth it.
    pack.remove_files(vec![ids[0], ids[1]]).await.unwrap();
    pack.save(|_, _| {}).await.unwrap();
    let header = pack.header.read().unwrap().clone();
    assert_eq!(header.seq, 3);
    assert_eq!(
        offsets(&path)[&ids[2]],
        first[&ids[2]],
        "appended: nothing moved"
    );
    assert!(header.index_offset > HEADER_SIZE as u64 + 4 * SIZE as u64);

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
    // Undo still brings the deleted media back: the compaction copied it out first.
    pack.undo().await.unwrap();
    let restored = pack.get_view().unwrap();
    assert_eq!(
        restored.get_file_data(ids[0]).await.unwrap().0,
        vec![0; SIZE]
    );
    pack.save(|_, _| {}).await.unwrap();
    assert_eq!(engine_view(&path).unwrap().1.len(), 4);
    pack.close().await;
}

/// A torn header is repaired on open. Garbage is worked out afresh from the index each time, so
/// nothing about the repair needs special handling: the next save appends as usual.
#[tokio::test]
async fn a_repaired_header_still_saves_by_appending() {
    let scenario = Scenario::new().await;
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

    let reopened = MediaPack::open(path.clone(), data.path()).await.unwrap();
    let before = reopened.header.read().unwrap().clone();
    reopened.save(|_, _| {}).await.unwrap();
    let header = reopened.header.read().unwrap().clone();
    assert_eq!(header.seq, before.seq + 1);
    assert!(header.index_offset >= before.index_end(), "appended");
    let media = engine_view(&path).unwrap().1;
    assert_eq!(media.keys().copied().collect::<Vec<_>>(), vec![a, c]);
    reopened.close().await;
}

/// A compaction that fails (a full disk, here) leaves the pack exactly as it was, and nothing
/// beside it.
#[tokio::test]
async fn a_failed_compaction_leaves_the_pack_as_it_was() {
    let scenario = Scenario::new().await;
    scenario.pack.save(|_, _| {}).await.unwrap();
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
}

/// A save never waits for a compaction: it cancels it, and the compaction leaves the pack alone.
#[tokio::test]
async fn a_save_cancels_a_running_compaction() {
    let scenario = Scenario::new().await;
    scenario.pack.save(|_, _| {}).await.unwrap();
    let before = fs::read(&scenario.path).unwrap();
    scenario
        .pack
        .set_metadata_name("Later".into(), "Rename".into())
        .await
        .unwrap();

    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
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
        let save = scenario.pack.save(|_, _| {});
        let release = async {
            // The save cancels the compaction before it waits for the lock.
            tokio::task::yield_now().await;
            let (released, wake) = &*gate;
            *released.lock().unwrap() = true;
            wake.notify_all();
        };
        let (saved, ()) = tokio::join!(save, release);
        saved
    };
    let (compacted, saved) = tokio::join!(compaction, save);
    assert_eq!(compacted.unwrap(), Compacted::Cancelled);
    saved.unwrap();
    let (header, media) = engine_view(&scenario.path).unwrap();
    assert_eq!((header.seq, media), (3, scenario.new_state()));
    assert!(scenario.pack.is_saved().await);
    scenario.pack.close().await;
}

/// Compaction works from the committed pack: unsaved edits stay unsaved, and the pack says what
/// it said before.
#[tokio::test]
async fn compaction_leaves_unsaved_edits_unsaved() {
    let scenario = Scenario::new().await;
    // Committed: A and C, with B and the first index as garbage. Draft: C deleted, renamed.
    scenario.pack.save(|_, _| {}).await.unwrap();
    scenario.pack.remove_files(vec![scenario.c]).await.unwrap();
    scenario
        .pack
        .set_metadata_name("Draft".into(), "Rename".into())
        .await
        .unwrap();
    compact(&scenario.pack).await;
    assert!(!scenario.pack.is_saved().await);
    assert_eq!(scenario.pack.name(), "Draft");
    assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
    // Undo can still bring C back from where the compaction moved it.
    scenario.pack.undo().await.unwrap();
    scenario.pack.undo().await.unwrap();
    let view = scenario.pack.get_view().unwrap();
    assert_eq!(view.get_file_data(scenario.c).await.unwrap().0, C);
    scenario.pack.save(|_, _| {}).await.unwrap();
    assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
    scenario.pack.close().await;
}

/// Closing is usually the step before a pack is shared, so a compaction after it keeps almost
/// nothing.
#[tokio::test]
async fn compacting_after_close_leaves_only_the_live_pack() {
    let scenario = Scenario::new().await;
    scenario.pack.save(|_, _| {}).await.unwrap();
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
}

#[tokio::test]
async fn a_failed_append_is_cut_off_and_the_next_save_starts_from_the_committed_end() {
    let scenario = Scenario::new().await;
    let committed = scenario.pack.header.read().unwrap().clone();
    failpoints::arm(&scenario.path, Step::IndexSynced, || {});
    scenario.pack.save(|_, _| {}).await.unwrap_err();

    assert_eq!(*scenario.pack.header.read().unwrap(), committed);
    assert_eq!(
        file_len(&scenario.path),
        committed.index_end(),
        "what the failed save appended is cut off"
    );
    assert!(!scenario.pack.is_saved().await);

    scenario.pack.save(|_, _| {}).await.unwrap();
    let (header, media) = engine_view(&scenario.path).unwrap();
    assert_eq!(header.seq, committed.seq + 1);
    assert_eq!(header.index_offset, committed.index_end() + C.len() as u64);
    assert_eq!(media, scenario.new_state());
    scenario.pack.close().await;
}

/// A failure after the header write (its final sync, say) may still have committed. The next
/// append must start after what the disk's header names, not the header in memory.
#[tokio::test]
async fn a_save_that_fails_after_its_header_lands_continues_from_the_disk() {
    let scenario = Scenario::new().await;
    failpoints::arm(&scenario.path, Step::HeaderWritten, || {});
    scenario.pack.save(|_, _| {}).await.unwrap_err();
    let on_disk = engine_view(&scenario.path).unwrap().0;
    assert_eq!(on_disk.seq, 2);
    assert_eq!(*scenario.pack.header.read().unwrap(), on_disk);

    scenario.pack.save(|_, _| {}).await.unwrap();
    let (header, media) = engine_view(&scenario.path).unwrap();
    assert_eq!(header.seq, 3);
    assert!(header.index_offset >= on_disk.index_end());
    assert_eq!(media, scenario.new_state());
    scenario.pack.close().await;
}

#[tokio::test]
async fn opening_removes_a_rewrite_a_crash_left_beside_the_pack() {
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

    let reopened = MediaPack::open(path, data.path()).await.unwrap();
    assert!(!abandoned.exists());
    assert!(unrelated.exists(), "only this pack's rewrites");
    reopened.close().await;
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
#[tokio::test]
async fn each_commit_clears_the_index_it_replaced() {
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
            .set_metadata_name(format!("Round {round}"), "Rename".into())
            .await
            .unwrap();
        scenario.pack.save(|_, _| {}).await.unwrap();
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
}

/// Deleted media stays in the pack while undo can bring it back, and goes once the editor closes
/// and takes its history with it. What the committed index still references stays regardless,
/// even when the working copy has deleted it since.
#[tokio::test]
async fn closing_clears_deleted_media_but_not_what_is_committed() {
    let scenario = Scenario::new().await;
    scenario.pack.save(|_, _| {}).await.unwrap();
    assert!(
        file_contains(&scenario.path, B),
        "undo can still restore it"
    );

    // Deleted, but not saved: the committed index still has it.
    scenario.pack.remove_files(vec![scenario.a]).await.unwrap();
    scenario.pack.close().await;

    assert!(!file_contains(&scenario.path, B));
    assert!(file_contains(&scenario.path, A));
    assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.new_state());
    // Clearing doesn't change the file's logical size, only its content.
    let header = engine_view(&scenario.path).unwrap().0;
    assert_eq!(file_len(&scenario.path), header.index_end());
    drop(scenario.pack);

    // The draft (A deleted) is still there to reopen, and saves cleanly.
    let reopened = MediaPack::open(scenario.path.clone(), scenario.data.path())
        .await
        .unwrap();
    assert!(!reopened.is_saved_now());
    reopened.save(|_, _| {}).await.unwrap();
    assert_eq!(
        engine_view(&scenario.path).unwrap().1,
        BTreeMap::from([(scenario.c, C.to_vec())])
    );
    reopened.close().await;
}

/// Deleting without saving creates no garbage: the deleted media is still committed.
#[tokio::test]
async fn closing_without_saving_leaves_committed_deletions_alone() {
    let scenario = Scenario::new().await;
    scenario.pack.close().await;
    assert!(file_contains(&scenario.path, B));
    assert_eq!(engine_view(&scenario.path).unwrap().1, scenario.old());
}

/// A pack that's only opened and closed isn't written to, even with garbage in it: that waits for
/// the next commit.
#[tokio::test]
async fn opening_and_closing_without_a_commit_leaves_the_file_untouched() {
    let scenario = Scenario::new().await;
    scenario.pack.save(|_, _| {}).await.unwrap();
    // Leave garbage behind (the previous index is cleared, but an unsaved draft isn't), then
    // drop the draft's history by reopening.
    scenario.pack.close_and_discard().await;
    drop(scenario.pack);

    let before = fs::read(&scenario.path).unwrap();
    let modified = fs::metadata(&scenario.path).unwrap().modified().unwrap();
    let reopened = MediaPack::open(scenario.path.clone(), scenario.data.path())
        .await
        .unwrap();
    reopened.close().await;
    assert_eq!(fs::read(&scenario.path).unwrap(), before);
    assert_eq!(
        fs::metadata(&scenario.path).unwrap().modified().unwrap(),
        modified
    );
}

/// Garbage from before this session (a crash between a commit and its clearing, say) is cleared
/// by the session's first commit.
#[tokio::test]
async fn the_first_commit_of_a_session_clears_older_garbage() {
    let scenario = Scenario::new().await;
    scenario.pack.save(|_, _| {}).await.unwrap();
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

    let reopened = MediaPack::open(scenario.path.clone(), scenario.data.path())
        .await
        .unwrap();
    reopened
        .set_metadata_name("Later".into(), "Rename".into())
        .await
        .unwrap();
    reopened.save(|_, _| {}).await.unwrap();
    assert!(zeroed(&scenario.path, b_offset, b_offset + B.len() as u64));
    assert!(zeroed(
        &scenario.path,
        header.index_offset,
        header.index_end()
    ));
    assert_eq!(engine_view(&scenario.path).unwrap().1, expected);
    reopened.close().await;
}
