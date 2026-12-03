<#
.SYNOPSIS
    Checks that make-icon.ps1 writes the icon where a relative -Path says.

.DESCRIPTION
    A relative path is relative to PowerShell's current location. .NET
    resolves one against the process's directory instead, and Set-Location
    does not change that directory, so the script has to make the path
    absolute itself. This sets the two apart, in a scratch folder, and draws
    the icon to a relative path with a folder in it, to a bare file name and
    to a folder with brackets in its name. A fake writer that fails after the
    file exists checks that the failed run leaves the folder removable.
    Needs nothing else, so CI runs it, in PowerShell 7 and in Windows
    PowerShell 5.1.

.EXAMPLE
    ./scripts/test-make-icon.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'assert.ps1')

$scratch = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-make-icon-$PID"
$locationFolder = Join-Path $scratch 'location'
$directoryFolder = Join-Path $scratch 'directory'

# Draws the icon to `$Relative`, with PowerShell in `$locationFolder` and the
# process in `$directoryFolder`, and checks that the file is in the first
# and is an icon: the header of an .ico file is a reserved word of 0, the
# type 1 and the number of images, 8.
function Test-IconPath([string] $Case, [string] $Relative) {
    $expected = Join-Path $locationFolder $Relative
    try {
        $summary = @(& (Join-Path $PSScriptRoot 'make-icon.ps1') -Path $Relative) | Select-Object -Last 1
    } catch {
        Add-AssertionFailure "($Case): expected an icon at $expected | received: $($_.Exception.Message)"
        return
    }
    $found = @($expected, (Join-Path $directoryFolder $Relative) | Where-Object { Test-Path -LiteralPath $_ }) -join ' and '
    Assert-Equal "${Case}: where the icon is" $expected $found
    $header = if (Test-Path -LiteralPath $expected) {
        ([IO.File]::ReadAllBytes($expected) | Select-Object -First 6 | ForEach-Object { $_.ToString('x2') }) -join ''
    } else {
        'no file'
    }
    Assert-Equal "${Case}: icon header" '000001000800' $header
    # The line the script ends with names the size of the file it wrote: read
    # with -Path, a name with brackets matched nothing and the size was 0.
    if (Test-Path -LiteralPath $expected) {
        $size = (Get-Item -LiteralPath $expected).Length
        Assert-Equal "${Case}: size in the summary" ('({0:N0} bytes, 8 sizes)' -f $size) ($summary -replace '^.* \(', '(')
    }
}

# The script's own New-Object calls resolve to a function of the caller's scope
# before the cmdlet, so this fake fails the one that wraps the .ico file in a
# writer, as a disk error half way through the file would, and passes every
# other call on. The images are drawn before that point, so what the failure
# leaves open is the file.
function Invoke-IconWithFailingFileWriter([string] $Target) {
    function New-Object {
        if ($args[0] -eq 'System.IO.BinaryWriter' -and $args[1] -is [IO.FileStream]) {
            throw 'FailingFileWriter: the writer over the icon file failed'
        }
        Microsoft.PowerShell.Utility\New-Object @args
    }
    & (Join-Path $PSScriptRoot 'make-icon.ps1') -Path $Target | Out-Null
}

New-Item -ItemType Directory -Force $locationFolder, $directoryFolder | Out-Null
$directoryBefore = [Environment]::CurrentDirectory
Push-Location -LiteralPath $locationFolder
try {
    [Environment]::CurrentDirectory = $directoryFolder
    Test-IconPath 'relative path with a folder' 'icons\relative.ico'
    Test-IconPath 'bare file name' 'bare.ico'
    # Brackets are wildcards to -Path; the size line at the end of the script
    # looked the file up that way and failed for a name like this one.
    Test-IconPath 'folder with brackets' 'icons [1]\bracketed.ico'

    # A failure after the file was created must not leave it open: the folder
    # holding it can still be removed. The failure is the fake's, not an
    # incidental one, so its message is what the call must end with.
    $failing = Join-Path $scratch 'failing'
    $failureMessage = Get-ThrownMessage { Invoke-IconWithFailingFileWriter (Join-Path $failing 'failing.ico') }
    Assert-Equal 'failure while writing the icon file' 'FailingFileWriter: the writer over the icon file failed' $failureMessage
    $removeError = ''
    try { Remove-Item -LiteralPath $failing -Recurse -Force } catch { $removeError = $_.Exception.Message }
    Assert-Equal 'removing the folder of a failed icon' '' $removeError
    Assert-Equal 'folder of a failed icon is gone' $false (Test-Path -LiteralPath $failing)
} finally {
    [Environment]::CurrentDirectory = $directoryBefore
    Pop-Location
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'make-icon'
