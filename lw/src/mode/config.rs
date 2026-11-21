use std::{collections::HashSet, path::PathBuf};

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use shared::mode;
use shared::slug::{RESERVED_SEGMENT, Slug};

/// A mode project's `config.jsonc` -- one project is one mode (see
/// `shared::mode::Metadata`'s doc comment for why).
#[derive(Serialize, Deserialize)]
pub struct Config {
    pub include: Vec<PathBuf>,
    /// The mode's identity: what players' options and saved progress follow. Set by `lw mode
    /// new`; `lw mode build` checks it (see [`parse_mode_id`]) and copies it into the `.lwmode`.
    pub id: String,
    /// Whether players' options and saved progress are kept per pack or shared across packs.
    #[serde(default)]
    pub scope: mode::Scope,
    pub name: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub author: Option<String>,
    pub entrypoint: String,
    #[serde(default)]
    pub options: IndexMap<String, JsonValue>,
    /// Permissions the mode uses no matter how the user configures it. Per-option/per-group
    /// `requires` is almost always the better place -- this is for modes whose entrypoint uses a
    /// capability unconditionally, with no option governing it.
    #[serde(default)]
    pub needs_permissions: Vec<mode::Permission>,
}

/// `id` as a mode id: a valid slug, and not a reserved one unless `builtin` (the modes that ship
/// with Lewdware).
pub fn parse_mode_id(id: &str, builtin: bool) -> Result<Slug> {
    // A project from before ids were slugs has a UUID here, which is a valid (if unhelpful) slug,
    // so it keeps building with the id it had.
    let slug = Slug::parse(id).map_err(|error| anyhow::anyhow!("The id {error}."))?;
    if slug.is_reserved() && !builtin {
        bail!("Ids starting with \"{RESERVED_SEGMENT}\" are kept for Lewdware's own modes.");
    }
    Ok(slug)
}

/// A flat option entry as parsed from JSONC.
#[derive(Serialize, Deserialize)]
pub struct ModeOption {
    pub label: String,
    pub description: Option<String>,
    pub suffix: Option<String>,
    #[serde(default)]
    pub logarithmic: bool,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub enabled_by_default: bool,
    #[serde(default)]
    pub show_when: Option<IndexMap<String, JsonValue>>,
    #[serde(default)]
    pub needs_permissions: Vec<mode::Permission>,
    #[serde(flatten)]
    pub option_type: OptionType,
}

/// A group entry as parsed from JSONC.
#[derive(Serialize, Deserialize)]
pub struct GroupConfig {
    pub label: String,
    pub description: Option<String>,
    #[serde(default)]
    pub show_when: Option<IndexMap<String, JsonValue>>,
    #[serde(default)]
    pub needs_permissions: Vec<mode::Permission>,
    pub options: IndexMap<String, JsonValue>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum OptionType {
    #[serde(rename = "integer")]
    Integer {
        default: Option<i64>,
        min: Option<i64>,
        max: Option<i64>,
        step: Option<i64>,
        #[serde(default)]
        clamp: bool,
        slider: Option<bool>,
    },
    #[serde(rename = "number")]
    Number {
        default: Option<f64>,
        min: Option<f64>,
        max: Option<f64>,
        step: Option<f64>,
        #[serde(default)]
        clamp: bool,
        slider: Option<bool>,
    },
    #[serde(rename = "string")]
    String { default: Option<String> },
    #[serde(rename = "boolean")]
    Boolean { default: Option<bool> },
    #[serde(rename = "enum")]
    Enum {
        default: Option<String>,
        /// Each member is either a bare label or `{ "label": ..., "description": ... }` -- see
        /// `shared::mode::EnumValue`, which is reused verbatim so the authoring syntax and the
        /// built metadata can't drift apart.
        values: IndexMap<String, mode::EnumValue>,
    },
}

// ─── Parsing ─────────────────────────────────────────────────────────────────

/// Parse a raw JSON options map into `mode::ModeEntry` values, validating that
/// all option keys are globally unique across groups.
pub fn parse_entries(
    raw: IndexMap<String, JsonValue>,
) -> Result<IndexMap<String, mode::ModeEntry>> {
    let entries = raw
        .into_iter()
        .map(|(key, value)| {
            let entry =
                parse_entry(&key, value).with_context(|| format!("Error in entry `{key}`"))?;
            Ok((key, entry))
        })
        .collect::<Result<IndexMap<_, _>>>()?;

    // Validate uniqueness of option keys across groups
    let mut seen = HashSet::new();
    validate_unique_option_keys(&entries, &mut seen)?;

    Ok(entries)
}

fn parse_entry(key: &str, value: JsonValue) -> Result<mode::ModeEntry> {
    let type_str = value
        .get("type")
        .and_then(|v| v.as_str())
        .with_context(|| format!("`{key}` is missing a `type` field"))?;

    if type_str == "group" {
        let group: GroupConfig = serde_json::from_value(value)
            .with_context(|| format!("Error parsing group `{key}`"))?;
        let entries = group
            .options
            .into_iter()
            .map(|(k, v)| {
                let entry = parse_entry(&k, v).with_context(|| format!("Error in entry `{k}`"))?;
                Ok((k, entry))
            })
            .collect::<Result<IndexMap<_, _>>>()?;
        let show_when = parse_show_when(group.show_when)?;
        Ok(mode::ModeEntry::Group(mode::ModeGroup {
            label: group.label,
            description: group.description,
            show_when,
            needs_permissions: group.needs_permissions,
            entries,
        }))
    } else {
        let option: ModeOption = serde_json::from_value(value)
            .with_context(|| format!("Error parsing option `{key}`"))?;
        Ok(mode::ModeEntry::Option(convert_option(key, option)?))
    }
}

fn convert_option(key: &str, option: ModeOption) -> Result<mode::ModeOption> {
    let ModeOption {
        label,
        description,
        suffix,
        logarithmic,
        optional,
        enabled_by_default,
        show_when: raw_show_when,
        needs_permissions,
        option_type,
    } = option;
    let show_when = parse_show_when(raw_show_when)?;

    let has_default = match &option_type {
        OptionType::Integer { default, .. } => default.is_some(),
        OptionType::Number { default, .. } => default.is_some(),
        OptionType::String { default } => default.is_some(),
        OptionType::Boolean { default } => default.is_some(),
        OptionType::Enum { default, .. } => default.is_some(),
    };
    if !has_default {
        bail!("`{label}` has no default value");
    }

    if suffix
        .as_ref()
        .is_some_and(|suffix| suffix.trim().is_empty())
    {
        bail!("`{label}` has an empty suffix");
    }
    if suffix.is_some()
        && !matches!(
            option_type,
            OptionType::Integer { .. } | OptionType::Number { .. }
        )
    {
        bail!("`suffix` is only valid on integer and number options");
    }

    if logarithmic {
        let valid = match &option_type {
            OptionType::Integer {
                min: Some(min),
                max: Some(max),
                slider,
                ..
            } => slider.unwrap_or(true) && *min > 0 && max > min,
            OptionType::Number {
                min: Some(min),
                max: Some(max),
                slider,
                ..
            } => slider.unwrap_or(true) && *min > 0.0 && max > min,
            _ => false,
        };
        if !valid {
            bail!("`logarithmic` requires a slider with a positive `min` and a greater `max`");
        }
    }

    let option_type = option_type
        .try_into()
        .with_context(|| format!("Error in `{key}`"))?;

    Ok(mode::ModeOption {
        label,
        description,
        suffix,
        logarithmic,
        option_type,
        optional,
        enabled_by_default,
        show_when,
        needs_permissions,
    })
}

fn parse_show_when(raw: Option<IndexMap<String, JsonValue>>) -> Result<Option<mode::ShowWhen>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let result = raw
        .into_iter()
        .map(|(key, value)| {
            let cond = match value {
                JsonValue::Bool(b) => mode::ConditionValue::Bool(b),
                JsonValue::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        mode::ConditionValue::Int(i)
                    } else {
                        mode::ConditionValue::Float(n.as_f64().unwrap_or(0.0))
                    }
                }
                JsonValue::String(s) => mode::ConditionValue::Str(s),
                other => bail!(
                    "invalid show_when value for key `{key}`: expected bool, number, or string, got {other}"
                ),
            };
            Ok((key, cond))
        })
        .collect::<Result<IndexMap<_, _>>>()?;
    Ok(Some(result))
}

fn validate_unique_option_keys(
    entries: &IndexMap<String, mode::ModeEntry>,
    seen: &mut HashSet<String>,
) -> Result<()> {
    for (key, entry) in entries {
        match entry {
            mode::ModeEntry::Option(_) => {
                if !seen.insert(key.clone()) {
                    bail!("duplicate option key `{key}`");
                }
            }
            mode::ModeEntry::Group(group) => {
                validate_unique_option_keys(&group.entries, seen)?;
            }
        }
    }
    Ok(())
}

// ─── OptionType conversion ────────────────────────────────────────────────────

impl TryFrom<OptionType> for mode::OptionType {
    type Error = anyhow::Error;

    fn try_from(value: OptionType) -> std::result::Result<Self, Self::Error> {
        Ok(match value {
            OptionType::Integer {
                default,
                min,
                max,
                step,
                clamp,
                slider,
            } => Self::Integer {
                default: default.unwrap_or(0),
                min,
                max,
                step,
                clamp,
                slider: slider.unwrap_or_else(|| min.is_some() && max.is_some()),
            },
            OptionType::Number {
                default,
                min,
                max,
                step,
                clamp,
                slider,
            } => Self::Number {
                default: default.unwrap_or(0.0),
                min,
                max,
                step,
                clamp,
                slider: slider.unwrap_or_else(|| min.is_some() && max.is_some()),
            },
            OptionType::String { default } => Self::String {
                default: default.unwrap_or_default(),
            },
            OptionType::Boolean { default } => Self::Boolean {
                default: default.unwrap_or(false),
            },
            OptionType::Enum { default, values } => {
                if let Some(ref d) = default
                    && !values.keys().any(|key| key == d)
                {
                    bail!("`default` ('{d}') is not a valid option");
                }
                Self::Enum {
                    default: default.unwrap_or_default(),
                    values,
                }
            }
        })
    }
}

impl OptionType {
    pub fn validate(&self) -> Result<()> {
        if let Self::Enum { default, values } = self
            && let Some(d) = default
            && !values.keys().any(|key| key == d)
        {
            bail!("`default` ('{d}') does not match any options");
        }
        Ok(())
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_enum_value(default: &str, values: &[&str]) -> JsonValue {
        let values_obj: serde_json::Map<String, JsonValue> = values
            .iter()
            .map(|v| (v.to_string(), JsonValue::String(v.to_string())))
            .collect();
        serde_json::json!({
            "label": "test",
            "type": "enum",
            "default": default,
            "values": values_obj,
        })
    }

    #[test]
    fn enum_valid_default_converts() {
        let mut map = IndexMap::new();
        map.insert("opt".to_string(), make_enum_value("a", &["a", "b"]));
        let result = parse_entries(map);
        assert!(result.is_ok());
    }

    #[test]
    fn enum_invalid_default_rejected() {
        let mut map = IndexMap::new();
        map.insert("opt".to_string(), make_enum_value("z", &["a", "b"]));
        let result = parse_entries(map);
        assert!(result.is_err());
    }

    #[test]
    fn slider_defaults_true_when_min_and_max_set() {
        let opt = OptionType::Integer {
            default: Some(0),
            min: Some(0),
            max: Some(10),
            step: None,
            clamp: false,
            slider: None,
        };
        let converted: mode::OptionType = opt.try_into().unwrap();
        assert!(matches!(
            converted,
            mode::OptionType::Integer { slider: true, .. }
        ));
    }

    #[test]
    fn slider_defaults_false_when_only_min_set() {
        let opt = OptionType::Integer {
            default: Some(0),
            min: Some(0),
            max: None,
            step: None,
            clamp: false,
            slider: None,
        };
        let converted: mode::OptionType = opt.try_into().unwrap();
        assert!(matches!(
            converted,
            mode::OptionType::Integer { slider: false, .. }
        ));
    }

    #[test]
    fn explicit_slider_false_overrides_min_max() {
        let opt = OptionType::Integer {
            default: Some(0),
            min: Some(0),
            max: Some(10),
            step: None,
            clamp: false,
            slider: Some(false),
        };
        let converted: mode::OptionType = opt.try_into().unwrap();
        assert!(matches!(
            converted,
            mode::OptionType::Integer { slider: false, .. }
        ));
    }

    #[test]
    fn duplicate_option_key_across_groups_rejected() {
        let raw = serde_json::json!({
            "count": { "label": "Count", "type": "integer", "default": 1 },
            "grp": {
                "label": "Group",
                "type": "group",
                "options": {
                    "count": { "label": "Count again", "type": "integer", "default": 2 }
                }
            }
        });
        let map: IndexMap<String, JsonValue> = serde_json::from_value(raw).unwrap();
        assert!(parse_entries(map).is_err());
    }

    #[test]
    fn needs_permissions_parses_on_options_and_groups() {
        let raw = serde_json::json!({
            "web_links": {
                "label": "Web links",
                "type": "group",
                "needs_permissions": ["open_links"],
                "options": {
                    "wallpaper_enabled": {
                        "label": "Change wallpaper",
                        "type": "boolean",
                        "default": true,
                        "needs_permissions": ["set_wallpaper", "send_notifications"]
                    }
                }
            }
        });
        let map: IndexMap<String, JsonValue> = serde_json::from_value(raw).unwrap();
        let entries = parse_entries(map).unwrap();

        let mode::ModeEntry::Group(group) = &entries["web_links"] else {
            panic!("expected a group");
        };
        assert_eq!(group.needs_permissions, vec![mode::Permission::OpenLinks]);

        let mode::ModeEntry::Option(opt) = &group.entries["wallpaper_enabled"] else {
            panic!("expected an option");
        };
        assert_eq!(
            opt.needs_permissions,
            vec![
                mode::Permission::SetWallpaper,
                mode::Permission::SendNotifications
            ]
        );
    }

    /// Every mode written before `needs_permissions` existed omits the key entirely, and must still parse
    /// -- as "uses nothing", not as an error.
    #[test]
    fn needs_permissions_defaults_to_empty() {
        let raw = serde_json::json!({
            "count": { "label": "Count", "type": "integer", "default": 1 },
            "grp": { "label": "Group", "type": "group", "options": {} }
        });
        let map: IndexMap<String, JsonValue> = serde_json::from_value(raw).unwrap();
        let entries = parse_entries(map).unwrap();

        let mode::ModeEntry::Option(opt) = &entries["count"] else {
            panic!("expected an option");
        };
        assert!(opt.needs_permissions.is_empty());

        let mode::ModeEntry::Group(group) = &entries["grp"] else {
            panic!("expected a group");
        };
        assert!(group.needs_permissions.is_empty());
    }

    #[test]
    fn numeric_presentation_is_preserved() {
        let raw = serde_json::json!({
            "frequency": {
                "label": "Popup frequency",
                "type": "number",
                "suffix": "seconds",
                "logarithmic": true,
                "default": 1.0,
                "min": 0.1,
                "max": 10.0,
                "slider": true
            }
        });
        let map: IndexMap<String, JsonValue> = serde_json::from_value(raw).unwrap();
        let entries = parse_entries(map).unwrap();

        let mode::ModeEntry::Option(opt) = &entries["frequency"] else {
            panic!("expected an option");
        };
        assert_eq!(opt.suffix.as_deref(), Some("seconds"));
        assert!(opt.logarithmic);
    }

    #[test]
    fn suffix_is_rejected_on_non_numeric_options() {
        let raw = serde_json::json!({
            "enabled": {
                "label": "Enabled",
                "type": "boolean",
                "suffix": "seconds",
                "default": true
            }
        });
        let map: IndexMap<String, JsonValue> = serde_json::from_value(raw).unwrap();
        assert!(parse_entries(map).is_err());
    }

    #[test]
    fn invalid_logarithmic_sliders_are_rejected() {
        for option in [
            serde_json::json!({
                "label": "Zero minimum", "type": "number", "default": 1,
                "min": 0, "max": 10, "slider": true, "logarithmic": true
            }),
            serde_json::json!({
                "label": "Not a slider", "type": "number", "default": 1,
                "min": 0.1, "max": 10, "slider": false, "logarithmic": true
            }),
            serde_json::json!({
                "label": "Not numeric", "type": "boolean", "default": true,
                "logarithmic": true
            }),
        ] {
            let map = IndexMap::from([("option".to_string(), option)]);
            assert!(parse_entries(map).is_err());
        }
    }

    /// A typo'd permission is a mode-author mistake worth failing the build over: silently
    /// dropping it would leave the option with no notice and no clue why.
    #[test]
    fn unknown_permission_is_rejected() {
        let raw = serde_json::json!({
            "count": {
                "label": "Count", "type": "integer", "default": 1,
                "needs_permissions": ["read_email"]
            }
        });
        let map: IndexMap<String, JsonValue> = serde_json::from_value(raw).unwrap();
        assert!(parse_entries(map).is_err());
    }

    #[test]
    fn group_entries_parse_correctly() {
        let raw = serde_json::json!({
            "enabled": { "label": "Enabled", "type": "boolean", "default": true },
            "settings": {
                "label": "Settings",
                "type": "group",
                "show_when": { "enabled": true },
                "options": {
                    "speed": { "label": "Speed", "type": "number", "default": 1.0 }
                }
            }
        });
        let map: IndexMap<String, JsonValue> = serde_json::from_value(raw).unwrap();
        let entries = parse_entries(map).unwrap();
        assert!(matches!(entries["enabled"], mode::ModeEntry::Option(_)));
        assert!(matches!(entries["settings"], mode::ModeEntry::Group(_)));
        if let mode::ModeEntry::Group(ref g) = entries["settings"] {
            assert!(g.show_when.is_some());
            assert!(g.entries.contains_key("speed"));
        }
    }

    #[test]
    fn config_parses_from_json5() {
        let src = r#"
        {
            include: ["src"],
            id: "3f6c9b1a-2b4a-4e3a-9c9b-1a2b4a4e3a9c",
            name: "my-mode",
            version: "0.1.0",
            author: "tester",
            entrypoint: "src/main.lua",
            options: {
                count: {
                    label: "Count",
                    type: "integer",
                    default: 3,
                }
            }
        }
        "#;
        let config: Config = json5::from_str(src).unwrap();
        assert_eq!(config.name, "my-mode");
        assert_eq!(config.entrypoint, "src/main.lua");
        assert_eq!(config.options.len(), 1);
    }

    #[test]
    fn mode_ids_are_slugs_and_lewdware_is_reserved() {
        assert_eq!(
            parse_mode_id("me.my-mode", false).unwrap().as_str(),
            "me.my-mode"
        );
        assert!(parse_mode_id("My Mode", false).is_err());
        assert!(parse_mode_id("lewdware.sandbox", false).is_err());
        assert!(parse_mode_id("lewdware.sandbox", true).is_ok());
        // What `lw mode new` used to write: still a valid id.
        assert!(parse_mode_id("3f6c9b1a-2b4a-4e3a-9c9b-1a2b4a4e3a9c", false).is_ok());
    }
}
