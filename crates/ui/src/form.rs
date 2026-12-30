//! The form for adding a custom action, as data.
//!
//! The page binds controls to a [`CustomForm`]; turning it into a
//! [`CustomAction`] is checked here, without a window.

use syspilot_proto::action::{
    Action, CommandAction, CommandLine, RegData, RegistryAction, RunAs, Scope, ServiceAction,
    StartType,
};
use syspilot_proto::invalid::InvalidField;
use syspilot_proto::profile::{CUSTOM_ID_PREFIX, CUSTOM_TITLE_MAX, CustomAction};
use syspilot_text::{Language, Text};

/// Seconds a custom command may run before it is stopped.
const COMMAND_TIMEOUT_SECS: u32 = 60;

/// Choices of the "What to keep in place" box.
pub fn kinds(language: Language) -> [&'static str; 3] {
    match language {
        Language::English => ["Registry value", "Service start type", "Command"],
        Language::PortugueseBrazil => {
            ["Valor do registro", "Tipo de inicialização de serviço", "Comando"]
        }
        Language::Spanish => ["Valor del Registro", "Tipo de inicio de servicio", "Comando"],
        Language::French => ["Valeur du Registre", "Type de démarrage de service", "Commande"],
    }
}

/// Choices of the registry "Where" box, in [`Scope`] order.
pub fn scopes(language: Language) -> [&'static str; 2] {
    match language {
        Language::English => ["This PC (HKEY_LOCAL_MACHINE)", "Every user (HKEY_CURRENT_USER)"],
        Language::PortugueseBrazil => {
            ["Este PC (HKEY_LOCAL_MACHINE)", "Todos os usuários (HKEY_CURRENT_USER)"]
        }
        Language::Spanish => {
            ["Este PC (HKEY_LOCAL_MACHINE)", "Todos los usuarios (HKEY_CURRENT_USER)"]
        }
        Language::French => {
            ["Ce PC (HKEY_LOCAL_MACHINE)", "Chaque utilisateur (HKEY_CURRENT_USER)"]
        }
    }
}

/// Choices of the registry "Type" box.
pub fn data_types(language: Language) -> [&'static str; 4] {
    match language {
        Language::English => {
            ["Number (DWORD)", "Large number (QWORD)", "Text (SZ)", "The value must not exist"]
        }
        Language::PortugueseBrazil => {
            ["Número (DWORD)", "Número grande (QWORD)", "Texto (SZ)", "O valor não deve existir"]
        }
        Language::Spanish => {
            ["Número (DWORD)", "Número grande (QWORD)", "Texto (SZ)", "El valor no debe existir"]
        }
        Language::French => [
            "Nombre (DWORD)",
            "Grand nombre (QWORD)",
            "Texte (SZ)",
            "La valeur ne doit pas exister",
        ],
    }
}

/// Choices of the service "Start type" box, in [`StartType`] order.
pub fn start_types(language: Language) -> [&'static str; 4] {
    match language {
        Language::English => ["Automatic", "Automatic (delayed start)", "Manual", "Disabled"],
        Language::PortugueseBrazil => {
            ["Automático", "Automático (atraso na inicialização)", "Manual", "Desativado"]
        }
        Language::Spanish => {
            ["Automático", "Automático (inicio retrasado)", "Manual", "Deshabilitado"]
        }
        Language::French => ["Automatique", "Automatique (début différé)", "Manuel", "Désactivé"],
    }
}

/// Choices of the command "Run as" box, in [`RunAs`] order.
pub fn accounts(language: Language) -> [&'static str; 2] {
    match language {
        Language::English => ["System", "The signed-in user"],
        Language::PortugueseBrazil => ["Sistema", "O usuário conectado"],
        Language::Spanish => ["Sistema", "El usuario que inició sesión"],
        Language::French => ["Système", "L'utilisateur connecté"],
    }
}

/// A text field of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// Name shown in the list.
    Title,
    /// Registry key path.
    Key,
    /// Registry value name.
    Name,
    /// Registry data.
    Data,
    /// Service key name.
    Service,
    /// Program path.
    Program,
    /// Program arguments.
    Arguments,
}

/// A choice box of the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Index into [`kinds`].
    Kind,
    /// Index into [`scopes`].
    Scope,
    /// Index into [`data_types`].
    DataType,
    /// Index into [`start_types`].
    Start,
    /// Index into [`accounts`].
    Account,
}

/// What the user has entered so far.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CustomForm {
    /// Name shown in the list.
    pub title: String,
    /// Index into [`kinds`].
    pub kind: usize,
    /// Index into [`scopes`].
    pub scope: usize,
    /// Registry key path below the hive.
    pub key: String,
    /// Registry value name.
    pub name: String,
    /// Index into [`data_types`].
    pub data_type: usize,
    /// Registry data as typed.
    pub data: String,
    /// Service key name.
    pub service: String,
    /// Index into [`start_types`].
    pub start: usize,
    /// Program path.
    pub program: String,
    /// Program arguments as typed.
    pub arguments: String,
    /// Index into [`accounts`].
    pub account: usize,
}

/// Splits a line into arguments at spaces; double quotes keep spaces.
fn split_arguments(text: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut started) = (false, false);
    for character in text.chars() {
        match character {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            ' ' | '\t' if !quoted => {
                if started {
                    arguments.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            _ => {
                current.push(character);
                started = true;
            }
        }
    }
    if started {
        arguments.push(current);
    }
    arguments
}

/// Turns a title into the word part of an ID: `Keep Num Lock on` becomes
/// `keep-num-lock-on`.
fn slug(title: &str) -> String {
    let mut slug = String::new();
    for character in title.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    // The cut can leave a dash at the end, so trim after it. A trim before
    // it changes nothing: it only removes dashes that the cut or this trim
    // would remove too.
    slug.chars().take(48).collect::<String>().trim_end_matches('-').to_owned()
}

/// What the service's validation said about the form, in the words of the
/// form's own labels. `InvalidField` prints field paths such as
/// `registry.key` and `received: …` for logs and tests; the user sees
/// "Key", "Value name" and a sentence that says what to type instead.
fn refusal(invalid: &InvalidField, language: Language) -> String {
    let text = match invalid.field.as_str() {
        "registry.key" if invalid.expected.starts_with("no hive prefix") => Text {
            en: "Key starts with a hive such as HKEY_LOCAL_MACHINE. Leave it out and choose the hive under Where.",
            pt_br: "A chave começa com um hive como HKEY_LOCAL_MACHINE. Remova-o e escolha o hive em Onde.",
            es: "La clave empieza por un subárbol como HKEY_LOCAL_MACHINE. Quítalo y elige el subárbol en Dónde.",
            fr: "La clé commence par une ruche comme HKEY_LOCAL_MACHINE. Retirez-la et choisissez la ruche sous Emplacement.",
        },
        "registry.key" => Text {
            en: r"Key needs a path below the hive, like SOFTWARE\Vendor\Key, with no empty parts, no part longer than 255 characters and no NUL character.",
            pt_br: r"A chave precisa de um caminho abaixo do hive, como SOFTWARE\Fabricante\Chave, sem partes vazias, sem parte com mais de 255 caracteres e sem caractere NUL.",
            es: r"La clave necesita una ruta bajo el subárbol, como SOFTWARE\Fabricante\Clave, sin partes vacías, sin partes de más de 255 caracteres y sin el carácter NUL.",
            fr: r"La clé doit avoir un chemin sous la ruche, comme SOFTWARE\Éditeur\Clé, sans partie vide, sans partie de plus de 255 caractères et sans caractère NUL.",
        },
        "registry.name" => Text {
            en: "Value name can't contain a NUL character or be longer than 16383 characters.",
            pt_br: "O nome do valor não pode conter caractere NUL nem ter mais de 16383 caracteres.",
            es: "El nombre del valor no puede contener el carácter NUL ni tener más de 16383 caracteres.",
            fr: "Le nom de la valeur ne peut pas contenir de caractère NUL ni dépasser 16383 caractères.",
        },
        "registry.data" => Text {
            en: "Data can't contain a NUL character.",
            pt_br: "Os dados não podem conter caractere NUL.",
            es: "Los datos no pueden contener el carácter NUL.",
            fr: "Les données ne peuvent pas contenir de caractère NUL.",
        },
        "service.service" => Text {
            en: "Service name needs the service's key name, such as Spooler, not its display name. It can't be longer than 256 characters or contain a slash or backslash.",
            pt_br: "O nome do serviço precisa ser o nome de chave do serviço, como Spooler, não o nome de exibição. Não pode ter mais de 256 caracteres nem conter barra ou barra invertida.",
            es: "El nombre del servicio debe ser su nombre de clave, como Spooler, no su nombre para mostrar. No puede tener más de 256 caracteres ni contener una barra o una barra invertida.",
            fr: "Le nom du service doit être son nom de clé, comme Spooler, et non son nom complet. Il ne peut pas dépasser 256 caractères ni contenir de barre oblique ou de barre oblique inverse.",
        },
        "command.apply.program" if invalid.expected.starts_with("arguments") => Text {
            en: "Arguments can't contain a NUL character.",
            pt_br: "Os argumentos não podem conter caractere NUL.",
            es: "Los argumentos no pueden contener el carácter NUL.",
            fr: "Les arguments ne peuvent pas contenir de caractère NUL.",
        },
        // Validation takes a drive or a variable as the root, and refuses
        // network (\\server\share) paths, which are full paths too.
        "command.apply.program" => Text {
            en: r"Program needs a path that starts with a drive or a variable, such as C:\Windows\System32\ipconfig.exe or %SystemRoot%\System32\ipconfig.exe, with no quotation marks inside it.",
            pt_br: r"O programa precisa de um caminho que comece com uma unidade ou variável, como C:\Windows\System32\ipconfig.exe ou %SystemRoot%\System32\ipconfig.exe, sem aspas no interior.",
            es: r"El programa necesita una ruta que empiece por una unidad o una variable, como C:\Windows\System32\ipconfig.exe o %SystemRoot%\System32\ipconfig.exe, sin comillas dentro.",
            fr: r"Le programme doit avoir un chemin qui commence par un lecteur ou une variable, comme C:\Windows\System32\ipconfig.exe ou %SystemRoot%\System32\ipconfig.exe, sans guillemets à l'intérieur.",
        },
        _ => {
            return match language {
                Language::English => {
                    format!("A value in the form isn't valid: expected {}.", invalid.expected)
                }
                Language::PortugueseBrazil => {
                    format!("Um valor no formulário não é válido: esperado {}.", invalid.expected)
                }
                Language::Spanish => format!(
                    "Un valor del formulario no es válido: se esperaba {}.",
                    invalid.expected
                ),
                Language::French => format!(
                    "Une valeur du formulaire n'est pas valide. Attendu\u{a0}: {}.",
                    invalid.expected
                ),
            };
        }
    };
    language.pick(text).to_owned()
}

/// What the form says when `field` was left empty. `None` for a text that
/// may be: a value without a name is its key's default one.
fn ask_for(field: Field) -> Option<Text<&'static str>> {
    match field {
        Field::Title => Some(Text {
            en: "Enter a name for the action.",
            pt_br: "Digite um nome para a ação.",
            es: "Escribe un nombre para la acción.",
            fr: "Saisissez un nom pour l'action.",
        }),
        Field::Key => Some(Text {
            en: r"Enter the key, such as SOFTWARE\Vendor\Key.",
            pt_br: r"Digite a chave, como SOFTWARE\Fabricante\Chave.",
            es: r"Escribe la clave, como SOFTWARE\Fabricante\Clave.",
            fr: r"Saisissez la clé, comme SOFTWARE\Éditeur\Clé.",
        }),
        Field::Data => Some(Text {
            en: "Enter the data, a whole number such as 1 or 0x10.",
            pt_br: "Digite os dados, um número inteiro como 1 ou 0x10.",
            es: "Escribe los datos, un número entero como 1 o 0x10.",
            fr: "Saisissez les données, un nombre entier comme 1 ou 0x10.",
        }),
        Field::Service => Some(Text {
            en: "Enter the service's name, such as Spooler.",
            pt_br: "Digite o nome do serviço, como Spooler.",
            es: "Escribe el nombre del servicio, como Spooler.",
            fr: "Saisissez le nom du service, comme Spooler.",
        }),
        Field::Program => Some(Text {
            en: r"Enter the program's path, such as C:\Windows\System32\ipconfig.exe.",
            pt_br: r"Digite o caminho do programa, como C:\Windows\System32\ipconfig.exe.",
            es: r"Escribe la ruta del programa, como C:\Windows\System32\ipconfig.exe.",
            fr: r"Saisissez le chemin du programme, comme C:\Windows\System32\ipconfig.exe.",
        }),
        Field::Name | Field::Arguments => None,
    }
}

/// Parses `42` or `0x2A`.
fn parse_number(text: &str) -> Option<u64> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

impl CustomForm {
    /// Stores a text field.
    pub fn set_text(&mut self, field: Field, text: String) {
        *match field {
            Field::Title => &mut self.title,
            Field::Key => &mut self.key,
            Field::Name => &mut self.name,
            Field::Data => &mut self.data,
            Field::Service => &mut self.service,
            Field::Program => &mut self.program,
            Field::Arguments => &mut self.arguments,
        } = text;
    }

    /// The form a sent one leaves behind: nothing typed, the kind of action
    /// kept so that the next one starts where this one did.
    pub fn after_sending(&self) -> Self {
        Self { kind: self.kind, ..Self::default() }
    }

    /// Whether any text has been entered, whatever the choices say.
    pub fn has_text(&self) -> bool {
        !self.has_no_text()
    }

    /// Whether no text has been entered, whatever the choices say.
    fn has_no_text(&self) -> bool {
        [
            &self.title,
            &self.key,
            &self.name,
            &self.data,
            &self.service,
            &self.program,
            &self.arguments,
        ]
        .iter()
        .all(|text| text.is_empty())
    }

    /// Gives back what the user entered for a request the service refused,
    /// so that they can correct it rather than type it again. A form filled
    /// in since is kept: it is what the user is working on now.
    pub fn refused(&mut self, sent: Self) {
        if self.has_no_text() {
            *self = sent;
        }
    }

    /// Stores a choice.
    pub fn set_choice(&mut self, choice: Choice, index: usize) {
        *match choice {
            Choice::Kind => &mut self.kind,
            Choice::Scope => &mut self.scope,
            Choice::DataType => &mut self.data_type,
            Choice::Start => &mut self.start,
            Choice::Account => &mut self.account,
        } = index;
    }

    /// The first text the action needs that was left empty, from the top of
    /// the form down.
    fn first_empty(&self) -> Option<Field> {
        let needed = match self.kind {
            0 if self.data_type < 2 => {
                vec![(Field::Key, &self.key), (Field::Data, &self.data)]
            }
            0 => vec![(Field::Key, &self.key)],
            1 => vec![(Field::Service, &self.service)],
            _ => vec![(Field::Program, &self.program)],
        };
        std::iter::once((Field::Title, &self.title))
            .chain(needed)
            .find(|(_, text)| text.trim().is_empty())
            .map(|(field, _)| field)
    }

    fn registry_data(&self, language: Language) -> Result<RegData, String> {
        let number = || {
            parse_number(&self.data).ok_or_else(|| match language {
                Language::English => format!(
                    "Data needs a whole number such as 1 or 0x10, not \"{}\".",
                    self.data.trim()
                ),
                Language::PortugueseBrazil => format!(
                    "Os dados precisam ser um número inteiro, como 1 ou 0x10, não \"{}\".",
                    self.data.trim()
                ),
                Language::Spanish => format!("Los datos necesitan un número entero como 1 o 0x10, no \"{}\".", self.data.trim()),
                Language::French => format!("Les données doivent être un nombre entier comme 1 ou 0x10, pas «\u{a0}{}\u{a0}».", self.data.trim()),
            })
        };
        match self.data_type {
            0 => u32::try_from(number()?).map(RegData::Dword).map_err(|_| match language {
                Language::English => format!(
                    "Data needs a number from 0 to 4294967295, not {}. A large number (QWORD) holds more.",
                    self.data.trim()
                ),
                Language::PortugueseBrazil => format!(
                    "Os dados precisam ser um número de 0 a 4294967295, não {}. Um número grande (QWORD) aceita valores maiores.",
                    self.data.trim()
                ),
                Language::Spanish => format!("Los datos necesitan un número de 0 a 4294967295, no {}. Un número grande (QWORD) admite más.", self.data.trim()),
                Language::French => format!("Les données doivent être un nombre de 0 à 4294967295, pas {}. Un grand nombre (QWORD) peut en contenir davantage.", self.data.trim()),
            }),
            1 => number().map(RegData::Qword),
            2 => Ok(RegData::Sz(self.data.clone())),
            _ => Ok(RegData::Absent),
        }
    }

    fn action(&self, language: Language) -> Result<Action, String> {
        match self.kind {
            0 => Ok(Action::Registry(RegistryAction {
                scope: if self.scope == 0 { Scope::Machine } else { Scope::User },
                key: self.key.trim().trim_matches('\\').to_owned(),
                name: self.name.trim().to_owned(),
                data: self.registry_data(language)?,
            })),
            1 => Ok(Action::Service(ServiceAction {
                service: self.service.trim().to_owned(),
                start: match self.start {
                    0 => StartType::Automatic,
                    1 => StartType::AutomaticDelayed,
                    2 => StartType::Manual,
                    _ => StartType::Disabled,
                },
            })),
            _ => Ok(Action::Command(CommandAction {
                apply: CommandLine {
                    program: self.program.trim().trim_matches('"').to_owned(),
                    args: split_arguments(&self.arguments),
                },
                run_as: if self.account == 0 { RunAs::System } else { RunAs::User },
                timeout_secs: COMMAND_TIMEOUT_SECS,
                check: None,
                undo: None,
            })),
        }
    }

    /// Builds the action, or says what is wrong with the form. `is_taken`
    /// tells whether an ID is already in use.
    pub fn build(
        &self,
        is_taken: impl Fn(&str) -> bool,
        language: Language,
    ) -> Result<CustomAction, String> {
        if let Some(text) = self.first_empty().and_then(ask_for) {
            return Err(language.pick(text).to_owned());
        }
        let title = self.title.trim();
        let word = slug(title);
        if word.is_empty() {
            // The ID is made from the letters A to Z and the digits of the
            // name, so a name of other letters only can't be used.
            return Err(language
                .pick(Text {
                    en: "Name needs at least one letter from A to Z or one digit, because SysPilot builds the action's ID from it.",
                    pt_br: "O nome precisa de pelo menos uma letra de A a Z ou um dígito, pois o SysPilot cria o ID da ação a partir dele.",
                    es: "El nombre necesita al menos una letra de la A a la Z o un dígito, porque SysPilot crea el identificador de la acción a partir de él.",
                    fr: "Le nom doit contenir au moins une lettre de A à Z ou un chiffre, car SysPilot en tire l'identifiant de l'action.",
                })
                .to_owned());
        }
        // The service enforces the same limit, but its refusal is a
        // `(profile.custom[..].title): expected …` line, not a sentence.
        if title.chars().count() > CUSTOM_TITLE_MAX {
            return Err(match language {
                Language::English => {
                    format!("Name can't be longer than {CUSTOM_TITLE_MAX} characters.")
                }
                Language::PortugueseBrazil => {
                    format!("O nome não pode ter mais de {CUSTOM_TITLE_MAX} caracteres.")
                }
                Language::Spanish => {
                    format!("El nombre no puede tener más de {CUSTOM_TITLE_MAX} caracteres.")
                }
                Language::French => {
                    format!("Le nom ne peut pas dépasser {CUSTOM_TITLE_MAX} caractères.")
                }
            });
        }
        let action = self.action(language)?;
        action.validate().map_err(|invalid| refusal(&invalid, language))?;
        let base = format!("{CUSTOM_ID_PREFIX}{word}");
        let id = std::iter::once(base.clone())
            .chain((2..).map(|number| format!("{base}-{number}")))
            .find(|candidate| !is_taken(candidate))
            .unwrap_or(base);
        Ok(CustomAction {
            id,
            title: title.to_owned(),
            enabled: true,
            action,
            triggers: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_form() -> CustomForm {
        CustomForm {
            title: "Keep Num Lock on!".into(),
            scope: 1,
            key: r"\Control Panel\Keyboard\".into(),
            name: "InitialKeyboardIndicators".into(),
            data_type: 2,
            data: "2".into(),
            ..CustomForm::default()
        }
    }

    #[test]
    fn a_refused_form_comes_back_with_what_was_entered() {
        let sent = registry_form();
        let mut form = sent.after_sending();
        assert_eq!(
            form,
            CustomForm::default(),
            "(after sending): expected an empty form | received: {form:?}"
        );
        form.refused(sent.clone());
        assert_eq!(
            form, sent,
            "(refused, nothing typed since): expected the entered form back | received: {form:?}"
        );
    }

    #[test]
    fn a_refused_form_does_not_replace_one_typed_since() {
        let mut form = CustomForm { title: "Another".into(), ..CustomForm::default() };
        form.refused(registry_form());
        assert_eq!(
            form.title, "Another",
            "(refused, typing since): expected the newer entry kept | received: {form:?}"
        );
        assert!(
            form.key.is_empty(),
            "(refused, typing since): expected no mix | received: {form:?}"
        );
    }

    #[test]
    fn a_form_has_text_when_any_of_its_boxes_does_and_a_choice_is_not_text() {
        assert!(!CustomForm::default().has_text(), "(empty form): expected no text");
        let chosen = CustomForm {
            kind: 2,
            scope: 1,
            data_type: 3,
            start: 2,
            account: 1,
            ..CustomForm::default()
        };
        assert!(!chosen.has_text(), "(choices only): expected no text | received: {chosen:?}");
        for field in [
            Field::Title,
            Field::Key,
            Field::Name,
            Field::Data,
            Field::Service,
            Field::Program,
            Field::Arguments,
        ] {
            let mut form = CustomForm::default();
            form.set_text(field, "x".to_owned());
            assert!(form.has_text(), "({field:?} typed): expected text | received: {form:?}");
        }
    }

    #[test]
    fn a_sent_form_keeps_the_kind_of_action_only() {
        let sent =
            CustomForm { kind: 2, title: "Run it".into(), account: 1, ..CustomForm::default() };
        let received = sent.after_sending();
        assert_eq!(
            received,
            CustomForm { kind: 2, ..CustomForm::default() },
            "(form after sending): expected the kind kept and nothing else | received: {received:?}"
        );
    }

    #[test]
    fn registry_form_becomes_a_per_user_registry_action() {
        let custom = registry_form().build(|_| false, Language::English).unwrap();
        assert_eq!(custom.id, "custom.keep-num-lock-on");
        assert_eq!(custom.title, "Keep Num Lock on!");
        assert!(custom.enabled);
        assert_eq!(
            custom.action,
            Action::Registry(RegistryAction {
                scope: Scope::User,
                key: r"Control Panel\Keyboard".into(),
                name: "InitialKeyboardIndicators".into(),
                data: RegData::Sz("2".into()),
            })
        );
    }

    #[test]
    fn taken_id_gets_a_number() {
        let taken = ["custom.keep-num-lock-on", "custom.keep-num-lock-on-2"];
        let custom = registry_form().build(|id| taken.contains(&id), Language::English).unwrap();
        assert_eq!(custom.id, "custom.keep-num-lock-on-3");
    }

    #[test]
    fn numbers_accept_decimal_and_hex_and_reject_the_rest() {
        let mut form = registry_form();
        form.data_type = 0;
        form.data = " 0x10 ".into();
        let Action::Registry(registry) = form.build(|_| false, Language::English).unwrap().action
        else {
            panic!("(form): expected a registry action");
        };
        assert_eq!(registry.data, RegData::Dword(16));

        form.data = "ten".into();
        let refusal = form.build(|_| false, Language::English).unwrap_err();
        assert_eq!(refusal, "Data needs a whole number such as 1 or 0x10, not \"ten\".");
        form.data = "4294967296".into();
        assert_eq!(
            form.build(|_| false, Language::English).unwrap_err(),
            "Data needs a number from 0 to 4294967295, not 4294967296. A large number (QWORD) holds more."
        );
        form.data_type = 1;
        let Action::Registry(registry) = form.build(|_| false, Language::English).unwrap().action
        else {
            panic!("(form): expected a registry action");
        };
        assert_eq!(registry.data, RegData::Qword(4_294_967_296), "a QWORD holds it");
    }

    /// Regression test: a form with nothing in it was refused for its data,
    /// "not \"\"", before its name and key were looked at.
    #[test]
    fn an_empty_form_asks_for_its_texts_from_the_top_down() {
        let refused = |form: &CustomForm| form.build(|_| false, Language::English).unwrap_err();
        let mut form = CustomForm::default();
        assert_eq!(refused(&form), "Enter a name for the action.");
        form.title = "Test".into();
        assert_eq!(refused(&form), r"Enter the key, such as SOFTWARE\Vendor\Key.");
        form.key = r"SOFTWARE\Vendor".into();
        assert_eq!(refused(&form), "Enter the data, a whole number such as 1 or 0x10.");
        form.data_type = 2;
        assert!(
            form.build(|_| false, Language::English).is_ok(),
            "(empty text value): expected it taken"
        );
        form.kind = 1;
        assert_eq!(refused(&form), "Enter the service's name, such as Spooler.");
        form.kind = 2;
        assert_eq!(
            refused(&form),
            r"Enter the program's path, such as C:\Windows\System32\ipconfig.exe."
        );
        for field in [Field::Title, Field::Key, Field::Data, Field::Service, Field::Program] {
            let text = ask_for(field).expect("a sentence for a text the action needs");
            for language in Language::ALL.into_iter().filter(|other| *other != Language::English) {
                assert_ne!(language.pick(text), text.en, "({field:?} in {language:?})");
            }
        }
    }

    #[test]
    fn name_without_letters_is_refused() {
        const NEEDS_A_LETTER: &str = "Name needs at least one letter from A to Z or one digit, because SysPilot builds the action's ID from it.";
        let mut form = registry_form();
        form.title = " !!! ".into();
        let refusal = form.build(|_| false, Language::English).unwrap_err();
        assert_eq!(refusal, NEEDS_A_LETTER);
        // Letters outside A to Z give no ID either, and the message says why.
        form.title = "ação".into();
        let built = form.build(|_| false, Language::English).map(|custom| custom.id);
        assert_eq!(
            built,
            Ok("custom.a-o".to_owned()),
            "(\"ação\", A to Z letters make the ID): expected the ID built from them"
        );
        form.title = "日本語".into();
        let refusal = form.build(|_| false, Language::English).unwrap_err();
        assert_eq!(
            refusal, NEEDS_A_LETTER,
            "(\"日本語\", no A to Z letter): expected the ID sentence"
        );
    }

    #[test]
    fn name_over_the_limit_is_refused_in_a_sentence() {
        let mut form = registry_form();
        // The limit counts characters: 120 of "é" (240 bytes) still fit.
        form.title = format!("a{}", "é".repeat(CUSTOM_TITLE_MAX - 1));
        let built =
            form.build(|_| false, Language::English).map(|custom| (custom.id, custom.title));
        assert_eq!(
            built,
            Ok(("custom.a".to_owned(), form.title.clone())),
            "(Name of 120 characters): expected built with its whole Name"
        );
        form.title.push('é');
        let refusal = form.build(|_| false, Language::English).unwrap_err();
        assert_eq!(
            refusal, "Name can't be longer than 120 characters.",
            "(Name of 121 characters): expected the length sentence | received: {refusal:?}"
        );
        // Spaces around the Name are trimmed before counting.
        form.title = format!("  a{}  ", "é".repeat(CUSTOM_TITLE_MAX - 1));
        let built = form.build(|_| false, Language::English).map(|custom| custom.title);
        assert_eq!(
            built,
            Ok(form.title.trim().to_owned()),
            "(padded Name of 120 characters): expected built with the padding trimmed"
        );
    }

    /// Every refusal the service's validation can give a form is a sentence
    /// in the form's own words, not `InvalidField`'s `(field): expected …`.
    #[test]
    fn validation_refusals_are_sentences_that_name_the_forms_labels() {
        let refused = |form: CustomForm| form.build(|_| false, Language::English).unwrap_err();

        // Every way a key can be malformed gets the sentence that lists them
        // all: an empty part, a part over 255 characters and a NUL.
        let malformed = [
            r"Control Panel\\Keyboard".to_owned(),
            format!(r"Control Panel\{}", "k".repeat(256)),
            "a\0b".into(),
        ];
        for key in malformed {
            let mut form = registry_form();
            form.key = key.clone();
            assert_eq!(
                refused(form),
                r"Key needs a path below the hive, like SOFTWARE\Vendor\Key, with no empty parts, no part longer than 255 characters and no NUL character.",
                "(key): received {key:?}"
            );
        }

        let mut with_hive = registry_form();
        with_hive.key = r"HKEY_CURRENT_USER\Control Panel".into();
        assert_eq!(
            refused(with_hive),
            "Key starts with a hive such as HKEY_LOCAL_MACHINE. Leave it out and choose the hive under Where."
        );

        let slash = CustomForm {
            title: "x".into(),
            kind: 1,
            service: r"A\B".into(),
            ..CustomForm::default()
        };
        const SERVICE_NAME: &str = "Service name needs the service's key name, such as Spooler, not its display name. It can't be longer than 256 characters or contain a slash or backslash.";
        assert_eq!(
            refused(slash),
            SERVICE_NAME,
            "(service with a backslash): expected the service name sentence"
        );
        // A name over the limit gets the same sentence, which names the limit.
        let long = CustomForm {
            title: "x".into(),
            kind: 1,
            service: "s".repeat(257),
            ..CustomForm::default()
        };
        assert_eq!(
            refused(long),
            SERVICE_NAME,
            "(service of 257 characters): expected the sentence that names the length limit"
        );

        let bare = CustomForm {
            title: "x".into(),
            kind: 2,
            program: "ipconfig.exe".into(),
            ..CustomForm::default()
        };
        const PROGRAM_ROOT: &str = r"Program needs a path that starts with a drive or a variable, such as C:\Windows\System32\ipconfig.exe or %SystemRoot%\System32\ipconfig.exe, with no quotation marks inside it.";
        assert_eq!(
            refused(bare),
            PROGRAM_ROOT,
            "(bare program name): expected the rooted path sentence"
        );
        // A network path is a full path too, so the sentence must not say
        // "full path" and leave the user wondering what was wrong.
        let network = CustomForm {
            title: "x".into(),
            kind: 2,
            program: r"\\server\share\tool.exe".into(),
            ..CustomForm::default()
        };
        assert_eq!(
            refused(network),
            PROGRAM_ROOT,
            "(network program path): expected the drive or variable rule, which doesn't say \"full path\""
        );

        let nul_argument = CustomForm {
            title: "x".into(),
            kind: 2,
            program: r"C:\x.exe".into(),
            arguments: "a\0b".into(),
            ..CustomForm::default()
        };
        assert_eq!(refused(nul_argument), "Arguments can't contain a NUL character.");
    }

    #[test]
    fn a_refusal_without_its_own_sentence_still_reads_as_one() {
        let unknown = InvalidField {
            field: "power".into(),
            expected: "at least one of ac and dc",
            received: "neither".into(),
        };
        let text = refusal(&unknown, Language::English);
        assert_eq!(text, "A value in the form isn't valid: expected at least one of ac and dc.");
        assert!(!text.contains('|') && !text.starts_with('('), "{text}");
    }

    #[test]
    fn service_and_command_forms_build_their_actions() {
        let service = CustomForm {
            title: "No print spooler".into(),
            kind: 1,
            service: " Spooler ".into(),
            start: 3,
            ..CustomForm::default()
        };
        assert_eq!(
            service.build(|_| false, Language::English).unwrap().action,
            Action::Service(ServiceAction {
                service: "Spooler".into(),
                start: StartType::Disabled
            })
        );

        let command = CustomForm {
            title: "Flush DNS".into(),
            kind: 2,
            program: r#""C:\Windows\System32\ipconfig.exe""#.into(),
            arguments: "/flushdns".into(),
            account: 1,
            ..CustomForm::default()
        };
        let Action::Command(action) = command.build(|_| false, Language::English).unwrap().action
        else {
            panic!("(form): expected a command action");
        };
        assert_eq!(action.apply.program, r"C:\Windows\System32\ipconfig.exe");
        assert_eq!(action.apply.args, ["/flushdns"]);
        assert_eq!(action.run_as, RunAs::User);
    }

    #[test]
    fn arguments_split_at_spaces_outside_quotes() {
        assert_eq!(split_arguments(r#"/a  "two words" c"d e""#), ["/a", "two words", "cd e"]);
        assert_eq!(split_arguments(r#""" x"#), ["", "x"]);
        assert!(split_arguments("   ").is_empty());
    }

    #[test]
    fn fields_and_choices_are_stored_by_name() {
        let mut form = CustomForm::default();
        form.set_text(Field::Program, "p".into());
        form.set_text(Field::Title, "t".into());
        form.set_choice(Choice::Kind, 2);
        form.set_choice(Choice::Account, 1);
        assert_eq!((form.program.as_str(), form.title.as_str()), ("p", "t"));
        assert_eq!((form.kind, form.account), (2, 1));
    }

    #[test]
    fn slugs_are_short_lowercase_words() {
        assert_eq!(slug("  Hello,  World! "), "hello-world");
        assert_eq!(slug("Ünïcode only: é"), "n-code-only");
        // "long-word-" repeated, cut at 48 characters: four of them and the
        // first eight characters of the fifth.
        assert_eq!(
            slug(&"long word ".repeat(20)),
            "long-word-long-word-long-word-long-word-long-wor"
        );
    }

    /// Dashes at the end are dropped whether they stand there before the cut
    /// or the cut leaves them there.
    #[test]
    fn slugs_never_end_in_a_dash() {
        let word = "a".repeat(47);
        let received = [
            slug("abc!!!"),
            slug(&format!("{word}!x")),
            slug(&format!("{word}x!")),
            slug(&format!("{word}!!")),
            slug(&format!("{word}x!!")),
            slug(&format!("{word}!")),
        ];
        let expected = [
            "abc".to_owned(),
            word.clone(),
            format!("{word}x"),
            word.clone(),
            format!("{word}x"),
            word,
        ];
        assert_eq!(received, expected, "(slug): expected no trailing dash, cut or not");
    }

    #[test]
    fn portuguese_brazil_form_choices_and_errors_are_localized() {
        let pt = Language::PortugueseBrazil;
        assert_eq!(kinds(pt)[0], "Valor do registro");
        assert_eq!(accounts(pt)[1], "O usuário conectado");
        let mut form = registry_form();
        form.title = " !!! ".into();
        let error = form.build(|_| false, pt).unwrap_err();
        assert!(error.starts_with("O nome precisa de pelo menos uma letra"), "{error}");
    }
}
