# Custom action recipes

Some settings people ask for can't be catalog entries. Either no Microsoft
page states the registry value ([sources](tweak-catalog.md#sources)), or the
catalog leaves them out on purpose: turning Windows Update off, and
uninstalling apps, which turning an entry off couldn't undo
([out of scope](tweak-catalog.md#out-of-scope)). A custom action holds them in
place just as well. The choice is then yours, so each recipe says where its
value comes from and what is not known about it.

From an elevated terminal, export your profile, add the recipe's `[[custom]]`
table at the end of the file and apply it. `apply` replaces the whole profile,
so start from the exported one to keep what is already on:

```console
> syspilot-svc export profile.toml
> syspilot-svc apply profile.toml
```

Or add it in the app under Custom actions, with the same fields.
Removing a registry or service custom action puts back what was there before;
removing a command runs its undo command, and the uninstall recipes have none.

A command's processes never outlive it: when the command returns, in time or
not, everything it started ends with it. Don't write a command that starts
something meant to keep running, such as `cmd /c start ...` or a script that
launches a helper.

## Turn off the Sticky Keys shortcut

Pressing Shift five times no longer asks to turn Sticky Keys on.

```toml
[[custom]]
id = "custom.sticky-keys-shortcut"
title = "Turn off the Sticky Keys shortcut"
action = { registry = { scope = "user", key = 'Control Panel\Accessibility\StickyKeys', name = "Flags", data = { sz = "506" } } }
```

`Flags` holds the Sticky Keys flags as a decimal string. Microsoft documents
the flags in the [STICKYKEYS structure](https://learn.microsoft.com/windows/win32/api/winuser/ns-winuser-stickykeys),
where `SKF_HOTKEYACTIVE` (4) is the shortcut, but no Microsoft page says that
Windows stores them in this value. `506` is the Windows default `510` without
the 4 bit. If you changed other Sticky Keys options, read your current value
first and subtract 4 from it instead. Sign out and back in for it to take
effect.

## Show End task on the taskbar

Right-clicking an app on the taskbar offers End task, which ends the app's
process.

```toml
[[custom]]
id = "custom.taskbar-end-task"
title = "Show End task on the taskbar"
action = { registry = { scope = "user", key = 'Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\TaskbarDeveloperSettings', name = "TaskbarEndTask", data = { dword = 1 } } }
```

Microsoft documents the switch, under Settings > System > Advanced (For
developers before Windows 11 25H2), in
[Advanced Windows settings](https://learn.microsoft.com/windows/advanced-settings/),
but not the registry value behind it. End task ends the process, so work you
haven't saved in that app is lost.

## Turn off Windows Ink Workspace

```toml
[[custom]]
id = "custom.windows-ink-workspace"
title = "Turn off Windows Ink Workspace"
action = { registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\WindowsInkWorkspace', name = "AllowWindowsInkWorkspace", data = { dword = 0 } } }
```

The [policy reference](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-windowsinkworkspace#allowwindowsinkworkspace)
gives the key and says that 0 turns the feature off, but has no value name;
`AllowWindowsInkWorkspace` comes from `WindowsInkWorkspace.admx` in
`C:\Windows\PolicyDefinitions`. Windows Ink Workspace is the Windows 10
feature. Microsoft doesn't say what the policy does to the pen menu of
Windows 11.

## Turn off the telemetry service

Stops the Connected User Experiences and Telemetry service, which collects and
sends diagnostic data.

```toml
[[custom]]
id = "custom.telemetry-service"
title = "Turn off the Connected User Experiences and Telemetry service"
action = { service = { service = "DiagTrack", start = "disabled" } }
```

Microsoft's [services guide](https://learn.microsoft.com/windows-server/security/windows-services/security-guidelines-for-disabling-system-services-in-windows-server)
names the service and what it does, and gives "No guidance" on turning it
off, which is why the catalog only lowers the diagnostic data level
(`privacy.diagnostic-data-required`). Microsoft doesn't say what else stops
with it. Restart for the service to stop.

## Turn off automatic updates

Windows Update no longer downloads or installs anything by itself. You check
for updates and install them in Settings when you choose to.

```toml
[[custom]]
id = "custom.automatic-updates-off"
title = "Turn off automatic updates"
action = { registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU', name = "NoAutoUpdate", data = { dword = 1 } } }
```

Microsoft documents `NoAutoUpdate` = 1 as "Automatic Updates is disabled" in
[Windows Update settings](https://learn.microsoft.com/windows/deployment/update/waas-wu-settings#configuring-automatic-updates-by-editing-the-registry).
The catalog leaves this out on purpose: security fixes wait until you install
them, so a PC you don't keep an eye on stays open to flaws that already have
a fix. "Ask before downloading Windows updates" in the catalog holds the same
value at 0, so SysPilot refuses to turn both on: turn that one off first.

## Turn off optional Windows updates

Windows doesn't offer optional non-security updates or early feature rollouts;
monthly security updates keep arriving.

```toml
[[custom]]
id = "custom.optional-updates-off"
title = "Turn off optional Windows updates"
action = { registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate', name = "SetAllowOptionalContent", data = { dword = 0 } } }
```

The [Update Policy CSP](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-update#allowoptionalcontent)
maps the *Enable optional updates* policy to `SetAllowOptionalContent`, but
its value table (0 is "don't receive optional updates") is the MDM one, not
the registry's. [Windows Update policies](https://learn.microsoft.com/windows/deployment/update/waas-configure-wufb)
lists `AllowOptionalContent`, where 1 to 3 are the ways to receive them and
anything else means no optional updates. `WindowsUpdate.admx` shows that the
policy writes both values, and only the first when it's turned off. No page
says so, which is why "Optional updates" on the Windows Update page has no
such choice. It writes the same value as this recipe, so SysPilot refuses to
turn both on: set "Optional updates" to "Leave alone" first.

## Stay on one version of Windows

Windows Update offers the version you name and none after it, until that
version reaches the end of its support. Change the version in the recipe when
you want to move on. The policy has three values, so it takes three actions.

```toml
[[custom]]
id = "custom.target-version-on"
title = "Stay on one version of Windows"
action = { registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate', name = "TargetReleaseVersion", data = { dword = 1 } } }
```

```toml
[[custom]]
id = "custom.target-version-product"
title = "Windows product to stay on"
action = { registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate', name = "ProductVersion", data = { sz = "Windows 11" } } }
```

```toml
[[custom]]
id = "custom.target-version-release"
title = "Windows version to stay on"
action = { registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate', name = "TargetReleaseVersionInfo", data = { sz = "25H2" } } }
```

The [Update Policy CSP](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-update#targetreleaseversion)
documents the policy, *Select the target Feature Update version*, and its key.
The three value names are only in `WindowsUpdate.admx`, and the version has to
change with each release, so the catalog leaves it out. By setting a product
you accept its license terms, as the policy's own text says. Use a version
from [Windows release health](https://learn.microsoft.com/windows/release-health/windows11-release-information);
with one that doesn't exist, the PC stays on the version it has. The policy
has no effect on Home editions.

## Uninstall the Microsoft Copilot app

Removes the Copilot app for each user when they sign in, and again if Windows
installs it back.

```toml
[[custom]]
id = "custom.uninstall-copilot-app"
title = "Uninstall the Microsoft Copilot app"

[custom.action.command]
run-as = "user"
timeout-secs = 120

[custom.action.command.apply]
program = '%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe'
args = ["-NoProfile", "-NonInteractive", "-Command", "Get-AppxPackage -Name Microsoft.Copilot | Remove-AppxPackage"]

[custom.action.command.check.command]
program = '%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe'
args = ["-NoProfile", "-NonInteractive", "-Command", "if (Get-AppxPackage -Name Microsoft.Copilot) { exit 1 }"]
```

[Manage Copilot](https://learn.microsoft.com/windows/client-management/manage-windows-copilot)
says the Microsoft Copilot app can be uninstalled like any app, with
`Remove-AppxPackage`, and names the package `MICROSOFT.COPILOT`. The check
exits 0 while the app is absent, so the app is only removed when it is there.
Removing the custom action doesn't reinstall it; get it from the Microsoft
Store. The recipe works with "Block Windows PowerShell scripts" on, because it
runs a command, not a script file.

## Uninstall Cortana

Removes the Cortana app on a PC that still has it.

```toml
[[custom]]
id = "custom.uninstall-cortana"
title = "Uninstall Cortana"

[custom.action.command]
run-as = "user"
timeout-secs = 120

[custom.action.command.apply]
program = '%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe'
args = ["-NoProfile", "-NonInteractive", "-Command", "Get-AppxPackage -Name Microsoft.549981C3F5F10 | Remove-AppxPackage"]

[custom.action.command.check.command]
program = '%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe'
args = ["-NoProfile", "-NonInteractive", "-Command", "if (Get-AppxPackage -Name Microsoft.549981C3F5F10) { exit 1 }"]
```

Microsoft [retired Cortana](https://support.microsoft.com/cortana/end-of-support-for-cortana)
as a standalone app in Windows in spring 2023, and many PCs no longer have it;
there the check passes and nothing runs. No Microsoft page names the package;
`Microsoft.549981C3F5F10` is the name Windows shows for it in
`Get-AppxPackage`. To turn Cortana off without removing it, use "Turn off
Cortana" in the catalog.

## Keep the hardware clock in UTC

On a PC that also runs Linux, Windows reads the hardware clock as UTC, as
Linux does, instead of as local time.

```toml
[[custom]]
id = "custom.real-time-is-universal"
title = "Keep the hardware clock in UTC"
action = { registry = { scope = "machine", key = 'SYSTEM\CurrentControlSet\Control\TimeZoneInformation', name = "RealTimeIsUniversal", data = { dword = 1 } } }
```

No Microsoft page documents `RealTimeIsUniversal`. Dual-boot guides
recommend it, but Microsoft doesn't say whether Windows honors it, or how it
behaves across sleep, hibernation or a time zone change. Restart for it to
take effect. The catalog leaves it out and offers a documented way instead:
tick *Sync the clock after applying* on the Time and language page, and the
clock is set from the internet each time Windows starts. Without a network
at start, the clock stays off until the sync is tried again.

## Turn off Multicast DNS (mDNS)

Stops Windows from using Multicast DNS for local name resolution.

```toml
[[custom]]
id = "custom.mdns-off"
title = "Turn off Multicast DNS (mDNS)"
action = { registry = { scope = "machine", key = 'SYSTEM\CurrentControlSet\Services\Dnscache\Parameters', name = "EnableMDNS", data = { dword = 0 } } }
```

No primary Microsoft documentation page specifies the `EnableMDNS` value under
`Dnscache\Parameters` and what `0` does, so it stays out of the catalog. Devices
on the local network that rely on `.local` mDNS names stop resolving when it is
off. Restart for the change to take effect.

## Turn off Windows Script Host

Blocks `.vbs`, `.js` and `.wsf` scripts from running through `wscript.exe` and
`cscript.exe`.

```toml
[[custom]]
id = "custom.windows-script-host-off"
title = "Turn off Windows Script Host"
action = { registry = { scope = "machine", key = 'SOFTWARE\Microsoft\Windows Script Host\Settings', name = "Enabled", data = { dword = 0 } } }
```

No current Microsoft Learn page documents `Windows Script Host\Settings\Enabled`
as a supported registry policy, so it is a custom recipe rather than a catalog
entry. Legitimate installers or admin scripts that run `.vbs` or `.js` files
through Windows Script Host fail while this is on.

## Turn off the WebClient service

Stops the WebDAV client service so Windows doesn't respond to WebDAV share
requests over HTTP.

```toml
[[custom]]
id = "custom.webclient-service-off"
title = "Turn off the WebClient service"
action = { service = { service = "WebClient", start = "disabled" } }
```

Microsoft's system-services hardening guide doesn't give guidance on disabling
`WebClient` on Windows clients, so it stays out of the catalog. WebDAV network
drives stop working while the service is disabled. Restart for the service to
stop.

## Turn on SEHOP system-wide

Enforces Structured Exception Handling Overwrite Protection (SEHOP) globally.

```toml
[[custom]]
id = "custom.sehop-on"
title = "Turn on SEHOP system-wide"
action = { registry = { scope = "machine", key = 'SYSTEM\CurrentControlSet\Control\Session Manager\kernel', name = "DisableExceptionChainValidation", data = { dword = 0 } } }
```

No current Microsoft Learn page documents `DisableExceptionChainValidation` and
its values directly (Microsoft's current guidance configures SEHOP through
Exploit Protection and `Set-ProcessMitigation`), so it stays out of the catalog.
Very old 32-bit programs that use custom exception chains may fail to start.
Restart for the change to take effect.

## Block anonymous enumeration of local accounts

Anonymous network connections can't list the user accounts on this PC.

```toml
[[custom]]
id = "custom.restrict-anonymous-sam"
title = "Block anonymous enumeration of local accounts"
action = { registry = { scope = "machine", key = 'SYSTEM\CurrentControlSet\Control\Lsa', name = "RestrictAnonymousSAM", data = { dword = 1 } } }
```

Microsoft documents the security option *Network access: Do not allow
anonymous enumeration of SAM accounts* and that it is on by default on client
PCs, but that page doesn't name the registry value. The value 1 is the
widely used mapping for "enabled". The recipe holds the default in place if
something turns it off.

## Always use energy saver

Energy saver stays on whatever the battery charge, also while plugged in and
on PCs without a battery, as with *Always use energy saver* in Settings >
System > Power & battery (Windows 11 24H2 and later).

```toml
[[custom]]
id = "custom.energy-saver-always"
title = "Always use energy saver"
action = { registry = { scope = "machine", key = 'SYSTEM\CurrentControlSet\Control\Power', name = "EnergySaverState", data = { dword = 1 } } }
```

No Microsoft page documents `EnergySaverState`. It is the value the Settings
switch writes: 1 when it's on and 2 when it's off, seen on build 26300.
Microsoft doesn't say when Windows reads it, so restart after applying. While
the recipe is on, turning the switch off in Settings is undone.

Microsoft does document a policy for this, *Enable Energy Saver to Always Be
On* ([`EnableEnergySaver`](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-power#enableenergysaver)),
but lists it only for Windows Insider builds. Where it applies, it takes
effect without a restart and locks the switch in Settings.

## Choose a screen saver and timeout

You can set the program and timeout separately. Pick a trusted screen saver
already installed on the PC and change the path if Windows is on another
drive. This example uses the blank screen saver.

```toml
[[custom]]
id = "custom.screen-saver-program"
title = "Use the blank screen saver"
action = { registry = { scope = "user", key = 'Software\Policies\Microsoft\Windows\Control Panel\Desktop', name = "SCRNSAVE.EXE", data = { sz = 'C:\Windows\System32\scrnsave.scr' } } }
```

To start it after ten minutes of inactivity, set the timeout in seconds.
Replace `"600"` with a positive number up to `"599940"`, keeping the quotes.

```toml
[[custom]]
id = "custom.screen-saver-timeout"
title = "Start the screen saver after ten minutes"
action = { registry = { scope = "user", key = 'Software\Policies\Microsoft\Windows\Control Panel\Desktop', name = "ScreenSaveTimeOut", data = { sz = "600" } } }
```

[Microsoft's display policies](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-admx-controlpaneldisplay)
describe the two settings. The value names and string types come from
`ControlPanelDisplay.admx`. Each policy takes over the corresponding control
in Screen Saver Settings. Neither starts a screen saver if you've turned
screen savers off.

To require a password on return, first check that the chosen screen saver
runs and the timeout is nonzero. The same Microsoft page names
`ScreenSaverIsSecure`. The template stores the on state as the string `"1"`.
This alone won't lock an idle PC.

```toml
[[custom]]
id = "custom.screen-saver-password"
title = "Require a password after the screen saver"
action = { registry = { scope = "user", key = 'Software\Policies\Microsoft\Windows\Control Panel\Desktop', name = "ScreenSaverIsSecure", data = { sz = "1" } } }
```

## Show only open windows in Alt+Tab

For testing only. [Microsoft's Multitasking policy](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-multitasking)
is in preview. It controls whether individual browser tabs appear in Alt+Tab.
Microsoft names the policy `BrowserAltTabBlowout` and gives the key.
The dropdown in `Multitasking.admx` gives the value name and maps 4 to
open windows only. The policy only covers Alt+Tab.

```toml
[[custom]]
id = "custom.alt-tab-windows"
title = "Show only open windows in Alt+Tab"
action = { registry = { scope = "user", key = 'Software\Policies\Microsoft\Windows\Explorer', name = "MultiTaskingAltTabFilter", data = { dword = 4 } } }
```

## Show the full date and time on the taskbar

For testing on Windows Insider Preview. [Taskbar policies](https://learn.microsoft.com/windows/configuration/taskbar/policy-settings)
describe the longer format with the year and AM/PM marker. Restart the PC
to see the change. The [Start policy reference](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-start#turnoffabbreviateddatetimeformat)
gives the key and data but lists only preview builds.

```toml
[[custom]]
id = "custom.full-taskbar-date-time"
title = "Show the full date and time on the taskbar"
action = { registry = { scope = "user", key = 'Software\Policies\Microsoft\Windows\Explorer', name = "TurnOffAbbreviatedDateTimeFormat", data = { dword = 1 } } }
```

## Align the taskbar to the left

```toml
[[custom]]
id = "custom.taskbar-left"
title = "Align the taskbar to the left"
action = { registry = { scope = "user", key = 'Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced', name = "TaskbarAl", data = { dword = 0 } } }
```

0 is left and 1 is centered. Microsoft's
[Windows 11 settings reference](https://learn.microsoft.com/windows/apps/develop/settings/settings-windows-11)
gives those numbers, but as text in a subkey named `TaskbarAl`. The DWORD of
that name comes from users' reports, not from Microsoft. If the taskbar
doesn't move, sign out and back in.

## Show labels on the taskbar

Each window gets its own button with its title, instead of one button for each
app.

```toml
[[custom]]
id = "custom.taskbar-labels"
title = "Never combine taskbar buttons"
action = { registry = { scope = "user", key = 'Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced', name = "TaskbarGlomLevel", data = { dword = 2 } } }
```

0 always combines the buttons, 1 does when the taskbar is full, and 2 never
does. The numbers are in the same
[settings reference](https://learn.microsoft.com/windows/apps/develop/settings/settings-windows-11),
again as text in a subkey. On Windows build 26300 the value is a DWORD in
`Advanced` itself. `MMTaskbarGlomLevel` is its counterpart for the taskbars of
other displays. If nothing changes, sign out and back in.

## Show the taskbar on one display only

```toml
[[custom]]
id = "custom.taskbar-one-display"
title = "Show the taskbar on one display only"
action = { registry = { scope = "user", key = 'Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced', name = "MMTaskbarEnabled", data = { dword = 0 } } }
```

1 shows it on every display. Microsoft's
[settings reference](https://learn.microsoft.com/windows/apps/develop/settings/settings-common)
lists 0 and 1 for the setting, as text in a subkey; on Windows build 26300 it
is a DWORD in `Advanced` itself. If nothing changes, sign out and back in.

## Settings that still need testing

The policy templates above were checked on Windows build 26300. None of
the following candidates has been tested on a running system for this
guide. They are left out of the examples until their effects are verified.

- **Lock screen widgets**. The [preview policy](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-newsandinterests#disablewidgetsonlockscreen)
  says turning the policy on hides widgets. Its table and
  `NewsAndInterests.admx` map the enabled state to 0 and disabled to 1.
  Check `HKLM\SOFTWARE\Policies\Microsoft\Dsh\DisableWidgetsOnLockScreen`
  with the value absent, 0 and 1 on a test PC. Leave both the lock screen
  and widgets available and record which state hides widgets on that build.
- **Sign-in picture**. [Windows Backup](https://learn.microsoft.com/windows/configuration/windows-backup/catalog)
  lists the switch for showing the lock screen picture at sign-in.
  It gives no mapping to the proposed machine value
  `HKLM\SOFTWARE\Policies\Microsoft\Windows\System\DisableLogonBackgroundImage`.
  Check whether 1 hides the picture and whether restoring the old value
  restores the user's choice. Leave background blur unchanged.
- **Run dialog**. [Advanced settings](https://learn.microsoft.com/windows/advanced-settings/)
  documents End task. The proposed value for a new Win+R dialog,
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\TaskbarDeveloperSettings\Run`
  set to 1, is unofficial. Check whether the dialog changes on the target
  build without any feature flags.
- **Edge startup and search**. Microsoft limits [startup behavior](https://learn.microsoft.com/deployedge/microsoft-edge-policies/restoreonstartup)
  and [default search](https://learn.microsoft.com/deployedge/microsoft-edge-policies/defaultsearchproviderenabled)
  to managed or domain-joined Windows PCs. On an unmanaged test PC, check
  `edge://policy` for ignored or rejected policies under
  `HKLM\SOFTWARE\Policies\Microsoft\Edge`. Verify that `RestoreOnStartup`
  set to 5 actually opens a new tab after restarting Edge. A startup list
  (`RestoreOnStartupURLs`), Home button (`HomepageLocation`), new tab
  (`NewTabPageLocation`) and search provider (`DefaultSearchProvider*`)
  each need separate checks. Pair `DefaultSearchProviderEnabled` with a
  [search URL](https://learn.microsoft.com/deployedge/microsoft-edge-policies/defaultsearchprovidersearchurl)
  containing `{searchTerms}`.
- **Tablet behavior**. Since Windows 11 22H2, [Windows can override the device type](https://learn.microsoft.com/windows-hardware/customize/desktop/settings-for-better-tablet-experiences)
  with `HKLM\SYSTEM\CurrentControlSet\Control\PriorityControl\ConvertibilityEnabled`.
  A DWORD of 0 marks the PC as nonconvertible and any nonzero value marks
  it as convertible. This overrides enclosure and DeviceForm detection.
  It doesn't directly switch tablet mode. Leave `ConvertibleSlateMode` to
  the hardware. On a convertible, check keyboard attachment and removal,
  then restore the original value or its absence and check again.
- **Small taskbar buttons**. The [policy](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-start#configuretaskbarsmallbuttonbehavior)
  is listed for Windows Insider Preview only. `Taskbar.admx` on build 26300
  gives 0 for always, 1 for when the taskbar is full and 2 for never, in
  `HKLM\SOFTWARE\Policies\Microsoft\Windows\Explorer\ConfigureTaskbarSmallButtonBehavior`.
- **Simplified Quick Settings**. The [policy reference](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-start#simplifyquicksettings)
  lists Pro and later, but `StartMenu.admx` limits `SimplifyQuickSettings` to
  Windows 11 SE. Check whether it does anything on another edition.
- **Automatic maintenance waking the PC**. The
  [policy reference](https://learn.microsoft.com/windows/client-management/mdm/policy-csp-update#automaticmaintenancewakeup)
  says that a disabled policy, a `WakeUp` of 0, leaves the choice to Control
  Panel, so 0 isn't a way to stop the wake. Clear "Allow scheduled maintenance
  to wake up my computer at the scheduled time" there instead
  ([Microsoft's steps](https://learn.microsoft.com/troubleshoot/windows-client/setup-upgrade-and-drivers/desktop-wakes-up-unexpectedly-from-sleep-hibernation)).
