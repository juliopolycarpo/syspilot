<#
.SYNOPSIS
    Checks that leftovers.ps1 lists a folder's contents and never searches
    outside it.

.DESCRIPTION
    Builds a scratch tree under the temp directory in which an item named
    like the missing folder sits deeper in its parent: the trap that made
    test-package.ps1 walk all of Program Files. Needs nothing else, so CI
    runs it, in PowerShell 7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-leftovers.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'leftovers.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

$root = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-leftovers-$PID"
$closed = Join-Path $root 'locked\closed'
$user = [Security.Principal.WindowsIdentity]::GetCurrent().Name
try {
    # The namesake: what Get-ChildItem -Recurse -Path would find.
    New-Item -ItemType Directory -Force (Join-Path $root 'deeper\gone.x') | Out-Null
    Set-Content (Join-Path $root 'deeper\gone.x\inside.txt') 'not in the folder asked for'
    $kept = Join-Path $root 'kept'
    New-Item -ItemType Directory -Force (Join-Path $kept 'sub') | Out-Null
    Set-Content (Join-Path $kept 'sub\a.txt') 'a'
    $hidden = New-Item -Force (Join-Path $kept 'hidden.txt')
    $hidden.Attributes = 'Hidden'
    $empty = New-Item -ItemType Directory -Force (Join-Path $root 'empty')

    # -join: a list compares element-wise in PowerShell, a string does not.
    # Names sort the same in every culture: letters only, no punctuation first.
    Assert-Equal 'missing folder' '' ((Get-LeftoverName (Join-Path $root 'gone.x')) -join ', ')
    Assert-Equal 'empty folder' '' ((Get-LeftoverName $empty.FullName) -join ', ')
    Assert-Equal 'folder with items' 'a.txt, hidden.txt, sub' ((Get-LeftoverName $kept | Sort-Object) -join ', ')
    Assert-Equal 'a file in place of the folder' 'a.txt' ((Get-LeftoverName (Join-Path $kept 'sub\a.txt')) -join ', ')
    # Brackets are wildcards to -Path; the name must be taken as it is.
    $bracketed = New-Item -ItemType Directory -Force (Join-Path $root 'with [brackets]')
    Set-Content -LiteralPath (Join-Path $bracketed.FullName 'b.txt') 'b'
    Assert-Equal 'folder with wildcard characters' 'b.txt' ((Get-LeftoverName $bracketed.FullName) -join ', ')

    # A subfolder this user may not list, as one a running service holds:
    # named, not skipped, and not a failure of its own.
    New-Item -ItemType Directory -Force $closed | Out-Null
    icacls $closed /deny "${user}:(RD)" | Out-Null
    # A failed deny would otherwise show as a listing that differs.
    if ($LASTEXITCODE -ne 0) {
        throw "(icacls deny): expected exit code 0 | received: $LASTEXITCODE, for $closed"
    }
    Assert-Equal 'folder with an unreadable subfolder' "closed, unreadable: $closed" ((Get-LeftoverName (Split-Path $closed)) -join ', ')
} finally {
    if (Test-Path -LiteralPath $closed) {
        icacls $closed /remove:d $user | Out-Null
        # Without the deny removed the folder stays, and so does this exit code.
        if ($LASTEXITCODE -ne 0) {
            Add-AssertionFailure "(icacls remove deny): expected exit code 0 | received: $LASTEXITCODE, for $closed"
        }
    }
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'leftovers'
