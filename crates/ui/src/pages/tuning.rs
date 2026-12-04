//! Tuning: the power limits, clocks and voltages of devices whose driver
//! lets them be set, and whether SysPilot keeps the user's values in place.
//!
//! The page lists whatever devices and controls the service reports; it
//! knows no vendor. Values the user enters are drafts in the app's state
//! until "Save" sends them.

use syspilot_proto::tuning::{TuningControl, TuningDevice, TuningState, TuningStatus};
use syspilot_text::{Language, Text};
use windows_reactor::*;

use crate::app::{Action, App, Flip, Message, Press};
use crate::model::{self, Badge, Tone, TuningStateRow};
use crate::pages::tweaks::switch;
use crate::widgets::{self, GAP_MEDIUM, GAP_SMALL, GAP_TIGHT};

/// Where the tuning documentation lives.
const DOCS_LINK: &str = "https://github.com/juliopolycarpo/syspilot/blob/main/docs/tuning.md";

/// Width of a limit's slider.
const LIMIT_SLIDER: f64 = 200.0;
/// Width of a limit's numeric box.
const LIMIT_BOX: f64 = 104.0;
/// Width of a state cell's numeric box.
const CELL_BOX: f64 = 96.0;
/// Width of a single-column state table value column, so its slider stays compact.
const SINGLE_VALUE_COLUMN: f64 = 420.0;
/// Width of the column that names a state in a table.
const STATE_COLUMN: f64 = 72.0;
/// Width of that column in a narrow window: enough for "State" over a
/// number, so that the sliders keep the rest.
const NARROW_STATE_COLUMN: f64 = 44.0;
/// Width of the column that holds a limit's unit, enough for "MHz" or "RPM".
const UNIT_COLUMN: f64 = 44.0;
/// How far a state's number sits below the top of its row, to stand level
/// with the text inside the numeric boxes beside it.
const BOX_TEXT_INSET: f64 = 6.0;

/// A slider paired with a numeric box for `control`, showing `shown`.
fn value_input(
    app: &App,
    device: &TuningDevice,
    control: &TuningControl,
    shown: i32,
    (slider_width, box_width): (Option<f64>, f64),
    names: (String, String),
    context: &ViewContext<App>,
) -> View {
    widgets::slider_with_number_box(
        widgets::NumericRange {
            min: f64::from(control.min),
            max: f64::from(control.max),
            value: f64::from(shown),
        },
        app.can_change(),
        slider_width,
        box_width,
        names,
        app.tuned(&device.key, &control.key, context),
    )
}

/// The width of a limit's slider: fixed beside the text. Under it, in a
/// narrow window, the slider takes what the box and the unit leave, where a
/// fixed width may be more than the row has.
fn limit_slider_width(narrow: bool) -> Option<f64> {
    (!narrow).then_some(LIMIT_SLIDER)
}

/// A limit's text, its `input` (slider and box) and its `unit`: in a row
/// with the text on the left, or, in a `narrow` window, with the text over
/// the input and the unit.
///
/// One grid with the same three children either way, only placed
/// differently: a layout of another shape would rebuild the slider and the
/// box when the window crosses the width, losing a number typed but not yet
/// committed, and the focus.
fn limit_row(
    narrow: bool,
    text: impl Into<View>,
    input: impl Into<View>,
    unit: impl Into<View>,
) -> View {
    if narrow {
        return Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .rows([GridLength::Auto, GridLength::Auto])
            .column_spacing(GAP_SMALL)
            .row_spacing(GAP_SMALL)
            .children((
                Border::new().grid_column_span(2).content(text),
                widgets::column(0).grid_row(1).content(input),
                widgets::column(1).grid_row(1).content(unit),
            ))
            .into();
    }
    Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Auto, GridLength::Auto])
        .column_spacing(GAP_SMALL)
        .children((
            Border::new().content(text),
            widgets::column(1).content(input),
            widgets::column(2).content(unit),
        ))
        .into()
}

/// A control that stands alone: what it is on the left, its slider and box on the right.
fn limit(
    app: &App,
    device: &TuningDevice,
    control: &TuningControl,
    context: &ViewContext<App>,
) -> View {
    let shown = model::tuning_shown_value(control, app.tuning_drafts.get(&device.key));
    let name = model::tuning_control_name(control.kind, app.language);
    let unit = control.unit.suffix();
    let text = StackPanel::new().spacing(GAP_TIGHT).children((
        widgets::body(name),
        widgets::caption(model::tuning_control_detail(control.kind, app.language)),
        widgets::caption(model::tuning_control_hint(control, shown, app.language)),
    ));
    let input = value_input(
        app,
        device,
        control,
        shown,
        (limit_slider_width(app.narrow()), LIMIT_BOX),
        (
            match app.language {
                Language::English => format!("{name} slider, {unit}"),
                Language::PortugueseBrazil => format!("Controle deslizante de {name}, {unit}"),
                Language::Spanish => format!("Control deslizante de {name}, {unit}"),
                Language::French => format!("Curseur de {name}, {unit}"),
            },
            format!("{name}, {unit}"),
        ),
        context,
    );
    limit_row(app.narrow(), text, input, widgets::dim(unit).min_width(UNIT_COLUMN))
}

/// One cell of a state table: the slider and box, and under it, what differs.
fn cell(
    app: &App,
    device: &TuningDevice,
    control: Option<&TuningControl>,
    names: (String, String),
    column: i32,
    context: &ViewContext<App>,
) -> View {
    let holder = StackPanel::new().spacing(GAP_TIGHT).grid_column(column);
    let Some(control) = control else {
        // The driver offers the other value of this state only.
        return holder.keyed_children([KeyedView::new("none", widgets::dim("—"))]).into();
    };
    let shown = model::tuning_shown_value(control, app.tuning_drafts.get(&device.key));
    let entry = value_input(app, device, control, shown, (None, CELL_BOX), names, context);
    let mut parts = vec![KeyedView::new("input", entry)];
    // No line at all when there is nothing to say, so that a table at its
    // defaults stays compact.
    let note = model::tuning_cell_note(control, shown, app.language);
    if !note.is_empty() {
        parts.push(KeyedView::new("note", widgets::caption(note)));
    }
    holder.keyed_children(parts).into()
}

/// The columns of a state table: the state's number, then a column for the
/// clocks and one for the voltages, or one column wide enough for a slider
/// when the table has only one of them. In a `narrow` window that column
/// takes what the row has, as a fixed width would cut its box off, and the
/// state column is narrower: with clocks and voltages side by side, each
/// slider has only what is left beside two boxes.
fn state_table_columns(narrow: bool, has_clocks: bool, has_voltages: bool) -> Vec<GridLength> {
    let state = if narrow { NARROW_STATE_COLUMN } else { STATE_COLUMN };
    let mut columns = vec![GridLength::Pixel(state)];
    if has_clocks && has_voltages {
        columns.extend([GridLength::Star(1.0), GridLength::Star(1.0)]);
    } else if narrow {
        columns.push(GridLength::Star(1.0));
    } else {
        columns.push(GridLength::Pixel(SINGLE_VALUE_COLUMN));
    }
    columns
}

/// The gap between a state table's columns: smaller in a `narrow` window,
/// for the same reason as its narrower state column.
fn state_table_spacing(narrow: bool) -> f64 {
    if narrow { GAP_SMALL } else { GAP_MEDIUM }
}

/// A table of performance states: a clock and a voltage per state.
fn state_table(
    app: &App,
    device: &TuningDevice,
    title: &str,
    rows: &[TuningStateRow<'_>],
    context: &ViewContext<App>,
) -> View {
    // A column no state has a value for is left out; a single state without
    // one gets a dash in its place.
    let has_clocks = rows.iter().any(|row| row.clock.is_some());
    let has_voltages = rows.iter().any(|row| row.voltage.is_some());
    let columns = || {
        Grid::new()
            .columns(state_table_columns(app.narrow(), has_clocks, has_voltages))
            .column_spacing(state_table_spacing(app.narrow()))
    };
    let voltage_column = if has_clocks { 2 } else { 1 };
    let mut header = vec![KeyedView::new(
        "state",
        widgets::caption(app.language.pick(Text {
            en: "State",
            pt_br: "Estado",
            es: "Estado",
            fr: "État",
        })),
    )];
    if has_clocks {
        header.push(KeyedView::new(
            "clock",
            widgets::caption(app.language.pick(Text {
                en: "Clock, MHz",
                pt_br: "Frequência, MHz",
                es: "Frecuencia, MHz",
                fr: "Fréquence, MHz",
            }))
            .grid_column(1),
        ));
    }
    if has_voltages {
        let voltage = widgets::caption(app.language.pick(Text {
            en: "Voltage, mV",
            pt_br: "Tensão, mV",
            es: "Voltaje, mV",
            fr: "Tension, mV",
        }))
        .grid_column(voltage_column);
        header.push(KeyedView::new("voltage", voltage));
    }
    let header = columns().keyed_children(header);
    let lines = rows.iter().map(|row| {
        let label = match app.language {
            Language::English => format!("{title} state {}", row.state),
            Language::PortugueseBrazil => format!("{title}, estado {}", row.state),
            Language::Spanish => format!("{title}, estado {}", row.state),
            Language::French => format!("{title}, état {}", row.state),
        };
        let state = widgets::body(format!("{}", row.state))
            .vertical_alignment(VerticalAlignment::Top)
            // Level with the text inside the boxes.
            .margin(Thickness::new(0.0, BOX_TEXT_INSET, 0.0, 0.0));
        let mut cells = vec![KeyedView::new("state", state)];
        if has_clocks {
            let (slider_name, box_name) = match app.language {
                Language::English => {
                    (format!("{label} clock slider, MHz"), format!("{label} clock, MHz"))
                }
                Language::PortugueseBrazil => (
                    format!("Controle deslizante de frequência de {label}, MHz"),
                    format!("Frequência de {label}, MHz"),
                ),
                Language::Spanish => (
                    format!("Control deslizante de frecuencia de {label}, MHz"),
                    format!("Frecuencia de {label}, MHz"),
                ),
                Language::French => (
                    format!("Curseur de fréquence de {label}, MHz"),
                    format!("Fréquence de {label}, MHz"),
                ),
            };
            cells.push(KeyedView::new(
                "clock",
                cell(app, device, row.clock, (slider_name, box_name), 1, context),
            ));
        }
        if has_voltages {
            let (slider_name, box_name) = match app.language {
                Language::English => {
                    (format!("{label} voltage slider, mV"), format!("{label} voltage, mV"))
                }
                Language::PortugueseBrazil => (
                    format!("Controle deslizante de tensão de {label}, mV"),
                    format!("Tensão de {label}, mV"),
                ),
                Language::Spanish => (
                    format!("Control deslizante de voltaje de {label}, mV"),
                    format!("Voltaje de {label}, mV"),
                ),
                Language::French => (
                    format!("Curseur de tension de {label}, mV"),
                    format!("Tension de {label}, mV"),
                ),
            };
            let voltage =
                cell(app, device, row.voltage, (slider_name, box_name), voltage_column, context);
            cells.push(KeyedView::new("voltage", voltage));
        }
        KeyedView::new(format!("state-{}", row.state), columns().keyed_children(cells))
    });
    StackPanel::new()
        .spacing(GAP_SMALL)
        .children((
            widgets::strong(title),
            header,
            StackPanel::new().spacing(GAP_SMALL).keyed_children(lines),
        ))
        .into()
}

/// "Save", "Discard" and "Use defaults", with a line on where the entered
/// values stand.
fn actions(app: &App, device: &TuningDevice, context: &ViewContext<App>) -> View {
    let draft = app.tuning_drafts.get(&device.key);
    let entered = draft.is_some();
    let saved_values = device.controls.iter().any(|control| control.wanted.is_some());
    let off_default = !model::tuning_values(device, draft).is_empty();
    let standing = if entered {
        app.language.pick(Text {
            en: "The values you entered aren't saved yet.",
            pt_br: "Os valores inseridos ainda não foram salvos.",
            es: "Los valores que introdujiste aún no se han guardado.",
            fr: "Les valeurs saisies ne sont pas encore enregistrées.",
        })
    } else if saved_values && !device.enabled {
        app.language.pick(Text {
            en: "Turn tuning on to use the saved values.",
            pt_br: "Ative o ajuste fino para usar os valores salvos.",
            es: "Activa el ajuste fino para usar los valores guardados.",
            fr: "Activez le réglage fin pour utiliser les valeurs enregistrées.",
        })
    } else {
        ""
    };
    let standing_view = if entered {
        widgets::toned(widgets::caption(standing), Tone::Caution, app.palette)
    } else {
        widgets::caption(standing)
    };
    let key = || device.key.clone();
    let [save_name, discard_name, defaults_name] =
        model::tuning_action_names(&device.name, app.language);
    StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(GAP_SMALL)
        .children((
            Button::new()
                .style(ButtonStyle::Accent)
                .is_enabled(entered && app.can_change())
                .on_click(context.message(Message::SaveTuning(key())))
                .automation_name(save_name)
                .content(app.language.pick(Text {
                    en: "Save",
                    pt_br: "Salvar",
                    es: "Guardar",
                    fr: "Enregistrer",
                })),
            Button::new()
                .is_enabled(entered)
                .on_click(context.message(Message::DiscardTuning(key())))
                .automation_name(discard_name)
                .content(app.language.pick(Text {
                    en: "Discard",
                    pt_br: "Descartar",
                    es: "Descartar",
                    fr: "Abandonner",
                })),
            Button::new()
                .is_enabled(off_default && app.can_change())
                .on_click(context.message(Message::DefaultTuning(key())))
                .automation_name(defaults_name)
                .content(app.language.pick(Text {
                    en: "Use defaults",
                    pt_br: "Usar padrões",
                    es: "Usar valores predeterminados",
                    fr: "Utiliser les valeurs par défaut",
                }))
                .tooltip(app.language.pick(Text {
                    en: "Enters the driver's default for every value. Nothing changes until you save.",
                    pt_br: "Insere o padrão do driver para cada valor. Nada muda até você salvar.",
                    es: "Introduce el valor predeterminado del controlador para cada valor. Nada cambia hasta que guardes.",
                    fr: "Saisit la valeur par défaut du pilote pour chaque valeur. Rien ne change tant que vous n'enregistrez pas.",
                })),
            standing_view.vertical_alignment(VerticalAlignment::Center),
        ))
        .into()
}

/// The name of a device with its state, and what its values are set through.
fn title(app: &App, device: &TuningDevice) -> View {
    let mut line: Vec<KeyedView> = vec![KeyedView::new("name", widgets::strong(&device.name))];
    if let Some(badge) = model::tuning_badge(&device.state, app.language) {
        line.push(KeyedView::new("badge", widgets::badge(&badge, app.palette)));
    }
    if app.tuning_drafts.contains_key(&device.key) {
        line.push(KeyedView::new(
            "unsaved",
            widgets::badge(
                &Badge {
                    text: app.language.pick(Text {
                        en: "Unsaved",
                        pt_br: "Não salvo",
                        es: "Sin guardar",
                        fr: "Non enregistré",
                    }),
                    tone: Tone::Caution,
                },
                app.palette,
            ),
        ));
    }
    let mut lines = vec![KeyedView::new("name", widgets::title_line(app.narrow(), line))];
    // A device that is not there is named by its key already.
    if !device.interface.is_empty() {
        let through = match app.language {
            Language::English => format!("Set through the {} · {}", device.interface, device.key),
            Language::PortugueseBrazil => {
                format!("Definido via {} · {}", device.interface, device.key)
            }
            Language::Spanish => {
                format!("Se establece a través de {} · {}", device.interface, device.key)
            }
            Language::French => format!("Défini par {} · {}", device.interface, device.key),
        };
        lines.push(KeyedView::new("through", widgets::caption(through)));
    }
    StackPanel::new().spacing(GAP_TIGHT).keyed_children(lines).into()
}

/// What the state of a device means, with "Apply again" where that helps.
fn note(app: &App, state: &TuningState, context: &ViewContext<App>) -> Option<View> {
    let (text, again) = model::tuning_note(state, app.language)?;
    let tone = match state {
        TuningState::Failed { .. } => Tone::Bad,
        TuningState::Missing | TuningState::Different => Tone::Neutral,
        _ => Tone::Caution,
    };
    let action: Option<View> = (again && app.can_change()).then(|| {
        Button::new()
            .is_enabled(app.can_start(&Action::ApplyTuning))
            .on_click(context.message(Message::ApplyTuning))
            .automation_name(model::tuning_apply_again_name(app.language))
            .content(app.language.pick(Text {
                en: "Apply again",
                pt_br: "Aplicar novamente",
                es: "Volver a aplicar",
                fr: "Appliquer à nouveau",
            }))
            .into()
    });
    Some(widgets::banner(tone, app.palette, text, action))
}

/// One device as a card: its switch, then every value the driver offers.
fn device_card(app: &App, device: &TuningDevice, context: &ViewContext<App>) -> View {
    let mut parts: Vec<KeyedView> = Vec::new();
    let control: View = if device.state == TuningState::Missing {
        Button::new()
            .is_enabled(app.can_change())
            .on_click(app.press(Press::RemoveTuning(device.key.clone()), context))
            .automation_name(model::tuning_remove_name(&device.name, app.language))
            .content(app.language.pick(Text {
                en: "Remove",
                pt_br: "Remover",
                es: "Quitar",
                fr: "Supprimer",
            }))
            .into()
    } else {
        let switch_name = match app.language {
            Language::English => format!("Tuning of {}", device.name),
            Language::PortugueseBrazil => format!("Ajuste fino de {}", device.name),
            Language::Spanish => format!("Ajuste fino de {}", device.name),
            Language::French => format!("Réglage fin de {}", device.name),
        };
        switch(
            &switch_name,
            app.tuning_switch_position(device),
            app.can_change(),
            app.language,
            app.flip(Flip::TuningEnabled(device.key.clone()), context),
        )
    };
    parts.push(KeyedView::new("title", widgets::beside(title(app, device), control)));
    if let Some(note) = note(app, &device.state, context) {
        parts.push(KeyedView::new("note", note));
    }
    let layout = model::tuning_layout(&device.controls);
    if !layout.limits.is_empty() {
        let limits = layout.limits.iter().map(|control| {
            KeyedView::new(control.key.clone(), limit(app, device, control, context))
        });
        parts.push(KeyedView::new(
            "limits",
            StackPanel::new().spacing(GAP_MEDIUM).keyed_children(limits),
        ));
    }
    if !layout.core.is_empty() || !layout.memory.is_empty() {
        parts.push(KeyedView::new(
            "states-help",
            widgets::caption(app.language.pick(Text {
                en: "The device moves to higher states as it gets busier. A clock may not be lower than in the state before it.",
                pt_br: "O dispositivo passa para estados mais altos conforme a carga aumenta. Uma frequência não pode ser menor que a do estado anterior.",
                es: "El dispositivo pasa a estados más altos a medida que tiene más carga. Una frecuencia no puede ser menor que la del estado anterior.",
                fr: "L'appareil passe à des états plus élevés à mesure que sa charge augmente. Une fréquence ne peut pas être inférieure à celle de l'état précédent.",
            })),
        ));
    }
    if !layout.core.is_empty() {
        let table = state_table(
            app,
            device,
            app.language.pick(Text {
                en: "Graphics processor",
                pt_br: "Processador gráfico",
                es: "Procesador gráfico",
                fr: "Processeur graphique",
            }),
            &layout.core,
            context,
        );
        parts.push(KeyedView::new("core", table));
    }
    if !layout.memory.is_empty() {
        let table = state_table(
            app,
            device,
            app.language.pick(Text {
                en: "Graphics memory",
                pt_br: "Memória gráfica",
                es: "Memoria gráfica",
                fr: "Mémoire graphique",
            }),
            &layout.memory,
            context,
        );
        parts.push(KeyedView::new("memory", table));
    }
    if !device.controls.is_empty() {
        parts.push(KeyedView::new("actions", actions(app, device, context)));
    }
    widgets::card()
        .content(
            StackPanel::new()
                .spacing(GAP_MEDIUM)
                .automation_name(device.name.clone())
                .keyed_children(parts),
        )
        .into()
}

/// What the page says before the devices: what tuning is, and where to read
/// more.
fn introduction(language: Language, context: &ViewContext<App>) -> View {
    StackPanel::new().spacing(GAP_TIGHT).children((
        widgets::dim(language.pick(Text {
            en: "SysPilot sets these values through the device's own driver and sets them again after a restart, after sleep and when something else changes them. Turning tuning off puts the driver's defaults back.",
            pt_br: "O SysPilot define esses valores pelo próprio driver do dispositivo e os reaplica após reiniciar, ao voltar da suspensão e quando algo os altera. Desativar o ajuste fino restaura os padrões do driver.",
            es: "SysPilot aplica estos valores a través del propio controlador del dispositivo y los vuelve a aplicar después de un reinicio, después de la suspensión y cuando algo más los cambia. Desactivar el ajuste fino restaura los valores predeterminados del controlador.",
            fr: "SysPilot applique ces valeurs par le pilote de l'appareil lui-même et les réapplique après un redémarrage, après la veille et quand autre chose les modifie. Désactiver le réglage fin rétablit les valeurs par défaut du pilote.",
        })),
        widgets::link(
            language.pick(Text {
                en: "Read the documentation",
                pt_br: "Ler a documentação",
                es: "Leer la documentación",
                fr: "Lire la documentation",
            }),
            DOCS_LINK,
            context.message(Message::OpenLink(DOCS_LINK.to_owned())),
        ),
    )).into()
}

/// What the page says when the service lists no device.
fn nothing_to_tune(tuning: &TuningStatus, language: Language) -> &'static str {
    if tuning.problem.is_some() {
        language.pick(Text {
            en: "The devices couldn't be looked at.",
            pt_br: "Não foi possível consultar os dispositivos.",
            es: "No se pudieron consultar los dispositivos.",
            fr: "Les appareils n'ont pas pu être consultés.",
        })
    } else {
        language.pick(Text {
            en: "No device in this PC has a driver interface SysPilot can tune. Today that is AMD Radeon cards of the RX 400 and RX 500 series, through the Radeon driver.",
            pt_br: "Nenhum dispositivo neste PC tem uma interface de driver que o SysPilot possa ajustar. Hoje são as placas AMD Radeon das séries RX 400 e RX 500, pelo driver Radeon.",
            es: "Ningún dispositivo de este PC tiene una interfaz de controlador que SysPilot pueda ajustar. Hoy son las tarjetas AMD Radeon de las series RX 400 y RX 500, a través del controlador Radeon.",
            fr: "Aucun appareil de ce PC n'a d'interface de pilote que SysPilot puisse régler. Aujourd'hui, ce sont les cartes AMD Radeon des séries RX 400 et RX 500, par le pilote Radeon.",
        })
    }
}

/// The tuning page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let title = app.language.pick(Text {
        en: "Tuning",
        pt_br: "Ajuste fino",
        es: "Ajuste fino",
        fr: "Réglage fin",
    });
    let subtitle = app.language.pick(Text {
        en: "Power limits, clocks and voltages of devices whose driver lets them be set.",
        pt_br: "Limites de potência, frequências e tensões de dispositivos cujo driver permite ajustá-los.",
        es: "Límites de potencia, frecuencias y voltajes de los dispositivos cuyo controlador permite cambiarlos.",
        fr: "Limites de puissance, fréquences et tensions des appareils dont le pilote permet de les régler.",
    });
    let Some(status) = &app.snapshot.status else {
        return widgets::page(
            title,
            subtitle,
            [KeyedView::new(
                "empty",
                widgets::dim(app.language.pick(Text {
                    en: "The service reports nothing about tuning.",
                    pt_br: "O serviço não relata nada sobre ajuste fino.",
                    es: "El servicio no informa de nada sobre el ajuste fino.",
                    fr: "Le service ne signale rien sur le réglage fin.",
                })),
            )],
        );
    };
    let tuning = &status.tuning;
    let mut content = vec![KeyedView::new("introduction", introduction(app.language, context))];
    if let Some(problem) = &tuning.problem {
        content.push(KeyedView::new(
            "problem",
            widgets::banner(
                Tone::Caution,
                app.palette,
                model::tuning_problem_text(problem, app.language),
                None,
            ),
        ));
    }
    if tuning.devices.is_empty() {
        content.push(KeyedView::new(
            "no-devices",
            widgets::dim(nothing_to_tune(tuning, app.language)),
        ));
    }
    let cards = tuning
        .devices
        .iter()
        .map(|device| KeyedView::new(device.key.clone(), device_card(app, device, context)));
    content.extend(cards);
    widgets::page(title, subtitle, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_page_says_whether_there_is_nothing_or_nothing_could_be_read() {
        assert_eq!(
            nothing_to_tune(&TuningStatus::default(), Language::English),
            "No device in this PC has a driver interface SysPilot can tune. Today that is AMD Radeon cards of the RX 400 and RX 500 series, through the Radeon driver."
        );
        let unread = TuningStatus { devices: Vec::new(), problem: Some("no tuner".into()) };
        assert_eq!(
            nothing_to_tune(&unread, Language::English),
            "The devices couldn't be looked at."
        );
    }

    #[test]
    fn a_limits_slider_has_its_width_beside_the_text_and_takes_the_rest_under_it() {
        assert_eq!(limit_slider_width(false), Some(LIMIT_SLIDER), "(wide window)");
        assert_eq!(
            limit_slider_width(true),
            None,
            "(narrow window): expected the slider to stretch"
        );
    }

    /// The three parts of a limit, as the page builds them.
    fn limit_parts() -> (View, View, View) {
        (
            TextBlock::new().text("Power limit").into(),
            TextBlock::new().text("slider and box").into(),
            TextBlock::new().text("%").into(),
        )
    }

    #[test]
    fn a_limit_is_a_row_of_three_columns_in_a_wide_window() {
        let (text, input, unit) = limit_parts();
        let row = limit_row(false, text.clone(), input.clone(), unit.clone());
        // The layout the page had before the narrow one existed.
        let expected: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto, GridLength::Auto])
            .column_spacing(GAP_SMALL)
            .children((
                Border::new().content(text),
                widgets::column(1).content(input),
                widgets::column(2).content(unit),
            ))
            .into();
        assert_eq!(row, expected, "(wide limit): expected text, input and unit in three columns");
    }

    /// Review of #96: the narrow layout was a stack and the wide one a grid,
    /// so crossing the width rebuilt the slider and the box, losing a number
    /// typed but not committed. Both are now the same grid, the same three
    /// borders in it, only placed differently.
    #[test]
    fn a_limit_puts_its_input_under_its_text_in_a_narrow_window_in_the_same_grid() {
        let (text, input, unit) = limit_parts();
        let narrow = limit_row(true, text.clone(), input.clone(), unit.clone());
        let expected: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .rows([GridLength::Auto, GridLength::Auto])
            .column_spacing(GAP_SMALL)
            .row_spacing(GAP_SMALL)
            .children((
                Border::new().grid_column_span(2).content(text),
                widgets::column(0).grid_row(1).content(input),
                widgets::column(1).grid_row(1).content(unit),
            ))
            .into();
        assert_eq!(
            narrow, expected,
            "(narrow limit): expected one grid, the text over the input and the unit"
        );
    }

    #[test]
    fn a_table_with_one_kind_of_value_gives_its_column_the_row_in_a_narrow_window() {
        for (narrow, state, expected) in [
            (false, STATE_COLUMN, GridLength::Pixel(SINGLE_VALUE_COLUMN)),
            (true, NARROW_STATE_COLUMN, GridLength::Star(1.0)),
        ] {
            let state = GridLength::Pixel(state);
            for (clocks, voltages) in [(true, false), (false, true)] {
                let columns = state_table_columns(narrow, clocks, voltages);
                assert_eq!(
                    columns,
                    [state, expected],
                    "(narrow {narrow}, clocks {clocks}, voltages {voltages}): expected the state column and one value column"
                );
            }
        }
    }

    #[test]
    fn a_table_with_clocks_and_voltages_shares_the_row_between_them_at_any_width() {
        for (narrow, state) in [(false, STATE_COLUMN), (true, NARROW_STATE_COLUMN)] {
            let columns = state_table_columns(narrow, true, true);
            assert_eq!(
                columns,
                [GridLength::Pixel(state), GridLength::Star(1.0), GridLength::Star(1.0)],
                "(narrow {narrow}): expected the state column and two shared ones"
            );
        }
    }

    #[test]
    fn a_state_table_spaces_its_columns_closer_in_a_narrow_window() {
        for (narrow, expected) in [(false, GAP_MEDIUM), (true, GAP_SMALL)] {
            let spacing = state_table_spacing(narrow);
            assert!(
                (spacing - expected).abs() < f64::EPSILON,
                "(narrow {narrow}): expected column spacing {expected} | received: {spacing}"
            );
        }
    }
}
