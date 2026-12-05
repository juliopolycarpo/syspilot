//! History lines in the app's language. The service sends what happened
//! beyond a line's kind as a [`HistoryNote`]; the line's `detail` is then
//! technical (a registry value, a power setting, an error), and stays as it
//! is. A line without a note is shown as the service wrote it: its detail
//! says it all, or it was saved before notes existed.

use syspilot_proto::message::{HistoryCause, HistoryEvent, HistoryNote};
use syspilot_proto::power::{PlanCount, PlanRef, PowerPart, SwitchState};
use syspilot_text::format::list;
use syspilot_text::{Language, Text};

use super::power::{held_back_text, plan_name, problem_lines};
use super::region::{
    clock_problem_text, held_back_text as region_held_back_text, problems_text, time_part_name,
    user_part_name,
};
use super::{
    failure_text, sentence, system_error_text, tuning_contested_text, tuning_held_moved_text,
    tuning_held_text,
};

/// What the History page says under a line's title and badge.
pub fn history_line_text(event: &HistoryEvent, language: Language) -> String {
    let detail = event.detail.trim();
    let Some(note) = &event.note else { return detail.to_owned() };
    match note {
        HistoryNote::HistorySetAside { kept } => {
            let lead = match language {
                Language::English => format!(
                    "The saved history couldn't be read, so it starts empty. The file was kept as {kept}."
                ),
                Language::PortugueseBrazil => format!(
                    "Não foi possível ler o histórico salvo, então ele recomeça vazio. O arquivo foi guardado como {kept}."
                ),
                Language::Spanish => format!(
                    "No se pudo leer el historial guardado, así que empieza vacío. El archivo se guardó como {kept}."
                ),
                Language::French => format!(
                    "L'historique enregistré n'a pas pu être lu, il repart donc à vide. Le fichier a été conservé sous le nom {kept}."
                ),
            };
            with_detail(lead, detail)
        }
        HistoryNote::HistoryHeld => with_detail(
            language.pick(Text {
                en: "The saved history couldn't be read, so new lines are kept in memory until it can be. The file is left as it is.",
                pt_br: "Não foi possível ler o histórico salvo, então as novas linhas ficam na memória até que seja possível. O arquivo continua como está.",
                es: "No se pudo leer el historial guardado, así que las líneas nuevas se guardan en memoria hasta que se pueda. El archivo queda como está.",
                fr: "L'historique enregistré n'a pas pu être lu, les nouvelles lignes restent donc en mémoire en attendant. Le fichier reste tel quel.",
            }),
            detail,
        ),
        HistoryNote::OriginalsSetAside { kept } => {
            let lead = match language {
                Language::English => format!(
                    "The saved original settings couldn't be read, so earlier changes can't be put back automatically. The file was kept as {kept}."
                ),
                Language::PortugueseBrazil => format!(
                    "Não foi possível ler as configurações originais salvas, então as alterações anteriores não podem ser restauradas automaticamente. O arquivo foi guardado como {kept}."
                ),
                Language::Spanish => format!(
                    "No se pudo leer la configuración original guardada, así que los cambios anteriores no se pueden restaurar automáticamente. El archivo se guardó como {kept}."
                ),
                Language::French => format!(
                    "Les paramètres d'origine enregistrés n'ont pas pu être lus, les modifications précédentes ne peuvent donc pas être rétablies automatiquement. Le fichier a été conservé sous le nom {kept}."
                ),
            };
            with_detail(lead, detail)
        }
        HistoryNote::OriginalsHeld => with_detail(
            language.pick(Text {
                en: "The saved original settings couldn't be read, so nothing is changed until they can be. The file is left as it is.",
                pt_br: "Não foi possível ler as configurações originais salvas, então nada é alterado até que seja possível. O arquivo continua como está.",
                es: "No se pudo leer la configuración original guardada, así que no se cambia nada hasta que se pueda. El archivo queda como está.",
                fr: "Les paramètres d'origine enregistrés n'ont pas pu être lus, rien n'est donc modifié en attendant. Le fichier reste tel quel.",
            }),
            detail,
        ),
        HistoryNote::NotSetAgain { error } => {
            let lead = language.pick(Text {
                en: "Couldn't set this again:",
                pt_br: "Não foi possível definir isto novamente:",
                es: "No se pudo volver a establecer:",
                fr: "Impossible de redéfinir ce paramètre\u{a0}:",
            });
            format!("{lead} {detail}. {}", sentence(error))
        }
        HistoryNote::LeftForOther { another_way } => {
            let lead = match (language, another_way) {
                (Language::English, true) => {
                    "Left as it is for now: another entry that is on sets the same setting another way. The original is put back when that entry is off."
                }
                (Language::English, false) => {
                    "Left as it is for now: another entry that is on sets the same setting too. The original is put back when that entry is off."
                }
                (Language::PortugueseBrazil, true) => {
                    "Mantido como está por enquanto: outro item ativado define a mesma configuração de outra forma. O valor original volta quando esse item for desativado."
                }
                (Language::PortugueseBrazil, false) => {
                    "Mantido como está por enquanto: outro item ativado também define a mesma configuração. O valor original volta quando esse item for desativado."
                }
                (Language::Spanish, true) => {
                    "Se deja como está por ahora: otra entrada activada establece la misma configuración de otra forma. El valor original se restaura cuando esa entrada se desactive."
                }
                (Language::Spanish, false) => {
                    "Se deja como está por ahora: otra entrada activada también establece la misma configuración. El valor original se restaura cuando esa entrada se desactive."
                }
                (Language::French, true) => {
                    "Laissé tel quel pour l'instant\u{a0}: une autre entrée activée définit le même paramètre autrement. La valeur d'origine sera rétablie quand cette entrée sera désactivée."
                }
                (Language::French, false) => {
                    "Laissé tel quel pour l'instant\u{a0}: une autre entrée activée définit aussi le même paramètre. La valeur d'origine sera rétablie quand cette entrée sera désactivée."
                }
            };
            with_detail(lead, detail)
        }
        HistoryNote::OriginalUnknown => with_detail(
            language.pick(Text {
                en: "Couldn't put this back: the plan already had this value when SysPilot first saw it, so its own value is unknown. It keeps whatever it holds now.",
                pt_br: "Não foi possível restaurar isto: o plano já tinha este valor quando o SysPilot o viu pela primeira vez, então o valor original dele é desconhecido. Ele mantém o que tem agora.",
                es: "No se pudo restaurar: el plan ya tenía este valor cuando SysPilot lo vio por primera vez, así que se desconoce su valor propio. Conserva el que tiene ahora.",
                fr: "Impossible de rétablir ce paramètre\u{a0}: le mode avait déjà cette valeur quand SysPilot l'a vu pour la première fois, sa propre valeur est donc inconnue. Il garde celle qu'il a maintenant.",
            }),
            detail,
        ),
        HistoryNote::NotReverted { error } => {
            let lead = language.pick(Text {
                en: "Couldn't put this back. SysPilot tries again:",
                pt_br: "Não foi possível restaurar isto. O SysPilot tentará novamente:",
                es: "No se pudo restaurar. SysPilot lo volverá a intentar:",
                fr: "Impossible de rétablir ce paramètre. SysPilot réessaiera\u{a0}:",
            });
            format!("{lead} {detail}. {}", sentence(error))
        }
        HistoryNote::Contested { value, retry_secs } => {
            let lead = match language {
                Language::English => format!(
                    "Another program keeps changing this to {value}. SysPilot tries again in {retry_secs} s:"
                ),
                Language::PortugueseBrazil => format!(
                    "Outro programa continua mudando isto para {value}. O SysPilot tenta de novo em {retry_secs} s:"
                ),
                Language::Spanish => format!(
                    "Otro programa sigue cambiando esto a {value}. SysPilot lo vuelve a intentar en {retry_secs} s:"
                ),
                Language::French => format!(
                    "Un autre programme remet sans cesse ce paramètre à {value}. SysPilot réessaie dans {retry_secs}\u{a0}s\u{a0}:"
                ),
            };
            format!("{lead} {detail}")
        }
        HistoryNote::Replaced { was } => match language {
            Language::English => format!("{detail} (was {was})"),
            Language::PortugueseBrazil => format!("{detail} (antes: {was})"),
            Language::Spanish => format!("{detail} (antes: {was})"),
            Language::French => format!("{detail} (avant\u{a0}: {was})"),
        },
        HistoryNote::NotEnforceable(error) => {
            format!("{detail}. {}", system_error_text(error, language))
        }
        HistoryNote::Failed(failure) => format!("{detail}. {}", failure_text(failure, language)),
        HistoryNote::PowerProblems(problems) => {
            problem_lines(problems, language).unwrap_or_default()
        }
        HistoryNote::PowerHeldBack => held_back_text(language).to_owned(),
        HistoryNote::PowerPutBack { plan_in_use, settings, switches, cause } => {
            put_back_text(plan_in_use.as_ref(), settings, switches, *cause, language)
        }
        HistoryNote::PowerSwitched { plan, on_battery } => {
            let plan = plan_name(plan, language);
            match (language, on_battery) {
                (Language::English, true) => {
                    format!("Switched to {plan} because the PC is on battery.")
                }
                (Language::English, false) => {
                    format!("Switched to {plan} because the PC is plugged in.")
                }
                (Language::PortugueseBrazil, true) => {
                    format!("O SysPilot mudou para {plan} porque o PC está na bateria.")
                }
                (Language::PortugueseBrazil, false) => {
                    format!("O SysPilot mudou para {plan} porque o PC está ligado na tomada.")
                }
                (Language::Spanish, true) => {
                    format!("Se cambió a {plan} porque el PC funciona con batería.")
                }
                (Language::Spanish, false) => {
                    format!("Se cambió a {plan} porque el PC está conectado.")
                }
                (Language::French, true) => {
                    format!("Passage à {plan}, car le PC est sur batterie.")
                }
                (Language::French, false) => {
                    format!("Passage à {plan}, car le PC est branché sur secteur.")
                }
            }
        }
        HistoryNote::RegionProblems(problems) => {
            problems_text(problems, language).unwrap_or_default()
        }
        HistoryNote::RegionHeldBack => region_held_back_text(language).to_owned(),
        HistoryNote::RegionPutBack { time, user, cause } => {
            let parts: Vec<&str> = time
                .iter()
                .map(|part| time_part_name(*part, language))
                .chain(user.iter().map(|part| user_part_name(*part, language)))
                .collect();
            restored_text(&list(language, &parts), *cause, language)
        }
        HistoryNote::ClockSynced { cause } => {
            let cause = cause_text(*cause, language);
            match language {
                Language::English => format!("Synced the clock with the internet {cause}."),
                Language::PortugueseBrazil => {
                    format!("O SysPilot sincronizou o relógio com a internet {cause}.")
                }
                Language::Spanish => format!("SysPilot sincronizó el reloj con internet {cause}."),
                Language::French => {
                    format!("SysPilot a synchronisé l'horloge avec Internet {cause}.")
                }
            }
        }
        HistoryNote::ClockNotSynced(failure) => clock_problem_text(failure, language),
        HistoryNote::TuningSetAgain { count, cause } => {
            let cause = cause_text(*cause, language);
            let one = *count == 1;
            match language {
                Language::English => {
                    format!("Set {count} {} again {cause}.", if one { "value" } else { "values" })
                }
                Language::PortugueseBrazil => format!(
                    "O SysPilot definiu {count} {} novamente {cause}.",
                    if one { "valor" } else { "valores" }
                ),
                Language::Spanish => format!(
                    "SysPilot volvió a establecer {count} {} {cause}.",
                    if one { "valor" } else { "valores" }
                ),
                Language::French => format!(
                    "SysPilot a redéfini {count} {} {cause}.",
                    if one { "valeur" } else { "valeurs" }
                ),
            }
        }
        HistoryNote::TuningNotSet => {
            let lead = language.pick(Text {
                en: "The values couldn't be set.",
                pt_br: "Não foi possível definir os valores.",
                es: "No se pudieron establecer los valores.",
                fr: "Les valeurs n'ont pas pu être définies.",
            });
            with_detail(lead, detail)
        }
        HistoryNote::TuningDefaultsNotPutBack => {
            let lead = language.pick(Text {
                en: "The defaults couldn't be put back.",
                pt_br: "Não foi possível restaurar os valores padrão.",
                es: "No se pudieron restaurar los valores predeterminados.",
                fr: "Les valeurs par défaut n'ont pas pu être rétablies.",
            });
            with_detail(lead, detail)
        }
        HistoryNote::TuningContested => tuning_contested_text(language).to_owned(),
        HistoryNote::TuningHeld => tuning_held_text(language).to_owned(),
        HistoryNote::TuningHeldMoved => tuning_held_moved_text(language).to_owned(),
        HistoryNote::MmAgentProblems(problems) => {
            syspilot_text::mmagent::problems_text(problems, language).unwrap_or_default()
        }
        HistoryNote::MmAgentHeldBack => {
            syspilot_text::mmagent::held_back_text(language).to_owned()
        }
        HistoryNote::MmAgentPutBack { parts, cause } => {
            let names: Vec<&str> = parts
                .iter()
                .map(|part| syspilot_text::mmagent::part_name(*part, language))
                .collect();
            restored_text(&list(language, &names), *cause, language)
        }
    }
}

/// Why settings were put back on their own, as the end of a sentence in
/// `language`.
pub fn cause_text(cause: HistoryCause, language: Language) -> &'static str {
    language.pick(match cause {
        HistoryCause::Restart => Text {
            en: "after a restart",
            pt_br: "depois de uma reinicialização",
            es: "tras un reinicio",
            fr: "après un redémarrage",
        },
        HistoryCause::Wake => Text {
            en: "after the PC woke up",
            pt_br: "depois que o PC saiu da suspensão",
            es: "tras reanudarse el PC",
            fr: "après la sortie de veille du PC",
        },
        HistoryCause::SignIn => Text {
            en: "after someone signed in",
            pt_br: "depois que alguém entrou na conta",
            es: "después de que alguien iniciara sesión",
            fr: "après l'ouverture d'une session",
        },
        // Without a pronoun: the line may be about settings or values, and
        // Portuguese and Spanish give them different genders.
        HistoryCause::ChangedElsewhere => Text {
            en: "after something else made a change",
            pt_br: "depois de uma alteração externa",
            es: "tras un cambio externo",
            fr: "après une modification extérieure",
        },
    })
}

/// The line for power options put back: what, then why when it wasn't the
/// user who asked.
fn put_back_text(
    plan_in_use: Option<&PlanRef>,
    settings: &[PlanCount],
    switches: &[SwitchState],
    cause: Option<HistoryCause>,
    language: Language,
) -> String {
    let mut parts = Vec::new();
    if let Some(plan) = plan_in_use {
        let plan = plan_name(plan, language);
        parts.push(match language {
            Language::English => format!("{plan} as the plan in use"),
            Language::PortugueseBrazil => format!("{plan} como plano de energia em uso"),
            Language::Spanish => format!("{plan} como plan de energía en uso"),
            Language::French => format!("{plan} comme mode de gestion de l'alimentation utilisé"),
        });
    }
    for PlanCount { plan, count } in settings {
        let plan = plan_name(plan, language);
        let one = *count == 1;
        parts.push(match language {
            Language::English => {
                format!("{count} {} of {plan}", if one { "setting" } else { "settings" })
            }
            Language::PortugueseBrazil => {
                format!("{count} {} de {plan}", if one { "configuração" } else { "configurações" })
            }
            Language::Spanish => format!(
                "{count} {} de {plan}",
                if one { "configuración" } else { "configuraciones" }
            ),
            Language::French => {
                format!("{count} {} de {plan}", if one { "paramètre" } else { "paramètres" })
            }
        });
    }
    parts.extend(switches.iter().map(|switch| switch_text(*switch, language).to_owned()));
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    restored_text(&list(language, &parts), cause, language)
}

/// "Put back {what}", then why when it wasn't the user who asked.
fn restored_text(what: &str, cause: Option<HistoryCause>, language: Language) -> String {
    let cause = cause.map(|cause| format!(" {}", cause_text(cause, language))).unwrap_or_default();
    match language {
        Language::English => format!("Put back {what}{cause}."),
        Language::PortugueseBrazil => format!("O SysPilot restaurou {what}{cause}."),
        Language::Spanish => format!("SysPilot restauró {what}{cause}."),
        Language::French => format!("SysPilot a rétabli {what}{cause}."),
    }
}

fn switch_text(switch: SwitchState, language: Language) -> &'static str {
    language.pick(match (switch.part, switch.on) {
        (PowerPart::FastStartup, true) => Text {
            en: "fast startup on",
            pt_br: "a inicialização rápida ativada",
            es: "el inicio rápido activado",
            fr: "le démarrage rapide activé",
        },
        (PowerPart::FastStartup, false) => Text {
            en: "fast startup off",
            pt_br: "a inicialização rápida desativada",
            es: "el inicio rápido desactivado",
            fr: "le démarrage rapide désactivé",
        },
        (_, true) => Text {
            en: "hibernation on",
            pt_br: "a hibernação ativada",
            es: "la hibernación activada",
            fr: "la veille prolongée activée",
        },
        (_, false) => Text {
            en: "hibernation off",
            pt_br: "a hibernação desativada",
            es: "la hibernación desactivada",
            fr: "la veille prolongée désactivée",
        },
    })
}

/// `lead`, then the technical `detail` as a sentence of its own when there
/// is one.
fn with_detail(lead: impl Into<String>, detail: &str) -> String {
    let lead = lead.into();
    if detail.is_empty() { lead } else { format!("{lead} {}", sentence(detail)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_proto::message::{Failure, HistoryKind, SystemError, SystemErrorKind};

    const VALUE: &str = r"HKLM\SOFTWARE\Policies\X\Value = dword:1";

    fn event(detail: &str, note: Option<HistoryNote>) -> HistoryEvent {
        HistoryEvent {
            unix_secs: 1,
            id: "privacy.x".into(),
            kind: HistoryKind::Failed,
            detail: detail.into(),
            note,
        }
    }

    fn every_note() -> Vec<HistoryNote> {
        vec![
            HistoryNote::HistorySetAside { kept: "history.rejected.toml".into() },
            HistoryNote::HistoryHeld,
            HistoryNote::OriginalsSetAside { kept: "applied.rejected.toml".into() },
            HistoryNote::OriginalsHeld,
            HistoryNote::NotSetAgain { error: "access denied".into() },
            HistoryNote::LeftForOther { another_way: true },
            HistoryNote::LeftForOther { another_way: false },
            HistoryNote::OriginalUnknown,
            HistoryNote::NotReverted { error: "access denied".into() },
            HistoryNote::Contested { value: "dword:3".into(), retry_secs: 60 },
            HistoryNote::Replaced { was: "dword:3".into() },
            HistoryNote::NotEnforceable(SystemError {
                context: "write".into(),
                kind: SystemErrorKind::AccessDenied,
                code: 0,
            }),
            HistoryNote::Failed(Failure::OriginalNotSaved { error: "disk full".into() }),
        ]
    }

    #[test]
    fn every_note_is_worded_in_each_language_with_the_technical_detail() {
        // The English sentences' own words, which no other language uses.
        let english = ["couldn't", "Couldn't", "Left as", "keeps changing", "(was "];
        for language in Language::ALL {
            for note in every_note() {
                let text = history_line_text(&event(VALUE, Some(note.clone())), language);
                assert!(
                    text.contains(VALUE),
                    "({language:?} {note:?}): expected the value it is about | received: {text:?}"
                );
                if language != Language::English {
                    for word in english {
                        assert!(
                            !text.contains(word),
                            "({language:?} {note:?}): expected no English {word:?} | received: {text:?}"
                        );
                    }
                }
            }
        }
    }

    /// "After something else changed it" ends lines about power settings,
    /// time settings and tuning values, one or several, of either gender,
    /// and a clock sync, which names nothing changed: it takes no pronoun.
    /// Regression test: English said "them" and French "leur" after "the
    /// time zone" or "1 value".
    #[test]
    fn the_cause_changed_elsewhere_takes_no_gendered_pronoun() {
        for language in Language::ALL {
            let text = cause_text(HistoryCause::ChangedElsewhere, language);
            for pronoun in [" as ", " os ", " los ", " las ", " them ", " it ", " leur "] {
                assert!(
                    !format!(" {text} ").contains(pronoun),
                    "({language:?}): expected no gendered pronoun {pronoun:?} | received: {text:?}"
                );
            }
        }
    }

    #[test]
    fn power_lines_are_worded_in_each_language() {
        let balanced = PlanRef { guid: "{b}".into(), name: Some("Balanced".into()) };
        let put_back = HistoryNote::PowerPutBack {
            plan_in_use: None,
            settings: vec![PlanCount { plan: balanced.clone(), count: 2 }],
            switches: vec![SwitchState { part: PowerPart::Hibernation, on: true }],
            cause: Some(HistoryCause::Restart),
        };
        let line = |note: &HistoryNote, language| {
            history_line_text(&event("", Some(note.clone())), language)
        };
        assert_eq!(
            line(&put_back, Language::PortugueseBrazil),
            "O SysPilot restaurou 2 configurações de \"Balanced\" e a hibernação ativada depois de uma reinicialização."
        );
        assert_eq!(
            line(&put_back, Language::English),
            "Put back 2 settings of \"Balanced\" and hibernation on after a restart."
        );
        let switched = HistoryNote::PowerSwitched { plan: balanced, on_battery: true };
        assert_eq!(
            line(&switched, Language::French),
            "Passage à «\u{a0}Balanced\u{a0}», car le PC est sur batterie."
        );
        for language in Language::ALL {
            for note in [&put_back, &switched, &HistoryNote::PowerHeldBack] {
                let text = line(note, language);
                if language != Language::English {
                    for word in ["Put back", "Switched", "kept changing", "after a"] {
                        assert!(
                            !text.contains(word),
                            "({language:?} {note:?}): expected no English {word:?} | received: {text:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn memory_management_lines_are_worded_in_each_language() {
        use syspilot_proto::mmagent::{MmAgentFailure, MmAgentPart, MmAgentProblem};
        let put_back = HistoryNote::MmAgentPutBack {
            parts: vec![MmAgentPart::MemoryCompression, MmAgentPart::PageCombining],
            cause: Some(HistoryCause::Wake),
        };
        let line = |note: &HistoryNote, language| {
            history_line_text(&event("", Some(note.clone())), language)
        };
        let english = line(&put_back, Language::English);
        assert!(
            english.starts_with("Put back memory compression and page combining "),
            "(English put back): expected both names in a list | received: {english:?}"
        );
        let portuguese = line(&put_back, Language::PortugueseBrazil);
        assert!(
            portuguese.starts_with(
                "O SysPilot restaurou a compactação de memória e a combinação de páginas "
            ),
            "(Portuguese put back): expected the names with their articles | received: {portuguese:?}"
        );
        let failed = HistoryNote::MmAgentProblems(vec![MmAgentProblem::ApplyFailed(
            MmAgentFailure::ExitCode(1),
        )]);
        for language in Language::ALL {
            for note in [&put_back, &failed, &HistoryNote::MmAgentHeldBack] {
                let text = line(note, language);
                assert!(!text.is_empty(), "({language:?} {note:?}): expected a sentence");
                if language != Language::English {
                    for word in ["Put back", "Couldn't", "kept changing"] {
                        assert!(
                            !text.contains(word),
                            "({language:?} {note:?}): expected no English {word:?} | received: {text:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn time_and_language_lines_are_worded_in_each_language() {
        use syspilot_proto::region::{JobFailure, TimePart, UserPart};
        let put_back = HistoryNote::RegionPutBack {
            time: vec![TimePart::TimeZone],
            user: vec![UserPart::Format],
            cause: Some(HistoryCause::SignIn),
        };
        let line = |note: &HistoryNote, language| {
            history_line_text(&event("", Some(note.clone())), language)
        };
        assert_eq!(
            line(&put_back, Language::Spanish),
            "SysPilot restauró la zona horaria y el formato regional después de que alguien iniciara sesión."
        );
        let synced = HistoryNote::ClockSynced { cause: HistoryCause::Restart };
        assert_eq!(
            line(&synced, Language::PortugueseBrazil),
            "O SysPilot sincronizou o relógio com a internet depois de uma reinicialização."
        );
        let failed = HistoryNote::ClockNotSynced(JobFailure::NoTimeServer);
        for language in Language::ALL {
            for note in [&put_back, &synced, &failed, &HistoryNote::RegionHeldBack] {
                let text = line(note, language);
                assert!(!text.is_empty(), "({language:?} {note:?}): expected a sentence");
                if language != Language::English {
                    for word in ["Put back", "Synced", "couldn't", "kept changing"] {
                        assert!(
                            !text.contains(word),
                            "({language:?} {note:?}): expected no English {word:?} | received: {text:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn tuning_lines_are_worded_in_each_language() {
        let set_again = HistoryNote::TuningSetAgain { count: 1, cause: HistoryCause::Wake };
        let line = |note: &HistoryNote, detail: &str, language| {
            history_line_text(&event(detail, Some(note.clone())), language)
        };
        assert_eq!(
            line(&set_again, "", Language::French),
            "SysPilot a redéfini 1 valeur après la sortie de veille du PC."
        );
        let refusal = "(driver): expected ADL_OK (0) | received: -1";
        let not_set = line(&HistoryNote::TuningNotSet, refusal, Language::PortugueseBrazil);
        assert!(
            not_set.starts_with("Não foi possível definir os valores.")
                && not_set.contains(refusal),
            "(refused apply): expected the translated lead, then the driver's words | received: {not_set:?}"
        );
        for language in Language::ALL {
            for note in [
                &set_again,
                &HistoryNote::TuningNotSet,
                &HistoryNote::TuningDefaultsNotPutBack,
                &HistoryNote::TuningContested,
                &HistoryNote::TuningHeld,
                &HistoryNote::TuningHeldMoved,
            ] {
                let text = line(note, "", language);
                assert!(!text.is_empty(), "({language:?} {note:?}): expected a sentence");
                if language != Language::English {
                    for word in ["values", "couldn't", "SysPilot stopped", "hasn't set"] {
                        assert!(
                            !text.contains(word),
                            "({language:?} {note:?}): expected no English {word:?} | received: {text:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_line_without_a_note_is_shown_as_the_service_wrote_it() {
        let saved = "The saved history couldn't be read, so it starts empty.";
        assert_eq!(history_line_text(&event(saved, None), Language::French), saved);
    }

    #[test]
    fn a_contested_line_says_the_value_and_when_it_is_tried_again() {
        let note = HistoryNote::Contested { value: "dword:3".into(), retry_secs: 120 };
        assert_eq!(
            history_line_text(&event(VALUE, Some(note)), Language::PortugueseBrazil),
            format!(
                "Outro programa continua mudando isto para dword:3. O SysPilot tenta de novo em 120 s: {VALUE}"
            )
        );
    }
}
