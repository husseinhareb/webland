#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

usage() {
  cat <<'USAGE'
./run.sh [command] [-- server args...]

  start     (default) release build, installed and (re)started as the
            webland user service on :3030, which the homelab dashboard runs
  dev       backend + trunk serve, debug, on :3031
  build     compile backend and frontend in release
  release   build, then run the release server, which serves the page itself
  run       run existing release artifacts without rebuilding
  install   build, copy the server and page to ~/.local, install the user unit
  check     fmt, clippy and tests for both halves, plus a wasm build

env: WEBLAND_WS (127.0.0.1:9001), WEBLAND_PORT (3030), WEBLAND_DEV_PORT (3031),
     WEBLAND_HEADLESS (1), WEBLAND_SPAWN, WEBLAND_SIZE, WEBLAND_RENDER_NODE,
     WEBLAND_BITRATE, RUST_LOG
USAGE
}

# Trunk has no flag to turn off its emoji, so they get stripped on the way past.
strip_emoji() {
  perl -CSD -pe '$|=1; s/[\x{1F300}-\x{1FAFF}\x{2600}-\x{27BF}\x{2B00}-\x{2BFF}\x{FE0F}]+\s*//g'
}

cmd="${1:-start}"
[ $# -gt 0 ] && shift
[ "${1:-}" = "--" ] && shift

export WEBLAND_WS="${WEBLAND_WS:-127.0.0.1:9001}"
export WEBLAND_HEADLESS="${WEBLAND_HEADLESS:-1}"
PORT="${WEBLAND_PORT:-3030}"
# Off the release port: whatever holds 3030 is what desktop.shtam.org serves, and
# trunk's page reloads itself every time its idle live-reload socket is cut,
# which the tunnel does every couple of minutes.
DEV_PORT="${WEBLAND_DEV_PORT:-3031}"
SERVER_BIN="${CARGO_TARGET_DIR:-backend/target}/release/webland-server"

build_release() {
  cargo build --release --manifest-path backend/Cargo.toml -p webland-server
  # From inside frontend/, not by --manifest-path: cargo reads .cargo/config.toml
  # from the working directory, and that is where the WebCodecs cfg lives.
  (cd frontend && trunk build --release 2>&1 | strip_emoji)
}

# One process, the server itself (exec, so it is `webland-server` and not this
# script), serving the built page, the API and the socket on one port.
run_release() {
  WEBLAND_WS="127.0.0.1:$PORT" WEBLAND_SITE=frontend/dist exec "$SERVER_BIN" "$@"
}

# Copies rather than links: a rebuild in this tree must not change what the
# running service serves underneath it.
install_release() {
  build_release
  install -Dm755 "$SERVER_BIN" "$HOME/.local/bin/webland-server"
  rm -rf "$HOME/.local/share/webland/site"
  mkdir -p "$HOME/.local/share/webland"
  cp -r frontend/dist "$HOME/.local/share/webland/site"
  install -Dm644 webland.service "$HOME/.config/systemd/user/webland.service"
  systemctl --user daemon-reload
}

case "$cmd" in
  start)
    install_release
    # A restart, not a start: the point is to run what was just built.
    systemctl --user restart webland
    echo "webland is running the new build on http://127.0.0.1:$PORT/ (logs: journalctl --user -u webland -f)"
    ;;
  dev)
    trap 'trap - EXIT INT TERM; kill 0' EXIT INT TERM
    WEBLAND_PORT="$DEV_PORT" cargo run --manifest-path backend/Cargo.toml -p webland-server -- "$@" &
    (cd frontend && trunk serve --color always --port "$DEV_PORT" 2>&1 | strip_emoji) &
    wait
    ;;
  build)   build_release ;;
  release)
    build_release
    run_release "$@"
    ;;
  install)
    install_release
    echo "installed; systemctl --user restart webland to switch over"
    ;;
  run)
    [ -x "$SERVER_BIN" ] && [ -f frontend/dist/index.html ] || {
      echo "no release artifacts; run './run.sh release' first" >&2
      exit 1
    }
    run_release "$@"
    ;;
  check)
    cargo fmt --manifest-path backend/Cargo.toml --all --check
    cargo clippy --manifest-path backend/Cargo.toml --workspace --all-targets -- -D warnings
    cargo test --manifest-path backend/Cargo.toml --workspace
    cd frontend
    cargo fmt --all --check
    cargo clippy --target wasm32-unknown-unknown --all-targets -- -D warnings
    trunk build
    ;;
  -h|--help|help) usage ;;
  *) usage >&2; exit 1 ;;
esac
