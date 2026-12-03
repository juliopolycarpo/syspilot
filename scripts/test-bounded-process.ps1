<#
.SYNOPSIS
    Checks that Invoke-BoundedProcess returns a program's exit code and
    stops one that runs past its limit, and that it captures what a program
    prints, also for one it had to stop.

.DESCRIPTION
    Runs Windows PowerShell as the program: once ending at once with a
    known code, once sleeping past a five-second limit with a child of
    its own; and whoami with no arguments. Both processes of the sleeping
    one are stopped again if the call did not stop them. Needs nothing
    else, so CI runs it, in PowerShell 7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-bounded-process.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'bounded-process.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

$powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'

$code = Invoke-BoundedProcess -What 'quick program' -FilePath $powershell -Arguments '-NoProfile', '-Command', 'exit 3' -Seconds 60
Assert-Equal 'exit code of a program that ends in time' 3 $code

# With -Output, what the program printed and what it wrote as errors come
# back, and the files that held them are gone.
$leftBefore = @(Get-ChildItem -LiteralPath ([IO.Path]::GetTempPath()) -Filter 'SysPilot-bounded-*').Count
$lines = $null
$printer = "`"'a line'; 'another line'; [Console]::Error.WriteLine('an error line'); exit 4`""
$code = Invoke-BoundedProcess -What 'printing program' -FilePath $powershell -Arguments '-NoProfile', '-Command', $printer -Seconds 60 -Output ([ref] $lines)
Assert-Equal 'exit code of a program whose output is captured' 4 $code
Assert-Equal 'captured lines, output first' 'a line|another line|an error line' (@($lines) -join '|')
Assert-Equal 'capture files removed' $leftBefore @(Get-ChildItem -LiteralPath ([IO.Path]::GetTempPath()) -Filter 'SysPilot-bounded-*').Count
$lines = $null
$code = Invoke-BoundedProcess -What 'silent program' -FilePath $powershell -Arguments '-NoProfile', '-Command', 'exit 0' -Seconds 60 -Output ([ref] $lines)
Assert-Equal 'captured lines of a program that prints nothing' '' (@($lines) -join '|')

# A program stopped for running past its limit has what it printed in the
# failure, since the caller never gets to read -Output.
$lines = $null
$hanging = "`"[Console]::Out.WriteLine('before the hang'); Start-Sleep 60`""
$message = ''
try {
    Invoke-BoundedProcess -What 'hanging program' -FilePath $powershell -Arguments '-NoProfile', '-Command', $hanging -Seconds 5 -Output ([ref] $lines) | Out-Null
} catch {
    $message = $_.Exception.Message
}
Assert-Equal 'failure of a captured program past its limit' '(hanging program): expected powershell.exe to end within 5 s | received: still running, so it was stopped, it printed: before the hang' $message
Assert-Equal 'capture files removed after a stop' $leftBefore @(Get-ChildItem -LiteralPath ([IO.Path]::GetTempPath()) -Filter 'SysPilot-bounded-*').Count

# The sleeping program writes its process ID first, so the test can look
# for it by ID afterwards instead of guessing how long it takes to start.
# It starts a child that does the same: a child left running is what kept
# a CI step open past its limit.
$pidFile = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-bounded-$PID.txt"
$childPidFile = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-bounded-child-$PID.txt"
Remove-Item -LiteralPath $pidFile, $childPidFile -ErrorAction SilentlyContinue
$slow = "Start-Process '$powershell' -NoNewWindow -ArgumentList '-NoProfile', '-Command', 'Set-Content ''$childPidFile'' `$PID; Start-Sleep 60'; " +
    "while (-not (Test-Path '$childPidFile')) { Start-Sleep -Milliseconds 50 }; Set-Content '$pidFile' `$PID; Start-Sleep 60"
$started = Get-Date
$message = ''
# Long enough for the program and its child to start and write their IDs
# (about 1 s on a development machine, in either shell), short enough not to
# be most of the test's time. A limit that is too short is not missed: the
# assertions on the two IDs below fail.
$limit = 5
try {
    try {
        Invoke-BoundedProcess -What 'slow program' -FilePath $powershell -Arguments '-NoProfile', '-Command', "`"$slow`"" -Seconds $limit | Out-Null
    } catch {
        $message = $_.Exception.Message
    }
    $waited = ((Get-Date) - $started).TotalSeconds
    Assert-Equal 'failure of a program past its limit' $true ($message -like "(slow program): expected powershell.exe to end within $limit s | received: still running*")
    Assert-Equal 'returned well before the program would have ended' $true ($waited -lt 30)
    $childId = if (Test-Path -LiteralPath $pidFile) { [int] (Get-Content -LiteralPath $pidFile) } else { 0 }
    Assert-Equal 'program past its limit wrote its process ID' $true ($childId -gt 0)
    Assert-Equal 'program past its limit stopped' $false ([bool] (Get-Process -Id $childId -ErrorAction SilentlyContinue))
    $grandchildId = if (Test-Path -LiteralPath $childPidFile) { [int] (Get-Content -LiteralPath $childPidFile) } else { 0 }
    Assert-Equal 'child of the program past its limit wrote its process ID' $true ($grandchildId -gt 0)
    Assert-Equal 'child of the program past its limit stopped' $false ([bool] (Get-Process -Id $grandchildId -ErrorAction SilentlyContinue))
} finally {
    # If Invoke-BoundedProcess stopped nothing, the program and its child
    # sleep for 60 s and can keep the output of a CI step open. Only a
    # PowerShell is stopped, in case the ID was reused since.
    foreach ($file in $pidFile, $childPidFile) {
        $leftId = if (Test-Path -LiteralPath $file) { [int] (Get-Content -LiteralPath $file -ErrorAction SilentlyContinue) } else { 0 }
        if ($leftId -gt 0) {
            Get-Process -Id $leftId -ErrorAction SilentlyContinue |
                Where-Object { $_.ProcessName -eq 'powershell' } |
                Stop-Process -Force -ErrorAction SilentlyContinue
        }
    }
    Remove-Item -LiteralPath $pidFile, $childPidFile -ErrorAction SilentlyContinue
}

# No arguments at all is a call of its own: Start-Process refuses an empty list.
$code = Invoke-BoundedProcess -What 'program without arguments' -FilePath (Join-Path $env:SystemRoot 'System32\whoami.exe') -Seconds 60
Assert-Equal 'exit code of a program run without arguments' 0 $code

Complete-Assertion 'bounded process'
