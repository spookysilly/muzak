#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
mkdir -p "$ROOT/bin"

DEV_BIN="$ROOT/bin/muzak-dev"
HELPER_BIN="$ROOT/bin/muzak-webkit-helper"
APP_PID=""

build_helper() {
    echo "==> Building muzak-webkit-helper"
    local cflags libs extra=""
    cflags="$(pkg-config --cflags webkit2gtk-4.1 json-glib-1.0)"
    libs="$(pkg-config --libs webkit2gtk-4.1 json-glib-1.0)"
    if pkg-config --exists gtk-layer-shell-0; then
        extra="-DHAVE_GTK_LAYER_SHELL $(pkg-config --cflags gtk-layer-shell-0)"
        libs="$libs $(pkg-config --libs gtk-layer-shell-0)"
    fi
    cc -O2 -Wall -Wextra -Werror $extra $cflags \
        "$ROOT/pkg/muzak_audio/csrc/webkit_player_linux.c" \
        -o "$HELPER_BIN" \
        $libs -lm
}

build_dev() {
    local t0 t1
    t0="$(date +%s%3N)"
    if blood build muzak.main --dev -o "$DEV_BIN.next"; then
        mv -f "$DEV_BIN.next" "$DEV_BIN"
        t1="$(date +%s%3N)"
        echo "==> Built dev binary in $((t1 - t0))ms"
        return 0
    else
        rm -f "$DEV_BIN.next"
        echo "==> Build failed; keeping previous instance running"
        return 1
    fi
}

stop_app() {
    if [[ -n "$APP_PID" ]] && kill -0 "$APP_PID" 2>/dev/null; then
        kill -TERM "$APP_PID" 2>/dev/null || true
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            kill -0 "$APP_PID" 2>/dev/null || break
            sleep 0.1
        done
        kill -KILL "$APP_PID" 2>/dev/null || true
        wait "$APP_PID" 2>/dev/null || true
    fi
    APP_PID=""
}

start_app() {
    stop_app
    MUZAK_WEBKIT_HELPER="$HELPER_BIN" "$DEV_BIN" &
    APP_PID="$!"
    echo "==> Running Muzak dev (PID $APP_PID)"
}

cleanup() {
    echo ""
    echo "==> Stopping Muzak dev"
    stop_app
    exit 0
}
trap cleanup INT TERM EXIT

# Stop any production systemd instance so control.sock doesn't conflict
systemctl --user stop muzak-app.service 2>/dev/null || true

if [[ ! -x "$HELPER_BIN" ]] || [[ "$ROOT/pkg/muzak_audio/csrc/webkit_player_linux.c" -nt "$HELPER_BIN" ]]; then
    build_helper
fi

if build_dev; then
    start_app
fi

echo "==> Watching app/src and pkg/ for changes (Ctrl+C to stop)..."
while inotifywait -q -r -e close_write,moved_to,create \
    --include '\.(blood|c|h|js)$' \
    "$ROOT/app/src" \
    "$ROOT/pkg/muzak_core/src" \
    "$ROOT/pkg/muzak_audio/src" \
    "$ROOT/pkg/muzak_audio/csrc" \
    "$ROOT/pkg/muzak_server/src" \
    "$ROOT/pkg/muzak_server/csrc" >/dev/null 2>&1; do
    # Small debounce for editors that touch multiple files on save
    sleep 0.15
    if [[ "$ROOT/pkg/muzak_audio/csrc/webkit_player_linux.c" -nt "$HELPER_BIN" ]]; then
        build_helper || continue
    fi
    if build_dev; then
        start_app
    fi
done
