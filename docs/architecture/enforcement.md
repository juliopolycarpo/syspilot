# Enforcement

The engine (`crates/engine`) makes the system match a set of enabled entries and
keeps it that way. This page describes its rules. The implementation is
`enforcer.rs` (the state machine) and `ops.rs` (what apply, detect and revert
mean for each kind of action).

## Vocabulary

- **Action**: one thing to keep true. Four kinds exist: a registry value, a
  service start type, a power setting, and a command.
- **Entry**: a catalog tweak or a custom action from the profile. It has one or
  more actions and is either enabled or not.
- **Unit**: one action for one target. A machine-wide action has one unit. A
  per-user action has one unit per signed-in user, and a per-user command runs
  as the user of its unit, in a session of theirs: its check, apply and undo
  each run once per user. A power action has one unit
  per power plan, each with its own snapshot, because every plan holds its own
  values and the active plan changes without the engine.
- **Snapshot**: what was there before the unit was first applied.

## Applying

When an entry is enabled, for each unit the engine:

1. Detects the current state. If it already matches, nothing is written, but
   the unit is still tracked so that later drift is restored.
2. Captures a snapshot, including "the value did not exist" and which registry
   keys had to be created.
3. Saves the snapshot to disk. Only then does it write.

The order matters: if the service dies between steps, the worst case is a saved
snapshot for a value that was never changed, and reverting that is harmless.

If the save fails (the disk is full, the state directory can't be written), the
engine writes nothing: it drops the unit again and the entry reports Failed with
the store's reason. Writing anyway would let a crash before a later save works
lose the original, and the next start would record the tweaked value as the
original. The next reconcile tries the unit again, and so does the retry
deadline the engine keeps while a unit's snapshot, the units or the history
are not saved or can't be read (30 seconds, doubling up to an hour; none once
they are).

If the write fails, the engine reads the state again (decision 77). A state
that still equals the snapshot drops the unit: nothing changed, and the next
reconcile tries again. A write can fail after part of it landed (a power plan's
values are written and then its activation is refused; a service's start type
changes and then its delayed-start flag is refused), so any other state, or one
that can't be read, keeps the unit and its snapshot with the failure as its
problem, and turning the entry off writes the original back. A command has no
state: its unit goes, and its `undo` doesn't run for an apply that failed.

## Saved originals that can't be read

The snapshots are in `state\applied.toml`. The engine reads the file when it
starts, and what it does about a file it can't use depends on what it knows of
the content (decision 49):

- **Read, but not valid.** The file is renamed to `state\applied.rejected.toml`
  before anything can replace it, so its bytes stay as they were (a UTF-16 file
  stays UTF-16), the history says so, and the engine starts with nothing
  applied. The profile and the history get the same (decision 54). The
  originals are gone for the engine; the file is for a person to recover from.
  A file kept earlier is never replaced: the next one is
  `applied.rejected.2.toml`, and so on up to nine.
- **Can't be read.** Another program holds the file open, or access is
  denied. Its content is unknown, so the engine never replaces it: nothing is
  applied, nothing is written to `applied.toml`, the entries report Failed
  with the reason, and the history and the status problems say why. Each
  reconcile (service start, sign-in, a change to the profile), a wake and
  "Apply again" read the file again, and so does a retry deadline: with no
  unit there is no watch and no deadline of a unit, so the engine keeps its
  own, 30 seconds after the failure and then twice as long each time, up to an
  hour. Once it can be read, its units are in use again, and so are their
  originals. The reconcile that reads them also does what the start does for
  units: it drops the failures recorded meanwhile, schedules their intervals
  and evaluates the ones with a `boot` or `change` trigger, so a value that
  drifted meanwhile is put back at once. A unit of a user who is signed out is
  left for their next sign-in, as everywhere else. When a start, a sign-in, a
  wake or "Apply again" is what read the file, it evaluates its own units, and
  the pass skips those: a command with no check runs at every evaluation, so
  none is made twice.
- **Valid, or missing.** The units are loaded, or the engine starts empty.

A damaged file that can't be set aside (the rename fails, or all nine names are
taken) is treated like one that can't be read, until it can.

## A history that can't be read

`state\history.toml` follows the same rule (decision 54). A file that is read
but doesn't parse is renamed to `state\history.rejected.toml` (then
`history.rejected.2.toml` and so on up to nine), bytes and all, and the history
starts empty with a line that names the copy. A file that can't be read, or
can't be set aside, is never replaced. The lines recorded meanwhile stay in
memory, up to the history cap, and show in the app; the status says the history
isn't saved and why. The same retries as for the originals read the file again
(a reconcile, a wake, "Apply again", the retry deadline), and a read that works
puts the file's lines first and the lines recorded meanwhile after them, and
saves the whole. Clearing the history is refused until it has been read: the
lines in memory are only part of it.

## A profile that can't be read

`profile.toml` (in the data directory, not in `state\`) follows the same rule
(decision 54). A file that is read but doesn't parse is renamed to
`state\profile.rejected.toml` (then `profile.rejected.2.toml` and so on up to
nine), bytes and all. The service starts with nothing enabled, which reverts
what was applied, and the status problems name the copy. A file that can't be
read, or can't be set aside, has unknown content and is never replaced:

- The enforcer reverts nothing and applies nothing new. Units already applied
  stay applied and are put back when they drift.
- A request that would change the profile is refused with the reason, before
  anything is done for it: a tweak, a custom action, an imported profile, and
  the settings for logging, updates, fans, tuning, power and time and language.
- The status problems say that the profile can't be read and that SysPilot
  tries again. Until then the profile the app gets is the default.
- The profile is read again at a sign-in, a wake and "Apply again", and when the
  retry deadline of the originals comes (30 seconds, doubling up to an hour).
  A read that works is a start for the profile: the enforcer reconciles, the
  power and time and language settings react as at a boot (the power keeper
  looks at the power source again, so the plan for it is switched on), and the
  logger, the update mode and the tuning are given the profile as after a
  change. The tuning takes it as a start would: the mark of an apply Windows
  didn't survive is kept until then and holds the values back (see
  [tuning](../tuning.md#if-windows-stops)).
- Updates are off until the profile is read, whatever the default says: no look
  is scheduled, so a user who turned them off gets none. The read gives them
  the profile's mode and the first look a start would have made, ten minutes
  after the start.

## Reverting

Disabling an entry restores each unit's snapshot: the old value and type, or
deletion if there was none, and removal of keys that were created for it and
are empty again. Commands run their `undo` command if they have one; a command
without one is not reversible, and the catalog rules keep such entries out of
the Simple level. A command runs in a job object that ends every process it
started when the command returns, also when it finished in time, so a command
can't leave something running.

Per-user units of a user who is not signed in cannot be restored now, because
their registry hive is not loaded. They are marked pending and restored when
that user next signs in.

A unit that stays wanted while its user is signed out is left alone for the
same reason: a per-user command has no session to run in, and a registry
value has no loaded hive. No trigger evaluates it (an interval, "Apply
again", a change), nothing is recorded in the history, and it has no
deadline, so it doesn't wake the service, and its keys aren't watched. The
deadline it kept is in the past when the user signs in again, and the unit
runs at once.

A user counts as signed out from the moment the service is told their last
session logs off, not from when the session list stops naming them: Windows
doesn't document what the list holds then, and the hive stays loaded while a
watch holds it. Until their next sign-in, the engine leaves such a user out of
who it takes as signed in. A user with another session left stays in.

The units of a power plan that was deleted are dropped without a revert: there
is nothing left to restore. A plan created later gets its units the next time
the engine reconciles (at service start, at sign-in, or when the profile
changes), and sooner when the plans key changes, at a wake, or on "Apply
again": a plan made in Control Panel or with powercfg gets the tweaks without
waiting for a restart. Units that an older version stored for a power action without a plan
are reverted once, into whichever plan is active then, and replaced by units
per plan.

A plan copied from a tweaked plan outside SysPilot holds the tweaked value, so
reading it would record the tweak as its original. When a plan gets its first
unit for an action already at the value the action writes, and other plans had
units of it before that pass, the unit is marked `original-unknown`. Reverting
it writes nothing: the unit is dropped and the history says that the plan keeps
the value it holds (decision 28). A plan that is the first to get a unit, or
gets it in the same pass as the others, is read as it is. The field is saved
only when set, and a file without it loads as before; an older service ignores
it and reverts the tweaked value.

## Triggers

Each action is re-evaluated on its triggers:

| Trigger    | Fires                                                       |
| ---------- | ----------------------------------------------------------- |
| `boot`     | When the service starts.                                    |
| `logon`    | When a user signs in (per-user actions for that user).      |
| `resume`   | When the machine wakes up.                                  |
| `change`   | When the watched location changes.                          |
| `interval` | Every N seconds.                                            |

An action without explicit triggers gets the defaults for its kind:

| Action                                   | Default triggers    |
| ---------------------------------------- | ------------------- |
| Machine-wide registry, service, power    | `boot`, `change`    |
| Per-user registry                        | `logon`, `change`   |
| Command run as LocalSystem               | `boot`              |
| Command run as the user                  | `logon`             |

`resume` and `interval` are opt-in. `interval` is the only trigger that makes
the service wake on a timer.

A restart loses the deadlines, so a start and a sign-in give each unit with an
`interval` trigger and no deadline its first one, an interval from then. They
don't evaluate it: a start evaluates the units with a `boot` or `change`
trigger and a sign-in those with `logon` or `change`, and a unit with an
`interval` alone is run when that deadline comes. A unit of a user who is
signed out gets its deadline at their sign-in.

### Watching without polling

Everything that can drift lives in the registry, so one mechanism covers all
three declarative kinds:

- a registry value: its key;
- a service start type: `SYSTEM\CurrentControlSet\Services\<name>`;
- a power setting: the power schemes subtree.

If the key does not exist yet, the nearest existing ancestor is watched and the
watch moves down once the key appears.

A watch reports only what changes after it is armed, and the loop arms it after
the read or write it guards: after a unit's first apply, and when a watch moves
down to a key that was just created. Right after it arms a watch it didn't have,
the loop evaluates the units under it once more, as if it had fired (decision
53). A value another program wrote in the gap is restored and counted as drift;
a value that still matches costs one read. The restore's own notification finds
the value as wanted and writes nothing, so this ends after one pass and needs no
timer. A unit that is backing off is left to its back-off. The power keeper and
the time and language keeper get the same look at their own watches, once per
sync (and once per user for the language keys): a setting that drifted is put
back, a language job starts only for a user who has none running or waiting, and
a look that finds everything in place starts nothing. A user's language job
that worked is followed by the same look at that user once it ends, because
their keys are left to the job while it runs or waits (decision 55): a
setting another program changed meanwhile is put back, counted as drift, and a
writer that does it during every job ends in the hold.

A key under a user's hive is watched only while that user is signed in. An
open handle into a hive keeps Windows from unloading it when the user signs
out: the User Profile Service logs event 1530 and unloads it by force, or
leaves it loaded where a policy forbids that. The service control for a
session logging off queues an event with the session's ID. It arrives while
the session is still ending, so the session list may still name it and the
hive is still loaded: the loop reads neither. The enforcer takes the user of
that session as signed out, unless another session names the same user, and
the loop lists the watches again without their keys. That covers the time and
language keeper's language keys too, which the loop leaves out for a user the
enforcer counts as signed out. The watches open again at the user's next
sign-in.

Windows does not notify for a write that leaves the data unchanged, so the
engine restoring a value does not wake itself up again.

A key that changes more than 20 times a second is paused for five seconds and
then treated as changed once. A noisy key costs a bounded number of wake-ups.

## Drift and contested values

When a watched value differs from what an enabled unit wants, the engine
restores it and counts a drift. That is the normal case: an update or an app
flipped a setting once.

If the same unit is restored three times within a minute, something is
actively writing it. Restoring again would only start a loop, so the unit
becomes **contested**: the engine leaves the value alone, reports the state,
and retries once after a back-off that starts at one minute and doubles up to
an hour. After a successful retry the unit is on probation for a minute; drift
during probation goes straight back to contested with a longer back-off.

## Entries that set one value differently

Restoring is drift to the other writer, so two enabled entries that set the same
registry value, service start type or power setting to different data would
trade it. The service refuses to turn on the second one (a tweak, a custom action
or a profile), naming both (decision 61). A profile stored before that rule can
hold such a pair: the entry that was applied first keeps the value (entries that
applied nothing yet follow, tweaks in the order they were turned on, then custom
actions), and the other isn't enforced. It is Failed with the reason, applies
nothing and puts back what it applied, without writing its saved original over
the kept entry's value: the unit that follows it in the chain takes over that
original, and the kept units write their own data again if the value isn't
theirs. Which entry is kept doesn't decide whether an original is lost. Same data
on both is fine.

A service's `Start` or `DelayedAutostart` value and a service start type are one
setting that keeps its original in two shapes, and `ControlSet001` is read as
`CurrentControlSet` in the machine hive. A unit that isn't wanted (its entry is
refused, agrees with the kept one, or was turned off) and overlaps a kept one in
that way isn't reverted or handed over: it waits with its original, flagged as
held, and is put back once the kept entry is off. The history says it waits, as
information, not as a failure.

## Entries that require another

A catalog entry can name entries it does nothing without (`requires`). The
service keeps the two in step whoever asks: the app, the command line or a
profile.

- Turning an entry on is refused while one it requires is off. The refusal
  names every missing entry, through the whole chain.
- Turning an entry off is refused while one that is on requires it. The
  refusal names those.
- `SetTweaks` changes several entries as one, so an entry and its
  requirements are turned on, or off, together.
- A profile whose `enabled` list has an entry without its requirement is
  refused as a whole.

A requirement is met by an entry that is on in the profile, which SysPilot
keeps. A value that Windows happens to hold already doesn't count: nothing
would restore it.

For an entry with choices, that means on at its default choice, the one that
turns the feature on. Choosing another one is refused while an entry that is
on requires it.

A stored profile can still break the rule when a release gives an entry a
requirement it didn't have. The service turns nothing on by itself. It leaves
that entry unapplied and reports it as not applicable, with the entry it
waits for (`Inapplicable::RequirementOff`), until that one is turned on or
the waiting one is turned off.

## Entries with choices

An entry can offer several values (`[[tweak.choice]]`). The profile's
`choices` table holds the key of the one to keep; an enabled entry that isn't
in it keeps its default. For the enforcer an entry with a choice is an entry
with those values: when the choice changes, the value that was applied is put
back first and the new one is applied over the original, so leaving the entry
alone restores what was there before the first choice. The history has a
line for the value put back, and one for the new value unless the original
already was that value and nothing had to be written.

A stored choice that the catalog doesn't have, from a profile another version
saved, isn't replaced by the default. The entry is left unapplied and reported
as not applicable (`Inapplicable::ChoiceMissing`) until the user picks one.

## States

| State             | Meaning                                                                  |
| ----------------- | ------------------------------------------------------------------------ |
| Compliant         | The system matches.                                                      |
| Different         | The system does not match (and the entry is off, or about to be applied).|
| Contested         | Something keeps changing it; retry pending.                              |
| Not enforceable   | Windows refused the write. Nothing is forced.                            |
| Not applicable    | This Windows build does not have the setting.                            |
| Unknown           | Cannot be checked (a command without a check, or no user signed in).     |
| Failed            | An unexpected error; the message says which.                             |

An entry's state is the worst of its actions' states.

A read of the states looks at the registry, the services and the power
settings, but starts no program. The state of a command is what its last
evaluation left (decision 51): Contested while it backs off, else Failed or
Not enforceable if that was the result, else Compliant once it is applied and
Different before. Its check runs at the first apply and at its triggers, and
"Apply again" is one.

## What the engine will not do

- Take ownership of a registry key, change an ACL, or use backup/restore
  privileges to get past access denied. Refused means *not enforceable*.
- Write anything for an entry that is not enabled.
- Delete a key it did not create.
- Keep retrying at full speed. Every retry path has a back-off.

## Audit entries

A catalog entry marked `audit` is only ever detected, never applied. It reports
whether the system is in the documented good state (Secure Boot on, UAC on) and
cannot be enabled.
