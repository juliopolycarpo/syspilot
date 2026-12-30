//! The app: its state, what can happen to it, and the window around the
//! pages.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use syspilot_proto::Instance;
use syspilot_proto::catalog::Category;
use syspilot_proto::message::{Keep, Request, TweakChange};
use syspilot_proto::power::PowerChange;
use syspilot_proto::profile::{CustomAction, LoggingConfig, UpdateMode};
use syspilot_proto::region::RegionChoices;
use syspilot_proto::tuning::{TuningDevice, TuningSetting};
use syspilot_proto::win::high_contrast;
use syspilot_text::{Language, LanguageChoice, Text};
use windows_reactor::*;

use crate::backend::{Backend, BackendHandle, Change, Failure, Listener};
use crate::form::{Choice, CustomForm, Field};
use crate::model::{
    self, Hardware, HomeSummary, Link, LoadProgress, Snapshot, Tone, Trends, TuningAction,
    TuningDrafts, ViewLevel,
};
use crate::preferences::{Preferences, Store, Theme};
use crate::widgets::{self, Palette, glyph};
use crate::{keys, launch, pages, unseen};

mod actions;
mod logging;
mod mmagent;
mod power;
mod press;
mod processes;
pub use processes::{Processes, SortBy};
mod region;
mod settling;

pub use actions::Action;
pub use mmagent::{MmAgentDraft, MmAgentInput};
pub use power::PowerInput;
use press::Presses;
pub use press::{Flip, Press};
pub use region::RegionInput;
use settling::Settling;

/// Pause before trying to reach the service again.
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// How the app was started.
#[derive(Clone, PartialEq)]
pub struct Launch {
    /// Where the data comes from.
    pub backend: BackendHandle,
    /// Where preferences are kept. `None` keeps them for this run only.
    pub preferences_store: Option<Store>,
    /// Page to open on.
    pub page: Page,
    /// Level to use for this run instead of the stored one.
    pub level: Option<ViewLevel>,
    /// Colours to use for this run instead of the stored ones.
    pub theme: Option<Theme>,
    /// Display language to use for this run instead of the stored preference.
    pub language: Option<Language>,
    /// Arguments to start the app again with, e.g. elevated.
    pub arguments: Vec<String>,
    /// Arguments for the service executable to install and start the
    /// service this app talks to.
    pub install_arguments: Vec<String>,
    /// The instance whose updates the app hands over to the update
    /// companion. `None` in a demo, which installs nothing.
    pub companion_instance: Option<Instance>,
}

/// A destination in the navigation pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    /// Overview.
    Home,
    /// Memory management (`MMAgent`) settings and the performance tweaks.
    Performance,
    /// Live processes and their scheduling settings.
    Processes,
    /// The tweaks of one category. The performance, power and region
    /// categories have pages of their own, which [`Page::for_category`]
    /// sends them to.
    Tweaks(Category),
    /// Power plans, their settings, hibernation, fast startup and the power
    /// tweaks.
    Power,
    /// The time zone, the clock, the user's languages, keyboards and
    /// formats, and the region tweaks (clock and spelling). The region
    /// category's tweaks are on it, as the power ones are on [`Page::Power`].
    Region,
    /// Live sensor readings.
    Sensors,
    /// Fan speeds and curves. Advanced level only.
    Fans,
    /// Power limits, clocks and voltages of devices whose driver lets them
    /// be set. Advanced level only.
    Tuning,
    /// Hardware and software inventory.
    System,
    /// User-defined actions. Advanced level only.
    Custom,
    /// What the service did. Advanced level only.
    History,
    /// The app's and the service's settings.
    Settings,
}

impl Page {
    /// Every page, in pane order.
    pub const ALL: [Self; 18] = [
        Self::Home,
        Self::Performance,
        Self::Power,
        Self::Region,
        Self::Tweaks(Category::Privacy),
        Self::Tweaks(Category::Security),
        Self::Tweaks(Category::Updates),
        Self::Tweaks(Category::Reliability),
        Self::Tweaks(Category::Other),
        Self::Tweaks(Category::Edge),
        Self::Processes,
        Self::Sensors,
        Self::Fans,
        Self::Tuning,
        Self::System,
        Self::Custom,
        Self::History,
        Self::Settings,
    ];

    /// Stable name, used as navigation tag and on the command line.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Processes => "processes",
            Self::Performance | Self::Tweaks(Category::Performance) => "performance",
            Self::Power | Self::Tweaks(Category::Power) => "power",
            Self::Region | Self::Tweaks(Category::Region) => "time-and-language",
            Self::Tweaks(Category::Privacy) => "privacy",
            Self::Tweaks(Category::Security) => "security",
            Self::Tweaks(Category::Updates) => "windows-update",
            Self::Tweaks(Category::Reliability) => "reliability",
            Self::Tweaks(Category::Other) => "look-and-feel",
            Self::Tweaks(Category::Edge) => "edge",
            Self::Sensors => "sensors",
            Self::Fans => "fans",
            Self::Tuning => "tuning",
            Self::System => "system",
            Self::Custom => "custom-actions",
            Self::History => "history",
            Self::Settings => "settings",
        }
    }

    /// The page with this tag.
    pub fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|page| page.tag() == tag)
    }

    /// The page that shows the tweaks of `category`.
    pub fn for_category(category: Category) -> Self {
        match category {
            Category::Performance => Self::Performance,
            Category::Power => Self::Power,
            Category::Region => Self::Region,
            other => Self::Tweaks(other),
        }
    }

    /// Name in the pane.
    pub fn label(self, language: Language) -> &'static str {
        match self {
            Self::Home => {
                language.pick(Text { en: "Home", pt_br: "Início", es: "Inicio", fr: "Accueil" })
            }
            Self::Processes => language.pick(Text {
                en: "Processes",
                pt_br: "Processos",
                es: "Procesos",
                fr: "Processus",
            }),
            Self::Performance => model::category_name(Category::Performance, language),
            Self::Power => model::category_name(Category::Power, language),
            Self::Region => model::category_name(Category::Region, language),
            Self::Tweaks(category) => model::category_name(category, language),
            Self::Sensors => language.pick(Text {
                en: "Sensors",
                pt_br: "Sensores",
                es: "Sensores",
                fr: "Capteurs",
            }),
            Self::Fans => language.pick(Text {
                en: "Fans",
                pt_br: "Ventoinhas",
                es: "Ventiladores",
                fr: "Ventilateurs",
            }),
            Self::Tuning => language.pick(Text {
                en: "Tuning",
                pt_br: "Ajuste fino",
                es: "Ajuste fino",
                fr: "Réglage fin",
            }),
            Self::System => {
                language
                    .pick(Text { en: "System", pt_br: "Sistema", es: "Sistema", fr: "Système" })
            }
            Self::Custom => language.pick(Text {
                en: "Custom actions",
                pt_br: "Ações personalizadas",
                es: "Acciones personalizadas",
                fr: "Actions personnalisées",
            }),
            Self::History => language.pick(Text {
                en: "History",
                pt_br: "Histórico",
                es: "Historial",
                fr: "Historique",
            }),
            Self::Settings => language.pick(Text {
                en: "Settings",
                pt_br: "Configurações",
                es: "Configuración",
                fr: "Paramètres",
            }),
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Self::Home => glyph::HOME,
            Self::Performance | Self::Tweaks(Category::Performance) => glyph::PERFORMANCE,
            Self::Processes => glyph::PROCESSES,
            Self::Power | Self::Tweaks(Category::Power) => glyph::POWER,
            Self::Region | Self::Tweaks(Category::Region) => glyph::TIME_AND_LANGUAGE,
            Self::Tweaks(Category::Privacy) => glyph::PRIVACY,
            Self::Tweaks(Category::Security) => glyph::SECURITY,
            Self::Tweaks(Category::Updates) => glyph::UPDATES,
            Self::Tweaks(Category::Reliability) => glyph::RELIABILITY,
            Self::Tweaks(Category::Other) => glyph::APPEARANCE,
            Self::Tweaks(Category::Edge) => glyph::BROWSER,
            Self::Sensors => glyph::SENSORS,
            Self::Fans => glyph::FANS,
            Self::Tuning => glyph::TUNING,
            Self::System => glyph::SYSTEM,
            Self::Custom => glyph::CUSTOM,
            Self::History => glyph::HISTORY,
            Self::Settings => glyph::SETTINGS,
        }
    }

    /// Whether the page exists at `level`.
    pub fn exists_at(self, level: ViewLevel) -> bool {
        level == ViewLevel::Advanced
            || !matches!(self, Self::Fans | Self::Tuning | Self::Custom | Self::History)
    }

    /// Whether the page shows live sensor readings.
    fn shows_readings(self) -> bool {
        matches!(self, Self::Home | Self::Sensors | Self::Fans)
    }

    /// What each load of the page asks the service to look at again first,
    /// for a page that shows what only a job of the service reads: the
    /// tunable devices on the Tuning page, the memory management settings on
    /// the Performance page. Only those pages: the tuner and `Get-MMAgent`
    /// run as processes of their own and are not started for pages that do
    /// not show what they find. The service skips a look it made moments ago.
    fn refresh_request(self) -> Option<Request> {
        match self {
            Self::Tuning => Some(Request::RefreshTuning),
            Self::Performance => Some(Request::RefreshMmAgent),
            _ => None,
        }
    }

    /// Whether arriving at the page loads the data again: the page shows
    /// what can change outside SysPilot without the service telling, such as
    /// a power plan added in Windows.
    fn loads_on_arrival(self) -> bool {
        matches!(self, Self::Performance | Self::Tuning | Self::Power | Self::Region)
    }

    /// Whether the page has nothing to show without the service's status, its
    /// system information or its sensors, which the service answers when its
    /// sensor worker has looked at the machine (decision 69). The page says it
    /// is loading until they are in. The others show their content from the
    /// rest of the load: Home leaves out what these hold and adds it on
    /// arrival. Settings is among the others: the theme and the level need
    /// nothing from the service, and its update and hardware access rows
    /// appear when the status is in.
    pub fn needs_hardware(self) -> bool {
        matches!(
            self,
            Self::Performance
                | Self::Power
                | Self::Region
                | Self::Sensors
                | Self::Fans
                | Self::Tuning
                | Self::System
        )
    }
}

/// A question the app is asking before it acts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dialog {
    Process(syspilot_proto::process_policy::Change),
    /// Turning on a tweak that lowers security or reliability.
    Weakens {
        /// Tweak ID.
        id: String,
        /// What is kept of it when the user agrees.
        keep: Keep,
        /// Tweak title, with the choice when it is the choice that weakens.
        title: String,
        /// The risk, from the catalog.
        risk: String,
    },
    /// Switching to the Advanced level for the first time.
    AdvancedLevel,
    /// Removing a custom action.
    RemoveCustom {
        /// Action ID.
        id: String,
        /// Action title.
        title: String,
    },
    /// Deleting the history.
    ClearHistory,
    /// Putting clocks or voltages that are not the driver's into effect.
    Tuning {
        /// Device name.
        name: String,
        /// What to do when the user agrees. The request is made then, from
        /// the settings as they are by that time.
        action: TuningAction,
    },
    /// Removing a power plan.
    RemovePlan {
        /// Plan GUID.
        guid: String,
        /// Plan name.
        name: String,
    },
    /// Turning a tweak on with the entries it requires, or off with the
    /// entries that require it.
    Together {
        /// Tweak ID.
        id: String,
        /// What is kept of the tweak when the user agrees.
        keep: Keep,
        /// Whether the other entries are turned on.
        on: bool,
        /// Tweak title.
        title: String,
        /// The other entries' IDs.
        others: Vec<String>,
        /// Their titles as a list, as the language writes one.
        names: String,
    },
}

/// What a flip of a tweak's switch leads to.
#[derive(Debug, Clone, PartialEq)]
pub enum Flipped {
    /// The request that makes the change.
    Send(Request),
    /// A question first.
    Ask(Dialog),
}

/// What turning the tweak `id` on or off leads to; see [`tweak_change`].
pub fn tweak_flip(snapshot: &Snapshot, id: &str, on: bool, language: Language) -> Flipped {
    let keep = if on { Keep::Default } else { Keep::LeaveAlone };
    tweak_change(snapshot, id, keep, language)
}

/// What asking to `keep` something of the tweak `id` leads to, from what
/// `snapshot` reports: a question when it weakens the PC, when entries it
/// requires are off, or when entries that are on require it. The service
/// refuses the last two when asked for the tweak alone, so the app asks to
/// change them together.
pub fn tweak_change(snapshot: &Snapshot, id: &str, keep: Keep, language: Language) -> Flipped {
    let catalog = &snapshot.catalog;
    let alone = Flipped::Send(keep_request(id, &keep));
    let Some(tweak) = catalog.get(id) else { return alone };
    let choice = match &keep {
        Keep::LeaveAlone => None,
        Keep::Default => tweak.default_choice(),
        Keep::Choice(key) => tweak.choice(key),
    };
    if keep != Keep::LeaveAlone {
        let title = model::tweak_title(tweak, language);
        let at_risk = choice
            .and_then(|choice| {
                let risk = model::choice_risk(tweak, choice, language)?;
                let label = model::choice_label(tweak, choice, language);
                Some((format!("{title}{} {label}", syspilot_text::format::colon(language)), risk))
            })
            .or_else(|| {
                let risk = tweak.weakens().then(|| model::tweak_risk(tweak, language))?;
                Some((title, risk.unwrap_or_default()))
            });
        if let Some((title, risk)) = at_risk {
            return Flipped::Ask(Dialog::Weakens { id: id.to_owned(), keep, title, risk });
        }
    }
    let (enabled, kept) = (model::enabled_entry_ids(snapshot), model::kept_choices(snapshot));
    let mut on = keep != Keep::LeaveAlone;
    let mut others = if on { catalog.unmet_requirements(&enabled, &kept, id) } else { Vec::new() };
    // What others build on is the default choice: any other one leaves them
    // with nothing to do, as turning the entry off does.
    if others.is_empty() && (!on || choice != tweak.default_choice()) {
        on = false;
        others = catalog.enabled_dependents(&enabled, id);
    }
    if others.is_empty() {
        return alone;
    }
    Flipped::Ask(Dialog::Together {
        id: id.to_owned(),
        keep,
        on,
        title: model::tweak_title(tweak, language),
        others: others.iter().map(|other| other.id.clone()).collect(),
        names: model::quoted_titles(&others, language),
    })
}

impl Dialog {
    /// The switch whose flip this dialog holds back: its choice is in
    /// [`App::pending`] and no request carries it until the user agrees.
    fn held_switch(&self) -> Option<String> {
        match self {
            Self::Weakens { id, .. } | Self::Together { id, .. } => Some(id.clone()),
            Self::Tuning { action: TuningAction::Switch { device, .. }, .. } => {
                Some(tuning_switch(device))
            }
            Self::Process(_)
            | Self::Tuning { .. }
            | Self::AdvancedLevel
            | Self::RemoveCustom { .. }
            | Self::ClearHistory
            | Self::RemovePlan { .. } => None,
        }
    }

    /// The button the dialog opens with focus on, which Enter or Space then
    /// presses.
    ///
    /// Cancel for what deletes something the user can't get back and for a
    /// tweak that makes the PC less protected, so that a key pressed as the
    /// dialog appears keeps everything as it was (decisions 62 and 76). The
    /// others leave the toolkit's choice (the action button): showing a level
    /// or setting a device's values can be undone with no loss.
    ///
    /// Entries changed together follow the same line: on keeps the action
    /// button, off opens on Cancel.
    fn default_button(&self) -> ContentDialogButton {
        match self {
            Self::Process(_) | Self::RemoveCustom { .. }
            | Self::ClearHistory
            | Self::RemovePlan { .. }
            | Self::Weakens { .. }
            // Turning off is what stops protecting or keeping something.
            | Self::Together { on: false, .. } => ContentDialogButton::Close,
            Self::AdvancedLevel | Self::Tuning { .. } | Self::Together { on: true, .. } => {
                ContentDialogButton::None
            }
        }
    }
}

/// The request that keeps `keep` of the tweak `id` and changes nothing else.
fn keep_request(id: &str, keep: &Keep) -> Request {
    match keep {
        Keep::LeaveAlone => Request::SetTweak { id: id.to_owned(), enabled: false },
        Keep::Default => Request::SetTweak { id: id.to_owned(), enabled: true },
        Keep::Choice(_) => {
            Request::ChangeTweaks(vec![TweakChange { id: id.to_owned(), keep: keep.clone() }])
        }
    }
}

/// The one change that keeps `keep` of the tweak `id` and turns `others` on
/// or off.
fn together_request(id: &str, keep: Keep, on: bool, others: Vec<String>) -> Request {
    let with_it = if on { Keep::Default } else { Keep::LeaveAlone };
    let mut changes: Vec<TweakChange> =
        others.into_iter().map(|id| TweakChange { id, keep: with_it.clone() }).collect();
    changes.push(TweakChange { id: id.to_owned(), keep });
    Request::ChangeTweaks(changes)
}

/// The name under which a device's tuning switch waits for the service, in
/// [`App::pending`].
pub fn tuning_switch(device: &str) -> String {
    format!("{TUNING_SWITCH_PREFIX}{device}")
}

/// The device whose tuning switch is named `name`, the inverse of
/// [`tuning_switch`]; `None` for every other pending name.
fn tuning_switch_device(name: &str) -> Option<&str> {
    name.strip_prefix(TUNING_SWITCH_PREFIX)
}

const TUNING_SWITCH_PREFIX: &str = "tuning:";

/// Where a device's tuning switch stands: the user's choice while a request
/// for it is under way (`pending`), otherwise what the service reports.
fn tuning_switch_standing(pending: &HashMap<String, bool>, device: &TuningDevice) -> bool {
    model::standing(pending, &tuning_switch(&device.key), device.enabled)
}

/// The save of the values shown for `device`. Its switch goes where it stands,
/// not where the service last reported it: a flip the service has not
/// answered yet would be undone otherwise.
fn tuning_save(
    pending: &HashMap<String, bool>,
    device: &TuningDevice,
    draft: Option<&BTreeMap<String, i32>>,
) -> TuningAction {
    TuningAction::save(device, draft, tuning_switch_standing(pending, device))
}

/// Everything that can happen to the app.
#[derive(Clone)]
pub enum Message {
    ShowRealtime(bool),
    EditProcess(Option<syspilot_proto::process::ProcessId>),
    ProcessDraft(syspilot_proto::process::Settings),
    SubmitProcess(syspilot_proto::process_policy::Change),
    ProcessSent(Result<(), Failure>),
    RulesLoaded(Result<syspilot_proto::process_policy::Report, Failure>),
    /// Next process sample due.
    ProcessDue,
    /// One sample taken in the user's session.
    SampledProcesses(Result<Vec<syspilot_proto::process::ProcessRow>, Failure>),
    /// Group of matching processes to show.
    ProcessPage(usize),
    /// An order of the process list was picked, by index.
    SortProcesses(Option<usize>),
    /// A load finished, or the part of it that doesn't wait for the service's
    /// sensor worker: see [`Message::HardwareLoaded`].
    Loaded(Result<Box<Snapshot>, Failure>),
    /// The status, the system information and the sensors of a load that asked
    /// for them apart from the rest (decision 69) came in.
    HardwareLoaded(Result<Box<Hardware>, Failure>),
    /// The listener reported something, or broke.
    Signal(Result<Signal, Failure>),
    /// Time to try the service again.
    Retry,
    /// The pane selection changed.
    Navigate(Option<String>),
    /// Go to a page.
    Go(Page),
    /// Go to a page for the entry with this ID, which it then lists first.
    GoToEntry(Page, String),
    /// The text of the title bar's find box changed.
    Find(String),
    /// Ctrl+F.
    FocusFindBox,
    /// Windows switched between light and dark.
    Scheme(ColorScheme),
    /// The window was resized.
    Resized(WindowSize),
    /// Nothing of the window can be seen (`true`: it was minimised, or the
    /// session was locked or disconnected) or it can be seen again (`false`);
    /// see [`crate::unseen`].
    Unseen(bool),
    /// The tweak filter text changed.
    Filter(String),
    /// A tweak switch was flipped.
    Toggle(String, bool),
    /// A line of the list of a tweak's choices was picked, by its ID.
    Choose(String, Option<usize>),
    /// A custom action switch was flipped.
    ToggleCustom(String, bool),
    /// "Apply again" on an entry.
    Reapply(String),
    /// A request finished. The ID is the entry whose switch was waiting.
    Sent(Option<String>, Result<(), Failure>),
    /// A request for a device's tuning finished: the name of its switch, the
    /// draft the request was made from, and the outcome.
    TuningSent(String, BTreeMap<String, i32>, Result<(), Failure>),
    /// A plan's add or rename finished, with what the user typed for it.
    PlanSent(model::power::PlanDraft, Result<(), Failure>),
    /// A new custom action was sent and answered, with the form it was built
    /// from.
    CustomSent(CustomForm, Result<(), Failure>),
    /// The open dialog was answered.
    Answered(ContentDialogResult),
    /// The message banner was closed.
    DismissNotice,
    /// "Show advanced settings" was toggled.
    ShowAdvanced(bool),
    /// A theme was picked by index.
    PickTheme(Option<usize>),
    /// A language choice was picked by index.
    PickLanguage(Option<usize>),
    /// "Restart as administrator".
    Elevate,
    /// "Start the service", which installs it first if needed.
    StartService,
    /// Open a web page.
    OpenLink(String),
    /// Open the folder with the sensor logs.
    OpenLogs,
    /// A text field of the custom action form changed.
    FormText(Field, String),
    /// The per-thread readings of a device were unfolded or folded.
    Unfold(String, bool),
    /// The details of a tweak, by id, were opened or closed.
    ShowDetails(String, bool),
    /// A sensor, by key, was hidden from the Sensors page (`true`) or
    /// shown again.
    HideSensor(String, bool),
    /// A choice of the custom action form changed.
    FormChoice(Choice, Option<usize>),
    /// "Add" on the custom action form.
    AddCustom,
    /// Escape in a text box of the custom action form: what was typed is
    /// dropped, the kind of action stays.
    ClearCustomForm,
    /// "Remove" on a custom action.
    AskRemoveCustom(String),
    /// "Clear history".
    AskClearHistory,
    /// Sensor logging was switched.
    LoggingEnabled(bool),
    /// The logging interval was changed via slider or numeric box.
    LoggingInterval(Option<f64>),
    /// The timer that sends the logging interval once it settles woke up.
    LoggingIntervalTimer,
    /// An update mode was picked by index.
    PickUpdateMode(Option<usize>),
    /// "Check now" for a new version.
    CheckForUpdate,
    /// "Update now".
    InstallUpdate,
    /// The service answered "Update now": what the update companion is
    /// to be told, if there is one to hand over to, and the answer.
    UpdateStarted(Option<launch::Handover>, Result<(), Failure>),
    /// A tuning value was entered: device key, control key, the number.
    TuningValue(String, String, Option<f64>),
    /// The tuning switch of a device was flipped.
    TuningEnabled(String, bool),
    /// "Save" on a device: its entered values go to the service.
    SaveTuning(String),
    /// "Discard" on a device: its entered values are forgotten.
    DiscardTuning(String),
    /// "Use defaults" on a device: every value is entered as its default.
    DefaultTuning(String),
    /// "Remove" on the values kept for a device that is not there.
    RemoveTuning(String),
    /// "Apply again" on the Tuning page.
    ApplyTuning,
    /// Something on the Power page.
    Power(PowerInput),
    /// Something on the Time and language page.
    Region(RegionInput),
    /// Something in the Memory management section of the Performance page.
    MmAgent(MmAgentInput),
    /// The service answered a save of the maximum number of operation recorder
    /// files: what was in the box when it was sent, and the answer.
    MaxFilesSent(String, Result<(), Failure>),
    /// The lists of the Time and language page arrived, or didn't.
    RegionChoicesLoaded(Result<Box<RegionChoices>, Failure>),
}

/// What the listener wants from the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Data changed: load again.
    Reload,
    /// A new reading arrived: draw again.
    Redraw,
}

/// The listener, shared with the one background task that reads it.
type ListenerSlot = Arc<Mutex<Option<Box<dyn Listener>>>>;

/// The app's state.
pub struct App {
    backend: Arc<dyn Backend>,
    preferences_store: Option<Store>,
    arguments: Vec<String>,
    install_arguments: Vec<String>,
    companion_instance: Option<Instance>,
    listener: ListenerSlot,
    /// Whether the listener should ask for a redraw on every reading: the
    /// page shows them and the window can be seen. Set only by
    /// [`Self::sync_wants_readings`].
    wants_readings: Arc<AtomicBool>,
    /// Whether nothing of the window can be seen, as [`crate::unseen`] last
    /// said.
    unseen: bool,
    /// Whether the window is watched for going out of sight yet.
    unseen_lookup: unseen::Lookup,
    trends: Arc<Mutex<Trends>>,
    /// The callbacks of the buttons on pages that draw every second.
    presses: Presses,
    /// What the load under way still waits for, if one runs.
    progress: LoadProgress,
    reload_wanted: bool,
    listening: bool,
    retrying: bool,
    /// The requests switches wait on, and when a load releases them.
    settling: Settling,

    /// Whether there is data to show.
    pub link: Link,
    /// The data.
    pub snapshot: Snapshot,
    /// What the home page shows of [`Self::snapshot`] at the current level.
    /// Kept apart because that page draws with every reading and none of
    /// this changes with one; see [`Self::refresh_home`].
    pub home: HomeSummary,
    /// State colours for the current scheme.
    pub palette: Palette,
    /// The page shown.
    pub page: Page,
    /// The user's choices about the app.
    pub preferences: Preferences,
    /// Active display language, resolved from CLI override, preference or Windows.
    pub language: Language,
    /// Processes page state.
    pub processes: Processes,
    /// Text in the page filter box.
    pub filter: String,
    /// The text of the find box. While it holds something, what it finds in
    /// every page is shown in place of the page.
    pub find: String,
    /// The find box, which Ctrl+F focuses.
    pub find_box: ElementRef<TextBox>,
    /// Switch positions the user chose that the service has not confirmed.
    pub pending: HashMap<String, bool>,
    /// What the user last picked from a tweak's list of choices, by the
    /// tweak's ID. It counts only while [`Self::pending`] has the ID.
    picked: HashMap<String, Keep>,
    /// The question being asked, if any.
    pub dialog: Option<Dialog>,
    /// A message about the last thing that went wrong (or right).
    pub notice: Option<(Tone, String)>,
    /// The custom action being entered.
    pub form: CustomForm,
    /// Devices whose per-thread and per-core readings are unfolded.
    pub unfolded: HashSet<String>,
    /// Tweaks whose details are open at the Advanced level.
    pub details_open: HashSet<String>,
    /// The entry the user came to this page for, by ID. The page lists it
    /// first and marks it, at a level that would hide it too, until another
    /// page is opened or a filter is typed.
    pub sought_entry: Option<String>,
    /// Tuning values entered and not saved.
    pub tuning_drafts: TuningDrafts,
    /// Pending logging interval while a slider drag or numeric edit settles.
    pub logging_interval_draft: Option<u32>,
    /// When the draft last changed, while the timer that sends it runs.
    logging_interval_changed: Option<Instant>,
    /// GUID of the plan whose settings the Power page shows; `None` shows
    /// the active plan.
    pub power_plan: Option<String>,
    /// The plan being added or renamed on the Power page.
    pub power_form: model::power::PowerForm,
    /// The box a plan's new name is entered in, while one is renamed.
    pub rename_box: ElementRef<TextBox>,
    /// What the Time and language page offers to pick from, once loaded.
    pub region_choices: Option<model::region::LoadedChoices>,
    /// Whether the lists of the Time and language page are being asked for.
    region_choices_loading: bool,
    /// Draft for `MaxOperationAPIFiles` on the Performance page.
    pub mmagent_draft: MmAgentDraft,
    /// Whether the window is narrow enough for [`model::is_narrow`]. The
    /// window opens wide, and a resize is reported only once it happens.
    narrow: bool,
    /// The window's width as last reported, [`model::OPENING_WIDTH`] until
    /// then. Pages that share a row out by it (the Home page's tiles) can't
    /// ask the layout for it.
    window_width: f64,
}

/// Records an expander being opened or closed. An expander must be told
/// whether it is open on every render: one left to itself is closed again
/// by the toolkit as soon as it opens.
fn set_open(open_keys: &mut HashSet<String>, key: String, open: bool) {
    if open {
        open_keys.insert(key);
    } else {
        open_keys.remove(&key);
    }
}

/// How long the logging interval must stay still before it is sent, so that
/// a slider drag sends one request and not one per pixel.
const LOGGING_SETTLE: Duration = Duration::from_millis(250);

/// How much longer to wait for a logging interval last changed `since` ago,
/// or `None` once it has been still for [`LOGGING_SETTLE`].
fn settle_wait(since: Duration) -> Option<Duration> {
    LOGGING_SETTLE.checked_sub(since).filter(|wait| !wait.is_zero())
}

/// The background jobs that keep the app connected, by name: the recording
/// fake of the tests tells them apart by it.
#[derive(Debug, Clone, Copy)]
enum Work {
    ProcessSample,
    ProcessDelay,
    /// Loading the snapshot, or all of it but the hardware answers.
    Load,
    /// Loading the hardware answers, beside [`Work::Load`].
    Hardware,
    /// Waiting for the next change.
    Listen,
    /// Waiting to try the service again.
    Retry,
    /// A request the user's click made, on its way to the service.
    Send,
    /// Reading the lists the Time and language page offers.
    RegionChoices,
}

/// Where the app's background work runs: on the toolkit's thread pool in the
/// app, and on a recording fake in the tests, which have no toolkit to start
/// one.
trait Background {
    /// Starts `task` for `work`. Its message is delivered to the app.
    fn run(&self, work: Work, task: impl FnOnce() -> Message + Send + 'static);
}

impl Background for ComponentContext<'_, App> {
    fn run(&self, _work: Work, task: impl FnOnce() -> Message + Send + 'static) {
        _ = self.spawn_background(move |_| task());
    }
}

/// What a request for a load has the app start.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadStart {
    /// What to ask the service to look at again first; see
    /// [`Page::refresh_request`].
    refresh: Option<Request>,
    /// Subscribe as well, because no listener is open or on its way.
    ///
    /// The service lists its sensors by opening the hardware providers, which
    /// took 1.2 s where this was measured, and closes them as soon as nobody
    /// is subscribed. A subscription that waits for the load to end finds
    /// them closed and opens them a second time, so the first readings come
    /// another 1.2 s later. One made together with the load shares the single
    /// opening (decision 42).
    listen: bool,
    /// Ask for the status, the system information and the sensors on a
    /// connection of their own, beside the rest, because the app has none yet
    /// (decision 69). The service answers those three when its sensor worker
    /// has looked at the machine and nothing else waits for the worker, so
    /// what the pages show doesn't wait for them.
    hardware_apart: bool,
}

/// Whether arriving at `page` from `before` loads the data again: when the
/// page shows what changes outside SysPilot (see [`Page::loads_on_arrival`]),
/// and also whenever there is no data and nothing is on its way to get it
/// (`on_its_way`: a load running or a retry waiting).
fn arrival_loads(before: Page, page: Page, link: &Link, on_its_way: bool) -> bool {
    (page != before && page.loads_on_arrival()) || (*link != Link::Ready && !on_its_way)
}

/// Wakes the app with [`Message::LoggingIntervalTimer`] after `wait`.
fn wait_for_logging_interval(wait: Duration, context: &ComponentContext<App>) {
    _ = context.spawn_background(move |_| {
        std::thread::sleep(wait);
        Message::LoggingIntervalTimer
    });
}

/// Clamps and rounds a user-entered logging interval to 1..=3600 seconds.
fn clamp_logging_interval(entered: Option<f64>) -> Option<u32> {
    entered.filter(|value| value.is_finite()).map(|value| value.round().clamp(1.0, 3600.0) as u32)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Everything behind these locks is plain data that stays valid if a
    // holder panicked.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How the window looks and what size it has, apart from its icon: it opens at
/// 1180 by 800 below the title bar and can't be made smaller than
/// [`model::MIN_WINDOW_WIDTH`] by [`model::MIN_WINDOW_HEIGHT`]. The toolkit
/// applies the minimum once, with the DPI of the monitor the window opens on
/// (decision 44). The toolkit counts the native caption inside the client
/// size, so [`widgets::WINDOW_CAPTION_HEIGHT`] is added to the height to keep
/// the opening size of before (decision 59).
fn window_visuals(theme: Theme) -> WindowVisuals {
    WindowVisuals::new()
        .theme(match theme {
            Theme::System => WindowTheme::System,
            Theme::Light => WindowTheme::Light,
            Theme::Dark => WindowTheme::Dark,
        })
        .backdrop(SystemBackdrop::Mica)
        .client_size(1180.0, 800.0 + widgets::WINDOW_CAPTION_HEIGHT)
        .constraints(WindowConstraints {
            min_width: Some(model::MIN_WINDOW_WIDTH),
            min_height: Some(model::MIN_WINDOW_HEIGHT),
            ..WindowConstraints::default()
        })
}

/// Has the window going out of sight and coming back (minimised and restored,
/// the session locked and unlocked or disconnected and connected) queued as
/// [`Message::Unseen`], starting with the state it is in now. The toolkit
/// reports none of it. Without the window (or if it can't be watched) the app
/// stays as it was: it draws readings whether or not it is seen. The result
/// says which of these it was; see [`unseen::Lookup`] for when this is tried.
fn watch_unseen(sender: &LocalSender<Message>) -> unseen::Outcome {
    let Some(window) = unseen::main_window() else {
        return unseen::Outcome::NoWindow;
    };
    let notify = sender.clone();
    let on_change = move |unseen| _ = notify.send(Message::Unseen(unseen));
    match unseen::watch(window, on_change) {
        Some(minimised) => {
            if minimised {
                _ = sender.send(Message::Unseen(true));
            }
            unseen::Outcome::Watched
        }
        None => unseen::Outcome::Refused,
    }
}

/// Waits for the next thing worth telling the app. Readings are stored on
/// the way and reported only while a page shows them.
///
/// When the stream ends or can't be opened, the stored readings go: the
/// service numbers its sensor sets from 0 in every process, so after a
/// restart the first set has the generation the old one had, and
/// [`Trends::push`] would keep the old readings under whatever sensors the
/// new set puts at those IDs.
fn listen(
    backend: &dyn Backend,
    slot: &ListenerSlot,
    trends: &Mutex<Trends>,
    wants_readings: &AtomicBool,
) -> Result<Signal, Failure> {
    let mut slot = lock(slot);
    let listener = match &mut *slot {
        Some(listener) => listener,
        empty => match backend.listen() {
            Ok(listener) => empty.insert(listener),
            Err(failure) => {
                lock(trends).clear();
                return Err(failure);
            }
        },
    };
    loop {
        match listener.next_change() {
            Ok(Change::Data) => return Ok(Signal::Reload),
            Ok(Change::Sample { generation, samples }) => {
                lock(trends).push(generation, &samples);
                if wants_readings.load(Ordering::Relaxed) {
                    return Ok(Signal::Redraw);
                }
            }
            Err(failure) => {
                *slot = None;
                lock(trends).clear();
                return Err(failure);
            }
        }
    }
}

impl App {
    /// The level in effect.
    pub fn level(&self) -> ViewLevel {
        self.preferences.level
    }

    /// Whether rows lay out for a narrow window, with a wide control under
    /// its title instead of beside it.
    pub fn narrow(&self) -> bool {
        self.narrow
    }

    /// The width of the page's column of content; see
    /// [`model::page_content_width`].
    pub fn content_width(&self) -> f64 {
        model::page_content_width(self.window_width)
    }

    /// Whether the user may change things.
    pub fn can_change(&self) -> bool {
        self.link == Link::Ready && self.snapshot.elevated
    }

    /// Whether the button of `action` may send its request: the user may
    /// change things and the same action has no request out. The page
    /// disables the button by it, and the handler checks it again, as a
    /// second click can arrive before the page is drawn again.
    pub fn can_start(&self, action: &Action) -> bool {
        actions::can_start(self.can_change(), self.settling.is_out(&action.key()))
    }

    /// The callback of a button on a page that draws every second. The same
    /// one comes back for the same `press` on every draw, so the toolkit
    /// finds the button unchanged and leaves it alone; see [`Press`].
    pub fn press(&self, press: Press, context: &ViewContext<Self>) -> Callback<()> {
        self.presses.callback(press, |message| context.message(message))
    }

    /// The callback of a switch or an expander, the same one on every draw
    /// for the same `flip`, as [`Self::press`] does for buttons.
    pub fn flip(&self, flip: Flip, context: &ViewContext<Self>) -> Callback<bool> {
        self.presses.flip(flip, |flip| context.callback(move |on| flip.message(on)))
    }

    /// The callbacks of the slider and the number box of a tuning value, the
    /// same ones on every draw: a drag draws the page for every step, and
    /// the other values' controls stay as they were.
    pub fn tuned(
        &self,
        device: &str,
        control: &str,
        context: &ViewContext<Self>,
    ) -> (Callback<f64>, Callback<Option<f64>>) {
        self.presses.tuned(device, control, |device, control| {
            let (slider_device, slider_control) = (device.to_owned(), control.to_owned());
            let (box_device, box_control) = (device.to_owned(), control.to_owned());
            (
                context.callback(move |entered| {
                    Message::TuningValue(
                        slider_device.clone(),
                        slider_control.clone(),
                        Some(entered),
                    )
                }),
                context.callback(move |entered| {
                    Message::TuningValue(box_device.clone(), box_control.clone(), entered)
                }),
            )
        })
    }

    /// The callback of the list that adds a keyboard to the language with
    /// `tag`, the same one on every draw.
    pub fn add_keyboard(&self, tag: &str, context: &ViewContext<Self>) -> Callback<Option<usize>> {
        self.presses.add_keyboard(tag, |tag| {
            context.callback(move |index| {
                Message::Region(RegionInput::AddKeyboard(tag.clone(), index))
            })
        })
    }

    /// The callback of the list of the choices of the tweak `id`, the same one
    /// on every draw.
    pub fn choose_from(&self, id: &str, context: &ViewContext<Self>) -> Callback<Option<usize>> {
        self.presses
            .choose(id, |id| context.callback(move |line| Message::Choose(id.clone(), line)))
    }

    /// Where a tweak's switch should stand: the user's choice while a request
    /// is under way, otherwise what the service reports.
    pub fn switch_position(&self, id: &str) -> bool {
        // The states are searched only for a switch with nothing pending.
        self.pending.get(id).copied().unwrap_or_else(|| {
            self.snapshot.states.iter().any(|status| status.id == id && status.enabled)
        })
    }

    /// The line the list of `id`'s choices should stand at: the user's pick
    /// while a request is under way, otherwise what the service reports.
    pub fn choice_line(&self, id: &str) -> Option<usize> {
        let tweak = self.snapshot.catalog.get(id)?;
        let picked = self.pending.contains_key(id).then(|| self.picked.get(id)).flatten();
        match picked {
            Some(Keep::LeaveAlone) => Some(0),
            Some(Keep::Choice(key)) => model::choice_line(tweak, Some(key)),
            Some(Keep::Default) | None => {
                let status = self.snapshot.states.iter().find(|status| status.id == id);
                match status.filter(|status| status.enabled) {
                    // On, with a choice this version doesn't know: no line.
                    Some(status) => model::choice_line(tweak, Some(status.choice.as_deref()?)),
                    None => Some(0),
                }
            }
        }
    }

    /// Where the switch under `key` stands: the user's choice while a
    /// request for it is under way, otherwise `reported`.
    pub fn standing(&self, key: &str, reported: bool) -> bool {
        model::standing(&self.pending, key, reported)
    }

    /// Lends the recent readings to `draw`. They are not copied: a page that
    /// shows readings draws every second, and a copy of every series per
    /// draw is most of what it would cost. The listener waits for the lock
    /// meanwhile, so `draw` builds a view and does nothing slower, and must
    /// not call this again (the lock is not reentrant).
    ///
    /// Only readings of the sensor set the snapshot lists are lent; see
    /// [`Trends::of_set`].
    pub fn with_trends<R>(&self, draw: impl FnOnce(&Trends) -> R) -> R {
        draw(lock(&self.trends).of_set(self.snapshot.sensors.generation))
    }

    /// The logging interval shown in Settings: the active draft while
    /// dragging/typing, otherwise the saved value.
    pub fn logging_interval_shown(&self, saved: u32) -> u32 {
        self.logging_interval_draft.unwrap_or(saved)
    }

    /// Records that a load starts and what goes with it, or, when one is
    /// already running, that another is wanted when it ends.
    fn begin_load(&mut self) -> Option<LoadStart> {
        if self.progress.running() {
            self.reload_wanted = true;
            return None;
        }
        // Without the hardware answers the load asks for them apart; with
        // them, the worker is up (or its look is quick) and one connection
        // does for all.
        let hardware_apart = !self.snapshot.hardware_loaded();
        self.progress =
            if hardware_apart { LoadProgress::in_two_parts() } else { LoadProgress::whole() };
        self.settling.load_started();
        // A listener that is open, or on its way, is kept; one that ended
        // (the service went away, or the toolkit refused it) is replaced
        // here, so a reconnect has the same order as the first start.
        let listen = !std::mem::replace(&mut self.listening, true);
        Some(LoadStart { refresh: self.page.refresh_request(), listen, hardware_apart })
    }

    /// Whether the status, the system information and the sensors are still
    /// on their way, so that a page that shows them says it is loading and not
    /// that there is nothing.
    pub fn hardware_loading(&self) -> bool {
        !self.snapshot.hardware_loaded()
    }

    /// Whether the page shown has to wait for the hardware answers: it has
    /// nothing to show without them, and the `Loading` it shows instead says
    /// so (see [`Page::needs_hardware`]).
    fn page_is_waiting_for_hardware(&self) -> bool {
        self.hardware_loading() && self.page.needs_hardware()
    }

    fn load(&mut self, background: &impl Background) {
        let Some(start) = self.begin_load() else { return };
        // The listener goes first: the load's list of sensors is what has the
        // service open its providers, and the subscription has to be there
        // before it ends. See [`LoadStart::listen`].
        if start.listen {
            self.listen(background);
        }
        let backend = Arc::clone(&self.backend);
        // The hardware answers first: they are the requests that take long,
        // so they should reach the service before the rest of the load keeps
        // it busy.
        if start.hardware_apart {
            let backend = Arc::clone(&backend);
            background.run(Work::Hardware, move || {
                Message::HardwareLoaded(backend.load_hardware().map(Box::new))
            });
        }
        background.run(Work::Load, move || {
            if let Some(refresh) = &start.refresh {
                // The service looks again unless it did moments ago; what it
                // finds arrives as a status change. A refused refresh only
                // leaves the last look on the page.
                let _ = backend.send(refresh);
            }
            let snapshot =
                if start.hardware_apart { backend.load_without_hardware() } else { backend.load() };
            Message::Loaded(snapshot.map(Box::new))
        });
    }

    /// Goes to `page`, and loads again on arriving at one that shows what
    /// may have changed outside SysPilot, so that it is looked at anew.
    fn open(&mut self, page: Page, context: &ComponentContext<Self>) {
        let before = self.page;
        self.go(page);
        let on_its_way = self.progress.running() || self.retrying;
        if arrival_loads(before, self.page, &self.link, on_its_way) {
            self.load(context);
        }
        if self.page == Page::Region {
            self.load_region_choices(context);
        }
    }

    /// Has the page shown list the entry `id` first, with its details open:
    /// they say what the entry sets, and "Apply again" is there.
    fn seek_entry(&mut self, id: String) {
        self.details_open.insert(id.clone());
        self.sought_entry = Some(id);
    }

    fn listen(&mut self, background: &impl Background) {
        self.listening = true;
        let backend = Arc::clone(&self.backend);
        let slot = Arc::clone(&self.listener);
        let trends = Arc::clone(&self.trends);
        let wants_readings = Arc::clone(&self.wants_readings);
        background.run(Work::Listen, move || {
            Message::Signal(listen(&*backend, &slot, &trends, &wants_readings))
        });
    }

    /// Takes in what the listener reported. A change of data loads again (once
    /// the load that may be running ends); either way the listener goes on.
    fn signalled(&mut self, signal: Signal, background: &impl Background) {
        if signal == Signal::Reload {
            self.load(background);
        }
        self.listen(background);
    }

    /// Takes in that the listener ended: the service went away or broke the
    /// stream. The next load opens another.
    fn listener_ended(&mut self, failure: Failure, background: &impl Background) {
        self.listening = false;
        self.disconnected(failure, background);
    }

    /// The wait before trying the service again is over.
    fn retried(&mut self, background: &impl Background) {
        self.retrying = false;
        self.load(background);
    }

    fn retry_later(&mut self, background: &impl Background) {
        if !self.retrying {
            self.retrying = true;
            background.run(Work::Retry, || {
                std::thread::sleep(RETRY_DELAY);
                Message::Retry
            });
        }
    }

    fn disconnected(&mut self, failure: Failure, background: &impl Background) {
        self.link = match failure {
            Failure::NotRunning => Link::NotRunning,
            failure => Link::Failed(failure),
        };
        // The list belongs to the service that is gone, and the next one to
        // answer may list others: it is asked for again, apart from the rest.
        self.snapshot = std::mem::take(&mut self.snapshot).without_hardware();
        self.pending.clear();
        self.logging_interval_draft = None;
        self.dialog = None;
        self.retry_later(background);
    }

    /// Flips a switch or a check box of the Power or the Time and language
    /// page that waits on the service under `key`: its choice stands in
    /// `pending` until the answer, and `request` is sent. Nothing happens
    /// when the event only echoes where the switch stands, when the user may
    /// not change things, or when the service could not read the switch
    /// (`reported` is `None`), as there is then no value to flip from.
    fn flip_switch(
        &mut self,
        key: &str,
        reported: Option<bool>,
        on: bool,
        request: Request,
        background: &impl Background,
    ) {
        let Some(reported) = reported else { return };
        if self.standing(key, reported) == on || !self.can_change() {
            return;
        }
        self.pending.insert(key.to_owned(), on);
        self.send(Some(key.to_owned()), request, background);
    }

    /// Sends the request of a button, unless it can't start (see
    /// [`Self::can_start`]). The request is out until its answer.
    fn send_action(&mut self, action: &Action, request: Request, background: &impl Background) {
        if self.can_start(action) {
            self.send(Some(action.key()), request, background);
        }
    }

    fn send(&mut self, entry: Option<String>, request: Request, background: &impl Background) {
        if let Some(key) = &entry {
            self.settling.sent(key);
        }
        self.request(request, background, move |result| Message::Sent(entry, result));
    }

    /// Sends `request` on a background job and hands the service's answer to
    /// the message `answered` makes of it.
    fn request(
        &self,
        request: Request,
        background: &impl Background,
        answered: impl FnOnce(Result<(), Failure>) -> Message + Send + 'static,
    ) {
        let backend = Arc::clone(&self.backend);
        background.run(Work::Send, move || answered(backend.send(&request)));
    }

    /// Like [`Self::send`] for a request under a device's switch, with the
    /// draft it was made from. The copy travels with the answer, so that each
    /// answer forgets what its own request saved: with two requests under
    /// way, a shared slot would hand one answer the other's copy.
    fn send_with_draft(
        &mut self,
        entry: String,
        draft: BTreeMap<String, i32>,
        request: Request,
        background: &impl Background,
    ) {
        self.settling.sent(&entry);
        self.request(request, background, move |result| Message::TuningSent(entry, draft, result));
    }

    /// A request finished.
    fn request_done(
        &mut self,
        entry: Option<String>,
        result: Result<(), Failure>,
        background: &impl Background,
    ) {
        if let Err(failure) = &result {
            // A refused interval is not saved, so the box must not keep
            // showing it. Another request's refusal says nothing about it.
            self.logging_interval_draft =
                logging::draft_after_refusal(self.logging_interval_draft, entry.as_deref());
            self.fail(model::refusal::request_failure_text(failure, self.language));
        }
        if let Some(id) = entry {
            // Taken, the switch is released by a load that started after
            // this answer; refused, it goes back at once (see [`Settling`]).
            self.settling.answered(&id, result.is_ok(), &mut self.pending);
        }
        self.load(background);
    }

    /// The service took "Update now". Windows Installer is about to close
    /// the app, so it hands over to the update companion and closes first;
    /// the companion opens it again when the update is done. If the
    /// companion cannot start, the app stays until the installation closes
    /// it, as it did before there was one.
    fn update_started(
        &mut self,
        handover: Option<launch::Handover>,
        result: Result<(), Failure>,
        context: &ComponentContext<Self>,
    ) {
        // The answer ends the wait on every path, including the early
        // return below, so the button never stays disabled.
        self.settling.answered(&Action::Update.key(), result.is_ok(), &mut self.pending);
        if result.is_ok()
            && let Some(handover) = handover
        {
            match launch::start_update_companion(&handover) {
                Ok(()) => {
                    _ = context.close_window();
                    return;
                }
                // The update goes on; only the window that follows it is
                // missing, and the user should know why the app stays.
                Err(error) => self.fail(match self.language {
                    Language::English => format!(
                        "The update is installing, but its progress window didn't open: {error}. \
                         SysPilot closes when the installation starts."
                    ),
                    Language::PortugueseBrazil => format!(
                        "A atualização está sendo instalada, mas a janela de progresso não abriu: {error}. \
                         O SysPilot fechará quando a instalação começar."
                    ),
                    Language::Spanish => format!("La actualización se está instalando, pero su ventana de progreso no se abrió: {error}. SysPilot se cerrará cuando empiece la instalación."),
                    Language::French => format!("La mise à jour s'installe, mais sa fenêtre de progression ne s'est pas ouverte\u{a0}: {error}. SysPilot se ferme au début de l'installation."),
                }),
            }
        }
        self.request_done(None, result, context);
    }

    /// The text of the page's filter box changed. The box also reports the
    /// text it is drawn with, which is no change.
    fn set_filter(&mut self, text: String) {
        if text == self.filter {
            return;
        }
        self.processes.page = 0;
        self.filter = text;
        self.sought_entry = None;
    }

    /// Whether the results of the find box are shown in place of the page.
    fn finding(&self) -> bool {
        !self.find.trim().is_empty()
    }

    fn go(&mut self, page: Page) {
        // The power tweaks live on the Power page.
        let page = match page {
            Page::Tweaks(category) => Page::for_category(category),
            other => other,
        };
        if page.exists_at(self.level()) {
            self.page = page;
            self.filter.clear();
            self.find.clear();
            self.sought_entry = None;
            self.sync_wants_readings();
        }
    }

    /// An app that has loaded `snapshot` and may change things, for the tests
    /// of the pages, which draw a page without a window or a service. The
    /// backend is the demo's: the page tests never ask it for anything.
    #[cfg(test)]
    pub(crate) fn showing(mut snapshot: Snapshot) -> Self {
        let launch = Launch {
            backend: BackendHandle(Arc::new(crate::demo::DemoBackend::new(
                crate::demo::Scenario::Healthy,
            ))),
            preferences_store: None,
            page: Page::Home,
            level: None,
            theme: None,
            language: Some(Language::English),
            arguments: Vec::new(),
            install_arguments: Vec::new(),
            companion_instance: None,
        };
        let mut app = Self::opened(&launch);
        snapshot.elevated = true;
        app.snapshot = snapshot;
        app.link = Link::Ready;
        app
    }

    /// The app as a launch leaves it before anything is loaded or shown.
    fn opened(launch: &Launch) -> Self {
        let mut preferences =
            launch.preferences_store.as_ref().map(Store::load).unwrap_or_default();
        if let Some(level) = launch.level {
            preferences.level = level;
        }
        if let Some(theme) = launch.theme {
            preferences.theme = theme;
        }
        let language = launch.language.unwrap_or_else(|| preferences.language.resolve_for_system());
        Self {
            backend: Arc::clone(&launch.backend.0),
            preferences_store: launch.preferences_store.clone(),
            arguments: launch.arguments.clone(),
            install_arguments: launch.install_arguments.clone(),
            companion_instance: launch.companion_instance.clone(),
            listener: ListenerSlot::default(),
            wants_readings: Arc::new(AtomicBool::new(false)),
            unseen: false,
            unseen_lookup: unseen::Lookup::START,
            trends: Arc::default(),
            presses: Presses::default(),
            progress: LoadProgress::default(),
            reload_wanted: false,
            listening: false,
            retrying: false,
            settling: Settling::default(),
            link: Link::Connecting,
            snapshot: Snapshot::default(),
            home: HomeSummary::default(),
            palette: Palette::new(ColorScheme::Dark, high_contrast()),
            page: Page::Home,
            preferences,
            language,
            processes: Processes::default(),
            filter: String::new(),
            find: String::new(),
            find_box: ElementRef::default(),
            pending: HashMap::new(),
            picked: HashMap::new(),
            dialog: None,
            notice: None,
            form: CustomForm::default(),
            unfolded: HashSet::new(),
            details_open: HashSet::new(),
            sought_entry: None,
            tuning_drafts: TuningDrafts::new(),
            logging_interval_draft: None,
            logging_interval_changed: None,
            power_plan: None,
            power_form: model::power::PowerForm::default(),
            rename_box: ElementRef::new(),
            region_choices: None,
            region_choices_loading: false,
            mmagent_draft: MmAgentDraft::default(),
            narrow: false,
            window_width: model::OPENING_WIDTH,
        }
    }

    /// Takes in that nothing of the window can be seen, or that it can be
    /// again. On the return the message that leads here is also what draws
    /// the page again: the readings of the time away are in the trends
    /// already.
    fn set_unseen(&mut self, unseen: bool) {
        self.unseen = unseen;
        self.sync_wants_readings();
    }

    /// Tells the listener whether a reading should ask for a redraw. A
    /// message always draws the page again, so a window that can't be seen is
    /// kept from getting one: its readings go into the trends and wait there.
    fn sync_wants_readings(&self) {
        let wanted = model::redraw_on_reading(self.page.shows_readings(), self.unseen);
        self.wants_readings.store(wanted, Ordering::Relaxed);
    }

    /// A theme was picked in Settings. The selector echoes the current one
    /// when it is drawn, which is nothing to save.
    fn pick_theme(&mut self, index: Option<usize>) {
        if let Some(theme) = index.and_then(|index| Theme::ALL.get(index))
            && *theme != self.preferences.theme
        {
            self.preferences.theme = *theme;
            self.save_preferences();
        }
    }

    fn set_level(&mut self, level: ViewLevel) {
        self.preferences.level = level;
        self.refresh_home();
        if !self.page.exists_at(level) {
            self.go(Page::Home);
        }
        self.save_preferences();
    }

    /// Works out [`Self::home`] again. Called wherever the snapshot or the
    /// level changes, and nowhere else.
    fn refresh_home(&mut self) {
        self.home = HomeSummary::new(&self.snapshot, self.level(), self.language);
    }

    fn save_preferences(&mut self) {
        let Some(store) = &self.preferences_store else { return };
        if let Err(error) = store.save(&self.preferences) {
            let text = match self.language {
                Language::English => format!("Your choice couldn't be saved. {error}"),
                Language::PortugueseBrazil => {
                    format!("Não foi possível salvar sua escolha. {error}")
                }
                Language::Spanish => format!("No se pudo guardar tu elección. {error}"),
                Language::French => format!("Votre choix n'a pas pu être enregistré. {error}"),
            };
            self.notice = Some((Tone::Caution, text));
        }
    }

    fn fail(&mut self, error: impl std::fmt::Display) {
        self.notice = Some((Tone::Bad, error.to_string()));
    }

    /// Shows that something wasn't started or opened: `lead` in the app's
    /// language, then why, in the same language where SysPilot or Windows
    /// can word it.
    fn fail_launch(&mut self, error: &launch::LaunchError, lead: Text<&str>) {
        let why = model::launch_error_text(error, self.language);
        self.fail(format!("{} {why}", self.language.pick(lead)));
    }

    fn logging(&self) -> LoggingConfig {
        self.snapshot.profile.as_ref().map(|profile| profile.logging.clone()).unwrap_or_default()
    }

    /// Sends the logging interval the user settled on, if the service doesn't
    /// have it, and ends the wait that was for it.
    fn send_logging_interval(&mut self, context: &ComponentContext<Self>) {
        // The switch's request carries an interval too.
        let request_out = [pages::settings::LOGGING_INTERVAL, pages::settings::LOGGING_SWITCH]
            .iter()
            .any(|key| self.settling.is_out(key));
        let (saved, can_change) = (self.logging(), self.can_change());
        let settled = logging::settle_interval(
            &mut self.logging_interval_changed,
            self.logging_interval_draft,
            &saved,
            &self.pending,
            (request_out, can_change),
        );
        match settled {
            logging::Settled::Send(logging) => {
                // Under its own key, so that it counts as out until answered.
                let entry = Some(pages::settings::LOGGING_INTERVAL.to_owned());
                self.send(entry, Request::SetLogging(logging), context);
            }
            logging::Settled::Discard => self.logging_interval_draft = None,
            logging::Settled::Nothing => {}
        }
    }

    fn toggle_tweak(&mut self, id: String, on: bool, context: &ComponentContext<Self>) {
        // Setting a switch from code raises the same event as a click;
        // only a position that differs from ours is the user's doing.
        if self.switch_position(&id) == on || !self.can_change() {
            return;
        }
        self.pending.insert(id.clone(), on);
        match tweak_flip(&self.snapshot, &id, on, self.language) {
            Flipped::Ask(dialog) => self.dialog = Some(dialog),
            Flipped::Send(request) => self.send(Some(id), request, context),
        }
    }

    /// A line of the list of `id`'s choices was picked. Moving the list from
    /// code raises the same event, so only another line than the one it
    /// stands at is the user's doing.
    fn choose(&mut self, id: &str, line: Option<usize>, background: &impl Background) {
        let Some(keep) = self.snapshot.catalog.get(id).and_then(|t| model::keep_at(t, line)) else {
            return;
        };
        if self.choice_line(id) == line || !self.can_change() {
            return;
        }
        self.pending.insert(id.to_owned(), keep != Keep::LeaveAlone);
        self.picked.insert(id.to_owned(), keep.clone());
        match tweak_change(&self.snapshot, id, keep, self.language) {
            Flipped::Ask(dialog) => self.dialog = Some(dialog),
            Flipped::Send(request) => self.send(Some(id.to_owned()), request, background),
        }
    }

    fn toggle_custom(&mut self, id: String, on: bool, context: &ComponentContext<Self>) {
        if self.switch_position(&id) == on || !self.can_change() {
            return;
        }
        let custom = self.snapshot.custom_action(&id).cloned();
        if let Some(mut custom) = custom {
            custom.enabled = on;
            self.pending.insert(id.clone(), on);
            self.send(Some(id), Request::PutCustom(custom), context);
        }
    }

    fn answer(&mut self, result: ContentDialogResult, context: &ComponentContext<Self>) {
        let Some(dialog) = self.dialog.take() else { return };
        let agreed = result == ContentDialogResult::Primary;
        match dialog {
            Dialog::Process(change) => self.answer_process(change, agreed, context),
            Dialog::Weakens { id, keep, .. } if agreed => {
                let request = keep_request(&id, &keep);
                self.send(Some(id), request, context);
            }
            Dialog::Together { id, keep, on, others, .. } if agreed => {
                let request = together_request(&id, keep, on, others);
                self.send(Some(id), request, context);
            }
            // Declined: the switch goes back to what the service reports.
            Dialog::Weakens { id, .. } | Dialog::Together { id, .. } => {
                _ = self.pending.remove(&id);
            }
            Dialog::AdvancedLevel if agreed => {
                self.preferences.advanced_acknowledged = true;
                self.set_level(ViewLevel::Advanced);
            }
            Dialog::RemoveCustom { id, .. } if agreed => {
                self.send(None, Request::RemoveCustom { id }, context);
            }
            Dialog::ClearHistory if agreed => self.send(None, Request::ClearHistory, context),
            Dialog::Tuning { action, .. } if agreed => self.send_tuning(action, context),
            // Declined: a flipped switch goes back. What was entered stays.
            Dialog::Tuning { action: TuningAction::Switch { device, .. }, .. } => {
                _ = self.pending.remove(&tuning_switch(&device));
            }
            Dialog::Tuning { .. } => {}
            Dialog::RemovePlan { guid, .. } if agreed => {
                let request = Request::ChangePower(PowerChange::DeletePlan { plan: guid });
                self.send(None, request, context);
            }
            Dialog::AdvancedLevel
            | Dialog::RemoveCustom { .. }
            | Dialog::ClearHistory
            | Dialog::RemovePlan { .. } => {}
        }
    }

    /// The devices the service last reported.
    fn tuning_devices(&self) -> &[TuningDevice] {
        self.snapshot.status.as_ref().map_or(&[][..], |status| &status.tuning.devices)
    }

    /// The device with this key, as the service last reported it.
    fn tuning_device(&self, key: &str) -> Option<&TuningDevice> {
        self.tuning_devices().iter().find(|device| device.key == key)
    }

    /// Where a device's tuning switch should stand: the user's choice while
    /// a request is under way, otherwise what the service reports.
    pub fn tuning_switch_position(&self, device: &TuningDevice) -> bool {
        tuning_switch_standing(&self.pending, device)
    }

    /// The tuning settings of the profile, as the service last reported them.
    fn saved_tuning(&self) -> &[TuningSetting] {
        self.snapshot.profile.as_ref().map_or(&[][..], |profile| &profile.tuning)
    }

    /// Saves the shown values of a device.
    fn save_tuning(&mut self, key: &str, context: &ComponentContext<Self>) {
        let Some(device) = self.tuning_device(key) else { return };
        let action = tuning_save(&self.pending, device, self.tuning_drafts.get(key));
        self.start_tuning(action, context);
    }

    /// Does what the user asked of the tuning: sends it, after asking when
    /// that puts a clock or a voltage of the user's into effect on any
    /// device, not only the one the user clicked.
    fn start_tuning(&mut self, action: TuningAction, context: &ComponentContext<Self>) {
        if !self.can_change() {
            return;
        }
        let asked = model::tuning_question(&action, self.tuning_devices(), self.saved_tuning());
        match asked.map(|device| device.name.clone()) {
            Some(name) => self.dialog = Some(Dialog::Tuning { name, action }),
            None => self.send_tuning(action, context),
        }
    }

    /// Sends `action`, made into a request from the settings as they are now.
    fn send_tuning(&mut self, action: TuningAction, context: &ComponentContext<Self>) {
        let request = model::tuning_request(&action, self.tuning_devices(), self.saved_tuning());
        // A save and a flipped switch wait on the device's switch. A switch
        // sends no draft, so its answer forgets none.
        match action {
            TuningAction::Save { device, draft, .. } => {
                self.send_with_draft(tuning_switch(&device), draft, request, context);
            }
            TuningAction::Switch { device, .. } => {
                self.send_with_draft(tuning_switch(&device), BTreeMap::new(), request, context);
            }
            TuningAction::Remove { .. } => self.send(None, request, context),
            TuningAction::ApplyAgain => self.send_action(&Action::ApplyTuning, request, context),
        }
    }

    fn enter_tuning_value(&mut self, device: &str, control: &str, entered: Option<f64>) {
        let Some(found) = self.tuning_device(device) else { return };
        let Some(control) = found.controls.iter().find(|candidate| candidate.key == control) else {
            return;
        };
        let draft = self.tuning_drafts.get(device);
        let Some(change) = model::tuning_draft_after(control, draft, entered) else { return };
        let key = control.key.clone();
        let draft = self.tuning_drafts.entry(device.to_owned()).or_default();
        match change {
            Some(value) => _ = draft.insert(key, value),
            None => _ = draft.remove(&key),
        }
        if draft.is_empty() {
            self.tuning_drafts.remove(device);
        }
    }

    /// Enters the default of every control of a device, to be saved or
    /// discarded like any other entry.
    fn enter_tuning_defaults(&mut self, device: &str) {
        let Some(found) = self.tuning_device(device) else { return };
        let draft: BTreeMap<String, i32> = found
            .controls
            .iter()
            .filter(|control| control.wanted.is_some_and(|wanted| wanted != control.default))
            .map(|control| (control.key.clone(), control.default))
            .collect();
        if draft.is_empty() {
            self.tuning_drafts.remove(device);
        } else {
            self.tuning_drafts.insert(device.to_owned(), draft);
        }
    }

    fn add_custom(&mut self, context: &ComponentContext<Self>) {
        let states = &self.snapshot.states;
        match self.form.build(|id| states.iter().any(|status| status.id == id), self.language) {
            Ok(custom) => {
                let fresh = self.form.after_sending();
                let entered = std::mem::replace(&mut self.form, fresh);
                self.notice = None;
                self.send_custom(entered, custom, context);
            }
            Err(problem) => self.fail(problem),
        }
    }

    /// Sends a new custom action with the form it was built from, which a
    /// refusal gives back (see [`CustomForm::refused`]).
    fn send_custom(
        &mut self,
        entered: CustomForm,
        custom: CustomAction,
        background: &impl Background,
    ) {
        self.request(Request::PutCustom(custom), background, move |result| {
            Message::CustomSent(entered, result)
        });
    }

    /// The snapshot, or all of it but the hardware answers, came in.
    fn loaded(&mut self, result: Result<Box<Snapshot>, Failure>, background: &impl Background) {
        let failed_before = self.progress.failed();
        self.progress.snapshot_in(result.is_ok());
        match result {
            // The hardware answers of this load failed first: the service is
            // out of reach, and the link is down already.
            _ if failed_before => {}
            Ok(snapshot) => {
                // The hardware answers may have come in first (see
                // `Snapshot::over`).
                self.snapshot = (*snapshot).over(std::mem::take(&mut self.snapshot));
                self.refresh_home();
                self.link = Link::Ready;
                // Show the settings of a plan just added: it was made to be changed.
                if let Some(status) = &self.snapshot.status
                    && let Some(guid) = self.power_form.take_added(&status.power)
                {
                    self.power_plan = Some(guid);
                }
                let held = self.dialog.as_ref().and_then(Dialog::held_switch);
                self.settling.load_finished(&mut self.pending, held.as_deref());
                if self.logging_interval_draft == Some(self.logging().interval_secs)
                    || !self.can_change()
                {
                    self.logging_interval_draft = None;
                }
                self.sync_mmagent_draft();
            }
            Err(failure) => {
                self.reload_wanted = false;
                self.disconnected(failure, background);
            }
        }
        self.load_part_in(background);
    }

    /// The status, the system information and the sensors of a load that asked
    /// for them apart came in. They are kept only if the rest of the load
    /// hasn't failed: that load is over, and they would be put into a snapshot
    /// that was never answered.
    fn hardware_arrived(
        &mut self,
        result: Result<Box<Hardware>, Failure>,
        background: &impl Background,
    ) {
        let failed_before = self.progress.failed();
        self.progress.hardware_in(result.is_ok());
        match result {
            Ok(hardware) if !failed_before => {
                self.snapshot = std::mem::take(&mut self.snapshot).with_hardware(*hardware);
                self.refresh_home();
                // The number may have been waiting for the status.
                self.sync_mmagent_draft();
            }
            Ok(_) => {}
            // The first failure of the load is the one told; a second one is
            // the same service being out of reach.
            Err(failure) if !failed_before => {
                self.reload_wanted = false;
                self.disconnected(failure, background);
            }
            Err(_) => {}
        }
        self.load_part_in(background);
    }

    /// Does what the end of a load asks for, once the answers of all its
    /// parts are in: the listener, if it ended meanwhile, starts again, and a
    /// load that was wanted meanwhile starts. A retry that came while the
    /// answer of a part of a failed load was still out is such a load.
    fn load_part_in(&mut self, background: &impl Background) {
        if self.progress.running() {
            return;
        }
        // A load starts the listener with it, so it is missing here only
        // when it ended while the load ran.
        if self.progress.succeeded() && !self.listening {
            self.listen(background);
        }
        if std::mem::take(&mut self.reload_wanted) {
            self.load(background);
        }
    }
}

impl Component for App {
    type Input = Launch;
    type Message = Message;

    fn create(launch: &Launch, context: &ComponentContext<Self>) -> Self {
        let mut app = Self::opened(launch);
        app.go(Page::Home);
        app.go(launch.page);
        app.load(context);
        if app.page == Page::Region {
            app.load_region_choices(context);
        }
        app
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        // The window exists once a message arrives; the first draw runs
        // before it does, so it can't be watched from there.
        if self.unseen_lookup.should_try() {
            self.unseen_lookup = self.unseen_lookup.after(watch_unseen(&context.sender()));
        }
        match message {
            Message::Loaded(result) => self.loaded(result, context),
            Message::HardwareLoaded(result) => self.hardware_arrived(result, context),
            Message::Signal(Ok(signal)) => self.signalled(signal, context),
            Message::Signal(Err(failure)) => self.listener_ended(failure, context),
            Message::Retry => self.retried(context),
            Message::Navigate(tag) => {
                if let Some(page) = tag.as_deref().and_then(Page::from_tag) {
                    self.open(page, context);
                }
            }
            Message::Go(page) => self.open(page, context),
            Message::GoToEntry(page, id) => {
                self.open(page, context);
                self.seek_entry(id);
            }
            Message::Find(text) => self.find = text,
            Message::FocusFindBox => {
                // `false` only means that no box is shown.
                let _ = self.find_box.request_focus();
            }
            // A contrast theme comes and goes with a theme change, so it is
            // asked about again here.
            Message::Scheme(scheme) => {
                self.palette = Palette::new(scheme, high_contrast());
            }
            Message::Resized(size) => {
                self.narrow = model::is_narrow(size.width);
                self.window_width = size.width;
            }
            Message::Unseen(unseen) => self.set_unseen(unseen),
            Message::ShowRealtime(on) => {
                self.preferences.show_realtime = on;
                self.save_preferences();
            }
            Message::EditProcess(id) => self.edit_process(id),
            Message::ProcessDraft(settings) => self.processes.draft = settings,
            Message::SubmitProcess(change) => self.submit_process(change, context),
            Message::RulesLoaded(result) => self.process_rules_loaded(result),
            Message::ProcessSent(result) => self.process_sent(result),
            Message::ProcessDue => self.process_due(context),
            Message::SampledProcesses(result) => self.sampled_processes(result, context),
            Message::ProcessPage(page) => self.processes.page = page,
            Message::SortProcesses(line) => self.sort_processes(line),
            Message::Filter(text) => self.set_filter(text),
            Message::Toggle(id, on) => self.toggle_tweak(id, on, context),
            Message::Choose(id, line) => self.choose(&id, line, context),
            Message::ToggleCustom(id, on) => self.toggle_custom(id, on, context),
            Message::Reapply(id) => {
                self.send_action(&Action::Reapply(id.clone()), Request::Reapply { id }, context);
            }
            Message::Sent(entry, result) => self.request_done(entry, result, context),
            Message::PlanSent(draft, result) => self.plan_sent(draft, result, context),
            Message::MaxFilesSent(entered, result) => {
                self.max_files_sent(&entered, result, context);
            }
            Message::CustomSent(entered, result) => {
                if result.is_err() {
                    self.form.refused(entered);
                }
                self.request_done(None, result, context);
            }
            Message::TuningSent(entry, sent, result) => {
                // What the service now has is no longer a draft. What was
                // entered after the request went out still is.
                if let (Ok(()), Some(device)) = (&result, tuning_switch_device(&entry)) {
                    model::tuning_drafts_after_save(&mut self.tuning_drafts, device, &sent);
                }
                self.request_done(Some(entry), result, context);
            }
            Message::Answered(result) => self.answer(result, context),
            Message::DismissNotice => self.notice = None,
            Message::ShowAdvanced(show) => {
                let level = if show { ViewLevel::Advanced } else { ViewLevel::Simple };
                if level == self.level() {
                    // The checkbox echoing the current level.
                } else if level == ViewLevel::Advanced && !self.preferences.advanced_acknowledged {
                    self.dialog = Some(Dialog::AdvancedLevel);
                } else {
                    self.set_level(level);
                }
            }
            Message::PickTheme(index) => self.pick_theme(index),
            Message::PickLanguage(index) => {
                if let Some(choice) = index.and_then(|index| LanguageChoice::ALL.get(index))
                    && *choice != self.preferences.language
                {
                    self.preferences.language = *choice;
                    self.language = choice.resolve_for_system();
                    self.refresh_home();
                    self.save_preferences();
                }
            }
            Message::Elevate => match launch::relaunch_elevated(&self.arguments) {
                Ok(()) => _ = context.close_window(),
                Err(error) => self.fail_launch(
                    &error,
                    Text {
                        en: "SysPilot wasn't restarted.",
                        pt_br: "O SysPilot não foi reiniciado.",
                        es: "SysPilot no se reinició.",
                        fr: "SysPilot n'a pas redémarré.",
                    },
                ),
            },
            Message::StartService => {
                if let Err(error) = launch::run_service_command_elevated(&self.install_arguments) {
                    self.fail_launch(
                        &error,
                        Text {
                            en: "The service wasn't started.",
                            pt_br: "O serviço não foi iniciado.",
                            es: "El servicio no se inició.",
                            fr: "Le service n'a pas démarré.",
                        },
                    );
                }
            }
            Message::OpenLink(link) => {
                if let Err(error) = launch::open_web_link(&link) {
                    self.fail_launch(
                        &error,
                        Text {
                            en: "The page couldn't be opened.",
                            pt_br: "Não foi possível abrir a página.",
                            es: "No se pudo abrir la página.",
                            fr: "La page n'a pas pu être ouverte.",
                        },
                    );
                }
            }
            Message::OpenLogs => {
                let folder = self.snapshot.status.as_ref().map(|status| status.log_dir.clone());
                if let Err(error) = launch::open_folder(&folder.unwrap_or_default()) {
                    self.fail_launch(
                        &error,
                        Text {
                            en: "The folder couldn't be opened.",
                            pt_br: "Não foi possível abrir a pasta.",
                            es: "No se pudo abrir la carpeta.",
                            fr: "Le dossier n'a pas pu être ouvert.",
                        },
                    );
                }
            }
            Message::FormText(field, text) => self.form.set_text(field, text),
            Message::Unfold(device, open) => set_open(&mut self.unfolded, device, open),
            Message::ShowDetails(id, open) => set_open(&mut self.details_open, id, open),
            Message::HideSensor(key, hide) => {
                let hidden = &mut self.preferences.hidden_sensors;
                let changed = if hide { hidden.insert(key) } else { hidden.remove(&key) };
                if changed {
                    self.save_preferences();
                }
            }
            Message::FormChoice(choice, index) => {
                if let Some(index) = index {
                    self.form.set_choice(choice, index);
                }
            }
            Message::AddCustom => self.add_custom(context),
            Message::ClearCustomForm => self.form = self.form.after_sending(),
            Message::AskRemoveCustom(id) => {
                let title = self
                    .snapshot
                    .custom_action(&id)
                    .map_or_else(|| id.clone(), |custom| custom.title.clone());
                self.dialog = Some(Dialog::RemoveCustom { id, title });
            }
            Message::AskClearHistory => self.dialog = Some(Dialog::ClearHistory),
            Message::LoggingEnabled(enabled) => {
                let request = logging::switch_request(
                    &self.logging(),
                    &self.pending,
                    self.logging_interval_draft,
                    enabled,
                );
                if let Some(logging) = request.filter(|_| self.can_change()) {
                    self.pending.insert(pages::settings::LOGGING_SWITCH.to_owned(), enabled);
                    let entry = Some(pages::settings::LOGGING_SWITCH.to_owned());
                    self.send(entry, Request::SetLogging(logging), context);
                }
            }
            Message::LoggingInterval(seconds) => {
                let Some(seconds) = clamp_logging_interval(seconds) else {
                    return;
                };
                let shown = self.logging_interval_shown(self.logging().interval_secs);
                if seconds == shown || !self.can_change() {
                    return;
                }
                self.logging_interval_draft = Some(seconds);
                // One timer serves a whole drag: it is only started when none
                // is running, and checks on waking how long the value has
                // been still.
                if self.logging_interval_changed.replace(Instant::now()).is_none() {
                    wait_for_logging_interval(LOGGING_SETTLE, context);
                }
            }
            Message::LoggingIntervalTimer => {
                let Some(changed) = self.logging_interval_changed else { return };
                if let Some(wait) = settle_wait(changed.elapsed()) {
                    wait_for_logging_interval(wait, context);
                    return;
                }
                self.send_logging_interval(context);
            }
            Message::PickUpdateMode(index) => {
                let picked = index.and_then(|index| UpdateMode::ALL.get(index).copied());
                let current = self.snapshot.status.as_ref().map(|status| status.update.mode);
                // The selector echoes the current mode when it is drawn.
                if let Some(mode) = picked.filter(|mode| Some(*mode) != current)
                    && self.can_change()
                {
                    self.send(None, Request::SetUpdates(mode), context);
                }
            }
            Message::CheckForUpdate => {
                self.send_action(&Action::Update, Request::CheckForUpdate, context);
            }
            Message::InstallUpdate => {
                if !self.can_start(&Action::Update) {
                    return;
                }
                // Out until `update_started` gets the answer.
                self.settling.sent(&Action::Update.key());
                // What the companion needs, as the user saw it when asking:
                // the status changes once the service has the request.
                let handover = self.companion_instance.as_ref().zip(self.snapshot.status.as_ref());
                let theme = self.preferences.theme.for_companion();
                let language = LanguageChoice::from(self.language);
                let handover = handover.and_then(|(instance, status)| {
                    launch::Handover::for_update(instance, status, theme, language)
                });
                self.request(Request::InstallUpdate, context, move |result| {
                    Message::UpdateStarted(handover, result)
                });
            }
            Message::UpdateStarted(handover, result) => {
                self.update_started(handover, result, context);
            }
            Message::TuningValue(device, control, entered) => {
                self.enter_tuning_value(&device, &control, entered);
            }
            Message::TuningEnabled(key, on) => {
                // The switch echoes its position when it is drawn.
                let differs = self
                    .tuning_device(&key)
                    .is_some_and(|device| self.tuning_switch_position(device) != on);
                if differs && self.can_change() {
                    self.pending.insert(tuning_switch(&key), on);
                    self.start_tuning(TuningAction::Switch { device: key, enabled: on }, context);
                }
            }
            Message::SaveTuning(key) => self.save_tuning(&key, context),
            Message::DiscardTuning(key) => _ = self.tuning_drafts.remove(&key),
            Message::DefaultTuning(key) => self.enter_tuning_defaults(&key),
            Message::RemoveTuning(key) => {
                self.start_tuning(TuningAction::Remove { device: key }, context);
            }
            Message::ApplyTuning => {
                if self.can_start(&Action::ApplyTuning) {
                    self.start_tuning(TuningAction::ApplyAgain, context);
                }
            }
            Message::Power(input) => self.power_input(input, context),
            Message::Region(input) => self.region_input(input, context),
            Message::MmAgent(input) => self.mmagent_input(input, context),
            Message::RegionChoicesLoaded(result) => self.region_choices_loaded(result),
        }
        self.sync_processes(context);
    }

    fn view(&self, _launch: &Launch, context: &mut ViewContext<Self>) -> View {
        context.window_title(format!("SysPilot - {}", self.page.label(self.language)));
        let mut visuals = window_visuals(self.preferences.theme);
        if let Some(icon) = launch::window_icon() {
            visuals = visuals.icon(icon);
        }
        context.window_visuals(visuals);
        context.on_color_scheme(context.callback(Message::Scheme));
        context.on_window_size(context.callback(Message::Resized));
        // Renaming a plan starts in its name box, not on the Save button
        // that took the Rename button's place.
        let renaming = self.power_form.renaming.as_ref().map(|(guid, _)| guid.clone());
        let rename_box = self.rename_box.clone();
        context.use_effect("focus-rename-box", renaming.clone(), move || {
            if renaming.is_some() {
                // `false` only means the box is gone again; nothing to do.
                let _ = rename_box.request_focus();
            }
            None
        });
        // The process editor gives focus back to the button that opened it.
        let closed = self.processes.focus_returns_to();
        let edit_button = self.processes.closed_button.clone();
        context.use_effect("focus-edit-button", closed, move || {
            if closed.is_some() {
                // `false` only means the process has left the list.
                let _ = edit_button.request_focus();
            }
            None
        });

        let content = match &self.link {
            Link::Connecting => pages::offline::connecting(self.language),
            Link::NotRunning => pages::offline::not_running(self, context),
            Link::Failed(failure) => pages::offline::failed(self, failure),
            Link::Ready => self.page_with_banners(context),
        };

        let level = self.level();
        // A picked item reports no second click, and while the results are
        // shown a click on the page's own item must bring it back.
        let finding = self.finding();
        let menu = Page::ALL.into_iter().filter(|page| page.exists_at(level)).map(|page| {
            let item = NavigationViewItem::new()
                .tag(page.tag())
                .is_selected(page == self.page && !finding)
                .selects_on_invoked(true)
                .content(page.label(self.language))
                .icon(Icon::font(page.glyph()));
            KeyedView::new(page.tag(), item)
        });
        let find_box =
            matches!(self.link, Link::Ready).then(|| pages::find::find_box(self, context));
        let (in_title_bar, in_pane) =
            if self.narrow() { (None, find_box) } else { (find_box, None) };
        let navigation =
            NavigationView::new()
                .pane_display_mode(NavigationViewPaneDisplayMode::Auto)
                .is_back_button_visible(NavigationViewBackButtonVisible::Collapsed)
                .is_settings_visible(false)
                .always_show_header(false)
                .on_selected_tag_changed(context.callback(|tag: Option<Rc<str>>| {
                    Message::Navigate(tag.map(|tag| tag.to_string()))
                }))
                .grid_row(1)
                .keyed_menu_items(menu)
                .pane_custom_content(widgets::filled(
                    Border::new(),
                    // Some room between the box and the first page.
                    in_pane.map(|find_box: Border| {
                        find_box.margin(Thickness::new(0.0, 0.0, 0.0, widgets::GAP_SMALL)).into()
                    }),
                ))
                .content(content);

        let show_advanced = model::show_advanced(self.language);
        let title_bar = TitleBar::new()
            .title("SysPilot")
            .grid_row(0)
            .content(widgets::filled(Border::new(), in_title_bar.map(Into::into)))
            .right_header(
            CheckBox::new()
                .is_checked(level == ViewLevel::Advanced)
                .on_is_checked_changed(widgets::on_checked(context, Message::ShowAdvanced))
                .automation_name(show_advanced)
                .min_width(0.0)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness::new(0.0, 0.0, widgets::GAP_MEDIUM, 0.0))
                .content(show_advanced)
                .tooltip(self.language.pick(Text {
                    en: "Show more settings, technical details, fans, tuning, custom actions and history",
                    pt_br: "Mostrar mais configurações, detalhes técnicos, ventoinhas, ajuste fino, ações personalizadas e histórico",
                    es: "Mostrar más configuraciones, detalles técnicos, ventiladores, ajuste fino, acciones personalizadas e historial",
                    fr: "Afficher plus de paramètres, les détails techniques, les ventilateurs, le réglage fin, les actions personnalisées et l'historique",
                })),
        );

        // The toolkit's accelerators have no F, but a border hears every key
        // pressed inside it.
        let focus_find_box = context.message(Message::FocusFindBox);
        let window = Border::new()
            .on_preview_key_down(RoutedCallback::new(move |event: KeyEventInfo| {
                let pressed = keys::is_find(event.key, event.modifiers);
                if pressed {
                    focus_find_box.call(());
                }
                pressed
            }))
            .content(
                Grid::new()
                    .rows([GridLength::Auto, GridLength::Star(1.0)])
                    .children((title_bar, navigation)),
            );
        Grid::new().children((window,)).content_dialog(self.dialog_view(context))
    }
}

impl App {
    /// The current page under the banners that apply everywhere.
    fn page_with_banners(&self, context: &ViewContext<Self>) -> View {
        let mut banners: Vec<KeyedView> = Vec::new();
        if !self.snapshot.elevated {
            let restart = Button::new()
                // A mapper that captures nothing: the toolkit finds a callback made
                // by one unchanged from draw to draw, and so the button too.
                .on_click(context.callback(|()| Message::Elevate))
                .content(self.language.pick(Text {
                    en: "Restart as administrator",
                    pt_br: "Reiniciar como administrador",
                    es: "Reiniciar como administrador",
                    fr: "Redémarrer en tant qu'administrateur",
                }));
            banners.push(KeyedView::new(
                "read-only",
                widgets::banner(
                    Tone::Neutral,
                    self.palette,
                    self.language.pick(Text {
                        en: "You can look around, but changing settings needs administrator rights.",
                        pt_br: "Você pode explorar o aplicativo, mas alterar configurações exige direitos de administrador.",
                        es: "Puedes echar un vistazo, pero para cambiar la configuración necesitas derechos de administrador.",
                        fr: "Vous pouvez tout consulter, mais modifier les paramètres demande des droits d'administrateur.",
                    }),
                    Some(restart.into()),
                ),
            ));
        }
        let update = self
            .snapshot
            .status
            .as_ref()
            .and_then(|status| model::update_banner(&status.update, self.language));
        if let Some((text, offer)) = update {
            // Installing needs an administrator, like every other change.
            let install = (offer && self.can_change()).then(|| {
                Button::new()
                    .is_enabled(self.can_start(&Action::Update))
                    .style(ButtonStyle::Accent)
                    .on_click(context.callback(|()| Message::InstallUpdate))
                    .content(model::update_now(self.language))
                    .into()
            });
            banners.push(KeyedView::new(
                "update",
                widgets::banner(Tone::Neutral, self.palette, text, install),
            ));
        }
        let problems = self.snapshot.status.iter().flat_map(|status| &status.problems);
        for (index, problem) in problems.enumerate() {
            banners.push(KeyedView::new(
                format!("problem-{index}"),
                widgets::banner(
                    Tone::Caution,
                    self.palette,
                    model::status_problem_text(problem, self.language),
                    None,
                ),
            ));
        }
        if let Some((tone, text)) = &self.notice {
            let dismiss = Button::new()
                .style(ButtonStyle::Subtle)
                .on_click(context.callback(|()| Message::DismissNotice))
                .content(self.language.pick(Text {
                    en: "Dismiss",
                    pt_br: "Dispensar",
                    es: "Cerrar",
                    fr: "Ignorer",
                }));
            banners.push(KeyedView::new(
                "notice",
                widgets::banner(*tone, self.palette, text.clone(), Some(dismiss.into())),
            ));
        }

        let page = match self.page {
            _ if self.finding() => pages::find::view(self, context),
            _ if self.page_is_waiting_for_hardware() => {
                pages::offline::loading_hardware(self.language)
            }
            Page::Home => pages::home::view(self, context),
            Page::Processes => pages::processes::view(self, context),
            Page::Performance => pages::performance::view(self, context),
            Page::Tweaks(category) => pages::tweaks::view(self, category, context),
            Page::Power => pages::power::view(self, context),
            Page::Region => pages::region::view(self, context),
            Page::Sensors => pages::sensors::view(self, context),
            Page::Fans => pages::fans::view(self, context),
            Page::Tuning => pages::tuning::view(self, context),
            Page::System => {
                pages::system::view(self, context.callback(|()| Message::ShowAdvanced(true)))
            }
            Page::Custom => pages::custom::view(self, context),
            Page::History => pages::history::view(self, context),
            Page::Settings => pages::settings::view(self, context),
        };
        let has_banners = !banners.is_empty();
        let banners = StackPanel::new()
            .spacing(widgets::GAP_SMALL)
            .margin(if has_banners {
                Thickness::new(
                    widgets::PAGE_PADDING,
                    widgets::GAP_MEDIUM,
                    widgets::PAGE_PADDING,
                    0.0,
                )
            } else {
                Thickness::uniform(0.0)
            })
            .max_width(widgets::PAGE_MAX_WIDTH + 2.0 * widgets::PAGE_PADDING)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .keyed_children(banners);
        Grid::new()
            .rows([GridLength::Auto, GridLength::Star(1.0)])
            .children((
                banners,
                // Keyed by page, so each page starts scrolled to its top.
                Grid::new().grid_row(1).keyed_children([KeyedView::new(
                    if self.finding() { "find" } else { self.page.tag() },
                    page,
                )]),
            ))
            .into()
    }

    /// The one dialog of the app; what it asks depends on [`Dialog`].
    fn dialog_view(&self, context: &ViewContext<Self>) -> ContentDialog {
        let language = self.language;
        let (title, text, agree) = match &self.dialog {
            Some(Dialog::Process(change))=>pages::processes::question(change,language),
            Some(Dialog::Weakens { title, risk, .. }) => {
                let (question, text) = model::weakens_question(title, risk, language);
                (question, text, language.pick(Text {
                    en: "Turn on anyway",
                    pt_br: "Ativar mesmo assim",
                    es: "Activar de todos modos",
                    fr: "Activer quand même",
                }))
            }
            Some(Dialog::AdvancedLevel) => {
                let show_advanced = model::show_advanced(language);
                (
                    syspilot_text::format::question(language, show_advanced),
                    language
                        .pick(Text {
                            en: "The Advanced level adds settings that need more care: some trade security or stability for something else, and some can't be put back exactly. Each one says what it changes, what the risk is and where Microsoft documents it.\n\nIt also adds fans, tuning, custom actions and the history of what SysPilot did.",
                            pt_br: "O nível Avançado adiciona configurações que exigem mais cuidado: algumas trocam segurança ou estabilidade por outro benefício, e algumas não podem ser restauradas exatamente. Cada uma mostra o que altera, qual é o risco e onde a Microsoft a documenta.\n\nEle também adiciona ventoinhas, ajuste fino, ações personalizadas e o histórico do que o SysPilot fez.",
                            es: "El nivel Avanzado agrega configuraciones que requieren más cuidado: algunas sacrifican seguridad o estabilidad a cambio de otra cosa, y algunas no se pueden restaurar con exactitud. Cada una indica qué cambia, cuál es el riesgo y dónde lo documenta Microsoft.\n\nTambién agrega ventiladores, ajuste fino, acciones personalizadas y el historial de lo que hizo SysPilot.",
                            fr: "Le niveau Avancé ajoute des paramètres qui demandent plus de prudence\u{a0}: certains échangent de la sécurité ou de la stabilité contre autre chose, et certains ne peuvent pas être rétablis exactement. Chacun indique ce qu'il change, quel est le risque et où Microsoft le documente.\n\nIl ajoute aussi les ventilateurs, le réglage fin, les actions personnalisées et l'historique de ce que SysPilot a fait.",
                        })
                        .to_owned(),
                    show_advanced,
                )
            }
            Some(Dialog::RemoveCustom { title, .. }) => (
                match language {
                    Language::English => format!("Remove \"{title}\"?"),
                    Language::PortugueseBrazil => format!("Remover \"{title}\"?"),
                    Language::Spanish => format!("¿Quitar \"{title}\"?"),
                    Language::French => format!("Supprimer «\u{a0}{title}\u{a0}»\u{a0}?"),
                },
                language
                    .pick(Text {
                        en: "SysPilot stops keeping it in place and puts back what was there before, where that's possible.",
                        pt_br: "O SysPilot para de mantê-la e restaura o valor anterior sempre que possível.",
                        es: "SysPilot deja de mantenerla y restaura lo que había antes, cuando es posible.",
                        fr: "SysPilot cesse de la maintenir et rétablit ce qu'il y avait avant, quand c'est possible.",
                    })
                    .to_owned(),
                model::remove(language),
            ),
            Some(Dialog::ClearHistory) => (
                language.pick(Text {
                    en: "Clear the history?",
                    pt_br: "Limpar o histórico?",
                    es: "¿Borrar el historial?",
                    fr: "Effacer l'historique\u{a0}?",
                }).to_owned(),
                language
                    .pick(Text {
                        en: "The record of what SysPilot applied, restored and turned off is cleared. Your settings stay as they are.",
                        pt_br: "O registro do que o SysPilot aplicou, restaurou e desativou será apagado. Suas configurações permanecem como estão.",
                        es: "Se borra el registro de lo que SysPilot aplicó, restauró y desactivó. Tu configuración se queda como está.",
                        fr: "L'historique de ce que SysPilot a appliqué, rétabli et désactivé est effacé. Vos paramètres restent tels quels.",
                    })
                    .to_owned(),
                language.pick(Text {
                    en: "Clear",
                    pt_br: "Limpar",
                    es: "Borrar",
                    fr: "Effacer",
                }),
            ),
            Some(Dialog::Tuning { name, .. }) => (
                match language {
                    Language::English => format!("Set your own clocks and voltages on {name}?"),
                    Language::PortugueseBrazil => {
                        format!("Definir suas próprias frequências e tensões em {name}?")
                    }
                    Language::Spanish => format!("¿Establecer tus propias frecuencias y voltajes en {name}?"),
                    Language::French => format!("Définir vos propres fréquences et tensions sur {name}\u{a0}?"),
                },
                language
                    .pick(Text {
                        en: "Values the device can't hold make it unstable: the picture can freeze or go black, and Windows can stop. A voltage that is too high makes it hotter and can shorten its life.\n\nIf Windows stops, SysPilot doesn't set these values again by itself after the restart. Turning tuning off puts the driver's defaults back.",
                        pt_br: "Valores que o dispositivo não suporta causam instabilidade: a imagem pode congelar ou apagar e o Windows pode parar. Uma tensão muito alta aumenta o calor e pode reduzir a vida útil.\n\nSe o Windows parar, o SysPilot não aplica esses valores novamente sozinho após reiniciar. Desativar o ajuste fino restaura os padrões do driver.",
                        es: "Los valores que el dispositivo no soporta lo vuelven inestable: la imagen puede congelarse o quedarse en negro, y Windows puede detenerse. Un voltaje demasiado alto lo calienta más y puede acortar su vida útil.\n\nSi Windows se detiene, SysPilot no vuelve a aplicar estos valores por sí solo después del reinicio. Desactivar el ajuste fino restaura los valores predeterminados del controlador.",
                        fr: "Des valeurs que l'appareil ne supporte pas le rendent instable\u{a0}: l'image peut se figer ou devenir noire, et Windows peut s'arrêter. Une tension trop élevée le fait chauffer davantage et peut réduire sa durée de vie.\n\nSi Windows s'arrête, SysPilot ne réapplique pas ces valeurs de lui-même après le redémarrage. Désactiver le réglage fin rétablit les valeurs par défaut du pilote.",
                    })
                    .to_owned(),
                language.pick(Text {
                    en: "Set these values",
                    pt_br: "Definir estes valores",
                    es: "Aplicar estos valores",
                    fr: "Appliquer ces valeurs",
                }),
            ),
            Some(Dialog::RemovePlan { name, .. }) => (
                match language {
                    Language::English => format!("Remove the plan \"{name}\"?"),
                    Language::PortugueseBrazil => format!("Remover o plano \"{name}\"?"),
                    Language::Spanish => format!("¿Quitar el plan \"{name}\"?"),
                    Language::French => format!("Supprimer le mode «\u{a0}{name}\u{a0}»\u{a0}?"),
                },
                language
                    .pick(Text {
                        en: "Windows deletes the plan and its settings. This can't be undone.",
                        pt_br: "O Windows exclui o plano e suas configurações. Isso não pode ser desfeito.",
                        es: "Windows elimina el plan y su configuración. Esto no se puede deshacer.",
                        fr: "Windows supprime le mode et ses paramètres. Cette action est irréversible.",
                    })
                    .to_owned(),
                model::remove(language),
            ),
            Some(Dialog::Together { on: false, keep: Keep::Choice(_), title, names, .. }) => {
                model::choice_turns_off_question(title, names, language)
            }
            Some(Dialog::Together { on, title, others, names, .. }) => {
                model::together_question(*on, title, names, others.len() + 1, language)
            }
            None => (String::new(), String::new(), ""),
        };
        ContentDialog::new()
            .title(title)
            .primary_button_text(agree)
            .close_button_text(model::cancel(language))
            .default_button(
                self.dialog.as_ref().map_or(ContentDialogButton::None, Dialog::default_button),
            )
            .is_open(self.dialog.is_some())
            .on_closed(context.callback(Message::Answered))
            .content(widgets::body(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_asks_for_1180_by_831_and_has_a_least_size_of_500_by_400_and_no_largest() {
        // Written out: changing a number changes the window at every start.
        // 831 is the 800 DIPs of page and title bar plus the native caption
        // of 31 that the toolkit counts inside the client size.
        let expected = WindowVisuals::new()
            .theme(WindowTheme::Dark)
            .backdrop(SystemBackdrop::Mica)
            .client_size(1180.0, 831.0)
            .constraints(WindowConstraints {
                min_width: Some(500.0),
                min_height: Some(400.0),
                max_width: None,
                max_height: None,
            });
        let received = window_visuals(Theme::Dark);
        assert_eq!(
            received, expected,
            "(window visuals): expected 1180 x 831 DIPs (800 and the caption), a least of 500 x 400 and no largest | received: {received:?}"
        );
    }

    #[test]
    fn every_page_is_found_by_its_tag() {
        for page in Page::ALL {
            assert_eq!(Page::from_tag(page.tag()), Some(page), "{page:?}");
        }
        assert_eq!(Page::from_tag("nowhere"), None);
    }

    #[test]
    fn a_tuning_switch_is_named_after_its_device() {
        // The answer of the service is matched back to the device by name.
        let name = tuning_switch("gpu.amd-699f.bus-3");
        assert_eq!(tuning_switch_device(&name), Some("gpu.amd-699f.bus-3"));
        assert_ne!(name, tuning_switch("gpu.amd-699f.bus-4"));
        assert_eq!(tuning_switch_device("tweak.game-mode"), None, "a tweak is not a device");
    }

    #[test]
    fn a_save_takes_the_switch_where_the_user_put_it_not_where_the_service_reported_it() {
        // The service still reports the device off; the user flipped it on
        // and the request has not been answered.
        let device = TuningDevice {
            key: "gpu.amd-699f.bus-3".into(),
            enabled: false,
            ..TuningDevice::default()
        };
        let flipped = HashMap::from([(tuning_switch(&device.key), true)]);
        let save = |enabled| TuningAction::Save {
            device: device.key.clone(),
            enabled,
            values: BTreeMap::new(),
            draft: BTreeMap::new(),
        };
        let received = tuning_save(&flipped, &device, None);
        assert_eq!(
            received,
            save(true),
            "(save): expected the switch on while its flip is pending | received: {received:?}"
        );
        // Another device's flip says nothing about this one.
        let elsewhere = HashMap::from([(tuning_switch("gpu.amd-699f.bus-4"), true)]);
        assert_eq!(tuning_save(&elsewhere, &device, None), save(false));
        assert_eq!(tuning_save(&HashMap::new(), &device, None), save(false));
    }

    /// The demo's catalog with `dependent` made to require `required`, and
    /// the two switched as `on` lists them.
    fn snapshot_with_requirement(dependent: &str, required: &str, on: &[&str]) -> Snapshot {
        let mut snapshot = tests::demo_snapshot();
        let catalog = Arc::make_mut(&mut snapshot.catalog);
        let tweak = catalog.tweaks.iter_mut().find(|tweak| tweak.id == dependent);
        tweak.expect("the demo catalog has the entry").requires = vec![required.to_owned()];
        for status in &mut snapshot.states {
            if [dependent, required].contains(&status.id.as_str()) {
                status.enabled = on.contains(&status.id.as_str());
            }
        }
        snapshot
    }

    const DEPENDENT: &str = "other.widgets";
    const REQUIRED: &str = "other.transparency";

    #[test]
    fn turning_on_a_tweak_whose_requirement_is_off_asks_to_turn_on_both() {
        let snapshot = snapshot_with_requirement(DEPENDENT, REQUIRED, &[]);
        let Flipped::Ask(dialog) = tweak_flip(&snapshot, DEPENDENT, true, Language::English) else {
            panic!("(dependent on, requirement off): expected a question");
        };
        assert_eq!(
            dialog,
            Dialog::Together {
                id: DEPENDENT.into(),
                keep: Keep::Default,
                on: true,
                title: "Turn off Widgets".into(),
                others: vec![REQUIRED.into()],
                names: "\"Transparency effects\"".into(),
            }
        );
        assert_eq!(dialog.held_switch().as_deref(), Some(DEPENDENT));
        assert_eq!(dialog.default_button(), ContentDialogButton::None, "(on): the action button");
        let Dialog::Together { id, keep, on, others, .. } = dialog else { unreachable!() };
        let turn_on = |id: &str| TweakChange { id: id.into(), keep: Keep::Default };
        assert_eq!(
            together_request(&id, keep, on, others),
            Request::ChangeTweaks(vec![turn_on(REQUIRED), turn_on(DEPENDENT)]),
            "(agreed): expected one change of both"
        );
    }

    #[test]
    fn turning_off_a_tweak_another_needs_asks_to_turn_off_both_and_opens_on_cancel() {
        let snapshot = snapshot_with_requirement(DEPENDENT, REQUIRED, &[DEPENDENT, REQUIRED]);
        let Flipped::Ask(dialog) = tweak_flip(&snapshot, REQUIRED, false, Language::English) else {
            panic!("(requirement off, dependent on): expected a question");
        };
        assert_eq!(
            dialog,
            Dialog::Together {
                id: REQUIRED.into(),
                keep: Keep::LeaveAlone,
                on: false,
                title: "Transparency effects".into(),
                others: vec![DEPENDENT.into()],
                names: "\"Turn off Widgets\"".into(),
            }
        );
        assert_eq!(dialog.default_button(), ContentDialogButton::Close);
    }

    #[test]
    fn a_tweak_with_nothing_else_to_change_is_sent_alone() {
        let alone = |id: &str, enabled| Flipped::Send(Request::SetTweak { id: id.into(), enabled });
        let both_on = snapshot_with_requirement(DEPENDENT, REQUIRED, &[DEPENDENT, REQUIRED]);
        let only_required = snapshot_with_requirement(DEPENDENT, REQUIRED, &[REQUIRED]);
        let cases = [
            ("the dependent off, nothing needs it", &both_on, DEPENDENT, false),
            ("the dependent on, its requirement on", &only_required, DEPENDENT, true),
            ("the requirement off, its dependent off", &only_required, REQUIRED, false),
            ("an ID the catalog lacks", &both_on, "other.none", true),
        ];
        for (name, snapshot, id, on) in cases {
            assert_eq!(tweak_flip(snapshot, id, on, Language::English), alone(id, on), "({name})");
        }
    }

    fn picked(key: &str) -> Keep {
        Keep::Choice(key.into())
    }

    #[test]
    fn a_picked_choice_is_sent_by_its_key_and_leaving_alone_turns_the_tweak_off() {
        let snapshot = snapshot_with_requirement(DEPENDENT, REQUIRED, &[]);
        let change = |keep| tweak_change(&snapshot, REQUIRED, keep, Language::English);
        for key in ["on", "off"] {
            let sent = vec![TweakChange { id: REQUIRED.into(), keep: picked(key) }];
            assert_eq!(change(picked(key)), Flipped::Send(Request::ChangeTweaks(sent)), "({key})");
        }
        assert_eq!(
            change(Keep::LeaveAlone),
            Flipped::Send(Request::SetTweak { id: REQUIRED.into(), enabled: false })
        );
    }

    /// Off is the default of the transparency entry, so what needs it needs
    /// that choice.
    #[test]
    fn another_choice_of_a_required_tweak_asks_to_turn_off_what_needs_it() {
        let snapshot = snapshot_with_requirement(DEPENDENT, REQUIRED, &[DEPENDENT, REQUIRED]);
        let default = tweak_change(&snapshot, REQUIRED, picked("off"), Language::English);
        assert!(matches!(default, Flipped::Send(_)), "(its default) | received: {default:?}");

        let flipped = tweak_change(&snapshot, REQUIRED, picked("on"), Language::English);
        let Flipped::Ask(dialog) = flipped else {
            panic!("(another choice, dependent on): expected a question | received: {flipped:?}");
        };
        assert_eq!(dialog.default_button(), ContentDialogButton::Close);
        let Dialog::Together { id, keep, on, others, .. } = dialog else {
            panic!("(another choice): expected the question about both | received: {dialog:?}");
        };
        assert_eq!(
            together_request(&id, keep, on, others),
            Request::ChangeTweaks(vec![
                TweakChange { id: DEPENDENT.into(), keep: Keep::LeaveAlone },
                TweakChange { id: REQUIRED.into(), keep: picked("on") },
            ])
        );
    }

    #[test]
    fn a_choice_with_a_risk_asks_with_its_own_risk_and_the_others_do_not() {
        let mut snapshot = tests::demo_snapshot();
        let catalog = Arc::make_mut(&mut snapshot.catalog);
        let tweak = catalog.tweaks.iter_mut().find(|tweak| tweak.id == REQUIRED).unwrap();
        tweak.choices[0].risk = Some("Less safe.".into());
        let key = tweak.choices[0].key.clone();
        let flipped = tweak_change(&snapshot, REQUIRED, picked(&key), Language::English);
        assert_eq!(
            flipped,
            Flipped::Ask(Dialog::Weakens {
                id: REQUIRED.into(),
                keep: picked(&key),
                title: "Transparency effects: On".into(),
                risk: "Less safe.".into(),
            })
        );
        for keep in [picked("off"), Keep::LeaveAlone] {
            let flipped = tweak_change(&snapshot, REQUIRED, keep.clone(), Language::English);
            assert!(matches!(flipped, Flipped::Send(_)), "({keep:?}) | received: {flipped:?}");
        }
    }

    #[test]
    fn turning_on_a_weakening_tweak_still_asks_about_the_risk() {
        let snapshot = tests::demo_snapshot();
        let weakening = snapshot.catalog.tweaks.iter().find(|tweak| tweak.weakens()).unwrap();
        let flipped = tweak_flip(&snapshot, &weakening.id, true, Language::English);
        assert!(
            matches!(&flipped, Flipped::Ask(Dialog::Weakens { id, .. }) if *id == weakening.id),
            "({}): expected the risk question | received: {flipped:?}",
            weakening.id
        );
        assert_eq!(
            tweak_flip(&snapshot, &weakening.id, false, Language::English),
            Flipped::Send(Request::SetTweak { id: weakening.id.clone(), enabled: false })
        );
    }

    #[test]
    fn a_dialog_holds_the_flip_it_asks_about_and_no_other() {
        let weakens = Dialog::Weakens {
            id: "security.mitigations".into(),
            keep: Keep::Default,
            title: "Turn off mitigations".into(),
            risk: "x".into(),
        };
        let received = weakens.held_switch();
        assert_eq!(
            received.as_deref(),
            Some("security.mitigations"),
            "(weakening tweak): expected its id | received: {received:?}"
        );
        let tuning = Dialog::Tuning {
            name: "Example GPU".into(),
            action: TuningAction::Switch { device: "gpu.0".into(), enabled: true },
        };
        let received = tuning.held_switch();
        assert_eq!(
            received,
            Some(tuning_switch("gpu.0")),
            "(tuning switch): expected the device's switch name | received: {received:?}"
        );
        for dialog in [
            Dialog::AdvancedLevel,
            Dialog::ClearHistory,
            Dialog::RemoveCustom { id: "custom.a".into(), title: "A".into() },
            Dialog::RemovePlan { guid: "g".into(), name: "n".into() },
            Dialog::Tuning { name: "Example GPU".into(), action: TuningAction::ApplyAgain },
        ] {
            let received = dialog.held_switch();
            assert_eq!(
                received, None,
                "({dialog:?}): expected no switch held | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_dialog_that_deletes_or_weakens_opens_on_cancel_and_the_others_keep_the_toolkits_choice() {
        let guarded = [
            Dialog::ClearHistory,
            Dialog::RemoveCustom { id: "custom.a".into(), title: "A".into() },
            Dialog::RemovePlan { guid: "g".into(), name: "n".into() },
            Dialog::Weakens {
                id: "a".into(),
                keep: Keep::Default,
                title: "A".into(),
                risk: "x".into(),
            },
        ];
        for dialog in guarded {
            let received = dialog.default_button();
            assert_eq!(
                received,
                ContentDialogButton::Close,
                "({dialog:?}): expected the Cancel button as the default | received: {received:?}"
            );
        }
        let reversible = [
            Dialog::AdvancedLevel,
            Dialog::Tuning { name: "Example GPU".into(), action: TuningAction::ApplyAgain },
        ];
        for dialog in reversible {
            let received = dialog.default_button();
            assert_eq!(
                received,
                ContentDialogButton::None,
                "({dialog:?}): expected no default button | received: {received:?}"
            );
        }
    }

    #[test]
    fn only_the_tuning_and_performance_pages_have_the_service_look_again() {
        let refreshing: Vec<(Page, Request)> = Page::ALL
            .iter()
            .filter_map(|page| page.refresh_request().map(|request| (*page, request)))
            .collect();
        assert_eq!(
            refreshing,
            [(Page::Performance, Request::RefreshMmAgent), (Page::Tuning, Request::RefreshTuning)],
            "(pages that refresh): expected Performance with memory management and Tuning with the devices | received: {refreshing:?}"
        );
    }

    #[test]
    fn pages_showing_what_changes_outside_syspilot_load_again_on_arrival() {
        let loading: Vec<Page> =
            Page::ALL.iter().copied().filter(|page| page.loads_on_arrival()).collect();
        assert_eq!(
            loading,
            [Page::Performance, Page::Power, Page::Region, Page::Tuning],
            "(pages that load on arrival): expected Performance, Power, Time and language, and Tuning | received: {loading:?}"
        );
    }

    #[test]
    fn a_load_of_the_performance_page_asks_for_the_memory_management_settings_first() {
        // Tuning is left out: it's a page of the Advanced level, which an app
        // opened at the default level doesn't go to.
        for (page, expected) in
            [(Page::Performance, vec![Request::RefreshMmAgent]), (Page::Power, Vec::new())]
        {
            let service = RecordingService::answering(Ok(()), demo_snapshot());
            let mut app = app_on(&service, page);
            assert_eq!(
                app.page, page,
                "(app opened): expected it on {page:?} | received: {:?}",
                app.page
            );
            let background = RecordingBackground::default();
            app.load(&background);
            finish_loads(&mut app, &background);
            let received = service.received();
            assert_eq!(
                received, expected,
                "({page:?} loaded): expected {expected:?} sent | received: {received:?}"
            );
        }
    }

    #[test]
    fn the_power_category_is_shown_on_the_power_page() {
        assert_eq!(Page::for_category(Category::Performance), Page::Performance);
        assert_eq!(Page::for_category(Category::Power), Page::Power);
        assert_eq!(Page::for_category(Category::Privacy), Page::Tweaks(Category::Privacy));
        assert_eq!(Page::from_tag("power"), Some(Page::Power));
        let power_pane = Page::ALL.iter().position(|page| *page == Page::Power);
        assert_eq!(power_pane, Some(2), "(pane): expected Power right after Performance");
        let shown_as_tweaks =
            Page::ALL.into_iter().filter(|page| *page == Page::Tweaks(Category::Power)).count();
        assert_eq!(shown_as_tweaks, 0, "(pane): expected no tweak page for the power category");
        // Every category with a page of its own is in the pane once.
        for category in Category::ALL {
            let page = Page::for_category(category);
            assert_eq!(
                Page::ALL.into_iter().filter(|listed| *listed == page).count(),
                1,
                "(pane): expected one entry for {category:?}"
            );
        }
    }

    #[test]
    fn a_sought_entry_is_open_until_another_page_is_opened_or_a_filter_is_typed() {
        let mut app = App::showing(tests::demo_snapshot());
        let seek = |app: &mut App| {
            app.go(Page::Tweaks(Category::Privacy));
            app.seek_entry("privacy.web-search".to_owned());
        };
        seek(&mut app);
        assert!(
            app.details_open.contains("privacy.web-search"),
            "(sought entry): expected its details open | received: {:?}",
            app.details_open
        );
        app.set_filter(String::new());
        assert!(app.sought_entry.is_some(), "(empty box drawn): expected the entry kept first");
        app.set_filter("cortana".to_owned());
        assert_eq!(app.sought_entry, None, "(filter typed): expected no entry kept first");
        assert_eq!(app.filter, "cortana");

        seek(&mut app);
        app.go(Page::Home);
        assert_eq!(app.sought_entry, None, "(another page): expected no entry kept first");
    }

    #[test]
    fn what_was_searched_for_is_gone_when_a_page_is_opened() {
        let mut app = App::showing(tests::demo_snapshot());
        app.find = "  ".to_owned();
        assert!(!app.finding(), "(only spaces): expected the page");
        app.find = "edge".to_owned();
        assert!(app.finding(), "(a word): expected the results");
        let page = app.page;
        app.go(page);
        assert_eq!(app.find, "", "(the same page opened): expected the results closed");
    }

    #[test]
    fn an_expander_stays_open_until_it_is_closed() {
        let mut open = HashSet::new();
        set_open(&mut open, "privacy.advertising-id".to_owned(), true);
        set_open(&mut open, "privacy.advertising-id".to_owned(), true);
        assert!(
            open.contains("privacy.advertising-id"),
            "(details): expected open after opening | received: {open:?}"
        );
        set_open(&mut open, "privacy.advertising-id".to_owned(), false);
        assert!(
            open.is_empty(),
            "(details): expected none open after closing | received: {open:?}"
        );
    }

    #[test]
    fn simple_level_has_no_fans_tuning_custom_actions_or_history() {
        let hidden: Vec<Page> =
            Page::ALL.into_iter().filter(|page| !page.exists_at(ViewLevel::Simple)).collect();
        assert_eq!(hidden, [Page::Fans, Page::Tuning, Page::Custom, Page::History]);
        assert!(Page::ALL.into_iter().all(|page| page.exists_at(ViewLevel::Advanced)));
    }

    #[test]
    fn only_pages_with_readings_ask_for_redraws() {
        let live: Vec<Page> = Page::ALL.into_iter().filter(|page| page.shows_readings()).collect();
        assert_eq!(live, [Page::Home, Page::Sensors, Page::Fans]);
    }

    /// A listener that plays back a fixed list of changes, then fails.
    struct ScriptedListener(std::vec::IntoIter<Change>);

    impl Listener for ScriptedListener {
        fn next_change(&mut self) -> Result<Change, Failure> {
            self.0.next().ok_or(Failure::NotRunning)
        }
    }

    /// A backend whose only use is to hand out one scripted listener.
    struct ScriptedBackend(Mutex<Option<Vec<Change>>>);

    impl Backend for ScriptedBackend {
        fn load(&self) -> Result<Snapshot, Failure> {
            Ok(Snapshot::default())
        }

        fn load_without_hardware(&self) -> Result<Snapshot, Failure> {
            Ok(Snapshot::default())
        }

        fn load_hardware(&self) -> Result<Hardware, Failure> {
            Err(Failure::NotRunning)
        }

        fn send(&self, _request: &Request) -> Result<(), Failure> {
            Ok(())
        }

        fn listen(&self) -> Result<Box<dyn Listener>, Failure> {
            let script = lock(&self.0).take().ok_or(Failure::NotRunning)?;
            Ok(Box::new(ScriptedListener(script.into_iter())))
        }

        fn region_choices(&self) -> Result<RegionChoices, Failure> {
            Ok(RegionChoices::default())
        }
    }

    fn reading(value: f64) -> Change {
        use syspilot_proto::sensor::Sample;
        Change::Sample { generation: 1, samples: vec![Sample { id: 0, value: Some(value) }] }
    }

    #[test]
    fn readings_are_stored_but_only_reported_to_pages_that_show_them() {
        let script = vec![reading(1.0), reading(2.0), Change::Data, reading(3.0)];
        let backend = ScriptedBackend(Mutex::new(Some(script)));
        let (slot, trends) = (ListenerSlot::default(), Mutex::new(Trends::default()));
        let wants_readings = AtomicBool::new(false);
        let next = || listen(&backend, &slot, &trends, &wants_readings);

        assert_eq!(next(), Ok(Signal::Reload), "two readings pass silently");
        assert_eq!(lock(&trends).series(0), [Some(1.0), Some(2.0)]);

        wants_readings.store(true, Ordering::Relaxed);
        assert_eq!(next(), Ok(Signal::Redraw));
        assert_eq!(lock(&trends).latest(0), Some(3.0));
    }

    #[test]
    fn readings_of_an_unseen_window_wait_in_the_trends_for_its_return() {
        // A `Data` after each stretch of readings, which is where `listen`
        // returns when it has no redraw to ask for.
        let script = vec![
            reading(1.0),
            reading(2.0),
            Change::Data,
            reading(3.0),
            Change::Data,
            reading(4.0),
        ];
        let backend = Arc::new(ScriptedBackend(Mutex::new(Some(script))));
        let launch = Launch {
            backend: BackendHandle(backend),
            preferences_store: None,
            page: Page::Sensors,
            level: None,
            theme: None,
            language: Some(Language::English),
            arguments: Vec::new(),
            install_arguments: Vec::new(),
            companion_instance: None,
        };
        let mut app = App::opened(&launch);
        let wants = |app: &App, state: &str, expected: bool| {
            let received = app.wants_readings.load(Ordering::Relaxed);
            assert_eq!(
                received, expected,
                "({state}): expected readings wanted: {expected} | received: {received}"
            );
        };
        let next = |app: &App, state: &str, expected: Signal| {
            let received = listen(&*app.backend, &app.listener, &app.trends, &app.wants_readings);
            assert_eq!(
                received,
                Ok(expected),
                "({state}): expected the signal {expected:?} for the next change | received: {received:?}"
            );
        };
        let stored = |app: &App| lock(&app.trends).series(0);

        app.go(Page::Sensors);
        wants(&app, "Sensors, visible", true);

        // Minimised: two readings arrive and wait in the trends, with no
        // redraw asked for.
        app.set_unseen(true);
        wants(&app, "Sensors, minimised", false);
        next(&app, "Sensors, minimised, two readings", Signal::Reload);
        assert_eq!(stored(&app), [Some(1.0), Some(2.0)]);

        // Leaving the page and coming back doesn't wake it under a minimised window.
        app.go(Page::Settings);
        app.go(Page::Sensors);
        wants(&app, "Sensors again, minimised", false);
        next(&app, "Sensors again, minimised, a reading", Signal::Reload);
        assert_eq!(stored(&app), [Some(1.0), Some(2.0), Some(3.0)]);

        // Restored: wanted on a page that shows readings, not on one that doesn't.
        app.set_unseen(false);
        wants(&app, "Sensors, restored", true);
        app.go(Page::Settings);
        wants(&app, "Settings, restored", false);
        app.go(Page::Sensors);
        next(&app, "Sensors, restored, a reading", Signal::Redraw);
        assert_eq!(stored(&app), [Some(1.0), Some(2.0), Some(3.0), Some(4.0)]);
    }

    #[test]
    fn broken_stream_is_dropped_so_the_next_attempt_reconnects() {
        let backend = ScriptedBackend(Mutex::new(Some(vec![])));
        let (slot, trends) = (ListenerSlot::default(), Mutex::new(Trends::default()));
        let wants_readings = AtomicBool::new(true);

        assert_eq!(listen(&backend, &slot, &trends, &wants_readings), Err(Failure::NotRunning));
        assert!(lock(&slot).is_none(), "the dead listener is not kept");
        // The scripted backend has no second listener: reconnecting fails
        // at `listen`, which proves a new one was asked for.
        assert_eq!(listen(&backend, &slot, &trends, &wants_readings), Err(Failure::NotRunning));
    }

    #[test]
    fn readings_from_before_a_lost_stream_do_not_come_back_with_a_restarted_service() {
        // The first stream ends after two readings, as when the service stops.
        let backend = ScriptedBackend(Mutex::new(Some(vec![reading(40.0), reading(41.0)])));
        let (slot, trends) = (ListenerSlot::default(), Mutex::new(Trends::default()));
        let wants_readings = AtomicBool::new(false);

        assert_eq!(listen(&backend, &slot, &trends, &wants_readings), Err(Failure::NotRunning));
        let kept = lock(&trends).series(0);
        assert!(
            kept.is_empty(),
            "(trends after the stream ended): expected none | received: {kept:?}"
        );

        // The restarted service numbers its first sensor set 1 again (the
        // generation of `reading`), and ID 0 may be another sensor.
        *lock(&backend.0) = Some(vec![reading(3000.0), Change::Data]);
        assert_eq!(listen(&backend, &slot, &trends, &wants_readings), Ok(Signal::Reload));
        let received = lock(&trends).series(0);
        assert_eq!(
            received,
            [Some(3000.0)],
            "(first reading after a restart): expected only the new reading | received: {received:?}"
        );
    }

    #[test]
    fn readings_are_dropped_when_the_stream_cannot_be_opened() {
        let backend = ScriptedBackend(Mutex::new(None));
        let (slot, trends) = (ListenerSlot::default(), Mutex::new(Trends::default()));
        lock(&trends).push(1, &[syspilot_proto::sensor::Sample { id: 0, value: Some(40.0) }]);

        assert_eq!(
            listen(&backend, &slot, &trends, &AtomicBool::new(false)),
            Err(Failure::NotRunning)
        );
        let kept = lock(&trends).series(0);
        assert!(
            kept.is_empty(),
            "(trends after a refused stream): expected none | received: {kept:?}"
        );
    }

    /// Work a [`RecordingBackground`] was given.
    type Task = Box<dyn FnOnce() -> Message + Send>;

    /// A [`Background`] that keeps what it is given, in the order given, and
    /// runs nothing until a test says so.
    #[derive(Default)]
    pub(super) struct RecordingBackground {
        /// What was started and has not been run yet, by work name.
        waiting: Mutex<Vec<(&'static str, Task)>>,
        /// The names of everything ever started, in order.
        names: Mutex<Vec<&'static str>>,
    }

    impl Background for RecordingBackground {
        fn run(&self, work: Work, task: impl FnOnce() -> Message + Send + 'static) {
            let name = match work {
                Work::ProcessSample => "process sample",
                Work::ProcessDelay => "process delay",
                Work::Load => "load",
                Work::Hardware => "hardware",
                Work::Listen => "listen",
                Work::Retry => "retry",
                Work::Send => "send",
                Work::RegionChoices => "region choices",
            };
            lock(&self.names).push(name);
            lock(&self.waiting).push((name, Box::new(task)));
        }
    }

    impl RecordingBackground {
        /// What was started, in order.
        fn names(&self) -> Vec<&'static str> {
            lock(&self.names).clone()
        }

        /// Takes what was started and has not been run yet, in order.
        fn take_waiting(&self) -> Vec<(&'static str, Task)> {
            std::mem::take(&mut *lock(&self.waiting))
        }

        /// Runs what is waiting, each task on a thread of its own as the
        /// toolkit's pool would.
        fn run_waiting(&self) -> Vec<(&'static str, std::thread::JoinHandle<Message>)> {
            let waiting = self.take_waiting();
            waiting.into_iter().map(|(name, task)| (name, std::thread::spawn(task))).collect()
        }

        /// Runs what is waiting under `name`, in order, and returns the
        /// messages: the answers the app is to be handed. The rest keeps
        /// waiting.
        pub(super) fn run_named(&self, name: &str) -> Vec<Message> {
            let (named, rest): (Vec<_>, Vec<_>) =
                self.take_waiting().into_iter().partition(|(waiting, _)| *waiting == name);
            lock(&self.waiting).extend(rest);
            named.into_iter().map(|(_, task)| task()).collect()
        }
    }

    /// Hands the app a message the way `update` does, for the ones that
    /// keep it connected and for the answers to requests.
    pub(super) fn deliver(app: &mut App, message: Message, background: &RecordingBackground) {
        match message {
            Message::Signal(Ok(signal)) => app.signalled(signal, background),
            Message::Signal(Err(failure)) => app.listener_ended(failure, background),
            Message::Loaded(result) => app.loaded(result, background),
            Message::HardwareLoaded(result) => app.hardware_arrived(result, background),
            Message::Sent(entry, result) => app.request_done(entry, result, background),
            Message::PlanSent(draft, result) => app.plan_sent(draft, result, background),
            Message::MaxFilesSent(entered, result) => {
                app.max_files_sent(&entered, result, background);
            }
            other => panic!(
                "(message to deliver): expected Loaded, HardwareLoaded, Signal, Sent, PlanSent or MaxFilesSent | received: {}",
                describe(&other)
            ),
        }
    }

    /// The service answering the requests of a click: it records every
    /// request that reaches it and gives the answer the test chose. A load
    /// reads `snapshot`.
    pub(super) struct RecordingService {
        received: Mutex<Vec<Request>>,
        answer: Result<(), Failure>,
        snapshot: Mutex<Snapshot>,
    }

    impl RecordingService {
        /// A service that answers every request with `answer` and reports
        /// `snapshot`.
        pub(super) fn answering(answer: Result<(), Failure>, snapshot: Snapshot) -> Arc<Self> {
            Arc::new(Self {
                received: Mutex::new(Vec::new()),
                answer,
                snapshot: Mutex::new(snapshot),
            })
        }

        /// The requests that reached the service, in order.
        pub(super) fn received(&self) -> Vec<Request> {
            lock(&self.received).clone()
        }

        /// What the service reports from now on.
        pub(super) fn report(&self, snapshot: Snapshot) {
            *lock(&self.snapshot) = snapshot;
        }
    }

    impl Backend for RecordingService {
        fn load(&self) -> Result<Snapshot, Failure> {
            Ok(lock(&self.snapshot).clone())
        }

        fn load_without_hardware(&self) -> Result<Snapshot, Failure> {
            Ok(lock(&self.snapshot).clone().without_hardware())
        }

        fn load_hardware(&self) -> Result<Hardware, Failure> {
            lock(&self.snapshot).hardware().ok_or(Failure::NotRunning)
        }

        fn send(&self, request: &Request) -> Result<(), Failure> {
            lock(&self.received).push(request.clone());
            self.answer.clone()
        }

        fn listen(&self) -> Result<Box<dyn Listener>, Failure> {
            Err(Failure::NotRunning)
        }

        fn region_choices(&self) -> Result<RegionChoices, Failure> {
            Ok(RegionChoices::default())
        }
    }

    /// The demo with `other.transparency` kept at `choice`, or left alone.
    fn demo_keeping(choice: Option<&str>) -> Snapshot {
        let mut snapshot = demo_snapshot();
        let status = snapshot.states.iter_mut().find(|status| status.id == "other.transparency");
        let status = status.unwrap();
        (status.enabled, status.choice) = (choice.is_some(), choice.map(str::to_owned));
        snapshot
    }

    #[test]
    fn the_list_stands_at_the_pick_until_the_service_answers() {
        const ID: &str = "other.transparency";
        let refused = Err(Failure::NotRunning);
        for (answer, after) in [(Ok(()), "off"), (refused, "on")] {
            let service = RecordingService::answering(answer.clone(), demo_keeping(Some("on")));
            let mut app = app_on(&service, Page::Home);
            let background = RecordingBackground::default();
            assert_eq!(
                app.choice_line(ID),
                Some(1),
                "(kept on): expected the line after the first"
            );

            // The list raises the event for the line it already stands at too.
            app.choose(ID, Some(1), &background);
            app.choose(ID, None, &background);
            assert!(background.names().is_empty(), "(no other line picked): expected no request");

            app.choose(ID, Some(2), &background);
            assert_eq!(app.choice_line(ID), Some(2), "(sent): expected the list at the pick");
            service.report(demo_keeping(Some(after)));
            for message in background.run_named("send") {
                deliver(&mut app, message, &background);
            }
            for message in background.run_named("load") {
                deliver(&mut app, message, &background);
            }
            let expected = if after == "off" { Some(2) } else { Some(1) };
            assert_eq!(app.choice_line(ID), expected, "(answered {answer:?})");
            let change = TweakChange { id: ID.into(), keep: Keep::Choice("off".into()) };
            assert_eq!(service.received(), [Request::ChangeTweaks(vec![change])]);
        }
    }

    #[test]
    fn the_list_stands_at_its_first_line_when_left_alone_and_at_none_for_an_unknown_choice() {
        let line = |snapshot| App::showing(snapshot).choice_line("other.transparency");
        assert_eq!(line(demo_keeping(None)), Some(0));
        assert_eq!(line(demo_keeping(Some("from-a-later-version"))), None);
        let mut unnamed = demo_keeping(Some("on"));
        for status in &mut unnamed.states {
            status.choice = None;
        }
        assert_eq!(line(unnamed), None, "(on, with a choice the service couldn't name)");
    }

    /// What the healthy demo reports, hardware answers included.
    pub(super) fn demo_snapshot() -> Snapshot {
        use crate::demo::{DemoBackend, Scenario};
        DemoBackend::new(Scenario::Healthy).load().unwrap_or_else(|failure| {
            panic!("(demo load): expected a snapshot | received: {failure:?}")
        })
    }

    /// An app on `page` that has loaded what `service` reports and may change
    /// things: the link is up and the user is an administrator.
    pub(super) fn app_on(service: &Arc<RecordingService>, page: Page) -> App {
        let mut app = launched_on(service.clone(), page);
        let mut snapshot = lock(&service.snapshot).clone();
        snapshot.elevated = true;
        app.snapshot = snapshot;
        app.link = Link::Ready;
        app
    }

    /// The requests of the clicks so far reach the service, and the app is
    /// handed their answers, as the toolkit's pool and `update` do. The loads
    /// the answers start stay waiting.
    pub(super) fn answer_sent(app: &mut App, background: &RecordingBackground) {
        for message in background.run_named("send") {
            deliver(app, message, background);
        }
    }

    /// The loads the app started run and their results are handed over.
    pub(super) fn finish_loads(app: &mut App, background: &RecordingBackground) {
        for message in background.run_named("load") {
            deliver(app, message, background);
        }
    }

    /// A listener fed by the test: it returns what is sent, and ends the way a
    /// lost service does once the sender is dropped.
    struct FedListener(std::sync::mpsc::Receiver<Change>);

    impl Listener for FedListener {
        fn next_change(&mut self) -> Result<Change, Failure> {
            self.0.recv().map_err(|_| Failure::NotRunning)
        }
    }

    /// A service that records what the app asks of it and holds back the
    /// list of sensors until the test lets it go, as the real one does while
    /// it opens its sensor providers. It answers the rest at once.
    struct HeldBackend {
        calls: Mutex<Vec<&'static str>>,
        release_load: Mutex<std::sync::mpsc::Receiver<()>>,
        changes: Mutex<Option<std::sync::mpsc::Receiver<Change>>>,
        snapshot: Snapshot,
    }

    impl HeldBackend {
        /// The backend, the sender that lets the list of sensors go and the
        /// one that feeds the listener.
        fn new() -> (Arc<Self>, std::sync::mpsc::Sender<()>, std::sync::mpsc::Sender<Change>) {
            use crate::demo::{DemoBackend, Scenario};
            let (release, release_load) = std::sync::mpsc::channel();
            let (feed, changes) = std::sync::mpsc::channel();
            let backend = Arc::new(Self {
                calls: Mutex::default(),
                release_load: Mutex::new(release_load),
                changes: Mutex::new(Some(changes)),
                snapshot: DemoBackend::new(Scenario::Healthy).load().unwrap(),
            });
            (backend, release, feed)
        }

        fn calls(&self) -> Vec<&'static str> {
            lock(&self.calls).clone()
        }

        /// Waits (up to 5 s) until the service was asked `call`.
        fn wait_for(&self, call: &'static str) -> Vec<&'static str> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.calls().contains(&call) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.calls()
        }
    }

    impl Backend for HeldBackend {
        fn load(&self) -> Result<Snapshot, Failure> {
            let rest = self.load_without_hardware()?;
            Ok(rest.with_hardware(self.load_hardware()?))
        }

        fn load_without_hardware(&self) -> Result<Snapshot, Failure> {
            lock(&self.calls).push("rest answered");
            Ok(self.snapshot.clone().without_hardware())
        }

        fn load_hardware(&self) -> Result<Hardware, Failure> {
            lock(&self.calls).push("hardware asked");
            // A dropped sender (the test ended or failed) lets the answers go.
            let _ = lock(&self.release_load).recv();
            lock(&self.calls).push("hardware answered");
            Ok(self.snapshot.hardware().expect("the demo's snapshot has its hardware answers"))
        }

        fn send(&self, _request: &Request) -> Result<(), Failure> {
            Ok(())
        }

        fn listen(&self) -> Result<Box<dyn Listener>, Failure> {
            lock(&self.calls).push("subscribed");
            let changes = lock(&self.changes).take().ok_or(Failure::NotRunning)?;
            Ok(Box::new(FedListener(changes)))
        }

        fn region_choices(&self) -> Result<RegionChoices, Failure> {
            Ok(RegionChoices::default())
        }
    }

    fn launched_on(backend: Arc<dyn Backend>, page: Page) -> App {
        launched_at(backend, page, None)
    }

    /// The app opened on `page` at `level`; `None` is the default level, at
    /// which the pages of the Advanced level don't exist.
    fn launched_at(backend: Arc<dyn Backend>, page: Page, level: Option<ViewLevel>) -> App {
        let launch = Launch {
            backend: BackendHandle(backend),
            preferences_store: None,
            page,
            level,
            theme: None,
            language: Some(Language::English),
            arguments: Vec::new(),
            install_arguments: Vec::new(),
            companion_instance: None,
        };
        let mut app = App::opened(&launch);
        app.go(page);
        app
    }

    #[test]
    fn the_first_load_subscribes_before_the_service_has_listed_its_sensors() {
        let (backend, release_load, feed) = HeldBackend::new();
        let generation = backend.snapshot.sensors.generation;
        let mut app = launched_on(backend.clone(), Page::Sensors);
        let background = RecordingBackground::default();

        app.load(&background);
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load"],
            "(first load): expected the listener started with it, ahead of the list and the rest"
        );

        // All run, and the list is not answered until the test says so, as
        // while the service opens its providers.
        let mut running = background.run_waiting();
        let calls = backend.wait_for("subscribed");
        let calls_with_list = backend.wait_for("hardware asked");
        assert!(
            calls.contains(&"subscribed") && !calls_with_list.contains(&"hardware answered"),
            "(subscription while the list is asked for): expected it before the list answered | received: {calls_with_list:?}"
        );

        // A reading arrives before the list does, and the Sensors page asks
        // for a redraw. It is in the trends already.
        feed.send(Change::Sample {
            generation,
            samples: vec![syspilot_proto::sensor::Sample { id: 0, value: Some(41.0) }],
        })
        .unwrap();
        let (_, listening) = running.remove(0);
        let signal = listening.join().unwrap();
        assert!(
            matches!(signal, Message::Signal(Ok(Signal::Redraw))),
            "(reading before the list): expected a redraw | received: {}",
            describe(&signal)
        );
        assert_eq!(
            lock(&app.trends).latest(0),
            Some(41.0),
            "(reading before the list): expected it kept in the trends"
        );
        assert_eq!(
            app.with_trends(|trends| trends.latest(0)),
            None,
            "(reading before the list): expected pages not to show it for a list they don't have"
        );
        deliver(&mut app, signal, &background);

        // The rest of the load answers while the list is still out: the data
        // is shown, and the Sensors page says its list is loading.
        let (_, rest) = running.remove(1);
        deliver(&mut app, rest.join().unwrap(), &background);
        assert_eq!(app.link, Link::Ready, "(rest answered, list out): expected the data shown");
        assert!(
            app.hardware_loading() && app.snapshot.sensors.sensors.is_empty(),
            "(rest answered, list out): expected the sensors marked as loading and none listed"
        );
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load", "listen"],
            "(rest answered, list out): expected no new load before the list is in"
        );

        // The list answers; the page that shows it has the reading already,
        // and no second listener is started.
        release_load.send(()).unwrap();
        let (_, listing) = running.remove(0);
        deliver(&mut app, listing.join().unwrap(), &background);
        assert!(!app.hardware_loading(), "(after the list): expected the sensors loaded");
        assert!(
            !app.snapshot.sensors.sensors.is_empty(),
            "(after the list): expected the sensors of the load"
        );
        assert_eq!(
            app.with_trends(|trends| trends.latest(0)),
            Some(41.0),
            "(after the list): expected the reading from before it kept"
        );
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load", "listen"],
            "(after the list): expected only the listener's next wait started"
        );
    }

    #[test]
    fn the_rest_of_the_first_load_is_shown_without_waiting_for_the_sensors() {
        let (backend, _release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend.clone(), Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);
        assert_eq!(app.link, Link::Connecting, "(before any answer): expected Connecting");

        // Only the task of the rest runs; the list is never let go.
        let mut waiting = background.take_waiting();
        let (_, rest) =
            waiting.remove(waiting.iter().position(|(name, _)| *name == "load").unwrap());
        deliver(&mut app, rest(), &background);

        assert_eq!(
            app.link,
            Link::Ready,
            "(rest in, list never answered): expected the pages shown"
        );
        assert!(
            !app.home.categories.is_empty(),
            "(rest in, list never answered): expected the Home page's tweak categories"
        );
        assert!(
            app.hardware_loading() && app.home.vitals.is_empty() && app.snapshot.status.is_none(),
            "(rest in, list never answered): expected the hardware answers loading, and no readings or status"
        );
        assert!(
            !app.page_is_waiting_for_hardware(),
            "(Home, rest in, hardware out): expected Home shown, as it needs none of them"
        );
        assert_eq!(
            backend.calls(),
            ["rest answered"],
            "(rest in, list never answered): expected nothing asked of the service but the rest"
        );
    }

    /// A request's answer comes back as the message made of it, after a job
    /// the tests can see.
    #[test]
    fn a_request_goes_out_on_a_background_job_and_comes_back_as_its_message() {
        let refusal = Failure::Other("refused".to_owned());
        let service = RecordingService::answering(Err(refusal.clone()), Snapshot::default());
        let app = app_on(&service, Page::Home);
        let background = RecordingBackground::default();
        app.request(Request::InstallUpdate, &background, |result| {
            Message::UpdateStarted(None, result)
        });
        let answers = background.run_named("send");
        assert!(
            matches!(&answers[..], [Message::UpdateStarted(None, Err(failure))] if *failure == refusal),
            "(refused request): expected one UpdateStarted with the refusal"
        );
        let received = service.received();
        assert_eq!(
            received,
            [Request::InstallUpdate],
            "(one request): expected it at the service | received: {received:?}"
        );
    }

    /// The theme selector echoes the current theme when it is drawn, which
    /// wrote the preferences file on each visit to Settings.
    #[test]
    fn only_another_theme_than_the_current_one_is_saved() {
        let scratch = crate::scratch::ScratchDirectory::new("picked-theme");
        let file = scratch.path().join("preferences.toml");
        let session =
            crate::session_user::FakeSessionUser { signed_in: None, profiles: Default::default() };
        let (backend, _release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend, Page::Settings);
        app.preferences_store =
            Store::choose(Some(file.clone()), "SysPilot-Test", None, &session, || None);
        let current = Theme::ALL.iter().position(|theme| *theme == app.preferences.theme);

        app.pick_theme(current);
        app.pick_theme(None);
        assert!(!file.exists(), "(current theme picked): expected no file written | received: one");

        app.pick_theme(current.map(|index| (index + 1) % Theme::ALL.len()));
        assert!(
            file.exists(),
            "(another theme picked): expected the file written | received: none"
        );
    }

    #[test]
    fn a_page_that_needs_the_hardware_answers_waits_for_them_and_the_others_do_not() {
        let waiting = [
            Page::Performance,
            Page::Power,
            Page::Region,
            Page::Sensors,
            Page::Fans,
            Page::Tuning,
            Page::System,
        ];
        let not_waiting = [
            Page::Home,
            Page::Settings,
            Page::Tweaks(Category::Privacy),
            Page::Tweaks(Category::Security),
            Page::Custom,
            Page::History,
        ];
        for page in waiting {
            assert!(page.needs_hardware(), "({page:?}): expected it to need the hardware answers");
        }
        for page in not_waiting {
            assert!(
                !page.needs_hardware(),
                "({page:?}): expected it to show without the hardware answers"
            );
        }
    }

    #[test]
    fn the_page_that_needs_the_hardware_answers_waits_until_they_are_in() {
        let (backend, release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend.clone(), Page::Power);
        let background = RecordingBackground::default();
        app.load(&background);
        let mut waiting = background.take_waiting();
        let (_, rest) =
            waiting.remove(waiting.iter().position(|(name, _)| *name == "load").unwrap());
        deliver(&mut app, rest(), &background);
        assert!(
            app.link == Link::Ready && app.page_is_waiting_for_hardware(),
            "(Power, rest in, hardware out): expected the page to wait for the status | received: link {:?}",
            app.link
        );

        release.send(()).unwrap();
        let (_, hardware) =
            waiting.remove(waiting.iter().position(|(name, _)| *name == "hardware").unwrap());
        deliver(&mut app, hardware(), &background);
        assert!(
            !app.page_is_waiting_for_hardware(),
            "(Power, hardware in): expected the page no longer waiting"
        );
        assert_eq!(
            app.snapshot.status, backend.snapshot.status,
            "(Power, hardware in): expected the service's status shown"
        );
    }

    #[test]
    fn the_list_that_answers_first_is_kept_when_the_rest_comes_in_after_it() {
        let (backend, release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend, Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);
        release.send(()).unwrap();
        let mut waiting = background.take_waiting();
        let mut take =
            |name: &str| waiting.remove(waiting.iter().position(|(n, _)| *n == name).unwrap()).1;

        deliver(&mut app, take("hardware")(), &background);
        assert_eq!(
            app.link,
            Link::Connecting,
            "(list in, rest out): expected the page waiting for the rest, which holds the data"
        );
        assert!(!app.hardware_loading(), "(list in, rest out): expected the list held");

        deliver(&mut app, take("load")(), &background);
        assert_eq!(app.link, Link::Ready, "(both in): expected the pages shown");
        assert!(
            !app.hardware_loading() && !app.home.vitals.is_empty(),
            "(both in): expected the list of the first answer kept, with its readings on Home"
        );
    }

    #[test]
    fn a_failure_of_the_list_takes_the_link_down_and_the_rest_that_follows_does_not_bring_it_up() {
        let (backend, _release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend.clone(), Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);

        app.hardware_arrived(Err(Failure::NotRunning), &background);
        assert_eq!(app.link, Link::NotRunning, "(list failed): expected the offline page");

        // The rest answers well afterwards: it belongs to the load that failed.
        app.loaded(Ok(Box::new(backend.snapshot.clone().without_hardware())), &background);
        assert_eq!(
            app.link,
            Link::NotRunning,
            "(rest after a failed list): expected the offline page still"
        );
        assert!(
            !app.progress.running(),
            "(both answers in): expected the load over, so that the retry can start one"
        );
        app.retried(&background);
        assert_eq!(
            background.names().iter().filter(|name| **name == "load").count(),
            2,
            "(retry after the failed load): expected a second load | received: {:?}",
            background.names()
        );
    }

    #[test]
    fn a_retry_that_comes_while_the_list_of_a_failed_load_is_out_starts_its_load_afterwards() {
        let (backend, _release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend, Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);

        // The rest fails; the list hangs. The retry comes first.
        app.loaded(Err(Failure::NotRunning), &background);
        app.retried(&background);
        assert_eq!(
            background.names().iter().filter(|name| **name == "load").count(),
            1,
            "(retry with the list of the failed load out): expected no second load yet"
        );
        app.hardware_arrived(Err(Failure::NotRunning), &background);
        assert_eq!(
            background.names().iter().filter(|name| **name == "load").count(),
            2,
            "(list of the failed load in): expected the load the retry asked for | received: {:?}",
            background.names()
        );
    }

    #[test]
    fn a_lost_service_drops_the_list_so_that_the_next_load_asks_for_it_apart() {
        let (backend, release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend, Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);
        release.send(()).unwrap();
        for (_, task) in background.take_waiting().into_iter().filter(|(name, _)| *name != "listen")
        {
            deliver(&mut app, task(), &background);
        }
        assert!(!app.hardware_loading(), "(first load done): expected the list held");

        app.listener_ended(Failure::NotRunning, &background);
        assert!(app.hardware_loading(), "(service lost): expected the list dropped");
        let before = background.names().len();
        app.retried(&background);
        let started: Vec<_> = background.names().split_off(before);
        assert_eq!(
            started,
            ["listen", "hardware", "load"],
            "(retry after the service was lost): expected the list asked for apart, as the first time"
        );
    }

    #[test]
    fn a_load_with_the_list_in_hand_asks_for_everything_at_once() {
        let (backend, release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend, Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);
        release.send(()).unwrap();
        for (_, task) in background.take_waiting().into_iter().filter(|(name, _)| *name != "listen")
        {
            deliver(&mut app, task(), &background);
        }
        let before = background.names().len();
        app.load(&background);
        assert_eq!(
            background.names().split_off(before),
            ["load"],
            "(second load, list held): expected one request for all, on one connection"
        );
    }

    #[test]
    fn a_reconnect_starts_the_listener_with_its_load_as_the_first_start_does() {
        let (backend, _release, _feed) = HeldBackend::new();
        let mut app = launched_on(backend, Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);

        // The service goes away: both parts of the load fail, and so does
        // the listener.
        app.loaded(Err(Failure::NotRunning), &background);
        app.hardware_arrived(Err(Failure::NotRunning), &background);
        app.listener_ended(Failure::NotRunning, &background);
        assert_eq!(app.link, Link::NotRunning, "(service gone): expected the offline page");
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load", "retry"],
            "(service gone): expected one wait to try again, not one per failure"
        );

        app.retried(&background);
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load", "retry", "listen", "hardware", "load"],
            "(retry): expected the listener started with the load, as the first time"
        );
    }

    #[test]
    fn a_retry_keeps_a_listener_that_is_still_open() {
        let (backend, _release, _feed) = HeldBackend::new();
        let hardware = backend.snapshot.hardware().unwrap();
        let mut app = launched_on(backend, Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);

        // Only the load failed (the service answered the subscription).
        app.loaded(Err(Failure::Other("The service is busy.".to_owned())), &background);
        app.hardware_arrived(Ok(Box::new(hardware)), &background);
        app.retried(&background);
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load", "retry", "hardware", "load"],
            "(retry with a listener open): expected no second subscription"
        );
    }

    #[test]
    fn a_change_during_the_first_load_loads_again_once_after_it() {
        let (backend, _release, _feed) = HeldBackend::new();
        let snapshot = backend.snapshot.clone();
        let mut app = launched_on(backend, Page::Home);
        let background = RecordingBackground::default();
        app.load(&background);

        // The sensors changed while the list was still being asked for.
        app.signalled(Signal::Reload, &background);
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load", "listen"],
            "(change during the load): expected the wait for the next change, and no second load yet"
        );

        // The rest is in, and the list still is out: the load goes on.
        app.loaded(Ok(Box::new(snapshot.clone().without_hardware())), &background);
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load", "listen"],
            "(rest in, list out): expected no second load while the first one waits"
        );

        // The list is in: the load is over. The list is held now, so the load
        // that was wanted asks for all at once.
        app.hardware_arrived(Ok(Box::new(snapshot.hardware().unwrap())), &background);
        assert_eq!(
            background.names(),
            ["listen", "hardware", "load", "listen", "load"],
            "(load ended): expected exactly one more load and no second listener"
        );
    }

    /// What a [`QuietListener`] fails with when nothing more was announced.
    const NOTHING_MORE: &str = "(demo listener): nothing more announced";

    /// A listener of the demo that doesn't wait for a sample: it reports what
    /// was announced to it and, when that is all, fails with [`NOTHING_MORE`].
    /// That is the point where the app's listener would wait.
    struct QuietListener(Box<dyn Listener>);

    impl Listener for QuietListener {
        fn next_change(&mut self) -> Result<Change, Failure> {
            match self.0.next_change()? {
                Change::Sample { .. } => Err(Failure::Other(NOTHING_MORE.to_owned())),
                announced => Ok(announced),
            }
        }
    }

    /// The demo with [`QuietListener`]s over listeners that report a sample at
    /// once when nothing is announced, so no test waits a second for one.
    struct QuietDemo(crate::demo::DemoBackend);

    impl QuietDemo {
        fn playing(scenario: crate::demo::Scenario) -> Arc<Self> {
            let demo = crate::demo::DemoBackend::new(scenario)
                .sampling_every(Duration::ZERO)
                .reading_hardware_after(Duration::ZERO);
            Arc::new(Self(demo))
        }
    }

    impl Backend for QuietDemo {
        fn load(&self) -> Result<Snapshot, Failure> {
            self.0.load()
        }

        fn load_without_hardware(&self) -> Result<Snapshot, Failure> {
            self.0.load_without_hardware()
        }

        fn load_hardware(&self) -> Result<Hardware, Failure> {
            self.0.load_hardware()
        }

        fn send(&self, request: &Request) -> Result<(), Failure> {
            self.0.send(request)
        }

        fn listen(&self) -> Result<Box<dyn Listener>, Failure> {
            Ok(Box::new(QuietListener(self.0.listen()?)))
        }

        fn region_choices(&self) -> Result<RegionChoices, Failure> {
            self.0.region_choices()
        }
    }

    /// The most loads [`Cycle::settle`] lets a page start: a page that asks
    /// for this many is taken to load without end.
    const LOAD_LIMIT: usize = 4;

    /// The app on a page of the demo, with the work it starts carried out here,
    /// one task after the other and in a fixed order, in place of the
    /// toolkit's thread pool.
    struct Cycle {
        app: App,
        background: RecordingBackground,
        backend: Arc<QuietDemo>,
    }

    impl Cycle {
        /// The app opened on `page` of `backend` at the Advanced level (every
        /// page exists there) with its first load started, as `--demo
        /// <scenario> --page <page>` starts it.
        ///
        /// The listener is subscribed first and waits while the load runs,
        /// which is the order the app asks for (decision 42): what the load
        /// asks of the service reaches it. It is subscribed here, and not by
        /// the first task, so that it is the load that finds it there.
        fn start(page: Page, backend: &Arc<QuietDemo>) -> Self {
            let mut app = launched_at(backend.clone(), page, Some(ViewLevel::Advanced));
            let listener = backend.listen().unwrap_or_else(|failure| {
                panic!("(demo listener): expected a subscription | received: {failure:?}")
            });
            *lock(&app.listener) = Some(listener);
            let background = RecordingBackground::default();
            app.load(&background);
            Self { app, background, backend: backend.clone() }
        }

        /// How many loads the app started.
        fn loads(&self) -> usize {
            self.background.names().iter().filter(|name| **name == "load").count()
        }

        /// Carries out the work the app started, and the work that starts,
        /// until the listener has nothing more to report or [`LOAD_LIMIT`]
        /// loads were started. The loads of a round go first: the listener,
        /// which waits, sees what they asked of the service.
        fn settle(&mut self) {
            while self.loads() < LOAD_LIMIT {
                let work = self.background.take_waiting();
                if work.is_empty() {
                    return;
                }
                let (listens, others): (Vec<_>, Vec<_>) =
                    work.into_iter().partition(|(name, _)| *name == "listen");
                for (name, task) in others.into_iter().chain(listens) {
                    assert!(
                        matches!(name, "load" | "hardware" | "listen"),
                        "(work the app started): expected loads, sensor lists and listens only | received: {name}"
                    );
                    match task() {
                        // Nothing was announced: the listener waits here, so
                        // the app is told nothing.
                        Message::Signal(Err(Failure::Other(text))) if text == NOTHING_MORE => {}
                        message => deliver(&mut self.app, message, &self.background),
                    }
                }
            }
        }
    }

    #[test]
    fn a_page_opened_on_the_demo_loads_once_and_then_waits_for_a_change() {
        use crate::demo::Scenario;
        for scenario in Scenario::ALL {
            // The service that isn't running fails the first load and waits
            // to try again, with no listener to loop with.
            if scenario == Scenario::Stopped {
                continue;
            }
            // One demo for all the pages: they only read it, and each app's
            // listener is gone with the app.
            let backend = QuietDemo::playing(scenario);
            for page in Page::ALL {
                let mut cycle = Cycle::start(page, &backend);
                cycle.settle();
                let loads = cycle.loads();
                let runaway = if loads >= LOAD_LIMIT { " (the most a run allows)" } else { "" };
                assert_eq!(
                    loads,
                    1,
                    "({page:?}, --demo {scenario:?}): expected one load, then a wait for a change | received: {loads} loads{runaway}, as {:?}",
                    cycle.background.names()
                );
                assert_eq!(
                    cycle.app.link,
                    Link::Ready,
                    "({page:?}, --demo {scenario:?}): expected the data shown after the load"
                );
            }
        }
    }

    #[test]
    fn a_change_announced_during_the_first_load_makes_exactly_one_more_load_on_the_demo() {
        use crate::demo::Scenario;
        for page in [Page::Home, Page::Tuning] {
            let mut cycle = Cycle::start(page, &QuietDemo::playing(Scenario::Healthy));
            // The history is cleared meanwhile, which the demo announces as it
            // announces what changes the data.
            cycle.backend.send(&Request::ClearHistory).unwrap();
            cycle.settle();
            let loads = cycle.loads();
            assert_eq!(
                loads,
                2,
                "({page:?}, --demo healthy, a change during the first load): expected the first load and one more | received: {loads} loads, as {:?}",
                cycle.background.names()
            );
        }
    }

    #[test]
    fn a_page_opened_with_the_link_down_and_nothing_on_its_way_tries_the_service_again() {
        // The link is down, no load runs and no retry waits.
        let down = [Link::NotRunning, Link::Failed(Failure::Other("unexpected".to_owned()))];
        for link in &down {
            for page in [Page::Home, Page::Sensors, Page::Tweaks(Category::Privacy)] {
                assert!(
                    arrival_loads(Page::Settings, page, link, false),
                    "({page:?} opened with the link {link:?}): expected a load | received: none"
                );
            }
        }
    }

    #[test]
    fn a_page_opened_while_a_load_or_retry_is_on_its_way_does_not_start_another() {
        for link in [Link::Connecting, Link::NotRunning] {
            assert!(
                !arrival_loads(Page::Settings, Page::Home, &link, true),
                "(link {link:?}, load or retry on its way): expected no second load | received: a load"
            );
        }
    }

    #[test]
    fn with_the_service_reached_only_the_pages_that_look_again_load_on_arrival() {
        let cases = [
            (Page::Home, Page::Sensors, false, "a page that doesn't look again"),
            (Page::Home, Page::Power, true, "a page that looks again"),
            // Staying on the page is not an arrival.
            (Page::Power, Page::Power, false, "the same page"),
        ];
        for (before, page, expected, case) in cases {
            let received = arrival_loads(before, page, &Link::Ready, false);
            assert_eq!(
                received, expected,
                "({case}, service reached): expected a load: {expected} | received: {received}"
            );
        }
    }

    /// The name of a message's variant, for a failure message: `Message` is
    /// not `Debug`.
    fn describe(message: &Message) -> &'static str {
        match message {
            Message::Loaded(_) => "Loaded",
            Message::HardwareLoaded(_) => "HardwareLoaded",
            Message::Signal(_) => "Signal",
            Message::Sent(..) => "Sent",
            Message::TuningSent(..) => "TuningSent",
            Message::PlanSent(..) => "PlanSent",
            Message::MaxFilesSent(..) => "MaxFilesSent",
            Message::CustomSent(..) => "CustomSent",
            Message::UpdateStarted(..) => "UpdateStarted",
            Message::RegionChoicesLoaded(_) => "RegionChoicesLoaded",
            Message::LoggingIntervalTimer => "LoggingIntervalTimer",
            Message::Retry => "Retry",
            _ => "another message",
        }
    }

    #[test]
    fn a_logging_interval_is_sent_once_it_has_been_still_for_the_settle_time() {
        let just_changed = settle_wait(Duration::ZERO);
        assert_eq!(just_changed, Some(LOGGING_SETTLE), "(just changed): expected the full wait");
        let halfway = settle_wait(LOGGING_SETTLE / 2);
        assert_eq!(halfway, Some(LOGGING_SETTLE / 2), "(halfway): expected the rest of the wait");
        assert_eq!(settle_wait(LOGGING_SETTLE), None, "(settled exactly): expected no wait");
        assert_eq!(settle_wait(LOGGING_SETTLE * 2), None, "(long settled): expected no wait");
    }

    #[test]
    fn logging_interval_clamps_rounds_and_ignores_non_finite() {
        assert_eq!(clamp_logging_interval(None), None);
        assert_eq!(clamp_logging_interval(Some(f64::NAN)), None);
        assert_eq!(clamp_logging_interval(Some(f64::INFINITY)), None);
        assert_eq!(clamp_logging_interval(Some(0.2)), Some(1));
        assert_eq!(clamp_logging_interval(Some(5.6)), Some(6));
        assert_eq!(clamp_logging_interval(Some(9999.0)), Some(3600));
    }
}
