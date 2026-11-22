//! Reading a pack or a mode file off disk.
//!
//! Ported from `config/src-tauri/src/modes.rs` and `state.rs`. The Tauri copy goes away when this
//! crate replaces it, so the two are deliberately not shared in the meantime.

use std::io::{Cursor, Write};
use std::path::PathBuf;

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use shared::{
    behaviour::Behaviour,
    db::migrate,
    mode::{self, Metadata},
    pack::{read_index, Metadata as PackMetadata, RecommendedMode},
};
use tempfile::NamedTempFile;

pub struct PackModeEntry {
    /// The row in the pack, what `RecommendedMode::Pack` names. The mode's own id is
    /// `metadata.id`.
    pub id: u64,
    pub metadata: Metadata,
}

pub struct UploadedModeEntry {
    pub path: PathBuf,
    pub metadata: Metadata,
}

pub struct LoadedPack {
    /// The pack's index, copied out so SQLite can open it. Held for as long as the pack is.
    pub _db_file: NamedTempFile,
    pub metadata: PackMetadata,
    pub modes: Vec<PackModeEntry>,
    /// The pack's behaviour.json, or empty. Only the built-in default modes consult it.
    pub behaviour: Behaviour,
    pub recommended_mode: Option<RecommendedMode>,
    /// What stands for the pack where it's shown (`design/pack-icons.md`): its icon, else a
    /// thumbnail from it. `None` gets the title's first letter instead.
    pub picture: Option<PackPicture>,
}

/// A WebP that stands for a pack.
#[derive(Clone)]
pub struct PackPicture {
    pub image: std::sync::Arc<gpui_kit::Image>,
    /// The pack's own icon, rather than a thumbnail standing in for one.
    pub is_icon: bool,
}

impl PackPicture {
    fn webp(bytes: Vec<u8>, is_icon: bool) -> Self {
        Self {
            image: std::sync::Arc::new(gpui_kit::Image::from_bytes(
                gpui_kit::ImageFormat::Webp,
                bytes,
            )),
            is_icon,
        }
    }
}

impl LoadedPack {
    /// A label the pack's timeline gives the Timeline mode (e.g. "Corruption"), ignored when the
    /// timeline is empty because there is no progression to name.
    pub fn timeline_label(&self) -> Option<&str> {
        self.behaviour
            .timeline
            .as_ref()
            .filter(|timeline| !timeline.stages.is_empty())
            .and_then(|timeline| timeline.label.as_deref())
    }
}

/// Why a pack couldn't be opened, in terms of what the user can do about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackProblem {
    /// Made by an older Lewdware. Packs aren't migrated: the pack editor re-imports or rebuilds.
    OldFormat { found: u8 },
    /// Made by a newer Lewdware than this one.
    NewerFormat { found: u8 },
    /// The file is gone, moved, or on a drive that isn't connected.
    Missing,
    /// Not a Lewdware pack at all.
    NotAPack,
    /// The pack's own structure is damaged.
    Damaged(String),
    /// Anything else (permissions, a broken mode inside the pack, ...), with the reason.
    Other(String),
}

impl PackProblem {
    pub fn classify(error: &anyhow::Error) -> Self {
        use shared::pack::ReadError;
        for cause in error.chain() {
            if let Some(read) = cause.downcast_ref::<ReadError>() {
                return match read {
                    ReadError::UnsupportedVersion(found) if *found < shared::pack::VERSION => {
                        Self::OldFormat { found: *found }
                    }
                    ReadError::UnsupportedVersion(found) => Self::NewerFormat { found: *found },
                    ReadError::InvalidMagic => Self::NotAPack,
                    ReadError::DamagedHeader
                    | ReadError::DamagedIndex
                    | ReadError::Unrepairable
                    | ReadError::NeverSaved => Self::Damaged(read.to_string()),
                    ReadError::IoError(io) if io.kind() == std::io::ErrorKind::NotFound => {
                        Self::Missing
                    }
                    ReadError::IoError(io) => Self::Other(io.to_string()),
                };
            }
            if let Some(io) = cause.downcast_ref::<std::io::Error>() {
                if io.kind() == std::io::ErrorKind::NotFound {
                    return Self::Missing;
                }
            }
        }
        Self::Other(format!("{error:#}"))
    }

    /// The headline: what is wrong with the pack.
    pub fn title(&self) -> &'static str {
        match self {
            Self::OldFormat { .. } => "This pack is in an older format",
            Self::NewerFormat { .. } => "This pack needs a newer Lewdware",
            Self::Missing => "This pack's file can't be found",
            Self::NotAPack => "This isn't a Lewdware pack",
            Self::Damaged(_) => "This pack is damaged",
            Self::Other(_) => "This pack couldn't be opened",
        }
    }

    /// What to do about it.
    pub fn advice(&self) -> String {
        match self {
            Self::OldFormat { .. } => "Lewdware can't read packs from before the current format, and doesn't convert them. Re-import it in the pack editor, or rebuild it there, then choose the new file.".into(),
            Self::NewerFormat { .. } => "It was made with a newer version of Lewdware. Update Lewdware, or choose a different pack.".into(),
            Self::Missing => "It may have been moved, renamed, or stored on a drive that isn't connected. Choose it again, or pick a different pack.".into(),
            Self::NotAPack => "Choose a .lwpack file made with the pack editor.".into(),
            Self::Damaged(reason) => format!("{reason}. Try opening it in the pack editor, or choose a different pack."),
            Self::Other(reason) => format!("{reason}. Choose it again, or pick a different pack."),
        }
    }

    /// The one-line form, for the toast when a freshly chosen pack is refused.
    pub fn summary(&self) -> String {
        format!("{}. {}", self.title(), self.advice())
    }
}

pub fn load_pack(path: PathBuf) -> anyhow::Result<LoadedPack> {
    let mut file = std::fs::File::open(&path)?;
    let (header, index) = read_index(&mut file)?;

    let mut db_file = NamedTempFile::new()?;
    db_file.as_file_mut().write_all(&index)?;

    let manager = SqliteConnectionManager::file(db_file.path());
    let pool = Pool::builder().build(manager)?;
    let mut conn = pool.get()?;
    migrate(&mut conn)?;
    let metadata = PackMetadata::read(&conn)?;

    let mut stmt = conn.prepare("SELECT id, file FROM modes")?;
    let modes = stmt
        .query_and_then([], |row| {
            let id = row.get("id")?;
            let data: Vec<u8> = row.get("file")?;
            let (_, metadata) = mode::read_mode_metadata(&mut Cursor::new(data))?;
            Ok(PackModeEntry { id, metadata })
        })?
        .collect::<anyhow::Result<Vec<_>>>()?;
    drop(stmt);

    // A pack whose behaviour cannot be read still opens; it just offers no behaviour-derived
    // options, which is what an empty document means anyway.
    let behaviour = Behaviour::read(&conn)
        .inspect_err(|error| tracing::warn!("Could not read the pack's behaviour: {error}"))
        .unwrap_or_default();

    // Only for show: a pack whose picture can't be read still opens.
    let picture = match shared::pack::read_icon_of(&mut file, &header) {
        Ok(Some(icon)) => Some(PackPicture::webp(icon, true)),
        _ => shared::pack::fallback_picture(&mut file, &conn)
            .inspect_err(|error| tracing::warn!("Could not read the pack's picture: {error}"))
            .ok()
            .flatten()
            .map(|thumbnail| PackPicture::webp(thumbnail, false)),
    };

    Ok(LoadedPack {
        _db_file: db_file,
        picture,
        recommended_mode: metadata.recommended_mode.clone(),
        metadata,
        modes,
        behaviour,
    })
}

pub fn load_mode_file(path: PathBuf) -> anyhow::Result<UploadedModeEntry> {
    let mut file = std::fs::File::open(&path)?;
    let (_, metadata) = mode::read_mode_metadata(&mut file)?;
    Ok(UploadedModeEntry { path, metadata })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::pack::ReadError;

    fn problem(error: ReadError) -> PackProblem {
        PackProblem::classify(&anyhow::Error::from(error))
    }

    #[test]
    fn an_older_format_is_called_old() {
        assert_eq!(
            problem(ReadError::UnsupportedVersion(1)),
            PackProblem::OldFormat { found: 1 }
        );
    }

    #[test]
    fn a_newer_format_is_called_newer() {
        assert_eq!(
            problem(ReadError::UnsupportedVersion(shared::pack::VERSION + 1)),
            PackProblem::NewerFormat {
                found: shared::pack::VERSION + 1
            }
        );
    }

    #[test]
    fn a_missing_file_is_missing() {
        let error = load_pack(PathBuf::from("/nonexistent/gone.lwpack"))
            .err()
            .unwrap();
        assert_eq!(PackProblem::classify(&error), PackProblem::Missing);
    }

    #[test]
    fn a_text_file_is_not_a_pack() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.lwpack");
        std::fs::write(&path, vec![b'x'; 4096]).unwrap();
        let error = load_pack(path).err().unwrap();
        assert_eq!(PackProblem::classify(&error), PackProblem::NotAPack);
    }
}
