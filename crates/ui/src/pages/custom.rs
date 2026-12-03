//! Custom actions: the user's own enforced settings.

use syspilot_proto::profile::CustomAction;
use windows_reactor::*;

use crate::app::{App, Message};
use crate::form::{self, Choice, Field};
use crate::keys;
use crate::model::{self, Tone};
use crate::pages::tweaks::switch;
use crate::widgets::{self, GAP_MEDIUM, GAP_TIGHT};

fn action_row(app: &App, custom: &CustomAction, context: &ViewContext<App>) -> KeyedView {
    let status = app.snapshot.states.iter().find(|status| status.id == custom.id);
    let badge = status.and_then(|status| model::entry_badge(status, false));
    let mut title_line = vec![KeyedView::new("title", widgets::strong(&custom.title))];
    if let Some(badge) = &badge {
        title_line.push(KeyedView::new("badge", widgets::badge(badge, app.palette)));
    }
    let mut text: Vec<KeyedView> =
        vec![KeyedView::new("title-line", widgets::title_line(app.narrow(), title_line))];
    text.push(KeyedView::new(
        "what",
        widgets::dim(custom.action.describe()).is_text_selection_enabled(true),
    ));
    if let Some(note) = status.and_then(model::entry_note) {
        let tone = badge.as_ref().map_or(Tone::Neutral, |badge| badge.tone);
        text.push(KeyedView::new("note", widgets::toned(widgets::body(note), tone, app.palette)));
    }
    text.push(KeyedView::new("id", widgets::caption(&custom.id)));

    let (toggle_id, remove_id) = (custom.id.clone(), custom.id.clone());
    let controls =
        StackPanel::new().orientation(Orientation::Horizontal).spacing(GAP_MEDIUM).children((
            Button::new()
                .is_enabled(app.can_change())
                .on_click(context.callback(move |()| Message::AskRemoveCustom(remove_id.clone())))
                .automation_name(model::custom_remove_name(&custom.title))
                .content("Remove"),
            switch(
                &custom.title,
                app.switch_position(&custom.id),
                app.can_change(),
                context.callback(move |on| Message::ToggleCustom(toggle_id.clone(), on)),
            ),
        ));
    let row = widgets::beside(StackPanel::new().spacing(GAP_TIGHT).keyed_children(text), controls);
    KeyedView::new(custom.id.clone(), widgets::card().content(row))
}

/// A labelled text box bound to a form field, with the form's keys.
fn text_field(
    context: &ViewContext<App>,
    keys: &RoutedCallback<KeyEventInfo>,
    field: Field,
    label: &str,
    value: &str,
    hint: &str,
) -> KeyedView {
    let input = TextBox::new()
        .text(value)
        .placeholder_text(hint)
        .automation_name(label)
        // Fills the form's column, so a registry path isn't cut at the width
        // the text happens to have.
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .on_text_changed(widgets::on_text(context, move |text| Message::FormText(field, text)));
    let view = StackPanel::new()
        .spacing(GAP_TIGHT)
        .children((widgets::caption(label), widgets::with_keys(input, keys.clone())));
    KeyedView::new(label, view)
}

/// The least width of a choice box in the form, so the longest option fits.
const CHOICE_MIN_WIDTH: f64 = 280.0;

/// A labelled choice box bound to a form choice.
fn choice_field(
    context: &ViewContext<App>,
    choice: Choice,
    label: &str,
    options: &[&str],
    selected: usize,
) -> KeyedView {
    let input = ComboBox::new()
        .items_source(options.iter().copied())
        .selected_index(selected)
        .automation_name(label)
        .min_width(CHOICE_MIN_WIDTH)
        .on_selection_changed(context.callback(move |index| Message::FormChoice(choice, index)));
    let view = StackPanel::new().spacing(GAP_TIGHT).children((widgets::caption(label), input));
    KeyedView::new(label, view)
}

fn add_form(app: &App, context: &ViewContext<App>) -> View {
    let form = &app.form;
    // Enter adds and Escape clears, from any of the form's text boxes.
    let keys = widgets::on_enter_escape(
        context,
        keys::custom_form(form, app.can_change()),
        Message::AddCustom,
        Message::ClearCustomForm,
    );
    let mut fields = vec![
        // The hints form one example that is valid with the choices the
        // form starts on: a machine-wide number.
        text_field(
            context,
            &keys,
            Field::Title,
            "Name",
            &form.title,
            "Hide recommendations in Start",
        ),
        choice_field(context, Choice::Kind, "What to keep in place", &form::KINDS, form.kind),
    ];
    match form.kind {
        0 => {
            fields.push(choice_field(context, Choice::Scope, "Where", &form::SCOPES, form.scope));
            fields.push(text_field(
                context,
                &keys,
                Field::Key,
                "Key",
                &form.key,
                r"SOFTWARE\Policies\Microsoft\Windows\Explorer",
            ));
            fields.push(text_field(
                context,
                &keys,
                Field::Name,
                "Value name",
                &form.name,
                "HideRecommendedSection",
            ));
            fields.push(choice_field(
                context,
                Choice::DataType,
                "Type",
                &form::DATA_TYPES,
                form.data_type,
            ));
            if form.data_type != 3 {
                fields.push(text_field(context, &keys, Field::Data, "Data", &form.data, "1"));
            }
        }
        1 => {
            fields.push(text_field(
                context,
                &keys,
                Field::Service,
                "Service name (not its display name)",
                &form.service,
                "Spooler",
            ));
            fields.push(choice_field(
                context,
                Choice::Start,
                "Start type",
                &form::START_TYPES,
                form.start,
            ));
        }
        _ => {
            fields.push(text_field(
                context,
                &keys,
                Field::Program,
                "Program (full path)",
                &form.program,
                r"C:\Windows\System32\ipconfig.exe",
            ));
            fields.push(text_field(
                context,
                &keys,
                Field::Arguments,
                "Arguments",
                &form.arguments,
                "/flushdns",
            ));
            fields.push(choice_field(
                context,
                Choice::Account,
                "Run as",
                &form::ACCOUNTS,
                form.account,
            ));
            fields.push(KeyedView::new(
                "command-note",
                widgets::caption(
                    "A command runs at every start or sign-in. SysPilot can't tell whether it is still in effect and can't undo it; a profile file can add a check and an undo command.",
                ),
            ));
        }
    }
    fields.push(KeyedView::new(
        "add",
        Button::new()
            .style(ButtonStyle::Accent)
            .is_enabled(app.can_change())
            .on_click(context.message(Message::AddCustom))
            .horizontal_alignment(HorizontalAlignment::Left)
            .content("Add and turn on"),
    ));
    widgets::card()
        .content(
            StackPanel::new()
                .spacing(GAP_MEDIUM)
                // A width, not a maximum: a panel aligned to the left is as wide
                // as its widest child, which left the key box at the width of its
                // text with room to spare.
                .width(form_width(app.content_width()))
                .horizontal_alignment(HorizontalAlignment::Left)
                .keyed_children(fields),
        )
        .into()
}

/// The widest the form's column gets: enough for a registry path.
const FORM_MAX_WIDTH: f64 = 520.0;

/// The width of the form's column in a page column `content` wide: the most
/// it takes, or what the card leaves inside its padding and its border.
fn form_width(content: f64) -> f64 {
    model::card_inner_width(content).min(FORM_MAX_WIDTH)
}

/// The custom actions page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let mut content: Vec<KeyedView> = Vec::new();
    match &app.snapshot.profile {
        None => content.push(KeyedView::new(
            "locked",
            widgets::dim(
                "Custom actions can contain commands that run as the system, so only administrators can read or change them.",
            ),
        )),
        Some(profile) => {
            if profile.custom.is_empty() {
                content.push(KeyedView::new("empty", widgets::dim("You have no custom actions yet.")));
            }
            content.extend(profile.custom.iter().map(|custom| action_row(app, custom, context)));
            content.push(KeyedView::new("add-heading", widgets::heading("Add a custom action")));
            content.push(KeyedView::new("add-form", add_form(app, context)));
        }
    }
    widgets::page(
        "Custom actions",
        "Settings of your own that SysPilot keeps in place the same way as its tweaks, and puts back when you remove them.",
        content,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_takes_what_its_card_leaves_up_to_room_for_a_registry_path() {
        for (content, expected) in [
            // The window as it opens: the page column is 788 px.
            (788.0, FORM_MAX_WIDTH),
            // The card's inside is 34 px less than its column (padding and
            // border at both sides): the form fills it in a column under
            // 554 px, and 520 px is all it takes above.
            (554.0, FORM_MAX_WIDTH),
            (553.0, 519.0),
            (500.0, 466.0),
            (428.0, 394.0),
            (10.0, 0.0),
        ] {
            let received = form_width(content);
            assert_eq!(
                received, expected,
                "(page column {content}): expected a form {expected} wide | received: {received}"
            );
        }
        // The key the form hints at has to fit in the box at its widest,
        // at about 7 px a character.
        let key = r"SOFTWARE\Policies\Microsoft\Windows\Explorer";
        assert!(
            key.len() as f64 * 7.0 < FORM_MAX_WIDTH,
            "(key hint): expected it to fit a {FORM_MAX_WIDTH} px box | received: {} chars",
            key.len()
        );
    }
}
