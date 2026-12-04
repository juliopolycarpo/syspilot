//! Time and language: what the Time and language page shows and changes,
//! and keeping what the profile's region settings ask for.
//!
//! A [`RegionChange`] is carried out at once and returns the settings to
//! store, as a power change does: these are the user's own values, which
//! SysPilot applies but never reverts. Turning keeping off leaves the
//! system as it is.
//!
//! - The time settings belong to the machine and are set here, through the
//!   time zone API, the automatic time zone's service and the Windows Time
//!   service.
//! - A user's language settings are set by a process of that user's, which
//!   runs the International cmdlets (a [`RegionJob`]); the keeper only reads
//!   them, from the user's hive, to tell whether they changed. Jobs run one
//!   at a time, outside the event loop: a [`RegionRunner`] starts them and
//!   an [`Event::RegionFinished`](crate::events::Event::RegionFinished)
//!   says how they ended.
//! - Kept, the settings are applied again when the service starts, when the
//!   PC wakes, when the user signs in, when their keys change and when
//!   their last language job ends: the keys of a user whose job runs or
//!   waits are left to the job, so what changed meanwhile is seen then.
//!   Something that keeps changing them back gets them held back, as the
//!   power settings are, until the next start or wake, or until the user
//!   applies them again.
//! - Syncing the clock is a job too. Asked for, it follows each time the
//!   settings are applied (start, wake, "apply again", a change on the
//!   page, a time setting put back), kept or not: a PC
//!   that also runs Linux, or whose BIOS was reset, starts with a clock
//!   that is hours or years off. A sync that fails on its own is tried
//!   again a few times, as the network may not be up yet.
//!
//! What the keeper does on its own is told as [`RegionEvent`]s, which the
//! core has the enforcer write to the history, as for the power settings.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::keeper::{Restores, join_words, refused};
use syspilot_engine::ops::WatchSpec;
use syspilot_engine::os::{
    AUTO_TIME_ZONE_SERVICE, Hive, OsError, OsErrorKind, TIME_SERVICE_PARAMETERS_KEY, TIME_ZONE_KEY,
    TimeAndLanguage, USER_DESKTOP_KEY, USER_INTERNATIONAL_KEY, UserLanguageSettings,
};
use syspilot_proto::message::{ErrorCode, HistoryKind, ServiceError};
use syspilot_proto::region::{
    ClockStatus, HELD_BACK_TEXT, JobFailure, Language, MAX_KEYBOARDS, MAX_LANGUAGES, MAX_USERS,
    RegionChange, RegionConfig, RegionProblem, RegionStatus, TimePart, UserPart, UserRegion,
    UserRegionStatus, same_language_tag, validate_location, validate_tag, validate_tip,
};

/// Why the languages can't be shown or changed for a client with no
/// session of their own: an app elevated with another administrator's
/// account, whose jobs would have nowhere to run.
fn no_session_text() -> String {
    RegionProblem::NoSession.to_string()
}

/// Why a new account's settings can't be kept: the profile keeps at most
/// [`MAX_USERS`] accounts, and that many are kept.
fn users_full() -> ServiceError {
    refused(
        ErrorCode::Failed,
        format!(
            "SysPilot keeps the language settings of up to {MAX_USERS} accounts, and that many are kept already. Turning \"Keep these settings\" off and on again starts over, but it forgets what's kept for every account."
        ),
    )
}

/// Whether `config` can keep settings for the user with `sid`: they have
/// an entry already, or there is room for one more once entries that keep
/// nothing are dropped.
fn make_room_for(config: &mut RegionConfig, sid: &str) -> bool {
    if config.user(sid).is_some() {
        return true;
    }
    config.users.retain(|user| !user.is_empty());
    config.users.len() < MAX_USERS
}

/// How long after a failed sync that SysPilot started on its own it tries
/// again, doubled for each try after the first.
const SYNC_RETRY: Duration = Duration::from_secs(60);
/// How many times a sync SysPilot started on its own is tried again.
const SYNC_RETRIES: u32 = 3;
/// What sentences of a problem are joined with.
const PROBLEM_SEPARATOR: &str = " ";

/// Something that happened that may call for the time and language
/// settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionTrigger {
    /// The service started.
    Boot,
    /// The PC woke up.
    Resume,
    /// The user with this SID signed in.
    Logon(String),
    /// A watched key changed: a machine key (`None`) or a key of the user
    /// with this SID.
    Changed(Option<String>),
    /// The user asked to apply the settings again.
    ApplyAgain,
}

impl RegionTrigger {
    /// Why settings were put back, as the end of the history line, in the
    /// words of the power settings' lines. `None` when the user asked.
    fn cause(&self) -> Option<&'static str> {
        match self {
            Self::Boot => Some("after a restart"),
            Self::Resume => Some("after the PC woke up"),
            Self::Logon(_) => Some("when the user signed in"),
            Self::Changed(_) => Some("after something else changed them"),
            Self::ApplyAgain => None,
        }
    }

    /// Whether the trigger starts keeping afresh: holding back ends and
    /// the clock is synced, if that is asked for.
    fn is_fresh_start(&self) -> bool {
        matches!(self, Self::Boot | Self::Resume | Self::ApplyAgain)
    }

    /// What a change under `hive` is: a machine key, or a key of the user
    /// whose hive it is.
    pub fn changed_in(hive: &Hive) -> Self {
        match hive {
            Hive::Machine => Self::Changed(None),
            Hive::User(sid) => Self::Changed(Some(sid.clone())),
        }
    }
}

/// Work done by a process, outside the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegionJob {
    /// Sets a user's language settings, as that user: the parts of
    /// `settings` that are there (languages, display language, format,
    /// location).
    User {
        /// The user's SID.
        sid: String,
        /// What to set.
        settings: UserRegion,
    },
    /// Syncs the clock with the internet.
    SyncClock,
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionOutcome {
    /// The job.
    pub job: RegionJob,
    /// `Err` says what didn't happen, as data the app words.
    pub result: Result<(), JobFailure>,
}

/// Starts jobs.
pub trait RegionRunner {
    /// Starts `job` without waiting for it. When it ends, an
    /// [`Event::RegionFinished`](crate::events::Event::RegionFinished)
    /// reaches the event loop.
    fn start(&mut self, job: RegionJob);
}

/// A runner for a core that starts no job, as the one that puts everything
/// back when SysPilot is removed: that core triggers nothing. A job given
/// to it is dropped, and the keeper waits for it forever.
pub struct NoRegionRunner;

impl RegionRunner for NoRegionRunner {
    fn start(&mut self, _job: RegionJob) {}
}

/// One line for the History page: something the keeper did on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionEvent {
    /// What kind of line it is.
    pub kind: HistoryKind,
    /// What happened, in plain words.
    pub detail: String,
}

/// A job, with the end of its history line: `None` when the user asked
/// for it, which the page shows, so no line is written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Queued {
    job: RegionJob,
    cause: Option<&'static str>,
}

/// Syncing the clock.
#[derive(Debug, Default)]
struct Clock {
    synced_unix: Option<u64>,
    problem: Option<JobFailure>,
    /// When a sync that failed on its own is tried again.
    retry_at: Option<Instant>,
    /// Tries since the last sync that SysPilot started on its own.
    retries: u32,
    /// The cause of the sync being retried.
    retry_cause: Option<&'static str>,
}

/// The time and language settings and what is kept of them.
pub struct RegionKeeper {
    system: Box<dyn TimeAndLanguage>,
    runner: Box<dyn RegionRunner>,
    running: Option<Queued>,
    waiting: VecDeque<Queued>,
    /// When the settings were put back after a change, within the window.
    restores: Restores,
    held_back: bool,
    /// What the last attempt to keep the time settings could not put back.
    problems: Vec<RegionProblem>,
    /// The failures of `problems` last written to the history.
    told: Vec<RegionProblem>,
    /// Why a user's last job failed, by upper-case SID.
    user_problems: HashMap<String, RegionProblem>,
    clock: Clock,
    /// The users with kept settings whose hives were last found loaded, by
    /// upper-case SID: their keys are watched.
    signed_in: BTreeSet<String>,
    events: Vec<RegionEvent>,
}

/// What a failed call tells the user: what did not happen, then Windows'
/// own reason.
fn failed(what: &str, error: &OsError) -> ServiceError {
    let code = match error.kind {
        OsErrorKind::NotFound => ErrorCode::NotFound,
        _ => ErrorCode::Failed,
    };
    refused(code, format!("Windows didn't {what}. {error}"))
}

fn same_text(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (a, b) => a == b,
    }
}

/// Whether two language lists are the same: the same languages, as
/// [`same_language_tag`] compares them, and keyboards in the same order,
/// whatever the case.
fn same_languages(kept: &[Language], now: &[Language]) -> bool {
    kept.len() == now.len()
        && kept.iter().zip(now).all(|(kept, now)| {
            same_language_tag(&kept.tag, &now.tag)
                // Kept without keyboards, it takes what Windows gives it.
                && (kept.keyboards.is_empty()
                    || kept.keyboards.len() == now.keyboards.len()
                        && kept
                            .keyboards
                            .iter()
                            .zip(&now.keyboards)
                            .all(|(a, b)| a.eq_ignore_ascii_case(b)))
        })
}

/// What of `kept` the user doesn't have now: the parts to set again, as a
/// [`UserRegion`] with only those parts. The languages carry the default
/// keyboard with them.
pub fn differences(kept: &UserRegion, now: &UserLanguageSettings) -> UserRegion {
    let languages_differ = !kept.languages.is_empty()
        && (!same_languages(&kept.languages, &now.languages)
            || !same_text(kept.default_keyboard.as_deref(), now.default_keyboard.as_deref()));
    let differs = |kept: &Option<String>, now: &Option<String>| {
        kept.as_ref().filter(|_| !same_text(kept.as_deref(), now.as_deref())).cloned()
    };
    UserRegion {
        sid: kept.sid.clone(),
        languages: if languages_differ { kept.languages.clone() } else { Vec::new() },
        default_keyboard: kept.default_keyboard.clone().filter(|_| languages_differ),
        display_language: differs(&kept.display_language, &now.display_language),
        format: differs(&kept.format, &now.format),
        location: kept.location.filter(|location| now.location != Some(*location)),
    }
}

/// The parts `settings` sets, in the order a job sets them, for a problem
/// the app words. The default keyboard goes with the languages.
fn parts_of(settings: &UserRegion) -> Vec<UserPart> {
    let mut parts = Vec::new();
    if !settings.languages.is_empty() {
        parts.push(UserPart::Languages);
    }
    if settings.display_language.is_some() {
        parts.push(UserPart::DisplayLanguage);
    }
    if settings.format.is_some() {
        parts.push(UserPart::Format);
    }
    if settings.location.is_some() {
        parts.push(UserPart::Location);
    }
    parts
}

/// `problems` in English, one sentence after another, for a history line.
fn joined(problems: &[RegionProblem]) -> String {
    problems.iter().map(ToString::to_string).collect::<Vec<_>>().join(PROBLEM_SEPARATOR)
}

/// The parts of `settings` in words, for a history line or a problem: "the
/// languages and keyboards and the regional format".
fn what_it_sets(settings: &UserRegion) -> String {
    let mut parts = Vec::new();
    if !settings.languages.is_empty() {
        parts.push("the languages and keyboards");
    }
    if settings.display_language.is_some() {
        parts.push("the display language");
    }
    if settings.format.is_some() {
        parts.push("the regional format");
    }
    if settings.location.is_some() {
        parts.push("the country or region");
    }
    join_words(&parts)
}

/// Puts the parts `newer` sets into `into`, over the same parts.
fn merge(into: &mut UserRegion, newer: UserRegion) {
    if !newer.languages.is_empty() {
        into.languages = newer.languages;
        into.default_keyboard = newer.default_keyboard;
    }
    into.display_language = newer.display_language.or(into.display_language.take());
    into.format = newer.format.or(into.format.take());
    into.location = newer.location.or(into.location);
}

/// The settings now in effect for a user, as the profile keeps them. What
/// Windows holds needn't pass [`RegionConfig::validate`], so it is cut to
/// what does: languages and keyboards the checks accept, each once (a
/// language listed twice keeps the keyboards of both), at most
/// [`MAX_LANGUAGES`] languages of at most [`MAX_KEYBOARDS`] keyboards
/// each, a default
/// keyboard only when it is one of them (an override left behind by a
/// removed keyboard isn't), and no format, display language or location
/// the checks refuse (a format such as `es-ES_tradnl`).
fn as_kept(sid: &str, now: UserLanguageSettings) -> UserRegion {
    let mut languages: Vec<Language> = Vec::new();
    for language in now.languages {
        if validate_tag("language", &language.tag).is_err() {
            continue;
        }
        // A language listed twice keeps the keyboards of both.
        let at =
            match languages.iter().position(|kept| kept.tag.eq_ignore_ascii_case(&language.tag)) {
                Some(at) => at,
                None => {
                    languages.push(Language { tag: language.tag, keyboards: Vec::new() });
                    languages.len() - 1
                }
            };
        let keyboards = &mut languages[at].keyboards;
        for tip in language.keyboards {
            let fits = keyboards.len() < MAX_KEYBOARDS && validate_tip("keyboard", &tip).is_ok();
            if fits && !keyboards.iter().any(|kept| kept.eq_ignore_ascii_case(&tip)) {
                keyboards.push(tip);
            }
        }
    }
    languages.truncate(MAX_LANGUAGES);
    let valid_tag =
        |field: &str, value: Option<String>| value.filter(|text| validate_tag(field, text).is_ok());
    let listed = |tip: &String| {
        languages
            .iter()
            .flat_map(|language| &language.keyboards)
            .any(|kept| kept.eq_ignore_ascii_case(tip))
    };
    UserRegion {
        sid: sid.to_owned(),
        default_keyboard: now.default_keyboard.filter(listed),
        languages,
        display_language: valid_tag("display-language", now.display_language),
        format: valid_tag("format", now.format),
        location: now.location.filter(|location| validate_location(*location).is_ok()),
    }
}

/// Whether `config` keeps any time setting.
fn keeps_time(config: &RegionConfig) -> bool {
    config.time_zone.is_some() || config.auto_time_zone.is_some() || config.auto_time.is_some()
}

/// Where the services are in the machine hive: the key of the automatic time
/// zone service is this and its name.
const SERVICES_KEY_PREFIX: &str = r"SYSTEM\CurrentControlSet\Services\";

/// The registry keys whose changes the kept settings react to: the time
/// settings' keys and, for each user in `signed_in` with settings kept, the
/// key their language settings are under, and the one their display
/// language is under if one is kept.
pub fn watches(config: &RegionConfig, signed_in: &BTreeSet<String>) -> Vec<WatchSpec> {
    if !config.enforce {
        return Vec::new();
    }
    let mut watches = Vec::new();
    if keeps_time(config) {
        let machine = |key: String| WatchSpec { hive: Hive::Machine, key, subtree: false };
        watches.push(machine(TIME_ZONE_KEY.into()));
        watches.push(machine(format!("{SERVICES_KEY_PREFIX}{AUTO_TIME_ZONE_SERVICE}")));
        watches.push(machine(TIME_SERVICE_PARAMETERS_KEY.into()));
    }
    for user in config.users.iter().filter(|user| !user.is_empty()) {
        if signed_in.contains(&user.sid.to_ascii_uppercase()) {
            watches.push(WatchSpec {
                hive: Hive::User(user.sid.clone()),
                key: USER_INTERNATIONAL_KEY.into(),
                subtree: true,
            });
            // The display language is kept outside the International key.
            if user.display_language.is_some() {
                watches.push(WatchSpec {
                    hive: Hive::User(user.sid.clone()),
                    key: USER_DESKTOP_KEY.into(),
                    subtree: false,
                });
            }
        }
    }
    watches
}

/// Whether `spec` is one of [`watches`], without building the list: the
/// event loop asks on every registry notification. `signed_in` holds SIDs in
/// capitals, so a SID matches whatever its case.
pub fn watched(config: &RegionConfig, signed_in: &BTreeSet<String>, spec: &WatchSpec) -> bool {
    if !config.enforce {
        return false;
    }
    match &spec.hive {
        Hive::Machine => {
            keeps_time(config)
                && !spec.subtree
                && (spec.key == TIME_ZONE_KEY
                    || spec.key == TIME_SERVICE_PARAMETERS_KEY
                    || spec.key.strip_prefix(SERVICES_KEY_PREFIX) == Some(AUTO_TIME_ZONE_SERVICE))
        }
        Hive::User(sid) => config.users.iter().filter(|user| !user.is_empty()).any(|user| {
            user.sid == *sid
                && signed_in.iter().any(|on| on.eq_ignore_ascii_case(&user.sid))
                && ((spec.key == USER_INTERNATIONAL_KEY && spec.subtree)
                    || (spec.key == USER_DESKTOP_KEY
                        && !spec.subtree
                        && user.display_language.is_some()))
        }),
    }
}

impl RegionKeeper {
    /// A keeper over `system`, starting jobs with `runner`. Nothing is read
    /// or applied yet.
    pub fn new(system: Box<dyn TimeAndLanguage>, runner: Box<dyn RegionRunner>) -> Self {
        Self {
            system,
            runner,
            running: None,
            waiting: VecDeque::new(),
            restores: Restores::default(),
            held_back: false,
            problems: Vec::new(),
            told: Vec::new(),
            user_problems: HashMap::new(),
            clock: Clock::default(),
            signed_in: BTreeSet::new(),
            events: Vec::new(),
        }
    }

    /// The lines for the History page queued since the last call, oldest
    /// first.
    pub fn take_events(&mut self) -> Vec<RegionEvent> {
        std::mem::take(&mut self.events)
    }

    /// The registry keys to watch for `config`; see [`watches`].
    pub fn watches(&self, config: &RegionConfig) -> Vec<WatchSpec> {
        watches(config, &self.signed_in)
    }

    /// Whether `spec` is one of [`Self::watches`] for `config`; see
    /// [`watched`].
    pub fn watched(&self, config: &RegionConfig, spec: &WatchSpec) -> bool {
        watched(config, &self.signed_in, spec)
    }

    /// Whether a job for the user with `sid` runs or waits.
    fn applying(&self, sid: &str) -> bool {
        self.running.iter().chain(&self.waiting).any(|queued| {
            matches!(&queued.job, RegionJob::User { sid: own, .. } if own.eq_ignore_ascii_case(sid))
        })
    }

    /// Whether a sync runs or waits.
    fn syncing(&self) -> bool {
        self.clock.retry_at.is_some()
            || self
                .running
                .iter()
                .chain(&self.waiting)
                .any(|queued| queued.job == RegionJob::SyncClock)
    }

    /// Everything the page shows, with the language settings of the user
    /// with `sid`, if known. Reads the system. A read that fails leaves its
    /// value out and is named in the problem.
    pub fn status(&self, sid: Option<&str>) -> RegionStatus {
        let mut problems = self.problems.clone();
        let mut unread = |part: TimePart, error: OsError| {
            problems.push(RegionProblem::TimeUnread { part, error: error.system_error() });
        };
        let time_zone =
            self.system.time_zone().map_err(|error| unread(TimePart::TimeZone, error)).ok();
        let auto_time_zone = self
            .system
            .auto_time_zone()
            .map_err(|error| unread(TimePart::AutoTimeZone, error))
            .ok();
        let auto_time =
            self.system.auto_time().map_err(|error| unread(TimePart::AutoTime, error)).ok();
        let mut unread_user = None;
        let mut no_session = false;
        let user = sid.and_then(|sid| match self.system.user_settings(sid) {
            Ok(now) => Some(UserRegionStatus {
                languages: now.languages,
                default_keyboard: now.default_keyboard,
                display_language: now.display_language,
                format: now.format,
                location: now.location,
                applying: self.applying(sid),
            }),
            // The client is connected, so not signed in means the app was
            // elevated with an account that has no session here.
            Err(error) if error.kind == OsErrorKind::NotFound => {
                no_session = true;
                None
            }
            Err(error) => {
                unread_user = Some(RegionProblem::UserUnread(error.system_error()));
                None
            }
        });
        problems.extend(unread_user);
        if no_session {
            problems.push(RegionProblem::NoSession);
        }
        if let Some(problem) = sid.and_then(|sid| self.user_problems.get(&sid.to_ascii_uppercase()))
        {
            problems.push(problem.clone());
        }
        RegionStatus {
            time_zone,
            auto_time_zone,
            auto_time,
            user,
            clock: ClockStatus {
                syncing: self.syncing(),
                synced_unix: self.clock.synced_unix,
                problem: self.clock.problem.clone(),
            },
            held_back: self.held_back,
            problems,
        }
    }

    /// Carries out `change` against `config`, the stored settings, for the
    /// user with `sid`. Returns the settings to store, or `None` when
    /// nothing is to be stored. A change to a user's language settings is
    /// started here and done by a job; its end shows in the status.
    pub fn change(
        &mut self,
        change: RegionChange,
        config: &RegionConfig,
        sid: Option<&str>,
    ) -> Result<Option<RegionConfig>, ServiceError> {
        change.validate().map_err(|error| refused(ErrorCode::Invalid, error.to_string()))?;
        let user = if change.is_per_user() {
            let message = "SysPilot couldn't tell which user asked, so it changed nothing.";
            Some(sid.ok_or_else(|| refused(ErrorCode::Invalid, message))?)
        } else {
            None
        };
        let mut next = config.clone();
        match change {
            RegionChange::Enforce(true) => {
                if let Some(sid) = sid
                    && !make_room_for(&mut next, sid)
                {
                    return Err(users_full());
                }
                next.enforce = true;
                self.record_time(&mut next);
                if let Some(sid) = sid {
                    self.record_user(&mut next, sid, true);
                }
                return Ok(Some(next));
            }
            RegionChange::Enforce(false) => {
                // Forgetting the values changes nothing on the system.
                return Ok(Some(RegionConfig {
                    sync_clock: config.sync_clock,
                    ..RegionConfig::default()
                }));
            }
            RegionChange::SyncClock(on) => {
                next.sync_clock = on;
                return Ok(Some(next));
            }
            RegionChange::SyncNow => {
                self.queue(RegionJob::SyncClock, None);
                return Ok(None);
            }
            RegionChange::TimeZone(id) => {
                let turned_off = self.system.auto_time_zone().unwrap_or(false);
                if turned_off {
                    self.system.set_auto_time_zone(false).map_err(|error| {
                        failed("turn off setting the time zone automatically", &error)
                    })?;
                }
                if let Err(error) = self.system.set_time_zone(&id) {
                    let mut problem = failed("set the time zone", &error);
                    // The pick is all or nothing: what this call turned off
                    // goes back on, or Windows would stop following the
                    // location for a zone that was never set.
                    if turned_off && let Err(restore) = self.system.set_auto_time_zone(true) {
                        problem.message.push_str(&format!(
                            " It also couldn't turn setting the time zone automatically back on, so that is still off. {restore}"
                        ));
                    }
                    return Err(problem);
                }
                next.time_zone = Some(id);
                next.auto_time_zone = Some(false);
            }
            RegionChange::AutoTimeZone(on) => {
                let what = if on { "turn on" } else { "turn off" };
                self.system.set_auto_time_zone(on).map_err(|error| {
                    failed(&format!("{what} setting the time zone automatically"), &error)
                })?;
                next.auto_time_zone = Some(on);
                next.time_zone = if on { None } else { self.system.time_zone().ok() };
            }
            RegionChange::AutoTime(on) => {
                let what = if on { "turn on" } else { "turn off" };
                self.system.set_auto_time(on).map_err(|error| {
                    failed(&format!("{what} setting the time automatically"), &error)
                })?;
                next.auto_time = Some(on);
            }
            RegionChange::Languages { languages, default_keyboard } => {
                let settings = UserRegion { languages, default_keyboard, ..UserRegion::default() };
                self.change_user(&mut next, user.unwrap_or_default(), settings)?;
            }
            RegionChange::DisplayLanguage(tag) => {
                let installed = self.system.display_languages();
                if !installed.iter().any(|own| own.eq_ignore_ascii_case(&tag)) {
                    let message = format!("The display language {tag} isn't installed on this PC.");
                    return Err(refused(ErrorCode::NotFound, message));
                }
                let settings = UserRegion { display_language: Some(tag), ..UserRegion::default() };
                self.change_user(&mut next, user.unwrap_or_default(), settings)?;
            }
            RegionChange::Format(tag) => {
                let settings = UserRegion { format: Some(tag), ..UserRegion::default() };
                self.change_user(&mut next, user.unwrap_or_default(), settings)?;
            }
            RegionChange::Location(location) => {
                let settings = UserRegion { location: Some(location), ..UserRegion::default() };
                self.change_user(&mut next, user.unwrap_or_default(), settings)?;
            }
        }
        // "Sync the clock after applying": queued behind the change's own
        // job, so it runs once that is done.
        if config.sync_clock {
            self.queue(RegionJob::SyncClock, None);
        }
        Ok(config.enforce.then_some(next))
    }

    /// Starts setting `settings` for the user with `sid` and, while
    /// keeping, records them in `next`, with whatever else the user has
    /// now if nothing was kept for them yet.
    fn change_user(
        &mut self,
        next: &mut RegionConfig,
        sid: &str,
        settings: UserRegion,
    ) -> Result<(), ServiceError> {
        match self.system.user_settings(sid) {
            Ok(_) => {}
            Err(error) if error.kind == OsErrorKind::NotFound => {
                return Err(refused(ErrorCode::NotFound, no_session_text()));
            }
            Err(error) => return Err(failed("find your language settings", &error)),
        }
        if next.enforce {
            if !make_room_for(next, sid) {
                return Err(users_full());
            }
            self.record_user(next, sid, false);
            merge(next.user_mut(sid), settings.clone());
        }
        self.user_problems.remove(&sid.to_ascii_uppercase());
        self.queue(
            RegionJob::User {
                sid: sid.to_owned(),
                settings: UserRegion { sid: sid.to_owned(), ..settings },
            },
            None,
        );
        Ok(())
    }

    /// Undoes a change to the language settings of the user with `sid`
    /// whose new settings couldn't be stored, so that Windows keeps what
    /// `config` keeps. The job the change queued is dropped if it still
    /// waits; it may already run, so the kept settings are set after it.
    /// A user with nothing kept has nothing to go back to, and keeps the
    /// change.
    pub fn undo_user_change(&mut self, config: &RegionConfig, sid: &str) {
        // Checked first: dropping the job of a user with nothing kept would
        // undo the change only when it happened to wait.
        let Some(kept) = config.user(sid).filter(|user| !user.is_empty()) else { return };
        self.waiting.retain(|queued| {
            !matches!(&queued.job, RegionJob::User { sid: own, .. } if own.eq_ignore_ascii_case(sid))
        });
        self.queue(RegionJob::User { sid: sid.to_owned(), settings: kept.clone() }, None);
    }

    /// Records the time settings in effect in `config`. A value that can't
    /// be read is left as it was.
    fn record_time(&self, config: &mut RegionConfig) {
        if let Ok(auto_time) = self.system.auto_time() {
            config.auto_time = Some(auto_time);
        }
        if let Ok(auto_time_zone) = self.system.auto_time_zone() {
            config.auto_time_zone = Some(auto_time_zone);
            // A zone Windows sets itself isn't the user's to keep.
            config.time_zone = if auto_time_zone { None } else { self.system.time_zone().ok() };
        }
    }

    /// Records the language settings in effect for the user with `sid` in
    /// `config`: all of them when `replace`, otherwise only when nothing is
    /// kept for the user yet.
    fn record_user(&mut self, config: &mut RegionConfig, sid: &str, replace: bool) {
        let kept = config.user(sid).is_some_and(|user| !user.is_empty());
        if (kept && !replace) || !make_room_for(config, sid) {
            return;
        }
        if let Ok(now) = self.system.user_settings(sid) {
            *config.user_mut(sid) = as_kept(sid, now);
            self.signed_in.insert(sid.to_ascii_uppercase());
        }
    }

    /// Reacts to `trigger` with the stored settings. Returns whether
    /// anything the status shows changed. What it did on its own is queued
    /// for [`RegionKeeper::take_events`].
    pub fn trigger(
        &mut self,
        trigger: &RegionTrigger,
        config: &RegionConfig,
        now: Instant,
    ) -> bool {
        // The jobs waiting count too: a user's job queued behind another
        // shows as applying.
        let before = (
            self.held_back,
            self.problems.clone(),
            self.syncing(),
            self.running.clone(),
            self.waiting.clone(),
        );
        if trigger.is_fresh_start() {
            self.held_back = false;
            self.restores.clear();
        }
        let cause = trigger.cause();
        let mut restored = false;
        let mut time_restored = false;
        if config.enforce && !self.held_back {
            if !matches!(trigger, RegionTrigger::Logon(_) | RegionTrigger::Changed(Some(_))) {
                time_restored = self.restore_time(config, cause);
                restored |= time_restored;
            }
            for sid in self.users_for(trigger, config) {
                restored |= self.restore_user(config, &sid, cause);
            }
            if restored && matches!(trigger, RegionTrigger::Changed(_)) {
                self.count_restore(now);
            }
        }
        if config.sync_clock && trigger.is_fresh_start() {
            self.clock.retries = 0;
            self.clock.retry_at = None;
            self.queue(RegionJob::SyncClock, cause);
        } else if config.sync_clock && time_restored {
            // A time zone put back is applying too.
            self.queue(RegionJob::SyncClock, cause);
        }
        // Compared in place: only the snapshot above is copied.
        let (held_back, problem, syncing, running, waiting) = before;
        held_back != self.held_back
            || problem != self.problems
            || syncing != self.syncing()
            || running != self.running
            || waiting != self.waiting
    }

    /// The kept users `trigger` concerns: every one on a fresh start, the
    /// one who signed in or whose key changed otherwise. A user whose job
    /// runs or waits is left to it: their keys change while it runs, and
    /// [`RegionKeeper::finished`] looks at them again when it ends.
    fn users_for(&self, trigger: &RegionTrigger, config: &RegionConfig) -> Vec<String> {
        let kept = config.users.iter().filter(|user| !user.is_empty()).map(|user| user.sid.clone());
        let users: Vec<String> = match trigger {
            RegionTrigger::Logon(sid) | RegionTrigger::Changed(Some(sid)) => {
                kept.filter(|kept| kept.eq_ignore_ascii_case(sid)).collect()
            }
            RegionTrigger::Changed(None) => Vec::new(),
            _ => kept.collect(),
        };
        users.into_iter().filter(|sid| !self.applying(sid)).collect()
    }

    /// Counts a restore that something else made necessary, and holds back
    /// after too many in a minute.
    fn count_restore(&mut self, now: Instant) {
        if self.restores.count(now) {
            self.held_back = true;
            self.events
                .push(RegionEvent { kind: HistoryKind::Contested, detail: HELD_BACK_TEXT.into() });
        }
    }

    /// Makes the time settings match what `config` keeps. Returns whether
    /// it changed anything; what failed is left in `problem`.
    fn restore_time(&mut self, config: &RegionConfig, cause: Option<&str>) -> bool {
        let mut put_back = Vec::new();
        let mut failures = Vec::new();
        if let Some(on) = config.auto_time_zone {
            match self.system.auto_time_zone() {
                Ok(now) if now == on => {}
                _ => match self.system.set_auto_time_zone(on) {
                    Ok(()) => put_back.push(TimePart::AutoTimeZone.english()),
                    Err(error) => failures.push(RegionProblem::TimeNotPutBack {
                        part: TimePart::AutoTimeZone,
                        error: error.system_error(),
                    }),
                },
            }
        }
        if let Some(id) = &config.time_zone {
            match self.system.time_zone() {
                Ok(now) if now == *id => {}
                _ => match self.system.set_time_zone(id) {
                    Ok(()) => put_back.push(TimePart::TimeZone.english()),
                    Err(error) => failures.push(RegionProblem::TimeNotPutBack {
                        part: TimePart::TimeZone,
                        error: error.system_error(),
                    }),
                },
            }
        }
        if let Some(on) = config.auto_time {
            match self.system.auto_time() {
                Ok(now) if now == on => {}
                _ => match self.system.set_auto_time(on) {
                    Ok(()) => put_back.push(TimePart::AutoTime.english()),
                    Err(error) => failures.push(RegionProblem::TimeNotPutBack {
                        part: TimePart::AutoTime,
                        error: error.system_error(),
                    }),
                },
            }
        }
        if !put_back.is_empty() {
            let mut detail = format!("Put back {}", join_words(&put_back));
            if let Some(cause) = cause {
                detail = format!("{detail} {cause}");
            }
            self.events.push(RegionEvent { kind: HistoryKind::Restored, detail });
        }
        self.set_problems(failures);
        !put_back.is_empty()
    }

    /// Starts a job that sets what the user with `sid` no longer has of
    /// what `config` keeps. Returns whether one was started.
    fn restore_user(
        &mut self,
        config: &RegionConfig,
        sid: &str,
        cause: Option<&'static str>,
    ) -> bool {
        let Some(kept) = config.user(sid) else { return false };
        let now = match self.system.user_settings(sid) {
            Ok(now) => now,
            Err(error) => {
                if error.kind == OsErrorKind::NotFound {
                    self.signed_in.remove(&sid.to_ascii_uppercase());
                }
                return false;
            }
        };
        self.signed_in.insert(sid.to_ascii_uppercase());
        let missing = differences(kept, &now);
        if missing.is_empty() {
            return false;
        }
        self.queue(RegionJob::User { sid: sid.to_owned(), settings: missing }, cause);
        true
    }

    /// Makes `problems` the ones the status shows, told once as a line.
    fn set_problems(&mut self, problems: Vec<RegionProblem>) {
        if !problems.is_empty() && self.told != problems {
            let detail = joined(&problems);
            self.events.push(RegionEvent { kind: HistoryKind::Failed, detail });
        }
        self.told.clone_from(&problems);
        self.problems = problems;
    }

    /// Queues `job` and starts it if nothing runs. A sync already waiting
    /// is that sync; a job for a user who has one waiting joins it, its
    /// parts replacing the same parts of the one waiting. A job joined with
    /// one the user asked for writes no line.
    fn queue(&mut self, job: RegionJob, cause: Option<&'static str>) {
        let same = self.waiting.iter_mut().find(|queued| match (&queued.job, &job) {
            (RegionJob::SyncClock, RegionJob::SyncClock) => true,
            (RegionJob::User { sid: a, .. }, RegionJob::User { sid: b, .. }) => {
                a.eq_ignore_ascii_case(b)
            }
            _ => false,
        });
        match same {
            Some(waiting) => {
                if let (RegionJob::User { settings: into, .. }, RegionJob::User { settings, .. }) =
                    (&mut waiting.job, job)
                {
                    merge(into, settings);
                }
                waiting.cause = waiting.cause.and(cause);
            }
            None => self.waiting.push_back(Queued { job, cause }),
        }
        self.start_next();
    }

    fn start_next(&mut self) {
        if self.running.is_some() {
            return;
        }
        if let Some(next) = self.waiting.pop_front() {
            self.runner.start(next.job.clone());
            self.running = Some(next);
        }
    }

    /// Takes in how a job ended, `now` and at `unix_secs`, with `config`
    /// the stored settings. Returns whether the status changed.
    ///
    /// A user's job that worked is followed by one look at that user, as a
    /// change of their keys gives ([`RegionTrigger::Changed`]): what
    /// another program changed while the job ran or waited isn't in it, and
    /// its keys were left to it. The look starts a job only for a setting
    /// that differs, none while the user has another job waiting, and
    /// counts a restore toward holding the settings back as any change
    /// does, so a writer that keeps changing them ends in a hold. The job's
    /// own writes are in place when it ends and start nothing. A job that
    /// failed gets no look: it would only fail again, and the hold's text
    /// would blame another program.
    pub fn finished(
        &mut self,
        outcome: RegionOutcome,
        config: &RegionConfig,
        now: Instant,
        unix_secs: u64,
    ) -> bool {
        let Some(running) = self.running.take() else { return false };
        if running.job != outcome.job {
            // Not the job this keeper started: it stays the one running.
            self.running = Some(running);
            return false;
        }
        let mut look_at = None;
        match (&outcome.job, outcome.result) {
            (RegionJob::User { sid, settings }, Ok(())) => {
                self.user_problems.remove(&sid.to_ascii_uppercase());
                if let Some(cause) = running.cause {
                    let detail = format!("Put back {} {cause}", what_it_sets(settings));
                    self.events.push(RegionEvent { kind: HistoryKind::Restored, detail });
                }
                look_at = Some(RegionTrigger::Changed(Some(sid.clone())));
            }
            (RegionJob::User { sid, settings }, Err(failure)) => {
                let problem = RegionProblem::UserNotSet { parts: parts_of(settings), failure };
                let key = sid.to_ascii_uppercase();
                if running.cause.is_some() && self.user_problems.get(&key) != Some(&problem) {
                    let detail = problem.to_string();
                    self.events.push(RegionEvent { kind: HistoryKind::Failed, detail });
                }
                self.user_problems.insert(key, problem);
            }
            (RegionJob::SyncClock, Ok(())) => {
                self.clock = Clock { synced_unix: Some(unix_secs), ..Clock::default() };
                if let Some(cause) = running.cause {
                    let detail = format!("Synced the clock with the internet {cause}");
                    self.events.push(RegionEvent { kind: HistoryKind::Applied, detail });
                }
            }
            (RegionJob::SyncClock, Err(problem)) => {
                let text = format!("The clock couldn't be synced. {problem}");
                let too_far = problem == JobFailure::ClockTooFar;
                // A retry carries its cause; a sync the user asked for has
                // none, even with a retry pending, and leaves that retry be.
                match running.cause {
                    // Started on its own: the network may not be up yet.
                    Some(cause) if self.clock.retries < SYNC_RETRIES && !too_far => {
                        self.clock.retry_at = Some(now + SYNC_RETRY * 2u32.pow(self.clock.retries));
                        self.clock.retries += 1;
                        self.clock.retry_cause = Some(cause);
                    }
                    Some(_) => {
                        // Given up: the next sync started on its own gets
                        // its tries again.
                        self.clock.retries = 0;
                        self.clock.retry_at = None;
                        self.clock.retry_cause = None;
                        self.events
                            .push(RegionEvent { kind: HistoryKind::Failed, detail: text.clone() });
                    }
                    None => {}
                }
                self.clock.problem = Some(problem);
            }
        }
        self.start_next();
        if let Some(look) = look_at {
            self.trigger(&look, config, now);
        }
        true
    }

    /// How long until a sync is tried again, if one is due.
    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        self.clock.retry_at.map(|at| at.saturating_duration_since(now))
    }

    /// Does what has become due: a sync tried again. Returns whether the
    /// status changed.
    pub fn run_due(&mut self, now: Instant) -> bool {
        if self.clock.retry_at.is_none_or(|at| at > now) {
            return false;
        }
        self.clock.retry_at = None;
        let cause = self.clock.retry_cause;
        self.queue(RegionJob::SyncClock, cause);
        true
    }
}

#[cfg(test)]
pub use fake::FakeRegionRunner;

#[cfg(test)]
mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};

    use syspilot_engine::fake::FakeTimeAndLanguage;

    use crate::events::{Event, EventQueue};

    #[derive(Default)]
    struct State {
        started: Vec<RegionJob>,
        /// Where to say at once that a job worked, if anywhere.
        queue: Option<Arc<EventQueue>>,
        /// Where a job's settings are written when it starts, if anywhere.
        system: Option<FakeTimeAndLanguage>,
    }

    /// A runner that records the jobs it is given. Made with
    /// [`FakeRegionRunner::answering`], it says at once that each worked;
    /// otherwise the test ends them. Made with
    /// [`FakeRegionRunner::writing_to`], each job also leaves its settings
    /// in a fake machine, as the process that runs it does.
    #[derive(Clone, Default)]
    pub struct FakeRegionRunner(Arc<Mutex<State>>);

    impl FakeRegionRunner {
        /// A runner whose jobs all work, told through `queue`.
        pub fn answering(queue: Arc<EventQueue>) -> Self {
            Self(Arc::new(Mutex::new(State {
                started: Vec::new(),
                queue: Some(queue),
                system: None,
            })))
        }

        /// A runner whose user jobs set what they name in `system` the
        /// moment they start, and which leaves the end to the test. A user
        /// who isn't signed in in `system` gets nothing written.
        pub fn writing_to(system: FakeTimeAndLanguage) -> Self {
            Self(Arc::new(Mutex::new(State {
                started: Vec::new(),
                queue: None,
                system: Some(system),
            })))
        }

        /// Every job started so far, oldest first.
        pub fn started(&self) -> Vec<RegionJob> {
            self.0.lock().unwrap().started.clone()
        }
    }

    /// Sets the parts `settings` names for the user in `system`, as the
    /// job's script does: the languages bring the default keyboard with
    /// them, and a part the job doesn't name stays.
    fn write_settings(system: &FakeTimeAndLanguage, sid: &str, settings: &UserRegion) {
        let Some(mut user) = system.user(sid) else { return };
        if !settings.languages.is_empty() {
            user.languages.clone_from(&settings.languages);
            user.default_keyboard.clone_from(&settings.default_keyboard);
        }
        if settings.display_language.is_some() {
            user.display_language.clone_from(&settings.display_language);
        }
        if settings.format.is_some() {
            user.format.clone_from(&settings.format);
        }
        if settings.location.is_some() {
            user.location = settings.location;
        }
        system.set_user_externally(sid, user);
    }

    impl RegionRunner for FakeRegionRunner {
        fn start(&mut self, job: RegionJob) {
            let mut state = self.0.lock().unwrap();
            state.started.push(job.clone());
            if let (Some(system), RegionJob::User { sid, settings }) = (&state.system, &job) {
                write_settings(system, sid, settings);
            }
            if let Some(queue) = &state.queue {
                queue.push(Event::RegionFinished(RegionOutcome { job, result: Ok(()) }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keeper::CONTEST_THRESHOLD;
    use syspilot_engine::fake::{FakeTimeAndLanguage, RegionPart};

    const SID: &str = "S-1-5-21-1-2-3-1001";
    const OTHER_SID: &str = "S-1-5-21-1-2-3-1002";
    const US_INTERNATIONAL: &str = "0416:00020409";
    const ABNT: &str = "0416:00000416";
    const BRASILIA: &str = "E. South America Standard Time";

    fn portuguese(keyboards: &[&str]) -> Language {
        Language { tag: "pt-BR".into(), keyboards: keyboards.iter().map(|k| (*k).into()).collect() }
    }

    fn signed_in_settings() -> UserLanguageSettings {
        UserLanguageSettings {
            languages: vec![portuguese(&[US_INTERNATIONAL])],
            default_keyboard: None,
            display_language: None,
            format: Some("pt-BR".into()),
            location: Some(32),
        }
    }

    fn keeper() -> (FakeTimeAndLanguage, FakeRegionRunner, RegionKeeper) {
        let system = FakeTimeAndLanguage::default();
        system.set_user_externally(SID, signed_in_settings());
        let runner = FakeRegionRunner::writing_to(system.clone());
        let keeper = RegionKeeper::new(Box::new(system.clone()), Box::new(runner.clone()));
        (system, runner, keeper)
    }

    fn kept(keeper: &mut RegionKeeper) -> RegionConfig {
        keeper
            .change(RegionChange::Enforce(true), &RegionConfig::default(), Some(SID))
            .unwrap()
            .unwrap()
    }

    fn user_job(settings: UserRegion) -> RegionJob {
        RegionJob::User { sid: SID.into(), settings: UserRegion { sid: SID.into(), ..settings } }
    }

    /// Ends `job` at `now` with `config` stored, as the host does.
    fn end_at(
        keeper: &mut RegionKeeper,
        config: &RegionConfig,
        job: RegionJob,
        result: Result<(), JobFailure>,
        now: Instant,
    ) -> bool {
        keeper.finished(RegionOutcome { job, result }, config, now, 1_800_000_000)
    }

    /// Ends `job` while nothing is kept, so that no look at the user follows.
    fn end(keeper: &mut RegionKeeper, job: RegionJob, result: Result<(), JobFailure>) -> bool {
        end_at(keeper, &RegionConfig::default(), job, result, Instant::now())
    }

    /// Changes the user's language settings as a program other than the
    /// keeper's job would.
    fn change_externally(
        system: &FakeTimeAndLanguage,
        change: impl FnOnce(&mut UserLanguageSettings),
    ) {
        let mut settings = system.user(SID).expect("(test setup): expected the user signed in");
        change(&mut settings);
        system.set_user_externally(SID, settings);
    }

    fn told(keeper: &mut RegionKeeper) -> Vec<(HistoryKind, String)> {
        keeper.take_events().into_iter().map(|event| (event.kind, event.detail)).collect()
    }

    #[test]
    fn keeping_records_the_time_settings_and_the_asking_users_languages() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally(BRASILIA, false, true);
        let config = kept(&mut keeper);
        assert_eq!(
            (config.time_zone.as_deref(), config.auto_time_zone, config.auto_time),
            (Some(BRASILIA), Some(false), Some(true)),
            "(kept time settings): expected the zone, automatic zone and automatic time"
        );
        let user = config.user(SID).expect("(kept users): expected the asking user");
        assert_eq!(
            user.languages,
            [portuguese(&[US_INTERNATIONAL])],
            "(kept languages): expected the ones the user has"
        );
        assert_eq!(
            (user.format.as_deref(), user.location),
            (Some("pt-BR"), Some(32)),
            "(kept format and location): expected the ones the user has"
        );
        assert_eq!(config.validate(), Ok(()), "(kept settings): expected them to pass the checks");
    }

    #[test]
    fn a_zone_windows_sets_itself_is_not_kept() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally(BRASILIA, true, true);
        let config = kept(&mut keeper);
        assert_eq!(
            (config.time_zone, config.auto_time_zone),
            (None, Some(true)),
            "(kept time zone): expected none while Windows sets it itself"
        );
    }

    #[test]
    fn turning_keeping_off_forgets_everything_but_the_clock_sync_and_changes_nothing() {
        let (system, runner, mut keeper) = keeper();
        let mut config = kept(&mut keeper);
        config.sync_clock = true;
        let writes = system.writes();
        let off = keeper.change(RegionChange::Enforce(false), &config, Some(SID)).unwrap().unwrap();
        assert_eq!(
            off,
            RegionConfig { sync_clock: true, ..RegionConfig::default() },
            "(config after turning keeping off): expected only the clock sync left"
        );
        assert_eq!(system.writes(), writes, "(time settings): expected nothing written");
        assert!(
            runner.started().is_empty(),
            "(jobs): expected none | received: {:?}",
            runner.started()
        );
    }

    #[test]
    fn a_time_zone_picked_turns_the_automatic_one_off_and_is_kept() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally("UTC", true, true);
        let config = RegionConfig { enforce: true, ..RegionConfig::default() };
        let next = keeper.change(RegionChange::TimeZone(BRASILIA.into()), &config, Some(SID));
        let next = next.unwrap().unwrap();
        assert_eq!(system.current_time_zone(), BRASILIA, "(time zone): expected the one picked");
        assert_eq!(
            system.auto_time_zone(),
            Ok(false),
            "(automatic time zone): expected it turned off by the pick"
        );
        assert_eq!(
            (next.time_zone.as_deref(), next.auto_time_zone),
            (Some(BRASILIA), Some(false)),
            "(kept time zone): expected the one picked, with the automatic one off"
        );
    }

    #[test]
    fn a_time_zone_that_fails_to_set_turns_the_automatic_one_back_on() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally("UTC", true, true);
        system.fail(RegionPart::TimeZone);
        let config = RegionConfig { enforce: true, ..RegionConfig::default() };

        let error =
            keeper.change(RegionChange::TimeZone(BRASILIA.into()), &config, Some(SID)).unwrap_err();

        assert!(
            error.message.starts_with("Windows didn't set the time zone."),
            "(error of a time zone that failed to set): expected it to say what didn't happen | received: {}",
            error.message
        );
        assert!(
            !error.message.contains("back on"),
            "(error of a time zone that failed to set): expected nothing about the restore, which worked | received: {}",
            error.message
        );
        assert_eq!(
            system.auto_time_zone(),
            Ok(true),
            "(automatic time zone after a pick that failed): expected it back on"
        );
    }

    #[test]
    fn a_time_zone_that_fails_to_set_while_the_automatic_one_cannot_come_back_says_both() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally("UTC", true, true);
        system.fail(RegionPart::TimeZone);
        // The turn off works; the turn back on does not.
        system.fail_auto_time_zone_writes_after(1);

        let error = keeper
            .change(RegionChange::TimeZone(BRASILIA.into()), &RegionConfig::default(), None)
            .unwrap_err();

        assert!(
            error.message.contains("Windows didn't set the time zone.")
                && error
                    .message
                    .contains("couldn't turn setting the time zone automatically back on"),
            "(error when the pick and the restore both failed): expected both to be named | received: {}",
            error.message
        );
        assert_eq!(
            system.auto_time_zone(),
            Ok(false),
            "(automatic time zone when it couldn't be turned back on): expected it still off"
        );
    }

    #[test]
    fn a_time_zone_windows_does_not_list_leaves_the_automatic_one_on() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally("UTC", true, true);

        let error = keeper
            .change(
                RegionChange::TimeZone("Mars Standard Time".into()),
                &RegionConfig::default(),
                None,
            )
            .unwrap_err();

        assert_eq!(error.code, ErrorCode::NotFound, "(unlisted zone): expected NotFound");
        assert_eq!(
            system.auto_time_zone(),
            Ok(true),
            "(automatic time zone after an unlisted zone was refused): expected it still on"
        );
    }

    #[test]
    fn a_change_that_is_not_kept_stores_nothing() {
        let (system, _, mut keeper) = keeper();
        let next = keeper.change(RegionChange::AutoTime(false), &RegionConfig::default(), None);
        assert_eq!(next, Ok(None), "(config): expected nothing stored while keeping is off");
        assert_eq!(system.auto_time(), Ok(false), "(automatic time): expected the change made");
    }

    #[test]
    fn a_time_zone_windows_does_not_list_is_refused_by_name() {
        let (_, _, mut keeper) = keeper();
        let error = keeper
            .change(
                RegionChange::TimeZone("Mars Standard Time".into()),
                &RegionConfig::default(),
                None,
            )
            .unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::NotFound,
            "(unlisted zone): expected NotFound | received: {}",
            error.message
        );
        assert!(
            error.message.contains("Mars Standard Time"),
            "(unlisted zone): expected the message to name it | received: {}",
            error.message
        );
    }

    #[test]
    fn a_language_change_is_a_job_for_the_user_who_asked_and_is_kept_for_them() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig { enforce: true, ..RegionConfig::default() };
        let languages = vec![portuguese(&[US_INTERNATIONAL, ABNT])];
        let change = RegionChange::Languages {
            languages: languages.clone(),
            default_keyboard: Some(US_INTERNATIONAL.into()),
        };
        let next = keeper.change(change, &config, Some(SID)).unwrap().unwrap();
        let expected = UserRegion {
            languages: languages.clone(),
            default_keyboard: Some(US_INTERNATIONAL.into()),
            ..UserRegion::default()
        };
        assert_eq!(
            runner.started(),
            [user_job(expected)],
            "(jobs): expected one for the asking user, with the languages and default keyboard"
        );
        let user = next.user(SID).unwrap();
        assert_eq!(user.languages, languages, "(kept languages): expected the ones asked for");
        assert_eq!(
            (user.format.as_deref(), user.location),
            (Some("pt-BR"), Some(32)),
            "(kept user): expected what else they had recorded with the change"
        );
        assert!(keeper.status(Some(SID)).user.unwrap().applying, "(status): expected applying");
    }

    /// Each change sets one part of what is kept for the user; the parts it
    /// doesn't name stay as they were.
    #[test]
    fn a_change_to_one_part_leaves_the_other_kept_parts_alone() {
        let (_, _, mut keeper) = keeper();
        let mut config = RegionConfig { enforce: true, ..RegionConfig::default() };
        for change in [
            RegionChange::DisplayLanguage("pt-BR".into()),
            RegionChange::Format("en-US".into()),
            RegionChange::Location(244),
        ] {
            config = keeper.change(change, &config, Some(SID)).unwrap().unwrap();
        }
        let user = config.user(SID).expect("(kept users): expected the asking user");
        assert_eq!(
            (
                user.languages.as_slice(),
                user.display_language.as_deref(),
                user.format.as_deref(),
                user.location
            ),
            ([portuguese(&[US_INTERNATIONAL])].as_slice(), Some("pt-BR"), Some("en-US"), Some(244)),
            "(kept user after three one-part changes): expected the recorded languages and each new part"
        );
    }

    #[test]
    fn a_language_change_from_someone_unknown_is_refused() {
        let (_, runner, mut keeper) = keeper();
        let error = keeper
            .change(RegionChange::Format("pt-BR".into()), &RegionConfig::default(), None)
            .unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::Invalid,
            "(unknown asker): expected Invalid | received: {}",
            error.message
        );
        assert!(runner.started().is_empty(), "(unknown asker): expected no job");
    }

    #[test]
    fn a_display_language_that_is_not_installed_is_refused() {
        let (_, runner, mut keeper) = keeper();
        let change = RegionChange::DisplayLanguage("fr-FR".into());
        let error = keeper.change(change, &RegionConfig::default(), Some(SID)).unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::NotFound,
            "(display language not installed): expected NotFound | received: {}",
            error.message
        );
        assert!(runner.started().is_empty(), "(display language not installed): expected no job");
    }

    #[test]
    fn jobs_run_one_at_a_time_and_a_users_waiting_jobs_join() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig::default();
        for change in [
            RegionChange::Format("en-US".into()),
            RegionChange::Location(244),
            RegionChange::DisplayLanguage("pt-BR".into()),
            RegionChange::Location(32),
        ] {
            keeper.change(change, &config, Some(SID)).unwrap();
        }
        let first = user_job(UserRegion { format: Some("en-US".into()), ..UserRegion::default() });
        assert_eq!(runner.started(), std::slice::from_ref(&first), "(jobs): expected one running");
        assert!(
            end(&mut keeper, first.clone(), Ok(())),
            "(status): expected it to have changed when the first job ended"
        );
        let joined = user_job(UserRegion {
            display_language: Some("pt-BR".into()),
            location: Some(32),
            ..UserRegion::default()
        });
        assert_eq!(
            runner.started(),
            [first, joined],
            "(jobs): expected the waiting ones as one, the newest location winning"
        );
    }

    #[test]
    fn a_failed_job_is_named_in_the_status_and_a_page_change_writes_no_line() {
        let (system, _, mut keeper) = keeper();
        system.set_user_externally(OTHER_SID, signed_in_settings());
        keeper
            .change(RegionChange::Format("en-US".into()), &RegionConfig::default(), Some(SID))
            .unwrap();
        let job = user_job(UserRegion { format: Some("en-US".into()), ..UserRegion::default() });
        end(&mut keeper, job, Err(JobFailure::ExitCode { program: "PowerShell".into(), code: 14 }));
        let problems = keeper.status(Some(SID)).problems;
        assert_eq!(
            problems,
            [RegionProblem::UserNotSet {
                parts: vec![UserPart::Format],
                failure: JobFailure::ExitCode { program: "PowerShell".into(), code: 14 },
            }],
            "(status problem): expected the failed step, then the reason"
        );
        assert_eq!(
            problems[0].to_string(),
            "Windows didn't set the regional format. PowerShell ended with code 14.",
            "(history wording): expected the failed step, then the reason"
        );
        assert!(
            keeper.status(Some(OTHER_SID)).problems.is_empty(),
            "(other user): expected no problem"
        );
        assert_eq!(told(&mut keeper), [], "(history): expected nothing for a change on the page");
    }

    #[test]
    fn a_change_is_the_machines_or_that_of_the_user_whose_hive_it_is_in() {
        assert_eq!(
            RegionTrigger::changed_in(&Hive::Machine),
            RegionTrigger::Changed(None),
            "(change under the machine hive): expected the machine's"
        );
        assert_eq!(
            RegionTrigger::changed_in(&Hive::User(SID.into())),
            RegionTrigger::Changed(Some(SID.into())),
            "(change under the hive of {SID}): expected theirs"
        );
    }

    #[test]
    fn a_trigger_with_nothing_to_put_back_changes_nothing_the_status_shows() {
        let (_, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        for trigger in [RegionTrigger::Boot, RegionTrigger::Changed(Some(SID.into()))] {
            assert!(
                !keeper.trigger(&trigger, &config, Instant::now()),
                "(status after {trigger:?} with every kept setting in place): expected no change"
            );
        }
        assert!(
            runner.started().is_empty(),
            "(jobs): expected none | received: {:?}",
            runner.started()
        );
    }

    #[test]
    fn a_user_whose_keyboards_were_changed_gets_them_back_and_it_is_told_once_done() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        let mut changed = signed_in_settings();
        changed.languages = vec![portuguese(&[US_INTERNATIONAL, ABNT])];
        system.set_user_externally(SID, changed);
        let trigger = RegionTrigger::Changed(Some(SID.into()));
        assert!(
            keeper.trigger(&trigger, &config, Instant::now()),
            "(status): expected it to have changed when the job started"
        );
        let job = user_job(UserRegion {
            languages: vec![portuguese(&[US_INTERNATIONAL])],
            ..UserRegion::default()
        });
        assert_eq!(
            runner.started(),
            std::slice::from_ref(&job),
            "(jobs): expected one that puts back the kept languages"
        );
        assert_eq!(told(&mut keeper), [], "(history): expected nothing before the job ends");
        end(&mut keeper, job, Ok(()));
        assert_eq!(
            told(&mut keeper),
            [(
                HistoryKind::Restored,
                "Put back the languages and keyboards after something else changed them".into()
            )],
            "(history): expected one restored line once the job ended"
        );
    }

    #[test]
    fn a_users_key_changing_while_their_job_runs_starts_nothing_more() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        system.set_user_externally(
            SID,
            UserLanguageSettings { location: Some(244), ..signed_in_settings() },
        );
        let trigger = RegionTrigger::Changed(Some(SID.into()));
        keeper.trigger(&trigger, &config, Instant::now());
        for _ in 0..5 {
            keeper.trigger(&trigger, &config, Instant::now());
        }
        assert_eq!(runner.started().len(), 1, "(jobs): expected the one already running");
        assert!(
            !keeper.status(Some(SID)).held_back,
            "(held back): expected no contest with itself"
        );
    }

    /// #297: a user whose job runs is left to it, and the job sets what
    /// differed when it was queued. What another program changed after that
    /// read isn't in it, so the end of the job looks at the user once more.
    #[test]
    fn a_setting_changed_while_a_users_job_runs_is_put_back_when_it_ends() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        let trigger = RegionTrigger::Changed(Some(SID.into()));
        let now = Instant::now();
        change_externally(&system, |user| user.format = Some("en-US".into()));
        keeper.trigger(&trigger, &config, now);
        let format_job =
            user_job(UserRegion { format: Some("pt-BR".into()), ..UserRegion::default() });
        assert_eq!(
            runner.started(),
            std::slice::from_ref(&format_job),
            "(jobs after the format changed): expected one that sets the kept format"
        );

        // While it runs another program changes the country or region: not in
        // the job, and the change of the key finds the user busy.
        change_externally(&system, |user| user.location = Some(244));
        keeper.trigger(&trigger, &config, now);
        assert_eq!(
            runner.started().len(),
            1,
            "(jobs while the first runs): expected no second | received: {:?}",
            runner.started()
        );

        end_at(&mut keeper, &config, format_job.clone(), Ok(()), now);
        let location_job = user_job(UserRegion { location: Some(32), ..UserRegion::default() });
        assert_eq!(
            runner.started(),
            [format_job, location_job.clone()],
            "(jobs after the first ended): expected one more, that sets the kept location"
        );
        end_at(&mut keeper, &config, location_job, Ok(()), now);
        assert_eq!(
            (runner.started().len(), system.user(SID)),
            (2, Some(signed_in_settings())),
            "(after both jobs ended): expected no third job and every kept setting in place"
        );
        assert_eq!(
            told(&mut keeper),
            [
                (
                    HistoryKind::Restored,
                    "Put back the regional format after something else changed them".into()
                ),
                (
                    HistoryKind::Restored,
                    "Put back the country or region after something else changed them".into()
                ),
            ],
            "(history): expected a restored line for each job, with the same cause"
        );
    }

    /// The same for a job that waits: its read is older still.
    #[test]
    fn a_setting_changed_while_a_users_job_waits_behind_a_sync_is_put_back_after_it() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        let now = Instant::now();
        keeper.change(RegionChange::SyncNow, &config, None).unwrap();
        change_externally(&system, |user| user.format = Some("en-US".into()));
        keeper.trigger(&RegionTrigger::Logon(SID.into()), &config, now);
        assert_eq!(
            runner.started(),
            [RegionJob::SyncClock],
            "(jobs): expected only the sync, with the user's job waiting behind it"
        );

        change_externally(&system, |user| user.location = Some(244));
        keeper.trigger(&RegionTrigger::Changed(Some(SID.into())), &config, now);
        end_at(&mut keeper, &config, RegionJob::SyncClock, Ok(()), now);
        let format_job =
            user_job(UserRegion { format: Some("pt-BR".into()), ..UserRegion::default() });
        assert_eq!(
            runner.started(),
            [RegionJob::SyncClock, format_job.clone()],
            "(jobs after the sync ended): expected the user's job, which read the format only"
        );
        end_at(&mut keeper, &config, format_job.clone(), Ok(()), now);
        let location_job = user_job(UserRegion { location: Some(32), ..UserRegion::default() });
        assert_eq!(
            runner.started(),
            [RegionJob::SyncClock, format_job, location_job],
            "(jobs after the user's job ended): expected one more, that sets the kept location"
        );
    }

    /// The job's own writes are what is wanted: the look at its end finds
    /// them in place, starts nothing and counts nothing.
    #[test]
    fn a_users_own_job_that_worked_is_not_followed_by_another_or_counted() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        let trigger = RegionTrigger::Changed(Some(SID.into()));
        let now = Instant::now();
        for round in 0..CONTEST_THRESHOLD - 1 {
            change_externally(&system, |user| user.format = Some("en-US".into()));
            keeper.trigger(&trigger, &config, now);
            // The job's own write changes the user's keys while it runs.
            keeper.trigger(&trigger, &config, now);
            let job = runner.started().last().cloned().expect("(jobs): expected one started");
            end_at(&mut keeper, &config, job, Ok(()), now);
            assert_eq!(
                runner.started().len(),
                round + 1,
                "(jobs after round {round}'s job ended): expected no job from the look | received: {:?}",
                runner.started()
            );
            assert!(
                !keeper.status(Some(SID)).held_back,
                "(held back after round {round}): expected no contest with its own writes"
            );
        }
        // Only what other programs changed was counted, so this one is the
        // restore that reaches the limit.
        change_externally(&system, |user| user.format = Some("en-US".into()));
        keeper.trigger(&trigger, &config, now);
        assert!(
            keeper.status(Some(SID)).held_back,
            "(held back): expected the {CONTEST_THRESHOLD}th change by another program to hold"
        );
    }

    /// A writer that changes a setting during every job gets a job per look
    /// until the restores reach the limit that holds any other writer back.
    #[test]
    fn a_writer_that_changes_a_setting_during_every_job_ends_in_the_hold() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        let now = Instant::now();
        change_externally(&system, |user| user.format = Some("en-US".into()));
        keeper.trigger(&RegionTrigger::Changed(Some(SID.into())), &config, now);
        for second in 1..=CONTEST_THRESHOLD as u64 {
            change_externally(&system, |user| user.location = Some(244));
            let running = runner.started().last().cloned().expect("(jobs): expected one started");
            end_at(&mut keeper, &config, running, Ok(()), now + Duration::from_secs(second));
        }
        assert_eq!(
            runner.started().len(),
            CONTEST_THRESHOLD,
            "(jobs): expected one per restore up to the limit, then none | received: {:?}",
            runner.started()
        );
        assert!(
            keeper.status(Some(SID)).held_back,
            "(held back): expected after {CONTEST_THRESHOLD} restores in a minute"
        );
        let restored = |what: &str| {
            (HistoryKind::Restored, format!("Put back {what} after something else changed them"))
        };
        assert_eq!(
            told(&mut keeper),
            [
                restored("the regional format"),
                restored("the country or region"),
                // Said when the third job is queued, before it ends.
                (HistoryKind::Contested, HELD_BACK_TEXT.to_owned()),
                restored("the country or region"),
            ],
            "(history): expected the hold said once, when the restore that reaches the limit starts"
        );
        assert_eq!(
            system.user(SID).and_then(|user| user.location),
            Some(244),
            "(location): expected the writer's value left alone once held"
        );
    }

    /// A job that failed would fail again, and the hold's words would blame
    /// another program for it.
    #[test]
    fn a_users_job_that_failed_is_not_followed_by_a_look() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        let now = Instant::now();
        change_externally(&system, |user| user.format = Some("en-US".into()));
        keeper.trigger(&RegionTrigger::Changed(Some(SID.into())), &config, now);
        change_externally(&system, |user| user.location = Some(244));
        let job = runner.started().last().cloned().expect("(jobs): expected one started");
        end_at(
            &mut keeper,
            &config,
            job,
            Err(JobFailure::ExitCode { program: "PowerShell".into(), code: 14 }),
            now,
        );
        assert_eq!(
            runner.started().len(),
            1,
            "(jobs after one that failed): expected no look | received: {:?}",
            runner.started()
        );
    }

    #[test]
    fn a_users_job_that_ends_after_keeping_was_turned_off_is_not_followed_by_a_look() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        change_externally(&system, |user| user.format = Some("en-US".into()));
        keeper.trigger(&RegionTrigger::Changed(Some(SID.into())), &config, Instant::now());
        change_externally(&system, |user| user.location = Some(244));
        let job = runner.started().last().cloned().expect("(jobs): expected one started");
        end(&mut keeper, job, Ok(()));
        assert_eq!(
            runner.started().len(),
            1,
            "(jobs after keeping was turned off): expected no look | received: {:?}",
            runner.started()
        );
    }

    /// A user with a second job waiting is still busy when the first ends:
    /// the look follows the last of their jobs, not each.
    #[test]
    fn the_look_follows_the_last_of_a_users_jobs_not_each() {
        let (system, runner, mut keeper) = keeper();
        let now = Instant::now();
        let mut config = kept(&mut keeper);
        // Two changes on the page, each a job of the user's own: the second
        // waits for the first. Both are stored, so both are kept.
        for change in [RegionChange::Format("en-US".into()), RegionChange::Location(244)] {
            config = keeper.change(change, &config, Some(SID)).unwrap().unwrap();
        }
        let first = user_job(UserRegion { format: Some("en-US".into()), ..UserRegion::default() });
        let second = user_job(UserRegion { location: Some(244), ..UserRegion::default() });
        assert_eq!(
            runner.started(),
            std::slice::from_ref(&first),
            "(jobs after two changes on the page): expected the first running, the second waiting"
        );

        // While the first runs, another program puts the kept format back to what it was.
        change_externally(&system, |user| user.format = Some("pt-BR".into()));
        end_at(&mut keeper, &config, first.clone(), Ok(()), now);
        assert_eq!(
            runner.started(),
            [first.clone(), second.clone()],
            "(jobs after the first ended): expected the waiting one and no look"
        );
        end_at(&mut keeper, &config, second.clone(), Ok(()), now);
        assert_eq!(
            runner.started(),
            [first.clone(), second, first],
            "(jobs after the last ended): expected one that sets the kept format again"
        );
    }

    #[test]
    fn the_fake_runner_writes_only_the_parts_a_job_names() {
        let system = FakeTimeAndLanguage::default();
        system.set_user_externally(
            SID,
            UserLanguageSettings { display_language: Some("en-US".into()), ..signed_in_settings() },
        );
        let mut runner = FakeRegionRunner::writing_to(system.clone());
        let languages = vec![portuguese(&[US_INTERNATIONAL, ABNT])];
        runner.start(user_job(UserRegion {
            languages: languages.clone(),
            default_keyboard: Some(ABNT.into()),
            format: Some("en-US".into()),
            ..UserRegion::default()
        }));
        assert_eq!(
            system.user(SID),
            Some(UserLanguageSettings {
                languages,
                default_keyboard: Some(ABNT.into()),
                display_language: Some("en-US".into()),
                format: Some("en-US".into()),
                location: Some(32),
            }),
            "(settings after a job naming languages and format): expected only those changed"
        );
        runner.start(RegionJob::User {
            sid: OTHER_SID.into(),
            settings: UserRegion { format: Some("en-US".into()), ..UserRegion::default() },
        });
        runner.start(RegionJob::SyncClock);
        assert_eq!(
            (system.user(OTHER_SID), runner.started().len()),
            (None, 3),
            "(job for a user not signed in, and a sync): expected them recorded and nothing written"
        );
    }

    #[test]
    fn a_writer_that_insists_gets_the_settings_held_back_until_a_wake() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally(BRASILIA, false, true);
        let config = kept(&mut keeper);
        let now = Instant::now();
        for second in 0..3 {
            system.set_time_externally("UTC", false, true);
            let at = now + Duration::from_secs(second);
            keeper.trigger(&RegionTrigger::Changed(None), &config, at);
        }
        let status = keeper.status(Some(SID));
        assert!(status.held_back, "(held back): expected after 3 restores in a minute");
        let lines = told(&mut keeper);
        assert_eq!(
            lines.last(),
            Some(&(HistoryKind::Contested, HELD_BACK_TEXT.to_owned())),
            "(history): expected the last line to say the settings are held back"
        );
        system.set_time_externally("UTC", false, true);
        keeper.trigger(&RegionTrigger::Changed(None), &config, now + Duration::from_secs(4));
        assert_eq!(system.current_time_zone(), "UTC", "(held back): expected the zone left alone");
        keeper.trigger(&RegionTrigger::Resume, &config, now + Duration::from_secs(5));
        assert!(!keeper.status(Some(SID)).held_back, "(held back): expected it lifted by the wake");
        assert_eq!(system.current_time_zone(), BRASILIA, "(wake): expected the zone put back");
    }

    #[test]
    fn restores_spread_over_more_than_a_minute_are_not_a_contest() {
        let (system, _, mut keeper) = keeper();
        let config = kept(&mut keeper);
        let now = Instant::now();
        for minute in 0..5 {
            system.set_time_externally(BRASILIA, false, true);
            let at = now + Duration::from_secs(61 * minute);
            keeper.trigger(&RegionTrigger::Changed(None), &config, at);
        }
        assert!(
            !keeper.status(None).held_back,
            "(held back): expected no contest when the restores are over a minute apart"
        );
    }

    #[test]
    fn the_time_settings_are_put_back_after_a_restart_and_told() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally(BRASILIA, false, true);
        let config = kept(&mut keeper);
        system.set_time_externally("UTC", false, false);
        keeper.trigger(&RegionTrigger::Boot, &config, Instant::now());
        assert_eq!(
            (system.current_time_zone().as_str(), system.auto_time()),
            (BRASILIA, Ok(true)),
            "(time settings): expected the kept zone and automatic time put back"
        );
        assert_eq!(
            told(&mut keeper),
            [(
                HistoryKind::Restored,
                "Put back the time zone and setting the time automatically after a restart".into()
            )],
            "(history): expected one restored line naming the restart"
        );
    }

    #[test]
    fn nothing_is_put_back_unless_it_is_kept() {
        let (system, runner, mut keeper) = keeper();
        let mut config = kept(&mut keeper);
        config.enforce = false;
        system.set_time_externally("UTC", true, false);
        system.set_user_externally(SID, UserLanguageSettings::default());
        keeper.trigger(&RegionTrigger::Boot, &config, Instant::now());
        assert_eq!(
            system.current_time_zone(),
            "UTC",
            "(time zone): expected it left alone while keeping is off"
        );
        assert!(runner.started().is_empty(), "(jobs): expected none while keeping is off");
    }

    #[test]
    fn signing_in_puts_back_only_that_users_settings() {
        let (system, runner, mut keeper) = keeper();
        let mut config = kept(&mut keeper);
        config.users.push(UserRegion {
            sid: OTHER_SID.into(),
            format: Some("en-US".into()),
            ..UserRegion::default()
        });
        system.set_user_externally(OTHER_SID, UserLanguageSettings::default());
        system.set_time_externally("Tokyo Standard Time", false, true);
        keeper.trigger(&RegionTrigger::Logon(OTHER_SID.into()), &config, Instant::now());
        let expected = RegionJob::User {
            sid: OTHER_SID.into(),
            settings: UserRegion {
                sid: OTHER_SID.into(),
                format: Some("en-US".into()),
                ..UserRegion::default()
            },
        };
        assert_eq!(
            runner.started(),
            [expected],
            "(jobs): expected one for the user who signed in, with only their settings"
        );
        assert_eq!(
            system.current_time_zone(),
            "Tokyo Standard Time",
            "(sign-in): expected the zone left alone"
        );
    }

    #[test]
    fn a_user_who_is_not_signed_in_is_left_until_they_are() {
        let (system, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        system.sign_out(SID);
        keeper.trigger(&RegionTrigger::Boot, &config, Instant::now());
        assert!(runner.started().is_empty(), "(jobs): expected none for a user not signed in");
        assert!(
            keeper.watches(&config).iter().all(|watch| watch.hive == Hive::Machine),
            "(watches): expected none under the hive of a user not signed in"
        );
    }

    #[test]
    fn an_account_with_no_session_is_told_so_and_nothing_is_started() {
        let (system, runner, mut keeper) = keeper();
        system.sign_out(SID);
        let refusal = keeper
            .change(RegionChange::Format("en-US".into()), &RegionConfig::default(), Some(SID))
            .unwrap_err();
        assert_eq!(
            (refusal.code, refusal.message.as_str()),
            (ErrorCode::NotFound, no_session_text().as_str()),
            "(change for an account with no session): expected it refused"
        );
        assert!(runner.started().is_empty(), "(refused change): expected no job");
        let status = keeper.status(Some(SID));
        assert_eq!(status.user, None, "(status): expected no language settings");
        assert_eq!(
            status.problems,
            [RegionProblem::NoSession],
            "(status): expected the reason named"
        );
    }

    #[test]
    fn the_kept_users_key_is_watched_while_they_are_signed_in() {
        let (_, _, mut keeper) = keeper();
        let config = kept(&mut keeper);
        let user_watch = WatchSpec {
            hive: Hive::User(SID.into()),
            key: USER_INTERNATIONAL_KEY.into(),
            subtree: true,
        };
        let watches = keeper.watches(&config);
        assert!(
            watches.contains(&user_watch),
            "(watches): expected {user_watch:?} | received: {watches:?}"
        );
        assert!(
            watches.iter().any(|watch| watch.key == TIME_ZONE_KEY),
            "(watches): expected the time zone key | received: {watches:?}"
        );
        assert!(
            keeper.watches(&RegionConfig::default()).is_empty(),
            "(watches): expected none when nothing is kept"
        );
    }

    #[test]
    fn a_kept_display_language_has_its_own_key_watched() {
        let (system, _, mut keeper) = keeper();
        system.set_user_externally(
            SID,
            UserLanguageSettings { display_language: Some("en-US".into()), ..signed_in_settings() },
        );
        let config = kept(&mut keeper);
        let desktop_watch = WatchSpec {
            hive: Hive::User(SID.into()),
            key: USER_DESKTOP_KEY.into(),
            subtree: false,
        };
        let watches = keeper.watches(&config);
        assert!(
            watches.contains(&desktop_watch),
            "(watches): expected {desktop_watch:?} | received: {watches:?}"
        );
        let mut without = config;
        without.users[0].display_language = None;
        let watches = keeper.watches(&without);
        assert!(
            !watches.contains(&desktop_watch),
            "(no display language kept): expected no {desktop_watch:?} | received: {watches:?}"
        );
    }

    #[test]
    fn watched_agrees_with_the_list_of_watches() {
        let user = |sid: &str, display_language: Option<&str>| UserRegion {
            sid: sid.into(),
            format: Some("en-US".into()),
            display_language: display_language.map(Into::into),
            ..UserRegion::default()
        };
        let enforcing = RegionConfig { enforce: true, ..RegionConfig::default() };
        let configs = [
            RegionConfig::default(),
            RegionConfig { time_zone: Some("UTC".into()), ..RegionConfig::default() },
            RegionConfig { time_zone: Some("UTC".into()), ..enforcing.clone() },
            RegionConfig { auto_time: Some(true), ..enforcing.clone() },
            RegionConfig {
                users: vec![user(SID, None), user(OTHER_SID, Some("en-US"))],
                ..enforcing.clone()
            },
            RegionConfig {
                time_zone: Some("UTC".into()),
                users: vec![user(SID, Some("pt-BR")), UserRegion::default()],
                ..enforcing
            },
        ];
        // `signed_in` holds SIDs in capitals; the config's may not.
        let signed_in_sets: [BTreeSet<String>; 3] = [
            BTreeSet::new(),
            BTreeSet::from([SID.to_ascii_uppercase()]),
            BTreeSet::from([SID.to_ascii_uppercase(), OTHER_SID.to_ascii_uppercase()]),
        ];
        let spec = |hive, key: &str, subtree| WatchSpec { hive, key: key.into(), subtree };
        for config in &configs {
            for signed_in in &signed_in_sets {
                let listed = watches(config, signed_in);
                // Everything listed, and the near misses of each: the other
                // subtree flag, the other hive, and keys that aren't kept.
                let mut specs = listed.clone();
                for watch in &listed {
                    specs.push(WatchSpec { subtree: !watch.subtree, ..watch.clone() });
                    let hive = match &watch.hive {
                        Hive::Machine => Hive::User(SID.into()),
                        Hive::User(_) => Hive::Machine,
                    };
                    specs.push(WatchSpec { hive, ..watch.clone() });
                }
                for hive in [Hive::Machine, Hive::User(SID.into()), Hive::User(OTHER_SID.into())] {
                    for subtree in [false, true] {
                        for key in [
                            TIME_ZONE_KEY,
                            TIME_SERVICE_PARAMETERS_KEY,
                            USER_INTERNATIONAL_KEY,
                            USER_DESKTOP_KEY,
                            r"SYSTEM\CurrentControlSet\Services\tzautoupdate",
                            r"SYSTEM\CurrentControlSet\Services\tzautoupdate\Parameters",
                            r"SYSTEM\CurrentControlSet\Services\w32time",
                            r"SOFTWARE\Unrelated",
                            "",
                        ] {
                            specs.push(spec(hive.clone(), key, subtree));
                        }
                    }
                }
                for probe in &specs {
                    assert_eq!(
                        watched(config, signed_in, probe),
                        listed.contains(probe),
                        "(watched): expected the answer of watches().contains | spec: {probe:?} \
                         | config: {config:?} | signed in: {signed_in:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_clock_is_synced_after_a_restart_when_asked_whether_or_not_anything_is_kept() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig { sync_clock: true, ..RegionConfig::default() };
        keeper.trigger(&RegionTrigger::Boot, &config, Instant::now());
        assert_eq!(runner.started(), [RegionJob::SyncClock], "(jobs): expected a sync at boot");
        assert!(keeper.status(None).clock.syncing, "(status): expected the clock syncing");
        end(&mut keeper, RegionJob::SyncClock, Ok(()));
        let status = keeper.status(None);
        assert_eq!(
            (status.clock.syncing, status.clock.synced_unix),
            (false, Some(1_800_000_000)),
            "(status): expected the sync done and the time it ended"
        );
        assert_eq!(
            told(&mut keeper),
            [(HistoryKind::Applied, "Synced the clock with the internet after a restart".into())],
            "(history): expected one applied line naming the restart"
        );
    }

    #[test]
    fn the_clock_is_not_synced_when_a_key_changes_or_a_user_signs_in() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig { sync_clock: true, ..RegionConfig::default() };
        keeper.trigger(&RegionTrigger::Changed(None), &config, Instant::now());
        keeper.trigger(&RegionTrigger::Logon(SID.into()), &config, Instant::now());
        assert!(
            runner.started().is_empty(),
            "(jobs): expected no sync for a changed key or a sign-in"
        );
    }

    #[test]
    fn a_sync_that_fails_on_its_own_is_tried_again_later_and_told_when_given_up() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig { sync_clock: true, ..RegionConfig::default() };
        let now = Instant::now();
        keeper.trigger(&RegionTrigger::Boot, &config, now);
        let problem = Err(JobFailure::NoTimeServer);
        let mut waits = Vec::new();
        for _ in 0..=SYNC_RETRIES {
            keeper.finished(
                RegionOutcome { job: RegionJob::SyncClock, result: problem.clone() },
                &config,
                now,
                0,
            );
            waits.extend(keeper.next_wake(now));
            keeper.run_due(now + Duration::from_secs(3600));
        }
        assert_eq!(
            waits,
            [SYNC_RETRY, SYNC_RETRY * 2, SYNC_RETRY * 4],
            "(retries): expected three, each waiting twice as long"
        );
        assert_eq!(
            runner.started().len(),
            1 + SYNC_RETRIES as usize,
            "(jobs): expected the first sync and one for each retry"
        );
        assert_eq!(keeper.next_wake(now), None, "(retries): expected none after giving up");
        assert_eq!(
            told(&mut keeper),
            [(
                HistoryKind::Failed,
                "The clock couldn't be synced. No time server answered in time.".into()
            )],
            "(history): expected one failed line, once the retries ran out"
        );
    }

    #[test]
    fn with_sync_on_a_change_on_the_page_is_followed_by_a_sync() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig { sync_clock: true, ..RegionConfig::default() };
        keeper.change(RegionChange::TimeZone(BRASILIA.into()), &config, None).unwrap();
        assert_eq!(runner.started(), [RegionJob::SyncClock], "(time zone): expected a sync");
        end(&mut keeper, RegionJob::SyncClock, Ok(()));

        keeper.change(RegionChange::Format("en-US".into()), &config, Some(SID)).unwrap();
        let format = user_job(UserRegion { format: Some("en-US".into()), ..UserRegion::default() });
        end(&mut keeper, format.clone(), Ok(()));
        assert_eq!(
            runner.started(),
            [RegionJob::SyncClock, format, RegionJob::SyncClock],
            "(format): expected the user's job, then a sync"
        );

        let (_, runner, mut keeper) = self::keeper();
        keeper
            .change(RegionChange::TimeZone(BRASILIA.into()), &RegionConfig::default(), None)
            .unwrap();
        assert!(runner.started().is_empty(), "(sync off): expected no sync");
    }

    #[test]
    fn with_sync_on_a_time_zone_put_back_is_followed_by_a_sync() {
        let (system, runner, mut keeper) = keeper();
        system.set_time_externally(BRASILIA, false, true);
        let mut config = kept(&mut keeper);
        config.sync_clock = true;
        system.set_time_externally("UTC", false, true);
        keeper.trigger(&RegionTrigger::Changed(None), &config, Instant::now());
        assert_eq!(system.current_time_zone(), BRASILIA, "(time zone): expected it put back");
        assert_eq!(runner.started(), [RegionJob::SyncClock], "(restore): expected a sync after it");
    }

    #[test]
    fn a_clock_too_far_off_is_told_at_once_and_not_tried_again() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig { sync_clock: true, ..RegionConfig::default() };
        let now = Instant::now();
        keeper.trigger(&RegionTrigger::Boot, &config, now);
        let refused =
            RegionOutcome { job: RegionJob::SyncClock, result: Err(JobFailure::ClockTooFar) };
        keeper.finished(refused, &config, now, 0);
        assert_eq!(
            keeper.next_wake(now),
            None,
            "(retries): expected none for a refused correction"
        );
        assert_eq!(runner.started().len(), 1, "(jobs): expected only the first sync");
        assert_eq!(
            told(&mut keeper),
            [(
                HistoryKind::Failed,
                format!("The clock couldn't be synced. {}", JobFailure::ClockTooFar)
            )],
            "(history): expected one failed line naming the clock as too far off"
        );
    }

    #[test]
    fn a_sync_after_one_given_up_is_tried_again_too() {
        let (system, _, mut keeper) = keeper();
        system.set_time_externally(BRASILIA, false, true);
        let mut config = kept(&mut keeper);
        config.sync_clock = true;
        let now = Instant::now();
        keeper.trigger(&RegionTrigger::Boot, &config, now);
        let failed =
            || RegionOutcome { job: RegionJob::SyncClock, result: Err(JobFailure::NoTimeServer) };
        for _ in 0..=SYNC_RETRIES {
            keeper.finished(failed(), &config, now, 0);
            keeper.run_due(now + Duration::from_secs(3600));
        }
        assert_eq!(keeper.next_wake(now), None, "(given up): expected no retry due");
        // A zone put back later syncs again, on its own.
        system.set_time_externally("UTC", false, true);
        keeper.trigger(&RegionTrigger::Changed(None), &config, now);
        keeper.finished(failed(), &config, now, 0);
        assert_eq!(
            keeper.next_wake(now),
            Some(SYNC_RETRY),
            "(later sync that failed): expected the first retry"
        );
    }

    #[test]
    fn a_users_job_queued_behind_a_sync_shows_as_a_change() {
        let (system, _, mut keeper) = keeper();
        let config = kept(&mut keeper);
        keeper.change(RegionChange::SyncNow, &config, None).unwrap();
        system.set_user_externally(
            SID,
            UserLanguageSettings { format: Some("en-US".into()), ..signed_in_settings() },
        );
        let changed = keeper.trigger(&RegionTrigger::Logon(SID.into()), &config, Instant::now());
        assert!(changed, "(job queued behind the sync): expected the status to have changed");
        let applying = keeper.status(Some(SID)).user.map(|user| user.applying);
        assert_eq!(applying, Some(true), "(status): expected the user's settings applying");
    }

    #[test]
    fn a_users_change_not_stored_is_set_back_after_its_job() {
        let (_, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        keeper.change(RegionChange::Format("en-US".into()), &config, Some(SID)).unwrap();
        keeper.undo_user_change(&config, SID);
        // The change's job had started at once; it ends as it would.
        let change = user_job(UserRegion { format: Some("en-US".into()), ..UserRegion::default() });
        end(&mut keeper, change, Ok(()));
        let kept_job = user_job(config.user(SID).unwrap().clone());
        let started = runner.started();
        assert_eq!(
            started.last(),
            Some(&kept_job),
            "(change not stored): expected the kept settings set after it | received: {started:?}"
        );
    }

    #[test]
    fn a_users_change_not_stored_never_runs_if_it_still_waits() {
        let (_, runner, mut keeper) = keeper();
        let config = kept(&mut keeper);
        keeper.change(RegionChange::SyncNow, &config, None).unwrap();
        keeper.change(RegionChange::Format("en-US".into()), &config, Some(SID)).unwrap();
        keeper.undo_user_change(&config, SID);
        end(&mut keeper, RegionJob::SyncClock, Ok(()));
        let kept_job = user_job(config.user(SID).unwrap().clone());
        let started = runner.started();
        assert_eq!(
            started,
            vec![RegionJob::SyncClock, kept_job],
            "(change not stored while waiting): expected the sync, then the kept settings"
        );
    }

    #[test]
    fn a_change_not_stored_for_a_user_with_nothing_kept_is_left() {
        let (_, runner, mut keeper) = keeper();
        keeper.undo_user_change(&RegionConfig::default(), SID);
        let started = runner.started();
        assert!(started.is_empty(), "(nothing kept): expected no job | received: {started:?}");
    }

    #[test]
    fn a_waiting_change_for_a_user_with_nothing_kept_still_runs() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig::default();
        keeper.change(RegionChange::SyncNow, &config, None).unwrap();
        keeper.change(RegionChange::Format("en-US".into()), &config, Some(SID)).unwrap();
        keeper.undo_user_change(&config, SID);
        end(&mut keeper, RegionJob::SyncClock, Ok(()));
        let change = user_job(UserRegion { format: Some("en-US".into()), ..UserRegion::default() });
        let started = runner.started();
        assert_eq!(
            started,
            vec![RegionJob::SyncClock, change],
            "(nothing kept, change waiting): expected the sync, then the change"
        );
    }

    #[test]
    fn a_sync_the_user_asked_for_is_not_tried_again() {
        let (_, _, mut keeper) = keeper();
        keeper.change(RegionChange::SyncNow, &RegionConfig::default(), None).unwrap();
        end(&mut keeper, RegionJob::SyncClock, Err(JobFailure::NoTimeServer));
        assert_eq!(
            keeper.next_wake(Instant::now()),
            None,
            "(retries): expected none for a sync the user asked for"
        );
        let status = keeper.status(None);
        assert_eq!(
            status.clock.problem,
            Some(JobFailure::NoTimeServer),
            "(status problem): expected the clock named, then the reason"
        );
        assert_eq!(
            told(&mut keeper),
            [],
            "(history): expected nothing for a sync asked for on the page"
        );
    }

    #[test]
    fn a_sync_the_user_asked_for_with_a_retry_pending_is_not_tried_again() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig { sync_clock: true, ..RegionConfig::default() };
        let now = Instant::now();
        keeper.trigger(&RegionTrigger::Boot, &config, now);
        let failed =
            || RegionOutcome { job: RegionJob::SyncClock, result: Err(JobFailure::NoTimeServer) };
        keeper.finished(failed(), &config, now, 0);
        keeper.change(RegionChange::SyncNow, &config, None).unwrap();
        assert_eq!(runner.started().len(), 2, "(sync now): expected it started");
        keeper.finished(failed(), &config, now, 0);
        assert_eq!(
            keeper.next_wake(now),
            Some(SYNC_RETRY),
            "(sync now that failed): expected only the first retry still due"
        );
        assert_eq!(told(&mut keeper), [], "(sync now that failed): expected no history line");
    }

    #[test]
    fn keeping_what_windows_holds_keeps_only_what_passes_the_checks() {
        let (system, _, mut keeper) = keeper();
        let many = |count: usize, tip: &dyn Fn(usize) -> String| -> Vec<String> {
            (0..count).map(tip).collect()
        };
        let mut languages = vec![Language {
            tag: "pt-BR".into(),
            keyboards: many(MAX_KEYBOARDS + 1, &|n| format!("0416:{:08X}", 0x0001_0416 + n)),
        }];
        languages.extend(
            (0..MAX_LANGUAGES).map(|n| Language { tag: format!("en-{n:03}"), keyboards: vec![] }),
        );
        system.set_user_externally(
            SID,
            UserLanguageSettings {
                languages,
                // Left behind by a keyboard that was removed.
                default_keyboard: Some("0409:00020409".into()),
                ..signed_in_settings()
            },
        );
        let config = kept(&mut keeper);
        assert_eq!(config.validate(), Ok(()), "(kept settings): expected them to pass the checks");
        let user = config.user(SID).cloned().unwrap_or_default();
        assert_eq!(user.languages.len(), MAX_LANGUAGES, "(languages): expected the first 32");
        assert_eq!(
            user.languages[0].keyboards.len(),
            MAX_KEYBOARDS,
            "(keyboards): expected the first 16"
        );
        assert_eq!(user.default_keyboard, None, "(default keyboard not listed): expected none");
    }

    #[test]
    fn keeping_leaves_out_what_the_checks_refuse_and_merges_repeats() {
        let (system, _, mut keeper) = keeper();
        let tips = [US_INTERNATIONAL, &US_INTERNATIONAL.to_lowercase()];
        system.set_user_externally(
            SID,
            UserLanguageSettings {
                languages: vec![
                    portuguese(&tips),
                    portuguese(&[ABNT]),
                    Language { tag: "not_a_tag".into(), keyboards: vec![] },
                    Language { tag: "en-US".into(), keyboards: vec!["no tip".into()] },
                ],
                default_keyboard: None,
                // Spanish with the traditional sort, as Windows names it.
                display_language: Some("es-ES_tradnl".into()),
                format: Some("es-ES_tradnl".into()),
                location: Some(0),
            },
        );
        let config = kept(&mut keeper);
        assert_eq!(config.validate(), Ok(()), "(kept settings): expected them to pass the checks");
        let user = config.user(SID).cloned().unwrap_or_default();
        assert_eq!(
            user.languages,
            [
                portuguese(&[US_INTERNATIONAL, ABNT]),
                Language { tag: "en-US".into(), keyboards: vec![] }
            ],
            "(languages): expected each accepted language and keyboard once, merged"
        );
        assert_eq!(
            (user.display_language, user.format, user.location),
            (None, None, None),
            "(values the checks refuse): expected them left out"
        );
    }

    /// A config keeping settings for [`MAX_USERS`] other accounts.
    fn full_of_other_users(mut config: RegionConfig) -> RegionConfig {
        for n in 0..MAX_USERS - config.users.len() {
            let sid = format!("S-1-5-21-9-9-9-{}", 2000 + n);
            *config.user_mut(&sid) = UserRegion {
                sid: sid.clone(),
                format: Some("en-US".into()),
                ..UserRegion::default()
            };
        }
        config
    }

    #[test]
    fn a_new_account_is_refused_once_the_kept_accounts_are_full() {
        let (_, runner, mut keeper) = keeper();
        let config = RegionConfig { enforce: true, ..RegionConfig::default() };
        let config = full_of_other_users(config);
        for change in [RegionChange::Format("en-US".into()), RegionChange::Enforce(true)] {
            let answer = keeper.change(change.clone(), &config, Some(SID));
            let refusal = answer.as_ref().err();
            assert_eq!(
                refusal.map(|refusal| (
                    refusal.code,
                    refusal.message.contains(&MAX_USERS.to_string())
                )),
                Some((ErrorCode::Failed, true)),
                "({change:?} from a 65th account): expected it refused, naming the limit | received: {answer:?}"
            );
        }
        assert!(runner.started().is_empty(), "(refused change): expected no job");
    }

    #[test]
    fn entries_that_keep_nothing_make_room_for_a_new_account() {
        let (_, runner, mut keeper) = keeper();
        let mut config =
            full_of_other_users(RegionConfig { enforce: true, ..RegionConfig::default() });
        let empty = config.users[0].sid.clone();
        *config.user_mut(&empty) = UserRegion { sid: empty.clone(), ..UserRegion::default() };
        let stored = keeper.change(RegionChange::Format("en-US".into()), &config, Some(SID));
        let stored = match stored {
            Ok(Some(stored)) => stored,
            other => panic!(
                "(room after an empty entry): expected the change stored | received: {other:?}"
            ),
        };
        assert_eq!(
            stored.validate(),
            Ok(()),
            "(stored settings): expected them to pass the checks"
        );
        assert_eq!(
            stored.user(SID).map(|user| user.sid.as_str()),
            Some(SID),
            "(new account): expected it kept"
        );
        assert_eq!(stored.user(&empty), None, "(empty entry): expected it dropped");
        assert_eq!(runner.started().len(), 1, "(new account): expected its job");
    }

    #[test]
    fn a_kept_users_change_still_goes_through_with_64_accounts_kept() {
        let (_, runner, mut keeper) = keeper();
        let config = full_of_other_users(kept(&mut keeper));
        assert_eq!(config.users.len(), MAX_USERS, "(fixture): expected 64 accounts");
        let stored = keeper.change(RegionChange::Format("en-US".into()), &config, Some(SID));
        let stored_user = stored.as_ref().ok().and_then(Option::as_ref).and_then(|c| c.user(SID));
        assert_eq!(
            stored_user.and_then(|user| user.format.as_deref()),
            Some("en-US"),
            "(kept account): expected the format stored | received: {stored:?}"
        );
        assert_eq!(runner.started().len(), 1, "(kept account): expected its job");
    }

    #[test]
    fn a_failed_read_is_named_and_left_out_not_shown_as_off() {
        let (system, _, keeper) = keeper();
        system.fail(RegionPart::AutoTime);
        let status = keeper.status(Some(SID));
        assert_eq!(
            status.auto_time, None,
            "(automatic time): expected none while it can't be read"
        );
        let problem = status.problems.iter().map(ToString::to_string).collect::<String>();
        assert!(
            matches!(
                status.problems.as_slice(),
                [RegionProblem::TimeUnread { part: TimePart::AutoTime, .. }]
            ) && problem.starts_with("Setting the time automatically couldn't be read"),
            "(status problem): expected the setting named as unread | received: {problem}"
        );
        system.stop_failing(RegionPart::AutoTime);
        assert_eq!(
            keeper.status(Some(SID)).auto_time,
            Some(true),
            "(automatic time): expected the value once it can be read"
        );
    }

    #[test]
    fn a_failed_read_of_the_users_settings_is_named_and_is_not_taken_for_a_missing_session() {
        let (system, _, keeper) = keeper();
        system.fail(RegionPart::User);
        let status = keeper.status(Some(SID));
        assert_eq!(status.user, None, "(user settings): expected none while they can't be read");
        let problem = status.problems.iter().map(ToString::to_string).collect::<String>();
        assert!(
            matches!(status.problems.as_slice(), [RegionProblem::UserUnread(_)])
                && problem.starts_with("Your language settings couldn't be read"),
            "(status problem): expected the settings named as unread, not a missing session \
             | received: {problem}"
        );
        system.stop_failing(RegionPart::User);
        assert_eq!(
            keeper.status(Some(SID)).user.map(|user| user.applying),
            Some(false),
            "(user settings): expected them, not applying, once they can be read"
        );
    }

    #[test]
    fn a_time_setting_that_cannot_be_put_back_is_told_once() {
        let (system, _, mut keeper) = keeper();
        let config = kept(&mut keeper);
        system.fail(RegionPart::TimeZone);
        keeper.trigger(&RegionTrigger::Boot, &config, Instant::now());
        keeper.trigger(&RegionTrigger::Resume, &config, Instant::now());
        let lines = told(&mut keeper);
        assert_eq!(lines.len(), 1, "(history): expected the failure once | received: {lines:?}");
        assert_eq!(lines[0].0, HistoryKind::Failed, "(history): expected a failed line");
    }

    #[test]
    fn differences_name_only_what_is_kept_and_missing() {
        let kept = UserRegion {
            sid: SID.into(),
            languages: vec![portuguese(&[US_INTERNATIONAL])],
            default_keyboard: Some(US_INTERNATIONAL.into()),
            display_language: Some("en-US".into()),
            format: Some("pt-BR".into()),
            location: None,
        };
        let same = UserLanguageSettings {
            languages: vec![portuguese(&[&US_INTERNATIONAL.to_lowercase()])],
            default_keyboard: Some(US_INTERNATIONAL.into()),
            display_language: Some("EN-us".into()),
            format: Some("pt-BR".into()),
            location: Some(244),
        };
        assert!(differences(&kept, &same).is_empty(), "(same settings): expected no differences");
        let other_override = UserLanguageSettings { default_keyboard: None, ..same };
        let missing = differences(&kept, &other_override);
        assert_eq!(
            (missing.languages.len(), missing.default_keyboard.as_deref()),
            (1, Some(US_INTERNATIONAL)),
            "(default keyboard gone): expected the languages with it"
        );
        assert_eq!(missing.format, None, "(format): expected it left out, as Windows has it");
    }

    #[test]
    fn a_language_windows_keeps_with_a_script_is_not_a_difference() {
        let chinese = |tag: &str| Language { tag: tag.into(), keyboards: vec![] };
        let kept = UserRegion {
            sid: SID.into(),
            languages: vec![chinese("zh-CN")],
            ..UserRegion::default()
        };
        let now = UserLanguageSettings {
            languages: vec![chinese("zh-Hans-CN")],
            default_keyboard: None,
            display_language: None,
            format: None,
            location: None,
        };
        let missing = differences(&kept, &now);
        assert!(
            missing.is_empty(),
            "(zh-CN kept, zh-Hans-CN in Windows): expected no differences | received: {missing:?}"
        );
    }

    #[test]
    fn a_language_kept_without_keyboards_takes_the_one_windows_gives_it() {
        let english = |keyboards: &[&str]| Language {
            tag: "en-US".into(),
            keyboards: keyboards.iter().map(|tip| (*tip).to_owned()).collect(),
        };
        let kept = UserRegion {
            sid: SID.into(),
            languages: vec![portuguese(&[US_INTERNATIONAL]), english(&[])],
            ..UserRegion::default()
        };
        let now = UserLanguageSettings {
            languages: vec![portuguese(&[US_INTERNATIONAL]), english(&["0409:00000409"])],
            default_keyboard: None,
            display_language: None,
            format: None,
            location: None,
        };
        assert!(
            differences(&kept, &now).is_empty(),
            "(en-US kept without keyboards): expected the US layout Windows adds to be accepted"
        );
        let english_gone =
            UserLanguageSettings { languages: vec![portuguese(&[US_INTERNATIONAL])], ..now };
        assert_eq!(
            differences(&kept, &english_gone).languages,
            kept.languages,
            "(en-US gone from Windows): expected the kept languages named as missing"
        );
    }

    #[test]
    fn what_a_job_sets_is_said_as_a_list() {
        let all = UserRegion {
            languages: vec![portuguese(&[])],
            display_language: Some("en-US".into()),
            format: Some("pt-BR".into()),
            location: Some(32),
            ..UserRegion::default()
        };
        assert_eq!(
            what_it_sets(&all),
            "the languages and keyboards, the display language, the regional format and the country or region",
            "(what a job sets): expected every part named, the last after an and"
        );
    }
}
