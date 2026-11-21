//! Importing media, removing it, and undo/redo over those edits.

use rusqlite::params;
use shared::pack::Metadata;
use tempfile::tempdir;

use super::*;
use rusqlite::TransactionBehavior;
use shared::behaviour::MediaSlot;
use shared::encode::EncodedFile;

#[test]
fn embedded_modes_roundtrip_through_database_history() {
    smol::block_on(async {
        let output = tempdir().unwrap();
        let data = tempdir().unwrap();
        let pack = new_test_pack(&output.path().join("modes.lwpack"), data.path(), "Modes").await;
        let bytes = test_mode("me.mode", "Mode", "1");

        let id = pack
            .session()
            .add_mode(bytes.clone())
            .unwrap()
            .value
            .mode
            .id;
        assert_eq!(pack.get_modes().await.unwrap(), vec![(id, bytes.clone())]);

        pack.session().remove_mode(id).unwrap();
        assert!(pack.get_modes().await.unwrap().is_empty());
        pack.session().undo().unwrap();
        assert_eq!(pack.get_modes().await.unwrap().len(), 1);
        pack.session().redo().unwrap();
        assert!(pack.get_modes().await.unwrap().is_empty());
    })
}

#[test]
fn imported_media_undo_keeps_its_bytes_in_the_pack_for_redo() {
    smol::block_on(async {
        let output = tempdir().unwrap();
        let data = tempdir().unwrap();
        let pack = new_test_pack(
            &output.path().join("import-history.lwpack"),
            data.path(),
            "Import history",
        )
        .await;
        let bytes = b"backend-owned import history";
        let staged = pack.dir.join("import-history.opus");
        async_fs::write(&staged, bytes).await.unwrap();
        let history_id = pack.begin_media_import().await.unwrap();
        let media = pack
            .add_file_to_import(
                EncodedFile {
                    info: FileInfo::Audio { duration: 1.0 },
                    thumbnail: None,
                    path: staged.clone(),
                    artists: vec![],
                    source_url: None,
                },
                Path::new("import-history.wav"),
                blake3::hash(bytes),
                Some(history_id),
            )
            .await
            .unwrap()
            .unwrap();
        let status = pack.finish_media_import(history_id, None).await.unwrap();
        assert!(status.can_undo);

        // The encoded file went into the pack; the copy the encoder wrote is gone.
        assert!(!staged.exists());
        pack.session().undo().unwrap();
        assert!(pack.get_files().await.unwrap().is_empty());
        pack.session().redo().unwrap();
        let restored = pack.get_files().await.unwrap();
        assert_eq!(restored[0].id, media.file().id);
        assert_eq!(
            pack.get_view()
                .unwrap()
                .get_file_data(media.file().id)
                .await
                .unwrap()
                .0,
            bytes
        );
    })
}

#[test]
fn reimporting_soft_deleted_content_restores_its_existing_media_row() {
    smol::block_on(async {
        let output = tempdir().unwrap();
        let data = tempdir().unwrap();
        let pack = new_test_pack(
            &output.path().join("restore-duplicate.lwpack"),
            data.path(),
            "Restore duplicate",
        )
        .await;
        let bytes = b"same encoded media";
        let first_path = pack.dir.join("first.opus");
        async_fs::write(&first_path, bytes).await.unwrap();
        let first_history = pack.begin_media_import().await.unwrap();
        let first = pack
            .add_file_to_import(
                EncodedFile {
                    info: FileInfo::Audio { duration: 1.0 },
                    thumbnail: None,
                    path: first_path,
                    artists: vec![],
                    source_url: None,
                },
                Path::new("first.wav"),
                blake3::hash(bytes),
                Some(first_history),
            )
            .await
            .unwrap()
            .unwrap();
        pack.finish_media_import(first_history, None).await.unwrap();
        pack.session().remove_files(&[first.file().id]).unwrap();

        let redundant_path = pack.dir.join("second.opus");
        async_fs::write(&redundant_path, bytes).await.unwrap();
        let second_history = pack.begin_media_import().await.unwrap();
        let restored = pack
            .add_file_to_import(
                EncodedFile {
                    info: FileInfo::Audio { duration: 1.0 },
                    thumbnail: None,
                    path: redundant_path.clone(),
                    artists: vec![],
                    source_url: None,
                },
                Path::new("second.wav"),
                blake3::hash(bytes),
                Some(second_history),
            )
            .await
            .unwrap()
            .unwrap();
        pack.finish_media_import(second_history, None)
            .await
            .unwrap();

        assert_eq!(restored.file().id, first.file().id);
        assert!(!redundant_path.exists());
        pack.session().undo().unwrap();
        assert!(pack.get_files().await.unwrap().is_empty());
        pack.session().redo().unwrap();
        assert_eq!(pack.get_files().await.unwrap()[0].id, first.file().id);
    })
}

#[test]
fn pending_import_is_not_trimmed_by_concurrent_history_entries() {
    smol::block_on(async {
        let output = tempdir().unwrap();
        let data = tempdir().unwrap();
        let pack = new_test_pack(
            &output.path().join("pending-trim.lwpack"),
            data.path(),
            "Pending trim",
        )
        .await;
        let history_id = pack.begin_media_import().await.unwrap();
        for index in 0u64..105 {
            pack.set_pack_data("test", index.to_le_bytes().to_vec())
                .unwrap();
        }
        let pending_exists = pack
            .db_execute(move |connection| {
                connection
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM history_entries
                     WHERE id = ? AND status = 'pending')",
                        [history_id],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(Into::into)
            })
            .await
            .unwrap();
        assert!(pending_exists);
        pack.finish_media_import(history_id, None).await.unwrap();

        // An import that brought nothing drops its own entry, from the middle of a hundred and five
        // later ones. Nothing renumbers and the cursor is not adjusted, so what has to hold is that
        // the entries after the gap are still reachable and still in order.
        let (pending_left, entries): (bool, i64) = pack
            .db_execute(move |connection| {
                connection
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM history_entries WHERE id = ?),
                            (SELECT COUNT(*) FROM history_entries)",
                        [history_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(Into::into)
            })
            .await
            .unwrap();
        assert!(!pending_left, "the empty import discarded its own entry");
        assert_eq!(entries, 105, "and took nothing else with it");

        async fn stored(pack: &MediaPack) -> u64 {
            let blob = pack.get_pack_data("test").await.unwrap().unwrap();
            u64::from_le_bytes(blob.try_into().unwrap())
        }
        assert_eq!(stored(&pack).await, 104);
        assert!(pack.history_status().await.unwrap().can_undo);
        pack.session().undo().unwrap();
        assert_eq!(stored(&pack).await, 103);
        pack.session().undo().unwrap();
        assert_eq!(stored(&pack).await, 102);
        pack.session().redo().unwrap();
        assert_eq!(stored(&pack).await, 103);
    })
}

/// History is capped, and going over it drops the oldest entries. Nothing renumbers when that
/// happens -- the cursor is an id boundary, so removing a row from below it moves nothing -- which
/// leaves the survivors to prove they are still in order themselves. Each undo has to walk back
/// exactly one write, all the way down to the oldest entry that survived, and then stop.
#[test]
fn trimming_the_oldest_entries_leaves_the_rest_undoable_in_order() {
    smol::block_on(async {
        let output = tempdir().unwrap();
        let data = tempdir().unwrap();
        let pack = new_test_pack(&output.path().join("trim.lwpack"), data.path(), "Trim").await;

        async fn stored(pack: &MediaPack) -> u64 {
            let blob = pack.get_pack_data("counter").await.unwrap().unwrap();
            u64::from_le_bytes(blob.try_into().unwrap())
        }

        for index in 0u64..105 {
            pack.set_pack_data("counter", index.to_le_bytes().to_vec())
                .unwrap();
        }
        assert_eq!(stored(&pack).await, 104);

        let entries: i64 = pack
            .db_execute(|connection| {
                connection
                    .query_row("SELECT COUNT(*) FROM history_entries", [], |row| row.get(0))
                    .map_err(Into::into)
            })
            .await
            .unwrap();
        assert_eq!(entries, 100, "the five oldest entries were trimmed");

        // The hundred that survived, newest first. Undoing the write that stored `n` leaves `n - 1`.
        for expected in (4u64..104).rev() {
            pack.session().undo().unwrap();
            assert_eq!(stored(&pack).await, expected);
        }

        // And nothing below them: the writes that stored 0 through 3 went with their entries.
        assert!(!pack.history_status().await.unwrap().can_undo);
    })
}

#[test]
fn undo_does_not_resurrect_garbage_from_a_discarded_redo_branch() {
    smol::block_on(async {
        let output = tempdir().unwrap();
        let data = tempdir().unwrap();
        let pack = new_test_pack(
            &output.path().join("redo-garbage.lwpack"),
            data.path(),
            "Redo garbage",
        )
        .await;
        let bytes = b"discarded redo bytes";
        let staged = pack.dir.join("redo-garbage.opus");
        async_fs::write(&staged, bytes).await.unwrap();
        let history_id = pack.begin_media_import().await.unwrap();
        pack.add_file_to_import(
            EncodedFile {
                info: FileInfo::Audio { duration: 1.0 },
                thumbnail: None,
                path: staged,
                artists: vec![],
                source_url: None,
            },
            Path::new("redo-garbage.wav"),
            blake3::hash(bytes),
            Some(history_id),
        )
        .await
        .unwrap();
        pack.finish_media_import(history_id, None).await.unwrap();
        pack.session().undo().unwrap();

        pack.set_metadata(&Metadata {
            title: "A new branch".into(),
            ..Default::default()
        })
        .unwrap();
        pack.session().undo().unwrap();
        assert!(pack.get_files().await.unwrap().is_empty());
        assert_eq!(
            pack.history_status().await.unwrap().redo_label.as_deref(),
            Some("Edit pack metadata")
        );
    })
}

#[test]
fn bulk_remove_and_restore_exceeds_sqlite_variable_limit() {
    smol::block_on(async {
        const COUNT: u64 = 35_000;
        let output = tempdir().unwrap();
        let data = tempdir().unwrap();
        let pack = new_test_pack(
            &output.path().join("large-removal.lwpack"),
            data.path(),
            "Large removal",
        )
        .await;
        pack.db_execute(|mut conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            {
                let mut insert = tx.prepare(
                    "INSERT INTO media
                 (id, file_name, file_type, duration, hash, \"offset\", length)
                 VALUES (?, ?, 'audio', 1.0, ?, 0, 0)",
                )?;
                for id in 1..=COUNT {
                    insert.execute(params![
                        id,
                        format!("bulk-{id}.opus"),
                        blake3::hash(&id.to_le_bytes()).as_bytes().to_vec(),
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();

        let ids = (1..=COUNT).collect::<Vec<_>>();
        pack.session().remove_files(&ids).unwrap();
        assert!(pack.get_files().await.unwrap().is_empty());
        assert!(pack.history_status().await.unwrap().can_undo);
        pack.session().undo().unwrap();
        assert_eq!(pack.get_files().await.unwrap().len() as u64, COUNT);
    })
}

/// Creating a tag and attaching it in one step used to be un-undoable: inverting that
/// changeset deletes the `tags` row, which cascades to the `media_tags` row referencing it,
/// and the changeset's own delete for that row then found nothing -- reported as a conflict
/// and aborted, failing the whole undo. Our own cascade removing a row we were going to
/// remove anyway is not a disagreement about state (see `history::on_conflict`).
#[test]
fn undo_survives_a_changeset_whose_own_cascade_beat_it_to_a_row() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("cascade.lwpack"),
            data_dir.path(),
            "Cascade",
        )
        .await;
        let media = insert_staged_audio(&pack, b"tagged").await;

        pack.session().add_tag_to_files(&[media], "fresh").unwrap();
        assert_eq!(pack.get_tags(media).await.unwrap(), vec!["fresh"]);

        pack.session().undo().unwrap();
        assert!(pack.get_tags(media).await.unwrap().is_empty());
        assert!(pack.get_all_tags().await.unwrap().is_empty());

        pack.session().redo().unwrap();
        assert_eq!(pack.get_tags(media).await.unwrap(), vec!["fresh"]);
    })
}

#[test]
fn removed_media_can_be_restored_with_its_row_tags_and_bytes_after_save() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("history.lwpack");
        let bytes = b"undoable media bytes";
        let pack = new_test_pack(&pack_path, data_dir.path(), "History").await;
        let id = insert_staged_audio(&pack, bytes).await;
        pack.add_tags(id, vec!["one".into(), "two".into()])
            .await
            .unwrap();
        let original = pack.get_files().await.unwrap().remove(0);

        pack.session().remove_files(&[id]).unwrap();
        assert!(pack.get_files().await.unwrap().is_empty());
        pack.save().await.unwrap();

        let history_tables_in_pack_index: u64 = pack.db_execute(|conn| {
        conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('history_media', 'history_media_tags')", [], |row| row.get(0)).map_err(Into::into)
    }).await.unwrap();
        assert_eq!(history_tables_in_pack_index, 0);

        pack.session().undo().unwrap();
        let restored = pack.get_files().await.unwrap().remove(0);
        assert_eq!(restored.id, original.id);
        assert_eq!(restored.file_name, original.file_name);
        assert_eq!(restored.hash, original.hash);
        let mut tags = pack.get_tags(id).await.unwrap();
        tags.sort();
        assert_eq!(tags, vec!["one", "two"]);
        let (restored_bytes, _) = pack.get_view().unwrap().get_file_data(id).await.unwrap();
        assert_eq!(restored_bytes, bytes);

        pack.session().remove_files(&[id]).unwrap();
        assert!(pack.get_files().await.unwrap().is_empty());
    })
}

#[test]
fn purging_evicted_media_history_removes_only_its_rows_and_clears_its_bytes() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("purge.lwpack"), data_dir.path(), "Purge").await;
        let staged = insert_staged_audio(&pack, b"staged").await;
        let active = insert_staged_audio(&pack, b"active").await;
        let (offset, length): (u64, u64) = pack
            .db_execute(move |conn| {
                conn.query_row(
                    "SELECT \"offset\", length FROM media WHERE id = ?",
                    params![staged],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(Into::into)
            })
            .await
            .unwrap();
        pack.session().remove_files(&[staged]).unwrap();
        pack.db_execute(|conn| {
            conn.execute("DELETE FROM history_entries", [])?;
            Ok(())
        })
        .await
        .unwrap();
        pack.purge_history_files(vec![staged]).await.unwrap();
        // Its bytes are garbage now, cleared once a commit says what's committed.
        pack.save().await.unwrap();
        let file = fs::read(pack.path().unwrap()).unwrap();
        let range = offset as usize..(offset + length) as usize;
        assert!(file[range].iter().all(|&byte| byte == 0));
        assert_eq!(
            pack.get_files()
                .await
                .unwrap()
                .iter()
                .map(|file| file.id)
                .collect::<Vec<_>>(),
            vec![active]
        );
        assert_eq!(
            pack.get_files()
                .await
                .unwrap()
                .iter()
                .map(|file| file.id)
                .collect::<Vec<_>>(),
            vec![active]
        );
    })
}

#[test]
fn closing_a_saved_pack_removes_its_working_copy() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("cleanup.lwpack"),
            data_dir.path(),
            "Cleanup",
        )
        .await;
        let id = insert_staged_audio(&pack, b"temporary").await;
        pack.session().remove_files(&[id]).unwrap();
        pack.save().await.unwrap();
        let working_dir = pack.dir().to_path_buf();
        assert!(working_dir.exists());
        pack.close().await;
        drop(pack);
        assert!(!working_dir.exists());
    })
}

// Simulates the upload race: two uploads for identical content, both
// reaching add_file with the same hash before either had inserted its row
// (encode.rs's own pre-check can't prevent this). The DB's UNIQUE
// constraint on hash - not just the pre-check - is what has to catch it.
#[test]
fn duplicate_hash_upload_is_rejected_by_constraint() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Dedup").await;

        let content = b"identical content, uploaded twice";
        let hash = blake3::hash(content);

        let encoded_path_1 = pack.dir.join("upload-1");
        async_fs::write(&encoded_path_1, content).await.unwrap();
        let encoded_1 = EncodedFile {
            info: FileInfo::Audio { duration: 1.0 },
            thumbnail: None,
            artists: vec![],
            source_url: None,
            path: encoded_path_1,
        };

        let encoded_path_2 = pack.dir.join("upload-2");
        async_fs::write(&encoded_path_2, content).await.unwrap();
        let encoded_2 = EncodedFile {
            info: FileInfo::Audio { duration: 1.0 },
            thumbnail: None,
            artists: vec![],
            source_url: None,
            path: encoded_path_2,
        };

        let first = pack
            .add_file(encoded_1, Path::new("a.wav"), hash)
            .await
            .unwrap();
        assert!(
            first.is_some(),
            "first upload of new content should succeed"
        );

        let second = pack
            .add_file(encoded_2, Path::new("b.wav"), hash)
            .await
            .unwrap();
        assert!(
            second.is_none(),
            "duplicate hash should be rejected, not inserted"
        );
        assert!(
            !pack.dir.join("upload-2").exists(),
            "an unreferenced encoded file should be deleted on final drop"
        );

        let files = pack.get_files().await.unwrap();
        assert_eq!(
            files.len(),
            1,
            "only one row should exist for the duplicate hash"
        );
    })
}

// Two distinct uploads that happen to share a requested file name -- unlike a hash collision
// (rejected outright), this should still add the file, just under an adjusted name.
#[test]
fn colliding_file_name_on_add_is_renamed_not_rejected() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Names").await;

        let encoded_path_1 = pack.dir.join("upload-1");
        async_fs::write(&encoded_path_1, b"first").await.unwrap();
        let encoded_1 = EncodedFile {
            info: FileInfo::Audio { duration: 1.0 },
            thumbnail: None,
            artists: vec![],
            source_url: None,
            path: encoded_path_1,
        };

        let encoded_path_2 = pack.dir.join("upload-2");
        async_fs::write(&encoded_path_2, b"second").await.unwrap();
        let encoded_2 = EncodedFile {
            info: FileInfo::Audio { duration: 1.0 },
            thumbnail: None,
            artists: vec![],
            source_url: None,
            path: encoded_path_2,
        };

        let encoded_path_3 = pack.dir.join("upload-3");
        async_fs::write(&encoded_path_3, b"third").await.unwrap();
        let encoded_3 = EncodedFile {
            info: FileInfo::Audio { duration: 1.0 },
            thumbnail: None,
            artists: vec![],
            source_url: None,
            path: encoded_path_3,
        };

        let first = pack
            .add_file(encoded_1, Path::new("clip.wav"), blake3::hash(b"first"))
            .await
            .unwrap()
            .unwrap();
        let second = pack
            .add_file(encoded_2, Path::new("clip.wav"), blake3::hash(b"second"))
            .await
            .unwrap()
            .unwrap();
        let third = pack
            .add_file(encoded_3, Path::new("clip.wav"), blake3::hash(b"third"))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(first.file_name, "clip.wav");
        assert_eq!(second.file_name, "clip (1).wav");
        assert_eq!(third.file_name, "clip (2).wav");

        let files = pack.get_files().await.unwrap();
        assert_eq!(files.len(), 3, "all three distinct files should be added");
    })
}

// Unlike add_file's auto-rename, an explicit rename to an existing name is a deliberate user
// action and should be rejected with a clear error, not silently adjusted.
#[test]
fn set_title_rejects_a_colliding_name() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Rename").await;

        let encoded_path_1 = pack.dir.join("upload-1");
        async_fs::write(&encoded_path_1, b"first").await.unwrap();
        let encoded_1 = EncodedFile {
            info: FileInfo::Audio { duration: 1.0 },
            thumbnail: None,
            artists: vec![],
            source_url: None,
            path: encoded_path_1,
        };
        let first = pack
            .add_file(encoded_1, Path::new("a.wav"), blake3::hash(b"first"))
            .await
            .unwrap()
            .unwrap();

        let encoded_path_2 = pack.dir.join("upload-2");
        async_fs::write(&encoded_path_2, b"second").await.unwrap();
        let encoded_2 = EncodedFile {
            info: FileInfo::Audio { duration: 1.0 },
            thumbnail: None,
            artists: vec![],
            source_url: None,
            path: encoded_path_2,
        };
        let second = pack
            .add_file(encoded_2, Path::new("b.wav"), blake3::hash(b"second"))
            .await
            .unwrap()
            .unwrap();

        let err = pack
            .session()
            .rename_file(second.id, &first.file_name)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"));

        // The rejected rename must not have applied.
        let files = pack.get_files().await.unwrap();
        let renamed = files.iter().find(|f| f.id == second.id).unwrap();
        assert_eq!(renamed.file_name, "b.wav");
    })
}

/// Media references are ids, so only *deletion* can invalidate one. A rename is invisible to
/// the document -- the round trip that referencing by id exists to remove.
#[test]
fn renaming_media_leaves_the_slots_pointing_at_it_alone() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("refs.lwpack"), data_dir.path(), "Refs").await;
        let media = insert_staged_audio(&pack, b"wallpaper").await;
        pack.fill_media_slot(MediaSlot::Wallpaper, media, true)
            .unwrap();

        pack.session().rename_file(media, "renamed.png").unwrap();

        let behaviour = read_pack_behaviour(&pack).await;
        assert_eq!(behaviour.content.wallpaper, Some(media));
        assert_eq!(
            pack.get_files().await.unwrap()[0].file_name,
            "renamed.png",
            "the rename itself still happened"
        );

        // Deleting it is the one thing that does have to clear the slot, or it is left pointing
        // at media the pack no longer has.
        pack.session().remove_files(&[media]).unwrap();
        let behaviour = read_pack_behaviour(&pack).await;
        assert_eq!(behaviour.content.wallpaper, None);

        pack.session().undo().unwrap();
        assert_eq!(
            read_pack_behaviour(&pack).await.content.wallpaper,
            Some(media)
        );
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|file| file.id == media));

        pack.session().redo().unwrap();
        assert_eq!(read_pack_behaviour(&pack).await.content.wallpaper, None);
        assert!(!pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|file| file.id == media));
    })
}
