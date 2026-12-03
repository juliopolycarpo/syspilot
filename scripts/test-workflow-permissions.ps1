<#
.SYNOPSIS
    Checks that only the job that runs `gh release` can write to the
    repository, in every workflow.

.DESCRIPTION
    A job's token is read by every step and action it runs, so a compromised
    build script could use a write permission the job only needs for its last
    step (#390). Each workflow in .github/workflows must grant no write at the
    top, and only the job whose steps run `gh release` may have
    `contents: write`; every other job is read-only. A job that runs
    `gh release` without `contents: write` fails too, as the release would
    fail at the tag. The check reads the workflows' structure by indentation
    (a `permissions` key, its `scope: value` lines, the `jobs` and their
    bodies) with no YAML module, and runs on made-up workflows first. Every
    `uses:` must name a full 40-digit commit, not a tag or branch that can
    move; a local `./` action is exempt. Needs
    nothing else, so CI runs it, in PowerShell 7 and in Windows PowerShell 5.1.

.PARAMETER Path
    A workflow to check instead of every file in .github/workflows, for
    trying a file from another revision.

.EXAMPLE
    ./scripts/test-workflow-permissions.ps1
#>
[CmdletBinding()]
param([string] $Path)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'assert.ps1')

# The lines of a workflow with their indent, without blank lines and comments.
function Get-WorkflowLine([string] $Text) {
    foreach ($raw in $Text -split "\r?\n") {
        $line = $raw -replace '(^|\s)#.*$', ''
        if ($line.Trim() -eq '') { continue }
        [pscustomobject]@{ Indent = $line.Length - $line.TrimStart().Length; Text = $line.Trim() }
    }
}

# The permissions the key at `$Lines[$Index]` grants, as "scope: value" text:
# an inline value (`permissions: write-all`, `permissions: { contents: write }`)
# as it is written, or the `scope: value` lines indented below it. Quotes are
# dropped, as YAML reads `contents: "write"` as `contents: write`.
function Get-PermissionGrant($Lines, [int] $Index) {
    $inline = ($Lines[$Index].Text -replace '^permissions:\s*', '')
    if ($inline -ne '') { return @($inline -replace '[''"]', '') }
    $grants = @()
    for ($next = $Index + 1; $next -lt $Lines.Count -and $Lines[$next].Indent -gt $Lines[$Index].Indent; $next++) {
        $grants += $Lines[$next].Text -replace '[''"]', ''
    }
    $grants
}

# Whether a grant (see Get-PermissionGrant) is a write. `write-all` and
# `contents: write` both match; `read-all`, `{}` and `contents: read` do not.
function Test-WriteGrant([string] $Grant) {
    $Grant -match '(^|[\s:{,])write(-all)?\s*($|[,}])'
}

# Every failure of one workflow's text, as "(workflow job): expected ... |
# received: ...". `$Name` names the workflow in the messages.
function Get-WorkflowPermissionFailure([string] $Name, [string] $Text) {
    $lines = @(Get-WorkflowLine $Text)
    $failures = @()

    $topIndex = -1
    $jobsIndex = -1
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i].Indent -ne 0) { continue }
        if ($lines[$i].Text -match '^permissions:') { $topIndex = $i }
        if ($lines[$i].Text -match '^jobs:\s*$') { $jobsIndex = $i }
    }
    if ($topIndex -lt 0) {
        $failures += "($Name permissions): expected a top-level permissions key | received: none, so each job gets the repository's default token"
    } else {
        foreach ($grant in Get-PermissionGrant $lines $topIndex) {
            if (Test-WriteGrant $grant) { $failures += "($Name permissions): expected no write at the top level | received: $grant" }
        }
    }
    if ($jobsIndex -lt 0) { return $failures }

    # The jobs are the keys one level below `jobs:`; a job's body runs to the
    # next key at that level.
    $jobIndent = $lines[$jobsIndex + 1].Indent
    $starts = @()
    for ($i = $jobsIndex + 1; $i -lt $lines.Count -and $lines[$i].Indent -gt 0; $i++) {
        if ($lines[$i].Indent -eq $jobIndent) { $starts += $i }
    }
    $releasers = @()
    foreach ($start in $starts) {
        $job = $lines[$start].Text.TrimEnd(':')
        $end = $start + 1
        while ($end -lt $lines.Count -and $lines[$end].Indent -gt $jobIndent) { $end++ }
        $body = @($lines[($start + 1)..($end - 1)])

        # The job's own keys sit at its first line's indent, whatever the file's
        # indent step.
        $writes = @()
        $contentsWrite = $false
        foreach ($i in 0..($body.Count - 1)) {
            if ($body[$i].Indent -eq $body[0].Indent -and $body[$i].Text -match '^permissions:') {
                foreach ($grant in Get-PermissionGrant $body $i) {
                    if (Test-WriteGrant $grant) { $writes += $grant }
                    if ($grant -match '^contents:\s*write\s*$') { $contentsWrite = $true }
                }
            }
        }
        $runsRelease = $false
        foreach ($line in $body) { if ($line.Text -match '\bgh\s+release\b') { $runsRelease = $true } }

        if ($runsRelease) {
            $releasers += $job
            if (-not $contentsWrite) {
                $failures += "($Name $job permissions): expected contents: write on the job that runs gh release | received: $(if ($writes) { $writes -join '; ' } else { 'none' })"
            }
            # Anything past contents: write is more than gh release needs.
            foreach ($grant in $writes) {
                if ($grant -notmatch '^contents:\s*write\s*$') { $failures += "($Name $job permissions): expected only contents: write | received: $grant" }
            }
        } else {
            foreach ($grant in $writes) {
                $failures += "($Name $job permissions): expected a read-only job, as it doesn't run gh release | received: $grant"
            }
        }
    }
    if ($releasers.Count -gt 1) {
        $failures += "($Name jobs): expected one job to run gh release | received: $($releasers -join ', ')"
    }
    $failures
}

# Every `uses:` of one workflow that is not pinned to a commit, as "(workflow
# uses): expected owner/repo@<40-hex commit> | received: ...". A tag or branch
# can be moved by whoever owns the action, so a job would run code nobody
# reviewed; a commit can't. A local action (`./...`) is part of the checkout
# and is left alone.
function Get-UnpinnedActionFailure([string] $Name, [string] $Text) {
    foreach ($line in Get-WorkflowLine $Text) {
        $found = [regex]::Match($line.Text, '^(-\s+)?uses:\s*(.*)$')
        if (-not $found.Success) { continue }
        $reference = $found.Groups[2].Value.Trim() -replace '[''"]', ''
        if ($reference.StartsWith('./')) { continue }
        # -cnotmatch: a commit is lower-case hex, and -notmatch ignores case.
        if ($reference -cnotmatch '^[^@\s]+@[0-9a-f]{40}$') {
            "($Name uses): expected owner/repo@<40-hex commit> | received: $reference"
        }
    }
}

# The workflow files of a folder: GitHub reads both .yml and .yaml.
function Get-WorkflowFile([string] $Folder) {
    @(Get-ChildItem -LiteralPath $Folder -File | Where-Object { $_.Extension -in '.yml', '.yaml' })
}

function Join-Failure($Failures) { (@($Failures) | Where-Object { $_ }) -join "`n" }

# --- The checker, on made-up workflows ---------------------------------------

$good = @'
name: Release
permissions:
  contents: read   # comment
jobs:
  package:
    runs-on: windows-latest
    steps:
      - run: cargo build
  publish:
    needs: package
    permissions:
      contents: write
    steps:
      - run: gh release create v1
'@
Assert-Equal 'good workflow' '' (Join-Failure (Get-WorkflowPermissionFailure 'good' $good))

$writeAtTop = $good -replace 'contents: read', 'contents: write'
Assert-Equal 'write at the top' "(bad permissions): expected no write at the top level | received: contents: write" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $writeAtTop))

$writeAll = $good -replace 'contents: read', 'write-all'
Assert-Equal 'write-all at the top' "(bad permissions): expected no write at the top level | received: write-all" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $writeAll))

$noTop = $good -replace '(?m)^permissions:\r?\n  contents: read.*\r?\n', ''
Assert-Equal 'no top-level permissions' "(bad permissions): expected a top-level permissions key | received: none, so each job gets the repository's default token" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $noTop))

# The shape of today's release.yml: one job builds and releases with write.
$oneJob = @'
permissions:
  contents: write
jobs:
  package:
    steps:
      - run: cargo build
      - run: gh release create v1
'@
Assert-Equal 'one job that builds and releases' ("(bad permissions): expected no write at the top level | received: contents: write`n" +
    "(bad package permissions): expected contents: write on the job that runs gh release | received: none") `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $oneJob))

$otherJobWrites = $good -replace '(?m)^  package:\r?\n', "  package:`n    permissions:`n      packages: write`n"
Assert-Equal 'a build job with write' "(bad package permissions): expected a read-only job, as it doesn't run gh release | received: packages: write" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $otherJobWrites))

$extraScope = $good -replace '(?m)^      contents: write', "      contents: write`n      id-token: write"
Assert-Equal 'a release job with another write' '(bad publish permissions): expected only contents: write | received: id-token: write' `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $extraScope))

$releaseWithoutWrite = $good -replace 'contents: write', 'contents: read'
Assert-Equal 'a release job without write' '(bad publish permissions): expected contents: write on the job that runs gh release | received: none' `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $releaseWithoutWrite))

$inlineWrite = $good -replace '(?m)^  package:\r?\n', "  package:`n    permissions: { contents: write }`n"
Assert-Equal 'an inline write on a build job' "(bad package permissions): expected a read-only job, as it doesn't run gh release | received: { contents: write }" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $inlineWrite))

$emptyTop = $good -replace '(?m)^permissions:\r?\n  contents: read.*\r?\n', "permissions: {}`n"
Assert-Equal 'permissions: {} at the top' '' (Join-Failure (Get-WorkflowPermissionFailure 'good' $emptyTop))

$commentedRelease = $good -replace 'gh release create v1', 'echo ok # gh release later'
Assert-Equal 'gh release only in a comment' "(bad publish permissions): expected a read-only job, as it doesn't run gh release | received: contents: write" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $commentedRelease))

$twoReleasers = $good -replace '(?m)^      - run: cargo build', "      - run: gh release view v1"
Assert-Equal 'two jobs that run gh release' ("(bad package permissions): expected contents: write on the job that runs gh release | received: none`n" +
    "(bad jobs): expected one job to run gh release | received: package, publish") `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $twoReleasers))

$quotedWrite = $good -replace '(?m)^  package:\r?\n', "  package:`n    permissions:`n      packages: `"write`"`n"
Assert-Equal 'a quoted write on a build job' "(bad package permissions): expected a read-only job, as it doesn't run gh release | received: packages: write" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $quotedWrite))

$quotedInline = $good -replace '(?m)^  package:\r?\n', "  package:`n    permissions: { contents: 'write' }`n"
Assert-Equal 'a quoted inline write on a build job' "(bad package permissions): expected a read-only job, as it doesn't run gh release | received: { contents: write }" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $quotedInline))

# Indented four spaces a level: the job's permissions are still found.
$fourSpaces = (($otherJobWrites -split "\r?\n") | ForEach-Object { $_ -replace '^( +)', '$1$1' }) -join "`n"
Assert-Equal 'a build job with write, four-space indent' "(bad package permissions): expected a read-only job, as it doesn't run gh release | received: packages: write" `
    (Join-Failure (Get-WorkflowPermissionFailure 'bad' $fourSpaces))

# --- The pinned actions, on made-up workflows --------------------------------

$sha = 'fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09'
$pinned = @"
jobs:
  build:
    steps:
      - uses: actions/checkout@$sha # v5
      - name: Upload
        uses: "actions/upload-artifact@$sha"
      - uses: ./.github/actions/local
      - run: echo uses: nothing@v1
"@
Assert-Equal 'actions pinned to a commit' '' (Join-Failure (Get-UnpinnedActionFailure 'good' $pinned))

$byTag = $pinned -replace "checkout@$sha", 'checkout@v5'
Assert-Equal 'an action pinned to a tag' '(bad uses): expected owner/repo@<40-hex commit> | received: actions/checkout@v5' `
    (Join-Failure (Get-UnpinnedActionFailure 'bad' $byTag))

$byBranch = $pinned -replace "upload-artifact@$sha", 'upload-artifact@main'
Assert-Equal 'an action pinned to a branch' '(bad uses): expected owner/repo@<40-hex commit> | received: actions/upload-artifact@main' `
    (Join-Failure (Get-UnpinnedActionFailure 'bad' $byBranch))

$short = $pinned -replace "checkout@$sha", 'checkout@fbc6f39'
Assert-Equal 'an action pinned to a short commit' '(bad uses): expected owner/repo@<40-hex commit> | received: actions/checkout@fbc6f39' `
    (Join-Failure (Get-UnpinnedActionFailure 'bad' $short))

$upper = $pinned -replace "checkout@$sha", "checkout@$($sha.ToUpper())"
Assert-Equal 'an action pinned to an upper-case commit' "(bad uses): expected owner/repo@<40-hex commit> | received: actions/checkout@$($sha.ToUpper())" `
    (Join-Failure (Get-UnpinnedActionFailure 'bad' $upper))

$unversioned = $pinned -replace "checkout@$sha", 'checkout'
Assert-Equal 'an action with no version' '(bad uses): expected owner/repo@<40-hex commit> | received: actions/checkout' `
    (Join-Failure (Get-UnpinnedActionFailure 'bad' $unversioned))

$docker = $pinned -replace "actions/checkout@$sha", 'docker://alpine:3.20'
Assert-Equal 'a container image' '(bad uses): expected owner/repo@<40-hex commit> | received: docker://alpine:3.20' `
    (Join-Failure (Get-UnpinnedActionFailure 'bad' $docker))

$scratch = Join-Path ([IO.Path]::GetTempPath()) "syspilot-workflow-permissions-$PID"
New-Item -ItemType Directory -Path $scratch -Force | Out-Null
try {
    foreach ($name in 'a.yml', 'b.yaml', 'c.txt') { Set-Content -LiteralPath (Join-Path $scratch $name) -Value '' }
    Assert-Equal 'workflow files' 'a.yml, b.yaml' ((Get-WorkflowFile $scratch | ForEach-Object Name | Sort-Object) -join ', ')
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}

# --- The repository's workflows ----------------------------------------------

if ($Path) {
    $workflows = @(Get-Item -LiteralPath $Path)
} else {
    $workflows = @(Get-WorkflowFile (Join-Path $PSScriptRoot '..\.github\workflows'))
}
Assert-Equal 'workflows found' $true ($workflows.Count -gt 0)
foreach ($workflow in $workflows) {
    $text = Get-Content -LiteralPath $workflow.FullName -Raw
    Assert-Equal "$($workflow.Name) permissions" '' (Join-Failure (Get-WorkflowPermissionFailure $workflow.Name $text))
    Assert-Equal "$($workflow.Name) pinned actions" '' (Join-Failure (Get-UnpinnedActionFailure $workflow.Name $text))
}

Complete-Assertion 'workflow permissions'
