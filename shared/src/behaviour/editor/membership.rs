//! Which stages a file is in, and putting it in or taking it out of one.
//!
//! A stage's tags are its rule; per-file membership is stored beside them as overrides
//! (`behaviour_stage_media`, `ContentSelection::added` / `removed`) and never as tags on the file.
//! See `design/stage-content.md`.
//!
//! Overrides are the author's intent and stay put when tags change. One the tags have since come to
//! agree with is *dormant*: it changes nothing now, and is not reported as overridden, but it still
//! holds if the tags change back. Setting a file's membership is the only thing that drops one: an
//! answer the tags already give needs no override.

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;

use crate::behaviour::db::{read_stage_overrides, read_stage_tags, write_stage_overrides};
use crate::behaviour::schema::ContentSelection;

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct StageMembership {
    pub id: String,
    pub label: String,
    pub member: bool,
    /// Whether `member` is the author's say-so rather than the tags': the file is in or out by
    /// hand, and the tags alone would say otherwise.
    pub overridden: bool,
}

/// The tags a file carries, as the pack holds them right now.
pub fn media_tags(conn: &Connection, media: u64) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT t.name FROM media_tags AS mt JOIN tags AS t ON t.id = mt.tag_id
         WHERE mt.media_id = ?1 ORDER BY t.name",
    )?;
    let tags = statement
        .query_map(params![media], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(tags)
}

/// One stage's selection: its tag rule and its overrides. Not the stage's media slots.
pub fn stage_selection(conn: &Connection, stage: &str) -> Result<Option<ContentSelection>> {
    let Some(restricts) = restricts(conn, stage)? else {
        return Ok(None);
    };
    Ok(Some(ContentSelection {
        tags: if restricts {
            Some(read_stage_tags(conn, stage, false)?)
        } else {
            None
        },
        exclude: read_stage_tags(conn, stage, true)?,
        added: read_stage_overrides(conn, stage, true)?,
        removed: read_stage_overrides(conn, stage, false)?,
        ..ContentSelection::default()
    }))
}

/// Every stage, in timeline order, and whether `media` is in it.
pub fn stage_membership(conn: &Connection, media: u64) -> Result<Vec<StageMembership>> {
    let tags = media_tags(conn, media)?;
    let mut statement = conn.prepare("SELECT id, label FROM behaviour_stage ORDER BY position")?;
    let stages: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    stages
        .into_iter()
        .map(|(id, label)| {
            let selection = stage_selection(conn, &id)?.unwrap_or_default();
            let member = selection.selects(media, &tags);
            Ok(StageMembership {
                overridden: member != selection.tags_select(&tags),
                member,
                id,
                label,
            })
        })
        .collect()
}

/// Puts `media` into `stage` (`member`) or takes them out.
///
/// Each file gets an override only where the tags would say otherwise; where they already agree,
/// any override the file had goes, so it follows the tags from now on.
pub fn set_stage_membership(
    tx: &Transaction<'_>,
    stage: &str,
    media: &[u64],
    member: bool,
) -> Result<()> {
    edit_overrides(tx, stage, media, |selection, tags| {
        (member != selection.tags_select(tags)).then_some(member)
    })
}

/// Drops the overrides `media` have in `stage`, dormant or not, so the tags decide for them again.
pub fn reset_stage_membership(tx: &Transaction<'_>, stage: &str, media: &[u64]) -> Result<()> {
    edit_overrides(tx, stage, media, |_, _| None)
}

/// Rewrites the override of each of `media` to what `decide` says: `Some(added)`, or `None` for
/// none at all.
fn edit_overrides(
    tx: &Transaction<'_>,
    stage: &str,
    media: &[u64],
    decide: impl Fn(&ContentSelection, &[String]) -> Option<bool>,
) -> Result<()> {
    let Some(mut selection) = stage_selection(tx, stage)? else {
        bail!("that stage is no longer in the timeline");
    };
    for &id in media {
        selection.added.retain(|&other| other != id);
        selection.removed.retain(|&other| other != id);
        match decide(&selection, &media_tags(tx, id)?) {
            Some(true) => selection.added.push(id),
            Some(false) => selection.removed.push(id),
            None => {}
        }
    }
    write_stage_overrides(tx, stage, &selection.added, &selection.removed)
}

/// Whether the stage restricts what it shows, rather than showing the whole pack.
pub fn stage_restricts_content(conn: &Connection, id: &str) -> Result<bool> {
    Ok(restricts(conn, id)?.unwrap_or(false))
}

fn restricts(conn: &Connection, id: &str) -> Result<Option<bool>> {
    Ok(conn
        .query_row(
            "SELECT restricts_content FROM behaviour_stage WHERE id = ?",
            params![id],
            |row| row.get(0),
        )
        .optional()?)
}
