# Windows fixture for `gh` and `az` (behind gh.cmd / az.cmd). Mirrors
# fake-gh.sh and fake-az.sh; data layout is identical.
param([Parameter(ValueFromRemainingArguments=$true)]$a)
$d = $env:FAKE_FORGE_DIR
Add-Content -Path "$d\calls.log" -Value ($a -join ' ')
if (Test-Path "$d\hang") { Start-Sleep -Seconds 30; exit 1 }
function Key($t) { return ($t -replace '[^A-Za-z0-9]', '_') }
function Fail($msg) { [Console]::Error.WriteLine($msg); exit 1 }
if ($env:FAKE_TOOL -eq 'gh') {
  if ($a[0] -eq 'auth' -and $a[1] -eq 'token') {
    $u = $a[5]
    if (Test-Path "$d\no-token-$u") { Fail 'no oauth token found' }
    Write-Output "tok-$u"
    exit 0
  }
  if ($a[0] -ne 'api') { exit 2 }
  $tok = $env:GH_TOKEN
  if (-not $tok) { $tok = $env:GH_ENTERPRISE_TOKEN }
  $user = $tok -replace '^tok-', ''
  $base = "$d\gh\$user\" + (Key $a[1])
  if (Test-Path "$base.status") { Fail ("error (HTTP " + (Get-Content -Raw "$base.status").Trim() + ")") }
  if (-not (Test-Path "$base.json")) { Fail 'Not Found (HTTP 404)' }
  $out = "HTTP/2.0 200 OK`r`n"
  if (Test-Path "$base.headers") {
    foreach ($line in (Get-Content "$base.headers")) { $out += "$line`r`n" }
  }
  $out += "`r`n" + (Get-Content -Raw "$base.json")
  [Console]::Out.Write($out)
  exit 0
}
$user = (Get-Content -Raw "$d\az-user").Trim()
$url = ''
for ($i = 0; $i -lt $a.Count - 1; $i++) { if ($a[$i] -eq '--url') { $url = $a[$i + 1] } }
if ($a[0] -eq 'account' -and $a[1] -eq 'show') { $key = 'account' }
elseif ($a[0] -eq 'rest') { $key = Key $url }
else { exit 2 }
$base = "$d\az\$user\$key"
if (Test-Path "$base.status") { Fail ("error (HTTP " + (Get-Content -Raw "$base.status").Trim() + ")") }
if (-not (Test-Path "$base.json")) { Fail 'Not Found (HTTP 404)' }
[Console]::Out.Write((Get-Content -Raw "$base.json"))
if ($a[0] -eq 'rest' -and (Test-Path "$d\az-switch")) { Copy-Item "$d\az-switch" "$d\az-user" -Force }
exit 0
