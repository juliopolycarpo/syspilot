//! Localized wording for memory management (`MMAgent`) problems,
//! parts and held-back state.

use syspilot_proto::mmagent::{MmAgentFailure, MmAgentPart, MmAgentProblem};

use crate::{Language, Text};

/// What the Performance page and the history say when SysPilot stopped
/// putting memory management settings back because something kept changing
/// them.
pub fn held_back_text(language: Language) -> &'static str {
    language.pick(Text {
        en: syspilot_proto::mmagent::HELD_BACK_TEXT,
        pt_br: "Algo continuou alterando as configurações de gerenciamento de memória, então o SysPilot parou de restaurá-las até o PC reiniciar ou acordar, ou você aplicá-las novamente.",
        es: "Algo siguió cambiando la configuración de administración de memoria, así que SysPilot dejó de restaurarla hasta que el PC se reinicie o se reactive, o hasta que la apliques de nuevo.",
        fr: "Quelque chose a continué à modifier les paramètres de gestion de la mémoire, donc SysPilot a cessé de les rétablir jusqu'au prochain redémarrage, à la sortie de veille ou à une nouvelle application.",
    })
}

/// Plain-language name of one `MMAgent` setting, for history lines.
pub fn part_name(part: MmAgentPart, language: Language) -> &'static str {
    match part {
        MmAgentPart::ApplicationLaunchPrefetching => language.pick(Text {
            en: "application launch prefetching",
            pt_br: "pré-carregamento de inicialização de aplicativos",
            es: "precarga de inicio de aplicaciones",
            fr: "préchargement au lancement des applications",
        }),
        MmAgentPart::ApplicationPreLaunch => language.pick(Text {
            en: "application prelaunch",
            pt_br: "pré-inicialização de aplicativos",
            es: "preinicio de aplicaciones",
            fr: "prélancement des applications",
        }),
        MmAgentPart::MemoryCompression => language.pick(Text {
            en: "memory compression",
            pt_br: "compactação de memória",
            es: "compresión de memoria",
            fr: "compression de la mémoire",
        }),
        MmAgentPart::OperationApi => language.pick(Text {
            en: "Operation Recorder API",
            pt_br: "API do Gravador de Operações",
            es: "API del Grabador de Operaciones",
            fr: "API d'enregistrement d'opérations",
        }),
        MmAgentPart::PageCombining => language.pick(Text {
            en: "page combining",
            pt_br: "combinação de páginas",
            es: "combinación de páginas",
            fr: "combinaison de pages",
        }),
        MmAgentPart::MaxOperationApiFiles => language.pick(Text {
            en: "maximum Operation Recorder files",
            pt_br: "máximo de arquivos do Gravador de Operações",
            es: "máximo de archivos del Grabador de Operaciones",
            fr: "nombre maximal de fichiers d'enregistrement",
        }),
    }
}

/// Localized explanation of an [`MmAgentFailure`].
pub fn failure_text(failure: &MmAgentFailure, language: Language) -> String {
    match failure {
        MmAgentFailure::TimedOut { seconds } => match language {
            Language::English => format!("timed out after {seconds} s"),
            Language::PortugueseBrazil => format!("expirou após {seconds} s"),
            Language::Spanish => format!("agotó el tiempo después de {seconds} s"),
            Language::French => format!("a expiré après {seconds}\u{a0}s"),
        },
        MmAgentFailure::NotStarted(error) => match language {
            Language::English => format!("couldn't start PowerShell ({error})"),
            Language::PortugueseBrazil => {
                format!("não foi possível iniciar o PowerShell ({error})")
            }
            Language::Spanish => format!("no se pudo iniciar PowerShell ({error})"),
            Language::French => format!("impossible de démarrer PowerShell ({error})"),
        },
        MmAgentFailure::ExitCode(code) => match language {
            Language::English => format!("PowerShell exited with {code}"),
            Language::PortugueseBrazil => format!("o PowerShell encerrou com {code}"),
            Language::Spanish => format!("PowerShell terminó con {code}"),
            Language::French => format!("PowerShell s'est terminé avec le code {code}"),
        },
        MmAgentFailure::BadOutput => language
            .pick(Text {
                en: "couldn't read Get-MMAgent output",
                pt_br: "não foi possível ler a saída de Get-MMAgent",
                es: "no se pudo leer la salida de Get-MMAgent",
                fr: "impossible de lire la sortie de Get-MMAgent",
            })
            .to_owned(),
    }
}

/// Localized sentence for an [`MmAgentProblem`].
pub fn problem_text(problem: &MmAgentProblem, language: Language) -> String {
    match problem {
        MmAgentProblem::ReadFailed(failure) => {
            let reason = failure_text(failure, language);
            match language {
                Language::English => format!("Couldn't read memory management settings: {reason}."),
                Language::PortugueseBrazil => {
                    format!(
                        "Não foi possível ler as configurações de gerenciamento de memória: {reason}."
                    )
                }
                Language::Spanish => {
                    format!(
                        "No se pudo leer la configuración de administración de memoria: {reason}."
                    )
                }
                Language::French => {
                    format!(
                        "Impossible de lire les paramètres de gestion de la mémoire\u{a0}: {reason}."
                    )
                }
            }
        }
        MmAgentProblem::ApplyFailed(failure) => {
            let reason = failure_text(failure, language);
            match language {
                Language::English => {
                    format!("Couldn't apply memory management settings: {reason}.")
                }
                Language::PortugueseBrazil => {
                    format!(
                        "Não foi possível aplicar as configurações de gerenciamento de memória: {reason}."
                    )
                }
                Language::Spanish => {
                    format!(
                        "No se pudo aplicar la configuración de administración de memoria: {reason}."
                    )
                }
                Language::French => {
                    format!(
                        "Impossible d'appliquer les paramètres de gestion de la mémoire\u{a0}: {reason}."
                    )
                }
            }
        }
    }
}

/// Joins one or more [`MmAgentProblem`]s into a single line, if any.
pub fn problems_text(problems: &[MmAgentProblem], language: Language) -> Option<String> {
    if problems.is_empty() {
        None
    } else {
        Some(
            problems
                .iter()
                .map(|problem| problem_text(problem, language))
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_translates_held_back_parts_and_problems() {
        let parts = [
            MmAgentPart::ApplicationLaunchPrefetching,
            MmAgentPart::ApplicationPreLaunch,
            MmAgentPart::MemoryCompression,
            MmAgentPart::OperationApi,
            MmAgentPart::PageCombining,
            MmAgentPart::MaxOperationApiFiles,
        ];
        let problems = [
            MmAgentProblem::ReadFailed(MmAgentFailure::TimedOut { seconds: 60 }),
            MmAgentProblem::ApplyFailed(MmAgentFailure::ExitCode(1)),
            MmAgentProblem::ReadFailed(MmAgentFailure::BadOutput),
        ];
        for language in Language::ALL {
            assert!(!held_back_text(language).is_empty());
            for part in parts {
                assert!(!part_name(part, language).is_empty());
            }
            let joined = problems_text(&problems, language).unwrap();
            assert!(!joined.is_empty());
        }
        assert!(problems_text(&[], Language::English).is_none());
    }
}
