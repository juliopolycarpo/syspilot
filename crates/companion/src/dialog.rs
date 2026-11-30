//! The window in reserve: the Windows task dialog, for when the drawn
//! window cannot be made (see [`crate::window`]).
//!
//! While the update runs it shows the steps as a checklist and the bar. A
//! timer in the dialog's own thread ticks the [`Follower`] and redraws only
//! what changed, so every window call stays on one thread.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use syspilot_proto::win::wide;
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
use crate::screen::{self, Mark, Row};
use crate::surface::{Choice, ProgressEnd, Surface, icon_name};
use crate::watch::{Phase, Step};

/// The dialog's title.
const TITLE: &str = "SysPilot update";
/// The button that opens the app from the failure dialog.
const OPEN_BUTTON: i32 = 100;
/// Width of both dialogs, in dialog units: room for the path of Windows
/// Installer's log on one line, which the dialog would otherwise shorten
/// in the middle. One width for both, so that a failure replaces the
/// progress in the same place.
const WIDTH: u32 = 300;

/// The checklist as text: done steps ticked, the running one marked, the
/// rest open.
pub fn checklist(rows: &[Row]) -> String {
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
    /// The final phase, set just before the dialog is closed by the watch.
    outcome: Option<Phase>,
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

impl Progress<'_> {
    fn set_text(window: HWND, element: i32, kept: &mut Vec<u16>, text: &str) {
        if replace_if_changed(kept, text) {
            // `kept` comes from `wide`, so it is terminated and this cannot
            // fail; if it ever did, the dialog would keep the old text.
            _ = set_element_text(window, element, kept);
        }
    }

    fn tick(&mut self, window: HWND) {
        let phase = self.shared.lock().unwrap_or_else(PoisonError::into_inner).clone();
        match self.follower.tick(&phase, Instant::now()) {
            Tick::Show(screen) => {
                let position = screen.bar.map_or(0, |bar| bar.position);
                set_progress_position(window, position);
                Self::set_text(window, TDE_CONTENT, &mut self.content, &checklist(&screen.rows));
                let headline = &screen.headline;
                Self::set_text(window, TDE_MAIN_INSTRUCTION, &mut self.instruction, headline);
            }
            // The failure dialog takes this one's place at once, so there is
            // no moment in which to show the bar in its error state.
            Tick::End(phase) => {
                self.outcome = Some(phase);
                click_button(window, IDCLOSE);
            }
        }
    }
}

unsafe extern "system" fn progress_callback(
    window: HWND,
    notification: u32,
    _wparam: WPARAM,
    _lparam: LPARAM,
    data: isize,
) -> HRESULT {
    // SAFETY: `data` is the `Progress` that `show_progress` passed in the
    // configuration; it outlives the dialog, and only this thread, inside
    // this callback, touches it while the dialog runs.
    let progress = unsafe { &mut *(data as *mut Progress<'_>) };
    match notification as i32 {
        TDN_CREATED => {
            set_progress_range(window, u16::try_from(BAR_END).unwrap_or(u16::MAX));
            progress.tick(window);
        }
        TDN_TIMER if progress.outcome.is_none() => progress.tick(window),
        _ => {}
    }
    S_OK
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
fn progress_config(texts: &ProgressTexts, progress: &mut Progress<'_>) -> TASKDIALOGCONFIG {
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
        lpCallbackData: std::ptr::from_mut(progress) as isize,
        cxWidth: WIDTH,
        ..Default::default()
    }
}

/// Shows the update as it runs, following the phases published in
/// `shared`, until the watch ends it or the user closes the window.
fn show_progress(shared: &Mutex<Phase>, follower: Follower) -> ProgressEnd {
    let first = screen::Screen::working(None, Step::Preparing, 0);
    let texts = ProgressTexts {
        title: wide(TITLE),
        instruction: wide(&first.headline),
        content: wide(&checklist(&first.rows)),
        footer: wide(screen::NOTE),
    };
    let mut progress = Progress {
        shared,
        follower,
        content: texts.content.clone(),
        instruction: texts.instruction.clone(),
        outcome: None,
    };
    let config = progress_config(&texts, &mut progress);
    // SAFETY: every string in `config` is NUL-terminated and lives in
    // `texts`, which the callback never touches and which outlives the call;
    // the callback data points at `progress`, which does too. The
    // out-pointers are optional and null.
    let shown = unsafe {
        TaskDialogIndirect(
            &config,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    match (shown, progress.outcome) {
        (S_OK, Some(phase)) => ProgressEnd::Ended(phase),
        (S_OK, None) => ProgressEnd::Closed,
        _ => ProgressEnd::NotShown,
    }
}

/// Says that something went wrong, why, and, when `can_open`, offers to
/// open the app.
fn show_failure(headline: &str, reason: &str, can_open: bool) -> Choice {
    let (title, headline, reason) = (wide(TITLE), wide(headline), wide(reason));
    let open_text = wide("Open SysPilot");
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
pub struct TaskDialogs;

impl Surface for TaskDialogs {
    fn follow(&mut self, shared: &Arc<Mutex<Phase>>, follower: Follower) -> ProgressEnd {
        show_progress(shared, follower)
    }

    fn fail(&mut self, headline: &str, reason: &str, can_open: bool) -> Choice {
        show_failure(headline, reason, can_open)
    }

    fn hide(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::rows;

    #[test]
    fn the_checklist_ticks_what_is_done_and_marks_what_runs() {
        assert_eq!(
            checklist(&rows(Some(Step::Installing))),
            "\u{2714}   Download and check the new version\n\
             \u{25B6}   Install it\n\
             \u{25CB}   Start SysPilot again"
        );
        assert!(
            checklist(&rows(None)).lines().all(|line| line.starts_with('\u{2714}')),
            "(done): expected every step ticked | received: {}",
            checklist(&rows(None))
        );
    }

    fn progress_texts() -> ProgressTexts {
        ProgressTexts {
            title: wide(TITLE),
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
        let mut progress = Progress {
            shared: &shared,
            follower: Follower::new(
                None,
                GiveUp::new(Duration::from_secs(60), Phase::Failed("gave up".to_owned())),
            ),
            content: texts.content.clone(),
            instruction: texts.instruction.clone(),
            outcome: None,
        };
        let config = progress_config(&texts, &mut progress);
        let (content, instruction) = (config.pszContent, config.pszMainInstruction);
        assert_eq!(
            content,
            texts.content.as_ptr(),
            "(content): expected the configuration on the strings it owns, not on the callback's"
        );
        assert_ne!(
            content,
            progress.content.as_ptr(),
            "(content): expected a buffer the callback may replace to be another one"
        );
        assert_ne!(
            instruction,
            progress.instruction.as_ptr(),
            "(instruction): expected a buffer the callback may replace to be another one"
        );
        // What the callback does on a tick: the dialog's strings stay put.
        assert!(replace_if_changed(&mut progress.content, "second checklist"));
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

    /// A hidden window that is not a task dialog: a message-only window of
    /// the system's `STATIC` class, which handles none of the task dialog
    /// messages. Destroyed on drop, also when the test fails.
    struct NotADialog(HWND);

    impl NotADialog {
        fn new() -> Self {
            use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, HWND_MESSAGE};
            let class = wide("STATIC");
            // SAFETY: the class name is NUL-terminated and outlives the call;
            // the title, menu, instance and creation data are null, which
            // the call accepts; `HWND_MESSAGE` makes a window that is never
            // shown.
            let window = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    std::ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            assert!(
                !window.is_null(),
                "(test window): expected a message-only window | received: null"
            );
            Self(window)
        }
    }

    impl Drop for NotADialog {
        fn drop(&mut self) {
            use windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow;
            // SAFETY: the window was made by `new` on this thread and is
            // destroyed only here.
            unsafe { DestroyWindow(self.0) };
        }
    }

    #[test]
    fn element_text_must_end_in_a_nul_and_is_refused_before_it_is_sent() {
        let window = NotADialog::new();
        let unterminated: Vec<u16> = "text".encode_utf16().collect();
        let refused = set_element_text(window.0, TDE_CONTENT, &unterminated);
        assert_eq!(
            refused,
            Err("(task dialog text): expected a NUL-terminated UTF-16 slice | received: 4 units ending in Some(116)"
                .to_owned()),
            "(unterminated text): expected it refused, naming its length and last unit"
        );
        let empty = set_element_text(window.0, TDE_CONTENT, &[]);
        assert_eq!(
            empty,
            Err("(task dialog text): expected a NUL-terminated UTF-16 slice | received: 0 units ending in None"
                .to_owned()),
            "(empty text): expected it refused"
        );
        assert_eq!(
            set_element_text(window.0, TDE_CONTENT, &wide("text")),
            Ok(0),
            "(terminated text): expected it sent, and 0 from a window that ignores the message"
        );
    }

    #[test]
    fn a_window_that_ignores_the_messages_answers_zero() {
        let window = NotADialog::new();
        assert_eq!(set_progress_range(window.0, 1000), 0, "(range): expected 0 from a non-dialog");
        assert_eq!(
            set_progress_position(window.0, 500),
            0,
            "(position): expected 0 from a non-dialog"
        );
        assert_eq!(click_button(window.0, IDCLOSE), 0, "(click): expected 0 from a non-dialog");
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

    #[test]
    fn the_checklist_has_the_same_number_of_lines_at_every_step() {
        // The dialog does not resize while the update runs.
        for step in Step::ALL {
            assert_eq!(checklist(&rows(Some(step))).lines().count(), Step::ALL.len(), "{step:?}");
        }
    }
}
