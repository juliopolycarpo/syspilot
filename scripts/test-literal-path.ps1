<#
.SYNOPSIS
    Checks that the scripts that handle repository paths read them as they are,
    with -LiteralPath, so that a checkout in a folder with brackets in its name
    works.

.DESCRIPTION
    -Path treats [ and ] as a wildcard set: in a folder named `syspilot [1]`,
    `Test-Path -Path .\syspilot [1]\x` looks for a folder named `syspilot 1`
    and says that the build is missing. package.ps1, sign-release.ps1,
    capture-pages.ps1 and test-package.ps1 build their paths from the
    repository's, so each of their commands that takes a path has to name
    -LiteralPath. The check reads the
    syntax tree of each script, and runs on made-up scripts first. Needs
    nothing else, so CI runs it, in PowerShell 7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-literal-path.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'assert.ps1')

# The commands whose arguments are paths, with the aliases the scripts could use.
$pathCommands = 'Test-Path', 'Resolve-Path', 'Remove-Item', 'Get-ChildItem', 'Get-Content', 'Set-Content', 'Copy-Item', 'ri', 'rm', 'del', 'gci', 'ls', 'dir', 'gc', 'sc', 'cpi', 'copy', 'cp'

# The text of each command in `$Script` that takes a path and doesn't name
# -LiteralPath, however the parameter is abbreviated, apart from `$Allowed`,
# the exact text of commands that are fine as they are.
function Get-PathCommandWithoutLiteralPath([string] $Script, [string[]] $Allowed = @()) {
    $tree = [Management.Automation.Language.Parser]::ParseInput($Script, [ref] $null, [ref] $null)
    $commands = $tree.FindAll({ param($node) $node -is [Management.Automation.Language.CommandAst] }, $true)
    foreach ($command in $commands) {
        if ($pathCommands -notcontains $command.GetCommandName()) { continue }
        $literal = @($command.CommandElements | Where-Object {
            $_ -is [Management.Automation.Language.CommandParameterAst] -and 'LiteralPath'.StartsWith($_.ParameterName, [StringComparison]::OrdinalIgnoreCase)
        })
        if ($literal.Count -eq 0 -and $Allowed -notcontains $command.Extent.Text) {
            $command.Extent.Text
        }
    }
}

# Made-up scripts: what is flagged and what is not.
Assert-Equal 'positional path' 'Test-Path $x' ((Get-PathCommandWithoutLiteralPath 'Test-Path $x') -join '; ')
Assert-Equal 'positional path after a switch' 'Remove-Item -Force $x' ((Get-PathCommandWithoutLiteralPath 'Remove-Item -Force $x') -join '; ')
Assert-Equal 'path from the pipeline' 'Copy-Item -Recurse -Destination $x' ((Get-PathCommandWithoutLiteralPath '$a | Copy-Item -Recurse -Destination $x') -join '; ')
Assert-Equal 'alias' 'gci $x' ((Get-PathCommandWithoutLiteralPath 'gci $x') -join '; ')
Assert-Equal '-Path' 'Set-Content -Path $x -Value 1' ((Get-PathCommandWithoutLiteralPath 'Set-Content -Path $x -Value 1') -join '; ')
Assert-Equal 'two commands, one flagged' 'Resolve-Path $x' ((Get-PathCommandWithoutLiteralPath "Test-Path -LiteralPath `$x`nResolve-Path `$x") -join '; ')
Assert-Equal '-LiteralPath' '' ((Get-PathCommandWithoutLiteralPath 'Test-Path -LiteralPath $x') -join '; ')
Assert-Equal '-LiteralPath after a switch' '' ((Get-PathCommandWithoutLiteralPath 'Remove-Item -Force -LiteralPath $x') -join '; ')
Assert-Equal '-Lit abbreviation' '' ((Get-PathCommandWithoutLiteralPath 'Test-Path -Lit $x') -join '; ')
Assert-Equal 'another command' '' ((Get-PathCommandWithoutLiteralPath 'Join-Path $x y; Get-Process $x') -join '; ')
Assert-Equal 'a command that is allowed' '' ((Get-PathCommandWithoutLiteralPath 'Get-ChildItem Cert:\CurrentUser\My' 'Get-ChildItem Cert:\CurrentUser\My') -join '; ')
Assert-Equal 'a comment that mentions one' '' ((Get-PathCommandWithoutLiteralPath '# Test-Path $x') -join '; ')

# The scripts: their paths come from the repository's. What is allowed is not a
# repository path: the certificate stores, and the pipeline that copies what
# Get-ChildItem -LiteralPath listed (the objects bind as literal paths).
$allowed = 'Get-ChildItem Cert:\CurrentUser\My, Cert:\LocalMachine\My -CodeSigningCert', 'Copy-Item -Recurse -Destination $stage'
foreach ($name in 'package.ps1', 'sign-release.ps1', 'capture-pages.ps1', 'test-package.ps1') {
    $script = Get-Content -LiteralPath (Join-Path $PSScriptRoot $name) -Raw
    Assert-Equal "$name names -LiteralPath for every path" '' ((Get-PathCommandWithoutLiteralPath $script $allowed) -join '; ')
}

Complete-Assertion 'literal-path'
