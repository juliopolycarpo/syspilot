//! Design tokens and the building blocks every page is made of.
//!
//! Pages do not pick sizes or colours themselves. They compose these
//! pieces, which keeps spacing, type and state colours the same everywhere.

use std::rc::Rc;

use windows_reactor::*;

use crate::keys::{Keys, TextBoxKey};
use crate::model::{Badge, CurveShape, Tone};

/// Space between tightly related things, e.g. a title and its caption.
pub const GAP_TIGHT: f64 = 4.0;
/// Space between the parts of one component.
pub const GAP_SMALL: f64 = 8.0;
/// Space between components of one group.
pub const GAP_MEDIUM: f64 = 12.0;
/// Space between groups.
pub const GAP_LARGE: f64 = 24.0;
/// Padding inside a card.
pub const CARD_PADDING: f64 = 16.0;
/// Thickness of a card's border, at each side.
pub const CARD_BORDER: f64 = 1.0;
/// Thickness of the border WinUI keeps around a button, also where the style
/// leaves it transparent.
pub const BUTTON_BORDER: f64 = 1.0;
/// Corner radius of cards.
pub const CARD_RADIUS: f64 = 8.0;
/// Thickness of the mark around the row the user came to a page for.
const FRAME: f64 = 2.0;
/// Corner radius of a state badge.
const BADGE_RADIUS: f64 = 4.0;
/// Padding above a badge's text.
const BADGE_TOP: f64 = 2.0;
/// Padding below a badge's text, a pixel more than above it.
const BADGE_BOTTOM: f64 = 3.0;
/// Height of a sparkline on a Home tile.
pub const SPARKLINE_HEIGHT: f64 = 36.0;
/// Width of a box a number of up to four digits is typed in, such as the
/// seconds between log rows or the maximum operation recorder files.
pub const NUMBER_BOX_WIDTH: f64 = 96.0;
/// Widest a page's content gets; beyond this, lines become hard to read.
pub const PAGE_MAX_WIDTH: f64 = 1000.0;
/// Space at the sides and the bottom of a page, and at the sides of the
/// banners above it, so that both line up.
pub const PAGE_PADDING: f64 = 36.0;
/// Height of the native caption the window has above the custom title bar,
/// in DIPs (31 px at 100%). windows-reactor 0.101 counts it inside the
/// client size it is asked for, and 0.100 put it on top, so the app adds it
/// to the height it asks for to open at the same size as before (decision
/// 59).
pub const WINDOW_CAPTION_HEIGHT: f64 = 31.0;

/// Size of captions and badges.
pub const TEXT_CAPTION: f64 = 12.0;
/// Size of running text.
pub const TEXT_BODY: f64 = 14.0;
/// Size of section headings.
pub const TEXT_SUBTITLE: f64 = 20.0;
/// Size of page titles.
pub const TEXT_TITLE: f64 = 28.0;
/// Size of headline figures.
pub const TEXT_FIGURE: f64 = 32.0;

/// Diameter of the dot beside a row of a list, such as a feature.
pub const DOT_SMALL: f64 = 8.0;
/// Diameter of the dot in a banner.
pub const DOT_MEDIUM: f64 = 10.0;
/// Diameter of the dot in Home's headline.
pub const DOT_LARGE: f64 = 14.0;

/// Opacity of secondary text.
pub const DIM: f64 = 0.7;
/// Opacity of things that are unavailable.
pub const UNAVAILABLE: f64 = 0.45;

/// Segoe Fluent Icons code points used by the app.
pub mod glyph {
    /// Home.
    pub const HOME: &str = "\u{E80F}";
    /// A speedometer.
    pub const PERFORMANCE: &str = "\u{EC4A}";
    /// Task list.
    pub const PROCESSES: &str = "\u{E9D5}";
    /// A power button.
    pub const POWER: &str = "\u{E7E8}";
    /// A clock beside a letter, Windows' own sign for time and language.
    pub const TIME_AND_LANGUAGE: &str = "\u{E775}";
    /// A padlock.
    pub const PRIVACY: &str = "\u{E72E}";
    /// A shield.
    pub const SECURITY: &str = "\u{EA18}";
    /// Two arrows in a circle, Windows' own sign for updates.
    pub const UPDATES: &str = "\u{E895}";
    /// A heart with a pulse line.
    pub const RELIABILITY: &str = "\u{E95E}";
    /// A paint palette.
    pub const APPEARANCE: &str = "\u{E790}";
    /// A globe. The font has no Edge logo, and Edge is the web browser.
    pub const BROWSER: &str = "\u{E774}";
    /// A pulse line.
    pub const SENSORS: &str = "\u{E9D9}";
    /// A thermometer. Segoe Fluent Icons has no fan, and a fan curve is
    /// the fan's answer to temperature.
    pub const FANS: &str = "\u{E9CA}";
    /// Sliders, as on a mixing desk.
    pub const TUNING: &str = "\u{E9E9}";
    /// A computer.
    pub const SYSTEM: &str = "\u{E7F8}";
    /// Angle brackets.
    pub const CUSTOM: &str = "\u{E943}";
    /// A clock with an arrow.
    pub const HISTORY: &str = "\u{E81C}";
    /// A cog.
    pub const SETTINGS: &str = "\u{E713}";
}

/// State colours for the current light or dark scheme.
///
/// Under a Windows contrast theme the user has picked every colour, so
/// the palette steps aside: text keeps the system text colour, fills go,
/// and shapes are drawn in the text colour. State is never told by colour
/// alone (badges and banners say it in words), so nothing is lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    dark: bool,
    high_contrast: bool,
}

/// The colour of `tone` as `(red, green, blue)`: Windows' system state
/// colours for text and icons, which are also what a wash is made of. Neutral
/// has no state colour; it is the text colour of the scheme, white on dark and
/// black on light.
fn tone_rgb(tone: Tone, dark: bool) -> (u8, u8, u8) {
    match (tone, dark) {
        (Tone::Neutral, true) => (0xFF, 0xFF, 0xFF),
        (Tone::Neutral, false) => (0x00, 0x00, 0x00),
        (Tone::Good, true) => (0x6C, 0xCB, 0x5F),
        (Tone::Good, false) => (0x0F, 0x7B, 0x0F),
        (Tone::Caution, true) => (0xFC, 0xE1, 0x00),
        (Tone::Caution, false) => (0x9D, 0x5D, 0x00),
        (Tone::Bad, true) => (0xFF, 0x99, 0xA4),
        (Tone::Bad, false) => (0xC4, 0x2B, 0x1C),
    }
}

impl Palette {
    /// The palette for `scheme`, or the system's colours when a contrast
    /// theme is on.
    pub fn new(scheme: ColorScheme, high_contrast: bool) -> Self {
        Self { dark: scheme == ColorScheme::Dark, high_contrast }
    }

    /// Text and icon colour for `tone`: Windows' system state colours.
    /// `None` for neutral, and for everything under a contrast theme,
    /// which then uses the normal text colour.
    pub fn ink(self, tone: Tone) -> Option<Brush> {
        if self.high_contrast {
            return None;
        }
        if tone == Tone::Neutral {
            return None;
        }
        let (red, green, blue) = tone_rgb(tone, self.dark);
        Some(Color::rgb(red, green, blue).into())
    }

    /// The fill of a state shape such as a dot.
    pub fn shape(self, tone: Tone) -> Brush {
        if self.high_contrast {
            return ThemeBrush::PrimaryText.into();
        }
        self.ink(tone).unwrap_or(Color::rgb(0x8A, 0x8A, 0x8A).into())
    }

    /// The outline of a badge: none normally, where the wash marks it out;
    /// the text colour under a contrast theme, where there is no wash.
    pub fn outline(self) -> (f64, Brush) {
        if self.high_contrast {
            (1.0, ThemeBrush::PrimaryText.into())
        } else {
            (0.0, Color::transparent().into())
        }
    }

    /// A faint fill behind text of `tone`; nothing under a contrast theme.
    pub fn wash(self, tone: Tone) -> Brush {
        if self.high_contrast {
            return Color::transparent().into();
        }
        let (red, green, blue) = tone_rgb(tone, self.dark);
        Color::argb(if tone == Tone::Neutral { 0x14 } else { 0x26 }, red, green, blue).into()
    }

    /// The line colour of charts.
    pub fn chart(self) -> Brush {
        if self.high_contrast {
            ThemeBrush::PrimaryText.into()
        } else if self.dark {
            Color::rgb(0x60, 0xCD, 0xFF).into()
        } else {
            Color::rgb(0x00, 0x5F, 0xB8).into()
        }
    }
}

/// Running text that wraps.
pub fn body(text: impl AsRef<str>) -> TextBlock {
    TextBlock::new().text(text).font_size(TEXT_BODY).text_wrapping(TextWrapping::Wrap)
}

/// Emphasised running text, e.g. the title of a row.
pub fn strong(text: impl AsRef<str>) -> TextBlock {
    body(text).font_weight(FontWeight::SEMI_BOLD)
}

/// Secondary text that wraps.
pub fn dim(text: impl AsRef<str>) -> TextBlock {
    body(text).opacity(DIM)
}

/// Small secondary text: labels and units.
pub fn caption(text: impl AsRef<str>) -> TextBlock {
    TextBlock::new()
        .text(text)
        .font_size(TEXT_CAPTION)
        .text_wrapping(TextWrapping::Wrap)
        .opacity(DIM)
}

/// The callback of a check box: the toolkit reports a check box's state as
/// `Option<bool>` (a three-state box can be neither), and `map` gets whether
/// it is checked.
pub fn on_checked<C: Component>(
    context: &ViewContext<C>,
    map: impl Fn(bool) -> C::Message + 'static,
) -> Callback<Option<bool>> {
    context.callback(move |checked: Option<bool>| map(checked == Some(true)))
}

/// A check box with `label` as both its text and its name for screen readers.
/// `on_changed` is made with [`on_checked`].
pub fn check_box(
    label: &str,
    checked: bool,
    usable: bool,
    on_changed: Callback<Option<bool>>,
) -> CheckBox {
    CheckBox::new()
        .is_checked(checked)
        .is_enabled(usable)
        .on_is_checked_changed(on_changed)
        .automation_name(label)
        .min_width(0.0)
        .content(label)
}

/// The callback of a text box: the toolkit reports the text as a shared
/// string, and `map` gets it as an owned one.
pub fn on_text<C: Component>(
    context: &ViewContext<C>,
    map: impl Fn(String) -> C::Message + 'static,
) -> Callback<Rc<str>> {
    context.callback(move |text: Rc<str>| map(text.to_string()))
}

/// `input` with a key handler: windows-reactor 0.101 gives only a `Border`
/// key events, but the press of a key tunnels down from the window through
/// every ancestor of the box that has focus, so a border around the box
/// hears it. It has no padding, line or fill and the box keeps its own
/// alignment, so nothing about the layout changes.
pub fn with_keys(input: TextBox, handler: RoutedCallback<KeyEventInfo>) -> Border {
    Border::new().on_preview_key_down(handler).content(input)
}

/// The key handler of a text box, for [`with_keys`]: Enter sends `confirm`
/// and Escape sends `cancel`, each only where `keys` says it does something
/// (see [`crate::keys`]). A press that does something is taken, so that the
/// box never sees it; any other press goes on as it would without a handler.
/// It listens before the box does, which is why Enter doesn't end up as a
/// line break or a beep first.
pub fn on_enter_escape<C: Component>(
    context: &ViewContext<C>,
    keys: Keys,
    confirm: C::Message,
    cancel: C::Message,
) -> RoutedCallback<KeyEventInfo>
where
    C::Message: Clone,
{
    let confirm = context.message(confirm);
    let cancel = context.message(cancel);
    RoutedCallback::new(move |event: KeyEventInfo| {
        let Some(key) = TextBoxKey::pressed(event.key, event.status.was_down, event.modifiers)
        else {
            return false;
        };
        if !keys.acts_on(key) {
            return false;
        }
        match key {
            TextBoxKey::Enter => confirm.call(()),
            TextBoxKey::Escape => cancel.call(()),
        }
        true
    })
}

/// A section heading inside a page.
pub fn heading(text: impl AsRef<str>) -> TextBlock {
    TextBlock::new()
        .text(text)
        .font_size(TEXT_SUBTITLE)
        .font_weight(FontWeight::SEMI_BOLD)
        .automation_heading_level(AutomationHeadingLevel::Level2)
        .margin(Thickness::new(0.0, GAP_MEDIUM, 0.0, 0.0))
}

/// Horizontal padding of WinUI's text-link button. A link is pulled out by as
/// much, so that its text and not its padding lines up with what is around it.
const LINK_PADDING: f64 = 12.0;

/// A [`heading`] with a link on the same line, at the right edge of the page.
/// Both are centred under the space a heading keeps above it: the link is the
/// taller one, and would otherwise sit higher than the heading.
pub fn heading_with_link(
    text: impl AsRef<str>,
    label: impl Into<String>,
    on_click: Callback<()>,
) -> View {
    Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Auto])
        .column_spacing(GAP_MEDIUM)
        .children((
            heading(text).vertical_alignment(VerticalAlignment::Center),
            column(1).margin(Thickness::new(0.0, GAP_MEDIUM, -LINK_PADDING, 0.0)).content(
                Button::new().style(ButtonStyle::TextLink).on_click(on_click).content(label.into()),
            ),
        ))
        .into()
}

/// Text in the colour of `tone`.
pub fn toned(text: TextBlock, tone: Tone, palette: Palette) -> TextBlock {
    match palette.ink(tone) {
        Some(colour) => text.foreground(colour),
        None => text,
    }
}

/// A filled circle in the colour of `tone`: the app's state indicator.
/// Icons cannot be coloured, a shape can.
pub fn dot(tone: Tone, palette: Palette, size: f64) -> Ellipse {
    Ellipse::new()
        .width(size)
        .height(size)
        .fill(palette.shape(tone))
        .vertical_alignment(VerticalAlignment::Center)
}

/// The surface most content sits on. Finish it with `.content(…)`.
pub fn card() -> Border {
    Border::new()
        .padding(CARD_PADDING)
        .corner_radius(CARD_RADIUS)
        .border_thickness(CARD_BORDER)
        .background(ThemeBrush::CardBackground)
        .border_brush(ThemeBrush::CardStroke)
}

/// The mark around the row the user came to a page for. It is drawn outside
/// the row, which so stays in line with the others.
pub fn frame() -> Border {
    Border::new()
        .margin(-FRAME)
        .border_thickness(FRAME)
        .corner_radius(CARD_RADIUS)
        .border_brush(ThemeBrush::Accent)
}

/// An invisible holder that places a finished view in a grid column.
/// Layout properties belong to builders; a finished view has none.
pub fn column(index: i32) -> Border {
    Border::new().grid_column(index).vertical_alignment(VerticalAlignment::Center)
}

/// `cell` holding `content`, or left empty when there is none. A view has no
/// empty form, so a place that may show nothing is a [`column()`] that has
/// no content.
pub fn filled(cell: Border, content: Option<View>) -> Border {
    match content {
        Some(content) => cell.content(content),
        None => cell,
    }
}

/// A row: `text` on the left, taking what its control leaves, and `control`
/// on the right. For a control that is small enough to stay beside its text
/// in a narrow window too, such as a switch or a button.
pub fn beside(text: impl Into<View>, control: impl Into<View>) -> View {
    beside_optional(text, Some(control.into()))
}

/// Like [`beside`], for a row that may have no control: the second column
/// is then left empty.
pub fn beside_optional(text: impl Into<View>, control: Option<View>) -> View {
    beside_spaced(GAP_LARGE, text, control)
}

/// Like [`beside_optional`], with `gap` between the text and the control: the
/// rows that sit close together in a card keep it tighter than a row of a
/// page does.
pub fn beside_spaced(gap: f64, text: impl Into<View>, control: Option<View>) -> View {
    let cell = filled(column(1), control);
    Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Auto])
        .column_spacing(gap)
        .children((text.into(), cell))
        .into()
}

/// Like [`beside`], but for a control that needs much of the row (a list, a
/// slider, a box): in a `narrow` window it goes under the text. Beside it,
/// the text would get a few letters of width and wrap on every other one.
///
/// Both layouts are a [`Grid`], so that the row is updated in place, and not
/// built again with its controls, when the window crosses the breakpoint.
pub fn beside_or_below(narrow: bool, text: impl Into<View>, control: impl Into<View>) -> View {
    if !narrow {
        return beside(text, control);
    }
    Grid::new()
        .rows([GridLength::Auto, GridLength::Auto])
        .row_spacing(GAP_SMALL)
        .children((
            text.into(),
            Border::new()
                .grid_row(1)
                .horizontal_alignment(HorizontalAlignment::Left)
                .content(control),
        ))
        .into()
}

/// A title with the badges that say where it stands, in a line. In a
/// `narrow` window the badges go under the title instead: in a line, a long
/// title does not wrap but runs on until the edge of its row cuts it off,
/// and the badges with it.
pub fn title_line(narrow: bool, parts: Vec<KeyedView>) -> View {
    let (orientation, spacing) = if narrow {
        (Orientation::Vertical, GAP_TIGHT)
    } else {
        (Orientation::Horizontal, GAP_SMALL)
    };
    StackPanel::new().orientation(orientation).spacing(spacing).keyed_children(parts).into()
}

/// A short state label.
pub fn badge(badge: &Badge, palette: Palette) -> View {
    let text = TextBlock::new()
        .text(badge.text)
        .font_size(TEXT_CAPTION)
        .font_weight(FontWeight::SEMI_BOLD);
    let (outline, outline_brush) = palette.outline();
    Border::new()
        .padding(Thickness::new(GAP_SMALL, BADGE_TOP, GAP_SMALL, BADGE_BOTTOM))
        .corner_radius(BADGE_RADIUS)
        .border_thickness(outline)
        .border_brush(outline_brush)
        .background(palette.wash(badge.tone))
        .horizontal_alignment(HorizontalAlignment::Left)
        .vertical_alignment(VerticalAlignment::Center)
        .content(toned(text, badge.tone, palette))
        .into()
}

/// A message across the page with an optional action on the right.
pub fn banner(tone: Tone, palette: Palette, text: impl AsRef<str>, action: Option<View>) -> View {
    Border::new()
        .padding(Thickness::new(CARD_PADDING, GAP_MEDIUM, CARD_PADDING, GAP_MEDIUM))
        .corner_radius(CARD_RADIUS)
        .border_thickness(CARD_BORDER)
        .border_brush(ThemeBrush::CardStroke)
        .background(palette.wash(tone))
        .content(
            Grid::new()
                .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(GAP_MEDIUM)
                .children((
                    dot(tone, palette, DOT_MEDIUM),
                    body(text).vertical_alignment(VerticalAlignment::Center).grid_column(1),
                    filled(column(2), action),
                )),
        )
        .into()
}

/// A label with its value on the same line, for fact tables.
pub fn fact(label: impl AsRef<str>, value: impl AsRef<str>) -> View {
    Grid::new()
        .columns([GridLength::Pixel(180.0), GridLength::Star(1.0)])
        .column_spacing(GAP_MEDIUM)
        .children((dim(label), body(value).is_text_selection_enabled(true).grid_column(1)))
        .into()
}

/// A left-aligned text link whose label lines up with surrounding text.
pub fn link(label: impl Into<String>, tooltip: impl AsRef<str>, on_click: Callback<()>) -> View {
    Button::new()
        .style(ButtonStyle::TextLink)
        .margin(Thickness::new(-LINK_PADDING, 0.0, 0.0, 0.0))
        .horizontal_alignment(HorizontalAlignment::Left)
        .on_click(on_click)
        .content(label.into())
        .tooltip(tooltip)
}

/// Range and current value for [`slider_with_number_box`].
#[derive(Debug, Clone, Copy)]
pub struct NumericRange {
    /// Minimum allowed value.
    pub min: f64,
    /// Maximum allowed value.
    pub max: f64,
    /// Value currently shown.
    pub value: f64,
}

/// A slider paired with a numeric input box for quick adjustment and exact entry.
///
/// When `range.max <= range.min`, only the numeric box is shown so the slider
/// never has a zero-width range.
pub fn slider_with_number_box(
    range: NumericRange,
    enabled: bool,
    slider_width: Option<f64>,
    box_width: f64,
    (slider_name, box_name): (String, String),
    (on_slider, on_box): (Callback<f64>, Callback<Option<f64>>),
) -> View {
    let number_box = NumberBox::new()
        .minimum(range.min)
        .maximum(range.max)
        .value(range.value)
        .is_enabled(enabled)
        .automation_name(box_name)
        .width(box_width)
        .vertical_alignment(VerticalAlignment::Center)
        .on_value_changed(on_box);

    if range.max <= range.min {
        return number_box.into();
    }

    let slider = Slider::new()
        .minimum(range.min)
        .maximum(range.max)
        .value(range.value)
        .step_frequency(1.0)
        .is_enabled(enabled)
        .automation_name(slider_name)
        .vertical_alignment(VerticalAlignment::Center)
        .on_value_changed(on_slider);

    let slider_col = match slider_width {
        Some(width) => GridLength::Pixel(width),
        None => GridLength::Star(1.0),
    };
    Grid::new()
        .columns([slider_col, GridLength::Pixel(box_width)])
        .column_spacing(GAP_SMALL)
        .children((slider, number_box.grid_column(1)))
        .into()
}

/// A scrolling page: title, one line about it, then its content.
pub fn page(title: &str, subtitle: &str, content: impl IntoIterator<Item = KeyedView>) -> View {
    let title = TextBlock::new()
        .text(title)
        .font_size(TEXT_TITLE)
        .font_weight(FontWeight::SEMI_BOLD)
        .automation_heading_level(AutomationHeadingLevel::Level1);
    let header = StackPanel::new().spacing(GAP_TIGHT).children((title, dim(subtitle)));
    let children = std::iter::once(KeyedView::new("page-header", header)).chain(content);
    ScrollViewer::new()
        .content(
            Border::new()
                .padding(Thickness::new(PAGE_PADDING, GAP_LARGE, PAGE_PADDING, PAGE_PADDING))
                .content(
                    // Stretched up to the maximum, so every page has the same width
                    // whatever its content; on a wide window the column is centred.
                    StackPanel::new()
                        .spacing(GAP_MEDIUM)
                        .max_width(PAGE_MAX_WIDTH)
                        .horizontal_alignment(HorizontalAlignment::Stretch)
                        .keyed_children(children),
                ),
        )
        .into()
}

/// Points a chart's coordinates are counted from before they all restart,
/// so the numbers stay small.
const CHART_REBASE: u64 = 4096;

/// End points of one segment, in the strip's coordinates.
type SegmentEnds = ((f64, f64), (f64, f64));

/// Where a chart's segments go. `slots[k]` is the segment drawn by element
/// `k`, or `None` for an element with nothing to draw (a gap, or a history
/// shorter than the chart). The strip holding them is moved `shift` to the
/// right and is `strip_width` wide.
#[derive(Debug, PartialEq)]
struct ChartLayout {
    slots: Vec<Option<SegmentEnds>>,
    shift: f64,
    strip_width: f64,
}

/// Lays out `values`, the first of which is point number `first`.
///
/// The chart keeps a fixed set of line elements, one per slot, and never
/// adds, removes or reorders them: the segment starting at point `n` is
/// always drawn by slot `n % slots`, at an x that depends only on `n`. When
/// a new point arrives the strip moves one step left and only the slot it
/// reuses changes, instead of every segment moving (one property update
/// per line per refresh was the app's main CPU cost). A change of scale
/// still moves every segment, as it must.
fn chart_layout(
    first: u64,
    values: &[Option<f64>],
    slots: usize,
    (width, height): (f64, f64),
    (floor, ceiling): (Option<f64>, Option<f64>),
) -> ChartLayout {
    let slots = slots.max(2);
    let known = values.iter().flatten();
    let low = known.clone().copied().fold(f64::INFINITY, f64::min);
    let high = known.copied().fold(f64::NEG_INFINITY, f64::max);
    let low = floor.map_or(low, |floor| low.min(floor));
    let high = ceiling.map_or(high, |ceiling| high.max(ceiling));
    // A flat series still needs a scale; draw it through the middle.
    let span = if (high - low).abs() < f64::EPSILON { 1.0 } else { high - low };
    let step = width / (slots - 1) as f64;
    let base = first - first % CHART_REBASE;
    let point = |number: u64, value: f64| {
        let x = (number - base) as f64 * step;
        let y = (height - 1.0) - (value - low) / span * (height - 2.0);
        (x, y)
    };
    let mut layout_slots = vec![None; slots];
    // At most `slots - 1` segments, on consecutive numbers: no two share a slot.
    for (pair, number) in values.windows(2).zip(first..).take(slots - 1) {
        if let (Some(from), Some(to)) = (pair[0], pair[1]) {
            layout_slots[(number % slots as u64) as usize] =
                Some((point(number, from), point(number + 1, to)));
        }
    }
    // New values enter on the right, so a short history is right-aligned.
    let offset = slots.saturating_sub(values.len()) as f64;
    let shift = (offset - (first - base) as f64) * step;
    // The strip reaches the chart's right edge. With no values the shift is
    // past that edge; WinUI refuses a negative width, and nothing is drawn.
    ChartLayout { slots: layout_slots, shift, strip_width: (width - shift).max(0.0) }
}

/// A small line chart of recent values, oldest on the left; `first` is the
/// number of the first value (see [`crate::model::Trends::numbered_chart_points`]).
/// Gaps (failed readings) are left open. `floor` and `ceiling` widen the
/// scale so that a nearly flat series does not look dramatic.
pub fn sparkline(
    (first, values): (u64, &[Option<f64>]),
    slots: usize,
    (width, height): (f64, f64),
    scale: (Option<f64>, Option<f64>),
    colour: Brush,
) -> View {
    let layout = chart_layout(first, values, slots, (width, height), scale);
    // The lines are children by position: the toolkit matches a canvas's
    // children that way, and the slots are always in the same order.
    let lines = layout.slots.into_iter().map(|segment| {
        let line = Line::new().stroke(colour).stroke_thickness(1.5);
        // An unused slot keeps its element, invisible, so the set of
        // elements never changes.
        let line = match segment {
            Some(((x1, y1), (x2, y2))) => line.x1(x1).y1(y1).x2(x2).y2(y2),
            None => line.opacity(0.0),
        };
        View::from(line)
    });
    // The strip's right edge is always the chart's right edge, so it is
    // right-aligned and only its width changes; moving it by margin left
    // lines that did not change drawn in the wrong place.
    let strip = Canvas::new()
        .width(layout.strip_width)
        .height(height)
        .horizontal_alignment(HorizontalAlignment::Right)
        .children(lines.collect::<Vec<View>>());
    Grid::new().width(width).height(height).children((strip,)).into()
}

/// Size of the dots on a curve's points.
const CURVE_DOT: f64 = 8.0;
/// Opacity of the grid lines: quieter than the data.
const CHART_GRID: f64 = 0.18;
/// Opacity of the marker line at the current temperature on a curve.
const CHART_MARKER: f64 = 0.6;

/// A fan curve as a line chart: the points joined, a faint grid at 0, 50
/// and 100 %, and a vertical line at the current temperature. `followed`
/// says whether the service acts on the curve; one that it does not is drawn
/// at half strength, so it reads as a preview and not as a state.
///
/// Everything is the one series colour (the curve) on the text colour at low
/// opacity (the grid), so it holds in light, dark and contrast themes alike.
pub fn curve_chart(
    shape: &CurveShape,
    (width, height): (f64, f64),
    colour: Brush,
    followed: bool,
) -> View {
    let strength = if followed { 1.0 } else { 0.5 };
    // A canvas's children are matched by position (it has no keyed form), so
    // the grid, the marker, the segments and the dots keep that order.
    let mut parts: Vec<View> = Vec::new();
    for y in &shape.grid {
        let line = Line::new()
            .x1(0.0)
            .y1(*y)
            .x2(width)
            .y2(*y)
            .stroke(ThemeBrush::PrimaryText)
            .stroke_thickness(1.0)
            .opacity(CHART_GRID);
        parts.push(line.into());
    }
    if let Some(x) = shape.marker {
        let line = Line::new()
            .x1(x)
            .y1(0.0)
            .x2(x)
            .y2(height)
            .stroke(ThemeBrush::PrimaryText)
            .stroke_thickness(1.0)
            .opacity(CHART_MARKER);
        parts.push(line.into());
    }
    for pair in shape.points.windows(2) {
        let ((x1, y1), (x2, y2)) = (pair[0], pair[1]);
        let line = Line::new()
            .x1(x1)
            .y1(y1)
            .x2(x2)
            .y2(y2)
            .stroke(colour)
            .stroke_thickness(2.0)
            .opacity(strength);
        parts.push(line.into());
    }
    for (x, y) in &shape.points {
        let dot = Ellipse::new()
            .width(CURVE_DOT)
            .height(CURVE_DOT)
            .fill(colour)
            .canvas_left(x - CURVE_DOT / 2.0)
            .canvas_top(y - CURVE_DOT / 2.0)
            .opacity(strength);
        parts.push(dot.into());
    }
    Canvas::new().width(width).height(height).children(parts).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TONES: [Tone; 4] = [Tone::Neutral, Tone::Good, Tone::Caution, Tone::Bad];

    #[test]
    fn a_check_box_has_its_label_as_text_and_as_name() {
        let on_changed = Callback::new(|_: Option<bool>| {});
        let expected: View = CheckBox::new()
            .is_checked(true)
            .is_enabled(false)
            .on_is_checked_changed(on_changed.clone())
            .automation_name("Keep these settings")
            .min_width(0.0)
            .content("Keep these settings")
            .into();
        assert_eq!(
            View::from(check_box("Keep these settings", true, false, on_changed.clone())),
            expected,
            "(check box): expected the label as text and name, the state and the callback as given"
        );
        assert_ne!(
            View::from(check_box("Sync the clock after applying", true, false, on_changed)),
            expected,
            "(check box): expected another label to make another box"
        );
    }

    /// Regression test: the link of Home's "Right now" sat 7 px above its
    /// heading and ended 11 px inside the cards under it.
    #[test]
    fn a_heading_and_its_link_share_a_line_and_the_link_ends_at_the_page_edge() {
        let on_click = Callback::new(|()| {});
        let expected: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(12.0)
            .children((
                heading("Right now").vertical_alignment(VerticalAlignment::Center),
                Border::new()
                    .grid_column(1)
                    .vertical_alignment(VerticalAlignment::Center)
                    // The space a heading has above it, and the link's padding.
                    .margin(Thickness::new(0.0, 12.0, -12.0, 0.0))
                    .content(
                        Button::new()
                            .style(ButtonStyle::TextLink)
                            .on_click(on_click.clone())
                            .content("All sensors"),
                    ),
            ))
            .into();
        assert_eq!(
            heading_with_link("Right now", "All sensors", on_click),
            expected,
            "(heading with a link): expected both centred under the heading's top space"
        );
    }

    #[test]
    fn a_frame_takes_no_room_from_its_row() {
        let expected: View = Border::new()
            .margin(-2.0)
            .border_thickness(2.0)
            .corner_radius(8.0)
            .border_brush(ThemeBrush::Accent)
            .into();
        assert_eq!(
            View::from(frame()),
            expected,
            "(frame): expected a margin that takes its thickness back"
        );
    }

    /// The x range on screen of the segment drawn by `slot`.
    fn on_screen(layout: &ChartLayout, slot: usize) -> (f64, f64) {
        let ((x1, _), (x2, _)) = layout.slots[slot].expect("slot draws a segment");
        (x1 + layout.shift, x2 + layout.shift)
    }

    #[test]
    fn a_new_point_changes_one_slot_and_moves_the_strip_one_step() {
        let scale = (Some(0.0), Some(100.0));
        let (size, slots) = ((20.0, 10.0), 3);
        let before = chart_layout(0, &[Some(10.0), Some(20.0), Some(30.0)], slots, size, scale);
        let after = chart_layout(1, &[Some(20.0), Some(30.0), Some(40.0)], slots, size, scale);
        let changed: Vec<usize> =
            (0..slots).filter(|&slot| before.slots[slot] != after.slots[slot]).collect();
        // One slot is always free: the leaving segment's slot empties and
        // the new segment takes the free one. Two lines change, however long
        // the chart.
        assert_eq!(changed, [0, 2], "(changed slots): expected the leaving and the new one");
        assert_eq!(
            on_screen(&before, 1),
            (10.0, 20.0),
            "(segment 1 before): expected the right edge"
        );
        assert_eq!(on_screen(&after, 1), (0.0, 10.0), "(segment 1 after): expected one step left");
        assert_eq!(
            on_screen(&after, 2 % slots),
            (10.0, 20.0),
            "(segment 2): expected the right edge"
        );
    }

    #[test]
    fn a_short_history_is_right_aligned_and_gaps_leave_their_slot_empty() {
        let values = [Some(1.0), None, Some(3.0), Some(4.0)];
        let layout = chart_layout(0, &values, 6, (50.0, 10.0), (None, None));
        let drawn: Vec<usize> = (0..6).filter(|&slot| layout.slots[slot].is_some()).collect();
        assert_eq!(drawn, [2], "(drawn slots): expected only 3 → 4, around the failed reading");
        assert_eq!(on_screen(&layout, 2), (40.0, 50.0), "(last segment): expected the right edge");
    }

    #[test]
    fn the_strip_always_reaches_the_right_edge_and_is_never_negative() {
        let values = vec![Some(1.0); 30];
        for first in [0, 1, 29, CHART_REBASE - 1, CHART_REBASE + 3] {
            let layout = chart_layout(first, &values, 30, (180.0, 28.0), (None, None));
            let right_edge = layout.shift + layout.strip_width;
            assert!(
                (right_edge - 180.0).abs() < 1e-9,
                "(strip right edge at point {first}): expected 180 | received: {right_edge}"
            );
        }
        let empty = chart_layout(0, &[], 30, (180.0, 28.0), (None, None));
        assert!(empty.slots.iter().all(Option::is_none));
        assert_eq!(empty.strip_width, 0.0, "(strip width with no values): expected 0");
    }

    #[test]
    fn coordinates_restart_every_few_thousand_points() {
        let first = CHART_REBASE * 3 + 1;
        let layout = chart_layout(first, &[Some(1.0), Some(2.0)], 2, (10.0, 10.0), (None, None));
        let slot = (first % 2) as usize;
        let ((x1, _), _) = layout.slots[slot].unwrap();
        assert_eq!(x1, 10.0, "(x of point {first}): expected 1 step past the rebase");
        assert_eq!(on_screen(&layout, slot), (0.0, 10.0));
    }

    #[test]
    fn states_have_their_own_colours_in_both_schemes() {
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let palette = Palette::new(scheme, false);
            let neutral = palette.ink(Tone::Neutral);
            assert_eq!(
                neutral, None,
                "(ink of Neutral, {scheme:?}): expected none, so the text keeps the system colour | received: {neutral:?}"
            );
            let inks: Vec<_> = TONES[1..].iter().map(|&tone| palette.ink(tone)).collect();
            assert!(
                inks.iter().all(|ink| matches!(ink, Some(Brush::Solid(_)))),
                "(inks of the other tones, {scheme:?}): expected a solid colour each | received: {inks:?}"
            );
            assert!(
                inks[0] != inks[1] && inks[1] != inks[2] && inks[0] != inks[2],
                "(inks of the other tones, {scheme:?}): expected three different colours | received: {inks:?}"
            );
            let outline = palette.outline().0;
            assert_eq!(
                outline, 0.0,
                "(badge outline, {scheme:?}): expected none outside a contrast theme | received: {outline}"
            );
        }
        let (light, dark) = (
            Palette::new(ColorScheme::Light, false).chart(),
            Palette::new(ColorScheme::Dark, false).chart(),
        );
        assert_ne!(
            light, dark,
            "(chart colour): expected light and dark to differ | received: {light:?} for both"
        );
    }

    #[test]
    fn text_and_wash_of_a_tone_are_made_of_the_same_colour() {
        // (tone, dark, red, green, blue): Windows' system state colours.
        let colours = [
            (Tone::Neutral, true, 0xFF, 0xFF, 0xFF),
            (Tone::Neutral, false, 0x00, 0x00, 0x00),
            (Tone::Good, true, 0x6C, 0xCB, 0x5F),
            (Tone::Good, false, 0x0F, 0x7B, 0x0F),
            (Tone::Caution, true, 0xFC, 0xE1, 0x00),
            (Tone::Caution, false, 0x9D, 0x5D, 0x00),
            (Tone::Bad, true, 0xFF, 0x99, 0xA4),
            (Tone::Bad, false, 0xC4, 0x2B, 0x1C),
        ];
        for (tone, dark, red, green, blue) in colours {
            assert_eq!(
                tone_rgb(tone, dark),
                (red, green, blue),
                "(colour of {tone:?}, dark: {dark})"
            );
            let scheme = if dark { ColorScheme::Dark } else { ColorScheme::Light };
            let palette = Palette::new(scheme, false);
            let alpha = if tone == Tone::Neutral { 0x14 } else { 0x26 };
            assert_eq!(
                palette.wash(tone),
                Color::argb(alpha, red, green, blue).into(),
                "(wash of {tone:?}, dark: {dark})"
            );
            let ink = (tone != Tone::Neutral).then(|| Color::rgb(red, green, blue).into());
            assert_eq!(palette.ink(tone), ink, "(ink of {tone:?}, dark: {dark})");
        }
    }

    /// A curve chart written out part by part, with the numbers spelled out
    /// (grid at 0.18, marker at 0.6, segments 2 px thick, dots 8 px): a
    /// canvas's children have no keys, so the order is part of what is
    /// drawn, and a segment drawn over a dot would hide it.
    fn expected_curve(
        shape: &CurveShape,
        (width, height): (f64, f64),
        colour: Brush,
        strength: f64,
    ) -> View {
        let mut parts: Vec<View> = Vec::new();
        for y in &shape.grid {
            parts.push(
                Line::new()
                    .x1(0.0)
                    .y1(*y)
                    .x2(width)
                    .y2(*y)
                    .stroke(ThemeBrush::PrimaryText)
                    .stroke_thickness(1.0)
                    .opacity(0.18)
                    .into(),
            );
        }
        if let Some(x) = shape.marker {
            parts.push(
                Line::new()
                    .x1(x)
                    .y1(0.0)
                    .x2(x)
                    .y2(height)
                    .stroke(ThemeBrush::PrimaryText)
                    .stroke_thickness(1.0)
                    .opacity(0.6)
                    .into(),
            );
        }
        for pair in shape.points.windows(2) {
            let ((x1, y1), (x2, y2)) = (pair[0], pair[1]);
            parts.push(
                Line::new()
                    .x1(x1)
                    .y1(y1)
                    .x2(x2)
                    .y2(y2)
                    .stroke(colour)
                    .stroke_thickness(2.0)
                    .opacity(strength)
                    .into(),
            );
        }
        for (x, y) in &shape.points {
            parts.push(
                Ellipse::new()
                    .width(8.0)
                    .height(8.0)
                    .fill(colour)
                    .canvas_left(x - 4.0)
                    .canvas_top(y - 4.0)
                    .opacity(strength)
                    .into(),
            );
        }
        Canvas::new().width(width).height(height).children(parts).into()
    }

    #[test]
    fn a_curve_chart_draws_its_grid_its_marker_its_segments_and_its_points() {
        let shape = |points: Vec<(f64, f64)>, marker| CurveShape {
            points,
            grid: [95.0, 50.0, 5.0],
            marker,
            domain: (20.0, 100.0),
        };
        let colour = Palette::new(ColorScheme::Dark, false).chart();
        let size = (280.0, 100.0);
        // (points, marker, followed, strength of the curve)
        for (points, marker, followed, strength) in [
            (vec![(5.0, 90.0), (100.0, 50.0), (270.0, 5.0)], Some(120.0), true, 1.0),
            (vec![(5.0, 90.0)], None, false, 0.5),
            (Vec::new(), Some(10.0), true, 1.0),
        ] {
            let shape = shape(points.clone(), marker);
            let received = curve_chart(&shape, size, colour, followed);
            assert_eq!(
                received,
                expected_curve(&shape, size, colour, strength),
                "(chart of {points:?}, followed {followed}): expected the grid, the marker, the segments and then the points, in that order | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_curve_that_is_not_followed_is_drawn_at_half_strength() {
        let points = vec![(5.0, 90.0), (270.0, 5.0)];
        let shape =
            CurveShape { points, grid: [95.0, 50.0, 5.0], marker: None, domain: (20.0, 100.0) };
        let colour = Palette::new(ColorScheme::Dark, false).chart();
        let followed = curve_chart(&shape, (280.0, 100.0), colour, true);
        let preview = curve_chart(&shape, (280.0, 100.0), colour, false);
        assert_ne!(followed, preview, "(followed and preview): expected two different drawings");
        assert_eq!(
            followed,
            curve_chart(&shape, (280.0, 100.0), colour, true),
            "(the same curve twice): expected equal drawings"
        );
    }

    #[test]
    fn a_contrast_theme_gets_the_system_colours_only() {
        let text = Brush::from(ThemeBrush::PrimaryText);
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let palette = Palette::new(scheme, true);
            for tone in TONES {
                assert_eq!(palette.ink(tone), None, "(ink of {tone:?}): expected the system text");
                assert_eq!(palette.shape(tone), text, "(shape of {tone:?})");
                assert_eq!(
                    palette.wash(tone),
                    Brush::Solid(Color::transparent()),
                    "(wash of {tone:?}): expected a transparent fill in a contrast theme"
                );
            }
            assert_eq!(palette.chart(), text);
            // Without a wash a badge needs a line around it to read as one.
            assert_eq!(palette.outline(), (1.0, text));
        }
    }

    /// A title and a control, as a page would hand them to a row.
    fn row_parts() -> (View, View) {
        (TextBlock::new().text("Title").into(), TextBlock::new().text("Control").into())
    }

    #[test]
    fn a_row_has_its_text_on_the_left_and_its_control_on_the_right() {
        let (text, control) = row_parts();
        // The grid every row of the app was written out as before the helper.
        let expected: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(GAP_LARGE)
            .children((text.clone(), column(1).content(control.clone())))
            .into();
        assert_eq!(beside(text, control), expected, "(row): expected text | control");
    }

    #[test]
    fn a_row_spaced_by_a_gap_is_the_row_with_that_gap_and_may_have_no_control() {
        let (text, control) = row_parts();
        let expected: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(GAP_MEDIUM)
            .children((text.clone(), column(1).content(control.clone())))
            .into();
        assert_eq!(
            beside_spaced(GAP_MEDIUM, text.clone(), Some(control.clone())),
            expected,
            "(row spaced by GAP_MEDIUM): expected the row with a gap of 12"
        );
        assert_eq!(
            beside_spaced(GAP_LARGE, text.clone(), Some(control.clone())),
            beside(text.clone(), control),
            "(row spaced by GAP_LARGE): expected the usual row"
        );
        let alone: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(GAP_MEDIUM)
            .children((text.clone(), column(1)))
            .into();
        assert_eq!(
            beside_spaced(GAP_MEDIUM, text, None),
            alone,
            "(row with no control): expected an empty second column"
        );
    }

    #[test]
    fn a_wide_window_keeps_a_wide_control_beside_its_text() {
        let (text, control) = row_parts();
        assert_eq!(
            beside_or_below(false, text.clone(), control.clone()),
            beside(text, control),
            "(wide window): expected the control beside its text"
        );
    }

    #[test]
    fn a_narrow_window_puts_a_wide_control_under_its_text() {
        let (text, control) = row_parts();
        let narrow = beside_or_below(true, text.clone(), control.clone());
        assert_ne!(
            narrow,
            beside(text.clone(), control.clone()),
            "(narrow window): expected the control to leave the column beside the text"
        );
        let expected: View = Grid::new()
            .rows([GridLength::Auto, GridLength::Auto])
            .row_spacing(GAP_SMALL)
            .children((
                text,
                Border::new()
                    .grid_row(1)
                    .horizontal_alignment(HorizontalAlignment::Left)
                    .content(control),
            ))
            .into();
        assert_eq!(narrow, expected, "(narrow window): expected text over control");
    }

    /// A title and one badge, as a row would build its title line.
    fn title_parts() -> Vec<KeyedView> {
        vec![
            KeyedView::new("title", TextBlock::new().text("Block apps from running")),
            KeyedView::new("badge", TextBlock::new().text("Applied")),
        ]
    }

    #[test]
    fn a_title_line_has_the_badges_after_the_title_in_a_wide_window() {
        // The line every row had before the narrow window got its own.
        let expected: View = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(GAP_SMALL)
            .keyed_children(title_parts())
            .into();
        assert_eq!(
            title_line(false, title_parts()),
            expected,
            "(wide window): expected title and badges side by side"
        );
    }

    #[test]
    fn a_title_line_stacks_the_badges_under_the_title_in_a_narrow_window() {
        let expected: View = StackPanel::new()
            .orientation(Orientation::Vertical)
            .spacing(GAP_TIGHT)
            .keyed_children(title_parts())
            .into();
        assert_eq!(
            title_line(true, title_parts()),
            expected,
            "(narrow window): expected the badges under the title, which then wraps"
        );
    }

    #[test]
    fn a_range_with_room_gets_a_slider_beside_its_number_box() {
        let (on_slider, on_box) = (Callback::new(|_: f64| {}), Callback::new(|_: Option<f64>| {}));
        let view = slider_with_number_box(
            NumericRange { min: -50.0, max: 50.0, value: 0.0 },
            true,
            Some(200.0),
            104.0,
            ("Power limit slider".into(), "Power limit".into()),
            (on_slider.clone(), on_box.clone()),
        );
        let slider = Slider::new()
            .minimum(-50.0)
            .maximum(50.0)
            .value(0.0)
            .step_frequency(1.0)
            .is_enabled(true)
            .automation_name("Power limit slider")
            .vertical_alignment(VerticalAlignment::Center)
            .on_value_changed(on_slider);
        let number_box = NumberBox::new()
            .minimum(-50.0)
            .maximum(50.0)
            .value(0.0)
            .is_enabled(true)
            .automation_name("Power limit")
            .width(104.0)
            .vertical_alignment(VerticalAlignment::Center)
            .on_value_changed(on_box);
        let expected: View = Grid::new()
            .columns([GridLength::Pixel(200.0), GridLength::Pixel(104.0)])
            .column_spacing(GAP_SMALL)
            .children((slider, number_box.grid_column(1)))
            .into();
        assert_eq!(view, expected, "(range -50..50): expected a slider and a number box");
    }

    #[test]
    fn a_slider_without_a_width_takes_the_space_the_number_box_leaves() {
        let (on_slider, on_box) = (Callback::new(|_: f64| {}), Callback::new(|_: Option<f64>| {}));
        let view = slider_with_number_box(
            NumericRange { min: 0.0, max: 10.0, value: 5.0 },
            true,
            None,
            96.0,
            ("Slider".into(), "Box".into()),
            (on_slider.clone(), on_box.clone()),
        );
        let slider = Slider::new()
            .minimum(0.0)
            .maximum(10.0)
            .value(5.0)
            .step_frequency(1.0)
            .is_enabled(true)
            .automation_name("Slider")
            .vertical_alignment(VerticalAlignment::Center)
            .on_value_changed(on_slider);
        let number_box = NumberBox::new()
            .minimum(0.0)
            .maximum(10.0)
            .value(5.0)
            .is_enabled(true)
            .automation_name("Box")
            .width(96.0)
            .vertical_alignment(VerticalAlignment::Center)
            .on_value_changed(on_box);
        let expected: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Pixel(96.0)])
            .column_spacing(GAP_SMALL)
            .children((slider, number_box.grid_column(1)))
            .into();
        assert_eq!(
            view, expected,
            "(slider with no width): expected the slider in a Star(1.0) column, then the box in Pixel(96.0)"
        );
    }

    #[test]
    fn a_range_with_no_room_gets_only_the_number_box() {
        let on_box = Callback::new(|_: Option<f64>| {});
        let view = slider_with_number_box(
            NumericRange { min: 100.0, max: 100.0, value: 100.0 },
            false,
            None,
            96.0,
            ("Fixed slider".into(), "Fixed".into()),
            (Callback::new(|_: f64| {}), on_box.clone()),
        );
        let expected: View = NumberBox::new()
            .minimum(100.0)
            .maximum(100.0)
            .value(100.0)
            .is_enabled(false)
            .automation_name("Fixed")
            .width(96.0)
            .vertical_alignment(VerticalAlignment::Center)
            .on_value_changed(on_box)
            .into();
        assert_eq!(view, expected, "(range 100..100): expected the number box alone");
    }
}
