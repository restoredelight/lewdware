//! The modes on offer and the options the selected one presents. Ported from
//! `config/src-tauri/src/modes.rs` and `commands/{modes,pack}.rs`.

use std::collections::HashMap;

use indexmap::IndexMap;
use shared::behaviour::effective_options;
use shared::mode::{Metadata, ModeEntry, OptionValue, Permission, StoredValue};
use shared::pack::RecommendedMode;
use shared::user_config::{AppConfig, Mode, StateKey};

use crate::backend::pack::{LoadedPack, UploadedModeEntry};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Pack,
    Uploaded,
    Builtin,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Pack => "In this pack",
            Source::Uploaded => "Uploaded",
            Source::Builtin => "Built-in",
        }
    }
}

pub struct ModeChoice {
    pub mode: Mode,
    pub name: String,
    pub description: Option<String>,
    pub source: Source,
    /// The pack's author recommends this built-in mode.
    pub recommended: bool,
}

/// Every mode the user can pick: the pack's own, then uploaded files, then the two built-ins.
pub fn mode_choices(
    pack: Option<&LoadedPack>,
    uploaded: &[UploadedModeEntry],
    sandbox: &Metadata,
    experience: &Metadata,
) -> Vec<ModeChoice> {
    let mut choices: Vec<ModeChoice> = pack
        .map(|pack| {
            pack.modes
                .iter()
                .map(|m| ModeChoice {
                    mode: Mode::Pack {
                        id: m.metadata.id.clone(),
                    },
                    name: m.metadata.name.clone(),
                    description: m.metadata.description.clone(),
                    source: Source::Pack,
                    recommended: false,
                })
                .collect()
        })
        .unwrap_or_default();

    choices.extend(uploaded.iter().map(|u| ModeChoice {
        mode: Mode::File {
            path: u.path.clone(),
        },
        name: u.metadata.name.clone(),
        description: u.metadata.description.clone(),
        source: Source::Uploaded,
        recommended: false,
    }));

    // The pack's recommendation nudges, it doesn't restrict. A pack with a timeline may relabel
    // the Sequence mode (the Edgeware converter calls it "Corruption").
    let recommended = pack.and_then(|p| p.recommended_mode.clone());
    let timeline_label = pack.and_then(|p| p.timeline_label());
    choices.push(ModeChoice {
        mode: Mode::Sandbox,
        name: sandbox.name.clone(),
        description: sandbox.description.clone(),
        source: Source::Builtin,
        recommended: matches!(recommended, Some(RecommendedMode::Sandbox)),
    });
    choices.push(ModeChoice {
        mode: Mode::Experience,
        name: timeline_label.unwrap_or(&experience.name).to_string(),
        description: experience.description.clone(),
        source: Source::Builtin,
        recommended: matches!(recommended, Some(RecommendedMode::Experience)),
    });
    choices
}

/// The mode a newly picked pack starts on: the embedded mode its author recommends, or failing
/// that its first embedded mode, otherwise the built-in its author recommends, otherwise Sandbox
/// (a plain content pack recommends Sandbox).
pub fn initial_mode(pack: &LoadedPack) -> Mode {
    let recommended = match pack.recommended_mode {
        Some(RecommendedMode::Pack { id }) => pack.modes.iter().find(|m| m.id == id),
        _ => None,
    };
    if let Some(mode) = recommended.or(pack.modes.first()) {
        return Mode::Pack {
            id: mode.metadata.id.clone(),
        };
    }
    match pack.recommended_mode {
        Some(RecommendedMode::Experience) => Mode::Experience,
        _ => Mode::Sandbox,
    }
}

/// The metadata of the mode `mode` selects, if it's still on offer.
pub fn metadata_for<'a>(
    mode: &Mode,
    pack: Option<&'a LoadedPack>,
    uploaded: &'a [UploadedModeEntry],
    sandbox: &'a Metadata,
    experience: &'a Metadata,
) -> Option<&'a Metadata> {
    match mode {
        Mode::Sandbox => Some(sandbox),
        Mode::Experience => Some(experience),
        Mode::Pack { id } => pack
            .and_then(|p| p.modes.iter().find(|m| m.metadata.id == *id))
            .map(|m| &m.metadata),
        Mode::File { path } => uploaded
            .iter()
            .find(|u| &u.path == path)
            .map(|u| &u.metadata),
    }
}

/// What the selected mode presents, resolved once whenever the mode, pack or uploads change.
#[derive(Default)]
pub struct Schema {
    pub entries: IndexMap<String, ModeEntry>,
    /// Permissions the mode uses however it's configured. They belong to no single option.
    pub needs_permissions: Vec<Permission>,
    /// Pack-derived facts (`pack_has_*`) a `show_when` can reference. Not options: no value is
    /// stored for them. Empty for a custom mode.
    pub pack_has: IndexMap<String, OptionValue>,
}

/// For the built-in modes with a pack loaded, the schema passes through the pack's behaviour,
/// which adds the content-group toggles. Custom modes never see behaviour-derived options.
pub fn schema_for(
    mode: &Mode,
    pack: Option<&LoadedPack>,
    uploaded: &[UploadedModeEntry],
    sandbox: &Metadata,
    experience: &Metadata,
) -> Schema {
    let Some(metadata) = metadata_for(mode, pack, uploaded, sandbox, experience) else {
        return Schema::default();
    };

    if matches!(mode, Mode::Sandbox | Mode::Experience) {
        let behaviour = pack.map(|p| p.behaviour.clone()).unwrap_or_default();
        let effective = effective_options(metadata, &behaviour);
        Schema {
            entries: effective.entries,
            needs_permissions: metadata.needs_permissions.clone(),
            pack_has: effective.pack_has,
        }
    } else {
        Schema {
            entries: metadata.entries.clone(),
            needs_permissions: metadata.needs_permissions.clone(),
            pack_has: IndexMap::new(),
        }
    }
}

/// What a mode's options are kept under: its id, plus the loaded pack's name unless its scope is
/// global (`design/identity.md`, "Keys"). The engine builds the same key from the same metadata
/// (`start_lua_thread`).
pub fn state_key(metadata: &Metadata, pack: Option<&LoadedPack>) -> StateKey {
    StateKey::new(
        metadata.id.clone(),
        metadata.scope,
        pack.and_then(|p| p.metadata.name.as_ref()),
    )
}

pub fn stored_options<'a>(
    config: &'a AppConfig,
    key: &StateKey,
) -> Option<&'a HashMap<String, StoredValue>> {
    config.options.get(key)
}
