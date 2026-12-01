<#
.SYNOPSIS
    Checks that Get-AppWindowDiagnostic reports on a process that shows no
    window, and never fails doing so.

.DESCRIPTION
    Runs a hidden Windows PowerShell that sleeps, which owns no SysPilot
    window and loads no UI toolkit, and one that has already ended, and checks
    that every field of the report is there in the shape the failure message
    of test-package.ps1 relies on. Needs nothing else, so CI runs it, in
    PowerShell 7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-app-diagnostics.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'app-diagnostics.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

$powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$scratch = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-diagnostics-$PID"
$instance = 'SysPilot-Test.diagnostics'
# The fields in the order the failure message lists them. Split by hand:
# Group-Object and Sort-Object would not tell a missing field from a moved one.
$expectedNames = 'process', 'processor time', 'threads', 'modules', 'windows', 'service', 'events', 'dump'

# The part of `$Lines` named `$Name`, without the name; none when it is not there.
function Get-Field([string[]] $Lines, [string] $Name) {
    $prefix = "${Name}: "
    $line = @($Lines | Where-Object { $_.StartsWith($prefix, [StringComparison]::Ordinal) }) | Select-Object -First 1
    if ($null -eq $line) { return $null }
    $line.Substring($prefix.Length)
}

# The names of the lines, in order.
function Get-FieldName([string[]] $Lines) {
    @($Lines | ForEach-Object { $_.Substring(0, $_.IndexOf(': ')) })
}

$sleeping = $null
try {
    New-Item -ItemType Directory -Force $scratch | Out-Null

    # 1. A process that is alive and has no window: every field, with a dump.
    $sleeping = Start-Process $powershell -ArgumentList '-NoProfile', '-Command', 'Start-Sleep 60' -WindowStyle Hidden -PassThru
    $null = $sleeping.Handle
    $report = @(Get-AppWindowDiagnostic -Process $sleeping -Instance $instance -DumpFolder $scratch)
    Assert-Equal 'running: field names' ($expectedNames -join ', ') ((Get-FieldName $report) -join ', ')
    Assert-Equal 'running: process' 'running' (Get-Field $report 'process')
    Assert-Equal 'running: processor time shape' $true ((Get-Field $report 'processor time') -match '^\d+\.\d\d s, then \d+\.\d\d s after 1 s \((idle|busy)\)$')
    Assert-Equal 'running: threads shape' $true ((Get-Field $report 'threads') -match '^[1-9]\d* then [1-9]\d*$')
    $modules = Get-Field $report 'modules'
    Assert-Equal 'running: no UI toolkit in a shell' $true ($modules -like 'Microsoft.UI.Xaml.dll loaded: False; Windows App Runtime modules *last loaded: *')
    # Whether the shell loaded modules named like the runtime's is its own
    # business; that it names its last ones is the diagnostic's.
    Assert-Equal 'running: last modules are named' $true ($modules -match 'last loaded: \S+\.(dll|exe|ni\.dll)')
    Assert-Equal 'running: windows' $true ((Get-Field $report 'windows') -match '^(none|0x[0-9a-f]+ class=.* visible=(True|False) title=.*)$')
    Assert-Equal 'running: service' "$instance is not installed" (Get-Field $report 'service')
    Assert-Equal 'running: events present' $true ($null -ne (Get-Field $report 'events'))
    $dump = Get-Field $report 'dump'
    Assert-Equal 'running: dump says what came of it' $true ($dump -match '^(written .+\.dmp \(\d+\.\d\d MB\)|not written: .+)$')
    if ($dump -like 'written *') {
        $file = Join-Path $scratch "syspilot-no-window-$($sleeping.Id).dmp"
        Assert-Equal 'running: dump file exists' $true (Test-Path -LiteralPath $file)
        Assert-Equal 'running: dump file has content' $true ((Get-Item -LiteralPath $file).Length -gt 0)
    }
    Assert-Equal 'running: still running after the report' $false $sleeping.HasExited

    # 2. No dump folder and no instance: those parts say they were not asked.
    $bare = @(Get-AppWindowDiagnostic -Process $sleeping)
    Assert-Equal 'bare: field names' ($expectedNames -join ', ') ((Get-FieldName $bare) -join ', ')
    Assert-Equal 'bare: dump' 'not requested' (Get-Field $bare 'dump')
    Assert-Equal 'bare: service' 'not asked' (Get-Field $bare 'service')
    Assert-Equal 'bare: events' 'not asked' (Get-Field $bare 'events')

    # 3. A dump past the limit is deleted, not kept. (When the dumper is not
    # there at all, the field says that instead, and there is nothing to check.)
    $limit = $script:DumpLimitBytes
    $script:DumpLimitBytes = 1
    try {
        $refused = @(Get-AppWindowDiagnostic -Process $sleeping -DumpFolder $scratch)
    } finally {
        $script:DumpLimitBytes = $limit
    }
    $oversize = Get-Field $refused 'dump'
    Assert-Equal 'over the limit: dump says why' $true ($oversize -match '^not written: ')
    if ($oversize -like '*so it was deleted') {
        Assert-Equal 'over the limit: dump deleted' $false (Test-Path -LiteralPath (Join-Path $scratch "syspilot-no-window-$($sleeping.Id).dmp"))
    }

    # 4. A process that has ended: the exit code, and nothing thrown.
    $ended = Start-Process $powershell -ArgumentList '-NoProfile', '-Command', 'exit 3' -WindowStyle Hidden -PassThru
    $null = $ended.Handle
    $ended.WaitForExit()
    $after = @(Get-AppWindowDiagnostic -Process $ended -Instance $instance -DumpFolder $scratch)
    Assert-Equal 'ended: field names' ($expectedNames -join ', ') ((Get-FieldName $after) -join ', ')
    Assert-Equal 'ended: process' 'ended with exit code 3' (Get-Field $after 'process')
    Assert-Equal 'ended: processor time' 'not read, the process ended' (Get-Field $after 'processor time')
    Assert-Equal 'ended: modules' 'not read, the process ended' (Get-Field $after 'modules')
    Assert-Equal 'ended: windows' 'none' (Get-Field $after 'windows')
    Assert-Equal 'ended: dump' 'not written: the process ended' (Get-Field $after 'dump')
} finally {
    if ($sleeping -and -not $sleeping.HasExited) {
        Stop-Process -Id $sleeping.Id -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'app diagnostics'
