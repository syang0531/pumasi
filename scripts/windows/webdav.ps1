# WebDAV at `/dav` of `pumasi ui` (1.26) through the Windows WebClient
# redirector: `net use` maps the datasets as a drive, Explorer's way of
# reaching a WebDAV folder; files are written, renamed, read back and
# seen as dataset versions.
#
#   scripts/windows/webdav.ps1 -Bin target\release\pumasi.exe [-Require]
#
# WebClient refuses Basic sign-in over plain http unless BasicAuthLevel is
# 2 (what `pumasi store mount` tells Windows users to set). On Windows
# Server the redirector is a feature (WebDAV-Redirector); where it cannot
# start without a reboot the script says so and stops without failing,
# unless -Require (CI's Windows 11 runner has WebClient built in).
param([Parameter(Mandatory = $true)][string]$Bin, [switch]$Require)
$ErrorActionPreference = 'Stop'
$Bin = (Resolve-Path $Bin).Path

$svc = Get-Service WebClient -ErrorAction SilentlyContinue
if (-not $svc -and (Get-Command Install-WindowsFeature -ErrorAction SilentlyContinue)) {
  Install-WindowsFeature WebDAV-Redirector | Out-Host
  $svc = Get-Service WebClient -ErrorAction SilentlyContinue
}
if (-not $svc) {
  if ($Require) { throw 'the WebClient service is not available' }
  Write-Host '::warning::the WebClient service is not available on this runner (it needs a reboot after installing WebDAV-Redirector); skipped'
  exit 0
}
$params = 'HKLM:\SYSTEM\CurrentControlSet\Services\WebClient\Parameters'
Set-ItemProperty $params -Name BasicAuthLevel -Value 2 -Type DWord
Set-ItemProperty $params -Name FileSizeLimitInBytes -Value 0xFFFFFFFF -Type DWord
Set-Service WebClient -StartupType Manual
try { Restart-Service WebClient -Force } catch { Start-Service WebClient }
try {
  (Get-Service WebClient).WaitForStatus('Running', [TimeSpan]::FromSeconds(30))
} catch {
  if ($Require) { throw "the WebClient service did not start: $_" }
  Write-Host "::warning::the WebClient service did not start ($_); skipped"
  exit 0
}

$work = Join-Path $env:RUNNER_TEMP ('dav-' + [Guid]::NewGuid())
New-Item -ItemType Directory $work | Out-Null
$env:PUMASI_HOME = Join-Path $work 'home'
$port = Get-Random -Minimum 20000 -Maximum 40000
$uiport = Get-Random -Minimum 40000 -Maximum 60000
$cp = Start-Process $Bin -ArgumentList @('cluster', 'start', '--net', 'local', '--bind', "127.0.0.1:$port", '--no-token', '--name', 'dav-win') `
  -RedirectStandardOutput (Join-Path $work 'cluster.log') -RedirectStandardError (Join-Path $work 'cluster.err') -PassThru -NoNewWindow
$ui = $null
function Wait-For($what, [scriptblock]$check) {
  for ($i = 0; $i -lt 120; $i++) {
    try { if (& $check) { return } } catch {}
    Start-Sleep -Milliseconds 500
  }
  throw "timed out waiting for $what"
}
try {
  $ticketFile = Join-Path $env:PUMASI_HOME 'cluster\admin.ticket'
  Wait-For 'the control plane' { Test-Path $ticketFile }
  # Each WebDAV request in ui.err, for when the redirector misbehaves.
  $env:PUMASI_LOG = 'pumasi_dashboard::dav=debug,info'
  $ui = Start-Process $Bin -ArgumentList @('ui', '--listen', "127.0.0.1:$uiport", '--no-open') `
    -RedirectStandardOutput (Join-Path $work 'ui.log') -RedirectStandardError (Join-Path $work 'ui.err') -PassThru -NoNewWindow
  Wait-For 'the dashboard' { (Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$uiport/healthz").StatusCode -eq 200 }
  $ticket = (Get-Content $ticketFile -Raw).Trim()
  & $Bin store mount "http://127.0.0.1:$uiport" | Out-Host

  # WebClient reaches 127.0.0.1 as the UNC path \\127.0.0.1@PORT\dav.
  $unc = "\\127.0.0.1@$uiport\dav"
  net use Z: $unc /user:admin $ticket /persistent:no | Out-Host
  if ($LASTEXITCODE -ne 0) { throw "net use failed ($LASTEXITCODE)" }
  try {
    New-Item -ItemType Directory 'Z:\windata' | Out-Null
    New-Item -ItemType Directory 'Z:\windata\sub' | Out-Null
    $bytes = New-Object byte[] 2000000
    (New-Object Random 42).NextBytes($bytes)
    $src = Join-Path $work 'random.bin'
    [IO.File]::WriteAllBytes($src, $bytes)
    Copy-Item $src 'Z:\windata\sub\random.bin'
    Set-Content 'Z:\windata\hello.txt' 'hello from windows' -NoNewline
    Rename-Item 'Z:\windata\hello.txt' 'renamed.txt'
    $back = Join-Path $work 'back.bin'
    Copy-Item 'Z:\windata\sub\random.bin' $back
    if ((Get-FileHash $src).Hash -ne (Get-FileHash $back).Hash) { throw 'a file came back different' }
    if ((Get-Content 'Z:\windata\renamed.txt' -Raw) -ne 'hello from windows') { throw 'the renamed file is wrong' }
    # Listed the way Explorer lists (FindFirstFile, through cmd's dir),
    # with each name's characters spelled out so an odd one shows.
    $names = @()
    foreach ($dir in 'Z:\windata', 'Z:\windata\sub') {
      $out = cmd /c dir /a /b $dir
      if ($LASTEXITCODE -ne 0) { throw "dir $dir failed ($LASTEXITCODE)" }
      foreach ($n in $out) {
        Write-Host ("listed {0}: [{1}] {2}" -f $dir, $n, (($n.ToCharArray() | ForEach-Object { [int]$_ }) -join ' '))
        $names += $n
      }
    }
    $bad = $names | Where-Object { $_ -notin 'renamed.txt', 'sub', 'random.bin' }
    if ($bad) { throw "unexpected names in the listing: $($bad -join ', ')" }
    if ($names -notcontains 'renamed.txt' -or $names -notcontains 'random.bin') { throw "missing from the listing: $($names -join ', ')" }
  } finally {
    net use Z: /delete /y | Out-Host
  }
  $ls = & $Bin store ls windata | Out-String
  Write-Host $ls
  if ($ls -notmatch 'windata') { throw 'the folder is not a dataset' }
  Write-Host 'ok   WebClient: net use, mkdir, copy, rename, read back, dataset made'
  Write-Host '=== WebDAV requests'
  Get-Content (Join-Path $work 'ui.err') | Select-String 'dav ' | Select-Object -Last 80 | Out-Host
} catch {
  foreach ($f in Get-ChildItem $work -Filter '*.*' -File) {
    if ($f.Extension -in '.log', '.err') { Write-Host "=== $($f.Name)"; Get-Content $f.FullName -Tail 150 | Out-Host }
  }
  throw
} finally {
  if ($ui) { Stop-Process -Id $ui.Id -Force -ErrorAction SilentlyContinue }
  Stop-Process -Id $cp.Id -Force -ErrorAction SilentlyContinue
}
