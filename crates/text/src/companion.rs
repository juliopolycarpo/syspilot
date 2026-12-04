//! Localized strings for the update companion (`syspilot-companion`).

use crate::{Language, Text};

/// Window and task dialog title.
pub fn title(language: Language) -> &'static str {
    language.pick(Text {
        en: "SysPilot update",
        pt_br: "Atualização do SysPilot",
        es: "Actualización de SysPilot",
        fr: "Mise à jour de SysPilot",
    })
}

/// Footer note while an update runs.
pub fn footer_note(language: Language) -> &'static str {
    language.pick(Text {
        en: "SysPilot opens again by itself when the update is done, unless this window is closed first. Closing it doesn't stop the update.",
        pt_br: "O SysPilot abre sozinho quando a atualização terminar, a menos que esta janela seja fechada antes. Fechá-la não interrompe a atualização.",
        es: "SysPilot se vuelve a abrir por sí solo cuando termine la actualización, a menos que antes se cierre esta ventana. Cerrarla no detiene la actualización.",
        fr: "SysPilot se rouvre de lui-même à la fin de la mise à jour, sauf si cette fenêtre est fermée avant. La fermer n'arrête pas la mise à jour.",
    })
}

/// Step label: downloading and verifying the package.
pub fn step_preparing(language: Language) -> &'static str {
    language.pick(Text {
        en: "Download and check the new version",
        pt_br: "Baixar e verificar a nova versão",
        es: "Descargar y comprobar la nueva versión",
        fr: "Télécharger et vérifier la nouvelle version",
    })
}

/// Step label: Windows Installer replacing the files.
pub fn step_installing(language: Language) -> &'static str {
    language.pick(Text { en: "Install it", pt_br: "Instalar", es: "Instalarla", fr: "L'installer" })
}

/// Step label: restarting the service and reopening the app.
pub fn step_restarting(language: Language) -> &'static str {
    language.pick(Text {
        en: "Start SysPilot again",
        pt_br: "Iniciar o SysPilot novamente",
        es: "Volver a iniciar SysPilot",
        fr: "Redémarrer SysPilot",
    })
}

/// Headline while the update runs.
pub fn updating_headline(language: Language, target: Option<&str>) -> String {
    match (language, target) {
        (Language::English, Some(version)) => format!("Updating SysPilot to {version}"),
        (Language::English, None) => "Updating SysPilot".to_owned(),
        (Language::PortugueseBrazil, Some(version)) => {
            format!("Atualizando o SysPilot para {version}")
        }
        (Language::PortugueseBrazil, None) => "Atualizando o SysPilot".to_owned(),
        (Language::Spanish, Some(version)) => format!("Actualizando SysPilot a {version}"),
        (Language::Spanish, None) => "Actualizando SysPilot".to_owned(),
        (Language::French, Some(version)) => format!("Mise à jour de SysPilot vers {version}"),
        (Language::French, None) => "Mise à jour de SysPilot".to_owned(),
    }
}

/// Headline once the update is installed.
pub fn done_headline(language: Language, target: Option<&str>) -> String {
    match (language, target) {
        (Language::English, Some(version)) => format!("SysPilot {version} is installed"),
        (Language::English, None) => "The update is installed".to_owned(),
        (Language::PortugueseBrazil, Some(version)) => {
            format!("O SysPilot {version} foi instalado")
        }
        (Language::PortugueseBrazil, None) => "A atualização foi instalada".to_owned(),
        (Language::Spanish, Some(version)) => format!("SysPilot {version} está instalado"),
        (Language::Spanish, None) => "La actualización está instalada".to_owned(),
        (Language::French, Some(version)) => format!("SysPilot {version} est installé"),
        (Language::French, None) => "La mise à jour est installée".to_owned(),
    }
}

/// Failure headline: the update did not complete.
pub fn failed_headline(language: Language) -> &'static str {
    language.pick(Text {
        en: "The update didn't finish",
        pt_br: "A atualização não foi concluída",
        es: "La actualización no terminó",
        fr: "La mise à jour n'a pas abouti",
    })
}

/// Failure headline: the app could not be started after the update.
pub fn app_didnt_open_headline(language: Language) -> &'static str {
    language.pick(Text {
        en: "SysPilot didn't open",
        pt_br: "O SysPilot não abriu",
        es: "SysPilot no se abrió",
        fr: "SysPilot ne s'est pas ouvert",
    })
}

/// Failure headline: invalid command line handed to the companion.
pub fn cannot_follow_headline(language: Language) -> &'static str {
    language.pick(Text {
        en: "The update can't be followed",
        pt_br: "Não é possível acompanhar a atualização",
        es: "No se puede seguir la actualización",
        fr: "Impossible de suivre la mise à jour",
    })
}

/// Button label: reopen SysPilot.
pub fn open_app_button(language: Language) -> &'static str {
    language.pick(Text {
        en: "Open SysPilot",
        pt_br: "Abrir o SysPilot",
        es: "Abrir SysPilot",
        fr: "Ouvrir SysPilot",
    })
}

/// Button label: close the companion window.
pub fn close_button(language: Language) -> &'static str {
    language.pick(Text { en: "Close", pt_br: "Fechar", es: "Cerrar", fr: "Fermer" })
}

/// Screen-reader state suffix for a completed step.
pub fn mark_done(language: Language) -> &'static str {
    language.pick(Text { en: "done", pt_br: "concluído", es: "completado", fr: "terminé" })
}

/// Screen-reader state suffix for the active step.
pub fn mark_current(language: Language) -> &'static str {
    language.pick(Text { en: "in progress", pt_br: "em andamento", es: "en curso", fr: "en cours" })
}

/// Screen-reader state suffix for a step not yet started.
pub fn mark_pending(language: Language) -> &'static str {
    language.pick(Text {
        en: "not started",
        pt_br: "não iniciado",
        es: "sin empezar",
        fr: "pas commencé",
    })
}

/// Screen-reader state suffix for the step where the update failed.
pub fn mark_failed(language: Language) -> &'static str {
    language.pick(Text {
        en: "stopped here",
        pt_br: "parou aqui",
        es: "se detuvo aquí",
        fr: "arrêté ici",
    })
}

/// Screen-reader name of the progress bar.
pub fn progress_bar_name(language: Language) -> &'static str {
    language.pick(Text {
        en: "Update progress",
        pt_br: "Progresso da atualização",
        es: "Progreso de la actualización",
        fr: "Progression de la mise à jour",
    })
}

/// Failure reason: the update exceeded its time limit.
pub fn timed_out_reason(language: Language, minutes: u64, log: &str) -> String {
    match language {
        Language::English => format!(
            "The update didn't finish within {minutes} minutes. Windows Installer's log is {log}."
        ),
        Language::PortugueseBrazil => format!(
            "A atualização não foi concluída em {minutes} minutos. O log do Windows Installer é {log}."
        ),
        Language::Spanish => format!(
            "La actualización no terminó en {minutes} minutos. El registro de Windows Installer es {log}."
        ),
        Language::French => format!(
            "La mise à jour n'a pas abouti en {minutes}\u{a0}minutes. Le journal de Windows Installer est {log}."
        ),
    }
}

/// Failure reason: Windows Installer rolled back to the previous version.
pub fn rolled_back_reason(language: Language, log: &str) -> String {
    match language {
        Language::English => format!(
            "The update didn't install, and the version that was there runs again. \
             Windows Installer's log is {log}."
        ),
        Language::PortugueseBrazil => format!(
            "A atualização não foi instalada, e a versão anterior voltou a ser executada. \
             O log do Windows Installer é {log}."
        ),
        Language::Spanish => format!(
            "La actualización no se instaló y la versión anterior vuelve a ejecutarse. \
             El registro de Windows Installer es {log}."
        ),
        Language::French => format!(
            "La mise à jour ne s'est pas installée et la version précédente fonctionne à nouveau. \
             Le journal de Windows Installer est {log}."
        ),
    }
}

/// Failure reason: the service still reports an available update that never started.
pub fn not_started_reason(language: Language) -> &'static str {
    language.pick(Text {
        en: "The update wasn't started. Try \"Update now\" again.",
        pt_br: "A atualização não foi iniciada. Clique em \"Atualizar agora\" novamente.",
        es: "La actualización no se inició. Vuelve a seleccionar \"Actualizar ahora\".",
        fr: "La mise à jour n'a pas démarré. Cliquez de nouveau sur « Mettre à jour maintenant ».",
    })
}

/// Failure reason: this build does not self-update.
pub fn unavailable_reason(language: Language) -> &'static str {
    language.pick(Text {
        en: "This copy of SysPilot doesn't update itself. Install a release to get updates.",
        pt_br: "Esta cópia do SysPilot não se atualiza sozinha. Instale uma versão oficial para receber atualizações.",
        es: "Esta copia de SysPilot no se actualiza sola. Instala una versión publicada para recibir actualizaciones.",
        fr: "Cette copie de SysPilot ne se met pas à jour d'elle-même. Installez une version publiée pour recevoir les mises à jour.",
    })
}

/// Failure reason: Windows Installer finished, but the service never came back.
pub fn service_didnt_start_reason(language: Language, log: &str) -> String {
    match language {
        Language::English => format!(
            "Windows Installer is done, but the SysPilot service didn't start again. \
             Windows Installer's log is {log}."
        ),
        Language::PortugueseBrazil => format!(
            "O Windows Installer terminou, mas o serviço do SysPilot não iniciou novamente. \
             O log do Windows Installer é {log}."
        ),
        Language::Spanish => format!(
            "Windows Installer terminó, pero el servicio de SysPilot no volvió a iniciarse. \
             El registro de Windows Installer es {log}."
        ),
        Language::French => format!(
            "Windows Installer a terminé, mais le service SysPilot n'a pas redémarré. \
             Le journal de Windows Installer est {log}."
        ),
    }
}

/// Failure reason: the watcher thread stopped unexpectedly.
pub fn disconnected_reason(language: Language) -> &'static str {
    language.pick(Text {
        en: "The update couldn't be followed.",
        pt_br: "Não foi possível acompanhar a atualização.",
        es: "No se pudo seguir la actualización.",
        fr: "Impossible de suivre la mise à jour.",
    })
}

/// Failure reason: spawning the updated app executable failed.
pub fn app_spawn_failed_reason(language: Language, path: &str, error: &str) -> String {
    match language {
        Language::English => format!("{path} couldn't be started: {error}"),
        Language::PortugueseBrazil => format!("Não foi possível iniciar {path}: {error}"),
        Language::Spanish => format!("No se pudo iniciar {path}: {error}"),
        Language::French => format!("Impossible de démarrer {path}\u{a0}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_companion_string_is_non_empty_in_every_language() {
        for language in Language::ALL {
            for text in [
                title(language),
                footer_note(language),
                step_preparing(language),
                step_installing(language),
                step_restarting(language),
                failed_headline(language),
                app_didnt_open_headline(language),
                cannot_follow_headline(language),
                open_app_button(language),
                close_button(language),
                mark_done(language),
                mark_current(language),
                mark_pending(language),
                mark_failed(language),
                progress_bar_name(language),
                not_started_reason(language),
                unavailable_reason(language),
                disconnected_reason(language),
            ] {
                assert!(!text.is_empty(), "({language:?}): expected non-empty string");
            }
            for (what, text, part) in [
                ("updating headline", updating_headline(language, Some("0.6.0")), "0.6.0"),
                ("done headline", done_headline(language, Some("0.6.0")), "0.6.0"),
                ("timed out minutes", timed_out_reason(language, 30, "C:\\log"), "30"),
                ("timed out log", timed_out_reason(language, 30, "C:\\log"), "C:\\log"),
                ("rolled back log", rolled_back_reason(language, "C:\\log"), "C:\\log"),
                ("service log", service_didnt_start_reason(language, "C:\\log"), "C:\\log"),
                ("spawn error", app_spawn_failed_reason(language, "a.exe", "denied"), "denied"),
            ] {
                assert!(
                    text.contains(part),
                    "({language:?} {what}): expected text with {part:?} | received: {text:?}"
                );
            }
            for (what, text) in [
                ("updating headline", updating_headline(language, None)),
                ("done headline", done_headline(language, None)),
            ] {
                assert!(!text.is_empty(), "({language:?} {what}): expected text | received: none");
            }
        }
    }
}
