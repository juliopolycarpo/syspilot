//! One module per page. Each turns the app's state into a view and sends
//! messages back; none of them keeps state or talks to the backend.

pub mod custom;
pub mod fans;
pub mod find;
pub mod history;
pub mod home;
pub mod offline;
pub mod performance;
pub mod power;
pub mod processes;
pub mod region;
pub mod sensors;
pub mod settings;
pub mod system;
pub mod tuning;
pub mod tweaks;

use syspilot_text::Text;
use windows_reactor::*;

use crate::app::{Action, App, Message, Press};
use crate::model::{self, Tone};
use crate::widgets;

/// The banner for kept settings that SysPilot stopped putting back, with
/// "Apply again" sending `apply`. Someone who can't change anything gets no
/// button.
fn held_back_banner(
    app: &App,
    action: &Action,
    apply: Message,
    text: &str,
    context: &ViewContext<App>,
) -> View {
    let again = app.can_change().then(|| {
        Button::new()
            .is_enabled(app.can_start(action))
            .on_click(context.message(apply))
            .content(model::apply_again(app.language))
            .into()
    });
    widgets::banner(Tone::Caution, app.palette, text, again)
}

/// The "Keep these settings" check box of a page, sending `changed`.
fn keep_check_box(
    app: &App,
    checked: bool,
    changed: fn(bool) -> Message,
    context: &ViewContext<App>,
) -> CheckBox {
    widgets::check_box(
        model::keep_these_settings(app.language),
        checked,
        app.can_change(),
        widgets::on_checked(context, changed),
    )
}

/// The button that opens the sensor driver's page at `url`.
fn get_pawnio(app: &App, url: &str, context: &ViewContext<App>) -> View {
    Button::new()
        .on_click(app.press(Press::OpenLink(url.to_owned()), context))
        .content(app.language.pick(Text {
            en: "Get PawnIO",
            pt_br: "Obter o PawnIO",
            es: "Obtener PawnIO",
            fr: "Obtenir PawnIO",
        }))
        .tooltip(url)
}
