//! Power: the plans Windows uses plugged in and on battery, their settings,
//! hibernation, fast startup and the power tweaks.

use syspilot_proto::catalog::Category;
use syspilot_proto::power::{PowerConfig, PowerPlanStatus, PowerSettingSpec, PowerStatus};
use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{Action, App, Message, PowerInput, Press};
use crate::keys;
use crate::model::power::{self as power_model, PowerRow, SwitchShown};
use crate::model::{self, Tone};
use crate::pages::settings::setting_with_wide_control;
use crate::pages::tweaks::{self, switch};
use crate::widgets::{self, GAP_MEDIUM, GAP_SMALL, GAP_TIGHT};

/// Width of a value list, so that the lists of a section line up.
const VALUE_WIDTH: f64 = 200.0;
/// Width of a plan list.
const PLAN_WIDTH: f64 = 240.0;
fn input(input: PowerInput) -> Message {
    Message::Power(input)
}

/// "Keep these settings", or for someone who can't read the profile, who
/// can choose.
fn keep(app: &App, config: Option<&PowerConfig>, context: &ViewContext<App>) -> View {
    let language = app.language;
    let detail = widgets::dim(power_model::keep_detail(config, language));
    let Some(config) = config else { return widgets::card().content(detail).into() };
    let checked = app.standing(power_model::KEEP_SWITCH, config.enforce);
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
                widgets::on_checked(context, |on| input(PowerInput::Keep(on))),
            ),
            detail,
        )))
        .into()
}

/// A list of plans named `name` for screen readers.
fn plan_list(
    items: Vec<String>,
    selected: Option<usize>,
    name: &str,
    enabled: bool,
    width: Option<f64>,
    on_pick: Callback<Option<usize>>,
) -> ComboBox {
    let list = ComboBox::new()
        .items_source(items)
        .selected_index(selected)
        .is_enabled(enabled)
        .automation_name(name)
        .on_selection_changed(on_pick);
    // Left without a width, the list takes what its row gives it.
    match width {
        Some(width) => list.width(width),
        None => list,
    }
}

/// Which plan Windows uses plugged in and, on a PC with a battery, on
/// battery.
fn plan_choice(
    app: &App,
    power: &PowerStatus,
    config: Option<&PowerConfig>,
    context: &ViewContext<App>,
) -> Vec<KeyedView> {
    let language = app.language;
    let active = power.plan(&power.active_plan).map_or("", |plan| plan.name.as_str());
    let Some(config) = config else {
        return vec![KeyedView::new(
            "plan",
            setting_with_wide_control(
                app.narrow(),
                language.pick(Text {
                    en: "Power plan",
                    pt_br: "Plano de energia",
                    es: "Plan de energía",
                    fr: "Mode de gestion de l'alimentation",
                }),
                language.pick(Text {
                    en: "In use now. Administrators can choose which plan Windows uses.",
                    pt_br: "Em uso agora. Administradores podem escolher qual plano o Windows usa.",
                    es: "En uso ahora. Los administradores pueden elegir qué plan usa Windows.",
                    fr: "Utilisé en ce moment. Les administrateurs peuvent choisir le mode qu'utilise Windows.",
                }),
                widgets::strong(active),
            ),
        )];
    };
    let enabled = app.can_change();
    let plugged_in = plan_list(
        power_model::plan_names(power),
        power_model::plugged_in_index(power, Some(config)),
        if power.hardware.battery {
            language.pick(Text {
                en: "Plan while plugged in",
                pt_br: "Plano na tomada",
                es: "Plan mientras está conectado",
                fr: "Mode sur secteur",
            })
        } else {
            language.pick(Text {
                en: "Power plan",
                pt_br: "Plano de energia",
                es: "Plan de energía",
                fr: "Mode de gestion de l'alimentation",
            })
        },
        enabled,
        Some(PLAN_WIDTH),
        context.callback(|index| input(PowerInput::PluggedInPlan(index))),
    );
    if !power.hardware.battery {
        return vec![KeyedView::new(
            "plan",
            setting_with_wide_control(
                app.narrow(),
                language.pick(Text {
                    en: "Power plan",
                    pt_br: "Plano de energia",
                    es: "Plan de energía",
                    fr: "Mode de gestion de l'alimentation",
                }),
                language.pick(Text {
                    en: "The plan Windows uses.",
                    pt_br: "O plano que o Windows usa.",
                    es: "El plan que usa Windows.",
                    fr: "Le mode qu'utilise Windows.",
                }),
                plugged_in,
            ),
        )];
    }
    let battery = plan_list(
        power_model::battery_items(power, language),
        power_model::battery_index(power, Some(config)),
        language.pick(Text {
            en: "Plan on battery",
            pt_br: "Plano na bateria",
            es: "Plan con batería",
            fr: "Mode sur batterie",
        }),
        enabled,
        Some(PLAN_WIDTH),
        context.callback(|index| input(PowerInput::BatteryPlan(index))),
    );
    vec![
        KeyedView::new(
            "plan-plugged-in",
            setting_with_wide_control(
                app.narrow(),
                language.pick(Text {
                    en: "Plugged in",
                    pt_br: "Na tomada",
                    es: "Conectado",
                    fr: "Sur secteur",
                }),
                language.pick(Text {
                    en: "The plan Windows uses while the PC is plugged in.",
                    pt_br: "O plano que o Windows usa enquanto o PC está na tomada.",
                    es: "El plan que usa Windows mientras el PC está conectado.",
                    fr: "Le mode qu'utilise Windows quand le PC est sur secteur.",
                }),
                plugged_in,
            ),
        ),
        KeyedView::new(
            "plan-battery",
            setting_with_wide_control(
                app.narrow(),
                language.pick(Text {
                    en: "On battery",
                    pt_br: "Na bateria",
                    es: "Con batería",
                    fr: "Sur batterie",
                }),
                language.pick(Text {
                    en: "The plan Windows uses on battery. SysPilot switches plans when the PC is plugged in or unplugged.",
                    pt_br: "O plano que o Windows usa na bateria. O SysPilot alterna os planos quando o PC é conectado ou desconectado da tomada.",
                    es: "El plan que usa Windows con batería. SysPilot cambia de plan cuando el PC se conecta o se desconecta.",
                    fr: "Le mode qu'utilise Windows sur batterie. SysPilot change de mode quand le PC est branché ou débranché.",
                }),
                battery,
            ),
        ),
    ]
}

/// One plan of the list: its name and what it is used for, with Rename and
/// Remove, or the box its new name is entered in.
fn plan_card(
    app: &App,
    power: &PowerStatus,
    config: Option<&PowerConfig>,
    plan: &PowerPlanStatus,
    context: &ViewContext<App>,
) -> KeyedView {
    let language = app.language;
    let enabled = app.can_change();
    let renaming = app.power_form.renaming.as_ref().filter(|(guid, _)| *guid == plan.guid);
    let (text, controls): (View, View) = if let Some((_, name)) = renaming {
        let problem = power_model::typed_name_problem(power, name, Some(&plan.guid), language);
        // Not while a save is out: its answer decides what the form shows.
        let savable = power_model::rename_entered(&plan.name, name)
            && problem.is_none()
            && !app.plan_request_out(power_model::RENAME_PLAN_REQUEST);
        let new_name_a11y = match language {
            Language::English => format!("New name of {}", plan.name),
            Language::PortugueseBrazil => format!("Novo nome de {}", plan.name),
            Language::Spanish => format!("Nuevo nombre de {}", plan.name),
            Language::French => format!("Nouveau nom de {}", plan.name),
        };
        let field = TextBox::new()
            .text(name.clone())
            .automation_name(new_name_a11y)
            .element_ref(&app.rename_box)
            .width(PLAN_WIDTH)
            .horizontal_alignment(HorizontalAlignment::Left)
            .on_text_changed(widgets::on_text(context, |text| input(PowerInput::RenameText(text))));
        // Enter is Save and Escape is Cancel, as the buttons beside it.
        let field = widgets::with_keys(
            field,
            widgets::on_enter_escape(
                context,
                keys::rename_plan(enabled, savable),
                input(PowerInput::SaveRename),
                input(PowerInput::CancelRename),
            ),
        );
        let mut lines = vec![KeyedView::new("field", field)];
        if let Some(problem) = problem {
            lines.push(KeyedView::new("problem", name_caution(problem, app.palette)));
        }
        let field = StackPanel::new().spacing(GAP_TIGHT).keyed_children(lines);
        let save_a11y = match language {
            Language::English => format!("Save new name of {}", plan.name),
            Language::PortugueseBrazil => format!("Salvar novo nome de {}", plan.name),
            Language::Spanish => format!("Guardar el nuevo nombre de {}", plan.name),
            Language::French => format!("Enregistrer le nouveau nom de {}", plan.name),
        };
        let cancel_a11y = match language {
            Language::English => format!("Cancel renaming {}", plan.name),
            Language::PortugueseBrazil => format!("Cancelar renomeação de {}", plan.name),
            Language::Spanish => format!("Cancelar el cambio de nombre de {}", plan.name),
            Language::French => format!("Annuler le renommage de {}", plan.name),
        };
        let buttons =
            StackPanel::new().orientation(Orientation::Horizontal).spacing(GAP_SMALL).children((
                Button::new()
                    .style(ButtonStyle::Accent)
                    .is_enabled(enabled && savable)
                    .on_click(context.message(input(PowerInput::SaveRename)))
                    .automation_name(save_a11y)
                    .content(language.pick(Text {
                        en: "Save",
                        pt_br: "Salvar",
                        es: "Guardar",
                        fr: "Enregistrer",
                    })),
                Button::new()
                    .on_click(context.message(input(PowerInput::CancelRename)))
                    .automation_name(cancel_a11y)
                    .content(language.pick(Text {
                        en: "Cancel",
                        pt_br: "Cancelar",
                        es: "Cancelar",
                        fr: "Annuler",
                    })),
            ));
        (field.into(), buttons.into())
    } else {
        let mut title: Vec<KeyedView> = vec![KeyedView::new("name", widgets::strong(&plan.name))];
        if let Some(badge) = power_model::plan_badge(power, &plan.guid, language) {
            title.push(KeyedView::new("badge", widgets::badge(&badge, app.palette)));
        }
        let mut lines =
            vec![KeyedView::new("title-line", widgets::title_line(app.narrow(), title))];
        if let Some(used) = power_model::plan_use(power, config, &plan.guid, language) {
            lines.push(KeyedView::new("use", widgets::caption(used)));
        }
        if app.level() == model::ViewLevel::Advanced {
            lines.push(KeyedView::new(
                "guid",
                widgets::caption(&plan.guid).is_text_selection_enabled(true),
            ));
        }
        let mut actions: Vec<KeyedView> = Vec::new();
        if app.snapshot.elevated {
            let rename_a11y = match language {
                Language::English => format!("Rename {}", plan.name),
                Language::PortugueseBrazil => format!("Renomear {}", plan.name),
                Language::Spanish => format!("Cambiar el nombre de {}", plan.name),
                Language::French => format!("Renommer {}", plan.name),
            };
            let remove_a11y = match language {
                Language::English => format!("Remove {}", plan.name),
                Language::PortugueseBrazil => format!("Remover {}", plan.name),
                Language::Spanish => format!("Quitar {}", plan.name),
                Language::French => format!("Supprimer {}", plan.name),
            };
            actions.push(KeyedView::new(
                "rename",
                Button::new()
                    .is_enabled(enabled)
                    .automation_name(rename_a11y)
                    .on_click(
                        app.press(Press::Power(PowerInput::Rename(plan.guid.clone())), context),
                    )
                    .content(language.pick(Text {
                        en: "Rename",
                        pt_br: "Renomear",
                        es: "Cambiar nombre",
                        fr: "Renommer",
                    })),
            ));
            actions.push(KeyedView::new(
                "remove",
                Button::new()
                    .is_enabled(enabled)
                    .automation_name(remove_a11y)
                    .on_click(
                        app.press(Press::Power(PowerInput::AskRemove(plan.guid.clone())), context),
                    )
                    .content(language.pick(Text {
                        en: "Remove",
                        pt_br: "Remover",
                        es: "Quitar",
                        fr: "Supprimer",
                    })),
            ));
        }
        let buttons = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(GAP_SMALL)
            .keyed_children(actions);
        let text = StackPanel::new()
            .spacing(GAP_TIGHT)
            .vertical_alignment(VerticalAlignment::Center)
            .keyed_children(lines);
        (text.into(), buttons.into())
    };
    let below = app.narrow() && (renaming.is_some() || app.snapshot.elevated);
    let row = widgets::beside_or_below(below, text, controls);
    KeyedView::new(plan.guid.clone(), widgets::card().content(row))
}

/// The form that adds a plan as a copy of another.
fn add_plan(app: &App, power: &PowerStatus, context: &ViewContext<App>) -> View {
    let language = app.language;
    let enabled = app.can_change();
    let problem = power_model::typed_name_problem(power, &app.power_form.name, None, language);
    let addable = enabled && !app.plan_request_out(power_model::ADD_PLAN_REQUEST);
    let name = StackPanel::new().spacing(GAP_TIGHT).children((
        widgets::caption(language.pick(Text {
            en: "Name",
            pt_br: "Nome",
            es: "Nombre",
            fr: "Nom",
        })),
        widgets::with_keys(
            TextBox::new()
                .text(app.power_form.name.clone())
                .placeholder_text(language.pick(Text {
                    en: "Quiet",
                    pt_br: "Silencioso",
                    es: "Silencioso",
                    fr: "Silencieux",
                }))
                .is_enabled(enabled)
                .automation_name(language.pick(Text {
                    en: "Name of the new plan",
                    pt_br: "Nome do novo plano",
                    es: "Nombre del nuevo plan",
                    fr: "Nom du nouveau mode",
                }))
                .on_text_changed(widgets::on_text(context, |text| {
                    input(PowerInput::NewName(text))
                })),
            widgets::on_enter_escape(
                context,
                keys::add_plan(addable, &app.power_form.name, problem.is_some()),
                input(PowerInput::Add),
                input(PowerInput::NewName(String::new())),
            ),
        ),
    ));
    let from = StackPanel::new().spacing(GAP_TIGHT).grid_column(1).children((
        widgets::caption(language.pick(Text {
            en: "Copy of",
            pt_br: "Cópia de",
            es: "Copia de",
            fr: "Copie de",
        })),
        plan_list(
            power_model::plan_names(power),
            app.power_form.copied_index(power),
            language.pick(Text {
                en: "Plan to copy",
                pt_br: "Plano para copiar",
                es: "Plan que copiar",
                fr: "Mode à copier",
            }),
            enabled,
            None,
            context.callback(|index| input(PowerInput::NewFrom(index))),
        )
        .horizontal_alignment(HorizontalAlignment::Stretch),
    ));
    let add = Button::new()
        .style(ButtonStyle::Accent)
        .is_enabled(addable && power_model::name_entered(&app.power_form.name) && problem.is_none())
        .vertical_alignment(VerticalAlignment::Bottom)
        .grid_column(2)
        .on_click(context.message(input(PowerInput::Add)))
        .automation_name(language.pick(Text {
            en: "Add plan",
            pt_br: "Adicionar plano",
            es: "Agregar plan",
            fr: "Ajouter un mode",
        }))
        .content(language.pick(Text {
            en: "Add",
            pt_br: "Adicionar",
            es: "Agregar",
            fr: "Ajouter",
        }));
    let form = Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Star(1.0), GridLength::Auto])
        .column_spacing(GAP_MEDIUM)
        .children((name, from, add));
    let mut lines = vec![
        KeyedView::new(
            "heading",
            widgets::strong(language.pick(Text {
                en: "Add a plan",
                pt_br: "Adicionar um plano",
                es: "Agregar un plan",
                fr: "Ajouter un mode",
            })),
        ),
        KeyedView::new("form", form),
    ];
    if let Some(problem) = problem {
        lines.push(KeyedView::new("problem", name_caution(problem, app.palette)));
    }
    widgets::card().content(StackPanel::new().spacing(GAP_SMALL).keyed_children(lines)).into()
}

/// Why a typed plan name can't be used, under its box.
fn name_caution(problem: String, palette: widgets::Palette) -> TextBlock {
    widgets::toned(widgets::body(problem), Tone::Caution, palette)
}

/// A value list of one setting, with its power source above it when the PC
/// has more than one.
fn value_list(
    app: &App,
    row: &PowerRow,
    battery: bool,
    current: u32,
    context: &ViewContext<App>,
) -> View {
    let language = app.language;
    let choices = power_model::value_choices(row.spec.kind, current, &row.limits, language);
    let selected = power_model::choice_index(&choices, current);
    let source = power_model::source_label(row, battery, language);
    let setting = row.spec.key;
    let list = ComboBox::new()
        .items_source(choices.into_iter().map(|(_, label)| label))
        .selected_index(selected)
        .is_enabled(app.can_change())
        .automation_name(power_model::value_list_name(row, battery, language))
        .width(VALUE_WIDTH)
        .on_selection_changed(
            context.callback(move |index| input(PowerInput::Value { setting, battery, index })),
        );
    let Some(source) = source else { return list.into() };
    StackPanel::new().spacing(GAP_TIGHT).children((widgets::caption(source), list)).into()
}

/// A setting's title, with the sentence on what it does when it has one,
/// as `settings::setting` shows it.
fn value_title(spec: &PowerSettingSpec, language: Language) -> View {
    let title = widgets::strong(power_model::setting_title(spec, language));
    let Some(detail) = power_model::setting_detail(spec, language) else {
        return title.vertical_alignment(VerticalAlignment::Center).into();
    };
    StackPanel::new()
        .spacing(GAP_TIGHT)
        .vertical_alignment(VerticalAlignment::Center)
        .children((title, widgets::dim(detail)))
        .into()
}

/// A row's title, and under it why its value can't take effect, if so.
fn value_text(row: &PowerRow, palette: widgets::Palette, language: Language) -> View {
    if !power_model::hibernates_without_hibernation(row) {
        return value_title(row.spec, language);
    }
    let caution = widgets::body(power_model::hibernate_unavailable(language));
    StackPanel::new()
        .spacing(GAP_TIGHT)
        .vertical_alignment(VerticalAlignment::Center)
        .children((
            value_title(row.spec, language),
            widgets::toned(caution, Tone::Caution, palette),
        ))
        .into()
}

/// One setting of the shown plan: its title, and a list per power source.
fn value_row(app: &App, row: &PowerRow, context: &ViewContext<App>) -> KeyedView {
    let mut lists: Vec<KeyedView> = Vec::new();
    if let Some(value) = row.plugged_in {
        lists.push(KeyedView::new("plugged-in", value_list(app, row, false, value, context)));
    }
    if let Some(value) = row.battery {
        lists.push(KeyedView::new("battery", value_list(app, row, true, value, context)));
    }
    // Two lists side by side are wider than a narrow window's rows.
    let orientation = if app.narrow() { Orientation::Vertical } else { Orientation::Horizontal };
    let view = widgets::card().content(widgets::beside_or_below(
        app.narrow(),
        value_text(row, app.palette, app.language),
        StackPanel::new().orientation(orientation).spacing(GAP_MEDIUM).keyed_children(lists),
    ));
    KeyedView::new(row.spec.key, view)
}

/// The plan picker, then the settings of the picked plan by section.
fn plan_settings(
    app: &App,
    power: &PowerStatus,
    plan: &PowerPlanStatus,
    tweaks_follow: bool,
    context: &ViewContext<App>,
) -> Vec<KeyedView> {
    let language = app.language;
    let picker = plan_list(
        power_model::plan_names(power),
        power.plans.iter().position(|listed| listed.guid == plan.guid),
        language.pick(Text {
            en: "Plan of the settings below",
            pt_br: "Plano das configurações abaixo",
            es: "Plan de la configuración de abajo",
            fr: "Mode des paramètres ci-dessous",
        }),
        true,
        Some(PLAN_WIDTH),
        context.callback(|index| input(PowerInput::SettingsPlan(index))),
    );
    let mut content = vec![
        KeyedView::new(
            "settings-heading",
            widgets::heading(language.pick(Text {
                en: "Plan settings",
                pt_br: "Configurações do plano",
                es: "Configuración del plan",
                fr: "Paramètres du mode",
            })),
        ),
        KeyedView::new(
            "settings-of",
            setting_with_wide_control(
                app.narrow(),
                language.pick(Text { en: "Plan", pt_br: "Plano", es: "Plan", fr: "Mode" }),
                power_model::plan_settings_detail(tweaks_follow, app.snapshot.elevated, language),
                picker,
            ),
        ),
    ];
    for (section, title) in power_model::sections(app.level(), power.hardware.lid, language) {
        let rows = power_model::setting_rows(power, plan, section);
        if rows.is_empty() {
            continue;
        }
        let rows = rows.iter().map(|row| value_row(app, row, context));
        content.push(KeyedView::new(
            format!("section-{title}"),
            StackPanel::new().spacing(GAP_SMALL).children((
                widgets::heading(title),
                StackPanel::new().spacing(GAP_SMALL).keyed_children(rows),
            )),
        ));
    }
    content
}

/// A switch of the sleep section.
fn switch_setting(
    title: &str,
    shown: &SwitchShown,
    palette: widgets::Palette,
    language: Language,
    control: View,
) -> View {
    let mut text = vec![
        KeyedView::new("title", widgets::strong(title)),
        KeyedView::new("detail", widgets::dim(shown.detail)),
    ];
    if shown.unread {
        let caution = widgets::body(power_model::unread_text(language));
        text.push(KeyedView::new("unread", widgets::toned(caution, Tone::Caution, palette)));
    }
    let control = if shown.known { control } else { widgets::dim(model::unknown(language)).into() };
    widgets::card()
        .content(widgets::beside(
            StackPanel::new().spacing(GAP_TIGHT).keyed_children(text),
            control,
        ))
        .into()
}

/// Hibernation and fast startup, which Windows keeps outside the plans.
fn sleep_and_hibernation(app: &App, power: &PowerStatus, context: &ViewContext<App>) -> View {
    let language = app.language;
    let usable = app.can_change();
    let (hibernation, fast_startup) = app.sleep_standing(power);
    let hibernation_shown = power_model::hibernation_switch(hibernation, language);
    let fast_startup_shown = power_model::fast_startup_switch(fast_startup, hibernation, language);
    let hibernation_label = language.pick(Text {
        en: "Hibernation",
        pt_br: "Hibernação",
        es: "Hibernación",
        fr: "Veille prolongée",
    });
    let fast_startup_label = language.pick(Text {
        en: "Fast startup",
        pt_br: "Inicialização rápida",
        es: "Inicio rápido",
        fr: "Démarrage rapide",
    });
    StackPanel::new()
        .spacing(GAP_SMALL)
        .children((
            widgets::heading(language.pick(Text {
                en: "Sleep and hibernation",
                pt_br: "Suspensão e hibernação",
                es: "Suspensión e hibernación",
                fr: "Veille et veille prolongée",
            })),
            switch_setting(
                hibernation_label,
                &hibernation_shown,
                app.palette,
                language,
                switch(
                    hibernation_label,
                    hibernation_shown.on,
                    usable && hibernation_shown.usable,
                    language,
                    context.callback(|on| input(PowerInput::Hibernation(on))),
                ),
            ),
            switch_setting(
                fast_startup_label,
                &fast_startup_shown,
                app.palette,
                language,
                switch(
                    fast_startup_label,
                    fast_startup_shown.on,
                    usable && fast_startup_shown.usable,
                    language,
                    context.callback(|on| input(PowerInput::FastStartup(on))),
                ),
            ),
        ))
        .into()
}

/// The power category's tweaks, as on a tweak page.
fn power_tweaks(app: &App, context: &ViewContext<App>) -> Option<View> {
    if model::tweak_count(&app.snapshot, Category::Power, app.level()) == 0 {
        return None;
    }
    let language = app.language;
    Some(
        StackPanel::new()
            .spacing(GAP_SMALL)
            .children((
                widgets::heading(language.pick(Text {
                    en: "Tweaks",
                    pt_br: "Ajustes",
                    es: "Ajustes",
                    fr: "Réglages",
                })),
                widgets::dim(language.pick(Text {
                    en: "Each of these applies whatever plan is in use, and is kept on its own switch, whether or not \"Keep these settings\" is checked.",
                    pt_br: "Cada um destes ajustes vale para qualquer plano em uso e tem sua própria opção, esteja \"Manter estas configurações\" marcado ou não.",
                    es: "Cada uno se aplica al plan que esté en uso y se mantiene con su propio interruptor, esté o no marcada \"Mantener esta configuración\".",
                    fr: "Chacun s'applique au mode utilisé, quel qu'il soit, et est conservé par son propre bouton bascule, que la case «\u{a0}Conserver ces paramètres\u{a0}» soit cochée ou non.",
                })),
                StackPanel::new()
                    .spacing(GAP_SMALL)
                    .keyed_children(tweaks::listing(app, Category::Power, context)),
            ))
            .into(),
    )
}

/// The Power page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let title = model::category_name(Category::Power, language);
    let subtitle = model::category_blurb(Category::Power, language);
    let Some(power) = app.power_status() else {
        return widgets::page(
            title,
            subtitle,
            [KeyedView::new(
                "empty",
                widgets::dim(language.pick(Text {
                    en: "The service reports nothing about power.",
                    pt_br: "O serviço não informa nada sobre energia.",
                    es: "El servicio no informa de nada sobre la energía.",
                    fr: "Le service ne signale rien sur l'alimentation.",
                })),
            )],
        );
    };
    let config = app.power_config();
    let mut content = vec![KeyedView::new("keep", keep(app, config, context))];
    if power.held_back {
        let again = app.can_change().then(|| {
            Button::new()
                .is_enabled(app.can_start(&Action::ApplyPower))
                .on_click(context.message(input(PowerInput::ApplyAgain)))
                .content(language.pick(Text {
                    en: "Apply again",
                    pt_br: "Aplicar novamente",
                    es: "Volver a aplicar",
                    fr: "Appliquer à nouveau",
                }))
                .into()
        });
        content.push(KeyedView::new(
            "held-back",
            widgets::banner(
                Tone::Caution,
                app.palette,
                power_model::held_back_text(language),
                again,
            ),
        ));
    }
    if let Some(lines) = power_model::problem_lines(&power.problems, language) {
        content.push(KeyedView::new(
            "problem",
            widgets::banner(
                Tone::Bad,
                app.palette,
                power_model::problem_text(&lines, language),
                None,
            ),
        ));
    }

    if !power.plans.is_empty() {
        content.push(KeyedView::new(
            "plans-heading",
            widgets::heading(language.pick(Text {
                en: "Power plans",
                pt_br: "Planos de energia",
                es: "Planes de energía",
                fr: "Modes de gestion de l'alimentation",
            })),
        ));
        content.extend(plan_choice(app, power, config, context));
        content.extend(power.plans.iter().map(|plan| plan_card(app, power, config, plan, context)));
        if app.snapshot.elevated {
            content.push(KeyedView::new("add-plan", add_plan(app, power, context)));
        }
    }

    // Hibernation and fast startup come before the plan settings: the plan
    // picker speaks for the sections below it, and these are in no plan.
    content.push(KeyedView::new("sleep", sleep_and_hibernation(app, power, context)));
    let tweaks = power_tweaks(app, context);
    if let Some(plan) = power_model::settings_plan(power, app.power_plan.as_deref()) {
        content.extend(plan_settings(app, power, plan, tweaks.is_some(), context));
    }
    if let Some(tweaks) = tweaks {
        content.push(KeyedView::new("tweaks", tweaks));
    }
    widgets::page(title, subtitle, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_proto::power::power_setting;

    fn spec(key: &str) -> &'static PowerSettingSpec {
        power_setting(key).unwrap_or_else(|| panic!("({key}): expected a power setting"))
    }

    #[test]
    fn a_setting_with_a_detail_shows_it_under_its_title() {
        let wake = spec("wake-timers");
        let detail = wake.detail.expect("(wake-timers): expected a detail");
        let expected: View = StackPanel::new()
            .spacing(GAP_TIGHT)
            .vertical_alignment(VerticalAlignment::Center)
            .children((widgets::strong(wake.title), widgets::dim(detail)))
            .into();
        assert_eq!(
            value_title(wake, Language::English),
            expected,
            "(wake-timers): expected title over detail"
        );
    }

    fn button_row(battery: u32, hibernation: bool) -> PowerRow {
        PowerRow {
            spec: spec("power-button"),
            plugged_in: Some(1),
            battery: Some(battery),
            limits: power_model::ChoiceLimits::open(hibernation),
        }
    }

    #[test]
    fn a_row_set_to_hibernate_without_hibernation_says_so_under_its_title() {
        let palette = widgets::Palette::new(ColorScheme::Dark, false);
        let row = button_row(syspilot_proto::power::HIBERNATE_ACTION.0, false);
        let caution = widgets::body(power_model::HIBERNATE_UNAVAILABLE);
        let expected: View = StackPanel::new()
            .spacing(GAP_TIGHT)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                value_title(row.spec, Language::English),
                widgets::toned(caution, Tone::Caution, palette),
            ))
            .into();
        assert_eq!(
            value_text(&row, palette, Language::English),
            expected,
            "(button hibernates): expected a caution"
        );

        let fine = button_row(1, false);
        assert_eq!(
            value_text(&fine, palette, Language::English),
            value_title(fine.spec, Language::English),
            "(button sleeps): expected the title alone"
        );
    }

    /// What `switch_setting` draws, from its parts: the title and detail
    /// and, when given, the caution under them, beside the control.
    fn expected_switch_setting(
        title: &str,
        detail: &str,
        caution: Option<View>,
        control: View,
    ) -> View {
        let mut text = vec![
            KeyedView::new("title", widgets::strong(title)),
            KeyedView::new("detail", widgets::dim(detail)),
        ];
        text.extend(caution.map(|caution| KeyedView::new("unread", caution)));
        widgets::card()
            .content(widgets::beside(
                StackPanel::new().spacing(GAP_TIGHT).keyed_children(text),
                control,
            ))
            .into()
    }

    #[test]
    fn a_switch_that_could_not_be_read_says_so_and_shows_unknown_in_its_place() {
        let palette = widgets::Palette::new(ColorScheme::Dark, false);
        let control: View = widgets::body("switch").into();
        let unread = power_model::hibernation_switch(None, Language::English);
        let caution =
            widgets::toned(widgets::body(power_model::UNREAD_TEXT), Tone::Caution, palette);
        assert_eq!(
            switch_setting("Hibernation", &unread, palette, Language::English, control.clone()),
            expected_switch_setting(
                "Hibernation",
                unread.detail,
                Some(caution.into()),
                widgets::dim(model::UNKNOWN).into()
            ),
            "(hibernation unread): expected the caution under the detail and \"Unknown\" for the switch"
        );

        let read = power_model::hibernation_switch(Some(true), Language::English);
        assert_eq!(
            switch_setting("Hibernation", &read, palette, Language::English, control.clone()),
            expected_switch_setting("Hibernation", read.detail, None, control),
            "(hibernation read): expected the title and detail alone"
        );
    }

    #[test]
    fn a_setting_without_a_detail_shows_its_title_alone() {
        let screen = spec("display-off");
        let expected: View =
            widgets::strong(screen.title).vertical_alignment(VerticalAlignment::Center).into();
        assert_eq!(
            value_title(screen, Language::English),
            expected,
            "(display-off): expected the bare title"
        );
    }
}
