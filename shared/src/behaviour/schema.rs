use std::{
    collections::{BTreeMap, HashSet},
    fmt::Display,
};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, ToSql, Transaction, params, types::FromSql};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::db::{
    read_audio_media, read_content_groups, read_entries, read_popup_media,
    read_timeline_if_enabled, write_audio_media, write_content_groups, write_entries,
    write_popup_media, write_timeline,
};

/// Data read by both default modes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Content {
    /// Per-file popup attributes
    #[serde(default)]
    pub popups: BTreeMap<u64, PopupMedia>,
    /// Per-file audio attributes
    #[serde(default)]
    pub audio: BTreeMap<u64, AudioMedia>,
    #[serde(default)]
    pub content_groups: Vec<ContentGroup>,
    #[serde(default)]
    pub captions: Vec<Caption>,
    #[serde(default)]
    pub prompts: Vec<Prompt>,
    #[serde(default)]
    pub notifications: Vec<Notification>,
    #[serde(default)]
    pub web_links: Vec<WebLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub splash: Option<u64>,
}

#[cfg(test)]
#[path = "schema_tests/tests.rs"]
mod schema_tests;

/// One place in a behaviour table that points at a media file
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSlot {
    Wallpaper,
    Splash,
    StageWallpaper { stage: String },
    StageAudio { stage: String },
    StageEntrySplash { stage: String },
    StageEntrySound { stage: String },
    StagePromptSound { stage: String },
}

impl MediaSlot {
    pub fn slot_column(&self) -> SlotColumn<'_> {
        let (table, column, stage) = match self {
            MediaSlot::Wallpaper => ("behaviour_content", "wallpaper", None),
            MediaSlot::Splash => ("behaviour_content", "splash", None),
            MediaSlot::StageWallpaper { stage } => ("behaviour_stage", "wallpaper", Some(stage)),
            MediaSlot::StageAudio { stage } => ("behaviour_stage", "audio", Some(stage)),
            MediaSlot::StageEntrySplash { stage } => {
                ("behaviour_stage", "entry_splash_media", Some(stage))
            }
            MediaSlot::StageEntrySound { stage } => {
                ("behaviour_stage", "entry_sound_media", Some(stage))
            }
            MediaSlot::StagePromptSound { stage } => {
                ("behaviour_stage", "prompt_sound_media", Some(stage))
            }
        };

        SlotColumn {
            table,
            column,
            key: if table == "behaviour_stage" {
                "id"
            } else {
                "stage_id"
            },
            stage: stage.map(String::as_str),
        }
    }
}

/// Where a `MediaSlot` lives
pub struct SlotColumn<'a> {
    pub table: &'static str,
    pub column: &'static str,
    pub key: &'static str,
    pub stage: Option<&'a str>,
}

/// What a pack author says about one file used as popup content.
///
/// Every field is optional, and an entry with nothing set is not stored at all — "unset" has to
/// stay distinguishable from "set to today's default",
/// because defaults move under the user across engine releases. A mode reading this treats an
/// absent field as "no opinion", never as a zero.
///
/// These describe the *content*, never the user's relationship to the window: there is
/// deliberately no per-file opacity, click-through, decorations or auto-close, since those are
/// user-owned in both modes and a per-file override is exactly the silent surprise the ownership
/// model exists to prevent. See `behaviour-design/default-mode-v2.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct PopupMedia {
    /// How often this file is drawn relative to its neighbours. Affects *which* file spawns,
    /// never how many windows exist, so it cannot escape `max_popups`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
    /// Multiplies the size the mode would otherwise have chosen. The engine's monitor-fraction
    /// cap still binds, so this cannot fill the screen from a pack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// The part of the monitor this file may spawn in. `None` is the whole of it — the mode's
    /// ordinary random placement — so an author who has said nothing is not pinned to a rectangle
    /// that was the default when they wrote the pack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<SpawnRegion>,
    /// Which monitor this file prefers. `None` means the mode's choice, which is a random one of
    /// the monitors the user allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<MonitorPreference>,
    /// A caption belonging to this file, as opposed to the tag-matched pool in `captions`. Still
    /// under the user's `captions_enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// `VideoPopupOpts::loop` for this clip — `Some(false)` closes the popup when the clip ends,
    /// which a short clip usually wants and the mode-wide default cannot express.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_loop: Option<bool>,
    /// `VideoPopupOpts::audio` for this clip. Still under the user's popup-sound switch: this can
    /// silence a clip the user allowed, never unsilence one they didn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_audio: Option<bool>,
    /// This clip's soundtrack's own level, for levelling a pack assembled from mixed sources —
    /// the same job [`AudioMedia::volume`] does for sound files, which clips need at least as
    /// badly. Composes with the user's popup volume rather than replacing it, so it can quieten a
    /// clip that comes in hot but cannot make one louder than the user allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_volume: Option<f64>,
    /// Sounds paired explicitly with this popup, by media id — the cases tag matching cannot
    /// express. A set: the mode picks one at random, so the order carries no meaning and is
    /// normalised on read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio: Vec<u64>,
}

/// What a pack author says about one audio file. See [`PopupMedia`] for the conventions; the same
/// "absent means no opinion" rule applies.
///
/// Deliberately no `loop`. A track that should repeat is expressible already -- a pack whose
/// background pool is one file plays that file on a loop, because the rotation re-picks it -- and
/// as an option it did more harm than good: on a popup sound it means nothing (a sting that never
/// ends), and on a background track it *stops the rotation*, so one file marked to loop silently
/// keeps every other track in the pack from ever playing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AudioMedia {
    /// This track's own level, for levelling a pack assembled from mixed sources. Composes with
    /// the user's volume rather than replacing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
}

/// The part of a monitor a popup may spawn in, as fractions of its usable area — the
/// `SpawnRegion` class in `api.lua`, which this reaches the engine as.
///
/// This *replaced* a nine-value anchor, and subsumes it: the engine places the window entirely
/// inside the region, centring it on the region and clamping to the screen when it does not fit,
/// so a region of zero size names one placement exactly (`{1, 1, 0, 0}` is the bottom-right
/// corner, `{0.5, 0.5, 0, 0}` is centred). One field instead of two, and "somewhere in the left
/// half" stops being inexpressible.
///
/// Sanitised on the way in rather than trusted: a pack is data, and NaN reaching
/// `rand::random_range` is a panic in the engine.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct SpawnRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn make_finite(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

fn round_thousandth(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

impl SpawnRegion {
    pub const FULL: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    /// This region with every edge inside the monitor and no negative or non-finite extent.
    /// Rounded to the nearest thousandth.
    pub fn sanitized(self) -> Self {
        let x = make_finite(self.x).clamp(0.0, 1.0);
        let y = make_finite(self.y).clamp(0.0, 1.0);

        Self {
            x: round_thousandth(x),
            y: round_thousandth(y),
            width: round_thousandth(make_finite(self.width).clamp(0.0, 1.0 - x)),
            height: round_thousandth(make_finite(self.height).clamp(0.0, 1.0 - y)),
        }
    }

    pub fn is_full(&self) -> bool {
        self.sanitized() == Self::FULL
    }
}

/// Which monitor a popup prefers, when the user has more than one.
///
/// A *preference*, not a guarantee: the user may have switched their primary monitor off in the
/// Monitors tab, and a pack cannot overrule that. The mode falls back to its ordinary random
/// choice rather than refusing to spawn.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MonitorPreference {
    /// Any monitor the user allows, chosen at random. The same as saying nothing; the editor
    /// writes `None` rather than this, and it exists so a mode reading the field can match
    /// exhaustively.
    Any,
    /// The user's primary monitor.
    Primary,
}

impl ToSql for MonitorPreference {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        serialize_to_db_value(self)
    }
}

impl FromSql for MonitorPreference {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        deserialize_from_db_value(value)
    }
}

/// A caption selected from the pool for a popup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Caption {
    /// Stable identifier for this content entry. `0` is an unassigned id used while creating a
    /// new entry; the database assigns its actual id when it is stored.
    #[serde(default)]
    pub id: i64,
    pub text: String,
    /// Which media tags this applies to; empty means "applies regardless of media/context"
    /// (subsumes Edgeware's separate `default` bucket).
    #[serde(default)]
    pub tags: Vec<String>,
}

/// A prompt and its optional author-selected answer deadline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Prompt {
    #[serde(default)]
    pub id: i64,
    pub text: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Absent means the default mode derives a deadline from the prompt's character count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<f64>,
}

/// A desktop notification: `text` is its body and `summary` is its optional title.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Notification {
    #[serde(default)]
    pub id: i64,
    pub text: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Absent (or empty) means the notification is shown with no title, which is what every
    /// converted Edgeware pack gets — Edgeware notifications are bodies only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WebLink {
    #[serde(default)]
    pub id: i64,
    pub url: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// A named, described, user-toggleable set of tags. See `behaviour-design/default-mode.md`
/// (Ownership): "named, described sets of tags with `enabled_by_default`". The resolver
/// synthesizes one boolean mode option per group (see `behaviour::resolver`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContentGroup {
    /// Stable id used as the synthesized option key's suffix; the converter uses the Edgeware
    /// mood name.
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// OR'd: media matching any of these tags belongs to the group.
    pub tags: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled_by_default: bool,
}

fn default_true() -> bool {
    true
}

/// The behaviour document assembled from the pack's `behaviour_*` tables.
///
/// It carries no version of its own. It used to, back when it was a JSON blob that had to
/// describe its own shape; now it is rows, and the pack database's migration ledger says which
/// shape they are in. `shared::db::migrate` already refuses a pack whose schema is newer than the
/// binary understands, which is the check the document's own version was a second, weaker copy of.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Behaviour {
    #[serde(default)]
    pub content: Content,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline: Option<Timeline>,
}

impl Behaviour {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn read(conn: &Connection) -> Result<Self> {
        let (wallpaper, splash) = conn
            .query_row(
                "SELECT wallpaper, splash FROM behaviour_content WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, Option<u64>>(0)?, row.get::<_, Option<u64>>(1)?)),
            )
            .optional()?
            .unwrap_or((None, None));
        Ok(Self {
            content: Content {
                popups: read_popup_media(conn)?,
                audio: read_audio_media(conn)?,
                content_groups: read_content_groups(conn)?,
                captions: read_entries(conn)?,
                prompts: read_entries(conn)?,
                notifications: read_entries(conn)?,
                web_links: read_entries(conn)?,
                wallpaper,
                splash,
            },
            timeline: read_timeline_if_enabled(conn)?,
        })
    }

    /// Replaces the table-backed behaviour document.
    pub fn write(&self, tx: &Transaction<'_>) -> Result<()> {
        tx.execute("DELETE FROM behaviour_content", [])?;
        tx.execute("DELETE FROM behaviour_transition", [])?;
        tx.execute("DELETE FROM behaviour_stage", [])?;
        tx.execute("DELETE FROM behaviour_timeline", [])?;
        tx.execute("DELETE FROM behaviour_popup_audio_pair", [])?;
        tx.execute("DELETE FROM behaviour_popup_media_fields", [])?;
        tx.execute("DELETE FROM behaviour_audio_media", [])?;
        tx.execute("DELETE FROM behaviour_content_group", [])?;
        tx.execute("DELETE FROM behaviour_content_entry", [])?;

        let content = &self.content;
        tx.execute(
            "INSERT INTO behaviour_content (singleton, wallpaper, splash) VALUES (1, ?, ?)",
            params![content.wallpaper, content.splash],
        )?;
        write_popup_media(tx, &content.popups)?;
        write_audio_media(tx, &content.audio)?;
        write_content_groups(tx, &content.content_groups)?;
        write_entries(tx, &content.captions)?;
        write_entries(tx, &content.prompts)?;
        write_entries(tx, &content.notifications)?;
        write_entries(tx, &content.web_links)?;
        if let Some(timeline) = self.timeline.as_ref() {
            write_timeline(tx, timeline)?;
        }

        Ok(())
    }

    pub fn validate(&self) -> Vec<ValidationIssue> {
        let Some(timeline) = &self.timeline else {
            return vec![];
        };
        timeline.validate()
    }

    /// Points `slot` at `media`, if that slot exists and is still empty.
    ///
    /// Only-if-empty because a slot is filled part-way through a long-running import, and the
    /// Content tab is live throughout: a slot the author set themselves in the meantime is their
    /// answer, not one to overwrite. Returns whether it was filled.
    pub fn fill_media_reference(&mut self, slot: &MediaSlot, media: u64) -> bool {
        for (candidate, value) in self.media_reference_slots() {
            if &candidate == slot && value.is_none() {
                *value = Some(media);
                return true;
            }
        }
        false
    }

    /// Every slot that holds a media id, with a mutable handle on it. The single place that knows
    /// where references live, so adding a slot later can't leave one of the operations above
    /// quietly not covering it.
    fn media_reference_slots(&mut self) -> impl Iterator<Item = (MediaSlot, &mut Option<u64>)> {
        let stages = self
            .timeline
            .iter_mut()
            .flat_map(|timeline| timeline.stages.iter_mut())
            .flat_map(|stage| {
                let entry = &mut stage.on_enter;
                let StageEntry { splash, sound, .. } = entry;
                [
                    (
                        MediaSlot::StageWallpaper {
                            stage: stage.id.clone(),
                        },
                        &mut stage.content.wallpaper,
                    ),
                    (
                        MediaSlot::StageAudio {
                            stage: stage.id.clone(),
                        },
                        &mut stage.content.audio,
                    ),
                    (
                        MediaSlot::StageEntrySplash {
                            stage: stage.id.clone(),
                        },
                        splash,
                    ),
                    (
                        MediaSlot::StageEntrySound {
                            stage: stage.id.clone(),
                        },
                        sound,
                    ),
                    (
                        MediaSlot::StagePromptSound {
                            stage: stage.id.clone(),
                        },
                        &mut stage.prompt.sound,
                    ),
                ]
            });
        [
            (MediaSlot::Wallpaper, &mut self.content.wallpaper),
            (MediaSlot::Splash, &mut self.content.splash),
        ]
        .into_iter()
        .chain(stages)
    }

    /// Every media id this document references, in no particular order. Used to decide whether a
    /// file a slot is being cleared from is still needed elsewhere (see the pack editor's slot
    /// lifecycle) -- a base wallpaper reused by a timeline stage is Edgeware's ordinary case, so
    /// "clear this stage's wallpaper" must not take the pack's main one with it.
    pub fn referenced_media_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = [self.content.wallpaper, self.content.splash]
            .into_iter()
            .flatten()
            .collect();
        if let Some(timeline) = &self.timeline {
            ids.extend(
                timeline
                    .stages
                    .iter()
                    .filter_map(|stage| stage.content.wallpaper),
            );
            ids.extend(
                timeline
                    .stages
                    .iter()
                    .filter_map(|stage| stage.content.audio),
            );
            ids.extend(
                timeline
                    .stages
                    .iter()
                    .filter_map(|stage| stage.on_enter.splash),
            );
            ids.extend(
                timeline
                    .stages
                    .iter()
                    .filter_map(|stage| stage.on_enter.sound),
            );
            ids.extend(
                timeline
                    .stages
                    .iter()
                    .filter_map(|stage| stage.prompt.sound),
            );
        }
        ids
    }
}

/// The `timeline` section: Timeline-mode data. Expressed as an ordered sequence of stages
/// connected by transitions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Timeline {
    /// Optional per-pack display name for the built-in timeline mode. When a pack ships a
    /// timeline it can label how that mode is presented (`config`'s `build_mode_groups` shows
    /// this in place of the mode's own name) -- e.g. the Edgeware converter emits "Corruption",
    /// matching the term those packs' users already know. `None` falls back to the mode's own
    /// name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub stages: Vec<Stage>,
    #[serde(default)]
    pub transitions: Vec<Transition>,
}

impl Timeline {
    pub fn validate(&self) -> Vec<ValidationIssue> {
        let mut issues = vec![];
        let mut ids = HashSet::new();
        for (index, stage) in self.stages.iter().enumerate() {
            if !ids.insert(stage.id.as_str()) {
                issues.push(ValidationIssue::error(
                    format!("timeline.stages[{index}].id"),
                    "Stage IDs must be unique",
                ));
            }
            let final_stage = index + 1 == self.stages.len();
            if final_stage && stage.end.is_some() {
                issues.push(ValidationIssue::error(
                    format!("timeline.stages[{index}].end"),
                    "The final stage must run until the session ends",
                ));
            } else if !final_stage && stage.end.is_none() {
                issues.push(ValidationIssue::error(
                    format!("timeline.stages[{index}].end"),
                    "Every non-final stage needs an ending condition",
                ));
            }
            if let Some(end) = &stage.end
                && end.duration_seconds.is_none()
                && end.event_count.is_none()
            {
                issues.push(ValidationIssue::error(
                    format!("timeline.stages[{index}].end"),
                    "An ending condition needs a duration or event count",
                ));
            }
        }
        for (index, pair) in self.stages.windows(2).enumerate() {
            let matches = self
                .transitions
                .iter()
                .filter(|transition| {
                    transition.from_stage == pair[0].id && transition.to_stage == pair[1].id
                })
                .count();
            if matches != 1 {
                issues.push(ValidationIssue::error(
                    format!("timeline.transitions[{index}]"),
                    "Each adjacent pair of stages needs exactly one transition",
                ));
            }
        }
        issues
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Stage {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<StageEnd>,
    #[serde(default)]
    pub content: ContentSelection,
    #[serde(default)]
    pub events: Events,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub movement: Option<Movement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mitosis: Option<Mitosis>,
    #[serde(default, skip_serializing_if = "StageEntry::is_default")]
    pub on_enter: StageEntry,
    #[serde(default, skip_serializing_if = "StagePrompt::is_default")]
    pub prompt: StagePrompt,
}

/// Declarative punctuation fired once after a stage transition has completed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct StageEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub splash: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub popup_burst: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification: Option<String>,
}

impl StageEntry {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StagePrompt {
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub timeouts_enabled: bool,
    #[serde(default = "default_one", skip_serializing_if = "is_one")]
    pub timeout_multiplier: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub popup_burst: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<u64>,
}

impl Default for StagePrompt {
    fn default() -> Self {
        Self {
            timeouts_enabled: true,
            timeout_multiplier: 1.0,
            popup_burst: None,
            sound: None,
        }
    }
}

impl StagePrompt {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_one() -> f64 {
    1.0
}

fn is_one(value: &f64) -> bool {
    *value == 1.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ContentSelection {
    /// `None` uses all content; `Some([])` deliberately selects none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Tags that keep a file *out*, whatever [`Self::tags`] says.
    ///
    /// The stage shows a file when `tags` is absent or matched **and** nothing here is matched.
    /// It is the natural way to say "everything except the extreme stuff", which an inclusion list
    /// can only express by enumerating everything else. Taking out single files is
    /// [`Self::removed`]'s job, not this list's.
    ///
    /// Empty is the default and means what it says. There is no `None` state, because "excludes
    /// nothing" and "no exclusion list" are the same stage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Files put into the stage by hand, whatever the tags say.
    ///
    /// Per-file membership is stored here rather than as tags on the files, so taking one file in
    /// or out of one stage never edits the author's own vocabulary or invents tags of its own. The
    /// editor keeps only overrides that change the answer: nothing here is also selected by the
    /// tags. See `design/stage-content.md`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<u64>,
    /// Files taken out of the stage by hand, though the tags select them. Only ever files the
    /// tags do select, for the same reason as [`Self::added`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<u64>,
    /// Id of the media file this stage sets as the wallpaper. `None` retains whatever the
    /// previous stage (or `Content::wallpaper`) left in effect -- an absolute write, not a
    /// delta, which is why one id is enough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper: Option<u64>,
    /// Background track selected on entry. `None` retains whatever is already playing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<u64>,
    /// Select a fresh background track from the stage's active tags on entry. Mutually exclusive
    /// with `audio`; absence of both retains what is currently playing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub audio_random: bool,
}

impl ContentSelection {
    /// Whether the tags alone put a file carrying `tags` in the stage, before any override.
    pub fn tags_select(&self, tags: &[impl AsRef<str>]) -> bool {
        let has = |wanted: &String| tags.iter().any(|tag| tag.as_ref() == wanted);
        let included = match &self.tags {
            None => true,
            Some(restriction) => restriction.iter().any(has),
        };
        included && !self.exclude.iter().any(has)
    }

    /// Whether file `id`, carrying `tags`, is in the stage: added by hand, or selected by the tags
    /// and not removed by hand.
    ///
    /// Scans the by-hand lists, which is fine for one file. To ask about many, use
    /// [`Self::matcher`].
    pub fn selects(&self, id: u64, tags: &[impl AsRef<str>]) -> bool {
        self.added.contains(&id) || (!self.removed.contains(&id) && self.tags_select(tags))
    }

    /// The selection with its by-hand lists indexed, for asking about many files: a pack's worth
    /// of [`Self::selects`] calls would otherwise scan both lists once per file.
    pub fn matcher(&self) -> ContentMatcher<'_> {
        ContentMatcher {
            selection: self,
            added: self.added.iter().copied().collect(),
            removed: self.removed.iter().copied().collect(),
        }
    }
}

/// A [`ContentSelection`] ready to answer for many files. See [`ContentSelection::matcher`].
pub struct ContentMatcher<'a> {
    selection: &'a ContentSelection,
    added: HashSet<u64>,
    removed: HashSet<u64>,
}

impl ContentMatcher<'_> {
    /// [`ContentSelection::selects`].
    pub fn selects(&self, id: u64, tags: &[impl AsRef<str>]) -> bool {
        self.added.contains(&id)
            || (!self.removed.contains(&id) && self.selection.tags_select(tags))
    }

    /// [`ContentSelection::tags_select`].
    pub fn tags_select(&self, tags: &[impl AsRef<str>]) -> bool {
        self.selection.tags_select(tags)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Events {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub popup: Option<EventSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<EventSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification: Option<EventSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<EventSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<EventSchedule>,
}

impl Events {
    /// The schedule for `kind`, or `None` if the stage does not schedule that kind at all.
    pub fn get(&self, kind: EventKind) -> Option<&EventSchedule> {
        match kind {
            EventKind::Popup => self.popup.as_ref(),
            EventKind::Web => self.web.as_ref(),
            EventKind::Notification => self.notification.as_ref(),
            EventKind::Prompt => self.prompt.as_ref(),
            EventKind::Sound => self.sound.as_ref(),
        }
    }

    /// Sets one kind's schedule, or stops the stage scheduling it with `None`.
    ///
    /// Addressed by `EventKind` rather than by field so that a caller working from the event kind it
    /// was handed — a command naming one kind — cannot reach the wrong one.
    pub fn set(&mut self, kind: EventKind, schedule: Option<EventSchedule>) {
        let slot = match kind {
            EventKind::Popup => &mut self.popup,
            EventKind::Web => &mut self.web,
            EventKind::Notification => &mut self.notification,
            EventKind::Prompt => &mut self.prompt,
            EventKind::Sound => &mut self.sound,
        };
        *slot = schedule;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventSchedule {
    pub interval: Interval,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_delay_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Interval {
    Fixed {
        seconds: f64,
    },
    Random {
        minimum_seconds: f64,
        maximum_seconds: f64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Movement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_speed: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mitosis {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StageEnd {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_count: Option<EventCountCondition>,
    #[serde(default)]
    pub strategy: EndStrategy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventCountCondition {
    pub event: EventKind,
    pub count: u32,
    #[serde(default)]
    pub scope: CountScope,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum EndStrategy {
    #[default]
    Any,
    All,
}

impl ToSql for EndStrategy {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        serialize_to_db_value(self)
    }
}

impl FromSql for EndStrategy {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        deserialize_from_db_value(value)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CountScope {
    #[default]
    Stage,
    Session,
}

impl ToSql for CountScope {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        serialize_to_db_value(self)
    }
}

impl FromSql for CountScope {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        deserialize_from_db_value(value)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Popup,
    Web,
    Notification,
    Prompt,
    Sound,
}

impl ToSql for EventKind {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        serialize_to_db_value(self)
    }
}

impl FromSql for EventKind {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        deserialize_from_db_value(value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Transition {
    pub id: String,
    pub from_stage: String,
    pub to_stage: String,
    #[serde(default)]
    pub duration_seconds: f64,
    #[serde(default)]
    pub easing: Easing,
    #[serde(default)]
    pub affected: Vec<TransitionCategory>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Easing {
    #[default]
    Linear,
    EaseIn,
    EaseOut,
    EaseInOut,
}

impl ToSql for Easing {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        serialize_to_db_value(self)
    }
}

impl FromSql for Easing {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        deserialize_from_db_value(value)
    }
}

#[derive(Debug)]
struct NotSerializedToStringError;

impl Display for NotSerializedToStringError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Value did not serialize to a string")
    }
}

impl std::error::Error for NotSerializedToStringError {}

fn serialize_to_db_value<T: Serialize>(
    value: &T,
) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => Ok(rusqlite::types::ToSqlOutput::from(text)),
        Ok(_) => Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            NotSerializedToStringError,
        ))),
        Err(err) => Err(rusqlite::Error::ToSqlConversionFailure(Box::new(err))),
    }
}

fn deserialize_from_db_value<T: DeserializeOwned>(
    value: rusqlite::types::ValueRef<'_>,
) -> rusqlite::types::FromSqlResult<T> {
    serde_json::from_value(serde_json::Value::String(value.as_str()?.to_string()))
        .map_err(|err| rusqlite::types::FromSqlError::Other(Box::new(err)))
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransitionCategory {
    Events,
    Movement,
    Mitosis,
    PopupInterval,
    WebInterval,
    NotificationInterval,
    PromptInterval,
    SoundInterval,
    Crossfade,
    MovementMinimumSpeed,
    MovementMaximumSpeed,
    MitosisChance,
    MitosisCount,
}

impl ToSql for TransitionCategory {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        serialize_to_db_value(self)
    }
}

impl FromSql for TransitionCategory {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        deserialize_from_db_value(value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ValidationIssue {
    pub path: String,
    pub severity: ValidationSeverity,
    pub message: String,
}

impl ValidationIssue {
    fn error(path: String, message: impl Into<String>) -> Self {
        Self {
            path,
            severity: ValidationSeverity::Error,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ValidationSeverity {
    Error,
    Warning,
}

#[cfg(test)]
mod tests {
    use super::{
        Behaviour, Content, ContentSelection, EndStrategy, Events, MediaSlot, Stage, StageEnd,
        Timeline,
    };

    #[test]
    fn wallpaper_and_splash_are_opt_in_with_no_mechanical_default() {
        // No mechanical fallback: an author who never fills either slot gets `None`, not an
        // assumed "wallpaper.png"/"loading_splash.png" -- see `Content`'s doc comment.
        let content = Content::default();
        assert_eq!(content.wallpaper, None);
        assert_eq!(content.splash, None);
    }

    fn behaviour_with_slots(wallpaper: u64, splash: u64, stage_wallpaper: u64) -> Behaviour {
        let mut behaviour = Behaviour::new();
        behaviour.content.wallpaper = Some(wallpaper);
        behaviour.content.splash = Some(splash);
        behaviour.timeline = Some(Timeline {
            stages: vec![Stage {
                id: "stage-1".to_string(),
                label: "Stage 1".to_string(),
                end: None,
                content: ContentSelection {
                    wallpaper: Some(stage_wallpaper),
                    ..ContentSelection::default()
                },
                events: Events::default(),
                movement: None,
                mitosis: None,
                on_enter: Default::default(),
                prompt: Default::default(),
            }],
            transitions: vec![],
            label: None,
        });
        behaviour
    }

    #[test]
    fn filling_a_media_reference_respects_a_slot_that_is_already_set() {
        // The import fills slots at the end of a long-running job, and the Content tab is live
        // throughout: a slot the author set in the meantime is their answer, not one to replace.
        // Mid-import: the wallpaper and the stage's are still empty (their files haven't landed),
        // while the author has already picked a splash by hand.
        let mut behaviour = Behaviour::new();
        behaviour.timeline = behaviour_with_slots(1, 2, 3).timeline;
        behaviour.timeline.as_mut().unwrap().stages[0]
            .content
            .wallpaper = None;
        behaviour.content.splash = Some(99);

        assert!(behaviour.fill_media_reference(&MediaSlot::Wallpaper, 1));
        assert!(!behaviour.fill_media_reference(&MediaSlot::Splash, 2));
        assert!(behaviour.fill_media_reference(
            &MediaSlot::StageWallpaper {
                stage: "stage-1".to_string()
            },
            3
        ));
        assert!(behaviour.fill_media_reference(
            &MediaSlot::StageAudio {
                stage: "stage-1".to_string()
            },
            4
        ));
        // A stage deleted while the import ran simply has nowhere to fill.
        assert!(!behaviour.fill_media_reference(
            &MediaSlot::StageWallpaper {
                stage: "gone".to_string()
            },
            3
        ));

        assert_eq!(behaviour.content.wallpaper, Some(1));
        assert_eq!(behaviour.content.splash, Some(99));
        let stage = &behaviour.timeline.as_ref().unwrap().stages[0];
        assert_eq!(stage.content.wallpaper, Some(3));
        assert_eq!(stage.content.audio, Some(4));
    }

    /// The point of holding ids: a file can be renamed freely without the document hearing about
    /// it, which is what removes the rename round-trip between the editor and the backend.
    #[test]
    fn a_slot_survives_its_file_being_renamed() {
        let behaviour = behaviour_with_slots(1, 2, 3);
        let before = behaviour.referenced_media_ids();
        // A rename touches `media.file_name` and nothing else -- there is no behaviour operation
        // for it at all, which is why this test can only assert the absence of one.
        assert_eq!(before, vec![1, 2, 3]);
    }

    #[test]
    fn timeline_presence_is_distinguishable_from_absence() {
        let with_timeline = Behaviour {
            timeline: Some(Timeline::default()),
            ..Behaviour::new()
        };
        let without_timeline = Behaviour::new();

        assert!(with_timeline.timeline.is_some());
        assert!(without_timeline.timeline.is_none());
    }

    #[test]
    fn validation_reports_final_stage_and_transition_structure() {
        let mut behaviour = Behaviour::new();
        behaviour.timeline = Some(Timeline {
            stages: vec![Stage {
                id: "only".into(),
                label: "Only".into(),
                end: Some(StageEnd {
                    duration_seconds: Some(10.0),
                    event_count: None,
                    strategy: EndStrategy::Any,
                }),
                content: Default::default(),
                events: Default::default(),
                movement: None,
                mitosis: None,
                on_enter: Default::default(),
                prompt: Default::default(),
            }],
            transitions: vec![],
            label: None,
        });
        assert_eq!(behaviour.validate()[0].path, "timeline.stages[0].end");
    }
}
