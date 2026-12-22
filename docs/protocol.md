# Protocol

The app and the command line talk to the service over a named pipe and read
sensor values from a shared-memory section. Both are defined in `crates/proto`;
this page is the map, the code is the reference.

## Pipe

| Property   | Value                                                             |
| ---------- | ----------------------------------------------------------------- |
| Name       | `\\.\pipe\<instance>`, e.g. `\\.\pipe\SysPilot`                   |
| Mode       | Byte stream, local clients only                                   |
| Framing    | 4-byte little-endian length, then that many bytes                 |
| Encoding   | [postcard](https://postcard.jamesmunns.com/) of `Request` / `Response` |
| Frame limit| 1 MiB; a longer frame closes the connection                       |

### Handshake

The first frame on a connection must be `Hello { protocol }`. The service
answers `Hello(Welcome { protocol, version, elevated })`, or
`Error(ProtocolMismatch)` if the versions differ. `PROTOCOL_VERSION` is bumped
whenever a message changes shape; there is no negotiation, the app and the
service are released together. Version 2 added `ServiceStatus.fans`; version 3
added `Profile.updates`, `ServiceStatus.update` and the three update requests;
version 4 added `Profile.tuning`, `ServiceStatus.tuning` and the three tuning
requests; version 5 added `Profile.power`, `ServiceStatus.power`, the `power`
catalog category and the two power requests; version 6 added the `edge`
catalog category and `Tweak.section`; version 7 added `Profile.region`,
`ServiceStatus.region`, the `region` catalog category and the `ChangeRegion`
and `ApplyRegion` requests; version 8 added the tuning state `HeldMoved`;
version 9 made `ActionState::NotApplicable` carry an `Inapplicable` reason
that the app words in its own language, instead of English text; version 10 made
`NotEnforceable` carry a `SystemError` and `Failed` a `Failure`, for the same
reason; version 11 made `RegionStatus.problems` a list of `RegionProblem`s and
`ClockStatus.problem` a `JobFailure`; version 12 made `PowerStatus.problems` a
list of `PowerProblem`s; version 13 answers a refused request with
`Refused(Refusal)`, its reason as data, and keeps `Error` for the connection;
version 14 made `UpdateState::Failed` carry an `UpdateFailure`; version 15
made `ServiceStatus.problems` a list of `StatusProblem`; version 16 gave
each `Feature` a `FeatureProblem` and `FanAvailability::ReadOnly` a
`FanReadOnly` reason; version 17 added `RefusalReason::TuningValues`; version 18 gave
`HistoryEvent` a `HistoryNote`; version 19 added the power settings'
notes; version 20 the time and language settings' notes;
version 21 the tuning notes. Version 22 made a fan channel's
problem a `FanProblem`. Version 23 added memory management (`MMAgent`)
settings, status, requests and history notes; version 24 the
`MmAgentProblem::Unsupported` problem. Version 25 gave a catalog entry
`requires`, the IDs of the entries it does nothing without. Version 26
added `SetTweaks`, the `Requires` and `RequiredBy` refusals and
`Inapplicable::RequirementOff`. Version 27 adds `ProcessRules` and
`ChangeProcess` and the `ProcessRules` reply. Version 28 adds `keep` to each saved
rule and the paused process identities to the report. Version 29 sends the
catalog without its descriptions. Version 30 gives a catalog entry its
choices, adds `ChangeTweaks` and `Inapplicable::ChoiceMissing`, and reports
the choice kept in `EntryStatus.choice`; the profile gains `choices`.

The service closes a connection whose `Hello` has not arrived complete within
5 seconds (decision 30). A client sends it as soon as it connects. A first
frame that is not `Hello` is answered with `Error(Invalid)` and the connection
closes.

The service serves 32 connections at once; a further client waits for a free
one. One account may hold 16 of them, counted from the moment a connection
opens. The service answers the 17th at once, without waiting for its `Hello`,
with `Error(Failed)` ("SysPilot has too many connections open from this
account. Close other SysPilot windows and try again.") and closes the
connection. A client reads that answer if its `Hello` was already written;
one that writes it after the close gets a broken pipe. An app window holds one
connection for its events and opens another for each load and each change
while it runs, so a few windows and a command line stay well under the limit.

`elevated` tells the client how the service sees it. It is computed once per
connection from the client's token and does not change afterwards.

Before the handshake the client checks that the pipe is owned by LocalSystem or
Administrators, and refuses to talk to anything else.

### Requests

After the handshake the client sends one request and reads one response, in
strict alternation. The rows are in the order of the `Request` enum, which is
the order postcard encodes them in (`Hello` is the handshake above).

The client gives the handshake 10 seconds and each request 120 seconds
(decision 56). A service that says nothing in that time fails the call with
`ClientError::TimedOut`, and the client answers every later request with the
same error without using the connection, as the late answer would be read as the
next one's. The command line takes no limit for `enable`, `disable`, `reapply`
and `apply`, which wait for the custom commands they run. An event stream has
none either: a subscription with nothing to report is quiet.

| Request                         | Response      | Needs elevation |
| ------------------------------- | ------------- | --------------- |
| `Status`                        | `Status`      | no              |
| `Catalog`                       | `Catalog`     | no              |
| `States`                        | `States`      | no              |
| `Profile`                       | `Profile`     | yes             |
| `History { limit }`             | `History`     | yes             |
| `Sensors`                       | `Sensors`     | no              |
| `SystemInfo`                    | `SystemInfo`  | no              |
| `Subscribe { sensors }`         | `Subscribed`  | no              |
| `SetTweak { id, enabled }`      | `Ok`          | yes             |
| `PutCustom(action)`             | `Ok`          | yes             |
| `RemoveCustom { id }`           | `Ok`          | yes             |
| `Reapply { id }`                | `Ok`          | yes             |
| `SetProfile(profile)`           | `Ok`          | yes             |
| `SetLogging(config)`            | `Ok`          | yes             |
| `SetFans(curves)`               | `Ok`          | yes             |
| `ClearHistory`                  | `Ok`          | yes             |
| `Shutdown`                      | `Ok`          | yes (console runs only) |
| `SetUpdates(mode)`              | `Ok`          | yes             |
| `CheckForUpdate`                | `Ok`          | yes             |
| `InstallUpdate`                 | `Ok`          | yes             |
| `SetTuning(settings)`           | `Ok`          | yes             |
| `ApplyTuning`                   | `Ok`          | yes             |
| `RefreshTuning`                 | `Ok`          | no              |
| `ChangePower(change)`           | `Ok`          | yes             |
| `ApplyPower`                    | `Ok`          | yes             |
| `ChangeRegion(change)`          | `Ok`          | yes             |
| `ApplyRegion`                   | `Ok`          | yes             |
| `ChangeMmAgent(change)`         | `Ok`          | yes             |
| `ApplyMmAgent`                  | `Ok`          | yes             |
| `RefreshMmAgent`                | `Ok`          | no              |
| `SetTweaks { ids, enabled }`    | `Ok`          | yes             |
| `ProcessRules`                  | `ProcessRules` | yes             |
| `ChangeProcess(Change)`         | `Ok`          | yes             |
| `ChangeTweaks(changes)`         | `Ok`          | yes             |

`ProcessRules` returns saved launch rules, paused identities, removed paths with pending
restorations, and the last 64 changes and failures since service start,
newest first. `ChangeProcess` takes `Once` (PID, creation FILETIME, image
path and settings), `Save` (`keep`, path and settings), `Remove` (path) or
`RetryRestore` (removed path). A retry is refused when the path has an
active rule. An omitted field in a one-time change is
left alone. Saving replaces the whole rule. Removing a field from a rule
restores its original value on tracked instances. A refusal can describe a
partial change, so read back the report and live settings after a failure.
The app reads live processes with its own access rights.

`SetTweaks` is one change: every ID is turned on or off, or none when one is
refused. It is how an entry goes on with the entries it requires, and how a
required entry goes off with those that need it, in any order. `SetTweak`
alone is refused with `Requires` or `RequiredBy`, which name the others.

`ChangeTweaks` is the same for entries with choices: each change names an entry
and what to keep of it, `LeaveAlone`, `Default` or `Choice(key)`. `enabled` in
the other two stands for `Default`, and off for `LeaveAlone`. A key the entry
doesn't have is refused, as are two different changes to one entry.

Any request can instead be answered with `Refused(Refusal { code, reason })`.
The reason is data (`RefusalReason`: which entry, which plan, what Windows
didn't do and its error), and the app words it in its own language; its
English `Display` is what the command line prints. A reason in technical words
(`Invalid`) is for a request the app wouldn't send.

`Catalog` answers with every entry's ID, title, actions and conditions, and
with empty texts for the rest (`summary`, `detail`, `side_effects`, `source`,
a choice's `label` and `effect`, and `risk`, which stays present and empty where
there is one). A client
fills them in by ID with `Catalog::take_texts` from its own copy,
`syspilot_text::catalog::english` ([decision 100](decisions.md#100-the-service-carries-the-catalog-without-its-descriptions)).

`Error { code, message }` refuses the connection itself, before or at the
handshake: a protocol mismatch, a first frame that is not `Hello`, too many
connections. Its shape never changes, so that an app and a service of
different releases still read each other's `ProtocolMismatch`.

| Code               | Meaning                                              |
| ------------------ | ---------------------------------------------------- |
| `ProtocolMismatch` | App and service are from different releases.         |
| `AccessDenied`     | The request needs an elevated administrator.         |
| `NotFound`         | No entry with that ID.                               |
| `Invalid`          | The request is malformed; the message names the field. |
| `Failed`           | The service could not do it (for example, save).     |
| `Unsupported`      | Not available in this build or on this Windows.      |

The profile and the history are privileged to read, not only to write: custom
actions can contain command lines, and the history shows what changed on the
machine.

A history line's `id` is the tweak or custom action it is about, or one of three
reserved forms for what a part of the service did on its own:

- `power` for the power settings: switching plans with the power source,
  putting settings back, holding them back.
- `region` for the time and language settings: putting settings back, holding
  them back, syncing the clock.
- `tuning:<device key>` for the tuning of one device (`tuning:gpu.amd-699f.bus-3`,
  keys as in `TuningDevice.key`): setting values again after a restart, a
  wake, a sign-in or a change by something else, giving up when something
  else changed them again after they were set three times, holding them
  back, and a failure to set them.

None is an entry, and no entry can have any of them. Catalog IDs are lowercase
letters, digits and hyphens in words joined by dots, and have at least one dot
(`power.something` is a tweak of the Power category), so `power`, `region` and
anything with a colon are refused; custom action IDs start with `custom.`. The tuning
form uses a colon because `tuning.something` would be a valid catalog ID the day
a category has that name. A client that doesn't know an ID, such as an entry
removed since, shows it as it is.

### Events

`Subscribe` turns the connection into a one-way stream of
`Response::Event(...)` frames. A client that wants both sends requests on a
second connection.

| Event            | Sent when                                                      |
| ---------------- | -------------------------------------------------------------- |
| `StatesChanged`  | An entry's state or the history changed.                       |
| `ProfileChanged` | The stored profile changed.                                    |
| `SensorsChanged` | The set of sensors changed; read `Sensors` again.              |
| `StatusChanged`  | Something in `Status` changed.                                 |
| `Sampled`        | A new sample is in the section (sensor subscribers only).      |
| `Stopping`       | The service is shutting down.                                  |

Events say *that* something changed, not *what*. The client re-reads what it
shows. That keeps events tiny and makes a missed event harmless.

A subscriber that does not read is dropped when 64 events are waiting for it.

The service samples while a subscriber asked for `sensors: true`, the sensor
log is on, or a fan curve is turned on. When none of those remain, sampling
stops and the worker is released.

### Fans in the status

`Status` carries `fan_control` (whether this service accepts curves) and
`fans`, a `FanStatus`:

| Field          | Content                                                                 |
| -------------- | ----------------------------------------------------------------------- |
| `availability` | `NotInBuild` (no `fan-control` feature, as in every release), `ReadOnly { reason }` (the reason is in words for the user: PawnIO missing, board unknown, entry not validated) or `Controllable`. |
| `board`        | The board as the catalog names it, or its SMBIOS name; empty when unknown. |
| `channels`     | The board entry's channels, plus any profile curve on a channel the entry does not list. Empty for a board that is not in the catalog. |

Each channel is a `FanChannelStatus`:

| Field             | Content                                                            |
| ----------------- | ------------------------------------------------------------------ |
| `channel`         | The key of its duty sensor, `board.pwm<N>`. A profile curve names the channel by it. |
| `label`           | The header's name from the catalog entry.                          |
| `tach_sensor`     | The key of its tachometer sensor, e.g. `board.fan2`, if the entry names one. |
| `min_duty_pct`    | The lowest duty the entry allows.                                  |
| `curve`, `sources`| The profile's curve and the sensor keys that drive it; empty if none. |
| `active`          | The profile enables the curve and the board is `Controllable`.     |
| `target_duty_pct` | The duty last asked for; `None` while the BIOS holds the channel.  |
| `phase`           | `Bios`, `Manual` (following the curve), `FailSafe` (a source failed, held at 100 %), `ReleasePending` (handing back failed, retried) or `Blocked` (found in manual mode with no saved original, left alone). |
| `problem`         | The last thing that went wrong with the channel, if still so.      |

`StatusChanged` is sent when a channel's phase or problem changes or its
target moves by five points. Clients re-read `Status`; the sensor values of
the fan (`board.fanN`, `board.pwmN`) travel in the section like any other.

### Updates in the status

`Status` carries `update`, an `UpdateStatus`:

| Field          | Content                                                                 |
| -------------- | ----------------------------------------------------------------------- |
| `mode`         | What the profile asks for: `Off` (never look, never mention), `Notify` (look once a day and say so; the default) or `Automatic` (also install, while no client is subscribed). |
| `state`        | `Idle`, `Checking`, `Available { version }`, `Installing`, `Failed { reason }`, or `Unavailable` for a copy that does not update itself (a console run or a test instance). |
| `checked_unix` | When a look last succeeded, since the service started.                  |

`CheckForUpdate` and `InstallUpdate` answer `Ok` at once: the work is done by
the updater, and its outcome arrives as a `StatusChanged` event and a new
`state`. `InstallUpdate` needs no earlier look and installs whoever is
connected; the installation stops the service and closes the app, so a client
that sent it should expect its connection to end. A copy in the state
`Unavailable` answers both with `Unsupported`.

### Tuning in the status

`Status` carries `tuning`, a `TuningStatus`: the devices whose driver lets
values be set, as the tuner last saw them, and `problem`, the reason when the
last look failed or an interface could not list its devices. A setting for a
device that was not listed is then `Failed` with that reason, not `Missing`.
The first `Status` after the service starts waits for that look. Each device is a `TuningDevice`:

| Field       | Content                                                                    |
| ----------- | -------------------------------------------------------------------------- |
| `key`       | What a profile setting names it by, e.g. `gpu.amd-699f.bus-3`: vendor, PCI device ID and bus number. |
| `name`      | The device's name from its driver.                                         |
| `interface` | What its values are set through, in words, e.g. "AMD Radeon driver (Overdrive N)". |
| `controls`  | One `TuningControl` per value the driver offers.                           |
| `enabled`   | Whether the profile has a setting in effect for it.                        |
| `state`     | `Unmanaged` (no setting in effect), `Applied`, `Different` (other values right now; being set), `Contested` (something else keeps changing them; given up until the next trigger), `Held` (not set since a start that followed an abnormal stop), `Failed { reason }`, `Missing` (a setting for a device that is not there; it has no controls) or `HeldMoved` (not set: cards that share a PCI device ID changed their keys since the service last saw them, so a saved setting may name the other card; `ApplyTuning` or a saved change confirms it). |

Each control is a `TuningControl`:

| Field            | Content                                                               |
| ---------------- | --------------------------------------------------------------------- |
| `key`            | Its name in a setting, e.g. `power-limit` or `core-p7-voltage`.       |
| `kind`, `state`  | What it is (`PowerLimit`, `CoreClock`, …) and, for a clock or a voltage, the number of the performance state it belongs to. |
| `unit`           | `Percent`, `Celsius`, `Megahertz`, `Millivolt` or `Rpm`.              |
| `min`, `max`     | The range the driver states. A value outside it is refused.           |
| `step`           | A hint for an editor. The driver's own defaults need not be on it.    |
| `default`        | What the driver uses when left alone.                                 |
| `current`        | What the device has now.                                              |
| `wanted`         | The value the profile's setting lists, if it lists one.               |

`SetTuning` replaces the profile's settings. It is refused with `Invalid` when
a value is outside its control's range or names a control the device does not
have; a device that is not present is not judged. `ApplyTuning` starts a new
round for every setting in effect, including one that is `Held` or
`Contested`. Both answer `Ok` at once; what the tuner did arrives as
`StatusChanged`. `RefreshTuning`, open to anyone, has the devices looked at
again when the last look is more than ten seconds old, and answers `Ok`
either way. The app sends it with every reload while its Tuning page is open;
`Status` itself never starts a look after the first.

### Power in the status

`Status` carries `power`, a `PowerStatus` read from Windows on each request:

| Field          | Content                                                                 |
| -------------- | ----------------------------------------------------------------------- |
| `plans`        | Every power plan: `guid`, `name` and `values`, the plugged-in and battery value of each setting the plan has, by key (`display-off`, `lid-close`, …; the list is `POWER_SETTINGS` in `crates/proto/src/power.rs`). |
| `active_plan`  | The GUID of the plan in use.                                            |
| `on_battery`   | Whether the PC runs on battery right now.                               |
| `hardware`     | Whether it has a battery, a lid, a power button and a sleep button, and whether its processor has two kinds of cores. The app hides settings for what is not there. |
| `hibernation`, `fast_startup` | Whether each is on, or `None` when the service could not read it. `None` is not off: the app shows "Unknown" in place of the switch and says it couldn't be read, and `syspilot-svc status` prints `unknown`. `fast_startup` is Windows' own value, which it keeps while hibernation is off, so a reader treats it as off then. |
| `held_back`    | The kept settings stopped being put back because something else keeps changing them. |
| `problem`      | Why something could not be read or applied, in words, one line for each failure: first why the plan for the power source was not switched on, then what the last attempt to keep the settings could not put back (as `"Turn off the screen after" couldn't be put back in plan "Balanced": …`), then each read that failed (a plan setting last, as `The "Turn off the screen after" setting of "Balanced" couldn't be read: …`). A setting a plan doesn't have is no failure. The plan, hibernation and fast startup are always named; only plan settings, the kept ones that could not be put back and the ones that could not be read, are named up to three and the rest counted (`And 5 more power settings couldn't be read`; a single failure over three is named, not counted); a sentence that comes up twice is told once. |

`ChangePower` carries one `PowerChange`, done at once:

| Change                                  | Effect                                                     |
| --------------------------------------- | ---------------------------------------------------------- |
| `Enforce(on)`                           | Start keeping the settings, recording the plans in use, their values, hibernation and fast startup as they are now; or stop keeping them, leaving the system as it is. |
| `Plans { plugged_in, battery }`         | The plan for each power source. The one for the current source is activated now and whenever the source changes, kept or not. |
| `Value { plan, setting, plugged_in, battery }` | Sets one setting of one plan; a missing side is left alone. |
| `Hibernation(on)`, `FastStartup(on)`    | Fast startup can't be turned on while hibernation is off.  |
| `CreatePlan { from, name }`             | A copy of `from` under a new name.                         |
| `RenamePlan { plan, name }`, `DeletePlan { plan }` | The active plan and the plans chosen for a power source can't be deleted. |

While the settings are kept (`Profile.power.enforce`), the service puts them
back at start, on wake and when the power keys change; three restores within a
minute hold them back until the next start or wake, `ApplyPower` or the next
change.

### Time and language in the status

`Status` carries `region`, a `RegionStatus`, read from Windows on each request:

| Field            | Content                                                               |
| ---------------- | --------------------------------------------------------------------- |
| `time_zone`      | The time zone's Windows ID, or `None` when it couldn't be read.       |
| `auto_time_zone` | Whether Windows sets the time zone from the PC's location, or `None` when it couldn't be read. |
| `auto_time`      | Whether Windows sets the clock from the internet, or `None` when it couldn't be read. |
| `user`           | The asking user's language settings, a `UserRegionStatus`; `None` when the service doesn't know who asks or that user isn't signed in. |
| `clock`          | A `ClockStatus`: `syncing` (a sync is under way or waiting to be tried again), `synced_unix` (when the last one worked, `None` since the service started) and `problem` (why the last one didn't work). |
| `held_back`      | The kept settings stopped being put back because something else keeps changing them. |
| `problem`        | What went wrong reading or keeping the settings, if it is still so.   |

`UserRegionStatus` holds `languages` (preferred first, each with its
keyboards), `default_keyboard`, `display_language` (`None` follows the language
Windows was installed with), `format`, `location` (a Windows geographical ID)
and `applying`, which is true while SysPilot is setting them.

The lists the page picks from (time zones, languages, keyboards, countries) are
not in the protocol: the app reads them from Windows itself.

`ChangeRegion` carries one `RegionChange`, done at once. `Languages`,
`DisplayLanguage`, `Format` and `Location` are for the user who asks; the others
are for the PC:

| Change                                  | Effect                                                     |
| --------------------------------------- | ---------------------------------------------------------- |
| `Enforce(on)`                           | Start keeping the settings, recording the time settings and the asking user's language settings as they are now; or stop keeping them. |
| `SyncClock(on)`                         | Turn syncing the clock after the settings are applied on or off. |
| `SyncNow`                               | Sync the clock with the internet now.                      |
| `TimeZone(id)`, `AutoTimeZone(on)`, `AutoTime(on)` | Set the time zone by its Windows ID (this turns setting it automatically off), or turn setting the time zone or the clock automatically on or off. |
| `Languages { languages, default_keyboard }` | Set the user's languages, their keyboards and the default keyboard. At least one language. |
| `DisplayLanguage(tag)`, `Format(tag)`, `Location(id)` | Set the user's display language, regional format, or country or region. |

While the settings are kept (`Profile.region.enforce`), the service puts them
back at start, on wake and when a user signs in; `ApplyRegion` applies them
again now, also after they were held back, and syncs the clock if
`Profile.region.sync-clock` asks for it. The history lines the service writes
for these have the `id` `region`.

### Memory management (`MMAgent`)

`Status` carries `mmagent`, an `MmAgentStatus` with `values` (`Option<MmAgentSettings>`
covering `application-launch-prefetching`, `application-pre-launch`,
`memory-compression`, `operation-api`, `page-combining` and
`max-operation-api-files` in `1..=8192`), `busy`, `held_back` and `problems`.
`ChangeMmAgent(change)` applies one change (`Keep`, one of the five boolean
switches, or `MaxOperationApiFiles(u32)`); before the first read the service
refuses it with `MmAgentUnread` and starts the read. `ApplyMmAgent` clears
`held_back` and applies the kept settings again, and `RefreshMmAgent` reads
them again with `Get-MMAgent`, unless a job is out or the last read is under
10 s old. A setting Windows refuses to change (error 50) comes back as
`MmAgentProblem::Unsupported` in `problems`, stays there, and isn't put back
again until the service restarts. History lines use the `id` `mmagent`; a
put-back line names only what the `Apply` changed.

## Sensor section

| Property | Value                                                    |
| -------- | -------------------------------------------------------- |
| Name     | `Global\<instance>.Sensors`                              |
| Size     | 16 KiB                                                   |
| Access   | Service: read/write. Authenticated users: read.          |
| Capacity | 1020 sensors                                             |

The section is an array of 64-bit words, always accessed atomically:

| Word | Content                                                          |
| ---- | ---------------------------------------------------------------- |
| 0    | Magic `SYSP` and layout version                                  |
| 1    | Section size and capacity                                        |
| 2    | Sequence number (odd while a write is in progress)               |
| 3    | Sample time, milliseconds since the Unix epoch (0: no sample)    |
| 4    | Sample count and sensor-set generation                           |
| 5–7  | Reserved                                                         |
| 8…   | Per sensor: `id` and a valid flag, then the value as `f64` bits  |

Readers use the sequence number as a seqlock: read it, copy the data, read it
again, and retry if it was odd or changed. A reader never blocks the writer and
never sees half a sample.

A reader that keeps the section open keeps the kernel object alive after the
service that made it has stopped. The next service adopts it when SYSTEM or
Administrators own it, and publishes an empty sample (time 0, no entries,
generation 0) before it serves anything, so the old sample is never read as a
new one. The sequence number only counts up across a restart, and a writer
that died between its two stores leaves it odd, which the next publish
corrects (decision 80).

`Sensors` returns the metadata (name, unit, device) for each ID together with a
`generation`. When the generation in the section differs from the one the
client holds, the IDs mean something else and the client must fetch `Sensors`
again.

## Sensor worker

The service and `syspilot-sensors.exe` talk over the worker's standard input
and output (`proto::worker`). This is internal: both always come from the same
build, so it carries no version.

| Direction         | Content                                                        |
| ----------------- | -------------------------------------------------------------- |
| Worker to service | Once, first: a `Probed` frame with the driver state, the features, the system inventory, the sensor list and the `FanStatus` the board allows (channels, availability and reason, no curves yet). |
| Service to worker | The byte `s` for each sample wanted. Any other byte is ignored by an older worker. |
| Worker to service | One `Sample` frame per `s`: one optional value per sensor, in the order of the sensor list. |
| Service to worker | The byte `f` followed by a `FanPlan` frame (the state directory and the enabled curves). It replaces any earlier plan; an empty one follows nothing and hands every channel back to the BIOS, including any the state directory still records from a crashed worker. Sent only when the curves changed and to each new worker; the first one goes out even when the profile has no enabled curve. |
| Service to worker | The byte `z` when the machine is about to sleep: every channel goes back to the BIOS and nothing is written until `r`, the byte for the wake. |
| Worker to service | A `Fans` frame, a `FanRuntime` per channel (phase, target duty, problem), whenever something in it changed. It may arrive between a `Sample` and the next one; the service keeps the latest. |

Frames use the pipe's framing. The end of the worker's input tells it to exit,
and with fan control it first hands every channel back to the BIOS. A plan
that does not decode ends the worker the same way. The service waits up to 20 s
for `Probed` and 750 ms for each `Sample`. While a session holds a channel and
no request comes for two seconds, the worker reads the sensors and steps by
itself.

## Updater

The service and `syspilot-update.exe` exchange even less (`proto::update`),
and again both come from the same build. The service starts the updater with
one command and reads one line from its standard output.

| Command               | Line on success                     |
| --------------------- | ----------------------------------- |
| `check`               | `current`, or `available <version>` |
| `install <directory>` | `installing <version>`, or `current` when there was nothing newer |

A failure is a non-zero exit code and a sentence on standard error, which
becomes the `reason` of `Failed`. After `installing` the updater has started
Windows Installer and exits; the service is stopped by the installation. It
starts the installer without its own standard handles, so the service sees
the updater end, and reads `installing`, while the installation is still
running. If the service is still running half an hour later, the state becomes
`Failed` and names the installer's log.

## Tuner

The service and `syspilot-tune.exe` exchange two frames over the tuner's
standard streams (`proto::tuning`), in the pipe's framing; both come from the
same build. The tuner takes no arguments.

| Direction         | Content                                                        |
| ----------------- | -------------------------------------------------------------- |
| Service to tuner  | One `TuneJob`: the settings to apply and the keys of the devices to put back to their defaults. Both empty means "only look". |
| Tuner to service  | One `TuneReport`: every device it found with its controls as they are after the job, per device the problem the job ran into, if any, and `problem`, why an interface could not list its devices, if one could not. |

The tuner does resets first, then the settings, and writes only what differs
from what the device already has. A setting with one bad value changes
nothing on its device. The service waits 15 s for the report and then
terminates the tuner; a job without a report counts as failed.

## Compatibility rules

- Enums are externally tagged and only ever grow at the end. postcard encodes a
  variant by its index, so reordering or removing one is a protocol break.
- Any change to a message's fields bumps `PROTOCOL_VERSION`.
- TOML documents (catalog, profile) use kebab-case keys and carry a `schema`
  number where they are stored.
