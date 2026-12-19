# Lightbulb installer for Windows 10 and 11: downloads the latest release (or $env:LIGHTBULB_VERSION, e.g. 0.12.0 or
# v0.12.0), checks its checksum, unpacks it to a temporary folder and runs `lightbulb.exe setup`, which places the
# programs, adds them to your PATH and starts Lightbulb. Re-running it upgrades in place.
#   irm https://github.com/TheLightbulbCompany/cli/releases/latest/download/install.ps1 | iex
#   & ([scriptblock]::Create((irm https://github.com/TheLightbulbCompany/cli/releases/latest/download/install.ps1))) join <code>
# Everything is inside one function, called in the final block: a download cut short runs nothing (before the call
# there is nothing to run; cut inside it, the script does not parse).
function Install-Lightbulb {
  $ErrorActionPreference = 'Stop'

  # ,mscorlib: PSReadLine (loaded in an interactive 5.1 window) defines a second, incomplete RuntimeInformation.
  $arch = switch ([Runtime.InteropServices.RuntimeInformation,mscorlib]::OSArchitecture) {
    'X64'   { 'x86_64' }
    'Arm64' { 'arm64' }
    default { throw 'Lightbulb runs on 64-bit Windows (x64 or arm64).' }
  }
  $asset = "lightbulb-windows-$arch.zip"
  $sys = Join-Path $env:SystemRoot 'System32'
  $curl = Join-Path $sys 'curl.exe'
  $tar = Join-Path $sys 'tar.exe'
  if (-not ((Test-Path $curl) -and (Test-Path $tar))) {
    throw 'This needs curl.exe and tar.exe, which come with Windows 10 version 1803 and newer. Please update Windows.'
  }

  # LIGHTBULB_BASE replaces the releases address; the test uses it.
  $root = if ($env:LIGHTBULB_BASE) { $env:LIGHTBULB_BASE } else { 'https://github.com/TheLightbulbCompany/cli/releases' }
  if ($env:LIGHTBULB_VERSION) {
    if ($env:LIGHTBULB_VERSION -cnotmatch '^v?\d+\.\d+\.\d+$') { throw "LIGHTBULB_VERSION must look like 0.12.0 or v0.12.0, not '$($env:LIGHTBULB_VERSION)'." }
    $tag = if ($env:LIGHTBULB_VERSION.StartsWith('v')) { $env:LIGHTBULB_VERSION } else { "v$($env:LIGHTBULB_VERSION)" }
    $base = "$root/download/$tag"
  } else {
    $base = "$root/latest/download"
  }

  $tmp = Join-Path ([IO.Path]::GetTempPath()) ('lightbulb-' + [guid]::NewGuid())
  New-Item -ItemType Directory $tmp | Out-Null
  Push-Location $tmp; $pushed = $true   # bare file names below: no quoting trouble from odd folder names
  try {
    Write-Host 'Downloading Lightbulb...'
    foreach ($f in $asset, "$asset.sha256") {
      & $curl -fsSL "$base/$f" -o $f
      if ($LASTEXITCODE) { throw "Could not download $base/$f (curl exit $LASTEXITCODE); not installing." }
    }
    $want = ((Get-Content -Raw "$asset.sha256").Trim() -split '\s+')[0]
    if ($want -notmatch '^[0-9a-fA-F]{64}$') { throw 'The checksum file is not a checksum; not installing.' }
    if ((Get-FileHash $asset -Algorithm SHA256).Hash -ne $want) { throw 'Checksum mismatch; not installing.' }

    & $tar -x -f $asset
    if ($LASTEXITCODE) { throw 'Could not unpack the download; not installing.' }
    Pop-Location; $pushed = $false   # no program started below may keep the temp folder as its current folder
    Write-Host 'Windows may warn about Lightbulb because it is not signed yet; the download was checked against its checksum.'
    & (Join-Path $tmp 'lightbulb.exe') setup
    if ($LASTEXITCODE) { throw "lightbulb setup failed (exit $LASTEXITCODE)." }

    if ($args.Count -gt 0 -and $args[0] -eq 'join') {
      # The program setup just installed, as install.sh does; never a lightbulb.exe found on PATH.
      $exe = Join-Path ([Environment]::GetFolderPath('UserProfile')) '.lightbulb\connect\bin\lightbulb.exe'
      if (-not (Test-Path $exe)) { throw "Setup finished but $exe is missing; cannot join." }
      & $exe @args
      if ($LASTEXITCODE) { throw "lightbulb join failed (exit $LASTEXITCODE)." }
    }
  } finally {
    if ($pushed) { Pop-Location }
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
  }
}
# One plain line on failure. `exit` only when run as a file: under `irm | iex` it would close the person's window.
try { Install-Lightbulb @args } catch {
  Write-Host "Lightbulb: $($_.Exception.Message)"
  if ($PSCommandPath) { exit 1 }
}
