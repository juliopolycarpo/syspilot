<#
.SYNOPSIS
    Says what an app that shows no window was doing. Dot-source it; it is not
    run directly.

.DESCRIPTION
    test-package.ps1 starts the installed app and waits for its window. When
    none comes, a bare "no window" tells nothing about whether the app hung,
    was busy, never loaded its UI toolkit or was waiting on the service
    (#251). Get-AppWindowDiagnostic collects what separates those cases, once,
    at the moment of the failure.

    It is best effort and bounded: each part has its own try/catch and says
    "unavailable (reason)" when it can't answer, the one thing that can wait
    (the event log) runs in a job with a time limit, and the dump has its own.
    It never throws.

.EXAMPLE
    . (Join-Path $PSScriptRoot 'app-diagnostics.ps1')
    Get-AppWindowDiagnostic -Process $app -Instance 'SysPilot-Test.msi' -DumpFolder $logs
#>

. (Join-Path $PSScriptRoot 'window-finder.ps1')
. (Join-Path $PSScriptRoot 'bounded-process.ps1')

# The CI artifact a dump is uploaded in has to stay small enough to download.
# A minidump with stacks is about 0.6 MB; one that came out larger than this
# is not what was asked for, and is deleted.
$script:DumpLimitBytes = 100MB

# Seconds with no processor time to spare a second apart for "hung": a
# process that used less than this over one second isn't doing anything.
$script:IdleSeconds = 0.05

function Format-DiagnosticNumber([double] $Value) {
    # Invariant: the decimal separator of the machine would change the shape
    # of the line the test and a reader look for.
    $Value.ToString('0.00', [Globalization.CultureInfo]::InvariantCulture)
}

# One line, trimmed: event messages run over many lines.
function Format-DiagnosticText([string] $Text, [int] $Limit = 200) {
    $one = ($Text -replace '\s+', ' ').Trim()
    if ($one.Length -gt $Limit) { $one.Substring(0, $Limit) + '...' } else { $one }
}

# The last `$Count` Application event log entries written by `$Source`, as a
# list of "time message". Runs in a job that is stopped after `$Seconds`:
# Get-WinEvent has no time limit of its own.
function Get-DiagnosticEvent([string] $Source, [int] $Count, [int] $Seconds) {
    $job = Start-Job -ArgumentList $Source, $Count -ScriptBlock {
        param($Source, $Count)
        try {
            $found = @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = $Source } -MaxEvents $Count -ErrorAction Stop)
            foreach ($event in $found) {
                '{0} {1}' -f $event.TimeCreated.ToString('HH:mm:ss'), $event.Message
            }
        } catch {
            # How Get-WinEvent says there are none, or that the source has
            # never written one (it is not registered then).
            if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound*' -and $_.FullyQualifiedErrorId -notlike 'NoMatchingProvidersFound*') { throw }
        }
    }
    try {
        if (-not (Wait-Job $job -Timeout $Seconds)) {
            return @("unavailable (no answer in $Seconds s)")
        }
        @(Receive-Job $job -ErrorAction Stop | ForEach-Object { Format-DiagnosticText "$_" })
    } finally {
        Stop-Job $job -ErrorAction SilentlyContinue
        Remove-Job $job -Force -ErrorAction SilentlyContinue
    }
}

# A minidump of the running `$Process` in `$Folder`, through the dumper
# Windows ships (comsvcs.dll, which needs the rights the CI job has). Says
# what came of it in one line, whichever way it went.
function Write-DiagnosticDump([Diagnostics.Process] $Process, [string] $Folder, [int] $Seconds) {
    $rundll = Join-Path $env:SystemRoot 'System32\rundll32.exe'
    $dumper = Join-Path $env:SystemRoot 'System32\comsvcs.dll'
    foreach ($tool in $rundll, $dumper) {
        if (-not (Test-Path -LiteralPath $tool)) {
            return "not written: $tool is missing"
        }
    }
    New-Item -ItemType Directory -Force $Folder | Out-Null
    $file = Join-Path $Folder "syspilot-no-window-$($Process.Id).dmp"
    Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue
    # The dumper reads its own command line; a path with a space needs quotes.
    $target = if ($file.Contains(' ')) { "`"$file`"" } else { $file }
    $failure = $null
    try {
        # With the DLL path unquoted, as here, the dumper writes a 0.6 MB
        # minidump with the threads' stacks, with or without a trailing
        # `full`: what a hang needs. Only a quoted DLL path writes all memory
        # (230 MB for an idle shell), and that run did not end within 15 s
        # when started through Start-Process.
        $code = Invoke-BoundedProcess -What 'minidump' -FilePath $rundll -Arguments "$dumper,", 'MiniDump', "$($Process.Id)", $target -Seconds $Seconds
    } catch {
        $failure = $_.Exception.Message
    }
    $written = Get-Item -LiteralPath $file -ErrorAction SilentlyContinue
    if ($failure) {
        Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue
        return "not written: $failure"
    }
    if (-not $written) {
        return "not written: rundll32 exited with $code and left no file"
    }
    if ($written.Length -gt $script:DumpLimitBytes) {
        Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue
        return "not written: the dump came out at $(Format-DiagnosticNumber ($written.Length / 1MB)) MB, more than the $(Format-DiagnosticNumber ($script:DumpLimitBytes / 1MB)) MB allowed, so it was deleted"
    }
    "written $file ($((Format-DiagnosticNumber ($written.Length / 1MB))) MB)"
}

# What `$Process`, an app that has shown no window, is doing, as lines of
# "name: value": process, processor time, threads, modules, windows,
# service, events, dump. `$Instance` names the service and the event log
# source to look at; `$DumpFolder` asks for a minidump there.
function Get-AppWindowDiagnostic {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)] [Diagnostics.Process] $Process,
        [string] $Instance,
        [string] $DumpFolder,
        [int] $DumpSeconds = 60,
        [int] $EventSeconds = 15
    )
    $ErrorActionPreference = 'Continue'
    $fields = [Collections.Generic.List[string]]::new()
    # One part of the answer: what the script block returns, or why it can't.
    $record = {
        param([string] $Name, [scriptblock] $Body)
        try {
            $value = & $Body
            $fields.Add("${Name}: $value")
        } catch {
            $fields.Add("${Name}: unavailable ($(Format-DiagnosticText $_.Exception.Message))")
        }
    }

    $alive = $false
    try {
        $Process.Refresh()
        $alive = -not $Process.HasExited
    } catch {
        # Reported by the first part below.
    }
    $identity = $Process.Id

    & $record 'process' {
        if ($Process.HasExited) {
            $code = $Process.ExitCode
            "ended with exit code $(if ($null -eq $code) { 'unknown' } else { $code })"
        } else {
            'running'
        }
    }

    # Two looks a second apart: a process that used no processor time is
    # waiting on something, one that did is busy, and either is a different
    # place to look.
    $threads = @{ Note = $null }
    & $record 'processor time' {
        if (-not $alive) { return 'not read, the process ended' }
        $before = Get-Process -Id $identity -ErrorAction Stop
        $cpuBefore = $before.TotalProcessorTime.TotalSeconds
        $threadsBefore = $before.Threads.Count
        Start-Sleep -Seconds 1
        $after = Get-Process -Id $identity -ErrorAction Stop
        $cpuAfter = $after.TotalProcessorTime.TotalSeconds
        $threads.Note = "$threadsBefore then $($after.Threads.Count)"
        $verdict = if (($cpuAfter - $cpuBefore) -gt $script:IdleSeconds) { 'busy' } else { 'idle' }
        "$(Format-DiagnosticNumber $cpuBefore) s, then $(Format-DiagnosticNumber $cpuAfter) s after 1 s ($verdict)"
    }
    & $record 'threads' {
        if ($threads.Note) { $threads.Note } else { 'not read' }
    }

    & $record 'modules' {
        if (-not $alive) { return 'not read, the process ended' }
        $names = @(Get-Process -Id $identity -ErrorAction Stop | ForEach-Object { $_.Modules } | ForEach-Object { $_.ModuleName })
        $xaml = @($names | Where-Object { $_ -eq 'Microsoft.UI.Xaml.dll' }).Count -gt 0
        $runtime = @($names | Where-Object { $_ -like 'Microsoft.WindowsAppRuntime*' -or $_ -like 'Microsoft.UI.*' -or $_ -like 'Microsoft.Windows.*' }).Count
        # The modules come in load order: the last ones say how far it got.
        $last = @($names | Select-Object -Last 5) -join ', '
        "Microsoft.UI.Xaml.dll loaded: $xaml; Windows App Runtime modules (Microsoft.WindowsAppRuntime*, Microsoft.UI.*, Microsoft.Windows.*): $runtime of $($names.Count); last loaded: $last"
    }

    & $record 'windows' {
        $found = @([SysPilot.WindowFinder]::DescribeWindows([uint32] $identity))
        if ($found.Count -eq 0) { 'none' } else { $found -join ' | ' }
    }

    & $record 'service' {
        if (-not $Instance) { return 'not asked' }
        $service = Get-Service -Name $Instance -ErrorAction SilentlyContinue
        if ($service) { "$Instance is $($service.Status)" } else { "$Instance is not installed" }
    }

    & $record 'events' {
        if (-not $Instance) { return 'not asked' }
        $found = @(Get-DiagnosticEvent $Instance 5 $EventSeconds)
        if ($found.Count -eq 0) { "none from $Instance" } else { $found -join ' / ' }
    }

    & $record 'dump' {
        if (-not $DumpFolder) { return 'not requested' }
        if (-not $alive) { return 'not written: the process ended' }
        Write-DiagnosticDump $Process $DumpFolder $DumpSeconds
    }

    $fields.ToArray()
}
