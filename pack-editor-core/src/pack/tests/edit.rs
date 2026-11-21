//! Editing a pack without the editor (`pack/edit.rs`, `design/lw-pack.md` step 11c): the same
//! edit commits the same index either way, an edit that doesn't commit leaves the pack as it
//! was, and the editor and `PackEdit` stay out of each other's way.

use std::collections::BTreeMap;

use rusqlite::types::Value;
use tempfile::{tempdir, TempDir};

use super::storage::crash_image;
use super::*;
use crate::pack::{
    edit::OpenOptions,
    failpoints::{self, Step},
    ops,
    store::Store,
    working_copy, PackEdit,
};

const A: &[u8] = &[0xa1; 3000];
const B: &[u8] = &[0xb2; 5000];
const C: &[u8] = &[0xc3; 7000];
const D: &[u8] = &[0xd4; 4000];

/// A saved pack with A, B and C: B tagged `old` and used as the wallpaper, and the editor
/// closed.
struct Saved {
    _tmp: TempDir,
    data: TempDir,
    path: PathBuf,
    a: u64,
    b: u64,
    c: u64,
}

impl Saved {
    async fn new() -> Self {
        let tmp = tempdir().unwrap();
        let data = tempdir().unwrap();
        let path = tmp.path().join("pack.lwpack");
        let pack = new_test_pack(&path, data.path(), "Saved").await;
        let a = insert_staged_audio(&pack, A).await;
        let b = insert_staged_audio(&pack, B).await;
        let c = insert_staged_audio(&pack, C).await;
        pack.session()
            .write_for_tests(|store| ops::add_tag_to_files(store, &[b], "old"))
            .unwrap();
        pack.fill_media_slot(MediaSlot::Wallpaper, b, false)
            .unwrap();
        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);
        Self {
            _tmp: tmp,
            data,
            path,
            a,
            b,
            c,
        }
    }

    fn open(&self) -> PackEdit {
        PackEdit::open(&self.path, self.data.path(), OpenOptions::default()).unwrap()
    }
}

/// The same few edits, through whichever store: tags, an artist, a rename, removing a file that
/// carries a tag and fills a slot, and metadata.
fn edits(store: &impl Store, a: u64, b: u64, c: u64) -> Result<()> {
    ops::add_tag_to_files(store, &[a, b], "feet")?;
    ops::add_artist_to_files(store, &[a, c], "someone")?;
    ops::rename_tag(store, "old", "new")?;
    ops::library::remove_files(store, &[b])?;
    ops::lifecycle::set_metadata(
        store,
        MetadataField::Description(Some("Edited".to_string())),
    )?;
    Ok(())
}

/// The index `path` commits, read the way the engine reads it.
fn committed_index(path: &Path) -> rusqlite::Connection {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let index = shared::pack::open_for_writing(&mut file)
        .unwrap()
        .index
        .unwrap();
    runtime_index(&index)
}

/// Every row of every table in `index`, sorted, without the commit's generation (random per
/// commit).
fn rows(index: &rusqlite::Connection) -> BTreeMap<String, Vec<String>> {
    let tables: Vec<String> = index
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    tables
        .into_iter()
        .map(|table| {
            let mut statement = index
                .prepare(&format!("SELECT * FROM \"{table}\""))
                .unwrap();
            let columns = statement.column_count();
            let mut rows: Vec<String> = statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|i| row.get::<_, Value>(i))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .map(|row| format!("{:?}", row.unwrap()))
                .filter(|row| !row.contains("__pack_editor_archive_generation"))
                .collect();
            rows.sort();
            (table, rows)
        })
        .collect()
}

#[test]
fn an_edit_commits_the_same_index_as_the_editor_saving_it() {
    smol::block_on(async {
        let saved = Saved::new().await;
        let (a, b, c) = (saved.a, saved.b, saved.c);
        let copy = saved._tmp.path().join("copy.lwpack");
        fs::copy(&saved.path, &copy).unwrap();

        let pack = Arc::new(
            MediaPack::open(saved.path.clone(), saved.data.path())
                .await
                .unwrap(),
        );
        pack.session()
            .write_for_tests(|store| edits(store, a, b, c))
            .unwrap();
        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);

        let edit = PackEdit::open(&copy, saved.data.path(), OpenOptions::default()).unwrap();
        edits(&edit.store(), a, b, c).unwrap();
        edit.commit().await.unwrap();

        let (by_editor, by_edit) = (committed_index(&saved.path), committed_index(&copy));
        assert_eq!(rows(&by_edit), rows(&by_editor));
        // What made the comparison worth having: B went, with its tag and the slot.
        let media: Vec<u64> = by_edit
            .prepare("SELECT id FROM media ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(media, [a, c]);
    })
}

#[test]
fn a_removed_file_is_cleared_from_the_pack_as_soon_as_it_commits() {
    smol::block_on(async {
        let saved = Saved::new().await;
        let edit = saved.open();
        ops::library::remove_files(&edit.store(), &[saved.b]).unwrap();
        edit.commit().await.unwrap();
        let bytes = fs::read(&saved.path).unwrap();
        assert!(!bytes.windows(64).any(|window| window == &B[..64]));
        assert!(bytes.windows(64).any(|window| window == &A[..64]));
    })
}

#[test]
fn an_edit_dropped_without_committing_leaves_the_pack_byte_for_byte() {
    smol::block_on(async {
        let saved = Saved::new().await;
        let before = fs::read(&saved.path).unwrap();
        let mut edit = saved.open();
        edit.append_raw_media(raw_audio(D), D, None).unwrap();
        ops::add_tag_to_files(&edit.store(), &[saved.a], "feet").unwrap();
        assert!(fs::metadata(&saved.path).unwrap().len() > before.len() as u64);
        drop(edit);
        assert_eq!(fs::read(&saved.path).unwrap(), before);
    })
}

#[test]
fn a_failed_commit_leaves_the_pack_byte_for_byte() {
    smol::block_on(async {
        let saved = Saved::new().await;
        let before = fs::read(&saved.path).unwrap();
        let mut edit = saved.open();
        // Appended media puts the index at the tail, past everything committed.
        edit.append_raw_media(raw_audio(D), D, None).unwrap();
        ops::add_tag_to_files(&edit.store(), &[saved.a], "feet").unwrap();
        failpoints::arm(&saved.path, Step::IndexSynced, || {});
        edit.commit().await.unwrap_err();
        assert_eq!(fs::read(&saved.path).unwrap(), before);

        let reopened = saved.open();
        assert_eq!(reopened.header(), engine_view(&saved.path).unwrap().0);
    })
}

/// A failure after the header write may have committed. Then the edit is in the pack, and
/// nothing is cut off.
#[test]
fn a_commit_that_fails_after_its_header_lands_is_kept() {
    smol::block_on(async {
        let saved = Saved::new().await;
        let opened_at = saved.open().header();
        let mut edit = saved.open();
        let d = edit.append_raw_media(raw_audio(D), D, None).unwrap();
        failpoints::arm(&saved.path, Step::HeaderWritten, || {});
        edit.commit().await.unwrap_err();

        let (header, media) = engine_view(&saved.path).unwrap();
        assert_eq!(header.seq, opened_at.seq + 1);
        assert_eq!(media.get(&d).map(Vec::as_slice), Some(D));
    })
}

#[test]
fn an_edit_is_refused_while_the_editor_has_the_pack_open() {
    smol::block_on(async {
        let saved = Saved::new().await;
        let pack = MediaPack::open(saved.path.clone(), saved.data.path())
            .await
            .unwrap();
        let error = PackEdit::open(&saved.path, saved.data.path(), OpenOptions::default())
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "the pack is open in the pack editor");
        pack.close().await;
        drop(pack);
        saved.open();
    })
}

/// The editor left a working copy with nothing to commit (as a crash right after a save does).
/// `PackEdit` leaves it alone, and the editor drops it on the next open, since it's of the
/// commit before, and opens the pack as edited.
#[test]
fn the_editor_drops_a_clean_working_copy_after_an_edit() {
    smol::block_on(async {
        let saved = Saved::new().await;
        let image = tempdir().unwrap();
        {
            let pack = Arc::new(
                MediaPack::open(saved.path.clone(), saved.data.path())
                    .await
                    .unwrap(),
            );
            pack.session()
                .write_for_tests(|store| ops::add_tag_to_files(store, &[saved.c], "draft"))
                .unwrap();
            pack.save().await.unwrap();
            crash_image(&saved.path, saved.data.path(), image.path());
            pack.close().await;
        }
        let (path, data) = (image.path().join("pack.lwpack"), image.path().join("data"));
        assert!(working_copy::saved_dir(&data, &path).is_dir());

        let edit = PackEdit::open(&path, &data, OpenOptions::default()).unwrap();
        ops::add_tag_to_files(&edit.store(), &[saved.a], "feet").unwrap();
        edit.commit().await.unwrap();

        let pack = MediaPack::open(path.clone(), &data).await.unwrap();
        assert!(!pack.discarded_stale_draft());
        let files = pack.get_files().await.unwrap();
        let tags = |id: u64| {
            files
                .iter()
                .find(|file| file.id == id)
                .unwrap()
                .tags
                .clone()
        };
        assert!(tags(saved.a).contains(&"feet".to_string()));
        assert!(tags(saved.c).contains(&"draft".to_string()));
        pack.close().await;
    })
}

/// The editor left a draft with work to commit (it crashed). `PackEdit` refuses it, and with
/// `discard_draft` throws it away; the editor then opens the pack as `PackEdit` left it.
#[test]
fn a_draft_with_work_to_commit_is_refused_unless_discarded() {
    smol::block_on(async {
        let saved = Saved::new().await;
        let image = tempdir().unwrap();
        {
            let pack = Arc::new(
                MediaPack::open(saved.path.clone(), saved.data.path())
                    .await
                    .unwrap(),
            );
            pack.session()
                .write_for_tests(|store| ops::add_tag_to_files(store, &[saved.c], "draft"))
                .unwrap();
            crash_image(&saved.path, saved.data.path(), image.path());
            pack.close().await;
        }
        let (path, data) = (image.path().join("pack.lwpack"), image.path().join("data"));
        let before = fs::read(&path).unwrap();

        let refused = PackEdit::open(&path, &data, OpenOptions::default())
            .err()
            .unwrap();
        assert!(refused.to_string().contains("--discard-draft"), "{refused}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(working_copy::saved_dir(&data, &path).is_dir());

        let edit = PackEdit::open(
            &path,
            &data,
            OpenOptions {
                discard_draft: true,
            },
        )
        .unwrap();
        assert!(!working_copy::saved_dir(&data, &path).exists());
        ops::add_tag_to_files(&edit.store(), &[saved.a], "feet").unwrap();
        edit.commit().await.unwrap();

        let pack = MediaPack::open(path.clone(), &data).await.unwrap();
        let files = pack.get_files().await.unwrap();
        let tags = |id: u64| {
            files
                .iter()
                .find(|file| file.id == id)
                .unwrap()
                .tags
                .clone()
        };
        assert!(tags(saved.a).contains(&"feet".to_string()));
        assert!(!tags(saved.c).contains(&"draft".to_string()));
        pack.close().await;
    })
}
