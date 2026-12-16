//! Launch rules and restoration for process scheduling settings.
//!
//! A restoration snapshot is saved before the first write to a field. It
//! survives service restarts, including a crash during a partial write. A
//! snapshot is removed when the instance exits or its fields are restored.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use syspilot_engine::enforcer::StateStore;
use syspilot_proto::process::{ProcessId, ProcessRow, Settings};
use syspilot_proto::process_policy::{Change, Original, Report, StoredRules, same_image};

const STORE_NAME: &str = "process-rules.state";
const HISTORY_LIMIT: usize = 64;
const RULE_PATH_BYTES: usize = 512 * 1024;
const PATH_MAX: usize = 32_767;

const MAX_READ_FAILURES: u8 = 4;
const MAX_OVERRIDES: u8 = 4;
const MIN_CHECK_INTERVAL: Duration = Duration::from_secs(5);

struct Match {
    id: ProcessId,
    path: String,
    overrides: u8,
    read_failures: u8,
}

impl Match {
    fn paused(&self) -> bool {
        self.overrides >= MAX_OVERRIDES || self.read_failures >= MAX_READ_FAILURES
    }
}

pub(crate) trait Processes {
    fn pids(&mut self) -> io::Result<Vec<u32>>;
    fn inspect(&mut self, pid: u32) -> io::Result<ProcessRow>;
    /// Open and verify the instance and path before applying any settings.
    /// Return observed values for the requested fields even on partial writes.
    fn apply(&mut self, id: ProcessId, path: &str, settings: Settings) -> io::Result<Settings>;
}

pub(crate) struct Rules<P, S> {
    processes: P,
    store: S,
    state: StoredRules,
    history: VecDeque<String>,
    active: Vec<Match>,
    /// Earliest eligible process event. This never schedules a wake-up.
    pub(crate) check_after: Option<Instant>,
}

/// Classifies the work for one setting. The saved original survives failed
/// reads and writes until the service can confirm the setting was restored.
#[derive(Debug, PartialEq, Eq)]
struct FieldPlan<T> {
    original: Option<T>,
    write: Option<T>,
    restoring: bool,
    unreadable: bool,
}

impl<T: Copy + PartialEq> FieldPlan<T> {
    fn new(desired: Option<T>, current: Option<T>, original: Option<T>) -> Self {
        let restoring = desired.is_none() && original.is_some();
        let Some(wanted) = desired.or(original) else {
            return Self { original: None, write: None, restoring: false, unreadable: false };
        };
        match current {
            Some(current) if current == wanted => Self {
                original: if restoring { None } else { original },
                write: None,
                restoring,
                unreadable: false,
            },
            Some(current) => Self {
                original: original.or(Some(current)),
                write: Some(wanted),
                restoring,
                unreadable: false,
            },
            None => Self { original, write: None, restoring, unreadable: true },
        }
    }
}

impl<P: Processes, S: StateStore> Rules<P, S> {
    #[inline(never)]
    pub(crate) fn load(processes: P, store: S) -> Result<Self, String> {
        let state = store.read(STORE_NAME)?.map_or_else(
            || Ok(StoredRules::default()),
            |text| StoredRules::decode(&text).map_err(|error| format!("{STORE_NAME}: {error}")),
        )?;
        validate_paths(&state)?;
        let mut saved_ids = Vec::with_capacity(state.originals.len());
        for original in &state.originals {
            validate_path(&original.path)?;
            saved_ids.push(original.id);
        }
        saved_ids.sort_unstable();
        if let Some(duplicate) = saved_ids.windows(2).find(|ids| ids[0] == ids[1]) {
            return Err(format!(
                "(process originals): expected one snapshot per instance | received: duplicate {:?}",
                duplicate[0]
            ));
        }
        Ok(Self {
            processes,
            store,
            state,
            history: VecDeque::new(),
            active: Vec::new(),
            check_after: None,
        })
    }

    pub(crate) fn has_rules(&self) -> bool {
        !self.state.rules.is_empty() || !self.state.originals.is_empty()
    }

    pub(crate) fn report(&self) -> Report {
        let mut pending: Vec<String> = Vec::new();
        for original in &self.state.originals {
            if !self.state.rules.iter().any(|rule| same_image(&rule.path, &original.path))
                && !pending.iter().any(|path| same_image(path, &original.path))
            {
                pending.push(original.path.clone());
            }
        }
        pending.sort_unstable();
        Report {
            rules: self.state.rules.clone(),
            paused: self.active.iter().filter(|item| item.paused()).map(|item| item.id).collect(),
            pending_restorations: pending,
            history: self.history.iter().cloned().collect(),
        }
    }

    #[inline(never)]
    fn save_state(&mut self, state: StoredRules) -> Result<(), String> {
        if state != self.state {
            self.store.save(STORE_NAME, &state.encode()?)?;
            self.state = state;
        }
        Ok(())
    }

    pub(crate) fn change(&mut self, change: Change) -> Result<(), String> {
        match change {
            Change::Once { id, path, settings } => {
                validate_settings(&path, settings)?;
                let result = self.apply(id, &path, settings).map(|_| ());
                self.record_result(&path, "Changed process settings", result)
            }
            Change::Save(rule) => {
                let path = rule.path.clone();
                let mut next = self.state.clone();
                next.rules.retain(|candidate| !same_image(&candidate.path, &path));
                next.rules.push(rule);
                validate_paths(&next)?;
                self.save_state(next)?;
                self.forget_path(&path);
                self.record(format!("Saved process rule for {path}"));
                self.scan(Some(&path)).map_err(|error| {
                    format!("The rule was saved. Some settings couldn't be applied. {error}")
                })
            }
            Change::Remove { path } => {
                validate_path(&path)?;
                let mut next = self.state.clone();
                next.rules.retain(|rule| !same_image(&rule.path, &path));
                self.save_state(next)?;
                self.forget_path(&path);
                self.record(format!("Removed process rule for {path}"));
                self.scan(Some(&path)).map_err(|error| {
                    format!("The rule was removed. Some settings couldn't be restored. {error}")
                })
            }
            Change::RetryRestore { path } => {
                validate_path(&path)?;
                if self.state.rules.iter().any(|rule| same_image(&rule.path, &path)) {
                    return Err(format!(
                        "The rule for {path} was saved again. Remove it to restore the original settings."
                    ));
                }
                if self.state.originals.iter().any(|original| same_image(&original.path, &path)) {
                    self.scan(Some(&path))?;
                }
                Ok(())
            }
        }
    }

    /// Stops applying all rules before an uninstall and restores their originals.
    /// If it fails, the saved snapshots remain available for another attempt.
    pub(crate) fn restore_all(&mut self) -> Result<(), String> {
        let mut next = self.state.clone();
        next.rules.clear();
        self.save_state(next)?;
        self.active.clear();
        self.check_after = None;
        if !self.state.originals.is_empty() {
            self.scan(None)?;
        }
        Ok(())
    }

    pub(crate) fn started(&mut self, id: ProcessId) {
        if !self.has_rules() {
            return;
        }
        // A delayed start can arrive after exit or after the PID is reused.
        if let Ok(row) = self.processes.inspect(id.pid)
            && row.id == Some(id)
        {
            let _ = self.process(row);
        }
    }

    fn forget_path(&mut self, path: &str) {
        self.active.retain(|m| !same_image(&m.path, path));
        if self.active.iter().all(Match::paused) {
            self.check_after = None;
        }
    }

    /// Only inspect known matches. A steady instance resets its consecutive
    /// override count. A user can restart a contested rule by saving it again.
    pub(crate) fn check(&mut self, now: Instant) {
        if self.check_after.is_none_or(|due| due > now) {
            return;
        }
        self.check_after = None;
        let active = std::mem::take(&mut self.active);
        for mut item in active {
            if item.paused() {
                self.active.push(item);
                continue;
            }
            let Some(rule) =
                self.state.rules.iter().find(|r| r.keep && same_image(&r.path, &item.path))
            else {
                continue;
            };
            let desired = rule.settings;
            let observation = self.processes.inspect(item.id.pid).ok();
            // Missing identity data is inconclusive. Only a known difference
            // establishes that this is no longer the enrolled process.
            if observation.as_ref().is_some_and(|row| {
                row.id.is_some_and(|id| id != item.id)
                    || row.path.as_ref().is_some_and(|path| path != &item.path)
            }) {
                continue;
            }
            let Some(row) = observation.filter(|row| {
                row.id.is_some()
                    && row.path.is_some()
                    && (desired.priority.is_none() || row.settings.priority.is_some())
                    && (desired.eco.is_none() || row.settings.eco.is_some())
            }) else {
                item.read_failures += 1;
                let retry =
                    if item.paused() { " Checks paused. Save the rule to try again." } else { "" };
                self.record(format!("Can't check {} (PID {}).{retry}", item.path, item.id.pid));
                self.active.push(item);
                continue;
            };
            item.read_failures = 0;
            if verify_settings(desired, row.settings).is_ok() {
                item.overrides = 0;
            } else {
                item.overrides += 1;
                if item.paused() {
                    self.record(format!(
                        "Contested: stopped correcting {} (PID {}). Save the rule to try again.",
                        item.path, item.id.pid
                    ));
                    self.active.push(item);
                    continue;
                }
                self.active.push(item);
                let _ = self.process(row);
                continue;
            }
            self.active.push(item);
        }
        self.check_after =
            self.active.iter().any(|m| !m.paused()).then(|| now + MIN_CHECK_INTERVAL);
    }

    pub(crate) fn exited(&mut self, id: ProcessId) {
        self.active.retain(|m| m.id != id);
        if self.active.iter().all(Match::paused) {
            self.check_after = None;
        }
        if !self.state.originals.iter().any(|s| s.id == id) {
            return;
        }
        let mut next = self.state.clone();
        next.originals.retain(|snapshot| snapshot.id != id);
        if let Err(error) = self.save_state(next) {
            self.record(error);
        }
    }

    pub(crate) fn reconcile(&mut self) {
        if self.has_rules()
            && let Err(error) = self.scan(None)
        {
            self.record(error);
        }
    }

    #[inline(never)]
    fn scan(&mut self, only: Option<&str>) -> Result<(), String> {
        let pids = self.processes.pids().map_err(|error| format!("List processes: {error}"))?;
        self.active.retain(|item| pids.contains(&item.id.pid));
        if self.active.iter().all(Match::paused) {
            self.check_after = None;
        }
        let mut next = self.state.clone();
        next.originals.retain(|snapshot| pids.contains(&snapshot.id.pid));
        self.save_state(next)?;
        let mut first_failure = None;
        for pid in pids {
            let tracked = self.state.originals.iter().any(|snapshot| {
                snapshot.id.pid == pid && only.is_none_or(|path| same_image(path, &snapshot.path))
            });
            let row = match self.processes.inspect(pid) {
                Ok(row) => row,
                Err(error) if tracked => {
                    let error = format!("Read original process {pid}: {error}");
                    self.record(error.clone());
                    first_failure.get_or_insert(error);
                    continue;
                }
                Err(_) => continue,
            };
            // Seeing another creation time is sufficient to discard a saved
            // instance even if the watcher missed the stop.
            if let Some(id) = row.id
                && self
                    .state
                    .originals
                    .iter()
                    .any(|snapshot| snapshot.id.pid == pid && snapshot.id != id)
            {
                let mut next = self.state.clone();
                next.originals.retain(|snapshot| snapshot.id.pid != pid || snapshot.id == id);
                if let Err(error) = self.save_state(next) {
                    self.record(error.clone());
                    first_failure.get_or_insert(error);
                    continue;
                }
            }
            if let Some(original) = self.state.originals.iter().find(|snapshot| {
                snapshot.id.pid == pid
                    && only.is_none_or(|path| same_image(path, &snapshot.path))
                    && (row.id != Some(snapshot.id) || row.path.as_deref() != Some(&snapshot.path))
            }) {
                let error = format!(
                    "Couldn't verify the identity of process {pid} for restoration. Expected {:?} at {}. Read {:?} at {:?}.",
                    original.id, original.path, row.id, row.path
                );
                self.record(error.clone());
                first_failure.get_or_insert(error);
                continue;
            }
            if only
                .is_none_or(|path| row.path.as_deref().is_some_and(|image| same_image(image, path)))
                && let Err(error) = self.process(row)
            {
                first_failure.get_or_insert(error);
            }
        }
        first_failure.map_or(Ok(()), Err)
    }

    fn process(&mut self, row: ProcessRow) -> Result<(), String> {
        let (Some(id), Some(path)) = (row.id, row.path) else { return Ok(()) };
        let desired = self.state.rules.iter().find(|rule| same_image(&rule.path, &path));
        let original =
            self.state.originals.iter().find(|snapshot| snapshot.id == id && snapshot.path == path);
        if desired.is_none() && original.is_none() {
            return Ok(());
        }
        if self.active.iter().any(|m| m.id == id && m.paused()) {
            return Ok(());
        }
        let keep = desired.is_some_and(|r| r.keep);
        if keep && !self.active.iter().any(|m| m.id == id) {
            self.active.push(Match { id, path: path.clone(), overrides: 0, read_failures: 0 });
            self.check_after.get_or_insert_with(|| Instant::now() + MIN_CHECK_INTERVAL);
        }
        let desired_settings = desired.map_or_else(Settings::default, |rule| rule.settings);
        let mut before = original.map_or_else(Settings::default, |original| original.settings);
        // A matching value can drift later. Restore the value at enrollment.
        if keep {
            before.priority =
                before.priority.or(desired_settings.priority.and(row.settings.priority));
            before.eco = before.eco.or(desired_settings.eco.and(row.settings.eco));
        }
        let priority =
            FieldPlan::new(desired_settings.priority, row.settings.priority, before.priority);
        let eco = FieldPlan::new(desired_settings.eco, row.settings.eco, before.eco);
        let saved = Settings { priority: priority.original, eco: eco.original };
        let write = Settings { priority: priority.write, eco: eco.write };
        let result = self.update_instance(id, &path, &priority, &eco, saved, write);
        if write != Settings::default() || result.is_err() {
            let action = if priority.restoring || eco.restoring {
                "Restored process settings"
            } else {
                "Applied process rule"
            };
            return self.record_result(&path, action, result);
        }
        result
    }

    fn update_instance(
        &mut self,
        id: ProcessId,
        path: &str,
        priority: &FieldPlan<syspilot_proto::process::Priority>,
        eco: &FieldPlan<syspilot_proto::process::Eco>,
        saved: Settings,
        write: Settings,
    ) -> Result<(), String> {
        self.save_original(id, path, saved)?;
        if write != Settings::default() {
            // Always use the observed settings to decide which originals can
            // be released after a partial restoration.
            let observed = self.processes.apply(id, path, write).map_err(|e| e.to_string())?;
            let final_original = Settings {
                priority: if priority.restoring
                    && priority.write.is_some()
                    && observed.priority == priority.write
                {
                    None
                } else {
                    priority.original
                },
                eco: if eco.restoring && eco.write.is_some() && observed.eco == eco.write {
                    None
                } else {
                    eco.original
                },
            };
            self.save_original(id, path, final_original)?;
            verify_settings(write, observed)?;
        }
        if priority.unreadable || eco.unreadable {
            return Err(format!(
                "(process settings): expected readable values for {path} | received: unavailable priority: {}, unavailable EcoQoS: {}",
                priority.unreadable, eco.unreadable
            ));
        }
        Ok(())
    }

    fn save_original(
        &mut self,
        id: ProcessId,
        path: &str,
        settings: Settings,
    ) -> Result<(), String> {
        let existing = self.state.originals.iter().position(|snapshot| snapshot.id == id);
        if existing.is_some_and(|index| self.state.originals[index].path != path) {
            return Err(format!(
                "(process identity): expected the saved path | received: {path} for {id:?}"
            ));
        }
        let mut next = self.state.clone();
        match (existing, settings == Settings::default()) {
            (Some(index), true) => {
                next.originals.remove(index);
            }
            (Some(index), false) => {
                next.originals[index].settings = settings;
            }
            (None, false) => {
                next.originals.push(Original { id, path: path.to_owned(), settings });
            }
            (None, true) => {}
        }
        self.save_state(next)
    }

    fn apply(&mut self, id: ProcessId, path: &str, settings: Settings) -> Result<Settings, String> {
        let observed =
            self.processes.apply(id, path, settings).map_err(|error| error.to_string())?;
        verify_settings(settings, observed)?;
        Ok(observed)
    }

    fn record_result(
        &mut self,
        path: &str,
        action: &str,
        result: Result<(), String>,
    ) -> Result<(), String> {
        match &result {
            Ok(()) => self.record(format!("{action} for {path}")),
            Err(problem) => self.record(format!("{path}: {problem}")),
        }
        result
    }

    pub(crate) fn record(&mut self, text: String) {
        self.history.truncate(HISTORY_LIMIT - 1);
        self.history.push_front(text.chars().take(1024).collect());
    }
}

fn verify_settings(requested: Settings, observed: Settings) -> Result<(), String> {
    let priority_matches = requested.priority.is_none() || requested.priority == observed.priority;
    let eco_matches = requested.eco.is_none() || requested.eco == observed.eco;
    if priority_matches && eco_matches {
        return Ok(());
    }
    Err(format!("(process settings): expected {requested:?} | received: {observed:?}"))
}

fn validate_path(path: &str) -> Result<(), String> {
    if Path::new(path).is_absolute()
        && !path.contains('\0')
        && path.encode_utf16().count() <= PATH_MAX
    {
        return Ok(());
    }
    Err(format!("(process path): expected a full path | received: {path:?}"))
}

fn validate_settings(path: &str, settings: Settings) -> Result<(), String> {
    validate_path(path)?;
    if settings == Settings::default() {
        return Err(format!(
            "(process settings): expected a priority or EcoQoS setting for {path} | received: {settings:?}"
        ));
    }
    Ok(())
}

fn validate_paths(state: &StoredRules) -> Result<(), String> {
    // Keyed without case, as `same_image` compares, so one executable can't
    // hold two rules.
    let mut paths = BTreeSet::new();
    let mut bytes = 0;
    for rule in &state.rules {
        validate_settings(&rule.path, rule.settings)?;
        if !paths.insert(rule.path.to_lowercase()) {
            return Err(format!(
                "(process rules): expected one rule per path | received: duplicate {:?}",
                rule.path
            ));
        }
        bytes += rule.path.len();
    }
    // The report includes distinct pending paths as well as active rules.
    for original in &state.originals {
        if paths.insert(original.path.to_lowercase()) {
            bytes += original.path.len();
        }
    }
    if bytes > RULE_PATH_BYTES {
        return Err(format!(
            "(process rule paths): expected at most {RULE_PATH_BYTES} bytes | received: {bytes}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
