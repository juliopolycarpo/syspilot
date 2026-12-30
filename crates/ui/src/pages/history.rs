//! What the service did, newest first.

use windows_reactor::*;

use syspilot_text::Text;

use crate::app::{App, Message, Page};
use crate::widgets::{self, GAP_MEDIUM, GAP_TIGHT};
use crate::{local_time, model};

/// The history page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let now = model::unix_now();
    let mut content: Vec<KeyedView> = Vec::new();

    if !app.snapshot.elevated {
        content.push(KeyedView::new(
            "locked",
            widgets::dim(app.language.pick(Text {
                en: "The history can name programs and settings of other users, so only administrators can read it.",
                pt_br: "O histórico pode citar programas e configurações de outros usuários, por isso apenas administradores podem lê-lo.",
                es: "El historial puede nombrar programas y configuraciones de otros usuarios, así que solo los administradores pueden leerlo.",
                fr: "L'historique peut citer des programmes et des paramètres d'autres utilisateurs\u{a0}; seuls les administrateurs peuvent donc le lire.",
            })),
        ));
    } else if app.snapshot.history.is_empty() {
        content.push(KeyedView::new(
            "empty",
            widgets::dim(app.language.pick(Text {
                en: "Nothing has happened yet.",
                pt_br: "Nada aconteceu ainda.",
                es: "Aún no ha pasado nada.",
                fr: "Rien ne s'est encore passé.",
            })),
        ));
    } else {
        content.push(KeyedView::new(
            "clear",
            Button::new()
                .on_click(context.message(Message::AskClearHistory))
                .horizontal_alignment(HorizontalAlignment::Left)
                .content(app.language.pick(Text {
                    en: "Clear history",
                    pt_br: "Limpar histórico",
                    es: "Borrar el historial",
                    fr: "Effacer l'historique",
                })),
        ));
    }

    let keys = model::history_keys(&app.snapshot.history);
    let events = app.snapshot.history.iter().zip(keys).map(|(event, key)| {
        let what = StackPanel::new().spacing(GAP_TIGHT).children((
            widgets::title_line(
                app.narrow(),
                vec![
                    KeyedView::new(
                        "title",
                        widgets::strong(model::entry_title(&app.snapshot, &event.id, app.language)),
                    ),
                    KeyedView::new(
                        "badge",
                        widgets::badge(
                            &model::history_badge(event.kind, app.language),
                            app.palette,
                        ),
                    ),
                ],
            ),
            widgets::dim(model::history::history_line_text(event, app.language))
                .is_text_selection_enabled(true),
        ));
        let row = history_row(app.narrow(), when(now, event.unix_secs, app), what);
        KeyedView::new(key, widgets::card().content(row))
    });
    content.extend(events);

    widgets::page(
        Page::History.label(app.language),
        app.language.pick(Text {
            en: "What SysPilot applied, restored and turned off on this PC.",
            pt_br: "O que o SysPilot aplicou, restaurou e desativou neste PC.",
            es: "Lo que SysPilot aplicó, restauró y desactivó en este PC.",
            fr: "Ce que SysPilot a appliqué, rétabli et désactivé sur ce PC.",
        }),
        content,
    )
}

/// When something happened: how long ago, and the date and time.
fn when(now: u64, then: u64, app: &App) -> StackPanel {
    let mut lines =
        vec![KeyedView::new("ago", widgets::caption(model::ago_text(now, then, app.language)))];
    if let Some(time) = local_time::text(then) {
        lines.push(KeyedView::new("time", widgets::caption(time)));
    }
    StackPanel::new().spacing(GAP_TIGHT).keyed_children(lines)
}

/// Width of the time column beside a line in a wide window.
const TIME_COLUMN: f64 = 130.0;

/// A line of the history: `when` in a column on the left of `what`, or, in a
/// `narrow` window, over it, where a fixed column would leave the title and
/// the detail half the row.
///
/// Both are one grid with the same two children, only placed differently,
/// as in [`widgets::beside_or_below`]: the line is updated in place when the
/// window crosses the width, and a selection in its detail is kept.
fn history_row(narrow: bool, when: impl Into<View>, what: impl Into<View>) -> View {
    if narrow {
        return Grid::new()
            .rows([GridLength::Auto, GridLength::Auto])
            .row_spacing(GAP_TIGHT)
            .children((Border::new().content(when), Border::new().grid_row(1).content(what)))
            .into();
    }
    Grid::new()
        .columns([GridLength::Pixel(TIME_COLUMN), GridLength::Star(1.0)])
        .column_spacing(GAP_MEDIUM)
        .children((Border::new().content(when), Border::new().grid_column(1).content(what)))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> (View, View) {
        (TextBlock::new().text("2 min ago").into(), TextBlock::new().text("Restored").into())
    }

    #[test]
    fn a_line_keeps_its_time_in_a_column_in_a_wide_window() {
        let (when, what) = parts();
        let expected: View = Grid::new()
            .columns([GridLength::Pixel(TIME_COLUMN), GridLength::Star(1.0)])
            .column_spacing(GAP_MEDIUM)
            .children((
                Border::new().content(when.clone()),
                Border::new().grid_column(1).content(what.clone()),
            ))
            .into();
        assert_eq!(
            history_row(false, when, what),
            expected,
            "(wide history line): expected the time beside what happened"
        );
    }

    #[test]
    fn a_line_puts_its_time_over_what_happened_in_a_narrow_window() {
        let (when, what) = parts();
        let expected: View = Grid::new()
            .rows([GridLength::Auto, GridLength::Auto])
            .row_spacing(GAP_TIGHT)
            .children((
                Border::new().content(when.clone()),
                Border::new().grid_row(1).content(what.clone()),
            ))
            .into();
        assert_eq!(
            history_row(true, when, what),
            expected,
            "(narrow history line): expected the time over what happened, no column"
        );
    }
}
