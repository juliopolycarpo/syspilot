<#
.SYNOPSIS
    Checks that Invoke-BoundedProcess returns a program's exit code and
    stops one that runs past its limit.

.DESCRIPTION
    Runs Windows PowerShell as the program: once ending at once with a
    known code, once sleeping past a one-second limit. Needs nothing else,
    so CI runs it, in PowerShell 7 and in Windows PowerShell 5.1.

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

# A marker file the sleeping program writes only if it is not stopped.
$marker = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-bounded-$PID.txt"
Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue
$started = Get-Date
$message = ''
try {
    Invoke-BoundedProcess -What 'slow program' -FilePath $powershell -Arguments '-NoProfile', '-Command', "Start-Sleep 5; Set-Content '$marker' 'not stopped'" -Seconds 1 | Out-Null
} catch {
    $message = $_.Exception.Message
}
$waited = ((Get-Date) - $started).TotalSeconds
Assert-Equal 'failure of a program past its limit' $true ($message -like '(slow program): expected powershell.exe to end within 1 s | received: still running*')
Assert-Equal 'returned before the program would have ended' $true ($waited -lt 4)
Start-Sleep -Seconds 5
Assert-Equal 'program past its limit stopped' $false (Test-Path -LiteralPath $marker)
Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue

if ($failures) {
    $failures | ForEach-Object { Write-Error $_ -ErrorAction Continue }
    exit 1
}
'bounded process: all cases passed'
