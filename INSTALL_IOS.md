# Install Muzak on iOS

> **Using an AI coding agent?** Point Claude Code, Codex, OpenCode, or Antigravity at this file and say:
> *"Follow `INSTALL_IOS.md` to build and install Muzak on my connected iPhone (or iOS Simulator)."*

## Prerequisites

1. **Xcode** (full app from the Mac App Store, not Command Line Tools alone):
   ```sh
   sudo xcode-select -s /Applications/Xcode.app/Contents/Developer
   ```
2. **Rust toolchain + iOS targets** via [rustup](https://rustup.rs/):
   ```sh
   rustup target add aarch64-apple-ios aarch64-apple-ios-sim
   ```
3. **XcodeGen** via Homebrew:
   ```sh
   brew install xcodegen
   ```
4. **Apple ID & iPhone setup** (for physical devices):
   - Sign in with your Apple ID in **Xcode → Settings → Accounts** (a free personal Apple ID works).
   - Connect your iPhone via USB (or pair it for Wi-Fi debugging in Xcode → Window → Devices and Simulators) and tap **Trust This Computer**.
   - On the iPhone, enable **Settings → Privacy & Security → Developer Mode** (requires a quick reboot the first time).

## Build & Install

Clone the repository if you haven't already:

```sh
git clone https://github.com/spookysilly/muzak.git
cd muzak
```

### Physical iPhone

Auto-detects your Apple Development Team ID and connected/paired iPhone, builds `MuzakCore.xcframework` + the signed `arm64` app, and installs it:

```sh
./scripts/install-ios.sh --device
```

### Building with your own Apple ID (custom bundle ID)

If the default bundle identifier (`open.muzak.ios`) is already registered to another Apple team, override it with a unique reverse-DNS ID:

```sh
./scripts/install-ios.sh --device --bundle-id com.yourname.muzak.ios
```

### iOS Simulator

Builds for `aarch64-apple-ios-sim` and installs onto the currently booted iOS Simulator (or pass a specific UDID):

```sh
./scripts/install-ios.sh --sim
```

### Useful Flags

| Flag | Purpose |
| --- | --- |
| `--device [udid]` | Build & install on a physical iPhone (auto-detects if UDID omitted) |
| `--sim [udid]` | Build & install on an iOS Simulator (uses booted simulator if UDID omitted) |
| `--bundle-id <id>` | Override `PRODUCT_BUNDLE_IDENTIFIER` (default: `open.muzak.ios`) |
| `--team <team_id>` | Override Apple Development Team ID (also reads `MUZAK_IOS_TEAM_ID` / `DEVELOPMENT_TEAM`) |
| `--debug` | Build Debug instead of Release (both Rust XCFramework and Xcode) |
| `--skip-rust` | Reuse existing `ios/Frameworks/MuzakCore.xcframework` for fast Swift-only rebuilds |
| `--launch` | Launch Muzak immediately after installing (off by default) |

## First-Time Trust on iPhone

If you signed the app with a personal/free Apple ID, iOS will prompt *"Untrusted Developer"* on first tap:

1. Open **Settings → General → VPN & Device Management** on your iPhone.
2. Tap your Apple ID under **Developer App**.
3. Tap **Trust** and confirm, then open Muzak.

## Signing In on iPhone

- **YouTube Music:** Use the built-in sign-in sheet inside Muzak to sign in directly with your Google account.
- **Spotify:** Connect your account via the built-in Spotify OAuth flow.

## AirPlay 2 Multi-Room Speakers

Tap the **AirPlay** pill in the **Now Playing** screen to route playback to HomePods, Apple TVs, or any AirPlay 2 multi-room speaker group.
