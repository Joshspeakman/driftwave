#!/bin/bash
# Builds Driftwave.app (or "Driftwave Nightly.app" with --nightly) from rust/app into
# ~/ProjectBuilds/shortwave-macos/app, ad-hoc signed. The bundle gives macOS what a bare binary lacks:
# a bundle identifier (notifications), an icon, and a name in the Dock and menu bar.
# Usage: scripts/package-mac.sh [--nightly] [--debug]
set -euo pipefail
cd "$(dirname "$0")/.."
REPO=$(pwd)

NIGHTLY=0; PROFILE=release
for a in "$@"; do
  case "$a" in
    --nightly) NIGHTLY=1 ;;
    --debug) PROFILE=dev ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done
if [ $NIGHTLY = 1 ]; then NAME="Driftwave Nightly"; BUNDLE_ID="io.github.joshspeakman.Driftwave.Nightly"
else NAME="Driftwave"; BUNDLE_ID="io.github.joshspeakman.Driftwave"; fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/ProjectBuilds/shortwave-macos/rust-target}"
CARGO=$(command -v cargo || echo "$HOME/.cargo/bin/cargo")
(cd rust && "$CARGO" build --profile "$PROFILE" -p driftwave-app)
BIN="$CARGO_TARGET_DIR/$([ "$PROFILE" = dev ] && echo debug || echo release)/driftwave"

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' rust/Cargo.toml | head -1); VERSION=${VERSION:-1.0.0}
BUILD_NO=$(git rev-list --count HEAD 2>/dev/null || echo 1)
COMMIT=$(git rev-parse --short HEAD 2>/dev/null || echo dev)
BRANCH=$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo "")

OUT="$HOME/ProjectBuilds/shortwave-macos/app"
APP="$OUT/$NAME.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/Driftwave"

# The built-in themes and their art (photos, drops), found by rust/app/src/resources.rs in Contents/Resources.
# Fonts are built into the program.
cp -R themes "$APP/Contents/Resources/themes"
cp -R assets/theme-art "$APP/Contents/Resources/theme-art"

# Icon: the approved icon's .icns, every size macOS asks for (16 to 1024 px).
cp assets/icons/driftwave.icns "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleExecutable</key><string>Driftwave</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$BUILD_NO</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.music</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticTermination</key><false/>
  <key>NSDownloadsFolderUsageDescription</key><string>Driftwave plays the songs you keep in your Downloads folder.</string>
  <key>NSDocumentsFolderUsageDescription</key><string>Driftwave plays the songs you keep in your Documents folder.</string>
  <key>NSDesktopFolderUsageDescription</key><string>Driftwave plays the songs you keep on your Desktop.</string>
  <key>NSRemovableVolumesUsageDescription</key><string>Driftwave plays the songs you keep on this drive.</string>
  <key>NSNetworkVolumesUsageDescription</key><string>Driftwave plays the songs you keep on this network drive.</string>
  <key>NSHumanReadableCopyright</key><string>Internet radio. Station data: radio-browser.info. Made with Slint.</string>
  <key>DriftwaveCommit</key><string>$COMMIT</string>
  <key>DriftwaveBranch</key><string>$BRANCH</string>
</dict>
</plist>
PLIST

codesign --force --sign - --timestamp=none "$APP"
echo "$APP"
