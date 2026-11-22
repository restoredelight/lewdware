use std::{collections::HashMap, fs, path::PathBuf};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Deserializer, Serialize};
use serde_with::serde_as;

use crate::mode::{Scope, StoredValue};
use crate::schedule::ScheduleConfig;
use crate::slug::Slug;
use crate::theme::{AppearanceChoice, ThemeChoice};

pub use crate::theme::{AppearanceChoice as ConfigAppearance, ThemeChoice as ConfigTheme};

#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AppConfig {
    pub pack_path: Option<PathBuf>,
    pub uploaded_modes: Vec<PathBuf>,
    /// Which mode runs. Lenient: a selection in an older shape (or naming a mode id that's no
    /// longer valid) falls back to the default rather than failing the whole config.
    #[serde(default, deserialize_with = "lenient")]
    pub mode: Mode,
    /// Each mode's options, by [`StateKey`]. Called `mode_options` before modes had ids; that
    /// key is ignored now, so options saved under the old scheme are orphaned, as
    /// `design/identity.md` intends.
    #[serde_as(as = "Vec<(_, _)>")]
    #[serde(default)]
    pub options: HashMap<StateKey, HashMap<String, StoredValue>>,
    #[serde(default)]
    pub theme: ThemeChoice,
    #[serde(default)]
    pub appearance: AppearanceChoice,
    pub stop_button: Key,
    pub disabled_monitors: Vec<String>,
    #[serde(default)]
    pub monitor_regions: HashMap<String, crate::monitor::MonitorRegion>,
    #[serde(alias = "capabilities")]
    pub permissions: Permissions,
    #[serde(default)]
    pub wallpaper: WallpaperConfig,
    pub volume: Volume,
    #[serde(default)]
    pub audio_device: Option<AudioDeviceChoice>,
    #[serde(default)]
    pub schedule: ScheduleConfig,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Permissions {
    pub set_wallpaper: bool,
    pub open_links: bool,
    pub send_notifications: bool,
}

impl Permissions {
    /// Whether a permission a mode declares in its schema is currently granted.
    pub fn allows(&self, permission: crate::mode::Permission) -> bool {
        match permission {
            crate::mode::Permission::SetWallpaper => self.set_wallpaper,
            crate::mode::Permission::OpenLinks => self.open_links,
            crate::mode::Permission::SendNotifications => self.send_notifications,
        }
    }
}

impl Default for Permissions {
    fn default() -> Self {
        Self {
            set_wallpaper: true,
            open_links: false,
            send_notifications: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WallpaperRestore {
    /// Whatever it was before.
    #[default]
    Original,
    /// A fixed image, for desktops that cannot. This is what makes wallpaper changes possible at
    /// all on bare compositors -- without it the engine refuses, rather than making a change it
    /// could never undo.
    Image { path: PathBuf },
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, Default)]
pub struct WallpaperConfig {
    #[serde(default)]
    pub restore: WallpaperRestore,
}

impl WallpaperConfig {
    pub fn fallback_image(&self) -> Option<&std::path::Path> {
        match &self.restore {
            WallpaperRestore::Original => None,
            WallpaperRestore::Image { path } => Some(path),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Volume {
    pub video: f32,
    pub audio: f32,
}

impl Default for Volume {
    fn default() -> Self {
        Self {
            video: 1.0,
            audio: 1.0,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct AudioDeviceChoice {
    /// `cpal::DeviceId`'s `Display` form
    pub id: String,
    pub name: String,
}

/// Which mode runs. A selection only: what the mode's options and storage are kept under is its
/// [`StateKey`].
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    #[default]
    Sandbox,
    /// The built-in timeline mode, shown as "Sequence".
    Experience,
    /// A mode embedded in the loaded pack, by its mode id.
    Pack { id: Slug },
    /// A standalone `.lwmode`, by path, since that's how it's found.
    File { path: PathBuf },
}

/// What a mode's options and `lewdware.storage` are kept under: its id, plus the pack's name for a
/// mode whose [`Scope`] is per pack. See `design/identity.md`, "Keys".
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct StateKey {
    pub mode: Slug,
    /// `None` for a global mode. Also `None` for a per-pack mode with no pack loaded, which only
    /// config ever sees (the engine always has a pack).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<Slug>,
}

impl StateKey {
    pub fn new(mode: Slug, scope: Scope, pack: Option<&Slug>) -> Self {
        let pack = match scope {
            Scope::Pack => pack.cloned(),
            Scope::Global => None,
        };
        Self { mode, pack }
    }

    /// Where this key's `lewdware.storage` lives, relative to the storage directory:
    /// `mode-<id>/pack-<name>.db`, or `mode-<id>/global.db`. Prefixed, since a bare slug can be
    /// a reserved Windows name (`con`); `global` can't collide with a pack for the same reason.
    pub fn storage_path(&self) -> PathBuf {
        let mut path = PathBuf::from(format!("mode-{}", self.mode));
        match &self.pack {
            Some(pack) => path.push(format!("pack-{pack}.db")),
            None => path.push("global.db"),
        }
        path
    }
}

/// `T`, or its default if what's there doesn't decode as one.
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

pub(crate) fn lenient_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Key {
    pub name: String,
    pub code: String,
    pub modifiers: Modifiers,
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.meta {
            parts.push("Meta");
        }
        parts.push(&self.name);
        write!(f, "{}", parts.join(" + "))
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub alt: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub meta: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            pack_path: None,
            uploaded_modes: Vec::new(),
            mode: Mode::default(),
            options: HashMap::new(),
            theme: ThemeChoice::default(),
            appearance: AppearanceChoice::default(),
            stop_button: Key {
                name: "Escape".to_string(),
                code: "Escape".to_string(),
                modifiers: Modifiers {
                    shift: true,
                    ..Default::default()
                },
            },
            disabled_monitors: Vec::new(),
            monitor_regions: HashMap::new(),
            permissions: Permissions::default(),
            wallpaper: WallpaperConfig::default(),
            volume: Volume::default(),
            audio_device: None,
            schedule: ScheduleConfig::default(),
        }
    }
}

pub fn load_config() -> Result<AppConfig> {
    let path = config_path()?;

    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

pub fn save_config(config: &AppConfig) -> Result<()> {
    let path = config_path()?;
    let temp_config_path = path.with_added_extension("tmp");

    fs::write(&temp_config_path, serde_json::to_string(config)?)?;
    fs::rename(temp_config_path, path)?;

    Ok(())
}

fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.json"))
}

fn config_dir() -> Result<PathBuf> {
    let mut dir = dirs::config_dir()
        .ok_or_else(|| anyhow!("Could not find a valid config dir for this OS"))?;
    dir.push("lewdware");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// What the authoring tools (the pack editor, `lw`) remember between runs. Its own file rather than
/// part of [`AppConfig`]: the config app holds the whole `AppConfig` and writes it back, which
/// would undo a change made by another app in the meantime.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthoringConfig {
    /// The author a new pack or mode starts with. Updated whenever an author field is changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_author: Option<String>,
}

fn authoring_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("authoring.json"))
}

/// The remembered author, or `None` if there isn't one (or the file can't be read: it's only a
/// default).
pub fn default_author() -> Option<String> {
    let text = fs::read_to_string(authoring_path().ok()?).ok()?;
    let config: AuthoringConfig = serde_json::from_str(&text).ok()?;
    config.default_author.filter(|a| !a.trim().is_empty())
}

/// Remembers `author` as the default for new packs and modes. A blank author is ignored, so
/// clearing a field doesn't forget the default.
pub fn set_default_author(author: &str) -> Result<()> {
    let author = author.trim();
    if author.is_empty() || default_author().as_deref() == Some(author) {
        return Ok(());
    }
    let path = authoring_path()?;
    let mut config: AuthoringConfig = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    config.default_author = Some(author.to_owned());
    let temp = path.with_added_extension("tmp");
    fs::write(&temp, serde_json::to_string_pretty(&config)?)?;
    fs::rename(temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appconfig_json_roundtrip() {
        let original = AppConfig::default();
        let json = serde_json::to_string(&original).unwrap();
        let decoded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            serde_json::to_value(&original).unwrap(),
            serde_json::to_value(&decoded).unwrap()
        );
    }

    #[test]
    fn key_display_no_modifiers() {
        let key = Key {
            name: "Escape".to_string(),
            code: "Escape".to_string(),
            modifiers: Modifiers::default(),
        };
        assert_eq!(key.to_string(), "Escape");
    }

    #[test]
    fn key_display_with_modifiers() {
        let key = Key {
            name: "Escape".to_string(),
            code: "Escape".to_string(),
            modifiers: Modifiers {
                shift: true,
                ..Default::default()
            },
        };
        assert_eq!(key.to_string(), "Shift + Escape");
    }

    #[test]
    fn key_display_all_modifiers() {
        let key = Key {
            name: "F1".to_string(),
            code: "F1".to_string(),
            modifiers: Modifiers {
                ctrl: true,
                alt: true,
                shift: true,
                meta: true,
            },
        };
        assert_eq!(key.to_string(), "Ctrl + Alt + Shift + Meta + F1");
    }

    /// Configs written before modes had ids select modes in shapes that no longer decode. They
    /// must still load, with the default mode and none of the old options.
    #[test]
    fn a_config_with_an_old_mode_selection_still_loads() {
        let json = serde_json::json!({
            "pack_path": null, "uploaded_modes": [],
            "mode": { "Pack": { "id": 3 } },
            "mode_options": [[{ "Pack": { "id": 3 } }, { "x": { "Bool": true } }]],
            "stop_button": {
                "name": "Escape", "code": "Escape",
                "modifiers": { "alt": false, "ctrl": false, "shift": true, "meta": false }
            },
            "disabled_monitors": [],
            "capabilities": { "set_wallpaper": true, "open_links": true, "send_notifications": true },
            "volume": { "video": 1.0, "audio": 1.0 }
        });
        let config: AppConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.mode, Mode::Sandbox);
        assert!(config.options.is_empty());
    }

    #[test]
    fn options_round_trip_by_state_key() {
        let mut config = AppConfig {
            mode: Mode::Pack {
                id: Slug::parse("me.mode").unwrap(),
            },
            ..Default::default()
        };
        let key = StateKey::new(
            Slug::parse("me.mode").unwrap(),
            Scope::Pack,
            Some(&Slug::parse("me.pack").unwrap()),
        );
        config
            .options
            .entry(key.clone())
            .or_default()
            .insert("x".into(), StoredValue::Bool(true));
        let decoded: AppConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(decoded.mode, config.mode);
        assert_eq!(decoded.options.get(&key), config.options.get(&key));
    }

    #[test]
    fn a_global_key_ignores_the_pack() {
        let pack = Slug::parse("me.pack").unwrap();
        let global = StateKey::new(Slug::sandbox(), Scope::Global, Some(&pack));
        assert_eq!(global.pack, None);
        assert_eq!(
            global.storage_path(),
            PathBuf::from("mode-lewdware.sandbox/global.db")
        );
        let per_pack = StateKey::new(Slug::sequence(), Scope::Pack, Some(&pack));
        assert_eq!(
            per_pack.storage_path(),
            PathBuf::from("mode-lewdware.sequence/pack-me.pack.db")
        );
    }

    #[test]
    fn default_volume_is_unattenuated() {
        let config = AppConfig::default();
        assert_eq!(config.volume.video, 1.0);
        assert_eq!(config.volume.audio, 1.0);
    }

    /// Opening a browser is the one capability whose effect leaves the desktop session, so it
    /// starts denied. Only new installs are affected: `permissions` has no `#[serde(default)]`,
    /// and its `capabilities` alias preserves the answer in an existing `config.json`.
    #[test]
    fn open_link_is_the_only_capability_denied_by_default() {
        let config = AppConfig::default();
        assert!(config.permissions.set_wallpaper);
        assert!(!config.permissions.open_links);
        assert!(config.permissions.send_notifications);
    }

    #[test]
    fn allows_maps_each_declared_permission_to_its_toggle() {
        use crate::mode::Permission;

        let capabilities = Permissions {
            set_wallpaper: true,
            open_links: false,
            send_notifications: true,
        };
        assert!(capabilities.allows(Permission::SetWallpaper));
        assert!(!capabilities.allows(Permission::OpenLinks));
        assert!(capabilities.allows(Permission::SendNotifications));
    }

    /// An existing user who allowed link opening keeps that answer -- the new default must not
    /// reach back into configs already on disk.
    #[test]
    fn an_existing_config_keeps_its_own_open_link_answer() {
        let json = serde_json::json!({
            "pack_path": null, "uploaded_modes": [], "mode": "Sandbox",
            "options": [],
            "stop_button": {
                "name": "Escape", "code": "Escape",
                "modifiers": { "alt": false, "ctrl": false, "shift": true, "meta": false }
            },
            "disabled_monitors": [],
            "capabilities": { "set_wallpaper": true, "open_links": true, "send_notifications": true },
            "volume": { "video": 1.0, "audio": 1.0 }
        });

        let config: AppConfig = serde_json::from_value(json).unwrap();
        assert!(config.permissions.open_links);
    }

    /// Same risk as `schedule` below, one field later: nobody's `config.json` has a
    /// `"monitor_regions"` key, and a monitor with no entry means the whole screen.
    #[test]
    fn config_json_without_monitor_regions_still_loads() {
        let json = serde_json::json!({
            "pack_path": null, "uploaded_modes": [], "mode": "Sandbox",
            "options": [],
            "stop_button": {
                "name": "Escape", "code": "Escape",
                "modifiers": { "alt": false, "ctrl": false, "shift": true, "meta": false }
            },
            "disabled_monitors": [],
            "capabilities": { "set_wallpaper": true, "open_links": true, "send_notifications": true },
            "volume": { "video": 1.0, "audio": 1.0 }
        });

        let config: AppConfig =
            serde_json::from_value(json).expect("should decode without a monitor_regions key");
        assert!(config.monitor_regions.is_empty());
    }

    /// The shape the Svelte side writes, and the engine reads back.
    #[test]
    fn a_monitor_region_round_trips_by_monitor_id() {
        let mut config = AppConfig::default();
        config.monitor_regions.insert(
            "eDP-1".to_owned(),
            crate::monitor::MonitorRegion {
                x: 0.5,
                y: 0.0,
                width: 0.5,
                height: 1.0,
            },
        );

        let encoded = serde_json::to_string(&config).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();

        assert_eq!(
            decoded.monitor_regions.get("eDP-1").copied(),
            config.monitor_regions.get("eDP-1").copied()
        );
    }

    #[test]
    fn default_stop_button_is_shift_escape() {
        let config = AppConfig::default();
        assert_eq!(config.stop_button.code, "Escape");
        assert!(config.stop_button.modifiers.shift);
        assert!(!config.stop_button.modifiers.ctrl);
    }

    #[test]
    fn default_schedule_is_disabled_and_empty() {
        let config = AppConfig::default();
        assert!(!config.schedule.enabled);
        assert!(config.schedule.rules.is_empty());
        assert!(config.schedule.quiet_hours.is_empty());
        assert!(config.schedule.grace_notification);
    }

    /// The actual risk with adding a field to `AppConfig`: every pre-existing user's
    /// `config.json` has no `"schedule"` key at all. `#[serde(default)]` must keep it loading.
    #[test]
    fn config_json_without_a_schedule_key_still_loads() {
        let json = serde_json::json!({
            "pack_path": null,
            "uploaded_modes": [],
            "mode": "Sandbox",
            "options": [],
            "stop_button": {
                "name": "Escape",
                "code": "Escape",
                "modifiers": { "alt": false, "ctrl": false, "shift": true, "meta": false }
            },
            "disabled_monitors": [],
            "capabilities": { "set_wallpaper": true, "open_links": true, "send_notifications": true },
            "volume": { "video": 1.0, "audio": 1.0 }
        });

        let config: AppConfig =
            serde_json::from_value(json).expect("should decode without a schedule key");
        assert_eq!(config.schedule, ScheduleConfig::default());
    }
}

#[cfg(test)]
mod wallpaper_config_tests {
    use super::*;

    /// Every pre-existing `config.json` predates this field, so a config without it must still
    /// load -- and must load as "restore the original", not as some half-set image.
    #[test]
    fn config_without_a_wallpaper_key_still_loads() {
        let json = r#"{
            "pack_path": null, "uploaded_modes": [], "mode": "Sandbox",
            "options": [], "stop_button": {"name":"Escape","code":"Escape",
            "modifiers":{"alt":false,"ctrl":false,"shift":false,"meta":false}},
            "disabled_monitors": [],
            "capabilities": {"set_wallpaper": true, "open_links": true, "send_notifications": true},
            "volume": {"video": 1.0, "audio": 1.0}
        }"#;

        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.wallpaper.restore, WallpaperRestore::Original);
        assert_eq!(config.wallpaper.fallback_image(), None);
    }

    /// The shape the Svelte `WallpaperRestore` union has to match.
    #[test]
    fn restore_target_serialises_as_a_tagged_union() {
        let original = serde_json::to_string(&WallpaperRestore::Original).unwrap();
        assert_eq!(original, r#"{"kind":"original"}"#);

        let image = serde_json::to_string(&WallpaperRestore::Image {
            path: PathBuf::from("/a/b.png"),
        })
        .unwrap();
        assert_eq!(image, r#"{"kind":"image","path":"/a/b.png"}"#);
    }

    #[test]
    fn a_chosen_image_is_offered_as_the_fallback() {
        let config = WallpaperConfig {
            restore: WallpaperRestore::Image {
                path: PathBuf::from("/a/b.png"),
            },
        };
        assert_eq!(
            config.fallback_image(),
            Some(std::path::Path::new("/a/b.png"))
        );
    }
}
