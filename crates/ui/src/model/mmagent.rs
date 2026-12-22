//! What the Memory management section of the Performance page shows,
//! derived from the `MMAgent` status the service reports and the `mmagent`
//! part of the profile.

use syspilot_proto::mmagent::{
    MAX_OPERATION_API_FILES, MIN_OPERATION_API_FILES, MmAgentChange, MmAgentConfig, MmAgentFailure,
    MmAgentPart, MmAgentProblem, MmAgentSettings, MmAgentStatus,
};
use syspilot_text::{Language, Text};

use crate::model;

/// Pending-switch key for "Keep these settings".
pub const KEEP_SWITCH: &str = "mmagent:keep";
/// Pending-switch key for `ApplicationLaunchPrefetching`.
pub const ALP_SWITCH: &str = "mmagent:alp";
/// Pending-switch key for `ApplicationPreLaunch`.
pub const APL_SWITCH: &str = "mmagent:apl";
/// Pending-switch key for `MemoryCompression`.
pub const MC_SWITCH: &str = "mmagent:mc";
/// Pending-switch key for `OperationAPI`.
pub const OA_SWITCH: &str = "mmagent:oa";
/// Pending-switch key for `PageCombining`.
pub const PC_SWITCH: &str = "mmagent:pc";
/// Pending-request key for saving `MaxOperationAPIFiles`.
pub const MAX_FILES_REQUEST: &str = "mmagent:max-files";
/// The section's heading on the Performance page, and the title of the
/// lines the service writes about these settings in the history.
pub fn title(language: Language) -> &'static str {
    language.pick(Text {
        en: "Memory management",
        pt_br: "Gerenciamento de memória",
        es: "Administración de memoria",
        fr: "Gestion de la mémoire",
    })
}

/// What the section says while the service reads the settings for the first
/// time.
pub const READING: &str = "Reading the memory management settings…";

/// Localized [`READING`].
pub fn reading(language: Language) -> &'static str {
    language.pick(Text {
        en: READING,
        pt_br: "Lendo as configurações de gerenciamento de memória…",
        es: "Leyendo la configuración de administración de memoria…",
        fr: "Lecture des paramètres de gestion de la mémoire…",
    })
}

/// Detail line under "Keep these settings", or for someone who can't read
/// the profile, who can choose.
pub fn keep_detail(config: Option<&MmAgentConfig>, language: Language) -> &'static str {
    let Some(config) = config else {
        return language.pick(Text {
            en: "Administrators can choose whether SysPilot keeps these settings.",
            pt_br: "Administradores podem escolher se o SysPilot mantém estas configurações.",
            es: "Los administradores pueden elegir si SysPilot mantiene esta configuración.",
            fr: "Les administrateurs peuvent choisir si SysPilot conserve ces paramètres.",
        });
    };
    if config.enforce {
        language.pick(Text {
            en: "SysPilot keeps these settings when Windows starts, when the PC wakes up, and when something else changes them. Unchecking forgets them and leaves Windows as it is.",
            pt_br: "O SysPilot mantém estas configurações quando o Windows inicia, quando o PC acorda e quando algo as altera. Desmarcar esquece os valores e deixa o Windows como está.",
            es: "SysPilot mantiene esta configuración al iniciar Windows, al reactivarse el PC y cuando algo la cambia. Desmarcarla la olvida y deja Windows tal como está.",
            fr: "SysPilot conserve ces paramètres au démarrage de Windows, à la sortie de veille et lorsque quelque chose les modifie. Décocher les oublie et laisse Windows tel quel.",
        })
    } else {
        language.pick(Text {
            en: "Changes apply once. Check this to put them back if Windows or another program changes them.",
            pt_br: "As alterações são aplicadas uma vez. Marque para restaurá-las se o Windows ou outro programa as alterar.",
            es: "Los cambios se aplican una vez. Márcalo para restaurarlos si Windows u otro programa los cambia.",
            fr: "Les modifications sont appliquées une seule fois. Cochez cette case pour les rétablir si Windows ou un autre programme les modifie.",
        })
    }
}

/// Parses and validates `MaxOperationAPIFiles` (`1..=8192`).
pub fn parse_max_files(text: &str, language: Language) -> Result<u32, String> {
    let trimmed = text.trim();
    if let Ok(value) = trimmed.parse::<u32>()
        && (MIN_OPERATION_API_FILES..=MAX_OPERATION_API_FILES).contains(&value)
    {
        return Ok(value);
    }
    Err(language
        .pick(Text {
            en: "Enter a whole number from 1 to 8192.",
            pt_br: "Digite um número inteiro de 1 a 8192.",
            es: "Introduce un número entero de 1 a 8192.",
            fr: "Saisissez un nombre entier entre 1 et 8192.",
        })
        .to_owned())
}

/// Why a `Get-MMAgent` or `Set-MMAgent` run failed, as a sentence in
/// `language`. Windows' own words stand for a PowerShell that didn't start,
/// and the time limit is worded as the other durations of the app are.
pub fn failure_text(failure: &MmAgentFailure, language: Language) -> String {
    match failure {
        MmAgentFailure::TimedOut { seconds } => {
            let after = syspilot_text::format::duration(language, *seconds);
            match language {
                Language::English => {
                    format!("PowerShell was still running after {after} and was stopped.")
                }
                Language::PortugueseBrazil => {
                    format!(
                        "O PowerShell ainda estava em execução após {after} e foi interrompido."
                    )
                }
                Language::Spanish => {
                    format!("PowerShell seguía en ejecución después de {after} y se detuvo.")
                }
                Language::French => {
                    format!("PowerShell était toujours en cours après {after} et a été arrêté.")
                }
            }
        }
        MmAgentFailure::NotStarted(error) => {
            let lead = language.pick(Text {
                en: "PowerShell couldn't be started.",
                pt_br: "Não foi possível iniciar o PowerShell.",
                es: "No se pudo iniciar PowerShell.",
                fr: "PowerShell n'a pas pu être démarré.",
            });
            format!("{lead} {}", model::system_error_text(error, language))
        }
        MmAgentFailure::ExitCode(code) => match language {
            Language::English => format!("PowerShell ended with code {code}."),
            Language::PortugueseBrazil => format!("O PowerShell terminou com o código {code}."),
            Language::Spanish => format!("PowerShell terminó con el código {code}."),
            Language::French => format!("PowerShell s'est terminé avec le code {code}."),
        },
        MmAgentFailure::BadOutput => language
            .pick(Text {
                en: "SysPilot couldn't understand what Get-MMAgent returned.",
                pt_br: "O SysPilot não entendeu o que o Get-MMAgent retornou.",
                es: "SysPilot no entendió lo que devolvió Get-MMAgent.",
                fr: "SysPilot n'a pas compris ce que Get-MMAgent a renvoyé.",
            })
            .to_owned(),
    }
}

/// What went wrong with the memory management settings, as sentences in
/// `language`.
pub fn problem_text(problem: &MmAgentProblem, language: Language) -> String {
    let (lead, failure) = match problem {
        MmAgentProblem::Unsupported(parts) => return unsupported_text(parts, language),
        MmAgentProblem::ReadFailed(failure) => (
            language.pick(Text {
                en: "SysPilot couldn't read the memory management settings.",
                pt_br: "O SysPilot não conseguiu ler as configurações de gerenciamento de memória.",
                es: "SysPilot no pudo leer la configuración de administración de memoria.",
                fr: "SysPilot n'a pas pu lire les paramètres de gestion de la mémoire.",
            }),
            failure,
        ),
        MmAgentProblem::ApplyFailed(failure) => (
            language.pick(Text {
                en: "SysPilot couldn't apply the memory management settings.",
                pt_br: "O SysPilot não conseguiu aplicar as configurações de gerenciamento de memória.",
                es: "SysPilot no pudo aplicar la configuración de administración de memoria.",
                fr: "SysPilot n'a pas pu appliquer les paramètres de gestion de la mémoire.",
            }),
            failure,
        ),
    };
    format!("{lead} {}", failure_text(failure, language))
}

/// The settings Windows wouldn't let SysPilot change, as a sentence in
/// `language`.
fn unsupported_text(parts: &[MmAgentPart], language: Language) -> String {
    let names: Vec<&str> =
        parts.iter().map(|part| syspilot_text::mmagent::part_name(*part, language)).collect();
    let list = syspilot_text::format::list(language, &names);
    match language {
        Language::English => format!("Windows doesn't let SysPilot change the {list} on this PC."),
        Language::PortugueseBrazil => {
            format!("O Windows não permite que o SysPilot altere {list} neste PC.")
        }
        Language::Spanish => format!("Windows no permite que SysPilot cambie {list} en este PC."),
        Language::French => {
            format!("Windows ne permet pas à SysPilot de modifier {list} sur ce PC.")
        }
    }
}

/// Every problem of `problems` as sentences in `language`, or `None` when
/// nothing went wrong.
pub fn problems_text<'a>(
    problems: impl IntoIterator<Item = &'a MmAgentProblem>,
    language: Language,
) -> Option<String> {
    let sentences: Vec<String> =
        problems.into_iter().map(|problem| problem_text(problem, language)).collect();
    (!sentences.is_empty()).then(|| sentences.join(" "))
}

/// One boolean `MMAgent` switch: what the page says of it, and which setting
/// it shows and changes.
pub struct MmAgentSwitch {
    /// Pending-switch key.
    pub key: &'static str,
    /// Title in sentence case.
    pub title: Text<&'static str>,
    /// Plain-language summary.
    pub summary: Text<&'static str>,
    /// Technical detail shown at the Advanced level.
    pub detail: &'static str,
    /// Where the switch stands in the reported settings.
    pub value: fn(&MmAgentSettings) -> bool,
    /// The change that turns it on or off.
    pub change: fn(bool) -> MmAgentChange,
    /// The part the service names when Windows refuses the change.
    pub part: MmAgentPart,
}

/// All five boolean `Get-MMAgent` switches in display order.
pub const SWITCHES: [MmAgentSwitch; 5] = [
    MmAgentSwitch {
        key: ALP_SWITCH,
        title: Text {
            en: "Application launch prefetching",
            pt_br: "Pré-carregamento de inicialização de aplicativos",
            es: "Precarga de inicio de aplicaciones",
            fr: "Préchargement au lancement des applications",
        },
        summary: Text {
            en: "Preloads data and code that apps use at startup so they open faster.",
            pt_br: "Pré-carrega dados e código usados ao abrir aplicativos para que iniciem mais rápido.",
            es: "Precarga datos y código que las aplicaciones usan al abrirse para iniciar más rápido.",
            fr: "Précharge les données et le code utilisés au démarrage des applications pour les ouvrir plus vite.",
        },
        detail: "Get-MMAgent: ApplicationLaunchPrefetching (-ApplicationLaunchPrefetching)",
        value: |settings| settings.application_launch_prefetching,
        change: MmAgentChange::ApplicationLaunchPrefetching,
        part: MmAgentPart::ApplicationLaunchPrefetching,
    },
    MmAgentSwitch {
        key: APL_SWITCH,
        title: Text {
            en: "Application prelaunch",
            pt_br: "Pré-inicialização de aplicativos",
            es: "Preinicio de aplicaciones",
            fr: "Prélancement des applications",
        },
        summary: Text {
            en: "Starts Microsoft Store apps in the background before you open them.",
            pt_br: "Inicia aplicativos da Microsoft Store em segundo plano antes de você abri-los.",
            es: "Inicia aplicaciones de Microsoft Store en segundo plano antes de que las abras.",
            fr: "Lance en arrière-plan les applications du Microsoft Store avant que vous ne les ouvriez.",
        },
        detail: "Get-MMAgent: ApplicationPreLaunch (-ApplicationPreLaunch)",
        value: |settings| settings.application_pre_launch,
        change: MmAgentChange::ApplicationPreLaunch,
        part: MmAgentPart::ApplicationPreLaunch,
    },
    MmAgentSwitch {
        key: MC_SWITCH,
        title: Text {
            en: "Memory compression",
            pt_br: "Compactação de memória",
            es: "Compresión de memoria",
            fr: "Compression de la mémoire",
        },
        summary: Text {
            en: "Compresses unused pages in RAM instead of writing them to the page file.",
            pt_br: "Compacta páginas não usadas na RAM em vez de gravá-las no arquivo de paginação.",
            es: "Comprime páginas sin usar en la RAM en lugar de escribirlas en el archivo de paginación.",
            fr: "Compresse les pages inutilisées en RAM au lieu de les écrire dans le fichier d'échange.",
        },
        detail: "Get-MMAgent: MemoryCompression (-MemoryCompression)",
        value: |settings| settings.memory_compression,
        change: MmAgentChange::MemoryCompression,
        part: MmAgentPart::MemoryCompression,
    },
    MmAgentSwitch {
        key: OA_SWITCH,
        title: Text {
            en: "Operation recorder",
            pt_br: "Gravador de operações",
            es: "Grabador de operaciones",
            fr: "Enregistreur d'opérations",
        },
        summary: Text {
            en: "Lets Windows and apps record file-access patterns to speed up repeated tasks.",
            pt_br: "Permite que o Windows e aplicativos gravem padrões de acesso a arquivos para acelerar tarefas repetidas.",
            es: "Permite que Windows y las aplicaciones registren patrones de acceso a archivos para acelerar tareas repetidas.",
            fr: "Permet à Windows et aux applications d'enregistrer les accès aux fichiers pour accélérer les tâches répétées.",
        },
        detail: "Get-MMAgent: OperationAPI (-OperationAPI)",
        value: |settings| settings.operation_api,
        change: MmAgentChange::OperationApi,
        part: MmAgentPart::OperationApi,
    },
    MmAgentSwitch {
        key: PC_SWITCH,
        title: Text {
            en: "Page combining",
            pt_br: "Combinação de páginas",
            es: "Combinación de páginas",
            fr: "Combinaison de pages",
        },
        summary: Text {
            en: "Merges identical pages across processes to save RAM.",
            pt_br: "Combina páginas idênticas entre processos para economizar RAM.",
            es: "Combina páginas idénticas entre procesos para ahorrar RAM.",
            fr: "Fusionne les pages identiques entre processus pour économiser de la RAM.",
        },
        detail: "Get-MMAgent: PageCombining (-PageCombining)",
        value: |settings| settings.page_combining,
        change: MmAgentChange::PageCombining,
        part: MmAgentPart::PageCombining,
    },
];

/// The switch with this pending-switch key.
pub fn switch(key: &str) -> Option<&'static MmAgentSwitch> {
    SWITCHES.iter().find(|spec| spec.key == key)
}

/// Whether Windows refused to change switch `key` (or, for
/// [`MAX_FILES_REQUEST`], the maximum files) on this PC: the service
/// reports it among its problems and won't try it again until it restarts.
pub fn refused(key: &str, status: &MmAgentStatus) -> bool {
    let part = if key == MAX_FILES_REQUEST {
        MmAgentPart::MaxOperationApiFiles
    } else {
        let Some(spec) = switch(key) else { return false };
        spec.part
    };
    status.problems.iter().any(
        |problem| matches!(problem, MmAgentProblem::Unsupported(parts) if parts.contains(&part)),
    )
}

/// The line under a switch Windows refused to change.
pub fn refused_line(language: Language) -> &'static str {
    language.pick(Text {
        en: "Windows doesn't let SysPilot change this on this PC.",
        pt_br: "O Windows não permite que o SysPilot altere isto neste PC.",
        es: "Windows no permite que SysPilot cambie esto en este PC.",
        fr: "Windows ne permet pas à SysPilot de modifier ceci sur ce PC.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression for #534: a switch Windows refuses could be flipped again
    /// and again, each time failing.
    #[test]
    fn only_the_switches_windows_refused_are_refused() {
        let status = MmAgentStatus {
            problems: vec![MmAgentProblem::Unsupported(vec![MmAgentPart::OperationApi])],
            ..MmAgentStatus::default()
        };
        for key in [ALP_SWITCH, APL_SWITCH, MC_SWITCH, OA_SWITCH, PC_SWITCH] {
            let received = refused(key, &status);
            assert_eq!(
                received,
                key == OA_SWITCH,
                "({key}): expected refused only for the operation recorder | received: {received}"
            );
        }
        let files = MmAgentStatus {
            problems: vec![MmAgentProblem::Unsupported(vec![MmAgentPart::MaxOperationApiFiles])],
            ..MmAgentStatus::default()
        };
        let received = refused(MAX_FILES_REQUEST, &files);
        assert!(received, "(max files refused): expected the box refused | received: {received}");
        let none = refused(OA_SWITCH, &MmAgentStatus::default());
        assert!(!none, "(no problems): expected nothing refused | received: {none}");
        for language in Language::ALL {
            let line = refused_line(language);
            assert!(
                line.ends_with('.') && line.contains("Windows"),
                "({language:?} refused line): expected a sentence naming Windows | received: {line:?}"
            );
        }
    }

    use syspilot_proto::message::{SystemError, SystemErrorKind};

    #[test]
    fn parse_max_files_accepts_1_to_8192_and_rejects_others() {
        for language in Language::ALL {
            for (text, expected) in [("1", 1), (" 8192 ", 8192)] {
                let received = parse_max_files(text, language);
                assert_eq!(
                    received,
                    Ok(expected),
                    "({language:?} {text:?}): expected Ok({expected}) | received: {received:?}"
                );
            }
            for text in ["0", "8193", "abc", "", "-1"] {
                let received = parse_max_files(text, language);
                assert!(
                    received.is_err(),
                    "({language:?} {text:?}): expected the range error | received: {received:?}"
                );
            }
        }
    }

    #[test]
    fn keep_detail_is_worded_in_all_languages_and_matches_the_power_page_for_readers() {
        let on = MmAgentConfig { enforce: true, ..MmAgentConfig::default() };
        let off = MmAgentConfig::default();
        for language in Language::ALL {
            for (case, config) in [("reader", None), ("kept", Some(&on)), ("not kept", Some(&off))]
            {
                let received = keep_detail(config, language);
                assert!(
                    !received.is_empty(),
                    "({language:?} {case}): expected a line | received: {received:?}"
                );
            }
            let received = keep_detail(None, language);
            let power = model::power::keep_detail(None, language);
            assert_eq!(
                received, power,
                "({language:?} reader): expected the Power page's administrators line | received: {received:?}"
            );
        }
    }

    #[test]
    fn the_reading_line_ends_with_an_ellipsis_in_every_language() {
        for language in Language::ALL {
            let received = reading(language);
            assert!(
                received.ends_with('…') && !received.contains("..."),
                "({language:?} reading): expected a line ending in … | received: {received:?}"
            );
        }
        assert_eq!(reading(Language::English), READING);
    }

    /// One problem of each kind, with each failure.
    fn every_problem() -> Vec<MmAgentProblem> {
        let denied = SystemError {
            context: "start powershell.exe".into(),
            kind: SystemErrorKind::AccessDenied,
            code: 5,
        };
        vec![
            MmAgentProblem::ReadFailed(MmAgentFailure::TimedOut { seconds: 120 }),
            MmAgentProblem::ReadFailed(MmAgentFailure::NotStarted(denied)),
            MmAgentProblem::ApplyFailed(MmAgentFailure::ExitCode(1)),
            MmAgentProblem::ApplyFailed(MmAgentFailure::BadOutput),
            MmAgentProblem::Unsupported(vec![
                MmAgentPart::OperationApi,
                MmAgentPart::ApplicationLaunchPrefetching,
            ]),
        ]
    }

    #[test]
    fn unsupported_settings_are_named_with_their_articles() {
        let problem = MmAgentProblem::Unsupported(vec![
            MmAgentPart::OperationApi,
            MmAgentPart::ApplicationLaunchPrefetching,
        ]);
        let english = problem_text(&problem, Language::English);
        assert_eq!(
            english,
            "Windows doesn't let SysPilot change the operation recorder and application launch prefetching on this PC.",
            "(English unsupported): expected both names | received: {english:?}"
        );
        let portuguese = problem_text(&problem, Language::PortugueseBrazil);
        assert!(
            portuguese.contains("o gravador de operações e o pré-carregamento"),
            "(Portuguese unsupported): expected the names with articles | received: {portuguese:?}"
        );
    }

    #[test]
    fn problems_are_worded_in_each_language_without_english_or_the_error_display() {
        for language in Language::ALL {
            for problem in every_problem() {
                let received = problem_text(&problem, language);
                assert!(
                    received.ends_with('.') && !received.contains("access denied"),
                    "({language:?} {problem:?}): expected sentences with no English error text | received: {received:?}"
                );
                if language != Language::English {
                    for word in ["couldn't", "timed out", "was stopped", "ended with"] {
                        assert!(
                            !received.contains(word),
                            "({language:?} {problem:?}): expected no English {word:?} | received: {received:?}"
                        );
                    }
                }
            }
        }
        let timed_out = MmAgentProblem::ReadFailed(MmAgentFailure::TimedOut { seconds: 120 });
        let received = problem_text(&timed_out, Language::French);
        assert_eq!(
            received,
            "SysPilot n'a pas pu lire les paramètres de gestion de la mémoire. PowerShell était toujours en cours après 2\u{a0}min et a été arrêté.",
            "(French time-out): expected the duration as the app words it | received: {received:?}"
        );
        let not_started = &every_problem()[1];
        let received = problem_text(not_started, Language::French);
        assert!(
            received.ends_with("PowerShell n'a pas pu être démarré. Windows a refusé l'accès."),
            "(French, PowerShell refused): expected the refusal in French | received: {received:?}"
        );
    }

    #[test]
    fn problems_join_into_one_line_or_none() {
        let problems = every_problem();
        let joined = problems_text(&problems, Language::English).unwrap_or_default();
        let each: Vec<String> =
            problems.iter().map(|problem| problem_text(problem, Language::English)).collect();
        assert_eq!(
            joined,
            each.join(" "),
            "(four problems): expected each problem's sentences in order | received: {joined:?}"
        );
        let none = problems_text(&[], Language::English);
        assert_eq!(none, None, "(no problems): expected no line | received: {none:?}");
    }

    #[test]
    fn each_switch_reads_its_own_setting() {
        let all_off = MmAgentSettings {
            application_launch_prefetching: false,
            application_pre_launch: false,
            memory_compression: false,
            operation_api: false,
            page_combining: false,
            max_operation_api_files: 512,
        };
        for spec in &SWITCHES {
            let mut settings = all_off.clone();
            match spec.key {
                ALP_SWITCH => settings.application_launch_prefetching = true,
                APL_SWITCH => settings.application_pre_launch = true,
                MC_SWITCH => settings.memory_compression = true,
                OA_SWITCH => settings.operation_api = true,
                PC_SWITCH => settings.page_combining = true,
                other => {
                    panic!("(switch key): expected one of the five switches | received: {other}")
                }
            }
            let on: Vec<&str> = SWITCHES
                .iter()
                .filter(|other| (other.value)(&settings))
                .map(|other| other.key)
                .collect();
            assert_eq!(
                on,
                [spec.key],
                "({} on alone): expected only its switch on | received: {on:?}",
                spec.key
            );
        }
    }

    #[test]
    fn a_switch_is_found_by_its_key_and_keep_is_none() {
        for spec in &SWITCHES {
            let received = switch(spec.key).map(|found| found.key);
            assert_eq!(
                received,
                Some(spec.key),
                "({}): expected its own switch | received: {received:?}",
                spec.key
            );
        }
        assert!(switch(KEEP_SWITCH).is_none(), "(keep key): expected no switch | received: one");
    }
}
