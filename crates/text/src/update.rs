//! Why an update didn't work, as the app and the update companion say it.
//! The service sends the reason as data ([`UpdateFailure`]); its English is
//! for the command line.

use syspilot_proto::update::{NetworkProblem, RELEASE_HOST, UpdateFailure};

use crate::{Language, Text};

/// Why the last check or installation didn't work, as sentences in
/// `language`.
pub fn failure_text(language: Language, failure: &UpdateFailure) -> String {
    match failure {
        UpdateFailure::Unreachable(problem) => {
            let lead = match language {
                Language::English => format!("SysPilot couldn't reach {RELEASE_HOST}."),
                Language::PortugueseBrazil => {
                    format!("O SysPilot não conseguiu acessar o {RELEASE_HOST}.")
                }
                Language::Spanish => format!("SysPilot no pudo conectarse a {RELEASE_HOST}."),
                Language::French => format!("SysPilot n'a pas pu joindre {RELEASE_HOST}."),
            };
            format!("{lead} {}", network_text(language, *problem))
        }
        UpdateFailure::NoRelease => language
            .pick(Text {
                en: "SysPilot has no published release yet.",
                pt_br: "O SysPilot ainda não tem uma versão publicada.",
                es: "SysPilot todavía no tiene ninguna versión publicada.",
                fr: "SysPilot n'a encore aucune version publiée.",
            })
            .to_owned(),
        // Technical words, for whoever reports the problem: the lead says
        // what happened.
        UpdateFailure::Updater(words) => {
            let lead = language.pick(Text {
                en: "The updater stopped.",
                pt_br: "O atualizador parou.",
                es: "El actualizador se detuvo.",
                fr: "Le programme de mise à jour s'est arrêté.",
            });
            format!("{lead} {words}")
        }
        UpdateFailure::TimedOut { limit_ms } => {
            let minutes = limit_ms.div_ceil(60_000);
            match language {
                Language::English => {
                    format!("The updater didn't finish within {minutes} min, so SysPilot ended it.")
                }
                Language::PortugueseBrazil => format!(
                    "O atualizador não terminou em {minutes} min, então o SysPilot o encerrou."
                ),
                Language::Spanish => format!(
                    "El actualizador no terminó en {minutes} min, así que SysPilot lo cerró."
                ),
                Language::French => format!(
                    "Le programme de mise à jour n'a pas fini en {minutes}\u{a0}min, SysPilot l'a donc arrêté."
                ),
            }
        }
        UpdateFailure::Silent => language
            .pick(Text {
                en: "The updater ended without saying why.",
                pt_br: "O atualizador terminou sem dizer o motivo.",
                es: "El actualizador terminó sin decir por qué.",
                fr: "Le programme de mise à jour s'est arrêté sans dire pourquoi.",
            })
            .to_owned(),
        UpdateFailure::NotStarted(_) => language
            .pick(Text {
                en: "The updater couldn't be started.",
                pt_br: "Não foi possível iniciar o atualizador.",
                es: "No se pudo iniciar el actualizador.",
                fr: "Le programme de mise à jour n'a pas pu être démarré.",
            })
            .to_owned(),
        UpdateFailure::NotInstalled { log } => match language {
            Language::English => format!(
                "The update was started but didn't install. Windows Installer's log is {log}."
            ),
            Language::PortugueseBrazil => format!(
                "A atualização foi iniciada, mas não foi instalada. O log do Windows Installer é {log}."
            ),
            Language::Spanish => format!(
                "La actualización se inició, pero no se instaló. El registro de Windows Installer es {log}."
            ),
            Language::French => format!(
                "La mise à jour a démarré, mais ne s'est pas installée. Le journal de Windows Installer est {log}."
            ),
        },
    }
}

fn network_text(language: Language, problem: NetworkProblem) -> String {
    let text = match problem {
        NetworkProblem::TimedOut => language.pick(Text {
            en: "The server took too long to answer.",
            pt_br: "O servidor demorou demais para responder.",
            es: "El servidor tardó demasiado en responder.",
            fr: "Le serveur a mis trop de temps à répondre.",
        }),
        NetworkProblem::NameNotFound => language.pick(Text {
            en: "The server's name couldn't be found. Is this PC online?",
            pt_br: "O nome do servidor não foi encontrado. Este PC está conectado à internet?",
            es: "No se encontró el nombre del servidor. ¿Este PC está conectado a internet?",
            fr: "Le nom du serveur est introuvable. Ce PC est-il connecté à Internet\u{a0}?",
        }),
        NetworkProblem::ConnectionFailed => language.pick(Text {
            en: "The connection couldn't be made or was cut.",
            pt_br: "A conexão não pôde ser feita ou caiu.",
            es: "No se pudo establecer la conexión o se interrumpió.",
            fr: "La connexion n'a pas pu être établie ou a été coupée.",
        }),
        NetworkProblem::CertificateUntrusted => language.pick(Text {
            en: "The server's certificate couldn't be trusted.",
            pt_br: "O certificado do servidor não é confiável.",
            es: "No se pudo confiar en el certificado del servidor.",
            fr: "Le certificat du serveur n'est pas digne de confiance.",
        }),
        NetworkProblem::Other(code) => {
            return match language {
                Language::English => format!("Network error {code}."),
                Language::PortugueseBrazil => format!("Erro de rede {code}."),
                Language::Spanish => format!("Error de red {code}."),
                Language::French => format!("Erreur réseau {code}."),
            };
        }
    };
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_failure() -> Vec<UpdateFailure> {
        vec![
            UpdateFailure::Unreachable(NetworkProblem::TimedOut),
            UpdateFailure::Unreachable(NetworkProblem::NameNotFound),
            UpdateFailure::Unreachable(NetworkProblem::ConnectionFailed),
            UpdateFailure::Unreachable(NetworkProblem::CertificateUntrusted),
            UpdateFailure::Unreachable(NetworkProblem::Other(12152)),
            UpdateFailure::NoRelease,
            UpdateFailure::TimedOut { limit_ms: 300_000 },
            UpdateFailure::Silent,
            UpdateFailure::NotStarted("no such file".into()),
            UpdateFailure::NotInstalled { log: r"C:\ProgramData\SysPilot\update.log".into() },
        ]
    }

    #[test]
    fn every_update_failure_is_worded_in_each_language() {
        // Words the English sentences use and no other language's do.
        let english = ["couldn't", "didn't", "The ", "without", "server's"];
        for language in Language::ALL {
            for failure in every_failure() {
                let text = failure_text(language, &failure);
                assert!(
                    !text.is_empty() && !text.contains("no such file"),
                    "({language:?} {failure:?}): expected a sentence, without the updater's English | received: {text:?}"
                );
                if language != Language::English {
                    for word in english {
                        assert!(
                            !text.contains(word),
                            "({language:?} {failure:?}): expected no English {word:?} | received: {text:?}"
                        );
                    }
                }
            }
        }
        assert_eq!(
            failure_text(
                Language::PortugueseBrazil,
                &UpdateFailure::Unreachable(NetworkProblem::NameNotFound)
            ),
            "O SysPilot não conseguiu acessar o github.com. O nome do servidor não foi encontrado. Este PC está conectado à internet?",
            "(pt-BR offline): expected the host, then the problem"
        );
    }

    #[test]
    fn a_look_that_timed_out_counts_whole_minutes() {
        assert_eq!(
            failure_text(Language::English, &UpdateFailure::TimedOut { limit_ms: 300_000 }),
            "The updater didn't finish within 5 min, so SysPilot ended it."
        );
        // A limit under a minute still reads as one.
        assert_eq!(
            failure_text(Language::Spanish, &UpdateFailure::TimedOut { limit_ms: 100 }),
            "El actualizador no terminó en 1 min, así que SysPilot lo cerró."
        );
    }
}
