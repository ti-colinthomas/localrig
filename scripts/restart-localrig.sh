#!/bin/sh
# Rebuild and restart the local localrig server (loopback :8787).
# Run after every commit to pick up the new binary:
#   LOCALRIG_MODEL=<model-id> scripts/restart-localrig.sh
# Uses ~/.localrig/config.toml (or $LOCALRIG_HOME) for provider settings.
# The server runs detached under setsid; pid/log live in the localrig home.
set -e
cd "$(git rev-parse --show-toplevel)"

(cd frontend && npm run build)
cargo build --release -p localrig-server

HOME_DIR="${LOCALRIG_HOME:-$HOME/.localrig}"
PID_FILE="$HOME_DIR/server.pid"
LOG_FILE="$HOME_DIR/server.log"
mkdir -p "$HOME_DIR"

if [ -f "$PID_FILE" ]; then
    kill "$(cat "$PID_FILE")" 2>/dev/null || true
fi

setsid ./target/release/localrig-server >>"$LOG_FILE" 2>&1 < /dev/null &
echo $! > "$PID_FILE"
echo "localrig restarted (pid $(cat "$PID_FILE")) on http://127.0.0.1:8787 — see $LOG_FILE"
