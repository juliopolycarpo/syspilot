//! In-memory implementations of the [`crate::os`] traits.
//!
//! Every fake is a cheap handle onto shared state: tests keep one clone to
//! arrange and inspect, and hand another to the engine.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use syspilot_proto::action::{CommandLine, RunAs};

use crate::os::{
    Clock, Hive, Launcher, Os, OsError, OsErrorKind, PowerOptions, PowerValues, RegValue, Registry,
    ServiceStart, Services, Sessions, TimeAndLanguage, UserLanguageSettings,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned fake means a test already panicked; keep reporting that
    // panic instead of a second one from here.
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

type KeyId = (Hive, String);

fn key_id(hive: &Hive, key: &str) -> KeyId {
    (hive.clone(), key.to_ascii_lowercase())
}

#[derive(Default)]
struct RegistryState {
    /// Existing keys and their values, by lowercased path and value name.
    keys: BTreeMap<KeyId, BTreeMap<String, RegValue>>,
    read_only: BTreeSet<KeyId>,
    /// Keys whose values can't be deleted, though they can be written.
    delete_refused: BTreeSet<KeyId>,
    /// Values another writer forces back after every write.
    contested: HashMap<(KeyId, String), Option<RegValue>>,
    notifications: VecDeque<(Hive, String)>,
    writes: usize,
    reads: usize,
    key_lookups: usize,
}

impl RegistryState {
    fn create_key(&mut self, hive: &Hive, key: &str) {
        let mut path = String::new();
        for part in key.split('\\') {
            if !path.is_empty() {
                path.push('\\');
            }
            path.push_str(part);
            self.keys.entry(key_id(hive, &path)).or_default();
        }
    }

    fn store(&mut self, hive: &Hive, key: &str, name: &str, value: Option<RegValue>) {
        match value {
            Some(value) => {
                self.create_key(hive, key);
                if let Some(values) = self.keys.get_mut(&key_id(hive, key)) {
                    values.insert(name.to_ascii_lowercase(), value);
                }
            }
            None => {
                if let Some(values) = self.keys.get_mut(&key_id(hive, key)) {
                    values.remove(&name.to_ascii_lowercase());
                }
            }
        }
        self.notifications.push_back((hive.clone(), key.to_ascii_lowercase()));
    }

    /// Whether `key` is one of `roots` or lies under one, in the same hive.
    fn is_under(roots: &BTreeSet<KeyId>, hive: &Hive, key: &str) -> bool {
        let (_, path) = key_id(hive, key);
        roots.iter().any(|(root_hive, root)| {
            root_hive == hive
                && path
                    .strip_prefix(root.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
        })
    }

    /// Whether `key` is a protected key or lies under one, in the same hive.
    fn is_protected(&self, hive: &Hive, key: &str) -> bool {
        Self::is_under(&self.read_only, hive, key)
    }

    /// Access denied, worded by `context`, if `key` is protected.
    fn check_writable(
        &self,
        hive: &Hive,
        key: &str,
        context: impl FnOnce() -> String,
    ) -> Result<(), OsError> {
        if self.is_protected(hive, key) {
            return Err(OsError::new(OsErrorKind::AccessDenied, context(), 5));
        }
        Ok(())
    }

    /// Applies an engine write, then lets a contesting writer undo it.
    fn engine_store(&mut self, hive: &Hive, key: &str, name: &str, value: Option<RegValue>) {
        self.writes += 1;
        self.store(hive, key, name, value);
        let contested = self.contested.get(&(key_id(hive, key), name.to_ascii_lowercase()));
        if let Some(forced) = contested.cloned() {
            self.store(hive, key, name, forced);
        }
    }
}

/// An in-memory registry.
#[derive(Clone, Default)]
pub struct FakeRegistry(Arc<Mutex<RegistryState>>);

impl FakeRegistry {
    /// Sets a value as if another program wrote it, and queues a change
    /// notification. `None` deletes the value.
    pub fn set_external(&self, hive: &Hive, key: &str, name: &str, value: Option<RegValue>) {
        lock(&self.0).store(hive, key, name, value);
    }

    /// Creates an empty key as if it had always existed.
    pub fn create_key(&self, hive: &Hive, key: &str) {
        lock(&self.0).create_key(hive, key);
    }

    /// Makes every write and delete of a value or an empty key at or under
    /// `key` fail with access denied, as Windows does for protected settings.
    pub fn protect(&self, hive: &Hive, key: &str) {
        lock(&self.0).read_only.insert(key_id(hive, key));
    }

    /// Makes every delete of a value at or under `key` fail with access
    /// denied, even of a value that isn't there, as Windows does when the
    /// key can't be opened for writing; writes still work.
    pub fn refuse_deletes(&self, hive: &Hive, key: &str) {
        lock(&self.0).delete_refused.insert(key_id(hive, key));
    }

    /// Simulates another writer that forces `value` back immediately after
    /// every engine write to this value.
    pub fn contest(&self, hive: &Hive, key: &str, name: &str, value: Option<RegValue>) {
        lock(&self.0).contested.insert((key_id(hive, key), name.to_ascii_lowercase()), value);
    }

    /// Stops the writer installed by [`FakeRegistry::contest`].
    pub fn stop_contesting(&self, hive: &Hive, key: &str, name: &str) {
        lock(&self.0).contested.remove(&(key_id(hive, key), name.to_ascii_lowercase()));
    }

    /// Takes the oldest pending change notification: the hive and the
    /// lowercased key that changed.
    pub fn take_notification(&self) -> Option<(Hive, String)> {
        lock(&self.0).notifications.pop_front()
    }

    /// Drops all pending change notifications.
    pub fn clear_notifications(&self) {
        lock(&self.0).notifications.clear();
    }

    /// Number of writes and deletes the engine performed.
    pub fn engine_writes(&self) -> usize {
        lock(&self.0).writes
    }

    /// Number of value reads the engine performed through [`Registry::read`].
    /// The assertion helpers ([`FakeRegistry::value`]) don't count.
    pub fn engine_reads(&self) -> usize {
        lock(&self.0).reads
    }

    /// Number of times the engine asked whether a key exists, as it does for
    /// each applied unit when it lists what to watch.
    pub fn key_lookups(&self) -> usize {
        lock(&self.0).key_lookups
    }

    /// Current value, for assertions.
    pub fn value(&self, hive: &Hive, key: &str, name: &str) -> Option<RegValue> {
        let state = lock(&self.0);
        state.keys.get(&key_id(hive, key))?.get(&name.to_ascii_lowercase()).cloned()
    }

    /// Whether the key exists, for assertions.
    pub fn has_key(&self, hive: &Hive, key: &str) -> bool {
        lock(&self.0).keys.contains_key(&key_id(hive, key))
    }
}

impl Registry for FakeRegistry {
    fn read(&self, hive: &Hive, key: &str, name: &str) -> Result<Option<RegValue>, OsError> {
        lock(&self.0).reads += 1;
        Ok(self.value(hive, key, name))
    }

    fn write(&self, hive: &Hive, key: &str, name: &str, value: &RegValue) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        state.check_writable(hive, key, || format!(r"write {hive}\{key}\{name}"))?;
        state.engine_store(hive, key, name, Some(value.clone()));
        Ok(())
    }

    fn delete_value(&self, hive: &Hive, key: &str, name: &str) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        state.check_writable(hive, key, || format!(r"delete {hive}\{key}\{name}"))?;
        if RegistryState::is_under(&state.delete_refused, hive, key) {
            return Err(OsError::new(
                OsErrorKind::AccessDenied,
                format!(r"delete {hive}\{key}\{name}"),
                5,
            ));
        }
        state.engine_store(hive, key, name, None);
        Ok(())
    }

    fn key_exists(&self, hive: &Hive, key: &str) -> Result<bool, OsError> {
        lock(&self.0).key_lookups += 1;
        Ok(self.has_key(hive, key))
    }

    fn delete_key_if_empty(&self, hive: &Hive, key: &str) -> Result<bool, OsError> {
        let mut state = lock(&self.0);
        let id = key_id(hive, key);
        let prefix = format!("{}\\", id.1);
        let has_subkeys =
            state.keys.keys().any(|(other, path)| *other == id.0 && path.starts_with(&prefix));
        let is_empty = state.keys.get(&id).is_some_and(BTreeMap::is_empty);
        if !is_empty || has_subkeys {
            // Windows reports a missing or non-empty key as kept before it
            // tries a delete, so a protected one is not refused here.
            return Ok(false);
        }
        state.check_writable(hive, key, || format!(r"delete key {hive}\{key}"))?;
        state.keys.remove(&id);
        state.writes += 1;
        Ok(true)
    }
}

#[derive(Default)]
struct ServicesState {
    start: BTreeMap<String, ServiceStart>,
    protected: BTreeSet<String>,
    /// Services whose delayed-start flag can't be set.
    delay_refused: BTreeSet<String>,
    changes: usize,
    /// The registry the services' `Start` and `DelayedAutostart` values live
    /// in, when linked. Their start types are then those values and `start`
    /// is unused.
    registry: Option<FakeRegistry>,
}

/// The key of a service in the registry, as the fake links it.
fn service_key(service: &str) -> String {
    format!(r"SYSTEM\CurrentControlSet\Services\{service}")
}

/// Writes what Windows keeps in the service's key for `start`, as the service
/// control manager does: `Start`, and `DelayedAutostart` for an automatic one.
fn store_start(registry: &FakeRegistry, service: &str, start: ServiceStart) {
    let key = service_key(service);
    let (code, delayed) = match start {
        ServiceStart::Boot => (0, None),
        ServiceStart::System => (1, None),
        ServiceStart::Automatic => (2, Some(0)),
        ServiceStart::AutomaticDelayed => (2, Some(1)),
        ServiceStart::Manual => (3, None),
        ServiceStart::Disabled => (4, None),
    };
    let mut state = lock(&registry.0);
    state.store(&Hive::Machine, &key, "Start", Some(RegValue::from_dword(code)));
    if let Some(delayed) = delayed {
        state.store(&Hive::Machine, &key, "DelayedAutostart", Some(RegValue::from_dword(delayed)));
    }
}

/// The start type the values of the service's key say, `None` without a
/// `Start` value.
fn read_start(registry: &FakeRegistry, service: &str) -> Result<Option<ServiceStart>, OsError> {
    let key = service_key(service);
    let value = |name: &str| registry.value(&Hive::Machine, &key, name);
    let Some(start) = value("Start") else { return Ok(None) };
    Ok(Some(match start.dword() {
        Some(0) => ServiceStart::Boot,
        Some(1) => ServiceStart::System,
        Some(2) if value("DelayedAutostart").and_then(|delay| delay.dword()) == Some(1) => {
            ServiceStart::AutomaticDelayed
        }
        Some(2) => ServiceStart::Automatic,
        Some(3) => ServiceStart::Manual,
        Some(4) => ServiceStart::Disabled,
        _ => {
            return Err(OsError::stated(format!(
                "query service {service}: expected Start 0..=4 | received: {}",
                start.describe()
            )));
        }
    }))
}

/// An in-memory service control manager.
#[derive(Clone, Default)]
pub struct FakeServices(Arc<Mutex<ServicesState>>);

impl FakeServices {
    /// Installs a service, or changes its start type from outside.
    pub fn install(&self, service: &str, start: ServiceStart) {
        let mut state = lock(&self.0);
        match &state.registry {
            Some(registry) => store_start(registry, service, start),
            None => {
                state.start.insert(service.to_ascii_lowercase(), start);
            }
        }
    }

    /// Keeps the services' start types in `registry`, as Windows does: a
    /// service's start type is its key's `Start` value (and `DelayedAutostart`
    /// for an automatic one), so that a registry action and a service action
    /// on one service see each other's writes. Services installed before
    /// move there.
    ///
    /// Not as Windows does in one respect: the service control manager
    /// caches a service's start type, so a change made in the registry shows
    /// in `start_type` only after a restart, where the fake shows it at once.
    pub fn link_to(&self, registry: &FakeRegistry) {
        let mut state = lock(&self.0);
        for (service, start) in std::mem::take(&mut state.start) {
            store_start(registry, &service, start);
        }
        state.registry = Some(registry.clone());
    }

    /// Makes configuration changes to `service` fail with access denied.
    pub fn protect(&self, service: &str) {
        lock(&self.0).protected.insert(service.to_ascii_lowercase());
    }

    /// Makes `set_start_type` fail partway for `service` when it sets an
    /// automatic start, either kind: the start type becomes automatic, the
    /// delayed-start flag keeps its old value, and the call answers access
    /// denied. That is what Windows leaves when `ChangeServiceConfig2W`
    /// refuses the flag after `ChangeServiceConfigW` wrote the start type, so
    /// a request for a delayed start reads as automatic unless the service
    /// was delayed already.
    pub fn refuse_delayed_start(&self, service: &str) {
        lock(&self.0).delay_refused.insert(service.to_ascii_lowercase());
    }

    /// Number of configuration changes the engine made.
    pub fn engine_changes(&self) -> usize {
        lock(&self.0).changes
    }
}

impl Services for FakeServices {
    fn start_type(&self, service: &str) -> Result<Option<ServiceStart>, OsError> {
        let state = lock(&self.0);
        match &state.registry {
            Some(registry) => read_start(registry, service),
            None => Ok(state.start.get(&service.to_ascii_lowercase()).copied()),
        }
    }

    fn set_start_type(&self, service: &str, start: ServiceStart) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        let name = service.to_ascii_lowercase();
        let context = format!("configure service {service}");
        if state.protected.contains(&name) {
            return Err(OsError::new(OsErrorKind::AccessDenied, context, 5));
        }
        // The delayed-start flag is set after the start type, and only for an
        // automatic one: the refusal comes with the change already made.
        let delay_refused = state.delay_refused.contains(&name)
            && matches!(start, ServiceStart::Automatic | ServiceStart::AutomaticDelayed);
        let refusal = || OsError::new(OsErrorKind::AccessDenied, context.clone(), 5);
        if let Some(registry) = state.registry.clone() {
            if read_start(&registry, service)?.is_none() {
                return Err(OsError::new(OsErrorKind::NotFound, context, 1060));
            }
            if delay_refused {
                // `ChangeServiceConfigW` wrote an automatic start for both
                // kinds; the flag keeps what it held.
                let key = service_key(service);
                let automatic = Some(RegValue::from_dword(2));
                lock(&registry.0).store(&Hive::Machine, &key, "Start", automatic);
            } else {
                store_start(&registry, service, start);
            }
            state.changes += 1;
            return if delay_refused { Err(refusal()) } else { Ok(()) };
        }
        match state.start.get_mut(&name) {
            Some(current) => {
                *current = match (delay_refused, *current) {
                    // As above. Without the registry, the flag is only what
                    // the stored start type says, so a service that was not
                    // delayed automatic reads as automatic.
                    (true, ServiceStart::AutomaticDelayed) => ServiceStart::AutomaticDelayed,
                    (true, _) => ServiceStart::Automatic,
                    (false, _) => start,
                };
                state.changes += 1;
                if delay_refused { Err(refusal()) } else { Ok(()) }
            }
            None => Err(OsError::new(OsErrorKind::NotFound, context, 1060)),
        }
    }
}

/// One plan of [`FakePowerOptions`].
struct FakePlan {
    guid: String,
    name: String,
    /// Values by (subgroup, setting).
    values: BTreeMap<(String, String), PowerValues>,
}

/// A read of [`FakePowerOptions`] that can be made to fail, to arrange a
/// machine Windows won't answer on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerRead {
    /// [`PowerOptions::plans`].
    Plans,
    /// [`PowerOptions::active_plan`].
    ActivePlan,
    /// [`PowerOptions::hibernation`].
    Hibernation,
    /// [`PowerOptions::fast_startup`].
    FastStartup,
}

#[derive(Default)]
struct PowerOptionsState {
    /// Plans in listing order.
    plans: Vec<FakePlan>,
    active: String,
    on_battery: bool,
    hardware: syspilot_proto::power::PowerHardware,
    hibernation: bool,
    fast_startup: bool,
    /// Plans created so far, to number the next GUID.
    created: u32,
    /// Writes made through the trait, to prove that nothing was written.
    writes: usize,
    /// Calls of [`PowerOptions::plans`], failed ones too.
    listings: usize,
    /// The reads that fail.
    failing: Vec<PowerRead>,
    /// The (plan, subgroup, setting) whose [`PowerOptions::read_value`] fails.
    failing_values: Vec<(String, String, String)>,
    /// Whether activating a plan is refused.
    activation_refused: bool,
    /// Whether adding, renaming and removing a plan is refused.
    plan_changes_refused: bool,
    /// A plan that goes away once the plans have been listed again.
    deleted_after_listing: Option<String>,
}

impl PowerOptionsState {
    /// The error of `read` if it was made to fail. `context` is what the
    /// read was doing, as the Windows implementation words it.
    fn check_read(&self, read: PowerRead, context: &str) -> Result<(), OsError> {
        if self.failing.contains(&read) {
            return Err(OsError::new(OsErrorKind::AccessDenied, context, 5));
        }
        Ok(())
    }

    fn plan_mut(
        &mut self,
        plan: &str,
        context: impl FnOnce() -> String,
    ) -> Result<&mut FakePlan, OsError> {
        self.plans
            .iter_mut()
            .find(|candidate| candidate.guid == plan)
            .ok_or_else(|| OsError::new(OsErrorKind::NotFound, context(), 2))
    }
}

/// In-memory power options: plans with their values, the active plan, the
/// power source and the machine-wide switches.
#[derive(Clone, Default)]
pub struct FakePowerOptions(Arc<Mutex<PowerOptionsState>>);

impl FakePowerOptions {
    /// Adds a plan, or replaces its name, as if Windows had it.
    pub fn add_plan(&self, guid: &str, name: &str) {
        let mut state = lock(&self.0);
        match state.plans.iter_mut().find(|plan| plan.guid == guid) {
            Some(plan) => plan.name = name.to_owned(),
            None => state.plans.push(FakePlan {
                guid: guid.to_owned(),
                name: name.to_owned(),
                values: BTreeMap::new(),
            }),
        }
        if state.active.is_empty() {
            state.active = guid.to_owned();
        }
    }

    /// Sets a value in a plan as if another program wrote it. The plan must
    /// have been added.
    pub fn define(&self, plan: &str, subgroup: &str, setting: &str, values: PowerValues) {
        let mut state = lock(&self.0);
        if let Some(found) = state.plans.iter_mut().find(|found| found.guid == plan) {
            found.values.insert((subgroup.to_owned(), setting.to_owned()), values);
        }
    }

    /// Activates a plan as if another program did.
    pub fn activate_externally(&self, plan: &str) {
        lock(&self.0).active = plan.to_owned();
    }

    /// Plugs the PC in (`false`) or runs it on battery (`true`).
    pub fn set_on_battery(&self, on_battery: bool) {
        lock(&self.0).on_battery = on_battery;
    }

    /// Says what the machine has.
    pub fn set_hardware(&self, hardware: syspilot_proto::power::PowerHardware) {
        lock(&self.0).hardware = hardware;
    }

    /// Sets hibernation and fast startup as if another program did.
    pub fn set_switches_externally(&self, hibernation: bool, fast_startup: bool) {
        let mut state = lock(&self.0);
        state.hibernation = hibernation;
        state.fast_startup = fast_startup;
    }

    /// Makes `read` fail from now on, with access denied, while the rest of
    /// the options answer as before.
    pub fn fail_reads(&self, read: PowerRead) {
        let mut state = lock(&self.0);
        if !state.failing.contains(&read) {
            state.failing.push(read);
        }
    }

    /// Lets `read` work again after [`Self::fail_reads`], as when Windows
    /// answers once more.
    pub fn stop_failing_reads(&self, read: PowerRead) {
        lock(&self.0).failing.retain(|failing| *failing != read);
    }

    /// Makes activating a plan fail from now on, with access denied. A
    /// [`PowerOptions::write_value`] to the active plan stores its values and
    /// then fails, as Windows does when `PowerSetActiveScheme` refuses after
    /// the indexes were written; [`PowerOptions::set_active_plan`] changes
    /// nothing.
    pub fn fail_activation(&self) {
        lock(&self.0).activation_refused = true;
    }

    /// Makes [`PowerOptions::create_plan`], [`PowerOptions::rename_plan`] and
    /// [`PowerOptions::delete_plan`] fail from now on, with access denied and
    /// nothing changed.
    pub fn fail_plan_changes(&self) {
        lock(&self.0).plan_changes_refused = true;
    }

    /// Lets plans be activated again after [`Self::fail_activation`].
    pub fn stop_failing_activation(&self) {
        lock(&self.0).activation_refused = false;
    }

    /// Makes reading one setting of one plan fail from now on, with access
    /// denied, while the same setting of other plans and every other read
    /// answer as before. [`PowerRead`] can't say this: it fails a whole
    /// kind of read, and a broken plan fails one setting at a time.
    pub fn fail_value_reads(&self, plan: &str, subgroup: &str, setting: &str) {
        let key = (plan.to_owned(), subgroup.to_owned(), setting.to_owned());
        let mut state = lock(&self.0);
        if !state.failing_values.contains(&key) {
            state.failing_values.push(key);
        }
    }

    /// Deletes `plan` right after the next listing, as another program can
    /// while a pass works through the plans.
    pub fn delete_after_next_listing(&self, plan: &str) {
        lock(&self.0).deleted_after_listing = Some(plan.to_owned());
    }

    /// The values of a setting in a plan.
    pub fn value(&self, plan: &str, subgroup: &str, setting: &str) -> Option<PowerValues> {
        let state = lock(&self.0);
        let found = state.plans.iter().find(|found| found.guid == plan)?;
        found.values.get(&(subgroup.to_owned(), setting.to_owned())).copied()
    }

    /// Writes made through [`PowerOptions`].
    pub fn writes(&self) -> usize {
        lock(&self.0).writes
    }

    /// How often the plans were listed through [`PowerOptions::plans`].
    pub fn listings(&self) -> usize {
        lock(&self.0).listings
    }
}

impl PowerOptions for FakePowerOptions {
    fn plans(&self) -> Result<Vec<crate::os::PowerPlan>, OsError> {
        let mut state = lock(&self.0);
        state.listings += 1;
        state.check_read(PowerRead::Plans, "list the power plans")?;
        let listed = state
            .plans
            .iter()
            .map(|plan| crate::os::PowerPlan { guid: plan.guid.clone(), name: plan.name.clone() })
            .collect();
        if let Some(deleted) = state.deleted_after_listing.take() {
            state.plans.retain(|plan| plan.guid != deleted);
        }
        Ok(listed)
    }

    fn active_plan(&self) -> Result<String, OsError> {
        let state = lock(&self.0);
        state.check_read(PowerRead::ActivePlan, "read the active power plan")?;
        Ok(state.active.clone())
    }

    fn set_active_plan(&self, plan: &str) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        state.plan_mut(plan, || format!("activate power plan {plan}"))?;
        if state.activation_refused {
            return Err(OsError::new(
                OsErrorKind::AccessDenied,
                format!("activate power plan {plan}"),
                5,
            ));
        }
        state.active = plan.to_owned();
        state.writes += 1;
        Ok(())
    }

    fn read_value(
        &self,
        plan: &str,
        subgroup: &str,
        setting: &str,
    ) -> Result<Option<PowerValues>, OsError> {
        let mut state = lock(&self.0);
        let key = (plan.to_owned(), subgroup.to_owned(), setting.to_owned());
        if state.failing_values.contains(&key) {
            // Worded as the Windows implementation words it.
            let context = format!("read power setting {subgroup}/{setting}");
            return Err(OsError::new(OsErrorKind::AccessDenied, context, 5));
        }
        let found = state.plan_mut(plan, || format!("read power plan {plan}"))?;
        Ok(found.values.get(&(subgroup.to_owned(), setting.to_owned())).copied())
    }

    fn write_value(
        &self,
        plan: &str,
        subgroup: &str,
        setting: &str,
        ac: Option<u32>,
        dc: Option<u32>,
    ) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        let context = || format!("write power setting {subgroup}/{setting} of {plan}");
        let found = state.plan_mut(plan, context)?;
        let Some(values) = found.values.get_mut(&(subgroup.to_owned(), setting.to_owned())) else {
            return Err(OsError::new(OsErrorKind::NotFound, context(), 2));
        };
        values.ac = ac.unwrap_or(values.ac);
        values.dc = dc.unwrap_or(values.dc);
        state.writes += 1;
        // As the Windows implementation does, the values are written first
        // and the active plan is read after, to decide on activation. A read
        // that fails is reported with the values already in place.
        state.check_read(PowerRead::ActivePlan, "read the active power plan")?;
        // Activation comes last and only the active plan needs it, so a
        // refusal leaves the values written.
        if state.activation_refused && state.active == plan {
            return Err(OsError::new(OsErrorKind::AccessDenied, context(), 5));
        }
        Ok(())
    }

    fn create_plan(&self, from: &str, name: &str) -> Result<String, OsError> {
        let mut state = lock(&self.0);
        if state.plan_changes_refused {
            let context = format!("copy power plan {from}");
            return Err(OsError::new(OsErrorKind::AccessDenied, context, 5));
        }
        let values = state.plan_mut(from, || format!("copy power plan {from}"))?.values.clone();
        state.created += 1;
        let guid = format!("00000000-0000-4000-8000-{:012x}", state.created);
        state.plans.push(FakePlan { guid: guid.clone(), name: name.to_owned(), values });
        state.writes += 1;
        Ok(guid)
    }

    fn rename_plan(&self, plan: &str, name: &str) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        if state.plan_changes_refused {
            let context = format!("rename power plan {plan}");
            return Err(OsError::new(OsErrorKind::AccessDenied, context, 5));
        }
        state.plan_mut(plan, || format!("rename power plan {plan}"))?.name = name.to_owned();
        state.writes += 1;
        Ok(())
    }

    fn delete_plan(&self, plan: &str) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        let context = format!("delete power plan {plan}");
        if state.plan_changes_refused || state.active == plan {
            // Windows refuses to delete the active plan with access denied.
            return Err(OsError::new(OsErrorKind::AccessDenied, context, 5));
        }
        state.plan_mut(plan, || context.clone())?;
        state.plans.retain(|kept| kept.guid != plan);
        state.writes += 1;
        Ok(())
    }

    fn on_battery(&self) -> bool {
        lock(&self.0).on_battery
    }

    fn hardware(&self) -> syspilot_proto::power::PowerHardware {
        lock(&self.0).hardware
    }

    fn hibernation(&self) -> Result<bool, OsError> {
        let state = lock(&self.0);
        state.check_read(PowerRead::Hibernation, "read the power capabilities")?;
        Ok(state.hibernation)
    }

    fn set_hibernation(&self, on: bool) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        state.hibernation = on;
        state.writes += 1;
        Ok(())
    }

    fn fast_startup(&self) -> Result<bool, OsError> {
        let state = lock(&self.0);
        state.check_read(PowerRead::FastStartup, "read the fast startup value")?;
        Ok(state.fast_startup)
    }

    fn set_fast_startup(&self, on: bool) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        state.fast_startup = on;
        state.writes += 1;
        Ok(())
    }
}

/// One command the engine ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedCommand {
    /// The command line.
    pub command: CommandLine,
    /// The account it ran under.
    pub run_as: RunAs,
    /// The SID of the user it ran as, for [`Launcher::run_as_user`].
    pub user: Option<String>,
    /// The timeout it was given.
    pub timeout: Duration,
}

type ScriptedOutput = Result<(i32, Vec<u8>), OsError>;

#[derive(Default)]
struct LauncherState {
    results: HashMap<String, VecDeque<Result<i32, OsError>>>,
    outputs: HashMap<String, VecDeque<ScriptedOutput>>,
    launched: Vec<LaunchedCommand>,
}

impl LauncherState {
    /// Records one run and takes its scripted result (success when none).
    fn record(
        &mut self,
        command: &CommandLine,
        run_as: RunAs,
        user: Option<&str>,
        timeout: Duration,
    ) -> Result<i32, OsError> {
        self.launched.push(LaunchedCommand {
            command: command.clone(),
            run_as,
            user: user.map(str::to_owned),
            timeout,
        });
        self.results.get_mut(&command.program).and_then(VecDeque::pop_front).unwrap_or(Ok(0))
    }

    /// Records one output run and takes its scripted result (exit 0 with
    /// empty output when none).
    fn record_output(
        &mut self,
        command: &CommandLine,
        run_as: RunAs,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<(i32, Vec<u8>), OsError> {
        self.launched.push(LaunchedCommand {
            command: command.clone(),
            run_as,
            user: None,
            timeout,
        });
        match self.outputs.get_mut(&command.program).and_then(VecDeque::pop_front) {
            Some(Ok((code, mut bytes))) => {
                bytes.truncate(max_bytes);
                Ok((code, bytes))
            }
            Some(Err(error)) => Err(error),
            None => Ok((0, Vec::new())),
        }
    }
}

/// A launcher that records commands and returns scripted exit codes.
/// Unscripted programs exit with 0. A [`RunAs::User`] run with no one signed
/// in, and a [`Launcher::run_as_user`] for a user who is not signed in, are
/// [`OsErrorKind::NotFound`] and are not recorded, as in
/// [`Launcher::run`]; [`FakeLauncher::default`] knows no one, and
/// [`FakeOs`] gives its launcher its own [`FakeSessions`].
#[derive(Clone, Default)]
pub struct FakeLauncher {
    state: Arc<Mutex<LauncherState>>,
    sessions: FakeSessions,
}

impl FakeLauncher {
    /// A launcher that asks `sessions` who is signed in.
    pub fn with_sessions(sessions: FakeSessions) -> Self {
        Self { state: Arc::default(), sessions }
    }

    /// Queues the result of the next run of `program`.
    pub fn script(&self, program: &str, result: Result<i32, OsError>) {
        lock(&self.state).results.entry(program.to_owned()).or_default().push_back(result);
    }

    /// Queues the result of the next [`Launcher::run_output`] of `program`.
    pub fn script_output(&self, program: &str, result: Result<(i32, Vec<u8>), OsError>) {
        lock(&self.state).outputs.entry(program.to_owned()).or_default().push_back(result);
    }

    /// Every command run so far, in order.
    pub fn launched(&self) -> Vec<LaunchedCommand> {
        lock(&self.state).launched.clone()
    }
}

/// Worded as the Windows implementation words it.
fn no_user() -> OsError {
    OsError::new(OsErrorKind::NotFound, "run as user: no user is logged on", 0)
}

impl Launcher for FakeLauncher {
    fn run(&self, command: &CommandLine, run_as: RunAs, timeout: Duration) -> Result<i32, OsError> {
        if run_as == RunAs::User && self.sessions.interactive_user_sids().is_empty() {
            return Err(no_user());
        }
        lock(&self.state).record(command, run_as, None, timeout)
    }

    fn run_as_user(
        &self,
        sid: &str,
        command: &CommandLine,
        timeout: Duration,
    ) -> Result<i32, OsError> {
        let signed_in = self
            .sessions
            .interactive_user_sids()
            .iter()
            .any(|signed_in| signed_in.eq_ignore_ascii_case(sid));
        if !signed_in {
            // Worded as the Windows implementation words it.
            return Err(OsError::new(
                OsErrorKind::NotFound,
                format!("run as user {sid}: not logged on"),
                0,
            ));
        }
        lock(&self.state).record(command, RunAs::User, Some(sid), timeout)
    }

    fn run_output(
        &self,
        command: &CommandLine,
        run_as: RunAs,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<(i32, Vec<u8>), OsError> {
        if run_as == RunAs::User && self.sessions.interactive_user_sids().is_empty() {
            return Err(no_user());
        }
        lock(&self.state).record_output(command, run_as, timeout, max_bytes)
    }
}

/// What [`FakeTimeAndLanguage`] can be told to fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegionPart {
    /// Reading or setting the time zone.
    TimeZone,
    /// Reading or setting the automatic time zone.
    AutoTimeZone,
    /// Reading or setting the automatic time.
    AutoTime,
    /// Reading a user's language settings.
    User,
}

struct TimeAndLanguageState {
    time_zone: String,
    auto_time_zone: bool,
    auto_time: bool,
    /// The language settings of signed-in users, by upper-case SID.
    users: HashMap<String, UserLanguageSettings>,
    /// The time zones Windows lists, by ID.
    time_zones: Vec<String>,
    display_languages: Vec<String>,
    /// Whether a sync is refused as too large a correction.
    refusing_corrections: bool,
    failing: std::collections::HashSet<RegionPart>,
    /// How many more writes of the automatic time zone succeed before they
    /// fail, while reads keep working. `None` for no limit.
    auto_time_zone_writes_left: Option<usize>,
    writes: usize,
}

impl TimeAndLanguageState {
    fn check(&self, part: RegionPart, context: &str) -> Result<(), OsError> {
        if self.failing.contains(&part) {
            return Err(OsError::new(OsErrorKind::Other, context, 1));
        }
        Ok(())
    }
}

/// Time settings and signed-in users' language settings, in memory. Starts
/// in UTC, with the clock set automatically and the time zone not, and no
/// one signed in. Lists three time zones (Brasilia, UTC and western Europe)
/// and English and Portuguese as display languages.
#[derive(Clone)]
pub struct FakeTimeAndLanguage(Arc<Mutex<TimeAndLanguageState>>);

impl Default for FakeTimeAndLanguage {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(TimeAndLanguageState {
            time_zone: "UTC".into(),
            auto_time_zone: false,
            auto_time: true,
            users: HashMap::new(),
            time_zones: ["E. South America Standard Time", "UTC", "W. Europe Standard Time"]
                .map(str::to_owned)
                .to_vec(),
            display_languages: vec!["en-US".into(), "pt-BR".into()],
            refusing_corrections: false,
            failing: std::collections::HashSet::new(),
            auto_time_zone_writes_left: None,
            writes: 0,
        })))
    }
}

impl FakeTimeAndLanguage {
    /// Changes the time settings as something other than the engine would.
    pub fn set_time_externally(&self, time_zone: &str, auto_time_zone: bool, auto_time: bool) {
        let mut state = lock(&self.0);
        state.time_zone = time_zone.to_owned();
        state.auto_time_zone = auto_time_zone;
        state.auto_time = auto_time;
    }

    /// Signs a user in with `settings`, or changes the settings of one who
    /// is, as the user or a program would.
    pub fn set_user_externally(&self, sid: &str, settings: UserLanguageSettings) {
        lock(&self.0).users.insert(sid.to_ascii_uppercase(), settings);
    }

    /// Signs a user out: their hive is no longer loaded.
    pub fn sign_out(&self, sid: &str) {
        lock(&self.0).users.remove(&sid.to_ascii_uppercase());
    }

    /// The settings of a signed-in user.
    pub fn user(&self, sid: &str) -> Option<UserLanguageSettings> {
        lock(&self.0).users.get(&sid.to_ascii_uppercase()).cloned()
    }

    /// The time zone now.
    pub fn current_time_zone(&self) -> String {
        lock(&self.0).time_zone.clone()
    }

    /// Makes reads and writes of `part` fail until [`Self::stop_failing`].
    pub fn fail(&self, part: RegionPart) {
        lock(&self.0).failing.insert(part);
    }

    /// Lets `part` work again.
    pub fn stop_failing(&self, part: RegionPart) {
        lock(&self.0).failing.remove(&part);
    }

    /// Lets `allowed` more writes of the automatic time zone succeed and
    /// fails the ones after, while reading it keeps working: the setting that
    /// turned off and can't be turned back on.
    pub fn fail_auto_time_zone_writes_after(&self, allowed: usize) {
        lock(&self.0).auto_time_zone_writes_left = Some(allowed);
    }

    /// How many time settings were written through the trait.
    pub fn writes(&self) -> usize {
        lock(&self.0).writes
    }

    /// Has the Windows Time service refuse (or accept again) corrections
    /// larger than its limit, as after a BIOS reset.
    pub fn refuse_corrections(&self, refusing: bool) {
        lock(&self.0).refusing_corrections = refusing;
    }
}

impl TimeAndLanguage for FakeTimeAndLanguage {
    fn time_zone(&self) -> Result<String, OsError> {
        let state = lock(&self.0);
        state.check(RegionPart::TimeZone, "read the time zone")?;
        Ok(state.time_zone.clone())
    }

    fn set_time_zone(&self, id: &str) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        let context = format!("set the time zone to {id}");
        state.check(RegionPart::TimeZone, &context)?;
        if !state.time_zones.iter().any(|zone| zone == id) {
            return Err(OsError::new(OsErrorKind::NotFound, context, 2));
        }
        state.time_zone = id.to_owned();
        state.writes += 1;
        Ok(())
    }

    fn auto_time_zone(&self) -> Result<bool, OsError> {
        let state = lock(&self.0);
        state.check(RegionPart::AutoTimeZone, "read service tzautoupdate")?;
        Ok(state.auto_time_zone)
    }

    fn set_auto_time_zone(&self, on: bool) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        state.check(RegionPart::AutoTimeZone, "configure service tzautoupdate")?;
        if let Some(left) = state.auto_time_zone_writes_left.as_mut() {
            if *left == 0 {
                return Err(OsError::new(OsErrorKind::Other, "configure service tzautoupdate", 1));
            }
            *left -= 1;
        }
        state.auto_time_zone = on;
        state.writes += 1;
        Ok(())
    }

    fn auto_time(&self) -> Result<bool, OsError> {
        let state = lock(&self.0);
        state.check(RegionPart::AutoTime, "read the time source")?;
        Ok(state.auto_time)
    }

    fn set_auto_time(&self, on: bool) -> Result<(), OsError> {
        let mut state = lock(&self.0);
        state.check(RegionPart::AutoTime, "write the time source")?;
        state.auto_time = on;
        state.writes += 1;
        Ok(())
    }

    fn user_settings(&self, sid: &str) -> Result<UserLanguageSettings, OsError> {
        let state = lock(&self.0);
        let context = format!("read the language settings of {sid}");
        state.check(RegionPart::User, &context)?;
        state
            .users
            .get(&sid.to_ascii_uppercase())
            .cloned()
            .ok_or_else(|| OsError::new(OsErrorKind::NotFound, context, 2))
    }

    fn display_languages(&self) -> Vec<String> {
        lock(&self.0).display_languages.clone()
    }

    fn correction_refused(&self) -> Result<bool, OsError> {
        let state = lock(&self.0);
        state.check(RegionPart::AutoTime, "read the Windows Time service's events")?;
        Ok(state.refusing_corrections)
    }
}

/// A settable list of sessions with a user logged on.
#[derive(Clone, Default)]
pub struct FakeSessions(Arc<Mutex<Vec<(u32, String)>>>);

impl FakeSessions {
    /// Replaces the sessions with one for each of `sids`, numbered from 1 in
    /// the order given.
    pub fn set(&self, sids: &[&str]) {
        let numbered = (1..).zip(sids).map(|(session, sid)| (session, (*sid).to_owned()));
        *lock(&self.0) = numbered.collect();
    }

    /// Lists session `session` with `sid` logged on, replacing what it listed.
    /// The list keeps a session until [`FakeSessions::close`], as Windows may
    /// keep one that is logging off.
    pub fn open(&self, session: u32, sid: &str) {
        let mut sessions = lock(&self.0);
        sessions.retain(|(listed, _)| *listed != session);
        sessions.push((session, sid.to_owned()));
    }

    /// Drops session `session` from the list.
    pub fn close(&self, session: u32) {
        lock(&self.0).retain(|(listed, _)| *listed != session);
    }
}

impl Sessions for FakeSessions {
    fn interactive_sessions(&self) -> Vec<(u32, String)> {
        lock(&self.0).clone()
    }
}

/// A clock that only moves when told to.
#[derive(Clone)]
pub struct FakeClock(Arc<Mutex<Duration>>);

impl FakeClock {
    /// Wall-clock time at monotonic zero.
    pub const EPOCH_UNIX_SECS: u64 = 1_800_000_000;

    /// Moves time forward.
    pub fn advance(&self, by: Duration) {
        *lock(&self.0) += by;
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Duration::ZERO)))
    }
}

impl Clock for FakeClock {
    fn monotonic(&self) -> Duration {
        *lock(&self.0)
    }

    fn unix_secs(&self) -> u64 {
        Self::EPOCH_UNIX_SECS + lock(&self.0).as_secs()
    }
}

/// A complete fake operating system.
#[derive(Clone)]
pub struct FakeOs {
    /// The registry.
    pub registry: FakeRegistry,
    /// The services.
    pub services: FakeServices,
    /// The power plans and settings.
    pub power: FakePowerOptions,
    /// The command launcher.
    pub launcher: FakeLauncher,
    /// The logged-on users.
    pub sessions: FakeSessions,
    /// The clock.
    pub clock: FakeClock,
}

impl Default for FakeOs {
    fn default() -> Self {
        // The launcher and the tests share one list of signed-in users.
        let sessions = FakeSessions::default();
        Self {
            registry: FakeRegistry::default(),
            services: FakeServices::default(),
            power: FakePowerOptions::default(),
            launcher: FakeLauncher::with_sessions(sessions.clone()),
            sessions,
            clock: FakeClock::default(),
        }
    }
}

impl FakeOs {
    /// An [`Os`] whose parts share state with `self`.
    pub fn os(&self) -> Os {
        Os {
            registry: Box::new(self.registry.clone()),
            services: Box::new(self.services.clone()),
            power: Box::new(self.power.clone()),
            launcher: Box::new(self.launcher.clone()),
            sessions: Box::new(self.sessions.clone()),
            clock: Box::new(self.clock.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fake_time_and_language_knows_users_by_sid_and_refuses_unlisted_zones() {
        let system = FakeTimeAndLanguage::default();
        let sid = "S-1-5-21-1-2-3-1001";
        assert_eq!(
            system.user_settings(sid).map_err(|error| error.kind),
            Err(OsErrorKind::NotFound),
            "(signed out): expected NotFound"
        );
        let settings = UserLanguageSettings { format: Some("pt-BR".into()), ..Default::default() };
        system.set_user_externally(sid, settings.clone());
        assert_eq!(
            system.user_settings(&sid.to_ascii_lowercase()),
            Ok(settings),
            "(lower-case SID): expected the settings of the same user"
        );
        system.sign_out(sid);
        assert!(system.user(sid).is_none(), "(signed out): expected no settings");

        let refused = system.set_time_zone("Mars Standard Time").unwrap_err();
        assert_eq!(
            refused.kind,
            OsErrorKind::NotFound,
            "(unlisted zone): expected NotFound | received: {refused}"
        );
        system.set_time_zone("W. Europe Standard Time").unwrap();
        system.set_auto_time(false).unwrap();
        assert_eq!(
            system.current_time_zone(),
            "W. Europe Standard Time",
            "(time zone): expected the one set"
        );
        assert_eq!(
            (system.auto_time(), system.writes()),
            (Ok(false), 2),
            "(automatic time and writes): expected it off after two writes"
        );

        system.fail(RegionPart::AutoTimeZone);
        assert_eq!(
            system.auto_time_zone().map_err(|error| error.kind),
            Err(OsErrorKind::Other),
            "(failing automatic time zone): expected the read to fail"
        );
        system.stop_failing(RegionPart::AutoTimeZone);
        assert_eq!(
            system.auto_time_zone(),
            Ok(false),
            "(automatic time zone): expected it read again once it stops failing"
        );
        assert_eq!(
            system.display_languages(),
            ["en-US", "pt-BR"],
            "(display languages): expected the installed ones"
        );
    }

    #[test]
    fn automatic_time_zone_writes_fail_after_the_allowed_ones_and_reads_keep_working() {
        let system = FakeTimeAndLanguage::default();
        system.fail_auto_time_zone_writes_after(1);

        system.set_auto_time_zone(true).unwrap();
        let second = system.set_auto_time_zone(false).map_err(|error| error.kind);
        assert_eq!(
            second,
            Err(OsErrorKind::Other),
            "(second write of the automatic time zone): expected it to fail"
        );
        assert_eq!(
            (system.auto_time_zone(), system.writes()),
            (Ok(true), 1),
            "(automatic time zone and writes): expected the first write kept, read still working"
        );
    }

    #[test]
    fn registry_paths_and_names_are_case_insensitive() {
        let registry = FakeRegistry::default();
        registry
            .write(&Hive::Machine, r"SOFTWARE\Test", "Value", &RegValue::from_dword(1))
            .unwrap();
        assert_eq!(
            registry.read(&Hive::Machine, r"software\TEST", "VALUE").unwrap(),
            Some(RegValue::from_dword(1))
        );
    }

    #[test]
    fn writing_creates_parent_keys() {
        let registry = FakeRegistry::default();
        registry.write(&Hive::Machine, r"A\B\C", "v", &RegValue::from_dword(1)).unwrap();
        for key in ["A", r"A\B", r"A\B\C"] {
            assert!(registry.key_exists(&Hive::Machine, key).unwrap(), "{key}");
        }
    }

    #[test]
    fn only_empty_leaf_keys_are_deleted() {
        let registry = FakeRegistry::default();
        registry.write(&Hive::Machine, r"A\B", "v", &RegValue::from_dword(1)).unwrap();
        assert!(!registry.delete_key_if_empty(&Hive::Machine, "A").unwrap(), "has a subkey");
        assert!(!registry.delete_key_if_empty(&Hive::Machine, r"A\B").unwrap(), "has a value");
        registry.delete_value(&Hive::Machine, r"A\B", "v").unwrap();
        assert!(registry.delete_key_if_empty(&Hive::Machine, r"A\B").unwrap());
        assert!(registry.delete_key_if_empty(&Hive::Machine, "A").unwrap());
        assert!(!registry.delete_key_if_empty(&Hive::Machine, "A").unwrap(), "already gone");
    }

    #[test]
    fn deleting_a_protected_key_is_refused_only_when_it_is_empty() {
        let registry = FakeRegistry::default();
        let hive = Hive::Machine;
        let protected = r"SOFTWARE\Protected";
        registry.write(&hive, r"SOFTWARE\Protected\Child", "v", &RegValue::from_dword(1)).unwrap();
        registry.write(&hive, r"SOFTWARE\Protected\Holder", "v", &RegValue::from_dword(1)).unwrap();
        registry.create_key(&hive, r"SOFTWARE\Protected\Empty");
        registry.protect(&hive, protected);
        let outcome =
            |key: &str| registry.delete_key_if_empty(&hive, key).map_err(|error| error.kind);

        assert_eq!(
            outcome(r"SOFTWARE\Protected\Missing"),
            Ok(false),
            "(missing key below a protected key): expected Ok(false), as Windows reports it"
        );
        assert_eq!(
            outcome(protected),
            Ok(false),
            "(protected key with subkeys): expected Ok(false), as Windows reports it"
        );
        assert_eq!(
            outcome(r"SOFTWARE\Protected\Holder"),
            Ok(false),
            "(protected key with a value): expected Ok(false), as Windows reports it"
        );
        assert_eq!(
            outcome(r"SOFTWARE\Protected\Empty"),
            Err(OsErrorKind::AccessDenied),
            "(protected empty key): expected access denied"
        );
        assert!(
            registry.has_key(&hive, r"SOFTWARE\Protected\Empty"),
            "(refused delete): expected the key kept"
        );
    }

    #[test]
    fn engine_reads_count_registry_reads_and_not_the_assertion_helper() {
        let registry = FakeRegistry::default();
        let hive = Hive::Machine;
        registry.set_external(&hive, r"SOFTWARE\Counted", "v", Some(RegValue::from_dword(1)));
        let _ = registry.value(&hive, r"SOFTWARE\Counted", "v");
        assert_eq!(registry.engine_reads(), 0, "(reads after an assertion read): expected none");
        registry.read(&hive, r"SOFTWARE\Counted", "v").unwrap();
        registry.read(&hive, r"SOFTWARE\Counted", "missing").unwrap();
        assert_eq!(registry.engine_reads(), 2, "(reads after two engine reads): expected 2");
    }

    #[test]
    fn protected_key_refuses_writes() {
        let registry = FakeRegistry::default();
        registry.protect(&Hive::Machine, r"SOFTWARE\Protected");
        let error = registry
            .write(&Hive::Machine, r"SOFTWARE\Protected", "v", &RegValue::from_dword(1))
            .unwrap_err();
        assert_eq!(error.kind, OsErrorKind::AccessDenied);
        assert_eq!(registry.engine_writes(), 0);
    }

    #[test]
    fn a_protected_key_protects_what_lies_under_it_in_all_three_changes() {
        let registry = FakeRegistry::default();
        let hive = Hive::Machine;
        registry.write(&hive, r"SOFTWARE\Protected\Child", "v", &RegValue::from_dword(1)).unwrap();
        registry.delete_value(&hive, r"SOFTWARE\Protected\Child", "v").unwrap();
        registry.create_key(&hive, r"SOFTWARE\Protected\Empty");
        registry.create_key(&hive, r"SOFTWARE\ProtectedSibling");
        let writes_before = registry.engine_writes();
        registry.protect(&hive, r"software\protected");

        let failure_of = |result: Result<(), OsError>| result.map_err(|error| error.kind);
        let failure_of_bool = |result: Result<bool, OsError>| result.map_err(|error| error.kind);
        assert_eq!(
            failure_of(registry.write(
                &hive,
                r"SOFTWARE\Protected\Child",
                "v",
                &RegValue::from_dword(2)
            )),
            Err(OsErrorKind::AccessDenied),
            "(write below a protected key): expected access denied"
        );
        assert_eq!(
            failure_of(registry.delete_value(&hive, r"SOFTWARE\Protected\Child", "v")),
            Err(OsErrorKind::AccessDenied),
            "(delete value below a protected key): expected access denied"
        );
        assert_eq!(
            failure_of_bool(registry.delete_key_if_empty(&hive, r"SOFTWARE\Protected\Empty")),
            Err(OsErrorKind::AccessDenied),
            "(delete empty key below a protected key): expected access denied"
        );
        assert!(
            registry.has_key(&hive, r"SOFTWARE\Protected\Empty"),
            "(refused delete): expected the key kept"
        );

        // A key that only shares the name's start, and another hive, are free.
        assert_eq!(
            failure_of(registry.write(
                &hive,
                r"SOFTWARE\ProtectedSibling",
                "v",
                &RegValue::from_dword(3)
            )),
            Ok(()),
            "(write to a sibling that shares the prefix): expected it allowed"
        );
        let user = Hive::User("S-1-5-21-1".into());
        assert_eq!(
            failure_of(registry.write(&user, r"SOFTWARE\Protected", "v", &RegValue::from_dword(4))),
            Ok(()),
            "(write to the same path in another hive): expected it allowed"
        );
        assert_eq!(
            registry.engine_writes() - writes_before,
            2,
            "(refused changes): expected only the two allowed writes counted"
        );
    }

    #[test]
    fn contested_value_snaps_back_and_notifies() {
        let registry = FakeRegistry::default();
        registry.contest(&Hive::Machine, "K", "v", Some(RegValue::from_dword(9)));
        registry.write(&Hive::Machine, "K", "v", &RegValue::from_dword(1)).unwrap();
        assert_eq!(registry.value(&Hive::Machine, "K", "v"), Some(RegValue::from_dword(9)));
        assert_eq!(registry.take_notification(), Some((Hive::Machine, "k".into())));
    }

    #[test]
    fn hives_are_separate() {
        let registry = FakeRegistry::default();
        registry
            .write(&Hive::User("S-1-5-21-1".into()), "K", "v", &RegValue::from_dword(1))
            .unwrap();
        assert_eq!(registry.value(&Hive::User("S-1-5-21-2".into()), "K", "v"), None);
        assert_eq!(registry.value(&Hive::Machine, "K", "v"), None);
    }

    #[test]
    fn services_report_missing_and_protected() {
        let services = FakeServices::default();
        assert_eq!(services.start_type("Nope").unwrap(), None);
        assert_eq!(
            services.set_start_type("Nope", ServiceStart::Disabled).unwrap_err().kind,
            OsErrorKind::NotFound
        );
        services.install("WinDefend", ServiceStart::Automatic);
        services.protect("windefend");
        assert_eq!(
            services.set_start_type("WinDefend", ServiceStart::Disabled).unwrap_err().kind,
            OsErrorKind::AccessDenied
        );
    }

    #[test]
    fn linked_services_keep_their_start_type_in_the_registry_as_windows_does() {
        let registry = FakeRegistry::default();
        let services = FakeServices::default();
        services.install("Early", ServiceStart::Manual);
        services.link_to(&registry);
        services.install("Spooler", ServiceStart::AutomaticDelayed);
        let key = r"SYSTEM\CurrentControlSet\Services\Spooler";
        let read = |service: &str, name: &str| {
            registry.value(
                &Hive::Machine,
                &format!(r"SYSTEM\CurrentControlSet\Services\{service}"),
                name,
            )
        };
        assert_eq!(read("Early", "Start"), Some(RegValue::from_dword(3)), "(moved on link)");
        assert_eq!(read("Spooler", "Start"), Some(RegValue::from_dword(2)), "(delayed: Start)");
        assert_eq!(read("Spooler", "DelayedAutostart"), Some(RegValue::from_dword(1)));

        // A registry write is a start type change, and the other way round.
        registry.set_external(&Hive::Machine, key, "Start", Some(RegValue::from_dword(4)));
        assert_eq!(services.start_type("Spooler").unwrap(), Some(ServiceStart::Disabled));
        services.set_start_type("Spooler", ServiceStart::Automatic).unwrap();
        assert_eq!(read("Spooler", "Start"), Some(RegValue::from_dword(2)), "(Start)");
        assert_eq!(
            read("Spooler", "DelayedAutostart"),
            Some(RegValue::from_dword(0)),
            "(automatic start): expected the delay cleared"
        );
        services.set_start_type("Spooler", ServiceStart::Manual).unwrap();
        assert_eq!(
            read("Spooler", "DelayedAutostart"),
            Some(RegValue::from_dword(0)),
            "(manual start): expected the delay left alone"
        );
        assert_eq!(
            services.set_start_type("Nope", ServiceStart::Disabled).unwrap_err().kind,
            OsErrorKind::NotFound,
            "(a service without a Start value): expected NotFound"
        );
        assert_eq!(services.start_type("Nope").unwrap(), None);
    }

    const PLAN: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";

    #[test]
    fn a_value_write_changes_only_the_named_plan_and_source() {
        let options = FakePowerOptions::default();
        let other = "a1841308-3541-4fab-bc81-f71556f20b4a";
        options.add_plan(PLAN, "Balanced");
        options.add_plan(other, "Power saver");
        for plan in [PLAN, other] {
            options.define(plan, "sub", "set", PowerValues { ac: 1, dc: 2 });
        }
        options.write_value(other, "sub", "set", Some(5), None).unwrap();
        assert_eq!(options.value(other, "sub", "set"), Some(PowerValues { ac: 5, dc: 2 }));
        assert_eq!(
            options.value(PLAN, "sub", "set"),
            Some(PowerValues { ac: 1, dc: 2 }),
            "(active plan): expected its values untouched by a write to another plan"
        );
    }

    #[test]
    fn a_copied_plan_starts_with_the_values_of_its_original() {
        let options = FakePowerOptions::default();
        options.add_plan(PLAN, "Balanced");
        options.define(PLAN, "sub", "set", PowerValues { ac: 600, dc: 300 });
        let copy = options.create_plan(PLAN, "Quiet").unwrap();
        assert_ne!(copy, PLAN);
        options.write_value(&copy, "sub", "set", None, Some(60)).unwrap();
        assert_eq!(options.value(&copy, "sub", "set"), Some(PowerValues { ac: 600, dc: 60 }));
        assert_eq!(
            options.value(PLAN, "sub", "set"),
            Some(PowerValues { ac: 600, dc: 300 }),
            "(original plan): expected its values untouched by the copy's write"
        );
        let names: Vec<String> = options.plans().unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Balanced", "Quiet"]);
    }

    #[test]
    fn the_plan_guids_of_the_fake_follow_its_plans_and_its_failing_listing() {
        let options = FakePowerOptions::default();
        options.add_plan(PLAN, "Balanced");
        let copy = options.create_plan(PLAN, "Quiet").unwrap();
        let guids = options.plan_guids();
        assert_eq!(
            guids.as_deref().ok(),
            Some(&[PLAN.to_owned(), copy][..]),
            "(plan GUIDs): expected the plans' GUIDs in order | received: {guids:?}"
        );
        options.fail_reads(PowerRead::Plans);
        assert_eq!(
            options.plan_guids().map(|_| ()).map_err(|error| error.kind),
            Err(OsErrorKind::AccessDenied),
            "(failing plans read): expected plan_guids to fail with access denied"
        );
    }

    #[test]
    fn the_active_plan_cannot_be_deleted_and_a_missing_one_is_not_found() {
        let options = FakePowerOptions::default();
        options.add_plan(PLAN, "Balanced");
        assert_eq!(options.delete_plan(PLAN).unwrap_err().kind, OsErrorKind::AccessDenied);
        let missing = "00000000-0000-0000-0000-000000000001";
        assert_eq!(options.delete_plan(missing).unwrap_err().kind, OsErrorKind::NotFound);
        assert_eq!(options.set_active_plan(missing).unwrap_err().kind, OsErrorKind::NotFound);
        assert_eq!(options.writes(), 0, "(failed calls): expected no write counted");
    }

    #[test]
    fn plan_changes_made_to_fail_are_refused_and_leave_the_plans_alone() {
        let options = FakePowerOptions::default();
        options.add_plan(PLAN, "Balanced");
        let spare = options.create_plan(PLAN, "Quiet").unwrap();
        let writes = options.writes();
        options.fail_plan_changes();
        let failures = [
            options.create_plan(PLAN, "Calm").map(|_| ()),
            options.rename_plan(&spare, "Calm"),
            options.delete_plan(&spare),
        ];
        for failure in failures {
            assert_eq!(
                failure.map_err(|error| error.kind),
                Err(OsErrorKind::AccessDenied),
                "(plan change after fail_plan_changes): expected access denied"
            );
        }
        let names: Vec<String> = options.plans().unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(
            names,
            ["Balanced", "Quiet"],
            "(plans after refused changes): expected as before"
        );
        assert_eq!(options.writes(), writes, "(refused changes): expected no write counted");
    }

    #[test]
    fn a_read_made_to_fail_is_refused_and_the_others_still_answer() {
        let options = FakePowerOptions::default();
        options.add_plan(PLAN, "Balanced");
        options.set_switches_externally(true, true);
        options.fail_reads(PowerRead::Hibernation);
        // Failing twice is the same as failing once.
        options.fail_reads(PowerRead::Hibernation);

        let error = options.hibernation().expect_err("(failing hibernation read): expected Err");
        assert_eq!(error.kind, OsErrorKind::AccessDenied, "(failing hibernation read): {error}");
        assert!(
            error.context.contains("power capabilities"),
            "(failing hibernation read): expected the read named | received: {:?}",
            error.context
        );
        assert_eq!(options.fast_startup().ok(), Some(true), "(fast startup): expected it read");
        assert_eq!(options.plans().map(|plans| plans.len()).ok(), Some(1), "(plans)");
        assert_eq!(options.active_plan().ok().as_deref(), Some(PLAN), "(active plan)");

        for read in [PowerRead::Plans, PowerRead::ActivePlan, PowerRead::FastStartup] {
            options.fail_reads(read);
        }
        let denied = Err(OsErrorKind::AccessDenied);
        assert_eq!(
            options.plans().map(|_| ()).map_err(|error| error.kind),
            denied,
            "(failing plans read): expected access denied"
        );
        assert_eq!(
            options.active_plan().map(|_| ()).map_err(|error| error.kind),
            denied,
            "(failing active plan read): expected access denied"
        );
        assert_eq!(
            options.fast_startup().map(|_| ()).map_err(|error| error.kind),
            denied,
            "(failing fast startup read): expected access denied"
        );
    }

    #[test]
    fn a_read_stopped_failing_answers_again_and_the_others_keep_failing() {
        let options = FakePowerOptions::default();
        options.add_plan(PLAN, "Balanced");
        options.fail_reads(PowerRead::ActivePlan);
        options.fail_reads(PowerRead::Hibernation);
        options.stop_failing_reads(PowerRead::ActivePlan);
        let active = options.active_plan();
        assert_eq!(
            active.as_deref().ok(),
            Some(PLAN),
            "(active plan read after stop): expected Ok({PLAN}) | received: {active:?}"
        );
        assert_eq!(
            options.hibernation().map_err(|error| error.kind),
            Err(OsErrorKind::AccessDenied),
            "(hibernation, still failing): expected access denied"
        );
    }

    #[test]
    fn a_value_read_made_to_fail_is_refused_for_that_plan_and_setting_only() {
        const OTHER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";
        let options = FakePowerOptions::default();
        for plan in [PLAN, OTHER] {
            options.add_plan(plan, "A plan");
            options.define(plan, "sub", "set", PowerValues { ac: 600, dc: 300 });
            options.define(plan, "sub", "other", PowerValues { ac: 1, dc: 2 });
        }
        options.fail_value_reads(PLAN, "sub", "set");
        // Failing twice is the same as failing once.
        options.fail_value_reads(PLAN, "sub", "set");

        let error = options
            .read_value(PLAN, "sub", "set")
            .expect_err("(failing value read): expected Err for the plan and setting asked");
        assert_eq!(error.kind, OsErrorKind::AccessDenied, "(failing value read): {error}");
        assert!(
            error.context.contains("sub/set"),
            "(failing value read): expected the setting named | received: {:?}",
            error.context
        );
        assert_eq!(
            options.read_value(OTHER, "sub", "set").unwrap(),
            Some(PowerValues { ac: 600, dc: 300 }),
            "(same setting, other plan): expected it read"
        );
        assert_eq!(
            options.read_value(PLAN, "sub", "other").unwrap(),
            Some(PowerValues { ac: 1, dc: 2 }),
            "(other setting, same plan): expected it read"
        );
        assert_eq!(
            options.value(PLAN, "sub", "set"),
            Some(PowerValues { ac: 600, dc: 300 }),
            "(failing value read): expected the stored value untouched"
        );
    }

    #[test]
    fn a_refused_activation_fails_a_write_to_the_active_plan_after_storing_its_values() {
        const OTHER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";
        let options = FakePowerOptions::default();
        for plan in [PLAN, OTHER] {
            options.add_plan(plan, "A plan");
            options.define(plan, "sub", "set", PowerValues { ac: 600, dc: 300 });
        }
        options.fail_activation();

        // The active plan is the first one added.
        let error = options
            .write_value(PLAN, "sub", "set", Some(1), None)
            .expect_err("(write to the active plan): expected the activation refused");
        assert_eq!(error.kind, OsErrorKind::AccessDenied, "(refused activation): {error}");
        assert_eq!(
            options.value(PLAN, "sub", "set"),
            Some(PowerValues { ac: 1, dc: 300 }),
            "(refused activation): expected the values written before it"
        );
        assert_eq!(options.write_value(OTHER, "sub", "set", Some(2), None), Ok(()));
        assert_eq!(
            options.set_active_plan(OTHER).map_err(|error| error.kind),
            Err(OsErrorKind::AccessDenied),
            "(activating a plan): expected it refused"
        );
        assert_eq!(options.active_plan().ok().as_deref(), Some(PLAN), "(refused): active plan");

        options.stop_failing_activation();
        assert_eq!(options.write_value(PLAN, "sub", "set", Some(3), None), Ok(()));
        assert_eq!(options.set_active_plan(OTHER), Ok(()));
    }

    #[test]
    fn an_unreadable_active_plan_fails_a_write_after_the_values_are_stored() {
        const OTHER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";
        let options = FakePowerOptions::default();
        for plan in [PLAN, OTHER] {
            options.add_plan(plan, "A plan");
            options.define(plan, "sub", "set", PowerValues { ac: 600, dc: 300 });
        }
        options.fail_reads(PowerRead::ActivePlan);

        // Windows can't tell whether the plan is the active one, so it can't
        // tell whether to activate it: the values are in, and the failure is
        // reported after them.
        let error = options
            .write_value(OTHER, "sub", "set", None, Some(7))
            .expect_err("(write with the active plan unreadable): expected the read failure");
        assert_eq!(error.kind, OsErrorKind::AccessDenied, "(unreadable active plan): {error}");
        assert!(
            error.context.contains("active power plan"),
            "(unreadable active plan): expected the read named | received: {:?}",
            error.context
        );
        assert_eq!(
            options.value(OTHER, "sub", "set"),
            Some(PowerValues { ac: 600, dc: 7 }),
            "(unreadable active plan): expected the values written before the read"
        );
    }

    #[test]
    fn a_refused_delayed_start_leaves_the_start_type_changed_for_an_automatic_start_only() {
        // With the start types in the fake's own map and in a linked registry.
        for linked in [false, true] {
            let services = FakeServices::default();
            if linked {
                services.link_to(&FakeRegistry::default());
            }
            services.install("Svc", ServiceStart::Disabled);
            services.refuse_delayed_start("Svc");

            assert_eq!(
                services.set_start_type("Svc", ServiceStart::Manual),
                Ok(()),
                "(manual start, linked: {linked}): expected no delayed-start flag to refuse"
            );
            let error = services
                .set_start_type("Svc", ServiceStart::AutomaticDelayed)
                .expect_err("(automatic start): expected the delayed-start flag refused");
            assert_eq!(
                error.kind,
                OsErrorKind::AccessDenied,
                "(refused, linked: {linked}): {error}"
            );
            // The flag keeps its old value: not delayed, so automatic.
            assert_eq!(
                services.start_type("Svc"),
                Ok(Some(ServiceStart::Automatic)),
                "(delayed start refused, linked: {linked}): expected an automatic start"
            );
            assert_eq!(services.engine_changes(), 2);

            // A service that was delayed already keeps the flag.
            services.install("Svc", ServiceStart::AutomaticDelayed);
            let _ = services.set_start_type("Svc", ServiceStart::Automatic);
            assert_eq!(
                services.start_type("Svc"),
                Ok(Some(ServiceStart::AutomaticDelayed)),
                "(automatic start refused on a delayed service, linked: {linked}): expected delayed"
            );
        }
    }

    #[test]
    fn sessions_are_numbered_opened_and_closed_and_users_are_listed_once() {
        let sessions = FakeSessions::default();
        sessions.set(&["S-1-5-21-2", "S-1-5-21-1"]);
        assert_eq!(
            sessions.interactive_sessions(),
            [(1, "S-1-5-21-2".to_owned()), (2, "S-1-5-21-1".to_owned())],
            "(set): expected sessions numbered from 1 in the order given"
        );

        sessions.open(7, "S-1-5-21-1");
        sessions.open(2, "S-1-5-21-3");
        assert_eq!(
            sessions.interactive_user_sids(),
            ["S-1-5-21-1", "S-1-5-21-2", "S-1-5-21-3"],
            "(open): expected the users sorted, the one with two sessions once"
        );

        sessions.close(1);
        sessions.close(99);
        assert_eq!(
            sessions.interactive_sessions(),
            [(7, "S-1-5-21-1".to_owned()), (2, "S-1-5-21-3".to_owned())],
            "(close): expected only session 1 gone"
        );
    }

    #[test]
    fn launcher_replays_scripted_results_then_succeeds() {
        let sessions = FakeSessions::default();
        sessions.set(&["S-1-5-21-1"]);
        let launcher = FakeLauncher::with_sessions(sessions);
        let command = CommandLine { program: r"C:\x.exe".into(), args: vec!["/a".into()] };
        launcher.script(r"C:\x.exe", Ok(3));
        let timeout = Duration::from_secs(5);
        assert_eq!(launcher.run(&command, RunAs::System, timeout), Ok(3));
        assert_eq!(launcher.run(&command, RunAs::User, timeout), Ok(0));
        let launched = launcher.launched();
        assert_eq!(
            launched
                .iter()
                .map(|launched| (launched.run_as, launched.user.as_deref()))
                .collect::<Vec<_>>(),
            [(RunAs::System, None), (RunAs::User, None)],
            "(launched commands): expected the accounts they ran under, in order"
        );
    }

    #[test]
    fn a_user_run_without_anyone_signed_in_is_not_found() {
        let os = FakeOs::default();
        let command = CommandLine { program: r"C:\x.exe".into(), args: vec![] };
        let timeout = Duration::from_secs(5);
        let refused = os.launcher.run(&command, RunAs::User, timeout);
        assert_eq!(
            refused.map_err(|error| error.kind),
            Err(OsErrorKind::NotFound),
            "(RunAs::User, nobody signed in): expected NotFound"
        );
        assert!(os.launcher.launched().is_empty(), "(refused run): expected nothing launched");

        os.sessions.set(&["S-1-5-21-1"]);
        assert_eq!(
            os.launcher.run(&command, RunAs::User, timeout),
            Ok(0),
            "(RunAs::User, someone signed in): expected the command to run"
        );
        assert_eq!(
            os.launcher.run(&command, RunAs::System, timeout),
            Ok(0),
            "(RunAs::System): expected it to run whoever is signed in"
        );
    }

    #[test]
    fn a_run_as_a_named_user_records_that_user() {
        let os = FakeOs::default();
        os.sessions.set(&["S-1-5-21-7"]);
        let command = CommandLine { program: r"C:\x.exe".into(), args: vec![] };
        os.launcher.run_as_user("S-1-5-21-7", &command, Duration::from_secs(5)).unwrap();
        let launched = os.launcher.launched();
        assert_eq!(
            launched
                .iter()
                .map(|launched| (launched.run_as, launched.user.as_deref()))
                .collect::<Vec<_>>(),
            [(RunAs::User, Some("S-1-5-21-7"))],
            "(run_as_user): expected the user named recorded"
        );
    }

    #[test]
    fn a_run_as_a_user_who_is_not_signed_in_is_not_found_and_not_recorded() {
        let os = FakeOs::default();
        os.sessions.set(&["S-1-5-21-1"]);
        let command = CommandLine { program: r"C:\x.exe".into(), args: vec![] };
        let refused = os.launcher.run_as_user("S-1-5-21-2", &command, Duration::from_secs(5));
        let error = refused.expect_err("(run_as_user, user not signed in): expected an error");
        assert_eq!(
            (error.kind, error.context.as_str()),
            (OsErrorKind::NotFound, "run as user S-1-5-21-2: not logged on"),
            "(run_as_user, user not signed in): expected NotFound naming the user"
        );
        assert!(os.launcher.launched().is_empty(), "(refused run): expected nothing launched");
    }

    #[test]
    fn clock_moves_only_when_advanced() {
        let clock = FakeClock::default();
        assert_eq!(clock.monotonic(), Duration::ZERO);
        clock.advance(Duration::from_secs(90));
        assert_eq!(clock.monotonic(), Duration::from_secs(90));
        assert_eq!(clock.unix_secs(), FakeClock::EPOCH_UNIX_SECS + 90);
    }
}
