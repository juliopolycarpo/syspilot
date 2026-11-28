# Custom action recipes

Some settings people ask for can't be catalog entries: no Microsoft page
states the registry value, so the [catalog rules](tweak-catalog.md#sources)
leave them out. A custom action holds them in place just as well. The value is
then your choice, not a sourced one, so each recipe says where it comes from
and what is not known about it.

From an elevated terminal, export your profile, add the recipe's `[[custom]]`
table at the end of the file and apply it. `apply` replaces the whole profile,
so start from the exported one to keep what is already on:

```console
> syspilot-svc export profile.toml
> syspilot-svc apply profile.toml
```

Or add it in the app under Custom actions, with the same key, name and value.
Removing a custom action puts back the value that was there before.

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
