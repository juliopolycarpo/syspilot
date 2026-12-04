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
    Add-Type -Namespace SysPilotTest -Name ConsoleCodePage -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern uint GetConsoleCP();
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleCP(uint codePage);
'@
    $before = [Console]::InputEncoding
    $codePageBefore = [SysPilotTest.ConsoleCodePage]::GetConsoleCP()
    try {
        try {
            [Console]::InputEncoding = [Text.Encoding]::UTF8
        } catch {
            throw "(console input encoding): expected to set UTF-8 for the byte order mark test | received: $($_.Exception.Message)"
        }
        # A `chcp` after .NET read the encoding: the console moves to 437
        # while .NET keeps UTF-8 cached. A swap through the setter wrote that
        # cached 65001 back to the console.
        if (-not [SysPilotTest.ConsoleCodePage]::SetConsoleCP(437)) {
            throw "(console code page): expected to set 437 for the byte order mark test | received: error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
        }
        $lines = $null
        $code = Invoke-BoundedProcess -What 'binary-reading program' -FilePath $powershell -Arguments '-NoProfile', '-Command', $hex -InputFile $binaryInput -Seconds 60 -Output ([ref] $lines)
        Assert-Equal 'exit code of a program that reads every byte value' 0 $code
        Assert-Equal 'bytes a program read under a UTF-8 console, without a byte order mark' ([BitConverter]::ToString($allBytes)) (@($lines) -join '|')
        Assert-Equal 'console code page after the call' 437 ([int] [SysPilotTest.ConsoleCodePage]::GetConsoleCP())
        Assert-Equal 'console input encoding after the call' 'utf-8 with 3 preamble bytes' "$([Console]::InputEncoding.WebName) with $([Console]::InputEncoding.GetPreamble().Length) preamble bytes"
    } finally {
        [Console]::InputEncoding = $before
        $null = [SysPilotTest.ConsoleCodePage]::SetConsoleCP($codePageBefore)
    }

    # The same from a Windows PowerShell 5.1 with no console, where any call
    # that sets the console's code page fails. It caches UTF-8 with its mark,
    # as a system set to UTF-8 does, and prints what its program read. That
    # program gets a console of its own, which may flash a window. Progress
    # is off: Add-Type's would reach the captured lines as CLIXML.
    $library = (Join-Path $PSScriptRoot 'bounded-process.ps1') -replace "'", "''"
    $noConsole = @"
`$ErrorActionPreference = 'Stop'
`$ProgressPreference = 'SilentlyContinue'
. '$library'
Add-Type -Namespace SysPilotTest -Name NoConsole -MemberDefinition '[DllImport("kernel32.dll")] public static extern bool FreeConsole();'
`$null = [SysPilotTest.NoConsole]::FreeConsole()
(Get-ConsoleInputEncodingField).SetValue(`$null, [Text.Encoding]::UTF8)
`$read = `$null
`$code = Invoke-BoundedProcess -What 'reader without a console' -FilePath '$($powershell -replace "'", "''")' -Arguments '-NoProfile', '-Command', '$hex' -InputFile '$($binaryInput -replace "'", "''")' -Seconds 60 -Output ([ref] `$read)
[Console]::Out.WriteLine(@(`$read) -join '|')
exit `$code
"@
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($noConsole))
    $lines = $null
    $code = Invoke-BoundedProcess -What 'program with no console' -FilePath $powershell -Arguments '-NoProfile', '-EncodedCommand', $encoded -Seconds 60 -Output ([ref] $lines)
    Assert-Equal 'bytes a program read when started with no console' ([BitConverter]::ToString($allBytes)) (@($lines) -join '|')
    Assert-Equal 'exit code of a program started with no console' 0 $code
} finally {
    Remove-Item -LiteralPath $bracketFolder -Recurse -Force -ErrorAction SilentlyContinue
}

# The field a start swaps holds what [Console]::InputEncoding returns in
# Windows PowerShell 5.1. PowerShell 7 never swaps it, and runs on a .NET
# without it, where looking it up fails by name.
if ($PSVersionTable.PSEdition -eq 'Desktop') {
    $encoding = [Console]::InputEncoding
    $cached = (Get-ConsoleInputEncodingField).GetValue($null)
    Assert-Equal 'field behind [Console]::InputEncoding holds what the getter returned' $true ([object]::ReferenceEquals($encoding, $cached))
} else {
    $message = Get-ThrownMessage { Get-ConsoleInputEncodingField }
    Assert-Equal 'failure to find the field outside .NET Framework' $true ($message.StartsWith('(standard input): expected a private static Encoding field _inputEncoding on [Console] in .NET Framework | received: '))
}

Complete-Assertion 'bounded process'
