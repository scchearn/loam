<#
.SYNOPSIS
Scan new or changed hub code pages for secrets before commit.

.DESCRIPTION
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scan-code-pages.ps1 <file-or-dir>...

Exit 0 clean, 1 finding, 2 gitleaks missing or bad usage. Both non-zero exits block the commit.
Mirrors scan-code-pages.sh: pinned config, inline allow comments ignored, no .gitleaks* files
from the scanned tree, scans a staged copy.
#>
param([Parameter(ValueFromRemainingArguments = $true)][string[]]$Paths)
$ErrorActionPreference = 'Stop'

function Block([string]$Message, [int]$Code) {
    [Console]::Error.WriteLine($Message)
    exit $Code
}

# Any terminating error is a block (2), never a finding (1) or a pass.
trap { [Console]::Error.WriteLine("BLOCKED: $($_.Exception.Message)"); exit 2 }

if (-not $Paths -or $Paths.Count -lt 1) { Block 'usage: scan-code-pages.ps1 <file-or-dir>...' 2 }
if (-not (Get-Command gitleaks -ErrorAction SilentlyContinue)) {
    Block 'BLOCKED: gitleaks is not installed; hub code pages cannot be committed unscanned.' 2
}
$config = Join-Path $PSScriptRoot 'gitleaks-pinned.toml'
if (-not (Test-Path -LiteralPath $config)) { Block "BLOCKED: pinned gitleaks config missing: $config" 2 }

$empty = Join-Path ([System.IO.Path]::GetTempPath()) ('loam-scan-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $empty | Out-Null
$status = 0
$n = 0
try {
    foreach ($target in $Paths) {
        if (-not (Test-Path -LiteralPath $target)) { Block "BLOCKED: no such path: $target" 2 }
        $n++
        $stage = Join-Path $empty "stage-$n"
        New-Item -ItemType Directory -Path $stage | Out-Null
        if (Test-Path -LiteralPath $target -PathType Container) {
            Get-ChildItem -LiteralPath $target -Force | ForEach-Object {
                Copy-Item -LiteralPath $_.FullName -Destination $stage -Recurse -Force -ErrorAction Stop
            }
        } else {
            Copy-Item -LiteralPath $target -Destination $stage -Force -ErrorAction Stop
        }
        Get-ChildItem -LiteralPath $stage -Recurse -Force -Filter '.gitleaks*' | Remove-Item -Recurse -Force
        Push-Location $empty
        # Windows PowerShell 5.1 turns native stderr into terminating errors under 'Stop'.
        $ErrorActionPreference = 'Continue'
        try {
            & gitleaks dir $stage --config $config --ignore-gitleaks-allow --gitleaks-ignore-path (Join-Path $empty 'none') --no-banner --redact --exit-code 1 2>&1 | ForEach-Object { [Console]::Error.WriteLine($_) }
            $code = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = 'Stop'
            Pop-Location
        }
        switch ($code) {
            0 { }
            1 { $status = 1 }
            default { Block "BLOCKED: gitleaks failed (exit $code)" 2 }
        }
    }
} finally {
    Remove-Item -LiteralPath $empty -Recurse -Force -ErrorAction SilentlyContinue
}
exit $status
