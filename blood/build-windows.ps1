# Builds lightbulb.exe and lightbulbw.exe into .\out on a Windows PC. WINDOWS.md says what to install first.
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

Run 'Blood packages' { blood pkg fetch }
$target = Join-Path $PSScriptRoot 'iroh-shim\target'
Push-Location iroh-shim
try { Run 'transport library (Rust)' { cargo build --release --locked --target x86_64-pc-windows-msvc --target-dir $target } } finally { Pop-Location }
Copy-Item (Join-Path $target 'x86_64-pc-windows-msvc\release\lightbulb_iroh.lib') vendor\lib -Force

$mode = Join-Path $PSScriptRoot 'mode.blood'
$was = [IO.File]::ReadAllText($mode)
try {
  if ($Release) { [IO.File]::WriteAllText($mode, $was.Replace('DEBUG: bool = true', 'DEBUG: bool = false')) }
  Run 'lightbulb.exe' { blood build --release --opt z -o (Join-Path $PSScriptRoot 'out\lightbulb.exe') }
} finally { [IO.File]::WriteAllText($mode, $was) }
Push-Location lightbulbw
try { Run 'lightbulbw.exe' { blood build --release --opt z -o (Join-Path $PSScriptRoot 'out\lightbulbw.exe') } } finally { Pop-Location }

Run 'version' { & .\out\lightbulb.exe --version }
Get-ChildItem out\*.exe | Format-Table Name, Length
