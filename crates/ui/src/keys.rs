//! What Enter and Escape do in the app's text boxes (decision 62).
//!
//! The toolkit reports a key press with its code, whether it is a repeat and
//! which modifiers are held ([`TextBoxKey::pressed`]). Each box then answers two
//! questions from the state of its page: may Enter confirm, and may Escape
//! cancel ([`Keys`]). What a confirm or a cancel *is* stays with the page,
//! as a message it already has for a button. [`crate::widgets::on_enter_escape`]
//! joins the two; nothing here needs a window.
//!
//! The dialogs are not here: a `ContentDialog` handles its keys itself, and
//! which button Enter presses is `Dialog::default_button` in `app.rs`.

use windows_reactor::{InputModifiers, VirtualKey};

use crate::form::CustomForm;
use crate::model::power as power_model;

/// A key the text boxes act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextBoxKey {
    /// Enter, which confirms where a form or box has one obvious action.
    Enter,
    /// Escape, which cancels or clears.
    Escape,
}

impl TextBoxKey {
    /// The key a press is, or `None` for one the boxes leave alone: any other
    /// key, a repeat of a key held down (one Enter must not add two plans,
    /// the second of which would only report a form left empty by the first)
    /// and a press with Shift, Control, Alt or the Windows key held.
    pub fn pressed(key: VirtualKey, repeat: bool, modifiers: InputModifiers) -> Option<Self> {
        if repeat || modifiers != InputModifiers::NONE {
            return None;
        }
        match key {
            VirtualKey::ENTER => Some(Self::Enter),
            VirtualKey::ESCAPE => Some(Self::Escape),
            _ => None,
        }
    }
}

/// Whether a press is Ctrl+F, which goes to the title bar's find box.
pub fn is_find(key: VirtualKey, modifiers: InputModifiers) -> bool {
    key == VirtualKey::F && modifiers == InputModifiers::CONTROL
}

/// Which of the two keys do something in a box right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keys {
    /// Enter does what the box's button does.
    pub confirm: bool,
    /// Escape cancels, or clears what was typed.
    pub cancel: bool,
}

impl Keys {
    /// Whether `key` does something: the box takes the press, and a press
    /// that does nothing is left for whatever else listens.
    pub fn acts_on(self, key: TextBoxKey) -> bool {
        match key {
            TextBoxKey::Enter => self.confirm,
            TextBoxKey::Escape => self.cancel,
        }
    }
}

/// The tweak filter. Its text applies as it is typed, so there is nothing to
/// confirm; Escape clears it once it holds something.
pub fn filter(text: &str) -> Keys {
    Keys { confirm: false, cancel: !text.is_empty() }
}

/// The text boxes of the custom action form. Enter does what "Add and turn
/// on" does, which tells the user what is missing when the form isn't
/// complete; Escape clears what was typed once there is something.
pub fn custom_form(form: &CustomForm, can_change: bool) -> Keys {
    Keys { confirm: can_change, cancel: form.has_text() }
}

/// The box a plan's new name is entered in. Enter saves when the Save button
/// would be enabled; Escape is Cancel.
pub fn rename_plan(can_change: bool, savable: bool) -> Keys {
    Keys { confirm: can_change && savable, cancel: true }
}

/// The box the name of a new plan is entered in. Enter adds when the Add
/// button would be enabled (`problem`: the name is one Windows or another plan
/// rules out); Escape clears the name once it holds something.
pub fn add_plan(can_change: bool, name: &str, problem: bool) -> Keys {
    Keys {
        confirm: can_change && power_model::name_entered(name) && !problem,
        cancel: !name.is_empty(),
    }
}

/// The box of the maximum operation recorder files. Enter does what Save
/// does when Save is enabled (`savable`), which says so when the number is
/// out of range; Escape puts back the reported number once the box was
/// `edited`.
pub fn max_operation_files(savable: bool, edited: bool) -> Keys {
    Keys { confirm: savable, cancel: edited }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::form::Field;

    #[test]
    fn only_ctrl_f_goes_to_the_find_box() {
        assert!(is_find(VirtualKey::F, InputModifiers::CONTROL));
        assert!(!is_find(VirtualKey::F, InputModifiers::NONE), "(F alone): expected a letter");
        assert!(!is_find(VirtualKey::E, InputModifiers::CONTROL), "(Ctrl+E): expected nothing");
        let mut more = InputModifiers::CONTROL;
        more |= InputModifiers::SHIFT;
        assert!(!is_find(VirtualKey::F, more), "(Ctrl+Shift+F): expected nothing");
    }

    #[test]
    fn the_max_files_box_saves_on_enter_when_save_is_enabled_and_reverts_an_edit_on_escape() {
        for (savable, edited, expected) in [
            (true, true, Keys { confirm: true, cancel: true }),
            (true, false, Keys { confirm: true, cancel: false }),
            (false, true, Keys { confirm: false, cancel: true }),
            (false, false, Keys { confirm: false, cancel: false }),
        ] {
            let received = max_operation_files(savable, edited);
            assert_eq!(
                received, expected,
                "(savable {savable}, edited {edited}): expected {expected:?} | received: {received:?}"
            );
        }
    }

    fn press(key: VirtualKey) -> Option<TextBoxKey> {
        TextBoxKey::pressed(key, false, InputModifiers::NONE)
    }

    #[test]
    fn enter_and_escape_are_the_only_keys_taken() {
        assert_eq!(press(VirtualKey::ENTER), Some(TextBoxKey::Enter));
        assert_eq!(press(VirtualKey::ESCAPE), Some(TextBoxKey::Escape));
        for other in [VirtualKey::TAB, VirtualKey::SPACE, VirtualKey::A, VirtualKey::DELETE] {
            let received = press(other);
            assert_eq!(
                received, None,
                "(key {other:?}): expected it left alone | received: {received:?}"
            );
        }
    }

    #[test]
    fn a_held_key_is_one_press_and_a_chord_is_not_a_press() {
        for key in [VirtualKey::ENTER, VirtualKey::ESCAPE] {
            let received = TextBoxKey::pressed(key, true, InputModifiers::NONE);
            assert_eq!(
                received, None,
                "(repeat of {key:?}): expected it ignored | received: {received:?}"
            );
            for modifier in [
                InputModifiers::SHIFT,
                InputModifiers::CONTROL,
                InputModifiers::ALT,
                InputModifiers::WINDOWS,
            ] {
                let received = TextBoxKey::pressed(key, false, modifier);
                assert_eq!(
                    received, None,
                    "({key:?} with {modifier:?}): expected it ignored | received: {received:?}"
                );
            }
        }
    }

    #[test]
    fn a_box_takes_only_the_presses_that_do_something() {
        let nothing = Keys { confirm: false, cancel: false };
        let both = Keys { confirm: true, cancel: true };
        let enter_only = Keys { confirm: true, cancel: false };
        for (keys, key, expected) in [
            (nothing, TextBoxKey::Enter, false),
            (nothing, TextBoxKey::Escape, false),
            (both, TextBoxKey::Enter, true),
            (both, TextBoxKey::Escape, true),
            (enter_only, TextBoxKey::Enter, true),
            (enter_only, TextBoxKey::Escape, false),
        ] {
            let received = keys.acts_on(key);
            assert_eq!(
                received, expected,
                "({keys:?}, {key:?}): expected {expected} | received: {received}"
            );
        }
    }

    #[test]
    fn the_filter_has_nothing_to_confirm_and_escape_clears_it() {
        assert_eq!(filter(""), Keys { confirm: false, cancel: false });
        assert_eq!(filter("tele"), Keys { confirm: false, cancel: true });
        // Spaces are text too: the box shows them, so Escape empties it.
        assert_eq!(filter(" "), Keys { confirm: false, cancel: true });
    }

    #[test]
    fn the_custom_form_adds_on_enter_for_an_administrator_and_clears_on_escape() {
        let mut form = CustomForm::default();
        assert_eq!(
            custom_form(&form, true),
            Keys { confirm: true, cancel: false },
            "(empty form): expected Enter to add (and report what is missing), Escape to do nothing"
        );
        form.set_text(Field::Title, "Keep Num Lock on".to_owned());
        assert_eq!(custom_form(&form, true), Keys { confirm: true, cancel: true });
        // Without administrator rights the Add button is disabled; Enter can't
        // do what it can't.
        assert_eq!(
            custom_form(&form, false),
            Keys { confirm: false, cancel: true },
            "(standard user): expected no Enter"
        );
        // A choice alone is not text: nothing to clear.
        let chosen = CustomForm { kind: 2, ..CustomForm::default() };
        assert!(!custom_form(&chosen, true).cancel, "(choice only): expected Escape to do nothing");
    }

    #[test]
    fn renaming_saves_on_enter_when_save_is_enabled_and_always_cancels_on_escape() {
        assert_eq!(rename_plan(true, true), Keys { confirm: true, cancel: true });
        assert_eq!(
            rename_plan(true, false),
            Keys { confirm: false, cancel: true },
            "(name unchanged or refused): expected no Enter, Escape still cancels"
        );
        assert_eq!(rename_plan(false, true), Keys { confirm: false, cancel: true });
    }

    #[test]
    fn a_new_plan_is_added_on_enter_when_add_is_enabled_and_the_name_clears_on_escape() {
        assert_eq!(add_plan(true, "Quiet", false), Keys { confirm: true, cancel: true });
        assert_eq!(
            add_plan(true, "", false),
            Keys { confirm: false, cancel: false },
            "(no name): expected nothing to do"
        );
        assert_eq!(
            add_plan(true, "   ", false),
            Keys { confirm: false, cancel: true },
            "(blank name): expected no Enter, Escape empties the box"
        );
        assert_eq!(
            add_plan(true, "Quiet", true),
            Keys { confirm: false, cancel: true },
            "(name ruled out): expected no Enter"
        );
        assert_eq!(add_plan(false, "Quiet", false), Keys { confirm: false, cancel: true });
    }
}
