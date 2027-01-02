# Builds bloodline.exe and bloodlinew.exe on a Windows PC. WINDOWS.md says what to install first.
#   powershell -ExecutionPolicy Bypass -File build-windows.ps1            into .\out, the build to test: takes the tests' settings
#   powershell -ExecutionPolicy Bypass -File build-windows.ps1 -Release   into .\out-release, the build people get (mode.blood)
param([switch]$Release)
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $PSScriptRoot
function Run([string]$what, [scriptblock]$do) {
  Write-Host "== $what"
  & $do
  if ($LASTEXITCODE) { throw "$what failed (exit $LASTEXITCODE)" }
}
foreach ($t in 'cargo', 'blood') { if (-not (Get-Command $t -ErrorAction SilentlyContinue)) { throw "$t is not on PATH: see WINDOWS.md, step 1, then open a new window." } }
# Never one folder for both kinds.
$out = Join-Path $PSScriptRoot $(if ($Release) { 'out-release' } else { 'out' })
New-Item -ItemType Directory -Force $out, vendor\lib | Out-Null
# For this PC's own processor. Blood has no ARM64 compiler for Windows: its x64 one runs there and builds ARM64.
$arm = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64'
$triple = if ($arm) { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }

Run 'Blood packages' { blood pkg fetch }
$target = Join-Path $PSScriptRoot 'iroh-shim\target'
# The C runtime inside the library, as the Rust releases had it: nothing of it is asked of vcruntime140.dll.
$env:RUSTFLAGS = '-C target-feature=+crt-static'
Push-Location iroh-shim
try { Run 'transport library (Rust)' { cargo build --release --locked --target $triple --target-dir $target } } finally { Pop-Location }
Copy-Item (Join-Path $target "$triple\release\lightbulb_iroh.lib") vendor\lib -Force

$mode = Join-Path $PSScriptRoot 'mode.blood'
$was = [IO.File]::ReadAllText($mode)
try {
  $now = $was.Replace('DEBUG: bool = true', 'DEBUG: bool = false')
  if ($now -eq $was) { throw 'mode.blood does not say "DEBUG: bool = true": put it back first' }
  if ($Release) { [IO.File]::WriteAllText($mode, $now) }
  Run 'bloodline.exe' { blood build --release --target $triple --opt z -o (Join-Path $out 'bloodline.exe') }
} finally { [IO.File]::WriteAllText($mode, $was) }
Push-Location bloodlinew
try { Run 'bloodlinew.exe' { blood build --release --target $triple --opt z -o (Join-Path $out 'bloodlinew.exe') } } finally { Pop-Location }

foreach ($exe in Get-ChildItem $out\bloodline*.exe) {
  $b = [IO.File]::ReadAllBytes($exe.FullName)
  $machine = [BitConverter]::ToUInt16($b, [BitConverter]::ToInt32($b, 0x3C) + 4)
  if ($machine -ne $(if ($arm) { 0xAA64 } else { 0x8664 })) { throw "$($exe.Name) is for another processor ($machine)" }
}
# The finished program says which kind it is. Through cmd: PowerShell 5 takes a line on stderr for a failure.
$said = (cmd /c "`"$out\bloodline.exe`" --version 2>&1") -join ' '
if ($LASTEXITCODE -or $said -notmatch '^bloodline \d') { throw "bloodline.exe does not run: $said" }
if (($said -match 'TEST BUILD') -eq [bool]$Release) { throw "The wrong kind of build was made: $said" }
Write-Host "== $(if ($Release) { 'RELEASE build' } else { 'TEST build, not for people' }): $said"
Get-ChildItem $out\*.exe | Format-Table Name, Length
