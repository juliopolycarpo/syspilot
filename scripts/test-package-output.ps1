<#
.SYNOPSIS
    Checks that package-output.ps1 reads the package's path from what
    package.ps1 prints, also when the path holds parentheses.

.DESCRIPTION
    Made-up output lines only; it needs no build, so CI runs it, in
    PowerShell 7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-package-output.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'package-output.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

$hash = 'sha256 0123abcd'

Assert-Equal 'plain path' 'C:\src\dist\x.msi' (Get-PackagePath @('C:\src\dist\x.msi (12.3 MB)', $hash))
# Regression: the path was cut at its first " (".
Assert-Equal 'checkout folder with a number in parentheses' 'C:\a (2)\dist\x.msi' (Get-PackagePath @('C:\a (2)\dist\x.msi (12.3 MB)', $hash))
Assert-Equal 'parentheses and brackets' 'C:\a (2) [1]\dist\x (beta).msi' (Get-PackagePath @('C:\a (2) [1]\dist\x (beta).msi (0.5 MB)', $hash))
Assert-Equal 'comma as the decimal separator' 'C:\a\x.msi' (Get-PackagePath @('C:\a\x.msi (12,3 MB)'))
Assert-Equal 'the last package line wins' 'C:\b\y.msi' (Get-PackagePath @('C:\a\x.msi (1.0 MB)', 'C:\b\y.msi (2.0 MB)'))
Assert-Equal 'a warning line is not a package' '' "$(Get-PackagePath @('WARNING: No pawnio-modules directory (see x.msi (1 MB) later)'))"
Assert-Equal 'no package line' '' "$(Get-PackagePath @($hash))"

Complete-Assertion 'package-output'
