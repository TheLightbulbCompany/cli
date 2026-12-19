# Lightbulb installer for Windows 10 and 11: downloads the latest release (or $env:LIGHTBULB_VERSION, e.g. 0.12.0 or
# v0.12.0), checks its checksum, unpacks it to a temporary folder and runs `lightbulb.exe setup`, which places the
# programs, adds them to your PATH and starts Lightbulb. Re-running it upgrades in place.
#   irm https://github.com/TheLightbulbCompany/cli/releases/latest/download/install.ps1 | iex
#   & ([scriptblock]::Create((irm https://github.com/TheLightbulbCompany/cli/releases/latest/download/install.ps1))) join <code>
# Everything is inside one function, called on the last line: a download cut short runs nothing.
function Install-Lightbulb {
  $ErrorActionPreference = 'Stop'
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

  $arch = switch ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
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
    $tag = if ($env:LIGHTBULB_VERSION.StartsWith('v')) { $env:LIGHTBULB_VERSION } else { "v$($env:LIGHTBULB_VERSION)" }
    $base = "$root/download/$tag"
  } else {
    $base = "$root/latest/download"
  }

  $tmp = Join-Path ([IO.Path]::GetTempPath()) ('lightbulb-' + [guid]::NewGuid())
  New-Item -ItemType Directory $tmp | Out-Null
  try {
    Write-Host 'Downloading Lightbulb...'
    foreach ($f in $asset, "$asset.sha256") {
      & $curl -fsSL "$base/$f" -o (Join-Path $tmp $f)
      if ($LASTEXITCODE) { throw "Could not download $base/$f (curl exit $LASTEXITCODE); not installing." }
    }
    $want = ((Get-Content -Raw (Join-Path $tmp "$asset.sha256")).Trim() -split '\s+')[0]
    if ($want -notmatch '^[0-9a-fA-F]{64}$') { throw 'The checksum file is not a checksum; not installing.' }
    $got = (Get-FileHash (Join-Path $tmp $asset) -Algorithm SHA256).Hash
    if ($got -ne $want) { throw 'Checksum mismatch; not installing.' }

    & $tar -x -f (Join-Path $tmp $asset) -C $tmp
    if ($LASTEXITCODE) { throw 'Could not unpack the download; not installing.' }
    Write-Host 'Windows may warn about Lightbulb because it is not signed yet; the download was checked against its checksum.'
    & (Join-Path $tmp 'lightbulb.exe') setup
    if ($LASTEXITCODE) { throw "lightbulb setup failed (exit $LASTEXITCODE)." }

    if ($args.Count -gt 0 -and $args[0] -eq 'join') {
      # Setup put the install folder on PATH; this window has not seen that yet.
      $env:Path = [Environment]::GetEnvironmentVariable('Path', 'User') + ';' + [Environment]::GetEnvironmentVariable('Path', 'Machine')
      $lb = Get-Command lightbulb.exe -ErrorAction SilentlyContinue
      $exe = if ($lb) { $lb.Source } else { Join-Path $tmp 'lightbulb.exe' }
      & $exe @args
      if ($LASTEXITCODE) { throw "lightbulb join failed (exit $LASTEXITCODE)." }
    }
  } finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
  }
}
Install-Lightbulb @args
