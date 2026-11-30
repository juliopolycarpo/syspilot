# Runs a program and waits for it, but not forever: CI's package test used
# to wait on msiexec with no limit, so one that hung held the job until its
# timeout and lost its logs (#136). Dot-source this file.

# Runs `$FilePath` with `$Arguments`, waits up to `$Seconds` for it to end
# and returns its exit code. One still running then is stopped, and the
# call fails naming `$What`, so the caller's own clean-up and logs follow.
function Invoke-BoundedProcess {
    param(
        [Parameter(Mandatory)] [string] $What,
        [Parameter(Mandatory)] [string] $FilePath,
        [string[]] $Arguments = @(),
        [Parameter(Mandatory)] [int] $Seconds
    )
    # Start-Process refuses an empty -ArgumentList, so it is passed only
    # when there is one.
    $start = @{ FilePath = $FilePath; PassThru = $true; NoNewWindow = $true }
    if ($Arguments.Count -gt 0) {
        $start.ArgumentList = $Arguments
    }
    $process = Start-Process @start
    # Read once now: without an open handle, Windows PowerShell can report
    # no exit code for a process that has already ended.
    $null = $process.Handle
    if (-not $process.WaitForExit($Seconds * 1000)) {
        Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        # Gone before the caller goes on, so nothing it does races it.
        $null = $process.WaitForExit(10000)
        throw "($What): expected $([IO.Path]::GetFileName($FilePath)) to end within $Seconds s | received: still running, so it was stopped"
    }
    $process.ExitCode
}
