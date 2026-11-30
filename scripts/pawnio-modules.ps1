<#
.SYNOPSIS
    Copies the PawnIO modules into a package's stage folder. Dot-source it; it
    is not run directly.

.DESCRIPTION
    The installer harvests everything in the stage folder, so what is copied
    is what ships. `cargo xtask fetch-modules` leaves the pinned modules
    (`*.bin`) and the licence text (`LICENSE-*.txt`) in pawnio-modules; any
    other file there is a leftover of an older fetch or of something tried by
    hand and stays out. A `*.part` file is an interrupted fetch, which may
    have left a module truncated or missing, so it stops the package.

.EXAMPLE
    . (Join-Path $PSScriptRoot 'pawnio-modules.ps1')
    $copied = Copy-PawnioModule -Source 'pawnio-modules' -Destination 'dist\SysPilot-0.4.0-x64\pawnio-modules'
#>

# Copies the modules and licence texts of `$Source` into `$Destination`,
# which is created, and returns the names it copied. Both are full paths:
# .NET resolves a relative one against the process's directory, not
# PowerShell's location.
function Copy-PawnioModule {
    param(
        [Parameter(Mandatory)] [string] $Source,
        [Parameter(Mandatory)] [string] $Destination
    )
    $files = @(Get-ChildItem -LiteralPath $Source -Force -File)
    $unfinished = @($files | Where-Object { $_.Name -like '*.part' })
    if ($unfinished) {
        throw "(pawnio-modules): expected no unfinished downloads in $Source | received: $($unfinished.Name -join ', '). Delete them and run cargo xtask fetch-modules --force"
    }
    $wanted = @($files | Where-Object { $_.Name -like '*.bin' -or $_.Name -like 'LICENSE-*.txt' })
    [void][IO.Directory]::CreateDirectory($Destination)
    foreach ($file in $wanted) {
        Copy-Item -LiteralPath $file.FullName -Destination $Destination
    }
    $wanted | ForEach-Object Name
}
