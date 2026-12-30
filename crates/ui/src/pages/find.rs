//! What the find box of the title bar shows while something is typed in it:
//! the pages, settings and checks that match, in place of the page.

use syspilot_proto::catalog::Category;
use syspilot_text::{Language, Text};
use windows_reactor::*;

use super::tweaks;
use crate::app::{App, Message, Page, Press};
use crate::keys;
use crate::model::{self, ViewLevel};
use crate::widgets::{self, GAP_TIGHT};

/// Width of the find box.
pub const BOX_WIDTH: f64 = 260.0;

/// The most entries listed. One letter matches most of the catalog, and every
/// row has a switch and details to build.
const MAX_ROWS: usize = 30;

fn hint(language: Language) -> &'static str {
    language.pick(Text {
        en: "Find a setting",
        pt_br: "Localizar uma configuração",
        es: "Buscar una configuración",
        fr: "Rechercher un paramètre",
    })
}

/// The find box. Escape empties it, which brings the page back.
pub fn find_box(app: &App, context: &ViewContext<App>) -> Border {
    widgets::with_keys(
        TextBox::new()
            .text(app.find.clone())
            .placeholder_text(hint(app.language))
            .automation_name(hint(app.language))
            .on_text_changed(widgets::on_text(context, Message::Find))
            .element_ref(&app.find_box)
            .width(BOX_WIDTH),
        widgets::on_enter_escape(
            context,
            keys::filter(&app.find),
            Message::Find(app.find.clone()),
            Message::Find(String::new()),
        ),
    )
}

/// The pages whose name, or what is said under it, has the words of `find`.
fn pages(level: ViewLevel, find: &str, language: Language) -> Vec<(Page, &'static str)> {
    let blurb = |page| match page {
        Page::Tweaks(category) => model::category_blurb(category, language),
        Page::Performance => model::category_blurb(Category::Performance, language),
        Page::Power => model::category_blurb(Category::Power, language),
        Page::Region => model::category_blurb(Category::Region, language),
        _ => "",
    };
    Page::ALL
        .into_iter()
        .filter(|page| page.exists_at(level))
        .map(|page| (page, blurb(page)))
        .filter(|(page, blurb)| model::has_words(&[page.label(language), blurb], find))
        .collect()
}

fn page_card(app: &App, page: Page, blurb: &str, context: &ViewContext<App>) -> View {
    let label = page.label(app.language);
    let mut text = vec![KeyedView::new("name", widgets::strong(label))];
    if !blurb.is_empty() {
        text.push(KeyedView::new("blurb", widgets::dim(blurb)));
    }
    let open = Button::new()
        .on_click(app.press(Press::Go(page), context))
        .content(model::open_page(label, app.language));
    widgets::card()
        .content(widgets::beside(StackPanel::new().spacing(GAP_TIGHT).keyed_children(text), open))
        .into()
}

fn more_text(more: usize, language: Language) -> String {
    match language {
        Language::English => format!("{more} more match. Type another word to narrow them down."),
        Language::PortugueseBrazil => {
            format!("Mais {more} correspondem. Digite outra palavra para refinar.")
        }
        Language::Spanish => format!("Coinciden {more} más. Escribe otra palabra para acotar."),
        Language::French => {
            format!("{more} autres correspondent. Saisissez un autre mot pour affiner.")
        }
    }
}

/// The results, laid out as a page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let (language, level) = (app.language, app.level());
    let find = app.find.trim();
    let mut content: Vec<KeyedView> = pages(level, find, language)
        .into_iter()
        .map(|(page, blurb)| KeyedView::new(page.tag(), page_card(app, page, blurb, context)))
        .collect();
    let (mut matching, mut hidden) = (0, 0);
    for category in Category::ALL {
        let rows = model::tweak_rows(&app.snapshot, category, level, find, language);
        hidden += model::hidden_count(&app.snapshot, category, level, find, language);
        let room = MAX_ROWS.saturating_sub(matching);
        matching += rows.len();
        if !rows.is_empty() && room > 0 {
            let name = Page::for_category(category).label(language);
            content.push(KeyedView::new(format!("in-{name}"), widgets::heading(name)));
            content.extend(rows.iter().take(room).map(|row| tweaks::row(app, row, context)));
        }
    }
    if content.is_empty() {
        let nothing = language.pick(Text {
            en: "No page or setting matches.",
            pt_br: "Nenhuma página ou configuração corresponde.",
            es: "No coincide ninguna página ni configuración.",
            fr: "Aucune page ni aucun paramètre ne correspond.",
        });
        content.push(KeyedView::new("nothing", widgets::dim(nothing)));
    }
    if matching > MAX_ROWS {
        let more = more_text(matching - MAX_ROWS, language);
        content.push(KeyedView::new("more", widgets::dim(more)));
    }
    if hidden > 0 {
        content.push(KeyedView::new("hidden", tweaks::hidden_line(app, hidden, true, context)));
    }
    let title = match language {
        Language::English => format!("Results for \"{find}\""),
        Language::PortugueseBrazil => format!("Resultados para \"{find}\""),
        Language::Spanish => format!("Resultados de \"{find}\""),
        Language::French => format!("Résultats pour «\u{a0}{find}\u{a0}»"),
    };
    let subtitle = language.pick(Text {
        en: "From every page. Press Esc in the box to go back.",
        pt_br: "De todas as páginas. Pressione Esc na caixa para voltar.",
        es: "De todas las páginas. Presiona Esc en el cuadro para volver.",
        fr: "Dans toutes les pages. Appuyez sur Échap dans la zone pour revenir.",
    });
    widgets::page(&title, subtitle, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(level: ViewLevel, find: &str) -> Vec<Page> {
        pages(level, find, Language::English).into_iter().map(|(page, _)| page).collect()
    }

    #[test]
    fn a_page_is_found_by_its_name_or_by_what_it_is_about() {
        let advanced = ViewLevel::Advanced;
        assert_eq!(found(advanced, "fans"), [Page::Fans]);
        assert_eq!(found(advanced, "hibernation"), [Page::Power], "(a word of its description)");
        assert_eq!(found(advanced, "no such page"), []);
        assert_eq!(found(ViewLevel::Simple, "fans"), [], "(a page the level doesn't have)");
    }

    #[test]
    fn the_rest_of_a_long_list_is_counted() {
        assert_eq!(
            more_text(12, Language::English),
            "12 more match. Type another word to narrow them down."
        );
    }
}
