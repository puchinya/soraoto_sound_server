#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="SoraotoSoundServer.app"
BUNDLE_ID="io.github.puchinya.soraoto-sound-server"
OUTPUT_DIR="${OUTPUT_DIR:-$ROOT_DIR/target/release}"
APP_DIR="$OUTPUT_DIR/$APP_NAME"
SIGNING_IDENTITY="${SIGNING_IDENTITY:--}"
ENTITLEMENTS="$ROOT_DIR/packaging/macos/entitlements.plist"

VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT_DIR/Cargo.toml" | head -n 1)"
VERSION="${VERSION:-0.1.0}"

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
    echo "Building release binaries..."
    cargo build --release --locked --manifest-path "$ROOT_DIR/Cargo.toml" \
        -p tray --bin soraoto-sound-server-tray \
        -p voicevox --bin soraoto-voicevox
fi

TRAY_BIN="$ROOT_DIR/target/release/soraoto-sound-server-tray"
VOICEVOX_BIN="$ROOT_DIR/target/release/soraoto-voicevox"

if [[ ! -x "$TRAY_BIN" ]]; then
    echo "error: missing binary: $TRAY_BIN" >&2
    exit 1
fi
if [[ ! -x "$VOICEVOX_BIN" ]]; then
    echo "error: missing binary: $VOICEVOX_BIN" >&2
    exit 1
fi

echo "Assembling $APP_DIR (v$VERSION)..."
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$TRAY_BIN" "$APP_DIR/Contents/MacOS/SoraotoSoundServer"
cp "$VOICEVOX_BIN" "$APP_DIR/Contents/MacOS/soraoto-voicevox"
chmod +x "$APP_DIR/Contents/MacOS/SoraotoSoundServer" "$APP_DIR/Contents/MacOS/soraoto-voicevox"

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>ja</string>
    <key>CFBundleDisplayName</key>
    <string>SoraotoSoundServer</string>
    <key>CFBundleExecutable</key>
    <string>SoraotoSoundServer</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>SoraotoSoundServer</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

# Strip any extended attributes (e.g. Finder info / quarantine) before signing.
xattr -cr "$APP_DIR"

SIGN_ARGS=(--force --sign "$SIGNING_IDENTITY")
if [[ "$SIGNING_IDENTITY" != "-" ]]; then
    echo "Signing with Developer ID identity: $SIGNING_IDENTITY"
    SIGN_ARGS+=(--options runtime --timestamp --entitlements "$ENTITLEMENTS")
else
    echo "Ad-hoc signing (set SIGNING_IDENTITY for Developer ID signing)..."
    SIGN_ARGS+=(--entitlements "$ENTITLEMENTS")
fi

# Sign nested executable first, then main executable, then the bundle itself.
codesign "${SIGN_ARGS[@]}" "$APP_DIR/Contents/MacOS/soraoto-voicevox"
codesign "${SIGN_ARGS[@]}" "$APP_DIR/Contents/MacOS/SoraotoSoundServer"
codesign "${SIGN_ARGS[@]}" "$APP_DIR"

echo "Verifying code signature..."
codesign --verify --deep --strict --verbose=2 "$APP_DIR"

if [[ -n "${ARCHIVE_PATH:-}" ]]; then
    mkdir -p "$(dirname "$ARCHIVE_PATH")"
    rm -f "$ARCHIVE_PATH"
    ditto -c -k --sequesterRsrc --keepParent "$APP_DIR" "$ARCHIVE_PATH"
    echo "Created archive: $ARCHIVE_PATH"
fi

echo "Done: $APP_DIR"
