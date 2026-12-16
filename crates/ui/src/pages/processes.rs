//! A bounded set of process rows keeps live updates responsive on large systems.

use syspilot_proto::process::{Eco, Priority, ProcessRow, Settings};
use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{App, Message, Page};
use crate::widgets::{GAP_SMALL, GAP_TIGHT};
use crate::{keys, model, widgets};

const PER_PAGE: usize = 20;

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
        row.cpu.map_or_else(|| "—".into(), |v| format!("{}%", model::decimal(f64::from(v), 1))),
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
    let mut content = vec![KeyedView::new("search", filter)];
    let state = &app.processes;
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
            lines.push(KeyedView::new("labels", columns(headers(language), true)));
        }
        for row in matches.into_iter().skip(first).take(PER_PAGE) {
            let key = format!("{}-{:?}", row.pid, row.id);
            lines.push(KeyedView::new(key, process_line(row, language, app.narrow())));
        }
        content.push(KeyedView::new(
            "list",
            widgets::card()
                .content(StackPanel::new().spacing(widgets::GAP_MEDIUM).keyed_children(lines)),
        ));
    }
    widgets::page(Page::Processes.label(language),language.pick(Text {
        en:"CPU and memory usage by process. A dash means a reading isn’t available yet.",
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
        let wide = columns(fields(&row, language).each_ref().map(String::as_str), false);
        assert_eq!(process_line(&row, language, false), wide);
        assert_ne!(process_line(&row, language, true), wide);
    }
}
