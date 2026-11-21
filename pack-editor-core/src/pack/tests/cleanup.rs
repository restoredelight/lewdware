use super::*;
use crate::pack::ops::lifecycle::MetadataField;
use crate::session::Session;

#[test]
fn discarded_working_copy_waits_for_checked_out_connection() {
    smol::block_on(async {
        let data = tempfile::tempdir().unwrap();
        let pack = Arc::new(
            MediaPack::new_unsaved(data.path(), "Discard", None)
                .await
                .unwrap(),
        );
        let dir = pack.dir().to_path_buf();
        let lock = draft_lock_path(data.path(), pack.draft_id().unwrap());
        let connection = pack.connection().unwrap();
        pack.close_and_discard().await;
        drop(pack);
        assert!(dir.join("index.db").exists());
        assert!(lock.exists());
        connection.execute_batch("SELECT 1").unwrap();
        drop(connection);
        assert!(!dir.exists());
        assert!(!lock.exists());
    })
}

#[test]
fn saved_working_copy_waits_for_preview_view() {
    smol::block_on(async {
        let data = tempfile::tempdir().unwrap();
        let pack = new_test_pack(&data.path().join("saved.lwpack"), data.path(), "Saved").await;
        pack.save().await.unwrap();
        let dir = pack.dir().to_path_buf();
        let view = pack.get_view().unwrap();
        pack.close().await;
        drop(pack);
        assert!(dir.join("index.db").exists());
        drop(view);
        assert!(!dir.exists());
    })
}

#[test]
fn lifecycle_cleanup_with_session_owning_final_pack_reference() {
    smol::block_on(async {
        let data = tempfile::tempdir().unwrap();
        let original = data.path().join("original.lwpack");
        let copy = data.path().join("copy.lwpack");
        let pack = new_test_pack(&original, data.path(), "Original").await;
        pack.save().await.unwrap();
        let old_dir = pack.dir().to_path_buf();
        let mut session = Session::open(pack.clone()).unwrap();
        session
            .set_metadata(MetadataField::Title("Copy".into()))
            .unwrap();
        let saved_as = pack.save_as(&copy, |_, _| {}).await.unwrap().unwrap();
        // The original stays at its last commit, and its draft goes.
        pack.close_and_discard().await;
        drop(pack);
        drop(session);
        assert!(!old_dir.exists());

        let copy_dir = saved_as.dir().to_path_buf();
        let mut session = Session::open(Arc::new(saved_as)).unwrap();
        session
            .set_metadata(MetadataField::Title("Edited copy".into()))
            .unwrap();
        session.pack().save().await.unwrap();
        session.pack().close().await;
        drop(session);
        assert!(!copy_dir.exists());

        let reopened = Arc::new(MediaPack::open(copy, data.path()).await.unwrap());
        assert_eq!(reopened.title(), "Edited copy");
        reopened.close().await;

        let original = Arc::new(MediaPack::open(original, data.path()).await.unwrap());
        assert_eq!(original.title(), "Original");
        original.close().await;
    })
}
