//! A bounded set of process rows keeps live updates responsive on large systems.

use syspilot_proto::process::{Eco, Priority, ProcessRow, Settings};
use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{App, Message, Page, SortBy};
use crate::widgets::{GAP_SMALL, GAP_TIGHT};
use crate::{keys, model, widgets};

use syspilot_proto::process_policy::{Change, rule_for};

fn keep_label(l: Language) -> &'static str {
    l.pick(Text {
        en: "Keep enforced",
        pt_br: "Manter aplicado",
        es: "Mantener aplicado",
        fr: "Maintenir le réglage",
    })
}

pub fn warning(language: Language) -> &'static str {
    language.pick(Text{
        en:"Realtime priority can prevent Windows from finishing important tasks. Your mouse may stop responding, and Windows may be unable to write cached data to disk.",
        pt_br:"A prioridade em tempo real pode impedir o Windows de concluir tarefas importantes. O mouse pode parar de responder e o Windows pode não conseguir gravar dados em cache no disco.",
        es:"La prioridad en tiempo real puede impedir que Windows termine tareas importantes. El mouse puede dejar de responder y Windows podría no guardar los datos en caché en el disco.",
        fr:"La priorité en temps réel peut empêcher Windows de terminer des tâches importantes. La souris peut cesser de répondre et Windows peut ne pas écrire les données en cache sur le disque.",
    })
}

pub fn question(change: &Change, l: Language) -> (String, String, &'static str) {
    let (path, title, action) = match change {
        Change::Save(rule) if rule.keep => (
            &rule.path,
            l.pick(Text {
                en: "Keep Realtime enforced now and on future launches?",
                pt_br: "Manter a prioridade em tempo real agora e nas próximas execuções?",
                es: "¿Mantener la prioridad en tiempo real ahora y en futuros inicios?",
                fr: "Maintenir la priorité temps réel maintenant et aux prochains lancements\u{a0}?",
            }),
            keep_label(l),
        ),
        Change::Save(rule) => (
            &rule.path,
            l.pick(Text {
                en: "Use Realtime now and on future launches?",
                pt_br: "Usar tempo real agora e nas próximas execuções?",
                es: "¿Usar tiempo real ahora y al iniciar en el futuro?",
                fr: "Utiliser la priorité temps réel maintenant et aux prochains lancements\u{a0}?",
            }),
            l.pick(Text {
                en: "Save rule",
                pt_br: "Salvar regra",
                es: "Guardar regla",
                fr: "Enregistrer la règle",
            }),
        ),
        Change::Once { path, .. } => (
            path,
            l.pick(Text {
                en: "Use Realtime once for this process?",
                pt_br: "Usar tempo real só desta vez?",
                es: "¿Usar tiempo real solo esta vez?",
                fr: "Utiliser la priorité temps réel cette fois\u{a0}?",
            }),
            l.pick(Text {
                en: "Apply once",
                pt_br: "Aplicar uma vez",
                es: "Aplicar una vez",
                fr: "Appliquer une fois",
            }),
        ),
        Change::RetryRestore { path } => (
            path,
            l.pick(Text {
                en: "Try restoring the original process settings again?",
                pt_br: "Tentar restaurar as configurações originais do processo novamente?",
                es: "¿Volver a intentar restaurar los ajustes originales del proceso?",
                fr: "Réessayer de restaurer les réglages d'origine du processus\u{a0}?",
            }),
            l.pick(Text {
                en: "Retry restoration",
                pt_br: "Tentar restaurar novamente",
                es: "Reintentar restauración",
                fr: "Réessayer la restauration",
            }),
        ),
        Change::Remove { path } => (
            path,
            l.pick(Text {
                en: "Remove the rule and restore original settings?",
                pt_br: "Remover a regra e restaurar as configurações originais?",
                es: "¿Quitar la regla y restaurar los ajustes originales?",
                fr: "Supprimer la règle et restaurer les paramètres initiaux\u{a0}?",
            }),
            model::remove(l),
        ),
    };
    let body = if matches!(change, Change::Remove { .. } | Change::RetryRestore { .. }) {
        path.clone()
    } else {
        format!("{path}\n\n{}", warning(l))
    };
    (title.into(), body, action)
}

/// What a screen reader calls a button that turns Efficiency mode on or off:
/// the button shows "On" or "Off" beside the name of the setting.
fn efficiency_name(eco: Eco, language: Language) -> String {
    format!("{} · {}", headers(language)[4], eco_label(eco, language))
}

fn editor(app: &App, row: &ProcessRow, context: &ViewContext<App>) -> View {
    use syspilot_proto::process_policy::Rule;
    let l = app.language;
    let (Some(id), Some(path)) = (row.id, row.path.clone()) else {
        return widgets::dim("—").into();
    };
    let draft = app.processes.draft;
    let unmanaged = l.pick(Text {
        en: "Unmanaged",
        pt_br: "Sem gerenciamento",
        es: "Sin administrar",
        fr: "Non géré",
    });
    let mut priorities = vec![
        None,
        Some(Priority::Low),
        Some(Priority::BelowNormal),
        Some(Priority::Normal),
        Some(Priority::AboveNormal),
        Some(Priority::High),
    ];
    if app.preferences.show_realtime {
        priorities.push(Some(Priority::Realtime));
    }
    let priority = ComboBox::new()
        .automation_name(headers(l)[3])
        .width(EDITOR_LIST_WIDTH)
        .items_source(
            priorities
                .iter()
                .map(|v| v.map_or(unmanaged, |p| priority_label(p, l)))
                .collect::<Vec<_>>(),
        )
        .selected_index(priorities.iter().position(|v| *v == draft.priority))
        .on_selection_changed(context.callback(move |i: Option<usize>| {
            Message::ProcessDraft(Settings {
                priority: i.and_then(|n| priorities.get(n).copied()).unwrap_or(draft.priority),
                ..draft
            })
        }));
    let mut items = vec![
        KeyedView::new("path", widgets::strong(format!("{path} · PID {}", row.pid))),
        KeyedView::new("priority", editor_row(app.narrow(), headers(l)[3], priority)),
    ];
    if app.level() == model::ViewLevel::Advanced {
        let options = [None, Some(Eco::System), Some(Eco::On), Some(Eco::Off)];
        let eco = ComboBox::new()
            .automation_name("EcoQoS")
            .width(EDITOR_LIST_WIDTH)
            .items_source(options.map(|v| v.map_or(unmanaged, |e| eco_label(e, l))))
            .selected_index(options.iter().position(|v| *v == draft.eco))
            .on_selection_changed(context.callback(move |i: Option<usize>| {
                Message::ProcessDraft(Settings {
                    eco: i.and_then(|n| options.get(n).copied()).unwrap_or(draft.eco),
                    ..draft
                })
            }));
        items.push(KeyedView::new("eco", editor_row(app.narrow(), "EcoQoS", eco)));
    }
    let preset = Settings { priority: Some(Priority::Low), eco: Some(Eco::On) };
    let reset = Settings { priority: Some(Priority::Normal), eco: Some(Eco::System) };
    items.push(KeyedView::new(
        "preset",
        editor_row(
            app.narrow(),
            headers(l)[4],
            StackPanel::new().orientation(Orientation::Horizontal).spacing(GAP_SMALL).children((
                Button::new()
                    .content(eco_label(Eco::On, l))
                    .automation_name(efficiency_name(Eco::On, l))
                    .on_click(context.message(Message::ProcessDraft(preset))),
                Button::new()
                    .content(eco_label(Eco::Off, l))
                    .automation_name(efficiency_name(Eco::Off, l))
                    .on_click(context.message(Message::ProcessDraft(reset))),
            )),
        ),
    ));
    let enabled = draft != Settings::default()
        && !app.processes.sending
        && (draft.priority != Some(Priority::Realtime) || app.preferences.show_realtime);
    let can_save = enabled && app.processes.report.as_ref().is_some_and(Result::is_ok);
    let once = Change::Once { id, path: path.clone(), settings: draft };
    let keep = Change::Save(Rule { keep: true, path: path.clone(), settings: draft });
    let save = Change::Save(Rule { keep: false, path, settings: draft });
    let actions = StackPanel::new()
        .orientation(if app.narrow() { Orientation::Vertical } else { Orientation::Horizontal })
        .spacing(GAP_SMALL)
        .children((
            Button::new()
                .content(l.pick(Text {
                    en: "Apply once",
                    pt_br: "Aplicar uma vez",
                    es: "Aplicar una vez",
                    fr: "Appliquer une fois",
                }))
                .is_enabled(enabled)
                .on_click(context.message(Message::SubmitProcess(once))),
            Button::new()
                .content(l.pick(Text {
                    en: "Apply on launch",
                    pt_br: "Aplicar ao iniciar",
                    es: "Aplicar al iniciar",
                    fr: "Appliquer au lancement",
                }))
                .is_enabled(can_save)
                .on_click(context.message(Message::SubmitProcess(save))),
            Button::new()
                .content(keep_label(l))
                .is_enabled(can_save)
                .on_click(context.message(Message::SubmitProcess(keep))),
            Button::new()
                .content(model::cancel(l))
                .on_click(context.message(Message::EditProcess(None))),
        ));
    items.push(KeyedView::new("scope",widgets::caption(l.pick(Text{
        en:"\"Keep enforced\" checks when processes start or exit, at most once every 5 seconds. Changes can last until another process event. Repeated changes pause checks.",
        pt_br:"\"Manter aplicado\" verifica quando processos iniciam ou terminam, no máximo a cada 5 segundos. Alterações podem durar até outro evento de processo. Alterações repetidas pausam as verificações.",
        es:"\"Mantener aplicado\" comprueba los ajustes al iniciarse o terminar procesos, como máximo cada 5 segundos. Los cambios pueden durar hasta otro evento de proceso. Los cambios repetidos pausan las comprobaciones.",
        fr:"Les réglages sont vérifiés au démarrage ou à la fin de processus, au plus une fois toutes les 5 secondes. Les changements peuvent durer jusqu'au prochain événement. Des changements répétés suspendent les vérifications."
    }))));
    items.push(KeyedView::new(
        "unmanaged-help",
        widgets::caption(l.pick(Text {
            en: "\"Apply once\" skips unmanaged settings. Saving a rule restores the original values for settings you stop managing.",
            pt_br: "\"Aplicar uma vez\" ignora configurações sem gerenciamento. Salvar uma regra restaura os valores originais das configurações que você deixar de gerenciar.",
            es: "\"Aplicar una vez\" omite los ajustes sin administrar. Al guardar una regla se restauran los valores originales de los ajustes que dejes de administrar.",
            fr: "«\u{a0}Appliquer une fois\u{a0}» ignore les paramètres non gérés. Enregistrer une règle rétablit les valeurs initiales des paramètres que vous cessez de gérer.",
        })),
    ));
    items.push(KeyedView::new("actions", actions));
    widgets::card().content(StackPanel::new().spacing(GAP_SMALL).keyed_children(items)).into()
}

const PER_PAGE: usize = 20;

/// Width of the list of orders, which holds the longest line in any language.
const SORT_LIST_WIDTH: f64 = 200.0;

/// Width of the column with a process's button, which holds the longest of
/// its texts ("Au lancement").
const EDIT_COLUMN_WIDTH: f64 = 120.0;

/// Width of the editor's lists. They keep it whichever line is picked, so
/// that they stay in line with each other.
const EDITOR_LIST_WIDTH: f64 = 200.0;

/// A row of the editor: what is set, and the control that sets it.
fn editor_row(narrow: bool, label: &str, control: impl Into<View>) -> View {
    let label = widgets::body(label).vertical_alignment(VerticalAlignment::Center);
    widgets::beside_or_below(narrow, label, control)
}

/// The end of a process's line, with its button when it has one: the buttons
/// end at the edge of the card, whatever they say.
fn edit_column(button: Option<Button>) -> Border {
    let column = Border::new().width(EDIT_COLUMN_WIDTH);
    match button {
        Some(button) => column.content(button.horizontal_alignment(HorizontalAlignment::Right)),
        None => column,
    }
}

fn priority_label(value: Priority, language: Language) -> &'static str {
    language.pick(match value {
        Priority::Low => Text { en: "Low", pt_br: "Baixa", es: "Baja", fr: "Basse" },
        Priority::BelowNormal => Text {
            en: "Below normal",
            pt_br: "Abaixo do normal",
            es: "Inferior a la normal",
            fr: "Inférieure à la normale",
        },
        Priority::Normal => Text { en: "Normal", pt_br: "Normal", es: "Normal", fr: "Normale" },
        Priority::AboveNormal => Text {
            en: "Above normal",
            pt_br: "Acima do normal",
            es: "Superior a la normal",
            fr: "Supérieure à la normale",
        },
        Priority::High => Text { en: "High", pt_br: "Alta", es: "Alta", fr: "Haute" },
        Priority::Realtime => {
            Text { en: "Realtime", pt_br: "Tempo real", es: "Tiempo real", fr: "Temps réel" }
        }
    })
}

fn eco_label(value: Eco, language: Language) -> &'static str {
    language.pick(match value {
        Eco::System => Text {
            en: "System managed",
            pt_br: "Pelo sistema",
            es: "Por el sistema",
            fr: "Géré par Windows",
        },
        Eco::On => Text { en: "On", pt_br: "Ativado", es: "Activado", fr: "Activé" },
        Eco::Off => Text { en: "Off", pt_br: "Desativado", es: "Desactivado", fr: "Désactivé" },
    })
}

fn efficiency(settings: Settings) -> Option<bool> {
    match (settings.priority, settings.eco) {
        (Some(Priority::Low), Some(Eco::On)) => Some(true),
        (Some(_), Some(_)) => Some(false),
        _ => None,
    }
}

fn matching<'a>(rows: &'a [ProcessRow], filter: &str) -> Vec<&'a ProcessRow> {
    let needle = filter.trim().to_lowercase();
    rows.iter()
        .filter(|row| {
            needle.is_empty()
                || row.name.to_lowercase().contains(&needle)
                || row.pid.to_string().contains(&needle)
                || row.path.as_ref().is_some_and(|path| path.to_lowercase().contains(&needle))
        })
        .collect()
}

fn headers(language: Language) -> [&'static str; 6] {
    [
        language.pick(Text {
            en: "Name · PID",
            pt_br: "Nome · PID",
            es: "Nombre · PID",
            fr: "Nom · PID",
        }),
        "CPU",
        language.pick(Text { en: "Memory", pt_br: "Memória", es: "Memoria", fr: "Mémoire" }),
        language.pick(Text {
            en: "Priority",
            pt_br: "Prioridade",
            es: "Prioridad",
            fr: "Priorité",
        }),
        language.pick(Text {
            en: "Efficiency mode",
            pt_br: "Modo de eficiência",
            es: "Modo de eficiencia",
            fr: "Mode efficacité",
        }),
        "EcoQoS",
    ]
}

fn fields(row: &ProcessRow, language: Language) -> [String; 6] {
    let missing = language.pick(Text {
        en: "Unavailable",
        pt_br: "Indisponível",
        es: "No disponible",
        fr: "Indisponible",
    });
    [
        format!("{} · {}", row.name, row.pid),
        row.cpu.map_or_else(
            || "—".into(),
            |v| syspilot_text::format::percent(language, model::decimal(f64::from(v), 1)),
        ),
        row.memory.map_or_else(|| "—".into(), |v| model::bytes_text(v as f64)),
        row.settings.priority.map_or(missing, |p| priority_label(p, language)).to_owned(),
        efficiency(row.settings)
            .map_or(missing, |on| eco_label(if on { Eco::On } else { Eco::Off }, language))
            .to_owned(),
        row.settings.eco.map_or(missing, |eco| eco_label(eco, language)).to_owned(),
    ]
}

fn columns(values: [&str; 6], header: bool) -> View {
    let cells = values.into_iter().enumerate().map(|(i, value)| {
        let text = if header {
            widgets::caption(value)
        } else if i == 0 {
            widgets::strong(value)
        } else {
            widgets::body(value)
        };
        KeyedView::new(i.to_string(), widgets::column(i as i32).content(text))
    });
    Grid::new()
        .columns([2.3, 0.85, 1.15, 1.45, 1.4, 1.45].map(GridLength::Star))
        .column_spacing(GAP_SMALL)
        .keyed_children(cells)
        .into()
}

fn process_line(row: &ProcessRow, language: Language, narrow: bool) -> View {
    let values = fields(row, language);
    if !narrow {
        return columns(values.each_ref().map(String::as_str), false);
    }
    let [name, cpu, memory, priority, mode, eco] = values;
    let [_, _, ram, priority_title, mode_title, _] = headers(language);
    StackPanel::new()
        .spacing(GAP_TIGHT)
        .children((
            widgets::strong(name),
            widgets::body(format!("CPU {cpu}   ·   {ram} {memory}")),
            widgets::dim(format!(
                "{priority_title} · {priority}\n{mode_title} · {mode}   ·   EcoQoS · {eco}"
            )),
        ))
        .into()
}

fn sort_label(sort: SortBy, language: Language) -> &'static str {
    language.pick(match sort {
        SortBy::Name => Text {
            en: "Sort by name",
            pt_br: "Ordenar por nome",
            es: "Ordenar por nombre",
            fr: "Trier par nom",
        },
        SortBy::Cpu => Text {
            en: "Sort by CPU",
            pt_br: "Ordenar por CPU",
            es: "Ordenar por CPU",
            fr: "Trier par CPU",
        },
        SortBy::Memory => Text {
            en: "Sort by memory",
            pt_br: "Ordenar por memória",
            es: "Ordenar por memoria",
            fr: "Trier par mémoire",
        },
    })
}

/// The list of orders, in which each line says that it sorts: it stands
/// beside the search box with no label of its own.
fn sort_list(sort: SortBy, language: Language) -> ComboBox {
    ComboBox::new()
        .items_source(SortBy::ALL.map(|sort| sort_label(sort, language)))
        .selected_index(SortBy::ALL.iter().position(|listed| *listed == sort))
        .automation_name(language.pick(Text {
            en: "Order of the list",
            pt_br: "Ordem da lista",
            es: "Orden de la lista",
            fr: "Ordre de la liste",
        }))
        .width(SORT_LIST_WIDTH)
}

pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let hint = language.pick(Text {
        en: "Search by name, path or PID",
        pt_br: "Pesquisar por nome, caminho ou PID",
        es: "Buscar por nombre, ruta o PID",
        fr: "Rechercher par nom, chemin ou PID",
    });
    let filter = widgets::with_keys(
        TextBox::new()
            .text(app.filter.clone())
            .placeholder_text(hint)
            .automation_name(hint)
            .on_text_changed(widgets::on_text(context, Message::Filter)),
        widgets::on_enter_escape(
            context,
            keys::filter(&app.filter),
            Message::Filter(app.filter.clone()),
            Message::Filter(String::new()),
        ),
    );
    let state = &app.processes;
    let sort = sort_list(state.sort, language)
        .on_selection_changed(context.callback(Message::SortProcesses));
    let mut content = vec![KeyedView::new(
        "search",
        widgets::beside_spaced(GAP_SMALL, filter, Some(sort.into())),
    )];
    let matches = matching(&state.rows, &app.filter);
    let count = matches.len();
    let last = count.saturating_sub(1) / PER_PAGE;
    let page = state.page.min(last);
    if let Some(error) = &state.error {
        content.push(KeyedView::new(
            "error",
            widgets::body(model::refusal::request_failure_text(error, language)),
        ));
    } else if count == 0 {
        content.push(KeyedView::new(
            "empty",
            widgets::dim(language.pick(if state.loaded {
                Text {
                    en: "No matching processes.",
                    pt_br: "Nenhum processo encontrado.",
                    es: "No hay procesos coincidentes.",
                    fr: "Aucun processus correspondant.",
                }
            } else {
                Text {
                    en: "Reading processes…",
                    pt_br: "Lendo processos…",
                    es: "Leyendo procesos…",
                    fr: "Lecture des processus…",
                }
            })),
        ));
    } else {
        let first = page * PER_PAGE;
        if last > 0 {
            let controls = StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(GAP_SMALL)
                .children((
                    Button::new()
                        .content(language.pick(Text {
                            en: "Previous",
                            pt_br: "Anterior",
                            es: "Anterior",
                            fr: "Précédent",
                        }))
                        .is_enabled(page > 0)
                        .on_click(context.message(Message::ProcessPage(page.saturating_sub(1)))),
                    widgets::body(format!(
                        "{}–{} / {count}",
                        first + 1,
                        (first + PER_PAGE).min(count)
                    ))
                    .vertical_alignment(VerticalAlignment::Center),
                    Button::new()
                        .content(language.pick(Text {
                            en: "Next",
                            pt_br: "Próxima",
                            es: "Siguiente",
                            fr: "Suivant",
                        }))
                        .is_enabled(page < last)
                        .on_click(context.message(Message::ProcessPage(page + 1))),
                ));
            content.push(KeyedView::new("pages", controls));
        }
        let mut lines = Vec::new();
        if !app.narrow() {
            let labels = columns(headers(language), true);
            let labels =
                if app.can_change() { widgets::beside(labels, edit_column(None)) } else { labels };
            lines.push(KeyedView::new("labels", labels));
        }
        for row in matches.into_iter().skip(first).take(PER_PAGE) {
            let key = format!("{}-{:?}", row.pid, row.id);
            let line = process_line(row, language, app.narrow());
            let report = state.report.as_ref().and_then(|r| r.as_ref().ok());
            let saved = report.and_then(|r| rule_for(&r.rules, row.path.as_deref()));
            let label = if row.id.is_some_and(|id| report.is_some_and(|r| r.paused.contains(&id))) {
                language.pick(Text {
                    en: "Paused",
                    pt_br: "Pausada",
                    es: "En pausa",
                    fr: "En pause",
                })
            } else if saved.is_some_and(|r| r.keep) {
                language.pick(Text {
                    en: "Enforced",
                    pt_br: "Aplicada",
                    es: "Aplicada",
                    fr: "Appliquée",
                })
            } else if saved.is_some() {
                language.pick(Text {
                    en: "On launch",
                    pt_br: "Ao iniciar",
                    es: "Al iniciar",
                    fr: "Au lancement",
                })
            } else {
                language.pick(Text { en: "Edit", pt_br: "Editar", es: "Editar", fr: "Modifier" })
            };
            if app.can_change() && row.id.is_some() && row.path.is_some() {
                let edit = Button::new()
                    .content(label)
                    .automation_name(format!("{label} {} · {}", row.name, row.pid))
                    .is_enabled(!state.sending && report.is_some())
                    .on_click(context.message(Message::EditProcess(row.id)));
                let edit = if state.closed == row.id {
                    edit.element_ref(&state.closed_button)
                } else {
                    edit
                };
                lines.push(KeyedView::new(
                    key.clone(),
                    widgets::beside(line, edit_column(Some(edit))),
                ));
                if state.editing == row.id {
                    lines.push(KeyedView::new(format!("edit-{key}"), editor(app, row, context)));
                }
            } else {
                let line =
                    if app.can_change() { widgets::beside(line, edit_column(None)) } else { line };
                lines.push(KeyedView::new(key, line));
            }
        }
        content.push(KeyedView::new(
            "list",
            widgets::card()
                .content(StackPanel::new().spacing(widgets::GAP_MEDIUM).keyed_children(lines)),
        ));
    }
    if let Some(report) = &state.report {
        match report {
            Err(e) => content.push(KeyedView::new(
                "report-error",
                widgets::dim(model::refusal::request_failure_text(e, language)),
            )),
            Ok(report) => {
                if !report.rules.is_empty() {
                    content.push(KeyedView::new(
                        "rules",
                        widgets::heading(language.pick(Text {
                            en: "Saved rules",
                            pt_br: "Regras salvas",
                            es: "Reglas guardadas",
                            fr: "Règles enregistrées",
                        })),
                    ));
                }
                for rule in &report.rules {
                    let path = rule.path.clone();
                    let scope = if rule.keep {
                        keep_label(language)
                    } else {
                        language.pick(Text {
                            en: "On launch",
                            pt_br: "Ao iniciar",
                            es: "Al iniciar",
                            fr: "Au lancement",
                        })
                    };
                    let priority =
                        rule.settings.priority.map_or("—", |v| priority_label(v, language));
                    let eco = rule.settings.eco.map_or("—", |v| eco_label(v, language));
                    let change = Change::Remove { path: path.clone() };
                    let remove = question(&change, language).2;
                    let button = Button::new()
                        .content(remove)
                        .automation_name(format!("{remove} {path}"))
                        .is_enabled(!state.sending)
                        .on_click(context.message(Message::SubmitProcess(change)));
                    content.push(KeyedView::new(
                        format!("rule-{path}"),
                        widgets::card().content(widgets::beside(
                            StackPanel::new().spacing(GAP_TIGHT).children((
                                widgets::strong(&path),
                                widgets::dim(format!(
                                    "{scope}   ·   {} · {priority}   ·   EcoQoS · {eco}",
                                    headers(language)[3]
                                )),
                            )),
                            button,
                        )),
                    ));
                }
                for path in &report.pending_restorations {
                    let change = Change::RetryRestore { path: path.clone() };
                    let retry = question(&change, language).2;
                    let button = Button::new()
                        .content(retry)
                        .automation_name(format!("{retry} {path}"))
                        .is_enabled(!state.sending)
                        .on_click(context.message(Message::SubmitProcess(change)));
                    content.push(KeyedView::new(
                        format!("retry-{path}"),
                        widgets::card().content(widgets::beside(
                            widgets::strong(path).vertical_alignment(VerticalAlignment::Center),
                            button,
                        )),
                    ));
                }
                if !report.history.is_empty() {
                    content.push(KeyedView::new(
                        "history",
                        widgets::heading(Page::History.label(language)),
                    ));
                    for (i, event) in report.history.iter().enumerate() {
                        content.push(KeyedView::new(format!("log-{i}"), widgets::dim(event)));
                    }
                }
            }
        }
    }
    widgets::page(Page::Processes.label(language),language.pick(Text {
        en:"CPU and memory usage by process. A dash means a reading isn't available yet.",
        pt_br:"Uso de CPU e memória por processo. Um traço indica uma leitura ainda indisponível.",
        es:"Uso de CPU y memoria por proceso. Un guion indica que la lectura aún no está disponible.",
        fr:"Utilisation du processeur et de la mémoire par processus. Un tiret indique une valeur encore indisponible.",
    }),content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backend::Backend,
        demo::{DemoBackend, Scenario},
    };

    #[test]
    fn confirmation_names_the_executable_and_the_scope() {
        let path = r"C:\Apps\Editor.exe".to_owned();
        let settings = Settings { priority: Some(Priority::Realtime), eco: None };
        let save = Change::Save(syspilot_proto::process_policy::Rule {
            keep: false,
            path: path.clone(),
            settings,
        });
        let retry = Change::RetryRestore { path: path.clone() };
        let (title, body, action) = question(&retry, Language::English);
        assert!(title.contains("original process settings"));
        assert_eq!(body, path);
        assert_eq!(action, "Retry restoration");
        let (title, body, _) = question(&save, Language::English);
        assert!(title.contains("future launches"));
        assert!(body.contains(&path) && body.contains("cached data"));
        let keep = Change::Save(syspilot_proto::process_policy::Rule {
            keep: true,
            path: path.clone(),
            settings,
        });
        let (title, body, action) = question(&keep, Language::English);
        assert!(title.contains("future launches") && title.contains("enforced"));
        assert_eq!(action, "Keep enforced");
        assert!(body.contains(&path) && body.contains("cached data"));
        let once = Change::Once {
            id: syspilot_proto::process::ProcessId { pid: 5, created: 1 },
            path,
            settings,
        };
        assert!(question(&once, Language::English).0.contains("once"));
    }

    #[test]
    fn the_list_of_orders_stands_at_the_one_in_use_and_every_line_differs() {
        for language in Language::ALL {
            let mut labels = SortBy::ALL.map(|sort| sort_label(sort, language)).to_vec();
            labels.dedup();
            assert_eq!(labels.len(), 3, "({language:?}): received {labels:?}");
        }
        let expected = ComboBox::new()
            .items_source(["Sort by name", "Sort by CPU", "Sort by memory"])
            .selected_index(Some(2))
            .automation_name("Order of the list")
            .width(SORT_LIST_WIDTH);
        assert_eq!(sort_list(SortBy::Memory, Language::English), expected);
    }

    #[test]
    fn the_buttons_of_the_list_end_at_the_edge_of_the_card() {
        let column = Border::new().width(120.0);
        assert_eq!(edit_column(None), column.clone(), "(no button): expected the room kept");
        assert_eq!(
            edit_column(Some(Button::new().content("Edit"))),
            column.content(
                Button::new().content("Edit").horizontal_alignment(HorizontalAlignment::Right)
            ),
        );
    }

    #[test]
    fn an_editor_row_has_its_label_in_the_middle_of_its_control() {
        let control = || ComboBox::new().width(EDITOR_LIST_WIDTH);
        let label = || widgets::body("Priority").vertical_alignment(VerticalAlignment::Center);
        assert_eq!(editor_row(false, "Priority", control()), widgets::beside(label(), control()));
        assert_ne!(
            editor_row(true, "Priority", control()),
            editor_row(false, "Priority", control()),
            "(narrow window): expected the control under its label"
        );
    }

    #[test]
    fn efficiency_buttons_are_named_after_the_setting() {
        assert_eq!(efficiency_name(Eco::On, Language::English), "Efficiency mode · On");
        for language in Language::ALL {
            let names = [Eco::On, Eco::Off].map(|eco| efficiency_name(eco, language));
            assert_ne!(names[0], names[1], "({language:?})");
        }
    }

    #[test]
    fn search_and_render_preserve_distinct_instances_and_partial_settings() {
        let rows = DemoBackend::new(Scenario::Healthy).processes().unwrap();
        assert_eq!(matching(&rows, " BROWSER ").len(), 2);
        assert_eq!(matching(&rows, r"apps\EDITOR")[0].pid, 1376);
        let mut row = matching(&rows, "6572")[0].clone();
        let language = Language::English;
        assert_eq!(fields(&row, language)[3..], ["Below normal", "Off", "On"]);
        assert_eq!(efficiency(rows[1].settings), Some(true));
        row.settings.priority = None;
        row.cpu = None;
        assert_eq!(
            fields(&row, language)[1..],
            ["—", "64.0 MB", "Unavailable", "Unavailable", "On"]
        );
        row.cpu = Some(4.25);
        assert_eq!(fields(&row, Language::French)[1], "4.2\u{a0}%", "(French): expected its space");
        assert_eq!(fields(&row, language)[1], "4.2%");
        let wide = columns(fields(&row, language).each_ref().map(String::as_str), false);
        assert_eq!(process_line(&row, language, false), wide);
        assert_ne!(process_line(&row, language, true), wide);
    }
}
