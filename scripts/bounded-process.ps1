# Runs a program and waits for it, but not forever: CI's package test used
# to wait on msiexec with no limit, so one that hung held the job until its
# timeout and lost its logs (#136). Dot-source this file.

# The lines a program wrote to the two files `Invoke-BoundedProcess` gave it
# for its output and its errors, the output first. A file that isn't there
# means the program wrote nothing. The program writes UTF-8, which is not what
# Windows PowerShell 5.1 assumes of a file without a byte order mark.
function Read-CapturedLine([string[]] $Path) {
    foreach ($file in $Path) {
        if (Test-Path -LiteralPath $file) {
            Get-Content -LiteralPath $file -Encoding UTF8
        }
    }
}

# Runs `$FilePath` with `$Arguments`, waits up to `$Seconds` for it to end
# and returns its exit code. One still running then is stopped, with every
# process it started, and the call fails naming `$What`, so the caller's own
# clean-up and logs follow. The children go too because one left running
# keeps the output of a CI step open, and the step then outlives its own
# time limit.
#
# With `$Output`, a [ref], the lines the program printed (and then those it
# wrote as errors) are stored in it, as an array, once the program has ended.
# A program stopped for running past its limit has its lines in the message
# of the failure, since the caller never gets to read `$Output`.
function Invoke-BoundedProcess {
    param(
        [Parameter(Mandatory)] [string] $What,
        [Parameter(Mandatory)] [string] $FilePath,
        [string[]] $Arguments = @(),
        [Parameter(Mandatory)] [int] $Seconds,
        [ref] $Output
    )
    # Start-Process refuses an empty -ArgumentList, so it is passed only
    # when there is one.
    $start = @{ FilePath = $FilePath; PassThru = $true; NoNewWindow = $true }
    if ($Arguments.Count -gt 0) {
        $start.ArgumentList = $Arguments
    }
    # Two files: Start-Process refuses one for both streams.
    $captured = @()
    if ($Output) {
        $name = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-bounded-$([guid]::NewGuid())"
        $captured = "$name.out", "$name.err"
        $start.RedirectStandardOutput = $captured[0]
        $start.RedirectStandardError = $captured[1]
    }
    try {
        $process = Start-Process @start
        # Read once now: without an open handle, Windows PowerShell can report
        # no exit code for a process that has already ended.
        $null = $process.Handle
        if (-not $process.WaitForExit($Seconds * 1000)) {
            # taskkill and not Stop-Process: /T ends the children as well.
            # Local to this function: under 'Stop', Windows PowerShell would end
            # the caller at a line taskkill writes to stderr, such as for a
            # child that ended by itself in the meantime.
            $ErrorActionPreference = 'Continue'
            $killer = Join-Path $env:SystemRoot 'System32/taskkill.exe'
            $null = & $killer /PID $process.Id /T /F 2>&1
            # Gone before the caller goes on, so nothing it does races it.
            $null = $process.WaitForExit(10000)
            $printed = if ($Output) { @(Read-CapturedLine $captured) -join ' ' }
            $before = if ($printed) { ", it printed: $printed" } else { '' }
            throw "($What): expected $([IO.Path]::GetFileName($FilePath)) to end within $Seconds s | received: still running, so it was stopped$before"
        }
        if ($Output) {
            $Output.Value = @(Read-CapturedLine $captured)
        }
        $process.ExitCode
    } finally {
        if ($captured) {
            Remove-Item -LiteralPath $captured -Force -ErrorAction SilentlyContinue
        }
    }
}
