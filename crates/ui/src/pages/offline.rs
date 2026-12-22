//! What the window shows while there is no data: connecting, service not
//! running, or an unexpected failure.

use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{App, Message};
use crate::backend::Failure;
use crate::model::Tone;
use crate::widgets::{self, GAP_LARGE, GAP_MEDIUM, GAP_SMALL, TEXT_SUBTITLE};

/// The widest a message gets, so a long line wraps at a readable length.
const MESSAGE_MAX_WIDTH: f64 = 520.0;
/// Side of the ring that stands for a load or a connection under way.
const LOADING_RING: f64 = 32.0;
/// Side of the ring beside the button that waits for the service.
const WAITING_RING: f64 = 16.0;

/// A message in the middle of the window.
fn centred(children: Vec<View>) -> View {
    Grid::new()
        .children((StackPanel::new()
            .spacing(GAP_MEDIUM)
            .max_width(MESSAGE_MAX_WIDTH)
            .margin(GAP_LARGE)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .children(children),))
        .into()
}

fn title(text: &str) -> TextBlock {
    TextBlock::new()
        .text(text)
        .font_size(TEXT_SUBTITLE)
        .font_weight(FontWeight::SEMI_BOLD)
        .text_wrapping(TextWrapping::Wrap)
        .automation_heading_level(AutomationHeadingLevel::Level1)
}

/// A ring that screen readers call `ring`, over the line that says what is
/// waited for.
fn loading(ring: &str, line: &str) -> View {
    centred(vec![
        ProgressRing::new()
            .is_active(true)
            .width(LOADING_RING)
            .height(LOADING_RING)
            .horizontal_alignment(HorizontalAlignment::Left)
            .automation_name(ring)
            .into(),
        widgets::dim(line).into(),
    ])
}

/// The first load is under way.
pub fn connecting(language: Language) -> View {
    loading(
        language.pick(Text {
            en: "Connecting",
            pt_br: "Conectando",
            es: "Conectando",
            fr: "Connexion",
        }),
        language.pick(Text {
            en: "Connecting to the SysPilot service…",
            pt_br: "Conectando ao serviço do SysPilot…",
            es: "Conectando con el servicio de SysPilot…",
            fr: "Connexion au service SysPilot…",
        }),
    )
}

/// A page that has nothing to show before the service's sensor worker has
/// looked at the machine (decision 69). The rest of the app is shown already.
pub fn loading_hardware(language: Language) -> View {
    loading(
        language.pick(Text {
            en: "Loading",
            pt_br: "Carregando",
            es: "Cargando",
            fr: "Chargement",
        }),
        crate::model::hardware_loading(language),
    )
}

fn notice(app: &App) -> Option<View> {
    let (tone, text) = app.notice.as_ref()?;
    Some(widgets::banner(*tone, app.palette, text, None))
}

/// The service is not installed or not started.
pub fn not_running(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let mut children: Vec<View> = vec![
        title(language.pick(Text {
            en: "The SysPilot service isn't running",
            pt_br: "O serviço do SysPilot não está em execução",
            es: "El servicio de SysPilot no se está ejecutando",
            fr: "Le service SysPilot ne s'exécute pas",
        }))
        .into(),
        widgets::body(language.pick(Text {
            en: "The service is the part of SysPilot that applies your settings and reads the sensors. This window only shows what it reports.",
            pt_br: "O serviço é a parte do SysPilot que aplica suas configurações e lê os sensores. Esta janela apenas mostra o que ele informa.",
            es: "El servicio es la parte de SysPilot que aplica tu configuración y lee los sensores. Esta ventana solo muestra lo que informa.",
            fr: "Le service est la partie de SysPilot qui applique vos paramètres et lit les capteurs. Cette fenêtre ne fait qu'afficher ce qu'il signale.",
        }))
        .into(),
        StackPanel::new().orientation(Orientation::Horizontal).spacing(GAP_SMALL).children((
            Button::new()
                .style(ButtonStyle::Accent)
                .on_click(context.message(Message::StartService))
                .content(language.pick(Text {
                    en: "Start the service",
                    pt_br: "Iniciar o serviço",
                    es: "Iniciar el servicio",
                    fr: "Démarrer le service",
                })),
            ProgressRing::new()
                .is_active(true)
                .width(WAITING_RING)
                .height(WAITING_RING)
                .automation_name(language.pick(Text {
                    en: "Looking for the service",
                    pt_br: "Procurando o serviço",
                    es: "Buscando el servicio",
                    fr: "Recherche du service",
                })),
        ))
        .into(),
        widgets::caption(language.pick(Text {
            en: "Windows asks for administrator rights. If the service isn't installed yet, it is installed first. SysPilot keeps looking for the service and continues by itself once it answers. You can also run \"syspilot-svc install\" in an administrator terminal.",
            pt_br: "O Windows pedirá direitos de administrador. Se o serviço ainda não estiver instalado, ele será instalado primeiro. O SysPilot continua procurando o serviço e avança sozinho assim que ele responder. Você também pode executar \"syspilot-svc install\" em um terminal de administrador.",
            es: "Windows pide derechos de administrador. Si el servicio aún no está instalado, primero se instala. SysPilot sigue buscando el servicio y continúa solo en cuanto responde. También puedes ejecutar \"syspilot-svc install\" en un terminal de administrador.",
            fr: "Windows demande des droits d'administrateur. Si le service n'est pas encore installé, il l'est d'abord. SysPilot continue de chercher le service et poursuit de lui-même dès qu'il répond. Vous pouvez aussi exécuter «\u{a0}syspilot-svc install\u{a0}» dans un terminal administrateur.",
        }))
        .into(),
    ];
    children.extend(notice(app));
    centred(children)
}

/// Something unexpected stands between the app and the service.
pub fn failed(app: &App, failure: &Failure) -> View {
    let language = app.language;
    let message = crate::model::refusal::request_failure_text(failure, language);
    let mut children: Vec<View> = vec![
        title(language.pick(Text {
            en: "SysPilot can't talk to its service",
            pt_br: "O SysPilot não consegue se comunicar com o serviço",
            es: "SysPilot no puede comunicarse con su servicio",
            fr: "SysPilot ne peut pas communiquer avec son service",
        }))
        .into(),
        widgets::banner(Tone::Bad, app.palette, message, None),
        widgets::caption(language.pick(Text {
            en: "SysPilot tries again every few seconds.",
            pt_br: "O SysPilot tenta novamente a cada poucos segundos.",
            es: "SysPilot lo vuelve a intentar cada pocos segundos.",
            fr: "SysPilot réessaie à quelques secondes d'intervalle.",
        }))
        .into(),
    ];
    children.extend(notice(app));
    centred(children)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loading_view_names_its_ring_and_says_what_is_waited_for() {
        let received = loading_hardware(Language::English);
        let expected = loading("Loading", crate::model::HARDWARE_LOADING);
        assert!(received == expected, "(hardware loading): expected its ring and line");
        assert!(
            received != connecting(Language::English),
            "(hardware loading): expected another view than the connecting one"
        );
    }
}
