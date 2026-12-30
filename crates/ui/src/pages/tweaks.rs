//! The tweaks of one category.

use syspilot_proto::catalog::Category;
use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{Action, App, Flip, Message, Press};
use crate::keys;
use crate::model::{self, Tone, TweakDetails, TweakRow, ViewLevel};
use crate::widgets::{self, GAP_MEDIUM, GAP_SMALL, GAP_TIGHT};

/// A switch with fixed labels in `language` (the control's own follow the
/// Windows display language, which would mix languages).
pub fn switch(
    name: &str,
    on: bool,
    usable: bool,
    language: Language,
    on_toggled: Callback<bool>,
) -> View {
    switch_control(name, on, usable, language).on_toggled(on_toggled).into()
}

/// [`switch`] with no handler, for one that only shows a state.
pub fn switch_control(name: &str, on: bool, usable: bool, language: Language) -> ToggleSwitch {
    ToggleSwitch::new()
        .is_on(on)
        .is_enabled(usable)
        .automation_name(name)
        .min_width(0.0)
        .vertical_alignment(VerticalAlignment::Center)
        .on_content(language.pick(Text {
            en: "On",
            pt_br: "Ativado",
            es: "Activado",
            fr: "Activé",
        }))
        .off_content(language.pick(Text {
            en: "Off",
            pt_br: "Desativado",
            es: "Desactivado",
            fr: "Désactivé",
        }))
}

/// Width of the list of a tweak's choices.
const CHOICES_WIDTH: f64 = 220.0;

/// The list of the choices of an entry that offers several, after a first
/// line that keeps none of them.
fn choice_list(
    row: &TweakRow,
    line: Option<usize>,
    usable: bool,
    language: Language,
    on_pick: Callback<Option<usize>>,
) -> ComboBox {
    let lines =
        std::iter::once(model::leave_alone(language).to_owned()).chain(row.choices.iter().cloned());
    ComboBox::new()
        .items_source(lines)
        .selected_index(line)
        .is_enabled(usable)
        .automation_name(&row.title)
        .width(CHOICES_WIDTH)
        .vertical_alignment(VerticalAlignment::Center)
        .on_selection_changed(on_pick)
}

/// Title, state and summary on the left; the switch, or the list of what to
/// choose from, on the right.
fn summary(app: &App, row: &TweakRow, context: &ViewContext<App>) -> View {
    let mut title_line: Vec<KeyedView> = vec![KeyedView::new("title", widgets::strong(&row.title))];
    if let Some(badge) = &row.badge {
        title_line.push(KeyedView::new("badge", widgets::badge(badge, app.palette)));
    }
    let mut text: Vec<KeyedView> = vec![
        KeyedView::new("title-line", widgets::title_line(app.narrow(), title_line)),
        KeyedView::new("summary", widgets::dim(&row.summary)),
    ];
    if let Some(effect) = row.effect.as_ref().filter(|_| row.enabled) {
        text.push(KeyedView::new("effect", widgets::body(effect)));
    }
    if let Some(note) = &row.note {
        let tone = row.badge.as_ref().map_or(Tone::Neutral, |badge| badge.tone);
        text.push(KeyedView::new("note", widgets::toned(widgets::body(note), tone, app.palette)));
    }
    if let Some(needs) = &row.needs {
        text.push(KeyedView::new("needs", widgets::caption(needs.clone())));
    }
    if row.restored > 0 && row.enabled {
        text.push(KeyedView::new(
            "restored",
            widgets::caption(syspilot_text::format::restored_times(app.language, row.restored)),
        ));
    }

    let usable = row.available && app.can_change();
    let control = (!row.audit).then(|| {
        if !row.choices.is_empty() {
            let on_pick = app.choose_from(&row.id, context);
            let line = app.choice_line(&row.id);
            return choice_list(row, line, usable, app.language, on_pick).into();
        }
        switch(
            &row.title,
            app.switch_position(&row.id),
            usable,
            app.language,
            app.flip(Flip::Toggle(row.id.clone()), context),
        )
    });
    Border::new()
        .opacity(if row.available || row.audit { 1.0 } else { widgets::UNAVAILABLE })
        .content(widgets::beside_optional(
            StackPanel::new().spacing(GAP_TIGHT).keyed_children(text),
            control,
        ))
        .into()
}

/// What the Advanced level adds: mechanism, risk, the exact settings with
/// their current values, and the source.
fn details(app: &App, row: &TweakRow, details: &TweakDetails, context: &ViewContext<App>) -> View {
    let mut lines: Vec<KeyedView> = details
        .facts
        .iter()
        .map(|(label, value)| KeyedView::new(*label, widgets::fact(*label, value)))
        .collect();
    let language = app.language;
    for (index, (setting, current)) in details.settings.iter().enumerate() {
        let label = if index == 0 {
            language.pick(Text { en: "Sets", pt_br: "Define", es: "Establece", fr: "Définit" })
        } else {
            ""
        };
        let value = if current.is_empty() {
            setting.clone()
        } else {
            let now =
                language.pick(Text { en: "Now", pt_br: "Agora", es: "Ahora", fr: "Actuellement" });
            format!("{setting}\n{now}{} {current}", syspilot_text::format::colon(language))
        };
        lines.push(KeyedView::new(format!("setting-{index}"), widgets::fact(label, value)));
    }
    lines.push(KeyedView::new("id", widgets::fact("ID", &row.id)));

    let mut actions: Vec<KeyedView> = vec![KeyedView::new(
        "source",
        widgets::link(
            language.pick(Text {
                en: "Microsoft's documentation",
                pt_br: "Documentação da Microsoft",
                es: "Documentación de Microsoft",
                fr: "Documentation de Microsoft",
            }),
            details.source.clone(),
            app.press(Press::OpenLink(details.source.clone()), context),
        ),
    )];
    let stuck = row.badge.as_ref().is_some_and(|badge| badge.tone != Tone::Good);
    if row.enabled && stuck && app.can_change() {
        actions.push(KeyedView::new(
            "reapply",
            Button::new()
                .is_enabled(app.can_start(&Action::Reapply(row.id.clone())))
                .on_click(app.press(Press::Reapply(row.id.clone()), context))
                .automation_name(model::tweak_apply_again_name(&row.title, language))
                .content(model::apply_again(language)),
        ));
    }
    lines.push(KeyedView::new(
        "actions",
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(GAP_SMALL)
            .keyed_children(actions),
    ));
    StackPanel::new().spacing(GAP_SMALL).keyed_children(lines).into()
}

/// The entry the user came to the page of `category` for, marked, to be
/// listed before everything else. [`listing`] leaves it out.
pub fn sought(app: &App, category: Category, context: &ViewContext<App>) -> Option<KeyedView> {
    let id = app.sought_entry.as_deref()?;
    let found = model::sought_row(&app.snapshot, category, id, app.language)?;
    let framed = widgets::frame().content(row_view(app, &found, context));
    Some(KeyedView::new("sought", framed))
}

pub fn row(app: &App, row: &TweakRow, context: &ViewContext<App>) -> KeyedView {
    KeyedView::new(row.id.clone(), row_view(app, row, context))
}

fn row_view(app: &App, row: &TweakRow, context: &ViewContext<App>) -> View {
    let summary = summary(app, row, context);
    if app.level() == ViewLevel::Advanced {
        // Details are built for an open row only: most of the page's rows
        // are closed, and a click on one sends `ShowDetails`, which draws
        // the page again with that row open and its details in place.
        let open = app.details_open.contains(&row.id);
        let content = open
            .then(|| model::tweak_details(&app.snapshot, &row.id, app.language))
            .flatten()
            .map(|found| details(app, row, &found, context));
        let details_name = match app.language {
            Language::English => format!("Details of {}", row.title),
            Language::PortugueseBrazil => format!("Detalhes de {}", row.title),
            Language::Spanish => format!("Detalles de {}", row.title),
            Language::French => format!("Détails de {}", row.title),
        };
        let expander = Expander::new()
            .is_expanded(open)
            .on_is_expanded_changed(app.flip(Flip::ShowDetails(row.id.clone()), context))
            .horizontal_alignment(HorizontalAlignment::Stretch)
            // Named, so that a screen reader says which tweak the details are
            // of; the switch inside carries the tweak's own title.
            .automation_name(details_name)
            .header(Border::new().padding(Thickness::xy(0.0, GAP_MEDIUM)).content(summary));
        match content {
            Some(content) => expander.content(content).into(),
            None => View::from(expander),
        }
    } else {
        widgets::card().content(summary).into()
    }
}

/// Width of the filter box over a long list.
const FILTER_WIDTH: f64 = 320.0;

/// The tweaks and checks of one category as they are listed on a page: a
/// filter on a long list, then the tweaks, then the checks under their own
/// heading. The Power page lists its category's tweaks with this too. The
/// entry the user came for is left out: [`sought`] has it.
pub fn listing(app: &App, category: Category, context: &ViewContext<App>) -> Vec<KeyedView> {
    let language = app.language;
    let level = app.level();
    let mut rows = model::tweak_rows(&app.snapshot, category, level, &app.filter, language);
    let mut content: Vec<KeyedView> = Vec::new();
    // With no filter the rows are every visible tweak: count them without
    // walking the catalog a second time.
    let unfiltered = if app.filter.trim().is_empty() {
        rows.len()
    } else {
        model::tweak_count(&app.snapshot, category, level)
    };
    rows.retain(|row| app.sought_entry.as_ref() != Some(&row.id));
    // A filter is only worth its space on a long list.
    if unfiltered > 8 {
        let mut filter_bar = vec![KeyedView::new(
            "box",
            // Escape clears the filter, as "Clear" does. Enter has nothing to
            // do: the list follows the text as it is typed.
            widgets::with_keys(
                TextBox::new()
                    .text(app.filter.clone())
                    .placeholder_text(language.pick(Text {
                        en: "Filter by name, description or ID",
                        pt_br: "Filtrar por nome, descrição ou ID",
                        es: "Filtrar por nombre, descripción o identificador",
                        fr: "Filtrer par nom, description ou identifiant",
                    }))
                    .on_text_changed(widgets::on_text(context, Message::Filter))
                    .automation_name(language.pick(Text {
                        en: "Filter",
                        pt_br: "Filtrar",
                        es: "Filtrar",
                        fr: "Filtrer",
                    }))
                    .width(FILTER_WIDTH),
                widgets::on_enter_escape(
                    context,
                    keys::filter(&app.filter),
                    Message::Filter(app.filter.clone()),
                    Message::Filter(String::new()),
                ),
            ),
        )];
        if !app.filter.is_empty() {
            filter_bar.push(KeyedView::new(
                "clear",
                Button::new().on_click(context.message(Message::Filter(String::new()))).content(
                    language.pick(Text {
                        en: "Clear",
                        pt_br: "Limpar",
                        es: "Borrar",
                        fr: "Effacer",
                    }),
                ),
            ));
            let shown = match language {
                Language::English => format!("{} of {unfiltered} shown", rows.len()),
                Language::PortugueseBrazil => format!("{} de {unfiltered} exibidos", rows.len()),
                Language::Spanish => format!("{} de {unfiltered} mostrados", rows.len()),
                Language::French => format!("{} sur {unfiltered} affichés", rows.len()),
            };
            filter_bar.push(KeyedView::new(
                "count",
                widgets::caption(shown).vertical_alignment(VerticalAlignment::Center),
            ));
        }
        content.push(KeyedView::new(
            "filter",
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(GAP_SMALL)
                .keyed_children(filter_bar),
        ));
    }
    let mut hidden = model::hidden_count(&app.snapshot, category, level, &app.filter, language);
    // The sought entry is shown whatever its level.
    if let Some(id) = &app.sought_entry {
        let advanced_one =
            app.snapshot.catalog.get(id).is_some_and(|tweak| {
                tweak.category == category && !model::visible_at(tweak, level)
            });
        hidden -= usize::from(advanced_one);
    }
    // A page with the sought entry on it isn't empty.
    if rows.is_empty() && app.sought_entry.is_none() {
        let nothing = if app.filter.trim().is_empty() {
            model::empty_listing_text(hidden, language).to_owned()
        } else {
            let query = app.filter.trim();
            match language {
                Language::English => format!("Nothing here matches \"{query}\"."),
                Language::PortugueseBrazil => format!("Nada aqui corresponde a \"{query}\"."),
                Language::Spanish => format!("Nada aquí coincide con \"{query}\"."),
                Language::French => format!("Rien ici ne correspond à «\u{a0}{query}\u{a0}»."),
            }
        };
        content.push(KeyedView::new("empty", widgets::dim(nothing)));
    }
    let (checks, tweaks): (Vec<&TweakRow>, Vec<&TweakRow>) = rows.iter().partition(|row| row.audit);
    for (section, members) in model::sections(&tweaks) {
        if !section.is_empty() {
            content.push(KeyedView::new(format!("section-{section}"), widgets::heading(section)));
        }
        content.extend(members.into_iter().map(|tweak| row(app, tweak, context)));
    }
    if !checks.is_empty() {
        content.push(KeyedView::new(
            "checks-heading",
            widgets::heading(language.pick(Text {
                en: "Checks",
                pt_br: "Verificações",
                es: "Comprobaciones",
                fr: "Vérifications",
            })),
        ));
        content.push(KeyedView::new(
            "checks-note",
            widgets::dim(language.pick(Text {
                en: "SysPilot only reports these. Windows or the BIOS decides them, so there is nothing to switch.",
                pt_br: "O SysPilot apenas informa estes itens. O Windows ou a BIOS os controlam, então não há nada para alternar.",
                es: "SysPilot solo informa de estos elementos. Los decide Windows o la BIOS, así que no hay nada que cambiar.",
                fr: "SysPilot se contente de les signaler. Windows ou le BIOS en décide, il n'y a donc rien à basculer.",
            })),
        ));
        content.extend(checks.into_iter().map(|check| row(app, check, context)));
    }
    if hidden > 0 {
        let filtered = !app.filter.trim().is_empty();
        content.push(KeyedView::new("hidden", hidden_line(app, hidden, filtered, context)));
    }
    content
}

/// The line that counts the entries left out at the Simple level, with the
/// button that shows them.
pub fn hidden_line(app: &App, hidden: usize, filtered: bool, context: &ViewContext<App>) -> View {
    widgets::beside_or_below(
        app.narrow(),
        widgets::dim(model::hidden_text(hidden, filtered, app.language))
            .vertical_alignment(VerticalAlignment::Center),
        Button::new()
            .on_click(context.message(Message::ShowAdvanced(true)))
            .content(model::show_advanced(app.language)),
    )
}

/// The page of one category.
pub fn view(app: &App, category: Category, context: &ViewContext<App>) -> View {
    let language = app.language;
    let mut content: Vec<KeyedView> = sought(app, category, context).into_iter().collect();
    if let Some(note) = model::category_note(category, language) {
        content.push(KeyedView::new("note", widgets::body(note)));
    }
    content.extend(listing(app, category, context));
    let subtitle = subtitle(app, category);
    widgets::page(model::category_name(category, language), &subtitle, content)
}

/// What a page of tweaks says under its title: what the category is about,
/// then how many of the tweaks shown at the level are on, when it shows any.
fn subtitle(app: &App, category: Category) -> String {
    let blurb = model::category_blurb(category, app.language);
    let count = model::category_count(&app.snapshot, category, app.level());
    match count_text(count, app.language) {
        Some(count) => format!("{blurb} {count}"),
        None => blurb.to_owned(),
    }
}

/// How many tweaks are on, of `all` that are shown. `None` when there are
/// none to count.
pub fn count_text((on, all): (usize, usize), language: Language) -> Option<String> {
    (all > 0).then(|| match language {
        Language::English => format!("{on} of {all} on."),
        Language::PortugueseBrazil => format!("{on} de {all} ativados."),
        Language::Spanish => format!("{on} de {all} activados."),
        Language::French => format!("{on} sur {all} activés."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_count_is_given_only_when_there_is_something_to_count() {
        assert_eq!(count_text((0, 0), Language::English), None);
        assert_eq!(count_text((2, 9), Language::English).as_deref(), Some("2 of 9 on."));
        assert_eq!(count_text((2, 9), Language::French).as_deref(), Some("2 sur 9 activés."));
    }

    #[test]
    fn the_subtitle_counts_the_tweaks_on_only_when_the_page_shows_some() {
        use crate::backend::Backend;
        use crate::demo::{DemoBackend, Scenario};
        use crate::model::Snapshot;

        let empty = App::showing(Snapshot::default());
        let blurb = model::category_blurb(Category::Performance, Language::English);
        let received = subtitle(&empty, Category::Performance);
        assert_eq!(
            received, blurb,
            "(no tweaks loaded): expected the blurb alone | received: {received:?}"
        );

        let snapshot = DemoBackend::new(Scenario::Healthy).load().unwrap_or_else(|failure| {
            panic!("(demo load): expected a snapshot | received: {failure:?}")
        });
        let app = App::showing(snapshot);
        let (on, all) = model::category_count(&app.snapshot, Category::Performance, app.level());
        let received = subtitle(&app, Category::Performance);
        let expected = format!("{blurb} {on} of {all} on.");
        assert!(all > 0, "(demo): expected performance tweaks | received: {all}");
        assert_eq!(
            received, expected,
            "(demo tweaks loaded): expected the blurb and the count | received: {received:?}"
        );
    }

    #[test]
    fn a_switch_is_the_shown_switch_with_a_handler() {
        let handler = Callback::new(|_on: bool| {});
        let expected: View = switch_control("Telemetry", true, true, Language::English)
            .on_toggled(handler.clone())
            .into();
        assert_eq!(
            switch("Telemetry", true, true, Language::English, handler),
            expected,
            "(switch): expected the shown switch plus the handler"
        );
    }

    #[test]
    fn the_list_of_choices_starts_with_leave_alone_and_is_named_after_the_tweak() {
        use crate::backend::Backend as _;
        use crate::demo::{DemoBackend, Scenario};
        let rows = model::tweak_rows(
            &DemoBackend::new(Scenario::Healthy).load().unwrap(),
            Category::Other,
            ViewLevel::Advanced,
            "",
            Language::English,
        );
        let row = rows.iter().find(|row| row.id == "other.transparency").unwrap();
        let handler = Callback::new(|_: Option<usize>| {});
        let expected = ComboBox::new()
            .items_source(["Leave alone", "On", "Off"])
            .selected_index(Some(2))
            .is_enabled(true)
            .automation_name("Transparency effects")
            .width(CHOICES_WIDTH)
            .vertical_alignment(VerticalAlignment::Center)
            .on_selection_changed(handler.clone());
        assert_eq!(choice_list(row, Some(2), true, Language::English, handler), expected);
    }

    #[test]
    fn a_shown_switch_is_named_has_fixed_labels_and_follows_usable() {
        let expected: View = ToggleSwitch::new()
            .is_on(false)
            .is_enabled(false)
            .automation_name("Follow curves")
            .min_width(0.0)
            .vertical_alignment(VerticalAlignment::Center)
            .on_content("On")
            .off_content("Off")
            .into();
        assert_eq!(
            View::from(switch_control("Follow curves", false, false, Language::English)),
            expected,
            "(shown switch): expected On and Off labels, its name, and no handler"
        );
    }
}
