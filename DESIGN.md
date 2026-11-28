# Lewdware UI design guide

This is the agreed-upon visual language for the config app (`config-gpui/`) and the
pack editor (`pack-editor-gpui/`), both gpui apps sharing `shared-gpui/`. It was set
during the July 2026 visual-identity pass, when both apps were Svelte + Tauri, and
carried over in the November 2026 port to gpui. **If you are touching UI in these
apps, follow this document.** When something here conflicts with a quick fix, the design guide wins —
raise the conflict rather than silently diverging.

Origin: the approved style tile lives at
<https://claude.ai/code/artifact/73fc40db-6869-4708-b870-aaa75fcb260c>. This file
is the canonical, code-backed version of that direction.

---

## The thesis

**Less website, more instrument.** The apps used to read like a generic SaaS
dashboard. The job is to make them feel like a desktop tool without hurting
usability, while keeping the black / white / red identity. Four moves carry it:

1. **Warm the blacks** so the red belongs to the neutrals (warm near-blacks, not
   blue-grey).
2. **Give what the app "reads out" its own quiet layer** — statuses, counts, file sizes,
   timestamps — as small muted text with tabular figures, and shortcuts as keycaps.
3. **Sharpen the chrome** into seamed panels: small radii (2–3px), visible borders,
   surfaces that tile rather than float.
4. **Spend all the boldness in one place** — dialogs and overlays styled as
   _spawned popup windows_, which is literally what Lewdware does. Everything else
   stays quiet.

Hard rejections from the user, do not reintroduce them:

- **No all-caps / letterspaced text.** Sentence case everywhere, including
  readouts. No `text-transform: uppercase` in this project.
- **No glow.** No pink/blush text floating on dark grounds, no over-saturated warm
  haze. Keep the accent in edges and underlines; prefer crisp contrast and
  definition over tinted atmosphere.
- **No pills.** No fully rounded tags or badges (`rounded_full` on a label). Say what a
  tag would say as muted text, or better, structure the content so it needn't be said
  (group a list under headings rather than tagging every row). Removable chips, such as
  the tags on a file, use the normal 2px radius.
- **No monospace readouts.** The mono "machine talking" layer read as vibe-coded and was
  removed in November 2026. Mono survives only where text is literally machine text: file
  paths and log lines.

---

## Token architecture (read this before editing colors)

**`shared-gpui/src/theme.rs`** is the source of truth: every token below is a
constant there (`theme::SURFACE`, `theme::ACCENT_HOVER`, `theme::RADIUS_MD`, ...),
and `theme::install` feeds them into gpui-component's theme for the few widgets
that come from it (inputs, sliders). Components use the constants, never raw hex.
Some prose below still uses the CSS names from the Tauri apps (`--ui-surface`,
`--ui-shadow-pop`); the Rust constant is the same name in upper snake case
(`theme::SURFACE`), or a function for the shadow colour (`theme::shadow_pop()`).

Both apps are **dark-only**. Do not add a light theme unless the user asks.

---

## Palette

| Constant (`theme::`)            | Hex                   | Role                                         |
| ------------------------------- | --------------------- | -------------------------------------------- |
| `BG`                            | `#0a0809`             | Warm black — app background                  |
| `SURFACE`                       | `#141113`             | Panel surface                                |
| `SURFACE_RAISED`                | `#1f191c`             | Hover / selected surface                     |
| `SURFACE_HIGHLIGHT`             | `#2b2428`             | Hover / selection on an already raised surface |
| `BORDER`                        | `#2c2529`             | Seams / borders                              |
| `BORDER_STRONG`                 | `#463c41`             | Emphasized borders                           |
| `TEXT`                          | `#f5f2f3`             | Bone — warm white text                       |
| `MUTED`                         | `#9e9398`             | Smoke — secondary text                       |
| `ACCENT`                        | `#c70036`             | Carmine — the one primary action             |
| `ACCENT_HOVER`                  | `#e8003f`             | Carmine hover; also the selection edge       |
| (no constant yet)               | `#ff668f`             | Blush — accent text, used _sparingly_ (the update banner's link hover) |
| `FOCUS`                         | `#ff4d7d`             | Hot pink — focus rings, media selection ring |
| `DANGER`                        | `#ff6b6b`             | Coral — destructive actions (never carmine)  |
| `DANGER_BG` / `DANGER_BORDER`   | `#321313` / `#7a2929` | Destructive backgrounds/outlines             |
| `WARNING`                       | `#d6b271`             | Sand — genuine warnings only                 |
| `WARNING_BG` / `WARNING_BORDER` | `#292112` / `#5c4b24` | Warning backgrounds/outlines                 |

**Retired — do not bring these back:**

- **Success green.** Successful outcomes are _silent_ (see Feedback conventions).
  There is no success token.
- **Blue "info".** There is no info token: neutral text (`MUTED`, on `SURFACE_RAISED`
  with `BORDER_STRONG` if it needs a box) does the "info" job.
- **Bright amber.** Warnings are desaturated **sand**, and warning color must not be
  used for routine states like "unsaved."

The palette is strictly **black / white / red + coral (destructive) + sand
(warning)**. Nothing else.

---

## The red, rationed — four jobs, four distinct treatments

Carmine is powerful only because it's rare. One red used to mean "primary,"
"selected," "enabled," and sat next to red-means-danger. Keep them separate:

1. **Carmine fill = go.** Reserved for the _single_ primary action on a surface:
   Save, Launch, Import. Nothing else gets the fill. (`Button` `variant="primary"`.)
   _Exception:_ the small state indicator inside a form control — the checkbox
   box, radio dot, toggle track — fills with the accent when checked/on (see
   `Checkbox`, `Toggle`, `RadioGroup`).

   In the config app, Launch/Stop lives permanently in the sidebar footer
   (`config-gpui/src/shell.rs`), so a page-level primary would compete with it on every
   screen forever. The rule there: **the carmine fill follows the live next step.**
   Launch holds it while it is enabled, and page actions are `secondary`. Where
   Launch is _disabled_ or absent, the page's own call to action takes the fill —
   "Choose pack..." in the no-pack empty state (Launch is disabled without a pack) and
   "Try again" on the load-error screen (the footer isn't rendered at all).

2. **Selection = raised fill, never a carmine fill.** A selected row in a list (the
   sidebar navs, the mode picker, an open menu's current option) is a **raised, filled
   row** with white text; unselected rows are plain and get a quieter fill on hover. No
   carmine edge down the side: that treatment was retired in November 2026. `ui::NavItem`
   implements it for navs; each sidebar tab carries a Lucide icon
   (`shared-gpui/src/icons.rs`).

   A raised surface highlights one step _lighter_ (`theme::SURFACE_HIGHLIGHT`): menu rows,
   buttons in a titlebar, links in the sidebar's status card. Never darker, so a
   highlight always reads as coming forward.

   Multi-select toggle strips (`ui::segmented_toggles`, the days of a week) keep the
   accent in an edge: an "on" segment is raised with a **2px carmine underline**. Grid
   selection (media tiles, the monitor preview) is an outline ring.
3. **Coral = careful.** Destructive actions are always **coral** (`#ff6b6b`), as
   text/outline, **never a carmine fill**. This is what lets a red fill never mean
   two things. (`Button` `variant="destructive"`: transparent bg, coral border/text.)
4. **Readouts are quiet.** Statuses, counts, sizes, timestamps: `ui::readout` — Inter,
   11.5px, muted, sentence case, with **tabular figures** (`theme::tabular()`) so numbers
   keep their width and line up. Shortcuts are **keycaps** (`ui::keycaps`). Values the
   app reports — not the headings above them.

The hot-pink `--ui-focus` is for **focus rings** and the media-grid selection ring,
distinct from carmine so keyboard focus never reads as "selected/primary."

---

## Typography

- **Sans (bundled Inter, `theme::FONT_SANS`)** for everything: prose, labels, headings,
  readouts, dialog titles. Readouts add tabular figures (`theme::tabular()`).
- **Mono (bundled JetBrains Mono, `theme::FONT_MONO`)** only for text that is literally
  machine text: file paths (`ui::path_text`) and log lines. Not for statuses, sizes,
  shortcuts or titles.

Both are bundled in `shared-gpui/assets/fonts/` and registered by `theme::install`, so
they render identically everywhere; never rely on a system font for either. Use
`theme::FONT_SANS` / `theme::FONT_MONO`, not the family names. gpui ignores a
variable font's weight axis, so Inter is bundled as static instances (400, 500, 600,
700) cut from the variable face; a weight between them (650, below) renders with the nearest.

The sans was `system-ui` until August 2026. That looked like "match the desktop" and
wasn't: WebKitGTK resolves `system-ui` to a family hardcoded in its Adwaita theme and
ignores the desktop's real UI font even when the settings portal offers it — measured
as Cantarell under the host's WebKit and Adwaita Sans under the Flatpak runtime's, on
a desktop set to Noto Sans. So it never rendered native on Linux, and the same build
changed appearance depending on which WebKit it ran against. Inter is also the face
the engine already ships for pack text, so the editor and its output agree.

Shared type helpers live in `shared-gpui/src/ui.rs`:

- `ui::page_title` — 17px / weight 650, sans. The top-of-page heading.
- `ui::section_title` — sans, 14px / weight 700, sentence case. (Section headings were
  briefly mono in July 2026; it read as decoration and was reverted, the first step
  towards dropping the mono readout layer altogether.)
- `ui::readout` — Inter with tabular figures, 11.5px, muted. Statuses, counts, file info.
- `ui::path_text` — mono, 11px, muted. File paths only.
- `ui::keycaps("Ctrl+Shift+Q")` — a shortcut as a row of keycaps.
- `ui::label` / `ui::hint` — row headings (13px / 500) and the muted line under them.

Keep the config app denser than a settings page: heading scale is deliberately one
step down from the old "web settings" recipe, with tighter section gaps. The pack
editor is already tool-dense.

---

## The signature: spawned windows

This is the identity. Reuse it; don't invent a second hero treatment.

`ui::dialog` is the reference implementation. A modal is a **spawned popup
window**:

- A slim **titlebar** (`SURFACE_RAISED`, 32px) with a carmine **dot**, a
  **title** (12px / 600, sentence case, ellipsized), and a **✕ close**.
- **Sharp corners** (`RADIUS_MD`, 3px) and `BORDER_STRONG`.
- A **hard offset shadow** (`theme::shadow_pop()`, black at 55%, offset 6px 6px, no
  blur) — flat, not a soft blur. Popovers use the same shadow at 4px.
- One faded **echo frame** behind, offset 10px up and left — the trail of a popup
  cascade. (`ui::dialog_window` draws the frame, shadow and echo around any body.)

The same stacked-offset-frames construction is the motif for the **drag-and-drop
"drop to import" overlay**, the **Start-screen mark**, and **empty states**. One
idea reused until it's identity. Everything around it stays quiet.

Dialog behavior to preserve when editing it: Escape closes it, and it holds Tab inside itself.

---

## Shape, depth, motion

- **Radii:** `RADIUS_SM` 2px, `RADIUS_MD` 3px. Small and tight — surfaces tile, they
  don't float. Don't reach for 8–10px card radii.
- **Depth:** the only "pop" is the hard offset shadow, and it belongs to the
  spawned-window motif (dialogs, popovers). Ordinary surfaces get **borders/seams**, not
  drop shadows.
- **Motion:** almost none. State changes (hover, selection) are instant; the only
  animation is `ui::Spinner`.
- **Control heights:** `CONTROL_COMPACT` 32px, `CONTROL_NORMAL` 36px.

---

## Keyboard focus

Every control is a tab stop and shows a **focus ring only for keyboard focus** (gpui's
`focus_visible`): `theme::FOCUS`, hot pink, 2px, drawn inside the control's edge as a hard ring
(`ui::focus_ring` for a bordered control, `ui::focus_ring_flat` for one without a border). No glow,
no offset halo, the control's radius. (On the carmine primary button the ring is bone, since hot pink on carmine barely shows.) Components in `ui.rs` do this themselves; a one-off clickable
row gets it with `.id(..).focus_ring()` / `.focus_ring_flat()` (`ui::KeyboardFocus`), and Space or
Enter then clicks it. Radios and the days strip take arrow keys, a `Select` opens on Space, Enter
or Down and its menu is driven by arrows, Enter and Escape, and dialogs hold Tab inside
themselves. An app calls `ui::init(cx)` once at startup to bind Tab.

## Feedback conventions

- **Success is silent.** A task's success just dismisses its entry — no green, no
  toast. `Store::confirm` (config-gpui) shows a brief neutral badge and is
  reserved for actions with _no other visible effect_ (currently only clipboard
  copy). The copy toast renders neutral grey.
- **Don't flash.** Progress feedback appears only after 250ms and, once shown, stays at
  least 300ms (`shared-gpui/src/busy.rs`'s `busy::Gate`, used by `ui::busy_status`), so fast
  operations never blink.
- **Buttons wait too.** `Button::loading` locks the button immediately, but its spinner appears
  only after 250ms and stays visible for at least 300ms. Keep the action label stable; the shared
  component replaces it in-place so the control never changes size.
- **Choosing is not loading.** Do not show a spinner while a native file picker is open. Disable
  related actions while necessary, then begin delayed loading feedback only after a file or
  destination has been selected and the app starts reading, converting, copying, or saving it.
- **"Live/go" is the only place red pulses.** A "running" dot is carmine; routine
  states (Allowed/Enabled) are plain text vs. muted, not colored.
- **Routine states are not warnings.** The pack editor's save indicator is a bare muted
  dot next to the pack name — absent when saved, there while a draft or unsaved changes
  are being saved — and coral + "Couldn't save" only on a real error. Detail goes in the
  tooltip. Never use the warning/sand color for "unsaved."

---

## Component inventory (`shared-gpui/src/ui.rs`)

Prefer these over hand-rolling. They already encode the rules above:

`Button` · `IconButton` · `NavItem` · `Toggle` · `checkbox` · `radio_group` ·
`radio_mark` · `Select` · `segmented_toggles` · `keycaps` · `search_field` /
`field_border` · `card` / `seam` · `page` / `page_body` · `dialog` · `popover_surface` /
`floating` · `resizable_sidebar`, and `time_field::TimeField` for times of day. Text
inputs and sliders come from gpui-component, themed by `theme::install`.

**Choosing one of several options:**

- `Select` is the default: the current value and a chevron in a **bordered box the
  size of a compact button** (32px; raised fill on hover and while open), opening a
  popover menu whose current option is a raised row. Use it everywhere a choice can
  stay folded away, short fixed lists and data-driven ones alike, so every choice in
  both apps looks the same. `.placeholder(...)` names a current value that matches no
  option ("Custom area"). (From mid-November 2026 to the 15th it was bare text with no
  box; beside the boxed buttons and fields of a toolbar that read as a stray label.)
- **Radio buttons** when every option should be visible at once: `radio_group`, or a
  list of rows led by `radio_mark` (the mode picker, the theme cards).
- `segmented_toggles` only for several independent on/off choices shown as a strip
  (the days of a week).
- No single-choice segmented controls.

**Times of day** use `TimeField`: hour and minute segments that ↑/↓ or the wheel step
(minutes in fives), that digits type into, and that can't hold an invalid time. Every
change is emitted at once.

`Button` variants: `Primary` (carmine fill — one per surface), `Secondary`
(bordered), `Quiet` (transparent, muted → text on hover), `Destructive` (coral
outline). Sizes: `Compact` (32px), `Normal` (36px).

`Select` options take an optional description, shown under the label in the open
menu and never in the trigger: the trigger names the current choice, it doesn't
re-explain it.

Not a component, but worth knowing: the config app's **task feedback**
(`config-gpui/src/store.rs`, drawn by `shell.rs`) is the single transient status
message the app is showing, and the queue behind it. Only the highest-priority
message is drawn (error > warning > progress), and success dismisses rather than
showing anything, because a successful outcome is already visible in the UI.

---

## Quick checklist for a UI change

- [ ] New colors go through tokens (`shared-gpui/src/theme.rs`) — no raw hex in
      components.
- [ ] Only **one** carmine-fill primary action per surface.
- [ ] Destructive action is **coral, outline/text, never filled**.
- [ ] Selected/active state is a **raised, filled row**, white text — no carmine fill,
      no side edge.
- [ ] Readout text (status/count/size/timestamp) is `ui::readout` (Inter, tabular
      figures); shortcuts are keycaps; mono only for paths and logs.
- [ ] Choices use `Select`, or radio buttons when every option should show — no
      single-choice segmented controls.
- [ ] Hover/selection on a raised surface is lighter (`SURFACE_HIGHLIGHT`), never darker.
- [ ] No all-caps, no letterspacing, no glow, no pills, no soft drop shadows on
      ordinary surfaces.
- [ ] Radii stay 2–3px.
- [ ] Success path is silent; no green anywhere.
- [ ] Overlays/dialogs/empty states reuse the spawned-window motif rather than a new
      hero style.
