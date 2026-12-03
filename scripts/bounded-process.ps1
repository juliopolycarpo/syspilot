# Runs a program and waits for it, but not forever: CI's package test used
# to wait on msiexec with no limit, so one that hung held the job until its
# timeout and lost its logs (#136). Dot-source this file.
#
# The program is started through System.Diagnostics.Process, not
# Start-Process: its -RedirectStandardInput, -RedirectStandardOutput and
# -RedirectStandardError read their argument as a wildcard pattern, so a
# file in a folder with brackets in its name (a checkout, or a user name,
# with `[1]`) fails with "cannot find the file". Here the streams are read
# and written in memory, and the input file is opened by its literal path.

# The lines of `$Text`, as Get-Content would give them: no empty last line.
function Split-CapturedText([string] $Text) {
    if ($Text) {
        $lines = @($Text -split "`r?`n")
        if ($lines[-1] -eq '') {
            $lines = @($lines | Select-Object -First ($lines.Count - 1))
        }
        $lines
    }
}

# The text a stream task read, waiting a little for it: a child that
# outlived its parent can hold the pipe open past the parent's end.
function Get-StreamText($Task) {
    if ($Task.Wait(10000)) { $Task.Result } else { '' }
}

# Runs `$FilePath` with `$Arguments` (each is joined with spaces, as
# Start-Process does, so a caller quotes what holds a space), waits up to
# `$Seconds` for it to end and returns its exit code. One still running then
# is stopped, with every process it started, and the call fails naming
# `$What`, so the caller's own clean-up and logs follow. The children go too
# because one left running keeps the output of a CI step open, and the step
# then outlives its own time limit.
#
# With `$Output`, a [ref], the lines the program printed (and then those it
# wrote as errors) are stored in it, as an array, once the program has ended.
# A program stopped for running past its limit has its lines in the message
# of the failure, since the caller never gets to read `$Output`. Without it
# the program shares this console's output.
#
# With `$InputFile`, the bytes of that file are the program's standard input.
# The limit covers feeding it too, so a program that never reads it is
# stopped, not waited on.
function Invoke-BoundedProcess {
    param(
        [Parameter(Mandatory)] [string] $What,
        [Parameter(Mandatory)] [string] $FilePath,
        [string[]] $Arguments = @(),
        [Parameter(Mandatory)] [int] $Seconds,
        [ref] $Output,
        [string] $InputFile
    )
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $FilePath
    $info.Arguments = $Arguments -join ' '
    $info.UseShellExecute = $false
    if ($Output) {
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        # The program writes UTF-8, which is not what Windows PowerShell 5.1
        # assumes of a stream.
        $info.StandardOutputEncoding = [Text.Encoding]::UTF8
        $info.StandardErrorEncoding = [Text.Encoding]::UTF8
    }
    if ($InputFile) {
        $info.RedirectStandardInput = $true
    }
    $source = $null
    $process = $null
    try {
        if ($InputFile) {
            $source = [IO.File]::OpenRead($InputFile)
        }
        $process = [Diagnostics.Process]::Start($info)
        $deadline = (Get-Date).AddSeconds($Seconds)
        # Both streams are read from the start, so a program that fills one
        # pipe can't block on it while this waits on the other.
        $out = $null
        $err = $null
        if ($Output) {
            $out = $process.StandardOutput.ReadToEndAsync()
            $err = $process.StandardError.ReadToEndAsync()
        }
        $fed = $true
        if ($source) {
            $feed = $source.CopyToAsync($process.StandardInput.BaseStream)
            $left = [Math]::Max(0, [int] ($deadline - (Get-Date)).TotalMilliseconds)
            try { $fed = $feed.Wait($left) } catch [AggregateException] {
                # The program ended before it read everything: its exit
                # code says what it made of the input.
            }
            if ($fed) {
                try { $process.StandardInput.Close() } catch [IO.IOException] { }
            }
        }
        $left = [Math]::Max(0, [int] ($deadline - (Get-Date)).TotalMilliseconds)
        if (-not ($fed -and $process.WaitForExit($left))) {
            # taskkill and not Stop-Process: /T ends the children as well.
            # Local to this function: under 'Stop', Windows PowerShell would end
            # the caller at a line taskkill writes to stderr, such as for a
            # child that ended by itself in the meantime.
            $ErrorActionPreference = 'Continue'
            $killer = Join-Path $env:SystemRoot 'System32/taskkill.exe'
            $null = & $killer /PID $process.Id /T /F 2>&1
            # Gone before the caller goes on, so nothing it does races it.
            $null = $process.WaitForExit(10000)
            $printed = if ($Output) { (@(Split-CapturedText (Get-StreamText $out)) + @(Split-CapturedText (Get-StreamText $err))) -join ' ' }
            $before = if ($printed) { ", it printed: $printed" } else { '' }
            throw "($What): expected $([IO.Path]::GetFileName($FilePath)) to end within $Seconds s | received: still running, so it was stopped$before"
        }
        if ($Output) {
            $Output.Value = @(Split-CapturedText (Get-StreamText $out)) + @(Split-CapturedText (Get-StreamText $err))
        }
        $process.ExitCode
    } finally {
        if ($source) { $source.Dispose() }
        if ($process) { $process.Dispose() }
    }
}
