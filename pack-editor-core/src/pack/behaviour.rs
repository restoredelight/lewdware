//! Reading and writing the pack's behaviour document, and the media slots it addresses.

use super::labels::{apply_tag, read_behaviour};
use super::media::delete_unreferenced_scenery;
use super::*;

use anyhow::{bail, Result};
use rusqlite::{params, OptionalExtension};
use shared::behaviour::editor as behaviour_editor;
use shared::{
    behaviour::{Behaviour, MediaSlot},
    tags,
};

impl MediaPack {
    /// Reads a named blob from the pack's `pack_data` table (e.g. `"behaviour"`). `None` if the
    /// pack doesn't carry an entry with this name -- a pack predating this key, or never written
    /// by a tool that populates it, is expected, not an error. Mirrors the engine's own
    /// `lewdware::media::pack::MediaPack::get_pack_data`.
    pub async fn get_pack_data(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let name = name.to_string();
        self.db_execute(move |conn| {
            conn.query_row(
                "SELECT blob FROM pack_data WHERE name = ?",
                params![name],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
        .await
    }

    /// The stored behaviour document, whole. The editor's surfaces read through typed queries
    /// instead; whole-document reads remain useful at serialization boundaries and in tests.
    pub async fn get_behaviour(&self) -> Result<Behaviour> {
        self.db_execute(move |conn| read_behaviour(&conn)).await
    }

    /// Seeds a newly-created draft with converted behaviour and metadata.
    ///
    /// Conversion establishes the draft's initial contents; it is not an author edit and must not
    /// occupy undo history. The pack remains unsaved, so the first later author edit still gets an
    /// ordinary history entry relative to this imported baseline.
    pub async fn initialize_from_conversion(
        &self,
        behaviour: Behaviour,
        metadata: Metadata,
        icon: Option<Vec<u8>>,
    ) -> Result<()> {
        let metadata_for_db = metadata.clone();
        self.db_execute(move |mut connection| {
            let tx =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            write_behaviour(&tx, &behaviour)?;
            metadata_for_db.update(&tx)?;
            shared::pack::set_index_icon(&tx, icon.as_deref())?;
            tx.commit()?;
            Ok(())
        })
        .await?;
        *self.metadata.write().unwrap() = metadata;
        self.mark_unsaved();
        Ok(())
    }

    /// Points each of `slots` at `media_id`, but only those still empty.
    pub async fn fill_empty_slots_from_conversion(
        &self,
        slots: Vec<MediaSlot>,
        media_id: u64,
    ) -> Result<Vec<MediaSlot>> {
        let filled = self
            .db_execute(move |mut connection| {
                let tx = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let mut filled = Vec::new();

                for slot in &slots {
                    if behaviour_editor::slot_value(&tx, slot)?.is_some() {
                        continue;
                    }

                    if behaviour_editor::set_media_slot(&tx, slot, Some(media_id)).is_ok() {
                        filled.push(slot.clone());
                    }
                }

                tx.commit()?;
                Ok(filled)
            })
            .await?;

        if !filled.is_empty() {
            self.mark_unsaved();
        }

        Ok(filled)
    }

    /// Runs one read against the behaviour tables, on a pooled connection off the calling thread.
    pub async fn behaviour_query<T, F>(&self, query: F) -> Result<T>
    where
        T: Send + 'static,
        F: Fn(&rusqlite::Connection) -> Result<T> + Send + 'static,
    {
        self.db_execute(move |conn| query(&conn)).await
    }
}

/// Runs one author action against the behaviour tables, on a connection the caller holds
/// ([`Session::edit`](crate::session::Session::edit) is the caller). Returns the outcome and
/// whether the edit changed anything. Doesn't mark the pack unsaved.
///
/// Every typed behaviour mutation goes through here, because they all need the same envelope
/// and getting it subtly different in twenty places is exactly how the old whole-document
/// writer accumulated its defects. The envelope is:
///
/// - **One transaction, one undo entry.** `edit` runs inside `Store::write_with_media_refs`,
///   which records a changeset the size of what actually changed and skips the entry entirely
///   when nothing did. `label` is the author's word for what they did ("Edit caption"), because
///   that is what they will look for in the undo list.
/// - **The action is prepared first**, inside the same transaction, and what it works out is
///   what the rest of it runs on. [`Prepared::retiring`] runs after the document write, so "is
///   this still referenced?" is asked of the document the edit produced.
/// - **The two phases share one decision, by value.** `prepare` returns it and `apply` receives
///   it, so the rows are written from what was read before anything changed.
///
/// `apply` writes; it does not first check whether writing is necessary. An `oninput` that
/// lands on the value already stored still runs its UPDATE, and still spends no undo entry and
/// leaves the pack saved -- because the changeset it produces is empty, which is what both of
/// those now key off.
pub fn behaviour_edit_on<P: Send + 'static>(
    store: &impl Store,
    action: BehaviourAction<P>,
) -> Result<(BehaviourOutcome, bool)> {
    let BehaviourAction {
        label,
        prepare,
        apply,
    } = action;
    store.write_with_media_refs(&label, 0, move |tx| {
        // Asked of the pack as it stands *now*, before anything is written: what this
        // stage's scenery is is a question only the pre-edit document can answer.
        let Prepared { value, retiring } = prepare(tx)?;

        // Handed what `prepare` worked out, so the rows are written from the same decision.
        apply(tx, value)?;

        // Asked *after* the edit, so "still referenced" means what it means once the
        // action has happened -- a wallpaper the retired stage shared with another
        // stage stays.
        let mut deleted_ids = Vec::new();
        for media in &retiring {
            if let Some(id) = delete_unreferenced_scenery(store, tx, *media)? {
                deleted_ids.push(id);
            }
        }

        // The retired file's bytes have to outlive the entry that dropped it, or undo
        // would restore a slot pointing at media the collector has taken away.
        let refs = deleted_ids.clone();
        Ok((BehaviourOutcome { deleted_ids }, refs))
    })
}

/// Points `slot` at `media_id`, marking that file as scenery if the slot is what brought it into
/// the pack, and dropping the file it displaced if that file was only ever this slot's. The body
/// of `fill_media_slot`, separated so it can run either in its own history entry or folded into an
/// open import.
///
/// Returns the id of the displaced file, if it deleted one.
pub(super) fn fill_media_slot_tx(
    store: &impl Store,
    tx: &rusqlite::Transaction<'_>,
    slot: &MediaSlot,
    media_id: u64,
    new_to_pack: bool,
) -> Result<Option<u64>> {
    // The row still has to exist: a slot may only point at media the pack really has, and the
    // picker's answer can be stale by the time it gets here.
    let exists = tx
        .query_row(
            "SELECT 1 FROM live_media WHERE id = ?",
            params![media_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !exists {
        bail!("That media file is no longer in the pack");
    }
    if new_to_pack {
        apply_tag(tx, media_id, tags::EXPLICIT_ONLY_TAG)?;
    }

    let displaced = behaviour_editor::slot_value(tx, slot)?;
    // Set, not fill: replacing what a slot points at is the whole of "Replace".
    behaviour_editor::set_media_slot(tx, slot, Some(media_id))?;
    // Replacing a slot's file is the other way it stops being used, and it has to clean up after
    // itself exactly as clearing does -- otherwise every Replace leaves the old wallpaper in the
    // pack as a file marked out of popups and referenced by nothing.
    let deleted = match displaced {
        Some(previous) if previous != media_id => delete_unreferenced_scenery(store, tx, previous)?,
        _ => None,
    };
    Ok(deleted)
}

/// The history label a slot operation records under. Named for what the author did, not for the
/// field: "Set wallpaper" is what they'll look for in the undo list.
pub(super) fn slot_label(slot: &MediaSlot) -> &'static str {
    match slot {
        MediaSlot::Wallpaper | MediaSlot::StageWallpaper { .. } => "Set wallpaper",
        MediaSlot::Splash => "Set splash",
        MediaSlot::StageAudio { .. } => "Set stage audio",
        MediaSlot::StageEntrySplash { .. } => "Set stage splash",
        MediaSlot::StageEntrySound { .. } | MediaSlot::StagePromptSound { .. } => "Set stage sound",
    }
}

pub(super) fn write_behaviour(tx: &rusqlite::Transaction<'_>, behaviour: &Behaviour) -> Result<()> {
    behaviour.write(tx)
}
