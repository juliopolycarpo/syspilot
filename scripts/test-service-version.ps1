<#
.SYNOPSIS
    Checks that service-version.ps1 returns the version a service executable
    reports and refuses an executable that fails or prints anything else.

.DESCRIPTION
    The executables are small batch files that print what a real one would, or
    something else, and exit with a code of their choice. Needs no build, so
    CI runs it in PowerShell 7 and in Windows PowerShell 5.1.

.EXAMPLE
    ./scripts/test-service-version.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'service-version.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

# Writes a batch file named `$Name` that runs `$Body` and returns its path:
# a stand-in for syspilot-svc.exe.
function New-FakeService([string] $Folder, [string] $Name, [string[]] $Body) {
    $path = Join-Path $Folder "$Name.cmd"
    Set-Content -LiteralPath $path -Value (@('@echo off') + $Body) -Encoding ascii
    $path
}

# The message of what `$Action` throws, or 'nothing thrown'.
function Get-ThrownMessage([scriptblock] $Action) {
    try { & $Action } catch { return $_.Exception.Message }
    'nothing thrown'
}

$root = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-service-version-$PID"
try {
    New-Item -ItemType Directory -Force $root | Out-Null

    $good = New-FakeService $root 'good' @('echo SysPilot service 0.4.12')
    Assert-Equal 'version of a service' '0.4.12' (Get-ServiceVersion $good)

    $big = New-FakeService $root 'big' @('echo SysPilot service 10.20.130')
    Assert-Equal 'version with several digits' '10.20.130' (Get-ServiceVersion $big)

    # Each of these is the call that failed or printed what is no version.
    $cases = @(
        @{ Name = 'fails'; Body = @('echo error: the pipe is busy>&2', 'exit /b 3'); Received = 'exit code 3, error: the pipe is busy' },
        @{ Name = 'fails after printing a version'; Body = @('echo SysPilot service 0.4.12', 'exit /b 1'); Received = 'exit code 1, SysPilot service 0.4.12' },
        @{ Name = 'prints nothing'; Body = @('exit /b 0'); Received = 'nothing' },
        @{ Name = 'prints two parts'; Body = @('echo SysPilot service 0.4'); Received = 'SysPilot service 0.4' },
        @{ Name = 'prints four parts'; Body = @('echo SysPilot service 0.4.12.1'); Received = 'SysPilot service 0.4.12.1' },
        @{ Name = 'prints a prerelease'; Body = @('echo SysPilot service 0.4.12-rc.1'); Received = 'SysPilot service 0.4.12-rc.1' },
        @{ Name = 'prints words'; Body = @('echo error: unknown option --version'); Received = 'error: unknown option --version' }
    )
    foreach ($case in $cases) {
        $fake = New-FakeService $root ($case.Name -replace ' ', '-') $case.Body
        $thrown = Get-ThrownMessage { Get-ServiceVersion $fake }
        Assert-Equal "service that $($case.Name)" "(version): expected X.Y.Z from syspilot-svc --version | received: $($case.Received)" $thrown
    }
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}

Complete-Assertion 'service-version'
