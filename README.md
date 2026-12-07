# Muzak

A fast, bring-your-own-subscription native music player for **YouTube Music** and **Spotify** on **macOS** (Rust + [Rune](https://github.com/anomalyco/rune)) and **iOS** (SwiftUI + Rust FFI).

## Highlights

- **High-Bitrate Playback** — Up to **266 kbps Opus / 258 kbps AAC** on YouTube Music Premium and **320 kbps** on Spotify (via `librespot`).
- **Native Apple Spatial Audio** — Hardware-accelerated spatial rendering on both macOS (`AVSampleBufferAudioRenderer`) and iOS.
- **Multi-Room AirPlay 2 & Multi-AirPods** — Synchronized multi-room playback across HomePods, HomePod Stereo Pairs, Apple TVs, and multi-AirPods output routing.
- **10-Band Parametric Equalizer** — Real-time per-band tuning with built-in presets.
- **Instant Viewport-Prewarmed Playback** — Stream resolution warms ahead of time for near-zero start latency.
- **Unified Library & Liked-First Artist Search** — Browse YouTube Music and Spotify together with liked tracks prioritized on artist pages and in search.
- **Resilient iOS Audio** — Voice & interruption controls with automatic audio session recovery.
- **OpenCode MCP Server** — Built-in `--mcp` server so AI agents can control playback, queues, and audio outputs.

## Screenshots

### macOS

<p align="center">
  <img src="screenshots/unified-home.png" alt="Muzak macOS unified home view" width="100%" />
</p>

<p align="center">
  <img src="screenshots/artist.png" alt="Muzak macOS artist page" width="49%" />
  &nbsp;
  <img src="screenshots/eq-panel.png" alt="Muzak macOS 10-band equalizer" width="49%" />
</p>

### iOS

<p align="center">
  <img src="screenshots/ios-home.png" alt="Muzak iOS home" width="205" />
  &nbsp;
  <img src="screenshots/ios-search.png" alt="Muzak iOS search" width="205" />
  &nbsp;
  <img src="screenshots/ios-artist.png" alt="Muzak iOS artist view" width="205" />
  &nbsp;
  <img src="screenshots/ios-now-playing.png" alt="Muzak iOS now playing" width="205" />
</p>

## macOS Build & Install

### Prerequisites

- Rust toolchain via [rustup](https://rustup.rs/)
- `yt-dlp`: `brew install yt-dlp`
- macOS Xcode Command Line Tools: `xcode-select --install`

### Build & Install `Muzak.app`

Clone the repository and install `Muzak.app` into `~/Applications`:

```sh
git clone https://github.com/spookysilly/muzak.git
cd muzak
cargo build --release
./scripts/bundle-macos.sh --install-prod
open ~/Applications/Muzak.app
```

> `--prod` bundles into `./dist`, while `--install-prod` installs directly into `~/Applications/Muzak.app`.

### Distributable DMG

Package a distributable DMG at `dist/Muzak-arm64.dmg`:

```sh
./scripts/build-dmg.sh
```

## Isolated Dev Build

Bundle `~/Applications/Muzak Dev.app` so your production `Muzak.app` stays untouched:

```sh
cargo build --release
./scripts/bundle-macos.sh --dev
open ~/Applications/"Muzak Dev.app"
```

Dev builds use a separate bundle identifier (`open.muzak.dev`) and an isolated IPC socket (`~/.config/youtube-rune/control-dev.sock`), allowing Dev and Prod to run side by side without interfering. Runtime configuration and state are stored under `~/.config/youtube-rune/`.

To pull updates and rebuild Dev without interrupting a running Prod `Muzak.app`:

```sh
git pull --ff-only
cargo build --release
./scripts/bundle-macos.sh --dev
```

## Connecting Accounts

- **YouTube Music** — On iOS, sign in directly with the built-in Google sign-in sheet. On macOS, open `https://music.youtube.com` while signed in, copy the `Cookie` request header from any `youtubei/v1/` request in DevTools → Network, click **Sign In** in the bottom-left sidebar, and paste it in.
- **Spotify** — Connect your Spotify account using the built-in OAuth flow.

## iOS App

Build and install Muzak onto a connected iPhone:

```sh
./scripts/install-ios.sh --device
```

See [INSTALL_IOS.md](INSTALL_IOS.md) for prerequisites, custom bundle IDs, iOS Simulator builds, and first-time developer trust steps.

## OpenCode MCP (Optional)

Add Muzak to `~/.config/opencode/opencode.json` to control playback, queues, and audio outputs from OpenCode:

```json
{
  "mcp": {
    "muzak": {
      "type": "local",
      "command": [
        "/Users/<you>/Applications/Muzak.app/Contents/MacOS/muzak",
        "--mcp"
      ],
      "enabled": true
    }
  }
}
```

## License & Third-Party Attribution

Muzak is licensed under the [MIT License](LICENSE).

- **Bundled Themes** (`assets/themes.json`) — Adapted from OpenCode; see [`assets/OPENCODE_LICENSE`](assets/OPENCODE_LICENSE) (MIT License — Anomaly).
- **YouTube JS Cipher Solver** (`ios/Muzak/Resources/ejs/`) — Bundled from [`yt-dlp/ejs`](https://github.com/yt-dlp/ejs) (Unlicense / public domain).
