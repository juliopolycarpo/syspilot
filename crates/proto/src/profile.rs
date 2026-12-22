//! Profile schema: everything the user has configured.
//!
//! The profile is stored as TOML under `%ProgramData%` (readable by
//! administrators only) and travels over IPC as `postcard`. The UI never
//! reads the file; it asks the service.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::action::{Action, Trigger, declared_or_default_triggers, validate_triggers};
use crate::invalid::InvalidField;
use crate::mmagent::MmAgentConfig;
use crate::power::PowerConfig;
use crate::region::RegionConfig;
use crate::tuning::{MAX_TUNING_DEVICES, MAX_TUNING_VALUES, TuningSetting, is_tuning_key};

/// Current profile schema version.
pub const PROFILE_SCHEMA: u32 = 1;
/// Prefix every custom action ID must carry, so custom IDs can never
/// collide with catalog IDs.
pub const CUSTOM_ID_PREFIX: &str = "custom.";
/// Most characters (not bytes) a custom action title may have.
pub const CUSTOM_TITLE_MAX: usize = 120;
/// Most points a fan curve may have.
pub const MAX_CURVE_POINTS: usize = 16;
/// Hottest temperature, in °C, a fan curve may have a point at. It is the top
/// of the range the fan engine accepts for a reading or a point; the hardware
/// crate has a test that keeps the two equal.
pub const MAX_CURVE_TEMPERATURE_C: u8 = 125;

/// The complete user configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Profile {
    /// Schema version, [`PROFILE_SCHEMA`].
    pub schema: u32,
    /// IDs of the catalog tweaks that are enforced.
    #[serde(default)]
    pub enabled: Vec<String>,
    /// How SysPilot keeps itself up to date.
    #[serde(default)]
    pub updates: UpdateMode,
    /// The choice kept for an enforced tweak that offers several, by tweak
    /// ID. An ID that isn't here keeps the tweak's default choice.
    #[serde(default)]
    pub choices: BTreeMap<String, String>,
    /// User-defined actions.
    #[serde(default)]
    pub custom: Vec<CustomAction>,
    /// Sensor logging settings.
    #[serde(default)]
    pub logging: LoggingConfig,
    /// Fan curves, one per controlled channel.
    #[serde(default, rename = "fan")]
    pub fans: Vec<FanCurve>,
    /// Hardware tuning, one setting per device.
    #[serde(default)]
    pub tuning: Vec<TuningSetting>,
    /// Power plans and settings.
    #[serde(default)]
    pub power: PowerConfig,
    /// Memory management (`MMAgent`) settings.
    #[serde(default)]
    pub mmagent: MmAgentConfig,
    /// The time zone, the clock and the users' languages.
    #[serde(default)]
    pub region: RegionConfig,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            schema: PROFILE_SCHEMA,
            enabled: Vec::new(),
            updates: UpdateMode::default(),
            choices: BTreeMap::new(),
            custom: Vec::new(),
            logging: LoggingConfig::default(),
            fans: Vec::new(),
            tuning: Vec::new(),
            power: PowerConfig::default(),
            mmagent: MmAgentConfig::default(),
            region: RegionConfig::default(),
        }
    }
}

/// How SysPilot keeps itself up to date. A machine-wide choice: the service
/// is what looks for a new version and installs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateMode {
    /// Never look for a new version and never mention one.
    Off,
    /// Look once a day and say when there is a new version. Installing it is
    /// the user's decision.
    #[default]
    Notify,
    /// Look once a day and install a new version without asking, while the
    /// app is closed.
    Automatic,
}

impl UpdateMode {
    /// Every mode, in display order.
    pub const ALL: [Self; 3] = [Self::Off, Self::Notify, Self::Automatic];

    /// The name used in the profile and on the command line.
    pub fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notify => "notify",
            Self::Automatic => "automatic",
        }
    }

    /// The mode with this key.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.key() == key)
    }
}

/// A user-defined enforced action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct CustomAction {
    /// Identifier starting with [`CUSTOM_ID_PREFIX`].
    pub id: String,
    /// Name shown in the UI.
    pub title: String,
    /// Whether the action is currently enforced.
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// What to enforce.
    pub action: Action,
    /// When to re-evaluate. Empty means the defaults for the action.
    #[serde(default)]
    pub triggers: Vec<Trigger>,
}

fn enabled_by_default() -> bool {
    true
}

impl CustomAction {
    /// The declared triggers, or the defaults for the action.
    pub fn effective_triggers(&self) -> Vec<Trigger> {
        declared_or_default_triggers(&self.triggers, Some(&self.action))
    }
}

/// Sensor logging settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct LoggingConfig {
    /// Whether sensor values are recorded.
    pub enabled: bool,
    /// Seconds between recorded rows.
    pub interval_secs: u32,
    /// Sensor keys to record. Empty records every sensor.
    pub sensors: Vec<String>,
    /// File size at which the log rotates, in kibibytes.
    pub max_file_kib: u32,
    /// Rotated files kept before the oldest is deleted.
    pub keep_files: u32,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 5,
            sensors: Vec::new(),
            max_file_kib: 8192,
            keep_files: 5,
        }
    }
}

/// One point of a fan curve: temperature in °C, then duty in percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurvePoint(pub u8, pub u8);

impl CurvePoint {
    /// Temperature in degrees Celsius.
    pub fn temp_c(self) -> u8 {
        self.0
    }

    /// Fan duty in percent.
    pub fn duty_pct(self) -> u8 {
        self.1
    }
}

/// A temperature-driven curve for one fan channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FanCurve {
    /// The fan channel, named by the key of its duty sensor, e.g.
    /// `board.pwm2`. The board catalog lists the channels of a board.
    pub channel: String,
    /// Whether the curve is active. An inactive curve leaves the channel
    /// under BIOS control.
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// Keys of the temperature sensors that drive the curve; the hottest
    /// one wins.
    pub sources: Vec<String>,
    /// Curve points with strictly increasing temperatures.
    pub points: Vec<CurvePoint>,
    /// Degrees the temperature must fall before the duty is lowered.
    #[serde(default = "default_hysteresis")]
    pub hysteresis_c: u8,
    /// Duty the fan never goes below, in percent.
    #[serde(default = "default_min_duty")]
    pub min_duty_pct: u8,
    /// Largest duty change per second, in percentage points.
    #[serde(default = "default_ramp")]
    pub ramp_pct_per_sec: u8,
}

fn default_hysteresis() -> u8 {
    3
}

fn default_min_duty() -> u8 {
    20
}

fn default_ramp() -> u8 {
    10
}

/// Why a profile was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileError {
    /// Not valid TOML, or the document does not match the schema.
    Syntax(String),
    /// Written by an incompatible version.
    Schema {
        /// The schema version found in the document.
        received: u32,
    },
    /// A field holds an unacceptable value.
    Invalid {
        /// Where: e.g. `custom[custom.x].id` or `fan[cpu].points`.
        location: String,
        /// What a valid value looks like.
        expected: &'static str,
        /// The rejected value.
        received: String,
    },
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(message) => write!(f, "(profile): {message}"),
            Self::Schema { received } => {
                write!(f, "(profile.schema): expected {PROFILE_SCHEMA} | received: {received}")
            }
            Self::Invalid { location, expected, received } => {
                write!(f, "(profile.{location}): expected {expected} | received: {received:?}")
            }
        }
    }
}

impl std::error::Error for ProfileError {}

fn invalid(location: String, expected: &'static str, received: impl ToString) -> ProfileError {
    ProfileError::Invalid { location, expected, received: received.to_string() }
}

/// Where the first key of `written` is that `known` doesn't have, e.g.
/// `fan[0].chanel`.
fn unknown_key(written: &toml::Table, known: &toml::Table) -> Option<String> {
    written.iter().find_map(|(key, value)| match known.get(key) {
        None => Some(key.clone()),
        Some(known) => unknown_key_below(value, known).map(|below| format!("{key}{below}")),
    })
}

/// [`unknown_key`] inside one value, as the rest of its location: `.key` in a
/// table, `[0].key` in a list.
fn unknown_key_below(written: &toml::Value, known: &toml::Value) -> Option<String> {
    match (written, known) {
        (toml::Value::Table(written), toml::Value::Table(known)) => {
            unknown_key(written, known).map(|key| format!(".{key}"))
        }
        (toml::Value::Array(written), toml::Value::Array(known)) => {
            written.iter().zip(known).enumerate().find_map(|(index, (written, known))| {
                unknown_key_below(written, known).map(|below| format!("[{index}]{below}"))
            })
        }
        _ => None,
    }
}

/// `error` as a profile error at `location`, the section it was found in.
fn from_field(location: &str, error: InvalidField) -> ProfileError {
    ProfileError::Invalid {
        location: format!("{location}.{}", error.field),
        expected: error.expected,
        received: error.received,
    }
}

impl Profile {
    /// The choice named for the tweak `id`, `None` for its default.
    pub fn choice(&self, id: &str) -> Option<&str> {
        self.choices.get(id).map(String::as_str)
    }

    /// Parses and validates a profile document.
    pub fn parse(text: &str) -> Result<Self, ProfileError> {
        // Check the schema version before the full shape, so a profile from
        // a newer version reports "wrong schema" instead of an unknown field.
        #[derive(Deserialize)]
        struct SchemaOnly {
            schema: u32,
        }
        let SchemaOnly { schema } =
            toml::from_str(text).map_err(|error| ProfileError::Syntax(error.to_string()))?;
        if schema != PROFILE_SCHEMA {
            return Err(ProfileError::Schema { received: schema });
        }
        let profile: Self =
            toml::from_str(text).map_err(|error| ProfileError::Syntax(error.to_string()))?;
        profile.validate()?;
        Ok(profile)
    }

    /// Parses and validates a document a person wrote. A key SysPilot doesn't
    /// know is refused: dropped as [`Self::parse`] drops it, a misspelt
    /// `enabled` would turn everything off (#642). The service reads its own
    /// saved profile with [`Self::parse`], since a newer version may have
    /// written it.
    pub fn parse_written(text: &str) -> Result<Self, ProfileError> {
        let profile = Self::parse(text)?;
        let syntax = |error: &dyn fmt::Display| ProfileError::Syntax(error.to_string());
        let written: toml::Table = toml::from_str(text).map_err(|error| syntax(&error))?;
        // Every field of the profile is written, so a key that isn't here is
        // one that parsing dropped.
        let known = toml::Table::try_from(&profile).map_err(|error| syntax(&error))?;
        match unknown_key(&written, &known) {
            None => Ok(profile),
            Some(key) => {
                let received = key.rsplit('.').next().unwrap_or_default().to_owned();
                Err(invalid(key, "a key SysPilot knows", received))
            }
        }
    }

    /// Renders the profile as a TOML document.
    pub fn to_toml(&self) -> String {
        // Serialisation only fails for types TOML cannot represent, and the
        // round-trip test covers every profile type.
        toml::to_string(self).unwrap_or_default()
    }

    /// Checks every field. The service validates every profile it receives,
    /// whatever the source.
    pub fn validate(&self) -> Result<(), ProfileError> {
        if self.schema != PROFILE_SCHEMA {
            return Err(ProfileError::Schema { received: self.schema });
        }
        let mut seen = HashSet::new();
        for id in &self.enabled {
            if id.is_empty() || id.starts_with(CUSTOM_ID_PREFIX) {
                return Err(invalid("enabled".into(), "catalog tweak ids", id));
            }
            if !seen.insert(id.as_str()) {
                return Err(invalid("enabled".into(), "each id at most once", id));
            }
        }
        if let Some(id) = self.choices.keys().find(|id| !seen.contains(id.as_str())) {
            return Err(invalid("choices".into(), "ids that are in enabled", id));
        }
        let mut seen = HashSet::new();
        for custom in &self.custom {
            custom.validate()?;
            if !seen.insert(custom.id.as_str()) {
                return Err(invalid("custom".into(), "unique ids", &custom.id));
            }
        }
        self.logging.validate()?;
        let mut seen = HashSet::new();
        for fan in &self.fans {
            fan.validate()?;
            if !seen.insert(fan.channel.as_str()) {
                return Err(invalid("fan".into(), "one curve per channel", &fan.channel));
            }
        }
        validate_tuning(&self.tuning)?;
        self.power.validate().map_err(|error| from_field("power", error))?;
        self.mmagent.validate().map_err(|error| from_field("mmagent", error))?;
        self.region.validate().map_err(|error| from_field("region", error))
    }
}

/// Checks the tuning settings of a profile: their shape only. Whether a
/// device exists and a value is in its range is known to the device alone;
/// the service and the tuner check that against what the device reports.
pub fn validate_tuning(settings: &[TuningSetting]) -> Result<(), ProfileError> {
    // The messages below spell the limits out; changing one breaks the build
    // here instead of leaving the message wrong.
    const _: () = assert!(MAX_TUNING_DEVICES == 16 && MAX_TUNING_VALUES == 64);
    if settings.len() > MAX_TUNING_DEVICES {
        return Err(invalid("tuning".into(), "at most 16 devices", settings.len()));
    }
    let mut seen = HashSet::new();
    for setting in settings {
        if !is_tuning_key(&setting.device) {
            return Err(invalid(
                "tuning.device".into(),
                "a device key like gpu.amd-699f.bus-3",
                &setting.device,
            ));
        }
        if !seen.insert(setting.device.as_str()) {
            return Err(invalid("tuning".into(), "one setting per device", &setting.device));
        }
        let location = format!("tuning[{}].values", setting.device);
        if setting.values.len() > MAX_TUNING_VALUES {
            return Err(invalid(location, "at most 64 values", setting.values.len()));
        }
        if let Some(key) = setting.values.keys().find(|key| !is_tuning_key(key)) {
            return Err(invalid(location, "control keys like power-limit", key));
        }
    }
    Ok(())
}

impl CustomAction {
    /// Checks the ID shape, the title and the action itself.
    pub fn validate(&self) -> Result<(), ProfileError> {
        let location = format!("custom[{}]", self.id);
        let slug = self.id.strip_prefix(CUSTOM_ID_PREFIX).unwrap_or_default();
        let slug_ok = !slug.is_empty()
            && self.id.len() <= 80
            && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !slug_ok {
            return Err(invalid(format!("{location}.id"), "custom.<lowercase-slug>", &self.id));
        }
        if self.title.trim().is_empty() || self.title.chars().count() > CUSTOM_TITLE_MAX {
            // `expected` is `&'static str`; a test keeps it in step with the constant.
            return Err(invalid(format!("{location}.title"), "1..=120 characters", &self.title));
        }
        self.action.validate().map_err(|error| from_field(&location, error))?;
        validate_triggers(&self.triggers).map_err(|error| from_field(&location, error))
    }
}

impl LoggingConfig {
    /// Checks the numeric bounds.
    pub fn validate(&self) -> Result<(), ProfileError> {
        if !(1..=3600).contains(&self.interval_secs) {
            return Err(invalid(
                "logging.interval-secs".into(),
                "1..=3600 seconds",
                self.interval_secs,
            ));
        }
        if !(64..=1_048_576).contains(&self.max_file_kib) {
            return Err(invalid("logging.max-file-kib".into(), "64..=1048576", self.max_file_kib));
        }
        if !(1..=100).contains(&self.keep_files) {
            return Err(invalid("logging.keep-files".into(), "1..=100", self.keep_files));
        }
        Ok(())
    }
}

/// Prefix of a fan channel key: the key of the duty sensor, `board.pwm<N>`.
pub const FAN_CHANNEL_PREFIX: &str = "board.pwm";

impl FanCurve {
    /// The chip's duty output the channel names (`board.pwm2` is output 2),
    /// or `None` when the key does not have that shape. One output has one
    /// spelling: `board.pwm02` is refused, because it would name output 2
    /// under a second key and the fan controller, which names a channel by its
    /// output, would see output 2 twice.
    pub fn pwm_output(&self) -> Option<u8> {
        let digits = self.channel.strip_prefix(FAN_CHANNEL_PREFIX)?;
        // Digits only: `+2` and ` 2` parse as numbers but are not keys. No
        // leading zero either (which also rules out output 0).
        if digits.is_empty()
            || digits.starts_with('0')
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        digits.parse().ok()
    }

    /// Checks that the curve is well formed and can never stop a fan.
    pub fn validate(&self) -> Result<(), ProfileError> {
        let location = |field: &str| format!("fan[{}].{field}", self.channel);
        if self.pwm_output().is_none() {
            return Err(invalid(
                "fan.channel".into(),
                "a channel key like board.pwm2 (no leading zeros)",
                &self.channel,
            ));
        }
        if self.sources.is_empty() || self.sources.iter().any(|source| source.trim().is_empty()) {
            return Err(invalid(location("sources"), "at least one sensor key", "none"));
        }
        // The engine builds the source with `maximum_of`, which refuses a
        // sensor listed twice: a curve that does would never be followed.
        if let Some((index, source)) = self
            .sources
            .iter()
            .enumerate()
            .find(|(index, source)| self.sources[..*index].contains(source))
        {
            return Err(invalid(
                location("sources"),
                "each sensor listed once",
                format!("{source} again at position {}", index + 1),
            ));
        }
        if !(2..=MAX_CURVE_POINTS).contains(&self.points.len()) {
            return Err(invalid(location("points"), "2..=16 points", self.points.len()));
        }
        if let Some(pair) = self.points.windows(2).find(|pair| pair[0].temp_c() >= pair[1].temp_c())
        {
            return Err(invalid(
                location("points"),
                "strictly increasing temperatures",
                format!("{} then {}", pair[0].temp_c(), pair[1].temp_c()),
            ));
        }
        // The engine refuses a point past its plausible range (a reading
        // above it is a failed read), so such a curve would never be followed.
        const _: () = assert!(MAX_CURVE_TEMPERATURE_C == 125);
        if let Some(point) =
            self.points.iter().find(|point| point.temp_c() > MAX_CURVE_TEMPERATURE_C)
        {
            return Err(invalid(
                location("points"),
                "temperatures of 125 °C or less",
                point.temp_c(),
            ));
        }
        if let Some(point) = self.points.iter().find(|point| point.duty_pct() > 100) {
            return Err(invalid(location("points"), "duty 0..=100", point.duty_pct()));
        }
        // A fan that slows down as the machine heats up is a mistake, and the
        // engine refuses the curve.
        if let Some(pair) =
            self.points.windows(2).find(|pair| pair[1].duty_pct() < pair[0].duty_pct())
        {
            return Err(invalid(
                location("points"),
                "duty that never decreases as the temperature rises",
                format!("{} % then {} %", pair[0].duty_pct(), pair[1].duty_pct()),
            ));
        }
        // The hottest point must reach full speed, so a curve can never cap
        // cooling below what the hardware can deliver.
        let last = self.points[self.points.len() - 1];
        if last.duty_pct() != 100 {
            return Err(invalid(location("points"), "last point at 100% duty", last.duty_pct()));
        }
        if self.min_duty_pct > 100 {
            return Err(invalid(location("min-duty-pct"), "0..=100", self.min_duty_pct));
        }
        if self.hysteresis_c > 20 {
            return Err(invalid(location("hysteresis-c"), "0..=20", self.hysteresis_c));
        }
        if self.ramp_pct_per_sec == 0 {
            return Err(invalid(location("ramp-pct-per-sec"), "1..=255", 0));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
schema = 1
enabled = ["privacy.advertising-id", "performance.game-mode"]

[[custom]]
id = "custom.keep-scratch-value"
title = "Keep the scratch value"
triggers = ["boot", "change", { interval = 3600 }]
action = { registry = { scope = "machine", key = 'SOFTWARE\SysPilot-Test', name = "Value", data = { dword = 1 } } }

[[custom]]
id = "custom.flush-dns"
title = "Flush DNS at logon"
enabled = false
action = { command = { apply = { program = '%SystemRoot%\System32\ipconfig.exe', args = ["/flushdns"] }, run-as = "system", timeout-secs = 30 } }

[logging]
enabled = true
interval-secs = 10
sensors = ["cpu.package.temp"]

[[fan]]
channel = "board.pwm2"
sources = ["cpu.package.temp", "gpu0.temp"]
points = [[40, 30], [60, 50], [80, 100]]

[[tuning]]
device = "gpu.amd-699f.bus-3"

[tuning.values]
power-limit = -20
core-p7-voltage = 1000
"#;

    #[test]
    fn a_choice_round_trips_and_needs_its_tweak_enabled() {
        let id = "privacy.advertising-id";
        let mut profile = Profile::parse(SAMPLE).unwrap();
        assert_eq!(profile.choice(id), None, "(profile without choices)");
        profile.choices.insert(id.into(), "weekly".into());
        let again = Profile::parse(&profile.to_toml()).unwrap();
        assert_eq!((again.choice(id), &again), (Some("weekly"), &profile));
        profile.enabled.retain(|enabled| enabled != id);
        assert_eq!(invalid_location(&profile), "choices");
    }

    fn invalid_location(profile: &Profile) -> String {
        match profile.validate() {
            Err(ProfileError::Invalid { location, .. }) => location,
            other => panic!("expected an invalid field | received: {other:?}"),
        }
    }

    #[test]
    fn sample_profile_round_trips_through_toml_and_postcard() {
        let profile = Profile::parse(SAMPLE).unwrap();
        assert_eq!(profile.enabled.len(), 2);
        assert!(!profile.custom[1].enabled);
        assert_eq!(profile.logging.max_file_kib, 8192, "unset logging fields take defaults");
        assert_eq!(profile.fans[0].min_duty_pct, 20);
        assert!(profile.tuning[0].enabled, "a tuning setting is in effect unless it says not");
        assert_eq!(profile.tuning[0].values["power-limit"], -20);

        assert_eq!(Profile::parse(&profile.to_toml()).unwrap(), profile);
        let wire = postcard::to_stdvec(&profile).unwrap();
        assert_eq!(postcard::from_bytes::<Profile>(&wire).unwrap(), profile);
    }

    /// Notepad and Windows PowerShell 5.1 (`Set-Content -Encoding utf8`)
    /// start a UTF-8 file with a byte order mark; `apply <file>` reads it
    /// as the same profile.
    #[test]
    fn a_profile_that_starts_with_a_byte_order_mark_reads_as_without_one() {
        let expected = Profile::parse(SAMPLE).unwrap();
        let marked = format!("\u{feff}{SAMPLE}");
        let received = Profile::parse(&marked);
        assert!(
            received.as_ref() == Ok(&expected),
            "(profile with a byte order mark): expected the sample profile | received: {received:?}"
        );
    }

    /// Issue #642: `apply` dropped a key it didn't know, so a misspelt
    /// `enabled` turned every setting off.
    #[test]
    fn a_written_profile_with_a_key_nobody_knows_is_refused_by_its_place() {
        let written = Profile::parse_written(SAMPLE);
        assert!(
            written.as_ref() == Ok(&Profile::parse(SAMPLE).unwrap()),
            "(sample profile): expected it as `parse` reads it | received: {written:?}"
        );
        for (text, location) in [
            ("enabeld = [\"privacy.advertising-id\"]", "enabeld"),
            ("[logging]\nmax-file-kb = 1", "logging.max-file-kb"),
            (
                "[[fan]]\nchannel = \"board.pwm2\"\nsources = [\"cpu.package.temp\"]\n\
                 points = [[40, 30], [80, 100]]\nmin-duty = 40",
                "fan[0].min-duty",
            ),
        ] {
            let text = format!("schema = 1\n{text}");
            assert!(
                Profile::parse(&text).is_ok(),
                "({location}): expected the lenient parse to take it, as the service's load does"
            );
            let refused = Profile::parse_written(&text);
            assert!(
                matches!(&refused, Err(ProfileError::Invalid { location: at, .. }) if at == location),
                "({location}): expected a refusal that names it | received: {refused:?}"
            );
        }
    }

    #[test]
    fn default_profile_is_valid_and_round_trips() {
        let profile = Profile::default();
        profile.validate().unwrap();
        assert_eq!(Profile::parse(&profile.to_toml()).unwrap(), profile);
    }

    #[test]
    fn updates_default_to_telling_and_every_mode_has_a_key() {
        assert_eq!(Profile::parse(SAMPLE).unwrap().updates, UpdateMode::Notify);
        let chosen = Profile::parse("schema = 1\nupdates = \"automatic\"").unwrap();
        assert_eq!(chosen.updates, UpdateMode::Automatic);
        assert_eq!(Profile::parse(&chosen.to_toml()).unwrap(), chosen);
        for mode in UpdateMode::ALL {
            assert_eq!(UpdateMode::from_key(mode.key()), Some(mode));
        }
        assert_eq!(UpdateMode::from_key("sometimes"), None);
        let unknown = Profile::parse("schema = 1\nupdates = \"sometimes\"").unwrap_err();
        assert!(matches!(unknown, ProfileError::Syntax(_)), "{unknown}");
    }

    #[test]
    fn newer_schema_is_reported_as_such() {
        let error = Profile::parse("schema = 2\nfuture-field = true").unwrap_err();
        assert_eq!(error, ProfileError::Schema { received: 2 });
        assert_eq!(error.to_string(), "(profile.schema): expected 1 | received: 2");
    }

    #[test]
    fn syntax_error_is_reported() {
        assert!(matches!(Profile::parse("schema = "), Err(ProfileError::Syntax(_))));
    }

    #[test]
    fn duplicate_enabled_id_is_rejected() {
        let profile = Profile { enabled: vec!["a.b".into(), "a.b".into()], ..Profile::default() };
        assert_eq!(invalid_location(&profile), "enabled");
    }

    #[test]
    fn custom_id_must_carry_the_prefix() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        profile.custom[0].id = "privacy.fake".into();
        assert_eq!(invalid_location(&profile), "custom[privacy.fake].id");
    }

    #[test]
    fn the_history_id_of_the_power_settings_is_never_a_custom_action_id() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        profile.custom[0].id = crate::message::POWER_HISTORY_ID.into();
        assert_eq!(
            invalid_location(&profile),
            format!("custom[{}].id", crate::message::POWER_HISTORY_ID),
            "(custom action id): expected it refused as an ID"
        );
    }

    #[test]
    fn the_history_id_of_a_tuned_device_is_never_a_custom_action_id() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        let id = crate::message::tuning_history_id("gpu.amd-699f.bus-3");
        profile.custom[0].id.clone_from(&id);
        assert_eq!(
            invalid_location(&profile),
            format!("custom[{id}].id"),
            "(custom action id {id:?}): expected it refused as an ID"
        );
    }

    #[test]
    fn custom_title_limit_counts_characters_not_bytes() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        // 120 three-byte characters: 360 bytes, still within the limit.
        profile.custom[0].title = "日".repeat(CUSTOM_TITLE_MAX);
        assert_eq!(
            profile.validate(),
            Ok(()),
            "(title of 120 characters, 360 bytes): expected valid"
        );
        profile.custom[0].title.push('日');
        match profile.validate() {
            Err(ProfileError::Invalid { location, expected, .. })
                if location.ends_with(".title")
                    && expected == format!("1..={CUSTOM_TITLE_MAX} characters") => {}
            other => panic!(
                "(title of 121 characters): expected a .title error naming \
                 1..={CUSTOM_TITLE_MAX} characters | received: {other:?}"
            ),
        }
    }

    #[test]
    fn custom_action_error_names_the_field() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        let Action::Command(command) = &mut profile.custom[1].action else {
            panic!("fixture changed: custom[1] is no longer a command");
        };
        command.apply.program = "ipconfig".into();
        let error = profile.validate().unwrap_err();
        assert_eq!(
            error.to_string(),
            "(profile.custom[custom.flush-dns].command.apply.program): expected an absolute path \
             such as C:\\Tools\\x.exe or %SystemRoot%\\System32\\x.exe | received: \"ipconfig\""
        );
    }

    #[test]
    fn power_and_region_errors_name_their_section_and_field() {
        let mut power = Profile::default();
        power.power.plugged_in_plan = Some("{ABC}".into());
        assert_eq!(
            power.validate().unwrap_err().to_string(),
            r#"(profile.power.plugged-in-plan): expected a lower-case plan GUID | received: "{ABC}""#,
            "(power section): expected the section before the field"
        );
        let mut region = Profile::default();
        region.region.time_zone = Some(r"Mars\Olympus".into());
        assert_eq!(
            region.validate().unwrap_err().to_string(),
            "(profile.region.time-zone): expected a time zone ID of 1 to 128 characters without \
             backslashes | received: \"Mars\\\\Olympus\"",
            "(region section): expected the section before the field"
        );
    }

    #[test]
    fn logging_interval_is_bounded() {
        let mut profile = Profile::default();
        profile.logging.interval_secs = 0;
        assert_eq!(invalid_location(&profile), "logging.interval-secs");
    }

    #[test]
    fn fan_curve_temperatures_must_increase() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        profile.fans[0].points = vec![CurvePoint(60, 30), CurvePoint(60, 100)];
        let error = profile.validate().unwrap_err();
        assert_eq!(
            error.to_string(),
            "(profile.fan[board.pwm2].points): expected strictly increasing temperatures | \
             received: \"60 then 60\""
        );
    }

    #[test]
    fn fan_curve_must_reach_full_speed() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        profile.fans[0].points = vec![CurvePoint(40, 30), CurvePoint(80, 90)];
        assert_eq!(invalid_location(&profile), "fan[board.pwm2].points");
    }

    /// The sample profile with `change` applied to its curve.
    fn sample_with_curve(change: impl FnOnce(&mut FanCurve)) -> Profile {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        change(&mut profile.fans[0]);
        profile
    }

    /// The sample profile's curve with `change` applied, validated.
    fn validated_curve(change: impl FnOnce(&mut FanCurve)) -> Result<(), ProfileError> {
        sample_with_curve(change).validate()
    }

    #[test]
    fn a_curve_point_above_the_engines_hottest_temperature_is_refused() {
        // 125 is the engine's plausible maximum and still valid.
        validated_curve(|curve| curve.points = vec![CurvePoint(40, 30), CurvePoint(125, 100)])
            .unwrap();
        let error =
            validated_curve(|curve| curve.points = vec![CurvePoint(40, 30), CurvePoint(126, 100)])
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            "(profile.fan[board.pwm2].points): expected temperatures of 125 °C or less | \
             received: \"126\""
        );
        let error =
            validated_curve(|curve| curve.points = vec![CurvePoint(40, 30), CurvePoint(255, 100)])
                .unwrap_err();
        assert!(error.to_string().contains("received: \"255\""), "{error}");
    }

    #[test]
    fn a_curve_whose_duty_goes_down_as_the_temperature_rises_is_refused() {
        let error = validated_curve(|curve| {
            curve.points = vec![CurvePoint(40, 60), CurvePoint(60, 30), CurvePoint(80, 100)];
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "(profile.fan[board.pwm2].points): expected duty that never decreases as the \
             temperature rises | received: \"60 % then 30 %\""
        );
        // A flat stretch is fine.
        validated_curve(|curve| {
            curve.points = vec![CurvePoint(40, 60), CurvePoint(60, 60), CurvePoint(80, 100)];
        })
        .unwrap();
    }

    #[test]
    fn a_curve_that_lists_a_sensor_twice_is_refused() {
        let error =
            validated_curve(|curve| curve.sources = vec!["cpu".into(), "cpu".into()]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "(profile.fan[board.pwm2].sources): expected each sensor listed once | \
             received: \"cpu again at position 2\""
        );
        validated_curve(|curve| curve.sources = vec!["cpu".into(), "gpu0.temp".into()]).unwrap();
    }

    #[test]
    fn one_curve_per_channel() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        profile.fans.push(profile.fans[0].clone());
        assert_eq!(invalid_location(&profile), "fan");
    }

    #[test]
    fn a_channel_key_names_a_duty_output() {
        let curve = |channel: &str| FanCurve {
            channel: channel.into(),
            ..Profile::parse(SAMPLE).unwrap().fans.remove(0)
        };
        assert_eq!(curve("board.pwm2").pwm_output(), Some(2));
        assert_eq!(curve("board.pwm12").pwm_output(), Some(12));
        for bad in [
            "",
            "board.pwm",
            "board.pwm0",
            "board.pwm00",
            "board.pwm02",
            "board.pwm+2",
            "board.fan2",
            "nct6779.fan2",
            "board.pwm2 ",
        ] {
            assert_eq!(
                curve(bad).pwm_output(),
                None,
                "(fan channel): expected {bad:?} to be refused"
            );
        }
        let mut profile = Profile::parse(SAMPLE).unwrap();
        profile.fans[0].channel = "nct6779.fan2".into();
        assert_eq!(
            profile.validate().unwrap_err().to_string(),
            "(profile.fan.channel): expected a channel key like board.pwm2 (no leading zeros) | \
             received: \"nct6779.fan2\""
        );
    }

    #[test]
    fn two_spellings_of_one_output_are_refused_not_validated_as_two_curves() {
        // `board.pwm02` used to pass: it parses as output 2, so the controller
        // saw `pwm2` twice and the whole fan session failed to start.
        let mut profile = Profile::parse(SAMPLE).unwrap();
        let mut alias = profile.fans[0].clone();
        alias.channel = "board.pwm02".into();
        profile.fans.push(alias);
        assert_eq!(
            profile.validate().unwrap_err().to_string(),
            "(profile.fan.channel): expected a channel key like board.pwm2 (no leading zeros) | \
             received: \"board.pwm02\""
        );
        // The alias alone is refused too, not only beside its twin.
        profile.fans.remove(0);
        assert_eq!(invalid_location(&profile), "fan.channel");
        // Parsing a document refuses it the same way.
        let document = format!(
            "{SAMPLE}\n[[fan]]\nchannel = \"board.pwm02\"\nsources = [\"gpu0.temp\"]\npoints = [[40, 30], [80, 100]]\n"
        );
        match Profile::parse(&document) {
            Err(ProfileError::Invalid { location, .. }) => assert_eq!(location, "fan.channel"),
            other => panic!(
                "(profile with board.pwm02): expected a fan.channel error | received: {other:?}"
            ),
        }
    }

    fn tuning_of(device: &str, values: &[(&str, i32)]) -> TuningSetting {
        TuningSetting {
            device: device.into(),
            enabled: true,
            values: values.iter().map(|(key, value)| ((*key).to_owned(), *value)).collect(),
        }
    }

    #[test]
    fn one_tuning_setting_per_device() {
        let mut profile = Profile::parse(SAMPLE).unwrap();
        profile.tuning.push(tuning_of("gpu.amd-699f.bus-3", &[]));
        assert_eq!(
            profile.validate().unwrap_err().to_string(),
            "(profile.tuning): expected one setting per device | received: \"gpu.amd-699f.bus-3\""
        );
    }

    #[test]
    fn tuning_keys_have_one_spelling() {
        let profile = |setting| Profile { tuning: vec![setting], ..Profile::default() };
        assert_eq!(invalid_location(&profile(tuning_of("GPU 0", &[]))), "tuning.device");
        assert_eq!(
            invalid_location(&profile(tuning_of("gpu.amd-699f.bus-3", &[("Power Limit", 1)]))),
            "tuning[gpu.amd-699f.bus-3].values"
        );
    }

    #[test]
    fn tuning_settings_and_their_values_are_bounded_in_number() {
        let many: Vec<_> = (0..=MAX_TUNING_DEVICES)
            .map(|index| tuning_of(&format!("gpu.amd-699f.bus-{index}"), &[]))
            .collect();
        let profile = Profile { tuning: many, ..Profile::default() };
        assert_eq!(invalid_location(&profile), "tuning");

        let mut crowded = tuning_of("gpu.amd-699f.bus-3", &[]);
        crowded.values = (0..=MAX_TUNING_VALUES).map(|index| (format!("c{index}"), 0)).collect();
        let profile = Profile { tuning: vec![crowded], ..Profile::default() };
        assert_eq!(invalid_location(&profile), "tuning[gpu.amd-699f.bus-3].values");
    }

    #[test]
    fn a_setting_that_is_off_keeps_its_values_through_toml() {
        let mut setting = tuning_of("gpu.amd-699f.bus-3", &[("power-limit", -20)]);
        setting.enabled = false;
        let profile = Profile { tuning: vec![setting], ..Profile::default() };
        assert_eq!(Profile::parse(&profile.to_toml()).unwrap(), profile);
    }
}
