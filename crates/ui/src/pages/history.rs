//! What the service did, newest first.

use std::time::{SystemTime, UNIX_EPOCH};

use windows_reactor::*;

use crate::app::{App, Message};
use crate::model;
use crate::widgets::{self, GAP_MEDIUM, GAP_TIGHT};

/// The history page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs());
    let mut content: Vec<KeyedView> = Vec::new();

    if !app.snapshot.elevated {
        content.push(KeyedView::new(
            "locked",
            widgets::dim(
                "The history can name programs and settings of other users, so only administrators can read it.",
            ),
        ));
    } else if app.snapshot.history.is_empty() {
        content.push(KeyedView::new("empty", widgets::dim("Nothing has happened yet.")));
    } else {
        content.push(KeyedView::new(
            "clear",
            Button::new()
                .on_click(context.message(Message::AskClearHistory))
                .horizontal_alignment(HorizontalAlignment::Left)
                .content("Clear history"),
        ));
    }

    let events = app.snapshot.history.iter().enumerate().map(|(index, event)| {
        let what = StackPanel::new().spacing(GAP_TIGHT).children((
            widgets::title_line(
                app.narrow(),
                vec![
                    KeyedView::new(
                        "title",
                        widgets::strong(model::entry_title(&app.snapshot, &event.id)),
                    ),
                    KeyedView::new(
                        "badge",
                        widgets::badge(&model::history_badge(event.kind), app.palette),
                    ),
                ],
            ),
            widgets::dim(&event.detail).is_text_selection_enabled(true),
        ));
        let row = history_row(
            app.narrow(),
            widgets::caption(model::ago_text(now, event.unix_secs)),
            what,
        );
        // Events have no ID of their own; time, entry and position
        // together are stable while the list only grows at the top.
        let key =
            format!("{}-{}-{}", event.unix_secs, event.id, app.snapshot.history.len() - index);
        KeyedView::new(key, widgets::card().content(row))
    });
    content.extend(events);

    widgets::page("History", "What SysPilot applied, restored and turned off on this PC.", content)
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
