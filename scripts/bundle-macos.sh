#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="SoraotoSoundServer.app"
BUNDLE_ID="io.github.puchinya.soraoto-sound-server"
OUTPUT_DIR="${OUTPUT_DIR:-$ROOT_DIR/target/release}"
APP_DIR="$OUTPUT_DIR/$APP_NAME"
SIGNING_IDENTITY="${SIGNING_IDENTITY:--}"
ENTITLEMENTS="$ROOT_DIR/packaging/macos/entitlements.plist"
HOST_ENTITLEMENTS="$ROOT_DIR/packaging/macos/entitlements-plugin-host.plist"
ICON_ICNS="$ROOT_DIR/crates/tray/assets/AppIcon.icns"
ICON_PNG="$ROOT_DIR/crates/tray/assets/soraoto-icon-512.png"

VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT_DIR/Cargo.toml" | head -n 1)"
VERSION="${VERSION:-0.2.5}"

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
    echo "Building release binaries..."
    cargo build --release --locked --manifest-path "$ROOT_DIR/Cargo.toml" \
        -p tray --bin soraoto-sound-server-tray \
        -p voicevox --bin soraoto-voicevox \
        -p au --bin soraoto-au \
        -p soraoto-vst3 --bin soraoto-vst3
fi

TRAY_BIN="$ROOT_DIR/target/release/soraoto-sound-server-tray"
VOICEVOX_BIN="$ROOT_DIR/target/release/soraoto-voicevox"
AU_BIN="$ROOT_DIR/target/release/soraoto-au"
VST3_BIN="$ROOT_DIR/target/release/soraoto-vst3"

if [[ ! -x "$TRAY_BIN" ]]; then
    echo "error: missing binary: $TRAY_BIN" >&2
    exit 1
fi
if [[ ! -x "$VOICEVOX_BIN" ]]; then
    echo "error: missing binary: $VOICEVOX_BIN" >&2
    exit 1
fi
if [[ ! -x "$AU_BIN" ]]; then
    echo "error: missing binary: $AU_BIN" >&2
    exit 1
fi
if [[ ! -x "$VST3_BIN" ]]; then
    echo "error: missing binary: $VST3_BIN" >&2
    exit 1
fi

echo "Assembling $APP_DIR (v$VERSION)..."
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$TRAY_BIN" "$APP_DIR/Contents/MacOS/SoraotoSoundServer"
cp "$VOICEVOX_BIN" "$APP_DIR/Contents/MacOS/soraoto-voicevox"
cp "$AU_BIN" "$APP_DIR/Contents/MacOS/soraoto-au"
cp "$VST3_BIN" "$APP_DIR/Contents/MacOS/soraoto-vst3"
chmod +x "$APP_DIR/Contents/MacOS/SoraotoSoundServer" "$APP_DIR/Contents/MacOS/soraoto-voicevox" "$APP_DIR/Contents/MacOS/soraoto-au" "$APP_DIR/Contents/MacOS/soraoto-vst3"

cp "$ROOT_DIR/LICENSE" "$ROOT_DIR/THIRD_PARTY_LICENSES.txt" "$APP_DIR/Contents/Resources/"

if [[ -f "$ICON_ICNS" ]]; then
    cp "$ICON_ICNS" "$APP_DIR/Contents/Resources/AppIcon.icns"
elif [[ -f "$ICON_PNG" ]] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
    ICONSET_TMP="$OUTPUT_DIR/.appicon-tmp"
    ICONSET_DIR="$ICONSET_TMP/AppIcon.iconset"
    rm -rf "$ICONSET_TMP"
    mkdir -p "$ICONSET_DIR"
    for spec in \
        "16 icon_16x16.png" \
        "32 icon_16x16@2x.png" \
        "32 icon_32x32.png" \
        "64 icon_32x32@2x.png" \
        "128 icon_128x128.png" \
        "256 icon_128x128@2x.png" \
        "256 icon_256x256.png" \
        "512 icon_256x256@2x.png" \
        "512 icon_512x512.png" \
        "1024 icon_512x512@2x.png"; do
        size="${spec%% *}"
        name="${spec#* }"
        sips -s format png -z "$size" "$size" "$ICON_PNG" --out "$ICONSET_DIR/$name" >/dev/null
    done
    iconutil -c icns "$ICONSET_DIR" -o "$APP_DIR/Contents/Resources/AppIcon.icns"
    rm -rf "$ICONSET_TMP"
fi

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
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleLocalizations</key>
    <array>
        <string>ja</string>
        <string>en</string>
    </array>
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
    <key>NSLocalNetworkUsageDescription</key>
    <string>他のデバイスと直接接続するために使用します。許可しないと、同じネットワークのデバイスとも中継が必要になることがあります。</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

# The system shows this text itself, so it cannot come from crates/tray/strings.
mkdir -p "$APP_DIR/Contents/Resources/ja.lproj" "$APP_DIR/Contents/Resources/en.lproj"
cat > "$APP_DIR/Contents/Resources/ja.lproj/InfoPlist.strings" <<'EOF2'
"NSLocalNetworkUsageDescription" = "他のデバイスと直接接続するために使用します。許可しないと、同じネットワークのデバイスとも中継が必要になることがあります。";
EOF2
cat > "$APP_DIR/Contents/Resources/en.lproj/InfoPlist.strings" <<'EOF2'
"NSLocalNetworkUsageDescription" = "Used to connect directly to other devices. Without it, even devices in the same network may need the relay.";
EOF2

# Strip any extended attributes (e.g. Finder info / quarantine) before signing.
xattr -cr "$APP_DIR"

SIGN_ARGS=(--force --sign "$SIGNING_IDENTITY")
HOST_SIGN_ARGS=(--force --sign "$SIGNING_IDENTITY")
if [[ "$SIGNING_IDENTITY" != "-" ]]; then
    echo "Signing with Developer ID identity: $SIGNING_IDENTITY"
    SIGN_ARGS+=(--options runtime --timestamp --entitlements "$ENTITLEMENTS")
    HOST_SIGN_ARGS+=(--options runtime --timestamp --entitlements "$HOST_ENTITLEMENTS")
else
    echo "Ad-hoc signing (set SIGNING_IDENTITY for Developer ID signing)..."
    SIGN_ARGS+=(--entitlements "$ENTITLEMENTS")
    HOST_SIGN_ARGS+=(--entitlements "$HOST_ENTITLEMENTS")
fi

# Sign nested executables first, then main executable, then the bundle itself.
codesign "${SIGN_ARGS[@]}" "$APP_DIR/Contents/MacOS/soraoto-voicevox"
codesign "${HOST_SIGN_ARGS[@]}" "$APP_DIR/Contents/MacOS/soraoto-au"
codesign "${HOST_SIGN_ARGS[@]}" "$APP_DIR/Contents/MacOS/soraoto-vst3"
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

if [[ -n "${DMG_PATH:-}" ]]; then
    APP_DIR="$APP_DIR" DMG_PATH="$DMG_PATH" SIGNING_IDENTITY="$SIGNING_IDENTITY" \
        bash "$ROOT_DIR/scripts/create-dmg-macos.sh"
fi

echo "Done: $APP_DIR"
