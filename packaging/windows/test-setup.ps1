# Installs UxCast with the given setup, runs it, installs it once more, captures, opens the window,
# and removes it.
# Changes the system: for CI or the Windows Sandbox. test-setup.ps1 SETUP_EXE [LOG_FOLDER]
param([Parameter(Mandatory)] [string]$Setup, [string]$Logs = $env:TEMP)
$ErrorActionPreference = 'Stop'
$key = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
$app = "$env:ProgramFiles\UxCast"
$link = "$env:ProgramData\Microsoft\Windows\Start Menu\Programs\UxCast.lnk"
function Get-SystemPath { (Get-Item $key).GetValue('Path', '', 'DoNotExpandEnvironmentNames') }
function Invoke-Setup($file, $log) {
    $p = Start-Process $file "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LOG=`"$Logs\$log.log`"" -PassThru -Wait
    if ($p.ExitCode) { Get-Content "$Logs\$log.log" -Tail 30; throw "$log failed: exit code $($p.ExitCode)" }
}
function Assert($what, $ok) { if (-not $ok) { throw "FAIL: $what" }; "ok: $what" }

$before = Get-SystemPath
$setup = (Resolve-Path $Setup).Path
foreach ($round in 'install', 'install-again') {
    Invoke-Setup $setup $round
    $version = & "$app\uxcast.exe" --version
    Assert "${round}: runs ($version)" ($LASTEXITCODE -eq 0 -and $version -match '^uxcast \d')
    Assert "${round}: in Path once" (@((Get-SystemPath) -split ';' | Where-Object { $_ -eq $app }).Count -eq 1)
}
foreach ($source in 'test', 'screen') {
    # Not PowerShell's 2>&1: in Windows PowerShell a warning would end the script
    $lines = cmd /c "`"$app\uxcast.exe`" capture -t 4 --no-audio --video $source 2>&1"
    $lines
    Assert "captures: $source" ($LASTEXITCODE -eq 0 -and "$lines" -match 'video: H.26[45] .* (\d+) frames' -and [int]$Matches[1] -ge 20)
}
$target = (New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath
Assert 'in the Start menu' ($target -eq "$app\uxcast-gui.exe")
$window = Start-Process $target -PassThru
[void]$window.Handle # else there is no exit code
for ($i = 0; -not $window.HasExited -and $window.MainWindowTitle -ne 'UxCast' -and $i -lt 80; $i++) {
    Start-Sleep -Milliseconds 250
    $window.Refresh()
}
Assert 'the window opens' ($window.MainWindowTitle -eq 'UxCast')
[void]$window.CloseMainWindow()
Assert 'the window closes' ($window.WaitForExit(10000) -and $window.ExitCode -eq 0)
# Its last search for receivers may still run for some seconds
$left = @(Get-Process uxcast -ErrorAction SilentlyContinue)
"still running: $($left.Count)"
$left | Wait-Process -Timeout 20
foreach ($file in 'LICENSE.txt', 'THIRD-PARTY-LICENSES.txt', 'THIRD-PARTY-LICENSES-gui.txt') {
    Assert "license texts: $file" (Test-Path "$app\$file")
}
Invoke-Setup "$app\unins000.exe" 'uninstall'
# The uninstaller goes on in a copy of itself
for ($i = 0; (Test-Path $app) -and $i -lt 40; $i++) { Start-Sleep -Milliseconds 250 }
Assert 'files removed' (-not (Test-Path $app))
Assert 'Start menu as before' (-not (Test-Path $link))
Assert 'Path as before' ((Get-SystemPath).TrimEnd(';') -eq $before.TrimEnd(';'))
