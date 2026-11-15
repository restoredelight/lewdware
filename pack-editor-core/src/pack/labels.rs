//! Tags and artists: the associations themselves, and keeping the behaviour document's
//! mentions of a tag in step when one is renamed, merged, or deleted.

use super::*;

use anyhow::Result;
use rusqlite::{params, TransactionBehavior};
use serde::Serialize;
use shared::{behaviour::Behaviour, tags};

/// The stored behaviour document, assembled from the `behaviour_*` tables. The mapping is entirely
/// [`Behaviour`]'s business, and everything here goes on working with whole values.
pub(super) fn read_behaviour(connection: &rusqlite::Connection) -> Result<Behaviour> {
    Behaviour::read(connection)
}

pub(super) fn tag_media_ids(tx: &rusqlite::Transaction<'_>, tag: &str) -> Result<Vec<u64>> {
    let mut statement = tx.prepare(
        "SELECT mt.media_id FROM media_tags mt
         JOIN tags t ON t.id = mt.tag_id WHERE t.name = ?",
    )?;
    let ids = statement
        .query_map([tag], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

pub(super) fn artist_media_ids(tx: &rusqlite::Transaction<'_>, artist: &str) -> Result<Vec<u64>> {
    let mut statement = tx.prepare(
        "SELECT ma.media_id FROM media_artists ma
         JOIN artists a ON a.id = ma.artist_id WHERE a.name = ?",
    )?;
    let ids = statement
        .query_map([artist], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

impl MediaPack {
    pub async fn get_tag_summaries(&self) -> Result<Vec<TagSummary>> {
        self.db_execute(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT tags.name, COUNT(media.id) FROM tags
                 LEFT JOIN media_tags ON media_tags.tag_id = tags.id
                 LEFT JOIN media ON media.id = media_tags.media_id AND media.deleted = FALSE
                 GROUP BY tags.id ORDER BY tags.name COLLATE NOCASE",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(TagSummary {
                    name: row.get(0)?,
                    media_count: row.get(1)?,
                })
            })?;
            // Same filter as `get_all_tags`: the Tags tab never lists a tag the author can't edit.
            Ok(rows
                .collect::<rusqlite::Result<Vec<TagSummary>>>()?
                .into_iter()
                .filter(|summary| !tags::is_managed(&summary.name))
                .collect())
        })
        .await
    }

    /// Every tag the pack knows about, with how much of it uses each.
    ///
    /// One query rather than the three-way merge the Tags tab used to do in TypeScript — over the
    /// whole behaviour document, the media list, and a summary — which needed the document resident
    /// to answer a question SQL can answer directly.
    ///
    /// `content_uses` and `experience_uses` are counted separately because they are different
    /// answers to "what breaks if I delete this?": one is captions and groups, the other is which
    /// media a timeline stage selects.
    pub async fn get_tag_rows(&self) -> Result<Vec<TagRow>> {
        self.db_execute(move |conn| ops::library::tag_rows(&conn))
            .await
    }

    /// Every media slot pointing at `media`, described the way an author would recognize it.
    ///
    /// Deleting a file clears the slots referencing it, which is right and is a surprising thing to
    /// discover afterwards — the pack quietly stops having a wallpaper. Naming them beforehand is
    /// what makes that a decision rather than an accident.
    ///
    /// Includes stages of a switched-off timeline, deliberately: those slots still exist, and a
    /// removal would still empty them.
    pub async fn get_media_usage(&self, media: u64) -> Result<Vec<MediaUsage>> {
        self.db_execute(move |conn| ops::library::media_usage(&conn, media))
            .await
    }

    pub async fn get_tags(&self, id: u64) -> Result<Vec<String>> {
        self.db_execute(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT tags.name FROM media_tags LEFT JOIN tags ON media_tags.tag_id = tags.id WHERE media_tags.media_id = ?",
            )?;
            let rows = stmt.query_map(params![id], |row| row.get("name"))?;
            rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
        })
        .await
    }

    /// Bulk get-or-create + associate, for a caller (the Edgeware importer) that already knows a
    /// media file's full tag set up front. Not recorded in history: an import's entry covers it.
    pub async fn add_tags(&self, id: u64, tags: Vec<String>) -> Result<()> {
        if tags.is_empty() {
            return Ok(());
        }
        self.db_execute(move |mut conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for tag in &tags {
                tx.execute("INSERT OR IGNORE INTO tags (name) VALUES (?)", params![tag])?;
                let tag_id: u64 =
                    tx.query_row("SELECT id FROM tags WHERE name = ?", params![tag], |row| {
                        row.get("id")
                    })?;
                tx.execute(
                    "INSERT OR IGNORE INTO media_tags (media_id, tag_id) VALUES (?, ?)",
                    params![id, tag_id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.mark_unsaved();
        Ok(())
    }

    /// Bulk get-or-create + associate, for a caller (media import, and the Edgeware importer's
    /// converted attribution) that already knows a media file's full artist set up front rather
    /// than adding artists one at a time via the UI -- unlike `add_artist`, an artist here
    /// doesn't need to already exist.
    pub async fn add_artists(&self, id: u64, artists: Vec<String>) -> Result<()> {
        if artists.is_empty() {
            return Ok(());
        }
        self.db_execute(move |mut conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for artist in &artists {
                tx.execute(
                    "INSERT OR IGNORE INTO artists (name) VALUES (?)",
                    params![artist],
                )?;
                let artist_id: u64 = tx.query_row(
                    "SELECT id FROM artists WHERE name = ?",
                    params![artist],
                    |row| row.get("id"),
                )?;
                tx.execute(
                    "INSERT OR IGNORE INTO media_artists (media_id, artist_id) VALUES (?, ?)",
                    params![id, artist_id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.mark_unsaved();
        Ok(())
    }

    pub async fn get_artists(&self, id: u64) -> Result<Vec<String>> {
        self.db_execute(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT artists.name FROM media_artists LEFT JOIN artists ON media_artists.artist_id = artists.id WHERE media_artists.media_id = ?",
            )?;
            let rows = stmt.query_map(params![id], |row| row.get("name"))?;
            rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
        })
        .await
    }

    pub async fn get_all_artists(&self) -> Result<Vec<String>> {
        self.db_execute(move |conn| {
            let mut stmt = conn.prepare("SELECT name FROM artists")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>("name"))?;
            rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
        })
        .await
    }

    pub async fn get_artist_summaries(&self) -> Result<Vec<ArtistSummary>> {
        self.db_execute(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT artists.name, COUNT(media.id) FROM artists
                 LEFT JOIN media_artists ON media_artists.artist_id = artists.id
                 LEFT JOIN media ON media.id = media_artists.media_id AND media.deleted = FALSE
                 GROUP BY artists.id ORDER BY artists.name COLLATE NOCASE",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(ArtistSummary {
                    name: row.get(0)?,
                    media_count: row.get(1)?,
                })
            })?;
            rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
        })
        .await
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaUsageTarget {
    Wallpaper,
    Splash,
    Stage { id: String },
}

#[derive(Serialize)]
pub struct MediaUsage {
    pub label: String,
    pub target: MediaUsageTarget,
}

/// Get-or-create a tag and attach it to one media file. Used for the managed markers, which is
/// why it doesn't go through the author-facing commands (those refuse the reserved namespace).
pub(super) fn apply_tag(tx: &rusqlite::Transaction<'_>, media_id: u64, tag: &str) -> Result<()> {
    tx.execute("INSERT OR IGNORE INTO tags (name) VALUES (?)", params![tag])?;
    let tag_id: u64 = tx.query_row("SELECT id FROM tags WHERE name = ?", params![tag], |row| {
        row.get(0)
    })?;
    tx.execute(
        "INSERT OR IGNORE INTO media_tags (media_id, tag_id) VALUES (?, ?)",
        params![media_id, tag_id],
    )?;
    Ok(())
}
