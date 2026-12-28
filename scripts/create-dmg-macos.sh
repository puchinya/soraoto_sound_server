#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="SoraotoSoundServer.app"
OUTPUT_DIR="${OUTPUT_DIR:-$ROOT_DIR/target/release}"
APP_DIR="${APP_DIR:-$OUTPUT_DIR/$APP_NAME}"
DMG_PATH="${DMG_PATH:-$OUTPUT_DIR/SoraotoSoundServer-macos.dmg}"
VOLUME_NAME="${VOLUME_NAME:-SoraotoSoundServer}"
SIGNING_IDENTITY="${SIGNING_IDENTITY:--}"
ICON_ICNS="${ICON_ICNS:-$APP_DIR/Contents/Resources/AppIcon.icns}"

if [[ ! -d "$APP_DIR" ]]; then
    echo "error: missing app bundle: $APP_DIR" >&2
    exit 1
fi

STAGING_DIR="$(mktemp -d "${TMPDIR:-/tmp}/soraoto-dmg-staging.XXXXXX")"
cleanup() {
    rm -rf "$STAGING_DIR"
}
trap cleanup EXIT

echo "Staging $APP_NAME for DMG..."
ditto "$APP_DIR" "$STAGING_DIR/$APP_NAME"
ln -s /Applications "$STAGING_DIR/Applications"

if [[ -f "$ICON_ICNS" ]]; then
    cp "$ICON_ICNS" "$STAGING_DIR/.VolumeIcon.icns"
    if command -v SetFile >/dev/null 2>&1; then
        SetFile -a V "$STAGING_DIR/.VolumeIcon.icns" || true
        SetFile -a C "$STAGING_DIR" || true
    fi
fi

mkdir -p "$(dirname "$DMG_PATH")"
rm -f "$DMG_PATH"

echo "Creating compressed DMG: $DMG_PATH..."
hdiutil create \
    -volname "$VOLUME_NAME" \
    -srcfolder "$STAGING_DIR" \
    -fs HFS+ \
    -ov \
    -format UDZO \
    -imagekey zlib-level=9 \
    "$DMG_PATH"

SIGN_ARGS=(--force --sign "$SIGNING_IDENTITY")
if [[ "$SIGNING_IDENTITY" != "-" ]]; then
    echo "Signing DMG with Developer ID identity: $SIGNING_IDENTITY"
    SIGN_ARGS+=(--timestamp)
else
    echo "Ad-hoc signing DMG (set SIGNING_IDENTITY for Developer ID signing)..."
fi

codesign "${SIGN_ARGS[@]}" "$DMG_PATH"
echo "Verifying DMG signature..."
codesign --verify --verbose=2 "$DMG_PATH"

echo "Done: $DMG_PATH"
