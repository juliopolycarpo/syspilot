//! Settings of the app and the service, and what this installation is.

use syspilot_proto::message::{ServiceStatus, UpdateState};
use syspilot_proto::profile::UpdateMode;
use syspilot_text::{Language, LanguageChoice, Text};
use windows_reactor::*;

use crate::app::{Action, App, Message};
use crate::model::{self, ViewLevel};
use crate::pages::sensors::hardware_access;
use crate::pages::tweaks::switch;
use crate::preferences::Theme;
use crate::widgets::{self, GAP_SMALL, GAP_TIGHT};

/// Key under which the logging switch waits for the service's answer.
pub const LOGGING_SWITCH: &str = "settings.logging";
/// Key under which a logging interval request is counted while it waits for
/// the service's answer. No switch shows it: it keeps the app from dropping
/// an interval that undoes one still out.
pub const LOGGING_INTERVAL: &str = "settings.logging-interval";
/// Where the project lives.
const PROJECT_LINK: &str = "https://github.com/juliopolycarpo/syspilot";

/// Width of the slider for the seconds between log rows.
const INTERVAL_SLIDER_WIDTH: f64 = 180.0;
/// Width kept for the "s" after the number box beside that slider.
const UNIT_LABEL_WIDTH: f64 = 16.0;
/// The least width of the list of update modes, so the longest one fits.
const UPDATE_MODE_MIN_WIDTH: f64 = 260.0;
/// The least width of the list of colour themes.
const THEME_MIN_WIDTH: f64 = 200.0;
/// The least width of the language selector, so "Usar configuração do Windows" fits.
const LANGUAGE_MIN_WIDTH: f64 = 240.0;

/// What a setting is: its title and a line about it.
fn setting_text(title: &str, detail: impl AsRef<str>) -> View {
    StackPanel::new()
        .spacing(GAP_TIGHT)
        .children((widgets::strong(title), widgets::dim(detail)))
        .into()
}

/// A setting: what it is on the left, its control on the right. For a
/// control that is small, such as a switch; see [`setting_with_wide_control`].
pub(crate) fn setting(title: &str, detail: impl AsRef<str>, control: impl Into<View>) -> View {
    widgets::card().content(widgets::beside(setting_text(title, detail), control)).into()
}

/// Like [`setting`], for a control that needs much of the row, such as a
/// list or a slider: in a `narrow` window it goes under the text.
pub(crate) fn setting_with_wide_control(
    narrow: bool,
    title: &str,
    detail: impl AsRef<str>,
    control: impl Into<View>,
) -> View {
    widgets::card()
        .content(widgets::beside_or_below(narrow, setting_text(title, detail), control))
        .into()
}

/// What the logging switch does. The service's status names the folder, and
/// the status arrives after the page is shown, so the line leaves the folder
/// out until then.
fn logging_detail(folder: Option<&str>, language: Language) -> String {
    match (language, folder) {
        (Language::English, Some(folder)) => format!(
            "Writes the readings to CSV files in {folder}, also while this window is closed."
        ),
        (Language::English, None) => {
            "Writes the readings to CSV files, also while this window is closed.".to_owned()
        }
        (Language::PortugueseBrazil, Some(folder)) => format!(
            "Grava as leituras em arquivos CSV em {folder}, mesmo enquanto esta janela estiver fechada."
        ),
        (Language::PortugueseBrazil, None) => {
            "Grava as leituras em arquivos CSV, mesmo enquanto esta janela estiver fechada."
                .to_owned()
        }
        (Language::Spanish, Some(folder)) => format!(
            "Escribe las lecturas en archivos CSV en {folder}, incluso mientras esta ventana está cerrada."
        ),
        (Language::Spanish, None) => {
            "Escribe las lecturas en archivos CSV, incluso mientras esta ventana está cerrada."
                .to_owned()
        }
        (Language::French, Some(folder)) => format!(
            "Écrit les mesures dans des fichiers CSV dans {folder}, même quand cette fenêtre est fermée."
        ),
        (Language::French, None) => {
            "Écrit les mesures dans des fichiers CSV, même quand cette fenêtre est fermée."
                .to_owned()
        }
    }
}

fn logging(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let Some(profile) = &app.snapshot.profile else {
        return widgets::card()
            .content(widgets::dim(language.pick(Text {
                en: "Sensor logging can be set up by administrators.",
                pt_br: "O log de sensores pode ser configurado por administradores.",
                es: "Los administradores pueden configurar el registro de sensores.",
                fr: "Les administrateurs peuvent configurer le journal des capteurs.",
            })))
            .into();
    };
    let folder = app.snapshot.status.as_ref().map(|status| status.log_dir.as_str());
    let on = app.standing(LOGGING_SWITCH, profile.logging.enabled);
    let record_title = language.pick(Text {
        en: "Record sensor readings",
        pt_br: "Gravar leituras dos sensores",
        es: "Registrar las lecturas de los sensores",
        fr: "Enregistrer les mesures des capteurs",
    });
    let interval_title = language.pick(Text {
        en: "Seconds between rows",
        pt_br: "Segundos entre linhas",
        es: "Segundos entre filas",
        fr: "Secondes entre les lignes",
    });
    StackPanel::new()
        .spacing(GAP_SMALL)
        .children((
            setting(
                record_title,
                logging_detail(folder, language),
                switch(
                    record_title,
                    on,
                    app.can_change(),
                    language,
                    context.callback(Message::LoggingEnabled),
                ),
            ),
            setting_with_wide_control(
                app.narrow(),
                interval_title,
                language.pick(Text {
                    en: "How often a row is written (1 to 3600 s). Old files are removed automatically.",
                    pt_br: "Frequência com que uma linha é gravada (1 a 3600 s). Arquivos antigos são removidos automaticamente.",
                    es: "Cada cuánto se escribe una fila (de 1 a 3600 s). Los archivos antiguos se eliminan automáticamente.",
                    fr: "La fréquence d'écriture d'une ligne (de 1 à 3\u{a0}600\u{a0}s). Les anciens fichiers sont supprimés automatiquement.",
                }),
                Grid::new()
                    .columns([GridLength::Auto, GridLength::Auto])
                    .column_spacing(GAP_SMALL)
                    .children((
                        widgets::slider_with_number_box(
                            widgets::NumericRange {
                                min: 1.0,
                                max: 3600.0,
                                value: f64::from(
                                    app.logging_interval_shown(profile.logging.interval_secs),
                                ),
                            },
                            app.can_change(),
                            Some(INTERVAL_SLIDER_WIDTH),
                            widgets::NUMBER_BOX_WIDTH,
                            (
                                language
                                    .pick(Text {
                                        en: "Seconds between rows slider",
                                        pt_br: "Controle deslizante de segundos entre linhas",
                                        es: "Control deslizante de segundos entre filas",
                                        fr: "Curseur des secondes entre les lignes",
                                    })
                                    .to_owned(),
                                interval_title.to_owned(),
                            ),
                            (
                                context.callback(|value| Message::LoggingInterval(Some(value))),
                                context.callback(Message::LoggingInterval),
                            ),
                        ),
                        widgets::dim("s")
                            .min_width(UNIT_LABEL_WIDTH)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1),
                    )),
            ),
            Button::new()
                .on_click(context.message(Message::OpenLogs))
                .horizontal_alignment(HorizontalAlignment::Left)
                .content(language.pick(Text {
                    en: "Open the sensor log folder",
                    pt_br: "Abrir a pasta do log de sensores",
                    es: "Abrir la carpeta del registro de sensores",
                    fr: "Ouvrir le dossier du journal des capteurs",
                })),
        ))
        .into()
}

/// How SysPilot updates itself and where that stands.
fn updates(app: &App, status: &ServiceStatus, context: &ViewContext<App>) -> View {
    let language = app.language;
    let update = &status.update;
    let (text, tone) = model::update_text(update, model::unix_now(), language);
    let standing = widgets::toned(widgets::body(text), tone, app.palette);
    // A copy that does not update itself has nothing to choose or to start.
    if update.state == UpdateState::Unavailable {
        return widgets::card().content(standing).into();
    }
    let found = matches!(update.state, UpdateState::Available { .. });
    let busy = matches!(update.state, UpdateState::Checking | UpdateState::Installing);
    // Also disabled while the app's own request is out: the service
    // reports Checking or Installing only after it has the request.
    let button = Button::new().is_enabled(app.can_start(&Action::Update) && !busy);
    let act = if found {
        button.style(ButtonStyle::Accent).on_click(context.message(Message::InstallUpdate)).content(
            language.pick(Text {
                en: "Update now",
                pt_br: "Atualizar agora",
                es: "Actualizar ahora",
                fr: "Mettre à jour maintenant",
            }),
        )
    } else {
        button.on_click(context.message(Message::CheckForUpdate)).content(language.pick(Text {
            en: "Check now",
            pt_br: "Verificar agora",
            es: "Comprobar ahora",
            fr: "Vérifier maintenant",
        }))
    };
    let mode = UpdateMode::ALL.iter().position(|mode| *mode == update.mode);
    let new_versions = language.pick(Text {
        en: "New versions",
        pt_br: "Novas versões",
        es: "Nuevas versiones",
        fr: "Nouvelles versions",
    });
    StackPanel::new()
        .spacing(GAP_SMALL)
        .children((
            setting_with_wide_control(
                app.narrow(),
                new_versions,
                model::update_mode_detail(update.mode, language),
                ComboBox::new()
                    .items_source(UpdateMode::ALL.map(|m| model::update_mode_name(m, language)))
                    .selected_index(mode)
                    .is_enabled(app.can_change())
                    .automation_name(new_versions)
                    .min_width(UPDATE_MODE_MIN_WIDTH)
                    .on_selection_changed(context.callback(Message::PickUpdateMode)),
            ),
            widgets::card().content(widgets::beside(
                standing.vertical_alignment(VerticalAlignment::Center),
                act,
            )),
        ))
        .into()
}

fn about(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let mut rows = vec![(
        language
            .pick(Text { en: "App", pt_br: "Aplicativo", es: "Aplicación", fr: "Application" }),
        env!("CARGO_PKG_VERSION").to_owned(),
    )];
    if let Some(status) = &app.snapshot.status {
        rows.push((
            language.pick(Text { en: "Service", pt_br: "Serviço", es: "Servicio", fr: "Service" }),
            status.version.clone(),
        ));
        rows.push((
            language.pick(Text {
                en: "Running for",
                pt_br: "Em execução há",
                es: "En ejecución desde hace",
                fr: "En cours d'exécution depuis",
            }),
            syspilot_text::format::duration(language, status.uptime_secs),
        ));
        rows.push((
            language.pick(Text {
                en: "Windows build",
                pt_br: "Compilação do Windows",
                es: "Compilación de Windows",
                fr: "Build de Windows",
            }),
            status.os_build.to_string(),
        ));
        if status.console || status.instance != syspilot_proto::PRODUCT_NAME {
            let mode = if status.console {
                language.pick(Text {
                    en: "console run",
                    pt_br: "execução no console",
                    es: "ejecución en consola",
                    fr: "exécution en console",
                })
            } else {
                language.pick(Text {
                    en: "service",
                    pt_br: "serviço",
                    es: "servicio",
                    fr: "service",
                })
            };
            rows.push((
                language.pick(Text {
                    en: "Instance",
                    pt_br: "Instância",
                    es: "Instancia",
                    fr: "Instance",
                }),
                format!("{} ({mode})", status.instance),
            ));
        }
    }
    rows.push((
        language.pick(Text { en: "License", pt_br: "Licença", es: "Licencia", fr: "Licence" }),
        language
            .pick(Text {
                en: "GPL-3.0-or-later. SysPilot comes with no warranty.",
                pt_br: "GPL-3.0-or-later. O SysPilot não oferece garantias.",
                es: "GPL-3.0-or-later. SysPilot no ofrece ninguna garantía.",
                fr: "GPL-3.0-or-later. SysPilot est fourni sans aucune garantie.",
            })
            .to_owned(),
    ));
    let facts =
        rows.into_iter().map(|(label, value)| KeyedView::new(label, widgets::fact(label, value)));
    widgets::card()
        .content(StackPanel::new().spacing(GAP_SMALL).children((
            StackPanel::new().spacing(GAP_SMALL).keyed_children(facts),
            widgets::link(
                language.pick(Text {
                    en: "Source code, documentation and issues",
                    pt_br: "Código-fonte, documentação e problemas",
                    es: "Código fuente, documentación e incidencias",
                    fr: "Code source, documentation et signalements",
                }),
                PROJECT_LINK,
                context.message(Message::OpenLink(PROJECT_LINK.to_owned())),
            ),
        )))
        .into()
}

/// The settings page.
pub fn view(app: &App, context: &ViewContext<App>) -> View {
    let language = app.language;
    let theme = Theme::ALL.iter().position(|theme| *theme == app.preferences.theme);
    let chosen_language =
        LanguageChoice::ALL.iter().position(|choice| *choice == app.preferences.language);
    let colors_label =
        language.pick(Text { en: "Colors", pt_br: "Cores", es: "Colores", fr: "Couleurs" });
    let language_label =
        language.pick(Text { en: "Language", pt_br: "Idioma", es: "Idioma", fr: "Langue" });
    let mut content = vec![
        KeyedView::new(
            "level",
            setting_with_wide_control(
                app.narrow(),
                language.pick(Text {
                    en: "Advanced settings",
                    pt_br: "Configurações avançadas",
                    es: "Configuración avanzada",
                    fr: "Paramètres avancés",
                }),
                language.pick(Text {
                    en: "Off by default; SysPilot remembers your choice. Adds more settings, technical details, fans, tuning, custom actions and history. You can also change this in the title bar.",
                    pt_br: "Desativadas por padrão; o SysPilot lembra sua escolha. Adiciona mais configurações, detalhes técnicos, ventoinhas, ajuste fino, ações personalizadas e histórico. Você também pode alterar isso na barra de título.",
                    es: "Desactivada de forma predeterminada; SysPilot recuerda tu elección. Al activarla aparecen más configuraciones, detalles técnicos, ventiladores, ajuste fino, acciones personalizadas e historial. También puedes cambiarla en la barra de título.",
                    fr: "Désactivés par défaut\u{a0}; SysPilot mémorise votre choix. Ajoute plus de paramètres, les détails techniques, les ventilateurs, le réglage fin, les actions personnalisées et l'historique. Vous pouvez aussi le changer dans la barre de titre.",
                }),
                widgets::check_box(
                    model::show_advanced(language),
                    app.level() == ViewLevel::Advanced,
                    true,
                    widgets::on_checked(context, Message::ShowAdvanced),
                ),
            ),
        ),
        KeyedView::new(
            "realtime", {
                let title=language.pick(Text{en:"Show realtime process priority",pt_br:"Mostrar prioridade de processo em tempo real",es:"Mostrar prioridad de proceso en tiempo real",fr:"Afficher la priorité de processus en temps réel"});
                setting(title,super::processes::warning(language),super::tweaks::switch(title,app.preferences.show_realtime,true,language,context.callback(Message::ShowRealtime)))
            }
        ),
        KeyedView::new(
            "theme",
            setting_with_wide_control(
                app.narrow(),
                colors_label,
                language.pick(Text {
                    en: "Light, dark, or the same as Windows.",
                    pt_br: "Claro, escuro ou igual ao Windows.",
                    es: "Claro, oscuro o igual que Windows.",
                    fr: "Clair, sombre ou comme Windows.",
                }),
                ComboBox::new()
                    .items_source(Theme::ALL.map(|theme| theme.label(language)))
                    .selected_index(theme)
                    .automation_name(colors_label)
                    .min_width(THEME_MIN_WIDTH)
                    .on_selection_changed(context.callback(Message::PickTheme)),
            ),
        ),
        KeyedView::new(
            "language",
            setting_with_wide_control(
                app.narrow(),
                language_label,
                language.pick(Text {
                    en: "Follows Windows by default, or pick a language for SysPilot.",
                    pt_br: "Por padrão, usa o idioma do Windows; você também pode escolher um idioma para o SysPilot.",
                    es: "De forma predeterminada usa el idioma de Windows; también puedes elegir un idioma para SysPilot.",
                    fr: "Suit Windows par défaut, ou choisissez une langue pour SysPilot.",
                }),
                ComboBox::new()
                    .items_source(LanguageChoice::ALL.map(|choice| choice.label(language)))
                    .selected_index(chosen_language)
                    .automation_name(language_label)
                    .min_width(LANGUAGE_MIN_WIDTH)
                    .on_selection_changed(context.callback(Message::PickLanguage)),
            ),
        ),
        KeyedView::new(
            "logging-heading",
            widgets::heading(language.pick(Text {
                en: "Sensor log",
                pt_br: "Log de sensores",
                es: "Registro de sensores",
                fr: "Journal des capteurs",
            })),
        ),
        KeyedView::new("logging", logging(app, context)),
    ];
    if let Some(status) = &app.snapshot.status {
        content.push(KeyedView::new(
            "updates-heading",
            widgets::heading(language.pick(Text {
                en: "Updates",
                pt_br: "Atualizações",
                es: "Actualizaciones",
                fr: "Mises à jour",
            })),
        ));
        content.push(KeyedView::new("updates", updates(app, status, context)));
        content.push(KeyedView::new(
            "access-heading",
            widgets::heading(language.pick(Text {
                en: "Hardware access",
                pt_br: "Acesso ao hardware",
                es: "Acceso al hardware",
                fr: "Accès au matériel",
            })),
        ));
        content.push(KeyedView::new("access", hardware_access(app, status, context)));
    }
    content.push(KeyedView::new(
        "about-heading",
        widgets::heading(language.pick(Text {
            en: "About",
            pt_br: "Sobre",
            es: "Acerca de",
            fr: "À propos",
        })),
    ));
    content.push(KeyedView::new("about", about(app, context)));
    widgets::page(
        language.pick(Text {
            en: "Settings",
            pt_br: "Configurações",
            es: "Configuración",
            fr: "Paramètres",
        }),
        language.pick(Text {
            en: "How SysPilot looks, what it records and how it stays current.",
            pt_br: "Aparência do SysPilot, o que ele registra e como se mantém atualizado.",
            es: "El aspecto de SysPilot, lo que registra y cómo se mantiene al día.",
            fr: "L'apparence de SysPilot, ce qu'il enregistre et comment il reste à jour.",
        }),
        content,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control() -> View {
        TextBlock::new().text("Control").into()
    }

    #[test]
    fn a_setting_with_a_wide_control_is_a_plain_setting_in_a_wide_window() {
        assert_eq!(
            setting_with_wide_control(false, "Colors", "Light or dark.", control()),
            setting("Colors", "Light or dark.", control()),
            "(wide window): expected the control beside the text, as for a small control"
        );
    }

    #[test]
    fn a_setting_with_a_wide_control_moves_it_under_the_text_in_a_narrow_window() {
        assert_ne!(
            setting_with_wide_control(true, "Colors", "Light or dark.", control()),
            setting("Colors", "Light or dark.", control()),
            "(narrow window): expected the control under the text"
        );
    }

    #[test]
    fn the_logging_line_names_the_folder_only_when_the_status_is_in() {
        assert_eq!(
            logging_detail(Some(r"C:\ProgramData\SysPilot\logs"), Language::English),
            r"Writes the readings to CSV files in C:\ProgramData\SysPilot\logs, also while this window is closed.",
            "(status in): expected the folder named"
        );
        let received = logging_detail(None, Language::English);
        assert_eq!(
            received, "Writes the readings to CSV files, also while this window is closed.",
            "(status not in): expected no folder, not an empty one | received: {received:?}"
        );
    }
}
