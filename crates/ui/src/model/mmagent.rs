//! What the Memory management section of the Performance page shows,
//! derived from the `MMAgent` status the service reports and the `mmagent`
//! part of the profile.

use syspilot_proto::mmagent::{
    MAX_OPERATION_API_FILES, MIN_OPERATION_API_FILES, MmAgentConfig, MmAgentSettings,
};
use syspilot_text::{Language, Text};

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

/// Detail line under "Keep these settings".
pub fn keep_detail(config: Option<&MmAgentConfig>, language: Language) -> &'static str {
    let Some(config) = config else {
        return language.pick(Text {
            en: "Restart as administrator to read or change whether these settings are kept.",
            pt_br: "Reinicie como administrador para ler ou alterar se estas configurações são mantidas.",
            es: "Reinicia como administrador para ver o cambiar si esta configuración se mantiene.",
            fr: "Redémarrez en tant qu'administrateur pour voir ou modifier si ces paramètres sont conservés.",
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

/// Title, plain-language summary and technical detail for one boolean `MMAgent`
/// switch.
pub struct SwitchText {
    /// Pending-switch key.
    pub key: &'static str,
    /// Title in sentence case.
    pub title: Text<&'static str>,
    /// Plain-language summary.
    pub summary: Text<&'static str>,
    /// Technical detail shown at the Advanced level.
    pub detail: &'static str,
}

/// All five boolean `Get-MMAgent` switches in display order.
pub const SWITCHES: [SwitchText; 5] = [
    SwitchText {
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
    },
    SwitchText {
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
    },
    SwitchText {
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
    },
    SwitchText {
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
    },
    SwitchText {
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
    },
];

/// Current value of switch `key` from `settings`.
pub fn switch_value(key: &str, settings: &MmAgentSettings) -> bool {
    match key {
        ALP_SWITCH => settings.application_launch_prefetching,
        APL_SWITCH => settings.application_pre_launch,
        MC_SWITCH => settings.memory_compression,
        OA_SWITCH => settings.operation_api,
        PC_SWITCH => settings.page_combining,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_max_files_accepts_1_to_8192_and_rejects_others() {
        for language in Language::ALL {
            assert_eq!(parse_max_files("1", language), Ok(1));
            assert_eq!(parse_max_files(" 8192 ", language), Ok(8192));
            assert!(parse_max_files("0", language).is_err());
            assert!(parse_max_files("8193", language).is_err());
            assert!(parse_max_files("abc", language).is_err());
        }
    }

    #[test]
    fn keep_detail_is_non_empty_in_all_languages() {
        let on = MmAgentConfig { enforce: true, ..MmAgentConfig::default() };
        let off = MmAgentConfig::default();
        for language in Language::ALL {
            assert!(!keep_detail(None, language).is_empty());
            assert!(!keep_detail(Some(&on), language).is_empty());
            assert!(!keep_detail(Some(&off), language).is_empty());
        }
    }
}
