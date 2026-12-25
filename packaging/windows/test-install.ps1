# Installs and uninstalls the setup silently, both ways, and checks what
# each leaves. Run as administrator (CI is): the machine install adds the
# index service.
#   pwsh packaging\windows\test-install.ps1 target\installer\CrowbarExplorer-1.14.0-setup-x64.exe
param([Parameter(Mandatory)][string]$Setup)
$ErrorActionPreference = 'Stop'
$Setup = (Resolve-Path $Setup).Path

function Check($ok, $what) {
    if (-not $ok) { throw "FAILED: $what" }
    Write-Host "ok: $what"
}

# The uninstaller hands over to a copy of itself and returns: wait for the
# folder to go.
function Uninstall($dir) {
    Start-Process "$dir\unins000.exe" -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait
    $until = (Get-Date).AddSeconds(90)
    while ((Test-Path "$dir\crowbar.exe") -and (Get-Date) -lt $until) { Start-Sleep -Milliseconds 500 }
    Start-Sleep 2
}

function Service { Get-Service CrowbarIndex -ErrorAction SilentlyContinue }

# "Open folders in Crowbar": the keys crowbar --set-explorer writes (HKCU).
$classes = 'HKCU:\Software\Classes'
$winE = "$classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow"
function Default($key) { (Get-ItemProperty "$classes\$key" -ErrorAction SilentlyContinue).'(default)' }
function SetExplorer($dir, $what) {
    $p = Start-Process "$dir\crowbar.exe" -ArgumentList '--set-explorer' -Wait -PassThru
    Check ($p.ExitCode -eq 0) "${what}: crowbar --set-explorer exits 0"
    Check ((Default 'Directory\shell') -eq 'crowbar') "${what}: folders open in Crowbar"
    Check ((Default 'Directory\shell\crowbar\command') -like "*$dir\crowbar.exe*") "${what}: the command starts $dir\crowbar.exe"
    Check (Test-Path $winE) "${what}: Win+E opens Crowbar"
}
function ExplorerKeysGone($what) {
    Check ((Default 'Directory\shell') -ne 'crowbar') "${what}: folders open in File Explorer again"
    Check ((Default 'Drive\shell') -ne 'crowbar') "${what}: drives open in File Explorer again"
    Check (-not (Test-Path "$classes\Directory\shell\crowbar")) "${what}: the folder verb removed"
    Check (-not (Test-Path "$classes\Drive\shell\crowbar")) "${what}: the drive verb removed"
    Check (-not (Test-Path $winE)) "${what}: Win+E opens File Explorer again"
}
ExplorerKeysGone 'before'

# 1. Just for me: no administrator, no service.
$user = "$env:LOCALAPPDATA\Programs\Crowbar Explorer"
Start-Process $Setup -ArgumentList '/CURRENTUSER', '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/LOG=$env:RUNNER_TEMP\user-install.log" -Wait
Check (Test-Path "$user\crowbar.exe") "per-user: crowbar.exe in $user"
Check (Test-Path "$user\crowbar-helper.exe") "per-user: crowbar-helper.exe"
Check (Test-Path "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\Crowbar Explorer.lnk") "per-user: Start menu shortcut"
$version = (Get-Item "$user\crowbar.exe").VersionInfo.ProductVersion
Check ($version -eq $env:APP_VERSION) "per-user: version $version"
foreach ($exe in 'crowbar.exe', 'crowbar-helper.exe') {
    # The names of the DLLs a program needs are plain text in it.
    $bytes = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes("$user\$exe"))
    Check (-not ($bytes -match '(?i)(vcruntime|msvcp)140[_0-9a-z]*\.dll')) "per-user: $exe needs no Visual C++ runtime"
}
Check (-not (Service)) "per-user: no service"
SetExplorer $user 'per-user'
Uninstall $user
ExplorerKeysGone 'per-user uninstall'
Check (-not (Test-Path $user)) "per-user: folder removed"
Check (-not (Test-Path "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\Crowbar Explorer.lnk")) "per-user: shortcut removed"

# 2. For everyone, with the index service.
$machine = "$env:ProgramFiles\Crowbar Explorer"
Start-Process $Setup -ArgumentList '/ALLUSERS', '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/TASKS=indexservice', "/LOG=$env:RUNNER_TEMP\machine-install.log" -Wait
Check (Test-Path "$machine\crowbar.exe") "machine: crowbar.exe in $machine"
Check (Test-Path "$env:ProgramData\Microsoft\Windows\Start Menu\Programs\Crowbar Explorer.lnk") "machine: Start menu shortcut"
Check ((Service).Status -eq 'Running') "machine: service CrowbarIndex running"
$path = (Get-CimInstance Win32_Service -Filter "Name='CrowbarIndex'").PathName
Check ($path -like "*$machine\crowbar-helper.exe*") "machine: service runs $path"
$me = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
Check ($path -like "*--user $me*") "machine: the service answers this account"
Check ((sc.exe qfailureflag CrowbarIndex | Out-String) -match 'TRUE') "machine: the service restarts after an error"
& "$machine\crowbar-helper.exe" status
# The app starts, stays up and is closed.
$app = Start-Process "$machine\crowbar.exe" -ArgumentList '--theme', 'dark' -PassThru
Start-Sleep 10
Check (-not $app.HasExited) "machine: the app is running after 10 s"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$shot = New-Object System.Drawing.Bitmap $screen.Width, $screen.Height
[System.Drawing.Graphics]::FromImage($shot).CopyFromScreen(0, 0, 0, 0, $shot.Size)
$shot.Save("$env:RUNNER_TEMP\windows-app.png")
# Uninstalling with it open removes nothing.
Start-Process "$machine\unins000.exe" -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait
Start-Sleep 5
Check ((Test-Path "$machine\crowbar.exe") -and (Test-Path "$machine\unins000.exe")) "machine: an uninstall with the app open removes nothing"
Check ((Service).Status -eq 'Running') "machine: and leaves the service running"
Stop-Process -Id $app.Id
SetExplorer $machine 'machine'
# Installing again over it (an update) keeps the service.
Start-Process $Setup -ArgumentList '/ALLUSERS', '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/TASKS=', "/LOG=$env:RUNNER_TEMP\machine-update.log" -Wait
Check ((Service).Status -eq 'Running') "machine: the service runs again after an update"
Uninstall $machine
Check (-not (Service)) "machine: service removed"
Check (-not (Test-Path $machine)) "machine: folder removed"
$pending = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager').PendingFileRenameOperations
Check (-not ($pending -like '*\crowbar-helper.exe')) "machine: no deletion waits for a restart (it would take a new install's helper)"
Check (-not (Test-Path "$env:ProgramData\Crowbar Explorer")) "machine: index data removed"
ExplorerKeysGone 'machine uninstall'
Write-Host "All install checks passed"
