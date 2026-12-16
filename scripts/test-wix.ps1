<#
.SYNOPSIS
    Checks that wix.ps1 takes a `wix` from the PATH only when it reports the
    pinned version.

.DESCRIPTION
    The executables are small batch files that print a version, or fail, in a
    scratch folder that is the whole PATH while the cases run. Nothing is
    built or installed, so CI runs it in PowerShell 7 and in Windows
    PowerShell 5.1.

.EXAMPLE
    ./scripts/test-wix.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'wix.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

# Writes `<Folder>\wix.cmd` that runs `$Body`, a stand-in for wix.exe, and
# returns its path.
function New-FakeWix([string] $Folder, [string[]] $Body) {
    New-Item -ItemType Directory -Force $Folder | Out-Null
    $path = Join-Path $Folder 'wix.cmd'
    Set-Content -LiteralPath $path -Value (@('@echo off') + $Body) -Encoding ascii
    $path
}

$root = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-wix-$PID"
$pathBefore = $env:PATH
try {
    New-Item -ItemType Directory -Force $root | Out-Null
    $pinned = New-FakeWix (Join-Path $root 'pinned') @('echo 5.0.2+aa2f1d2d')
    $plain = New-FakeWix (Join-Path $root 'plain') @('echo 5.0.2')
    $newer = New-FakeWix (Join-Path $root 'newer') @('echo 6.0.1+0f1e2d3c')
    $older = New-FakeWix (Join-Path $root 'older') @('echo 4.0.5')
    $failing = New-FakeWix (Join-Path $root 'failing') @('echo 5.0.2', 'exit /b 3')
    $silent = New-FakeWix (Join-Path $root 'silent') @('exit /b 0')

    Assert-Equal 'version with build metadata' '5.0.2' (Get-WixVersion $pinned)
    Assert-Equal 'version without build metadata' '5.0.2' (Get-WixVersion $plain)
    # Interpolated: no version is $null, which Assert-Equal tells from ''.
    Assert-Equal 'a wix that fails' '' "$(Get-WixVersion $failing)"
    Assert-Equal 'a wix that prints nothing' '' "$(Get-WixVersion $silent)"
    Assert-Equal 'a wix that is not there' '' "$(Get-WixVersion (Join-Path $root 'absent\wix.cmd'))"

    # The PATH is only the folders of the case, so a real WiX on this machine
    # can't answer for the fake one.
    $cases = @(
        @{ Name = 'only the pinned version'; Folders = 'pinned'; Expected = $pinned },
        @{ Name = 'a newer version first'; Folders = 'newer', 'pinned'; Expected = $pinned },
        @{ Name = 'an older version first'; Folders = 'older', 'pinned'; Expected = $pinned },
        @{ Name = 'a failing wix first'; Folders = 'failing', 'pinned'; Expected = $pinned },
        @{ Name = 'only a newer version'; Folders = 'newer'; Expected = '' },
        @{ Name = 'only an older version'; Folders = 'older'; Expected = '' },
        @{ Name = 'only a failing wix'; Folders = 'failing', 'silent'; Expected = '' },
        @{ Name = 'no wix at all'; Folders = ,'empty'; Expected = '' }
    )
    New-Item -ItemType Directory -Force (Join-Path $root 'empty') | Out-Null
    foreach ($case in $cases) {
        $env:PATH = ($case.Folders | ForEach-Object { Join-Path $root $_ }) -join ';'
        $found = Find-PathWix '5.0.2'
        $env:PATH = $pathBefore
        Assert-Equal "wix on the PATH with $($case.Name)" $case.Expected "$found"
    }
} finally {
    $env:PATH = $pathBefore
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}

# A bare extension name can select a newer global installation even
# when the command itself has the right version.
$package = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'package.ps1')
Assert-Equal 'build pins the Util extension to the tool version' $true (
    $package.Contains('-ext "WixToolset.Util.wixext/$wixVersion"')
)

Complete-Assertion 'wix'
