//! Time and language: the time zone and the clock, the user's languages,
//! keyboards and formats, and the region tweaks (clock and spelling).

use std::rc::Rc;

use syspilot_proto::catalog::Category;
use syspilot_proto::region::{Language, RegionConfig, RegionStatus, UserRegionStatus};
use windows_reactor::*;

use crate::app::{Action, App, Message, RegionInput};
use crate::model::region::{self as region_model, LanguageEdit, LoadedChoices, Names};
use crate::model::{self, Tone};
use crate::pages::settings::{setting, setting_with_wide_control};
use crate::pages::tweaks::{self, switch};
use crate::widgets::{self, GAP_SMALL, GAP_TIGHT};

/// Width of a list, so that the lists of the page line up.
const LIST_WIDTH: f64 = 300.0;

fn input(input: RegionInput) -> Message {
    Message::Region(input)
}

/// A list named `name` for screen readers.
fn list(items: &Names, selected: Option<usize>, name: &str, enabled: bool) -> ComboBox {
    ComboBox::new()
        .items_source(items.iter().cloned())
        .selected_index(selected)
        .is_enabled(enabled)
        .automation_name(name)
        .width(LIST_WIDTH)
}

/// "Keep these settings" and "Sync the clock after applying", or for
/// someone who can't read the profile, who can choose.
fn keep(app: &App, config: Option<&RegionConfig>, context: &ViewContext<App>) -> View {
    let detail = widgets::dim(region_model::keep_detail(config));
    let Some(config) = config else { return widgets::card().content(detail).into() };
    let kept = app.standing(region_model::KEEP_SWITCH, config.enforce);
    let sync = app.standing(region_model::SYNC_SWITCH, config.sync_clock);
    widgets::card().content(
        StackPanel::new().spacing(GAP_TIGHT).children((
            widgets::check_box(
                "Keep these settings",
                kept,
                app.can_change(),
                widgets::on_checked(context, |on| input(RegionInput::Keep(on))),
            ),
            detail,
            widgets::check_box(
                "Sync the clock after applying",
                sync,
                app.can_change(),
                widgets::on_checked(context, |on| input(RegionInput::SyncAfterApplying(on))),
            ),
            widgets::dim(
                "Syncs the clock with the internet after each change here, when Windows starts, when the PC wakes up, and when settings are put back. This fixes a clock that another operating system or a BIOS reset left wrong.",
            ),
        )),
    ).into()
}

/// A switch of the page, or "Unknown" for one the service couldn't read.
fn region_switch(
    app: &App,
    title: &str,
    detail: &str,
    key: &str,
    reported: Option<bool>,
    on_toggled: Callback<bool>,
) -> View {
    let control: View = match reported {
        Some(reported) => {
            let on = app.standing(key, reported);
            switch(title, on, app.can_change(), app.language, on_toggled)
        }
        None => widgets::dim(model::unknown(app.language)).into(),
    };
    setting(title, detail, control)
}

/// The time zone, whether Windows sets it and the time, and the clock.
fn date_and_time(app: &App, region: &RegionStatus, context: &ViewContext<App>) -> Vec<KeyedView> {
    let auto_zone = app
        .pending
        .get(region_model::AUTO_TIME_ZONE_SWITCH)
        .copied()
        .or(region.auto_time_zone)
        .unwrap_or(false);
    let zone: View = match &app.region_choices {
        Some(choices) => list(
            &choices.time_zone_list,
            region_model::time_zone_index(choices, region),
            "Time zone",
            app.can_change() && !auto_zone,
        )
        .on_selection_changed(context.callback(|index| input(RegionInput::TimeZone(index))))
        .into(),
        None => widgets::strong(region.time_zone.as_deref().unwrap_or(model::UNKNOWN)).into(),
    };
    let zone_detail = if auto_zone {
        "Windows sets it from where the PC is. Turn that off to pick one."
    } else {
        "The zone the clock shows the time of."
    };
    let now = model::unix_now();
    let mut clock_text = vec![
        KeyedView::new("title", widgets::strong("Sync the clock")),
        KeyedView::new("detail", widgets::dim(region_model::clock_text(&region.clock, now))),
    ];
    if let Some(problem) = &region.clock.problem {
        let caution = widgets::toned(widgets::body(problem), Tone::Caution, app.palette);
        clock_text.push(KeyedView::new("problem", caution));
    }
    let sync_now = app.snapshot.elevated.then(|| {
        Button::new()
            .is_enabled(app.can_change() && !region.clock.syncing)
            .on_click(context.message(input(RegionInput::SyncNow)))
            .content("Sync now")
            .into()
    });
    vec![
        KeyedView::new("time-heading", widgets::heading("Date and time")),
        KeyedView::new(
            "auto-time-zone",
            region_switch(
                app,
                "Set the time zone automatically",
                "Windows picks the zone from where the PC is.",
                region_model::AUTO_TIME_ZONE_SWITCH,
                region.auto_time_zone,
                context.callback(|on| input(RegionInput::AutoTimeZone(on))),
            ),
        ),
        KeyedView::new(
            "time-zone",
            setting_with_wide_control(app.narrow(), "Time zone", zone_detail, zone),
        ),
        KeyedView::new(
            "auto-time",
            region_switch(
                app,
                "Set the time automatically",
                "Windows keeps the clock in step with a time server on the internet.",
                region_model::AUTO_TIME_SWITCH,
                region.auto_time,
                context.callback(|on| input(RegionInput::AutoTime(on))),
            ),
        ),
        KeyedView::new(
            "sync",
            widgets::card().content(widgets::beside_optional(
                StackPanel::new().spacing(GAP_TIGHT).keyed_children(clock_text),
                sync_now,
            )),
        ),
    ]
}

/// One language: its name, its keyboards each with Remove, a list to add a
/// keyboard from, and Move up and Remove.
fn language_card(
    app: &App,
    choices: &LoadedChoices,
    language: &Language,
    first: bool,
    usable: bool,
    context: &ViewContext<App>,
) -> KeyedView {
    let name = region_model::language_name(Some(&**choices), &language.tag);
    let mut lines = vec![KeyedView::new("name", widgets::strong(&name))];
    for tip in &language.keyboards {
        let keyboard = choices.keyboard_name(tip);
        let remove = LanguageEdit::RemoveKeyboard(language.tag.clone(), tip.clone());
        let row = widgets::beside(
            widgets::body(&keyboard).vertical_alignment(VerticalAlignment::Center),
            Button::new()
                .is_enabled(usable && language.keyboards.len() > 1)
                .automation_name(format!("Remove the {keyboard} keyboard from {name}"))
                .on_click(context.message(input(RegionInput::Languages(remove))))
                .content("Remove"),
        );
        lines.push(KeyedView::new(format!("keyboard-{tip}"), row));
    }
    let add_keyboard =
        list(&choices.keyboard_list, None, &format!("Add a keyboard to {name}"), usable)
            .placeholder_text("Add a keyboard")
            .on_selection_changed(app.add_keyboard(&language.tag, context));
    let (up, remove) =
        (LanguageEdit::MoveUp(language.tag.clone()), LanguageEdit::Remove(language.tag.clone()));
    let buttons =
        StackPanel::new().orientation(Orientation::Horizontal).spacing(GAP_SMALL).children((
            Button::new()
                .is_enabled(usable && !first)
                .automation_name(format!("Move {name} up"))
                .on_click(context.message(input(RegionInput::Languages(up))))
                .content("Move up"),
            Button::new()
                .is_enabled(usable)
                .automation_name(format!("Remove {name}"))
                .on_click(context.message(input(RegionInput::Languages(remove))))
                .content("Remove"),
        ));
    lines.push(KeyedView::new("add-keyboard", add_keyboard));
    lines.push(KeyedView::new("buttons", buttons));
    let view = widgets::card().content(StackPanel::new().spacing(GAP_SMALL).keyed_children(lines));
    KeyedView::new(format!("language-{}", language.tag), view)
}

/// The user's display language, languages and keyboards, format and
/// country or region.
fn language_and_keyboard(
    app: &App,
    user: &UserRegionStatus,
    choices: &LoadedChoices,
    context: &ViewContext<App>,
) -> Vec<KeyedView> {
    // Off while the last edit of the languages is applied or not shown yet:
    // the next one is built from the list as reported.
    let usable = app.can_edit_languages();
    let mut content = Vec::new();
    if user.applying {
        content.push(KeyedView::new(
            "applying",
            widgets::banner(Tone::Neutral, app.palette, region_model::APPLYING_LANGUAGES, None),
        ));
    }
    content.push(KeyedView::new(
        "display-language",
        setting_with_wide_control(
            app.narrow(),
            "Windows display language",
            "The language of Windows' menus and messages. It changes the next time you sign in.",
            list(
                &choices.display_language_list,
                region_model::display_language_index(choices, user),
                "Windows display language",
                usable,
            )
            .on_selection_changed(
                context.callback(|index| input(RegionInput::DisplayLanguage(index))),
            ),
        ),
    ));
    content.push(KeyedView::new("languages-heading", widgets::strong("Languages and keyboards")));
    content.push(KeyedView::new(
        "languages-detail",
        widgets::dim("Apps that use your language take the first one they know. Keyboards switch with Windows key+Space."),
    ));
    for (index, language) in user.languages.iter().enumerate() {
        content.push(language_card(app, choices, language, index == 0, usable, context));
    }
    content.push(KeyedView::new(
        "add-language",
        setting_with_wide_control(
            app.narrow(),
            "Add a language",
            "It gets the keyboard Windows has for it, which you can change above.",
            list(&choices.language_list, None, "Add a language", usable)
                .placeholder_text("Pick a language")
                .on_selection_changed(
                    context.callback(|index| input(RegionInput::AddLanguage(index))),
                ),
        ),
    ));
    content.push(KeyedView::new(
        "default-keyboard",
        setting_with_wide_control(
            app.narrow(),
            "Default keyboard",
            "The keyboard every app starts with. If something else changes it while these settings are kept, SysPilot puts it back.",
            list(
                &region_model::default_keyboard_items(choices, user).into_iter().map(Rc::from).collect(),
                Some(region_model::default_keyboard_index(user)),
                "Default keyboard",
                usable,
            )
            .on_selection_changed(
                context.callback(|index| input(RegionInput::DefaultKeyboard(index))),
            ),
        ),
    ));
    content.push(KeyedView::new(
        "format",
        setting_with_wide_control(
            app.narrow(),
            "Regional format",
            "How dates, times, numbers and money are written.",
            list(
                &choices.language_list,
                region_model::format_index(choices, user),
                "Regional format",
                usable,
            )
            .on_selection_changed(context.callback(|index| input(RegionInput::Format(index)))),
        ),
    ));
    content.push(KeyedView::new(
        "location",
        setting_with_wide_control(
            app.narrow(),
            "Country or region",
            "Apps and the Microsoft Store use it to show what's local.",
            list(
                &choices.location_list,
                region_model::location_index(choices, user),
                "Country or region",
                usable,
            )
            .on_selection_changed(context.callback(|index| input(RegionInput::Location(index)))),
        ),
    ));
    content
}

/// The Time and language page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let title = model::category_name(Category::Region, app.language);
    let subtitle = model::category_blurb(Category::Region, app.language);
    let Some(region) = app.region_status() else {
        return widgets::page(
            title,
            subtitle,
            [KeyedView::new(
                "empty",
                widgets::dim("The service reports nothing about the time and language."),
            )],
        );
    };
    let mut content = vec![KeyedView::new("keep", keep(app, app.region_config(), context))];
    if region.held_back {
        // Left out for a standard user, as on the Power page.
        let again = app.can_change().then(|| {
            Button::new()
                .is_enabled(app.can_start(&Action::ApplyRegion))
                .on_click(context.message(input(RegionInput::ApplyAgain)))
                .content("Apply again")
                .into()
        });
        content.push(KeyedView::new(
            "held-back",
            widgets::banner(Tone::Caution, app.palette, region_model::HELD_BACK_TEXT, again),
        ));
    }
    if let Some(problem) = &region.problem {
        content.push(KeyedView::new(
            "problem",
            widgets::banner(Tone::Bad, app.palette, problem.clone(), None),
        ));
    }
    content.extend(date_and_time(app, region, context));
    content.push(KeyedView::new("language-heading", widgets::heading("Language and keyboard")));
    match (&app.region_choices, &region.user) {
        (Some(choices), Some(user)) => content.extend(language_and_keyboard(app, user, choices, context)),
        (None, Some(_)) => content.push(KeyedView::new("loading", widgets::dim(region_model::LANGUAGES_LOADING))),
        (_, None) => content.push(KeyedView::new(
            "no-user",
            widgets::dim(
                "SysPilot couldn't read your language settings. It reads them for the account that runs this app, while it's signed in.",
            ),
        )),
    }
    content.extend(tweaks::listing(app, Category::Region, context));
    widgets::page(title, subtitle, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Snapshot;

    fn names(items: &[&str]) -> Names {
        items.iter().copied().map(Rc::from).collect()
    }

    #[test]
    fn a_list_has_the_items_selection_name_and_width_the_page_lines_up() {
        let items = names(&["(UTC) Coordinated Universal Time", "(UTC-03:00) Brasilia"]);
        let first: View = list(&items, Some(1), "Time zone", true).into();
        let expected: View = ComboBox::new()
            .items_source(["(UTC) Coordinated Universal Time", "(UTC-03:00) Brasilia"])
            .selected_index(Some(1))
            .is_enabled(true)
            .automation_name("Time zone")
            .width(LIST_WIDTH)
            .into();
        // That the names are shared between draws is checked on
        // `LoadedChoices`, where `Rc::ptr_eq` can see it; a `ComboBox` doesn't
        // expose its items.
        assert_eq!(
            first, expected,
            "(list): expected the items, selection, name and width the page lines up | received: {first:?}"
        );
    }

    #[test]
    fn a_switch_shows_what_the_service_reports_until_the_user_has_chosen() {
        let mut app = App::showing(Snapshot::default());
        let on_toggled = Callback::new(|_: bool| {});
        let key = region_model::AUTO_TIME_SWITCH;
        let drawn = |app: &App, reported| {
            region_switch(
                app,
                "Set the time automatically",
                "A detail.",
                key,
                reported,
                on_toggled.clone(),
            )
        };
        let expected = |on| {
            setting(
                "Set the time automatically",
                "A detail.",
                switch(
                    "Set the time automatically",
                    on,
                    true,
                    syspilot_text::Language::English,
                    on_toggled.clone(),
                ),
            )
        };
        assert_eq!(
            drawn(&app, Some(true)),
            expected(true),
            "(reported on, nothing chosen): expected the switch on"
        );
        app.pending.insert(key.to_owned(), false);
        assert_eq!(
            drawn(&app, Some(true)),
            expected(false),
            "(reported on, user chose off): expected the switch to stand where the user put it"
        );
    }

    #[test]
    fn a_switch_the_service_could_not_read_says_unknown_in_place_of_the_control() {
        let app = App::showing(Snapshot::default());
        let received = region_switch(
            &app,
            "Set the time automatically",
            "A detail.",
            region_model::AUTO_TIME_SWITCH,
            None,
            Callback::new(|_: bool| {}),
        );
        let expected =
            setting("Set the time automatically", "A detail.", widgets::dim(model::UNKNOWN));
        assert_eq!(
            received, expected,
            "(switch not read): expected the Unknown text | received: {received:?}"
        );
    }
}
