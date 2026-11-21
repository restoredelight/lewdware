//! How an edit is recorded, apart from what it changes. See `design/lw-pack.md`, "The editing
//! layer".
//!
//! The ops (`super::ops`, `super::behaviour`) say what an edit changes, once, and write it through
//! a [`Store`], which decides what else happens with it. The editor's store, [`History`], makes
//! each edit an undo entry and only soft-deletes media, so undo can bring a file back.
//! [`Plain`], `lw pack`'s, runs the same ops as plain transactions on a committed index (see
//! `super::edit`), and deletes for real.
//!
//! The ops read media through the `live_media` view, never `media` itself, so they don't depend
//! on whether a store soft-deletes: in the working copy it leaves out the rows with `deleted`
//! set, and in a committed index (which has no such rows, or column) it's all of them.
//! Writes to a file's own row (renaming it, setting its source) still go to `media`.

use std::{ops::Deref, rc::Rc};

use anyhow::Result;
use rusqlite::{
    params, types::Value, vtab::array::Array, Connection, Transaction, TransactionBehavior,
};

use crate::history;

/// What the ops write through: a connection to a pack's tables, and how an edit on it is
/// recorded. Reads go to the connection directly (it derefs to one).
pub trait Store: Deref<Target = Connection> {
    /// One edit, as one transaction, called `label` (what the undo list shows). `storage_bytes`
    /// is how much of the pack the edit adds outside the media table (an embedded mode), and
    /// `media_refs` the files it affects, which must outlive the edit in a store that can undo
    /// it.
    fn write<T>(
        &self,
        label: &str,
        storage_bytes: u64,
        media_refs: &[u64],
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let (value, _) = self.write_with_media_refs(label, storage_bytes, |tx| {
            Ok((operation(tx)?, media_refs.to_vec()))
        })?;
        Ok(value)
    }

    /// [`Store::write`], for an edit that only knows the files it affects once its transaction
    /// has begun (renaming a tag affects whatever carries it then). Also returns whether the edit
    /// may have changed anything: `false` only when the store knows it changed nothing.
    fn write_with_media_refs<T>(
        &self,
        label: &str,
        storage_bytes: u64,
        operation: impl FnOnce(&Transaction<'_>) -> Result<(T, Vec<u64>)>,
    ) -> Result<(T, bool)>;

    /// Removes files from the pack's content as one edit, running `operation` in the same
    /// transaction first (to let go of what refers to them).
    fn remove_media<T>(
        &self,
        label: &str,
        ids: &[u64],
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T>;

    /// Removes files from the pack's content inside an edit already running on `tx` (one of this
    /// store's). The edit names them in its `media_refs`.
    fn delete_media(&self, tx: &Transaction<'_>, ids: &[u64]) -> Result<()>;
}

/// The editor's store, on a working copy: every edit is an undo entry (`crate::history`), and
/// removing a file only sets its `deleted`, so its bytes stay in the pack for undo until history
/// drops it.
#[derive(Clone, Copy)]
pub struct History<'a>(pub &'a Connection);

impl Deref for History<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.0
    }
}

impl Store for History<'_> {
    fn write_with_media_refs<T>(
        &self,
        label: &str,
        storage_bytes: u64,
        operation: impl FnOnce(&Transaction<'_>) -> Result<(T, Vec<u64>)>,
    ) -> Result<(T, bool)> {
        history::record_with_media_refs(self.0, label, storage_bytes, operation)
    }

    fn remove_media<T>(
        &self,
        label: &str,
        ids: &[u64],
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        history::record_media_visibility(self.0, label, ids, true, operation)
    }

    fn delete_media(&self, tx: &Transaction<'_>, ids: &[u64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        tx.execute(
            "UPDATE media SET deleted = TRUE WHERE id IN (SELECT value FROM rarray(?))",
            params![id_array(ids)],
        )?;
        Ok(())
    }
}

/// `lw pack`'s store, on a committed index (`super::edit::PackEdit`): every edit is one plain
/// transaction, and removing a file deletes its row. The schema's cascades take its tags,
/// artists and behaviour rows with it, and empty the slots that pointed at it, which is what the
/// editor's export makes of a deleted file.
#[derive(Clone, Copy)]
pub struct Plain<'a>(pub &'a Connection);

impl Deref for Plain<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.0
    }
}

impl Store for Plain<'_> {
    fn write_with_media_refs<T>(
        &self,
        _label: &str,
        _storage_bytes: u64,
        operation: impl FnOnce(&Transaction<'_>) -> Result<(T, Vec<u64>)>,
    ) -> Result<(T, bool)> {
        let before = self.0.total_changes();
        let tx = Transaction::new_unchecked(self.0, TransactionBehavior::Immediate)?;
        let (value, _) = operation(&tx)?;
        tx.commit()?;
        Ok((value, self.0.total_changes() != before))
    }

    fn remove_media<T>(
        &self,
        _label: &str,
        ids: &[u64],
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = Transaction::new_unchecked(self.0, TransactionBehavior::Immediate)?;
        let value = operation(&tx)?;
        self.delete_media(&tx, ids)?;
        tx.commit()?;
        Ok(value)
    }

    fn delete_media(&self, tx: &Transaction<'_>, ids: &[u64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        tx.execute(
            "DELETE FROM media WHERE id IN (SELECT value FROM rarray(?))",
            params![id_array(ids)],
        )?;
        Ok(())
    }
}

fn id_array(ids: &[u64]) -> Array {
    Rc::new(ids.iter().map(|id| Value::Integer(*id as i64)).collect())
}
