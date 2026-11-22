//! The pack's icon (`design/pack-icons.md`): an undoable metadata edit, which each commit writes
//! before its index for header-only readers, and which compaction and Save As carry.

use shared::pack::{read_icon_at, read_index};
use tempfile::tempdir;

use super::*;

/// Stand-ins for WebPs: right magic, anything after.
const ICON: &[u8] = b"RIFF\x10\0\0\0WEBPVP8 the first icon";
const OTHER: &[u8] = b"RIFF\x10\0\0\0WEBPVP8 a second, longer icon";

/// What the engine and config read: the header's icon, and the index's.
fn committed_icon(path: &Path) -> Option<Vec<u8>> {
    let from_header = read_icon_at(path).unwrap();
    let (_, index) = read_index(fs::File::open(path).unwrap()).unwrap();
    let from_index = shared::pack::index_icon(&runtime_index(&index)).unwrap();
    assert_eq!(from_header, from_index, "the header's icon is the index's");
    from_header
}

#[test]
fn an_icon_is_committed_undone_and_carried_through_compaction_and_save_as() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let path = tmp.path().join("icon.lwpack");
        let pack = new_test_pack(&path, data_dir.path(), "Icon").await;
        insert_staged_audio(&pack, b"some media").await;
        pack.save().await.unwrap();
        assert_eq!(committed_icon(&path), None);

        let mut session = Session::open(pack.clone()).unwrap();
        assert!(
            session
                .set_metadata(MetadataField::Icon(Some(ICON.to_vec())))
                .unwrap()
                .value
        );
        assert_eq!(session.icon().unwrap().as_deref(), Some(ICON));
        pack.save().await.unwrap();
        assert_eq!(committed_icon(&path).as_deref(), Some(ICON));

        // Saves that reuse the previous index's space keep it too.
        for title in ["One", "Two", "Three"] {
            session
                .set_metadata(MetadataField::Title(title.into()))
                .unwrap();
            pack.save().await.unwrap();
            assert_eq!(committed_icon(&path).as_deref(), Some(ICON));
        }

        session
            .set_metadata(MetadataField::Icon(Some(OTHER.to_vec())))
            .unwrap();
        pack.save().await.unwrap();
        assert_eq!(committed_icon(&path).as_deref(), Some(OTHER));

        session.undo().unwrap();
        assert_eq!(session.icon().unwrap().as_deref(), Some(ICON));
        pack.save().await.unwrap();
        assert_eq!(committed_icon(&path).as_deref(), Some(ICON));

        // Something for the compaction to drop.
        let removed = insert_staged_audio(&pack, b"removed media, garbage once saved").await;
        session.remove_files(&[removed]).unwrap();
        pack.save().await.unwrap();
        drop_history(&pack).await;
        compact(&pack).await;
        assert_eq!(committed_icon(&path).as_deref(), Some(ICON));

        let copy = tmp.path().join("copy.lwpack");
        let saved_as = pack.save_as(&copy, |_, _| {}).await.unwrap().unwrap();
        assert_eq!(committed_icon(&copy).as_deref(), Some(ICON));
        saved_as.close().await;
        drop(saved_as);

        session.set_metadata(MetadataField::Icon(None)).unwrap();
        pack.save().await.unwrap();
        assert_eq!(committed_icon(&path), None);
        drop(session);
        pack.close().await;
    })
}

#[test]
fn an_icon_has_to_be_a_webp() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("p.lwpack"), data_dir.path(), "P").await;
        let mut session = Session::open(pack.clone()).unwrap();
        assert!(session
            .set_metadata(MetadataField::Icon(Some(b"\x89PNG not webp".to_vec())))
            .is_err());
        drop(session);
        pack.close().await;
    })
}
