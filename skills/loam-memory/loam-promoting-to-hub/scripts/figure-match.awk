# Prints HIT when any number in the second file equals a figure listed in the first.
# Run under LC_ALL=C. Numbers are compared after dropping separators (, _ ' and spaces between
# 3-digit groups, including NBSP and the narrow no-break space) and currency symbols and
# expanding k/m suffixes. A dot is tried as a decimal point and as a thousands separator, and
# the last comma is tried as a decimal point (1.500,00). A suffix glued to a unit (150000MB) also
# yields the unscaled value. Hex ids (whole lowercase words of 7-64 hex digits with a letter a-f)
# and 0x literals are blanked first, so a commit id never matches a figure; USD150000 survives.
function ishex(w) {
  if (w ~ /^0[xX][0-9a-fA-F]+$/) return 1
  return (length(w) >= 7 && length(w) <= 64 && w ~ /^[0-9a-f]+$/ && w ~ /[a-f]/)
}
function unhex(line,    out, w, pre, s, n) {
  out = ""
  while (match(line, /[A-Za-z0-9]+/)) {
    s = RSTART; n = RLENGTH
    w = substr(line, s, n); pre = substr(line, 1, s - 1)
    if (ishex(w)) w = " "
    out = out pre w
    line = substr(line, s + n)
  }
  return out line
}
function put(set, v, mult) { set[sprintf("%.2f", (v + 0) * mult)] = 1 }
function emit(tok, set, nextc,    suf, a, b, c, mult, scaled) {
  gsub(/ /, "", tok)
  suf = tolower(substr(tok, length(tok), 1)); mult = 1; scaled = 0
  if (suf == "k") { mult = 1000; scaled = 1; tok = substr(tok, 1, length(tok) - 1) }
  else if (suf == "m") { mult = 1000000; scaled = 1; tok = substr(tok, 1, length(tok) - 1) }
  a = tok; gsub(/[,_']/, "", a)
  b = a; gsub(/\./, "", b)
  c = tok; gsub(/[._']/, "", c)
  if (match(c, /,[0-9]+$/)) c = substr(c, 1, RSTART - 1) "." substr(c, RSTART + 1)
  gsub(/,/, "", c)
  put(set, a, mult); put(set, b, mult); put(set, c, mult)
  if (scaled && nextc ~ /[A-Za-z]/) { put(set, a, 1); put(set, b, 1); put(set, c, 1) }
}
function scan(line, set,    t, l2, e) {
  gsub(/\302\240|\342\200\257/, " ", line)
  line = unhex(line)
  l2 = line
  while (match(line, /[0-9]+([.,_'][0-9]+)*[kKmM]?/)) {
    t = substr(line, RSTART, RLENGTH); e = RSTART + RLENGTH
    emit(t, set, substr(line, e, 1))
    line = substr(line, e)
  }
  while (match(l2, /[0-9][0-9]?[0-9]?( [0-9][0-9][0-9])+([.,][0-9]+)?[kKmM]?/)) {
    t = substr(l2, RSTART, RLENGTH); e = RSTART + RLENGTH
    emit(t, set, substr(l2, e, 1))
    l2 = substr(l2, e)
  }
}
FILENAME == ARGV[1] { scan($0, deny); next }
{ scan($0, seen); for (k in seen) if (k in deny) { print "HIT"; exit } }
