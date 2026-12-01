<#
.SYNOPSIS
    Finds the SysPilot window of a process. Dot-source it; it is not run directly.

.DESCRIPTION
    Process.MainWindowHandle is not reliable for an elevated WinUI process: it
    can return the 50x50 UAC_InputIndicatorOverlayWnd the process also owns.
    This walks the top-level windows of the process instead and picks the
    visible one whose title starts with "SysPilot" (the app sets
    "SysPilot - <page>"). DescribeWindows lists every window of a process
    instead, of any class and visibility, for a report on one that has none.

.EXAMPLE
    . (Join-Path $PSScriptRoot 'window-finder.ps1')
    $window = Wait-SysPilotWindow -ProcessId 1234 -TimeoutSeconds 20
#>

# Guarded so that a second dot-source in the same session does not re-add the type.
if (-not ('SysPilot.WindowFinder' -as [type])) {
    Add-Type -Namespace SysPilot -Name WindowFinder -MemberDefinition @'
[DllImport("user32.dll")] static extern bool EnumWindows(EnumWindowsProc enumFunc, IntPtr param);
delegate bool EnumWindowsProc(IntPtr window, IntPtr param);
[DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
[DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr window, System.Text.StringBuilder text, int maxCount);
[DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr window, System.Text.StringBuilder text, int maxCount);
[DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);

// Ordinal so that the match does not depend on the culture of the machine.
public static bool IsMainWindowTitle(string title) {
    return title != null && title.StartsWith("SysPilot", StringComparison.Ordinal);
}

// Returns IntPtr.Zero while the process has no visible, titled SysPilot window.
public static IntPtr FindMainWindow(uint pid) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((window, _) => {
        uint windowPid;
        GetWindowThreadProcessId(window, out windowPid);
        if (windowPid != pid || !IsWindowVisible(window)) return true;
        var title = new System.Text.StringBuilder(256);
        GetWindowText(window, title, title.Capacity);
        if (!IsMainWindowTitle(title.ToString())) return true;
        found = window;
        return false;
    }, IntPtr.Zero);
    return found;
}

// One line for each top-level window the process owns, of any class and
// visible or not, as "0x<handle> class=<class> visible=<True|False> title='<title>'".
// For a report on a process that shows no SysPilot window: what it does own.
public static string[] DescribeWindows(uint pid) {
    var lines = new System.Collections.Generic.List<string>();
    EnumWindows((window, _) => {
        uint windowPid;
        GetWindowThreadProcessId(window, out windowPid);
        if (windowPid != pid) return true;
        var title = new System.Text.StringBuilder(256);
        GetWindowText(window, title, title.Capacity);
        var name = new System.Text.StringBuilder(256);
        GetClassName(window, name, name.Capacity);
        lines.Add(string.Format("0x{0:x} class={1} visible={2} title='{3}'",
            window.ToInt64(), name, IsWindowVisible(window), title));
        return true;
    }, IntPtr.Zero);
    return lines.ToArray();
}
'@
}

function Wait-SysPilotWindow {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)] [int] $ProcessId,
        # Seconds to wait for the window to appear and get its title.
        [int] $TimeoutSeconds = 20
    )
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    do {
        $window = [SysPilot.WindowFinder]::FindMainWindow([uint32] $ProcessId)
        if ($window -ne [IntPtr]::Zero) { return $window }
        # A process that has ended shows no window any more: say so now, not
        # after the whole timeout.
        if (-not (Get-Process -Id $ProcessId -ErrorAction SilentlyContinue)) {
            throw "(window): expected process $ProcessId to show a SysPilot window | received: it ended"
        }
        Start-Sleep -Milliseconds 100
    } while ((Get-Date) -lt $deadline)
    throw "(window): expected process $ProcessId to show a SysPilot window within $TimeoutSeconds seconds | received: none"
}
