# User guide

What the app's pages do, how to install without a window, and the command
line. The [README](../README.md) is the short version.

## Install and remove

The package, `SysPilot-<version>-x64.msi`, puts the files in
`Program Files\SysPilot`, registers and starts the service, and adds SysPilot
to the Start menu and to Installed apps. Without any window:

```console
> msiexec /i SysPilot-<version>-x64.msi /qn
```

A newer package installs over an older one and keeps your settings.

Uninstalling, from Installed apps or with `msiexec /x`, first puts back every
tweak and custom action SysPilot applied, then removes the service, the files,
the data in `ProgramData\SysPilot` and each user's app preferences. What you set
on the Power and Time and language pages stays as you set it. To leave the
tweaks as SysPilot set them:

```console
> msiexec /x SysPilot-<version>-x64.msi KEEPTWEAKS=1
```

### Updates

The service checks for a new release once a day. What happens then is set
under Settings in the app, or with `syspilot-svc updates <mode>`:

| Mode        | What happens                                                        |
| ----------- | ------------------------------------------------------------------- |
| `notify`    | The default. The app says a new version is there; you install it with one click, or with `syspilot-svc update`. |
| `automatic` | A new version installs by itself, without asking, while the app is closed. |
| `off`       | SysPilot never looks for a new version and never mentions one.       |

An update is installed only if the package is signed with the project's
release key, which isn't stored on GitHub. The
[security model](security-model.md#updates) says how that holds up. A copy
installed from a package you built yourself only updates to releases signed
with a key in `installer/update-signers`.

## The app

Changing anything needs an administrator, so the app asks for administrator
rights when it starts. If you decline, it shows everything read-only and
offers to restart as administrator.

**Simple** shows the settings that are safe for anyone. **Advanced** adds the
rest of the catalog, the exact values behind each switch, the Fans, Tuning,
Custom actions and History pages, and every sensor. *Show advanced settings*,
in the title bar, switches between them.

A setting that weakens protection asks first and states the risk. A setting
that does nothing without another one says *Needs* and names it; turning it
on asks to turn on both, and turning off a setting others need asks to turn
those off too. A setting
Windows refuses shows as *Blocked by Windows*, with the reason. A setting that
something else keeps changing shows as *Keeps changing*: SysPilot stops
restoring it for a while instead of fighting.

### Language

The app and the update window speak English, Português (Brasil), Español and
Français, and so do the catalog's titles and descriptions. By default they
follow Windows' display language, falling back to English; Settings, under
Language, picks one for SysPilot alone. Numbers use your regional format's
decimal separator. Technical details that come from the service, such as a
registry path or a driver's error, stay as they are, after a sentence in your
language; a reason Windows gave comes in Windows' display language.

### Find a setting

The box in the title bar (Ctrl+F) looks through every page and shows what
matches in place of the page, with its switches. Words can come in any order
and without accents. Esc goes back. In a narrow window the box is in the menu.

### Pages

- **Home**: what's on, what needs your attention, and the PC right now.
- **Performance, Privacy, Security, Windows Update, Reliability, Look and feel**: the catalog,
  as switches. An entry where more than one value makes sense, such as Storage
  Sense or Edge's sidebar, has a list instead: *Leave alone*, which is what off
  means for a switch, or the value SysPilot should keep. Each entry says what it changes, its side effects, and links the
  Microsoft page that documents it.
- **Power**: what Windows spreads over Settings and the Control Panel. The
  power plans (add, rename, remove, and pick one for plugged in and one for
  battery), hibernation and fast startup, and each plan's screen and sleep
  timeouts, buttons and lid, and battery levels. Checked, *Keep these settings*
  puts them back after another program or a Windows update changes them.
- **Time and language**: time zone, clock, languages, keyboards, display
  language, regional format, and country or region. Checked, *Keep these
  settings* puts them back after another operating system, a program or a BIOS
  reset changes them, and *Sync the clock after applying* fixes the hours a
  Linux install on the same PC leaves the clock off by.
- **Microsoft Edge**: Edge's own settings, through the policies Edge documents
  for administrators: sync, tracking prevention, Copilot and the sidebar,
  search, privacy, and what Edge does in the background. While one is on,
  Edge says it's managed by your organization and locks that setting.
- **Processes** shows CPU use, memory, priority and Efficiency mode. Search
  by name, full path or process ID, and sort by name, CPU use or memory. The
  order stays put while you edit a process. CPU use needs two readings. Windows
  can restrict what you see for some processes. Efficiency mode combines
  Low priority with EcoQoS, and the two columns show each setting separately.

  As an administrator, choose **Edit** beside an instance. **Apply once**
  changes just that instance. **Apply on launch** replaces the rule for
  the full path and changes all matching instances now and on later starts.
  **Keep enforced** checks for changes when any process starts or exits,
  at most once every five seconds. If no further processes start or exit,
  a change can persist indefinitely. Four consecutive failed reads pause
  checks for that instance. If the same instance overrides three corrections in
  a row, SysPilot pauses corrections for it and records the conflict in
  History on the Processes page. Save the rule again to retry.

  Removing a rule restores the original settings for running instances.
  If a restoration fails, choose **Retry restoration** beside the path.
  A retry leaves any newly saved rule in place. Advanced settings let
  you choose EcoQoS separately. Turning Efficiency mode off
  selects Normal priority and lets Windows manage EcoQoS.

  **Show realtime process priority** in Settings reveals Realtime in the
  menu. Realtime can leave the mouse unresponsive and prevent Windows from
  writing cached data to disk. The confirmation names the program and
  opens on Cancel. Hiding the option leaves saved rules in effect.
- **Sensors**: every reading, once a second, with the last minute as a line.
  Readings can be hidden, and written to CSV files from Settings.
- **System**: what the PC is made of.
- **Fans** (Advanced): each fan's speed and duty, its curve, and whether
  SysPilot follows it. Releases only show fans: following curves waits for a
  board to be validated ([fan curves](fan-curves.md)).
- **Tuning** (Advanced): power limit, clocks and voltages of devices whose
  driver allows it, today AMD Radeon RX 400 and RX 500 cards. SysPilot sets
  your values again after a restart or sleep, asks before a clock or a voltage
  takes effect, and doesn't set them again by itself after Windows stopped
  ([tuning](tuning.md)).
- **Custom actions** (Advanced): your own registry values, service start
  types and commands, kept the same way as the catalog's settings.
- **History** (Advanced): what SysPilot applied, restored and turned off.
- **Settings**: colors, language, the sensor log, updates and hardware access.

![The Fans page with curves, from the demo of a validated board](images/fans.png)

![The Tuning page with a graphics card's values, from the demo](images/tuning.png)

`syspilot --demo`, run from `C:\Program Files\SysPilot`, shows the app on
made-up data, with no service and no administrator rights.

## The command line

The service's own executable reads everything the app shows and changes
tweaks, custom actions, the profile and updates. Power plans, the clock sync,
the history and tuning are changed in the app. It isn't on the `PATH`: run
it from an elevated terminal in `C:\Program Files\SysPilot`:

```console
> syspilot-svc list
power.disk-idle-timeout-ac  off                Hard disk sleep while plugged in
privacy.advertising-id      off (already set)  Turn off the advertising ID
security.audit-secure-boot  ok                 Check that Secure Boot is on
...

> syspilot-svc show privacy.advertising-id
> syspilot-svc enable privacy.advertising-id
> syspilot-svc history
> syspilot-svc updates automatic
> syspilot-svc update --check
```

`enable` and `disable` take several IDs and make one change of them: if one
is refused, none is changed. A setting that needs another one is refused
unless both are named, in any order, or the other is on already.

`choose` keeps a tweak at one of its choices, which `show` lists. `enable`
keeps it at the default one:

```console
> syspilot-svc choose edge.sidebar on
```

`syspilot-svc --help` lists every command. `status`, `list`, `show`,
`history`, `sensors` and `info` only read. The service runs only from under
`Program Files`: a LocalSystem service whose executable a standard user could
replace would hand that user the machine.

### Profiles

A profile is a TOML file. Besides catalog settings, it can hold your own
actions: registry values, service start types, power settings and commands.

```toml
schema = 1
enabled = ["privacy.advertising-id", "security.llmnr"]

[[custom]]
id = "custom.keep-my-value"
title = "Keep my value"
action = { registry = { scope = "machine", key = 'SOFTWARE\Example', name = "Value", data = { dword = 1 } } }
```

For a setting with several choices, `[choices]` names the one to keep, by the
key `syspilot-svc show` lists. Without it the default is kept:

```toml
schema = 1
enabled = ["reliability.storage-sense"]

[choices]
"reliability.storage-sense" = "off"
```

```console
> syspilot-svc export profile.toml
> syspilot-svc apply profile.toml
```

`apply` refuses a file with a key it doesn't know and names the key, so a
misspelt `enabled` doesn't turn everything off.

[Custom action recipes](custom-recipes.md) has ready-made actions for
settings the catalog can't cite.

A profile can also hold a temperature curve per fan channel. Only builds with
the `fan-control` feature accept it, and only for a board a person validated;
no board is yet, so releases never write to a fan:

```toml
[[fan]]
channel = "board.pwm2"
sources = ["cpu.package.temp", "gpu0.temp"]
points = [[40, 30], [60, 50], [80, 100]]
```

The fields and what happens when a sensor fails are in
[fan curves](fan-curves.md).

And the values to keep on a device that can be tuned, described in
[tuning](tuning.md):

```toml
[[tuning]]
device = "gpu.amd-699f.bus-3"

[tuning.values]
power-limit = -10
```
