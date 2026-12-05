//! What the Time and language page shows and which change each control
//! makes, without a window.
//!
//! Lists are built from the [`RegionChoices`] the app reads once, and a
//! pick is turned into a [`RegionChange`] only when it differs from what the
//! status says: a list that is filled in again raises the same event as a
//! click, and its echo must not send anything.

use std::rc::Rc;

use syspilot_proto::region::{
    ClockStatus, JobFailure, Language, MAX_KEYBOARDS, MAX_LANGUAGES, RegionChange, RegionChoices,
    RegionConfig, RegionProblem, RegionStatus, TimePart, UserPart, UserRegionStatus, input_tip,
    same_language_tag,
};
use syspilot_text::{Language as UiLanguage, Text};

use crate::model;

pub use syspilot_proto::region::HELD_BACK_TEXT;

/// Key under which "Keep these settings" waits for the service.
pub const KEEP_SWITCH: &str = "region.keep";
/// Key under which "Sync the clock after applying" waits for the service.
pub const SYNC_SWITCH: &str = "region.sync-clock";
/// Key under which the automatic time zone switch waits for the service.
pub const AUTO_TIME_ZONE_SWITCH: &str = "region.auto-time-zone";
/// Key under which the automatic time switch waits for the service.
pub const AUTO_TIME_SWITCH: &str = "region.auto-time";
/// Key under which an edit of the languages or keyboards waits for the
/// service. An edit is the whole new list, built from the list as last
/// reported, so the next one is built only after a load has shown this one.
/// The colon keeps the key apart from the catalog's `region.*` entry IDs.
pub const LANGUAGES_EDIT: &str = "region:languages";
/// The first item of the default keyboard list: no override.
pub const FIRST_KEYBOARD: &str = "The first keyboard of the first language";
/// The banner while the service writes the user's language settings.
pub const APPLYING_LANGUAGES: &str = "Applying your language settings…";
/// What the page says in place of the language lists while Windows' lists are
/// read.
pub const LANGUAGES_LOADING: &str = "Loading the languages Windows has…";
/// The clock line while the time is synced.
const CLOCK_SYNCING: &str = "Syncing the clock with the internet…";

/// The text of a list's items, shared between draws: the list takes the
/// handles, not a copy of every name.
pub type Names = Rc<[Rc<str>]>;

fn shared_names(names: Vec<String>) -> Names {
    names.into_iter().map(Rc::from).collect()
}

/// The [`RegionChoices`] the app read, with the lists the page shows built
/// once. The page draws on every resize tick, and the lists hold hundreds of
/// names, so it hands out these instead of building them again.
#[derive(Debug, Clone)]
pub struct LoadedChoices {
    choices: RegionChoices,
    /// See [`time_zone_names`].
    pub time_zone_list: Names,
    /// See [`display_language_names`].
    pub display_language_list: Names,
    /// See [`all_language_names`].
    pub language_list: Names,
    /// See [`location_names`].
    pub location_list: Names,
    /// See [`keyboard_names`].
    pub keyboard_list: Names,
}

impl From<RegionChoices> for LoadedChoices {
    fn from(choices: RegionChoices) -> Self {
        Self {
            time_zone_list: shared_names(time_zone_names(&choices)),
            display_language_list: shared_names(display_language_names(&choices)),
            language_list: shared_names(all_language_names(&choices)),
            location_list: shared_names(location_names(&choices)),
            keyboard_list: shared_names(keyboard_names(&choices)),
            choices,
        }
    }
}

impl std::ops::Deref for LoadedChoices {
    type Target = RegionChoices;

    fn deref(&self) -> &RegionChoices {
        &self.choices
    }
}

/// Localized [`FIRST_KEYBOARD`].
pub fn first_keyboard_label(language: UiLanguage) -> &'static str {
    language.pick(Text {
        en: FIRST_KEYBOARD,
        pt_br: "O primeiro teclado do primeiro idioma",
        es: "El primer teclado del primer idioma",
        fr: "Le premier clavier de la première langue",
    })
}

/// Localized [`APPLYING_LANGUAGES`].
pub fn applying_languages(language: UiLanguage) -> &'static str {
    language.pick(Text {
        en: APPLYING_LANGUAGES,
        pt_br: "Aplicando suas configurações de idioma…",
        es: "Aplicando tu configuración de idioma…",
        fr: "Application de vos paramètres de langue…",
    })
}

/// Localized [`LANGUAGES_LOADING`].
pub fn languages_loading(language: UiLanguage) -> &'static str {
    language.pick(Text {
        en: LANGUAGES_LOADING,
        pt_br: "Carregando os idiomas do Windows…",
        es: "Cargando los idiomas de Windows…",
        fr: "Chargement des langues de Windows…",
    })
}

/// Localized [`HELD_BACK_TEXT`].
pub fn held_back_text(language: UiLanguage) -> &'static str {
    language.pick(Text {
        en: HELD_BACK_TEXT,
        pt_br: "Algo continuou alterando as configurações de hora e idioma, então o SysPilot parou de restaurá-las até o PC reiniciar ou sair da suspensão, ou até você aplicá-las novamente.",
        es: "Algo siguió cambiando la configuración de hora e idioma, así que SysPilot dejó de restaurarla hasta que el PC se reinicie o se reanude, o hasta que vuelvas a aplicarla.",
        fr: "Quelque chose modifiait sans cesse les paramètres d'heure et de langue, SysPilot a donc cessé de les rétablir jusqu'au redémarrage ou à la sortie de veille du PC, ou jusqu'à ce que vous les appliquiez à nouveau.",
    })
}

/// Why the languages can't be shown or changed for an account with no
/// session here, as when the app was opened as another administrator.
pub fn no_session_text(language: UiLanguage) -> &'static str {
    language.pick(Text {
        en: "Languages, keyboards and the regional format can only be changed for an account that's signed in to this PC. If you opened SysPilot as another administrator, sign in with the account whose settings you want to change.",
        pt_br: "Idiomas, teclados e o formato regional só podem ser alterados para uma conta conectada a este PC. Se você abriu o SysPilot como outro administrador, entre com a conta cujas configurações deseja alterar.",
        es: "Los idiomas, los teclados y el formato regional solo se pueden cambiar para una cuenta que haya iniciado sesión en este PC. Si abriste SysPilot como otro administrador, inicia sesión con la cuenta cuya configuración quieres cambiar.",
        fr: "Les langues, les claviers et le format régional ne peuvent être modifiés que pour un compte connecté à ce PC. Si vous avez ouvert SysPilot en tant qu'autre administrateur, connectez-vous avec le compte dont vous voulez modifier les paramètres.",
    })
}

/// The catalog entry that lets Windows correct a clock however far off it
/// is, which a sync refused as too large calls for.
const CORRECT_ANY_OFFSET: &str = "region.correct-any-offset";

/// Why the clock couldn't be synced, as sentences in `language`.
pub fn clock_problem_text(failure: &JobFailure, language: UiLanguage) -> String {
    let lead = language.pick(Text {
        en: "The clock couldn't be synced.",
        pt_br: "Não foi possível sincronizar o relógio.",
        es: "No se pudo sincronizar el reloj.",
        fr: "L'horloge n'a pas pu être synchronisée.",
    });
    format!("{lead} {}", job_failure_text(failure, language))
}

/// What went wrong with the time and language settings, as sentences in
/// `language`, or `None` when nothing did.
pub fn problems_text(problems: &[RegionProblem], language: UiLanguage) -> Option<String> {
    let sentences: Vec<String> =
        problems.iter().map(|problem| problem_text(problem, language)).collect();
    (!sentences.is_empty()).then(|| sentences.join(" "))
}

fn problem_text(problem: &RegionProblem, language: UiLanguage) -> String {
    match problem {
        RegionProblem::TimeUnread { part, error } => {
            let part = time_part_name(*part, language);
            let lead = match language {
                UiLanguage::English => format!("SysPilot couldn't read {part}."),
                UiLanguage::PortugueseBrazil => format!("O SysPilot não conseguiu ler {part}."),
                UiLanguage::Spanish => format!("SysPilot no pudo leer {part}."),
                UiLanguage::French => format!("SysPilot n'a pas pu lire {part}."),
            };
            format!("{lead} {}", model::system_error_text(error, language))
        }
        RegionProblem::TimeNotPutBack { part, error } => {
            let part = time_part_name(*part, language);
            let lead = match language {
                UiLanguage::English => format!("SysPilot couldn't put back {part}."),
                UiLanguage::PortugueseBrazil => {
                    format!("O SysPilot não conseguiu restaurar {part}.")
                }
                UiLanguage::Spanish => format!("SysPilot no pudo restaurar {part}."),
                UiLanguage::French => format!("SysPilot n'a pas pu rétablir {part}."),
            };
            format!("{lead} {}", model::system_error_text(error, language))
        }
        RegionProblem::UserUnread(error) => {
            let lead = language.pick(Text {
                en: "SysPilot couldn't read your language settings.",
                pt_br: "O SysPilot não conseguiu ler suas configurações de idioma.",
                es: "SysPilot no pudo leer tu configuración de idioma.",
                fr: "SysPilot n'a pas pu lire vos paramètres de langue.",
            });
            format!("{lead} {}", model::system_error_text(error, language))
        }
        RegionProblem::NoSession => no_session_text(language).to_owned(),
        RegionProblem::UserNotSet { parts, failure } => {
            let names: Vec<&str> =
                parts.iter().map(|part| user_part_name(*part, language)).collect();
            let parts = syspilot_text::format::list(language, &names);
            let lead = match language {
                UiLanguage::English => format!("Windows didn't set {parts}."),
                UiLanguage::PortugueseBrazil => format!("O Windows não definiu {parts}."),
                UiLanguage::Spanish => format!("Windows no estableció {parts}."),
                UiLanguage::French => format!("Windows n'a pas défini {parts}."),
            };
            format!("{lead} {}", job_failure_text(failure, language))
        }
    }
}

/// A time setting's name in the middle of a sentence.
pub(crate) fn time_part_name(part: TimePart, language: UiLanguage) -> &'static str {
    match part {
        TimePart::TimeZone => language.pick(Text {
            en: "the time zone",
            pt_br: "o fuso horário",
            es: "la zona horaria",
            fr: "le fuseau horaire",
        }),
        TimePart::AutoTimeZone => language.pick(Text {
            en: "the automatic time zone setting",
            pt_br: "a definição automática do fuso horário",
            es: "la configuración automática de la zona horaria",
            fr: "la définition automatique du fuseau horaire",
        }),
        TimePart::AutoTime => language.pick(Text {
            en: "the automatic time setting",
            pt_br: "a definição automática do horário",
            es: "la configuración automática de la hora",
            fr: "la définition automatique de l'heure",
        }),
    }
}

/// A language setting's name in the middle of a sentence.
pub(crate) fn user_part_name(part: UserPart, language: UiLanguage) -> &'static str {
    match part {
        UserPart::Languages => language.pick(Text {
            en: "the languages and keyboards",
            pt_br: "os idiomas e teclados",
            es: "los idiomas y teclados",
            fr: "les langues et claviers",
        }),
        UserPart::DefaultKeyboard => language.pick(Text {
            en: "the default keyboard",
            pt_br: "o teclado padrão",
            es: "el teclado predeterminado",
            fr: "le clavier par défaut",
        }),
        UserPart::DisplayLanguage => language.pick(Text {
            en: "the Windows display language",
            pt_br: "o idioma de exibição do Windows",
            es: "el idioma para mostrar de Windows",
            fr: "la langue d'affichage de Windows",
        }),
        UserPart::Format => language.pick(Text {
            en: "the regional format",
            pt_br: "o formato regional",
            es: "el formato regional",
            fr: "le format régional",
        }),
        UserPart::Location => language.pick(Text {
            en: "the country or region",
            pt_br: "o país ou região",
            es: "el país o región",
            fr: "le pays ou la région",
        }),
    }
}

/// Why a job didn't do what it was started for, as sentences in `language`.
fn job_failure_text(failure: &JobFailure, language: UiLanguage) -> String {
    match failure {
        JobFailure::Refused { step, .. } => {
            let step = user_part_name(*step, language);
            match language {
                UiLanguage::English => format!("Windows refused to change {step}."),
                UiLanguage::PortugueseBrazil => format!("O Windows não permitiu alterar {step}."),
                UiLanguage::Spanish => format!("Windows no permitió cambiar {step}."),
                UiLanguage::French => format!("Windows n'a pas permis de modifier {step}."),
            }
        }
        JobFailure::ExitCode { program, code } => {
            // w32tm's codes are HRESULTs, which Microsoft writes in hexadecimal.
            let code = if program == "w32tm" {
                format!("0x{:08X}", *code as u32)
            } else {
                code.to_string()
            };
            match language {
                UiLanguage::English => format!("{program} ended with code {code}."),
                UiLanguage::PortugueseBrazil => {
                    format!("O {program} terminou com o código {code}.")
                }
                UiLanguage::Spanish => format!("{program} terminó con el código {code}."),
                UiLanguage::French => format!("{program} s'est terminé avec le code {code}."),
            }
        }
        JobFailure::NotSignedIn => language
            .pick(Text {
                en: "The account isn't signed in.",
                pt_br: "A conta não está conectada.",
                es: "La cuenta no ha iniciado sesión.",
                fr: "Le compte n'est pas connecté.",
            })
            .to_owned(),
        JobFailure::TimedOut { seconds } => {
            let after = syspilot_text::format::duration(language, *seconds);
            match language {
                UiLanguage::English => {
                    format!("The attempt was still running after {after} and was stopped.")
                }
                UiLanguage::PortugueseBrazil => {
                    format!("A tentativa ainda estava em execução após {after} e foi interrompida.")
                }
                UiLanguage::Spanish => {
                    format!("El intento seguía en curso después de {after} y se detuvo.")
                }
                UiLanguage::French => {
                    format!("La tentative était toujours en cours après {after} et a été arrêtée.")
                }
            }
        }
        JobFailure::NotStarted(error) => {
            let lead = language.pick(Text {
                en: "The attempt couldn't be started.",
                pt_br: "Não foi possível iniciar a tentativa.",
                es: "No se pudo iniciar el intento.",
                fr: "La tentative n'a pas pu être démarrée.",
            });
            format!("{lead} {}", model::system_error_text(error, language))
        }
        JobFailure::NoW32tm => language
            .pick(Text {
                en: "Windows can't find w32tm.",
                pt_br: "O Windows não encontra o w32tm.",
                es: "Windows no encuentra w32tm.",
                fr: "Windows ne trouve pas w32tm.",
            })
            .to_owned(),
        JobFailure::TimeServiceDidNotStart(error) => {
            let lead = language.pick(Text {
                en: "The Windows Time service didn't start.",
                pt_br: "O serviço Horário do Windows não foi iniciado.",
                es: "El servicio Hora de Windows no se inició.",
                fr: "Le service Temps Windows n'a pas démarré.",
            });
            format!("{lead} {}", model::system_error_text(error, language))
        }
        JobFailure::TimeServiceStopped => language
            .pick(Text {
                en: "The Windows Time service isn't running.",
                pt_br: "O serviço Horário do Windows não está em execução.",
                es: "El servicio Hora de Windows no se está ejecutando.",
                fr: "Le service Temps Windows n'est pas en cours d'exécution.",
            })
            .to_owned(),
        JobFailure::NoTimeServer => language
            .pick(Text {
                en: "No time server answered in time.",
                pt_br: "Nenhum servidor de horário respondeu a tempo.",
                es: "Ningún servidor de hora respondió a tiempo.",
                fr: "Aucun serveur de temps n'a répondu à temps.",
            })
            .to_owned(),
        JobFailure::ClockTooFar => {
            let title = syspilot_text::catalog::tweak(language, CORRECT_ANY_OFFSET)
                .map_or("Correct the clock however far off it is", |text| text.title.as_str());
            match language {
                UiLanguage::English => format!(
                    "The clock is further off than Windows corrects on its own. Turn on \"{title}\" at the Advanced level, restart the PC, then sync again."
                ),
                UiLanguage::PortugueseBrazil => format!(
                    "O relógio está mais adiantado ou atrasado do que o Windows consegue corrigir sozinho. Ative \"{title}\" no nível Avançado, reinicie o PC e sincronize novamente."
                ),
                UiLanguage::Spanish => format!(
                    "El reloj está más desajustado de lo que Windows corrige por sí solo. Activa \"{title}\" en el nivel Avanzado, reinicia el PC y vuelve a sincronizar."
                ),
                UiLanguage::French => format!(
                    "L'horloge est plus décalée que ce que Windows corrige seul. Activez «\u{a0}{title}\u{a0}» au niveau Avancé, redémarrez le PC, puis synchronisez à nouveau."
                ),
            }
        }
    }
}

/// The line under "Keep these settings", or for someone who can't read the
/// profile, who can choose.
pub fn keep_detail(config: Option<&RegionConfig>, language: UiLanguage) -> &'static str {
    match config {
        None => language.pick(Text {
            en: "Administrators can have SysPilot keep these settings.",
            pt_br: "Administradores podem fazer o SysPilot manter estas configurações.",
            es: "Los administradores pueden hacer que SysPilot mantenga esta configuración.",
            fr: "Les administrateurs peuvent demander à SysPilot de conserver ces paramètres.",
        }),
        Some(config) if config.enforce => language.pick(Text {
            en: "SysPilot puts these back when Windows starts, the PC wakes up, you sign in, or something else changes them.",
            pt_br: "O SysPilot restaura estas configurações quando o Windows inicia, o PC sai da suspensão, você entra na conta ou algo mais as altera.",
            es: "SysPilot la restaura cuando se inicia Windows, el PC se reactiva, inicias sesión o algo más la cambia.",
            fr: "SysPilot les rétablit au démarrage de Windows, à la sortie de veille du PC, à votre connexion ou quand autre chose les modifie.",
        }),
        Some(_) => language.pick(Text {
            en: "Changes made here apply now. Check this to have SysPilot put them back when something else changes them, such as another operating system or a BIOS reset.",
            pt_br: "Alterações feitas aqui entram em vigor agora. Marque esta opção para que o SysPilot as restaure se algo mais as alterar, como outro sistema operacional ou uma redefinição da BIOS.",
            es: "Los cambios que hagas aquí se aplican ahora. Marca esta casilla para que SysPilot los restaure cuando algo más los cambie, como otro sistema operativo o un restablecimiento de la BIOS.",
            fr: "Les modifications faites ici s'appliquent tout de suite. Cochez cette case pour que SysPilot les rétablisse quand autre chose les modifie, comme un autre système d'exploitation ou une réinitialisation du BIOS.",
        }),
    }
}

/// The names of the time zones, in the order of the choices (west to east).
pub fn time_zone_names(choices: &RegionChoices) -> Vec<String> {
    choices.time_zones.iter().map(|zone| zone.name.clone()).collect()
}

/// Where the zone in effect is in [`time_zone_names`].
pub fn time_zone_index(choices: &RegionChoices, region: &RegionStatus) -> Option<usize> {
    let current = region.time_zone.as_deref()?;
    choices.time_zones.iter().position(|zone| zone.id == current)
}

/// The change a pick in the time zone list makes, unless it only echoes
/// the zone in effect.
pub fn pick_time_zone(
    choices: &RegionChoices,
    region: &RegionStatus,
    index: Option<usize>,
) -> Option<RegionChange> {
    let zone = choices.time_zones.get(index?)?;
    (region.time_zone.as_deref() != Some(zone.id.as_str()))
        .then(|| RegionChange::TimeZone(zone.id.clone()))
}

/// The name of the language with `tag`, or the tag when Windows doesn't
/// know it.
pub fn language_name(choices: Option<&RegionChoices>, tag: &str) -> String {
    choices
        .and_then(|choices| choices.language(tag))
        .map_or_else(|| tag.to_owned(), |l| l.name.clone())
}

/// The names of the display languages installed, in the order of the
/// choices.
pub fn display_language_names(choices: &RegionChoices) -> Vec<String> {
    choices.display_languages.iter().map(|tag| language_name(Some(choices), tag)).collect()
}

/// Where the display language in effect is in [`display_language_names`].
/// None set by the user means the one Windows was installed with, which
/// isn't known here.
pub fn display_language_index(choices: &RegionChoices, user: &UserRegionStatus) -> Option<usize> {
    let current = user.display_language.as_deref()?;
    choices.display_languages.iter().position(|tag| tag.eq_ignore_ascii_case(current))
}

/// The change a pick in the display language list makes, unless it echoes.
pub fn pick_display_language(
    choices: &RegionChoices,
    user: &UserRegionStatus,
    index: Option<usize>,
) -> Option<RegionChange> {
    let tag = choices.display_languages.get(index?)?;
    let same = user.display_language.as_deref().is_some_and(|now| now.eq_ignore_ascii_case(tag));
    (!same).then(|| RegionChange::DisplayLanguage(tag.clone()))
}

/// The names of every language Windows knows, for the format list and the
/// list a language is added from.
pub fn all_language_names(choices: &RegionChoices) -> Vec<String> {
    choices.languages.iter().map(|language| language.name.clone()).collect()
}

/// Where the regional format in effect is in [`all_language_names`].
pub fn format_index(choices: &RegionChoices, user: &UserRegionStatus) -> Option<usize> {
    let current = user.format.as_deref()?;
    choices.languages.iter().position(|language| language.tag.eq_ignore_ascii_case(current))
}

/// The change a pick in the regional format list makes, unless it echoes.
pub fn pick_format(
    choices: &RegionChoices,
    user: &UserRegionStatus,
    index: Option<usize>,
) -> Option<RegionChange> {
    let language = choices.languages.get(index?)?;
    let same = user.format.as_deref().is_some_and(|now| now.eq_ignore_ascii_case(&language.tag));
    (!same).then(|| RegionChange::Format(language.tag.clone()))
}

/// The names of the countries and regions, in the order of the choices.
pub fn location_names(choices: &RegionChoices) -> Vec<String> {
    choices.locations.iter().map(|location| location.name.clone()).collect()
}

/// Where the country or region in effect is in [`location_names`].
pub fn location_index(choices: &RegionChoices, user: &UserRegionStatus) -> Option<usize> {
    let current = user.location?;
    choices.locations.iter().position(|location| location.id == current)
}

/// The change a pick in the country or region list makes, unless it echoes.
pub fn pick_location(
    choices: &RegionChoices,
    user: &UserRegionStatus,
    index: Option<usize>,
) -> Option<RegionChange> {
    let location = choices.locations.get(index?)?;
    (user.location != Some(location.id)).then_some(RegionChange::Location(location.id))
}

/// The names of the keyboard layouts, for the list a keyboard is added from.
pub fn keyboard_names(choices: &RegionChoices) -> Vec<String> {
    choices.keyboards.iter().map(|keyboard| keyboard.name.clone()).collect()
}

/// What can be done to the user's languages on the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanguageEdit {
    /// Add the language at this index of [`all_language_names`].
    Add(usize),
    /// Remove the language with this tag.
    Remove(String),
    /// Move the language with this tag one place up.
    MoveUp(String),
    /// Add the layout at this index of [`keyboard_names`] to the language
    /// with this tag.
    AddKeyboard(String, usize),
    /// Remove this keyboard (tip) from the language with this tag.
    RemoveKeyboard(String, String),
    /// Make the keyboard at this index of [`default_keyboard_items`] the
    /// default.
    Default(usize),
}

/// The keyboard a language gets when it is added: the layout of its own
/// name if Windows has one, otherwise US.
pub fn first_keyboard(choices: &RegionChoices, language_id: u16) -> String {
    let own = format!("{:08X}", u32::from(language_id));
    let layout = choices
        .keyboards
        .iter()
        .find(|keyboard| keyboard.id.eq_ignore_ascii_case(&own))
        .map_or("00000409", |keyboard| keyboard.id.as_str());
    input_tip(language_id, layout)
}

/// The language ID of a tip: its part before the colon.
fn tip_language(tip: &str) -> Option<u16> {
    u16::from_str_radix(tip.split_once(':')?.0, 16).ok()
}

/// Every keyboard of `languages`, in order, each with the first language that
/// lists it. A tip listed under two languages is one keyboard, compared
/// without regard to case.
fn distinct_keyboards(languages: &[Language]) -> Vec<(&Language, &str)> {
    let mut seen: Vec<(&Language, &str)> = Vec::new();
    for language in languages {
        for tip in &language.keyboards {
            if !seen.iter().any(|(_, own)| own.eq_ignore_ascii_case(tip)) {
                seen.push((language, tip));
            }
        }
    }
    seen
}

/// Every keyboard of `languages`, in order, with no repeats.
fn all_keyboards(languages: &[Language]) -> Vec<String> {
    distinct_keyboards(languages).into_iter().map(|(_, tip)| tip.to_owned()).collect()
}

/// The default keyboard list: [`first_keyboard_label`], then every keyboard of
/// the user's languages, named with its language.
pub fn default_keyboard_items(
    choices: &RegionChoices,
    user: &UserRegionStatus,
    language: UiLanguage,
) -> Vec<String> {
    let keyboards = distinct_keyboards(&user.languages).into_iter().map(|(language, tip)| {
        format!("{}, {}", choices.keyboard_name(tip), language_name(Some(choices), &language.tag))
    });
    std::iter::once(first_keyboard_label(language).to_owned()).chain(keyboards).collect()
}

/// Where the default keyboard is in [`default_keyboard_items`].
pub fn default_keyboard_index(user: &UserRegionStatus) -> usize {
    let tips = all_keyboards(&user.languages);
    user.default_keyboard
        .as_deref()
        .and_then(|tip| tips.iter().position(|own| own.eq_ignore_ascii_case(tip)))
        .map_or(0, |index| index + 1)
}

/// The change `edit` makes to the user's languages, `Ok(None)` when it
/// changes nothing, or why it can't be done.
pub fn edit_languages(
    choices: &RegionChoices,
    user: &UserRegionStatus,
    edit: LanguageEdit,
    ui_language: UiLanguage,
) -> Result<Option<RegionChange>, String> {
    let mut languages = user.languages.clone();
    let mut default_keyboard = user.default_keyboard.clone();
    let position = |languages: &[Language], tag: &str| {
        languages.iter().position(|language| same_language_tag(&language.tag, tag))
    };
    match edit {
        LanguageEdit::Add(index) => {
            let Some(choice) = choices.languages.get(index) else { return Ok(None) };
            if position(&languages, &choice.tag).is_some() {
                return Err(match ui_language {
                    UiLanguage::English => format!("{} is already in your languages.", choice.name),
                    UiLanguage::PortugueseBrazil => {
                        format!("{} já está na sua lista de idiomas.", choice.name)
                    }
                    UiLanguage::Spanish => format!("{} ya está en tus idiomas.", choice.name),
                    UiLanguage::French => format!("{} figure déjà dans vos langues.", choice.name),
                });
            }
            if languages.len() >= MAX_LANGUAGES {
                return Err(match ui_language {
                    UiLanguage::English => {
                        format!("Windows takes up to {MAX_LANGUAGES} languages.")
                    }
                    UiLanguage::PortugueseBrazil => {
                        format!("O Windows aceita até {MAX_LANGUAGES} idiomas.")
                    }
                    UiLanguage::Spanish => format!("Windows admite hasta {MAX_LANGUAGES} idiomas."),
                    UiLanguage::French => {
                        format!("Windows accepte jusqu'à {MAX_LANGUAGES} langues.")
                    }
                });
            }
            let keyboard = first_keyboard(choices, choice.id);
            languages.push(Language { tag: choice.tag.clone(), keyboards: vec![keyboard] });
        }
        LanguageEdit::Remove(tag) => {
            let Some(at) = position(&languages, &tag) else { return Ok(None) };
            if languages.len() == 1 {
                return Err(ui_language
                    .pick(Text {
                        en: "Windows needs at least one language.",
                        pt_br: "O Windows precisa de pelo menos um idioma.",
                        es: "Windows necesita al menos un idioma.",
                        fr: "Windows a besoin d'au moins une langue.",
                    })
                    .to_owned());
            }
            languages.remove(at);
        }
        LanguageEdit::MoveUp(tag) => {
            let Some(at) = position(&languages, &tag).filter(|at| *at > 0) else { return Ok(None) };
            languages.swap(at - 1, at);
        }
        LanguageEdit::AddKeyboard(tag, index) => {
            let Some(at) = position(&languages, &tag) else { return Ok(None) };
            let Some(layout) = choices.keyboards.get(index) else { return Ok(None) };
            let id = languages[at]
                .keyboards
                .first()
                .and_then(|tip| tip_language(tip))
                .or_else(|| choices.language(&tag).map(|language| language.id))
                .unwrap_or(0x0409);
            let tip = input_tip(id, &layout.id);
            let keyboards = &mut languages[at].keyboards;
            if keyboards.iter().any(|own| own.eq_ignore_ascii_case(&tip)) {
                return Err(match ui_language {
                    UiLanguage::English => {
                        format!("{} is already a keyboard of this language.", layout.name)
                    }
                    UiLanguage::PortugueseBrazil => {
                        format!("{} já é um teclado deste idioma.", layout.name)
                    }
                    UiLanguage::Spanish => {
                        format!("{} ya es un teclado de este idioma.", layout.name)
                    }
                    UiLanguage::French => {
                        format!("{} est déjà un clavier de cette langue.", layout.name)
                    }
                });
            }
            if keyboards.len() >= MAX_KEYBOARDS {
                return Err(match ui_language {
                    UiLanguage::English => {
                        format!("Windows takes up to {MAX_KEYBOARDS} keyboards a language.")
                    }
                    UiLanguage::PortugueseBrazil => {
                        format!("O Windows aceita até {MAX_KEYBOARDS} teclados por idioma.")
                    }
                    UiLanguage::Spanish => {
                        format!("Windows admite hasta {MAX_KEYBOARDS} teclados por idioma.")
                    }
                    UiLanguage::French => {
                        format!("Windows accepte jusqu'à {MAX_KEYBOARDS} claviers par langue.")
                    }
                });
            }
            keyboards.push(tip);
        }
        LanguageEdit::RemoveKeyboard(tag, tip) => {
            let Some(at) = position(&languages, &tag) else { return Ok(None) };
            let keyboards = &mut languages[at].keyboards;
            let Some(index) = keyboards.iter().position(|own| own.eq_ignore_ascii_case(&tip))
            else {
                return Ok(None);
            };
            if keyboards.len() == 1 {
                return Err(ui_language
                    .pick(Text {
                        en: "A language needs at least one keyboard. Remove the language instead.",
                        pt_br: "Um idioma precisa de pelo menos um teclado. Remova o idioma em vez disso.",
                        es: "Un idioma necesita al menos un teclado. En lugar de eso, quita el idioma.",
                        fr: "Une langue a besoin d'au moins un clavier. Supprimez plutôt la langue.",
                    })
                    .to_owned());
            }
            keyboards.remove(index);
        }
        LanguageEdit::Default(index) => {
            let picked = index
                .checked_sub(1)
                .and_then(|index| all_keyboards(&languages).get(index).cloned());
            if index > 0 && picked.is_none() {
                return Ok(None);
            }
            let same = match (&picked, &default_keyboard) {
                (Some(picked), Some(saved)) => picked.eq_ignore_ascii_case(saved),
                (picked, saved) => picked == saved,
            };
            if same {
                return Ok(None);
            }
            default_keyboard = picked;
        }
    }
    if let Some(tip) = &default_keyboard
        && !all_keyboards(&languages).iter().any(|own| own.eq_ignore_ascii_case(tip))
    {
        default_keyboard = None;
    }
    if languages == user.languages && default_keyboard == user.default_keyboard {
        return Ok(None);
    }
    Ok(Some(RegionChange::Languages { languages, default_keyboard }))
}

/// What the clock line says: syncing, when it last synced, or nothing yet.
pub fn clock_text(clock: &ClockStatus, now_unix: u64, language: UiLanguage) -> String {
    if clock.syncing {
        return language
            .pick(Text {
                en: CLOCK_SYNCING,
                pt_br: "Sincronizando o relógio com a internet…",
                es: "Sincronizando el reloj con internet…",
                fr: "Synchronisation de l'horloge avec Internet…",
            })
            .to_owned();
    }
    match clock.synced_unix {
        Some(synced) => {
            let ago = now_unix.saturating_sub(synced);
            match language {
                UiLanguage::English if ago < 60 => "Synced with the internet just now.".to_owned(),
                UiLanguage::English => {
                    format!(
                        "Synced with the internet {} ago.",
                        syspilot_text::format::duration(language, ago)
                    )
                }
                UiLanguage::PortugueseBrazil if ago < 60 => {
                    "Sincronizado com a internet agora mesmo.".to_owned()
                }
                UiLanguage::PortugueseBrazil => {
                    format!(
                        "Sincronizado com a internet há {}.",
                        syspilot_text::format::duration(language, ago)
                    )
                }
                UiLanguage::Spanish if ago < 60 => {
                    "Sincronizado con internet ahora mismo.".to_owned()
                }
                UiLanguage::Spanish => format!(
                    "Sincronizado con internet hace {}.",
                    syspilot_text::format::duration(language, ago)
                ),
                UiLanguage::French if ago < 60 => {
                    "Synchronisé avec Internet à l'instant.".to_owned()
                }
                UiLanguage::French => format!(
                    "Synchronisé avec Internet il y a {}.",
                    syspilot_text::format::duration(language, ago)
                ),
            }
        }
        None => language
            .pick(Text {
                en: "SysPilot hasn't synced the clock since the service started.",
                pt_br: "O SysPilot não sincronizou o relógio desde que o serviço iniciou.",
                es: "SysPilot no ha sincronizado el reloj desde que se inició el servicio.",
                fr: "SysPilot n'a pas synchronisé l'horloge depuis le démarrage du service.",
            })
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_held_back_note_says_when_keeping_starts_again_in_every_language() {
        // What lifts the hold: a restart, a wake, or "Apply again".
        let cases = [
            (UiLanguage::English, ["restarts", "wakes up", "apply them again"]),
            (UiLanguage::PortugueseBrazil, ["reiniciar", "suspensão", "aplicá-las novamente"]),
            (UiLanguage::Spanish, ["reinicie", "reanude", "vuelvas a aplicarla"]),
            (UiLanguage::French, ["redémarrage", "sortie de veille", "appliquiez à nouveau"]),
        ];
        for (language, words) in cases {
            let text = held_back_text(language);
            for word in words {
                assert!(
                    text.contains(word),
                    "({language:?}): expected the condition {word:?} | received: {text:?}"
                );
            }
        }
    }
    use syspilot_proto::message::{SystemError, SystemErrorKind};
    use syspilot_proto::region::{LanguageChoice, LocationChoice, NamedChoice};

    const US_INTERNATIONAL: &str = "0416:00020409";

    /// Every kind of problem, so that a test sees each sentence.
    fn every_problem() -> Vec<RegionProblem> {
        let denied = SystemError {
            context: r"write HKLM\SYSTEM\CurrentControlSet\Control\TimeZoneInformation".into(),
            kind: SystemErrorKind::AccessDenied,
            code: 5,
        };
        vec![
            RegionProblem::TimeUnread { part: TimePart::AutoTime, error: denied.clone() },
            RegionProblem::TimeNotPutBack { part: TimePart::TimeZone, error: denied.clone() },
            RegionProblem::UserUnread(denied.clone()),
            RegionProblem::NoSession,
            RegionProblem::UserNotSet {
                parts: vec![UserPart::Languages, UserPart::Format, UserPart::Location],
                failure: JobFailure::TimedOut { seconds: 120 },
            },
            RegionProblem::UserNotSet {
                parts: vec![UserPart::Format],
                failure: JobFailure::NotStarted(denied),
            },
        ]
    }

    #[test]
    fn region_problems_are_worded_in_each_language_without_english_or_paths() {
        assert_eq!(problems_text(&[], UiLanguage::French), None, "(no problems): expected none");
        // Words the English sentences use and no other language's do.
        let english = ["couldn't", "didn't", "Windows refused", "the time", "signed in"];
        for language in UiLanguage::ALL {
            let text = problems_text(&every_problem(), language).unwrap_or_default();
            assert!(
                !text.contains("HKLM"),
                "({language:?} region problems): expected no registry path | received: {text}"
            );
            if language != UiLanguage::English {
                for word in english {
                    assert!(
                        !text.contains(word),
                        "({language:?} region problems): expected no English {word:?} | received: {text}"
                    );
                }
            }
        }
        assert_eq!(
            problems_text(&every_problem()[4..5], UiLanguage::PortugueseBrazil).as_deref(),
            Some(
                "O Windows não definiu os idiomas e teclados, o formato regional e o país ou região. A tentativa ainda estava em execução após 2 min e foi interrompida."
            ),
            "(job that timed out): expected the parts as a list, then the reason"
        );
    }

    #[test]
    fn a_clock_too_far_off_names_the_setting_by_its_translated_title() {
        for language in UiLanguage::ALL {
            let text = clock_problem_text(&JobFailure::ClockTooFar, language);
            let title = syspilot_text::catalog::tweak(language, CORRECT_ANY_OFFSET)
                .map_or("Correct the clock however far off it is", |text| text.title.as_str());
            assert!(
                text.contains(title),
                "({language:?} clock too far off): expected the title {title:?} | received: {text}"
            );
        }
        assert_eq!(
            clock_problem_text(
                &JobFailure::ExitCode { program: "w32tm".into(), code: 0x8000_4005 },
                UiLanguage::Spanish
            ),
            "No se pudo sincronizar el reloj. w32tm terminó con el código 0x80004005.",
            "(w32tm's own code): expected it in hexadecimal"
        );
    }
    const ABNT: &str = "0416:00000416";

    fn choices() -> RegionChoices {
        let named = |id: &str, name: &str| NamedChoice { id: id.into(), name: name.into() };
        let language = |tag: &str, name: &str, id: u16| LanguageChoice {
            tag: tag.into(),
            name: name.into(),
            id,
        };
        RegionChoices {
            time_zones: vec![
                named("E. South America Standard Time", "(UTC-03:00) Brasilia"),
                named("UTC", "(UTC) Coordinated Universal Time"),
            ],
            languages: vec![
                language("en-US", "English (United States)", 0x0409),
                language("pt-BR", "Portuguese (Brazil)", 0x0416),
                language("lo-LA", "Lao (Laos)", 0x0454),
            ],
            display_languages: vec!["en-US".into(), "pt-BR".into()],
            keyboards: vec![
                named("00000409", "US"),
                named("00000416", "Portuguese (Brazil ABNT)"),
                named("00020409", "United States-International"),
            ],
            locations: vec![
                LocationChoice { id: 32, name: "Brazil".into() },
                LocationChoice { id: 244, name: "United States".into() },
            ],
        }
    }

    fn user() -> UserRegionStatus {
        UserRegionStatus {
            languages: vec![
                Language { tag: "pt-BR".into(), keyboards: vec![US_INTERNATIONAL.into()] },
                Language { tag: "en-US".into(), keyboards: vec!["0409:00000409".into()] },
            ],
            default_keyboard: None,
            display_language: Some("en-US".into()),
            format: Some("pt-BR".into()),
            location: Some(32),
            applying: false,
        }
    }

    fn languages_of(change: Option<RegionChange>) -> (Vec<Language>, Option<String>) {
        match change {
            Some(RegionChange::Languages { languages, default_keyboard }) => {
                (languages, default_keyboard)
            }
            other => panic!("(edit): expected a language change | received: {other:?}"),
        }
    }

    #[test]
    fn keeping_says_what_it_does_whoever_reads_it() {
        let kept = RegionConfig { enforce: true, ..RegionConfig::default() };
        let cases = [
            (
                keep_detail(None, UiLanguage::English),
                "Administrators can have SysPilot keep these settings.",
                "reader who can't see the profile",
            ),
            (
                keep_detail(Some(&kept), UiLanguage::English),
                "SysPilot puts these back when Windows starts, the PC wakes up, you sign in, or something else changes them.",
                "keeping on",
            ),
            (
                keep_detail(Some(&RegionConfig::default()), UiLanguage::English),
                "Changes made here apply now. Check this to have SysPilot put them back when something else changes them, such as another operating system or a BIOS reset.",
                "keeping off",
            ),
        ];
        for (received, expected, case) in cases {
            assert_eq!(
                received, expected,
                "({case}): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_pick_that_echoes_what_is_in_effect_sends_nothing() {
        let choices = choices();
        let region = RegionStatus { time_zone: Some("UTC".into()), ..RegionStatus::default() };
        assert_eq!(
            time_zone_index(&choices, &region),
            Some(1),
            "(time zone in effect): expected its place in the list"
        );
        assert_eq!(
            pick_time_zone(&choices, &region, Some(1)),
            None,
            "(time zone pick of the one in effect): expected no change"
        );
        assert_eq!(
            pick_time_zone(&choices, &region, Some(0)),
            Some(RegionChange::TimeZone("E. South America Standard Time".into())),
            "(time zone pick of another): expected a change to it"
        );
        assert_eq!(
            pick_time_zone(&choices, &region, None),
            None,
            "(time zone pick of nothing): expected no change"
        );
        let user = user();
        assert_eq!(
            pick_format(&choices, &user, format_index(&choices, &user)),
            None,
            "(format pick of the one in effect): expected no change"
        );
        assert_eq!(
            pick_location(&choices, &user, location_index(&choices, &user)),
            None,
            "(location pick of the one in effect): expected no change"
        );
        assert_eq!(
            pick_display_language(&choices, &user, display_language_index(&choices, &user)),
            None,
            "(display language pick of the one in effect): expected no change"
        );
        assert_eq!(
            pick_location(&choices, &user, Some(1)),
            Some(RegionChange::Location(244)),
            "(location pick of another): expected a change to its geographical ID"
        );
        assert_eq!(
            pick_display_language(&choices, &user, Some(1)),
            Some(RegionChange::DisplayLanguage("pt-BR".into())),
            "(display language pick of another): expected a change to its tag"
        );
        assert_eq!(
            pick_format(&choices, &user, Some(0)),
            Some(RegionChange::Format("en-US".into())),
            "(format pick of another): expected a change to its tag"
        );
    }

    #[test]
    fn lists_show_names_and_unknown_tags_as_they_are() {
        let choices = choices();
        assert_eq!(
            display_language_names(&choices),
            ["English (United States)", "Portuguese (Brazil)"],
            "(display languages): expected their names"
        );
        assert_eq!(
            language_name(Some(&choices), "xx-YY"),
            "xx-YY",
            "(unknown tag): expected the tag itself"
        );
        assert_eq!(
            language_name(None, "pt-BR"),
            "pt-BR",
            "(no choices loaded): expected the tag itself"
        );
        assert_eq!(
            time_zone_names(&choices)[0],
            "(UTC-03:00) Brasilia",
            "(first time zone): expected its name"
        );
        assert_eq!(
            location_names(&choices),
            ["Brazil", "United States"],
            "(locations): expected their names"
        );
        assert_eq!(
            keyboard_names(&choices),
            ["US", "Portuguese (Brazil ABNT)", "United States-International"],
            "(keyboards): expected one name for each layout"
        );
        assert_eq!(
            all_language_names(&choices),
            ["English (United States)", "Portuguese (Brazil)", "Lao (Laos)"],
            "(languages): expected one name for each language"
        );
    }

    #[test]
    fn a_language_windows_keeps_with_a_script_is_found_and_not_added_twice() {
        let mut choices = choices();
        choices.languages.push(LanguageChoice {
            tag: "zh-CN".into(),
            name: "Chinese (Simplified, China)".into(),
            id: 0x0804,
        });
        let mut user = user();
        user.languages.push(Language { tag: "zh-Hans-CN".into(), keyboards: vec![] });
        assert_eq!(
            language_name(Some(&choices), "zh-Hans-CN"),
            "Chinese (Simplified, China)",
            "(zh-Hans-CN): expected the name of zh-CN"
        );
        let twice =
            edit_languages(&choices, &user, LanguageEdit::Add(3), UiLanguage::English).unwrap_err();
        assert_eq!(
            twice, "Chinese (Simplified, China) is already in your languages.",
            "(zh-CN added to zh-Hans-CN): expected it refused"
        );
    }

    #[test]
    fn an_added_language_gets_its_own_layout_or_us() {
        let choices = choices();
        assert_eq!(
            first_keyboard(&choices, 0x0416),
            ABNT,
            "(Portuguese keyboard): expected the layout of its own name"
        );
        assert_eq!(
            first_keyboard(&choices, 0x0454),
            "0454:00000409",
            "(Lao keyboard): expected the US layout, as Windows has none of its own"
        );
        let (languages, _) = languages_of(
            edit_languages(&choices, &user(), LanguageEdit::Add(2), UiLanguage::English).unwrap(),
        );
        assert_eq!(
            languages.last().map(|l| (l.tag.as_str(), l.keyboards.clone())),
            Some(("lo-LA", vec!["0454:00000409".into()])),
            "(added language): expected it last, with the US layout"
        );
        let twice = edit_languages(&choices, &user(), LanguageEdit::Add(1), UiLanguage::English)
            .unwrap_err();
        assert_eq!(
            twice, "Portuguese (Brazil) is already in your languages.",
            "(language added twice): expected it refused"
        );
    }

    #[test]
    fn a_keyboard_added_to_a_language_takes_its_id_and_is_not_added_twice() {
        let choices = choices();
        let edit = LanguageEdit::AddKeyboard("pt-BR".into(), 1);
        let (languages, _) =
            languages_of(edit_languages(&choices, &user(), edit, UiLanguage::English).unwrap());
        assert_eq!(
            languages[0].keyboards,
            [US_INTERNATIONAL, ABNT],
            "(added keyboard): expected it after the language's own"
        );
        let again = LanguageEdit::AddKeyboard("pt-BR".into(), 2);
        let error = edit_languages(&choices, &user(), again, UiLanguage::English).unwrap_err();
        assert_eq!(
            error, "United States-International is already a keyboard of this language.",
            "(keyboard added twice): expected it refused"
        );
    }

    #[test]
    fn the_last_language_and_a_languages_last_keyboard_stay() {
        let choices = choices();
        let mut alone = user();
        alone.languages.truncate(1);
        let error = edit_languages(
            &choices,
            &alone,
            LanguageEdit::Remove("pt-BR".into()),
            UiLanguage::English,
        )
        .unwrap_err();
        assert_eq!(
            error, "Windows needs at least one language.",
            "(last language removed): expected it refused"
        );
        let edit = LanguageEdit::RemoveKeyboard("pt-BR".into(), US_INTERNATIONAL.into());
        let error = edit_languages(&choices, &alone, edit, UiLanguage::English).unwrap_err();
        assert_eq!(
            error, "A language needs at least one keyboard. Remove the language instead.",
            "(last keyboard removed): expected it refused | received: {error}"
        );
    }

    #[test]
    fn moving_up_swaps_with_the_one_above_and_the_first_stays() {
        let choices = choices();
        let (languages, _) = languages_of(
            edit_languages(
                &choices,
                &user(),
                LanguageEdit::MoveUp("en-US".into()),
                UiLanguage::English,
            )
            .unwrap(),
        );
        let tags: Vec<&str> = languages.iter().map(|l| l.tag.as_str()).collect();
        assert_eq!(
            tags,
            ["en-US", "pt-BR"],
            "(move up): expected en-US swapped with the one above"
        );
        assert_eq!(
            edit_languages(
                &choices,
                &user(),
                LanguageEdit::MoveUp("pt-BR".into()),
                UiLanguage::English,
            ),
            Ok(None),
            "(move up of the first): expected no change"
        );
    }

    #[test]
    fn the_default_keyboard_is_picked_from_the_users_keyboards_and_falls_back_when_removed() {
        let choices = choices();
        let user = user();
        let items = default_keyboard_items(&choices, &user, UiLanguage::English);
        assert_eq!(
            items,
            [
                FIRST_KEYBOARD,
                "United States-International, Portuguese (Brazil)",
                "US, English (United States)"
            ],
            "(default keyboard items): expected the first-keyboard line, then each keyboard"
        );
        assert_eq!(
            default_keyboard_index(&user),
            0,
            "(no default keyboard): expected the first-keyboard line"
        );
        assert_eq!(
            edit_languages(&choices, &user, LanguageEdit::Default(0), UiLanguage::English),
            Ok(None),
            "(default keyboard echoed): expected no change"
        );
        let (_, default) = languages_of(
            edit_languages(&choices, &user, LanguageEdit::Default(2), UiLanguage::English).unwrap(),
        );
        assert_eq!(
            default.as_deref(),
            Some("0409:00000409"),
            "(default keyboard picked): expected the tip of the third item"
        );

        let with_default =
            UserRegionStatus { default_keyboard: Some("0409:00000409".into()), ..user };
        assert_eq!(
            default_keyboard_index(&with_default),
            2,
            "(default keyboard set): expected its place in the list"
        );
        let removed = LanguageEdit::Remove("en-US".into());
        let (_, default) = languages_of(
            edit_languages(&choices, &with_default, removed, UiLanguage::English).unwrap(),
        );
        assert_eq!(default, None, "(default's language removed): expected the first keyboard");
    }

    #[test]
    fn picking_the_default_keyboard_in_other_letter_case_sends_nothing() {
        // The list has the tip in upper case and the saved default is the
        // same tip in lower case: a redraw re-selects it, and that is no
        // change.
        let choices = choices();
        let user = UserRegionStatus {
            languages: vec![Language {
                tag: "pt-BR".into(),
                keyboards: vec!["0416:0000040A".into()],
            }],
            default_keyboard: Some("0416:0000040a".into()),
            ..user()
        };
        let index = default_keyboard_index(&user);
        assert_eq!(index, 1, "(default in other case): expected the first keyboard item");
        let received =
            edit_languages(&choices, &user, LanguageEdit::Default(index), UiLanguage::English);
        assert_eq!(
            received,
            Ok(None),
            "(default re-selected in other case): expected no change | received: {received:?}"
        );
    }

    #[test]
    fn a_keyboard_listed_under_two_languages_is_one_item_named_with_the_first() {
        let choices = choices();
        let mut user = user();
        // The same tip under the second language, in other case.
        let repeated = user.languages[0].keyboards[0].to_lowercase();
        user.languages[1].keyboards.push(repeated);
        let tips = all_keyboards(&user.languages);
        let items = default_keyboard_items(&choices, &user, UiLanguage::English);
        assert_eq!(
            tips,
            [US_INTERNATIONAL, "0409:00000409"],
            "(distinct tips): expected the repeat left out | received: {tips:?}"
        );
        assert_eq!(
            items,
            [
                FIRST_KEYBOARD,
                // Named with the first language that lists it.
                "United States-International, Portuguese (Brazil)",
                "US, English (United States)"
            ],
            "(items): expected the first-keyboard line and one item per distinct tip | received: {items:?}"
        );
        let last = UserRegionStatus {
            default_keyboard: tips.last().map(|tip| tip.to_uppercase()),
            ..user.clone()
        };
        let index = default_keyboard_index(&last);
        assert_eq!(
            index, 2,
            "(default is the last tip, in other case): expected the last item | received: {index}"
        );
    }

    #[test]
    fn the_clock_line_says_when_it_last_synced() {
        let mut clock = ClockStatus::default();
        assert_eq!(
            clock_text(&clock, 100, UiLanguage::English),
            "SysPilot hasn't synced the clock since the service started.",
            "(never synced): expected the line to say SysPilot hasn't synced"
        );
        clock.synced_unix = Some(1_000);
        assert_eq!(
            clock_text(&clock, 1_030, UiLanguage::English),
            "Synced with the internet just now.",
            "(synced 30 s ago): expected just now"
        );
        assert_eq!(
            clock_text(&clock, 1_000 + 3_600, UiLanguage::English),
            "Synced with the internet 1 h ago.",
            "(synced an hour ago): expected the time in hours"
        );
        clock.syncing = true;
        assert_eq!(
            clock_text(&clock, 0, UiLanguage::English),
            "Syncing the clock with the internet…",
            "(sync in progress): expected the line to say it is syncing"
        );
    }

    #[test]
    fn portuguese_brazil_region_strings_are_localized() {
        let pt = UiLanguage::PortugueseBrazil;
        let choices = choices();
        let user = user();
        assert_eq!(
            default_keyboard_items(&choices, &user, pt)[0],
            "O primeiro teclado do primeiro idioma"
        );
        let mut clock = ClockStatus::default();
        assert_eq!(
            clock_text(&clock, 100, pt),
            "O SysPilot não sincronizou o relógio desde que o serviço iniciou."
        );
        clock.synced_unix = Some(1_000);
        assert_eq!(clock_text(&clock, 1_030, pt), "Sincronizado com a internet agora mesmo.");
        assert_eq!(clock_text(&clock, 1_000 + 3_600, pt), "Sincronizado com a internet há 1 h.");
        clock.syncing = true;
        assert_eq!(clock_text(&clock, 0, pt), "Sincronizando o relógio com a internet…");
    }

    fn texts(names: &Names) -> Vec<&str> {
        names.iter().map(|name| &**name).collect()
    }

    #[test]
    fn loaded_choices_hold_each_list_once_and_a_copy_shares_it() {
        let loaded = LoadedChoices::from(choices());
        let again = loaded.clone();
        for (list, shared, expected) in [
            (
                "time zones",
                (&loaded.time_zone_list, &again.time_zone_list),
                time_zone_names(&choices()),
            ),
            (
                "display languages",
                (&loaded.display_language_list, &again.display_language_list),
                display_language_names(&choices()),
            ),
            (
                "languages",
                (&loaded.language_list, &again.language_list),
                all_language_names(&choices()),
            ),
            (
                "locations",
                (&loaded.location_list, &again.location_list),
                location_names(&choices()),
            ),
            (
                "keyboards",
                (&loaded.keyboard_list, &again.keyboard_list),
                keyboard_names(&choices()),
            ),
        ] {
            assert_eq!(
                texts(shared.0),
                expected,
                "({list}): expected the names the *_names function gives | received: {:?}",
                texts(shared.0)
            );
            assert!(
                Rc::ptr_eq(shared.0, shared.1),
                "({list}): expected a copy to share the one list, not build another"
            );
        }
        assert_eq!(
            loaded.keyboard_name("0409:00000409"),
            choices().keyboard_name("0409:00000409"),
            "(choices behind the lists): expected them to read through"
        );
    }

    #[test]
    fn the_progress_lines_use_the_ellipsis_character_like_the_other_pages() {
        for (line, text) in [
            ("applying languages", APPLYING_LANGUAGES),
            ("loading languages", LANGUAGES_LOADING),
            ("syncing the clock", CLOCK_SYNCING),
        ] {
            assert!(
                text.ends_with('…') && !text.contains("..."),
                "({line} line): expected it to end in the ellipsis character … | received: {text}"
            );
        }
    }
}
