//! Localized wording for memory management (`MMAgent`) parts and the
//! held-back state. The app words the problems itself, with Windows' own
//! words for an error (`crates/ui/src/model/mmagent.rs`).

use syspilot_proto::mmagent::MmAgentPart;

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

/// Plain-language name of one `MMAgent` setting, for history lines, in the
/// page's words. It goes mid-sentence ("Put back memory compression"), so
/// it is lower case, and the other languages give it its article, as the
/// time and language and power lines do.
pub fn part_name(part: MmAgentPart, language: Language) -> &'static str {
    match part {
        MmAgentPart::ApplicationLaunchPrefetching => language.pick(Text {
            en: "application launch prefetching",
            pt_br: "o pré-carregamento de inicialização de aplicativos",
            es: "la precarga de inicio de aplicaciones",
            fr: "le préchargement au lancement des applications",
        }),
        MmAgentPart::ApplicationPreLaunch => language.pick(Text {
            en: "application prelaunch",
            pt_br: "a pré-inicialização de aplicativos",
            es: "el preinicio de aplicaciones",
            fr: "le prélancement des applications",
        }),
        MmAgentPart::MemoryCompression => language.pick(Text {
            en: "memory compression",
            pt_br: "a compactação de memória",
            es: "la compresión de memoria",
            fr: "la compression de la mémoire",
        }),
        MmAgentPart::OperationApi => language.pick(Text {
            en: "operation recorder",
            pt_br: "o gravador de operações",
            es: "el grabador de operaciones",
            fr: "l'enregistreur d'opérations",
        }),
        MmAgentPart::PageCombining => language.pick(Text {
            en: "page combining",
            pt_br: "a combinação de páginas",
            es: "la combinación de páginas",
            fr: "la combinaison de pages",
        }),
        MmAgentPart::MaxOperationApiFiles => language.pick(Text {
            en: "maximum operation recorder files",
            pt_br: "o máximo de arquivos do gravador de operações",
            es: "el máximo de archivos del grabador de operaciones",
            fr: "le nombre maximal de fichiers d'enregistrement",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARTS: [MmAgentPart; 6] = [
        MmAgentPart::ApplicationLaunchPrefetching,
        MmAgentPart::ApplicationPreLaunch,
        MmAgentPart::MemoryCompression,
        MmAgentPart::OperationApi,
        MmAgentPart::PageCombining,
        MmAgentPart::MaxOperationApiFiles,
    ];

    #[test]
    fn every_language_words_held_back_and_parts() {
        for language in Language::ALL {
            let held = held_back_text(language);
            assert!(
                !held.is_empty(),
                "({language:?} held back): expected text | received: {held:?}"
            );
            for part in PARTS {
                let name = part_name(part, language);
                assert!(
                    !name.is_empty(),
                    "({language:?} {part:?}): expected a name | received: {name:?}"
                );
            }
        }
    }

    /// The English names are the ones the service writes in the history
    /// and prints on the command line.
    #[test]
    fn english_part_names_are_the_services() {
        for part in PARTS {
            let name = part_name(part, Language::English);
            assert_eq!(
                name,
                part.english(),
                "({part:?}): expected the service's English name | received: {name:?}"
            );
        }
    }
}
