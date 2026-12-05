#!/usr/bin/env bash
# Scan new or changed hub code pages for secrets before commit.
# Usage: scan-code-pages.sh <file-or-dir>...
# Exit: 0 clean, 1 finding, 2 gitleaks missing or bad usage. Both non-zero exits block the commit.
set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
config="$here/gitleaks-pinned.toml"

[ "$#" -ge 1 ] || { echo "usage: scan-code-pages.sh <file-or-dir>..." >&2; exit 2; }
command -v gitleaks >/dev/null 2>&1 || {
  echo "BLOCKED: gitleaks is not installed; hub code pages cannot be committed unscanned." >&2
  exit 2
}
[ -f "$config" ] || { echo "BLOCKED: pinned gitleaks config missing: $config" >&2; exit 2; }

# Scan a staged copy from an empty working directory with every .gitleaks* file removed:
# gitleaks reads .gitleaksignore from the scanned tree and the cwd, and --ignore-gitleaks-allow
# keeps inline gitleaks:allow comments from suppressing findings.
empty="$(mktemp -d "${TMPDIR:-/tmp}/loam-scan-XXXXXX")"
trap 'rm -rf "$empty"' EXIT

status=0
n=0
for target in "$@"; do
  [ -e "$target" ] || { echo "BLOCKED: no such path: $target" >&2; exit 2; }
  n=$((n + 1))
  stage="$empty/stage-$n"
  mkdir -p "$stage"
  if [ -d "$target" ]; then cp -R "$target"/. "$stage"/; else cp "$target" "$stage"/; fi \
    || { echo "BLOCKED: copy failed: $target" >&2; exit 2; }
  find "$stage" -name '.gitleaks*' -exec rm -rf {} + 2>/dev/null
  (cd "$empty" && gitleaks dir "$stage" --config "$config" --ignore-gitleaks-allow \
    --gitleaks-ignore-path "$empty/none" --no-banner --redact --exit-code 1 >&2)
  code=$?
  case "$code" in
    0) ;;
    1) status=1 ;;
    *) echo "BLOCKED: gitleaks failed (exit $code)" >&2; exit 2 ;;
  esac
done
exit "$status"
