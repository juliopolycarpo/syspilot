<#
.SYNOPSIS
    Checks that window-finder.ps1 picks the SysPilot window and nothing else.

.DESCRIPTION
    Opens real windows in this process, among them a small untitled one like
    the UAC overlay an elevated WinUI process owns, and fails if
    Wait-SysPilotWindow returns anything but the visible "SysPilot - ..." one.
    It also captures that window to an absolute and a relative path, and
    checks that drive-app.ps1 refuses a call with no control to act on.
    Needs an interactive desktop, so CI does not run it.

.EXAMPLE
    ./scripts/test-window-finder.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
. (Join-Path $PSScriptRoot 'window-finder.ps1')
. (Join-Path $PSScriptRoot 'assert.ps1')

function New-TestWindow([string] $Title, [bool] $Visible) {
    $form = New-Object System.Windows.Forms.Form
    $form.Text = $Title
    $form.Size = New-Object System.Drawing.Size(50, 50)
    $form.ShowInTaskbar = $false
    # Creating the handle without Show() keeps the window invisible.
    if ($Visible) { $form.Show() } else { [void]$form.Handle }
    $form
}

# Captures this process's SysPilot window to `$PathArgument` and checks that
# `$Expected`, the full path it must end up at, holds a PNG with content.
function Test-Capture([string] $Case, [string] $PathArgument, [string] $Expected) {
    try {
        & (Join-Path $PSScriptRoot 'capture-window.ps1') -ProcessId $PID -Path $PathArgument | Out-Null
    } catch {
        Add-AssertionFailure "($Case): expected a capture of process $PID | received: $($_.Exception.Message)"
        return
    }
    $png = if (Test-Path -LiteralPath $Expected) { [IO.File]::ReadAllBytes($Expected) } else { [byte[]] @() }
    # The eight bytes every PNG starts with.
    $header = ($png | Select-Object -First 8 | ForEach-Object { $_.ToString('x2') }) -join ''
    Assert-Equal "${Case}: PNG header of $Expected" '89504e470d0a1a0a' $header
    Assert-Equal "${Case}: content past the header" $true ($png.Length -gt 8)
}

# The message drive-app.ps1 fails with for `$ProcessId` and `$Arguments`
# (parameters by name), "no error" when it does not fail.
function Get-DriveAppError([int] $ProcessId, [hashtable] $Arguments) {
    try {
        & (Join-Path $PSScriptRoot 'drive-app.ps1') -ProcessId $ProcessId @Arguments | Out-Null
    } catch {
        return $_.Exception.Message
    }
    'no error'
}

$forms = @()
$shots = $null
try {
    # 1. Title filter, without windows.
    Assert-Equal 'title: "SysPilot - Home"' $true ([SysPilot.WindowFinder]::IsMainWindowTitle('SysPilot - Home'))
    Assert-Equal 'title: empty' $false ([SysPilot.WindowFinder]::IsMainWindowTitle(''))
    Assert-Equal 'title: null' $false ([SysPilot.WindowFinder]::IsMainWindowTitle($null))
    Assert-Equal 'title: other prefix' $false ([SysPilot.WindowFinder]::IsMainWindowTitle('Not SysPilot'))
    Assert-Equal 'title: lower case' $false ([SysPilot.WindowFinder]::IsMainWindowTitle('syspilot'))

    # 2. Only decoys: no window, and the wait names the process and the timeout.
    $forms += New-TestWindow '' $true
    $forms += New-TestWindow 'SysPilot - hidden' $false
    $forms += New-TestWindow 'Other' $true
    Assert-Equal 'only decoys' ([IntPtr]::Zero) ([SysPilot.WindowFinder]::FindMainWindow([uint32]$PID))
    try {
        Wait-SysPilotWindow -ProcessId $PID -TimeoutSeconds 1 | Out-Null
        Add-AssertionFailure "(timeout): expected an error naming process $PID | received: a window"
    } catch {
        Assert-Equal '(timeout) message' $true ($_.Exception.Message -like "(window): expected process $PID to show*within 1 seconds*")
    }

    # 3. The real one among the decoys.
    $main = New-TestWindow 'SysPilot - Home' $true
    $forms += $main
    Assert-Equal 'real window' $main.Handle ([SysPilot.WindowFinder]::FindMainWindow([uint32]$PID))
    Assert-Equal 'wait returns it' $main.Handle (Wait-SysPilotWindow -ProcessId $PID -TimeoutSeconds 1)

    # 4. A process that owns no windows (the idle process, id 0) finds nothing.
    Assert-Equal 'other process' ([IntPtr]::Zero) ([SysPilot.WindowFinder]::FindMainWindow([uint32]0))

    # 5. A process that has ended: the wait says so at once, not at the timeout.
    $ended = Start-Process (Join-Path $env:SystemRoot 'System32\cmd.exe') -ArgumentList '/c', 'exit' -WindowStyle Hidden -PassThru
    $ended.WaitForExit()
    $started = Get-Date
    try {
        Wait-SysPilotWindow -ProcessId $ended.Id -TimeoutSeconds 20 | Out-Null
        Add-AssertionFailure "(ended process): expected an error naming process $($ended.Id) | received: a window"
    } catch {
        Assert-Equal '(ended process) message' "(window): expected process $($ended.Id) to show a SysPilot window | received: it ended" $_.Exception.Message
    }
    Assert-Equal '(ended process) waited under 5 s' $true (((Get-Date) - $started).TotalSeconds -lt 5)

    # 5b. DescribeWindows lists every window of the process, of any class
    # and visible or not, which the finder above skips.
    $described = @([SysPilot.WindowFinder]::DescribeWindows([uint32]$PID))
    Assert-Equal 'describe: hidden SysPilot window' 1 @($described | Where-Object { $_ -like "*visible=False title='SysPilot - hidden'" }).Count
    Assert-Equal 'describe: visible SysPilot window' 1 @($described | Where-Object { $_ -like "*visible=True title='SysPilot - Home'" }).Count
    Assert-Equal 'describe: untitled window' 1 @($described | Where-Object { $_ -like "*visible=True title=''" -and $_ -like '0x* class=WindowsForms*' }).Count
    Assert-Equal 'describe: every line has a handle and a class' 0 @($described | Where-Object { $_ -notmatch '^0x[0-9a-f]+ class=.+ visible=(True|False) title=' }).Count
    Assert-Equal 'describe: a process with no windows' 0 @([SysPilot.WindowFinder]::DescribeWindows([uint32]0)).Count

    # 6. capture-window.ps1 saves the window to an absolute -Path and to a
    # relative one (#71: an absolute one was joined to the current folder).
    $shots = Join-Path ([IO.Path]::GetTempPath()) "SysPilot-Test-window-finder-$PID"
    New-Item -ItemType Directory -Force $shots | Out-Null
    Test-Capture 'capture to an absolute path' (Join-Path $shots 'absolute\shot.png') (Join-Path $shots 'absolute\shot.png')
    Push-Location -LiteralPath $shots
    try {
        Test-Capture 'capture to a relative path' 'relative\shot.png' (Join-Path $shots 'relative\shot.png')
    } finally {
        Pop-Location
    }

    # 7. drive-app.ps1 without a name, -List or -Unnamed refuses at once. It
    # used to look for controls whose name is empty and act on the first one.
    # The process is the ended one of case 5: a call that got past the check
    # would fail at the window, with another message.
    $namelessMessage = '(arguments): expected -Name with the accessible name of a control, or -List, or -Unnamed | received: no name'
    Assert-Equal 'drive-app without -Name' $namelessMessage (Get-DriveAppError $ended.Id @{})
    Assert-Equal 'drive-app with an empty -Name' $namelessMessage (Get-DriveAppError $ended.Id @{ Name = '' })
} finally {
    foreach ($form in $forms) { $form.Dispose() }
    if ($shots) { Remove-Item -LiteralPath $shots -Recurse -Force -ErrorAction SilentlyContinue }
}

Complete-Assertion 'window-finder'
