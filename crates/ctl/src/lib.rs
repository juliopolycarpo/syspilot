//! The command-line interface: argument parsing, the client commands and
//! their text output.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::PathBuf;

use syspilot_proto::catalog::{Catalog, Reboot, Tweak};
use syspilot_proto::message::{
    ActionState, DriverState, EntryStatus, Event, FanAvailability, FanPhase, FanStatus,
    HistoryEvent, HistoryKind, Keep, Request, ServiceStatus, SystemInfo, TweakChange, UpdateState,
    UpdateStatus,
};
use syspilot_proto::mmagent::{MmAgentPart, MmAgentStatus};
use syspilot_proto::power::{PowerStatus, fast_startup_in_effect};
use syspilot_proto::profile::{Profile, UpdateMode};
use syspilot_proto::region::RegionStatus;
use syspilot_proto::sensor::{Sample, SensorList};
use syspilot_proto::tuning::{TuningState, TuningStatus};
use syspilot_proto::win::ReadOnlySection;
use syspilot_proto::{Client, ClientError, Instance, PRODUCT_NAME};

use syspilot_proto::time::iso_timestamp;

/// Exit code for a command line that could not be understood.
pub const EXIT_USAGE: u8 = 2;

/// Writes a command result to the appropriate stream and returns its exit code.
pub fn write_outcome(outcome: Result<String, String>) -> std::process::ExitCode {
    match outcome {
        Ok(text) => {
            let text = text.trim_end();
            if !text.is_empty() {
                println!("{text}");
            }
            std::process::ExitCode::SUCCESS
        }
        Err(problem) => {
            eprintln!("{problem}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// What the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Register and start the service.
    Install { start: bool },
    /// Remove the service. `wait_for_processes` also waits, before the data
    /// is deleted, for SysPilot's programs in this folder to exit and ends
    /// those that don't, which only the installer asks for.
    Uninstall { keep_tweaks: bool, wait_for_processes: bool },
    /// Run in the console.
    Run,
    /// Entry point used by the service control manager.
    Service,
    /// Show service and driver status.
    Status,
    /// List tweaks and custom actions.
    List { enabled_only: bool },
    /// Show one tweak in full.
    Show { id: String },
    /// Show recent enforcement events.
    History { limit: u32 },
    /// Show current sensor readings.
    Sensors,
    /// Show the hardware and system inventory.
    Info,
    /// Turn tweaks on or off.
    SetTweaks { ids: Vec<String>, enabled: bool },
    /// Keep a tweak at one of the choices it offers.
    Choose { id: String, choice: String },
    /// Apply a tweak again now.
    Reapply { id: String },
    /// Write the profile as TOML to a file or standard output.
    Export { path: Option<PathBuf> },
    /// Replace the profile from a TOML file.
    Apply { path: PathBuf },
    /// Show how SysPilot updates itself, or choose it.
    Updates { mode: Option<UpdateMode> },
    /// Check for a new version, and install it unless only checking.
    Update { check_only: bool },
    /// Print the version.
    Version,
    /// Print the usage text.
    Help,
}

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// Which instance to act on.
    pub instance: Instance,
    /// What to do.
    pub command: Command,
}

/// The usage text.
pub const USAGE: &str = "\
Usage: syspilot-svc <command> [options]

Look:
  status                     Service, driver and feature status
  list [--enabled]           Tweaks and custom actions with their state
  show <id>                  Everything about one tweak
  history [count]            What SysPilot did, newest first (default 20)
  sensors                    Current sensor readings
  info                       Hardware and system inventory

Change (administrator):
  enable <id>...             Turn tweaks on, each at its default choice
  disable <id>...            Turn tweaks off and restore the previous values
  choose <id> <choice>       Turn a tweak on at one of the choices that
                             show <id> lists
  reapply <id>               Apply a tweak again now
  export [file]              Write the profile as TOML
  apply <file>               Replace the profile with a TOML file
  updates [mode]             Show or choose how SysPilot updates itself:
                             off, notify (the default) or automatic
  update [--check]           Install the newest version now, or only check

Service (administrator):
  install [--no-start]       Register this executable as a Windows service
  uninstall [--keep-tweaks] [--wait-for-processes]
                             Put back the tweaks and custom actions, then
                             remove the service.
                             --wait-for-processes also waits up to 10 s for
                             SysPilot's programs in this folder to exit and
                             ends any still running before the data is
                             deleted; the installer asks for it
  run                        Run in this console until Ctrl+C

Options:
  --instance <name>          Act on a named instance instead of SysPilot
  -h, --help                 Show this text
  -V, --version              Show the version
";

/// `one` for a count of 1, `many` for any other.
pub(crate) fn plural<'a>(count: impl TryInto<u64>, one: &'a str, many: &'a str) -> &'a str {
    if count.try_into().ok() == Some(1) { one } else { many }
}

fn usage_error(problem: impl std::fmt::Display) -> String {
    format!("{problem}\nRun `syspilot-svc --help` for the commands.")
}

/// Parses the arguments after the program name.
pub fn parse(arguments: impl IntoIterator<Item = String>) -> Result<Invocation, String> {
    let mut instance = Instance::product();
    let mut flags = Vec::new();
    let mut words = Vec::new();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--instance" {
            let name = arguments
                .next()
                .ok_or_else(|| usage_error("(--instance): expected a name after it"))?;
            instance = Instance::named(&name).map_err(usage_error)?;
        } else if argument.starts_with('-') && argument.len() > 1 {
            flags.push(argument);
        } else {
            words.push(argument);
        }
    }
    if flags.iter().any(|flag| flag == "-h" || flag == "--help") {
        return Ok(Invocation { instance, command: Command::Help });
    }
    if flags.iter().any(|flag| flag == "-V" || flag == "--version") {
        return Ok(Invocation { instance, command: Command::Version });
    }

    let mut words = words.into_iter();
    let Some(name) = words.next() else {
        return Ok(Invocation { instance, command: Command::Help });
    };
    let mut rest: Vec<String> = words.collect();
    // Takes a flag this command understands; whatever is left is an error.
    let mut take_flag = |wanted: &str| {
        let before = flags.len();
        flags.retain(|flag| flag != wanted);
        flags.len() != before
    };
    let one_id = |rest: &mut Vec<String>| match rest.len() {
        1 => Ok(rest.remove(0)),
        count => Err(usage_error(format!("({name}): expected one ID | received: {count}"))),
    };

    let command = match name.as_str() {
        "install" => Command::Install { start: !take_flag("--no-start") },
        "uninstall" => Command::Uninstall {
            keep_tweaks: take_flag("--keep-tweaks"),
            wait_for_processes: take_flag("--wait-for-processes"),
        },
        "run" => Command::Run,
        "service" => Command::Service,
        "status" => Command::Status,
        "list" => Command::List { enabled_only: take_flag("--enabled") },
        "show" => Command::Show { id: one_id(&mut rest)? },
        "history" => {
            let limit = match rest.pop() {
                None => 20,
                Some(text) => text.parse().map_err(|_| {
                    usage_error(format!("(history): expected a count | received: {text:?}"))
                })?,
            };
            Command::History { limit }
        }
        "sensors" => Command::Sensors,
        "info" => Command::Info,
        "enable" | "disable" => {
            if rest.is_empty() {
                return Err(usage_error(format!("({name}): expected at least one ID")));
            }
            Command::SetTweaks { ids: std::mem::take(&mut rest), enabled: name == "enable" }
        }
        "choose" => match <[String; 2]>::try_from(std::mem::take(&mut rest)) {
            Ok([id, choice]) => Command::Choose { id, choice },
            Err(received) => {
                return Err(usage_error(format!(
                    "(choose): expected an ID and a choice | received: {received:?}"
                )));
            }
        },
        "reapply" => Command::Reapply { id: one_id(&mut rest)? },
        "export" => Command::Export { path: rest.pop().map(PathBuf::from) },
        "apply" => match rest.pop() {
            Some(path) => Command::Apply { path: path.into() },
            None => return Err(usage_error("(apply): expected a profile file")),
        },
        "updates" => match rest.pop() {
            None => Command::Updates { mode: None },
            Some(key) => match UpdateMode::from_key(&key) {
                Some(mode) => Command::Updates { mode: Some(mode) },
                None => {
                    return Err(usage_error(format!(
                        "(updates): expected off | notify | automatic | received: {key:?}"
                    )));
                }
            },
        },
        "update" => Command::Update { check_only: take_flag("--check") },
        "help" => Command::Help,
        "version" => Command::Version,
        other => return Err(usage_error(format!("(command): {other:?} isn't a command"))),
    };
    if let Some(extra) = flags.first().or(rest.first()) {
        return Err(usage_error(format!("({name}): unexpected argument {extra:?}")));
    }
    Ok(Invocation { instance, command })
}

/// `3d 4h`, `2h 5m`, `41s`: the two most significant units.
fn human_duration(seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, _) => format!("{minutes}m {}s", seconds % 60),
        (0, _, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h"),
    }
}

fn driver_line(driver: &DriverState, url: &str) -> String {
    match driver {
        DriverState::Missing => format!("PawnIO isn't installed. Get it from {url}"),
        DriverState::Ready { version } => format!("PawnIO {version}"),
        DriverState::TooOld { version, required } => {
            format!(
                "PawnIO {version} is too old; {required} or later is needed. Update it from {url}"
            )
        }
        DriverState::Failed { error } => format!("PawnIO is installed but not usable: {error}"),
    }
}

/// How SysPilot updates itself and where that stands, in one line.
fn update_line(update: &UpdateStatus) -> String {
    let state = match &update.state {
        UpdateState::Unavailable => return "this copy doesn't update itself".into(),
        UpdateState::Idle if update.checked_unix.is_some() => "up to date".to_owned(),
        UpdateState::Idle if update.mode == UpdateMode::Off => "not checking".to_owned(),
        UpdateState::Idle => "hasn't checked yet".to_owned(),
        UpdateState::Checking => "checking for a new version".to_owned(),
        UpdateState::Available { version } => format!("version {version} is available"),
        UpdateState::Installing => "installing a new version".to_owned(),
        UpdateState::Failed { reason } => format!("failed: {reason}"),
    };
    format!("{}, {state}", update.mode.key())
}

/// What `enable` and `disable` did to a tweak, in the glossary's words.
fn turned(enabled: bool) -> &'static str {
    if enabled { "Turned on" } else { "Turned off" }
}

/// The error of an `enable` or `disable` that named `count` tweaks: they
/// are one change, so a refusal of one says that the others stayed as they
/// were too.
fn refused_as_one_change(count: usize, problem: &str) -> String {
    if count < 2 {
        return problem.to_owned();
    }
    format!("{problem}\nNothing was changed.")
}

/// What `update --check` reports once the check is over. A check that failed
/// is an error, so that a script sees exit code 1.
fn check_outcome(update: &UpdateStatus) -> Result<String, String> {
    let line = update_line(update);
    if matches!(update.state, UpdateState::Failed { .. }) { Err(line) } else { Ok(line + "\n") }
}

/// The text a failed request prints.
fn client_problem(error: ClientError) -> String {
    error.to_string()
}

/// Asks the service to check for a new version and waits for what it finds.
fn check_for_update(client: &mut Client) -> Result<String, String> {
    client.command(&Request::CheckForUpdate).map_err(client_problem)?;
    // The check is a network request of the updater; the service answers at
    // once and the outcome shows in its status.
    for _ in 0..UPDATE_CHECK_POLLS {
        let update = client.status().map_err(client_problem)?.update;
        if update.state != UpdateState::Checking {
            return check_outcome(&update);
        }
        std::thread::sleep(UPDATE_CHECK_POLL);
    }
    Ok("Still checking. See `syspilot-svc status` in a moment.\n".into())
}

/// How often and how many times the outcome of a check is asked for: up to
/// two minutes, the updater's own timeouts taken together.
const UPDATE_CHECK_POLL: std::time::Duration = std::time::Duration::from_millis(500);
const UPDATE_CHECK_POLLS: u32 = 240;

/// Renders the status view.
pub fn render_status(status: &ServiceStatus) -> String {
    let mode = if status.console { "console" } else { "service" };
    let mut out = format!(
        "{} {} ({mode}, up {})\n",
        status.instance,
        status.version,
        human_duration(status.uptime_secs)
    );
    let _ = writeln!(out, "  Windows build  {}", status.os_build);
    let _ = writeln!(out, "  Driver         {}", driver_line(&status.driver, &status.driver_url));
    let sampling = if status.sampling { "sampling sensors" } else { "not sampling" };
    let _ = writeln!(out, "  Clients        {} subscribed, {sampling}", status.subscribers);
    let _ = writeln!(out, "  Sensor logs    {}", status.log_dir);
    let _ = writeln!(out, "  Updates        {}", update_line(&status.update));
    if !status.features.is_empty() {
        out.push_str("Features\n");
    }
    for feature in &status.features {
        let mark = if feature.available { "yes" } else { " no" };
        let _ = write!(out, "  {mark}  {}", feature.title);
        if !feature.detail.is_empty() {
            let _ = write!(out, " ({})", feature.detail);
        }
        out.push('\n');
    }
    out.push_str(&fans_section(&status.fans));
    out.push_str(&tuning_section(&status.tuning));
    out.push_str(&power_section(&status.power));
    out.push_str(&region_section(&status.region));
    out.push_str(&mmagent_section(&status.mmagent));
    if !status.problems.is_empty() {
        out.push_str("Problems\n");
    }
    for problem in &status.problems {
        let _ = writeln!(out, "  ! {problem}");
    }
    out
}

/// What the status says about the fans: whether curves are followed, and for
/// each channel what it is doing. Empty for a build with no fan control and
/// a board the catalog does not know, which has nothing to say.
fn fans_section(fans: &FanStatus) -> String {
    if fans.availability == FanAvailability::NotInBuild && fans.channels.is_empty() {
        return String::new();
    }
    let board = if fans.board.is_empty() { String::new() } else { format!(" ({})", fans.board) };
    let mut out = format!("Fans{board}\n");
    let control = match &fans.availability {
        FanAvailability::NotInBuild => "this build leaves fan control out".to_owned(),
        FanAvailability::ReadOnly { reason } => format!("read-only: {reason}"),
        FanAvailability::Controllable => "curves in the profile are followed".to_owned(),
    };
    let _ = writeln!(out, "  Control        {control}");
    for channel in &fans.channels {
        let state = match channel.phase {
            FanPhase::Manual => {
                format!("following its curve, asking {}", percent(channel.target_duty_pct))
            }
            FanPhase::FailSafe => {
                format!(
                    "full speed because a sensor failed, asking {}",
                    percent(channel.target_duty_pct)
                )
            }
            FanPhase::ReleasePending => "handing back to the BIOS didn't work, trying again".into(),
            FanPhase::Blocked => "left alone: found in manual mode with no saved setting".into(),
            FanPhase::Bios if channel.active => "BIOS control, curve waiting for sensors".into(),
            FanPhase::Bios if !channel.curve.is_empty() => {
                "BIOS control, curve not followed".into()
            }
            FanPhase::Bios => "BIOS control".into(),
        };
        let _ = write!(out, "  {:<12}  {} - {state}", channel.channel, channel.label);
        if let Some(problem) = &channel.problem {
            let _ = write!(out, " ({problem})");
        }
        out.push('\n');
    }
    out
}

/// A switch the service may not have been able to read.
fn on_off(on: Option<bool>) -> &'static str {
    match on {
        Some(true) => "on",
        Some(false) => "off",
        None => "unknown",
    }
}

/// What the status says about power: the active plan, the power source,
/// hibernation and fast startup, and whether kept settings are held back.
/// A switch the service could not read says `unknown`, not `off`.
fn power_section(power: &PowerStatus) -> String {
    // The service sends no plan when it couldn't read which one is active;
    // the problem line below says why.
    let active = match power.plan(&power.active_plan) {
        Some(plan) => plan.name.as_str(),
        None if power.active_plan.is_empty() => "unknown",
        None => power.active_plan.as_str(),
    };
    let source = if power.on_battery { "on battery" } else { "plugged in" };
    let mut out = "Power\n".to_owned();
    let _ = writeln!(out, "  Plan           {active} ({source})");
    // Windows keeps fast startup's value while hibernation is off, but it
    // has no effect then, so it reads off, as on the Power page.
    let _ = writeln!(
        out,
        "  Hibernation    {}, fast startup {}",
        on_off(power.hibernation),
        on_off(fast_startup_in_effect(power.fast_startup, power.hibernation))
    );
    if power.held_back {
        let _ = writeln!(
            out,
            "  ! Something else keeps changing the power settings, so they are no longer put back. Apply them again on the Power page, or wake or restart the PC."
        );
    }
    for problem in &power.problems {
        let _ = writeln!(out, "  ! {problem}");
    }
    out
}

/// What the status says about the time and language settings: the time
/// zone, whether Windows sets the zone and the time, when the clock was last
/// synced, and the language settings of whoever asks.
fn region_section(region: &RegionStatus) -> String {
    let mut out = "Time and language\n".to_owned();
    let zone = region.time_zone.as_deref().unwrap_or("unknown");
    let _ = writeln!(
        out,
        "  Time zone      {zone} (set automatically: {})",
        on_off(region.auto_time_zone)
    );
    let synced = match (region.clock.syncing, region.clock.synced_unix) {
        (true, _) => "syncing now".to_owned(),
        (false, Some(unix)) => format!("synced {}", iso_timestamp(unix)),
        (false, None) => "not synced by SysPilot yet".to_owned(),
    };
    let _ =
        writeln!(out, "  Clock          set automatically: {}, {synced}", on_off(region.auto_time));
    if let Some(user) = &region.user {
        let tags: Vec<&str> = user.languages.iter().map(|language| language.tag.as_str()).collect();
        let _ = writeln!(
            out,
            "  Languages      {}",
            if tags.is_empty() { "none".to_owned() } else { tags.join(", ") }
        );
        let _ = writeln!(out, "  Format         {}", user.format.as_deref().unwrap_or("unknown"));
        if user.applying {
            let _ = writeln!(out, "  Applying your language settings");
        }
    }
    if region.held_back {
        let _ = writeln!(out, "  ! {}", syspilot_proto::region::HELD_BACK_TEXT);
    }
    if let Some(failure) = &region.clock.problem {
        let _ = writeln!(out, "  ! The clock couldn't be synced. {failure}");
    }
    for problem in &region.problems {
        let _ = writeln!(out, "  ! {problem}");
    }
    out
}

/// What the status says about memory management (`MMAgent`): all six
/// `Get-MMAgent` settings, held-back state and problems. Empty when nothing
/// has been read and nothing is running or wrong.
fn mmagent_section(mmagent: &MmAgentStatus) -> String {
    if mmagent.values.is_none()
        && !mmagent.busy
        && !mmagent.held_back
        && mmagent.problems.is_empty()
    {
        return String::new();
    }
    let mut out = "Memory management\n".to_owned();
    match &mmagent.values {
        Some(values) => {
            // Named as the history names them, with a capital.
            let rows = [
                (
                    MmAgentPart::ApplicationLaunchPrefetching,
                    on_off(Some(values.application_launch_prefetching)).to_owned(),
                ),
                (
                    MmAgentPart::ApplicationPreLaunch,
                    on_off(Some(values.application_pre_launch)).to_owned(),
                ),
                (
                    MmAgentPart::MemoryCompression,
                    on_off(Some(values.memory_compression)).to_owned(),
                ),
                (MmAgentPart::OperationApi, on_off(Some(values.operation_api)).to_owned()),
                (MmAgentPart::PageCombining, on_off(Some(values.page_combining)).to_owned()),
                (MmAgentPart::MaxOperationApiFiles, values.max_operation_api_files.to_string()),
            ];
            for (part, value) in rows {
                let mut letters = part.english().chars();
                let name: String = letters
                    .next()
                    .map(|first| first.to_uppercase().chain(letters).collect())
                    .unwrap_or_default();
                let _ = writeln!(out, "  {name:<34}{value}");
            }
        }
        None if mmagent.busy => {
            let _ = writeln!(out, "  Reading...");
        }
        None => {
            let _ = writeln!(out, "  Unknown");
        }
    }
    if mmagent.held_back {
        let _ = writeln!(out, "  ! {}", syspilot_proto::mmagent::HELD_BACK_TEXT);
    }
    for problem in &mmagent.problems {
        let _ = writeln!(out, "  ! {problem}");
    }
    out
}

/// What the status says about tuning: each device that can be tuned, where
/// its setting stands and the values that are not at the driver's default.
/// Empty on a machine with nothing to tune and nothing to report.
fn tuning_section(tuning: &TuningStatus) -> String {
    if tuning.devices.is_empty() && tuning.problem.is_none() {
        return String::new();
    }
    let mut out = "Tuning\n".to_owned();
    if let Some(problem) = &tuning.problem {
        let _ = writeln!(out, "  ! {problem}");
    }
    for device in &tuning.devices {
        let state = match &device.state {
            TuningState::Unmanaged => "left to its driver".to_owned(),
            TuningState::Applied => "setting applied".to_owned(),
            TuningState::Different => "setting not in place yet".to_owned(),
            TuningState::Contested => {
                "setting given up: something else keeps changing the values".to_owned()
            }
            TuningState::Held => {
                "setting held back: the machine or a graphics engine stopped after it was last applied".to_owned()
            }
            TuningState::Failed { reason } => format!("setting failed: {reason}"),
            TuningState::Missing => "setting for a device that isn't there".to_owned(),
            TuningState::HeldMoved => {
                "setting held back: cards of this kind changed slots; apply again to confirm"
                    .to_owned()
            }
        };
        let _ = writeln!(out, "  {} - {state}", device.name);
        for control in device.controls.iter().filter(|control| control.current != control.default) {
            let suffix = control.unit.suffix();
            let _ = writeln!(
                out,
                "    {:<18}  {} {suffix} (default {} {suffix})",
                control.key, control.current, control.default
            );
        }
    }
    out
}

fn percent(duty: Option<u8>) -> String {
    duty.map_or_else(|| "an unknown duty".to_owned(), |duty| format!("{duty} %"))
}

/// One-word state of an entry for the list view. Checks only report, so
/// they read as a finding rather than as on or off.
///
/// An entry that is off is compared with its default, so one with choices
/// gives no hint that it is already set: that would not say to which one.
fn tweak_state(status: &EntryStatus, tweak: Option<&Tweak>) -> String {
    let choices = tweak.is_some_and(|tweak| !tweak.choices.is_empty());
    if choices && !status.enabled && status.state == ActionState::Compliant {
        return "off".into();
    }
    let label = state_label(status, tweak.is_some_and(|tweak| tweak.audit));
    match &status.choice {
        Some(choice) => format!("{label}: {choice}"),
        None => label,
    }
}

/// [`tweak_state`] without regard to choices.
fn state_label(status: &EntryStatus, audit: bool) -> String {
    match (&status.state, status.enabled, audit) {
        (ActionState::NotApplicable { .. }, _, _) => "n/a".into(),
        (ActionState::Compliant, _, true) => "ok".into(),
        (ActionState::Different, _, true) => "attention".into(),
        (_, _, true) => "can't check".into(),
        (ActionState::Compliant, true, _) => "on".into(),
        (ActionState::Compliant, false, _) => "off (already set)".into(),
        (_, false, _) => "off".into(),
        (ActionState::Different, true, _) => "on (not applied yet)".into(),
        (ActionState::Contested { retry_in_secs }, true, _) => {
            format!("contested (tries again in {})", human_duration(u64::from(*retry_in_secs)))
        }
        (ActionState::NotEnforceable { .. }, true, _) => "blocked by Windows".into(),
        (ActionState::Unknown, true, _) => "on (can't check)".into(),
        (ActionState::Failed { .. }, true, _) => "failed".into(),
    }
}

/// Renders tweaks and custom actions with their state.
pub fn render_list(
    catalog: &Catalog,
    states: &[EntryStatus],
    custom_titles: &[(String, String)],
    enabled_only: bool,
) -> String {
    let rows: Vec<(String, &str, &str)> = states
        .iter()
        .filter(|status| status.enabled || !enabled_only)
        .map(|status| {
            let tweak = catalog.get(&status.id);
            let title = tweak.map(|tweak| tweak.title.as_str()).or_else(|| {
                custom_titles
                    .iter()
                    .find(|(id, _)| *id == status.id)
                    .map(|(_, title)| title.as_str())
            });
            (tweak_state(status, tweak), status.id.as_str(), title.unwrap_or(""))
        })
        .collect();
    if rows.is_empty() {
        return if enabled_only { "Nothing is turned on.\n" } else { "The catalog is empty.\n" }
            .into();
    }
    let id_width = rows.iter().map(|row| row.1.len()).max().unwrap_or(0);
    let state_width = rows.iter().map(|row| row.0.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (state, id, title) in rows {
        let _ = writeln!(out, "{id:id_width$}  {state:state_width$}  {title}");
    }
    out
}

/// Renders everything known about one tweak.
pub fn render_tweak(tweak: &Tweak, status: Option<&EntryStatus>) -> String {
    let mut out = format!("{}\n  {}\n", tweak.title, tweak.summary);
    if !tweak.detail.is_empty() {
        let _ = writeln!(out, "  {}", tweak.detail);
    }
    let mut field = |name: &str, value: &str| {
        if !value.is_empty() {
            let _ = writeln!(out, "  {name:13}{value}");
        }
    };
    field("ID", &tweak.id);
    field("Level", &format!("{:?}", tweak.level).to_lowercase());
    field("Category", &format!("{:?}", tweak.category).to_lowercase());
    if let Some(direction) = tweak.direction {
        field("Security", &format!("{direction:?}").to_lowercase());
    }
    field("Risk", tweak.risk.as_deref().unwrap_or(""));
    field("Side effects", &tweak.side_effects);
    let default = tweak.default_choice().map(|choice| &choice.key);
    for choice in &tweak.choices {
        let mark = if Some(&choice.key) == default { " (default)" } else { "" };
        let risk = choice.risk.as_ref().map(|risk| format!(" {risk}")).unwrap_or_default();
        field(
            "Choice",
            &format!("{}{mark}: {}. {}{risk}", choice.key, choice.label, choice.effect),
        );
    }
    match tweak.reboot {
        Reboot::None => {}
        Reboot::SignOut => field("Takes effect", "after you sign out and back in"),
        Reboot::Restart => field("Takes effect", "after a restart"),
    }
    if let Some(build) = tweak.min_build {
        field("Needs build", &build.to_string());
    }
    field("Source", &tweak.source);
    if let Some(status) = status {
        field("State", &tweak_state(status, Some(tweak)));
        if status.drift_count > 0 {
            field(
                "Restored",
                &format!(
                    "{} {} after something changed it",
                    status.drift_count,
                    plural(status.drift_count, "time", "times")
                ),
            );
        }
    }
    out.push_str("Settings\n");
    let kept = status.and_then(|status| status.choice.as_deref());
    let actions = tweak.actions_for(kept).unwrap_or(Cow::Borrowed(&tweak.actions));
    for (index, action) in actions.iter().enumerate() {
        let _ = writeln!(out, "  {}", action.describe());
        let current = status.and_then(|status| status.actions.get(index));
        if let Some(current) = current.filter(|current| !current.current.is_empty()) {
            let _ = writeln!(out, "    now: {}", current.current);
        }
    }
    out
}

/// The word `history` prints for `kind`, as the app's history labels it and
/// in the glossary's words: "turned off", not "reverted".
fn history_kind_word(kind: HistoryKind) -> &'static str {
    match kind {
        HistoryKind::Applied => "applied",
        HistoryKind::Restored => "restored",
        HistoryKind::Reverted => "turned off",
        HistoryKind::Contested => "contested",
        HistoryKind::Refused => "blocked",
        HistoryKind::Failed => "failed",
    }
}

/// Renders what SysPilot did, newest first.
pub fn render_history(events: &[HistoryEvent]) -> String {
    if events.is_empty() {
        return "No events yet.\n".into();
    }
    let mut out = String::new();
    for event in events {
        let kind = history_kind_word(event.kind);
        // A line with no ID is about SysPilot itself; a blank column would
        // read as a missing field.
        let id = if event.id.is_empty() { "syspilot" } else { event.id.as_str() };
        let head = format!("{}  {kind:10}  {id}  ", iso_timestamp(event.unix_secs));
        // A detail of several lines, as a power failure is, keeps its later
        // lines under the first, so none reads as an event of its own.
        let text = event.text();
        let mut lines = text.lines();
        let _ = writeln!(out, "{head}{}", lines.next().unwrap_or_default());
        for line in lines {
            let _ = writeln!(out, "{:width$}{line}", "", width = head.len());
        }
    }
    out
}

/// Formats a reading with at most one decimal and its unit. Byte counts
/// and rates are scaled to the largest binary prefix that keeps the number
/// at 1 or above, so memory reads "13.9 GB" and not fourteen digits.
fn reading(value: Option<f64>, unit: &str) -> String {
    let Some(mut value) = value else { return "-".into() };
    let mut prefix = "";
    if unit.starts_with('B') {
        for larger in ["K", "M", "G", "T"] {
            if value.abs() < 1024.0 {
                break;
            }
            value /= 1024.0;
            prefix = larger;
        }
    }
    if value.abs() >= 100.0 || (unit.starts_with('B') && prefix.is_empty()) {
        format!("{value:.0} {prefix}{unit}")
    } else {
        format!("{value:.1} {prefix}{unit}")
    }
}

/// Renders sensor readings grouped by device.
pub fn render_sensors(list: &SensorList, samples: &[Sample]) -> String {
    if list.sensors.is_empty() {
        return "No sensors were found.\n".into();
    }
    let width = list.sensors.iter().map(|sensor| sensor.label.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for (index, device) in list.devices.iter().enumerate() {
        let _ = writeln!(out, "{}", device.name);
        for sensor in list.sensors.iter().filter(|sensor| sensor.device as usize == index) {
            let value = samples.iter().find(|sample| sample.id == sensor.id).and_then(|s| s.value);
            let label = &sensor.label;
            let _ = writeln!(out, "  {label:width$}  {:>12}", reading(value, sensor.kind.unit()));
        }
    }
    out
}

/// Renders the inventory.
pub fn render_info(info: &SystemInfo) -> String {
    let summary = &info.summary;
    let mut out = String::new();
    let gpus = summary.gpus.join(", ");
    let memory = match summary.memory_bytes {
        0 => String::new(),
        bytes => format!("{:.1} GiB", bytes as f64 / f64::from(1u32 << 30)),
    };
    for (name, value) in [
        ("Computer", summary.computer.as_str()),
        ("Model", &summary.model),
        ("Processor", &summary.cpu),
        ("Graphics", &gpus),
        ("Memory", &memory),
        ("Windows", &summary.os),
        ("BIOS", &summary.bios),
    ] {
        if !value.is_empty() {
            let _ = writeln!(out, "{name:10} {value}");
        }
    }
    for section in &info.sections {
        let _ = writeln!(out, "\n{}", section.title);
        let width = section.rows.iter().map(|row| row.0.chars().count()).max().unwrap_or(0);
        for (name, value) in &section.rows {
            let _ = writeln!(out, "  {name:width$}  {value}");
        }
    }
    out
}

fn connect(instance: &Instance) -> Result<Client, String> {
    Client::connect(instance).map_err(|error| match error {
        ClientError::NotRunning => format!(
            "{} isn't running. Start the service, or run `syspilot-svc run` in an elevated terminal.",
            instance.name()
        ),
        other => other.to_string(),
    })
}

/// Reads the sensor list and one settled sample.
fn read_sensors(instance: &Instance) -> Result<(SensorList, Vec<Sample>), String> {
    // Subscribing is what makes the service sample at all.
    let mut events = connect(instance)?.subscribe(true).map_err(client_problem)?;
    // Rates need two samples; the first one only sets their baseline.
    let mut ticks = 0;
    while ticks < 2 {
        if events.next_event().map_err(client_problem)? == Event::Sampled {
            ticks += 1;
        }
    }
    let list = connect(instance)?.sensors().map_err(client_problem)?;
    let section = ReadOnlySection::open(&instance.sensor_section_name())
        .map_err(|error| format!("open the sensor section: {error}"))?;
    let reader = section.reader().map_err(|error| error.to_string())?;
    let mut samples = Vec::new();
    let header = reader.read(&mut samples).map_err(|error| error.to_string())?;
    if header.generation != list.generation {
        return Err("The set of sensors changed while reading. Run the command again.".into());
    }
    Ok((list, samples))
}

/// Whether `command` has the service apply settings before it answers. A
/// custom command among them runs for as long as the timeout its profile gave
/// it, up to an hour, and the answer comes when it ends: waiting for it takes
/// as long as the command does, so these requests have no time limit.
fn applies_in_the_request(command: &Command) -> bool {
    matches!(
        command,
        Command::SetTweaks { .. }
            | Command::Choose { .. }
            | Command::Reapply { .. }
            | Command::Apply { .. }
    )
}

/// The entry `id` of the service's catalog with its English texts, which the
/// service doesn't send (decision 100).
fn described_tweak(mut catalog: Catalog, id: &str) -> Result<Tweak, String> {
    catalog.take_texts(syspilot_text::catalog::english());
    catalog
        .get(id)
        .cloned()
        .ok_or_else(|| format!("There is no tweak with the ID {id}. See `list`."))
}

/// Runs a command that talks to the service and returns what to print.
pub fn run_client_command(instance: &Instance, command: Command) -> Result<String, String> {
    if command == Command::Sensors {
        let (list, samples) = read_sensors(instance)?;
        return Ok(render_sensors(&list, &samples));
    }
    let mut client = connect(instance)?;
    if applies_in_the_request(&command) {
        client = client.without_limit();
    }
    match command {
        Command::Status => Ok(render_status(&client.status().map_err(client_problem)?)),
        Command::List { enabled_only } => {
            let catalog = client.catalog().map_err(client_problem)?;
            let states = client.states().map_err(client_problem)?;
            // Custom action titles live in the profile, which only an
            // administrator may read; without it they are listed by ID.
            let custom_titles = client.profile().map_or_else(
                |_| Vec::new(),
                |profile| profile.custom.into_iter().map(|c| (c.id, c.title)).collect(),
            );
            Ok(render_list(&catalog, &states, &custom_titles, enabled_only))
        }
        Command::Show { id } => {
            let tweak = described_tweak(client.catalog().map_err(client_problem)?, &id)?;
            let states = client.states().map_err(client_problem)?;
            Ok(render_tweak(&tweak, states.iter().find(|status| status.id == id)))
        }
        Command::History { limit } => {
            Ok(render_history(&client.history(limit).map_err(client_problem)?))
        }
        Command::Info => Ok(render_info(&client.system_info().map_err(client_problem)?)),
        Command::SetTweaks { ids, enabled } => {
            // One change, so an entry and what it requires can be named
            // together in any order.
            client
                .command(&Request::SetTweaks { ids: ids.clone(), enabled })
                .map_err(|error| refused_as_one_change(ids.len(), &error.to_string()))?;
            Ok(format!("{}: {}\n", turned(enabled), ids.join(", ")))
        }
        Command::Choose { id, choice } => {
            let change = TweakChange { id: id.clone(), keep: Keep::Choice(choice.clone()) };
            client.command(&Request::ChangeTweaks(vec![change])).map_err(client_problem)?;
            Ok(format!("Turned on: {id} ({choice})\n"))
        }
        Command::Reapply { id } => {
            client.command(&Request::Reapply { id: id.clone() }).map_err(client_problem)?;
            Ok(format!("Applied again: {id}\n"))
        }
        Command::Export { path } => {
            let text = client.profile().map_err(client_problem)?.to_toml();
            match path {
                None => Ok(text),
                Some(path) => std::fs::write(&path, text)
                    .map(|()| format!("Profile written to {}\n", path.display()))
                    .map_err(|error| format!("write {}: {error}", path.display())),
            }
        }
        Command::Apply { path } => {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("read {}: {error}", path.display()))?;
            let profile = Profile::parse_written(&text).map_err(|error| error.to_string())?;
            let (tweaks, actions) = (profile.enabled.len(), profile.custom.len());
            let summary = format!(
                "Profile applied: {tweaks} {} on, {actions} {}\n",
                plural(tweaks, "tweak", "tweaks"),
                plural(actions, "custom action", "custom actions")
            );
            client.command(&Request::SetProfile(profile)).map_err(client_problem)?;
            Ok(summary)
        }
        Command::Updates { mode: None } => {
            Ok(format!("{}\n", update_line(&client.status().map_err(client_problem)?.update)))
        }
        Command::Updates { mode: Some(mode) } => {
            client.command(&Request::SetUpdates(mode)).map_err(client_problem)?;
            Ok(format!("Updates: {}\n", mode.key()))
        }
        Command::Update { check_only: true } => check_for_update(&mut client),
        Command::Update { check_only: false } => {
            client.command(&Request::InstallUpdate).map_err(client_problem)?;
            Ok("The newest version is being downloaded, verified and installed. The service \
                restarts when it is in place; `syspilot-svc status` shows how it went.\n"
                .into())
        }
        other => Err(format!("(command): {other:?} doesn't talk to the service")),
    }
}

/// The version line.
pub fn version() -> String {
    format!("{PRODUCT_NAME} service {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_proto::message::{
        ActionStatus, Failure, FanChannelStatus, FanReadOnly, Feature, FeatureProblem,
        Inapplicable, InfoSection, StatusProblem, SystemError, SystemErrorKind, SystemSummary,
    };
    use syspilot_proto::power::{BALANCED_PLAN, PowerPart, PowerPlanStatus, PowerProblem};
    use syspilot_proto::region::RegionStatus;
    use syspilot_proto::sensor::{DeviceClass, DeviceInfo, SensorInfo, SensorKind};
    use syspilot_proto::update::{NetworkProblem, UpdateFailure};

    fn parse_words(line: &str) -> Result<Invocation, String> {
        parse(line.split_whitespace().map(str::to_owned))
    }

    fn command(line: &str) -> Command {
        parse_words(line).unwrap().command
    }

    /// What every usage error ends with.
    const HELP_HINT: &str = "\nRun `syspilot-svc --help` for the commands.";

    /// The lines of `text` from the unindented one that starts with `title`
    /// up to the next unindented line, as the status view groups them.
    fn section<'a>(text: &'a str, title: &str) -> Option<&'a str> {
        let mut offset = 0;
        let mut start = None;
        for line in text.split_inclusive('\n') {
            let indented = line.starts_with(' ');
            match start {
                None if !indented && line.starts_with(title) => start = Some(offset),
                Some(from) if !indented => return Some(&text[from..offset]),
                _ => {}
            }
            offset += line.len();
        }
        start.map(|from| &text[from..])
    }

    #[test]
    fn a_section_runs_to_the_next_unindented_line() {
        let text = "Head\n  a\nPower plans\n  b\n  c\nTail\n  d\n";
        assert_eq!(section(text, "Power"), Some("Power plans\n  b\n  c\n"), "(middle section)");
        assert_eq!(section(text, "Tail"), Some("Tail\n  d\n"), "(last section)");
        assert_eq!(section(text, "a"), None, "(an indented line is not a title)");
        assert_eq!(section(text, "Missing"), None, "(no such title)");
    }

    #[test]
    fn commands_parse_with_their_defaults() {
        assert_eq!(command(""), Command::Help);
        assert_eq!(command("status"), Command::Status);
        assert_eq!(command("install"), Command::Install { start: true });
        assert_eq!(command("install --no-start"), Command::Install { start: false });
        assert_eq!(
            command("uninstall"),
            Command::Uninstall { keep_tweaks: false, wait_for_processes: false }
        );
        assert_eq!(
            command("uninstall --keep-tweaks"),
            Command::Uninstall { keep_tweaks: true, wait_for_processes: false }
        );
        assert_eq!(command("list --enabled"), Command::List { enabled_only: true });
        assert_eq!(command("history"), Command::History { limit: 20 });
        assert_eq!(command("history 5"), Command::History { limit: 5 });
        assert_eq!(command("export"), Command::Export { path: None });
        assert_eq!(command("apply p.toml"), Command::Apply { path: "p.toml".into() });
        assert_eq!(
            command("enable a.b c.d"),
            Command::SetTweaks { ids: vec!["a.b".into(), "c.d".into()], enabled: true }
        );
        assert_eq!(
            command("disable a.b"),
            Command::SetTweaks { ids: vec!["a.b".into()], enabled: false }
        );
        assert_eq!(
            command("choose a.b weekly"),
            Command::Choose { id: "a.b".into(), choice: "weekly".into() }
        );
        assert_eq!(command("updates"), Command::Updates { mode: None });
        assert_eq!(
            command("updates automatic"),
            Command::Updates { mode: Some(UpdateMode::Automatic) }
        );
        assert_eq!(command("update"), Command::Update { check_only: false });
        assert_eq!(command("update --check"), Command::Update { check_only: true });
        assert_eq!(command("--version"), Command::Version);
        assert_eq!(command("status --help"), Command::Help);
    }

    #[test]
    fn only_the_commands_that_apply_settings_wait_without_a_time_limit() {
        for (line, expected) in [
            ("enable a.b", true),
            ("disable a.b", true),
            ("reapply a.b", true),
            ("choose a.b weekly", true),
            ("apply p.toml", true),
            ("status", false),
            ("list", false),
            ("show a.b", false),
            ("history", false),
            ("info", false),
            ("export", false),
            ("updates", false),
            ("updates automatic", false),
            ("update", false),
            ("update --check", false),
        ] {
            let received = applies_in_the_request(&command(line));
            assert_eq!(
                received, expected,
                "(applies_in_the_request for `{line}`): expected {expected} | received: {received}"
            );
        }
    }

    #[test]
    fn uninstall_waits_for_processes_only_when_asked() {
        let both = Command::Uninstall { keep_tweaks: true, wait_for_processes: true };
        assert_eq!(
            command("uninstall --wait-for-processes"),
            Command::Uninstall { keep_tweaks: false, wait_for_processes: true }
        );
        assert_eq!(command("uninstall --keep-tweaks --wait-for-processes"), both);
        assert_eq!(command("uninstall --wait-for-processes --keep-tweaks"), both);
        let invocation = parse_words("--instance SysPilot-Test.msi uninstall --wait-for-processes");
        assert_eq!(invocation.unwrap().instance.name(), "SysPilot-Test.msi");
        for line in ["install", "status", "run"] {
            let problem = parse_words(&format!("{line} --wait-for-processes")).unwrap_err();
            let expected =
                format!(r#"({line}): unexpected argument "--wait-for-processes"{HELP_HINT}"#);
            assert_eq!(
                problem, expected,
                "({line} --wait-for-processes): expected the flag refused | received: {problem}"
            );
        }
        assert!(USAGE.contains("[--wait-for-processes]"), "(usage): expected the flag listed");
    }

    #[test]
    fn instance_option_works_before_and_after_the_command() {
        for line in ["--instance SysPilot-Test status", "status --instance SysPilot-Test"] {
            let invocation = parse_words(line).unwrap();
            assert_eq!(invocation.instance.name(), "SysPilot-Test", "{line}");
            assert_eq!(invocation.command, Command::Status);
        }
        assert!(parse_words("status").unwrap().instance.is_product());
    }

    #[test]
    fn mistakes_are_named() {
        let cases = [
            ("frobnicate", r#"(command): "frobnicate" isn't a command"#),
            ("status extra", r#"(status): unexpected argument "extra""#),
            ("list --bogus", r#"(list): unexpected argument "--bogus""#),
            ("enable", "(enable): expected at least one ID"),
            ("show", "(show): expected one ID | received: 0"),
            ("history many", r#"(history): expected a count | received: "many""#),
            ("apply", "(apply): expected a profile file"),
            (
                "updates sometimes",
                r#"(updates): expected off | notify | automatic | received: "sometimes""#,
            ),
            ("status --instance", "(--instance): expected a name after it"),
        ];
        for (line, expected) in cases {
            let problem = parse_words(line).unwrap_err();
            assert_eq!(
                problem,
                format!("{expected}{HELP_HINT}"),
                "({line}): expected the mistake named, then the hint"
            );
        }
        let problem = parse_words("status --instance bad/name").unwrap_err();
        assert_eq!(
            problem,
            format!(
                "(instance): expected 1..=48 characters of [A-Za-z0-9._-], the last not a dot \
                 | received: \"bad/name\"{HELP_HINT}"
            ),
            "(--instance bad/name): expected the invalid name named"
        );
    }

    #[test]
    fn durations_show_two_units() {
        assert_eq!(human_duration(41), "41s");
        assert_eq!(human_duration(125), "2m 5s");
        assert_eq!(human_duration(2 * 3600 + 300), "2h 5m");
        assert_eq!(human_duration(3 * 86_400 + 4 * 3600 + 59), "3d 4h");
    }

    #[test]
    fn mmagent_section_formats_values_and_problems() {
        let reading = mmagent_section(&MmAgentStatus { busy: true, ..MmAgentStatus::default() });
        assert!(
            reading.contains("Reading..."),
            "(busy, nothing read): expected Reading... | received: {reading}"
        );

        let populated = mmagent_section(&MmAgentStatus {
            values: Some(syspilot_proto::mmagent::MmAgentSettings {
                application_launch_prefetching: true,
                application_pre_launch: false,
                memory_compression: true,
                operation_api: true,
                page_combining: false,
                max_operation_api_files: 256,
            }),
            busy: false,
            held_back: true,
            problems: vec![syspilot_proto::mmagent::MmAgentProblem::ReadFailed(
                syspilot_proto::mmagent::MmAgentFailure::BadOutput,
            )],
        });
        let files = &MmAgentPart::MaxOperationApiFiles.english()[1..];
        assert!(
            populated.lines().any(|line| line.contains(files) && line.ends_with("256")),
            "(values read): expected a line naming {files:?} with 256 | received: {populated}"
        );
        assert!(
            populated
                .lines()
                .any(|line| line.trim_start().starts_with("Memory compression")
                    && line.ends_with("on")),
            "(values read): expected memory compression on, with a capital | received: {populated}"
        );
        assert!(
            populated.contains(syspilot_proto::mmagent::HELD_BACK_TEXT),
            "(held back): expected the held-back text | received: {populated}"
        );
        assert!(
            populated.contains("Couldn't read memory management settings"),
            "(read failed): expected the problem | received: {populated}"
        );
    }

    fn status() -> ServiceStatus {
        ServiceStatus {
            version: "0.1.0".into(),
            instance: "SysPilot".into(),
            uptime_secs: 125,
            console: false,
            driver: DriverState::Missing,
            driver_url: "https://pawnio.eu/".into(),
            features: vec![Feature {
                key: "fans".into(),
                title: "Fan speeds".into(),
                available: false,
                detail: "needs PawnIO".into(),
                problem: Some(FeatureProblem::NeedsDriver),
            }],
            subscribers: 1,
            sampling: true,
            os_build: 26100,
            log_dir: r"C:\ProgramData\SysPilot\logs".into(),
            fan_control: false,
            fans: Default::default(),
            update: UpdateStatus::default(),
            tuning: TuningStatus::default(),
            power: PowerStatus {
                plans: vec![PowerPlanStatus {
                    guid: BALANCED_PLAN.into(),
                    name: "Balanced".into(),
                    values: vec![],
                }],
                active_plan: BALANCED_PLAN.into(),
                hibernation: Some(true),
                fast_startup: Some(false),
                ..PowerStatus::default()
            },
            region: RegionStatus {
                time_zone: Some("UTC".into()),
                auto_time_zone: Some(false),
                auto_time: Some(true),
                ..RegionStatus::default()
            },
            mmagent: Default::default(),
            problems: vec![StatusProblem::NotSaved { detail: "disk full".into() }],
        }
    }

    #[test]
    fn status_view_names_the_time_zone_and_marks_region_problems() {
        let mut view = status();
        view.region.time_zone = Some("E. South America Standard Time".into());
        view.region.auto_time_zone = Some(false);
        view.region.auto_time = None;
        view.region.held_back = true;
        view.region.clock.problem = Some(syspilot_proto::region::JobFailure::NoTimeServer);
        let text = render_status(&view);
        for expected in [
            "  Time zone      E. South America Standard Time (set automatically: off)",
            "  Clock          set automatically: unknown, not synced by SysPilot yet",
            "  ! The clock couldn't be synced. No time server answered in time.",
        ] {
            assert!(
                text.contains(expected),
                "(region section): expected {expected:?} | received:
{text}"
            );
        }
        assert!(
            text.contains(syspilot_proto::region::HELD_BACK_TEXT),
            "(region section): expected the held-back line | received:\n{text}"
        );
    }

    #[test]
    fn the_tuning_section_says_why_a_card_that_changed_slots_is_held_back() {
        let status = TuningStatus {
            devices: vec![syspilot_proto::tuning::TuningDevice {
                name: "Radeon RX 550 Series".into(),
                state: TuningState::HeldMoved,
                ..Default::default()
            }],
            problem: None,
        };
        let text = tuning_section(&status);
        let expected = "  Radeon RX 550 Series - setting held back: cards of this kind changed slots; apply again to confirm\n";
        assert!(
            text.contains(expected),
            "(tuning section): expected {expected:?} | received: {text:?}"
        );
    }

    #[test]
    fn status_view_names_the_active_plan_and_the_power_switches() {
        let mut view = status();
        let text = render_status(&view);
        assert_eq!(
            section(&text, "Power"),
            Some(
                "Power\n\
                 \x20 Plan           Balanced (plugged in)\n\
                 \x20 Hibernation    on, fast startup off\n"
            ),
            "(power section): expected the plan by name | received:\n{text}"
        );
        view.power.on_battery = true;
        view.power.held_back = true;
        view.power.problems = vec![PowerProblem::PlanGone { plan: "{guid}".into() }];
        let gone =
            "The kept plan {guid} is no longer in Windows, so its settings couldn't be put back";
        let text = render_status(&view);
        assert_eq!(
            section(&text, "Power").map(str::to_owned),
            Some(format!(
                "Power\n\
                 \x20 Plan           Balanced (on battery)\n\
                 \x20 Hibernation    on, fast startup off\n\
                 \x20 ! Something else keeps changing the power settings, so they are no longer put back. Apply them again on the Power page, or wake or restart the PC.\n\
                 \x20 ! {gone}\n"
            )),
            "(power section, on battery and held back): expected both problems | received:\n{text}"
        );
    }

    #[test]
    fn status_view_says_the_plan_is_unknown_when_it_could_not_be_read() {
        let mut view = status();
        view.power.active_plan = String::new();
        let text = render_status(&view);
        assert_eq!(
            section(&text, "Power"),
            Some(
                "Power\n\
                 \x20 Plan           unknown (plugged in)\n\
                 \x20 Hibernation    on, fast startup off\n"
            ),
            "(active plan unread): expected \"unknown\" for the plan | received:\n{text}"
        );
    }

    #[test]
    fn status_view_marks_each_line_of_the_power_problem() {
        let mut view = status();
        let denied = |context: &str| SystemError {
            context: context.into(),
            kind: SystemErrorKind::AccessDenied,
            code: 5,
        };
        view.power.problems = vec![
            PowerProblem::Unread { part: PowerPart::Hibernation, error: denied("x") },
            PowerProblem::Unread { part: PowerPart::FastStartup, error: denied("y") },
        ];
        let text = render_status(&view);
        assert_eq!(
            section(&text, "Power"),
            Some(
                "Power\n\
                 \x20 Plan           Balanced (plugged in)\n\
                 \x20 Hibernation    on, fast startup off\n\
                 \x20 ! Hibernation couldn't be read: x: access denied (error 5)\n\
                 \x20 ! Fast startup couldn't be read: y: access denied (error 5)\n"
            ),
            "(two-line power problem): expected each line marked on its own | received:\n{text}"
        );
    }

    #[test]
    fn status_view_reads_fast_startup_off_without_hibernation() {
        let mut view = status();
        view.power.hibernation = Some(false);
        view.power.fast_startup = Some(true);
        let text = render_status(&view);
        assert_eq!(
            section(&text, "Power"),
            Some(
                "Power\n\
                 \x20 Plan           Balanced (plugged in)\n\
                 \x20 Hibernation    off, fast startup off\n"
            ),
            "(hibernation off, fast startup kept on): expected fast startup off | received:\n{text}"
        );
    }

    #[test]
    fn status_view_says_unknown_for_a_switch_the_service_could_not_read() {
        // (hibernation, fast startup as read) -> the line the status prints
        let cases = [
            (None, Some(false), "Hibernation    unknown, fast startup off"),
            (None, Some(true), "Hibernation    unknown, fast startup unknown"),
            (Some(true), None, "Hibernation    on, fast startup unknown"),
            (Some(false), None, "Hibernation    off, fast startup off"),
            (None, None, "Hibernation    unknown, fast startup unknown"),
        ];
        for (hibernation, fast_startup, expected) in cases {
            let mut view = status();
            view.power.hibernation = hibernation;
            view.power.fast_startup = fast_startup;
            let text = render_status(&view);
            assert_eq!(
                section(&text, "Power"),
                Some(
                    format!("Power\n  Plan           Balanced (plugged in)\n  {expected}\n")
                        .as_str()
                ),
                "(hibernation {hibernation:?}, fast startup {fast_startup:?}): expected {expected:?} | received:\n{text}"
            );
        }
    }

    #[test]
    fn status_view_points_to_the_driver_download() {
        assert_eq!(
            render_status(&status()),
            "SysPilot 0.1.0 (service, up 2m 5s)\n\
             \x20 Windows build  26100\n\
             \x20 Driver         PawnIO isn't installed. Get it from https://pawnio.eu/\n\
             \x20 Clients        1 subscribed, sampling sensors\n\
             \x20 Sensor logs    C:\\ProgramData\\SysPilot\\logs\n\
             \x20 Updates        notify, hasn't checked yet\n\
             Features\n\
             \x20  no  Fan speeds (needs PawnIO)\n\
             Power\n\
             \x20 Plan           Balanced (plugged in)\n\
             \x20 Hibernation    on, fast startup off\n\
             Time and language\n\
             \x20 Time zone      UTC (set automatically: off)\n\
             \x20 Clock          set automatically: on, not synced by SysPilot yet\n\
             Problems\n\
             \x20 ! Settings couldn't be saved to disk: disk full\n"
        );
    }

    #[test]
    fn the_update_line_says_the_mode_and_where_things_stand() {
        let line =
            |mode, state, checked_unix| update_line(&UpdateStatus { mode, state, checked_unix });
        let found = UpdateState::Available { version: "0.2.1".into() };
        let failed = UpdateState::Failed {
            reason: UpdateFailure::Unreachable(NetworkProblem::NameNotFound),
        };
        assert_eq!(line(UpdateMode::Notify, UpdateState::Idle, Some(1)), "notify, up to date");
        assert_eq!(line(UpdateMode::Off, UpdateState::Idle, None), "off, not checking");
        assert_eq!(line(UpdateMode::Notify, UpdateState::Idle, None), "notify, hasn't checked yet");
        assert_eq!(line(UpdateMode::Off, UpdateState::Idle, Some(1)), "off, up to date");
        assert_eq!(
            line(UpdateMode::Automatic, UpdateState::Checking, None),
            "automatic, checking for a new version"
        );
        assert_eq!(line(UpdateMode::Notify, found, Some(1)), "notify, version 0.2.1 is available");
        assert_eq!(
            line(UpdateMode::Automatic, UpdateState::Installing, Some(1)),
            "automatic, installing a new version"
        );
        assert_eq!(
            line(UpdateMode::Notify, failed, None),
            "notify, failed: github.com couldn't be reached: the server's name couldn't be found; is this PC online?"
        );
        assert_eq!(
            line(UpdateMode::Automatic, UpdateState::Unavailable, None),
            "this copy doesn't update itself"
        );
    }

    /// `enable a b c` is one change: with `b` refused, the user is told
    /// that `a` and `c` were not turned on either.
    #[test]
    fn a_refused_enable_or_disable_of_several_says_nothing_was_changed() {
        let refusal = "There is no tweak with the ID privacy.nope.";
        assert_eq!(
            refused_as_one_change(3, refusal),
            "There is no tweak with the ID privacy.nope.\nNothing was changed."
        );
        assert_eq!(refused_as_one_change(1, refusal), refusal, "(one ID): only the error");
        assert_eq!(turned(true), "Turned on");
        assert_eq!(turned(false), "Turned off");
    }

    /// `update --check` printed "..., failed: ..." and exited 0 when the check
    /// failed, so a script could not tell it from an up-to-date copy.
    #[test]
    fn a_failed_update_check_is_an_error_and_any_other_outcome_is_not() {
        let status =
            |state| UpdateStatus { mode: UpdateMode::Notify, state, checked_unix: Some(1) };
        let failed = UpdateState::Failed {
            reason: UpdateFailure::Unreachable(NetworkProblem::NameNotFound),
        };
        assert_eq!(
            check_outcome(&status(failed)),
            Err("notify, failed: github.com couldn't be reached: the server's name couldn't be found; is this PC online?".to_owned())
        );
        assert_eq!(check_outcome(&status(UpdateState::Idle)), Ok("notify, up to date\n".into()));
        let found = UpdateState::Available { version: "0.2.1".into() };
        assert_eq!(
            check_outcome(&status(found)),
            Ok("notify, version 0.2.1 is available\n".into())
        );
    }

    fn fan_channel(pwm: u8, label: &str, phase: FanPhase, duty: Option<u8>) -> FanChannelStatus {
        FanChannelStatus {
            channel: format!("board.pwm{pwm}"),
            label: label.into(),
            curve: vec![syspilot_proto::profile::CurvePoint(30, 20)],
            active: true,
            target_duty_pct: duty,
            phase,
            ..FanChannelStatus::default()
        }
    }

    #[test]
    fn status_view_says_nothing_about_fans_a_build_without_control_cannot_describe() {
        let text = render_status(&status());
        assert_eq!(
            section(&text, "Fans"),
            None,
            "(status without fan control): expected no Fans section | received:\n{text}"
        );
    }

    #[test]
    fn status_view_lists_each_tuned_device_with_its_changed_values() {
        use syspilot_proto::tuning::{TuningControl, TuningDevice, TuningKind, TuningUnit};
        let untuned = render_status(&status());
        assert_eq!(
            section(&untuned, "Tuning"),
            None,
            "(nothing to tune): expected no Tuning section | received:\n{untuned}"
        );

        let control = |key: &str, unit, default, current| TuningControl {
            key: key.into(),
            kind: TuningKind::PowerLimit,
            state: None,
            unit,
            min: -2000,
            max: 2000,
            step: 1,
            default,
            current,
            wanted: None,
        };
        let device = |name: &str, state, controls| TuningDevice {
            key: "gpu.amd-699f.bus-3".into(),
            name: name.into(),
            interface: "AMD Radeon driver (Overdrive N)".into(),
            controls,
            enabled: true,
            state,
        };
        let mut view = status();
        view.tuning = TuningStatus {
            devices: vec![
                device(
                    "Radeon RX 550 Series",
                    TuningState::Applied,
                    vec![
                        control("power-limit", TuningUnit::Percent, 0, -20),
                        control("core-p7-clock", TuningUnit::Megahertz, 1183, 1183),
                        control("core-p7-voltage", TuningUnit::Millivolt, 1050, 1000),
                    ],
                ),
                device("gpu.amd-0000.bus-9", TuningState::Missing, vec![]),
            ],
            problem: Some("(tuner): expected its report | received: nothing".into()),
        };
        let text = render_status(&view);
        let expected = "Tuning\n\
             \x20 ! (tuner): expected its report | received: nothing\n\
             \x20 Radeon RX 550 Series - setting applied\n\
             \x20   power-limit         -20 % (default 0 %)\n\
             \x20   core-p7-voltage     1000 mV (default 1050 mV)\n\
             \x20 gpu.amd-0000.bus-9 - setting for a device that isn't there\n";
        assert_eq!(
            section(&text, "Tuning"),
            Some(expected),
            "(tuning section): expected only the changed values | received:\n{text}"
        );
    }

    #[test]
    fn status_view_lists_each_fan_with_what_it_is_doing() {
        let mut view = status();
        let failing = FanChannelStatus {
            problem: Some(syspilot_proto::message::FanProblem::Technical(
                "cpu.temp has no reading".into(),
            )),
            ..fan_channel(3, "Case fan", FanPhase::FailSafe, Some(100))
        };
        view.fans = FanStatus {
            availability: FanAvailability::Controllable,
            board: "ACME B550".into(),
            channels: vec![
                fan_channel(1, "CPU fan", FanPhase::Manual, Some(40)),
                fan_channel(2, "Rear fan", FanPhase::Bios, None),
                failing,
            ],
        };
        let text = render_status(&view);
        assert_eq!(
            section(&text, "Fans"),
            Some(
                "Fans (ACME B550)\n\
                 \x20 Control        curves in the profile are followed\n\
                 \x20 board.pwm1    CPU fan - following its curve, asking 40 %\n\
                 \x20 board.pwm2    Rear fan - BIOS control, curve waiting for sensors\n\
                 \x20 board.pwm3    Case fan - full speed because a sensor failed, asking 100 % (cpu.temp has no reading)\n"
            ),
            "(fans section): expected each fan with what it is doing | received:\n{text}"
        );
    }

    #[test]
    fn status_view_gives_the_reason_a_board_is_read_only() {
        let mut view = status();
        view.fans = FanStatus {
            availability: FanAvailability::ReadOnly { reason: FanReadOnly::NotValidated },
            board: "ACME A320".into(),
            channels: vec![FanChannelStatus {
                curve: Vec::new(),
                active: false,
                ..fan_channel(1, "CPU fan", FanPhase::Bios, None)
            }],
        };
        let text = render_status(&view);
        assert_eq!(
            section(&text, "Fans"),
            Some(
                "Fans (ACME A320)\n\
                 \x20 Control        read-only: the board's entry hasn't been validated\n\
                 \x20 board.pwm1    CPU fan - BIOS control\n"
            ),
            "(fans section of a read-only board): expected the reason | received:\n{text}"
        );
    }

    #[test]
    fn driver_states_read_as_sentences() {
        let url = "https://pawnio.eu/";
        assert_eq!(
            driver_line(&DriverState::Ready { version: "2.2.0".into() }, url),
            "PawnIO 2.2.0"
        );
        let old = DriverState::TooOld { version: "1.0".into(), required: "2.0".into() };
        assert_eq!(
            driver_line(&old, url),
            "PawnIO 1.0 is too old; 2.0 or later is needed. Update it from https://pawnio.eu/",
            "(PawnIO 1.0, 2.0 needed): expected the update pointer"
        );
        let failed = DriverState::Failed { error: "access denied".into() };
        assert_eq!(driver_line(&failed, url), "PawnIO is installed but not usable: access denied");
    }

    fn entry(id: &str, enabled: bool, state: ActionState) -> EntryStatus {
        EntryStatus {
            id: id.into(),
            enabled,
            state,
            actions: vec![ActionStatus { state: ActionState::Compliant, current: "1".into() }],
            drift_count: 0,
            last_drift_unix: None,
            choice: None,
        }
    }

    const CATALOG: &str = r#"
[[tweak]]
id = "privacy.ads"
title = "Turn off the advertising ID"
summary = "Stops apps from using your advertising ID."
level = "simple"
category = "privacy"
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "user", key = 'Software\Example', name = "Enabled", data = { dword = 0 } }

[[tweak]]
id = "security.check"
title = "Secure Boot is on"
summary = "Reports whether Secure Boot is on."
level = "advanced"
category = "security"
direction = "hardens"
audit = true
source = "https://learn.microsoft.com/windows/"
[[tweak.action]]
registry = { scope = "machine", key = 'SYSTEM\Example', name = "Enabled", data = { dword = 1 } }
"#;

    #[test]
    fn list_aligns_columns_and_names_custom_actions() {
        let catalog = Catalog::parse(CATALOG).unwrap();
        let states = [
            entry("privacy.ads", true, ActionState::Compliant),
            entry("security.check", false, ActionState::Different),
            entry("custom.mine", false, ActionState::Unknown),
        ];
        let titles = [("custom.mine".to_owned(), "My action".to_owned())];
        assert_eq!(
            render_list(&catalog, &states, &titles, false),
            "privacy.ads     on         Turn off the advertising ID\n\
             security.check  attention  Secure Boot is on\n\
             custom.mine     off        My action\n"
        );
        assert_eq!(
            render_list(&catalog, &states, &titles, true),
            "privacy.ads  on  Turn off the advertising ID\n"
        );
        assert_eq!(render_list(&catalog, &states[1..], &titles, true), "Nothing is turned on.\n");
    }

    #[test]
    fn every_state_has_a_label() {
        let label = |enabled, state| state_label(&entry("x.y", enabled, state), false);
        assert_eq!(label(false, ActionState::Compliant), "off (already set)");
        assert_eq!(label(true, ActionState::Different), "on (not applied yet)");
        assert_eq!(
            label(true, ActionState::Contested { retry_in_secs: 125 }),
            "contested (tries again in 2m 5s)"
        );
        assert_eq!(
            label(
                true,
                ActionState::NotEnforceable {
                    reason: SystemError {
                        context: "x".into(),
                        kind: SystemErrorKind::AccessDenied,
                        code: 5,
                    }
                }
            ),
            "blocked by Windows"
        );
        assert_eq!(
            label(true, ActionState::Failed { error: Failure::Stated("x".into()) }),
            "failed"
        );
        assert_eq!(label(true, ActionState::Unknown), "on (can't check)");
        // Regression test: a check that couldn't read its setting said "unknown".
        assert_eq!(
            state_label(&entry("security.check", false, ActionState::Unknown), true),
            "can't check"
        );
        assert_eq!(
            label(false, ActionState::NotApplicable { reason: Inapplicable::NoPlanHasSetting }),
            "n/a"
        );
        assert_eq!(state_label(&entry("x.y", false, ActionState::Compliant), true), "ok");
    }

    /// `show` gets the catalog as the service sends it: without its texts.
    #[test]
    fn show_fills_in_the_texts_the_service_does_not_send() {
        let described = syspilot_text::catalog::english();
        let sent = described.clone().without_texts();
        let expected = described.get("updates.defer-feature").unwrap();
        assert_eq!(
            sent.get(&expected.id).map(|tweak| tweak.summary.as_str()),
            Some(""),
            "(catalog as sent): expected no summary"
        );

        let shown = render_tweak(&described_tweak(sent.clone(), &expected.id).unwrap(), None);
        for (field, text) in [
            ("summary", &expected.summary),
            ("detail", &expected.detail),
            ("source", &expected.source),
        ] {
            assert!(
                shown.contains(text.as_str()),
                "(show, {field}): expected {text:?} | received:\n{shown}"
            );
        }
        assert_eq!(
            described_tweak(sent, "no.such-tweak"),
            Err("There is no tweak with the ID no.such-tweak. See `list`.".to_owned())
        );
    }

    #[test]
    fn tweak_view_lists_fields_and_current_values() {
        let catalog = Catalog::parse(CATALOG).unwrap();
        let tweak = catalog.get("privacy.ads").unwrap();
        let mut status = entry("privacy.ads", true, ActionState::Compliant);
        status.drift_count = 2;
        let text = render_tweak(tweak, Some(&status));
        assert_eq!(
            text,
            "Turn off the advertising ID\n\
             \x20 Stops apps from using your advertising ID.\n\
             \x20 ID           privacy.ads\n\
             \x20 Level        simple\n\
             \x20 Category     privacy\n\
             \x20 Source       https://learn.microsoft.com/windows/\n\
             \x20 State        on\n\
             \x20 Restored     2 times after something changed it\n\
             Settings\n\
             \x20 HKCU\\Software\\Example\\Enabled = dword:0\n\
             \x20   now: 1\n",
            "(tweak view with a status): expected the fields, the state and the current value"
        );

        let mut needs_restart = tweak.clone();
        needs_restart.reboot = Reboot::Restart;
        let text = render_tweak(&needs_restart, None);
        assert_eq!(
            text,
            "Turn off the advertising ID\n\
             \x20 Stops apps from using your advertising ID.\n\
             \x20 ID           privacy.ads\n\
             \x20 Level        simple\n\
             \x20 Category     privacy\n\
             \x20 Takes effect after a restart\n\
             \x20 Source       https://learn.microsoft.com/windows/\n\
             Settings\n\
             \x20 HKCU\\Software\\Example\\Enabled = dword:0\n",
            "(tweak view needing a restart, no status): expected the Takes effect line, no State"
        );
    }

    #[test]
    fn choose_takes_an_id_and_a_choice() {
        for line in ["choose", "choose a.b", "choose a.b weekly daily"] {
            let error = parse_words(line).unwrap_err();
            assert!(
                error.contains("(choose): expected an ID and a choice"),
                "({line}): expected what choose takes | received: {error}"
            );
        }
    }

    #[test]
    fn the_choices_of_a_tweak_are_listed_and_the_kept_one_shown() {
        let choices = r#"
[[tweak.choice]]
key = "off"
label = "Off"
effect = "Apps get no ID."
values = [0]
[[tweak.choice]]
key = "on"
label = "On"
effect = "Apps get an ID."
risk = "Less private."
values = [1]
"#;
        let text = CATALOG.replacen(
            "data = { dword = 0 } }\n",
            &format!("data = {{ dword = 0 }} }}\n{choices}"),
            1,
        );
        let text = text.replacen("level = \"simple\"", "level = \"advanced\"", 1);
        let catalog = Catalog::parse(&text).unwrap();
        let mut status = entry("privacy.ads", true, ActionState::Compliant);
        status.choice = Some("on".into());
        assert_eq!(
            render_list(&catalog, std::slice::from_ref(&status), &[], false),
            "privacy.ads  on: on  Turn off the advertising ID\n"
        );
        (status.enabled, status.choice) = (false, None);
        assert_eq!(
            render_list(&catalog, std::slice::from_ref(&status), &[], false),
            "privacy.ads  off  Turn off the advertising ID\n",
            "(left alone at its default): expected no \"already set\""
        );
        (status.enabled, status.choice) = (true, Some("on".into()));
        let shown = render_tweak(catalog.get("privacy.ads").unwrap(), Some(&status));
        for line in [
            "  Choice       off (default): Off. Apps get no ID.\n",
            "  Choice       on: On. Apps get an ID. Less private.\n",
            "  State        on: on\n",
            "  HKCU\\Software\\Example\\Enabled = dword:1\n",
        ] {
            assert!(shown.contains(line), "(show): expected {line:?} | received: {shown}");
        }
    }

    #[test]
    fn history_lines_have_time_kind_id_and_detail() {
        assert_eq!(render_history(&[]), "No events yet.\n");
        let events = [HistoryEvent {
            unix_secs: 1_795_444_745,
            id: "privacy.ads".into(),
            kind: HistoryKind::Restored,
            detail: "was 1".into(),
            note: None,
        }];
        assert_eq!(
            render_history(&events),
            "2026-11-23T14:39:05Z  restored    privacy.ads  was 1\n"
        );
    }

    /// Regression test: the command line printed "reverted" and "refused",
    /// words the glossary replaces with the app's "turned off" and "blocked".
    /// Regression test: counts read "2 time(s)" and "1 tweak(s)".
    #[test]
    fn a_count_takes_the_word_that_agrees_with_it() {
        assert_eq!(plural(1_usize, "time", "times"), "time");
        assert_eq!(plural(0_usize, "time", "times"), "times");
        assert_eq!(plural(2_u32, "tweak", "tweaks"), "tweaks");
    }

    #[test]
    fn history_kinds_use_the_apps_words() {
        let words: Vec<&str> = [
            HistoryKind::Applied,
            HistoryKind::Restored,
            HistoryKind::Reverted,
            HistoryKind::Contested,
            HistoryKind::Refused,
            HistoryKind::Failed,
        ]
        .into_iter()
        .map(history_kind_word)
        .collect();
        assert_eq!(
            words,
            ["applied", "restored", "turned off", "contested", "blocked", "failed"],
            "(history kinds): expected the glossary's words"
        );
    }

    #[test]
    fn a_history_detail_of_several_lines_keeps_them_under_the_first() {
        let events = [HistoryEvent {
            unix_secs: 1_795_444_745,
            id: "power".into(),
            kind: HistoryKind::Failed,
            detail: "Hibernation couldn't be put back: denied\nFast startup couldn't be put back: denied".into(),
            note: None,
        }];
        let received = render_history(&events);
        let head = "2026-11-23T14:39:05Z  failed      power  ";
        let under = " ".repeat(head.len());
        assert_eq!(
            received,
            format!(
                "{head}Hibernation couldn't be put back: denied\n{under}Fast startup couldn't be put back: denied\n"
            ),
            "(two-line detail): expected the second line under the first | received: {received:?}"
        );
    }

    #[test]
    fn a_history_line_without_an_id_is_shown_as_syspilot() {
        let events = [HistoryEvent {
            unix_secs: 1_795_444_745,
            id: String::new(),
            kind: HistoryKind::Failed,
            detail: "The saved original settings couldn't be read".into(),
            note: None,
        }];
        let received = render_history(&events);
        assert_eq!(
            received,
            "2026-11-23T14:39:05Z  failed      syspilot  The saved original settings couldn't be read\n",
            "(empty ID): expected syspilot in the ID column | received: {received:?}"
        );
    }

    #[test]
    fn sensors_are_grouped_by_device_with_units() {
        let sensor = |id, device, label: &str, kind| SensorInfo {
            id,
            device,
            key: format!("k{id}"),
            label: label.into(),
            kind,
            driver: false,
        };
        let list = SensorList {
            generation: 1,
            devices: vec![
                DeviceInfo { name: "Example CPU".into(), class: DeviceClass::Cpu },
                DeviceInfo { name: "Example board".into(), class: DeviceClass::Board },
            ],
            sensors: vec![
                sensor(0, 0, "Package", SensorKind::Temperature),
                sensor(1, 1, "Fan 1", SensorKind::Fan),
                sensor(2, 0, "Load", SensorKind::Load),
            ],
        };
        let samples = [
            Sample { id: 0, value: Some(45.3) },
            Sample { id: 1, value: Some(1234.4) },
            Sample { id: 2, value: None },
        ];
        // Labels are padded to the longest one; readings are right-aligned
        // in twelve columns.
        let expected = [
            "Example CPU",
            "  Package       45.3 °C",
            "  Load                -",
            "Example board",
            "  Fan 1        1234 RPM",
            "",
        ]
        .join("\n");
        assert_eq!(render_sensors(&list, &samples), expected);
        assert_eq!(render_sensors(&SensorList::default(), &[]), "No sensors were found.\n");
    }

    #[test]
    fn byte_readings_are_scaled_and_other_units_are_not() {
        assert_eq!(reading(Some(14_913_462_272.0), "B"), "13.9 GB");
        assert_eq!(reading(Some(968_900_608.0), "B"), "924 MB");
        assert_eq!(reading(Some(170.0), "B/s"), "170 B/s");
        assert_eq!(reading(Some(0.0), "B/s"), "0 B/s");
        assert_eq!(reading(Some(3_500_000.0), "B/s"), "3.3 MB/s");
        assert_eq!(reading(Some(2045.0), "MHz"), "2045 MHz");
        assert_eq!(reading(Some(41.0), "°C"), "41.0 °C");
        assert_eq!(reading(None, "B"), "-");
    }

    #[test]
    fn info_view_of_an_empty_inventory_is_empty() {
        assert_eq!(render_info(&SystemInfo::default()), "");
    }

    #[test]
    fn info_view_calls_the_bios_by_the_glossary_word() {
        // The glossary: "BIOS" is the one word, not "Firmware", in every
        // text a user reads, the command line included.
        let info = SystemInfo {
            summary: SystemSummary {
                bios: "Example BIOS 1.20 (2026-03-14)".into(),
                ..SystemSummary::default()
            },
            sections: Vec::new(),
        };
        let received = render_info(&info);
        assert_eq!(
            received, "BIOS       Example BIOS 1.20 (2026-03-14)\n",
            "(info): expected the BIOS line labelled BIOS | received: {received:?}"
        );
    }

    #[test]
    fn info_view_skips_empty_summary_fields() {
        let info = SystemInfo {
            summary: SystemSummary {
                computer: "DESK".into(),
                cpu: "Example CPU".into(),
                memory_bytes: 32 << 30,
                ..SystemSummary::default()
            },
            sections: vec![InfoSection {
                title: "Memory".into(),
                rows: vec![("Slot 1".into(), "16 GiB".into()), ("Slot 12".into(), "16 GiB".into())],
            }],
        };
        assert_eq!(
            render_info(&info),
            "Computer   DESK\n\
             Processor  Example CPU\n\
             Memory     32.0 GiB\n\
             \n\
             Memory\n\
             \x20 Slot 1   16 GiB\n\
             \x20 Slot 12  16 GiB\n"
        );
    }
}
