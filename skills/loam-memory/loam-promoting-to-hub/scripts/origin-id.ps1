<#
.SYNOPSIS
Print the opaque stamp origin for a non-org source: <tier>:<12 hex>.

.DESCRIPTION
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File origin-id.ps1 -Tier engagement|restricted|client-shared|local -SourceRepo <dir>

Mirrors origin-id.sh: the first 12 hex of sha256(<per-machine salt> LF <normalized source repository
identity>). The salt is created once at <config dir>\promotion-origin-salt, where the config dir is
$env:LOAM_CONFIG_DIR, else %APPDATA%\loam (access limited to the current user). A `local` source is stamped
as `restricted`. Exit 0 printed, 2 usage or no repository.
#>
param([string]$Tier, [string]$SourceRepo)
$ErrorActionPreference = 'Continue'
$utf8 = New-Object System.Text.UTF8Encoding $false
trap { [Console]::Error.WriteLine("origin-id: $($_.Exception.Message)"); exit 2 }
function Die([string]$Message) { [Console]::Error.WriteLine("origin-id: $Message"); exit 2 }
Get-ChildItem Env: | Where-Object { $_.Name -like 'GIT_*' } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
if ($Tier -eq 'local') { $Tier = 'restricted' }
if ($Tier -notin @('engagement', 'restricted', 'client-shared')) { Die '-Tier must be engagement, restricted, client-shared or local' }
if (-not $SourceRepo) { Die 'missing -SourceRepo' }
$top = (& git -C $SourceRepo rev-parse --show-toplevel 2>$null); if ($LASTEXITCODE -ne 0 -or -not $top) { Die 'not a git repository' }
$identity = (& git -C $top remote get-url origin 2>$null); if ($LASTEXITCODE -ne 0 -or -not $identity) { $identity = $top }
$identity = "$identity".ToLowerInvariant()
$identity = $identity -replace '^[a-z+.-]+://', '' -replace '^[^/@]*@', '' -replace '^([^/:]+):([^0-9/])', '$1/$2' -replace '/+$', '' -replace '\.git$', ''

# Resolved like the runtime: LOAM_CONFIG_DIR, else %APPDATA%\loam.
$dir = if ($env:LOAM_CONFIG_DIR) { $env:LOAM_CONFIG_DIR } elseif ($env:APPDATA) { Join-Path $env:APPDATA 'loam' } else { Die 'no config directory: set LOAM_CONFIG_DIR' }
$saltFile = Join-Path $dir 'promotion-origin-salt'
if (-not (Test-Path -LiteralPath $saltFile) -or (Get-Item -LiteralPath $saltFile).Length -eq 0) {
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $bytes = New-Object byte[] 32
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create(); $rng.GetBytes($bytes)
    $hex = -join ($bytes | ForEach-Object { $_.ToString('x2') })
    $tmp = Join-Path $dir ('.salt-' + [guid]::NewGuid().ToString('N'))
    [System.IO.File]::WriteAllText($tmp, $hex, $utf8)
    # An ACL failure refuses: the salt must never be left readable by others.
    try {
        $acl = Get-Acl -LiteralPath $tmp
        $acl.SetAccessRuleProtection($true, $false)
        $me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
        $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($me, 'FullControl', 'Allow')))
        Set-Acl -LiteralPath $tmp -AclObject $acl
    } catch { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue; Die "cannot restrict the salt file to the current user: $($_.Exception.Message)" }
    # First writer wins, so concurrent runs agree.
    try { [System.IO.File]::Move($tmp, $saltFile) } catch { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
}
$salt = ([System.IO.File]::ReadAllText($saltFile, $utf8)).Trim()
if (-not $salt) { Die 'empty salt file' }
$sha = [System.Security.Cryptography.SHA256]::Create()
$digest = -join ($sha.ComputeHash($utf8.GetBytes("$salt`n$identity")) | ForEach-Object { $_.ToString('x2') })
Write-Output ("${Tier}:" + $digest.Substring(0, 12))
exit 0
