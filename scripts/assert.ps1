<#
.SYNOPSIS
    The assertions of the scripts' own tests. Dot-source it; it is not run
    directly.

.DESCRIPTION
    A failed assertion is recorded, not thrown, so one run lists every case
    that failed. End the test script with Complete-Assertion, which reports
    them and sets the exit code CI checks.

.EXAMPLE
    . (Join-Path $PSScriptRoot 'assert.ps1')
    Assert-Equal 'sum' 4 (2 + 2)
    Complete-Assertion 'arithmetic'
#>

$script:failures = @()

# Records a failure unless `$Received` is `$Expected`, as
# "(case): expected X | received: Y". An empty string is shown as "nothing",
# which is how a check that joins what is left says that none is. The types
# must match too: -ne converts the right operand to the type of the left one,
# so 0 equals '' and $true equals 'True'. A pair that differs in type is shown
# with its types, as "expected 0 [Int32] | received: nothing [String]".
function Assert-Equal($Case, $Expected, $Received) {
    $types = foreach ($value in $Expected, $Received) { if ($null -eq $value) { 'null' } else { $value.GetType().Name } }
    $sameType = $types[0] -eq $types[1]
    if (-not $sameType -or $Expected -ne $Received) {
        $shown = foreach ($value in $Expected, $Received) { if ("$value" -eq '') { 'nothing' } else { $value } }
        $tags = if ($sameType) { '', '' } else { " [$($types[0])]", " [$($types[1])]" }
        Add-AssertionFailure "($Case): expected $($shown[0])$($tags[0]) | received: $($shown[1])$($tags[1])"
    }
}

# Records a failure that is not a comparison, with its whole message.
function Add-AssertionFailure([string] $Message) {
    $script:failures += $Message
}

# Ends the script: prints "<name>: all cases passed" and exits with 0, or
# prints every recorded failure and exits with 1. The 0 is explicit: a caller
# that reads $LASTEXITCODE after running the script in its own session would
# otherwise see the code of the last native command the script ran.
function Complete-Assertion([string] $Name) {
    if ($script:failures) {
        $script:failures | ForEach-Object { Write-Error $_ -ErrorAction Continue }
        exit 1
    }
    "${Name}: all cases passed"
    exit 0
}
