# Temporary, for the verify/pr-330-ui branch only. Captures the Sensors page at
# two widths, both themes and both levels after -SettleSeconds of samples, then
# again with every "More readings" group open, and writes what UI Automation
# reports (bounds of every named control, controls without a name).
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $App,
    [Parameter(Mandatory)] [string] $OutDir,
    [int] $SettleSeconds = 65,
    [int[]] $Widths = @(500, 1180),
    [int[]] $Resolution
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -Namespace SysPilot -Name VerifyNative -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int cx, int cy, uint flags);
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr window, out RECT rect);
[DllImport("user32.dll")] public static extern int GetSystemMetrics(int index);
[DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr context);
[StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
'@
. (Join-Path $PSScriptRoot 'window-finder.ps1')
[void][SysPilot.VerifyNative]::SetProcessDpiAwarenessContext([IntPtr]::new(-4))

# The hosted runner's screen is 1024x768, which caps a window at about 1044 px:
# less than the 788 px the page column grows to. Ask for a larger one.
if ($Resolution) {
    Add-Type -Namespace SysPilot -Name VerifyDisplay -MemberDefinition @'
[StructLayout(LayoutKind.Sequential, CharSet = CharSet.Ansi)]
public struct DEVMODE {
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmDeviceName;
    public short dmSpecVersion, dmDriverVersion, dmSize, dmDriverExtra;
    public int dmFields, dmPositionX, dmPositionY, dmDisplayOrientation, dmDisplayFixedOutput;
    public short dmColor, dmDuplex, dmYResolution, dmTTOption, dmCollate;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmFormName;
    public short dmLogPixels;
    public int dmBitsPerPel, dmPelsWidth, dmPelsHeight, dmDisplayFlags, dmDisplayFrequency, dmICMMethod, dmICMIntent, dmMediaType, dmDitherType, dmReserved1, dmReserved2, dmPanningWidth, dmPanningHeight;
}
[DllImport("user32.dll", CharSet = CharSet.Ansi)] public static extern bool EnumDisplaySettings(string device, int mode, ref DEVMODE devMode);
[DllImport("user32.dll", CharSet = CharSet.Ansi)] public static extern int ChangeDisplaySettings(ref DEVMODE devMode, int flags);
'@
    $mode = New-Object SysPilot.VerifyDisplay+DEVMODE
    $mode.dmSize = [int16][System.Runtime.InteropServices.Marshal]::SizeOf($mode)
    [void][SysPilot.VerifyDisplay]::EnumDisplaySettings($null, -1, [ref] $mode)
    $mode.dmPelsWidth = $Resolution[0]; $mode.dmPelsHeight = $Resolution[1]
    $mode.dmFields = 0x80000 -bor 0x100000
    $result = [SysPilot.VerifyDisplay]::ChangeDisplaySettings([ref] $mode, 0)
    Start-Sleep -Seconds 5
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$App = (Resolve-Path $App).Path
$drive = Join-Path $PSScriptRoot 'drive-app.ps1'
$capture = Join-Path $PSScriptRoot 'capture-window.ps1'
$automation = [System.Windows.Automation.AutomationElement]
$everything = [System.Windows.Automation.Condition]::TrueCondition
$report = Join-Path $OutDir 'captures-report.txt'
function Write-Report([string] $line) { Add-Content -Path $report -Value $line; $line }

if ($Resolution) { Write-Report "display change to $($Resolution -join 'x') returned $result (0 is success)" }
Write-Report ("screen: {0}x{1}" -f [SysPilot.VerifyNative]::GetSystemMetrics(0), [SysPilot.VerifyNative]::GetSystemMetrics(1))

function Get-Layout([int] $WindowProcessId) {
    $window = Wait-SysPilotWindow -ProcessId $WindowProcessId
    $root = $automation::FromHandle($window)
    $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $everything) |
        Where-Object { $_.Current.Name } |
        ForEach-Object {
            $r = $_.Current.BoundingRectangle
            '{0}|{1}|{2:N0},{3:N0},{4:N0},{5:N0}' -f $_.Current.ControlType.ProgrammaticName.Replace('ControlType.', ''), $_.Current.Name, $r.X, $r.Y, $r.Width, $r.Height
        }
}

foreach ($width in $Widths) {
    foreach ($theme in 'light', 'dark') {
        foreach ($level in 'simple', 'advanced') {
            $tag = "sensors-$theme-$level-w$width"
            $process = Start-Process $App -PassThru -ArgumentList '--demo', 'healthy', '--page', 'sensors', '--level', $level, '--theme', $theme
            try {
                $window = Wait-SysPilotWindow -ProcessId $process.Id
                $rect = New-Object SysPilot.VerifyNative+RECT
                [void][SysPilot.VerifyNative]::GetWindowRect($window, [ref] $rect)
                # SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE: only the width changes.
                [void][SysPilot.VerifyNative]::SetWindowPos($window, [IntPtr]::Zero, 0, 0, $width, ($rect.Bottom - $rect.Top), 0x16)
                Start-Sleep -Seconds $SettleSeconds
                [void][SysPilot.VerifyNative]::GetWindowRect($window, [ref] $rect)
                Write-Report ("{0}: window {1}x{2} after {3} s" -f $tag, ($rect.Right - $rect.Left), ($rect.Bottom - $rect.Top), $SettleSeconds)
                & $capture -ProcessId $process.Id -Path (Join-Path $OutDir "$tag.png") | ForEach-Object { Write-Report "$tag capture: $_" }
                Get-Layout $process.Id | Set-Content -Path (Join-Path $OutDir "$tag.layout.txt")
                $unnamed = @(& $drive -ProcessId $process.Id -Unnamed)
                Write-Report ("{0} unnamed (folded): {1}" -f $tag, $(if ($unnamed) { $unnamed -join '; ' } else { '(nothing)' }))

                # Open every group of readings, as decision 45 describes.
                $groups = @(& $drive -ProcessId $process.Id -List | Where-Object { $_ -match 'More readings of (.+)$' } | ForEach-Object { $Matches[1].Trim() })
                foreach ($device in $groups) {
                    try { & $drive -ProcessId $process.Id -Name "More readings of $device" -Action Expand | Out-Null }
                    catch { Write-Report "$tag expand '$device' failed: $($_.Exception.Message)" }
                }
                Write-Report ("{0}: opened {1} group(s): {2}" -f $tag, $groups.Count, ($groups -join ', '))
                Start-Sleep -Seconds 2
                & $capture -ProcessId $process.Id -Path (Join-Path $OutDir "$tag-open.png") | ForEach-Object { Write-Report "$tag-open capture: $_" }
                Get-Layout $process.Id | Set-Content -Path (Join-Path $OutDir "$tag-open.layout.txt")
                $unnamed = @(& $drive -ProcessId $process.Id -Unnamed)
                Write-Report ("{0} unnamed (open): {1}" -f $tag, $(if ($unnamed) { $unnamed -join '; ' } else { '(nothing)' }))
            } catch {
                Write-Report "$tag FAILED: $($_.Exception.Message)"
            } finally {
                Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
            }
        }
    }
}
