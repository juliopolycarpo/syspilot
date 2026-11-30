<#
.SYNOPSIS
    Checks that Invoke-BoundedProcess returns a program's exit code and
    stops one that runs past its limit.

.DESCRIPTION
    Runs Windows PowerShell as the program: once ending at once with a
    known code, once sleeping past a three-second limit; and whoami with no
    arguments. Needs nothing else, so CI runs it, in PowerShell 7 and in
    Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-bounded-process.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'bounded-process.ps1')

$failures = @()
function Assert-Equal($Case, $Expected, $Received) {
    if ($Expected -ne $Received) {
        $script:failures += "($Case): expected $Expected | received: $Received"
    }
}

$powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'

$code = Invoke-BoundedProcess -What 'quick program' -FilePath $powershell -Arguments '-NoProfile', '-Command', 'exit 3' -Seconds 60
Assert-Equal 'exit code of a program that ends in time' 3 $code

# The sleeping program writes its process ID first, so the test can look
# for it by ID afterwards instead of guessing how long it takes to start.
$pidFile = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-bounded-$PID.txt"
Remove-Item -LiteralPath $pidFile -ErrorAction SilentlyContinue
$started = Get-Date
$message = ''
try {
    Invoke-BoundedProcess -What 'slow program' -FilePath $powershell -Arguments '-NoProfile', '-Command', "Set-Content '$pidFile' `$PID; Start-Sleep 60" -Seconds 3 | Out-Null
} catch {
    $message = $_.Exception.Message
}
$waited = ((Get-Date) - $started).TotalSeconds
Assert-Equal 'failure of a program past its limit' $true ($message -like '(slow program): expected powershell.exe to end within 3 s | received: still running*')
Assert-Equal 'returned well before the program would have ended' $true ($waited -lt 30)
$childId = if (Test-Path -LiteralPath $pidFile) { [int] (Get-Content -LiteralPath $pidFile) } else { 0 }
Assert-Equal 'program past its limit wrote its process ID' $true ($childId -gt 0)
Assert-Equal 'program past its limit stopped' $false ([bool] (Get-Process -Id $childId -ErrorAction SilentlyContinue))
Remove-Item -LiteralPath $pidFile -ErrorAction SilentlyContinue

# No arguments at all is a call of its own: Start-Process refuses an empty list.
$code = Invoke-BoundedProcess -What 'program without arguments' -FilePath (Join-Path $env:SystemRoot 'System32\whoami.exe') -Seconds 60
Assert-Equal 'exit code of a program run without arguments' 0 $code

if ($failures) {
    $failures | ForEach-Object { Write-Error $_ -ErrorAction Continue }
    exit 1
}
'bounded process: all cases passed'
