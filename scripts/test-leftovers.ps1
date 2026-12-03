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
    Set-Content -LiteralPath (Join-Path $root 'deeper\gone.x\inside.txt') -Value 'not in the folder asked for'
    $kept = Join-Path $root 'kept'
    New-Item -ItemType Directory -Force (Join-Path $kept 'sub') | Out-Null
    Set-Content -LiteralPath (Join-Path $kept 'sub\a.txt') -Value 'a'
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

    # Items named with a leading dot, at any depth: the top level of a package
    # stage was checked, a folder inside it was not. A dot inside a name
    # (`a.dot`, `x.d`) doesn't count.
    $stage = New-Item -ItemType Directory -Force (Join-Path $root 'with [dots]')
    New-Item -ItemType Directory -Force (Join-Path $stage.FullName 'runtime\.cache'), (Join-Path $stage.FullName 'runtime\plain.d') | Out-Null
    Set-Content -LiteralPath (Join-Path $stage.FullName 'runtime\plain.d\a.dot') 'a'
    Set-Content -LiteralPath (Join-Path $stage.FullName 'runtime\.lock') 'x'
    Set-Content -LiteralPath (Join-Path $stage.FullName '.cargo-lock') 'x'
    Assert-Equal 'dot-named items at any depth' '.cargo-lock, runtime\.cache, runtime\.lock' ((Get-DotNamedItem $stage.FullName | Sort-Object) -join ', ')
    Assert-Equal 'dot-named items in a folder without any' '' ((Get-DotNamedItem $kept) -join ', ')

    # A subfolder this user may not list, as one a running service holds:
    # named, not skipped, and not a failure of its own.
    New-Item -ItemType Directory -Force $closed | Out-Null
    icacls $closed /deny "${user}:(RD)" | Out-Null
    # A failed deny would otherwise show as a listing that differs.
    if ($LASTEXITCODE -ne 0) {
        throw "(icacls deny): expected exit code 0 | received: $LASTEXITCODE, for $closed"
    }
    # A process with the backup privilege enabled (a shell started from an
    # elevated Git Bash has it) reads through the deny entry, so the folder
    # isn't unreadable and the check below would fail for that reason, not
    # for a fault in Get-LeftoverName. Say so and skip the check.
    $readable = $true
    try {
        $null = [IO.Directory]::GetFileSystemEntries($closed)
    } catch [UnauthorizedAccessException] {
        $readable = $false
    }
    if ($readable) {
        Add-AssertionFailure "(test environment): expected $closed to be unreadable after the deny entry | received: it listed, so this process reads through the ACL; SeBackupPrivilege is enabled, as in a shell started from an elevated Git Bash. Run the test from a PowerShell terminal"
    } else {
        Assert-Equal 'folder with an unreadable subfolder' "closed, unreadable: $closed" ((Get-LeftoverName (Split-Path $closed)) -join ', ')
    }

    # The installer's log is UTF-16, as /l*v writes it. The same failure is
    # counted once, and a line that isn't about a folder is left out.
    $log = Join-Path $root 'remove.log'
    Set-Content -LiteralPath $log -Encoding Unicode -Value @(
        'MSI (s) (AC:30) [07:49:22:092]: Note: 1: 2327 2: 32 3: C:\Program Files\X\ ',
        'MSI (s) (AC:30) [07:49:22:094]: Note: 1: 2318 2:  ',
        'MSI (s) (AC:30) [07:49:22:094]: Note: 1: 2327 2: 32 3: C:\Program Files\X\ ',
        'MSI (s) (AC:30) [07:49:22:096]: Note: 1: 2327 2: 145 3: C:\Program Files\X\sub\'
    )
    Assert-Equal 'installer log with folder failures' '2 x Windows error 32 removing C:\Program Files\X\, 1 x Windows error 145 removing C:\Program Files\X\sub\' ((Get-InstallerFolderFinding $log) -join ', ')
    $clean = Join-Path $root 'clean.log'
    Set-Content -LiteralPath $clean -Encoding Unicode -Value 'MSI (s) (AC:30) [07:49:22:094]: Note: 1: 2318 2:  '
    Assert-Equal 'installer log without folder failures' '' ((Get-InstallerFolderFinding $clean) -join ', ')
    $absent = Join-Path $root 'absent.log'
    Assert-Equal 'missing installer log' "no installer log at $absent" ((Get-InstallerFolderFinding $absent) -join ', ')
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
