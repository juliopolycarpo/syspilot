<#
.SYNOPSIS
    Installs, updates and removes the installer on this machine, as a test
    instance, and fails if anything is wrong or left behind.

.DESCRIPTION
    Builds two packages of the instance SysPilot-Test.msi from the existing
    release build (the built version and one above it) and goes through what
    a user's machine goes through:

      1. installing over what the 0.1 script installer left;
      2. updating while the app is open, keeping the profile;
      3. removing, which must restore the settings and leave no service,
         file, data, shortcut, preferences or Installed apps entry.

    The test instance has its own folder, service and upgrade code, so an
    installed SysPilot is not touched. The only setting it enforces is a
    scratch registry value under HKLM\Software\SysPilot-Test. Needs an
    elevated PowerShell and a release build (`cargo build --release`).

.EXAMPLE
    ./scripts/test-package.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'assert.ps1')
. (Join-Path $PSScriptRoot 'leftovers.ps1')
. (Join-Path $PSScriptRoot 'window-finder.ps1')
. (Join-Path $PSScriptRoot 'bounded-process.ps1')
. (Join-Path $PSScriptRoot 'app-diagnostics.ps1')
. (Join-Path $PSScriptRoot 'service-version.ps1')
. (Join-Path $PSScriptRoot 'package-output.ps1')
$repository = Split-Path -Parent $PSScriptRoot
$instance = 'SysPilot-Test.msi'
$folder = Join-Path $env:ProgramFiles $instance
$data = Join-Path $env:ProgramData $instance
$preferences = Join-Path $env:LOCALAPPDATA $instance
$shortcut = Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs\$instance.lnk"
$service = Join-Path $folder 'syspilot-svc.exe'
$scriptEntry = "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$instance"
$scratch = 'HKLM:\SOFTWARE\SysPilot-Test\Msi'
$logs = Join-Path $repository 'target\package-test'
# How long one msiexec run may take. Each takes seconds; one past this has
# hung, and failing then keeps the logs that say where (#136). A hang, its
# clean-up removals and the rest of the clean-up fit in the CI step's 15
# minutes, so the failure reaches the log.
$installerSeconds = 180
$cleanupSeconds = 120
# How long one `apply` or `export` of the installed service program may take.
# Each is one request to the installed service; one past this is
# waiting on it.
$serviceSeconds = 60
# Set when an msiexec run didn't end normally, so the clean-up first ends
# what the stuck installation may be waiting on.
$hung = $false

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$administrator = [Security.Principal.WindowsBuiltInRole]::Administrator
if (-not ([Security.Principal.WindowsPrincipal] $identity).IsInRole($administrator)) {
    throw '(test environment): expected an elevated PowerShell (the test installs a service) | received: a standard user'
}

# Fails the test unless `$received` is `$expected`. `$detail` is a script block
# that is run only on a failure, and what it returns is added to the message:
# for the things that are expensive or only worth saying when they went wrong.
function Assert-Same([string] $what, $expected, $received, [scriptblock] $detail = $null, [switch] $IgnoreCase) {
    # The comparison is assert.ps1's: it checks the types, compares text with
    # its case unless `$IgnoreCase` is given, and refuses a list.
    $failure = Get-EqualityFailure $what $expected $received -IgnoreCase:$IgnoreCase
    if ($failure) {
        $more = if ($detail) { " ($(& $detail))" } else { '' }
        throw "$failure$more"
    }
    "ok  $what"
}

# How long the app may take to show its window. The first start opens in
# under a second on the runners; the one after the update, which rewrote
# every library, takes up to 6 s, and once took over 40 s with its main
# thread waiting for Windows to read a page of a just-installed Windows App
# SDK library, with 0.08 s of processor time (#251). The wait ends as soon as
# the window shows, so a longer limit costs nothing on a start that goes well.
$appOpenSeconds = 120

# A start slower than this is reported as a CI warning, so a slow tail stays
# visible without failing the run.
$appOpenWarnSeconds = 10

# Waits until the app started as `$process` shows its window, which is when
# it holds its files open, and says how long that took. An app that ends
# first or shows no window fails the test here, not at the removal that
# then finds it still running. The message says what the app was doing, and
# a minidump goes to the logs.
function Wait-AppOpen([Diagnostics.Process] $process) {
    # Read once now: without an open handle, Windows PowerShell can report
    # no exit code for a process that has already ended.
    $null = $process.Handle
    $started = Get-Date
    $deadline = $started.AddSeconds($appOpenSeconds)
    while (-not $process.HasExited -and (Get-Date) -lt $deadline) {
        if ([SysPilot.WindowFinder]::FindMainWindow([uint32] $process.Id) -ne [IntPtr]::Zero) {
            $took = ((Get-Date) - $started).TotalSeconds
            if ($took -gt $appOpenWarnSeconds) {
                Write-Host ('::warning title=Slow app start::The app showed its window after {0:N1} s (#251).' -f $took)
            }
            # The modules of a start that went well, for a later one that
            # shows no window to be compared with (#251).
            return 'ok  app open after {0:N1} s ({1})' -f $took, (Get-AppModuleSummary $process.Id)
        }
        Start-Sleep -Milliseconds 100
    }
    $what = if ($process.HasExited) { "it ended with exit code $($process.ExitCode)" } else { "no window in $appOpenSeconds s" }
    $diagnostic = Get-AppWindowDiagnostic -Process $process -Instance $instance -DumpFolder $logs
    throw "(app window): expected a visible SysPilot window within $appOpenSeconds s | received: $what; $($diagnostic -join '; ')"
}

# Runs Windows Installer without a window and fails unless it exits with
# `$expectedCode`: 0, or the code of a refusal the test provokes. One that
# doesn't end in time marks the run as hung, for the clean-up.
function Invoke-Installer([string] $step, [string[]] $arguments, [int] $expectedCode = 0) {
    $log = Join-Path $logs "$step.log"
    $all = $arguments + @('/qn', '/norestart', '/l*v', "`"$log`"")
    try {
        $code = Invoke-BoundedProcess -What "$step, see $log" -FilePath msiexec.exe -Arguments $all -Seconds $installerSeconds
    } catch {
        $script:hung = $true
        throw
    }
    if ($code -ne $expectedCode) {
        throw "($step): expected msiexec to exit with $expectedCode | received: $code, see $log"
    }
    "ok  $step"
}

# Runs a command of the installed test instance's service program, such as
# `apply <file>`, and returns the lines it printed. A failure names the exit
# code and what was printed, so it is not found as an unrelated error later.
# One that runs past `$serviceSeconds` fails naming the command and the limit,
# and marks the run as hung, for the clean-up: the command talks to the
# installed service, which may be what is stuck.
function Invoke-Service([string] $verb, [string[]] $arguments = @()) {
    # Quoted for Start-Process, which joins the arguments with spaces.
    $all = @('--instance', $instance, $verb) + @($arguments | ForEach-Object { "`"$_`"" })
    $lines = @()
    try {
        $code = Invoke-BoundedProcess -What "service $verb" -FilePath $service -Arguments $all -Seconds $serviceSeconds -Output ([ref] $lines)
    } catch {
        $script:hung = $true
        throw
    }
    if ($code -ne 0) {
        throw "($verb): expected exit code 0 | received: $code, $($lines -join ' ')"
    }
    $lines
}

# Builds a package of the test instance and returns its path.
function New-TestPackage([string] $version) {
    $arguments = @{ SkipBuild = $true; Instance = $instance }
    if ($version) {
        $arguments.PackageVersion = $version
    }
    $output = & (Join-Path $PSScriptRoot 'package.ps1') @arguments
    $package = Get-PackagePath $output
    if (-not $package -or -not (Test-Path -LiteralPath $package)) {
        throw "(package): expected package.ps1 to name the package it built | received: $($output -join '; ')"
    }
    $package
}

# The sentence `$package` refuses an older version with, for a user whose
# regional format has the language `$language` (an LCID). Windows Installer
# opens the package without looking at what is installed (the 1), and runs the
# actions that pick the sentence as `$sequence` would: InstallUISequence with a
# window, InstallExecuteSequence without one.
function Get-DowngradeRefusal([string] $package, [int] $language, [string] $sequence) {
    $call = { param($on, $name, $kind, $with) $on.GetType().InvokeMember($name, $kind, $null, $on, $with) }
    $installer = New-Object -ComObject WindowsInstaller.Installer
    $installer.UILevel = 2
    $session = & $call $installer 'OpenPackage' 'InvokeMethod' @($package, 1)
    $view = $null
    try {
        & $call $session 'Property' 'SetProperty' @('UserLanguageID', "$language") | Out-Null
        $database = & $call $session 'Database' 'GetProperty' @()
        $view = & $call $database 'OpenView' 'InvokeMethod' @(
            "SELECT ``Action``, ``Condition`` FROM ``$sequence`` WHERE ``Sequence`` < 100 AND ``Sequence`` > 0 ORDER BY ``Sequence``")
        & $call $view 'Execute' 'InvokeMethod' @() | Out-Null
        while ($record = & $call $view 'Fetch' 'InvokeMethod' @()) {
            $action = & $call $record 'StringData' 'GetProperty' @(1)
            $condition = & $call $record 'StringData' 'GetProperty' @(2)
            # 0 is a condition that is false; 1 is true, and 2 is none.
            if ($action -like 'DowngradeRefusal*' -and (& $call $session 'EvaluateCondition' 'InvokeMethod' @($condition)) -ne 0) {
                & $call $session 'DoAction' 'InvokeMethod' @($action) | Out-Null
            }
        }
        & $call $session 'Property' 'GetProperty' @('DOWNGRADEREFUSAL')
    } finally {
        foreach ($object in $view, $database, $session, $installer) {
            if ($object) { [Runtime.InteropServices.Marshal]::ReleaseComObject($object) | Out-Null }
        }
    }
}

# The entries of the test instance in Installed apps.
function Get-InstalledEntries {
    $roots = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*'
    @(Get-ItemProperty $roots -ErrorAction SilentlyContinue | Where-Object DisplayName -eq $instance)
}

# The processes that run from the installed folder, whatever their name.
function Get-InstalledProcesses {
    @(Get-Process | Where-Object { $_.Path -and $_.Path.StartsWith("$folder\", [StringComparison]::OrdinalIgnoreCase) })
}

# The names of the files in a modules folder, sorted; none when it is absent.
function Get-ModuleName([string] $Folder) {
    if (Test-Path -LiteralPath $Folder) {
        @(Get-ChildItem -LiteralPath $Folder -File -Force | ForEach-Object Name | Sort-Object)
    }
}

New-Item -ItemType Directory -Force $logs | Out-Null
$built = Get-ServiceVersion (Join-Path $repository 'target\x86_64-pc-windows-msvc\release\syspilot-svc.exe')
$parts = $built.Split('.')
$newer = '{0}.{1}.{2}' -f $parts[0], $parts[1], ([int] $parts[2] + 1)
$first = New-TestPackage ''
$second = New-TestPackage $newer
# What the first package was given to install from the fetched modules. A
# package without them would pass every check below and leave the copying,
# the installer's harvest and their removal to the release workflow.
$stagedModules = @(Get-ModuleName (Join-Path $repository "dist\$instance-$built-x64\pawnio-modules"))
if ($stagedModules.Count -eq 0) {
    throw '(pawnio-modules): expected the fetched modules in the package | received: none. Run cargo xtask fetch-modules first'
}
$app = $null
$passed = $false

try {
    # What the package says to a user of each language when a newer version is
    # there. The accents are spelled as codes: Windows PowerShell 5.1 reads
    # this file in the PC's code page.
    $portuguese = "Uma vers$([char] 0xE3)o mais recente do $instance j$([char] 0xE1) est$([char] 0xE1) instalada."
    $spanish = "Ya hay instalada una versi$([char] 0xF3)n m$([char] 0xE1)s reciente de $instance."
    $french = "Une version plus r$([char] 0xE9)cente de $instance est d$([char] 0xE9)j$([char] 0xE0) install$([char] 0xE9)e."
    $english = "A newer version of $instance is already installed."
    foreach ($case in @(
            @(1033, $english), @(1046, $portuguese), @(2070, $portuguese), @(1031, $english),
            @(1034, $spanish), @(3082, $spanish), @(2058, $spanish),
            @(1036, $french), @(3084, $french))) {
        foreach ($sequence in 'InstallUISequence', 'InstallExecuteSequence') {
            Assert-Same "refusal of an older package for language $($case[0]) in $sequence" $case[1] (Get-DowngradeRefusal $first $case[0] $sequence)
        }
    }

    # 1. What the script installer of 0.1 left: its two scripts, its own
    # Installed apps entry, and files Windows Installer has no record of.
    New-Item -ItemType Directory -Force $folder | Out-Null
    Set-Content -LiteralPath (Join-Path $folder 'install.ps1') -Value '# left by the script installer'
    Set-Content -LiteralPath (Join-Path $folder 'uninstall.ps1') -Value '# left by the script installer'
    Set-Content -LiteralPath (Join-Path $folder 'README.md') -Value 'an older text'
    New-Item -ItemType Directory -Force (Join-Path $folder 'en-us'), (Join-Path $folder 'left-by-0.1') | Out-Null
    Set-Content -LiteralPath (Join-Path $folder 'left-by-0.1\a-file.txt') -Value 'a file no package knows'
    New-Item -Force $scriptEntry | Out-Null
    Set-ItemProperty $scriptEntry -Name DisplayName -Value $instance

    Invoke-Installer 'install' @('/i', "`"$first`"")
    Assert-Same 'service after install' 'Running' ([string](Get-Service $instance).Status)
    Assert-Same 'service start type' 'Automatic' ([string](Get-Service $instance).StartType)
    Assert-Same 'start menu shortcut' $true (Test-Path -LiteralPath $shortcut)
    Assert-Same 'script installer removed' $false (Test-Path -LiteralPath (Join-Path $folder 'install.ps1'))
    Assert-Same 'script uninstaller removed' $false (Test-Path -LiteralPath (Join-Path $folder 'uninstall.ps1'))
    $staged = Join-Path $repository "dist\$instance-$built-x64\README.md"
    Assert-Same 'older file replaced' (Get-FileHash -LiteralPath $staged).Hash (Get-FileHash -LiteralPath (Join-Path $folder 'README.md')).Hash
    # File names: Windows treats two spellings of one as the same file.
    Assert-Same 'PawnIO modules installed' ($stagedModules -join ', ') ((Get-ModuleName (Join-Path $folder 'pawnio-modules')) -join ', ') -IgnoreCase
    # @(): PowerShell hands a single result back as the item, not as a list.
    $entries = @(Get-InstalledEntries)
    Assert-Same 'entries in Installed apps' 1 $entries.Count
    Assert-Same 'installed version' $built $entries[0].DisplayVersion
    # A path: the installer may spell Program Files in another case than the
    # environment variable does.
    Assert-Same 'installed location' "$folder\" $entries[0].InstallLocation -IgnoreCase

    # 2. An update, with a profile to keep and the app open.
    $profile = Join-Path $logs 'profile.toml'
    # Written without a byte order mark, which Windows PowerShell 5.1's
    # `-Encoding utf8` adds: the test is of the installer, not of how the
    # profile reader treats a marked file.
    $profileText = @'
schema = 1
updates = "automatic"

[[custom]]
id = "custom.package-test"
title = "Package test value"
action = { registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test\Msi', name = "Kept", data = { dword = 1 } } }
'@
    [IO.File]::WriteAllText($profile, $profileText, [Text.UTF8Encoding]::new($false))
    Invoke-Service 'apply' $profile | Out-Null
    Assert-Same 'setting applied' 1 (Get-ItemProperty $scratch).Kept
    New-Item -ItemType Directory -Force $preferences | Out-Null
    Set-Content -LiteralPath (Join-Path $preferences 'app.toml') -Value 'level = "advanced"'
    $app = Start-Process (Join-Path $folder 'syspilot.exe') -ArgumentList '--instance', $instance -PassThru
    Wait-AppOpen $app

    Invoke-Installer 'update' @('/i', "`"$second`"")
    Assert-Same 'app closed by the update' $true $app.HasExited
    Assert-Same 'service after update' 'Running' ([string](Get-Service $instance).Status)
    $entries = @(Get-InstalledEntries)
    Assert-Same 'entries in Installed apps after update' 1 $entries.Count
    Assert-Same 'updated version' $newer $entries[0].DisplayVersion
    $kept = (Invoke-Service 'export') -join "`n"
    Assert-Same 'update mode kept' $true ($kept -match 'updates = "automatic"')
    Assert-Same 'custom action kept' $true ($kept -match 'custom\.package-test')
    Assert-Same 'setting still applied' 1 (Get-ItemProperty $scratch).Kept
    # 1603: a fatal error, which is how the package refuses to replace a
    # newer one.
    Invoke-Installer 'older-package' @('/i', "`"$first`"") 1603
    # Whichever language this PC has, the refusal is one of the sentences and
    # not the name of the property that holds it. The log also records the
    # property being set, so only the message itself counts.
    $refusals = $english, $portuguese, $spanish, $french | ForEach-Object { "Product: $instance -- $_" }
    $said = Select-String -LiteralPath (Join-Path $logs 'older-package.log') -SimpleMatch $refusals -Quiet
    Assert-Same 'older package refused with its sentence' $true ([bool] $said)

    # 3. Removal, again with the app open.
    $app = Start-Process (Join-Path $folder 'syspilot.exe') -ArgumentList '--instance', $instance -PassThru
    Wait-AppOpen $app
    $removalStarted = Get-Date
    Invoke-Installer 'remove' @('/x', "`"$second`"")
    Assert-Same 'app closed by the removal' $true $app.HasExited
    Assert-Same 'service left' $false ([bool](Get-Service $instance -ErrorAction SilentlyContinue))
    Assert-Same 'service registration left' $false (Test-Path -LiteralPath "HKLM:\SYSTEM\CurrentControlSet\Services\$instance")
    Assert-Same 'event log source left' $false (Test-Path -LiteralPath "HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\$instance")
    Assert-Same 'processes left' 0 @(Get-InstalledProcesses).Count
    Assert-Same 'files left in the install folder' '' ((Get-LeftoverName $folder) -join ', ')
    # An empty folder that stays is Windows Installer failing to remove it: it
    # does not try again, so waiting here would not help. What the message
    # adds is what the installer logged about the folder, and the processes
    # that started since the removal began, to name what held it.
    Assert-Same 'install folder left' $false (Test-Path -LiteralPath $folder) {
        $recent = Get-Process | Where-Object {
            try { $_.StartTime -ge $removalStarted } catch { $false }
        } | ForEach-Object { "$($_.Name) ($($_.Id))" }
        $finding = Get-InstallerFolderFinding (Join-Path $logs 'remove.log')
        "installer log: $($finding -join '; '); entries in the folder: $((Get-LeftoverName $folder) -join ', '); started since the removal began: $($recent -join ', ')"
    }
    Assert-Same 'data folder left' $false (Test-Path -LiteralPath $data)
    Assert-Same 'start menu shortcut left' $false (Test-Path -LiteralPath $shortcut)
    Assert-Same 'user preferences left' $false (Test-Path -LiteralPath $preferences)
    Assert-Same 'entries left in Installed apps' 0 @(Get-InstalledEntries).Count
    Assert-Same 'setting restored' $false (Test-Path -LiteralPath $scratch)
    'The package installs, updates and removes cleanly.'
    $passed = $true
} finally {
    # Whatever a failed step left: remove it without hiding the failure.
    # After a pass the removal step has already done all of this.
    if (-not $passed) {
        if ($app -and -not $app.HasExited) {
            Stop-Process -Id $app.Id -Force -ErrorAction SilentlyContinue
        }
        if ($hung) {
            # Windows Installer goes on in its own service after its client
            # is stopped, and a custom action stuck on the service or the
            # app holds it, and every removal behind it.
            Get-InstalledProcesses | Stop-Process -Force -ErrorAction SilentlyContinue
        }
        foreach ($package in $second, $first) {
            # A failure here must not hide the one that brought us here.
            try {
                $code = Invoke-BoundedProcess -What "clean-up removal of $package" -FilePath msiexec.exe -Arguments '/x', "`"$package`"", '/qn', '/norestart' -Seconds $cleanupSeconds
                # 1605: that package isn't installed, which is fine here.
                if ($code -ne 0 -and $code -ne 1605) {
                    Write-Warning "The clean-up removal of $package ended with $code."
                }
            } catch {
                Write-Warning $_.Exception.Message
            }
        }
        # A service the packages could not remove, such as one a failed
        # install registered before it rolled back. Its stop is bounded: a
        # service stuck stopping may be the failure, and an unbounded wait
        # here would hide it behind the job's timeout.
        $leftService = Get-Service $instance -ErrorAction SilentlyContinue
        if ($leftService) {
            sc.exe stop $instance | Out-Null
            try {
                $leftService.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
            } catch {
                Write-Warning "The $instance service did not stop in 30 s; ending its processes."
            }
            sc.exe delete $instance | Out-Null
        }
        # What still runs from the install folder (service, sensors, tuner)
        # would keep the folder from being removed.
        Get-InstalledProcesses | Stop-Process -Force -ErrorAction SilentlyContinue
        $eventSource = "HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\$instance"
        Remove-Item -Recurse -Force -LiteralPath $folder, $data, $shortcut, $preferences, $scriptEntry, $scratch, $eventSource -ErrorAction SilentlyContinue
    }
}
