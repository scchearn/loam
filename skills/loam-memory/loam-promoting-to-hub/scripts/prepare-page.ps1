<#
.SYNOPSIS
Prepare one page for a hub promotion inside an already-created hub worktree.

.DESCRIPTION
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File prepare-page.ps1 `
  -Runtime <loam.exe> -Tree <hub worktree> -Page <source page> -Dest <kind/slug.md> `
  -Origin <origin> -Actor <login> -Revision <rev> [-PromotedAt 'YYYY-MM-DD HH:MM +HH:MM']
  [-Summary <text>] [-ChangedFrom <ref>] [-LinksOut <file>]

Mirrors prepare-page.sh: keeps links that resolve in the hub, flattens the rest (listed in
-LinksOut), strips loam:seal and loam:class markers, never copies .seals/, refuses local-only
spans, stamps provenance (trust tier from `seal tier`), updates index.md and log.md exactly
once, then lints with the hub, markdown and seals domains and runs `hub scan-paths` (HUB009) over
the page, index.md and log.md.
Exit: 0 ok, 2 usage, 3 runtime refused a needed command (run npx @scchearn/loam setup),
4 refused content, 5 lint findings.
#>
param(
    [string]$Runtime, [string]$Tree, [string]$Page, [string]$Dest, [string]$Origin, [string]$Actor,
    [string]$Revision, [string]$PromotedAt = '', [string]$Summary = '', [string]$ChangedFrom = '',
    [string]$LinksOut = ''
)
$ErrorActionPreference = 'Continue'
$utf8 = New-Object System.Text.UTF8Encoding $false
function Die([string]$Message, [int]$Code = 2) { [Console]::Error.WriteLine("prepare-page: $Message"); exit $Code }
# Any unexpected error is a refusal, never a pass.
trap { [Console]::Error.WriteLine("prepare-page: unexpected error: $($_.Exception.Message)"); exit 2 }
function Read-Lines([string]$Path) { if (Test-Path -LiteralPath $Path) { return [System.IO.File]::ReadAllText($Path, $utf8) -split "`r?`n" } else { return @() } }
function Write-Text([string]$Path, [string]$Text) { [System.IO.File]::WriteAllText($Path, $Text, $utf8) }

foreach ($pair in @(@('Runtime', $Runtime), @('Tree', $Tree), @('Page', $Page), @('Dest', $Dest), @('Origin', $Origin), @('Actor', $Actor), @('Revision', $Revision))) {
    if (-not $pair[1]) { Die "missing -$($pair[0])" }
}
if (-not (Test-Path -LiteralPath $Runtime)) { Die 'runtime is not executable: run npx @scchearn/loam setup' 3 }
if (-not (Test-Path -LiteralPath $Page)) { Die "no such page: $Page" 4 }
if (-not (Test-Path -LiteralPath (Join-Path $Tree 'wiki'))) { Die "not a hub tree (no wiki/): $Tree" }
if ($Dest -match '^/' -or $Dest -match '\.\.' -or $Dest -match '\.seals') { Die 'unsafe -Dest' }
if ($Dest -notmatch '^(topics|entities|concepts|analyses)/[^/]+\.md$') { Die '-Dest must be topics|entities|concepts|analyses/<slug>.md' }
if ($Actor -match '@' -or $Actor -match '\s') { Die 'actor must be a login, never an email' }
if (-not $PromotedAt) {
    $PromotedAt = (Get-Date).ToString('yyyy-MM-dd HH:mm') + ' ' + ((Get-Date).ToString('zzz'))
}
$day = $PromotedAt.Split(' ')[0]
$stem = [System.IO.Path]::GetFileNameWithoutExtension($Dest)
if (-not $LinksOut) { $LinksOut = Join-Path ([System.IO.Path]::GetTempPath()) ('loam-links-' + [guid]::NewGuid().ToString('N')) }
Write-Text $LinksOut ''

# Trust tier from the runtime, run from the page's workspace (it resolves the wiki from the cwd).
$pageAbs = (Resolve-Path -LiteralPath $Page).Path
$ws = Split-Path -Parent $pageAbs
while ($ws -and (Split-Path -Leaf $ws) -ne 'wiki') {
    $parent = Split-Path -Parent $ws
    if ($parent -eq $ws -or -not $parent) { $ws = $null; break }
    $ws = $parent
}
if (-not $ws) { Die 'source page is not inside a wiki/ directory' 4 }
$ws = Split-Path -Parent $ws
Push-Location $ws
$tierOut = (& $Runtime seal tier $pageAbs 2>&1 | Out-String)
$tierRc = $LASTEXITCODE
Pop-Location
if ($tierOut -match 'Usage:' -or $tierOut -match 'unknown (sub)?command') { Die "runtime refused 'seal tier': run npx @scchearn/loam setup" 3 }
if ($tierRc -ne 0) { Die 'seal tier failed' 4 }
$tier = ($tierOut -split "`n")[0] -replace '^([a-z]+).*', '$1'
if ($tier -notin @('asserted', 'verified', 'derived')) { Die 'unexpected tier output' 4 }

function Split-Front([string[]]$Lines) {
    $fm = New-Object System.Collections.Generic.List[string]
    $body = New-Object System.Collections.Generic.List[string]
    $state = 0
    for ($i = 0; $i -lt $Lines.Count; $i++) {
        $line = $Lines[$i]
        if ($i -eq 0 -and $line -match '^---\s*$') { $state = 1; continue }
        if ($state -eq 1 -and $line -match '^---\s*$') { $state = 2; continue }
        if ($state -eq 1) { $fm.Add($line) } else { $body.Add($line) }
    }
    if ($body.Count -gt 0 -and $body[$body.Count - 1] -eq '') { $body.RemoveAt($body.Count - 1) }
    return [pscustomobject]@{ Fm = @($fm.ToArray()); Body = @($body.ToArray()) }
}
$src = Split-Front (Read-Lines $Page)
$target = Join-Path (Join-Path $Tree 'wiki') $Dest
if (Test-Path -LiteralPath $target) { $baseFm = (Split-Front (Read-Lines $target)).Fm }
else {
    # Source front matter is allowlisted: only title, type, tags, created and updated survive (never
    # sources, related, paths, links or an old provenance). Kept values may not carry links or paths.
    $kept = New-Object System.Collections.Generic.List[string]
    $keep = $false
    foreach ($line in $src.Fm) {
        if ($line -match '^([A-Za-z_][A-Za-z0-9_-]*):') { $keep = ($Matches[1] -in @('title', 'type', 'tags', 'created', 'updated')) }
        if ($keep) { $kept.Add($line) }
    }
    if (($kept -join "`n") -match '\[\[|\]\(|://|\\|/') { Die 'front matter value carries a link or a path; reword title/type/tags/created/updated' 4 }
    $baseFm = $kept.ToArray()
}

$other = New-Object System.Collections.Generic.List[string]
$prov = New-Object System.Collections.Generic.List[string]
$inProv = $false
foreach ($line in $baseFm) {
    if ($line -match '^provenance:') { $inProv = $true; continue }
    if ($inProv -and ($line -match '^\s' -or $line -match '^-\s' -or $line -eq '-')) { $prov.Add($line); continue }
    $inProv = $false
    $other.Add($line)
}

# Hub page set for link resolution.
$wikiRoot = Join-Path $Tree 'wiki'
$known = @{}
Get-ChildItem -LiteralPath $wikiRoot -Recurse -Filter '*.md' -File | Where-Object { $_.FullName.Substring($wikiRoot.Length) -notmatch '[\\/]\.' } | ForEach-Object {
    $rel = $_.FullName.Substring($wikiRoot.Length + 1).Replace('\', '/') -replace '\.md$', ''
    $known[$rel] = $true
    $known[($rel -split '/')[-1]] = $true
}
$known[($Dest -replace '\.md$', '')] = $true
$known[$stem] = $true
$flattened = New-Object System.Collections.Generic.List[string]

$wikiEval = [System.Text.RegularExpressions.MatchEvaluator]{
    param($m)
    $inner = $m.Groups[1].Value
    $t = $inner; $alias = ''
    $bar = $t.IndexOf('|')
    if ($bar -ge 0) { $alias = $t.Substring($bar + 1); $t = $t.Substring(0, $bar) }
    $t = ($t -replace '#.*$', '') -replace '\.md$', '' -replace '\\$', ''
    if ($t -eq '' -or $known.ContainsKey($t)) { return $m.Value }
    $flattened.Add($t)
    $txt = if ($alias) { $alias } else { $t }
    return ($txt -replace '^.*/', '')
}
$mdEval = [System.Text.RegularExpressions.MatchEvaluator]{
    param($m)
    $bang = $m.Groups[1].Value
    $txt = $m.Groups[2].Value
    $url = $m.Groups[3].Value
    if ($url -match '^[A-Za-z][A-Za-z0-9+.-]*:' -or $url -match '^#' -or $url -eq '') { return $m.Value }
    $t = ($url -replace '#.*$', '') -replace '^(\.\.?/)+', '' -replace '\.md$', ''
    if ($url -match '\.md(#.*)?$' -and $known.ContainsKey($t)) { return $m.Value }
    $flattened.Add($url)
    return $txt
}

$newBody = New-Object System.Collections.Generic.List[string]
$inFence = $false; $fenceChar = ''
foreach ($line in $src.Body) {
    if ($line -match '^ {0,3}(```+|~~~+)') {
        $c = $Matches[1].Substring(0, 1)
        if (-not $inFence) { $inFence = $true; $fenceChar = $c } elseif ($c -eq $fenceChar) { $inFence = $false }
        $newBody.Add($line); continue
    }
    if ($inFence) { $newBody.Add($line); continue }
    if ($line -match '^\s*<!--\s*/?loam:(seal|class)[^>]*-->\s*$') {
        if ($line -match 'loam:class\s+c-\S+\s+local-only') { Die 'page contains a local-only span; nothing promoted' 4 }
        continue
    }
    $out = [regex]::Replace($line, '\[\[([^\]]*)\]\]', $wikiEval)
    $out = [regex]::Replace($out, '(!?)\[([^\]\[]*)\]\(([^)]*)\)', $mdEval)
    $newBody.Add($out)
}
Write-Text $LinksOut (($flattened | Sort-Object -Unique) -join "`n")
if ($newBody -match 'loam:class[^>]*local-only') { Die 'local-only marker remains' 4 }

if (-not ($other | Where-Object { $_ -match '^title:' })) {
    $title = ($newBody | Where-Object { $_ -match '^# ' } | Select-Object -First 1)
    if ($title) { $title = $title -replace '^#\s*', '' } else { $title = $stem }
    $esc = $title.Replace('\', '\\').Replace('"', '\"')
    $other.Add("title: `"$esc`"")
}

$revStrip = $Revision -replace '^uncommitted:', ''
$rev12 = $revStrip.Substring(0, [Math]::Min(12, $revStrip.Length))
$parts = New-Object System.Collections.Generic.List[string]
$parts.Add('---'); foreach ($l in $other) { $parts.Add($l) }
$parts.Add('provenance:'); foreach ($l in $prov) { $parts.Add($l) }
$parts.Add("  - origin: $Origin"); $parts.Add("    revision: $Revision"); $parts.Add("    actor: $Actor")
$parts.Add("    promoted_at: $PromotedAt"); $parts.Add("    trust_tier_at_promotion: $tier"); $parts.Add('---')
foreach ($l in $newBody) { $parts.Add($l) }
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target) | Out-Null
Write-Text $target (($parts -join "`n") + "`n")

# Index line and log entry, each exactly once.
$index = Join-Path $wikiRoot 'index.md'; $log = Join-Path $wikiRoot 'log.md'
if (-not (Test-Path -LiteralPath $index)) { Write-Text $index "# Index`n" }
if (-not (Test-Path -LiteralPath $log)) { Write-Text $log "# Log`n" }
$destNoExt = $Dest -replace '\.md$', ''
$indexText = [System.IO.File]::ReadAllText($index, $utf8)
if ($indexText -notmatch ('\[\[(' + [regex]::Escape($destNoExt) + '|' + [regex]::Escape($stem) + ')([|#\\].*)?\]\]')) {
    if (-not $indexText.EndsWith("`n")) { $indexText += "`n" }
    $line = "- [[$stem]]"; if ($Summary) { $line += " $([char]0x2014) $Summary" }
    Write-Text $index ($indexText + $line + "`n")
}
$heading = "## [$day] promote | $stem ($rev12)"
$logText = [System.IO.File]::ReadAllText($log, $utf8)
if (($logText -split "`r?`n") -notcontains $heading) {
    if (-not $logText.EndsWith("`n")) { $logText += "`n" }
    $entry = "Promoted into ``$Dest`` (trust tier at promotion: $tier)."; if ($Summary) { $entry += " $Summary" }
    Write-Text $log ($logText + "`n" + $heading + "`n" + $entry + "`n")
}

# Lint the prepared tree.
function Test-Refused([string]$Text) { return ($Text -match 'Usage:' -or $Text -match 'unknown domain' -or $Text -match 'invalid --only' -or $Text -match 'unsupported --only') }
$fail = $false
$hubArgs = @('lint', '--only', 'hub')
if ($ChangedFrom) { $hubArgs += @('--changed-from', $ChangedFrom) }
$out = (& $Runtime @hubArgs $Tree 2>&1 | Out-String); $rc = $LASTEXITCODE
if (Test-Refused $out) { Die "runtime refused 'lint --only hub': run npx @scchearn/loam setup" 3 }
if ($rc -ne 0) { [Console]::Error.WriteLine($out); $fail = $true }
# The changes are not committed yet, so --changed-from (base...HEAD) sees none of them: check the
# files this promotion writes for home-directory paths (HUB009) directly. Hits print tree-relative.
$out = (& $Runtime hub scan-paths $target $index $log 2>&1 | Out-String); $rc = $LASTEXITCODE
if ($out -match 'Usage:|unknown subcommand|unknown command') { Die "runtime refused 'hub scan-paths': run npx @scchearn/loam setup" 3 }
if ($rc -eq 1) { [Console]::Error.WriteLine($out.Replace($Tree + [System.IO.Path]::DirectorySeparatorChar, '').Replace($Tree + '/', '')); $fail = $true }
elseif ($rc -ne 0) { Die 'hub scan-paths failed on the prepared page' 4 }
foreach ($domain in @('markdown', 'seals')) {
    $out = (& $Runtime lint --only $domain $Tree 2>&1 | Out-String); $rc = $LASTEXITCODE
    if (Test-Refused $out) { Die "runtime refused 'lint --only $domain': run npx @scchearn/loam setup" 3 }
    if ($rc -ne 0) { [Console]::Error.WriteLine($out); $fail = $true }
}
if ($fail) { Die 'lint findings on the prepared tree' 5 }
Write-Output "PREPARED $Dest tier=$tier"
if ($flattened.Count -gt 0) { Write-Output "FLATTENED $(@($flattened | Sort-Object -Unique).Count) link(s)" }
exit 0
