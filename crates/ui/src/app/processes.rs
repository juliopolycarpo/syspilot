//! Sample on a background thread only while the process list is visible.

use syspilot_proto::process::ProcessRow;

use super::{App, Background, Failure, Link, Message, Page, Work};
use std::time::Duration;

#[derive(Default)]
pub struct Processes {
    pub rows: Vec<ProcessRow>,
    pub page: usize,
    pub error: Option<Failure>,
    pub(super) waiting: bool,
    sampling: bool,
    pub loaded: bool,
}

impl App {
    fn showing_processes(&self) -> bool {
        self.page == Page::Processes && !self.unseen && self.link == Link::Ready
    }

    pub(super) fn sync_processes(&mut self, background: &impl Background) {
        if !self.showing_processes() {
            if self.page != Page::Processes || self.link != Link::Ready {
                self.processes.rows.clear();
                self.processes.loaded = false;
                self.processes.page = 0;
                self.processes.error = None;
            }
            return;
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
                rows.sort_by_cached_key(|row| (row.name.to_lowercase(), row.pid));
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
