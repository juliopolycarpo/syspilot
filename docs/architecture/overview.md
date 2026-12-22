# Architecture overview

SysPilot is split by privilege. A service does everything that needs rights,
with workers it starts for sensors, updates and tuning; an app shows state and
asks for changes, and a companion follows an update the app started. This page
describes the service side and the seams the app plugs into.

```
            signed-in user                      LocalSystem
  ┌───────────────────────────┐      ┌─────────────────────────────────┐
  │ syspilot (app)            │      │ syspilot-svc (service)          │
  │ syspilot-ctl <command>    │      │                                 │
  │                           │ pipe │  pipe threads ─┐                │
  │  Client ──────────────────┼──────┼─▶              ├─▶ event queue  │
  │                           │      │  registry      │        │       │
  │  SectionReader ◀──────────┼──────┼─ watches ──────┘        ▼       │
  │        shared memory      │      │  service controls   event loop  │
  └───────────────────────────┘      │                     │    │      │
                                     │              Enforcer   Hub     │
                                     │                 │        │      │
                                     └─────────────────┼────────┼──────┘
                                              registry, services,  sensors
                                              power, commands
```

## Crates

| Crate    | Depends on         | Role                                                              |
| -------- | ------------------ | ----------------------------------------------------------------- |
| `proto`  | —                  | Data contract, the pipe client, and the Win32 helpers both sides share (`proto::win`: handles, security descriptors, the data directory's path, HKLM reads). |
| `engine` | `proto`            | The enforcement state machine and its Win32 backends.             |
| `pawnio` | —                  | The PawnIO device interface.                                      |
| `hw`     | `proto`, `pawnio`  | Sensor providers and the hub that samples them; the tuning backends. |
| `sensors`| `proto`, `hw`     | The sensor worker: reads hardware on the service's behalf and, with the `fan-control` feature, follows fan curves. |
| `ctl`    | `proto`, `text` | Command parser and console client. Release client commands run in `syspilot-ctl.exe` under the caller's token. |
| `svc`    | `ctl`, `proto`, `engine`, `hw` | Event loop, pipe server, installer, command line. Uses `hw` only for the hub and to see whether the PawnIO driver is installed. |
| `update` | `proto`            | The updater: finds a new release, verifies its signature and hands it to Windows Installer, on the service's behalf. |
| `tune`   | `proto`, `hw`      | The tuner: reads and sets tuning values through a vendor's driver (`hw::tuning`), on the service's behalf. |
| `text`   | `proto`            | The text the app and the companion show, in every language they speak, and the choice of language ([decision 87](../decisions.md#87-ui-text-lives-in-a-compiled-syspilot-text-crate-with-exhaustive-language-tables)). The app and `syspilot-ctl` also take the English texts of the catalog from it, which the service does not carry ([decision 100](../decisions.md#100-the-service-carries-the-catalog-without-its-descriptions)). A release of the service never links it; a debug build does through `ctl`, whose commands it runs itself. |
| `ui`     | `proto`, `text`    | The desktop app. It links none of the privileged code.            |
| `companion` | `proto`, `text` | The update companion: follows an update the app started and opens the app again. |
| `resource` | —                | The version resource: each executable's build script writes it, its test reads it back ([decision 37](../decisions.md#37-every-executable-gets-its-version-resource-from-one-crate)). A build and development dependency only. |

`proto` is the only crate both sides link. If a change does not touch `proto`,
it cannot change what the app and the service say to each other.

## The service

`syspilot-svc` is one executable with three faces: the Windows service
(`service`, started by the service control manager), a console run for
development (`run`), and the command line. It handles `install`, `uninstall`,
`help` and `version` itself; a release build hands every client command to
`syspilot-ctl.exe` beside it ([decision
97](../decisions.md#97-keep-client-commands-out-of-the-resident-service)),
and a debug build runs them itself.

### One loop

All state belongs to one thread, the event loop in `svc/src/host.rs`. Everything
else only puts events on a queue:

- **Pipe threads** (`pipe.rs`). One listener and one thread per connection do
  the blocking pipe I/O. A request is forwarded with a reply channel; the thread
  writes the answer back. A client that stops reading stalls only its own
  thread. A watchdog thread closes a connection that sends no `Hello` within
  5 seconds; it has no timer while none is pending.
- **Registry watches** (`watch.rs`). Each watched key has an event handle armed
  with `RegNotifyChangeKeyValue` and a thread-pool wait. The pool multiplexes
  any number of handles on its own threads, so there is no 64-handle limit and
  no thread per key.
- **Service controls** (`service.rs`). Stop, session logon and logoff,
  suspend, resume and power status changes (plugged in, unplugged).

The loop waits on the queue's event handle with a timeout equal to the nearest
thing that is due: a contested retry, a paused watch, an `interval` trigger,
a tuning look, the limit of a sensor worker's probe, a clock sync tried again
after it failed, a retry of saved state that couldn't be read or written, the
next sensor sample, the daily update check, or the limit on an update being
installed. With
updates off and none of those, the timeout is infinite and the process does
not wake up at all.

### Core and host

`core.rs` holds the decisions and no Win32: catalog, profile, enforcer,
the power keeper (`power.rs`, the plans and settings of the Power page),
the time and language keeper (`region.rs`), and the memory management keeper
(`mmagent.rs`, the `Get-MMAgent` settings of the Performance page) behind
`handle(request, elevated) -> (response, effects)`. It is tested against a
fake operating system. The time and language keeper hands a user's language
settings to jobs (`region_job.rs`) that run Windows PowerShell as that user,
outside the event loop, and hear back through the event queue; the memory
management keeper does the same with `Get-MMAgent` and `Set-MMAgent` as
`LocalSystem` (`mmagent_job.rs`). `host.rs` is the Win32 shell around it: it routes
events, keeps watches in line with what the enforcer wants watched, opens
sensor providers when someone needs values and tells subscribers what changed.

### Data on disk

```
%ProgramData%\SysPilot\
  profile.toml          what is enabled, custom actions, logging, tuning and
                        power settings
  profile.rejected.toml a copy of a profile.toml that couldn't be used
  state\applied.toml    snapshots of every value before it was changed
  state\applied.rejected.toml  a copy of one that couldn't be used
  state\history.toml    recent enforcement events
  state\process-rules.state  the process rules and what they changed
  state\tuning-applying present from before tuning values are set until the
                        machine has run with them for a minute
  state\tuning-told.toml  the failure and the give-up of a tuned card last
                        told, so that a restart doesn't tell them again
  state\tuning-cards.toml  the keys last seen for each kind of card, to
                        notice identical cards that changed slots
  logs\                 sensor logs (CSV), readable by users
  updates\              a downloaded release and the log of installing it
```

Files are replaced atomically (write a sibling, rename over). The directory is
owned by Administrators with a protected ACL; see the
[security model](../security-model.md).

The catalog is not on disk. It is compiled into the service.

### Sensors

Sensor providers implement one trait (`hw::Provider`) and are grouped by a
`Hub`. They do not run in the service. While a client subscribed to sensor
values, the logger needs them or a fan curve is turned on, the service runs
the *sensor worker*
(`syspilot-sensors.exe`, crate `sensors`), which probes the machine, reports
what it found and then answers one sample request per second (one per
log interval while only the logger reads) over its
standard streams (`proto::worker`). The service publishes the values to a
read-only shared-memory section. The app reads the section directly, so a
live graph costs no pipe traffic. When the last interested party leaves, the
worker is told to exit and sampling stops.

The event loop never waits for a worker to probe the machine. A probe takes
about 70 ms on the reference machine (over a second until decision 58), and
nothing bounds it below the 20-second limit. A request that needs the result
(`Status`, `Sensors`, `SystemInfo`) is parked and answered when the report
arrives; drift is handled in the meantime. The loop does not poll for the
report: the thread
that reads the worker's output queues a `LookEnded` event when the report
arrives or the worker ends, and a worker that never reports is given up on
by a timer set for its 20-second limit. A `Status` also waits for the
tuner's first look, which ends with its own `TuningFinished` event. A worker
started for a client that has left before it reported is not cut short: it
ends when it reports (or at its time limit), because the loop lets go of what
a look kept ready whenever nobody wants it.

The split keeps the resident service small (see the
[overhead budget](overhead.md)) and keeps its event loop out of reach of a
bus or driver that stalls: a worker that does not answer within 750 ms is
dropped, its sensors read nothing, and a new worker is started in the
background after 5 s (doubling up to a minute if that one fails too). The
dropped worker gets 2 s to exit before it is terminated. One stuck in a driver
call can outlast that; the loop doesn't wait for it, and no new worker starts
until it is gone (decision 83).

Whether the PawnIO driver is installed is checked on every status request, so
installing it while the service runs is picked up without a restart.

### Fans

Fan curves run in the worker, next to the registers, and only in a build with
the `fan-control` feature (both `syspilot-svc` and `syspilot-sensors`; releases
have neither). The service never touches a fan register. It does three things:

- It hands the profile's enabled curves to the live worker, and to each worker
  that replaces it, and forwards sleep and wake. With no enabled curve it
  sends one empty plan (so a worker hands back what a crash left in manual
  mode), keeps no worker running for the fans and the process stays as idle
  as before. A board the worker found read-only keeps none either.
- It merges the board's layout (from the worker's probe), the profile's curves
  and the controller's reports into `ServiceStatus.fans`, and tells subscribers
  when a channel's phase, problem or rounded target changes.
- It gives the worker a directory in its protected data directory
  (`state\`) for the saved BIOS registers, which survive a crash.

The worker decides whether control is allowed (the board catalog compiled
into it, the SMBIOS name, the Super I/O chip, PawnIO), opens a fan bus only
from a validated entry, steps the curves from the samples and by itself every
two seconds if the service stalls, and hands the fans back to the BIOS when
its input closes, on a panic, on sleep and on a new plan. The reasoning is in
decision 18, the registers and the rules in the
[research note](../research/fan-control.md) and the profile format in
[fan curves](../fan-curves.md).

### Updates

The service decides when to look for a new release and whether to install it
(`svc/src/updates.rs`, a state machine driven by the profile's `updates`
mode, the daily timer and whether an app is connected). The work is done by
`syspilot-update.exe` (crate `update`), started for one job: it asks GitHub
for the newest release, and to install it downloads the package into
`updates\`, verifies its signature against the keys compiled into it and
starts Windows Installer, which stops the service, replaces the files and
starts it again. A job has a time limit, 5 minutes for a look and 2 hours for
an installation; one that runs past it is ended and fails, and only the updater
is ended, never Windows Installer (decision 50). The reasoning is in decisions
19 and 20 and what a release must get past is in the
[security model](../security-model.md#updates).

An update the user starts from the app is followed by
`syspilot-companion.exe` (crate `companion`, decision 22). The app starts it
from a copy in `companion\` in the data directory and closes; the companion
shows the update's steps, watches the pipe and Windows Installer
(`companion/src/watch.rs`, a state machine over what it sees), and opens the
app again once the new version answers and the installation is done. What
the window shows is data (`screen.rs`, laid out by `layout.rs`); `window.rs`
draws it with Direct2D on Mica (`paint.rs`) in the app's theme
(`theme.rs`), `access.rs` hands it to screen readers, and `dialog.rs` shows
the same screens in a task dialog when the window cannot be made.

### Tuning

The service decides when the tunable devices are looked at and when a
profile's setting is applied (`svc/src/tuning.rs`, a state machine driven by
the settings, service start, wake, logon and "apply again"). The work is done
by `syspilot-tune.exe` (crate `tune`), started for one job: it loads the
vendor's library, reports every device with its controls and, when the job
says so, sets values or puts the driver's defaults back
(`hw::tuning`, one backend per vendor interface behind the `TuningBackend`
trait). With no setting in effect and no app connected, no tuner runs. The
reasoning is in decision 21, the rules in [tuning](../tuning.md).

## Instances

Every name the service uses (service name, pipe, shared-memory section, data
directory) derives from an *instance* name. The product is the instance
`SysPilot`. Tests and development use other names (`--instance SysPilot-Test`),
which is what lets the end-to-end tests install a real service next to an
installed product without touching it.
