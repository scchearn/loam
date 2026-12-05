#!/usr/bin/env bash
# Print the opaque stamp origin for a non-org source: <tier>:<12 hex>, the first 12 hex of
# sha256(<per-machine salt> LF <normalized source repository identity>).
# Usage: origin-id.sh --tier engagement|restricted|client-shared|local --source-repo <dir>
# The salt is created once (mode 0600) at <config dir>/promotion-origin-salt, where the config dir
# is resolved like the runtime does: $LOAM_CONFIG_DIR, else the platform config dir plus /loam
# (macOS ~/Library/Application Support/loam, otherwise $XDG_CONFIG_HOME or ~/.config, then /loam). A `local` source is stamped
# as `restricted` (the stamp grammar has no `local` origin). The identity is the origin remote
# (scheme, credentials, `.git` and case dropped), or the repository top-level path with no remote.
# Exit: 0 printed, 2 usage or no repository.
set -u
die() { echo "origin-id: $1" >&2; exit 2; }
tier=""; repo=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --tier) tier="${2:-}"; shift 2 ;;
    --source-repo) repo="${2:-}"; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done
case "$tier" in local) tier=restricted ;; engagement|restricted|client-shared) ;; *) die "--tier must be engagement, restricted, client-shared or local" ;; esac
[ -n "$repo" ] || die "missing --source-repo"
g() { env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES -u GIT_COMMON_DIR git "$@"; }
top="$(g -C "$repo" rev-parse --show-toplevel 2>/dev/null)" || die "not a git repository"
identity="$(g -C "$top" remote get-url origin 2>/dev/null || true)"
[ -n "$identity" ] || identity="$top"
identity="$(printf '%s' "$identity" | tr '[:upper:]' '[:lower:]' | sed -E 's|^[a-z+.-]+://||; s|^[^/@]*@||; s|^([^/:]+):([^0-9/])|\1/\2|; s|/+$||; s|\.git$||')"

if [ -n "${LOAM_CONFIG_DIR:-}" ]; then dir="$LOAM_CONFIG_DIR"
elif [ "$(uname -s)" = "Darwin" ]; then dir="$HOME/Library/Application Support/loam"
else dir="${XDG_CONFIG_HOME:-$HOME/.config}/loam"; fi
salt_file="$dir/promotion-origin-salt"
if [ ! -s "$salt_file" ]; then
  mkdir -p "$dir" || die "cannot create $dir"
  tmp="$(umask 077; mktemp "$dir/.salt-XXXXXX")" || die "cannot create salt"
  head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$tmp"
  chmod 600 "$tmp"
  # First writer wins, so concurrent runs agree.
  ln "$tmp" "$salt_file" 2>/dev/null || true
  rm -f "$tmp"
fi
chmod 600 "$salt_file" 2>/dev/null || die "cannot restrict the salt file to mode 0600"
[ -n "$(find "$salt_file" -perm 600 2>/dev/null)" ] || die "salt file is not mode 0600"
salt="$(cat "$salt_file")"
[ -n "$salt" ] || die "empty salt file"
if command -v sha256sum >/dev/null 2>&1; then h="$(printf '%s\n%s' "$salt" "$identity" | sha256sum)"; else h="$(printf '%s\n%s' "$salt" "$identity" | shasum -a 256)"; fi
printf '%s:%s\n' "$tier" "$(printf '%s' "$h" | cut -c1-12)"
