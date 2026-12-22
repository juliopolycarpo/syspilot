<#
.SYNOPSIS
    Checks that CI runs every script test, that the PR title check accepts
    the commit types cliff.toml groups and that the workflows pin each action
    to one commit.

.DESCRIPTION
    Some things in the workflows are typed by hand next to what they mirror,
    and a change on one side that nobody makes on the other fails silently:

    - ci.yml runs the script tests from a list of names. A new
      scripts/test-*.ps1 that is not in it never runs in CI. Two tests are
      left out on purpose: test-window-finder.ps1 needs an interactive desktop
      (a comment in ci.yml says so) and test-package.ps1 installs a package
      and needs an elevated session (the package job runs it).
    - pr-title.yml lists the commit types a title may start with, and
      cliff.toml groups the types it puts in the changelog. A type on one side
      only either rejects a title git-cliff would accept or lets in one that
      fails the next release.
    - Actions are pinned to a commit in each `uses:` line. An update that
      reaches one workflow and not another leaves two versions of an action
      in use.

    Each check runs on made-up text first, and reads the repository's files
    after. Needs nothing else, so CI runs it, in PowerShell 7 and in Windows
    PowerShell 5.1.

.EXAMPLE
    ./scripts/test-ci-consistency.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'assert.ps1')

# The scripts whose tests CI does not run in its list, and where each one is
# dealt with instead.
$runElsewhere = @{
    'window-finder' = 'test-window-finder.ps1'
    'package'       = 'test-package.ps1'
}

# The names in the `foreach ($test in 'a', 'b')` line of ci.yml that runs the
# script tests, or $null when there is no such line.
function Get-CiScriptTestName([string] $CiText) {
    $match = [regex]::Match($CiText, '(?m)^\s*foreach \(\$test in ([^)\r\n]*)\)')
    if (-not $match.Success) { return $null }
    @([regex]::Matches($match.Groups[1].Value, "'([^']+)'") | ForEach-Object { $_.Groups[1].Value })
}

# Every failure of the list in `$CiText` against the test names that exist
# (`$Existing`, as in "bounded-process" for test-bounded-process.ps1). A name
# in `$Elsewhere` may be absent from the list, but ci.yml must still mention
# the script (its value) so the reader finds where it runs.
function Get-CiScriptTestFailure([string] $CiText, [string[]] $Existing, $Elsewhere) {
    $listed = Get-CiScriptTestName $CiText
    if ($null -eq $listed) {
        return "(CI script tests): expected a foreach (`$test in ...) list in ci.yml | received: none"
    }
    $failures = @()
    $missing = @($Existing | Where-Object { $_ -notin $listed -and -not $Elsewhere.ContainsKey($_) } | Sort-Object)
    if ($missing) {
        $failures += "(CI script tests): expected every scripts/test-*.ps1 in the foreach of ci.yml | received: missing from it: $($missing -join ', ')"
    }
    $unknown = @($listed | Where-Object { $_ -notin $Existing } | Sort-Object)
    if ($unknown) {
        $failures += "(CI script tests): expected each name in the foreach of ci.yml to be a scripts/test-*.ps1 | received: no such script: $($unknown -join ', ')"
    }
    foreach ($name in $Elsewhere.Keys | Sort-Object) {
        if ($name -in $listed) {
            $failures += "(CI script tests): expected $name to stay out of the foreach, as $($Elsewhere[$name]) runs elsewhere | received: it is listed"
        }
        if ($CiText -notmatch [regex]::Escape($Elsewhere[$name])) {
            $failures += "(CI script tests): expected ci.yml to mention $($Elsewhere[$name]), where it runs or why it doesn't | received: no mention"
        }
    }
    $failures
}

# The commit types of the `pattern='^(a|b)...'` line in pr-title.yml, or
# $null.
function Get-PrTitleType([string] $WorkflowText) {
    $match = [regex]::Match($WorkflowText, "(?m)^\s*pattern='\^\(([^)]*)\)")
    if (-not $match.Success) { return $null }
    @($match.Groups[1].Value.Split('|'))
}

# The types cliff.toml puts in a changelog group, as in
# `{ message = "^(build|ci)", group = "..." }`. A parser with `skip` or with
# the catch-all `.*` has no group of its own and is not a type.
function Get-CliffType([string] $CliffText) {
    foreach ($match in [regex]::Matches($CliffText, '(?m)^\s*\{\s*message\s*=\s*"\^(\(?[^"]+?\)?)"\s*,\s*group\s*=')) {
        $match.Groups[1].Value.Trim('(', ')').Split('|')
    }
}

# Every failure of the title workflow's types against cliff.toml's.
function Get-PrTitleTypeFailure([string] $WorkflowText, [string] $CliffText) {
    $title = Get-PrTitleType $WorkflowText
    $cliff = @(Get-CliffType $CliffText)
    if ($null -eq $title) {
        return "(PR title types): expected a pattern='^(type|type)...' line in pr-title.yml | received: none"
    }
    if ($cliff.Count -eq 0) {
        return "(PR title types): expected commit parsers with a group in cliff.toml | received: none"
    }
    $failures = @()
    $notAccepted = @($cliff | Where-Object { $_ -notin $title } | Sort-Object)
    if ($notAccepted) {
        $failures += "(PR title types): expected pr-title.yml to accept every type cliff.toml groups | received: not accepted: $($notAccepted -join ', ')"
    }
    $notGrouped = @($title | Where-Object { $_ -notin $cliff } | Sort-Object)
    if ($notGrouped) {
        $failures += "(PR title types): expected every type of pr-title.yml to be grouped in cliff.toml | received: not grouped: $($notGrouped -join ', ')"
    }
    $failures
}

# Every action the workflows in `$Workflows` (file name to text) pin to more
# than one commit. An action in a folder of a repository, as in
# `actions/cache/restore`, counts as that repository's.
function Get-ActionPinFailure($Workflows) {
    $pins = @{}
    foreach ($file in $Workflows.Keys | Sort-Object) {
        foreach ($match in [regex]::Matches($Workflows[$file], '(?m)^\s*(?:- )?uses:\s*([^./\s][^/\s]*/[^/@\s]+)[^@\s]*@(\S+)')) {
            $action = $match.Groups[1].Value
            if (-not $pins.ContainsKey($action)) { $pins[$action] = [ordered]@{} }
            $pins[$action][$match.Groups[2].Value] = $file
        }
    }
    if ($pins.Count -eq 0) {
        return '(action pins): expected uses: owner/name@commit lines in the workflows | received: none'
    }
    foreach ($action in $pins.Keys | Sort-Object) {
        if ($pins[$action].Count -gt 1) {
            $received = ($pins[$action].Keys | ForEach-Object { "$_ in $($pins[$action][$_])" }) -join ', '
            "(action pins): expected one commit for $action | received: $received"
        }
    }
}

function Join-Failure($Failures) { (@($Failures) | Where-Object { $_ }) -join "`n" }

# --- The script test list, on made-up text -----------------------------------

$ciGood = @'
      # test-window-finder.ps1 needs an interactive desktop, so it is not here.
      - run: |
          foreach ($test in 'assert', 'leftovers') {
            & pwsh -File "./scripts/test-$test.ps1"
          }
      - run: pwsh -File ./scripts/test-package.ps1
'@
$existing = 'assert', 'leftovers', 'window-finder', 'package'
Assert-Equal 'good script test list' '' (Join-Failure (Get-CiScriptTestFailure $ciGood $existing $runElsewhere))

$ciMissing = $ciGood -replace "'assert', 'leftovers'", "'assert'"
Assert-Equal 'a script test missing from the list' "(CI script tests): expected every scripts/test-*.ps1 in the foreach of ci.yml | received: missing from it: leftovers" `
    (Join-Failure (Get-CiScriptTestFailure $ciMissing $existing $runElsewhere))

Assert-Equal 'a new script test not in the list' "(CI script tests): expected every scripts/test-*.ps1 in the foreach of ci.yml | received: missing from it: brand-new, zeta" `
    (Join-Failure (Get-CiScriptTestFailure $ciGood ($existing + 'zeta', 'brand-new') $runElsewhere))

$ciMisspelt = $ciGood -replace "'leftovers'", "'leftover'"
Assert-Equal 'a name that is no script test' ("(CI script tests): expected every scripts/test-*.ps1 in the foreach of ci.yml | received: missing from it: leftovers`n" +
    "(CI script tests): expected each name in the foreach of ci.yml to be a scripts/test-*.ps1 | received: no such script: leftover") `
    (Join-Failure (Get-CiScriptTestFailure $ciMisspelt $existing $runElsewhere))

$ciListsDesktop = $ciGood -replace "'assert', 'leftovers'", "'assert', 'leftovers', 'window-finder'"
Assert-Equal 'the desktop test in the list' "(CI script tests): expected window-finder to stay out of the foreach, as test-window-finder.ps1 runs elsewhere | received: it is listed" `
    (Join-Failure (Get-CiScriptTestFailure $ciListsDesktop $existing $runElsewhere))

$ciNoPackage = $ciGood -replace 'test-package\.ps1', 'something-else.ps1'
Assert-Equal 'the package test not mentioned' "(CI script tests): expected ci.yml to mention test-package.ps1, where it runs or why it doesn't | received: no mention" `
    (Join-Failure (Get-CiScriptTestFailure $ciNoPackage $existing $runElsewhere))

Assert-Equal 'no list at all' "(CI script tests): expected a foreach (`$test in ...) list in ci.yml | received: none" `
    (Join-Failure (Get-CiScriptTestFailure 'jobs: {}' $existing $runElsewhere))

# --- The title types, on made-up text ----------------------------------------

$titleGood = @'
          pattern='^(feat|fix|revert)(\([a-z0-9-]+\))?!?: [^ ]'
'@
$cliffGood = @'
commit_parsers = [
    { message = "^chore: release ", skip = true },
    { message = "^feat", group = "<!-- 0 -->Features" },
    { message = "^fix", group = "<!-- 1 -->Fixes" },
    { message = "^(revert)", group = "<!-- 3 -->Reverted" },
    { message = ".*", group = "<!-- 9 -->Other" },
]
'@
Assert-Equal 'matching title types' '' (Join-Failure (Get-PrTitleTypeFailure $titleGood $cliffGood))

$cliffMore = $cliffGood -replace '(?m)^(    \{ message = "\^fix".*)$', "`$1`n    { message = `"^(build|ci)`", group = `"<!-- 7 -->Build`" },"
Assert-Equal 'a type grouped but not accepted' "(PR title types): expected pr-title.yml to accept every type cliff.toml groups | received: not accepted: build, ci" `
    (Join-Failure (Get-PrTitleTypeFailure $titleGood $cliffMore))

$titleMore = $titleGood -replace 'feat\|', 'feat|style|'
Assert-Equal 'a type accepted but not grouped' "(PR title types): expected every type of pr-title.yml to be grouped in cliff.toml | received: not grouped: style" `
    (Join-Failure (Get-PrTitleTypeFailure $titleMore $cliffGood))

Assert-Equal 'no pattern line' "(PR title types): expected a pattern='^(type|type)...' line in pr-title.yml | received: none" `
    (Join-Failure (Get-PrTitleTypeFailure 'on: pull_request' $cliffGood))

Assert-Equal 'no commit parsers' "(PR title types): expected commit parsers with a group in cliff.toml | received: none" `
    (Join-Failure (Get-PrTitleTypeFailure $titleGood '[git]'))

# --- The action pins, on made-up text ----------------------------------------

$pinned = @'
      - uses: some/tool@aaaa # v1
      - uses: other/cache/restore@cccc # v2
      - name: Named step
        uses: other/cache/save@cccc # v2
      - uses: ./.github/actions/local
'@
Assert-Equal 'one commit per action' '' (Join-Failure (Get-ActionPinFailure @{ 'a.yml' = $pinned; 'b.yml' = $pinned }))

Assert-Equal 'two commits for an action' '(action pins): expected one commit for some/tool | received: aaaa in a.yml, bbbb in b.yml' `
    (Join-Failure (Get-ActionPinFailure @{ 'a.yml' = $pinned; 'b.yml' = ($pinned -replace 'aaaa', 'bbbb') }))

Assert-Equal 'two commits in one file, in folders of one repository' '(action pins): expected one commit for other/cache | received: cccc in a.yml, dddd in a.yml' `
    (Join-Failure (Get-ActionPinFailure @{ 'a.yml' = ($pinned -replace 'save@cccc', 'save@dddd') }))

Assert-Equal 'no uses line' '(action pins): expected uses: owner/name@commit lines in the workflows | received: none' `
    (Join-Failure (Get-ActionPinFailure @{ 'a.yml' = 'jobs: {}' }))

# --- The repository ----------------------------------------------------------

$repository = Split-Path -Parent $PSScriptRoot
$existingNames = @(Get-ChildItem -LiteralPath $PSScriptRoot -File -Filter 'test-*.ps1' | ForEach-Object { $_.BaseName.Substring('test-'.Length) })
Assert-Equal 'script tests found' $true ($existingNames.Count -gt 0)
$ciText = Get-Content -LiteralPath (Join-Path $repository '.github\workflows\ci.yml') -Raw
Assert-Equal 'ci.yml script tests' '' (Join-Failure (Get-CiScriptTestFailure $ciText $existingNames $runElsewhere))

$titleText = Get-Content -LiteralPath (Join-Path $repository '.github\workflows\pr-title.yml') -Raw
$cliffText = Get-Content -LiteralPath (Join-Path $repository 'cliff.toml') -Raw
Assert-Equal 'pr-title.yml types' '' (Join-Failure (Get-PrTitleTypeFailure $titleText $cliffText))

$workflows = @{}
foreach ($file in Get-ChildItem -LiteralPath (Join-Path $repository '.github\workflows') -File -Filter '*.yml') {
    $workflows[$file.Name] = Get-Content -LiteralPath $file.FullName -Raw
}
Assert-Equal 'action pins' '' (Join-Failure (Get-ActionPinFailure $workflows))

Complete-Assertion 'ci consistency'
