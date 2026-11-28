//! The pack editor's model, free of any UI toolkit: the open pack and its working database
//! (`pack`, `editor_db`), undo history (`history`), and the media pipelines that bring files in
//! (`encode`, `import`, `thumbnail`).
//!
//! The pack editor (`pack-editor-gpui`) edits through `session::Session`; `lw pack` commits
//! straight to a pack through `pack::PackEdit`.
//!
//! Long imports and saves should hold off idle suspend. That is left to the caller (the
//! platform portals involved pull in executor-specific dependencies), which wraps the futures
//! here in its own keep-awake guard.

pub mod changes;
pub mod editor_db;
pub mod encode;
pub mod events;
pub mod history;
pub mod icon;
pub mod import;
pub mod pack;
pub mod recents;
pub mod session;
pub mod thumbnail;
pub mod ui_state;

use std::sync::Arc;

use async_lock::Mutex;

/// The open pack, if any. Shared by everything that reads or writes it; most holders take the
/// lock only long enough to clone the `Arc`.
pub type PackState = Arc<Mutex<Option<Arc<pack::MediaPack>>>>;
