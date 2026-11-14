//! The save pipeline: snapshots, generations, in-place compaction, and recovery.

use std::sync::{Condvar, Mutex};

use rusqlite::params;
use shared::pack::{read_index, Metadata, HEADER_SIZE};
use tempfile::tempdir;

use super::*;
use rusqlite::TransactionBehavior;
use shared::encode::EncodedFile;
use std::{
    io::{Seek, SeekFrom, Write},
    time::Duration,
};

#[tokio::test]
async fn draft_lock_blocks_concurrent_recovery_and_normal_close_preserves_the_draft() {
    let data = tempdir().unwrap();
    let pack = MediaPack::new_unsaved(data.path(), "Locked draft")
        .await
        .unwrap();
    let id = pack.id();
    let dir = pack.dir().to_path_buf();
    let lock_path = draft_lock_path(data.path(), id);

    assert!(lock_path.is_file());
    assert!(!dir.join(".lock").exists());

    assert!(MediaPack::recover_unsaved(data.path(), id).await.is_err());
    assert!(MediaPack::remove_recoverable_draft(data.path(), id).is_err());
    assert!(dir.join("UNSAVED").is_file());

    pack.close().await;
    drop(pack);
    assert!(dir.join("UNSAVED").is_file());
    assert!(!lock_path.exists());

    let recovered = MediaPack::recover_unsaved(data.path(), id).await.unwrap();
    assert!(lock_path.is_file());
    recovered.close_and_discard().await;
    drop(recovered);
    assert!(!dir.exists());
    assert!(!lock_path.exists());
}

#[tokio::test]
async fn destinationless_pack_uses_its_generated_id_on_first_save() {
    let output = tempdir().unwrap();
    let data = tempdir().unwrap();
    let pack = MediaPack::new_unsaved(data.path(), "Untitled Pack")
        .await
        .unwrap();
    let id = pack.header.read().unwrap().id;
    assert!(pack.path().is_none());
    assert!(pack.dir().ends_with(id.to_string()));

    let destination = output.path().join("first-save.lwpack");
    let opened = pack
        .save_as(&destination, |_, _| {})
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened.header.read().unwrap().id, id);
    assert_eq!(opened.path(), Some(destination.as_path()));
    assert!(destination.is_file());
}

#[tokio::test]
async fn reopening_reconciles_a_generation_committed_before_the_working_db() {
    let output = tempdir().unwrap();
    let data = tempdir().unwrap();
    let path = output.path().join("generation-recovery.lwpack");
    let pack = new_test_pack(&path, data.path(), "Generation recovery").await;
    let bytes = b"generation recovery bytes";
    let id = insert_staged_audio(&pack, bytes).await;
    pack.save(|_, _| {}).await.unwrap();
    pack.set_metadata(&Metadata {
        name: "Unsaved metadata".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    pack.db_execute(move |conn| {
        conn.execute(
            "UPDATE pack_media SET generation_id = 'stale', \"offset\" = 999999 WHERE media_id = ?",
            [id],
        )?;
        conn.execute(
            "UPDATE editor_state SET archive_generation = 'stale' WHERE singleton = 1",
            [],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    pack.close().await;
    drop(pack);

    let reopened = MediaPack::open(path, data.path()).await.unwrap();
    assert_eq!(reopened.name(), "Unsaved metadata");
    assert_eq!(
        reopened
            .get_view()
            .unwrap()
            .get_file_data(id)
            .await
            .unwrap()
            .0,
        bytes
    );
    let generation: (String, String) = reopened
        .db_execute(move |conn| {
            conn.query_row(
                "SELECT p.generation_id, e.archive_generation FROM pack_media p
                 CROSS JOIN editor_state e WHERE p.media_id = ? AND e.singleton = 1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(generation.0, generation.1);
    assert_ne!(generation.0, "stale");
}

#[tokio::test]
async fn destinationless_pack_can_be_recovered_from_its_working_directory() {
    let data = tempdir().unwrap();
    let pack = MediaPack::new_unsaved(data.path(), "Crash draft")
        .await
        .unwrap();
    let id = pack.id();
    pack.close().await;
    drop(pack);

    let recovered = MediaPack::recover_unsaved(data.path(), id).await.unwrap();
    assert_eq!(recovered.name(), "Crash draft");
    assert_eq!(recovered.id(), id);
    assert!(recovered.path().is_none());
    assert!(!recovered.is_saved().await);
}

#[tokio::test]
async fn save_and_reopen_preserves_metadata() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("test.lwpack");

    let pack = new_test_pack(&pack_path, data_dir.path(), "My Pack").await;
    pack.save(|_, _| {}).await.unwrap();
    pack.close().await;
    drop(pack);

    let pack2 = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    assert_eq!(pack2.name(), "My Pack");
    assert!(pack2.is_saved().await);
}

#[tokio::test]
async fn granular_metadata_edits_are_independent_undo_entries() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("metadata-fields.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Original").await;

    pack.set_metadata_name("Renamed".into(), "Edit pack name".into())
        .await
        .unwrap();
    pack.set_metadata_creator(Some("Creator".into()), "Edit pack creator".into())
        .await
        .unwrap();
    assert_eq!(pack.metadata().name, "Renamed");
    assert_eq!(pack.metadata().creator.as_deref(), Some("Creator"));

    pack.undo().await.unwrap();
    assert_eq!(pack.metadata().name, "Renamed");
    assert_eq!(pack.metadata().creator, None);

    pack.undo().await.unwrap();
    assert_eq!(pack.metadata().name, "Original");
}

/// Pauses `pack`'s next save just after it has exported its index, runs `edit` there (while the
/// save, on a task of its own, waits), and finishes the save.
async fn edit_after_export<F, Fut>(pack: &Arc<MediaPack>, path: &Path, edit: F)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (exported_tx, exported_rx) = std::sync::mpsc::channel::<()>();
    let (edited_tx, edited_rx) = std::sync::mpsc::channel::<()>();
    crate::pack::failpoints::observe(
        path,
        crate::pack::failpoints::Step::MediaWritten,
        move || {
            exported_tx.send(()).unwrap();
            edited_rx.recv().unwrap();
        },
    );
    let save = tokio::spawn({
        let pack = pack.clone();
        async move { pack.save(|_, _| {}).await }
    });
    tokio::task::spawn_blocking(move || exported_rx.recv().unwrap())
        .await
        .unwrap();
    edit().await;
    edited_tx.send(()).unwrap();
    save.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_after_the_export_stays_out_of_that_commit_and_dirty() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("snapshot.lwpack");
    let pack = Arc::new(new_test_pack(&pack_path, data_dir.path(), "Before snapshot").await);
    insert_staged_audio(&pack, &vec![7; 2 * 1024 * 1024]).await;

    edit_after_export(&pack, &pack_path, || async {
        // Never refused: a save holds nothing an edit needs.
        drop(
            pack.try_edit_guard()
                .expect("an edit during a save is refused"),
        );
        pack.set_metadata(&Metadata {
            name: "Edited while saving".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    })
    .await;

    assert!(
        !pack.is_saved().await,
        "an edit after the export must remain dirty"
    );
    assert_eq!(pack.name(), "Edited while saving");
    let (_, db_buf) = read_index(fs::File::open(&pack_path).unwrap()).unwrap();
    let db_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(db_file.path(), db_buf).unwrap();
    let connection = rusqlite::Connection::open(db_file.path()).unwrap();
    assert_eq!(Metadata::read(&connection).unwrap().name, "Before snapshot");

    // The next save commits it.
    pack.save(|_, _| {}).await.unwrap();
    assert!(pack.is_saved().await);
    assert_eq!(engine_view(&pack_path).unwrap().1.len(), 1);
    let (_, db_buf) = read_index(fs::File::open(&pack_path).unwrap()).unwrap();
    std::fs::write(db_file.path(), db_buf).unwrap();
    let connection = rusqlite::Connection::open(db_file.path()).unwrap();
    assert_eq!(
        Metadata::read(&connection).unwrap().name,
        "Edited while saving"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_staged_after_the_export_waits_for_the_next_save() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("staged.lwpack");
    let pack = Arc::new(new_test_pack(&pack_path, data_dir.path(), "Staged").await);
    let first = insert_staged_audio(&pack, &[1; 5000]).await;
    let mut late = None;
    edit_after_export(&pack, &pack_path, || async {
        late = Some(insert_staged_audio(&pack, &[2; 7000]).await);
        pack.mark_unsaved().await.unwrap();
    })
    .await;
    let late = late.unwrap();

    // Committed without it, and the working copy still has it loose.
    assert!(!pack.is_saved().await);
    let committed = engine_view(&pack_path).unwrap().1;
    assert_eq!(committed.keys().copied().collect::<Vec<_>>(), vec![first]);
    let view = pack.get_view().unwrap();
    assert_eq!(view.get_file_data(late).await.unwrap().0, vec![2; 7000]);

    pack.save(|_, _| {}).await.unwrap();
    assert!(pack.is_saved().await);
    let committed = engine_view(&pack_path).unwrap().1;
    assert_eq!(committed[&first], vec![1; 5000]);
    assert_eq!(committed[&late], vec![2; 7000]);
    assert!(
        fs::read_dir(pack.dir().join("media"))
            .unwrap()
            .next()
            .is_none(),
        "loose copies go once their files are committed"
    );
}

#[tokio::test]
async fn discard_waits_for_an_in_flight_generation_save() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("discard-save-race.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Discard race").await;
    insert_staged_audio(&pack, b"initial").await;
    pack.save(|_, _| {}).await.unwrap();
    insert_staged_audio(&pack, &vec![3; 4 * 1024 * 1024]).await;
    pack.mark_unsaved().await.unwrap();

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let save = pack.save({
        let started_tx = started_tx.clone();
        move |_, _| {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    });
    let discard = async {
        started_rx.await.unwrap();
        pack.discard_changes().await.unwrap();
    };
    let (save_result, ()) = tokio::join!(save, discard);
    save_result.unwrap();

    assert!(pack.is_saved().await);
    for file in pack.get_files().await.unwrap() {
        pack.get_view()
            .unwrap()
            .get_file_data(file.id)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn removing_loose_media_during_save_keeps_undo_bytes_alive() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("snapshot-remove.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Snapshot remove").await;
    let bytes = vec![9; 2 * 1024 * 1024];
    let path = pack.dir.join("media").join("snapshot-remove.opus");
    tokio::fs::write(&path, &bytes).await.unwrap();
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

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let save = pack.save({
        let started_tx = started_tx.clone();
        move |_, _| {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    });
    let remove = async {
        started_rx.await.unwrap();
        pack.remove_files(vec![media.id]).await.unwrap();
    };
    let (save_result, ()) = tokio::join!(save, remove);
    save_result.unwrap();

    assert!(!pack.is_saved().await);
    pack.undo().await.unwrap();
    let (restored, _) = pack
        .get_view()
        .unwrap()
        .get_file_data(media.id)
        .await
        .unwrap();
    assert_eq!(restored, bytes);
}

#[tokio::test]
async fn a_compaction_does_not_block_archive_previews_while_copying() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("generation-preview.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Generation preview").await;
    let first = insert_staged_audio(&pack, &[1; 1024]).await;
    let second_bytes = vec![2; 2 * 1024 * 1024];
    let second = insert_staged_audio(&pack, &second_bytes).await;
    pack.save(|_, _| {}).await.unwrap();
    pack.remove_files(vec![first]).await.unwrap();
    pack.save(|_, _| {}).await.unwrap();

    let view = pack.get_view().unwrap();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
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
        tokio::time::timeout(Duration::from_secs(10), started_rx)
            .await
            .expect("the compaction reports progress while it copies")
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), view.get_file_data(second)).await;
        let (released, wake) = &*gate;
        *released.lock().unwrap() = true;
        wake.notify_all();
        let data = result
            .expect("preview should read the old generation while the new one is written")
            .unwrap()
            .0;
        assert_eq!(data, second_bytes);
    };
    let (compacted, ()) = tokio::join!(save, preview);
    assert_eq!(compacted.unwrap(), Compacted::Done);
}

/// A compaction writes only what's live, back to back from the header in the order it was in,
/// then the index: the pack ends up exactly as big as its contents.
#[tokio::test]
async fn a_compaction_writes_only_live_media_contiguously_in_order() {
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
    pack.save(|_, _| {}).await.unwrap();
    pack.remove_files(vec![ids[1], ids[4]]).await.unwrap();
    pack.save(|_, _| {}).await.unwrap();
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

    let reopened = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    let view = reopened.get_view().unwrap();
    for &i in &live {
        assert_eq!(view.get_file_data(ids[i]).await.unwrap().0, contents[i]);
    }
}

#[tokio::test]
async fn file_content_survives_save_and_reopen() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("test.lwpack");

    let content = b"raw audio bytes for testing";

    let pack = new_test_pack(&pack_path, data_dir.path(), "Test").await;
    let file_id = insert_staged_audio(&pack, content).await;
    pack.save(|_, _| {}).await.unwrap();
    pack.close().await;
    drop(pack);

    let pack2 = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    let view = pack2.get_view().unwrap();
    let (data, _) = view.get_file_data(file_id).await.unwrap();
    assert_eq!(data.as_slice(), content.as_slice());
}

#[tokio::test]
async fn unsaved_recovery_reads_metadata_from_the_working_database() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("test.lwpack");

    let pack = new_test_pack(&pack_path, data_dir.path(), "Original Name").await;
    pack.set_metadata(&Metadata {
        name: "Modified Name".to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
    // Drop without calling save() — UNSAVED marker remains and dir is not cleaned up.
    pack.close().await;
    drop(pack);

    let pack2 = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    assert_eq!(pack2.name(), "Modified Name");
    assert!(!pack2.is_saved().await);
}

#[tokio::test]
async fn unsaved_recovery_tolerates_an_interrupted_in_place_archive_tail() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("interrupted-in-place.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Interrupted in place").await;
    let bytes = b"media remains before the damaged database tail";
    let media_id = insert_staged_audio(&pack, bytes).await;
    pack.save(|_, _| {}).await.unwrap();
    pack.set_pack_data("unsaved", vec![1]).await.unwrap();

    let index_offset = pack.header.read().unwrap().index_offset;
    fs::OpenOptions::new()
        .write(true)
        .open(&pack_path)
        .unwrap()
        .set_len(index_offset)
        .unwrap();
    pack.close().await;
    drop(pack);

    let reopened = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    assert!(!reopened.is_saved().await);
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
}

#[tokio::test]
async fn unsaved_recovery_tolerates_a_readable_but_corrupt_archive_index() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("corrupt-in-place-index.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Corrupt in-place index").await;
    let bytes = b"media remains valid before the overwritten database";
    let media_id = insert_staged_audio(&pack, bytes).await;
    pack.save(|_, _| {}).await.unwrap();
    pack.set_pack_data("unsaved", vec![1]).await.unwrap();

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

    let reopened = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    assert!(!reopened.is_saved().await);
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
}

#[tokio::test]
async fn metadata_needs_no_separate_recovery_file() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("test.lwpack");

    let pack = new_test_pack(&pack_path, data_dir.path(), "Original Name").await;
    pack.save(|_, _| {}).await.unwrap();
    pack.set_metadata(&Metadata {
        name: "Modified Name".to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(!pack.dir().join("Metadata").exists());
    pack.close().await;
    drop(pack);

    let recovered = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    assert_eq!(recovered.name(), "Modified Name");
    assert!(!recovered.is_saved().await);
}

#[tokio::test]
async fn staged_file_recoverable_before_save() {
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

    let pack2 = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    let view = pack2.get_view().unwrap();
    let (data, _) = view.get_file_data(file_id).await.unwrap();
    assert_eq!(data.as_slice(), content.as_slice());
}

#[tokio::test]
async fn all_files_survive_multi_file_save_and_reopen() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("test.lwpack");

    let payloads: &[&[u8]] = &[b"file one", b"file two", b"file three"];

    let pack = new_test_pack(&pack_path, data_dir.path(), "Multi").await;
    let mut ids = Vec::new();
    for payload in payloads {
        ids.push(insert_staged_audio(&pack, payload).await);
    }
    pack.save(|_, _| {}).await.unwrap();
    pack.close().await;
    drop(pack);

    let pack2 = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    let view = pack2.get_view().unwrap();
    for (i, expected) in payloads.iter().enumerate() {
        let (data, _) = view.get_file_data(ids[i]).await.unwrap();
        assert_eq!(data.as_slice(), *expected);
    }
}

#[tokio::test]
async fn a_missing_loose_source_is_dropped_without_aborting_other_media() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("missing-loose.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Missing loose").await;
    let missing = insert_staged_audio(&pack, b"will disappear").await;
    pack.set_source_url(missing, Some("https://example.com/missing".into()))
        .await
        .unwrap();
    let survivor_bytes = b"must still save";
    let survivor = insert_staged_audio(&pack, survivor_bytes).await;
    let missing_path: String = pack
        .db_execute(move |conn| {
            conn.query_row(
                "SELECT path FROM loose_media WHERE media_id = ?",
                [missing],
                |row| row.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .unwrap();
    tokio::fs::remove_file(pack.dir().join("media").join(missing_path))
        .await
        .unwrap();

    pack.save(|_, _| {}).await.unwrap();
    let files = pack.get_files().await.unwrap();
    assert_eq!(
        files.iter().map(|file| file.id).collect::<Vec<_>>(),
        vec![survivor]
    );
    assert_eq!(
        pack.get_view()
            .unwrap()
            .get_file_data(survivor)
            .await
            .unwrap()
            .0,
        survivor_bytes
    );
    let retained: (bool, bool) = pack
        .db_execute(move |connection| {
            connection
                .query_row(
                    "SELECT m.deleted,
                            EXISTS(SELECT 1 FROM history_media_refs h WHERE h.media_id = m.id)
                     FROM media m WHERE m.id = ?",
                    [missing],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(Into::into)
        })
        .await
        .unwrap();
    assert_eq!(retained, (true, true));
}

// Exercises compact generation layout after scattered deletions. Varying
// content and lengths expose a bad run boundary, offset, or truncation.
#[tokio::test]
async fn deleting_files_then_resaving_preserves_surviving_content() {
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
    pack.save(|_, _| {}).await.unwrap();

    // Delete a scattered subset (near the start, middle, and end) so the
    // writer has to shift several contiguous runs by different amounts.
    let deleted_indices = [2usize, 3, 9, 15, 20];
    let deleted_ids: Vec<u64> = deleted_indices.iter().map(|&i| ids[i]).collect();
    pack.remove_files(deleted_ids).await.unwrap();

    // The save appends; the compaction after it leaves no gaps.
    pack.save(|_, _| {}).await.unwrap();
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

    let pack2 = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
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
}

// Exercises the sequential newly-staged-file layout: varying lengths expose
// any bad cumulative offset or truncation before the snapshot tail is written.
#[tokio::test]
async fn many_new_files_survive_sequential_first_save() {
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

    pack.save(|_, _| {}).await.unwrap();
    pack.close().await;
    drop(pack);

    let pack2 = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    let view = pack2.get_view().unwrap();

    for (i, content) in contents.iter().enumerate() {
        let (data, _) = view.get_file_data(ids[i]).await.unwrap();
        assert_eq!(&data, content, "content mismatch for new file index {i}");
    }
}

/// Manual reproduction for high-file-count generation-save performance without running the
/// encoder/import pipeline. Run with:
/// `cargo test -p lewdware-pack-editor profile_generation_save_many_staged_files -- --ignored --nocapture`
/// Override the defaults with `PACK_EDITOR_PERF_MEDIA_COUNT`,
/// `PACK_EDITOR_PERF_MEDIA_BYTES`, and `PACK_EDITOR_PERF_ROOT`.
#[tokio::test]
#[ignore = "manual save performance profile"]
async fn profile_generation_save_many_staged_files() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .try_init();
    let count = std::env::var("PACK_EDITOR_PERF_MEDIA_COUNT")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(25_000);
    let bytes_per_file = std::env::var("PACK_EDITOR_PERF_MEDIA_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(64 * 1024)
        .max(std::mem::size_of::<u64>());
    let total_media_bytes = count as u64 * bytes_per_file as u64;
    let perf_root = std::env::var_os("PACK_EDITOR_PERF_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap().join("target"));
    fs::create_dir_all(&perf_root).unwrap();
    // Do not use tempfile's default /tmp: it is commonly a tmpfs and would make the archive
    // sync timings and filesystem cleanup unrealistically cheap.
    let tmp = tempfile::tempdir_in(&perf_root).unwrap();
    let data_dir = tempfile::tempdir_in(&perf_root).unwrap();
    let pack_path = tmp.path().join("many-staged-files.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Many staged files").await;
    // Establish a normal existing archive before adding the profiled files.
    pack.save(|_, _| {}).await.unwrap();

    let seed_started = Instant::now();
    let media_dir = pack.dir.join("media");
    pack.db_execute(move |mut connection| {
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut bytes = vec![0xa5; bytes_per_file];
        {
            let mut insert_media = tx.prepare(
                "INSERT INTO media (file_name, file_type, duration, hash)
                 VALUES (?, 'audio', 1.0, ?)",
            )?;
            let mut insert_loose =
                tx.prepare("INSERT INTO loose_media(media_id, path, length) VALUES (?, ?, ?)")?;
            for index in 0..count {
                let filename = format!("perf-{index:08}.opus");
                bytes[..std::mem::size_of::<u64>()].copy_from_slice(&(index as u64).to_le_bytes());
                fs::write(media_dir.join(&filename), &bytes)?;
                let mut hash = [0u8; 32];
                hash[..8].copy_from_slice(&(index as u64).to_le_bytes());
                insert_media.execute(params![filename, hash.as_slice()])?;
                let id = tx.last_insert_rowid();
                insert_loose.execute(params![id, filename, bytes.len() as u64])?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();
    pack.mark_unsaved().await.unwrap();
    eprintln!(
        "seeded {count} staged files ({:.2} GiB total, {bytes_per_file} bytes each) in {:.3}s",
        total_media_bytes as f64 / 1024.0_f64.powi(3),
        seed_started.elapsed().as_secs_f64()
    );

    let progress_finished = Arc::new(Mutex::new(None::<Instant>));
    let progress_for_callback = progress_finished.clone();
    let save_started = Instant::now();
    pack.save(move |completed, total| {
        if total > 0 && completed == total {
            progress_for_callback
                .lock()
                .unwrap()
                .get_or_insert_with(Instant::now);
        }
    })
    .await
    .unwrap();
    let elapsed = save_started.elapsed();
    let after_progress = progress_finished
        .lock()
        .unwrap()
        .map(|finished| finished.elapsed())
        .unwrap_or_default();
    eprintln!(
        "saved {count} staged files ({:.2} GiB) in {:.3}s; {:.3}s elapsed after file progress completed",
        total_media_bytes as f64 / 1024.0_f64.powi(3),
        elapsed.as_secs_f64(),
        after_progress.as_secs_f64()
    );
    let garbage_collection_started = Instant::now();
    pack.process_pending_file_deletions().await.unwrap();
    eprintln!(
        "background loose-file garbage collection completed in {:.3}s",
        garbage_collection_started.elapsed().as_secs_f64()
    );
    pack.close().await;
}

// Diagnostic stress test: many files, then a large scattered deletion, then a
// re-save - matching the scale where a "save spinner freezes near the end"
// report came from. Wrapped in a timeout so a hang fails the test instead of
// hanging the suite.
#[tokio::test]
async fn stress_large_pack_resave_does_not_hang() {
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

    tokio::time::timeout(std::time::Duration::from_secs(30), pack.save(|_, _| {}))
        .await
        .expect("first save timed out (hang)")
        .unwrap();

    // Scatter deletions every 7th file, matching the "delete scattered files"
    // scenario the parallel gap-closing loop is meant for.
    let deleted: Vec<u64> = (0..n).step_by(7).map(|i| ids[i]).collect();
    pack.remove_files(deleted).await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(30), pack.save(|_, _| {}))
        .await
        .expect("second save timed out (hang)")
        .unwrap();
}

// Same idea but with bigger per-file content (to stretch out per-job I/O
// duration and widen any race window) and repeated save/delete cycles (to
// surface anything that only shows up after the parallel machinery has run
// several times in the same process).
#[tokio::test]
async fn stress_repeated_cycles_with_larger_files_does_not_hang() {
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
        tokio::time::timeout(std::time::Duration::from_secs(60), pack.save(|_, _| {}))
            .await
            .unwrap_or_else(|_| panic!("save timed out (hang) on cycle {cycle}"))
            .unwrap();

        // Delete a scattered ~10% of whatever remains.
        let remaining = tokio::time::timeout(std::time::Duration::from_secs(10), pack.get_files())
            .await
            .unwrap()
            .unwrap();
        if remaining.len() < 20 {
            break;
        }
        let to_delete: Vec<u64> = remaining.iter().step_by(9).map(|f| f.id).collect();
        pack.remove_files(to_delete).await.unwrap();
    }
    let _ = ids;
}

#[tokio::test]
async fn referenced_loose_file_survives_pack_drop_and_orphans_are_swept_on_reopen() {
    let tmp = tempdir().unwrap();
    let data_dir = tempdir().unwrap();
    let pack_path = tmp.path().join("leases.lwpack");
    let pack = new_test_pack(&pack_path, data_dir.path(), "Leases").await;

    let encoded_path = pack.dir.join("media").join("referenced.opus");
    tokio::fs::write(&encoded_path, b"referenced")
        .await
        .unwrap();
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

    let orphan_path = pack.dir.join("media").join("orphan.opus");
    tokio::fs::write(&orphan_path, b"orphan").await.unwrap();
    let abandoned_staging = pack.dir.join("pack-editor-upload-abandoned");
    tokio::fs::create_dir(&abandoned_staging).await.unwrap();
    tokio::fs::write(abandoned_staging.join("partial.opus"), b"partial")
        .await
        .unwrap();

    drop(pack);
    assert!(
        encoded_path.exists(),
        "a durable live row must survive application teardown"
    );

    let reopened = MediaPack::open(pack_path, data_dir.path()).await.unwrap();
    assert!(encoded_path.exists());
    assert!(!orphan_path.exists());
    assert!(!abandoned_staging.exists());
    assert_eq!(reopened.get_files().await.unwrap()[0].id, media.id);
    reopened.remove_files(vec![media.id]).await.unwrap();
    assert!(
        encoded_path.exists(),
        "undo history must retain the loose file"
    );
    reopened
        .db_execute(|conn| {
            conn.execute("DELETE FROM history_entries", [])?;
            Ok(())
        })
        .await
        .unwrap();
    reopened.purge_history_files(vec![media.id]).await.unwrap();
    assert!(
        !encoded_path.exists(),
        "history eviction must release the final durable owner"
    );
}
