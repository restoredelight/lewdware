# Behaviour: timeline track

> A report from the November 2026 gpui port, comparing the new editor with the Tauri one (since
> deleted). It's a snapshot and isn't kept up to date: some "left to do" items here have since been
> done. The current list of open issues is "Known caveats" in [`../README.md`](../README.md).

## What works

The Timeline view (`views/timeline/`) matches the Tauri editor's Experience, TimelineEditor,
StageTabs, StageEditor, TransitionEditor and EventScheduleEditor, apart from what's under "Not done".

- **Header:** enable/disable toggle; a "Timeline is off" empty state with a "Turn on timeline" button;
  a "Mode name" field (placeholder "Timeline"; blank clears the override).
- **Stage list:** each stage with its file count ("142 files") and duration readout, and the
  transition between each pair ("immediate", "30 s", "5 min"). The selection is a raised surface.
  - Add stage: goes after the selected stage, or after a selected transition's first stage, and
    copies that stage's settings.
  - Reorder: drag a row onto another (gpui drag and drop), or use Move up / Move down in the stage
    header.
  - Duplicate.
  - Remove: shows the Tauri confirmation dialog, which says what slots it clears.
- **Stage editor:** a rename field, Move up/down, Duplicate and Remove over five tabs. The heading
  and the tab strip stay put and only the tab's body scrolls; the tab is kept when another stage
  is selected, so the stages can be compared one aspect at a time.
  - Content (`content.rs`, `design/stage-content.md`): the rule (Include: "All content" or "Files
    with tags", which starts from the previous stage's tags; Exclude), a readout "12 of 30 files ·
    2 added by hand · 1 removed" whose links show the by-hand files, and the stage's files in the
    library's grid (`library/grid.rs`). Show: In stage / Not in stage / Changed by hand / All; in
    the last two, files outside the stage are dimmed. By-hand files get a "+" or "−" corner mark.
    Add to stage, Remove from stage and Reset to tags act on the selection; Space toggles it;
    double-click or Enter opens the viewer. Per-file membership is stored as overrides, never as
    tags.
  - Start: wallpaper (the slot names the inherited wallpaper) and background audio (keep / random
    / a specific track slot); then what fires once on entry: splash, sound, notification, popup
    burst.
  - Events: a card per kind, switched on in its title bar, with "Previous stage: every 30s" (or
    "off") under the title. When on: Interval (fixed or random range), Every / Between, Initial
    delay and Maximum active as labelled fields. The Prompts card adds deadlines, the deadline
    multiplier, and what a wrong answer or expired prompt does (popups, sound).
  - Windows: moving windows (speeds) and mitosis (chance as a percentage, copies).
  - Duration: the duration, an additional event condition with its event count, "Advance when",
    and "Then change to <next>" with a link to the transition.
- **Transition editor:** duration, easing (disabled at 0 s), gradual changes for each value, and
  links back to both stages. Legacy broad categories are expanded by the core op.
- **Media slots:**
  - "Choose from pack" opens a searchable list of the files the slot can take: images; images or
    videos for splashes; audio for sounds.
  - "Replace" and "Remove".
  - Choosing an existing file doesn't mark it as scenery (same as Tauri's `set_media_slot`).
- **Edits:**
  - Every control is one `Editor::apply`, so one undo entry.
  - Text and numbers commit on Enter or blur (`fields.rs`), and Escape restores the stored value.
    Toggles and selects commit when they change.
  - A field that isn't focused always shows the stored value, so undo, redo and edits from
    elsewhere show up.
  - Selecting another stage, adding, removing or moving a stage, or opening a picker commits the
    focused field first.
  - The view redraws on the Timeline, Slots, Tags and Media scopes.
- **"Appears in" component** (`views/timeline/membership.rs`) for the library inspector. See
  "Mounting the membership component" below.

## Core (pack-editor-core)

- **`pack/ops/timeline.rs`:**
  - Every timeline write as `fn(conn, ...) -> Result<T>`, with the Tauri undo labels.
  - The reads `stage_removal_impact`, `author_tags` and `next_stage_name`.
  - The planned actions (`remove_stage_action`, `set_stage_label_action`,
    `restrict_stage_content_action`, `set_stage_audio_random_action`,
    `set_stage_membership_action`) are public builders. The Tauri commands now call them; I moved the
    bodies and didn't change what they do.
- **`session/timeline.rs`:** one-line `Session` methods over those ops.
- **Behaviour that isn't a straight port** (all small):
  - Enabling a timeline with no stages also adds "Stage 1", in the same undo entry.
  - New stages get the first free "Stage N" name.
  - Blank stage names are refused.
  - Numeric inputs are validated: no zero intervals, no negative durations, chance between 0 and 1,
    multiplier at least 0.1.
  - Choosing a different end event keeps the count.
  - `set_stage_slot` and `clear_stage_slot` refuse anything that isn't a stage's slot.
- **Tests:** `pack/tests/timeline.rs` has 16 tests through `Session`. They cover each edit, its undo
  label, undo and redo, membership overrides, slots and transitions.

## Verification

- `cargo test -p pack-editor-core`: 118 passed, 2 ignored. That includes the 16 new tests.
- `cargo clippy -p pack-editor-gpui -p pack-editor-core`: nothing in this track's files.
- `cargo check -p lewdware-pack-editor` (the Tauri app) after moving the command bodies: clean. Its
  build script needs the ffmpeg sidecars in `pack-editor/src-tauri/binaries`, so I symlinked the main
  tree's copies for the check and removed the link afterwards.
- `ui-check.sh --seed 30`, with each screenshot checked by eye:
  - The timeline when it's off.
  - Turning it on: Stage 1 appears.
  - Adding a stage.
  - Renaming by typing and pressing Enter.
  - The Content tab (2026-11-15): Include → Files with tags, adding `blue`, adding files by hand
    with the button and with Space, the All view's dimming and "+" marks, and "Appears in".
  - The Choose from pack picker, and filling the wallpaper from it.
  - The transition editor.
  - The removal dialog, and Escape.
  - Typing in the stage name, then Escape: the old name comes back.
  - Turning on a Popups schedule: its controls show.
  - The stage duration card, with "Then change to Stage 2" and "Immediately".
- **Not exercised in the UI:**
  - Dragging to reorder (I didn't try xdotool drags).

## Content tab at 10,000 files

Measured 2026-11-15 with `ui-check.sh --seed 10000`: timing printed around the work on the UI
thread, then removed. The stage selects `blue` (3,333 files); the bulk edits select the other
6,667 and add them by hand, then reset them.

| Work | Release | Debug |
| --- | --- | --- |
| Refresh the Content tab (opening it, a rule edit, Show, each search keystroke) | 1-4 ms | 6-18 ms |
| Stage-list counts | under 1 ms | under 1 ms |
| Draw the timeline page / the grid, on average | 1.3 / 0.3 ms | |

Bulk edit of 6,667 files, before and after the fix below:

| Work | Release, before | Debug, before | Debug, after |
| --- | --- | --- | --- |
| Save the add | 100 ms | 1,856 ms | 121 ms |
| Refresh after it | 12-23 ms | 230-970 ms | 15-18 ms |
| Stage-list counts after it | 9 ms | 1,008 ms | 3 ms |
| Save the reset | 85 ms | | 82 ms |

The fix: the bulk edit grew with the square of the files it touched. `edit_overrides` scanned
both by-hand lists and ran a tag query per file, `write_stage_overrides` rewrote every row with a
freshly prepared statement, and `ContentSelection::selects` scanned the by-hand lists per file.
Now the tags come from one query, the lists are sets, only changed rows are written, and many-file
callers use `ContentSelection::matcher`. The release build wasn't re-measured after the fix (it
takes about 11 minutes to build); the debug numbers give the scale.

## Not done

_Written at the merge (2026-11-09). Items done since have been removed; the README's "Known caveats" is the current list._

- **The entry notification is a single-line field.** Tauri used a two-row textarea.
- **The Content tab and the stage-list counts work membership out on the UI thread,** one pass
  over the pack per refresh (and per stage, for the counts, cached until the timeline, tags or media
  change). Measured at 10,000 files; see "Content tab at 10,000 files" below.
- **The corner mark's tooltip doesn't say which tag matched** ("Removed by hand; matches intense"
  in the design).
- **No "reveal stage wallpaper" deep link** (Tauri's `experienceTargetStageId`).

## The membership component

```rust
use crate::views::timeline::{stage_membership, StageMembership};

// Once, e.g. when the inspector is created:
let membership: Entity<StageMembership> = stage_membership(editor.clone(), file_id, cx);
// In render:
.child(membership.clone())
// When the selected file changes:
membership.update(cx, |m, cx| m.set_media(new_id, cx));
// Optional: m.set_label("Appears in", cx)
```

- It renders nothing when the pack has no stages.
- It subscribes to the editor itself, on the Timeline, Tags and Media scopes.
- It shows "N of M" and one checkbox row per stage. Clicking a row toggles membership as one undo
  entry. A by-hand row says "by hand" and has a Reset link that hands the file back to the tags.
  Nothing it does touches tags, so there's no confirmation.
- It's mounted in the library inspector and the viewer.

## Changes outside owned files

- `pack-editor-core/src/pack/tests/mod.rs`: added `mod timeline;`.
- `pack-editor/src-tauri/src/commands/behaviour/stage.rs`: `remove_stage`, `set_stage_label`,
  `restrict_stage_content`, `set_stage_membership` and `set_stage_audio_random` call the
  `ops::timeline::*_action` builders instead of building the actions inline. Imports trimmed to
  match.
- `pack-editor/src-tauri/src/commands/behaviour/queries.rs`: `get_stage_removal_impact` calls
  `ops::timeline::stage_removal_impact`. Its local `StageRemovalImpact` struct is gone; the core one
  serializes to the same JSON.

## For the merger

- **Slot ops overlap with Content.** `ops::timeline::set_stage_slot` and `clear_stage_slot` duplicate
  the bodies of `MediaPack::fill_media_slot(.., false)` and `clear_media_slot`, restricted to stage
  slots, so that I didn't have to touch `pack/media.rs`. If the Content track moved the same bodies
  into `ops::content` for the pack wallpaper and splash, merge them into one op and have both tracks
  call it.
- **Duplicated constant.** `ops::timeline::DEFAULT_STAGE_SECONDS` repeats the constant in
  `shared::behaviour::editor`, which `shared` doesn't export.
- **Candidates for `shared-gpui`,** if another track built the same things:
  - `views/timeline/fields.rs`: fields that commit on blur, cancel on Escape and resync.
  - The slot picker and tag list in `widgets.rs`.
- **Shared target dir.** The worktrees produce identical artifact hashes, so `cargo check` and
  ui-check sometimes built against another worktree's `pack-editor-core`. My final test, clippy and
  ui-check runs touched `pack-editor-core/src/lib.rs` and `pack-editor-gpui/src/main.rs` first and
  didn't use `--no-build`. The final test and clippy runs also used `CARGO_INCREMENTAL=0`.
- **Shared scratchpad.** The agents' scratchpad directory is shared too, and another agent
  overwrote a helper script of mine. Mine now live in `scratchpad/timeline-track/`.
