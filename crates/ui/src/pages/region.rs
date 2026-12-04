//! Time and language: the time zone and the clock, the user's languages,
//! keyboards and formats, and the region tweaks (clock and spelling).

use std::rc::Rc;

use syspilot_proto::catalog::Category;
use syspilot_proto::region::{Language, RegionConfig, RegionStatus, UserRegionStatus};
use syspilot_text::{Language as UiLanguage, Text};
use windows_reactor::*;

use crate::app::{Action, App, Message, RegionInput};
use crate::model::region::{self as region_model, LanguageEdit, LoadedChoices, Names};
use crate::model::{self, Tone};
use crate::pages::settings::{setting, setting_with_wide_control};
use crate::pages::tweaks::{self, switch};
use crate::widgets::{self, GAP_SMALL, GAP_TIGHT};

/// Width of a list, so that the lists of the page line up.
const LIST_WIDTH: f64 = 300.0;

fn input(input: RegionInput) -> Message {
    Message::Region(input)
}

/// A list named `name` for screen readers.
fn list(items: &Names, selected: Option<usize>, name: &str, enabled: bool) -> ComboBox {
    ComboBox::new()
        .items_source(items.iter().cloned())
        .selected_index(selected)
        .is_enabled(enabled)
        .automation_name(name)
        .width(LIST_WIDTH)
}

/// "Keep these settings" and "Sync the clock after applying", or for
/// someone who can't read the profile, who can choose.
fn keep(app: &App, config: Option<&RegionConfig>, context: &ViewContext<App>) -> View {
    let language = app.language;
    let detail = widgets::dim(region_model::keep_detail(config, language));
    let Some(config) = config else { return widgets::card().content(detail).into() };
    let kept = app.standing(region_model::KEEP_SWITCH, config.enforce);
    let sync = app.standing(region_model::SYNC_SWITCH, config.sync_clock);
    widgets::card().content(
        StackPanel::new().spacing(GAP_TIGHT).children((
            widgets::check_box(
                language.pick(Text {
                    en: "Keep these settings",
                    pt_br: "Manter estas configurações",
                    es: "Mantener esta configuración",
                    fr: "Conserver ces paramètres",
                }),
                kept,
                app.can_change(),
                widgets::on_checked(context, |on| input(RegionInput::Keep(on))),
            ),
            detail,
            widgets::check_box(
                language.pick(Text {
                    en: "Sync the clock after applying",
                    pt_br: "Sincronizar o relógio após aplicar",
                    es: "Sincronizar el reloj después de aplicar",
                    fr: "Synchroniser l'horloge après l'application des paramètres",
                }),
                sync,
                app.can_change(),
                widgets::on_checked(context, |on| input(RegionInput::SyncAfterApplying(on))),
            ),
            widgets::dim(language.pick(Text {
                en: "Syncs the clock with the internet after each change here, when Windows starts, when the PC wakes up, and when settings are put back. This fixes a clock that another operating system or a BIOS reset left wrong.",
                pt_br: "Sincroniza o relógio com a internet após cada alteração aqui, quando o Windows inicia, quando o PC sai da suspensão e quando as configurações são restauradas. Isso corrige um relógio desajustado por outro sistema operacional ou por uma redefinição da BIOS.",
                es: "Sincroniza el reloj con internet después de cada cambio aquí, cuando se inicia Windows, cuando el PC se reactiva y cuando se restaura la configuración. Esto corrige un reloj que otro sistema operativo o un restablecimiento de la BIOS dejó mal.",
                fr: "Synchronise l'horloge avec Internet après chaque modification faite ici, au démarrage de Windows, à la sortie de veille du PC et quand les paramètres sont rétablis. Cela corrige une horloge qu'un autre système d'exploitation ou une réinitialisation du BIOS a déréglée.",
            })),
        )),
    ).into()
}

/// A switch of the page, or "Unknown" for one the service couldn't read.
fn region_switch(
    app: &App,
    title: &str,
    detail: &str,
    key: &str,
    reported: Option<bool>,
    on_toggled: Callback<bool>,
) -> View {
    let control: View = match reported {
        Some(reported) => {
            let on = app.standing(key, reported);
            switch(title, on, app.can_change(), app.language, on_toggled)
        }
        None => widgets::dim(model::unknown(app.language)).into(),
    };
    setting(title, detail, control)
}

/// The time zone, whether Windows sets it and the time, and the clock.
fn date_and_time(app: &App, region: &RegionStatus, context: &ViewContext<App>) -> Vec<KeyedView> {
    let language = app.language;
    let auto_zone = app
        .pending
        .get(region_model::AUTO_TIME_ZONE_SWITCH)
        .copied()
        .or(region.auto_time_zone)
        .unwrap_or(false);
    let time_zone_label = language.pick(Text {
        en: "Time zone",
        pt_br: "Fuso horário",
        es: "Zona horaria",
        fr: "Fuseau horaire",
    });
    let zone: View = match &app.region_choices {
        Some(choices) => list(
            &choices.time_zone_list,
            region_model::time_zone_index(choices, region),
            time_zone_label,
            app.can_change() && !auto_zone,
        )
        .on_selection_changed(context.callback(|index| input(RegionInput::TimeZone(index))))
        .into(),
        None => {
            widgets::strong(region.time_zone.as_deref().unwrap_or(model::unknown(language))).into()
        }
    };
    let zone_detail = if auto_zone {
        language.pick(Text {
            en: "Windows sets it from where the PC is. Turn that off to pick one.",
            pt_br: "O Windows define o fuso pela localização do PC. Desative isso para escolher um.",
            es: "Windows la establece según dónde está el PC. Desactívalo para elegir una.",
            fr: "Windows le définit d'après l'emplacement du PC. Désactivez cette option pour en choisir un.",
        })
    } else {
        language.pick(Text {
            en: "The zone the clock shows the time of.",
            pt_br: "O fuso horário exibido pelo relógio.",
            es: "La zona cuya hora muestra el reloj.",
            fr: "Le fuseau dont l'horloge affiche l'heure.",
        })
    };
    let now = model::unix_now();
    let mut clock_text = vec![
        KeyedView::new(
            "title",
            widgets::strong(language.pick(Text {
                en: "Sync the clock",
                pt_br: "Sincronizar o relógio",
                es: "Sincronizar el reloj",
                fr: "Synchroniser l'horloge",
            })),
        ),
        KeyedView::new(
            "detail",
            widgets::dim(region_model::clock_text(&region.clock, now, language)),
        ),
    ];
    if let Some(failure) = &region.clock.problem {
        let problem = region_model::clock_problem_text(failure, language);
        let caution = widgets::toned(widgets::body(problem), Tone::Caution, app.palette);
        clock_text.push(KeyedView::new("problem", caution));
    }
    let sync_now = app.snapshot.elevated.then(|| {
        Button::new()
            .is_enabled(app.can_change() && !region.clock.syncing)
            .on_click(context.message(input(RegionInput::SyncNow)))
            .content(language.pick(Text {
                en: "Sync now",
                pt_br: "Sincronizar agora",
                es: "Sincronizar ahora",
                fr: "Synchroniser maintenant",
            }))
            .into()
    });
    vec![
        KeyedView::new(
            "time-heading",
            widgets::heading(language.pick(Text {
                en: "Date and time",
                pt_br: "Data e hora",
                es: "Fecha y hora",
                fr: "Date et heure",
            })),
        ),
        KeyedView::new(
            "auto-time-zone",
            region_switch(
                app,
                language.pick(Text {
                    en: "Set the time zone automatically",
                    pt_br: "Definir o fuso horário automaticamente",
                    es: "Establecer la zona horaria automáticamente",
                    fr: "Définir le fuseau horaire automatiquement",
                }),
                language.pick(Text {
                    en: "Windows picks the zone from where the PC is.",
                    pt_br: "O Windows escolhe o fuso horário pela localização do PC.",
                    es: "Windows elige la zona según dónde está el PC.",
                    fr: "Windows choisit le fuseau d'après l'emplacement du PC.",
                }),
                region_model::AUTO_TIME_ZONE_SWITCH,
                region.auto_time_zone,
                context.callback(|on| input(RegionInput::AutoTimeZone(on))),
            ),
        ),
        KeyedView::new(
            "time-zone",
            setting_with_wide_control(app.narrow(), time_zone_label, zone_detail, zone),
        ),
        KeyedView::new(
            "auto-time",
            region_switch(
                app,
                language.pick(Text {
                    en: "Set the time automatically",
                    pt_br: "Definir o horário automaticamente",
                    es: "Establecer la hora automáticamente",
                    fr: "Définir l'heure automatiquement",
                }),
                language.pick(Text {
                    en: "Windows keeps the clock in step with a time server on the internet.",
                    pt_br: "O Windows mantém o relógio sincronizado com um servidor de horário na internet.",
                    es: "Windows mantiene el reloj sincronizado con un servidor horario de internet.",
                    fr: "Windows garde l'horloge synchronisée avec un serveur de temps sur Internet.",
                }),
                region_model::AUTO_TIME_SWITCH,
                region.auto_time,
                context.callback(|on| input(RegionInput::AutoTime(on))),
            ),
        ),
        KeyedView::new(
            "sync",
            widgets::card().content(widgets::beside_optional(
                StackPanel::new().spacing(GAP_TIGHT).keyed_children(clock_text),
                sync_now,
            )),
        ),
    ]
}

/// One language: its name, its keyboards each with Remove, a list to add a
/// keyboard from, and Move up and Remove.
fn language_card(
    app: &App,
    choices: &LoadedChoices,
    language: &Language,
    first: bool,
    usable: bool,
    context: &ViewContext<App>,
) -> KeyedView {
    let ui_lang = app.language;
    let name = region_model::language_name(Some(&**choices), &language.tag);
    let mut lines = vec![KeyedView::new("name", widgets::strong(&name))];
    for tip in &language.keyboards {
        let keyboard = choices.keyboard_name(tip);
        let remove = LanguageEdit::RemoveKeyboard(language.tag.clone(), tip.clone());
        let remove_a11y = match ui_lang {
            UiLanguage::English => format!("Remove the {keyboard} keyboard from {name}"),
            UiLanguage::PortugueseBrazil => format!("Remover o teclado {keyboard} de {name}"),
            UiLanguage::Spanish => format!("Quitar el teclado {keyboard} de {name}"),
            UiLanguage::French => format!("Supprimer le clavier {keyboard} de {name}"),
        };
        let row = widgets::beside(
            widgets::body(&keyboard).vertical_alignment(VerticalAlignment::Center),
            Button::new()
                .is_enabled(usable && language.keyboards.len() > 1)
                .automation_name(remove_a11y)
                .on_click(context.message(input(RegionInput::Languages(remove))))
                .content(ui_lang.pick(Text {
                    en: "Remove",
                    pt_br: "Remover",
                    es: "Quitar",
                    fr: "Supprimer",
                })),
        );
        lines.push(KeyedView::new(format!("keyboard-{tip}"), row));
    }
    let add_kb_a11y = match ui_lang {
        UiLanguage::English => format!("Add a keyboard to {name}"),
        UiLanguage::PortugueseBrazil => format!("Adicionar um teclado a {name}"),
        UiLanguage::Spanish => format!("Agregar un teclado a {name}"),
        UiLanguage::French => format!("Ajouter un clavier à {name}"),
    };
    let add_keyboard = list(&choices.keyboard_list, None, &add_kb_a11y, usable)
        .placeholder_text(ui_lang.pick(Text {
            en: "Add a keyboard",
            pt_br: "Adicionar um teclado",
            es: "Agregar un teclado",
            fr: "Ajouter un clavier",
        }))
        .on_selection_changed(app.add_keyboard(&language.tag, context));
    let (up, remove) =
        (LanguageEdit::MoveUp(language.tag.clone()), LanguageEdit::Remove(language.tag.clone()));
    let move_up_a11y = match ui_lang {
        UiLanguage::English => format!("Move {name} up"),
        UiLanguage::PortugueseBrazil => format!("Mover {name} para cima"),
        UiLanguage::Spanish => format!("Subir {name}"),
        UiLanguage::French => format!("Monter {name}"),
    };
    let remove_lang_a11y = match ui_lang {
        UiLanguage::English => format!("Remove {name}"),
        UiLanguage::PortugueseBrazil => format!("Remover {name}"),
        UiLanguage::Spanish => format!("Quitar {name}"),
        UiLanguage::French => format!("Supprimer {name}"),
    };
    let buttons =
        StackPanel::new().orientation(Orientation::Horizontal).spacing(GAP_SMALL).children((
            Button::new()
                .is_enabled(usable && !first)
                .automation_name(move_up_a11y)
                .on_click(context.message(input(RegionInput::Languages(up))))
                .content(ui_lang.pick(Text {
                    en: "Move up",
                    pt_br: "Mover para cima",
                    es: "Subir",
                    fr: "Monter",
                })),
            Button::new()
                .is_enabled(usable)
                .automation_name(remove_lang_a11y)
                .on_click(context.message(input(RegionInput::Languages(remove))))
                .content(ui_lang.pick(Text {
                    en: "Remove",
                    pt_br: "Remover",
                    es: "Quitar",
                    fr: "Supprimer",
                })),
        ));
    lines.push(KeyedView::new("add-keyboard", add_keyboard));
    lines.push(KeyedView::new("buttons", buttons));
    let view = widgets::card().content(StackPanel::new().spacing(GAP_SMALL).keyed_children(lines));
    KeyedView::new(format!("language-{}", language.tag), view)
}

/// The user's display language, languages and keyboards, format and
/// country or region.
fn language_and_keyboard(
    app: &App,
    user: &UserRegionStatus,
    choices: &LoadedChoices,
    context: &ViewContext<App>,
) -> Vec<KeyedView> {
    let ui_lang = app.language;
    let usable = app.can_edit_languages();
    let mut content = Vec::new();
    if user.applying {
        content.push(KeyedView::new(
            "applying",
            widgets::banner(
                Tone::Neutral,
                app.palette,
                region_model::applying_languages(ui_lang),
                None,
            ),
        ));
    }
    let display_lang_label = ui_lang.pick(Text {
        en: "Windows display language",
        pt_br: "Idioma de exibição do Windows",
        es: "Idioma para mostrar de Windows",
        fr: "Langue d'affichage de Windows",
    });
    content.push(KeyedView::new(
        "display-language",
        setting_with_wide_control(
            app.narrow(),
            display_lang_label,
            ui_lang.pick(Text {
                en: "The language of Windows' menus and messages. It changes the next time you sign in.",
                pt_br: "O idioma dos menus e mensagens do Windows. Vale a partir da próxima vez que você entrar na conta.",
                es: "El idioma de los menús y mensajes de Windows. Cambia la próxima vez que inicies sesión.",
                fr: "La langue des menus et des messages de Windows. Elle change à votre prochaine connexion.",
            }),
            list(
                &choices.display_language_list,
                region_model::display_language_index(choices, user),
                display_lang_label,
                usable,
            )
            .on_selection_changed(
                context.callback(|index| input(RegionInput::DisplayLanguage(index))),
            ),
        ),
    ));
    content.push(KeyedView::new(
        "languages-heading",
        widgets::strong(ui_lang.pick(Text {
            en: "Languages and keyboards",
            pt_br: "Idiomas e teclados",
            es: "Idiomas y teclados",
            fr: "Langues et claviers",
        })),
    ));
    content.push(KeyedView::new(
        "languages-detail",
        widgets::dim(ui_lang.pick(Text {
            en: "Apps that use your language take the first one they know. Keyboards switch with Windows key+Space.",
            pt_br: "Aplicativos que seguem seu idioma usam o primeiro que conhecem. Alterne os teclados com a tecla Windows+Espaço.",
            es: "Las aplicaciones que usan tu idioma toman el primero que conocen. Los teclados se cambian con Windows+Barra espaciadora.",
            fr: "Les applications qui suivent votre langue prennent la première qu'elles connaissent. Les claviers se changent avec la touche Windows+Espace.",
        })),
    ));
    for (index, language) in user.languages.iter().enumerate() {
        content.push(language_card(app, choices, language, index == 0, usable, context));
    }
    let add_lang_label = ui_lang.pick(Text {
        en: "Add a language",
        pt_br: "Adicionar um idioma",
        es: "Agregar un idioma",
        fr: "Ajouter une langue",
    });
    content.push(KeyedView::new(
        "add-language",
        setting_with_wide_control(
            app.narrow(),
            add_lang_label,
            ui_lang.pick(Text {
                en: "It gets the keyboard Windows has for it, which you can change above.",
                pt_br: "Ele recebe o teclado padrão do Windows para esse idioma, que você pode alterar acima.",
                es: "Recibe el teclado que Windows tiene para él, que puedes cambiar arriba.",
                fr: "Elle reçoit le clavier que Windows prévoit pour elle, que vous pouvez modifier ci-dessus.",
            }),
            list(&choices.language_list, None, add_lang_label, usable)
                .placeholder_text(ui_lang.pick(Text {
                    en: "Pick a language",
                    pt_br: "Escolher um idioma",
                    es: "Elegir un idioma",
                    fr: "Choisir une langue",
                }))
                .on_selection_changed(
                    context.callback(|index| input(RegionInput::AddLanguage(index))),
                ),
        ),
    ));
    let default_kb_label = ui_lang.pick(Text {
        en: "Default keyboard",
        pt_br: "Teclado padrão",
        es: "Teclado predeterminado",
        fr: "Clavier par défaut",
    });
    content.push(KeyedView::new(
        "default-keyboard",
        setting_with_wide_control(
            app.narrow(),
            default_kb_label,
            ui_lang.pick(Text {
                en: "The keyboard every app starts with. If something else changes it while these settings are kept, SysPilot puts it back.",
                pt_br: "O teclado com o qual cada aplicativo inicia. Se algo mais o alterar enquanto estas configurações forem mantidas, o SysPilot o restaura.",
                es: "El teclado con el que se inician todas las aplicaciones. Si algo más lo cambia mientras se mantiene esta configuración, SysPilot lo restaura.",
                fr: "Le clavier avec lequel chaque application démarre. Si autre chose le modifie pendant que ces paramètres sont conservés, SysPilot le rétablit.",
            }),
            list(
                &region_model::default_keyboard_items(choices, user, ui_lang)
                    .into_iter()
                    .map(Rc::from)
                    .collect(),
                Some(region_model::default_keyboard_index(user)),
                default_kb_label,
                usable,
            )
            .on_selection_changed(
                context.callback(|index| input(RegionInput::DefaultKeyboard(index))),
            ),
        ),
    ));
    let format_label = ui_lang.pick(Text {
        en: "Regional format",
        pt_br: "Formato regional",
        es: "Formato regional",
        fr: "Format régional",
    });
    content.push(KeyedView::new(
        "format",
        setting_with_wide_control(
            app.narrow(),
            format_label,
            ui_lang.pick(Text {
                en: "How dates, times, numbers and money are written.",
                pt_br: "Como datas, horas, números e valores monetários são exibidos.",
                es: "Cómo se escriben las fechas, las horas, los números y la moneda.",
                fr: "La façon d'écrire les dates, les heures, les nombres et les montants.",
            }),
            list(
                &choices.language_list,
                region_model::format_index(choices, user),
                format_label,
                usable,
            )
            .on_selection_changed(context.callback(|index| input(RegionInput::Format(index)))),
        ),
    ));
    let location_label = ui_lang.pick(Text {
        en: "Country or region",
        pt_br: "País ou região",
        es: "País o región",
        fr: "Pays ou région",
    });
    content.push(KeyedView::new(
        "location",
        setting_with_wide_control(
            app.narrow(),
            location_label,
            ui_lang.pick(Text {
                en: "Apps and the Microsoft Store use it to show what's local.",
                pt_br: "Aplicativos e a Microsoft Store usam isso para exibir conteúdo local.",
                es: "Las aplicaciones y Microsoft Store lo usan para mostrar contenido local.",
                fr: "Les applications et le Microsoft Store l'utilisent pour afficher du contenu local.",
            }),
            list(
                &choices.location_list,
                region_model::location_index(choices, user),
                location_label,
                usable,
            )
            .on_selection_changed(context.callback(|index| input(RegionInput::Location(index)))),
        ),
    ));
    content
}

/// The Time and language page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let title = model::category_name(Category::Region, language);
    let subtitle = model::category_blurb(Category::Region, language);
    let Some(region) = app.region_status() else {
        return widgets::page(
            title,
            subtitle,
            [KeyedView::new(
                "empty",
                widgets::dim(language.pick(Text {
                    en: "The service reports nothing about the time and language.",
                    pt_br: "O serviço não informa nada sobre hora e idioma.",
                    es: "El servicio no informa de nada sobre la hora y el idioma.",
                    fr: "Le service ne signale rien sur l'heure et la langue.",
                })),
            )],
        );
    };
    let mut content = vec![KeyedView::new("keep", keep(app, app.region_config(), context))];
    if region.held_back {
        let again = app.can_change().then(|| {
            Button::new()
                .is_enabled(app.can_start(&Action::ApplyRegion))
                .on_click(context.message(input(RegionInput::ApplyAgain)))
                .content(language.pick(Text {
                    en: "Apply again",
                    pt_br: "Aplicar novamente",
                    es: "Volver a aplicar",
                    fr: "Appliquer à nouveau",
                }))
                .into()
        });
        content.push(KeyedView::new(
            "held-back",
            widgets::banner(
                Tone::Caution,
                app.palette,
                region_model::held_back_text(language),
                again,
            ),
        ));
    }
    if let Some(problem) = region_model::problems_text(&region.problems, language) {
        content.push(KeyedView::new(
            "problem",
            widgets::banner(Tone::Bad, app.palette, problem, None),
        ));
    }
    content.extend(date_and_time(app, region, context));
    content.push(KeyedView::new(
        "language-heading",
        widgets::heading(language.pick(Text {
            en: "Language and keyboard",
            pt_br: "Idioma e teclado",
            es: "Idioma y teclado",
            fr: "Langue et clavier",
        })),
    ));
    match (&app.region_choices, &region.user) {
        (Some(choices), Some(user)) => {
            content.extend(language_and_keyboard(app, user, choices, context))
        }
        (None, Some(_)) => content.push(KeyedView::new(
            "loading",
            widgets::dim(region_model::languages_loading(language)),
        )),
        (_, None) => content.push(KeyedView::new(
            "no-user",
            widgets::dim(language.pick(Text {
                en: "SysPilot couldn't read your language settings. It reads them for the account that runs this app, while it's signed in.",
                pt_br: "O SysPilot não conseguiu ler suas configurações de idioma. Ele as lê para a conta que executa este aplicativo, enquanto ela estiver conectada.",
                es: "SysPilot no pudo leer tu configuración de idioma. La lee para la cuenta que ejecuta esta aplicación, mientras tiene la sesión iniciada.",
                fr: "SysPilot n'a pas pu lire vos paramètres de langue. Il les lit pour le compte qui exécute cette application, tant qu'il est connecté.",
            })),
        )),
    }
    content.extend(tweaks::listing(app, Category::Region, context));
    widgets::page(title, subtitle, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Snapshot;

    fn names(items: &[&str]) -> Names {
        items.iter().copied().map(Rc::from).collect()
    }

    #[test]
    fn a_list_has_the_items_selection_name_and_width_the_page_lines_up() {
        let items = names(&["(UTC) Coordinated Universal Time", "(UTC-03:00) Brasilia"]);
        let first: View = list(&items, Some(1), "Time zone", true).into();
        let expected: View = ComboBox::new()
            .items_source(["(UTC) Coordinated Universal Time", "(UTC-03:00) Brasilia"])
            .selected_index(Some(1))
            .is_enabled(true)
            .automation_name("Time zone")
            .width(LIST_WIDTH)
            .into();
        // That the names are shared between draws is checked on
        // `LoadedChoices`, where `Rc::ptr_eq` can see it; a `ComboBox` doesn't
        // expose its items.
        assert_eq!(
            first, expected,
            "(list): expected the items, selection, name and width the page lines up | received: {first:?}"
        );
    }

    #[test]
    fn a_switch_shows_what_the_service_reports_until_the_user_has_chosen() {
        let mut app = App::showing(Snapshot::default());
        let on_toggled = Callback::new(|_: bool| {});
        let key = region_model::AUTO_TIME_SWITCH;
        let drawn = |app: &App, reported| {
            region_switch(
                app,
                "Set the time automatically",
                "A detail.",
                key,
                reported,
                on_toggled.clone(),
            )
        };
        let expected = |on| {
            setting(
                "Set the time automatically",
                "A detail.",
                switch(
                    "Set the time automatically",
                    on,
                    true,
                    syspilot_text::Language::English,
                    on_toggled.clone(),
                ),
            )
        };
        assert_eq!(
            drawn(&app, Some(true)),
            expected(true),
            "(reported on, nothing chosen): expected the switch on"
        );
        app.pending.insert(key.to_owned(), false);
        assert_eq!(
            drawn(&app, Some(true)),
            expected(false),
            "(reported on, user chose off): expected the switch to stand where the user put it"
        );
    }

    #[test]
    fn a_switch_the_service_could_not_read_says_unknown_in_place_of_the_control() {
        let app = App::showing(Snapshot::default());
        let received = region_switch(
            &app,
            "Set the time automatically",
            "A detail.",
            region_model::AUTO_TIME_SWITCH,
            None,
            Callback::new(|_: bool| {}),
        );
        let expected =
            setting("Set the time automatically", "A detail.", widgets::dim(model::UNKNOWN));
        assert_eq!(
            received, expected,
            "(switch not read): expected the Unknown text | received: {received:?}"
        );
    }
}
