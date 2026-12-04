<#
.SYNOPSIS
Rebase a promotion branch onto the hub's current default branch, re-applying index lines and
log entries exactly once.

.DESCRIPTION
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File reapply.ps1 `
  -Clone <hub clone> -Branch promote/<name> [-DefaultBranch main] [-Runtime <loam.exe>] [-DenyFile <file>] [-SourceRepo <dir>] [-Push]

Without -Push this is a dry run: it rebases, lints (hub, markdown, seals with -Runtime) and rescans in the
temporary worktree, then discards everything; only -Push updates the remote branch.

Mirrors reapply.sh: works in a temporary worktree, resolves index.md and log.md conflicts by
keeping upstream and appending only the branch's lines (index) or entries (log) upstream
lacks, aborts on any other conflict (exit 6, nothing changed), and fails on duplicates (7).
Exit: 0 ok, 2 usage/tool, 5 scan or lint finding, 6 unresolved conflict, 7 duplicate.
#>
param([string]$Clone, [string]$Branch, [string]$DefaultBranch = '', [string]$Runtime = '', [switch]$Push, [string]$DenyFile = '', [string]$SourceRepo = '')
$ErrorActionPreference = 'Continue'
$utf8 = New-Object System.Text.UTF8Encoding $false
Get-ChildItem Env: | Where-Object { $_.Name -like 'GIT_*' } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
$env:GIT_TERMINAL_PROMPT = '0'
$here = $PSScriptRoot
$work = Join-Path ([System.IO.Path]::GetTempPath()) ('loam-reapply-' + [guid]::NewGuid().ToString('N'))
$wt = Join-Path $work 'wt'; $tmpBranch = "reapply-tmp-$PID"; $wtMade = $false
$script:cleaned = $false
function Cleanup {
    if ($script:cleaned) { return }
    $script:cleaned = $true
    if ($wtMade) { & git -C $Clone worktree remove --force $wt 2>&1 | Out-Null }
    & git -C $Clone worktree prune 2>&1 | Out-Null
    & git -C $Clone branch -D $tmpBranch 2>&1 | Out-Null
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
function Die([string]$Message, [int]$Code = 2) { [Console]::Error.WriteLine("reapply: $Message"); Cleanup; exit $Code }
trap { [Console]::Error.WriteLine("reapply: unexpected error: $($_.Exception.Message)"); Cleanup; exit 2 }
function G { $o = (& git @args 2>$null); $script:Rc = $LASTEXITCODE; return $o }

if ($DenyFile -and -not (Test-Path -LiteralPath $DenyFile)) { Die "no such deny file: $DenyFile" }
try {
if (-not $Clone -or -not $Branch) { Die 'usage: reapply.ps1 -Clone <dir> -Branch promote/<name>' }
if (-not $Branch.StartsWith('promote/')) { Die 'only promote/* branches are reapplied' }
& git -C $Clone fetch --quiet origin 2>&1 | Out-Null; if ($LASTEXITCODE -ne 0) { Die 'fetch failed' }
if (-not $DefaultBranch) {
    $DefaultBranch = ((G -C $Clone symbolic-ref --quiet --short refs/remotes/origin/HEAD) -replace '^origin/', '')
    if (-not $DefaultBranch) { $DefaultBranch = 'main' }
}
$baseRef = "refs/remotes/origin/$DefaultBranch"
$old = (G -C $Clone rev-parse --verify --quiet "refs/remotes/origin/$Branch^{commit}"); if ($script:Rc -ne 0) { Die "no remote branch $Branch" }
G -C $Clone rev-parse --verify --quiet "$baseRef^{commit}" | Out-Null; if ($script:Rc -ne 0) { Die "no origin/$DefaultBranch" }

New-Item -ItemType Directory -Force -Path $work | Out-Null
& git -C $Clone worktree add --quiet --no-track -b $tmpBranch $wt "refs/remotes/origin/$Branch" 2>&1 | Out-Null
if ($LASTEXITCODE -ne 0) { Die 'worktree add failed' }
$wtMade = $true

function Merge-Union([string]$Mode, [string[]]$Ours, [string[]]$Theirs) {
    $out = New-Object System.Collections.Generic.List[string]
    $set = @{}; $heads = @{}
    foreach ($l in $Ours) { $out.Add($l); $set[$l] = $true; if ($l -match '^## ') { $heads[$l] = $true } }
    if ($Mode -eq 'log') {
        $keep = $false
        foreach ($l in $Theirs) {
            if ($l -match '^## ') { $keep = -not $heads.ContainsKey($l); if ($keep) { $out.Add(''); $out.Add($l) }; continue }
            if ($keep -and $l -ne '') { $out.Add($l) }
        }
    } else {
        foreach ($l in $Theirs) { if ($l -ne '' -and -not $set.ContainsKey($l)) { $out.Add($l) } }
    }
    return $out.ToArray()
}
function Test-InRebase {
    foreach ($name in @('rebase-merge', 'rebase-apply')) {
        $p = (G -C $wt rev-parse --git-path $name); if ($p -and (Test-Path -LiteralPath (Join-Path $wt $p))) { return $true }
        if ($p -and (Test-Path -LiteralPath $p)) { return $true }
    }
    return $false
}
function Abort-Rebase([string]$Message) { & git -C $wt rebase --abort 2>&1 | Out-Null; Die $Message 6 }

$env:GIT_EDITOR = 'true'
& git -C $wt -c core.editor=true rebase $baseRef 2>&1 | Out-Null
$guard = 0
while (Test-InRebase) {
    $guard++; if ($guard -gt 200) { Abort-Rebase 'too many rebase steps' }
    $conflicted = @(G -C $wt diff --name-only --diff-filter=U)
    if ($conflicted.Count -eq 0 -or -not $conflicted[0]) { & git -C $wt -c core.editor=true rebase --continue 2>&1 | Out-Null; continue }
    foreach ($f in $conflicted) {
        if ($f -ne 'wiki/index.md' -and $f -ne 'wiki/log.md') { Abort-Rebase "unresolved conflict in $f; resolve it by amending the page by hand" }
        $ours = (& git -C $wt show ":2:$f" 2>$null); if ($LASTEXITCODE -ne 0) { Abort-Rebase "unresolved conflict in $f" }
        $theirs = (& git -C $wt show ":3:$f" 2>$null); if ($LASTEXITCODE -ne 0) { Abort-Rebase "unresolved conflict in $f" }
        $mode = if ($f -eq 'wiki/log.md') { 'log' } else { 'index' }
        $merged = Merge-Union $mode @($ours) @($theirs)
        [System.IO.File]::WriteAllText((Join-Path $wt $f), (($merged -join "`n") + "`n"), $utf8)
        & git -C $wt add $f 2>&1 | Out-Null
    }
    & git -C $wt -c core.editor=true rebase --continue 2>&1 | Out-Null
}
& git -C $wt merge-base --is-ancestor $baseRef HEAD 2>&1 | Out-Null; if ($LASTEXITCODE -ne 0) { Die "rebase did not land on origin/$DefaultBranch" 6 }

$dups = @()
$idx = Join-Path $wt 'wiki/index.md'; $lg = Join-Path $wt 'wiki/log.md'
if (Test-Path -LiteralPath $idx) { $dups += @([System.IO.File]::ReadAllLines($idx) | Where-Object { $_ -match '^- \[\[' } | Group-Object | Where-Object { $_.Count -gt 1 }) }
if (Test-Path -LiteralPath $lg) { $dups += @([System.IO.File]::ReadAllLines($lg) | Where-Object { $_ -match '^## \[' } | Group-Object | Where-Object { $_.Count -gt 1 }) }
if ($dups.Count -gt 0) { Die 'duplicate index lines or log entries after reapply' 7 }

if ($Runtime) {
    foreach ($domain in @('hub', 'markdown', 'seals')) {
        $largs = @('lint', '--only', $domain)
        if ($domain -eq 'hub') { $largs += @('--changed-from', $baseRef) }
        $out = (& $Runtime @largs $wt 2>&1 | Out-String)
        if ($LASTEXITCODE -ne 0) { [Console]::Error.WriteLine($out); Die "$domain lint findings after reapply" 5 }
    }
}
# The scan and the source-repo deny run on every reapply, dry run included.
$scan = @{ Repo = $wt; Base = $baseRef; Branch = $Branch }
if ($DenyFile) { $scan.DenyFile = $DenyFile }
if ($SourceRepo) { $scan.SourceRepo = $SourceRepo }
& (Join-Path $here 'scan-promotion.ps1') @scan
if ($LASTEXITCODE -eq 1) { Die 'scan finding; nothing was pushed' 5 }
if ($LASTEXITCODE -ne 0) { Die 'scan could not run; nothing was pushed' 2 }
if ($Push) {
    & git -C $wt push --quiet "--force-with-lease=refs/heads/${Branch}:$old" origin "HEAD:refs/heads/$Branch" 2>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) { Die 'push failed' }
}
Write-Output "REAPPLIED $Branch $((G -C $wt rev-parse --short=12 HEAD))"
exit 0
} finally { Cleanup }
