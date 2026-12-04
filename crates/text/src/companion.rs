//! Localized strings for the update companion (`syspilot-companion`).

use crate::Language;

/// Window and task dialog title.
pub fn title(language: Language) -> &'static str {
    match language {
        Language::English => "SysPilot update",
        Language::PortugueseBrazil => "Atualização do SysPilot",
    }
}

/// Footer note while an update runs.
pub fn footer_note(language: Language) -> &'static str {
    match language {
        Language::English => {
            "SysPilot opens again by itself when the update is done, unless this window is closed first. Closing it doesn't stop the update."
        }
        Language::PortugueseBrazil => {
            "O SysPilot abre sozinho quando a atualização terminar, a menos que esta janela seja fechada antes. Fechá-la não interrompe a atualização."
        }
    }
}

/// Step label: downloading and verifying the package.
pub fn step_preparing(language: Language) -> &'static str {
    match language {
        Language::English => "Download and check the new version",
        Language::PortugueseBrazil => "Baixar e verificar a nova versão",
    }
}

/// Step label: Windows Installer replacing the files.
pub fn step_installing(language: Language) -> &'static str {
    match language {
        Language::English => "Install it",
        Language::PortugueseBrazil => "Instalar",
    }
}

/// Step label: restarting the service and reopening the app.
pub fn step_restarting(language: Language) -> &'static str {
    match language {
        Language::English => "Start SysPilot again",
        Language::PortugueseBrazil => "Iniciar o SysPilot novamente",
    }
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
    }
}

/// Failure headline: the update did not complete.
pub fn failed_headline(language: Language) -> &'static str {
    match language {
        Language::English => "The update didn't finish",
        Language::PortugueseBrazil => "A atualização não foi concluída",
    }
}

/// Failure headline: the app could not be started after the update.
pub fn app_didnt_open_headline(language: Language) -> &'static str {
    match language {
        Language::English => "SysPilot didn't open",
        Language::PortugueseBrazil => "O SysPilot não abriu",
    }
}

/// Failure headline: invalid command line handed to the companion.
pub fn cannot_follow_headline(language: Language) -> &'static str {
    match language {
        Language::English => "The update can't be followed",
        Language::PortugueseBrazil => "Não é possível acompanhar a atualização",
    }
}

/// Button label: reopen SysPilot.
pub fn open_app_button(language: Language) -> &'static str {
    match language {
        Language::English => "Open SysPilot",
        Language::PortugueseBrazil => "Abrir o SysPilot",
    }
}

/// Button label: close the companion window.
pub fn close_button(language: Language) -> &'static str {
    match language {
        Language::English => "Close",
        Language::PortugueseBrazil => "Fechar",
    }
}

/// Screen-reader state suffix for a completed step.
pub fn mark_done(language: Language) -> &'static str {
    match language {
        Language::English => "done",
        Language::PortugueseBrazil => "concluído",
    }
}

/// Screen-reader state suffix for the active step.
pub fn mark_current(language: Language) -> &'static str {
    match language {
        Language::English => "in progress",
        Language::PortugueseBrazil => "em andamento",
    }
}

/// Screen-reader state suffix for a step not yet started.
pub fn mark_pending(language: Language) -> &'static str {
    match language {
        Language::English => "not started",
        Language::PortugueseBrazil => "não iniciado",
    }
}

/// Screen-reader state suffix for the step where the update failed.
pub fn mark_failed(language: Language) -> &'static str {
    match language {
        Language::English => "stopped here",
        Language::PortugueseBrazil => "parou aqui",
    }
}

/// Screen-reader name of the progress bar.
pub fn progress_bar_name(language: Language) -> &'static str {
    match language {
        Language::English => "Update progress",
        Language::PortugueseBrazil => "Progresso da atualização",
    }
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
    }
}

/// Failure reason: the service still reports an available update that never started.
pub fn not_started_reason(language: Language) -> &'static str {
    match language {
        Language::English => "The update wasn't started. Try \"Update now\" again.",
        Language::PortugueseBrazil => {
            "A atualização não foi iniciada. Tente \"Atualizar agora\" novamente."
        }
    }
}

/// Failure reason: this build does not self-update.
pub fn unavailable_reason(language: Language) -> &'static str {
    match language {
        Language::English => {
            "This copy of SysPilot doesn't update itself. Install a release to get updates."
        }
        Language::PortugueseBrazil => {
            "Esta cópia do SysPilot não se atualiza sozinha. Instale uma versão oficial para receber atualizações."
        }
    }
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
    }
}

/// Failure reason: the watcher thread stopped unexpectedly.
pub fn disconnected_reason(language: Language) -> &'static str {
    match language {
        Language::English => "The update couldn't be followed.",
        Language::PortugueseBrazil => "Não foi possível acompanhar a atualização.",
    }
}

/// Failure reason: spawning the updated app executable failed.
pub fn app_spawn_failed_reason(language: Language, path: &str, error: &str) -> String {
    match language {
        Language::English => format!("{path} couldn't be started: {error}"),
        Language::PortugueseBrazil => format!("Não foi possível iniciar {path}: {error}"),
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
