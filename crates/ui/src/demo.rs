//! A scripted backend: the app without a service.
//!
//! `syspilot --demo` shows every view with believable data and without
//! touching the system. It is what the views are reviewed against, and the
//! fake the app's tests run on.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use syspilot_proto::action::{Action, RegData, RegistryAction, Scope};
use syspilot_proto::catalog::{Catalog, Tweak};
use syspilot_proto::message::{
    ActionState, ActionStatus, DriverState, EntryName, EntryStatus, FanAvailability,
    FanChannelStatus, FanPhase, FanProblem, FanReadOnly, FanStatus, Feature, FeatureProblem,
    HistoryCause, HistoryEvent, HistoryKind, HistoryNote, Inapplicable, InfoSection, Keep,
    POWER_HISTORY_ID, RefusalReason, Request, ServiceStatus, SystemError, SystemErrorKind,
    SystemInfo, SystemSummary, TweakChange, UpdateState, UpdateStatus, WindowsAction,
    tuning_history_id,
};
use syspilot_proto::power::{
    BALANCED_PLAN, POWER_SETTINGS, PlanCount, PlanRef, PowerChange, PowerConfig, PowerHardware,
    PowerPart, PowerPlanStatus, PowerProblem, PowerSettingValue, PowerStatus,
};
use syspilot_proto::profile::{CurvePoint, CustomAction, Profile, UpdateMode};
use syspilot_proto::region::{
    ClockStatus, JobFailure, Language, LanguageChoice, LocationChoice, NamedChoice, RegionChange,
    RegionChoices, RegionConfig, RegionStatus, UserRegion, UserRegionStatus,
};
use syspilot_proto::sensor::{DeviceClass, DeviceInfo, Sample, SensorInfo, SensorKind, SensorList};
use syspilot_proto::tuning::{
    TunedDevice, TuningControl, TuningDevice, TuningKind, TuningSetting, TuningState, TuningStatus,
    TuningUnit, check_values,
};

use crate::backend::{Backend, Change, Failure, Listener};
use crate::model::{Hardware, Snapshot, unix_now};

/// Which situation the demo plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    /// Elevated, driver ready, a few entries needing attention.
    Healthy,
    /// As `Healthy`, but PawnIO is not installed.
    NoDriver,
    /// The app runs without administrator rights.
    StandardUser,
    /// The service is not running.
    Stopped,
    /// A build with fan control, on a board whose entry is validated: three
    /// channels with a curve each, one of them in fail-safe.
    FanControl,
    /// A build with fan control, on a board whose entry is not validated:
    /// the curves are shown and not followed.
    FanReadOnly,
    /// A build with fan control, but PawnIO is not installed.
    FanNoDriver,
    /// A build with fan control, on a board that is not in the catalog.
    FanUnknownBoard,
    /// As `Healthy`, and a newer version of SysPilot has been found.
    UpdateAvailable,
    /// As `Healthy`, but the tuning values are held back: Windows did not
    /// shut down normally after they were last set.
    TuningHeld,
    /// As `Healthy`, on a PC with no device that can be tuned.
    TuningNone,
    /// As `Healthy`, but something kept changing the power settings, so
    /// SysPilot stopped putting them back.
    PowerHeld,
    /// As `Healthy`, on a desktop PC: no battery and no lid, so the Power
    /// page has one plan and one value per setting.
    PowerDesktop,
    /// As `Healthy`, but the service could not read the power plans: the
    /// Power page says why and leaves the plan parts out.
    PowerUnreadable,
    /// As `Healthy`, but something kept changing the time and language
    /// settings, so SysPilot stopped putting them back, and the last clock
    /// sync failed.
    RegionHeld,
    /// As `Healthy`, but something kept changing the memory management
    /// settings, so SysPilot stopped putting them back.
    MmAgentHeld,
    /// As `Healthy`, but the status, the system information and the list of
    /// sensors come [`SLOW_HARDWARE`] after the rest, as they do from a
    /// service whose sensor worker takes long to look at the machine (decision
    /// 68): the pages that show them say they're loading meanwhile.
    SlowHardware,
}

/// How long the service of [`Scenario::SlowHardware`] takes to answer what
/// waits for its sensor worker: how long the worker's look took where this was
/// measured.
const SLOW_HARDWARE: Duration = Duration::from_millis(1200);

impl Scenario {
    /// Every scenario. [`Self::parse`] reads names from here and
    /// [`Self::name`] is an exhaustive match, so a scenario has one name and
    /// the parser and the capture scripts see the same list.
    pub(crate) const ALL: [Self; 17] = [
        Self::Healthy,
        Self::NoDriver,
        Self::StandardUser,
        Self::Stopped,
        Self::FanControl,
        Self::FanReadOnly,
        Self::FanNoDriver,
        Self::FanUnknownBoard,
        Self::UpdateAvailable,
        Self::TuningHeld,
        Self::TuningNone,
        Self::PowerHeld,
        Self::PowerDesktop,
        Self::PowerUnreadable,
        Self::RegionHeld,
        Self::MmAgentHeld,
        Self::SlowHardware,
    ];

    /// The value of `--demo` that plays this scenario.
    const fn name(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::NoDriver => "no-driver",
            Self::StandardUser => "standard-user",
            Self::Stopped => "stopped",
            Self::FanControl => "fan-control",
            Self::FanReadOnly => "fan-read-only",
            Self::FanNoDriver => "fan-no-driver",
            Self::FanUnknownBoard => "fan-unknown-board",
            Self::UpdateAvailable => "update-available",
            Self::TuningHeld => "tuning-held",
            Self::TuningNone => "tuning-none",
            Self::PowerHeld => "power-held",
            Self::PowerDesktop => "power-desktop",
            Self::PowerUnreadable => "power-unreadable",
            Self::RegionHeld => "region-held",
            Self::MmAgentHeld => "mmagent-held",
            Self::SlowHardware => "slow-hardware",
        }
    }

    /// How long the list of sensors takes in this scenario.
    fn hardware_delay(self) -> Duration {
        if self == Self::SlowHardware { SLOW_HARDWARE } else { Duration::ZERO }
    }

    /// Parses the value of `--demo`.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scenario| scenario.name() == name)
    }

    /// Whether PawnIO is installed in this scenario, and with it the
    /// sensors that need it.
    fn driver_ready(self) -> bool {
        !matches!(self, Self::NoDriver | Self::FanNoDriver)
    }

    /// Whether the build has fan control in this scenario.
    fn has_fan_control(self) -> bool {
        matches!(
            self,
            Self::FanControl | Self::FanReadOnly | Self::FanNoDriver | Self::FanUnknownBoard
        )
    }
}

/// A demo sensor: its description and the wave it follows.
struct Wave {
    device: u32,
    key: &'static str,
    label: &'static str,
    kind: SensorKind,
    driver: bool,
    base: f64,
    swing: f64,
    period_secs: f64,
}

const fn wave(
    device: u32,
    key: &'static str,
    label: &'static str,
    kind: SensorKind,
    driver: bool,
    (base, swing, period_secs): (f64, f64, f64),
) -> Wave {
    Wave { device, key, label, kind, driver, base, swing, period_secs }
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB: f64 = 1024.0 * 1024.0;

const DEVICES: [(&str, DeviceClass); 6] = [
    ("Example Core 8-Core Processor", DeviceClass::Cpu),
    ("Example Graphics 4070", DeviceClass::Gpu),
    ("Memory", DeviceClass::Memory),
    ("Example NVMe SSD 1TB", DeviceClass::Storage),
    ("Example Z790 board", DeviceClass::Board),
    ("Ethernet", DeviceClass::Network),
];

const WAVES: [Wave; 25] = [
    wave(0, "cpu0.load", "Total", SensorKind::Load, false, (18.0, 14.0, 23.0)),
    wave(0, "cpu.package.temp", "Package", SensorKind::Temperature, true, (52.0, 9.0, 31.0)),
    wave(0, "cpu.package.power", "Package power", SensorKind::Power, true, (38.0, 22.0, 23.0)),
    wave(0, "cpu0.frequency", "Clock", SensorKind::Frequency, false, (4300.0, 600.0, 17.0)),
    wave(0, "cpu0.core0.temp", "Core 1", SensorKind::Temperature, true, (50.0, 10.0, 19.0)),
    wave(0, "cpu0.core1.temp", "Core 2", SensorKind::Temperature, true, (49.0, 8.0, 27.0)),
    wave(1, "gpu0.load", "Load", SensorKind::Load, false, (9.0, 8.0, 13.0)),
    wave(1, "gpu0.temp", "Temperature", SensorKind::Temperature, false, (44.0, 4.0, 41.0)),
    wave(
        1,
        "gpu0.memory.used",
        "Dedicated memory used",
        SensorKind::Data,
        false,
        (2.1 * GIB, 0.3 * GIB, 37.0),
    ),
    wave(2, "memory.load", "Load", SensorKind::Load, false, (41.0, 3.0, 53.0)),
    wave(2, "memory.used", "Used", SensorKind::Data, false, (13.1 * GIB, 0.9 * GIB, 53.0)),
    wave(3, "disk0.temp", "Temperature", SensorKind::Temperature, false, (39.0, 2.0, 61.0)),
    wave(3, "disk0.read", "Read", SensorKind::Throughput, false, (9.0 * MIB, 9.0 * MIB, 11.0)),
    wave(3, "disk0.write", "Write", SensorKind::Throughput, false, (3.0 * MIB, 3.0 * MIB, 7.0)),
    wave(4, "board.fan1", "CPU fan", SensorKind::Fan, true, (910.0, 160.0, 31.0)),
    wave(4, "board.fan2", "Rear fan", SensorKind::Fan, true, (640.0, 60.0, 43.0)),
    wave(4, "board.fan3", "Front fan", SensorKind::Fan, true, (700.0, 50.0, 29.0)),
    wave(4, "board.temp1", "Motherboard", SensorKind::Temperature, true, (36.0, 1.5, 71.0)),
    // Raw inputs as a real chip reports them, including one nothing is
    // wired to: the app must fold these away and not call 103 °C hot.
    wave(4, "board.temp.auxtin1", "AUXTIN1", SensorKind::Temperature, true, (103.0, 0.0, 1.0)),
    wave(4, "board.vin0", "VIN0", SensorKind::Voltage, true, (1.2, 0.01, 17.0)),
    wave(4, "board.pwm1", "Fan 1 duty", SensorKind::Duty, true, (46.0, 3.0, 31.0)),
    wave(4, "board.pwm2", "Fan 2 duty", SensorKind::Duty, true, (42.0, 4.0, 43.0)),
    wave(4, "board.pwm3", "Fan 3 duty", SensorKind::Duty, true, (35.0, 3.0, 29.0)),
    wave(5, "net0.down", "Download", SensorKind::Throughput, false, (0.6 * MIB, 0.6 * MIB, 9.0)),
    wave(5, "net0.up", "Upload", SensorKind::Throughput, false, (0.05 * MIB, 0.05 * MIB, 5.0)),
];

/// Fan 3 while its channel is in fail-safe: duty and speed pinned high, as a
/// fan held at full speed reads.
const FAIL_SAFE_WAVES: [Wave; 2] = [
    wave(4, "board.fan3", "Front fan", SensorKind::Fan, true, (1780.0, 15.0, 19.0)),
    wave(4, "board.pwm3", "Fan 3 duty", SensorKind::Duty, true, (100.0, 0.0, 1.0)),
];

/// The waves a scenario plays, in sensor ID order.
fn waves_for(scenario: Scenario) -> Vec<&'static Wave> {
    WAVES
        .iter()
        .filter(|wave| scenario.driver_ready() || !wave.driver)
        .map(|wave| {
            let held = FAIL_SAFE_WAVES.iter().find(|held| held.key == wave.key);
            if scenario == Scenario::FanControl { held.unwrap_or(wave) } else { wave }
        })
        .collect()
}

/// Mutable part of the demo.
struct DemoState {
    processes: Vec<syspilot_proto::process::ProcessRow>,
    rules: syspilot_proto::process_policy::Report,
    originals: std::collections::BTreeMap<
        syspilot_proto::process::ProcessId,
        syspilot_proto::process::Settings,
    >,
    snapshot: Snapshot,
    /// One sender per open listener, to announce data changes.
    listeners: Vec<mpsc::Sender<()>>,
}

/// How long a listener of the demo waits for a change before it reports the
/// next sample: the service samples once a second.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);

/// A backend that plays a [`Scenario`] from memory.
pub struct DemoBackend {
    scenario: Scenario,
    /// Built on first use; see [`DemoBackend::new`].
    state: OnceLock<Mutex<DemoState>>,
    /// What a listener waits for a change before it reports a sample.
    sample_every: Duration,
    /// How long [`Backend::load_hardware`] takes. A [`Backend::load`] has what
    /// it reads without it: a service whose worker has looked at once answers at once.
    hardware_delay: Duration,
}

fn entry(
    id: &str,
    enabled: bool,
    state: ActionState,
    current: &str,
    drift_count: u32,
) -> EntryStatus {
    EntryStatus {
        id: id.to_owned(),
        enabled,
        state: state.clone(),
        actions: vec![ActionStatus { state, current: current.to_owned() }],
        drift_count,
        last_drift_unix: (drift_count > 0).then(|| unix_now() - 5400),
        choice: None,
    }
}

/// States that make the demo interesting; every other entry is off.
fn scripted_states() -> Vec<EntryStatus> {
    let applied = |id, restored| entry(id, true, ActionState::Compliant, "dword:0", restored);
    vec![
        applied("privacy.advertising-id", 0),
        applied("privacy.tailored-experiences", 2),
        applied("privacy.feedback-requests", 0),
        applied("privacy.diagnostic-data-required", 7),
        applied("privacy.activity-history", 0),
        applied("performance.background-apps", 0),
        applied("other.start-recommendations", 1),
        applied("security.llmnr", 0),
        applied("security.smb1-server", 0),
        entry(
            "privacy.web-search",
            true,
            ActionState::Contested { retry_in_secs: 840 },
            "dword:0",
            23,
        ),
        entry(
            "security.memory-integrity",
            true,
            ActionState::NotEnforceable {
                reason: SystemError {
                    context: r"write HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity\Enabled".into(),
                    kind: SystemErrorKind::AccessDenied,
                    code: 5,
                },
            },
            "dword:0",
            0,
        ),
        entry(
            "privacy.recall-snapshots",
            false,
            ActionState::NotApplicable {
                reason: Inapplicable::NeedsBuild { min: 26100, current: 22631 },
            },
            "(absent)",
            0,
        ),
        entry("other.transparency", false, ActionState::Compliant, "dword:0", 0),
        entry("security.audit-secure-boot", false, ActionState::Compliant, "dword:1", 0),
        entry(
            "security.audit-secure-boot-certificates",
            false,
            ActionState::Different,
            "dword:0",
            0,
        ),
        entry("security.audit-uac-enabled", false, ActionState::Compliant, "dword:1", 0),
        entry("security.audit-uac-secure-desktop", false, ActionState::Compliant, "dword:1", 0),
        entry("security.audit-uac-secure-ui-paths", false, ActionState::Compliant, "dword:1", 0),
        entry("security.audit-smart-app-control", false, ActionState::Compliant, "dword:1", 0),
        entry("custom.keep-numlock", true, ActionState::Compliant, "sz:2", 3),
    ]
}

/// A current value for a tweak the demo has no script for, in the form the
/// engine reports for its kind of action.
fn unscripted_current(actions: &[Action]) -> &'static str {
    match actions.first() {
        Some(Action::Power(_)) => "AC 5, DC 5",
        Some(Action::Service(_)) => "manual",
        _ => "(absent)",
    }
}

/// The value `action` leaves in place, in the form the engine reports it.
fn value_in_place(action: &Action) -> String {
    let index = |value: Option<u32>| value.map_or("-".to_owned(), |value| value.to_string());
    match action {
        Action::Registry(registry) => registry.data.to_string(),
        Action::Service(service) => service.start.to_string(),
        Action::Power(power) => format!("AC {}, DC {}", index(power.ac), index(power.dc)),
        Action::Command(_) => String::new(),
    }
}

/// Has an entry in place report what its actions set, as the service would:
/// a page that shows "Applied" beside another value would teach a review the
/// wrong thing.
fn report_in_place(status: &mut EntryStatus, tweak: &Tweak) {
    if status.state != ActionState::Compliant {
        return;
    }
    let Some(actions) = tweak.actions_for(status.choice.as_deref()) else { return };
    let report =
        |action| ActionStatus { state: ActionState::Compliant, current: value_in_place(action) };
    status.actions = actions.iter().map(report).collect();
}

fn states_for(catalog: &Catalog) -> Vec<EntryStatus> {
    let scripted = scripted_states();
    let mut states: Vec<EntryStatus> = catalog
        .tweaks
        .iter()
        .map(|tweak| {
            let found = scripted.iter().find(|status| status.id == tweak.id).cloned();
            let mut status = found.unwrap_or_else(|| {
                let current = unscripted_current(&tweak.actions);
                entry(&tweak.id, false, ActionState::Different, current, 0)
            });
            if status.enabled {
                status.choice = tweak.default_choice().map(|choice| choice.key.clone());
                report_in_place(&mut status, tweak);
            }
            status
        })
        .collect();
    states.extend(scripted.into_iter().filter(|status| status.id.starts_with("custom.")));
    states
}

fn profile_for(states: &[EntryStatus]) -> Profile {
    Profile {
        enabled: states
            .iter()
            .filter(|status| status.enabled && !status.id.starts_with("custom."))
            .map(|status| status.id.clone())
            .collect(),
        custom: vec![CustomAction {
            id: "custom.keep-numlock".into(),
            title: "Keep Num Lock on at sign-in".into(),
            enabled: true,
            action: Action::Registry(RegistryAction {
                scope: Scope::User,
                key: r"Control Panel\Keyboard".into(),
                name: "InitialKeyboardIndicators".into(),
                data: RegData::Sz("2".into()),
            }),
            triggers: Vec::new(),
        }],
        ..Profile::default()
    }
}

/// The demo's plan-switch line, as the service sends it.
fn switched_to_battery_plan() -> HistoryNote {
    HistoryNote::PowerSwitched {
        plan: PlanRef { guid: DEMO_QUIET_PLAN.into(), name: Some("Quiet on battery".into()) },
        on_battery: true,
    }
}

/// The demo card's line about values set again, as the service sends it. The
/// card's setting lists two values (see [`tuning_settings`]).
const SET_AFTER_RESTART: HistoryNote =
    HistoryNote::TuningSetAgain { count: 2, cause: HistoryCause::Restart };

fn history(scenario: Scenario) -> Vec<HistoryEvent> {
    let now = unix_now();
    let event = |ago: u64, id: &str, kind, detail: &str| HistoryEvent {
        unix_secs: now - ago,
        id: id.to_owned(),
        kind,
        detail: detail.to_owned(),
        note: None,
    };
    let noted = |ago: u64, id: &str, kind, detail: &str, note: HistoryNote| HistoryEvent {
        unix_secs: now - ago,
        id: id.to_owned(),
        kind,
        detail: detail.to_owned(),
        note: Some(note),
    };
    let mut events = vec![
        noted(
            95,
            "privacy.web-search",
            HistoryKind::Contested,
            r"HKCU\Software\Policies\Microsoft\Windows\Explorer\DisableSearchBoxSuggestions = dword:1",
            HistoryNote::Contested { value: "dword:0".into(), retry_secs: 900 },
        ),
        event(
            160,
            "privacy.web-search",
            HistoryKind::Restored,
            r"HKCU\Software\Policies\Microsoft\Windows\Explorer\DisableSearchBoxSuggestions: dword:0 → dword:1",
        ),
        noted(
            1500,
            POWER_HISTORY_ID,
            HistoryKind::Restored,
            "",
            HistoryNote::PowerPutBack {
                plan_in_use: None,
                settings: vec![PlanCount {
                    plan: PlanRef { guid: BALANCED_PLAN.into(), name: Some("Balanced".into()) },
                    count: 2,
                }],
                switches: Vec::new(),
                cause: Some(HistoryCause::Wake),
            },
        ),
        // The line a laptop sees most: a plan switch when it's unplugged.
        noted(3000, POWER_HISTORY_ID, HistoryKind::Applied, "", switched_to_battery_plan()),
        event(
            5400,
            "privacy.diagnostic-data-required",
            HistoryKind::Restored,
            r"HKLM\SOFTWARE\Policies\Microsoft\Windows\DataCollection\AllowTelemetry: dword:3 → dword:1",
        ),
        noted(
            9100,
            "security.memory-integrity",
            HistoryKind::Refused,
            r"HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity\Enabled = dword:1",
            HistoryNote::NotEnforceable(SystemError {
                context: r"write HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity\Enabled".into(),
                kind: SystemErrorKind::AccessDenied,
                code: 5,
            }),
        ),
        event(
            86_400 + 300,
            "custom.keep-numlock",
            HistoryKind::Restored,
            r"HKCU\Control Panel\Keyboard\InitialKeyboardIndicators: sz:0 → sz:2",
        ),
        event(
            2 * 86_400,
            "security.smb1-server",
            HistoryKind::Applied,
            r"HKLM\SYSTEM\CurrentControlSet\Services\LanmanServer\Parameters\SMB1: (absent) → dword:0",
        ),
        event(
            2 * 86_400 + 40,
            "other.widgets",
            HistoryKind::Reverted,
            r"HKLM\SOFTWARE\Policies\Microsoft\Dsh\AllowNewsAndInterests: dword:0 → (absent)",
        ),
    ];
    if scenario == Scenario::PowerHeld {
        // The newest line, so that the history says what the Power page's
        // banner does.
        let held =
            noted(20, POWER_HISTORY_ID, HistoryKind::Contested, "", HistoryNote::PowerHeldBack);
        events.insert(0, held);
    }
    // A PC with no card to tune has no lines about one.
    if scenario != Scenario::TuningNone {
        let card = tuning_history_id(DEMO_CARD);
        // The driver forgot the card's two saved values over a restart.
        events.push(noted(4200, &card, HistoryKind::Restored, "", SET_AFTER_RESTART));
        if scenario == Scenario::TuningHeld {
            // The newest line, so that the history says what the card's
            // badge does.
            events.push(noted(10, &card, HistoryKind::Contested, "", HistoryNote::TuningHeld));
        }
        // The lines of the tuning go among the others by their time.
        events.sort_by_key(|event| std::cmp::Reverse(event.unix_secs));
    }
    events
}

fn sensors(scenario: Scenario) -> SensorList {
    SensorList {
        generation: 1,
        devices: DEVICES
            .iter()
            .map(|(name, class)| DeviceInfo { name: (*name).to_owned(), class: *class })
            .collect(),
        sensors: waves_for(scenario)
            .into_iter()
            .enumerate()
            .map(|(id, wave)| SensorInfo {
                id: id as u32,
                device: wave.device,
                key: wave.key.to_owned(),
                label: wave.label.to_owned(),
                kind: wave.kind,
                driver: wave.driver,
            })
            .collect(),
    }
}

/// The readings `tick` seconds into the demo.
fn sample(scenario: Scenario, tick: u64) -> Vec<Sample> {
    waves_for(scenario)
        .into_iter()
        .enumerate()
        .map(|(id, wave)| {
            let phase = tick as f64 / wave.period_secs * std::f64::consts::TAU;
            // A second, faster wave keeps the lines from looking drawn.
            let value = wave.base + wave.swing * (0.75 * phase.sin() + 0.25 * (phase * 3.7).cos());
            Sample { id: id as u32, value: Some(value.max(0.0)) }
        })
        .collect()
}

/// One channel of the demo board. The key is the duty sensor's, as in the
/// real service.
fn fan_channel(output: u8, label: &str, curve: &[(u8, u8)], sources: &[&str]) -> FanChannelStatus {
    FanChannelStatus {
        channel: format!("board.pwm{output}"),
        label: label.to_owned(),
        tach_sensor: Some(format!("board.fan{output}")),
        min_duty_pct: 30,
        curve: curve.iter().map(|&(temperature, duty)| CurvePoint(temperature, duty)).collect(),
        sources: sources.iter().map(|key| (*key).to_owned()).collect(),
        active: false,
        target_duty_pct: None,
        phase: FanPhase::Bios,
        problem: None,
    }
}

/// What the service would say about fans in `scenario`.
fn fans(scenario: Scenario) -> FanStatus {
    let cpu_curve = [(40, 30), (55, 45), (70, 75), (85, 100)];
    let case_curve = [(30, 30), (45, 40), (60, 70), (75, 100)];
    let board = "Example Z790 board";
    match scenario {
        Scenario::FanControl => {
            let following = |mut channel: FanChannelStatus, target| {
                channel.active = true;
                channel.phase = FanPhase::Manual;
                channel.target_duty_pct = Some(target);
                channel
            };
            let mut held =
                fan_channel(3, "Front fan", &[(35, 30), (60, 60), (80, 100)], &["board.temp2"]);
            held.active = true;
            held.phase = FanPhase::FailSafe;
            held.target_duty_pct = Some(100);
            held.problem = Some(FanProblem::FullSpeed {
                reason:
                    "(temperature source): expected a reading for `board.temp2` | received: none"
                        .into(),
                without_bus: false,
            });
            FanStatus {
                availability: FanAvailability::Controllable,
                board: board.into(),
                channels: vec![
                    following(fan_channel(1, "CPU fan", &cpu_curve, &["cpu.package.temp"]), 46),
                    following(
                        fan_channel(
                            2,
                            "Rear fan",
                            &case_curve,
                            &["board.temp1", "cpu.package.temp"],
                        ),
                        42,
                    ),
                    held,
                ],
            }
        }
        Scenario::FanReadOnly | Scenario::FanNoDriver => FanStatus {
            availability: FanAvailability::ReadOnly {
                reason: if scenario == Scenario::FanNoDriver {
                    FanReadOnly::NeedsDriver
                } else {
                    FanReadOnly::NotValidated
                },
            },
            board: board.into(),
            // As the board catalog lists them: curves on the first two, none
            // on the third. Nothing is followed.
            channels: vec![
                fan_channel(1, "Fan 1 (unverified)", &cpu_curve, &["cpu.package.temp"]),
                fan_channel(2, "Fan 2 (unverified)", &case_curve, &["board.temp1"]),
                fan_channel(3, "Fan 3 (unverified)", &[], &[]),
            ],
        },
        Scenario::FanUnknownBoard => FanStatus {
            availability: FanAvailability::ReadOnly { reason: FanReadOnly::NotInCatalog },
            board: String::new(),
            channels: Vec::new(),
        },
        _ => FanStatus::default(),
    }
}

/// The detail of the "Fan control" feature row.
fn fan_feature_detail(scenario: Scenario) -> (&'static str, Option<FeatureProblem>) {
    match scenario {
        Scenario::FanControl => ("Curves can run on Example Z790", None),
        Scenario::FanReadOnly => (
            "Fans are read-only: the board's entry hasn't been validated",
            Some(FeatureProblem::FansReadOnly(FanReadOnly::NotValidated)),
        ),
        Scenario::FanUnknownBoard => (
            "Fans are read-only: the board isn't in the catalog",
            Some(FeatureProblem::FansReadOnly(FanReadOnly::NotInCatalog)),
        ),
        Scenario::FanNoDriver => ("Needs PawnIO", Some(FeatureProblem::NeedsDriver)),
        _ => ("Not part of this version", Some(FeatureProblem::NotInBuild)),
    }
}

/// Key of the demo's graphics card.
const DEMO_CARD: &str = "gpu.example-4070.bus-1";
/// Key of a card the demo's profile still has values for, though it was
/// taken out of the PC.
const DEMO_ABSENT_CARD: &str = "gpu.example-1050.bus-2";

/// The controls of the demo's graphics card, all at the driver's defaults.
fn tuning_controls() -> Vec<TuningControl> {
    let control =
        |key: String, kind, state, unit, (min, max, default): (i32, i32, i32)| TuningControl {
            key,
            kind,
            state,
            unit,
            min,
            max,
            step: 1,
            default,
            current: default,
            wanted: None,
        };
    let alone = |key: &str, kind, unit, range| control(key.to_owned(), kind, None, unit, range);
    let mut controls = vec![
        alone("power-limit", TuningKind::PowerLimit, TuningUnit::Percent, (-50, 50, 0)),
        alone("temperature-limit", TuningKind::TemperatureLimit, TuningUnit::Celsius, (60, 90, 85)),
        alone("fan-max-speed", TuningKind::FanMaxSpeed, TuningUnit::Rpm, (1200, 3600, 3000)),
    ];
    let states = [(0, 300, 750), (1, 900, 850), (2, 1300, 950), (3, 1500, 1050)];
    for (state, clock, voltage) in states {
        controls.push(control(
            format!("core-p{state}-clock"),
            TuningKind::CoreClock,
            Some(state),
            TuningUnit::Megahertz,
            (300, 1800, clock),
        ));
        controls.push(control(
            format!("core-p{state}-voltage"),
            TuningKind::CoreVoltage,
            Some(state),
            TuningUnit::Millivolt,
            (700, 1150, voltage),
        ));
    }
    controls.push(control(
        "memory-p1-clock".to_owned(),
        TuningKind::MemoryClock,
        Some(1),
        TuningUnit::Megahertz,
        (1500, 2250, 2000),
    ));
    controls
}

/// What the demo's profile says about tuning in `scenario`.
fn tuning_settings(scenario: Scenario) -> Vec<TuningSetting> {
    if scenario == Scenario::TuningNone {
        return Vec::new();
    }
    let values = |values: &[(&str, i32)]| {
        values.iter().map(|(key, value)| ((*key).to_owned(), *value)).collect()
    };
    vec![
        TuningSetting {
            device: DEMO_CARD.into(),
            enabled: true,
            values: values(&[("power-limit", -10), ("core-p3-voltage", 1000)]),
        },
        TuningSetting {
            device: DEMO_ABSENT_CARD.into(),
            enabled: true,
            values: values(&[("power-limit", -20)]),
        },
    ]
}

/// What the service would say about tuning with `settings` in the profile:
/// the demo's card holds whatever it is asked to, unless `held`.
fn tuning(scenario: Scenario, settings: &[TuningSetting], held: bool) -> TuningStatus {
    if scenario == Scenario::TuningNone {
        return TuningStatus::default();
    }
    let setting = settings.iter().find(|setting| setting.device == DEMO_CARD);
    let enabled = setting.is_some_and(|setting| setting.enabled);
    let card = TunedDevice {
        key: DEMO_CARD.into(),
        name: "Example Graphics 4070".into(),
        interface: "Example graphics driver".into(),
        controls: tuning_controls(),
        problem: None,
    };
    let state = match (enabled, held) {
        (false, _) => TuningState::Unmanaged,
        (true, true) => TuningState::Held,
        (true, false) => TuningState::Applied,
    };
    let mut card = TuningDevice::reported(&card, setting, state);
    if enabled && !held {
        for control in &mut card.controls {
            control.current = control.expected();
        }
    }
    let absent = settings.iter().filter(|setting| setting.device != DEMO_CARD);
    let devices = std::iter::once(card).chain(absent.map(TuningDevice::missing)).collect();
    TuningStatus { devices, problem: None }
}

pub(crate) fn status(scenario: Scenario) -> ServiceStatus {
    let with_driver = scenario.driver_ready();
    let feature = |key: &str, title: &str, detail: &str, problem: Option<FeatureProblem>| Feature {
        key: key.to_owned(),
        title: title.to_owned(),
        available: problem.is_none(),
        detail: detail.to_owned(),
        problem,
    };
    // What the service says of a feature that needs the driver it lacks.
    let needs_driver = || ("Needs PawnIO", Some(FeatureProblem::NeedsDriver));
    let works = |detail| if with_driver { (detail, None) } else { needs_driver() };
    let (fan_detail, fan_problem) = fan_feature_detail(scenario);
    let (cpu, cpu_problem) = works("Example Core, 8 cores");
    let (board, board_problem) = works("Example Super I/O chip");
    let (memory, memory_problem) = if with_driver {
        (
            "i801 SMBus controller: 2 SPD device(s) in slot(s) 0, 2; 0 with a temperature sensor",
            Some(FeatureProblem::NoModuleSensor),
        )
    } else {
        needs_driver()
    };
    let (chipset, chipset_problem) = works("Example PCH, reads 48.0 °C");
    ServiceStatus {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        instance: "SysPilot-Demo".into(),
        uptime_secs: 3 * 86_400 + 4 * 3600 + 12 * 60,
        console: false,
        driver: if with_driver {
            DriverState::Ready { version: "2.2.0".into() }
        } else {
            DriverState::Missing
        },
        driver_url: "https://pawnio.eu/".into(),
        features: vec![
            feature("cpu-sensors", "Processor temperature and power", cpu, cpu_problem),
            feature("board-sensors", "Motherboard fans and temperatures", board, board_problem),
            feature("memory-sensors", "Memory module temperatures", memory, memory_problem),
            feature("chipset-sensors", "Chipset temperature", chipset, chipset_problem),
            feature("fan-control", "Fan control", fan_detail, fan_problem),
        ],
        subscribers: 1,
        sampling: true,
        os_build: 26_200,
        log_dir: r"C:\ProgramData\SysPilot\logs".into(),
        fan_control: scenario.has_fan_control(),
        fans: fans(scenario),
        update: UpdateStatus {
            mode: UpdateMode::Notify,
            state: if scenario == Scenario::UpdateAvailable {
                UpdateState::Available { version: DEMO_NEWER_VERSION.into() }
            } else {
                UpdateState::Idle
            },
            checked_unix: Some(unix_now().saturating_sub(3 * 3600)),
        },
        tuning: tuning(scenario, &tuning_settings(scenario), scenario == Scenario::TuningHeld),
        power: power_status(scenario),
        region: region_status(scenario),
        mmagent: mmagent_status(scenario),
        problems: Vec::new(),
    }
}

fn mmagent_status(scenario: Scenario) -> syspilot_proto::mmagent::MmAgentStatus {
    syspilot_proto::mmagent::MmAgentStatus {
        values: Some(syspilot_proto::mmagent::MmAgentSettings {
            application_launch_prefetching: true,
            application_pre_launch: true,
            memory_compression: true,
            operation_api: true,
            page_combining: false,
            max_operation_api_files: 512,
        }),
        busy: false,
        held_back: scenario == Scenario::MmAgentHeld,
        problems: Vec::new(),
    }
}

fn apply_mmagent(
    status: &mut syspilot_proto::mmagent::MmAgentStatus,
    config: &mut syspilot_proto::mmagent::MmAgentConfig,
    change: syspilot_proto::mmagent::MmAgentChange,
) -> Result<(), Failure> {
    use syspilot_proto::mmagent::MmAgentChange;
    if let Err(error) = change.validate() {
        return Err(Failure::Other(error.to_string()));
    }
    match change {
        MmAgentChange::Keep(on) => {
            config.enforce = on;
            if on {
                if let Some(values) = &status.values {
                    config.capture(values);
                }
            } else {
                config.clear_values();
            }
            status.held_back = false;
        }
        other => {
            let Some(values) = &mut status.values else {
                return Err(Failure::Other(
                    "Memory management settings haven't been read yet.".into(),
                ));
            };
            values.set(&other);
            if config.enforce {
                config.set(&other);
            }
            status.held_back = false;
        }
    }
    Ok(())
}

/// The demo user's SID, under which the profile keeps their settings.
const DEMO_SID: &str = "S-1-5-21-1000000000-2000000000-3000000000-1001";
/// US-International for Portuguese (Brazil).
const DEMO_US_INTERNATIONAL: &str = "0416:00020409";

/// A short version of what Windows offers, with the demo user's picks.
fn region_choices() -> RegionChoices {
    let named = |id: &str, name: &str| NamedChoice { id: id.into(), name: name.into() };
    let language =
        |tag: &str, name: &str, id: u16| LanguageChoice { tag: tag.into(), name: name.into(), id };
    let location = |id: u32, name: &str| LocationChoice { id, name: name.into() };
    RegionChoices {
        time_zones: vec![
            named("Pacific Standard Time", "(UTC-08:00) Pacific Time (US & Canada)"),
            named("Eastern Standard Time", "(UTC-05:00) Eastern Time (US & Canada)"),
            named("E. South America Standard Time", "(UTC-03:00) Brasilia"),
            named("UTC", "(UTC) Coordinated Universal Time"),
            named("GMT Standard Time", "(UTC+00:00) Dublin, Edinburgh, Lisbon, London"),
            named(
                "W. Europe Standard Time",
                "(UTC+01:00) Amsterdam, Berlin, Bern, Rome, Stockholm, Vienna",
            ),
            named("Tokyo Standard Time", "(UTC+09:00) Osaka, Sapporo, Tokyo"),
        ],
        languages: vec![
            language("de-DE", "German (Germany)", 0x0407),
            language("en-GB", "English (United Kingdom)", 0x0809),
            language("en-US", "English (United States)", 0x0409),
            language("es-ES", "Spanish (Spain)", 0x0c0a),
            language("fr-FR", "French (France)", 0x040c),
            language("ja-JP", "Japanese (Japan)", 0x0411),
            language("pt-BR", "Portuguese (Brazil)", 0x0416),
            language("pt-PT", "Portuguese (Portugal)", 0x0816),
        ],
        display_languages: vec!["en-US".into(), "pt-BR".into()],
        keyboards: vec![
            named("00000407", "German"),
            named("00000409", "US"),
            named("0000040C", "French"),
            named("00000411", "Japanese"),
            named("00000416", "Portuguese (Brazil ABNT)"),
            named("00000809", "United Kingdom"),
            named("0000080A", "Latin American"),
            named("00000816", "Portuguese"),
            named("00020409", "United States-International"),
        ],
        locations: vec![
            location(32, "Brazil"),
            location(94, "Germany"),
            location(122, "Japan"),
            location(193, "Portugal"),
            location(242, "United Kingdom"),
            location(244, "United States"),
        ],
    }
}

/// The demo user: Portuguese with the US-International keyboard first,
/// English second, Windows in English, Brazilian formats.
fn region_user() -> UserRegionStatus {
    UserRegionStatus {
        languages: vec![
            Language { tag: "pt-BR".into(), keyboards: vec![DEMO_US_INTERNATIONAL.into()] },
            Language { tag: "en-US".into(), keyboards: vec!["0409:00000409".into()] },
        ],
        default_keyboard: Some(DEMO_US_INTERNATIONAL.into()),
        display_language: Some("en-US".into()),
        format: Some("pt-BR".into()),
        location: Some(32),
        applying: false,
    }
}

/// What the service says when nothing of the power options can be read
/// while it keeps the plan, eight settings, hibernation and fast startup.
fn unreadable_power_problems() -> Vec<PowerProblem> {
    let denied = |context: &str| SystemError {
        context: context.into(),
        kind: SystemErrorKind::AccessDenied,
        code: 5,
    };
    let balanced = || PlanRef { guid: BALANCED_PLAN.into(), name: None };
    let setting = |key: &str| PowerProblem::SettingNotPutBack {
        setting: key.into(),
        plan: balanced(),
        error: denied("read power setting"),
    };
    vec![
        PowerProblem::PlanNotOn { plan: balanced(), error: denied("read the active power plan") },
        PowerProblem::SwitchNotPutBack {
            part: PowerPart::Hibernation,
            error: denied("read the power capabilities"),
        },
        PowerProblem::SwitchNotPutBack {
            part: PowerPart::FastStartup,
            error: denied("read the fast startup value"),
        },
        setting("display-off"),
        setting("sleep-after"),
        setting("hibernate-after"),
        PowerProblem::MoreNotPutBack(5),
        PowerProblem::Unread { part: PowerPart::Plans, error: denied("list the power plans") },
        PowerProblem::Unread {
            part: PowerPart::Hibernation,
            error: denied("read the power capabilities"),
        },
        PowerProblem::Unread {
            part: PowerPart::FastStartup,
            error: denied("read the fast startup value"),
        },
    ]
}

fn region_status(scenario: Scenario) -> RegionStatus {
    let held = scenario == Scenario::RegionHeld;
    RegionStatus {
        time_zone: Some("E. South America Standard Time".into()),
        auto_time_zone: Some(false),
        auto_time: Some(true),
        user: Some(region_user()),
        clock: ClockStatus {
            syncing: false,
            synced_unix: Some(unix_now().saturating_sub(if held { 2 * 86_400 } else { 300 })),
            problem: held.then_some(JobFailure::NoTimeServer),
        },
        held_back: held,
        problems: Vec::new(),
    }
}

/// What the demo's profile keeps of the time and language settings: all of
/// them, and the clock synced after applying.
fn region_config() -> RegionConfig {
    let user = region_user();
    RegionConfig {
        enforce: true,
        sync_clock: true,
        time_zone: Some("E. South America Standard Time".into()),
        auto_time_zone: Some(false),
        auto_time: Some(true),
        users: vec![UserRegion {
            sid: DEMO_SID.into(),
            languages: user.languages,
            default_keyboard: user.default_keyboard,
            display_language: user.display_language,
            format: user.format,
            location: user.location,
        }],
    }
}

/// Applies a time and language change the way the service would, on the
/// demo's status and profile. A user's change is done at once: the demo has
/// no job to wait for.
fn apply_region(
    status: &mut RegionStatus,
    config: &mut RegionConfig,
    change: &RegionChange,
) -> Result<(), Failure> {
    change
        .validate()
        .map_err(|problem| Failure::Refused(RefusalReason::Invalid(problem.to_string())))?;
    let choices = region_choices();
    let user = status.user.get_or_insert_with(region_user);
    match change {
        RegionChange::Enforce(on) => {
            *config = if *on {
                RegionConfig { sync_clock: config.sync_clock, ..region_config() }
            } else {
                RegionConfig { sync_clock: config.sync_clock, ..RegionConfig::default() }
            };
            return Ok(());
        }
        RegionChange::SyncClock(on) => {
            config.sync_clock = *on;
            return Ok(());
        }
        RegionChange::SyncNow => {
            status.clock = ClockStatus { synced_unix: Some(unix_now()), ..ClockStatus::default() };
            return Ok(());
        }
        RegionChange::TimeZone(id) => {
            if !choices.time_zones.iter().any(|zone| zone.id == *id) {
                return Err(Failure::Refused(RefusalReason::TimeZoneNotSet {
                    error: SystemError {
                        context: format!("set time zone {id}"),
                        kind: SystemErrorKind::NotFound,
                        code: 2,
                    },
                    still_off: None,
                }));
            }
            status.time_zone = Some(id.clone());
            status.auto_time_zone = Some(false);
        }
        RegionChange::AutoTimeZone(on) => status.auto_time_zone = Some(*on),
        RegionChange::AutoTime(on) => status.auto_time = Some(*on),
        RegionChange::Languages { languages, default_keyboard } => {
            user.languages.clone_from(languages);
            user.default_keyboard.clone_from(default_keyboard);
        }
        RegionChange::DisplayLanguage(tag) => user.display_language = Some(tag.clone()),
        RegionChange::Format(tag) => user.format = Some(tag.clone()),
        RegionChange::Location(id) => user.location = Some(*id),
    }
    if config.enforce {
        let user = user.clone();
        config.time_zone = status.time_zone.clone().filter(|_| status.auto_time_zone != Some(true));
        config.auto_time_zone = status.auto_time_zone;
        config.auto_time = status.auto_time;
        let kept = config.user_mut(DEMO_SID);
        kept.languages = user.languages;
        kept.default_keyboard = user.default_keyboard;
        kept.display_language = user.display_language;
        kept.format = user.format;
        kept.location = user.location;
    }
    Ok(())
}

/// The demo's custom plan.
const DEMO_QUIET_PLAN: &str = "5c7e2a91-3d4b-4f6a-8e1c-9b0d2f4a6c8e";
/// Windows' High performance plan.
const DEMO_HIGH_PLAN: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";

/// A plan with a value for every setting the page knows: `screen` and
/// `sleep` minutes plugged in and on battery, the rest as Windows ships it.
fn demo_plan(guid: &str, name: &str, screen: (u32, u32), sleep: (u32, u32)) -> PowerPlanStatus {
    let values = POWER_SETTINGS.iter().map(|spec| {
        let (plugged_in, battery) = match spec.key {
            "display-off" => (screen.0 * 60, screen.1 * 60),
            "sleep-after" => (sleep.0 * 60, sleep.1 * 60),
            "hibernate-after" => (0, 180 * 60),
            "power-button" | "sleep-button" | "lid-close" => (1, 1),
            "energy-saver-at" => (0, 30),
            "low-battery-level" => (10, 10),
            "critical-battery-level" => (5, 5),
            "critical-battery-action" => (2, 2),
            "wake-timers" => (1, 2),
            "usb-selective-suspend" => (1, 1),
            "pcie-link-state" => (0, 2),
            "processor-maximum" | "processor-maximum-fast-cores" => (100, 100),
            "processor-boost" => (2, 2),
            _ => (0, 0),
        };
        PowerSettingValue { setting: spec.key.to_owned(), plugged_in, battery }
    });
    PowerPlanStatus { guid: guid.to_owned(), name: name.to_owned(), values: values.collect() }
}

/// A laptop with three plans: Balanced in use, a copy for quiet work on
/// battery and High performance. A desktop in the `PowerDesktop` scenario.
fn power_status(scenario: Scenario) -> PowerStatus {
    let laptop = scenario != Scenario::PowerDesktop;
    let unreadable = scenario == Scenario::PowerUnreadable;
    let plans = if unreadable {
        Vec::new()
    } else {
        vec![
            demo_plan(BALANCED_PLAN, "Balanced", (10, 5), (30, 15)),
            demo_plan(DEMO_HIGH_PLAN, "High performance", (15, 10), (0, 30)),
            demo_plan(DEMO_QUIET_PLAN, "Quiet on battery", (5, 3), (15, 10)),
        ]
    };
    PowerStatus {
        plans,
        active_plan: BALANCED_PLAN.into(),
        on_battery: false,
        hardware: PowerHardware {
            battery: laptop,
            lid: laptop,
            power_button: true,
            sleep_button: false,
            mixed_cores: laptop,
        },
        // A read that failed is `None`, not off.
        hibernation: (!unreadable).then_some(true),
        fast_startup: (!unreadable).then_some(true),
        held_back: scenario == Scenario::PowerHeld,
        // What the service says when nothing can be read while it keeps the
        // plan, eight settings, hibernation and fast startup: what it could
        // not put back, then each read that failed, a line for each with
        // Windows' reason. The plan and the two switches are always named;
        // of the eight settings it names three and counts the other five,
        // as the service caps them. With the plan list unread, a plan is
        // named by its GUID.
        problems: if unreadable { unreadable_power_problems() } else { Vec::new() },
    }
}

/// What the demo's profile keeps of the power options: Balanced plugged in,
/// the quiet plan on battery, and fast startup as it is.
fn power_config() -> PowerConfig {
    PowerConfig {
        enforce: true,
        plugged_in_plan: Some(BALANCED_PLAN.into()),
        battery_plan: Some(DEMO_QUIET_PLAN.into()),
        hibernation: Some(true),
        fast_startup: Some(true),
        values: Vec::new(),
    }
}

/// Applies a power change the way the service would, on the demo's status
/// and profile.
fn apply_power(
    status: &mut PowerStatus,
    config: &mut PowerConfig,
    change: &PowerChange,
) -> Result<(), Failure> {
    let refuse = Failure::Refused;
    let no_plan = |plan: &str| refuse(RefusalReason::NoPowerPlan { plan: plan.to_owned() });
    change.validate().map_err(|problem| refuse(RefusalReason::Invalid(problem.to_string())))?;
    let exists = |status: &PowerStatus, guid: &str| status.plan(guid).is_some();
    match change {
        PowerChange::Enforce(on) => {
            // As the service does, keeping starts from what is in effect, so
            // it needs both switches read.
            if *on && (status.hibernation.is_none() || status.fast_startup.is_none()) {
                return Err(refuse(RefusalReason::WindowsDidNot {
                    action: WindowsAction::ReadHibernation,
                    error: SystemError {
                        context: "read the power capabilities".into(),
                        kind: SystemErrorKind::AccessDenied,
                        code: 5,
                    },
                }));
            }
            config.enforce = *on;
            config.hibernation = status.hibernation.filter(|_| *on);
            config.fast_startup = status.fast_startup.filter(|_| *on);
            if !on {
                config.values.clear();
            }
        }
        PowerChange::Plans { plugged_in, battery } => {
            let mut named = [plugged_in, battery].into_iter().flatten();
            if let Some(missing) = named.find(|guid| !exists(status, guid)) {
                return Err(no_plan(missing));
            }
            config.plugged_in_plan.clone_from(plugged_in);
            config.battery_plan.clone_from(battery);
            if let Some(plan) = config.plan_for(status.on_battery) {
                status.active_plan = plan.to_owned();
            }
        }
        PowerChange::Value { plan, setting, plugged_in, battery } => {
            let value = status
                .plans
                .iter_mut()
                .find(|listed| listed.guid == *plan)
                .and_then(|listed| listed.values.iter_mut().find(|value| value.setting == *setting))
                .ok_or_else(|| refuse(RefusalReason::Invalid(format!("(setting): {setting:?}"))))?;
            value.plugged_in = plugged_in.unwrap_or(value.plugged_in);
            value.battery = battery.unwrap_or(value.battery);
        }
        PowerChange::Hibernation(on) => {
            // Fast startup keeps its value: Windows holds it while
            // hibernation is off, and the page shows it off meanwhile.
            status.hibernation = Some(*on);
            if config.enforce {
                config.hibernation = Some(*on);
            }
        }
        PowerChange::FastStartup(on) => {
            if *on && status.hibernation != Some(true) {
                return Err(refuse(RefusalReason::FastStartupNeedsHibernation));
            }
            status.fast_startup = Some(*on);
            if config.enforce {
                config.fast_startup = Some(*on);
            }
        }
        PowerChange::CreatePlan { from, name } => {
            let copy = status.plan(from).ok_or_else(|| no_plan(from))?;
            // A GUID the demo has not used yet.
            let guid = (1..)
                .map(|number: u32| format!("00000000-0000-4000-8000-{number:012x}"))
                .find(|guid| !exists(status, guid))
                .unwrap_or_default();
            let plan = PowerPlanStatus { guid, name: name.clone(), values: copy.values.clone() };
            status.plans.push(plan);
        }
        PowerChange::RenamePlan { plan, name } => {
            let listed = status
                .plans
                .iter_mut()
                .find(|listed| listed.guid == *plan)
                .ok_or_else(|| no_plan(plan))?;
            listed.name.clone_from(name);
        }
        PowerChange::DeletePlan { plan } => {
            // As the service: a PC without a battery lets its battery plan go.
            if !status.hardware.battery && config.battery_plan.as_ref() == Some(plan) {
                config.battery_plan = None;
            }
            if *plan == status.active_plan {
                return Err(refuse(RefusalReason::PlanInUse));
            }
            let mut used = [&config.plugged_in_plan, &config.battery_plan].into_iter().flatten();
            if used.any(|guid| guid == plan) {
                return Err(refuse(RefusalReason::PlanChosen));
            }
            status.plans.retain(|listed| listed.guid != *plan);
        }
    }
    Ok(())
}

/// The version the demo pretends has been published.
const DEMO_NEWER_VERSION: &str = "9.9.0";

fn system() -> SystemInfo {
    let rows = |rows: &[(&str, &str)]| {
        rows.iter().map(|(label, value)| ((*label).to_owned(), (*value).to_owned())).collect()
    };
    SystemInfo {
        summary: SystemSummary {
            computer: "DEMO-PC".into(),
            model: "Example Z790 board".into(),
            cpu: "Example Core 8-Core Processor".into(),
            gpus: vec!["Example Graphics 4070".into()],
            memory_bytes: 32 * 1024 * 1024 * 1024,
            os: "Windows 11 Pro 25H2 (build 26200)".into(),
            bios: "Example BIOS 1.20, 2026-03-14".into(),
        },
        sections: vec![
            InfoSection {
                title: "Processor".into(),
                rows: rows(&[
                    ("Name", "Example Core 8-Core Processor"),
                    ("Cores", "8"),
                    ("Threads", "16"),
                    ("Base speed", "3.40 GHz"),
                    ("Virtualization", "Enabled"),
                ]),
            },
            InfoSection {
                title: "Memory module 1".into(),
                rows: rows(&[
                    ("Size", "16.0 GB"),
                    ("Type", "DDR5"),
                    ("Speed", "5600 MT/s"),
                    ("Slot", "DIMM A2"),
                ]),
            },
            InfoSection {
                title: "Memory module 2".into(),
                rows: rows(&[
                    ("Size", "16.0 GB"),
                    ("Type", "DDR5"),
                    ("Speed", "5600 MT/s"),
                    ("Slot", "DIMM B2"),
                ]),
            },
            InfoSection {
                title: "Storage".into(),
                rows: rows(&[
                    ("Example NVMe SSD 1TB", "931 GB, NVMe, healthy"),
                    ("C:", "412 GB free of 930 GB, NTFS, BitLocker on"),
                ]),
            },
            InfoSection {
                title: "Security".into(),
                rows: rows(&[("Secure Boot", "On"), ("TPM", "2.0"), ("BIOS mode", "UEFI")]),
            },
        ],
    }
}

impl DemoState {
    /// The state a demo of `scenario` starts from.
    fn new(scenario: Scenario) -> Self {
        let catalog = syspilot_text::catalog::english().clone();
        let states = states_for(&catalog);
        let elevated = scenario != Scenario::StandardUser;
        let snapshot = Snapshot {
            elevated,
            status: Some(status(scenario)),
            profile: elevated.then(|| Profile {
                tuning: tuning_settings(scenario),
                power: power_config(),
                region: region_config(),
                ..profile_for(&states)
            }),
            history: if elevated { history(scenario) } else { Vec::new() },
            sensors: sensors(scenario),
            system: system(),
            catalog: Arc::new(catalog),
            states,
        };
        Self {
            snapshot,
            listeners: Vec::new(),
            processes: demo_processes(),
            rules: Default::default(),
            originals: Default::default(),
        }
    }
}

impl DemoBackend {
    /// A demo playing `scenario`. Nothing is built yet: parsing the catalog
    /// takes a while, and this runs before the window exists.
    pub fn new(scenario: Scenario) -> Self {
        Self {
            scenario,
            state: OnceLock::new(),
            sample_every: SAMPLE_EVERY,
            hardware_delay: scenario.hardware_delay(),
        }
    }

    /// The demo with the hardware part taking `delay`, for tests that play
    /// a slow service without waiting as long as [`SLOW_HARDWARE`].
    #[cfg(test)]
    pub(crate) fn reading_hardware_after(self, delay: Duration) -> Self {
        Self { hardware_delay: delay, ..self }
    }

    /// The demo with listeners that wait `every` for a change before they
    /// report a sample, for tests that would otherwise wait a second for each.
    #[cfg(test)]
    pub(crate) fn sampling_every(self, every: Duration) -> Self {
        Self { sample_every: every, ..self }
    }

    /// The state, built on first use, which is the first load, off the
    /// thread that draws the window.
    fn state(&self) -> std::sync::MutexGuard<'_, DemoState> {
        let state = self.state.get_or_init(|| Mutex::new(DemoState::new(self.scenario)));
        // The state stays usable after a panic elsewhere: it is plain data.
        state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// What the service says to a request that needs an administrator.
fn administrator_required() -> Failure {
    Failure::Refused(RefusalReason::NeedsAdmin)
}

/// The state of the entry `id`, or the service's refusal for an unknown one.
fn entry_state<'a>(snapshot: &'a mut Snapshot, id: &str) -> Result<&'a mut EntryStatus, Failure> {
    snapshot
        .states
        .iter_mut()
        .find(|status| status.id == id)
        .ok_or_else(|| Failure::Refused(RefusalReason::NoEntry { id: id.to_owned() }))
}

/// Changes what is kept of several entries as one change, as the service
/// does: refused as a whole when one of them would be on without an entry it
/// requires, or not at its default while an entry that stays on requires it.
fn change_tweaks(snapshot: &mut Snapshot, changes: &[TweakChange]) -> Result<(), Failure> {
    let mut on = crate::model::enabled_entry_ids(snapshot);
    let mut choices = crate::model::kept_choices(snapshot);
    for TweakChange { id, keep } in changes {
        entry_state(snapshot, id)?;
        on.retain(|other| other != id);
        choices.remove(id);
        if *keep != Keep::LeaveAlone {
            on.push(id.clone());
        }
        let tweak = snapshot.catalog.get(id);
        let choice = match keep {
            Keep::LeaveAlone => None,
            Keep::Default => tweak.and_then(Tweak::default_choice),
            Keep::Choice(key) => tweak.and_then(|tweak| tweak.choice(key)),
        };
        if let Some(choice) = choice {
            choices.insert(id.clone(), choice.key.clone());
        }
    }
    let catalog = &snapshot.catalog;
    let names = |tweaks: Vec<&Tweak>| -> Vec<EntryName> {
        tweaks
            .iter()
            .map(|tweak| EntryName { id: tweak.id.clone(), title: tweak.title.clone() })
            .collect()
    };
    for TweakChange { id, .. } in changes {
        let title = catalog.get(id).map(|tweak| tweak.title.clone()).unwrap_or_default();
        let missing =
            if on.contains(id) { catalog.unmet_requirements(&on, &choices, id) } else { vec![] };
        if !missing.is_empty() {
            let (id, missing) = (id.clone(), names(missing));
            return Err(Failure::Refused(RefusalReason::Requires { id, title, missing }));
        }
        let mut dependents = catalog.enabled_dependents(&on, id);
        dependents.retain(|dependent| {
            let unmet = catalog.unmet_requirements(&on, &choices, &dependent.id);
            unmet.iter().any(|required| required.id == *id)
        });
        if !dependents.is_empty() {
            let (id, dependents) = (id.clone(), names(dependents));
            return Err(Failure::Refused(RefusalReason::RequiredBy { id, title, dependents }));
        }
    }
    for TweakChange { id, keep } in changes {
        let enabled = *keep != Keep::LeaveAlone;
        let tweak = snapshot.catalog.get(id).cloned();
        let status = entry_state(snapshot, id)?;
        status.enabled = enabled;
        status.choice = choices.get(id).cloned();
        status.drift_count = 0;
        status.state = if enabled { ActionState::Compliant } else { ActionState::Different };
        if let Some(tweak) = &tweak {
            let current = unscripted_current(&tweak.actions).to_owned();
            status.actions = vec![ActionStatus { state: status.state.clone(), current }];
            report_in_place(status, tweak);
        }
        if let Some(profile) = &mut snapshot.profile {
            profile.enabled.retain(|enabled_id| enabled_id != id);
            profile.choices.remove(id);
            if enabled {
                profile.enabled.push(id.clone());
            }
            if let Keep::Choice(key) = keep {
                profile.choices.insert(id.clone(), key.clone());
            }
        }
    }
    Ok(())
}

/// The service status and the profile, which only an administrator has.
fn status_and_profile(
    snapshot: &mut Snapshot,
) -> Result<(&mut ServiceStatus, &mut Profile), Failure> {
    match (&mut snapshot.status, &mut snapshot.profile) {
        (Some(status), Some(profile)) => Ok((status, profile)),
        _ => Err(administrator_required()),
    }
}

/// What the actions of the entry `id` set, one after another, as the
/// service's history line describes them; empty for an unknown entry.
fn described(snapshot: &Snapshot, id: &str) -> String {
    let tweak = snapshot.catalog.tweaks.iter().find(|tweak| tweak.id == id);
    let choices = crate::model::kept_choices(snapshot);
    let kept = tweak.and_then(|tweak| tweak.actions_for(choices.get(id).map(String::as_str)));
    let actions: Vec<&Action> = match &kept {
        Some(actions) => actions.iter().collect(),
        None => snapshot
            .profile
            .iter()
            .flat_map(|profile| &profile.custom)
            .filter(|custom| custom.id == id)
            .map(|custom| &custom.action)
            .collect(),
    };
    actions.iter().map(|action| action.describe()).collect::<Vec<_>>().join("; ")
}

/// Applies a request to the demo snapshot the way the service would.
fn apply(scenario: Scenario, snapshot: &mut Snapshot, request: &Request) -> Result<(), Failure> {
    // What the entry sets, as the service's line describes it. Nothing on
    // the PC changes: the demo only writes the line.
    let record = |snapshot: &mut Snapshot, id: &str, kind| {
        let event = HistoryEvent {
            unix_secs: unix_now(),
            id: id.to_owned(),
            kind,
            detail: described(snapshot, id),
            note: None,
        };
        snapshot.history.insert(0, event);
    };
    let turned = |ids: &[String], enabled: bool| -> Vec<TweakChange> {
        let keep = if enabled { Keep::Default } else { Keep::LeaveAlone };
        ids.iter().map(|id| TweakChange { id: id.clone(), keep: keep.clone() }).collect()
    };
    let change = |snapshot: &mut Snapshot, changes: &[TweakChange]| -> Result<(), Failure> {
        change_tweaks(snapshot, changes)?;
        for TweakChange { id, keep } in changes {
            let on = *keep != Keep::LeaveAlone;
            record(snapshot, id, if on { HistoryKind::Applied } else { HistoryKind::Reverted });
        }
        Ok(())
    };
    match request {
        Request::SetTweak { id, enabled } => {
            change(snapshot, &turned(std::slice::from_ref(id), *enabled))?;
        }
        Request::SetTweaks { ids, enabled } => change(snapshot, &turned(ids, *enabled))?,
        Request::ChangeTweaks(changes) => change(snapshot, changes)?,
        Request::Reapply { id } => {
            entry_state(snapshot, id)?.state = ActionState::Compliant;
            record(snapshot, id, HistoryKind::Restored);
        }
        Request::PutCustom(custom) => {
            let state =
                if custom.enabled { ActionState::Compliant } else { ActionState::Different };
            snapshot.states.retain(|status| status.id != custom.id);
            snapshot.states.push(entry(&custom.id, custom.enabled, state, "", 0));
            if let Some(profile) = &mut snapshot.profile {
                profile.custom.retain(|existing| existing.id != custom.id);
                profile.custom.push(custom.clone());
            }
            if custom.enabled {
                record(snapshot, &custom.id, HistoryKind::Applied);
            }
        }
        Request::RemoveCustom { id } => {
            snapshot.states.retain(|status| status.id != *id);
            if let Some(profile) = &mut snapshot.profile {
                profile.custom.retain(|existing| existing.id != *id);
            }
            record(snapshot, id, HistoryKind::Reverted);
        }
        Request::SetLogging(logging) => {
            if let Some(profile) = &mut snapshot.profile {
                profile.logging = logging.clone();
            }
        }
        Request::ClearHistory => snapshot.history.clear(),
        Request::SetUpdates(mode) => {
            if let Some(profile) = &mut snapshot.profile {
                profile.updates = *mode;
            }
            if let Some(status) = &mut snapshot.status {
                status.update.mode = *mode;
            }
        }
        // The demo finds nothing new and installs nothing: it only shows
        // what the app says meanwhile.
        Request::CheckForUpdate => {
            if let Some(status) = &mut snapshot.status {
                status.update.checked_unix = Some(unix_now());
            }
        }
        Request::InstallUpdate => {
            if let Some(status) = &mut snapshot.status {
                status.update.state = UpdateState::Installing;
            }
        }
        Request::SetTuning(settings) => {
            syspilot_proto::profile::validate_tuning(settings)
                .map_err(|problem| Failure::Refused(RefusalReason::Invalid(problem.to_string())))?;
            for setting in settings.iter().filter(|setting| setting.device == DEMO_CARD) {
                check_values(&tuning_controls(), &setting.values).map_err(|problem| {
                    Failure::Refused(RefusalReason::Invalid(problem.to_string()))
                })?;
            }
            if let Some(profile) = &mut snapshot.profile {
                profile.tuning.clone_from(settings);
            }
            // New values are the user's word: nothing is held back any more.
            if let Some(status) = &mut snapshot.status {
                status.tuning = tuning(scenario, settings, false);
            }
        }
        Request::ApplyTuning => {
            let settings = snapshot.profile.as_ref().map(|profile| profile.tuning.clone());
            if let Some(status) = &mut snapshot.status {
                status.tuning = tuning(scenario, &settings.unwrap_or_default(), false);
            }
        }
        // Nothing changes behind the demo's back, so a new look finds the same.
        Request::RefreshTuning => {}
        Request::ChangePower(change) => {
            let (status, profile) = status_and_profile(snapshot)?;
            apply_power(&mut status.power, &mut profile.power, change)?;
        }
        Request::ApplyPower => {
            if let Some(status) = &mut snapshot.status {
                status.power.held_back = false;
            }
        }
        Request::ChangeRegion(change) => {
            let (status, profile) = status_and_profile(snapshot)?;
            apply_region(&mut status.region, &mut profile.region, change)?;
        }
        Request::ApplyRegion => {
            if let Some(status) = &mut snapshot.status {
                status.region.held_back = false;
            }
        }
        Request::ChangeMmAgent(change) => {
            let (status, profile) = status_and_profile(snapshot)?;
            apply_mmagent(&mut status.mmagent, &mut profile.mmagent, change.clone())?;
        }
        Request::ApplyMmAgent => {
            if let Some(status) = &mut snapshot.status {
                status.mmagent.held_back = false;
            }
        }
        Request::RefreshMmAgent => {}
        _ => return Err(Failure::Other("The demo doesn't support this.".into())),
    }
    Ok(())
}

fn demo_processes() -> Vec<syspilot_proto::process::ProcessRow> {
    use syspilot_proto::process::{Eco, Priority, ProcessId, ProcessRow, Settings};
    [
        ("Browser.exe", 4380, 4.2, 812u64, Priority::Normal, Eco::System),
        ("Browser.exe", 8312, 0.4, 134, Priority::Low, Eco::On),
        ("Editor.exe", 1376, 2.7, 246, Priority::AboveNormal, Eco::Off),
        ("Indexer.exe", 6572, 1.1, 64, Priority::BelowNormal, Eco::On),
        ("Media player.exe", 7052, 6.5, 310, Priority::Normal, Eco::System),
        ("Recorder.exe", 2660, 0.8, 52, Priority::Realtime, Eco::Off),
    ]
    .into_iter()
    .map(|(name, pid, cpu, mb, priority, eco)| ProcessRow {
        name: name.into(),
        path: Some(format!(r"C:\Apps\{name}")),
        pid,
        id: Some(ProcessId { pid, created: 1 }),
        cpu: Some(cpu),
        memory: Some(mb * 1024 * 1024),
        settings: Settings { priority: Some(priority), eco: Some(eco) },
    })
    .collect()
}

impl DemoState {
    fn change_process(
        &mut self,
        change: &syspilot_proto::process_policy::Change,
    ) -> Result<(), Failure> {
        use syspilot_proto::{
            process::Settings,
            process_policy::{Change, same_image},
        };
        let (path, id, settings) = match change {
            Change::Once { path, id, settings } => (path, Some(*id), Some(*settings)),
            Change::Save(rule) => (&rule.path, None, Some(rule.settings)),
            Change::RetryRestore { path } => {
                if self.rules.rules.iter().any(|rule| same_image(&rule.path, path)) {
                    return Err(Failure::Other("A rule for this app is active again.".into()));
                }
                self.rules.pending_restorations.retain(|pending| !same_image(pending, path));
                (path, None, None)
            }
            Change::Remove { path } => (path, None, None),
        };
        let mut found = false;
        for row in &mut self.processes {
            if !row.path.as_deref().is_some_and(|image| same_image(image, path))
                || id.is_some() && id != row.id
            {
                continue;
            }
            found = true;
            let keep = matches!(change, Change::Save(rule) if rule.keep);
            let mut values = settings.unwrap_or_default();
            if id.is_none()
                && let Some(row_id) = row.id
            {
                let original = self.originals.remove(&row_id).unwrap_or_default();
                let managed =
                    Settings {
                        priority: values.priority.and(
                            original.priority.or(row
                                .settings
                                .priority
                                .filter(|_| keep || values.priority != row.settings.priority)),
                        ),
                        eco: values.eco.and(original.eco.or(
                            row.settings.eco.filter(|_| keep || values.eco != row.settings.eco),
                        )),
                    };
                if managed != Settings::default() {
                    self.originals.insert(row_id, managed);
                }
                values.priority = values.priority.or(original.priority);
                values.eco = values.eco.or(original.eco);
            }
            row.settings.priority = values.priority.or(row.settings.priority);
            row.settings.eco = values.eco.or(row.settings.eco);
        }
        if id.is_some() && !found {
            return Err(Failure::Other("The process has exited.".into()));
        }
        if id.is_none() {
            self.rules.rules.retain(|rule| !same_image(&rule.path, path));
        }
        if let Change::Save(rule) = change {
            self.rules.rules.push(rule.clone());
        }
        self.rules.history.insert(0, path.clone());
        Ok(())
    }
}

impl Backend for DemoBackend {
    fn processes(&self) -> Result<Vec<syspilot_proto::process::ProcessRow>, Failure> {
        Ok(self.state().processes.clone())
    }
    fn process_rules(&self) -> Result<syspilot_proto::process_policy::Report, Failure> {
        let state = self.state();
        if !state.snapshot.elevated {
            return Err(administrator_required());
        }
        Ok(state.rules.clone())
    }

    fn load(&self) -> Result<Snapshot, Failure> {
        if self.scenario == Scenario::Stopped {
            return Err(Failure::NotRunning);
        }
        Ok(self.state().snapshot.clone())
    }

    fn load_without_hardware(&self) -> Result<Snapshot, Failure> {
        Ok(self.load()?.without_hardware())
    }

    fn load_hardware(&self) -> Result<Hardware, Failure> {
        // Waits before it takes the state, so that the other part of the
        // load, which runs beside this one, isn't held up by the lock.
        std::thread::sleep(self.hardware_delay);
        self.load()?.hardware().ok_or_else(|| {
            Failure::Other("(demo hardware): expected a status in every scenario's snapshot".into())
        })
    }

    fn send(&self, request: &Request) -> Result<(), Failure> {
        let mut state = self.state();
        if !state.snapshot.elevated {
            return Err(administrator_required());
        }
        if let Request::ChangeProcess(change) = request {
            return state.change_process(change);
        }
        apply(self.scenario, &mut state.snapshot, request)?;
        // A new look at the tuning devices or the memory management settings
        // finds the same ones, so it is no change to announce. The Tuning and
        // Performance pages ask for it with every load, and a listener told
        // of a change loads again: the two would loop. (The service tells of
        // a change only when a look starts or finds one.)
        if matches!(request, Request::RefreshTuning | Request::RefreshMmAgent) {
            return Ok(());
        }
        // Tell every listener that is still there.
        state.listeners.retain(|listener| listener.send(()).is_ok());
        Ok(())
    }

    fn region_choices(&self) -> Result<RegionChoices, Failure> {
        if self.scenario == Scenario::Stopped {
            return Err(Failure::NotRunning);
        }
        Ok(region_choices())
    }

    fn listen(&self) -> Result<Box<dyn Listener>, Failure> {
        if self.scenario == Scenario::Stopped {
            return Err(Failure::NotRunning);
        }
        let (sender, changes) = mpsc::channel();
        self.state().listeners.push(sender);
        Ok(Box::new(DemoListener {
            changes,
            scenario: self.scenario,
            tick: 0,
            sample_every: self.sample_every,
        }))
    }
}

/// Produces a sample every second and relays data changes in between.
struct DemoListener {
    changes: mpsc::Receiver<()>,
    scenario: Scenario,
    tick: u64,
    sample_every: Duration,
}

impl Listener for DemoListener {
    fn next_change(&mut self) -> Result<Change, Failure> {
        match self.changes.recv_timeout(self.sample_every) {
            Ok(()) => Ok(Change::Data),
            Err(RecvTimeoutError::Timeout) => {
                self.tick += 1;
                Ok(Change::Sample { generation: 1, samples: sample(self.scenario, self.tick) })
            }
            Err(RecvTimeoutError::Disconnected) => Err(Failure::NotRunning),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{self, ViewLevel};
    use syspilot_proto::message::tuning_history_device;
    use syspilot_proto::mmagent::{MmAgentChange, MmAgentConfig, MmAgentSettings, MmAgentStatus};

    #[test]
    fn a_demo_rule_restores_every_instance() {
        use syspilot_proto::{
            process::{Priority, Settings},
            process_policy::{Change, Rule},
        };
        let demo = DemoBackend::new(Scenario::Healthy);
        let before = demo.processes().unwrap();
        let path = before[0].path.clone().unwrap();
        let rule = Rule {
            keep: false,
            path: path.clone(),
            settings: Settings { priority: Some(Priority::High), eco: None },
        };
        demo.send(&Request::ChangeProcess(Change::Save(rule.clone()))).unwrap();
        let retry = Request::ChangeProcess(Change::RetryRestore { path: path.clone() });
        assert!(
            matches!(demo.send(&retry), Err(Failure::Other(reason)) if reason.contains("active again"))
        );
        assert_eq!(demo.process_rules().unwrap().rules, std::slice::from_ref(&rule));
        assert_eq!(demo.processes().unwrap()[1].settings.priority, Some(Priority::High));
        demo.send(&Request::ChangeProcess(Change::Remove { path: path.clone() })).unwrap();
        assert_eq!(demo.processes().unwrap(), before);
        demo.send(&Request::ChangeProcess(Change::Save(rule))).unwrap();
        // A failed removal leaves its per-instance originals available for retry.
        {
            let mut state = demo.state();
            state.rules.rules.clear();
            state.rules.pending_restorations.push(path);
        }
        demo.send(&retry).unwrap();
        assert!(demo.process_rules().unwrap().pending_restorations.is_empty());
        assert_eq!(demo.processes().unwrap(), before);
    }

    #[test]
    fn only_a_kept_rule_restores_an_initially_matching_field() {
        use syspilot_proto::{
            process::{Priority, Settings},
            process_policy::{Change, Rule},
        };
        for keep in [false, true] {
            let demo = DemoBackend::new(Scenario::Healthy);
            let row = demo.processes().unwrap().remove(0);
            let path = row.path.unwrap();
            let rule = Rule {
                keep,
                path: path.clone(),
                settings: Settings { priority: row.settings.priority, eco: None },
            };
            demo.send(&Request::ChangeProcess(Change::Save(rule))).unwrap();
            demo.send(&Request::ChangeProcess(Change::Once {
                path: path.clone(),
                id: row.id.unwrap(),
                settings: Settings { priority: Some(Priority::High), eco: None },
            }))
            .unwrap();
            demo.send(&Request::ChangeProcess(Change::Remove { path })).unwrap();
            let expected = if keep { row.settings.priority } else { Some(Priority::High) };
            assert_eq!(demo.processes().unwrap()[0].settings.priority, expected, "keep={keep}");
        }
    }

    #[test]
    fn demo_rule_removal_preserves_a_one_time_change_to_an_unmanaged_field() {
        use syspilot_proto::{
            process::{Eco, Priority, Settings},
            process_policy::{Change, Rule},
        };
        let demo = DemoBackend::new(Scenario::Healthy);
        let before = demo.processes().unwrap();
        let path = before[0].path.clone().unwrap();
        let rule = Rule {
            keep: false,
            path: path.clone(),
            settings: Settings { priority: Some(Priority::High), eco: None },
        };
        demo.send(&Request::ChangeProcess(Change::Save(rule))).unwrap();
        demo.send(&Request::ChangeProcess(Change::Once {
            id: before[0].id.unwrap(),
            path: path.clone(),
            settings: Settings { priority: None, eco: Some(Eco::On) },
        }))
        .unwrap();
        demo.send(&Request::ChangeProcess(Change::Remove { path })).unwrap();
        let after = demo.processes().unwrap();
        let expected = Settings { eco: Some(Eco::On), ..before[0].settings };
        assert_eq!(
            after[0].settings, expected,
            "(demo rule removed): expected the original priority and the one-time EcoQoS | received: {:?}",
            after[0].settings
        );
        assert_eq!(after[1], before[1]);
    }

    #[test]
    fn replacing_a_demo_rule_restores_fields_it_no_longer_manages() {
        use syspilot_proto::{
            process::{Eco, Priority, Settings},
            process_policy::{Change, Rule},
        };
        let demo = DemoBackend::new(Scenario::Healthy);
        let before = demo.processes().unwrap();
        let path = before[0].path.clone().unwrap();
        for settings in [
            Settings { priority: Some(Priority::Low), eco: Some(Eco::On) },
            Settings { priority: None, eco: Some(Eco::Off) },
        ] {
            demo.send(&Request::ChangeProcess(Change::Save(Rule {
                keep: false,
                path: path.clone(),
                settings,
            })))
            .unwrap();
        }
        let after = demo.processes().unwrap();
        let expected = Settings { eco: Some(Eco::Off), ..before[0].settings };
        assert_eq!(
            after[0].settings, expected,
            "(demo rule replaced): expected the restored priority and the new EcoQoS | received: {:?}",
            after[0].settings
        );
        demo.send(&Request::ChangeProcess(Change::Remove { path })).unwrap();
        assert_eq!(demo.processes().unwrap(), before);
    }

    #[test]
    fn a_demo_builds_its_data_on_the_first_load_not_when_it_is_made() {
        let demo = DemoBackend::new(Scenario::Healthy);
        assert!(demo.state.get().is_none(), "(demo made): expected no data built yet");
        let snapshot = demo.load().unwrap();
        assert!(demo.state.get().is_some(), "(demo loaded): expected the data built");
        assert!(!snapshot.catalog.tweaks.is_empty(), "(catalog): expected the built-in tweaks");
        // A demo of a stopped service never shows data, so it builds none.
        let stopped = DemoBackend::new(Scenario::Stopped);
        assert_eq!(stopped.load(), Err(Failure::NotRunning));
        assert!(stopped.state.get().is_none(), "(stopped demo): expected no data built");
    }

    #[test]
    fn demo_covers_the_whole_built_in_catalog() {
        let snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap();
        // Counted in the files of the catalog folder, not in the demo's own
        // list of them or by its parser: a file left out of the list, or one
        // that lost tweaks, would otherwise go unnoticed.
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/tweaks");
        let in_files: usize = std::fs::read_dir(&folder)
            .unwrap_or_else(|error| panic!("(catalog folder {folder:?}): {error}"))
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .map(|file| file.lines().filter(|line| line.trim() == "[[tweak]]").count())
            .sum();
        assert_eq!(
            snapshot.catalog.tweaks.len(),
            in_files,
            "(demo catalog): expected a tweak for every [[tweak]] of the files in catalog/tweaks"
        );
        for tweak in &snapshot.catalog.tweaks {
            assert!(
                snapshot.states.iter().any(|status| status.id == tweak.id),
                "(demo state): expected a state for every tweak | missing: {}",
                tweak.id
            );
        }
        for status in scripted_states().iter().filter(|s| !s.id.starts_with("custom.")) {
            assert_eq!(
                snapshot.catalog.get(&status.id).map(|tweak| tweak.id.as_str()),
                Some(status.id.as_str()),
                "(demo state): expected a catalog entry with the ID | received: {}",
                status.id
            );
        }
    }

    /// Regression test: the page showed "Applied" on a tweak that sets 1,
    /// over "Now: dword:0".
    #[test]
    fn an_applied_tweak_reports_the_values_it_sets() {
        let demo = DemoBackend::new(Scenario::Healthy);
        let turned_on = "privacy.cortana";
        let change = TweakChange { id: turned_on.into(), keep: Keep::Default };
        let mut snapshot = demo.load().unwrap();
        change_tweaks(&mut snapshot, &[change]).unwrap();
        let mut checked = Vec::new();
        for status in snapshot.states.iter().filter(|s| s.enabled) {
            let Some(tweak) = snapshot.catalog.get(&status.id) else { continue };
            if status.state != ActionState::Compliant {
                continue;
            }
            let wanted: Vec<String> = tweak
                .actions_for(status.choice.as_deref())
                .expect("the actions of a kept choice")
                .iter()
                .map(value_in_place)
                .collect();
            let reported: Vec<String> =
                status.actions.iter().map(|action| action.current.clone()).collect();
            assert_eq!(reported, wanted, "({}): expected the values it sets", status.id);
            checked.push(status.id.as_str());
        }
        for id in ["privacy.advertising-id", turned_on] {
            assert!(checked.contains(&id), "({id}): expected it applied | received: {checked:?}");
        }
    }

    /// A power tweak showing a registry value would teach a review the wrong
    /// thing about what the page shows.
    #[test]
    fn an_unscripted_tweak_shows_a_value_of_its_own_kind() {
        let snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap();
        let current = |id: &str| {
            let entry = snapshot.states.iter().find(|status| status.id == id)?;
            entry.actions.first().map(|action| action.current.clone())
        };
        let received = current("power.core-parking-ac");
        assert_eq!(
            received.as_deref(),
            Some("AC 5, DC 5"),
            "(power.core-parking-ac): expected AC and DC values | received: {received:?}"
        );
    }

    fn region_of(demo: &DemoBackend) -> (RegionStatus, RegionConfig) {
        let snapshot = demo.load().unwrap();
        (snapshot.status.unwrap().region, snapshot.profile.unwrap().region)
    }

    #[test]
    fn the_demo_region_settings_are_valid_and_listed_in_its_choices() {
        let demo = DemoBackend::new(Scenario::Healthy);
        let (status, config) = region_of(&demo);
        assert_eq!(
            config.validate(),
            Ok(()),
            "(demo region config): expected it to pass the checks"
        );
        let choices = demo.region_choices().unwrap();
        let user = status.user.unwrap();
        for language in &user.languages {
            assert_eq!(
                choices.language(&language.tag).map(|choice| choice.tag.as_str()),
                Some(language.tag.as_str()),
                "(demo languages): expected {} among the choices",
                language.tag
            );
        }
        assert!(
            choices.time_zones.iter().any(|zone| Some(&zone.id) == status.time_zone.as_ref()),
            "(demo time zone): expected {:?} among the choices",
            status.time_zone
        );
        assert!(
            choices.locations.iter().any(|location| Some(location.id) == user.location),
            "(demo location): expected {:?} among the choices",
            user.location
        );
    }

    fn mmagent_of(demo: &DemoBackend) -> (MmAgentStatus, MmAgentConfig) {
        let snapshot = demo.load().unwrap();
        (snapshot.status.unwrap().mmagent, snapshot.profile.unwrap().mmagent)
    }

    #[test]
    fn only_the_mmagent_held_scenario_holds_the_memory_management_settings_back() {
        for scenario in Scenario::ALL {
            let status = mmagent_status(scenario);
            let expected = scenario == Scenario::MmAgentHeld;
            assert_eq!(
                status.held_back,
                expected,
                "({} scenario): expected held back {expected} | received: {}",
                scenario.name(),
                status.held_back
            );
            let valid = status.values.as_ref().map(MmAgentSettings::validate);
            assert_eq!(
                valid,
                Some(Ok(())),
                "({} scenario): expected settings read and in range | received: {valid:?}",
                scenario.name()
            );
        }
    }

    #[test]
    fn demo_mmagent_changes_reach_the_status_and_are_kept_only_while_keeping() {
        let demo = DemoBackend::new(Scenario::MmAgentHeld);
        demo.send(&Request::ApplyMmAgent).unwrap();
        let (status, _) = mmagent_of(&demo);
        assert!(!status.held_back, "(apply again): expected nothing held back | received: held");

        // Not kept: the change shows, the profile keeps nothing.
        demo.send(&Request::ChangeMmAgent(MmAgentChange::MemoryCompression(false))).unwrap();
        let (status, config) = mmagent_of(&demo);
        let compression = status.values.as_ref().map(|values| values.memory_compression);
        assert_eq!(
            compression,
            Some(false),
            "(compression off, not kept): expected it off in the status | received: {compression:?}"
        );
        assert_eq!(
            config.memory_compression, None,
            "(compression off, not kept): expected nothing kept | received: {:?}",
            config.memory_compression
        );

        // Keeping takes every value as read; later changes are kept too.
        demo.send(&Request::ChangeMmAgent(MmAgentChange::Keep(true))).unwrap();
        demo.send(&Request::ChangeMmAgent(MmAgentChange::MaxOperationApiFiles(1024))).unwrap();
        let (status, config) = mmagent_of(&demo);
        assert!(
            config.enforce && config.memory_compression == Some(false),
            "(keep on): expected the read values kept | received: {config:?}"
        );
        let files = status.values.as_ref().map(|values| values.max_operation_api_files);
        assert_eq!(
            (files, config.max_operation_api_files),
            (Some(1024), Some(1024)),
            "(1024 files while kept): expected it in the status and kept | received: {:?}",
            (files, config.max_operation_api_files)
        );

        let refused = demo.send(&Request::ChangeMmAgent(MmAgentChange::MaxOperationApiFiles(0)));
        assert!(
            matches!(refused, Err(Failure::Other(_))),
            "(0 files): expected the range refused | received: {refused:?}"
        );

        demo.send(&Request::ChangeMmAgent(MmAgentChange::Keep(false))).unwrap();
        let (_, config) = mmagent_of(&demo);
        assert_eq!(
            config,
            MmAgentConfig::default(),
            "(keep off): expected every kept value forgotten | received: {config:?}"
        );
    }

    #[test]
    fn demo_region_changes_reach_the_status_and_what_is_kept() {
        let demo = DemoBackend::new(Scenario::RegionHeld);
        assert!(
            region_of(&demo).0.held_back,
            "(region-held scenario): expected the settings held back at the start"
        );
        demo.send(&Request::ApplyRegion).unwrap();
        assert!(!region_of(&demo).0.held_back, "(apply again): expected nothing held back");
        demo.send(&Request::ChangeRegion(RegionChange::TimeZone("Tokyo Standard Time".into())))
            .unwrap();
        demo.send(&Request::ChangeRegion(RegionChange::Format("en-GB".into()))).unwrap();
        let (status, config) = region_of(&demo);
        assert_eq!(
            status.time_zone.as_deref(),
            Some("Tokyo Standard Time"),
            "(status time zone): expected the one picked"
        );
        assert_eq!(
            config.time_zone.as_deref(),
            Some("Tokyo Standard Time"),
            "(kept zone): expected the one picked"
        );
        assert_eq!(
            config.user(DEMO_SID).and_then(|user| user.format.as_deref()),
            Some("en-GB"),
            "(kept format): expected the one picked"
        );
        let refused = demo.send(&Request::ChangeRegion(RegionChange::TimeZone("Mars".into())));
        assert_eq!(
            refused,
            Err(Failure::Refused(RefusalReason::TimeZoneNotSet {
                error: SystemError {
                    context: "set time zone Mars".into(),
                    kind: SystemErrorKind::NotFound,
                    code: 2,
                },
                still_off: None,
            })),
            "(unknown zone): expected a refusal | received: {refused:?}"
        );
        demo.send(&Request::ChangeRegion(RegionChange::Enforce(false))).unwrap();
        let (_, config) = region_of(&demo);
        assert_eq!(
            config,
            RegionConfig { sync_clock: true, ..RegionConfig::default() },
            "(kept config after turning keeping off): expected only the clock sync left"
        );
    }

    #[test]
    fn demo_shows_every_kind_of_state() {
        let snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap();
        let overview = model::overview(&snapshot, &model::tweak_index(&snapshot));
        assert_eq!((overview.checks_passed, overview.checks_total), (5, 6));
        assert_eq!(
            model::attention(
                &snapshot,
                &model::tweak_index(&snapshot),
                syspilot_text::Language::English,
            )
            .len(),
            3
        );
        assert_eq!(model::categories(&snapshot, ViewLevel::Advanced).len(), 9);
    }

    fn power_of(demo: &DemoBackend) -> (PowerStatus, PowerConfig) {
        let snapshot = demo.load().unwrap();
        (snapshot.status.unwrap().power, snapshot.profile.unwrap().power)
    }

    fn change(demo: &DemoBackend, change: PowerChange) -> Result<(), Failure> {
        demo.send(&Request::ChangePower(change))
    }

    #[test]
    fn the_demo_laptop_has_every_setting_the_page_shows() {
        let (power, config) = power_of(&DemoBackend::new(Scenario::Healthy));
        assert_eq!(power.plans.len(), 3);
        for plan in &power.plans {
            for spec in POWER_SETTINGS {
                let value = plan.value(spec.key).unwrap_or_else(|| {
                    panic!("({}): expected a value for {} | received: none", plan.name, spec.key)
                });
                assert!(
                    spec.accepts(value.plugged_in) && spec.accepts(value.battery),
                    "({} {}): expected values the setting can hold | received: {value:?}",
                    plan.name,
                    spec.key
                );
            }
        }
        config.validate().unwrap();
        assert_eq!(config.plan_for(false), Some(power.active_plan.as_str()));
    }

    #[test]
    fn demo_plans_can_be_chosen_added_renamed_and_removed() {
        let demo = DemoBackend::new(Scenario::Healthy);
        let plans = |guid: Option<&str>| PowerChange::Plans {
            plugged_in: guid.map(str::to_owned),
            battery: None,
        };
        change(&demo, plans(Some(DEMO_HIGH_PLAN))).unwrap();
        let (power, config) = power_of(&demo);
        assert_eq!(power.active_plan, DEMO_HIGH_PLAN, "(plugged in): expected the plan active");
        assert_eq!(config.battery_plan, None);

        let added = PowerChange::CreatePlan { from: BALANCED_PLAN.into(), name: "Copy".into() };
        change(&demo, added).unwrap();
        let (power, _) = power_of(&demo);
        let copy = power.plans.last().unwrap().guid.clone();
        assert_eq!(power.plans.len(), 4);
        change(&demo, PowerChange::RenamePlan { plan: copy.clone(), name: "Renamed".into() })
            .unwrap();
        assert_eq!(power_of(&demo).0.plan(&copy).unwrap().name, "Renamed");

        let in_use = change(&demo, PowerChange::DeletePlan { plan: DEMO_HIGH_PLAN.into() });
        assert_eq!(
            in_use,
            Err(Failure::Refused(RefusalReason::PlanInUse)),
            "(active plan): expected a refusal | received: {in_use:?}"
        );
        change(&demo, PowerChange::DeletePlan { plan: copy.clone() }).unwrap();
        assert!(power_of(&demo).0.plan(&copy).is_none());
    }

    #[test]
    fn the_unreadable_power_demo_has_no_plans_or_switches_and_says_why() {
        let (power, _) = power_of(&DemoBackend::new(Scenario::PowerUnreadable));
        assert!(
            power.plans.is_empty(),
            "(power-unreadable): expected no plans | received: {:?}",
            power.plans.iter().map(|plan| &plan.name).collect::<Vec<_>>()
        );
        assert_eq!(
            (power.hibernation, power.fast_startup),
            (None, None),
            "(power-unreadable): expected both switches unread"
        );
        // As the service's history writes them, a line each.
        let problem: String = power.problems.iter().map(|problem| format!("{problem}\n")).collect();
        for named in [
            "couldn't be switched on: ",
            "Hibernation couldn't be put back: ",
            "Fast startup couldn't be put back: ",
            "couldn't be put back in plan ",
            "And 5 more kept power settings couldn't be put back",
            "The power plans couldn't be read: ",
            "Hibernation couldn't be read: ",
            "Fast startup couldn't be read: ",
        ] {
            assert!(
                problem.contains(named),
                "(power-unreadable problem): expected the service's sentence {named:?} | received: {problem:?}"
            );
        }
        // The service names three settings before it counts the rest.
        let settings_named =
            problem.lines().filter(|line| line.contains("put back in plan")).count();
        assert_eq!(
            settings_named, 3,
            "(power-unreadable problem): expected 3 settings named before the count | received: {settings_named} in {problem:?}"
        );
        assert!(
            crate::model::power::settings_plan(&power, None).is_none(),
            "(power-unreadable): expected no plan whose settings the page shows"
        );
    }

    #[test]
    fn keeping_starts_from_both_switches_so_the_demo_refuses_it_while_they_are_unread() {
        let unread = DemoBackend::new(Scenario::PowerUnreadable);
        change(&unread, PowerChange::Enforce(false)).unwrap();
        let refused = change(&unread, PowerChange::Enforce(true));
        assert_eq!(
            refused,
            Err(Failure::Refused(RefusalReason::WindowsDidNot {
                action: WindowsAction::ReadHibernation,
                error: SystemError {
                    context: "read the power capabilities".into(),
                    kind: SystemErrorKind::AccessDenied,
                    code: 5,
                },
            })),
            "(keep, switches unread): expected a refusal | received: {refused:?}"
        );
        assert!(!power_of(&unread).1.enforce, "(refused): expected nothing kept");

        let healthy = DemoBackend::new(Scenario::Healthy);
        change(&healthy, PowerChange::Enforce(false)).unwrap();
        change(&healthy, PowerChange::Enforce(true)).unwrap();
        let (_, config) = power_of(&healthy);
        assert_eq!(
            (config.enforce, config.hibernation, config.fast_startup),
            (true, Some(true), Some(true)),
            "(keep, switches read): expected both recorded as they are"
        );
    }

    #[test]
    fn demo_values_hibernation_and_keeping_change_as_the_service_would() {
        let demo = DemoBackend::new(Scenario::PowerHeld);
        let screen = PowerChange::Value {
            plan: BALANCED_PLAN.into(),
            setting: "display-off".into(),
            plugged_in: None,
            battery: Some(120),
        };
        change(&demo, screen).unwrap();
        let (power, _) = power_of(&demo);
        let value = power.plan(BALANCED_PLAN).unwrap().value("display-off").unwrap().clone();
        assert_eq!((value.plugged_in, value.battery), (600, 120), "only the battery value");

        let (before, kept_before) = power_of(&demo);
        change(&demo, PowerChange::Hibernation(false)).unwrap();
        let (power, config) = power_of(&demo);
        assert_eq!(power.hibernation, Some(false), "(hibernation turned off)");
        // Review of #92: the demo turned fast startup off with hibernation,
        // which Windows and the service don't.
        assert_eq!(
            (power.fast_startup, config.fast_startup),
            (before.fast_startup, kept_before.fast_startup),
            "(hibernation off): expected fast startup's value kept, as Windows keeps it"
        );
        assert_eq!(
            change(&demo, PowerChange::FastStartup(true)),
            Err(Failure::Refused(RefusalReason::FastStartupNeedsHibernation)),
            "(fast startup on, hibernation off): expected a refusal"
        );

        change(&demo, PowerChange::Enforce(false)).unwrap();
        let (_, config) = power_of(&demo);
        assert_eq!((config.enforce, config.hibernation), (false, None));
        assert_eq!(
            config.plugged_in_plan.as_deref(),
            Some(BALANCED_PLAN),
            "(enforcement off): expected the plugged in plan to stay"
        );

        assert!(power_of(&demo).0.held_back);
        demo.send(&Request::ApplyPower).unwrap();
        assert!(!power_of(&demo).0.held_back, "(apply again): expected nothing held back");
    }

    /// The service sends what a line says as a note, and the demo does too,
    /// so no line of it reaches the app in English.
    #[test]
    fn the_demo_history_is_worded_in_the_apps_language() {
        use crate::model::history::history_line_text;
        use syspilot_text::Language;
        let demo = DemoBackend::new(Scenario::PowerHeld);
        demo.send(&Request::SetTweak { id: "other.widgets".into(), enabled: true }).unwrap();
        let snapshot = demo.load().unwrap();
        for event in &snapshot.history {
            let text = history_line_text(event, Language::PortugueseBrazil);
            for english in ["Put back", "Switched", "Changed", "Access denied", "Demo:", "kept"] {
                assert!(
                    !text.contains(english),
                    "({}): expected no English {english:?} | received: {text:?}",
                    event.id
                );
            }
        }
        let widgets = snapshot.history.first().unwrap();
        assert!(
            widgets.detail.contains("AllowNewsAndInterests"),
            "(line of a request): expected what the entry sets, as the service describes it | received: {:?}",
            widgets.detail
        );
    }

    #[test]
    fn turning_a_tweak_on_changes_state_profile_and_history() {
        let demo = DemoBackend::new(Scenario::Healthy);
        let mut listener = demo.listen().unwrap();
        let request = Request::SetTweak { id: "other.widgets".into(), enabled: true };
        demo.send(&request).unwrap();

        assert_eq!(listener.next_change(), Ok(Change::Data));
        let snapshot = demo.load().unwrap();
        let status = snapshot.states.iter().find(|s| s.id == "other.widgets").unwrap();
        assert!(status.enabled);
        assert_eq!(status.state, ActionState::Compliant);
        assert!(snapshot.profile.unwrap().enabled.contains(&"other.widgets".to_owned()));
        assert_eq!(snapshot.history[0].kind, HistoryKind::Applied);
    }

    #[test]
    fn the_demo_history_shows_what_the_power_settings_did_and_the_held_scenario_adds_the_hold_back()
    {
        let power_lines = |scenario| -> Vec<(HistoryKind, String)> {
            let snapshot = DemoBackend::new(scenario).load().unwrap();
            let lines = snapshot.history.into_iter().filter(|event| event.id == POWER_HISTORY_ID);
            lines.map(|event| (event.kind, event.text())).collect()
        };
        let healthy = power_lines(Scenario::Healthy);
        assert_eq!(
            healthy,
            [
                (
                    HistoryKind::Restored,
                    r#"Put back 2 settings of "Balanced" after the PC woke up"#.to_owned(),
                ),
                (
                    HistoryKind::Applied,
                    r#"Switched to "Quiet on battery" because the PC is on battery"#.to_owned(),
                ),
            ],
            "(healthy demo): expected a put-back line, then an older plan switch"
        );
        let held = power_lines(Scenario::PowerHeld);
        assert_eq!(
            held.first(),
            Some(&(HistoryKind::Contested, syspilot_proto::power::HELD_BACK_TEXT.to_owned())),
            "(held demo): expected the hold-back as the newest power line | received: {held:?}"
        );
        assert_eq!(
            held.len(),
            3,
            "(held demo): expected the put-back and switch lines kept | received: {held:?}"
        );
    }

    #[test]
    fn the_demo_history_shows_what_the_tuning_did_under_the_cards_name() {
        let tuning_lines = |scenario| -> Vec<(HistoryKind, String)> {
            let snapshot = DemoBackend::new(scenario).load().unwrap();
            let lines = snapshot.history.into_iter();
            let lines = lines.filter(|event| tuning_history_device(&event.id) == Some(DEMO_CARD));
            lines.map(|event| (event.kind, event.text())).collect()
        };
        assert_eq!(
            tuning_lines(Scenario::Healthy),
            [(HistoryKind::Restored, "Set 2 values again after a restart".to_owned())],
            "(healthy demo): expected the values set again after a restart"
        );
        let held = tuning_lines(Scenario::TuningHeld);
        assert_eq!(
            held.first(),
            Some(&(HistoryKind::Contested, syspilot_proto::tuning::HELD_TEXT.to_owned())),
            "(held demo): expected the hold as the newest line of the card | received: {held:?}"
        );
        assert_eq!(
            held.len(),
            2,
            "(held demo): expected the set-again line kept | received: {held:?}"
        );
        assert_eq!(
            tuning_lines(Scenario::TuningNone),
            [],
            "(demo of a PC with no card to tune): expected no line about one"
        );

        // Newest first, whatever lines a scenario adds.
        for scenario in [Scenario::Healthy, Scenario::TuningHeld, Scenario::PowerHeld] {
            let history = DemoBackend::new(scenario).load().unwrap().history;
            let times: Vec<u64> = history.iter().map(|event| event.unix_secs).collect();
            assert!(
                times.windows(2).all(|pair| pair[0] >= pair[1]),
                "(history of {scenario:?}): expected newest first | received: {times:?}"
            );
        }

        // The card is titled with the name the Tuning page shows.
        let snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap();
        let title = model::entry_title(
            &snapshot,
            &tuning_history_id(DEMO_CARD),
            syspilot_text::Language::English,
        );
        assert_eq!(
            title, "Tuning of Example Graphics 4070",
            "(title of the card's lines): expected \"Tuning of\" and the card's name | received: {title:?}"
        );
    }

    /// The healthy demo with `other.widgets` made to require
    /// `other.transparency`, and both off.
    fn snapshot_with_a_requirement() -> Snapshot {
        let mut snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap();
        let catalog = Arc::make_mut(&mut snapshot.catalog);
        let widgets = catalog.tweaks.iter_mut().find(|tweak| tweak.id == "other.widgets");
        widgets.unwrap().requires = vec!["other.transparency".into()];
        for status in &mut snapshot.states {
            if ["other.widgets", "other.transparency"].contains(&status.id.as_str()) {
                status.enabled = false;
            }
        }
        snapshot
    }

    fn is_on(snapshot: &Snapshot, id: &str) -> bool {
        snapshot.states.iter().any(|status| status.id == id && status.enabled)
    }

    #[test]
    fn the_demo_refuses_a_tweak_without_what_it_requires_as_the_service_does() {
        let mut snapshot = snapshot_with_a_requirement();
        let alone = Request::SetTweak { id: "other.widgets".into(), enabled: true };
        let refusal = apply(Scenario::Healthy, &mut snapshot, &alone).unwrap_err();
        assert_eq!(
            refusal,
            Failure::Refused(RefusalReason::Requires {
                id: "other.widgets".into(),
                title: "Turn off Widgets".into(),
                missing: vec![EntryName {
                    id: "other.transparency".into(),
                    title: "Transparency effects".into(),
                }],
            })
        );
        assert!(!is_on(&snapshot, "other.widgets"), "(refused): expected it left off");

        let both = Request::SetTweaks {
            ids: vec!["other.widgets".into(), "other.transparency".into()],
            enabled: true,
        };
        apply(Scenario::Healthy, &mut snapshot, &both).unwrap();
        assert!(is_on(&snapshot, "other.widgets") && is_on(&snapshot, "other.transparency"));
        assert_eq!(
            snapshot.history.iter().take(2).map(|event| event.kind).collect::<Vec<_>>(),
            [HistoryKind::Applied, HistoryKind::Applied],
            "(both turned on): expected a history line for each"
        );

        let required = Request::SetTweak { id: "other.transparency".into(), enabled: false };
        let refusal = apply(Scenario::Healthy, &mut snapshot, &required).unwrap_err();
        assert!(
            matches!(
                &refusal,
                Failure::Refused(RefusalReason::RequiredBy { dependents, .. })
                    if dependents.len() == 1 && dependents[0].id == "other.widgets"
            ),
            "(requirement off while widgets is on): expected widgets named | received: {refusal:?}"
        );
        assert!(is_on(&snapshot, "other.transparency"), "(refused): expected it left on");

        let unknown = Request::SetTweaks {
            ids: vec!["other.transparency".into(), "no.such-entry".into()],
            enabled: false,
        };
        apply(Scenario::Healthy, &mut snapshot, &unknown).unwrap_err();
        assert!(is_on(&snapshot, "other.transparency"), "(one unknown ID): expected none changed");
    }

    #[test]
    fn the_demo_keeps_a_choice_and_refuses_one_that_leaves_another_entry_idle() {
        let mut snapshot = snapshot_with_a_requirement();
        let keep = |id: &str, keep| TweakChange { id: id.into(), keep };
        let choice = |key: &str| Keep::Choice(key.into());
        let on = Request::ChangeTweaks(vec![keep("other.transparency", choice("on"))]);
        apply(Scenario::Healthy, &mut snapshot, &on).unwrap();
        let kept = |snapshot: &Snapshot| {
            crate::model::kept_choices(snapshot).get("other.transparency").cloned()
        };
        assert_eq!(kept(&snapshot).as_deref(), Some("on"));
        let widgets = Request::SetTweak { id: "other.widgets".into(), enabled: true };
        apply(Scenario::Healthy, &mut snapshot, &widgets).unwrap_err();

        let off = Request::SetTweak { id: "other.transparency".into(), enabled: true };
        apply(Scenario::Healthy, &mut snapshot, &off).unwrap();
        assert_eq!(kept(&snapshot).as_deref(), Some("off"), "(turned on): expected the default");
        apply(Scenario::Healthy, &mut snapshot, &widgets).unwrap();
        let refusal = apply(Scenario::Healthy, &mut snapshot, &on).unwrap_err();
        assert!(
            matches!(&refusal, Failure::Refused(RefusalReason::RequiredBy { .. })),
            "(on while widgets needs off): expected widgets named | received: {refusal:?}"
        );
        assert_eq!(kept(&snapshot).as_deref(), Some("off"), "(refused): expected no change");
    }

    #[test]
    fn unknown_entry_is_refused_by_name() {
        let demo = DemoBackend::new(Scenario::Healthy);
        let request = Request::SetTweak { id: "no.such-entry".into(), enabled: true };
        let refusal = demo.send(&request).unwrap_err();
        assert_eq!(
            refusal,
            Failure::Refused(RefusalReason::NoEntry { id: "no.such-entry".into() })
        );
    }

    #[test]
    fn standard_user_sees_states_but_cannot_change_or_read_the_profile() {
        let demo = DemoBackend::new(Scenario::StandardUser);
        let snapshot = demo.load().unwrap();
        assert!(!snapshot.elevated);
        assert_eq!(snapshot.profile, None);
        assert!(snapshot.history.is_empty());
        assert!(!snapshot.states.is_empty());
        assert_eq!(
            demo.send(&Request::ClearHistory),
            Err(Failure::Refused(RefusalReason::NeedsAdmin)),
            "(standard user clears the history): expected a refusal"
        );
    }

    #[test]
    fn stopped_service_fails_every_call_as_not_running() {
        let demo = DemoBackend::new(Scenario::Stopped);
        assert_eq!(demo.load(), Err(Failure::NotRunning));
        assert!(matches!(demo.listen(), Err(Failure::NotRunning)));
    }

    #[test]
    fn without_the_driver_only_windows_sensors_remain() {
        let snapshot = DemoBackend::new(Scenario::NoDriver).load().unwrap();
        assert!(snapshot.sensors.sensors.iter().all(|sensor| !sensor.driver));
        assert_eq!(snapshot.status.unwrap().driver, DriverState::Missing);
        let ids: Vec<u32> = sample(Scenario::NoDriver, 3).iter().map(|sample| sample.id).collect();
        let listed: Vec<u32> = snapshot.sensors.sensors.iter().map(|sensor| sensor.id).collect();
        assert_eq!(ids, listed, "samples and metadata use the same IDs");
    }

    #[test]
    fn listener_ticks_a_sample_each_second() {
        // The demo's own period is the second the chart's time axis counts in.
        // The tick is read with no wait: what a listener does after the wait is
        // what the rest of the test looks at, and the wait itself is the
        // period the first assertion pins.
        let demo = DemoBackend::new(Scenario::Healthy);
        assert_eq!(demo.sample_every, Duration::from_secs(1), "(demo sample period)");
        let demo = demo.sampling_every(Duration::ZERO);
        let mut listener = demo.listen().unwrap();
        let Ok(Change::Sample { generation, samples }) = listener.next_change() else {
            panic!("(demo listener): expected a sample when no change was announced");
        };
        assert_eq!(generation, 1);
        assert_eq!(samples.len(), WAVES.len());
        assert!(samples.iter().all(|sample| sample.value.is_some_and(|value| value >= 0.0)));
    }

    fn fan_status_of(scenario: Scenario) -> FanStatus {
        DemoBackend::new(scenario).load().unwrap().status.unwrap().fans
    }

    #[test]
    fn the_controllable_board_has_three_channels_one_in_fail_safe() {
        let fans = fan_status_of(Scenario::FanControl);
        assert_eq!(fans.availability, FanAvailability::Controllable);
        assert_eq!(fans.channels.len(), 3);
        let phases: Vec<FanPhase> = fans.channels.iter().map(|channel| channel.phase).collect();
        assert_eq!(phases, [FanPhase::Manual, FanPhase::Manual, FanPhase::FailSafe]);
        let held = &fans.channels[2];
        assert_eq!(held.target_duty_pct, Some(100));
        assert_eq!(
            held.problem.as_ref().map(ToString::to_string).as_deref(),
            Some("(temperature source): expected a reading for `board.temp2` | received: none"),
            "(held channel): expected a problem text | received: {:?}",
            held.problem
        );
        for channel in &fans.channels {
            assert!(channel.active, "(active of {}): expected true", channel.channel);
            let temperatures: Vec<u8> = channel.curve.iter().map(|point| point.temp_c()).collect();
            assert!(
                temperatures.windows(2).all(|pair| pair[0] < pair[1]),
                "(curve of {}): expected strictly rising temperatures | received: {temperatures:?}",
                channel.channel
            );
        }
    }

    #[test]
    fn every_demo_channel_is_joined_to_live_sensors_of_the_right_kind() {
        let snapshot = DemoBackend::new(Scenario::FanControl).load().unwrap();
        let fans = snapshot.status.unwrap().fans;
        let mut trends = model::Trends::default();
        trends.push(1, &sample(Scenario::FanControl, 7));
        for channel in &fans.channels {
            let readings = model::fan_readings(channel, &snapshot.sensors, &trends);
            assert!(
                matches!(readings.speed, Some(rpm) if rpm > 0.0),
                "(speed of {}): expected a spinning fan's RPM | received: {readings:?}",
                channel.channel
            );
            assert!(
                matches!(readings.duty, Some(percent) if (0.0..=100.0).contains(&percent)),
                "(duty of {}): expected a percentage | received: {readings:?}",
                channel.channel
            );
        }
        // The held channel reads full duty, like a fan held at 100 %.
        let held = model::fan_readings(&fans.channels[2], &snapshot.sensors, &trends);
        assert_eq!(held.duty, Some(100.0));
        assert_eq!(held.temperature, None, "its source sensor failed, so it has no reading");
    }

    #[test]
    fn the_read_only_board_shows_curves_it_does_not_follow() {
        let fans = fan_status_of(Scenario::FanReadOnly);
        assert_eq!(
            fans.availability,
            FanAvailability::ReadOnly { reason: FanReadOnly::NotValidated }
        );
        assert_eq!(fans.channels.len(), 3);
        assert!(fans.channels.iter().all(|channel| !channel.active
            && channel.phase == FanPhase::Bios
            && channel.target_duty_pct.is_none()));
        let drawn: Vec<bool> = fans.channels.iter().map(|c| !c.curve.is_empty()).collect();
        assert_eq!(drawn, [true, true, false], "two curves and one channel without");
    }

    #[test]
    fn without_the_driver_the_fan_channels_stay_listed_but_have_no_live_sensors() {
        let snapshot = DemoBackend::new(Scenario::FanNoDriver).load().unwrap();
        let status = snapshot.status.unwrap();
        assert_eq!(status.driver, DriverState::Missing);
        assert!(status.fan_control, "the build has the feature; the driver is what is missing");
        assert_eq!(status.fans.channels.len(), 3);
        assert!(snapshot.sensors.sensors.iter().all(|sensor| !sensor.key.starts_with("board.")));
    }

    #[test]
    fn an_unknown_board_has_no_channels_and_the_other_scenarios_have_no_fan_control() {
        let unknown = fan_status_of(Scenario::FanUnknownBoard);
        assert!(unknown.channels.is_empty() && unknown.board.is_empty(), "{unknown:?}");
        for scenario in [Scenario::Healthy, Scenario::NoDriver, Scenario::StandardUser] {
            let status = DemoBackend::new(scenario).load().unwrap().status.unwrap();
            assert_eq!(status.fans, FanStatus::default(), "{scenario:?}");
            assert!(!status.fan_control, "{scenario:?}");
        }
    }

    fn tuning_of(demo: &DemoBackend) -> TuningStatus {
        demo.load().unwrap().status.unwrap().tuning
    }

    #[test]
    fn the_demo_card_holds_its_saved_values_and_an_absent_card_is_listed() {
        let demo = DemoBackend::new(Scenario::Healthy);
        let tuning = tuning_of(&demo);
        assert_eq!(tuning.devices.len(), 2);
        let card = &tuning.devices[0];
        assert_eq!((card.enabled, &card.state), (true, &TuningState::Applied));
        let limit = &card.controls[0];
        assert_eq!((limit.wanted, limit.current, limit.default), (Some(-10), -10, 0));
        let layout = model::tuning_layout(&card.controls);
        assert_eq!((layout.limits.len(), layout.core.len(), layout.memory.len()), (3, 4, 1));
        assert_eq!(tuning.devices[1].state, TuningState::Missing);
        assert_eq!(demo.load().unwrap().profile.unwrap().tuning.len(), 2);
    }

    #[test]
    fn saving_tuning_values_changes_the_profile_and_the_card() {
        let demo = DemoBackend::new(Scenario::TuningHeld);
        assert_eq!(tuning_of(&demo).devices[0].state, TuningState::Held);
        assert_eq!(tuning_of(&demo).devices[0].controls[0].current, 0, "held: still the default");

        let saved = demo.load().unwrap().profile.unwrap().tuning;
        let values = [("power-limit".to_owned(), -25)].into();
        let settings = model::tuning_settings_with(&saved, DEMO_CARD, true, values);
        demo.send(&Request::SetTuning(settings)).unwrap();
        let card = tuning_of(&demo).devices.remove(0);
        assert_eq!(card.state, TuningState::Applied, "new values release what was held");
        assert_eq!(card.controls[0].current, -25);
        assert_eq!(card.controls[8].wanted, None, "the voltage is no longer listed");

        // Turned off: the defaults come back and the values are kept.
        let saved = demo.load().unwrap().profile.unwrap().tuning;
        let values = [("power-limit".to_owned(), -25)].into();
        let off = model::tuning_settings_with(&saved, DEMO_CARD, false, values);
        demo.send(&Request::SetTuning(off)).unwrap();
        let card = tuning_of(&demo).devices.remove(0);
        assert_eq!((card.enabled, &card.state), (false, &TuningState::Unmanaged));
        assert_eq!((card.controls[0].current, card.controls[0].wanted), (0, Some(-25)));
    }

    #[test]
    fn the_demo_refuses_a_tuning_value_outside_its_range_and_applies_again_on_request() {
        let demo = DemoBackend::new(Scenario::TuningHeld);
        let values = [("power-limit".to_owned(), 90)].into();
        let settings = model::tuning_settings_with(&[], DEMO_CARD, true, values);
        let refusal = demo.send(&Request::SetTuning(settings)).unwrap_err();
        assert_eq!(
            refusal,
            Failure::Refused(RefusalReason::Invalid(
                "(tuning.values.power-limit): expected -50..=50 | received: 90".into()
            ))
        );
        demo.send(&Request::ApplyTuning).unwrap();
        assert_eq!(tuning_of(&demo).devices[0].state, TuningState::Applied);
        let before = tuning_of(&demo);
        let refreshed = demo.send(&Request::RefreshTuning);
        assert_eq!(refreshed, Ok(()), "(refresh): expected the demo to take it");
        assert_eq!(tuning_of(&demo), before, "(refresh): expected the same devices");
        assert_eq!(tuning_of(&DemoBackend::new(Scenario::TuningNone)), TuningStatus::default());
    }

    #[test]
    fn a_new_look_at_the_tuning_devices_tells_no_listener_of_a_change() {
        // The Tuning page asks for the look with every load, and a listener
        // told of a change makes the app load again: the two would follow
        // each other without pause and keep the window from drawing.
        //
        // A change that was announced is read before any sample, whatever the
        // wait is, so the listener doesn't have to wait a second to show that
        // none was.
        let demo = DemoBackend::new(Scenario::TuningHeld).sampling_every(Duration::ZERO);
        let mut listener = demo.listen().unwrap();
        demo.send(&Request::RefreshTuning).unwrap();
        let next = listener.next_change().unwrap();
        assert!(
            matches!(next, Change::Sample { .. }),
            "(--demo tuning-held after a refresh): expected the next sample | received: {next:?}"
        );
    }

    #[test]
    fn a_request_that_changes_the_demo_still_tells_the_listeners() {
        let demo = DemoBackend::new(Scenario::TuningHeld);
        let mut listener = demo.listen().unwrap();
        demo.send(&Request::ApplyTuning).unwrap();
        let next = listener.next_change().unwrap();
        assert!(
            matches!(next, Change::Data),
            "(--demo tuning-held after applying again): expected a data change | received: {next:?}"
        );
    }

    #[test]
    fn a_listener_reports_a_sample_after_the_wait_it_was_given_and_a_change_before_it() {
        let demo = DemoBackend::new(Scenario::Healthy).sampling_every(Duration::ZERO);
        let mut listener = demo.listen().unwrap();

        // Nothing announced: the sample comes at once, not after a second.
        let started = std::time::Instant::now();
        let next = listener.next_change().unwrap();
        assert!(
            matches!(next, Change::Sample { .. }) && started.elapsed() < Duration::from_millis(500),
            "(--demo healthy, no wait): expected a sample at once | received: {next:?} after {:?}",
            started.elapsed()
        );

        // A change that was announced is reported ahead of the next sample.
        demo.send(&Request::ClearHistory).unwrap();
        let next = listener.next_change().unwrap();
        assert!(
            matches!(next, Change::Data),
            "(--demo healthy, after a change): expected a data change | received: {next:?}"
        );
        let next = listener.next_change().unwrap();
        assert!(
            matches!(next, Change::Sample { .. }),
            "(--demo healthy, change reported): expected the next sample | received: {next:?}"
        );
    }

    #[test]
    fn scenario_names_parse() {
        for scenario in Scenario::ALL {
            let received = Scenario::parse(scenario.name());
            assert_eq!(
                received,
                Some(scenario),
                "(--demo {}): expected {scenario:?} | received: {received:?}",
                scenario.name()
            );
        }
        assert_eq!(Scenario::parse("nonsense"), None);
    }

    #[test]
    fn scenario_names_are_the_ones_the_capture_scripts_pass() {
        // Fixed here so that renaming one breaks this test and not a capture.
        let names: Vec<&str> = Scenario::ALL.iter().map(|scenario| scenario.name()).collect();
        assert_eq!(
            names,
            [
                "healthy",
                "no-driver",
                "standard-user",
                "stopped",
                "fan-control",
                "fan-read-only",
                "fan-no-driver",
                "fan-unknown-board",
                "update-available",
                "tuning-held",
                "tuning-none",
                "power-held",
                "power-desktop",
                "power-unreadable",
                "region-held",
                "mmagent-held",
                "slow-hardware",
            ],
            "(scenario names): expected the 17 names in the order of the enum"
        );
    }

    #[test]
    fn the_two_parts_of_a_load_make_the_whole_one() {
        let demo = DemoBackend::new(Scenario::Healthy);
        let whole = demo.load().unwrap();
        let part = demo.load_without_hardware().unwrap();
        assert!(
            !part.hardware_loaded() && part.status.is_none() && part.sensors.sensors.is_empty(),
            "(demo, part without hardware): expected the status and the list on their way and empty"
        );
        assert_eq!(part.states, whole.states, "(demo, part without hardware): expected the states");
        let hardware = demo.load_hardware().unwrap();
        assert_eq!(
            part.with_hardware(hardware),
            whole,
            "(demo, both parts): expected the whole load"
        );
    }

    #[test]
    fn only_the_hardware_part_waits_in_a_demo_whose_worker_is_slow() {
        let delay = Duration::from_millis(150);
        let demo = DemoBackend::new(Scenario::Healthy).reading_hardware_after(delay);

        let started = std::time::Instant::now();
        demo.load_without_hardware().unwrap();
        demo.load().unwrap();
        assert!(
            started.elapsed() < delay,
            "(demo with slow sensors, everything but the list): expected no wait | received: {:?}",
            started.elapsed()
        );

        let started = std::time::Instant::now();
        demo.load_hardware().unwrap();
        assert!(
            started.elapsed() >= delay,
            "(demo with slow sensors, the list): expected a wait of {delay:?} | received: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_slow_hardware_scenario_is_the_healthy_one_with_a_hardware_part_that_takes_long() {
        assert_eq!(Scenario::SlowHardware.hardware_delay(), SLOW_HARDWARE);
        for scenario in
            Scenario::ALL.into_iter().filter(|scenario| *scenario != Scenario::SlowHardware)
        {
            assert_eq!(
                scenario.hardware_delay(),
                Duration::ZERO,
                "(--demo {}): expected no wait for the list | received: {:?}",
                scenario.name(),
                scenario.hardware_delay()
            );
        }
        // The time of a drift is stamped from the clock at each load, so two
        // loads that straddle a second differ there (#371); the states are
        // what must match.
        let states = |scenario| {
            let mut states = DemoBackend::new(scenario).load().unwrap().states;
            for entry in &mut states {
                entry.last_drift_unix = entry.last_drift_unix.map(|_| 0);
            }
            states
        };
        assert_eq!(
            states(Scenario::SlowHardware),
            states(Scenario::Healthy),
            "(--demo slow-hardware): expected the healthy data"
        );
    }
}
