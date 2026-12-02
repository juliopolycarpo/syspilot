<#
.SYNOPSIS
    Checks that release-package.ps1 reads a package's properties and refuses a
    package that is not the one for the release tag.

.DESCRIPTION
    Makes small packages in a scratch folder: a Windows Installer database
    with only a Property table, written through the same COM object that the
    script reads with. It needs no WiX and no build, so CI runs it, in
    PowerShell 7 and in Windows PowerShell 5.1.

    The packages hold properties and nothing to install, so this checks the
    reading and the comparison, not that a real package carries the same
    properties: package.ps1 builds that, and test-package.ps1 installs it.

.EXAMPLE
    ./scripts/test-release-package.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'release-package.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

# Writes a package whose Property table holds `$Property`.
function New-PropertyPackage([string] $Path, [hashtable] $Property) {
    $installer = New-Object -ComObject WindowsInstaller.Installer
    $database = Invoke-ComMember $installer 'OpenDatabase' @($Path, 3)
    $table = 'CREATE TABLE `Property` (`Property` CHAR(72) NOT NULL, `Value` LONGCHAR NOT NULL LOCALIZABLE PRIMARY KEY `Property`)'
    foreach ($sql in @($table) + @($Property.GetEnumerator() | ForEach-Object {
        "INSERT INTO ``Property`` (``Property``, ``Value``) VALUES ('$($_.Key)', '$($_.Value)')"
    })) {
        $view = Invoke-ComMember $database 'OpenView' @($sql)
        [void](Invoke-ComMember $view 'Execute')
        [void](Invoke-ComMember $view 'Close')
        [void][Runtime.InteropServices.Marshal]::ReleaseComObject($view)
    }
    [void](Invoke-ComMember $database 'Commit')
    [void][Runtime.InteropServices.Marshal]::ReleaseComObject($database)
    [void][Runtime.InteropServices.Marshal]::ReleaseComObject($installer)
}

# The text of each command in `$Script` that deletes recursively: Remove-Item
# or one of its aliases with a -Recurse parameter, however it is abbreviated
# (-Rec, -r) and wherever it stands among the arguments. Found in the syntax
# tree, so it sees `Remove-Item -LiteralPath $x -Force -Recurse`, which a
# search for the text "Remove-Item -Recurse" does not, and skips a comment or
# a string that only mentions one.
function Get-RecursiveRemoval([string] $Script) {
    $tree = [Management.Automation.Language.Parser]::ParseInput($Script, [ref] $null, [ref] $null)
    $removers = 'Remove-Item', 'ri', 'rm', 'rmdir', 'rd', 'del', 'erase'
    $commands = $tree.FindAll({ param($node) $node -is [Management.Automation.Language.CommandAst] }, $true)
    foreach ($command in $commands) {
        if ($removers -notcontains $command.GetCommandName()) { continue }
        foreach ($element in $command.CommandElements) {
            if ($element -is [Management.Automation.Language.CommandParameterAst] -and 'Recurse'.StartsWith($element.ParameterName, [StringComparison]::OrdinalIgnoreCase)) {
                $command.Extent.Text
                break
            }
        }
    }
}

$root = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-release-package-$PID"
try {
    New-Item -ItemType Directory -Force $root | Out-Null

    # The tag's version.
    Assert-Equal 'version of a tag' '0.4.12' (Get-TagVersion 'v0.4.12')
    foreach ($tag in 'v0.4', 'V0.4.0', '0.4.0', 'v0.4.0-rc.1', 'v0.4.0.1', 'v0.4.x', ' v0.4.0', "v0.4.0`n", '') {
        $thrown = Get-ThrownMessage { Get-TagVersion $tag }
        Assert-Equal "tag '$tag' refused" "(tag): expected vX.Y.Z | received: $tag" $thrown
    }

    # The comparison, with the values of a release package.
    $good = @{ ProductVersion = '0.4.0'; ProductName = 'SysPilot'; Manufacturer = 'SysPilot contributors' }
    # The problem with the good properties, `$Change` applied on top.
    function Get-ProblemWith([string] $Tag, [hashtable] $Change = @{}) {
        $property = $good.Clone()
        foreach ($key in $Change.Keys) { $property[$key] = $Change[$key] }
        Get-ReleasePackageProblem -Tag $Tag @property
    }
    Assert-Equal 'matching properties' $null (Get-ProblemWith 'v0.4.0')
    Assert-Equal 'older version' "(package): expected ProductVersion 0.4.1, the tag's | received: 0.4.0" (Get-ProblemWith 'v0.4.1')
    Assert-Equal 'newer version' "(package): expected ProductVersion 0.3.9, the tag's | received: 0.4.0" (Get-ProblemWith 'v0.3.9')
    Assert-Equal 'no version' "(package): expected ProductVersion 0.4.0, the tag's | received: no such property" (Get-ProblemWith 'v0.4.0' @{ ProductVersion = $null })
    Assert-Equal 'a version that only starts like the tag' "(package): expected ProductVersion 0.4.0, the tag's | received: 0.4.0.1" (Get-ProblemWith 'v0.4.0' @{ ProductVersion = '0.4.0.1' })
    Assert-Equal 'test instance name' '(package): expected ProductName SysPilot | received: SysPilot-Test.msi' (Get-ProblemWith 'v0.4.0' @{ ProductName = 'SysPilot-Test.msi' })
    Assert-Equal 'name in another case' '(package): expected ProductName SysPilot | received: syspilot' (Get-ProblemWith 'v0.4.0' @{ ProductName = 'syspilot' })
    Assert-Equal 'another manufacturer' '(package): expected Manufacturer SysPilot contributors | received: Somebody else' (Get-ProblemWith 'v0.4.0' @{ Manufacturer = 'Somebody else' })

    # The reading, from real database files.
    $release = Join-Path $root 'release.msi'
    New-PropertyPackage $release $good
    Assert-Equal 'ProductVersion read' '0.4.0' (Read-PackageProperty -Path $release -Name 'ProductVersion')
    Assert-Equal 'ProductName read' 'SysPilot' (Read-PackageProperty -Path $release -Name 'ProductName')
    Assert-Equal 'Manufacturer read' 'SysPilot contributors' (Read-PackageProperty -Path $release -Name 'Manufacturer')
    Assert-Equal 'a property the package lacks' $null (Read-PackageProperty -Path $release -Name 'UpgradeCode')
    Assert-Equal 'a name that is not a property name' "(property): expected a name of letters, digits and underscores | received: x' OR '1'='1" (Get-ThrownMessage { Read-PackageProperty -Path $release -Name "x' OR '1'='1" })

    # The check as sign-release.ps1 calls it.
    Assert-Equal 'package of the tag' 'nothing thrown' (Get-ThrownMessage { Assert-ReleasePackage -Package $release -Tag 'v0.4.0' })
    Assert-Equal 'package of another version' "(package): expected ProductVersion 0.5.0, the tag's | received: 0.4.0" (Get-ThrownMessage { Assert-ReleasePackage -Package $release -Tag 'v0.5.0' })

    $stranger = Join-Path $root 'stranger.msi'
    New-PropertyPackage $stranger @{ ProductVersion = '0.4.0'; ProductName = 'SysPilot'; Manufacturer = 'Somebody else' }
    Assert-Equal 'package of another maker' '(package): expected Manufacturer SysPilot contributors | received: Somebody else' (Get-ThrownMessage { Assert-ReleasePackage -Package $stranger -Tag 'v0.4.0' })

    # A file that is not a package has no properties to compare.
    $notPackage = Join-Path $root 'not-a-package.msi'
    Set-Content -LiteralPath $notPackage 'plain text'
    # The refusal is Windows Installer's own, on opening the database: the
    # call's description, after the wrapper's text, which is localized.
    $thrown = Get-ThrownMessage { Assert-ReleasePackage -Package $notPackage -Tag 'v0.4.0' }
    Assert-Equal 'a file that is not a package is not signed' 'OpenDatabase,DatabasePath,OpenMode' ($thrown -replace '^.*: "(.*)"$', '$1')

    # The download folder is emptied only for a real tag. A scratch repository
    # sits beside a `docs` folder that a tag with `..` in it would reach.
    $scratchRepository = Join-Path $root 'repository'
    $docs = Join-Path $root 'docs'
    $keep = Join-Path $docs 'keep.txt'
    $oldDownload = Join-Path $scratchRepository 'dist\release-v1.2.3'
    $otherDownload = Join-Path $scratchRepository 'dist\release-v1.2.4'
    New-Item -ItemType Directory -Force $docs, $oldDownload, $otherDownload | Out-Null
    Set-Content -LiteralPath $keep 'documentation'
    Set-Content -LiteralPath (Join-Path $oldDownload 'old.msi') 'an earlier download'
    Set-Content -LiteralPath (Join-Path $otherDownload 'other.msi') 'another release'

    foreach ($tag in 'x\..\..\..\docs', 'v1.2.3\..\..\..\docs', 'v1.2.3/../../../docs', 'v1.2.3 ') {
        $thrown = Get-ThrownMessage { Reset-ReleaseDownloadFolder -Repository $scratchRepository -Tag $tag }
        Assert-Equal "download folder for tag '$tag' refused" "(tag): expected vX.Y.Z | received: $tag" $thrown
    }
    Assert-Equal 'a refused tag deleted nothing outside dist' 'documentation' ((Get-Content -LiteralPath $keep) -join '')
    Assert-Equal 'a refused tag left the earlier download' $true (Test-Path -LiteralPath (Join-Path $oldDownload 'old.msi'))

    $folder = Reset-ReleaseDownloadFolder -Repository $scratchRepository -Tag 'v1.2.3'
    Assert-Equal 'download folder of a tag' $oldDownload $folder
    Assert-Equal 'the tag''s earlier download is removed' $false (Test-Path -LiteralPath $oldDownload)
    Assert-Equal 'another release''s download stays' $true (Test-Path -LiteralPath (Join-Path $otherDownload 'other.msi'))
    Assert-Equal 'a tag with no download folder yet' $oldDownload (Reset-ReleaseDownloadFolder -Repository $scratchRepository -Tag 'v1.2.3')

    # The search for a recursive removal, on made-up scripts.
    Assert-Equal 'recursive removal: -Recurse first' 'Remove-Item -Recurse $x' ((Get-RecursiveRemoval 'Remove-Item -Recurse $x') -join '; ')
    Assert-Equal 'recursive removal: -LiteralPath before -Recurse' 'Remove-Item -LiteralPath $x -Recurse' ((Get-RecursiveRemoval 'Remove-Item -LiteralPath $x -Recurse') -join '; ')
    Assert-Equal 'recursive removal: alias and short parameter' 'rm -r $x' ((Get-RecursiveRemoval 'rm -r $x') -join '; ')
    Assert-Equal 'recursive removal: inside a block' 'Remove-Item $x -Rec -Force' ((Get-RecursiveRemoval 'if ($y) { Remove-Item $x -Rec -Force }') -join '; ')
    Assert-Equal 'recursive removal: two commands' 'Remove-Item $a -Recurse; del $b -Recurse' ((Get-RecursiveRemoval "Remove-Item `$a -Recurse`ndel `$b -Recurse") -join '; ')
    Assert-Equal 'removal without -Recurse' '' ((Get-RecursiveRemoval 'Remove-Item -Force $x') -join '; ')
    Assert-Equal 'another command with -Recurse' '' ((Get-RecursiveRemoval 'Get-ChildItem -Recurse $x') -join '; ')
    Assert-Equal 'a comment and a string that mention it' '' ((Get-RecursiveRemoval "# Remove-Item -Recurse `$x`n'Remove-Item -Recurse `$x'") -join '; ')

    # sign-release.ps1 itself is not run here (it needs the agent and GitHub),
    # so check its wiring in the source: it loads the helper, checks the tag
    # before it deletes or downloads anything, and calls the check for a tag's
    # package before it asks the agent to sign.
    $signScript = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'sign-release.ps1') -Raw
    $resetAt = $signScript.IndexOf('Reset-ReleaseDownloadFolder -Repository $repository -Tag $Tag')
    $downloadAt = $signScript.IndexOf('gh release download')
    $checkAt = $signScript.IndexOf('Assert-ReleasePackage -Package $Package -Tag $Tag')
    $signAt = $signScript.IndexOf('& $keygen -Y sign')
    Assert-Equal 'sign-release.ps1 loads the helper' $true $signScript.Contains("'release-package.ps1'")
    Assert-Equal 'sign-release.ps1 checks the tag before it deletes and downloads' $true ($resetAt -ge 0 -and $downloadAt -gt $resetAt)
    Assert-Equal 'sign-release.ps1 deletes no folder of its own' '' ((Get-RecursiveRemoval $signScript) -join '; ')
    Assert-Equal 'sign-release.ps1 checks the package before signing' $true ($checkAt -ge 0 -and $signAt -gt $checkAt)
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'release-package'
