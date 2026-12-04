//! The window in reserve: the Windows task dialog, for when the drawn
//! window cannot be made (see [`crate::window`]).
//!
//! While the update runs it shows the steps as a checklist and the bar. A
//! timer in the dialog's own thread ticks the [`Follower`] and redraws only
//! what changed, so every window call stays on one thread.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use syspilot_proto::win::wide;
use syspilot_text::{Language, companion as text};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, S_OK, WPARAM};
use windows_sys::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TD_ERROR_ICON, TDCBF_CLOSE_BUTTON,
    TDE_CONTENT, TDE_MAIN_INSTRUCTION, TDF_CALLBACK_TIMER, TDF_SHOW_PROGRESS_BAR, TDM_CLICK_BUTTON,
    TDM_SET_ELEMENT_TEXT, TDM_SET_PROGRESS_BAR_POS, TDM_SET_PROGRESS_BAR_RANGE, TDN_CREATED,
    TDN_TIMER, TaskDialogIndirect,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{IDCLOSE, SendMessageW};
use windows_sys::core::HRESULT;

use crate::follow::{Follower, Tick};
use crate::progress::BAR_END;
use crate::screen::{self, Mark, Row, Screen};
use crate::surface::{Choice, ProgressEnd, Surface, icon_name};
use crate::watch::{Phase, Step};

/// The button that opens the app from the failure dialog.
const OPEN_BUTTON: i32 = 100;
/// Width of both dialogs, in dialog units: room for the path of Windows
/// Installer's log on one line, which the dialog would otherwise shorten
/// in the middle. One width for both, so that a failure replaces the
/// progress in the same place.
const WIDTH: u32 = 300;

/// The checklist as text: done steps ticked, the running one marked, the
/// rest open.
fn checklist(rows: &[Row]) -> String {
    rows.iter()
        .map(|row| {
            let mark = match row.mark {
                Mark::Done => '\u{2714}',
                Mark::Current => '\u{25B6}',
                Mark::Pending => '\u{25CB}',
                Mark::Failed => '\u{2716}',
            };
            format!("{mark}   {}", row.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What the progress dialog's callback keeps between calls.
struct Progress<'a> {
    shared: &'a Mutex<Phase>,
    follower: Follower,
    /// Text on show, kept alive for as long as the dialog may read it.
    content: Vec<u16>,
    instruction: Vec<u16>,
    /// The screen of the last tick. Most ticks differ from it in the bar
    /// only, and then the texts are neither rebuilt nor compared.
    shown: Option<Screen>,
    /// The final phase, set just before the dialog is closed by the watch.
    outcome: Option<Phase>,
}

/// Whether the dialog's texts (the checklist and the headline) have to be
/// looked at again for `screen`, given the screen `shown` by the last tick.
fn texts_may_differ(shown: Option<&Screen>, screen: &Screen) -> bool {
    shown.is_none_or(|shown| shown.rows != screen.rows || shown.headline != screen.headline)
}

// One helper per task dialog message the dialogs send. Each one builds the
// message's arguments itself, so no caller hands a raw `LPARAM` to
// `SendMessageW`. They return what `SendMessageW` returns: 0 for a window
// that does not handle the message, which is also what a null or destroyed
// window gives.

/// Replaces the text of one element of the dialog (`TDE_CONTENT`,
/// `TDE_MAIN_INSTRUCTION`, ...) with `text`, which must end in a NUL, as
/// [`wide`] makes it. Gives the reason when it does not and sends nothing.
fn set_element_text(window: HWND, element: i32, text: &[u16]) -> Result<LRESULT, String> {
    if text.last() != Some(&0) {
        return Err(format!(
            "(task dialog text): expected a NUL-terminated UTF-16 slice | received: {} units ending in {:?}",
            text.len(),
            text.last()
        ));
    }
    // SAFETY: `TDM_SET_ELEMENT_TEXT` reads a NUL-terminated UTF-16 string at
    // `lparam`. `text` is that, checked above, and it is borrowed for the
    // whole call, which returns only once the message is handled. A stale or
    // null `window` makes `SendMessageW` fail with 0, and a window of
    // another class is handed a readable, terminated string.
    Ok(unsafe {
        SendMessageW(
            window,
            TDM_SET_ELEMENT_TEXT as u32,
            element as WPARAM,
            text.as_ptr() as LPARAM,
        )
    })
}

/// Moves the dialog's progress bar to `position`, within the range set by
/// [`set_progress_range`].
fn set_progress_position(window: HWND, position: u32) -> LRESULT {
    // SAFETY: `TDM_SET_PROGRESS_BAR_POS` takes the position in `wparam` and
    // ignores `lparam`: no pointer is passed. A stale or null `window` makes
    // `SendMessageW` fail with 0.
    unsafe { SendMessageW(window, TDM_SET_PROGRESS_BAR_POS as u32, position as WPARAM, 0) }
}

/// Sets the dialog's progress bar to run from 0 to `end`.
fn set_progress_range(window: HWND, end: u16) -> LRESULT {
    // `MAKELPARAM(0, end)`: the minimum in the low word, the maximum in the
    // high one.
    let range = (end as LPARAM) << 16;
    // SAFETY: `TDM_SET_PROGRESS_BAR_RANGE` takes two 16-bit values packed
    // in `lparam` and ignores `wparam`: no pointer is passed. A stale or
    // null `window` makes `SendMessageW` fail with 0.
    unsafe { SendMessageW(window, TDM_SET_PROGRESS_BAR_RANGE as u32, 0, range) }
}

/// Clicks the dialog's button `id`, which closes the dialog for `IDCLOSE`.
fn click_button(window: HWND, id: i32) -> LRESULT {
    // SAFETY: `TDM_CLICK_BUTTON` takes the button's identifier in `wparam`
    // and ignores `lparam`: no pointer is passed. A stale or null `window`
    // makes `SendMessageW` fail with 0.
    unsafe { SendMessageW(window, TDM_CLICK_BUTTON as u32, id as WPARAM, 0) }
}

/// Keeps `text` in place of what `kept` holds, and says whether that
/// changed anything. The old buffer is freed when it did.
fn replace_if_changed(kept: &mut Vec<u16>, text: &str) -> bool {
    let text = wide(text);
    let changed = *kept != text;
    if changed {
        *kept = text;
    }
    changed
}

/// What the callback asks of the dialog it serves. The real one sends task
/// dialog messages to a window; a test stands in with a fake that can answer
/// the way a real dialog does, by calling the callback again from inside the
/// message (see [`handle_notification`]).
trait Dialog {
    fn set_range(&self, end: u16);
    fn set_position(&self, position: u32);
    /// Replaces the text of `element` with `text`, NUL-terminated.
    fn set_text(&self, element: i32, text: &[u16]);
    fn click_button(&self, id: i32);
}

/// The dialog's window.
struct DialogWindow(HWND);

impl Dialog for DialogWindow {
    fn set_range(&self, end: u16) {
        set_progress_range(self.0, end);
    }

    fn set_position(&self, position: u32) {
        set_progress_position(self.0, position);
    }

    fn set_text(&self, element: i32, text: &[u16]) {
        // The callers pass what `wide` made, so it is terminated and this
        // cannot fail; if it ever did, the dialog would keep the old text.
        _ = set_element_text(self.0, element, text);
    }

    fn click_button(&self, id: i32) {
        click_button(self.0, id);
    }
}

impl Progress<'_> {
    fn set_text(dialog: &impl Dialog, element: i32, kept: &mut Vec<u16>, text: &str) {
        if replace_if_changed(kept, text) {
            dialog.set_text(element, kept);
        }
    }

    fn tick(&mut self, dialog: &impl Dialog) {
        let phase = self.shared.lock().unwrap_or_else(PoisonError::into_inner).clone();
        match self.follower.tick(&phase, Instant::now()) {
            Tick::Show(screen) => {
                let position = screen.bar.map_or(0, |bar| bar.position);
                dialog.set_position(position);
                if texts_may_differ(self.shown.as_ref(), &screen) {
                    let content = checklist(&screen.rows);
                    Self::set_text(dialog, TDE_CONTENT, &mut self.content, &content);
                    let headline = &screen.headline;
                    Self::set_text(dialog, TDE_MAIN_INSTRUCTION, &mut self.instruction, headline);
                }
                self.shown = Some(screen);
            }
            // The failure dialog takes this one's place at once, so there is
            // no moment in which to show the bar in its error state.
            Tick::End(phase) => {
                self.outcome = Some(phase);
                dialog.click_button(IDCLOSE);
            }
        }
    }
}

/// Answers one notification of the progress dialog.
///
/// A message the callback sends to the dialog can raise another notification
/// before it returns: clicking the close button from a tick calls the
/// callback again, on the same thread, for `TDN_BUTTON_CLICKED`. That call
/// finds `progress` borrowed by the tick still running and leaves it alone,
/// so no second `&mut Progress` exists at any time.
fn handle_notification(
    progress: &RefCell<Progress<'_>>,
    dialog: &impl Dialog,
    notification: i32,
) -> HRESULT {
    let Ok(mut progress) = progress.try_borrow_mut() else {
        return S_OK;
    };
    match notification {
        TDN_CREATED => {
            dialog.set_range(u16::try_from(BAR_END).unwrap_or(u16::MAX));
            progress.tick(dialog);
        }
        TDN_TIMER if progress.outcome.is_none() => progress.tick(dialog),
        _ => {}
    }
    S_OK
}

unsafe extern "system" fn progress_callback(
    window: HWND,
    notification: u32,
    _wparam: WPARAM,
    _lparam: LPARAM,
    data: isize,
) -> HRESULT {
    // SAFETY: `data` is the address of the `RefCell<Progress>` that
    // `show_progress` passed in the configuration; it outlives the dialog and
    // is not moved while it runs. Only a shared reference is made here, so a
    // nested call of this callback (see `handle_notification`) can make one
    // too; the `RefCell` is touched from this thread only, the one that runs
    // the dialog.
    let progress = unsafe { &*(data as *const RefCell<Progress<'_>>) };
    handle_notification(progress, &DialogWindow(window), notification as i32)
}

/// The strings the progress dialog's configuration points at. They are
/// kept apart from [`Progress`], whose buffers the callback replaces while
/// the dialog is open: a configuration that pointed into those would
/// dangle.
struct ProgressTexts {
    title: Vec<u16>,
    instruction: Vec<u16>,
    content: Vec<u16>,
    footer: Vec<u16>,
}

/// The progress dialog's configuration: its strings from `texts`, and
/// `progress` as the callback's data.
fn progress_config(texts: &ProgressTexts, progress: &RefCell<Progress<'_>>) -> TASKDIALOGCONFIG {
    // This executable's module always exists; a null one would only leave
    // the dialog without its icon resource.
    let module = crate::win32::module().map_or(std::ptr::null_mut(), |module| module.0);
    TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hInstance: module,
        dwFlags: TDF_SHOW_PROGRESS_BAR | TDF_CALLBACK_TIMER,
        dwCommonButtons: TDCBF_CLOSE_BUTTON,
        pszWindowTitle: texts.title.as_ptr(),
        Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: icon_name() },
        pszMainInstruction: texts.instruction.as_ptr(),
        pszContent: texts.content.as_ptr(),
        pszFooter: texts.footer.as_ptr(),
        pfCallback: Some(progress_callback),
        lpCallbackData: std::ptr::from_ref(progress) as isize,
        cxWidth: WIDTH,
        ..Default::default()
    }
}

/// Shows the update as it runs, following the phases published in
/// `shared`, until the watch ends it or the user closes the window.
fn show_progress(shared: &Mutex<Phase>, follower: Follower, language: Language) -> ProgressEnd {
    let first = screen::Screen::working(None, Step::Preparing, 0, language);
    let texts = ProgressTexts {
        title: wide(text::title(language)),
        instruction: wide(&first.headline),
        content: wide(&checklist(&first.rows)),
        footer: wide(text::footer_note(language)),
    };
    let progress = RefCell::new(Progress {
        shared,
        follower,
        content: texts.content.clone(),
        instruction: texts.instruction.clone(),
        shown: None,
        outcome: None,
    });
    let config = progress_config(&texts, &progress);
    // SAFETY: every string in `config` is NUL-terminated and lives in
    // `texts`, which the callback never touches and which outlives the call;
    // the callback data points at `progress`, which does too and stays where
    // it is until the call returns. The out-pointers are optional and null.
    let shown = unsafe {
        TaskDialogIndirect(
            &config,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    match (shown, progress.into_inner().outcome) {
        (S_OK, Some(phase)) => ProgressEnd::Ended(phase),
        (S_OK, None) => ProgressEnd::Closed,
        _ => ProgressEnd::NotShown,
    }
}

/// Says that something went wrong, why, and, when `can_open`, offers to
/// open the app.
fn show_failure(headline: &str, reason: &str, can_open: bool, language: Language) -> Choice {
    let (title, headline, reason) = (wide(text::title(language)), wide(headline), wide(reason));
    let open_text = wide(text::open_app_button(language));
    let buttons = [TASKDIALOG_BUTTON { nButtonID: OPEN_BUTTON, pszButtonText: open_text.as_ptr() }];
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwCommonButtons: TDCBF_CLOSE_BUTTON,
        pszWindowTitle: title.as_ptr(),
        Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: TD_ERROR_ICON },
        pszMainInstruction: headline.as_ptr(),
        pszContent: reason.as_ptr(),
        cButtons: if can_open { buttons.len() as u32 } else { 0 },
        pButtons: buttons.as_ptr(),
        nDefaultButton: if can_open { OPEN_BUTTON } else { IDCLOSE },
        cxWidth: WIDTH,
        ..Default::default()
    };
    let mut clicked = 0;
    // SAFETY: every string in `config` and the button array are
    // NUL-terminated or sized as declared and outlive the call; `clicked`
    // is a valid out-pointer and the other two are optional and null.
    let shown = unsafe {
        TaskDialogIndirect(&config, &mut clicked, std::ptr::null_mut(), std::ptr::null_mut())
    };
    if shown == S_OK && clicked == OPEN_BUTTON { Choice::OpenApp } else { Choice::Close }
}

/// The task dialogs as a [`Surface`]: one dialog for the progress and
/// another, in its place, for a failure.
pub struct TaskDialogs {
    language: Language,
}

impl TaskDialogs {
    /// Creates a task-dialog surface in `language`.
    pub fn new(language: Language) -> Self {
        Self { language }
    }
}

impl Surface for TaskDialogs {
    fn follow(&mut self, shared: &Arc<Mutex<Phase>>, follower: Follower) -> ProgressEnd {
        show_progress(shared, follower, self.language)
    }

    fn fail(&mut self, headline: &str, reason: &str, can_open: bool) -> Choice {
        show_failure(headline, reason, can_open, self.language)
    }

    fn hide(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::rows;
    use crate::win32::ScratchWindow;
    use windows_sys::Win32::UI::Controls::TDN_BUTTON_CLICKED;

    /// A progress state over `shared` with sentinel texts, so that a test sees
    /// whether a tick rewrote them.
    fn progress_over(shared: &Mutex<Phase>) -> Progress<'_> {
        use crate::follow::GiveUp;
        use std::time::Duration;
        Progress {
            shared,
            follower: Follower::new(
                None,
                GiveUp::new(Duration::from_secs(60), Phase::Failed("gave up".to_owned())),
                Language::English,
            ),
            content: wide("sentinel content"),
            instruction: wide("sentinel headline"),
            shown: None,
            outcome: None,
        }
    }

    #[test]
    fn a_tick_that_only_moves_the_bar_leaves_the_texts_alone() {
        let window = ScratchWindow::new();
        let shared = Mutex::new(Phase::Working(Step::Preparing));
        let mut progress = progress_over(&shared);

        progress.tick(&DialogWindow(raw(&window)));
        let first = (progress.content.clone(), progress.instruction.clone());
        assert_eq!(
            first,
            (
                wide(&checklist(&rows(Some(Step::Preparing), Language::English))),
                wide("Updating SysPilot"),
            ),
            "(first tick): expected the texts of the first step"
        );

        // Put the sentinels back: a tick that rebuilt or compared the texts
        // would overwrite them.
        progress.content = wide("sentinel content");
        progress.instruction = wide("sentinel headline");
        progress.tick(&DialogWindow(raw(&window)));
        assert_eq!(
            (progress.content, progress.instruction),
            (wide("sentinel content"), wide("sentinel headline")),
            "(second tick, same step): expected the texts untouched"
        );
    }

    #[test]
    fn a_tick_after_a_step_change_sets_the_texts_again() {
        let window = ScratchWindow::new();
        let shared = Mutex::new(Phase::Working(Step::Preparing));
        let mut progress = progress_over(&shared);
        progress.tick(&DialogWindow(raw(&window)));

        *shared.lock().unwrap() = Phase::Working(Step::Installing);
        progress.tick(&DialogWindow(raw(&window)));
        assert_eq!(
            progress.content,
            wide(&checklist(&rows(Some(Step::Installing), Language::English))),
            "(tick after the step changed): expected the new checklist"
        );
    }

    #[test]
    fn the_texts_are_looked_at_again_only_when_rows_or_headline_differ() {
        let at = |step, position| Screen::working(None, step, position, Language::English);
        assert!(texts_may_differ(None, &at(Step::Preparing, 0)), "(nothing shown yet)");
        assert!(
            !texts_may_differ(Some(&at(Step::Preparing, 0)), &at(Step::Preparing, 400)),
            "(bar moved): expected the texts left alone"
        );
        assert!(
            texts_may_differ(Some(&at(Step::Preparing, 400)), &at(Step::Installing, 0)),
            "(step changed): expected the rows to differ"
        );
        assert!(
            texts_may_differ(Some(&at(Step::Preparing, 0)), &Screen::done(None, Language::English)),
            "(done): expected the headline and rows to differ"
        );
    }

    #[test]
    fn the_checklist_ticks_what_is_done_and_marks_what_runs() {
        assert_eq!(
            checklist(&rows(Some(Step::Installing), Language::English)),
            "\u{2714}   Download and check the new version\n\
             \u{25B6}   Install it\n\
             \u{25CB}   Start SysPilot again"
        );
        assert!(
            checklist(&rows(None, Language::English))
                .lines()
                .all(|line| line.starts_with('\u{2714}')),
            "(done): expected every step ticked | received: {}",
            checklist(&rows(None, Language::English))
        );
    }

    fn progress_texts() -> ProgressTexts {
        ProgressTexts {
            title: wide(text::title(Language::English)),
            instruction: wide("Updating"),
            content: wide("first checklist"),
            footer: wide("a note"),
        }
    }

    #[test]
    fn the_configuration_points_at_strings_the_callback_never_replaces() {
        use crate::follow::GiveUp;
        use std::time::Duration;

        let shared = Mutex::new(Phase::Working(Step::Preparing));
        let texts = progress_texts();
        let progress = RefCell::new(Progress {
            shared: &shared,
            follower: Follower::new(
                None,
                GiveUp::new(Duration::from_secs(60), Phase::Failed("gave up".to_owned())),
                Language::English,
            ),
            content: texts.content.clone(),
            instruction: texts.instruction.clone(),
            shown: None,
            outcome: None,
        });
        let config = progress_config(&texts, &progress);
        let (content, instruction) = (config.pszContent, config.pszMainInstruction);
        assert_eq!(
            content,
            texts.content.as_ptr(),
            "(content): expected the configuration on the strings it owns, not on the callback's"
        );
        assert_ne!(
            content,
            progress.borrow().content.as_ptr(),
            "(content): expected a buffer the callback may replace to be another one"
        );
        assert_ne!(
            instruction,
            progress.borrow().instruction.as_ptr(),
            "(instruction): expected a buffer the callback may replace to be another one"
        );
        // `TASKDIALOGCONFIG` is packed: copy the field out before comparing.
        let callback_data = config.lpCallbackData;
        assert_eq!(
            callback_data,
            std::ptr::from_ref(&progress) as isize,
            "(callback data): expected the address of the RefCell the callback borrows"
        );
        // What the callback does on a tick: the dialog's strings stay put.
        assert!(replace_if_changed(&mut progress.borrow_mut().content, "second checklist"));
        assert_eq!(
            texts.content,
            wide("first checklist"),
            "(content after a tick): expected the string the configuration points at unchanged"
        );
    }

    #[test]
    fn a_text_is_replaced_only_when_it_differs() {
        let mut kept = wide("same");
        assert!(!replace_if_changed(&mut kept, "same"), "(same text): expected no change");
        assert_eq!(kept, wide("same"));
        assert!(replace_if_changed(&mut kept, "other"), "(other text): expected a change");
        assert_eq!(kept, wide("other"), "(other text): expected the new text kept");
    }

    /// The raw handle of a window that is not a task dialog.
    fn raw(window: &ScratchWindow) -> HWND {
        window.0.0
    }

    #[test]
    fn element_text_must_end_in_a_nul_and_is_refused_before_it_is_sent() {
        let window = ScratchWindow::new();
        let unterminated: Vec<u16> = "text".encode_utf16().collect();
        let refused = set_element_text(raw(&window), TDE_CONTENT, &unterminated);
        assert_eq!(
            refused,
            Err("(task dialog text): expected a NUL-terminated UTF-16 slice | received: 4 units ending in Some(116)"
                .to_owned()),
            "(unterminated text): expected it refused, naming its length and last unit"
        );
        let empty = set_element_text(raw(&window), TDE_CONTENT, &[]);
        assert_eq!(
            empty,
            Err("(task dialog text): expected a NUL-terminated UTF-16 slice | received: 0 units ending in None"
                .to_owned()),
            "(empty text): expected it refused"
        );
        assert_eq!(
            set_element_text(raw(&window), TDE_CONTENT, &wide("text")),
            Ok(0),
            "(terminated text): expected it sent, and 0 from a window that ignores the message"
        );
    }

    #[test]
    fn a_window_that_ignores_the_messages_answers_zero() {
        let window = ScratchWindow::new();
        assert_eq!(
            set_progress_range(raw(&window), 1000),
            0,
            "(range): expected 0 from a non-dialog"
        );
        assert_eq!(
            set_progress_position(raw(&window), 500),
            0,
            "(position): expected 0 from a non-dialog"
        );
        assert_eq!(click_button(raw(&window), IDCLOSE), 0, "(click): expected 0 from a non-dialog");
    }

    #[test]
    fn no_window_answers_zero_and_nothing_crashes() {
        let none: HWND = std::ptr::null_mut();
        assert_eq!(
            set_element_text(none, TDE_CONTENT, &wide("text")),
            Ok(0),
            "(text): null window"
        );
        assert_eq!(set_progress_range(none, 1000), 0, "(range): null window");
        assert_eq!(set_progress_position(none, 500), 0, "(position): null window");
        assert_eq!(click_button(none, IDCLOSE), 0, "(click): null window");
    }

    /// A dialog that records what the callback asks of it and answers a click
    /// of the close button the way a real task dialog does: by calling the
    /// callback again, on the same thread, before the click returns. It
    /// raises a timer tick, a creation and the click's own notification.
    struct ReenteringDialog<'c, 'p> {
        progress: &'c RefCell<Progress<'p>>,
        asked: RefCell<Vec<String>>,
        /// The notification and the answer of each nested call.
        nested: RefCell<Vec<(i32, HRESULT)>>,
    }

    impl Dialog for ReenteringDialog<'_, '_> {
        fn set_range(&self, end: u16) {
            self.asked.borrow_mut().push(format!("range {end}"));
        }

        fn set_position(&self, position: u32) {
            self.asked.borrow_mut().push(format!("position {position}"));
        }

        fn set_text(&self, element: i32, _text: &[u16]) {
            self.asked.borrow_mut().push(format!("text {element}"));
        }

        fn click_button(&self, id: i32) {
            self.asked.borrow_mut().push(format!("click {id}"));
            for notification in [TDN_TIMER, TDN_CREATED, TDN_BUTTON_CLICKED] {
                let answer = handle_notification(self.progress, self, notification);
                self.nested.borrow_mut().push((notification, answer));
            }
        }
    }

    #[test]
    fn a_notification_raised_by_a_click_during_a_tick_leaves_the_state_alone() {
        // `Failed` ends the tick at once, so the tick clicks the close button.
        let shared = Mutex::new(Phase::Failed("why".to_owned()));
        let progress = RefCell::new(progress_over(&shared));
        let dialog = ReenteringDialog {
            progress: &progress,
            asked: RefCell::new(Vec::new()),
            nested: RefCell::new(Vec::new()),
        };

        let answer = handle_notification(&progress, &dialog, TDN_TIMER);

        assert_eq!(answer, S_OK, "(outer notification): expected S_OK");
        assert_eq!(
            *dialog.nested.borrow(),
            vec![(TDN_TIMER, S_OK), (TDN_CREATED, S_OK), (TDN_BUTTON_CLICKED, S_OK)],
            "(nested notifications): expected each answered S_OK"
        );
        assert_eq!(
            *dialog.asked.borrow(),
            vec![format!("click {IDCLOSE}")],
            "(messages sent): expected the one click and nothing from the nested calls"
        );
        let progress = progress.into_inner();
        assert_eq!(
            progress.outcome,
            Some(Phase::Failed("why".to_owned())),
            "(outcome): expected the tick's end, set once"
        );
        assert_eq!(
            (progress.content, progress.instruction),
            (wide("sentinel content"), wide("sentinel headline")),
            "(texts): expected them untouched by the nested calls"
        );
    }

    #[test]
    fn a_notification_with_nothing_borrowed_is_handled() {
        let shared = Mutex::new(Phase::Working(Step::Preparing));
        let progress = RefCell::new(progress_over(&shared));
        let dialog = ReenteringDialog {
            progress: &progress,
            asked: RefCell::new(Vec::new()),
            nested: RefCell::new(Vec::new()),
        };

        let answer = handle_notification(&progress, &dialog, TDN_CREATED);

        assert_eq!(answer, S_OK, "(creation): expected S_OK");
        let asked = dialog.asked.borrow();
        let range = format!("range {BAR_END}");
        assert_eq!(
            asked.first(),
            Some(&range),
            "(creation): expected the bar's range set first | received: {asked:?}"
        );
        assert!(
            asked.get(1).is_some_and(|message| message.starts_with("position ")),
            "(creation): expected the first tick's bar position next | received: {asked:?}"
        );
        for element in [TDE_CONTENT, TDE_MAIN_INSTRUCTION] {
            let text = format!("text {element}");
            assert!(
                asked.contains(&text),
                "(creation): expected the first tick to set `{text}` | received: {asked:?}"
            );
        }
        assert!(dialog.nested.borrow().is_empty(), "(creation): expected no click");
    }

    #[test]
    fn the_checklist_has_the_same_number_of_lines_at_every_step() {
        // The dialog does not resize while the update runs.
        for step in Step::ALL {
            assert_eq!(
                checklist(&rows(Some(step), Language::English)).lines().count(),
                Step::ALL.len(),
                "{step:?}"
            );
        }
    }
}
