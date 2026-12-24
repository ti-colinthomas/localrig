#!/bin/sh
# Rebuild and restart the local localrig server (loopback :8787).
# Run after every commit to pick up the new binary:
#   LOCALRIG_MODEL=<model-id> scripts/restart-localrig.sh
# Uses ~/.localrig/config.toml (or $LOCALRIG_HOME) for provider settings.
# The server runs detached under setsid; pid/log live in the localrig home.
# The pre-commit hook calls this after its gate passes (#32), so the
# embedded frontend/binary on :8787 never goes stale after a commit.
#   LOCALRIG_RESTART_ONLY=1       restart only if a server is already
#                                 running; never start a new one
#   LOCALRIG_SKIP_FRONTEND_BUILD=1 skip `npm run build` (caller built it)
set -e
cd "$(git rev-parse --show-toplevel)"

if [ "${LOCALRIG_SKIP_FRONTEND_BUILD:-}" != 1 ]; then
    (cd frontend && npm run build)
fi
cargo build --release -p localrig-server

HOME_DIR="${LOCALRIG_HOME:-$HOME/.localrig}"
PID_FILE="$HOME_DIR/server.pid"
LOG_FILE="$HOME_DIR/server.log"
mkdir -p "$HOME_DIR"

running=0
if [ -f "$PID_FILE" ] && kill -0 "$(cat "$PID_FILE")" 2>/dev/null; then
    running=1
    kill "$(cat "$PID_FILE")" 2>/dev/null || true
fi

if [ "${LOCALRIG_RESTART_ONLY:-}" = 1 ] && [ "$running" != 1 ]; then
    echo "localrig not running; skipping restart"
    exit 0
fi

setsid ./target/release/localrig-server >>"$LOG_FILE" 2>&1 < /dev/null &
echo $! > "$PID_FILE"
echo "localrig restarted (pid $(cat "$PID_FILE")) on http://127.0.0.1:8787 — see $LOG_FILE"
