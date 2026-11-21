//! The pack format as the editor writes it: every commit advances `seq` and leaves an index its
//! trailer vouches for, and opening repairs a torn header (`design/pack-storage.md`).
//!
//! Packs are `close`d before being reopened, as the app does: a bare `drop` can leave the
//! garbage collector holding the pool, and with it the pack's lock, for a moment longer.

use std::io::{Seek, SeekFrom, Write};

use shared::pack::{open_for_writing, read_index, Header, ReadError, HEADER_SIZE, TRAILER_SIZE};
use tempfile::tempdir;

use super::*;

/// The pack on disk, checked the way the engine reads it.
fn committed(path: &Path) -> Header {
    let mut file = fs::File::open(path).unwrap();
    let (header, _) = read_index(&mut file).unwrap();
    assert_eq!(
        header.index_end(),
        file.seek(SeekFrom::End(0)).unwrap(),
        "a commit leaves its trailer at the end of the file"
    );
    header
}

/// The committed index's metadata, as the engine and config read it.
fn committed_metadata(path: &Path) -> Metadata {
    let (_, index) = read_index(fs::File::open(path).unwrap()).unwrap();
    Metadata::read(&runtime_index(&index)).unwrap()
}

fn damage(path: &Path, at: u64, bytes: &[u8]) {
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_data().unwrap();
}

#[test]
fn appends_and_rewrites_commit_a_checked_index_and_advance_seq() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let path = tmp.path().join("seq.lwpack");
        let pack = new_test_pack(&path, data_dir.path(), "Seq").await;
        assert_eq!(
            pack.header.read().unwrap().seq,
            0,
            "a new pack has no commit yet"
        );
        assert_eq!(pack.name(), None, "named at the first save");

        let kept = insert_staged_audio(&pack, b"kept across every save").await;
        pack.save().await.unwrap();
        let first = committed(&path);
        assert_eq!(first.seq, 1);
        let name = committed_metadata(&path)
            .name
            .expect("named at the first save");
        assert_eq!(pack.name().as_ref(), Some(&name));

        // `insert_staged_audio` doesn't mark the pack dirty, and saving a clean pack writes nothing.
        let removed = insert_staged_audio(&pack, b"removed before the in-place save").await;
        pack.set_pack_data("edit", vec![1]).unwrap();
        pack.save().await.unwrap();
        assert_eq!(committed(&path).seq, 2);

        pack.session().remove_files(&[removed]).unwrap();
        pack.save().await.unwrap();
        assert_eq!(committed(&path).seq, 3);
        // A compaction is a commit too, of the same content.
        compact(&pack).await;
        let third = committed(&path);
        assert_eq!(third.seq, 4);
        assert_eq!(
            committed_metadata(&path).name,
            Some(name),
            "never derived again"
        );
        assert_eq!(*pack.header.read().unwrap(), third);
        pack.close().await;
        drop(pack);

        let reopened = Arc::new(MediaPack::open(path, data_dir.path()).await.unwrap());
        assert_eq!(*reopened.header.read().unwrap(), third);
        let view = reopened.get_view().unwrap();
        assert_eq!(
            view.get_file_data(kept).await.unwrap().0,
            b"kept across every save"
        );
    })
}

#[test]
fn opening_repairs_a_torn_header_from_the_trailer() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let path = tmp.path().join("torn.lwpack");
        let pack = new_test_pack(&path, data_dir.path(), "Torn").await;
        let media = insert_staged_audio(&pack, b"survives a torn header").await;
        pack.save().await.unwrap();
        let header = committed(&path);
        pack.close().await;
        drop(pack);

        // The offsets half of the header write landed as garbage.
        damage(&path, 8, &[0xff; 24]);
        assert!(matches!(
            read_index(fs::File::open(&path).unwrap()),
            Err(ReadError::DamagedHeader)
        ));

        let reopened = Arc::new(
            MediaPack::open(path.clone(), data_dir.path())
                .await
                .unwrap(),
        );
        assert_eq!(*reopened.header.read().unwrap(), header);
        assert!(reopened.is_saved());
        let view = reopened.get_view().unwrap();
        assert_eq!(
            view.get_file_data(media).await.unwrap().0,
            b"survives a torn header"
        );
        assert_eq!(
            committed(&path),
            header,
            "the repair is written back for readers"
        );
    })
}

#[test]
fn opening_refuses_a_header_it_cannot_repair_and_leaves_the_file_alone() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let path = tmp.path().join("unrepairable.lwpack");
        let pack = new_test_pack(&path, data_dir.path(), "Unrepairable").await;
        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);

        let len = fs::metadata(&path).unwrap().len();
        damage(&path, 8, &[0xff; 24]);
        damage(&path, len - TRAILER_SIZE as u64, b"not a trailer");
        let before = fs::read(&path).unwrap();

        let error = MediaPack::open(path.clone(), data_dir.path())
            .await
            .err()
            .expect("a pack with no good header or trailer can't be opened");
        assert!(
            matches!(
                error.downcast_ref::<ReadError>(),
                Some(ReadError::Unrepairable)
            ),
            "{error:#}"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    })
}

#[test]
fn save_as_of_a_saved_pack_is_a_plain_copy_with_the_same_name() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let path = tmp.path().join("original.lwpack");
        let copy = tmp.path().join("copy.lwpack");
        let pack = new_test_pack(&path, data_dir.path(), "Original").await;
        insert_staged_audio(&pack, b"copied as committed").await;
        pack.save().await.unwrap();
        let original = committed(&path);

        let saved_as = pack.save_as(&copy, |_, _| {}).await.unwrap().unwrap();
        let copied = committed(&copy);
        assert_eq!(
            committed_metadata(&copy).name,
            committed_metadata(&path).name,
            "the copy is the same pack until its author renames it"
        );
        assert_eq!(*saved_as.header.read().unwrap(), copied);
        assert_eq!(committed(&path), original, "the original is untouched");
        saved_as.close().await;
        drop(saved_as);

        // The copy's trailer is its own, so a repair rebuilds the copy's header.
        damage(&copy, 8, &[0xff; 24]);
        let opened = open_for_writing(
            &mut fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&copy)
                .unwrap(),
        )
        .unwrap();
        assert!(opened.repaired);
        assert_eq!(opened.header, copied);
    })
}

#[test]
fn save_as_with_unsaved_changes_writes_a_fresh_pack() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let path = tmp.path().join("original.lwpack");
        let copy = tmp.path().join("edited-copy.lwpack");
        let pack = new_test_pack(&path, data_dir.path(), "Original").await;
        pack.save().await.unwrap();
        let original = committed(&path);
        pack.set_pack_data("unsaved", vec![1]).unwrap();

        let saved_as = pack.save_as(&copy, |_, _| {}).await.unwrap().unwrap();
        let copied = committed(&copy);
        assert_eq!(copied.seq, 1, "a pack of its own");
        assert_eq!(committed(&path), original, "the original is left as it was");
        assert_eq!(
            copied.index_offset, HEADER_SIZE as u64,
            "no media, so the index follows the header"
        );
        assert_eq!(*saved_as.header.read().unwrap(), copied);
    })
}

#[test]
fn an_untitled_draft_first_saves_as_seq_one_and_gets_its_name() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let destination = tmp.path().join("draft.lwpack");
        let pack = Arc::new(
            MediaPack::new_unsaved(data_dir.path(), "Draft", Some("Some One".into()))
                .await
                .unwrap(),
        );
        insert_staged_audio(&pack, b"draft media").await;

        let opened = pack
            .save_as(&destination, |_, _| {})
            .await
            .unwrap()
            .unwrap();
        let header = committed(&destination);
        assert_eq!(header.seq, 1);
        assert_eq!(
            committed_metadata(&destination).name.unwrap().as_str(),
            "some-one.draft"
        );
        assert_eq!(*opened.header.read().unwrap(), header);
    })
}
