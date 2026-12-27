#!/bin/sh
# One temporary agent, one deploy: a grant for a single action, a daemon killed half way, and no second run.
# Everything lives in a new temporary directory and on 127.0.0.1; it stops what it starts.
# Usage: run.sh [path to farhand]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
bin=${1:-farhand}
dir=$(mktemp -d)
daemon=
trap 'kill $daemon 2>/dev/null || true; rm -r "$dir"' EXIT
say() { printf '\n# %s\n' "$*"; }
as() { who=$1; shift; "$bin" --config-dir "$dir/$who" "$@"; }
brief() { python3 -c '
import json, sys
text = sys.stdin.read()
if "{\n" in text:
    job = json.loads(text[text.index("{\n"):])
    print("  " + ", ".join(f"{k}: {job[k]}" for k in ("state", "attempt", "id")))
else:
    print("  refused, " + text.strip().split(": ", 1)[1].split("cannot run twice: ")[-1])'; }
start() { "$bin" --config-dir "$dir/web" serve 2>> "$dir/web.log" & daemon=$!; sleep 1; }

as web init web > /dev/null
as owner init owner > /dev/null
as agent init agent > /dev/null
rm "$dir/web/actions/uptime.toml"
mkdir "$dir/site"
sed "s|SITE|$dir/site|" "$here/deploy.toml" > "$dir/web/actions/deploy.toml"
printf 'machine = "web"\nlisten = ["127.0.0.1:7461"]\n\n[[caller]]\nname = "owner"\nkey = "%s"\nactions = ["*"]\nmay_grant = ["*"]\n' "$(as owner id)" > "$dir/web/farhand.toml"
printf '[machine.web]\nurls = ["http://127.0.0.1:7461"]\nkey = "%s"\n' "$(as web id)" | tee "$dir/owner/client.toml" > "$dir/agent/client.toml"
start

say "the agent has a key, but no permission yet"
as agent call web deploy version=1.4.2 --key release-1.4.2 2>&1 | brief

say "the owner lets it deploy, once, for 30 minutes"
mkdir -p "$dir/agent/grants"
as owner grant --machine web --action deploy --task release-1.4.2 --minutes 30 --max-calls 1 -- "$(as agent id)" > "$dir/agent/grants/release.json"
echo "  granted"

say "it may not slip a command into the version"
as agent call web deploy 'version=1.4.2; rm -rf /' --key oops 2>&1 | brief

say "it starts the deploy, and the daemon is killed half way"
as agent call web deploy version=1.4.2 --key release-1.4.2 --wait 1 2>&1 | brief
kill -9 $daemon
if as owner describe web deploy > /dev/null 2>&1; then echo '  the daemon is still there'; exit 1; fi
echo '  daemon gone'
start

say "it asks again with the same key"
as agent call web deploy version=1.4.2 --key release-1.4.2 2>&1 | brief

say "the permission is used up"
as agent call web deploy version=1.4.3 --key release-1.4.3 2>&1 | brief

say "what the server did"
echo "  live version: $(cat "$dir/site/live"), deploys run: $(wc -l < "$dir/site/deploys.log" | tr -d ' ')"
