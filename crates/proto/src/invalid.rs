//! The error every validation in this crate returns: which field, what a
//! valid value looks like, and what was received.

use std::fmt;

/// Why an [`Action`](crate::action::Action), trigger list, power or time and
/// language configuration or change is not acceptable. It is never sent or
/// stored: the service turns it into a response, and the app into a sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidField {
    /// Where, e.g. `registry.key`, `battery-plan` or `language[pt-BR].keyboard`.
    pub field: String,
    /// What a valid value looks like.
    pub expected: &'static str,
    /// The rejected value.
    pub received: String,
}

impl fmt::Display for InvalidField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({}): expected {} | received: {:?}", self.field, self.expected, self.received)
    }
}

impl std::error::Error for InvalidField {}

/// An [`InvalidField`] for `field`, which the value `received` broke.
pub(crate) fn invalid(
    field: impl Into<String>,
    expected: &'static str,
    received: impl ToString,
) -> InvalidField {
    InvalidField { field: field.into(), expected, received: received.to_string() }
}

/// Whether `text` follows the rules a name shares wherever it is kept: not
/// blank, at most `max` characters, no control characters.
pub(crate) fn is_plain_name(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_names_the_field_what_was_expected_and_what_was_received() {
        let error = invalid("battery-plan", "a lower-case plan GUID", "{ABC}");
        assert_eq!(
            error.to_string(),
            r#"(battery-plan): expected a lower-case plan GUID | received: "{ABC}""#,
            "(InvalidField display): expected the shape every validation message has"
        );
    }

    #[test]
    fn a_number_is_received_as_its_text() {
        let error = invalid(String::from("value"), "at most 256 values", 300);
        assert_eq!(error.received, "300", "(received): expected the number as text");
    }

    #[test]
    fn a_plain_name_is_not_blank_not_too_long_and_has_no_control_characters() {
        assert!(is_plain_name("Quiet", 5), "(Quiet, max 5): expected it plain");
        assert!(
            is_plain_name(&"é".repeat(4), 4),
            "(four characters, max 4): counted as characters"
        );
        for (text, why) in [
            ("", "empty"),
            ("   ", "blank"),
            ("Quiet!", "one character over"),
            ("a\nb", "a line break"),
            ("a\u{0}b", "a NUL"),
        ] {
            assert!(!is_plain_name(text, 5), "({text:?}): expected it refused as {why}");
        }
    }
}
