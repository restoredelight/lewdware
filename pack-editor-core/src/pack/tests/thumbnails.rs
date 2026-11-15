//! Thumbnails in the pack, not the index (`design/pack-storage.md`, plan step 8): each one is
//! stored straight after its media's bytes, and moves, stays or goes with them.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use shared::pack::{read_index, HEADER_SIZE, TRAILER_SIZE};
use tempfile::{tempdir, TempDir};

use super::*;
use crate::pack::save::committed_end;

const P: &[u8] = &[0x51; 6000];
const Q: &[u8] = &[0x62; 4000];
const P_THUMB: &[u8] = &[0x7a; 1700];
const Q_THUMB: &[u8] = &[0x8b; 1300];

/// Imports `bytes` as an image with `thumbnail`, the way the import pipeline does.
async fn import(pack: &MediaPack, name: &str, bytes: &[u8], thumbnail: &[u8]) -> u64 {
    let path = pack.dir().join(format!("encoded-{name}"));
    fs::write(&path, bytes).unwrap();
    let encoded = shared::encode::EncodedFile {
        info: FileInfo::Image {
            width: 64,
            height: 48,
            transparent: false,
        },
        thumbnail: Some(thumbnail.to_vec()),
        path,
        artists: vec![],
        source_url: None,
    };
    pack.add_file(encoded, Path::new(name), blake3::hash(bytes))
        .await
        .unwrap()
        .expect("new content")
        .id
}

/// Each file in the committed index: `(offset, length, thumbnail_length)`.
fn committed_layout(path: &Path) -> BTreeMap<u64, (u64, u64, Option<u64>)> {
    let (_, index) = read_index(fs::File::open(path).unwrap()).unwrap();
    let runtime = runtime_index(&index);
    let mut statement = runtime
        .prepare("SELECT id, \"offset\", length, thumbnail_length FROM media")
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    rows
}

fn contains(path: &Path, needle: &[u8]) -> bool {
    fs::read(path)
        .unwrap()
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The fixture's open pack, until it's released.
struct Pack(Option<Arc<MediaPack>>);

impl std::ops::Deref for Pack {
    type Target = Arc<MediaPack>;
    fn deref(&self) -> &Arc<MediaPack> {
        self.0.as_ref().expect("the pack was released")
    }
}

/// A saved pack with P and Q imported, each with a thumbnail.
struct Fixture {
    _tmp: TempDir,
    data: TempDir,
    path: PathBuf,
    pack: Pack,
    p: u64,
    q: u64,
}

impl Fixture {
    async fn new() -> Self {
        let tmp = tempdir().unwrap();
        let data = tempdir().unwrap();
        let path = tmp.path().join("thumbs.lwpack");
        let pack = new_test_pack(&path, data.path(), "Thumbs").await;
        let p = import(&pack, "p.webp", P, P_THUMB).await;
        let q = import(&pack, "q.webp", Q, Q_THUMB).await;
        pack.save().await.unwrap();
        Self {
            _tmp: tmp,
            data,
            path,
            pack: Pack(Some(pack)),
            p,
            q,
        }
    }

    /// Drops the pack, and with it its lock, so the file can be opened again.
    fn release(&mut self) {
        self.pack.0 = None;
    }

    fn thumbnails(&self) -> Vec<(u64, Vec<u8>)> {
        read_thumbnails(&self.pack, &[self.p, self.q])
    }
}

#[test]
fn an_import_puts_its_thumbnail_after_its_bytes_and_the_index_only_its_length() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("thumbs.lwpack");
        let pack = new_test_pack(&path, tmp.path(), "Thumbs").await;
        let start = committed_end(&pack.header.read().unwrap());
        let p = import(&pack, "p.webp", P, P_THUMB).await;
        let q = import(&pack, "q.webp", Q, Q_THUMB).await;

        let p_end = start + (P.len() + P_THUMB.len()) as u64;
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            p_end + (Q.len() + Q_THUMB.len()) as u64,
            "the next import goes after the thumbnail"
        );
        assert_eq!(
            read_back(&pack, p).await,
            P,
            "the media's bytes are just its own"
        );
        assert_eq!(read_back(&pack, q).await, Q);
        assert_eq!(
            read_thumbnails(&pack, &[q, p]),
            vec![(p, P_THUMB.to_vec()), (q, Q_THUMB.to_vec())]
        );

        pack.save().await.unwrap();
        let layout = committed_layout(&path);
        assert_eq!(
            layout[&p],
            (start, P.len() as u64, Some(P_THUMB.len() as u64))
        );
        assert_eq!(
            layout[&q],
            (p_end, Q.len() as u64, Some(Q_THUMB.len() as u64))
        );
        // What the engine reads is the media alone.
        assert_eq!(engine_view(&path).unwrap().1[&p], P);
        let (_, index) = read_index(fs::File::open(&path).unwrap()).unwrap();
        assert!(
            !index.windows(64).any(|window| window == &P_THUMB[..64]),
            "the index doesn't carry the thumbnail"
        );
        pack.close().await;
    })
}

/// A working copy made from the index (another machine, or a draft that was discarded) finds
/// the thumbnails where the index says they are.
#[test]
fn a_fresh_working_copy_reads_thumbnails_from_the_pack() {
    smol::block_on(async {
        let mut fixture = Fixture::new().await;
        fixture.pack.close().await;
        fixture.release();
        let elsewhere = tempdir().unwrap();
        let reopened = Arc::new(
            MediaPack::open(fixture.path.clone(), elsewhere.path())
                .await
                .unwrap(),
        );
        assert_eq!(
            read_thumbnails(&reopened, &[fixture.p, fixture.q]),
            vec![(fixture.p, P_THUMB.to_vec()), (fixture.q, Q_THUMB.to_vec())]
        );
        reopened.close().await;
    })
}

/// Compaction moves a file and its thumbnail as one range, and drops a deleted file's thumbnail
/// with it.
#[test]
fn a_compaction_moves_thumbnails_with_their_media() {
    smol::block_on(async {
        let fixture = Fixture::new().await;
        fixture.pack.session().remove_files(&[fixture.p]).unwrap();
        drop_history(&fixture.pack).await;
        fixture.pack.save().await.unwrap();
        compact(&fixture.pack).await;

        let header = engine_view(&fixture.path).unwrap().0;
        let extent = (Q.len() + Q_THUMB.len()) as u64;
        assert_eq!(
            committed_layout(&fixture.path)[&fixture.q],
            (
                HEADER_SIZE as u64,
                Q.len() as u64,
                Some(Q_THUMB.len() as u64)
            )
        );
        assert_eq!(header.index_offset, HEADER_SIZE as u64 + extent);
        assert_eq!(
            fs::metadata(&fixture.path).unwrap().len(),
            header.index_end(),
            "nothing else is left"
        );
        assert_eq!(
            header.index_end(),
            header.index_offset + header.index_length + TRAILER_SIZE as u64
        );
        assert_eq!(read_back(&fixture.pack, fixture.q).await, Q);
        assert_eq!(
            read_thumbnails(&fixture.pack, &[fixture.p, fixture.q]),
            vec![(fixture.q, Q_THUMB.to_vec())]
        );
        assert!(!contains(&fixture.path, &P_THUMB[..64]));
        fixture.pack.close().await;
    })
}

/// A compaction with an unsaved import carries the import's thumbnail too.
#[test]
fn a_compaction_carries_an_unsaved_imports_thumbnail() {
    smol::block_on(async {
        let fixture = Fixture::new().await;
        fixture.pack.session().remove_files(&[fixture.p]).unwrap();
        drop_history(&fixture.pack).await;
        fixture.pack.save().await.unwrap();
        let r_thumb = vec![0x9c; 900];
        let r = import(&fixture.pack, "r.webp", &[0x9d; 2500], &r_thumb).await;
        compact(&fixture.pack).await;
        assert_eq!(
            read_thumbnails(&fixture.pack, &[r, fixture.q]),
            vec![(fixture.q, Q_THUMB.to_vec()), (r, r_thumb.clone())]
        );
        fixture.pack.save().await.unwrap();
        assert_eq!(
            committed_layout(&fixture.path)[&r].2,
            Some(r_thumb.len() as u64)
        );
        fixture.pack.close().await;
    })
}

/// A deleted file's thumbnail is cleared with its bytes once undo no longer needs it, and live
/// thumbnails are left alone.
#[test]
fn clearing_takes_a_deleted_files_thumbnail_and_leaves_live_ones() {
    smol::block_on(async {
        let mut fixture = Fixture::new().await;
        fixture.pack.session().remove_files(&[fixture.p]).unwrap();
        fixture.pack.save().await.unwrap();
        assert!(
            contains(&fixture.path, P_THUMB),
            "undo can still bring it back"
        );
        fixture.pack.close().await;
        fixture.release();
        assert!(!contains(&fixture.path, &P_THUMB[..64]));
        assert!(!contains(&fixture.path, &P[..64]));
        assert!(contains(&fixture.path, Q_THUMB));

        let reopened = Arc::new(
            MediaPack::open(fixture.path.clone(), fixture.data.path())
                .await
                .unwrap(),
        );
        assert_eq!(
            read_thumbnails(&reopened, &[fixture.q]),
            vec![(fixture.q, Q_THUMB.to_vec())]
        );
        reopened.close().await;
    })
}

/// Undoing a deletion brings the thumbnail back from where it was.
#[test]
fn undoing_a_deletion_brings_its_thumbnail_back() {
    smol::block_on(async {
        let fixture = Fixture::new().await;
        fixture.pack.session().remove_files(&[fixture.p]).unwrap();
        fixture.pack.save().await.unwrap();
        fixture.pack.session().undo().unwrap();
        fixture.pack.save().await.unwrap();
        assert_eq!(
            committed_layout(&fixture.path)[&fixture.p].2,
            Some(P_THUMB.len() as u64)
        );
        assert_eq!(fixture.thumbnails().len(), 2);
        fixture.pack.close().await;
    })
}

/// "Save as" writes a fresh file; each thumbnail goes with its media.
#[test]
fn save_as_copies_thumbnails_with_their_media() {
    smol::block_on(async {
        let fixture = Fixture::new().await;
        fixture.pack.session().remove_files(&[fixture.p]).unwrap();
        let copy = fixture._tmp.path().join("copy.lwpack");
        let saved = fixture
            .pack
            .save_as(&copy, |_, _| {})
            .await
            .unwrap()
            .expect("a new pack");
        assert_eq!(
            committed_layout(&copy)[&fixture.q],
            (
                HEADER_SIZE as u64,
                Q.len() as u64,
                Some(Q_THUMB.len() as u64)
            )
        );
        assert_eq!(
            read_thumbnails(&saved, &[fixture.q]),
            vec![(fixture.q, Q_THUMB.to_vec())]
        );
        saved.close().await;
        fixture.pack.close().await;
    })
}
