//! Time and language: the time zone and the clock, the user's languages,
//! keyboards and formats, and the region tweaks (clock and spelling).

use std::time::{SystemTime, UNIX_EPOCH};

use syspilot_proto::catalog::Category;
use syspilot_proto::region::{
    Language, RegionChoices, RegionConfig, RegionStatus, UserRegionStatus,
};
use windows_reactor::*;

use crate::app::{Action, App, Message, RegionInput};
use crate::model::region::{self as region_model, LanguageEdit};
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
fn list(items: Vec<String>, selected: Option<usize>, name: &str, enabled: bool) -> ComboBox {
    ComboBox::new()
        .items_source(items)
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
            CheckBox::new()
                .is_checked(kept)
                .is_enabled(app.can_change())
                .on_is_checked_changed(widgets::on_checked(context, |on| input(RegionInput::Keep(on))))
                .automation_name("Keep these settings")
                .min_width(0.0)
                .content("Keep these settings"),
            detail,
            CheckBox::new()
                .is_checked(sync)
                .is_enabled(app.can_change())
                .on_is_checked_changed(widgets::on_checked(context, |on| {
                    input(RegionInput::SyncAfterApplying(on))
                }))
                .automation_name("Sync the clock after applying")
                .min_width(0.0)
                .content("Sync the clock after applying"),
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
            switch(title, on, app.can_change(), on_toggled)
        }
        None => widgets::dim(model::UNKNOWN).into(),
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
            region_model::time_zone_names(choices),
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
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs());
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
    choices: &RegionChoices,
    language: &Language,
    first: bool,
    usable: bool,
    context: &ViewContext<App>,
) -> KeyedView {
    let name = region_model::language_name(Some(choices), &language.tag);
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
    let tag = language.tag.clone();
    let add_keyboard = list(
        region_model::keyboard_names(choices),
        None,
        &format!("Add a keyboard to {name}"),
        usable,
    )
    .placeholder_text("Add a keyboard")
    .on_selection_changed(
        context.callback(move |index| input(RegionInput::AddKeyboard(tag.clone(), index))),
    );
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
    choices: &RegionChoices,
    context: &ViewContext<App>,
) -> Vec<KeyedView> {
    let usable = app.can_change() && !user.applying;
    let mut content = Vec::new();
    if user.applying {
        content.push(KeyedView::new(
            "applying",
            widgets::banner(Tone::Neutral, app.palette, "Applying your language settings...", None),
        ));
    }
    content.push(KeyedView::new(
        "display-language",
        setting_with_wide_control(
            app.narrow(),
            "Windows display language",
            "The language of Windows' menus and messages. It changes the next time you sign in.",
            list(
                region_model::display_language_names(choices),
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
        content.push(language_card(choices, language, index == 0, usable, context));
    }
    content.push(KeyedView::new(
        "add-language",
        setting_with_wide_control(
            app.narrow(),
            "Add a language",
            "It gets the keyboard Windows has for it, which you can change above.",
            list(region_model::all_language_names(choices), None, "Add a language", usable)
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
                region_model::default_keyboard_items(choices, user),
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
                region_model::all_language_names(choices),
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
                region_model::location_names(choices),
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
    let title = model::category_name(Category::Region);
    let subtitle = model::category_blurb(Category::Region);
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
        (None, Some(_)) => content.push(KeyedView::new("loading", widgets::dim("Loading the languages Windows has..."))),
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
