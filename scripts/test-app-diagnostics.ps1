<#
.SYNOPSIS
    Checks that Get-AppWindowDiagnostic reports on a process that shows no
    window, and never fails doing so.

.DESCRIPTION
    Runs a hidden Windows PowerShell that sleeps, which owns no SysPilot
    window and loads no UI toolkit, and one that has already ended, and checks
    that every field of the report is there in the shape the failure message
    of test-package.ps1 relies on. The sleeping one is also dumped, for real:
    the file has to be a minidump with the threads and modules, under the size
    limit, and a dump that can't be written has to say why; a relative path
    for it is relative to PowerShell's location. A second one hangs on an
    event after loading a Microsoft.Internal.* library: its report has to say
    what the threads wait for and count that library as a runtime module, and
    its dump has to list it. The package test reaches
    that code only when the app shows no window, so this is where it runs on
    every push. Needs nothing else, so CI runs it, in PowerShell 7 and in
    Windows PowerShell 5.1.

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

# The stream types of the minidump at `$Path`, none when it is not one. The
# header is "MDMP", a version, the number of streams and where their directory
# is; each entry of the directory is a type, a size and an offset, 4 bytes
# each. Type 3 is the list of threads, with their stacks, and 4 the modules.
function Get-DumpStreamType([string] $Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    if ($bytes.Length -lt 32 -or [Text.Encoding]::ASCII.GetString($bytes, 0, 4) -ne 'MDMP') { return @() }
    $count = [BitConverter]::ToUInt32($bytes, 8)
    $directory = [BitConverter]::ToUInt32($bytes, 12)
    @(for ($entry = 0; $entry -lt $count; $entry++) { [BitConverter]::ToUInt32($bytes, $directory + 12 * $entry) })
}

# "5 then 5; Wait/UserRequest x4, Running x1": the thread count a second
# apart, then each state of thread with how many threads are in it.
$threadsShape = '^[1-9]\d* then [1-9]\d*; \w+(/\w+)? x[1-9]\d*(, \w+(/\w+)? x[1-9]\d*)*$'
# A runtime module that no shell loads, named the way the Windows App Runtime
# names its own (WarpPal, FrameworkUdk, ...).
$probeName = 'Microsoft.Internal.DiagnosticsProbe.dll'

# The text of the module list of the minidump at `$Path`: the names in it are
# UTF-16 strings, so the file is read as that, from either byte.
function Get-DumpText([string] $Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    [Text.Encoding]::Unicode.GetString($bytes) + [Text.Encoding]::Unicode.GetString($bytes, 1, $bytes.Length - 2)
}

# A process whose main thread waits on an event nobody sets, which is a hang,
# after it has loaded `$Library`. Returns it once the library is among its
# modules, so what is read of it next is not a race with the load.
function Start-HangingFixture([string] $Folder, [string] $Library) {
    $script = Join-Path $Folder 'hanging-fixture.ps1'
    Set-Content -LiteralPath $script -Value @'
param([string] $Library)
Add-Type -Namespace Fixture -Name Loader -MemberDefinition '[DllImport("kernel32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr LoadLibraryW(string path);'
if ([Fixture.Loader]::LoadLibraryW($Library) -eq [IntPtr]::Zero) { exit 2 }
$null = (New-Object Threading.ManualResetEvent $false).WaitOne()
'@
    $process = Start-Process $powershell -ArgumentList '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$script`"", "`"$Library`"" -WindowStyle Hidden -PassThru
    $null = $process.Handle
    $deadline = (Get-Date).AddSeconds(60)
    while ($true) {
        $process.Refresh()
        if ($process.HasExited) {
            throw "(hanging fixture): expected the process to load $Library and wait | received: it ended with exit code $($process.ExitCode)"
        }
        # A process that is still starting can refuse to list its modules.
        $loaded = @(try { Get-DiagnosticModuleName $process.Id } catch { })
        if (@($loaded | Where-Object { $_ -eq (Split-Path -Leaf $Library) }).Count -gt 0) { return $process }
        if ((Get-Date) -gt $deadline) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
            throw "(hanging fixture): expected $Library among the modules within 60 s | received: not loaded"
        }
        Start-Sleep -Milliseconds 200
    }
}

# A process id nothing uses. Ids are multiples of 4: walk down from a high one.
function Get-FreeProcessId {
    $id = 4194300
    while (Get-Process -Id $id -ErrorAction SilentlyContinue) { $id -= 4 }
    $id
}

$sleeping = $null
$hanging = $null
try {
    New-Item -ItemType Directory -Force $scratch | Out-Null

    # 1. A process that is alive and has no window: every field, with a dump.
    # It serves every step below, after slow ones (a dumper stopped at its
    # limit, children bounded at 60 s), so it sleeps for much longer than the
    # test runs; the `finally` stops it.
    $sleeping = Start-Process $powershell -ArgumentList '-NoProfile', '-Command', 'Start-Sleep 600' -WindowStyle Hidden -PassThru
    $null = $sleeping.Handle
    $report = @(Get-AppWindowDiagnostic -Process $sleeping -Instance $instance -DumpFolder $scratch)
    Assert-Equal 'running: field names' ($expectedNames -join ', ') ((Get-FieldName $report) -join ', ')
    Assert-Equal 'running: process' 'running' (Get-Field $report 'process')
    Assert-Equal 'running: processor time shape' $true ((Get-Field $report 'processor time') -match '^\d+\.\d\d s, then \d+\.\d\d s after 1 s \((idle|busy)\)$')
    Assert-Equal 'running: threads shape' $true ((Get-Field $report 'threads') -match $threadsShape)
    $modules = Get-Field $report 'modules'
    Assert-Equal 'running: no UI toolkit in a shell' $true ($modules -like 'Microsoft.UI.Xaml.dll loaded: False; Windows App Runtime modules *last loaded: *')
    # Whether the shell loaded modules named like the runtime's is its own
    # business; that it names its last ones is the diagnostic's.
    Assert-Equal 'running: last modules are named' $true ($modules -match 'last loaded: \S+\.(dll|exe|ni\.dll)')
    Assert-Equal 'running: windows' $true ((Get-Field $report 'windows') -match '^(none|0x[0-9a-f]+ class=.* visible=(True|False) title=.*)$')
    Assert-Equal 'running: service' "$instance is not installed" (Get-Field $report 'service')
    Assert-Equal 'running: events present' $true ($null -ne (Get-Field $report 'events'))
    # A live process has to be dumped, in both shells: the first dumper
    # (rundll32 with comsvcs.dll) wrote nothing in PowerShell 7 and passed
    # this test when it accepted "not written" (#251). Where the dump can't be
    # written the field says why, and this fails with that reason in it.
    $dump = Get-Field $report 'dump'
    $file = Join-Path $scratch "syspilot-no-window-$($sleeping.Id).dmp"
    Assert-Equal 'running: dump' "written $file" ($dump -replace ' \(\d+\.\d\d MB\)$')
    Assert-Equal 'running: dump file exists' $true (Test-Path -LiteralPath $file)
    if (Test-Path -LiteralPath $file) {
        $size = (Get-Item -LiteralPath $file).Length
        $sizeShown = if ($size -gt 0 -and $size -le $script:DumpLimitBytes) { "1 to $script:DumpLimitBytes bytes" } else { "$size bytes" }
        Assert-Equal 'running: dump file size' "1 to $script:DumpLimitBytes bytes" $sizeShown
        $head = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($file), 0, 4)
        Assert-Equal 'running: dump file signature' 'MDMP' $head
        $streams = @(Get-DumpStreamType $file)
        Assert-Equal 'running: dump has the thread list (stream 3)' $true ($streams -contains 3)
        Assert-Equal 'running: dump has the module list (stream 4)' $true ($streams -contains 4)
    }
    Assert-Equal 'running: no reason file left' $false (Test-Path -LiteralPath "$file.error")
    Assert-Equal 'running: still running after the report' $false $sleeping.HasExited

    # 1b. A hung process that has loaded a Microsoft.Internal.* module (what
    # the app is, as far as #251 shows): the states its threads wait in and the
    # runtime module are in the report itself, and a dump of it, taken the way
    # the package test takes it (the process of this session, started by this
    # one, dumped from a shell of its own), has that module in its list.
    $probe = Join-Path $scratch $probeName
    # Any DLL does; a signed one of Windows loads where App Control is on.
    Copy-Item -LiteralPath (Join-Path $env:SystemRoot 'System32\version.dll') -Destination $probe
    $hanging = Start-HangingFixture $scratch $probe
    $hangReport = @(Get-AppWindowDiagnostic -Process $hanging -Instance $instance -DumpFolder $scratch)
    Assert-Equal 'hanging: field names' ($expectedNames -join ', ') ((Get-FieldName $hangReport) -join ', ')
    Assert-Equal 'hanging: process' 'running' (Get-Field $hangReport 'process')
    $hangThreads = Get-Field $hangReport 'threads'
    Assert-Equal 'hanging: threads shape' $true ($hangThreads -match $threadsShape)
    # A hung process has threads that wait, and the report says for what.
    Assert-Equal 'hanging: threads say what they wait for' $true ($hangThreads -match 'Wait/[A-Za-z]+ x[1-9]')
    $hangModules = Get-Field $hangReport 'modules'
    Assert-Equal 'hanging: runtime modules label names Microsoft.Internal.*' $true ($hangModules.Contains('Microsoft.Internal.*)'))
    $runtimeCount = if ($hangModules -match 'Microsoft\.Internal\.\*\): (\d+) of \d+;') { [int] $Matches[1] } else { 0 }
    Assert-Equal 'hanging: Microsoft.Internal.* module counted as a runtime module' $true ($runtimeCount -ge 1)
    $hangFile = Join-Path $scratch "syspilot-no-window-$($hanging.Id).dmp"
    Assert-Equal 'hanging: dump' "written $hangFile" ((Get-Field $hangReport 'dump') -replace ' \(\d+\.\d\d MB\)$')
    if (Test-Path -LiteralPath $hangFile) {
        Assert-Equal 'hanging: dump has the module list (stream 4)' $true (@(Get-DumpStreamType $hangFile) -contains 4)
        Assert-Equal "hanging: dump lists $probeName" $true ((Get-DumpText $hangFile).Contains($probeName))
    }
    Assert-Equal 'hanging: still running after the report' $false $hanging.HasExited
    $summary = Get-AppModuleSummary $hanging.Id
    Assert-Equal 'module summary of the hung process' $true ($summary -match '^[1-9]\d* modules, last loaded: \S+(, \S+){2}$')

    # 1c. The pieces of the report, on made-up input, where the real process
    # would not show a case: names the runtime loads, threads that are
    # running, waiting, or gone.
    $names = 'app.exe', 'ntdll.dll', 'Microsoft.UI.Xaml.dll', 'Microsoft.WindowsAppRuntime.dll', 'Microsoft.Windows.ApplicationModel.dll', 'Microsoft.Internal.WarpPal.dll', 'Microsoft.Internal.FrameworkUdk.dll', 'Microsoft.Web.dll', 'Internal.dll'
    Assert-Equal 'runtime modules' 'Microsoft.UI.Xaml.dll, Microsoft.WindowsAppRuntime.dll, Microsoft.Windows.ApplicationModel.dll, Microsoft.Internal.WarpPal.dll, Microsoft.Internal.FrameworkUdk.dll' ((Select-DiagnosticRuntimeModule $names) -join ', ')
    Assert-Equal 'module tail' '9 modules, last loaded: Microsoft.Internal.FrameworkUdk.dll, Microsoft.Web.dll, Internal.dll' (Format-DiagnosticModuleTail $names)
    Assert-Equal 'module tail of none' '0 modules, last loaded: ' (Format-DiagnosticModuleTail @())
    $missingProcess = Get-FreeProcessId
    Assert-Equal 'module summary of a process that is gone' $true ((Get-AppModuleSummary $missingProcess) -like 'modules unavailable (*)')
    $vanishing = New-Object PSObject
    $vanishing | Add-Member ScriptProperty ThreadState { throw 'the thread ended' }
    $waiting = [pscustomobject] @{ ThreadState = 'Wait'; WaitReason = 'WrLpcReply' }
    $running = [pscustomobject] @{ ThreadState = 'Running' }
    Assert-Equal 'thread states' 'Wait/WrLpcReply x2, Running x1, unknown x1' (Format-DiagnosticThreadState @($running, $waiting, $vanishing, $waiting))
    Assert-Equal 'thread states of none' 'none' (Format-DiagnosticThreadState @())

    # 2. No dump folder and no instance: those parts say they were not asked.
    $bare = @(Get-AppWindowDiagnostic -Process $sleeping)
    Assert-Equal 'bare: field names' ($expectedNames -join ', ') ((Get-FieldName $bare) -join ', ')
    Assert-Equal 'bare: dump' 'not requested' (Get-Field $bare 'dump')
    Assert-Equal 'bare: service' 'not asked' (Get-Field $bare 'service')
    Assert-Equal 'bare: events' 'not asked' (Get-Field $bare 'events')

    # 3. A dump past the limit is deleted, not kept.
    $limit = $script:DumpLimitBytes
    $script:DumpLimitBytes = 1
    try {
        $refused = @(Get-AppWindowDiagnostic -Process $sleeping -DumpFolder $scratch)
    } finally {
        $script:DumpLimitBytes = $limit
    }
    $oversize = (Get-Field $refused 'dump') -replace 'at \d+\.\d\d MB', 'at N MB'
    Assert-Equal 'over the limit: dump says why' 'not written: the dump came out at N MB, more than the 0.00 MB allowed, so it was deleted' $oversize
    Assert-Equal 'over the limit: dump deleted' $false (Test-Path -LiteralPath (Join-Path $scratch "syspilot-no-window-$($sleeping.Id).dmp"))

    # 4. A dumper that doesn't end is stopped at the limit of time, and says so.
    # The fake is a script with the dumper's parameters that only sleeps.
    $realDumper = $script:DumpScript
    $script:DumpScript = Join-Path $scratch 'hung-dumper.ps1'
    Set-Content -LiteralPath $script:DumpScript -Value 'param($ProcessId, $Path) Start-Sleep 120'
    try {
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $hung = Write-DiagnosticDump $sleeping $scratch 3
        $clock.Stop()
    } finally {
        $script:DumpScript = $realDumper
    }
    Assert-Equal 'hung dumper: dump says why' 'not written: (minidump): expected SHELL to end within 3 s | received: still running, so it was stopped' ($hung -replace '\w+\.exe', 'SHELL')
    Assert-Equal 'hung dumper: stopped within 30 s' $true ($clock.Elapsed.TotalSeconds -lt 30)
    Assert-Equal 'hung dumper: no dump left' $false (Test-Path -LiteralPath (Join-Path $scratch "syspilot-no-window-$($sleeping.Id).dmp"))

    # 5. A process that has ended: the exit code, and nothing thrown.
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

    # 6. A process that ends before its dump is taken (the report looks, takes
    # time on the event log, and only then dumps): the dump says what Windows
    # said and that the process had ended, and leaves no file.
    $late = Write-DiagnosticDump $ended $scratch 60
    # Windows decides which call fails on a process that has ended (the open
    # of its id, or the read of it), and words the error in the system's language.
    $lateShape = $late -replace '(OpenProcess|MiniDumpWriteDump) failed with error 0x[0-9a-f]{8}: .+; the process ended', '<call> failed with error 0x<code>: <message>; the process ended'
    Assert-Equal 'ended before the dump: says what failed' 'not written: <call> failed with error 0x<code>: <message>; the process ended (exit code 3) before it was dumped' $lateShape
    Assert-Equal 'ended before the dump: no dump left' $false (Test-Path -LiteralPath (Join-Path $scratch "syspilot-no-window-$($ended.Id).dmp"))
    Assert-Equal 'ended before the dump: no reason file left' $false (Test-Path -LiteralPath (Join-Path $scratch "syspilot-no-window-$($ended.Id).dmp.error"))

    # 7. A process id that doesn't exist: dump-process.ps1 fails with exit code
    # 1, writes no dump, and names OpenProcess and error 87 in its reason file.
    $missing = Get-FreeProcessId
    $missingFile = Join-Path $scratch 'missing.dmp'
    $shell = [Diagnostics.Process]::GetCurrentProcess().MainModule.FileName
    $missingCode = Invoke-BoundedProcess -What 'dump of a missing process' -FilePath $shell -Seconds 60 -Arguments '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', "`"$script:DumpScript`"", '-ProcessId', "$missing", '-Path', "`"$missingFile`""
    Assert-Equal 'missing process: exit code' 1 $missingCode
    Assert-Equal 'missing process: no dump' $false (Test-Path -LiteralPath $missingFile)
    $reason = if (Test-Path -LiteralPath "$missingFile.error") { (Get-Content -LiteralPath "$missingFile.error" -Raw).Trim() } else { 'no reason file' }
    Assert-Equal 'missing process: reason' 'OpenProcess failed with error 0x00000057' ($reason -replace '^(OpenProcess failed with error 0x[0-9a-f]{8}): .+$', '$1')

    # 8. A relative -Path is relative to PowerShell's location, not to the
    # process's directory, which Set-Location leaves alone: the dump used to go
    # to the directory and its reason file to the location. The child sets the
    # two apart before the call; Start-Process would start it in the location.
    $locationFolder = Join-Path $scratch 'location'
    $directoryFolder = Join-Path $scratch 'directory'
    New-Item -ItemType Directory -Force $locationFolder, $directoryFolder | Out-Null
    $relativeCommand = "[Environment]::CurrentDirectory = '$directoryFolder'; Set-Location '$locationFolder'; & '$script:DumpScript' -ProcessId $($sleeping.Id) -Path relative.dmp; exit [int] `$LASTEXITCODE"
    $relativeCode = Invoke-BoundedProcess -What 'dump to a relative path' -FilePath $shell -Seconds 60 -Arguments '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-Command', "`"$relativeCommand`""
    Assert-Equal 'relative path: exit code' 0 $relativeCode
    $inLocation = Join-Path $locationFolder 'relative.dmp'
    $found = @($inLocation, (Join-Path $directoryFolder 'relative.dmp') | Where-Object { Test-Path -LiteralPath $_ }) -join ' and '
    Assert-Equal 'relative path: where the dump is' $inLocation $found
    if (Test-Path -LiteralPath $inLocation) {
        Assert-Equal 'relative path: dump file signature' 'MDMP' ([Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($inLocation), 0, 4))
    }

    # 9. A path the file API refuses, with any exception type: Windows
    # PowerShell 5.1's .NET throws NotSupportedException for a name ending in a
    # colon (PowerShell 7's, IOException). dump-process.ps1 caught only
    # IOException and UnauthorizedAccessException, so the other one ended it
    # with no reason file. The reason file, "<name>.error", is a valid name: a
    # stream called ".error" of the file "unsupported".
    $unsupportedFile = Join-Path $scratch 'unsupported:'
    $unsupportedCode = Invoke-BoundedProcess -What 'dump to a path the file API refuses' -FilePath $shell -Seconds 60 -Arguments '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', "`"$script:DumpScript`"", '-ProcessId', "$($sleeping.Id)", '-Path', "`"$unsupportedFile`""
    Assert-Equal 'unsupported path: exit code' 1 $unsupportedCode
    # Test-Path and the other cmdlets of 5.1 refuse the name of a stream, but
    # Get-Content reads it as -Stream of the file.
    $unsupportedReason = try { (Get-Content -LiteralPath (Join-Path $scratch 'unsupported') -Stream '.error' -Raw).Trim() } catch { 'no reason file' }
    Assert-Equal 'unsupported path: reason' "creating $unsupportedFile failed" ($unsupportedReason -replace '(?s)^(creating .+ failed): .+$', '$1')
} finally {
    foreach ($fixture in $sleeping, $hanging) {
        if ($fixture -and -not $fixture.HasExited) {
            Stop-Process -Id $fixture.Id -Force -ErrorAction SilentlyContinue
            # The hung one holds its probe library: the folder can't go before it does.
            $null = $fixture.WaitForExit(10000)
        }
    }
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'app diagnostics'
