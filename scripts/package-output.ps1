<#
.SYNOPSIS
    Reads the package's path from what package.ps1 prints. Dot-source it; it
    is not run directly.

.DESCRIPTION
    package.ps1 prints "<path> (<size> MB)" for the package it built.
    test-package.ps1 needs the path. A path can hold " (", as a checkout in
    `syspilot (2)` does, so the size is cut off from the end, not the path
    from the first parenthesis.

.EXAMPLE
    . (Join-Path $PSScriptRoot 'package-output.ps1')
    $package = Get-PackagePath (& ./scripts/package.ps1 -SkipBuild)
#>

# The size suffix package.ps1 prints after the path, in any culture's decimal
# separator.
$script:PackageSizeSuffix = ' \([0-9][0-9.,]* MB\)$'

# The path in the last line of `$Output` that names an .msi with its size, or
# $null when no line does.
function Get-PackagePath([string[]] $Output) {
    $line = @($Output | Where-Object { $_ -match "\.msi$script:PackageSizeSuffix" }) | Select-Object -Last 1
    if ($line) {
        $line -replace $script:PackageSizeSuffix
    }
}
