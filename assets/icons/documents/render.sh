#!/usr/bin/env bash
# Renders the .lwpack and .lwmode document icons (pack.svg, mode.svg) to the files the installers
# ship: hicolor PNGs for Linux, an .ico for Windows, and the PNG set macOS's iconutil takes
# (deploy/macos/bundle.sh makes the .icns from it there). Needs inkscape and ImageMagick.
set -euo pipefail
cd "$(dirname "$0")"
for kind in pack mode; do
  for size in 16 24 32 48 64 128 256 512; do
    inkscape "$kind.svg" --export-type=png --export-filename="$kind-$size.png" \
      --export-width=$size --export-height=$size >/dev/null 2>&1
  done
  magick "$kind-16.png" "$kind-24.png" "$kind-32.png" "$kind-48.png" "$kind-64.png" \
    "$kind-128.png" "$kind-256.png" "$kind.ico"
done
