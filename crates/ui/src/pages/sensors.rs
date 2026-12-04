//! Live readings, grouped by the hardware they come from.

use syspilot_proto::message::{DriverState, ServiceStatus};
use syspilot_proto::sensor::{DeviceInfo, SensorInfo};
use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{App, Flip, Press};
use crate::model::{self, CHART_POINTS, Trends, ViewLevel};
use crate::widgets::{self, GAP_MEDIUM, GAP_SMALL, GAP_TIGHT};

/// Glyph of the button that hides a reading: an eye struck through.
const HIDE_GLYPH: &str = "\u{ED1A}";

/// The small button at the end of an Advanced row that hides the reading.
fn hide_button(app: &App, sensor: &SensorInfo, context: &ViewContext<App>) -> View {
    let name = match app.language {
        Language::English => format!("Hide {}", sensor.label),
        Language::PortugueseBrazil => format!("Ocultar {}", sensor.label),
        Language::Spanish => format!("Ocultar {}", sensor.label),
        Language::French => format!("Masquer {}", sensor.label),
    };
    Button::new()
        .style(ButtonStyle::Subtle)
        // Secondary to the reading, like a caption; hover still shows it.
        .opacity(widgets::DIM)
        .automation_name(name.clone())
        .on_click(app.press(Press::HideSensor(sensor.key.clone(), true), context))
        .content(FontIcon::new().glyph(HIDE_GLYPH))
        .tooltip(name)
}

fn reading(
    app: &App,
    sensor: &SensorInfo,
    trends: &Trends,
    context: &ViewContext<App>,
) -> KeyedView {
    let advanced = app.level() == ViewLevel::Advanced;
    let value = trends.latest(sensor.id);
    let (first, points) = trends.numbered_chart_points(sensor.id);
    let name: View = if advanced {
        StackPanel::new()
            .children((widgets::body(&sensor.label), widgets::caption(&sensor.key)))
            .into()
    } else {
        widgets::body(&sensor.label).vertical_alignment(VerticalAlignment::Center).into()
    };
    let range = match trends.range(sensor.id) {
        Some((low, high)) if advanced => format!(
            "{} {} {}",
            model::reading_text(Some(low), sensor.kind),
            app.language.pick(Text { en: "to", pt_br: "a", es: "a", fr: "à" }),
            model::reading_text(Some(high), sensor.kind)
        ),
        _ => String::new(),
    };
    let parts = RowParts {
        name,
        chart: widgets::sparkline(
            (first, &points),
            CHART_POINTS,
            model::SENSOR_CHART,
            model::chart_scale(sensor.kind),
            app.palette.chart(),
        ),
        value: widgets::toned(
            widgets::strong(model::reading_text(value, sensor.kind)),
            model::reading_tone(sensor, value),
            app.palette,
        ),
        range: widgets::caption(range),
        hide: advanced.then(|| hide_button(app, sensor, context)),
    };
    let stacked = model::sensor_row_stacks(app.content_width(), advanced);
    KeyedView::new(sensor.key.clone(), sensor_row(stacked, advanced, &sensor.label, parts))
}

/// What a row of readings is made of.
struct RowParts {
    /// The label, and at the Advanced level the key under it.
    name: View,
    chart: View,
    value: TextBlock,
    /// Empty at the Simple level.
    range: TextBlock,
    /// Absent at the Simple level.
    hide: Option<View>,
}

/// The columns of a row's grid. In one line: name, chart, reading, range and
/// button. Stacked: name over chart, reading over range, and the button.
fn row_columns(stacked: bool, advanced: bool) -> Vec<GridLength> {
    if stacked {
        vec![
            GridLength::Star(1.0),
            GridLength::Pixel(model::SENSOR_STACKED_COLUMN),
            GridLength::Auto,
        ]
    } else {
        vec![
            GridLength::Star(1.0),
            GridLength::Pixel(model::SENSOR_CHART.0),
            GridLength::Pixel(model::SENSOR_VALUE_COLUMN),
            GridLength::Pixel(if advanced { model::SENSOR_RANGE_COLUMN } else { 0.0 }),
            GridLength::Auto,
        ]
    }
}

/// A reading's row: its parts in one line or, when `stacked`, in two, with
/// the chart under the name and the range under the reading.
///
/// One grid with the same five children either way, only placed differently.
/// Rows are drawn again for every reading (decisions 39 and 43), and a row of
/// another shape would be built again, chart included, each time the window
/// crosses the width.
fn sensor_row(stacked: bool, advanced: bool, label: &str, parts: RowParts) -> View {
    let RowParts { name, chart, value, range, hide } = parts;
    let value = value
        .horizontal_alignment(HorizontalAlignment::Right)
        .vertical_alignment(VerticalAlignment::Center);
    let range = range
        .horizontal_alignment(HorizontalAlignment::Right)
        .vertical_alignment(VerticalAlignment::Center);
    let grid = Grid::new()
        .columns(row_columns(stacked, advanced))
        .column_spacing(GAP_MEDIUM)
        .automation_name(label);
    if stacked {
        // The button stands beside both lines.
        return grid
            .rows([GridLength::Auto, GridLength::Auto])
            .row_spacing(GAP_TIGHT)
            .children((
                name,
                widgets::column(0)
                    .grid_row(1)
                    .horizontal_alignment(HorizontalAlignment::Left)
                    .content(chart),
                value.grid_column(1),
                range.grid_row(1).grid_column(1),
                widgets::filled(widgets::column(2).grid_row_span(2), hide),
            ))
            .into();
    }
    grid.children((
        name,
        widgets::column(1).content(chart),
        value.grid_column(2),
        range.grid_column(3),
        widgets::filled(widgets::column(4), hide),
    ))
    .into()
}

/// The readings the user hid, each with a button to show it again. At the
/// Simple level only their number, since showing one is an Advanced action.
fn hidden_readings(app: &App, hidden: &[&SensorInfo], context: &ViewContext<App>) -> View {
    if app.level() == ViewLevel::Simple {
        let line = model::hidden_readings_note(hidden.len(), app.language);
        return widgets::caption(line).into();
    }
    let rows = hidden.iter().map(|sensor| {
        let device = app
            .snapshot
            .sensors
            .devices
            .get(sensor.device as usize)
            .map_or("", |device| device.name.as_str());
        let name = match app.language {
            Language::English => format!("Show {}", sensor.label),
            Language::PortugueseBrazil => format!("Mostrar {}", sensor.label),
            Language::Spanish => format!("Mostrar {}", sensor.label),
            Language::French => format!("Afficher {}", sensor.label),
        };
        let show = Button::new()
            .automation_name(name)
            .on_click(app.press(Press::HideSensor(sensor.key.clone(), false), context))
            .content(app.language.pick(Text {
                en: "Show",
                pt_br: "Mostrar",
                es: "Mostrar",
                fr: "Afficher",
            }));
        let row = widgets::beside_spaced(
            GAP_MEDIUM,
            StackPanel::new().children((
                widgets::body(&sensor.label),
                widgets::caption(format!("{device} · {}", sensor.key)),
            )),
            Some(show.into()),
        );
        KeyedView::new(sensor.key.clone(), row)
    });
    widgets::card().content(StackPanel::new().spacing(GAP_MEDIUM).keyed_children(rows)).into()
}

/// The "More readings" group of a device, without its change callback: a
/// header counting the `count` readings and `rows` as its content.
///
/// An `Expander` centers its content at the width the content asks for unless
/// told to stretch it, which has the rows fill the control as wide as the rows
/// of the card above them (decision 45).
fn folded_group(
    device: &str,
    count: usize,
    unfolded: bool,
    language: Language,
    rows: Vec<KeyedView>,
) -> Expander {
    let name = match language {
        Language::English => format!("More readings of {device}"),
        Language::PortugueseBrazil => format!("Mais leituras de {device}"),
        Language::Spanish => format!("Más lecturas de {device}"),
        Language::French => format!("Autres mesures de {device}"),
    };
    let header = match language {
        Language::English => format!("More readings ({count})"),
        Language::PortugueseBrazil => format!("Mais leituras ({count})"),
        Language::Spanish => format!("Más lecturas ({count})"),
        Language::French => format!("Autres mesures ({count})"),
    };
    Expander::new()
        .is_expanded(unfolded)
        .horizontal_alignment(HorizontalAlignment::Stretch)
        .horizontal_content_alignment(HorizontalAlignment::Stretch)
        .automation_name(name)
        .header(widgets::body(header))
        .content(StackPanel::new().spacing(GAP_MEDIUM).keyed_children(rows))
}

/// The one-per-thread and one-per-core readings of a device, folded away
/// until asked for. While folded they are not built at all, so a processor
/// with many threads costs nothing each second.
fn per_unit_readings(
    app: &App,
    device: &DeviceInfo,
    sensors: &[&SensorInfo],
    trends: &Trends,
    context: &ViewContext<App>,
) -> View {
    if app.level() == ViewLevel::Simple {
        let line = model::more_readings_note(sensors.len(), app.language);
        return widgets::caption(line).into();
    }
    let unfolded = app.unfolded.contains(&device.name);
    let rows: Vec<KeyedView> = if unfolded {
        sensors.iter().map(|sensor| reading(app, sensor, trends, context)).collect()
    } else {
        Vec::new()
    };
    folded_group(&device.name, sensors.len(), unfolded, app.language, rows)
        .on_is_expanded_changed(app.flip(Flip::Unfold(device.name.clone()), context))
        .into()
}

/// The driver's state and what depends on it. Unavailable features stay
/// listed, greyed out, so it is clear what installing the driver adds.
pub fn hardware_access(app: &App, status: &ServiceStatus, context: &ViewContext<App>) -> View {
    let (text, tone) = model::driver_text(&status.driver, app.language);
    let action: Option<View> = (!matches!(status.driver, DriverState::Ready { .. })).then(|| {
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
    let features = status.features.iter().map(|feature| {
        let row = Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(GAP_MEDIUM)
            .opacity(if feature.available { 1.0 } else { widgets::UNAVAILABLE })
            .children((
                widgets::dot(
                    if feature.available { model::Tone::Good } else { model::Tone::Neutral },
                    app.palette,
                    widgets::DOT_SMALL,
                ),
                StackPanel::new().grid_column(1).children((
                    widgets::body(&feature.title),
                    widgets::caption(if feature.available {
                        feature.detail.clone()
                    } else {
                        match app.language {
                            Language::English => format!("Not available. {}", feature.detail),
                            Language::PortugueseBrazil => {
                                format!("Indisponível. {}", feature.detail)
                            }
                            Language::Spanish => format!("No disponible. {}", feature.detail),
                            Language::French => format!("Non disponible. {}", feature.detail),
                        }
                    }),
                )),
            ));
        KeyedView::new(feature.key.clone(), row)
    });
    StackPanel::new()
        .spacing(GAP_SMALL)
        .children((
            widgets::banner(tone, app.palette, text, action),
            widgets::card().content(StackPanel::new().spacing(GAP_MEDIUM).keyed_children(features)),
        ))
        .into()
}

/// The sensors page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    app.with_trends(|trends| page(app, trends, context))
}

fn page(app: &App, trends: &Trends, context: &ViewContext<App>) -> View {
    let sensors = &app.snapshot.sensors;
    let mut content: Vec<KeyedView> = Vec::new();

    if sensors.sensors.is_empty() {
        content.push(KeyedView::new(
            "empty",
            widgets::dim(app.language.pick(Text {
                en: "The service reports no sensors on this PC.",
                pt_br: "O serviço não relata sensores neste PC.",
                es: "El servicio no informa de ningún sensor en este PC.",
                fr: "Le service ne signale aucun capteur sur ce PC.",
            })),
        ));
    }
    let hidden_keys = &app.preferences.hidden_sensors;
    let groups = model::sensors_by_device(sensors, hidden_keys);
    for (index, (device, model::DeviceSensors { main, per_unit })) in
        sensors.devices.iter().zip(&groups).enumerate()
    {
        if main.is_empty() && per_unit.is_empty() {
            continue;
        }
        let rows = main.iter().map(|sensor| reading(app, sensor, trends, context));
        let heading = if index == 0 {
            widgets::strong(&device.name)
        } else {
            widgets::strong(&device.name).margin(Thickness::new(0.0, GAP_SMALL, 0.0, 0.0))
        };
        let mut group = vec![
            KeyedView::new("name", heading),
            KeyedView::new(
                "main",
                widgets::card().content(StackPanel::new().spacing(GAP_MEDIUM).keyed_children(rows)),
            ),
        ];
        if !per_unit.is_empty() {
            group.push(KeyedView::new(
                "per-unit",
                per_unit_readings(app, device, per_unit, trends, context),
            ));
        }
        let group = StackPanel::new().spacing(GAP_TIGHT).keyed_children(group);
        content.push(KeyedView::new(format!("device-{index}"), group));
    }
    let hidden = model::hidden_sensors(sensors, hidden_keys);
    if !hidden.is_empty() {
        let heading = match app.language {
            Language::English => format!("Hidden readings ({})", hidden.len()),
            Language::PortugueseBrazil => format!("Leituras ocultas ({})", hidden.len()),
            Language::Spanish => format!("Lecturas ocultas ({})", hidden.len()),
            Language::French => format!("Mesures masquées ({})", hidden.len()),
        };
        content.push(KeyedView::new("hidden-heading", widgets::heading(heading)));
        content.push(KeyedView::new("hidden", hidden_readings(app, &hidden, context)));
    }
    if let Some(status) = &app.snapshot.status {
        content.push(KeyedView::new(
            "access-heading",
            widgets::heading(app.language.pick(Text {
                en: "Hardware access",
                pt_br: "Acesso ao hardware",
                es: "Acceso al hardware",
                fr: "Accès au matériel",
            })),
        ));
        content.push(KeyedView::new("access", hardware_access(app, status, context)));
    }
    widgets::page(
        app.language.pick(Text {
            en: "Sensors",
            pt_br: "Sensores",
            es: "Sensores",
            fr: "Capteurs",
        }),
        app.language.pick(Text {
            en: "What this PC's hardware reports, once a second, with the last minute as a line.",
            pt_br: "O que o hardware deste PC relata a cada segundo, com o último minuto em linha.",
            es: "Lo que informa el hardware de este PC, una vez por segundo, con el último minuto como una línea.",
            fr: "Ce que signale le matériel de ce PC, une fois par seconde, avec la dernière minute sous forme de courbe.",
        }),
        content,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parts of a row, as plain text, since a row is only placed here.
    fn parts() -> RowParts {
        RowParts {
            name: TextBlock::new().text("Package power").into(),
            chart: TextBlock::new().text("chart").into(),
            value: TextBlock::new().text("49.2 W"),
            range: TextBlock::new().text("44.2 W to 49.2 W"),
            hide: Some(TextBlock::new().text("hide").into()),
        }
    }

    /// A reading or a range as the row aligns it: against the right edge, at
    /// the middle of the line.
    fn aligned(text: TextBlock) -> TextBlock {
        text.horizontal_alignment(HorizontalAlignment::Right)
            .vertical_alignment(VerticalAlignment::Center)
    }

    #[test]
    fn a_row_in_one_line_has_the_layout_it_had_before_the_stacked_one_existed() {
        for (advanced, range_column) in [(true, 150.0), (false, 0.0)] {
            let received = sensor_row(false, advanced, "Package power", parts());
            let RowParts { name, chart, value, range, hide } = parts();
            // The numbers are spelled out: changing one changes the layout at
            // every width that is not stacked.
            let expected = Grid::new()
                .columns([
                    GridLength::Star(1.0),
                    GridLength::Pixel(180.0),
                    GridLength::Pixel(96.0),
                    GridLength::Pixel(range_column),
                    GridLength::Auto,
                ])
                .column_spacing(GAP_MEDIUM)
                .automation_name("Package power")
                .children((
                    name,
                    widgets::column(1).content(chart),
                    aligned(value).grid_column(2),
                    aligned(range).grid_column(3),
                    widgets::filled(widgets::column(4), hide),
                ))
                .into();
            assert_eq!(
                received, expected,
                "(one line, advanced {advanced}): expected name, chart, reading, range and button in five columns"
            );
        }
    }

    /// The control centers what it holds at the width it asks for unless its
    /// content alignment is `Stretch`; a panel with a width of its own is not
    /// needed for the rows to fill it.
    #[test]
    fn a_folded_group_stretches_its_rows_across_the_control_and_gives_the_panel_no_width() {
        let row = || vec![KeyedView::new("cpu0.core1.load", TextBlock::new().text("Core 1"))];
        let received: View =
            folded_group("Intel Core i7", 12, true, Language::English, row()).into();
        let expected: View = Expander::new()
            .is_expanded(true)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .horizontal_content_alignment(HorizontalAlignment::Stretch)
            .automation_name("More readings of Intel Core i7")
            .header(widgets::body("More readings (12)"))
            .content(StackPanel::new().spacing(GAP_MEDIUM).keyed_children(row()))
            .into();
        assert_eq!(
            received, expected,
            "(folded group): expected the content stretched in a panel with no width | received: {received:?}"
        );
    }

    /// The name and the reading above the chart and the range, and the button
    /// across both lines, in the same grid and with the same five children.
    #[test]
    fn a_stacked_row_puts_the_chart_under_the_name_and_the_range_under_the_reading() {
        for advanced in [true, false] {
            let received = sensor_row(true, advanced, "Package power", parts());
            let RowParts { name, chart, value, range, hide } = parts();
            let expected = Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Pixel(130.0), GridLength::Auto])
                .rows([GridLength::Auto, GridLength::Auto])
                .column_spacing(GAP_MEDIUM)
                .row_spacing(GAP_TIGHT)
                .automation_name("Package power")
                .children((
                    name,
                    widgets::column(0)
                        .grid_row(1)
                        .horizontal_alignment(HorizontalAlignment::Left)
                        .content(chart),
                    aligned(value).grid_column(1),
                    aligned(range).grid_row(1).grid_column(1),
                    widgets::filled(widgets::column(2).grid_row_span(2), hide),
                ))
                .into();
            assert_eq!(
                received, expected,
                "(stacked, advanced {advanced}): expected the chart under the name and the range under the reading"
            );
        }
    }
}
