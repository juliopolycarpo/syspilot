# Overhead budget

The service is always running. A tool that promises a faster, quieter machine
has to be nearly invisible itself, so its cost is budgeted and the budget is
treated as a requirement.

## Budget

| Measure                                   | Budget          |
| ----------------------------------------- | --------------- |
| Wake-ups while idle                       | one a day, to look for an update; none with updates off |
| Private memory while idle                 | at most 5 MB    |
| Release executable (`syspilot-svc.exe`)   | at most 1.5 MB  |
| Threads while idle                        | a handful       |
| Disk writes while idle                    | none            |

*Idle* means: no client connected, logging off, nothing contested, no
`interval` trigger in the profile, no saved process rule, and the saved state
read and saved. That is the state the service is in almost all the time.

## How the design meets it

- **No timers by default.** The event loop waits on one handle with an infinite
  timeout. A timeout exists only while something is due: a contested retry, a
  paused watch, an `interval` trigger, a look at tuned devices, sensor
  sampling for a connected client or the logger, or a retry of saved state
  that couldn't be read or written (30 seconds after the failure, then twice
  as long each time up to an hour, and none once it works; decision 49). The
  one exception is the look
  for a new version, once every 24 hours; with updates off the timeout is
  infinite again.
- **Updates in another process.** Looking for a release and installing it is
  the work of `syspilot-update.exe`, which runs for seconds a day. The service
  carries no network code and loads no network library.
- **Tuning in another process, and only around events.** Reading and setting
  a device's tuning values is the work of `syspilot-tune.exe`, which runs for
  a moment. The service loads no vendor library. It looks at the devices a few
  times in the three minutes after a start, a wake, a logon or a change of
  the settings, and then not again; with no tuning setting on and no app
  connected it never does. An open Tuning page has them looked at again as
  it reloads, at most every ten seconds; no other page does.
- **Notifications instead of polling.** Drift is detected by
  `RegNotifyChangeKeyValue`. The kernel wakes the service when a watched key
  changes and at no other time.
- **Process rules follow events.** With a rule saved, Windows tells the service
  when a process starts or stops, and each event can wake it. There is no
  timer: it wakes as often as the PC starts and stops programs, and not
  otherwise (measured below).
- **Sensors on demand, in another process.** The service never reads hardware
  itself. When a client subscribes to sensor values it starts a *sensor
  worker* (`syspilot-sensors.exe`, next to the service), asks it for a
  sample once a second and lets it exit when the last subscriber leaves. With
  the app closed, logging off and no fan curve turned on, no sensor is read
  and no worker exists. With logging on and nothing else reading, the
  service asks once per log interval (5 s by default, at most 30 s) instead of
  once a second, since the logger drops every sample before its row is due
  ([decision 71](../decisions.md#71-with-only-the-log-reading-the-service-samples-at-its-interval)).
  A hung driver or SMBus call can't stall the service, and the service
  carries no hardware code ([decision 16](../decisions.md#16-sensors-are-read-by-a-worker-process)).
  The first use of the Windows performance counters used to cost 6.7 MB of
  private memory and over a second as well; the worker reads them through the
  Performance Counter v2 API now and pays neither
  ([decision 58](../decisions.md#58-counters-are-read-through-the-performance-counter-v2-api-not-pdh)).
- **Bounded reaction to noise.** A key that changes constantly is paused; a
  value something else keeps rewriting becomes contested with an exponential
  back-off. Neither can turn into a busy loop.
- **Batched log writes.** The CSV logger buffers rows and flushes once a
  minute.
- **Few dependencies.** The service links `windows-sys` directly, and
  `serde`, `toml` and `postcard` through `proto` and `engine`. No async runtime, no COM, no WMI. It is built for size
  (`opt-level = "z"`, fat LTO, `panic = "abort"`, static CRT), and so are
  `proto` and `engine`, the two libraries that make up most of it, the
  TOML parser (`toml`, `toml_parser`, `winnow`)
  ([decision 26](../decisions.md#26-the-service-is-built-with-opt-level--z))
  and the serialization crates (`serde_core`, `serde`, `postcard`,
  `toml_writer`, `toml_datetime`)
  ([decision 99](../decisions.md#99-build-the-serialization-crates-for-size-in-release)).
  The built-in catalog is checked at build time and embedded as deflated
  `postcard`, decoded once at start
  ([decision 91](../decisions.md#91-the-built-in-catalog-is-checked-at-build-time-and-embedded-as-deflated-postcard)).

Adding a dependency to `crates/svc` requires an entry in
[decisions](../decisions.md) with its size impact.

## Measuring

With an instance running, no app open and logging off:

```powershell
cargo xtask measure-overhead --instance SysPilot-Test.dev --seconds 60
```

It reports private memory, threads, the processor time and context switches
the service used during the window, the executable's size, and whether a
sensor worker is running (there should be none). A handful of context
switches a minute is the process's own housekeeping; a wake-up per second
would show as sixty.

For a closer look, record a trace with Windows Performance Recorder (`wpr
-start GeneralProfile`), leave the machine idle for a few minutes, stop it,
and look at `syspilot-svc.exe` in Windows Performance Analyzer.

Executable size is checked in CI.

## Measurements

| Date       | Build                                        | Private memory | Threads | Executable |
| ---------- | -------------------------------------------- | -------------- | ------- | ---------- |
| 2026-11-23 | release, 58 tweaks loaded, no sensor providers | 1.6 MB       | 5       | 1.31 MB    |
| 2026-11-23 | release, with the Windows sensor providers   | 1.8 MB idle, 1.9 MB while sampling | 5 | 1.40 MB |
| 2026-11-23 | release, after a status request and a sensor listing, then 60 s idle | 1.5 MB; 0 ms of processor time, 4 context switches | 4 | 1.41 MB |
| 2026-11-25 | release 0.2.2 as published | not measured again | | 1.42 MB |
| 2026-11-25 | the same, with `proto` and `engine` built for size | not measured again | | 1.22 MB |
| 2026-11-25 | release, with tuning | not measured again | | 1.29 MB |
| 2026-11-29 | release, with power and Edge | not measured again | | 1.45 MiB (1,519,616 bytes) |
| 2026-11-29 | release, with time and language, `opt-level = "s"` | not measured again | | 1.57 MiB (1,643,520 bytes) |
| 2026-11-29 | the same, with `opt-level = "z"` | not measured again | | 1.46 MiB (1,528,832 bytes) |
| 2026-11-30 | release on `main` before the told lines were kept (#116) | not measured again | | 1.49 MiB (1,565,184 bytes) |
| 2026-11-30 | the same, with the told lines kept across restarts (decision 32) | not measured again | | 1.50 MiB (1,568,768 bytes) |
| 2026-11-30 | the same, with the limit of connections per account (decision 30) | not measured again | | 1.50 MiB (1,569,792 bytes) |
| 2026-11-30 | `main` at `b190db3`, as CI builds it | not measured again | | 1.49 MiB (1,561,088 bytes) |
| 2026-11-30 | `main` at `e975502`, CI's command on a developer machine | not measured again | | 1.49 MiB (1,563,648 bytes) |
| 2026-11-30 | the same, with a version resource (decision 37) | not measured again | | 1.49 MiB (1,564,672 bytes) |
| 2026-11-30 | `main` at `5f4e232`, as CI builds it | not measured again | | 1.49 MiB (1,560,576 bytes) |
| 2026-12-01 | `main` at `6987945`, as CI builds it | not measured again | | 1.50 MiB (1,571,328 bytes) |
| 2026-12-01 | the same, `cargo build --release -p syspilot-svc` | not measured again | | 1.50 MiB (1,575,424 bytes) |
| 2026-12-01 | the same, with the TOML parser built with `opt-level = "z"` | not measured again | | 1.43 MiB (1,500,672 bytes) |
| 2026-12-01 | the same, as CI builds it (#292) | not measured again | | 1.43 MiB (1,502,720 bytes) |
| 2026-12-03 | `main` at `e211e4e`, as CI builds it | not measured again | | 1.50 MiB (1,569,280 bytes) |
| 2026-12-03 | the same, `cargo build --release --workspace --locked` on a developer machine | 1.6 to 1.9 MB, 6 threads | 6 | 1.50 MiB (1,572,864 bytes) |
| 2026-12-03 | the same, with the built-in catalog deflated (decision 79), on a developer machine | 1.6 to 1.7 MB, 6 threads | 6 | 1.42 MiB (1,490,432 bytes) |
| 2026-12-03 | the same, as CI builds it | not measured again | | 1.42 MiB (1,486,848 bytes) |
| 2026-12-05 | with the built-in catalog as deflated `postcard` (decision 91), on a developer machine | not measured again | | 1.46 MiB (1,525,760 bytes) |
| 2026-12-05 | the same, with `MMAgent` wired (decision 92) | not measured again | | 1.48 MiB (1,552,384 bytes) |
| 2026-12-05 | the same with the review's fixes, as CI builds it | not measured again | | 1.49 MiB (1,560,064 bytes) |

What a kept process rule costs, measured on 2026-12-22 on a GitHub runner with
an installed test instance (`main` at `71a75e4`), 180 seconds each. Process
events are the starts and stops Windows reported in that time.

| State | Process events | Context switches | Processor time | Private memory |
| --- | --- | --- | --- | --- |
| no rule | 143 | 0 | 0 ms | 1.61 MB |
| a kept rule, its program not running | 37 | 24 | 16 ms | 1.67 MB |
| the same, its program running | 49 | 37 | 0 ms | 1.73 MB |
| the same, with a process started every half second | 740 | 375 | 0 ms | 1.67 MB |

The switches are split about evenly between the thread that receives the events
and the event loop. Processor time is counted in steps of about 16 ms, so 0
means less than one step.

The size depends on how it is built. The budget's measure is CI's:
`cargo build --release --workspace --locked`, checked in the step "Check the
service's size budget", which prints the byte count. `cargo build --release -p
syspilot-svc` gives a larger file for the same commit (1,570,304 bytes at
`b190db3`, where CI's is 1,561,088), and the first three rows of 2026-11-30
were measured that way. CI's command gives a slightly larger file on a
developer machine than in CI too (1,564,672 bytes against 1,561,088 for the
change that added the version resource). Compare a change with the same
command on the same machine before and after, and take the headroom from CI's
number.

Measured on a console run. The second row is after a status request, a sensor
listing and a session of the app: the service itself does not grow. The sensor
worker, which exists only while values are wanted, uses 8.5 to 8.8 MB; its
executable is 0.83 MB (867,328 bytes at `40cb4bb`) and has no size budget.

Measured again at `40cb4bb` with the app on its Sensors page against a console
run, over 60 seconds: the service used 0.05% of one processor and 1.8 MB of
private memory, the worker 0.4% and 8.7 MB. After the app closed, the worker
was gone within 30 seconds and the service's processor time stopped growing.

### The sensor worker's reader threads

The worker reads per-core registers on one thread per core, pinned once
(decision 84), so the sampling thread never moves between processors. Measured
on the Xeon E5-2680 v4 (14 cores, 28 threads) with the scratch bench's `hub`
mode (60 one-second samples, release build, driver 2.2.0, two runs each):

| | Before (`53d2a35`) | After |
| --- | --- | --- |
| Threads of the process once it samples | 4 | 18 (14 reader threads) |
| Private memory | 3.65 MB | 4.33 to 4.43 MB (+0.7 to 0.8 MB, about 54 KB a thread) |
| Sampling thread's CPU per sample, median | 3.2 to 3.6 ms | 2.6 to 3.1 ms |
| Wall time per sample, median | 5.8 ms | 4.0 to 4.1 ms |
| Process CPU over the run | 250 to 328 ms | 203 to 297 ms |

The bench probes the same providers as the worker, so the rows are what the
readers add. A machine has one reader per core its processor provider reads,
not per logical processor: 2 on a 4-thread machine with Hyper-Threading, 4 on 8
threads, 32 on 64. Each thread reserves 256 KiB of stack, which is address
space and not private memory.

The drive provider adds one more thread (decision 85) that reads temperature
and wear for all drives, so a slow drive delays the health values of the drives
read after it and never a sample; one that doesn't answer for 13.5 s blanks all
of them until it does. With both: 19 threads and
4.34 to 4.49 MB of private memory, the same memory within the run-to-run
spread. The stalls the threads remove, in the bench's `hub-trace` mode (60
samples a run): before, 3 of 60 samples took over 100 ms in one run (up to 641
ms, 638 ms of it in the storage provider) and none in another; after, none in
two runs, and the slowest sample took 24 ms and 69 ms. In `hub` mode the mean
wall time per sample fell from 14.8 and 21.6 ms to 3.7 and 4.2 ms, and the
slowest from 54 and 118 ms to 36 and 20 ms.

### The app

The app has no budget. These are release-build figures in demo mode at
`40cb4bb`, the median of five runs, kept to compare a later change against;
measure before and after on the same machine.

| Page | Window visible | Page's elements present | Private memory after 10 s | Processor at rest, of one core |
| --- | --- | --- | --- | --- |
| Home | 0.44 s | 1.0 s | 58 MB | 1.1% |
| Sensors | 0.41 s | 0.8 s | 60 MB | 2.6% |
| Tweaks | 0.46 s | 0.7 s | 50 MB | under 0.1% |

The first start after a build took 2.9 s to show its window and is left out.
The Sensors page redraws a row and a sparkline per sensor each second, which
is its cost at rest; its private memory rises by about 3 MB in the first
minute and then stays level over four minutes. The Advanced level adds 9 to
10 MB on that page. [Where the start-up time goes](#where-the-start-up-time-goes)
attributes the time before the window shows and before the page is complete.

Measured again at `11b2e09` (release, `--demo`, Simple level, five runs each,
medians, the same machine): the window visible at 407 ms on Home and 391 ms on
Sensors, the page's element at 766 ms and 731 ms. From 10 to 70 s, Home uses
1.2% of a core and 51.1 MB private at 10 s (52.6 MB at 70 s); Sensors 2.9% and
52.0 MB (55.8 MB at 70 s). A thousand page switches at the Advanced level go
from 53.4 MB, 821 handles, 47 GDI and 35 USER objects to 97.8 MB, 937 handles,
42 GDI and 42 USER objects, the plateau of
[Many page switches](#many-page-switches). Nothing regressed; the table above
records no level, and its memory sits 6 to 8 MB above both levels measured here.

The move to windows-reactor 0.101 (Windows App SDK runtime 2.6.4 instead of
2.4.0), release build, demo mode, Home, two rounds of six starts each, old
build and new alternating, the first start after a build left out:

| | 0.100 | 0.101 |
| --- | --- | --- |
| Window visible, median | 435 and 442 ms | 434 and 435 ms |
| Private memory 1.5 s after the window | 50.2 to 51.6 MB | 50.7 to 52.1 MB |
| `syspilot.exe` | 3,598,848 bytes | 3,807,744 bytes |
| `syspilot-companion.exe` | 652,288 bytes | 653,312 bytes |
| Runtime next to them (209 files) | 64.0 MB with both executables | 65.4 MB with both executables |

The start is unchanged and the memory is within 1 MB. The shipped files are the
same 209 names; 93 of them changed size, among them most of the larger
libraries. The setup now also leaves a `.windows-reactor-setup.lock` in the
folder, which `cargo xtask package` skips.

Over time, at `f2c43e5` (release, demo mode, Advanced level, one run each,
sampled every 10 s): ten minutes on Sensors kept private memory within 3 MB
of its first minute, and handles, threads and GDI and USER objects level or
falling. Visiting all 16 pages, one every 5 s for ten minutes, took private
memory from 52 MB to 80 MB in the first round and to 92 MB by the end, with
the rise slowing (86 and 92 MB back on Home after the first and second
rounds, 92 MB at the end, under 1 MB in the last two minutes) and no growth
in handles or GDI and USER objects. After a three-minute round, three
minutes on Home stayed at 86 MB. The pages' memory is kept after
a visit rather than lost: no structure of the app grows with time (the trends
hold one minute per sensor, the sparklines a fixed set of slots, the press
cache one entry per thing pressed), so what stays is the toolkit's and
WinUI's.

#### Many page switches

Measured again to tell a plateau from a leak, at `273b90a` (release,
`--demo --level advanced`, one run each, this machine). UI Automation moved
between the 16 pages in pane order, one every 0.25 s plus the call (about 0.27
s a switch), through each navigation item's selection pattern, found once at
the start so that the loop never searched the window:

| Switches | Private memory | Handles | GDI | USER |
| --- | --- | --- | --- | --- |
| 0 | 53.9 MB | 828 | 49 | 35 |
| 200 | 104.5 MB | 940 | 42 | 42 |
| 400 | 97.8 MB | 937 | 42 | 41 |
| 1,000 | 98.2 MB | 940 | 42 | 41 |
| 2,000 | 98.7 MB | 929 | 42 | 40 |
| 3,000 | 105.0 MB | 956 | 42 | 40 |
| 4,000 | 103.7 MB | 969 | 42 | 42 |

It is a plateau. The memory is there within the first 100 to 200 switches
(six to twelve rounds; 90.9 and 94 MB at 100 and 300 in a second run of
1,000 switches). From 400 to 2,400 switches it stays at 98 to 100 MB, and
from 2,600 to 4,000 at 103 to 107 MB: a creep of about 1.5 KB a switch, level
with what the driving itself adds (below), and nothing like the 10 to 20 KB a
switch a page's elements would cost if they stayed. Handles, GDI and USER
objects don't grow. The 13 pages without readings (Home, Sensors and Fans
left out) behave like all 16: 2,000 switches ended at 111.8 MB against 114.7
MB, both driven by the name lookup described below. A run left on Home for
as long (509 s) went from 51.9 to 53.4 MB.

How the app is driven changes the answer. Looking a navigation item up by
name for every switch walks the window's tree, which has the app create an
automation object for each element it passes; that adds about 6 KB a switch
without end. The same walk with no page change (selecting the item Home
already had, 1,000 times) took the app from 54.9 to 60.5 MB, and the first
run of 2,000 switches that did it climbed from 94 to 117 MB and looked like
a leak. Selecting an item through a pattern found once adds about 2 KB a
switch on a page that doesn't change (52.8 to 54.6 MB over 1,000). So a
measurement that repeats `FindAll` or a lookup by name measures UI
Automation, not the app, and `cargo xtask drive-app` does exactly that for
each call.

What holds the memory: `!address -summary` of the process fresh, and after 160
switches (10 rounds), taken with the debugger's non-invasive attach:

| Region | Fresh | After 160 switches |
| --- | --- | --- |
| Heap | 32.6 MB | 64.2 MB |
| Write-combined read-write (GPU-visible surfaces) | 17.4 MB | 33.0 MB |
| Images (loaded libraries) | 190.0 MB | 194.9 MB |
| Mapped files | 99.9 MB | 101.2 MB |

Private memory went from 52.1 to 90.3 MB in that run. The native heap and
the write-combined mappings double, the rest doesn't move. What is in the
heap wasn't listed. It is the toolkit's and WinUI's, which keep the
controls, templates and composition surfaces of a page after the visit, and
the app's own structures are bounded (see above). The size is set by
the 16 pages, not by the number of visits. Nothing in the app or in
windows-reactor grew with the switches in these runs.

#### Every page, five minutes

Measured at `169e972` (release, `--demo --level advanced`, one run per page
and state, this machine), to look for growth and for a page that costs more
than it should. Each page was started with `--page`, left for 300 s and
sampled every 5 s from the process's own counters (private bytes, working
set, `TotalProcessorTime`, handles, GDI and USER objects, threads). The
visible runs went four at a time, each window in a place of its own so none
was covered; the minimised ones eight at a time, the window minimised 4 s
after it showed. Processor time is of one core, the median of the four
minutes that start at 70, 130, 190 and 250 s.

| Page | Private memory at 5 s, 300 s | Visible | Minimised |
| --- | --- | --- | --- |
| Home | 52.4, 53.8 MB | 1.4% | 0% |
| Sensors | 61.7, 65.6 MB | 3.7% | 0% |
| Fans | 48.2, 47.8 MB | under 0.1% | 0% |
| Tuning | 56.1, 55.7 MB | 0% | 0% |
| Power | 71.6, 71.2 MB | 0% | 0% |
| Time and language | 63.4, 62.9 MB | 0% | 0% |
| Microsoft Edge | 66.3, 65.9 MB | 0% | 0% |
| Privacy | 67.7, 67.3 MB | 0% | 0% |
| Security | 66.0, 65.6 MB | 0% | 0% |
| Look and feel | 63.2, 62.8 MB | 0% | 0% |
| Reliability | 59.3, 58.9 MB | 0% | 0% |
| Custom actions | 59.1, 58.7 MB | under 0.1% | 0% |
| Performance | 56.3, 55.9 MB | 0% | 0% |
| Settings | 59.2, 59.0 MB | 0% | 0% |
| History | 50.5, 50.1 MB | 0% | 0% |
| System | 49.8, 49.3 MB | 0% | 0% |

"0%" is under 0.05%: the processor clock reads in steps of 15.6 ms, 0.026%
over a minute. The highest figure of a minimised page was 0.04% (Edge).

- Nothing grows. Private memory is level, or 0.3 to 0.5 MB lower at 300 s,
  on every page except the two that draw readings: Home rises 1.4 MB and
  Sensors 4 MB in the first minute or two, and both are level after that,
  which fits the trends' cap of 60 s. Minimised, Sensors doesn't rise at all
  (61.7 MB at 5 s and at 300 s): the readings go into the trends and nothing
  is drawn.
- Handles fall by 6 to 8 over the run, GDI objects don't move (47 to 56, by
  page) and USER objects stay within 2 of where they began. Threads go from
  27 to 29 down to 16 as the thread pool trims. No page leaks.
- Only Home and Sensors draw something every second. Every page is 0%
  minimised (decision 39).
- Sensors costs about 2.7 times what Home does, and Home more than ten
  times any other page; [Where the processor time at rest
  goes](#where-the-processor-time-at-rest-goes) explains what the cost is.
  It rises after the first minute: three serial runs of each at the Simple
  level, nothing else running, in two sessions on the same machine (the
  first at `05ca9ec`):

  | Of one core, median (range) | 10 s to 70 s | 70 s to 130 s |
  | --- | --- | --- |
  | Home, `169e972` | 1.2% (1.2 to 1.2) | 1.3% (1.3 to 1.4) |
  | Sensors, `169e972` | 2.8% (2.5 to 2.9) | 3.8% (3.7 to 4.1) |
  | Home, `05ca9ec` | 0.9% (0.9 to 1.1) | 1.3% (1.2 to 1.3) |
  | Sensors, `05ca9ec` | 2.2% (2.1 to 2.3) | 3.3% (2.9 to 3.4) |

  The charts keep 60 slots and draw only the ones that have a segment, so
  until the history is full they draw about half of them; that is the likely
  reason for the rise on Sensors, not a measured one. The two sessions
  differ by 15% to 25% on Sensors, whose drawing code is the same in both
  (the commits between them change a constant for a dot's size there), so
  a change smaller than that can't be read from one session against
  another: compare in one session, as [the app's
  figures](#the-app) already say. The four-at-a-time runs agree with the
  serial ones (1.4% and 3.7% at the Advanced level), so the layout of the
  parallel runs does not change the figure.
- Start-up, Simple level, 11 starts each of Home and Sensors, alternating,
  after one that is left out, timed from before the PowerShell call that
  starts the process (the call's own tens of milliseconds are in it) with
  the UI Automation method of
  [Where the start-up time goes](#where-the-start-up-time-goes): the window
  at 506 ms (483 to 532) on Home and 520 ms (483 to 557) on Sensors; the
  page's own text at 880 ms (850 to 923) and 965 ms (912 to 1,007); the
  "Total load" row of Sensors at 990 ms (943 to 1,031). The `05ca9ec`
  session gave 500 and 469 ms for the window and 899 and 887 ms for the
  text. The "This machine" rows of
  [the first screen](#the-first-screen-without-the-hardware-answers) are
  the closest earlier figures (451 to 467 ms for the window, about 800 ms
  for Home's tiles).

#### Where the processor time at rest goes

Measured at `42bc69c` (release, demo mode, 60 s starting 10 s after launch,
`TotalProcessorTime` delta, of one core). The baseline is the median of five
runs; each experiment is three runs of a temporary build, not committed, that
changed one thing:

| Sensors page, Simple level | Median (range) | What it tells |
| --- | --- | --- |
| Unchanged | 2.9% (2.7 to 3.1) | Advanced: 3.0% (2.5 to 3.1); Home: 1.2% (1.2 to 1.3) |
| Values and trends held constant | 0.2% (0.2 to 0.6) | The view is still built and compared every second, but nothing is set |
| Sparkline replaced by an empty grid | 1.3% (1.2 to 2.9) | The charts are about 1.5 points |
| Each sparkline as a component, skipped when its input is equal | 2.9% (2.3 to 3.1) | No change |

- Building the view in Rust takes 0.7 ms a second on Sensors (0.07% of a
  core) and 0.35 ms on Home, measured around `App::view`. The comparison
  against the previous view is the rest of the held-constant figure, about
  0.15%. Together they are under a tenth of the cost.
- The other nine tenths is the toolkit setting properties on XAML elements
  and WinUI laying out and drawing them. Holding the values constant makes
  Home 0.2% instead of 1.2% for the same reason.
- A debug build with `WINDOWS_REACTOR_TRACE=1` (13 sensors, steady state)
  logs about 30 property sets on a second where only the texts change, and
  about 210 commands (120 sets, 90 clears) on the next, when a chart moves
  one step. Charts move every second reading (`CHART_BUCKET`).
- Skipping the sparklines' comparison when nothing changed cut the time
  spent building views from 0.7 to 0.3 ms and left the processor time
  where it was, so the Rust side is not what to optimise. Only fewer
  property sets or fewer elements lower the figure, and the sparklines
  already change one slot and the strip's width per step.
- The 90 clears come from the one chart element that is idle each step: the
  element that goes idle drops its four coordinates and the one that wakes
  drops its opacity, and the toolkit clears a property that was set and is
  now absent. Giving every element the same properties each step took the
  clears to none and left the processor time where it was (2.6% against
  2.6% on Sensors, inside the range of the runs), so it was dropped too. The
  sets and the drawing are the cost, not the clears.
- Pages that show no readings stop asking for a redraw: Tweaks stays under
  0.1%.
- A minimised window used almost as much as a visible one: 2.0% on Sensors
  (1.9 to 2.1) and 0.8% on Home (0.6 to 0.9) at `b007bb5`. The toolkit
  reports a change of the window's size once, at start, and nothing on
  minimise or restore, so the app now listens to the window's own `WM_SIZE`
  ([decision 39](../decisions.md#39-a-minimised-window-gets-no-redraw-for-a-reading)).
  While the window is minimised a reading goes into the trends and asks for
  no redraw, and the restore draws the page at once:

  | Median of five runs, 60 s (range) | Before | After |
  | --- | --- | --- |
  | Sensors, visible | 2.8% (2.3 to 3.0) | 2.6% (2.5 to 2.8) |
  | Sensors, minimised | 2.0% (1.9 to 2.1) | 0% (0 to 0) |
  | Home, visible | 1.2% (0.9 to 1.3) | 1.1% (1.0 to 1.3) |
  | Home, minimised | 0.8% (0.6 to 0.9) | 0% (0 to 0.03) |

  The visible figures did not change beyond their ranges; they are there to
  show the watch costs nothing. The processor clock reads in steps of 15.6
  ms, so "0%" means under 0.03%. The window was minimised 4 s after it
  showed, then measured from 10 s to 70 s. A window minimised in its first
  second used no processor time at all in some runs, before the change too,
  so the runs that count are those after the page is up. A minimised window
  still has the service sampling for it, and the app keeps the trends.
- A locked or disconnected session showed nothing of the app, which kept
  drawing every reading at the visible cost. The same window now also asks
  for session notifications and treats a lock, a switch to another user or a
  disconnected remote session like a minimise
  ([decision 43](../decisions.md#43-a-locked-or-disconnected-session-gets-no-redraw-either)).
  Measured on a release build with `--demo --page sensors`, each run 10 s
  after the window showed, 60 s long, with the session event sent to the
  app's window from outside (`WM_WTSSESSION_CHANGE` with `WTS_SESSION_LOCK`,
  or `WTS_REMOTE_DISCONNECT`); the machine's own session was not locked:

  | Sensors, median of runs, 60 s (range) | Processor time |
  | --- | --- |
  | Visible (5 runs) | 2.9% (2.7 to 3.1) |
  | Session locked (5 runs) | 0.03% (0 to 0.08) |
  | Remote session disconnected (3 runs) | 0.03% (0.03 to 0.44) |

  The medians are within one clock step (15.6 ms, 0.026% over 60 s) of the
  minimised figure ("0%", under 0.03%, in the table above). One disconnected
  run, the first, used 0.44% (about 260 ms in the minute); the other two
  used 0.03%, and the five locked runs 0% to 0.08%. After the unlock or the connect the page draws at
  once and the next 20 s used 4.1% (3.9 to 8.2, eight runs): the catch-up
  draw and the chart's first seconds are in that window, so it is higher than
  the steady 2.9%. The real lock screen was not exercised, only the message
  Windows sends for it.

#### Where the start-up time goes

Measured at `35caa6e` (release, `--demo`, an AMD graphics driver). The
figures a change is compared against, taken from outside the process, are the
median of five runs (range) from just before `CreateProcess`:

| Page | Window visible | Page's elements present | Processor time, first 10 s |
| --- | --- | --- | --- |
| Home | 392 ms (327 to 420) | 702 ms (682 to 736) | 1,219 ms (1,031 to 1,250) |
| Sensors | 373 ms (346 to 396) | 697 ms (624 to 753) | 1,281 ms (1,188 to 1,391) |
| Tweaks | 379 ms (360 to 401) | 670 ms (635 to 707) | 1,141 ms (1,000 to 1,188) |

The window is the first visible top-level window of the process whose title
starts with "SysPilot"; the elements are a text of the page's own content
(not the navigation pane), looked for with UI Automation as
`cargo xtask drive-app` does; the processor time is `TotalProcessorTime` at 10
s with no UI Automation client attached. Each column was measured in its own
set of runs, so the probe can't change the others. All three are lower than
the table above (Home's elements took 1.0 s there, 0.70 s here): take them as
this build's baseline on this machine.

The phases come from a temporary build, not committed, with a timestamp
(`QueryPerformanceCounter`) at each step: in `main`, in a patched copy of
`windows-reactor` (start of the runtime, the application, the mount, the
native apply, each message and compose), and in the app (create, view, load).
The same build sampled the UI thread (suspend, read the instruction pointer,
resume) and listed the modules loaded. These are Home, median of five runs.
The trace costs a little at each step, so the window shows 9 ms later here
than in the table above:

| Phase | Starts | Takes | What runs |
| --- | --- | --- | --- |
| Process start to `main` | 0 | 39 ms (24 to 43) | Process creation (the `CreateProcess` call is inside it) and the loader; none of the app's code |
| `main` to `Application::Start` | 39 | 6 ms | Arguments, the backend, the Windows App SDK bootstrap (5 ms) |
| WinUI starts the application | 45 | 52 ms | COM activation of the WinUI runtime (`combase`, `RPCRT4`), then the application object |
| Until `OnLaunched` | 98 | 12 ms | WinUI |
| XAML control resources installed | 110 | 16 ms | The toolkit |
| App: `create`, first view, plan | 126 | 1.3 ms | All of the app's code before the window, including the 6 ms background load that ends at 132 ms |
| `Window::new` | 128 | 55 ms | The toolkit creating the window |
| The rest of the 203 first commands | 182 | 195 ms | Visuals, title bar, content; the thread is in `dcomp`, `dxgi`, `uxtheme`, `gdi32full`, `d3d11` and the card's driver |
| Activate | 377 | 25 ms | The window shows at 401 ms |
| `Loaded`, `Scheme`, `PaneOpen`, one compose | 401 | 17 ms | The view takes 0.5 ms; applying its 1,861 commands takes 15 ms |
| First layout and frame | 419 | 200 ms | `Microsoft.UI.Xaml`, `DWrite`, `d3d11`, the card's driver; ends with the last start-up message, `Resized`, at 620 ms |

The page's elements are present in UI Automation at about 0.70 s in the
untraced runs, a little after that last message. Sensors and Tweaks have the
same shape: the window shows at 387 and 421 ms in the traced build and the
last message comes at 599 and 597 ms.

- The app's own code is about 3 ms of the first 0.7 s: 1.3 ms before the
  window, the second view (0.5 ms) and the `Resized` view (0.2 ms, no native
  command). The 6 ms load runs on its own thread and ends long before
  anything can use it. Everything else is the toolkit and WinUI.
- The first 100 ms is COM activation and the bootstrap. Between 100 and 400 ms
  the UI thread is mostly in DirectComposition, the graphics device and the
  theme code (`uxtheme`), not in XAML. Past 400 ms it is in
  `Microsoft.UI.Xaml`, laying out and drawing.
- The processor time of the first 10 s is about 1.2 s, of which the app at
  rest accounts for 0.1 s (Home, 1.1% of a core). The rest falls in the first
  second. The sampler read the UI thread only, so it is not split by thread.
- A start after the files were copied (a new build or an update, with the
  scanner looking at each file) is slower in the same places, not in new
  ones. One run: `main` at 441 ms, `Application::Start` to the application
  took 440 ms instead of 52, the window showed at 1.82 s and the last
  message came at 2.2 s. It is left out of the tables, as the first start
  after a build was.

What was considered and dropped, with what it could have gained:

| Candidate | Why it was dropped |
| --- | --- |
| Load before the first view, so the first page has data | The load ends at 132 ms, but the app handles no message until the mount ends at 401 ms. A first view with data would save at most the second compose (17 ms), where the runs spread over 54 to 93 ms |
| Fewer renders for the start-up messages | None to save: `Loaded`, `Scheme` and `PaneOpen` arrive together and make one compose, and the later `Resized` one sends no native command |
| A first render that builds pages nobody sees | The view builds the current page only: 203 commands for the window and the Connecting page, 1,861 once the data arrives |
| A smaller load per page | It needs a load per page or a cache, for a load that takes 6 ms in demo mode |
| Loading the graphics libraries ahead on another thread | The time is spent in the system and the toolkit, not in the app's code, and the toolkit chooses what loads and when; a guess with no measurement behind it |

#### What applies to the real service

The 6 ms load is the demo's. The real backend asks eight things one after the
other over the pipe (`hello`, the profile, the history of 200 events, the
catalog, the states, the sensors, the system information and the status) and
shows no data until the last one answers. Timed with the app's client against
a console run of the service (a `SysPilot-Test` instance, six rounds, this
machine): the whole load took 1.26 s (1.22 to 1.54), of which the sensors'
list took 1.20 s (1.16 to 1.49), the status 41 ms, the states 14 ms and the
other five together under 5 ms. The sensors' list takes that long because
the service opens the hardware providers to answer it, and closes them again
when nobody is subscribed. The load starts at about 0.13 s and the window
shows at 0.4 s, so against a real service the page's data arrives about
1.4 s after the process starts, 1.0 s after the window. The demo can't show
that part. (That was with PDH: the list takes about 0.1 s since decision 58,
measured below.)

The app used to subscribe to the readings only after the first load ended.
By then the service had closed the providers, so the subscription opened them
a second time, and the first reading came another 1.2 s later. A load now
starts the listener with it when none is open or on its way, listener first,
so the subscription reaches the service while the list waits for the worker
and the two share its one start (decision 42). A reconnect after a lost
service does the same.

Measured with the app, not a client (release build, `syspilot --instance
SysPilot-Test.first --page sensors` against a console run of `syspilot-svc`
for that instance, 10 counted runs each after one that is left out, before
and after alternating). The window is the first visible top-level window; the
first reading is the first text on the Sensors page that is a value and not
the placeholder, looked for with UI Automation in a loop (each pass costs
tens of milliseconds, so the figure is that much late); both are counted from
just before `CreateProcess`. Workers are the distinct `syspilot-sensors.exe`
processes of that service seen at 20 ms intervals until 4 s after the first
reading:

| | Before | After |
| --- | --- | --- |
| Window visible | 394 ms (360 to 437) | 362 ms (314 to 424) |
| First reading | 2,607 ms (2,473 to 2,723) | 1,555 ms (1,503 to 1,701) |
| Sensor workers started per app start | 2 (all 12 runs) | 1 (all 12 runs) |

The window doesn't wait for any of this, so its two figures are the same
within their spread. The first reading now arrives with the load: the
sensors' list is 1.2 s of the 1.5 s (with PDH; the next section has what
replaced it).

#### The first screen without the hardware answers

The first load asks for the sensors, the system information and the status on
a second connection, beside the rest (decision 69), so the first screen
doesn't wait for the service's sensor worker. Same method as above: release
builds, `syspilot --instance SysPilot-Test.ttfv` against a console run of
`syspilot-svc` for that instance, 10 counted runs per build after one that is
left out, the two builds alternating and swapping who goes first, all times
counted from just before `CreateProcess` with UI Automation polled in a loop
(each figure is late by one pass). "Home" is the first Button named "Privacy"
(a category tile, which needs the catalog and the states); "sensors" is the
Button named "All sensors" of the "Right now" row, which needs the list.
Before is `main` at 78aadcb; after is this change. Both use the same service
build; the service of the second table has a sensor worker that sleeps 1.1 s
before it probes, which stands for a machine whose providers are slow (the
list then takes 1.2 to 1.3 s, as it did with PDH). Medians, with the range in
parentheses:

| Service | | Before | After |
| --- | --- | --- | --- |
| This machine (list 0.12 s, status 35 ms) | Window | 467 ms (431 to 524) | 451 ms (417 to 492) |
| | Home | 834 ms (769 to 887) | 798 ms (768 to 851) |
| | Sensors | 868 ms (805 to 920) | 830 ms (802 to 883) |
| Worker held 1.1 s | Window | 486 ms (464 to 523) | 465 ms (452 to 510) |
| | Home | 1,568 ms (1,505 to 1,609) | 798 ms (759 to 862) |
| | Sensors | 1,563 ms (1,525 to 1,625) | 1,489 ms (1,449 to 1,557) |

With the list at 0.12 s the first screen moves by 36 ms, inside the spread:
the load ends about 0.3 s after the process starts, and the app handles no
message before the toolkit's start-up is over (see "What applies to the real
service" above). With the worker held, Home shows 770 ms earlier, at the time
it shows when the service answers at once, and the sensors 75 ms earlier,
which fits the status and the system information no longer following the
others on one connection.

A first attempt kept the status and the system information in the first part.
It measured no gain (Home 1,554 ms against 1,550 ms with the worker held, 10
runs each): the service parks `Status` and `SystemInfo` while any probe is
under way, so they waited for the one the list started.

The first frame in light mode (`--demo --theme light`, 5 runs of 50 frames
taken with `PrintWindow` as fast as it returns, about 25 ms apart) showed no
frame with the dark scheme's state colour, so the dark palette the app starts
with is replaced before the first page is built. A single frame between two
captures would not show.

#### Start-up again at `7cb9dc6`, and what the processor does

A check that the figures above still hold, and a look at which module the
processor time of a start belongs to. Release build, this machine (an AMD
graphics driver), the method of
[Where the start-up time goes](#where-the-start-up-time-goes): the time from
just before `CreateProcess` to the first visible "SysPilot" window, and to a
Button named "Privacy" (a category tile) and one named "All sensors" (the
"Right now" row, which needs the sensors' list), found with UI Automation in
a loop. Home, 7 counted runs after one that is left out (the first start
after the build), medians with the range in parentheses. The service is a
console run of `syspilot-svc` for a `SysPilot-Test` instance, answering at
once as it does here (list about 0.1 s):

| | Window | "Privacy" | "All sensors" | Processor time, 0.5 s after the last mark |
| --- | --- | --- | --- | --- |
| `--demo` | 475 ms (443 to 575) | 769 ms (738 to 876) | 811 ms (783 to 920) | 1,047 ms (984 to 1,125) |
| Console service | 438 ms (423 to 492) | 732 ms (710 to 821) | 776 ms (748 to 861) | 1,016 ms (953 to 1,141) |
| First start, demo | 639 ms | 1,015 ms | 1,060 ms | 1,234 ms |
| First start, service | 638 ms | 932 ms | 970 ms | 938 ms |

- The figures are higher than the 373 to 392 ms window and 670 to 702 ms
  elements of `35caa6e`, and match the 451 to 467 ms and about 800 ms of the
  "This machine" rows of the previous section, measured in a later session,
  so the machine's state moves them by about 80 ms between sessions. The
  first start after a build is 150 to
  250 ms slower to the elements, as the note on files just copied above
  says; it is one run each, not a median.
- The hardware part does not show later against a service that answers at
  once: "All sensors" comes 44 ms after "Privacy" with the service and 42 ms
  with the demo, which is one pass of the probe. The loads of decision 69
  end before the app handles its first message, so the Home page is built
  once with everything in it. Against a slow worker the earlier table shows
  the cost.
- A capture with `PrintWindow` every 25 ms (3 runs, `--demo`) found the
  window blank (two colours on a grid of its pixels) from the first capture
  until the whole page showed at once, at 837, 929 and 1,039 ms, with no
  frame of the Connecting page in between. The first capture takes about
  200 ms by itself, so these are later than the UI Automation figures; the
  point is that no partial page is drawn, so the time to the first paint is
  the time to the full page, and the two columns above are the one figure.
- Where the processor goes: a 4 s run on `--demo` recorded with `wpr -start
  CPU`, the samples of the process summed by the module the instruction
  pointer was in (all threads; `xperf -a profile -detail`). The total is
  1.20 s, as in the table:

  | Module | Time | Share |
  | --- | --- | --- |
  | `ntoskrnl.exe` | 492 ms | 41% |
  | `ntdll.dll` | 140 ms | 12% |
  | `Microsoft.ui.xaml.dll` | 116 ms | 10% |
  | `D3DCompiler_47.dll` | 56 ms | 5% |
  | `atidxx64.dll` (the card's driver) | 35 ms | 3% |
  | `win32kbase.sys`, `dwmcorei.dll`, `win32kfull.sys` | 33, 31 and 28 ms | 8% |
  | `syspilot.exe` (the app, the standard library and every crate linked into it) | 9.8 ms | 0.8% |

  The rest is under 25 ms a module (`ucrtbase`, `d3d11`, `DWrite`, `d2d1`,
  `combase` and the like). The app's own code is under one percent of the
  processor time of a start, so no change to it can move a start-up figure by
  more than a few milliseconds, which agrees with the 3 ms the phases above
  found by timestamps. The kernel's share is the largest and is not split:
  decoding symbols for it from the symbol server did not finish in 20
  minutes, and the profile has no function names for it.
- No change was made. The candidates in this repository's code (a lookup
  before the window, the load, the first view) are in the milliseconds, and
  the blank wait before the page is the toolkit creating its window, device
  and first layout (the phases above), which the app can't reorder.

#### Why the sensors' list took 1.2 s, and what it takes now

Nearly all of it was one call. In a fresh process (the worker is one every
time), `cpu::probe` took 1,081 to 1,176 ms in five runs, and the whole of it
was the clock model, which opened a PDH query and its `% Processor
Performance` counter; the other seven provider modules together took under 50
ms, and the driver probe and the inventory about 1 ms each. The same probes
run again in the same process took about 26 ms, so it was the first use of the
Windows performance counters, the cost the worker was built to keep out of the
service (decision 16).

It was the first `PdhAddEnglishCounterW` in the process, not the clock's: any
counter added first pays it. `gpu::probe` and `thermal::probe` add counters
too, and the list needs what they find, so opening the clock's counter on a
thread of its own only moved the wait to the next probe (decision 46 has the
runs).

Where the time went, in a bare program (release build, fresh process each
time, nine runs, this machine):

| Step | Time |
| --- | --- |
| `PdhOpenQueryW` | 0.02 ms |
| First `PdhAddEnglishCounterW` | 1,043 ms (1,031 to 1,072) |
| Second counter | 3.4 ms |
| First and second `PdhCollectQueryData` | 2.0 ms and 0.7 ms |
| Clock and GPU counters on one shared query, against one query each | 1,066 ms against 1,068 ms |
| Reading the counter names from `HKEY_PERFORMANCE_TEXT`, nothing else | 290 ms (the localised names, `HKEY_PERFORMANCE_NLSTEXT`: 226 ms more) |

The cost is the system's counter name tables, which the first PDH call that
turns a name into a counter builds (`PdhLookupPerfIndexByNameW` pays it too).
It is one thread's CPU time, not a wait, so another thread, a shared query and
opening the query early change nothing, and no performance DLL loads for the
processor counters.

What read the same values without that call, on this machine:

| Candidate | Result |
| --- | --- |
| The same counter sets through the Performance Counter v2 API | Same data, same counter types. A first call of about 28 ms, then 0.08 ms to open a query, 0.1 ms to add a counter and 0.3 to 0.4 ms to read. Used (decision 58) |
| `CallNtPowerInformation(ProcessorInformation)` | `CurrentMhz` is the nominal clock: 2,401 MHz at idle and under load, where the counter gives about 2,890 MHz. A different value, so not used |
| Registry `~MHz` | The nominal clock as well |
| `NtQuerySystemInformation(SystemProcessorPerformanceInformation)` | Busy, idle and interrupt times, no frequency |
| D3DKMT for the GPU's load | Would change what the load means, and isn't needed once the counters read in a few milliseconds |

With the v2 API (`crates/hw/src/os/perf.rs`), against `origin/main` built the
same way and measured in the same session. The probes and the first clock
value are the median of 9 runs of a bare program that probes, builds the hub
and samples every 50 ms; the list and the first readings are the median of 7
runs against a console run of the service, one cold worker each, with the
app's order of requests (listener first, then the list):

| | PDH | v2 API |
| --- | --- | --- |
| `cpu::probe` | 1,136 ms (1,120 to 1,155) | 31 ms (30 to 31) |
| All probes | 1,167 ms (1,151 to 1,236) | 71 ms (67 to 74) |
| Worker's private memory after the probes | 7.9 MB | 1.8 MB |
| Worker's private memory after the second sample | 8.5 MB | 2.2 MB |
| First clock value, from the start of the probes (second sample) | 1,223 ms (1,206 to 1,292) | 127 ms (124 to 131) |
| Sensors' list, against the service | 1,207 ms (1,189 to 1,230) | 96 ms (89 to 205) |
| First clock value and first GPU load, against the service | 2,218 ms (2,194 to 2,245) | 1,104 ms (1,097 to 1,213) |

Both builds list the same 53 sensors (a hash of their keys, labels and
devices is equal), and the same sensors have a value after the first sample.
The clock needs two collections, so its first value comes at the second
sample, which the service takes a second after the first; that second is now
most of what is left. With the app closed and no fan curve on, none of this
runs. A worker started by an installed service instance (LocalSystem, session
0) reads the same clock and GPU load, and so does the bare program run as a
basic user.

Each later sample reads the counters again, and the GPU engine counter has an
instance for every process and engine: 566 on this machine. A first version of
the module made a string for each instance name, copied it into a snapshot and
built a map to match the instances to the last sample's, about 2,000
allocations per collection. It now keeps the names borrowed from the answer
until they are written into one string that the next collection writes over,
and matches an instance to the last sample's by looking at the entry after the
one found last, which is where it is unless instances came or went. A test
counts the allocations of 20 collections of 500 instances. Release build, this
machine, medians:

| | First version | Now |
| --- | --- | --- |
| Parsing and keeping a made-up answer of 500 instances (no system call), 2,000 collections | 710 µs, 2,010 allocations | 186 µs, 2 allocations |
| Visiting those 500 values | 88 µs, 1 allocation | 22 µs, none |
| One collection of the real GPU engine and memory counters (566 instances), 100 collections | 2.03 ms, 2,286 allocations | 1.25 ms, 4 allocations |
| Visiting their values | 161 µs, 1 allocation | 39 µs, none |

What is left of the collection is the system call that fills the answer. The
worker takes a sample about once a second with the app open, so the saving is
under a millisecond a second of one thread.
