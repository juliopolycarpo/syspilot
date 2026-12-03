//! What the window shows while there is no data: connecting, service not
//! running, or an unexpected failure.

use windows_reactor::*;

use crate::app::{App, Message};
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

/// The first load is under way.
pub fn connecting() -> View {
    centred(vec![
        ProgressRing::new()
            .is_active(true)
            .width(LOADING_RING)
            .height(LOADING_RING)
            .horizontal_alignment(HorizontalAlignment::Left)
            .automation_name("Connecting")
            .into(),
        widgets::dim("Connecting to the SysPilot service…").into(),
    ])
}

/// A page that has nothing to show before the service's sensor worker has
/// looked at the machine (decision 69). The rest of the app is shown already.
pub fn loading_hardware() -> View {
    centred(vec![
        ProgressRing::new()
            .is_active(true)
            .width(LOADING_RING)
            .height(LOADING_RING)
            .horizontal_alignment(HorizontalAlignment::Left)
            .automation_name("Loading")
            .into(),
        widgets::dim(crate::model::HARDWARE_LOADING).into(),
    ])
}

fn notice(app: &App) -> Option<View> {
    let (tone, text) = app.notice.as_ref()?;
    Some(widgets::banner(*tone, app.palette, text, None))
}

/// The service is not installed or not started.
pub fn not_running(app: &App, context: &ViewContext<App>) -> View {
    let mut children: Vec<View> = vec![
        title("The SysPilot service isn't running").into(),
        widgets::body(
            "The service is the part of SysPilot that applies your settings and reads the sensors. This window only shows what it reports.",
        )
        .into(),
        StackPanel::new().orientation(Orientation::Horizontal).spacing(GAP_SMALL).children((
            Button::new()
                .style(ButtonStyle::Accent)
                .on_click(context.message(Message::StartService))
                .content("Start the service"),
            ProgressRing::new()
                .is_active(true)
                .width(WAITING_RING)
                .height(WAITING_RING)
                .automation_name("Looking for the service"),
        ))
        .into(),
        widgets::caption(
            "Windows asks for administrator rights. If the service isn't installed yet, it is installed first. SysPilot keeps looking for the service and continues by itself once it answers. You can also run \"syspilot-svc install\" in an administrator terminal.",
        )
        .into(),
    ];
    children.extend(notice(app));
    centred(children)
}

/// Something unexpected stands between the app and the service.
pub fn failed(app: &App, message: &str) -> View {
    let mut children: Vec<View> = vec![
        title("SysPilot can't talk to its service").into(),
        widgets::banner(Tone::Bad, app.palette, message, None),
        widgets::caption("SysPilot tries again every few seconds.").into(),
    ];
    children.extend(notice(app));
    centred(children)
}
