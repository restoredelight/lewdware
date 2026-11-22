use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Map, Value};

/// One Edgeware mood's (or the pack's un-moodded "default" bucket's) content pools -- mirrors
/// `EdgewarePlusPlus/edgeware/src/pack/data.py`'s `MoodBase` dataclass, since that's the real,
/// tested semantics both the modern and legacy formats converge to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MoodBase {
    pub captions: Vec<String>,
    /// Captured only so a non-empty pool earns a warning -- denial/blur is excluded from
    /// compat v1 (needs engine work), see `behaviour-design/edgeware-compat.md`.
    pub denial: Vec<String>,
    /// Captured only so a non-empty pool earns a warning, like `denial`: Lewdware has no
    /// subliminals feature, so an Edgeware pack's subliminal text is dropped rather than
    /// converted.
    pub subliminals: Vec<String>,
    pub notifications: Vec<String>,
    pub prompts: Vec<String>,
    pub web: Vec<WebEntry>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WebEntry {
    pub url: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EdgewareMood {
    pub name: String,
    pub base: MoodBase,
}

/// `Default`-only fields, with no Python-style backfill: `None` unless the pack's own JSON
/// explicitly set them. Needed because `popup_close` folds into a behaviour.json field
/// (`Content.captions`) that must stay unset -- not Edgeware's own boilerplate ("I Submit <3")
/// -- when the pack author never touched it, per the schema's "no defaults injection" principle.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DefaultExtra {
    pub popup_close: Option<String>,
}

/// The unified internal model both the modern (`index.json`) and legacy (`captions.json` +
/// `media.json` + `prompt.json` + `web.json`) parsers produce, so everything downstream of
/// parsing (content assembly, content groups, media tagging) is format-agnostic.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EdgewareIndex {
    pub default: MoodBase,
    pub default_extra: DefaultExtra,
    pub moods: Vec<EdgewareMood>,
    /// media file name (as it appears under `img/`/`vid/`/`aud/`) -> mood name. `"default"` is
    /// never a key here -- files under Edgeware's "default" media bucket are mood-less, not
    /// tagged `"default"` (matches `load_media`'s `if mood != "default"` filter).
    pub media_moods: HashMap<String, String>,
}

impl EdgewareIndex {
    /// Finds or lazily creates a mood by name (mirrors Python's `get_or_add_mood`), returning
    /// its index in `self.moods`. Legacy parsing calls this once per prefix/mood key it meets
    /// across the four legacy files, so a mood referenced only by (say) `prompt.json` still gets
    /// a `ContentGroup` even though it tags no media.
    pub fn mood_index(&mut self, name: &str) -> usize {
        if let Some(i) = self.moods.iter().position(|m| m.name == name) {
            return i;
        }
        self.moods.push(EdgewareMood {
            name: name.to_string(),
            base: MoodBase::default(),
        });
        self.moods.len() - 1
    }
}

/// One numbered level from `corruption.json`, mirroring `EdgewarePlusPlus/edgeware/src/pack/
/// data.py`'s `CorruptionLevel` dataclass and `pack/load.py`'s `load_corruption` (numeric-string
/// keys `"1".."N"`, `"default"` wallpaper fallback for level 1 only). `added_moods`/
/// `removed_moods` are this level's own delta -- `convert.rs` folds them into a cumulative active
/// set while building the timeline, mirroring `apply_corruption_level`'s
/// `pack.active_moods.update(...).difference_update(...)`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CorruptionLevel {
    pub added_moods: Vec<String>,
    pub removed_moods: Vec<String>,
    pub wallpaper: Option<String>,
    /// This level's raw `config` override, if any (e.g. Edgeware's `{"promptMod": 10}`). Unlike
    /// the old per-level scalar-modifier schema, a `Level` now carries full `FrequencyAnchors`
    /// directly, so `convert.rs` can actually apply the keys it recognizes (see
    /// `LEVEL_ANCHOR_CONFIG_KEYS`) as real per-level anchor changes, folded cumulatively across
    /// levels the same way `added_moods`/`removed_moods` are -- rather than only ever warning
    /// about the drop. Any key it doesn't recognize (e.g. `promptMistakes`) still warns and drops.
    pub config: Map<String, Value>,
}

/// Structured category for a `Warning`, so a front end can group/count without parsing
/// `message`. See `behaviour-design/edgeware-compat.md`: "warnings are part of the API".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WarningKind {
    /// A JSON file was present but failed to parse; treated as absent, not fatal.
    MalformedSource,
    /// Real Edgeware behavior with no behaviour.json equivalent (denial captions, subliminals,
    /// per-mood click/weight tuning) -- dropped, not converted.
    UnsupportedFeatureDropped,
    /// `script.lua` present -- Edgeware's custom Lua-subset scripting isn't converted.
    ScriptSkipped,
    /// `discord.dat` present -- Discord rich presence isn't supported.
    DiscordSkipped,
    /// `corruption.json` present but converted to zero usable timeline levels (e.g. empty
    /// `moods`/`wallpapers`/`config` sections).
    CorruptionNotConverted,
    /// `config.json` present with keys that have no Lewdware equivalent (left over once the
    /// recognized chance-per-tick pacing keys were mapped to `timeline.anchors`).
    ConfigNotConverted,
    /// A file referenced by the pack's JSON (e.g. in `media_moods`) doesn't actually exist in
    /// the source.
    UnreadableMediaFile,
}

/// A problem that tends to repeat (once per mood, per file, per level), so a front end can fold
/// all of one kind into a single entry. See [`group_warnings`]. A warning with no topic is a
/// one-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WarningTopic {
    /// Subliminal captions and the `hypno/` overlay files.
    Subliminals,
    /// Denial captions (Edgeware's blur-on-denial feature).
    DenialCaptions,
    /// A mood needing more than one click to dismiss a popup.
    MultiClickDismissal,
    /// A file named in the pack's JSON that isn't in the pack.
    MissingMediaFile,
    /// A wallpaper named by `corruption.json` that isn't in the pack.
    MissingWallpaper,
    /// A `corruption.json` level with config overrides Lewdware has no equivalent for.
    LevelSettings,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Warning {
    pub kind: WarningKind,
    /// The full, standalone message for this one occurrence.
    pub message: String,
    /// Which repeating problem this is an occurrence of, if any.
    pub topic: Option<WarningTopic>,
    /// What this occurrence is about (a mood, a file, a level), shown as an example when
    /// occurrences are grouped. Only set together with `topic`.
    pub item: Option<String>,
    /// How many things this occurrence covers (e.g. 3 subliminals in one mood). 1 for a one-off.
    pub count: usize,
}

impl Warning {
    pub fn new(kind: WarningKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            topic: None,
            item: None,
            count: 1,
        }
    }

    /// An occurrence of a repeating problem; `item` names where it happened and `count` how many
    /// things it covers.
    pub fn for_topic(
        kind: WarningKind,
        topic: WarningTopic,
        item: impl Into<String>,
        count: usize,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            topic: Some(topic),
            item: Some(item.into()),
            count,
        }
    }
}

/// How many examples a [`WarningGroup`] lists before saying "and N more".
pub const GROUP_EXAMPLES: usize = 3;

/// One kind of problem, with every occurrence folded in. What the user is shown.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WarningGroup {
    pub kind: WarningKind,
    pub topic: Option<WarningTopic>,
    /// A plain-language one-line summary, including the total (e.g. "Subliminals aren't
    /// supported: 14 were left out").
    pub message: String,
    /// Things affected in total (summed `count`s); for a one-off, 1.
    pub count: usize,
    /// Up to [`GROUP_EXAMPLES`] places it happened, e.g. `kinky (2)`.
    pub examples: Vec<String>,
    /// Places it happened beyond `examples`.
    pub more: usize,
}

impl WarningGroup {
    /// The summary and its examples as one line, for a front end with nowhere to lay them out.
    pub fn summary(&self) -> String {
        if self.examples.is_empty() {
            return self.message.clone();
        }
        let mut text = format!("{} (e.g. {}", self.message, self.examples.join(", "));
        if self.more > 0 {
            text.push_str(&format!(", and {} more", self.more));
        }
        text.push(')');
        text
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn topic_message(topic: WarningTopic, count: usize) -> String {
    match topic {
        WarningTopic::Subliminals => format!(
            "{} left out: Lewdware doesn't support subliminals",
            plural(count, "subliminal was", "subliminals were")
        ),
        WarningTopic::DenialCaptions => format!(
            "{} left out: denial captions (blur on denial) aren't supported yet",
            plural(count, "denial caption was", "denial captions were")
        ),
        WarningTopic::MultiClickDismissal => format!(
            "{} that needs several clicks to dismiss a popup in Edgeware; here one click closes it",
            plural(count, "mood", "moods")
        ),
        WarningTopic::MissingMediaFile => format!(
            "{} named in the pack's settings {} in the pack",
            plural(count, "file", "files"),
            if count == 1 { "isn't" } else { "aren't" }
        ),
        WarningTopic::MissingWallpaper => format!(
            "{} named in corruption.json couldn't be found in the pack",
            plural(count, "wallpaper", "wallpapers")
        ),
        WarningTopic::LevelSettings => format!(
            "{} with settings Lewdware has no equivalent for; those settings were dropped",
            plural(count, "corruption level", "corruption levels")
        ),
    }
}

/// Folds warnings into one entry per kind of problem, in order of first appearance.
///
/// Warnings with a [`WarningTopic`] merge by topic (counts add up, `item`s become examples).
/// Warnings without one merge only when identical.
pub fn group_warnings(warnings: &[Warning]) -> Vec<WarningGroup> {
    struct Acc {
        kind: WarningKind,
        topic: Option<WarningTopic>,
        message: String,
        count: usize,
        items: Vec<(String, usize)>,
    }
    let mut groups: Vec<Acc> = Vec::new();
    for w in warnings {
        let existing = groups.iter_mut().find(|g| match w.topic {
            Some(_) => g.topic == w.topic,
            None => g.topic.is_none() && g.kind == w.kind && g.message == w.message,
        });
        let acc = match existing {
            Some(acc) => acc,
            None => {
                groups.push(Acc {
                    kind: w.kind,
                    topic: w.topic,
                    message: w.message.clone(),
                    count: 0,
                    items: Vec::new(),
                });
                groups.last_mut().unwrap()
            }
        };
        acc.count += w.count;
        if let Some(item) = &w.item {
            match acc.items.iter_mut().find(|(name, _)| name == item) {
                Some((_, n)) => *n += w.count,
                None => acc.items.push((item.clone(), w.count)),
            }
        }
    }
    groups
        .into_iter()
        .map(|g| {
            let places = g.items.len();
            let message = match g.topic {
                Some(topic) => topic_message(topic, g.count),
                None => g.message,
            };
            let more = places.saturating_sub(GROUP_EXAMPLES);
            let examples = g
                .items
                .into_iter()
                .take(GROUP_EXAMPLES)
                .map(|(name, n)| if n > 1 { format!("{name} ({n})") } else { name })
                .collect();
            WarningGroup {
                kind: g.kind,
                topic: g.topic,
                message,
                count: g.count,
                examples,
                more,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mood_index_reuses_existing_mood() {
        let mut index = EdgewareIndex::default();
        let a = index.mood_index("vanilla");
        let b = index.mood_index("vanilla");
        assert_eq!(a, b);
        assert_eq!(index.moods.len(), 1);
    }

    #[test]
    fn mood_index_creates_new_moods_in_order() {
        let mut index = EdgewareIndex::default();
        assert_eq!(index.mood_index("vanilla"), 0);
        assert_eq!(index.mood_index("kinky"), 1);
        assert_eq!(index.moods[0].name, "vanilla");
        assert_eq!(index.moods[1].name, "kinky");
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;

    fn sub(item: &str, n: usize) -> Warning {
        Warning::for_topic(
            WarningKind::UnsupportedFeatureDropped,
            WarningTopic::Subliminals,
            item,
            n,
            "x",
        )
    }

    #[test]
    fn same_topic_folds_into_one_group_with_examples() {
        let warnings = vec![
            sub("a", 2),
            Warning::new(WarningKind::ScriptSkipped, "script"),
            sub("b", 1),
            sub("c", 1),
            sub("d", 4),
            sub("a", 1),
        ];
        let groups = group_warnings(&warnings);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].count, 9);
        assert_eq!(groups[0].examples, vec!["a (3)", "b", "c"]);
        assert_eq!(groups[0].more, 1);
        assert_eq!(groups[1].message, "script");
    }

    #[test]
    fn identical_one_offs_merge_distinct_ones_dont() {
        let w = |m: &str| Warning::new(WarningKind::MalformedSource, m);
        let groups = group_warnings(&[w("a"), w("b"), w("a")]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].count, 2);
    }
}
