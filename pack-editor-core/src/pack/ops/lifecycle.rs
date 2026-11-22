//! Recorded edits for pack metadata and the modes a pack bundles, as functions over a connection.
//! See `super` for the contract.
//!
//! Metadata is also cached on the [`MediaPack`] (its name is shown everywhere), so a caller that
//! changes it calls [`sync_metadata`] after the write lands. Undo and redo already do
//! (`MediaPack::note_history_moved`).

use std::io::Cursor;

use anyhow::{anyhow, bail, Context as _, Result};
use rusqlite::{params, Connection, OptionalExtension};
use shared::mode::Scope;
use shared::pack::{Metadata, RecommendedMode};
use shared::slug::{Slug, RESERVED_SEGMENT};

use crate::pack::Store;
use crate::pack::{MediaPack, MetadataEdit};

/// One field of the pack's metadata, as the Metadata and Modes views edit it.
#[derive(Clone, Debug, PartialEq)]
pub enum MetadataField {
    /// What the pack is shown as. Required: an empty title is refused.
    Title(String),
    /// The pack's identity (`design/identity.md`): must be a valid slug, and not a reserved one.
    Name(String),
    /// `None`, or text that's only whitespace, clears the field.
    Creator(Option<String>),
    Description(Option<String>),
    Version(Option<String>),
    RecommendedMode(Option<RecommendedMode>),
    /// The pack's icon: a square WebP of at most 512×512, as [`crate::icon`] renders it. `None`
    /// removes it.
    Icon(Option<Vec<u8>>),
}

impl MetadataField {
    fn label(&self) -> &'static str {
        match self {
            Self::Title(_) => "Rename pack",
            Self::Name(_) => "Change pack name",
            Self::Creator(_) => "Edit pack creator",
            Self::Description(_) => "Edit pack description",
            Self::Version(_) => "Edit pack version",
            Self::RecommendedMode(_) => "Set recommended mode",
            Self::Icon(Some(_)) => "Set pack icon",
            Self::Icon(None) => "Remove pack icon",
        }
    }

    /// Trims text, turns blank optional text into `None`, and refuses a blank title or an invalid
    /// name.
    fn into_edit(self) -> Result<MetadataEdit> {
        fn optional(value: Option<String>) -> Option<String> {
            value
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        }
        Ok(match self {
            Self::Title(title) => {
                let title = title.trim();
                if title.is_empty() {
                    bail!("The pack needs a title.");
                }
                MetadataEdit::Title(title.to_string())
            }
            Self::Name(name) => MetadataEdit::Name(validate_pack_name(name.trim())?),
            Self::Creator(value) => MetadataEdit::Creator(optional(value)),
            Self::Description(value) => MetadataEdit::Description(optional(value)),
            Self::Version(value) => MetadataEdit::Version(optional(value)),
            Self::RecommendedMode(value) => MetadataEdit::RecommendedMode(value),
            Self::Icon(Some(icon)) if !shared::pack::is_webp(&icon) => {
                bail!("A pack icon has to be a WebP image.")
            }
            Self::Icon(icon) => MetadataEdit::Icon(icon),
        })
    }
}

/// `name` as a pack name, or why it can't be one, as the details panel says it.
pub fn validate_pack_name(name: &str) -> Result<Slug> {
    let slug = Slug::parse(name).map_err(|error| anyhow!("The name {error}."))?;
    if slug.is_reserved() {
        bail!("Names starting with \"{RESERVED_SEGMENT}\" are kept for Lewdware's own.");
    }
    Ok(slug)
}

/// The name to offer in place of the pack's own, when its title or author has changed since the
/// name was derived from them (or it was set by hand): `design/identity.md`, "In the editor".
/// `None` when the name already fits, or when the pack has no name yet (it gets one at its first
/// save).
///
/// Without an author the suggestion's suffix is seeded from the current name, so it stays the
/// same from one render to the next.
pub fn suggested_name(metadata: &Metadata) -> Option<Slug> {
    let current = metadata.name.as_ref()?;
    let author = metadata.creator.as_deref();
    if current.is_derived_from(author, &metadata.title) {
        return None;
    }
    Some(Slug::derive_seeded(
        author,
        &metadata.title,
        current.as_str().as_bytes(),
    ))
}

/// Sets one metadata field. `Ok(false)` when it already had that value (no undo entry).
pub fn set_metadata(store: &impl Store, field: MetadataField) -> Result<bool> {
    let label = field.label();
    let edit = field.into_edit()?;
    store.write(label, 0, &[], |tx| edit.write(tx))
}

/// The pack's icon (`design/pack-icons.md`), if it has one.
pub fn icon(connection: &Connection) -> Result<Option<Vec<u8>>> {
    Ok(shared::pack::index_icon(connection)?)
}

/// Brings the pack's cached metadata (its name, for the toolbar, recents and the window title) in
/// line with the database after a write that may have changed it.
pub fn sync_metadata(pack: &MediaPack, connection: &Connection) -> Result<()> {
    *pack.metadata.write().unwrap() = Metadata::read(connection)?;
    Ok(())
}

/// A mode bundled with the pack, described from its `.lwmode` header and metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct EmbeddedMode {
    /// The row in the pack (what `RecommendedMode::Pack` points at).
    pub id: u64,
    /// The mode's own identity, the same across rebuilds of it. Unique within the pack.
    pub mode_id: Slug,
    pub scope: Scope,
    pub name: String,
    pub author: Option<String>,
    pub version: Option<String>,
    pub option_count: usize,
    /// Bytes.
    pub size: u64,
}

/// Reads a `.lwmode` file's description. Fails for anything that isn't one.
pub fn describe_mode(id: u64, bytes: &[u8]) -> Result<EmbeddedMode> {
    let (_, metadata) = shared::mode::read_mode_metadata(Cursor::new(bytes))?;
    Ok(EmbeddedMode {
        id,
        option_count: metadata.all_options().len(),
        mode_id: metadata.id,
        scope: metadata.scope,
        name: metadata.name,
        author: metadata.author,
        version: metadata.version,
        size: bytes.len() as u64,
    })
}

/// Every mode in the pack, in the order they were added.
pub fn modes(connection: &Connection) -> Result<Vec<EmbeddedMode>> {
    let mut statement = connection.prepare("SELECT id, file FROM modes ORDER BY id")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, u64>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut modes = Vec::new();
    for row in rows {
        let (id, bytes) = row?;
        modes.push(describe_mode(id, &bytes).with_context(|| format!("Mode {id} is unreadable"))?);
    }
    Ok(modes)
}

/// What [`add_mode`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct AddedMode {
    pub mode: EmbeddedMode,
    /// The pack already had a mode with this id, and this replaced it: the cheap way to ship a
    /// new version of a mode, since players keep its options and storage. The mode it replaced.
    pub replaced: Option<EmbeddedMode>,
}

/// Adds a built `.lwmode` file to the pack. Mode ids are unique within a pack, so one with the id
/// of a mode the pack already has is an update: it replaces that mode, in the same row (so a
/// recommendation of it still holds). Refuses one that isn't a mode, one with a reserved id, and
/// the very file the pack already has.
pub fn add_mode(store: &impl Store, bytes: Vec<u8>) -> Result<AddedMode> {
    let candidate = describe_mode(0, &bytes).context("That file isn't a Lewdware mode")?;
    if candidate.mode_id.is_reserved() {
        bail!(
            "\"{}\" has the id {}, which is kept for Lewdware's own modes",
            candidate.name,
            candidate.mode_id
        );
    }
    let existing = modes(store)?
        .into_iter()
        .find(|mode| mode.mode_id == candidate.mode_id);
    if let Some(existing) = &existing {
        let same: bool = store.query_row(
            "SELECT file = ? FROM modes WHERE id = ?",
            params![bytes, existing.id],
            |row| row.get(0),
        )?;
        if same {
            bail!("\"{}\" is already in this pack", existing.name);
        }
    }
    match existing {
        None => {
            let label = format!("Add mode \"{}\"", candidate.name);
            let id = store.write(&label, candidate.size, &[], |tx| {
                Ok(tx.query_row(
                    "INSERT INTO modes (file) VALUES (?) RETURNING id",
                    params![bytes],
                    |row| row.get(0),
                )?)
            })?;
            Ok(AddedMode {
                mode: EmbeddedMode { id, ..candidate },
                replaced: None,
            })
        }
        Some(existing) => {
            let label = format!("Update mode \"{}\"", candidate.name);
            store.write(&label, candidate.size, &[], |tx| {
                tx.execute(
                    "UPDATE modes SET file = ? WHERE id = ?",
                    params![bytes, existing.id],
                )?;
                Ok(())
            })?;
            Ok(AddedMode {
                mode: EmbeddedMode {
                    id: existing.id,
                    ..candidate
                },
                replaced: Some(existing),
            })
        }
    }
}

/// Removes a mode. If it was the recommended mode, the recommendation goes back to automatic in
/// the same undo entry.
pub fn remove_mode(store: &impl Store, id: u64) -> Result<()> {
    let bytes: Option<Vec<u8>> = store
        .query_row("SELECT file FROM modes WHERE id = ?", [id], |row| {
            row.get(0)
        })
        .optional()?;
    let Some(bytes) = bytes else {
        bail!("That mode isn't in the pack any more");
    };
    let label = match describe_mode(id, &bytes) {
        Ok(mode) => format!("Remove mode \"{}\"", mode.name),
        Err(_) => "Remove mode".to_string(),
    };
    store.write(&label, bytes.len() as u64, &[], |tx| {
        tx.execute(
            "UPDATE pack_metadata
             SET recommended_mode_kind = NULL, recommended_mode_id = NULL
             WHERE singleton = 1 AND recommended_mode_kind = 'pack' AND recommended_mode_id = ?",
            [id],
        )?;
        tx.execute("DELETE FROM modes WHERE id = ?", [id])?;
        Ok(())
    })
}
