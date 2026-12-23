#Requires -Version 5.1
<#
.SYNOPSIS
    Registers or unregisters the elevated ShanGui Broker Windows Scheduled Task.

.DESCRIPTION
    Manages the per-user elevated Scheduled Task "\ShanGui\ShanGui Broker" that runs
    `ShanGui.exe --broker` at interactive logon with Highest privileges (High integrity).

    Design alignment with src/broker/:
      - Named pipe: \\.\pipe\shan-gui-broker-v1-{SID} (src/broker/identity.rs)
      - Pipe DACL:  D:P(A;;GRGW;;;{SID})S:(ML;;NW;;;ME) (src/broker/pipe_security.rs)
      - Trust rule: Release builds require exact normalized exe path match between UI and broker.
      - Session:    Must run with LogonType = Interactive in the logged-in user's desktop session
                    so Win32 window/tray actions share the user's window station and SID.

.PARAMETER Action
    Install   - Stops any prior broker, registers/updates the task, and starts it immediately.
    Uninstall - Stops the task and any `ShanGui.exe --broker` processes, then removes the task.

.PARAMETER ExePath
    Full path to `ShanGui.exe`. Required when `-Action Install`.

.PARAMETER UserId
    Optional user account or SID (defaults to the current user's SID/account).

.PARAMETER NoStart
    When specified with `-Action Install`, registers the task without immediately starting it.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('Install', 'Uninstall')]
    [string]$Action,

    [Parameter(Mandatory = $false)]
    [string]$ExePath,

    [Parameter(Mandatory = $false)]
    [string]$UserId,

    [Parameter(Mandatory = $false)]
    [switch]$NoStart
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$TaskPath  = '\ShanGui\'
$TaskName  = 'ShanGui Broker'
$BrokerArg = '--broker'

function Test-IsAdministrator {
    $identity  = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object System.Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Resolve-TargetIdentity {
    param([string]$RequestedUserId)

    if ([string]::IsNullOrWhiteSpace($RequestedUserId)) {
        $current = [System.Security.Principal.WindowsIdentity]::GetCurrent()
        return [PSCustomObject]@{
            Sid       = $current.User.Value
            LogonName = $current.Name
        }
    }

    $trimmed = $RequestedUserId.Trim()
    if ($trimmed -match '^S-1-\d+(?:-\d+)+$') {
        $sidObj = New-Object System.Security.Principal.SecurityIdentifier($trimmed)
        try {
            $ntAccount = $sidObj.Translate([System.Security.Principal.NTAccount]).Value
        }
        catch {
            $ntAccount = $trimmed
        }
        return [PSCustomObject]@{
            Sid       = $sidObj.Value
            LogonName = $ntAccount
        }
    }

    $accountObj = New-Object System.Security.Principal.NTAccount($trimmed)
    $sidValue   = $accountObj.Translate([System.Security.Principal.SecurityIdentifier]).Value
    return [PSCustomObject]@{
        Sid       = $sidValue
        LogonName = $accountObj.Value
    }
}

function Stop-ExistingBrokerTasks {
    foreach ($candidatePath in @($TaskPath, '\')) {
        $existing = Get-ScheduledTask -TaskPath $candidatePath -TaskName $TaskName -ErrorAction SilentlyContinue
        if ($null -ne $existing) {
            if ($existing.State -eq 'Running') {
                Write-Verbose "Stopping Scheduled Task '$candidatePath$TaskName'..."
                Stop-ScheduledTask -TaskPath $candidatePath -TaskName $TaskName -ErrorAction SilentlyContinue
            }
        }
    }
}

function Stop-BrokerProcesses {
    $brokerProcs = @(
        Get-CimInstance -ClassName Win32_Process -Filter "Name = 'ShanGui.exe'" -ErrorAction SilentlyContinue |
        Where-Object {
            $null -ne $_.CommandLine -and
            $_.CommandLine -match '(?i)(?:^|\s)--broker(?:\s|$)'
        }
    )

    if ($brokerProcs.Count -eq 0) {
        return
    }

    $pids = @()
    foreach ($proc in $brokerProcs) {
        $pidVal = [int]$proc.ProcessId
        $pids += $pidVal
        Write-Verbose "Stopping ShanGui broker process PID=$pidVal..."
        Stop-Process -Id $pidVal -Force -ErrorAction SilentlyContinue
    }

    # Wait briefly so the kernel closes the named pipe handle and releases the exe lock.
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while ([DateTime]::UtcNow -lt $deadline) {
        $stillAlive = @($pids | Where-Object { $null -ne (Get-Process -Id $_ -ErrorAction SilentlyContinue) })
        if ($stillAlive.Count -eq 0) {
            break
        }
        Start-Sleep -Milliseconds 100
    }
}

function Remove-EmptyTaskFolder {
    param([string]$FolderPath)

    $normalized = $FolderPath.TrimEnd('\')
    if ([string]::IsNullOrWhiteSpace($normalized)) {
        return
    }

    try {
        $service = New-Object -ComObject 'Schedule.Service'
        $service.Connect()
        $root = $service.GetFolder('\')
        $root.DeleteFolder($normalized, 0)
    }
    catch {
        # Folder may already be absent or still contain other tasks; ignore cleanly.
    }
}

function Install-BrokerTask {
    if ([string]::IsNullOrWhiteSpace($ExePath)) {
        throw 'Parameter -ExePath is required when -Action Install is specified.'
    }

    $resolvedExe = [System.IO.Path]::GetFullPath($ExePath)
    if (-not (Test-Path -LiteralPath $resolvedExe -PathType Leaf)) {
        throw "ShanGui executable not found at: $resolvedExe"
    }

    $workDir = Split-Path -Parent $resolvedExe
    $target  = Resolve-TargetIdentity -RequestedUserId $UserId

    # Idempotency: stop any existing broker task and process so the pipe and exe are free.
    Stop-ExistingBrokerTasks
    Stop-BrokerProcesses

    # Clean up any legacy root-level registration if present.
    $legacyRootTask = Get-ScheduledTask -TaskPath '\' -TaskName $TaskName -ErrorAction SilentlyContinue
    if ($null -ne $legacyRootTask) {
        Unregister-ScheduledTask -TaskPath '\' -TaskName $TaskName -Confirm:$false -ErrorAction SilentlyContinue
    }

    # Quote -Execute explicitly so paths containing spaces (e.g. Program Files) parse unambiguously.
    $taskAction = New-ScheduledTaskAction `
        -Execute ('"' + $resolvedExe + '"') `
        -Argument $BrokerArg `
        -WorkingDirectory $workDir

    $taskTrigger = New-ScheduledTaskTrigger -AtLogOn -User $target.LogonName

    $taskPrincipal = New-ScheduledTaskPrincipal `
        -UserId $target.Sid `
        -LogonType Interactive `
        -RunLevel Highest

    # ExecutionTimeLimit = PT0S disables Task Scheduler's default 72-hour auto-termination.
    # RestartInterval = PT1M (1 minute) is the minimum interval accepted by Windows Task Scheduler's
    # ITaskSettings::RestartInterval schema (sub-minute values such as PT10S fail registration).
    $taskSettings = New-ScheduledTaskSettingsSet `
        -AllowStartIfOnBatteries `
        -DontStopIfGoingOnBatteries `
        -ExecutionTimeLimit ([TimeSpan]::Zero) `
        -RestartCount 3 `
        -RestartInterval (New-TimeSpan -Minutes 1) `
        -MultipleInstances IgnoreNew

    $taskDef = New-ScheduledTask `
        -Action $taskAction `
        -Trigger $taskTrigger `
        -Principal $taskPrincipal `
        -Settings $taskSettings `
        -Description 'ShanGui elevated window and tray helper broker (runs with High integrity for UIPI support).'

    $null = Register-ScheduledTask `
        -TaskPath $TaskPath `
        -TaskName $TaskName `
        -InputObject $taskDef `
        -Force

    Write-Output "Registered Scheduled Task '$TaskPath$TaskName' for $($target.LogonName) ($($target.Sid))."

    if (-not $NoStart) {
        Start-ScheduledTask -TaskPath $TaskPath -TaskName $TaskName
        $deadline = [DateTime]::UtcNow.AddSeconds(3)
        $state = 'Unknown'
        while ([DateTime]::UtcNow -lt $deadline) {
            $current = Get-ScheduledTask -TaskPath $TaskPath -TaskName $TaskName -ErrorAction SilentlyContinue
            if ($null -ne $current) {
                $state = $current.State.ToString()
                if ($state -eq 'Running') {
                    break
                }
            }
            Start-Sleep -Milliseconds 150
        }
        Write-Output "Started Scheduled Task '$TaskPath$TaskName' (State: $state)."
    }
}

function Uninstall-BrokerTask {
    Stop-ExistingBrokerTasks
    Stop-BrokerProcesses

    $removedAny = $false
    foreach ($candidatePath in @($TaskPath, '\')) {
        $existing = Get-ScheduledTask -TaskPath $candidatePath -TaskName $TaskName -ErrorAction SilentlyContinue
        if ($null -ne $existing) {
            Unregister-ScheduledTask -TaskPath $candidatePath -TaskName $TaskName -Confirm:$false
            Write-Output "Unregistered Scheduled Task '$candidatePath$TaskName'."
            $removedAny = $true
        }
    }

    Remove-EmptyTaskFolder -FolderPath $TaskPath

    if (-not $removedAny) {
        Write-Output "Scheduled Task '$TaskPath$TaskName' was not registered; nothing to remove."
    }
}

if (-not (Test-IsAdministrator)) {
    throw 'This script requires Administrator privileges to manage the elevated ShanGui Broker Scheduled Task.'
}

switch ($Action) {
    'Install'   { Install-BrokerTask }
    'Uninstall' { Uninstall-BrokerTask }
}
