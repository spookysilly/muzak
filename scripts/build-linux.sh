#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$ROOT/bin"

echo "==> Building muzak-webkit-helper (webkit2gtk-4.1)"
CFLAGS="$(pkg-config --cflags webkit2gtk-4.1 json-glib-1.0)"
LIBS="$(pkg-config --libs webkit2gtk-4.1 json-glib-1.0)"
EXTRA_FLAGS=""
if pkg-config --exists gtk-layer-shell-0; then
    EXTRA_FLAGS="-DHAVE_GTK_LAYER_SHELL $(pkg-config --cflags gtk-layer-shell-0)"
    LIBS="$LIBS $(pkg-config --libs gtk-layer-shell-0)"
fi
cc -O2 -Wall -Wextra -Werror $EXTRA_FLAGS $CFLAGS \
    "$ROOT/pkg/muzak_audio/csrc/webkit_player_linux.c" \
    -o "$ROOT/bin/muzak-webkit-helper" \
    $LIBS -lm

echo "==> Building Muzak (Blood native binary)"
cd "$ROOT"
blood build muzak.main --release --lto thin -o "$ROOT/bin/muzak"

echo "==> Built:"
ls -lh "$ROOT/bin/muzak" "$ROOT/bin/muzak-webkit-helper"
