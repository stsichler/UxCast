# Installs UxCast with the given setup, runs it, installs it once more, captures, and removes it.
# Changes the system: for CI or the Windows Sandbox. test-setup.ps1 SETUP_EXE [LOG_FOLDER]
param([Parameter(Mandatory)] [string]$Setup, [string]$Logs = $env:TEMP)
$ErrorActionPreference = 'Stop'
$key = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
$app = "$env:ProgramFiles\UxCast"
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
    $lines = & "$app\uxcast.exe" capture -t 4 --no-audio --video $source 2>&1 | ForEach-Object { "$_" }
    $lines
    Assert "captures: $source" ($LASTEXITCODE -eq 0 -and "$lines" -match 'video: H.26[45] .* (\d+) frames' -and [int]$Matches[1] -ge 20)
}
Assert 'license texts' ((Test-Path "$app\LICENSE.txt") -and (Test-Path "$app\THIRD-PARTY-LICENSES.txt"))
Invoke-Setup "$app\unins000.exe" 'uninstall'
# The uninstaller goes on in a copy of itself
for ($i = 0; (Test-Path $app) -and $i -lt 40; $i++) { Start-Sleep -Milliseconds 250 }
Assert 'files removed' (-not (Test-Path $app))
Assert 'Path as before' ((Get-SystemPath).TrimEnd(';') -eq $before.TrimEnd(';'))
