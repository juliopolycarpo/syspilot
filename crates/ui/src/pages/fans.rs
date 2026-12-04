//! Fans: what each fan is doing, the curve that drives it and whether
//! SysPilot follows that curve.
//!
//! Read-only: the page sends no request. Curves come from the profile file.

use syspilot_proto::message::{FanChannelStatus, ServiceStatus};
use syspilot_proto::sensor::SensorKind;
use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{App, Page, Press};
use crate::model::{self, Tone, Trends};
use crate::pages::tweaks;
use crate::widgets::{self, GAP_MEDIUM, GAP_SMALL, GAP_TIGHT, TEXT_SUBTITLE};

/// Where the fan documentation lives: the page that says how a curve is
/// written in the profile and when it is followed.
const DOCS_LINK: &str = "https://github.com/juliopolycarpo/syspilot/blob/main/docs/fan-curves.md";

/// Width and height of a curve chart.
const CHART: (f64, f64) = (280.0, 112.0);
/// Width of the column with the duty labels left of a chart.
const DUTY_LABELS: f64 = 44.0;
/// Height of a caption, to centre an axis label on its line.
const AXIS_LABEL_HEIGHT: f64 = 16.0;

/// The least width of a figure, so the readings of a row line up.
const FIGURE_MIN_WIDTH: f64 = 96.0;

/// A caption over a figure, for one live reading.
fn figure(label: &str, value: String) -> View {
    StackPanel::new()
        .spacing(GAP_TIGHT)
        .min_width(FIGURE_MIN_WIDTH)
        .children((
            widgets::caption(label),
            TextBlock::new()
                .text(value)
                .font_size(TEXT_SUBTITLE)
                .font_weight(FontWeight::SEMI_BOLD),
        ))
        .into()
}

/// The chart of a curve with its axes, or a line of text when the profile
/// has no curve for the channel.
fn curve(app: &App, channel: &FanChannelStatus, temperature: Option<f64>) -> View {
    if channel.curve.is_empty() {
        return widgets::dim(app.language.pick(Text {
            en: "No curve is set for this fan.",
            pt_br: "Nenhuma curva está definida para esta ventoinha.",
            es: "No hay ninguna curva definida para este ventilador.",
            fr: "Aucune courbe n'est définie pour ce ventilateur.",
        }))
        .width(CHART.0 + DUTY_LABELS)
        .vertical_alignment(VerticalAlignment::Center)
        .into();
    }
    let shape = model::curve_shape(channel, temperature, CHART);
    let (low, high) = shape.domain;
    let plot = Border::new()
        .border_thickness(widgets::CARD_BORDER)
        .border_brush(ThemeBrush::CardStroke)
        .automation_name(model::curve_description(&channel.curve, app.language))
        .grid_column(1)
        .content(widgets::curve_chart(&shape, CHART, app.palette.chart(), channel.active));
    // Each duty label is centred on its grid line, which the model placed.
    let duty_label = |text: &str, line: f64| -> View {
        Border::new()
            .width(DUTY_LABELS - GAP_SMALL)
            .canvas_top(line - AXIS_LABEL_HEIGHT / 2.0)
            .content(widgets::caption(text).horizontal_alignment(HorizontalAlignment::Right))
            .into()
    };
    let duty_labels = Canvas::new().width(DUTY_LABELS - GAP_SMALL).height(CHART.1).children([
        duty_label("100 %", shape.grid[2]),
        duty_label("50 %", shape.grid[1]),
        duty_label("0 %", shape.grid[0]),
    ]);
    let temperature_labels = Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Star(1.0), GridLength::Star(1.0)])
        .grid_row(1)
        .grid_column(1)
        .children((
            widgets::caption(format!("{low:.0} °C")),
            widgets::caption(format!("{:.0} °C", (low + high) / 2.0))
                .horizontal_alignment(HorizontalAlignment::Center)
                .grid_column(1),
            widgets::caption(format!("{high:.0} °C"))
                .horizontal_alignment(HorizontalAlignment::Right)
                .grid_column(2),
        ));
    let now = temperature
        .map(|value| {
            let reading = model::reading_text(Some(value), SensorKind::Temperature);
            match app.language {
                Language::English => format!("Vertical line: now {reading}"),
                Language::PortugueseBrazil => format!("Linha vertical: agora {reading}"),
                Language::Spanish => format!("Línea vertical: ahora {reading}"),
                Language::French => format!("Ligne verticale\u{a0}: maintenant {reading}"),
            }
        })
        .unwrap_or_default();
    StackPanel::new()
        .spacing(GAP_TIGHT)
        .children((
            Grid::new()
                .columns([GridLength::Pixel(DUTY_LABELS - GAP_SMALL), GridLength::Auto])
                .column_spacing(GAP_SMALL)
                .rows([GridLength::Auto, GridLength::Auto])
                .children((duty_labels, plot, temperature_labels)),
            widgets::caption(now).margin(Thickness::new(DUTY_LABELS, 0.0, 0.0, 0.0)),
        ))
        .into()
}

/// One fan channel as a card: name and state, live numbers, then its curve.
fn channel_card(app: &App, channel: &FanChannelStatus, trends: &Trends) -> View {
    let readings = model::fan_readings(channel, &app.snapshot.sensors, trends);
    let state = model::fan_state(channel, app.language);
    let dash = || "—".to_owned();
    let target = channel.target_duty_pct.map_or_else(dash, |duty| format!("{duty} %"));
    let inputs = match (&channel.tach_sensor, app.language) {
        (Some(tach), Language::English) => format!("{} · fan input {tach}", channel.channel),
        (Some(tach), Language::PortugueseBrazil) => {
            format!("{} · entrada de ventoinha {tach}", channel.channel)
        }
        (None, Language::English) => format!("{} · fan input not named", channel.channel),
        (None, Language::PortugueseBrazil) => {
            format!("{} · entrada de ventoinha sem nome", channel.channel)
        }
        (Some(tach), Language::Spanish) => {
            format!("{} · entrada de ventilador {tach}", channel.channel)
        }
        (Some(tach), Language::French) => {
            format!("{} · entrée de ventilateur {tach}", channel.channel)
        }
        (None, Language::Spanish) => {
            format!("{} · entrada de ventilador sin nombre", channel.channel)
        }
        (None, Language::French) => format!("{} · entrée de ventilateur sans nom", channel.channel),
    };

    let mut text: Vec<KeyedView> = vec![
        KeyedView::new(
            "title",
            widgets::title_line(
                app.narrow(),
                vec![
                    KeyedView::new("label", widgets::strong(&channel.label)),
                    KeyedView::new("badge", widgets::badge(&state.badge, app.palette)),
                ],
            ),
        ),
        KeyedView::new("keys", widgets::caption(inputs)),
        KeyedView::new(
            "figures",
            StackPanel::new().orientation(Orientation::Horizontal).spacing(GAP_MEDIUM).children((
                figure(
                    app.language.pick(Text {
                        en: "Speed",
                        pt_br: "Velocidade",
                        es: "Velocidad",
                        fr: "Vitesse",
                    }),
                    model::reading_text(readings.speed, SensorKind::Fan),
                ),
                figure(
                    app.language.pick(Text {
                        en: "Duty",
                        pt_br: "Ciclo",
                        es: "Ciclo",
                        fr: "Cycle",
                    }),
                    model::reading_text(readings.duty, SensorKind::Duty),
                ),
                figure(
                    app.language.pick(Text {
                        en: "Target",
                        pt_br: "Alvo",
                        es: "Objetivo",
                        fr: "Cible",
                    }),
                    target,
                ),
            )),
        ),
        KeyedView::new("state", widgets::body(state.text)),
    ];
    if let Some(problem) = model::fan_problem_text(channel, app.language) {
        text.push(KeyedView::new(
            "problem",
            widgets::toned(widgets::body(problem), Tone::Bad, app.palette),
        ));
    }
    if let Some(limits) = model::fan_limits_text(channel, app.language) {
        text.push(KeyedView::new("limits", widgets::caption(limits)));
    }

    // The chart is as wide as most of a narrow window, so there it goes under
    // the text.
    widgets::card()
        .content(Border::new().automation_name(channel.label.clone()).content(
            widgets::beside_or_below(
                app.narrow(),
                StackPanel::new().spacing(GAP_SMALL).keyed_children(text),
                curve(app, channel, readings.temperature),
            ),
        ))
        .into()
}

/// The explanation of why nothing is controlled, with the way out where
/// there is one.
fn gate(app: &App, status: &ServiceStatus, context: &ViewContext<App>) -> Option<View> {
    let gate = model::fan_gate(status, app.language)?;
    let action: Option<View> = gate.needs_driver.then(|| {
        Button::new()
            .on_click(app.press(Press::OpenLink(status.driver_url.clone()), context))
            .content(app.language.pick(Text {
                en: "Get PawnIO",
                pt_br: "Obter o PawnIO",
                es: "Obtener PawnIO",
                fr: "Obtenir PawnIO",
            }))
            .tooltip(status.driver_url.clone())
    });
    Some(widgets::banner(gate.tone, app.palette, gate.text, action))
}

/// The switch for following curves, always shown so that the state is
/// legible, and never usable: the app sends no fan request.
fn follow_curves(app: &App, status: &ServiceStatus, context: &ViewContext<App>) -> View {
    let following = status.fans.channels.iter().any(|channel| channel.active);
    let follow_label = app.language.pick(Text {
        en: "Follow curves",
        pt_br: "Seguir curvas",
        es: "Seguir las curvas",
        fr: "Suivre les courbes",
    });
    let text = StackPanel::new().spacing(GAP_TIGHT).children((
        widgets::strong(follow_label),
        widgets::caption(app.language.pick(Text {
            en: "Curves are set in the profile file; see the documentation.",
            pt_br: "As curvas são definidas no arquivo de perfil; veja a documentação.",
            es: "Las curvas se definen en el archivo de perfil; consulta la documentación.",
            fr: "Les courbes se définissent dans le fichier de profil\u{a0}; consultez la documentation.",
        })),
        widgets::caption(app.language.pick(Text {
            en: "This switch shows what SysPilot does. It can't be changed from the app yet.",
            pt_br: "Esta opção mostra o que o SysPilot faz. Ainda não pode ser alterada pelo aplicativo.",
            es: "Este interruptor muestra lo que hace SysPilot. Aún no se puede cambiar desde la aplicación.",
            fr: "Ce bouton bascule montre ce que fait SysPilot. Il ne peut pas encore être modifié depuis l'application.",
        })),
        widgets::link(
            app.language.pick(Text {
                en: "Read the documentation",
                pt_br: "Ler a documentação",
                es: "Leer la documentación",
                fr: "Lire la documentation",
            }),
            DOCS_LINK,
            app.press(Press::OpenLink(DOCS_LINK.to_owned()), context),
        ),
    ));
    // Disabled on purpose, with no handler; the position shows what the
    // service does.
    let shown = tweaks::switch_control(follow_label, following, false, app.language);
    widgets::card().content(widgets::beside_spaced(GAP_MEDIUM, text, Some(shown.into()))).into()
}

/// The fans page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let title = app.language.pick(Text {
        en: "Fans",
        pt_br: "Ventoinhas",
        es: "Ventiladores",
        fr: "Ventilateurs",
    });
    let Some(status) = &app.snapshot.status else {
        return widgets::page(
            title,
            &model::fan_page_subtitle("", app.language),
            [KeyedView::new(
                "empty",
                widgets::dim(app.language.pick(Text {
                    en: "The service reports nothing about fans.",
                    pt_br: "O serviço não relata nada sobre ventoinhas.",
                    es: "El servicio no informa de nada sobre los ventiladores.",
                    fr: "Le service ne signale rien sur les ventilateurs.",
                })),
            )],
        );
    };
    let subtitle = model::fan_page_subtitle(&status.fans.board, app.language);
    let mut content = Vec::new();
    if let Some(gate) = gate(app, status, context) {
        content.push(KeyedView::new("gate", gate));
    }
    content.push(KeyedView::new("follow", follow_curves(app, status, context)));
    if status.fans.channels.is_empty() {
        content.push(KeyedView::new(
            "no-channels",
            StackPanel::new().spacing(GAP_SMALL).children((
                widgets::dim(model::fan_channels_missing_text(&status.fans, app.language)),
                Button::new().on_click(app.press(Press::Go(Page::Sensors), context)).content(
                    app.language.pick(Text {
                        en: "Open Sensors",
                        pt_br: "Abrir Sensores",
                        es: "Abrir Sensores",
                        fr: "Ouvrir la page Capteurs",
                    }),
                ),
            )),
        ));
    }
    app.with_trends(|trends| {
        let cards = status.fans.channels.iter().map(|channel| {
            KeyedView::new(channel.channel.clone(), channel_card(app, channel, trends))
        });
        content.extend(cards);
    });
    widgets::page(title, &subtitle, content)
}

#[cfg(test)]
mod tests {
    use syspilot_proto::message::FanPhase;

    use super::*;
    use crate::backend::Backend;
    use crate::demo::{DemoBackend, Scenario};
    use crate::model::Snapshot;

    /// The app on the demo board whose fans can be controlled, and its
    /// channels: two that follow their curve and one in fail-safe.
    fn fan_app() -> (App, Vec<FanChannelStatus>) {
        let snapshot: Snapshot = DemoBackend::new(Scenario::FanControl)
            .load()
            .unwrap_or_else(|failure| panic!("(demo load): expected a snapshot | {failure:?}"));
        let channels = snapshot.status.as_ref().map(|status| status.fans.channels.clone());
        let channels = channels.unwrap_or_else(|| panic!("(demo status): expected fan channels"));
        (App::showing(snapshot), channels)
    }

    #[test]
    fn a_figure_is_a_caption_over_a_large_semi_bold_value_that_keeps_the_rows_aligned() {
        let expected: View = StackPanel::new()
            .spacing(GAP_TIGHT)
            .min_width(96.0)
            .children((
                widgets::caption("Speed"),
                TextBlock::new()
                    .text("1,240 RPM")
                    .font_size(TEXT_SUBTITLE)
                    .font_weight(FontWeight::SEMI_BOLD),
            ))
            .into();
        let received = figure("Speed", "1,240 RPM".to_owned());
        assert_eq!(
            received, expected,
            "(figure): expected a caption over a 20 px semi-bold value, 96 px wide at least | received: {received:?}"
        );
    }

    #[test]
    fn a_channel_with_no_curve_says_so_in_a_line_as_wide_as_a_chart() {
        let (app, channels) = fan_app();
        let channel = FanChannelStatus { curve: Vec::new(), ..channels[0].clone() };
        let expected: View = widgets::dim("No curve is set for this fan.")
            .width(CHART.0 + DUTY_LABELS)
            .vertical_alignment(VerticalAlignment::Center)
            .into();
        let received = curve(&app, &channel, Some(50.0));
        assert_eq!(
            received, expected,
            "(channel with no curve): expected one line of text | received: {received:?}"
        );
    }

    #[test]
    fn a_curve_is_a_chart_named_by_its_points_with_duty_and_temperature_labels() {
        let (app, channels) = fan_app();
        let channel = &channels[0];
        let shape = model::curve_shape(channel, Some(52.0), CHART);
        let (low, high) = shape.domain;
        let duty_label = |text: &str, line: f64| -> View {
            Border::new()
                .width(DUTY_LABELS - GAP_SMALL)
                .canvas_top(line - AXIS_LABEL_HEIGHT / 2.0)
                .content(widgets::caption(text).horizontal_alignment(HorizontalAlignment::Right))
                .into()
        };
        let expected: View = StackPanel::new()
            .spacing(GAP_TIGHT)
            .children((
                Grid::new()
                    .columns([GridLength::Pixel(DUTY_LABELS - GAP_SMALL), GridLength::Auto])
                    .column_spacing(GAP_SMALL)
                    .rows([GridLength::Auto, GridLength::Auto])
                    .children((
                        Canvas::new().width(DUTY_LABELS - GAP_SMALL).height(CHART.1).children([
                            duty_label("100 %", shape.grid[2]),
                            duty_label("50 %", shape.grid[1]),
                            duty_label("0 %", shape.grid[0]),
                        ]),
                        Border::new()
                            .border_thickness(widgets::CARD_BORDER)
                            .border_brush(ThemeBrush::CardStroke)
                            .automation_name(model::curve_description(&channel.curve, app.language))
                            .grid_column(1)
                            .content(widgets::curve_chart(
                                &shape,
                                CHART,
                                app.palette.chart(),
                                channel.active,
                            )),
                        Grid::new()
                            .columns([
                                GridLength::Star(1.0),
                                GridLength::Star(1.0),
                                GridLength::Star(1.0),
                            ])
                            .grid_row(1)
                            .grid_column(1)
                            .children((
                                widgets::caption(format!("{low:.0} °C")),
                                widgets::caption(format!("{:.0} °C", (low + high) / 2.0))
                                    .horizontal_alignment(HorizontalAlignment::Center)
                                    .grid_column(1),
                                widgets::caption(format!("{high:.0} °C"))
                                    .horizontal_alignment(HorizontalAlignment::Right)
                                    .grid_column(2),
                            )),
                    )),
                widgets::caption(format!(
                    "Vertical line: now {}",
                    model::reading_text(Some(52.0), SensorKind::Temperature)
                ))
                .margin(Thickness::new(DUTY_LABELS, 0.0, 0.0, 0.0)),
            ))
            .into();
        let received = curve(&app, channel, Some(52.0));
        assert_eq!(
            received, expected,
            "(curve of {}): expected duty labels, the chart, temperature labels and the now line | received: {received:?}",
            channel.channel
        );
    }

    #[test]
    fn a_curve_with_no_temperature_reading_has_an_empty_now_line() {
        let (app, channels) = fan_app();
        let with = curve(&app, &channels[0], Some(52.0));
        let without = curve(&app, &channels[0], None);
        assert_ne!(
            with, without,
            "(curve with and without a reading): expected the now line to differ"
        );
    }

    #[test]
    fn a_channel_in_fail_safe_shows_its_problem_in_the_bad_tone_under_its_state() {
        let (app, channels) = fan_app();
        let held = channels
            .iter()
            .find(|channel| channel.phase == FanPhase::FailSafe)
            .unwrap_or_else(|| panic!("(demo channels): expected one in fail-safe"));
        let trends = Trends::default();
        let readings = model::fan_readings(held, &app.snapshot.sensors, &trends);
        let state = model::fan_state(held, app.language);
        let problem = model::fan_problem_text(held, app.language)
            .unwrap_or_else(|| panic!("(fail-safe channel): expected a problem text"));
        let mut text = vec![
            KeyedView::new(
                "title",
                widgets::title_line(
                    false,
                    vec![
                        KeyedView::new("label", widgets::strong(&held.label)),
                        KeyedView::new("badge", widgets::badge(&state.badge, app.palette)),
                    ],
                ),
            ),
            KeyedView::new(
                "keys",
                widgets::caption(match &held.tach_sensor {
                    Some(tach) => format!("{} · fan input {tach}", held.channel),
                    None => format!("{} · fan input not named", held.channel),
                }),
            ),
            KeyedView::new(
                "figures",
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(GAP_MEDIUM)
                    .children((
                        figure("Speed", model::reading_text(readings.speed, SensorKind::Fan)),
                        figure("Duty", model::reading_text(readings.duty, SensorKind::Duty)),
                        figure("Target", format!("{} %", held.target_duty_pct.unwrap_or(0))),
                    )),
            ),
            KeyedView::new("state", widgets::body(state.text)),
            KeyedView::new(
                "problem",
                widgets::toned(widgets::body(problem), Tone::Bad, app.palette),
            ),
        ];
        if let Some(limits) = model::fan_limits_text(held, app.language) {
            text.push(KeyedView::new("limits", widgets::caption(limits)));
        }
        let expected: View = widgets::card()
            .content(Border::new().automation_name(held.label.clone()).content(
                widgets::beside_or_below(
                    false,
                    StackPanel::new().spacing(GAP_SMALL).keyed_children(text),
                    curve(&app, held, readings.temperature),
                ),
            ))
            .into();
        let received = channel_card(&app, held, &trends);
        assert_eq!(
            received, expected,
            "(card of {}): expected the state, then the problem in the Bad tone, beside the curve | received: {received:?}",
            held.channel
        );
        let healthy = channel_card(&app, &channels[0], &trends);
        assert_ne!(
            healthy, received,
            "(card of a healthy channel): expected no problem line, so a different card"
        );
    }
}
