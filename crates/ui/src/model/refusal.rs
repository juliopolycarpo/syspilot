//! What the app says when the service refuses a request or can't be reached,
//! in each language. The service sends why as data ([`RefusalReason`]); its
//! English is for the command line.

use syspilot_proto::message::{EntryName, RefusalReason, WindowsAction};
use syspilot_proto::tuning::TuningValueError;
use syspilot_text::format::quoted;
use syspilot_text::{Language, Text};

use crate::backend::{ConnectionProblem, Failure};

/// Why a request didn't go through, as sentences in `language`.
pub fn request_failure_text(failure: &Failure, language: Language) -> String {
    match failure {
        Failure::NotRunning => language
            .pick(Text {
                en: "The SysPilot service isn't running.",
                pt_br: "O serviço do SysPilot não está em execução.",
                es: "El servicio de SysPilot no se está ejecutando.",
                fr: "Le service SysPilot n'est pas en cours d'exécution.",
            })
            .to_owned(),
        Failure::Refused(reason) => refusal_text(reason, language),
        Failure::Connection(problem) => connection_text(problem, language),
        Failure::Other(text) => text.clone(),
    }
}

fn connection_text(problem: &ConnectionProblem, language: Language) -> String {
    let text = match problem {
        ConnectionProblem::Mismatch => language.pick(Text {
            en: "The app and the SysPilot service are from different releases. Install the same release of both.",
            pt_br: "O aplicativo e o serviço do SysPilot são de versões diferentes. Instale a mesma versão dos dois.",
            es: "La aplicación y el servicio de SysPilot son de versiones distintas. Instala la misma versión de ambos.",
            fr: "L'application et le service SysPilot proviennent de versions différentes. Installez la même version des deux.",
        }),
        ConnectionProblem::Untrusted => language.pick(Text {
            en: "Something other than the SysPilot service is answering where the service should, so SysPilot stopped talking to it.",
            pt_br: "Algo que não é o serviço do SysPilot está respondendo no lugar dele, então o SysPilot parou de se comunicar com ele.",
            es: "Algo que no es el servicio de SysPilot responde en su lugar, así que SysPilot dejó de comunicarse con él.",
            fr: "Autre chose que le service SysPilot répond à sa place, SysPilot a donc cessé de communiquer avec lui.",
        }),
        ConnectionProblem::NotUnderstood => language.pick(Text {
            en: "The service answered with something the app doesn't understand.",
            pt_br: "O serviço respondeu com algo que o aplicativo não entende.",
            es: "El servicio respondió con algo que la aplicación no entiende.",
            fr: "Le service a répondu par quelque chose que l'application ne comprend pas.",
        }),
        ConnectionProblem::Closed => language.pick(Text {
            en: "The service closed the connection.",
            pt_br: "O serviço fechou a conexão.",
            es: "El servicio cerró la conexión.",
            fr: "Le service a fermé la connexion.",
        }),
        ConnectionProblem::Broken => language.pick(Text {
            en: "The connection to the service broke.",
            pt_br: "A conexão com o serviço caiu.",
            es: "Se interrumpió la conexión con el servicio.",
            fr: "La connexion au service a été interrompue.",
        }),
        ConnectionProblem::TimedOut => language.pick(Text {
            en: "The service didn't answer in time.",
            pt_br: "O serviço não respondeu a tempo.",
            es: "El servicio no respondió a tiempo.",
            fr: "Le service n'a pas répondu à temps.",
        }),
        ConnectionProblem::TooMany => language.pick(Text {
            en: "SysPilot has too many connections open from this account. Close other SysPilot windows and try again.",
            pt_br: "O SysPilot tem conexões demais abertas nesta conta. Feche outras janelas do SysPilot e tente novamente.",
            es: "SysPilot tiene demasiadas conexiones abiertas desde esta cuenta. Cierra otras ventanas de SysPilot y vuelve a intentarlo.",
            fr: "SysPilot a trop de connexions ouvertes depuis ce compte. Fermez les autres fenêtres de SysPilot et réessayez.",
        }),
        ConnectionProblem::CantConnect(error) => {
            let lead = language.pick(Text {
                en: "SysPilot can't connect to its service.",
                pt_br: "O SysPilot não consegue se conectar ao serviço.",
                es: "SysPilot no puede conectarse a su servicio.",
                fr: "SysPilot ne peut pas se connecter à son service.",
            });
            return format!("{lead} {}", super::system_error_text(error, language));
        }
    };
    text.to_owned()
}

/// A catalog entry's title in `language`, quoted, or `title` as sent when
/// the entry isn't in the catalog, as a custom action isn't.
pub(crate) fn entry_title(id: &str, title: &str, language: Language) -> String {
    let title =
        syspilot_text::catalog::tweak(language, id).map_or(title, |text| text.title.as_str());
    quoted(language, title)
}

/// The titles of `entries` as `language` lists them, each as
/// [`entry_title`] writes it.
fn entry_titles(entries: &[EntryName], language: Language) -> String {
    let titles: Vec<String> =
        entries.iter().map(|entry| entry_title(&entry.id, &entry.title, language)).collect();
    let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
    syspilot_text::format::list(language, &titles)
}

/// What is wrong with a tuning value, as a sentence in `language`. The
/// control is named by its key, as the Advanced level shows it.
fn tuning_value_error_text(error: &TuningValueError, language: Language) -> String {
    match error {
        TuningValueError::UnknownControl { key } => match language {
            Language::English => format!("It has no value {key}."),
            Language::PortugueseBrazil => format!("Ele não tem o valor {key}."),
            Language::Spanish => format!("No tiene el valor {key}."),
            Language::French => format!("Cet appareil n'a pas de valeur {key}."),
        },
        TuningValueError::OutOfRange { key, value, min, max } => match language {
            Language::English => format!("{key} takes {min} to {max}, not {value}."),
            Language::PortugueseBrazil => format!("{key} aceita de {min} a {max}, não {value}."),
            Language::Spanish => format!("{key} admite de {min} a {max}, no {value}."),
            Language::French => format!("{key} accepte de {min} à {max}, pas {value}."),
        },
    }
}

/// Why the service refused a request, as sentences in `language`.
pub fn refusal_text(reason: &RefusalReason, language: Language) -> String {
    match reason {
        RefusalReason::NeedsAdmin => fixed(
            language,
            Text {
                en: "This needs administrator rights. Restart the app as administrator.",
                pt_br: "Isto precisa de direitos de administrador. Reinicie o aplicativo como administrador.",
                es: "Esto necesita derechos de administrador. Reinicia la aplicación como administrador.",
                fr: "Cela nécessite des droits d'administrateur. Redémarrez l'application en tant qu'administrateur.",
            },
        ),
        RefusalReason::ProfileUnread { .. } => fixed(
            language,
            Text {
                en: "Your saved settings can't be read right now, so the change wasn't made. SysPilot tries again soon.",
                pt_br: "Suas configurações salvas não podem ser lidas agora, então a alteração não foi feita. O SysPilot tentará novamente em breve.",
                es: "Tu configuración guardada no se puede leer ahora, así que el cambio no se hizo. SysPilot lo volverá a intentar pronto.",
                fr: "Vos paramètres enregistrés ne peuvent pas être lus pour le moment, la modification n'a donc pas été faite. SysPilot réessaiera bientôt.",
            },
        ),
        RefusalReason::HistoryUnread { .. } => fixed(
            language,
            Text {
                en: "The history can't be cleared while it can't be read. Try again in a minute.",
                pt_br: "O histórico não pode ser limpo enquanto não puder ser lido. Tente novamente em um minuto.",
                es: "El historial no se puede borrar mientras no se pueda leer. Vuelve a intentarlo en un minuto.",
                fr: "L'historique ne peut pas être effacé tant qu'il ne peut pas être lu. Réessayez dans une minute.",
            },
        ),
        RefusalReason::NoEntry { id } => match language {
            Language::English => format!("There's nothing with the ID {id}."),
            Language::PortugueseBrazil => format!("Não há nada com o ID {id}."),
            Language::Spanish => format!("No hay nada con el ID {id}."),
            Language::French => format!("Aucun élément n'a l'identifiant {id}."),
        },
        RefusalReason::NoTweak { id } => match language {
            Language::English => format!("There's no tweak with the ID {id}."),
            Language::PortugueseBrazil => format!("Não há ajuste com o ID {id}."),
            Language::Spanish => format!("No hay ningún ajuste con el ID {id}."),
            Language::French => format!("Il n'y a aucun réglage avec l'identifiant {id}."),
        },
        RefusalReason::NoCustom { id } => match language {
            Language::English => format!("There's no custom action with the ID {id}."),
            Language::PortugueseBrazil => format!("Não há ação personalizada com o ID {id}."),
            Language::Spanish => format!("No hay ninguna acción personalizada con el ID {id}."),
            Language::French => {
                format!("Il n'y a aucune action personnalisée avec l'identifiant {id}.")
            }
        },
        RefusalReason::IsACheck { id, title } => {
            let title = entry_title(id, title, language);
            match language {
                Language::English => format!("{title} is a check and can't be turned on."),
                Language::PortugueseBrazil => {
                    format!("{title} é uma verificação e não pode ser ativada.")
                }
                Language::Spanish => format!("{title} es una comprobación y no se puede activar."),
                Language::French => {
                    format!("{title} est une vérification et ne peut pas être activée.")
                }
            }
        }
        RefusalReason::TweakInapplicable { id, title, reason } => {
            let title = entry_title(id, title, language);
            let lead = match language {
                Language::English => format!("{title} can't be turned on."),
                Language::PortugueseBrazil => format!("Não é possível ativar {title}."),
                Language::Spanish => format!("No se puede activar {title}."),
                Language::French => format!("Impossible d'activer {title}."),
            };
            format!("{lead} {}", super::inapplicable_text(reason, language))
        }
        RefusalReason::Clash { id, title, other_id, other_title } => {
            let title = entry_title(id, title, language);
            let other = entry_title(other_id, other_title, language);
            match language {
                Language::English => format!(
                    "{title} sets the same setting as {other} to something else. Turn {other} off first."
                ),
                Language::PortugueseBrazil => format!(
                    "{title} define a mesma configuração que {other} com outro valor. Desative {other} primeiro."
                ),
                Language::Spanish => format!(
                    "{title} establece la misma configuración que {other} con otro valor. Desactiva primero {other}."
                ),
                Language::French => format!(
                    "{title} définit le même paramètre que {other} avec une autre valeur. Désactivez d'abord {other}."
                ),
            }
        }
        RefusalReason::Requires { id, title, missing } => {
            let title = entry_title(id, title, language);
            let names = entry_titles(missing, language);
            match language {
                Language::English => {
                    format!("{title} does nothing without {names}. Turn on {names} first.")
                }
                Language::PortugueseBrazil => {
                    format!("{title} não tem efeito sem {names}. Ative {names} primeiro.")
                }
                Language::Spanish => {
                    format!("{title} no tiene efecto sin {names}. Activa primero {names}.")
                }
                Language::French => {
                    format!("{title} n'a aucun effet sans {names}. Activez d'abord {names}.")
                }
            }
        }
        RefusalReason::RequiredBy { id, title, dependents } => {
            let title = entry_title(id, title, language);
            let names = entry_titles(dependents, language);
            match language {
                Language::English => {
                    format!("{title} is needed by {names}. Turn off {names} first.")
                }
                Language::PortugueseBrazil => {
                    format!("{title} é necessário para {names}. Desative {names} primeiro.")
                }
                Language::Spanish => {
                    format!("{title} es necesario para {names}. Desactiva primero {names}.")
                }
                Language::French => {
                    format!("{title} est nécessaire à {names}. Désactivez d'abord {names}.")
                }
            }
        }
        RefusalReason::FanControlNotInBuild => fixed(
            language,
            Text {
                en: "Fan control isn't in this build of SysPilot.",
                pt_br: "O controle das ventoinhas não está nesta compilação do SysPilot.",
                es: "El control de los ventiladores no está en esta compilación de SysPilot.",
                fr: "Le contrôle des ventilateurs n'est pas inclus dans cette version de SysPilot.",
            },
        ),
        RefusalReason::ProfileNotLoadable { .. } => fixed(
            language,
            Text {
                en: "SysPilot didn't save the change, because a setting it would keep isn't one it can load again.",
                pt_br: "O SysPilot não salvou a alteração, porque uma configuração que ele manteria não poderia ser carregada novamente.",
                es: "SysPilot no guardó el cambio, porque una configuración que mantendría no se podría volver a cargar.",
                fr: "SysPilot n'a pas enregistré la modification, car un paramètre qu'il conserverait ne pourrait pas être rechargé.",
            },
        ),
        RefusalReason::ProfileNotSaved { .. } => fixed(
            language,
            Text {
                en: "Your settings couldn't be saved.",
                pt_br: "Não foi possível salvar suas configurações.",
                es: "No se pudo guardar tu configuración.",
                fr: "Vos paramètres n'ont pas pu être enregistrés.",
            },
        ),
        RefusalReason::ShutdownNotConsole => fixed(
            language,
            Text {
                en: "A Windows service is stopped through the service control manager.",
                pt_br: "Um serviço do Windows é parado pelo gerenciador de controle de serviços.",
                es: "Un servicio de Windows se detiene mediante el administrador de control de servicios.",
                fr: "Un service Windows s'arrête depuis le Gestionnaire de contrôle des services.",
            },
        ),
        RefusalReason::WindowsDidNot { action, error } => {
            let action = action_text(*action, language);
            let lead = match language {
                Language::English => format!("Windows didn't {action}."),
                Language::PortugueseBrazil => format!("O Windows não conseguiu {action}."),
                Language::Spanish => format!("Windows no pudo {action}."),
                Language::French => format!("Windows n'a pas pu {action}."),
            };
            format!("{lead} {}", super::system_error_text(error, language))
        }
        RefusalReason::NoPowerPlan { plan } => match language {
            Language::English => format!("Windows has no power plan {plan}."),
            Language::PortugueseBrazil => format!("O Windows não tem o plano de energia {plan}."),
            Language::Spanish => format!("Windows no tiene el plan de energía {plan}."),
            Language::French => {
                format!("Windows n'a pas le mode de gestion de l'alimentation {plan}.")
            }
        },
        RefusalReason::FastStartupNeedsHibernation => fixed(
            language,
            Text {
                en: "Fast startup needs hibernation. Turn hibernation on first.",
                pt_br: "A inicialização rápida precisa da hibernação. Ative a hibernação primeiro.",
                es: "El inicio rápido necesita la hibernación. Activa primero la hibernación.",
                fr: "Le démarrage rapide nécessite la veille prolongée. Activez d'abord la veille prolongée.",
            },
        ),
        RefusalReason::PlanInUse => fixed(
            language,
            Text {
                en: "This plan is in use. Switch to another plan before removing it.",
                pt_br: "Este plano está em uso. Troque para outro plano antes de removê-lo.",
                es: "Este plan está en uso. Cambia a otro plan antes de quitarlo.",
                fr: "Ce mode est utilisé. Passez à un autre mode avant de le supprimer.",
            },
        ),
        RefusalReason::PlanChosen => fixed(
            language,
            Text {
                en: "SysPilot uses this plan. Choose another plan for when the PC is plugged in or on battery first.",
                pt_br: "O SysPilot usa este plano. Escolha primeiro outro plano para quando o PC estiver na tomada ou na bateria.",
                es: "SysPilot usa este plan. Elige primero otro plan para cuando el PC esté conectado o con batería.",
                fr: "SysPilot utilise ce mode. Choisissez d'abord un autre mode pour l'utilisation sur secteur ou sur batterie.",
            },
        ),
        RefusalReason::UnknownUser => fixed(
            language,
            Text {
                en: "SysPilot couldn't tell which user asked, so it changed nothing.",
                pt_br: "O SysPilot não conseguiu identificar qual usuário pediu, então não alterou nada.",
                es: "SysPilot no pudo saber qué usuario lo pidió, así que no cambió nada.",
                fr: "SysPilot n'a pas pu savoir quel utilisateur l'a demandé, il n'a donc rien modifié.",
            },
        ),
        RefusalReason::TooManyUsers { max } => {
            let keep = quoted(
                language,
                language.pick(Text {
                    en: "Keep these settings",
                    pt_br: "Manter estas configurações",
                    es: "Mantener esta configuración",
                    fr: "Conserver ces paramètres",
                }),
            );
            match language {
                Language::English => format!(
                    "SysPilot keeps the language settings of up to {max} accounts, and that many are kept already. Unchecking {keep} and checking it again starts over, but it forgets what's kept for every account."
                ),
                Language::PortugueseBrazil => format!(
                    "O SysPilot mantém as configurações de idioma de até {max} contas, e esse número já foi atingido. Desmarcar e marcar {keep} novamente recomeça do zero, mas esquece o que está mantido para todas as contas."
                ),
                Language::Spanish => format!(
                    "SysPilot mantiene la configuración de idioma de hasta {max} cuentas, y ya mantiene esa cantidad. Desmarcar y volver a marcar {keep} empieza de nuevo, pero olvida lo que se mantiene para todas las cuentas."
                ),
                Language::French => format!(
                    "SysPilot conserve les paramètres de langue de {max}\u{a0}comptes au plus, et en conserve déjà autant. Décocher puis recocher {keep} repart de zéro, mais oublie ce qui est conservé pour tous les comptes."
                ),
            }
        }
        RefusalReason::NoSession => super::region::no_session_text(language).to_owned(),
        RefusalReason::DisplayLanguageMissing { tag } => match language {
            Language::English => format!("The display language {tag} isn't installed on this PC."),
            Language::PortugueseBrazil => {
                format!("O idioma de exibição {tag} não está instalado neste PC.")
            }
            Language::Spanish => {
                format!("El idioma para mostrar {tag} no está instalado en este PC.")
            }
            Language::French => {
                format!("La langue d'affichage {tag} n'est pas installée sur ce PC.")
            }
        },
        RefusalReason::TimeZoneNotSet { error, still_off } => {
            let lead = language.pick(Text {
                en: "Windows didn't set the time zone.",
                pt_br: "O Windows não definiu o fuso horário.",
                es: "Windows no estableció la zona horaria.",
                fr: "Windows n'a pas défini le fuseau horaire.",
            });
            let mut text = format!("{lead} {}", super::system_error_text(error, language));
            if still_off.is_some() {
                let off = language.pick(Text {
                    en: "Setting the time zone automatically couldn't be turned back on either, so it's still off.",
                    pt_br: "Também não foi possível reativar a definição automática do fuso horário, que continua desativada.",
                    es: "Tampoco se pudo volver a activar la configuración automática de la zona horaria, que sigue desactivada.",
                    fr: "La définition automatique du fuseau horaire n'a pas non plus pu être réactivée et reste désactivée.",
                });
                text = format!("{text} {off}");
            }
            text
        }
        // Technical words, for a request the app wouldn't send or a refusal
        // the service gave before it could send its reason as data: the
        // lead says what happened, the rest is for whoever reports it.
        RefusalReason::Invalid(detail) | RefusalReason::Stated(detail) => {
            let lead = language.pick(Text {
                en: "The service refused the request.",
                pt_br: "O serviço recusou o pedido.",
                es: "El servicio rechazó la solicitud.",
                fr: "Le service a refusé la demande.",
            });
            format!("{lead} {detail}")
        }
        RefusalReason::UpdatesUnavailable => {
            syspilot_text::companion::unavailable_reason(language).to_owned()
        }
        // The app checks values before it sends them: the device must have
        // changed since. The error names the control, for a report.
        RefusalReason::TuningValues { device, error } => {
            let lead = match language {
                Language::English => {
                    format!(
                        "{device} doesn't accept these values anymore. Check them and save again."
                    )
                }
                Language::PortugueseBrazil => format!(
                    "O dispositivo {device} não aceita mais esses valores. Confira-os e salve de novo."
                ),
                Language::Spanish => {
                    format!("{device} ya no acepta estos valores. Revísalos y vuelve a guardar.")
                }
                Language::French => format!(
                    "{device} n'accepte plus ces valeurs. Vérifiez-les et enregistrez à nouveau."
                ),
            };
            format!("{lead} {}", tuning_value_error_text(error, language))
        }
        RefusalReason::MmAgentUnread => fixed(
            language,
            Text {
                en: "The memory management settings haven't been read yet. Try again in a moment.",
                pt_br: "As configurações de gerenciamento de memória ainda não foram lidas. Tente de novo em instantes.",
                es: "Todavía no se leyó la configuración de administración de memoria. Vuelve a intentarlo en un momento.",
                fr: "Les paramètres de gestion de la mémoire n'ont pas encore été lus. Réessayez dans un instant.",
            },
        ),
    }
}

fn fixed(language: Language, text: Text<&'static str>) -> String {
    language.pick(text).to_owned()
}

/// What Windows didn't do, as the infinitive after "didn't" or its
/// translation's "couldn't".
fn action_text(action: WindowsAction, language: Language) -> &'static str {
    let on_off = |on: bool, on_text: Text<&'static str>, off_text: Text<&'static str>| {
        language.pick(if on { on_text } else { off_text })
    };
    match action {
        WindowsAction::ReadActivePlan => language.pick(Text {
            en: "say which plan is in use",
            pt_br: "informar qual plano está em uso",
            es: "indicar qué plan está en uso",
            fr: "indiquer quel mode est utilisé",
        }),
        WindowsAction::ReadHibernation => language.pick(Text {
            en: "say whether hibernation is on",
            pt_br: "informar se a hibernação está ativada",
            es: "indicar si la hibernación está activada",
            fr: "indiquer si la veille prolongée est activée",
        }),
        WindowsAction::ReadFastStartup => language.pick(Text {
            en: "say whether fast startup is on",
            pt_br: "informar se a inicialização rápida está ativada",
            es: "indicar si el inicio rápido está activado",
            fr: "indiquer si le démarrage rapide est activé",
        }),
        WindowsAction::ListPlans => language.pick(Text {
            en: "list the power plans",
            pt_br: "listar os planos de energia",
            es: "enumerar los planes de energía",
            fr: "lister les modes de gestion de l'alimentation",
        }),
        WindowsAction::SwitchPlan => language.pick(Text {
            en: "switch the power plan",
            pt_br: "trocar o plano de energia",
            es: "cambiar el plan de energía",
            fr: "changer de mode de gestion de l'alimentation",
        }),
        WindowsAction::ChangeSetting => language.pick(Text {
            en: "change the setting",
            pt_br: "alterar a configuração",
            es: "cambiar la configuración",
            fr: "modifier le paramètre",
        }),
        WindowsAction::SetHibernation(on) => on_off(
            on,
            Text {
                en: "turn hibernation on",
                pt_br: "ativar a hibernação",
                es: "activar la hibernación",
                fr: "activer la veille prolongée",
            },
            Text {
                en: "turn hibernation off",
                pt_br: "desativar a hibernação",
                es: "desactivar la hibernación",
                fr: "désactiver la veille prolongée",
            },
        ),
        WindowsAction::SetFastStartup(on) => on_off(
            on,
            Text {
                en: "turn fast startup on",
                pt_br: "ativar a inicialização rápida",
                es: "activar el inicio rápido",
                fr: "activer le démarrage rapide",
            },
            Text {
                en: "turn fast startup off",
                pt_br: "desativar a inicialização rápida",
                es: "desactivar el inicio rápido",
                fr: "désactiver le démarrage rapide",
            },
        ),
        WindowsAction::AddPlan => language.pick(Text {
            en: "add the plan",
            pt_br: "adicionar o plano",
            es: "agregar el plan",
            fr: "ajouter le mode",
        }),
        WindowsAction::RenamePlan => language.pick(Text {
            en: "rename the plan",
            pt_br: "renomear o plano",
            es: "cambiar el nombre del plan",
            fr: "renommer le mode",
        }),
        WindowsAction::RemovePlan => language.pick(Text {
            en: "remove the plan",
            pt_br: "remover o plano",
            es: "quitar el plan",
            fr: "supprimer le mode",
        }),
        WindowsAction::SetAutoTimeZone(on) => on_off(
            on,
            Text {
                en: "turn on setting the time zone automatically",
                pt_br: "ativar a definição automática do fuso horário",
                es: "activar la configuración automática de la zona horaria",
                fr: "activer la définition automatique du fuseau horaire",
            },
            Text {
                en: "turn off setting the time zone automatically",
                pt_br: "desativar a definição automática do fuso horário",
                es: "desactivar la configuración automática de la zona horaria",
                fr: "désactiver la définition automatique du fuseau horaire",
            },
        ),
        WindowsAction::SetAutoTime(on) => on_off(
            on,
            Text {
                en: "turn on setting the time automatically",
                pt_br: "ativar a definição automática do horário",
                es: "activar la configuración automática de la hora",
                fr: "activer la définition automatique de l'heure",
            },
            Text {
                en: "turn off setting the time automatically",
                pt_br: "desativar a definição automática do horário",
                es: "desactivar la configuración automática de la hora",
                fr: "désactiver la définition automatique de l'heure",
            },
        ),
        WindowsAction::FindLanguageSettings => language.pick(Text {
            en: "find your language settings",
            pt_br: "encontrar suas configurações de idioma",
            es: "encontrar tu configuración de idioma",
            fr: "trouver vos paramètres de langue",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_in_the_services_own_words_gets_a_lead_in_the_apps_language() {
        let detail = "(connection): expected Hello first";
        let reason = RefusalReason::Stated(detail.into());
        let text = refusal_text(&reason, Language::Spanish);
        assert_eq!(
            text,
            format!("El servicio rechazó la solicitud. {detail}"),
            "(stated refusal): expected the translated lead, then the service's words"
        );
    }
    use syspilot_proto::message::{Inapplicable, SystemError, SystemErrorKind};

    fn entry_name(id: &str, title: &str) -> EntryName {
        EntryName { id: id.into(), title: title.into() }
    }

    fn denied() -> SystemError {
        SystemError {
            context: r"write HKLM\SYSTEM\CurrentControlSet\Control\Power\x".into(),
            kind: SystemErrorKind::AccessDenied,
            code: 5,
        }
    }

    /// One of each reason, so that a test sees every sentence.
    fn every_reason() -> Vec<RefusalReason> {
        let actions = [
            WindowsAction::ReadActivePlan,
            WindowsAction::ReadHibernation,
            WindowsAction::ReadFastStartup,
            WindowsAction::ListPlans,
            WindowsAction::SwitchPlan,
            WindowsAction::ChangeSetting,
            WindowsAction::SetHibernation(true),
            WindowsAction::SetHibernation(false),
            WindowsAction::SetFastStartup(true),
            WindowsAction::SetFastStartup(false),
            WindowsAction::AddPlan,
            WindowsAction::RenamePlan,
            WindowsAction::RemovePlan,
            WindowsAction::SetAutoTimeZone(true),
            WindowsAction::SetAutoTimeZone(false),
            WindowsAction::SetAutoTime(true),
            WindowsAction::SetAutoTime(false),
            WindowsAction::FindLanguageSettings,
        ];
        let mut reasons = vec![
            RefusalReason::NeedsAdmin,
            RefusalReason::ProfileUnread { detail: "x".into() },
            RefusalReason::HistoryUnread { detail: "x".into() },
            RefusalReason::NoEntry { id: "other.x".into() },
            RefusalReason::NoTweak { id: "other.x".into() },
            RefusalReason::NoCustom { id: "custom.x".into() },
            RefusalReason::IsACheck { id: "security.x".into(), title: "A check".into() },
            RefusalReason::TweakInapplicable {
                id: "other.x".into(),
                title: "A tweak".into(),
                reason: Inapplicable::NeedsBuild { min: 26100, current: 22631 },
            },
            RefusalReason::Clash {
                id: "custom.a".into(),
                title: "Mine".into(),
                other_id: "custom.b".into(),
                other_title: "Theirs".into(),
            },
            RefusalReason::FanControlNotInBuild,
            RefusalReason::ProfileNotLoadable { detail: "x".into() },
            RefusalReason::ProfileNotSaved { detail: "x".into() },
            RefusalReason::ShutdownNotConsole,
            RefusalReason::NoPowerPlan { plan: "x".into() },
            RefusalReason::FastStartupNeedsHibernation,
            RefusalReason::PlanInUse,
            RefusalReason::PlanChosen,
            RefusalReason::UnknownUser,
            RefusalReason::TooManyUsers { max: 32 },
            RefusalReason::NoSession,
            RefusalReason::DisplayLanguageMissing { tag: "fr-FR".into() },
            RefusalReason::TimeZoneNotSet { error: denied(), still_off: Some(denied()) },
            RefusalReason::UpdatesUnavailable,
            RefusalReason::TuningValues {
                device: "Radeon RX 550".into(),
                error: TuningValueError::OutOfRange {
                    key: "power-limit".into(),
                    value: 90,
                    min: -75,
                    max: 75,
                },
            },
            RefusalReason::MmAgentUnread,
            RefusalReason::Requires {
                id: "other.top".into(),
                title: "Top".into(),
                missing: vec![entry_name("other.base", "Base"), entry_name("other.mid", "Mid")],
            },
            RefusalReason::RequiredBy {
                id: "other.base".into(),
                title: "Base".into(),
                dependents: vec![entry_name("other.top", "Top")],
            },
        ];
        reasons
            .extend(actions.map(|action| RefusalReason::WindowsDidNot { action, error: denied() }));
        reasons
    }

    #[test]
    fn a_tuning_value_refusal_names_the_device_and_what_it_accepts() {
        let refused = |error| RefusalReason::TuningValues { device: "Radeon RX 550".into(), error };
        let range = TuningValueError::OutOfRange {
            key: "power-limit".into(),
            value: 90,
            min: -75,
            max: 75,
        };
        assert_eq!(
            refusal_text(&refused(range), Language::PortugueseBrazil),
            "O dispositivo Radeon RX 550 não aceita mais esses valores. Confira-os e salve de novo. power-limit aceita de -75 a 75, não 90."
        );
        let unknown = TuningValueError::UnknownControl { key: "fan-max-speed".into() };
        assert_eq!(
            refusal_text(&refused(unknown), Language::English),
            "Radeon RX 550 doesn't accept these values anymore. Check them and save again. It has no value fan-max-speed."
        );
    }

    #[test]
    fn every_refusal_is_worded_in_each_language_without_english_or_paths() {
        // Words the English sentences use and no other language's do.
        let english = ["can't", "couldn't", "didn't", "There's", " the ", "turn"];
        for language in Language::ALL {
            for reason in every_reason() {
                let text = refusal_text(&reason, language);
                assert!(
                    !text.is_empty() && !text.contains("HKLM"),
                    "({language:?} {reason:?}): expected a sentence and no registry path | received: {text:?}"
                );
                if language != Language::English {
                    for word in english {
                        assert!(
                            !text.contains(word),
                            "({language:?} {reason:?}): expected no English {word:?} | received: {text:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_requirement_refusal_lists_every_entry_as_the_language_does() {
        let requires = RefusalReason::Requires {
            id: "other.top".into(),
            title: "Top".into(),
            missing: vec![entry_name("other.base", "Base"), entry_name("other.mid", "Mid")],
        };
        assert_eq!(
            refusal_text(&requires, Language::English),
            "\"Top\" does nothing without \"Base\" and \"Mid\". Turn on \"Base\" and \"Mid\" first."
        );
        assert_eq!(
            refusal_text(&requires, Language::PortugueseBrazil),
            "\"Top\" não tem efeito sem \"Base\" e \"Mid\". Ative \"Base\" e \"Mid\" primeiro."
        );
        let required_by = RefusalReason::RequiredBy {
            id: "other.base".into(),
            title: "Base".into(),
            dependents: vec![entry_name("other.top", "Top")],
        };
        assert_eq!(
            refusal_text(&required_by, Language::Spanish),
            "\"Base\" es necesario para \"Top\". Desactiva primero \"Top\"."
        );
    }

    #[test]
    fn a_clash_names_both_entries_in_the_language_s_quotes() {
        let clash = RefusalReason::Clash {
            id: "custom.a".into(),
            title: "Mine".into(),
            other_id: "custom.b".into(),
            other_title: "Theirs".into(),
        };
        assert_eq!(
            refusal_text(&clash, Language::French),
            "«\u{a0}Mine\u{a0}» définit le même paramètre que «\u{a0}Theirs\u{a0}» avec une autre valeur. Désactivez d'abord «\u{a0}Theirs\u{a0}».",
            "(fr clash): expected both names in guillemets"
        );
    }

    #[test]
    fn a_failure_to_reach_the_service_is_worded_in_each_language() {
        let failures = [
            Failure::NotRunning,
            Failure::Connection(ConnectionProblem::Mismatch),
            Failure::Connection(ConnectionProblem::Untrusted),
            Failure::Connection(ConnectionProblem::NotUnderstood),
            Failure::Connection(ConnectionProblem::Closed),
            Failure::Connection(ConnectionProblem::Broken),
            Failure::Connection(ConnectionProblem::TimedOut),
            Failure::Connection(ConnectionProblem::TooMany),
            Failure::Connection(ConnectionProblem::CantConnect(denied())),
        ];
        for language in Language::ALL {
            for failure in &failures {
                let text = request_failure_text(failure, language);
                assert!(
                    !text.is_empty() && !text.contains("HKLM"),
                    "({language:?} {failure:?}): expected a sentence | received: {text:?}"
                );
                if language != Language::English {
                    assert!(
                        !text.contains("service") || language == Language::French,
                        "({language:?} {failure:?}): expected no English | received: {text:?}"
                    );
                }
            }
        }
        assert_eq!(
            request_failure_text(&Failure::Other("Recusado.".into()), Language::PortugueseBrazil),
            "Recusado.",
            "(the demo's own words): expected them as they are"
        );
    }
}
