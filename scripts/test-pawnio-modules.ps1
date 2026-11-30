<#
.SYNOPSIS
    Checks that pawnio-modules.ps1 copies the pinned modules and their licence
    text and nothing else, and refuses an interrupted fetch.

.DESCRIPTION
    Builds a scratch folder with modules, a licence text, stray files and a
    `.part` file. Needs nothing else, so CI runs it, in PowerShell 7 and in
    Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-pawnio-modules.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'pawnio-modules.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

# The names in a folder, sorted so that the culture does not matter.
function Get-FolderName([string] $Folder) {
    if (-not (Test-Path -LiteralPath $Folder)) { return 'no such folder' }
    (@(Get-ChildItem -LiteralPath $Folder -Force | ForEach-Object Name) | Sort-Object) -join ', '
}

$root = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-pawnio-modules-$PID"
try {
    $source = Join-Path $root 'source'
    New-Item -ItemType Directory -Force (Join-Path $source 'nested') | Out-Null
    foreach ($name in 'AMDFamily17.bin', 'LpcIO.bin', 'LICENSE-LGPL-2.1.txt', 'old-module.bin.bak', 'notes.txt', 'nested\Deep.bin') {
        Set-Content -LiteralPath (Join-Path $source $name) $name
    }

    $destination = Join-Path $root 'copy'
    $copied = Copy-PawnioModule -Source $source -Destination $destination
    Assert-Equal 'names returned' 'AMDFamily17.bin, LICENSE-LGPL-2.1.txt, LpcIO.bin' (($copied | Sort-Object) -join ', ')
    Assert-Equal 'files copied' 'AMDFamily17.bin, LICENSE-LGPL-2.1.txt, LpcIO.bin' (Get-FolderName $destination)
    Assert-Equal 'content copied' 'LpcIO.bin' (Get-Content -LiteralPath (Join-Path $destination 'LpcIO.bin'))

    # An interrupted fetch: the .part file stops the package, and nothing is copied.
    Set-Content -LiteralPath (Join-Path $source 'IntelMSR.bin.part') 'half a module'
    $refused = Join-Path $root 'refused'
    $message = ''
    try {
        Copy-PawnioModule -Source $source -Destination $refused | Out-Null
    } catch {
        $message = $_.Exception.Message
    }
    Assert-Equal 'unfinished download refused' "(pawnio-modules): expected no unfinished downloads in $source | received: IntelMSR.bin.part. Delete them and run cargo xtask fetch-modules --force" $message
    Assert-Equal 'nothing copied for an unfinished download' 'no such folder' (Get-FolderName $refused)

    # A folder with nothing to ship gives an empty list, which the caller warns about.
    $bare = Join-Path $root 'bare'
    New-Item -ItemType Directory -Force $bare | Out-Null
    Set-Content -LiteralPath (Join-Path $bare 'notes.txt') 'notes'
    $none = @(Copy-PawnioModule -Source $bare -Destination (Join-Path $root 'bare-copy'))
    Assert-Equal 'folder without modules' 0 $none.Count
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'pawnio-modules'
