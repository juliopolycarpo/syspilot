//! Performance: Windows memory management (`MMAgent`) settings and the
//! performance tweaks.

use syspilot_proto::catalog::Category;
use syspilot_proto::mmagent::MmAgentConfig;
use syspilot_text::Text;
use windows_reactor::*;

use crate::app::{Action, App, Message, MmAgentInput, Page};
use crate::keys;
use crate::model::mmagent::{
    self as mmagent_model, ALP_SWITCH, APL_SWITCH, KEEP_SWITCH, MAX_FILES_REQUEST, MC_SWITCH,
    OA_SWITCH, PC_SWITCH, SWITCHES,
};
use crate::model::{self, Tone, ViewLevel};
use crate::pages::tweaks::{self, switch};
use crate::widgets::{self, GAP_SMALL, GAP_TIGHT, NUMBER_BOX_WIDTH};

fn input(input: MmAgentInput) -> Message {
    Message::MmAgent(input)
}

/// What flipping the switch `key` to `on` tells the app. A key that is not
/// one of [`SWITCHES`] is "Keep these settings".
fn switch_message(key: &str, on: bool) -> Message {
    input(match key {
        ALP_SWITCH => MmAgentInput::ApplicationLaunchPrefetching(on),
        APL_SWITCH => MmAgentInput::ApplicationPreLaunch(on),
        MC_SWITCH => MmAgentInput::MemoryCompression(on),
        OA_SWITCH => MmAgentInput::OperationApi(on),
        PC_SWITCH => MmAgentInput::PageCombining(on),
        _ => MmAgentInput::Keep(on),
    })
}

/// "Keep these settings", or for someone who can't read the profile, who
/// can choose.
fn keep(app: &App, config: Option<&MmAgentConfig>, context: &ViewContext<App>) -> View {
    let language = app.language;
    let detail = widgets::dim(mmagent_model::keep_detail(config, language));
    let Some(config) = config else { return widgets::card().content(detail).into() };
    let checked = app.standing(KEEP_SWITCH, config.enforce);
    widgets::card()
        .content(StackPanel::new().spacing(GAP_TIGHT).children((
            widgets::check_box(
                language.pick(Text {
                    en: "Keep these settings",
                    pt_br: "Manter estas configurações",
                    es: "Mantener esta configuración",
                    fr: "Conserver ces paramètres",
                }),
                checked,
                app.can_change(),
                widgets::on_checked(context, |on| input(MmAgentInput::Keep(on))),
            ),
            detail,
        )))
        .into()
}

/// The `MaxOperationAPIFiles` numeric field (`1..=8192`) with Save button
/// and inline validation.
fn max_files_card(app: &App, known: bool, context: &ViewContext<App>) -> View {
    let language = app.language;
    let title = language.pick(Text {
        en: "Maximum operation recorder files",
        pt_br: "Máximo de arquivos do gravador de operações",
        es: "Máximo de archivos del grabador de operaciones",
        fr: "Nombre maximal de fichiers d'enregistrement",
    });
    let summary = language.pick(Text {
        en: "Maximum number of prefetch files stored for operation recorder scenarios (1 to 8192).",
        pt_br: "Número máximo de arquivos de pré-carregamento armazenados para o gravador de operações (1 a 8192).",
        es: "Número máximo de archivos de precarga almacenados para el grabador de operaciones (1 a 8192).",
        fr: "Nombre maximal de fichiers de préchargement conservés pour l'enregistreur d'opérations (1 à 8192).",
    });
    let mut text = vec![
        KeyedView::new("title", widgets::strong(title)),
        KeyedView::new("summary", widgets::dim(summary)),
    ];
    if app.level() == ViewLevel::Advanced {
        text.push(KeyedView::new(
            "detail",
            widgets::caption("Get-MMAgent: MaxOperationAPIFiles (-MaxOperationAPIFiles)"),
        ));
    }
    if app.mmagent_status().is_some_and(|status| mmagent_model::refused(MAX_FILES_REQUEST, status))
    {
        text.push(KeyedView::new(
            "refused",
            widgets::toned(
                widgets::body(mmagent_model::refused_line(language)),
                Tone::Caution,
                app.palette,
            ),
        ));
    }
    if let Some(error) = &app.mmagent_draft.error {
        text.push(KeyedView::new(
            "error",
            widgets::toned(widgets::body(error), Tone::Bad, app.palette),
        ));
    }

    let control: View = if known {
        let usable = app.can_save_mmagent_max_files();
        let save_label =
            language.pick(Text { en: "Save", pt_br: "Salvar", es: "Guardar", fr: "Enregistrer" });
        let box_input = TextBox::new()
            .text(&app.mmagent_draft.text)
            .is_enabled(usable)
            .automation_name(title)
            .width(NUMBER_BOX_WIDTH)
            .on_text_changed(widgets::on_text(context, |value| {
                input(MmAgentInput::MaxFilesText(value))
            }));
        let keyed_box = widgets::with_keys(
            box_input,
            widgets::on_enter_escape(
                context,
                keys::max_operation_files(usable, app.mmagent_draft.dirty),
                input(MmAgentInput::SaveMaxFiles),
                input(MmAgentInput::RevertMaxFiles),
            ),
        );
        let save = Button::new()
            .content(save_label)
            .is_enabled(usable)
            .automation_name(save_label)
            .on_click(context.callback(|_| input(MmAgentInput::SaveMaxFiles)));
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(GAP_SMALL)
            .vertical_alignment(VerticalAlignment::Center)
            .children((keyed_box, save))
            .into()
    } else {
        widgets::dim(model::unknown(language)).into()
    };

    widgets::card()
        .content(widgets::beside_or_below(
            app.narrow(),
            StackPanel::new().spacing(GAP_TIGHT).keyed_children(text),
            control,
        ))
        .into()
}

/// The Memory management section at the top of the Performance page.
fn memory_management(app: &App, context: &ViewContext<App>) -> Vec<KeyedView> {
    let language = app.language;
    let mut items =
        vec![KeyedView::new("mmagent-heading", widgets::heading(model::mmagent::title(language)))];

    let Some(mmagent) = app.mmagent_status() else {
        items.push(KeyedView::new(
            "mmagent-unavailable",
            widgets::card().content(widgets::dim(model::unknown(language))),
        ));
        return items;
    };

    items.push(KeyedView::new("mmagent-keep", keep(app, app.mmagent_config(), context)));

    if mmagent.held_back {
        // Someone who can't change anything gets no button, as on the Time
        // and language page.
        let again = app.can_change().then(|| {
            Button::new()
                .is_enabled(app.can_start(&Action::ApplyMmAgent))
                .on_click(context.message(input(MmAgentInput::ApplyAgain)))
                .content(language.pick(Text {
                    en: "Apply again",
                    pt_br: "Aplicar novamente",
                    es: "Volver a aplicar",
                    fr: "Appliquer à nouveau",
                }))
                .into()
        });
        items.push(KeyedView::new(
            "mmagent-held-back",
            widgets::banner(
                Tone::Caution,
                app.palette,
                syspilot_text::mmagent::held_back_text(language),
                again,
            ),
        ));
    }

    if let Some(problem) = mmagent_model::problems_text(&mmagent.problems, language) {
        items.push(KeyedView::new(
            "mmagent-problems",
            widgets::banner(Tone::Bad, app.palette, problem, None),
        ));
    }

    if mmagent.values.is_none() && mmagent.busy {
        items.push(KeyedView::new(
            "mmagent-reading",
            widgets::card().content(widgets::dim(mmagent_model::reading(language))),
        ));
    }

    for spec in &SWITCHES {
        let title = language.pick(spec.title);
        let summary = language.pick(spec.summary);
        let mut text = vec![
            KeyedView::new("title", widgets::strong(title)),
            KeyedView::new("summary", widgets::dim(summary)),
        ];
        if app.level() == ViewLevel::Advanced {
            text.push(KeyedView::new("detail", widgets::caption(spec.detail)));
        }
        let refused = mmagent_model::refused(spec.key, mmagent);
        if refused {
            text.push(KeyedView::new(
                "refused",
                widgets::toned(
                    widgets::body(mmagent_model::refused_line(language)),
                    Tone::Caution,
                    app.palette,
                ),
            ));
        }
        let control: View = match &mmagent.values {
            Some(values) => {
                let on = app.standing(spec.key, mmagent_model::switch_value(spec.key, values));
                let key = spec.key;
                switch(
                    title,
                    on,
                    app.can_change() && !refused,
                    language,
                    context.callback(move |value| switch_message(key, value)),
                )
            }
            None => widgets::dim(model::unknown(language)).into(),
        };
        items.push(KeyedView::new(
            spec.key,
            widgets::card().content(widgets::beside(
                StackPanel::new().spacing(GAP_TIGHT).keyed_children(text),
                control,
            )),
        ));
    }

    items.push(KeyedView::new(
        "mmagent-max-files",
        max_files_card(app, mmagent.values.is_some(), context),
    ));

    items
}

/// The Performance page: Memory management (`MMAgent`) settings above,
/// performance tweaks below.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let mut content = memory_management(app, context);

    if model::tweak_count(&app.snapshot, Category::Performance, app.level()) > 0 {
        content.push(KeyedView::new(
            "tweaks-heading",
            widgets::heading(language.pick(Text {
                en: "Tweaks",
                pt_br: "Ajustes",
                es: "Ajustes",
                fr: "Réglages",
            })),
        ));
        content.extend(tweaks::listing(app, Category::Performance, context));
    }

    let subtitle = tweaks::subtitle(app, Category::Performance);
    widgets::page(Page::Performance.label(language), &subtitle, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_switch_sends_its_own_input_and_any_other_key_is_keep() {
        for (key, expected) in [
            (ALP_SWITCH, MmAgentInput::ApplicationLaunchPrefetching(true)),
            (APL_SWITCH, MmAgentInput::ApplicationPreLaunch(true)),
            (MC_SWITCH, MmAgentInput::MemoryCompression(true)),
            (OA_SWITCH, MmAgentInput::OperationApi(true)),
            (PC_SWITCH, MmAgentInput::PageCombining(true)),
            (KEEP_SWITCH, MmAgentInput::Keep(true)),
        ] {
            let received = switch_message(key, true);
            assert!(
                matches!(&received, Message::MmAgent(sent) if *sent == expected),
                "({key} flipped on): expected {expected:?} | received: another message"
            );
        }
    }
}
