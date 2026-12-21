#!/usr/bin/env bash
# Headless Chromium acceptance for the browser live room: builds the relay binary and the web app
# (with `collab`), serves the bundle, mints editor/viewer tokens and drives three pages of one
# `?room=` through room_acceptance.mjs. Requires cargo, trunk, google-chrome, python3, node >= 22.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
cd "$ROOT"
DIST=${CRAFT_WEB_DIST:-$ROOT/dist/web}
RELAY=${CRAFT_RELAY_BIN:-$ROOT/target/debug/gridcraft-relay}
ROOM=${CRAFT_ROOM_ID:-demo}
RELAY_PORT=${CRAFT_RELAY_PORT:-8871}
WEB_PORT=${CRAFT_WEB_PORT:-8872}
[[ -x $RELAY ]] || cargo build -p gridcraft-collab-server --bin gridcraft-relay
[[ -f $DIST/index.html ]] || (cd apps/gridcraft-web && trunk build --features collab)

SECRET=$(python3 -c 'import secrets; print(secrets.token_hex(16))')
LOG_DIR=$(mktemp -d)
"$RELAY" --listen "127.0.0.1:$RELAY_PORT" --secret "$SECRET" --room "$ROOM" >"$LOG_DIR/relay.log" 2>&1 &
RELAY_PID=$!
python3 -m http.server "$WEB_PORT" --bind 127.0.0.1 --directory "$DIST" >"$LOG_DIR/web.log" 2>&1 &
WEB_PID=$!
cleanup() { kill "$RELAY_PID" "$WEB_PID" 2>/dev/null || true; wait "$RELAY_PID" "$WEB_PID" 2>/dev/null || true; rm -rf "$LOG_DIR"; }
trap cleanup EXIT
for _ in $(seq 1 100); do
  python3 -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:$RELAY_PORT/healthz', timeout=1); urllib.request.urlopen('http://127.0.0.1:$WEB_PORT/index.html', timeout=1)" 2>/dev/null && break
  sleep 0.1
done

EDITOR_TOKEN=$("$RELAY" token --secret "$SECRET" --room "$ROOM" --role edit --sub ann --sid s-ann)
EDITOR2_TOKEN=$("$RELAY" token --secret "$SECRET" --room "$ROOM" --role edit --sub bob --sid s-bob)
VIEWER_TOKEN=$("$RELAY" token --secret "$SECRET" --room "$ROOM" --role view --sub vic --sid s-vic)
node apps/gridcraft-web/tests/room_acceptance.mjs "http://127.0.0.1:$WEB_PORT/" "ws://127.0.0.1:$RELAY_PORT" "$ROOM" "$EDITOR_TOKEN" "$EDITOR2_TOKEN" "$VIEWER_TOKEN"
