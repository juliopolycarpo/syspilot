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

$script:AssertionFailures = @()

# The failure message when `$Received` is not `$Expected`, as
# "(case): expected X | received: Y", or $null when they are equal. An empty
# string is shown as "nothing", which is how a check that joins what is left
# says that none is. The types must match too: -ne converts the right operand
# to the type of the left one, so 0 equals '' and $true equals 'True'. A pair
# that differs in type is shown with its types, as
# "expected 0 [Int32] | received: nothing [String]". A list on either side
# throws: with a list on the left, -ne filters the list instead of comparing,
# so `@() -ne @(1, 2)` is empty and reads as a pass. Join a list into a string
# first. Strings are compared with their case: -ne ignores it, which let a
# test pass on a result in the wrong case (#391 found a checksum test passing
# with its lower-casing removed). `-IgnoreCase` is for the pair whose case has
# no meaning, such as two spellings of a Windows path.
function Get-EqualityFailure($Case, $Expected, $Received, [switch] $IgnoreCase) {
    foreach ($value in $Expected, $Received) {
        if ($value -is [Collections.IEnumerable] -and $value -isnot [string]) {
            throw "($Case): expected a single value to compare | received: a list [$($value.GetType().Name)], join it into a string first"
        }
    }
    $types = foreach ($value in $Expected, $Received) { if ($null -eq $value) { 'null' } else { $value.GetType().Name } }
    $sameType = $types[0] -eq $types[1]
    $differs = if ($IgnoreCase) { $Expected -ne $Received } else { $Expected -cne $Received }
    if (-not $sameType -or $differs) {
        $shown = foreach ($value in $Expected, $Received) { if ("$value" -eq '') { 'nothing' } else { $value } }
        $tags = if ($sameType) { '', '' } else { " [$($types[0])]", " [$($types[1])]" }
        "($Case): expected $($shown[0])$($tags[0]) | received: $($shown[1])$($tags[1])"
    }
}

# Records a failure unless `$Received` is `$Expected`, as described at
# Get-EqualityFailure.
function Assert-Equal($Case, $Expected, $Received, [switch] $IgnoreCase) {
    $failure = Get-EqualityFailure $Case $Expected $Received -IgnoreCase:$IgnoreCase
    if ($failure) { Add-AssertionFailure $failure }
}

# The message of what `$Action` throws, or 'nothing thrown'. What the action
# outputs is dropped: it would join the message in a list.
function Get-ThrownMessage([scriptblock] $Action) {
    try { $null = & $Action } catch { return $_.Exception.Message }
    'nothing thrown'
}

# Records a failure that is not a comparison, with its whole message.
function Add-AssertionFailure([string] $Message) {
    $script:AssertionFailures += $Message
}

# Ends the script: prints "<name>: all cases passed" and exits with 0, or
# prints every recorded failure and exits with 1. The 0 is explicit: a caller
# that reads $LASTEXITCODE after running the script in its own session would
# otherwise see the code of the last native command the script ran.
function Complete-Assertion([string] $Name) {
    if ($script:AssertionFailures) {
        $script:AssertionFailures | ForEach-Object { Write-Error $_ -ErrorAction Continue }
        exit 1
    }
    "${Name}: all cases passed"
    exit 0
}
