#!/usr/bin/env bash
# The core promise, checked end to end against a real binary: two instances
# of a small Node project, each with its own .env.local, its dependencies
# present without a second install, and its own dev server answering on its
# own port; then checkpoint, undo, remove, and nothing left behind.
#
# Usage: scripts/core-promise.sh [path/to/newgit]   (default: newgit on PATH)
# Prints one line per check and a timing per command; exits non-zero on the
# first broken promise. Needs node and npm.
set -euo pipefail

NEWGIT=${1:-newgit}
# A path (`./target/debug/newgit`) made absolute before anything `cd`s;
# a bare name is looked up on PATH.
case "$NEWGIT" in
  */*) NEWGIT="$(cd "$(dirname "$NEWGIT")" && pwd)/$(basename "$NEWGIT")" ;;
  *) NEWGIT=$(command -v "$NEWGIT" || echo "$NEWGIT") ;;
esac
work=$(mktemp -d "${TMPDIR:-/tmp}/core-promise.XXXXXX")
project="$work/app"
cleanup() {
  cd "$project" 2>/dev/null && for i in feat-a feat-b; do "$NEWGIT" remove "$i" --force >/dev/null 2>&1 || true; done
  cd "$project" 2>/dev/null && "$NEWGIT" cleanup --purge-archived >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

pass() { printf 'ok    %s\n' "$*"; }
fail() { printf 'FAIL  %s\n' "$*"; exit 1; }
timed() { # timed <label> <cmd...>: run, print elapsed seconds
  local label=$1; shift
  local start end
  start=$(perl -MTime::HiRes=time -e 'printf "%.3f", time')
  "$@" >"$work/last.log" 2>&1 || { cat "$work/last.log"; fail "$label exited non-zero"; }
  end=$(perl -MTime::HiRes=time -e 'printf "%.3f", time')
  printf 'time  %-28s %6.2fs\n' "$label" "$(echo "$end - $start" | bc)"
}

# A minimal project: one dependency, a dev server that serves its env.
mkdir -p "$project" && cd "$project"
cat > package.json <<'JSON'
{ "name": "app", "version": "1.0.0", "private": true,
  "scripts": { "dev": "node server.js" },
  "dependencies": { "ms": "2.1.3" } }
JSON
cat > server.js <<'JS'
const fs = require("fs"); const http = require("http"); const ms = require("ms");
const env = Object.fromEntries(fs.readFileSync(".env.local", "utf8").trim().split("\n").map(l => l.split("=")));
http.createServer((_, res) => res.end(`${env.API_KEY} ${ms(60000)}`)).listen(Number(process.env.PORT), "127.0.0.1");
JS
printf 'API_KEY=sk-test-123\n' > .env.local
printf 'node_modules\n.env.local\n' > .gitignore
npm install --silent --no-audit --no-fund >/dev/null
git init -q && git add -A && git -c user.name=t -c user.email=t@t commit -qm init

timed "init" "$NEWGIT" init
# Setup an agent would do. Kept to the documented commands.
"$NEWGIT" tracker create runtime-env --audience user >/dev/null
"$NEWGIT" tracker track runtime-env .env.local >/dev/null
"$NEWGIT" tracker capture runtime-env --from-store >/dev/null
"$NEWGIT" resource add deps --template install >/dev/null
cat > .newgit/resources/deps.toml <<'TOML'
ownership = "workspace"
[identity]
paths = ["package.json", "package-lock.json"]
produces = ["node_modules"]
key_command = "node -v && uname -sm"
[actions.prepare]
command = "npm ci --silent --no-audit --no-fund"
[checkpoint]
mode = "hash"
[restore]
mode = "recompute"
action = "prepare"
TOML
cat > .newgit/resources/app.toml <<'TOML'
ownership = "branch"
depends_on = ["deps", "runtime-env"]
[ports]
app = { start = 3100, env = "PORT" }
[actions.start]
command = "node server.js"
long_running = true
autostart = true
TOML
git add -A && git -c user.name=t -c user.email=t@t commit -qm "newgit setup"

timed "spawn feat-a (cold)" "$NEWGIT" spawn feat-a
timed "spawn feat-b (warm)" "$NEWGIT" spawn feat-b

json() { "$NEWGIT" env "$1" 2>/dev/null | sed -nE "s/^(export )?$2=['\"]?([0-9]+).*/\2/p" | head -1; }
ws_a=$("$NEWGIT" status 2>/dev/null | awk '$1=="feat-a"{print $NF}')
ws_b=$("$NEWGIT" status 2>/dev/null | awk '$1=="feat-b"{print $NF}')
[ -d "$ws_a" ] && [ -d "$ws_b" ] || fail "workspaces not found in status"

for w in "$ws_a" "$ws_b"; do
  grep -q sk-test-123 "$w/.env.local" || fail ".env.local missing in $w"
  [ -f "$w/node_modules/ms/package.json" ] || fail "node_modules missing in $w"
done
pass ".env.local and node_modules present in both instances"

grep -q 'install store: filled from' "$work/last.log" || fail "feat-b reinstalled instead of cloning the install"
pass "feat-b took its node_modules from the install store, no second install"

port_a=$(json feat-a PORT); port_b=$(json feat-b PORT)
[ -n "$port_a" ] && [ -n "$port_b" ] && [ "$port_a" != "$port_b" ] || fail "ports not distinct: '$port_a' '$port_b'"
for i in $(seq 1 50); do curl -sf "http://127.0.0.1:$port_a" >/dev/null && curl -sf "http://127.0.0.1:$port_b" >/dev/null && break; sleep 0.2; done
[ "$(curl -sf "http://127.0.0.1:$port_a")" = "sk-test-123 1m" ] || fail "feat-a server not answering on $port_a"
[ "$(curl -sf "http://127.0.0.1:$port_b")" = "sk-test-123 1m" ] || fail "feat-b server not answering on $port_b"
pass "each instance serves on its own port ($port_a, $port_b)"

timed "checkpoint feat-a" "$NEWGIT" checkpoint feat-a -m before
printf 'API_KEY=changed\n' > "$ws_a/.env.local"; rm "$ws_a/server.js"
timed "undo feat-a" "$NEWGIT" undo feat-a
grep -q sk-test-123 "$ws_a/.env.local" && [ -f "$ws_a/server.js" ] || fail "undo did not restore .env.local and source"
pass "undo restored the env file and the deleted source file"

timed "remove feat-b" "$NEWGIT" remove feat-b
curl -sf "http://127.0.0.1:$port_b" >/dev/null && fail "feat-b server still answering after remove"
[ -d "$ws_b" ] && fail "feat-b workspace still on disk after remove"
pass "remove stopped the server and deleted the workspace"
timed "remove feat-a" "$NEWGIT" remove feat-a
echo "all promises kept"
