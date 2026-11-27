#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "Building lanbeam (release)..."
cargo build --release

APP_DIR="$ROOT_DIR/dist/LanBeam.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$ROOT_DIR/target/release/lanbeam" "$APP_DIR/Contents/MacOS/lanbeam"
cp "$ROOT_DIR/packaging/Info.plist" "$APP_DIR/Contents/Info.plist"
cp "$ROOT_DIR/assets/lanbeam.icns" "$APP_DIR/Contents/Resources/lanbeam.icns"

echo "Ad-hoc signing LanBeam.app..."
codesign --force --deep --sign - "$APP_DIR"

ARCH="$(uname -m)"
ZIP_PATH="$ROOT_DIR/dist/lanbeam-macos-${ARCH}.app.zip"
rm -f "$ZIP_PATH"
ditto -c -k --sequesterRsrc --keepParent "$APP_DIR" "$ZIP_PATH"

echo "Created: $APP_DIR"
echo "Archive: $ZIP_PATH"
