//! Performance: Windows memory management (`MMAgent`) settings and the
//! performance tweaks.

use syspilot_proto::catalog::Category;
use syspilot_proto::mmagent::MmAgentConfig;
use syspilot_text::Text;
use windows_reactor::*;

use crate::app::{Action, App, Message, MmAgentInput, Page};
use crate::keys::Keys;
use crate::model::mmagent::{
    self as mmagent_model, ALP_SWITCH, APL_SWITCH, KEEP_SWITCH, MC_SWITCH, OA_SWITCH, PC_SWITCH,
    SWITCHES,
};
use crate::model::{self, Tone, ViewLevel};
use crate::pages::tweaks::{self, switch};
use crate::widgets::{self, GAP_SMALL, GAP_TIGHT};

fn input(input: MmAgentInput) -> Message {
    Message::MmAgent(input)
}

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
            .width(100.0)
            .on_text_changed(widgets::on_text(context, |value| {
                input(MmAgentInput::MaxFilesText(value))
            }));
        let keyed_box = widgets::with_keys(
            box_input,
            widgets::on_enter_escape(
                context,
                Keys { confirm: usable, cancel: app.mmagent_draft.dirty },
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
    let mut items = vec![KeyedView::new(
        "mmagent-heading",
        widgets::heading(language.pick(Text {
            en: "Memory management",
            pt_br: "Gerenciamento de memória",
            es: "Administración de memoria",
            fr: "Gestion de la mémoire",
        })),
    )];

    let Some(mmagent) = app.mmagent_status() else {
        items.push(KeyedView::new(
            "mmagent-unavailable",
            widgets::card().content(widgets::dim(model::unknown(language))),
        ));
        return items;
    };

    items.push(KeyedView::new("mmagent-keep", keep(app, app.mmagent_config(), context)));

    if mmagent.held_back {
        let apply_label = language.pick(Text {
            en: "Apply again",
            pt_br: "Aplicar novamente",
            es: "Aplicar de nuevo",
            fr: "Appliquer à nouveau",
        });
        let button = Button::new()
            .content(apply_label)
            .is_enabled(app.can_start(&Action::ApplyMmAgent))
            .automation_name(apply_label)
            .on_click(context.callback(|_| input(MmAgentInput::ApplyAgain)));
        items.push(KeyedView::new(
            "mmagent-held-back",
            widgets::banner(
                Tone::Caution,
                app.palette,
                syspilot_text::mmagent::held_back_text(language),
                Some(button.into()),
            ),
        ));
    }

    if let Some(problem) = syspilot_text::mmagent::problems_text(&mmagent.problems, language) {
        items.push(KeyedView::new(
            "mmagent-problems",
            widgets::banner(Tone::Bad, app.palette, problem, None),
        ));
    }

    if mmagent.values.is_none() && mmagent.busy {
        items.push(KeyedView::new(
            "mmagent-reading",
            widgets::card().content(widgets::dim(language.pick(Text {
                en: "Reading memory management settings...",
                pt_br: "Lendo configurações de gerenciamento de memória...",
                es: "Leyendo la configuración de administración de memoria...",
                fr: "Lecture des paramètres de gestion de la mémoire...",
            }))),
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
        let control: View = match &mmagent.values {
            Some(values) => {
                let on = app.standing(spec.key, mmagent_model::switch_value(spec.key, values));
                let key = spec.key;
                switch(
                    title,
                    on,
                    app.can_change(),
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

    let subtitle = model::category_blurb(Category::Performance, language);
    widgets::page(Page::Performance.label(language), subtitle, content)
}
