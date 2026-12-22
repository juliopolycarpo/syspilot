# AGENTS.md

Instructions for coding agents working in this repository. Contributors will find the same rules,
at more length, in `CONTRIBUTING.md` and `docs/`.

SysPilot is a Windows-only Rust (edition 2024) workspace: a LocalSystem service that applies
settings from a sourced catalog, restores them when something changes them back, and reads hardware
sensors; a WinUI app shows state and sends requests.

## Commands

All six must pass before a merge; CI (`.github/workflows/ci.yml`) runs them with `--locked`, the
build as `--release`. CI also gates the fan-control tier, the script tests, the service's size
budget and the package test below.

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
$env:RUSTDOCFLAGS = '-D warnings'; cargo doc --workspace --no-deps --document-private-items
cargo nextest run --workspace
cargo test --doc --workspace          # nextest runs no doctests
cargo build --workspace
```

- One test: `cargo nextest run -p syspilot-engine <name-filter>`; one integration target:
  `cargo nextest run -p syspilot-proto --test builtin_catalog`.
- Feature tier (fan control and SPD paging), which the default build never compiles. Run all
  three CI checks after touching `hw`, `svc` or `sensors`:
  - `cargo clippy -p syspilot-hw -p syspilot-svc -p syspilot-sensors --all-targets --features syspilot-svc/fan-control,syspilot-sensors/fan-control,syspilot-hw/spd-paging -- -D warnings`
  - `$env:RUSTDOCFLAGS = '-D warnings'; cargo doc -p syspilot-hw -p syspilot-svc -p syspilot-sensors --no-deps --document-private-items --features syspilot-svc/fan-control,syspilot-sensors/fan-control,syspilot-hw/spd-paging`
  - `cargo nextest run -p syspilot-hw -p syspilot-sensors -p syspilot-svc --lib --bins --test driver --test worker --features syspilot-svc/fan-control,syspilot-sensors/fan-control,syspilot-hw/spd-paging`
- Lint one crate with an extra lint: add `--no-deps`. Without it cargo stops at a finding in a
  path dependency and never lints the crate you named.
- Script tests: `./scripts/test-assert.ps1`, `./scripts/test-leftovers.ps1`,
  `./scripts/test-checksum.ps1`, `./scripts/test-ci-consistency.ps1`,
  `./scripts/test-bounded-process.ps1`,
  `./scripts/test-app-diagnostics.ps1`, `./scripts/test-make-icon.ps1`,
  `./scripts/test-pawnio-modules.ps1`, `./scripts/test-release-package.ps1`,
  `./scripts/test-service-version.ps1`, `./scripts/test-package-output.ps1`,
  `./scripts/test-literal-path.ps1`, `./scripts/test-wix.ps1`,
  `./scripts/test-workflow-permissions.ps1` (CI runs these in
  pwsh and Windows PowerShell 5.1),
  `./scripts/test-window-finder.ps1` (needs a desktop).
- Installer: `cargo xtask fetch-modules`, `./scripts/package.ps1` (builds release unless
  `-SkipBuild` is passed). `./scripts/test-package.ps1` installs, updates and removes a
  `SysPilot-Test.msi` instance (elevated, needs a release build).
- Build output is in `target\x86_64-pc-windows-msvc\{debug,release}`: `.cargo/config.toml` sets
  the target and the static CRT. Do not set `RUSTFLAGS`; it replaces those flags.
- Search with `rg` (ripgrep), not `grep`: it is faster and skips `target/` and the rest of
  `.gitignore`.
- Crates under `crates/` are named `syspilot-<dir>` (the app's package is `syspilot-ui`, its
  binary `syspilot`); `xtask` is named `xtask` and excluded from `default-members`.

## Where to read

`docs/README.md` indexes everything. Start with:

| Question | File |
| --- | --- |
| Processes, crates, request flow | `docs/architecture/overview.md` |
| Apply, watch, revert, contested | `docs/architecture/enforcement.md` |
| Messages, framing, sensor section | `docs/protocol.md` |
| Who may do what | `docs/security-model.md` |
| Why a choice was made (numbered) | `docs/decisions.md` |
| Writing a catalog entry | `docs/tweak-catalog.md` |
| App wording | `docs/ui-glossary.md` |
| Screenshot review of the app | `docs/ui-review.md` |
| Build, test and release rules | `CONTRIBUTING.md` |

## Architecture

Seven executables, split by privilege. The service and console client share the command parser in `ctl`.

| Executable (crate) | Runs as | Role |
| --- | --- | --- |
| `syspilot-svc` (`svc`) | LocalSystem, always | Applies and restores settings; also the command line, whose client commands a release build hands to `syspilot-ctl` |
| `syspilot-ctl` (`ctl`) | caller of the release command line | Sends client requests and prints responses |
| `syspilot-sensors` (`sensors`) | child of the service, while values are wanted | Reads hardware; follows fan curves with `fan-control` |
| `syspilot-update` (`update`) | child of the service, one job | Finds a release, verifies its signature, starts Windows Installer |
| `syspilot-tune` (`tune`) | child of the service, one job | Reads and sets tuning values through the vendor's driver |
| `syspilot` (`ui`) | signed-in user | WinUI 3 app (windows-reactor); links no privileged code |
| `syspilot-companion` (`companion`) | started by the app | Direct2D window that follows an update and reopens the app |

Libraries: `proto` (contract, pipe client and the Win32 helpers both sides share), `engine`
(enforcement state machine and Win32 backends, depends on `proto`), `pawnio` (driver interface),
`hw` (sensor providers, sampling hub, tuning backends; depends on `proto`, `pawnio`), `text`
(what the app and the companion say in each language, and which language; depends on `proto`
for the reasons it words; the app and `ctl` take the catalog's descriptions from it, and a release service never links it), `resource` (the version resource: every executable's `build.rs` calls
`syspilot_resource::embed`, its `tests/version_resource.rs` reads it back; a build and dev
dependency, never linked).

- Clients talk to the service over a named pipe. The service decides rights from the caller's
  token: anyone signed in reads status, catalog, states, sensors and system info (and refreshes
  tuning and memory management); only an elevated administrator changes anything or reads the
  profile or history.
  Sensor values go through a read-only shared-memory section, not the pipe.
- The service is one event loop (`crates/svc/src/host.rs`) that owns all state. Pipe threads,
  registry watches and service controls only queue events. Idle means an infinite wait (except
  the daily update check; infinite when updates are off): a timeout exists only while something
  is due (a contested retry, a paused watch, an `interval` trigger, a tuning look, a sensor
  worker's probe limit, a clock sync tried again, a retry of saved state that couldn't be read
  or written, sensor sampling, an update being installed).
  Do not add other timers or polling.
- `crates/svc/src/core.rs` holds the decisions with no Win32, as `handle(request, elevated) ->
  (response, effects)`, and is tested against fakes. `host.rs` is the Win32 shell around it.
  Put logic in `core.rs` (or the per-feature state machines `updates.rs`, `tuning.rs`,
  `power.rs`, `fans.rs`) and keep `host.rs` thin.
- `engine` reaches the system through the traits in `crates/engine/src/os.rs`: `win/` implements
  them, `fake.rs` fakes them (`FakeOs`, `FakeRegistry`, ...).
- In `ui`, views see a `Backend` (`crates/ui/src/backend.rs`), never the pipe. `ServiceBackend`
  is the service; `DemoBackend` (`demo.rs`) is the scripted fixture behind `--demo` and the
  app's tests. `model.rs` is plain data and pure functions; wording and state mapping are tested
  there without a window.
- The catalog (`catalog/tweaks/*.toml`, one file per category) is compiled into the service
  (`crates/svc/src/catalog.rs`) without its texts, and with them into `text`
  (`crates/text/src/catalog.rs`) for the app and `ctl` (decision 100). Data on disk is
  `%ProgramData%\<instance>\` (`profile.toml`, `state\`), replaced atomically.
- Every name (service, pipe, section, data directory) derives from an instance. The product is
  `SysPilot`; tests and development use names that start with `SysPilot-Test`.

## Rules the build or review enforces

- Windows only: no `cfg(windows)` gates, no portability layers.
- Protocol: postcard encodes an enum variant by index, so enums only grow at the end. Any change
  to a message's shape (fields or variants) bumps `PROTOCOL_VERSION`. TOML keys are kebab-case.
- Lints are denied in the workspace `Cargo.toml`: `unwrap` outside tests, `dbg!`, `todo!`,
  `mem::forget`, trivial casts, more than one unsafe operation per block, an `unsafe` block
  without a `// SAFETY:` comment.
- Suppress a lint with `#[expect(lint, reason = "...")]`. `#[allow]` is denied.
- Doc links must resolve and point at public items.
- Every new function gets a test; every bug fix gets a regression test that fails without the fix.
- External I/O goes behind a trait with a named fake (`FakeRegistry`, `FakeHardware`,
  `FakeTuner`), not a stub written inside the test.
- Errors and assertion messages have the shape
  `(install location): expected the executable under Program Files | received: C:\Users\...`.
- Text a user reads is plain language in US English, sentence case, with contractions ("can't"),
  using the words of `docs/ui-glossary.md`. Registry paths and GUIDs belong in the Advanced level
  and in `detail` fields.
- UI pages take colours, typography and spacing from `crates/ui/src/widgets.rs` (high contrast
  defers to the system colours through `Palette`), never hardcoded values;
  `./scripts/drive-app.ps1 -ProcessId <pid> -Unnamed` must print nothing on touched pages.
- `syspilot-svc.exe` has a budget (`docs/architecture/overhead.md`): 1.5 MB (CI checks it), 5 MB
  private memory, at most one wake-up a day while idle (none with updates off). A new dependency
  in `crates/svc` needs an entry in `docs/decisions.md` with its size.
- Every catalog entry cites the Microsoft page that documents the exact value it writes;
  `builtin_catalog` checks sources, US English, sentence case, and forbids `Enable`/`Disable`
  title verbs and marketing words. Settings without a Microsoft page go to
  `docs/custom-recipes.md`, whose `toml` blocks are validated by the `custom_recipes` test.
- The default build writes no raw hardware registers (tuning goes through the vendor's driver in
  `syspilot-tune`, decision 21). Fan register writes exist only behind `fan-control`, which no
  release has; the one SMBus write is behind `hw`'s `spd-paging`.
- A non-obvious design choice gets a numbered entry in `docs/decisions.md`.

## Tests that touch the system

`crates/engine/tests/os.rs` and `crates/svc/src/watch.rs` write scratch registry values;
`crates/svc/src/host.rs` creates a `Global\` sensor section and `crates/svc/tests/service.rs`
installs a real service. Those last two need an elevated terminal, and so do a few tests of the
pipe, the process watch, the sensor section (`crates/proto/src/win.rs`) and, with `fan-control`,
the boot identity (`crates/hw/src/fan/boot.rs`). They fail with a message that
says so without one (`crates/engine/tests/os.rs` skips its HKLM write and the write half of its
power setting test when not elevated, and prints `skipped: ...`; nextest shows that line only
with `--no-capture`. CI is elevated, so all of them run there).

- Registry writes go only under `HKLM\Software\SysPilot-Test` and `HKCU\Software\SysPilot-Test`.
- Service, pipe and directory names come from an instance named `SysPilot-Test*`, never the
  product instance.
- Never apply a catalog tweak to the machine running the tests: enforce custom actions that
  point at scratch keys.
- A test removes what it created, also when it fails (a guard with `Drop`). nextest fails a
  test that leaves a process behind and kills one after two minutes; a killed test runs no
  `Drop`, so look for a leftover `SysPilot-Test` service or key.

## Running it by hand

```powershell
cargo run -p syspilot-ui -- --demo                                  # made-up data, no service, no elevation
cargo run -p syspilot-svc -- --instance SysPilot-Test.dev run       # elevated; console run of the service
cargo run -p syspilot-svc -- --instance SysPilot-Test.dev status    # second terminal
cargo run -p syspilot-ui -- --instance SysPilot-Test.dev --page power --level advanced
```

- App options: `--instance <name>`, `--demo [scenario]`, `--page`, `--level simple|advanced`,
  `--theme light|dark`, `--language <tag>`. Scenarios are in `Scenario::parse`
  (`crates/ui/src/demo.rs`), pages in `Page::ALL` (`crates/ui/src/app.rs`).
- The app has no console and drops all arguments on any parse error, falling back to plain
  options. A capitalised value (`--demo --page Home`) therefore starts the real offline app: if a
  capture shows "service is not running" instead of demo data, check the argument case.
- `status`, `list`, `show`, `history`, `sensors` and `info` only read. `enable`, `disable`,
  `reapply` and `apply <file>` write real settings even on a test instance, because the catalog is
  the same.
- A running console instance locks `syspilot-svc.exe`: stop it before building or testing
  `svc`. Afterwards run `uninstall` for that instance to remove its data.
- A console run does not prove tuning. Vendor driver libraries behave differently in session 0,
  so test tuning with an installed test instance (`--instance SysPilot-Test.x install`,
  `apply <file>`, `status`, `uninstall`). `cargo run -p syspilot-hw --example tuning` reads the
  card and writes nothing.
- Test instances report updates as unavailable, so the in-app update path cannot be reached
  locally. Drive the companion directly:
  `syspilot-companion --instance SysPilot-Test.x --from <other version> --app <syspilot.exe>`.
- Screenshots: `./scripts/capture-pages.ps1` (demo mode, output in `target/ui-shots`),
  `./scripts/drive-app.ps1` to click by accessible name or check `-Unnamed`,
  `./scripts/capture-window.ps1` for one window. Pass lowercase values to `-Pages`, `-Levels`,
  `-Themes` and `-Scenario` (they are forwarded to `syspilot`).

## Traps

- `installer/syspilot.wxs`: `--` inside an XML comment makes `wix build` exit 104 with no
  readable message. Check an edit with `./scripts/package.ps1 -SkipBuild -Instance SysPilot-Test.x`.
- Windows Installer logs (`target\package-test\*.log`, UTF-16LE) hold a custom action's command
  line and duration, never what the program printed.
- `windows-reactor` is exact-pinned in `crates/ui/Cargo.toml` (preview API). Only a `Border`
  takes key events in 0.101 (`KeyAccelerator` is on `Button` and `Grid` and has no Escape), so
  a text box goes in `widgets::with_keys` and `keys.rs` decides what Enter and Escape do
  (decision 62). Its `ContentDialog` opens on Cancel for the dialogs that delete
  (`Dialog::default_button`, #106). A canvas has only positional children, so keep the order of
  what a chart draws. Re-check after bumping the crate.
- `#[implement]` from the `windows` crate needs `windows-core` as a direct dependency, and its
  object's state must be `Send + Sync`: `crates/companion/src/access.rs` shares state that is
  only touched on the window's thread, with the `unsafe impl` and its reason written out.
- `windows-sys` 0.101 types a `BOOLEAN` as `u8`, where 0.61 had `bool`: read one with `!= 0`
  and write `0` or `1`, as `engine/src/win/power.rs` does. `cargo tree -d` still lists
  `windows-sys` 0.61 and `windows-link` 0.2: `embed-resource`, a build dependency of every
  executable, brings them through `winreg`. Nothing links them. It also lists `syn` 2 and 3:
  `serde_derive` uses 3, `windows-implement` and `windows-interface` (the companion's
  `#[implement]`) use 2. Both are proc-macro inputs only, so neither reaches a binary.
- In a multi-command CI pwsh `run:` step, only the last native command's exit code counts. Use
  one command per step or check `$LASTEXITCODE`.
- A chart change in the app needs a capture after more than 60 s of samples; unit tests do not
  see drawing bugs.

## Commits, pull requests, releases

- Conventional Commits with a body that says why, one concern per commit, `git commit -s -S`
  (signed and signed off on the DCO).
- A squash merge takes the PR title as the commit subject on `main`, and that subject becomes a
  line of `CHANGELOG.md`. CI rejects a title that is not `type[(scope)]: subject` with a type
  from `cliff.toml`. Title a revert `revert: ...`.
- A bug or improvement outside the change gets its own issue and its own change.
- Releases follow `CONTRIBUTING.md`: a one-commit `chore: release X.Y.Z` PR that regenerates
  the changelog with git-cliff, a signed `vX.Y.Z` tag, then `./scripts/sign-release.ps1 -Tag
  vX.Y.Z -Publish`.
- Licences differ per crate: GPL-3.0-or-later for the executables and `hw`; MIT or Apache-2.0
  for `proto`, `engine`, `pawnio`, `resource`, `text` and `xtask`.
