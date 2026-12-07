#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_PATH=""

usage() {
  cat <<'EOF'
Usage: scripts/build-dmg.sh [--bin <path>]

Options:
  --bin <path>   Explicit path to built youtube-rune binary
  -h, --help     Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --bin)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "--bin requires a path argument." >&2
        exit 1
      fi
      BIN_PATH="$2"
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

if [ -n "$BIN_PATH" ]; then
  if [ ! -x "$BIN_PATH" ]; then
    echo "Specified binary is not executable: $BIN_PATH" >&2
    exit 1
  fi
else
  BIN_PATH="$ROOT/target/release/youtube-rune"
  if [ ! -x "$BIN_PATH" ]; then
    (cd "$ROOT" && cargo build --release)
  fi
  if [ ! -x "$BIN_PATH" ]; then
    echo "Release binary missing after build: $BIN_PATH" >&2
    exit 1
  fi
fi

STAGING="$(mktemp -d "${TMPDIR:-/tmp}/muzak-dmg.XXXXXX")"
cleanup() {
  rm -rf "$STAGING"
}
trap cleanup EXIT

"$ROOT/scripts/bundle-macos.sh" --prod "$STAGING" --bin "$BIN_PATH"
ln -s /Applications "$STAGING/Applications"

mkdir -p "$ROOT/dist"
DMG_PATH="$ROOT/dist/Muzak-arm64.dmg"

hdiutil create -volname "Muzak" -srcfolder "$STAGING" -ov -format UDZO "$DMG_PATH"
hdiutil verify "$DMG_PATH"

DMG_SIZE="$(du -h "$DMG_PATH" | awk '{print $1}')"
echo "DMG ready: $DMG_PATH ($DMG_SIZE)"
