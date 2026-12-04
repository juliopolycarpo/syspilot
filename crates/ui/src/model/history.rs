//! History lines in the app's language. The service sends what happened
//! beyond a line's kind as a [`HistoryNote`]; the line's `detail` is then
//! technical (a registry value, a power setting, an error), and stays as it
//! is. A line without a note is shown as the service wrote it: its detail
//! says it all, or it was saved before notes existed.

use syspilot_proto::message::{HistoryEvent, HistoryNote};
use syspilot_text::{Language, Text};

use super::{failure_text, sentence, system_error_text};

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
                    "The saved original settings couldn't be read, so earlier changes can't be reverted automatically. The file was kept as {kept}."
                ),
                Language::PortugueseBrazil => format!(
                    "Não foi possível ler as configurações originais salvas, então as alterações anteriores não podem ser revertidas automaticamente. O arquivo foi guardado como {kept}."
                ),
                Language::Spanish => format!(
                    "No se pudo leer la configuración original guardada, así que los cambios anteriores no se pueden revertir automáticamente. El archivo se guardó como {kept}."
                ),
                Language::French => format!(
                    "Les paramètres d'origine enregistrés n'ont pas pu être lus, les modifications précédentes ne peuvent donc pas être annulées automatiquement. Le fichier a été conservé sous le nom {kept}."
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
                    "Se deja como está por ahora: otra entrada activada establece la misma configuración de otra forma. El valor original vuelve cuando esa entrada se desactive."
                }
                (Language::Spanish, false) => {
                    "Se deja como está por ahora: otra entrada activada también establece la misma configuración. El valor original vuelve cuando esa entrada se desactive."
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
                en: "Couldn't revert this: the plan already had this value when SysPilot first saw it, so its own value is unknown. It keeps whatever it holds now.",
                pt_br: "Não foi possível reverter isto: o plano já tinha este valor quando o SysPilot o viu pela primeira vez, então o valor original dele é desconhecido. Ele mantém o que tem agora.",
                es: "No se pudo revertir: el plan ya tenía este valor cuando SysPilot lo vio por primera vez, así que se desconoce su valor propio. Conserva el que tiene ahora.",
                fr: "Impossible d'annuler ce paramètre\u{a0}: le mode avait déjà cette valeur quand SysPilot l'a vu pour la première fois, sa propre valeur est donc inconnue. Il garde celle qu'il a maintenant.",
            }),
            detail,
        ),
        HistoryNote::NotReverted { error } => {
            let lead = language.pick(Text {
                en: "Couldn't revert this, and it's tried again:",
                pt_br: "Não foi possível reverter isto, e uma nova tentativa será feita:",
                es: "No se pudo revertir, y se volverá a intentar:",
                fr: "Impossible d'annuler ce paramètre, une nouvelle tentative aura lieu\u{a0}:",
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
    }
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
