# Builds the Windows release asset for one target and checks it.
#   package-windows.ps1 -Target x86_64-pc-windows-msvc -Asset lightbulb-windows-x86_64.zip
# Writes <Asset> (lightbulb.exe and lightbulbw.exe at the top level) and <Asset>.sha256 (sha256sum form).
param(
  [Parameter(Mandatory)][string]$Target,
  [Parameter(Mandatory)][string]$Asset
)
$ErrorActionPreference = 'Stop'
$sys = Join-Path $env:SystemRoot 'System32'
$tar = Join-Path $sys 'tar.exe'   # Windows' own tar; Git's cannot write a zip

$machine = switch ($Target) {
  'x86_64-pc-windows-msvc'  { '8664 machine (x64)' }
  'aarch64-pc-windows-msvc' { 'AA64 machine (ARM64)' }
  default { throw "unknown target $Target" }
}
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value

# No Visual C++ runtime to install on the customer's computer.
$env:RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release --target $Target
if ($LASTEXITCODE) { throw 'cargo build failed' }

$out = "target/$Target/release"
if (Test-Path $Asset) { Remove-Item $Asset }
& $tar -a -c -f $Asset -C $out lightbulb.exe lightbulbw.exe
if ($LASTEXITCODE) { throw 'tar failed' }
$hash = (Get-FileHash $Asset -Algorithm SHA256).Hash.ToLower()
$full = $(if ([IO.Path]::IsPathRooted($Asset)) { $Asset } else { Join-Path (Get-Location).Path $Asset })   # .NET's cwd is not PowerShell's; an absolute -Asset stays as is
[IO.File]::WriteAllText("$full.sha256", "$hash  $(Split-Path $Asset -Leaf)`n", [Text.Encoding]::ASCII)

# Check what we made, not what we meant to make.
$host_ = if ([Runtime.InteropServices.RuntimeInformation,mscorlib]::OSArchitecture -eq 'Arm64') { 'Hostarm64' } else { 'Hostx64' }
$all = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -find '**\dumpbin.exe'
$dumpbin = @($all | Where-Object { $_ -like "*\$host_\*" }) + @($all) | Select-Object -First 1
if (-not $dumpbin) { throw 'dumpbin.exe not found' }
foreach ($exe in 'lightbulb.exe', 'lightbulbw.exe') {
  $path = "$out/$exe"
  $deps = (& $dumpbin /nologo /dependents $path) -join "`n"
  if ($deps -match '(?i)vcruntime|msvcp') { throw "$exe needs the Visual C++ runtime:`n$deps" }
  $hdr = (& $dumpbin /nologo /headers $path) -join "`n"
  if ($hdr -notmatch [regex]::Escape($machine)) { throw "$exe is not $machine" }
  $gui = $hdr -match 'subsystem \(Windows GUI\)'
  if ($gui -ne ($exe -eq 'lightbulbw.exe')) { throw "$exe has the wrong subsystem (GUI only for lightbulbw.exe)" }
}
$check = Join-Path ([IO.Path]::GetTempPath()) ("lbcheck-" + [guid]::NewGuid())
New-Item -ItemType Directory $check | Out-Null
& $tar -x -f $Asset -C $check
if ($LASTEXITCODE) { throw 'cannot unzip our own asset' }
$said = (& "$check/lightbulb.exe" --version) -join ' '
Remove-Item -Recurse -Force $check
if ($said -notmatch [regex]::Escape($version)) { throw "lightbulb --version said '$said', Cargo.toml says $version" }
Write-Host "$Asset ok: $version, $machine, no vcruntime"
