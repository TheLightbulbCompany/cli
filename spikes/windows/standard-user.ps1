# Makes a throwaway local standard user, runs one program as that user, removes the user again.
# Prints what the program printed and exits with its exit code. Needs an administrator.
# The program is copied to a folder only for that user, which is also its working folder.
param(
    [Parameter(Mandatory)][string]$Program,
    [string]$Arguments = '',
    [int]$TimeoutSeconds = 180
)
$ErrorActionPreference = 'Stop'
$name = 'lb' + [guid]::NewGuid().ToString('N').Substring(0, 12)
$dir = "$env:SystemDrive\$name"
$user = $null
$code = 1
try {
    # Random, never printed; the suffix meets any complexity rule.
    $bytes = New-Object byte[] 24
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    $password = ConvertTo-SecureString ([Convert]::ToBase64String($bytes) + 'aA1!') -AsPlainText -Force
    $user = New-LocalUser -Name $name -Password $password
    Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $name

    New-Item -ItemType Directory $dir | Out-Null
    icacls $dir /grant "*$($user.SID):(OI)(CI)M" | Out-Null
    if ($LASTEXITCODE) { throw "icacls failed: $LASTEXITCODE" }
    Copy-Item $Program $dir

    $start = New-Object Diagnostics.ProcessStartInfo
    $start.FileName = Join-Path $dir (Split-Path $Program -Leaf)
    $start.Arguments = $Arguments
    $start.WorkingDirectory = $dir
    $start.Domain = $env:COMPUTERNAME
    $start.UserName = $name
    $start.Password = $password
    $start.LoadUserProfile = $true
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $p = [Diagnostics.Process]::Start($start)
    $out = $p.StandardOutput.ReadToEndAsync()
    $err = $p.StandardError.ReadToEndAsync()
    if ($p.WaitForExit($TimeoutSeconds * 1000)) { $code = $p.ExitCode }
    else { $p.Kill(); Write-Output "timed out after $TimeoutSeconds s" }
    if ($out.Wait(5000)) { Write-Output $out.Result }
    if ($err.Wait(5000) -and $err.Result) { Write-Output "stderr: $($err.Result)" }
}
catch { Write-Output "standard-user.ps1: $_"; $code = 1 }
finally {
    $ErrorActionPreference = 'Continue'
    if ($user) {
        taskkill /F /FI "USERNAME eq $env:COMPUTERNAME\$name" 2>&1 | Out-Null
        # The profile stays in use for a moment after the last process ends.
        foreach ($try in 1..20) {
            $left = Get-CimInstance Win32_UserProfile -Filter "SID='$($user.SID)'"
            if (-not $left) { break }
            $left | Remove-CimInstance -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 500
        }
        Remove-LocalUser -SID $user.SID
        Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
        $gone = -not (Get-LocalUser -SID $user.SID -ErrorAction SilentlyContinue)
        Write-Output "standard-user.ps1: user removed: $gone, profile removed: $(-not $left), folder removed: $(-not (Test-Path $dir))"
        if (-not $gone) { $code = 1 }
    }
}
exit $code
