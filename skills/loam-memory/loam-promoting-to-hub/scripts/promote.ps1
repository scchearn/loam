<#
.SYNOPSIS
Promote one page from a project loam into an org hub as an owner-reviewable PR.

.DESCRIPTION
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File promote.ps1 `
  -Runtime <loam.exe> -Clone <hub clone> -Page <source page> -SessionId <id> -Forge github|ado
  (-Repo <owner/name> | -Org <url> -Project <p> -Repository <r>) -Origin <origin> -Actor <login> -AttestFlow
  [-OriginTier org|engagement|restricted|client-shared|local] [-HubSource hub.org|registry|confirmed]
  [-HubTier org] [-OrgHub <slug>[,<slug>]] [-DenyHost <host>[,<host>]] [-ExpectIdentity <login>]
  [-SourceRepo <dir>] [-Revision <rev>] [-Dest <kind/slug.md>] [-Summary <text>] [-DenyFile <file>]
  [-DefaultBranch <name>] [-QmdCollection <name>]

Mirrors promote.sh: binds the target, searches before creating, works in a temporary
`git worktree add` tree (the clone's HEAD, index and working tree are never touched), prepares
the page, scans before pushing, then pushes a promote/* branch and opens the PR.
Exit: 0 ok, 2 usage/tool/runtime, 3 target refused, 4 page refused, 5 scan finding,
11 a closed, unmerged PR already rejected this page.
#>
param(
    [string]$Runtime, [string]$Clone, [string]$Page, [string]$SessionId, [string]$Forge,
    [string]$Repo = '', [string]$Org = '', [string]$Project = '', [string]$Repository = '',
    [string]$Origin, [string]$Actor, [switch]$AttestFlow,
    [string]$OriginTier = '', [string]$HubSource = 'confirmed', [string]$HubTier = 'org',
    [string[]]$OrgHub = @(), [string[]]$DenyHost = @(), [string]$ExpectIdentity = '',
    [string]$SourceRepo = '', [string]$Revision = '', [string]$Dest = '', [string]$Summary = '',
    [string]$DenyFile = '', [string]$DefaultBranch = '', [string]$QmdCollection = ''
)
$ErrorActionPreference = 'Continue'
$utf8 = New-Object System.Text.UTF8Encoding $false
Get-ChildItem Env: | Where-Object { $_.Name -like 'GIT_*' } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
$env:GIT_TERMINAL_PROMPT = '0'
$here = $PSScriptRoot
$script:work = $null; $script:wt = $null; $script:wtMade = $false; $script:createdBranch = ''; $script:pushed = $false

$script:cleaned = $false
function Cleanup {
    if ($script:cleaned) { return }
    $script:cleaned = $true
    if ($script:wtMade) { & git -C $Clone worktree remove --force $script:wt 2>&1 | Out-Null }
    & git -C $Clone worktree prune 2>&1 | Out-Null
    if ($script:createdBranch -and -not $script:pushed) { & git -C $Clone branch -D $script:createdBranch 2>&1 | Out-Null }
    if ($script:work) { Remove-Item -LiteralPath $script:work -Recurse -Force -ErrorAction SilentlyContinue }
}
function Die([string]$Message, [int]$Code = 2) { [Console]::Error.WriteLine("promote: $Message"); Cleanup; exit $Code }
# Any unexpected error stops the run with nothing pushed; there is no fail-open path.
trap { [Console]::Error.WriteLine("promote: unexpected error: $($_.Exception.Message)"); Cleanup; exit 2 }
function G { $o = (& git @args 2>$null); $script:Rc = $LASTEXITCODE; return $o }
function Write-Text([string]$Path, [string]$Text) { [System.IO.File]::WriteAllText($Path, $Text, $utf8) }

try {
foreach ($pair in @(@('Runtime', $Runtime), @('Clone', $Clone), @('Page', $Page), @('SessionId', $SessionId), @('Forge', $Forge), @('OriginTier', $OriginTier), @('Actor', $Actor))) {
    if (-not $pair[1]) { Die "missing -$($pair[0])" }
}
$OrgHub = @($OrgHub | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
$DenyHost = @($DenyHost | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
if ($DenyFile -and -not (Test-Path -LiteralPath $DenyFile)) { Die "no such deny file: $DenyFile" }
if (-not $AttestFlow) { Die "pass -AttestFlow only after applying the hub flow rule and stripping what only the source's readers may know" 4 }
if (-not (Test-Path -LiteralPath $Page)) { Die 'no such page' 4 }
if (-not (Test-Path -LiteralPath (Join-Path $Clone '.git'))) { Die 'not a git clone: -Clone' }
if ($OriginTier -eq 'org') { if (-not $Origin) { Die 'missing -Origin' } }
elseif ($OriginTier -in @('engagement', 'restricted', 'client-shared', 'local')) {
    # A non-org source is stamped with the salted, opaque identity of its repository; a given -Origin
    # must equal it. A `local` source is stamped as `restricted`.
    if (-not $SourceRepo) {
        $SourceRepo = (& git -C (Split-Path -Parent (Resolve-Path -LiteralPath $Page).Path) rev-parse --show-toplevel 2>$null)
        if ($LASTEXITCODE -ne 0 -or -not $SourceRepo) { Die "cannot identify the source repository for a $OriginTier source" 4 }
    }
    $srcTop = (& git -C $SourceRepo rev-parse --show-toplevel 2>$null)
    if ($LASTEXITCODE -ne 0 -or -not $srcTop) { Die '-SourceRepo is not a git repository' 4 }
    $pageFull = (Resolve-Path -LiteralPath $Page).Path
    $topFull = (Resolve-Path -LiteralPath $srcTop).Path.TrimEnd('\', '/')
    if (-not $pageFull.StartsWith($topFull + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase) -and -not $pageFull.StartsWith($topFull + '/', [System.StringComparison]::OrdinalIgnoreCase)) { Die '-SourceRepo does not contain the page' 4 }
    $expectedOrigin = ((& (Join-Path $here 'origin-id.ps1') -Tier $OriginTier -SourceRepo $SourceRepo) | Select-Object -Last 1)
    if ($LASTEXITCODE -ne 0 -or -not $expectedOrigin) { Die 'cannot compute the opaque origin' 4 }
    if (-not $Origin) { $Origin = $expectedOrigin }
    if ($Origin -ne $expectedOrigin) { Die 'origin must be the opaque salted identity of the source repository (scripts/origin-id.ps1)' 4 }
}
else { Die 'unknown -OriginTier' }
if ($Actor -match '@' -or $Actor -match '\s') { Die 'actor must be a login, never an email' }
$SessionId = ($SessionId -replace '[^A-Za-z0-9._-]', '-'); if ($SessionId.Length -gt 40) { $SessionId = $SessionId.Substring(0, 40) }

# ---- Target binding ----
if ($HubTier -ne 'org') { Die "refused: only an org-tier hub accepts promotions (got a $HubTier target)" 3 }
if ($HubSource -notin @('hub.org', 'registry', 'confirmed')) { Die 'refused: -HubSource must be hub.org, registry or confirmed' 3 }
$remoteUrl = (G -C $Clone remote get-url origin); if ($script:Rc -ne 0) { Die 'clone has no origin remote' 3 }
$urlPath = $remoteUrl -replace '\.git$', ''
if ($Forge -eq 'github') {
    if (-not $Repo) { Die 'github needs -Repo <owner>/<name>' }
    $slugRef = $Repo; $tailMatch = $Repo
} elseif ($Forge -eq 'ado') {
    if (-not ($Org -and $Project -and $Repository)) { Die 'ado needs -Org -Project -Repository' }
    $slugRef = "$Project/$Repository"; $tailMatch = $Repository
} else { Die '-Forge must be github or ado' }
if (-not ($urlPath.EndsWith("/$tailMatch") -or $urlPath.EndsWith(":$tailMatch"))) { Die "refused: the clone's remote is not the named hub repository" 3 }
if ($Forge -eq 'ado' -and -not $urlPath.EndsWith("$Project/_git/$Repository")) { Die "refused: the clone's remote is not the named hub repository" 3 }
if ($HubSource -eq 'confirmed') {
    $ok = $false
    foreach ($h in $OrgHub) { if ($h.EndsWith($slugRef) -or $h.EndsWith("$slugRef.git") -or $h.EndsWith($tailMatch)) { $ok = $true } }
    if (-not $ok) { Die 'refused: a user-confirmed remote must match a configured org hub (-OrgHub)' 3 }
}
foreach ($h in $DenyHost) { if (($remoteUrl + $Org).Contains($h)) { Die 'refused: target is on a client host' 3 } }
if ($Forge -eq 'github') {
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { Die 'gh is not installed' 2 }
    $tok = if ($env:GH_TOKEN) { $env:GH_TOKEN } else { $env:GITHUB_TOKEN }
    if (-not $tok) { Die 'refused: set a per-source GH_TOKEN; promote never switches accounts' 3 }
    $env:GH_TOKEN = $tok
    $who = (& gh api user --jq .login 2>$null); if ($LASTEXITCODE -ne 0) { Die 'refused: cannot determine the authenticated identity' 3 }
    $want = if ($ExpectIdentity) { $ExpectIdentity } else { $Actor }
    if ("$who".Trim() -ne $want) { Die 'refused: the authenticated account is not the expected identity' 3 }
    $vis = (& gh repo view $Repo --json visibility --jq .visibility 2>$null); if ($LASTEXITCODE -ne 0) { Die 'refused: cannot read repository visibility' 3 }
    if ("$vis".Trim().ToLowerInvariant() -notin @('private', 'internal')) { Die 'refused: the hub repository is not private' 3 }
} else {
    if (-not (Get-Command az -ErrorAction SilentlyContinue)) { Die 'az is not installed' 2 }
    & az extension show --name azure-devops 2>&1 | Out-Null; if ($LASTEXITCODE -ne 0) { Die 'the az devops extension is not installed' 2 }
    if (-not $env:AZURE_DEVOPS_EXT_PAT) { Die 'refused: set a per-source AZURE_DEVOPS_EXT_PAT; promote never switches accounts' 3 }
    if (-not $ExpectIdentity) { Die 'ado needs -ExpectIdentity' 3 }
    # The PAT-authenticated user (connectionData), not the az login account. Not `az devops invoke`: cloud
    # organizations omit the Location area. The header goes by file, never argv. JSON is parsed here to avoid native quoting.
    $hdr = [System.IO.Path]::GetTempFileName()
    try {
        $b64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes(":$env:AZURE_DEVOPS_EXT_PAT"))
        [System.IO.File]::WriteAllText($hdr, "{""Authorization"":""Basic $b64""}")
        $cd = (& az rest --method get --url "$($Org.TrimEnd('/'))/_apis/connectionData" --skip-authorization-header --headers "@$hdr" -o json 2>$null | Out-String); $rc = $LASTEXITCODE
    } finally { Remove-Item -LiteralPath $hdr -Force -ErrorAction SilentlyContinue }
    if ($rc -ne 0) { Die 'refused: cannot determine the authenticated identity' 3 }
    $who = ''
    try { $who = ($cd | ConvertFrom-Json).authenticatedUser.properties.Account.'$value' } catch { }
    if ("$who".Trim() -ne $ExpectIdentity) { Die 'refused: the authenticated account is not the expected identity' 3 }
    $vis = (& az devops project show --project $Project --organization $Org --query visibility -o tsv 2>$null); if ($LASTEXITCODE -ne 0) { Die 'refused: cannot read project visibility' 3 }
    if ("$vis".Trim().ToLowerInvariant() -ne 'private') { Die 'refused: the hub project is not private' 3 }
}

# ---- Source facts (never printed) ----
if (-not $Revision) {
    $srcDir = if ($SourceRepo) { $SourceRepo } else { Split-Path -Parent (Resolve-Path -LiteralPath $Page).Path }
    $isRepo = $false
    G -C $srcDir rev-parse --git-dir | Out-Null; if ($script:Rc -eq 0) { $isRepo = $true }
    $clean = $false
    if ($isRepo) {
        $dirty = (G -C $srcDir status --porcelain -- $Page)
        G -C $srcDir ls-files --error-unmatch -- $Page | Out-Null
        if (-not $dirty -and $script:Rc -eq 0) { $clean = $true }
    }
    if ($clean) { $Revision = (G -C $srcDir rev-parse HEAD) }
    else { $Revision = 'uncommitted:' + (Get-FileHash -LiteralPath $Page -Algorithm SHA256).Hash.ToLowerInvariant() }
}
$slug = ([System.IO.Path]::GetFileNameWithoutExtension($Page)).ToLowerInvariant() -replace '[^a-z0-9]', '-' -replace '-+', '-' -replace '^-|-$', ''
if (-not $slug) { Die 'cannot derive a slug' 4 }
$pageLines = [System.IO.File]::ReadAllText($Page, $utf8) -split "`r?`n"
$title = ''
$inFm = $false
for ($i = 0; $i -lt $pageLines.Count; $i++) {
    $l = $pageLines[$i]
    if ($i -eq 0 -and $l -match '^---\s*$') { $inFm = $true; continue }
    if ($inFm -and $l -match '^---\s*$') { $inFm = $false; continue }
    if ($inFm -and $l -match '^title:') { $title = ($l -replace '^title:\s*', '').Trim('"'); break }
    if (-not $inFm -and $l -match '^# ') { $title = $l -replace '^#\s*', ''; break }
}
if (-not $title) { $title = $slug }
if ($title.Contains('"')) { Die 'refused: a double quote in the page title would break the PR title; reword the title' 4 }
if ($Forge -eq 'ado' -and $title -match '[&|%^<>]') { Die 'refused: the title has a cmd metacharacter (& | % ^ < >) and az runs through cmd on Windows; reword the title' 4 }

$script:work = Join-Path ([System.IO.Path]::GetTempPath()) ('loam-promote-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $script:work | Out-Null
$script:wt = Join-Path $script:work 'wt'

# ---- Fetch, default branch ----
& git -C $Clone fetch --quiet origin 2>&1 | Out-Null; if ($LASTEXITCODE -ne 0) { Die 'fetch failed; nothing promoted' }
if (-not $DefaultBranch) { $DefaultBranch = ((G -C $Clone symbolic-ref --quiet --short refs/remotes/origin/HEAD) -replace '^origin/', '') }
if (-not $DefaultBranch) { foreach ($b in @('main', 'master')) { G -C $Clone rev-parse --verify --quiet "refs/remotes/origin/$b" | Out-Null; if ($script:Rc -eq 0) { $DefaultBranch = $b; break } } }
if (-not $DefaultBranch) { Die 'cannot determine the hub default branch (pass -DefaultBranch)' }
$baseRef = "refs/remotes/origin/$DefaultBranch"
$baseSha = (G -C $Clone rev-parse --verify --quiet "$baseRef^{commit}"); if ($script:Rc -ne 0) { Die "no origin/$DefaultBranch" }

# ---- Search before create ----
$mode = 'new'; $amendBranch = ''; $amendPr = ''; $closedPr = ''
foreach ($k in @('topics', 'entities', 'concepts', 'analyses')) {
    & git -C $Clone cat-file -e "${baseSha}:wiki/$k/$slug.md" 2>$null
    if ($LASTEXITCODE -eq 0) { $mode = 'amend'; if (-not $Dest) { $Dest = "$k/$slug.md" } }
}
if ($mode -eq 'new') {
    $pf = Join-Path $script:work 'title-patterns'
    Write-Text $pf ("title: `"$title`"`ntitle: $title`n")
    $hit = (G -C $Clone grep -l -i -F -f $pf $baseSha -- wiki) | Select-Object -First 1
    if ($hit) { $mode = 'amend'; if (-not $Dest) { $Dest = ($hit -replace '^[0-9a-f]+:wiki/', '') } }
}
if ($QmdCollection -and (Get-Command qmd -ErrorAction SilentlyContinue)) {
    (& qmd search $slug --files -n 5 -c $QmdCollection 2>$null) | ForEach-Object { Write-Output "SEARCH qmd: $_" }
}
if (-not $Dest) { $Dest = "topics/$slug.md" }
if ($Dest -notmatch '^(topics|entities|concepts|analyses)/') { Die '-Dest must be under topics, entities, concepts or analyses' 4 }
$destSlug = [System.IO.Path]::GetFileNameWithoutExtension($Dest)

if ($Forge -eq 'github') {
    $prs = (& gh pr list --repo $Repo --state all --search $slug --limit 50 --json number,state,headRefName,title,mergedAt --jq '.[] | [.number, .state, .headRefName, .title] | @tsv' 2>$null)
    if ($LASTEXITCODE -ne 0) { Die 'cannot list pull requests; nothing promoted' }
} else {
    $prs = (& az repos pr list --organization $Org --project $Project --repository $Repository --status all --query '[].[pullRequestId,status,sourceRefName,title]' -o tsv 2>$null)
    if ($LASTEXITCODE -ne 0) { Die 'cannot list pull requests; nothing promoted' }
}
$needle = $destSlug.ToLowerInvariant()
foreach ($row in @($prs)) {
    if (-not $row) { continue }
    $f = "$row" -split "`t"
    if ($f.Count -lt 4) { continue }
    $head = ($f[2] -replace '^refs/heads/', '')
    # Exact token match on the slug (word boundary), never a substring of a longer name.
    $toks = ("$head $($f[3])").ToLowerInvariant() -split '[^a-z0-9-]+'
    if ($toks -notcontains $needle) { continue }
    switch ($f[1]) {
        { $_ -in @('OPEN', 'open', 'active') } { if (-not $amendPr) { $amendPr = $f[0]; $amendBranch = $head } }
        { $_ -in @('CLOSED', 'closed', 'abandoned') } { $closedPr = $f[0] }
    }
}
if (-not $amendBranch) {
    foreach ($line in @(G -C $Clone ls-remote --heads origin 'promote/*')) {
        if (-not $line) { continue }
        $b = (("$line" -split '\s+')[1]) -replace '^refs/heads/', ''
        $names = (G -C $Clone diff --name-only "$baseSha...refs/remotes/origin/$b")
        if (@($names) -match "/$([regex]::Escape($destSlug))\.md$") { $amendBranch = $b; break }
    }
}
if (-not $amendBranch -and $closedPr) {
    $note = "> Hub promotion rejected: PR #$closedPr was closed without merge ($((Get-Date).ToString('yyyy-MM-dd')))."
    $current = [System.IO.File]::ReadAllText($Page, $utf8)
    if (-not $current.Contains($note)) { Write-Text $Page ($current + "`n" + $note + "`n") }
    Die 'a closed, unmerged pull request already rejected this page; the rejection is recorded on the source page' 11
}
$amendNote = if ($amendPr) { " (amends open PR #$amendPr)" } else { '' }
Write-Output "MODE $mode$amendNote"

# ---- Temporary worktree ----
$branch = if ($amendBranch) { $amendBranch } else { 'promote/' + (Get-Date).ToString('yyyyMMdd') + "-$SessionId" }
if (-not $branch.StartsWith('promote/')) { Die "refusing to push to a non-promote branch: $branch" 3 }
G -C $Clone rev-parse --verify --quiet "refs/heads/$branch" | Out-Null; $localExists = ($script:Rc -eq 0)
G -C $Clone rev-parse --verify --quiet "refs/remotes/origin/$branch" | Out-Null; $remoteExists = ($script:Rc -eq 0)
if ($localExists) {
    & git -C $Clone worktree add --quiet $script:wt $branch 2>&1 | Out-Null
} elseif ($remoteExists) {
    & git -C $Clone worktree add --quiet --no-track -b $branch $script:wt "refs/remotes/origin/$branch" 2>&1 | Out-Null
    $script:createdBranch = $branch
} else {
    & git -C $Clone worktree add --quiet --no-track -b $branch $script:wt $baseRef 2>&1 | Out-Null
    $script:createdBranch = $branch
}
if ($LASTEXITCODE -ne 0) { Die 'worktree add failed' }
$script:wtMade = $true
$wtHead = (G -C $script:wt log -1 --format=%H)
$expectHead = if ($remoteExists) { (G -C $Clone rev-parse "refs/remotes/origin/$branch") } else { $baseSha }
if (-not $localExists -and $wtHead -ne $expectHead) { Die 'worktree did not start from the expected commit' }
if ($localExists -and $remoteExists) { & git -C $script:wt merge --quiet --ff-only "refs/remotes/origin/$branch" 2>&1 | Out-Null; if ($LASTEXITCODE -ne 0) { Die 'local promote branch diverged from the remote' } }

# ---- Prepare ----
$links = Join-Path $script:work 'links.txt'
$prep = @{ Runtime = $Runtime; Tree = $script:wt; Page = $Page; Dest = $Dest; Origin = $Origin; Actor = $Actor; Revision = $Revision; ChangedFrom = $baseSha; LinksOut = $links }
if ($Summary) { $prep.Summary = $Summary }
& (Join-Path $here 'prepare-page.ps1') @prep
if ($LASTEXITCODE -ne 0) { $code = $LASTEXITCODE; Cleanup; exit $code }

$changed = @(G -C $script:wt status --porcelain --untracked-files=all | ForEach-Object { "$_".Substring(3) })
foreach ($f in $changed) {
    if ($f -and $f -ne "wiki/$Dest" -and $f -ne 'wiki/index.md' -and $f -ne 'wiki/log.md') { Die "refused: unexpected change outside the promoted page, index and log: $f" 4 }
}
& git -C $script:wt add -A wiki 2>&1 | Out-Null; if ($LASTEXITCODE -ne 0) { Die 'git add failed' }
$msg2 = if ($Summary) { $Summary } else { $title }
& git -C $script:wt -c commit.gpgsign=false commit --quiet -m "promote: $destSlug" -m $msg2 2>&1 | Out-Null
if ($LASTEXITCODE -ne 0) { Die 'commit failed (is a git identity configured?)' }

# ---- PR text ----
$pageText = [System.IO.File]::ReadAllText((Join-Path $script:wt "wiki/$Dest"), $utf8)
$tier = ([regex]::Matches($pageText, 'trust_tier_at_promotion:\s*(\S+)') | Select-Object -Last 1).Groups[1].Value
$rs = $Revision -replace '^uncommitted:', ''; $rev12 = $rs.Substring(0, [Math]::Min(12, $rs.Length))
Write-Text (Join-Path $script:work 'pr-title.txt') ("Promote: $title ($destSlug)`n")
$flatList = @()
if (Test-Path -LiteralPath $links) { $flatList = @([System.IO.File]::ReadAllText($links, $utf8) -split "`r?`n" | Where-Object { $_ } | Sort-Object -Unique) }
$nflat = $flatList.Count
# The targets can be local paths or restricted names: they go to stdout for the agent, never into the PR.
if ($nflat -gt 0) { Write-Output "FLATTENED_LINKS $nflat (review; reword the page if a target name is itself restricted)"; $flatList | ForEach-Object { Write-Output "  - $_" } }
if ($mode -eq 'amend') {
    $ns = @(G -C $script:wt diff --numstat "$baseSha..HEAD" -- "wiki/$Dest")
    $removed = if ($ns.Count -gt 0) { ("$($ns[0])" -split "\s+")[1] } else { 0 }
    Write-Output "REMOVED $removed line(s) from the existing hub page"
}
$files = ((G -C $script:wt diff --name-only "$baseSha..HEAD") | ForEach-Object { "- $_" }) -join "`n"
$tmpl = $null
foreach ($t in @('.github/pull_request_template.md', '.github/PULL_REQUEST_TEMPLATE.md', 'pull_request_template.md', 'docs/pull_request_template.md')) {
    $p = Join-Path $script:wt $t; if (Test-Path -LiteralPath $p) { $tmpl = $p; break }
}
if ($tmpl) { $tmplLines = [System.IO.File]::ReadAllText($tmpl, $utf8) -split "`r?`n" }
else { $tmplLines = @('## Summary', '', '## Provenance', '', '## Flow rule', '', '## Client detail', '', '## Links', '', '## Protected paths', '', '## Secrets', '', '- [ ] Reviewed') }
function Get-Field([string]$Heading) {
    if ($Heading -match 'ummary|hat|hange') { return "$(if ($Summary) { $Summary } else { $title }) ($mode)." }
    if ($Heading -match 'rovenance|ource|rigin|tamp') { return "Origin $Origin, revision $rev12, actor $Actor, trust tier at promotion $tier (claimed, not verified here)." }
    if ($Heading -match 'low') { return "Flow rule applied for $(if ($OriginTier -eq 'local') { 'restricted' } else { $OriginTier }) to org; the promoting agent attests it generalized the content. Enforcement is judgment." }
    if ($Heading -match 'lient|dentif|eneraliz') { return 'Client names kept; money, deal terms, credentials, personal details and restricted titles stripped; the restricted-name and figure scan found nothing.' }
    if ($Heading -match 'ink') { return "$nflat link(s) with no target in the hub were flattened to plain text." }
    if ($Heading -match 'rotected|onfig') { return "No protected paths touched. Changed files:`n$files" }
    if ($Heading -match 'ecret|can|itleaks') { return 'gitleaks (pinned config) is clean over the branch commits and this text.' }
    return 'See Summary.'
}
$body = New-Object System.Collections.Generic.List[string]
foreach ($line in $tmplLines) {
    if ($line -match '^<!--.*-->$') { continue }
    if ($line -match '^- \[ \]') { $body.Add('- [x]' + $line.Substring(5)); continue }
    if ($line -match '^#') { $body.Add($line); $body.Add(''); $body.Add((Get-Field $line)); $body.Add(''); continue }
    $body.Add($line)
}
Write-Text (Join-Path $script:work 'pr-body.md') (($body -join "`n") + "`n")

# ---- Pre-push scan (fail closed) ----
$deny = Join-Path $script:work 'deny.txt'
$denyLines = New-Object System.Collections.Generic.List[string]
if ($DenyFile) { foreach ($l in ([System.IO.File]::ReadAllText($DenyFile, $utf8) -split "`r?`n")) { $denyLines.Add($l) } }
if ($OriginTier -ne 'org' -and $SourceRepo) {
    $denyLines.Add((Split-Path -Leaf $SourceRepo))
    $sr = (G -C $SourceRepo remote get-url origin)
    if ($sr) { $sr = $sr -replace '\.git$', ''; $denyLines.Add((Split-Path -Leaf $sr)); $denyLines.Add(($sr -replace '^[a-z]+://', '')) }
}
Write-Text $deny (($denyLines -join "`n") + "`n")
$scanArgs = @{ Runtime = $Runtime; Repo = $script:wt; Base = $baseSha; Text = @((Join-Path $script:work 'pr-title.txt'), (Join-Path $script:work 'pr-body.md')); Branch = $branch; DenyFile = $deny }
if ($OriginTier -ne 'org') { $scanArgs.SourceRepo = $SourceRepo }
& (Join-Path $here 'scan-promotion.ps1') @scanArgs
if ($LASTEXITCODE -eq 1) { Die 'scan finding; nothing was pushed' 5 }
if ($LASTEXITCODE -ne 0) { Die 'scan could not run; nothing was pushed' 2 }

# ---- Push and PR ----
$pushCfg = @()
if ($Forge -eq 'github') { $pushCfg = @('-c', 'credential.helper=', '-c', 'credential.helper=!gh auth git-credential') }
& git -C $script:wt @pushCfg push --quiet origin "HEAD:refs/heads/$branch" 2>&1 | Out-Null; if ($LASTEXITCODE -ne 0) { Die 'push failed' }
$script:pushed = $true
Write-Output "BRANCH $branch"
$existing = $amendPr
if (-not $existing) {
    if ($Forge -eq 'github') { $existing = (& gh pr list --repo $Repo --head $branch --state open --json number --jq '.[0].number // empty' 2>$null | Select-Object -First 1) }
    else { $existing = (& az repos pr list --organization $Org --project $Project --repository $Repository --status active --source-branch $branch --query '[0].pullRequestId' -o tsv 2>$null | Select-Object -First 1) }
}
$prTitle = ([System.IO.File]::ReadAllText((Join-Path $script:work 'pr-title.txt'), $utf8)).Trim()
if ($existing) { Write-Output "PR #$existing (updated)" }
elseif ($Forge -eq 'github') {
    $url = (& gh pr create --repo $Repo --base $DefaultBranch --head $branch --title $prTitle --body-file (Join-Path $script:work 'pr-body.md') 2>$null)
    if ($LASTEXITCODE -ne 0) { Die 'branch pushed but gh pr create failed' }
    Write-Output "PR $url"
} else {
    $descArg = '@' + (Join-Path $script:work 'pr-body.md')
    $id = (& az repos pr create --organization $Org --project $Project --repository $Repository --source-branch $branch --target-branch $DefaultBranch --title $prTitle --description $descArg --query pullRequestId -o tsv 2>$null)
    if ($LASTEXITCODE -ne 0) { Die 'branch pushed but az repos pr create failed' }
    Write-Output "PR $id"
}
exit 0
} finally { Cleanup }
