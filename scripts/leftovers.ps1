<#
.SYNOPSIS
    Lists what is left in a folder. Dot-source it; it is not run directly.

.DESCRIPTION
    `Get-ChildItem -Recurse -Path X` on a folder X that does not exist does
    not fail: it takes the last part of X as a name filter and searches the
    parent folder, recursively, for anything with that name. For an install
    folder under Program Files that is a walk of all of Program Files, which
    takes minutes and reports any namesake as a leftover. -LiteralPath has no
    such fallback.

.EXAMPLE
    . (Join-Path $PSScriptRoot 'leftovers.ps1')
    $left = Get-LeftoverName 'C:\Program Files\SysPilot-Test.msi'
#>

# What a verbose Windows Installer log says about folders it could not remove,
# one line for each distinct failure with how often it happened, such as
# "45 x Windows error 32 removing C:\Program Files\X\". Windows Installer notes
# each as "1: 2327 2: <Windows error> 3: <folder>"; error 32 is a sharing
# violation (something holds the folder open, or runs with it as its current
# folder) and 145 is "not empty". None when the log has no such note; a log
# that is missing is named, so the reader doesn't take it for a clean one.
# The log is UTF-16, as `/l*v` writes it.
function Get-InstallerFolderFinding([Parameter(Mandatory)] [string] $Log) {
    if (-not (Test-Path -LiteralPath $Log)) {
        return @("no installer log at $Log")
    }
    # Counted by hand, in the order first seen: Group-Object orders its groups
    # differently in PowerShell 7 and in Windows PowerShell 5.1.
    $counts = [ordered]@{}
    foreach ($line in Get-Content -LiteralPath $Log -Encoding Unicode) {
        if ($line -match '1: 2327 2: (\d+) 3: (.+?)\s*$') {
            $key = "Windows error $($Matches[1]) removing $($Matches[2])"
            $counts[$key] = 1 + [int] $counts[$key]
        }
    }
    @($counts.Keys | ForEach-Object { "$($counts[$_]) x $_" })
}

# The paths, relative to $Folder, of every file and folder under it whose name
# starts with a dot, at any depth: what a build leaves, such as cargo's
# `.cargo-lock`. None when there is none.
function Get-DotNamedItem([Parameter(Mandatory)] [string] $Folder) {
    $root = (Get-Item -LiteralPath $Folder).FullName.TrimEnd('\')
    @(Get-ChildItem -LiteralPath $Folder -Recurse -Force |
        Where-Object { $_.Name -like '.*' } |
        ForEach-Object { $_.FullName.Substring($root.Length + 1) })
}

# The names of everything under $Folder, hidden items included; none when
# $Folder does not exist, and its own name when it is a file. A folder that
# cannot be read is named as "unreadable: <path>", so that a check built on
# this says what it could not look at. Never looks outside $Folder.
function Get-LeftoverName([Parameter(Mandatory)] [string] $Folder) {
    if (-not (Test-Path -LiteralPath $Folder)) {
        return @()
    }
    $names = @(Get-ChildItem -LiteralPath $Folder -Recurse -Force -ErrorVariable unreadable -ErrorAction SilentlyContinue |
        ForEach-Object Name)
    $names + @($unreadable | ForEach-Object { "unreadable: $($_.TargetObject)" })
}
