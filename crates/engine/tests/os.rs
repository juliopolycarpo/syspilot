//! Integration tests (kind: os): the Win32 backends against the real
//! system.
//!
//! Registry tests write only under `Software\SysPilot-Test` in the current
//! user's hive and under `HKLM\SOFTWARE\SysPilot-Test`, and remove what they
//! create. Service and power tests never change a setting: services are only
//! queried, the power test writes back the value it has just read, and the
//! power plan tests change only a scratch plan they create, never activate
//! and delete.

mod pings;

use std::cell::RefCell;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use syspilot_engine::enforcer::{Enforcer, EnforcerConfig, Entry, TriggerEvent};
use syspilot_engine::ops::{self, Detection, Snapshot, Target};
use syspilot_engine::os::{
    Hive, Launcher, OsErrorKind, PowerOptions, PowerValues, RegValue, Registry, ServiceStart,
    Services, Sessions,
};
use syspilot_engine::store::MemoryStateStore;
use syspilot_engine::win::{
    WinLauncher, WinPowerOptions, WinRegistry, WinServices, WinSessions, os, process_user_sid,
};
use syspilot_proto::action::{
    Action, CommandLine, PowerAction, RegData, RegistryAction, RunAs, Scope,
};
use syspilot_proto::message::{ActionState, HistoryKind};

const SCRATCH_ROOT: &str = r"Software\SysPilot-Test";
/// Processor performance subgroup and "minimum processor state": present
/// in every power plan.
const PROCESSOR_SUBGROUP: &str = "54533251-82be-4824-96c1-47b60b740d00";
const MINIMUM_PROCESSOR_STATE: &str = "893dee8e-2bef-41e0-89c6-b55d0929964c";

fn current_user() -> Hive {
    Hive::User(process_user_sid().expect("this process has a user SID"))
}

/// A scratch key unique to one test, removed (with everything below it)
/// when dropped, together with the scratch root if that is then empty.
struct ScratchKey {
    hive: Hive,
    key: String,
    /// The (key, value name) pairs written through [`ScratchKey::write`].
    written: RefCell<Vec<(String, String)>>,
}

impl ScratchKey {
    fn new(hive: Hive, tag: &str) -> Self {
        let key = format!(r"{SCRATCH_ROOT}\engine-{tag}-{}", std::process::id());
        let scratch = Self { hive, key, written: RefCell::default() };
        scratch.remove();
        scratch
    }

    fn child(&self, name: &str) -> String {
        format!(r"{}\{name}", self.key)
    }

    /// Writes a value and remembers it, so that [`ScratchKey::remove`] deletes
    /// it whatever its name. A key that still holds a value is not empty, so
    /// the key stays: a name missing from a fixed list left one key behind
    /// per run.
    fn write(&self, key: &str, name: &str, value: &RegValue) {
        self.written.borrow_mut().push((key.to_owned(), name.to_owned()));
        WinRegistry.write(&self.hive, key, name, value).unwrap_or_else(|error| {
            panic!("(scratch write of {name:?} under {key}): expected success | received: {error}")
        });
    }

    /// Deletes the values written through [`ScratchKey::write`], the known
    /// values other writers (the enforcer, `reg.exe`) leave, and the keys the
    /// tests create. Kept explicit (no recursive delete) so a bug here cannot
    /// remove anything else.
    fn remove(&self) {
        let registry = WinRegistry;
        let written = self.written.borrow();
        for (key, name) in written.iter() {
            let _ = registry.delete_value(&self.hive, key, name);
        }
        // Deepest first: a key goes only when it has nothing below it.
        let mut keys: Vec<&String> = written.iter().map(|(key, _)| key).collect();
        keys.sort_by_key(|key| std::cmp::Reverse(key.len()));
        for key in keys {
            let _ = registry.delete_key_if_empty(&self.hive, key);
        }
        for key in [self.child(r"a\b"), self.child("a"), self.key.clone()] {
            for name in ["Value", "Other", "dword", "qword", "sz", "expand", "multi", "binary", ""]
            {
                let _ = registry.delete_value(&self.hive, &key, name);
            }
            let _ = registry.delete_key_if_empty(&self.hive, &key);
        }
        let _ = registry.delete_key_if_empty(&self.hive, SCRATCH_ROOT);
    }
}

impl Drop for ScratchKey {
    fn drop(&mut self) {
        self.remove();
    }
}

#[test]
fn registry_values_of_every_type_round_trip() {
    let scratch = ScratchKey::new(current_user(), "types");
    let registry = WinRegistry;
    let values = [
        ("dword", RegData::Dword(0xDEAD_BEEF)),
        ("qword", RegData::Qword(u64::MAX - 1)),
        ("sz", RegData::Sz("plain text".into())),
        ("expand", RegData::ExpandSz(r"%SystemRoot%\x".into())),
        ("multi", RegData::MultiSz(vec!["first".into(), "second".into()])),
        ("binary", RegData::Binary(vec![0, 1, 2, 254, 255])),
        ("", RegData::Sz("the default value".into())),
        // Past the 256 bytes a read tries first, so that it has to grow.
        ("long sz", RegData::Sz("long ".repeat(60))),
        ("long multi", RegData::MultiSz(vec!["first".repeat(40), "second".repeat(40)])),
        ("long binary", RegData::Binary((0..=255).cycle().take(1024).collect())),
        ("binary of the first size", RegData::Binary(vec![7; 256])),
        ("binary one past it", RegData::Binary(vec![7; 257])),
    ];
    for (name, data) in &values {
        let value = RegValue::from_data(data).unwrap();
        scratch.write(&scratch.key, name, &value);
        let read_back = registry.read(&scratch.hive, &scratch.key, name).unwrap().unwrap();
        assert_eq!(read_back, value, "value {name:?}");
        assert!(read_back.matches(data), "value {name:?} reads back as {}", read_back.describe());
    }
}

/// The scratch key of the round-trip test held values whose names the guard
/// did not know, so every run left a key `engine-types-<pid>` behind.
#[test]
fn a_scratch_key_leaves_nothing_whatever_the_names_of_the_values_written() {
    let registry = WinRegistry;
    let (hive, key) = {
        let scratch = ScratchKey::new(current_user(), "leftover-names");
        scratch.write(&scratch.key, "a name no list has", &RegValue::from_dword(1));
        scratch.write(&scratch.child("deeper"), "another unlisted name", &RegValue::from_dword(2));
        assert!(
            registry.key_exists(&scratch.hive, &scratch.key).unwrap(),
            "(scratch key): expected it to exist while the test holds it"
        );
        (scratch.hive.clone(), scratch.key.clone())
    };
    assert!(
        !registry.key_exists(&hive, &key).unwrap(),
        "(scratch key {key} after its guard dropped): expected it removed | received: still there"
    );
}

#[test]
fn missing_values_and_keys_read_as_absent() {
    let scratch = ScratchKey::new(current_user(), "missing");
    let registry = WinRegistry;
    assert_eq!(registry.read(&scratch.hive, &scratch.key, "Value").unwrap(), None);
    assert!(!registry.key_exists(&scratch.hive, &scratch.key).unwrap());
    registry.delete_value(&scratch.hive, &scratch.key, "Value").unwrap();
    assert!(!registry.delete_key_if_empty(&scratch.hive, &scratch.key).unwrap());

    registry.write(&scratch.hive, &scratch.key, "Other", &RegValue::from_dword(1)).unwrap();
    assert_eq!(registry.read(&scratch.hive, &scratch.key, "Value").unwrap(), None);
    registry.delete_value(&scratch.hive, &scratch.key, "Value").unwrap();
}

#[test]
fn writing_creates_parents_and_only_empty_keys_are_deleted() {
    let scratch = ScratchKey::new(current_user(), "tree");
    let registry = WinRegistry;
    let leaf = scratch.child(r"a\b");
    registry.write(&scratch.hive, &leaf, "Value", &RegValue::from_dword(1)).unwrap();
    assert!(registry.key_exists(&scratch.hive, &scratch.child("a")).unwrap());

    assert!(!registry.delete_key_if_empty(&scratch.hive, &leaf).unwrap(), "it has a value");
    assert!(
        !registry.delete_key_if_empty(&scratch.hive, &scratch.child("a")).unwrap(),
        "it has a subkey"
    );
    registry.delete_value(&scratch.hive, &leaf, "Value").unwrap();
    assert!(registry.delete_key_if_empty(&scratch.hive, &leaf).unwrap());
    assert!(registry.delete_key_if_empty(&scratch.hive, &scratch.child("a")).unwrap());
    assert!(!registry.key_exists(&scratch.hive, &scratch.child("a")).unwrap());
}

#[test]
fn keys_directly_under_a_hive_root_are_never_deleted() {
    // The guard returns before touching the registry, so this is safe to
    // run against the real `SOFTWARE` key.
    assert!(!WinRegistry.delete_key_if_empty(&Hive::Machine, "SOFTWARE").unwrap());
    assert!(WinRegistry.key_exists(&Hive::Machine, "SOFTWARE").unwrap());
}

#[test]
fn machine_hive_is_writable_when_elevated() {
    let scratch = ScratchKey::new(Hive::Machine, "machine");
    let registry = WinRegistry;
    match registry.write(&scratch.hive, &scratch.key, "Value", &RegValue::from_dword(7)) {
        Ok(()) => {
            assert_eq!(
                registry.read(&scratch.hive, &scratch.key, "Value").unwrap(),
                Some(RegValue::from_dword(7))
            );
        }
        Err(error) if error.kind == OsErrorKind::AccessDenied => {
            eprintln!("skipped: writing HKLM needs an elevated process ({error})");
        }
        Err(error) => panic!("expected success or access denied | received: {error}"),
    }
}

#[test]
fn enforcer_applies_restores_and_reverts_on_the_real_registry() {
    let Hive::User(sid) = current_user() else { unreachable!("current_user returns a user hive") };
    let scratch = ScratchKey::new(Hive::User(sid.clone()), "enforcer");
    let registry = WinRegistry;
    let action = Action::Registry(RegistryAction {
        scope: Scope::User,
        key: scratch.child("a"),
        name: "Value".into(),
        data: RegData::Dword(1),
    });
    let entries = || {
        vec![Entry {
            id: "test.scratch".into(),
            triggers: vec![action.default_triggers()],
            actions: vec![action.clone()],
            audit: false,
            not_applicable: None,
        }]
    };
    let mut enforcer =
        Enforcer::new(os(), Box::new(MemoryStateStore::default()), EnforcerConfig::default());

    enforcer.configure(entries(), ["test.scratch".to_owned()]);
    enforcer.trigger(&TriggerEvent::Logon { sid });
    assert_eq!(
        registry.read(&scratch.hive, &scratch.child("a"), "Value").unwrap(),
        Some(RegValue::from_dword(1))
    );
    assert_eq!(enforcer.status()[0].state, ActionState::Compliant);

    // Another writer changes the value; the next evaluation restores it.
    registry.write(&scratch.hive, &scratch.child("a"), "Value", &RegValue::from_dword(9)).unwrap();
    assert_eq!(enforcer.status()[0].state, ActionState::Different);
    let watch = enforcer.watches().into_iter().next().expect("the scratch key is watched");
    assert_eq!(watch.key, scratch.child("a"));
    enforcer.trigger(&TriggerEvent::Change(watch));
    assert_eq!(
        registry.read(&scratch.hive, &scratch.child("a"), "Value").unwrap(),
        Some(RegValue::from_dword(1))
    );
    assert_eq!(enforcer.history(1)[0].kind, HistoryKind::Restored);

    // Disabling removes the value and every key that did not exist before.
    enforcer.configure(entries(), []);
    enforcer.reconcile();
    assert!(!registry.key_exists(&scratch.hive, &scratch.key).unwrap());
}

#[test]
fn service_start_types_are_read_without_changing_anything() {
    let services = WinServices;
    assert_eq!(services.start_type("EventLog").unwrap(), Some(ServiceStart::Automatic));
    assert_eq!(services.start_type("SysPilot-Test-NoSuchService").unwrap(), None);
    let error =
        services.set_start_type("SysPilot-Test-NoSuchService", ServiceStart::Disabled).unwrap_err();
    assert_eq!(error.kind, OsErrorKind::NotFound, "{error}");
}

#[test]
fn power_setting_is_read_and_rewritten_with_its_own_value() {
    let _turn = one_plan_test_at_a_time();
    let power = WinPowerOptions;
    let active = power.active_plan().unwrap();
    let unknown = "11111111-2222-3333-4444-555555555555";
    assert_eq!(power.read_value(&active, PROCESSOR_SUBGROUP, unknown).unwrap(), None);

    let values = power
        .read_value(&active, PROCESSOR_SUBGROUP, MINIMUM_PROCESSOR_STATE)
        .unwrap()
        .expect("every power plan has a minimum processor state");
    assert!(values.ac <= 100 && values.dc <= 100, "expected percentages | received: {values:?}");

    // Writing the current value exercises the write path, which also makes
    // the active plan take it, without changing the setting.
    match power.write_value(
        &active,
        PROCESSOR_SUBGROUP,
        MINIMUM_PROCESSOR_STATE,
        Some(values.ac),
        Some(values.dc),
    ) {
        Ok(()) => {
            let after = power.read_value(&active, PROCESSOR_SUBGROUP, MINIMUM_PROCESSOR_STATE);
            assert_eq!(after.unwrap(), Some(values));
        }
        Err(error) if error.kind == OsErrorKind::AccessDenied => {
            eprintln!("skipped: writing power settings needs an elevated process ({error})");
        }
        Err(error) => panic!("expected success or access denied | received: {error}"),
    }
}

/// Reading the active plan and listing the plans failed intermittently while
/// another test activated, copied or deleted a plan, so the tests that touch
/// plans take turns. This lock does that under `cargo test`, where they are
/// threads of one process; nextest runs each in a process of its own and
/// keeps them apart with the `power-plans` group in `.config/nextest.toml`,
/// which names each test that takes this lock: a new one goes there too.
static PLAN_TESTS: Mutex<()> = Mutex::new(());

fn one_plan_test_at_a_time() -> MutexGuard<'static, ()> {
    // A test that panicked has already reported itself; the next one still runs.
    PLAN_TESTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A scratch power plan, copied from the active one and deleted on drop.
/// It is never activated, so nothing the machine runs with changes.
struct ScratchPlan(String);

impl Drop for ScratchPlan {
    fn drop(&mut self) {
        let _ = WinPowerOptions.delete_plan(&self.0);
    }
}

/// A GUID no power plan or setting has: random version-4 text built from
/// the clock and the process ID.
fn unused_guid() -> String {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("(clock): expected a time after 1970");
    let nanos = since_epoch.as_nanos();
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        nanos as u32,
        (nanos >> 32) as u16,
        (nanos >> 48) as u16 & 0xfff,
        std::process::id() & 0xfff,
        (nanos >> 64) as u64 ^ 0x5953_5049_4c4f
    )
}

/// Reads only. Windows answers "file not found" for a setting a plan lacks
/// and for a plan that doesn't exist; the contract keeps the two apart.
#[test]
fn reading_a_setting_of_a_missing_plan_is_not_found_and_of_a_missing_setting_is_none() {
    let _turn = one_plan_test_at_a_time();
    let options = WinPowerOptions;
    let missing_plan = unused_guid();
    let error = options
        .read_value(&missing_plan, PROCESSOR_SUBGROUP, MINIMUM_PROCESSOR_STATE)
        .expect_err("(missing plan): expected an error | received: a read that succeeded");
    assert_eq!(
        error.kind,
        OsErrorKind::NotFound,
        "(missing plan {missing_plan}): expected NotFound | received: {error}"
    );

    let active = options.active_plan().unwrap();
    let missing_setting = unused_guid();
    let read = options.read_value(&active, PROCESSOR_SUBGROUP, &missing_setting);
    assert_eq!(
        read.as_ref().ok(),
        Some(&None),
        "(missing setting {missing_setting}): expected Ok(None) | received: {read:?}"
    );
}

#[test]
fn a_scratch_plan_is_created_renamed_written_and_deleted() {
    let _turn = one_plan_test_at_a_time();
    let options = WinPowerOptions;
    let active = options.active_plan().unwrap();
    let name = format!("SysPilot-Test plan {}", std::process::id());
    let plan = ScratchPlan(options.create_plan(&active, &name).unwrap());
    let listed = |guid: &str| options.plans().unwrap().into_iter().find(|p| p.guid == guid);
    assert_eq!(
        listed(&plan.0).map(|found| found.name),
        Some(name.clone()),
        "(created plan): expected it listed under its name"
    );
    assert_eq!(options.active_plan().unwrap(), active, "(active plan): expected it unchanged");

    let renamed = format!("{name} renamed");
    options.rename_plan(&plan.0, &renamed).unwrap();
    assert_eq!(listed(&plan.0).map(|found| found.name), Some(renamed));

    let original = options
        .read_value(&plan.0, PROCESSOR_SUBGROUP, MINIMUM_PROCESSOR_STATE)
        .unwrap()
        .expect("a copied plan has a minimum processor state");
    let changed = if original.dc == 50 { 40 } else { 50 };
    options
        .write_value(&plan.0, PROCESSOR_SUBGROUP, MINIMUM_PROCESSOR_STATE, None, Some(changed))
        .unwrap();
    let after = options.read_value(&plan.0, PROCESSOR_SUBGROUP, MINIMUM_PROCESSOR_STATE).unwrap();
    assert_eq!(
        after,
        Some(PowerValues { ac: original.ac, dc: changed }),
        "(scratch plan): expected the battery value changed and the plugged-in one kept"
    );

    options.delete_plan(&plan.0).unwrap();
    assert_eq!(listed(&plan.0), None, "(deleted plan): expected it gone from the list");
    let error = options.delete_plan(&active).unwrap_err();
    assert_ne!(error.kind, OsErrorKind::NotFound, "(active plan): expected a refusal | {error}");
}

#[test]
fn a_power_action_on_a_plan_target_changes_that_plan_and_not_the_active_one() {
    let _turn = one_plan_test_at_a_time();
    let (options, system) = (WinPowerOptions, os());
    let active = options.active_plan().unwrap();
    let name = format!("SysPilot-Test action plan {}", std::process::id());
    let plan = ScratchPlan(options.create_plan(&active, &name).unwrap());
    let read =
        |plan: &str| options.read_value(plan, PROCESSOR_SUBGROUP, MINIMUM_PROCESSOR_STATE).unwrap();
    let original = read(&plan.0).expect("a copied plan has a minimum processor state");
    let active_before = read(&active);

    // A battery value the scratch plan does not hold; AC is not managed.
    let desired = if original.dc == 50 { 40 } else { 50 };
    let action = Action::Power(PowerAction {
        subgroup: PROCESSOR_SUBGROUP.into(),
        setting: MINIMUM_PROCESSOR_STATE.into(),
        ac: None,
        dc: Some(desired),
    });
    let target = Target::Plan(plan.0.clone());

    let detection = ops::detect(&system, &action, &target).unwrap();
    assert!(matches!(detection, Detection::Different { .. }), "(scratch plan): {detection:?}");
    let snapshot = ops::capture(&system, &action, &target).unwrap();
    assert_eq!(snapshot, Snapshot::Power(original), "(scratch plan): expected its own values");
    ops::apply(&system, &action, &target).unwrap();
    assert_eq!(
        read(&plan.0),
        Some(PowerValues { ac: original.ac, dc: desired }),
        "(scratch plan): expected the battery value applied"
    );
    assert_eq!(read(&active), active_before, "(active plan): expected it untouched");

    ops::revert(&system, &action, &target, &snapshot).unwrap();
    assert_eq!(read(&plan.0), Some(original), "(scratch plan): expected the original back");
    assert_eq!(read(&active), active_before, "(active plan): expected it untouched");
}

#[test]
fn the_power_switches_are_read_without_changing_anything() {
    let options = WinPowerOptions;
    let first = (options.hibernation().unwrap(), options.fast_startup().unwrap());
    // A desktop has no lid and may have no battery; every PC answers.
    let _ = (options.hardware(), options.on_battery());
    let second = (options.hibernation().unwrap(), options.fast_startup().unwrap());
    assert_eq!(
        first, second,
        "(hibernation, fast startup): expected the second reading to match the first"
    );
}

fn system32(program: &str) -> String {
    format!(r"%SystemRoot%\System32\{program}")
}

/// The same path with `%SystemRoot%` filled in, for what the launcher
/// doesn't expand: arguments and programs the test starts itself.
fn expanded_system32(program: &str) -> String {
    let root = std::env::var("SystemRoot").expect("SystemRoot is set");
    system32(program).replace("%SystemRoot%", &root)
}

#[test]
fn launcher_returns_the_exit_code() {
    let command =
        CommandLine { program: system32("cmd.exe"), args: vec!["/c".into(), "exit 3".into()] };
    for run_as in [RunAs::System, RunAs::User] {
        let exit = WinLauncher.run(&command, run_as, Duration::from_secs(20)).unwrap();
        assert_eq!(exit, 3, "run as {run_as:?}");
    }
}

#[test]
fn launcher_passes_arguments_with_spaces_and_quotes_intact() {
    // `reg.exe` parses its command line with the C runtime rules the
    // launcher quotes for, and stores the argument where it can be read
    // back byte for byte.
    let scratch = ScratchKey::new(current_user(), "args");
    let tricky = r#"a "quoted" b\"#;
    let command = CommandLine {
        program: system32("reg.exe"),
        args: [
            "add",
            &format!(r"HKCU\{}", scratch.key),
            "/v",
            "Value",
            "/t",
            "REG_SZ",
            "/d",
            tricky,
            "/f",
        ]
        .map(String::from)
        .to_vec(),
    };
    let exit = WinLauncher.run(&command, RunAs::System, Duration::from_secs(20)).unwrap();
    assert_eq!(exit, 0, "reg.exe refused the command line");
    let stored = WinRegistry.read(&scratch.hive, &scratch.key, "Value").unwrap().unwrap();
    assert!(
        stored.matches(&RegData::Sz(tricky.into())),
        "expected the argument {tricky:?} to arrive intact | received: {}",
        stored.describe()
    );
}

#[test]
fn launcher_terminates_a_command_that_exceeds_its_timeout() {
    // The packet size marks this test's ping among any others: unique per
    // test run, and below the 65500 bytes ping accepts.
    let size = 10_000 + std::process::id() % 9_000;
    let marker = format!("-l {size} 127.0.0.1");
    let _cleanup = PingsEnded { marker: marker.clone() };
    let command = CommandLine {
        program: system32("ping.exe"),
        args: ["-n", "60", "-l", &size.to_string(), "127.0.0.1"].map(String::from).to_vec(),
    };
    let started = Instant::now();
    let error = WinLauncher.run(&command, RunAs::System, Duration::from_millis(300)).unwrap_err();
    assert_eq!(error.kind, OsErrorKind::Timeout, "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the launcher waited for the command instead of terminating it"
    );
    // The wait ends at the timeout whether or not the kill worked: only
    // the process list shows that it did.
    let alive = pings::still_running_after(&marker, PING_END_PATIENCE);
    assert_eq!(alive, 0, "(ping past its timeout): expected it ended | received: still running");
}

/// How long a test gives Windows to end a ping it expects to be gone, well
/// short of the 7 s the long pings run. The wait is on the ping's process
/// handle, so an ended ping costs none of it.
const PING_END_PATIENCE: Duration = Duration::from_secs(3);

#[test]
fn waiting_for_pings_that_do_not_exist_gives_zero() {
    // Above the sizes the other tests use, so no ping of theirs matches.
    let marker = format!("-l {} 127.0.0.1", 60_000 + std::process::id() % 5_000);
    assert_eq!(
        pings::still_running_after(&marker, PING_END_PATIENCE),
        0,
        "(marker no ping runs with): expected none"
    );
}

/// The helper itself: a running ping is counted, so that the `0` the launcher
/// tests expect can't be an answer it gives for every marker, and ending it
/// is what makes it exit.
#[test]
fn a_running_ping_is_counted_by_its_packet_size_until_it_is_ended() {
    // Below every size the other tests use.
    let size = 1_000 + std::process::id() % 9_000;
    let marker = format!("-l {size} 127.0.0.1");
    let _cleanup = PingsEnded { marker: marker.clone() };
    let mut ping = std::process::Command::new(expanded_system32("ping.exe"))
        .args(["-n", "60", "-l", &size.to_string(), "127.0.0.1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("ping.exe starts");

    let counted = pings::running_with(&marker).len();
    assert_eq!(counted, 1, "(pings with {marker:?}): expected the one this test started");
    let other = format!("-l {} 127.0.0.1", size + 1);
    assert_eq!(
        pings::running_with(&other).len(),
        0,
        "(pings with {other:?}): expected none, as the ping has another packet size"
    );
    let patience = Duration::from_millis(100);
    let waited = Instant::now();
    assert_eq!(
        pings::still_running_after(&marker, patience),
        1,
        "(ping that keeps running): expected it counted after the wait"
    );
    // That the wait waits, and doesn't return at once with the ping counted.
    // Not the whole patience: a timed wait is only as exact as the system
    // timer, whose tick is up to 15.6 ms, and CI measured 98.1 ms for a 100 ms
    // patience (#318). Half of it is far from a tick and far from a wait that
    // returned at once.
    let elapsed = waited.elapsed();
    assert!(
        elapsed >= patience / 2,
        "(wait for a running ping): expected at least half the patience, {:?} | received: {elapsed:?}",
        patience / 2
    );

    for running in pings::running_with(&marker) {
        running.end();
    }
    assert_eq!(
        pings::still_running_after(&marker, PING_END_PATIENCE),
        0,
        "(ping asked to end): expected it exited | received: still running"
    );
    let status = ping.wait().expect("the ping can be waited for");
    assert!(!status.success(), "(ended ping): expected a failure exit code | received: {status}");
}

/// Ends the `ping.exe` processes a test started with `marker`, also when
/// the test fails, so a long ping never outlives it.
struct PingsEnded {
    marker: String,
}

impl Drop for PingsEnded {
    fn drop(&mut self) {
        for ping in pings::running_with(&self.marker) {
            ping.end();
            // Gone for good before the test ends: a ping that lingers holds
            // the handles it inherited.
            ping.exited_within(PING_END_PATIENCE);
        }
    }
}

/// `cmd /c start /b ping ...` with `marker` as the packet size, a 7 s ping
/// no other process on the machine runs with that size. The command itself
/// exits 0 at once; the ping is what it leaves behind.
fn command_that_starts_a_long_ping(size: u32) -> (CommandLine, String) {
    let ping = expanded_system32("ping.exe");
    let marker = format!("-l {size} 127.0.0.1");
    let args = ["/c", "start", "", "/b", &ping, "-n", "8", "-l", &size.to_string(), "127.0.0.1"];
    let command = CommandLine {
        program: system32("cmd.exe"),
        args: args.iter().map(ToString::to_string).collect(),
    };
    (command, marker)
}

/// A command's job ends every process the command started when the command
/// returns, also when it finished in time (#153). The first half shows that
/// the same command leaves its ping running when no job is involved, so the
/// second half's empty result is the job's doing.
#[test]
fn launcher_ends_what_a_command_started_even_when_it_finished_in_time() {
    // Unique per test run, and below the 65500 bytes ping accepts.
    let base = 20_000 + std::process::id() % 40_000;

    let (command, control_marker) = command_that_starts_a_long_ping(base);
    let _control_cleanup = PingsEnded { marker: control_marker.clone() };
    // No inherited handles: the ping would hold the test's output pipes
    // open for its whole run.
    let status = std::process::Command::new(expanded_system32("cmd.exe"))
        .args(&command.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("cmd.exe starts");
    assert!(status.success(), "(control cmd without a job): expected exit 0 | received: {status}");
    let alive = pings::running_with(&control_marker).len();
    assert_eq!(alive, 1, "(control ping without a job): expected it to keep running");

    let (command, marker) = command_that_starts_a_long_ping(base + 1);
    let _cleanup = PingsEnded { marker: marker.clone() };
    let exit = WinLauncher.run(&command, RunAs::System, Duration::from_secs(20)).unwrap();
    assert_eq!(exit, 0, "(command that started a ping): expected the command to finish in time");
    // The job is closed as the launcher returns; give Windows a moment to
    // end the process, well short of the ping's 7 s.
    let alive = pings::still_running_after(&marker, PING_END_PATIENCE);
    assert_eq!(
        alive, 0,
        "(ping started by a command that exited 0): expected it ended with the command"
    );
}

#[test]
fn launcher_reports_a_missing_program() {
    let command =
        CommandLine { program: r"C:\SysPilot-Test\no-such-program.exe".into(), args: vec![] };
    let error = WinLauncher.run(&command, RunAs::System, Duration::from_secs(5)).unwrap_err();
    assert_eq!(error.kind, OsErrorKind::NotFound, "{error}");
}

#[test]
fn launcher_captures_stdout_up_to_the_byte_limit() {
    let command = CommandLine {
        program: r"%SystemRoot%\System32\cmd.exe".into(),
        args: vec!["/C".into(), "echo".into(), "hello-syspilot".into()],
    };
    let (exit, output) =
        WinLauncher.run_output(&command, RunAs::System, Duration::from_secs(10), 1024).unwrap();
    let text = String::from_utf8_lossy(&output);
    assert_eq!(exit, 0, "(echo exit): expected 0 | received: {exit}");
    assert_eq!(
        text.trim(),
        "hello-syspilot",
        "(captured stdout): expected echo text | received: {text:?}"
    );

    let (exit, capped) =
        WinLauncher.run_output(&command, RunAs::System, Duration::from_secs(10), 5).unwrap();
    assert_eq!(exit, 0, "(capped echo exit): expected 0 | received: {exit}");
    assert_eq!(capped, b"hello", "(capped stdout): expected first 5 bytes | received: {capped:?}");
}

/// A process the command leaves running inherits its stdout; the capture
/// must end with the command, not wait for that process.
#[test]
fn launcher_output_ends_with_the_command_not_its_leftover_processes() {
    let command = CommandLine {
        program: r"%SystemRoot%\System32\cmd.exe".into(),
        args: ["/C", "start", "/B", "ping", "-n", "30", "127.0.0.1", "&", "echo", "done"]
            .map(String::from)
            .to_vec(),
    };
    let started = Instant::now();
    let (exit, output) = WinLauncher
        .run_output(&command, RunAs::System, Duration::from_secs(60), 64 * 1024)
        .unwrap();
    let elapsed = started.elapsed();
    let text = String::from_utf8_lossy(&output);
    assert_eq!(exit, 0, "(cmd exit): expected 0 | received: {exit}");
    assert!(
        text.contains("done"),
        "(captured stdout): expected the echo before cmd ended | received: {text:?}"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "(capture with a leftover ping -n 30): expected it to end with cmd | received: {elapsed:?}"
    );
}

#[test]
fn at_least_the_current_user_is_logged_on() {
    let sids = WinSessions.interactive_user_sids();
    assert!(!sids.is_empty(), "expected at least one user SID | received: none");
    assert!(sids.iter().all(|sid| sid.starts_with("S-1-")), "{sids:?}");
}

#[test]
fn the_user_sids_are_those_of_the_listed_sessions() {
    let sessions = WinSessions.interactive_sessions();
    assert!(!sessions.is_empty(), "expected at least one session | received: none");
    let mut sids: Vec<String> = sessions.into_iter().map(|(_, sid)| sid).collect();
    sids.sort();
    sids.dedup();
    // A user who signs in or out between the two reads would differ; the
    // SIDs of this process's user are in both.
    let own = process_user_sid().expect("(test environment): expected this process's user SID");
    let listed = WinSessions.interactive_user_sids();
    assert_eq!(
        (sids.contains(&own), listed.contains(&own)),
        (true, true),
        "(sessions and user SIDs): expected this process's user in both | received: {sids:?} and {listed:?}"
    );
}
