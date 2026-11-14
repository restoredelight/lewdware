mod behaviour;
mod cleanup;
mod content;
mod format;
mod labels;
mod library;
mod lifecycle;
mod media;
mod reuse;
mod save_property;
mod saving;
mod session;
mod storage;
mod thumbnails;
mod timeline;
mod timing;
mod view;
mod working_copy;

use rusqlite::params;
use shared::behaviour::Behaviour;

use super::*;
use rusqlite::TransactionBehavior;

pub(super) async fn new_test_pack(pack_path: &Path, data_dir: &Path, name: &str) -> MediaPack {
    MediaPack::new(pack_path.to_path_buf(), data_dir, name)
        .await
        .unwrap()
}

/// What a reader sees: each media id in the committed index, with the bytes at its offset.
pub(super) fn engine_view(
    path: &Path,
) -> Result<
    (
        shared::pack::Header,
        std::collections::BTreeMap<u64, Vec<u8>>,
    ),
    shared::pack::ReadError,
> {
    let mut file = fs::File::open(path)?;
    let (header, index) = shared::pack::read_index(&mut file)?;
    let runtime = runtime_index(&index);
    let mut statement = runtime
        .prepare("SELECT id, \"offset\", length FROM media")
        .unwrap();
    let rows: Vec<(u64, u64, u64)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut media = std::collections::BTreeMap::new();
    for (id, offset, length) in rows {
        let mut bytes = vec![0; length as usize];
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))?;
        std::io::Read::read_exact(&mut file, &mut bytes)?;
        media.insert(id, bytes);
    }
    Ok((header, media))
}

/// A committed index (as `shared::pack::read_index` returns it), opened for queries.
pub(super) fn runtime_index(index: &[u8]) -> rusqlite::Connection {
    let mut connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .deserialize_read_exact(rusqlite::MAIN_DB, index, index.len(), true)
        .unwrap();
    connection
}

/// Drops undo history, as closing the pack does: deleted media only undo kept is garbage then.
pub(super) async fn drop_history(pack: &MediaPack) {
    pack.db_execute(|mut conn| {
        let tx = conn.transaction()?;
        crate::editor_db::drop_history(&tx)?;
        tx.commit()?;
        Ok(())
    })
    .await
    .unwrap();
}

/// Compacts `pack` whatever its garbage, and checks that it did.
pub(super) async fn compact(pack: &MediaPack) {
    let compacted = pack.compact(CompactWhen::Always, |_, _| {}).await.unwrap();
    assert_eq!(compacted, Compacted::Done);
}

// Insert a minimal audio row with `content` appended to the pack as its bytes, as an import
// would. A fresh UUID is its file name, since callers routinely insert several of these against
// the same pack and `media.file_name` is UNIQUE.
// Returns the assigned media id.
pub(super) async fn insert_staged_audio(pack: &MediaPack, content: &[u8]) -> u64 {
    let filename = Uuid::new_v4().to_string();
    let hash_bytes = *blake3::hash(content).as_bytes();
    let id = pack
        .db_execute(move |mut conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id: u64 = tx.query_row(
                "INSERT INTO media (file_name, file_type, duration, hash) \
                 VALUES (?, 'audio', 1.0, ?) RETURNING id",
                params![filename, hash_bytes],
                |row| row.get("id"),
            )?;
            tx.commit()?;
            Ok(id)
        })
        .await
        .unwrap();
    pack.append_raw_media(id, content.to_vec(), None)
        .await
        .unwrap();
    id
}

pub(super) async fn read_pack_behaviour(pack: &MediaPack) -> Behaviour {
    pack.get_behaviour().await.unwrap()
}

/// Like `insert_staged_audio`, but every call is guaranteed a unique hash and file name (the
/// `media` table has a UNIQUE constraint on both) by appending a never-repeated counter to
/// the content, and using a fresh UUID as the DB `file_name`, regardless of what content the caller passes in -- proptest-generated
/// byte vectors are short and likely to collide otherwise.
pub(super) async fn add_staged_file(
    pack: &MediaPack,
    content: &[u8],
    unique: u64,
) -> (u64, Vec<u8>) {
    let mut content = content.to_vec();
    content.extend_from_slice(&unique.to_le_bytes());

    let filename = Uuid::new_v4().to_string();
    let hash_bytes = *blake3::hash(&content).as_bytes();
    let id = pack
        .db_execute(move |mut conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id: u64 = tx.query_row(
                "INSERT INTO media (file_name, file_type, duration, hash) \
                 VALUES (?, 'audio', 1.0, ?) RETURNING id",
                params![filename, hash_bytes],
                |row| row.get("id"),
            )?;
            tx.commit()?;
            Ok(id)
        })
        .await
        .unwrap();
    pack.append_raw_media(id, content.clone(), None)
        .await
        .unwrap();

    (id, content)
}

/// Reads back a surviving file's bytes from the pack, via the same code path the app's file
/// preview/download uses.
pub(super) async fn read_back(pack: &MediaPack, id: u64) -> Vec<u8> {
    pack.get_view().unwrap().get_file_data(id).await.unwrap().0
}

/// The thumbnails `pack` has for `ids`, read the way the media grid reads them. That blocks, and
/// mustn't run on a runtime thread, so it runs on a thread of its own.
pub(super) fn read_thumbnails(pack: &MediaPack, ids: &[u64]) -> Vec<(u64, Vec<u8>)> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| pack.thumbnails(ids).unwrap())
            .join()
            .unwrap()
    })
}
