<#
.SYNOPSIS
    Checks that wix.ps1 takes a `wix` from the PATH only when it reports the
    pinned version, and installs over a `wix.exe` that can't start.

.DESCRIPTION
    The executables are small batch files that print a version, or fail, in a
    scratch folder that is the whole PATH while the cases run. A batch file
    stands in for dotnet too, so nothing is downloaded, built or installed,
    and CI runs it in PowerShell 7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-wix.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'wix.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

# Writes `<Folder>\<Name>.cmd` that runs `$Body`, a stand-in for wix.exe or
# dotnet.exe, and returns its path.
function New-FakeTool([string] $Folder, [string[]] $Body, [string] $Name = 'wix') {
    New-Item -ItemType Directory -Force $Folder | Out-Null
    $path = Join-Path $Folder "$Name.cmd"
    Set-Content -LiteralPath $path -Value (@('@echo off') + $Body) -Encoding ascii
    $path
}

$root = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-wix-$PID"
$pathBefore = $env:PATH
try {
    New-Item -ItemType Directory -Force $root | Out-Null
    $pinned = New-FakeTool (Join-Path $root 'pinned') @('echo 5.0.2+aa2f1d2d')
    $plain = New-FakeTool (Join-Path $root 'plain') @('echo 5.0.2')
    $newer = New-FakeTool (Join-Path $root 'newer') @('echo 6.0.1+0f1e2d3c')
    $older = New-FakeTool (Join-Path $root 'older') @('echo 4.0.5')
    $failing = New-FakeTool (Join-Path $root 'failing') @('echo 5.0.2', 'exit /b 3')
    $silent = New-FakeTool (Join-Path $root 'silent') @('exit /b 0')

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

    # An interrupted install: a wix.exe that Windows can't start.
    $toolRoot = Join-Path $root 'tool-root'
    $tools = Join-Path $toolRoot 'syspilot-wix\5.0.2'
    $broken = Join-Path $tools 'wix.exe'
    New-Item -ItemType Directory -Force $tools | Out-Null
    Set-Content -LiteralPath $broken -Value 'not a program' -Encoding ascii
    Assert-Equal 'a wix that cannot start' '' "$(Get-WixVersion $broken)"

    $calls = Join-Path $root 'dotnet-calls.txt'
    New-FakeTool -Name 'dotnet' (Join-Path $root 'dotnet') @(
        "if exist `"$tools`" echo the broken install was left there>>`"$calls`"",
        "echo %*>>`"$calls`"",
        'echo Tool wix was installed.'
    ) | Out-Null
    $env:PATH = Join-Path $root 'dotnet'
    $installed = Install-PinnedWix -Version '5.0.2' -ToolRoot $toolRoot
    $env:PATH = $pathBefore
    Assert-Equal 'the path of a reinstalled wix' $broken (@($installed) -join '; ')
    Assert-Equal 'what dotnet was asked over a broken install' "tool install wix --version 5.0.2 --tool-path $tools" (
        @(Get-Content -LiteralPath $calls) -join '; '
    )

    New-FakeTool -Name 'dotnet' (Join-Path $root 'dotnet-failing') @('exit /b 7') | Out-Null
    $env:PATH = Join-Path $root 'dotnet-failing'
    $failure = try { Install-PinnedWix -Version '5.0.2' -ToolRoot $toolRoot } catch { "$_" }
    $env:PATH = $pathBefore
    Assert-Equal 'a dotnet that fails' '(wix): expected dotnet to install WiX 5.0.2 | received: exit code 7' "$failure"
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
