#!/usr/bin/env bash
# Build build/system-error.lwpack from ./media (run generate.py first).
# LW defaults to the workspace's debug build of `lw`.
set -euo pipefail
cd "$(dirname "$0")"
LW=${LW:-../../target/debug/lw}
PACK=build/system-error.lwpack
mkdir -p build
rm -f "$PACK"
$LW pack new "$PACK" --title "System Error" --author restoredelight --name restoredelight.system-error
$LW pack set "$PACK" --version 0.1.0 \
  --description "A harmless, SFW computer 'virus': retro error boxes, crash screens, glitch art, pixel-art viruses and synthesized error sounds."
for tag in icons mascots screens wallpapers glitch video sfx ambience; do
  $LW pack add "$PACK" "media/$tag" --tag "$tag" >/dev/null
done
$LW pack icon "$PACK" media/mascots/virus.png
$LW pack compact "$PACK"
$LW pack info "$PACK"
