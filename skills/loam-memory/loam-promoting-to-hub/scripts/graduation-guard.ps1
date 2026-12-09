<#
.SYNOPSIS
Graduation guard: proves nothing commercial crossed into a fresh engagement hub. Fail closed.

.DESCRIPTION
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File graduation-guard.ps1 `
  -Engagement <repo> -Commercial <repo> -Client <dir> -DenyFile <file> [-Text <file>[,<file>]]

Mirrors graduation-guard.sh. -Client is required: the graduating client's folder, relative to the
commercial clone (e.g. clients/<name>) or absolute inside it: a real directory strictly below the
root, with no symlink or junction, `.`, `..` or `.git` on its path, spelled as on disk, and at
least one page below it. Only that folder's own name is exempt: its folder name, and a page
basename or title inside it exactly equal to it. The same name from any other source, including
the deny file, is still banned.
The deny file is required: one restricted name per line (matched
whole, however short) and at least one `figure:<number>` entry (or `figure:none`). Refuses shared
history (any commit object in both repos) and LFS filters; scans the engagement tree, every path
and symlink target, a dump of every git object and the texts for secrets (pinned gitleaks
config), commercial page titles, slugs, folder names, the hub's name, deny entries and
restricted figures. Hits are reported by place, never by value.
Exit 0 clean, 1 refused or finding, 2 tool missing, unreadable input or bad usage.
#>
[CmdletBinding(PositionalBinding = $false)]
param(
    [string]$Engagement = '', [string]$Commercial = '', [string]$Client = '', [string]$DenyFile = '', [string[]]$Text = @(),
    [Parameter(ValueFromRemainingArguments = $true)][string[]]$Rest = @()
)
$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding $false
function Block([string]$Message) { [Console]::Error.WriteLine("BLOCKED: $Message"); exit 2 }
trap { [Console]::Error.WriteLine("BLOCKED: $($_.Exception.Message)"); exit 2 }
Get-ChildItem Env: | Where-Object { $_.Name -like 'GIT_*' } | ForEach-Object { Remove-Item "Env:$($_.Name)" }

$Text = @($Text | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
# A flag given another flag as its value, or a stray argument, stops the run without echoing it.
foreach ($kv in @(@('-Engagement', $Engagement), @('-Commercial', $Commercial), @('-Client', $Client), @('-DenyFile', $DenyFile))) {
    if ($kv[1].StartsWith('--')) { Block "$($kv[0]) needs a value" }
}
foreach ($t in $Text) { if ($t.StartsWith('--')) { Block '-Text needs a value' } }
if (@($Rest).Count -gt 0) { Block 'unexpected argument' }
if (-not $Engagement -or -not $Commercial -or -not $Client -or -not $DenyFile) { Block 'usage: graduation-guard.ps1 -Engagement <repo> -Commercial <repo> -Client <dir> -DenyFile <file> [-Text <file>]' }
$Engagement = $Engagement.TrimEnd('\', '/'); $Commercial = $Commercial.TrimEnd('\', '/')
if (-not (Get-Command gitleaks -ErrorAction SilentlyContinue)) { Block 'gitleaks is not installed; nothing can graduate unscanned.' }
$config = Join-Path $PSScriptRoot 'gitleaks-pinned.toml'
if (-not (Test-Path -LiteralPath $config)) { Block "pinned gitleaks config missing: $config" }
if (-not (Test-Path -LiteralPath $DenyFile -PathType Leaf)) { Block "no such deny file: $DenyFile" }
foreach ($t in $Text) { if (-not (Test-Path -LiteralPath $t -PathType Leaf)) { Block "no such text file: $t" } }
function Invoke-Git([string[]]$GitArgs) { $ErrorActionPreference = 'Continue'; & git --no-replace-objects @GitArgs }
# Native stderr must not become a terminating error under 'Stop'; exit codes are checked explicitly.
function Test-GitRepo([string]$Repo) { $ErrorActionPreference = 'Continue'; & git --no-replace-objects -C $Repo rev-parse --git-dir 2>&1 | Out-Null; return ($LASTEXITCODE -eq 0) }
if (-not (Test-GitRepo $Engagement)) { Block "not a git repo: $Engagement" }
if (-not (Test-GitRepo $Commercial)) { Block "not a git repo: $Commercial" }

function Get-Norm([string]$Value) { return (($Value.ToLowerInvariant()) -replace '[^\p{L}\p{N}]+', ' ').Trim() }
$stop = @('index', 'log', 'readme', 'wiki', 'clients', 'client', 'pages', 'docs', 'notes', 'overview', 'proposal', 'scope')

# The graduating client's folder. Every problem stops here, before any scan; the path is never echoed.
$badClient = '-Client must name a folder strictly inside the commercial clone, with no symlink, .. or .git on its path'
try { $comFull = (Resolve-Path -LiteralPath $Commercial -ErrorAction Stop).Path.TrimEnd('\', '/') } catch { Block 'cannot resolve the commercial clone' }
try {
    if ($Client -match '[\r\n]') { Block $badClient }
    $clientIn = $Client
    if ([System.IO.Path]::IsPathRooted($Client)) {
        # Strip the clone's own prefix (as resolved or as given, when absolute); never join two rooted paths.
        $clientIn = $null
        foreach ($pre in @($comFull, $Commercial)) {
            if ([System.IO.Path]::IsPathRooted($pre) -and $Client.StartsWith($pre, [System.StringComparison]::OrdinalIgnoreCase) -and $Client.Substring($pre.Length) -match '^[\\/]') {
                $clientIn = $Client.Substring($pre.Length); break
            }
        }
        if ($null -eq $clientIn) { Block $badClient }
    }
    $segs = @($clientIn -split '[\\/]' | Where-Object { $_ -ne '' })
    while ($segs.Count -gt 1 -and $segs[0] -eq '.') { $segs = @($segs[1..($segs.Count - 1)]) }
    if ($segs.Count -eq 0) { Block $badClient }
    foreach ($s in $segs) { if ($s -eq '.' -or $s -eq '..' -or $s -ieq '.git') { Block $badClient } }
    # Each segment must exist exactly as spelled on disk (a case-insensitive file system would
    # otherwise accept another spelling that matches no commercial page path), and no prefix may
    # be a reparse point (symlink or junction) or anything but a directory.
    $clientFull = $comFull
    foreach ($s in $segs) {
        $names = @([System.IO.Directory]::GetFileSystemEntries($clientFull) | ForEach-Object { [System.IO.Path]::GetFileName($_) })
        if ($names -cnotcontains $s) { Block $badClient }
        $clientFull = [System.IO.Path]::Combine($clientFull, $s)
        if (([int][System.IO.File]::GetAttributes($clientFull) -band [int][System.IO.FileAttributes]::ReparsePoint) -ne 0) { Block $badClient }
        if (-not [System.IO.Directory]::Exists($clientFull)) { Block $badClient }
    }
} catch { Block $badClient }
$clientRel = $segs -join '/'
$hasPage = $false
try {
    foreach ($pg in @(Get-ChildItem -LiteralPath $clientFull -Recurse -Force -File -Filter '*.md' -ErrorAction Stop)) {
        if ($pg.FullName.Substring($clientFull.Length) -notmatch '(^|[\\/])\.git([\\/]|$)') { $hasPage = $true; break }
    }
} catch { Block 'listing the client folder failed' }
if (-not $hasPage) { Block '-Client names a folder with no commercial page below it' }

# Run git and write its raw stdout to a file (no console re-encoding of binary content).
function Save-GitOutput([string[]]$GitArgs, [string]$Path) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = 'git'; $psi.UseShellExecute = $false; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true
    $psi.Arguments = (@('--no-replace-objects') + $GitArgs | ForEach-Object { '"' + ($_ -replace '"', '\"') + '"' }) -join ' '
    $p = [System.Diagnostics.Process]::Start($psi)
    $errTask = $p.StandardError.ReadToEndAsync()
    $out = [System.IO.File]::Create($Path)
    try { $p.StandardOutput.BaseStream.CopyTo($out) } finally { $out.Dispose() }
    $errTask.Wait()
    $p.WaitForExit()
    if ($p.ExitCode -ne 0) { Block "git $($GitArgs[0..2] -join ' ') failed" }
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ('loam-grad-' + [guid]::NewGuid().ToString('N'))
$empty = Join-Path $work 'empty'; $tree = Join-Path $work 'tree'; $stage = Join-Path $work 'stage'; $dumpdir = Join-Path $work 'dumpdir'
New-Item -ItemType Directory -Force -Path $empty, $tree, $stage, $dumpdir -ErrorAction Stop | Out-Null
$none = Join-Path $work 'none'; [System.IO.File]::WriteAllText($none, '', $utf8)
$status = 0
try {
    # 1. Shared history: any commit object present in both repositories, reachable or not.
    function Get-CommitIds([string]$Repo) {
        $ids = New-Object System.Collections.Generic.HashSet[string]
        $lines = Invoke-Git @('-C', $Repo, 'cat-file', '--batch-all-objects', '--batch-check=%(objecttype) %(objectname)')
        if ($LASTEXITCODE -ne 0) { Block "listing objects failed in $Repo" }
        foreach ($l in $lines) { if ($l -like 'commit *') { [void]$ids.Add($l.Substring(7)) } }
        return , $ids
    }
    $engIds = Get-CommitIds $Engagement
    $comIds = Get-CommitIds $Commercial
    foreach ($id in $engIds) { if ($comIds.Contains($id)) { [Console]::Error.WriteLine('REFUSED: the engagement repo shares history with the commercial hub; create it empty.'); exit 1 } }

    # Materialize the tree without .git; an unreadable file stops the run.
    $engFull = (Resolve-Path -LiteralPath $Engagement).Path.TrimEnd('\', '/')
    $paths = New-Object System.Collections.Generic.List[string]
    Get-ChildItem -LiteralPath $engFull -Recurse -Force -ErrorAction Stop | Where-Object { $_.FullName.Substring($engFull.Length) -notmatch '^[\\/]\.git([\\/]|$)' } | ForEach-Object {
        $rel = $_.FullName.Substring($engFull.Length).TrimStart('\', '/')
        $paths.Add($rel)
        if ($_.LinkType -eq 'SymbolicLink') { foreach ($tg in @($_.Target)) { $paths.Add([string]$tg) } }
        elseif (-not $_.PSIsContainer) {
            $dest = Join-Path $tree $rel
            New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) -ErrorAction Stop | Out-Null
            Copy-Item -LiteralPath $_.FullName -Destination $dest -ErrorAction Stop
        }
    }
    $staged = Invoke-Git @('-C', $Engagement, 'ls-files', '--stage'); if ($LASTEXITCODE -ne 0) { Block 'ls-files failed' }
    foreach ($l in $staged) { $paths.Add([string]$l) }
    $pathsText = ($paths -join "`n")
    # Plain names for the figure check: no modes or ids from the staged listing.
    $lsz = Join-Path $work 'lsfiles.raw'
    Save-GitOutput @('-C', $Engagement, 'ls-files', '-z') $lsz
    $plain = New-Object System.Collections.Generic.List[string]
    foreach ($rel in $paths) { if ($staged -notcontains $rel) { $plain.Add($rel) } }
    foreach ($nm in ($utf8.GetString([System.IO.File]::ReadAllBytes($lsz)) -split [string][char]0)) { if ($nm) { $plain.Add($nm) } }
    $pathsFig = ($plain -join "`n")

    # Dump of every git object: header lines dropped, NUL becomes a newline so tree entry names are text.
    $raw = Join-Path $work 'dump.raw'
    Save-GitOutput @('-C', $Engagement, 'cat-file', '--batch-all-objects', '--batch') $raw
    # Parse the batch stream: <oid> <type> <size>, the body, a newline. The full dump keeps every
    # body for the name check and gitleaks; the figure view has no modes, ids or timestamps:
    # blob contents, commit and tag messages, identities without time, and tree entry names.
    $bytes = [System.IO.File]::ReadAllBytes($raw)
    $latin = [System.Text.Encoding]::GetEncoding(28591)
    $fullSb = New-Object System.Text.StringBuilder
    $figSb = New-Object System.Text.StringBuilder
    $pos = 0
    while ($pos -lt $bytes.Length) {
        $nl = [Array]::IndexOf($bytes, [byte]10, $pos)
        if ($nl -lt 0) { Block 'object dump is malformed' }
        $hdr = $latin.GetString($bytes, $pos, $nl - $pos).Split(' ')
        if ($hdr.Count -ne 3) { Block 'object dump is malformed' }
        $size = [int]$hdr[2]; $start = $nl + 1
        if ($start + $size -gt $bytes.Length) { Block 'object dump is truncated' }
        $body = $utf8.GetString($bytes, $start, $size).Replace([string][char]0, "`n")
        [void]$fullSb.Append($body).Append("`n")
        if ($hdr[1] -eq 'blob') { [void]$figSb.Append($body).Append("`n") }
        elseif ($hdr[1] -eq 'commit' -or $hdr[1] -eq 'tag') {
            foreach ($l in ($body -split "`n")) {
                if ($l -match '^(tree|parent|object|type) [0-9a-f]+\r?$') { continue }
                [void]$figSb.Append(($l -replace '^((?:author|committer|tagger) .*) [0-9]+ [+-][0-9]{4}\r?$', '$1')).Append("`n")
            }
        }
        $pos = $start + $size + 1
    }
    Remove-Item -LiteralPath $raw -Force -ErrorAction Stop
    $revNames = Invoke-Git @('-C', $Engagement, 'rev-list', '--objects', '--all'); if ($LASTEXITCODE -ne 0) { Block 'rev-list failed' }
    foreach ($l in $revNames) { [void]$figSb.Append(([string]$l -replace '^[0-9a-f]+ ?', '')).Append("`n") }
    $dump = $fullSb.ToString(); $figDump = $figSb.ToString()
    [System.IO.File]::WriteAllText((Join-Path $dumpdir 'objects.txt'), $dump, $utf8)

    # LFS pointers hide content from every scan: refuse.
    $lfs = $dump.Contains('filter=lfs')
    Get-ChildItem -LiteralPath $tree -Recurse -Force -File -Filter '.gitattributes' -ErrorAction Stop | ForEach-Object {
        if ([System.IO.File]::ReadAllText($_.FullName, $utf8).Contains('filter=lfs')) { $lfs = $true }
    }
    if ($lfs) { [Console]::Error.WriteLine('REFUSED: filter=lfs is used; pointers hide content from the scan.'); exit 1 }

    $n = 0; $texts = @{}
    foreach ($t in $Text) { $n++; Copy-Item -LiteralPath $t -Destination (Join-Path $stage "text-$n.txt") -ErrorAction Stop; $texts["text-$n.txt"] = [System.IO.File]::ReadAllText($t, $utf8) }

    # 2. Secrets: tree, object dump, texts.
    function Invoke-Leaks([string]$Dir, [string]$Where) {
        $ErrorActionPreference = 'Continue'
        Push-Location $empty
        try {
            & gitleaks dir $Dir --config $config --ignore-gitleaks-allow --gitleaks-ignore-path $none --no-banner --redact --exit-code 1 2>&1 | ForEach-Object { [Console]::Error.WriteLine($_) }
            $code = $LASTEXITCODE
        } finally { Pop-Location }
        if ($code -eq 1) { [Console]::Error.WriteLine("FINDING: gitleaks reported a secret in the $Where"); $script:status = 1 }
        elseif ($code -ne 0) { Block "gitleaks failed on the $Where" }
    }
    Invoke-Leaks $tree 'tree'
    Invoke-Leaks $dumpdir 'git objects'
    if ($n -gt 0) { Invoke-Leaks $stage 'texts' }

    # 3. Terms. Commercial names need 4+ characters and are not structural words; deny-file entries
    #    are always taken whole.
    $terms = New-Object System.Collections.Generic.HashSet[string]
    $sterms = New-Object System.Collections.Generic.HashSet[string]
    $script:skipped = 0
    # True when Add-Term would keep a normalized value as a commercial name.
    function Test-Strict([string]$Value) { return ($Value -and $stop -notcontains $Value -and $Value.Length -ge 4) }
    # A short or structural client name is never a term, so there is nothing to exempt.
    $cname = Get-Norm $segs[-1]
    $cnameStrict = Test-Strict $cname
    $exempted = $false
    # True when a value normalizes to the client folder's own name.
    function Test-CName([string]$Value) { return ($cnameStrict -and ((Get-Norm $Value) -ceq $cname)) }
    function Add-Term([string]$Value, [bool]$Strict) {
        $t = Get-Norm $Value
        if (-not $t) { if ($Strict) { return }; Block 'a deny-file entry has no letters or digits' }
        if ($Strict -and -not (Test-Strict $t)) { $script:skipped++; return }
        [void]$terms.Add(" $t ")
        if ($t.Contains(' ')) { $sq = $t.Replace(' ', ''); if ($sq.Length -ge 6) { [void]$sterms.Add($sq) } }
    }
    function Get-Leaf([string]$Value) { return (($Value.TrimEnd('/', '\') -split '[/\\:]')[-1]) }
    $pages = @(Get-ChildItem -LiteralPath $comFull -Recurse -Force -File -Filter '*.md' -ErrorAction Stop | Where-Object { $_.FullName.Substring($comFull.Length) -notmatch '^[\\/]\.git([\\/]|$)' })
    if ($pages.Count -eq 0) { Block "no commercial pages found in $Commercial; check -Commercial" }
    foreach ($pg in $pages) {
        $rel = $pg.FullName.Substring($comFull.Length).TrimStart('\', '/')
        $own = $rel.Replace('\', '/').StartsWith($clientRel + '/', [System.StringComparison]::Ordinal)
        $b = [System.IO.Path]::GetFileNameWithoutExtension($rel)
        if ($own -and (Test-CName $b)) { $exempted = $true } else { Add-Term $b $true }
        $d = Split-Path -Parent $rel
        while ($d) {
            if ($cnameStrict -and $d.Replace('\', '/') -ceq $clientRel) { $exempted = $true } else { Add-Term (Split-Path -Leaf $d) $true }
            $d = Split-Path -Parent $d
        }
        $fm = $false; $first = $true
        foreach ($line in [System.IO.File]::ReadAllLines($pg.FullName, $utf8)) {
            if ($first -and $line -eq '---') { $fm = $true; $first = $false; continue }
            $first = $false
            if ($fm -and $line -eq '---') { $fm = $false; continue }
            $title = $null
            if ($fm -and $line -match '^title:\s*(.*)$') { $title = $Matches[1].Trim().Trim('"', "'") }
            elseif (-not $fm -and $line -match '^# (.*)$') { $title = $Matches[1] }
            else { continue }
            if ($own -and (Test-CName $title)) { $exempted = $true } else { Add-Term $title $true }
            if (-not $fm) { break }
        }
    }
    # Backstop: the path checks above should make this unreachable.
    if ($cnameStrict -and -not $exempted) { Block 'the client folder matched no commercial page path; pass it as spelled on disk' }
    if ($exempted) { [Console]::Error.WriteLine("NOTE: the graduating client's own name was exempt.") }
    Add-Term (Get-Leaf $comFull) $true
    $cr = (Invoke-Git @('-C', $Commercial, 'remote', 'get-url', 'origin') 2>$null)
    if ($LASTEXITCODE -eq 0 -and $cr) { $cr = $cr -replace '\.git$', ''; Add-Term (Get-Leaf $cr) $true; Add-Term ($cr -replace '^[a-z]+://', '') $true }
    $figures = @(); $haveFig = $false
    foreach ($line in ([System.IO.File]::ReadAllText($DenyFile, $utf8) -split "`r?`n")) {
        if ($line.Trim() -eq '' -or $line -match '^\s*#') { continue }
        if ($line -match '^figure:\s*(.*)$') {
            $haveFig = $true; $v = $Matches[1].Trim()
            if ($v.ToLowerInvariant() -ne 'none') { $figures += $v }
        } else { Add-Term $line $false }
    }
    if (-not $haveFig) { Block 'the deny file needs at least one figure: entry (or figure:none)' }
    if ($terms.Count -eq 0) { Block 'no terms to check; refusing to report clean' }
    if ($script:skipped -gt 0) { [Console]::Error.WriteLine("NOTE: $($script:skipped) short or structural commercial names were not checked.") }

    function Get-Candidates([string]$Value) {
        $set = @{}
        $inv = [System.Globalization.CultureInfo]::InvariantCulture
        $Value = $Value -replace '[\u00A0\u202F]', ' '
            $Value = [regex]::Replace($Value, '(?<![A-Za-z0-9])(?:0[xX][0-9a-fA-F]+|(?=[0-9a-f]*[a-f])[0-9a-f]{7,64})(?![A-Za-z0-9])', ' ')
        function Add-Value([string]$Text, [double]$Mult) {
            $d = 0.0
            if ([double]::TryParse($Text, [System.Globalization.NumberStyles]::Float, $inv, [ref]$d)) {
                $set[([string]::Format($inv, '{0:F2}', $d * $Mult))] = $true
            }
        }
        $tokens = @()
        foreach ($m in [regex]::Matches($Value, "[0-9]+(?:[.,_'][0-9]+)*[kKmM]?")) { $tokens += , @($m.Value, ($m.Index + $m.Length)) }
        foreach ($m in [regex]::Matches($Value, '[0-9]{1,3}(?: [0-9]{3})+(?:[.,][0-9]+)?[kKmM]?')) { $tokens += , @($m.Value, ($m.Index + $m.Length)) }
        foreach ($tk in $tokens) {
            $tok = ($tk[0] -replace ' ', ''); $mult = 1; $scaled = $false
            $nextc = if ($tk[1] -lt $Value.Length) { $Value.Substring($tk[1], 1) } else { '' }
            $suf = $tok.Substring($tok.Length - 1).ToLowerInvariant()
            if ($suf -eq 'k') { $mult = 1000; $scaled = $true; $tok = $tok.Substring(0, $tok.Length - 1) }
            elseif ($suf -eq 'm') { $mult = 1000000; $scaled = $true; $tok = $tok.Substring(0, $tok.Length - 1) }
            $a = $tok -replace "[,_']", ''
            $b = $a -replace '\.', ''
            $c = $tok -replace "[._']", ''
            $c = $c -replace ',([0-9]+)$', '.$1'
            $c = $c -replace ',', ''
            foreach ($v in @($a, $b, $c)) {
                Add-Value $v $mult
                if ($scaled -and $nextc -match '[A-Za-z]') { Add-Value $v 1 }
            }
        }
        return $set
    }
    $denySet = @{}
    foreach ($fig in $figures) { foreach ($k in (Get-Candidates $fig).Keys) { $denySet[$k] = $true } }

    function Test-Source([string]$Label, [string]$Body, [string]$FigBody = '') {
        if (-not $PSBoundParameters.ContainsKey('FigBody')) { $FigBody = $Body }
        $norm = Get-Norm $Body
        $padded = " $norm "
        foreach ($t in $terms) {
            if ($padded.Contains($t)) { [Console]::Error.WriteLine("FINDING: commercial title, slug or restricted name present in $Label"); $script:status = 1; break }
        }
        if ($sterms.Count -gt 0) {
            $sq = $norm.Replace(' ', '')
            foreach ($t in $sterms) {
                if ($sq.Contains($t)) { [Console]::Error.WriteLine("FINDING: commercial title, slug or restricted name present in $Label (spaces removed)"); $script:status = 1; break }
            }
        }
        if ($denySet.Count -gt 0) {
            foreach ($k in (Get-Candidates $FigBody).Keys) {
                if ($denySet.ContainsKey($k)) { [Console]::Error.WriteLine("FINDING: restricted figure present in $Label"); $script:status = 1; break }
            }
        }
    }
    # A file's own path may hold a term: label it by number then (the path check reports the name).
    function Test-LabelHit([string]$Label) {
        $padded = " $(Get-Norm $Label) "
        foreach ($t in $terms) { if ($padded.Contains($t)) { return $true } }
        $sq = $padded.Replace(' ', '')
        foreach ($t in $sterms) { if ($sq.Contains($t)) { return $true } }
        if ($denySet.Count -gt 0) { foreach ($k in (Get-Candidates $Label).Keys) { if ($denySet.ContainsKey($k)) { return $true } } }
        return $false
    }
    $fileNo = 0
    foreach ($tf in @(Get-ChildItem -LiteralPath $tree -Recurse -Force -File -ErrorAction Stop)) {
        $fileNo++
        $label = $tf.FullName.Substring($tree.Length).TrimStart('\', '/')
        if (Test-LabelHit $label) { $label = "tree file #$fileNo" }
        Test-Source $label ([System.IO.File]::ReadAllText($tf.FullName, $utf8))
    }
    Test-Source 'paths and symlink targets' $pathsText $pathsFig
    Test-Source 'git objects' $dump $figDump
    foreach ($k in $texts.Keys) { Test-Source $k $texts[$k] }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
if ($status -eq 0) { Write-Output 'GRADUATION CLEAN' }
exit $status
