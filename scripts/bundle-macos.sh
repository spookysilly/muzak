#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

MODE="prod"
MODE_SET=false
OUTPUT_DIR=""
BIN_PATH=""
EXPLICIT_BIN=false

usage() {
  cat <<'EOF'
Usage: scripts/bundle-macos.sh [options]

Modes (default: --prod into ./dist):
  --dev [bin_path]      Build "$HOME/Applications/Muzak Dev.app"
  --prod [output_dir]   Build "<output_dir>/Muzak.app" (default: ./dist)
  --install-prod        Build "$HOME/Applications/Muzak.app"

Options:
  --bin <path>          Explicit path to built youtube-rune binary
  -h, --help            Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --dev)
      if [ "$MODE_SET" = true ] && [ "$MODE" != "dev" ]; then
        echo "Cannot combine --dev with --prod or --install-prod." >&2
        exit 1
      fi
      MODE="dev"
      MODE_SET=true
      if [ "$#" -ge 2 ] && [[ "$2" != -* ]]; then
        BIN_PATH="$2"
        EXPLICIT_BIN=true
        shift 2
      else
        shift
      fi
      ;;
    --prod)
      if [ "$MODE_SET" = true ] && [ "$MODE" = "dev" ]; then
        echo "Cannot combine --prod with --dev." >&2
        exit 1
      fi
      MODE="prod"
      MODE_SET=true
      if [ "$#" -ge 2 ] && [[ "$2" != -* ]]; then
        OUTPUT_DIR="$2"
        shift 2
      else
        shift
      fi
      ;;
    --install-prod)
      if [ "$MODE_SET" = true ] && [ "$MODE" = "dev" ]; then
        echo "Cannot combine --install-prod with --dev." >&2
        exit 1
      fi
      MODE="prod"
      MODE_SET=true
      OUTPUT_DIR="$HOME/Applications"
      shift
      ;;
    --bin)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "--bin requires a path argument." >&2
        exit 1
      fi
      BIN_PATH="$2"
      EXPLICIT_BIN=true
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [ "$MODE" = "dev" ]; then
  APP_NAME="Muzak Dev"
  BUNDLE_ID="open.muzak.dev"
  EXECUTABLE="muzak-dev"
  ICON_NAME="AppIconDev"
  ICON_PNG="$ROOT/assets/AppIconDev-1024.png"
  OUTPUT_DIR="$HOME/Applications"
else
  APP_NAME="Muzak"
  BUNDLE_ID="open.muzak"
  EXECUTABLE="muzak"
  ICON_NAME="AppIcon"
  ICON_PNG="$ROOT/assets/AppIcon-1024.png"
  OUTPUT_DIR="${OUTPUT_DIR:-$ROOT/dist}"
fi
ICNS_OUT="$ROOT/target/${ICON_NAME}.icns"

if [ "$EXPLICIT_BIN" = true ]; then
  if [ ! -x "$BIN_PATH" ]; then
    echo "Specified binary is not executable: $BIN_PATH" >&2
    exit 1
  fi
else
  RELEASE_BIN="$ROOT/target/release/youtube-rune"
  DEBUG_BIN="$ROOT/target/debug/youtube-rune"
  if [ "$MODE" = "dev" ]; then
    if [ -x "$RELEASE_BIN" ] && [ -x "$DEBUG_BIN" ]; then
      if [ "$DEBUG_BIN" -nt "$RELEASE_BIN" ]; then
        BIN_PATH="$DEBUG_BIN"
      else
        BIN_PATH="$RELEASE_BIN"
      fi
    elif [ -x "$DEBUG_BIN" ]; then
      BIN_PATH="$DEBUG_BIN"
    elif [ -x "$RELEASE_BIN" ]; then
      BIN_PATH="$RELEASE_BIN"
    else
      echo "No built youtube-rune binary found. Run cargo build first." >&2
      exit 1
    fi
  else
    BIN_PATH="$RELEASE_BIN"
    if [ ! -x "$BIN_PATH" ]; then
      BIN_PATH="$DEBUG_BIN"
    fi
    if [ ! -x "$BIN_PATH" ]; then
      echo "No built youtube-rune binary found. Run cargo build first." >&2
      exit 1
    fi
  fi
fi

if [ ! -f "$ICON_PNG" ]; then
  if [ "$MODE" = "dev" ]; then
    swift "$ROOT/scripts/gen_icon.swift" --dev "$ICON_PNG"
  else
    swift "$ROOT/scripts/gen_icon.swift" "$ICON_PNG"
  fi
fi

ICONSET_DIR="$ROOT/target/AppIcon-${ICON_NAME}.iconset"
cleanup() {
  rm -rf "$ICONSET_DIR"
}
trap cleanup EXIT

rm -rf "$ICONSET_DIR"
mkdir -p "$ICONSET_DIR"
for sz in 16 32 128 256 512; do
  sips -z "$sz" "$sz" "$ICON_PNG" --out "$ICONSET_DIR/icon_${sz}x${sz}.png" >/dev/null
  dbl=$((sz * 2))
  sips -z "$dbl" "$dbl" "$ICON_PNG" --out "$ICONSET_DIR/icon_${sz}x${sz}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET_DIR" -o "$ICNS_OUT"
rm -rf "$ICONSET_DIR"

mkdir -p "$OUTPUT_DIR"
APP_DIR="${OUTPUT_DIR}/${APP_NAME}.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/${EXECUTABLE}"
chmod +x "$APP_DIR/Contents/MacOS/${EXECUTABLE}"
cp "$ICNS_OUT" "$APP_DIR/Contents/Resources/${ICON_NAME}.icns"

cat <<PLIST > "$APP_DIR/Contents/Info.plist"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>${APP_NAME}</string>
  <key>CFBundleDisplayName</key>
  <string>${APP_NAME}</string>
  <key>CFBundleIdentifier</key>
  <string>${BUNDLE_ID}</string>
  <key>CFBundleVersion</key>
  <string>0.1.0</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleExecutable</key>
  <string>${EXECUTABLE}</string>
  <key>CFBundleIconFile</key>
  <string>${ICON_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
</dict>
</plist>
PLIST

codesign --force --deep --sign - "$APP_DIR" >/dev/null 2>&1 || true
touch "$APP_DIR"
echo "Bundled: $APP_DIR"
