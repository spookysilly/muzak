#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

TARGET_MODE=""
TARGET_UDID=""
CONFIGURATION="Release"
DEBUG_FLAG=false
TEAM_ID=""
BUNDLE_ID="open.muzak.ios"
SKIP_RUST=false
SHOULD_LAUNCH=false

usage() {
  cat <<'EOF'
Usage: ./scripts/install-ios.sh (--sim [udid] | --device [udid]) [options]

Build MuzakCore.xcframework, generate ios/Muzak.xcodeproj, build the iOS app,
and install it onto an iOS Simulator or physical iPhone.

Targets (pick exactly one):
  --sim [udid]            Build and install onto the specified or booted iOS Simulator
  --device [udid]         Build signed arm64 app and install onto the specified or connected/paired iPhone

Options:
  --debug                 Build Debug configuration instead of Release (also passed to build-ios-xcframework.sh)
  --team <TEAM_ID>        Override Apple Development Team ID (otherwise uses MUZAK_IOS_TEAM_ID,
                          DEVELOPMENT_TEAM, or auto-detects from your Apple Development signing certificate)
  --bundle-id <BUNDLE_ID> Override bundle identifier (default: open.muzak.ios)
  --skip-rust             Skip rebuilding ios/Frameworks/MuzakCore.xcframework if already present
  --launch                Launch the app after installing (off by default)
  -h, --help              Show this help message

Examples:
  ./scripts/install-ios.sh --device
  ./scripts/install-ios.sh --device --bundle-id com.yourname.muzak.ios
  ./scripts/install-ios.sh --device 00008130-000A0C123456001E --team ABCDE12345 --launch
  ./scripts/install-ios.sh --sim
  ./scripts/install-ios.sh --sim --debug --skip-rust
EOF
}

err() {
  printf 'Error: %s\n' "$*" >&2
}

info() {
  printf '==> %s\n' "$*"
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --sim)
      if [ -n "$TARGET_MODE" ] && [ "$TARGET_MODE" != "sim" ]; then
        err "Cannot combine --sim with --device."
        exit 1
      fi
      TARGET_MODE="sim"
      if [ "$#" -ge 2 ] && [[ "$2" != -* ]]; then
        TARGET_UDID="$2"
        shift 2
      else
        shift
      fi
      ;;
    --device)
      if [ -n "$TARGET_MODE" ] && [ "$TARGET_MODE" != "device" ]; then
        err "Cannot combine --device with --sim."
        exit 1
      fi
      TARGET_MODE="device"
      if [ "$#" -ge 2 ] && [[ "$2" != -* ]]; then
        TARGET_UDID="$2"
        shift 2
      else
        shift
      fi
      ;;
    --debug)
      CONFIGURATION="Debug"
      DEBUG_FLAG=true
      shift
      ;;
    --team)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        err "--team requires a Team ID argument."
        exit 1
      fi
      TEAM_ID="$2"
      shift 2
      ;;
    --team=*)
      TEAM_ID="${1#*=}"
      if [ -z "$TEAM_ID" ]; then
        err "--team requires a Team ID argument."
        exit 1
      fi
      shift
      ;;
    --bundle-id)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        err "--bundle-id requires a bundle identifier argument."
        exit 1
      fi
      BUNDLE_ID="$2"
      shift 2
      ;;
    --bundle-id=*)
      BUNDLE_ID="${1#*=}"
      if [ -z "$BUNDLE_ID" ]; then
        err "--bundle-id requires a bundle identifier argument."
        exit 1
      fi
      shift
      ;;
    --skip-rust)
      SKIP_RUST=true
      shift
      ;;
    --launch)
      SHOULD_LAUNCH=true
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      err "Unknown argument: $1"
      usage >&2
      exit 1
      ;;
  esac
done

if [ -z "$TARGET_MODE" ]; then
  err "Specify a target: --sim [udid] or --device [udid]."
  usage >&2
  exit 1
fi

run_preflight_checks() {
  local missing=0
  local required_rust_target=""

  if [ "$TARGET_MODE" = "device" ]; then
    required_rust_target="aarch64-apple-ios"
  else
    required_rust_target="aarch64-apple-ios-sim"
  fi

  if ! command -v xcodebuild >/dev/null 2>&1; then
    err "xcodebuild not found. Install Xcode from the Mac App Store, then run:"
    printf '  sudo xcode-select -s /Applications/Xcode.app/Contents/Developer\n' >&2
    missing=1
  elif ! xcodebuild -version >/dev/null 2>&1; then
    err "Active developer directory is not full Xcode. Select Xcode with:"
    printf '  sudo xcode-select -s /Applications/Xcode.app/Contents/Developer\n' >&2
    missing=1
  fi

  if ! command -v xcodegen >/dev/null 2>&1; then
    err "xcodegen not found. Install it with:"
    printf '  brew install xcodegen\n' >&2
    missing=1
  fi

  if ! command -v python3 >/dev/null 2>&1; then
    err "python3 not found. Install Xcode Command Line Tools with:"
    printf '  xcode-select --install\n' >&2
    missing=1
  fi

  if [ "$SKIP_RUST" = false ]; then
    if ! command -v rustup >/dev/null 2>&1; then
      err "rustup not found. Install Rust via rustup with:"
      printf '  curl --proto '\''=https'\'' --tlsv1.2 -sSf https://sh.rustup.rs | sh\n' >&2
      missing=1
    else
      local installed_targets
      installed_targets="$(rustup target list --installed 2>/dev/null || true)"
      if [[ $'\n'"$installed_targets"$'\n' != *$'\n'"$required_rust_target"$'\n'* ]]; then
        err "Missing Rust target '${required_rust_target}'. Add it with:"
        printf '  rustup target add %s\n' "$required_rust_target" >&2
        missing=1
      fi
    fi

    if [ ! -x "$ROOT/scripts/build-ios-xcframework.sh" ]; then
      err "Missing executable Rust build script: $ROOT/scripts/build-ios-xcframework.sh"
      missing=1
    fi
  else
    local required_slice=""
    if [ "$TARGET_MODE" = "device" ]; then
      required_slice="ios-arm64"
    else
      required_slice="ios-arm64-simulator"
    fi

    if [ ! -d "$ROOT/ios/Frameworks/MuzakCore.xcframework" ]; then
      err "--skip-rust was set, but ios/Frameworks/MuzakCore.xcframework does not exist. Build it first with:"
      printf '  ./scripts/build-ios-xcframework.sh --%s%s\n' "$TARGET_MODE" "$( [ "$DEBUG_FLAG" = true ] && printf ' --debug' || true )" >&2
      missing=1
    elif [ ! -d "$ROOT/ios/Frameworks/MuzakCore.xcframework/${required_slice}" ]; then
      err "--skip-rust was set, but ios/Frameworks/MuzakCore.xcframework is missing required slice '${required_slice}'. Build it first with:"
      printf '  ./scripts/build-ios-xcframework.sh --%s%s\n' "$TARGET_MODE" "$( [ "$DEBUG_FLAG" = true ] && printf ' --debug' || true )" >&2
      missing=1
    fi
  fi

  if [ ! -f "$ROOT/ios/project.yml" ]; then
    err "Missing XcodeGen spec: $ROOT/ios/project.yml"
    missing=1
  fi

  if [ "$missing" -ne 0 ]; then
    exit 1
  fi
}

extract_team_id_from_identities() {
  local identities="$1"
  local pattern="$2"
  local line sha1 cert_name pem subject team_id

  while IFS= read -r line; do
    if [[ "$line" =~ ([0-9A-Fa-f]{40})[[:space:]]+\"(${pattern}[^\"]*)\" ]]; then
      sha1="$(printf '%s' "${BASH_REMATCH[1]}" | tr '[:lower:]' '[:upper:]')"
      cert_name="${BASH_REMATCH[2]}"

      pem="$(
        security find-certificate -a -Z -p -c "$cert_name" 2>/dev/null | awk -v target="$sha1" '
          /^SHA-1 hash:/ { found = (toupper($3) == target) }
          found && /^-----BEGIN CERTIFICATE-----/ { in_pem = 1 }
          in_pem { print }
          in_pem && /^-----END CERTIFICATE-----/ { exit }
        ' || true
      )"
      if [ -z "$pem" ]; then
        pem="$(security find-certificate -c "$cert_name" -p 2>/dev/null || true)"
      fi

      if [ -n "$pem" ]; then
        subject="$(printf '%s\n' "$pem" | openssl x509 -noout -subject 2>/dev/null || true)"
        team_id="$(
          printf '%s\n' "$subject" \
            | sed -nE 's/.*(^|[,\/][[:space:]]*)OU[[:space:]]*=[[:space:]]*([A-Z0-9]{10})([,\/[:space:]]|$).*/\2/p' \
            | awk 'NR == 1 { print }' || true
        )"
        if [ -n "$team_id" ]; then
          printf '%s\n' "$team_id"
          return 0
        fi
      fi
    fi
  done <<< "$identities"

  return 1
}

resolve_team_id() {
  if [ -n "$TEAM_ID" ]; then
    printf '%s\n' "$TEAM_ID"
    return 0
  fi

  if [ -n "${MUZAK_IOS_TEAM_ID:-}" ]; then
    printf '%s\n' "$MUZAK_IOS_TEAM_ID"
    return 0
  fi

  if [ -n "${DEVELOPMENT_TEAM:-}" ]; then
    printf '%s\n' "$DEVELOPMENT_TEAM"
    return 0
  fi

  local identities detected
  identities="$(security find-identity -v -p codesigning 2>/dev/null || true)"

  detected="$(extract_team_id_from_identities "$identities" "Apple Development" || true)"
  if [ -z "$detected" ]; then
    detected="$(extract_team_id_from_identities "$identities" "iPhone Developer" || true)"
  fi

  if [ -n "$detected" ]; then
    printf '%s\n' "$detected"
    return 0
  fi

  err "Could not auto-detect an Apple Development Team ID."
  cat >&2 <<'EOF'
  Fix one of:
    1. Open Xcode -> Settings -> Accounts, sign in with your Apple ID, and click Manage Certificates -> + -> Apple Development
    2. Re-run with an explicit Team ID:
       ./scripts/install-ios.sh --device --team <YOUR_10_CHAR_TEAM_ID>
    3. Or export MUZAK_IOS_TEAM_ID=<YOUR_10_CHAR_TEAM_ID> (or DEVELOPMENT_TEAM)
EOF
  exit 1
}

resolve_simulator_udid() {
  local booted_udid
  booted_udid="$(
    xcrun simctl list devices booted --json | python3 -c '
import json, sys
target = sys.argv[1] if len(sys.argv) > 1 else ""
data = json.load(sys.stdin)
for runtime, devices in data.get("devices", {}).items():
    if "iOS" not in runtime:
        continue
    for d in devices:
        if d.get("state") == "Booted" and d.get("isAvailable", True) and d.get("udid"):
            if target:
                if d["udid"].lower() == target.lower():
                    print(d["udid"])
                    sys.exit(0)
            else:
                print(d["udid"])
                sys.exit(0)
' "$TARGET_UDID"
  )"

  if [ -z "$booted_udid" ]; then
    if [ -n "$TARGET_UDID" ]; then
      err "iOS Simulator '${TARGET_UDID}' is not booted (or does not exist)."
      cat >&2 <<EOF
  Boot it first, then re-run:
    xcrun simctl boot ${TARGET_UDID} && ./scripts/install-ios.sh --sim ${TARGET_UDID}
  Or list available simulators with:
    xcrun simctl list devices available
EOF
    else
      err "No booted iOS Simulator found."
      cat >&2 <<'EOF'
  Boot a simulator first, then re-run:
    open -a Simulator
  Or pick a UDID from:
    xcrun simctl list devices available
  And boot + pass it explicitly:
    xcrun simctl boot <UDID> && ./scripts/install-ios.sh --sim <UDID>
EOF
    fi
    exit 1
  fi

  printf '%s\n' "$booted_udid"
}

resolve_device_udid() {
  if [ -n "$TARGET_UDID" ]; then
    printf '%s\n' "$TARGET_UDID"
    return 0
  fi

  local devicectl_json
  if ! devicectl_json="$(xcrun devicectl list devices --json-output - 2>/dev/null)"; then
    err "Failed to query physical iOS devices via 'xcrun devicectl list devices'."
    exit 1
  fi

  local detected
  detected="$(
    printf '%s\n' "$devicectl_json" | python3 -c '
import json, sys

data = json.load(sys.stdin)
devices = data.get("result", {}).get("devices", [])
candidates = []

for d in devices:
    props = d.get("properties") or {}
    hw = props.get("hardware") or d.get("hardwareProperties") or {}
    hw_legacy = d.get("hardwareProperties") or {}
    conn = props.get("connection") or d.get("connectionProperties") or {}
    conn_legacy = d.get("connectionProperties") or {}
    state = props.get("state") or {}
    dev_legacy = d.get("deviceProperties") or {}

    reality = hw.get("reality") or hw_legacy.get("reality") or ""
    visibility = state.get("visibilityClass") or d.get("visibilityClass") or ""
    if reality == "simulated" or visibility == "simulators":
        continue

    platform = hw.get("platform") or hw_legacy.get("platform") or ""
    if platform != "iOS":
        continue

    pairing = conn.get("pairingState") or conn_legacy.get("pairingState") or ""
    tunnel = conn.get("state") or conn_legacy.get("tunnelState") or ""
    transport = conn.get("transportType") or conn_legacy.get("transportType") or ""
    device_type = hw.get("deviceType") or hw_legacy.get("deviceType") or ""

    if pairing != "paired" and tunnel not in ("connected", "available"):
        continue

    identifier = d.get("identifier") or hw.get("udid") or hw_legacy.get("udid")
    if not identifier:
        continue

    name = state.get("name") or dev_legacy.get("name") or device_type or "iOS Device"

    # Prefer connected iPhones over wired USB, then connected over Wi-Fi, then paired iPhones, then other iOS devices.
    score = (
        0 if device_type == "iPhone" else 1,
        0 if tunnel in ("connected", "available") else 1,
        0 if transport == "wired" else 1,
    )
    candidates.append((score, identifier, name))

candidates.sort(key=lambda item: item[0])
if candidates:
    _, identifier, name = candidates[0]
    print(f"{identifier}\t{name}")
'
  )"

  if [ -z "$detected" ]; then
    err "No connected or paired physical iPhone found."
    cat >&2 <<'EOF'
  Verify your iPhone is ready:
    1. Connect your iPhone via USB (or ensure it is paired on the same Wi-Fi network) and unlock it
    2. Tap "Trust This Computer" if prompted
    3. Enable Settings -> Privacy & Security -> Developer Mode on the iPhone
    4. Inspect detected devices with:
       xcrun devicectl list devices
    5. Or pass the device identifier explicitly:
       ./scripts/install-ios.sh --device <DEVICE_ID>
EOF
    exit 1
  fi

  printf '%s\n' "$detected"
}

run_preflight_checks

SIM_UDID=""
RESOLVED_TEAM_ID=""
DEVICE_UDID=""
DEVICE_NAME=""

if [ "$TARGET_MODE" = "sim" ]; then
  SIM_UDID="$(resolve_simulator_udid)"
else
  RESOLVED_TEAM_ID="$(resolve_team_id)"
  DEVICE_INFO="$(resolve_device_udid)"
  DEVICE_UDID="${DEVICE_INFO%%$'\t'*}"
  DEVICE_NAME="${DEVICE_INFO#*$'\t'}"
  if [ "$DEVICE_NAME" = "$DEVICE_UDID" ]; then
    DEVICE_NAME=""
  fi
fi

if [ "$SKIP_RUST" = false ]; then
  RUST_BUILD_ARGS=("--${TARGET_MODE}")
  if [ "$DEBUG_FLAG" = true ]; then
    RUST_BUILD_ARGS+=("--debug")
  fi
  info "Building MuzakCore.xcframework (${RUST_BUILD_ARGS[*]})"
  ./scripts/build-ios-xcframework.sh "${RUST_BUILD_ARGS[@]}"
else
  info "Skipping Rust build (--skip-rust); using existing ios/Frameworks/MuzakCore.xcframework"
fi

info "Generating ios/Muzak.xcodeproj from ios/project.yml"
xcodegen generate --spec ios/project.yml

DERIVED_DATA_PATH="$ROOT/ios/build/DerivedData"

if [ "$TARGET_MODE" = "sim" ]; then
  info "Building Muzak (${CONFIGURATION}) for iOS Simulator"
  xcodebuild \
    -project ios/Muzak.xcodeproj \
    -scheme Muzak \
    -configuration "$CONFIGURATION" \
    -destination 'generic/platform=iOS Simulator' \
    -derivedDataPath "$DERIVED_DATA_PATH" \
    PRODUCT_BUNDLE_IDENTIFIER="$BUNDLE_ID" \
    build

  APP_PATH="$DERIVED_DATA_PATH/Build/Products/${CONFIGURATION}-iphonesimulator/Muzak.app"
  if [ ! -d "$APP_PATH" ]; then
    err "Expected built Simulator app not found at: $APP_PATH"
    exit 1
  fi

  info "Installing onto iOS Simulator (${SIM_UDID})"
  xcrun simctl install "$SIM_UDID" "$APP_PATH"

  if [ "$SHOULD_LAUNCH" = true ]; then
    info "Launching ${BUNDLE_ID} on Simulator (${SIM_UDID})"
    xcrun simctl launch "$SIM_UDID" "$BUNDLE_ID"
  fi

  printf '\n'
  printf 'Installed Muzak on iOS Simulator\n'
  printf '  Simulator: %s\n' "$SIM_UDID"
  printf '  App Path:  %s\n' "$APP_PATH"
  printf '  Bundle ID: %s\n' "$BUNDLE_ID"
else
  info "Building signed Muzak (${CONFIGURATION}, arm64) with Team ID ${RESOLVED_TEAM_ID}"
  xcodebuild \
    -project ios/Muzak.xcodeproj \
    -scheme Muzak \
    -configuration "$CONFIGURATION" \
    -destination 'generic/platform=iOS' \
    -derivedDataPath "$DERIVED_DATA_PATH" \
    DEVELOPMENT_TEAM="$RESOLVED_TEAM_ID" \
    PRODUCT_BUNDLE_IDENTIFIER="$BUNDLE_ID" \
    -allowProvisioningUpdates \
    build

  APP_PATH="$DERIVED_DATA_PATH/Build/Products/${CONFIGURATION}-iphoneos/Muzak.app"
  if [ ! -d "$APP_PATH" ]; then
    err "Expected built iOS device app not found at: $APP_PATH"
    exit 1
  fi

  if [ -n "$DEVICE_NAME" ]; then
    info "Installing onto ${DEVICE_NAME} (${DEVICE_UDID})"
  else
    info "Installing onto iOS device (${DEVICE_UDID})"
  fi
  xcrun devicectl device install app --device "$DEVICE_UDID" "$APP_PATH"

  if [ "$SHOULD_LAUNCH" = true ]; then
    info "Launching ${BUNDLE_ID} on device (${DEVICE_UDID})"
    xcrun devicectl device process launch --device "$DEVICE_UDID" "$BUNDLE_ID"
  fi

  printf '\n'
  printf 'Installed Muzak on physical iOS device\n'
  if [ -n "$DEVICE_NAME" ]; then
    printf '  Device:    %s (%s)\n' "$DEVICE_NAME" "$DEVICE_UDID"
  else
    printf '  Device:    %s\n' "$DEVICE_UDID"
  fi
  printf '  Team ID:   %s\n' "$RESOLVED_TEAM_ID"
  printf '  App Path:  %s\n' "$APP_PATH"
  printf '  Bundle ID: %s\n' "$BUNDLE_ID"
fi
