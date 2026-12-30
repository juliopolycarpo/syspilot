//! Callbacks whose message depends on nothing but a key.
//!
//! The reactor skips a subtree whose properties are the same as in the last
//! draw, and two callbacks are the same only if one is a clone of the other
//! (or both came from a mapper that captures nothing). `ViewContext::message`
//! and a `ViewContext::callback` that captures an ID make a new callback on
//! every draw, so a page that draws every second, as the ones with readings
//! do, or on every key or slider step, as the lists and the tuning page do,
//! reconciled all of its buttons and switches every time. A [`Press`] or a
//! [`Flip`] names such a control, and [`Presses`] hands out the one callback
//! made for it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hash;

use windows_reactor::Callback;

use super::{Message, Page, PowerInput};

/// What a button does when it is clicked, for the buttons on pages that
/// draw with every reading or every key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Press {
    /// Go to a page.
    Go(Page),
    /// Go to the row of the entry with this ID, on a page.
    GoToEntry(Page, String),
    /// Open a web page.
    OpenLink(String),
    /// Hide (`true`) or show again a sensor, by key.
    HideSensor(String, bool),
    /// "Apply again" on the tweak with this ID.
    Reapply(String),
    /// "Remove" on the custom action with this ID.
    AskRemoveCustom(String),
    /// "Remove" on the tuning device with this key.
    RemoveTuning(String),
    /// A button of the Power page that names a plan.
    Power(PowerInput),
}

impl Press {
    /// The message the click sends.
    pub fn message(&self) -> Message {
        match self {
            Self::Go(page) => Message::Go(*page),
            Self::GoToEntry(page, id) => Message::GoToEntry(*page, id.clone()),
            Self::OpenLink(link) => Message::OpenLink(link.clone()),
            Self::HideSensor(key, hide) => Message::HideSensor(key.clone(), *hide),
            Self::Reapply(id) => Message::Reapply(id.clone()),
            Self::AskRemoveCustom(id) => Message::AskRemoveCustom(id.clone()),
            Self::RemoveTuning(key) => Message::RemoveTuning(key.clone()),
            Self::Power(input) => Message::Power(input.clone()),
        }
    }
}

/// What a switch or an expander does when it is flipped, by the key of what
/// it belongs to. Its callback takes whether it is on or open.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Flip {
    /// The expander that folds the further readings of a device, by name.
    Unfold(String),
    /// The expander of a tweak's details, by ID.
    ShowDetails(String),
    /// A tweak's switch, by ID.
    Toggle(String),
    /// A custom action's switch, by ID.
    ToggleCustom(String),
    /// A tuning device's switch, by key.
    TuningEnabled(String),
}

impl Flip {
    /// The message the flip sends, with `on` as the switch or expander
    /// reports it.
    pub fn message(&self, on: bool) -> Message {
        match self {
            Self::Unfold(device) => Message::Unfold(device.clone(), on),
            Self::ShowDetails(id) => Message::ShowDetails(id.clone(), on),
            Self::Toggle(id) => Message::Toggle(id.clone(), on),
            Self::ToggleCustom(id) => Message::ToggleCustom(id.clone(), on),
            Self::TuningEnabled(key) => Message::TuningEnabled(key.clone(), on),
        }
    }
}

/// The callbacks of a tuning value's slider and number box.
pub type TunedCallbacks = (Callback<f64>, Callback<Option<f64>>);

/// What was made for each key so far.
struct Memo<K, V>(RefCell<HashMap<K, V>>);

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self(RefCell::default())
    }
}

impl<K: Hash + Eq + Clone, V: Clone> Memo<K, V> {
    /// What was made for `key`, or what `make` makes the first time.
    fn get_or_make(&self, key: &K, make: impl FnOnce() -> V) -> V {
        let mut made = self.0.borrow_mut();
        if let Some(found) = made.get(key) {
            return found.clone();
        }
        let value = make();
        made.insert(key.clone(), value.clone());
        value
    }
}

/// The callbacks made so far: one per [`Press`], one per [`Flip`], one pair
/// per tuning value, one per language for the list that adds a keyboard to
/// it and one per tweak for the list of its choices.
#[derive(Default)]
pub(super) struct Presses {
    presses: Memo<Press, Callback<()>>,
    flips: Memo<Flip, Callback<bool>>,
    tuned: Memo<(String, String), TunedCallbacks>,
    keyboards: Memo<String, Callback<Option<usize>>>,
    choices: Memo<String, Callback<Option<usize>>>,
}

impl Presses {
    /// The callback for `press`. `make` turns the click's message into a
    /// callback the first time, and is not asked again for the same press.
    pub fn callback(
        &self,
        press: Press,
        make: impl FnOnce(Message) -> Callback<()>,
    ) -> Callback<()> {
        self.presses.get_or_make(&press, || make(press.message()))
    }

    /// The callback for `flip`. `make` builds it from the flip the first
    /// time, and is not asked again for the same flip.
    pub fn flip(&self, flip: Flip, make: impl FnOnce(Flip) -> Callback<bool>) -> Callback<bool> {
        self.flips.get_or_make(&flip, || make(flip.clone()))
    }

    /// The callbacks of the slider and the number box of the value `control`
    /// of the device `device`. `make` builds them the first time.
    pub fn tuned(
        &self,
        device: &str,
        control: &str,
        make: impl FnOnce(&str, &str) -> TunedCallbacks,
    ) -> TunedCallbacks {
        let key = (device.to_owned(), control.to_owned());
        self.tuned.get_or_make(&key, || make(device, control))
    }

    /// The callback of the list that adds a keyboard to the language with
    /// `tag`. `make` builds it from the tag the first time.
    pub fn add_keyboard(
        &self,
        tag: &str,
        make: impl FnOnce(String) -> Callback<Option<usize>>,
    ) -> Callback<Option<usize>> {
        self.keyboards.get_or_make(&tag.to_owned(), || make(tag.to_owned()))
    }

    /// The callback of the list of the choices of the tweak `id`. `make`
    /// builds it from the ID the first time.
    pub fn choose(
        &self,
        id: &str,
        make: impl FnOnce(String) -> Callback<Option<usize>>,
    ) -> Callback<Option<usize>> {
        self.choices.get_or_make(&id.to_owned(), || make(id.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_sends_the_message_it_names() {
        assert!(matches!(Press::Go(Page::Sensors).message(), Message::Go(Page::Sensors)));
        let entry = Press::GoToEntry(Page::Custom, "custom.one".into()).message();
        assert!(
            matches!(&entry, Message::GoToEntry(Page::Custom, id) if id == "custom.one"),
            "(go to entry): expected GoToEntry(Custom, \"custom.one\") | received a different message"
        );
        let link = Press::OpenLink("https://pawnio.eu/".into()).message();
        assert!(
            matches!(&link, Message::OpenLink(address) if address == "https://pawnio.eu/"),
            "(open link): expected OpenLink(\"https://pawnio.eu/\") | received a different message"
        );
        let hide = Press::HideSensor("cpu.temp".into(), true).message();
        assert!(
            matches!(&hide, Message::HideSensor(key, true) if key == "cpu.temp"),
            "(hide sensor): expected HideSensor(\"cpu.temp\", true) | received a different message"
        );
        let reapply = Press::Reapply("telemetry".into()).message();
        assert!(
            matches!(&reapply, Message::Reapply(id) if id == "telemetry"),
            "(apply again): expected Reapply(\"telemetry\") | received a different message"
        );
        let custom = Press::AskRemoveCustom("custom.one".into()).message();
        assert!(
            matches!(&custom, Message::AskRemoveCustom(id) if id == "custom.one"),
            "(remove custom): expected AskRemoveCustom(\"custom.one\") | received a different message"
        );
        let tuning = Press::RemoveTuning("gpu.0".into()).message();
        assert!(
            matches!(&tuning, Message::RemoveTuning(key) if key == "gpu.0"),
            "(remove tuning): expected RemoveTuning(\"gpu.0\") | received a different message"
        );
        let plan = Press::Power(PowerInput::Rename("guid-1".into())).message();
        assert!(
            matches!(&plan, Message::Power(PowerInput::Rename(guid)) if guid == "guid-1"),
            "(rename plan): expected Power(Rename(\"guid-1\")) | received a different message"
        );
    }

    #[test]
    fn a_flip_sends_the_message_it_names_with_the_position_it_is_given() {
        assert!(
            matches!(Flip::Unfold("Processor".into()).message(true),
                Message::Unfold(device, true) if device == "Processor"),
            "(unfold): expected Unfold(\"Processor\", true)"
        );
        assert!(
            matches!(Flip::ShowDetails("telemetry".into()).message(false),
                Message::ShowDetails(id, false) if id == "telemetry"),
            "(details): expected ShowDetails(\"telemetry\", false)"
        );
        assert!(
            matches!(Flip::Toggle("telemetry".into()).message(true),
                Message::Toggle(id, true) if id == "telemetry"),
            "(tweak switch): expected Toggle(\"telemetry\", true)"
        );
        assert!(
            matches!(Flip::ToggleCustom("custom.one".into()).message(false),
                Message::ToggleCustom(id, false) if id == "custom.one"),
            "(custom switch): expected ToggleCustom(\"custom.one\", false)"
        );
        assert!(
            matches!(Flip::TuningEnabled("gpu.0".into()).message(true),
                Message::TuningEnabled(key, true) if key == "gpu.0"),
            "(tuning switch): expected TuningEnabled(\"gpu.0\", true)"
        );
    }

    #[test]
    fn a_press_gets_the_same_callback_every_time_and_another_press_another() {
        let presses = Presses::default();
        let mut made = 0;
        let mut callback = |press: Press| {
            presses.callback(press, |_| {
                made += 1;
                Callback::new(|()| {})
            })
        };
        let first = callback(Press::Go(Page::Home));
        let again = callback(Press::Go(Page::Home));
        let other = callback(Press::Go(Page::Sensors));
        let hide = callback(Press::HideSensor("cpu.temp".into(), true));
        let show = callback(Press::HideSensor("cpu.temp".into(), false));
        let rename = callback(Press::Power(PowerInput::Rename("guid-1".into())));
        let rename_again = callback(Press::Power(PowerInput::Rename("guid-1".into())));
        assert!(
            first == again,
            "(same press): expected equal callbacks | received: {first:?} and {again:?}"
        );
        assert!(
            rename == rename_again,
            "(same plan button): expected equal callbacks | received: {rename:?} and {rename_again:?}"
        );
        assert!(first != other, "(other page): expected a different callback");
        assert!(hide != show, "(hide and show): expected different callbacks");
        assert_eq!(made, 5, "(callbacks made): expected one per distinct press");
    }

    #[test]
    fn a_flip_gets_the_same_callback_every_time_and_another_flip_another() {
        let presses = Presses::default();
        let mut named = Vec::new();
        let mut callback = |flip: Flip| {
            presses.flip(flip, |made| {
                named.push(made);
                Callback::new(|_on: bool| {})
            })
        };
        let first = callback(Flip::Unfold("Processor".into()));
        let again = callback(Flip::Unfold("Processor".into()));
        let other = callback(Flip::Unfold("Graphics card".into()));
        let same_key_other_kind = callback(Flip::Toggle("Processor".into()));
        assert!(
            first == again,
            "(same device): expected equal callbacks | received: {first:?} and {again:?}"
        );
        assert!(first != other, "(other device): expected a different callback");
        assert!(
            first != same_key_other_kind,
            "(same key, other control): expected a different callback"
        );
        assert_eq!(
            named,
            [
                Flip::Unfold("Processor".into()),
                Flip::Unfold("Graphics card".into()),
                Flip::Toggle("Processor".into())
            ],
            "(callbacks made): expected one per distinct flip, built from it"
        );
    }

    #[test]
    fn a_tuning_value_gets_the_same_pair_every_time_and_another_value_another() {
        let presses = Presses::default();
        let mut made = Vec::new();
        let mut pair = |device: &str, control: &str| {
            presses.tuned(device, control, |device, control| {
                made.push(format!("{device}/{control}"));
                (Callback::new(|_: f64| {}), Callback::new(|_: Option<f64>| {}))
            })
        };
        let first = pair("gpu.0", "core-clock");
        let again = pair("gpu.0", "core-clock");
        let other = pair("gpu.0", "memory-clock");
        assert!(
            first.0 == again.0 && first.1 == again.1,
            "(same value): expected equal slider and box callbacks"
        );
        assert!(first.0 != other.0, "(other value): expected a different slider callback");
        assert_eq!(
            made,
            ["gpu.0/core-clock", "gpu.0/memory-clock"],
            "(pairs made): expected one per distinct value"
        );
    }

    #[test]
    fn a_tweak_gets_the_same_list_callback_every_time_and_another_tweak_another() {
        let presses = Presses::default();
        let callback = |id: &str| presses.choose(id, |_| Callback::new(|_: Option<usize>| {}));
        let first = callback("other.transparency");
        assert!(first == callback("other.transparency"), "(same tweak): expected equal callbacks");
        assert!(first != callback("edge.sidebar"), "(other tweak): expected a different callback");
    }

    #[test]
    fn a_language_gets_the_same_add_keyboard_callback_every_time_and_another_language_another() {
        let presses = Presses::default();
        let mut named = Vec::new();
        let mut callback = |tag: &str| {
            presses.add_keyboard(tag, |tag| {
                named.push(tag);
                Callback::new(|_: Option<usize>| {})
            })
        };
        let first = callback("pt-BR");
        let again = callback("pt-BR");
        let other = callback("en-US");
        assert!(
            first == again,
            "(same language): expected equal callbacks | received: {first:?} and {again:?}"
        );
        assert!(first != other, "(other language): expected a different callback");
        assert_eq!(
            named,
            ["pt-BR", "en-US"],
            "(callbacks made): expected one per language, built from its tag"
        );
    }
}
