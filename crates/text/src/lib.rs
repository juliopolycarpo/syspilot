//! Localized UI text and language selection for SysPilot's user-facing
//! programs (`syspilot` and `syspilot-companion`).
//!
//! The service stays language-neutral and a release of it never links this
//! crate (a debug build does, through `ctl`): keeping all translations here
//! leaves the resident service's size budget untouched.
//! Every string table matches exhaustively on [`Language`], so adding a
//! language turns every missing translation into a compile error.

#[cfg(feature = "catalog")]
pub mod catalog;
pub mod companion;
pub mod detect;
pub mod format;
pub mod mmagent;
pub mod update;

use serde::{Deserialize, Serialize};

/// A language SysPilot is translated into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Language {
    /// US English, the source language and fallback.
    #[default]
    English,
    /// Brazilian Portuguese (`pt-BR`).
    PortugueseBrazil,
    /// Spanish (`es`), neutral for Spain and Latin America.
    Spanish,
    /// French (`fr`).
    French,
}

impl Language {
    /// Every supported language, in display order: by its own name.
    pub const ALL: [Self; 4] = [Self::English, Self::Spanish, Self::French, Self::PortugueseBrazil];

    /// Short kebab-case tag used on the command line and in preferences.
    pub fn tag(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::PortugueseBrazil => "pt-br",
            Self::Spanish => "es",
            Self::French => "fr",
        }
    }

    /// Reads a tag written by [`Self::tag`].
    pub fn parse_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|language| language.tag() == tag)
    }

    /// The tags of every language, as an error message lists what it
    /// expected: `en | es | fr | pt-br`.
    pub fn tags() -> String {
        Self::ALL.map(Self::tag).join(" | ")
    }

    /// Name of this language written in itself, so a user who switched to a
    /// language they can't read can still find their own back.
    pub fn native_name(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::PortugueseBrazil => "Português (Brasil)",
            Self::Spanish => "Español",
            Self::French => "Français",
        }
    }

    /// Picks the first supported language from Windows' preferred UI
    /// languages, or [`Self::English`] when none match.
    pub fn from_windows_list(tags: &[String]) -> Self {
        detect::choose(tags)
    }

    /// Picks the language for the current Windows user.
    pub fn from_windows() -> Self {
        Self::from_windows_list(&detect::windows_ui_languages())
    }

    /// Selects this language's value from `text`.
    pub fn pick<T>(self, text: Text<T>) -> T {
        match self {
            Self::English => text.en,
            Self::PortugueseBrazil => text.pt_br,
            Self::Spanish => text.es,
            Self::French => text.fr,
        }
    }
}

/// One piece of text in every [`Language`], each in a field named after its
/// language.
///
/// A struct literal must name every field, so adding a language turns every
/// literal into a compile error until it is translated, and a translation
/// can't slip into another language's place the way it could between
/// positional arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Text<T> {
    /// US English, the source text.
    pub en: T,
    /// Brazilian Portuguese.
    pub pt_br: T,
    /// Spanish.
    pub es: T,
    /// French.
    pub fr: T,
}

/// The language preference the user chose in Settings or passed on the
/// command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum LanguageChoice {
    /// Follow the Windows display language.
    #[default]
    #[serde(rename = "system")]
    System,
    /// Always US English.
    #[serde(rename = "en")]
    English,
    /// Always Brazilian Portuguese.
    #[serde(rename = "pt-br")]
    PortugueseBrazil,
    /// Always Spanish.
    #[serde(rename = "es")]
    Spanish,
    /// Always French.
    #[serde(rename = "fr")]
    French,
}

impl LanguageChoice {
    /// Every choice, in display order: the Windows setting, then each
    /// language in [`Language::ALL`]'s order.
    pub const ALL: [Self; 5] =
        [Self::System, Self::English, Self::Spanish, Self::French, Self::PortugueseBrazil];

    /// The value on the command line and in `app.toml`.
    pub fn argument(self) -> &'static str {
        self.fixed().map_or("system", Language::tag)
    }

    /// Reads a value written by [`Self::argument`].
    pub fn parse(argument: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.argument() == argument)
    }

    /// The arguments of every choice, as an error message lists what it
    /// expected: `system | en | es | fr | pt-br`.
    pub fn arguments() -> String {
        Self::ALL.map(Self::argument).join(" | ")
    }

    /// The language this choice always uses, or `None` for
    /// [`Self::System`].
    pub fn fixed(self) -> Option<Language> {
        match self {
            Self::System => None,
            Self::English => Some(Language::English),
            Self::PortugueseBrazil => Some(Language::PortugueseBrazil),
            Self::Spanish => Some(Language::Spanish),
            Self::French => Some(Language::French),
        }
    }

    /// Display label in the language selector. Explicit languages stay in
    /// their own script; `System` follows the active `language`.
    pub fn label(self, language: Language) -> &'static str {
        match self.fixed() {
            Some(fixed) => fixed.native_name(),
            None => language.pick(Text {
                en: "Use Windows setting",
                pt_br: "Usar configuração do Windows",
                es: "Usar la configuración de Windows",
                fr: "Utiliser le paramètre de Windows",
            }),
        }
    }

    /// Resolves this choice against `windows_languages`.
    pub fn resolve(self, windows_languages: &[String]) -> Language {
        self.fixed().unwrap_or_else(|| Language::from_windows_list(windows_languages))
    }

    /// Resolves this choice for the current Windows user, querying Windows
    /// only when set to [`Self::System`].
    pub fn resolve_for_system(self) -> Language {
        self.fixed().unwrap_or_else(Language::from_windows)
    }
}

impl From<Language> for LanguageChoice {
    fn from(language: Language) -> Self {
        match language {
            Language::English => Self::English,
            Language::PortugueseBrazil => Self::PortugueseBrazil,
            Language::Spanish => Self::Spanish,
            Language::French => Self::French,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_survives_its_tag() {
        for language in Language::ALL {
            assert_eq!(Language::parse_tag(language.tag()), Some(language), "{language:?}");
            assert!(!language.native_name().is_empty(), "{language:?}");
        }
        for other in ["", "EN", "pt-BR", "pt", "es-ES", "fr-FR", "de", "system"] {
            assert_eq!(
                Language::parse_tag(other),
                None,
                "(language tag): expected {other:?} to be refused | received: a language"
            );
        }
        assert_eq!(Language::tags(), "en | es | fr | pt-br");
    }

    #[test]
    fn pick_returns_the_field_named_after_the_language() {
        let text = Text { en: "Home", pt_br: "Início", es: "Inicio", fr: "Accueil" };
        for (language, expected) in [
            (Language::English, "Home"),
            (Language::PortugueseBrazil, "Início"),
            (Language::Spanish, "Inicio"),
            (Language::French, "Accueil"),
        ] {
            assert_eq!(
                language.pick(text),
                expected,
                "({language:?} pick): expected {expected:?} | received another language's text"
            );
        }
    }

    #[test]
    fn every_language_choice_survives_its_argument() {
        for choice in LanguageChoice::ALL {
            assert_eq!(LanguageChoice::parse(choice.argument()), Some(choice), "{choice:?}");
            assert_eq!(
                choice.fixed().map(LanguageChoice::from).unwrap_or(LanguageChoice::System),
                choice,
                "({choice:?}): expected its language to choose it again"
            );
        }
        for other in ["", "System", "EN", "pt-BR", "es-ES", "de"] {
            assert_eq!(
                LanguageChoice::parse(other),
                None,
                "(language choice): expected {other:?} to be refused | received: a choice"
            );
        }
        assert_eq!(LanguageChoice::arguments(), "system | en | es | fr | pt-br");
    }

    #[test]
    fn explicit_choice_overrides_windows_languages() {
        let pt = vec!["pt-BR".to_owned()];
        let en = vec!["en-US".to_owned()];
        let fr = vec!["fr-CA".to_owned()];
        assert_eq!(LanguageChoice::English.resolve(&pt), Language::English);
        assert_eq!(LanguageChoice::PortugueseBrazil.resolve(&en), Language::PortugueseBrazil);
        assert_eq!(LanguageChoice::Spanish.resolve(&fr), Language::Spanish);
        assert_eq!(LanguageChoice::French.resolve(&en), Language::French);
        assert_eq!(LanguageChoice::System.resolve(&pt), Language::PortugueseBrazil);
        assert_eq!(LanguageChoice::System.resolve(&en), Language::English);
        assert_eq!(LanguageChoice::System.resolve(&fr), Language::French);
    }

    #[test]
    fn system_label_follows_active_language_and_explicit_names_stay_native() {
        for (active, expected) in [
            (Language::English, "Use Windows setting"),
            (Language::PortugueseBrazil, "Usar configuração do Windows"),
            (Language::Spanish, "Usar la configuración de Windows"),
            (Language::French, "Utiliser le paramètre de Windows"),
        ] {
            assert_eq!(LanguageChoice::System.label(active), expected, "({active:?})");
        }
        for active in Language::ALL {
            for (choice, native) in [
                (LanguageChoice::English, "English"),
                (LanguageChoice::PortugueseBrazil, "Português (Brasil)"),
                (LanguageChoice::Spanish, "Español"),
                (LanguageChoice::French, "Français"),
            ] {
                assert_eq!(choice.label(active), native, "({choice:?} in {active:?})");
            }
        }
    }
}
