//! Time and language: the time zone, how Windows sets the clock and the
//! time zone, and a user's languages, keyboards, display language, regional
//! format and country or region.
//!
//! These are the user's own values, like the power options: the service
//! reports what it finds in a [`RegionStatus`], changes it on a
//! [`RegionChange`] and keeps what the profile's [`RegionConfig`] asks for.
//!
//! The time settings belong to the machine. The language settings belong to
//! one user: the profile holds them per user, by SID, and the service sets
//! them while that user is signed in, as that user. The lists the page
//! picks from (time zones, languages, keyboards, countries) are not part of
//! the protocol: the app reads them itself, as [`RegionChoices`], since
//! listing them needs no privilege.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::action::parse_guid;
use crate::invalid::{InvalidField, invalid, is_plain_name};
use crate::message::SystemError;

/// Most languages a user's list may hold.
pub const MAX_LANGUAGES: usize = 32;
/// Most keyboards one language may have.
pub const MAX_KEYBOARDS: usize = 16;
/// Most users the profile may keep language settings for.
pub const MAX_USERS: usize = 64;
/// Most characters of a time zone's ID. Windows' own are under 40.
pub const TIME_ZONE_ID_MAX: usize = 128;
/// What the page and the history say when SysPilot stopped putting the
/// settings back because something kept changing them
/// ([`RegionStatus::held_back`]).
pub const HELD_BACK_TEXT: &str = "Something kept changing the time and language settings, so SysPilot stopped putting them back until the PC restarts or wakes up, or you apply them again.";

/// One language of a user's list, with its keyboards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Language {
    /// The language's tag, e.g. `pt-BR`.
    pub tag: String,
    /// Its keyboards, as input method tips (`0416:00020409`), in order.
    /// Empty for a language used without a keyboard of its own: kept, it
    /// keeps whatever keyboards Windows gives it, since Windows adds one to
    /// a language that has none whenever the list is set.
    #[serde(default)]
    pub keyboards: Vec<String>,
}

/// The language settings kept for one user.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct UserRegion {
    /// The user's SID.
    pub sid: String,
    /// The user's languages, preferred first. Empty keeps no list.
    #[serde(rename = "language")]
    pub languages: Vec<Language>,
    /// The keyboard Windows starts with, as an input method tip from
    /// `languages`. `None` lets Windows take the first language's first
    /// keyboard. Kept with `languages` and only with them.
    pub default_keyboard: Option<String>,
    /// The Windows display language, as a tag. `None` keeps none.
    pub display_language: Option<String>,
    /// The regional format (dates, numbers, currency), as a tag. `None`
    /// keeps none.
    pub format: Option<String>,
    /// The country or region, as a Windows geographical ID. `None` keeps
    /// none.
    pub location: Option<u32>,
}

impl UserRegion {
    /// Whether nothing is kept for the user.
    pub fn is_empty(&self) -> bool {
        self.languages.is_empty()
            && self.display_language.is_none()
            && self.format.is_none()
            && self.location.is_none()
    }

    /// Checks every field.
    pub fn validate(&self) -> Result<(), InvalidField> {
        validate_sid(&self.sid)?;
        validate_languages(&self.languages, self.default_keyboard.as_deref())?;
        if let Some(tag) = &self.display_language {
            validate_tag("display-language", tag)?;
        }
        if let Some(tag) = &self.format {
            validate_tag("format", tag)?;
        }
        if let Some(location) = self.location {
            validate_location(location)?;
        }
        Ok(())
    }
}

/// What the profile asks of the time and language settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct RegionConfig {
    /// Whether SysPilot keeps the settings below: applies them again when
    /// the service starts, when the PC wakes and when the user signs in, and
    /// puts them back when something else changes them. Off, a change is
    /// made once.
    pub enforce: bool,
    /// Whether the clock is synced with the internet each time the settings
    /// are applied: when the service starts, when the PC wakes, and when the
    /// user applies them again. Kept whether or not the rest is.
    pub sync_clock: bool,
    /// The time zone, as Windows' ID for it (`E. South America Standard
    /// Time`). Only kept while enforcing.
    pub time_zone: Option<String>,
    /// Whether Windows sets the time zone from the PC's location. Only kept
    /// while enforcing.
    pub auto_time_zone: Option<bool>,
    /// Whether Windows sets the clock from the internet. Only kept while
    /// enforcing.
    pub auto_time: Option<bool>,
    /// The language settings, per user. Only kept while enforcing.
    #[serde(rename = "user")]
    pub users: Vec<UserRegion>,
}

impl RegionConfig {
    /// Whether SysPilot keeps or does anything.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The settings kept for the user with `sid`.
    pub fn user(&self, sid: &str) -> Option<&UserRegion> {
        self.users.iter().find(|user| user.sid.eq_ignore_ascii_case(sid))
    }

    /// The settings kept for the user with `sid`, added empty if there are
    /// none yet.
    pub fn user_mut(&mut self, sid: &str) -> &mut UserRegion {
        let index = match self.users.iter().position(|user| user.sid.eq_ignore_ascii_case(sid)) {
            Some(index) => index,
            None => {
                self.users.push(UserRegion { sid: sid.to_owned(), ..UserRegion::default() });
                self.users.len() - 1
            }
        };
        &mut self.users[index]
    }

    /// Checks every field.
    pub fn validate(&self) -> Result<(), InvalidField> {
        if let Some(id) = &self.time_zone {
            validate_time_zone(id)?;
        }
        if self.auto_time_zone == Some(true) && self.time_zone.is_some() {
            let expected = "no time zone while Windows sets it automatically";
            return Err(invalid("time-zone", expected, self.time_zone.as_deref().unwrap_or("")));
        }
        // The message below spells the limit out, as in `validate_tuning`.
        const _: () = assert!(MAX_USERS == 64);
        if self.users.len() > MAX_USERS {
            return Err(invalid("user", "at most 64 users", self.users.len()));
        }
        let mut seen = HashSet::new();
        for user in &self.users {
            user.validate()?;
            if !seen.insert(user.sid.to_ascii_uppercase()) {
                return Err(invalid("user.sid", "one entry per user", &user.sid));
            }
        }
        Ok(())
    }
}

/// A change to the time and language settings, made at once. A change to
/// a language setting is for the user who asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegionChange {
    /// Starts or stops keeping the settings. Starting records what is in
    /// effect now: the time settings, and the asking user's language
    /// settings.
    Enforce(bool),
    /// Turns syncing the clock after the settings are applied on or off.
    SyncClock(bool),
    /// Syncs the clock with the internet now.
    SyncNow,
    /// Sets the time zone, by Windows' ID for it. Turns setting it
    /// automatically off.
    TimeZone(String),
    /// Turns setting the time zone automatically on or off.
    AutoTimeZone(bool),
    /// Turns setting the clock automatically on or off.
    AutoTime(bool),
    /// Sets the user's languages, their keyboards and the default keyboard.
    Languages {
        /// The languages, preferred first.
        languages: Vec<Language>,
        /// The keyboard Windows starts with, from `languages`; `None` lets
        /// Windows take the first.
        default_keyboard: Option<String>,
    },
    /// Sets the user's Windows display language.
    DisplayLanguage(String),
    /// Sets the user's regional format.
    Format(String),
    /// Sets the user's country or region.
    Location(u32),
}

impl RegionChange {
    /// Checks the shape of the change. Whether the values exist on this PC
    /// is known to the service alone.
    pub fn validate(&self) -> Result<(), InvalidField> {
        match self {
            Self::Enforce(_)
            | Self::SyncClock(_)
            | Self::SyncNow
            | Self::AutoTimeZone(_)
            | Self::AutoTime(_) => Ok(()),
            Self::TimeZone(id) => validate_time_zone(id),
            Self::Languages { languages, default_keyboard } => {
                if languages.is_empty() {
                    return Err(invalid("language", "at least one language", "none"));
                }
                validate_languages(languages, default_keyboard.as_deref())
            }
            Self::DisplayLanguage(tag) => validate_tag("display-language", tag),
            Self::Format(tag) => validate_tag("format", tag),
            Self::Location(location) => validate_location(*location),
        }
    }

    /// Whether the change is to one user's settings, which needs to know
    /// who asks.
    pub fn is_per_user(&self) -> bool {
        matches!(
            self,
            Self::Languages { .. } | Self::DisplayLanguage(_) | Self::Format(_) | Self::Location(_)
        )
    }
}

/// A user's language settings as the service read them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UserRegionStatus {
    /// The languages, preferred first, with their keyboards.
    pub languages: Vec<Language>,
    /// The keyboard Windows starts with, if the user chose one.
    pub default_keyboard: Option<String>,
    /// The display language the user chose, if any. `None` follows the
    /// language Windows was installed with.
    pub display_language: Option<String>,
    /// The regional format.
    pub format: Option<String>,
    /// The country or region.
    pub location: Option<u32>,
    /// Whether SysPilot is setting them right now. What it sets shows once
    /// it is done.
    pub applying: bool,
}

/// One of the machine's time settings, as a problem names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimePart {
    /// The time zone.
    TimeZone,
    /// Whether Windows sets the time zone automatically.
    AutoTimeZone,
    /// Whether Windows sets the time automatically.
    AutoTime,
}

impl TimePart {
    /// The English name, as the history and the command line write it.
    pub fn english(self) -> &'static str {
        match self {
            Self::TimeZone => "the time zone",
            Self::AutoTimeZone => "setting the time zone automatically",
            Self::AutoTime => "setting the time automatically",
        }
    }
}

/// One of a user's language settings, as a job sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserPart {
    /// The languages and their keyboards.
    Languages,
    /// The default keyboard.
    DefaultKeyboard,
    /// Windows' display language.
    DisplayLanguage,
    /// The regional format.
    Format,
    /// The country or region.
    Location,
}

impl UserPart {
    /// The English name, as the history and the command line write it.
    pub fn english(self) -> &'static str {
        match self {
            Self::Languages => "the languages and keyboards",
            Self::DefaultKeyboard => "the default keyboard",
            Self::DisplayLanguage => "the display language",
            Self::Format => "the regional format",
            Self::Location => "the country or region",
        }
    }
}

/// `parts` joined as English writes a list: "a", "a and b", "a, b and c".
fn english_list(parts: &[&str]) -> String {
    match parts {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Why a job didn't do what it was started for, as data, so that the app
/// says it in its own language. [`Display`](std::fmt::Display) is the
/// English of the history and the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobFailure {
    /// Windows refused a step of a user's job.
    Refused {
        /// The step.
        step: UserPart,
        /// PowerShell's exit code, which names the step.
        exit_code: i32,
    },
    /// The program ended with a code that says nothing more.
    ExitCode {
        /// The program: `PowerShell` or `w32tm`.
        program: String,
        /// The code, as the program gives it.
        code: i64,
    },
    /// The user isn't signed in, so the job has nowhere to run.
    NotSignedIn,
    /// The attempt was still running after this many seconds and was stopped.
    TimedOut {
        /// The limit, in seconds.
        seconds: u64,
    },
    /// The attempt couldn't be started.
    NotStarted(SystemError),
    /// Windows can't find `w32tm`.
    NoW32tm,
    /// The Windows Time service didn't start.
    TimeServiceDidNotStart(SystemError),
    /// The Windows Time service isn't running.
    TimeServiceStopped,
    /// No time server answered in time.
    NoTimeServer,
    /// The clock is further off than Windows corrects on its own. Trying
    /// again doesn't help.
    ClockTooFar,
}

impl std::fmt::Display for JobFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { step, exit_code } => {
                write!(f, "Windows refused {} (PowerShell exit code {exit_code}).", step.english())
            }
            Self::ExitCode { program, code } if program == "w32tm" => {
                write!(f, "w32tm ended with code 0x{:08X}.", *code as u32)
            }
            Self::ExitCode { program, code } => write!(f, "{program} ended with code {code}."),
            Self::NotSignedIn => f.write_str("The user isn't signed in."),
            Self::TimedOut { seconds } => {
                write!(f, "The attempt was still running after {seconds} seconds and was stopped.")
            }
            Self::NotStarted(error) => write!(f, "The attempt couldn't be started: {error}"),
            Self::NoW32tm => f.write_str("Windows can't find w32tm."),
            Self::TimeServiceDidNotStart(error) => {
                write!(f, "The Windows Time service didn't start: {error}")
            }
            Self::TimeServiceStopped => f.write_str("The Windows Time service isn't running."),
            Self::NoTimeServer => f.write_str("No time server answered in time."),
            Self::ClockTooFar => f.write_str(
                "The clock is further off than Windows corrects on its own. Turn on \"Correct the clock however far off it is\" under Clock, restart the PC, then sync again.",
            ),
        }
    }
}

/// What went wrong reading or keeping the time and language settings, as
/// data. [`Display`](std::fmt::Display) is the English of the history and
/// the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegionProblem {
    /// A time setting couldn't be read.
    TimeUnread {
        /// Which.
        part: TimePart,
        /// Windows' refusal.
        error: SystemError,
    },
    /// A time setting couldn't be put back.
    TimeNotPutBack {
        /// Which.
        part: TimePart,
        /// Windows' refusal.
        error: SystemError,
    },
    /// The user's language settings couldn't be read.
    UserUnread(SystemError),
    /// The asking account has no session on this PC, as when the app was
    /// opened as another administrator.
    NoSession,
    /// A job didn't set the user's settings.
    UserNotSet {
        /// What it was to set.
        parts: Vec<UserPart>,
        /// Why it didn't.
        failure: JobFailure,
    },
}

impl std::fmt::Display for RegionProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let capital = |text: &str| {
            let mut letters = text.chars();
            letters.next().map(|first| first.to_uppercase().chain(letters).collect::<String>())
        };
        match self {
            Self::TimeUnread { part, error } => {
                write!(f, "{} couldn't be read: {error}", capital(part.english()).unwrap_or_default())
            }
            Self::TimeNotPutBack { part, error } => write!(
                f,
                "{} couldn't be put back: {error}",
                capital(part.english()).unwrap_or_default()
            ),
            Self::UserUnread(error) => write!(f, "Your language settings couldn't be read: {error}"),
            Self::NoSession => f.write_str(
                "Languages, keyboards and the regional format can only be changed for an account that's signed in to this PC. If you opened SysPilot as another administrator, sign in with the account whose settings you want to change.",
            ),
            Self::UserNotSet { parts, failure } => {
                let names: Vec<&str> = parts.iter().map(|part| part.english()).collect();
                write!(f, "Windows didn't set {}. {failure}", english_list(&names))
            }
        }
    }
}

/// Syncing the clock with the internet.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClockStatus {
    /// Whether a sync is under way, or waiting to be tried again.
    pub syncing: bool,
    /// When the last sync worked, seconds since the Unix epoch. `None`
    /// since the service started.
    pub synced_unix: Option<u64>,
    /// Why the last sync didn't work, if it didn't.
    pub problem: Option<JobFailure>,
}

/// The time and language settings as the service sees them. Part of
/// [`crate::message::ServiceStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RegionStatus {
    /// The time zone's ID. `None` when it couldn't be read.
    pub time_zone: Option<String>,
    /// Whether Windows sets the time zone automatically. `None` when it
    /// couldn't be read.
    pub auto_time_zone: Option<bool>,
    /// Whether Windows sets the clock automatically. `None` when it couldn't
    /// be read.
    pub auto_time: Option<bool>,
    /// The asking user's language settings. `None` when the service doesn't
    /// know who asks or that user isn't signed in.
    pub user: Option<UserRegionStatus>,
    /// Syncing the clock.
    pub clock: ClockStatus,
    /// Whether something kept changing the settings back, so that SysPilot
    /// stopped putting them back until it is asked to apply them again.
    pub held_back: bool,
    /// What went wrong reading or keeping the settings, if it is still so.
    pub problems: Vec<RegionProblem>,
}

/// Something to pick, with the name the page shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedChoice {
    /// What the service is sent: a time zone's ID, a keyboard layout's ID.
    pub id: String,
    /// What the user reads.
    pub name: String,
}

/// A language that can be added, or picked as a format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageChoice {
    /// Its tag, e.g. `pt-BR`.
    pub tag: String,
    /// Its name in Windows' display language, e.g. `Portuguese (Brazil)`.
    pub name: String,
    /// Windows' language ID, the first half of its keyboards' tips.
    pub id: u16,
}

/// A country or region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationChoice {
    /// Windows' geographical ID.
    pub id: u32,
    /// Its name.
    pub name: String,
}

/// What the Time and language page offers to pick from, as the app reads it
/// from Windows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RegionChoices {
    /// Every time zone, west to east as Windows lists them.
    pub time_zones: Vec<NamedChoice>,
    /// Every language, by name.
    pub languages: Vec<LanguageChoice>,
    /// The tags of the display languages installed.
    pub display_languages: Vec<String>,
    /// Every keyboard layout, by name. The ID is the layout's (`00020409`).
    pub keyboards: Vec<NamedChoice>,
    /// Every country or region, by name.
    pub locations: Vec<LocationChoice>,
}

impl RegionChoices {
    /// The language with `tag`, as [`same_language_tag`] compares them.
    pub fn language(&self, tag: &str) -> Option<&LanguageChoice> {
        self.languages.iter().find(|language| same_language_tag(&language.tag, tag))
    }

    /// The name of the keyboard an input method tip stands for: the
    /// layout's name, or the tip itself for one that isn't a layout (an
    /// input method editor).
    pub fn keyboard_name(&self, tip: &str) -> String {
        let layout = tip.split_once(':').map_or("", |(_, layout)| layout);
        self.keyboards
            .iter()
            .find(|keyboard| keyboard.id.eq_ignore_ascii_case(layout))
            .map_or_else(|| tip.to_owned(), |keyboard| keyboard.name.clone())
    }
}

/// The input method tip of a keyboard layout used for a language:
/// `0416:00020409` is the US-International layout for Portuguese (Brazil).
pub fn input_tip(language_id: u16, layout: &str) -> String {
    format!("{language_id:04X}:{}", layout.to_ascii_uppercase())
}

/// Checks a time zone's ID: what Windows names the zone's registry key, so
/// 1 to [`TIME_ZONE_ID_MAX`] characters with no backslash or control
/// character.
pub fn validate_time_zone(id: &str) -> Result<(), InvalidField> {
    let expected = "a time zone ID of 1 to 128 characters without backslashes";
    // The message spells the limit out; changing it breaks the build here
    // instead of leaving the message wrong.
    const _: () = assert!(TIME_ZONE_ID_MAX == 128);
    if is_plain_name(id, TIME_ZONE_ID_MAX) && !id.contains('\\') {
        Ok(())
    } else {
        Err(invalid("time-zone", expected, id))
    }
}

/// Checks a language tag: letters for the language, then up to four parts
/// of letters and digits after hyphens (`pt-BR`, `sr-Latn-RS`). Nothing
/// else can reach the script that sets a user's languages.
pub fn validate_tag(field: &str, tag: &str) -> Result<(), InvalidField> {
    let expected = "a language tag such as pt-BR";
    let mut parts = tag.split('-');
    let language = parts.next().unwrap_or_default();
    let language_ok =
        (2..=8).contains(&language.len()) && language.bytes().all(|b| b.is_ascii_alphabetic());
    let mut count = 0;
    let rest_ok = parts.all(|part| {
        count += 1;
        (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
    });
    if language_ok && rest_ok && count <= 4 { Ok(()) } else { Err(invalid(field, expected, tag)) }
}

/// The tag without its script part, if it has one (`zh-Hans-CN` is
/// `zh-CN`): the part after the language that is four letters.
fn without_script(tag: &str) -> Option<String> {
    let mut parts: Vec<&str> = tag.split('-').collect();
    let script = parts.get(1)?;
    if script.len() != 4 || !script.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    parts.remove(1);
    Some(parts.join("-"))
}

/// Whether two language tags name the same language, whatever the case.
/// Windows adds a script to some tags when it keeps them in a user's
/// language list (`zh-CN` becomes `zh-Hans-CN`), so a tag with a script
/// matches one without it once the script is left out. Two tags with
/// different scripts (`sr-Latn-RS`, `sr-Cyrl-RS`) don't match.
pub fn same_language_tag(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    match (without_script(a), without_script(b)) {
        (Some(a), None) => a.eq_ignore_ascii_case(b),
        (None, Some(b)) => a.eq_ignore_ascii_case(&b),
        _ => false,
    }
}

/// Checks an input method tip: a language ID of four hexadecimal digits, a
/// colon, then a keyboard layout of eight (`0416:00020409`) or an input
/// method's two braced GUIDs (`0411:{…}{…}`).
pub fn validate_tip(field: &str, tip: &str) -> Result<(), InvalidField> {
    let expected = "an input method tip such as 0416:00020409";
    let hex = |text: &str, length: usize| {
        text.len() == length && text.bytes().all(|b| b.is_ascii_hexdigit())
    };
    let Some((language, keyboard)) = tip.split_once(':') else {
        return Err(invalid(field, expected, tip));
    };
    let guids = keyboard
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .and_then(|inner| inner.split_once("}{"))
        .is_some_and(|(first, second)| {
            [first, second].iter().all(|guid| parse_guid(guid).is_some() && guid.len() == 36)
        });
    if hex(language, 4) && (hex(keyboard, 8) || guids) {
        Ok(())
    } else {
        Err(invalid(field, expected, tip))
    }
}

/// Checks a SID: `S-1-` and numbers separated by hyphens.
fn validate_sid(sid: &str) -> Result<(), InvalidField> {
    let expected = "a SID such as S-1-5-21-…";
    let numbers = sid.strip_prefix("S-1-").map(|rest| rest.split('-'));
    let ok = sid.len() <= 184
        && numbers.is_some_and(|mut parts| {
            parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        });
    if ok { Ok(()) } else { Err(invalid("user.sid", expected, sid)) }
}

/// Checks a geographical ID: Windows numbers them from 1.
pub fn validate_location(location: u32) -> Result<(), InvalidField> {
    if location == 0 {
        return Err(invalid("location", "a geographical ID from 1", location));
    }
    Ok(())
}

/// Checks a language list and the default keyboard picked from it.
fn validate_languages(
    languages: &[Language],
    default_keyboard: Option<&str>,
) -> Result<(), InvalidField> {
    // The messages below spell the limits out, as in `validate_tuning`.
    const _: () = assert!(MAX_LANGUAGES == 32 && MAX_KEYBOARDS == 16);
    if languages.len() > MAX_LANGUAGES {
        return Err(invalid("language", "at most 32 languages", languages.len()));
    }
    let mut tags = HashSet::new();
    let mut tips = HashSet::new();
    for language in languages {
        validate_tag("language", &language.tag)?;
        if !tags.insert(language.tag.to_ascii_lowercase()) {
            return Err(invalid("language", "each language once", &language.tag));
        }
        let field = format!("language[{}].keyboard", language.tag);
        if language.keyboards.len() > MAX_KEYBOARDS {
            return Err(invalid(field, "at most 16 keyboards", language.keyboards.len()));
        }
        let mut own = HashSet::new();
        for tip in &language.keyboards {
            validate_tip(&field, tip)?;
            if !own.insert(tip.to_ascii_uppercase()) {
                return Err(invalid(field, "each keyboard once", tip));
            }
            tips.insert(tip.to_ascii_uppercase());
        }
    }
    match default_keyboard {
        None => Ok(()),
        Some(tip) if languages.is_empty() => {
            Err(invalid("default-keyboard", "languages to pick it from", tip))
        }
        Some(tip) => {
            validate_tip("default-keyboard", tip)?;
            if tips.contains(&tip.to_ascii_uppercase()) {
                Ok(())
            } else {
                Err(invalid("default-keyboard", "a keyboard of one of the languages", tip))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_windows_gave_a_script_is_the_same_language() {
        for (a, b) in [("zh-CN", "zh-Hans-CN"), ("ZH-HANT-TW", "zh-tw"), ("pt-BR", "pt-br")] {
            assert!(same_language_tag(a, b), "({a} and {b}): expected the same language");
        }
        for (a, b) in [("sr-Latn-RS", "sr-Cyrl-RS"), ("zh-CN", "zh-TW"), ("en-US", "en-GB")] {
            assert!(!same_language_tag(a, b), "({a} and {b}): expected different languages");
        }
    }

    const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";
    const US_INTERNATIONAL: &str = "0416:00020409";
    const JAPANESE_IME: &str =
        "0411:{03B5835F-F03C-411B-9CE2-AA23E1171E36}{A76C93D9-5523-4E90-AAFA-4DB112F9AC76}";

    fn portuguese() -> Language {
        Language { tag: "pt-BR".into(), keyboards: vec![US_INTERNATIONAL.into()] }
    }

    fn kept_user() -> UserRegion {
        UserRegion {
            sid: SID.into(),
            languages: vec![portuguese(), Language { tag: "en-US".into(), keyboards: vec![] }],
            default_keyboard: Some(US_INTERNATIONAL.into()),
            display_language: Some("en-US".into()),
            format: Some("pt-BR".into()),
            location: Some(32),
        }
    }

    #[test]
    fn tags_are_letters_then_short_parts_after_hyphens() {
        for good in ["pt-BR", "en", "sr-Latn-RS", "zh-Hant-TW", "es-419"] {
            assert_eq!(validate_tag("tag", good), Ok(()), "(tag {good:?}): expected it accepted");
        }
        for bad in ["", "p", "pt_BR", "pt-", "-BR", "pt-BR'; Remove-Item", "1a-BR", "a-b-c-d-e-f"] {
            let error = validate_tag("tag", bad).expect_err(bad);
            assert_eq!(
                error.received, bad,
                "(rejected tag {bad:?}): expected the error to carry the tag | received: {error}"
            );
        }
    }

    #[test]
    fn tips_are_a_language_id_and_a_layout_or_an_input_methods_guids() {
        for good in [US_INTERNATIONAL, "0409:00000409", JAPANESE_IME, "0416:d0010416"] {
            assert_eq!(validate_tip("tip", good), Ok(()), "(tip {good:?}): expected it accepted");
        }
        for bad in [
            "",
            "0416",
            "0416:0002040",
            "416:00020409",
            "0416:00020409'",
            "0411:{03B5835F-F03C-411B-9CE2-AA23E1171E36}",
            "0411:{x}{y}",
        ] {
            let refused = validate_tip("tip", bad).map_err(|error| error.field);
            assert_eq!(refused, Err("tip".to_owned()), "(tip {bad:?}): expected a refusal of tip");
        }
    }

    #[test]
    fn sids_are_numbers_after_s_1() {
        assert_eq!(validate_sid(SID), Ok(()), "(sid {SID}): expected it accepted");
        for bad in ["", "S-1-", "S-1-5-x", "s-1-5-18", "S-1-5--18", "HKLM"] {
            let refused = validate_sid(bad).map_err(|error| error.field);
            assert_eq!(
                refused,
                Err("user.sid".to_owned()),
                "(sid {bad:?}): expected a refusal of user.sid"
            );
        }
    }

    #[test]
    fn time_zone_ids_are_key_names() {
        assert_eq!(
            validate_time_zone("E. South America Standard Time"),
            Ok(()),
            "(time zone): expected a registry key name accepted"
        );
        for bad in ["", "  ", r"..\Other", "a\nb", &"x".repeat(TIME_ZONE_ID_MAX + 1)] {
            let refused = validate_time_zone(bad).map_err(|error| error.field);
            assert_eq!(
                refused,
                Err("time-zone".to_owned()),
                "(time zone {bad:?}): expected a refusal of time-zone"
            );
        }
    }

    #[test]
    fn a_config_names_the_field_it_rejects() {
        let with_user = |user: UserRegion| RegionConfig { users: vec![user], ..Default::default() };
        let cases = [
            (
                RegionConfig {
                    time_zone: Some("UTC".into()),
                    auto_time_zone: Some(true),
                    ..Default::default()
                },
                "time-zone",
            ),
            (with_user(UserRegion { sid: "nobody".into(), ..kept_user() }), "user.sid"),
            (with_user(UserRegion { format: Some("pt_BR".into()), ..kept_user() }), "format"),
            (with_user(UserRegion { location: Some(0), ..kept_user() }), "location"),
            (
                with_user(UserRegion {
                    default_keyboard: Some("0409:00000409".into()),
                    ..kept_user()
                }),
                "default-keyboard",
            ),
            (
                with_user(UserRegion {
                    languages: vec![portuguese(), portuguese()],
                    ..kept_user()
                }),
                "language",
            ),
            (
                with_user(UserRegion {
                    languages: vec![Language {
                        tag: "pt-BR".into(),
                        keyboards: vec![US_INTERNATIONAL.into(), US_INTERNATIONAL.into()],
                    }],
                    ..kept_user()
                }),
                "language[pt-BR].keyboard",
            ),
            (
                RegionConfig {
                    users: vec![kept_user(), UserRegion { sid: SID.into(), ..Default::default() }],
                    ..Default::default()
                },
                "user.sid",
            ),
        ];
        for (config, field) in cases {
            let error = config.validate().expect_err(field);
            assert_eq!(
                error.field, field,
                "(rejected config): expected the error to name {field} | received: {error}"
            );
        }
        let fine = RegionConfig {
            enforce: true,
            sync_clock: true,
            time_zone: Some("E. South America Standard Time".into()),
            auto_time_zone: Some(false),
            auto_time: Some(true),
            users: vec![kept_user()],
        };
        assert_eq!(fine.validate(), Ok(()), "(complete config): expected it accepted");
    }

    #[test]
    fn a_default_keyboard_needs_languages_to_come_from() {
        let user = UserRegion {
            sid: SID.into(),
            default_keyboard: Some(US_INTERNATIONAL.into()),
            ..UserRegion::default()
        };
        assert_eq!(
            user.validate().unwrap_err().field,
            "default-keyboard",
            "(default keyboard with no languages): expected the error to name default-keyboard"
        );
    }

    #[test]
    fn a_default_keyboard_matches_its_language_whatever_the_case() {
        let user =
            UserRegion { default_keyboard: Some(US_INTERNATIONAL.to_lowercase()), ..kept_user() };
        assert_eq!(
            user.validate(),
            Ok(()),
            "(lower-case default keyboard): expected it to match its language"
        );
    }

    #[test]
    fn a_change_is_checked_before_it_reaches_windows() {
        let empty = RegionChange::Languages { languages: vec![], default_keyboard: None };
        assert_eq!(
            empty.validate().unwrap_err().field,
            "language",
            "(empty language list): expected the error to name language"
        );
        assert_eq!(
            RegionChange::Format("pt BR".into()).validate().unwrap_err().field,
            "format",
            "(format with a space): expected the error to name format"
        );
        assert_eq!(
            RegionChange::Location(0).validate().unwrap_err().field,
            "location",
            "(location 0): expected the error to name location"
        );
        assert_eq!(
            RegionChange::TimeZone(String::new()).validate().unwrap_err().field,
            "time-zone",
            "(empty time zone): expected the error to name time-zone"
        );
        assert_eq!(
            RegionChange::SyncNow.validate(),
            Ok(()),
            "(sync now): expected it accepted, as it carries no value"
        );
    }

    #[test]
    fn only_language_changes_are_per_user() {
        let per_user: Vec<bool> = [
            RegionChange::Enforce(true),
            RegionChange::SyncClock(true),
            RegionChange::SyncNow,
            RegionChange::TimeZone("UTC".into()),
            RegionChange::AutoTimeZone(true),
            RegionChange::AutoTime(true),
            RegionChange::Languages { languages: vec![portuguese()], default_keyboard: None },
            RegionChange::DisplayLanguage("en-US".into()),
            RegionChange::Format("pt-BR".into()),
            RegionChange::Location(32),
        ]
        .iter()
        .map(RegionChange::is_per_user)
        .collect();
        assert_eq!(
            per_user,
            [false, false, false, false, false, false, true, true, true, true],
            "(per-user changes): expected only languages, display language, format and location"
        );
    }

    #[test]
    fn a_user_is_found_whatever_the_case_of_the_sid_and_added_once() {
        let mut config = RegionConfig::default();
        config.user_mut(SID).format = Some("pt-BR".into());
        config.user_mut(&SID.to_lowercase()).location = Some(32);
        assert_eq!(config.users.len(), 1, "(users): expected one entry | received: {config:?}");
        let user = config.user(SID).unwrap();
        assert_eq!(
            (user.format.as_deref(), user.location),
            (Some("pt-BR"), Some(32)),
            "(user): expected both writes to land on the one entry"
        );
        assert!(!user.is_empty(), "(user with a format and a location): expected not empty");
        assert!(
            UserRegion { sid: SID.into(), ..UserRegion::default() }.is_empty(),
            "(user with only a SID): expected empty"
        );
    }

    #[test]
    fn a_keyboards_name_comes_from_its_layout() {
        let choices = RegionChoices {
            keyboards: vec![NamedChoice {
                id: "00020409".into(),
                name: "United States-International".into(),
            }],
            ..RegionChoices::default()
        };
        assert_eq!(
            choices.keyboard_name(US_INTERNATIONAL),
            "United States-International",
            "(keyboard name): expected the name of the layout"
        );
        assert_eq!(
            choices.keyboard_name(JAPANESE_IME),
            JAPANESE_IME,
            "(keyboard name of an input method): expected the tip itself, as it has no layout"
        );
        assert_eq!(
            input_tip(0x0416, "00020409"),
            US_INTERNATIONAL,
            "(input tip): expected the language ID and the layout joined by a colon"
        );
        assert_eq!(
            input_tip(0x0411, "e0200411"),
            "0411:E0200411",
            "(input tip): expected the layout in upper case"
        );
    }

    #[test]
    fn the_config_round_trips_through_toml_and_the_wire() {
        let config = RegionConfig {
            enforce: true,
            sync_clock: true,
            time_zone: Some("E. South America Standard Time".into()),
            auto_time_zone: Some(false),
            auto_time: Some(true),
            users: vec![kept_user()],
        };
        let text = toml::to_string(&config).unwrap();
        assert!(
            text.contains("[[user]]") && text.contains("[[user.language]]"),
            "(toml): expected the user and language tables | received: {text}"
        );
        assert_eq!(
            toml::from_str::<RegionConfig>(&text).unwrap(),
            config,
            "(toml): expected the config read back unchanged"
        );
        let wire = postcard::to_stdvec(&config).unwrap();
        assert_eq!(
            postcard::from_bytes::<RegionConfig>(&wire).unwrap(),
            config,
            "(wire): expected the config read back unchanged"
        );
    }
}
