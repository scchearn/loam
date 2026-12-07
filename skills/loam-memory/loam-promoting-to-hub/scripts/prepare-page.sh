#!/usr/bin/env bash
# Prepare one page for a hub promotion inside an already-created hub worktree.
# Usage: prepare-page.sh --runtime <loam> --tree <hub worktree> --page <source page>
#   --dest <kind/slug.md> --origin <origin> --actor <login> --revision <rev>
#   [--promoted-at 'YYYY-MM-DD HH:MM +HH:MM'] [--summary <text>] [--changed-from <ref>]
#   [--links-out <file>]
# Keeps links that resolve in the hub, flattens the rest (listed in --links-out), strips
# loam:seal and loam:class markers, never copies .seals/, refuses local-only spans, stamps
# provenance (trust tier from `seal tier`), updates index.md and log.md exactly once, then
# lints the tree with the hub, markdown and seals domains and runs `hub scan-paths` (HUB009) over
# the page, index.md and log.md.
# Exit: 0 ok, 2 usage, 3 runtime refused a needed command (run npx @scchearn/loam setup),
#       4 refused content (local-only span, unreadable page), 5 lint findings.
set -u

die() { echo "prepare-page: $1" >&2; exit "${2:-2}"; }

runtime=""; tree=""; page=""; dest=""; origin=""; actor=""; revision=""
promoted_at=""; summary=""; changed_from=""; links_out=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --runtime) runtime="${2:-}"; shift 2 ;;
    --tree) tree="${2:-}"; shift 2 ;;
    --page) page="${2:-}"; shift 2 ;;
    --dest) dest="${2:-}"; shift 2 ;;
    --origin) origin="${2:-}"; shift 2 ;;
    --actor) actor="${2:-}"; shift 2 ;;
    --revision) revision="${2:-}"; shift 2 ;;
    --promoted-at) promoted_at="${2:-}"; shift 2 ;;
    --summary) summary="${2:-}"; shift 2 ;;
    --changed-from) changed_from="${2:-}"; shift 2 ;;
    --links-out) links_out="${2:-}"; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done
for v in runtime tree page dest origin actor revision; do
  [ -n "${!v}" ] || die "missing --${v}"
done
[ -x "$runtime" ] || die "runtime is not executable: run npx @scchearn/loam setup" 3
[ -f "$page" ] || die "no such page: $page" 4
[ -d "$tree/wiki" ] || die "not a hub tree (no wiki/): $tree"
case "$dest" in
  /*|*..*|*.seals*) die "unsafe --dest" ;;
  topics/*.md|entities/*.md|concepts/*.md|analyses/*.md) ;;
  *) die "--dest must be topics|entities|concepts|analyses/<slug>.md" ;;
esac
case "$actor" in *@*|*[[:space:]]*|"") die "actor must be a login, never an email" ;; esac
if [ -z "$promoted_at" ]; then
  promoted_at="$(date '+%Y-%m-%d %H:%M %z' | sed -E 's/([+-][0-9]{2})([0-9]{2})$/\1:\2/')"
fi
day="${promoted_at%% *}"
stem="$(basename "$dest" .md)"

work="$(mktemp -d "${TMPDIR:-/tmp}/loam-prep-XXXXXX")" || die "mktemp failed"
trap 'rm -rf "$work"' EXIT
[ -n "$links_out" ] || links_out="$work/links.txt"
: > "$links_out"

# Trust tier of the source page, from the runtime (never inferred from markers).
# The runtime resolves the wiki from the working directory, so run it from the page's workspace.
page_abs="$(cd "$(dirname "$page")" && pwd)/$(basename "$page")"
ws="$(dirname "$page_abs")"
while [ "$ws" != "/" ] && [ "$(basename "$ws")" != "wiki" ]; do ws="$(dirname "$ws")"; done
[ "$ws" != "/" ] || die "source page is not inside a wiki/ directory" 4
ws="$(dirname "$ws")"
tier_out="$(cd "$ws" && "$runtime" seal tier "$page_abs" 2>&1)"; tier_rc=$?
case "$tier_out" in *Usage:*|*"unknown subcommand"*|*"unknown command"*) die "runtime refused 'seal tier': run npx @scchearn/loam setup" 3 ;; esac
[ "$tier_rc" -eq 0 ] || die "seal tier failed" 4
tier="$(printf '%s' "$tier_out" | head -n1 | sed -E 's/^([a-z]+).*/\1/')"
case "$tier" in asserted|verified|derived) ;; *) die "unexpected tier output" 4 ;; esac

# Split front matter and body.
awk -v fm="$work/fm.txt" -v body="$work/body.txt" '
  NR == 1 && $0 ~ /^---[ \t]*$/ { infm = 1; next }
  infm && $0 ~ /^---[ \t]*$/ { infm = 0; next }
  infm { print > fm; next }
  { print > body }
' "$page"
: >> "$work/fm.txt"; : >> "$work/body.txt"

# Existing hub page: an amend keeps its name and front matter, and appends one stamp.
target="$tree/wiki/$dest"
if [ -f "$target" ]; then
  awk -v fm="$work/basefm.txt" -v body="$work/oldbody.txt" '
    NR == 1 && $0 ~ /^---[ \t]*$/ { infm = 1; next }
    infm && $0 ~ /^---[ \t]*$/ { infm = 0; next }
    infm { print > fm; next }
    { print > body }
  ' "$target"
  : >> "$work/basefm.txt"
else
  # Source front matter is allowlisted: only title, type, tags, created and updated survive
  # (never sources, related, paths, links or an old provenance). Kept values may not carry links or paths.
  awk '
    /^[A-Za-z_][A-Za-z0-9_-]*:/ { key = $0; sub(/:.*/, "", key); keep = (key == "title" || key == "type" || key == "tags" || key == "created" || key == "updated") }
    keep { print }
  ' "$work/fm.txt" > "$work/basefm.txt"
  if grep -Eq '\[\[|\]\(|://|\\|/' "$work/basefm.txt"; then
    die "front matter value carries a link or a path; reword title/type/tags/created/updated" 4
  fi
fi

# Separate the provenance block from the other front matter.
awk -v other="$work/otherfm.txt" -v prov="$work/prov.txt" '
  /^provenance:/ { inprov = 1; next }
  inprov && (/^[ \t]/ || /^-[ \t]/ || /^-$/) { print > prov; next }
  { inprov = 0; print > other }
' "$work/basefm.txt"
: >> "$work/otherfm.txt"; : >> "$work/prov.txt"

# Hub page set for link resolution (wiki-relative path and bare stem).
( cd "$tree/wiki" && find . -name '*.md' -not -path '*/.*' | sed -e 's|^\./||' -e 's|\.md$||' ) > "$work/pages.txt"
echo "${dest%.md}" >> "$work/pages.txt"

awk -v links="$links_out" '
  function flatten(s,   out, rest, w, st, ln, inner, t, alias, h, txt, url, cut, bang) {
    out = ""; rest = s
    while (1) {
      w = index(rest, "[[")
      match(rest, /\[[^][]*\]\([^)]*\)/); st = RSTART; ln = RLENGTH
      if (!w && st == 0) break
      if (w && (st == 0 || w < st)) {
        out = out substr(rest, 1, w - 1); rest = substr(rest, w + 2)
        h = index(rest, "]]")
        if (!h) { out = out "[["; break }
        inner = substr(rest, 1, h - 1); rest = substr(rest, h + 2)
        t = inner; alias = ""
        if (index(t, "|")) { alias = substr(t, index(t, "|") + 1); t = substr(t, 1, index(t, "|") - 1) }
        sub(/#.*/, "", t); sub(/\.md$/, "", t); sub(/\\$/, "", t)
        if (t in known || t == "") out = out "[[" inner "]]"
        else {
          print t >> links
          txt = (alias != "") ? alias : t
          sub(/^.*\//, "", txt)
          out = out txt
        }
      } else {
        bang = (st > 1 && substr(rest, st - 1, 1) == "!")
        out = out substr(rest, 1, st - 1 - bang)
        cut = substr(rest, st, ln); rest = substr(rest, st + ln)
        txt = substr(cut, 2, index(cut, "](") - 2)
        url = substr(cut, index(cut, "](") + 2); sub(/\)$/, "", url)
        t = url; sub(/#.*/, "", t)
        if (url ~ /^[A-Za-z][A-Za-z0-9+.-]*:/ || url ~ /^#/ || url == "") out = out (bang ? "!" : "") cut
        else {
          sub(/^(\.\.?\/)+/, "", t); sub(/\.md$/, "", t)
          if (url ~ /\.md(#.*)?$/ && ((t in known) || (t "" in known))) out = out cut
          else { print url >> links; out = out txt }
        }
      }
    }
    return out rest
  }
  FILENAME == ARGV[1] { known[$0] = 1; n = $0; sub(/^.*\//, "", n); known[n] = 1; next }
  {
    line = $0
    if (match(line, /^ {0,3}(```+|~~~+)/)) {
      c = substr(line, RSTART + RLENGTH - 1, 1)
      if (!infence) { infence = 1; fch = c } else if (c == fch) infence = 0
      print line; next
    }
    if (infence) { print line; next }
    if (line ~ /^[ \t]*<!--[ \t]*\/?loam:(seal|class)[^>]*-->[ \t]*$/) {
      if (line ~ /loam:class[ \t]+c-[^ \t]+[ \t]+local-only/) bad = 1
      next
    }
    print flatten(line)
  }
  END { if (bad) exit 4 }
' "$work/pages.txt" "$work/body.txt" > "$work/newbody.txt"
rc=$?
[ "$rc" -eq 0 ] || die "page contains a local-only span; nothing promoted" 4

# Local-only text must not survive: a local-only span closer left behind means a hand-edited marker.
grep -q 'loam:class[^>]*local-only' "$work/newbody.txt" && die "local-only marker remains" 4

# Title: front matter title, else the first H1, else the slug.
if ! grep -q '^title:' "$work/otherfm.txt"; then
  title="$(grep -m1 '^# ' "$work/newbody.txt" | sed 's/^# *//')"
  [ -n "$title" ] || title="$stem"
  esc="$(printf '%s' "$title" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')"
  printf 'title: "%s"\n' "$esc" >> "$work/otherfm.txt"
fi

mkdir -p "$(dirname "$target")"
{
  echo '---'
  cat "$work/otherfm.txt"
  echo 'provenance:'
  cat "$work/prov.txt"
  echo "  - origin: $origin"
  echo "    revision: $revision"
  echo "    actor: $actor"
  echo "    promoted_at: $promoted_at"
  echo "    trust_tier_at_promotion: $tier"
  echo '---'
  cat "$work/newbody.txt"
} > "$target"

# Index line and log entry, each exactly once.
index="$tree/wiki/index.md"; log="$tree/wiki/log.md"
[ -f "$index" ] || printf '# Index\n' > "$index"
[ -f "$log" ] || printf '# Log\n' > "$log"
if ! grep -Eq "\[\[(${dest%.md}|$stem)([|#\\\\].*)?\]\]" "$index"; then
  [ -z "$(tail -c1 "$index")" ] || echo >> "$index"
  echo "- [[$stem]]${summary:+ — $summary}" >> "$index"
fi
rev12="${revision#uncommitted:}"; rev12="${rev12:0:12}"
heading="## [$day] promote | $stem ($rev12)"
if ! grep -Fxq "$heading" "$log"; then
  [ -z "$(tail -c1 "$log")" ] || echo >> "$log"
  { echo ""; echo "$heading"; echo "Promoted into \`$dest\` (trust tier at promotion: $tier).${summary:+ $summary}"; } >> "$log"
fi

# Lint the prepared tree.
refused() { case "$1" in *Usage:*|*"unknown domain"*|*"invalid --only"*|*"unsupported --only"*) return 0 ;; esac; return 1; }
fail=0
if [ -n "$changed_from" ]; then hubargs=(--changed-from "$changed_from"); else hubargs=(); fi
out="$("$runtime" lint --only hub "${hubargs[@]}" "$tree" 2>&1)"; rc=$?
refused "$out" && die "runtime refused 'lint --only hub': run npx @scchearn/loam setup" 3
[ "$rc" -eq 0 ] || { printf '%s\n' "$out" >&2; fail=1; }
# The changes are not committed yet, so --changed-from (base...HEAD) sees none of them: check the
# files this promotion writes for home-directory paths (HUB009) directly. Hits print tree-relative.
out="$("$runtime" hub scan-paths "$target" "$index" "$log" 2>&1)"; rc=$?
case "$out" in *Usage:*|*"unknown subcommand"*|*"unknown command"*) die "runtime refused 'hub scan-paths': run npx @scchearn/loam setup" 3 ;; esac
case "$rc" in
  0) ;;
  1) printf '%s\n' "${out//"$tree/"/}" >&2; fail=1 ;;
  *) die "hub scan-paths failed on the prepared page" 4 ;;
esac
for domain in markdown seals; do
  out="$("$runtime" lint --only "$domain" "$tree" 2>&1)"; rc=$?
  refused "$out" && die "runtime refused 'lint --only $domain': run npx @scchearn/loam setup" 3
  [ "$rc" -eq 0 ] || { printf '%s\n' "$out" >&2; fail=1; }
done
[ "$fail" -eq 0 ] || die "lint findings on the prepared tree" 5

echo "PREPARED $dest tier=$tier"
[ -s "$links_out" ] && { echo "FLATTENED $(sort -u "$links_out" | wc -l | tr -d ' ') link(s)"; }
exit 0
