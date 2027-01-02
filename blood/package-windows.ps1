# Builds the Windows release files for this PC's processor and checks them.
#   package-windows.ps1 -Arch x86_64 -Version 0.12.0      (or -Arch arm64)
# Writes, to the current folder, bloodline-windows-<Arch>.zip (bloodline.exe and bloodlinew.exe at the top level) and
# lightbulb-windows-<Arch>.zip (the same two programs as lightbulb.exe and lightbulbw.exe: what an installed Rust
# `lightbulb`, install.ps1 and Spark ask for), each with its .sha256 (sha256sum form).
param(
  [Parameter(Mandatory)][ValidateSet('x86_64', 'arm64')][string]$Arch,
  [Parameter(Mandatory)][string]$Version
)
$ErrorActionPreference = 'Stop'
$tar = Join-Path (Join-Path $env:SystemRoot 'System32') 'tar.exe'   # Windows' own tar; Git's cannot write a zip
$here = (Get-Location).Path

& (Join-Path $PSScriptRoot 'build-windows.ps1') -Release
$built = Join-Path $PSScriptRoot 'out-release'

# No Visual C++ runtime to install on the customer's computer; a window only for the starter.
$host_ = if ([Runtime.InteropServices.RuntimeInformation,mscorlib]::OSArchitecture -eq 'Arm64') { 'Hostarm64' } else { 'Hostx64' }
$all = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -find '**\dumpbin.exe'
$dumpbin = @($all | Where-Object { $_ -like "*\$host_\*" }) + @($all) | Select-Object -First 1
if (-not $dumpbin) { throw 'dumpbin.exe not found' }
foreach ($exe in 'bloodline.exe', 'bloodlinew.exe') {
  $path = Join-Path $built $exe
  $deps = (& $dumpbin /nologo /dependents $path) -join "`n"
  if ($deps -match '(?i)vcruntime|msvcp') { throw "$exe needs the Visual C++ runtime:`n$deps" }
  $gui = ((& $dumpbin /nologo /headers $path) -join "`n") -match 'subsystem \(Windows GUI\)'
  if ($gui -ne ($exe -eq 'bloodlinew.exe')) { throw "$exe has the wrong subsystem (GUI only for bloodlinew.exe)" }
}

foreach ($name in 'bloodline', 'lightbulb') {
  $stage = Join-Path ([IO.Path]::GetTempPath()) ("pack-" + [guid]::NewGuid())
  New-Item -ItemType Directory $stage | Out-Null
  Copy-Item (Join-Path $built 'bloodline.exe') (Join-Path $stage "$name.exe")
  Copy-Item (Join-Path $built 'bloodlinew.exe') (Join-Path $stage "${name}w.exe")
  $asset = Join-Path $here "$name-windows-$Arch.zip"
  if (Test-Path $asset) { Remove-Item $asset }
  & $tar -a -c -f $asset -C $stage "$name.exe" "${name}w.exe"
  if ($LASTEXITCODE) { throw 'tar failed' }
  $hash = (Get-FileHash $asset -Algorithm SHA256).Hash.ToLower()
  [IO.File]::WriteAllText("$asset.sha256", "$hash  $(Split-Path $asset -Leaf)`n", [Text.Encoding]::ASCII)
  Remove-Item -Recurse -Force $stage

  # Check what we made, not what we meant to make. Through cmd: PowerShell 5 takes a line on stderr for a failure.
  $check = Join-Path ([IO.Path]::GetTempPath()) ("check-" + [guid]::NewGuid())
  New-Item -ItemType Directory $check | Out-Null
  & $tar -x -f $asset -C $check
  if ($LASTEXITCODE) { throw "cannot unzip $asset" }
  $said = (cmd /c "`"$check\$name.exe`" --version 2>&1") -join ' '
  $has = (Get-ChildItem $check | ForEach-Object Name | Sort-Object) -join ' '
  Remove-Item -Recurse -Force $check
  if ($said -ne "$name $Version") { throw "$name.exe --version said '$said', not '$name $Version'" }
  if ($has -ne "$name.exe ${name}w.exe") { throw "$(Split-Path $asset -Leaf) holds: $has" }
  Write-Host "$(Split-Path $asset -Leaf) ok: $said"
}
