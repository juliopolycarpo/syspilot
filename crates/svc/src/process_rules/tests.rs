use std::collections::BTreeMap;

use syspilot_engine::store::MemoryStateStore;
use syspilot_proto::process::{Eco, Priority};
use syspilot_proto::process_policy::Rule;

use super::*;

const APP: &str = r"C:\Apps\Example.exe";
const OTHER_APP: &str = r"C:\Other\Example.exe";
const FIRST: ProcessId = ProcessId { pid: 101, created: 1000 };
const SECOND: ProcessId = ProcessId { pid: 102, created: 1100 };
const REUSED: ProcessId = ProcessId { pid: 101, created: 1200 };

const BASELINE: Settings = Settings { priority: Some(Priority::Normal), eco: Some(Eco::System) };
const EFFICIENT: Settings = Settings { priority: Some(Priority::Low), eco: Some(Eco::On) };

#[derive(Default)]
struct FakeProcesses {
    rows: BTreeMap<u32, ProcessRow>,
    writes: Vec<(ProcessId, Settings)>,
    deny: bool,
    ignore_eco: bool,
}

impl FakeProcesses {
    fn add(&mut self, id: ProcessId, path: &str) {
        self.rows.insert(
            id.pid,
            ProcessRow {
                name: "Example.exe".into(),
                path: Some(path.into()),
                pid: id.pid,
                id: Some(id),
                cpu: None,
                memory: None,
                settings: BASELINE,
            },
        );
    }
}

impl Processes for FakeProcesses {
    fn pids(&mut self) -> io::Result<Vec<u32>> {
        Ok(self.rows.keys().copied().collect())
    }

    fn inspect(&mut self, pid: u32) -> io::Result<ProcessRow> {
        self.rows.get(&pid).cloned().ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn apply(&mut self, id: ProcessId, path: &str, settings: Settings) -> io::Result<Settings> {
        let row = self.rows.get_mut(&id.pid).ok_or(io::ErrorKind::NotFound)?;
        if self.deny || row.id != Some(id) || row.path.as_deref() != Some(path) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.writes.push((id, settings));
        row.settings.priority = settings.priority.or(row.settings.priority);
        if !self.ignore_eco {
            row.settings.eco = settings.eco.or(row.settings.eco);
        }
        Ok(row.settings)
    }
}

fn setup() -> Rules<FakeProcesses, MemoryStateStore> {
    let mut processes = FakeProcesses::default();
    processes.add(FIRST, APP);
    Rules::load(processes, MemoryStateStore::default()).unwrap()
}

fn launch_rule(settings: Settings) -> Change {
    Change::Save(Rule { keep: false, path: APP.to_owned(), settings })
}

fn remove_rule() -> Change {
    Change::Remove { path: APP.to_owned() }
}

#[test]
fn launch_rule_applies_to_each_instance_of_the_exact_path() {
    let mut rules = setup();
    rules.processes.add(SECOND, OTHER_APP);
    rules.change(launch_rule(EFFICIENT)).unwrap();
    assert_eq!(rules.processes.writes, [(FIRST, EFFICIENT)]);
    rules.processes.add(SECOND, APP);
    rules.started(SECOND);
    assert_eq!(rules.processes.writes, [(FIRST, EFFICIENT), (SECOND, EFFICIENT)]);
    assert!(rules.has_rules());
    assert_eq!(
        rules.report().rules,
        [Rule { keep: false, path: APP.into(), settings: EFFICIENT }],
        "(rules after launch): expected one active launch rule, including settings"
    );
}

/// Regression test: a rule for `C:\Apps\Example.exe` missed the program
/// started as `c:\apps\example.exe`, and saving that spelling added a second
/// rule for the same file.
#[test]
fn launch_rule_matches_the_path_in_any_case() {
    let lower = APP.to_lowercase();
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.processes.add(SECOND, &lower);
    rules.started(SECOND);
    assert_eq!(
        rules.processes.writes,
        [(FIRST, EFFICIENT), (SECOND, EFFICIENT)],
        "(start as {lower}): expected the rule for {APP} applied"
    );
    rules
        .change(Change::Save(Rule { keep: false, path: lower.clone(), settings: BASELINE }))
        .unwrap();
    assert_eq!(
        rules.report().rules,
        [Rule { keep: false, path: lower.clone(), settings: BASELINE }],
        "(save as {lower}): expected the rule for {APP} replaced"
    );
    rules.change(Change::Remove { path: APP.to_owned() }).unwrap();
    let report = rules.report();
    assert!(
        report.rules.is_empty() && report.pending_restorations.is_empty(),
        "(remove {APP}): expected no rule and nothing pending | received: {report:?}"
    );
    assert_eq!(
        rules.processes.rows.values().map(|row| row.settings).collect::<Vec<_>>(),
        [BASELINE, BASELINE],
        "(remove {APP}): expected both instances restored"
    );
}

#[test]
fn stored_rules_that_differ_only_in_case_are_refused() {
    let store = MemoryStateStore::default();
    let state = StoredRules {
        rules: vec![
            Rule { keep: false, path: APP.to_owned(), settings: EFFICIENT },
            Rule { keep: false, path: APP.to_uppercase(), settings: EFFICIENT },
        ],
        originals: Vec::new(),
    };
    store.save(STORE_NAME, &state.encode().unwrap()).unwrap();
    let error = Rules::load(FakeProcesses::default(), store).err().unwrap_or_default();
    assert!(
        error.contains("expected one rule per path"),
        "(rules differing in case): expected the duplicate rule error | received: {error:?}"
    );
}

#[test]
fn service_restart_preserves_originals_and_applies_rules_to_running_matches() {
    let mut first = setup();
    first.change(launch_rule(EFFICIENT)).unwrap();
    first.processes.add(SECOND, APP);
    let mut restarted = Rules::load(first.processes, first.store).unwrap();
    restarted.reconcile();
    assert_eq!(
        restarted.processes.writes,
        [(FIRST, EFFICIENT), (SECOND, EFFICIENT)],
        "(writes after restart): expected one write per running instance"
    );
    restarted.change(remove_rule()).unwrap();
    assert_eq!(
        restarted.processes.writes,
        [(FIRST, EFFICIENT), (SECOND, EFFICIENT), (FIRST, BASELINE), (SECOND, BASELINE)],
        "(writes after removal): expected both instances restored to their original settings"
    );
    assert!(!restarted.has_rules());
    assert!(restarted.report().history[0].starts_with("Restored process settings"));
}

#[test]
fn delayed_start_and_exit_do_not_affect_a_reused_pid() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.processes.add(REUSED, APP);
    rules.started(FIRST);
    assert_eq!(rules.processes.writes, [(FIRST, EFFICIENT)]);
    rules.started(REUSED);
    rules.exited(FIRST);
    rules.change(remove_rule()).unwrap();
    assert_eq!(
        rules.processes.writes,
        [(FIRST, EFFICIENT), (REUSED, EFFICIENT), (REUSED, BASELINE)],
        "(writes after delayed events): expected restore to target the new instance only"
    );
}

#[test]
fn removing_rule_after_pid_reuse_does_not_restore_an_untracked_instance() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.processes.add(REUSED, APP);
    rules.change(remove_rule()).unwrap();
    assert_eq!(
        rules.processes.writes,
        [(FIRST, EFFICIENT)],
        "(writes after removing rule with stale PID): expected no write to the new instance"
    );
    assert!(rules.state.originals.is_empty());
}

#[test]
fn removing_only_eco_from_rule_restores_eco_and_leaves_priority_managed() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.change(launch_rule(Settings { priority: Some(Priority::Low), eco: None })).unwrap();
    let current = rules.processes.rows[&FIRST.pid].settings;
    assert_eq!(
        current,
        Settings { priority: Some(Priority::Low), eco: Some(Eco::System) },
        "(settings after narrowing rule): expected low priority and system-managed EcoQoS | received: {current:?}"
    );
    rules.change(remove_rule()).unwrap();
    assert_eq!(rules.processes.rows[&FIRST.pid].settings, BASELINE);
}

#[test]
fn partial_restoration_releases_only_the_restored_field() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.processes.ignore_eco = true;
    let error = rules.change(remove_rule()).unwrap_err();
    assert!(
        error.contains("rule was removed") && error.contains("expected"),
        "(partial removal): expected the saved rule removed and the restore mismatch | received: {error}"
    );
    assert_eq!(
        rules.state.originals[0].settings,
        Settings { priority: None, eco: Some(Eco::System) }
    );
    rules.processes.ignore_eco = false;
    rules.change(remove_rule()).unwrap();
    assert_eq!(rules.processes.rows[&FIRST.pid].settings, BASELINE);
    assert!(!rules.has_rules());
}

#[test]
fn unreadable_original_is_kept_while_other_field_is_restored() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.processes.rows.get_mut(&FIRST.pid).unwrap().settings.eco = None;
    let error = rules.change(remove_rule()).unwrap_err();
    assert!(
        error.contains("unavailable EcoQoS: true"),
        "(unreadable EcoQoS): expected an unavailable EcoQoS error | received: {error}"
    );
    assert_eq!(
        rules.state.originals[0].settings,
        Settings { priority: None, eco: Some(Eco::System) },
        "(restoration journal): expected only the unreadable EcoQoS original retained"
    );
}

#[test]
fn manual_change_targets_one_instance_and_reports_access_denial() {
    let mut rules = setup();
    rules.processes.add(SECOND, APP);
    let request = Change::Once { id: FIRST, path: APP.into(), settings: EFFICIENT };
    rules.processes.deny = true;
    let error = rules.change(request.clone()).unwrap_err();
    assert_eq!(
        error,
        io::Error::from(io::ErrorKind::PermissionDenied).to_string(),
        "(denied process change): expected a permission denial | received: {error}"
    );
    assert!(rules.processes.writes.is_empty());
    rules.processes.deny = false;
    rules.change(request).unwrap();
    assert_eq!(rules.processes.writes, [(FIRST, EFFICIENT)]);
    assert!(rules.report().rules.is_empty());
    assert!(rules.state.originals.is_empty());
}

#[test]
fn storage_failure_prevents_an_unjournaled_write() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.processes.add(SECOND, APP);
    rules.store.fail_saves(true);
    rules.started(SECOND);
    assert_eq!(
        rules.processes.writes,
        [(FIRST, EFFICIENT)],
        "(writes after storage failure): expected no unjournaled writes"
    );
    assert_eq!(rules.report().history[0], format!("{APP}: the fake store refuses to save"));
}

#[test]
fn unreadable_rules_are_never_treated_as_empty() {
    let store = MemoryStateStore::default();
    store.make_unreadable(STORE_NAME, true);
    let Err(error) = Rules::load(FakeProcesses::default(), store) else {
        panic!("(held rules): expected a read error | received: loaded rules");
    };
    assert!(
        error.contains("couldn't be read"),
        "(held rules): expected the store read error | received: {error}"
    );
}

#[test]
fn invalid_or_empty_rules_fail_before_save() {
    let mut rules = setup();
    let invalid = Rule { keep: false, path: "Example.exe".to_owned(), settings: EFFICIENT };
    let error = rules.change(Change::Save(invalid)).unwrap_err();
    assert_eq!(error, "(process path): expected a full path | received: \"Example.exe\"");
    let error = rules.change(launch_rule(Settings::default())).unwrap_err();
    assert!(
        error.contains("expected a priority or EcoQoS setting"),
        "(empty rule): expected a missing rule setting error | received: {error}"
    );
    assert!(rules.store.bytes(STORE_NAME).is_none());
    assert!(rules.processes.writes.is_empty());
}

#[test]
fn partial_apply_keeps_saved_rule_and_original_for_restore() {
    let mut rules = setup();
    rules.processes.ignore_eco = true;
    let error = rules.change(launch_rule(EFFICIENT)).unwrap_err();
    assert!(
        error.contains("rule was saved") && error.contains("eco: Some(System)"),
        "(partial apply): expected the saved rule and actual EcoQoS state | received: {error}"
    );
    assert_eq!(rules.report().rules[0].settings, EFFICIENT);
    rules.change(remove_rule()).unwrap();
    assert_eq!(
        rules.processes.writes,
        [(FIRST, EFFICIENT), (FIRST, Settings { priority: BASELINE.priority, eco: None })],
        "(partial apply then remove): expected restoration to change priority only"
    );
}

fn keep_rule(settings: Settings) -> Change {
    Change::Save(Rule { keep: true, path: APP.to_owned(), settings })
}

#[test]
fn only_running_kept_matches_enable_event_checks() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    assert_eq!(rules.check_after, None);
    rules.processes.rows.clear();
    rules.change(keep_rule(EFFICIENT)).unwrap();
    assert_eq!(rules.check_after, None);
    rules.processes.add(SECOND, APP);
    rules.started(SECOND);
    let due = rules.check_after.unwrap();
    rules.check(due - Duration::from_millis(1));
    assert_eq!(rules.check_after, Some(due));
    rules.check(due);
    assert_eq!(rules.check_after, Some(due + MIN_CHECK_INTERVAL));
    assert_eq!(rules.processes.writes, [(FIRST, EFFICIENT), (SECOND, EFFICIENT)]);
    rules.exited(SECOND);
    assert_eq!(rules.check_after, None);
}

/// Regression test: a kept rule stopped correcting drift on an instance
/// started with the path in another case, and removing the rule left that
/// instance checked.
#[test]
fn kept_rule_checks_an_instance_started_with_the_path_in_another_case() {
    let lower = APP.to_lowercase();
    let mut rules = setup();
    rules.processes.rows.clear();
    rules.change(keep_rule(EFFICIENT)).unwrap();
    rules.processes.add(SECOND, &lower);
    rules.started(SECOND);
    rules.processes.rows.get_mut(&SECOND.pid).unwrap().settings = BASELINE;
    rules.check(rules.check_after.unwrap());
    assert_eq!(
        rules.processes.writes,
        [(SECOND, EFFICIENT), (SECOND, EFFICIENT)],
        "(drift on {lower}): expected the kept rule for {APP} applied again"
    );
    rules.change(remove_rule()).unwrap();
    assert_eq!(rules.check_after, None, "(remove {APP}): expected no check left for {lower}");
}

#[test]
fn checks_correct_drift_without_replacing_initial_values_or_touching_unmanaged_fields() {
    let mut rules = setup();
    let managed = Settings { eco: BASELINE.eco, priority: None };
    rules.change(keep_rule(managed)).unwrap();
    assert!(rules.processes.writes.is_empty());
    rules.processes.rows.get_mut(&FIRST.pid).unwrap().settings = EFFICIENT;
    rules.check(rules.check_after.unwrap());
    assert_eq!(rules.processes.writes, [(FIRST, managed)]);
    rules.change(remove_rule()).unwrap();
    assert_eq!(rules.check_after, None);
    assert_eq!(
        rules.processes.rows[&FIRST.pid].settings,
        Settings { priority: EFFICIENT.priority, eco: BASELINE.eco }
    );
}

#[test]
fn repeated_overrides_pause_only_the_contested_instance_until_resaved() {
    let mut rules = setup();
    rules.processes.add(SECOND, APP);
    rules.change(keep_rule(EFFICIENT)).unwrap();
    for _ in 0..4 {
        rules.processes.rows.get_mut(&FIRST.pid).unwrap().settings = BASELINE;
        rules.check(rules.check_after.unwrap());
    }
    assert!(rules.report().history[0].contains("Contested"));
    assert_eq!(rules.report().paused, [FIRST]);
    rules.started(FIRST);
    rules.reconcile();
    assert_eq!(rules.processes.writes.len(), 5);
    rules.exited(SECOND);
    assert_eq!(rules.check_after, None);
    rules.change(keep_rule(EFFICIENT)).unwrap();
    assert!(rules.report().paused.is_empty());
    assert_eq!(rules.processes.rows[&FIRST.pid].settings, EFFICIENT);
    rules.change(remove_rule()).unwrap();
    assert_eq!(rules.processes.rows[&FIRST.pid].settings, BASELINE);
}

#[test]
fn event_check_does_not_follow_reused_pid() {
    let mut rules = setup();
    rules.change(keep_rule(EFFICIENT)).unwrap();
    rules.processes.add(REUSED, APP);
    rules.check(rules.check_after.unwrap());
    assert_eq!(rules.check_after, None);
    assert_eq!(rules.processes.writes, [(FIRST, EFFICIENT)]);
}

#[test]
fn incomplete_process_observations_recover_without_spending_corrections() {
    let mut rules = setup();
    rules.change(keep_rule(EFFICIENT)).unwrap();
    let mut row = rules.processes.rows.remove(&FIRST.pid).unwrap();
    rules.check(rules.check_after.unwrap());
    row.settings = BASELINE;
    for (id, path) in [(None, Some(APP.to_owned())), (Some(FIRST), None)] {
        row.id = id;
        row.path = path;
        rules.processes.rows.insert(FIRST.pid, row.clone());
        rules.check(rules.check_after.unwrap());
        assert!(
            rules.check_after.is_some(),
            "missing identity must keep the instance eligible for checks"
        );
    }
    assert_eq!(rules.processes.writes, [(FIRST, EFFICIENT)]);
    rules.processes.add(FIRST, APP);
    rules.check(rules.check_after.unwrap());
    assert_eq!(rules.processes.writes, [(FIRST, EFFICIENT), (FIRST, EFFICIENT)]);
    assert!(rules.report().paused.is_empty());
}

#[test]
fn read_errors_pause_with_recovery_instructions_and_a_separate_budget() {
    let mut rules = setup();
    rules.change(keep_rule(EFFICIENT)).unwrap();
    rules.processes.rows.clear();
    for _ in 0..3 {
        rules.check(rules.check_after.unwrap());
    }
    rules.processes.add(FIRST, APP);
    rules.check(rules.check_after.unwrap());
    assert_eq!(
        rules.processes.writes.len(),
        2,
        "expected a correction after three failed inspections"
    );
    for _ in 0..4 {
        rules.processes.rows.get_mut(&FIRST.pid).unwrap().settings.eco = None;
        rules.check(rules.check_after.unwrap());
    }
    let report = rules.report();
    assert_eq!(report.paused, [FIRST]);
    assert!(
        report.history[0].contains("Can't check") && report.history[0].contains("Save the rule"),
        "(read failure): expected retry instructions | received: {:?}",
        report.history
    );
    assert_eq!(rules.check_after, None);
    rules.processes.add(FIRST, APP);
    rules.change(keep_rule(EFFICIENT)).unwrap();
    assert!(rules.report().paused.is_empty());
}

#[test]
fn failed_removal_remains_visible_across_restart_and_can_be_retried() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.processes.rows.get_mut(&FIRST.pid).unwrap().path = None;
    let error = rules.change(remove_rule()).unwrap_err();
    assert!(
        error.contains("Couldn't verify the identity"),
        "(failed restoration): expected an identity verification error | received: {error}"
    );

    let mut restarted = Rules::load(rules.processes, rules.store).unwrap();
    let report = restarted.report();
    assert_eq!(
        report.pending_restorations,
        [APP],
        "(process report after failed removal): expected {APP} available for retry | received: {:?}",
        report.pending_restorations
    );
    assert!(report.rules.is_empty());
    restarted.processes.add(SECOND, APP);
    restarted.started(SECOND);
    assert_eq!(restarted.processes.rows[&SECOND.pid].settings, BASELINE);
    restarted.processes.rows.get_mut(&FIRST.pid).unwrap().path = Some(APP.into());
    restarted.change(Change::RetryRestore { path: APP.into() }).unwrap();
    assert_eq!(restarted.processes.rows[&FIRST.pid].settings, BASELINE);
    assert!(restarted.report().pending_restorations.is_empty());
}

#[test]
fn retry_cannot_remove_a_rule_saved_since_restoration_failed() {
    let mut rules = setup();
    rules.change(launch_rule(EFFICIENT)).unwrap();
    rules.processes.deny = true;
    rules.change(remove_rule()).unwrap_err();
    rules.processes.deny = false;
    rules.change(launch_rule(EFFICIENT)).unwrap();

    let error = rules.change(Change::RetryRestore { path: APP.into() }).unwrap_err();
    assert!(
        error.contains("was saved again"),
        "(restoration after resaving a rule): expected refusal because the rule is active | received: {error}"
    );
    assert_eq!(rules.report().rules[0].path, APP);
    assert_eq!(rules.processes.rows[&FIRST.pid].settings, EFFICIENT);
}

#[test]
fn restore_all_clears_saved_rules_and_keeps_failed_originals_until_retry() {
    let mut rules = setup();
    rules.processes.add(SECOND, OTHER_APP);
    rules.change(keep_rule(EFFICIENT)).unwrap();
    rules
        .change(Change::Save(Rule { keep: false, path: OTHER_APP.into(), settings: EFFICIENT }))
        .unwrap();
    rules.processes.ignore_eco = true;

    let error = rules.restore_all().unwrap_err();
    assert!(
        error.contains("eco: Some(System)") && error.contains("eco: Some(On)"),
        "(uninstall with refused EcoQoS restoration): expected requested System and observed On | received: {error}"
    );
    let mut restarted = Rules::load(rules.processes, rules.store).unwrap();
    assert!(restarted.report().rules.is_empty());
    assert_eq!(restarted.report().pending_restorations, [APP, OTHER_APP]);
    assert_eq!(restarted.processes.rows[&FIRST.pid].settings.priority, BASELINE.priority);
    assert_eq!(restarted.processes.rows[&SECOND.pid].settings.priority, BASELINE.priority);

    restarted.processes.ignore_eco = false;
    restarted.restore_all().unwrap();
    assert_eq!(restarted.processes.rows[&FIRST.pid].settings, BASELINE);
    assert_eq!(restarted.processes.rows[&SECOND.pid].settings, BASELINE);
    assert!(!restarted.has_rules());
}

#[test]
fn stored_originals_refuse_a_duplicate_process_identity() {
    let store = MemoryStateStore::default();
    let state = StoredRules {
        rules: vec![],
        originals: vec![
            Original { id: FIRST, path: APP.into(), settings: BASELINE },
            Original { id: SECOND, path: APP.into(), settings: BASELINE },
            Original { id: FIRST, path: OTHER_APP.into(), settings: BASELINE },
        ],
    };
    store.save(STORE_NAME, &state.encode().unwrap()).unwrap();
    let Err(error) = Rules::load(FakeProcesses::default(), store) else {
        panic!(
            "(stored originals): expected duplicate PID and creation time refused | received: loaded rules"
        );
    };
    assert_eq!(
        error,
        format!(
            "(process originals): expected one snapshot per instance | received: duplicate {FIRST:?}"
        )
    );
}
