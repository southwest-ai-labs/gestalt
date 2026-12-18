<#
.SYNOPSIS
    Installs or removes the per-user Windows Scheduled Task for the Gestalt
    SQLite shadow collector (F08-07).

.DESCRIPTION
    Registers a Scheduled Task that runs at user logon:

        gestalt_cli.exe observe collect --profile windows-sqlite

    with WorkingDirectory set to the repository root (where .gestalt/collectors.toml lives).
    Output is appended to a log file. The task is registered idempotently
    (an existing task with the same name is replaced).

    No secrets are written into the task arguments. If the Event Bus requires
    bearer auth, set GESTALT_BUS_TOKEN (or GESTALT_API_TOKEN) as a Windows user
    environment variable; the collector reads it at runtime.

    Build the Windows binary first (from the repository root):

        cargo build --release -p gestalt_cli --bin gestalt_cli

    The script only registers/unregisters the task; it never starts the task.

.PARAMETER TaskName
    Scheduled Task name (default: GestaltShadowCollector).

.PARAMETER BinaryPath
    Path to gestalt_cli.exe. Defaults to the first existing candidate:
      <RepoRoot>\target\release\gestalt_cli.exe
      %LOCALAPPDATA%\gestalt\bin\gestalt.exe

.PARAMETER RepoRoot
    Repository root / working directory for the task (default: parent of this script).

.PARAMETER LogPath
    Log file path (default: %LOCALAPPDATA%\gestalt\logs\shadow-collector.log).

.PARAMETER BusUrl
    Optional --bus-url override passed to the collector (not a secret).

.PARAMETER Uninstall
    Removes the Scheduled Task instead of registering it.

.PARAMETER WhatIf
    Prints the actions that would be performed without changing the system.

.EXAMPLE
    .\scripts\install-shadow-windows.ps1

.EXAMPLE
    .\scripts\install-shadow-windows.ps1 -WhatIf

.EXAMPLE
    .\scripts\install-shadow-windows.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [string]$TaskName = "GestaltShadowCollector",
    [string]$BinaryPath = "",
    [string]$RepoRoot = "",
    [string]$LogPath = "",
    [string]$BusUrl = "",
    [switch]$Uninstall,
    [switch]$WhatIf
)

$ErrorActionPreference = "Stop"

if (-not $RepoRoot) {
    $RepoRoot = Split-Path -Parent $PSScriptRoot
}
$RepoRoot = (Resolve-Path -LiteralPath $RepoRoot).Path

if (-not $LogPath) {
    $logDir = Join-Path $env:LOCALAPPDATA "gestalt\logs"
    $LogPath = Join-Path $logDir "shadow-collector.log"
}

function Resolve-CollectorBinary {
    param([string]$Explicit, [string]$Root)
    if ($Explicit) {
        return $Explicit
    }
    $candidates = @(
        (Join-Path $Root "target\release\gestalt_cli.exe"),
        (Join-Path $env:LOCALAPPDATA "gestalt\bin\gestalt.exe")
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate) {
            return $candidate
        }
    }
    return $candidates[0]
}

if ($Uninstall) {
    $existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    if (-not $existing) {
        Write-Host "[shadow-windows] Task '$TaskName' is not registered; nothing to uninstall."
        exit 0
    }
    if ($WhatIf) {
        Write-Host "[shadow-windows] WhatIf: would remove Scheduled Task '$TaskName'."
        exit 0
    }
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
    Write-Host "[shadow-windows] Removed Scheduled Task '$TaskName'."
    exit 0
}

$BinaryPath = Resolve-CollectorBinary -Explicit $BinaryPath -Root $RepoRoot
$configPath = Join-Path $RepoRoot ".gestalt\collectors.toml"
$collectorArgs = "observe collect --profile windows-sqlite"
if ($BusUrl) {
    $collectorArgs = "$collectorArgs --bus-url `"$BusUrl`""
}

if ($WhatIf) {
    Write-Host "[shadow-windows] WhatIf: would register Scheduled Task '$TaskName'."
    Write-Host "  Execute:          $BinaryPath"
    Write-Host "  Arguments:        $collectorArgs"
    Write-Host "  WorkingDirectory: $RepoRoot"
    Write-Host "  Trigger:          AtLogOn ($env:USERNAME)"
    Write-Host "  Log file:         $LogPath (stdout/stderr appended via cmd.exe /c)"
    Write-Host "  Config expected:  $configPath"
    Write-Host "  Note: secrets are NOT placed in arguments; use user env GESTALT_BUS_TOKEN or GESTALT_API_TOKEN."
    if (-not (Test-Path -LiteralPath $BinaryPath)) {
        Write-Host "  Warning: binary does not exist yet. Build with: cargo build --release -p gestalt_cli --bin gestalt_cli"
    }
    if (-not (Test-Path -LiteralPath $configPath)) {
        Write-Host "  Warning: $configPath does not exist yet; copy .gestalt\collectors.toml.example and add [sqlite] settings."
    }
    exit 0
}

if (-not (Test-Path -LiteralPath $BinaryPath)) {
    throw "Collector binary not found at '$BinaryPath'. Build it first with: cargo build --release -p gestalt_cli --bin gestalt_cli (or install it to %LOCALAPPDATA%\gestalt\bin\gestalt.exe)."
}
if (-not (Test-Path -LiteralPath $RepoRoot -PathType Container)) {
    throw "RepoRoot '$RepoRoot' does not exist."
}
if (-not (Test-Path -LiteralPath $configPath)) {
    Write-Warning "[shadow-windows] $configPath not found. Create it (see .gestalt\collectors.toml.example) before the task runs."
}

$logDirPath = Split-Path -Parent $LogPath
if ($logDirPath -and -not (Test-Path -LiteralPath $logDirPath)) {
    New-Item -ItemType Directory -Path $logDirPath -Force | Out-Null
}

# Redirect inside cmd.exe so Scheduled Task captures stdout/stderr to a file.
# Double quotes inside /c are passed literally; escape embedded quotes carefully.
$cmdArgs = "/c `"`"$BinaryPath`" $collectorArgs >> `"$LogPath`" 2>&1`""

$currentUser = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name

try {
    $action = New-ScheduledTaskAction -Execute "cmd.exe" -Argument $cmdArgs -WorkingDirectory $RepoRoot
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $currentUser
    $principal = New-ScheduledTaskPrincipal -UserId $currentUser -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet `
        -AllowStartIfOnBatteries `
        -DontStopIfGoingOnBatteries `
        -StartWhenAvailable `
        -MultipleInstances IgnoreNew
    Register-ScheduledTask `
        -TaskName $TaskName `
        -Action $action `
        -Trigger $trigger `
        -Principal $principal `
        -Settings $settings `
        -Description "Gestalt SQLite shadow collector (windows-sqlite profile, F08-07)" `
        -Force | Out-Null
} catch {
    throw "Failed to register Scheduled Task '$TaskName': $($_.Exception.Message). If access is denied, run PowerShell for your user or register an AtLogOn task with permission to create tasks. No secrets were passed in arguments."
}

Write-Host "[shadow-windows] Registered Scheduled Task '$TaskName' (AtLogOn, user $currentUser)."
Write-Host "  Execute:          cmd.exe"
Write-Host "  Arguments:        $cmdArgs"
Write-Host "  WorkingDirectory: $RepoRoot"
Write-Host "  Log file:         $LogPath"
Write-Host "  Config expected:  $configPath"
Write-Host "  Bus auth:         set GESTALT_BUS_TOKEN or GESTALT_API_TOKEN as a user environment variable (never stored in task arguments)."
Write-Host "[shadow-windows] The task was only registered; it was not started. Use Start-ScheduledTask -TaskName '$TaskName' manually to test."
