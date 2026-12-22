# Fan control: registers, checks and what a human must still validate

Research note for the `fan-control` cargo feature of `syspilot-hw`. Decision
12 keeps version 1 from writing to hardware, so the feature is off by
default and must stay off until the checklist at the end is done on a real
board. Nothing here was run against real hardware: every write path was
exercised against the replay bus and the PawnIO fake only.

## Source

- Linux `drivers/hwmon/nct6775-core.c` and `nct6775.h`, the tree's last
  commit touching the file being `39cd14ca605d1aa55a0ad26767014a88b5c39f20`
  (2026-11-16), read on 2026-11-23. The `nct6776` and `nct6779` cases of
  `nct6775_probe` select the tables below.
- The Nuvoton NCT6779D datasheet was **not** consulted. Every register
  claim below rests on the Linux driver alone and is **unverified** against
  the datasheet.

## Registers

For duty output `n` (1 to 5 on the NCT6779D, 1 to 3 on the NCT6776F), the
bank-and-index addresses of the hardware monitor are:

| Role | Register | Linux table | Meaning |
|---|---|---|---|
| Fan mode | `0x102, 0x202, 0x302, 0x802, 0x902` | `NCT6775_REG_FAN_MODE` | bits 6:4 select the mode, 0 being manual (`reg_to_pwm_enable` reads `(reg >> 4) & 7`); bits 3:0 hold tolerance settings |
| Manual duty | `0x109, 0x209, 0x309, 0x809, 0x909` | `NCT6775_REG_PWM` | `0..=255` for `0..=100 %`; the output while the mode is manual |
| Duty read-back | `0x001, 0x003, 0x011, 0x013, 0x015` | `NCT6775_REG_PWM_READ` | the duty the chip currently drives; Linux reads it in the automatic modes |

Linux switches to manual in `store_pwm_enable`: it reads the fan-mode
register, keeps `reg & 0x0f`, ORs in `pwm_enable_to_reg(manual) << 4`, which
is 0, and writes it back. `NCT6775_REG_FAN_MODE` and `NCT6775_REG_PWM` are the
same tables for the NCT6776F and the NCT6779D.

The code in `crates/hw/src/fan/nct677x.rs` does the same and no more:

- **Taking control**: writes the manual duty first, then the fan-mode
  register with bits 7:4 cleared and bits 3:0 kept. The duty goes first
  because in the BIOS's automatic modes the manual register is not the
  output, and the mode switch would otherwise make the fan jump to whatever
  it held.
- **Setting a duty**: refuses unless the channel is still in manual mode,
  then writes the manual duty register. It tells the controller when the
  BIOS or another tool took the channel back.
- **Restoring**: writes the saved manual duty, then the saved fan-mode
  value, so the output type, temperature source and SmartFan tables, which
  are never touched, resume the BIOS's curve.
- **Never written**: the DC/PWM output type, the temperature-source select
  registers, the SmartFan target, step and stop/start registers, the
  tachometer registers. A write allow-list in `bus/mod.rs`
  (`is_permitted_fan_register`) holds the ten registers above and is checked
  by both the PawnIO and the replay bus.

The bus offers no raw data-port write: the only fan write is
`SuperIo::hwm_write_fan_register`, which exists only with the feature, takes
a 16-bit address and a value, rejects an address outside the allow-list and
leaves bank 0 selected, also when a step fails.

## What the build guarantees

- Without the feature there is no trait method, function or type that can
  write a fan register. The `SuperIo` trait carries a `compile_fail`
  doctest that fails to compile a call to the write method, active only
  without the feature. `spd-paging` follows the same pattern.
- The board catalog (`catalog/boards/`) is always compiled but only
  describes. A board is offered for control only if its entry says
  `validated = true` with a validator and a date, names a chip that has a
  write path, and matches the chip the driver detected. The shipped entry,
  for the reference board, says `validated = false` and so stays read-only.
  An unknown board is read-only.
- `tests/driver.rs` refuses to open the driver whenever the feature is on,
  so `SYSPILOT_TEST_PAWNIO` cannot run a write against hardware by mistake.

## Fail-safe behaviour (pure logic, tested against fakes)

`fan/failsafe.rs` holds the controller. Its rules are tested against
`FakeFanChannel` and `FakeOriginalStore` with injected failures:

- The original registers are saved to an `OriginalStore` before the first
  write and kept until a restore is confirmed. A failed restore keeps the
  record and is retried on every tick.
- **A restore that fails holds the fan at 100 %** (decision 47). A restore
  writes the saved duty, then the saved mode. The saved duty is what the BIOS's
  automatic mode had left in the manual-duty register, which can be 0, so a
  restore that fails on the mode write leaves the channel manual at that
  value. A release that fails in a tick (a curve write, the sensor fail-safe's
  write, a takeover), in a recovery or in a suspend therefore holds a channel
  known to be in manual mode at 100 % in the same step, and every retry that
  fails again does the same, because it writes the saved duty again. So does a recovery
  that found a stored original and couldn't read the channel's mode: the
  record says SysPilot may have taken it, and the write reads the mode first.
  A channel that is neither is not held. The write order stays as it is.
- **A channel in an automatic mode is not restored.** A restore reads the mode
  first, in the same bus transaction, and writes nothing to a channel that
  reads the same automatic mode (1 to 4) twice (decision 48).
- Stop, pre-shutdown, suspend, drop and a panic path restore the originals.
  The drop that ends a process also holds a channel whose last restore
  half-fails, with the time a final stop leaves it (decision 47).
  The release profile has `panic = "abort"`, so `Drop` does not run on a
  panic: `install_panic_release` wraps the panic hook and `PanicRelease`
  restores from it.
- **The panic path does not go through the controller.** A panic during
  `tick`, `suspend` or `stop` runs the hook on the same thread in the middle
  of the step, and the step holds the controller across its register I/O. A
  hook that waited for the controller (the first design waited 250 ms and
  gave up) leaves the channel in manual mode when the process then aborts.
  Instead, each channel keeps its saved registers in a small shared record
  (`Original`) that the controller sets before its first write to the channel
  and clears after a confirmed restore; the controller hands the hook a
  `PanicRelease` made of those records, a second handle on each channel's
  output (`FanChannel::duplicate`, the same bus and the same allow-listed
  writes) and the store behind a per-call lock (`SharedStore`). The hook
  restores each channel that has a record and clears its stored record. None
  of these three locks is held across register I/O (the bus lock is, for one
  operation), and every wait in the hook, the bus lock included, is bounded
  to 250 ms. The session owns its
  controller outright, with no lock around it. One case remains: a panic
  inside a bus transaction itself (not the driver returning an error, which is
  an ordinary failure) leaves the bus lock held by the thread now running the
  hook, so the hook gives up after 250 ms; the record stays in
  `fan-originals.toml` and the next start restores it. A record the hook
  could not clear is harmless: the next start reads an automatic mode and only
  clears it.
- **A channel the hook handed back is not taken again** (decision 38). The
  controller saves a channel's original in the shared record and then writes
  the takeover, and the hook runs on whichever thread panicked, so the hook
  can restore the channel and clear its record after the controller thread has
  passed its last check and before the takeover reaches the chip. That write
  would land behind the restore: manual mode at the curve's duty and no
  record. With `panic = "abort"` the next start's recovery finds manual mode
  with no original, raises the channel to its minimum and blocks it for good,
  and the BIOS mode is lost; in an unwinding build the controller sits in the
  manual phase with no original, so a stop writes nothing. Two guards: the
  hook calls `FanChannel::halt_bus` on its own handle before it restores, which
  sets a flag on the fan bus under the bus lock, and the bus then refuses every
  write that is neither a restore nor a write of 100 % to a channel no restore
  has handed back, on every handle (a read and a restore still go through);
  and a takeover that finds the shared record gone once its write returned
  hands the channel back from its own copy and does not enter the manual
  phase. The 100 % exception is there for a hook whose restore failed: the fan
  is still in manual mode at its last duty, and raising it is what keeps it
  cool. Once a restore has gone through on the halted bus, the bus refuses 100
  % to that channel too, whatever the controller believes, because the
  write around the mutex doesn't read the mode and would overwrite the duty
  the BIOS has again. A restore that fails on its mode write is not recorded as
  a hand-back. The hook halts the bus of every channel, also one it holds
  nothing on.
- **A halted channel stays with the BIOS for the session** (decision 38). Every
  refusal of the halt is a distinct error. The controller that meets it hands
  the channel back from its saved registers if it has some (holding the fan at
  100 % while that fails), reports once that fan control stopped after an
  internal error and stays off until the service restarts, and from then on
  reads, saves and writes nothing for the channel: no takeover is tried again,
  so the originals file isn't rewritten and the chip isn't written every few
  seconds. The message is true of the process: the halt is per bus, so the
  hook also sets a process-wide flag and every bus opened afterwards (a plan
  change in a worker that survived the panic) starts halted, takes no channel
  and reports the same text. A restore that fails and goes through later says
  it again, since `Released` clears the problem. This only happens in an
  unwinding build; the release profile aborts after the hook.
- **One hook per process, over a swappable slot.** `install_panic_release`
  installs the hook the first time (a `Once`) and puts the session's
  `PanicRelease` in a static slot; the hook reads the slot when a panic
  happens. Each new plan puts its release in the slot, which drops the
  previous one (and with it that session's duplicate bus handles and its
  PawnIO handle); a session's `Drop` empties the slot if it still holds that
  session's release, so a stopped worker does not keep a handle open. The
  earlier design installed one hook per session, each holding its
  controller, so every replaced session stayed open and a panic walked all
  of them.
- A missing, `None`, non-finite or implausible reading (outside -20 to
  125 degrees C), or a gap between ticks longer than the policy allows,
  drives the channels using that sensor to 100 % without ramping. Control is
  taken again only after a configurable run of good readings, also after a
  resume.
- **A bus another program won't release.** The ISA mutex has an ACL open
  to everyone, so a hung or hostile program can hold it for good, and every
  duty write, hold and restore would then fail with contention. The two safety
  writes, a restore and 100 %, are repeated without the mutex once the bus has
  seen it held for 3 seconds across at least 3 attempts, none more than 2.1
  seconds after the one before, and no suspend or resume in between
  (`MUTEX_BYPASS_AFTER`, `MUTEX_BYPASS_MIN_ATTEMPTS`, `MUTEX_RUN_MAX_GAP` in
  `fan/nct677x.rs`),
  through `FanChannel::restore_without_bus_mutex` and
  `full_duty_without_bus_mutex`. The controller asks only straight after the
  normal write failed with contention, reports it in the channel's status
  (withdrawn by `ChannelEvent::ProblemCleared` when the bus gets the mutex
  again), writes 100 % only to a channel known to be in manual mode, and
  never uses it for a curve duty, a takeover or a read. Decision 36 has the
  numbers and what it can do to the other program.
- A restart after a crash with a stored original raises the channel to at
  least its minimum duty and restores the BIOS mode, if the original was saved
  in the boot the machine is in. After a reboot the BIOS has programmed the
  chip again and the user may have changed the header's mode in its setup, so
  the store hands out no record of an earlier boot and the channel is treated
  as one with no record (decision 48). The same holds for a record from before
  a sleep, a hibernation or a Fast Startup shutdown (on by default), which keep
  the kernel session although the BIOS programs the chip again: the store
  compares the time asleep too (issue 277). That is verified by documentation
  only, not on a machine that hibernated (decision 48). A channel found in
  manual mode with no stored original is never recorded as the BIOS mode: it
  is raised to its minimum if below and left blocked. The same holds when
  control is about to be taken: the controller reads the channel's state first,
  and a channel another tool put in manual mode meanwhile is blocked, not saved.
- Recovery visits every channel in `fan-originals.toml`, not only the ones
  the new plan has a curve for. The session lists the store
  (`OriginalStore::channels`) and gives each recorded channel that has no
  curve a restore-only plan (`ChannelPlan::restore_only`): the controller
  restores it, clears its record and retries a failed restore on every step,
  and never takes it. A record for a channel the board entry does not list is
  left untouched and reported as blocked. A restore that fails leaves the
  channel in the "release pending" phase, never "BIOS".

## How it is wired (decision 18)

The curves of a profile run in the sensor worker, next to the registers, and
not in the service. Both ends need the `fan-control` feature:
`syspilot-sensors/fan-control` for the worker that writes and
`syspilot-svc/fan-control` for the service that accepts curves. A release has
neither.

- **Whether control is allowed** is decided once, in the worker's probe, by
  `fan::layout::assess`: PawnIO usable, the baseboard's name read from
  SMBIOS, the Super I/O chip the probe found, then the catalog compiled into
  the binary (`BoardCatalog::shipped`). The first thing that fails is the
  reason shown, in words: PawnIO isn't installed, the board's name couldn't
  be read, the sensor chip has no fan control, the board isn't in the
  catalog, its entry hasn't been validated. Only a validated entry for the
  detected chip yields a `ControlGrant`, and the worker opens a fan bus only
  from one. The reference board's entry stays `validated = false`.
- **The plan** is the profile's enabled curves, sent by the service to the
  live worker (`FANS_REQUEST` and a `FanPlan` frame) when they change and to
  every worker that replaces it. A service that accepts curves sends a first
  plan even when it has no enabled curve: the plan carries the directory of
  the store, which is how a worker learns where to look for what a crash
  left. With no enabled curve the service keeps no worker alive for the fans
  (a worker that runs for the sensors gets the empty plan and recovers), and
  the worker holds a session only while something needs one. A board that
  cannot follow curves keeps no worker either.
- **The session** (`fan/session.rs`) opens the fan bus, puts each curve on its
  channel, runs crash recovery for every channel of the store (decision 48)
  before the first step and then steps from the sensor samples: once per request, and by
  itself every two seconds if the service stops asking (the hub counts a
  self-step as two ticks, so the 2 s and 5 s providers keep their periods).
  With no curve to run
  and nothing in the store it opens nothing; with records and no curve it
  recovers and is dropped, unless a restore failed and has to be retried. A curve for a channel the entry does not list is that
  channel's problem and the BIOS keeps it; the others run. The entry's
  minimum duty is a floor that a profile can raise and never lower.
- **The original registers** are kept in `fan-originals.toml` in the
  service's state directory (`FileOriginalStore`): written to a temporary
  file, flushed and renamed over the old one, before the first write to a
  channel, and removed once the restore is confirmed. Each record carries the
  boot it was saved in (the creation time of the System process, which doesn't
  move when the clock does) and the total time the machine had been asleep or
  hibernated (`QueryInterruptTime` minus `QueryUnbiasedInterruptTime`, which
  grows at a sleep, a hibernation and a Fast Startup shutdown and not with the
  clock); a record of an earlier boot, or from before a sleep, is neither loaded nor
  listed, and the next write leaves it out of the file. A record with no boot
  (a file an earlier build wrote, or a store that couldn't read the boot) is
  kept and restored as before (decision 48). A file that does not
  parse is never overwritten, which leaves the channel alone.
- **What happens at each event**:

  | Event | What the worker does |
  |---|---|
  | A source sensor is missing, fails or reads implausibly | Drives that channel to 100 % at once; takes control again after a run of good readings |
  | The service closes the pipe (stop, crash, uninstall) | Restores every channel before it exits |
  | The service stops asking for samples | Steps by itself every two seconds |
  | The plan changes | Restores the channels, then opens a session for the new curves. The restore is one attempt per channel, with no waiting: the service follows the plan with a sample request and gives up on the worker after 750 ms. A channel that can't be handed back (another tool holds the bus) gets one try at 100 %, which needs the same bus and can fail too. The old session stays, retries on its steps, and the new plan opens when the channel is back ([decision 35](../decisions.md)) |
  | The plan has no enabled curve | Restores the channels it holds and every channel the store still records, then holds no session (unless a restore failed and is being retried) |
  | The machine sleeps | Restores every channel at once and writes nothing until it wakes, except for a channel whose restore failed while it was in manual mode: that one is held at 100 % and its restore is retried on every tick (decision 47) |
  | The machine wakes | Takes control again after a run of good readings |
  | A panic in the worker | The panic hook halts the fan bus (it then refuses every write but a restore and a write of 100 % to a channel no restore has handed back) and restores from the saved registers, without the controller (the release profile aborts; an unwinding build takes no fan again, in any session, until the process restarts) |
  | The worker is killed | Nothing runs. The chip keeps the last duty written, which is never below the minimum, until the next worker that gets a plan finds it in manual mode and restores the BIOS mode from the saved registers, whatever the plan holds, if the machine hasn't had a cold start or slept since: a power-on has the BIOS program the chip again, so the saved registers are dropped (decision 48). A Fast Startup shutdown and a hibernation keep the System process and are told by the time asleep that grows at them (issue 277; verified by documentation only, decision 48). No worker is started only for that: with no curve and no one looking at the sensors, the channel waits for the next one |
  | A restore fails | The record is kept and the restore is retried on every step, also after a stop. A channel known to be in manual mode is held at 100 % after the failed release and after each retry that fails again (decision 47); the worker's last stop retries first, within what is left of the service's two seconds, then tries to hold the fan at 100 %. That write needs the same bus, so when the bus is still held it fails too: the fan stays at its last duty with its record kept, and the next step or the next start's recovery hands it back. After a panic hook halted the bus and its restore failed, the write of 100 % still goes through (the halt lets it pass until a restore has completed), so the fan is held at full speed meanwhile |
  | Another program holds the ISA mutex for 3 seconds or more | The bus counts its own attempts at the mutex; a run of at least 3 failed attempts spanning 3 seconds ends at the first attempt that gets it. Once a run that long exists and a restore or a write of 100 % (the sensor fail-safe, the hold above) has just found the mutex held, that write is made without the mutex and the channel's status says another program is holding the hardware bus. Curve duties, taking control and every read keep refusing ([decision 36](../decisions.md)) |

- **What the status says**: `ServiceStatus.fans` joins the board's channels,
  the profile's curves and the controller's report: for each channel the
  curve, whether it is followed, the duty asked for, the phase and the last
  problem. The reason for a read-only board is in `FanAvailability`. A worker
  that ends takes its report with it, so the status reads "the BIOS holds the
  channel".
- **Tests** use the replay bus, named fakes for the store, the access and the
  worker, and `FakeHardware` in the service. With the feature on, the tests
  that would open the driver or start the real worker (`crates/hw/tests/driver.rs`,
  `crates/sensors/tests/worker.rs`) do not run, and nothing starts a service.

## Verified by replay only

Everything. In detail, the replay bus checked:

- the register addresses, the write order (duty, then mode), the preserved
  low nibble, the restore order and the refusal of any other register;
- that every operation takes the ISA mutex (`FakeBusLocks`) and releases it
  on every path, including failures, and that a held mutex stops an
  operation before any write;
- the run of contention (a manual clock and `FakeBusLocks`): no write
  without the mutex before 3 seconds or 3 attempts, none after an attempt
  that got the mutex, a gap over the limit or a suspend, and a curve duty, a takeover and the reads refused
  even after it;
- the controller over a replayed chip: take control, sensor failure to
  100 %, stop, drop and a restart after a simulated crash;
- the panic hook against a takeover: a channel that runs the hook to its end
  at the moment the control thread asks for the bus, on the replay bus (the
  chip keeps the BIOS registers and nothing is written after the restore) and
  on a fake that lets the write through (the controller hands the channel
  back and does not enter the manual phase); the ticks after the halt (none
  reads, saves or writes anything, and none reports anything); the write of
  100 % that a halted bus takes while a restore has failed, and that it
  refuses once a restore went through, through the mutex and around it (and
  not after a restore whose mode write failed, nor for a channel restored
  before the halt); a session opened after the hook ran, which begins halted,
  takes no channel and reports the same text; and a hook run while its own
  thread holds the bus lock, which gives up within its bounds and restores on
  a second try. No second thread is involved; the order
  of events is made by the fake, so whether the real hook, on a real thread,
  can get there is argued from the code and not observed;
- the session and the worker loop over a replayed NCT6779D: curves following
  samples, a sensor missing from a sample, suspend and resume, a new plan, a
  worker that steps by itself, and the restore when the input closes. The
  service side was checked with fake workers that speak the protocol.

The replay bus returns what the test fixture holds. It cannot tell whether
the real chip behaves as the Linux driver describes.

## Not done

- The datasheet cross-check above.
- Running it on a real board. The wiring above has only been exercised on
  the replay bus and with fakes; the checklist below is still open.
- A curve editor. Curves are written in the profile file and the app shows
  them ([the profile format](../fan-curves.md)).
- A hung hardware read in the worker is not covered by the two-second step:
  the step needs the read to return. The service gives up on a worker that
  misses a sample and replaces it, and the replaced worker is killed if it
  does not leave in two seconds; its registers are then restored by the next
  session, not at once.
- A reading that freezes on a plausible value. The sensor fail-safe catches
  a reading that is missing, not finite or outside -20 to 125 degrees C, not
  one that keeps returning, say, 38 degrees C while the part heats up; the fan
  then stays where the curve puts 38 degrees C for as long as it lasts.
  Checking for a value unchanged for minutes would trip on a steady idle
  temperature, and cross-checking against another reading of the same part
  needs a second sensor every curve can't name, so this is left as a limit
  (#404). A curve on a sensor that has frozen before should follow another.
- Chips of other families (ITE IT87xx, other Nuvoton parts). They have no
  write path, and the board catalog refuses a validated entry for them.

## What a human must validate before the feature may be enabled

On the real board, with a case fan in reach and a way to stop the test
(power button), enabling the feature on a development build only:

1. The catalog entry's `pwm` to header mapping: change one channel and
   watch which header's fan reacts. Fill in the labels from what is seen.
2. The fan reacts to a duty change and the tachometer follows. A channel
   whose tachometer does not move is wired to a DC header or to a different
   output type, which this code does not handle.
3. The minimum duty keeps each fan turning, including from a stop, at the
   value in the entry. Record `may-stop` only for a fan seen to restart.
4. The duty read-back register (`REG_PWM_READ`) agrees with the manual duty
   while in manual mode. The state read relies on it and Linux reads it in
   automatic modes only.
5. Restoring returns BIOS control: after a stop the fan follows the BIOS
   curve again and the two registers read as before the first write.
6. A killed service process or worker leaves the fans at or above the minimum
   duty and the next start restores the BIOS mode (the saved registers are in
   `fan-originals.toml`).
7. Suspend and resume: the controller releases before sleep and takes
   control again only after sensors read correctly.
8. Sensor failure: unplug or block a sensor reading and confirm the fans go
   to 100 %.
9. Another tool (a BIOS-side fan utility, or the board vendor's) does not
   fight the chip. The ISA mutex protects the bus between programs, not the
   fan registers.

Only after every step passes is `validated = true` set in the entry, with
the validator and date, and only then may a release build enable the feature,
by a decision recorded in `docs/decisions.md`.
