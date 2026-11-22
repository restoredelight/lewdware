//! What the editor remembers about how it was left, across packs and runs: the last media tab
//! (the Tauri editor kept it in `localStorage`). Read once when a pack opens, written when it
//! changes. It's a convenience, so a missing, unreadable or unwritable file is just "no
//! preference".

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::recents::editor_data_dir;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct UiState {
    /// The media tab last shown ("popups", "audio", "all-media"), which a pack opens on.
    #[serde(default)]
    pub last_media_tab: Option<String>,
}

fn file() -> Result<PathBuf> {
    Ok(editor_data_dir()?.join("ui-state.json"))
}

pub fn load() -> UiState {
    file().map(|path| load_from(&path)).unwrap_or_default()
}

/// Remembers `tab` as the last media tab, leaving the rest as it was.
pub fn remember_media_tab(tab: &str) -> Result<()> {
    let path = file()?;
    let mut state = load_from(&path);
    if state.last_media_tab.as_deref() == Some(tab) {
        return Ok(());
    }
    state.last_media_tab = Some(tab.to_string());
    save_to(&path, &state)
}

fn load_from(path: &Path) -> UiState {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_to(path: &Path, state: &UiState) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_a_missing_or_garbled_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("ui-state.json");
        assert_eq!(load_from(&path), UiState::default());
        let state = UiState {
            last_media_tab: Some("audio".into()),
        };
        save_to(&path, &state).unwrap();
        assert_eq!(load_from(&path), state);
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load_from(&path), UiState::default());
    }
}
