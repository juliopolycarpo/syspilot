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

# The private static field behind [Console]::InputEncoding in .NET Framework,
# which Windows PowerShell 5.1 runs on. It has no
# ProcessStartInfo.StandardInputEncoding: Process.Start wraps the pipe in a
# StreamWriter in [Console]::InputEncoding and flushes its preamble at once,
# so with a UTF-8 console every input began with a byte order mark and
# sign-release.ps1 checked a signature over the wrong bytes (#441).
#
# The bytes go to the writer's BaseStream, so only that preamble reaches the
# program. Invoke-BoundedProcess puts an encoding without one in this field
# for the start and then the saved value back. It doesn't use the setter:
# that also calls SetConsoleCP, which fails with no console and, since the
# getter caches the code page it first read, would set the console back to
# that one after a `chcp`. PowerShell 7 drops the preamble itself.
function Get-ConsoleInputEncodingField {
    $field = [Console].GetField('_inputEncoding', [Reflection.BindingFlags] 'NonPublic, Static')
    if (-not $field -or $field.FieldType -ne [Text.Encoding]) {
        throw "(standard input): expected a private static Encoding field _inputEncoding on [Console] in .NET Framework | received: $(if ($field) { $field.FieldType } else { 'no such field' }) in $([Environment]::Version)"
    }
    $field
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
# With `$InputFile`, the bytes of that file, and only those, are the
# program's standard input (see Get-ConsoleInputEncodingField). The limit
# covers feeding it too, so a program that never reads it is stopped, not
# waited on.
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
        # The cached input encoding, swapped for the start only. Swapped inside
        # the try, so the finally restores it whatever stops the start; the
        # saved value is $null when nothing had read the encoding yet.
        $field = $null
        $saved = $null
        try {
            if ($source -and $PSVersionTable.PSEdition -eq 'Desktop') {
                $field = Get-ConsoleInputEncodingField
                $saved = $field.GetValue($null)
                $field.SetValue($null, (New-Object Text.UTF8Encoding $false))
            }
            $process = [Diagnostics.Process]::Start($info)
        } finally {
            # Only the start reads it: the writer keeps the encoding it got.
            if ($field) { $field.SetValue($null, $saved) }
        }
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
