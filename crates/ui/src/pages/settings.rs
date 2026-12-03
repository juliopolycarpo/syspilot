//! Settings of the app and the service, and what this installation is.

use syspilot_proto::message::{ServiceStatus, UpdateState};
use syspilot_proto::profile::UpdateMode;
use windows_reactor::*;

use crate::app::{Action, App, Message};
use crate::model::{self, ViewLevel};
use crate::pages::sensors::hardware_access;
use crate::pages::tweaks::switch;
use crate::preferences::Theme;
use crate::widgets::{self, GAP_SMALL, GAP_TIGHT};

/// Key under which the logging switch waits for the service's answer.
pub const LOGGING_SWITCH: &str = "settings.logging";
/// Key under which a logging interval request is counted while it waits for
/// the service's answer. No switch shows it: it keeps the app from dropping
/// an interval that undoes one still out.
pub const LOGGING_INTERVAL: &str = "settings.logging-interval";
/// Where the project lives.
const PROJECT_LINK: &str = "https://github.com/juliopolycarpo/syspilot";

/// Width of the slider for the seconds between log rows.
const INTERVAL_SLIDER_WIDTH: f64 = 180.0;
/// Width of the number box beside that slider.
const INTERVAL_BOX_WIDTH: f64 = 96.0;
/// Width kept for the "s" after that number box.
const UNIT_LABEL_WIDTH: f64 = 16.0;
/// The least width of the list of update modes, so the longest one fits.
const UPDATE_MODE_MIN_WIDTH: f64 = 260.0;
/// The least width of the list of colour themes.
const THEME_MIN_WIDTH: f64 = 200.0;

/// What a setting is: its title and a line about it.
fn setting_text(title: &str, detail: impl AsRef<str>) -> View {
    StackPanel::new()
        .spacing(GAP_TIGHT)
        .children((widgets::strong(title), widgets::dim(detail)))
        .into()
}

/// A setting: what it is on the left, its control on the right. For a
/// control that is small, such as a switch; see [`setting_with_wide_control`].
pub(crate) fn setting(title: &str, detail: impl AsRef<str>, control: impl Into<View>) -> View {
    widgets::card().content(widgets::beside(setting_text(title, detail), control)).into()
}

/// Like [`setting`], for a control that needs much of the row, such as a
/// list or a slider: in a `narrow` window it goes under the text.
pub(crate) fn setting_with_wide_control(
    narrow: bool,
    title: &str,
    detail: impl AsRef<str>,
    control: impl Into<View>,
) -> View {
    widgets::card()
        .content(widgets::beside_or_below(narrow, setting_text(title, detail), control))
        .into()
}

/// What the logging switch does. The service's status names the folder, and
/// the status arrives after the page is shown, so the line leaves the folder
/// out until then.
fn logging_detail(folder: Option<&str>) -> String {
    match folder {
        Some(folder) => format!(
            "Writes the readings to CSV files in {folder}, also while this window is closed."
        ),
        None => "Writes the readings to CSV files, also while this window is closed.".to_owned(),
    }
}

fn logging(app: &App, context: &ViewContext<App>) -> View {
    let Some(profile) = &app.snapshot.profile else {
        return widgets::card()
            .content(widgets::dim("Sensor logging can be set up by administrators."))
            .into();
    };
    let folder = app.snapshot.status.as_ref().map(|status| status.log_dir.as_str());
    let on = app.standing(LOGGING_SWITCH, profile.logging.enabled);
    StackPanel::new()
        .spacing(GAP_SMALL)
        .children((
            setting(
                "Record sensor readings",
                logging_detail(folder),
                switch(
                    "Record sensor readings",
                    on,
                    app.can_change(),
                    context.callback(Message::LoggingEnabled),
                ),
            ),
            setting_with_wide_control(
                app.narrow(),
                "Seconds between rows",
                "How often a row is written (1 to 3600 s). Old files are removed automatically.",
                Grid::new()
                    .columns([GridLength::Auto, GridLength::Auto])
                    .column_spacing(GAP_SMALL)
                    .children((
                        widgets::slider_with_number_box(
                            widgets::NumericRange {
                                min: 1.0,
                                max: 3600.0,
                                value: f64::from(
                                    app.logging_interval_shown(profile.logging.interval_secs),
                                ),
                            },
                            app.can_change(),
                            Some(INTERVAL_SLIDER_WIDTH),
                            INTERVAL_BOX_WIDTH,
                            (
                                "Seconds between rows slider".to_owned(),
                                "Seconds between rows".to_owned(),
                            ),
                            (
                                context.callback(|value| Message::LoggingInterval(Some(value))),
                                context.callback(Message::LoggingInterval),
                            ),
                        ),
                        widgets::dim("s")
                            .min_width(UNIT_LABEL_WIDTH)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1),
                    )),
            ),
            Button::new()
                .on_click(context.message(Message::OpenLogs))
                .horizontal_alignment(HorizontalAlignment::Left)
                .content("Open the sensor log folder"),
        ))
        .into()
}

/// How SysPilot updates itself and where that stands.
fn updates(app: &App, status: &ServiceStatus, context: &ViewContext<App>) -> View {
    let update = &status.update;
    let (text, tone) = model::update_text(update, model::unix_now());
    let standing = widgets::toned(widgets::body(text), tone, app.palette);
    // A copy that does not update itself has nothing to choose or to start.
    if update.state == UpdateState::Unavailable {
        return widgets::card().content(standing).into();
    }
    let found = matches!(update.state, UpdateState::Available { .. });
    let busy = matches!(update.state, UpdateState::Checking | UpdateState::Installing);
    // Also disabled while the app's own request is out: the service
    // reports Checking or Installing only after it has the request.
    let button = Button::new().is_enabled(app.can_start(&Action::Update) && !busy);
    let act = if found {
        button
            .style(ButtonStyle::Accent)
            .on_click(context.message(Message::InstallUpdate))
            .content("Update now")
    } else {
        button.on_click(context.message(Message::CheckForUpdate)).content("Check now")
    };
    let mode = UpdateMode::ALL.iter().position(|mode| *mode == update.mode);
    StackPanel::new()
        .spacing(GAP_SMALL)
        .children((
            setting_with_wide_control(
                app.narrow(),
                "New versions",
                model::update_mode_detail(update.mode),
                ComboBox::new()
                    .items_source(UpdateMode::ALL.map(model::update_mode_name))
                    .selected_index(mode)
                    .is_enabled(app.can_change())
                    .automation_name("New versions")
                    .min_width(UPDATE_MODE_MIN_WIDTH)
                    .on_selection_changed(context.callback(Message::PickUpdateMode)),
            ),
            widgets::card().content(widgets::beside(
                standing.vertical_alignment(VerticalAlignment::Center),
                act,
            )),
        ))
        .into()
}

fn about(app: &App, context: &ViewContext<App>) -> View {
    let mut rows = vec![("App", env!("CARGO_PKG_VERSION").to_owned())];
    if let Some(status) = &app.snapshot.status {
        rows.push(("Service", status.version.clone()));
        rows.push(("Running for", model::duration_text(status.uptime_secs)));
        rows.push(("Windows build", status.os_build.to_string()));
        if status.console || status.instance != syspilot_proto::PRODUCT_NAME {
            let mode = if status.console { "console run" } else { "service" };
            rows.push(("Instance", format!("{} ({mode})", status.instance)));
        }
    }
    rows.push(("License", "GPL-3.0-or-later. SysPilot comes with no warranty.".to_owned()));
    let facts =
        rows.into_iter().map(|(label, value)| KeyedView::new(label, widgets::fact(label, value)));
    widgets::card()
        .content(StackPanel::new().spacing(GAP_SMALL).children((
            StackPanel::new().spacing(GAP_SMALL).keyed_children(facts),
            widgets::link(
                "Source code, documentation and issues",
                PROJECT_LINK,
                context.message(Message::OpenLink(PROJECT_LINK.to_owned())),
            ),
        )))
        .into()
}

/// The settings page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let theme = Theme::ALL.iter().position(|theme| *theme == app.preferences.theme);
    let mut content = vec![
        KeyedView::new(
            "level",
            setting_with_wide_control(
                app.narrow(),
                "Advanced settings",
                "Off by default; remembers your choice. Adds technical detail, fans, tuning, custom actions and history. You can also toggle this in the title bar.",
                widgets::check_box(
                    model::SHOW_ADVANCED,
                    app.level() == ViewLevel::Advanced,
                    true,
                    widgets::on_checked(context, Message::ShowAdvanced),
                ),
            ),
        ),
        KeyedView::new(
            "theme",
            setting_with_wide_control(
                app.narrow(),
                "Colors",
                "Light, dark, or the same as Windows.",
                ComboBox::new()
                    .items_source(Theme::ALL.map(Theme::name))
                    .selected_index(theme)
                    .automation_name("Colors")
                    .min_width(THEME_MIN_WIDTH)
                    .on_selection_changed(context.callback(Message::PickTheme)),
            ),
        ),
        KeyedView::new("logging-heading", widgets::heading("Sensor log")),
        KeyedView::new("logging", logging(app, context)),
    ];
    if let Some(status) = &app.snapshot.status {
        content.push(KeyedView::new("updates-heading", widgets::heading("Updates")));
        content.push(KeyedView::new("updates", updates(app, status, context)));
        content.push(KeyedView::new("access-heading", widgets::heading("Hardware access")));
        content.push(KeyedView::new("access", hardware_access(app, status, context)));
    }
    content.push(KeyedView::new("about-heading", widgets::heading("About")));
    content.push(KeyedView::new("about", about(app, context)));
    widgets::page(
        "Settings",
        "How SysPilot looks, what it records and how it stays current.",
        content,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control() -> View {
        TextBlock::new().text("Control").into()
    }

    #[test]
    fn a_setting_with_a_wide_control_is_a_plain_setting_in_a_wide_window() {
        assert_eq!(
            setting_with_wide_control(false, "Colors", "Light or dark.", control()),
            setting("Colors", "Light or dark.", control()),
            "(wide window): expected the control beside the text, as for a small control"
        );
    }

    #[test]
    fn a_setting_with_a_wide_control_moves_it_under_the_text_in_a_narrow_window() {
        assert_ne!(
            setting_with_wide_control(true, "Colors", "Light or dark.", control()),
            setting("Colors", "Light or dark.", control()),
            "(narrow window): expected the control under the text"
        );
    }

    #[test]
    fn the_logging_line_names_the_folder_only_when_the_status_is_in() {
        assert_eq!(
            logging_detail(Some(r"C:\ProgramData\SysPilot\logs")),
            r"Writes the readings to CSV files in C:\ProgramData\SysPilot\logs, also while this window is closed.",
            "(status in): expected the folder named"
        );
        let received = logging_detail(None);
        assert_eq!(
            received, "Writes the readings to CSV files, also while this window is closed.",
            "(status not in): expected no folder, not an empty one | received: {received:?}"
        );
    }
}
