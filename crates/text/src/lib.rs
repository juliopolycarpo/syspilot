//! Localized UI text and language selection for SysPilot's user-facing
//! programs (`syspilot` and `syspilot-companion`).
//!
//! The service stays language-neutral and never links this crate: keeping all
//! translations here leaves the resident service's size budget untouched.
//! Every string table matches exhaustively on [`Language`], so adding a
//! language turns every missing translation into a compile error.

#[cfg(feature = "catalog")]
pub mod catalog;
pub mod companion;
pub mod detect;
pub mod format;

use serde::{Deserialize, Serialize};

/// A language SysPilot is translated into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Language {
    /// US English, the source language and fallback.
    #[default]
    English,
    /// Brazilian Portuguese (`pt-BR`).
    PortugueseBrazil,
}

impl Language {
    /// Every supported language, in display order.
    pub const ALL: [Self; 2] = [Self::English, Self::PortugueseBrazil];

    /// Short kebab-case tag used on the command line and in preferences.
    pub fn tag(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::PortugueseBrazil => "pt-br",
        }
    }

    /// Reads a tag written by [`Self::tag`].
    pub fn parse_tag(tag: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|language| language.tag() == tag)
    }

    /// BCP-47 tag of this language (`en-US`, `pt-BR`).
    pub fn bcp47(self) -> &'static str {
        match self {
            Self::English => "en-US",
            Self::PortugueseBrazil => "pt-BR",
        }
    }

    /// Name of this language written in itself, so a user who switched to a
    /// language they can't read can still find their own back.
    pub fn native_name(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::PortugueseBrazil => "Português (Brasil)",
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
}

impl LanguageChoice {
    /// Every choice, in display order.
    pub const ALL: [Self; 3] = [Self::System, Self::English, Self::PortugueseBrazil];

    /// The value on the command line and in `app.toml`.
    pub fn argument(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::English => "en",
            Self::PortugueseBrazil => "pt-br",
        }
    }

    /// Reads a value written by [`Self::argument`].
    pub fn parse(argument: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.argument() == argument)
    }

    /// Display label in the language selector. Explicit languages stay in
    /// their own script; `System` follows the active `language`.
    pub fn label(self, language: Language) -> &'static str {
        match self {
            Self::System => match language {
                Language::English => "Use Windows setting",
                Language::PortugueseBrazil => "Usar configuração do Windows",
            },
            Self::English => Language::English.native_name(),
            Self::PortugueseBrazil => Language::PortugueseBrazil.native_name(),
        }
    }

    /// Resolves this choice against `windows_languages`.
    pub fn resolve(self, windows_languages: &[String]) -> Language {
        match self {
            Self::System => Language::from_windows_list(windows_languages),
            Self::English => Language::English,
            Self::PortugueseBrazil => Language::PortugueseBrazil,
        }
    }

    /// Resolves this choice for the current Windows user, querying Windows
    /// only when set to [`Self::System`].
    pub fn resolve_for_system(self) -> Language {
        match self {
            Self::System => Language::from_windows(),
            Self::English => Language::English,
            Self::PortugueseBrazil => Language::PortugueseBrazil,
        }
    }
}

impl From<Language> for LanguageChoice {
    fn from(language: Language) -> Self {
        match language {
            Language::English => Self::English,
            Language::PortugueseBrazil => Self::PortugueseBrazil,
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
            assert!(!language.bcp47().is_empty(), "{language:?}");
            assert!(!language.native_name().is_empty(), "{language:?}");
        }
        for other in ["", "EN", "pt-BR", "pt", "fr", "system"] {
            assert_eq!(
                Language::parse_tag(other),
                None,
                "(language tag): expected {other:?} to be refused | received: a language"
            );
        }
    }

    #[test]
    fn pick_returns_the_field_named_after_the_language() {
        let text = Text { en: "Home", pt_br: "Início" };
        for (language, expected) in
            [(Language::English, "Home"), (Language::PortugueseBrazil, "Início")]
        {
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
        }
        for other in ["", "System", "EN", "pt-BR", "es"] {
            assert_eq!(
                LanguageChoice::parse(other),
                None,
                "(language choice): expected {other:?} to be refused | received: a choice"
            );
        }
    }

    #[test]
    fn explicit_choice_overrides_windows_languages() {
        let pt = vec!["pt-BR".to_owned()];
        let en = vec!["en-US".to_owned()];
        assert_eq!(LanguageChoice::English.resolve(&pt), Language::English);
        assert_eq!(LanguageChoice::PortugueseBrazil.resolve(&en), Language::PortugueseBrazil);
        assert_eq!(LanguageChoice::System.resolve(&pt), Language::PortugueseBrazil);
        assert_eq!(LanguageChoice::System.resolve(&en), Language::English);
    }

    #[test]
    fn system_label_follows_active_language_and_explicit_names_stay_native() {
        assert_eq!(LanguageChoice::System.label(Language::English), "Use Windows setting");
        assert_eq!(
            LanguageChoice::System.label(Language::PortugueseBrazil),
            "Usar configuração do Windows"
        );
        for active in Language::ALL {
            assert_eq!(LanguageChoice::English.label(active), "English");
            assert_eq!(LanguageChoice::PortugueseBrazil.label(active), "Português (Brasil)");
        }
    }
}
