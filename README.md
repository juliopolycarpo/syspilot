# SysPilot

SysPilot keeps a Windows 10 or 11 PC the way you set it up. You pick privacy,
security, performance, power and Microsoft Edge settings from a catalog where
every entry cites Microsoft's own documentation. A small service applies them,
notices when an update or another program changes one back, and restores it.
Turning a setting off puts back what was there before.

It also shows the PC's sensors (temperatures, loads, fan speeds), and costs
close to nothing while nobody is looking.

![The Home page: what is on, what needs attention and the machine right now](docs/images/home.png)

> **Status: [0.7.0](https://github.com/juliopolycarpo/syspilot/releases/tag/v0.7.0).**
> The service, the catalog, the sensors, the app, the command line and the
> installer work and are tested end to end, and an installed copy keeps itself
> up to date. The package has no Authenticode certificate yet, so Windows may
> warn on first run; see [verifying a download](#verifying-a-download).
> Hardware sensors have been checked on one machine so far; please report
> gaps on yours.

## Why SysPilot

- **Settings stay set.** Each setting is watched with a registry notification,
  so a change is put back within milliseconds, without polling.
- **Reversible.** SysPilot records what was there before it writes,
  including "nothing". Turning a setting off, or uninstalling, puts that back.
  The few Advanced settings that can't be put back exactly say so.
- **It doesn't fight.** If another program keeps rewriting a value, SysPilot
  backs off and shows the setting as *Keeps changing* instead of burning CPU.
- **It doesn't force Windows.** A setting Windows protects is shown as
  *Blocked by Windows*. SysPilot never takes ownership of keys or bypasses
  protections.
- **Sourced and honest.** Every built-in setting links the Microsoft page that
  documents it, and the ones that weaken security say so and ask first.
- **Light.** One event-driven service of a few megabytes, with no timers while
  there's nothing to do.

## Install

You need Windows 10 or 11 (x64) and administrator rights.

1. Download `SysPilot-<version>-x64.msi` from the
   [latest release](https://github.com/juliopolycarpo/syspilot/releases/latest).
2. Open it. The service starts, and SysPilot appears in the Start menu.

A newer package installs over an older one and keeps your settings. The
service checks for a new release once a day and tells you about it; you can
also have it install updates by itself, or turn the check off, under
Settings. An update is installed only if it is signed with the project's
release key.

Uninstalling, from Installed apps, first puts back every tweak and custom
action SysPilot applied, then removes everything it installed, including its
data. Power and time settings you made in the app stay as you set them. Quiet
installs and other options are in the [user guide](docs/user-guide.md#install-and-remove).

Sensors that need hardware access (processor, chipset and memory
temperatures, fan speeds) also need the [PawnIO](https://pawnio.eu/) driver,
which SysPilot doesn't install. Without it, everything else works.

### Verifying a download

Each package has a signature, `SysPilot-<version>-x64.msi.sig`. Check it with
the OpenSSH that comes with Windows and
[`installer/update-signers`](installer/update-signers) from this repository:

```console
> cmd /c "ssh-keygen -Y verify -f update-signers -I syspilot -n syspilot-update -s SysPilot-<version>-x64.msi.sig < SysPilot-<version>-x64.msi"
Good "syspilot-update" signature for syspilot with ED25519 key SHA256:...
```

Every release is built from a signed tag in this repository, so you can also
[build it yourself](CONTRIBUTING.md).

## Use

The app has two levels. **Simple** shows the settings that are safe for anyone,
each explained in a sentence. **Advanced** adds the rest of the catalog, the
exact values behind each switch, fans, tuning, your own custom actions and the
history. *Show advanced settings*, in the title bar, switches between them.

| | |
| --- | --- |
| ![Privacy settings as switches](docs/images/privacy.png) | ![Sensors with the last minute as a line](docs/images/sensors.png) |

Besides the catalog's categories, the app has pages for power plans, sleep
and battery; time zone, clock, languages and keyboards; running processes and sensors; and, at
the Advanced level, fans and graphics card tuning. The
[user guide](docs/user-guide.md) describes each page.

The app speaks English, Português (Brasil), Español and Français. It follows
Windows' display language, or the one you pick in Settings.

To look around without changing anything, run `syspilot --demo` from
`C:\Program Files\SysPilot`: made-up data, no service, no administrator rights.

The command line, `syspilot-svc` in the same folder, reads everything the app
shows and changes your settings, from an elevated terminal:

```console
> syspilot-svc list
> syspilot-svc enable privacy.advertising-id
> syspilot-svc apply profile.toml
```

A profile is a TOML file that lists the settings to keep, and can add your own
registry values, services and commands. See
[the command line and profiles](docs/user-guide.md#the-command-line).

## Safety

SysPilot changes system settings. The catalog is conservative and sourced, and
almost every change can be put back, but you decide what to turn on: read what
a setting does and its side effects first, especially at the Advanced level.
Tuning a graphics card can make it unstable even with values its driver
accepts; start from the defaults and move in small steps
([tuning](docs/tuning.md#if-windows-stops)). To report a vulnerability, see
[SECURITY.md](SECURITY.md).

## Contribute

- [CONTRIBUTING.md](CONTRIBUTING.md): building, testing and releasing.
- [AGENTS.md](AGENTS.md): the short version, for coding agents.
- [docs/](docs/README.md): [architecture](docs/architecture/overview.md),
  [security model](docs/security-model.md), [decisions](docs/decisions.md),
  [writing a catalog entry](docs/tweak-catalog.md) and the
  [roadmap](docs/roadmap.md).

SysPilot is written in Rust. The privileged service and its workers are
separate from the app, which talks to the service over a local pipe and reads
sensor values from a read-only shared section. Anyone signed in can see the
state; only an elevated administrator can change anything or read the history
and custom actions.

## License

The executables and the hardware library are licensed under
[GPL-3.0-or-later](LICENSE). The reusable libraries (`proto`, `engine`,
`pawnio`, `resource`, `text`) and `xtask` are dual-licensed under
[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE). Third-party components are
listed in [THIRD-PARTY.md](THIRD-PARTY.md).
