//! What this PC is made of.

use std::collections::HashMap;

use windows_reactor::*;

use syspilot_text::Text;

use crate::app::{App, Page};
use crate::model::{self, ViewLevel};
use crate::widgets::{self, GAP_SMALL, GAP_TIGHT};

/// The rows that have a value, each keyed by its label, so that a value that
/// appears or goes away doesn't move the keys of the rows after it. A label
/// that repeats in one list gets the number of the repeat after it.
fn facts(rows: impl IntoIterator<Item = (String, String)>) -> View {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let rows = rows.into_iter().filter(|(_, value)| !value.is_empty()).map(|(label, value)| {
        let times = seen.entry(label.clone()).or_insert(0);
        *times += 1;
        let key = if *times == 1 { label.clone() } else { format!("{label} #{times}") };
        KeyedView::new(key, widgets::fact(label, value))
    });
    widgets::card().content(StackPanel::new().spacing(GAP_SMALL).keyed_children(rows)).into()
}

/// The system page.
/// `show_advanced` is what the button under a Simple page does.
pub fn view(app: &App, show_advanced: Callback<()>) -> View {
    let language = app.language;
    let summary = &app.snapshot.system.summary;
    let memory = if summary.memory_bytes == 0 {
        String::new()
    } else {
        model::bytes_text(summary.memory_bytes as f64)
    };
    let overview = [
        (
            language.pick(Text {
                en: "Computer",
                pt_br: "Computador",
                es: "Equipo",
                fr: "Ordinateur",
            }),
            summary.computer.clone(),
        ),
        (
            language.pick(Text { en: "Model", pt_br: "Modelo", es: "Modelo", fr: "Modèle" }),
            summary.model.clone(),
        ),
        (
            language.pick(Text {
                en: "Processor",
                pt_br: "Processador",
                es: "Procesador",
                fr: "Processeur",
            }),
            summary.cpu.clone(),
        ),
        (
            language.pick(Text {
                en: "Graphics",
                pt_br: "Placa de vídeo",
                es: "Tarjeta gráfica",
                fr: "Carte graphique",
            }),
            summary.gpus.join(", "),
        ),
        (
            language.pick(Text { en: "Memory", pt_br: "Memória", es: "Memoria", fr: "Mémoire" }),
            memory,
        ),
        ("Windows", summary.os.clone()),
        ("BIOS", summary.bios.clone()),
    ]
    .map(|(label, value)| (label.to_owned(), value));
    let known = overview.iter().any(|(_, value)| !value.is_empty());

    let mut content = vec![if known {
        KeyedView::new("summary", facts(overview))
    } else {
        KeyedView::new(
            "summary",
            widgets::dim(language.pick(Text {
                en: "The service reports no details about this PC.",
                pt_br: "O serviço não informa detalhes sobre este PC.",
                es: "El servicio no informa de ningún detalle sobre este PC.",
                fr: "Le service ne signale aucun détail sur ce PC.",
            })),
        )
    }];
    if app.level() == ViewLevel::Advanced {
        for (index, section) in app.snapshot.system.sections.iter().enumerate() {
            let group = StackPanel::new()
                .spacing(GAP_TIGHT)
                .children((widgets::strong(&section.title), facts(section.rows.iter().cloned())));
            content.push(KeyedView::new(format!("section-{index}"), group));
        }
    } else if !app.snapshot.system.sections.is_empty() {
        content.push(KeyedView::new(
            "more",
            widgets::beside_or_below(
                app.narrow(),
                widgets::dim(language.pick(Text {
                    en: "The Advanced level lists every component in detail.",
                    pt_br: "O nível Avançado lista cada componente em detalhes.",
                    es: "El nivel Avanzado muestra cada componente en detalle.",
                    fr: "Le niveau Avancé détaille chaque composant.",
                }))
                .vertical_alignment(VerticalAlignment::Center),
                Button::new().on_click(show_advanced).content(model::show_advanced(language)),
            ),
        ));
    }
    widgets::page(
        Page::System.label(language),
        language.pick(Text {
            en: "What this PC is made of.",
            pt_br: "Do que este PC é feito.",
            es: "De qué está hecho este PC.",
            fr: "Ce qui compose ce PC.",
        }),
        content,
    )
}

#[cfg(test)]
mod tests {
    use syspilot_proto::message::{InfoSection, SystemInfo, SystemSummary};

    use super::*;
    use crate::model::Snapshot;

    fn rows(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items.iter().map(|(label, value)| ((*label).to_owned(), (*value).to_owned())).collect()
    }

    /// What `facts` draws for the rows given as (key, label, value), with the
    /// keys spelled out.
    fn expected_facts(keyed: &[(&str, &str, &str)]) -> View {
        let rows = keyed
            .iter()
            .map(|(key, label, value)| KeyedView::new(*key, widgets::fact(*label, *value)));
        widgets::card().content(StackPanel::new().spacing(GAP_SMALL).keyed_children(rows)).into()
    }

    #[test]
    fn a_row_with_no_value_is_left_out_and_the_rest_keep_their_labels_as_keys() {
        let received = facts(rows(&[("Computer", "WORKSTATION"), ("Model", ""), ("BIOS", "F4")]));
        assert_eq!(
            received,
            expected_facts(&[("Computer", "Computer", "WORKSTATION"), ("BIOS", "BIOS", "F4")]),
            "(facts with one empty value): expected the Model row left out | received: {received:?}"
        );
    }

    #[test]
    fn a_value_that_appears_does_not_change_the_keys_of_the_rows_after_it() {
        let without = facts(rows(&[("Computer", "WORKSTATION"), ("Model", ""), ("BIOS", "F4")]));
        let with =
            facts(rows(&[("Computer", "WORKSTATION"), ("Model", "Example board"), ("BIOS", "F4")]));
        assert_eq!(
            without,
            expected_facts(&[("Computer", "Computer", "WORKSTATION"), ("BIOS", "BIOS", "F4")]),
            "(Model empty): expected the keys Computer and BIOS | received: {without:?}"
        );
        assert_eq!(
            with,
            expected_facts(&[
                ("Computer", "Computer", "WORKSTATION"),
                ("Model", "Model", "Example board"),
                ("BIOS", "BIOS", "F4"),
            ]),
            "(Model set): expected BIOS to keep its key | received: {with:?}"
        );
    }

    #[test]
    fn a_label_that_repeats_gets_a_key_of_its_own() {
        let received = facts(rows(&[("Slot", "A1"), ("Slot", "A2"), ("Size", "16 GB")]));
        assert_eq!(
            received,
            expected_facts(&[
                ("Slot", "Slot", "A1"),
                ("Slot #2", "Slot", "A2"),
                ("Size", "Size", "16 GB"),
            ]),
            "(repeated label): expected the second Slot keyed apart | received: {received:?}"
        );
    }

    #[test]
    fn a_pc_with_no_details_says_so_instead_of_listing_empty_rows() {
        let app = App::showing(Snapshot::default());
        let show_advanced = Callback::new(|()| {});
        let expected = widgets::page(
            "System",
            "What this PC is made of.",
            [KeyedView::new(
                "summary",
                widgets::dim("The service reports no details about this PC."),
            )],
        );
        let received = view(&app, show_advanced.clone());
        assert_eq!(
            received, expected,
            "(system page with no details): expected the one line | received: {received:?}"
        );
    }

    #[test]
    fn a_pc_with_details_lists_the_known_ones_and_points_to_the_advanced_level() {
        let snapshot = Snapshot {
            system: SystemInfo {
                summary: SystemSummary {
                    computer: "WORKSTATION".into(),
                    gpus: vec!["GPU one".into(), "GPU two".into()],
                    memory_bytes: 16 * 1024 * 1024 * 1024,
                    ..SystemSummary::default()
                },
                sections: vec![InfoSection { title: "Processor".into(), rows: Vec::new() }],
            },
            ..Snapshot::default()
        };
        let app = App::showing(snapshot);
        let show_advanced = Callback::new(|()| {});
        let expected = widgets::page(
            "System",
            "What this PC is made of.",
            [
                KeyedView::new(
                    "summary",
                    expected_facts(&[
                        ("Computer", "Computer", "WORKSTATION"),
                        ("Graphics", "Graphics", "GPU one, GPU two"),
                        ("Memory", "Memory", &model::bytes_text(16.0 * 1024.0 * 1024.0 * 1024.0)),
                    ]),
                ),
                KeyedView::new(
                    "more",
                    widgets::beside(
                        widgets::dim("The Advanced level lists every component in detail.")
                            .vertical_alignment(VerticalAlignment::Center),
                        Button::new()
                            .on_click(show_advanced.clone())
                            .content("Show advanced settings"),
                    ),
                ),
            ],
        );
        let received = view(&app, show_advanced.clone());
        assert_eq!(
            received, expected,
            "(system page at the default level): expected the known facts and the Advanced note | received: {received:?}"
        );
    }
}
