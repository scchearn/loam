<#
.SYNOPSIS
Pre-push scan for a promotion branch. Fail closed.

.DESCRIPTION
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scan-promotion.ps1 `
  -Runtime <loam.exe> -Repo <worktree> -Base <ref> [-Text <file>[,<file>]] [-Branch <name>] [-DenyFile <file>] [-SourceRepo <dir>]

Mirrors scan-promotion.sh: gitleaks (pinned config) over Base..HEAD and the PR text and branch
name, then restricted names and figures (`figure:<number>` entries, compared after dropping
separators, currency symbols and k/m suffixes) over the diff, commit messages, PR text and
branch name, then `<Runtime> hub scan-paths` (HUB009 home-directory paths) over the PR text,
branch name and commit messages; a runtime without it blocks. Exit 0 clean, 1 finding, 2 tool
missing, refused runtime or bad usage.
#>
param([string]$Runtime, [string]$Repo, [string]$Base, [string[]]$Text = @(), [string]$Branch = '', [string]$DenyFile = '', [string]$SourceRepo = '')
$ErrorActionPreference = 'Continue'
$utf8 = New-Object System.Text.UTF8Encoding $false
function Block([string]$Message) { [Console]::Error.WriteLine("BLOCKED: $Message"); exit 2 }
trap { [Console]::Error.WriteLine("BLOCKED: $($_.Exception.Message)"); exit 2 }
Get-ChildItem Env: | Where-Object { $_.Name -like 'GIT_*' } | ForEach-Object { Remove-Item "Env:$($_.Name)" }

# Lists may arrive comma-joined when this script is started with -File.
$Text = @($Text | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
if (-not $Runtime -or -not $Repo -or -not $Base) { Block 'usage: scan-promotion.ps1 -Runtime <loam.exe> -Repo <dir> -Base <ref> [-Text <file>] [-Branch <name>] [-DenyFile <file>]' }
if (-not (Test-Path -LiteralPath $Runtime -PathType Leaf)) { Block 'runtime not found: run npx @scchearn/loam setup' }
if (-not (Get-Command gitleaks -ErrorAction SilentlyContinue)) { Block 'gitleaks is not installed; nothing can be pushed unscanned.' }
$config = Join-Path $PSScriptRoot 'gitleaks-pinned.toml'
if (-not (Test-Path -LiteralPath $config)) { Block "pinned gitleaks config missing: $config" }
if ($DenyFile -and -not (Test-Path -LiteralPath $DenyFile)) { Block "no such deny file: $DenyFile" }
foreach ($t in $Text) { if (-not (Test-Path -LiteralPath $t)) { Block "no such text file: $t" } }

$headSha = (& git -C $Repo rev-parse HEAD 2>$null); if ($LASTEXITCODE -ne 0) { Block "not a git repo: $Repo" }
$baseSha = (& git -C $Repo rev-parse "$Base^{commit}" 2>$null); if ($LASTEXITCODE -ne 0) { Block "cannot resolve base: $Base" }

$work = Join-Path ([System.IO.Path]::GetTempPath()) ('loam-pscan-' + [guid]::NewGuid().ToString('N'))
$empty = Join-Path $work 'empty'; $stage = Join-Path $work 'stage'
New-Item -ItemType Directory -Force -Path $empty, $stage | Out-Null
$none = Join-Path $work 'none'; [System.IO.File]::WriteAllText($none, '', $utf8)
$status = 0
try {
    Push-Location $empty
    & gitleaks git $Repo --log-opts "$baseSha..$headSha" --config $config --ignore-gitleaks-allow --gitleaks-ignore-path $none --no-banner --redact --exit-code 1 2>&1 | ForEach-Object { [Console]::Error.WriteLine($_) }
    $code = $LASTEXITCODE
    Pop-Location
    if ($code -eq 1) { [Console]::Error.WriteLine('FINDING: gitleaks reported a secret in the commits'); $status = 1 } elseif ($code -ne 0) { Block 'gitleaks failed on the commits' }

    $n = 0
    $sources = @{}
    foreach ($t in $Text) { $n++; Copy-Item -LiteralPath $t -Destination (Join-Path $stage "text-$n.txt"); $sources["text-$n.txt"] = [System.IO.File]::ReadAllText($t, $utf8) }
    if ($Branch) { [System.IO.File]::WriteAllText((Join-Path $stage 'branch.txt'), "$Branch`n", $utf8); $sources['branch.txt'] = "$Branch`n" }
    Push-Location $empty
    & gitleaks dir $stage --config $config --ignore-gitleaks-allow --gitleaks-ignore-path $none --no-banner --redact --exit-code 1 2>&1 | ForEach-Object { [Console]::Error.WriteLine($_) }
    $code = $LASTEXITCODE
    Pop-Location
    if ($code -eq 1) { [Console]::Error.WriteLine('FINDING: gitleaks reported a secret in the PR text or branch name'); $status = 1 } elseif ($code -ne 0) { Block 'gitleaks failed on the PR text' }

    $entries = @()
    if ($DenyFile) { $entries += [System.IO.File]::ReadAllText($DenyFile, $utf8) -split "`r?`n" }
    if ($SourceRepo) {
        $sr = (& git -C $SourceRepo remote get-url origin 2>$null)
        if ($LASTEXITCODE -eq 0 -and $sr) {
            # Same host/path normalisation as scan-promotion.sh.
            $sr = "$sr".Trim() -replace '^[a-z][a-z0-9+.-]*://', '' -replace '^[^/@]*@', '' -replace '^([^/:]+):[0-9]+/', '$1/' -replace '^([^/:]+):', '$1/'
            $sr = $sr -replace '/+$', '' -replace '\.git$', '' -replace '^ssh\.dev\.azure\.com/v3/([^/]+)/([^/]+)/([^/]+)$', 'dev.azure.com/$1/$2/_git/$3'
            $entries += $sr
        }
    }
    if ($entries.Count -gt 0) {
        $terms = @($entries | Where-Object { $_.Trim() -ne '' -and $_ -notmatch '^\s*#' -and $_ -notmatch '^figure:' })
        $figures = @($entries | Where-Object { $_ -match '^figure:' } | ForEach-Object { ($_ -replace '^figure:\s*', '').Trim() })
        $sources['diff'] = ((& git -C $Repo diff "$baseSha..$headSha") -join "`n"); if ($LASTEXITCODE -ne 0) { Block 'git diff failed' }
        $sources['commits'] = ((& git -C $Repo log --format=%B "$baseSha..$headSha") -join "`n"); if ($LASTEXITCODE -ne 0) { Block 'git log failed' }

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
            foreach ($m in [regex]::Matches($Value, "[0-9]+(?:[.,_'][0-9]+)*[kKmM]?")) { $tokens += , @($m.Value, $m.Index + $m.Length) }
            foreach ($m in [regex]::Matches($Value, '[0-9]{1,3}(?: [0-9]{3})+(?:[.,][0-9]+)?[kKmM]?')) { $tokens += , @($m.Value, $m.Index + $m.Length) }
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
        foreach ($label in $sources.Keys) {
            $body = $sources[$label]
            foreach ($term in $terms) {
                if ($body.IndexOf($term.Trim(), [System.StringComparison]::OrdinalIgnoreCase) -ge 0) { [Console]::Error.WriteLine("FINDING: restricted name present in $label"); $status = 1; break }
            }
            if ($denySet.Count -gt 0) {
                foreach ($k in (Get-Candidates $body).Keys) {
                    if ($denySet.ContainsKey($k)) { [Console]::Error.WriteLine("FINDING: restricted figure present in $label"); $status = 1; break }
                }
            }
        }
    }

    # Home-directory paths (HUB009) over the PR text, branch name and commit messages. A runtime older
    # than 1.4.0 answers `hub scan-paths` with `Usage:` and exit 1 (the code of a finding), so check the
    # text first. Scan output is never echoed: it names temp files, and the label is enough.
    $paths = Join-Path $work 'paths'
    New-Item -ItemType Directory -Force -Path $paths | Out-Null
    $messages = ((& git -C $Repo log --format=%B "$baseSha..$headSha") -join "`n"); if ($LASTEXITCODE -ne 0) { Block 'git log failed' }
    [System.IO.File]::WriteAllText((Join-Path $paths 'commit-messages'), "$messages`n", $utf8)
    Get-ChildItem -LiteralPath $stage -File | ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination $paths }
    foreach ($file in @(Get-ChildItem -LiteralPath $paths -File | Sort-Object Name)) {
        $out = (& $Runtime hub scan-paths $file.FullName 2>&1 | Out-String)
        $code = $LASTEXITCODE
        if ($out -match 'Usage:|unknown subcommand|unknown command') { Block "runtime refused 'hub scan-paths': run npx @scchearn/loam setup" }
        if ($code -eq 1) { [Console]::Error.WriteLine("FINDING: local home path in $($file.Name)"); $status = 1 }
        elseif ($code -ne 0) { Block "hub scan-paths failed on $($file.Name)" }
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
if ($status -eq 0) { Write-Output 'SCAN CLEAN' }
exit $status
