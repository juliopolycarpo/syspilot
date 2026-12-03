<#
.SYNOPSIS
    Checks Assert-Equal and Complete-Assertion, the assertions and the end of
    every script test.

.DESCRIPTION
    Writes scratch scripts that dot-source assert.ps1 and run them in a new
    shell, after a native command that failed, the way a step of CI calls a
    test and then reads $LASTEXITCODE. A script with every case passing has to
    leave 0 there, not the code of that command; one with a failed case has to
    leave 1 and list each failure. Values that PowerShell calls equal but
    that have two types, such as 0 and '', have to fail, and a list on either
    side has to throw, not be filtered by -ne. Text that differs only in case
    has to fail, unless -IgnoreCase is given. Needs nothing else,
    so CI runs it, in PowerShell 7 and in Windows PowerShell 5.1.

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

# A script that dot-sources assert.ps1 and then runs `$Body`, which ends with
# Complete-Assertion. A body that prints $script:AssertionFailures first gets each
# failure on a line of its own in the output: Write-Error output is wrapped at
# the width of the console, which would split a message.
function New-CaseScript([string] $Name, [string] $Body) {
    $path = Join-Path $scratch "$Name.ps1"
    Set-Content -LiteralPath $path -Value ". '$assertScript'", $Body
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

# Records a failure unless `$Output` contains the text `$Expected`, naming the
# output received, which Assert-Equal on a bool would not.
function Assert-Output([string] $Case, [string] $Output, [string] $Expected) {
    if (-not $Output.Contains($Expected)) {
        Add-AssertionFailure "($Case): expected output containing $Expected | received: $Output"
    }
}

try {
    New-Item -ItemType Directory -Force $scratch | Out-Null

    # 0. A list on either side is refused, not compared: `@() -ne @(1, 2)` is an
    # empty list, which reads as equal. A string is not a list, and an equal
    # pair has no failure to report.
    $listMessage = '(list): expected a single value to compare | received: a list [Object[]], join it into a string first'
    Assert-Equal 'list expected, empty' $listMessage (Get-ThrownMessage { Get-EqualityFailure 'list' @() @(1, 2) })
    Assert-Equal 'list expected, items' $listMessage (Get-ThrownMessage { Get-EqualityFailure 'list' @(1, 2) @(1, 2) })
    Assert-Equal 'list received' $listMessage (Get-ThrownMessage { Get-EqualityFailure 'list' 1 @(1, 2) })
    Assert-Equal 'list received, empty' $listMessage (Get-ThrownMessage { Get-EqualityFailure 'list' 'x' @() })
    Assert-Equal 'a list is refused by Assert-Equal' $listMessage (Get-ThrownMessage { Assert-Equal 'list' @() @(1, 2) })
    Assert-Equal 'a refused list records no failure' 0 $script:AssertionFailures.Count
    Assert-Equal 'equal strings have no failure' $null (Get-EqualityFailure 'text' 'a, b' 'a, b')
    Assert-Equal 'different strings fail' '(text): expected a | received: b' (Get-EqualityFailure 'text' 'a' 'b')
    # Text is compared with its case; -IgnoreCase opts out for a pair whose
    # case has no meaning.
    Assert-Equal 'a different case fails' '(text): expected A | received: a' (Get-EqualityFailure 'text' 'A' 'a')
    Assert-Equal 'a different case fails, the other way' '(text): expected hash | received: HASH' (Get-EqualityFailure 'text' 'hash' 'HASH')
    Assert-Equal 'a different case passes with -IgnoreCase' $null (Get-EqualityFailure 'text' 'A' 'a' -IgnoreCase)
    Assert-Equal 'a different text still fails with -IgnoreCase' '(text): expected a | received: b' (Get-EqualityFailure 'text' 'a' 'b' -IgnoreCase)
    Assert-Equal 'a different type still fails with -IgnoreCase' '(type): expected 0 [Int32] | received: nothing [String]' (Get-EqualityFailure 'type' 0 '' -IgnoreCase)
    Assert-Equal 'a thrown message' 'boom' (Get-ThrownMessage { throw 'boom' })
    Assert-Equal 'nothing thrown' 'nothing thrown' (Get-ThrownMessage { 1 + 1 })

    # 1. Every case passes, whatever the type of the equal values: exit code 0
    # although the command before it failed.
    $passing = Invoke-CaseScript (New-CaseScript 'passing' "Assert-Equal 'int' 4 (2 + 2)`nAssert-Equal 'text' 'a' 'a'`nAssert-Equal 'bool' `$true `$true`nAssert-Equal 'null' `$null `$null`nComplete-Assertion 'passing'")
    Assert-Equal 'passing: exit code' 0 $passing.Code
    Assert-Output 'passing: report' $passing.Output 'passing: all cases passed'

    # 1b. A pair that differs only in case fails by default and passes with
    # -IgnoreCase, through Assert-Equal and not only Get-EqualityFailure.
    $caseFailing = Invoke-CaseScript (New-CaseScript 'case-failing' ("Assert-Equal 'upper and lower' 'A' 'a'", "`$script:AssertionFailures", "Complete-Assertion 'case-failing'" -join "`n"))
    Assert-Equal 'case: exit code of a different case' 1 $caseFailing.Code
    Assert-Output 'case: failure of a different case' $caseFailing.Output '(upper and lower): expected A | received: a'
    $caseIgnored = Invoke-CaseScript (New-CaseScript 'case-ignored' "Assert-Equal 'upper and lower' 'A' 'a' -IgnoreCase`nComplete-Assertion 'case-ignored'")
    Assert-Equal 'case: exit code with -IgnoreCase' 0 $caseIgnored.Code
    Assert-Output 'case: report with -IgnoreCase' $caseIgnored.Output 'case-ignored: all cases passed'

    # 2. Four cases fail: exit code 1, each is listed and no pass is claimed.
    # Two differ in value. The other two are equal to -eq across two types, 0
    # and '' and `$true and 'True', and name both types.
    $failing = Invoke-CaseScript (New-CaseScript 'failing' ("Assert-Equal 'sum' 5 (2 + 2)", "Assert-Equal 'product' 5 (2 * 2)", "Assert-Equal 'zero and nothing' 0 ''", "Assert-Equal 'true and text' `$true 'True'", "`$script:AssertionFailures", "Complete-Assertion 'failing'" -join "`n"))
    Assert-Equal 'failing: exit code' 1 $failing.Code
    Assert-Output 'failing: first value failure' $failing.Output '(sum): expected 5 | received: 4'
    Assert-Output 'failing: second value failure' $failing.Output '(product): expected 5 | received: 4'
    Assert-Output 'failing: zero and nothing' $failing.Output '(zero and nothing): expected 0 [Int32] | received: nothing [String]'
    Assert-Output 'failing: true and text' $failing.Output '(true and text): expected True [Boolean] | received: True [String]'
    Assert-Equal 'failing: no pass claimed' $false $failing.Output.Contains('all cases passed')

    # 3. A test script's own $failures, which test-workflow-permissions.ps1
    # once assigned at script scope, doesn't erase the recorded failures.
    $ownList = Invoke-CaseScript (New-CaseScript 'own-list' ("Assert-Equal 'sum' 5 (2 + 2)", "`$failures = @()", "Complete-Assertion 'own-list'" -join "`n"))
    Assert-Equal 'own list: exit code' 1 $ownList.Code
    Assert-Output 'own list: failure' $ownList.Output '(sum): expected 5 | received: 4'
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'assert'
