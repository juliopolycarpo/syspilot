# Temporary, for the verify/pr-330-ui branch only. Opens each of the app's
# dialogs in --demo through UI Automation and reports which element has the
# keyboard focus, and what the "no accessible name" check prints with it open.
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $App,
    [Parameter(Mandatory)] [string] $Report,
    [int] $SettleSeconds = 8
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -Namespace SysPilot -Name VerifyDialogNative -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr window);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
'@
. (Join-Path $PSScriptRoot 'window-finder.ps1')
$App = (Resolve-Path $App).Path
$drive = Join-Path $PSScriptRoot 'drive-app.ps1'
$automation = [System.Windows.Automation.AutomationElement]
$descendants = [System.Windows.Automation.TreeScope]::Descendants
function Write-Report([string] $line) { Add-Content -Path $Report -Value $line; $line }

# Name of an element, with its control type.
function Format-Element($element) {
    if (-not $element) { return '(none)' }
    $c = $element.Current
    '{0} "{1}" (id "{2}")' -f $c.ControlType.ProgrammaticName.Replace('ControlType.', ''), $c.Name, $c.AutomationId
}

function Get-FocusReport([int] $AppProcessId, $root) {
    $focused = $automation::FocusedElement
    $inApp = $focused -and $focused.Current.ProcessId -eq $AppProcessId
    $flagged = $root.FindAll($descendants, (New-Object System.Windows.Automation.PropertyCondition($automation::HasKeyboardFocusProperty, $true))) |
        ForEach-Object { Format-Element $_ }
    $cancel = $root.FindAll($descendants, (New-Object System.Windows.Automation.PropertyCondition($automation::NameProperty, 'Cancel'))).Count
    [pscustomobject]@{
        Focused = $(if ($inApp) { Format-Element $focused } else { '(focus is outside the app: ' + (Format-Element $focused) + ')' })
        HasKeyboardFocus = ($flagged -join '; ')
        CancelButtons = $cancel
        ForegroundIsApp = ([SysPilot.VerifyDialogNative]::GetForegroundWindow() -eq (Wait-SysPilotWindow -ProcessId $AppProcessId))
    }
}

$cases = @(
    @{ Dialog = 'RemovePlan (deletes)'; Page = 'power'; Level = 'advanced'; Scenario = 'healthy'; Name = 'Remove High performance'; Action = 'Invoke' },
    @{ Dialog = 'RemoveCustom (deletes)'; Page = 'custom-actions'; Level = 'advanced'; Scenario = 'healthy'; Name = 'Remove'; Action = 'Invoke' },
    @{ Dialog = 'ClearHistory (deletes)'; Page = 'history'; Level = 'advanced'; Scenario = 'healthy'; Name = 'Clear history'; Action = 'Invoke' },
    @{ Dialog = 'Weakens'; Page = 'security'; Level = 'advanced'; Scenario = 'healthy'; Name = 'Turn off Spectre variant 2 and Meltdown mitigations'; Action = 'Toggle' },
    @{ Dialog = 'AdvancedLevel'; Page = 'settings'; Level = 'simple'; Scenario = 'healthy'; Name = 'Show advanced settings'; Action = 'Toggle' },
    @{ Dialog = 'Tuning'; Page = 'tuning'; Level = 'advanced'; Scenario = 'tuning-held'; Name = 'Apply again'; Action = 'Invoke' }
)

foreach ($case in $cases) {
    $label = $case.Dialog
    $process = Start-Process $App -PassThru -ArgumentList '--demo', $case.Scenario, '--page', $case.Page, '--level', $case.Level, '--theme', 'dark'
    try {
        $window = Wait-SysPilotWindow -ProcessId $process.Id
        $root = $automation::FromHandle($window)
        Start-Sleep -Seconds $SettleSeconds
        # A keystroke of Alt lets a background process take the foreground.
        [SysPilot.VerifyDialogNative]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
        [SysPilot.VerifyDialogNative]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
        [void][SysPilot.VerifyDialogNative]::SetForegroundWindow($window)
        Start-Sleep -Seconds 1
        $before = Get-FocusReport $process.Id $root
        Write-Report "[$label] page=$($case.Page) level=$($case.Level) scenario=$($case.Scenario) control='$($case.Name)' action=$($case.Action)"
        Write-Report "[$label] before: focused=$($before.Focused) | foreground is app: $($before.ForegroundIsApp) | Cancel buttons: $($before.CancelButtons)"
        try {
            & $drive -ProcessId $process.Id -Name $case.Name -Action $case.Action | Out-Null
        } catch {
            Write-Report "[$label] NOT OPENED: $($_.Exception.Message)"
            continue
        }
        Start-Sleep -Seconds 2
        $after = Get-FocusReport $process.Id $root
        Write-Report "[$label] dialog open (Cancel buttons: $($after.CancelButtons)): focused=$($after.Focused)"
        Write-Report "[$label] HasKeyboardFocus elements: $($after.HasKeyboardFocus) | foreground is app: $($after.ForegroundIsApp)"
        $unnamed = @(& $drive -ProcessId $process.Id -Unnamed)
        Write-Report ("[$label] unnamed with the dialog open: " + $(if ($unnamed) { $unnamed -join '; ' } else { '(nothing)' }))
        # The dialog's own controls, to see what the toolkit offered.
        $names = & $drive -ProcessId $process.Id -List | Where-Object { $_ -match '^(Button|Text|Window|Pane)\s' } | Select-Object -Last 12
        Write-Report "[$label] last named controls: $($names -join ' / ')"
    } catch {
        Write-Report "[$label] FAILED: $($_.Exception.Message)"
    } finally {
        Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
    }
}
