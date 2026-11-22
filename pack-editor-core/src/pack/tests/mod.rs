mod behaviour;
mod cleanup;
mod content;
mod edit;
mod format;
mod icon;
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
use shared::behaviour::{Behaviour, MediaSlot};

use super::behaviour::{fill_media_slot_tx, slot_label, write_behaviour};
use super::*;
use crate::history;
use crate::pack::ops::lifecycle::MetadataField;
use crate::session::Session;
use rusqlite::TransactionBehavior;

/// `tokio::time::timeout`'s shape: `Err` if `future` hasn't finished within `limit`.
pub(super) async fn timeout<F: std::future::Future>(
    limit: std::time::Duration,
    future: F,
) -> Result<F::Output, ()> {
    futures_lite::future::or(async { Ok(future.await) }, async {
        smol::Timer::after(limit).await;
        Err(())
    })
    .await
}

pub(super) async fn new_test_pack(pack_path: &Path, data_dir: &Path, name: &str) -> Arc<MediaPack> {
    Arc::new(
        MediaPack::new(pack_path.to_path_buf(), data_dir, name, None)
            .await
            .unwrap(),
    )
}

/// Edits a test pack the way the editor does, through a [`Session`], plus the few fixtures no
/// author action covers.
pub(super) trait Edit {
    /// A session over the pack, for the next edit or several. It holds one of the pack's pooled
    /// connections until it's dropped.
    fn session(&self) -> Session;

    /// Points `slot` at `media`, marked as scenery first if `new_to_pack`, in one undo entry:
    /// what importing a file into a slot does (`encode::process_file_into_slot`), without the
    /// import. With `new_to_pack: false` it's [`Session::set_media_slot`].
    fn fill_media_slot(
        &self,
        slot: MediaSlot,
        media: u64,
        new_to_pack: bool,
    ) -> Result<Option<u64>>;

    /// Writes a named blob into `pack_data`, in one undo entry.
    fn set_pack_data(&self, name: &str, blob: Vec<u8>) -> Result<()>;

    /// Replaces the whole behaviour document in one undo entry.
    fn replace_behaviour(&self, behaviour: Behaviour, label: String) -> Result<()>;

    /// Sets every metadata field at once, in one undo entry.
    fn set_metadata(&self, metadata: &Metadata) -> Result<()>;
}

impl Edit for Arc<MediaPack> {
    fn session(&self) -> Session {
        Session::open(self.clone()).unwrap()
    }

    fn fill_media_slot(
        &self,
        slot: MediaSlot,
        media: u64,
        new_to_pack: bool,
    ) -> Result<Option<u64>> {
        let applied = self.session().write_for_tests(|connection| {
            connection
                .write_with_media_refs(slot_label(&slot), 0, |tx| {
                    let deleted = fill_media_slot_tx(connection, tx, &slot, media, new_to_pack)?;
                    let refs = [Some(media), deleted].into_iter().flatten().collect();
                    Ok((deleted, refs))
                })
                .map(|(deleted, _)| deleted)
        })?;
        Ok(applied.value)
    }

    fn set_pack_data(&self, name: &str, blob: Vec<u8>) -> Result<()> {
        let label = format!("Edit pack data \"{name}\"");
        self.session().write_for_tests(|connection| {
            history::record(connection, &label, 0, &[], |tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO pack_data (name, blob) VALUES (?, ?)",
                    params![name, blob],
                )?;
                Ok(())
            })
        })?;
        Ok(())
    }

    fn replace_behaviour(&self, behaviour: Behaviour, label: String) -> Result<()> {
        self.session().write_for_tests(|connection| {
            history::record(connection, &label, 0, &[], |tx| {
                write_behaviour(tx, &behaviour)
            })
        })?;
        Ok(())
    }

    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        self.session().write_for_tests(|connection| {
            history::record(connection, "Edit pack metadata", 0, &[], |tx| {
                metadata.update(tx)?;
                Ok(())
            })
        })?;
        *self.metadata.write().unwrap() = metadata.clone();
        Ok(())
    }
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
/// A `.lwmode` with id `id` at `version`, and nothing in it.
pub(super) fn test_mode(id: &str, name: &str, version: &str) -> Vec<u8> {
    shared::mode::mode_file(&shared::mode::Metadata {
        id: shared::slug::Slug::parse(id).unwrap(),
        scope: Default::default(),
        name: name.to_string(),
        description: None,
        version: Some(version.to_string()),
        author: None,
        entrypoint: "main.lua".to_string(),
        entries: Default::default(),
        files: Default::default(),
        needs_permissions: Vec::new(),
    })
}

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
    pack.append_raw_media(raw_audio(content), content.to_vec(), None)
        .await
        .unwrap()
}

/// A minimal audio row for `content`, named with a fresh UUID (`media.file_name` is UNIQUE).
pub(super) fn raw_audio(content: &[u8]) -> RawMedia {
    RawMedia {
        file_name: Uuid::new_v4().to_string(),
        file_type: "audio".to_string(),
        duration: Some(1.0),
        hash: blake3::hash(content).as_bytes().to_vec(),
        ..RawMedia::default()
    }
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

    let id = pack
        .append_raw_media(raw_audio(&content), content.clone(), None)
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
