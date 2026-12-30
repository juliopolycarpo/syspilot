//! What the views show, derived from what the service reports.
//!
//! Everything here is plain data and pure functions, so the wording and the
//! state mapping are tested without a window.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use syspilot_proto::catalog::{Catalog, Category, Choice, Level, Reboot, Tweak};
use syspilot_proto::message::{
    ActionState, DriverState, EntryStatus, Failure, FanAvailability, FanChannelStatus, FanPhase,
    FanProblem, FanReadOnly, FanStatus, FanStep, Feature, FeatureProblem, HistoryEvent,
    HistoryKind, Inapplicable, Keep, MMAGENT_HISTORY_ID, POWER_HISTORY_ID, REGION_HISTORY_ID,
    Request, ServiceStatus, StatusProblem, SystemError, SystemErrorKind, SystemInfo, UpdateState,
    UpdateStatus, tuning_history_device,
};
use syspilot_proto::mmagent::MmAgentProblem;
use syspilot_proto::profile::{CurvePoint, CustomAction, Profile, UpdateMode};
use syspilot_proto::region::RegionProblem;
use syspilot_proto::sensor::{DeviceClass, Sample, SensorInfo, SensorKind, SensorList};
use syspilot_proto::tuning::{
    CONTESTED_TEXT, HELD_MOVED_TEXT, HELD_TEXT, TuningControl, TuningDevice, TuningKind,
    TuningSetting, TuningState, TuningUnit,
};
use syspilot_text::{Language, Text};

use crate::widgets::{CARD_BORDER, CARD_PADDING, GAP_MEDIUM, PAGE_MAX_WIDTH, PAGE_PADDING};

pub mod history;
pub mod mmagent;
pub mod power;
pub mod refusal;
pub mod region;
pub mod sensor_names;

/// Samples kept per sensor for the small trend lines: one minute.
pub const TREND_LEN: usize = 60;

/// Seconds averaged into one point of a trend line. Every changed point
/// redraws a line segment, so a chart that only changes when a whole
/// bucket is complete costs about a quarter of one that moves each second.
pub const CHART_BUCKET: usize = 2;

/// Points on a trend line.
pub const CHART_POINTS: usize = TREND_LEN / CHART_BUCKET;

/// Everything read from the service in one refresh.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    /// Whether the service treats this app as an elevated administrator.
    pub elevated: bool,
    /// Service, driver and feature status. `None` until
    /// [`Self::hardware_loaded`].
    pub status: Option<ServiceStatus>,
    /// The built-in tweaks. Shared: the catalog is compiled into the service
    /// and does not change while it runs, so each load hands out the copy
    /// the first one fetched.
    pub catalog: Arc<Catalog>,
    /// State of every tweak and custom action.
    pub states: Vec<EntryStatus>,
    /// The stored profile. Only readable when elevated.
    pub profile: Option<Profile>,
    /// Recent enforcement events. Only readable when elevated.
    pub history: Vec<HistoryEvent>,
    /// Sensor metadata. Empty until [`Self::hardware_loaded`].
    pub sensors: SensorList,
    /// Hardware and software inventory. Empty until [`Self::hardware_loaded`].
    pub system: SystemInfo,
}

/// What the service answers once its sensor worker has looked at the machine:
/// the part of a load that can take a second or more.
#[derive(Debug, Clone, PartialEq)]
pub struct Hardware {
    /// Service, driver and feature status.
    pub status: ServiceStatus,
    /// Hardware and software inventory.
    pub system: SystemInfo,
    /// Sensor metadata.
    pub sensors: SensorList,
}

impl Snapshot {
    /// Whether [`Self::status`], [`Self::system`] and [`Self::sensors`] are
    /// the service's answers. The service answers those three when its sensor
    /// worker has looked at the machine, which took 1.2 s where this was
    /// measured, and the rest is ready long before. A load delivers them apart
    /// from the rest (decision 69). A page that shows them says so while this
    /// is `false`, and not that there are none.
    pub fn hardware_loaded(&self) -> bool {
        self.status.is_some()
    }

    /// This snapshot with the part that waits for the worker in it.
    pub fn with_hardware(self, hardware: Hardware) -> Self {
        let Hardware { status, system, sensors } = hardware;
        Self { status: Some(status), system, sensors, ..self }
    }

    /// The part of this snapshot that waits for the worker, if it has it.
    pub fn hardware(&self) -> Option<Hardware> {
        let status = self.status.clone()?;
        Some(Hardware { status, system: self.system.clone(), sensors: self.sensors.clone() })
    }

    /// This snapshot, which a load has just answered, put over `previous`.
    ///
    /// A load that asks for the part that waits for the worker apart from the
    /// rest (decision 69) may have had it answered first; what `previous`
    /// holds of it is then kept. Otherwise the snapshot comes as it is: it has
    /// that part, or the part is still on its way.
    pub fn over(self, previous: Self) -> Self {
        let Self { status, system, sensors, .. } = previous;
        match status {
            Some(status) if !self.hardware_loaded() => {
                self.with_hardware(Hardware { status, system, sensors })
            }
            _ => self,
        }
    }

    /// This snapshot as it stands while the service is out of reach: what it
    /// holds of the part that waits for the worker belongs to a service that
    /// may be gone, and the next load asks for it again apart from the rest.
    pub fn without_hardware(self) -> Self {
        Self { status: None, system: SystemInfo::default(), sensors: SensorList::default(), ..self }
    }

    /// The custom action with this ID. `None` when there is none, and when
    /// the profile isn't readable (not elevated).
    pub fn custom_action(&self, id: &str) -> Option<&CustomAction> {
        self.profile.iter().flat_map(|profile| &profile.custom).find(|custom| custom.id == id)
    }
}

/// Whether the app has data to show.
#[derive(Debug, Clone, PartialEq)]
pub enum Link {
    /// First load in progress.
    Connecting,
    /// Connected; the snapshot is current.
    Ready,
    /// The service is not installed or not started.
    NotRunning,
    /// Something else went wrong; the failure says what, in the language
    /// the page is drawn in.
    Failed(crate::backend::Failure),
}

/// What a page says in place of the sensors while the service is still
/// listing them (decision 69).
pub const SENSORS_LOADING: &str = "Loading the sensors…";

/// Localized text shown in place of the sensors while the service is still
/// listing them.
pub fn sensors_loading(language: Language) -> &'static str {
    language.pick(Text {
        en: SENSORS_LOADING,
        pt_br: "Carregando os sensores…",
        es: "Cargando los sensores…",
        fr: "Chargement des capteurs…",
    })
}

/// What a page that needs the service's hardware answers says in place of its
/// content while they are on their way (decision 69).
pub const HARDWARE_LOADING: &str = "Loading from the service…";

/// Localized text shown while the service's hardware answers are on their way.
pub fn hardware_loading(language: Language) -> &'static str {
    language.pick(Text {
        en: HARDWARE_LOADING,
        pt_br: "Carregando do serviço…",
        es: "Cargando desde el servicio…",
        fr: "Chargement depuis le service…",
    })
}

/// Which answers of the load under way are still out.
///
/// A load asks for the hardware answers apart from the rest while the app
/// doesn't have them (decision 69), so it ends when both parts are in, and the
/// next one may not start before. An answer that comes after another one
/// failed still counts: it is the load's own, and the one of the next must not
/// be taken for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoadProgress {
    /// The snapshot, or the part of it that doesn't wait for the worker.
    snapshot_out: bool,
    /// The hardware answers, asked for apart from the snapshot.
    hardware_out: bool,
    /// An answer failed.
    failed: bool,
}

impl LoadProgress {
    /// A load that asks for everything in one request.
    pub fn whole() -> Self {
        Self { snapshot_out: true, ..Self::default() }
    }

    /// A load that asks for the hardware answers apart from the rest.
    pub fn in_two_parts() -> Self {
        Self { snapshot_out: true, hardware_out: true, failed: false }
    }

    /// Whether an answer is still out.
    pub fn running(self) -> bool {
        self.snapshot_out || self.hardware_out
    }

    /// Whether an answer of this load failed.
    pub fn failed(self) -> bool {
        self.failed
    }

    /// Whether the load ended and every answer was good.
    pub fn succeeded(self) -> bool {
        !self.running() && !self.failed
    }

    /// The snapshot, or its first part, came back.
    pub fn snapshot_in(&mut self, answered: bool) {
        self.snapshot_out = false;
        self.failed |= !answered;
    }

    /// The hardware answers came back.
    pub fn hardware_in(&mut self, answered: bool) {
        self.hardware_out = false;
        self.failed |= !answered;
    }
}

/// How much of the product is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ViewLevel {
    /// Common options in plain language.
    Simple,
    /// Everything, with technical detail.
    Advanced,
}

/// The check box that switches to [`ViewLevel::Advanced`], in the title bar
/// and in Settings, and the button of the question that comes before it.
pub const SHOW_ADVANCED: &str = "Show advanced settings";

/// Localized label of the check box that switches to [`ViewLevel::Advanced`].
pub fn show_advanced(language: Language) -> &'static str {
    language.pick(Text {
        en: SHOW_ADVANCED,
        pt_br: "Mostrar configurações avançadas",
        es: "Mostrar configuración avanzada",
        fr: "Afficher les paramètres avancés",
    })
}

/// The badge of an entry, a tuning device, a power setting or a history line
/// that something keeps changing. The service, the protocol and the command
/// line call the state "contested"; that is a developer's word, not a user's.
pub const KEEPS_CHANGING: &str = "Keeps changing";

/// Localized [`KEEPS_CHANGING`] badge.
pub fn keeps_changing(language: Language) -> &'static str {
    language.pick(Text {
        en: KEEPS_CHANGING,
        pt_br: "Muda sozinho",
        es: "Sigue cambiando",
        fr: "Change sans cesse",
    })
}

/// Client width of the window, in device-independent pixels, under which the
/// rows that put a list or a slider beside their title put it under the title
/// instead.
///
/// A row gets less than the window: the page and the card take 106 px for
/// their padding, and the navigation pane 48 px from 641 px up, or 320 px
/// from 1008 px up. The widest row, a Power setting with a list per power
/// source, needs 436 px for the lists and the space around them, and about
/// 160 px for its title; with the narrow pane that is a window of 750 px.
/// Measured at 720 px the title gets 130 px and wraps on every second word;
/// at 1008 px, where the wide pane comes in, 146 px.
pub const NARROW_BELOW: f64 = 760.0;

/// Whether a window `width` wide gets the narrow layout of rows.
pub fn is_narrow(width: f64) -> bool {
    width < NARROW_BELOW
}

/// The width the window opens at (`client_size` in the app's view), which the
/// app assumes until the first resize is reported.
pub const OPENING_WIDTH: f64 = 1180.0;

/// The least client width of the window, in device-independent pixels.
///
/// Pages were laid out down to this width and not below it. At 440 px every
/// page but Sensors held; at 400 px the figures of Home clipped, and at 360 px
/// the check box in the title bar ran under the caption buttons. 500 px leaves
/// 60 px over the first of those.
pub const MIN_WINDOW_WIDTH: f64 = 500.0;

/// The least client height of the window, in device-independent pixels: the
/// title bar and a few rows of a page, which scrolls.
pub const MIN_WINDOW_HEIGHT: f64 = 400.0;

/// The width of a page's column of content in a window `window` wide: the
/// window less the navigation pane (hidden below 641 px, 48 px up to
/// 1008 px, 320 px from there), up to [`PAGE_MAX_WIDTH`], with the page's
/// space at both sides taken off.
pub fn page_content_width(window: f64) -> f64 {
    let pane = if window >= 1008.0 {
        320.0
    } else if window >= 641.0 {
        48.0
    } else {
        0.0
    };
    (window - pane - 2.0 * PAGE_PADDING).clamp(0.0, PAGE_MAX_WIDTH)
}

/// The width a card leaves for what is in it, in a page column `content` wide:
/// the column less the padding and the border at both sides.
///
/// Content that takes a width of its own (a box of the custom action form) has
/// to take this and not the padding alone: it ended 2 px past the padding edge
/// of the card, at the border's thickness twice.
pub fn card_inner_width(content: f64) -> f64 {
    (content - 2.0 * (CARD_PADDING + CARD_BORDER)).max(0.0)
}

/// The least width a reading tile on the Home page gets, with its sparkline.
pub const READING_TILE_MIN: f64 = 224.0;

/// The least width a category tile on the Home page gets: the width the tiles
/// had when they were all 310 px wide, which leaves their description 254 px.
pub const CATEGORY_TILE_MIN: f64 = 310.0;

/// How tiles share a row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileLayout {
    /// Tiles in a row, as many as fit up to the number of tiles.
    pub columns: usize,
    /// The width of one tile.
    pub tile_width: f64,
}

/// Lays `count` tiles out in a row `content` wide with `gap` between them:
/// as many to a row as keep each at `least` or more, and the row shared out
/// evenly, so the tiles reach the cards above them.
fn tile_layout(content: f64, count: usize, gap: f64, least: f64) -> TileLayout {
    let fit = ((content + gap) / (least + gap)).floor().max(1.0) as usize;
    let columns = fit.min(count.max(1));
    let tile_width = (content - gap * (columns - 1) as f64) / columns as f64;
    TileLayout { columns, tile_width }
}

/// The layout of the "Right now" tiles: see [`READING_TILE_MIN`].
pub fn reading_tiles(content: f64, count: usize, gap: f64) -> TileLayout {
    tile_layout(content, count, gap, READING_TILE_MIN)
}

/// The layout of the category tiles under "Tweaks": see [`CATEGORY_TILE_MIN`].
///
/// A tile is as tall as its text needs and the tiles of a row are as tall as
/// the tallest, which fixed sizes can't give: the count under the description
/// was cut off, as a description of two lines and the count don't fit 100 px.
pub fn category_tiles(content: f64, count: usize, gap: f64) -> TileLayout {
    tile_layout(content, count, gap, CATEGORY_TILE_MIN)
}

/// Width and height of the chart in a row of the Sensors page. It is drawn in
/// pixels, so the row has to leave it this much.
pub const SENSOR_CHART: (f64, f64) = (180.0, 28.0);

/// Width of the column of a Sensors row that holds the reading.
pub const SENSOR_VALUE_COLUMN: f64 = 96.0;

/// Width of the column of a Sensors row that holds the range, at the Advanced
/// level: room for `4.30 GHz to 4.90 GHz` and `512 KB/s to 12.3 MB/s`.
pub const SENSOR_RANGE_COLUMN: f64 = 150.0;

/// Width of the column that holds the reading and, under it, the range, in a
/// Sensors row of two lines. The widest range in `--demo`, `4.47 GHz to
/// 4.86 GHz`, measures 114 px, which leaves 16 px of room.
pub const SENSOR_STACKED_COLUMN: f64 = 130.0;

/// Width of the button that hides a reading, at the Advanced level, as the
/// toolkit lays it out (measured in `--demo` with UI Automation).
pub const SENSOR_HIDE_COLUMN: f64 = 44.0;

/// The least width the name of a reading gets in a Sensors row laid out in one
/// line. Its key, such as `cpu.package.power`, is one word of 111 px, which
/// the row breaks by letter when the column is narrower; the rest is room for
/// a longer one.
pub const SENSOR_NAME_MIN: f64 = 160.0;

/// Whether a row of the Sensors page, in a page column `content` wide, goes in
/// two lines: the name and the reading above the chart and the range.
///
/// In one line the chart, the reading and, at the Advanced level, the range
/// and the hide button keep their widths, and the name gets the rest: 16 px in
/// a column of 568 px (a window of 640 px), where it broke by letter. The row
/// stacks when the name would get less than [`SENSOR_NAME_MIN`]: in a column
/// under 712 px at the Advanced level, under 518 px at the Simple one.
///
/// It goes by the column and not by [`is_narrow`]: the open pane (from 1008 px)
/// takes 320 px of the window, so a window that is not narrow can have a
/// column of 616 px.
pub fn sensor_row_stacks(content: f64, advanced: bool) -> bool {
    // Five columns, so four gaps, at both levels: the range's column is empty
    // at the Simple level, not gone.
    let gaps = 4.0 * GAP_MEDIUM;
    let others = SENSOR_CHART.0
        + SENSOR_VALUE_COLUMN
        + if advanced { SENSOR_RANGE_COLUMN + SENSOR_HIDE_COLUMN } else { 0.0 };
    card_inner_width(content) < SENSOR_NAME_MIN + others + gaps
}

/// Colour meaning of a badge or figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// No judgement.
    Neutral,
    /// As intended.
    Good,
    /// Needs a look.
    Caution,
    /// Wrong or refused.
    Bad,
}

/// A short state label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    /// Text, from the glossary in `docs/ui-glossary.md`.
    pub text: &'static str,
    /// Colour meaning.
    pub tone: Tone,
}

const fn badge(text: &'static str, tone: Tone) -> Option<Badge> {
    Some(Badge { text, tone })
}

/// The badge for an entry. `None` means nothing worth saying (off, and the
/// system is in its usual state).
pub fn entry_badge(status: &EntryStatus, audit: bool, language: Language) -> Option<Badge> {
    let not_applied_yet = Text {
        en: "Not applied yet",
        pt_br: "Ainda não aplicado",
        es: "Aún no aplicado",
        fr: "Pas encore appliqué",
    };
    match (&status.state, status.enabled, audit) {
        // On, and waiting for an entry it requires or for another choice:
        // nothing about this Windows keeps it from applying.
        (
            ActionState::NotApplicable {
                reason: Inapplicable::RequirementOff { .. } | Inapplicable::ChoiceMissing { .. },
            },
            _,
            _,
        ) => badge(language.pick(not_applied_yet), Tone::Caution),
        (ActionState::NotApplicable { .. }, _, _) => badge(
            language.pick(Text {
                en: "Not available",
                pt_br: "Indisponível",
                es: "No disponible",
                fr: "Non disponible",
            }),
            Tone::Neutral,
        ),
        (ActionState::Compliant, _, true) => badge(
            language.pick(Text { en: "Passed", pt_br: "Aprovada", es: "Correcto", fr: "Réussie" }),
            Tone::Good,
        ),
        (ActionState::Different, _, true) => badge(
            language.pick(Text {
                en: "Needs attention",
                pt_br: "Requer atenção",
                es: "Requiere atención",
                fr: "Demande votre attention",
            }),
            Tone::Caution,
        ),
        (_, _, true) => badge(
            language.pick(Text {
                en: "Can't check",
                pt_br: "Não foi possível verificar",
                es: "No se puede comprobar",
                fr: "Vérification impossible",
            }),
            Tone::Neutral,
        ),
        (ActionState::Compliant, true, _) => badge(
            language.pick(Text {
                en: "Applied",
                pt_br: "Aplicado",
                es: "Aplicado",
                fr: "Appliqué",
            }),
            Tone::Good,
        ),
        (ActionState::Compliant, false, _) => badge(
            language.pick(Text {
                en: "Already set",
                pt_br: "Já definido",
                es: "Ya establecido",
                fr: "Déjà défini",
            }),
            Tone::Neutral,
        ),
        (_, false, _) => None,
        (ActionState::Different, true, _) => badge(language.pick(not_applied_yet), Tone::Caution),
        (ActionState::Contested { .. }, true, _) => badge(keeps_changing(language), Tone::Caution),
        (ActionState::NotEnforceable { .. }, true, _) => badge(
            language.pick(Text {
                en: "Blocked by Windows",
                pt_br: "Bloqueado pelo Windows",
                es: "Bloqueado por Windows",
                fr: "Bloqué par Windows",
            }),
            Tone::Bad,
        ),
        (ActionState::Unknown, true, _) => badge(
            language.pick(Text {
                en: "Can't check",
                pt_br: "Não foi possível verificar",
                es: "No se puede comprobar",
                fr: "Vérification impossible",
            }),
            Tone::Neutral,
        ),
        (ActionState::Failed { .. }, true, _) => badge(
            language.pick(Text { en: "Failed", pt_br: "Falhou", es: "Error", fr: "Échec" }),
            Tone::Bad,
        ),
    }
}

/// A sentence explaining a state that needs explaining.
pub fn entry_note(status: &EntryStatus, language: Language) -> Option<String> {
    match &status.state {
        ActionState::Contested { retry_in_secs } => {
            let wait = syspilot_text::format::duration(language, u64::from(*retry_in_secs));
            Some(match language {
                Language::English => format!(
                    "Something else keeps changing this setting. SysPilot stopped restoring it and will try again in {wait}."
                ),
                Language::PortugueseBrazil => format!(
                    "Algo continua alterando esta configuração. O SysPilot parou de restaurá-la e tentará novamente em {wait}."
                ),
                Language::Spanish => format!("Algo más sigue cambiando esta configuración. SysPilot dejó de restaurarla y lo volverá a intentar en {wait}."),
                Language::French => format!("Autre chose modifie sans cesse ce paramètre. SysPilot a cessé de le rétablir et réessaiera dans {wait}."),
            })
        }
        ActionState::NotEnforceable { reason } => {
            let lead = language.pick(Text {
                en: "Windows doesn't allow this change.",
                pt_br: "O Windows não permite esta alteração.",
                es: "Windows no permite este cambio.",
                fr: "Windows n'autorise pas cette modification.",
            });
            Some(match windows_words(reason, language, SYSTEM_MESSAGES.get().copied()) {
                Some(words) => format!("{lead} {words}"),
                None => lead.to_owned(),
            })
        }
        ActionState::NotApplicable { reason } => Some(inapplicable_text(reason, language)),
        ActionState::Failed { error } => {
            let lead = language.pick(Text {
                en: "This couldn't be applied.",
                pt_br: "Não foi possível aplicar.",
                es: "No se pudo aplicar.",
                fr: "Cela n'a pas pu être appliqué.",
            });
            Some(format!("{lead} {}", failure_text(error, language)))
        }
        ActionState::Unknown if status.enabled => Some(
            language
                .pick(Text {
                    en: "It is turned on, but its current state can't be read right now (for per-user settings, this is normal until that user signs in).",
                    pt_br: "Está ativado, mas o estado atual não pode ser lido agora (para configurações por usuário, isso é normal até que o usuário entre).",
                    es: "Está activado, pero su estado actual no se puede leer ahora (en la configuración por usuario, esto es normal hasta que ese usuario inicie sesión).",
                    fr: "Il est activé, mais son état actuel ne peut pas être lu pour l'instant (pour les paramètres propres à un utilisateur, c'est normal tant que cet utilisateur ne s'est pas connecté).",
                })
                .to_owned(),
        ),
        _ => None,
    }
}

/// `lead`, then the technical `detail` as a sentence of its own when there
/// is one.
pub(crate) fn with_detail(lead: impl Into<String>, detail: &str) -> String {
    let lead = lead.into();
    if detail.trim().is_empty() { lead } else { format!("{lead} {}", sentence(detail)) }
}

/// Why an entry has nothing to do on this PC, as a sentence in `language`.
pub fn inapplicable_text(reason: &Inapplicable, language: Language) -> String {
    match (reason, language) {
        (Inapplicable::ServiceMissing { service }, Language::English) => {
            format!("The {service} service isn't installed on this PC.")
        }
        (Inapplicable::ServiceMissing { service }, Language::PortugueseBrazil) => {
            format!("O serviço {service} não está instalado neste PC.")
        }
        (Inapplicable::ServiceMissing { service }, Language::Spanish) => {
            format!("El servicio {service} no está instalado en este PC.")
        }
        (Inapplicable::ServiceMissing { service }, Language::French) => {
            format!("Le service {service} n'est pas installé sur ce PC.")
        }
        (Inapplicable::BootDriver { service }, Language::English) => {
            format!("{service} is a driver Windows starts at boot, so SysPilot leaves it alone.")
        }
        (Inapplicable::BootDriver { service }, Language::PortugueseBrazil) => format!(
            "{service} é um driver que o Windows carrega durante a inicialização, então o SysPilot não mexe nele."
        ),
        (Inapplicable::BootDriver { service }, Language::Spanish) => format!(
            "{service} es un controlador que Windows inicia al arrancar, así que SysPilot no lo toca."
        ),
        (Inapplicable::BootDriver { service }, Language::French) => format!(
            "{service} est un pilote que Windows lance au démarrage, SysPilot n'y touche donc pas."
        ),
        (Inapplicable::NoPlanHasSetting, _) => language
            .pick(Text {
                en: "No power plan on this PC has this setting.",
                pt_br: "Nenhum plano de energia deste PC tem esta configuração.",
                es: "Ningún plan de energía de este PC tiene esta configuración.",
                fr: "Aucun mode de gestion de l'alimentation de ce PC n'a ce paramètre.",
            })
            .to_owned(),
        (Inapplicable::NeedsBuild { min, current }, Language::English) => {
            format!("This needs Windows build {min} or later. This PC has build {current}.")
        }
        (Inapplicable::NeedsBuild { min, current }, Language::PortugueseBrazil) => format!(
            "Isto precisa da compilação {min} do Windows ou mais recente. Este PC tem a compilação {current}."
        ),
        (Inapplicable::NeedsBuild { min, current }, Language::Spanish) => format!(
            "Esto necesita la compilación {min} de Windows o una posterior. Este PC tiene la compilación {current}."
        ),
        (Inapplicable::NeedsBuild { min, current }, Language::French) => format!(
            "Ceci nécessite la build {min} de Windows ou une version ultérieure. Ce PC a la build {current}."
        ),
        (Inapplicable::RequirementOff { id, title }, _) => {
            let title = refusal::entry_title(id, title, language);
            match language {
                Language::English => {
                    format!("This does nothing until {title} is on, so SysPilot hasn't applied it.")
                }
                Language::PortugueseBrazil => format!(
                    "Isto não tem efeito até que {title} esteja ativado, então o SysPilot não o aplicou."
                ),
                Language::Spanish => format!(
                    "Esto no tiene efecto hasta que {title} esté activado, así que SysPilot no lo aplicó."
                ),
                Language::French => format!(
                    "Ceci n'a aucun effet tant que {title} n'est pas activé, SysPilot ne l'a donc pas appliqué."
                ),
            }
        }
        (Inapplicable::ChoiceMissing { choice }, Language::English) => format!(
            "This version of SysPilot doesn't have the choice {choice}, so nothing is applied. Pick another one."
        ),
        (Inapplicable::ChoiceMissing { choice }, Language::PortugueseBrazil) => format!(
            "Esta versão do SysPilot não tem a opção {choice}, então nada é aplicado. Escolha outra."
        ),
        (Inapplicable::ChoiceMissing { choice }, Language::Spanish) => format!(
            "Esta versión de SysPilot no tiene la opción {choice}, así que no se aplica nada. Elige otra."
        ),
        (Inapplicable::ChoiceMissing { choice }, Language::French) => format!(
            "Cette version de SysPilot n'a pas le choix {choice}, rien n'est donc appliqué. Choisissez-en un autre."
        ),
    }
}

/// `text` as a sentence: a capital first letter and a full stop at the end.
pub(crate) fn sentence(text: &str) -> String {
    let mut characters = text.trim().chars();
    let Some(first) = characters.next() else { return String::new() };
    let mut out: String = first.to_uppercase().chain(characters).collect();
    if !ends_a_sentence(&out) {
        out.push('.');
    }
    out
}

/// Whether `text` already ends a sentence: with its own mark, or with a
/// bracket after one, as Windows ends an error with its code ("Access is
/// denied. (0x80070005)"), where one more full stop would dangle.
fn ends_a_sentence(text: &str) -> bool {
    const MARKS: [char; 3] = ['.', '!', '?'];
    if text.ends_with(MARKS) {
        return true;
    }
    text.ends_with(')')
        && text.rfind('(').is_some_and(|open| text[..open].trim_end().ends_with(MARKS))
}

/// What the Simple level says of the `count` readings the user hid.
pub fn hidden_readings_note(count: usize, language: Language) -> String {
    match language {
        Language::English if count == 1 => {
            "1 hidden reading can be shown again at the Advanced level.".to_owned()
        }
        Language::English => {
            format!("{count} hidden readings can be shown again at the Advanced level.")
        }
        Language::PortugueseBrazil if count == 1 => {
            "1 leitura oculta pode ser exibida novamente no nível Avançado.".to_owned()
        }
        Language::PortugueseBrazil => {
            format!("{count} leituras ocultas podem ser exibidas novamente no nível Avançado.")
        }
        Language::Spanish if count == 1 => {
            "1 lectura oculta se puede volver a mostrar en el nivel Avanzado.".to_owned()
        }
        Language::Spanish => {
            format!("{count} lecturas ocultas se pueden volver a mostrar en el nivel Avanzado.")
        }
        Language::French if count <= 1 => {
            format!("{count} mesure masquée peut être affichée de nouveau au niveau Avancé.")
        }
        Language::French => {
            format!("{count} mesures masquées peuvent être affichées de nouveau au niveau Avancé.")
        }
    }
}

/// What the Simple level says of a device's `count` readings it leaves out.
pub fn more_readings_note(count: usize, language: Language) -> String {
    match language {
        Language::English if count == 1 => {
            "1 more reading is listed at the Advanced level.".to_owned()
        }
        Language::English => format!("{count} more readings are listed at the Advanced level."),
        Language::PortugueseBrazil if count == 1 => {
            "Mais 1 leitura aparece no nível Avançado.".to_owned()
        }
        Language::PortugueseBrazil => {
            format!("Mais {count} leituras aparecem no nível Avançado.")
        }
        Language::Spanish if count == 1 => "1 lectura más aparece en el nivel Avanzado.".to_owned(),
        Language::Spanish => format!("{count} lecturas más aparecen en el nivel Avanzado."),
        Language::French if count <= 1 => {
            format!("{count} mesure de plus figure au niveau Avancé.")
        }
        Language::French => format!("{count} mesures de plus figurent au niveau Avancé."),
    }
}

/// Name of an update mode in its selector.
pub fn update_mode_name(mode: UpdateMode, language: Language) -> &'static str {
    match mode {
        UpdateMode::Off => language.pick(Text {
            en: "Don't check for updates",
            pt_br: "Não verificar atualizações",
            es: "No buscar actualizaciones",
            fr: "Ne pas rechercher de mises à jour",
        }),
        UpdateMode::Notify => language.pick(Text {
            en: "Tell me about updates",
            pt_br: "Avisar sobre atualizações",
            es: "Avisarme de las actualizaciones",
            fr: "M'avertir des mises à jour",
        }),
        UpdateMode::Automatic => language.pick(Text {
            en: "Install updates automatically",
            pt_br: "Instalar atualizações automaticamente",
            es: "Instalar actualizaciones automáticamente",
            fr: "Installer les mises à jour automatiquement",
        }),
    }
}

/// What an update mode does, in a sentence.
pub fn update_mode_detail(mode: UpdateMode, language: Language) -> &'static str {
    match mode {
        UpdateMode::Off => language.pick(Text {
            en: "SysPilot never checks for a new version and never mentions one.",
            pt_br: "O SysPilot nunca verifica se há uma nova versão e nunca avisa sobre atualizações.",
            es: "SysPilot nunca busca una nueva versión ni la menciona.",
            fr: "SysPilot ne recherche jamais de nouvelle version et n'en parle jamais.",
        }),
        UpdateMode::Notify => language.pick(Text {
            en: "SysPilot checks once a day and tells you when there is a new version. You decide when to install it.",
            pt_br: "O SysPilot verifica uma vez por dia e avisa quando há uma nova versão. Você decide quando instalar.",
            es: "SysPilot comprueba una vez al día y te avisa cuando hay una nueva versión. Tú decides cuándo instalarla.",
            fr: "SysPilot vérifie une fois par jour et vous avertit quand une nouvelle version est disponible. Vous décidez quand l'installer.",
        }),
        UpdateMode::Automatic => language.pick(Text {
            en: "SysPilot checks once a day and installs a new version by itself while this window is closed.",
            pt_br: "O SysPilot verifica uma vez por dia e instala uma nova versão sozinho enquanto esta janela estiver fechada.",
            es: "SysPilot comprueba una vez al día e instala una nueva versión por sí solo mientras esta ventana está cerrada.",
            fr: "SysPilot vérifie une fois par jour et installe une nouvelle version de lui-même pendant que cette fenêtre est fermée.",
        }),
    }
}

/// What the app says while a new version is being put in place.
fn update_installing(language: Language) -> &'static str {
    language.pick(Text {
        en: "Installing the new version of SysPilot. This window closes when it is ready; open SysPilot again afterward.",
        pt_br: "Instalando a nova versão do SysPilot. Esta janela será fechada quando estiver pronta; abra o SysPilot novamente depois.",
        es: "Instalando la nueva versión de SysPilot. Esta ventana se cierra cuando esté lista; después tendrás que volver a abrir SysPilot.",
        fr: "Installation de la nouvelle version de SysPilot. Cette fenêtre se ferme quand la nouvelle version est prête\u{a0}; rouvrez ensuite SysPilot.",
    })
}

/// Where updates stand, for the Settings page. `now_unix` is the current
/// time, for "last checked".
pub fn update_text(update: &UpdateStatus, now_unix: u64, language: Language) -> (String, Tone) {
    match &update.state {
        UpdateState::Unavailable => (
            language
                .pick(Text {
                    en: "This copy of SysPilot doesn't update itself. An installed release does.",
                    pt_br: "Esta cópia do SysPilot não se atualiza sozinha. Uma versão instalada se atualiza.",
                    es: "Esta copia de SysPilot no se actualiza sola. Una versión instalada sí lo hace.",
                    fr: "Cette copie de SysPilot ne se met pas à jour d'elle-même. Une version installée le fait.",
                })
                .to_owned(),
            Tone::Neutral,
        ),
        UpdateState::Idle => match update.checked_unix {
            Some(checked) => {
                (syspilot_text::format::up_to_date_checked(language, now_unix, checked), Tone::Good)
            }
            None if update.mode == UpdateMode::Off => (
                language
                    .pick(Text {
                        en: "SysPilot isn't checking for updates.",
                        pt_br: "O SysPilot não está verificando atualizações.",
                        es: "SysPilot no está buscando actualizaciones.",
                        fr: "SysPilot ne recherche pas de mises à jour.",
                    })
                    .to_owned(),
                Tone::Neutral,
            ),
            None => (
                language
                    .pick(Text {
                        en: "SysPilot hasn't checked for updates yet. It does a few minutes after the PC starts.",
                        pt_br: "O SysPilot ainda não verificou se há atualizações. Ele faz isso alguns minutos após o PC iniciar.",
                        es: "SysPilot aún no ha buscado actualizaciones. Lo hace unos minutos después de que se inicia el PC.",
                        fr: "SysPilot n'a pas encore recherché de mises à jour. Il le fait quelques minutes après le démarrage du PC.",
                    })
                    .to_owned(),
                Tone::Neutral,
            ),
        },
        UpdateState::Checking => (
            language
                .pick(Text {
                    en: "Checking for a new version.",
                    pt_br: "Verificando se há uma nova versão.",
                    es: "Buscando una nueva versión.",
                    fr: "Recherche d'une nouvelle version.",
                })
                .to_owned(),
            Tone::Neutral,
        ),
        UpdateState::Available { version } => (
            match language {
                Language::English => format!("SysPilot {version} is available."),
                Language::PortugueseBrazil => format!("O SysPilot {version} está disponível."),
                Language::Spanish => format!("SysPilot {version} está disponible."),
                Language::French => format!("SysPilot {version} est disponible."),
            },
            Tone::Caution,
        ),
        UpdateState::Installing => (update_installing(language).to_owned(), Tone::Neutral),
        UpdateState::Failed { reason } => (
            {
                let reason = syspilot_text::update::failure_text(language, reason);
                match language {
                    Language::English => format!("The last update didn't work. {reason}"),
                    Language::PortugueseBrazil => format!("A última atualização falhou. {reason}"),
                    Language::Spanish => format!("La última actualización no funcionó. {reason}"),
                    Language::French => {
                        format!("La dernière mise à jour n'a pas fonctionné. {reason}")
                    }
                }
            },
            Tone::Bad,
        ),
    }
}

/// The message shown on every page while a new version waits or is being
/// installed, and whether it comes with the offer to install now. `None`
/// when there is nothing to say, which is always the case with updates off:
/// the service then forgets what it found.
pub fn update_banner(update: &UpdateStatus, language: Language) -> Option<(String, bool)> {
    match &update.state {
        UpdateState::Available { version } if update.mode == UpdateMode::Automatic => Some((
            match language {
                Language::English => format!(
                    "SysPilot {version} is ready and will be installed when you close this window."
                ),
                Language::PortugueseBrazil => format!(
                    "O SysPilot {version} está pronto e será instalado quando você fechar esta janela."
                ),
                Language::Spanish => format!(
                    "SysPilot {version} está listo y se instalará cuando cierres esta ventana."
                ),
                Language::French => format!(
                    "SysPilot {version} est prêt et sera installé quand vous fermerez cette fenêtre."
                ),
            },
            true,
        )),
        UpdateState::Available { version } => Some((
            match language {
                Language::English => format!("SysPilot {version} is available."),
                Language::PortugueseBrazil => format!("O SysPilot {version} está disponível."),
                Language::Spanish => format!("SysPilot {version} está disponible."),
                Language::French => format!("SysPilot {version} est disponible."),
            },
            true,
        )),
        UpdateState::Installing => Some((update_installing(language).to_owned(), false)),
        _ => None,
    }
}

/// Display name of a category.
pub fn category_name(category: Category, language: Language) -> &'static str {
    match category {
        Category::Performance => language.pick(Text {
            en: "Performance",
            pt_br: "Desempenho",
            es: "Rendimiento",
            fr: "Performances",
        }),
        Category::Power => {
            language
                .pick(Text { en: "Power", pt_br: "Energia", es: "Energía", fr: "Alimentation" })
        }
        Category::Privacy => language.pick(Text {
            en: "Privacy",
            pt_br: "Privacidade",
            es: "Privacidad",
            fr: "Confidentialité",
        }),
        Category::Security => language.pick(Text {
            en: "Security",
            pt_br: "Segurança",
            es: "Seguridad",
            fr: "Sécurité",
        }),
        Category::Reliability => language.pick(Text {
            en: "Reliability",
            pt_br: "Confiabilidade",
            es: "Fiabilidad",
            fr: "Fiabilité",
        }),
        Category::Other => language.pick(Text {
            en: "Look and feel",
            pt_br: "Aparência",
            es: "Apariencia",
            fr: "Apparence",
        }),
        Category::Edge => "Microsoft Edge",
        Category::Updates => "Windows Update",
        Category::Region => language.pick(Text {
            en: "Time and language",
            pt_br: "Hora e idioma",
            es: "Hora e idioma",
            fr: "Heure et langue",
        }),
    }
}

/// One line saying what a category is for.
pub fn category_blurb(category: Category, language: Language) -> &'static str {
    match category {
        Category::Performance => language.pick(Text {
            en: "Responsiveness, latency and background activity.",
            pt_br: "Agilidade, latência e atividade em segundo plano.",
            es: "Capacidad de respuesta, latencia y actividad en segundo plano.",
            fr: "Réactivité, latence et activité en arrière-plan.",
        }),
        Category::Power => language.pick(Text {
            en: "Power plans, sleep, hibernation and what the buttons do.",
            pt_br: "Planos de energia, suspensão, hibernação e ação dos botões.",
            es: "Planes de energía, suspensión, hibernación y lo que hacen los botones.",
            fr: "Modes de gestion de l'alimentation, veille, veille prolongée et rôle des boutons.",
        }),
        Category::Privacy => language.pick(Text {
            en: "What Windows sends to Microsoft and shares with apps.",
            pt_br: "O que o Windows envia à Microsoft e compartilha com aplicativos.",
            es: "Lo que Windows envía a Microsoft y comparte con las aplicaciones.",
            fr: "Ce que Windows envoie à Microsoft et partage avec les applications.",
        }),
        Category::Security => language.pick(Text {
            en: "Protections, what this PC exposes to attack, and checks of how it's set up.",
            pt_br: "Proteções, o que este PC expõe a ataques e verificações de como ele está configurado.",
            es: "Protecciones, lo que este PC expone a ataques y comprobaciones de cómo está configurado.",
            fr: "Protections, ce que ce PC expose aux attaques et vérifications de sa configuration.",
        }),
        Category::Reliability => language.pick(Text {
            en: "Recovery, disk space and long-term stability.",
            pt_br: "Recuperação, espaço em disco e estabilidade a longo prazo.",
            es: "Recuperación, espacio en disco y estabilidad a largo plazo.",
            fr: "Récupération, espace disque et stabilité à long terme.",
        }),
        Category::Updates => language.pick(Text {
            en: "When Windows updates arrive, what they include and when they restart the PC.",
            pt_br: "Quando as atualizações do Windows chegam, o que incluem e quando reiniciam o PC.",
            es: "Cuándo llegan las actualizaciones de Windows, qué incluyen y cuándo reinician el PC.",
            fr: "Quand les mises à jour de Windows arrivent, ce qu'elles contiennent et quand elles redémarrent le PC.",
        }),
        Category::Other => language.pick(Text {
            en: "How Windows looks and what it suggests.",
            pt_br: "A aparência do Windows e o que ele sugere.",
            es: "Cómo se ve Windows y lo que sugiere.",
            fr: "L'apparence de Windows et ce qu'il suggère.",
        }),
        Category::Edge => language.pick(Text {
            en: "How the Edge browser syncs, tracks, searches and runs.",
            pt_br: "Como o navegador Edge sincroniza, rastreia, pesquisa e funciona.",
            es: "Cómo el navegador Edge sincroniza, rastrea, busca y funciona.",
            fr: "Synchronisation, suivi, recherche et fonctionnement du navigateur Edge.",
        }),
        Category::Region => language.pick(Text {
            en: "The time zone, the clock, your languages, keyboards and formats, and spelling.",
            pt_br: "Fuso horário, relógio, idiomas, teclados, formatos e ortografia.",
            es: "La zona horaria, el reloj, tus idiomas, teclados y formatos, y la ortografía.",
            fr: "Le fuseau horaire, l'horloge, vos langues, claviers et formats, et l'orthographe.",
        }),
    }
}

/// Whether `tweak` is shown at `level`.
pub fn visible_at(tweak: &Tweak, level: ViewLevel) -> bool {
    level == ViewLevel::Advanced || tweak.level == Level::Simple
}

/// A tweak with its state, ready to draw.
#[derive(Debug, Clone, PartialEq)]
pub struct TweakRow {
    /// Entry ID.
    pub id: String,
    /// Headline.
    pub title: String,
    /// What the user will notice.
    pub summary: String,
    /// Heading it is listed under, empty for none.
    pub section: String,
    /// Whether it is turned on.
    pub enabled: bool,
    /// Whether the switch can be used at all.
    pub available: bool,
    /// Checks have no switch.
    pub audit: bool,
    /// State label.
    pub badge: Option<Badge>,
    /// Explanation of an unusual state.
    pub note: Option<String>,
    /// What must be on before this entry can be, while it is off and they
    /// are too: shown before the switch is touched.
    pub needs: Option<String>,
    /// How often it was restored after something changed it.
    pub restored: u32,
    /// The names of the choices it offers, in the catalog's order. Empty for
    /// an entry that is on or off, which has a switch instead of a list.
    pub choices: Vec<String>,
    /// What the choice that is kept does.
    pub effect: Option<String>,
}

/// What the Advanced level shows when a tweak's details are open. Apart
/// from [`TweakRow`] because most rows are never opened: it is built for
/// the open ones only (see [`tweak_details`]).
#[derive(Debug, Clone, PartialEq)]
pub struct TweakDetails {
    /// Extra facts, as label and value.
    pub facts: Vec<(&'static str, String)>,
    /// The settings it writes with their current values.
    pub settings: Vec<(String, String)>,
    /// Microsoft's documentation for it.
    pub source: String,
}

/// The state of each entry by ID. The first state of an ID wins, as with a
/// search of the list.
fn state_index(snapshot: &Snapshot) -> HashMap<&str, &EntryStatus> {
    let mut index = HashMap::with_capacity(snapshot.states.len());
    for status in &snapshot.states {
        index.entry(status.id.as_str()).or_insert(status);
    }
    index
}

/// Localized title of a built-in tweak.
pub fn tweak_title(tweak: &Tweak, language: Language) -> String {
    syspilot_text::catalog::tweak(language, &tweak.id)
        .map_or_else(|| tweak.title.clone(), |text| text.title.clone())
}

/// Localized summary of a built-in tweak.
pub fn tweak_summary(tweak: &Tweak, language: Language) -> String {
    syspilot_text::catalog::tweak(language, &tweak.id)
        .map_or_else(|| tweak.summary.clone(), |text| text.summary.clone())
}

/// Localized risk note of a built-in weakening tweak, if it carries one.
pub fn tweak_risk(tweak: &Tweak, language: Language) -> Option<String> {
    syspilot_text::catalog::tweak(language, &tweak.id)
        .and_then(|text| text.risk.clone())
        .or_else(|| tweak.risk.clone())
}

/// Localized side effects of a built-in tweak, empty when it lists none.
pub fn tweak_side_effects(tweak: &Tweak, language: Language) -> String {
    syspilot_text::catalog::tweak(language, &tweak.id)
        .and_then(|text| text.side_effects.clone())
        .unwrap_or_else(|| tweak.side_effects.clone())
}

/// The translation of `choice` of `tweak`, `None` in English.
fn choice_text(
    tweak: &Tweak,
    choice: &Choice,
    language: Language,
) -> Option<&'static syspilot_text::catalog::ChoiceText> {
    syspilot_text::catalog::tweak(language, &tweak.id)?.choices.get(&choice.key)
}

/// Localized name of a choice of a built-in tweak.
pub fn choice_label(tweak: &Tweak, choice: &Choice, language: Language) -> String {
    choice_text(tweak, choice, language)
        .map_or_else(|| choice.label.clone(), |text| text.label.clone())
}

/// Localized text on what a choice of a built-in tweak does.
pub fn choice_effect(tweak: &Tweak, choice: &Choice, language: Language) -> String {
    choice_text(tweak, choice, language)
        .map_or_else(|| choice.effect.clone(), |text| text.effect.clone())
}

/// Localized risk of a choice that weakens the PC, if it carries one.
pub fn choice_risk(tweak: &Tweak, choice: &Choice, language: Language) -> Option<String> {
    choice_text(tweak, choice, language)
        .and_then(|text| text.risk.clone())
        .or_else(|| choice.risk.clone())
}

/// The first line of a tweak's list of choices: nothing is kept, and what
/// was there before is put back.
pub fn leave_alone(language: Language) -> &'static str {
    language.pick(Text {
        en: "Leave alone",
        pt_br: "Não alterar",
        es: "No modificar",
        fr: "Ne pas modifier",
    })
}

/// What the line `index` of the list of `tweak`'s choices keeps: nothing for
/// the first one, then the choices in order. `None` past the end, and for a
/// list that lost its selection.
pub fn keep_at(tweak: &Tweak, index: Option<usize>) -> Option<Keep> {
    match index? {
        0 => Some(Keep::LeaveAlone),
        index => tweak.choices.get(index - 1).map(|choice| Keep::Choice(choice.key.clone())),
    }
}

/// The line of the list of `tweak`'s choices that stands for `choice`, the
/// key of what is kept; the first for `None`. No line for a choice this
/// catalog doesn't have.
pub fn choice_line(tweak: &Tweak, choice: Option<&str>) -> Option<usize> {
    let Some(key) = choice else { return Some(0) };
    tweak.choices.iter().position(|choice| choice.key == key).map(|index| index + 1)
}

/// Localized section heading for a catalog section name.
fn section_name(section: &str, language: Language) -> String {
    syspilot_text::catalog::section(language, section).unwrap_or(section).to_owned()
}

/// The details of the tweak `id`, or `None` when the catalog has no such
/// tweak.
pub fn tweak_details(snapshot: &Snapshot, id: &str, language: Language) -> Option<TweakDetails> {
    let tweak = snapshot.catalog.get(id)?;
    let status = snapshot.states.iter().find(|status| status.id == id);
    let mut facts = Vec::new();
    if !tweak.detail.is_empty() {
        facts.push((
            language.pick(Text {
                en: "How it works",
                pt_br: "Como funciona",
                es: "Cómo funciona",
                fr: "Fonctionnement",
            }),
            tweak.detail.clone(),
        ));
    }
    for (index, choice) in tweak.choices.iter().enumerate() {
        let heading = if index == 0 {
            language.pick(Text { en: "Choices", pt_br: "Opções", es: "Opciones", fr: "Choix" })
        } else {
            ""
        };
        let label = choice_label(tweak, choice, language);
        let mut text = format!(
            "{label}{} {}",
            syspilot_text::format::colon(language),
            choice_effect(tweak, choice, language)
        );
        if let Some(risk) = choice_risk(tweak, choice, language) {
            text.push(' ');
            text.push_str(&risk);
        }
        facts.push((heading, text));
    }
    if let Some(risk) = tweak_risk(tweak, language) {
        facts.push((
            language.pick(Text { en: "Risk", pt_br: "Risco", es: "Riesgo", fr: "Risque" }),
            risk,
        ));
    }
    let side_effects = tweak_side_effects(tweak, language);
    if !side_effects.is_empty() {
        facts.push((
            language.pick(Text {
                en: "Side effects",
                pt_br: "Efeitos colaterais",
                es: "Efectos secundarios",
                fr: "Effets secondaires",
            }),
            side_effects,
        ));
    }
    match tweak.reboot {
        Reboot::None => {}
        Reboot::SignOut => facts.push((
            language.pick(Text {
                en: "Takes effect",
                pt_br: "Entra em vigor",
                es: "Surte efecto",
                fr: "Prise d'effet",
            }),
            language
                .pick(Text {
                    en: "After you sign out and back in",
                    pt_br: "Depois que você sair e entrar novamente",
                    es: "Después de cerrar sesión y volver a iniciarla",
                    fr: "Après une déconnexion puis une reconnexion",
                })
                .to_owned(),
        )),
        Reboot::Restart => facts.push((
            language.pick(Text {
                en: "Takes effect",
                pt_br: "Entra em vigor",
                es: "Surte efecto",
                fr: "Prise d'effet",
            }),
            language
                .pick(Text {
                    en: "After a restart",
                    pt_br: "Após reiniciar",
                    es: "Después de reiniciar",
                    fr: "Après un redémarrage",
                })
                .to_owned(),
        )),
    }
    // Off, the entry shows what its default choice would set.
    let kept = status.and_then(|status| status.choice.as_deref());
    let settings = tweak
        .actions_for(kept)
        .unwrap_or(Cow::Borrowed(&tweak.actions))
        .iter()
        .enumerate()
        .map(|(index, action)| {
            let current = status.and_then(|status| status.actions.get(index));
            (action.describe(), current.map(|c| c.current.clone()).unwrap_or_default())
        })
        .collect();
    Some(TweakDetails { facts, settings, source: tweak.source.clone() })
}

/// The IDs of the catalog entries that are on, as the service reports them.
pub fn enabled_entry_ids(snapshot: &Snapshot) -> Vec<String> {
    snapshot.states.iter().filter(|status| status.enabled).map(|status| status.id.clone()).collect()
}

/// The choices the service reports as kept, by the ID of their entry.
pub fn kept_choices(snapshot: &Snapshot) -> BTreeMap<String, String> {
    snapshot
        .states
        .iter()
        .filter_map(|status| Some((status.id.clone(), status.choice.clone()?)))
        .collect()
}

/// The localized titles of `tweaks`, in quotation marks, as a list.
pub fn quoted_titles(tweaks: &[&Tweak], language: Language) -> String {
    let titles: Vec<String> = tweaks
        .iter()
        .map(|tweak| syspilot_text::format::quoted(language, &tweak_title(tweak, language)))
        .collect();
    let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
    syspilot_text::format::list(language, &titles)
}

/// The line under an entry that is off and requires `unmet`, which are off
/// too. `None` when it requires nothing more.
pub fn needs_text(unmet: &[&Tweak], language: Language) -> Option<String> {
    if unmet.is_empty() {
        return None;
    }
    let names = quoted_titles(unmet, language);
    Some(match language {
        Language::English => format!("Needs {names}."),
        Language::PortugueseBrazil => format!("Precisa de {names}."),
        Language::Spanish => format!("Necesita {names}."),
        Language::French => format!("Nécessite {names}."),
    })
}

/// The button that agrees to change `count` entries together.
fn together_button(on: bool, count: usize, language: Language) -> &'static str {
    language.pick(match (on, count <= 2) {
        (true, true) => Text {
            en: "Turn on both",
            pt_br: "Ativar ambos",
            es: "Activar ambos",
            fr: "Activer les deux",
        },
        (true, false) => Text {
            en: "Turn on all",
            pt_br: "Ativar todos",
            es: "Activar todos",
            fr: "Tout activer",
        },
        (false, true) => Text {
            en: "Turn off both",
            pt_br: "Desativar ambos",
            es: "Desactivar ambos",
            fr: "Désactiver les deux",
        },
        (false, false) => Text {
            en: "Turn off all",
            pt_br: "Desativar todos",
            es: "Desactivar todos",
            fr: "Tout désactiver",
        },
    })
}

/// The question that comes before a tweak is turned on with the entries
/// it requires (`on`), or off with the entries that require it: its title,
/// its text and the button that agrees. `title` is the tweak's and `others`
/// the list of the other entries, both as the language writes them;
/// `count` is how many entries change, the tweak included.
pub fn together_question(
    on: bool,
    title: &str,
    others: &str,
    count: usize,
    language: Language,
) -> (String, String, &'static str) {
    let title = syspilot_text::format::quoted(language, title);
    let (question, text) = match (on, language) {
        (true, Language::English) => (
            "Turn on what this needs too?",
            format!(
                "{title} does nothing without {others}.\n\nThey are turned on together. You can turn them off again at any time, which puts the previous settings back."
            ),
        ),
        (true, Language::PortugueseBrazil) => (
            "Ativar também o que isto precisa?",
            format!(
                "{title} não tem efeito sem {others}.\n\nEles são ativados juntos. Você pode desativá-los a qualquer momento para restaurar as configurações anteriores."
            ),
        ),
        (true, Language::Spanish) => (
            "¿Activar también lo que esto necesita?",
            format!(
                "{title} no tiene efecto sin {others}.\n\nSe activan juntos. Puedes desactivarlos en cualquier momento, lo que restaura la configuración anterior."
            ),
        ),
        (true, Language::French) => (
            "Activer aussi ce dont ce réglage a besoin\u{a0}?",
            format!(
                "{title} n'a aucun effet sans {others}.\n\nIls sont activés ensemble. Vous pouvez les désactiver à tout moment, ce qui rétablit les paramètres précédents."
            ),
        ),
        (false, Language::English) => (
            "Turn off what needs this too?",
            format!(
                "{title} is needed by {others}.\n\nThey are turned off together, which puts the previous settings back."
            ),
        ),
        (false, Language::PortugueseBrazil) => (
            "Desativar também o que precisa disto?",
            format!(
                "{title} é necessário para {others}.\n\nEles são desativados juntos, o que restaura as configurações anteriores."
            ),
        ),
        (false, Language::Spanish) => (
            "¿Desactivar también lo que necesita esto?",
            format!(
                "{title} es necesario para {others}.\n\nSe desactivan juntos, lo que restaura la configuración anterior."
            ),
        ),
        (false, Language::French) => (
            "Désactiver aussi ce qui en a besoin\u{a0}?",
            format!(
                "{title} est nécessaire à {others}.\n\nIls sont désactivés ensemble, ce qui rétablit les paramètres précédents."
            ),
        ),
    };
    (question.to_owned(), text, together_button(on, count, language))
}

/// The question that comes before `title` is set to another choice, which
/// leaves the entries of the list `others` with nothing to do.
pub fn choice_turns_off_question(
    title: &str,
    others: &str,
    language: Language,
) -> (String, String, &'static str) {
    let title = syspilot_text::format::quoted(language, title);
    let (question, text, agree) = match language {
        Language::English => (
            "Turn off what needs this too?",
            format!(
                "With this choice of {title}, {others} would do nothing.\n\nSysPilot turns off what would do nothing, which puts the previous settings back."
            ),
            "Change and turn off",
        ),
        Language::PortugueseBrazil => (
            "Desativar também o que precisa disto?",
            format!(
                "Com esta opção de {title}, isto deixaria de ter efeito: {others}.\n\nO SysPilot desativa o que ficaria sem efeito, o que restaura as configurações anteriores."
            ),
            "Alterar e desativar",
        ),
        Language::Spanish => (
            "¿Desactivar también lo que necesita esto?",
            format!(
                "Con esta opción de {title}, esto dejaría de tener efecto: {others}.\n\nSysPilot desactiva lo que no tendría efecto, lo que restaura la configuración anterior."
            ),
            "Cambiar y desactivar",
        ),
        Language::French => (
            "Désactiver aussi ce qui en a besoin\u{a0}?",
            format!(
                "Avec ce choix pour {title}, ceci n'aurait plus d'effet\u{a0}: {others}.\n\nSysPilot désactive ce qui n'aurait plus d'effet, ce qui rétablit les paramètres précédents."
            ),
            "Modifier et désactiver",
        ),
    };
    (question.to_owned(), text, agree)
}

fn tweak_row(
    tweak: &Tweak,
    status: Option<&EntryStatus>,
    needs: Option<String>,
    language: Language,
) -> TweakRow {
    // An entry that waits for one it requires, or for another choice, stays
    // usable: it is on, and the user is who can change that.
    let not_applicable = status.is_some_and(|s| {
        matches!(
            &s.state,
            ActionState::NotApplicable { reason }
                if !matches!(
                    reason,
                    Inapplicable::RequirementOff { .. } | Inapplicable::ChoiceMissing { .. }
                )
        )
    });
    TweakRow {
        id: tweak.id.clone(),
        title: tweak_title(tweak, language),
        summary: tweak_summary(tweak, language),
        section: section_name(&tweak.section, language),
        enabled: status.is_some_and(|status| status.enabled),
        available: !not_applicable && !tweak.audit,
        audit: tweak.audit,
        // Left alone, an entry with choices compares with its default only,
        // so "already set" would not say to which one.
        badge: status
            .filter(|status| {
                let already_set = !status.enabled && status.state == ActionState::Compliant;
                tweak.choices.is_empty() || !already_set
            })
            .and_then(|status| entry_badge(status, tweak.audit, language)),
        note: status.and_then(|status| entry_note(status, language)),
        needs,
        restored: status.map_or(0, |status| status.drift_count),
        choices: tweak.choices.iter().map(|choice| choice_label(tweak, choice, language)).collect(),
        effect: status
            .and_then(|status| tweak.choice(status.choice.as_deref()?))
            .map(|choice| choice_effect(tweak, choice, language)),
    }
}

/// How many tweaks and checks of one category are visible at `level`, which
/// is what [`tweak_rows`] returns with no filter, without building them.
pub fn tweak_count(snapshot: &Snapshot, category: Category, level: ViewLevel) -> usize {
    snapshot
        .catalog
        .tweaks
        .iter()
        .filter(|tweak| tweak.category == category && visible_at(tweak, level))
        .count()
}

/// What a category page says when it lists nothing and no filter is typed.
/// `hidden` is how many entries [`hidden_count`] counts: when there are some,
/// it is only the Simple level that has nothing.
pub fn empty_listing_text(hidden: usize, language: Language) -> &'static str {
    language.pick(if hidden > 0 {
        Text {
            en: "There is nothing here at the Simple level.",
            pt_br: "Não há nada aqui no nível Simples.",
            es: "No hay nada aquí en el nivel Básico.",
            fr: "Il n'y a rien ici au niveau Simple.",
        }
    } else {
        Text {
            en: "There is nothing here.",
            pt_br: "Não há nada aqui.",
            es: "No hay nada aquí.",
            fr: "Il n'y a rien ici.",
        }
    })
}

/// How many entries of `category` that match `filter` are left out at `level`.
pub fn hidden_count(
    snapshot: &Snapshot,
    category: Category,
    level: ViewLevel,
    filter: &str,
    language: Language,
) -> usize {
    let count = |level| tweak_rows(snapshot, category, level, filter, language).len();
    match level {
        ViewLevel::Simple => count(ViewLevel::Advanced) - count(ViewLevel::Simple),
        ViewLevel::Advanced => 0,
    }
}

/// The line under a list that leaves out `hidden` entries, beside the button
/// that shows them. While a filter is typed they are the ones that match it.
pub fn hidden_text(hidden: usize, filtered: bool, language: Language) -> String {
    let colon = syspilot_text::format::colon(language);
    let text = language.pick(if filtered {
        Text {
            en: "Matching advanced settings and checks not shown",
            pt_br: "Configurações e verificações avançadas correspondentes não exibidas",
            es: "Ajustes y comprobaciones avanzados coincidentes sin mostrar",
            fr: "Paramètres et vérifications avancés correspondants non affichés",
        }
    } else {
        Text {
            en: "Advanced settings and checks not shown",
            pt_br: "Configurações e verificações avançadas não exibidas",
            es: "Ajustes y comprobaciones avanzados sin mostrar",
            fr: "Paramètres et vérifications avancés non affichés",
        }
    });
    format!("{text}{colon} {hidden}")
}

/// What `tweak` needs that is off. An entry that is on says what it waits for
/// in its note instead.
fn unmet_needs(
    snapshot: &Snapshot,
    tweak: &Tweak,
    status: Option<&EntryStatus>,
    (enabled, kept): (&[String], &BTreeMap<String, String>),
    language: Language,
) -> Option<String> {
    if tweak.requires.is_empty() || status.is_some_and(|status| status.enabled) {
        return None;
    }
    needs_text(&snapshot.catalog.unmet_requirements(enabled, kept, &tweak.id), language)
}

/// The row of the entry `id` when it belongs to `category`, whatever level it
/// is for: the one the user came to the page for.
pub fn sought_row(
    snapshot: &Snapshot,
    category: Category,
    id: &str,
    language: Language,
) -> Option<TweakRow> {
    let tweak = snapshot.catalog.get(id).filter(|tweak| tweak.category == category)?;
    let status = snapshot.states.iter().find(|status| status.id == id);
    let (enabled, kept) = (enabled_entry_ids(snapshot), kept_choices(snapshot));
    let needs = unmet_needs(snapshot, tweak, status, (&enabled, &kept), language);
    Some(tweak_row(tweak, status, needs, language))
}

/// `text` as filters compare it: in lower case, with the accented letters of
/// the app's languages written plain.
fn folded(text: &str) -> String {
    let plain = |letter: char| match letter {
        'à' | 'á' | 'â' | 'ã' | 'ä' => 'a',
        'ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        // The apostrophe of a French keyboard and the one of the texts.
        '’' => '\'',
        other => other,
    };
    text.to_lowercase().replace('œ', "oe").chars().map(plain).collect()
}

/// Whether `texts` have every word of `filter`, in any order and each in any
/// of them. A filter with no words matches everything.
pub fn has_words(texts: &[&str], filter: &str) -> bool {
    let texts: Vec<String> = texts.iter().map(|text| folded(text)).collect();
    folded(filter).split_whitespace().all(|word| texts.iter().any(|text| text.contains(word)))
}

/// What the button that opens the page `label` says.
pub fn open_page(label: &str, language: Language) -> String {
    match language {
        Language::English => format!("Open {label}"),
        Language::PortugueseBrazil | Language::Spanish => format!("Abrir {label}"),
        Language::French => format!("Ouvrir la page {label}"),
    }
}

/// The tweaks of one category that are visible at `level`, matching
/// `filter` (see [`has_words`], in localized title, summary or ID).
pub fn tweak_rows(
    snapshot: &Snapshot,
    category: Category,
    level: ViewLevel,
    filter: &str,
    language: Language,
) -> Vec<TweakRow> {
    let states = state_index(snapshot);
    let (enabled, kept) = (enabled_entry_ids(snapshot), kept_choices(snapshot));
    snapshot
        .catalog
        .tweaks
        .iter()
        .filter(|tweak| tweak.category == category && visible_at(tweak, level))
        .map(|tweak| {
            let status = states.get(tweak.id.as_str()).copied();
            let needs = unmet_needs(snapshot, tweak, status, (&enabled, &kept), language);
            tweak_row(tweak, status, needs, language)
        })
        .filter(|row| {
            filter.trim().is_empty() || has_words(&[&row.title, &row.summary, &row.id], filter)
        })
        .collect()
}

/// `rows` cut where their section changes, each run with its section name
/// (empty for rows that have none), in the order the rows come.
pub fn sections<'row>(rows: &[&'row TweakRow]) -> Vec<(&'row str, Vec<&'row TweakRow>)> {
    let mut runs: Vec<(&str, Vec<&TweakRow>)> = Vec::new();
    for &row in rows {
        match runs.last_mut() {
            Some((section, members)) if *section == row.section => members.push(row),
            _ => runs.push((&row.section, vec![row])),
        }
    }
    runs
}

/// What a category's page says under its title besides the blurb, if
/// anything: what the user sees change outside SysPilot.
pub fn category_note(category: Category, language: Language) -> Option<&'static str> {
    match category {
        // Edge says so on its settings pages as soon as one of its policies
        // is set. Most policies apply at once; the others say so in their
        // side effects.
        Category::Edge => Some(language.pick(Text {
            en: "These switches set Edge's policies. While one is on, Edge says that it's managed \
             by your organization and you can't change that setting in Edge.",
            pt_br: "Estas opções definem políticas do Edge. Enquanto uma estiver ativada, o Edge informa \
             que é gerenciado pela sua organização e você não pode alterar essa configuração no Edge.",
            es: "Estos interruptores establecen las directivas de Edge. Mientras uno está activado, Edge indica que lo administra tu organización y no puedes cambiar esa configuración en Edge.",
            fr: "Ces boutons bascule définissent les stratégies d'Edge. Tant que l'un d'eux est activé, Edge indique qu'il est géré par votre organisation et vous ne pouvez pas modifier ce paramètre dans Edge.",
        })),
        _ => None,
    }
}

/// Categories that have at least one tweak visible at `level`.
pub fn categories(snapshot: &Snapshot, level: ViewLevel) -> Vec<Category> {
    Category::ALL
        .into_iter()
        .filter(|category| {
            snapshot.catalog.tweaks.iter().any(|t| t.category == *category && visible_at(t, level))
        })
        .collect()
}

/// The headline numbers of the home page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Overview {
    /// Catalog tweaks turned on. Custom actions aren't tweaks, and Home
    /// counts tweaks: they have their own page.
    pub enabled: usize,
    /// Of those, how many are in place.
    pub applied: usize,
    /// Security checks that passed.
    pub checks_passed: usize,
    /// Security checks in total.
    pub checks_total: usize,
    /// Times a setting was put back after something changed it.
    pub restored: u32,
}

/// The catalog's tweaks by ID, so that a lookup per entry state is not a
/// search of the whole catalog.
pub type TweakIndex<'a> = HashMap<&'a str, &'a Tweak>;

/// The index of the tweaks in `snapshot`'s catalog.
pub fn tweak_index(snapshot: &Snapshot) -> TweakIndex<'_> {
    snapshot.catalog.tweaks.iter().map(|tweak| (tweak.id.as_str(), tweak)).collect()
}

/// Summarises the entry states.
pub fn overview(snapshot: &Snapshot, tweaks: &TweakIndex) -> Overview {
    let mut overview = Overview::default();
    for status in &snapshot.states {
        let audit = tweaks.get(status.id.as_str()).is_some_and(|tweak| tweak.audit);
        if audit {
            overview.checks_total += 1;
            overview.checks_passed += usize::from(status.state == ActionState::Compliant);
            continue;
        }
        overview.restored += status.drift_count;
        if !status.enabled || !tweaks.contains_key(status.id.as_str()) {
            continue;
        }
        overview.enabled += 1;
        overview.applied += usize::from(status.state == ActionState::Compliant);
    }
    overview
}

/// Where an item that needs attention is dealt with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionPlace {
    /// The page of a catalog category: a built-in tweak, or the power settings.
    Category(Category),
    /// The custom actions.
    Custom,
    /// A tuning device.
    Tuning,
}

/// Something that needs the user's attention, with where to deal with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionItem {
    /// Entry title.
    pub title: String,
    /// State badge.
    pub badge: Badge,
    /// Explanation of why it needs attention.
    pub note: String,
    /// The page it is dealt with on.
    pub place: AttentionPlace,
    /// ID of the entry it is about, which has a row on that page. `None` for
    /// the kept settings and the tuning devices, which are no entries.
    pub entry: Option<String>,
}

/// Entries that need the user's attention, with the reason, then what the
/// kept settings and the tuning devices report.
pub fn attention(
    snapshot: &Snapshot,
    tweaks: &TweakIndex,
    language: Language,
) -> Vec<AttentionItem> {
    let entries = snapshot.states.iter().filter_map(|status| {
        let tweak = tweaks.get(status.id.as_str()).copied();
        let audit = tweak.is_some_and(|tweak| tweak.audit);
        let badge = entry_badge(status, audit, language)?;
        if !matches!(badge.tone, Tone::Caution | Tone::Bad) {
            return None;
        }
        let title = tweak.map_or_else(|| status.id.clone(), |tweak| tweak_title(tweak, language));
        let note = entry_note(status, language)
            .or_else(|| tweak.filter(|_| audit).map(|tweak| tweak_summary(tweak, language)))
            .unwrap_or_default();
        let place =
            tweak.map_or(AttentionPlace::Custom, |tweak| AttentionPlace::Category(tweak.category));
        Some(AttentionItem { title, badge, note, place, entry: Some(status.id.clone()) })
    });
    entries
        .chain(kept_settings_attention(snapshot, language))
        .chain(tuning_attention(snapshot, language))
        .collect()
}

/// Tuning devices whose state says something is wrong, badged and
/// explained as on the Tuning page. They are no entry either.
fn tuning_attention(snapshot: &Snapshot, language: Language) -> Vec<AttentionItem> {
    let Some(status) = &snapshot.status else { return Vec::new() };
    status
        .tuning
        .devices
        .iter()
        .filter_map(|device| {
            // Named, not taken by the badge's tone: `Different` is "Not
            // applied yet" in caution colours, but SysPilot is setting the
            // values and the Tuning page has nothing for the user to do.
            let needs_the_user = matches!(
                device.state,
                TuningState::Contested
                    | TuningState::Held
                    | TuningState::HeldMoved
                    | TuningState::Failed { .. }
            );
            if !needs_the_user {
                return None;
            }
            let badge = tuning_badge(&device.state, language)?;
            let note =
                tuning_note(&device.state, language).map(|(note, _)| note).unwrap_or_default();
            Some(AttentionItem {
                title: device.name.clone(),
                badge,
                note,
                place: AttentionPlace::Tuning,
                entry: None,
            })
        })
        .collect()
}

/// What the kept settings report: the power, time and language, and memory
/// management ones, each held back after something kept changing it, or with a
/// problem reading or applying it. None is an entry, so without these Home
/// said everything was in place while the page of the settings said otherwise.
fn kept_settings_attention(snapshot: &Snapshot, language: Language) -> Vec<AttentionItem> {
    let Some(status) = &snapshot.status else { return Vec::new() };
    let ServiceStatus { power, region, mmagent, .. } = status;
    // Home lists what needs the user, so it leaves out what the pages only
    // explain: an account with no session here, which is about who opened the
    // app, and a switch Windows doesn't offer on this PC. A clock sync that is
    // still being tried again, as at a start before the network is up, hasn't
    // failed yet.
    let region_problems =
        region.problems.iter().filter(|problem| **problem != RegionProblem::NoSession);
    let mmagent_problems = mmagent
        .problems
        .iter()
        .filter(|problem| !matches!(problem, MmAgentProblem::Unsupported(_)));
    // The page shows this one at the clock, apart from the others.
    let clock_problem = region
        .clock
        .problem
        .as_ref()
        .filter(|_| !region.clock.syncing)
        .map(|failure| region::clock_problem_text(failure, language));
    let region_lines: Vec<String> =
        region::problems_text(region_problems, language).into_iter().chain(clock_problem).collect();
    let kept = [
        (
            POWER_HISTORY_ID,
            Category::Power,
            power.held_back.then(|| power::held_back_text(language)),
            power::problem_lines(&power.problems, language),
        ),
        (
            REGION_HISTORY_ID,
            Category::Region,
            region.held_back.then(|| region::held_back_text(language)),
            (!region_lines.is_empty()).then(|| region_lines.join(" ")),
        ),
        (
            MMAGENT_HISTORY_ID,
            Category::Performance,
            mmagent.held_back.then(|| syspilot_text::mmagent::held_back_text(language)),
            mmagent::problems_text(mmagent_problems, language),
        ),
    ];
    let mut items = Vec::new();
    for (history_id, category, held_back, problems) in kept {
        // "Keeps changing", as for an entry that something keeps changing: the
        // glossary's "Held back" is a tuning word for something else.
        let held_back =
            held_back.map(|note| (keeps_changing(language), Tone::Caution, note.to_owned()));
        let problems = problems.map(|note| {
            let failed =
                language.pick(Text { en: "Failed", pt_br: "Falhou", es: "Error", fr: "Échec" });
            (failed, Tone::Bad, note)
        });
        for (text, tone, note) in held_back.into_iter().chain(problems) {
            items.push(AttentionItem {
                // The title its lines in the history have.
                title: entry_title(snapshot, history_id, language),
                badge: Badge { text, tone },
                note,
                place: AttentionPlace::Category(category),
                entry: None,
            });
        }
    }
    items
}

/// The question that comes before turning on a tweak that weakens security,
/// as its title and its text.
pub fn weakens_question(title: &str, risk: &str, language: Language) -> (String, String) {
    match language {
        Language::English => (
            "Turn on this tweak?".to_owned(),
            format!(
                "\"{title}\" makes your PC less protected.\n\n{risk}\n\nYou can turn this tweak off again at any time, which puts the previous setting back."
            ),
        ),
        Language::PortugueseBrazil => (
            "Ativar este ajuste?".to_owned(),
            format!(
                "\"{title}\" deixa seu PC menos protegido.\n\n{risk}\n\nVocê pode desativar este ajuste a qualquer momento para restaurar a configuração anterior."
            ),
        ),
        Language::Spanish => (
            "¿Activar este ajuste?".to_owned(),
            format!(
                "\"{title}\" hace que tu PC esté menos protegido.\n\n{risk}\n\nPuedes volver a desactivar este ajuste en cualquier momento, lo que restaura la configuración anterior."
            ),
        ),
        Language::French => (
            "Activer ce réglage\u{a0}?".to_owned(),
            format!(
                "«\u{a0}{title}\u{a0}» rend votre PC moins protégé.\n\n{risk}\n\nVous pouvez désactiver ce réglage à tout moment, ce qui rétablit le paramètre précédent."
            ),
        ),
    }
}

/// What a page shows in place of a value the service couldn't read.
pub const UNKNOWN: &str = "Unknown";

/// Localized [`UNKNOWN`] label.
pub fn unknown(language: Language) -> &'static str {
    language.pick(Text { en: UNKNOWN, pt_br: "Desconhecido", es: "Desconocido", fr: "Inconnu" })
}

/// The label of trying again what isn't in place.
pub fn apply_again(language: Language) -> &'static str {
    language.pick(Text {
        en: "Apply again",
        pt_br: "Aplicar novamente",
        es: "Volver a aplicar",
        fr: "Appliquer à nouveau",
    })
}

/// The label of a dialog or a rename.
pub fn cancel(language: Language) -> &'static str {
    language.pick(Text { en: "Cancel", pt_br: "Cancelar", es: "Cancelar", fr: "Annuler" })
}

/// The label of the check box that keeps a page's settings.
pub fn keep_these_settings(language: Language) -> &'static str {
    language.pick(Text {
        en: "Keep these settings",
        pt_br: "Manter estas configurações",
        es: "Mantener esta configuración",
        fr: "Conserver ces paramètres",
    })
}

/// The label of a link to the documentation.
pub fn read_documentation(language: Language) -> &'static str {
    language.pick(Text {
        en: "Read the documentation",
        pt_br: "Ler a documentação",
        es: "Leer la documentación",
        fr: "Lire la documentation",
    })
}

/// The label of taking away something the user added or saved.
pub fn remove(language: Language) -> &'static str {
    language.pick(Text { en: "Remove", pt_br: "Remover", es: "Quitar", fr: "Supprimer" })
}

/// The label of storing what was entered.
pub fn save(language: Language) -> &'static str {
    language.pick(Text { en: "Save", pt_br: "Salvar", es: "Guardar", fr: "Enregistrer" })
}

/// The label of installing the new version.
pub fn update_now(language: Language) -> &'static str {
    language.pick(Text {
        en: "Update now",
        pt_br: "Atualizar agora",
        es: "Actualizar ahora",
        fr: "Mettre à jour maintenant",
    })
}

/// That `part`, a setting named in the middle of a sentence, couldn't be read.
pub(crate) fn couldnt_read(part: &str, language: Language) -> String {
    match language {
        Language::English => format!("SysPilot couldn't read {part}."),
        Language::PortugueseBrazil => format!("O SysPilot não conseguiu ler {part}."),
        Language::Spanish => format!("SysPilot no pudo leer {part}."),
        Language::French => format!("SysPilot n'a pas pu lire {part}."),
    }
}

/// That `part`, a setting named in the middle of a sentence, couldn't be put
/// back.
pub(crate) fn couldnt_put_back(part: &str, language: Language) -> String {
    match language {
        Language::English => format!("SysPilot couldn't put back {part}."),
        Language::PortugueseBrazil => format!("O SysPilot não conseguiu restaurar {part}."),
        Language::Spanish => format!("SysPilot no pudo restaurar {part}."),
        Language::French => format!("SysPilot n'a pas pu rétablir {part}."),
    }
}

/// Where a switch stands: the user's choice while a request for it is under
/// way (`pending`, by the switch's key), otherwise `reported`.
pub fn standing(pending: &HashMap<String, bool>, key: &str, reported: bool) -> bool {
    pending.get(key).copied().unwrap_or(reported)
}

/// The sentence for a driver that is installed but older than the app needs.
fn driver_too_old_text(version: &str, required: &str, language: Language) -> String {
    match language {
        Language::English => {
            format!("PawnIO {version} is too old. Version {required} or later is needed.")
        }
        Language::PortugueseBrazil => {
            format!(
                "O PawnIO {version} é muito antigo. É necessária a versão {required} ou mais recente."
            )
        }
        Language::Spanish => format!(
            "PawnIO {version} es demasiado antiguo. Se necesita la versión {required} o posterior."
        ),
        Language::French => format!(
            "PawnIO {version} est trop ancien. La version {required} ou ultérieure est nécessaire."
        ),
    }
}

/// The sentence for a driver that is installed but fails.
fn driver_failed_text(error: &str, language: Language) -> String {
    match language {
        Language::English => format!("PawnIO is installed but can't be used. {}", sentence(error)),
        Language::PortugueseBrazil => {
            format!("O PawnIO está instalado, mas não pode ser usado. {}", sentence(error))
        }
        Language::Spanish => {
            format!("PawnIO está instalado, pero no se puede usar. {}", sentence(error))
        }
        Language::French => {
            format!("PawnIO est installé, mais ne peut pas être utilisé. {}", sentence(error))
        }
    }
}

/// A hardware feature's name in `language`, by its key; the service's
/// English name for a key this app doesn't know.
pub fn feature_title(feature: &Feature, language: Language) -> String {
    let text = match feature.key.as_str() {
        "cpu-sensors" => Text {
            en: "Processor temperature and power",
            pt_br: "Temperatura e consumo do processador",
            es: "Temperatura y consumo del procesador",
            fr: "Température et consommation du processeur",
        },
        "board-sensors" => Text {
            en: "Motherboard fans and temperatures",
            pt_br: "Ventoinhas e temperaturas da placa-mãe",
            es: "Ventiladores y temperaturas de la placa base",
            fr: "Ventilateurs et températures de la carte mère",
        },
        "memory-sensors" => Text {
            en: "Memory module temperatures",
            pt_br: "Temperatura dos módulos de memória",
            es: "Temperatura de los módulos de memoria",
            fr: "Température des barrettes de mémoire",
        },
        "chipset-sensors" => Text {
            en: "Chipset temperature",
            pt_br: "Temperatura do chipset",
            es: "Temperatura del chipset",
            fr: "Température du chipset",
        },
        "fan-control" => Text {
            en: "Fan control",
            pt_br: "Controle de ventoinhas",
            es: "Control de ventiladores",
            fr: "Contrôle des ventilateurs",
        },
        _ => return feature.title.clone(),
    };
    language.pick(text).to_owned()
}

/// What a hardware feature's row says under its name: whether it works and,
/// when not, why, in `language`. The service's detail (chip names, counts,
/// a module's file name) is technical, so it follows only when `advanced`.
pub fn feature_text(
    feature: &Feature,
    driver: &DriverState,
    advanced: bool,
    language: Language,
) -> String {
    let lead = match &feature.problem {
        None if feature.available => language
            .pick(Text {
                en: "Available.",
                pt_br: "Disponível.",
                es: "Disponible.",
                fr: "Disponible.",
            })
            .to_owned(),
        None => language
            .pick(Text {
                en: "Not available.",
                pt_br: "Indisponível.",
                es: "No disponible.",
                fr: "Non disponible.",
            })
            .to_owned(),
        Some(problem) => {
            let why = feature_problem_text(problem, driver, language);
            let not = language.pick(Text {
                en: "Not available.",
                pt_br: "Indisponível.",
                es: "No disponible.",
                fr: "Non disponible.",
            });
            format!("{not} {why}")
        }
    };
    // These sentences already say it all; the detail repeats them.
    let repeats =
        matches!(feature.problem, Some(FeatureProblem::NeedsDriver | FeatureProblem::NotInBuild));
    if advanced && !repeats { with_detail(lead, &feature.detail) } else { lead }
}

fn feature_problem_text(
    problem: &FeatureProblem,
    driver: &DriverState,
    language: Language,
) -> String {
    let text = match problem {
        FeatureProblem::NeedsDriver => {
            return match driver {
                DriverState::Missing => language
                    .pick(Text {
                        en: "PawnIO isn't installed.",
                        pt_br: "O PawnIO não está instalado.",
                        es: "PawnIO no está instalado.",
                        fr: "PawnIO n'est pas installé.",
                    })
                    .to_owned(),
                DriverState::TooOld { version, required } => {
                    driver_too_old_text(version, required, language)
                }
                DriverState::Failed { .. } | DriverState::Ready { .. } => language
                    .pick(Text {
                        en: "PawnIO can't be used.",
                        pt_br: "O PawnIO não pode ser usado.",
                        es: "PawnIO no se puede usar.",
                        fr: "PawnIO ne peut pas être utilisé.",
                    })
                    .to_owned(),
            };
        }
        FeatureProblem::NotInBuild => Text {
            en: "This version leaves it out.",
            pt_br: "Esta versão não inclui esse recurso.",
            es: "Esta versión no lo incluye.",
            fr: "Cette version ne l'inclut pas.",
        },
        FeatureProblem::ProcessorUnsupported => Text {
            en: "Only Intel and AMD processors are supported.",
            pt_br: "Só processadores Intel e AMD são compatíveis.",
            es: "Solo se admiten procesadores Intel y AMD.",
            fr: "Seuls les processeurs Intel et AMD sont pris en charge.",
        },
        FeatureProblem::NoSensorChip => Text {
            en: "No supported sensor chip was found on the motherboard.",
            pt_br: "Nenhum chip de sensores compatível foi encontrado na placa-mãe.",
            es: "No se encontró ningún chip de sensores compatible en la placa base.",
            fr: "Aucune puce de capteurs prise en charge n'a été trouvée sur la carte mère.",
        },
        FeatureProblem::MachineUnsupported => Text {
            en: "PawnIO doesn't support this part of the PC.",
            pt_br: "O PawnIO não é compatível com esta parte do PC.",
            es: "PawnIO no es compatible con esta parte del PC.",
            fr: "PawnIO ne prend pas en charge cette partie du PC.",
        },
        FeatureProblem::NoModuleSensor => Text {
            en: "No memory module with a temperature sensor was found.",
            pt_br: "Nenhum módulo de memória com sensor de temperatura foi encontrado.",
            es: "No se encontró ningún módulo de memoria con sensor de temperatura.",
            fr: "Aucune barrette de mémoire avec capteur de température n'a été trouvée.",
        },
        FeatureProblem::Unreadable => Text {
            en: "The hardware couldn't be read.",
            pt_br: "Não foi possível ler o hardware.",
            es: "No se pudo leer el hardware.",
            fr: "Le matériel n'a pas pu être lu.",
        },
        FeatureProblem::FansReadOnly(reason) => {
            let lead = language.pick(Text {
                en: "Fan speeds are shown, and nothing is changed.",
                pt_br: "A velocidade das ventoinhas é mostrada, e nada é alterado.",
                es: "Se muestra la velocidad de los ventiladores, y no se cambia nada.",
                fr: "La vitesse des ventilateurs est affichée, et rien n'est modifié.",
            });
            return format!("{lead} {}", fan_read_only_text(reason, language));
        }
    };
    language.pick(text).to_owned()
}

/// One sentence about the driver, and whether it is something to act on.
pub fn driver_text(driver: &DriverState, language: Language) -> (String, Tone) {
    match driver {
        DriverState::Missing => (
            language
                .pick(Text {
                    en: "PawnIO isn't installed. Sensors that need hardware access are unavailable.",
                    pt_br: "O PawnIO não está instalado. Sensores que precisam de acesso ao hardware ficam indisponíveis.",
                    es: "PawnIO no está instalado. Los sensores que necesitan acceso al hardware no están disponibles.",
                    fr: "PawnIO n'est pas installé. Les capteurs qui nécessitent un accès au matériel ne sont pas disponibles.",
                })
                .to_owned(),
            Tone::Caution,
        ),
        DriverState::Ready { version } => (
            match language {
                Language::English => format!("PawnIO {version} is ready."),
                Language::PortugueseBrazil => format!("O PawnIO {version} está pronto."),
                Language::Spanish => format!("PawnIO {version} está listo."),
                Language::French => format!("PawnIO {version} est prêt."),
            },
            Tone::Good,
        ),
        DriverState::TooOld { version, required } => {
            (driver_too_old_text(version, required, language), Tone::Caution)
        }
        DriverState::Failed { error } => (driver_failed_text(error, language), Tone::Bad),
    }
}

/// Formats a reading with a sensible precision and its unit.
pub fn reading_text(value: Option<f64>, kind: SensorKind) -> String {
    let Some(value) = value else { return "—".into() };
    match kind {
        SensorKind::Data => bytes_text(value),
        SensorKind::Throughput => format!("{}/s", bytes_text(value)),
        SensorKind::Frequency if value >= 1000.0 => {
            format!("{} GHz", decimal(value / 1000.0, 2))
        }
        SensorKind::Voltage => format!("{} V", decimal(value, 3)),
        SensorKind::Temperature | SensorKind::Load | SensorKind::Duty | SensorKind::Level => {
            format!("{value:.0} {}", kind.unit())
        }
        _ if value.abs() >= 100.0 => format!("{value:.0} {}", kind.unit()),
        _ => format!("{} {}", decimal(value, 1), kind.unit()),
    }
}

/// The decimal separator of the user's regional format, set once at start
/// by [`use_decimal_separator`]. Unset, as in the tests, numbers keep `.`.
static DECIMAL_SEPARATOR: OnceLock<char> = OnceLock::new();

/// Writes numbers with `separator` from now on: the one the user's regional
/// format has, as Windows writes numbers. The first call wins.
pub fn use_decimal_separator(separator: char) {
    // A second call changes nothing: the format is read once, at start.
    let _ = DECIMAL_SEPARATOR.set(separator);
}

/// Windows' own text for a Win32 error code in a language, set once at start
/// by [`use_system_messages`]. Unset, as in the tests, a refusal is worded
/// without it.
static SYSTEM_MESSAGES: OnceLock<fn(u32, Language) -> Option<String>> = OnceLock::new();

/// Words Windows errors with `lookup` from now on: Windows' message for a
/// code, in the app's language where Windows has it. The first call wins.
pub fn use_system_messages(lookup: fn(u32, Language) -> Option<String>) {
    // A second call changes nothing: the lookup is chosen once, at start.
    let _ = SYSTEM_MESSAGES.set(lookup);
}

/// A sentence for `error` in `language`: Windows' own words for its code
/// when it has some, else what kind of refusal it was. The operation and its
/// registry path are left out: they are technical detail, in the history.
pub fn system_error_text(error: &SystemError, language: Language) -> String {
    system_error_words(error, language, SYSTEM_MESSAGES.get().copied())
}

/// [`system_error_text`] with Windows' messages from `lookup`. Windows'
/// words stand alone: they already say what the kind would ("Access is
/// denied."), and both would read as the same sentence twice.
fn system_error_words(
    error: &SystemError,
    language: Language,
    lookup: Option<fn(u32, Language) -> Option<String>>,
) -> String {
    if let Some(words) = windows_words(error, language, lookup) {
        return words;
    }
    let kind = match error.kind {
        SystemErrorKind::AccessDenied => language.pick(Text {
            en: "Windows refused access.",
            pt_br: "O Windows negou o acesso.",
            es: "Windows denegó el acceso.",
            fr: "Windows a refusé l'accès.",
        }),
        SystemErrorKind::NotFound => language.pick(Text {
            en: "Windows couldn't find what this changes.",
            pt_br: "O Windows não encontrou o que isto altera.",
            es: "Windows no encontró lo que esto cambia.",
            fr: "Windows n'a pas trouvé ce que ceci modifie.",
        }),
        SystemErrorKind::TimedOut => language.pick(Text {
            en: "It took too long and was stopped.",
            pt_br: "Demorou demais e foi interrompido.",
            es: "Tardó demasiado y se detuvo.",
            fr: "Cela a pris trop de temps et a été arrêté.",
        }),
        SystemErrorKind::Other => language.pick(Text {
            en: "Windows reported an error.",
            pt_br: "O Windows informou um erro.",
            es: "Windows informó de un error.",
            fr: "Windows a signalé une erreur.",
        }),
    };
    kind.to_owned()
}

/// Windows' own words for `error`'s code in `language` from `lookup`, as a
/// sentence, if it has a code and Windows has a message for it.
fn windows_words(
    error: &SystemError,
    language: Language,
    lookup: Option<fn(u32, Language) -> Option<String>>,
) -> Option<String> {
    if error.code == 0 {
        return None;
    }
    lookup?(error.code, language).map(|message| sentence(&message))
}

/// Why something couldn't be started or opened, in `language`: Windows' own
/// words for its error code, or a sentence for a failure SysPilot names.
pub fn launch_error_text(error: &crate::launch::LaunchError, language: Language) -> String {
    use crate::launch::{LaunchError, ShellFailure};
    match error {
        LaunchError::Windows(code) => {
            let kind = match code {
                5 | 1223 => SystemErrorKind::AccessDenied,
                2 | 3 => SystemErrorKind::NotFound,
                _ => SystemErrorKind::Other,
            };
            system_error_text(&SystemError { context: String::new(), kind, code: *code }, language)
        }
        LaunchError::Shell(failure) => language
            .pick(match failure {
                ShellFailure::OutOfMemory => Text {
                    en: "Windows ran out of memory.",
                    pt_br: "O Windows ficou sem memória.",
                    es: "Windows se quedó sin memoria.",
                    fr: "Windows n'a plus assez de mémoire.",
                },
                ShellFailure::FileInUse => Text {
                    en: "The file is in use by another program.",
                    pt_br: "O arquivo está sendo usado por outro programa.",
                    es: "Otro programa está usando el archivo.",
                    fr: "Le fichier est utilisé par un autre programme.",
                },
                ShellFailure::NoProgram => Text {
                    en: "No program is set to open this kind of file.",
                    pt_br: "Nenhum programa está definido para abrir este tipo de arquivo.",
                    es: "No hay ningún programa configurado para abrir este tipo de archivo.",
                    fr: "Aucun programme n'est défini pour ouvrir ce type de fichier.",
                },
                ShellFailure::ProgramNotSetUp => Text {
                    en: "The program for this kind of file isn't set up correctly.",
                    pt_br: "O programa para este tipo de arquivo não está configurado corretamente.",
                    es: "El programa para este tipo de archivo no está configurado correctamente.",
                    fr: "Le programme associé à ce type de fichier n'est pas configuré correctement.",
                },
                ShellFailure::NoAnswer => Text {
                    en: "The program for this kind of file didn't answer.",
                    pt_br: "O programa para este tipo de arquivo não respondeu.",
                    es: "El programa para este tipo de archivo no respondió.",
                    fr: "Le programme associé à ce type de fichier n'a pas répondu.",
                },
                ShellFailure::LibraryMissing => Text {
                    en: "A library the program needs wasn't found.",
                    pt_br: "Uma biblioteca de que o programa precisa não foi encontrada.",
                    es: "No se encontró una biblioteca que el programa necesita.",
                    fr: "Une bibliothèque dont le programme a besoin est introuvable.",
                },
                ShellFailure::Unknown => Text {
                    en: "Windows couldn't start it.",
                    pt_br: "O Windows não conseguiu iniciá-lo.",
                    es: "Windows no pudo iniciarlo.",
                    fr: "Windows n'a pas pu le démarrer.",
                },
            })
            .to_owned(),
        LaunchError::ServiceMissing => language
            .pick(Text {
                en: "syspilot-svc.exe isn't next to the app. Install SysPilot again.",
                pt_br: "O syspilot-svc.exe não está ao lado do aplicativo. Instale o SysPilot novamente.",
                es: "syspilot-svc.exe no está junto a la aplicación. Vuelve a instalar SysPilot.",
                fr: "syspilot-svc.exe n'est pas à côté de l'application. Réinstallez SysPilot.",
            })
            .to_owned(),
        LaunchError::FolderMissing(folder) => match language {
            Language::English => format!("The folder {folder} doesn't exist yet."),
            Language::PortugueseBrazil => format!("A pasta {folder} ainda não existe."),
            Language::Spanish => format!("La carpeta {folder} aún no existe."),
            Language::French => format!("Le dossier {folder} n'existe pas encore."),
        },
        LaunchError::Other(error) => sentence(&error.to_string()),
    }
}

/// What the Tuning page's banner says when the tuner couldn't look at the
/// devices: a lead in `language`, then the tuner's or the driver's own
/// technical words, for whoever reports it.
pub fn tuning_problem_text(problem: &str, language: Language) -> String {
    let lead = language.pick(Text {
        en: "SysPilot couldn't read the tuning values.",
        pt_br: "O SysPilot não conseguiu ler os valores de ajuste fino.",
        es: "SysPilot no pudo leer los valores de ajuste fino.",
        fr: "SysPilot n'a pas pu lire les valeurs de réglage fin.",
    });
    if problem.trim().is_empty() {
        lead.to_owned()
    } else {
        format!("{lead} {}", sentence(problem))
    }
}

/// A problem of the service as a whole, as the banner on every page says it
/// in `language`: what happened, then the technical detail as the service
/// gives it, for whoever reports it.
pub fn status_problem_text(problem: &StatusProblem, language: Language) -> String {
    let (lead, detail) = match problem {
        StatusProblem::ProfileUnread { detail } => (
            language
                .pick(Text {
                    en: "SysPilot's saved settings can't be read right now, so it changes nothing and saves no change until it can. It tries again soon.",
                    pt_br: "As configurações salvas do SysPilot não podem ser lidas agora, então ele não altera nada nem salva alterações até conseguir. Ele tentará novamente em breve.",
                    es: "La configuración guardada de SysPilot no se puede leer ahora, así que no cambia nada ni guarda cambios hasta que pueda. Lo volverá a intentar pronto.",
                    fr: "Les paramètres enregistrés de SysPilot ne peuvent pas être lus pour le moment, il ne modifie donc rien et n'enregistre aucune modification tant qu'il ne le peut pas. Il réessaiera bientôt.",
                })
                .to_owned(),
            detail,
        ),
        StatusProblem::ProfileSetAside { kept, detail } => (
            match language {
                Language::English => format!(
                    "SysPilot's saved settings couldn't be read and were set aside as {kept}. All tweaks were turned off."
                ),
                Language::PortugueseBrazil => format!(
                    "As configurações salvas do SysPilot não puderam ser lidas e foram guardadas à parte como {kept}. Todos os ajustes foram desativados."
                ),
                Language::Spanish => format!(
                    "La configuración guardada de SysPilot no se pudo leer y se apartó como {kept}. Se desactivaron todos los ajustes."
                ),
                Language::French => format!(
                    "Les paramètres enregistrés de SysPilot n'ont pas pu être lus et ont été mis de côté sous le nom {kept}. Tous les réglages ont été désactivés."
                ),
            },
            detail,
        ),
        StatusProblem::ProfileNotCarriedOver { detail } => (
            language
                .pick(Text {
                    en: "SysPilot's saved settings couldn't be carried over to this version, so changes can't be saved.",
                    pt_br: "As configurações salvas do SysPilot não puderam ser adaptadas a esta versão, então as alterações não podem ser salvas.",
                    es: "La configuración guardada de SysPilot no se pudo adaptar a esta versión, así que los cambios no se pueden guardar.",
                    fr: "Les paramètres enregistrés de SysPilot n'ont pas pu être adaptés à cette version, les modifications ne peuvent donc pas être enregistrées.",
                })
                .to_owned(),
            detail,
        ),
        StatusProblem::NotSaved { detail } => (
            language
                .pick(Text {
                    en: "Settings couldn't be saved to disk.",
                    pt_br: "Não foi possível salvar as configurações no disco.",
                    es: "No se pudo guardar la configuración en el disco.",
                    fr: "Les paramètres n'ont pas pu être enregistrés sur le disque.",
                })
                .to_owned(),
            detail,
        ),
        StatusProblem::SensorLogFailed { detail } => (
            language
                .pick(Text {
                    en: "Sensor logging failed.",
                    pt_br: "O log de sensores falhou.",
                    es: "El registro de sensores falló.",
                    fr: "L'écriture du journal des capteurs a échoué.",
                })
                .to_owned(),
            detail,
        ),
    };
    with_detail(lead, detail)
}

/// Why an action couldn't be applied, as sentences in `language`.
pub fn failure_text(failure: &Failure, language: Language) -> String {
    match failure {
        Failure::System(error) => system_error_text(error, language),
        Failure::Stated(text) => sentence(text),
        Failure::OriginalNotSaved { error } => {
            let lead = language.pick(Text {
                en: "The value that was there couldn't be saved, so nothing was changed.",
                pt_br: "Não foi possível salvar o valor que havia antes, então nada foi alterado.",
                es: "No se pudo guardar el valor que había, así que no se cambió nada.",
                fr: "La valeur d'origine n'a pas pu être enregistrée, rien n'a donc été modifié.",
            });
            format!("{lead} {}", sentence(error))
        }
        Failure::Clash { first_id, first_title } => {
            // A catalog entry has its title in every language; a custom
            // action has only the one its author wrote.
            let title = syspilot_text::catalog::tweak(language, first_id)
                .map_or(first_title.as_str(), |text| text.title.as_str());
            match language {
                Language::English => format!(
                    "\"{title}\" sets the same setting to something else. Turn \"{title}\" off first."
                ),
                Language::PortugueseBrazil => format!(
                    "\"{title}\" define a mesma configuração com outro valor. Desative \"{title}\" primeiro."
                ),
                Language::Spanish => format!(
                    "\"{title}\" establece la misma configuración con otro valor. Desactiva primero \"{title}\"."
                ),
                Language::French => format!(
                    "«\u{a0}{title}\u{a0}» définit le même paramètre avec une autre valeur. Désactivez d'abord «\u{a0}{title}\u{a0}»."
                ),
            }
        }
    }
}

/// `value` with `places` decimals and the regional decimal separator.
pub(crate) fn decimal(value: f64, places: usize) -> String {
    with_separator(&format!("{value:.places$}"), DECIMAL_SEPARATOR.get().copied().unwrap_or('.'))
}

/// `number`, written with `.`, written with `separator` instead.
fn with_separator(number: &str, separator: char) -> String {
    number.replace('.', separator.encode_utf8(&mut [0; 4]))
}

/// `1.5 GB`, `512 MB`: binary multiples with Windows' labels.
pub fn bytes_text(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes.max(0.0);
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{} {}", decimal(value, 1), UNITS[unit])
    }
}

/// Whether a new reading should ask for a redraw: the page shows readings
/// and the window can be seen. The readings of a window that can't be seen
/// (minimised, or on a locked or disconnected session) still go into
/// [`Trends`], so the first draw after it can be seen again has them all.
pub fn redraw_on_reading(page_shows_readings: bool, window_unseen: bool) -> bool {
    page_shows_readings && !window_unseen
}

/// Recent values of every sensor.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Trends {
    generation: u32,
    series: Vec<VecDeque<Option<f64>>>,
    /// Samples pushed since the sensor set last changed. Every series gets
    /// one value per push, so the oldest value kept is sample number
    /// `pushes - len`.
    pushes: u64,
}

impl Trends {
    /// Forgets every reading, as when the service goes away: what comes
    /// after is not a continuation, and its sensor set may reuse the IDs.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The sensor set the readings are of: the generation of the last push.
    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// The readings as far as they belong to the sensor set whose IDs the
    /// page has, or none. After a change of set the samples of the new one
    /// arrive before the new list does, and a row would take another
    /// sensor's readings for its own until the list is loaded.
    pub fn of_set(&self, generation: u32) -> &Self {
        // Empty and `const`: the same one every time, with nothing allocated.
        static NONE: Trends = Trends { generation: 0, series: Vec::new(), pushes: 0 };
        if self.generation() == generation { self } else { &NONE }
    }

    /// Adds one sample. A new sensor set starts the history over, because
    /// its IDs mean other sensors.
    pub fn push(&mut self, generation: u32, samples: &[Sample]) {
        if generation != self.generation {
            self.generation = generation;
            self.series.clear();
            self.pushes = 0;
        }
        self.pushes += 1;
        let sensor_count = samples.iter().map(|sample| sample.id as usize + 1).max().unwrap_or(0);
        if self.series.len() < sensor_count {
            self.series.resize_with(sensor_count, VecDeque::new);
        }
        // The values by sensor ID, so that each series is not searched for
        // its sample. Walked backwards so that the first sample of an ID
        // is the one kept, as it would be if each series looked for it.
        let mut by_id: Vec<Option<f64>> = vec![None; sensor_count];
        for sample in samples.iter().rev() {
            by_id[sample.id as usize] = sample.value;
        }
        for (id, series) in self.series.iter_mut().enumerate() {
            if series.len() == TREND_LEN {
                series.pop_front();
            }
            series.push_back(by_id.get(id).copied().flatten());
        }
    }

    /// The latest value of a sensor.
    pub fn latest(&self, id: u32) -> Option<f64> {
        self.series.get(id as usize)?.back().copied().flatten()
    }

    /// The recent values of a sensor, oldest first. A copy: for tests, the
    /// pages draw from [`Trends::numbered_chart_points`] and
    /// [`Trends::latest`].
    #[cfg(test)]
    pub fn series(&self, id: u32) -> Vec<Option<f64>> {
        self.series.get(id as usize).map(|s| s.iter().copied().collect()).unwrap_or_default()
    }

    /// The points of a sensor's trend line: the average of each complete
    /// [`CHART_BUCKET`] of samples, oldest first. Buckets are aligned to the
    /// sample count, not to the window, so a point never changes once drawn
    /// and the line moves only when a bucket completes. A bucket without a
    /// single reading is a gap.
    ///
    /// The oldest bucket may have lost samples to the window; it is averaged
    /// over what is left rather than dropped, so the number of points (and
    /// with it every segment's position) does not change between two
    /// completed buckets.
    ///
    /// Also returns the number of the first point, counted in buckets since
    /// the sensor set last changed, so a chart can give each point a place
    /// that does not move when newer points arrive.
    pub fn numbered_chart_points(&self, id: u32) -> (u64, Vec<Option<f64>>) {
        let Some(values) = self.series.get(id as usize).filter(|values| !values.is_empty()) else {
            return (0, Vec::new());
        };
        let size = CHART_BUCKET as u64;
        let end = self.pushes;
        let first = end - values.len() as u64;
        let start = first - first % size;
        let complete_end = end - end % size;
        let points = (start..complete_end)
            .step_by(CHART_BUCKET)
            .map(|bucket| {
                let from = (bucket.max(first) - first) as usize;
                let to = (bucket + size - first) as usize;
                // A running sum over the bucket: no list per point.
                let (sum, count) = values
                    .range(from..to)
                    .flatten()
                    .fold((0.0, 0_u32), |(sum, count), value| (sum + value, count + 1));
                (count > 0).then(|| sum / f64::from(count))
            })
            .collect();
        (start / size, points)
    }

    /// Lowest and highest recent value of a sensor.
    pub fn range(&self, id: u32) -> Option<(f64, f64)> {
        let values = self.series.get(id as usize)?.iter().flatten();
        values.fold(None, |range, value| match range {
            None => Some((*value, *value)),
            Some((low, high)) => Some((low.min(*value), high.max(*value))),
        })
    }
}

/// A headline sensor for the home page.
#[derive(Debug, Clone, PartialEq)]
pub struct Vital {
    /// What it measures, e.g. `Processor load`.
    pub label: &'static str,
    /// The sensor behind it.
    pub sensor: SensorInfo,
}

/// Picks the few sensors worth showing at a glance: one temperature and one
/// load per processor and graphics card, memory in use, and the first fan.
pub fn vitals(sensors: &SensorList, language: Language) -> Vec<Vital> {
    let pick = |class: DeviceClass, kind: SensorKind| {
        sensors.sensors.iter().find(|sensor| {
            sensor.kind == kind
                && sensors.devices.get(sensor.device as usize).is_some_and(|d| d.class == class)
        })
    };
    let wanted = [
        (
            language.pick(Text {
                en: "Processor load",
                pt_br: "Uso do processador",
                es: "Uso del procesador",
                fr: "Charge du processeur",
            }),
            DeviceClass::Cpu,
            SensorKind::Load,
        ),
        (
            language.pick(Text {
                en: "Processor temperature",
                pt_br: "Temperatura do processador",
                es: "Temperatura del procesador",
                fr: "Température du processeur",
            }),
            DeviceClass::Cpu,
            SensorKind::Temperature,
        ),
        (
            language.pick(Text {
                en: "Graphics load",
                pt_br: "Uso da placa de vídeo",
                es: "Uso de la tarjeta gráfica",
                fr: "Charge de la carte graphique",
            }),
            DeviceClass::Gpu,
            SensorKind::Load,
        ),
        (
            language.pick(Text {
                en: "Graphics temperature",
                pt_br: "Temperatura da placa de vídeo",
                es: "Temperatura de la tarjeta gráfica",
                fr: "Température de la carte graphique",
            }),
            DeviceClass::Gpu,
            SensorKind::Temperature,
        ),
        (
            language.pick(Text {
                en: "Memory in use",
                pt_br: "Memória em uso",
                es: "Memoria en uso",
                fr: "Mémoire utilisée",
            }),
            DeviceClass::Memory,
            SensorKind::Load,
        ),
        (
            language.pick(Text {
                en: "Storage temperature",
                pt_br: "Temperatura do armazenamento",
                es: "Temperatura del almacenamiento",
                fr: "Température du stockage",
            }),
            DeviceClass::Storage,
            SensorKind::Temperature,
        ),
        (
            language.pick(Text {
                en: "Fan speed",
                pt_br: "Velocidade da ventoinha",
                es: "Velocidad del ventilador",
                fr: "Vitesse du ventilateur",
            }),
            DeviceClass::Board,
            SensorKind::Fan,
        ),
    ];
    wanted
        .into_iter()
        .filter_map(|(label, class, kind)| {
            pick(class, kind).map(|sensor| Vital { label, sensor: sensor.clone() })
        })
        .collect()
}

/// The value range a chart of `kind` always includes, so that a steady
/// reading draws a calm line instead of magnified noise.
pub fn chart_scale(kind: SensorKind) -> (Option<f64>, Option<f64>) {
    match kind {
        SensorKind::Load | SensorKind::Duty | SensorKind::Level => (Some(0.0), Some(100.0)),
        SensorKind::Temperature => (Some(20.0), Some(100.0)),
        _ => (Some(0.0), None),
    }
}

/// Now, in seconds since the Unix epoch: the `now` the page hands to
/// [`ago_text`] and the other functions here that take one, so that they stay
/// pure. A clock before the epoch reads as 0.
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs())
}

/// `41 s ago`, `2 h 5 min ago` / `Há 41 s`, `Há 2 h 5 min`.
pub fn ago_text(now_unix: u64, then_unix: u64, language: Language) -> String {
    syspilot_text::format::ago(language, now_unix, then_unix)
}

/// The badge for a line of history.
pub fn history_badge(kind: HistoryKind, language: Language) -> Badge {
    let (text, tone) = match kind {
        HistoryKind::Applied => (
            language.pick(Text {
                en: "Applied",
                pt_br: "Aplicado",
                es: "Aplicado",
                fr: "Appliqué",
            }),
            Tone::Good,
        ),
        HistoryKind::Restored => (
            language.pick(Text {
                en: "Restored",
                pt_br: "Restaurado",
                es: "Restaurado",
                fr: "Rétabli",
            }),
            Tone::Good,
        ),
        HistoryKind::Reverted => (
            language.pick(Text {
                en: "Turned off",
                pt_br: "Desativado",
                es: "Desactivado",
                fr: "Désactivé",
            }),
            Tone::Neutral,
        ),
        HistoryKind::Contested => (keeps_changing(language), Tone::Caution),
        HistoryKind::Refused => (
            language.pick(Text {
                en: "Blocked by Windows",
                pt_br: "Bloqueado pelo Windows",
                es: "Bloqueado por Windows",
                fr: "Bloqué par Windows",
            }),
            Tone::Bad,
        ),
        HistoryKind::Failed => (
            language.pick(Text { en: "Failed", pt_br: "Falhou", es: "Error", fr: "Échec" }),
            Tone::Bad,
        ),
    };
    Badge { text, tone }
}

/// One key per line of `events` (newest first), for the page to tell its rows
/// apart: they have no ID of their own, so the key is the time, entry, kind and
/// detail, plus how many identical lines are older than it.
///
/// Counting from the oldest end keeps a row's key when the list changes at
/// either end: a line added at the top doesn't touch the lines below it, and
/// the service dropping its oldest line (the page asks for a fixed number, so
/// that happens on every new line once the history is full) doesn't shift the
/// rest. A position-based key did, and rebuilt every row, losing a selection in
/// a detail line. Only the twin of a dropped line, an identical event in the
/// same second, gets a new key.
pub fn history_keys(events: &[HistoryEvent]) -> Vec<String> {
    let mut older_twins: HashMap<String, usize> = HashMap::new();
    let mut keys: Vec<String> = events
        .iter()
        .rev()
        .map(|event| {
            let line =
                format!("{}-{}-{:?}-{}", event.unix_secs, event.id, event.kind, event.detail);
            let seen = older_twins.entry(line.clone()).or_default();
            let key = format!("{line}-{seen}");
            *seen += 1;
            key
        })
        .collect();
    keys.reverse();
    keys
}

/// What the History page calls the tuning of the device with `key`.
fn tuning_history_title(snapshot: &Snapshot, key: &str, language: Language) -> String {
    let mut devices = snapshot.status.iter().flat_map(|status| &status.tuning.devices);
    devices.find(|device| device.key == key).map_or_else(
        || {
            language
                .pick(Text {
                    en: "Tuning",
                    pt_br: "Ajuste fino",
                    es: "Ajuste fino",
                    fr: "Réglage fin",
                })
                .to_owned()
        },
        |device| match language {
            Language::English => format!("Tuning of {}", device.name),
            Language::PortugueseBrazil => format!("Ajuste fino de {}", device.name),
            Language::Spanish => format!("Ajuste fino de {}", device.name),
            Language::French => format!("Réglage fin de {}", device.name),
        },
    )
}

/// The name of an entry: its localized catalog title, its custom action title,
/// or (for an entry that no longer exists) its ID.
pub fn entry_title(snapshot: &Snapshot, id: &str, language: Language) -> String {
    if id.is_empty() {
        return "SysPilot".to_owned();
    }
    if id == POWER_HISTORY_ID {
        return language
            .pick(Text {
                en: power::HISTORY_TITLE,
                pt_br: "Configurações de energia",
                es: "Configuración de energía",
                fr: "Paramètres d'alimentation",
            })
            .to_owned();
    }
    // The page's own name: these lines are about the settings it shows.
    if id == REGION_HISTORY_ID {
        return category_name(Category::Region, language).to_owned();
    }
    if id == MMAGENT_HISTORY_ID {
        return mmagent::title(language).to_owned();
    }
    if let Some(key) = tuning_history_device(id) {
        return tuning_history_title(snapshot, key, language);
    }
    snapshot
        .catalog
        .get(id)
        .map(|tweak| tweak_title(tweak, language))
        .or_else(|| snapshot.custom_action(id).map(|custom| custom.title.clone()))
        .unwrap_or_else(|| id.to_owned())
}

/// How many tweaks of a category are on, and how many there are, counting
/// what is visible at `level` and leaving out checks.
pub fn category_count(snapshot: &Snapshot, category: Category, level: ViewLevel) -> (usize, usize) {
    count_in(snapshot, &enabled_ids(snapshot), category, level)
}

/// The IDs of the entries that are turned on, to look a tweak up in as it is
/// counted instead of searching the states for each one.
fn enabled_ids(snapshot: &Snapshot) -> HashSet<&str> {
    snapshot
        .states
        .iter()
        .filter(|status| status.enabled)
        .map(|status| status.id.as_str())
        .collect()
}

/// [`category_count`] with the entries that are on already collected.
fn count_in(
    snapshot: &Snapshot,
    enabled: &HashSet<&str>,
    category: Category,
    level: ViewLevel,
) -> (usize, usize) {
    let tweaks = snapshot
        .catalog
        .tweaks
        .iter()
        .filter(|tweak| tweak.category == category && !tweak.audit && visible_at(tweak, level));
    tweaks.fold((0, 0), |(on, all), tweak| {
        (on + usize::from(enabled.contains(tweak.id.as_str())), all + 1)
    })
}

/// One card of the home page: a category and how many of its tweaks are on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CategoryCount {
    /// The category.
    pub category: Category,
    /// Tweaks turned on.
    pub on: usize,
    /// Tweaks in all, not counting checks; zero for a category of checks.
    pub all: usize,
}

/// What the home page shows of the entry states and the sensor list. The page
/// draws again with every reading, but none of this changes with one: it is
/// worked out when the data is loaded or the level changes, not on every
/// draw.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HomeSummary {
    /// The headline numbers.
    pub overview: Overview,
    /// What needs the user's attention.
    pub attention: Vec<AttentionItem>,
    /// The categories with something to show at the level, in page order.
    pub categories: Vec<CategoryCount>,
    /// The sensors whose readings the page shows at a glance.
    pub vitals: Vec<Vital>,
}

impl HomeSummary {
    /// The summary of `snapshot` as shown at `level` in `language`.
    pub fn new(snapshot: &Snapshot, level: ViewLevel, language: Language) -> Self {
        let enabled = enabled_ids(snapshot);
        let tweaks = tweak_index(snapshot);
        let categories = categories(snapshot, level)
            .into_iter()
            .map(|category| {
                let (on, all) = count_in(snapshot, &enabled, category, level);
                CategoryCount { category, on, all }
            })
            .collect();
        Self {
            overview: overview(snapshot, &tweaks),
            attention: attention(snapshot, &tweaks, language),
            categories,
            vitals: vitals(&snapshot.sensors, language),
        }
    }
}

/// Whether a sensor is one of many of its kind on a device (one per
/// processor thread or core), told by a numbered part in its key such as
/// `cpu.thread12.load` or `cpu.core3.temp`. Those are shown folded away.
fn is_per_unit_sensor(key: &str) -> bool {
    key.split('.').any(|part| {
        ["thread", "core"].iter().any(|unit| {
            part.strip_prefix(unit).is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
            })
        })
    })
}

/// Whether a sensor is a raw input of the board's monitoring chip whose
/// meaning depends on how the board is wired: an auxiliary temperature
/// input may be connected to nothing and read over 100 °C, a voltage input
/// has no fixed rail, a duty output may drive no fan. Until a description
/// of the board says what they are, they are detail, and never coloured.
pub fn is_raw_board_input(key: &str) -> bool {
    ["board.temp.auxtin", "board.vin", "board.pwm"].iter().any(|raw| key.starts_with(raw))
}

/// The sensors of one device the user has not hidden, split into the ones
/// always shown and the detail that is folded away: per-unit readings and
/// raw board inputs.
#[derive(Debug, Default, PartialEq)]
pub struct DeviceSensors<'a> {
    /// Always shown.
    pub main: Vec<&'a SensorInfo>,
    /// Folded away: per-unit readings and raw board inputs.
    pub per_unit: Vec<&'a SensorInfo>,
}

/// The sensors of every device the user has not hidden, one entry per device
/// in [`SensorList::devices`] order, each in the service's order. One pass
/// over the sensors, which the page makes on every sample. A sensor of a
/// device the list does not have is left out.
pub fn sensors_by_device<'a>(
    sensors: &'a SensorList,
    hidden: &BTreeSet<String>,
) -> Vec<DeviceSensors<'a>> {
    let mut groups: Vec<DeviceSensors<'a>> =
        sensors.devices.iter().map(|_| DeviceSensors::default()).collect();
    for sensor in sensors.sensors.iter().filter(|sensor| !hidden.contains(&sensor.key)) {
        let Some(group) = groups.get_mut(sensor.device as usize) else { continue };
        if is_per_unit_sensor(&sensor.key) || is_raw_board_input(&sensor.key) {
            group.per_unit.push(sensor);
        } else {
            group.main.push(sensor);
        }
    }
    groups
}

/// The sensors of this PC the user hid, in the service's order. A hidden
/// key this PC no longer reports is left out: there is nothing to show.
pub fn hidden_sensors<'a>(
    sensors: &'a SensorList,
    hidden: &BTreeSet<String>,
) -> Vec<&'a SensorInfo> {
    sensors.sensors.iter().filter(|sensor| hidden.contains(&sensor.key)).collect()
}

/// Whether a temperature is high enough to colour. A raw board input is
/// not: what it measures is not known, so neither is what is high for it.
pub fn reading_tone(sensor: &SensorInfo, value: Option<f64>) -> Tone {
    match (value, sensor.kind) {
        _ if is_raw_board_input(&sensor.key) => Tone::Neutral,
        (Some(v), SensorKind::Temperature) if v >= 90.0 => Tone::Bad,
        (Some(v), SensorKind::Temperature) if v >= 80.0 => Tone::Caution,
        _ => Tone::Neutral,
    }
}

/// Why fans are not controlled on this PC, in the order the user can act on
/// it: a build without the feature cannot be fixed by anything on the PC, a
/// missing driver can, and a board that is not validated cannot be fixed
/// from the app at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanGate {
    /// Colour meaning of the explanation.
    pub tone: Tone,
    /// The explanation, as sentences.
    pub text: String,
    /// Whether installing or updating PawnIO is the way out, which makes
    /// the page offer "Get PawnIO".
    pub needs_driver: bool,
}

/// Ends `text` with a full stop, keeping its capitals as written.
fn with_full_stop(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() || ends_a_sentence(text) { text.to_owned() } else { format!("{text}.") }
}

/// What stops fan control, or `None` when the service follows curves.
///
/// Precedence: the build, then the driver (the service's own reason would
/// only repeat it, with less detail), then the board.
pub fn fan_gate(status: &ServiceStatus, language: Language) -> Option<FanGate> {
    if status.fans.availability == FanAvailability::NotInBuild {
        return Some(FanGate {
            tone: Tone::Neutral,
            text: language
                .pick(Text {
                    en: "This build of SysPilot can't control fans. Fan control is left out of releases until it has been checked on real hardware, so the BIOS stays in charge of every fan.",
                    pt_br: "Esta compilação do SysPilot não pode controlar ventoinhas. O controle de ventoinhas fica fora das versões oficiais até ser verificado em hardware real, então a BIOS continua no comando de todas as ventoinhas.",
                    es: "Esta compilación de SysPilot no puede controlar ventiladores. El control de ventiladores queda fuera de las versiones publicadas hasta que se compruebe en hardware real, así que la BIOS sigue a cargo de todos los ventiladores.",
                    fr: "Cette version de SysPilot ne peut pas contrôler les ventilateurs. Le contrôle des ventilateurs est exclu des versions publiées tant qu'il n'a pas été vérifié sur du vrai matériel\u{a0}; le BIOS garde donc la main sur tous les ventilateurs.",
                })
                .to_owned(),
            needs_driver: false,
        });
    }
    let driver = match &status.driver {
        DriverState::Ready { .. } => None,
        DriverState::Missing => Some((
            Tone::Caution,
            language
                .pick(Text {
                    en: "PawnIO isn't installed. SysPilot reads fan speeds and sets their duty through it.",
                    pt_br: "O PawnIO não está instalado. O SysPilot lê a velocidade das ventoinhas e define o ciclo delas por meio dele.",
                    es: "PawnIO no está instalado. SysPilot lee la velocidad de los ventiladores y ajusta su ciclo a través de él.",
                    fr: "PawnIO n'est pas installé. SysPilot lit la vitesse des ventilateurs et règle leur cycle par son intermédiaire.",
                })
                .to_owned(),
        )),
        DriverState::TooOld { version, required } => {
            Some((Tone::Caution, driver_too_old_text(version, required, language)))
        }
        DriverState::Failed { error } => Some((Tone::Bad, driver_failed_text(error, language))),
    };
    if let Some((tone, why)) = driver {
        let prefix = language.pick(Text {
            en: "Fan control is off.",
            pt_br: "O controle de ventoinhas está desativado.",
            es: "El control de ventiladores está desactivado.",
            fr: "Le contrôle des ventilateurs est désactivé.",
        });
        return Some(FanGate { tone, text: format!("{prefix} {why}"), needs_driver: true });
    }
    match &status.fans.availability {
        FanAvailability::ReadOnly { reason } => Some(FanGate {
            tone: Tone::Neutral,
            text: {
                let lead = language.pick(Text {
                    en: "Fan control is off for this board.",
                    pt_br: "O controle de ventoinhas está desativado para esta placa.",
                    es: "El control de ventiladores está desactivado para esta placa.",
                    fr: "Le contrôle des ventilateurs est désactivé pour cette carte mère.",
                });
                format!("{lead} {}", fan_read_only_text(reason, language))
            },
            needs_driver: false,
        }),
        FanAvailability::NotInBuild | FanAvailability::Controllable => None,
    }
}

/// Why the fans are read-only, as a sentence in `language`.
pub fn fan_read_only_text(reason: &FanReadOnly, language: Language) -> String {
    match reason {
        FanReadOnly::NeedsDriver => language
            .pick(Text {
                en: "PawnIO can't be used.",
                pt_br: "O PawnIO não pode ser usado.",
                es: "PawnIO no se puede usar.",
                fr: "PawnIO ne peut pas être utilisé.",
            })
            .to_owned(),
        FanReadOnly::NoBoardName => language
            .pick(Text {
                en: "The board's name couldn't be read.",
                pt_br: "Não foi possível ler o nome da placa.",
                es: "No se pudo leer el nombre de la placa.",
                fr: "Le nom de la carte mère n'a pas pu être lu.",
            })
            .to_owned(),
        FanReadOnly::ChipWithoutControl { chip } => match language {
            Language::English => {
                format!("The board's sensor chip is {chip}, which has no fan control.")
            }
            Language::PortugueseBrazil => format!(
                "O chip de sensores da placa é o {chip}, que não tem controle de ventoinhas."
            ),
            Language::Spanish => format!(
                "El chip de sensores de la placa es {chip}, que no tiene control de ventiladores."
            ),
            Language::French => format!(
                "La puce de capteurs de la carte mère est {chip}, qui ne permet pas de contrôler les ventilateurs."
            ),
        },
        FanReadOnly::NoChip => language
            .pick(Text {
                en: "No supported sensor chip was found on the board.",
                pt_br: "Nenhum chip de sensores compatível foi encontrado na placa.",
                es: "No se encontró ningún chip de sensores compatible en la placa.",
                fr: "Aucune puce de capteurs prise en charge n'a été trouvée sur la carte mère.",
            })
            .to_owned(),
        FanReadOnly::NotInCatalog => language
            .pick(Text {
                en: "The board isn't in the board catalog.",
                pt_br: "A placa não está no catálogo de placas.",
                es: "La placa no está en el catálogo de placas.",
                fr: "La carte mère ne figure pas dans le catalogue des cartes.",
            })
            .to_owned(),
        FanReadOnly::NotValidated => language
            .pick(Text {
                en: "The board's entry hasn't been validated.",
                pt_br: "A entrada da placa ainda não foi validada.",
                es: "La entrada de la placa aún no se ha validado.",
                fr: "L'entrée de la carte mère n'a pas encore été validée.",
            })
            .to_owned(),
        FanReadOnly::ChipMismatch { catalog, detected } => match language {
            Language::English => {
                format!("The board's entry is for {catalog}, but the board has {detected}.")
            }
            Language::PortugueseBrazil => {
                format!("A entrada da placa é para o {catalog}, mas a placa tem o {detected}.")
            }
            Language::Spanish => {
                format!("La entrada de la placa es para {catalog}, pero la placa tiene {detected}.")
            }
            Language::French => format!(
                "L'entrée de la carte mère est prévue pour la puce {catalog}, mais la carte a la puce {detected}."
            ),
        },
        FanReadOnly::CatalogUnread { detail } => {
            let lead = language.pick(Text {
                en: "The board catalog couldn't be read.",
                pt_br: "Não foi possível ler o catálogo de placas.",
                es: "No se pudo leer el catálogo de placas.",
                fr: "Le catalogue des cartes n'a pas pu être lu.",
            });
            with_detail(lead, detail)
        }
    }
}

/// The line under the page title: what the page shows, and for which board.
pub fn fan_page_subtitle(board: &str, language: Language) -> String {
    let about = language.pick(Text {
        en: "Each fan's speed, the curve that drives it and whether SysPilot follows it.",
        pt_br: "A velocidade de cada ventoinha, a curva que a controla e se o SysPilot a segue.",
        es: "La velocidad de cada ventilador, la curva que lo controla y si SysPilot la sigue.",
        fr: "La vitesse de chaque ventilateur, la courbe qui le pilote et si SysPilot la suit.",
    });
    match board.trim() {
        "" => about.to_owned(),
        board => format!("{board}. {about}"),
    }
}

/// What the page says when there are no fan channels to list. A build
/// without fan control never reads the board, so it says nothing about it.
pub fn fan_channels_missing_text(fans: &FanStatus, language: Language) -> String {
    let board = fans.board.trim();
    if fans.availability == FanAvailability::NotInBuild {
        language
            .pick(Text {
                en: "Fan speeds are on the Sensors page.",
                pt_br: "As velocidades das ventoinhas estão na página Sensores.",
                es: "Las velocidades de los ventiladores están en la página Sensores.",
                fr: "Les vitesses des ventilateurs sont sur la page Capteurs.",
            })
            .to_owned()
    } else if board.is_empty() {
        language
            .pick(Text {
                en: "This PC's board isn't in the board catalog, so there are no fan channels to show here. Raw fan speeds are on the Sensors page.",
                pt_br: "A placa-mãe deste PC não está no catálogo de placas, portanto não há canais de ventoinha para exibir aqui. As velocidades brutas estão na página Sensores.",
                es: "La placa de este PC no está en el catálogo de placas, así que aquí no hay canales de ventilador que mostrar. Las velocidades sin procesar están en la página Sensores.",
                fr: "La carte mère de ce PC n'est pas dans le catalogue des cartes, il n'y a donc aucun canal de ventilateur à afficher ici. Les vitesses brutes sont sur la page Capteurs.",
            })
            .to_owned()
    } else {
        match language {
            Language::English => format!(
                "The catalog lists no fan channels for {board}. Raw fan speeds are on the Sensors page."
            ),
            Language::PortugueseBrazil => format!(
                "O catálogo não lista canais de ventoinha para {board}. As velocidades brutas estão na página Sensores."
            ),
            Language::Spanish => format!(
                "El catálogo no incluye canales de ventilador para {board}. Las velocidades sin procesar están en la página Sensores."
            ),
            Language::French => format!(
                "Le catalogue ne contient aucun canal de ventilateur pour {board}. Les vitesses brutes sont sur la page Capteurs."
            ),
        }
    }
}

/// How one fan channel stands, as a badge and a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanState {
    /// Short label, from the glossary in `docs/ui-glossary.md`.
    pub badge: Badge,
    /// The state in words, with the duty SysPilot asks for when it does.
    pub text: String,
}

/// The state of a channel in words.
///
/// The phase says who holds the channel; `active` and the curve say why the
/// BIOS holds it when it does.
pub fn fan_state(channel: &FanChannelStatus, language: Language) -> FanState {
    let target = channel.target_duty_pct.map_or(String::new(), |duty| {
        let duty = syspilot_text::format::percent(language, duty);
        match language {
            Language::English => format!(" SysPilot is asking for {duty}."),
            Language::PortugueseBrazil => format!(" O SysPilot está pedindo {duty}."),
            Language::Spanish => format!(" SysPilot pide el {duty}."),
            Language::French => format!(" SysPilot demande {duty}."),
        }
    });
    let (badge, text) = match channel.phase {
        FanPhase::Manual => (
            Badge { text: language.pick(Text {
                en: "Following curve",
                pt_br: "Seguindo a curva",
                es: "Siguiendo la curva",
                fr: "Suit la courbe",
            }), tone: Tone::Good },
            format!(
                "{}{target}",
                language.pick(Text {
                    en: "Following its curve.",
                    pt_br: "Seguindo a curva.",
                    es: "Sigue su curva.",
                    fr: "Suit sa courbe.",
                })
            ),
        ),
        FanPhase::FailSafe => (
            Badge { text: language.pick(Text {
                en: "Full speed",
                pt_br: "Velocidade máxima",
                es: "Velocidad máxima",
                fr: "Pleine vitesse",
            }), tone: Tone::Caution },
            format!(
                "{}{target}",
                language.pick(Text {
                    en: "Held at full speed because a temperature that drives its curve can't be read.",
                    pt_br: "Mantida em velocidade máxima porque não foi possível ler uma temperatura da curva.",
                    es: "A velocidad máxima porque no se puede leer una temperatura que controla su curva.",
                    fr: "Maintenu à pleine vitesse car une température qui pilote sa courbe ne peut pas être lue.",
                })
            ),
        ),
        FanPhase::ReleasePending => (
            Badge {
                text: language.pick(Text {
                    en: "Release pending",
                    pt_br: "Devolução pendente",
                    es: "Devolución pendiente",
                    fr: "Restitution en attente",
                }),
                tone: Tone::Caution,
            },
            language
                .pick(Text {
                    en: "Handing this fan back to the BIOS didn't work. SysPilot tries again.",
                    pt_br: "Não foi possível devolver esta ventoinha para a BIOS. O SysPilot tentará novamente.",
                    es: "No se pudo devolver este ventilador a la BIOS. SysPilot lo vuelve a intentar.",
                    fr: "La restitution de ce ventilateur au BIOS a échoué. SysPilot réessaie.",
                })
                .to_owned(),
        ),
        FanPhase::Blocked => (
            Badge { text: language.pick(Text {
                en: "Left alone",
                pt_br: "Deixada como está",
                es: "Se deja como está",
                fr: "Laissé tel quel",
            }), tone: Tone::Caution },
            language
                .pick(Text {
                    en: "This fan was already in manual mode when SysPilot found it, with no saved setting to put back, so SysPilot doesn't touch it.",
                    pt_br: "Esta ventoinha já estava em modo manual quando o SysPilot a encontrou, sem configuração salva para restaurar, então o SysPilot não a altera.",
                    es: "Este ventilador ya estaba en modo manual cuando SysPilot lo encontró, sin una configuración guardada que restaurar, así que SysPilot no lo toca.",
                    fr: "Ce ventilateur était déjà en mode manuel quand SysPilot l'a trouvé, sans paramètre enregistré à rétablir\u{a0}; SysPilot n'y touche donc pas.",
                })
                .to_owned(),
        ),
        FanPhase::Bios if channel.curve.is_empty() => (
            Badge { text: language.pick(Text {
                en: "BIOS control",
                pt_br: "Controle da BIOS",
                es: "Control de la BIOS",
                fr: "Contrôle par le BIOS",
            }), tone: Tone::Neutral },
            language
                .pick(Text {
                    en: "The BIOS controls this fan. The profile has no curve for it.",
                    pt_br: "A BIOS controla esta ventoinha. O perfil não tem curva para ela.",
                    es: "La BIOS controla este ventilador. El perfil no tiene una curva para él.",
                    fr: "Le BIOS contrôle ce ventilateur. Le profil n'a pas de courbe pour lui.",
                })
                .to_owned(),
        ),
        FanPhase::Bios if !channel.active => (
            Badge { text: language.pick(Text {
                en: "BIOS control",
                pt_br: "Controle da BIOS",
                es: "Control de la BIOS",
                fr: "Contrôle par le BIOS",
            }), tone: Tone::Neutral },
            language
                .pick(Text {
                    en: "The BIOS controls this fan. Its curve is shown but not followed.",
                    pt_br: "A BIOS controla esta ventoinha. A curva é exibida, mas não seguida.",
                    es: "La BIOS controla este ventilador. Su curva se muestra, pero no se sigue.",
                    fr: "Le BIOS contrôle ce ventilateur. Sa courbe est affichée mais pas suivie.",
                })
                .to_owned(),
        ),
        FanPhase::Bios => (
            Badge { text: language.pick(Text {
                en: "BIOS control",
                pt_br: "Controle da BIOS",
                es: "Control de la BIOS",
                fr: "Contrôle par le BIOS",
            }), tone: Tone::Neutral },
            language.pick(Text {
                en: "Handed back to the BIOS.",
                pt_br: "Devolvida à BIOS.",
                es: "Devuelto a la BIOS.",
                fr: "Rendu au BIOS.",
            }).to_owned(),
        ),
    };
    FanState { badge, text }
}

/// The problem of a channel as sentences for the page, if it has one.
/// Technical words (a driver's error, a sensor key) follow a lead in
/// `language`, as they are.
pub fn fan_problem_text(channel: &FanChannelStatus, language: Language) -> Option<String> {
    let problem = channel.problem.as_ref()?;
    let colon = syspilot_text::format::colon(language);
    let bus_note = |without_bus: bool| {
        if without_bus {
            format!(
                " {}",
                language.pick(Text {
                    en: "Another program is holding the hardware bus, so SysPilot didn't wait for it.",
                    pt_br: "Outro programa está ocupando o barramento de hardware, então o SysPilot não esperou por ele.",
                    es: "Otro programa está ocupando el bus de hardware, así que SysPilot no esperó a que lo liberara.",
                    fr: "Un autre programme occupe le bus matériel, SysPilot ne l'a donc pas attendu.",
                })
            )
        } else {
            String::new()
        }
    };
    let text = match problem {
        FanProblem::Technical(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            let label = language.pick(Text {
                en: "Problem",
                pt_br: "Problema",
                es: "Problema",
                fr: "Problème",
            });
            format!("{label}{colon} {}", with_full_stop(text))
        }
        FanProblem::StepFailed { step, error } => {
            format!("{}{colon} {}", fan_step_text(*step, language), with_full_stop(error))
        }
        FanProblem::FullSpeed { reason, without_bus } => format!(
            "{} {}{}",
            language.pick(Text {
                en: "The fan runs at full speed because something went wrong.",
                pt_br: "A ventoinha está na velocidade máxima porque algo deu errado.",
                es: "El ventilador funciona a máxima velocidad porque algo falló.",
                fr: "Le ventilateur tourne à pleine vitesse, car quelque chose a échoué.",
            }),
            with_full_stop(reason),
            bus_note(*without_bus)
        ),
        FanProblem::HeldAtFullSpeed { cause, without_bus } => {
            let lead = language.pick(Text {
                en: "The fan stays at full speed until the BIOS settings can be put back.",
                pt_br: "A ventoinha fica na velocidade máxima até que as configurações da BIOS possam ser restauradas.",
                es: "El ventilador se mantiene a máxima velocidad hasta que se pueda restaurar la configuración de la BIOS.",
                fr: "Le ventilateur reste à pleine vitesse jusqu'à ce que les paramètres du BIOS puissent être rétablis.",
            });
            let cause = cause
                .as_ref()
                .map(|(step, error)| {
                    format!(" {}{colon} {}", fan_step_text(*step, language), with_full_stop(error))
                })
                .unwrap_or_default();
            format!("{lead}{cause}{}", bus_note(*without_bus))
        }
        FanProblem::HandedBackWithoutBus => language
            .pick(Text {
                en: "Another program is holding the hardware bus, so SysPilot handed the fan back to the BIOS without waiting for it.",
                pt_br: "Outro programa está ocupando o barramento de hardware, então o SysPilot devolveu a ventoinha à BIOS sem esperar por ele.",
                es: "Otro programa está ocupando el bus de hardware, así que SysPilot devolvió el ventilador a la BIOS sin esperar.",
                fr: "Un autre programme occupe le bus matériel, SysPilot a donc rendu le ventilateur au BIOS sans l'attendre.",
            })
            .to_owned(),
        FanProblem::Halted => language
            .pick(Text {
                en: "Fan control stopped after an internal error and stays off until the service restarts.",
                pt_br: "O controle das ventoinhas parou após um erro interno e fica desligado até o serviço reiniciar.",
                es: "El control de los ventiladores se detuvo tras un error interno y seguirá desactivado hasta que el servicio se reinicie.",
                fr: "Le contrôle des ventilateurs s'est arrêté après une erreur interne et reste désactivé jusqu'au redémarrage du service.",
            })
            .to_owned(),
        FanProblem::ManualWithoutOriginal { duty_pct } => {
            let duty_pct = syspilot_text::format::percent(language, duty_pct);
            match language {
            Language::English => format!(
                "The fan was found set by hand to {duty_pct} with no saved BIOS settings, so SysPilot leaves it alone."
            ),
            Language::PortugueseBrazil => format!(
                "A ventoinha estava fixada manualmente em {duty_pct} sem configurações da BIOS salvas, então o SysPilot não mexe nela."
            ),
            Language::Spanish => format!(
                "El ventilador estaba fijado a mano al {duty_pct} sin una configuración de la BIOS guardada, así que SysPilot no lo toca."
            ),
            Language::French => format!(
                "Le ventilateur était réglé à la main à {duty_pct} sans paramètres du BIOS enregistrés, SysPilot n'y touche donc pas."
            ),
            }
        }
    };
    Some(text)
}

/// A step of fan control that failed, as the start of a sentence.
fn fan_step_text(step: FanStep, language: Language) -> &'static str {
    language.pick(match step {
        FanStep::ReadingState => Text {
            en: "The channel's state couldn't be read",
            pt_br: "Não foi possível ler o estado do canal",
            es: "No se pudo leer el estado del canal",
            fr: "L'état du canal n'a pas pu être lu",
        },
        FanStep::ReadingOriginal => Text {
            en: "The BIOS settings couldn't be read",
            pt_br: "Não foi possível ler as configurações da BIOS",
            es: "No se pudo leer la configuración de la BIOS",
            fr: "Les paramètres du BIOS n'ont pas pu être lus",
        },
        FanStep::SavingOriginal => Text {
            en: "The BIOS settings couldn't be saved",
            pt_br: "Não foi possível salvar as configurações da BIOS",
            es: "No se pudo guardar la configuración de la BIOS",
            fr: "Les paramètres du BIOS n'ont pas pu être enregistrés",
        },
        FanStep::ReadingStoredOriginal => Text {
            en: "The saved BIOS settings couldn't be read",
            pt_br: "Não foi possível ler as configurações da BIOS salvas",
            es: "No se pudo leer la configuración de la BIOS guardada",
            fr: "Les paramètres du BIOS enregistrés n'ont pas pu être lus",
        },
        FanStep::FollowingCurve => Text {
            en: "The curve couldn't be followed",
            pt_br: "Não foi possível seguir a curva",
            es: "No se pudo seguir la curva",
            fr: "La courbe n'a pas pu être suivie",
        },
        FanStep::TakingControl => Text {
            en: "SysPilot couldn't take control of the fan",
            pt_br: "O SysPilot não conseguiu assumir o controle da ventoinha",
            es: "SysPilot no pudo tomar el control del ventilador",
            fr: "SysPilot n'a pas pu prendre le contrôle du ventilateur",
        },
        FanStep::SettingDuty => Text {
            en: "The fan's duty couldn't be set",
            pt_br: "Não foi possível definir o ciclo da ventoinha",
            es: "No se pudo establecer el ciclo del ventilador",
            fr: "Le cycle du ventilateur n'a pas pu être défini",
        },
        FanStep::RaisingToMinimum => Text {
            en: "The fan couldn't be raised to its lowest allowed duty",
            pt_br: "Não foi possível elevar a ventoinha ao ciclo mínimo permitido",
            es: "No se pudo subir el ventilador a su ciclo mínimo permitido",
            fr: "Le ventilateur n'a pas pu être relevé à son cycle minimal autorisé",
        },
        FanStep::WritingFullSpeed => Text {
            en: "The fan couldn't be set to full speed",
            pt_br: "Não foi possível colocar a ventoinha na velocidade máxima",
            es: "No se pudo poner el ventilador a máxima velocidad",
            fr: "Le ventilateur n'a pas pu être mis à pleine vitesse",
        },
        FanStep::RestoringBios => Text {
            en: "The BIOS settings couldn't be put back",
            pt_br: "Não foi possível restaurar as configurações da BIOS",
            es: "No se pudo restaurar la configuración de la BIOS",
            fr: "Les paramètres du BIOS n'ont pas pu être rétablis",
        },
        FanStep::ClearingStoredOriginal => Text {
            en: "The saved BIOS settings couldn't be deleted",
            pt_br: "Não foi possível excluir as configurações da BIOS salvas",
            es: "No se pudo eliminar la configuración de la BIOS guardada",
            fr: "Les paramètres du BIOS enregistrés n'ont pas pu être supprimés",
        },
    })
}

/// What a channel's curve is driven by and how low it may go. `None` for a
/// channel without a curve: it has no sensor, and its lowest duty only
/// matters once a curve drives it, so the line would be noise.
pub fn fan_limits_text(channel: &FanChannelStatus, language: Language) -> Option<String> {
    if channel.sources.is_empty() {
        return None;
    }
    let joined = channel.sources.join(", ");
    let sources = match language {
        Language::English => format!("Driven by the hottest of {joined}."),
        Language::PortugueseBrazil => format!("Controlada pela maior temperatura de {joined}."),
        Language::Spanish => format!("Controlado por la temperatura más alta de {joined}."),
        Language::French => format!("Piloté par la plus haute température parmi {joined}."),
    };
    Some(if channel.min_duty_pct == 0 {
        sources
    } else {
        let lowest = syspilot_text::format::percent(language, channel.min_duty_pct);
        match language {
            Language::English => format!("{sources} Never below {lowest}."),
            Language::PortugueseBrazil => format!("{sources} Nunca abaixo de {lowest}."),
            Language::Spanish => format!("{sources} Nunca por debajo del {lowest}."),
            Language::French => format!("{sources} Jamais sous {lowest}."),
        }
    })
}

/// The live numbers of one fan channel.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FanReadings {
    /// Fan speed, RPM, from the tachometer sensor.
    pub speed: Option<f64>,
    /// Duty the chip drives, percent, from the channel's duty sensor.
    pub duty: Option<f64>,
    /// The hottest of the curve's temperature sources, degrees Celsius.
    pub temperature: Option<f64>,
}

/// Joins a channel to its sensors by key. A sensor of the wrong kind under
/// the key counts as missing: showing a voltage as RPM would be worse than
/// showing nothing.
pub fn fan_readings(
    channel: &FanChannelStatus,
    sensors: &SensorList,
    trends: &Trends,
) -> FanReadings {
    let latest = |key: &str, kind: SensorKind| {
        let sensor = sensors.sensors.iter().find(|sensor| sensor.key == key)?;
        if sensor.kind == kind { trends.latest(sensor.id) } else { None }
    };
    FanReadings {
        speed: channel.tach_sensor.as_deref().and_then(|key| latest(key, SensorKind::Fan)),
        duty: latest(&channel.channel, SensorKind::Duty),
        temperature: channel
            .sources
            .iter()
            .filter_map(|key| latest(key, SensorKind::Temperature))
            .reduce(f64::max),
    }
}

/// Temperatures every curve chart spans at least, so that the charts of
/// different fans line up.
const CURVE_TEMPERATURES: (f64, f64) = (20.0, 100.0);

/// The temperature range a chart of `curve` spans: the usual range, widened
/// to whole tens when a point lies outside it.
pub fn curve_temperature_domain(curve: &[CurvePoint]) -> (f64, f64) {
    let (mut low, mut high) = CURVE_TEMPERATURES;
    for point in curve {
        let temperature = f64::from(point.temp_c());
        low = low.min((temperature / 10.0).floor() * 10.0);
        high = high.max((temperature / 10.0).ceil() * 10.0);
    }
    (low, high)
}

/// A curve laid out in pixels, ready to draw. Pure data, so the mapping is
/// tested without a window.
#[derive(Debug, Clone, PartialEq)]
pub struct CurveShape {
    /// The curve's points, left to right.
    pub points: Vec<(f64, f64)>,
    /// Heights of the grid lines: 0, 50 and 100 % duty.
    pub grid: [f64; 3],
    /// Horizontal position of the current temperature, when it is known.
    pub marker: Option<f64>,
    /// Temperature range the chart spans.
    pub domain: (f64, f64),
}

/// Space kept free inside a chart, so that a point on the edge is not cut.
const CURVE_INSET: f64 = 5.0;

/// Lays `channel`'s curve out in a chart of `size` pixels.
/// `temperature` places the marker; it is clamped to the chart's range.
pub fn curve_shape(
    channel: &FanChannelStatus,
    temperature: Option<f64>,
    (width, height): (f64, f64),
) -> CurveShape {
    let domain = curve_temperature_domain(&channel.curve);
    let x = |temperature: f64| {
        let share = (temperature.clamp(domain.0, domain.1) - domain.0) / (domain.1 - domain.0);
        CURVE_INSET + share * (width - 2.0 * CURVE_INSET)
    };
    let y = |duty: f64| {
        height - CURVE_INSET - duty.clamp(0.0, 100.0) / 100.0 * (height - 2.0 * CURVE_INSET)
    };
    CurveShape {
        points: channel
            .curve
            .iter()
            .map(|point| (x(f64::from(point.temp_c())), y(f64::from(point.duty_pct()))))
            .collect(),
        grid: [y(0.0), y(50.0), y(100.0)],
        marker: temperature.map(x),
        domain,
    }
}

/// A curve as text, for screen readers and tooltips: the chart's data.
pub fn curve_description(curve: &[CurvePoint], language: Language) -> String {
    if curve.is_empty() {
        return language
            .pick(Text {
                en: "No curve.",
                pt_br: "Sem curva.",
                es: "Sin curva.",
                fr: "Aucune courbe.",
            })
            .to_owned();
    }
    let points: Vec<String> = curve
        .iter()
        .map(|point| {
            let colon = syspilot_text::format::colon(language);
            format!("{} °C{colon} {} %", point.temp_c(), point.duty_pct())
        })
        .collect();
    let prefix = language.pick(Text {
        en: "Fan curve, temperature to duty.",
        pt_br: "Curva da ventoinha, de temperatura para ciclo.",
        es: "Curva del ventilador, de temperatura a ciclo.",
        fr: "Courbe du ventilateur, de la température au cycle.",
    });
    let separator = format!("{} ", syspilot_text::format::semicolon(language));
    format!("{prefix} {}.", points.join(&separator))
}

/// Values the user entered on the Tuning page and has not saved: by device
/// key, then by control key.
pub type TuningDrafts = HashMap<String, BTreeMap<String, i32>>;

/// The badge for a device on the Tuning page. `None` for a device left to
/// its driver, which has nothing worth saying.
pub fn tuning_badge(state: &TuningState, language: Language) -> Option<Badge> {
    match state {
        TuningState::Unmanaged => None,
        TuningState::Applied => badge(
            language.pick(Text {
                en: "Applied",
                pt_br: "Aplicado",
                es: "Aplicado",
                fr: "Appliqué",
            }),
            Tone::Good,
        ),
        TuningState::Different => badge(
            language.pick(Text {
                en: "Not applied yet",
                pt_br: "Ainda não aplicado",
                es: "Aún no aplicado",
                fr: "Pas encore appliqué",
            }),
            Tone::Caution,
        ),
        TuningState::Contested => badge(keeps_changing(language), Tone::Caution),
        TuningState::Held | TuningState::HeldMoved => badge(
            language.pick(Text {
                en: "Held back",
                pt_br: "Retido",
                es: "Retenido",
                fr: "Suspendu",
            }),
            Tone::Caution,
        ),
        TuningState::Failed { .. } => badge(
            language.pick(Text { en: "Failed", pt_br: "Falhou", es: "Error", fr: "Échec" }),
            Tone::Bad,
        ),
        TuningState::Missing => badge(
            language.pick(Text {
                en: "Not found",
                pt_br: "Não encontrado",
                es: "No encontrado",
                fr: "Introuvable",
            }),
            Tone::Neutral,
        ),
    }
}

/// What the Tuning page and the history say of values something else keeps
/// changing ([`TuningState::Contested`]).
pub fn tuning_contested_text(language: Language) -> &'static str {
    language.pick(Text {
        en: CONTESTED_TEXT,
        pt_br: "Algo continua alterando estes valores, muitas vezes o próprio aplicativo do driver de vídeo. O SysPilot parou de defini-los.",
        es: "Algo más sigue cambiando estos valores, a menudo la propia aplicación del controlador gráfico. SysPilot dejó de aplicarlos.",
        fr: "Autre chose modifie sans cesse ces valeurs, souvent l'application du pilote graphique elle-même. SysPilot a cessé de les appliquer.",
    })
}

/// What the Tuning page and the history say of values held back after
/// Windows didn't shut down normally or a graphics engine stopped responding
/// ([`TuningState::Held`]).
pub fn tuning_held_text(language: Language) -> &'static str {
    language.pick(Text {
        en: HELD_TEXT,
        pt_br: "O Windows não desligou normalmente, ou um mecanismo gráfico parou de responder, após a última aplicação destes valores, então o SysPilot não os aplicou novamente.",
        es: "Windows no se apagó correctamente, o un motor gráfico dejó de responder, después de la última vez que se aplicaron estos valores, así que SysPilot no los volvió a aplicar.",
        fr: "Windows ne s'est pas arrêté normalement, ou un moteur graphique a cessé de répondre, après la dernière application de ces valeurs, SysPilot ne les a donc pas réappliquées.",
    })
}

/// What the Tuning page and the history say of values held back because
/// cards of their kind changed slots ([`TuningState::HeldMoved`]).
pub fn tuning_held_moved_text(language: Language) -> &'static str {
    language.pick(Text {
        en: HELD_MOVED_TEXT,
        pt_br: "Placas do mesmo modelo trocaram de slot, então o SysPilot não consegue saber a qual delas esses valores pertencem e não os aplicou.",
        es: "Tarjetas del mismo modelo cambiaron de ranura, así que SysPilot no puede saber a cuál pertenecen estos valores y no los aplicó.",
        fr: "Des cartes du même modèle ont changé d'emplacement, SysPilot ne peut donc pas savoir à laquelle appartiennent ces valeurs et ne les a pas appliquées.",
    })
}

/// A sentence explaining a tuning state that needs explaining, and whether
/// "Apply again" is the way out of it.
pub fn tuning_note(state: &TuningState, language: Language) -> Option<(String, bool)> {
    match state {
        TuningState::Unmanaged | TuningState::Applied => None,
        TuningState::Different => Some((
            language
                .pick(Text {
                    en: "The device has other values right now. SysPilot is setting yours.",
                    pt_br: "O dispositivo tem outros valores agora. O SysPilot está aplicando os seus.",
                    es: "El dispositivo tiene otros valores ahora. SysPilot está aplicando los tuyos.",
                    fr: "L'appareil a d'autres valeurs en ce moment. SysPilot applique les vôtres.",
                })
                .to_owned(),
            false,
        )),
        // The service writes the first sentences to the history too.
        TuningState::Contested => Some((tuning_contested_text(language).to_owned(), true)),
        TuningState::Held => Some((
            format!(
                "{} {}",
                tuning_held_text(language),
                language.pick(Text {
                    en: "Change them, or apply them again if they weren't the cause.",
                    pt_br: "Altere-os ou aplique novamente se eles não foram a causa.",
                    es: "Cámbialos o vuelve a aplicarlos si no fueron la causa.",
                    fr: "Modifiez-les, ou appliquez-les à nouveau si elles n'étaient pas en cause.",
                })
            ),
            true,
        )),
        TuningState::HeldMoved => Some((
            format!(
                "{} {}",
                tuning_held_moved_text(language),
                language.pick(Text {
                    en: "Check them, then apply them again, or change them if they belong to the other card.",
                    pt_br: "Verifique-os e aplique novamente, ou altere-os se pertencerem à outra placa.",
                    es: "Compruébalos y vuelve a aplicarlos, o cámbialos si pertenecen a la otra tarjeta.",
                    fr: "Vérifiez-les puis appliquez-les à nouveau, ou modifiez-les si elles appartiennent à l'autre carte.",
                })
            ),
            true,
        )),
        TuningState::Failed { reason } => Some((
            match language {
                Language::English => format!("The values couldn't be set. {}", sentence(reason)),
                Language::PortugueseBrazil => {
                    format!("Não foi possível definir os valores. {}", sentence(reason))
                }
                Language::Spanish => format!("No se pudieron establecer los valores. {}", sentence(reason)),
                Language::French => format!("Les valeurs n'ont pas pu être définies. {}", sentence(reason)),
            },
            true,
        )),
        TuningState::Missing => Some((
            language
                .pick(Text {
                    en: "This device isn't in this PC right now. Its values are kept until you remove them.",
                    pt_br: "Este dispositivo não está neste PC agora. Os valores dele são mantidos até você removê-los.",
                    es: "Este dispositivo no está en este PC ahora. Sus valores se conservan hasta que los quites.",
                    fr: "Cet appareil n'est pas dans ce PC en ce moment. Ses valeurs sont conservées jusqu'à ce que vous les supprimiez.",
                })
                .to_owned(),
            false,
        )),
    }
}

/// What a screen reader calls the Save, Discard and Use defaults buttons of
/// the device named `device`. Each device has its own three, so the name
/// says whose they are.
pub fn tuning_action_names(device: &str, language: Language) -> [String; 3] {
    match language {
        Language::English => [
            format!("Save the values of {device}"),
            format!("Discard the values entered for {device}"),
            format!("Use the defaults of {device}"),
        ],
        Language::PortugueseBrazil => [
            format!("Salvar os valores de {device}"),
            format!("Descartar os valores informados para {device}"),
            format!("Usar os padrões de {device}"),
        ],
        Language::Spanish => [
            format!("Guardar los valores de {device}"),
            format!("Descartar los valores introducidos para {device}"),
            format!("Usar los valores predeterminados de {device}"),
        ],
        Language::French => [
            format!("Enregistrer les valeurs de {device}"),
            format!("Abandonner les valeurs saisies pour {device}"),
            format!("Utiliser les valeurs par défaut de {device}"),
        ],
    }
}

/// What a screen reader calls the Remove button of a device that is not in
/// this PC: each such device has one, and it deletes the values saved for it.
pub fn tuning_remove_name(device: &str, language: Language) -> String {
    match language {
        Language::English => format!("Remove the saved values of {device}"),
        Language::PortugueseBrazil => format!("Remover os valores salvos de {device}"),
        Language::Spanish => format!("Quitar los valores guardados de {device}"),
        Language::French => format!("Supprimer les valeurs enregistrées de {device}"),
    }
}

/// What a screen reader calls "Apply again" in the note of a device.
pub const TUNING_APPLY_AGAIN_NAME: &str = "Apply the tuning of every device again";

/// Localized [`TUNING_APPLY_AGAIN_NAME`].
pub fn tuning_apply_again_name(language: Language) -> &'static str {
    language.pick(Text {
        en: TUNING_APPLY_AGAIN_NAME,
        pt_br: "Aplicar o ajuste fino de todos os dispositivos novamente",
        es: "Volver a aplicar el ajuste fino de todos los dispositivos",
        fr: "Appliquer à nouveau le réglage fin de tous les appareils",
    })
}

/// What a screen reader calls the Remove button of the custom action titled
/// `title`, one of several on the page.
pub fn custom_remove_name(title: &str, language: Language) -> String {
    match language {
        Language::English => format!("Remove the custom action {title}"),
        Language::PortugueseBrazil => format!("Remover a ação personalizada {title}"),
        Language::Spanish => format!("Quitar la acción personalizada {title}"),
        Language::French => format!("Supprimer l'action personnalisée {title}"),
    }
}

/// What a screen reader calls "Apply again" in the details of the tweak titled
/// `title`: every open tweak that isn't in place has one.
pub fn tweak_apply_again_name(title: &str, language: Language) -> String {
    match language {
        Language::English => format!("Apply again: {title}"),
        Language::PortugueseBrazil => format!("Aplicar novamente: {title}"),
        Language::Spanish => format!("Volver a aplicar: {title}"),
        Language::French => format!("Appliquer à nouveau\u{a0}: {title}"),
    }
}

/// The name of a control. State tables name their columns instead.
pub fn tuning_control_name(kind: TuningKind, language: Language) -> &'static str {
    match kind {
        TuningKind::PowerLimit => language.pick(Text {
            en: "Power limit",
            pt_br: "Limite de potência",
            es: "Límite de potencia",
            fr: "Limite de puissance",
        }),
        TuningKind::TemperatureLimit => language.pick(Text {
            en: "Temperature limit",
            pt_br: "Limite de temperatura",
            es: "Límite de temperatura",
            fr: "Limite de température",
        }),
        TuningKind::FanTargetTemperature => language.pick(Text {
            en: "Fan target temperature",
            pt_br: "Temperatura alvo da ventoinha",
            es: "Temperatura objetivo del ventilador",
            fr: "Température cible du ventilateur",
        }),
        TuningKind::FanMaxSpeed => language.pick(Text {
            en: "Highest fan speed",
            pt_br: "Velocidade máxima da ventoinha",
            es: "Velocidad máxima del ventilador",
            fr: "Vitesse maximale du ventilateur",
        }),
        TuningKind::FanMinSpeed => language.pick(Text {
            en: "Lowest fan speed",
            pt_br: "Velocidade mínima da ventoinha",
            es: "Velocidad mínima del ventilador",
            fr: "Vitesse minimale du ventilateur",
        }),
        TuningKind::QuietClockFloor => language.pick(Text {
            en: "Lowest clock when quiet",
            pt_br: "Frequência mínima no modo silencioso",
            es: "Frecuencia mínima en modo silencioso",
            fr: "Fréquence minimale en mode silencieux",
        }),
        TuningKind::CoreClock => language.pick(Text {
            en: "Clock",
            pt_br: "Frequência",
            es: "Frecuencia",
            fr: "Fréquence",
        }),
        TuningKind::CoreVoltage => {
            language.pick(Text { en: "Voltage", pt_br: "Tensão", es: "Voltaje", fr: "Tension" })
        }
        TuningKind::MemoryClock => language.pick(Text {
            en: "Memory clock",
            pt_br: "Frequência da memória",
            es: "Frecuencia de la memoria",
            fr: "Fréquence de la mémoire",
        }),
        TuningKind::MemoryVoltage => language.pick(Text {
            en: "Memory voltage",
            pt_br: "Tensão da memória",
            es: "Voltaje de la memoria",
            fr: "Tension de la mémoire",
        }),
    }
}

/// What a control does, for the controls whose name does not say it.
pub fn tuning_control_detail(kind: TuningKind, language: Language) -> &'static str {
    match kind {
        TuningKind::PowerLimit => language.pick(Text {
            en: "How much more or less power than its default the device may draw.",
            pt_br: "Quanto mais ou menos potência do que o padrão o dispositivo pode consumir.",
            es: "Cuánta más o menos potencia que la predeterminada puede consumir el dispositivo.",
            fr: "La puissance que l'appareil peut consommer en plus ou en moins par rapport à sa valeur par défaut.",
        }),
        TuningKind::TemperatureLimit => language.pick(Text {
            en: "Above this the device slows itself down.",
            pt_br: "Acima disso o dispositivo reduz seu desempenho.",
            es: "Por encima de esto, el dispositivo se ralentiza solo.",
            fr: "Au-delà, l'appareil se ralentit de lui-même.",
        }),
        TuningKind::FanTargetTemperature => language.pick(Text {
            en: "The temperature its fan works to hold.",
            pt_br: "A temperatura que a ventoinha tenta manter.",
            es: "La temperatura que su ventilador intenta mantener.",
            fr: "La température que son ventilateur cherche à maintenir.",
        }),
        TuningKind::FanMaxSpeed | TuningKind::FanMinSpeed => language.pick(Text {
            en: "A bound of the driver's fan curve.",
            pt_br: "Um limite da curva de ventoinha do driver.",
            es: "Un límite de la curva de ventilador del controlador.",
            fr: "Une limite de la courbe de ventilateur du pilote.",
        }),
        TuningKind::QuietClockFloor => language.pick(Text {
            en: "How far the device may slow down to keep its fan at the target.",
            pt_br: "O quanto o dispositivo pode reduzir a velocidade para manter a ventoinha no alvo.",
            es: "Cuánto puede ralentizarse el dispositivo para mantener su ventilador en el objetivo.",
            fr: "De combien l'appareil peut ralentir pour maintenir son ventilateur à la cible.",
        }),
        TuningKind::CoreClock
        | TuningKind::CoreVoltage
        | TuningKind::MemoryClock
        | TuningKind::MemoryVoltage => "",
    }
}

/// Whether a wrong value of this kind can make the device unstable. Limits
/// only make it slower or louder.
fn tuning_kind_is_risky(kind: TuningKind) -> bool {
    matches!(
        kind,
        TuningKind::CoreClock
            | TuningKind::CoreVoltage
            | TuningKind::MemoryClock
            | TuningKind::MemoryVoltage
    )
}

/// A value with its unit and a no-break space. A negative value starts with
/// the hyphen-minus the user types and the page's number boxes show: a
/// typographic minus here would read as a different sign beside them, and
/// isn't what the boxes take when it is typed back.
pub fn tuning_value_text(value: i32, unit: TuningUnit) -> String {
    format!("{value}\u{a0}{}", unit.suffix())
}

/// The value the page shows for a control: what the user entered, else what
/// is saved, else the driver's default.
pub fn tuning_shown_value(control: &TuningControl, draft: Option<&BTreeMap<String, i32>>) -> i32 {
    draft.and_then(|draft| draft.get(&control.key).copied()).unwrap_or_else(|| control.expected())
}

/// The line under a control: its range and default, and what the device has
/// now when that is something else than what is shown.
pub fn tuning_control_hint(control: &TuningControl, shown: i32, language: Language) -> String {
    let text = |value| tuning_value_text(value, control.unit);
    let mut hint = match language {
        Language::English => format!(
            "{} to {}, default {}",
            text(control.min),
            text(control.max),
            text(control.default)
        ),
        Language::PortugueseBrazil => format!(
            "{} a {}, padrão {}",
            text(control.min),
            text(control.max),
            text(control.default)
        ),
        Language::Spanish => format!(
            "{} a {}, predeterminado {}",
            text(control.min),
            text(control.max),
            text(control.default)
        ),
        Language::French => format!(
            "{} à {}, par défaut {}",
            text(control.min),
            text(control.max),
            text(control.default)
        ),
    };
    if control.current != shown {
        let now = language.pick(Text { en: "now", pt_br: "agora", es: "ahora", fr: "maintenant" });
        let _ = write!(hint, " · {now} {}", text(control.current));
    }
    hint
}

/// The short line under a value in a state table, where there is no room
/// for the range: the default when the shown value is another, and what the
/// device has now when that is another again. Empty when all three agree.
pub fn tuning_cell_note(control: &TuningControl, shown: i32, language: Language) -> String {
    let text = |value| tuning_value_text(value, control.unit);
    let mut parts = Vec::new();
    if shown != control.default {
        let default = language.pick(Text {
            en: "default",
            pt_br: "padrão",
            es: "predeterminado",
            fr: "par défaut",
        });
        parts.push(format!("{default} {}", text(control.default)));
    }
    if control.current != shown {
        let now = language.pick(Text { en: "now", pt_br: "agora", es: "ahora", fr: "maintenant" });
        parts.push(format!("{now} {}", text(control.current)));
    }
    parts.join(" · ")
}

/// One performance state in a table: its clock and its voltage, either of
/// which the driver may not offer.
#[derive(Debug, Clone, PartialEq)]
pub struct TuningStateRow<'a> {
    /// Number of the state; higher states are used under more load.
    pub state: u8,
    /// The clock control.
    pub clock: Option<&'a TuningControl>,
    /// The voltage control.
    pub voltage: Option<&'a TuningControl>,
}

/// The controls of a device, arranged for the page.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TuningLayout<'a> {
    /// Controls that stand alone: limits and fan bounds.
    pub limits: Vec<&'a TuningControl>,
    /// The graphics processor's states, lowest first.
    pub core: Vec<TuningStateRow<'a>>,
    /// The graphics memory's states, lowest first.
    pub memory: Vec<TuningStateRow<'a>>,
}

/// Arranges the controls of a device: limits in the order the service lists
/// them, per-state controls as rows of a table.
pub fn tuning_layout(controls: &[TuningControl]) -> TuningLayout<'_> {
    // Keyed by state, so that the rows come out lowest first.
    type Table<'a> = BTreeMap<u8, TuningStateRow<'a>>;
    fn row<'a, 'b>(rows: &'b mut Table<'a>, state: u8) -> &'b mut TuningStateRow<'a> {
        rows.entry(state).or_insert(TuningStateRow { state, clock: None, voltage: None })
    }
    let mut limits = Vec::new();
    let (mut core, mut memory) = (Table::new(), Table::new());
    for control in controls {
        match (control.kind, control.state) {
            (TuningKind::CoreClock, Some(state)) => row(&mut core, state).clock = Some(control),
            (TuningKind::CoreVoltage, Some(state)) => row(&mut core, state).voltage = Some(control),
            (TuningKind::MemoryClock, Some(state)) => {
                row(&mut memory, state).clock = Some(control);
            }
            (TuningKind::MemoryVoltage, Some(state)) => {
                row(&mut memory, state).voltage = Some(control);
            }
            _ => limits.push(control),
        }
    }
    TuningLayout {
        limits,
        core: core.into_values().collect(),
        memory: memory.into_values().collect(),
    }
}

/// The values to save for a device: every shown value that is not the
/// driver's default. A default needs no entry; it is what an unlisted
/// control gets.
pub fn tuning_values(
    device: &TuningDevice,
    draft: Option<&BTreeMap<String, i32>>,
) -> BTreeMap<String, i32> {
    device
        .controls
        .iter()
        .map(|control| (control, tuning_shown_value(control, draft)))
        .filter(|(control, shown)| *shown != control.default)
        .map(|(control, shown)| (control.key.clone(), shown))
        .collect()
}

/// The first device where `settings`, once in effect, put a clock or a
/// voltage of the user's into effect that the device does not hold now.
///
/// That is the one case the app asks about. A value the device already
/// holds asks nothing: it was agreed to when it was saved. Nor does the
/// driver's own default, which is no value of the user's. Limits never ask.
pub fn tuning_risky_device<'a>(
    devices: &'a [TuningDevice],
    settings: &[TuningSetting],
) -> Option<&'a TuningDevice> {
    devices.iter().find(|device| {
        let Some(setting) = settings.iter().find(|setting| setting.device == device.key) else {
            return false;
        };
        setting.enabled
            && device.controls.iter().any(|control| {
                let value = control.value_in(&setting.values);
                tuning_kind_is_risky(control.kind)
                    && value != control.current
                    && value != control.default
            })
    })
}

/// The settings to send when `device` gets `values` and is turned on or
/// off: the profile's settings with this device's replaced, or added.
pub fn tuning_settings_with(
    saved: &[TuningSetting],
    device: &str,
    enabled: bool,
    values: BTreeMap<String, i32>,
) -> Vec<TuningSetting> {
    let setting = TuningSetting { device: device.to_owned(), enabled, values };
    let mut settings = saved.to_vec();
    match settings.iter_mut().find(|existing| existing.device == device) {
        Some(existing) => *existing = setting,
        None => settings.push(setting),
    }
    // A setting that is off and lists nothing says nothing.
    settings.retain(|setting| setting.enabled || !setting.values.is_empty());
    settings
}

/// What the user asked of the tuning. It is kept until it is sent, because
/// `SetTuning` replaces every setting: the list to send is made from the
/// profile as it is then, not as it was when the user clicked, so a change
/// made meanwhile (a question was open, another client saved) is not undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuningAction {
    /// "Save": the device's switch and the values the page shows.
    Save {
        /// Key of the device.
        device: String,
        /// Whether its setting is in effect.
        enabled: bool,
        /// The values to keep; every control not listed gets its default.
        values: BTreeMap<String, i32>,
        /// The device's draft as it was when the user asked: what is
        /// forgotten once the service has these values, and no more.
        draft: BTreeMap<String, i32>,
    },
    /// The switch of a device was flipped. What is saved goes with it, as the
    /// profile has it when the request is made; values entered and not saved
    /// stay drafts, to be saved with "Save".
    Switch {
        /// Key of the device.
        device: String,
        /// Where the switch was put.
        enabled: bool,
    },
    /// "Remove" on a device that is not there: its setting goes.
    Remove {
        /// Key of the device.
        device: String,
    },
    /// "Apply again": the saved settings are tried again.
    ApplyAgain,
}

impl TuningAction {
    /// "Save" on `device`, with its switch at `enabled`: the values the page
    /// shows, which are the saved ones with the user's `draft` over them.
    pub fn save(
        device: &TuningDevice,
        draft: Option<&BTreeMap<String, i32>>,
        enabled: bool,
    ) -> Self {
        Self::Save {
            device: device.key.clone(),
            enabled,
            values: tuning_values(device, draft),
            draft: draft.cloned().unwrap_or_default(),
        }
    }
}

/// The settings in effect once `action` is done, on top of the profile's
/// `saved` ones. `devices` are the ones the service reports now.
pub fn tuning_settings_after(
    action: &TuningAction,
    devices: &[TuningDevice],
    saved: &[TuningSetting],
) -> Vec<TuningSetting> {
    match action {
        TuningAction::Save { device, enabled, values, .. } => {
            tuning_settings_with(saved, device, *enabled, values.clone())
        }
        TuningAction::Switch { device, enabled } => {
            // A device that is no longer listed has nothing to switch.
            match devices.iter().find(|found| found.key == *device) {
                Some(found) => {
                    tuning_settings_with(saved, device, *enabled, tuning_values(found, None))
                }
                None => saved.to_vec(),
            }
        }
        TuningAction::Remove { device } => {
            saved.iter().filter(|setting| setting.device != *device).cloned().collect()
        }
        TuningAction::ApplyAgain => saved.to_vec(),
    }
}

/// The device to name in the question that comes before `action`, if there
/// is one. The settings `action` puts into effect are judged as a whole, not
/// only the device the user clicked: the service lifts the hold it puts on
/// every device after an abnormal stop whenever any request arrives, so a
/// request about one device can set the clock of another.
pub fn tuning_question<'a>(
    action: &TuningAction,
    devices: &'a [TuningDevice],
    saved: &[TuningSetting],
) -> Option<&'a TuningDevice> {
    tuning_risky_device(devices, &tuning_settings_after(action, devices, saved))
}

/// The request that does `action`, made from the devices and the profile's
/// `saved` settings as they are now.
pub fn tuning_request(
    action: &TuningAction,
    devices: &[TuningDevice],
    saved: &[TuningSetting],
) -> Request {
    match action {
        // Nothing to replace: the service applies what the profile holds.
        TuningAction::ApplyAgain => Request::ApplyTuning,
        TuningAction::Save { .. } | TuningAction::Switch { .. } | TuningAction::Remove { .. } => {
            Request::SetTuning(tuning_settings_after(action, devices, saved))
        }
    }
}

/// Forgets what the service now has from the draft of `device`: the entries
/// that still equal what was `sent`. An entry the user changed or added while
/// the request was under way stays a draft, and a device left with none has
/// no draft at all.
pub fn tuning_drafts_after_save(
    drafts: &mut TuningDrafts,
    device: &str,
    sent: &BTreeMap<String, i32>,
) {
    let Some(draft) = drafts.get_mut(device) else { return };
    draft.retain(|key, value| sent.get(key) != Some(value));
    if draft.is_empty() {
        drafts.remove(device);
    }
}

/// The draft for a control after the user entered `entered`: clamped to the
/// control's range, and dropped when it is what is saved anyway. `None`
/// means the entry changes nothing (the box echoing its own value, or an
/// emptied box).
pub fn tuning_draft_after(
    control: &TuningControl,
    draft: Option<&BTreeMap<String, i32>>,
    entered: Option<f64>,
) -> Option<Option<i32>> {
    let entered = entered.filter(|value| value.is_finite())?;
    // Clamped to the device's own range, the number fits an `i32`, so the
    // cast cannot wrap however large the entry was.
    let value = entered.round().clamp(f64::from(control.min), f64::from(control.max)) as i32;
    if value == tuning_shown_value(control, draft) {
        return None;
    }
    Some((value != control.expected()).then_some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_proto::message::{ActionStatus, FanStatus, tuning_history_id};
    use syspilot_proto::sensor::DeviceInfo;
    use syspilot_proto::update::UpdateFailure;

    #[test]
    fn a_window_is_narrow_below_the_breakpoint_and_wide_from_it() {
        for (width, narrow) in [
            (320.0, true),
            (500.0, true),
            (640.0, true),
            (NARROW_BELOW - 0.5, true),
            (NARROW_BELOW, false),
            (1008.0, false),
            (1180.0, false),
            (2560.0, false),
        ] {
            let received = if is_narrow(width) { "narrow" } else { "wide" };
            let expected = if narrow { "narrow" } else { "wide" };
            assert_eq!(
                received, expected,
                "(width {width}): expected {expected} | received: {received}"
            );
        }
    }

    #[test]
    fn the_page_column_is_the_window_less_the_pane_and_the_page_space() {
        for (window, expected) in [
            (500.0, 428.0),
            (640.0, 568.0),
            (760.0, 640.0),
            (1007.0, 887.0),
            // The open pane: the screenshot's cards are 786 px wide.
            (1008.0, 616.0),
            (1180.0, 788.0),
            (2560.0, PAGE_MAX_WIDTH),
        ] {
            let received = page_content_width(window);
            assert_eq!(
                received, expected,
                "(window {window}): expected a column {expected} wide | received: {received}"
            );
        }
        assert_eq!(page_content_width(10.0), 0.0, "(tiny window): expected no negative width");
    }

    #[test]
    fn a_card_leaves_its_column_less_the_padding_and_the_border_at_both_sides() {
        for (content, expected) in [
            // The opening size: the cards are 788 px wide and hold 754.
            (788.0, 754.0),
            (568.0, 534.0),
            (428.0, 394.0),
            (34.0, 0.0),
            (10.0, 0.0),
        ] {
            let received = card_inner_width(content);
            assert_eq!(
                received, expected,
                "(page column {content}): expected {expected} inside the card | received: {received}"
            );
        }
    }

    #[test]
    fn reading_tiles_share_the_row_and_wrap_when_they_would_be_too_narrow() {
        let gap = 12.0;
        for (content, count, columns, case) in [
            (788.0, 3, 3, "wide window, three tiles"),
            (788.0, 2, 2, "two tiles don't spread to three columns"),
            (788.0, 0, 1, "no tiles"),
            (500.0, 3, 2, "room for two"),
            (200.0, 3, 1, "less than one tile's minimum"),
        ] {
            let received = reading_tiles(content, count, gap);
            assert_eq!(
                received.columns, columns,
                "({case}): expected {columns} columns | received: {received:?}"
            );
            let row =
                received.tile_width * received.columns as f64 + gap * (received.columns - 1) as f64;
            assert!(
                (row - content).abs() < 1e-9,
                "({case}): expected the tiles to fill the {content} px row | received: {row}"
            );
        }
        let received = reading_tiles(788.0, 3, gap).tile_width;
        assert!(
            received >= READING_TILE_MIN,
            "(788 px, three tiles): expected at least {READING_TILE_MIN} px each | received: {received}"
        );
    }

    #[test]
    fn category_tiles_share_the_row_and_keep_the_width_their_text_had() {
        let gap = 12.0;
        // Eight categories, as the app has.
        for (content, columns, case) in [
            (788.0, 2, "the window as it opens"),
            (887.0, 2, "a window of 1007 px, the widest with the narrow pane"),
            (616.0, 1, "a window of 1008 px, where the open pane leaves 616 px"),
            (428.0, 1, "the least window, 500 px"),
            (631.0, 1, "just under two of the least width and a gap"),
            (632.0, 2, "two of the least width and a gap"),
            (1000.0, 3, "the widest column"),
        ] {
            let received = category_tiles(content, 8, gap);
            assert_eq!(
                received.columns, columns,
                "({case}, page column {content}): expected {columns} columns | received: {received:?}"
            );
            let row =
                received.tile_width * received.columns as f64 + gap * (received.columns - 1) as f64;
            assert!(
                (row - content).abs() < 1e-9,
                "({case}): expected the tiles to fill the {content} px row | received: {row}"
            );
            assert!(
                received.tile_width >= CATEGORY_TILE_MIN,
                "({case}): expected at least {CATEGORY_TILE_MIN} px each, the width the description was laid out in | received: {}",
                received.tile_width
            );
        }
        let received = category_tiles(788.0, 0, gap).columns;
        assert_eq!(received, 1, "(no tiles): expected one column | received: {received}");
        let received = category_tiles(1000.0, 2, gap).columns;
        assert_eq!(received, 2, "(two tiles): expected no empty column | received: {received}");
    }

    #[test]
    fn a_sensor_row_stacks_when_one_line_would_leave_its_name_under_the_least() {
        for (content, advanced, expected, case) in [
            // A window of 640 px: the name got 16 px and broke by letter.
            (568.0, true, true, "640 px window, advanced"),
            (568.0, false, false, "640 px window, simple"),
            (428.0, true, true, "500 px window, advanced"),
            (428.0, false, true, "500 px window, simple"),
            // Where the name gets exactly its least: 160 + 180 + 96 + 48 and
            // the card's 34 px at the Simple level, and 150 + 44 more at the
            // Advanced one.
            (517.5, false, true, "just under the simple breakpoint"),
            (518.0, false, false, "the simple breakpoint"),
            (711.5, true, true, "just under the advanced breakpoint"),
            (712.0, true, false, "the advanced breakpoint"),
            // A window of 1008 px opens the pane, which leaves 616 px.
            (616.0, true, true, "1008 px window with the pane open, advanced"),
            (616.0, false, false, "1008 px window with the pane open, simple"),
            (788.0, true, false, "opening size, advanced"),
            (PAGE_MAX_WIDTH, true, false, "widest column, advanced"),
        ] {
            let received = sensor_row_stacks(content, advanced);
            assert_eq!(
                received, expected,
                "({case}): expected stacked: {expected} | received: {received}"
            );
        }
    }

    /// The chart sits in the name's column, under the name: that column has to
    /// be as wide as the chart at every width a stacked row has, or the chart
    /// would run into the column of the range.
    #[test]
    fn a_stacked_sensor_row_leaves_its_chart_the_room_from_the_least_window_up() {
        for window in (MIN_WINDOW_WIDTH as u32..=2560).map(f64::from) {
            let content = page_content_width(window);
            for advanced in [false, true] {
                if !sensor_row_stacks(content, advanced) {
                    continue;
                }
                // The card's inside, less the column of the reading and the
                // button's, and the two gaps between the three columns (the
                // button's column is empty at the Simple level, not gone).
                let name_column = card_inner_width(content)
                    - SENSOR_STACKED_COLUMN
                    - if advanced { SENSOR_HIDE_COLUMN } else { 0.0 }
                    - 2.0 * GAP_MEDIUM;
                assert!(
                    name_column >= SENSOR_CHART.0,
                    "(window {window} px, advanced {advanced}): expected a column of {} px or more for the chart | received: {name_column}",
                    SENSOR_CHART.0
                );
            }
        }
    }

    const CATALOG: &str = r#"
[[tweak]]
id = "privacy.ads"
title = "Turn off the advertising ID"
summary = "Apps can no longer use your advertising ID."
level = "simple"
category = "privacy"
side-effects = "Ads are less relevant."
reboot = "sign-out"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "user", key = 'Software\Example', name = "Enabled", data = { dword = 0 } }

[[tweak]]
id = "security.mitigations"
title = "Turn off mitigations"
summary = "Removes a protection."
level = "advanced"
category = "security"
direction = "weakens"
risk = "Other programs could read memory they should not."
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SYSTEM\Example', name = "Off", data = { dword = 1 } }

[[tweak]]
id = "security.check"
title = "Check that Secure Boot is on"
summary = "Secure Boot stops tampered boot software."
level = "advanced"
category = "security"
direction = "hardens"
audit = true
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SYSTEM\Example', name = "On", data = { dword = 1 } }
"#;

    fn status(id: &str, enabled: bool, state: ActionState) -> EntryStatus {
        EntryStatus {
            id: id.into(),
            enabled,
            state: state.clone(),
            actions: vec![ActionStatus { state, current: "dword:1".into() }],
            drift_count: 0,
            last_drift_unix: None,
            choice: None,
        }
    }

    fn snapshot(states: Vec<EntryStatus>) -> Snapshot {
        Snapshot {
            catalog: Arc::new(Catalog::parse(CATALOG).unwrap()),
            states,
            ..Snapshot::default()
        }
    }

    /// A list of one sensor, which a default list is not.
    fn listed_sensors(generation: u32) -> SensorList {
        SensorList {
            generation,
            devices: vec![DeviceInfo { name: "CPU".into(), class: DeviceClass::Cpu }],
            sensors: vec![SensorInfo {
                id: 0,
                device: 0,
                key: "cpu.temp".into(),
                label: "Temperature".into(),
                kind: SensorKind::Temperature,
                driver: false,
            }],
        }
    }

    /// What the service answers after its worker looked at the machine, with
    /// a list of one sensor of `generation`.
    fn hardware_of(generation: u32) -> Hardware {
        Hardware {
            status: status_with_fans(DriverState::Missing, FanAvailability::NotInBuild),
            system: SystemInfo::default(),
            sensors: listed_sensors(generation),
        }
    }

    #[test]
    fn a_snapshot_holds_no_hardware_answers_until_the_service_gives_them() {
        let first_part = snapshot(Vec::new());
        assert!(
            !first_part.hardware_loaded()
                && first_part.status.is_none()
                && first_part.sensors.sensors.is_empty(),
            "(first part of a load): expected the hardware answers marked as on their way and empty"
        );
        let whole = first_part.with_hardware(hardware_of(3));
        assert!(
            whole.hardware_loaded() && whole.status.is_some() && whole.sensors.sensors.len() == 1,
            "(with the hardware answers): expected them marked as loaded and held | received: {:?}",
            whole.sensors
        );
    }

    #[test]
    fn a_first_part_put_over_a_snapshot_keeps_the_hardware_answers_that_came_before_it() {
        // The hardware answers came first, as when the rest takes longer.
        let hardware_first = Snapshot::default().with_hardware(hardware_of(2));
        let merged = snapshot(Vec::new()).over(hardware_first.clone());
        assert_eq!(
            (merged.hardware_loaded(), merged.status.is_some(), merged.sensors.generation),
            (true, true, 2),
            "(first part after the hardware answers): expected the status and the list kept"
        );
        assert!(
            !merged.catalog.tweaks.is_empty(),
            "(first part after the hardware answers): expected its data"
        );
    }

    #[test]
    fn a_first_part_put_over_a_snapshot_without_hardware_answers_has_none() {
        let merged = snapshot(Vec::new()).over(Snapshot::default());
        assert!(
            !merged.hardware_loaded() && merged.status.is_none(),
            "(no hardware answers yet): expected them still on their way"
        );
    }

    #[test]
    fn a_whole_snapshot_replaces_the_hardware_answers_it_is_put_over() {
        let old = Snapshot::default().with_hardware(hardware_of(1));
        let whole = snapshot(Vec::new()).with_hardware(hardware_of(5));
        let merged = whole.over(old.clone());
        assert_eq!(merged.sensors.generation, 5, "(whole snapshot): expected its own list");
    }

    #[test]
    fn a_snapshot_of_a_service_out_of_reach_has_no_hardware_answers_to_show() {
        let lost = snapshot(Vec::new()).with_hardware(hardware_of(1)).without_hardware();
        assert!(
            !lost.hardware_loaded() && lost.status.is_none() && lost.sensors.sensors.is_empty(),
            "(service out of reach): expected the answers dropped and marked as on their way"
        );
        assert!(!lost.catalog.tweaks.is_empty(), "(service out of reach): expected the rest kept");
    }

    #[test]
    fn the_hardware_answers_of_a_snapshot_are_given_back_only_when_loaded() {
        assert_eq!(
            snapshot(Vec::new()).hardware(),
            None,
            "(not loaded): expected no hardware answers"
        );
        let held = snapshot(Vec::new()).with_hardware(hardware_of(4));
        assert_eq!(
            held.hardware(),
            Some(hardware_of(4)),
            "(loaded): expected the answers the snapshot was given"
        );
    }

    #[test]
    fn a_load_in_two_parts_ends_when_both_answers_are_in_in_either_order() {
        let mut snapshot_first = LoadProgress::in_two_parts();
        snapshot_first.snapshot_in(true);
        assert!(snapshot_first.running(), "(snapshot in, list out): expected the load running");
        assert!(!snapshot_first.succeeded(), "(snapshot in, list out): expected no success yet");
        snapshot_first.hardware_in(true);
        assert!(snapshot_first.succeeded(), "(both in): expected the load ended well");

        let mut sensors_first = LoadProgress::in_two_parts();
        sensors_first.hardware_in(true);
        assert!(sensors_first.running(), "(list in, snapshot out): expected the load running");
        sensors_first.snapshot_in(true);
        assert!(sensors_first.succeeded(), "(both in): expected the load ended well");
    }

    #[test]
    fn a_whole_load_ends_with_its_one_answer() {
        let mut load = LoadProgress::whole();
        assert!(load.running(), "(asked): expected the load running");
        load.snapshot_in(true);
        assert!(load.succeeded(), "(answered): expected the load ended well");
        assert!(!LoadProgress::default().running(), "(nothing asked): expected no load running");
    }

    #[test]
    fn a_failed_part_ends_the_load_badly_only_after_the_other_one_is_in() {
        let mut load = LoadProgress::in_two_parts();
        load.snapshot_in(false);
        assert!(
            load.failed() && load.running(),
            "(snapshot failed, list out): expected it failed and still running, so that the \
             list's answer is not taken for the next load's"
        );
        load.hardware_in(true);
        assert!(
            !load.running() && !load.succeeded(),
            "(both in, one failed): expected the load ended without success"
        );
    }

    #[test]
    fn the_loading_lines_use_the_ellipsis_character_like_the_connecting_page() {
        for (line, text) in [("sensors", SENSORS_LOADING), ("hardware", HARDWARE_LOADING)] {
            assert!(
                text.ends_with('…') && !text.contains("..."),
                "({line} loading line): expected it to end in the ellipsis character … | received: {text}"
            );
        }
    }

    #[test]
    fn the_tweak_index_holds_each_tweak_under_its_id() {
        let snapshot = snapshot(Vec::new());
        let index = tweak_index(&snapshot);
        assert_eq!(
            index.len(),
            snapshot.catalog.tweaks.len(),
            "(tweak index): expected one entry per tweak"
        );
        for tweak in &snapshot.catalog.tweaks {
            assert_eq!(
                index.get(tweak.id.as_str()).map(|found| &found.title),
                Some(&tweak.title),
                "(tweak {}): expected the index to find it",
                tweak.id
            );
        }
        assert!(!index.contains_key("no.such-tweak"), "(unknown ID): expected none");
    }

    #[test]
    fn every_state_maps_to_one_glossary_term() {
        let text = |enabled, state, audit| {
            entry_badge(&status("a.b", enabled, state), audit, Language::English)
                .map(|badge| badge.text)
        };
        let cases = [
            (text(true, ActionState::Compliant, false), Some("Applied"), "on, compliant"),
            (text(false, ActionState::Compliant, false), Some("Already set"), "off, compliant"),
            (text(false, ActionState::Different, false), None, "off, different"),
            (text(true, ActionState::Different, false), Some("Not applied yet"), "on, different"),
            (
                text(true, ActionState::Contested { retry_in_secs: 5 }, false),
                Some("Keeps changing"),
                "on, contested",
            ),
            (
                text(
                    true,
                    ActionState::NotEnforceable {
                        reason: SystemError {
                            context: "x".into(),
                            kind: SystemErrorKind::AccessDenied,
                            code: 5,
                        },
                    },
                    false,
                ),
                Some("Blocked by Windows"),
                "on, not enforceable",
            ),
            (
                text(true, ActionState::Failed { error: Failure::Stated("x".into()) }, false),
                Some("Failed"),
                "on, failed",
            ),
            (text(true, ActionState::Unknown, false), Some("Can't check"), "on, unknown"),
            (
                text(
                    false,
                    ActionState::NotApplicable { reason: Inapplicable::NoPlanHasSetting },
                    false,
                ),
                Some("Not available"),
                "off, not applicable",
            ),
            (text(false, ActionState::Compliant, true), Some("Passed"), "check, compliant"),
            (
                text(false, ActionState::Different, true),
                Some("Needs attention"),
                "check, different",
            ),
            (text(false, ActionState::Unknown, true), Some("Can't check"), "check, unknown"),
        ];
        for (received, expected, case) in cases {
            assert_eq!(
                received, expected,
                "({case}): expected the badge {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn the_advanced_level_has_one_name_in_the_app_and_in_the_docs() {
        // Sentence case: only the first letter is a capital.
        assert!(
            SHOW_ADVANCED.chars().skip(1).all(|letter| !letter.is_uppercase()),
            "(SHOW_ADVANCED): expected sentence case | received: {SHOW_ADVANCED:?}"
        );
        let quoted = format!("*{SHOW_ADVANCED}*");
        for (name, text) in [
            ("README.md", include_str!("../../../README.md")),
            ("docs/ui-glossary.md", include_str!("../../../docs/ui-glossary.md")),
        ] {
            assert!(
                text.contains(&quoted),
                "({name}): expected the label {quoted} | received: not found"
            );
        }
    }

    #[test]
    fn the_badge_for_something_that_keeps_changing_is_a_glossary_row_and_not_the_developer_word() {
        let row = format!("| {KEEPS_CHANGING} |");
        let glossary = include_str!("../../../docs/ui-glossary.md");
        assert_eq!(
            glossary.matches(&row).count(),
            2,
            "(docs/ui-glossary.md): expected the row {row:?} in the tweak and the tuning tables | received: {} rows",
            glossary.matches(&row).count()
        );
        assert!(
            !glossary.contains("| Contested |"),
            "(docs/ui-glossary.md): expected no badge row called Contested | received: one"
        );
        let tuning_doc = include_str!("../../../docs/tuning.md");
        assert!(
            tuning_doc.contains(&row),
            "(docs/tuning.md): expected the badge row {row:?} | received: not found"
        );
    }

    /// Words the glossary lists under "Not", with the word to use, as they
    /// would show in the text of a page. The pages and the demo are read as
    /// source: a page's text is built inside its view, out of a test's reach.
    const OFF_GLOSSARY: [(&str, &str); 5] = [
        ("\"Open the log folder\"", "\"Open the sensor log folder\" (\"log\" alone is History)"),
        ("What to enforce", "What to keep in place"),
        ("the firmware", "the BIOS"),
        ("\"Firmware\"", "\"BIOS\" or \"BIOS mode\""),
        ("’", "a straight apostrophe, as the other texts have"),
    ];

    #[test]
    fn no_page_writes_a_phrase_the_glossary_rules_out() {
        let sources = [
            ("pages/custom.rs", include_str!("pages/custom.rs")),
            ("pages/processes.rs", include_str!("pages/processes.rs")),
            ("pages/settings.rs", include_str!("pages/settings.rs")),
            ("pages/tweaks.rs", include_str!("pages/tweaks.rs")),
            ("pages/tuning.rs", include_str!("pages/tuning.rs")),
            ("demo.rs", include_str!("demo.rs")),
        ];
        for (name, text) in sources {
            for (phrase, instead) in OFF_GLOSSARY {
                assert!(
                    !text.contains(phrase),
                    "({name}): expected {instead:?} | received: {phrase:?}"
                );
            }
        }
    }

    #[test]
    fn a_page_counts_what_the_simple_level_leaves_out() {
        use crate::backend::Backend;
        let snapshot = crate::demo::DemoBackend::new(crate::demo::Scenario::Healthy)
            .load()
            .expect("the demo loads");
        let hidden = |category, level, filter: &str| {
            hidden_count(&snapshot, category, level, filter, Language::English)
        };
        for category in Category::ALL {
            let simple = tweak_count(&snapshot, category, ViewLevel::Simple);
            let advanced = tweak_count(&snapshot, category, ViewLevel::Advanced);
            assert_eq!(
                hidden(category, ViewLevel::Simple, ""),
                advanced - simple,
                "({category:?} at the Simple level): expected what only Advanced lists"
            );
            assert_eq!(hidden(category, ViewLevel::Advanced, ""), 0, "({category:?} at Advanced)");
        }
        assert_eq!(
            tweak_count(&snapshot, Category::Security, ViewLevel::Simple),
            0,
            "(Security at the Simple level): expected the empty page that needs the button"
        );
        let matching = hidden(Category::Privacy, ViewLevel::Simple, "privacy.web-search");
        assert_eq!(matching, 1, "(filter for an advanced entry): expected it counted alone");
    }

    #[test]
    fn a_list_says_how_many_entries_it_leaves_out() {
        let english = Language::English;
        assert_eq!(hidden_text(41, false, english), "Advanced settings and checks not shown: 41");
        assert_eq!(
            hidden_text(1, true, english),
            "Matching advanced settings and checks not shown: 1"
        );
        assert_eq!(empty_listing_text(0, english), "There is nothing here.");
        assert_eq!(empty_listing_text(5, english), "There is nothing here at the Simple level.");
    }

    #[test]
    fn the_question_before_a_weakening_tweak_does_not_repeat_its_title_as_its_own() {
        let (question, text) = weakens_question(
            "Turn off Spectre variant 2 and Meltdown mitigations",
            "Programs can read memory they should not see.",
            Language::English,
        );
        assert_eq!(question, "Turn on this tweak?");
        assert_eq!(
            text,
            "\"Turn off Spectre variant 2 and Meltdown mitigations\" makes your PC less protected.\n\nPrograms can read memory they should not see.\n\nYou can turn this tweak off again at any time, which puts the previous setting back.",
            "(text): expected the tweak named inside it, then the risk | received: {text:?}"
        );
        // The question is the same for every tweak, so it cannot contradict
        // the button, whatever the title says.
        let (other, _) =
            weakens_question("Allow forcing a crash from the keyboard", "x", Language::English);
        assert_eq!(other, question);
    }

    /// Windows' message table as `FormatMessageW` gives it: a message for
    /// access denied only, with the line break Windows ends it with.
    fn fake_windows_messages(code: u32, language: Language) -> Option<String> {
        (code == 5).then(|| {
            language
                .pick(Text {
                    en: "Access is denied.\r\n",
                    pt_br: "Acesso negado.\r\n",
                    es: "Acceso denegado.\r\n",
                    fr: "Accès refusé.\r\n",
                })
                .to_owned()
        })
    }

    /// The reported bug: "O Windows negou o acesso. Acesso negado." said the
    /// refusal twice, SysPilot's words then Windows'.
    #[test]
    fn a_refusal_windows_words_is_said_once_in_its_words() {
        let error = |code: u32| SystemError {
            context: r"write HKLM\SOFTWARE\X\Value".into(),
            kind: SystemErrorKind::AccessDenied,
            code,
        };
        let lookup: Option<fn(u32, Language) -> Option<String>> = Some(fake_windows_messages);
        assert_eq!(
            system_error_words(&error(5), Language::PortugueseBrazil, lookup),
            "Acesso negado.",
            "(code Windows words): expected Windows' words alone"
        );
        assert_eq!(
            system_error_words(&error(1234), Language::PortugueseBrazil, lookup),
            "O Windows negou o acesso.",
            "(code Windows doesn't word): expected the kind of refusal"
        );
        assert_eq!(
            system_error_words(&error(5), Language::French, None),
            "Windows a refusé l'accès.",
            "(no lookup): expected the kind of refusal"
        );
    }

    #[test]
    fn a_refusal_is_worded_in_the_language_without_its_registry_path() {
        // The tests set no system message lookup, so only SysPilot's words show.
        let denied = SystemError {
            context: r"write HKLM\SOFTWARE\X\Value".into(),
            kind: SystemErrorKind::AccessDenied,
            code: 5,
        };
        for language in Language::ALL {
            let text = system_error_text(&denied, language);
            assert!(
                !text.contains("HKLM") && !text.contains("access denied"),
                "({language:?} refusal): expected no path and no English | received: {text:?}"
            );
        }
        assert_eq!(system_error_text(&denied, Language::French), "Windows a refusé l'accès.");
        let failure = Failure::Clash { first_id: "other.x".into(), first_title: "My value".into() };
        assert_eq!(
            failure_text(&failure, Language::Spanish),
            "\"My value\" establece la misma configuración con otro valor. Desactiva primero \"My value\"."
        );
        let stated = Failure::Stated(r"run C:\x.exe: expected exit code 0 | received: 1".into());
        assert_eq!(
            failure_text(&stated, Language::French),
            r"Run C:\x.exe: expected exit code 0 | received: 1.",
            "(a command's own words): expected them kept"
        );
    }

    #[test]
    fn a_row_lists_the_choices_and_what_the_kept_one_does_in_each_language() {
        let mut snapshot = healthy_snapshot_for_requirements();
        let transparency = |snapshot: &Snapshot, language| {
            tweak_rows(snapshot, Category::Other, ViewLevel::Advanced, "", language)
                .into_iter()
                .find(|row| row.id == "other.transparency")
                .unwrap()
        };
        for status in &mut snapshot.states {
            if status.id == "other.transparency" {
                status.state = ActionState::Compliant;
            }
        }
        let row = transparency(&snapshot, Language::English);
        assert_eq!((row.choices, row.effect), (vec!["On".to_owned(), "Off".to_owned()], None));
        assert_eq!(row.badge, None, "(left alone at its default): expected no \"Already set\"");

        for status in &mut snapshot.states {
            if status.id == "other.transparency" {
                (status.enabled, status.choice) = (true, Some("off".into()));
            }
        }
        for (language, off, effect) in [
            (Language::English, "Off", "Windows and surfaces use solid colors."),
            (
                Language::French,
                "Désactivé",
                "Les fenêtres et les surfaces utilisent des couleurs unies.",
            ),
        ] {
            let row = transparency(&snapshot, language);
            assert_eq!((row.choices[1].as_str(), row.effect.as_deref()), (off, Some(effect)));
        }
    }

    #[test]
    fn the_lines_of_the_list_and_what_they_keep_match() {
        let snapshot = healthy_snapshot_for_requirements();
        let tweak = snapshot.catalog.get("other.transparency").unwrap();
        for (line, choice) in [(0, None), (1, Some("on")), (2, Some("off"))] {
            let keep = choice.map_or(Keep::LeaveAlone, |key| Keep::Choice(key.into()));
            assert_eq!(keep_at(tweak, Some(line)), Some(keep), "(line {line})");
            assert_eq!(choice_line(tweak, choice), Some(line), "({choice:?})");
        }
        assert_eq!((keep_at(tweak, None), keep_at(tweak, Some(3))), (None, None));
        assert_eq!(choice_line(tweak, Some("yearly")), None);
    }

    #[test]
    fn the_details_list_every_choice_and_the_setting_of_the_kept_one() {
        let mut snapshot = healthy_snapshot_for_requirements();
        let status = snapshot.states.iter_mut().find(|status| status.id == "other.transparency");
        let status = status.unwrap();
        (status.enabled, status.choice) = (true, Some("on".into()));
        let TweakDetails { facts, settings, .. } =
            tweak_details(&snapshot, "other.transparency", Language::English).unwrap();
        let listed: Vec<&str> = facts
            .iter()
            .skip_while(|(heading, _)| *heading != "Choices")
            .take(2)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            listed,
            [
                "On: Windows and surfaces let some of what's behind them through.",
                "Off: Windows and surfaces use solid colors.",
            ],
            "(details): expected a line for each choice | received: {facts:?}"
        );
        assert!(
            settings.iter().any(|setting| setting.0.ends_with("EnableTransparency = dword:1")),
            "(kept on): expected the setting with 1 | received: {settings:?}"
        );
    }

    #[test]
    fn a_choice_this_version_lacks_is_named_and_the_entry_stays_usable() {
        let mut snapshot = healthy_snapshot_for_requirements();
        for status in &mut snapshot.states {
            if status.id == "other.transparency" {
                status.enabled = true;
                status.state = ActionState::NotApplicable {
                    reason: Inapplicable::ChoiceMissing { choice: "yearly".into() },
                };
            }
        }
        for language in Language::ALL {
            let rows = tweak_rows(&snapshot, Category::Other, ViewLevel::Advanced, "", language);
            let row = rows.into_iter().find(|row| row.id == "other.transparency").unwrap();
            assert!(row.available, "({language:?}): expected the list usable");
            assert!(
                row.note.as_deref().is_some_and(|note| note.contains("yearly")),
                "({language:?}): expected the choice named | received: {:?}",
                row.note
            );
        }
    }

    #[test]
    fn the_question_about_another_choice_names_the_entry_and_what_needs_it() {
        for language in Language::ALL {
            let (question, text, agree) = choice_turns_off_question("Pace", "\"Paced\"", language);
            assert!(
                question.ends_with('?') && text.contains("Pace") && text.contains("\"Paced\""),
                "({language:?}): expected both named | received: {text:?}"
            );
            assert!(!agree.is_empty());
        }
    }

    #[test]
    fn an_entry_that_is_off_says_what_it_needs_until_that_is_on() {
        let mut snapshot = healthy_snapshot_for_requirements();
        let needs = |snapshot: &Snapshot| {
            tweak_rows(snapshot, Category::Other, ViewLevel::Advanced, "", Language::English)
                .into_iter()
                .find(|row| row.id == "other.widgets")
                .unwrap()
                .needs
        };
        assert_eq!(
            needs(&snapshot).as_deref(),
            Some("Needs \"Transparency effects\"."),
            "(widgets off, transparency off)"
        );
        for status in &mut snapshot.states {
            if status.id == "other.transparency" {
                status.enabled = true;
            }
        }
        assert_eq!(needs(&snapshot), None, "(transparency on): expected nothing more needed");
        assert_eq!(needs_text(&[], Language::French), None);
    }

    /// The healthy demo with `other.widgets` made to require
    /// `other.transparency`, and both off.
    fn healthy_snapshot_for_requirements() -> Snapshot {
        use crate::backend::Backend as _;
        use crate::demo::{DemoBackend, Scenario};
        let mut snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap();
        let catalog = std::sync::Arc::make_mut(&mut snapshot.catalog);
        let widgets = catalog.tweaks.iter_mut().find(|tweak| tweak.id == "other.widgets");
        widgets.unwrap().requires = vec!["other.transparency".into()];
        for status in &mut snapshot.states {
            if ["other.widgets", "other.transparency"].contains(&status.id.as_str()) {
                status.enabled = false;
            }
        }
        snapshot
    }

    #[test]
    fn the_question_about_entries_changed_together_is_worded_in_each_language() {
        assert_eq!(
            together_question(true, "Top", "\"Base\"", 2, Language::English),
            (
                "Turn on what this needs too?".to_owned(),
                "\"Top\" does nothing without \"Base\".\n\nThey are turned on together. You can turn them off again at any time, which puts the previous settings back.".to_owned(),
                "Turn on both"
            )
        );
        assert_eq!(
            together_question(false, "Base", "\"Top\" and \"Mid\"", 3, Language::English),
            (
                "Turn off what needs this too?".to_owned(),
                "\"Base\" is needed by \"Top\" and \"Mid\".\n\nThey are turned off together, which puts the previous settings back.".to_owned(),
                "Turn off all"
            )
        );
        let english = ["Turn", "needs", " the ", "together"];
        for language in [Language::PortugueseBrazil, Language::Spanish, Language::French] {
            for (on, count) in [(true, 2), (true, 3), (false, 2), (false, 3)] {
                let (question, text, button) = together_question(on, "X", "Y", count, language);
                for part in [question.as_str(), text.as_str(), button] {
                    assert!(
                        !part.is_empty() && !english.iter().any(|word| part.contains(word)),
                        "({language:?}, on: {on}, {count} entries): expected no English | received: {part:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn unusual_states_are_explained_in_a_sentence() {
        let contested = status("a.b", true, ActionState::Contested { retry_in_secs: 125 });
        assert_eq!(
            entry_note(&contested, Language::English).as_deref(),
            Some(
                "Something else keeps changing this setting. SysPilot stopped restoring it and will try again in 2 min."
            ),
            "(contested, retry in 125 s): expected the sentence with 2 min"
        );
        let reason = Inapplicable::NeedsBuild { min: 26100, current: 22631 };
        let absent = ActionState::NotApplicable { reason: reason.clone() };
        assert_eq!(
            entry_note(&status("a.b", false, absent), Language::English).unwrap(),
            "This needs Windows build 26100 or later. This PC has build 22631."
        );
        let waiting = Inapplicable::RequirementOff { id: "a.base".into(), title: "Base".into() };
        let waits = status("a.b", true, ActionState::NotApplicable { reason: waiting.clone() });
        let badge = entry_badge(&waits, false, Language::English).unwrap();
        assert_eq!(
            (badge.text, badge.tone),
            ("Not applied yet", Tone::Caution),
            "(on, its requirement off): expected the badge of a setting that isn't in place"
        );
        for language in Language::ALL {
            let text = inapplicable_text(&waiting, language);
            assert!(
                text.contains("Base")
                    && (language == Language::English || !text.contains(" is on")),
                "({language:?} requirement that is off): expected its title in that language | received: {text:?}"
            );
        }
        // The service sends the reason as data, so every language words it.
        for language in Language::ALL {
            let text = inapplicable_text(&reason, language);
            assert!(
                text.contains("26100") && text.contains("22631"),
                "({language:?} build reason): expected both builds | received: {text:?}"
            );
        }
        assert_eq!(
            inapplicable_text(
                &Inapplicable::ServiceMissing { service: "Fax".into() },
                Language::French
            ),
            "Le service Fax n'est pas installé sur ce PC."
        );
        assert_eq!(
            entry_note(&status("a.b", true, ActionState::Compliant), Language::English),
            None
        );
        assert_eq!(
            entry_note(&status("a.b", false, ActionState::Unknown), Language::English),
            None
        );
    }

    /// A Windows error ends with its code after the sentence; a full stop
    /// added after the bracket dangled: "Access is denied. (0x80070005)."
    #[test]
    fn a_sentence_gets_no_second_full_stop_after_an_error_code() {
        for (text, expected) in [
            ("access is denied. (0x80070005)", "Access is denied. (0x80070005)"),
            ("the driver refused", "The driver refused."),
            ("done!", "Done!"),
            // A bracket inside the sentence still needs its full stop.
            ("needs a restart (or a sign-out)", "Needs a restart (or a sign-out)."),
            ("", ""),
        ] {
            assert_eq!(sentence(text), expected, "(sentence of {text:?})");
        }
        // The fan problems keep their capitals but follow the same rule.
        assert_eq!(
            with_full_stop("Access is denied. (0x80070005)"),
            "Access is denied. (0x80070005)",
            "(with_full_stop): expected no full stop after the code"
        );
        assert_eq!(with_full_stop("Win32 error 5"), "Win32 error 5.");
    }

    #[test]
    fn simple_level_hides_advanced_tweaks_and_empty_categories() {
        let snapshot = snapshot(vec![]);
        assert_eq!(categories(&snapshot, ViewLevel::Simple), [Category::Privacy]);
        assert_eq!(
            categories(&snapshot, ViewLevel::Advanced),
            [Category::Privacy, Category::Security]
        );
        assert!(
            tweak_rows(&snapshot, Category::Security, ViewLevel::Simple, "", Language::English)
                .is_empty()
        );
        assert_eq!(
            tweak_rows(&snapshot, Category::Security, ViewLevel::Advanced, "", Language::English)
                .len(),
            2
        );
    }

    #[test]
    fn rows_are_cut_into_runs_where_their_section_changes() {
        let snapshot = snapshot(vec![]);
        let base =
            tweak_rows(&snapshot, Category::Privacy, ViewLevel::Simple, "", Language::English)
                .remove(0);
        let row = |id: &str, section: &str| TweakRow {
            id: id.into(),
            section: section.into(),
            ..base.clone()
        };
        let rows = [row("a", ""), row("b", "Sync"), row("c", "Sync"), row("d", "Privacy")];
        let refs: Vec<&TweakRow> = rows.iter().collect();
        let runs: Vec<(&str, Vec<&str>)> = sections(&refs)
            .into_iter()
            .map(|(section, members)| (section, members.iter().map(|m| m.id.as_str()).collect()))
            .collect();
        assert_eq!(
            runs,
            [("", vec!["a"]), ("Sync", vec!["b", "c"]), ("Privacy", vec!["d"])],
            "(sections): expected one run per change of section, in order"
        );
        let empty = sections(&[]);
        assert!(empty.is_empty(), "(no rows): expected no runs | received: {} run(s)", empty.len());
    }

    #[test]
    fn only_the_edge_page_carries_a_note_and_it_names_the_managed_message() {
        let noted: Vec<Category> = Category::ALL
            .into_iter()
            .filter(|c| category_note(*c, Language::English).is_some())
            .collect();
        assert_eq!(noted, [Category::Edge], "(category notes): expected Edge's only");
        assert_eq!(
            category_note(Category::Edge, Language::English),
            Some(
                "These switches set Edge's policies. While one is on, Edge says that it's managed by your organization and you can't change that setting in Edge."
            ),
            "(Edge note): expected the words Edge shows"
        );
    }

    #[test]
    fn rows_carry_state_flags_and_facts() {
        let mut ads = status("privacy.ads", true, ActionState::Compliant);
        ads.drift_count = 3;
        let snapshot = snapshot(vec![ads]);
        let row =
            &tweak_rows(&snapshot, Category::Privacy, ViewLevel::Simple, "", Language::English)[0];
        assert_eq!(
            (row.enabled, row.available, row.audit),
            (true, true, false),
            "(applied tweak): expected on, available and not a check"
        );
        assert_eq!(
            row.badge.as_ref().map(|badge| badge.text),
            Some("Applied"),
            "(applied tweak): expected the Applied badge"
        );
        assert_eq!(row.restored, 3, "(applied tweak): expected the drift count");

        let rows =
            tweak_rows(&snapshot, Category::Security, ViewLevel::Advanced, "", Language::English);
        assert_eq!(
            (rows[1].audit, rows[1].available),
            (true, false),
            "(check): expected a check with no switch"
        );
    }

    #[test]
    fn details_carry_the_facts_the_settings_and_the_source() {
        let mut ads = status("privacy.ads", true, ActionState::Compliant);
        ads.drift_count = 3;
        let snapshot = snapshot(vec![ads]);
        let details = tweak_details(&snapshot, "privacy.ads", Language::English);
        let details = details.expect("(tweak_details): expected details of a tweak in the catalog");
        assert_eq!(
            details.facts,
            [
                ("Side effects", "Ads are less relevant.".to_owned()),
                ("Takes effect", "After you sign out and back in".to_owned()),
            ]
        );
        assert_eq!(details.settings.len(), 1);
        assert_eq!(details.settings[0].1, "dword:1");
        assert_eq!(
            Some(details.source.as_str()),
            snapshot.catalog.get("privacy.ads").map(|tweak| tweak.source.as_str()),
            "(details source): expected the tweak's own source"
        );
    }

    #[test]
    fn side_effects_come_from_the_overlay_of_the_language() {
        let snapshot = snapshot(vec![]);
        let mut tweak =
            snapshot.catalog.get("privacy.ads").expect("(fixture): expected privacy.ads").clone();
        // A built-in ID, so the PT-BR overlay has its side effects.
        tweak.id = "edge.sync".to_owned();
        assert_eq!(
            tweak_side_effects(&tweak, Language::English),
            "Ads are less relevant.",
            "(English side effects): expected the catalog's own text"
        );
        assert_eq!(
            tweak_side_effects(&tweak, Language::PortugueseBrazil),
            "O que foi sincronizado continua na sua conta, mas não chega mais a este PC.",
            "(PT-BR side effects): expected the overlay's text"
        );
    }

    #[test]
    fn reading_counts_agree_with_their_number() {
        for (count, english, portuguese) in [
            (
                1,
                "1 hidden reading can be shown again at the Advanced level.",
                "1 leitura oculta pode ser exibida novamente no nível Avançado.",
            ),
            (
                3,
                "3 hidden readings can be shown again at the Advanced level.",
                "3 leituras ocultas podem ser exibidas novamente no nível Avançado.",
            ),
        ] {
            assert_eq!(hidden_readings_note(count, Language::English), english);
            assert_eq!(hidden_readings_note(count, Language::PortugueseBrazil), portuguese);
        }
        for (count, english, portuguese) in [
            (
                1,
                "1 more reading is listed at the Advanced level.",
                "Mais 1 leitura aparece no nível Avançado.",
            ),
            (
                2,
                "2 more readings are listed at the Advanced level.",
                "Mais 2 leituras aparecem no nível Avançado.",
            ),
        ] {
            assert_eq!(more_readings_note(count, Language::English), english);
            assert_eq!(more_readings_note(count, Language::PortugueseBrazil), portuguese);
        }
        // Spanish counts like English; French also takes the singular for 0.
        for (count, spanish, french) in [
            (
                0,
                "0 lecturas ocultas se pueden volver a mostrar en el nivel Avanzado.",
                "0 mesure masquée peut être affichée de nouveau au niveau Avancé.",
            ),
            (
                1,
                "1 lectura oculta se puede volver a mostrar en el nivel Avanzado.",
                "1 mesure masquée peut être affichée de nouveau au niveau Avancé.",
            ),
            (
                2,
                "2 lecturas ocultas se pueden volver a mostrar en el nivel Avanzado.",
                "2 mesures masquées peuvent être affichées de nouveau au niveau Avancé.",
            ),
        ] {
            assert_eq!(hidden_readings_note(count, Language::Spanish), spanish);
            assert_eq!(hidden_readings_note(count, Language::French), french);
        }
        assert_eq!(
            more_readings_note(1, Language::French),
            "1 mesure de plus figure au niveau Avancé."
        );
        assert_eq!(
            more_readings_note(2, Language::Spanish),
            "2 lecturas más aparecen en el nivel Avanzado."
        );
    }

    #[test]
    fn a_decimal_takes_the_separator_of_the_regional_format() {
        for (number, separator, expected) in
            [("1.5", ',', "1,5"), ("3.60", '.', "3.60"), ("1.200", '٫', "1٫200"), ("41", ',', "41")]
        {
            assert_eq!(
                with_separator(number, separator),
                expected,
                "({number} with {separator:?}): expected {expected:?}"
            );
        }
        // The tests set no separator, so numbers keep the point.
        assert_eq!(decimal(1.25, 1), "1.2", "(no separator set): expected a point");
    }

    #[test]
    fn details_of_a_tweak_the_catalog_does_not_know_are_none() {
        let snapshot = snapshot(vec![]);
        assert_eq!(
            tweak_details(&snapshot, "no.such.tweak", Language::English),
            None,
            "(tweak_details): expected none for an ID that is not in the catalog"
        );
    }

    #[test]
    fn the_count_of_tweaks_is_the_number_of_rows_at_each_level() {
        let snapshot = snapshot(vec![]);
        for category in Category::ALL {
            for level in [ViewLevel::Simple, ViewLevel::Advanced] {
                assert_eq!(
                    tweak_count(&snapshot, category, level),
                    tweak_rows(&snapshot, category, level, "", Language::English).len(),
                    "(tweak_count of {category:?} at {level:?}): expected the number of rows"
                );
            }
        }
        assert_eq!(tweak_count(&snapshot, Category::Security, ViewLevel::Advanced), 2);
    }

    #[test]
    fn the_first_state_of_an_id_is_the_one_a_row_shows() {
        let snapshot = snapshot(vec![
            status("privacy.ads", true, ActionState::Compliant),
            status("privacy.ads", false, ActionState::Different),
        ]);
        let index = state_index(&snapshot);
        assert_eq!(index.len(), 1, "(state_index): expected one entry for one ID");
        assert!(
            index["privacy.ads"].enabled,
            "(state_index): expected the first state of the ID to win"
        );
        let row =
            &tweak_rows(&snapshot, Category::Privacy, ViewLevel::Simple, "", Language::English)[0];
        assert!(row.enabled, "(row of privacy.ads): expected the first state, which is on");
    }

    /// Regression test: Home sent the user to the Security page for a check,
    /// and at the Simple level that page lists none.
    #[test]
    fn a_sought_row_is_found_at_any_level_and_only_in_its_category() {
        let snapshot = snapshot(vec![status("security.check", false, ActionState::Different)]);
        let listed =
            tweak_rows(&snapshot, Category::Security, ViewLevel::Simple, "", Language::English);
        assert!(listed.is_empty(), "(Simple level): expected no row listed | received: {listed:?}");
        let sought = sought_row(&snapshot, Category::Security, "security.check", Language::English);
        let advanced =
            tweak_rows(&snapshot, Category::Security, ViewLevel::Advanced, "", Language::English);
        assert_eq!(
            sought.as_ref(),
            advanced.iter().find(|row| row.id == "security.check"),
            "(sought row): expected the row of the Advanced level"
        );
        assert_eq!(
            sought_row(&snapshot, Category::Privacy, "security.check", Language::English),
            None,
            "(another category): expected no row"
        );
    }

    #[test]
    fn the_button_that_opens_a_page_names_it() {
        assert_eq!(open_page("Privacy", Language::English), "Open Privacy");
        assert_eq!(open_page("Privacidade", Language::PortugueseBrazil), "Abrir Privacidade");
        assert_eq!(open_page("Privacidad", Language::Spanish), "Abrir Privacidad");
        assert_eq!(open_page("Sécurité", Language::French), "Ouvrir la page Sécurité");
    }

    #[test]
    fn a_filter_finds_its_words_in_any_order_and_without_accents() {
        let texts = ["Desativar a limitação de energia", "Ajuda em jogos."];
        for (filter, expected) in [
            ("limitacao", true),
            ("LIMITAÇÃO", true),
            ("energia limitação", true),
            ("jogos  energia", true),
            ("  ", true),
            ("energia edge", false),
        ] {
            assert_eq!(
                has_words(&texts, filter),
                expected,
                "(filter {filter:?}): expected a match: {expected}"
            );
        }
        assert!(has_words(&["Désactiver l'accès"], "l’acces"), "(typographic apostrophe)");
    }

    #[test]
    fn filter_matches_title_summary_and_id_ignoring_case() {
        let snapshot = snapshot(vec![]);
        let found = |filter| {
            tweak_rows(
                &snapshot,
                Category::Security,
                ViewLevel::Advanced,
                filter,
                Language::English,
            )
            .len()
        };
        assert_eq!(found("SECURE boot"), 1);
        assert_eq!(found("protection"), 1);
        assert_eq!(found("security."), 2);
        assert_eq!(found("no such thing"), 0);
    }

    /// Regression test: a turned-on custom action was counted on Home as
    /// one of the "tweaks you turned on".
    #[test]
    fn overview_counts_no_custom_action_as_a_tweak() {
        let snapshot = snapshot(vec![
            status("privacy.ads", true, ActionState::Compliant),
            status("custom.mine", true, ActionState::Different),
        ]);
        let counted = overview(&snapshot, &tweak_index(&snapshot));
        assert_eq!(
            (counted.enabled, counted.applied),
            (1, 1),
            "(a tweak and a custom action on): expected only the tweak counted | received: {counted:?}"
        );
    }

    #[test]
    fn overview_counts_tweaks_and_checks_separately() {
        let mut restored = status("privacy.ads", true, ActionState::Compliant);
        restored.drift_count = 4;
        let snapshot = snapshot(vec![
            restored,
            status("security.mitigations", true, ActionState::Contested { retry_in_secs: 60 }),
            status("security.check", false, ActionState::Compliant),
            status("custom.mine", false, ActionState::Different),
        ]);
        assert_eq!(
            overview(&snapshot, &tweak_index(&snapshot)),
            Overview { enabled: 2, applied: 1, checks_passed: 1, checks_total: 1, restored: 4 }
        );
        let attention = attention(&snapshot, &tweak_index(&snapshot), Language::English);
        assert_eq!(attention.len(), 1);
        assert_eq!(attention[0].title, "Turn off mitigations");
        assert_eq!(attention[0].badge.text, "Keeps changing");
        assert_eq!(attention[0].place, AttentionPlace::Category(Category::Security));
        assert_eq!(attention[0].entry.as_deref(), Some("security.mitigations"));
    }

    /// Home listed only entries, so power settings held back or failing
    /// left it saying everything was in place.
    #[test]
    fn power_settings_held_back_or_failing_ask_for_attention_on_the_power_page() {
        let mut snapshot = snapshot(Vec::new());
        let mut status = status_with_fans(DriverState::Missing, FanAvailability::NotInBuild);
        status.power.held_back = true;
        status.power.problems = vec![syspilot_proto::power::PowerProblem::Unread {
            part: syspilot_proto::power::PowerPart::Plans,
            error: SystemError { context: "x".into(), kind: SystemErrorKind::Other, code: 0 },
        }];
        snapshot.status = Some(status);

        let items = attention(&snapshot, &tweak_index(&snapshot), Language::English);
        let seen: Vec<_> = items
            .iter()
            .map(|item| (item.title.as_str(), item.badge.text, item.badge.tone, item.place))
            .collect();
        let power = AttentionPlace::Category(Category::Power);
        assert_eq!(
            seen,
            [
                ("Power settings", "Keeps changing", Tone::Caution, power),
                ("Power settings", "Failed", Tone::Bad, power),
            ],
            "(power attention): expected one contested and one failed item, both opening Power"
        );
        assert_eq!(
            items[0].note,
            power::HELD_BACK_TEXT,
            "(contested power item): expected the held-back text"
        );
        assert_eq!(
            items[1].note, "SysPilot couldn't read the power plans. Windows reported an error.",
            "(failed power item): expected the unreadable text"
        );
    }

    #[test]
    fn the_shared_button_labels_say_the_glossary_words_in_each_language() {
        type Label = fn(Language) -> &'static str;
        let labels: [(Label, [&str; 4]); 7] = [
            (
                apply_again,
                ["Apply again", "Aplicar novamente", "Volver a aplicar", "Appliquer à nouveau"],
            ),
            (cancel, ["Cancel", "Cancelar", "Cancelar", "Annuler"]),
            (
                keep_these_settings,
                [
                    "Keep these settings",
                    "Manter estas configurações",
                    "Mantener esta configuración",
                    "Conserver ces paramètres",
                ],
            ),
            (
                read_documentation,
                [
                    "Read the documentation",
                    "Ler a documentação",
                    "Leer la documentación",
                    "Lire la documentation",
                ],
            ),
            (remove, ["Remove", "Remover", "Quitar", "Supprimer"]),
            (save, ["Save", "Salvar", "Guardar", "Enregistrer"]),
            (
                update_now,
                ["Update now", "Atualizar agora", "Actualizar ahora", "Mettre à jour maintenant"],
            ),
        ];
        for (label, expected) in labels {
            let languages = [
                Language::English,
                Language::PortugueseBrazil,
                Language::Spanish,
                Language::French,
            ];
            let received = languages.map(label);
            assert_eq!(
                received, expected,
                "(label {:?}): expected it in each language | received: {received:?}",
                expected[0]
            );
        }
    }

    #[test]
    fn a_detail_follows_its_lead_as_a_sentence_and_a_blank_one_adds_nothing() {
        for (detail, expected) in [("no answer", "Failed. No answer."), ("  ", "Failed.")] {
            let received = with_detail("Failed.", detail);
            assert_eq!(
                received, expected,
                "(detail {detail:?}): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_part_that_could_not_be_read_or_put_back_is_named_in_each_language() {
        for language in Language::ALL {
            let read = couldnt_read("X", language);
            let put_back = couldnt_put_back("X", language);
            assert!(
                read.ends_with(" X.") && put_back.ends_with(" X.") && read != put_back,
                "({language:?}): expected two sentences naming X | received: {read:?}, {put_back:?}"
            );
        }
    }

    #[test]
    fn power_settings_in_place_ask_for_nothing() {
        let mut snapshot = snapshot(Vec::new());
        snapshot.status = Some(status_with_fans(DriverState::Missing, FanAvailability::NotInBuild));
        let items = attention(&snapshot, &tweak_index(&snapshot), Language::English);
        assert!(items.is_empty(), "(power attention): expected no item | received: {items:?}");
    }

    /// What Home lists of a status that `change` has been made to.
    fn kept_items(change: impl FnOnce(&mut ServiceStatus)) -> Vec<AttentionItem> {
        let mut status = status_with_fans(DriverState::Missing, FanAvailability::NotInBuild);
        change(&mut status);
        let mut snapshot = snapshot(Vec::new());
        snapshot.status = Some(status);
        attention(&snapshot, &tweak_index(&snapshot), Language::English)
    }

    /// Issue #621: kept time and language settings held back or failing left
    /// Home saying everything was in place.
    #[test]
    fn time_and_language_settings_held_back_or_failing_ask_for_attention() {
        let items = kept_items(|status| {
            status.region.held_back = true;
            status.region.problems = vec![RegionProblem::UserUnread(SystemError {
                context: "x".into(),
                kind: SystemErrorKind::Other,
                code: 0,
            })];
        });
        let seen: Vec<_> = items
            .iter()
            .map(|item| (item.title.as_str(), item.badge.text, item.place, item.note.as_str()))
            .collect();
        let place = AttentionPlace::Category(Category::Region);
        assert_eq!(
            seen,
            [
                ("Time and language", "Keeps changing", place, region::HELD_BACK_TEXT),
                (
                    "Time and language",
                    "Failed",
                    place,
                    "SysPilot couldn't read your language settings. Windows reported an error."
                ),
            ],
            "(time and language attention): expected one contested and one failed item"
        );
    }

    /// Issue #643: the clock's problem is apart from the others in the status,
    /// and Home left it out.
    #[test]
    fn a_clock_that_could_not_be_synced_asks_for_attention() {
        let failure = syspilot_proto::region::JobFailure::ClockTooFar;
        let expected = region::clock_problem_text(&failure, Language::English);
        let items = kept_items(|status| status.region.clock.problem = Some(failure));
        let seen: Vec<_> = items
            .iter()
            .map(|item| (item.title.as_str(), item.badge.text, item.place, item.note.as_str()))
            .collect();
        let place = AttentionPlace::Category(Category::Region);
        assert_eq!(
            seen,
            [("Time and language", "Failed", place, expected.as_str())],
            "(clock not synced): expected one failed item"
        );
    }

    /// Issue #621, for the memory management settings.
    #[test]
    fn memory_management_settings_held_back_or_failing_ask_for_attention() {
        let items = kept_items(|status| {
            status.mmagent.held_back = true;
            status.mmagent.problems = vec![syspilot_proto::mmagent::MmAgentProblem::ApplyFailed(
                syspilot_proto::mmagent::MmAgentFailure::ExitCode(1),
            )];
        });
        let seen: Vec<_> = items
            .iter()
            .map(|item| (item.title.as_str(), item.badge.text, item.place, item.note.as_str()))
            .collect();
        let place = AttentionPlace::Category(Category::Performance);
        assert_eq!(
            seen,
            [
                (
                    "Memory management",
                    "Keeps changing",
                    place,
                    syspilot_text::mmagent::held_back_text(Language::English)
                ),
                (
                    "Memory management",
                    "Failed",
                    place,
                    "SysPilot couldn't apply the memory management settings. PowerShell ended with code 1."
                ),
            ],
            "(memory management attention): expected one contested and one failed item"
        );
    }

    #[test]
    fn what_the_user_cannot_act_on_asks_for_nothing_on_home() {
        type Change = fn(&mut ServiceStatus);
        let cases: [(&str, Change); 3] = [
            ("no session", |status| status.region.problems = vec![RegionProblem::NoSession]),
            ("a clock sync still being tried again", |status| {
                status.region.clock.problem =
                    Some(syspilot_proto::region::JobFailure::NoTimeServer);
                status.region.clock.syncing = true;
            }),
            ("a switch this PC doesn't offer", |status| {
                status.mmagent.problems = vec![MmAgentProblem::Unsupported(vec![
                    syspilot_proto::mmagent::MmAgentPart::OperationApi,
                ])];
            }),
        ];
        for (name, change) in cases {
            let items = kept_items(change);
            assert!(items.is_empty(), "({name}): expected no item | received: {items:?}");
        }
    }

    /// Issue #108: a tuning device whose values failed, were contested or
    /// are held back showed only on the Tuning page.
    #[test]
    fn tuning_devices_that_need_the_user_ask_for_attention_on_the_tuning_page() {
        // As the service reports them: a setting is in effect for every
        // device but the one left to its driver.
        let device = |key: &str, state: TuningState| TuningDevice {
            key: key.into(),
            name: format!("Card {key}"),
            enabled: state != TuningState::Unmanaged,
            state,
            ..TuningDevice::default()
        };
        let mut status = status_with_fans(DriverState::Missing, FanAvailability::NotInBuild);
        status.tuning.devices = vec![
            device("applied", TuningState::Applied),
            device("left", TuningState::Unmanaged),
            device("gone", TuningState::Missing),
            // Being set right now: nothing for the user to do (review of #109).
            device("setting", TuningState::Different),
            device("contested", TuningState::Contested),
            device("held", TuningState::Held),
            device("moved", TuningState::HeldMoved),
            device("failed", TuningState::Failed { reason: "driver refused".into() }),
        ];
        let mut snapshot = snapshot(Vec::new());
        snapshot.status = Some(status);

        let items = attention(&snapshot, &tweak_index(&snapshot), Language::English);
        let seen: Vec<_> =
            items.iter().map(|item| (item.title.as_str(), item.badge.text, item.place)).collect();
        assert_eq!(
            seen,
            [
                ("Card contested", "Keeps changing", AttentionPlace::Tuning),
                ("Card held", "Held back", AttentionPlace::Tuning),
                ("Card moved", "Held back", AttentionPlace::Tuning),
                ("Card failed", "Failed", AttentionPlace::Tuning),
            ],
            "(tuning attention): expected the contested, held, moved and failed devices, opening Tuning"
        );
        assert_eq!(
            items[3].note, "The values couldn't be set. Driver refused.",
            "(failed device): expected the reason as a sentence"
        );
    }

    #[test]
    fn failed_check_asks_for_attention_with_its_summary() {
        let snapshot = snapshot(vec![status("security.check", false, ActionState::Different)]);
        let attention = attention(&snapshot, &tweak_index(&snapshot), Language::English);
        assert_eq!(
            (attention[0].badge.text, attention[0].note.as_str(), attention[0].place),
            (
                "Needs attention",
                "Secure Boot stops tampered boot software.",
                AttentionPlace::Category(Category::Security)
            ),
            "(failed check): expected the badge, its summary and its category"
        );
    }

    #[test]
    fn readings_use_fitting_precision_and_units() {
        assert_eq!(reading_text(Some(45.4), SensorKind::Temperature), "45 °C");
        assert_eq!(reading_text(Some(12.34), SensorKind::Power), "12.3 W");
        assert_eq!(reading_text(Some(1234.4), SensorKind::Fan), "1234 RPM");
        assert_eq!(reading_text(Some(4200.0), SensorKind::Frequency), "4.20 GHz");
        assert_eq!(reading_text(Some(800.0), SensorKind::Frequency), "800 MHz");
        assert_eq!(reading_text(Some(1.2345), SensorKind::Voltage), "1.234 V");
        assert_eq!(reading_text(Some(1536.0 * 1024.0), SensorKind::Data), "1.5 MB");
        assert_eq!(reading_text(Some(2048.0), SensorKind::Throughput), "2.0 KB/s");
        assert_eq!(reading_text(None, SensorKind::Load), "—");
        assert_eq!(bytes_text(512.0), "512 B");
        assert_eq!(bytes_text(34.0 * 1024.0 * 1024.0 * 1024.0), "34.0 GB");
    }

    #[test]
    fn readings_ask_for_a_redraw_only_on_a_visible_page_that_shows_them() {
        for (shows, unseen, expected) in
            [(true, false, true), (true, true, false), (false, false, false), (false, true, false)]
        {
            assert_eq!(
                redraw_on_reading(shows, unseen),
                expected,
                "(redraw on reading): expected {expected} | received: page shows readings \
                 {shows}, window unseen {unseen}"
            );
        }
    }

    #[test]
    fn trends_keep_one_minute_and_restart_on_a_new_sensor_set() {
        let mut trends = Trends::default();
        for second in 0..(TREND_LEN + 5) {
            let failed_read = Sample { id: 1, value: None };
            trends.push(1, &[Sample { id: 0, value: Some(second as f64) }, failed_read]);
        }
        assert_eq!(trends.series(0).len(), TREND_LEN);
        assert_eq!(trends.latest(0), Some((TREND_LEN + 4) as f64));
        assert_eq!(trends.range(0), Some((5.0, (TREND_LEN + 4) as f64)));
        assert_eq!(trends.latest(1), None, "a sensor that could not be read has a gap");
        assert_eq!(trends.range(1), None);
        assert_eq!(trends.latest(7), None, "an unknown sensor has no history");

        trends.push(2, &[Sample { id: 0, value: Some(1.0) }]);
        assert_eq!(trends.series(0), [Some(1.0)], "IDs of a new set mean other sensors");
    }

    #[test]
    fn trends_of_another_sensor_set_than_the_listed_one_read_as_empty() {
        let mut trends = Trends::default();
        trends.push(1, &[Sample { id: 0, value: Some(40.0) }]);
        assert_eq!(trends.generation(), 1);
        assert_eq!(trends.of_set(1).latest(0), Some(40.0), "(listed set 1): expected its reading");

        // The set changed: samples of generation 2 arrive while the page
        // still lists generation 1, with other sensors at those IDs.
        trends.push(2, &[Sample { id: 0, value: Some(3000.0) }]);
        let stale = trends.of_set(1);
        assert_eq!(stale.latest(0), None, "(listed set 1, samples of set 2): expected no reading");
        assert_eq!(stale.range(0), None);
        assert_eq!(stale.numbered_chart_points(0), (0, Vec::new()));
        assert_eq!(
            trends.of_set(2).latest(0),
            Some(3000.0),
            "(listed set 2): expected its reading"
        );
        assert_eq!(trends.of_set(0).latest(0), None, "(no list yet): expected no reading");
    }

    #[test]
    fn cleared_trends_hold_nothing_and_count_from_the_start() {
        let mut trends = Trends::default();
        for second in 0..7 {
            trends.push(1, &[Sample { id: 0, value: Some(f64::from(second)) }]);
        }
        trends.clear();
        assert_eq!(trends, Trends::default(), "(cleared trends): expected the empty state");

        // The same generation again, as from a restarted service.
        trends.push(1, &[Sample { id: 0, value: Some(9.0) }]);
        assert_eq!(trends.series(0), [Some(9.0)]);
        assert_eq!(trends.numbered_chart_points(0), (0, Vec::new()), "buckets count from 0 again");
    }

    /// The points of a trend line, without their numbers.
    fn chart_points(trends: &Trends, id: u32) -> Vec<Option<f64>> {
        trends.numbered_chart_points(id).1
    }

    #[test]
    fn chart_points_average_complete_buckets_and_only_move_when_one_completes() {
        let mut trends = Trends::default();
        let push = |trends: &mut Trends, value: Option<f64>| {
            trends.push(1, &[Sample { id: 0, value }]);
        };
        push(&mut trends, Some(1.0));
        assert!(chart_points(&trends, 0).is_empty(), "(1 sample): expected no complete bucket");
        push(&mut trends, Some(3.0));
        assert_eq!(chart_points(&trends, 0), [Some(2.0)]);
        push(&mut trends, None);
        assert_eq!(chart_points(&trends, 0), [Some(2.0)], "a half bucket changes nothing");
        push(&mut trends, Some(5.0));
        assert_eq!(chart_points(&trends, 0), [Some(2.0), Some(5.0)], "a failed read is skipped");
        push(&mut trends, None);
        push(&mut trends, None);
        assert_eq!(
            chart_points(&trends, 0),
            [Some(2.0), Some(5.0), None],
            "an empty bucket is a gap"
        );
    }

    #[test]
    fn chart_points_keep_their_count_while_the_oldest_bucket_leaves_the_window() {
        let mut trends = Trends::default();
        for second in 0..TREND_LEN {
            trends.push(1, &[Sample { id: 0, value: Some(second as f64) }]);
        }
        let full = chart_points(&trends, 0);
        assert_eq!(full.len(), CHART_POINTS);

        // Samples 1..=60 are kept: bucket 0-1 lost sample 0, bucket 60-61 is half full.
        trends.push(1, &[Sample { id: 0, value: Some(TREND_LEN as f64) }]);
        let points = chart_points(&trends, 0);
        assert_eq!(
            points.len(),
            CHART_POINTS,
            "(points with sample 0 gone): expected {CHART_POINTS} | received: {}",
            points.len()
        );
        assert_eq!(points[0], Some(1.0), "(oldest point): expected what is left, sample 1");
        assert_eq!(points[1..], full[1..], "the other points are unchanged, so nothing moves");
        assert_eq!(trends.numbered_chart_points(0).0, 0, "(first point): expected bucket 0");

        trends.push(1, &[Sample { id: 0, value: Some(61.0) }]);
        let (first, points) = trends.numbered_chart_points(0);
        assert_eq!(first, 1, "(first point after bucket 0 left): expected bucket 1");
        assert_eq!(points.last(), Some(&Some(60.5)), "(newest point): expected samples 60 and 61");
        assert!(chart_points(&trends, 9).is_empty(), "an unknown sensor has no points");
    }

    /// Pushes 75 seconds, so that the oldest 15 have left the window, of three
    /// sensors with one of the awkward shapes each: sensor 0 reads every
    /// second, sensor 1 misses every third, and sensor 2 first shows up in the
    /// 41st sample. The samples come in reverse order of their IDs.
    fn pinned_history() -> Trends {
        let mut trends = Trends::default();
        for second in 0..75_u32 {
            let t = f64::from(second);
            let mut samples = Vec::new();
            if second >= 40 {
                samples.push(Sample { id: 2, value: Some(t * 0.5) });
            }
            let read_one = (second % 3 != 0).then_some(t * 10.0);
            samples.push(Sample { id: 1, value: read_one });
            samples.push(Sample { id: 0, value: Some(t) });
            trends.push(7, &samples);
        }
        trends
    }

    #[test]
    fn the_chart_points_of_a_known_history_are_pinned() {
        let trends = pinned_history();
        // Sensor 0 keeps seconds 15..=74. Its buckets start on even seconds
        // from 14, whose first sample is gone: the bucket is what is left.
        let (first, points) = trends.numbered_chart_points(0);
        let mut expected = vec![Some(15.0)];
        expected.extend((16..=72).step_by(2).map(|start| Some(f64::from(start) + 0.5)));
        assert_eq!(first, 7, "(sensor 0, first point): expected bucket 7 | received: {first}");
        assert_eq!(points, expected, "(sensor 0, points): expected the bucket averages");

        // Sensor 1 reads nothing at the seconds 15, 18, 21, ...: a bucket
        // with one reading is that reading, and the oldest, with none, is a gap.
        let (first, points) = trends.numbered_chart_points(1);
        let mut expected = vec![None];
        expected.extend((16..=72).step_by(2).map(|start| {
            let (a, b) = (f64::from(start) * 10.0, f64::from(start + 1) * 10.0);
            Some(match (start % 3 == 0, (start + 1) % 3 == 0) {
                (true, _) => b,
                (_, true) => a,
                _ => (a + b) / 2.0,
            })
        }));
        assert_eq!(first, 7, "(sensor 1, first point): expected bucket 7 | received: {first}");
        assert_eq!(points, expected, "(sensor 1, points): expected the bucket averages");

        // Sensor 2 has 35 samples, seconds 40..=74, and starts on a bucket.
        let (first, points) = trends.numbered_chart_points(2);
        let expected: Vec<Option<f64>> =
            (40..=72).step_by(2).map(|start| Some((f64::from(start) + 0.5) * 0.5)).collect();
        assert_eq!(first, 20, "(sensor 2, first point): expected bucket 20 | received: {first}");
        assert_eq!(points, expected, "(sensor 2, points): expected the bucket averages");

        // The numbers around the points.
        assert_eq!(trends.latest(0), Some(74.0));
        assert_eq!(trends.latest(1), Some(740.0));
        assert_eq!(trends.latest(2), Some(37.0));
        assert_eq!(trends.range(0), Some((15.0, 74.0)));
        assert_eq!(trends.range(1), Some((160.0, 740.0)));
        assert_eq!(trends.range(2), Some((20.0, 37.0)));
        assert_eq!(trends.series(2).len(), 35);
    }

    #[test]
    fn a_sample_that_skips_sensors_leaves_a_gap_in_each_of_their_series() {
        let mut trends = Trends::default();
        trends.push(1, &[Sample { id: 3, value: Some(4.0) }, Sample { id: 1, value: Some(2.0) }]);
        trends.push(1, &[Sample { id: 0, value: Some(1.0) }]);
        let series: Vec<_> = (0..4).map(|id| trends.series(id)).collect();
        let expected = vec![
            vec![None, Some(1.0)],
            vec![Some(2.0), None],
            vec![None, None],
            vec![Some(4.0), None],
        ];
        assert_eq!(series, expected, "(series after two sparse samples): expected a gap per skip");
    }

    #[test]
    fn vitals_pick_one_sensor_per_headline_measure() {
        let sensor = |id, device, kind| SensorInfo {
            id,
            device,
            key: format!("s{id}"),
            label: format!("Sensor {id}"),
            kind,
            driver: false,
        };
        let sensors = SensorList {
            generation: 1,
            devices: vec![
                DeviceInfo { name: "CPU".into(), class: DeviceClass::Cpu },
                DeviceInfo { name: "GPU".into(), class: DeviceClass::Gpu },
            ],
            sensors: vec![
                sensor(0, 0, SensorKind::Frequency),
                sensor(1, 0, SensorKind::Load),
                sensor(2, 0, SensorKind::Load),
                sensor(3, 1, SensorKind::Temperature),
            ],
        };
        let picked: Vec<_> =
            vitals(&sensors, Language::English).iter().map(|v| (v.label, v.sensor.id)).collect();
        assert_eq!(picked, [("Processor load", 1), ("Graphics temperature", 3)]);
    }

    #[test]
    fn per_thread_and_per_core_sensors_are_told_from_the_rest() {
        for key in ["cpu.thread0.load", "cpu.thread27.load", "cpu.core3.temp", "cpu1.core12.temp"] {
            assert!(
                is_per_unit_sensor(key),
                "(sensor {key}): expected a per-unit sensor | received: false"
            );
        }
        for key in
            ["cpu.load", "cpu.core-max.temp", "cpu.package.temp", "board.fan1", "cpu.threads"]
        {
            assert!(
                !is_per_unit_sensor(key),
                "(sensor {key}): expected a main sensor | received: per-unit"
            );
        }
    }

    #[test]
    fn a_devices_sensors_split_into_main_and_per_unit() {
        let sensor = |id, device, key: &str| SensorInfo {
            id,
            device,
            key: key.into(),
            label: key.into(),
            kind: SensorKind::Load,
            driver: false,
        };
        let sensors = SensorList {
            generation: 1,
            devices: vec![
                DeviceInfo { name: "CPU".into(), class: DeviceClass::Cpu },
                DeviceInfo { name: "GPU".into(), class: DeviceClass::Gpu },
                DeviceInfo { name: "Idle".into(), class: DeviceClass::Board },
            ],
            sensors: vec![
                sensor(0, 0, "cpu.load"),
                sensor(1, 0, "cpu.thread0.load"),
                sensor(2, 1, "gpu0.load"),
                sensor(3, 0, "cpu.thread1.load"),
                sensor(4, 7, "orphan.load"),
            ],
        };
        let ids = |sensors: &[&SensorInfo]| sensors.iter().map(|s| s.id).collect::<Vec<_>>();
        let groups = sensors_by_device(&sensors, &BTreeSet::new());
        let received: Vec<_> = groups.iter().map(|g| (ids(&g.main), ids(&g.per_unit))).collect();
        assert_eq!(
            received,
            [(vec![0], vec![1, 3]), (vec![2], vec![]), (vec![], vec![])],
            "(sensors by device): expected one group per device, a sensor of an unknown device left out"
        );
    }

    #[test]
    fn chart_scales_fit_the_quantity() {
        assert_eq!(chart_scale(SensorKind::Load), (Some(0.0), Some(100.0)));
        assert_eq!(chart_scale(SensorKind::Temperature), (Some(20.0), Some(100.0)));
        assert_eq!(chart_scale(SensorKind::Throughput), (Some(0.0), None));
    }

    #[test]
    fn times_are_told_relative_to_now() {
        assert_eq!(ago_text(1000, 1000, Language::English), "Just now");
        assert_eq!(
            ago_text(1000, 1003, Language::English),
            "Just now",
            "a clock slightly behind is not the future"
        );
        assert_eq!(ago_text(1000, 959, Language::English), "41 s ago");
        assert_eq!(ago_text(100_000, 100_000 - 7500, Language::English), "2 h 5 min ago");
    }

    #[test]
    fn the_clock_reads_unix_seconds_that_do_not_go_back() {
        // 2024-01-01: any real clock is past it, a clock stuck at the epoch is not.
        const START_OF_2024: u64 = 1_704_067_200;
        let first = unix_now();
        let second = unix_now();
        assert!(
            first >= START_OF_2024 && second >= first,
            "(unix_now): expected seconds since 1970, not going back | received: {first} then {second}"
        );
    }

    #[test]
    fn history_kinds_use_the_glossary_terms() {
        use syspilot_proto::message::HistoryKind;
        let text = |kind| history_badge(kind, Language::English).text;
        assert_eq!(text(HistoryKind::Applied), "Applied");
        assert_eq!(text(HistoryKind::Restored), "Restored");
        assert_eq!(text(HistoryKind::Reverted), "Turned off");
        assert_eq!(text(HistoryKind::Contested), "Keeps changing");
        assert_eq!(text(HistoryKind::Refused), "Blocked by Windows");
        assert_eq!(text(HistoryKind::Failed), "Failed");
        assert_eq!(history_badge(HistoryKind::Refused, Language::English).tone, Tone::Bad);
    }

    fn history_event(unix_secs: u64, id: &str, detail: &str) -> HistoryEvent {
        HistoryEvent {
            unix_secs,
            id: id.to_owned(),
            kind: HistoryKind::Restored,
            detail: detail.to_owned(),
            note: None,
        }
    }

    #[test]
    fn history_rows_keep_their_keys_when_a_line_is_added_and_the_oldest_drops() {
        // A full page: 200 lines, newest first, one second apart.
        let full: Vec<HistoryEvent> = (0..200)
            .map(|age| history_event(10_000 - age, "privacy.ads", "dword:3 -> dword:0"))
            .collect();
        let before = history_keys(&full);

        let mut after_events = full.clone();
        after_events.insert(0, history_event(10_001, "privacy.ads", "dword:3 -> dword:0"));
        after_events.pop();
        let after = history_keys(&after_events);

        assert_eq!(after.len(), 200, "(history keys): expected one key per line");
        for (event, key) in full.iter().zip(&before).take(199) {
            assert!(
                after.contains(key),
                "(history key of the line at {}): expected it to survive a new line and the oldest dropping | received: {after:?}",
                event.unix_secs
            );
        }
    }

    #[test]
    fn history_rows_keep_their_keys_for_identical_lines_when_one_is_added() {
        let line = || history_event(500, "privacy.ads", "same");
        let before = history_keys(&[line(), line()]);
        let after = history_keys(&[history_event(501, "privacy.ads", "same"), line(), line()]);
        assert_eq!(
            after[1..],
            before[..],
            "(history keys): expected the lines under a new one to keep theirs"
        );
    }

    #[test]
    fn identical_history_lines_get_distinct_keys() {
        let keys = history_keys(&[
            history_event(500, "privacy.ads", "same"),
            history_event(500, "privacy.ads", "same"),
            history_event(500, "privacy.ads", "same"),
            history_event(500, "privacy.ads", "other"),
        ]);
        let distinct: BTreeSet<&String> = keys.iter().collect();
        assert_eq!(
            distinct.len(),
            keys.len(),
            "(history keys): expected every line to have its own key | received: {keys:?}"
        );
    }

    #[test]
    fn history_keys_are_empty_for_no_history() {
        assert!(history_keys(&[]).is_empty(), "(history keys): expected none for no lines");
    }

    #[test]
    fn entries_are_named_by_catalog_then_profile_then_id() {
        use syspilot_proto::action::{Action, ServiceAction, StartType};
        let mut snapshot = snapshot(vec![]);
        assert_eq!(
            entry_title(&snapshot, "privacy.ads", Language::English),
            "Turn off the advertising ID"
        );
        assert_eq!(entry_title(&snapshot, "custom.mine", Language::English), "custom.mine");
        snapshot.profile = Some(Profile {
            custom: vec![CustomAction {
                id: "custom.mine".into(),
                title: "My action".into(),
                enabled: true,
                action: Action::Service(ServiceAction {
                    service: "Spooler".into(),
                    start: StartType::Manual,
                }),
                triggers: Vec::new(),
            }],
            ..Profile::default()
        });
        assert_eq!(entry_title(&snapshot, "custom.mine", Language::English), "My action");
    }

    #[test]
    fn a_custom_action_is_found_by_its_id_and_only_with_a_readable_profile() {
        use syspilot_proto::action::{Action, ServiceAction, StartType};
        let action = |id: &str| CustomAction {
            id: id.into(),
            title: format!("Title of {id}"),
            enabled: true,
            action: Action::Service(ServiceAction {
                service: "Spooler".into(),
                start: StartType::Manual,
            }),
            triggers: Vec::new(),
        };
        let mut snapshot = snapshot(vec![]);
        assert_eq!(
            snapshot.custom_action("custom.second"),
            None,
            "(snapshot without a readable profile): expected no custom action"
        );
        snapshot.profile = Some(Profile {
            custom: vec![action("custom.first"), action("custom.second")],
            ..Profile::default()
        });
        assert_eq!(
            snapshot.custom_action("custom.second"),
            Some(&action("custom.second")),
            "(second of two custom actions): expected it found by its ID"
        );
        assert_eq!(
            snapshot.custom_action("custom.third"),
            None,
            "(ID of no custom action): expected none"
        );
    }

    #[test]
    fn a_history_line_without_an_id_is_titled_syspilot() {
        let received = entry_title(&snapshot(vec![]), "", Language::English);
        assert_eq!(received, "SysPilot", "(empty ID): expected SysPilot | received: {received:?}");
    }

    #[test]
    fn the_power_settings_lines_are_titled_for_the_settings_and_an_unknown_id_shows_as_it_is() {
        let snapshot = snapshot(vec![]);
        assert_eq!(
            entry_title(&snapshot, POWER_HISTORY_ID, Language::English),
            "Power settings",
            "(title of the power settings' history lines)"
        );
        assert_eq!(
            entry_title(&snapshot, "gone.tweak", Language::English),
            "gone.tweak",
            "(an ID that is no entry and not reserved): expected the ID itself"
        );
    }

    /// Regression for #530: these lines showed their bare ID as the title.
    #[test]
    fn time_and_language_and_memory_management_lines_are_titled_in_each_language() {
        let snapshot = snapshot(vec![]);
        for (id, english, french) in [
            (REGION_HISTORY_ID, "Time and language", "Heure et langue"),
            (MMAGENT_HISTORY_ID, "Memory management", "Gestion de la mémoire"),
        ] {
            let titled = entry_title(&snapshot, id, Language::English);
            assert_eq!(
                titled, english,
                "(history id {id:?}, English): expected {english:?} | received: {titled:?}"
            );
            let titled = entry_title(&snapshot, id, Language::French);
            assert_eq!(
                titled, french,
                "(history id {id:?}, French): expected {french:?} | received: {titled:?}"
            );
        }
    }

    #[test]
    fn the_tuning_lines_of_a_device_are_titled_with_its_name_as_the_page_shows_it() {
        let card = tuning_card();
        let missing = TuningDevice::missing(&TuningSetting {
            device: "gpu.amd-0000.bus-9".into(),
            enabled: true,
            values: BTreeMap::new(),
        });
        let mut status = status_with_fans(DriverState::Missing, FanAvailability::NotInBuild);
        status.tuning.devices = vec![card.clone(), missing.clone()];
        let snapshot = Snapshot { status: Some(status), ..snapshot(vec![]) };
        let titled = |key: &str| entry_title(&snapshot, &tuning_history_id(key), Language::English);
        assert_eq!(
            titled(&card.key),
            "Tuning of Radeon RX 550 Series",
            "(title of a listed card's lines): expected the name the Tuning page shows"
        );
        assert_eq!(
            titled(&missing.key),
            format!("Tuning of {}", missing.name),
            "(title of a card that is not in the PC): expected what the Tuning page shows, its key"
        );
        assert_eq!(
            titled("gpu.amd-1111.bus-1"),
            "Tuning",
            "(title of a card the status doesn't list): expected the generic title"
        );

        // Before the first status, and for a standard user, no card is known.
        let unknown = Snapshot { status: None, ..Snapshot::default() };
        assert_eq!(
            entry_title(&unknown, &tuning_history_id(&card.key), Language::English),
            "Tuning",
            "(title without a status): expected the generic title"
        );
    }

    #[test]
    fn category_counts_ignore_checks_and_hidden_tweaks() {
        let snapshot = snapshot(vec![
            status("security.mitigations", true, ActionState::Compliant),
            status("security.check", false, ActionState::Compliant),
        ]);
        assert_eq!(category_count(&snapshot, Category::Security, ViewLevel::Advanced), (1, 1));
        assert_eq!(category_count(&snapshot, Category::Security, ViewLevel::Simple), (0, 0));
        assert_eq!(category_count(&snapshot, Category::Privacy, ViewLevel::Simple), (0, 1));
    }

    #[test]
    fn the_home_summary_holds_what_the_separate_functions_report_at_each_level() {
        let mut restored = status("privacy.ads", true, ActionState::Compliant);
        restored.drift_count = 2;
        let snapshot = snapshot(vec![
            restored,
            status("security.mitigations", true, ActionState::Contested { retry_in_secs: 60 }),
            status("security.check", false, ActionState::Compliant),
        ]);
        for level in [ViewLevel::Simple, ViewLevel::Advanced] {
            let summary = HomeSummary::new(&snapshot, level, Language::English);
            assert_eq!(
                summary.overview,
                overview(&snapshot, &tweak_index(&snapshot)),
                "(overview at {level:?})"
            );
            assert_eq!(
                summary.attention,
                attention(&snapshot, &tweak_index(&snapshot), Language::English),
                "(attention at {level:?})"
            );
            let counted: Vec<_> =
                summary.categories.iter().map(|card| (card.category, card.on, card.all)).collect();
            let expected: Vec<_> = categories(&snapshot, level)
                .into_iter()
                .map(|category| {
                    let (on, all) = category_count(&snapshot, category, level);
                    (category, on, all)
                })
                .collect();
            assert_eq!(counted, expected, "(category cards at {level:?}) expected the counts");
        }
        let advanced = HomeSummary::new(&snapshot, ViewLevel::Advanced, Language::English);
        assert_eq!(
            advanced.categories,
            [
                CategoryCount { category: Category::Privacy, on: 1, all: 1 },
                CategoryCount { category: Category::Security, on: 1, all: 1 },
            ],
            "(advanced cards): expected privacy and security, each with its one tweak on"
        );
        let simple = HomeSummary::new(&snapshot, ViewLevel::Simple, Language::English);
        assert_eq!(
            simple.categories,
            [CategoryCount { category: Category::Privacy, on: 1, all: 1 }],
            "(simple cards): expected only the category with a simple tweak"
        );
    }

    #[test]
    fn the_home_summary_keeps_the_vitals_of_the_sensor_list() {
        let sensor = |id, kind| SensorInfo {
            id,
            device: 0,
            key: format!("cpu.s{id}"),
            label: format!("Sensor {id}"),
            kind,
            driver: false,
        };
        let sensors = SensorList {
            generation: 1,
            devices: vec![DeviceInfo { name: "CPU".into(), class: DeviceClass::Cpu }],
            sensors: vec![sensor(0, SensorKind::Frequency), sensor(1, SensorKind::Load)],
        };
        let snapshot = Snapshot { sensors, ..Snapshot::default() };
        let summary = HomeSummary::new(&snapshot, ViewLevel::Simple, Language::English);
        let labelled: Vec<_> =
            summary.vitals.iter().map(|vital| (vital.label, vital.sensor.id)).collect();
        assert_eq!(
            labelled,
            [("Processor load", 1)],
            "(vitals of the summary): expected the processor load sensor only"
        );
        assert_eq!(
            summary.vitals,
            vitals(&snapshot.sensors, Language::English),
            "(summary vs. vitals(, Language::English))"
        );
    }

    #[test]
    fn a_home_summary_of_nothing_loaded_is_empty() {
        let summary =
            HomeSummary::new(&Snapshot::default(), ViewLevel::Advanced, Language::English);
        assert_eq!(summary, HomeSummary::default());
    }

    #[test]
    fn only_hot_temperatures_are_coloured() {
        let sensor = |key: &str, kind| SensorInfo {
            id: 0,
            device: 0,
            key: key.into(),
            label: key.into(),
            kind,
            driver: false,
        };
        let temperature = sensor("cpu.package.temp", SensorKind::Temperature);
        assert_eq!(reading_tone(&temperature, Some(95.0)), Tone::Bad);
        assert_eq!(reading_tone(&temperature, Some(82.0)), Tone::Caution);
        assert_eq!(reading_tone(&temperature, Some(60.0)), Tone::Neutral);
        assert_eq!(reading_tone(&sensor("cpu.load", SensorKind::Load), Some(100.0)), Tone::Neutral);
        // An input nothing is wired to reads like this; it is not an alarm.
        let floating = sensor("board.temp.auxtin1", SensorKind::Temperature);
        assert_eq!(reading_tone(&floating, Some(109.0)), Tone::Neutral);
    }

    #[test]
    fn raw_board_inputs_are_detail_and_known_board_readings_are_not() {
        for key in
            ["board.temp.auxtin0", "board.temp.auxtin3", "board.vin0", "board.vin14", "board.pwm2"]
        {
            assert!(is_raw_board_input(key), "{key}");
        }
        for key in ["board.temp.systin", "board.temp.peci0", "board.fan2", "cpu.package.temp"] {
            assert!(!is_raw_board_input(key), "{key}");
        }
        let sensor = |id, key: &str| SensorInfo {
            id,
            device: 0,
            key: key.into(),
            label: key.into(),
            kind: SensorKind::Temperature,
            driver: true,
        };
        let sensors = SensorList {
            generation: 1,
            devices: vec![DeviceInfo { name: "Board".into(), class: DeviceClass::Board }],
            sensors: vec![sensor(0, "board.temp.systin"), sensor(1, "board.temp.auxtin1")],
        };
        let groups = sensors_by_device(&sensors, &BTreeSet::new());
        let (main, detail) = (&groups[0].main, &groups[0].per_unit);
        assert_eq!((main[0].id, detail[0].id), (0, 1));
    }

    #[test]
    fn hidden_sensors_leave_their_device_and_are_listed_apart() {
        let sensor = |id, key: &str| SensorInfo {
            id,
            device: 0,
            key: key.into(),
            label: key.into(),
            kind: SensorKind::Temperature,
            driver: true,
        };
        let sensors = SensorList {
            generation: 1,
            devices: vec![DeviceInfo { name: "Board".into(), class: DeviceClass::Board }],
            sensors: vec![
                sensor(0, "board.temp.systin"),
                sensor(1, "board.temp.auxtin1"),
                sensor(2, "board.temp.auxtin2"),
            ],
        };
        // One key this PC reports, one it does not (another board's).
        let hidden = BTreeSet::from(["board.temp.auxtin1".to_owned(), "other.temp".to_owned()]);
        let groups = sensors_by_device(&sensors, &hidden);
        let (main, detail) = (&groups[0].main, &groups[0].per_unit);
        let shown: Vec<u32> = main.iter().chain(detail).map(|sensor| sensor.id).collect();
        assert_eq!(shown, [0, 2], "(device sensors): expected the hidden one left out");
        let listed: Vec<u32> = hidden_sensors(&sensors, &hidden).iter().map(|s| s.id).collect();
        assert_eq!(listed, [1], "(hidden list): expected only keys this PC reports");
    }

    #[test]
    fn the_tuning_problem_gets_a_lead_in_each_language() {
        let words = "(tuner): expected its report | received: nothing";
        for language in Language::ALL {
            let text = tuning_problem_text(words, language);
            assert!(
                text.ends_with(&sentence(words)) && text.len() > words.len() + 10,
                "({language:?}): expected a lead, then the tuner's words | received: {text:?}"
            );
        }
        assert_eq!(
            tuning_problem_text(" ", Language::Spanish),
            "SysPilot no pudo leer los valores de ajuste fino."
        );
    }

    #[test]
    fn status_problems_are_worded_in_each_language_with_the_detail_after() {
        let detail = "(state): expected a file it can write | received: access denied";
        let problems = [
            StatusProblem::ProfileUnread { detail: detail.into() },
            StatusProblem::ProfileSetAside {
                kept: "profile.rejected.toml".into(),
                detail: detail.into(),
            },
            StatusProblem::ProfileNotCarriedOver { detail: detail.into() },
            StatusProblem::NotSaved { detail: detail.into() },
            StatusProblem::SensorLogFailed { detail: detail.into() },
        ];
        for language in Language::ALL {
            for problem in &problems {
                let text = status_problem_text(problem, language);
                assert!(
                    text.ends_with(&sentence(detail)) && text.len() > detail.len() + 10,
                    "({language:?} {problem:?}): expected a lead, then the detail | received: {text:?}"
                );
                if language != Language::English {
                    let english = problem.to_string();
                    let lead = english.split([':', '.']).next().unwrap_or_default();
                    assert!(
                        !text.contains(lead),
                        "({language:?} {problem:?}): expected no English lead {lead:?} | received: {text:?}"
                    );
                }
            }
        }
        assert_eq!(
            status_problem_text(&StatusProblem::NotSaved { detail: " ".into() }, Language::French),
            "Les paramètres n'ont pas pu être enregistrés sur le disque.",
            "(no detail): expected the lead alone"
        );
    }

    #[test]
    fn driver_states_read_as_sentences() {
        assert_eq!(driver_text(&DriverState::Missing, Language::English).1, Tone::Caution);
        let ready = driver_text(&DriverState::Ready { version: "2.2.0".into() }, Language::English);
        assert_eq!(ready, ("PawnIO 2.2.0 is ready.".to_owned(), Tone::Good));
        let failed =
            driver_text(&DriverState::Failed { error: "access denied".into() }, Language::English);
        assert_eq!(failed.0, "PawnIO is installed but can't be used. Access denied.");
    }

    #[test]
    fn the_fan_page_says_of_a_driver_that_fails_what_every_other_page_says() {
        let status = |driver| status_with_fans(driver, read_only(FanReadOnly::NeedsDriver));
        for driver in [
            DriverState::TooOld { version: "1.0".into(), required: "2.0".into() },
            DriverState::Failed { error: "access denied".into() },
        ] {
            let (sentence, tone) = driver_text(&driver, Language::English);
            let gate = fan_gate(&status(driver.clone()), Language::English).unwrap();
            assert_eq!(
                gate.text,
                format!("Fan control is off. {sentence}"),
                "(fan gate for {driver:?}): expected the driver sentence of the other pages"
            );
            assert_eq!(gate.tone, tone, "(fan gate tone for {driver:?})");
        }
    }

    #[test]
    fn a_value_that_could_not_be_read_shows_the_glossary_word() {
        assert_eq!(UNKNOWN, "Unknown", "(UNKNOWN): expected the word of docs/ui-glossary.md");
    }

    #[test]
    fn a_switch_stands_where_the_user_put_it_until_the_answer_comes() {
        let mut pending = HashMap::new();
        let cases = [
            (standing(&pending, "power:keep", true), true, "nothing pending, reported on"),
            (standing(&pending, "power:keep", false), false, "nothing pending, reported off"),
        ];
        for (received, expected, case) in cases {
            assert_eq!(
                received, expected,
                "({case}): expected the reported value {expected} | received: {received}"
            );
        }
        pending.insert("power:keep".to_owned(), false);
        let cases = [
            (standing(&pending, "power:keep", true), false, "turned off, request under way"),
            (standing(&pending, "region:keep", true), true, "another key pending"),
        ];
        for (received, expected, case) in cases {
            assert_eq!(received, expected, "({case}): expected {expected} | received: {received}");
        }
    }

    fn update(mode: UpdateMode, state: UpdateState, checked_unix: Option<u64>) -> UpdateStatus {
        UpdateStatus { mode, state, checked_unix }
    }

    #[test]
    fn the_update_text_says_where_things_stand() {
        let now = 1_800_000_000;
        let text = |status: UpdateStatus| update_text(&status, now, Language::English);
        assert_eq!(
            text(update(UpdateMode::Notify, UpdateState::Idle, Some(now - 3 * 3600))),
            ("SysPilot is up to date. Last checked 3 h ago.".to_owned(), Tone::Good)
        );
        assert_eq!(
            text(update(UpdateMode::Notify, UpdateState::Idle, Some(now - 5))).0,
            "SysPilot is up to date. Last checked just now."
        );
        assert_eq!(
            text(update(UpdateMode::Off, UpdateState::Idle, None)).0,
            "SysPilot isn't checking for updates."
        );
        let never = text(update(UpdateMode::Notify, UpdateState::Idle, None)).0;
        assert_eq!(
            never,
            "SysPilot hasn't checked for updates yet. It does a few minutes after the PC starts.",
            "(never checked): expected the first-check line | received: {never:?}"
        );
        assert_eq!(
            text(update(UpdateMode::Notify, UpdateState::Checking, None)).0,
            "Checking for a new version."
        );
        let found = UpdateState::Available { version: "0.2.1".into() };
        assert_eq!(
            text(update(UpdateMode::Notify, found, Some(now))),
            ("SysPilot 0.2.1 is available.".to_owned(), Tone::Caution)
        );
        let failed = UpdateState::Failed { reason: UpdateFailure::NoRelease };
        assert_eq!(
            text(update(UpdateMode::Notify, failed, None)),
            (
                "The last update didn't work. SysPilot has no published release yet.".to_owned(),
                Tone::Bad
            )
        );
        let unavailable = text(update(UpdateMode::Notify, UpdateState::Unavailable, None));
        assert_eq!(
            unavailable,
            (
                "This copy of SysPilot doesn't update itself. An installed release does."
                    .to_owned(),
                Tone::Neutral
            ),
            "(unavailable): expected the line for a copy that doesn't update itself"
        );
    }

    #[test]
    fn only_a_found_or_installing_version_gets_a_banner() {
        let found = || UpdateState::Available { version: "0.2.1".into() };
        assert_eq!(
            update_banner(&update(UpdateMode::Notify, found(), None), Language::English),
            Some(("SysPilot 0.2.1 is available.".to_owned(), true))
        );
        let automatic =
            update_banner(&update(UpdateMode::Automatic, found(), None), Language::English);
        assert_eq!(
            automatic,
            Some((
                "SysPilot 0.2.1 is ready and will be installed when you close this window."
                    .to_owned(),
                true
            )),
            "(automatic mode, version found): expected the ready line with the offer | received: {automatic:?}"
        );
        let installing = update_banner(
            &update(UpdateMode::Notify, UpdateState::Installing, None),
            Language::English,
        );
        assert_eq!(
            installing,
            Some((
                "Installing the new version of SysPilot. This window closes when it is ready; open SysPilot again afterward."
                    .to_owned(),
                false
            )),
            "(installing): expected the line and no second offer | received: {installing:?}"
        );
        for quiet in [
            UpdateState::Idle,
            UpdateState::Checking,
            UpdateState::Failed { reason: UpdateFailure::Silent },
            UpdateState::Unavailable,
        ] {
            assert_eq!(
                update_banner(&update(UpdateMode::Notify, quiet, None), Language::English),
                None
            );
        }
    }

    #[test]
    fn every_update_mode_has_a_name_and_a_sentence() {
        let names: Vec<&str> =
            UpdateMode::ALL.into_iter().map(|m| update_mode_name(m, Language::English)).collect();
        assert_eq!(
            names,
            ["Don't check for updates", "Tell me about updates", "Install updates automatically"]
        );
        let details: Vec<&str> =
            UpdateMode::ALL.into_iter().map(|m| update_mode_detail(m, Language::English)).collect();
        assert_eq!(
            details,
            [
                "SysPilot never checks for a new version and never mentions one.",
                "SysPilot checks once a day and tells you when there is a new version. You decide when to install it.",
                "SysPilot checks once a day and installs a new version by itself while this window is closed."
            ],
            "(update mode details): expected one sentence for each mode"
        );
    }

    /// A status whose only meaningful parts are the driver and fan control.
    fn status_with_fans(driver: DriverState, availability: FanAvailability) -> ServiceStatus {
        ServiceStatus {
            version: "0.0.0".into(),
            instance: "Fake".into(),
            uptime_secs: 0,
            console: false,
            driver,
            driver_url: "https://pawnio.eu/".into(),
            features: Vec::new(),
            subscribers: 0,
            sampling: true,
            os_build: 26_200,
            log_dir: String::new(),
            fan_control: true,
            fans: FanStatus { availability, board: "Fake board".into(), channels: Vec::new() },
            update: UpdateStatus::default(),
            tuning: Default::default(),
            power: Default::default(),
            region: Default::default(),
            mmagent: Default::default(),
            problems: Vec::new(),
        }
    }

    fn tuning_control(key: &str, kind: TuningKind, state: Option<u8>) -> TuningControl {
        let (unit, min, max, default) = match kind {
            TuningKind::PowerLimit => (TuningUnit::Percent, -75, 75, 0),
            TuningKind::CoreVoltage | TuningKind::MemoryVoltage => {
                (TuningUnit::Millivolt, 700, 1075, 1050)
            }
            _ => (TuningUnit::Megahertz, 214, 1800, 1183),
        };
        TuningControl {
            key: key.into(),
            kind,
            state,
            unit,
            min,
            max,
            step: 1,
            default,
            current: default,
            wanted: None,
        }
    }

    fn tuning_card() -> TuningDevice {
        TuningDevice {
            key: "gpu.amd-699f.bus-3".into(),
            name: "Radeon RX 550 Series".into(),
            interface: "AMD Radeon driver (Overdrive N)".into(),
            controls: vec![
                tuning_control("power-limit", TuningKind::PowerLimit, None),
                tuning_control("core-p7-voltage", TuningKind::CoreVoltage, Some(7)),
                tuning_control("core-p7-clock", TuningKind::CoreClock, Some(7)),
                tuning_control("core-p1-clock", TuningKind::CoreClock, Some(1)),
                tuning_control("memory-p2-clock", TuningKind::MemoryClock, Some(2)),
            ],
            enabled: false,
            state: TuningState::Unmanaged,
        }
    }

    fn draft(values: &[(&str, i32)]) -> BTreeMap<String, i32> {
        values.iter().map(|(key, value)| ((*key).to_owned(), *value)).collect()
    }

    #[test]
    fn each_devices_tuning_buttons_are_named_after_it() {
        let names = tuning_action_names("Radeon RX 7800 XT", Language::English);
        assert!(
            names.iter().all(|name| name.contains("Radeon RX 7800 XT")),
            "(tuning button names): expected each to name the device | received: {names:?}"
        );
        let other = tuning_action_names("Ryzen 7 7700X", Language::English);
        assert!(
            names.iter().zip(&other).all(|(one, two)| one != two),
            "(two devices): expected different names | received: {names:?} and {other:?}"
        );
    }

    #[test]
    fn a_missing_devices_remove_button_is_named_after_it() {
        let name = tuning_remove_name("Radeon RX 7800 XT", Language::English);
        assert_eq!(name, "Remove the saved values of Radeon RX 7800 XT");
        assert_ne!(
            name,
            tuning_remove_name("Ryzen 7 7700X", Language::English),
            "(two missing devices): expected different names for their Remove buttons"
        );
    }

    #[test]
    fn the_tuning_apply_again_button_says_it_covers_every_device() {
        assert_eq!(TUNING_APPLY_AGAIN_NAME, "Apply the tuning of every device again");
        assert!(
            !TUNING_APPLY_AGAIN_NAME.contains("Remove"),
            "(Apply again of the tuning): expected a name apart from the Remove buttons"
        );
    }

    #[test]
    fn custom_action_and_tweak_buttons_are_named_after_their_row() {
        assert_eq!(
            custom_remove_name("Flush DNS", Language::English),
            "Remove the custom action Flush DNS"
        );
        assert_ne!(
            custom_remove_name("Flush DNS", Language::English),
            custom_remove_name("Hide Start", Language::English),
            "(two custom actions): expected different names for their Remove buttons"
        );
        assert_eq!(
            tweak_apply_again_name("Turn off the advertising ID", Language::English),
            "Apply again: Turn off the advertising ID"
        );
        assert_ne!(
            tweak_apply_again_name("Turn off the advertising ID", Language::English),
            tweak_apply_again_name("Turn off tips", Language::English),
            "(two tweaks): expected different names for their Apply again buttons"
        );
    }

    #[test]
    fn every_tuning_state_but_the_quiet_ones_has_a_badge_and_a_sentence() {
        let failed = TuningState::Failed { reason: "the driver refused the voltage".into() };
        let badge_text =
            |state: &TuningState| tuning_badge(state, Language::English).map(|badge| badge.text);
        assert_eq!(badge_text(&TuningState::Unmanaged), None);
        assert_eq!(tuning_note(&TuningState::Unmanaged, Language::English), None);
        assert_eq!(badge_text(&TuningState::Applied), Some("Applied"));
        assert_eq!(tuning_note(&TuningState::Applied, Language::English), None);
        assert_eq!(badge_text(&TuningState::Different), Some("Not applied yet"));
        assert_eq!(badge_text(&TuningState::Contested), Some("Keeps changing"));
        assert_eq!(badge_text(&TuningState::Held), Some("Held back"));
        assert_eq!(badge_text(&failed), Some("Failed"));
        assert_eq!(badge_text(&TuningState::Missing), Some("Not found"));
        assert_eq!(
            tuning_note(&failed, Language::English),
            Some(("The values couldn't be set. The driver refused the voltage.".to_owned(), true))
        );
        // The sentences the service writes to the history are the page's.
        assert_eq!(
            tuning_note(&TuningState::Contested, Language::English),
            Some((CONTESTED_TEXT.to_owned(), true)),
            "(note of a contested device): expected the shared sentence"
        );
        let held = tuning_note(&TuningState::Held, Language::English)
            .map(|(text, _)| text)
            .unwrap_or_default();
        assert_eq!(
            held,
            format!("{HELD_TEXT} Change them, or apply them again if they weren't the cause."),
            "(note of a held device): expected the shared sentence, then what to do"
        );
        assert_eq!(badge_text(&TuningState::HeldMoved), Some("Held back"));
        let moved = tuning_note(&TuningState::HeldMoved, Language::English)
            .map(|(text, _)| text)
            .unwrap_or_default();
        assert_eq!(
            moved,
            format!(
                "{HELD_MOVED_TEXT} Check them, then apply them again, or change them if they belong to the other card."
            ),
            "(note of a device held for moved cards): expected the shared sentence, then what to do"
        );
        // "Apply again" is offered where SysPilot stopped by itself.
        let offers = |state| tuning_note(&state, Language::English).map(|(_, again)| again);
        assert_eq!(offers(TuningState::Contested), Some(true));
        assert_eq!(offers(TuningState::Held), Some(true));
        assert_eq!(offers(TuningState::HeldMoved), Some(true));
        assert_eq!(offers(TuningState::Different), Some(false));
        assert_eq!(offers(TuningState::Missing), Some(false));
    }

    #[test]
    fn a_negative_tuning_value_is_written_as_it_is_typed() {
        // The number boxes show and take "-10"; the range under them must
        // not spell the same number with U+2212.
        for value in [-75, -10, 0, 1183] {
            let text = tuning_value_text(value, TuningUnit::Percent);
            let number = text.split('\u{a0}').next().unwrap_or_default();
            assert_eq!(
                number.parse::<i32>(),
                Ok(value),
                "(text of {value}): expected a number the box parses back | received: {text:?}"
            );
        }
        let control = tuning_control("power-limit", TuningKind::PowerLimit, None);
        let hint = tuning_control_hint(&control, 0, Language::English);
        assert!(
            !hint.contains('\u{2212}'),
            "(range hint): expected the hyphen-minus the box shows | received: {hint:?}"
        );
    }

    #[test]
    fn tuning_values_read_with_their_unit() {
        assert_eq!(tuning_value_text(-20, TuningUnit::Percent), "-20\u{a0}%");
        assert_eq!(tuning_value_text(1183, TuningUnit::Megahertz), "1183\u{a0}MHz");
        let mut control = tuning_control("power-limit", TuningKind::PowerLimit, None);
        assert_eq!(
            tuning_control_hint(&control, 0, Language::English),
            "-75\u{a0}% to 75\u{a0}%, default 0\u{a0}%"
        );
        assert_eq!(
            tuning_cell_note(&control, 0, Language::English),
            "",
            "default, shown and current agree"
        );
        control.current = 5;
        assert_eq!(
            tuning_control_hint(&control, 0, Language::English),
            "-75\u{a0}% to 75\u{a0}%, default 0\u{a0}% · now 5\u{a0}%"
        );
        assert_eq!(
            tuning_control_hint(&control, 5, Language::English),
            "-75\u{a0}% to 75\u{a0}%, default 0\u{a0}%",
            "shown and current agree"
        );
        assert_eq!(tuning_cell_note(&control, 0, Language::English), "now 5\u{a0}%");
        assert_eq!(tuning_cell_note(&control, 5, Language::English), "default 0\u{a0}%");
        assert_eq!(
            tuning_cell_note(&control, -20, Language::English),
            "default 0\u{a0}% · now 5\u{a0}%"
        );
    }

    #[test]
    fn a_control_shows_the_draft_then_the_saved_value_then_the_default() {
        let mut control = tuning_control("power-limit", TuningKind::PowerLimit, None);
        assert_eq!(tuning_shown_value(&control, None), 0);
        control.wanted = Some(-20);
        assert_eq!(tuning_shown_value(&control, None), -20);
        assert_eq!(tuning_shown_value(&control, Some(&draft(&[("power-limit", -30)]))), -30);
        assert_eq!(tuning_shown_value(&control, Some(&draft(&[("other", 1)]))), -20);
    }

    #[test]
    fn per_state_controls_become_table_rows_and_the_rest_stay_limits() {
        let card = tuning_card();
        let layout = tuning_layout(&card.controls);
        let keys = |controls: &[&TuningControl]| -> Vec<String> {
            controls.iter().map(|control| control.key.clone()).collect()
        };
        assert_eq!(keys(&layout.limits), ["power-limit"]);
        let states: Vec<u8> = layout.core.iter().map(|row| row.state).collect();
        assert_eq!(states, [1, 7], "lowest state first, whatever order they came in");
        let lowest = &layout.core[0];
        assert_eq!(
            (lowest.clock.map(|control| control.key.as_str()), lowest.voltage),
            (Some("core-p1-clock"), None),
            "(layout): expected state 1 with a clock and no voltage | received: {lowest:?}"
        );
        assert_eq!(
            layout.core[1].voltage.map(|control| control.key.as_str()),
            Some("core-p7-voltage")
        );
        assert_eq!(layout.memory.len(), 1);
        assert_eq!(tuning_layout(&[]), TuningLayout::default());
    }

    #[test]
    fn only_values_off_their_default_are_saved() {
        let mut card = tuning_card();
        assert!(tuning_values(&card, None).is_empty());
        card.controls[0].wanted = Some(-20);
        assert_eq!(tuning_values(&card, None), draft(&[("power-limit", -20)]));

        // A draft back at the default takes the value out again.
        let entered = draft(&[("power-limit", 0), ("core-p7-voltage", 1000)]);
        let values = tuning_values(&card, Some(&entered));
        assert_eq!(values, draft(&[("core-p7-voltage", 1000)]));
    }

    #[test]
    fn saving_replaces_the_devices_setting_and_keeps_the_others() {
        let other = TuningSetting { device: "gpu.other".into(), enabled: true, values: draft(&[]) };
        let saved = vec![
            other.clone(),
            TuningSetting { device: "gpu.card".into(), enabled: false, values: draft(&[("a", 1)]) },
        ];
        let settings = tuning_settings_with(&saved, "gpu.card", true, draft(&[("a", 2)]));
        assert_eq!(settings.len(), 2);
        assert_eq!(settings[0], other);
        assert_eq!((settings[1].enabled, &settings[1].values), (true, &draft(&[("a", 2)])));

        let added = tuning_settings_with(&[], "gpu.card", true, draft(&[]));
        assert_eq!(added.len(), 1, "turned on with nothing listed still holds the defaults");
        let emptied = tuning_settings_with(&saved, "gpu.card", false, draft(&[]));
        assert_eq!(emptied, [other], "off and nothing listed: the setting goes");
    }

    fn setting(device: &str, enabled: bool, values: &[(&str, i32)]) -> TuningSetting {
        TuningSetting { device: device.into(), enabled, values: draft(values) }
    }

    /// A save of `values` that leaves no draft behind.
    fn saving(device: &str, enabled: bool, values: BTreeMap<String, i32>) -> TuningAction {
        TuningAction::Save { device: device.into(), enabled, values, draft: BTreeMap::new() }
    }

    #[test]
    fn a_save_keeps_the_shown_values_and_a_copy_of_the_draft_they_came_from() {
        let mut card = tuning_card();
        card.controls[0].wanted = Some(-20);
        let entered = draft(&[("power-limit", -30), ("core-p7-voltage", 1000)]);
        let action = TuningAction::save(&card, Some(&entered), true);
        assert_eq!(
            action,
            TuningAction::Save {
                device: "gpu.amd-699f.bus-3".into(),
                enabled: true,
                values: entered.clone(),
                draft: entered,
            }
        );
        let untouched = TuningAction::save(&card, None, false);
        assert_eq!(
            untouched,
            TuningAction::Save {
                device: "gpu.amd-699f.bus-3".into(),
                enabled: false,
                values: draft(&[("power-limit", -20)]),
                draft: draft(&[]),
            },
            "(save): expected the saved values and an empty draft"
        );
    }

    #[test]
    fn a_save_forgets_only_the_entries_it_sent() {
        let sent = draft(&[("power-limit", -30), ("core-p7-voltage", 1000)]);
        // While the request was under way the voltage was changed and a
        // clock was entered.
        let mut drafts: TuningDrafts = HashMap::from([
            (
                "gpu.card".to_owned(),
                draft(&[("power-limit", -30), ("core-p7-voltage", 990), ("core-p7-clock", 1300)]),
            ),
            ("gpu.other".to_owned(), draft(&[("power-limit", -30)])),
        ]);
        tuning_drafts_after_save(&mut drafts, "gpu.card", &sent);
        assert_eq!(
            drafts["gpu.card"],
            draft(&[("core-p7-voltage", 990), ("core-p7-clock", 1300)]),
            "(draft): expected only the entries made after the send | received: {drafts:?}"
        );
        assert_eq!(drafts["gpu.other"], draft(&[("power-limit", -30)]), "another device's draft");

        // Nothing was entered since: the device has no draft left.
        let mut same: TuningDrafts = HashMap::from([("gpu.card".to_owned(), sent.clone())]);
        tuning_drafts_after_save(&mut same, "gpu.card", &sent);
        assert!(same.is_empty(), "(drafts): expected none left | received: {same:?}");
        // A device without a draft stays without one.
        tuning_drafts_after_save(&mut same, "gpu.card", &sent);
        assert!(
            same.is_empty(),
            "(drafts): expected none for a device without one | received: {same:?}"
        );
    }

    #[test]
    fn a_request_is_made_from_the_profile_as_it_is_when_it_is_sent() {
        let save = saving("gpu.card", true, draft(&[("a", 2)]));
        // The same action, sent after another client saved other devices.
        let at_the_click =
            [setting("gpu.other", true, &[]), setting("gpu.card", false, &[("a", 1)])];
        let at_the_send = [
            setting("gpu.other", true, &[("b", 5)]),
            setting("gpu.third", true, &[("c", 7)]),
            setting("gpu.card", false, &[("a", 1)]),
        ];
        let card = setting("gpu.card", true, &[("a", 2)]);
        assert_eq!(
            tuning_request(&save, &[], &at_the_click),
            Request::SetTuning(vec![setting("gpu.other", true, &[]), card.clone()])
        );
        assert_eq!(
            tuning_request(&save, &[], &at_the_send),
            Request::SetTuning(vec![
                setting("gpu.other", true, &[("b", 5)]),
                setting("gpu.third", true, &[("c", 7)]),
                card,
            ]),
            "(request): expected the other devices as saved at the send"
        );
    }

    #[test]
    fn removing_drops_one_device_and_applying_again_sends_no_settings() {
        let saved = [
            setting("gpu.other", true, &[("b", 5)]),
            setting("gpu.gone", false, &[("a", 1)]),
            setting("gpu.third", true, &[("c", 7)]),
        ];
        let remove = TuningAction::Remove { device: "gpu.gone".into() };
        assert_eq!(
            tuning_request(&remove, &[], &saved),
            Request::SetTuning(vec![saved[0].clone(), saved[2].clone()])
        );

        let again = TuningAction::ApplyAgain;
        assert_eq!(tuning_request(&again, &[], &saved), Request::ApplyTuning);
        assert_eq!(
            tuning_settings_after(&again, &[], &saved),
            saved,
            "(settings): expected the saved ones to stay in effect"
        );
    }

    #[test]
    fn the_switch_sends_what_is_saved_as_the_profile_has_it_when_it_is_sent() {
        let mut card = tuning_card();
        card.controls[0].wanted = Some(-20);
        let on = TuningAction::Switch { device: card.key.clone(), enabled: true };
        let off = TuningAction::Switch { device: card.key.clone(), enabled: false };
        let saved = [setting("gpu.other", true, &[("b", 5)])];

        // With -30 entered and not saved, a Save would send it. The switch
        // sends the saved -20 and leaves the entry a draft.
        let entered = draft(&[("power-limit", -30)]);
        let save = TuningAction::save(&card, Some(&entered), true);
        let saved_by_save = tuning_settings_after(&save, std::slice::from_ref(&card), &saved);
        assert_eq!(saved_by_save[1], setting(&card.key, true, &[("power-limit", -30)]));
        let expected = setting(&card.key, true, &[("power-limit", -20)]);
        let sent = tuning_settings_after(&on, std::slice::from_ref(&card), &saved);
        assert_eq!(
            sent,
            [saved[0].clone(), expected],
            "(switch on): expected the other device and the saved -20, not the entered -30"
        );
        let sent = tuning_settings_after(&off, std::slice::from_ref(&card), &saved);
        assert_eq!(
            sent,
            [saved[0].clone(), setting(&card.key, false, &[("power-limit", -20)])],
            "(switch off): expected the saved values kept, switched off"
        );

        // The values are those the device reports when the request is made:
        // another client saved a different limit in between.
        card.controls[0].wanted = Some(-10);
        let later = tuning_request(&on, std::slice::from_ref(&card), &saved);
        assert_eq!(
            later,
            Request::SetTuning(vec![
                saved[0].clone(),
                setting(&card.key, true, &[("power-limit", -10)])
            ])
        );

        // Nothing saved and switched off leaves no setting, and a device
        // that is gone is not switched.
        card.controls[0].wanted = None;
        assert_eq!(tuning_settings_after(&off, std::slice::from_ref(&card), &saved), saved);
        assert_eq!(tuning_settings_after(&on, &[], &saved), saved);
    }

    /// A card with `key` and `name` whose voltage of state 7 is saved as
    /// `wanted` and is `now` in effect. The state is what the service would
    /// say for that.
    fn card_at(
        key: &str,
        name: &str,
        state: TuningState,
        wanted: Option<i32>,
        now: i32,
    ) -> TuningDevice {
        let mut card = tuning_card();
        card.key = key.into();
        card.name = name.into();
        card.enabled = wanted.is_some();
        card.state = state;
        let voltage = card.controls.iter_mut().find(|control| control.key == "core-p7-voltage");
        let voltage = voltage.expect("the test card has a voltage in state 7");
        (voltage.wanted, voltage.current) = (wanted, now);
        card
    }

    /// The voltage of `card_at`'s card, saved in the profile.
    fn saved_voltage(key: &str, mv: i32) -> TuningSetting {
        setting(key, true, &[("core-p7-voltage", mv)])
    }

    /// The name the question about `action` is about, if it asks one.
    fn question<'a>(
        action: &TuningAction,
        devices: &'a [TuningDevice],
        saved: &[TuningSetting],
    ) -> Option<&'a str> {
        tuning_question(action, devices, saved).map(|device| device.name.as_str())
    }

    #[test]
    fn a_request_asks_about_a_held_voltage_whichever_device_the_user_clicked() {
        // Held back since an abnormal stop: its voltage is saved, the device
        // still holds the default. Any request lifts the hold.
        let held = card_at("gpu.held", "RX 550", TuningState::Held, Some(1000), 1050);
        let other = card_at("gpu.other", "RX 580", TuningState::Applied, None, 1050);
        let devices = [other, held];
        // The other card has a setting of its own, so that removing it is a
        // real removal and not a no-op.
        let saved =
            [saved_voltage("gpu.held", 1000), setting("gpu.other", true, &[("power-limit", -10)])];
        let limit_only = draft(&[("power-limit", -20)]);

        let remove = TuningAction::Remove { device: "gpu.other".into() };
        assert_eq!(
            tuning_settings_after(&remove, &devices, &saved),
            [saved[0].clone()],
            "(settings): expected only the held card's setting left"
        );
        let actions = [remove, saving("gpu.other", true, limit_only), TuningAction::ApplyAgain];
        for action in actions {
            let asked = question(&action, &devices, &saved);
            assert_eq!(
                asked,
                Some("RX 550"),
                "(question): expected one naming the held RX 550 for {action:?} | received: {asked:?}"
            );
        }
    }

    #[test]
    fn a_voltage_in_effect_asks_nothing_and_neither_does_a_limit() {
        let applied = card_at("gpu.card", "RX 550", TuningState::Applied, Some(1000), 1000);
        let devices = [applied];
        let saved = [saved_voltage("gpu.card", 1000)];
        // A limit edited on a card whose saved voltage is already in effect.
        let edit =
            saving("gpu.card", true, draft(&[("power-limit", -20), ("core-p7-voltage", 1000)]));
        let asked = question(&edit, &devices, &saved);
        assert_eq!(asked, None, "(question): expected none for a limit edit | received: {asked:?}");
        assert_eq!(question(&TuningAction::ApplyAgain, &devices, &saved), None);

        // Back to the driver's default is no voltage of the user's.
        let restore = saving("gpu.card", true, draft(&[]));
        let asked = question(&restore, &devices, &saved);
        assert_eq!(asked, None, "(question): expected none for the default | received: {asked:?}");
    }

    #[test]
    fn turning_on_a_device_with_a_saved_voltage_asks_and_turning_it_off_does_not() {
        // Saved earlier and switched off since: the profile still lists the
        // voltage, which the card reports as what it would be set to.
        let mut off = card_at("gpu.card", "RX 550", TuningState::Unmanaged, Some(1000), 1050);
        off.enabled = false;
        let devices = [off];
        // Saved earlier, off since: the device holds the default.
        let saved = [setting("gpu.card", false, &[("core-p7-voltage", 1000)])];
        let on = saving("gpu.card", true, draft(&[("core-p7-voltage", 1000)]));
        let asked = question(&on, &devices, &saved);
        assert_eq!(
            asked,
            Some("RX 550"),
            "(question): expected one naming RX 550 for {on:?} | received: {asked:?}"
        );

        let turn_off = saving("gpu.card", false, draft(&[("core-p7-voltage", 1000)]));
        assert_eq!(question(&turn_off, &devices, &saved), None);

        // The switch itself: it sends what is saved.
        let flip_on = TuningAction::Switch { device: "gpu.card".into(), enabled: true };
        let asked = question(&flip_on, &devices, &saved);
        assert_eq!(
            asked,
            Some("RX 550"),
            "(question): expected one naming RX 550 for {flip_on:?} | received: {asked:?}"
        );
        let flip_off = TuningAction::Switch { device: "gpu.card".into(), enabled: false };
        assert_eq!(question(&flip_off, &devices, &saved), None);
    }

    #[test]
    fn the_first_risky_device_is_named_and_a_device_that_is_not_there_is_never_risky() {
        let first = card_at("gpu.a", "RX 550", TuningState::Different, Some(1000), 1050);
        let second = card_at("gpu.b", "RX 580", TuningState::Different, Some(900), 1050);
        let gone = TuningDevice::missing(&saved_voltage("gpu.gone", 1000));
        let devices = [gone, first, second];
        let saved = [
            saved_voltage("gpu.b", 900),
            saved_voltage("gpu.gone", 1000),
            saved_voltage("gpu.a", 1000),
        ];
        let risky = tuning_risky_device(&devices, &saved).map(|device| device.name.as_str());
        assert_eq!(risky, Some("RX 550"), "(risky device): expected the first in the list");

        let only_gone = [TuningDevice::missing(&saved_voltage("gpu.gone", 1000))];
        assert_eq!(
            tuning_risky_device(&only_gone, &saved),
            None,
            "(only a device that is gone): expected none risky"
        );
        assert_eq!(tuning_risky_device(&devices, &[]), None, "no setting, nothing set");
    }

    #[test]
    fn an_entry_becomes_a_draft_only_when_it_changes_something() {
        let mut control = tuning_control("power-limit", TuningKind::PowerLimit, None);
        control.wanted = Some(-20);
        let after = |draft: Option<&BTreeMap<String, i32>>, entered| {
            tuning_draft_after(&control, draft, entered)
        };
        assert_eq!(after(None, Some(-20.0)), None, "the box echoing the saved value");
        assert_eq!(after(None, None), None, "an emptied box");
        assert_eq!(after(None, Some(f64::NAN)), None, "(NaN entered): expected no draft");
        assert_eq!(after(None, Some(-30.4)), Some(Some(-30)), "(-30.4 entered): expected -30");
        assert_eq!(after(None, Some(500.0)), Some(Some(75)), "clamped to the range");
        assert_eq!(after(None, Some(1e30)), Some(Some(75)), "too large for an i32 still clamps");
        let entered = draft(&[("power-limit", -30)]);
        assert_eq!(after(Some(&entered), Some(-30.0)), None, "the box echoing the draft");
        assert_eq!(after(Some(&entered), Some(-20.0)), Some(None), "back at what is saved");
    }

    #[test]
    fn every_tuning_kind_has_a_name_and_limits_have_a_sentence() {
        let kinds = [
            TuningKind::PowerLimit,
            TuningKind::TemperatureLimit,
            TuningKind::FanTargetTemperature,
            TuningKind::FanMaxSpeed,
            TuningKind::FanMinSpeed,
            TuningKind::QuietClockFloor,
            TuningKind::CoreClock,
            TuningKind::CoreVoltage,
            TuningKind::MemoryClock,
            TuningKind::MemoryVoltage,
        ];
        let names: Vec<&str> =
            kinds.into_iter().map(|k| tuning_control_name(k, Language::English)).collect();
        assert_eq!(
            names,
            [
                "Power limit",
                "Temperature limit",
                "Fan target temperature",
                "Highest fan speed",
                "Lowest fan speed",
                "Lowest clock when quiet",
                "Clock",
                "Voltage",
                "Memory clock",
                "Memory voltage",
            ],
            "(control names): expected one name for each kind"
        );
        for kind in kinds {
            let detail = tuning_control_detail(kind, Language::English);
            assert_eq!(
                detail.is_empty(),
                tuning_kind_is_risky(kind),
                "({kind:?}): expected a sentence for the safe kinds and none for the risky ones | received: {detail:?}"
            );
        }
    }

    fn ready() -> DriverState {
        DriverState::Ready { version: "2.2.0".into() }
    }

    fn read_only(reason: FanReadOnly) -> FanAvailability {
        FanAvailability::ReadOnly { reason }
    }

    #[test]
    fn a_build_without_fan_control_says_so_before_anything_else() {
        // Even with the driver missing: installing PawnIO would not help.
        let status = status_with_fans(DriverState::Missing, FanAvailability::NotInBuild);
        let gate = fan_gate(&status, Language::English);
        assert_eq!(
            gate,
            Some(FanGate {
                tone: Tone::Neutral,
                text: "This build of SysPilot can't control fans. Fan control is left out of releases until it has been checked on real hardware, so the BIOS stays in charge of every fan."
                    .into(),
                needs_driver: false,
            }),
            "(build without fan control, driver missing): expected the build named first | received: {gate:?}"
        );
    }

    #[test]
    fn a_missing_or_broken_driver_outranks_the_boards_own_reason() {
        let reason = read_only(FanReadOnly::NeedsDriver);
        let missing =
            fan_gate(&status_with_fans(DriverState::Missing, reason.clone()), Language::English);
        assert_eq!(
            missing,
            Some(FanGate {
                tone: Tone::Caution,
                text: "Fan control is off. PawnIO isn't installed. SysPilot reads fan speeds and sets their duty through it."
                    .into(),
                needs_driver: true,
            }),
            "(driver missing): expected the driver sentence | received: {missing:?}"
        );
        let old = DriverState::TooOld { version: "1.0".into(), required: "2.0".into() };
        let old = fan_gate(&status_with_fans(old, reason.clone()), Language::English);
        assert_eq!(
            old,
            Some(FanGate {
                tone: Tone::Caution,
                text: "Fan control is off. PawnIO 1.0 is too old. Version 2.0 or later is needed."
                    .into(),
                needs_driver: true,
            }),
            "(driver too old): expected the version sentence | received: {old:?}"
        );
        let failed = DriverState::Failed { error: "access denied".into() };
        let failed = fan_gate(&status_with_fans(failed, reason), Language::English);
        assert_eq!(
            failed,
            Some(FanGate {
                tone: Tone::Bad,
                text: "Fan control is off. PawnIO is installed but can't be used. Access denied."
                    .into(),
                needs_driver: true,
            }),
            "(driver failed): expected the error as a sentence | received: {failed:?}"
        );
    }

    #[test]
    fn a_read_only_board_gives_the_services_reason_as_a_sentence() {
        let status = status_with_fans(ready(), read_only(FanReadOnly::NotValidated));
        let gate = fan_gate(&status, Language::English);
        assert_eq!(
            gate,
            Some(FanGate {
                tone: Tone::Neutral,
                text: "Fan control is off for this board. The board's entry hasn't been validated."
                    .into(),
                needs_driver: false,
            }),
            "(read-only board): expected the reason as a sentence | received: {gate:?}"
        );
        let french = fan_gate(&status, Language::French).map(|gate| gate.text);
        assert_eq!(
            french.as_deref(),
            Some(
                "Le contrôle des ventilateurs est désactivé pour cette carte mère. L'entrée de la carte mère n'a pas encore été validée."
            ),
            "(read-only board, French): expected both sentences translated | received: {french:?}"
        );
    }

    #[test]
    fn a_feature_row_gives_its_reason_and_the_detail_only_at_the_advanced_level() {
        let feature = |problem: Option<FeatureProblem>| Feature {
            key: "memory-sensors".into(),
            title: "Memory module temperatures".into(),
            available: problem.is_none(),
            detail: "i801: 0 with a temperature sensor".into(),
            problem,
        };
        let none = feature(Some(FeatureProblem::NoModuleSensor));
        assert_eq!(
            feature_text(&none, &ready(), false, Language::PortugueseBrazil),
            "Indisponível. Nenhum módulo de memória com sensor de temperatura foi encontrado.",
            "(simple level): expected the reason without the technical detail"
        );
        assert_eq!(
            feature_text(&none, &ready(), true, Language::English),
            "Not available. No memory module with a temperature sensor was found. I801: 0 with a temperature sensor.",
            "(advanced level): expected the detail after the reason"
        );
        let found = feature(None);
        assert_eq!(feature_text(&found, &ready(), false, Language::Spanish), "Disponible.");
        // The driver's own sentence says why; its detail would repeat it.
        let needs =
            Feature { detail: "Needs PawnIO".into(), ..feature(Some(FeatureProblem::NeedsDriver)) };
        assert_eq!(
            feature_text(&needs, &DriverState::Missing, true, Language::French),
            "Non disponible. PawnIO n'est pas installé."
        );
        // Settings said "This version leaves it out. Not part of this version."
        let left_out = Feature {
            detail: "Not part of this version".into(),
            ..feature(Some(FeatureProblem::NotInBuild))
        };
        assert_eq!(
            feature_text(&left_out, &ready(), true, Language::English),
            "Not available. This version leaves it out."
        );
        assert_eq!(feature_title(&found, Language::French), "Température des barrettes de mémoire");
        let unknown = Feature { key: "gpu-sensors".into(), title: "Graphics".into(), ..found };
        assert_eq!(
            feature_title(&unknown, Language::French),
            "Graphics",
            "(unknown key): expected the service's name"
        );
    }

    #[test]
    fn every_feature_problem_is_worded_in_each_language() {
        let problems = [
            FeatureProblem::NeedsDriver,
            FeatureProblem::NotInBuild,
            FeatureProblem::ProcessorUnsupported,
            FeatureProblem::NoSensorChip,
            FeatureProblem::MachineUnsupported,
            FeatureProblem::NoModuleSensor,
            FeatureProblem::Unreadable,
            FeatureProblem::FansReadOnly(FanReadOnly::NotValidated),
        ];
        let english = Language::English;
        for language in Language::ALL {
            for problem in &problems {
                let text = feature_problem_text(problem, &DriverState::Missing, language);
                assert!(
                    text.ends_with('.'),
                    "({language:?} {problem:?}): expected a sentence | received: {text:?}"
                );
                if language != english {
                    let source = feature_problem_text(problem, &DriverState::Missing, english);
                    assert_ne!(text, source, "({language:?} {problem:?}): expected a translation");
                }
            }
        }
    }

    #[test]
    fn every_read_only_reason_is_worded_in_each_language() {
        let reasons = [
            FanReadOnly::NeedsDriver,
            FanReadOnly::NoBoardName,
            FanReadOnly::ChipWithoutControl { chip: "IT8688E".into() },
            FanReadOnly::NoChip,
            FanReadOnly::NotInCatalog,
            FanReadOnly::NotValidated,
            FanReadOnly::ChipMismatch { catalog: "NCT6779D".into(), detected: "NCT6776F".into() },
            FanReadOnly::CatalogUnread { detail: "(boards.toml): line 3".into() },
        ];
        for language in Language::ALL {
            for reason in &reasons {
                let text = fan_read_only_text(reason, language);
                assert!(
                    text.ends_with('.'),
                    "({language:?} {reason:?}): expected a sentence | received: {text:?}"
                );
                if language != Language::English {
                    let english = reason.to_string();
                    assert!(
                        !text.to_lowercase().contains(&english.to_lowercase()),
                        "({language:?} {reason:?}): expected no English | received: {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_controllable_board_with_a_ready_driver_has_nothing_to_explain() {
        assert_eq!(
            fan_gate(&status_with_fans(ready(), FanAvailability::Controllable), Language::English),
            None
        );
    }

    #[test]
    fn the_subtitle_names_the_board_when_it_is_known() {
        let plain = fan_page_subtitle("", Language::English);
        assert_eq!(
            plain, "Each fan's speed, the curve that drives it and whether SysPilot follows it.",
            "(no board): expected the plain subtitle | received: {plain:?}"
        );
        assert_eq!(fan_page_subtitle("  ", Language::English), plain, "blank is unknown");
        assert_eq!(
            fan_page_subtitle("Fake board", Language::English),
            format!("Fake board. {plain}")
        );
    }

    #[test]
    fn an_empty_channel_list_points_to_the_sensors_page() {
        let fans = |availability, board: &str| FanStatus {
            availability,
            board: board.into(),
            channels: Vec::new(),
        };
        let unknown = fan_channels_missing_text(
            &fans(read_only(FanReadOnly::NotInCatalog), ""),
            Language::English,
        );
        assert_eq!(
            unknown,
            "This PC's board isn't in the board catalog, so there are no fan channels to show here. Raw fan speeds are on the Sensors page.",
            "(board unknown): expected the catalog named | received: {unknown:?}"
        );
        let known = fan_channels_missing_text(
            &fans(read_only(FanReadOnly::NotInCatalog), " Fake board "),
            Language::English,
        );
        assert_eq!(
            known,
            "The catalog lists no fan channels for Fake board. Raw fan speeds are on the Sensors page.",
            "(board known): expected the board named | received: {known:?}"
        );
        // Without the feature nothing was looked up, so the catalog is not blamed.
        let unbuilt =
            fan_channels_missing_text(&fans(FanAvailability::NotInBuild, ""), Language::English);
        assert_eq!(unbuilt, "Fan speeds are on the Sensors page.");
    }

    fn channel(phase: FanPhase) -> FanChannelStatus {
        FanChannelStatus {
            channel: "board.pwm2".into(),
            label: "Rear fan".into(),
            tach_sensor: Some("board.fan2".into()),
            min_duty_pct: 30,
            curve: vec![CurvePoint(40, 30), CurvePoint(60, 60), CurvePoint(80, 100)],
            sources: vec!["cpu.package.temp".into(), "board.temp1".into()],
            active: true,
            target_duty_pct: Some(42),
            phase,
            problem: None,
        }
    }

    #[test]
    fn every_phase_is_told_in_its_own_words() {
        let state = |phase| fan_state(&channel(phase), Language::English);
        let manual = state(FanPhase::Manual);
        assert_eq!(manual.badge, Badge { text: "Following curve", tone: Tone::Good });
        assert_eq!(manual.text, "Following its curve. SysPilot is asking for 42%.");
        let failsafe = state(FanPhase::FailSafe);
        assert_eq!(failsafe.badge.tone, Tone::Caution);
        assert_eq!(
            failsafe.text,
            "Held at full speed because a temperature that drives its curve can't be read. SysPilot is asking for 42%."
        );
        let release = state(FanPhase::ReleasePending);
        assert_eq!(release.badge.text, "Release pending");
        assert!(release.text.ends_with("SysPilot tries again."), "{}", release.text);
        let blocked = state(FanPhase::Blocked);
        assert_eq!(blocked.badge.text, "Left alone");
        assert!(
            blocked.text.starts_with("This fan was already in manual mode")
                && !blocked.text.contains("Left alone"),
            "(text): expected a sentence that does not repeat the badge | received: {:?}",
            blocked.text
        );
        assert_eq!(state(FanPhase::Bios).text, "Handed back to the BIOS.");
    }

    #[test]
    fn a_channel_the_bios_holds_says_why_it_does() {
        let mut no_curve = channel(FanPhase::Bios);
        no_curve.curve.clear();
        assert_eq!(
            fan_state(&no_curve, Language::English).text,
            "The BIOS controls this fan. The profile has no curve for it."
        );
        let mut not_followed = channel(FanPhase::Bios);
        not_followed.active = false;
        not_followed.target_duty_pct = None;
        assert_eq!(
            fan_state(&not_followed, Language::English).text,
            "The BIOS controls this fan. Its curve is shown but not followed."
        );
        // A target is only mentioned while SysPilot holds the channel.
        let mut manual = channel(FanPhase::Manual);
        manual.target_duty_pct = None;
        assert_eq!(fan_state(&manual, Language::English).text, "Following its curve.");
    }

    /// The sentences of a fan problem are in the app's language; only the
    /// technical words inside are not.
    #[test]
    fn every_fan_problem_is_worded_in_each_language() {
        let problems = [
            FanProblem::StepFailed { step: FanStep::SettingDuty, error: "(bus): x".into() },
            FanProblem::FullSpeed { reason: "(tick gap): x".into(), without_bus: true },
            FanProblem::HeldAtFullSpeed {
                cause: Some((FanStep::RestoringBios, "(bus): x".into())),
                without_bus: false,
            },
            FanProblem::HandedBackWithoutBus,
            FanProblem::Halted,
            FanProblem::ManualWithoutOriginal { duty_pct: 30 },
        ];
        let english = [
            "setting the duty",
            "full speed",
            "held at 100",
            "another program",
            "fan control stopped",
            "manual mode",
            "without waiting",
        ];
        for language in Language::ALL {
            for problem in &problems {
                let mut status = channel(FanPhase::FailSafe);
                status.problem = Some(problem.clone());
                let text = fan_problem_text(&status, language)
                    .unwrap_or_else(|| panic!("({language:?} {problem:?}): expected a text"));
                if language != Language::English {
                    for word in english {
                        assert!(
                            !text.to_lowercase().contains(word),
                            "({language:?} {problem:?}): expected no English {word:?} | received: {text:?}"
                        );
                    }
                }
            }
        }
        let mut held = channel(FanPhase::FailSafe);
        held.problem = Some(problems[1].clone());
        assert_eq!(
            fan_problem_text(&held, Language::PortugueseBrazil).as_deref(),
            Some(
                "A ventoinha está na velocidade máxima porque algo deu errado. (tick gap): x. Outro programa está ocupando o barramento de hardware, então o SysPilot não esperou por ele."
            )
        );
    }

    /// The Fans page writes a percentage as the Power page does: "42%",
    /// and "42 %" with a no-break space in French.
    #[test]
    fn fan_percentages_follow_the_languages_typography() {
        for language in Language::ALL {
            let expected = syspilot_text::format::percent(language, 42);
            let mut manual = channel(FanPhase::Manual);
            manual.target_duty_pct = Some(42);
            let text = fan_state(&manual, language).text;
            assert!(
                text.contains(&expected),
                "({language:?} fan state): expected {expected:?} | received: {text:?}"
            );
        }
    }

    /// A failure to start or open something reads in the app's language,
    /// not in the English `ShellExecute` results used to be shown in.
    #[test]
    fn every_launch_failure_is_worded_in_each_language() {
        use crate::launch::{LaunchError, ShellFailure};
        let failures = [
            LaunchError::Shell(ShellFailure::OutOfMemory),
            LaunchError::Shell(ShellFailure::FileInUse),
            LaunchError::Shell(ShellFailure::NoProgram),
            LaunchError::Shell(ShellFailure::ProgramNotSetUp),
            LaunchError::Shell(ShellFailure::NoAnswer),
            LaunchError::Shell(ShellFailure::LibraryMissing),
            LaunchError::Shell(ShellFailure::Unknown),
            LaunchError::ServiceMissing,
            LaunchError::FolderMissing(r"C:\ProgramData\SysPilot\logs".into()),
        ];
        for language in Language::ALL {
            for failure in &failures {
                let text = launch_error_text(failure, language);
                assert!(!text.is_empty(), "({language:?} {failure:?}): expected a sentence");
                if language != Language::English {
                    assert_ne!(
                        text,
                        launch_error_text(failure, Language::English),
                        "({language:?} {failure:?}): expected it translated"
                    );
                }
            }
        }
        assert_eq!(
            launch_error_text(&LaunchError::Shell(ShellFailure::NoProgram), Language::Spanish),
            "No hay ningún programa configurado para abrir este tipo de archivo."
        );
    }

    #[test]
    fn a_problem_is_shown_only_when_there_is_one() {
        let mut with_problem = channel(FanPhase::FailSafe);
        assert_eq!(fan_problem_text(&with_problem, Language::English), None);
        with_problem.problem = Some(FanProblem::Technical("board.temp2 stopped answering".into()));
        assert_eq!(
            fan_problem_text(&with_problem, Language::English).as_deref(),
            Some("Problem: board.temp2 stopped answering.")
        );
        with_problem.problem = Some(FanProblem::Technical("   ".into()));
        assert_eq!(
            fan_problem_text(&with_problem, Language::English),
            None,
            "blank text is no problem"
        );
    }

    #[test]
    fn limits_name_the_sources_and_the_lowest_duty() {
        assert_eq!(
            fan_limits_text(&channel(FanPhase::Manual), Language::English).as_deref(),
            Some("Driven by the hottest of cpu.package.temp, board.temp1. Never below 30%.")
        );
        let mut no_floor = channel(FanPhase::Manual);
        no_floor.min_duty_pct = 0;
        assert_eq!(
            fan_limits_text(&no_floor, Language::English).as_deref(),
            Some("Driven by the hottest of cpu.package.temp, board.temp1.")
        );
        // A fan without a curve gets no line at all, even with a floor.
        let mut bare = channel(FanPhase::Bios);
        bare.sources.clear();
        assert_eq!(
            fan_limits_text(&bare, Language::English),
            None,
            "(limits of a fan without a curve)"
        );
    }

    /// A sensor list and trends standing in for the shared-memory samples.
    fn fake_sensors(readings: &[(&str, SensorKind, Option<f64>)]) -> (SensorList, Trends) {
        let sensors = readings
            .iter()
            .enumerate()
            .map(|(id, (key, kind, _))| SensorInfo {
                id: id as u32,
                device: 0,
                key: (*key).into(),
                label: (*key).into(),
                kind: *kind,
                driver: true,
            })
            .collect();
        let samples: Vec<Sample> = readings
            .iter()
            .enumerate()
            .map(|(id, (_, _, value))| Sample { id: id as u32, value: *value })
            .collect();
        let mut trends = Trends::default();
        trends.push(1, &samples);
        (SensorList { generation: 1, devices: Vec::new(), sensors }, trends)
    }

    #[test]
    fn a_channel_is_joined_to_its_tachometer_duty_and_hottest_source() {
        let (sensors, trends) = fake_sensors(&[
            ("board.fan2", SensorKind::Fan, Some(910.0)),
            ("board.pwm2", SensorKind::Duty, Some(42.0)),
            ("cpu.package.temp", SensorKind::Temperature, Some(55.0)),
            ("board.temp1", SensorKind::Temperature, Some(36.0)),
        ]);
        assert_eq!(
            fan_readings(&channel(FanPhase::Manual), &sensors, &trends),
            FanReadings { speed: Some(910.0), duty: Some(42.0), temperature: Some(55.0) }
        );
    }

    #[test]
    fn a_missing_failed_or_mistyped_sensor_leaves_a_gap_instead_of_a_wrong_number() {
        let (sensors, trends) = fake_sensors(&[
            // Under the tachometer's key, but a voltage: not a speed.
            ("board.fan2", SensorKind::Voltage, Some(12.0)),
            ("board.pwm2", SensorKind::Duty, None),
            ("board.temp1", SensorKind::Temperature, Some(36.0)),
        ]);
        let readings = fan_readings(&channel(FanPhase::Manual), &sensors, &trends);
        assert_eq!(
            readings,
            // The first source is absent and the second still counts.
            FanReadings { speed: None, duty: None, temperature: Some(36.0) },
            "(readings): expected gaps for a mistyped, failed and absent sensor"
        );
        let mut untied = channel(FanPhase::Manual);
        untied.tach_sensor = None;
        untied.sources.clear();
        assert_eq!(fan_readings(&untied, &sensors, &trends), FanReadings::default());
    }

    #[test]
    fn the_chart_spans_the_usual_temperatures_and_widens_for_outliers() {
        assert_eq!(curve_temperature_domain(&[]), (20.0, 100.0));
        assert_eq!(
            curve_temperature_domain(&[CurvePoint(30, 30), CurvePoint(90, 100)]),
            (20.0, 100.0)
        );
        assert_eq!(
            curve_temperature_domain(&[CurvePoint(5, 30), CurvePoint(107, 100)]),
            (0.0, 110.0)
        );
    }

    #[test]
    fn curve_points_land_inside_the_chart_with_duty_growing_upwards() {
        let shape = curve_shape(&channel(FanPhase::Manual), Some(60.0), (200.0, 100.0));
        // 20 to 100 °C over 190 px of plot (5 px inset each side).
        let expected_x =
            [5.0 + 20.0 / 80.0 * 190.0, 5.0 + 40.0 / 80.0 * 190.0, 5.0 + 60.0 / 80.0 * 190.0];
        for (index, (x, _)) in shape.points.iter().enumerate() {
            assert!(
                (x - expected_x[index]).abs() < 1e-9,
                "(point {index} x): expected {} | received: {x}",
                expected_x[index]
            );
        }
        let heights: Vec<f64> = shape.points.iter().map(|(_, y)| *y).collect();
        assert!(heights[0] > heights[1] && heights[1] > heights[2], "{heights:?}");
        assert_eq!(shape.grid, [95.0, 50.0, 5.0], "0, 50 and 100 % duty");
        assert_eq!(shape.marker, Some(5.0 + 40.0 / 80.0 * 190.0));
        assert_eq!(shape.domain, (20.0, 100.0));
    }

    #[test]
    fn the_temperature_marker_stays_on_the_chart_and_is_absent_without_a_reading() {
        let mut flat = channel(FanPhase::Manual);
        flat.curve.clear();
        let hot = curve_shape(&flat, Some(300.0), (200.0, 100.0));
        assert_eq!(hot.marker, Some(195.0), "clamped to the right edge");
        let cold = curve_shape(&flat, Some(-5.0), (200.0, 100.0));
        assert_eq!(cold.marker, Some(5.0), "clamped to the left edge");
        assert_eq!(curve_shape(&flat, None, (200.0, 100.0)).marker, None);
        assert!(hot.points.is_empty(), "no curve, no points");
    }

    #[test]
    fn a_curve_is_described_in_words_for_screen_readers() {
        assert_eq!(
            curve_description(&[CurvePoint(40, 30), CurvePoint(80, 100)], Language::English),
            "Fan curve, temperature to duty. 40 °C: 30 %; 80 °C: 100 %."
        );
        assert_eq!(curve_description(&[], Language::English), "No curve.");
    }
}
