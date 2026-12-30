# Decisions

Choices that were not obvious, newest last. Each entry says what was decided,
why, and what was given up. An entry is never edited to say something else; a
later entry supersedes it.

## 1. Two processes, one contract crate

**Decision.** A LocalSystem service does all privileged work. The app runs as
the user and links only `proto`.

**Why.** The app is large, draws untrusted text and will change often. Keeping
it unprivileged means a bug in it cannot change the system. A single shared
crate makes the boundary reviewable in one place.

**Cost.** Everything the app shows crosses a pipe.

## 2. Rust, no async runtime, four dependencies in the service

**Decision.** The service uses threads and blocking Win32 calls. It depends on
`windows-sys` directly, and on `serde`, `toml` and `postcard` through `proto`
and `engine`.

**Why.** The workload is a handful of clients and a few dozen handles. An async
runtime would add size and background threads for no benefit, and the
[overhead budget](architecture/overhead.md) is a requirement.

**Cost.** One thread per client connection. Connections are capped at 32.

## 3. Windows built-ins only, no WMI or child processes for built-in work

**Decision.** Registry, service, power and sensor access use the Win32 APIs
directly. The service starts a process only for a `command` action.

**Why.** WMI and COM pull in megabytes of working set and their own threads.
Shelling out to `reg.exe` or `powercfg.exe` is slow, locale-dependent and hard
to make safe.

## 4. All drift detection goes through registry notifications

**Decision.** Service start types and power settings are watched through the
registry keys that store them, with the same mechanism as registry values.

**Why.** One mechanism, no polling, no per-kind watcher. The alternative
(service change notifications, power setting callbacks) covers less and needs
three code paths.

**Cost.** A power-scheme change notifies for the whole schemes subtree, so the
engine re-checks all power actions when any power setting changes.

## 5. The catalog is compiled into the service

**Decision.** `catalog/tweaks/*.toml` is embedded with `include_str!`.

**Why.** What the service may change as LocalSystem should be fixed by the
binary. A catalog on disk would be one more file whose ACL has to be right, and
one more thing that can be out of sync with the engine.

**Cost.** A catalog change needs a new release. Custom actions cover the gap.

## 6. Reading the profile and the history requires elevation

**Decision.** `Profile` and `History` are privileged requests, like the ones
that write.

**Why.** Custom actions can contain command lines and paths, and the history
is a record of what changed on the machine. Neither is a standard user's
business on a shared PC.

**Cost.** The app, running unelevated, can show states but not custom action
titles until the user elevates.

## 7. The pipe is open to authenticated users, not to the interactive group

**Decision.** The pipe and the sensor section grant read access to
Authenticated Users, and the pipe rejects remote clients.

**Why.** Granting only Interactive would be tighter, but processes in a
service session (continuous integration, scheduled diagnostics) could then not
read status at all, and the end-to-end tests could not run in CI. What these
callers can reach is read-only and not sensitive.

The section outlives its writer when a reader keeps it open; decision 80 says
what the service does then.

## 8. Test instances are a first-class concept

**Decision.** Every external name derives from an instance name; the product
is the instance `SysPilot`.

**Why.** The end-to-end tests install a real service and talk over a real
pipe. With instances they can do that next to an installed product, and a
developer can run a console instance without touching the service.

**Cost.** The product-only rule (install from Program Files) has to be keyed on
the instance name.

## 9. Explicit owner on the data directory

**Decision.** The data directory is created owned by Administrators, and an
existing directory with any other owner is refused.

**Why.** See the [security model](security-model.md#the-data-directory). Found
by a test: a directory created by an elevated administrator is owned by the
user, not by Administrators, so the ownership check rejected the service's own
directory on the second start.

## 10. The installer is `syspilot-svc install` plus a script

**Decision.** The executable registers itself in place. Copying files into
Program Files is a PowerShell script's job.

**Why.** No installer framework to depend on or to trust, and the service
registration logic is tested like everything else.

**Cost.** No Add/Remove Programs entry until the script writes one.

*The script half is superseded by 19; the executable still registers itself.*

## 11. Slint for the app

**Decision.** The desktop app uses Slint with the Fluent style.

**Why.** Compared in [research/ui-toolkits.md](research/ui-toolkits.md): small
self-contained binaries, no runtime to install, and views can be rendered
headless for review.

**Cost.** Slint's free licence for this use is GPLv3, which fixes the licence
of the app and the service.

*Superseded by 15.*

## 12. No hardware writes in version 1

**Decision.** Version 1 reads sensors and never writes to hardware. Fan control
code is behind a cargo feature that release builds do not enable.

**Why.** A wrong write to a Super I/O chip or an embedded controller can stop
fans or hang a machine. That needs validation per board, which a first release
cannot claim.

*Narrowed by 21 for values set through a vendor's driver.*

## 13. PawnIO is detected, never distributed

**Decision.** SysPilot does not ship or install the driver. It detects it,
shows which features need it and links to its official page.

**Why.** Installing a kernel driver is the user's decision and the driver has
its own signed installer and update path.

## 14. Conventional Commits, signed and signed off

**Decision.** Commits follow Conventional Commits, are SSH-signed and carry a
DCO sign-off. Changes land by fast-forward, so every commit on `main` is signed
by its author.

## 15. windows-reactor (WinUI 3) for the app

**Decision.** The desktop app uses `windows-reactor` with a self-contained
Windows App SDK runtime. This supersedes decision 11.

**Why.** The owner asked for it, and a spike showed that every gate holds on
a real machine: elevated, unpackaged, nothing to install, talking to the
service ([research/ui-toolkits.md](research/ui-toolkits.md)). Real WinUI
controls bring the Windows look, text rendering, keyboard behaviour and
accessibility tree for free.

**Cost.** About 65 MB of runtime files next to the app executable (64 MB
with runtime 2.4.0, 65 MB with 2.6.4); the service does not load them. The
toolkit is a preview, so its version is pinned and a new release may need
view changes. Building for the first time needs
network access to fetch the runtime packages. Screenshots for the visual
review need an interactive desktop.

**Licence.** The toolkit no longer dictates one (Slint's free option was
GPLv3). The app and the service stay GPL-3.0-or-later by choice.

## 16. Sensors are read by a worker process

**Decision.** The service does not read hardware. A separate executable,
`syspilot-sensors.exe`, does it while values are wanted and exits afterwards.

**Why.** Measured on the reference machine: adding the first Windows
performance counter costs 6.7 MB of private memory, which is not returned when
the counter is closed, and takes 1.1 s. In the service that would break the
5 MB budget for good after the app was opened once, and would stall the event
loop that enforces settings. In a worker both costs end with the worker. It
also means a hung SMBus transaction or driver call cannot hang the service,
and the service executable carries no hardware code.

**Cost.** A second executable to ship, a small protocol between the two, and
about 1.2 s before the first values appear after the app opens. The service
still waits for the worker's report when it starts one; making that wait
asynchronous is left for later.

*The counter cost in the Why, and the 1.2 s, are gone since 58. The worker
stays for the other reasons.*

## 17. What a build downloads, and where it puts it

**Decision.** Beyond crates, a build fetches two things, both pinned and
neither committed:

| What | Fetched by | Lands in |
| ---- | ---------- | -------- |
| Windows App SDK runtime 2.6.4 and the WebView2 projection (NuGet packages) | the app's build script, through `windows-reactor-setup` | `%LOCALAPPDATA%\windows-reactor-setup` (a per-user cache), then copied next to `syspilot.exe` in `target` |
| The PawnIO.Modules release, checked by SHA-256 | `cargo xtask fetch-modules` | `pawnio-modules\` in the repository root (ignored by git) |

**Why.** The runtime ships with the app so that nothing has to be installed
on the user's machine (decision 15); the modules are someone else's signed
LGPL files (decision 13). Listing them here is the whole inventory: building
SysPilot installs no program, driver, service or system-wide component.
Deleting the two directories undoes it.

## 18. Fan curves run in the worker, behind a feature

**Decision.** The curves of a profile are followed by the sensor worker, not by
the service, and only in a build with the `fan-control` cargo feature, which
is off by default and in every release. The feature exists in each executable
that takes part: `syspilot-sensors/fan-control` for the worker that writes
and `syspilot-svc/fan-control` for the service that accepts curves, which
also enables `syspilot-hw/fan-control`. The service sends the enabled curves
and forwards sleep and wake. The worker decides whether a board may be
controlled, steps the curves from its own sensor samples and hands every fan
back to the BIOS when its input closes. This builds on decision 12; it does
not lift it. No board is validated, so no build writes to a fan.

**Why.** The worker already sits next to the registers and reads the
sensors, so a step needs no round trip. The end of its input, which is what a
stopped or crashed service looks like, is a dead-man's switch that the service
itself could not provide: a crashed service cannot restore anything, a worker
whose pipe closed can. The worker can also step by itself if the service
stalls, and the panic hook that restores the fans belongs to the process that
holds the controller (the release profile aborts on panic). The service
stays free of hardware code, as decision 16 asked, and idle: with no enabled
curve it keeps no worker and samples nothing. Its first plan goes out even
with no curve, so that whichever worker runs hands back the channels a crash
left in manual mode.

**Cost.** The control loop lives in the process the service may replace when
it misses a sample, so a replaced worker has to give the fans back in the
two seconds it gets before it is killed, and a killed one leaves the chip at
its last duty until the next session restores the saved registers from a file.
That file, `fan-originals.toml` in the protected state directory, is the one
record of the BIOS mode, so it is written atomically before the first write
and never overwritten when it does not parse. A hung hardware read in the
worker is not covered by its two-second step. A build that follows curves
needs both features, and a worker built without it reports the board as not
controllable, so a half-enabled build shows "not in this build" and writes
nothing. Protocol version 2 adds the fan status.

## 19. A Windows Installer package, built with WiX

**Decision.** A release is one `.msi`, built from `installer/syspilot.wxs` with
the WiX toolset (version 5, pinned). It replaces the install and uninstall
scripts of decision 10. Windows Installer owns the files, the shortcut, the
Installed apps entry, stopping and starting the service around a file change,
and rollback. The service executable still registers itself (`install`) and
still restores every setting and removes its data when the product is removed
(`uninstall`); the package runs those two commands and nothing else of its own.

**Why.** An update that nobody watches has to be undone when it fails halfway,
and a transaction with rollback is what Windows Installer is. It installs
without any window, which the updater needs (decision 20), and a package is
what `winget` and administrators expect. The alternatives were measured against
that: a script cannot roll back; a self-written package writer would be a large
piece of installer code to trust; MSIX needs a certificate a new project cannot
get and restricts services.

**Cost.** Building a release needs the .NET SDK and the WiX tool, a build-time
dependency outside cargo; the package script installs the pinned tool when it
is missing. The WiX utility extension's custom action library is embedded in
the package (it closes the app before files are replaced). A script-installed
0.1.x is taken over by installing the package over it: its two scripts and its
own Installed apps entry are removed.

## 20. Updates: the service decides when, an updater does it, a key decides what

**Decision.** The service looks for a new release once a day (ten minutes
after it starts, then every 24 hours) unless the profile says `updates =
"off"`. The default, `notify`, only tells the app; `automatic` installs while
no app is connected. Looking and installing are done by a separate executable,
`syspilot-update.exe`, which the service starts for one job and which prints
one line (`proto::update`). A release is installed only if the package carries
an OpenSSH signature (`ssh-keygen -Y sign`, Ed25519, namespace
`syspilot-update`) from a key in `installer/update-signers`, which is compiled
into the updater. The signing key is the maintainer's, held in an SSH agent,
and never given to the build: CI makes a draft release, `cargo xtask sign-release`
signs it, and publishing it is what offers it.

**Why.** The service runs as LocalSystem, so it can replace itself with no
prompt, which is the least a user can be asked to do. The same fact makes the
updater the most dangerous code in the product, hence the shape: no network
code in the resident process (it would also cost memory, see the overhead
budget); the bytes from the network are a hint until a signature from a pinned
key has been verified over the whole package; a checksum from the same server
would prove nothing. An SSH signature because the maintainer already keeps SSH
keys in an agent that asks before each use, and because anyone can check a
download with stock OpenSSH. The release tag is not trusted either: after the
signature, the package's own version must be the one the tag named, and
Windows Installer refuses an older package on top of that. An unsigned release
is not offered at all, so publishing before signing is harmless. Only the
installed product updates itself; a console run or a test instance reports
that it does not.

**Cost.** One wake-up a day in a process that otherwise has none, and one more
executable to ship (0.3 MB). One dependency, `ed25519-compact` (MIT, no
dependencies of its own), in the updater only: Windows has no Ed25519 before
Windows 11, so it cannot be a system call. A release needs the maintainer at a
machine with the key. Losing the key strands every installed copy on its
version, so a second key should be listed before the first is ever needed.
Protocol version 3 adds the update mode, status and requests.

## 21. Tuning goes through the vendor's driver, in a tuner process

**Decision.** SysPilot sets power limits, clocks, voltages and fan bounds of a
device only through the interface its own driver offers for that, today AMD's
ADL (Overdrive N, the Radeon RX 400 and RX 500 series). It is in every build,
with no cargo feature in front of it. The profile holds one setting per
device: the device is held at the driver's defaults plus the values listed,
and turning the setting off puts the defaults back. A separate executable,
`syspilot-tune.exe`, does the reading and the writing; the service starts it
for one job and decides when ([tuning.md](tuning.md)). This narrows decision
12: SysPilot still writes no register of its own accord, and fan curves stay
behind their feature (decision 18). What the service does to a device on its
own, setting values again after a restart, a wake or a sign-in, giving up or
holding back, and a failure, is a line in the history under the ID
`tuning:<device key>`, which no entry can have. What the user saves or asks for
again is not: the Tuning page shows it.

**Why.** Decision 12 is about writes nobody validated: a wrong byte to a Super
I/O chip can stop a fan. A driver interface is the opposite case. The vendor
publishes it for this purpose, its own tuning tool uses it, the driver states
the range of every value and refuses what the device cannot take, and the
values last only until the driver or the machine restarts. So the risk left is
the one the vendor's tool has too: a clock or a voltage inside the range that
this particular device does not hold. That is handled where it shows: the app
asks before such values take effect, and a mark on disk keeps the service from
setting them again after a restart that was not a normal shutdown.

A separate process for the reasons of decisions 16 and 20: the resident
service loads no vendor library (ADL alone maps several megabytes), and a
driver call that hangs is ended by ending the tuner. One job per start,
because tuning is rare: a setting is applied after a start, a wake, a logon or
a change, checked a few times, and then left alone until the next of those.

**Cost.** A third helper executable (0.3 MB) and 70 KB in the service.
Nothing holds a value in place between the checks: what another tool writes
minutes after a logon stays until the next trigger or until the user opens
the Tuning page. Two tools setting the same values fight; SysPilot gives up
after three tries and says so. Devices are
recognised by PCI device ID and bus number, so a card moved to another slot is
a new device. Protocol version 4 adds the tuning settings, status and
requests.

## 22. An update the user starts is followed by a companion window

**Decision.** When the user picks "Update now" and the service takes the
request, the app starts `syspilot-companion.exe` and closes. The companion
shows the three steps of an update as a checklist, and a progress bar that
creeps forward within each step, in a window it draws itself with Direct2D
and DirectWrite: Mica where Windows has it, the app's light or dark theme
(handed over with `--theme`) and accent, the system's colours under a
contrast theme, and UI Automation for screen readers. The Windows task
dialog stays in reserve for when that window cannot be made. It follows the
update by looking, every
half second, at what answers on the service's pipe and whether Windows
Installer's `_MSIExecute` mutex exists (decision 68). Once a new version answers and
Windows Installer is done, it opens the app again; when the update stops on
the way, it says why and offers to open the app, which shows the update's
state. It runs from a copy in `companion\` in the data directory, made by the
app from the one installed next to it.

**Why.** Windows Installer closes the app to replace its files, so an update
that left the app open ended with the window vanishing and nothing to say
whether the update worked or when to come back. Closing first, and handing
over to a window that outlives the installation, turns that into something
the user can follow. The companion uses no toolkit: the app's toolkit
runtime is among the files being replaced, and a process holding one of them
would make Windows Installer leave the update for a restart. That is also
why it runs from a copy outside the installation folder. The copy's folder
is the data directory's, which only SYSTEM and administrators can write,
because the companion inherits the app's elevated token and starts the app
with it, without a second prompt. Direct2D, DirectWrite and DWM are part of
Windows, so drawing the window adds no file to ship, and the window looks
like the app it takes over from, which a task dialog, light in a dark theme
and without Mica, did not. Nothing reports how far a download or an
installation is, so the bar cannot be exact; a bar that creeps toward each
step's end, never past it, still shows that the update is moving.

**Cost.** One more executable to ship (0.55 MB), and one copy of it in the
data directory. Its window is about 2,000 lines of Win32, Direct2D and UI
Automation that a task dialog gave for free, and Direct2D adds about 15 MB of
memory while it is open. The companion knows the update only from outside:
it takes the old version answering again after the service went away as a
rollback, and gives up after the limits the service also keeps (30
minutes), or two minutes of a service that does not come back. It changes
nothing, so closing
it leaves the update to finish on its own, as before. Automatic updates are
installed while no app is open and need no companion.

## 23. Power options are the user's values, kept only on request

**Decision.** The Power page sets power plans, their settings, hibernation
and fast startup directly, outside the enforcer. Each change happens once.
A box at the top of the page, *Keep these settings*, stores them in the
profile's `power` section; the service then puts them back at start, on wake
and when the power keys change, and holds back after three restores in a
minute until the next start or wake, as the enforcer does with a contested
entry. Unchecking it forgets
the stored values and changes nothing. A plan can be chosen for each power
source; the service switches to it when the PC is plugged in or unplugged,
whether or not the rest is kept. The catalog's power tweaks move to a `power`
category shown on the same page, and the fast startup tweak is retired in
favour of the switch: a profile that enabled it keeps fast startup off
through the power settings. What the service does on its own here, switching
plans with the power source, putting settings back, holding them back and a
failure while doing so, is a line in the history under the ID `power`, which
no entry can have. What the user changes on the page is not: the page shows it.

**Why.** A catalog entry has two states, the one it sets and the one it found,
and turning it off puts the second back. Power settings are not like that:
a screen timeout has as many values as the user wants, and "the value before
SysPilot" means nothing after the user picked three in a row. Enforcing them
also isn't what everyone wants: a laptop user who changes the plan from the
battery flyout expects it to stay changed. Hence direct changes, with keeping
as a choice. The plans and their settings go through powrprof, as decision 3
asks, and every plan is reachable, not only the active one, which a catalog
action is limited to.

**Cost.** A second, smaller keeper next to the enforcer, with its own contest
rule. The service reads every plan's settings for each status request, about
a hundred powrprof calls. The power source change event also fires for every
battery percentage step; it is ignored unless the source changed. Console
runs get no power events, so they do not switch plans when the source
changes. Protocol version 5 adds the power settings, status and requests.

## 24. Edge settings are catalog entries on a page of their own

**Decision.** Microsoft Edge gets an `edge` catalog category and a page in
the pane. Each entry sets one of Edge's mandatory machine policies, under
`HKLM\SOFTWARE\Policies\Microsoft\Edge`, and cites its page in Edge's policy
reference. A new optional `section` field groups the entries under headings
(sync and sign-in, tracking prevention, Copilot and sidebar, and so on); any
category may use it, Edge entries must. A setting with several values gets an
entry for the one choice worth enforcing: strict tracking prevention, required
diagnostic data only. The default search engine, the Copilot button in the
toolbar and the Copilot policies for work or school profiles are left out:
Edge honors the first only on a managed PC and the others only for Entra ID
profiles, so on a home PC they would do nothing.

**Why.** Edge's policies are documented values with an on and an off, which
is what the catalog and the enforcer already handle, reverts included. The
page is about one app rather than one concern, because that is where a user
looks for Edge's settings; spreading them over Privacy and Performance would
hide them among Windows' own. Sections keep a page of about twenty-five
switches readable without a page type of its own.

**Cost.** While any policy is set, Edge says that it's managed by an
organization and locks the setting, which the page tells the user. Protocol
version 6 adds the category and `Tweak.section`.

Since decision 101 a setting with several values worth keeping offers them as
choices, and tracking prevention has all of its levels.

## 25. Time and language are the user's values, set as the user, kept on request

**Decision.** A Time and language page sets the time zone, whether Windows
sets the zone and the time itself, and the signed-in user's languages,
keyboards, default keyboard, display language, regional format and country or
region. As with the power options (decision 23), each change is made once, and
*Keep these settings* stores the values in the profile's `region` section:
the machine's values, and per user, by SID, the language settings of whoever
ticked it or changed one since. The service then puts them back at start, on
wake, when the user signs in and when their keys change, and holds back after
three restores in a minute. A second box, *Sync the clock after applying*,
makes the service start the Windows Time service and run `w32tm /resync` at
start, on wake, on "apply again", after each change made on the page (once
that change's own job is done) and after a time setting is put back, kept or
not. A sync the service started on its own is tried three more times, a
minute or more apart, when it fails, since the network may not be up yet.
The history lines are under the ID `region`.

The time settings go through documented interfaces from the service:
`SetDynamicTimeZoneInformation`, the start type of the `tzautoupdate` service
for the automatic time zone, and the Windows Time service's `Type` parameter
(`NTP` or `NoSync`) for the automatic time. A user's language settings have
no API for another user: the service runs Windows PowerShell as that user, in
their session, with the International module's cmdlets
(`Set-WinUserLanguageList`, `Set-WinDefaultInputMethodOverride`,
`Set-WinUILanguageOverride`, `Set-Culture`, `Set-WinHomeLocation`), passing a
script it builds from validated values through `-EncodedCommand`. It reads the
same settings from the user's hive to tell whether they changed, and only
starts a job for the parts that differ. Jobs run one at a time on a thread of
their own; key changes of a user whose job runs are ignored, so that the job
doesn't count as something else changing the settings, and the end of the
user's last job is followed by one look at them (decision 55). The page's
requests carry who asks: the pipe server impersonates the client once per
connection to read its SID. The lists the page picks from (time zones,
languages, keyboards, countries) need no privilege, so the app reads them
itself and the service carries no code for them.

Spelling (autocorrect, highlighting, text suggestions and the space after
one) and two Windows Time settings are catalog entries in a `region` category
on the same page: they are documented policy and service values with an on
and an off. "Correct a far-off clock from secure connections" turns on Secure
Time Seeding; "Correct the clock however far off it is" lifts the 15-hour
limit on phase corrections, at the risk the entry names.

**Why.** The settings that get lost when another operating system, a program
or a BIOS reset changes them are the user's own, with as many values as
Windows has languages; enforcing "what was there before" means nothing, as
for power. Linux keeps the hardware clock in UTC and Windows in local time,
so a dual-boot PC comes back hours off; syncing after start fixes that
without `RealTimeIsUniversal`, which no Microsoft page documents and which is
a [custom recipe](custom-recipes.md#keep-the-hardware-clock-in-utc) instead.
A BIOS reset puts the clock years back, past the 15-hour limit outside a
domain: that is what the two Windows Time entries are for. Past the limit,
`w32tm /resync` still ends with 0 and the clock stays as it is; Windows only
logs event 34 from the Time-Service. So after a sync the service looks for
that event within the last *limit* seconds of the clock: a refusal leaves the
clock as it was, and any correction since would have moved it past that
window. Found, the sync is a failure that names the "however far off" entry,
and it isn't tried again. `w32tm /resync /force` makes the correction anyway,
but Microsoft doesn't document it, so the service doesn't use it. Running the cmdlets as the user is what
Microsoft documents for these settings, and they do what Settings does,
including the parts the registry alone doesn't (the input profiles that
Windows loads at sign-in).

**Cost.** A third keeper next to the enforcer and the power one. A user's
change takes a PowerShell start, about a second, and can only be made while
they are signed in; settings kept for someone who isn't are put back when
they sign in. The settings belong to the account that runs the app elevated:
with an administrator's credentials typed in for a standard user, it is the
administrator's. The display language changes at the next sign-in. Protocol
version 7 adds the `region` category, `Profile.region`,
`ServiceStatus.region` and the two requests. The service grows by about
120 KB; decision 26 keeps it within its budget.

## 26. The service is built with `opt-level = "z"`

**Decision.** `syspilot-svc`, `proto` and `engine` are built with
`opt-level = "z"` in release, instead of `"s"`. So are `toml`, `toml_parser`
and `winnow`, the TOML parser (see "The parser" below). The other
dependencies they share with the other executables keep the default.

**Why.** The time and language keeper (decision 25) adds about 120 KB to the
service: the profile's `region` section and its TOML parsing (about 26 KB),
the keeper's restore and hold-back logic (about 29 KB), the per-user jobs and
hive reads (about 16 KB), and its strings. Its pick lists were moved to the
app, which saved 42 KB, but the service was still 1,643,520 bytes against the
1.5 MB budget (1,572,864). `"z"` brings it to 1,528,832 bytes. Raising the
budget instead would have given up the requirement; putting the keeper in a
worker would move the jobs but not the profile, the status or the watches.

**Cost.** `"z"` gives up some loop vectorisation and inlining. Nothing in the
service is on a hot path: it waits on handles almost all the time, and the
work it does on an event takes microseconds. 44 KB of headroom was left
then; `docs/architecture/overhead.md` has the size since. The next feature in
the service has to pay for itself or move work into a worker.

**The parser.** By 2026-12-01 the headroom was down to 1,536 bytes (CI,
`main` at `6987945`). The map of the link shows `toml` and `toml_parser` as
283 KB of the service's code, more than any other dependency, with `winnow`
inlined into them. Building those three for `"z"` takes
`cargo build --release -p syspilot-svc` from 1,575,424 to 1,500,672 bytes
(74,752 less): `toml` and `toml_parser` give 69,632 and `winnow` another
5,120. CI builds it at 1,502,720 bytes instead of 1,571,328, which leaves
70,144 under the budget. The rest of what the service links (`serde`,
`serde_core`, `postcard`, `cobs`, `serde_spanned`, `toml_datetime`,
`toml_writer`) gave 512 bytes more together, so they stayed at the default
until decision 99.
`syspilot-hw` is not on the list: the service links about 1 KB of it, and the
sensor worker samples through it.

A package override applies to every executable that links the crate, so the
app gets it as well. The cost is parse time: the built-in catalog (119
entries, 126 KB) takes 3.9 ms instead of 2.2 ms (median of 300 parses), and a
small profile parses and writes in 58 µs instead of 39 µs. The service
parses the catalog once, at start, and reads or writes the profile and its
state files only when they change; the app parses TOML for `--demo` and a
few lines of preferences; the sensor worker parses the 1.3 KB board catalog
once as it starts, and with `fan-control` again each time it opens a fan
session. Nothing parses on a timer.

## 27. The power plans are listed until two walks agree

**Decision.** `WinPowerOptions::plan_guids` walks the plans with
`PowerEnumerate` until two walks in a row list the same GUIDs in the same
order, up to five walks; `plans` reads the names once, for the plans they
agree on. A walk that fails counts as one that disagrees. When no two agree,
the listing fails.

**Why.** `PowerEnumerate` goes by index. A plan deleted during a walk shifts
the ones after it, so a plan that still exists can be missed (#139). The
enforcer acts on one listing: `forget_deleted_plans` drops the units of a
plan it doesn't see without reverting them, which loses that plan's
originals. A walk that missed a plan holds the deleted plan's GUID, which no
later walk can hold, so two walks that agree missed nothing. Windows has no
call that lists the plans at once, and no lock against a user deleting one.

**Cost.** Every listing takes at least two walks of a handful of
`PowerEnumerate` calls each. A listing that fails is already read as "the
plans are unknown": the units stay and the next reconcile lists again.

## 28. A plan that already holds the tweak has no known original

**Decision.** When a power plan gets its first unit for an action, already
holds the value the action writes, and other plans had units of that action
before the pass began, the unit is marked `original-unknown`. The snapshot
still holds what was read, which is the tweaked value. Turning the entry off
writes nothing to that plan, drops the unit and adds a line to the history of
kind Failed: "Could not revert ... in plan X: the plan already had this value
when SysPilot first saw it, so its own value is unknown. It keeps whatever it
holds now." A plan that is the first to get a unit, or gets it in the same
pass as the others, is read as before. The field is stored only when set.

**Why.** A plan copied outside SysPilot (`powercfg /duplicatescheme`, Control
Panel) from a tweaked plan holds the tweaked value, and the first read took
it as the plan's original: turning the tweak off wrote it back and left the
copy tweaked for good, with no word (#114). Copies made through SysPilot
take the source's unit instead (`adopt_plan_copy`); nothing can say which
plan an outside copy came from, so borrowing another plan's original would
be a guess. Windows has defaults for its built-in schemes only (the
`PowerRead*DefaultIndex` calls take a scheme personality, not a plan), and
the engine reads none, so a default can't be offered either. The unit is
dropped because retrying the revert would fail the same way forever.

**Cost.** A plan that is genuinely at the tweaked value when it first gets a
unit in a later pass (created outside SysPilot, or its unit lost) is read as
unknown too, and keeps that value on revert, which is what it held. An older
service reading the file ignores the field and reverts the snapshot, the
tweaked value: the behaviour it always had. The check for a plan missed by a
listing (#114, second case) needs no change here: decision 27 already
refuses a listing two walks don't agree on, and if a unit were lost anyway,
the plan's next unit lands in this rule.

## 29. A Radeon library that won't open is reported only beside an AMD adapter

**Decision.** `system_backends` treats a missing `atiadlxx.dll` as no
backend: the loader says so with `ERROR_MOD_NOT_FOUND` or
`ERROR_FILE_NOT_FOUND`. Any other failure to load it (another loader error,
a missing function, a failed `ADL2_Main_Control_Create`) becomes a backend
whose listing fails with the error text, which reaches the report's problem,
but only when the machine has a hardware display adapter whose driver entry
has PCI vendor 0x1002. The adapters are the ones the graphics kernel lists
now, joined to the display class entry by name for the vendor in
`MatchingDeviceId`. Without one, the failure is dropped.

**Why.** Before, every load error looked like no driver, so a library that was
there and unusable gave the Tuning page no card and no reason (#157). That
fix left the loader's own errors out: `LoadLibraryExW` returning null was
still no driver, whatever `GetLastError` said (#301). Always reporting a
failure would put a problem the user can't act on on every PC that once had
a Radeon card: the library stays in System32 after the card is gone, and
opening a context without a card is likely to fail. Whether the library
returns an error code without a card was not checked on hardware, so the
rule doesn't depend on it.

**Cost.** An APU with AMD graphics counts as an AMD adapter, so a PC with
one and a broken library shows a problem even though the library only drives
discrete cards. The check reads the registry and the graphics kernel, but
only after a load failure. A library whose own dependency is missing fails
with `ERROR_MOD_NOT_FOUND` too, so it is still taken for no driver: the code
doesn't tell the two apart.

## 30. A connection has five seconds to send its Hello

**Decision.** A pipe connection that has not delivered a complete `Hello`
frame within 5 seconds is closed and its slot freed. One watchdog thread,
owned by the pipe listener, keeps the connections still in their handshake
with their limits. It sleeps until the nearest limit, waits without a timeout
while none is pending, and ends a late connection's read with `CancelIoEx`.
A connection takes its entry off, under the watchdog's lock, as soon as its
first frame is read and before its handle can close. The cancel is repeated
every 50 ms until then, because one that lands before the connection's thread
has entered its read is lost. After the handshake nothing limits a
connection: subscribers stay connected for hours.

**Why.** Any signed-in user may connect, `listen` serves at most 32
connections, and `serve` began with a read that had no limit. A program that
opened 32 connections and sent nothing kept every client out, the app and an
administrator alike, until it exited (#152). The pipe is opened for
synchronous I/O, so the read can't time out by itself. Overlapped I/O for the
first read only would need a second handle mode, and one timer thread per
connection would double the threads at the limit. The event loop is not
involved and keeps its infinite idle wait.

**Cost.** One extra thread in the service, idle except while a handshake is
pending. A client that takes more than 5 seconds to send `Hello` is refused;
the app sends it at once. The release build of `syspilot-svc.exe` grew by
3,584 bytes with this and the end-of-look event together, to 1,565,184
against the 1,572,864 byte budget.

**After the handshake.** A client that completed `Hello` on every slot and
then stayed silent would hold them all, and nothing times that out: a
subscriber is silent for hours by design. One account therefore holds at
most 16 connections, half of the slots; the next is refused with a reason.
The account is the client's SID; clients whose account can't be read share
one allowance (of 16 in this version, of 4 since decision 52). An app window
holds one connection for its events and opens one more per load and per
change, so 16 is far above real use. This adds 1,024 bytes (1,569,792 in
all). The first version counted the seats after `Hello`, which left the silent
connections uncounted; decision 52 counts them from the moment they connect.

**Left open.** Two accounts working together can still fill the slots.
Slots kept back for elevated administrators would close that; that choice is
not made here.

## 31. The app checks the companion's folders through handles it holds

**Decision.** `launch.rs` builds the data directory as
`X:\ProgramData\<instance>`, with `X` from `GetSystemWindowsDirectoryW`
(`syspilot_proto::win::program_data_directory`), which refuses anything but a
plain drive letter. It opens the data directory and the `companion` folder with
`FILE_FLAG_OPEN_REPARSE_POINT`, refuses a link, a file, an owner other than
SYSTEM or Administrators, or a volume other than the Windows directory's
(`GetVolumeInformationByHandleW` serial) for each, and keeps both handles open
until the companion has started. The handles ask for `FILE_LIST_DIRECTORY` and share
reading and writing but not deleting. The app makes the `companion` folder
with Administrators as its owner (`O:BA`).

**Why.** An elevated process takes its environment from the user's profile,
so a user can set `ProgramData` to a folder of their own and put a junction
named like the data directory there, pointing at `C:\ProgramData`. An owner
check that follows the junction sees SYSTEM and accepts, and the app would
copy the companion into a folder the user can swap before the elevated start.
Opening the link itself closes that. `SHGetKnownFolderPath` was no better: it
expands `%SystemDrive%\ProgramData` with the process's `SystemDrive`, and
`SystemDrive=\\localhost\c$` made it return `\\localhost\c$\ProgramData`,
`\\?\GLOBALROOT\Device\...` gave that prefix and `Z:` an error. A share or a
volume the user controls can hold a folder owned by Administrators with an open
ACL, and the owner and link checks pass there. So the drive comes from the
kernel, and the handles must be on the Windows directory's volume.
`FILE_LIST_DIRECTORY` is there because
Windows applies a handle's share mode only when the open asked for data
access: with just `READ_CONTROL` nothing stops a rename of the directory.
The owner is named because an elevated administrator on Windows 11 makes
folders owned by their own account, which the unelevated session of the same
account can then re-ACL; the owner rule would otherwise refuse the folder the
app had just made.

An earlier version made that folder with `create_dir`, so every install that
has run an update holds one owned by the administrator's account, which the
new owner rule refuses. Refusing it would end the companion's progress window
for all of them until someone deleted the folder by hand. So a real directory
named `companion` with another owner is removed with `remove_dir_all` and made
again with `O:BA`, under the data directory handle already held and verified.
`remove_dir_all` deletes a link inside as the link, not what it points at. A
link named `companion` is still refused, never removed. When removal fails,
for example because a companion still runs from the folder, the launch is
refused with the reason, as before.

An owner says who made a folder, not who can write in it, and a folder made
with `O:BA` inherits its parent's list. With a data directory that has the
right owner and an open list (the service never ran, or an administrator made
it by hand), a standard user could put a library in `companion` between the
copy and the start, and the handles share writing. So, before every copy, the
app sets the `companion` folder's list through its handle (`WRITE_DAC`,
`SetSecurityInfo`): protected, `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`, the
service's entries. It refuses if it can't. The list goes on the folder alone
(as a kernel object): set as a file object, Windows would also rewrite the
inherited entries of everything already inside, and a hard link planted
there is the file it names. Then it empties the folder without
following links, since something may have been planted before the list was
set, so the copy is all that is in it when the companion starts.

**Cost.** The data directory's own access list is still not read: a data
directory with the right owner and a wrong ACL is trusted, as far as what the
protected `companion` folder inside it guards. The
app deletes a folder on the strength of its owner and its place under the
checked data directory, so a data directory that someone else can write would
let them have the app delete a `companion` folder: only the folder and what is
in it, never through a link. Copy and start still name the file by path, held
in place by the two handles. A machine whose `ProgramData` is not on the
Windows drive, which Windows does not support, gets no progress window: the
service uses the `ProgramData` variable of its own (machine) environment, and
the app then finds no data directory where it looks.

## 32. The tuning keeps what it told in a small file, written by hand

**Decision.** The failure last told for each card and the cards whose giving
up was told are kept in `state\tuning-told.toml`, beside the apply mark, and
taken back at the next start (#116). Each entry holds the card's key and a
fingerprint of its setting (on or off, each value by control key). A start
takes an entry back only while the profile still holds that exact setting, so
new values or a setting turned off make the same refusal news again, as in
memory. A failure is kept as a number made of its text, not the text, so the
file needs no escapes. The file is written when what is told changes and not
otherwise, replaced atomically like the other state files. A file that is
missing or cannot be read means nothing was told.

A give-up is forgotten when the round that is running ends without it: when
its last look is done and no job runs, not only when the next trigger starts
another round. A PC that restarts every day has no trigger after its sign-in,
and waiting for one kept the give-up in the file for good. The round of a
start does not count: a vendor tool that wins at sign-in has not acted yet
when the service starts, and counting it would forget the give-up before the
sign-in found it again.

**Why.** The service tells a refusal or a give-up once, but a PC that
restarts instead of sleeping loses that memory each time, so a card the
driver always refuses wrote a Failed line at every boot. Only the failure and
the give-up are kept. The other told lines (set again, held back) are news at
each start by design, and the page shows the state either way.

**Why not the `toml` crate.** The file is TOML, but `tuning.rs` writes and
reads it by hand. Reading and writing a typed struct through `toml` and
`serde` added 26 KB to `syspilot-svc.exe`, and the untyped `toml::Table` added
60 KB, against 13.8 KB of headroom under the 1.5 MB budget (decision 26). The
hand-written code first cost 8 to 11 KB, and costs 3.5 KB since it dropped
the escape handling (the refusal as a number), its own types and a second
`BTreeMap` instance: 1,568,768 bytes against 1,565,184 on `main`. The format
is flat tables of plain strings and a number, and the reader takes only what
the writer produces: an entry it cannot read is left out.

**Cost.** A service from before this file never reads it. A later version
that adds a key to an entry is read by this one, which skips keys it doesn't
know. Two refusals whose numbers collide are told as one. These sizes are of
a build of the service alone, which is larger than CI's build of the
workspace (`docs/architecture/overhead.md`); either way little headroom is
left, so the next feature in the service has to pay for itself or move into
a worker.

## 33. Processor load is read one group at a time past one group

**Decision.** With one active processor group, `os/cpu.rs` reads the
per-processor counters with `NtQuerySystemInformation`. With more than one,
it calls `NtQuerySystemInformationEx` for each group, with the group number as
input, and joins the answers in group order. A group that fails fails the
whole read.

**Why.** The plain call answers for the processor group of the calling thread
only, which Microsoft's white paper on systems with more than 64 processors
states for this class. On a machine with two groups, "Total" and the thread
sensors covered one of them. The `Ex` call has no Microsoft page: its
signature is the one in the WDK's `zwapi.h`, as documented by Geoff Chappell,
and `phnt` declares the same. A one-group machine keeps the plain call so it
doesn't depend on an undocumented function it doesn't need.

**Cost.** The multi-group path has not run on a machine with more than 64
logical processors. If the call is refused on such a machine, the CPU provider
reports nothing there, where before it reported the first group only.

What is verified, and where. The group loop (order, concatenation, a failing
group failing the read) runs against a fake. On a machine with one group, the
tests call the real `Ex` function and the plain one: for group 0 they return
the same number of entries and bytes as `GetActiveProcessorCount(0)`; per
processor, the idle and total times of the `Ex` call lie between two plain
calls around it, which fixes its layout and order to the plain call's; a
group the machine doesn't have, and `u16::MAX`, fail with
`STATUS_INVALID_PARAMETER`; and `KernelTimes::read`, forced through the `Ex`
path with one group (the `extended` field, `true` in production only when
`groups > 1`), reads the same processors in the same order as the plain path.
What is not verified: a group other than 0, how groups are numbered against
processors on a real multi-group machine, and the `Ex` call's behaviour when
the calling thread is in another group. The kernel's answer to a buffer that
is too small was measured here: a length that is not a whole number of
entries gets `STATUS_INFO_LENGTH_MISMATCH` with the group's full size, but a
length of whole entries holding fewer than the group is filled and answered as
a success (both calls). A retry on a mismatch would therefore never run for a
buffer of whole entries, and a processor added after the buffer was sized would
be left out. So `KernelTimes` reads `GetActiveProcessorCount(group)` before each
call and grows the buffer to it when it is larger (never shrinking it, and
allocating only when the count has grown); there is no retry, and a mismatch,
which the kernel is not seen to answer for this buffer, grows it and loses that
one read. The total follows the new count (one sample returns no value while
the previous read has another count); the list of thread sensors is made at
start and does not gain an entry, and on a machine with several groups a
processor added to an earlier group shifts the thread numbering of the later
ones. The sizing is a pure function, tested with the kernel: a buffer one entry
short of the group is made room for and the last processor is read, and three
reads at an unchanged count keep the same allocation.

## 34. A stored file that can't be read loads as text that doesn't parse

**Decision.** `FileStore::load` returns `None` only for a file that isn't
there. A file that isn't UTF-8 comes back as lossy text. One that exists but
can't be read (a sharing violation, access denied) is tried five times, 100 ms
apart, and then comes back as a sentence saying why. None of these parse, so
the profile goes down the path a damaged profile already takes: set aside as
`profile.rejected.toml` and reported, and `applied.toml` is reported in the
history.

**Why.** `.ok()` made "unreadable" the same as "missing". A profile saved from
Windows PowerShell 5.1 with `>` is UTF-16; the service started with nothing
enabled, reverted every tweak, said nothing, and the next change overwrote the
file. Changing `StateStore::load` to return a `Result` would say the same thing
in the type, but it touches the engine, its fakes and every caller, and
costs more of the service's size budget (decision 26) than this does.

**Cost.** The retry sleeps up to 0.4 s at start, only when a file can't be
read. For a file that is only held open for a while, the profile is still
reported as unreadable and everything is reverted until the service restarts,
as with any damaged profile; the real file stays where it was until the next
change replaces it. The set-aside copy of an unreadable file holds the reason,
not the content, and one of a UTF-16 file holds its lossy text.

## 35. A fan that could not be handed back keeps its session

**Decision.** A release that fails leaves the channel "release pending" with
its saved record, and a stopped or suspended controller retries it on every
tick; its drop tries once more, and holds a channel that is still pending when
the stop left time for it (decision 47). There are two kinds of stop. The
worker's last stop (`FanController::stop`) retries within a
budget taken from the two seconds the service gives a leaving worker: a round
starts only if its own worst case (the 50 ms pause plus 100 ms of bus wait per
pending channel), the try at full duty and the drop's attempt would all end
250 ms before those two seconds. A stop for a plan change
(`FanController::stop_without_waiting`) makes one attempt per channel, tries
once to hold a channel that didn't come back at full duty, and returns. When
the old session still has such a channel, the worker keeps it, steps it with
the ticks it already gets, and opens the new plan once the channel is back.

A failed open is reported on the channels of the enabled curves and of the
stored originals, so it shows with no curve enabled; when the store can't be
read it is reported on every channel of the board's entry. When the cause can
pass (the bus lock is held or can't be had, the driver reported a bus fault, a
device that isn't ready or a status it has no name for, the store or the driver
module couldn't be read, or the module couldn't be loaded) the worker keeps the
plan and reports the recorded channels as release pending, since a crashed
worker may have left one in manual mode. It steps with no session and tries
again after 1, 2, 4 and up to 32 skipped steps. A try on a damaged store only
reads the file; a try that gets further also loads a driver module. A newer plan
replaces the waiting one and is tried at once. A retry isn't made while
suspended, and the first step after the resume makes one; a newer plan, and a
plan that waited for the old session to let go, still open while suspended, and
the session is suspended at once. A missing or refused module and a board or
chip that doesn't allow control are not retried. Every record is loaded before
the bus is opened and the recovery uses what was loaded, so a store that fails
fails the open and not the recovery.

**Why.** Another monitoring tool can hold the ISA bus mutex for longer than the
100 ms one bus wait. The restore then failed once, the session was dropped and
nothing retried: opening the next session needs the same mutex, so no session
existed, the fan stayed in manual mode at its last curve duty and the status
said "BIOS". The two stops differ because the plan arrives on the worker's
serve thread right before a sample request, and the service gives up on the
worker 750 ms after sending it, which drops the worker and gives it two
seconds before the kill. Waiting out a window there cost about 800 ms for one
channel and more for three, so the service dropped the worker and the final
stop and the drop ran after it, past the kill. The retry adds no timer: the
worker's own two-second step already runs while a session exists. The hold at
full duty is the fail-safe of decision 18 for a fan nobody follows any more,
but it is a write through the same mutex that failed the restore, so it often
fails too; then the fan stays at its last duty and the record stays until a
step or the next start's recovery hands it back.

A restore that went through but whose record couldn't be cleared (a full disk,
a read-only data directory) is not repeated: the channel remembers that its
registers are back with the BIOS, and every retry, a tick's, a stop's and the
drop's, only tries to clear the record. Repeating the restore wrote the duty
and mode saved at takeover over a channel the BIOS already runs, about once a
second for as long as the store kept failing. The memory is dropped when the
record is cleared and when control is taken again.

**Cost.** A plan change on a held bus costs up to two bus waits per channel (the
restore and the try at full duty), about 200 ms for one channel and 600 ms for
three, before the sample is read; with more channels than that it can still
pass the service's 750 ms. The last stop can use most of the two seconds, and
more than the budget when many channels are pending (the first attempt alone
is a bus wait per channel). A safety write still goes through the shared ISA
mutex, so a program that holds it can delay it; whether to skip that mutex for
safety writes is decided in 36.

## 36. A fan's safety writes go around a bus mutex that another program won't release

**Decision.** The ISA bus mutex (`Global\Access_ISABUS.HTP.Method`) is open to
everyone, as the convention among monitoring tools needs, so any program can
take it and keep it. Two kinds of write get past it, and nothing else does:
handing a channel back to the BIOS (the restore, in every path that restores,
the panic hook included) and writing full duty (the sensor fail-safe and the
hold of decision 35). The fan bus counts its own attempts at the mutex. An
attempt that gets it ends the run; one that finds it held extends it, if it
comes no more than 2.1 seconds (a worker step and a bus wait) after the
previous one, and starts a new run otherwise. A suspend and a resume end the
run too, and a session's bus starts without one. When a safety write has just
found the mutex held, and the run has lasted at least 3 seconds across at least
3 attempts, the write is repeated without the mutex,
holding the in-process bus lock. The channel's status then says that another
program is holding the hardware bus and that SysPilot handed the fan back (or
set it to full speed) without waiting for it. The note of a hand-back stays
until some attempt on that bus gets the mutex again, whichever channel makes
it (the bus counts them), and is then withdrawn: a channel with no curve is
never attempted again, so nothing else would replace the text. Curve duties, taking control and
every read keep refusing on contention, as before. An abandoned mutex (the
owner died) is still acquired as before, so the run ends. The write without
the mutex is the two writes of a restore, duty then mode, or the duty register
alone for full duty; each is the driver's whole sequence (select the bank
register, bank, index, value, select bank 0). Full duty without the mutex goes
only to a channel known to be in manual mode: SysPilot's takeover write
succeeded or failed for any reason but contention, or a read found manual
mode. A takeover refused for contention wrote nothing, a restore that failed
proves nothing, and a restore that went through hands the channel back (also
when only clearing its record failed); none of those counts. The write doesn't
read the mode first, so on a channel the BIOS runs it would land on the duty
register the BIOS uses.

**Why.** Without this, one program that takes the mutex and never lets go
(a standard user can, and so can a hung monitoring tool) makes every duty
write, every hold at full duty and every restore fail with contention for as
long as it lives. A channel in manual mode then stays at the last duty of a
curve nobody follows, with nothing able to raise it or hand it back, while the
curve may be asking for more cooling. The ACL can't be closed without breaking
the convention, and creating the mutex first can't be prevented. The
threshold comes from the code's own constants. A tool that follows the
convention holds the mutex for milliseconds per transaction, and an attempt
waits 100 ms; the worker steps every two seconds (decision 35), so 3 seconds
needs the steps to find it held at least three times in a row, which is 4
seconds in practice, and it is longer than the whole retry window of a final
stop (1.75 s), so a stop alone never goes around a mutex taken a moment
before. The minimum of three attempts keeps two unlucky attempts far apart
from counting as one long hold, and the gap limit does the same for any
number of them: a bus that was not tried for longer than a step (the machine
slept, or the worker stood still) says nothing about the mutex now, so
attempts spread over minutes or hours can't add up to a hold. No new timer and no longer wait: the decision
is made on the attempt that already waited its 100 ms, so the serve thread
blocks no longer than before (decision 35's 750 ms).

**Cost.** The other program may be in the middle of a transaction. Our
sequence leaves the index register on the bank-select register (0x4E) and the
bank at 0, so what can go wrong is that its next data write lands on the
bank-select register instead of the register it meant, or that one of its
reads returns the bank-select value: one wrong read or one bank select
clobbered, once per write (a restore is two). This is from the Linux driver's
register description; no real chip has seen it. That is the lesser harm
against a fan left in manual mode with no way to raise or return it. A run
that counts only this bus's attempts can't see the sensor reads of the same
process getting the mutex in between, so two programs that each take it for
over 100 ms at three of the worker's steps in a row could, with bad luck,
trigger it. A program that holds the mutex on purpose for more than a few seconds
(a long firmware update, say) gets the fan handed back under it; the status
says so. A channel a crashed predecessor left in manual mode, with a stored
record, is held at full duty without the mutex only if the recovery's read of
its mode got through; if that read was refused too, the mode is unknown and the
channel is left for the restore. Verified on the replay bus and with fakes only,
like the rest of the fan code.


## 37. Every executable gets its version resource from one crate

**Decision.** `syspilot-resource` writes the version resource of all six
executables, from the one template `crates/resource/assets/version.rc`. Each
build script calls `syspilot_resource::embed(description, binary, extra)`, and
each executable has a test that reads the resource back from the built file
with `assert_version_resource`. FileVersion and ProductVersion are the
workspace version; ProductName is "SysPilot"; FileDescription is "SysPilot"
for the app and "SysPilot service", "SysPilot sensor reader", "SysPilot
updater", "SysPilot tuning helper" and "SysPilot update" for the others. The
crate is a build dependency and a development dependency, never a normal one.
`embed` and its dependency `embed-resource` are behind the crate's `write`
feature, which only the `[build-dependencies]` entries turn on: a test build
links the reader and `windows-sys` and compiles nothing of `embed-resource`'s
tree, which `build.target` would otherwise build a second time, for the target,
beside the host copy the build scripts use. The generated script is UTF-8 and
says so with `#pragma code_page(65001)`, so a description may hold any text
without `"` or `\`; the version must be three plain numbers, because the
installer's ProductVersion is numeric and SysPilot has no pre-releases. A
package's icon script, if it has one, is passed as `extra` and compiled in
the same resource object.

**Why.** Without a resource, Windows shows the file name where it would show a
description: the taskbar button, Task Manager, the Services console, and an
empty Details tab in Explorer's Properties. The companion had its own copy of
a script and a reader (decision 22); five more copies would drift apart. The
text is generated in Rust with the values in place rather than passed to the
resource compiler as `/D` macros, because a description with spaces has to
survive two layers of command-line quoting.

**Cost.** `syspilot-svc` has a new build dependency, `syspilot-resource`, and
through it `embed-resource`, which `ui` and the companion already used. Nothing
of either is linked: the service's cost is the resource itself, 1,024 bytes
(1,563,648 to 1,564,672 as CI builds it, 8,192 bytes under the budget). Every
crate with an executable now needs the Windows SDK's `rc.exe` to build, where
before only the app and the companion did.

Windows Installer reads the version into the `File` table, so the executables
are now versioned files (0.4.0.0, language 1033), where they were unversioned
and compared by hash. That changes nothing on an update: the package removes
the old product before it installs the new one (`MajorUpgrade` with
`Schedule="afterInstallInitialize"`), so the version rule that keeps a file of
equal or higher version never applies. `cargo xtask test-package` installs,
updates and removes a package built from these executables.

## 38. A fan the panic hook handed back is not taken again

**Decision.** When the panic hook runs a session's release it first calls
`FanChannel::halt_bus` on its own handle of every channel, also one it holds
nothing on. On the NCT677x that sets a `halted` flag on the fan bus while
holding the bus lock, and from then on the bus refuses every write that is
neither a restore nor a write of 100 % (a takeover and a curve duty are
refused), on every handle of that bus. Reads and restores still go through, so
the hook's own restore, a later release and the next start's recovery work as
before. A write of 100 %, through the mutex or around it (decision 36), is
taken only for a channel that no restore has handed back: the bus records each
completed restore of a halted bus, under the bus lock, and refuses 100 % to
that channel from then on (a restore that fails on its mode write isn't
recorded). Every refusal of the halt is a distinct error, and a controller
that meets it stops controlling that channel for the rest of the session: it
hands the channel back from its saved registers if it has some (holding it at
100 % while that fails), says once, after the release, that fan control
stopped after an internal error and stays off until the service restarts, and
from the next tick reads, saves and writes nothing for it. A restore that
fails and goes through later, on a tick of a stopped controller, a stop or a
suspend, says it again, since `Released` clears a channel's problem. The
refusal doesn't set the controller's belief that the channel is in manual
mode, since nothing was written. The takeover has a second guard: after
`take_manual` returns, `take_control` checks that the channel's saved original
is still there, and if the hook cleared it meanwhile it hands the channel back
from its own copy and stops controlling the channel the same way.

The halt is per bus, and a session opens a bus of its own, so the hook also
sets a process-wide flag (before it releases) that every bus opened later
reads: a session started after the hook ran, by a plan change in a worker that
survived the panic, begins halted and takes no channel, and reports the same
text. "Until the service restarts" is then true of the process, not of one
session. The flag is set only when the hook ran a session's release, so a
panic with no session open leaves the process free to open one, and nothing
clears it. Which builds reach this: the release profile has `panic = "abort"`,
and the process ends right after the hook, so no session is ever opened after
it; the workspace sets no other profile, so only an unwinding build (the
tests, or a build with `panic = "unwind"`) survives a panic on another thread
and gets here. Nothing in the fan or worker code catches a panic, so the
survivor is a process whose panic was on a thread other than the one
that owns the session.

**Why.** The controller saves a channel's original in the record the hook
shares, and only then writes the takeover. The hook runs on whichever thread
panicked, so it can restore the channel and clear the record after the control
thread has passed its last check and before the write reaches the chip,
which is when the thread waits for the bus lock. The write then lands behind
the restore: manual mode at the curve's duty and no record. With the release
profile's `panic = "abort"` the process dies there, and the next start's
recovery finds manual mode with no stored original, which it treats as another
tool's: it raises the channel to its minimum duty and blocks it for good, and
the BIOS mode is lost. In an unwinding build the controller
reaches the manual phase with no original, so every later release finds
nothing to restore and a stop leaves the fan in manual mode with nobody
following it. A takeover is the one write that does not check the mode before it
writes (a duty write refuses a channel in a BIOS mode), so nothing else
stopped it.
Either guard alone closes one order of events: the halt covers a hook that
finishes before the takeover takes the bus lock, the check covers one that
finishes after the write and before the controller looks at its record. The
halt comes before the restore so that no write can slip in between the two.

A halt that only refused would leave two things wrong, which is why it has the
100 % exception and the distinct error. A hook whose restore fails (the bus
held by another program, the bypass of decision 36 not yet allowed) leaves the
fan in manual mode at its last curve duty; refusing 100 % as well would stop
the controller's hold at full duty, which a halted bus must let through
because it can only raise the fan. And a controller that kept trying to take a
halted channel would, after every few good readings, read the channel, rewrite
the originals file, be refused, restore the channel with two chip writes and
clear the file again, for as long as the process lives. The exception is
closed again by the bus once a restore has gone through, so the write around
the mutex, which doesn't read the mode, can't land on the duty register the BIOS
has again, whatever the controller still believes (it learns of the hook's
restore only from a refusal). Which guard stops that write: the bus's record
of the completed restore, checked under the bus lock; for a write through the
mutex the mode read would stop it too.

**Cost.** After the hook has run, an unwinding build (a test, say) takes no
fan again until the process restarts: the bus it halted writes nothing but
restores and 100 %, and so does every bus opened later; the release build
aborts, so it never sees this. The first refusal
costs one extra pass: a takeover that is refused has already read the channel
and saved its original, and the release then restores and clears it (the same
registers, written again). After that the controller does no I/O for the
channel. The hook's wait for a bus lock held by its own thread,
which cannot be got (the panic was inside a transaction), is now 250 ms for the
halt and 250 ms for the restore, per channel (the restore only for one with a
record). In that case nothing is halted and the record stays for the next
start, as before. Verified
only on the replay bus and with fakes that run the hook at the moment the
control thread asks for the bus; no second thread and no real hardware was
involved.

## 39. A minimised window gets no redraw for a reading

**Decision.** The app subclasses its own top-level window (`unseen.rs`, called
`minimise.rs` until decision 43) and
reads `WM_SIZE`: `SIZE_MINIMIZED` is minimised, `SIZE_RESTORED` and
`SIZE_MAXIMIZED` are back. Each change is queued as `Message::Minimised`
(`Message::Unseen` since decision 43), and
the app then tells the listener to stop asking for a redraw per reading,
through the flag that already stops it on pages that show no readings. The
readings still go into the trends. The message of a restore is also what draws
the page again, so it comes back at once with the current values and a full
chart. The window is found by its class, `WinUIDesktopWin32WindowClass`, among
the windows of the UI thread, on each message until a try finds it (at most
eight tries, `unseen::Lookup`). It can't be done from an effect of the first
draw: reactor 0.101 runs those before it creates the window, so the lookup
found nothing and no watch was ever installed (#339). A message comes after the
window exists, and the first one (the load's answer) arrives within moments of
the start.

**Why.** The toolkit reports a change of the window size once, at start, and
nothing on minimise or restore, so the app had to ask Windows. Every message
the toolkit delivers draws the view again (reactor 0.100 and 0.101 mark the
component dirty for each one, and `update` has no way to say nothing
changed), so a reading can't be absorbed in `update`; it has to not become a
message. The listener already decided that for pages without readings, so a
second input to the same decision (`model::redraw_on_reading`) is the
smallest change. The subclass callback runs on the window's thread, which is
the components' thread, so it may queue a message through the component's
own sender. A timer that asked `IsIconic` would break the rule that the app
wakes for nothing it can't name, and would be late.

**Cost.** A module of Win32 code with `unsafe` in the app, and a hard-coded
class name: if a later toolkit names the window otherwise, the app gives up
after eight messages, no watch is installed and it draws readings under a minimised window as before, which
is the old behaviour, not a failure. A window covered by another is still drawn;
a locked or disconnected session is covered by
[decision 43](#43-a-locked-or-disconnected-session-gets-no-redraw-either). A minimise and a restore
each cost one draw. The service keeps sampling while the app is minimised: the
trends need the readings, and the app is still a subscriber.

## 40. The removal ends what outlives its wait, before the files go

**Decision.** `uninstall --wait-for-processes`, which the installer runs just
before it deletes the files, waits up to 10 s for SysPilot's programs in its
own folder to exit, as before. Each program is held by a handle that is opened
at the first look that finds it, and from then on it has exited when that
handle is signaled, not when it leaves the process list or its image can't be
read. The image path of the opened handle is checked then: it must be an
installed program in that folder, because Windows reuses a process id soon
after its process exits and the service runs as LocalSystem. Whatever still
runs after the 10 s is ended through the same handle with `TerminateProcess`
and given 2 s, all together, to exit. What was ended, and anything that
wouldn't end, is written to the error output, and the removal goes on either
way.

**Why.** The installer's own close action for the app (`CloseApplication` in
`installer/syspilot.wxs`) asks it to close in the first phase and ends it in a
deferred action that Windows Installer places in the script where the
action was scheduled, after `RemoveFiles` and `RemoveFolders`. An app that
never closes, one stuck before its message loop for instance, is therefore
alive while the files and the folder are removed, and the folder is not removed
(`Error 2911`, sharing violation 32 on the install folder, in the log of CI run
46600879454): Windows Installer doesn't try again, so the empty folder stays.
In that run the app had shown no window in 30 s, the close action waited its
whole 5 s timeout, the wait here ran its whole 10 s, and the app was ended 2 ms
after the folder removal failed. The service's own `uninstall` runs before the
files, so it is the place that can end the app in time.

**Cost.** A program of SysPilot that is slow to exit for a good reason, such as
the sensor worker at its 2 s grace, is waited for as before; only one that is
still there after 10 s is ended, and the installer already treats the app as
state-free ("it is asked to close and, if it does not, ended"). Windows
Installer's log keeps no custom action output, so which program was ended is
only visible when the command runs by hand. The holder of the folder in the
failed run was not seen directly: the timings fit an app that stayed alive,
and `cargo xtask test-package` now reports what the installer log says about
the folder if it recurs.

**Exited means signaled.** `TerminateProcess` is asynchronous: Microsoft's page
says to call `WaitForSingleObject` on the process handle to be sure the process
has terminated. The first version looked at the process list instead, which
counts a program whose image path can't be read as gone. While a process is
torn down that read fails before its object is signaled: in runs of a test
program ended with `TerminateProcess`, the read failed with the object
unsignaled in 15 of 600 runs on an idle machine and 145 of 1,000 with the CPU
loaded, and deleting the executable then failed with "Access is denied" in 91
of those 145. The Toolhelp list itself kept the process until it was signaled
in every run. `a_real_program_that_does_not_leave_is_ended` failed once on CI
for this reason (#268), and ending was fixed first: the handle that ends the
process is opened with `PROCESS_SYNCHRONIZE` as well, every program is ended
before any is waited for, and the 2 s are spent waiting on those handles, so
one stuck program does not use up the time of the others.

The 10 s wait and the identification before ending judged exit the same way
and failed the same way (#269): a program that exits by itself counted as gone
for a moment before its object was signaled. With a test program killed while
the wait polled, the wait returned with the object unsignaled in 16 of 600
runs on an idle machine and 2 of 400 with 24 busy threads; with the program
killed as the 10 s bound passed, in 25 of 600 and 0 of 400. Held from the
first look, both tests gave 0 of 600 idle and 0 of 400 loaded. The list now
only finds programs: a held one is running until its handle is signaled,
whether or not it is still listed and whatever its image says, and ending it
needs no second identification, since the open handle keeps its id from
passing to another program.

A handle still unsignaled after the 2 s is a program that stays, named in the
error output. A program that refuses to end is waited for as well, because it
may exit by itself, and is named only if it does not; one that was already
exiting is waited for and not told as ended.

**Not covered.** A program is held at the first look that finds it. One that
starts and exits between two looks, 100 ms apart, is never seen; one whose
image can't be read and that is not exiting is not identified and is left
alone. A process found with its image unreadable and its exit status set is
held without being identified, as a program being torn down looks like that
and holds its files. Its folder can't be told either, so any process with an
installed program's name that is exiting anywhere on the system while the
wait looks is held too, as is an unrelated exiting process that reused an id.
It is waited for needlessly, for as long as its exit takes (110 ms when a
test ended a copy elsewhere); it can't be ended, so the worst case is 12 s.

## 41. The package test fails where the app shows no window, and says what it was doing

**Decision.** The package test (`xtask/src/package_test.rs`) fails when the app
it started has not shown its window in 30 s, or ended before that. The message
is `(app window): expected a visible SysPilot window within 30 s | received: ...`
followed by the report of `xtask/src/diagnostics.rs`:
whether the process lives and its exit code, its processor time and thread
count a second apart (hung or busy) with the state of the threads and what
the waiting ones wait for (`Wait/WrLpcReply`, ...), whether
`Microsoft.UI.Xaml.dll` and the Windows App Runtime modules (including the
`Microsoft.Internal.*` ones) are loaded and the last modules loaded, every
top-level window it owns with class and visibility, the service's state, the
last Application event log entries the instance wrote, and a minidump with the
threads' stacks in `target\package-test`, which the job's artifact upload takes.

**Why.** It used to warn and go on, on the thought that a runner's desktop may
not show the window. The app opens in under a second on every runner (0.4 to
0.8 s in the logs). In the run of issue #251 it showed none in 30 s, the test
went on with a hung app, and failed 10 s later at the removal with
`install folder left`, far from the cause, and with nothing recorded about the
app. A missing window is the failure to see first, and the moment it is found
is the only one in which the process can still be looked at.

**Cost.** A runner whose desktop never shows the window now fails the job
instead of skipping the check of closing the app. Every part of the report is
best effort and bounded (the event log in a job of 15 s, the dump 60 s), so a
failure costs at most about 80 s more before the clean-up. The dump has the
threads' stacks, the modules and the thread states, about 1 MB, not the
process's memory (hundreds of MB).

**The dump.** `cargo xtask dump-process` calls `MiniDumpWriteDump`, in a process
of its own that the report stops after 60 s: the call suspends its target and
reads it, and a target that hung can hold the dumper too, which no timeout
inside the call can end. It first used `rundll32 comsvcs.dll, MiniDump <pid>
<file>`, which exits with `0x80070057` and writes no file when nothing follows
the file name on the command line, and said only the exit code. The task names
the call that failed and the error Windows gave, and the report says when the
process had ended before it was dumped. The package test reaches this code only
when the app shows no window, so a test dumps a live process on every push.

**A start that went well** prints the module count and the last three modules
loaded after the time it took, so the report of a start that shows no window
can be compared with one that did. The thread state is in the report and not
only in the dump because the dump can fail or never end; the thread start
address is not, since Windows gives every thread the same one.

## 42. A load starts the listener with it

**Decision.** Every load the app starts also starts the listener when none is
open or on its way, and starts it first: the first load when the window opens,
and the load after a lost service. The app doesn't wait for a load to end
before it subscribes. The listener asks for readings on any page, as before;
only when it starts has changed.

**Why.** The service answers the list of sensors by starting the sensor worker
and waiting for its probe, which takes 1.2 s where this was measured
(decision 16), and lets the worker go as soon as the list is answered if no
client is subscribed. A subscription made after the load ended found no worker
and started a second one. A subscription that reaches the service while the
list waits for the probe is served by the same worker (the service parks the
list and starts sampling for the subscriber when the probe ends, in
`host.rs`), so the first reading comes with the list and the readings belong to
the sensor set of the list. With the app against a console service, the first
reading went from 2.6 s to 1.6 s after the process started and the workers
started per app start from 2 to 1 (`docs/architecture/overhead.md`).

**Why not the others.** Keeping the worker for a grace period after a list
request would need a timer in the service's loop, which is idle by rule unless
something is due, and service bytes (the executable is close to its budget);
the app can do it for nothing. Asking for the list and the subscription in one
request would change the protocol.

**Cost.** The listener is open while the first page still shows "Connecting",
so readings pass to the trends before the list is known. The trends are
indexed by sensor number and don't need the list, and a page draws them only
once the list is there. The first `Status` of a load now reports the app as a
subscriber and sampling as on, which only the command line reads. A service
that took the subscription but fails the load leaves the listener open until
the service goes away; the retry then loads without subscribing again.

## 43. A locked or disconnected session gets no redraw either

**Decision.** The subclass of decision 39 (`unseen.rs`, renamed from
`minimise.rs`) also calls `WTSRegisterSessionNotification` for the window
(`NOTIFY_FOR_THIS_SESSION`) and reads `WM_WTSSESSION_CHANGE`: `WTS_SESSION_LOCK`
and `WTS_SESSION_UNLOCK` set and clear a locked reason, `WTS_CONSOLE_DISCONNECT`
and `WTS_REMOTE_DISCONNECT` set a disconnected reason, and the two `*_CONNECT`
events clear it. The window is unseen while any of minimised, locked and
disconnected holds, and the callback reports only a change of that. Each reason
is kept apart, so an unlock while minimised stays paused, a restore on the lock
screen stays paused, and a reconnect doesn't unlock. The app's message is now
`Message::Unseen(bool)`, and `model::redraw_on_reading` takes whether the
window is unseen. The registration is given up at `WM_DESTROY`. The return
draws the page at once, as in decision 39.

**Why.** With the screen locked, another user's session in front, or a remote
session disconnected, nothing the app draws is visible, yet it drew every
reading at the visible cost (2.9% on Sensors; 0.03% once paused, in
`docs/architecture/overhead.md`). It was the smallest extension of decision 39:
the same subclass, the same flag in the listener, one more input folded into
one state. Windows sends the events to a window that asks, so no timer or
polling is added. A power-setting notification for the display state was
rejected: the display turns off after a timeout, not at the lock, and a locked
screen stays on.

**Cost.** `Win32_System_RemoteDesktop` is enabled in `windows-sys` and
`wtsapi32.dll` is imported by the app. The state at the start is taken as
unlocked and connected, because the app is started by someone using the
session; a session locked in that gap is drawn until its next change. Any
process of the same user and integrity level can send the window a
`WM_WTSSESSION_CHANGE`, which can only pause or resume its redraws (the
measurements use this). If the registration fails, only minimising is watched.
Verified with the message sent to the window, not with a locked screen.

## 44. The window has a least size of 500 by 400

**Decision.** The view sets `WindowVisuals::constraints` with a minimum of 500
by 400 device-independent pixels of client area and no maximum
(`window_constraints` in `app.rs`, `model::MIN_WINDOW_WIDTH` and
`MIN_WINDOW_HEIGHT`). The window can't be dragged or snapped below it.

**Why.** The window opened at 1180 by 800 and could be made any size, and the
pages were laid out for widths from about 440 px up. Captured in `--demo` at
the Advanced level, every page but Sensors held at 440 px; at 400 px the
three figures of Home clipped, and at 360 px the check box in the title bar
ran under the caption buttons. 500 px leaves 60 px over the first failure
and is the narrowest width every page was captured at in both levels. Below
641 px the navigation pane is hidden behind the menu button, so 500 px is a
single column. The height of 400 px keeps the title bar and a few rows of a
page, which scrolls.

**Alternative.** Answering `WM_GETMINMAXINFO` in the subclass of
decision 39 would work, but the toolkit already applies a minimum through
`IOverlappedPresenter3`, and that avoids another unsafe block.

**Cost.** The toolkit turns the minimum into pixels once, with the DPI of the
monitor the window opens on. After the window moves to a monitor of another
scale, the minimum stays at the old pixel count until the app restarts, so it
is too small on a monitor of a higher scale and too large on one of a lower
scale.

## 45. A folded Sensors group stretches its rows across the control

**Decision.** The "More readings" `Expander` on Sensors sets
`horizontal_content_alignment(Stretch)` (`folded_group` in
`pages/sensors.rs`), so its rows are as wide as the rows of the card above.

**Why.** An `Expander` centers its content at the width the content asks for,
the way a button does for what it holds, whatever alignment the content has
itself. Measured with UI Automation in `--demo` at the Advanced level, the
rows of a folded group were 144 px narrower than the card's at 1180 px (609
against 753) and 156 px at 640 px (378 against 534), and off to the middle.
windows-reactor 0.100 had no content alignment for the control, so the first
version of this decision gave the content a panel with a width of its own,
`model::card_inner_width` of the page column: the control leaves its content
16 px of padding and 1 px of border at each side, as `widgets::card` does.
0.101 has `horizontal_content_alignment`, and the panel and its width are gone
(#325).

**Alternative.** Keep the width. It is worked out from the window width the
app was told about, not by the layout, so a toolkit update or a theme that
changes the padding or the border of the control leaves the rows off by the
difference.

**Cost.** The group relies on the control's own layout. Check it when the crate
is bumped, with `Total load` and `Core 1` of the first device in `--demo`,
which share their left and right edges.

## 46. The list waits for the first performance counter, whichever probe adds it

**Decision.** The clock model keeps opening its PDH counter inside
`cpu::probe`, on the probing thread. Opening it on a thread of its own, with
the clock listed and reading nothing until the thread answered, was built and
measured (#255), and isn't kept.

**Why.** The 1.1 s in a fresh worker isn't the clock's. It is the first
`PdhAddEnglishCounterW` of the process, whatever counter that is. In a bare
program on this machine `PdhOpenQueryW` took 22 to 50 µs, the first counter
added took 1.06 to 1.08 s (`PdhAddCounterW` with the same path took 1.08 s
too), and a second counter took 0.12 ms. `cpu::probe` pays the cost only
because it runs first: `gpu::probe` adds the `GPU Engine` and `GPU Adapter
Memory` counters when the machine has a hardware adapter, and
`thermal::probe` adds `Thermal Zone Information` whether or not there is a
zone, so whichever of them runs first pays it.

Measured on this machine, release build, fresh process each run (probes: three
runs of the `sensors` example; list and clock: five runs against a console
service, with the app's order of requests, listener first and then the list):

| | Clock's counter in `cpu::probe` | Clock's counter on its own thread |
| --- | --- | --- |
| `cpu::probe` | 1.10 to 1.21 s | 0.3 to 0.4 ms |
| `gpu::probe` | 6 ms | 1.07 to 1.10 s |
| All probes | 1.15 to 1.24 s | 1.08 to 1.12 s |
| `thermal::probe` straight after `cpu::probe` (no zone here) | not run | 1.09 to 1.13 s |
| Sensors' list | 1,179 to 1,434 ms (first run 2,197) | 1,182 to 1,282 ms (first run 2,203) |
| First clock value | 2,184 to 2,451 ms (first run 3,204) | 2,198 to 2,290 ms (first run 3,221) |

The first run of each set follows the service's start. The clock's first value
comes with the first load, at the second sample, in both. The wait moved to the
next probe. The probes together were 0.05 to 0.1 s shorter in three runs,
probably the work the other probes do before they add a counter overlapping the
thread; the list, measured end to end, is the same within its spread.

The list can't skip those probes. The GPU's load and memory sensors exist only
if their counters could be added, a thermal sensor exists for each zone PDH
lists, and the list can't change after it was answered (the hub fixes it for a
generation). Only the clock's entry never depended on PDH. The other two
options in #255, opening the counter at the first sample and reading the clock
without PDH (`CallNtPowerInformation`), take the clock out of PDH the same way
and move the wait the same way. Neither was built.

**What would remove it.** None of these is done:

- Decide the list without PDH: find the GPU's counters and the thermal zones
  through the performance counter library's own API, and keep PDH for the
  values, opened on another thread. `PerfEnumerateCounterSet` took 27 to 33 ms
  in a fresh process; whether these three counter sets can be listed and read
  through it isn't checked.
- Let the list grow after it was answered, which changes the protocol.
- Stop holding the app's first page for the list. That leaves the list as slow
  as it is.

**Cost.** The sensors' list, and with it the first reading, still takes about
1.2 s after a worker starts (`docs/architecture/overhead.md`). For a later try
at the thread: PDH's pages for `PdhOpenQuery` and `PdhCollectQueryData` say
nothing about threads, and a counter opened on one thread and read on another
returned a plausible percentage when tried. That is a measurement, not a
promise.

*Superseded by 58.*

## 47. A restore that fails on the mode write is followed by a hold at 100 %

**Decision.** A restore keeps its order, the saved duty and then the saved
mode. A channel that a release leaves pending while it is known to be in manual
mode is held at 100 % in the same step, and again after every retry that fails,
whether the controller is running, suspended or stopped. "Known to be in manual
mode" is what decision 36 uses for the write around the mutex: SysPilot's
takeover reached the chip, or a read found manual mode. A recovery that found a
stored original and could not read the channel's mode counts too, because the
record says SysPilot may have taken the channel: the write of 100 % reads the
mode first and is refused on a channel the BIOS runs, and only the write around
the mutex stays limited to a channel known to be manual. A channel that is
neither is left alone, since the write would only meet the mode check and wait
for the bus. The releases that hold are the ones after a failed write in a tick
(the curve's duty, the sensor fail-safe's 100 %, a takeover), after a recovery
and after a suspend, plus the retry of every tick and the drop that ends a
process, which holds only with the time a final stop leaves it (see Cost). The
final stop and the stop for a plan change keep their single hold at the end of
their own retry (decision 35).

**Why.** The saved duty is what the BIOS's automatic mode left in the
manual-duty register. That mode doesn't use the register as the output, so
nothing checked the value against the channel's minimum, and a board whose
fans stop leaves 0. The restore writes it while the channel is still manual,
so the output doesn't jump when the mode hands it over. When the mode write
then fails, the channel stays manual at that value, and the controller only
reported a pending restore: a tick that failed to write held nothing, and each
retry wrote the saved duty again over any hold before it. Only the stop paths
held, and a stopped controller's own retries undid that hold. The chip-level
test drives it with a board whose duty register holds 0 and a mode write that
fails: before, the fan sat at 0 % in manual mode, after, at 100 %.

**Alternative.** Write the mode first and the duty after, so a failure of the
second write leaves the channel with the BIOS. Not taken. The Linux nct6775
driver, the one description of these registers available here, writes 255 to
the manual-duty register and then the mode when it switches a channel to full
speed (`store_pwm_enable`, mode `off`), the order the takeover here uses. It
refuses a write to that register while an automatic mode is selected
(`store_pwm` returns `-EBUSY`: "it will fail to set") and reads the output of
an automatic mode from the separate read-back register instead. A duty written
after the mode is the write the driver refuses, and nothing says what the chip
does with it. No chip has run this code (replay only), so reordering would move
that unknown from the failure case to every restore, the case that works. The
hold changes only what happens after a failure.

**Cost.** A tick that retries a restore that keeps failing makes a second bus
attempt for the hold, so on a held bus it takes up to one bus wait more, and it
reports the hold again each time. The fan runs at full speed until a restore
goes through.

The drop is the last retry, so it holds too (#275). Its restore writes the
saved duty over the hold the final stop made, and with no hold after it a mode
write that failed there ended the process with the fan at that duty. The hold
is a wait the stop's budget doesn't have. The loop reserves three waits per
pending channel (100 ms each): its round, the hold that ends it and the drop's
restore, all before 1.75 s, the service's two seconds less 250 ms. A fourth
reserved wait would take five channels from 1.5 s to 2.0 s, the grace itself,
and six and seven from 1.8 s and 2.1 s to 2.4 s and 2.8 s, past the kill, which
would then come in the middle of the drop. So the budget stays as it was and
the drop holds with time that the stop's own worst case leaves unspent.

When the loop ends, the stop notes the worst-case end of what is left, the hold
and the drop's restore: two waits per pending channel from now. After its
restore, the drop holds a channel that is still pending in manual mode only if
that write, which can wait one bus wait, ends by then. On a bus held throughout
every attempt spends its whole wait, the restore ends on that time and no hold
follows, so the end times are those of before the drop held, for any number of
channels: 1.65, 1.60, 1.60, 1.65 and 1.50 s for one to five, and 1.80 and
2.10 s for six and seven. A restore that fails on the mode write waits for
nothing, and the three reserved waits go unspent, so the hold goes ahead for
every channel. A tick clears the time, since the stop is over by then, and a
drop that no stop came before (a controller dropped while it ran) holds without
a limit, because nothing else spends its time. The chips with a validated write
path are the NCT6776F and the NCT6779D, with three and five outputs; six and
seven are the larger chips' counts.

**Alternatives for the drop's hold.** Reserve the fourth wait in the loop: the
hold is then certain, but the stop takes the whole two seconds from five
channels on. Skip the hold after a restore that waited: the drop stays at one
wait per channel, but the saved duty stays in place when the restore went around
the mutex and then failed on the mode write. Neither was taken.

## 48. A saved original belongs to the boot it was saved in

**Decision.** Each record in `fan-originals.toml` carries the boot it was saved
in, and the store hands out only the records of the boot the machine is in. A
record of an earlier boot isn't loaded or listed, so the recovery treats its
channel as one with no record: one in manual mode is raised to its minimum and
blocked, one the BIOS runs is left alone. The next write leaves the record out
of the file. A record with no boot (a file an earlier build wrote, or a store
that couldn't read the boot) is kept and restored as before.

The boot is two readings. The first is the creation time of the System process
(process 4), a `FILETIME` read with `OpenProcess` and `GetProcessTimes`. The
kernel creates that process while it starts, so every reading in one kernel
session gives the same number and a cold start gives another. A Fast Startup
shutdown and a hibernation keep the session, so they keep the number. The
second is the time the machine has been asleep or hibernated since the kernel
started: `QueryInterruptTime` minus `QueryUnbiasedInterruptTime`. A record
carries both as saved (`boot` and `asleep`), and is from before a power-on when
`boot` differs from the current one or the current time asleep is more than 1 s
above the record's. The store reads both when it opens and judges records
against that reading. A save stamps a fresh one: a record saved after a wake by
a store that opened before it must not look, to the next restart, as if it was
saved before the sleep. See "Fast Startup and hibernation" below.

A record of this boot is written back only to a channel that may still be in
manual mode. A takeover refuses a channel already in manual mode, so every
saved original is an automatic mode, and a channel that reads one has nothing
to restore. That covers a crash between a takeover's duty write and its mode
write, and a chip programmed again since. Every restore reads the mode in the
bus transaction that writes, so an attempt still waits for the bus once. It
skips its writes only when the mode is one the chip defines as automatic (1 to
4) and a second read agrees: a program that ignores the mutex can disturb one
read, and `0xFF` or an undefined mode is not the BIOS's. Anything else, a mode
that can't be read included, is written, and the write without the mutex
(decision 36) doesn't read. A takeover reads its original to the same standard,
so a channel switched to manual since its state was read is not saved as one. A
takeover saves a new original when it reads an automatic mode, over any record
left behind, and uses a stored one only for a channel still in manual mode. A
BIOS that drives the header in manual mode reads like SysPilot's own takeover,
so there the boot readings below are the only check.

**Why.** The saved registers are what the BIOS had set up in the boot that saved
them. A reboot has the BIOS program the chip again, and the user can change the
header's mode in the setup in between, so a recovery that writes the old
registers puts the old mode over the new one. It did that after every reboot
that followed a crash or a power cut, since the record outlived the boot.

**Alternatives.** The time now minus `GetTickCount64`. Two readings in one boot
differ by every step of the clock: the time service steps a clock that a dead
battery set years back soon after the boot, and the user can set it. Comparing
them needs a tolerance, and any tolerance has a reboot inside it that counts as
the same boot, while a step larger than it drops a record that is still good.
The creation time of a process is a value stored once and compared for
equality, with no clock in it. A random id in a volatile registry key would do
the same, but `hw` writes no registry value and would need a key under the
instance's name.

Dropping a record with no boot, as the stricter rule, was not taken because the
two mistakes aren't alike. An old record restored by mistake hands the channel
to the BIOS's automatic mode, which keeps the fan cooled and at worst overrides
a changed setting until the next boot. One dropped by mistake leaves a channel
in manual mode that nobody follows. No release has fan control, so the files
without a boot are a developer's.

**Cost.** This rests on the BIOS programming the chip at every start, which
nothing here has seen (replay only). On a board that keeps its registers over a
reboot, a channel a crash left in manual mode isn't handed back after it: it is
raised to its minimum and blocked at that duty instead. A step of the clock
doesn't move the creation time, since Windows stores it when it makes the
process, but no test here has stepped a clock. A record of an earlier boot
stays in the file, unseen, until the next write. When process 4 can't be opened
the store has no boot, saves none and keeps every record, as before.

**Fast Startup and hibernation (issue 277).** Fast Startup is on by default.
Microsoft documents it as a hibernation of the kernel session at shutdown, with
the user sessions logged off, and a resume from hibernation restores that
session ([Delivering a great startup and shutdown experience][startup],
[Distinguishing Fast Startup from Wake-from-Hibernation][distinguish]). The
System process is in it, so the creation time is the same after both, although
the firmware runs at power-on and the BIOS programs the chip again. That is
why the boot has a second reading. A normal shutdown hands the fans back and
clears the record, so a record is still there only after a restore that failed
at the shutdown or a worker that crashed just before it.

The time asleep is chosen because Microsoft documents what it is made of: the
unbiased interrupt-time count "does not include time the system spends in sleep
or hibernation", the interrupt-time count is "not subject to adjustments by
users or the Windows time service" ([QueryUnbiasedInterruptTime][unbiased],
[Interrupt Time][interrupt]), and the system "uses biased interrupt time for
some operations, such as ensuring that relative timers that would have expired
during sleep expire immediately upon waking". So the difference is a total that
grows by the time asleep and by nothing else, and no step of the clock moves it.
A tolerance of 1 s (`SLEEP_TOLERANCE`) covers the two reads not being atomic;
unlike the clock-based identity above, no power-off with a POST in between fits
in it.

An ordinary sleep also grows it, so a record from before one counts as old too.
The controller restores every channel and clears its record at a suspend
(decision 47), so only a restore that failed leaves one, and the firmware has as
much reason to have programmed the chip again at an S3 resume. The two outcomes
aren't alike (see the alternatives above): a record dropped by mistake is raised
to its minimum and blocked, a stale one restored by mistake puts the old mode
over the new.

**Verified by documentation only.** No machine was hibernated and no Fast
Startup boot was run for this change. What the documents state: the unbiased
count leaves out sleep and hibernation, the interrupt-time count ignores the
clock, Fast Startup is a hibernate whose resume restores the kernel session.
What they don't: that the time a Fast Startup shutdown spends powered off is
added to the difference. It follows if that shutdown's resume adds its time off
as any hibernation's does, which is the reading of the documents here. Microsoft
doesn't agree with itself on a neighbour of it: the Interrupt Time page says
`GetTickCount` "accounts for sleep or hibernation" and a 2015 post by a
Microsoft engineer says the tick count counts only the time the computer is on
([The Old New Thing][oldnewthing]). If a Fast Startup resume doesn't grow the
difference, the second reading never changes at one and the case of a hybrid
boot stays as it was before this change: a record from before it is restored. A
resume from hibernation and an S3 sleep rest on the same assumption. The
fake-clock tests show the logic, not Windows' behaviour. Checking is one
measurement: read `QueryInterruptTime` minus `QueryUnbiasedInterruptTime`, shut
down with Fast Startup on, power on, read again, and expect the second to be
larger by about the time off.

**Rejected readings.** All are in issue 277.

- `KUSER_SHARED_DATA.BootId`, and the registry copy under `PrefetchParameters`:
  undocumented by Microsoft, and the community headers (phnt) describe it as
  advanced "for each boot attempt by the OS loader". On the machine issue 277
  looked at it was 28, with 28 Kernel-General start events and one Kernel-Boot
  event 27 of type 0x1 with no start event of its own, which doesn't settle
  whether a resume counts.
- `Microsoft-Windows-Kernel-Boot` event 27 (`BootType` 0x0, 0x1, 0x2): the
  values are known from community pages only, whether every boot logs it is
  disputed there, and the log can be cleared or wrapped. It also needs the
  event log API, a larger surface than two clock reads.
- `CallNtPowerInformation` `LastWakeTime`: changes on every wake, as the time
  asleep does, and has no documented guarantee for a Fast Startup either.
- `SYSTEM_TIMEOFDAY_INFORMATION.BootTime`: undocumented, and a clock reading,
  which the first alternative above rules out.

[startup]: https://learn.microsoft.com/windows-hardware/test/weg/delivering-a-great-startup-and-shutdown-experience
[distinguish]: https://learn.microsoft.com/windows-hardware/drivers/kernel/distinguishing-fast-startup-from-wake-from-hibernation
[unbiased]: https://learn.microsoft.com/windows/win32/api/realtimeapiset/nf-realtimeapiset-queryunbiasedinterrupttime
[interrupt]: https://learn.microsoft.com/windows/win32/sysinfo/interrupt-time
[oldnewthing]: https://devblogs.microsoft.com/oldnewthing/20150512-00/?p=44884

## 49. The saved originals are replaced only when they are known

**Decision.** A unit's snapshot is saved before its value is written, and when
that save fails the unit is dropped again and nothing is written: the entry
reports Failed with the store's reason, and the next reconcile tries again. The
engine reads `applied.toml` with `StateStore::read`, which tells a file that
isn't there (`Ok(None)`) from one that exists and can't be read (`Err` with the
reason). A file that doesn't parse is renamed to `applied.rejected.toml` first
(`StateStore::keep_aside`, so the bytes of a UTF-16 file survive, which the
lossy text `read` returns would not), or to `applied.rejected.2.toml` and on to
nine when one is kept already, and the engine starts with nothing applied. A
file that can't be read, or can't be kept, is not replaced: nothing is applied
and `applied.toml` isn't written until a read of it works. Every `reconcile`
tries that read again, and so do a wake and "Apply again"; a file that then
parses is the state, and its units get what a start gives them (problems
dropped, intervals scheduled, `boot` and `change` units evaluated, except those
of a user who is signed out). With no unit there is no watch and no deadline to
bring any of those, so the enforcer arms one while the file is unread, or a save
is owed (a unit's snapshot, the units or the history): 30 seconds after the
failure, doubling to an hour, and gone once everything is read and saved. At the
deadline it reconciles.

**Why.** `first_apply` ignored the result of its save. With the disk full or
the state directory unwritable, the value was written anyway, and a crash
before a later save worked left the next start to read the tweaked value and
store it as the original. At start, a file another program held open loaded as
a sentence that doesn't parse (decision 34), so the engine started empty, the
boot applied every entry with its tweaked value as the original, and the first
flush replaced the file: every saved original was gone, with one history line.

**Alternatives.** Refuse to write whenever the file doesn't parse, and keep no
copy: a file damaged by hand would then stop every entry until someone deletes
it, where the profile's way (keep the text, start over) keeps the service
working and the text recoverable. Read the file again at every flush: a held
file costs the event loop 0.4 s per attempt (decision 34) and a flush follows
every trigger, while a `reconcile` runs only at start, at sign-in and when the
profile changes. Keep a unit in memory when its save fails and nothing was
written for it, as a compliant one needs no write: the later read would have to
merge those units with the file's, and a unit tracked without a stored original
is the state this removes. Change `load` to return a `Result`, which decision 34
turned down for the size and the churn: `read` sits beside it and only the
enforcer calls it. Overwrite the copy of an earlier damaged file, or keep the
first and say so: the file started after the first damage holds the originals of
what was applied since, the first holds those from before, and both can still be
tweaked on the machine. A copy by `fs::copy` instead of a rename would leave the
damaged file in place, and the next start would copy it again. Wait for the next
trigger alone: a held file is usually released within seconds, and the next
sign-in or profile change can be hours away, so nothing would be enforced for
that long. Retry at a fixed period: a wake-up every few seconds for a fault that
mostly doesn't happen, against the idle rule in `overhead.md`.

**Cost.** A held `applied.toml` stops every entry from being applied until it is
released, where applying over a lost state would have gone on. A damaged file
that can't be kept aside blocks the same way until it can: after nine kept
files that takes someone moving them. `rename_entry` and `forget_entry`, which
`Core::new` calls at start for the renamed and the retired entries, and
`adopt_plan_copy`, which a plan copy made through SysPilot calls, are kept in a
list while the file is unread and made to the units a later read finds, in
order and before anything is decided from them. That list lives in memory, so
the forget of the retired entry doesn't wait for the profile to name it: the
start that held the file saves the migrated profile without the ID, and a
restart would otherwise have nothing to forget it from. The retry is a timer
the idle rule didn't list. It exists only in a failure, so a healthy service has
none and keeps its infinite wait; in one, a retry of a held file costs the event
loop 0.4 s (decision 34) and comes 30, 60, 120 seconds and so on after the last,
never farther than an hour. The profile and the history went through `load`
when this was written, so a held file was still damaged there; decision 54 gives
them the same rule (#285).

## 50. An updater job has a time limit, and only the updater is ended

**Decision.** The service gives `syspilot-update.exe` 5 minutes for a look
(`check`) and 2 hours for an installation (`install`). A job still running then
is ended with `Child::kill`, and the event loop is told that it failed: "The
updater didn't finish within 300 seconds, so SysPilot ended it." That clears the
running job, so the next look or installation can start. Nothing the updater
started is ended with it, which means Windows Installer's `msiexec` is never
ended by the limit.

**Why.** WinHTTP's timeouts (15, 15, 30 and 60 s) apply to each name lookup,
connection, send and read, not to a job. A connection that sends a few bytes at
a time passes every one of them, and `Updates` starts nothing while a job runs,
so a stalled job blocked every look and installation until the service
restarted (#280). The tuner has the same kind of limit (`JOB_TIMEOUT_MS`).

A look takes seconds and an installation minutes, so each limit is set above
the slowest honest case and not near the usual one:

- A look makes two requests, the latest release and the signature file, and
  each can use at most 120 s of WinHTTP's four timeouts, so 240 s is the longest
  an unresponsive server can hold one. 5 minutes is that plus a minute.
- An installation downloads at most 512 MiB (`PACKAGE_MAX`); a release is about
  30 MiB. 2 hours is the cap at 0.6 Mbit/s (7,158 s), and a real package at
  36 kbit/s, slower than a dial-up modem, even when the two requests before
  the download (up to 4 minutes on a server that stalls them) took their share
  of it. Verifying the package takes seconds.

**Only the updater.** `install` ends by starting `msiexec` with no window and
no handles of its own (`start_detached`), then exits and reports `installing`.
That is the last thing it does, so a job that is still running at its limit is
a download. A job object would have held `msiexec` too, since a child joins its
parent's job, and ending the job could have cut off an installation that
Windows Installer was running: worse than waiting for it. The tuner's limit
ends its process only, and so does this one. The installation that follows
has a limit of its own, `INSTALL_TIMEOUT`, which runs while the state is
`Installing`. A partial download that the kill leaves is removed by the next
look (`remove_installed_packages`). When that installation outlives its limit
and the user tries again, the package is still open in `msiexec`: the updater
finds it can't open the file exclusively, before it downloads anything, and
fails with "Windows Installer is still installing an update. Try again when it
has finished." (`INSTALLER_BUSY`), where the rename onto it would have failed
with a sharing violation after the whole download.

**Alternatives.** A deadline in the `Updates` state machine, with the job ended
through the `Updater` trait. The thread that waits for the updater already
holds its process, so the limit sits there. The state machine would need a way
to end the process and a job number, so that the late report of the ended job
doesn't clear the job started after it, and the event loop would wait on a
timer that the thread already keeps.

**Cost.** One thread waits for the length of a job, as before, and the event
loop has no new timer. A download slower than the limits allow (under 36 kbit/s
for a release) is ended and tried again at the next daily look, in automatic
mode, or when the user asks. The limit covers the updater's life only: its
one line of output is read after it has ended, so a program that kept the
updater's pipes open would still hold the thread. The updater's `msiexec`
doesn't (`start_detached` clears the inherit flag first). Reading the pipes on
threads with a grace period, as the tuner does, was measured at 512 bytes more
of the service's size budget and wasn't taken. The change as it is adds 512 to
1,024 bytes to `syspilot-svc.exe` (the file grows in steps of 512).

## 51. A read of the states runs no command

**Decision.** `Request::States` reads the registry, the service start types and
the power settings as before, and starts no program. The state of a command, with
a check or without, is what its last evaluation left: Contested while it backs
off, else its problem (Failed or Not enforceable), else Compliant once it is
applied and Different before. The check runs where it always did: at the first
apply, and at each trigger of the command, which "Apply again" includes.

**Why.** Anyone signed in may send `States`, and the service answers it on its
event loop. For a command with a check the answer ran the check program, as
SYSTEM or in the session of every signed-in user, and waited up to the command's
`timeout_secs` for it. A standard user asking in a loop kept the loop busy, so
nothing was enforced meanwhile, and kept the service starting processes in other
users' sessions.

**Alternatives.** Run the checks on another thread and answer from the last
result: a second place that starts processes, with its own bound, for a value
that no trigger asked for. Keep the result of a check for some time: the first
read after it ran out still stalls the loop, and the period is a timer the idle
rule has no place for. Allow it to an elevated caller only: the app shows these
states to a user who isn't elevated. Report Unknown for a command nothing has
evaluated: `combine` ranks Unknown below every other state, so an entry with a
compliant value and a command that was never applied would read Compliant, and
"Already set" with it.

**Cost.** A drift that only the check would see reads Compliant until the next
evaluation. A command run as SYSTEM has only `boot` by default, so that is the
next start. A command that isn't enabled reads Different, never "Already set"
for a check that would pass. The advanced view of a command no longer shows its
check's exit code.

## 52. A connection counts against its account when the pipe connects

**Decision.** The listener names the account of each connection as soon as the
pipe connects and takes its seat (decision 30) then, before the client has sent
a byte. A connection past the account's 16 is refused where it stands: the
listener writes `Error(Failed)` with the usual reason, gives the slot back and
closes the instance, so the connection holds nothing and starts no thread. The
account is the owner of the client process's token, read with
`GetNamedPipeClientProcessId`, `OpenProcess` (`PROCESS_QUERY_LIMITED_INFORMATION`)
and `OpenProcessToken`. All the clients whose process can't be read share one
allowance of 4, smaller than an account's 16 (it was 16 before). Requests still
carry the SID the service reads by impersonation after `Hello`.

**Why.** Decision 30 took the seat after `Hello`, so a silent connection counted
against nothing until the 5-second cut. One standard user could hold 16 seated
connections, fill the other 16 slots with silent ones and open each again as it
was cut, which won it most races for the one listening instance (#281). Counted
at connect, the silent ones use up the account's 16 and no more.

Impersonating the client, as the handshake does, was tried first and is not
enough. Before any read it names a client that connects the way
`PipeStream::connect` does (static context tracking), but a client that adds
`SECURITY_CONTEXT_TRACKING` to its `CreateFile` can't be impersonated until the
service has read from the pipe. Any local user can do that, so such a client
would have no account and would share the allowance of the unreadable ones. The
process token doesn't depend on what the client asks for. A test connects that
way and compares the two.

The unreadable allowance is small because a user can make it theirs. The owner of
a token may rewrite its DACL (`WRITE_DAC` comes with owning it), and a DACL that
grants the service nothing makes `OpenProcessToken(TOKEN_QUERY)` fail.
`SeDebugPrivilege` overrides the DACL of a process object, not of a token, so
the service's privileges don't help (the review of #290 found this). A test
process that set an empty DACL on its own token read as unreadable to its own
user at once; that was not repeated as LocalSystem. That user then holds their
account's 16 and the unreadable allowance on top. With 16 for both, that was
every one of the 32 slots, the lockout of #281 again with no race to win; with 4
it is 20, which leaves 12. A test pins at least 8 free.

**Cost.** A refused client that writes its `Hello` after the listener closed the
connection gets a broken pipe and not the reason; one whose `Hello` is already in
the pipe reads it. All of 300 refused clients in a row read the reason here.
Waiting for the `Hello` to give the reason would hold the slot again, which is
what this removes. The listener makes three more calls per connection; its write
of the refusal can't block, because the outbound buffer of a new connection is
empty. The release build of `syspilot-svc.exe` grew by 512 bytes (1,500,672 to
1,501,184 with `cargo build --release -p syspilot-svc`, which is larger than
CI's build of the same commit); the smaller allowance for unreadable clients
added nothing to that.

Where the service can't read any client's process, which hasn't been seen, every
client would share the 4 seats of the unreadable ones and a second window could
be refused. The service tests, console runs and installed services alike, read
the account of every connection.

**Left open.** The process id is the one the pipe recorded at connect, so a
program that connects, passes the connection to another process and exits
before the listener looks can read as unreadable too: a developer machine
couldn't read the exited process, CI's runner still could, because a process
object stays readable while anything holds a handle to it. That path ends in the
same 4 seats as the locked token. Two accounts working together can still fill
the slots. Slots kept back for elevated administrators would close that; that
choice is not made here.

## 53. A watch that was just armed is evaluated once

**Decision.** `sync_watches` passes the watches the set just armed to
`Enforcer::recheck_armed`, which evaluates the units under each as a `Change`
does for a watch that fired. A unit that is backing off is skipped, as at any
evaluation. A watch that was armed before isn't evaluated, and neither is one
whose key couldn't be opened: the next sync tries it again.

It passes them to `Core::recheck_keepers` too, which gives each keeper the
trigger one of its own watches gives it when it fires (`Changed`), at most once
per call: the power keeper once, however many of its three watches are new; the
time and language keeper once for the machine's time keys and once for each user
with a new language key (their International key and the key of their display
language are one look). The keeper's own rules decide what that starts. It
starts a language job as a user only for a setting that differs from what is
kept, and none for a user who has a job running or waiting, which includes the
one the sign-in started. A look that finds everything in place starts no job and
writes no line.

**Why.** `RegNotifyChangeKeyValue` reports what changes after the call, and the
loop makes it in the `sync_watches` that follows the read or write the watch
guards: after a unit's first apply, and when a watch moves from an ancestor down
to a key that was just created. An installer creates the key, the ancestor's
watch fires, the enforcer restores the value, and the installer writes its own
before the watch on the new key is armed: the value stayed until the next start,
sign-in or "Apply again" (#284). Arming first and reading after is the order a
fired watch already has (`WatchSet::fired` re-arms before the caller reads).

The keepers had the same gap in another form. `Core::boot` runs the power and
the time and language triggers, the first `settle` after it arms their watches,
and a sign-in runs its trigger before its own sync does. A power setting another
program wrote while the service started, or a language key written as a user
signed in, was seen at the next start, sign-in, wake or "Apply again" (#293).

**Alternatives.** Arm before the write: a unit's keys are listed from the
applied units, so the first apply comes first, and a key that doesn't exist yet
has only its ancestor to arm. A timer or a poll for the keys that are new: the
idle rule has no place for one, and one look per new watch is all that is
missing.

**Cost.** Each unit with a `change` trigger is evaluated a second time at a
start and a sign-in, because its watch is armed after the first evaluation: a
registry, service or power read, and nothing is written when the value matches.
A command isn't watched, so none runs twice. A restore in this look queues one
notification, which finds the value as wanted.

The power keeper reads every setting it keeps once more at a start, and when
keeping is turned on. The time and language keeper reads the three time
settings and each user's language settings. Nothing is written when they match.
A drift this finds is put back as a fired watch's would be, with a history line
"after something else changed them", and counts as one restore toward holding
the settings back. Neither keeper has a new timer, and `sync_watches` isn't
called again from the look.

A user whose language job runs or waits is left to it, as for a watch that
fired. A setting another program changes after the job read the user's settings
is looked at when the job ends (decision 55, #297).

## 54. A profile or a history that can't be read is not replaced

**Decision.** `profile.toml` and `history.toml` are read with `StateStore::read`,
as `applied.toml` is (decision 49). A file that doesn't parse is kept aside with
`StateStore::keep_damaged`, which `applied.toml` uses too: renamed to
`profile.rejected.toml` or `history.rejected.toml`, or to `.2.toml` and on to
nine when a copy is kept already, so its bytes stay and no earlier copy is
replaced. A file that can't be read, or can't be kept, has unknown content and
isn't written until a read of it works. The reads and the retry deadline are
decision 49's: a reconcile, a wake, "Apply again" and the 30-second deadline that
doubles to an hour. What the service does meanwhile differs, because what is lost
differs.

- **History.** The history starts empty, with a line that names the copy. The
  lines recorded while the file is unread stay in memory, up to the history
  cap, and the status says the history isn't saved. A read that works puts the
  file's lines before the ones in memory, keeps the newest up to the cap and
  saves the whole. "Clear history" is refused until the file has been read.
- **Profile.** A damaged profile starts the service with nothing enabled, as
  before, and the status names the copy. While it is unread the profile is the
  default and nothing is enabled, but the enforcer reverts nothing and applies
  nothing new (`Enforcer::set_wanted_unread`): units already applied stay and are
  put back when they drift. A request that would change the profile is refused
  with the reason, before it does anything: tweaks, custom actions, an imported
  profile and the settings for logging, updates, fans, tuning, power and time and
  language. A start, a sign-in, a wake and "Apply again" read the profile again,
  and so does the retry deadline (`Core::trigger`, which the host calls in place
  of the enforcer's). A read that works is a start for the profile: the enforcer
  reconciles, the power and the time and language settings react as at a boot
  (the power keeper forgets the power source it saw over the default settings,
  so the plan for the source is switched on if the other one is), and the host
  hands what it keeps a copy of (the logger, the update mode, the tuning) the
  new profile, as after a change. The updates are held as Off while the profile
  is unread. The read gives them its mode, and the first look is the one a
  start with that mode would have made, ten minutes after the start, not one at
  once. The tuning starts with its settings unknown, not empty: the mark of an
  apply that Windows didn't survive stays, and with it the hold
  (`Tuning::new`), because whether it still has anything to hold back depends on
  settings nobody has read. "Apply again" for the tuning does nothing until
  then. The read gives it its settings as a start would
  (`Tuning::set_settings_read_late`, not the user's `set_settings`, which lifts
  the hold): held when the mark is there, a first round when it isn't, the mark
  cleared when no setting is in effect. The lines the tuning already told stay
  in their file until the read, which takes them back for the settings that are
  unchanged.

**Why.** Both went through `load`, which turns a file it can't read into a
sentence, and the sentence didn't parse. A profile counted as damaged: its
sentence was saved as `profile.rejected.toml` (the reason, not the content),
nothing was enabled, so the boot reverted every applied tweak, and the next
change saved a new `profile.toml` over the real one that was only held. The
history loaded as empty, and the first line recorded replaced the file. An
antivirus scan that holds a file for a second at boot was enough for either. A
damaged profile was copied as lossy text over any earlier copy and left in
place, and a damaged history was replaced with nothing kept.

**Alternatives.** For the history: drop the lines recorded while it is held, which
include the one that says why nothing is saved; write them to a second file and
merge it at the read, a file to keep and to clean up for lines the memory holds
just as well; show no history until it is read, when the lines that explain the
problem exist; clear only the lines in memory when asked, so the lines in the
file come back at the next read. For the profile: revert nothing and apply
nothing but leave the enforcer without entries or triggers, which would also
stop putting back what drifted and leave the app with no entries to list; start
with the profile as the default and let the first reconcile revert, which is the
bug; keep the profile as a default the user can change and merge it with the
file at the read, a merge of a profile nobody has seen; have the service refuse
to start when the profile is held, which turns a second's scan into a stopped
service until the recovery action restarts it. Leave the update mode at the
default's, which looks for updates: a user who turned them off would get a
network look ten minutes after a start that held the file, and a wake the
service wouldn't have made with updates off. A second timer for the profile: the
enforcer's retry deadline already exists and its events are the right ones.

**Cost.** Lines recorded while the history is held are lost if the service stops
before a read works, and at most as many as the cap are kept. "Clear history"
answers with an error until it is read. While the profile is held, `Profile`
returns the default, so the app shows nothing turned on, with the problem saying
why, and a change fails with the reason. The logging, the tuning and the fans
start from their defaults and take the profile in at the read. The update mode
starts as Off, so the app shows updates off until then, and a user who asks for
a look still gets it. Uninstalling while the profile is held fails with the reason where it
used to revert everything, since it goes through `SetProfile`: run it again
once the file can be read. A service that stops before the profile is read
leaves the tuning's mark, so the next start holds the values back again, though
none were set in between (#295).

## 55. The end of a user's language job is followed by one look at that user

**Decision.** When a language job that worked ends, `RegionKeeper::finished`
gives the keeper the trigger a fired watch of that user gives it
(`RegionTrigger::Changed`), once. The keeper's own rules decide what that
starts: a job for the settings that differ from what is kept, none while the
user has another job waiting (the look follows the last of their jobs, not each),
and none while keeping is off or the settings are held back. A look that finds
everything in place starts no job and writes no line. `Core::region_finished`
hands the keeper the stored settings, as `region_trigger` does.

A job that failed gets no look. It would find what the job couldn't set and start
the same job again, and the third try within a minute would hold the settings
back with words that blame another program. The failure is in the status
already.

**The count.** A restore this look starts counts toward holding the settings
back as one a fired watch starts does, and as decision 53's look at an armed
watch does: `CONTEST_THRESHOLD` restores within `CONTEST_WINDOW`, which is 3 in
60 seconds, hold them. The docs didn't say whether this look counts. It does,
because what it finds was changed by something other than the keeper, however
late the keeper sees it, and because a writer that changes a setting during
every job would otherwise get a chain of jobs, each running PowerShell as the
user, with nothing to end it. The count is of restores started, not of jobs
ended, so the restore that reaches the limit holds the settings back as its job
is queued: that job runs, and the look at its end finds the hold and starts
nothing. A job's own writes aren't counted: it sets what the keeper kept, so the
look at its end finds them in place.

**Why.** The keeper leaves a user whose job runs or waits to it, because the
change of their keys while it runs is the job's own write (decision 25, tested
by `a_users_key_changing_while_their_job_runs_starts_nothing_more`). The
job sets what differed when it was queued. A setting another program changed
after that read isn't in the job, and nothing looked at the user again: it stayed
until the next start, sign-in, wake or "Apply again" (#297). The look at a newly
armed watch (decision 53) has the same limit, as it skips a user whose sign-in
job is running; the look at the job's end covers it.

**Alternatives.** Look while the job runs: there is nothing to add to a job that
runs, and the job's own writes are what the skip is for. A look that doesn't
count: the chain of jobs above. A timer or a poll: nothing is due while the
settings hold, and the end of a job is an event the loop already has.

**Cost.** One read of the user's settings at the end of each language job that
worked, while keeping is on; the keeper reads them at every trigger already.
Nothing is written when they match, and `sync_watches` isn't called from the
look. A setting the job can't bring to what is kept, because Windows holds it in
a form `differences` doesn't accept, used to start one job at each start and
sign-in. It now ends in a hold after three jobs within a minute, which lifts at
the next start, wake or "Apply again".

## 56. A client's call to the service has a time limit, and the event stream has none

**Decision.** `Client::connect` gives the handshake 10 seconds and each request
120 seconds (`REQUEST_TIMEOUT`). A watchdog thread runs beside each call and,
when the time is up, cancels the read or write the call is blocked in
(`CancelIoEx` on the pipe's handle). The call then fails with
`ClientError::TimedOut`. A cancel that lands before the call's thread has
entered its read is lost, so the watchdog repeats it every 50 ms until the call
returns, as the service's handshake watch does (decision 30). After a timeout
the client answers every later request with the same error and does not touch
the pipe, since a late answer would be read as the next one's.
`EventStream::next_event` has no limit. `Client::without_limit` lifts it, which
the command line does for `enable`, `disable`, `reapply` and `apply`. The app
asks for more time for one request instead (`Client::request_allowing`, which
never shortens the limit): `ServiceBackend::send` gives a request that names a
custom action, which is `PutCustom`, `RemoveCustom` and `Reapply`, twice the
time its commands can take, and 120 seconds when that is less. The commands are
the action's check and apply to switch it on or apply it again and its undo to
switch it off or remove it, each ended after the action's `timeout_secs`; a
changed action undoes the old one first.

**Why.** The pipe's reads and writes had no deadline, only the connect did. A
service that kept the connection open and stopped answering left
`ServiceBackend::load` blocked for ever: `loading` stayed set, later reloads only
set `reload_wanted`, and the app kept showing its last data as connected with no
way to retry (#304). The app now tells a timeout as "The service didn't answer in
time.", on the same path as any other failure to reach the service, and tries
again after its pause.

**The numbers.** 120 seconds is twice the longest answer the app asks for. A
look at the machine takes up to 20 seconds (the worker's probe timeout), and a
custom command that the app sends runs up to 60 seconds inside its request
(`COMMAND_TIMEOUT_SECS`). The loop does one thing at a time, so a request can
also wait behind another's command. The connection's own thread answers `Hello`
without the loop, and the service gives a client 5 seconds to send it, so the
handshake gets 10.

**Alternatives.** One limit that fits every request: a profile may give a
command a timeout of up to an hour, and the request that applies it answers when
it ends. The command line, which a person watches, takes no limit for those
requests. The app's own commands fit in 120 seconds, but one from a profile
applied with the command line doesn't: its switch in the app sent `PutCustom`,
which failed as "The service didn't answer in time." at 120 seconds while the
service went on and applied it (#310). No limit for those requests in the app
either: a service that stopped answering would then block the request for as
long as a command can run. A limit on each read and
write rather than on the call: a service that sent a byte every few seconds
would never time out. Overlapped I/O with a wait on an event: the handle would
have to be opened that way, and the service uses the same stream type on its own
synchronous handles. A threadpool timer: it needs a callback that holds the
handle, where a thread that is joined before the call returns can't outlive it.

**Cost.** A thread is started and joined for each call: a request over a local
pipe took 45 µs without it and 189 µs with it in a release build (3000 requests
each), and a load of the app makes up to eight. The service needed one change:
a connection whose client gave up and left lets go of its seat (decision 57). A
request that names a custom action costs the app one more request first, for
the profile, which an administrator reads anyway at each load. What the limit
doesn't count: another entry's failed command that the same request retries
when the service reconciles, and a per-user command, which runs once for each
signed-in user. Either can still outlast the limit.

## 57. A connection waiting for the loop checks that its client is still there

**Decision.** A connection's thread that has queued a request waits for the
loop's answer in steps of 20 seconds (`LIVENESS_CHECK`, the interval a quiet
subscriber is already asked at). After a step with no answer it asks the pipe
(`PeekNamedPipe`) whether the client is still there, and if not it returns,
which gives back the connection's seat and slot. The request stays queued and
the loop runs it. Its late answer goes to a receiver that is gone, which
`Host::answer_or_park` ignores.

**Why.** The thread waited with `recv()` and nothing else. Since decision 56 the
app gives up on a request after 120 seconds and connects again, and the loop
does one thing at a time, so a long request (a profile command may run up to an
hour) keeps it from answering. Each retry left a thread behind in `recv()` that
held a seat: one every 122 seconds, so one account's 16 seats were gone in about
32 minutes, and every new connection from it, the elevated command line
included, was refused until the loop answered (#309).

**Alternatives.** Cancelling the request when its client leaves: the loop is the
one owner of state and may be running it already, so a cancel would need its own
path through it. Waiting on the pipe and the channel together: that takes
overlapped I/O, which decision 56 turned down for the same reason. A timer in
the loop: its wait is infinite while idle, and nothing there has to know about a
client that left.

**Cost.** A thread that waits for an answer wakes every 20 seconds, and only
while its request has waited that long for the loop: an idle service has none. A
client that left is noticed up to 20 seconds later, far below the 122 seconds
between the app's retries.

## 58. Counters are read through the Performance Counter v2 API, not PDH

**Decision.** The sensor worker reads the processor clock's `% Processor
Performance`, the GPU's `GPU Engine` and `GPU Adapter Memory` counters and the
`Thermal Zone Information` temperatures through the Performance Counter v2
consumer API of `advapi32` (`PerfOpenQueryHandle`, `PerfAddCounters`,
`PerfQueryCounterData`), in `crates/hw/src/os/perf.rs`. PDH is kept only as the
reference the tests of that module compare against (`pdh_reference.rs`, built
for tests). This supersedes decision 46: nothing in the probe waits for a first
counter any more. Decision 16's first reason, the cost of the first counter, is
gone with it, and the worker stays for the others.

**Why.** The 1.1 s in a fresh worker (#255) is PDH turning counter names into
counters. In a bare program, release build, fresh process each time, the first
`PdhAddEnglishCounterW` took 1,043 ms (1,031 to 1,072), against 0.02 ms for
`PdhOpenQueryW`, 3.4 ms for the second counter and 2.0 ms for the first
collection. The cost is the system's counter name tables, built by the first
call that resolves a name (`PdhLookupPerfIndexByNameW` pays it as well): reading
`HKEY_PERFORMANCE_TEXT` alone takes 290 ms. It is one thread's CPU time, so
decision 46's thread and one query shared by the clock and the GPU counters
(1,066 ms, against 1,068 ms for separate ones) don't shorten it. In the v2 API
a counter set is a GUID and a counter a number, so there are no names to
resolve. The first call, the registration of the sets, takes about 28 ms in a
process; opening a query takes 0.08 ms, adding a counter 0.1 ms and a read 0.3
to 0.4 ms.

It reads the same values. The data comes from the same providers, with the
same counter types and the formulas PDH applies: `% Processor Performance` is
the growth of the counter over the growth of its base (120.83 against 120.84
from PDH over the same interval), a GPU engine's utilisation is 100 times the
growth of its busy time over the elapsed time, not capped at 100 (PDH's
`PDH_FMT_NOCAP100`, as before), and the other counters are raw counts. A
counter of another type is refused when it is added, and so is one whose
registration names a counter of its own for the time or the frequency
(`PerfTimeId`, `PerfFreqId`) or has a default scale (`DefaultScale`, a power of
ten that multiplies the raw value, and that PDH applies unless asked not to).
This module applies none of those, so the number could differ from PDH's. None
of the four counters has any of them. Tests read each counter through both APIs
and compare. On this machine both builds list the same 53
sensors, and the same ones have a value after the first sample. Measured
against `origin/main` (`docs/architecture/overhead.md` has the table), the
probes take 71 ms, not 1,167 ms; the worker's private memory after them is
1.8 MB, not 7.9 MB; the service answers the sensors' list in 96 ms, not
1,207 ms, and the first clock value comes 1,104 ms after the request, not
2,218 ms (most of what is left is the second between the first two samples).

**Alternatives.** None of the ones that read something else was used.
`CallNtPowerInformation(ProcessorInformation)` returns `CurrentMhz` fixed at
the nominal 2,401 MHz at idle and under load, where the counter gives about
2,890 MHz: the nominal clock, not the current one. Registry `~MHz` is the
nominal clock too, and `NtQuerySystemInformation(SystemProcessorPerformanceInformation)`
has times and no frequency. D3DKMT would change what the GPU load means. Opening
the counter on a thread of its own (decision 46) moved the wait to the next
probe.

**Cost.** No new limit on the Windows version: the functions are documented
from Windows 10 version 1607, and the worker imports them from `advapi32`, so a
build older than that wouldn't start the worker. The app already needs Windows
10 1809 (the minimum of windows-reactor, in `docs/research/ui-toolkits.md`),
which is later. The module reads the answer buffers by hand and has a formula
for three counter types (raw counts, 100 ns timers, averages over a base), so a
counter of another type needs a formula and a comparison with PDH before it can
be added. Only sets registered with the v2 API are found, which these four are,
and a path with no instance (a set of a single instance) is refused, because no
counter here needs it and the identifier it takes wasn't measured. The GUIDs of
the four sets are the ones on the development machine: each is checked against
the set's English name before it is used, and a set that doesn't match is
searched for by name among all registered ones, at about 0.5 ms per set.

The data of a query that holds several counters doesn't come back in the order
they were added. Each counter, with its base, has a query of its own, and the
position of each in the answer comes from `PerfQueryCounterInfo`; a test with
the base answered first covers it. A query opened on one thread and read on
another returned a plausible percentage (a test covers it); the pages say
nothing about threads, as with PDH.

## 59. The window keeps its opening size and takes the focus windows-reactor 0.101 gives it

**Decision.** `window_visuals` asks for a client height of 800 DIPs plus
`widgets::WINDOW_CAPTION_HEIGHT` (31), so the window opens as tall as it did
on windows-reactor 0.100. The check box in the title bar takes focus when the
window loads, and the app keeps that.

**Why.** Moving to 0.101 (#265) changed two things the toolkit decides.
`client_size` counts the native caption: 0.100 resized the client area and
left the caption on top of it, so a request for 800 gave a window with 800
under a 31 px caption, and 0.101 gives 800 in all. The captures went from 1196
by 839 to 1196 by 808 at 100%, and the content area lost 31 px. Adding the
caption back restores the old size, and every capture is 1196 by 839 again.
The focus is the other one: 0.101 focuses the first focusable element when a
window loads, with no setting to turn it off. UI Automation names the "Show
advanced settings" check box as focused (0.100 left the title bar there), and
the capture shows its focus ring. Taking the check box out of the tab order
would hide it from the keyboard, so the ring stays.

**Alternative.** Take the 800 as the whole window and live with 31 px less
page. That changes every page's look for a toolkit detail.

**Cost.** The 31 is the caption's height at 100% scale, and it's added in DIPs
while the toolkit measures the caption in pixels. At 100% it was checked
(captures are 1196 by 839). At other scales it was only computed, from
`GetSystemMetricsForDpi` (caption, size frame and padded border): 38 px at
120% against 39 for 31 DIPs, 45 against 46 at 150%, 52 against 54 at 175%, 58
against 62 at 200%, so the window opens up to 4 px taller than before there.
The window's minimum height (decision 44) is not changed. A change of the
caption in a Windows or toolkit update shifts the height by the difference.
Check the capture size after a bump.

**Work the toolkit refuses.** 0.100 could refuse background work
(`spawn_background_with_rejection`), and the app turned that into "SysPilot is
too busy to check on the service right now" or "couldn't confirm that the
service got that". 0.101 has no such path. `spawn_background` runs the work on
the system thread pool and, if the pool can't take it (an allocation failure),
panics with "allocation failed", which the release build's `panic = "abort"`
turns into the end of the app; there is no way to catch it and show a message.
Its message queue has no fixed limit, so an answer is no longer replaced by a
queue-full refusal, and a message sent after the window closed is dropped,
which is the app ending anyway. The refusal messages, their wording and the
retry paths they needed are gone.

## 60. The app calls a contested setting "Keeps changing"

**Decision.** The badge of a tweak, a tuning device, a history line and the
Power item that something keeps changing reads **Keeps changing**, not
"Contested". The engine, the protocol (`ActionState::Contested`,
`TuningState::Contested`, `HistoryKind::Contested`), the command line's output
and the docs about the enforcement state machine keep "contested": it names a
state of the machine, and the command line's words are an interface for
scripts (the glossary's last paragraph).

**Why.** "Contested" is a developer's word, and the Simple level shows it to
people who haven't read the enforcement document. The badge says what the
user can see: something keeps changing the setting. It is 14 characters
against 9, which is why the pages that show it were captured before and after
(#79).

**Alternative.** Rename the state in the protocol too. That changes a message
and needs a `PROTOCOL_VERSION` bump for a word the user never reads there.

## 61. Two entries that set one value to different data are refused, and the later one of a stored pair isn't enforced

**Decision.** Turning on a tweak, saving a custom action that is on, and applying a
profile are refused when an entry that is on sets the same target to different
data. The target is a registry value (scope, key and name), a service's start type,
or a power setting (the plugged in and on battery values are told apart, so one
entry may set one and another the other). A command has no single target and
never clashes. The refusal is `Invalid` with a line that names both entries:
"Other first value sets the same setting as First scratch value, but to something else.
Turn First scratch value off first." The registry path is in the history, not in
that line. Same data on both is no clash. The pure check is `engine::clash`, with
`Action::conflict_target` underneath; it adds no message and no field, so
`PROTOCOL_VERSION` stays.

A profile saved before this holds such a pair on some machines. The service
starts anyway and doesn't touch the file. Entries are put in an order: those that
have applied something first, in the order they applied it, then the others, tweaks
as they were turned on and then custom actions as they are listed. An entry that
clashes with an earlier one that is enforced is not enforced: it applies nothing,
puts back what it applied, and shows Failed with the same line, with one history
line that names the value. The line is written once: a start that finds it in the
history doesn't add it again. The entry stays turned on in the profile. An entry
that clashes only with a refused one is enforced. Turning the earlier one off lets
the later one apply at once.

The order picks which entry is kept, and no saved original depends on it. A unit's
saved original is the value the unit before it left, so putting one back out of
turn writes a value another unit wants and leaves the units after it holding a
value that was never the original. Say a custom action set a value to 9 over 7,
then a tweak set it to 1 over 9. The tweak's saved original is 9. Whichever of the
two is refused, its change is not written back while a unit that stays sets the
same target (the same registry value, start type or power source, for the same
user or plan). The unit after it takes over its saved original, as a link leaves a
list, so the tweak's 9 becomes the 7; the units that stay write their own data
again if the value is the refused unit's, with no history line. A kept unit that
is contested is left to its own retry, and a value that is neither one's is a
change from outside, counted as drift like any other. Turning every entry off
then restores the 7 whatever order the units were applied in: after a late read of
`applied.toml` (decision 54), for an entry whose units were applied apart, per
user, and for three entries in a chain with the one in the middle refused. The
order still prefers the entry applied first, so that the unit most often left in
place is the one that holds the original.

**Why.** Each restore by one entry is drift to the other. After three restores one
becomes contested, and the two then trade the value once per back-off, up to an
hour apart, with a history that blames "another program" (#283). Neither entry is
wrong, and the engine can't tell which the user means, so a pair can't be turned
on. For a stored pair, refusing to start or rewriting the profile would be worse
than showing a Failed entry. The hand-off is where the units are loaded and
reverted, so a late read, which the profile-time ranking can't see, is covered
too.

**Alternative.** Leave units that share a value out of each other's drift
accounting. That keeps both enabled and still has them overwrite each other on
every trigger, so the value depends on the order of events.

**Cost.** For entries that have applied nothing yet the order between a tweak and a
custom action is a rule, not a record: the profile doesn't say which was turned on
first. The applied order is of an entry's first unit, and the start ranks by the
profile's order until `applied.toml` is read, so for an entry whose units were
applied apart (per user, or one with several actions) or a late read the kept
entry can be the one applied later. That only chooses the winner: the original is
handed over as described, and the refused entry's own change is never written
back over the kept one's. A power unit is handed over per source; the sources no
kept unit sets are reverted as usual. The hand-off needs the same exact target. A
registry `Start` or `DelayedAutostart` value and a service action on that service
clash, and write one setting, but their originals are a number and a start type
that don't map one to one (`Start` `2` is automatic with or without a delay, a
value can be absent, and reverting a start type writes the delay of an automatic
original). The snapshot isn't converted: a guess would lose the delay or the
absent value. A unit that isn't wanted and overlaps a unit that stays is held
instead, whether its entry is refused, agrees with the kept one (`Start` `4`
and disabled) or was only turned off. Nothing is written for it, it stays in
`applied.toml` with its snapshot, flagged `held` and as a revert still to do (so
that it's left out of enforcement), and one history line says it's waiting. The
line is information, not a failure: nothing was tried. It says "another way"
only when the data differs. The units that stay write their own data again if
the value is the held unit's. When no unit that stays overlaps it any more (the
kept entry is off, or the refusal is lifted, which makes the unit wanted
again), the flags are cleared and it's reverted as usual with its own snapshot,
so a revert that then fails is told once like any other. Units are reverted
newest first, so turning every entry off puts each original back in turn: the
held unit's is the last write. The price is that an original stays held for as
long as the entry it overlaps is on. The fake services show a `Start` value
written in the registry at once, where the service control manager caches the
start type until a restart; the hold writes nothing for the held unit, so it
doesn't depend on which of the two a read sees. The same holds for one registry value reached through `CurrentControlSet`
and through `ControlSet001` in the machine hive, which `conflict_target` reads as one key (the
current control set is 1 on a machine that started normally; one that fell back
to the last known good configuration is 2, where a refusal can happen that isn't
needed, but never one that's missed), and whose snapshots may belong to two
values, so they aren't handed over either. The current control set's own number
(`ControlSet002`) isn't read: that needs the registry, which `proto` doesn't
touch, and `clash` takes plain data. Names are compared one character at a time after mapping each to
upper case when that is one character, as `RtlUpcaseUnicodeChar` does, so the
Greek final sigma is the same name as the other and the Kelvin sign is not a `k`.
Windows' table and Rust's may differ for a character added to Unicode recently,
which no name a person types has. A registry action on
`SYSTEM\CurrentControlSet\Services\<name>\Start` or `\DelayedAutostart` and a
service action on the same service are one target (a delayed automatic start counts
as `Start` `2` and `DelayedAutostart` `1`, an automatic one as `2` and `0`; the
service action writes the second only for an automatic start, as
`win/services.rs` does). The same key through `ControlSet001` is the same path
(above); one through another control set isn't recognised. The line that tells a refusal is
checked against the history that was read: a start that couldn't read
`history.toml` adds it once more, so it can show twice after that start. Two entries that set different keys that Windows ties together
(a policy and the setting it overrides) aren't found: that needs knowledge of the
catalog, which the catalog's own one-owner-per-target test covers for built-in
tweaks.

## 62. Enter and Escape in the text boxes go through a border; the dialogs keep their own keys

**Decision.** Each text box of the app sits in a plain `Border` (no padding,
line or fill) that listens to `PreviewKeyDown`, and `crates/ui/src/keys.rs`
decides what the press does. Enter confirms where the box has one obvious
action; Escape cancels or clears:

| Box | Enter | Escape |
| --- | --- | --- |
| New name of a plan being renamed | Save, when Save is enabled | Cancel |
| Name of a new plan | Add, when Add is enabled | Empties the box |
| Any text box of the custom action form | "Add and turn on" (an incomplete form says what is missing, as the button does) | Clears what was typed, keeps the kind of action |
| Tweak filter | Nothing: the list follows the text as it is typed | Clears it, as "Clear" does |
| "Find a setting" (decision 108) | Nothing, as in the filter | Empties it, which brings the page back |

A held key (a repeat) and a press with Shift, Control, Alt or the Windows key
are ignored, so one Enter adds one plan and not two. A press that does
something is taken, so the box never sees it; any other goes on as before.

The dialogs and the number boxes are left to the toolkit. A `ContentDialog`
presses its focused button on Enter and closes on Escape. The dialogs that
delete open on Cancel (#106), so Enter there keeps what the user has; the
dialog for a tweak that weakens security does too (decision 76). The others
open on their action button, so Enter does what they offer. A runner check
confirmed this for all six dialogs (#326), before decision 76.

**Why.** windows-reactor 0.101 has `KeyAccelerator`, but only on `Button` and
`Grid`, for Enter and a few other keys and no Escape, and `on_preview_key_down`
exists on `Border` only. A key press tunnels from the window down through
every ancestor of the focused element, so a border around a box hears it
before the box does and can take it. What a key does stays in pure functions
with tests; the border is the only toolkit wiring.

**Alternative.** A key accelerator on a page's `Grid`: it can't tell which box
has the focus (Enter in a choice box or on a button must keep its meaning) and
has no Escape.

**Cost.** A border per box, and a new handler at every draw (the toolkit
compares handlers by identity), which costs nothing on these pages because
none draws every second. Escape in the add forms drops what was typed with no
way back, as Clear does for the filter. The wiring can only be checked with a
window, so Enter and Escape were pressed in every box and dialog of `--demo`
on a runner, on main and on the change.


## 63. Readings belong to a sensor set, and a lost stream ends them

**Decision.** The app drops every stored reading when the listener ends or
cannot be opened, and a page is lent the stored readings only while their
sensor-set generation equals the one of the sensor list it shows
(`Trends::of_set`, used by `App::with_trends`). The readings stay stored, so
they show once the list of their set has loaded.

**Why.** The service numbers its sensor sets from 0 in every process, so after
a restart with the app open the first set has the generation the old one had.
`Trends::push` starts over only when the generation changes, and kept the old
readings, possibly under another sensor. Separately, after a change of set the
samples of the new one arrive up to about 1.2 s before the new list, and rows
looked up by sensor ID showed another sensor's value.

**Alternative.** Putting a process identifier in the section header would
tell restarts apart, and changes the protocol.

**Cost.** A stream that drops and reconnects at once also starts the charts
empty; they fill again from the next sample.

## 64. A failed restore of the thread affinity is returned, not asserted

**Decision.** `ThreadPin` (`crates/hw/src/bus/pawn.rs`) has no `Drop`. Every
path ends in `ThreadPin::release`, which returns the failure of the restore of
the previous affinity. `PawnMsr::read` returns it in place of the value, and
`PawnMsr::read_many` puts it in the last result of the batch, which keeps one
result per request.

**Why.** The restore was checked only by `debug_assert`, so in a release build
a failure left the sampling thread pinned to one processor with no sign of it.

**Alternative.** Logging the failure was not taken: the hub has no log to
write to. A provider treats an error in the batch as a missing reading, so the
sensor goes blank for that sample instead of the failure going unseen.

**Cost.** A good reading is lost when its restore fails, and a panic between
pin and release leaves the thread pinned, which ends with that thread because
nothing in the sampling path catches a panic.

## 65. An MSR read checks the processor after the pin

**Decision.** After a `SetThreadGroupAffinity` that moves the thread,
`ThreadPin` asks `GetCurrentProcessorNumberEx` which processor it runs on. If
that isn't the target, it calls `SwitchToThread` once and asks again; if the
thread is still elsewhere, the read is skipped with an error and the affinity
is restored. A move that didn't land leaves the pin without a confirmed
processor, so the next request for the same processor pins and checks again.

**Why.** Only the `SetThreadAffinityMask` page says the thread "is rescheduled
on one of the allowable processors", and no page says it happens before the
call returns. The `SetThreadGroupAffinity` page doesn't mention it. An MSR
read on the wrong processor gives a plausible value for the wrong core, so the
read is never made unconfirmed.

**Alternative.** Waiting or retrying more than once was not taken: a sampling
tick would block on a thread the scheduler is not moving, and a skipped sample
costs one reading.

**Cost.** One more call per pin or move, not per register.

## 66. The package test caches WiX's cabinets and the WiX tool

**Decision.** `cargo xtask package` passes `-cabcache target\wix-cabinet-cache`
to `wix build` for a test instance, never for the product. It installs the
pinned WiX tool into `<tool root>\syspilot-wix\<version>` (`RUNNER_TOOL_CACHE`
on a runner, `%LOCALAPPDATA%` elsewhere), and the CI package job caches that
folder and `~\.wix` with `actions/cache`, keyed on a hash of `wix.rs`, which
pins the version.

**Why.** On CI the package test was 97 s once the PawnIO modules were in the
packages: 46 s of `wix build`, 22 s of installing WiX (16 s to download it, 3 s
for its first start and 3 s for the Util extension) and 25 s of installing,
updating and removing. The test builds two packages from the same
files, one version apart, and WiX keys a cached cabinet on the content of its
files, so the second build takes 1 s and not 23 s. A cache of `target\` strips
the top-level files of each directory in it, so the tool folder lived there as
a stripped copy that packaging deleted and installed again each run.
Outside `target\` nothing strips it. With both changes the step is 56 s.

**Alternative.** Building the two packages in parallel: the same 23 s of CPU on
two cores, and a second `wix` process sharing `~\.wix`. The cache needs
neither.

**Cost.** A release package is built from scratch, so a bug in the cache can't
reach one. A stale cabinet cache can't ship a wrong file: WiX compares the
content of the files in it. The tool lives outside the checkout, so a machine
that built before has one more folder in `%LOCALAPPDATA%`.

## 67. The signers file accepts one option, and a key is retired by deleting its line

**Decision.** `parse_signers` (`crates/update/src/sshsig.rs`) reads
`installer/update-signers` with the OpenSSH line shape and accepts one option,
`namespaces="syspilot-update"`. Any other option (`valid-before`,
`valid-after`, `cert-authority`, an unknown one), a second `namespaces`, or a
namespace list with anything besides `syspilot-update` is an error that names
the line and the option. A key is retired by removing its line.

**Why.** The parser kept every `ssh-ed25519` key and skipped what stood in
front of it. `ssh-keygen -Y verify` honours `valid-before`, so a maintainer
who retired a key with it would see `ssh-keygen` refuse the key while the
updater went on trusting it, and a package signed with it later would install
as LocalSystem. The updater has no clock it can trust to enforce an expiry.

**Alternative.** Honouring `valid-before` against the system clock was not
taken: a machine with a wrong clock would accept a retired key. Ignoring
options as before was the bug.

**Cost.** A bad line fails every update check (fail closed) and not the build:
the file is compiled in and `trusted_keys` parses it at run time. The test
`the_signers_file_in_the_repository_parses_to_its_key` parses the real file in
CI, so an edit that breaks it fails the merge.

## 68. The companion looks for Windows Installer's mutex and never takes it

**Decision.** The companion decides that Windows Installer is busy by opening
`Global\_MSIExecute` with `SYNCHRONIZE` access: if the open succeeds, or fails
with anything but "not found", an installation runs. It does not wait on the
mutex, and it never owns it, not even for an instant.

**Why.** The Microsoft page "_MSIExecute Mutex" says an installer call returns
`ERROR_INSTALL_ALREADY_RUNNING` (1618) while the mutex is set, and says
nothing of waiting for it. The probe used to take the mutex with
`WaitForSingleObject(.., 0)` and give it back, every 500 ms. An installation
that started inside that gap could see the mutex set and fail with 1618,
which would fail the update the companion was following. I could not make
that happen: eight installs and removals of a test package, with a thread
taking and releasing the mutex in a loop, all exited 0. The mutex is held for
nearly the whole run, so the loop took it only four times, at the edges, and
that says only that the window is narrow. The documentation gives no reason to
bet the update on it.

Existence tells installing from idle. On a machine with no installation the
mutex does not exist. Polling every 5 ms during an install of a test package
found it in 276 of 281 polls (the misses are the first milliseconds, before the
installer runs its sequence), and it was gone again when the install exited;
the removal did the same, 368 of 372.

**Alternative.** `QueryServiceStatusEx` on the `msiserver` service, which the
same page offers before starting an installation. The service stays running
for a while after an installation and starts for other work, so it says
nothing about whether one runs.

**Cost.** The existence rule is measured, not documented. A mutex of that name
that exists for another reason, or an installer that keeps it between
sequences, would read as busy; the watch's timeouts bound that wait, as they
bound a mutex that can't be opened.

## 69. The first load asks for what waits for the sensor worker apart from the rest

**Decision.** While the app has no hardware answers (the first load, and the
first one after the service was lost), it asks for them on a connection of
their own, in a background job beside the load: the sensors, the system
information and the status, in that order (`Backend::load_hardware`). The load
asks for the rest (hello, profile, history, catalog, states) as before, without
them (`Backend::load_without_hardware`), and the app shows its pages when that
is in. A load with the hardware answers in hand asks for everything on one
connection, as it did. `LoadProgress` ends the round when both parts have
answered, so that the answer of a failed round isn't taken for the next one's,
and `Snapshot::over` keeps the hardware answers that came before the rest. The
listener still starts first (decision 42), and the generation check on
readings is unchanged (decision 63).

A page that needs them (`Page::needs_hardware`: Performance, Power, Time and
language, Sensors, Fans, Tuning, System) shows a ring and "Loading from the
service..." until they are in. Home, Settings and the tweak pages show at once;
Settings leaves out its update and hardware access rows until the status is in,
and its logging line names no folder until then. Home
says "Loading the sensors…" under "Right now" and leaves out the driver card
and the update and problem banners, which arrive with the status, and its
headline says "Checking your PC" in the neutral tone instead of "Everything is
in place", since the tuning and power problems arrive with the status too. The demo has
a `slow-hardware` scenario that delays the second part by 1.2 s, and the tests
hold it with a named fake.

**Why.** The service answers `Sensors` after its sensor worker has probed the
machine, and the app made its eight requests one after the other, so nothing
showed before the probe ended. Putting the status and the system information
in the first part was tried first and gained nothing: `report_pending` in
`worker.rs` is true while any probe is under way, so the service parks both
behind the probe the sensors request starts (median Home 1,554 ms against
1,550 ms for the whole load, 10 runs each, with the probe held at 1.1 s). With
the three apart the first screen no longer depends on the probe
(`docs/architecture/overhead.md` has the runs).

**Alternatives.** Having the service answer `Status` and `SystemInfo` while
the probe runs does not replace the split in the app. The driver state, the
features, the fan layout and the whole system inventory are the probe's
output, so an answer without it needs a "still looking" value in the messages
(a new `DriverState`, a pending flag on `SystemInfo`, a protocol bump) and a
status change to tell clients when the look ends. And the app's load asks for
`Sensors` in the same sequence, which waits for the probe by design, so the
first screen would still wait for it unless the app takes the list apart, which
is the split this entry makes. Keeping the pages that need the status on the
"Connecting" page was dropped: it says the service isn't reached, and it is.

**Cost.** The gain exists only where the probe is slow. On this machine the
sensor list takes about 0.12 s since decision 58, and the first screen is held
back by the toolkit's start-up for longer than that, so the first screen moved
by 36 ms, inside the spread of the runs. The pages that need the hardware
answers wait on their own for as long as before. The first load holds a second
connection open until its answers are in.

## 70. The app keeps the preferences of the user signed in to the session

**Decision.** The app's preferences (`app.toml`: level, theme, the note about
the Advanced level, hidden sensors) belong to the user signed in to the
Windows session the app runs in, and are kept in that user's own
`%LOCALAPPDATA%\<instance>`, whichever account the app runs as. The session's
user is read with `WTSQuerySessionInformationW` (`WTSUserName` and
`WTSDomainName` of `WTS_CURRENT_SESSION`), resolved to a SID with
`LookupAccountNameW`, and mapped to the profile folder through the
`ProfileImagePath` value of that SID's key under
`HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList`, plus
`AppData\Local\<instance>`. Microsoft documents the two calls:
[WTSQuerySessionInformationW](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsquerysessioninformationw)
and [LookupAccountNameW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-lookupaccountnamew).
The `ProfileList` key and its `ProfileImagePath` value appear in
[a Windows Server article on cleaning up profiles](https://learn.microsoft.com/en-us/troubleshoot/windows-server/support-tools/scripts-to-cleanup-profile-folder-information-and-prevent-temp-user-profiles-from-being-created),
which is the only Microsoft page found that names them; no API takes a SID and
returns the profile folder without that user's token, which an administrator
can't get.

When the running account is that user (a user who elevated themself, or no
elevation), nothing changes: the file is the one in the account's own
`%LOCALAPPDATA%`. When it is another account, the app reads and writes the
signed-in user's file through a walk of the folder chain
(`crates/ui/src/user_folder.rs`): each folder from the profile folder down to
the instance's is opened without following a link, must be on the volume of
the Windows directory and owned by the signed-in user, SYSTEM or
Administrators, and stays open until the read or write ends, so that none can
be swapped meanwhile. The file is never named by path: it is read, made,
removed and renamed by name inside the instance folder's handle
(`crates/ui/src/relative_file.rs`, `NtCreateFile` with a root directory). It is
read without following a link, and only when it has one name (a hard link
would let the user point it at a file they can't read, #358), and written as a new sibling renamed over it,
after removing whatever stood at the sibling's name. The checks that open a directory without following links, hold
it and compare volumes are the ones the update companion's placement uses
(`crates/ui/src/folder_checks.rs`). If the instance's folder is missing, the
app makes it, owned by Administrators. Every folder below the profile
folder is opened, or made, by name inside the held folder above it, not by
path, so a mount point set on a held folder can't lead the walk out of the
profile (#358).

A failed check (the profile isn't listed, is on another volume, a folder is a
link or has another owner) sends the read and the write to the running
account's own file, silently. Load and save choose the file by the same walk,
so what a save leaves is what the next load reads. When the checks pass, the
user's file is the one, and a write that then fails (a full disk, a blocked
name, a folder that became a junction meanwhile) is an error the app shows with
its existing "couldn't be saved" notice. A fallback there would put the choice
in a file the next start doesn't read. A signed-in user who has no file yet
gets the defaults; the running account's file is read only when the user's
folder is refused. No protocol or service change.

**Why.** Windows asks for an administrator's credentials when the user is a
standard user (#42), so the elevated app runs as the administrator, in the
user's session. Keyed to the process's account, every standard user who
elevates with the same administrator shares that administrator's file, and a
theme or level the user chose in an earlier start isn't found (#43). The
signed-in user is who sees the window.

The user owns the folders on the way and can replace any of them with a junction
at any moment, while the app has more rights than they do. A path-based write
by the administrator would land wherever the junction points. That is why the
chain is held open and checked instead of joined from a string, and why a
failed check falls back instead of trusting a path that looks right.

Holding the chain is not enough for the file in it. The share mode stops a
rename or a delete, but the user can open the instance folder, while it is
empty, with write access and set a mount point on it (`FSCTL_SET_REPARSE_POINT`),
after which every path through it re-parses into the target. So the file is
opened relative to the held handle. The system then refuses to resolve a name in
a folder that has become a junction (error 1921), so the read or write fails
and nothing reaches the target. Win32 has no open relative to a handle, and
`SetFileInformationByHandle` rejects a rename record with a root directory
(error 87), so the calls are `NtCreateFile` and `NtSetInformationFile`, wrapped
in `relative_file.rs`.

The profile folder comes from the registry list (only administrators write it), not
from `%USERPROFILE%` or `%LOCALAPPDATA%`, which the user sets and the elevated
process takes from its own profile. `ProfileImagePath` is read unexpanded, and
only `%SystemDrive%`, with the drive of the Windows directory, is expanded:
`machine_text` would expand it with the process environment.

**Alternatives.** One file per instance under `%ProgramData%` was dropped: it
makes the preferences per machine, not per user, so one user's theme or hidden
sensors would apply to the next, and every write would need the service or an
administrator. "Preferences belong to the account that runs the app" (the other
question in #43) is what the app did; it is only right when the user and the
administrator are the same person. Asking the service for the preferences was
dropped: they would cross the pipe for what is a user's own file, and the
service has no reason to know them.

**Cost.** A profile on another volume than Windows, or in a folder that isn't
where the list says, falls back to the administrator's file, as does a folder
whose owner is neither the user, SYSTEM nor Administrators. A redirected
`LocalAppData` isn't followed. The lookup runs at start and costs a handful of
Win32 calls; resolving a domain user's name may take longer while the domain
controller is out of reach. A folder the app makes in the user's profile is
owned by Administrators, and the user keeps full control through inheritance.
Uninstalling already removes the file from every profile
(`remove_user_preferences`). Not checked on a machine with a standard user and
a separate administrator: the tests use a fake session and scratch folders.
The manual check is on #43.

## 71. With only the log reading, the service samples at its interval

**Decision.** The service asks the sensor worker for a sample every second
while a sensor client is connected or a fan curve is followed. While only the
log reads (logging on, no sensor client, no curve) it asks once per log
interval, 5 s by default and at most 30 s (`sample_period` and
`LOG_SAMPLE_CAP` in `host.rs`). `settle` pulls the next sample in to one
second after the last when a client or a curve appears, so nobody waits for
the log's pace, and the sample that finds the last client gone is the one that
slows the pace again. The first row is still written at once, when logging
is turned on.

The pieces that depend on the pace changed with it:

- The worker told its hub that one second passed per request, which keeps a
  provider with a period of 2 or 5 s (volumes, DIMM temperatures, chipset) in
  phase. At one request per 5 s that would read a 5 s provider every 25 s.
  `syspilot-sensors` now counts the whole seconds since its last read
  (`seconds_between`), also after a stall. The protocol is unchanged.
- The logger decides whether a row is due on the instant the sample was
  scheduled for, on the monotonic clock, and uses the wall clock only for the
  row's timestamp. When the pace is the interval, the samples sit exactly one
  interval apart on that schedule, while the wall times of their reads differ
  by how long the worker took to answer (400 ms for one, 50 ms for the next)
  and by the steps of the clock the service itself makes. Deciding on those
  lost the row: the next one came a whole interval later, up to 30 s with the
  cap. A tolerance on the wall-clock gap (a fixed 250 ms first, then half a
  period) was dropped: it has to be sized to the jitter and to the steps, and
  the schedule needs no size.

**Why.** `SensorLogger::record` dropped every sample before the row was due,
so with the default interval four of five samples cost a round trip to the
worker and a read of every due provider for nothing, for as long as logging
stayed on with the app closed. That is the state of a service that logs.

**Alternatives.** Sampling at the interval with no cap was dropped: the
processor's energy meter (`EnergyMeter::watts`) starts over when more than 60 s
have passed, so a row at an interval of an hour would carry no power. The cap
is half of that limit. Sending the elapsed seconds to the worker in the request
was dropped to keep the worker's protocol as it is; the worker measures them.

**Cost.** A rate or an average in a row now covers the interval, not the last
second: the power and the network and storage rates of a row at 5 s are the
mean over those 5 s, which is closer to what a log wants. A row can be up to one
interval late once, when the last client leaves between two rows. With an
interval of an hour the service wakes every 30 s for the log, 120 times a row.

## 72. A registry value of more than 1 MiB reads as an error

**Decision.** `WinRegistry::read` (`crates/engine/src/win/registry.rs`)
buffers at most 1 MiB (`VALUE_MAX_BYTES`) and makes at most eight reads
(`VALUE_ATTEMPTS`) of a value that answers `ERROR_MORE_DATA`. A value past the
cap, or one still larger than the buffer after eight reads, fails the read with
`OsErrorKind::Other`, not a larger allocation. The enforcer reports it as the
action's failed state, with the size in the message (`expected a value of at
most 1048576 bytes | received: N bytes`), like any other failed read.
`proto::win::read_text_growing` bounds `machine_text` the same way.

**Why.** The service reads `Hive::User` values as LocalSystem, and the signed-in
user can write them. The read grew its buffer to whatever size the call
reported, so a large `REG_BINARY` under a watched value cost tens of MB on every
watch event, against a 5 MB budget, and a value rewritten larger between the
calls kept the loop going. No catalog value is near 1 MiB.

**Alternatives.** Skipping the value (reading it as absent) was dropped: a unit
whose desired value is "absent" would then count as compliant on a value that is
there. An error keeps the state honest.

**Cost.** A real value of more than 1 MiB can't be a unit's target or be
restored from a snapshot. None exists in the catalog; a recipe that needs one
fails visibly.

## 73. A reset that failed is looked at again, three times, then left alone

**Decision.** When the reset that puts a card's defaults back fails (the tuner
reports a problem for the card, or fails or times out), the service schedules
one more look 1, 2 and 4 minutes after the first, second and third failure of
the round (`RESET_RETRY` and `RESET_RETRIES` in `tuning.rs`), counted again at
each trigger. The failure is a history line, "The defaults couldn't be put
back", told once per reason like a failed apply. After the third retry the card
is left alone until the next trigger.

**Why.** The round's looks (0, 45 and 180 s) were the only tries. A reset that
failed at all three, from a tuner that hung or a driver that was busy, left the
card with values nobody asked for until a wake or a sign-in, while the Tuning
page said the setting was off. A failed apply schedules its look (the survival
look), a failed reset did not.

**Alternatives.** Retrying every minute until it works was dropped: a driver
that refuses a reset for good would keep a timer running for as long as the
service does, against the rule that a timeout exists only while something is
due. The doubling and the three tries are those of the clock sync
(`SYNC_RETRY`); both retry something that a busy or not yet ready system
usually accepts a little later.

**Cost.** Up to three more looks, each followed by a reset, after a reset that
never works, in the minutes after the setting was turned off.

## 74. A download is one open file until it has its package's name

**Decision.** The updater creates `<package>.part` with `CREATE_NEW`, asking
for read, write and `DELETE` access and sharing only reading
(`PartialDownload`, `crates/update/src/partial.rs`). It writes the download
through that handle, seeks back to the start and hashes through it, and renames
it to the package's name through it too (`SetFileInformationByHandle` with
`FileRenameInfo`, replacing a file that nobody holds). Only then does it close
the handle. A file that is already there, or that another updater holds, is not
touched: the install fails with "Something still has the last download open.
Try again in a few minutes." and the first updater finishes. The sentence
doesn't name the other updater because the same error also comes from a virus
scanner or a leftover that couldn't be deleted, and the updater can't tell
them apart. A hash that
doesn't match, or a rename that fails, closes the handle and deletes the file.

**Why.** The updater created the file, closed it, opened it again by path to
hash it and renamed it by path, and a default open shares reading, writing and
deleting. Decision 50 leaves an updater running when the service stops, so after
a restart a user's "Install now" starts a second updater in the same directory
while the first downloads. Its `clear_downloads` could delete the `.part` and
its `File::create` could truncate it, so the first updater could hash complete
bytes and then rename a file the second had rewritten: Windows Installer would
run bytes no one had hashed. With the one handle, no step between the hash and
the rename can be reached by anyone else. The name of the package is only ever
given by that rename, so what it holds is always a file that was verified, even
if another verified package replaces it later.

**Alternatives.** A name made of the process id, so that two updaters never meet
on the `.part`: they would meet at the rename instead, and each would download
30 MiB to find out. Keeping the handle open until Windows Installer has the
package: `install` returns once `msiexec` is started and the updater exits, so
nothing waits for the installer's open; and a handle with write access that
shares only reading may refuse the installer's own read-only open of the file.
Closing the handle before the rename and renaming by path, as `fs::rename` does,
which is the window this closes.

**Cost.** A leftover `.part` of the same version that something holds open (a
virus scanner, an updater that is still running) stops the next installation
until it lets go, where `File::create` used to truncate it. One more feature of
`windows-sys` (`Win32_Storage_FileSystem`) and one module with `unsafe` for the
rename request. The updater is not `syspilot-svc.exe`, so the size budget isn't
touched. One window stays: the handle is closed once the package has its name,
and `msiexec` opens the package some moments after it starts, so a second
updater's `clear_downloads` can delete it in between. That installation fails
with Windows Installer's "can't open package" and nothing installs; no
unverified bytes get in, because the name only ever comes from the rename.

## 75. A replacement sensor worker is kept when its sensor list differs

**Decision.** A worker that replaces one the service gave up on is kept
whatever sensors it lists. `WorkerProvider` keeps the list the hub was built
from and matches the replacement's sensors to it by spec (device, class, key,
label, kind), not by position (`Placement` in `crates/svc/src/worker.rs`). A
sensor the hub holds and the replacement no longer lists reads nothing; one the
replacement lists and the hub doesn't is not read until the hub is built again,
which the service does when nothing reads and no client is connected, or the
driver changes.
The hub, the section's layout and the generation are not touched. An answer
with a different number of values than the worker listed still replaces the
worker, as before.

**Why.** The replacement was kept only when its list equalled the hub's. A
probe doesn't give the same list twice: the network provider lists the adapters
connected at that moment, the volume provider the fixed volumes it can read, and
a chip the channels that carry a real value at the probe. A
changed list sent the replacement back to `Down`, which tried again after 5 s,
then 10, up to 60 s, each time with a full probe, so every sensor read nothing
for as long as the hub lived. Worse for fan control, a plan reaches a worker
only with a sample request, and a rejected replacement was never asked for one.
The recovery of decision 18 (a worker hands back a channel that a killed one
left in manual mode, when it gets its first plan) therefore never ran on that
machine. A kept replacement is sampled at once, and that sample carries the plan.

**Alternatives.** Building the hub again when the list differs (a new
generation, `Hub::new`, a new section layout) was dropped. It needs a way for a
provider to tell the host, which the `Provider` trait has none for, and a way
to hand the worker that has already probed to the next `providers` call. Every
client holding the old list would also be told to fetch it again, at a time
nothing they did caused. Giving a rejected replacement the plan before judging
its list was dropped because it fixes the fans and not the values, and ends a
worker that is healthy.

**Cost.** A hub that lives long (the log is on) can hold a list that is out of
date: it misses a network adapter that connected after it was built, and shows
nothing for one that went away, until the next time it is built. That is what it
did before a worker failed, since the hub's list never changed while it lived.
A sensor whose label changes between probes reads nothing in the replacement,
because the match is on the whole spec.

## 76. The dialog for a tweak that weakens security opens on Cancel

**Decision.** `Dialog::Weakens` opens with focus on Cancel, through
`Dialog::default_button` and `ContentDialog::default_button`, as the three
dialogs that delete do (#106). Enter or Space pressed as it appears closes it
and leaves the tweak off. "Turn on anyway" takes a Tab or a click. The other
two dialogs, the Advanced level and a device's tuning values, still open on
their action button.

**Why.** Decision 62 left this dialog on its action button on the ground that a
tweak can be turned off again. That holds for the setting, but not for the
exposure: the PC is less protected from the moment the request is applied. A
dialog that exists to slow that down shouldn't be passed by a key that was
already on its way. The answer that changes nothing is the safe default for
"is this what you meant?".

**Alternative.** Leaving it on the action button and relying on the wording
alone was dropped: the text is read after the key has been pressed. Moving the
other two dialogs the same way was not asked for: showing a level changes no
setting, and the tuning dialog is about unstable clocks, not about protection.

**Cost.** One more key press for someone who turns such a tweak on on purpose.

## 77. An apply that failed keeps its unit when the state isn't the snapshot

**Decision.** When the first write of a unit fails, the engine reads the state
again (`ops::holds_snapshot`). A state that still equals the saved original
drops the unit, as before: nothing changed, the next reconcile captures the
original again. Any other state, or one that can't be read, keeps the unit with
its snapshot and the failure as its problem, so that turning the entry off
writes the original back. A command holds no state and is always dropped:
running its `undo` for an `apply` that failed would undo something that never
worked. A registry revert whose original is an absent value reads the value
first and deletes nothing when it is absent already: an apply that made the
key and was refused the value leaves exactly that, and deleting what isn't
there fails when the key can't be opened for writing, which would keep the
revert pending for good.

**Why.** The Windows backends make several writes. A power plan gets its AC
value, then its DC value, then `PowerSetActiveScheme` for the active plan; a
service gets its start type from `ChangeServiceConfigW` and then its delayed-start
flag from `ChangeServiceConfig2W`; a registry write can create keys before
`RegSetValueExW` fails. A failure after the first of these leaves the value
changed. The unit and its snapshot were dropped on the belief that nothing was
written, so the next reconcile read the tweaked value as the original, the
failure repeated, and turning the entry off reverted nothing: the system kept
the tweak for good.

**Alternatives.** Keeping every unit whose apply failed was dropped: a refusal
that changed nothing (a protected key) would leave a unit that reverts by
writing the value it already has, and a history line for a revert nobody needed.
Having each backend undo its own partial work was dropped because an undo can
fail the same way as the write.

**Cost.** A kept unit is not captured again, so it is tried again only by its
triggers (boot, change, an interval, "Apply again") and no longer by every
reconcile. Its state reads as the value it holds: after a refused activation the
active plan's values are in place and show Compliant though they take effect
only at the next activation.

## 78. Identical cards are held back for confirmation when their keys change

**Decision.** A tuning device's key is `gpu.amd-<DEV>.bus-<n>`. The service keeps,
for each kind of card (the key without `.bus-<n>`, `card_kind` in
`crates/proto/src/tuning.rs`), the keys it last saw or last had confirmed, in
`state\tuning-cards.toml` beside the apply mark. A look that finds two or more
cards of one kind whose keys differ from those, with a setting in effect for one
of them, holds all cards of that kind: nothing is written, the state is
`HeldMoved` (protocol version 8) and the history says why, once. The
badge is "Held back", as for a start after an abnormal stop; the note says what
happened. "Apply again" confirms every kind; saving values for a card confirms
the kind of that card only. The hold ends at once, and the next look that reads
the cards stores their keys as they stand, whatever the last report said. Until
then the old keys stay on disk, so a restart holds the cards again, and keys
that return to the old ones end the hold by themselves.

Cards that can't be told apart from their keys are held: two or more with other
keys, a single card whose key isn't among several known ones, and fewer cards
than are known (an adapter that shows late, or a card taken out), since the card
seen may be either, whatever its key. A single card against a single known one (a
card that moved), identical cards on the keys they had, a kind seen for the first
time (no file, or a file that can't be read), and cards that no setting in effect
names are not held.

A look replaces the known keys only when nothing is held and it sees as many
cards or more, or after a confirmation. One that sees fewer leaves them as they
are, so the hold ends by itself when a look sees the known cards on the known
keys: a late adapter is held for a moment at boot and released when it shows. A
card taken out for good stays held until the user confirms, once, and the card
left is then the only known one. Nothing is judged or learned while the profile
is unread: with no setting known nothing is named, and the renumbered keys would
become the known ones before the settings that need the hold are read.

**Why.** Two identical cards with saved values on buses 3 and 4, renumbered to 4
and 5 by a new device ahead of them, trade keys: the card on bus 4 gets the
values saved for the other, and bus 5's values show as missing. Nothing goes
past the driver's ranges, but the user's values land on the wrong card without
notice (#383). Keys can't tell the cards apart, so the service can't decide for
the user; it asks. The question is the one that exists: the app already asks
before a clock or a voltage that the card doesn't hold takes effect, and "Apply
again" is how a held card is released.

**Alternatives.** Adding what stays with a card (subsystem and revision from
the PnP ID) to the key was dropped: it doesn't separate two identical cards, and
it would orphan every saved setting. Documenting the trap and leaving the key was
dropped because the failure is silent. Holding on any change of the keys of any
card was dropped: a single card that moved has no one to trade with, and its
setting stays missing, as before.

**Cost.** One more file in the state directory, read at start and written when
the keys change. A set of keys that changed while nothing was looked at (no
setting in effect, no app open) is judged at the next look, so turning a setting
on later can ask once, also when the user moved the cards long before. Saving
values for one card of a held kind applies the values saved for the others
too, as a save does after an abnormal stop. The service can't tell a swap from a
new card: adding a second identical card holds the first one's setting once. A
spurious question costs less than values on the wrong card, so a late adapter
at boot holds the card seen until the other shows, and a card taken out for good
asks once.

## 79. The built-in catalog is deflated inside the service

**Decision.** `crates/svc/build.rs` compresses the eight files of
`catalog/tweaks/` with `miniz_oxide` (raw DEFLATE, its strongest level) into
`OUT_DIR`, and `crates/svc/src/catalog.rs` embeds the results. `builtin` inflates
one file at a time, parses it, drops its text, and merges the files as before.
`Catalog::parse_all` takes any `AsRef<str>` so that it can be fed the texts one
by one. `miniz_oxide` (with `adler2`) is a new dependency of `crates/svc`, both
as a build dependency and as a normal one; the build script uses its compressor
and the service its inflater, and the linker drops the rest. Nothing else
changes: the catalog the service parses is the same text, and the app and the
demo still embed the files as they are.

**Why.** By 2026-12-03 `main` was at 1,569,280 bytes in CI, 3,584 under the
budget (decision 26), and the next change to the service would have broken it.
The profile settings had nothing left to give: building every dependency of
the service with `opt-level = "z"` (`[profile.release.package."*"]`) takes
`cargo build --release -p syspilot-svc` from 1,567,744 to 1,567,232 bytes, 512
less, so `serde_core`, `postcard`, `hw` and the rest stay as they are, and the
other executables are not touched. Decision 26's parser is already built for
size. What the service holds is its own code (211 KB of `syspilot_svc`, 180 KB
of `syspilot_proto`, 97 KB of `syspilot_engine`, 208 KB of `toml`, 133 KB of
`std`, from the link's PDB) and 126,370 bytes of catalog text in `.rdata`. The
text deflates to 25,293 bytes. The rest of the code is real work, and an
alternative that removes it (below) changes behaviour or costs more risk than
this one.

**Result.** `cargo build --release --workspace --locked`, the same machine and
the same commit before and after:

| Executable | Before | After |
| --- | ---: | ---: |
| `syspilot-svc.exe` | 1,572,864 | 1,490,432 |
| `syspilot-sensors.exe` | 865,280 | 865,280 |
| `syspilot-update.exe` | 594,944 | 594,944 |
| `syspilot-tune.exe` | 302,080 | 302,080 |
| `syspilot-companion.exe` | 653,312 | 653,312 |
| `syspilot.exe` | 3,865,600 | 3,865,600 |

That is 82,432 bytes less in the service. Only the service links the new
crate, so no other executable changes, and no profile setting is shared with
one. In CI the budget step prints 1,569,280 bytes before and 1,486,848 after, which leaves 86,016 under the
budget.

**Cost.** Starting the service inflates 126 KB, 0.7 ms of the 4.5 ms the
catalog takes to load (median of 300 loads in a release build). It runs once,
at start. The private memory of a
console run, 10 s after start: 1,616 to 1,716 KB with it against 1,648 to
1,868 KB without, three runs each, so no change beyond noise; the peak while
loading is one file (27 KB) at a time. The decoder, with the tables it
needs, and the crate's other code the linker keeps come to about 19 KB
(101,077 bytes of text saved, 82,432 in the file). A new catalog file has to be
added to `CATALOG_FILES` in `build.rs` as well as to `SOURCES`' order; the
test `every_catalog_file_is_embedded` fails if one is missing. A build that
can't read or write a catalog file stops with its path.

**Alternatives.** `opt-level = "z"` for the shared dependencies and `hw` was
measured and gives 512 bytes (above). A map of the link (`/MAP`) lists only
`main` under fat LTO, so the numbers above come from a build with
`CARGO_PROFILE_RELEASE_STRIP=false` and `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`
in a scratch target directory, whose PDB lists every function with its size.
Serialising the catalog to postcard in the build script removes the TOML
text's syntax and about 28 KB of generic `toml` code for the catalog's types,
and needs `proto` as a build dependency, but saves about half as much and
leaves the strings uncompressed. Replacing `std::process::Command` with direct
`CreateProcessW` calls would remove about 35 KB (`spawn_with_attributes`, its
environment map and stdio handles) and touches how every worker is started, its
pipes and its job, so it was left. `-C llvm-args=-enable-machine-outliner` does
not build on this target (the SEH directives of the outlined functions are
rejected), and `trim-paths` is not stable in Cargo 1.100.

*Superseded by 91.*

## 80. The service adopts a sensor section that a reader kept alive

**Decision.** `MappedSection::create` (`crates/proto/src/win.rs`) no longer
refuses a section that already exists. It keeps the handle `CreateFileMappingW`
returned and adopts the section when LocalSystem or Administrators own it
(`is_owned_by_system_or_administrators`, the check the pipe's clients and the
data directory use) and it is at least `SECTION_BYTES` long, measured on a view
of the whole section (`VirtualQuery`). It then publishes an empty sample (time
0, no entries, generation 0) and returns. Any other owner, or a smaller
section, is refused with `AlreadyExists` and a message that names the owner or
the size, and the service doesn't start, as before. `SectionWriter::publish`
also takes the next odd value for its start (`(sequence + 1) | 1`), so a
counter a dead writer left odd comes back to even.

**Why.** The section grants Authenticated Users read access (decision 7), so any
signed-in user can `OpenFileMappingW` it and never close the handle. The kernel
object then outlives the service, and the next start (an update, a restart, the
service manager's recovery) got `ERROR_ALREADY_EXISTS` and stayed down until
that process ended: a denial of service by an unprivileged user, and also the
accident of a slow app in another session. Creating a `Global\` object takes
`SeCreateGlobalPrivilege`, which standard users don't hold, so they can't
squat on the name before the service makes it. The owner tells who made it:
LocalSystem or Administrators own what privileged code made. LocalService and
NetworkService do hold the privilege and own what they create, so the same
check refuses them.

The empty sample matters because the new service numbers sensor sets from 0
again (decision 63): the old sample, with its old generation, read through a
mapping a reader kept, would pass for the first set of the new process until
the first publish, which can be a second away or never (nobody samples). The
sequence counter only counts up across the takeover, so a reader in the middle
of a read retries as usual and never takes the cleared words for what it
already copied. A counter left odd by a service killed between its two
stores was kept by every later publish, and each read then failed as `Busy`;
that is what the next-odd start fixes.

**Cost.** The service doesn't re-apply its access list to an adopted section,
so it keeps the one its owner gave it; whoever owns it could change that anyway.
Two writers would break the seqlock, which holds because the service takes the
first instance of its pipe before it creates the section. A reader that
happens to be reading while the takeover publishes sees the empty sample, the
same as after sampling stops. An existing section smaller than 16 KiB is a
refusal, not a resize, because the kernel can't grow an object that exists.

**Alternatives.** A section name with a per-start suffix needs the clients to
learn it, which changes the protocol. A service can't remove the name of an
object another process has open. Refusing, as before, leaves the service down
for as long as anyone holds a handle.

## 81. An edit built from a reported list waits for the load that shows the last one

**Decision.** The app counts an edit of the languages and keyboards under the
key `region:languages` (`LANGUAGES_EDIT`), as a switch or an "Apply again"
button is counted under its own. While a request under the key is out, or its
answer hasn't been shown by a load that started after it (`Settling::is_settled`),
the language controls are disabled and `App::edit_languages` sends nothing. A
refusal ends the wait at once, since nothing changed.

**Why.** An edit is the whole new list, built from `user.languages` as last
reported. Removing Portuguese and then German from English, Portuguese and
German, quickly, sent English and German, then English and Portuguese: the
second list was made before the report lost Portuguese, so it put it back. The
old guard looked at `user.applying`, which only turns true once a status that
says so arrives, so a click made between the first click and that status passed.

The Power page's "Add" and "Save" for a plan are counted the same way, under
`power:add-plan` and `power:rename-plan`, but only while the request is out:
the first click takes the typed name out of the form, so a second click found
no name and showed "A plan name needs 1 to 64 characters" for a plan that was
being made. Their buttons are disabled meanwhile, and a second click sends
nothing and says nothing. A refusal gives the name back only when the box is
still empty, so text typed since stays.

**Alternatives.** Building each edit on the list the previous edit sent was
dropped: the app would then hold a second copy of the list that the service can
refuse or change, and show it before the service said so. Queuing the second
edit until the first is shown was dropped: the user chose it from a screen that
no longer matches.

**Cost.** The language controls are off for one round trip after each edit,
which also covers the display language, format and country lists that share the
`usable` flag of the section.

## 82. The sensor worker runs in a job that ends with the service

**Decision.** The service starts every sensor worker in one job object with
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, created on the first start and never
closed by the service: Windows closes it when the service's process ends, and
that ends any worker still in it. The tuner and the updater are not in it.

**Why.** A worker leaves when its input pipe closes, which a service that ends
for any reason closes. A worker stuck in a bus or PawnIO read never gets to look
at the pipe. After a crash, or a stop that ran past its timeout, it stayed, and
the restarted service started a second worker on the same SMBus and embedded
controller. With `fan-control` an orphan could also keep a channel in manual
mode with nobody following a curve.

**Assigned after the start, not before.** `std::process::Command` can start a
process suspended (`CREATE_SUSPENDED`) but hands out no handle for its primary
thread, so resuming it needs a snapshot of the system's threads, about 40 lines
of unsafe code. The process attribute list (`PROC_THREAD_ATTRIBUTE_JOB_LIST`)
would put it in the job at creation, but `std` offers it only as an unstable
raw attribute, so the service would build its own `CreateProcessW` call with
pipes. The worker starts no process of its own, so what it does in the time
between its start and `AssignProcessToJobObject` can't take anything out of the
job. A worker that can't join the job is ended and the start fails, which is
the same as a worker that can't start: the sensors are then unavailable, and no
worker runs outside the guarantee.

**Not the tuner.** Decision 21 gives the tuner one job per start, and decision
50 ends one process only. A job would end a tuner that outlives the service
the same way, but it would not help with a tuner stuck in a kernel call at its
timeout, which `TerminateJobObject` can't end either. It is not widened
without a reason of its own. The updater stays
out for the reason in decision 50: `msiexec` joins its parent's job.

**Cost.** One job handle for the life of the service and 1,024 bytes in
`syspilot-svc.exe` (1,486,336 to 1,487,360 in a local release build). A job doesn't give the worker its grace to leave buses
tidy: a service that ends hard gets no tidy exit from its worker either way.

## 83. No tuner starts while the one ended at its timeout still runs

**Decision.** When a tuner doesn't report within 15 s the service ends it, tells
the event loop the job failed, and keeps the process handle. The next job, on
its own thread, first waits up to 2 s for that process to be gone. If it still
runs, the job fails without starting a tuner: "(tuner): expected the last tuner
ended before another starts | received: it is still running after it was told to
end". The failure is a failed look or apply like any other, so the
rounds of looks try again later.

**Why.** `Tuning` counts a job as over when the failure arrives, which is at the
timeout, so it starts the next look or apply without knowing whether the first
process ended. `Child::kill` is `TerminateProcess`, which is asynchronous, and
a tuner stuck in a driver call may not leave while its kernel request is
pending. A second tuner would then open its own ADL context on the same card
while the first still held one, and their Overdrive writes could interleave.

**Alternatives.** Making `Tuning` hold the job until the process is gone was
dropped: the state machine would need a second end event and a timer for it,
and the event loop has no other timers to add (AGENTS.md). Waiting without a
bound on the job's thread was dropped too: one stuck tuner would hold every
later job for good, with no failure to show. A job object for the tuner would not help: ending the job is
the same `TerminateProcess` on the same stuck process (decision 82 keeps the
sensor worker as the only process in the service's job).

**The sensor worker too.** It is ended on the event loop, which used to wait for
its end without a limit. It now waits 250 ms after the kill and keeps the handle
in the same way (`KilledChildren` in `crates/svc/src/worker.rs`). A worker is not
started while an earlier one still runs, for the same reason: they would share
the bus. That start counts as failed, so it is tried again after the usual delay.
The handles are the service's own: a service that stops while a worker is stuck
no longer waits for it either, and the next one doesn't know of it.

**Cost.** One handle kept until the next job, and 1,536 bytes in
`syspilot-svc.exe` (1,487,360 to 1,488,896 in a local release build, after
decision 82). The wait is on a thread that already exists and uses no timer. A tuner that never ends makes every job
after it fail until it ends or the service restarts; the card is held by a
process the service can't end, and no job could have used it. The command line (`uninstall`) runs
one tuner and has none before it.

## 84. Per-core registers are read by threads pinned once

**Decision.** `PawnMsr` (`crates/hw/src/bus/pawn.rs`) reads a model-specific
register on a reader thread of its own for each logical processor a provider
asks about. The first read of a processor starts its thread; the thread pins
itself with `SetThreadGroupAffinity` when its first job arrives (decision 65's
check of the processor still applies), keeps the pin until the `PawnMsr` is
dropped, and sleeps on a channel between samples. `read_many` groups the
requests by processor, hands each thread its registers, and waits for all
of the answers, so the threads pin and read at the same time and `out` keeps
one result per request in request order. A thread that can't be pinned (or
lands elsewhere) answers its processor's requests with the error, tries again
with the next job, and never reads unpinned. A processor nobody asks about gets
no thread, and dropping the bus ends every thread. Each thread reserves
256 KiB of stack.

**Why.** On a 28-thread Xeon, `ioctl_read_msr` took 16 µs (0.05 ms at most)
but moving the sampling thread onto the target processor took 35 µs and, on a
few processors, 1.1 to 2.5 s (a parked core waking), so 9 of 180 samples were
0.14 to 2.5 s late (#418). With a thread per processor the move happens once,
at the first sample, on every processor at the same time, and a sample after
that only wakes threads that are already there.

**Alternatives.** Bounding the time `read_many` spends moving (the first idea
in #418) turns a late sample into one with gaps, and still pays the move on
every sample. A pool smaller than the processor count would bring the moves
back. Reading from the sampling thread and moving it back after each batch,
as before, is what this replaces.

**Cost.** One thread per core read, 14 on a 28-thread machine with Hyper-Threading
(a provider reads one logical processor per core), and 54 KB of private memory
each in the sensors worker. A batch is a hand-off per processor where it was
a pin per run. This supersedes the restore of decision 64 for reads: nothing
pins the sampling thread any more, so there's no affinity to restore, and the
restore remains only for a pin that didn't land. The pin is also kept for as
long as the worker runs, so those processors keep one thread of the worker
ready to run on them.

## 85. A drive's health is read on a thread of the drive provider

**Decision.** `DriveProvider` (`crates/hw/src/os/storage.rs`) reads temperature
and wear on one thread for all its drives, and `sample_at` only reports the
latest values. When a read is due (`HEALTH_MIN_INTERVAL`, counted from the
sampling clock as before) `sample_at` hands the thread a request and goes on;
the thread reads each drive that has a health sensor, publishes each result as
it comes, and sleeps on a channel until the next request. A request that comes
while the last read still runs is dropped and made again on the next sample,
so reads never queue. The new values show from the first sample after the read
ends. Each drive is opened twice, one handle for the counters and one for the
health reads, because a handle opened without `FILE_FLAG_OVERLAPPED` runs one
request at a time and the counter read would otherwise wait behind a slow
health read; a drive whose second open fails keeps its counters and has no
health. The probe's first health read stays on the calling thread. A
thread that panics blanks the values instead of leaving the last one on show.
So does a read that hangs: `sample_at` remembers when it handed the thread its
last request, and a read still outstanding after `HEALTH_HUNG_AFTER` (three
`HEALTH_MIN_INTERVAL`s, 13.5 s) makes every drive's temperature and wear report
none until the read returns. Dropping the provider ends the thread.

**Why.** Timed apart on a machine with two SATA drives and one NVMe drive over
120 rounds, the counter query (`IOCTL_DISK_PERFORMANCE`) took 0.02 to 0.1 ms,
and the health read took 4 ms at the median on the SATA drives (28 ms at most)
and 11 ms on the NVMe drive, with outliers of 100 to 310 ms on the NVMe drive
(#418 saw 115 to 271 ms). The counters were never the stall. The health read
is a command the drive has to answer, and a sample waited for it.

**Alternatives.** A timer inside the thread, so that it refreshes on its own
clock, was not taken: the sampling clock already decides when a read is due,
and tests drive it with fake instants, so the thread holds no timer. One
thread per drive would let a slow drive hold up only itself; one thread is
enough, since a slow read delays other drives' health by at most its own
length and never a sample. Sharing one handle per drive was dropped for the
serialising above.

**Cost.** One thread per provider (and 256 KiB of stack reserve), a second
handle per drive, and a temperature or wear value that shows up to one sample
(1 s) later than it did. A drive that never answers keeps the thread busy, and
the provider's drop waits for it, which a worker being stopped by the service
doesn't notice (decision 82 ends it with the job). With one thread, a drive
that hangs blanks the health of all drives, not only its own, since the reads
after it never start. That is the price of one thread; a fan curve that takes
a drive's temperature as its source (`disk0.temp`, a key like any other)
sees a missing reading and goes to full speed, where the frozen value would
have held the fan at the last duty.

## 86. The SPD page select waits for a DDR4 module that read as one

**Decision.** With `spd-paging`, the DIMM survey (`crates/hw/src/dimm.rs`)
reads SPD byte 2 of every module that isn't a DDR5 hub while it identifies the
addresses, before any write, and selects SPD page 0 only if one of them reads
`0x0C` (DDR4). A bus with DDR3 modules, DDR5 hubs or board EEPROMs only gets
no write. The page 1 read and the restore to page 0 are unchanged.

**Why.** The select is a write to `0x36` or `0x37`, which every DDR4 module on
the bus obeys together. It is meaningless to anything else, and the survey
sent it whenever one address wasn't a DDR5 hub, so a DDR3-only board or a
board EEPROM on the bus got the write for nothing (#400).

**Alternatives.** Keeping the select as a recovery for a DDR4 module another
tool left on page 1 needs the write before byte 2 can be trusted, which is the
write this avoids. Nothing the survey can read without a write tells a DDR4
module on page 1 from a DDR3 or board EEPROM, so the choice is between
recovering that case and writing to buses that have no DDR4. A read of the
page-address register (the Linux `ee1004` driver does one) would settle it
without a write, but the `Smbus` trait has no receive-byte transfer and none
is verified on hardware.

**Cost.** A DDR4 module left on page 1 shows as "not a memory module", as in
the default build, until the page is back on 0. The EEPROMs power up on page 0
and other tools restore it, so this is the rare case.

## 87. UI text lives in a compiled `syspilot-text` crate with exhaustive language tables

**Decision.** Localized strings for `syspilot` and `syspilot-companion` live in
a shared library crate, `crates/text` (`syspilot-text`), with an exhaustive
`Language` enum (`English`, `PortugueseBrazil`, `Spanish`, `French`) and
functions that match on every variant. The resident service (`syspilot-svc`)
never links `syspilot-text` and stays language-neutral. Automatic language
selection reads the signed-in user's ordered display languages with Win32
`GetUserPreferredUILanguages` (`MUI_LANGUAGE_NAME`), picks the first supported
entry, and falls back to English; a `LanguageChoice` preference (`system`,
`en`, `pt-br`, `es`, `fr`) overrides it when set. A string written at its call
site goes through `language.pick(Text { en, pt_br, es, fr })`: each translation
sits in a field named after its language, so the compiler asks for every field
and a translation can't land in another language's slot, as it could between
positional arguments.

**Why.** `windows-reactor` 0.101 exposes no localization API, and the update
companion cannot load Windows App SDK / MRT Core while Windows Installer
replaces it (#78). Compiling the tables into a shared crate turns every missing
translation into a compile error, adds no runtime `.pri`/`.ftl` files to ship
or validate, adds no new third-party dependencies, and adds zero bytes to
`syspilot-svc.exe` (which has a 1.5 MB size budget).

**Alternatives.** MRT Core (`ResourceLoader` with `.resw` and `makepri`) would
require WinRT bindings, a build-time PRI step, and still wouldn't cover the
companion. Fluent (`fluent-bundle`) handles complex plural/gender rules at
runtime, at the cost of extra dependencies and runtime key lookups; it remains
the fallback if future languages outgrow typed match functions.

**Cost.** Adding a language requires rebuilding the app and companion. Grammar
differences (such as `2 h ago` vs `há 2 h`, or singular/plural counts) are
expressed as typed Rust helper functions rather than external translator files.


## 88. Windows shows the service and shortcut descriptions from string tables

**Decision.** The service's description and the Start menu shortcut's
description are string 101 of a string table in `syspilot-svc.exe`
(`crates/svc/assets/strings.rc`) and in `syspilot.exe`
(`crates/ui/assets/app.rc`), with one table per language the app speaks:
en-US, pt-BR, and Spanish and French neutral for their language, so that
every country's variant finds them. The service registers its description as
the indirect string `@<path>,-101`, and the installer gives the shortcut
`DescriptionResourceDll` and `DescriptionResourceId`. Windows reads the
string in the language of whoever looks, as it does for its own services.
English isn't the language-neutral table: `LoadString` asks for the neutral
language first, and an exact match there would beat the user's language.

**Why.** The two descriptions are the only installer text a user sees
outside a failure. A string table costs the service under a kilobyte and
links nothing, where `syspilot-text` stays out of it (decision 87).

**Alternatives.** Translating the package itself (`.wxl` files) would need
one package per language, or language transforms that nothing applies
without a bootstrapper. Only the downgrade message would gain from that, so
it stays English.

**Cost.** The shell caches a resolved indirect string by path
(`MuiCache`), so a changed description can show its old text on a machine
that already read it. Each string is kept in two places, the `.rc` file and
the test that reads it back.

## 89. The service sends why as data, and the app words it

**Decision.** What the service says went wrong is data, not English text:
an entry that doesn't apply (`Inapplicable`), an action Windows refused or
that failed (`SystemError`, `Failure`), the time and language and power
problems (`RegionProblem`, `JobFailure`, `PowerProblem`), a refused request
(`Refusal`), an update that didn't work (`UpdateFailure`). Each type's
`Display` is the English the command line and the history write; the app
words the data in its own language, and adds Windows' own message for a
Win32 code from `FormatMessageW` in that language. The updater, a separate
process, tells the service its failure as a line on standard error, as it
tells its result on standard output. The update failure is worded in
`syspilot-text`, which depends on `syspilot-proto` for it, because the app
and the update companion both say it.

`Response::Error(ServiceError)` keeps its shape and refuses only the
connection itself: an app and a service of different releases still read
each other's protocol mismatch.

**Why.** The service never links `syspilot-text` (decision 87), so it can't
know the app's language, and English text sent from it showed as English
in every language, often with a registry path in the middle.

**Alternatives.** Sending the app's language with each request and
translating in the service would put every language in the service's size
budget. Translating English text in the app would break on any change of
wording.

**Cost.** Every reason is written twice, as the English `Display` and in the
app's tables, and each new reason bumps `PROTOCOL_VERSION`. A reason in
technical words (`RefusalReason::Invalid`, `UpdateFailure::Updater`) is
shown after a translated lead, as it is: it is for whoever reports the
problem.

## 90. A history note is saved as postcard bytes in a hex string

**Decision.** `HistoryEvent::note` (decision 89) is encoded with postcard and
written as a hex string, in `history.toml` and on the wire alike
(`note_bytes` in `crates/proto/src/message.rs`). A note that doesn't decode,
as one a later release wrote may not, is dropped, and the line keeps its kind
and its detail.

**Why.** Written as TOML, every type a note can hold (`Failure`,
`SystemError`, the power problems) got TOML's serde code next to postcard's,
and the service grew by some 60 KB, over its budget
(`docs/architecture/overhead.md`). Through postcard alone it grew by about
12 KB.

**Alternatives.** Raising the budget gives up the requirement. Keeping the
note out of the file would show a saved line in English after a restart.

**Cost.** The note in `history.toml` can't be read by eye; its `detail`
still can. A note from a later release is lost on a downgrade.

## 91. The built-in catalog is checked at build time and embedded as deflated postcard

**Decision.** `crates/svc/build.rs` parses the eight files of
`catalog/tweaks/` with `Catalog::parse_all`, the same code the service ran at
start, encodes the result with `postcard`, deflates it with `miniz_oxide` and
writes one blob to `OUT_DIR`. `crates/svc/src/catalog.rs` embeds that blob, and
`builtin` inflates and decodes it. `postcard` becomes a direct dependency of
`crates/svc` (it was already linked through `proto`), and `postcard` and
`syspilot-proto` become build dependencies. The app and the demo still embed
the TOML files. This supersedes decision 79.

**Why.** The catalog can't change after the build, so parsing it at every
start found nothing a build could not catch first, and the service carried the
TOML deserialization of every catalog and action type to do it. The profile
still needs `toml`, so the crate stays; decoding the same types from postcard
takes less code, as measured below.

**Result.** `cargo build --release --workspace --locked`, the same machine:
`syspilot-svc.exe` goes from 1,567,232 to 1,525,760 bytes, 47,104 under the
budget (decision 26). No other executable links the change.

**Cost.** A catalog that doesn't parse now fails the build of the service
instead of its start, which is stricter, and the build script names the file
it couldn't read or parse. Building the service also builds `proto`, `toml`
and `windows-sys` for the host, once per clean build. While loading, the
service holds the whole decoded blob instead of one 27 KB file; that is still a
small part of the 5 MB private-memory budget. A new catalog file still has to
be added to `CATALOG_FILES` in `build.rs`; `every_catalog_file_is_embedded`
fails if one is missing.

## 92. Memory management (`MMAgent`) settings are the user's values, kept on request

**Decision.** The Performance page exposes all six options of PowerShell's
`Get-MMAgent` (`ApplicationLaunchPrefetching`, `ApplicationPreLaunch`,
`MemoryCompression`, `OperationAPI`, `PageCombining`, and
`MaxOperationAPIFiles` in `1..=8192`) above the performance tweaks. As with
the power options (decision 23) and time and language (decision 25), each
change is made once, and *Keep these settings* stores the values in
`Profile.mmagent`. Kept, the service restores them at start, on wake and
when `HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters`
changes. The third change within a minute isn't put back: the settings are
held back until the next start, wake or "apply again". History lines use ID
`mmagent`.

**Why.** Windows has no documented Win32 C API for `MMAgent`; Microsoft's
documented interface is the `MMAgent` PowerShell module (`Get-MMAgent`,
`Enable-MMAgent`, `Disable-MMAgent`, `Set-MMAgent`). Running Windows
PowerShell 5.1 as `LocalSystem` on a background thread via
`Launcher::run_output` keeps the event loop free. Decision 3 rules out WMI
and child processes in the resident service; this is the same exception
decision 25 made for the time and language jobs: a process runs only for a
read or a change, never on a timer.
Because `syspilot-svc.exe` was within 5 KB of its 1.5 MiB budget before
adding `MMAgent`, the built-in catalog was first moved to deflated `postcard`
(decision 91): 1,525,760 bytes before `MMAgent` and 1,552,384 after on a
developer machine. As CI builds it, with the review's fixes, the service is
1,560,064 bytes, 12,800 under the 1,572,864-byte limit.

**Cost.** Each read or change starts a PowerShell process of about a second:
the first status after the service starts, a change, a kept setting that
drifts, and `RefreshMmAgent`, which any signed-in user may send and the app
sends when the Performance page opens. The service starts no read while
another runs and none within 10 s of the last, and doesn't try a failed read
again on its own, so a status that reports the failure can't start another.
Protocol version 23 adds `MmAgentConfig`, `MmAgentStatus`, `MmAgentChange`,
`ChangeMmAgent`, `ApplyMmAgent`, `RefreshMmAgent`, the refusal
`MmAgentUnread` and the `MmAgent*` history notes.

*The watched key is superseded by 93.*

## 93. Kept memory management settings are watched through the Superfetch key

**Decision.** While memory management settings are kept, the service watches
the values of `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Superfetch`,
not its subkeys, instead of `PrefetchParameters`. This supersedes the watched
key of decision 92; the rest of 92 stands.

**Why.** `Enable-MMAgent` and `Disable-MMAgent` never write
`PrefetchParameters`. Turning page combining, application prelaunch and
memory compression off and on again on build 26300 changed only
`AdminEnable`, `AdminDisable` and `StartedComponents` of the Superfetch key,
so a change made elsewhere went unseen until the next start or wake. An
installed test instance with this key put page combining back within seconds
of an outside `Disable-MMAgent`.

**Cost.** The key's `PfIuHistory` value also changes now and then, and each
change costs a PowerShell read that finds nothing to put back; in a minute of
watching it didn't change. Its subkeys (`PfAp`, ...) change with every app
launch, which is why they aren't watched. `MaxOperationAPIFiles` changed no
value under the Superfetch, `Memory Management` or `SysMain` keys, so a change
to it made elsewhere is still found only at the next start or wake. Operation
recorder and application launch prefetching couldn't be changed on that
build at all (#534).

## 94. A memory management setting Windows refuses is reported, not retried

**Decision.** The apply script catches error 50 ("The request is not
supported") per setting and reports it; the service turns it into
`MmAgentProblem::Unsupported`, keeps it in the status, and leaves that
setting out when it puts kept settings back, until it restarts. The app
disables the switch, or the maximum files box, with a line saying why. Any other error still fails
the whole job. A put-back history line names only the settings the `Apply`
says it changed.

**Why.** Build 26300 refuses `-OperationAPI` and
`-ApplicationLaunchPrefetching` with error 50 while `Get-MMAgent` reports
both on (#534). Before, the page showed "PowerShell exited with 1", and a
kept value of either was tried again, and failed again, on every change of
the Superfetch key (decision 93). A read during the SysMain restart an
outside `Disable-MMAgent` causes saw every switch off, and the history said
all five were put back when one was.

**Cost.** Protocol version 24. A Windows update that starts accepting the
setting is noticed at the next start of the service, not before. The
earlier history lines that overstate a put-back stay as they are.

## 95. An entry that needs another is refused alone, by the service

**Decision.** A catalog entry lists the entries it does nothing without
(`requires`). The service refuses to turn it on while one of them is off, and
to turn one of them off while it is on, for the app, the command line and a
profile alike. `SetTweaks` changes several entries as one, and the app asks
one question, "Turn on both" or Cancel, before it sends that. A requirement
is met by an entry that is on in the profile, not by a value Windows happens
to hold. A stored profile that breaks the rule is not repaired: the entry is
left unapplied and says which one it waits for.

**Why.** A setting of a feature that is off reads as applied and changes
nothing. Only the service sees every way in, so a rule kept by the app would
not hold for `enable` or an imported profile. Offering to turn on the entry
alone would create exactly the state the rule exists to prevent. Counting a
value that is merely present would let the requirement go away later with
nothing to put it back, since SysPilot restores only what is on. Turning a
requirement on for the user at startup would change the PC without anyone
asking, which the service never does.

A value belongs to one catalog entry (the ownership rule of the
[tweak catalog](tweak-catalog.md#ownership)), so an entry can't set its
requirement's values itself: two entries would then each hold an original
for the same value.

**Cost.** Protocol versions 25 and 26. `enable a b` used to keep `a` when `b`
was refused and now changes neither. A PC where Windows already has the
required setting still gets the question once. A weakening entry can't have
requirements, so that a click never asks two questions, and a Simple entry
can't require an Advanced one.

## 96. Run process rules on launch and identify instances by creation time

The app reads its own process list. Only elevated callers can ask the
service to change scheduling, read saved paths or see process history.
A rule matches the full image path Windows returned, without regard to
case: a program keeps the case it was started with, and Windows treats
`C:\Apps\Editor.exe` and `c:\apps\editor.exe` as one file. The service
opens the target again and checks creation time, image path, session,
owner and critical status before changing settings on that same handle.
It skips system accounts and session zero. Two instances of the same
image can have different original settings. The service saves those by
PID and creation time before writing, in a versioned postcard document
encoded as hex in `process-rules.state`, using the same atomic store as
the profile. It releases each original only after restoration or exit.

With saved rules, the service starts a per-instance real-time ETW session
before scanning running processes. The kernel process provider reports
starts and stops with the target PID and creation time. Delivery can lag
behind launch and a short-lived process can exit first. A reported lost
buffer triggers a scan. A stopped trace is reported to administrators.
Without rules or pending restorations the service closes the session.

### Why launch rules stop there

[Windows describes Efficiency mode](https://devblogs.microsoft.com/performance-diagnostics/reduce-process-interference-with-task-manager-efficiency-mode/)
as low priority plus EcoQoS. The process provider's thread priority events
don't cover changes to both settings. A scheduler trace on the development
PC recorded 992,188 context switches in about 24 seconds. Its thread QoS
describes scheduler state, not the explicit process power throttling mask.
[Job objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)
can constrain priority but membership lasts for the process lifetime.
Neither approach supports reversible, continuous enforcement of both
fields. Keep the launch semantics explicit and add no verification timer.

In an isolated debug test, watching added one thread and 76–80 KiB of
private memory. During parallel builds the consumer switched in 16 times
in 17 seconds and used 2.6 ms of CPU in about 18 seconds. This measures
event traffic. It doesn't establish idle cost for the release service.

## 97. Keep client commands out of the resident service

The package check on #554 measured 1,576,448 bytes for a limit of
1,572,864. The command parser and output handling now live in the
workspace crate `ctl`. The release service handles its own lifecycle,
installation and version locally. For pipe client commands it starts
`syspilot-ctl.exe` beside the running executable with the caller's
arguments, token and standard streams, then returns its exit status.
The service event loop never needs to start this client.

This lets the linker discard client formatting and response decoding
from the resident executable. A local release build on the base of
#554 measured 1,526,784 bytes for the service and 1,041,408 for the new
client. The installer signs and ships both. The tradeoff is another
process launch per console query. Debug builds call the same client
code directly so a single-package development run still works.

## 98. Check running matches on process events

Keep enforced uses the process start and exit events from decision 96.
After handling an event, check known matches if at least five seconds
have passed since the last check. This limits work during launch bursts.
The timestamp never participates in the host wait. A quiet machine can
leave a change undetected indefinitely. There is no continuous guarantee.

Read only enrolled PIDs. Discard a confirmed identity mismatch. Pause
after four consecutive incomplete reads or a fourth observed override
after three corrections. Report the reason and let the administrator
retry by saving the rule. Preserve initial values even when they already
match so later drift cannot replace the baseline.

The earlier timer prototype at f5bc967 measured 1,650,688 bytes private
before saving and 1,699,840–1,740,800 with a live match in a release
console test. Its thread activity included event traffic. Those numbers
do not qualify this event-driven implementation or establish daily
wake-ups. The host regression checks that the throttle leaves the wait
unchanged and only a process event consumes an eligible check.

## 99. Build the serialization crates for size in release

The process restoration and event checks put the service over the
1,572,864-byte limit. On Windows x64 with Rust 1.100.0, the locked
standalone release build at `dd44392` measured 1,574,400 bytes.
Setting only `serde_core` to `opt-level = "z"` reduced it to 1,565,696.
Adding the same override for `serde`, `postcard`, `toml_writer` and
`toml_datetime` together produced 1,561,088. The single override fit
the budget, so those four packages kept their defaults.

The four followed on 2026-12-21, when CI's build of `6d15e8f` left 3,072 bytes
and the next catalog entries and power settings needed more. The standalone
release build of `c344fe1` goes from 1,573,888 bytes to 1,564,672 with them.

This revisits decision 26 with the current compiler and dependencies.
The package overrides affect all release binaries that use these crates.
Serialization throughput may change. These measurements cover executable
size only.

## 100. The service carries the catalog without its descriptions

**Decision.** The build of the service checks the whole catalog, then embeds it
without the summaries, technical details, side effects, risks and source links
(#574). IDs, titles, actions and conditions stay. The English texts are in
`syspilot-text`, beside the translations, and the app and `syspilot-ctl` fill
them in by ID after they read the catalog from the service.

**Why.** The service applies entries and never describes one. Its refusals name
an entry by its title, and nothing else in it reads the texts. They were most of
the embedded catalog: without them it goes from 30,955 to 7,187 bytes, and
`syspilot-svc.exe` from 1,575,424 to 1,552,896 (a workspace release build on a
developer machine). Every new entry added its paragraph to the budget
(decision 26), while the app, which has no such budget, embedded the same files
for the demo already.

Compressing them further was tried in decision 91. A text file installed beside
the service would keep one copy, at the price of a file to ship, sign and find
missing. Leaving the whole catalog to the app would let it show settings that
the service doesn't apply, so what an entry sets still comes from the service.

**Cost.** Protocol version 29, so that an older app doesn't show entries without
descriptions. An app and a service of different releases that speak the same
protocol can differ by an entry: one the app doesn't know shows its title only.
`syspilot-ctl.exe` embeds the catalog's files and grows from 1,053,184 to
1,261,056 bytes.

## 101. An entry can offer choices, and the profile names the one to keep

**Decision.** A catalog entry can list choices, each with a key, a label, what
it does and one number per action (#570, #571). This covers both a feature kept
on or off and one of several levels. The entry stays in `enabled`, and the
profile's `choices` table names its choice. An ID without one keeps the default
choice, whose values are the ones the actions carry. The app shows a list that
starts with "Leave alone" in place of the switch. An entry that requires
another one requires its default choice. A stored choice the catalog doesn't
have leaves the entry unapplied, and the entry says so.

**Why.** Some people want the opposite of an entry kept, and a switch that is
off only means that nothing is kept. A second entry for the opposite would
break the rule that a value has one owner, and the two would need a rule
against being on together. An `opposite` block with its own actions and texts
would do for two sides, but not for a setting with five documented values, and
two mechanisms would do the same job. With the actions shared, both sides
write the same targets by construction, and the enforcer needs no change: a
choice is an entry whose actions hold other numbers.

The default is tied to the actions' own data so that profiles saved before keep
their meaning, and a catalog can't have a default that differs from what
`enable` applies.

The choices are a short list and not a free number. Each value is one that
Microsoft's page states, with a text on what it does, and every value can be
checked by the catalog tests. A free number would need a range, a unit and an
effect text that holds for all of it.

**Not covered.** Settings whose other value only hands the choice back to the
user, which "Leave alone" does already, and the security entries, where the
opposite would keep a weaker PC. A choice can carry a risk, asked about as for
a weakening entry, so an entry can offer one weaker value among others.

**Cost.** Protocol version 30. Titles of entries with choices name the setting
instead of an action, which reads differently from the entries beside them.

## 102. Windows Update is a page of catalog entries

**Decision.** The entries that decide when updates arrive, what they include
and when they restart the PC are a category of their own, with a page between
Security and Reliability (#548). Values such as the days to wait and the hours
for restarts are choices (decision 101). The five entries that were under
Reliability move with their state and with the profiles that have them on.

**Why.** The issue asked for the model of the Power page, with free values kept
on request. Choices came first and cover these settings: each value is a
policy that Microsoft documents with a range, and a few points of it are what
people pick. A page of its own state would need requests, storage and an
enforcer path beside the catalog's, for values the catalog already keeps,
restores and puts back.

Waiting for monthly updates delays security fixes, so that entry weakens, and
asks first. A delay also makes Windows treat the PC as managed and hold back
new features, so the page has the policy that turns those on. Microsoft
doesn't say whether the other policies do the same.

**Not covered.** Pausing updates: the policy takes a start date and ends after
35 days, so a kept value would stop meaning anything, and Settings pauses
already. Staying on one version of Windows: the value has to change every
year, so it's a recipe in [Custom recipes](custom-recipes.md).

**Cost.** Protocol version 31, for the new category.

## 103. Processor tuning is two settings of the Power page

**Decision.** The Power page's advanced settings offer the maximum processor
state and processor boost, for each plan, plugged in and on battery (#19). A
processor with two kinds of cores gets a second maximum state, for the faster
ones. The Tuning page and `syspilot-tune` have no processor.

**Why.** Windows offers no supported way to set a processor's power limits, so
a tuner would hold plan settings only ([research](research/processor-tuning.md)).
Those are the user's values, one for each plan and power source, which is what
the Power page keeps (decision 23). A catalog entry writes the same value to
every plan, and a tuner would be a second owner of the plan.

Windows has a value for each efficiency class of cores. Class 0 is every core of
a processor with one kind, and only the efficient cores of a hybrid one, so
the plain setting alone would leave a hybrid processor's fast cores as they
were. The service asks Windows whether the classes differ
(`GetSystemCpuSetInformation`), and the page shows the second row only with
two. With three, the setting for class 1 would be the middle kind's, and
calling those the faster cores would be wrong.

A profile that keeps the plans' settings and comes from an older release
doesn't record the new ones. The service records them at its start as they are
then, so the check box holds for every setting on the page.

The texts say what Windows asks for and not what the processor does. That a
maximum below 100% turns boost off is reported by users and stated by nobody.

**Not covered.** The energy preference, because the power mode in Windows
Settings brings its own value, which wins over the plan's. The maximum
frequency, which needs a number that depends on the model. Minimum state and
core parking stay catalog entries, where they already are.

**Cost.** Protocol version 32. Nothing was tried on a hybrid Intel or a Ryzen
processor; the setting for the faster cores follows Microsoft's description of
the classes.

## 104. The installer picks its one sentence with conditions, not transforms

**Decision.** The package has one language, English, and one sentence of its
own that a person reads: that a newer version is already installed. A property
holds it, and four actions before `LaunchConditions` set it in English,
Portuguese, Spanish or French from `UserLanguageID`, whatever the country, as
the app does. The package test asks a built package for each of them, in the
sequence with a window and in the one without.

**Why.** Windows Installer's own way is a package per language with a
transform for each one, embedded or chosen by a launcher. That is a build per
language and a signature over all of them, for a sentence. The service's
description and the Start menu entry are already in the user's language, from
the string tables of the executables.

**Not covered.** `UserLanguageID` follows the regional format, not the display
language, so someone who reads Windows in one language with another's formats
gets the sentence in the second. Windows Installer has no property for the
display language. The names in the version resources ("SysPilot service") stay
as they are: they are names, and Task Manager shows them as such.

## 105. Values lost when a graphics engine stops responding are held back

**Decision.** When a graphics engine stops responding, Windows resets it and
the card can lose its clocks and voltages. The service then holds the tuning
settings back, as after an abnormal stop of the machine, until the user saves
values or chooses Apply again. It knows from the reports Windows writes to
`LiveKernelReports\WATCHDOG`: a change notification on the folder has the
devices looked at, and a report newer than the last look, with a device that
held its values at that look and doesn't now, starts the hold. A report of
another kind starts no look: the driver writes its own first, and a look then
would find the values gone and set them again.

**Why.** An RX 550 was back at its default clocks a day after such a reset,
with its setting still shown as applied. An earlier one had its values set
again half a minute later (#605). Values that are too aggressive are a common
cause, and setting them again invites the next reset.

**Alternatives.** Display event 4101 isn't logged for these resets. Looking at
the card on a timer would wake an idle PC. Setting the values again and saying
so keeps the tuning on, at the price above.

**Not covered.** Microsoft documents the reports but not the folder as an
interface. If it moves, or reports are turned off, the service behaves as
before. The report doesn't say which card it is about or whose fault it was, so
one card's reset holds every setting. A look that comes between the reset and
the report sets the values once more. The hold shares its sentence with the one
after an abnormal stop, which saves a protocol version and room in the service.

## 106. A sensor that stops reading is told as its feature

**Decision.** After three reads in a row without a value, a provider's feature
is unavailable as `Unreadable`, with the reason. One good read clears it. The
sensor worker sends the whole feature list again, only when which features fail
changes, and the service shows it in place of the probe's until the worker
ends.

**Why.** The values went blank while `status` said the feature worked. Skipped
samples aren't reads, so with the pauses after a fault the third failure is the
sixth sample. A held bus has no pause and counts each time.

**Alternatives.** A frame of keys and reasons for the service to merge needs
more code in the service, which has little size budget left. A field on every
`Sample` would carry the same answer each second. Keeping the reason after the
sensors are closed would show a fault nothing can clear.

**Not covered.** A new reason for a feature already failing isn't sent. Intel
processor and Windows sensors don't track failures. A read that never returns
ends the worker, which is another path.

## 107. The repository's tooling is Rust, in `xtask`

**Decision.** Packaging, the package test, signing, the captures and the checks
CI runs are tasks of `cargo xtask`, which replace the 35 PowerShell scripts of
`scripts/`. They call Windows through the `windows` crate and start other
programs only for what those own: `cargo`, `wix`, `msiexec`, `gh`, `git-cliff`,
`ssh-keygen` and `wevtutil`. `xtask` is a workspace member, so its tests are
part of `cargo nextest run --workspace`.

**Why.** The scripts had to work in PowerShell 7 and in Windows PowerShell 5.1,
which differ in quoting, encodings and exit codes, and several bugs came from
that and from what PowerShell does silently: a dump that worked in one shell
only (decision 41), `-Path` reading brackets as wildcards, a step that passed
on its last command's exit code. They had their own assertions, their own test
list in the workflow and their own CI job, and nothing checked their types.
Porting the icon found one more: with a mix of doubles and integers PowerShell
had picked GDI+'s integer calls for the dial and the needle, so the committed
icon is drawn on whole pixels. The task rounds the same way, on purpose.

**Alternatives.** `windows-sys`, which the service uses, has no COM interfaces,
and UI Automation and the PNG stream need them. `windows` was in the lock file
for the companion already. Keeping the capture scripts in PowerShell would have
kept both shells' rules for four files.

**Cost.** The first `cargo xtask` of a checkout compiles the `windows` crate,
about a minute. Nothing of it is linked into what ships.

**Not covered.** `installer/syspilot.wxs` is WiX's own language. The PR title
check runs in bash without a checkout, and the job that creates the draft
release runs a few lines of PowerShell: it holds the only token that can write
to the repository, so it builds and runs nothing from the checkout.

## 108. "Find a setting" shows its results in place of the page

**Decision.** The title bar has a text box that looks through every page. While
it holds something, the pages, settings and checks that match are shown where
the page was, as the same rows with the same switches. Escape, emptying the box
or opening a page ends it. Ctrl+F goes to the box. In a narrow window it is at
the top of the navigation pane, as the title bar has no room for it.

**Why.** The catalog has over 200 entries on 9 pages, and a page's filter finds
only its own. A user who knows what they want to change had to guess the page.

**Alternatives.** An `AutoSuggestBox` with a list under it is what other apps
have. windows-reactor 0.101 reports only the suggestion chosen, and WinUI
raises that for each press of an arrow key too, so the app couldn't tell moving
through the list from picking a line. Rows in the page also show whether a
setting is on and let the user change it there.

**Not covered.** The settings that aren't catalog entries, such as sleep
timeouts and the time zone, are found through what their page is about. Custom
actions aren't found.
