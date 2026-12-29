# Builds bloodline.exe and bloodlinew.exe into .\out on a Windows PC. WINDOWS.md says what to install first.
#   powershell -ExecutionPolicy Bypass -File build-windows.ps1            the build to test: takes the tests' settings
#   powershell -ExecutionPolicy Bypass -File build-windows.ps1 -Release   the build people get (mode.blood, as release.sh)
param([switch]$Release)
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $PSScriptRoot
function Run([string]$what, [scriptblock]$do) {
  Write-Host "== $what"
  & $do
  if ($LASTEXITCODE) { throw "$what failed (exit $LASTEXITCODE)" }
}
foreach ($t in 'cargo', 'blood') { if (-not (Get-Command $t -ErrorAction SilentlyContinue)) { throw "$t is not on PATH: see WINDOWS.md, step 1, then open a new window." } }
New-Item -ItemType Directory -Force out, vendor\lib | Out-Null
# For this PC's own processor. Blood has no ARM64 compiler for Windows: its x64 one runs there and builds ARM64.
$arm = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64'
$triple = if ($arm) { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }

Run 'Blood packages' { blood pkg fetch }
$target = Join-Path $PSScriptRoot 'iroh-shim\target'
Push-Location iroh-shim
try { Run 'transport library (Rust)' { cargo build --release --locked --target $triple --target-dir $target } } finally { Pop-Location }
Copy-Item (Join-Path $target "$triple\release\lightbulb_iroh.lib") vendor\lib -Force

$mode = Join-Path $PSScriptRoot 'mode.blood'
$was = [IO.File]::ReadAllText($mode)
try {
  if ($Release) { [IO.File]::WriteAllText($mode, $was.Replace('DEBUG: bool = true', 'DEBUG: bool = false')) }
  Run 'bloodline.exe' { blood build --release --target $triple --opt z -o (Join-Path $PSScriptRoot 'out\bloodline.exe') }
} finally { [IO.File]::WriteAllText($mode, $was) }
Push-Location bloodlinew
try { Run 'bloodlinew.exe' { blood build --release --target $triple --opt z -o (Join-Path $PSScriptRoot 'out\bloodlinew.exe') } } finally { Pop-Location }

foreach ($exe in Get-ChildItem out\bloodline*.exe) {
  $b = [IO.File]::ReadAllBytes($exe.FullName)
  $machine = [BitConverter]::ToUInt16($b, [BitConverter]::ToInt32($b, 0x3C) + 4)
  if ($machine -ne $(if ($arm) { 0xAA64 } else { 0x8664 })) { throw "$($exe.Name) is for another processor ($machine)" }
}
Run 'version' { & .\out\bloodline.exe --version }
Get-ChildItem out\*.exe | Format-Table Name, Length
