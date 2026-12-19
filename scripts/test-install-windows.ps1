# Runs install.ps1 against a local server that sends the release zip as application/octet-stream (as GitHub does).
#   test-install-windows.ps1 -Dir <folder holding the zip and its .sha256>
# Run it under both `powershell` (5.1) and `pwsh`; it runs install.ps1 in the shell it is started in.
param([Parameter(Mandatory)][string]$Dir)
$ErrorActionPreference = 'Stop'
# The cleanup below removes the installed Lightbulb, so it must never run on a developer's computer.
if (-not $env:GITHUB_ACTIONS) { throw 'This test removes the installed Lightbulb; it only runs on a GitHub Actions runner.' }
$Dir = (Resolve-Path $Dir).Path
$repo = Split-Path $PSScriptRoot -Parent
$install = Join-Path $repo 'install.ps1'
$shell = if ($PSVersionTable.PSVersion.Major -ge 6) { 'pwsh' } else { 'powershell' }
$arch = if ([Runtime.InteropServices.RuntimeInformation,mscorlib]::OSArchitecture -eq 'Arm64') { 'arm64' } else { 'x86_64' }
$asset = "lightbulb-windows-$arch.zip"
function Check($ok, $what) { if (-not $ok) { throw "FAIL: $what" }; Write-Host "ok: $what" }

# 1. Both scripts parse, and are ASCII.
foreach ($f in $install, (Join-Path $PSScriptRoot 'package-windows.ps1')) {
  $errs = $null
  [void][Management.Automation.Language.Parser]::ParseFile($f, [ref]$null, [ref]$errs)
  Check ($errs.Count -eq 0) "$(Split-Path $f -Leaf) parses in $shell"
  Check (-not ([IO.File]::ReadAllBytes($f) | Where-Object { $_ -gt 127 })) "$(Split-Path $f -Leaf) is ASCII"
}

# A file server on a free port; it logs each requested path to $log.
function Start-Server($root, $port, $log) {
  Start-Job -ArgumentList $root, $port, $log {
    param($root, $port, $log)
    $l = New-Object Net.HttpListener
    $l.Prefixes.Add("http://127.0.0.1:$port/")
    $l.Start()
    while ($true) {
      $t = $l.GetContextAsync()
      while (-not $t.Wait(200)) { }   # short steps, so Stop-Job never stalls on a blocked call
      $c = $t.Result
      $p = $c.Request.Url.AbsolutePath
      Add-Content $log $p
      $file = Join-Path $root (Split-Path $p -Leaf)
      if (Test-Path $file) {
        $b = [IO.File]::ReadAllBytes($file)
        $c.Response.ContentType = 'application/octet-stream'
        $c.Response.OutputStream.Write($b, 0, $b.Length)
      } else { $c.Response.StatusCode = 404 }
      $c.Response.Close()
    }
  }
}
# 5.1 turns the first stderr line of `native 2>&1` into a terminating error under 'Stop', so run with Continue.
function Run-Shell([string[]]$shellArgs) {
  $old = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
  try {
    $out = & $shell -NoProfile -ExecutionPolicy Bypass @shellArgs 2>&1 | Out-String
    [pscustomobject]@{ Code = $LASTEXITCODE; Out = $out }
  } finally { $ErrorActionPreference = $old }
}
function Run-Shell-Exe([string]$exe, [string[]]$exeArgs) {   # the same stderr-safe run, for any program
  $old = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
  try { $out = & $exe @exeArgs 2>&1 | Out-String; [pscustomobject]@{ Code = $LASTEXITCODE; Out = $out } }
  finally { $ErrorActionPreference = $old }
}
function Run-Install([string[]]$a) { Run-Shell (@('-File', $install) + $a) }
$lbDir = Join-Path ([Environment]::GetFolderPath('UserProfile')) '.lightbulb\connect\bin'
$lbExe = Join-Path $lbDir 'lightbulb.exe'
function Stop-Lightbulb { Get-Process lightbulb, lightbulbw -ErrorAction SilentlyContinue | Stop-Process -Force }

$tmp = Join-Path ([IO.Path]::GetTempPath()) ('lbtest-' + [guid]::NewGuid())
New-Item -ItemType Directory $tmp | Out-Null
$log = Join-Path $tmp 'requests.log'
$bad = Join-Path $tmp 'bad'; New-Item -ItemType Directory $bad | Out-Null
Copy-Item (Join-Path $Dir $asset) $bad
# By name: PowerShell 5.1 takes the value for the path when -NoNewline comes first.
Set-Content -Path (Join-Path $bad "$asset.sha256") -Value (('0' * 64) + "  $asset`n") -NoNewline
$nosum = Join-Path $tmp 'nosum'; New-Item -ItemType Directory $nosum | Out-Null
Copy-Item (Join-Path $Dir $asset) $nosum
$jobs = @((Start-Server $Dir 18741 $log), (Start-Server $bad 18742 $log), (Start-Server $nosum 18743 $log))
try {
  # Wait until each server answers (up to 30 s).
  foreach ($port in 18741, 18742, 18743) {
    $up = $false
    for ($i = 0; $i -lt 60 -and -not $up; $i++) {
      $c = New-Object Net.Sockets.TcpClient
      try { $c.Connect('127.0.0.1', $port); $up = $true } catch { Start-Sleep -Milliseconds 500 } finally { $c.Close() }
    }
    Check $up "test server on port $port is up"
  }
  # A clean start: the runner may hold the other shell's install. `setup --remove` only unwires the agents,
  # so also remove the programs, the user PATH entry and the scheduled task.
  if (Test-Path $lbExe) { [void](Run-Shell-Exe $lbExe @('setup', '--remove')) }
  Stop-Lightbulb
  Start-Sleep 1
  Remove-Item -Recurse -Force $lbDir -ErrorAction SilentlyContinue
  $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
  if ($userPath) {
    $kept = ($userPath -split ';' | Where-Object { $_ -and ($_.TrimEnd('\') -ne $lbDir.TrimEnd('\')) }) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $kept, 'User')
  }
  Get-ScheduledTask -TaskName 'Lightbulb*' -ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$false
  Check (-not (Test-Path $lbExe)) 'starts with no installed lightbulb.exe'
  $env:LIGHTBULB_BASE = 'http://127.0.0.1:18741/releases'
  Remove-Item Env:LIGHTBULB_VERSION -ErrorAction SilentlyContinue

  $r = Run-Install @()
  Check ($r.Code -eq 0) "clean install exits 0`n$($r.Out)"
  Check ($r.Out -match 'not signed yet') 'says the program is not signed yet'
  Check ((Get-Content $log) -contains "/releases/latest/download/$asset") 'asked for the latest release'
  $env:Path = [Environment]::GetEnvironmentVariable('Path', 'User') + ';' + $env:Path
  Check ($null -ne (Get-Command lightbulb.exe -ErrorAction SilentlyContinue)) 'lightbulb.exe is on the user PATH'

  # Make sure a service is really running before the second install.
  if (-not (Get-Process lightbulb -ErrorAction SilentlyContinue)) {
    Start-Process $lbExe -ArgumentList 'daemon' -WindowStyle Hidden
    Start-Sleep 3
  }
  Check ($null -ne (Get-Process lightbulb -ErrorAction SilentlyContinue)) 'lightbulb is running before the second install'
  $r = Run-Install @()
  Check ($r.Code -eq 0) "a second run over the installed (and possibly running) program exits 0`n$($r.Out)"

  $env:LIGHTBULB_VERSION = '0.12.0'
  [void](Run-Install @())
  Check ((Get-Content $log) -contains "/releases/download/v0.12.0/$asset") 'LIGHTBULB_VERSION without the v asks for v0.12.0'
  Remove-Item Env:LIGHTBULB_VERSION

  $before = (Get-Command lightbulb.exe).Source
  $stamp = (Get-Item $before).LastWriteTimeUtc
  foreach ($case in @(@(18742, 'wrong checksum'), @(18743, 'missing checksum'))) {
    $env:LIGHTBULB_BASE = "http://127.0.0.1:$($case[0])/releases"
    $r = Run-Install @()
    Check ($r.Code -eq 1) "$($case[1]) refuses with exit 1 (was $($r.Code))"
    Check ($r.Out -notmatch 'setup') "$($case[1]) ran nothing"
    Check ((Get-Item $before).LastWriteTimeUtc -eq $stamp) "$($case[1]) changed nothing"
  }

  # A download cut off runs nothing: before the call, and in the middle of it (a parse error).
  $env:LIGHTBULB_BASE = 'http://127.0.0.1:18741/releases'
  $lines = Get-Content $install
  $call = [Array]::IndexOf($lines, ($lines | Where-Object { $_ -like 'try { Install-Lightbulb*' }))
  foreach ($keep in $call, ($lines.Count - 1)) {
    $cut = Join-Path $tmp 'cut.ps1'
    Set-Content $cut ($lines[0..($keep - 1)])
    $n = @(Get-Content $log).Count
    $r = Run-Shell @('-File', $cut)
    Check ((@(Get-Content $log).Count -eq $n) -and ($r.Out -notmatch 'Downloading')) "a cut-off install.ps1 (kept $keep lines) downloads and runs nothing"
  }

  # The route people really use: `irm | iex` in an interactive 5.1 window, where PSReadLine is loaded.
  $r = Run-Shell @('-Command', "Import-Module PSReadLine; 'PSRL=' + [bool](Get-Module PSReadLine); Get-Content -Raw '$install' | iex; 'STILL-HERE'")
  Check ($r.Out -match 'PSRL=True') 'PSReadLine really loaded before the iex route'
  Check ($r.Code -eq 0 -and $r.Out -match 'Downloading' -and $r.Out -match 'STILL-HERE') "iex route works (PSReadLine imported)`n$($r.Out)"
  $env:LIGHTBULB_BASE = 'http://127.0.0.1:18742/releases'
  $r = Run-Shell @('-Command', "Get-Content -Raw '$install' | iex; 'STILL-HERE'")
  Check ($r.Out -match 'Checksum mismatch' -and $r.Out -match 'STILL-HERE' -and $r.Out -notmatch 'At line') 'a refusal under iex is one plain line and does not close the window'

  # `join <code>` is passed on: the program's own argument parser sees them.
  $env:LIGHTBULB_BASE = 'http://127.0.0.1:18741/releases'
  # The program's argument parser refuses the extra word and names it ("unexpected argument '--lb-extra-arg' found").
  $r = Run-Install @('join', 'some-ticket', '--lb-extra-arg')
  Check ($r.Code -ne 0 -and $r.Out -match 'lb-extra-arg') "join and its arguments reach the program (exit $($r.Code))`n$($r.Out)"
} finally {
  $jobs | Stop-Job -PassThru | Remove-Job
  Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
# The last native command above failed on purpose; the runner would exit with its code.
exit 0
