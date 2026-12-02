<#
.SYNOPSIS
    Reads the version a built syspilot-svc.exe reports. Dot-source it; it is
    not run directly.

.DESCRIPTION
    package.ps1 and test-package.ps1 name the package and its files after
    this version, so an executable that fails or prints something else must
    stop them here, not leave a package called "error: ..." or "0.4".

.EXAMPLE
    . (Join-Path $PSScriptRoot 'service-version.ps1')
    $version = Get-ServiceVersion 'target\x86_64-pc-windows-msvc\release\syspilot-svc.exe'
#>

# Runs `$Executable --version`, which prints the name and the version
# ("SysPilot service 0.4.12"), and returns the version. Fails unless the program
# exits with 0 and its last word is X.Y.Z.
function Get-ServiceVersion([Parameter(Mandatory)] [string] $Executable) {
    # Local to this function: under 'Stop', Windows PowerShell ends the script
    # at the first line a program writes to stderr, and stderr is where it
    # says why it failed.
    $ErrorActionPreference = 'Continue'
    $lines = @(& $Executable --version 2>&1 | ForEach-Object { "$_" })
    $printed = if ($lines) { $lines -join ' ' } else { 'nothing' }
    if ($LASTEXITCODE -ne 0) {
        throw "(version): expected X.Y.Z from syspilot-svc --version | received: exit code $LASTEXITCODE, $printed"
    }
    $version = $printed.Trim().Split(' ')[-1]
    if ($version -notmatch '^\d+\.\d+\.\d+$') {
        throw "(version): expected X.Y.Z from syspilot-svc --version | received: $printed"
    }
    $version
}
