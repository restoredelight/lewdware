# System Error (pack) + Infection (mode)

A SFW "computer virus" theme: retro error boxes, crash screens, glitch art, pixel-art viruses and
synthesized error sounds. All media is drawn or synthesized by `generate.py`, so nothing is copied
from a real operating system.

| Path | What it is |
| --- | --- |
| `generate.py` | Draws/synthesizes everything into `media/<tag>/` (PIL, ffmpeg, sox). Needs `assets/fonts/W95FA.otf` from the repo. |
| `build-pack.sh` | Builds `build/system-error.lwpack` from `media/` with `lw pack`, one tag per folder. |
| `mode/` | The Infection mode (`lw mode build` → `mode/build/Infection.lwmode`). |

```bash
python3 generate.py && ./build-pack.sh
cd mode && cargo run -p lw -- mode build
```

## The mode

It opens as a fake "FreeScreensaver 2000" installer. Then an infection level climbs from 0 to 1
over the chosen time, and with it how often things happen and what can happen:

- error boxes from the start (`src/messages.lua`), whose buttons do things: multiply, dodge the
  mouse, ask "are you sure?" forever, reopen elsewhere;
- progress bars (deleting your homework, downloading more RAM) that can't really be cancelled;
- pixel-art viruses wandering the screen (late on, clicking one splits it in two);
- a fake antivirus: type its code and it closes a batch of windows;
- glitch flashes, trails of the same error box, short videos;
- the wallpaper changes at 40% and 75%, a hum creeps in at 30%, a shutdown countdown near the end;
- at 100%, a full-screen crash screen. Click it to exit (or start over, or skip the crash: the
  "When the infection is complete" option).

"Most windows at once" caps it, and the stop shortcut ends it at any time as usual.

It looks media up by this pack's file names and tags, so it's meant to run with it. To ship them
together, add `mode/build/Infection.lwmode` to the pack in the pack editor (Modes).
