<#
.SYNOPSIS
    Checks that the scripts read the paths they are given as they are, with
    -LiteralPath, so that a checkout in a folder with brackets in its name
    works.

.DESCRIPTION
    -Path treats [ and ] as a wildcard set: in a folder named `syspilot [1]`,
    `Test-Path -Path .\syspilot [1]\x` looks for a folder named `syspilot 1`
    and says that the build is missing. The scripts build their paths from the
    repository's, from the user's temp folder or from what a caller passes, so
    each of their commands that takes a path has to name -LiteralPath. Every
    script in this folder is checked, so a new one is covered without being
    added to a list. The check reads the syntax tree of each script, and runs
    on made-up scripts first. Needs nothing else, so CI runs it, in PowerShell
    7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-literal-path.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'assert.ps1')

# The commands whose arguments are paths, with the aliases the scripts could use.
$pathCommands = 'Test-Path', 'Resolve-Path', 'Remove-Item', 'Get-ChildItem', 'Get-Content', 'Set-Content', 'Add-Content', 'Copy-Item', 'Move-Item',
    'Get-Item', 'Get-FileHash', 'Out-File', 'Push-Location', 'Set-Location', 'Set-AuthenticodeSignature',
    'ri', 'rm', 'del', 'gci', 'ls', 'dir', 'gc', 'sc', 'ac', 'cpi', 'copy', 'cp', 'mi', 'move', 'mv', 'gi', 'pushd', 'sl', 'cd'

# Start-Process reads the path of its redirect parameters as a pattern too, and
# has no literal form: a program is run with System.Diagnostics.Process
# instead (Invoke-BoundedProcess). `Start-Process` and its aliases.
$startCommands = 'Start-Process', 'start', 'saps'
$redirectParameters = 'RedirectStandardInput', 'RedirectStandardOutput', 'RedirectStandardError'

# Whether `$Name`, a parameter or a splatted key, is one of the redirect
# parameters or an abbreviation of one (the shortest that is unambiguous
# is `RedirectStandardI`, `...O` or `...E`).
function Test-RedirectName([string] $Name) {
    foreach ($full in $redirectParameters) {
        if ($Name.Length -ge 'RedirectStandardI'.Length -and $full.StartsWith($Name, [StringComparison]::OrdinalIgnoreCase)) { return $true }
    }
    $false
}

# The names of the parameters `$Command` passes, written out or as keys of the
# hashtables it splats: `Cmd @arguments` takes the keys of what the script puts
# in `$arguments`, as `$arguments = @{ Key = 1 }` or `$arguments.Key = 1`.
function Get-ParameterName($Tree, [Management.Automation.Language.CommandAst] $Command) {
    foreach ($element in $Command.CommandElements) {
        if ($element -is [Management.Automation.Language.CommandParameterAst]) {
            $element.ParameterName
        } elseif ($element -is [Management.Automation.Language.VariableExpressionAst] -and $element.Splatted) {
            $variable = $element.VariablePath.UserPath
            $assignments = $Tree.FindAll({ param($node) $node -is [Management.Automation.Language.AssignmentStatementAst] }, $true)
            foreach ($assignment in $assignments) {
                $target = $assignment.Left
                if ($target -is [Management.Automation.Language.VariableExpressionAst] -and $target.VariablePath.UserPath -eq $variable) {
                    $tables = $assignment.Right.FindAll({ param($node) $node -is [Management.Automation.Language.HashtableAst] }, $true)
                    foreach ($table in $tables) {
                        foreach ($pair in $table.KeyValuePairs) { $pair.Item1.Extent.Text.Trim('''"') }
                    }
                } elseif ($target -is [Management.Automation.Language.MemberExpressionAst] -and $target.Expression -is [Management.Automation.Language.VariableExpressionAst] -and
                    $target.Expression.VariablePath.UserPath -eq $variable -and $target.Member -is [Management.Automation.Language.StringConstantExpressionAst]) {
                    $target.Member.Value
                }
            }
        }
    }
}

# The text of each command in `$Script` that takes a path and doesn't name
# -LiteralPath, however the parameter is abbreviated or splatted, and of each
# Start-Process that redirects a stream to or from a file, apart from
# `$Allowed`, the exact text of commands that are fine as they are.
function Get-PathCommandWithoutLiteralPath([string] $Script, [string[]] $Allowed = @()) {
    $tree = [Management.Automation.Language.Parser]::ParseInput($Script, [ref] $null, [ref] $null)
    $commands = $tree.FindAll({ param($node) $node -is [Management.Automation.Language.CommandAst] }, $true)
    foreach ($command in $commands) {
        $name = $command.GetCommandName()
        if ($Allowed -contains $command.Extent.Text) { continue }
        $parameters = @(Get-ParameterName $tree $command)
        if ($pathCommands -contains $name) {
            $literal = @($parameters | Where-Object { 'LiteralPath'.StartsWith($_, [StringComparison]::OrdinalIgnoreCase) })
            if ($literal.Count -eq 0) { $command.Extent.Text }
        } elseif ($startCommands -contains $name) {
            if (@($parameters | Where-Object { Test-RedirectName $_ }).Count -gt 0) { $command.Extent.Text }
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
Assert-Equal 'Get-Item' 'Get-Item $x' ((Get-PathCommandWithoutLiteralPath 'Get-Item $x') -join '; ')
Assert-Equal 'Get-FileHash' 'Get-FileHash -Algorithm SHA256 $x' ((Get-PathCommandWithoutLiteralPath 'Get-FileHash -Algorithm SHA256 $x') -join '; ')
Assert-Equal 'Push-Location' 'Push-Location $x' ((Get-PathCommandWithoutLiteralPath 'Push-Location $x') -join '; ')
Assert-Equal 'Get-Item -LiteralPath' '' ((Get-PathCommandWithoutLiteralPath 'Get-Item -LiteralPath $x') -join '; ')
Assert-Equal '-Lit abbreviation' '' ((Get-PathCommandWithoutLiteralPath 'Test-Path -Lit $x') -join '; ')
Assert-Equal 'another command' '' ((Get-PathCommandWithoutLiteralPath 'Join-Path $x y; Get-Process $x') -join '; ')
Assert-Equal 'a command that is allowed' '' ((Get-PathCommandWithoutLiteralPath 'Get-ChildItem Cert:\CurrentUser\My' 'Get-ChildItem Cert:\CurrentUser\My') -join '; ')
Assert-Equal 'a comment that mentions one' '' ((Get-PathCommandWithoutLiteralPath '# Test-Path $x') -join '; ')
# Set-AuthenticodeSignature: -FilePath is a wildcard pattern, and a path with
# brackets came back signed by nothing.
Assert-Equal 'Set-AuthenticodeSignature -FilePath' 'Set-AuthenticodeSignature -FilePath $x -Certificate $c' ((Get-PathCommandWithoutLiteralPath 'Set-AuthenticodeSignature -FilePath $x -Certificate $c') -join '; ')
Assert-Equal 'Set-AuthenticodeSignature -LiteralPath' '' ((Get-PathCommandWithoutLiteralPath 'Set-AuthenticodeSignature -LiteralPath $x -Certificate $c') -join '; ')
# Splatted: the keys of the hashtable are the parameters.
Assert-Equal 'splat with FilePath' 'Set-AuthenticodeSignature @arguments' ((Get-PathCommandWithoutLiteralPath '$arguments = @{ FilePath = $x; Certificate = $c }; Set-AuthenticodeSignature @arguments') -join '; ')
Assert-Equal 'splat with LiteralPath' '' ((Get-PathCommandWithoutLiteralPath '$arguments = @{ LiteralPath = $x; Certificate = $c }; Set-AuthenticodeSignature @arguments') -join '; ')
Assert-Equal 'splat with a key added later' 'Set-AuthenticodeSignature @arguments' ((Get-PathCommandWithoutLiteralPath '$arguments = @{ Certificate = $c }; $arguments.FilePath = $x; Set-AuthenticodeSignature @arguments') -join '; ')
Assert-Equal 'splat with LiteralPath added later' '' ((Get-PathCommandWithoutLiteralPath '$arguments = @{ Certificate = $c }; $arguments.LiteralPath = $x; Set-AuthenticodeSignature @arguments') -join '; ')
Assert-Equal 'splat of another variable' 'Test-Path @other' ((Get-PathCommandWithoutLiteralPath '$arguments = @{ LiteralPath = $x }; Test-Path @other') -join '; ')
# Start-Process redirects: a pattern, with no literal form.
Assert-Equal 'Start-Process -RedirectStandardInput' 'Start-Process cmd -RedirectStandardInput $x' ((Get-PathCommandWithoutLiteralPath 'Start-Process cmd -RedirectStandardInput $x') -join '; ')
Assert-Equal 'Start-Process -RedirectStandardOutput' 'Start-Process cmd -RedirectStandardOutput $x' ((Get-PathCommandWithoutLiteralPath 'Start-Process cmd -RedirectStandardOutput $x') -join '; ')
Assert-Equal 'Start-Process -RedirectStandardError' 'saps cmd -RedirectStandardError $x' ((Get-PathCommandWithoutLiteralPath 'saps cmd -RedirectStandardError $x') -join '; ')
Assert-Equal 'Start-Process -RedirectStandardI abbreviation' 'Start-Process cmd -RedirectStandardI $x' ((Get-PathCommandWithoutLiteralPath 'Start-Process cmd -RedirectStandardI $x') -join '; ')
Assert-Equal 'Start-Process splat with a redirect key' 'Start-Process @start' ((Get-PathCommandWithoutLiteralPath '$start = @{ FilePath = $f }; $start.RedirectStandardOutput = $x; Start-Process @start') -join '; ')
Assert-Equal 'Start-Process splat with a redirect key in the table' 'Start-Process @start' ((Get-PathCommandWithoutLiteralPath '$start = @{ FilePath = $f; RedirectStandardInput = $x }; Start-Process @start') -join '; ')
Assert-Equal 'Start-Process without a redirect' '' ((Get-PathCommandWithoutLiteralPath 'Start-Process cmd -NoNewWindow -Wait -PassThru -ArgumentList a, b') -join '; ')
Assert-Equal 'Start-Process splat without a redirect' '' ((Get-PathCommandWithoutLiteralPath '$start = @{ FilePath = $f; PassThru = $true }; Start-Process @start') -join '; ')

# The scripts: their paths come from the repository's. What is allowed is not a
# repository path: the certificate stores, and the pipeline that copies what
# Get-ChildItem -LiteralPath listed (the objects bind as literal paths).
$allowed = 'Get-ChildItem Cert:\CurrentUser\My, Cert:\LocalMachine\My -CodeSigningCert', 'Copy-Item -Recurse -Destination $stage'
$names = @(Get-ChildItem -LiteralPath $PSScriptRoot -Filter '*.ps1' | ForEach-Object Name | Sort-Object)
# A folder read as empty would check nothing and pass.
Assert-Equal 'scripts found' $true ($names -contains 'package.ps1' -and $names -contains 'test-package.ps1')
foreach ($name in $names) {
    $script = Get-Content -LiteralPath (Join-Path $PSScriptRoot $name) -Raw
    Assert-Equal "$name names -LiteralPath for every path" '' ((Get-PathCommandWithoutLiteralPath $script $allowed) -join '; ')
}

Complete-Assertion 'literal-path'
