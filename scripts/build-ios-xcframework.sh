#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
HEADERS_DIR="$ROOT/crates/muzak-ios-ffi/include"
OUT_DIR="$ROOT/ios/Frameworks"
OUT_XCFRAMEWORK="$OUT_DIR/MuzakCore.xcframework"

BUILD_SIM=false
BUILD_DEVICE=false
PROFILE="release"

usage() {
  cat <<'EOF'
Usage: scripts/build-ios-xcframework.sh [options]

Targets (default: --all):
  --sim        Build only for iOS Simulator (aarch64-apple-ios-sim)
  --device     Build only for iOS Device (aarch64-apple-ios)
  --all        Build for both iOS Device and iOS Simulator

Profile (default: release):
  --debug      Build using the Cargo debug profile instead of --release
  -h, --help   Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --sim)
      BUILD_SIM=true
      shift
      ;;
    --device)
      BUILD_DEVICE=true
      shift
      ;;
    --all)
      BUILD_SIM=true
      BUILD_DEVICE=true
      shift
      ;;
    --debug)
      PROFILE="debug"
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [ "$BUILD_SIM" = false ] && [ "$BUILD_DEVICE" = false ]; then
  BUILD_SIM=true
  BUILD_DEVICE=true
fi

TARGETS=()
if [ "$BUILD_DEVICE" = true ]; then
  TARGETS+=("aarch64-apple-ios")
fi
if [ "$BUILD_SIM" = true ]; then
  TARGETS+=("aarch64-apple-ios-sim")
fi

if ! command -v cargo >/dev/null 2>&1; then
  echo "Error: cargo not found in PATH." >&2
  exit 1
fi

if ! command -v rustup >/dev/null 2>&1; then
  echo "Error: rustup not found in PATH." >&2
  exit 1
fi

if ! command -v xcodebuild >/dev/null 2>&1; then
  echo "Error: xcodebuild not found in PATH. Install Xcode Command Line Tools / Xcode." >&2
  exit 1
fi

INSTALLED_TARGETS="$(rustup target list --installed)"
MISSING_TARGETS=()
for target in "${TARGETS[@]}"; do
  if ! printf '%s\n' "$INSTALLED_TARGETS" | grep -Fxq "$target"; then
    MISSING_TARGETS+=("$target")
  fi
done

if [ "${#MISSING_TARGETS[@]}" -gt 0 ]; then
  echo "Error: missing required Rust target(s): ${MISSING_TARGETS[*]}" >&2
  echo "Install them with:" >&2
  echo "  rustup target add ${MISSING_TARGETS[*]}" >&2
  exit 1
fi

CARGO_FLAGS=()
if [ "$PROFILE" = "release" ]; then
  CARGO_FLAGS+=(--release)
fi

export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-17.0}"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"

cd "$ROOT"

XCFRAMEWORK_ARGS=()
for target in "${TARGETS[@]}"; do
  echo "==> Building muzak-ios-ffi for $target ($PROFILE, iOS >= $IPHONEOS_DEPLOYMENT_TARGET)..."
  cargo build -p muzak-ios-ffi --target "$target" ${CARGO_FLAGS[@]+"${CARGO_FLAGS[@]}"}
  LIB_PATH="$TARGET_DIR/$target/$PROFILE/libmuzak_ios_ffi.a"
  if [ ! -f "$LIB_PATH" ]; then
    echo "Error: expected static library not found at $LIB_PATH" >&2
    exit 1
  fi
  XCFRAMEWORK_ARGS+=(-library "$LIB_PATH" -headers "$HEADERS_DIR")
done

mkdir -p "$OUT_DIR"
TMP_DIR="$(mktemp -d "$OUT_DIR/.MuzakCore.xcframework.tmp.XXXXXX")"
BACKUP_DIR=""
cleanup() {
  if [ -n "${TMP_DIR:-}" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
  if [ -n "${BACKUP_DIR:-}" ] && [ -d "$BACKUP_DIR" ]; then
    rm -rf "$BACKUP_DIR"
  fi
}
trap cleanup EXIT

TMP_XCFRAMEWORK="$TMP_DIR/MuzakCore.xcframework"
echo "==> Creating $OUT_XCFRAMEWORK..."
xcodebuild -create-xcframework \
  "${XCFRAMEWORK_ARGS[@]}" \
  -output "$TMP_XCFRAMEWORK"

if [ -e "$OUT_XCFRAMEWORK" ]; then
  BACKUP_DIR="$TMP_DIR/MuzakCore.xcframework.old"
  mv "$OUT_XCFRAMEWORK" "$BACKUP_DIR"
fi
if ! mv "$TMP_XCFRAMEWORK" "$OUT_XCFRAMEWORK"; then
  if [ -n "$BACKUP_DIR" ] && [ -d "$BACKUP_DIR" ]; then
    mv "$BACKUP_DIR" "$OUT_XCFRAMEWORK"
  fi
  exit 1
fi

echo "==> Successfully built $OUT_XCFRAMEWORK"
