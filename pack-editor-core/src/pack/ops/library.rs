//! Recorded edits for media, tags, artists and per-file attributes, as functions over a connection.
//! See `super` for the contract. Also the library's reads that the session's media index can't
//! answer: what the Tags and Artists views list, which slots a file fills, where thumbnails are.

#[allow(unused_imports)]
use super::*;

pub use crate::pack::labels::MediaUsageTarget;
use crate::pack::{ArtistSummary, MediaUsage, TagRow};
use shared::behaviour::editor as behaviour_editor;

// ── Files ───────────────────────────────────────────────────────────────────────────────────

/// Removes files from the pack: one undo entry that also empties any slot pointing at them, so
/// undo brings back the file and the reference together. The bytes stay until history lets go of
/// them, so this is quick even for a large selection.
pub fn remove_files(store: &impl Store, ids: &[u64]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let label = if ids.len() == 1 {
        "Remove media item".to_string()
    } else {
        format!("Remove {} media items", ids.len())
    };
    store.remove_media(&label, ids, |tx| {
        behaviour_editor::clear_media_slots(tx, ids)?;
        Ok(())
    })
}

/// New content for a file already in the pack, for [`replace_media`]: where it is in the pack,
/// and what it is.
#[derive(Debug, Clone)]
pub struct Replacement {
    pub info: shared::encode::FileInfo,
    /// The source file's hash (`media.hash`, unique in the pack).
    pub hash: blake3::Hash,
    pub offset: u64,
    pub length: u64,
    pub thumbnail_length: Option<u64>,
}

/// Points file `id` at new content (`design/lw-pack.md`, "`replace_media`"): its place in the
/// pack, hash and file info change, and it keeps its id, so its tags, artists, slots and every
/// reference to it stay. Its name keeps its stem and takes `extension`, when that's given and
/// differs.
///
/// With `lw`'s store the old content is garbage as soon as this commits. The editor's store
/// records the old values, so undo puts them back, but the editor doesn't use this yet: its
/// garbage accounting would have to keep the old bytes for that undo (they're referenced only
/// from history).
pub fn replace_media(
    store: &impl Store,
    id: u64,
    replacement: &Replacement,
    extension: Option<&str>,
) -> Result<()> {
    let parts = replacement.info.to_parts();
    store.write("Replace media item", 0, &[id], |tx| {
        let name: String = tx
            .query_row(
                "SELECT file_name FROM live_media WHERE id = ?",
                params![id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| anyhow!("media {id} isn't in the pack"))?;
        let name = match extension {
            Some(extension) => with_extension(&name, extension),
            None => name,
        };
        tx.execute(
            "UPDATE media SET file_name = ?, file_type = ?, width = ?, height = ?,
                              transparent = ?, duration = ?, audio = ?, hash = ?,
                              \"offset\" = ?, length = ?, thumbnail_length = ?
             WHERE id = ?",
            params![
                name,
                parts.file_type.as_str(),
                parts.width,
                parts.height,
                parts.transparent,
                parts.duration,
                parts.audio,
                replacement.hash.as_bytes(),
                replacement.offset,
                replacement.length,
                replacement.thumbnail_length,
                id,
            ],
        )?;
        Ok(())
    })
}

/// Records where files came from (`media.origin`): each one's path relative to the folder it was
/// added from, `/`-separated, or `None`. `lw pack sync` goes by it; the editor doesn't show it.
pub fn set_origins(store: &impl Store, origins: &[(u64, Option<&str>)]) -> Result<()> {
    if origins.is_empty() {
        return Ok(());
    }
    let ids: Vec<u64> = origins.iter().map(|(id, _)| *id).collect();
    store.write("Set media origin", 0, &ids, |tx| {
        let mut statement = tx.prepare("UPDATE media SET origin = ? WHERE id = ?")?;
        for (id, origin) in origins {
            statement.execute(params![origin, id])?;
        }
        Ok(())
    })
}

/// Every file's origin (see [`set_origins`]), by id. Files without one are left out.
pub fn origins(connection: &Connection) -> Result<std::collections::HashMap<u64, String>> {
    let mut statement =
        connection.prepare("SELECT id, origin FROM live_media WHERE origin IS NOT NULL")?;
    let origins = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(origins)
}

/// `name` with its extension (what follows the last `.`, if anything precedes it) replaced by
/// `extension`, or `extension` added.
fn with_extension(name: &str, extension: &str) -> String {
    let stem = match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    };
    format!("{stem}.{extension}")
}

/// Renames one file. A name another file already has is refused with a message rather than
/// adjusted: the author typed it, and a silently different name would be a surprise.
pub fn set_file_name(store: &impl Store, id: u64, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        bail!("A file name can't be empty");
    }
    let result = store.write("Rename media item", 0, &[id], |tx| {
        tx.execute(
            "UPDATE media SET file_name = ? WHERE id = ?",
            params![name, id],
        )?;
        Ok(())
    });
    match result {
        Err(error) if violates_unique_constraint(&error, "file_name") => {
            bail!("A file named \"{name}\" already exists")
        }
        other => other,
    }
}

/// Moves audio between the mutually exclusive background (unmarked) and popup roles.
pub fn set_popup_audio(store: &impl Store, ids: &[u64], popup: bool) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let label = if popup {
        "Move audio to Popup"
    } else {
        "Move audio to Background"
    };
    store.write(label, 0, ids, |tx| {
        for id in ids {
            let file_type: Option<String> = tx
                .query_row(
                    "SELECT file_type FROM live_media WHERE id = ?",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            if file_type.as_deref() != Some("audio") {
                bail!("Only audio files can be assigned an audio role");
            }
            if popup {
                labels::apply_tag(tx, *id, tags::POPUP_AUDIO_TAG)?;
            } else {
                tx.execute(
                    "DELETE FROM media_tags WHERE media_id = ? AND tag_id IN
                     (SELECT id FROM tags WHERE name = ?)",
                    params![id, tags::POPUP_AUDIO_TAG],
                )?;
            }
        }
        Ok(())
    })
}

// ── Reads ───────────────────────────────────────────────────────────────────────────────────

/// Every tag the author can edit, with how much of the pack uses it. Includes tags only the
/// behaviour document names (a caption's tag, a stage's), which the media index can't see.
pub fn tag_rows(connection: &Connection) -> Result<Vec<TagRow>> {
    let mut statement = connection.prepare_cached(
        "SELECT tags.name,
                COUNT(DISTINCT media.id),
                (SELECT COUNT(*) FROM behaviour_content_group_tag t WHERE t.tag_id = tags.id)
                  + (SELECT COUNT(*) FROM behaviour_content_entry_tag t WHERE t.tag_id = tags.id),
                (SELECT COUNT(*) FROM behaviour_stage_tag t WHERE t.tag_id = tags.id)
         FROM tags
         LEFT JOIN media_tags ON media_tags.tag_id = tags.id
         LEFT JOIN live_media media ON media.id = media_tags.media_id
         GROUP BY tags.id ORDER BY tags.name COLLATE NOCASE",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(TagRow {
            name: row.get(0)?,
            media_count: row.get(1)?,
            content_uses: row.get(2)?,
            experience_uses: row.get(3)?,
        })
    })?;
    Ok(rows
        .collect::<rusqlite::Result<Vec<TagRow>>>()?
        .into_iter()
        .filter(|row| !tags::is_managed(&row.name))
        .collect())
}

/// Every artist, with how many visible files credit them.
pub fn artist_rows(connection: &Connection) -> Result<Vec<ArtistSummary>> {
    let mut statement = connection.prepare_cached(
        "SELECT artists.name, COUNT(media.id) FROM artists
         LEFT JOIN media_artists ON media_artists.artist_id = artists.id
         LEFT JOIN live_media media ON media.id = media_artists.media_id
         GROUP BY artists.id ORDER BY artists.name COLLATE NOCASE",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(ArtistSummary {
            name: row.get(0)?,
            media_count: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every media slot pointing at `media`, as an author would name it: what removing the file would
/// also clear, and the inspector's "Used as".
pub fn media_usage(connection: &Connection, media: u64) -> Result<Vec<MediaUsage>> {
    let mut usage = Vec::new();
    let (wallpaper, splash): (Option<u64>, Option<u64>) = connection
        .query_row(
            "SELECT wallpaper, splash FROM behaviour_content",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or((None, None));
    if wallpaper == Some(media) {
        usage.push(MediaUsage {
            label: "Wallpaper".to_string(),
            target: MediaUsageTarget::Wallpaper,
        });
    }
    if splash == Some(media) {
        usage.push(MediaUsage {
            label: "Splash".to_string(),
            target: MediaUsageTarget::Splash,
        });
    }
    let mut statement = connection.prepare_cached(
        "SELECT id, label FROM behaviour_stage WHERE wallpaper = ? ORDER BY position",
    )?;
    let stages: Vec<(String, String)> = statement
        .query_map(params![media], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, label) in stages {
        usage.push(MediaUsage {
            label: format!("Wallpaper for \"{label}\""),
            target: MediaUsageTarget::Stage { id },
        });
    }
    Ok(usage)
}

/// The volume a file has been given, or `None` at full ("no opinion").
pub fn audio_volume(connection: &Connection, id: u64) -> Result<Option<f64>> {
    Ok(behaviour_editor::audio_attributes(connection, &[id])?
        .into_iter()
        .next()
        .and_then(|(_, attributes)| attributes.volume))
}

/// Where the thumbnails stored for `ids` are in the pack, as `(id, offset, length)`: straight
/// after each file's own bytes. Files without one, and ids that don't exist, are left out. The
/// bytes are read by `MediaPack::thumbnails`.
pub fn thumbnail_ranges(connection: &Connection, ids: &[u64]) -> Result<Vec<(u64, u64, u64)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let selected = media_id_array(ids)?;
    let mut statement = connection.prepare_cached(
        "SELECT id, \"offset\" + length, thumbnail_length FROM media
         WHERE id IN (SELECT value FROM rarray(?)) AND thumbnail_length > 0",
    )?;
    let rows = statement.query_map(params![selected], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
