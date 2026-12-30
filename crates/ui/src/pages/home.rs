//! Home: is everything in place, how is the machine doing, where to go.

use syspilot_proto::message::DriverState;
use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{App, Page, Press};
use crate::model::{
    self, AttentionPlace, CHART_POINTS, CategoryCount, Overview, TileLayout, Tone, ViewLevel,
};
use crate::pages::get_pawnio;
use crate::widgets::{
    self, CARD_PADDING, GAP_MEDIUM, GAP_SMALL, GAP_TIGHT, TEXT_FIGURE, TEXT_SUBTITLE,
};

/// What the headline says while the hardware answers are on their way.
const HEADLINE_LOADING: &str = "Checking your PC";

fn headline(
    overview: &Overview,
    attention: usize,
    loading: bool,
    language: Language,
) -> (String, String, Tone) {
    let tweaks = match (language, overview.enabled) {
        (Language::English, 0) => "No tweaks are turned on yet.".to_owned(),
        (Language::English, 1) if overview.applied == 1 => "1 tweak is on and in place.".to_owned(),
        // One turned on and not in place: "0 of 1 tweaks" reads badly.
        (Language::English, 1) => "The tweak you turned on isn't in place yet.".to_owned(),
        (Language::English, count) if overview.applied == count => {
            format!("All {count} tweaks you turned on are in place.")
        }
        (Language::English, count) if overview.applied == 1 => {
            format!("1 of {count} tweaks you turned on is in place.")
        }
        (Language::English, count) => {
            format!("{} of {count} tweaks you turned on are in place.", overview.applied)
        }
        (Language::PortugueseBrazil, 0) => "Nenhum ajuste está ativado ainda.".to_owned(),
        (Language::PortugueseBrazil, 1) if overview.applied == 1 => {
            "1 ajuste está ativado e aplicado.".to_owned()
        }
        (Language::PortugueseBrazil, 1) => "O ajuste ativado ainda não está aplicado.".to_owned(),
        (Language::PortugueseBrazil, count) if overview.applied == count => {
            format!("Todos os {count} ajustes ativados estão aplicados.")
        }
        (Language::PortugueseBrazil, count) if overview.applied == 1 => {
            format!("1 de {count} ajustes ativados está aplicado.")
        }
        (Language::PortugueseBrazil, count) => {
            format!("{} de {count} ajustes ativados estão aplicados.", overview.applied)
        }
        (Language::Spanish, 0) => "Aún no hay ningún ajuste activado.".to_owned(),
        (Language::Spanish, 1) if overview.applied == 1 => {
            "1 ajuste está activado y aplicado.".to_owned()
        }
        (Language::Spanish, 1) => "El ajuste que activaste aún no está aplicado.".to_owned(),
        (Language::Spanish, count) if overview.applied == count => {
            format!("Los {count} ajustes que activaste están aplicados.")
        }
        (Language::Spanish, count) if overview.applied == 1 => {
            format!("1 de los {count} ajustes que activaste está aplicado.")
        }
        (Language::Spanish, count) => {
            format!("{} de los {count} ajustes que activaste están aplicados.", overview.applied)
        }
        (Language::French, 0) => "Aucun réglage n'est encore activé.".to_owned(),
        (Language::French, 1) if overview.applied == 1 => {
            "1 réglage est activé et en place.".to_owned()
        }
        (Language::French, 1) => {
            "Le réglage que vous avez activé n'est pas encore en place.".to_owned()
        }
        (Language::French, count) if overview.applied == count => {
            format!("Les {count} réglages que vous avez activés sont en place.")
        }
        (Language::French, count) if overview.applied <= 1 => {
            format!("{} des {count} réglages que vous avez activés est en place.", overview.applied)
        }
        (Language::French, count) => {
            format!(
                "{} des {count} réglages que vous avez activés sont en place.",
                overview.applied
            )
        }
    };
    match attention {
        0 if loading => (
            language
                .pick(Text {
                    en: HEADLINE_LOADING,
                    pt_br: "Verificando seu PC",
                    es: "Comprobando tu PC",
                    fr: "Vérification de votre PC",
                })
                .to_owned(),
            tweaks,
            Tone::Neutral,
        ),
        0 if overview.enabled == 0 => (
            language
                .pick(Text {
                    en: "SysPilot is ready",
                    pt_br: "O SysPilot está pronto",
                    es: "SysPilot está listo",
                    fr: "SysPilot est prêt",
                })
                .to_owned(),
            language
                .pick(Text {
                    en: "Pick a category to see what you can change.",
                    pt_br: "Escolha uma categoria para ver o que você pode alterar.",
                    es: "Elige una categoría para ver lo que puedes cambiar.",
                    fr: "Choisissez une catégorie pour voir ce que vous pouvez modifier.",
                })
                .to_owned(),
            Tone::Neutral,
        ),
        0 => (
            language
                .pick(Text {
                    en: "Everything is in place",
                    pt_br: "Tudo está em ordem",
                    es: "Todo está en orden",
                    fr: "Tout est en place",
                })
                .to_owned(),
            tweaks,
            Tone::Good,
        ),
        1 => (
            language
                .pick(Text {
                    en: "1 thing needs your attention",
                    pt_br: "1 item requer sua atenção",
                    es: "1 elemento requiere tu atención",
                    fr: "1 élément demande votre attention",
                })
                .to_owned(),
            tweaks,
            Tone::Caution,
        ),
        count => (
            match language {
                Language::English => format!("{count} things need your attention"),
                Language::PortugueseBrazil => format!("{count} itens requerem sua atenção"),
                Language::Spanish => format!("{count} elementos requieren tu atención"),
                Language::French => format!("{count} éléments demandent votre attention"),
            },
            tweaks,
            Tone::Caution,
        ),
    }
}

/// How many tweaks are in place, under the Home page's first figure. One
/// tweak takes the singular, as each language counts.
fn in_place_text(applied: usize, language: Language) -> String {
    let one =
        syspilot_text::format::is_singular(language, u64::try_from(applied).unwrap_or(u64::MAX));
    match language {
        Language::English => format!("{applied} in place"),
        Language::PortugueseBrazil | Language::Spanish => {
            format!("{applied} {}", if one { "aplicado" } else { "aplicados" })
        }
        Language::French => format!("{applied} en place"),
    }
}

fn figure(column: i32, value: String, label: &str, detail: String) -> View {
    widgets::card()
        .grid_column(column)
        .content(StackPanel::new().spacing(GAP_TIGHT).children((
            widgets::caption(label),
            TextBlock::new().text(value).font_size(TEXT_FIGURE).font_weight(FontWeight::SEMI_BOLD),
            widgets::caption(detail),
        )))
        .into()
}

fn figures(overview: &Overview, language: Language) -> View {
    let checks = if overview.checks_total == 0 {
        (
            "—".to_owned(),
            language
                .pick(Text {
                    en: "Shown at the Advanced level",
                    pt_br: "Exibido no nível Avançado",
                    es: "Se muestra en el nivel Avanzado",
                    fr: "Affiché au niveau Avancé",
                })
                .to_owned(),
        )
    } else {
        (
            match language {
                Language::English => {
                    format!("{} of {}", overview.checks_passed, overview.checks_total)
                }
                Language::PortugueseBrazil => {
                    format!("{} de {}", overview.checks_passed, overview.checks_total)
                }
                Language::Spanish => {
                    format!("{} de {}", overview.checks_passed, overview.checks_total)
                }
                Language::French => {
                    format!("{} sur {}", overview.checks_passed, overview.checks_total)
                }
            },
            language
                .pick(Text {
                    en: "Security checks passed",
                    pt_br: "Verificações de segurança aprovadas",
                    es: "Comprobaciones de seguridad correctas",
                    fr: "Vérifications de sécurité réussies",
                })
                .to_owned(),
        )
    };
    let in_place = in_place_text(overview.applied, language);
    Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Star(1.0), GridLength::Star(1.0)])
        .column_spacing(GAP_MEDIUM)
        .children((
            figure(
                0,
                overview.enabled.to_string(),
                language.pick(Text {
                    en: "Tweaks on",
                    pt_br: "Ajustes ativos",
                    es: "Ajustes activados",
                    fr: "Réglages activés",
                }),
                in_place,
            ),
            figure(
                1,
                overview.restored.to_string(),
                language.pick(Text {
                    en: "Times restored",
                    pt_br: "Restaurações",
                    es: "Restauraciones",
                    fr: "Rétablissements",
                }),
                language
                    .pick(Text {
                        en: "Something changed a setting and SysPilot put it back",
                        pt_br: "Algo alterou uma configuração e o SysPilot a restaurou",
                        es: "Algo cambió una configuración y SysPilot la restauró",
                        fr: "Quelque chose a modifié un paramètre et SysPilot l'a rétabli",
                    })
                    .to_owned(),
            ),
            figure(
                2,
                checks.0,
                language.pick(Text {
                    en: "Checks",
                    pt_br: "Verificações",
                    es: "Comprobaciones",
                    fr: "Vérifications",
                }),
                checks.1,
            ),
        ))
        .into()
}

fn readings(app: &App) -> View {
    // The tiles share the row out as the cards above do, so the width of the
    // sparkline, which is drawn in pixels, comes from the layout worked out
    // here: the window's width, less what the page and the pane take.
    let layout = model::reading_tiles(app.content_width(), app.home.vitals.len(), GAP_MEDIUM);
    let tiles: Vec<KeyedView> = app.with_trends(|trends| {
        app.home
            .vitals
            .iter()
            .enumerate()
            .map(|(index, vital)| {
                let value = trends.latest(vital.sensor.id);
                let tone = model::reading_tone(&vital.sensor, value);
                let text = TextBlock::new()
                    .text(model::reading_text(value, vital.sensor.kind))
                    .font_size(TEXT_SUBTITLE)
                    .font_weight(FontWeight::SEMI_BOLD);
                let (first, points) = trends.numbered_chart_points(vital.sensor.id);
                let chart = widgets::sparkline(
                    (first, &points),
                    CHART_POINTS,
                    (layout.tile_width - 2.0 * CARD_PADDING, widgets::SPARKLINE_HEIGHT),
                    model::chart_scale(vital.sensor.kind),
                    app.palette.chart(),
                );
                let tile = widgets::card()
                    .grid_row((index / layout.columns) as i32)
                    .grid_column((index % layout.columns) as i32)
                    .automation_name(vital.label)
                    .content(StackPanel::new().spacing(GAP_TIGHT).children((
                        widgets::caption(vital.label),
                        widgets::toned(text, tone, app.palette),
                        chart,
                    )));
                KeyedView::new(vital.sensor.key.clone(), tile)
            })
            .collect()
    });
    tile_grid(layout, tiles)
}

/// `tiles` in rows of `layout.columns`, each tile placed by its own row and
/// column. The columns share the width out, and a row is as tall as its
/// tallest tile, so the tiles of a row are as tall as their text needs and
/// equal.
fn tile_grid(layout: TileLayout, tiles: Vec<KeyedView>) -> View {
    let rows = tiles.len().div_ceil(layout.columns);
    Grid::new()
        .columns(vec![GridLength::Star(1.0); layout.columns])
        .rows(vec![GridLength::Auto; rows])
        .column_spacing(GAP_MEDIUM)
        .row_spacing(GAP_MEDIUM)
        .keyed_children(tiles)
        .into()
}

fn attention(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let level = app.level();
    let rows = app.home.attention.iter().enumerate().map(|(index, item)| {
        let destination = match item.place {
            AttentionPlace::Category(category) => Page::for_category(category),
            AttentionPlace::Custom => Page::Custom,
            AttentionPlace::Tuning => Page::Tuning,
        };
        let action = destination.exists_at(level).then(|| {
            let open = match language {
                Language::English => format!("Open {}", destination.label(language)),
                Language::PortugueseBrazil => format!("Abrir {}", destination.label(language)),
                Language::Spanish => format!("Abrir {}", destination.label(language)),
                Language::French => format!("Ouvrir la page {}", destination.label(language)),
            };
            let press = match &item.entry {
                Some(id) => Press::GoToEntry(destination, id.clone()),
                None => Press::Go(destination),
            };
            Button::new()
                // Several items can have the same button, so its name says
                // which one it is of.
                .automation_name(format!(
                    "{open}{} {}",
                    syspilot_text::format::colon(language),
                    item.title
                ))
                .on_click(app.press(press, context))
                .content(open)
                .into()
        });
        let text = StackPanel::new().spacing(GAP_TIGHT).children((
            widgets::title_line(
                app.narrow(),
                vec![
                    KeyedView::new("title", widgets::strong(&item.title)),
                    KeyedView::new("badge", widgets::badge(&item.badge, app.palette)),
                ],
            ),
            widgets::dim(&item.note),
        ));
        let row = widgets::card().content(widgets::beside_spaced(GAP_MEDIUM, text, action));
        KeyedView::new(index.to_string(), row)
    });
    StackPanel::new().spacing(GAP_SMALL).keyed_children(rows).into()
}

/// The banner about the sensor driver, when it isn't ready.
fn driver(app: &App, context: &ViewContext<App>) -> Option<View> {
    let status = app.snapshot.status.as_ref()?;
    if matches!(status.driver, DriverState::Ready { .. }) {
        return None;
    }
    let (text, tone) = model::driver_text(&status.driver, app.language);
    Some(widgets::banner(
        tone,
        app.palette,
        text,
        Some(get_pawnio(app, &status.driver_url, context)),
    ))
}

/// The tile of one category, in the grid cell `(row, column)`: a button that
/// fills its cell, in both directions, with the name, the description and the
/// count in a card. It has no size of its own, so the text decides its height,
/// and no padding; the margin takes back the button's border, which can't be
/// seen, so that the card lines up with the cards above it.
fn category_tile(
    count: &CategoryCount,
    press: Callback<()>,
    (row, column): (i32, i32),
    language: Language,
) -> View {
    let CategoryCount { category, on, all } = *count;
    let on = if all == 0 {
        language
            .pick(Text {
                en: "Checks only",
                pt_br: "Apenas verificações",
                es: "Solo comprobaciones",
                fr: "Vérifications uniquement",
            })
            .to_owned()
    } else {
        match language {
            Language::English => format!("{on} of {all} on"),
            Language::PortugueseBrazil => format!("{on} de {all} ativados"),
            Language::Spanish => format!("{on} de {all} activados"),
            Language::French => format!("{on} sur {all} activés"),
        }
    };
    Button::new()
        .grid_row(row)
        .grid_column(column)
        .style(ButtonStyle::Subtle)
        .padding(0.0)
        .margin(-widgets::BUTTON_BORDER)
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .vertical_alignment(VerticalAlignment::Stretch)
        .horizontal_content_alignment(HorizontalAlignment::Stretch)
        .vertical_content_alignment(VerticalAlignment::Stretch)
        .automation_name(model::category_name(category, language))
        .on_click(press)
        .content(widgets::card().content(StackPanel::new().spacing(GAP_TIGHT).children((
            widgets::strong(model::category_name(category, language)),
            widgets::caption(model::category_blurb(category, language)),
            widgets::caption(on),
        ))))
        .into()
}

fn categories(app: &App, context: &ViewContext<App>) -> View {
    let layout = model::category_tiles(app.content_width(), app.home.categories.len(), GAP_MEDIUM);
    let tiles = app.home.categories.iter().enumerate().map(|(index, count)| {
        let page = Page::for_category(count.category);
        let cell = ((index / layout.columns) as i32, (index % layout.columns) as i32);
        KeyedView::new(
            page.tag(),
            category_tile(count, app.press(Press::Go(page), context), cell, app.language),
        )
    });
    tile_grid(layout, tiles.collect())
}

/// The home page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let overview = &app.home.overview;
    let attention_count = app.home.attention.len();
    let (title, detail, tone) =
        headline(overview, attention_count, app.hardware_loading(), language);
    let hero = widgets::card().content(
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(GAP_MEDIUM)
            .children((
                widgets::dot(tone, app.palette, widgets::DOT_LARGE),
                StackPanel::new().grid_column(1).spacing(GAP_TIGHT).children((
                    TextBlock::new()
                        .text(title)
                        .font_size(TEXT_SUBTITLE)
                        .font_weight(FontWeight::SEMI_BOLD),
                    widgets::dim(detail),
                )),
            )),
    );

    let mut content =
        vec![KeyedView::new("hero", hero), KeyedView::new("figures", figures(overview, language))];
    if let Some(driver) = driver(app, context) {
        content.push(KeyedView::new("driver", driver));
    }
    if attention_count > 0 {
        content.push(KeyedView::new(
            "attention-heading",
            widgets::heading(language.pick(Text {
                en: "Needs attention",
                pt_br: "Requer atenção",
                es: "Requiere atención",
                fr: "Demande votre attention",
            })),
        ));
        content.push(KeyedView::new("attention", attention(app, context)));
    }
    let right_now = language.pick(Text {
        en: "Right now",
        pt_br: "Agora",
        es: "Ahora mismo",
        fr: "En ce moment",
    });
    if app.hardware_loading() {
        // The row keeps its place while the list is on its way, so the
        // tweaks below don't move when the readings arrive.
        content.push(KeyedView::new("readings-loading-heading", widgets::heading(right_now)));
        content.push(KeyedView::new(
            "readings-loading",
            widgets::dim(model::sensors_loading(language)),
        ));
    } else if !app.snapshot.sensors.sensors.is_empty() {
        content.push(KeyedView::new(
            "readings-heading",
            widgets::heading_with_link(
                right_now,
                language.pick(Text {
                    en: "All sensors",
                    pt_br: "Todos os sensores",
                    es: "Todos los sensores",
                    fr: "Tous les capteurs",
                }),
                app.press(Press::Go(Page::Sensors), context),
            ),
        ));
        content.push(KeyedView::new("readings", readings(app)));
    }
    let heading = if app.level() == ViewLevel::Simple {
        language.pick(Text {
            en: "Make Windows yours",
            pt_br: "Deixe o Windows do seu jeito",
            es: "Haz Windows a tu manera",
            fr: "Un Windows à votre façon",
        })
    } else {
        language.pick(Text { en: "Tweaks", pt_br: "Ajustes", es: "Ajustes", fr: "Réglages" })
    };
    content.push(KeyedView::new("categories-heading", widgets::heading(heading)));
    content.push(KeyedView::new("categories", categories(app, context)));

    let computer = &app.snapshot.system.summary.computer;
    let subtitle = if computer.is_empty() {
        language
            .pick(Text {
                en: "This PC at a glance.",
                pt_br: "Resumo deste PC.",
                es: "Este PC de un vistazo.",
                fr: "Ce PC en un coup d'œil.",
            })
            .to_owned()
    } else {
        match language {
            Language::English => format!("{computer} at a glance."),
            Language::PortugueseBrazil => format!("Resumo de {computer}."),
            Language::Spanish => format!("{computer} de un vistazo."),
            Language::French => format!("{computer} en un coup d'œil."),
        }
    };
    widgets::page(Page::Home.label(language), &subtitle, content)
}

#[cfg(test)]
mod tests {
    use syspilot_proto::catalog::Category;

    use super::*;

    #[test]
    fn one_tweak_in_place_takes_the_singular() {
        assert_eq!(in_place_text(1, Language::PortugueseBrazil), "1 aplicado");
        assert_eq!(in_place_text(1, Language::Spanish), "1 aplicado");
        assert_eq!(in_place_text(3, Language::Spanish), "3 aplicados");
        assert_eq!(in_place_text(3, Language::English), "3 in place");
    }

    fn overview(enabled: usize, applied: usize) -> Overview {
        Overview { enabled, applied, ..Overview::default() }
    }

    /// Regression test: the one tweak turned on, not in place, read "0 of 1
    /// tweaks you turned on are in place." in every language.
    #[test]
    fn the_only_tweak_not_in_place_reads_as_a_sentence() {
        for language in Language::ALL {
            let (_, detail, _) = headline(&overview(1, 0), 0, false, language);
            assert!(
                !detail.contains("0 ") && !detail.contains(" 1 "),
                "({language:?} 0 of 1): expected no count | received: {detail:?}"
            );
        }
    }

    /// Regression test: one tweak in place out of several read "1 of 3
    /// tweaks you turned on are in place."
    #[test]
    fn one_of_several_tweaks_in_place_takes_the_singular() {
        let (_, detail, _) = headline(&overview(3, 1), 0, false, Language::English);
        assert!(
            detail.contains("1 of 3 tweaks you turned on is in place."),
            "(1 of 3 in place): expected the singular verb | received: {detail:?}"
        );
        let (_, detail, _) = headline(&overview(3, 2), 0, false, Language::English);
        assert!(
            detail.contains("2 of 3 tweaks you turned on are in place."),
            "(2 of 3 in place): expected the plural verb | received: {detail:?}"
        );
    }

    #[test]
    fn headline_counts_what_needs_attention() {
        assert_eq!(headline(&overview(0, 0), 0, false, Language::English).0, "SysPilot is ready");
        assert_eq!(headline(&overview(0, 0), 0, false, Language::English).2, Tone::Neutral);

        let calm = headline(&overview(9, 9), 0, false, Language::English);
        assert_eq!((calm.0.as_str(), calm.2), ("Everything is in place", Tone::Good));
        assert_eq!(calm.1, "All 9 tweaks you turned on are in place.");

        let one = headline(&overview(1, 1), 1, false, Language::English);
        assert_eq!((one.0.as_str(), one.2), ("1 thing needs your attention", Tone::Caution));
        assert_eq!(one.1, "1 tweak is on and in place.");

        let several = headline(&overview(11, 9), 3, false, Language::English);
        assert_eq!(several.0, "3 things need your attention");
        assert_eq!(several.1, "9 of 11 tweaks you turned on are in place.");
    }

    #[test]
    fn a_failed_check_alone_still_asks_for_attention() {
        let lone = headline(&overview(0, 0), 1, false, Language::English);
        assert_eq!(lone.0, "1 thing needs your attention");
        assert_eq!(lone.1, "No tweaks are turned on yet.");
    }

    #[test]
    fn the_headline_makes_no_verdict_while_the_hardware_answers_are_loading() {
        // Tuning and power problems come with the hardware answers, so zero
        // items to attend to says nothing yet.
        for (enabled, applied) in [(3, 3), (0, 0)] {
            let (title, _, tone) =
                headline(&overview(enabled, applied), 0, true, Language::English);
            assert_eq!(
                (title.as_str(), tone),
                (HEADLINE_LOADING, Tone::Neutral),
                "(headline, {enabled} tweaks on, loading): expected a neutral Checking your PC | received: {title:?} in {tone:?}"
            );
        }
        let (_, detail, _) = headline(&overview(3, 3), 0, true, Language::English);
        assert_eq!(
            detail, "All 3 tweaks you turned on are in place.",
            "(headline detail, loading): expected the tweak count kept"
        );
    }

    #[test]
    fn a_problem_already_known_is_still_reported_while_loading() {
        let (title, _, tone) = headline(&overview(3, 2), 1, true, Language::English);
        assert_eq!(
            (title.as_str(), tone),
            ("1 thing needs your attention", Tone::Caution),
            "(headline, one known problem, loading): expected it reported | received: {title:?}"
        );
    }

    /// A category tile with the parts spelled out. It has no width or height:
    /// a fixed height of 100 px cut the count off under a description of two
    /// lines, and its text is what sizes it now. It has no padding either:
    /// the style's own, and its border, put the card 13 px inside the cards
    /// above it.
    fn tile_of(
        category: Category,
        count_line: &str,
        press: &Callback<()>,
        (row, column): (i32, i32),
    ) -> View {
        Button::new()
            .grid_row(row)
            .grid_column(column)
            .style(ButtonStyle::Subtle)
            .padding(0.0)
            .margin(-1.0)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .horizontal_content_alignment(HorizontalAlignment::Stretch)
            .vertical_content_alignment(VerticalAlignment::Stretch)
            .automation_name(model::category_name(category, Language::English))
            .on_click(press.clone())
            .content(widgets::card().content(StackPanel::new().spacing(GAP_TIGHT).children((
                widgets::strong(model::category_name(category, Language::English)),
                widgets::caption(model::category_blurb(category, Language::English)),
                widgets::caption(count_line),
            ))))
            .into()
    }

    #[test]
    fn a_category_tile_has_no_size_of_its_own_so_its_text_sizes_it() {
        let press = Callback::new(|()| {});
        for (category, on, all, count_line) in [
            (Category::Privacy, 3, 11, "3 of 11 on"),
            (Category::Reliability, 0, 5, "0 of 5 on"),
            (Category::Security, 0, 0, "Checks only"),
        ] {
            let count = CategoryCount { category, on, all };
            let received = category_tile(&count, press.clone(), (2, 1), Language::English);
            assert_eq!(
                received,
                tile_of(category, count_line, &press, (2, 1)),
                "({category:?} tile): expected the name, the description and {count_line:?} in a button with no width or height, in row 2 and column 1"
            );
        }
    }

    #[test]
    fn tiles_go_in_rows_that_are_as_tall_as_their_tallest_tile() {
        let tiles = || -> Vec<KeyedView> {
            (0..5)
                .map(|index| {
                    KeyedView::new(
                        index.to_string(),
                        TextBlock::new().text("tile").grid_row(index / 2).grid_column(index % 2),
                    )
                })
                .collect()
        };
        let received = tile_grid(TileLayout { columns: 2, tile_width: 388.0 }, tiles());
        // Five tiles in two columns: three rows, each `Auto`, with the
        // columns sharing the width and a gap of 12 px both ways.
        let expected: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Star(1.0)])
            .rows([GridLength::Auto, GridLength::Auto, GridLength::Auto])
            .column_spacing(12.0)
            .row_spacing(12.0)
            .keyed_children(tiles())
            .into();
        assert_eq!(
            received, expected,
            "(five tiles, two columns): expected three rows of the tallest tile's height and two equal columns"
        );
    }
}
