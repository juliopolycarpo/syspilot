//! SysPilot update companion.
//!
//! When the user asks for an update, the app starts this and closes: Windows
//! Installer is about to replace its files. The companion shows the update
//! as it runs and opens the app again once the new version is in place, or
//! says why it is not.
//!
//! It is a small executable with no toolkit, and the app runs it from a
//! copy outside the installation folder, so nothing it holds is a file the
//! update replaces. It changes nothing: it only looks at the service's pipe
//! and at Windows Installer (see [`watch`]), and starts the app. Its window
//! is drawn with what Windows has (see [`window`]), with the task dialog in
//! reserve (see [`dialog`]).
//!
//! `syspilot-companion --instance <name> --from <version> --app <path>
//! [--to <version>] [--theme system|light|dark] [--language system|en|es|fr|pt-br]`
#![windows_subsystem = "windows"]

mod access;
mod dialog;
mod follow;
mod keys;
mod layout;
mod paint;
mod probe;
mod progress;
mod screen;
mod surface;
mod system;
mod theme;
mod watch;
mod win32;
mod window;

use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use syspilot_proto::Instance;
use syspilot_proto::update::{CompanionTheme, INSTALL_LOG};
use syspilot_text::{Language, LanguageChoice, companion as text};

use crate::dialog::TaskDialogs;
use crate::follow::{Follower, GiveUp};
use crate::probe::{MachineProbe, Probe};
use crate::surface::{Choice, ProgressEnd, Surface};
use crate::watch::{Phase, UPDATE_TIMEOUT, Watch};

/// Time between two looks.
const LOOK_INTERVAL: Duration = Duration::from_millis(500);
/// How much longer than the watch's own timeout the companion waits for a
/// watch that stopped publishing, stuck in a look that never returns.
const STUCK_WATCH_GRACE: Duration = Duration::from_secs(60);
/// How long after it started the companion waits for the watch to end the
/// update. The window gives up then, and so does the wait when no window
/// could be made.
const GIVE_UP_AFTER: Duration = UPDATE_TIMEOUT.saturating_add(STUCK_WATCH_GRACE);

/// What the command line says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Options {
    /// The service instance being updated.
    instance: Instance,
    /// The version running when the update was started.
    from: String,
    /// The version being installed, when the app knew it.
    to: Option<String>,
    /// The app to open again.
    app: PathBuf,
    /// The app's theme, which the window takes.
    theme: CompanionTheme,
    /// The app's language preference, resolved against Windows when `System`.
    language: LanguageChoice,
}

fn parse(arguments: &[String]) -> Result<Options, String> {
    let (mut instance, mut from, mut to, mut app) = (None, None, None, None);
    let mut theme = CompanionTheme::System;
    let mut language = LanguageChoice::System;
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        let value = rest
            .next()
            .cloned()
            .ok_or_else(|| format!("({argument}): expected a value | received: nothing"))?;
        match argument.as_str() {
            "--instance" => {
                instance = Some(Instance::named(&value).map_err(|error| error.to_string())?);
            }
            "--from" => from = Some(value),
            "--to" => to = Some(value),
            "--app" => app = Some(PathBuf::from(value)),
            "--theme" => {
                theme = CompanionTheme::parse(&value).ok_or_else(|| {
                    format!("(--theme): expected system | light | dark | received: {value}")
                })?;
            }
            "--language" => {
                language = LanguageChoice::parse(&value).ok_or_else(|| {
                    format!(
                        "(--language): expected {} | received: {value}",
                        LanguageChoice::arguments()
                    )
                })?;
            }
            other => {
                return Err(format!(
                    "(argument): expected --instance, --from, --to, --app, --theme or --language | received: {other}"
                ));
            }
        }
    }
    let missing = |name: &str| format!("({name}): expected a value | received: no {name}");
    Ok(Options {
        instance: instance.ok_or_else(|| missing("--instance"))?,
        from: from.ok_or_else(|| missing("--from"))?,
        to,
        app: app.ok_or_else(|| missing("--app"))?,
        theme,
        language,
    })
}

/// Where Windows Installer logs the update of `instance`: the service's
/// update directory.
///
/// The drive is the one the kernel says Windows runs from, like the app's
/// data directory, not what `%ProgramData%` says: the companion runs with the
/// user's environment, where that can be set to anything. The path only goes
/// into a message, but the message should not send the user to a folder
/// somebody else chose.
fn install_log(instance: &Instance) -> String {
    let program_data = syspilot_proto::win::program_data_directory()
        .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"));
    program_data.join(instance.name()).join("updates").join(INSTALL_LOG).display().to_string()
}

/// Looks until the update is over, handing every phase to `publish`, and
/// returns the last one. `elapsed` is the time since the update was
/// started; `pause` waits between two looks.
fn follow(
    probe: &mut dyn Probe,
    watch: &mut Watch,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(),
    mut publish: impl FnMut(&Phase),
) -> Phase {
    loop {
        let phase = watch.see(&probe.observe(), elapsed());
        publish(&phase);
        if phase.is_final() {
            return phase;
        }
        pause();
    }
}

/// The thread that follows the update, looking every [`LOOK_INTERVAL`].
struct Watcher {
    /// The phase it published last, which a window shows.
    shared: Arc<Mutex<Phase>>,
    /// The phase it ended with. Its sender is dropped with the thread, so a
    /// thread that panicked leaves this closed and empty.
    ended: Receiver<Phase>,
}

impl Watcher {
    /// Starts following an update with `watch`, taking a look with `probe`
    /// every `interval`.
    fn start(mut probe: impl Probe + Send + 'static, mut watch: Watch, interval: Duration) -> Self {
        let shared = Arc::new(Mutex::new(Phase::Working(watch::Step::Preparing)));
        let published = shared.clone();
        let (end, ended) = mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let last = follow(
                &mut probe,
                &mut watch,
                || started.elapsed(),
                || std::thread::sleep(interval),
                |phase| *published.lock().unwrap_or_else(PoisonError::into_inner) = phase.clone(),
            );
            // Nobody is left to hear it when the window ended the update first.
            _ = end.send(last);
        });
        Self { shared, ended }
    }

    /// The phase the update ended with, waiting for it until `deadline` at
    /// most. A look can block on a service that accepted the connection and
    /// never answers, and then the watch never ends by itself: at the
    /// deadline the update ends as `stuck`, and the thread is left behind
    /// for the process to take with it when it exits.
    fn ended_by(&self, deadline: Instant, stuck: Phase, language: Language) -> Phase {
        match self.ended.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(last) => last,
            Err(RecvTimeoutError::Timeout) => stuck,
            Err(RecvTimeoutError::Disconnected) => {
                Phase::Failed(text::disconnected_reason(language).to_owned())
            }
        }
    }
}

/// The arguments the app is opened with: the instance, unless it is the
/// product. Nothing else, so that a new app that no longer knows an
/// argument does not fall back to the product's service.
fn app_arguments(instance: &Instance) -> Vec<String> {
    if instance.is_product() {
        Vec::new()
    } else {
        vec!["--instance".to_owned(), instance.name().to_owned()]
    }
}

/// Opens the app. It inherits this process's rights, which are the old
/// app's, so it does not ask for elevation again.
fn open_app(options: &Options, language: Language) -> Result<(), String> {
    let mut command = Command::new(&options.app);
    command.args(app_arguments(&options.instance));
    if let Some(folder) = options.app.parent() {
        command.current_dir(folder);
    }
    command.spawn().map(drop).map_err(|error| {
        text::app_spawn_failed_reason(
            language,
            &options.app.display().to_string(),
            &error.to_string(),
        )
    })
}

/// The drawn window, or the task dialog when it cannot be made.
fn open_surface(theme: CompanionTheme, language: Language) -> Box<dyn Surface> {
    match window::Window::open(theme, language) {
        Ok(window) => Box::new(window),
        Err(_) => Box::new(TaskDialogs::new(language)),
    }
}

/// Whether the app is to be opened once following ended as `end`, after
/// telling of a failure on `surface`. `unseen` gives the phase the watch
/// ended with, waiting for it, when no window could show it.
fn conclude(
    end: ProgressEnd,
    unseen: impl FnOnce() -> Phase,
    surface: &mut dyn Surface,
    language: Language,
) -> bool {
    let (last, shown) = match end {
        ProgressEnd::Ended(phase) => (phase, true),
        // Closed by the user: the update goes on, and nobody waits for it.
        ProgressEnd::Closed => return false,
        // Without a window the update is still followed, unseen, so that
        // the app comes back all the same.
        ProgressEnd::NotShown => (unseen(), false),
    };
    match last {
        Phase::Ready | Phase::AlreadyCurrent => true,
        // No window either, then, to offer the app from: open it, and it
        // shows the update's state.
        Phase::Failed(_) if !shown => true,
        Phase::Failed(reason) => {
            surface.fail(text::failed_headline(language), &reason, true) == Choice::OpenApp
        }
        Phase::Working(_) => false,
    }
}

/// Shows the update on `surface` until it ends and says whether the app is
/// to be opened. Without a window to show it, the watch is waited for until
/// `deadline` and the update then ends as `stuck`, the same as the window
/// ends it when `follower` gives up.
fn follow_on(
    surface: &mut dyn Surface,
    watcher: &Watcher,
    follower: Follower,
    deadline: Instant,
    stuck: Phase,
    language: Language,
) -> bool {
    let end = surface.follow(&watcher.shared, follower);
    conclude(end, || watcher.ended_by(deadline, stuck, language), surface, language)
}

fn run(options: &Options) {
    let language = options.language.resolve_for_system();
    let log = install_log(&options.instance);
    let stuck = watch::timed_out(&log, language);
    let give_up = GiveUp::new(GIVE_UP_AFTER, stuck.clone());
    // The same moment for a window that gives up and for a wait with none.
    let deadline = give_up.deadline();
    let watcher = Watcher::start(
        MachineProbe::new(options.instance.clone(), &options.from),
        Watch::new(&options.from, &log, language),
        LOOK_INTERVAL,
    );
    let follower = Follower::new(options.to.as_deref(), give_up, language);

    let mut surface = open_surface(options.theme, language);
    if !follow_on(surface.as_mut(), &watcher, follower, deadline, stuck, language) {
        return;
    }
    // The app takes over; the window comes back only if it does not open.
    surface.hide();
    if let Err(problem) = open_app(options, language) {
        surface.fail(text::app_didnt_open_headline(language), &problem, false);
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match parse(&arguments) {
        Ok(options) => run(&options),
        // Only the app starts this; a bad command line is a bug in it.
        Err(problem) => {
            let language = Language::from_windows();
            _ = open_surface(CompanionTheme::System, language).fail(
                text::cannot_follow_headline(language),
                &problem,
                false,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{PanickingProbe, ScriptedProbe, StuckProbe};
    use crate::watch::{Observation, Service, Step};
    use std::path::Path;

    /// A window that remembers the failures it was asked to tell of and
    /// answers each with `choice`.
    struct RecordingSurface {
        choice: Choice,
        /// How following the update ends: the user closing the window.
        end: ProgressEnd,
        failures: Vec<(String, String, bool)>,
    }

    impl RecordingSurface {
        fn answering(choice: Choice) -> Self {
            Self { choice, end: ProgressEnd::Closed, failures: Vec::new() }
        }

        /// Follows the update to `end` instead of a closed window.
        fn following_ends_as(mut self, end: ProgressEnd) -> Self {
            self.end = end;
            self
        }
    }

    impl Surface for RecordingSurface {
        fn follow(&mut self, _shared: &Arc<Mutex<Phase>>, _follower: Follower) -> ProgressEnd {
            self.end.clone()
        }

        fn fail(&mut self, headline: &str, reason: &str, can_open: bool) -> Choice {
            self.failures.push((headline.to_owned(), reason.to_owned(), can_open));
            self.choice
        }

        fn hide(&mut self) {}
    }

    fn unreachable_watch() -> Phase {
        panic!("(watch): expected not to be waited for")
    }

    #[test]
    fn a_finished_update_opens_the_app_without_a_word() {
        let mut surface = RecordingSurface::answering(Choice::Close);
        for phase in [Phase::Ready, Phase::AlreadyCurrent] {
            assert!(
                conclude(
                    ProgressEnd::Ended(phase.clone()),
                    unreachable_watch,
                    &mut surface,
                    Language::English,
                ),
                "{phase:?}"
            );
        }
        assert!(surface.failures.is_empty(), "(finished): received {:?}", surface.failures);
    }

    #[test]
    fn a_closed_window_opens_nothing() {
        let mut surface = RecordingSurface::answering(Choice::OpenApp);
        assert!(!conclude(ProgressEnd::Closed, unreachable_watch, &mut surface, Language::English));
        assert!(surface.failures.is_empty());
    }

    #[test]
    fn a_failure_is_told_and_the_app_opens_only_if_asked() {
        let failed = || ProgressEnd::Ended(Phase::Failed("Because.".into()));
        let mut opening = RecordingSurface::answering(Choice::OpenApp);
        assert!(conclude(failed(), unreachable_watch, &mut opening, Language::English));
        assert_eq!(
            opening.failures,
            [("The update didn't finish".to_owned(), "Because.".to_owned(), true)]
        );
        let mut closing = RecordingSurface::answering(Choice::Close);
        assert!(
            !conclude(failed(), unreachable_watch, &mut closing, Language::English),
            "(Close): expected no app"
        );
    }

    #[test]
    fn without_a_window_the_watch_is_waited_for_and_the_app_opens_even_on_failure() {
        let mut surface = RecordingSurface::answering(Choice::Close);
        let failed = || Phase::Failed("Because.".into());
        assert!(conclude(ProgressEnd::NotShown, failed, &mut surface, Language::English));
        assert!(
            surface.failures.is_empty(),
            "(no window): expected no failure shown | received: {:?}",
            surface.failures
        );
    }

    /// The deadline the tests give a watch that is stuck: short, so that
    /// the wait ends quickly.
    const SHORT_BOUND: Duration = Duration::from_millis(100);
    /// How long a test lets a wait that should have ended at its deadline
    /// run before it fails, well past any deadline above.
    const HANG_LIMIT: Duration = Duration::from_secs(10);
    const LOG: &str = "install.log";

    /// Runs `work` on another thread and returns what it gives, or fails
    /// naming `what` when it has not finished after [`HANG_LIMIT`]. A wait
    /// that never ends would otherwise be a test that nextest kills two
    /// minutes later, with no word on what hung.
    fn finishing_within_the_hang_limit<T: Send + 'static>(
        what: &str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || _ = done.send(work()));
        match result.recv_timeout(HANG_LIMIT) {
            Ok(value) => value,
            Err(error) => panic!(
                "({what}): expected it to finish within {HANG_LIMIT:?} | received: still waiting ({error})"
            ),
        }
    }

    fn watcher_over(probe: impl Probe + Send + 'static) -> Watcher {
        Watcher::start(probe, Watch::new("0.3.0", LOG, Language::English), Duration::from_millis(1))
    }

    fn follower_that_gives_up_late() -> Follower {
        let give_up = GiveUp::new(Duration::from_secs(60), Phase::Failed("gave up".to_owned()));
        Follower::new(None, give_up, Language::English)
    }

    #[test]
    fn a_watch_that_ends_is_waited_for_and_publishes_where_it_ended() {
        let probe = ScriptedProbe(vec![Observation {
            service: Service::OtherProtocol,
            installer_busy: false,
        }]);
        let watcher = watcher_over(probe);
        let last = watcher.ended_by(
            Instant::now() + HANG_LIMIT,
            watch::timed_out(LOG, Language::English),
            Language::English,
        );
        assert_eq!(last, Phase::Ready, "(watch over a new version and an idle installer)");
        assert_eq!(
            *watcher.shared.lock().unwrap(),
            Phase::Ready,
            "(published phase): expected the one the watch ended with"
        );
    }

    #[test]
    fn a_watch_stuck_in_a_look_is_given_up_on_at_the_deadline() {
        let (probe, _release) = StuckProbe::new();
        let watcher = watcher_over(probe);
        let deadline = Instant::now() + SHORT_BOUND;
        let stuck = watch::timed_out(LOG, Language::English);
        let last = finishing_within_the_hang_limit("a watch stuck in a look", {
            let stuck = stuck.clone();
            move || watcher.ended_by(deadline, stuck, Language::English)
        });
        assert_eq!(last, stuck, "(stuck watch): expected it to end as timed out");
        assert!(
            Instant::now() >= deadline,
            "(stuck watch): expected the wait to last until the deadline | received: it ended early"
        );
    }

    #[test]
    fn a_watch_thread_that_died_ends_the_update_as_not_followed() {
        let watcher = watcher_over(PanickingProbe);
        let last = watcher.ended_by(
            Instant::now() + HANG_LIMIT,
            watch::timed_out(LOG, Language::English),
            Language::English,
        );
        assert_eq!(last, Phase::Failed("The update couldn't be followed.".to_owned()));
    }

    /// The defect of #302: with no window, `conclude` waited for the watch
    /// without a limit, so a look stuck on a service that never answers
    /// kept a hidden companion alive and the app was never opened.
    #[test]
    fn without_a_window_a_stuck_watch_is_given_up_on_and_the_app_still_opens() {
        let (probe, _release) = StuckProbe::new();
        let watcher = watcher_over(probe);
        let deadline = Instant::now() + SHORT_BOUND;
        let (opens_app, failures) = finishing_within_the_hang_limit(
            "following with no window over a stuck watch",
            move || {
                let mut surface = RecordingSurface::answering(Choice::Close)
                    .following_ends_as(ProgressEnd::NotShown);
                let opens_app = follow_on(
                    &mut surface,
                    &watcher,
                    follower_that_gives_up_late(),
                    deadline,
                    watch::timed_out(LOG, Language::English),
                    Language::English,
                );
                (opens_app, surface.failures)
            },
        );
        assert!(opens_app, "(no window, stuck watch): expected the app opened | received: not");
        assert!(
            failures.is_empty(),
            "(no window, stuck watch): expected no failure shown | received: {failures:?}"
        );
    }

    use syspilot_proto::message::UpdateState;

    fn arguments(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn every_option_is_understood() {
        let options = parse(&arguments(
            r"--instance SysPilot-Test.ui --from 0.3.0 --to 0.3.1 --app C:\SysPilot\syspilot.exe",
        ))
        .unwrap();
        assert_eq!(options.instance.name(), "SysPilot-Test.ui");
        assert_eq!((options.from.as_str(), options.to.as_deref()), ("0.3.0", Some("0.3.1")));
        assert_eq!(options.app, PathBuf::from(r"C:\SysPilot\syspilot.exe"));
        let without_target = parse(&arguments("--instance SysPilot --from 0.3.0 --app a.exe"));
        let without_target = without_target.unwrap();
        assert_eq!(without_target.to, None);
        assert_eq!(without_target.theme, CompanionTheme::System, "(no --theme)");
        assert_eq!(without_target.language, LanguageChoice::System, "(no --language)");
        let dark = parse(&arguments(
            "--instance SysPilot --from 0.3.0 --app a.exe --theme dark --language pt-br",
        ))
        .unwrap();
        assert_eq!(dark.theme, CompanionTheme::Dark);
        assert_eq!(dark.language, LanguageChoice::PortugueseBrazil);
    }

    #[test]
    fn an_unknown_theme_or_language_is_named() {
        let refused =
            parse(&arguments("--instance SysPilot --from 0.3.0 --app a.exe --theme Dark"));
        assert_eq!(
            refused.unwrap_err(),
            "(--theme): expected system | light | dark | received: Dark"
        );
        let bad_lang =
            parse(&arguments("--instance SysPilot --from 0.3.0 --app a.exe --language de"));
        assert_eq!(
            bad_lang.unwrap_err(),
            "(--language): expected system | en | es | fr | pt-br | received: de"
        );
    }

    #[test]
    fn mistakes_name_what_was_received() {
        assert_eq!(
            parse(&arguments("--from 0.3.0 --app a.exe")).unwrap_err(),
            "(--instance): expected a value | received: no --instance"
        );
        assert_eq!(
            parse(&arguments("--instance SysPilot --from")).unwrap_err(),
            "(--from): expected a value | received: nothing"
        );
        assert_eq!(
            parse(&arguments("--colour red")).unwrap_err(),
            "(argument): expected --instance, --from, --to, --app, --theme or --language | received: --colour"
        );
        assert_eq!(
            parse(&arguments("--instance a/b --from 1 --app a.exe")).unwrap_err(),
            Instance::named("a/b").unwrap_err().to_string(),
            "(--instance a/b): expected the instance name's own error"
        );
    }

    #[test]
    fn the_app_is_opened_for_its_instance_and_nothing_else() {
        assert!(app_arguments(&Instance::product()).is_empty());
        let test = Instance::named("SysPilot-Test.ui").unwrap();
        assert_eq!(app_arguments(&test), ["--instance", "SysPilot-Test.ui"]);
    }

    #[test]
    fn the_log_is_in_the_instances_update_directory() {
        let log = install_log(&Instance::named("SysPilot-Test.ui").unwrap());
        assert!(log.ends_with(r"SysPilot-Test.ui\updates\install.log"), "{log}");
        // On the drive the kernel names, as the app's data directory is.
        let program_data = syspilot_proto::win::program_data_directory().unwrap();
        assert!(
            Path::new(&log).starts_with(&program_data),
            "(install log): expected it under {program_data:?} | received: {log}"
        );
    }

    #[test]
    fn following_publishes_every_phase_and_stops_at_the_final_one() {
        let mut probe = ScriptedProbe(vec![
            Observation {
                service: Service::Answering {
                    version: "0.3.0".into(),
                    update: UpdateState::Installing,
                },
                installer_busy: false,
            },
            Observation { service: Service::Absent, installer_busy: true },
            Observation { service: Service::OtherProtocol, installer_busy: false },
        ]);
        let mut watch = Watch::new("0.3.0", "install.log", Language::English);
        let (mut seconds, mut pauses, mut published) = (0, 0, Vec::new());
        let last = follow(
            &mut probe,
            &mut watch,
            || {
                seconds += 1;
                Duration::from_secs(seconds)
            },
            || pauses += 1,
            |phase| published.push(phase.clone()),
        );
        assert_eq!(last, Phase::Ready);
        assert_eq!(
            published,
            [Phase::Working(Step::Preparing), Phase::Working(Step::Installing), Phase::Ready]
        );
        assert_eq!(pauses, 2, "(pauses): expected one between two looks");
    }
}
