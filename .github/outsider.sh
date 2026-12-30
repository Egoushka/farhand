#!/usr/bin/env bash
# Clean-install check: acts as a stranger on a bare machine. Fresh HOME, an empty working directory, a bare PATH, nothing
# from this checkout. Installs the latest published release tarball, verifies its checksum, starts a local server, runs a
# job, then runs `farhand doctor`. Exit 0 only when every step worked. No published release is a failure, not a skip.
set -euo pipefail

REPO=Egoushka/farhand
BIN=farhand

fail() { echo "OUTSIDER-FAIL: $*" >&2; exit 1; }

work=$(mktemp -d)
pid=""
cleanup() { [[ -z "$pid" ]] || kill "$pid" 2>/dev/null || true; rm -rf "$work"; }
trap cleanup EXIT

export HOME="$work/home"
mkdir -p "$HOME" "$work/empty"
cd "$work/empty"
export PATH=/usr/local/bin:/usr/bin:/bin
unset XDG_CONFIG_HOME XDG_DATA_HOME XDG_CACHE_HOME XDG_STATE_HOME

command -v curl >/dev/null || fail "curl is required on the machine"
command -v sha256sum >/dev/null || fail "sha256sum is required on the machine"
[[ "$(uname -s)" == Linux && "$(uname -m)" == x86_64 ]] || fail "this check expects Linux x86_64"

# The latest tag comes from the public release page redirect, not the REST API: a stranger has no token and the API can rate-limit.
echo "== latest release of $REPO"
final=$(curl -sSL -o /dev/null -w '%{http_code} %{url_effective}' "https://github.com/$REPO/releases/latest") \
  || fail "could not reach github.com"
code=${final%% *}
url=${final#* }
case "$url" in
  */releases/tag/*) tag=${url##*/releases/tag/} ;;
  *) fail "$REPO has no published release yet; there is nothing to install (HTTP $code, $url)" ;;
esac
[ -n "$tag" ] || fail "the latest release has no tag"
echo "latest: $tag"

asset="farhand-$tag-x86_64-unknown-linux-musl.tar.gz"
echo "== download and verify the release asset"
curl -fsSL "https://github.com/$REPO/releases/download/$tag/$asset" -o "$work/$asset" \
  || fail "release $tag has no $asset"
curl -fsSL "https://github.com/$REPO/releases/download/$tag/SHA256SUMS" -o "$work/SHA256SUMS" \
  || fail "release $tag has no SHA256SUMS"
(cd "$work" && grep -F " $asset" SHA256SUMS | sha256sum -c - >/dev/null) \
  || fail "checksum did not match for $asset"

echo "== install from the release asset"
mkdir -p "$work/dist" "$HOME/.local/bin"
tar -xzf "$work/$asset" -C "$work/dist"
[ -x "$work/dist/farhand" ] || fail "release archive has no farhand binary"
install -m 0755 "$work/dist/farhand" "$HOME/.local/bin/farhand"
export PATH="$HOME/.local/bin:$PATH"
command -v "$BIN" >/dev/null || fail "$BIN is not on PATH after install"

echo "== version"
"$BIN" --version

echo "== first run: create a machine, serve locally, run one job"
"$BIN" init outsider
"$BIN" serve >"$work/serve.log" 2>&1 &
pid=$!
ready=0
for _ in $(seq 1 50); do
  if (exec 3<>/dev/tcp/127.0.0.1/7433) 2>/dev/null; then ready=1; break; fi
  kill -0 "$pid" 2>/dev/null || fail "farhand serve exited before listening: $(cat "$work/serve.log")"
  sleep 0.2
done
[ "$ready" = 1 ] || fail "farhand serve did not listen on 127.0.0.1:7433"
"$BIN" call outsider uptime --key outsider-1 --wait 30 >"$work/job.json" \
  || fail "farhand call failed: $(cat "$work/job.json")"
grep -q '"state" *: *"succeeded"' "$work/job.json" || fail "job did not succeed: $(cat "$work/job.json")"

echo "== doctor"
"$BIN" doctor || fail "farhand doctor reported a failed check"
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
pid=""

echo "OUTSIDER-OK: $BIN $tag installed from the release and ran"
