<#
.SYNOPSIS
    Checks that Invoke-BoundedProcess returns a program's exit code and
    stops one that runs past its limit, that it captures what a program
    prints, also for one it had to stop, and that a program's input is the
    input file's bytes and nothing more.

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
# back.
$lines = $null
$printer = "`"'a line'; 'another line'; [Console]::Error.WriteLine('an error line'); exit 4`""
$code = Invoke-BoundedProcess -What 'printing program' -FilePath $powershell -Arguments '-NoProfile', '-Command', $printer -Seconds 60 -Output ([ref] $lines)
Assert-Equal 'exit code of a program whose output is captured' 4 $code
Assert-Equal 'captured lines, output first' 'a line|another line|an error line' (@($lines) -join '|')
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

# A file on the standard input, read by its literal path: a folder named
# `releases [1]` is a wildcard set to Start-Process -RedirectStandardInput,
# which failed with "cannot find the file".
$bracketFolder = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-input [1] ($PID)"
$null = [IO.Directory]::CreateDirectory($bracketFolder)
try {
    $inputFile = Join-Path $bracketFolder 'input.txt'
    Set-Content -LiteralPath $inputFile -Value 'hello from the file'
    # Exits 7 when it reads the file's text, 1 when it reads anything else.
    $reader = "`"if ([Console]::In.ReadToEnd().Trim() -eq 'hello from the file') { exit 7 } else { exit 1 }`""
    $code = Invoke-BoundedProcess -What 'reading program' -FilePath $powershell -Arguments '-NoProfile', '-Command', $reader -InputFile $inputFile -Seconds 60
    Assert-Equal 'exit code of a program that reads a file in a folder with brackets' 7 $code

    # Input and captured output together: the program echoes the file back.
    $lines = $null
    $echo = "`"[Console]::In.ReadToEnd().Trim().ToUpper()`""
    $code = Invoke-BoundedProcess -What 'echoing program' -FilePath $powershell -Arguments '-NoProfile', '-Command', $echo -InputFile $inputFile -Seconds 60 -Output ([ref] $lines)
    Assert-Equal 'output of a program that echoes its input file' 'HELLO FROM THE FILE' (@($lines) -join '|')

    # One that ignores its input and hangs is stopped at the limit.
    $message = ''
    try {
        Invoke-BoundedProcess -What 'ignoring program' -FilePath $powershell -Arguments '-NoProfile', '-Command', 'Start-Sleep 60' -InputFile $inputFile -Seconds 5 | Out-Null
    } catch {
        $message = $_.Exception.Message
    }
    Assert-Equal 'failure of a program with input past its limit' '(ignoring program): expected powershell.exe to end within 5 s | received: still running, so it was stopped' $message

    # The 21 bytes above fit the pipe's buffer, so that program is only waited
    # on. Two MB do not: with nobody reading, the feed itself can't finish
    # inside the limit, and the call stops the program from there. Without
    # the limit on the feed the call waits until the program ends by itself
    # (30 s here) and then returns its exit code instead of failing.
    $bigInput = Join-Path $bracketFolder 'big-input.bin'
    [IO.File]::WriteAllBytes($bigInput, (New-Object byte[] (2MB)))
    $message = ''
    $started = Get-Date
    try {
        Invoke-BoundedProcess -What 'never-reading program' -FilePath $powershell -Arguments '-NoProfile', '-Command', 'Start-Sleep 30' -InputFile $bigInput -Seconds 2 | Out-Null
    } catch {
        $message = $_.Exception.Message
    }
    $waited = ((Get-Date) - $started).TotalSeconds
    Assert-Equal 'failure of a program that never reads a large input' '(never-reading program): expected powershell.exe to end within 2 s | received: still running, so it was stopped' $message
    Assert-Equal 'large input stopped at the limit, not when the program ended' $true ($waited -lt 20)

    # Every byte value, as a package is, under a UTF-8 console input encoding
    # with a byte order mark: Windows PowerShell 5.1 fed that mark ahead of
    # the file, so sign-release.ps1 refused a good signature (#441). CI's
    # console isn't UTF-8, so the test makes it so. The program prints the
    # bytes it read as hex.
    $binaryInput = Join-Path $bracketFolder 'all-bytes.bin'
    $allBytes = [byte[]] (0..255)
    [IO.File]::WriteAllBytes($binaryInput, $allBytes)
    $hex = "`"`$in = [Console]::OpenStandardInput(); `$read = New-Object IO.MemoryStream; `$in.CopyTo(`$read); [BitConverter]::ToString(`$read.ToArray())`""
    $before = [Console]::InputEncoding
    try {
        try {
            [Console]::InputEncoding = [Text.Encoding]::UTF8
        } catch {
            throw "(console input encoding): expected to set UTF-8 for the byte order mark test | received: $($_.Exception.Message)"
        }
        $lines = $null
        $code = Invoke-BoundedProcess -What 'binary-reading program' -FilePath $powershell -Arguments '-NoProfile', '-Command', $hex -InputFile $binaryInput -Seconds 60 -Output ([ref] $lines)
        Assert-Equal 'exit code of a program that reads every byte value' 0 $code
        Assert-Equal 'bytes a program read under a UTF-8 console, without a byte order mark' ([BitConverter]::ToString($allBytes)) (@($lines) -join '|')
        Assert-Equal 'console input encoding after the call' 'utf-8 with 3 preamble bytes' "$([Console]::InputEncoding.WebName) with $([Console]::InputEncoding.GetPreamble().Length) preamble bytes"
    } finally {
        [Console]::InputEncoding = $before
    }
} finally {
    Remove-Item -LiteralPath $bracketFolder -Recurse -Force -ErrorAction SilentlyContinue
}

# The encoding a start swaps in, by the console's: UTF-8 loses its byte
# order mark and keeps its code page, one with no mark needs no swap, and
# any other with a mark is refused by name instead of fed into the input.
$plain = Get-InputEncodingWithoutPreamble ([Text.Encoding]::UTF8)
Assert-Equal 'encoding swapped in for UTF-8 with a byte order mark' 'code page 65001 with 0 preamble bytes' "code page $($plain.CodePage) with $($plain.GetPreamble().Length) preamble bytes"
Assert-Equal 'encoding swapped in for UTF-8 without a byte order mark' $true ($null -eq (Get-InputEncodingWithoutPreamble (New-Object Text.UTF8Encoding $false)))
Assert-Equal 'encoding swapped in for ASCII' $true ($null -eq (Get-InputEncodingWithoutPreamble ([Text.Encoding]::ASCII)))
Assert-Equal 'failure for UTF-32 with a byte order mark' '(standard input): expected a console input encoding with no byte order mark, or UTF-8 | received: utf-32' (Get-ThrownMessage { Get-InputEncodingWithoutPreamble ([Text.Encoding]::UTF32) })

Complete-Assertion 'bounded process'
