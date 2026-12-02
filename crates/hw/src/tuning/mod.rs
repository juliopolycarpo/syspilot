//! Hardware tuning: changing what a device's own driver lets a program
//! change (power limit, clocks, voltages), within the ranges that driver
//! reports.
//!
//! A [`TuningBackend`] is one vendor interface. Today there is one,
//! [`radeon`], for AMD graphics cards through the driver's ADL library; a
//! backend for another vendor or for a processor implements the same trait
//! and is added to [`system_backends`]. [`run`] carries out one
//! [`TuneJob`] over a set of backends and reports every device with the
//! values then in effect.
//!
//! Nothing here talks to PawnIO or to a register: every write goes through
//! the vendor's documented interface, which checks it again.

pub mod adl;
pub mod radeon;

use std::collections::BTreeMap;

use syspilot_proto::tuning::{TuneJob, TuneReport, TunedDevice};

/// One vendor interface for tuning.
pub trait TuningBackend {
    /// Every device this interface reaches, with its controls and the
    /// values in effect now. An error when the interface could not list its
    /// devices at all, which is not the same as having none.
    fn devices(&mut self) -> Result<Vec<TunedDevice>, String>;

    /// The keys of [`devices`](Self::devices) only, for a caller that asks
    /// which devices exist and reads none of them. An interface that can list
    /// devices without reading their controls should say so by overriding it.
    fn device_keys(&mut self) -> Result<Vec<String>, String> {
        Ok(self.devices()?.into_iter().map(|device| device.key).collect())
    }

    /// Puts `values` in effect on the device with `key`, and the default on
    /// every control `values` does not list. Nothing is written when a value
    /// does not fit. A write the device refuses after others went through
    /// leaves it part way, and the error says which were written.
    fn apply(&mut self, key: &str, values: &BTreeMap<String, i32>) -> Result<(), String>;

    /// Puts every control of the device with `key` back to its default:
    /// a setting with no values.
    fn reset(&mut self, key: &str) -> Result<(), String> {
        self.apply(key, &BTreeMap::new())
    }
}

/// A borrowed backend is a backend, so one that somebody else keeps can be
/// handed to [`run`].
impl<T: TuningBackend + ?Sized> TuningBackend for &mut T {
    fn devices(&mut self) -> Result<Vec<TunedDevice>, String> {
        (**self).devices()
    }

    // Forwarded too: the default would read every device to list its key.
    fn device_keys(&mut self) -> Result<Vec<String>, String> {
        (**self).device_keys()
    }

    fn apply(&mut self, key: &str, values: &BTreeMap<String, i32>) -> Result<(), String> {
        (**self).apply(key, values)
    }

    // Forwarded too: the default would bypass a backend's own reset.
    fn reset(&mut self, key: &str) -> Result<(), String> {
        (**self).reset(key)
    }
}

/// A backend for a vendor interface that is there but cannot be used: every
/// listing and every write fails with the reason, which [`run`] puts in the
/// report's problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnusableBackend {
    reason: String,
}

impl UnusableBackend {
    /// A backend that fails with `reason`.
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }
}

impl TuningBackend for UnusableBackend {
    fn devices(&mut self) -> Result<Vec<TunedDevice>, String> {
        Err(self.reason.clone())
    }

    fn apply(&mut self, _key: &str, _values: &BTreeMap<String, i32>) -> Result<(), String> {
        Err(self.reason.clone())
    }
}

/// The Radeon backend for the result of loading the driver's library.
///
/// A library that is not installed is no backend: no AMD driver, nothing to
/// report. Any other failure means the library is there and cannot be used,
/// which is a problem to report, but only when the machine has an AMD
/// graphics adapter (`amd_adapter_present`, asked only then). A PC that once
/// had a Radeon card keeps the library, and its failure to open one is
/// nothing the user can act on.
fn radeon_backend<A: radeon::AdlApi + 'static>(
    loaded: Result<A, radeon::AdlError>,
    amd_adapter_present: impl FnOnce() -> bool,
) -> Option<Box<dyn TuningBackend>> {
    match loaded {
        Ok(library) => Some(Box::new(radeon::Radeon::new(library))),
        Err(radeon::AdlError::NotInstalled) => None,
        Err(error) if amd_adapter_present() => {
            Some(Box::new(UnusableBackend::new(error.to_string())))
        }
        Err(_) => None,
    }
}

/// The tuning interfaces of this machine. A machine without the vendor's
/// driver has none, which is not a problem to report. A driver library that
/// is there and fails to load is one, when the machine has a card of that
/// vendor.
pub fn system_backends() -> Vec<Box<dyn TuningBackend>> {
    radeon_backend(adl::AdlLibrary::load(), crate::sysinfo::has_amd_adapter).into_iter().collect()
}

/// Carries out `job` and reports every device.
///
/// Resets come first, so a device that is both reset and given a setting
/// ends with the setting. A setting or a reset for a device nobody has is
/// skipped: the report then lacks the device, which is how the caller learns
/// it is not there. A setting that is not enabled is skipped too. An
/// interface that cannot list its devices is the report's problem: its
/// devices are skipped, without being taken for gone.
pub fn run(job: &TuneJob, backends: &mut [Box<dyn TuningBackend + '_>]) -> TuneReport {
    let mut problems: BTreeMap<String, String> = BTreeMap::new();
    let mut unlisted: Vec<String> = Vec::new();
    let mut note = |problem: String| {
        if !unlisted.contains(&problem) {
            unlisted.push(problem);
        }
    };
    // A look only reads, so it skips the reading this needs to find devices.
    if !job.is_look() {
        for backend in backends.iter_mut() {
            let known = match backend.device_keys() {
                Ok(keys) => keys,
                Err(problem) => {
                    note(problem);
                    continue;
                }
            };
            for key in job.reset.iter().filter(|key| known.contains(key)) {
                if let Err(problem) = backend.reset(key) {
                    problems.insert(key.clone(), problem);
                }
            }
            let wanted = job.apply.iter().filter(|setting| setting.enabled);
            for setting in wanted.filter(|setting| known.contains(&setting.device)) {
                match backend.apply(&setting.device, &setting.values) {
                    Ok(()) => _ = problems.remove(&setting.device),
                    Err(problem) => _ = problems.insert(setting.device.clone(), problem),
                }
            }
        }
    }
    let mut devices: Vec<TunedDevice> = Vec::new();
    for backend in backends.iter_mut() {
        match backend.devices() {
            Ok(found) => devices.extend(found),
            Err(problem) => note(problem),
        }
    }
    for device in &mut devices {
        // What the job did outranks what reading the device back says.
        if let Some(problem) = problems.remove(&device.key) {
            device.problem = Some(problem);
        }
    }
    let problem = (!unlisted.is_empty()).then(|| unlisted.join("; "));
    TuneReport { devices, problem }
}

/// A scripted backend: devices held in memory, with every call recorded.
#[derive(Debug, Default)]
pub struct FakeTuningBackend {
    /// The devices, as [`TuningBackend::devices`] reports them.
    pub devices: Vec<TunedDevice>,
    /// Keys of devices whose apply and reset fail, with the reason.
    pub failing: BTreeMap<String, String>,
    /// Why listing the devices fails, when it is to fail.
    pub unlisted: Option<String>,
    /// Every apply, in order, with the device key and the values. A reset is
    /// an apply with no values.
    pub calls: Vec<(String, BTreeMap<String, i32>)>,
}

impl FakeTuningBackend {
    fn device(&mut self, key: &str) -> Result<&mut TunedDevice, String> {
        if let Some(problem) = self.failing.get(key) {
            return Err(problem.clone());
        }
        self.devices
            .iter_mut()
            .find(|device| device.key == key)
            .ok_or_else(|| format!("(tuning device): expected a known device | received: {key:?}"))
    }
}

impl TuningBackend for FakeTuningBackend {
    fn devices(&mut self) -> Result<Vec<TunedDevice>, String> {
        match &self.unlisted {
            Some(problem) => Err(problem.clone()),
            None => Ok(self.devices.clone()),
        }
    }

    fn apply(&mut self, key: &str, values: &BTreeMap<String, i32>) -> Result<(), String> {
        self.calls.push((key.to_owned(), values.clone()));
        let device = self.device(key)?;
        syspilot_proto::tuning::check_values(&device.controls, values)
            .map_err(|problem| problem.to_string())?;
        for control in &mut device.controls {
            control.current = control.value_in(values);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_proto::tuning::{TuningControl, TuningKind, TuningSetting, TuningUnit};

    const CARD: &str = "gpu.amd-699f.bus-3";
    const OTHER: &str = "gpu.amd-67df.bus-4";

    fn power_limit(current: i32) -> TuningControl {
        TuningControl {
            key: "power-limit".into(),
            kind: TuningKind::PowerLimit,
            state: None,
            unit: TuningUnit::Percent,
            min: -75,
            max: 75,
            step: 1,
            default: 0,
            current,
            wanted: None,
        }
    }

    fn card(key: &str, current: i32) -> TunedDevice {
        TunedDevice {
            key: key.into(),
            name: "Radeon".into(),
            interface: "Fake".into(),
            controls: vec![power_limit(current)],
            problem: None,
        }
    }

    fn setting(device: &str, limit: i32) -> TuningSetting {
        TuningSetting {
            device: device.into(),
            enabled: true,
            values: [("power-limit".to_owned(), limit)].into(),
        }
    }

    fn backends(devices: Vec<TunedDevice>) -> Vec<Box<dyn TuningBackend>> {
        vec![Box::new(FakeTuningBackend { devices, ..FakeTuningBackend::default() })]
    }

    fn limit_of(report: &TuneReport, key: &str) -> i32 {
        let device = report.devices.iter().find(|device| device.key == key);
        device
            .unwrap_or_else(|| panic!("(report): expected the device {key} | received: none"))
            .controls[0]
            .current
    }

    #[test]
    fn an_empty_job_reports_every_device_and_changes_nothing() {
        let mut backends = backends(vec![card(CARD, -10), card(OTHER, 0)]);
        let report = run(&TuneJob::default(), &mut backends);
        assert_eq!(report.devices.len(), 2);
        assert_eq!((limit_of(&report, CARD), limit_of(&report, OTHER)), (-10, 0));
    }

    #[test]
    fn a_setting_is_applied_and_the_report_shows_the_values_then_in_effect() {
        let mut backends = backends(vec![card(CARD, 0), card(OTHER, 5)]);
        let job = TuneJob { apply: vec![setting(CARD, -20)], reset: vec![OTHER.into()] };
        let report = run(&job, &mut backends);
        assert_eq!(limit_of(&report, CARD), -20);
        assert_eq!(limit_of(&report, OTHER), 0, "the other card went back to its default");
        assert!(
            report.devices.iter().all(|device| device.problem.is_none()),
            "(problems): expected none | received: {report:?}"
        );
    }

    #[test]
    fn a_device_that_is_both_reset_and_set_ends_with_the_setting() {
        let mut backends = backends(vec![card(CARD, 30)]);
        let job = TuneJob { apply: vec![setting(CARD, -5)], reset: vec![CARD.into()] };
        assert_eq!(limit_of(&run(&job, &mut backends), CARD), -5);
    }

    #[test]
    fn a_value_that_does_not_fit_changes_nothing_and_is_the_devices_problem() {
        let mut backends = backends(vec![card(CARD, 7)]);
        let report = run(&TuneJob { apply: vec![setting(CARD, 90)], reset: vec![] }, &mut backends);
        assert_eq!(limit_of(&report, CARD), 7);
        assert_eq!(
            report.devices[0].problem.as_deref(),
            Some("(tuning.values.power-limit): expected -75..=75 | received: 90")
        );
    }

    #[test]
    fn a_setting_for_a_device_nobody_has_and_one_that_is_off_are_skipped() {
        let off = TuningSetting { enabled: false, ..setting(CARD, -20) };
        let job = TuneJob {
            apply: vec![setting("gpu.amd-0000.bus-9", -20), off],
            reset: vec!["gpu.amd-0000.bus-9".into()],
        };
        let mut backends = backends(vec![card(CARD, 0)]);
        let report = run(&job, &mut backends);
        assert_eq!(report.devices.len(), 1, "the report lists what exists");
        assert_eq!(limit_of(&report, CARD), 0, "a setting that is off is not applied");
    }

    #[test]
    fn a_backend_that_fails_names_the_reason_on_its_device() {
        let failing =
            [(CARD.to_owned(), "(driver): expected ADL_OK (0) | received: -1".to_owned())];
        let mut backends: Vec<Box<dyn TuningBackend>> = vec![Box::new(FakeTuningBackend {
            devices: vec![card(CARD, 0)],
            failing: failing.into(),
            ..FakeTuningBackend::default()
        })];
        let report =
            run(&TuneJob { apply: vec![setting(CARD, -20)], reset: vec![] }, &mut backends);
        assert_eq!(
            report.devices[0].problem.as_deref(),
            Some("(driver): expected ADL_OK (0) | received: -1")
        );
    }

    #[test]
    fn an_interface_that_cannot_list_its_devices_is_the_reports_problem() {
        const UNLISTED: &str = "(ADL2_Adapter_AdapterInfo_Get): expected ADL_OK (0) | received: -1";
        let mut backends: Vec<Box<dyn TuningBackend>> = vec![
            Box::new(FakeTuningBackend {
                devices: vec![card(CARD, 0)],
                unlisted: Some(UNLISTED.into()),
                ..FakeTuningBackend::default()
            }),
            Box::new(FakeTuningBackend {
                devices: vec![card(OTHER, 0)],
                ..FakeTuningBackend::default()
            }),
        ];
        let job = TuneJob { apply: vec![setting(CARD, -20), setting(OTHER, -20)], reset: vec![] };
        let report = run(&job, &mut backends);
        assert_eq!(
            report.problem.as_deref(),
            Some(UNLISTED),
            "(report problem): expected the listing failure once, for the apply and the reading back"
        );
        let keys: Vec<&str> = report.devices.iter().map(|device| device.key.as_str()).collect();
        assert_eq!(keys, [OTHER], "(devices): expected the other interface's only");
        assert_eq!(limit_of(&report, OTHER), -20, "the other interface still did its part");
    }

    const CREATE_FAILED: radeon::AdlError =
        radeon::AdlError::Call { function: "ADL2_Main_Control_Create", code: -3 };
    const CREATE_FAILED_TEXT: &str =
        "(ADL2_Main_Control_Create): expected ADL_OK (0) | received: -3";

    /// Decides the Radeon backend and counts how often the machine was asked
    /// for an AMD adapter, since looking one up reads the registry.
    fn decide(
        loaded: Result<radeon::FakeAdl, radeon::AdlError>,
        amd_adapter_present: bool,
    ) -> (Option<Box<dyn TuningBackend>>, usize) {
        let asked = std::cell::Cell::new(0);
        let backend = radeon_backend(loaded, || {
            asked.set(asked.get() + 1);
            amd_adapter_present
        });
        (backend, asked.get())
    }

    /// What a look at `backend` reports.
    fn look(backend: Option<Box<dyn TuningBackend>>) -> TuneReport {
        let mut backends: Vec<_> = backend.into_iter().collect();
        run(&TuneJob::default(), &mut backends)
    }

    #[test]
    fn a_library_that_loaded_is_the_radeon_backend_whether_or_not_an_amd_adapter_is_listed() {
        for present in [true, false] {
            let (backend, asked) = decide(Ok(radeon::FakeAdl::rx550()), present);
            let report = look(backend);
            assert_eq!(
                report.devices.iter().map(|device| device.key.as_str()).collect::<Vec<_>>(),
                ["gpu.amd-699f.bus-3"],
                "(devices, AMD adapter {present}): expected the RX 550"
            );
            assert_eq!(report.problem, None, "(problem, AMD adapter {present})");
            assert_eq!(asked, 0, "(adapter lookups): expected none for a library that loaded");
        }
    }

    #[test]
    fn a_library_that_is_not_installed_is_no_backend_with_or_without_an_amd_adapter() {
        for present in [true, false] {
            let (backend, asked) = decide(Err(radeon::AdlError::NotInstalled), present);
            assert!(backend.is_none(), "(backend, AMD adapter {present}): expected none");
            assert_eq!(asked, 0, "(adapter lookups): expected none when nothing is installed");
        }
    }

    #[test]
    fn a_library_that_fails_to_load_is_reported_when_an_amd_adapter_is_present() {
        let (backend, asked) = decide(Err(CREATE_FAILED), true);
        let report = look(backend);
        assert_eq!(
            report,
            TuneReport { devices: Vec::new(), problem: Some(CREATE_FAILED_TEXT.to_owned()) },
            "(report of an unusable library with an AMD adapter)"
        );
        assert_eq!(asked, 1, "(adapter lookups): expected one");
    }

    #[test]
    fn a_library_that_fails_to_load_stays_silent_without_an_amd_adapter() {
        let (backend, asked) = decide(Err(CREATE_FAILED), false);
        assert!(backend.is_none(), "(backend): expected none for a leftover library");
        assert_eq!(look(backend), TuneReport::default(), "(report)");
        assert_eq!(asked, 1, "(adapter lookups): expected one");
    }

    #[test]
    fn every_kind_of_load_failure_but_a_missing_library_is_reported() {
        let errors = [
            radeon::AdlError::Load { code: 1114 },
            radeon::AdlError::MissingExport("ADL2_Overdrive_Caps"),
            CREATE_FAILED,
        ];
        for error in errors {
            let text = error.to_string();
            let report = look(decide(Err(error.clone()), true).0);
            assert_eq!(report.problem, Some(text), "(problem for {error:?})");
            let (backend, asked) = decide(Err(error.clone()), false);
            assert!(backend.is_none(), "(backend for {error:?}, no AMD adapter): expected none");
            assert_eq!(asked, 1, "(adapter lookups for {error:?}): expected one");
        }
    }

    #[test]
    fn an_unusable_backend_carries_its_reason_to_a_look_and_to_an_apply_job() {
        let job = TuneJob { apply: vec![setting(CARD, -20)], reset: vec![OTHER.into()] };
        for (what, job) in [("look", TuneJob::default()), ("apply job", job)] {
            let mut backends: Vec<Box<dyn TuningBackend>> =
                vec![Box::new(UnusableBackend::new(CREATE_FAILED_TEXT))];
            let report = run(&job, &mut backends);
            assert_eq!(
                report,
                TuneReport { devices: Vec::new(), problem: Some(CREATE_FAILED_TEXT.to_owned()) },
                "(report of a {what})"
            );
        }
    }

    #[test]
    fn an_unusable_backend_refuses_every_write_with_its_reason() {
        let mut backend = UnusableBackend::new(CREATE_FAILED_TEXT);
        let refused = Err(CREATE_FAILED_TEXT.to_owned());
        assert_eq!(backend.devices(), refused.clone().map(|()| Vec::new()), "(devices)");
        assert_eq!(backend.device_keys(), refused.clone().map(|()| Vec::new()), "(device keys)");
        assert_eq!(backend.apply(CARD, &BTreeMap::new()), refused, "(apply)");
        assert_eq!(backend.reset(CARD), refused, "(reset)");
    }

    #[test]
    fn an_unusable_backend_does_not_hide_the_devices_of_another() {
        let mut backends: Vec<Box<dyn TuningBackend>> = vec![
            Box::new(UnusableBackend::new(CREATE_FAILED_TEXT)),
            Box::new(FakeTuningBackend { devices: vec![card(OTHER, 4)], ..Default::default() }),
        ];
        let report = run(&TuneJob::default(), &mut backends);
        assert_eq!(report.problem.as_deref(), Some(CREATE_FAILED_TEXT), "(problem)");
        assert_eq!(limit_of(&report, OTHER), 4, "(the other backend's device)");
    }

    #[test]
    fn a_machine_without_tuning_interfaces_reports_no_device() {
        assert_eq!(run(&TuneJob::default(), &mut []), TuneReport::default());
    }

    #[test]
    fn the_fake_backend_records_what_it_was_asked() {
        let mut backend =
            FakeTuningBackend { devices: vec![card(CARD, 0)], ..FakeTuningBackend::default() };
        backend.reset(CARD).unwrap();
        backend.apply(CARD, &[("power-limit".to_owned(), 3)].into()).unwrap();
        let unknown = backend.apply("gpu.none", &BTreeMap::new());
        assert_eq!(
            unknown,
            Err("(tuning device): expected a known device | received: \"gpu.none\"".to_owned()),
            "(gpu.none)"
        );
        let keys: Vec<_> =
            backend.calls.iter().map(|(key, values)| (key.as_str(), values.len())).collect();
        assert_eq!(keys, [(CARD, 0), (CARD, 1), ("gpu.none", 0)]);
    }

    #[test]
    fn a_borrowed_backend_keeps_what_the_job_did() {
        let mut kept =
            FakeTuningBackend { devices: vec![card(CARD, 0)], ..FakeTuningBackend::default() };
        let job = TuneJob { apply: vec![setting(CARD, -20)], reset: vec![] };
        let report = run(&job, &mut [Box::new(&mut kept)]);
        assert_eq!(limit_of(&report, CARD), -20);
        assert_eq!(kept.devices[0].controls[0].current, -20);
        assert_eq!(kept.calls.len(), 1);
    }

    /// A backend with a reset of its own, which a borrow must not bypass.
    #[derive(Default)]
    struct OwnResetBackend {
        resets: Vec<String>,
    }

    impl TuningBackend for OwnResetBackend {
        fn devices(&mut self) -> Result<Vec<TunedDevice>, String> {
            Ok(vec![card(CARD, 0)])
        }

        fn apply(&mut self, key: &str, _values: &BTreeMap<String, i32>) -> Result<(), String> {
            Err(format!("(apply): expected no call for a reset | received: one for {key}"))
        }

        fn reset(&mut self, key: &str) -> Result<(), String> {
            self.resets.push(key.to_owned());
            Ok(())
        }
    }

    /// A backend that counts how often its devices are read and how often
    /// only their keys are asked for.
    #[derive(Default)]
    struct CountingBackend {
        reads: usize,
        key_lists: usize,
    }

    impl TuningBackend for CountingBackend {
        fn devices(&mut self) -> Result<Vec<TunedDevice>, String> {
            self.reads += 1;
            Ok(vec![card(CARD, 0)])
        }

        fn device_keys(&mut self) -> Result<Vec<String>, String> {
            self.key_lists += 1;
            Ok(vec![CARD.to_owned()])
        }

        fn apply(&mut self, _key: &str, _values: &BTreeMap<String, i32>) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_job_reads_the_devices_once_and_only_lists_the_keys_to_find_them() {
        let mut counting = CountingBackend::default();
        let job = TuneJob { apply: vec![setting(CARD, -20)], reset: vec![CARD.into()] };
        let report = run(&job, &mut [Box::new(&mut counting)]);
        assert_eq!(report.devices.len(), 1);
        assert_eq!(
            (counting.reads, counting.key_lists),
            (1, 1),
            "(reads, key lists): expected the devices read once, after the job"
        );

        let mut counting = CountingBackend::default();
        run(&TuneJob::default(), &mut [Box::new(&mut counting)]);
        assert_eq!(
            (counting.reads, counting.key_lists),
            (1, 0),
            "(reads, key lists): expected a look to read once and list no keys"
        );
    }

    #[test]
    fn a_borrowed_backend_resets_with_its_own_reset() {
        let mut own = OwnResetBackend::default();
        let report =
            run(&TuneJob { apply: vec![], reset: vec![CARD.into()] }, &mut [Box::new(&mut own)]);
        assert_eq!(own.resets, [CARD], "(resets): expected the backend's own reset");
        assert_eq!(report.devices[0].problem, None, "(problem): expected none");
    }
}
