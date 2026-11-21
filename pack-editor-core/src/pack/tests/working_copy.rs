//! Working copies keyed by the pack's path and pinned to the commit they're a draft of
//! (`design/pack-storage.md`, plan step 5).

use std::path::Path;

use tempfile::tempdir;

use super::*;

/// Opens `path`, renames the pack to `name` without saving, and closes it: the draft stays.
async fn leave_draft(path: &Path, data: &Path, name: &str) {
    let pack = Arc::new(MediaPack::open(path.to_path_buf(), data).await.unwrap());
    pack.session()
        .set_metadata(MetadataField::Title(name.into()))
        .unwrap();
    pack.close().await;
}

async fn saved_pack(path: &Path, data: &Path, name: &str) {
    let pack = new_test_pack(path, data, name).await;
    insert_staged_audio(&pack, &[7; 1000]).await;
    pack.save().await.unwrap();
    pack.close().await;
}

#[test]
fn copies_of_a_pack_keep_their_own_drafts() {
    smol::block_on(async {
        let (tmp, data) = (tempdir().unwrap(), tempdir().unwrap());
        let original = tmp.path().join("original.lwpack");
        let copy = tmp.path().join("copy.lwpack");
        saved_pack(&original, data.path(), "Saved").await;
        fs::copy(&original, &copy).unwrap();

        leave_draft(&original, data.path(), "Draft").await;

        // Same `id`, different file: the copy has no draft.
        let opened = Arc::new(MediaPack::open(copy.clone(), data.path()).await.unwrap());
        assert_eq!(opened.title(), "Saved");
        assert!(opened.is_saved());
        assert!(!opened.discarded_stale_draft());
        opened.close().await;
        drop(opened);

        let opened = Arc::new(MediaPack::open(original, data.path()).await.unwrap());
        assert_eq!(opened.title(), "Draft");
        assert!(!opened.is_saved());
        opened.close().await;
    })
}

#[test]
fn a_draft_of_a_version_that_was_replaced_is_discarded() {
    smol::block_on(async {
        let (tmp, data, elsewhere) = (tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap());
        let path = tmp.path().join("pack.lwpack");
        saved_pack(&path, data.path(), "Saved").await;
        leave_draft(&path, data.path(), "Draft").await;

        // Another editor (its own data folder) commits a newer version.
        let other = Arc::new(
            MediaPack::open(path.clone(), elsewhere.path())
                .await
                .unwrap(),
        );
        other
            .session()
            .set_metadata(MetadataField::Title("Elsewhere".into()))
            .unwrap();
        other.save().await.unwrap();
        other.close().await;
        drop(other);

        let opened = Arc::new(MediaPack::open(path.clone(), data.path()).await.unwrap());
        assert!(opened.discarded_stale_draft());
        assert_eq!(opened.title(), "Elsewhere");
        assert!(opened.is_saved());
        opened.close().await;
        drop(opened);

        // Discarded for good: the next open is an ordinary one.
        let opened = Arc::new(MediaPack::open(path, data.path()).await.unwrap());
        assert!(!opened.discarded_stale_draft());
        opened.close().await;
    })
}

#[test]
fn the_same_seq_from_a_different_history_is_still_stale() {
    smol::block_on(async {
        let (tmp, data, elsewhere) = (tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap());
        let path = tmp.path().join("pack.lwpack");
        let fork = tmp.path().join("fork.lwpack");
        saved_pack(&path, data.path(), "Saved").await;
        fs::copy(&path, &fork).unwrap();

        // The pack moves on by one commit here, and the fork by one commit of its own...
        let pack = Arc::new(MediaPack::open(path.clone(), data.path()).await.unwrap());
        pack.session()
            .set_metadata(MetadataField::Title("Ours".into()))
            .unwrap();
        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);
        leave_draft(&path, data.path(), "Draft").await;
        let other = Arc::new(
            MediaPack::open(fork.clone(), elsewhere.path())
                .await
                .unwrap(),
        );
        other
            .session()
            .set_metadata(MetadataField::Title("Theirs".into()))
            .unwrap();
        other.save().await.unwrap();
        other.close().await;
        drop(other);

        // ...and then replaces it: same `id`, same `seq`, different commit.
        fs::copy(&fork, &path).unwrap();
        let opened = Arc::new(MediaPack::open(path, data.path()).await.unwrap());
        assert!(opened.discarded_stale_draft());
        assert_eq!(opened.title(), "Theirs");
        opened.close().await;
    })
}

#[test]
fn a_draft_follows_its_pack_when_it_moves() {
    smol::block_on(async {
        let (tmp, data) = (tempdir().unwrap(), tempdir().unwrap());
        let path = tmp.path().join("pack.lwpack");
        let moved = tmp.path().join("moved").join("renamed.lwpack");
        saved_pack(&path, data.path(), "Saved").await;
        leave_draft(&path, data.path(), "Draft").await;

        fs::create_dir(moved.parent().unwrap()).unwrap();
        fs::rename(&path, &moved).unwrap();
        let opened = Arc::new(MediaPack::open(moved.clone(), data.path()).await.unwrap());
        assert_eq!(opened.title(), "Draft");
        assert!(!opened.is_saved());
        assert!(!opened.discarded_stale_draft());
        opened.save().await.unwrap();
        opened.close().await;
        drop(opened);
        assert!(!crate::pack::working_copy::saved_dir(data.path(), &path).exists());

        // A draft whose pack is still where it was stays put.
        leave_draft(&moved, data.path(), "Second draft").await;
        let copy = tmp.path().join("copy.lwpack");
        fs::copy(&moved, &copy).unwrap();
        let opened = Arc::new(MediaPack::open(copy, data.path()).await.unwrap());
        assert_eq!(opened.title(), "Draft");
        opened.close().await;
        drop(opened);
        let opened = Arc::new(MediaPack::open(moved, data.path()).await.unwrap());
        assert_eq!(opened.title(), "Second draft");
        opened.close().await;
    })
}

#[test]
fn save_as_over_a_pack_with_a_draft_starts_clean() {
    smol::block_on(async {
        let (tmp, data) = (tempdir().unwrap(), tempdir().unwrap());
        let target = tmp.path().join("target.lwpack");
        saved_pack(&target, data.path(), "Target").await;
        leave_draft(&target, data.path(), "Target draft").await;

        let source = tmp.path().join("source.lwpack");
        saved_pack(&source, data.path(), "Source").await;
        let pack = Arc::new(MediaPack::open(source, data.path()).await.unwrap());
        let saved = pack.save_as(&target, |_, _| {}).await.unwrap().unwrap();
        assert_eq!(saved.title(), "Source");
        assert!(saved.is_saved());
        assert!(!saved.discarded_stale_draft());
        saved.close().await;
        pack.close().await;
    })
}

#[test]
fn an_untitled_drafts_first_save_leaves_no_draft_behind() {
    smol::block_on(async {
        let (tmp, data) = (tempdir().unwrap(), tempdir().unwrap());
        let draft = Arc::new(
            MediaPack::new_unsaved(data.path(), "Untitled", None)
                .await
                .unwrap(),
        );
        let media = insert_staged_audio(&draft, &[3; 500]).await;
        let draft_dir = draft.dir().to_path_buf();
        let path = tmp.path().join("first.lwpack");
        let saved = draft.save_as(&path, |_, _| {}).await.unwrap().unwrap();
        draft.close().await;
        drop(draft);
        assert!(
            !draft_dir.exists(),
            "the untitled draft's working copy is gone"
        );
        assert_eq!(
            saved.dir(),
            crate::pack::working_copy::saved_dir(data.path(), &path)
        );
        assert!(saved.is_saved());
        assert_eq!(
            saved
                .get_view()
                .unwrap()
                .get_file_data(media)
                .await
                .unwrap()
                .0,
            vec![3; 500]
        );
        saved.close().await;
    })
}

/// A working copy from a build before the schema squash (step 10b) isn't a draft this build can
/// read: opening the pack drops it and starts from the pack, without calling it a stale draft.
#[test]
fn a_working_copy_from_before_the_schema_squash_is_dropped() {
    smol::block_on(async {
        let (tmp, data) = (tempdir().unwrap(), tempdir().unwrap());
        let path = tmp.path().join("pack.lwpack");
        saved_pack(&path, data.path(), "Saved").await;
        leave_draft(&path, data.path(), "Draft").await;
        let dir = crate::pack::working_copy::saved_dir(data.path(), &path);
        let connection = rusqlite::Connection::open(dir.join("index.db")).unwrap();
        connection
        .execute_batch(
            "PRAGMA user_version = 0;
             CREATE TABLE editor_migrations (singleton INTEGER PRIMARY KEY, migration_index INTEGER);
             INSERT INTO editor_migrations VALUES (1, 6);",
        )
        .unwrap();
        drop(connection);

        let opened = Arc::new(MediaPack::open(path, data.path()).await.unwrap());
        assert_eq!(opened.title(), "Saved");
        assert!(opened.is_saved());
        assert!(!opened.discarded_stale_draft());
        opened.close().await;
    })
}

/// A draft renamed before its first save keeps that name in the file it's saved to.
#[test]
fn a_drafts_first_save_keeps_its_new_name() {
    smol::block_on(async {
        let (tmp, data) = (tempdir().unwrap(), tempdir().unwrap());
        let draft = Arc::new(
            MediaPack::new_unsaved(data.path(), "Untitled", None)
                .await
                .unwrap(),
        );
        draft
            .session()
            .set_metadata(MetadataField::Title("Renamed".into()))
            .unwrap();
        let path = tmp.path().join("first.lwpack");
        let saved = draft.save_as(&path, |_, _| {}).await.unwrap().unwrap();
        assert_eq!(saved.title(), "Renamed");
        draft.close().await;
        drop(draft);
        drop(saved);
        let reopened = MediaPack::open(path, data.path()).await.unwrap();
        assert_eq!(reopened.title(), "Renamed");
    })
}
