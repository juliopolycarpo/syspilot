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

# What writes the dump, in a process of its own.
$script:DumpScript = Join-Path $PSScriptRoot 'dump-process.ps1'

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

# What the threads of a process are doing, as "state xN" in the order of how
# many there are: a thread that waits says what for ("Wait/WrLpcReply"), which
# is what tells a hang on a reply from one on a lock or on nothing at all. The
# start address is left out on purpose: Windows reports the same one for every
# thread (the runtime's thread start stub), so it names none of them.
function Format-DiagnosticThreadState($Threads) {
    $states = @(foreach ($thread in $Threads) {
        try {
            $state = "$($thread.ThreadState)"
            # The wait reason can only be read of a thread that waits: it
            # throws for any other.
            if ($state -eq 'Wait') { $state = "Wait/$($thread.WaitReason)" }
            if ($state) { $state } else { 'unknown' }
        } catch {
            # The thread ended between the look at the process and this one.
            'unknown'
        }
    })
    if ($states.Count -eq 0) { return 'none' }
    @($states | Group-Object | Sort-Object @{ Expression = 'Count'; Descending = $true }, Name | ForEach-Object { "$($_.Name) x$($_.Count)" }) -join ', '
}

# The module names of the process `$ProcessId`, in the order they were loaded.
function Get-DiagnosticModuleName([int] $ProcessId) {
    @(Get-Process -Id $ProcessId -ErrorAction Stop | ForEach-Object { $_.Modules } | ForEach-Object { $_.ModuleName })
}

# The names among `$Names` that come from the Windows App Runtime. Besides its
# own (Microsoft.WindowsAppRuntime*, Microsoft.UI.*, Microsoft.Windows.*) the
# runtime loads Microsoft.Internal.* ones (WarpPal, FrameworkUdk, ...), which
# a start that stops early would show first.
function Select-DiagnosticRuntimeModule([string[]] $Names) {
    @($Names | Where-Object { $_ -like 'Microsoft.WindowsAppRuntime*' -or $_ -like 'Microsoft.UI.*' -or $_ -like 'Microsoft.Windows.*' -or $_ -like 'Microsoft.Internal.*' })
}

# How many modules `$Names` has and the last `$Count` loaded, which say how
# far a start got: "34 modules, last loaded: a.dll, b.dll, c.dll".
function Format-DiagnosticModuleTail([string[]] $Names, [int] $Count = 3) {
    $last = @($Names | Select-Object -Last $Count) -join ', '
    "$($Names.Count) modules, last loaded: $last"
}

# The module count and the last few loaded of the process `$ProcessId`, for a
# start that went well, to compare a failing one with. Never throws: a passing
# run isn't worth failing for a line of context.
function Get-AppModuleSummary([int] $ProcessId, [int] $Count = 3) {
    try {
        Format-DiagnosticModuleTail (Get-DiagnosticModuleName $ProcessId) $Count
    } catch {
        "modules unavailable ($(Format-DiagnosticText $_.Exception.Message))"
    }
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

# A minidump of the running `$Process` in `$Folder`, written by
# dump-process.ps1 (MiniDumpWriteDump) in a process of its own that is stopped
# after `$Seconds`: a target that hung can hold its dumper too. Says what came
# of it in one line, whichever way it went, with the error Windows gave.
function Write-DiagnosticDump([Diagnostics.Process] $Process, [string] $Folder, [int] $Seconds) {
    New-Item -ItemType Directory -Force $Folder | Out-Null
    $file = Join-Path $Folder "syspilot-no-window-$($Process.Id).dmp"
    $reasonFile = "$file.error"
    Remove-Item -LiteralPath $file, $reasonFile -ErrorAction SilentlyContinue
    # The shell this one runs in: each of the two the scripts support then
    # compiles and runs the dumper as it is, and none is needed besides it.
    $shell = [Diagnostics.Process]::GetCurrentProcess().MainModule.FileName
    # Start-Process joins the arguments with spaces, so a path needs its quotes.
    $arguments = '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', "`"$script:DumpScript`"", '-ProcessId', "$($Process.Id)", '-Path', "`"$file`""
    $failure = $null
    try {
        $code = Invoke-BoundedProcess -What 'minidump' -FilePath $shell -Arguments $arguments -Seconds $Seconds
    } catch {
        $failure = $_.Exception.Message
    }
    $written = Get-Item -LiteralPath $file -ErrorAction SilentlyContinue
    # What dump-process.ps1 says went wrong, when it got far enough to say.
    $reason = $null
    if (Test-Path -LiteralPath $reasonFile) {
        $reason = (Get-Content -LiteralPath $reasonFile -Raw).Trim()
    }
    Remove-Item -LiteralPath $reasonFile -ErrorAction SilentlyContinue
    if (-not $failure -and $code -ne 0) {
        $failure = if ($reason) { $reason } else { "the dumper exited with $code and said nothing" }
    }
    if ($failure) {
        Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue
        # The usual cause of a dump that can't be read: the app went away
        # while the rest of the report was being collected.
        $Process.Refresh()
        if ($Process.HasExited) {
            $failure += "; the process ended (exit code $($Process.ExitCode)) before it was dumped"
        }
        return "not written: $failure"
    }
    if (-not $written) {
        return 'not written: the dumper exited with 0 and left no file'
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
        # What each thread waits for is read from the second look, before the
        # dump: it stays in the report if the dump fails or never ends.
        $threads.Note = "$threadsBefore then $($after.Threads.Count); $(Format-DiagnosticThreadState $after.Threads)"
        $verdict = if (($cpuAfter - $cpuBefore) -gt $script:IdleSeconds) { 'busy' } else { 'idle' }
        "$(Format-DiagnosticNumber $cpuBefore) s, then $(Format-DiagnosticNumber $cpuAfter) s after 1 s ($verdict)"
    }
    & $record 'threads' {
        if ($threads.Note) { $threads.Note } else { 'not read' }
    }

    & $record 'modules' {
        if (-not $alive) { return 'not read, the process ended' }
        $names = Get-DiagnosticModuleName $identity
        $xaml = @($names | Where-Object { $_ -eq 'Microsoft.UI.Xaml.dll' }).Count -gt 0
        $runtime = (Select-DiagnosticRuntimeModule $names).Count
        # The modules come in load order: the last ones say how far it got.
        $last = @($names | Select-Object -Last 5) -join ', '
        "Microsoft.UI.Xaml.dll loaded: $xaml; Windows App Runtime modules (Microsoft.WindowsAppRuntime*, Microsoft.UI.*, Microsoft.Windows.*, Microsoft.Internal.*): $runtime of $($names.Count); last loaded: $last"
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
