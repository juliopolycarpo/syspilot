//! Callbacks for buttons whose message never changes.
//!
//! The reactor skips a subtree whose properties are the same as in the last
//! draw, and two callbacks are the same only if one is a clone of the other
//! (or both came from a mapper that captures nothing). `ViewContext::message`
//! makes a new callback on every draw, so a page that draws every second, as
//! the ones with readings do, reconciled all of its buttons every second.
//! A [`Press`] names such a button, and [`Presses`] hands out the one
//! callback made for it.

use std::cell::RefCell;
use std::collections::HashMap;

use windows_reactor::Callback;

use super::{Message, Page};

/// What a button does when it is clicked, for the buttons on pages that
/// draw with every reading.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Press {
    /// Go to a page.
    Go(Page),
    /// Open a web page.
    OpenLink(String),
    /// Hide (`true`) or show again a sensor, by key.
    HideSensor(String, bool),
}

impl Press {
    /// The message the click sends.
    pub fn message(&self) -> Message {
        match self {
            Self::Go(page) => Message::Go(*page),
            Self::OpenLink(link) => Message::OpenLink(link.clone()),
            Self::HideSensor(key, hide) => Message::HideSensor(key.clone(), *hide),
        }
    }
}

/// The callbacks made so far: one per [`Press`], and one per device for the
/// expander that folds its further readings, whose callback takes whether it
/// opened.
#[derive(Default)]
pub(super) struct Presses {
    presses: RefCell<HashMap<Press, Callback<()>>>,
    unfolds: RefCell<HashMap<String, Callback<bool>>>,
}

impl Presses {
    /// The callback for `press`. `make` turns the click's message into a
    /// callback the first time, and is not asked again for the same press.
    pub fn callback(
        &self,
        press: Press,
        make: impl FnOnce(Message) -> Callback<()>,
    ) -> Callback<()> {
        let mut made = self.presses.borrow_mut();
        if let Some(callback) = made.get(&press) {
            return callback.clone();
        }
        let callback = make(press.message());
        made.insert(press, callback.clone());
        callback
    }

    /// The callback of the expander that folds the further readings of the
    /// device `device`. `make` builds it from the device's name the first
    /// time, and is not asked again for the same device.
    pub fn unfold(
        &self,
        device: &str,
        make: impl FnOnce(String) -> Callback<bool>,
    ) -> Callback<bool> {
        let mut made = self.unfolds.borrow_mut();
        if let Some(callback) = made.get(device) {
            return callback.clone();
        }
        let callback = make(device.to_owned());
        made.insert(device.to_owned(), callback.clone());
        callback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_sends_the_message_it_names() {
        assert!(matches!(Press::Go(Page::Sensors).message(), Message::Go(Page::Sensors)));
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
        assert!(
            first == again,
            "(same press): expected equal callbacks | received: {first:?} and {again:?}"
        );
        assert!(first != other, "(other page): expected a different callback");
        assert!(hide != show, "(hide and show): expected different callbacks");
        assert_eq!(made, 4, "(callbacks made): expected one per distinct press");
    }

    #[test]
    fn a_device_gets_the_same_unfold_callback_every_time_and_another_device_another() {
        let presses = Presses::default();
        let mut named = Vec::new();
        let mut callback = |device: &str| {
            presses.unfold(device, |name| {
                named.push(name);
                Callback::new(|_open: bool| {})
            })
        };
        let first = callback("Processor");
        let again = callback("Processor");
        let other = callback("Graphics card");
        assert!(
            first == again,
            "(same device): expected equal callbacks | received: {first:?} and {again:?}"
        );
        assert!(first != other, "(other device): expected a different callback");
        assert_eq!(
            named,
            ["Processor", "Graphics card"],
            "(callbacks made): expected one per device, built from its name"
        );
    }
}
