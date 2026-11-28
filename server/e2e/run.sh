#!/usr/bin/env bash
# Run the web-app (PWA) end-to-end test: builds the server, starts it on throwaway ports with a
# temporary data dir, runs pwa.e2e.js in Chromium, and stops the server.
#   cd server/e2e && npm ci && npx playwright install chromium && ./run.sh
# Screenshots land in server/e2e/shots/.
set -euo pipefail
cd "$(dirname "$0")"
WEB_PORT=${WEB_PORT:-38877}
SYNC_PORT=${SYNC_PORT:-38876}
(cd .. && cargo build --quiet)
BIN=../target/debug/stash-server
TMP=$(mktemp -d)
trap 'kill $SERVER 2>/dev/null || true; rm -rf "$TMP"' EXIT
"$BIN" --config "$TMP/conf.toml" set-password --password e2e-long-password >/dev/null
echo "web_bind = \"127.0.0.1:$WEB_PORT\"" >> "$TMP/conf.toml"
"$BIN" --config "$TMP/conf.toml" --data-dir "$TMP/data" --bind "127.0.0.1:$SYNC_PORT" > "$TMP/server.log" 2>&1 &
SERVER=$!
for _ in $(seq 50); do curl -s -o /dev/null "http://127.0.0.1:$WEB_PORT/" && break; sleep 0.2; done
mkdir -p shots
node pwa.e2e.js "http://localhost:$WEB_PORT" e2e-long-password shots || { echo "--- server log ---"; tail -50 "$TMP/server.log"; exit 1; }
