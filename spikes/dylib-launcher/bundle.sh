#!/bin/bash
# Builds the spike and assembles two ad-hoc signed apps that share one dylib:
#
#   <dest>/Lewdware Spike.app              launcher "lewdware" + Frameworks/liblewdware_core.dylib
#   <dest>/Lewdware Spike Pack Editor.app  launcher "lewdware-pack-editor" only; loads the other's dylib
#
# usage: spikes/dylib-launcher/bundle.sh [dest]   (from the repo root, on macOS; default ~/Applications)
set -euo pipefail

DEST=${1:-$HOME/Applications}
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)

cargo build --release --manifest-path "$HERE/Cargo.toml"
OUT="$HERE/target/release"

plist() { # bundle id, name, executable
  cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$1</string>
  <key>CFBundleName</key><string>$2</string>
  <key>CFBundleDisplayName</key><string>$2</string>
  <key>CFBundleExecutable</key><string>$3</string>
  <key>CFBundleIconFile</key><string>icon.icns</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleShortVersionString</key><string>0.0.0</string>
  <key>CFBundleVersion</key><string>0.0.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
}

MAIN="$DEST/Lewdware Spike.app"
EDITOR="$DEST/Lewdware Spike Pack Editor.app"
rm -rf "$MAIN" "$EDITOR"
mkdir -p "$MAIN/Contents/MacOS" "$MAIN/Contents/Frameworks" "$MAIN/Contents/Resources" \
  "$EDITOR/Contents/MacOS" "$EDITOR/Contents/Resources"

cp "$OUT/launcher" "$MAIN/Contents/MacOS/lewdware"
cp "$OUT/liblewdware_core.dylib" "$MAIN/Contents/Frameworks/"
cp "$ROOT/assets/icons/icon.icns" "$MAIN/Contents/Resources/icon.icns"
plist com.lewdware.spike "Lewdware Spike" lewdware > "$MAIN/Contents/Info.plist"

cp "$OUT/launcher" "$EDITOR/Contents/MacOS/lewdware-pack-editor"
# The same icon upside down, so the two apps are told apart at a glance in the Dock.
ICONSET=$(mktemp -d)/icon.iconset
mkdir -p "$ICONSET"
for size in 128 256 512; do
  sips -z $size $size -r 180 "$ROOT/assets/icons/512x512.png" --out "$ICONSET/icon_${size}x${size}.png" > /dev/null
done
iconutil -c icns "$ICONSET" -o "$EDITOR/Contents/Resources/icon.icns"
plist com.lewdware.spike.pack-editor "Lewdware Spike Pack Editor" lewdware-pack-editor \
  > "$EDITOR/Contents/Info.plist"

# Inside out, as the real bundles are signed (deploy/macos/bundle.sh).
codesign --force --sign - "$MAIN/Contents/Frameworks/liblewdware_core.dylib"
codesign --force --sign - "$MAIN"
codesign --force --sign - "$EDITOR"
codesign --verify --deep --strict "$MAIN" "$EDITOR"

ls -l "$MAIN/Contents/MacOS" "$MAIN/Contents/Frameworks" "$EDITOR/Contents/MacOS"
echo "Built $MAIN and $EDITOR"
