<#
.SYNOPSIS
    Reads an installer package's properties and checks them against a release
    tag. Dot-source it; it is not run directly.

.DESCRIPTION
    sign-release.ps1 downloads the draft release's package and signs it with
    the release key. A signature makes the package an update for every
    installed copy, so before signing it checks that the package is the one
    the tag names: its ProductVersion is the tag's version, and its
    ProductName and Manufacturer are the ones installer\syspilot.wxs fixes for
    the product.

    The properties are read through the Windows Installer COM object, which
    Windows PowerShell 5.1 and PowerShell 7 both load.

    This stops a package of another version. It does not tell a rebuilt
    package of the same version from the one CI built.

.EXAMPLE
    . (Join-Path $PSScriptRoot 'release-package.ps1')
    Assert-ReleasePackage -Package 'dist\release-v0.4.0\SysPilot-0.4.0-x64.msi' -Tag 'v0.4.0'
#>

# What installer\syspilot.wxs fixes for the product instance. A test instance
# has another name, and is never released.
$script:ReleaseProductName = 'SysPilot'
$script:ReleaseManufacturer = 'SysPilot contributors'

# The version a release tag names: `v0.4.0` gives `0.4.0`. Only vX.Y.Z is a
# release tag (see .github/workflows/release.yml).
function Get-TagVersion([string] $Tag) {
    # Case-sensitive, and \d only for ASCII digits, as the updater's parser
    # (crates\update\src\version.rs) is. A trailing newline would pass `$`.
    if ($Tag -cmatch '^v([0-9]+\.[0-9]+\.[0-9]+)\z') {
        return $Matches[1]
    }
    throw "(tag): expected vX.Y.Z | received: $Tag"
}

# The folder a release's package is downloaded into, `dist\release-<tag>`
# under `$Repository`, emptied first. The tag is checked before it is part of
# a path that gets deleted: `x\..\..\..\docs` would name a folder outside
# `dist`, and `Remove-Item -Recurse` would not ask.
function Reset-ReleaseDownloadFolder {
    param(
        [Parameter(Mandatory)] [string] $Repository,
        [Parameter(Mandatory)] [string] $Tag
    )
    [void](Get-TagVersion $Tag)
    $folder = Join-Path $Repository "dist\release-$Tag"
    if (Test-Path -LiteralPath $folder) {
        Remove-Item -LiteralPath $folder -Recurse -Force
    }
    $folder
}

# One value of a package's Property table, or $null when the table has no such
# property. `$Path` is a full path: Windows Installer resolves a relative one
# against the process's directory, not PowerShell's location.
function Read-PackageProperty {
    param(
        [Parameter(Mandatory)] [string] $Path,
        [Parameter(Mandatory)] [string] $Name
    )
    if ($Name -notmatch '^\w+$') {
        throw "(property): expected a name of letters, digits and underscores | received: $Name"
    }
    $installer = New-Object -ComObject WindowsInstaller.Installer
    $database = $null
    $view = $null
    $record = $null
    try {
        # The members are called by name: PowerShell does not bind this
        # object's parameterized properties the same way in both editions.
        $database = Invoke-ComMember $installer 'OpenDatabase' @($Path, 0)
        $view = Invoke-ComMember $database 'OpenView' @("SELECT ``Value`` FROM ``Property`` WHERE ``Property``='$Name'")
        [void](Invoke-ComMember $view 'Execute')
        $record = Invoke-ComMember $view 'Fetch'
        if ($null -eq $record) { return $null }
        Invoke-ComMember $record 'StringData' @(1)
    } finally {
        foreach ($object in $record, $view, $database, $installer) {
            if ($null -ne $object) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($object) }
        }
    }
}

function Invoke-ComMember($Target, [string] $Member, [object[]] $Argument) {
    # StringData is a parameterized property, the others are methods.
    $kind = if ($Member -eq 'StringData') { 'GetProperty' } else { 'InvokeMethod' }
    $Target.GetType().InvokeMember($Member, $kind, $null, $Target, $Argument)
}

# What is wrong with the properties a package declares for `$Tag`, as
# "(package): expected X | received: Y", or $null when they are right. Only
# the first problem is reported, the version before the name.
function Get-ReleasePackageProblem {
    param(
        [Parameter(Mandatory)] [string] $Tag,
        [string] $ProductVersion,
        [string] $ProductName,
        [string] $Manufacturer
    )
    $version = Get-TagVersion $Tag
    if ($ProductVersion -cne $version) {
        return "(package): expected ProductVersion $version, the tag's | received: $(Format-Found $ProductVersion)"
    }
    if ($ProductName -cne $script:ReleaseProductName) {
        return "(package): expected ProductName $script:ReleaseProductName | received: $(Format-Found $ProductName)"
    }
    if ($Manufacturer -cne $script:ReleaseManufacturer) {
        return "(package): expected Manufacturer $script:ReleaseManufacturer | received: $(Format-Found $Manufacturer)"
    }
    $null
}

function Format-Found([string] $Value) {
    if ($Value) { $Value } else { 'no such property' }
}

# Stops with the problem unless the package at `$Package` is the one for
# `$Tag`. Call it before signing.
function Assert-ReleasePackage {
    param(
        [Parameter(Mandatory)] [string] $Package,
        [Parameter(Mandatory)] [string] $Tag
    )
    $full = (Resolve-Path -LiteralPath $Package).Path
    $problem = Get-ReleasePackageProblem -Tag $Tag `
        -ProductVersion (Read-PackageProperty -Path $full -Name 'ProductVersion') `
        -ProductName (Read-PackageProperty -Path $full -Name 'ProductName') `
        -Manufacturer (Read-PackageProperty -Path $full -Name 'Manufacturer')
    if ($problem) { throw $problem }
}
