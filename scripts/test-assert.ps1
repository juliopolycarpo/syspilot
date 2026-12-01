<#
.SYNOPSIS
    Checks the exit code and the report of Complete-Assertion, the end of
    every script test.

.DESCRIPTION
    Writes scratch scripts that dot-source assert.ps1 and run them in a new
    shell, after a native command that failed, the way a step of CI calls a
    test and then reads $LASTEXITCODE. A script with every case passing has to
    leave 0 there, not the code of that command; one with a failed case has to
    leave 1 and list each failure. Needs nothing else, so CI runs it, in
    PowerShell 7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-assert.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'assert.ps1')

$assertScript = Join-Path $PSScriptRoot 'assert.ps1'
$shell = [Diagnostics.Process]::GetCurrentProcess().MainModule.FileName
$scratch = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-assert-$PID"

# A script of the cases in `$Body` that ends with Complete-Assertion.
function New-CaseScript([string] $Name, [string] $Body) {
    $path = Join-Path $scratch "$Name.ps1"
    Set-Content -LiteralPath $path -Value ". '$assertScript'", $Body, "Complete-Assertion '$Name'"
    $path
}

# Runs `$Script` in a new shell of the kind running this one, straight after
# `cmd /c exit 128` (the code taskkill gives for a tree with a process that
# already ended), and returns the shell's exit code, which is the
# $LASTEXITCODE the script left, and everything it wrote.
function Invoke-CaseScript([string] $Script) {
    # Local to this function: under 'Stop', Windows PowerShell ends the caller
    # at the first line the child writes to stderr when 2>&1 reads it.
    $ErrorActionPreference = 'Continue'
    $command = "cmd /c exit 128; & '$Script'; exit `$LASTEXITCODE"
    $lines = & $shell -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command $command 2>&1 | ForEach-Object { "$_" }
    [pscustomobject] @{ Code = $LASTEXITCODE; Output = $lines -join "`n" }
}

# Records a failure unless `$Output` matches the wildcard `$Pattern`, naming
# the output received, which Assert-Equal on a bool would not.
function Assert-Output([string] $Case, [string] $Output, [string] $Pattern) {
    if ($Output -notlike $Pattern) {
        Add-AssertionFailure "($Case): expected output like $Pattern | received: $Output"
    }
}

try {
    New-Item -ItemType Directory -Force $scratch | Out-Null

    # 1. Every case passes: exit code 0 although the command before it failed.
    $passing = Invoke-CaseScript (New-CaseScript 'passing' "Assert-Equal 'sum' 4 (2 + 2)")
    Assert-Equal 'passing: exit code' 0 $passing.Code
    Assert-Output 'passing: report' $passing.Output '*passing: all cases passed*'

    # 2. Two cases fail: exit code 1, both are listed, and no pass is claimed.
    $failing = Invoke-CaseScript (New-CaseScript 'failing' "Assert-Equal 'sum' 5 (2 + 2)`nAssert-Equal 'product' 5 (2 * 2)")
    Assert-Equal 'failing: exit code' 1 $failing.Code
    Assert-Output 'failing: first failure' $failing.Output '*(sum): expected 5 | received: 4*'
    Assert-Output 'failing: second failure' $failing.Output '*(product): expected 5 | received: 4*'
    Assert-Equal 'failing: no pass claimed' $false ($failing.Output -like '*all cases passed*')
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'assert'
