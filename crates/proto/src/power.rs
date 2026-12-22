//! Power plans, and the power settings the Power page shows.
//!
//! Windows keeps its power settings in *plans* (power schemes): each plan
//! holds one value per setting for when the PC is plugged in and one for
//! when it runs on battery, and one plan is active at a time. Hibernation
//! and fast startup are machine-wide switches outside the plans.
//!
//! The service reports what it finds in a [`PowerStatus`], changes it on a
//! [`PowerChange`] and keeps what the profile's [`PowerConfig`] asks for.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::action::parse_guid;
use crate::invalid::{InvalidField, invalid, is_plain_name};
use crate::message::SystemError;

/// The GUID of the Balanced plan Windows ships, the same on every PC.
pub const BALANCED_PLAN: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
/// Most characters (not bytes) a plan name may have.
pub const PLAN_NAME_MAX: usize = 64;
/// Most plans the profile may name values for.
pub const MAX_PLAN_VALUES: usize = 256;
/// What the Power page and the history say when SysPilot stopped putting
/// the settings back because something kept changing them ([`PowerStatus::held_back`]).
pub const HELD_BACK_TEXT: &str = "Something kept changing the power settings, so SysPilot stopped putting them back until the PC restarts or wakes up, or you apply them again.";

/// Where a setting is shown on the Power page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSection {
    /// When the screen turns off and the PC sleeps or hibernates.
    ScreenAndSleep,
    /// What the power and sleep buttons and the lid do.
    ButtonsAndLid,
    /// Battery levels and what happens when it runs low.
    Battery,
    /// Settings from the plan's advanced options. Advanced level only.
    Advanced,
}

/// What a setting's value means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSettingKind {
    /// Seconds; 0 means never.
    Timeout,
    /// A percentage, 0 to 100.
    Percent,
    /// The battery percentage energy saver turns on at, 0 to 100, where 0
    /// means never and 100 always, as Windows Settings names them.
    SaverThreshold,
    /// One of a fixed list of values, with their names.
    Choice(&'static [(u32, &'static str)]),
}

/// What a machine must have for a setting to matter on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerNeeds {
    /// Every PC.
    Nothing,
    /// A battery.
    Battery,
    /// A lid.
    Lid,
    /// A power button.
    PowerButton,
    /// A sleep button.
    SleepButton,
    /// Hibernation turned on.
    Hibernation,
    /// A processor whose cores aren't all of one kind.
    MixedCores,
}

/// One power setting the Power page shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerSettingSpec {
    /// Stable name, used in the profile and in requests, e.g. `display-off`.
    pub key: &'static str,
    /// Subgroup GUID.
    pub subgroup: &'static str,
    /// Setting GUID.
    pub setting: &'static str,
    /// The setting in plain words, in sentence case.
    pub title: &'static str,
    /// One sentence on what the setting does, for one whose title doesn't
    /// say it.
    pub detail: Option<&'static str>,
    /// What the value means.
    pub kind: PowerSettingKind,
    /// Where the page shows it.
    pub section: PowerSection,
    /// What the machine needs for it to matter.
    pub needs: PowerNeeds,
    /// Whether only the battery value means anything, as with the battery
    /// levels. The page then shows one value.
    pub battery_only: bool,
}

const SUB_VIDEO: &str = "7516b95f-f776-4464-8c53-06167f40cc99";
const SUB_SLEEP: &str = "238c9fa8-0aad-41ed-83f4-97be242c8f20";
const SUB_BUTTONS: &str = "4f971e89-eebd-4455-a8de-9e59040e7347";
const SUB_BATTERY: &str = "e73a048d-bf27-4f12-9731-8b2076e8891f";
const SUB_ENERGY_SAVER: &str = "de830923-a562-41af-a086-e3a2c6bad2da";
const SUB_USB: &str = "2a737441-1930-4402-8d77-b2bebba308a3";
const SUB_PCI_EXPRESS: &str = "501a4d13-42af-4429-9fd1-a8218c268e20";
const SUB_PROCESSOR: &str = "54533251-82be-4824-96c1-47b60b740d00";

/// The action that hibernates, in the action lists below. It needs
/// hibernation turned on.
pub const HIBERNATE_ACTION: (u32, &str) = (2, "Hibernate");
/// What a button press can do, as Windows numbers it.
const BUTTON_ACTIONS: &[(u32, &str)] = &[
    (0, "Do nothing"),
    (1, "Sleep"),
    HIBERNATE_ACTION,
    (3, "Shut down"),
    (4, "Turn off the screen"),
];
/// What closing the lid or a critical battery can do.
const SYSTEM_ACTIONS: &[(u32, &str)] =
    &[(0, "Do nothing"), (1, "Sleep"), HIBERNATE_ACTION, (3, "Shut down")];
const OFF_ON: &[(u32, &str)] = &[(0, "Off"), (1, "On")];
/// How the processor goes above its base speed. Microsoft's reference lists
/// 0 to 4; `powercfg /qh` on Windows 11 has the other two.
const BOOST_MODES: &[(u32, &str)] = &[
    (0, "Off"),
    (1, "On"),
    (2, "Aggressive"),
    (3, "Efficient"),
    (4, "Efficient and aggressive"),
    (5, "Aggressive at guaranteed speed"),
    (6, "Efficient and aggressive at guaranteed speed"),
];

/// Every setting the Power page shows, in display order. The GUIDs and
/// values are those `powercfg /qh` lists; the subgroups are documented in
/// Microsoft's power settings reference.
pub const POWER_SETTINGS: &[PowerSettingSpec] = &[
    PowerSettingSpec {
        key: "display-off",
        subgroup: SUB_VIDEO,
        setting: "3c0bc021-c8a8-4e07-a973-6b14cbcb2b7e",
        title: "Turn off the screen after",
        detail: None,
        kind: PowerSettingKind::Timeout,
        section: PowerSection::ScreenAndSleep,
        needs: PowerNeeds::Nothing,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "sleep-after",
        subgroup: SUB_SLEEP,
        setting: "29f6c1db-86da-48c5-9fdb-f2b67b1f44da",
        title: "Put the PC to sleep after",
        detail: None,
        kind: PowerSettingKind::Timeout,
        section: PowerSection::ScreenAndSleep,
        needs: PowerNeeds::Nothing,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "hibernate-after",
        subgroup: SUB_SLEEP,
        setting: "9d7815a6-7ee4-497e-8888-515a05f02364",
        title: "Hibernate after",
        detail: None,
        kind: PowerSettingKind::Timeout,
        section: PowerSection::ScreenAndSleep,
        needs: PowerNeeds::Hibernation,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "power-button",
        subgroup: SUB_BUTTONS,
        setting: "7648efa3-dd9c-4e3e-b566-50f929386280",
        title: "Pressing the power button",
        detail: None,
        kind: PowerSettingKind::Choice(BUTTON_ACTIONS),
        section: PowerSection::ButtonsAndLid,
        needs: PowerNeeds::PowerButton,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "sleep-button",
        subgroup: SUB_BUTTONS,
        setting: "96996bc0-ad50-47ec-923b-6f41874dd9eb",
        title: "Pressing the sleep button",
        detail: None,
        kind: PowerSettingKind::Choice(BUTTON_ACTIONS),
        section: PowerSection::ButtonsAndLid,
        needs: PowerNeeds::SleepButton,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "lid-close",
        subgroup: SUB_BUTTONS,
        setting: "5ca83367-6e45-459f-a27b-476b1d01c936",
        title: "Closing the lid",
        detail: None,
        kind: PowerSettingKind::Choice(SYSTEM_ACTIONS),
        section: PowerSection::ButtonsAndLid,
        needs: PowerNeeds::Lid,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "energy-saver-at",
        subgroup: SUB_ENERGY_SAVER,
        setting: "e69653ca-cf7f-4f05-aa73-cb833fa90ad4",
        title: "Turn energy saver on at",
        detail: Some(
            "From this charge down, Windows dims the screen and limits background activity.",
        ),
        kind: PowerSettingKind::SaverThreshold,
        section: PowerSection::Battery,
        needs: PowerNeeds::Battery,
        battery_only: true,
    },
    PowerSettingSpec {
        key: "low-battery-level",
        subgroup: SUB_BATTERY,
        setting: "8183ba9a-e910-48da-8769-14ae6dc1170a",
        title: "Low battery level",
        detail: Some("Windows warns that the battery is running low at this charge."),
        kind: PowerSettingKind::Percent,
        section: PowerSection::Battery,
        needs: PowerNeeds::Battery,
        battery_only: true,
    },
    PowerSettingSpec {
        key: "critical-battery-level",
        subgroup: SUB_BATTERY,
        setting: "9a66d8d7-4ff7-4ef9-b5a2-5a326ca2a469",
        title: "Critical battery level",
        detail: Some("At this charge, Windows does what \"At the critical battery level\" says."),
        kind: PowerSettingKind::Percent,
        section: PowerSection::Battery,
        needs: PowerNeeds::Battery,
        battery_only: true,
    },
    PowerSettingSpec {
        key: "critical-battery-action",
        subgroup: SUB_BATTERY,
        setting: "637ea02f-bbcb-4015-8e2c-a1c7b9c0b546",
        title: "At the critical battery level",
        // Sleep keeps what is open in memory, which the battery powers: the
        // choice that matters here is whether work survives it running out.
        detail: Some(
            "Hibernate keeps what is open even if the battery then runs out. Sleep doesn't.",
        ),
        kind: PowerSettingKind::Choice(SYSTEM_ACTIONS),
        section: PowerSection::Battery,
        needs: PowerNeeds::Battery,
        battery_only: true,
    },
    PowerSettingSpec {
        key: "hybrid-sleep",
        subgroup: SUB_SLEEP,
        setting: "94ac6d29-73ce-41a6-809f-6363ba21b47e",
        title: "Hybrid sleep",
        detail: Some("Sleep also saves what is open to the disk, so a power cut loses nothing."),
        kind: PowerSettingKind::Choice(OFF_ON),
        section: PowerSection::Advanced,
        // Hybrid sleep saves to the hibernation file as well.
        needs: PowerNeeds::Hibernation,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "wake-timers",
        subgroup: SUB_SLEEP,
        setting: "bd3b718a-0680-4d9d-8ab2-e1d2b4ac806d",
        title: "Wake timers",
        detail: Some("Lets scheduled tasks, such as Windows updates, wake the PC from sleep."),
        kind: PowerSettingKind::Choice(&[(0, "Off"), (1, "On"), (2, "Important ones only")]),
        section: PowerSection::Advanced,
        needs: PowerNeeds::Nothing,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "usb-selective-suspend",
        subgroup: SUB_USB,
        setting: "48e6b7a6-50f5-4782-a5d4-53bb8f07e226",
        title: "USB selective suspend",
        detail: Some(
            "Windows turns off idle USB devices to save power. Turn it off if a USB device drops out.",
        ),
        kind: PowerSettingKind::Choice(OFF_ON),
        section: PowerSection::Advanced,
        needs: PowerNeeds::Nothing,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "pcie-link-state",
        subgroup: SUB_PCI_EXPRESS,
        setting: "ee12f906-d277-404b-b6da-e5fa1a576df5",
        title: "PCI Express link state power saving",
        detail: Some(
            "Idle links to devices such as the graphics card use less power. Turn it off if a device misbehaves after waking.",
        ),
        kind: PowerSettingKind::Choice(&[(0, "Off"), (1, "Moderate"), (2, "Maximum")]),
        section: PowerSection::Advanced,
        needs: PowerNeeds::Nothing,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "processor-maximum",
        subgroup: SUB_PROCESSOR,
        setting: "bc5038f7-23e0-4960-96da-33abaf5935ec",
        title: "Maximum processor state",
        detail: Some(
            "The highest speed Windows asks the processor for, as a share of its full speed. Lower means less heat and noise, and slower work.",
        ),
        kind: PowerSettingKind::Percent,
        section: PowerSection::Advanced,
        needs: PowerNeeds::Nothing,
        battery_only: false,
    },
    // Windows keeps a value for each efficiency class of cores. Class 1 has
    // the faster ones, and a processor with one kind has class 0 only.
    PowerSettingSpec {
        key: "processor-maximum-fast-cores",
        subgroup: SUB_PROCESSOR,
        setting: "bc5038f7-23e0-4960-96da-33abaf5935ed",
        title: "Maximum state of the faster cores",
        detail: Some(
            "The same for the faster cores of this processor. \"Maximum processor state\" then covers the efficient ones.",
        ),
        kind: PowerSettingKind::Percent,
        section: PowerSection::Advanced,
        needs: PowerNeeds::MixedCores,
        battery_only: false,
    },
    PowerSettingSpec {
        key: "processor-boost",
        subgroup: SUB_PROCESSOR,
        setting: "be337238-0d82-4146-a960-4f3749d470c7",
        title: "Processor boost",
        detail: Some(
            "Lets the processor go above its base speed when it has power and cooling to spare. Off means less heat and noise, and slower work.",
        ),
        kind: PowerSettingKind::Choice(BOOST_MODES),
        section: PowerSection::Advanced,
        needs: PowerNeeds::Nothing,
        battery_only: false,
    },
];

/// The setting with this key.
pub fn power_setting(key: &str) -> Option<&'static PowerSettingSpec> {
    POWER_SETTINGS.iter().find(|spec| spec.key == key)
}

impl PowerSettingSpec {
    /// Whether `value` is one this setting can hold.
    pub fn accepts(&self, value: u32) -> bool {
        match self.kind {
            PowerSettingKind::Timeout => true,
            PowerSettingKind::Percent | PowerSettingKind::SaverThreshold => value <= 100,
            PowerSettingKind::Choice(choices) => choices.iter().any(|(index, _)| *index == value),
        }
    }
}

/// What the profile asks of the power options.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct PowerConfig {
    /// Whether SysPilot keeps the settings below: applies them again when
    /// the service starts and when the PC wakes, and puts them back when
    /// something else changes them. Off, a change is made once and Windows,
    /// apps and the user may change it afterwards.
    pub enforce: bool,
    /// The plan to use while the PC is plugged in, as a GUID. `None` leaves
    /// the plan to Windows.
    pub plugged_in_plan: Option<String>,
    /// The plan to use on battery. `None` uses the plugged-in plan. SysPilot
    /// switches between the two when the power source changes, whether or
    /// not it enforces them.
    pub battery_plan: Option<String>,
    /// Whether hibernation is kept on or off. Only kept while enforcing.
    pub hibernation: Option<bool>,
    /// Whether fast startup is kept on or off. Only kept while enforcing.
    pub fast_startup: Option<bool>,
    /// Setting values kept in plans. Only kept while enforcing.
    #[serde(rename = "value")]
    pub values: Vec<PlanValue>,
}

/// The value of one setting in one plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PlanValue {
    /// Plan GUID.
    pub plan: String,
    /// Setting key from [`POWER_SETTINGS`].
    pub setting: String,
    /// Value while plugged in.
    pub plugged_in: u32,
    /// Value on battery.
    pub battery: u32,
}

/// Checks that `text` is a GUID in `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`
/// form, lower case as Windows reports it.
pub fn validate_plan_guid(field: &str, text: &str) -> Result<(), InvalidField> {
    let lower = !text.bytes().any(|b| b.is_ascii_uppercase());
    if parse_guid(text).is_some() && !text.starts_with('{') && lower {
        Ok(())
    } else {
        Err(invalid(field, "a lower-case plan GUID", text))
    }
}

/// Checks a plan name: not blank, at most [`PLAN_NAME_MAX`] characters, no
/// control characters.
pub fn validate_plan_name(name: &str) -> Result<(), InvalidField> {
    // The message spells the limit out; changing it breaks the build here
    // instead of leaving the message wrong.
    const _: () = assert!(PLAN_NAME_MAX == 64);
    let expected = "a name of 1 to 64 characters without control characters";
    if is_plain_name(name, PLAN_NAME_MAX) { Ok(()) } else { Err(invalid("name", expected, name)) }
}

/// Checks one value against its setting.
fn validate_value(setting: &str, value: u32) -> Result<(), InvalidField> {
    let field = format!("value[{setting}]");
    let Some(spec) = power_setting(setting) else {
        return Err(invalid(field, "a known power setting", setting));
    };
    if spec.accepts(value) {
        Ok(())
    } else {
        Err(invalid(field, "a value the setting can hold", value))
    }
}

impl PowerConfig {
    /// The plan for the given power source, if SysPilot chooses one.
    pub fn plan_for(&self, on_battery: bool) -> Option<&str> {
        let battery = self.battery_plan.as_deref().filter(|_| on_battery);
        battery.or(self.plugged_in_plan.as_deref())
    }

    /// Whether SysPilot keeps or chooses anything.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Checks every field.
    pub fn validate(&self) -> Result<(), InvalidField> {
        if let Some(plan) = &self.plugged_in_plan {
            validate_plan_guid("plugged-in-plan", plan)?;
        }
        if let Some(plan) = &self.battery_plan {
            validate_plan_guid("battery-plan", plan)?;
            if self.plugged_in_plan.is_none() {
                return Err(invalid("battery-plan", "a plugged-in plan as well", plan));
            }
        }
        // The message below spells the limit out, as in `validate_tuning`.
        const _: () = assert!(MAX_PLAN_VALUES == 256);
        if self.values.len() > MAX_PLAN_VALUES {
            return Err(invalid("value", "at most 256 values", self.values.len()));
        }
        let mut seen = HashSet::new();
        for value in &self.values {
            validate_plan_guid("value.plan", &value.plan)?;
            validate_value(&value.setting, value.plugged_in)?;
            validate_value(&value.setting, value.battery)?;
            if !seen.insert((value.plan.as_str(), value.setting.as_str())) {
                let both = format!("{} {}", value.plan, value.setting);
                return Err(invalid("value", "one value per plan and setting", both));
            }
        }
        Ok(())
    }
}

/// A change to the power options, made at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerChange {
    /// Starts or stops keeping the settings. Starting records what is in
    /// effect now: the plans, their values, hibernation and fast startup.
    Enforce(bool),
    /// The plans to use plugged in and on battery; activates the one for the
    /// current power source. `battery` needs `plugged_in`.
    Plans {
        /// Plan GUID for when the PC is plugged in.
        plugged_in: Option<String>,
        /// Plan GUID for when it runs on battery; `None` uses `plugged_in`.
        battery: Option<String>,
    },
    /// Sets one setting of one plan. `None` leaves that power source's value.
    Value {
        /// Plan GUID.
        plan: String,
        /// Setting key from [`POWER_SETTINGS`].
        setting: String,
        /// The new value while plugged in.
        plugged_in: Option<u32>,
        /// The new value on battery.
        battery: Option<u32>,
    },
    /// Turns hibernation on or off.
    Hibernation(bool),
    /// Turns fast startup on or off.
    FastStartup(bool),
    /// Makes a new plan as a copy of another.
    CreatePlan {
        /// GUID of the plan to copy.
        from: String,
        /// Name of the new plan.
        name: String,
    },
    /// Gives a plan a new name.
    RenamePlan {
        /// Plan GUID.
        plan: String,
        /// The new name.
        name: String,
    },
    /// Deletes a plan. The active plan and the plans SysPilot uses can't be
    /// deleted.
    DeletePlan {
        /// Plan GUID.
        plan: String,
    },
}

impl PowerChange {
    /// Checks the shape of the change. Whether the plans exist is known to
    /// the service alone.
    pub fn validate(&self) -> Result<(), InvalidField> {
        match self {
            Self::Enforce(_) | Self::Hibernation(_) | Self::FastStartup(_) => Ok(()),
            Self::Plans { plugged_in, battery } => PowerConfig {
                plugged_in_plan: plugged_in.clone(),
                battery_plan: battery.clone(),
                ..PowerConfig::default()
            }
            .validate(),
            Self::Value { plan, setting, plugged_in, battery } => {
                validate_plan_guid("plan", plan)?;
                if plugged_in.is_none() && battery.is_none() {
                    return Err(invalid("value", "a plugged-in or battery value", "none"));
                }
                for value in [plugged_in, battery].into_iter().flatten() {
                    validate_value(setting, *value)?;
                }
                Ok(())
            }
            Self::CreatePlan { from: plan, name } | Self::RenamePlan { plan, name } => {
                validate_plan_guid("plan", plan)?;
                validate_plan_name(name)
            }
            Self::DeletePlan { plan } => validate_plan_guid("plan", plan),
        }
    }
}

/// What a machine has that power settings depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PowerHardware {
    /// A system battery.
    pub battery: bool,
    /// A lid switch.
    pub lid: bool,
    /// A power button.
    pub power_button: bool,
    /// A sleep button.
    pub sleep_button: bool,
    /// A processor with cores of more than one kind.
    pub mixed_cores: bool,
}

impl PowerHardware {
    /// Whether a setting that needs `needs` matters on this machine, with
    /// hibernation on or off as given.
    pub fn has(&self, needs: PowerNeeds, hibernation: bool) -> bool {
        match needs {
            PowerNeeds::Nothing => true,
            PowerNeeds::Battery => self.battery,
            PowerNeeds::Lid => self.lid,
            PowerNeeds::PowerButton => self.power_button,
            PowerNeeds::SleepButton => self.sleep_button,
            PowerNeeds::Hibernation => hibernation,
            PowerNeeds::MixedCores => self.mixed_cores,
        }
    }
}

/// One setting's values in a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerSettingValue {
    /// Setting key from [`POWER_SETTINGS`].
    pub setting: String,
    /// Value while plugged in.
    pub plugged_in: u32,
    /// Value on battery.
    pub battery: u32,
}

/// A plan as Windows lists it, with the values of the settings the page
/// shows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PowerPlanStatus {
    /// Plan GUID.
    pub guid: String,
    /// Name, as Windows shows it.
    pub name: String,
    /// Values of the settings in [`POWER_SETTINGS`] that the plan has.
    pub values: Vec<PowerSettingValue>,
}

impl PowerPlanStatus {
    /// The values of a setting, if the plan has it.
    pub fn value(&self, setting: &str) -> Option<&PowerSettingValue> {
        self.values.iter().find(|value| value.setting == setting)
    }
}

/// The power options as the service sees them. Part of
/// [`crate::message::ServiceStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PowerStatus {
    /// Every plan, in the order Windows lists them.
    pub plans: Vec<PowerPlanStatus>,
    /// GUID of the active plan.
    pub active_plan: String,
    /// Whether the PC runs on battery now.
    pub on_battery: bool,
    /// What the machine has.
    pub hardware: PowerHardware,
    /// Whether hibernation is on. `None` when the service could not read
    /// it, which is not the same as off: `problem` says why.
    pub hibernation: Option<bool>,
    /// Whether fast startup is on, as Windows keeps the value; see
    /// [`fast_startup_in_effect`]. `None` when the service could not read it.
    pub fast_startup: Option<bool>,
    /// Whether something kept changing the settings back, so that SysPilot
    /// stopped putting them back until it is asked to apply them again.
    pub held_back: bool,
    /// What went wrong reading or keeping the settings, if it is still so:
    /// why the plan for the power source isn't on, what the last keeping
    /// attempt could not do, then every read that failed.
    pub problems: Vec<PowerProblem>,
}

/// A plan as a problem names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRef {
    /// The plan's GUID.
    pub guid: String,
    /// Its name as Windows lists it; `None` when the list couldn't be read.
    pub name: Option<String>,
}

impl std::fmt::Display for PlanRef {
    /// The name in quotes, or the GUID, which still says which plan it is.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(name) => write!(f, "\"{name}\""),
            None => f.write_str(&self.guid),
        }
    }
}

/// How many settings of a plan a history line put back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanCount {
    /// The plan.
    pub plan: PlanRef,
    /// How many of its settings.
    pub count: u32,
}

/// A machine-wide switch a history line put back, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchState {
    /// [`PowerPart::Hibernation`] or [`PowerPart::FastStartup`].
    pub part: PowerPart,
    /// Whether it was put back on.
    pub on: bool,
}

impl std::fmt::Display for SwitchState {
    /// "hibernation on", as the middle of an English sentence says it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.part {
            PowerPart::Hibernation => "hibernation",
            PowerPart::FastStartup => "fast startup",
            PowerPart::Plans => "the power plans",
            PowerPart::ActivePlan => "the active power plan",
        };
        write!(f, "{name} {}", if self.on { "on" } else { "off" })
    }
}

/// Something of the power options a problem names that is no plan setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerPart {
    /// The list of plans.
    Plans,
    /// Which plan is in use.
    ActivePlan,
    /// The hibernation switch.
    Hibernation,
    /// The fast startup switch.
    FastStartup,
}

impl PowerPart {
    /// The English name at the start of a sentence.
    fn english(self) -> &'static str {
        match self {
            Self::Plans => "The power plans",
            Self::ActivePlan => "The active power plan",
            Self::Hibernation => "Hibernation",
            Self::FastStartup => "Fast startup",
        }
    }
}

/// What went wrong reading or keeping the power options, as data, so that
/// the app says it in its own language. [`Display`](std::fmt::Display) is
/// the English of the history and the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerProblem {
    /// The plan chosen for the power source now wasn't switched on.
    SourcePlanNotOn(SystemError),
    /// A kept plan couldn't be switched on.
    PlanNotOn {
        /// The plan.
        plan: PlanRef,
        /// Windows' refusal.
        error: SystemError,
    },
    /// A kept plan is no longer in Windows, so its settings couldn't be put
    /// back.
    PlanGone {
        /// The plan's GUID.
        plan: String,
    },
    /// A kept setting couldn't be put back.
    SettingNotPutBack {
        /// The setting's key, as [`power_setting`] knows it.
        setting: String,
        /// The plan it is kept in.
        plan: PlanRef,
        /// Windows' refusal.
        error: SystemError,
    },
    /// Hibernation or fast startup couldn't be put back.
    SwitchNotPutBack {
        /// Which.
        part: PowerPart,
        /// Windows' refusal.
        error: SystemError,
    },
    /// Something couldn't be read.
    Unread {
        /// What.
        part: PowerPart,
        /// Windows' refusal.
        error: SystemError,
    },
    /// A setting of a plan couldn't be read.
    SettingUnread {
        /// The setting's key, as [`power_setting`] knows it.
        setting: String,
        /// The plan.
        plan: PlanRef,
        /// Windows' refusal.
        error: SystemError,
    },
    /// This many more kept settings couldn't be put back, past those named.
    MoreNotPutBack(u32),
    /// This many more settings couldn't be read, past those named.
    MoreUnread(u32),
}

impl std::fmt::Display for PowerProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let title =
            |key: &str| power_setting(key).map_or(key.to_owned(), |spec| spec.title.to_owned());
        match self {
            Self::SourcePlanNotOn(error) => {
                write!(f, "The plan for this power source wasn't switched on: {error}")
            }
            Self::PlanNotOn { plan, error } => {
                write!(f, "The plan {plan} couldn't be switched on: {error}")
            }
            Self::PlanGone { plan } => write!(
                f,
                "The kept plan {plan} is no longer in Windows, so its settings couldn't be put back"
            ),
            Self::SettingNotPutBack { setting, plan, error } => {
                write!(f, "\"{}\" couldn't be put back in plan {plan}: {error}", title(setting))
            }
            Self::SwitchNotPutBack { part, error } => {
                write!(f, "{} couldn't be put back: {error}", part.english())
            }
            Self::Unread { part, error } => {
                write!(f, "{} couldn't be read: {error}", part.english())
            }
            Self::SettingUnread { setting, plan, error } => {
                write!(f, "The \"{}\" setting of {plan} couldn't be read: {error}", title(setting))
            }
            Self::MoreNotPutBack(count) => {
                write!(f, "And {count} more kept power settings couldn't be put back")
            }
            Self::MoreUnread(count) => {
                write!(f, "And {count} more power settings couldn't be read")
            }
        }
    }
}

impl PowerStatus {
    /// The plan with this GUID.
    pub fn plan(&self, guid: &str) -> Option<&PowerPlanStatus> {
        self.plans.iter().find(|plan| plan.guid == guid)
    }

    /// Whether hibernation may be on: it is, or it could not be read. What
    /// depends on hibernation, such as the "Hibernate" action, stays within
    /// reach in the second case rather than being hidden on a guess.
    pub fn hibernation_may_be_on(&self) -> bool {
        self.hibernation != Some(false)
    }
}

/// Whether fast startup does anything, given the two switches as read.
/// Windows keeps fast startup's own value while hibernation is off, but it
/// has no effect then, so it counts as off. `None` when a failed read leaves
/// the answer open: fast startup unread, or on while hibernation is unread.
pub fn fast_startup_in_effect(
    fast_startup: Option<bool>,
    hibernation: Option<bool>,
) -> Option<bool> {
    match (fast_startup, hibernation) {
        (_, Some(false)) | (Some(false), _) => Some(false),
        (Some(true), Some(true)) => Some(true),
        (None, _) | (Some(true), None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIGH_PERFORMANCE: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";

    fn value(setting: &str, plugged_in: u32, battery: u32) -> PlanValue {
        PlanValue { plan: BALANCED_PLAN.into(), setting: setting.into(), plugged_in, battery }
    }

    #[test]
    fn every_setting_has_a_unique_key_and_well_formed_guids() {
        let mut keys = HashSet::new();
        for spec in POWER_SETTINGS {
            assert!(keys.insert(spec.key), "(power setting {}): expected a unique key", spec.key);
            for guid in [spec.subgroup, spec.setting] {
                assert_eq!(
                    validate_plan_guid(spec.key, guid),
                    Ok(()),
                    "(power setting {}): expected lower-case GUIDs | received: {guid}",
                    spec.key
                );
            }
            assert_eq!(power_setting(spec.key), Some(spec));
        }
    }

    /// The advanced settings have technical names, and a battery level alone
    /// doesn't say what happens at it; each of these says what it does.
    #[test]
    fn every_advanced_and_battery_setting_explains_itself_in_a_sentence() {
        // The battery levels say what happens at them, and the critical
        // action what its choices keep.
        let needs_detail = |spec: &&PowerSettingSpec| {
            matches!(spec.section, PowerSection::Advanced | PowerSection::Battery)
                || matches!(spec.kind, PowerSettingKind::Percent | PowerSettingKind::SaverThreshold)
        };
        for spec in POWER_SETTINGS.iter().filter(needs_detail) {
            let detail = spec.detail.unwrap_or_else(|| {
                panic!("({}): expected a detail sentence | received: None", spec.key)
            });
            assert!(
                detail.ends_with('.') && detail.starts_with(char::is_uppercase),
                "({}): expected a capitalised sentence ending in a period | received: {detail:?}",
                spec.key
            );
        }
    }

    #[test]
    fn values_are_judged_by_the_kind_of_setting() {
        let screen = power_setting("display-off").unwrap();
        assert!(screen.accepts(0) && screen.accepts(18_000));
        let level = power_setting("low-battery-level").unwrap();
        assert!(level.accepts(100) && !level.accepts(101));
        let lid = power_setting("lid-close").unwrap();
        assert!(lid.accepts(3) && !lid.accepts(4), "the lid can't turn off the screen");
    }

    #[test]
    fn the_plan_for_a_power_source_falls_back_to_the_plugged_in_one() {
        let mut config = PowerConfig::default();
        assert_eq!(config.plan_for(false), None);
        config.plugged_in_plan = Some(BALANCED_PLAN.into());
        assert_eq!(config.plan_for(true), Some(BALANCED_PLAN), "battery uses plugged in");
        config.battery_plan = Some(HIGH_PERFORMANCE.into());
        assert_eq!(config.plan_for(true), Some(HIGH_PERFORMANCE));
        assert_eq!(config.plan_for(false), Some(BALANCED_PLAN));
    }

    #[test]
    fn a_config_names_the_field_it_rejects() {
        let cases = [
            (
                PowerConfig { battery_plan: Some(BALANCED_PLAN.into()), ..PowerConfig::default() },
                "battery-plan",
            ),
            (
                PowerConfig {
                    plugged_in_plan: Some(BALANCED_PLAN.to_uppercase()),
                    ..PowerConfig::default()
                },
                "plugged-in-plan",
            ),
            (
                PowerConfig { values: vec![value("lid-close", 1, 7)], ..PowerConfig::default() },
                "value[lid-close]",
            ),
            (
                PowerConfig { values: vec![value("no-such", 1, 1)], ..PowerConfig::default() },
                "value[no-such]",
            ),
            (
                PowerConfig {
                    values: vec![value("display-off", 1, 1), value("display-off", 2, 2)],
                    ..PowerConfig::default()
                },
                "value",
            ),
        ];
        for (config, field) in cases {
            let error = config.validate().expect_err(field);
            assert_eq!(error.field, field, "(rejected config): {error}");
        }
        let fine = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: Some(HIGH_PERFORMANCE.into()),
            hibernation: Some(false),
            fast_startup: Some(false),
            values: vec![value("display-off", 600, 300)],
        };
        assert_eq!(fine.validate(), Ok(()));
    }

    #[test]
    fn plan_names_are_limited_in_characters_not_bytes() {
        assert_eq!(validate_plan_name("Quiet"), Ok(()));
        assert_eq!(validate_plan_name(&"é".repeat(PLAN_NAME_MAX)), Ok(()));
        for bad in ["", "   ", "a\nb"] {
            let error = validate_plan_name(bad).unwrap_err();
            assert_eq!(
                (error.field.as_str(), error.received.as_str()),
                ("name", bad),
                "({bad:?}): expected the name field to refuse the value"
            );
        }
        let long = "a".repeat(PLAN_NAME_MAX + 1);
        let error = validate_plan_name(&long).unwrap_err();
        assert_eq!(error.field, "name");
    }

    #[test]
    fn a_change_is_checked_before_it_reaches_windows() {
        let empty = PowerChange::Value {
            plan: BALANCED_PLAN.into(),
            setting: "display-off".into(),
            plugged_in: None,
            battery: None,
        };
        assert_eq!(empty.validate().unwrap_err().field, "value");
        let out_of_range = PowerChange::Value {
            plan: BALANCED_PLAN.into(),
            setting: "low-battery-level".into(),
            plugged_in: None,
            battery: Some(150),
        };
        assert_eq!(out_of_range.validate().unwrap_err().field, "value[low-battery-level]");
        let nameless = PowerChange::CreatePlan { from: BALANCED_PLAN.into(), name: " ".into() };
        assert_eq!(nameless.validate().unwrap_err().field, "name");
        let battery_alone =
            PowerChange::Plans { plugged_in: None, battery: Some(BALANCED_PLAN.into()) };
        assert_eq!(battery_alone.validate().unwrap_err().field, "battery-plan");
        assert_eq!(
            PowerChange::DeletePlan { plan: "x".into() }.validate().unwrap_err().field,
            "plan"
        );
        assert_eq!(PowerChange::Enforce(true).validate(), Ok(()));
    }

    #[test]
    fn hardware_decides_which_settings_matter() {
        let desktop = PowerHardware { power_button: true, ..PowerHardware::default() };
        assert!(desktop.has(PowerNeeds::PowerButton, false));
        assert!(!desktop.has(PowerNeeds::Lid, false));
        assert!(!desktop.has(PowerNeeds::Battery, false));
        assert!(desktop.has(PowerNeeds::Hibernation, true));
        assert!(!desktop.has(PowerNeeds::Hibernation, false));
        assert!(!desktop.has(PowerNeeds::MixedCores, false));
        let mixed = PowerHardware { mixed_cores: true, ..desktop };
        assert!(mixed.has(PowerNeeds::MixedCores, false));
    }

    #[test]
    fn fast_startup_counts_as_off_while_hibernation_is_off_and_unknown_while_unread() {
        let cases = [
            // (fast startup as read, hibernation as read, in effect)
            (Some(true), Some(true), Some(true)),
            (Some(true), Some(false), Some(false)),
            (Some(false), Some(true), Some(false)),
            (Some(false), Some(false), Some(false)),
            (Some(true), None, None),
            (Some(false), None, Some(false)),
            (None, Some(true), None),
            (None, Some(false), Some(false)),
            (None, None, None),
        ];
        for (fast_startup, hibernation, expected) in cases {
            let received = fast_startup_in_effect(fast_startup, hibernation);
            assert_eq!(
                received, expected,
                "(fast startup {fast_startup:?}, hibernation {hibernation:?}): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn hibernation_may_be_on_unless_it_was_read_as_off() {
        for (hibernation, expected) in [(Some(true), true), (None, true), (Some(false), false)] {
            let status = PowerStatus { hibernation, ..PowerStatus::default() };
            assert_eq!(
                status.hibernation_may_be_on(),
                expected,
                "(hibernation {hibernation:?}): expected {expected}"
            );
        }
    }

    #[test]
    fn an_unread_switch_survives_the_wire_as_unread_not_as_off() {
        let status =
            PowerStatus { hibernation: None, fast_startup: Some(false), ..PowerStatus::default() };
        let wire = postcard::to_stdvec(&status).unwrap();
        let received = postcard::from_bytes::<PowerStatus>(&wire).unwrap();
        assert_eq!(
            (received.hibernation, received.fast_startup),
            (None, Some(false)),
            "(unread hibernation, fast startup off): expected both as sent"
        );
    }

    #[test]
    fn the_config_round_trips_through_toml_and_the_wire() {
        let config = PowerConfig {
            enforce: true,
            plugged_in_plan: Some(BALANCED_PLAN.into()),
            battery_plan: None,
            hibernation: Some(true),
            fast_startup: None,
            values: vec![value("display-off", 600, 300)],
        };
        let text = toml::to_string(&config).unwrap();
        assert!(text.contains("[[value]]"), "{text}");
        assert_eq!(toml::from_str::<PowerConfig>(&text).unwrap(), config);
        let wire = postcard::to_stdvec(&config).unwrap();
        assert_eq!(postcard::from_bytes::<PowerConfig>(&wire).unwrap(), config);
    }
}
