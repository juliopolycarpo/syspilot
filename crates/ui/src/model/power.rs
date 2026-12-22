//! What the Power page shows, derived from the power status the service
//! reports and the power part of the profile.
//!
//! Everything here is plain data and pure functions, like the rest of the
//! model: the wording, the value lists, which rows show and which request a
//! pick makes are tested without a window.

use syspilot_proto::message::SystemError;
use syspilot_proto::power::{
    HIBERNATE_ACTION, POWER_SETTINGS, PlanRef, PowerChange, PowerConfig, PowerPart,
    PowerPlanStatus, PowerProblem, PowerSection, PowerSettingKind, PowerSettingSpec, PowerStatus,
    fast_startup_in_effect, power_setting, validate_plan_name,
};
use syspilot_text::{Language, Text};

use super::{Badge, Tone, ViewLevel};

/// Key under which the "Keep these settings" check box waits for the
/// service, in the app's pending switches. The colon keeps these keys apart
/// from the catalog's `power.*` entry IDs, which share that map.
pub const KEEP_SWITCH: &str = "power:keep";
/// Key under which the hibernation switch waits for the service.
pub const HIBERNATION_SWITCH: &str = "power:hibernation";
/// Key under which the fast startup switch waits for the service.
pub const FAST_STARTUP_SWITCH: &str = "power:fast-startup";
/// Key under which "Add" waits for the service. It counts the request that
/// makes a plan, so a second click sends nothing; no switch shows it.
pub const ADD_PLAN_REQUEST: &str = "power:add-plan";
/// Key under which "Save" of a plan's new name waits for the service.
pub const RENAME_PLAN_REQUEST: &str = "power:rename-plan";

/// The timeouts offered for a screen, sleep or hibernation timeout, in
/// seconds: the steps Windows Settings offers, with "Never" (0) last as
/// there.
pub const TIMEOUT_STEPS: [u32; 16] =
    [60, 120, 180, 300, 600, 900, 1200, 1500, 1800, 2700, 3600, 7200, 10_800, 14_400, 18_000, 0];

/// The first item of the battery plan list, which follows the plugged-in
/// plan.
pub const SAME_AS_PLUGGED_IN: &str = "Same as plugged in";

/// A built-in power setting's title in every language, by its key. `None`
/// for a key this table lacks; a test keeps `en` equal to the setting's
/// own title and asks for every setting.
fn setting_title_text(key: &str) -> Option<Text<&'static str>> {
    Some(match key {
        "display-off" => Text {
            en: "Turn off the screen after",
            pt_br: "Desligar a tela após",
            es: "Apagar la pantalla después de",
            fr: "Éteindre l'écran après",
        },
        "sleep-after" => Text {
            en: "Put the PC to sleep after",
            pt_br: "Suspender o PC após",
            es: "Suspender el PC después de",
            fr: "Mettre le PC en veille après",
        },
        "hibernate-after" => Text {
            en: "Hibernate after",
            pt_br: "Hibernar após",
            es: "Hibernar después de",
            fr: "Mettre en veille prolongée après",
        },
        "power-button" => Text {
            en: "Pressing the power button",
            pt_br: "Ao pressionar o botão de energia",
            es: "Al presionar el botón de encendido",
            fr: "Appui sur le bouton d'alimentation",
        },
        "sleep-button" => Text {
            en: "Pressing the sleep button",
            pt_br: "Ao pressionar o botão de suspensão",
            es: "Al presionar el botón de suspensión",
            fr: "Appui sur le bouton de mise en veille",
        },
        "lid-close" => Text {
            en: "Closing the lid",
            pt_br: "Ao fechar a tampa",
            es: "Al cerrar la tapa",
            fr: "Fermeture du capot",
        },
        "energy-saver-at" => Text {
            en: "Turn energy saver on at",
            pt_br: "Ativar economia de energia em",
            es: "Activar el ahorro de energía al",
            fr: "Activer l'économiseur d'énergie à",
        },
        "low-battery-level" => Text {
            en: "Low battery level",
            pt_br: "Nível de bateria fraca",
            es: "Nivel de batería baja",
            fr: "Niveau de batterie faible",
        },
        "critical-battery-level" => Text {
            en: "Critical battery level",
            pt_br: "Nível crítico de bateria",
            es: "Nivel de batería crítica",
            fr: "Niveau de batterie critique",
        },
        "critical-battery-action" => Text {
            en: "At the critical battery level",
            pt_br: "No nível crítico de bateria",
            es: "Con el nivel de batería crítica",
            fr: "Au niveau de batterie critique",
        },
        "hybrid-sleep" => Text {
            en: "Hybrid sleep",
            pt_br: "Suspensão híbrida",
            es: "Suspensión híbrida",
            fr: "Veille hybride",
        },
        "wake-timers" => Text {
            en: "Wake timers",
            pt_br: "Temporizadores de ativação",
            es: "Temporizadores de reactivación",
            fr: "Minuteurs de sortie de veille",
        },
        "usb-selective-suspend" => Text {
            en: "USB selective suspend",
            pt_br: "Suspensão seletiva USB",
            es: "Suspensión selectiva de USB",
            fr: "Suspension sélective de l'USB",
        },
        "pcie-link-state" => Text {
            en: "PCI Express link state power saving",
            pt_br: "Gerenciamento de energia do estado de link PCI Express",
            es: "Administración de energía del estado de vínculos de PCI Express",
            fr: "Économie d'énergie de l'état de liaison PCI Express",
        },
        "processor-maximum" => Text {
            en: "Maximum processor state",
            pt_br: "Estado máximo do processador",
            es: "Estado máximo del procesador",
            fr: "État maximal du processeur",
        },
        "processor-maximum-fast-cores" => Text {
            en: "Maximum state of the faster cores",
            pt_br: "Estado máximo dos núcleos mais rápidos",
            es: "Estado máximo de los núcleos más rápidos",
            fr: "État maximal des cœurs les plus rapides",
        },
        "processor-boost" => Text {
            en: "Processor boost",
            pt_br: "Aumento de desempenho do processador",
            es: "Aumento del rendimiento del procesador",
            fr: "Mode d'amélioration des performances du processeur",
        },
        _ => return None,
    })
}

/// A built-in power setting's detail sentence in every language, by its
/// key, kept in step with the settings like [`setting_title_text`].
fn setting_detail_text(key: &str) -> Option<Text<&'static str>> {
    Some(match key {
        "energy-saver-at" => Text {
            en: "From this charge down, Windows dims the screen and limits background activity.",
            pt_br: "A partir desta carga, o Windows reduz o brilho da tela e limita atividades em segundo plano.",
            es: "A partir de esta carga, Windows atenúa la pantalla y limita la actividad en segundo plano.",
            fr: "À partir de cette charge, Windows réduit la luminosité de l'écran et limite l'activité en arrière-plan.",
        },
        "low-battery-level" => Text {
            en: "Windows warns that the battery is running low at this charge.",
            pt_br: "O Windows avisa que a bateria está fraca nesta carga.",
            es: "Windows avisa de que queda poca batería con esta carga.",
            fr: "Windows signale que la batterie est faible à cette charge.",
        },
        "critical-battery-level" => Text {
            en: "At this charge, Windows does what \"At the critical battery level\" says.",
            pt_br: "Nesta carga, o Windows executa o que está em \"No nível crítico de bateria\".",
            es: "Con esta carga, Windows hace lo que indica \"Con el nivel de batería crítica\".",
            fr: "À cette charge, Windows fait ce qu'indique «\u{a0}Au niveau de batterie critique\u{a0}».",
        },
        "critical-battery-action" => Text {
            en: "Hibernate keeps what is open even if the battery then runs out. Sleep doesn't.",
            pt_br: "Hibernar mantém tudo aberto mesmo que a bateria acabe depois. Suspender não.",
            es: "Hibernar conserva lo que está abierto aunque la batería se agote después. Suspender no.",
            fr: "La veille prolongée conserve ce qui est ouvert même si la batterie s'épuise ensuite. La veille non.",
        },
        "hybrid-sleep" => Text {
            en: "Sleep also saves what is open to the disk, so a power cut loses nothing.",
            pt_br: "A suspensão também salva no disco o que está aberto, evitando perdas se faltar energia.",
            es: "La suspensión también guarda en el disco lo que está abierto, así que no se pierde nada si se corta la luz.",
            fr: "La veille enregistre aussi sur le disque ce qui est ouvert\u{a0}: une coupure de courant ne fait rien perdre.",
        },
        "wake-timers" => Text {
            en: "Lets scheduled tasks, such as Windows updates, wake the PC from sleep.",
            pt_br: "Permite que tarefas agendadas, como atualizações do Windows, tirem o PC da suspensão.",
            es: "Permite que las tareas programadas, como las actualizaciones de Windows, reactiven el PC.",
            fr: "Permet aux tâches planifiées, comme les mises à jour de Windows, de sortir le PC de veille.",
        },
        "usb-selective-suspend" => Text {
            en: "Windows turns off idle USB devices to save power. Turn it off if a USB device drops out.",
            pt_br: "O Windows desliga dispositivos USB ociosos para economizar energia. Desative se algum dispositivo USB se desconectar.",
            es: "Windows apaga los dispositivos USB inactivos para ahorrar energía. Desactívala si un dispositivo USB se desconecta.",
            fr: "Windows éteint les périphériques USB inactifs pour économiser l'énergie. Désactivez-la si un périphérique USB se déconnecte.",
        },
        "pcie-link-state" => Text {
            en: "Idle links to devices such as the graphics card use less power. Turn it off if a device misbehaves after waking.",
            pt_br: "Links ociosos para dispositivos como a placa de vídeo consomem menos energia. Desative se algum dispositivo falhar após sair da suspensão.",
            es: "Los vínculos inactivos con dispositivos como la tarjeta gráfica consumen menos energía. Desactívala si un dispositivo falla al reactivarse.",
            fr: "Les liaisons inactives vers des appareils comme la carte graphique consomment moins. Désactivez-la si un appareil fonctionne mal à la sortie de veille.",
        },
        "processor-maximum" => Text {
            en: "The highest speed Windows asks the processor for, as a share of its full speed. Lower means less heat and noise, and slower work.",
            pt_br: "A maior velocidade que o Windows pede ao processador, em porcentagem da velocidade total. Um valor menor significa menos calor e ruído, e trabalho mais lento.",
            es: "La velocidad más alta que Windows pide al procesador, como porcentaje de su velocidad total. Un valor menor significa menos calor y ruido, y un trabajo más lento.",
            fr: "La vitesse la plus élevée que Windows demande au processeur, en pourcentage de sa pleine vitesse. Une valeur plus basse donne moins de chaleur et de bruit, et un travail plus lent.",
        },
        "processor-maximum-fast-cores" => Text {
            en: "The same for the faster cores of this processor. \"Maximum processor state\" then covers the efficient ones.",
            pt_br: "O mesmo para os núcleos mais rápidos deste processador. \"Estado máximo do processador\" vale então para os eficientes.",
            es: "Lo mismo para los núcleos más rápidos de este procesador. \"Estado máximo del procesador\" se aplica entonces a los eficientes.",
            fr: "La même chose pour les cœurs les plus rapides de ce processeur. «\u{a0}État maximal du processeur\u{a0}» concerne alors les cœurs efficaces.",
        },
        "processor-boost" => Text {
            en: "Lets the processor go above its base speed when it has power and cooling to spare. Off means less heat and noise, and slower work.",
            pt_br: "Permite que o processador passe da velocidade base quando há energia e refrigeração de sobra. Desativado, há menos calor e ruído, e o trabalho fica mais lento.",
            es: "Permite que el procesador supere su velocidad base cuando le sobran energía y refrigeración. Desactivado, hay menos calor y ruido, y el trabajo es más lento.",
            fr: "Permet au processeur de dépasser sa vitesse de base quand l'alimentation et le refroidissement le permettent. Désactivé, il donne moins de chaleur et de bruit, et un travail plus lent.",
        },
        _ => return None,
    })
}

/// A choice of a built-in power setting in every language, by its English
/// label, kept in step with every setting's choices like
/// [`setting_title_text`].
fn choice_text(label: &str) -> Option<Text<&'static str>> {
    Some(match label {
        "Do nothing" => Text {
            en: "Do nothing",
            pt_br: "Nada a fazer",
            es: "No hacer nada",
            fr: "Ne rien faire",
        },
        "Sleep" => Text { en: "Sleep", pt_br: "Suspender", es: "Suspender", fr: "Veille" },
        "Hibernate" => {
            Text { en: "Hibernate", pt_br: "Hibernar", es: "Hibernar", fr: "Veille prolongée" }
        }
        "Shut down" => Text { en: "Shut down", pt_br: "Desligar", es: "Apagar", fr: "Arrêter" },
        "Turn off the screen" => Text {
            en: "Turn off the screen",
            pt_br: "Desligar a tela",
            es: "Apagar la pantalla",
            fr: "Éteindre l'écran",
        },
        "Off" => Text { en: "Off", pt_br: "Desativado", es: "Desactivado", fr: "Désactivé" },
        "On" => Text { en: "On", pt_br: "Ativado", es: "Activado", fr: "Activé" },
        "Important ones only" => Text {
            en: "Important ones only",
            pt_br: "Somente os importantes",
            es: "Solo los importantes",
            fr: "Importants uniquement",
        },
        "Moderate" => Text { en: "Moderate", pt_br: "Moderada", es: "Moderado", fr: "Modérée" },
        "Maximum" => Text { en: "Maximum", pt_br: "Máxima", es: "Máximo", fr: "Maximale" },
        "Aggressive" => {
            Text { en: "Aggressive", pt_br: "Agressivo", es: "Agresivo", fr: "Agressif" }
        }
        "Efficient" => {
            Text { en: "Efficient", pt_br: "Eficiente", es: "Eficiente", fr: "Efficace" }
        }
        "Efficient and aggressive" => Text {
            en: "Efficient and aggressive",
            pt_br: "Eficiente e agressivo",
            es: "Eficiente y agresivo",
            fr: "Efficace et agressif",
        },
        "Aggressive above guaranteed speed" => Text {
            en: "Aggressive above guaranteed speed",
            pt_br: "Agressivo acima da velocidade garantida",
            es: "Agresivo por encima de la velocidad garantizada",
            fr: "Agressif au-dessus de la vitesse garantie",
        },
        "Efficient and aggressive above guaranteed speed" => Text {
            en: "Efficient and aggressive above guaranteed speed",
            pt_br: "Eficiente e agressivo acima da velocidade garantida",
            es: "Eficiente y agresivo por encima de la velocidad garantizada",
            fr: "Efficace et agressif au-dessus de la vitesse garantie",
        },
        _ => return None,
    })
}

/// Localized title of a built-in power setting.
pub fn setting_title(spec: &PowerSettingSpec, language: Language) -> &'static str {
    setting_title_text(spec.key).map_or(spec.title, |text| language.pick(text))
}

/// Localized detail sentence of a built-in power setting, if it has one.
pub fn setting_detail(spec: &PowerSettingSpec, language: Language) -> Option<&'static str> {
    let detail = spec.detail?;
    Some(setting_detail_text(spec.key).map_or(detail, |text| language.pick(text)))
}

/// Localized label for a discrete power setting choice.
fn choice_label(label: &'static str, language: Language) -> &'static str {
    choice_text(label).map_or(label, |text| language.pick(text))
}

/// Why a plan can't be renamed before the plans have loaded.
pub fn plans_not_loaded(language: Language) -> &'static str {
    language.pick(Text {
        en: "Wait for the plans to load and try again.",
        pt_br: "Aguarde os planos carregarem e tente novamente.",
        es: "Espera a que se carguen los planes e inténtalo de nuevo.",
        fr: "Attendez le chargement des modes, puis réessayez.",
    })
}

/// Localized [`SAME_AS_PLUGGED_IN`] label.
pub fn same_as_plugged_in(language: Language) -> &'static str {
    language.pick(Text {
        en: SAME_AS_PLUGGED_IN,
        pt_br: "Igual ao da tomada",
        es: "Igual que conectado",
        fr: "Comme sur secteur",
    })
}

/// A timeout in words: "Never", "1 minute", "10 minutes", "2 hours".
pub fn timeout_text(seconds: u32, language: Language) -> String {
    let count = |number: u32, one: &str, many: &str| {
        if number == 1 { format!("1 {one}") } else { format!("{number} {many}") }
    };
    match seconds {
        0 => language
            .pick(Text { en: "Never", pt_br: "Nunca", es: "Nunca", fr: "Jamais" })
            .to_owned(),
        _ if seconds.is_multiple_of(3600) => count(
            seconds / 3600,
            language.pick(Text { en: "hour", pt_br: "hora", es: "hora", fr: "heure" }),
            language.pick(Text { en: "hours", pt_br: "horas", es: "horas", fr: "heures" }),
        ),
        _ if seconds.is_multiple_of(60) => count(
            seconds / 60,
            language.pick(Text { en: "minute", pt_br: "minuto", es: "minuto", fr: "minute" }),
            language.pick(Text { en: "minutes", pt_br: "minutos", es: "minutos", fr: "minutes" }),
        ),
        _ => count(
            seconds,
            language.pick(Text { en: "second", pt_br: "segundo", es: "segundo", fr: "seconde" }),
            language.pick(Text {
                en: "seconds",
                pt_br: "segundos",
                es: "segundos",
                fr: "secondes",
            }),
        ),
    }
}

/// The lowest maximum processor state the lists offer, in percent.
const LOWEST_PROCESSOR_MAXIMUM: u32 = 5;

/// What narrows a setting's list beyond its kind. The list a pick is read
/// against must be the list shown, so both are built from the same limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChoiceLimits {
    /// Whether hibernation may be on, so that "Hibernate" can be offered.
    /// True also while hibernation could not be read: nothing says it can't
    /// hibernate.
    pub hibernation: bool,
    /// The lowest percentage offered.
    pub lowest: u32,
    /// The highest percentage offered.
    pub highest: u32,
}

impl ChoiceLimits {
    /// No limit but hibernation's.
    pub fn open(hibernation: bool) -> Self {
        Self { hibernation, lowest: 0, highest: 100 }
    }

    /// The limits of setting `key` in `plan`. The low battery warning comes
    /// before the critical battery action, so the low level is offered only
    /// down to the critical one, and the critical level only up to the low
    /// one.
    pub fn of(power: &PowerStatus, plan: &PowerPlanStatus, key: &str) -> Self {
        let battery = |key: &str| plan.value(key).map(|value| value.battery);
        let open = Self::open(power.hibernation_may_be_on());
        match key {
            "low-battery-level" => {
                Self { lowest: battery("critical-battery-level").unwrap_or(0), ..open }
            }
            "critical-battery-level" => {
                Self { highest: battery("low-battery-level").unwrap_or(100), ..open }
            }
            // At 0 % the processor would crawl; the plan's own value is
            // listed whatever it is.
            "processor-maximum" | "processor-maximum-fast-cores" => {
                Self { lowest: LOWEST_PROCESSOR_MAXIMUM, ..open }
            }
            _ => open,
        }
    }
}

/// The values a setting's list offers, with their labels, in order. The
/// current value is always among them, also when it is not a usual step or
/// is outside `limits`, so that the list can show what the plan holds.
/// Without hibernation, "Hibernate" is offered only when it is the current
/// value.
pub fn value_choices(
    kind: PowerSettingKind,
    current: u32,
    limits: &ChoiceLimits,
    language: Language,
) -> Vec<(u32, String)> {
    let mut values: Vec<u32> = match kind {
        PowerSettingKind::Timeout => TIMEOUT_STEPS.to_vec(),
        PowerSettingKind::Percent => (0..=100)
            .step_by(5)
            .filter(|value| (limits.lowest..=limits.highest).contains(value))
            .collect(),
        PowerSettingKind::SaverThreshold => (0..=100).step_by(5).collect(),
        PowerSettingKind::Choice(choices) => {
            let offered = |choice: &&(u32, &str)| {
                limits.hibernation || **choice != HIBERNATE_ACTION || choice.0 == current
            };
            let mut listed: Vec<(u32, String)> = choices
                .iter()
                .filter(offered)
                .map(|(value, label)| (*value, choice_label(label, language).to_owned()))
                .collect();
            if !listed.iter().any(|(value, _)| *value == current) {
                // A value Windows has and the list doesn't: shown as it is.
                let prefix =
                    language.pick(Text { en: "Value", pt_br: "Valor", es: "Valor", fr: "Valeur" });
                listed.push((current, format!("{prefix} {current}")));
            }
            return listed;
        }
    };
    if !values.contains(&current) {
        values.push(current);
        // In order, but a timeout's "Never" (0) stays last.
        values.sort_unstable_by_key(|value| {
            (kind == PowerSettingKind::Timeout && *value == 0, *value)
        });
    }
    let label = |value: u32| match (kind, value) {
        (PowerSettingKind::SaverThreshold, 0) => language
            .pick(Text { en: "Never", pt_br: "Nunca", es: "Nunca", fr: "Jamais" })
            .to_owned(),
        (PowerSettingKind::SaverThreshold, 100) => language
            .pick(Text { en: "Always", pt_br: "Sempre", es: "Siempre", fr: "Toujours" })
            .to_owned(),
        (PowerSettingKind::Percent | PowerSettingKind::SaverThreshold, _) => {
            syspilot_text::format::percent(language, value)
        }
        _ => timeout_text(value, language),
    };
    values.into_iter().map(|value| (value, label(value))).collect()
}

/// Where `current` stands in `choices`.
pub fn choice_index(choices: &[(u32, String)], current: u32) -> Option<usize> {
    choices.iter().position(|(value, _)| *value == current)
}

/// The plan whose settings the page shows: the one the user chose, while it
/// exists, otherwise the active plan.
pub fn settings_plan<'a>(
    power: &'a PowerStatus,
    chosen: Option<&str>,
) -> Option<&'a PowerPlanStatus> {
    chosen.and_then(|guid| power.plan(guid)).or_else(|| power.plan(&power.active_plan))
}

/// Where the plan of the settings list stands in the plan list.
pub fn settings_index(power: &PowerStatus, chosen: Option<&str>) -> Option<usize> {
    settings_plan(power, chosen).and_then(|plan| position(power, &plan.guid))
}

/// The GUID of the plan a pick in a plan list chooses, or `None` when the
/// list only echoes the plan it shows (`shown`). Taking the echo as a choice
/// would pin a list that follows the active plan to the plan active then.
pub fn pick_plan(
    power: &PowerStatus,
    shown: Option<usize>,
    index: Option<usize>,
) -> Option<String> {
    let index = index.filter(|index| Some(*index) != shown)?;
    power.plans.get(index).map(|plan| plan.guid.clone())
}

/// What the page says under the hibernation switch.
pub const HIBERNATION_DETAIL: &str = "Saves what is open to the disk and turns the PC off, so that it uses no power. Fast startup needs it.";
/// What the page says under the fast startup switch while hibernation is on.
pub const FAST_STARTUP_DETAIL: &str = "Windows starts faster after a shutdown by keeping part of itself on the disk. Turn it off if a device or a second operating system misbehaves after a shutdown.";
/// Under the fast startup switch while hibernation is off.
pub const FAST_STARTUP_NEEDS_HIBERNATION: &str =
    "Windows needs hibernation for fast startup. Turn hibernation on first.";
/// Under the fast startup switch while hibernation could not be read.
pub const FAST_STARTUP_HIBERNATION_UNREAD: &str =
    "Windows needs hibernation for fast startup, and hibernation couldn't be read.";
/// Under a switch whose value the service could not read. [`super::UNKNOWN`]
/// stands in for the switch, and the banner at the top of the page names
/// the failure.
pub const UNREAD_TEXT: &str =
    "Couldn't be read, so it can't be changed here. The problem above says why.";

/// Localized [`UNREAD_TEXT`].
pub fn unread_text(language: Language) -> &'static str {
    language.pick(Text {
        en: UNREAD_TEXT,
        pt_br: "Não foi possível ler, portanto não pode ser alterado aqui. O problema acima explica o motivo.",
        es: "No se pudo leer, así que no se puede cambiar aquí. El problema de arriba explica por qué.",
        fr: "Impossible à lire, donc impossible à modifier ici. Le problème ci-dessus explique pourquoi.",
    })
}

/// Localized [`HELD_BACK_TEXT`].
pub fn held_back_text(language: Language) -> &'static str {
    language.pick(Text {
        en: HELD_BACK_TEXT,
        pt_br: "Algo continuou alterando as configurações de energia, então o SysPilot parou de restaurá-las até o PC reiniciar ou sair da suspensão, ou até você aplicá-las novamente.",
        es: "Algo siguió cambiando la configuración de energía, así que SysPilot dejó de restaurarla hasta que el PC se reinicie o se reanude, o hasta que vuelvas a aplicarla.",
        fr: "Quelque chose modifiait sans cesse les paramètres d'alimentation, SysPilot a donc cessé de les rétablir jusqu'au redémarrage ou à la sortie de veille du PC, ou jusqu'à ce que vous les appliquiez à nouveau.",
    })
}

/// The service's power problems in `language`, a line each, or `None` when
/// there are none. [`problem_text`] puts them under their heading.
pub fn problem_lines(problems: &[PowerProblem], language: Language) -> Option<String> {
    let lines: Vec<String> =
        problems.iter().map(|problem| power_problem_text(problem, language)).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// A plan as a sentence names it: its name in quotes, or the GUID when the
/// service couldn't read the names.
pub(crate) fn plan_name(plan: &PlanRef, language: Language) -> String {
    match &plan.name {
        Some(name) => syspilot_text::format::quoted(language, name),
        None => plan.guid.clone(),
    }
}

/// A plan setting as a sentence names it: its title in quotes.
fn setting_name(key: &str, language: Language) -> String {
    let title = power_setting(key).map_or(key, |spec| setting_title(spec, language));
    syspilot_text::format::quoted(language, title)
}

/// Something of the power options in the middle of a sentence.
fn part_name(part: PowerPart, language: Language) -> &'static str {
    match part {
        PowerPart::Plans => language.pick(Text {
            en: "the power plans",
            pt_br: "os planos de energia",
            es: "los planes de energía",
            fr: "les modes de gestion de l'alimentation",
        }),
        PowerPart::ActivePlan => language.pick(Text {
            en: "the power plan in use",
            pt_br: "o plano de energia em uso",
            es: "el plan de energía en uso",
            fr: "le mode de gestion de l'alimentation utilisé",
        }),
        PowerPart::Hibernation => language.pick(Text {
            en: "hibernation",
            pt_br: "a hibernação",
            es: "la hibernación",
            fr: "la veille prolongée",
        }),
        PowerPart::FastStartup => language.pick(Text {
            en: "fast startup",
            pt_br: "a inicialização rápida",
            es: "el inicio rápido",
            fr: "le démarrage rapide",
        }),
    }
}

/// One power problem as a sentence in `language`, with Windows' reason.
fn power_problem_text(problem: &PowerProblem, language: Language) -> String {
    let with_reason = |lead: String, error: &SystemError| {
        format!("{lead} {}", super::system_error_text(error, language))
    };
    match problem {
        PowerProblem::SourcePlanNotOn(error) => with_reason(
            language
                .pick(Text {
                    en: "The plan for this power source wasn't switched on.",
                    pt_br: "O plano de energia desta fonte de energia não foi ativado.",
                    es: "El plan de energía de esta fuente de alimentación no se activó.",
                    fr: "Le mode de gestion de l'alimentation de cette source n'a pas été activé.",
                })
                .to_owned(),
            error,
        ),
        PowerProblem::PlanNotOn { plan, error } => {
            let plan = plan_name(plan, language);
            let lead = match language {
                Language::English => format!("SysPilot couldn't switch on the plan {plan}."),
                Language::PortugueseBrazil => {
                    format!("O SysPilot não conseguiu ativar o plano {plan}.")
                }
                Language::Spanish => format!("SysPilot no pudo activar el plan {plan}."),
                Language::French => format!("SysPilot n'a pas pu activer le mode {plan}."),
            };
            with_reason(lead, error)
        }
        PowerProblem::PlanGone { plan } => match language {
            Language::English => format!(
                "The kept plan {plan} is no longer in Windows, so its settings couldn't be put back."
            ),
            Language::PortugueseBrazil => format!(
                "O plano mantido {plan} não existe mais no Windows, então suas configurações não puderam ser restauradas."
            ),
            Language::Spanish => format!(
                "El plan mantenido {plan} ya no está en Windows, así que su configuración no se pudo restaurar."
            ),
            Language::French => format!(
                "Le mode conservé {plan} n'existe plus dans Windows, ses paramètres n'ont donc pas pu être rétablis."
            ),
        },
        PowerProblem::SettingNotPutBack { setting, plan, error } => {
            let (setting, plan) = (setting_name(setting, language), plan_name(plan, language));
            let lead = match language {
                Language::English => {
                    format!("SysPilot couldn't put back {setting} in the plan {plan}.")
                }
                Language::PortugueseBrazil => {
                    format!("O SysPilot não conseguiu restaurar {setting} no plano {plan}.")
                }
                Language::Spanish => {
                    format!("SysPilot no pudo restaurar {setting} en el plan {plan}.")
                }
                Language::French => {
                    format!("SysPilot n'a pas pu rétablir {setting} dans le mode {plan}.")
                }
            };
            with_reason(lead, error)
        }
        PowerProblem::SwitchNotPutBack { part, error } => {
            let part = part_name(*part, language);
            let lead = match language {
                Language::English => format!("SysPilot couldn't put back {part}."),
                Language::PortugueseBrazil => format!("O SysPilot não conseguiu restaurar {part}."),
                Language::Spanish => format!("SysPilot no pudo restaurar {part}."),
                Language::French => format!("SysPilot n'a pas pu rétablir {part}."),
            };
            with_reason(lead, error)
        }
        PowerProblem::Unread { part, error } => {
            let part = part_name(*part, language);
            let lead = match language {
                Language::English => format!("SysPilot couldn't read {part}."),
                Language::PortugueseBrazil => format!("O SysPilot não conseguiu ler {part}."),
                Language::Spanish => format!("SysPilot no pudo leer {part}."),
                Language::French => format!("SysPilot n'a pas pu lire {part}."),
            };
            with_reason(lead, error)
        }
        PowerProblem::SettingUnread { setting, plan, error } => {
            let (setting, plan) = (setting_name(setting, language), plan_name(plan, language));
            let lead = match language {
                Language::English => {
                    format!("SysPilot couldn't read {setting} in the plan {plan}.")
                }
                Language::PortugueseBrazil => {
                    format!("O SysPilot não conseguiu ler {setting} no plano {plan}.")
                }
                Language::Spanish => format!("SysPilot no pudo leer {setting} en el plan {plan}."),
                Language::French => {
                    format!("SysPilot n'a pas pu lire {setting} dans le mode {plan}.")
                }
            };
            with_reason(lead, error)
        }
        // A count is of two or more: one more is named instead.
        PowerProblem::MoreNotPutBack(count) => match language {
            Language::English => {
                format!("And {count} more kept power settings couldn't be put back.")
            }
            Language::PortugueseBrazil => format!(
                "E mais {count} configurações de energia mantidas não puderam ser restauradas."
            ),
            Language::Spanish => format!(
                "Y no se pudieron restaurar otras {count} configuraciones de energía mantenidas."
            ),
            Language::French => format!(
                "Et {count}\u{a0}autres paramètres d'alimentation conservés n'ont pas pu être rétablis."
            ),
        },
        PowerProblem::MoreUnread(count) => match language {
            Language::English => format!("And {count} more power settings couldn't be read."),
            Language::PortugueseBrazil => {
                format!("E mais {count} configurações de energia não puderam ser lidas.")
            }
            Language::Spanish => {
                format!("Y {count} configuraciones de energía más no se pudieron leer.")
            }
            Language::French => {
                format!("Et {count}\u{a0}autres paramètres d'alimentation n'ont pas pu être lus.")
            }
        },
    }
}

/// The banner text for the service's power problems, a failure a line, as
/// [`problem_lines`] gives them. One failure follows "Problem:"; several go under "Problems:",
/// so that the lines of the list start together.
pub fn problem_text(problem: &str, language: Language) -> String {
    if problem.contains('\n') {
        let label = language.pick(Text {
            en: "Problems",
            pt_br: "Problemas",
            es: "Problemas",
            fr: "Problèmes",
        });
        format!("{label}{}\n{problem}", syspilot_text::format::colon(language))
    } else {
        let label = language.pick(Text {
            en: "Problem",
            pt_br: "Problema",
            es: "Problema",
            fr: "Problème",
        });
        format!("{label}{} {problem}", syspilot_text::format::colon(language))
    }
}

/// A switch of the Sleep and hibernation section, ready to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchShown {
    /// Where the switch stands, when `known`.
    pub on: bool,
    /// Whether `on` is a value. When it isn't, the page shows
    /// [`super::UNKNOWN`] in place of the switch: a disabled switch at off
    /// would still read as off.
    pub known: bool,
    /// Whether the switch can be flipped, rights apart.
    pub usable: bool,
    /// The sentence under the title.
    pub detail: &'static str,
    /// Whether [`UNREAD_TEXT`] is shown under the detail.
    pub unread: bool,
}

/// The hibernation switch for what was read, or `None` when it could not be.
pub fn hibernation_switch(hibernation: Option<bool>, language: Language) -> SwitchShown {
    SwitchShown {
        on: hibernation == Some(true),
        known: hibernation.is_some(),
        usable: hibernation.is_some(),
        detail: language.pick(Text {
            en: HIBERNATION_DETAIL,
            pt_br: "Salva no disco o que está aberto e desliga o PC, sem consumir energia. A inicialização rápida precisa dela.",
            es: "Guarda en el disco lo que está abierto y apaga el PC, para que no consuma energía. El inicio rápido la necesita.",
            fr: "Enregistre sur le disque ce qui est ouvert et éteint le PC, qui ne consomme alors plus d'énergie. Le démarrage rapide en a besoin.",
        }),
        unread: hibernation.is_none(),
    }
}

/// The fast startup switch for what was read, `None` where a read failed.
pub fn fast_startup_switch(
    fast_startup: Option<bool>,
    hibernation: Option<bool>,
    language: Language,
) -> SwitchShown {
    let in_effect = fast_startup_in_effect(fast_startup, hibernation);
    SwitchShown {
        on: in_effect == Some(true),
        // Read as on, with hibernation unread, is no answer either.
        known: in_effect.is_some(),
        usable: hibernation == Some(true) && fast_startup.is_some(),
        detail: match hibernation {
            Some(true) => language.pick(Text {
                en: FAST_STARTUP_DETAIL,
                pt_br: "O Windows inicia mais rápido após desligar mantendo parte de si no disco. Desative se algum dispositivo ou outro sistema operacional apresentar problemas após desligar.",
                es: "Windows se inicia más rápido después de apagarse al conservar parte de sí mismo en el disco. Desactívalo si un dispositivo o un segundo sistema operativo falla después de apagar.",
                fr: "Windows démarre plus vite après un arrêt en gardant une partie de lui-même sur le disque. Désactivez-le si un appareil ou un second système d'exploitation fonctionne mal après un arrêt.",
            }),
            Some(false) => language.pick(Text {
                en: FAST_STARTUP_NEEDS_HIBERNATION,
                pt_br: "O Windows precisa da hibernação para a inicialização rápida. Ative a hibernação primeiro.",
                es: "Windows necesita la hibernación para el inicio rápido. Activa primero la hibernación.",
                fr: "Windows a besoin de la veille prolongée pour le démarrage rapide. Activez d'abord la veille prolongée.",
            }),
            None => language.pick(Text {
                en: FAST_STARTUP_HIBERNATION_UNREAD,
                pt_br: "O Windows precisa da hibernação para a inicialização rápida, e não foi possível ler o estado da hibernação.",
                es: "Windows necesita la hibernación para el inicio rápido, y no se pudo leer el estado de la hibernación.",
                fr: "Windows a besoin de la veille prolongée pour le démarrage rapide, et l'état de la veille prolongée n'a pas pu être lu.",
            }),
        },
        unread: fast_startup.is_none() && hibernation != Some(false),
    }
}

/// The names of the plans, in the order Windows lists them.
pub fn plan_names(power: &PowerStatus) -> Vec<String> {
    power.plans.iter().map(|plan| plan.name.clone()).collect()
}

fn position(power: &PowerStatus, guid: &str) -> Option<usize> {
    power.plans.iter().position(|plan| plan.guid == guid)
}

/// The plan the plugged-in list shows: the one SysPilot uses, or before the
/// user chose one (and for someone who can't read the profile) the active
/// plan. `None` when the chosen plan is no longer in Windows: showing
/// another plan in its place would pass that plan off as the choice, and
/// picking it would then change nothing.
pub fn plugged_in_index(power: &PowerStatus, config: Option<&PowerConfig>) -> Option<usize> {
    let guid =
        config.and_then(|config| config.plugged_in_plan.as_deref()).unwrap_or(&power.active_plan);
    position(power, guid)
}

/// The item the battery list shows: 0 for [`SAME_AS_PLUGGED_IN`], else one
/// past the plan's place in the plan list. `None` when the chosen plan is no
/// longer in Windows, as for [`plugged_in_index`].
pub fn battery_index(power: &PowerStatus, config: Option<&PowerConfig>) -> Option<usize> {
    match config.and_then(|config| config.battery_plan.as_deref()) {
        Some(guid) => position(power, guid).map(|index| index + 1),
        None => Some(0),
    }
}

/// `guid` when Windows still lists it: a choice that names a plan gone
/// since is not passed on with a change to the other list.
fn listed(power: &PowerStatus, guid: Option<&String>) -> Option<String> {
    guid.filter(|guid| position(power, guid).is_some()).cloned()
}

/// The battery list's items: [`same_as_plugged_in`], then the plans.
pub fn battery_items(power: &PowerStatus, language: Language) -> Vec<String> {
    std::iter::once(same_as_plugged_in(language).to_owned()).chain(plan_names(power)).collect()
}

/// The change a pick in the plugged-in list makes, or `None` when the list
/// only echoes what it shows. The battery plan stays as it is.
pub fn pick_plugged_in(
    power: &PowerStatus,
    config: &PowerConfig,
    index: Option<usize>,
) -> Option<PowerChange> {
    let index = index.filter(|index| Some(*index) != plugged_in_index(power, Some(config)))?;
    let plan = power.plans.get(index)?;
    Some(PowerChange::Plans {
        plugged_in: Some(plan.guid.clone()),
        battery: listed(power, config.battery_plan.as_ref()),
    })
}

/// The change a pick in the battery list makes, or `None` when the list only
/// echoes what it shows. A battery plan needs a plugged-in plan: the one
/// chosen before, or else the plan active now, which the list showed.
pub fn pick_battery(
    power: &PowerStatus,
    config: &PowerConfig,
    index: Option<usize>,
) -> Option<PowerChange> {
    let index = index.filter(|index| Some(*index) != battery_index(power, Some(config)))?;
    let battery = match index {
        0 => None,
        _ => Some(power.plans.get(index - 1)?.guid.clone()),
    };
    let plugged_in = listed(power, config.plugged_in_plan.as_ref()).or_else(|| {
        // Only a battery plan needs one to be named.
        battery.as_ref().map(|_| power.active_plan.clone())
    });
    Some(PowerChange::Plans { plugged_in, battery })
}

/// One setting of the shown plan, ready to draw. A source without a value
/// has no list: the battery one on a PC without a battery, the plugged-in one
/// for a setting that only matters on battery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerRow {
    /// The setting.
    pub spec: &'static PowerSettingSpec,
    /// The value while plugged in, when it is shown.
    pub plugged_in: Option<u32>,
    /// The value on battery, when it is shown.
    pub battery: Option<u32>,
    /// What narrows the lists, from [`ChoiceLimits::of`].
    pub limits: ChoiceLimits,
}

/// Shown under a setting still set to "Hibernate" while hibernation is off.
pub const HIBERNATE_UNAVAILABLE: &str =
    "Set to hibernate, but hibernation is off. Turn hibernation on or pick another action.";

/// Whether one of `row`'s values is "Hibernate" while hibernation is off,
/// so that the action it names can't happen. The list keeps showing it, as
/// it shows any value the plan holds.
pub fn hibernates_without_hibernation(row: &PowerRow) -> bool {
    let PowerSettingKind::Choice(choices) = row.spec.kind else { return false };
    !row.limits.hibernation
        && choices.contains(&HIBERNATE_ACTION)
        && [row.plugged_in, row.battery].contains(&Some(HIBERNATE_ACTION.0))
}

/// Localized [`HIBERNATE_UNAVAILABLE`].
pub fn hibernate_unavailable(language: Language) -> &'static str {
    language.pick(Text {
        en: HIBERNATE_UNAVAILABLE,
        pt_br: "Definido para hibernar, mas a hibernação está desativada. Ative a hibernação ou escolha outra ação.",
        es: "Configurado para hibernar, pero la hibernación está desactivada. Activa la hibernación o elige otra acción.",
        fr: "Réglé sur la veille prolongée, mais celle-ci est désactivée. Activez la veille prolongée ou choisissez une autre action.",
    })
}

/// The power source named above one of `row`'s lists, or `None` on a PC
/// without a battery: with one source, naming it only adds noise.
pub fn source_label(row: &PowerRow, battery: bool, language: Language) -> Option<&'static str> {
    row.battery.is_some().then_some(if battery {
        language.pick(Text {
            en: "On battery",
            pt_br: "Na bateria",
            es: "Con batería",
            fr: "Sur batterie",
        })
    } else {
        language.pick(Text {
            en: "Plugged in",
            pt_br: "Na tomada",
            es: "Conectado",
            fr: "Sur secteur",
        })
    })
}

/// What a screen reader calls one of `row`'s lists.
pub fn value_list_name(row: &PowerRow, battery: bool, language: Language) -> String {
    let title = setting_title(row.spec, language);
    match source_label(row, battery, language) {
        Some(source) => format!("{title}, {}", source.to_lowercase()),
        None => title.to_owned(),
    }
}

/// The rows of one section for `plan`: the settings this machine has a use
/// for and the plan has a value for.
pub fn setting_rows(
    power: &PowerStatus,
    plan: &PowerPlanStatus,
    section: PowerSection,
) -> Vec<PowerRow> {
    let battery = power.hardware.battery;
    POWER_SETTINGS
        .iter()
        .filter(|spec| spec.section == section)
        .filter(|spec| power.hardware.has(spec.needs, power.hibernation_may_be_on()))
        .filter(|spec| battery || !spec.battery_only)
        .filter_map(|spec| {
            let value = plan.value(spec.key)?;
            Some(PowerRow {
                spec,
                plugged_in: (!spec.battery_only).then_some(value.plugged_in),
                battery: battery.then_some(value.battery),
                limits: ChoiceLimits::of(power, plan, spec.key),
            })
        })
        .collect()
}

/// The sections of plan settings shown at `level`, with their headings. A
/// PC without a lid has buttons only.
pub fn sections(
    level: ViewLevel,
    lid: bool,
    language: Language,
) -> Vec<(PowerSection, &'static str)> {
    let mut sections = vec![
        (
            PowerSection::ScreenAndSleep,
            language.pick(Text {
                en: "Screen and sleep",
                pt_br: "Tela e suspensão",
                es: "Pantalla y suspensión",
                fr: "Écran et veille",
            }),
        ),
        (
            PowerSection::ButtonsAndLid,
            if lid {
                language.pick(Text {
                    en: "Buttons and lid",
                    pt_br: "Botões e tampa",
                    es: "Botones y tapa",
                    fr: "Boutons et capot",
                })
            } else {
                language
                    .pick(Text { en: "Buttons", pt_br: "Botões", es: "Botones", fr: "Boutons" })
            },
        ),
        (
            PowerSection::Battery,
            language.pick(Text { en: "Battery", pt_br: "Bateria", es: "Batería", fr: "Batterie" }),
        ),
    ];
    if level == ViewLevel::Advanced {
        sections.push((
            PowerSection::Advanced,
            language
                .pick(Text { en: "Advanced", pt_br: "Avançado", es: "Avanzado", fr: "Avancé" }),
        ));
    }
    sections
}

/// The change a pick in a setting's list makes, or `None` when it only
/// echoes the value the plan holds.
pub fn pick_value(
    plan: &str,
    spec: &PowerSettingSpec,
    battery: bool,
    current: u32,
    limits: &ChoiceLimits,
    index: Option<usize>,
) -> Option<PowerChange> {
    let (value, _) =
        value_choices(spec.kind, current, limits, Language::English).into_iter().nth(index?)?;
    (value != current).then(|| PowerChange::Value {
        plan: plan.to_owned(),
        setting: spec.key.to_owned(),
        plugged_in: (!battery).then_some(value),
        battery: battery.then_some(value),
    })
}

/// Why a plan can't be removed, or `None` when it can.
pub fn removal_refusal(
    power: &PowerStatus,
    config: Option<&PowerConfig>,
    guid: &str,
    language: Language,
) -> Option<&'static str> {
    let used = config.is_some_and(|config| {
        // A PC without a battery has no battery list to choose another in,
        // and the service lets the plan go with it.
        let battery = config.battery_plan.as_ref().filter(|_| power.hardware.battery);
        [config.plugged_in_plan.as_ref(), battery].into_iter().flatten().any(|plan| plan == guid)
    });
    if guid == power.active_plan {
        Some(language.pick(Text {
            en: "Windows can't remove the plan it uses now.",
            pt_br: "O Windows não pode remover o plano em uso no momento.",
            es: "Windows no puede quitar el plan que usa ahora.",
            fr: "Windows ne peut pas supprimer le mode qu'il utilise en ce moment.",
        }))
    } else if used {
        Some(language.pick(Text {
            en: "SysPilot uses this plan. Choose another plan above first.",
            pt_br: "O SysPilot usa este plano. Escolha outro plano acima primeiro.",
            es: "SysPilot usa este plan. Elige antes otro plan arriba.",
            fr: "SysPilot utilise ce mode. Choisissez d'abord un autre mode ci-dessus.",
        }))
    } else {
        None
    }
}

/// The badge of a plan in the plan list: only the active plan has one.
pub fn plan_badge(power: &PowerStatus, guid: &str, language: Language) -> Option<Badge> {
    (guid == power.active_plan).then_some(Badge {
        text: language.pick(Text { en: "Active", pt_br: "Ativo", es: "Activo", fr: "Actif" }),
        tone: Tone::Good,
    })
}

/// What SysPilot uses a plan for, as a caption, or `None`.
pub fn plan_use(
    power: &PowerStatus,
    config: Option<&PowerConfig>,
    guid: &str,
    language: Language,
) -> Option<&'static str> {
    let config = config?;
    let has_battery = power.hardware.battery;
    let plugged_in = config.plugged_in_plan.as_deref() == Some(guid);
    let battery = config.plan_for(true) == Some(guid);
    match (plugged_in, battery && has_battery) {
        (true, true) => Some(language.pick(Text {
            en: "Used plugged in and on battery",
            pt_br: "Usado na tomada e na bateria",
            es: "Se usa conectado y con batería",
            fr: "Utilisé sur secteur et sur batterie",
        })),
        (true, false) if has_battery => Some(language.pick(Text {
            en: "Used while plugged in",
            pt_br: "Usado na tomada",
            es: "Se usa mientras está conectado",
            fr: "Utilisé sur secteur",
        })),
        (true, false) if guid == power.active_plan => None,
        (true, false) => Some(language.pick(Text {
            en: "Chosen above, but another plan is in use now",
            pt_br: "Escolhido acima, mas outro plano está em uso agora",
            es: "Elegido arriba, pero ahora se usa otro plan",
            fr: "Choisi ci-dessus, mais un autre mode est utilisé en ce moment",
        })),
        (false, true) => Some(language.pick(Text {
            en: "Used on battery",
            pt_br: "Usado na bateria",
            es: "Se usa con batería",
            fr: "Utilisé sur batterie",
        })),
        (false, false) => None,
    }
}

/// Whether a name was typed, so that Add or Save can be pressed.
pub fn name_entered(name: &str) -> bool {
    !name.trim().is_empty()
}

/// What is wrong with a plan name as it is typed.
pub fn typed_name_problem(
    power: &PowerStatus,
    typed: &str,
    except: Option<&str>,
    language: Language,
) -> Option<String> {
    if !name_entered(typed) {
        return None;
    }
    name_problem(typed, language)
        .map(str::to_owned)
        .or_else(|| name_taken(power, typed, except, language))
}

/// The line under the plan picker, which speaks for the sections below it.
pub fn plan_settings_detail(
    tweaks_follow: bool,
    can_change: bool,
    language: Language,
) -> &'static str {
    match (tweaks_follow, can_change) {
        (true, true) => language.pick(Text {
            en: "The settings below, up to the tweaks, belong to this plan. A change applies to this plan only.",
            pt_br: "As configurações abaixo, antes da seção Ajustes, pertencem a este plano. Qualquer alteração vale apenas para este plano.",
            es: "La configuración de abajo, hasta los ajustes, pertenece a este plan. Un cambio se aplica solo a este plan.",
            fr: "Les paramètres ci-dessous, jusqu'aux réglages, appartiennent à ce mode. Une modification ne s'applique qu'à ce mode.",
        }),
        (false, true) => language.pick(Text {
            en: "The settings below belong to this plan. A change applies to this plan only.",
            pt_br: "As configurações abaixo pertencem a este plano. Qualquer alteração vale apenas para este plano.",
            es: "La configuración de abajo pertenece a este plan. Un cambio se aplica solo a este plan.",
            fr: "Les paramètres ci-dessous appartiennent à ce mode. Une modification ne s'applique qu'à ce mode.",
        }),
        (true, false) => language.pick(Text {
            en: "The settings below, up to the tweaks, belong to this plan.",
            pt_br: "As configurações abaixo, antes da seção Ajustes, pertencem a este plano.",
            es: "La configuración de abajo, hasta los ajustes, pertenece a este plan.",
            fr: "Les paramètres ci-dessous, jusqu'aux réglages, appartiennent à ce mode.",
        }),
        (false, false) => language.pick(Text {
            en: "The settings below belong to this plan.",
            pt_br: "As configurações abaixo pertencem a este plano.",
            es: "La configuración de abajo pertenece a este plan.",
            fr: "Les paramètres ci-dessous appartiennent à ce mode.",
        }),
    }
}

/// Whether Save would change the plan's name.
pub fn rename_entered(current: &str, typed: &str) -> bool {
    name_entered(typed) && typed.trim() != current
}

/// The sentence for a plan name Windows would not take, or `None`.
pub fn name_problem(name: &str, language: Language) -> Option<&'static str> {
    validate_plan_name(name).err().map(|_| {
        language.pick(Text {
            en: "A plan name needs 1 to 64 characters, without line breaks or tabs.",
            pt_br: "O nome do plano precisa ter de 1 a 64 caracteres, sem quebras de linha ou tabulações.",
            es: "El nombre de un plan necesita de 1 a 64 caracteres, sin saltos de línea ni tabulaciones.",
            fr: "Le nom d'un mode doit comporter de 1 à 64 caractères, sans saut de ligne ni tabulation.",
        })
    })
}

/// The sentence for a name another plan has, or `None`.
pub fn name_taken(
    power: &PowerStatus,
    name: &str,
    except: Option<&str>,
    language: Language,
) -> Option<String> {
    let wanted = name.trim();
    let folded = wanted.to_lowercase();
    let taken = power.plans.iter().any(|plan| {
        Some(plan.guid.as_str()) != except && plan.name.trim().to_lowercase() == folded
    });
    taken.then(|| match language {
        Language::English => {
            format!("There is already a plan named \"{wanted}\". Choose another name.")
        }
        Language::PortugueseBrazil => {
            format!("Já existe um plano chamado \"{wanted}\". Escolha outro nome.")
        }
        Language::Spanish => format!("Ya hay un plan llamado \"{wanted}\". Elige otro nombre."),
        Language::French => {
            format!("Un mode nommé «\u{a0}{wanted}\u{a0}» existe déjà. Choisissez un autre nom.")
        }
    })
}

/// The line under "Keep these settings".
pub fn keep_detail(config: Option<&PowerConfig>, language: Language) -> &'static str {
    match config {
        None => language.pick(Text {
            en: "Administrators can choose whether SysPilot keeps these settings.",
            pt_br: "Administradores podem escolher se o SysPilot mantém estas configurações.",
            es: "Los administradores pueden elegir si SysPilot mantiene esta configuración.",
            fr: "Les administrateurs peuvent choisir si SysPilot conserve ces paramètres.",
        }),
        Some(_) => language.pick(Text {
            en: "Checked, SysPilot applies the plans, their settings, hibernation and fast startup again at every start and wake, and puts them back when Windows or an app changes them. Unchecked, each change is made once and left alone.",
            pt_br: "Marcado, o SysPilot reaplica os planos, suas configurações, a hibernação e a inicialização rápida a cada inicialização e retorno da suspensão, e os restaura quando o Windows ou um aplicativo os altera. Desmarcado, cada alteração é feita uma vez e não é mais acompanhada.",
            es: "Si está marcada, SysPilot vuelve a aplicar los planes, su configuración, la hibernación y el inicio rápido en cada inicio y reactivación, y los restaura cuando Windows o una aplicación los cambia. Si no está marcada, cada cambio se hace una vez y no se vigila.",
            fr: "Cochée, SysPilot réapplique les modes, leurs paramètres, la veille prolongée et le démarrage rapide à chaque démarrage et sortie de veille, et les rétablit quand Windows ou une application les modifie. Décochée, chaque modification est faite une fois puis laissée telle quelle.",
        }),
    }
}

/// What the page says when SysPilot stopped putting the settings back. The
/// service writes the same words to the history.
pub use syspilot_proto::power::HELD_BACK_TEXT;

/// What the History page calls what the power settings do on their own.
pub const HISTORY_TITLE: &str = "Power settings";

/// What the user is entering on the Power page: a new plan, and a new name
/// for one plan.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PowerForm {
    /// The name of the plan to add.
    pub name: String,
    /// GUID of the plan the new one copies; `None` copies the active plan.
    pub from: Option<String>,
    /// The plan being renamed and the name entered for it.
    pub renaming: Option<(String, String)>,
    /// The name of a plan just added, until the service lists it. Windows
    /// gives the plan its GUID, so the name is all the page knows of it.
    pub added: Option<String>,
}

/// What the user typed for a plan request, carried with it so that a
/// refusal gives it back instead of losing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanDraft {
    /// The name of a plan to add.
    Add(String),
    /// The GUID of a plan to rename and the new name.
    Rename(String, String),
}

impl PlanDraft {
    /// The key the request is counted under while it is out.
    pub fn key(&self) -> &'static str {
        match self {
            Self::Add(_) => ADD_PLAN_REQUEST,
            Self::Rename(..) => RENAME_PLAN_REQUEST,
        }
    }
}

impl PowerForm {
    /// Gives back what the user typed for a request the service refused, so
    /// that they can correct it rather than type it again. Something typed
    /// since is kept; a refused Add no longer waits for its plan, which
    /// would otherwise switch "Plan settings" to whichever plan later gets
    /// that name.
    pub fn refused(&mut self, draft: PlanDraft) {
        match draft {
            PlanDraft::Add(name) => {
                if self.added.as_ref() == Some(&name) {
                    self.added = None;
                }
                if self.name.trim().is_empty() {
                    self.name = name;
                }
            }
            PlanDraft::Rename(guid, name) => {
                if self.renaming.is_none() {
                    self.renaming = Some((guid, name));
                }
            }
        }
    }

    /// The GUID of the plan just added once `power` lists it, so that the
    /// page can show its settings: it was copied to be changed. Names are
    /// unique, since Add refuses a name another plan has.
    pub fn take_added(&mut self, power: &PowerStatus) -> Option<String> {
        let name = self.added.as_deref()?;
        let plan = power.plans.iter().find(|plan| plan.name == name)?;
        self.added = None;
        Some(plan.guid.clone())
    }

    /// The plan the new one copies: the chosen one while it exists, else the
    /// active plan.
    pub fn copied_index(&self, power: &PowerStatus) -> Option<usize> {
        self.from
            .as_deref()
            .and_then(|guid| position(power, guid))
            .or_else(|| position(power, &power.active_plan))
    }

    /// The change that adds the plan, or the sentence that says why not.
    pub fn add_change(
        &self,
        power: &PowerStatus,
        language: Language,
    ) -> Result<PowerChange, String> {
        if let Some(problem) = name_problem(&self.name, language) {
            return Err(problem.to_owned());
        }
        if let Some(problem) = name_taken(power, &self.name, None, language) {
            return Err(problem);
        }
        let from =
            self.copied_index(power)
                .and_then(|index| power.plans.get(index))
                .ok_or(language.pick(Text {
                    en: "There is no plan to copy. Wait for the plans to load and try again.",
                    pt_br: "Não há nenhum plano para copiar. Aguarde os planos carregarem e tente novamente.",
                    es: "No hay ningún plan que copiar. Espera a que se carguen los planes e inténtalo de nuevo.",
                    fr: "Il n'y a aucun mode à copier. Attendez le chargement des modes, puis réessayez.",
                }))?;
        Ok(PowerChange::CreatePlan { from: from.guid.clone(), name: self.name.trim().to_owned() })
    }

    /// The change that renames the plan being renamed, or the sentence that
    /// says why not.
    pub fn rename_change(
        &self,
        power: &PowerStatus,
        language: Language,
    ) -> Result<PowerChange, String> {
        let (plan, name) = self.renaming.as_ref().ok_or(language.pick(Text {
            en: "No plan is being renamed.",
            pt_br: "Nenhum plano está sendo renomeado.",
            es: "No se está cambiando el nombre de ningún plan.",
            fr: "Aucun mode n'est en cours de renommage.",
        }))?;
        if let Some(problem) = name_problem(name, language) {
            return Err(problem.to_owned());
        }
        if let Some(problem) = name_taken(power, name, Some(plan), language) {
            return Err(problem);
        }
        Ok(PowerChange::RenamePlan { plan: plan.clone(), name: name.trim().to_owned() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_held_back_note_says_when_keeping_starts_again_in_every_language() {
        // What lifts the hold: a restart, a wake, or "Apply again".
        let cases = [
            (Language::English, ["restarts", "wakes up", "apply them again"]),
            (Language::PortugueseBrazil, ["reiniciar", "suspensão", "aplicá-las novamente"]),
            (Language::Spanish, ["reinicie", "reanude", "vuelvas a aplicarla"]),
            (Language::French, ["redémarrage", "sortie de veille", "appliquiez à nouveau"]),
        ];
        for (language, words) in cases {
            let text = held_back_text(language);
            for word in words {
                assert!(
                    text.contains(word),
                    "({language:?}): expected the condition {word:?} | received: {text:?}"
                );
            }
        }
    }
    use syspilot_proto::message::SystemErrorKind;
    use syspilot_proto::power::{BALANCED_PLAN, PowerHardware, PowerSettingValue};

    const POWER_SAVER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";
    const HIGH: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
    const NAME_PROBLEM: &str = "A plan name needs 1 to 64 characters, without line breaks or tabs.";

    fn values(pairs: &[(&str, u32, u32)]) -> Vec<PowerSettingValue> {
        pairs
            .iter()
            .map(|(setting, plugged_in, battery)| PowerSettingValue {
                setting: (*setting).to_owned(),
                plugged_in: *plugged_in,
                battery: *battery,
            })
            .collect()
    }

    fn plan(guid: &str, name: &str) -> PowerPlanStatus {
        PowerPlanStatus {
            guid: guid.into(),
            name: name.into(),
            values: values(&[
                ("display-off", 600, 300),
                ("sleep-after", 1800, 900),
                ("hibernate-after", 0, 0),
                ("lid-close", 1, 1),
                ("power-button", 1, 1),
                ("energy-saver-at", 0, 30),
                ("hybrid-sleep", 0, 0),
            ]),
        }
    }

    /// A laptop with three plans, Balanced active, hibernation off.
    fn laptop() -> PowerStatus {
        PowerStatus {
            plans: vec![
                plan(BALANCED_PLAN, "Balanced"),
                plan(HIGH, "High performance"),
                plan(POWER_SAVER, "Power saver"),
            ],
            active_plan: BALANCED_PLAN.into(),
            hardware: PowerHardware {
                battery: true,
                lid: true,
                power_button: true,
                sleep_button: false,
                mixed_cores: false,
            },
            hibernation: Some(false),
            fast_startup: Some(false),
            ..PowerStatus::default()
        }
    }

    fn desktop() -> PowerStatus {
        PowerStatus {
            hardware: PowerHardware { power_button: true, ..PowerHardware::default() },
            ..laptop()
        }
    }

    #[test]
    fn timeouts_read_as_windows_settings_words_them() {
        let cases = [
            (0, "Never"),
            (60, "1 minute"),
            (600, "10 minutes"),
            (2700, "45 minutes"),
            (3600, "1 hour"),
            (18_000, "5 hours"),
            (5400, "90 minutes"),
            (1, "1 second"),
            (90, "90 seconds"),
        ];
        for (seconds, expected) in cases {
            let received = timeout_text(seconds, Language::English);
            assert_eq!(
                received, expected,
                "(timeout {seconds} s): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_value_off_the_usual_steps_is_listed_in_its_place() {
        let usual = value_choices(
            PowerSettingKind::Timeout,
            600,
            &ChoiceLimits::open(true),
            Language::English,
        );
        assert_eq!(usual.len(), TIMEOUT_STEPS.len(), "(600 s): expected no extra entry");
        let odd = value_choices(
            PowerSettingKind::Timeout,
            420,
            &ChoiceLimits::open(true),
            Language::English,
        );
        let index = choice_index(&odd, 420).expect("the current value is listed");
        assert_eq!(odd[index].1, "7 minutes");
        assert_eq!((odd[index - 1].0, odd[index + 1].0), (300, 600), "(420 s): expected sorted");
        for (name, list) in [("600 s", &usual), ("420 s", &odd)] {
            let last = list.last().map(|(_, label)| label.as_str());
            assert_eq!(
                last,
                Some("Never"),
                "({name}): expected Never last, as in Windows Settings"
            );
        }

        let percent = value_choices(
            PowerSettingKind::Percent,
            7,
            &ChoiceLimits::open(true),
            Language::English,
        );
        assert_eq!(percent.len(), 22, "(percent): 0 to 100 in fives plus 7");
        assert_eq!(percent[2], (7, "7%".to_owned()));
    }

    /// Windows Settings names the ends of the energy saver threshold.
    #[test]
    fn energy_saver_reads_never_and_always_at_the_ends() {
        let saver = power_setting("energy-saver-at").unwrap();
        let choices = value_choices(saver.kind, 30, &ChoiceLimits::open(true), Language::English);
        let labels: Vec<&str> = choices.iter().map(|(_, label)| label.as_str()).collect();
        let ends = (labels.first().copied(), labels.get(6).copied(), labels.last().copied());
        assert_eq!(
            ends,
            (Some("Never"), Some("30%"), Some("Always")),
            "(energy saver): expected Never, percentages, Always | received: {labels:?}"
        );
        let battery = power_setting("low-battery-level").unwrap();
        let low = value_choices(battery.kind, 10, &ChoiceLimits::open(true), Language::English);
        assert_eq!(low[0].1, "0%", "(low battery level): expected plain percentages");
    }

    /// The low battery warning must come before the critical battery action.
    #[test]
    fn the_low_and_critical_battery_levels_cannot_cross() {
        let mut power = laptop();
        power.plans[0]
            .values
            .extend(values(&[("low-battery-level", 10, 10), ("critical-battery-level", 5, 5)]));
        let plan = &power.plans[0];
        let offered = |key: &str, current: u32| -> (u32, u32) {
            let spec = power_setting(key).unwrap();
            let choices = value_choices(
                spec.kind,
                current,
                &ChoiceLimits::of(&power, plan, key),
                Language::English,
            );
            (choices[0].0, choices[choices.len() - 1].0)
        };
        assert_eq!(
            offered("low-battery-level", 10),
            (5, 100),
            "(low level, critical at 5): expected 5% to 100%"
        );
        assert_eq!(
            offered("critical-battery-level", 5),
            (0, 10),
            "(critical level, low at 10): expected 0% to 10%"
        );
        assert_eq!(ChoiceLimits::of(&power, plan, "energy-saver-at"), ChoiceLimits::open(false));
    }

    #[test]
    fn the_maximum_processor_state_is_not_offered_near_zero_but_a_low_one_is_shown() {
        let power = laptop();
        for key in ["processor-maximum", "processor-maximum-fast-cores"] {
            let spec = power_setting(key).unwrap();
            let limits = ChoiceLimits::of(&power, &power.plans[0], key);
            let offered =
                |current| value_choices(spec.kind, current, &limits, Language::English)[0].0;
            assert_eq!(offered(100), 5, "({key} at 100): expected the list to start at 5%");
            assert_eq!(offered(2), 2, "({key} at 2): expected the plan's own value listed");
        }
    }

    #[test]
    fn the_faster_cores_have_a_row_only_where_the_cores_differ() {
        let mut power = desktop();
        power.plans[0].values =
            values(&[("processor-maximum", 100, 100), ("processor-maximum-fast-cores", 100, 100)]);
        let keys = |power: &PowerStatus| -> Vec<&str> {
            setting_rows(power, &power.plans[0], PowerSection::Advanced)
                .iter()
                .map(|row| row.spec.key)
                .collect()
        };
        assert_eq!(keys(&power), ["processor-maximum"]);
        power.hardware.mixed_cores = true;
        assert_eq!(keys(&power), ["processor-maximum", "processor-maximum-fast-cores"]);
    }

    #[test]
    fn hibernate_without_hibernation_is_called_out() {
        let mut power = laptop();
        let button = power.plans[0].values.iter_mut().find(|value| value.setting == "power-button");
        button.expect("(fixture): expected a power-button value").battery = HIBERNATE_ACTION.0;
        let rows =
            |power: &PowerStatus| setting_rows(power, &power.plans[0], PowerSection::ButtonsAndLid);
        let flagged = |power: &PowerStatus| -> Vec<&'static str> {
            rows(power)
                .into_iter()
                .filter(hibernates_without_hibernation)
                .map(|row| row.spec.key)
                .collect()
        };
        assert_eq!(
            flagged(&power),
            ["power-button"],
            "(hibernation off, button on battery hibernates): expected power-button only"
        );
        power.hibernation = Some(true);
        assert!(flagged(&power).is_empty(), "(hibernation on): expected nothing called out");
        power.hibernation = None;
        assert!(
            flagged(&power).is_empty(),
            "(hibernation unread): expected nothing called out, as it isn't known to be off"
        );
    }

    /// Hiding settings on a guess would take them out of reach; an unread
    /// hibernation keeps them where they are.
    #[test]
    fn what_needs_hibernation_stays_while_hibernation_is_unread() {
        let keys = |hibernation: Option<bool>, section| -> Vec<&'static str> {
            let power = PowerStatus { hibernation, ..laptop() };
            let rows = setting_rows(&power, &power.plans[0], section);
            rows.into_iter().map(|row| row.spec.key).collect()
        };
        for (hibernation, shown) in [(Some(true), true), (None, true), (Some(false), false)] {
            let screen = keys(hibernation, PowerSection::ScreenAndSleep);
            let advanced = keys(hibernation, PowerSection::Advanced);
            assert_eq!(
                screen.contains(&"hibernate-after") && advanced.contains(&"hybrid-sleep"),
                shown,
                "(hibernation {hibernation:?}): expected the hibernation rows shown = {shown} | received: {screen:?} and {advanced:?}"
            );
        }

        let lid = power_setting("lid-close").unwrap();
        let power = PowerStatus { hibernation: None, ..laptop() };
        let plan = &power.plans[0];
        let limits = ChoiceLimits::of(&power, plan, "lid-close");
        let hibernates = value_choices(lid.kind, 1, &limits, Language::English)
            .iter()
            .any(|(value, _)| *value == HIBERNATE_ACTION.0);
        assert!(hibernates, "(hibernation unread): expected Hibernate offered in the lid list");
    }

    /// Levels Windows already holds the wrong way round stay visible, so
    /// that the list shows them and they can be fixed.
    #[test]
    fn a_level_outside_its_limits_is_still_shown() {
        let low = power_setting("low-battery-level").unwrap();
        let limits = ChoiceLimits { lowest: 20, ..ChoiceLimits::open(true) };
        let choices = value_choices(low.kind, 10, &limits, Language::English);
        let received: Vec<u32> = choices.iter().map(|(value, _)| *value).take(2).collect();
        assert_eq!(received, [10, 20], "(low 10, critical 20): expected 10 kept, then 20 up");
    }

    #[test]
    fn a_pick_is_read_against_the_limited_list() {
        let critical = power_setting("critical-battery-level").unwrap();
        let limits = ChoiceLimits { highest: 10, ..ChoiceLimits::open(true) };
        // 0%, 5%, 10%: index 2 is 10%, not the 10th entry of an open list.
        let change = pick_value(BALANCED_PLAN, critical, true, 5, &limits, Some(2));
        assert_eq!(
            change,
            Some(PowerChange::Value {
                plan: BALANCED_PLAN.into(),
                setting: "critical-battery-level".into(),
                plugged_in: None,
                battery: Some(10),
            }),
            "(critical pick 2 of 0..=10): expected 10%"
        );
    }

    #[test]
    fn a_choice_windows_has_and_the_list_lacks_is_shown_by_number() {
        let lid = power_setting("lid-close").unwrap();
        let usual = value_choices(lid.kind, 1, &ChoiceLimits::open(true), Language::English);
        assert_eq!(usual[1], (1, "Sleep".to_owned()));
        let unknown = value_choices(lid.kind, 9, &ChoiceLimits::open(true), Language::English);
        assert_eq!(unknown.last(), Some(&(9, "Value 9".to_owned())));
    }

    #[test]
    fn hibernate_is_offered_only_with_hibernation_on_unless_already_chosen() {
        let lid = power_setting("lid-close").unwrap();
        let hibernates = |choices: &[(u32, String)]| {
            choices.iter().any(|(value, _)| *value == HIBERNATE_ACTION.0)
        };
        assert!(hibernates(&value_choices(
            lid.kind,
            1,
            &ChoiceLimits::open(true),
            Language::English
        )));
        assert!(
            !hibernates(&value_choices(lid.kind, 1, &ChoiceLimits::open(false), Language::English)),
            "(hibernation off, lid sleeps): expected no Hibernate"
        );
        assert!(
            hibernates(&value_choices(
                lid.kind,
                HIBERNATE_ACTION.0,
                &ChoiceLimits::open(false),
                Language::English,
            )),
            "(hibernation off, lid hibernates): expected the plan's value still shown"
        );
        // Other lists that use the same number keep it.
        let pci = power_setting("pcie-link-state").unwrap();
        assert_eq!(
            value_choices(pci.kind, 0, &ChoiceLimits::open(false), Language::English).len(),
            3
        );

        // A pick is read against the list it was drawn with.
        let shut_down = choice_index(
            &value_choices(lid.kind, 1, &ChoiceLimits::open(false), Language::English),
            3,
        );
        let change = pick_value(BALANCED_PLAN, lid, true, 1, &ChoiceLimits::open(false), shut_down);
        assert!(
            matches!(change, Some(PowerChange::Value { battery: Some(3), .. })),
            "(pick Shut down without Hibernate listed): expected value 3 | received: {change:?}"
        );
    }

    #[test]
    fn the_settings_shown_are_of_the_chosen_plan_or_else_the_active_one() {
        let power = laptop();
        assert_eq!(
            settings_plan(&power, Some(HIGH)).map(|p| p.name.as_str()),
            Some("High performance")
        );
        assert_eq!(settings_plan(&power, None).map(|p| p.guid.as_str()), Some(BALANCED_PLAN));
        let gone = "00000000-0000-4000-8000-000000000009";
        assert_eq!(
            settings_plan(&power, Some(gone)).map(|p| p.guid.as_str()),
            Some(BALANCED_PLAN),
            "(removed plan): expected the active plan instead"
        );
    }

    #[test]
    fn a_plan_list_echo_does_not_pin_the_plan_it_shows() {
        let power = laptop();
        let shown = settings_index(&power, None);
        assert_eq!(shown, Some(0), "(nothing chosen): expected the active plan's place");
        assert_eq!(pick_plan(&power, shown, Some(0)), None, "(echo): expected no choice");
        assert_eq!(pick_plan(&power, shown, Some(2)), Some(POWER_SAVER.to_owned()));
        assert_eq!(pick_plan(&power, shown, Some(9)), None, "(past the end): expected no choice");
        assert_eq!(settings_index(&power, Some(HIGH)), Some(1));
    }

    #[test]
    fn a_power_source_is_named_only_where_there_are_two() {
        let labels = |power: &PowerStatus| {
            let rows = setting_rows(power, &power.plans[0], PowerSection::ScreenAndSleep);
            let row = rows.into_iter().next().expect("(screen and sleep): expected a row");
            (
                source_label(&row, false, Language::English),
                source_label(&row, true, Language::English),
            )
        };
        assert_eq!(labels(&laptop()), (Some("Plugged in"), Some("On battery")));
        assert_eq!(labels(&desktop()), (None, None), "(no battery): expected no source named");
    }

    #[test]
    fn a_value_list_is_named_by_its_setting_then_its_source() {
        let first_row = |power: &PowerStatus, section| {
            let rows = setting_rows(power, &power.plans[0], section);
            rows.into_iter().next().unwrap_or_else(|| panic!("({section:?}): expected a row"))
        };
        let laptop = laptop();
        let battery = first_row(&laptop, PowerSection::Battery);
        let received = value_list_name(&battery, true, Language::English);
        assert_eq!(
            received, "Turn energy saver on at, on battery",
            "(energy saver list): expected \"<title>, <source>\" | received: {received:?}"
        );
        let screen = first_row(&laptop, PowerSection::ScreenAndSleep);
        assert_eq!(
            value_list_name(&screen, false, Language::English),
            "Turn off the screen after, plugged in"
        );
        let desktop = desktop();
        let screen = first_row(&desktop, PowerSection::ScreenAndSleep);
        let received = value_list_name(&screen, false, Language::English);
        assert_eq!(
            received, "Turn off the screen after",
            "(no battery): expected the bare title | received: {received:?}"
        );
    }

    #[test]
    fn fast_startup_shows_off_while_hibernation_is_off() {
        let on = |fast_startup, hibernation| {
            fast_startup_switch(fast_startup, hibernation, Language::English).on
        };
        assert!(on(Some(true), Some(true)));
        assert!(
            !on(Some(true), Some(false)),
            "(fast startup kept on, hibernation off): expected the switch off"
        );
        assert!(!on(Some(false), Some(true)));
    }

    #[test]
    fn power_problems_are_worded_in_each_language_with_the_names_of_the_page() {
        let denied = SystemError {
            context: "read power setting 7516b95f/3c0bc021".into(),
            kind: SystemErrorKind::AccessDenied,
            code: 5,
        };
        let balanced = PlanRef { guid: BALANCED_PLAN.into(), name: Some("Balanced".into()) };
        let problems = [
            PowerProblem::SourcePlanNotOn(denied.clone()),
            PowerProblem::PlanNotOn { plan: balanced.clone(), error: denied.clone() },
            PowerProblem::PlanGone { plan: BALANCED_PLAN.into() },
            PowerProblem::SettingNotPutBack {
                setting: "lid-close".into(),
                plan: balanced.clone(),
                error: denied.clone(),
            },
            PowerProblem::SwitchNotPutBack { part: PowerPart::Hibernation, error: denied.clone() },
            PowerProblem::Unread { part: PowerPart::ActivePlan, error: denied.clone() },
            PowerProblem::SettingUnread {
                setting: "lid-close".into(),
                plan: balanced,
                error: denied,
            },
            PowerProblem::MoreNotPutBack(5),
            PowerProblem::MoreUnread(2),
        ];
        assert_eq!(problem_lines(&[], Language::Spanish), None, "(no problems): expected none");
        // Words the English sentences use and no other language's do.
        let english = ["couldn't", "wasn't", "put back", "read", "power settings"];
        for language in Language::ALL {
            let lines = problem_lines(&problems, language).unwrap_or_default();
            assert_eq!(
                lines.lines().count(),
                problems.len(),
                "({language:?} power problems): expected a line each | received: {lines}"
            );
            assert!(
                !lines.contains("7516b95f"),
                "({language:?} power problems): expected no setting GUID | received: {lines}"
            );
            if language != Language::English {
                for word in english {
                    assert!(
                        !lines.contains(word),
                        "({language:?} power problems): expected no English {word:?} | received: {lines}"
                    );
                }
            }
        }
        let french = problem_lines(&problems[3..4], Language::French).unwrap_or_default();
        assert_eq!(
            french,
            "SysPilot n'a pas pu rétablir «\u{a0}Fermeture du capot\u{a0}» dans le mode «\u{a0}Balanced\u{a0}». Windows a refusé l'accès.",
            "(fr setting not put back): expected the page's title and the plan in guillemets"
        );
    }

    #[test]
    fn several_power_problems_go_under_a_heading_of_their_own() {
        let one = problem_text("Hibernation couldn't be read: x", Language::English);
        assert_eq!(
            one, "Problem: Hibernation couldn't be read: x",
            "(one failure): expected it after \"Problem:\" | received: {one:?}"
        );
        let two = problem_text(
            "Hibernation couldn't be read: x\nFast startup couldn't be read: y",
            Language::English,
        );
        assert_eq!(
            two, "Problems:\nHibernation couldn't be read: x\nFast startup couldn't be read: y",
            "(two failures): expected \"Problems:\" on a line of its own, then a failure a line | received: {two:?}"
        );
    }

    #[test]
    fn an_unread_hibernation_switch_is_unknown_disabled_and_says_so() {
        let unread = hibernation_switch(None, Language::English);
        assert_eq!(
            (unread.known, unread.usable, unread.unread),
            (false, false, true),
            "(hibernation unread): expected unknown, disabled, flagged | received: {unread:?}"
        );
        for (read, on) in [(true, true), (false, false)] {
            let shown = hibernation_switch(Some(read), Language::English);
            assert_eq!(
                (shown.on, shown.known, shown.usable, shown.unread),
                (on, true, true, false),
                "(hibernation read as {read}): expected a usable switch, not flagged | received: {shown:?}"
            );
            assert_eq!(shown.detail, HIBERNATION_DETAIL);
        }
    }

    #[test]
    fn fast_startup_is_usable_only_when_both_values_are_known_and_hibernation_is_on() {
        // (fast startup, hibernation) -> (on, known, usable, unread, detail)
        let cases = [
            (Some(true), Some(true), (true, true, true, false, FAST_STARTUP_DETAIL)),
            (Some(false), Some(true), (false, true, true, false, FAST_STARTUP_DETAIL)),
            (None, Some(true), (false, false, false, true, FAST_STARTUP_DETAIL)),
            (Some(true), Some(false), (false, true, false, false, FAST_STARTUP_NEEDS_HIBERNATION)),
            // Hibernation off settles it: off, whether or not it was read.
            (None, Some(false), (false, true, false, false, FAST_STARTUP_NEEDS_HIBERNATION)),
            // On, but hibernation unread: whether it is in effect is unknown.
            (Some(true), None, (false, false, false, false, FAST_STARTUP_HIBERNATION_UNREAD)),
            (Some(false), None, (false, true, false, false, FAST_STARTUP_HIBERNATION_UNREAD)),
            (None, None, (false, false, false, true, FAST_STARTUP_HIBERNATION_UNREAD)),
        ];
        for (fast_startup, hibernation, expected) in cases {
            let shown = fast_startup_switch(fast_startup, hibernation, Language::English);
            let received = (shown.on, shown.known, shown.usable, shown.unread, shown.detail);
            assert_eq!(
                received, expected,
                "(fast startup {fast_startup:?}, hibernation {hibernation:?}): expected (on, known, usable, unread, detail) = {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn rows_follow_the_machine_and_the_level_of_detail() {
        let power = laptop();
        let balanced = power.plan(BALANCED_PLAN).unwrap();
        let keys = |power: &PowerStatus, section| -> Vec<&str> {
            setting_rows(power, balanced, section).iter().map(|row| row.spec.key).collect()
        };
        assert_eq!(
            keys(&power, PowerSection::ScreenAndSleep),
            ["display-off", "sleep-after"],
            "(hibernation off): expected no hibernate-after row"
        );
        let hibernating = PowerStatus { hibernation: Some(true), ..laptop() };
        assert!(keys(&hibernating, PowerSection::ScreenAndSleep).contains(&"hibernate-after"));
        assert!(
            keys(&power, PowerSection::Advanced).is_empty(),
            "(hibernation off): expected no hybrid-sleep row"
        );
        assert_eq!(keys(&hibernating, PowerSection::Advanced), ["hybrid-sleep"]);
        assert_eq!(keys(&power, PowerSection::ButtonsAndLid), ["power-button", "lid-close"]);
        assert_eq!(keys(&desktop(), PowerSection::ButtonsAndLid), ["power-button"]);
        assert!(keys(&desktop(), PowerSection::Battery).is_empty(), "a desktop has no battery");

        let saver = &setting_rows(&power, balanced, PowerSection::Battery)[0];
        assert_eq!((saver.plugged_in, saver.battery), (None, Some(30)), "battery only");
        let screen = &setting_rows(&desktop(), balanced, PowerSection::ScreenAndSleep)[0];
        assert_eq!((screen.plugged_in, screen.battery), (Some(600), None), "no battery");

        let headings = |level, lid| {
            sections(level, lid, Language::English)
                .into_iter()
                .map(|(_, title)| title)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            headings(ViewLevel::Simple, true),
            ["Screen and sleep", "Buttons and lid", "Battery"]
        );
        assert_eq!(headings(ViewLevel::Advanced, true).last(), Some(&"Advanced"));
        let received = headings(ViewLevel::Simple, false);
        assert_eq!(
            received[1], "Buttons",
            "(no lid): expected the section named for buttons only | received: {received:?}"
        );
    }

    #[test]
    fn plan_lists_show_the_chosen_plans_or_the_active_one() {
        let power = laptop();
        assert_eq!(plugged_in_index(&power, None), Some(0), "(not chosen): the active plan");
        let chosen = PowerConfig {
            plugged_in_plan: Some(HIGH.into()),
            battery_plan: Some(POWER_SAVER.into()),
            ..PowerConfig::default()
        };
        assert_eq!(plugged_in_index(&power, Some(&chosen)), Some(1));
        assert_eq!(battery_index(&power, Some(&chosen)), Some(3));
        assert_eq!(battery_index(&power, None), Some(0));
        assert_eq!(battery_items(&power, Language::English)[0], SAME_AS_PLUGGED_IN);
        assert_eq!(battery_items(&power, Language::English).len(), 4);
    }

    #[test]
    fn picking_a_plan_keeps_the_other_and_an_echo_changes_nothing() {
        let power = laptop();
        let none = PowerConfig::default();
        assert_eq!(pick_plugged_in(&power, &none, Some(0)), None, "echo of the active plan");
        assert_eq!(
            pick_plugged_in(&power, &none, Some(1)),
            Some(PowerChange::Plans { plugged_in: Some(HIGH.into()), battery: None })
        );
        assert_eq!(pick_battery(&power, &none, Some(0)), None, "echo of same as plugged in");
        assert_eq!(
            pick_battery(&power, &none, Some(3)),
            Some(PowerChange::Plans {
                plugged_in: Some(BALANCED_PLAN.into()),
                battery: Some(POWER_SAVER.into())
            }),
            "(battery plan first): expected the active plan named for plugged in"
        );
        let both = PowerConfig {
            plugged_in_plan: Some(HIGH.into()),
            battery_plan: Some(POWER_SAVER.into()),
            ..PowerConfig::default()
        };
        assert_eq!(
            pick_battery(&power, &both, Some(0)),
            Some(PowerChange::Plans { plugged_in: Some(HIGH.into()), battery: None })
        );
        assert_eq!(
            pick_plugged_in(&power, &both, Some(0)),
            Some(PowerChange::Plans {
                plugged_in: Some(BALANCED_PLAN.into()),
                battery: Some(POWER_SAVER.into())
            })
        );
        assert_eq!(pick_plugged_in(&power, &both, None), None, "no selection");
    }

    #[test]
    fn a_picked_value_changes_only_its_power_source() {
        let screen = power_setting("display-off").unwrap();
        let choices = value_choices(screen.kind, 600, &ChoiceLimits::open(true), Language::English);
        let five = choice_index(&choices, 300);
        assert_eq!(
            pick_value(BALANCED_PLAN, screen, true, 600, &ChoiceLimits::open(true), five),
            Some(PowerChange::Value {
                plan: BALANCED_PLAN.into(),
                setting: "display-off".into(),
                plugged_in: None,
                battery: Some(300),
            })
        );
        let same = choice_index(&choices, 600);
        assert_eq!(
            pick_value(BALANCED_PLAN, screen, false, 600, &ChoiceLimits::open(true), same),
            None,
            "echo"
        );
        let past =
            pick_value(BALANCED_PLAN, screen, false, 600, &ChoiceLimits::open(true), Some(99));
        assert_eq!(past, None, "past the end");
    }

    /// Review of #92: a chosen plan deleted outside SysPilot showed the
    /// fallback as the choice, and picking it sent nothing, so the dead plan
    /// stayed chosen.
    #[test]
    fn a_chosen_plan_windows_no_longer_lists_shows_no_selection_and_a_pick_repairs_it() {
        let power = laptop();
        let gone = "00000000-0000-4000-8000-0000000000ff";
        let dead = PowerConfig {
            plugged_in_plan: Some(gone.into()),
            battery_plan: Some(gone.into()),
            ..PowerConfig::default()
        };
        assert_eq!(
            (plugged_in_index(&power, Some(&dead)), battery_index(&power, Some(&dead))),
            (None, None),
            "(both chosen plans gone): expected neither list to show a selection"
        );
        // Picking the active plan, which the list used to show already.
        let received = pick_plugged_in(&power, &dead, Some(0));
        assert_eq!(
            received,
            Some(PowerChange::Plans { plugged_in: Some(BALANCED_PLAN.into()), battery: None }),
            "(plugged in picked, battery plan gone): expected a change that drops the gone plan"
        );
        let received = pick_battery(&power, &dead, Some(0));
        assert_eq!(
            received,
            Some(PowerChange::Plans { plugged_in: None, battery: None }),
            "(same as plugged in picked, both gone): expected a change naming no gone plan"
        );
    }

    /// Review of #92: a desktop whose profile came from a laptop could never
    /// remove the plan chosen for on battery, having no list to change it.
    #[test]
    fn a_desktop_can_remove_the_plan_its_profile_names_for_on_battery() {
        let desktop = desktop();
        let from_a_laptop =
            PowerConfig { battery_plan: Some(POWER_SAVER.into()), ..PowerConfig::default() };
        let received =
            removal_refusal(&desktop, Some(&from_a_laptop), POWER_SAVER, Language::English);
        assert_eq!(received, None, "(desktop, battery plan): expected no refusal");
    }

    /// Review of #92: a refused Add or Rename lost what the user typed, and a
    /// refused Add kept waiting for a plan by that name.
    #[test]
    fn a_refused_add_or_rename_gives_back_what_was_typed() {
        let mut form = PowerForm { added: Some("Quiet".into()), ..PowerForm::default() };
        form.refused(PlanDraft::Add("Quiet".into()));
        assert_eq!(
            (form.name.as_str(), form.added.as_deref()),
            ("Quiet", None),
            "(add refused): expected the name back in the box and no plan awaited"
        );

        // Something typed while the request ran is the user's newer word.
        let mut form = PowerForm { name: "Loud".into(), ..PowerForm::default() };
        form.refused(PlanDraft::Add("Quiet".into()));
        assert_eq!(form.name, "Loud", "(add refused after typing): expected the new text kept");

        let mut form = PowerForm::default();
        form.refused(PlanDraft::Rename(HIGH.into(), "Fast".into()));
        assert_eq!(
            form.renaming,
            Some((HIGH.into(), "Fast".into())),
            "(rename refused): expected the rename box open again with the name"
        );
    }

    #[test]
    fn an_add_and_a_rename_are_counted_under_keys_of_their_own() {
        let add = PlanDraft::Add("Quiet".into()).key();
        let rename = PlanDraft::Rename(HIGH.into(), "Fast".into()).key();
        assert_eq!(add, ADD_PLAN_REQUEST, "(Add): expected its own key | received: {add}");
        assert_eq!(
            rename, RENAME_PLAN_REQUEST,
            "(Rename): expected its own key | received: {rename}"
        );
        assert_ne!(add, rename, "(Add and Rename): expected different keys | received: {add}");
        for key in [add, rename] {
            assert!(
                key.starts_with("power:")
                    && ![KEEP_SWITCH, HIBERNATION_SWITCH, FAST_STARTUP_SWITCH].contains(&key),
                "(key {key}): expected a power: key no switch has"
            );
        }
    }

    #[test]
    fn plans_windows_or_syspilot_needs_cannot_be_removed() {
        let power = PowerStatus { active_plan: HIGH.into(), ..laptop() };
        let used = PowerConfig {
            plugged_in_plan: Some(HIGH.into()),
            battery_plan: Some(POWER_SAVER.into()),
            ..PowerConfig::default()
        };
        let cases = [
            (
                removal_refusal(&power, None, HIGH, Language::English),
                Some("Windows can't remove the plan it uses now."),
                "the active plan",
            ),
            (
                removal_refusal(&power, Some(&used), POWER_SAVER, Language::English),
                Some("SysPilot uses this plan. Choose another plan above first."),
                "the plan chosen for on battery",
            ),
            (
                removal_refusal(&power, None, POWER_SAVER, Language::English),
                None,
                "a plan nothing uses",
            ),
        ];
        for (received, expected, case) in cases {
            assert_eq!(
                received, expected,
                "(removing {case}): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_plan_says_what_it_is_used_for() {
        let power = laptop();
        assert_eq!(
            plan_badge(&power, BALANCED_PLAN, Language::English).map(|badge| badge.text),
            Some("Active")
        );
        assert_eq!(plan_badge(&power, HIGH, Language::English), None);
        let one = PowerConfig { plugged_in_plan: Some(HIGH.into()), ..PowerConfig::default() };
        assert_eq!(
            plan_use(&power, Some(&one), HIGH, Language::English),
            Some("Used plugged in and on battery")
        );
        let two = PowerConfig { battery_plan: Some(POWER_SAVER.into()), ..one.clone() };
        assert_eq!(
            plan_use(&power, Some(&two), HIGH, Language::English),
            Some("Used while plugged in")
        );
        assert_eq!(
            plan_use(&power, Some(&two), POWER_SAVER, Language::English),
            Some("Used on battery")
        );
        assert_eq!(plan_use(&power, None, HIGH, Language::English), None);

        // A desktop: the chosen plan in use needs no caption beside "Active".
        let mut desktop = desktop();
        desktop.active_plan = HIGH.into();
        assert_eq!(
            plan_use(&desktop, Some(&one), HIGH, Language::English),
            None,
            "(desktop, chosen and active)"
        );
        desktop.active_plan = BALANCED_PLAN.into();
        let received = plan_use(&desktop, Some(&one), HIGH, Language::English);
        assert_eq!(
            received,
            Some("Chosen above, but another plan is in use now"),
            "(desktop, chosen but Balanced active): expected the mismatch named | received: {received:?}"
        );
    }

    #[test]
    fn a_new_plan_copies_the_chosen_plan_under_a_valid_name() {
        let power = laptop();
        let mut form = PowerForm { name: "  Quiet  ".into(), ..PowerForm::default() };
        assert_eq!(
            form.add_change(&power, Language::English),
            Ok(PowerChange::CreatePlan { from: BALANCED_PLAN.into(), name: "Quiet".into() }),
            "(no plan chosen): expected a copy of the active plan, name trimmed"
        );
        form.from = Some(HIGH.into());
        let copied = form.copied_index(&power);
        assert_eq!(
            copied,
            Some(1),
            "(High performance chosen): expected its place in the list | received: {copied:?}"
        );
        form.name = "a\tb".into();
        let received = form.add_change(&power, Language::English);
        assert_eq!(
            received,
            Err(NAME_PROBLEM.to_owned()),
            "(name with a tab): expected the name refused | received: {received:?}"
        );
        let empty = PowerStatus::default();
        form.name = "Quiet".into();
        let received = form.add_change(&empty, Language::English);
        assert_eq!(
            received,
            Err("There is no plan to copy. Wait for the plans to load and try again.".to_owned()),
            "(no plans listed): expected the refusal to wait | received: {received:?}"
        );
    }

    #[test]
    fn a_blank_name_leaves_add_and_save_disabled() {
        for blank in ["", "   "] {
            assert!(!name_entered(blank), "(name {blank:?}): expected the button disabled");
        }
        assert!(name_entered(" Quiet "));
    }

    #[test]
    fn a_plan_just_added_is_found_once_it_is_listed() {
        let mut form = PowerForm { added: Some("Gaming".into()), ..PowerForm::default() };
        let mut power = laptop();
        assert_eq!(form.take_added(&power), None, "(not listed yet): expected nothing");
        assert_eq!(form.added.as_deref(), Some("Gaming"), "(not listed yet): expected it kept");

        let gaming = "00000000-0000-4000-8000-0000000000aa";
        power.plans.push(plan(gaming, "Gaming"));
        let found = form.take_added(&power);
        assert_eq!(
            found.as_deref(),
            Some(gaming),
            "(listed): expected its GUID | received: {found:?}"
        );
        assert_eq!(form.added, None, "(listed): expected it found only once");
    }

    #[test]
    fn the_plan_picker_stops_before_the_tweaks_and_speaks_of_changes_only_to_who_can_make_them() {
        let cases = [
            (
                (true, true),
                "The settings below, up to the tweaks, belong to this plan. A change applies to this plan only.",
            ),
            (
                (false, true),
                "The settings below belong to this plan. A change applies to this plan only.",
            ),
            ((true, false), "The settings below, up to the tweaks, belong to this plan."),
            ((false, false), "The settings below belong to this plan."),
        ];
        for ((tweaks_follow, can_change), expected) in cases {
            let received = plan_settings_detail(tweaks_follow, can_change, Language::English);
            assert_eq!(
                received, expected,
                "(tweaks follow {tweaks_follow}, can change {can_change}): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_typed_name_says_what_is_wrong_before_add_or_save() {
        let power = laptop();
        for (typed, except, expected) in [
            ("", None, None),
            ("Quiet", None, None),
            ("a\tb", None, name_problem("a\tb", Language::English).map(str::to_owned)),
            ("balanced", None, name_taken(&power, "balanced", None, Language::English)),
            ("High Performance", Some(HIGH), None),
        ] {
            let received = typed_name_problem(&power, typed, except, Language::English);
            assert_eq!(
                received, expected,
                "(typed {typed:?}, renaming {except:?}): expected {expected:?} | received: {received:?}"
            );
        }
    }

    #[test]
    fn save_stays_disabled_until_the_name_changes() {
        for (typed, expected) in
            [("Quiet", false), (" Quiet ", false), ("  ", false), ("quiet", true), ("Calm", true)]
        {
            let received = rename_entered("Quiet", typed);
            assert_eq!(
                received, expected,
                "(rename Quiet to {typed:?}): expected Save enabled = {expected} | received: {received}"
            );
        }
    }

    #[test]
    fn a_rename_needs_a_plan_and_a_valid_name() {
        let power = laptop();
        let mut form = PowerForm::default();
        let received = form.rename_change(&power, Language::English);
        assert_eq!(
            received,
            Err("No plan is being renamed.".to_owned()),
            "(no plan chosen): expected the refusal | received: {received:?}"
        );
        form.renaming = Some((HIGH.into(), " ".into()));
        let received = form.rename_change(&power, Language::English);
        assert_eq!(
            received,
            Err(NAME_PROBLEM.to_owned()),
            "(blank name): expected the name refused | received: {received:?}"
        );
        form.renaming = Some((HIGH.into(), "Fast".into()));
        let received = form.rename_change(&power, Language::English);
        assert_eq!(
            received,
            Ok(PowerChange::RenamePlan { plan: HIGH.into(), name: "Fast".into() }),
            "(rename High performance to Fast): expected the change | received: {received:?}"
        );
    }

    #[test]
    fn a_name_that_differs_only_in_the_case_of_an_accented_letter_is_taken() {
        let mut power = laptop();
        power.plans.push(plan("6e5c2e1a-0000-4000-8000-000000000001", "Économie"));
        let received = name_taken(&power, "économie", None, Language::English);
        assert_eq!(
            received.as_deref(),
            Some("There is already a plan named \"économie\". Choose another name."),
            "(add \"économie\" beside \"Économie\"): expected the name refused | received: {received:?}"
        );
    }

    #[test]
    fn a_name_another_plan_has_is_refused_for_add_and_rename() {
        let power = laptop();
        let taken = "There is already a plan named \"balanced\". Choose another name.";
        let form = PowerForm { name: " balanced ".into(), ..PowerForm::default() };
        let received = form.add_change(&power, Language::English);
        assert_eq!(
            received,
            Err(taken.to_owned()),
            "(add \" balanced \"): expected the name refused | received: {received:?}"
        );

        let renaming = |name: &str| PowerForm {
            renaming: Some((HIGH.into(), name.into())),
            ..PowerForm::default()
        };
        let received = renaming("balanced").rename_change(&power, Language::English);
        assert_eq!(
            received,
            Err(taken.to_owned()),
            "(rename High performance to balanced): expected the name refused | received: {received:?}"
        );
        let received = renaming("HIGH PERFORMANCE").rename_change(&power, Language::English);
        assert_eq!(
            received,
            Ok(PowerChange::RenamePlan { plan: HIGH.into(), name: "HIGH PERFORMANCE".into() }),
            "(rename to its own name in capitals): expected the rename | received: {received:?}"
        );
    }

    #[test]
    fn the_keep_line_says_who_can_choose() {
        let received = keep_detail(None, Language::English);
        assert_eq!(
            received, "Administrators can choose whether SysPilot keeps these settings.",
            "(reader who can't see the profile): expected the administrators line | received: {received}"
        );
        let received = keep_detail(Some(&PowerConfig::default()), Language::English);
        assert_eq!(
            received,
            "Checked, SysPilot applies the plans, their settings, hibernation and fast startup again at every start and wake, and puts them back when Windows or an app changes them. Unchecked, each change is made once and left alone.",
            "(administrator): expected the line on ticking | received: {received}"
        );
        let received = name_problem("Quiet", Language::English);
        assert_eq!(received, None, "(name Quiet): expected no problem | received: {received:?}");
    }

    #[test]
    fn every_power_setting_and_choice_has_its_translations() {
        let mut problems = Vec::new();
        for spec in POWER_SETTINGS {
            match setting_title_text(spec.key) {
                Some(text) if text.en == spec.title => {}
                Some(text) => problems.push(format!(
                    "({} title): expected en {:?} | received: {:?}",
                    spec.key, spec.title, text.en
                )),
                None => problems
                    .push(format!("({} title): expected translations | received: none", spec.key)),
            }
            match (spec.detail, setting_detail_text(spec.key)) {
                (Some(detail), Some(text)) if text.en == detail => {}
                (None, None) => {}
                (detail, text) => problems.push(format!(
                    "({} detail): expected en {detail:?} | received: {:?}",
                    spec.key,
                    text.map(|text| text.en)
                )),
            }
            if let PowerSettingKind::Choice(choices) = spec.kind {
                for (_, label) in choices {
                    if choice_text(label).map(|text| text.en) != Some(*label) {
                        problems.push(format!(
                            "({} choice {label:?}): expected translations | received: none",
                            spec.key
                        ));
                    }
                }
            }
        }
        assert!(
            problems.is_empty(),
            "(power setting translations): expected one per setting, detail and choice:\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn portuguese_brazil_power_strings_are_localized() {
        let pt = Language::PortugueseBrazil;
        assert_eq!(timeout_text(0, pt), "Nunca");
        assert_eq!(timeout_text(60, pt), "1 minuto");
        assert_eq!(timeout_text(600, pt), "10 minutos");
        assert_eq!(timeout_text(3600, pt), "1 hora");
        assert_eq!(timeout_text(7200, pt), "2 horas");
        assert_eq!(timeout_text(1, pt), "1 segundo");
        assert_eq!(timeout_text(90, pt), "90 segundos");
        assert_eq!(plans_not_loaded(pt), "Aguarde os planos carregarem e tente novamente.");

        let power = laptop();
        assert_eq!(plan_badge(&power, BALANCED_PLAN, pt).map(|badge| badge.text), Some("Ativo"));
        assert_eq!(battery_items(&power, pt)[0], "Igual ao da tomada");
        let lid = power_setting("lid-close").unwrap();
        assert_eq!(setting_title(lid, pt), "Ao fechar a tampa");
        let choices = value_choices(lid.kind, 1, &ChoiceLimits::open(true), pt);
        assert_eq!(choices[1], (1, "Suspender".to_owned()));
        assert_eq!(
            problem_text("Erro", pt),
            "Problema: Erro",
            "(pt-BR single problem): expected Problema:"
        );
        assert_eq!(
            problem_text("Erro 1\nErro 2", pt),
            "Problemas:\nErro 1\nErro 2",
            "(pt-BR multiple problems): expected Problemas:"
        );
    }

    #[test]
    fn french_text_keeps_its_no_break_spaces_in_shared_formats() {
        let fr = Language::French;
        assert_eq!(
            problem_text("Erreur", fr),
            "Problème\u{a0}: Erreur",
            "(fr single problem): expected a no-break space before the colon"
        );
        assert_eq!(
            problem_text("Erreur 1\nErreur 2", fr),
            "Problèmes\u{a0}:\nErreur 1\nErreur 2",
            "(fr multiple problems): expected a no-break space before the colon"
        );
        let low = power_setting("low-battery-level").unwrap();
        let choices = value_choices(low.kind, 10, &ChoiceLimits::open(true), fr);
        assert!(
            choices.iter().any(|(_, label)| label == "10\u{a0}%"),
            "(fr battery level): expected 10\u{a0}% among {choices:?}"
        );
    }
}
