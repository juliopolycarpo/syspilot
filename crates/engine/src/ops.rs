//! Detect, capture, apply and revert for each action kind.
//!
//! These functions are stateless: they translate one [`Action`] into calls
//! on the [`Os`] traits. Deciding *when* to call them is the enforcer's job.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use syspilot_proto::action::{
    Action, CommandAction, PowerAction, RegData, RegistryAction, RunAs, Scope, ServiceAction,
    StartType,
};
use syspilot_proto::message::Inapplicable;

use crate::os::{
    Hive, Os, OsError, OsErrorKind, POWER_SCHEMES_KEY, PowerValues, RegValue, ServiceStart,
};

/// Registry key under which Windows stores service configuration.
const SERVICES_KEY: &str = r"SYSTEM\CurrentControlSet\Services";

/// Whose state an action is evaluated against.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Target {
    /// Machine-wide state.
    Machine,
    /// The state of one logged-on user, by SID.
    User(String),
    /// The state of one power plan, by GUID in the lower-case form Windows
    /// prints. Power actions have one unit per plan, as per-user actions have
    /// one per user.
    Plan(String),
}

/// What [`detect`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detection {
    /// The system holds the desired state.
    Compliant {
        /// Current value in display form.
        current: String,
    },
    /// The system holds another state.
    Different {
        /// Current value in display form.
        current: String,
    },
    /// The action has no way to check (a command without a check command).
    Unverifiable,
    /// The target does not exist on this system.
    NotApplicable {
        /// What is missing.
        reason: Inapplicable,
    },
}

/// The state an action replaced, kept so that a revert is exact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Snapshot {
    /// Original registry state.
    #[serde(rename_all = "kebab-case")]
    Registry {
        /// The original value, or `None` when it did not exist.
        value: Option<RegValue>,
        /// The shallowest key on the path that did not exist. Revert
        /// removes the keys the apply created, from the leaf up to this one.
        first_missing_key: Option<String>,
    },
    /// Original service start type.
    Service {
        /// The start type.
        start: ServiceStart,
    },
    /// Original power value indexes.
    Power(PowerValues),
    /// Commands have no state to capture.
    Command,
}

/// A registry key whose changes signal that an action may have drifted.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WatchSpec {
    /// Hive of the key.
    pub hive: Hive,
    /// Key path. May not exist yet; the caller watches the nearest existing
    /// ancestor in that case.
    pub key: String,
    /// Whether changes anywhere below the key count.
    pub subtree: bool,
}

fn hive_for(action: &RegistryAction, target: &Target) -> Hive {
    match (action.scope, target) {
        (Scope::User, Target::User(sid)) => Hive::User(sid.clone()),
        // A per-user action is only ever evaluated with a user target; the
        // machine hive is the safe reading of any other combination.
        _ => Hive::Machine,
    }
}

fn service_start(start: StartType) -> ServiceStart {
    match start {
        StartType::Automatic => ServiceStart::Automatic,
        StartType::AutomaticDelayed => ServiceStart::AutomaticDelayed,
        StartType::Manual => ServiceStart::Manual,
        StartType::Disabled => ServiceStart::Disabled,
    }
}

fn describe_value(value: Option<&RegValue>) -> String {
    value.map_or_else(|| RegData::Absent.to_string(), RegValue::describe)
}

fn describe_power(values: PowerValues) -> String {
    format!("AC {}, DC {}", values.ac, values.dc)
}

/// The plan a power action works on: the plan of its target. Any other
/// target is a unit that an older version stored before plans were targets;
/// that worked on whichever plan was active, and so does it now.
fn power_plan(os: &Os, target: &Target) -> Result<String, OsError> {
    match target {
        Target::Plan(plan) => Ok(plan.clone()),
        Target::Machine | Target::User(_) => os.power.active_plan(),
    }
}

fn judge(compliant: bool, current: String) -> Detection {
    if compliant { Detection::Compliant { current } } else { Detection::Different { current } }
}

/// Reads the current state and compares it with the desired one.
pub fn detect(os: &Os, action: &Action, target: &Target) -> Result<Detection, OsError> {
    match action {
        Action::Registry(action) => {
            let value = os.registry.read(&hive_for(action, target), &action.key, &action.name)?;
            let compliant = match (&value, &action.data) {
                (None, RegData::Absent) => true,
                (Some(value), desired) => value.matches(desired),
                (None, _) => false,
            };
            Ok(judge(compliant, describe_value(value.as_ref())))
        }
        Action::Service(action) => match os.services.start_type(&action.service)? {
            None => Ok(Detection::NotApplicable {
                reason: Inapplicable::ServiceMissing { service: action.service.clone() },
            }),
            Some(ServiceStart::Boot | ServiceStart::System) => Ok(Detection::NotApplicable {
                reason: Inapplicable::BootDriver { service: action.service.clone() },
            }),
            Some(start) => Ok(judge(start == service_start(action.start), start.to_string())),
        },
        Action::Power(action) => {
            let plan = power_plan(os, target)?;
            match os.power.read_value(&plan, &action.subgroup, &action.setting)? {
                // An entry's state is the worst of its plans', so this
                // reason is shown only when no plan has the setting.
                None => Ok(Detection::NotApplicable { reason: Inapplicable::NoPlanHasSetting }),
                Some(values) => {
                    let compliant = action.ac.is_none_or(|ac| ac == values.ac)
                        && action.dc.is_none_or(|dc| dc == values.dc);
                    Ok(judge(compliant, describe_power(values)))
                }
            }
        }
        Action::Command(action) => {
            let Some(check) = &action.check else { return Ok(Detection::Unverifiable) };
            let exit = run_command(os, action, &check.command, target)?;
            Ok(judge(exit == check.expect_exit, format!("check exit code {exit}")))
        }
    }
}

/// Records the state [`apply`] is about to replace.
pub fn capture(os: &Os, action: &Action, target: &Target) -> Result<Snapshot, OsError> {
    match action {
        Action::Registry(action) => {
            let hive = hive_for(action, target);
            let value = os.registry.read(&hive, &action.key, &action.name)?;
            let first_missing_key = first_missing_key(os, &hive, &action.key)?;
            Ok(Snapshot::Registry { value, first_missing_key })
        }
        Action::Service(action) => match os.services.start_type(&action.service)? {
            Some(start) => Ok(Snapshot::Service { start }),
            None => Err(OsError::new(
                OsErrorKind::NotFound,
                format!("query service {}", action.service),
                0,
            )),
        },
        Action::Power(action) => {
            let plan = power_plan(os, target)?;
            match os.power.read_value(&plan, &action.subgroup, &action.setting)? {
                Some(values) => Ok(Snapshot::Power(values)),
                None => Err(OsError::new(
                    OsErrorKind::NotFound,
                    format!(
                        "read power setting {}/{} of plan {plan}",
                        action.subgroup, action.setting
                    ),
                    0,
                )),
            }
        }
        Action::Command(_) => Ok(Snapshot::Command),
    }
}

/// Whether the system still holds what `snapshot` captured, for the part of
/// the state `action` writes. Asked after an [`apply`] that failed: the
/// backends make several writes, so a failure can come after some landed,
/// and only a state that still equals the snapshot proves that nothing did.
///
/// A command has no state, and running its `undo` for an apply that failed
/// would be wrong, so it always holds. A setting that is gone holds too: there
/// is nothing left to put back.
pub fn holds_snapshot(
    os: &Os,
    action: &Action,
    target: &Target,
    snapshot: &Snapshot,
) -> Result<bool, OsError> {
    match (action, snapshot) {
        (Action::Registry(action), Snapshot::Registry { value, first_missing_key }) => {
            let hive = hive_for(action, target);
            if os.registry.read(&hive, &action.key, &action.name)? != *value {
                return Ok(false);
            }
            // A key made on the way to a write that failed is still a change.
            match first_missing_key {
                Some(root) => Ok(!os.registry.key_exists(&hive, root)?),
                None => Ok(true),
            }
        }
        (Action::Service(action), Snapshot::Service { start }) => {
            Ok(os.services.start_type(&action.service)?.is_none_or(|now| now == *start))
        }
        (Action::Power(action), Snapshot::Power(saved)) => {
            let plan = power_plan(os, target)?;
            let Some(now) = os.power.read_value(&plan, &action.subgroup, &action.setting)? else {
                return Ok(true);
            };
            // Only the sources the action writes: the other one is not its.
            Ok(action.ac.is_none_or(|_| now.ac == saved.ac)
                && action.dc.is_none_or(|_| now.dc == saved.dc))
        }
        (Action::Command(_), _) => Ok(true),
        _ => Err(OsError::stated(format!(
            "compare {} with its snapshot: the stored snapshot is for another action kind",
            action.describe()
        ))),
    }
}

/// Brings the system into the desired state.
pub fn apply(os: &Os, action: &Action, target: &Target) -> Result<(), OsError> {
    match action {
        Action::Registry(action) => {
            let hive = hive_for(action, target);
            match RegValue::from_data(&action.data) {
                Some(value) => os.registry.write(&hive, &action.key, &action.name, &value),
                None => os.registry.delete_value(&hive, &action.key, &action.name),
            }
        }
        Action::Service(ServiceAction { service, start }) => {
            os.services.set_start_type(service, service_start(*start))
        }
        Action::Power(PowerAction { subgroup, setting, ac, dc }) => {
            os.power.write_value(&power_plan(os, target)?, subgroup, setting, *ac, *dc)
        }
        Action::Command(action) => run_expecting_success(os, action, &action.apply, target),
    }
}

/// Restores the state captured before the first apply.
pub fn revert(
    os: &Os,
    action: &Action,
    target: &Target,
    snapshot: &Snapshot,
) -> Result<(), OsError> {
    match (action, snapshot) {
        (Action::Registry(action), Snapshot::Registry { value, first_missing_key }) => {
            let hive = hive_for(action, target);
            match value {
                Some(value) => os.registry.write(&hive, &action.key, &action.name, value)?,
                // A value that is absent already is the original: nothing to
                // delete. Asking Windows anyway fails when the key can't be
                // opened for writing, and an apply that created the key and
                // was refused its value (decision 77) would never revert.
                None if os.registry.read(&hive, &action.key, &action.name)?.is_none() => {}
                None => os.registry.delete_value(&hive, &action.key, &action.name)?,
            }
            if let Some(root) = first_missing_key {
                remove_created_keys(os, &hive, &action.key, root)?;
            }
            Ok(())
        }
        (Action::Service(action), Snapshot::Service { start }) => {
            os.services.set_start_type(&action.service, *start)
        }
        (Action::Power(action), Snapshot::Power(values)) => {
            // Only the sources the action manages are restored, so a change
            // the user made to the other one in the meantime survives.
            let ac = action.ac.map(|_| values.ac);
            let dc = action.dc.map(|_| values.dc);
            let plan = power_plan(os, target)?;
            os.power.write_value(&plan, &action.subgroup, &action.setting, ac, dc)
        }
        (Action::Command(action), Snapshot::Command) => match &action.undo {
            Some(undo) => run_expecting_success(os, action, undo, target),
            None => Ok(()),
        },
        _ => Err(OsError::stated(format!(
            "revert {}: the stored snapshot is for another action kind",
            action.describe()
        ))),
    }
}

/// The registry key the apply behind `snapshot` created and its revert is
/// to remove, with its hive.
pub fn created_key<'a>(
    action: &Action,
    target: &Target,
    snapshot: &'a Snapshot,
) -> Option<(Hive, &'a str)> {
    match (action, snapshot) {
        (Action::Registry(action), Snapshot::Registry { first_missing_key: Some(root), .. }) => {
            Some((hive_for(action, target), root))
        }
        _ => None,
    }
}

/// Makes `snapshot` answer for removing the created key `root` of `hive`
/// too, when its action writes at or below that key and it doesn't answer
/// for `root` or a key above it already. Returns whether it changed.
///
/// Only the first apply under a key finds it missing. When that one is
/// reverted while others still hold values there, the key stays, and the
/// others would never remove it: their snapshots say it was there.
pub fn adopt_created_key(
    action: &Action,
    target: &Target,
    snapshot: &mut Snapshot,
    hive: &Hive,
    root: &str,
) -> bool {
    let (Action::Registry(action), Snapshot::Registry { first_missing_key, .. }) =
        (action, snapshot)
    else {
        return false;
    };
    let below = action.key.get(..root.len()).is_some_and(|head| head.eq_ignore_ascii_case(root))
        && matches!(action.key.as_bytes().get(root.len()), None | Some(b'\\'));
    let answers = first_missing_key.as_ref().is_some_and(|own| own.len() <= root.len());
    if !below || answers || hive_for(action, target) != *hive {
        return false;
    }
    *first_missing_key = Some(root.to_owned());
    true
}

/// The registry key to watch for changes to this action's state, if any.
pub fn watch_for(action: &Action, target: &Target) -> Option<WatchSpec> {
    match action {
        Action::Registry(action) => Some(WatchSpec {
            hive: hive_for(action, target),
            key: action.key.clone(),
            subtree: false,
        }),
        Action::Service(action) => Some(WatchSpec {
            hive: Hive::Machine,
            key: format!(r"{SERVICES_KEY}\{}", action.service),
            subtree: false,
        }),
        Action::Power(_) => {
            Some(WatchSpec { hive: Hive::Machine, key: POWER_SCHEMES_KEY.into(), subtree: true })
        }
        Action::Command(_) => None,
    }
}

/// The deepest ancestor of `key` (or `key` itself) that exists, if any.
pub fn nearest_existing_key(os: &Os, hive: &Hive, key: &str) -> Result<Option<String>, OsError> {
    let mut candidate = key;
    loop {
        if os.registry.key_exists(hive, candidate)? {
            return Ok(Some(candidate.to_owned()));
        }
        match candidate.rsplit_once('\\') {
            Some((parent, _)) => candidate = parent,
            None => return Ok(None),
        }
    }
}

fn first_missing_key(os: &Os, hive: &Hive, key: &str) -> Result<Option<String>, OsError> {
    // The usual case, at the cost of one look instead of one per level.
    if os.registry.key_exists(hive, key)? {
        return Ok(None);
    }
    let mut end = 0;
    for part in key.split('\\') {
        end += part.len();
        let prefix = &key[..end];
        if !os.registry.key_exists(hive, prefix)? {
            return Ok(Some(prefix.to_owned()));
        }
        end += 1; // the separator
    }
    Ok(None)
}

/// Deletes the keys from `leaf` up to and including `root`, stopping at the
/// first one that is not empty (someone else put something there).
fn remove_created_keys(os: &Os, hive: &Hive, leaf: &str, root: &str) -> Result<(), OsError> {
    let mut key = leaf;
    while key.len() >= root.len() {
        if !os.registry.delete_key_if_empty(hive, key)? {
            break;
        }
        match key.rsplit_once('\\') {
            Some((parent, _)) => key = parent,
            None => break,
        }
    }
    Ok(())
}

fn timeout_of(action: &CommandAction) -> Duration {
    Duration::from_secs(u64::from(action.timeout_secs))
}

/// Runs `command` of `action` as the account the action names. A per-user
/// command runs as the user of its target: every signed-in user has a unit,
/// and running them all as the first active session would check one user
/// several times and the others never.
fn run_command(
    os: &Os,
    action: &CommandAction,
    command: &syspilot_proto::action::CommandLine,
    target: &Target,
) -> Result<i32, OsError> {
    match (action.run_as, target) {
        (RunAs::User, Target::User(sid)) => {
            os.launcher.run_as_user(sid, command, timeout_of(action))
        }
        _ => os.launcher.run(command, action.run_as, timeout_of(action)),
    }
}

fn run_expecting_success(
    os: &Os,
    action: &CommandAction,
    command: &syspilot_proto::action::CommandLine,
    target: &Target,
) -> Result<(), OsError> {
    match run_command(os, action, command, target)? {
        0 => Ok(()),
        exit => {
            Err(OsError::stated(format!("run {command}: expected exit code 0 | received: {exit}")))
        }
    }
}

/// Whether the action has one unit per power plan, each with its own
/// snapshot, instead of one for the machine.
pub fn is_per_plan(action: &Action) -> bool {
    matches!(action, Action::Power(_))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeOs;
    use crate::os::Registry;
    use syspilot_proto::action::{CommandCheck, CommandLine};

    const KEY: &str = r"SOFTWARE\SysPilot-Test\Ops";
    const SUBGROUP: &str = "54533251-82be-4824-96c1-47b60b740d00";
    const SETTING: &str = "0cc5b647-c1df-4637-891a-dec35c318583";
    const SID: &str = "S-1-5-21-1000";
    const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
    const SAVER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";

    fn registry_action(scope: Scope, data: RegData) -> Action {
        Action::Registry(RegistryAction { scope, key: KEY.into(), name: "Value".into(), data })
    }

    fn command_action(check: bool, undo: bool) -> Action {
        let line = |name: &str| CommandLine { program: format!(r"C:\{name}.exe"), args: vec![] };
        Action::Command(CommandAction {
            apply: line("apply"),
            run_as: RunAs::System,
            timeout_secs: 30,
            check: check.then(|| CommandCheck { command: line("check"), expect_exit: 0 }),
            undo: undo.then(|| line("undo")),
        })
    }

    #[test]
    fn registry_value_goes_through_detect_apply_revert() {
        let fake = FakeOs::default();
        let os = fake.os();
        let action = registry_action(Scope::Machine, RegData::Dword(1));
        fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(7)));

        let detection = detect(&os, &action, &Target::Machine).unwrap();
        assert_eq!(detection, Detection::Different { current: "dword:7".into() });

        let snapshot = capture(&os, &action, &Target::Machine).unwrap();
        apply(&os, &action, &Target::Machine).unwrap();
        let detection = detect(&os, &action, &Target::Machine).unwrap();
        assert_eq!(detection, Detection::Compliant { current: "dword:1".into() });

        revert(&os, &action, &Target::Machine, &snapshot).unwrap();
        assert_eq!(
            fake.registry.value(&Hive::Machine, KEY, "Value"),
            Some(RegValue::from_dword(7))
        );
    }

    #[test]
    fn revert_removes_the_value_and_keys_that_did_not_exist() {
        let fake = FakeOs::default();
        let os = fake.os();
        fake.registry.create_key(&Hive::Machine, "SOFTWARE");
        let action = registry_action(Scope::Machine, RegData::Sz("on".into()));

        let snapshot = capture(&os, &action, &Target::Machine).unwrap();
        assert_eq!(
            snapshot,
            Snapshot::Registry {
                value: None,
                first_missing_key: Some(r"SOFTWARE\SysPilot-Test".into())
            }
        );
        apply(&os, &action, &Target::Machine).unwrap();
        assert!(fake.registry.has_key(&Hive::Machine, KEY));

        revert(&os, &action, &Target::Machine, &snapshot).unwrap();
        assert!(!fake.registry.has_key(&Hive::Machine, r"SOFTWARE\SysPilot-Test"));
        assert!(fake.registry.has_key(&Hive::Machine, "SOFTWARE"), "pre-existing parent stays");
    }

    #[test]
    fn revert_of_a_value_that_is_absent_already_deletes_nothing() {
        let fake = FakeOs::default();
        let os = fake.os();
        let action = registry_action(Scope::Machine, RegData::Dword(1));
        let snapshot = Snapshot::Registry { value: None, first_missing_key: None };
        fake.registry.create_key(&Hive::Machine, KEY);
        fake.registry.refuse_deletes(&Hive::Machine, KEY);

        revert(&os, &action, &Target::Machine, &snapshot).unwrap();
        assert_eq!(fake.registry.engine_writes(), 0, "(value absent): expected no delete");

        // A value that is there is still deleted, and a refusal is an error.
        fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(1)));
        let error = revert(&os, &action, &Target::Machine, &snapshot)
            .expect_err("(value present, deletes refused): expected the refusal");
        assert_eq!(error.kind, crate::os::OsErrorKind::AccessDenied, "(refused delete): {error}");
    }

    #[test]
    fn revert_keeps_created_keys_that_someone_else_filled() {
        let fake = FakeOs::default();
        let os = fake.os();
        let action = registry_action(Scope::Machine, RegData::Dword(1));
        let snapshot = capture(&os, &action, &Target::Machine).unwrap();
        apply(&os, &action, &Target::Machine).unwrap();
        fake.registry.set_external(
            &Hive::Machine,
            r"SOFTWARE\SysPilot-Test",
            "Other",
            Some(RegValue::from_dword(5)),
        );

        revert(&os, &action, &Target::Machine, &snapshot).unwrap();
        assert!(!fake.registry.has_key(&Hive::Machine, KEY), "the empty leaf is removed");
        assert!(fake.registry.has_key(&Hive::Machine, r"SOFTWARE\SysPilot-Test"));
    }

    #[test]
    fn a_registry_state_holds_its_snapshot_until_the_value_or_a_created_key_changes() {
        let fake = FakeOs::default();
        let os = fake.os();
        let action = registry_action(Scope::Machine, RegData::Dword(1));
        let holds =
            |snapshot: &Snapshot| holds_snapshot(&os, &action, &Target::Machine, snapshot).unwrap();

        // The value was there: it holds while it is the same.
        fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(7)));
        let found = capture(&os, &action, &Target::Machine).unwrap();
        assert!(holds(&found), "(value untouched): expected the snapshot held");
        fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(1)));
        assert!(!holds(&found), "(value written): expected the snapshot not held");

        // The value was missing under a key that was missing: a key left
        // behind by a write that failed is a change.
        let other = r"SOFTWARE\SysPilot-Test\Other";
        let other_action = Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: other.into(),
            name: "Value".into(),
            data: RegData::Dword(1),
        });
        let missing = capture(&os, &other_action, &Target::Machine).unwrap();
        let holds_other = |snapshot: &Snapshot| {
            holds_snapshot(&os, &other_action, &Target::Machine, snapshot).unwrap()
        };
        assert!(holds_other(&missing), "(nothing created): expected the snapshot held");
        fake.registry.create_key(&Hive::Machine, other);
        assert!(!holds_other(&missing), "(key created): expected the snapshot not held");
    }

    #[test]
    fn a_service_state_holds_its_snapshot_until_the_start_type_changes() {
        let fake = FakeOs::default();
        let os = fake.os();
        fake.services.install("SysPilotTestSvc", ServiceStart::Manual);
        let action = Action::Service(ServiceAction {
            service: "SysPilotTestSvc".into(),
            start: StartType::Disabled,
        });
        let snapshot = capture(&os, &action, &Target::Machine).unwrap();
        let holds = || holds_snapshot(&os, &action, &Target::Machine, &snapshot).unwrap();
        assert!(holds(), "(start type untouched): expected the snapshot held");
        fake.services.install("SysPilotTestSvc", ServiceStart::Disabled);
        assert!(!holds(), "(start type changed): expected the snapshot not held");
    }

    #[test]
    fn a_power_state_holds_its_snapshot_for_the_sources_the_action_writes() {
        let fake = FakeOs::default();
        let os = fake.os();
        fake.power.add_plan(BALANCED, "Balanced");
        fake.power.define(BALANCED, SUBGROUP, SETTING, PowerValues { ac: 5, dc: 6 });
        let action = Action::Power(PowerAction {
            subgroup: SUBGROUP.into(),
            setting: SETTING.into(),
            ac: Some(100),
            dc: None,
        });
        let target = Target::Plan(BALANCED.into());
        let snapshot = capture(&os, &action, &target).unwrap();
        let holds = || holds_snapshot(&os, &action, &target, &snapshot).unwrap();
        assert!(holds(), "(values untouched): expected the snapshot held");
        // The DC source isn't the action's: a change there is not its own.
        fake.power.define(BALANCED, SUBGROUP, SETTING, PowerValues { ac: 5, dc: 9 });
        assert!(holds(), "(other source changed): expected the snapshot held");
        fake.power.define(BALANCED, SUBGROUP, SETTING, PowerValues { ac: 100, dc: 9 });
        assert!(!holds(), "(AC written): expected the snapshot not held");
    }

    #[test]
    fn a_command_always_holds_its_snapshot_and_a_snapshot_of_another_kind_is_an_error() {
        let fake = FakeOs::default();
        let os = fake.os();
        let command = command_action(true, true);
        assert_eq!(
            holds_snapshot(&os, &command, &Target::Machine, &Snapshot::Command),
            Ok(true),
            "(command): expected nothing to undo after a failed apply"
        );
        let action = registry_action(Scope::Machine, RegData::Dword(1));
        let error = holds_snapshot(&os, &action, &Target::Machine, &Snapshot::Command)
            .expect_err("(registry action, command snapshot): expected an error");
        assert!(
            error.context.contains("snapshot is for another action kind"),
            "(mismatched snapshot): expected the kinds named | received: {error}"
        );
    }

    #[test]
    fn only_a_snapshot_that_found_a_key_missing_names_a_created_key() {
        let action = registry_action(Scope::User, RegData::Dword(1));
        let target = Target::User(SID.into());
        let found = Snapshot::Registry { value: None, first_missing_key: None };
        assert_eq!(created_key(&action, &target, &found), None);
        let missing = Snapshot::Registry { value: None, first_missing_key: Some(KEY.into()) };
        assert_eq!(created_key(&action, &target, &missing), Some((Hive::User(SID.into()), KEY)));
        let service = Action::Service(ServiceAction {
            service: "SysPilotTestSvc".into(),
            start: StartType::Disabled,
        });
        assert_eq!(created_key(&service, &Target::Machine, &Snapshot::Command), None);
    }

    #[test]
    fn a_created_key_is_adopted_by_snapshots_at_or_below_it_in_the_same_hive() {
        let action = registry_action(Scope::Machine, RegData::Dword(1));
        let root = r"software\SysPilot-Test";
        let adopt = |first_missing_key: Option<&str>, hive: &Hive, root: &str| {
            let mut snapshot = Snapshot::Registry {
                value: None,
                first_missing_key: first_missing_key.map(str::to_owned),
            };
            let adopted = adopt_created_key(&action, &Target::Machine, &mut snapshot, hive, root);
            let Snapshot::Registry { first_missing_key, .. } = snapshot else {
                panic!("(snapshot): expected a registry snapshot | received: {snapshot:?}")
            };
            (adopted, first_missing_key)
        };
        let machine = Hive::Machine;
        // (case, the snapshot's own created key, hive, root, expected)
        let cases = [
            ("found its key there", None, &machine, root, Some(root)),
            ("created a key below", Some(KEY), &machine, root, Some(root)),
            ("the key itself", None, &machine, KEY, Some(KEY)),
            ("answers for a key above", Some("SOFTWARE"), &machine, root, None),
            ("answers for the same key", Some(root), &machine, root, None),
            ("a sibling with the same start", None, &machine, r"SOFTWARE\SysPilot", None),
            ("a key below its own", None, &machine, r"SOFTWARE\SysPilot-Test\Ops\Deeper", None),
            ("another hive", None, &Hive::User(SID.into()), root, None),
        ];
        for (case, own, hive, root, expected) in cases {
            let (adopted, received) = adopt(own, hive, root);
            assert_eq!(adopted, expected.is_some(), "({case}): adopted");
            assert_eq!(
                received.as_deref(),
                expected.or(own),
                "({case}): expected the created key {:?} | received: {received:?}",
                expected.or(own)
            );
        }
        let mut other = Snapshot::Command;
        assert!(
            !adopt_created_key(&action, &Target::Machine, &mut other, &machine, root),
            "(snapshot of another kind): expected it left alone"
        );
    }

    #[test]
    fn absent_is_a_desired_state() {
        let fake = FakeOs::default();
        let os = fake.os();
        let action = registry_action(Scope::Machine, RegData::Absent);
        let detection = detect(&os, &action, &Target::Machine).unwrap();
        assert_eq!(detection, Detection::Compliant { current: "(absent)".into() });

        fake.registry.set_external(&Hive::Machine, KEY, "Value", Some(RegValue::from_dword(1)));
        let snapshot = capture(&os, &action, &Target::Machine).unwrap();
        apply(&os, &action, &Target::Machine).unwrap();
        assert_eq!(fake.registry.value(&Hive::Machine, KEY, "Value"), None);
        revert(&os, &action, &Target::Machine, &snapshot).unwrap();
        assert_eq!(
            fake.registry.value(&Hive::Machine, KEY, "Value"),
            Some(RegValue::from_dword(1))
        );
    }

    #[test]
    fn per_user_action_targets_that_users_hive() {
        let fake = FakeOs::default();
        let os = fake.os();
        let action = registry_action(Scope::User, RegData::Dword(0));
        apply(&os, &action, &Target::User(SID.into())).unwrap();
        assert_eq!(
            fake.registry.value(&Hive::User(SID.into()), KEY, "Value"),
            Some(RegValue::from_dword(0))
        );
        assert_eq!(fake.registry.value(&Hive::Machine, KEY, "Value"), None);
        assert!(action.is_per_user());
    }

    #[test]
    fn service_start_type_goes_through_detect_apply_revert() {
        let fake = FakeOs::default();
        let os = fake.os();
        fake.services.install("DiagTrack", ServiceStart::Automatic);
        let action = Action::Service(ServiceAction {
            service: "DiagTrack".into(),
            start: StartType::Disabled,
        });

        let detection = detect(&os, &action, &Target::Machine).unwrap();
        assert_eq!(detection, Detection::Different { current: "automatic".into() });
        let snapshot = capture(&os, &action, &Target::Machine).unwrap();
        apply(&os, &action, &Target::Machine).unwrap();
        let detection = detect(&os, &action, &Target::Machine).unwrap();
        assert_eq!(detection, Detection::Compliant { current: "disabled".into() });
        revert(&os, &action, &Target::Machine, &snapshot).unwrap();
        assert_eq!(os.services.start_type("DiagTrack").unwrap(), Some(ServiceStart::Automatic));
    }

    #[test]
    fn missing_service_and_boot_driver_are_not_applicable() {
        let fake = FakeOs::default();
        let os = fake.os();
        let action = |service: &str| {
            Action::Service(ServiceAction { service: service.into(), start: StartType::Disabled })
        };
        let detection = detect(&os, &action("Ghost"), &Target::Machine).unwrap();
        assert_eq!(
            detection,
            Detection::NotApplicable {
                reason: Inapplicable::ServiceMissing { service: "Ghost".into() }
            }
        );
        assert_eq!(
            capture(&os, &action("Ghost"), &Target::Machine).unwrap_err().kind,
            OsErrorKind::NotFound
        );

        fake.services.install("disk", ServiceStart::Boot);
        let detection = detect(&os, &action("disk"), &Target::Machine).unwrap();
        assert_eq!(
            detection,
            Detection::NotApplicable {
                reason: Inapplicable::BootDriver { service: "disk".into() }
            },
            "(boot-start driver): expected it left alone"
        );
    }

    fn power_action(ac: Option<u32>, dc: Option<u32>) -> Action {
        Action::Power(PowerAction { subgroup: SUBGROUP.into(), setting: SETTING.into(), ac, dc })
    }

    /// Balanced (active) and Power saver, each holding the setting at the
    /// given values.
    fn two_plans(balanced: PowerValues, saver: PowerValues) -> FakeOs {
        let fake = FakeOs::default();
        fake.power.add_plan(BALANCED, "Balanced");
        fake.power.add_plan(SAVER, "Power saver");
        fake.power.define(BALANCED, SUBGROUP, SETTING, balanced);
        fake.power.define(SAVER, SUBGROUP, SETTING, saver);
        fake
    }

    #[test]
    fn power_setting_restores_only_the_managed_source() {
        let fake = two_plans(PowerValues { ac: 5, dc: 5 }, PowerValues { ac: 5, dc: 5 });
        let os = fake.os();
        let action = power_action(Some(100), None);
        let target = Target::Plan(BALANCED.into());

        let detection = detect(&os, &action, &target).unwrap();
        assert_eq!(detection, Detection::Different { current: "AC 5, DC 5".into() });
        let snapshot = capture(&os, &action, &target).unwrap();
        apply(&os, &action, &target).unwrap();
        assert_eq!(
            detect(&os, &action, &target).unwrap(),
            Detection::Compliant { current: "AC 100, DC 5".into() },
            "(plan balanced after apply): expected the desired AC value and the DC value kept"
        );

        // The user changes the unmanaged DC value while the tweak is on.
        fake.power.define(BALANCED, SUBGROUP, SETTING, PowerValues { ac: 100, dc: 42 });
        revert(&os, &action, &target, &snapshot).unwrap();
        assert_eq!(
            fake.power.value(BALANCED, SUBGROUP, SETTING),
            Some(PowerValues { ac: 5, dc: 42 }),
            "(plan balanced): expected the managed AC value back and the user's DC value kept"
        );
    }

    #[test]
    fn a_power_action_works_on_the_plan_of_its_target() {
        let fake = two_plans(PowerValues { ac: 5, dc: 5 }, PowerValues { ac: 30, dc: 30 });
        let os = fake.os();
        let action = power_action(Some(100), None);
        let saver = Target::Plan(SAVER.into());
        let ac_of = |plan: &str| fake.power.value(plan, SUBGROUP, SETTING).map(|values| values.ac);

        let snapshot = capture(&os, &action, &saver).unwrap();
        assert_eq!(
            snapshot,
            Snapshot::Power(PowerValues { ac: 30, dc: 30 }),
            "(plan saver): expected its own values, not the active plan's"
        );
        apply(&os, &action, &saver).unwrap();
        assert_eq!(ac_of(SAVER), Some(100), "(plan saver ac): expected the desired value");
        assert_eq!(ac_of(BALANCED), Some(5), "(plan balanced ac): expected the active plan kept");
        assert_eq!(
            detect(&os, &action, &saver).unwrap(),
            Detection::Compliant { current: "AC 100, DC 30".into() },
            "(plan saver after apply): expected the desired AC value and the DC value kept"
        );
        let balanced = detect(&os, &action, &Target::Plan(BALANCED.into())).unwrap();
        assert_eq!(balanced, Detection::Different { current: "AC 5, DC 5".into() });

        revert(&os, &action, &saver, &snapshot).unwrap();
        assert_eq!(ac_of(SAVER), Some(30), "(plan saver ac): expected original 30");
        assert_eq!(ac_of(BALANCED), Some(5), "(plan balanced ac): expected original 5");
    }

    /// Units that an older version stored have no plan: they were written to
    /// whichever plan was active, and still are.
    #[test]
    fn a_power_action_without_a_plan_target_works_on_the_active_plan() {
        let fake = two_plans(PowerValues { ac: 5, dc: 5 }, PowerValues { ac: 30, dc: 30 });
        fake.power.activate_externally(SAVER);
        let os = fake.os();
        let action = power_action(Some(100), None);

        let snapshot = capture(&os, &action, &Target::Machine).unwrap();
        assert_eq!(snapshot, Snapshot::Power(PowerValues { ac: 30, dc: 30 }));
        apply(&os, &action, &Target::Machine).unwrap();
        let ac_of = |plan: &str| fake.power.value(plan, SUBGROUP, SETTING).map(|values| values.ac);
        assert_eq!(ac_of(SAVER), Some(100), "(active plan saver ac): expected the desired value");
        assert_eq!(ac_of(BALANCED), Some(5), "(plan balanced ac): expected it untouched");

        revert(&os, &action, &Target::Machine, &snapshot).unwrap();
        assert_eq!(ac_of(SAVER), Some(30), "(active plan saver ac): expected original 30");
    }

    #[test]
    fn power_setting_missing_from_the_plan_is_not_applicable() {
        let fake = FakeOs::default();
        fake.power.add_plan(BALANCED, "Balanced");
        let action = power_action(Some(1), Some(1));
        let target = Target::Plan(BALANCED.into());
        let detection = detect(&fake.os(), &action, &target).unwrap();
        assert_eq!(
            detection,
            Detection::NotApplicable { reason: Inapplicable::NoPlanHasSetting },
            "(setting missing from the plan): expected it not applicable"
        );
        let error = capture(&fake.os(), &action, &target).unwrap_err();
        assert_eq!(error.kind, OsErrorKind::NotFound, "{error}");
    }

    #[test]
    fn only_power_actions_have_one_unit_per_plan() {
        assert!(is_per_plan(&power_action(Some(1), None)));
        assert!(!is_per_plan(&registry_action(Scope::Machine, RegData::Dword(1))));
        assert!(!is_per_plan(&registry_action(Scope::User, RegData::Dword(1))));
        assert!(!is_per_plan(&command_action(true, true)));
    }

    #[test]
    fn command_with_check_detects_by_exit_code() {
        let fake = FakeOs::default();
        let os = fake.os();
        let action = command_action(true, false);
        fake.launcher.script(r"C:\check.exe", Ok(1));
        let detection = detect(&os, &action, &Target::Machine).unwrap();
        assert_eq!(detection, Detection::Different { current: "check exit code 1".into() });
        let detection = detect(&os, &action, &Target::Machine).unwrap();
        assert_eq!(detection, Detection::Compliant { current: "check exit code 0".into() });
    }

    #[test]
    fn command_without_check_is_unverifiable() {
        let fake = FakeOs::default();
        let detection =
            detect(&fake.os(), &command_action(false, false), &Target::Machine).unwrap();
        assert_eq!(detection, Detection::Unverifiable);
        assert!(fake.launcher.launched().is_empty(), "nothing may run just to detect");
    }

    #[test]
    fn command_apply_fails_on_non_zero_exit() {
        let fake = FakeOs::default();
        fake.launcher.script(r"C:\apply.exe", Ok(2));
        let error = apply(&fake.os(), &command_action(false, false), &Target::Machine).unwrap_err();
        assert_eq!(error.to_string(), r"run C:\apply.exe: expected exit code 0 | received: 2");
    }

    #[test]
    fn command_revert_runs_the_undo_command_when_there_is_one() {
        let fake = FakeOs::default();
        let os = fake.os();
        revert(&os, &command_action(false, false), &Target::Machine, &Snapshot::Command).unwrap();
        assert!(fake.launcher.launched().is_empty());

        revert(&os, &command_action(false, true), &Target::Machine, &Snapshot::Command).unwrap();
        let launched = fake.launcher.launched();
        let runs: Vec<(&str, Duration)> =
            launched.iter().map(|run| (run.command.program.as_str(), run.timeout)).collect();
        assert_eq!(
            runs,
            [(r"C:\undo.exe", Duration::from_secs(30))],
            "(undo run): expected only the undo command, with the action's timeout"
        );
    }

    #[test]
    fn a_per_user_command_runs_as_the_user_of_its_target() {
        const SECOND_SID: &str = "S-1-5-21-2000";
        let fake = FakeOs::default();
        fake.sessions.set(&[SID, SECOND_SID]);
        let os = fake.os();
        let Action::Command(mut command) = command_action(true, true) else {
            panic!("(command_action): expected a command action")
        };
        command.run_as = RunAs::User;
        let action = Action::Command(command);
        let snapshot = Snapshot::Command;

        for sid in [SID, SECOND_SID] {
            let target = Target::User(sid.into());
            detect(&os, &action, &target).unwrap();
            apply(&os, &action, &target).unwrap();
            revert(&os, &action, &target, &snapshot).unwrap();
        }

        let programs_and_users: Vec<(String, Option<String>)> = fake
            .launcher
            .launched()
            .into_iter()
            .map(|launched| (launched.command.program, launched.user))
            .collect();
        let expected: Vec<(String, Option<String>)> = [SID, SECOND_SID]
            .into_iter()
            .flat_map(|sid| {
                [r"C:\check.exe", r"C:\apply.exe", r"C:\undo.exe"]
                    .map(|program| (program.to_owned(), Some(sid.to_owned())))
            })
            .collect();
        assert_eq!(
            programs_and_users, expected,
            "(per-user command): expected check, apply and undo each run as the target's user"
        );
    }

    #[test]
    fn a_machine_command_runs_without_a_user() {
        let fake = FakeOs::default();
        apply(&fake.os(), &command_action(false, false), &Target::Machine).unwrap();
        let launched = fake.launcher.launched();
        assert_eq!(
            launched.iter().map(|launched| launched.user.clone()).collect::<Vec<_>>(),
            [None],
            "(machine command): expected one run that names no user"
        );
    }

    #[test]
    fn revert_with_a_snapshot_of_another_kind_is_refused() {
        let fake = FakeOs::default();
        let action = registry_action(Scope::Machine, RegData::Dword(1));
        let error = revert(&fake.os(), &action, &Target::Machine, &Snapshot::Command).unwrap_err();
        assert_eq!(
            error.to_string(),
            r"revert HKLM\SOFTWARE\SysPilot-Test\Ops\Value = dword:1: the stored snapshot is for another action kind",
            "(registry action, command snapshot): expected the refusal to name both"
        );
        assert_eq!(fake.registry.engine_writes(), 0, "(refused revert): expected no write");
    }

    #[test]
    fn watches_point_at_where_windows_stores_the_state() {
        let registry = registry_action(Scope::User, RegData::Dword(1));
        assert_eq!(
            watch_for(&registry, &Target::User(SID.into())),
            Some(WatchSpec { hive: Hive::User(SID.into()), key: KEY.into(), subtree: false })
        );
        let service =
            Action::Service(ServiceAction { service: "Spooler".into(), start: StartType::Manual });
        assert_eq!(
            watch_for(&service, &Target::Machine).unwrap().key,
            r"SYSTEM\CurrentControlSet\Services\Spooler"
        );
        // Every plan's values live under the same key: one watch covers them.
        let power = power_action(Some(1), None);
        let watch = watch_for(&power, &Target::Plan(SAVER.into())).unwrap();
        assert_eq!(
            watch,
            WatchSpec { hive: Hive::Machine, key: POWER_SCHEMES_KEY.into(), subtree: true }
        );
        assert_eq!(Some(watch), watch_for(&power, &Target::Plan(BALANCED.into())));
        assert_eq!(watch_for(&command_action(true, true), &Target::Machine), None);
    }

    #[test]
    fn nearest_existing_key_walks_up_to_an_ancestor() {
        let fake = FakeOs::default();
        let os = fake.os();
        assert_eq!(nearest_existing_key(&os, &Hive::Machine, KEY).unwrap(), None);
        fake.registry.create_key(&Hive::Machine, "SOFTWARE");
        assert_eq!(
            nearest_existing_key(&os, &Hive::Machine, KEY).unwrap(),
            Some("SOFTWARE".into())
        );
        fake.registry.write(&Hive::Machine, KEY, "v", &RegValue::from_dword(1)).unwrap();
        assert_eq!(nearest_existing_key(&os, &Hive::Machine, KEY).unwrap(), Some(KEY.into()));
    }
}
