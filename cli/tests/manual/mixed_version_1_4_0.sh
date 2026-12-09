#!/usr/bin/env bash
# Manual mixed-version check: a hub checkout adopted by this runtime (1.5.0),
# then driven by the published 1.4.0 runtime. Hermetic: config, home, XDG and
# the loam home are pinned to a temp dir, the forge is the `gh` fixture, the
# hub's https URL is on the reserved `.invalid` TLD (never resolves, so no
# network clone can happen) and qmd is kept off PATH.
#
# Usage: cli/tests/manual/mixed_version_1_4_0.sh [<loam-1.4.0>] [<loam-1.5.0>]
#   With no 1.4.0 path, downloads the cli-v1.4.0 asset for x86_64 Linux musl.
#   The 1.5.0 binary defaults to target/debug/loam (run `cargo build -p loam`).
# Exits non-zero on the first failed expectation.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../../.." && pwd)
T=$(mktemp -d "${TMPDIR:-/tmp}/loam-mixed-XXXXXX")
trap 'rm -rf "$T"' EXIT

old=${1:-}
new=${2:-$repo/target/debug/loam}
if [ -z "$old" ]; then
  mkdir "$T/dl"
  gh release download cli-v1.4.0 --repo scchearn/loam \
    --pattern 'loam-x86_64-unknown-linux-musl' -D "$T/dl"
  gh release download cli-v1.4.0 --repo scchearn/loam \
    --pattern loam-runtime-manifest.json -D "$T/dl"
  old=$T/dl/loam-x86_64-unknown-linux-musl
  want=$(grep -o '"file":"loam-x86_64-unknown-linux-musl","sha256":"[0-9a-f]*"' \
    "$T/dl/loam-runtime-manifest.json" | sed 's/.*"sha256":"//; s/"$//')
  got=$(sha256sum "$old" | cut -d' ' -f1)
  [ -n "$want" ] && [ "$want" = "$got" ] || { echo "sha256 mismatch" >&2; exit 1; }
  echo "1.4.0 asset sha256 $got (matches the release manifest)"
  chmod +x "$old"
fi
[ -x "$new" ] || { echo "missing $new: cargo build -p loam" >&2; exit 1; }

fail() { echo "FAIL: $*" >&2; exit 1; }
say() { printf '\n== %s\n' "$*"; }

# ---------------------------------------------------------------- hermetic env
mkdir -p "$T"/{bin,data,config,home,xdg,cache,share,loamhome,clones,work,remote}
cp "$repo/cli/tests/fixtures/hub_sync/fake-gh.sh" "$T/bin/gh"
chmod +x "$T/bin/gh"
for k in GH_TOKEN GH_ENTERPRISE_TOKEN GITHUB_TOKEN GIT_DIR GIT_INDEX_FILE \
  GIT_CONFIG_GLOBAL SSL_CERT_FILE; do
  unset "$k"
done
export PATH="$T/bin:/usr/bin:/bin"
export HOME="$T/home" XDG_CONFIG_HOME="$T/xdg" XDG_CACHE_HOME="$T/cache"
export XDG_DATA_HOME="$T/share" LOAM_CONFIG_DIR="$T/config"
export LOAM_HOME="$T/loamhome" LOAM_WORKSPACES=off FAKE_FORGE_DIR="$T/data"
export LOAM_HUB_CHECK_TIMEOUT_MS=20000
command -v qmd >/dev/null && fail "qmd is on PATH"

host=forge.invalid
url="https://$host/acme/hub-a.git"
cat >"$T/config/config.json" <<EOF
{"hub":{"clone_root":"$T/clones","sources":[{"id":"s-alice","forge":"github","host":"$host","scope":"acme","account":"alice","role":"ours","match":"property:loam-hub=true","tier":"org"}]}}
EOF

# The fake forge: alice lists one hub, id 1.
mkdir -p "$T/data/gh/alice"
echo '{"login":"alice"}' >"$T/data/gh/alice/user.json"
list() {
  printf '%s' "$1" >"$T/data/gh/alice/orgs_acme_repos_per_page_100_page_1.json"
}
list '[{"id":1,"name":"hub-a","default_branch":"main","topics":[],"custom_properties":{"loam-hub":"true"}}]'

# The hub: a local bare repo and the user's own clone of it, whose origin
# names the forge URL.
g() { git -c user.name=t -c user.email=t@x -c init.defaultBranch=main "$@"; }
g init -q --bare "$T/remote/hub-a.git"
g init -q "$T/seed"
mkdir -p "$T/seed/wiki"
printf '# Index\n' >"$T/seed/wiki/index.md"
g -C "$T/seed" add -A
g -C "$T/seed" commit -qm seed
g -C "$T/seed" push -q "$T/remote/hub-a.git" main
g clone -q "$T/remote/hub-a.git" "$T/work/hub-a"
g -C "$T/work/hub-a" remote set-url origin "$url"
printf 'my local note\n' >"$T/work/hub-a/wiki/draft.md"
co="$T/work/hub-a"
reg="$T/config/hubs/registry.json"

snapshot() {
  (cd "$co" && find . -print0 | LC_ALL=C sort -z |
    xargs -0 stat -c '%n %s %Y %a %F' && find . -type f -print0 |
    LC_ALL=C sort -z | xargs -0 sha256sum)
}

# ------------------------------------------------------------- 1.5.0 adopts
say "1.5.0: $("$new" --version 2>&1 || true)"
say "1.5.0 hub sync (lists the hub; its clone cannot resolve)"
"$new" hub sync || true
say "1.5.0 hub checkout add"
"$new" hub checkout add "$co"
"$new" hub checkout list
say "registry after adoption"
cat "$reg"; echo
grep -q "\"path\":\"$co\"" "$reg" || fail "entry does not point at the checkout"
for d in "$T/clones"/* "$T/clones"/.[!.]*; do
  [ -e "$d" ] && [ "$(basename "$d")" != .nohooks ] && fail "a managed clone appeared: $d"
done

before=$(snapshot)
cp "$reg" "$T/registry.before"

# ------------------------------------------------------------- 1.4.0 runs
say "1.4.0: $("$old" --version 2>&1 || true)"
say "1.4.0 hub sync"
out=$("$old" hub sync 2>&1) || true
echo "$out"
grep -q path_outside_clone_root <<<"$out" || fail "1.4.0 did not report path_outside_clone_root"
grep -q "\"path\":\"$co\"" "$reg" || fail "1.4.0 rewrote the entry path"

say "1.4.0 hub sync --prune (hub still listed)"
out=$("$old" hub sync --prune 2>&1) || true
echo "$out"
grep -q path_outside_clone_root <<<"$out" || fail "1.4.0 --prune did not skip the entry"

say "1.4.0 state --fast <checkout>"
out=$("$old" state --fast "$co" 2>&1) || true
echo "$out"
grep -qi 'hub' <<<"$out" || fail "state shows no hub tier"

# The hub drops out of the listing: 1.4.0 must not delete anything.
list '[]'
say "1.4.0 hub sync (hub no longer listed)"
out=$("$old" hub sync 2>&1) || true
echo "$out"
say "1.4.0 hub sync --prune (hub no longer listed)"
out=$("$old" hub sync --prune 2>&1) || true
echo "$out"
[ -d "$co/.git" ] || fail "1.4.0 removed the checkout"

# A revoked adopted hub, as 1.5.0 records it (revocation keeps the entry and
# the checkout): 1.4.0 --prune must refuse, never delete.
say "registry marked revoked (as 1.5.0 writes a revoked entry)"
sed -i 's/"state":"live"/"state":"revoked"/' "$reg"
grep -q '"state":"revoked"' "$reg" || fail "could not mark the entry revoked"
say "1.4.0 hub sync --prune (hub revoked)"
out=$("$old" hub sync --prune 2>&1) || true
echo "$out"
grep -q 'prune_refused' <<<"$out" || fail "1.4.0 did not refuse the prune"
grep -q "\"path\":\"$co\"" "$reg" || fail "1.4.0 dropped or moved the entry"

# --------------------------------------------------------------- verdict
say "checkout byte-identical"
after=$(snapshot)
if [ "$before" != "$after" ]; then
  diff <(echo "$before") <(echo "$after") || true
  fail "the checkout changed"
fi
echo "identical ($(echo "$before" | wc -l) lines of stat+sha256)"
[ -f "$co/wiki/draft.md" ] || fail "draft.md gone"
say "registry before/after the 1.4.0 runs (timestamps and the state edit aside)"
norm() {
  sed 's/"updated_at":"[^"]*",//; s/"state":"revoked"/"state":"live"/' "$1"
}
if diff <(norm "$T/registry.before") <(norm "$reg"); then
  echo "unchanged"
fi
say "PASS"
