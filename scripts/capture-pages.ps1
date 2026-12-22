<#
.SYNOPSIS
    Captures every page of the app in demo mode, for the visual review.

.DESCRIPTION
    Starts `syspilot --demo` once per page and level, waits for the demo's
    sensors to draw a few seconds of history, saves the window as a PNG
    under target/ui-shots and closes the app. Nothing on the system is
    changed: the demo has no service behind it.

.EXAMPLE
    ./scripts/capture-pages.ps1
    ./scripts/capture-pages.ps1 -Pages home,privacy -Levels advanced -Scenario no-driver

.EXAMPLE
    # The fans page in each fan scenario: fan-control, fan-read-only,
    # fan-no-driver, fan-unknown-board.
    ./scripts/capture-pages.ps1 -Pages fans -Levels advanced -Scenario fan-control

.EXAMPLE
    # The tuning page with values held back, and on a PC with nothing to tune.
    ./scripts/capture-pages.ps1 -Pages tuning -Levels advanced -Scenario tuning-held
    ./scripts/capture-pages.ps1 -Pages tuning -Levels advanced -Scenario tuning-none

.EXAMPLE
    # The power page after SysPilot stopped putting the settings back, on a
    # desktop PC without a battery or a lid, and when the plans can't be read.
    ./scripts/capture-pages.ps1 -Pages power -Scenario power-held
    ./scripts/capture-pages.ps1 -Pages power -Scenario power-desktop
    ./scripts/capture-pages.ps1 -Pages power -Scenario power-unreadable

.EXAMPLE
    # The time and language page after SysPilot stopped putting the settings
    # back, with a clock sync that failed.
    ./scripts/capture-pages.ps1 -Pages time-and-language -Scenario region-held
#>
[CmdletBinding()]
param(
    [string[]] $Pages = @('home', 'performance', 'power', 'time-and-language', 'privacy',
        'security', 'windows-update', 'reliability', 'look-and-feel', 'edge', 'processes', 'sensors', 'fans', 'tuning', 'system', 'custom-actions',
        'history', 'settings'),
    [string[]] $Levels = @('simple', 'advanced'),
    [string[]] $Themes = @('dark', 'light'),
    [string] $Scenario = 'healthy',
    [string] $Language = '',
    [string] $Profile = 'debug',
    # Seconds to let the page settle before the capture.
    [int] $SettleSeconds = 5
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'window-finder.ps1')
$root = Split-Path -Parent $PSScriptRoot
$app = Join-Path $root "target\x86_64-pc-windows-msvc\$Profile\syspilot.exe"
if (-not (Test-Path -LiteralPath $app)) {
    throw "(app): expected a built app at $app | received: nothing. Run cargo build -p syspilot-ui first."
}

foreach ($theme in $Themes) {
    foreach ($level in $Levels) {
        foreach ($page in $Pages) {
            # These pages only exist at the Advanced level.
            if ($level -eq 'simple' -and $page -in 'fans', 'tuning', 'custom-actions', 'history') {
                continue
            }
            $argsList = @('--demo', $Scenario, '--page', $page, '--level', $level, '--theme', $theme)
            if ($Language -ne '') {
                $argsList += @('--language', $Language)
            }
            $process = Start-Process $app -PassThru -ArgumentList $argsList
            try {
                # The settling time counts from the window, not from the
                # start of the process: a slow start would eat it.
                Wait-SysPilotWindow -ProcessId $process.Id | Out-Null
                Start-Sleep -Seconds $SettleSeconds
                # From the repository root, not the current location: capture-window.ps1
                # resolves a relative path against where the script was started.
                & (Join-Path $PSScriptRoot 'capture-window.ps1') -ProcessId $process.Id `
                    -Path (Join-Path $root "target\ui-shots\$Scenario-$theme-$level-$page.png")
            } finally {
                Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
            }
        }
    }
}
