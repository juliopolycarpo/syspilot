//! Sample on a background thread only while the process list is visible.

use super::{Dialog, Request};
use syspilot_proto::process::{Priority, ProcessId, ProcessRow, Settings};
use syspilot_proto::process_policy::{Change, Report, rule_for};

use super::{App, Background, Failure, Link, Message, Page, Work};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::time::Duration;
use windows_reactor::{Button, ElementRef};

/// What the process list is ordered by.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    /// Name, then PID.
    #[default]
    Name,
    /// Processor time, the busiest first.
    Cpu,
    /// Memory, the largest first.
    Memory,
}

impl SortBy {
    /// Every order, as the list on the page offers them.
    pub const ALL: [Self; 3] = [Self::Name, Self::Cpu, Self::Memory];

    /// Puts `rows` in this order. A process without the reading comes last,
    /// and equal ones follow by name.
    fn sort(self, rows: &mut [ProcessRow]) {
        rows.sort_by_cached_key(|row| (row.name.to_lowercase(), row.pid));
        match self {
            Self::Name => {}
            Self::Cpu => rows.sort_by(|a, b| {
                let [a, b] = [a, b].map(|row| row.cpu.unwrap_or(f32::NEG_INFINITY));
                b.total_cmp(&a)
            }),
            Self::Memory => rows.sort_by_key(|row| Reverse(row.memory)),
        }
    }
}

/// Puts `rows` in the order `before` has them, with new processes after them:
/// while one is being edited, a new reading must not move its editor.
fn keep_order(rows: &mut [ProcessRow], before: &[ProcessRow]) {
    let places: BTreeMap<_, _> =
        before.iter().enumerate().map(|(place, row)| ((row.pid, row.id), place)).collect();
    rows.sort_by_key(|row| places.get(&(row.pid, row.id)).copied().unwrap_or(usize::MAX));
}

#[derive(Default)]
pub struct Processes {
    pub editing: Option<ProcessId>,
    /// The process whose editor closed last, until another opens or a change
    /// is sent. Its Edit button takes the focus the editor had.
    pub closed: Option<ProcessId>,
    /// The process whose editor sent the change now on its way; `None` when
    /// the change came from the list of saved rules.
    sent_from: Option<ProcessId>,
    /// The Edit button of [`Self::closed`].
    pub closed_button: ElementRef<Button>,
    pub draft: Settings,
    pub report: Option<Result<Report, Failure>>,
    rule_read: RuleRead,
    pub sending: bool,
    pub rows: Vec<ProcessRow>,
    /// The order of [`Self::rows`]. It outlives a visit to the page.
    pub sort: SortBy,
    pub page: usize,
    pub error: Option<Failure>,
    pub(super) waiting: bool,
    sampling: bool,
    pub loaded: bool,
}

#[derive(Default, PartialEq, Eq)]
enum RuleRead {
    #[default]
    Idle,
    InFlight,
    Invalidated,
}

impl Processes {
    /// The process whose Edit button should take focus: the one whose editor
    /// closed, once the button can be used again. It can't while the rules
    /// are being read, and a disabled button takes no focus.
    pub fn focus_returns_to(&self) -> Option<ProcessId> {
        let ready = !self.sending && matches!(self.report, Some(Ok(_)));
        self.closed.filter(|_| ready)
    }

    /// Closes the editor and remembers whose it was. With none open, the one
    /// that closed last stays remembered.
    fn close_editor(&mut self) {
        if let Some(id) = self.editing.take() {
            self.closed = Some(id);
        }
    }
}

impl App {
    pub(super) fn edit_process(&mut self, id: Option<ProcessId>) {
        let report = self.processes.report.as_ref().and_then(|report| report.as_ref().ok());
        if id.is_some() && report.is_none() {
            return;
        }
        let draft = id
            .and_then(|id| self.processes.rows.iter().find(|row| row.id == Some(id)))
            .and_then(|row| rule_for(&report?.rules, row.path.as_deref()))
            .map_or_else(Settings::default, |rule| rule.settings);
        self.processes.draft = draft;
        self.processes.close_editor();
        if id.is_some() {
            self.processes.editing = id;
            self.processes.closed = None;
        }
    }

    /// Another order was picked, by its line in the list. The list reports the
    /// line it is drawn at too, which is no change.
    pub(super) fn sort_processes(&mut self, line: Option<usize>) {
        let Some(sort) = line.and_then(|line| SortBy::ALL.get(line)).copied() else { return };
        if sort == self.processes.sort {
            return;
        }
        self.processes.sort = sort;
        sort.sort(&mut self.processes.rows);
        self.processes.page = 0;
    }

    pub(super) fn process_rules_loaded(&mut self, result: Result<Report, Failure>) {
        let read = std::mem::take(&mut self.processes.rule_read);
        if read == RuleRead::InFlight && self.showing_processes() && self.can_change() {
            self.processes.report = Some(result);
        }
    }

    pub(super) fn process_sent(&mut self, result: Result<(), Failure>) {
        self.processes.sending = false;
        let sent_from = self.processes.sent_from.take();
        self.clear_process_report();
        if let Err(error) = result {
            self.fail(crate::model::refusal::request_failure_text(&error, self.language));
        } else if sent_from.is_some() && sent_from == self.processes.editing {
            self.processes.close_editor();
        }
    }

    pub(super) fn process_due(&mut self, background: &impl Background) {
        self.processes.waiting = false;
        self.request_process_rules(background);
    }

    fn clear_process_report(&mut self) {
        self.processes.report = None;
        if self.processes.rule_read == RuleRead::InFlight {
            // Wait for the old read to finish so refreshes never overlap.
            self.processes.rule_read = RuleRead::Invalidated;
        }
    }

    fn request_process_rules(&mut self, background: &impl Background) {
        if self.showing_processes()
            && self.can_change()
            && !self.processes.sending
            && self.processes.rule_read == RuleRead::Idle
        {
            self.processes.rule_read = RuleRead::InFlight;
            let backend = self.backend.clone();
            background.run(Work::Load, move || Message::RulesLoaded(backend.process_rules()));
        }
    }

    pub(super) fn submit_process(&mut self, change: Change, background: &impl Background) {
        if !self.can_change() || self.processes.sending || self.dialog.is_some() {
            return;
        }
        let settings = match &change {
            Change::Once { settings, .. } => *settings,
            Change::Save(rule) => rule.settings,
            Change::Remove { .. } | Change::RetryRestore { .. } => Settings::default(),
        };
        if settings.priority == Some(Priority::Realtime) && !self.preferences.show_realtime {
            return;
        }
        if settings.priority == Some(Priority::Realtime)
            || matches!(change, Change::Remove { .. } | Change::RetryRestore { .. })
        {
            self.dialog = Some(Dialog::Process(change));
        } else {
            self.answer_process(change, true, background);
        }
    }

    pub(super) fn answer_process(
        &mut self,
        change: Change,
        agreed: bool,
        background: &impl Background,
    ) {
        if agreed && self.can_change() && !self.processes.sending {
            self.processes.sending = true;
            self.processes.closed = None;
            self.processes.sent_from = match &change {
                Change::Once { .. } | Change::Save(_) => self.processes.editing,
                Change::Remove { .. } | Change::RetryRestore { .. } => None,
            };
            let backend = self.backend.clone();
            background.run(Work::Send, move || {
                Message::ProcessSent(backend.send(&Request::ChangeProcess(change)))
            });
        }
    }

    pub(super) fn showing_processes(&self) -> bool {
        self.page == Page::Processes && !self.unseen && self.link == Link::Ready
    }

    pub(super) fn sync_processes(&mut self, background: &impl Background) {
        if !self.showing_processes() {
            if self.page != Page::Processes || self.link != Link::Ready {
                self.processes.editing = None;
                self.processes.closed = None;
                self.clear_process_report();
                self.processes.rows.clear();
                self.processes.loaded = false;
                self.processes.page = 0;
                self.processes.error = None;
            }
            return;
        }
        if self.processes.report.is_none() {
            self.request_process_rules(background);
        }
        if !self.processes.sampling && !self.processes.waiting {
            self.processes.sampling = true;
            let backend = self.backend.clone();
            background
                .run(Work::ProcessSample, move || Message::SampledProcesses(backend.processes()));
        }
    }

    pub(super) fn sampled_processes(
        &mut self,
        result: Result<Vec<ProcessRow>, Failure>,
        background: &impl Background,
    ) {
        self.processes.sampling = false;
        if !self.showing_processes() {
            return;
        }
        self.processes.loaded = true;
        match result {
            Ok(mut rows) => {
                self.processes.sort.sort(&mut rows);
                if self.processes.editing.is_some() {
                    keep_order(&mut rows, &self.processes.rows);
                }
                self.processes.rows = rows;
                self.processes.error = None;
            }
            Err(error) => {
                self.processes.rows.clear();
                self.processes.error = Some(error);
            }
        }
        // Recheck visibility on the UI thread before starting another read.
        self.processes.waiting = true;
        background.run(Work::ProcessDelay, || {
            std::thread::sleep(Duration::from_secs(2));
            Message::ProcessDue
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::RecordingBackground;
    use syspilot_proto::{process::Eco, process_policy::Rule};

    fn take_report(background: &RecordingBackground) -> Result<Report, Failure> {
        let messages = background.run_named("load");
        let count = messages.len();
        let Ok([Message::RulesLoaded(report)]) = <[Message; 1]>::try_from(messages) else {
            panic!("(rules read): expected one rules response | received: {count} messages");
        };
        report
    }

    fn names(rows: &[ProcessRow]) -> Vec<String> {
        rows.iter().map(|row| format!("{} {}", row.name, row.pid)).collect()
    }

    #[test]
    fn processes_sort_by_name_or_by_what_uses_most_with_unread_ones_last() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let mut rows = app.backend.processes().unwrap();
        rows.iter_mut().find(|row| row.pid == 7052).unwrap().cpu = None;
        app.go(Page::Processes);
        app.sampled_processes(Ok(rows.clone()), &background);
        let by_name = names(&app.processes.rows);
        assert_eq!(by_name[..3], ["Browser.exe 4380", "Browser.exe 8312", "Editor.exe 1376"]);

        app.processes.page = 1;
        app.sort_processes(Some(1));
        let by_cpu = names(&app.processes.rows);
        assert_eq!(by_cpu[0], "Browser.exe 4380", "(by CPU): received {by_cpu:?}");
        assert_eq!(by_cpu[5], "Media player.exe 7052", "(unread CPU): received {by_cpu:?}");
        assert_eq!(app.processes.page, 0, "(another order): expected the first page");

        app.sort_processes(Some(2));
        let by_memory = names(&app.processes.rows);
        assert_eq!(by_memory[1], "Media player.exe 7052", "(by memory): received {by_memory:?}");

        // The list echoes its line when it is drawn, which must not page back.
        app.processes.page = 1;
        app.sort_processes(Some(2));
        app.sort_processes(None);
        assert_eq!(app.processes.page, 1, "(same order again): expected the page kept");

        // The next reading comes in the same order.
        app.sampled_processes(Ok(rows), &background);
        assert_eq!(names(&app.processes.rows), by_memory);
    }

    #[test]
    fn a_new_reading_moves_no_row_while_a_process_is_edited() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let mut rows = app.backend.processes().unwrap();
        app.go(Page::Processes);
        app.sort_processes(Some(1));
        app.sampled_processes(Ok(rows.clone()), &background);
        app.processes.report = Some(Ok(Report::default()));
        let before = names(&app.processes.rows);
        app.edit_process(app.processes.rows[2].id);

        let idle = rows.iter_mut().find(|row| row.pid == 2660).unwrap();
        idle.cpu = Some(90.0);
        let mut started = rows[0].clone();
        started.pid = 1;
        rows.insert(0, started);
        app.sampled_processes(Ok(rows.clone()), &background);
        let during = names(&app.processes.rows);
        assert_eq!(during[..6], before, "(while editing): expected the rows where they were");
        assert_eq!(during[6], "Browser.exe 1", "(a new process): expected it last");

        app.edit_process(None);
        app.sampled_processes(Ok(rows), &background);
        assert_eq!(names(&app.processes.rows)[0], "Recorder.exe 2660", "(editor closed)");
    }

    /// Regression test for #589: focus went to the top of the window when the
    /// editor closed.
    #[test]
    fn focus_returns_to_the_edit_button_once_it_can_be_used_again() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let row = app.backend.processes().unwrap()[0].clone();
        let (id, path) = (row.id.unwrap(), row.path.clone().unwrap());
        app.go(Page::Processes);
        app.sampled_processes(Ok(vec![row]), &background);
        app.processes.report = Some(Ok(Report::default()));

        app.edit_process(Some(id));
        assert_eq!(app.processes.focus_returns_to(), None, "(focus while editing)");
        app.edit_process(None);
        assert_eq!(app.processes.focus_returns_to(), Some(id), "(focus after Cancel)");

        app.edit_process(Some(id));
        let settings = Settings { priority: Some(Priority::Low), eco: None };
        app.submit_process(Change::Once { id, path: path.clone(), settings }, &background);
        app.process_sent(Ok(()));
        assert_eq!(app.processes.focus_returns_to(), None, "(focus while the rules are read)");
        app.processes.report = Some(Ok(Report::default()));
        assert_eq!(app.processes.focus_returns_to(), Some(id), "(focus after Apply once)");

        // A change made elsewhere on the page leaves focus where it is.
        app.answer_process(Change::Remove { path }, true, &background);
        app.process_sent(Ok(()));
        app.processes.report = Some(Ok(Report::default()));
        assert_eq!(app.processes.focus_returns_to(), None, "(focus after removing a rule)");
    }

    /// Regression test for #596: the reply forgot an editor canceled while the
    /// change was on its way, and a rule removed elsewhere closed the editor.
    #[test]
    fn a_reply_closes_only_the_editor_that_sent_the_change() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let row = app.backend.processes().unwrap()[0].clone();
        let (id, path) = (row.id.unwrap(), row.path.clone().unwrap());
        app.go(Page::Processes);
        app.sampled_processes(Ok(vec![row]), &background);
        app.processes.report = Some(Ok(Report::default()));

        app.edit_process(Some(id));
        let settings = Settings { priority: Some(Priority::Low), eco: None };
        app.submit_process(Change::Once { id, path: path.clone(), settings }, &background);
        app.edit_process(None);
        app.process_sent(Ok(()));
        app.processes.report = Some(Ok(Report::default()));
        assert_eq!(app.processes.focus_returns_to(), Some(id), "(focus after Cancel, then reply)");

        app.edit_process(Some(id));
        app.answer_process(Change::Remove { path }, true, &background);
        app.process_sent(Ok(()));
        app.processes.report = Some(Ok(Report::default()));
        assert_eq!(app.processes.editing, Some(id), "(editor after another rule was removed)");
        assert_eq!(
            app.processes.focus_returns_to(),
            None,
            "(focus after another rule was removed)"
        );
    }

    #[test]
    fn retry_restoration_can_be_canceled_without_sending_a_request() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let retry = Change::RetryRestore { path: r"C:\Apps\Editor.exe".into() };
        app.submit_process(retry.clone(), &background);
        assert!(matches!(app.dialog.take(), Some(Dialog::Process(change)) if change == retry));
        app.answer_process(retry, false, &background);
        assert!(background.run_named("send").is_empty());
    }

    #[test]
    fn realtime_needs_opt_in_and_explicit_confirmation() {
        use windows_reactor::ContentDialogButton;
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let change = Change::Save(Rule {
            keep: false,
            path: r"C:\Apps\Editor.exe".into(),
            settings: Settings { priority: Some(Priority::Realtime), eco: None },
        });
        app.submit_process(change.clone(), &background);
        assert!(app.dialog.is_none());
        app.preferences.show_realtime = true;
        app.submit_process(change.clone(), &background);
        assert_eq!(app.dialog.take().unwrap().default_button(), ContentDialogButton::Close);
        app.answer_process(change, false, &background);
        assert!(background.run_named("send").is_empty());
    }

    #[test]
    fn editing_a_saved_rule_keeps_its_hidden_eco_setting() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let row = app.backend.processes().unwrap()[0].clone();
        let id = row.id.unwrap();
        let settings = Settings { priority: Some(Priority::Low), eco: Some(Eco::On) };
        let rule = Rule { keep: false, path: row.path.clone().unwrap(), settings };
        app.go(Page::Processes);
        app.sampled_processes(Ok(vec![row]), &background);
        app.processes.report = Some(Ok(Report { rules: vec![rule], ..Report::default() }));

        app.edit_process(Some(id));

        assert_eq!(app.level(), crate::model::ViewLevel::Simple);
        assert_eq!(app.processes.editing, Some(id));
        assert_eq!(
            app.processes.draft, settings,
            "(draft in Simple mode): expected the saved priority and EcoQoS | received: {:?}",
            app.processes.draft
        );
    }

    /// Regression test: the editor opened empty for a program started with
    /// its path in another case than the saved rule.
    #[test]
    fn editing_starts_from_a_rule_saved_with_the_path_in_another_case() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let row = app.backend.processes().unwrap()[0].clone();
        let id = row.id.unwrap();
        let settings = Settings { priority: Some(Priority::Low), eco: Some(Eco::On) };
        let saved_path = row.path.clone().unwrap().to_uppercase();
        let rule = Rule { keep: false, path: saved_path.clone(), settings };
        app.go(Page::Processes);
        app.sampled_processes(Ok(vec![row]), &background);
        app.processes.report = Some(Ok(Report { rules: vec![rule], ..Report::default() }));

        app.edit_process(Some(id));

        assert_eq!(
            app.processes.draft, settings,
            "(draft for a rule saved as {saved_path}): expected the saved settings | received: {:?}",
            app.processes.draft
        );
    }

    #[test]
    fn stale_rule_report_cannot_hide_a_completed_save() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        let rule = Rule {
            keep: false,
            path: r"C:\Apps\Browser.exe".into(),
            settings: Settings { priority: Some(Priority::Low), eco: None },
        };
        app.go(Page::Processes);
        app.sync_processes(&background);
        let stale = take_report(&background);
        assert!(stale.as_ref().unwrap().rules.is_empty());

        app.submit_process(Change::Save(rule.clone()), &background);
        let [Message::ProcessSent(result)]: [Message; 1] =
            background.run_named("send").try_into().unwrap_or_else(|messages: Vec<_>| {
                panic!(
                    "(save): expected one completed send | received: {} messages",
                    messages.len()
                )
            })
        else {
            panic!("(save): expected a process change response");
        };
        assert_eq!(result, Ok(()));
        app.process_sent(result);
        app.sync_processes(&background);
        assert!(background.run_named("load").is_empty());
        app.process_rules_loaded(stale);
        app.sync_processes(&background);

        let report = take_report(&background).unwrap();
        assert_eq!(
            report.rules,
            [rule],
            "(after delayed report): expected the saved rule in the new read | received: {:?}",
            report.rules
        );
    }

    #[test]
    fn visible_rules_refresh_even_after_read_failure_or_with_launch_only_rules() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        app.go(Page::Processes);
        app.sync_processes(&background);
        assert_eq!(background.run_named("load").len(), 1);
        app.process_rules_loaded(Err(Failure::NotRunning));

        let rule = Rule {
            keep: false,
            path: r"C:\Apps\Browser.exe".into(),
            settings: Settings { priority: Some(Priority::Low), eco: None },
        };
        app.backend.send(&Request::ChangeProcess(Change::Save(rule.clone()))).unwrap();
        app.process_due(&background);
        app.sync_processes(&background);
        let report = take_report(&background).unwrap();
        assert_eq!(
            report.rules,
            std::slice::from_ref(&rule),
            "(after report failure): expected the launch rule in the new report | received: {:?}",
            report.rules
        );
        app.process_rules_loaded(Ok(report));

        app.backend.send(&Request::ChangeProcess(Change::Remove { path: rule.path })).unwrap();
        app.process_due(&background);
        app.sync_processes(&background);
        let report = take_report(&background).unwrap();
        assert!(
            report.rules.is_empty() && report.history.len() == 2,
            "(external removal): expected no rules and two history entries | received: {report:?}"
        );
        app.process_rules_loaded(Ok(report));
        app.set_unseen(true);
        app.process_due(&background);
        app.sync_processes(&background);
        assert!(background.run_named("load").is_empty());
    }

    #[test]
    fn sampling_stops_when_hidden_and_never_overlaps() {
        let mut app = App::showing(Default::default());
        let background = RecordingBackground::default();
        app.sync_processes(&background);
        app.go(Page::Processes);
        app.set_unseen(true);
        app.sync_processes(&background);
        assert!(background.run_named("process sample").is_empty());
        app.set_unseen(false);
        app.sync_processes(&background);
        app.sync_processes(&background);
        let messages = background.run_named("process sample");
        let [Message::SampledProcesses(Ok(rows))] = messages.as_slice() else {
            panic!(
                "(visible Processes): expected one successful sample | received: {} messages",
                messages.len()
            );
        };
        app.sampled_processes(Ok(rows.clone()), &background);
        app.sync_processes(&background);
        assert_eq!(app.processes.rows[0].name, "Browser.exe");
        assert!(background.run_named("process sample").is_empty());
        app.go(Page::Home);
        app.sync_processes(&background);
        app.sampled_processes(Ok(rows.clone()), &background);
        assert!(app.processes.rows.is_empty());
        assert!(!app.processes.loaded);
    }
}
