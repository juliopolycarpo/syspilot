//! Registering and removing the Windows service.
//!
//! `install` registers the executable where it is: copying it into place is
//! the installer script's job. `uninstall` puts every changed setting back
//! before it removes the service and its data.

use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};
use std::{fs, io};

use syspilot_engine::StateStore;
use syspilot_engine::enforcer::REJECTED_APPLIED_STATE_NAME;
use syspilot_engine::win::{self, ScHandle};
use syspilot_proto::message::{Request, Response, StatusProblem};
use syspilot_proto::profile::Profile;
use syspilot_proto::tuning::TuneJob;
use syspilot_proto::win::{OwnedHandle, last_error_code, os_build, wide};
use syspilot_proto::{APP_PREFERENCES_FILE, Client, Instance};
use windows_sys::Win32::Foundation::{
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_EXISTS, ERROR_SERVICE_NOT_ACTIVE,
    ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
    FILE_READ_ATTRIBUTES, FileDispositionInfo, GetFinalPathNameByHandleW,
    SetFileInformationByHandle, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, ControlService, CreateServiceW, DeleteService,
    SC_ACTION, SC_ACTION_NONE, SC_ACTION_RESTART, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW,
    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_RUNNING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
    StartServiceW,
};

use crate::catalog;
use crate::core::Core;
use crate::privilege::is_process_elevated;
use crate::process_native::NativeProcesses;
use crate::process_rules::Rules;
use crate::processes;
use crate::region::{NoRegionRunner, RegionKeeper};
use crate::runtime::NEEDS_ELEVATION;
use crate::storage::{DataDir, FileStore, attributes_of, open_itself};

/// The string in this executable's string table (`assets/strings.rc`) that
/// describes the service, in each language the app speaks.
const DESCRIPTION_STRING: u16 = 101;

/// The service's description as an indirect string, `@<path>,-101`: Windows
/// reads string 101 of `executable` in the language of whoever looks, as it
/// does for its own services.
fn description(executable: &Path) -> String {
    format!("@{},-{DESCRIPTION_STRING}", executable.display())
}
/// How long to wait for the service to start or stop.
const STATE_TIMEOUT: Duration = Duration::from_secs(30);

fn failure(action: &str, code: u32) -> String {
    format!("{action}: {}", io::Error::from_raw_os_error(code as i32))
}

fn open_manager() -> Result<ScHandle, String> {
    ScHandle::open_manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
        .map_err(|code| failure("open the service control manager", code))
}

/// Opens the service of `instance`, or `None` when it is not installed.
fn open_service(manager: &ScHandle, instance: &Instance) -> Result<Option<ScHandle>, String> {
    manager
        .open_service(instance.name(), SERVICE_ALL_ACCESS)
        .map_err(|code| failure("open the service", code))
}

fn current_status(service: &ScHandle) -> Result<SERVICE_STATUS, String> {
    service.status().map_err(|code| failure("query the service", code))
}

/// What the command says when a service that was asked to start is stopped
/// again, from the exit codes of the status it left.
///
/// Only a service that reported a failure of its own
/// (`ERROR_SERVICE_SPECIFIC_ERROR`) has written the reason to the event log.
/// One that never reached `service_main`, such as a file Windows App Control
/// blocked, leaves a Windows code and no event, so the log is not pointed at.
fn stopped_after_starting(win32_exit_code: u32, service_exit_code: u32) -> String {
    const PREFIX: &str = "The service stopped right after starting";
    match win32_exit_code {
        NO_ERROR => format!("{PREFIX} and reported no error."),
        ERROR_SERVICE_SPECIFIC_ERROR => format!(
            "{PREFIX} and reported its own error code {service_exit_code}. The Windows \
             Application event log has the reason."
        ),
        code => format!(
            "{PREFIX}. Windows reported: {}. The service gave no reason of its own, so the \
             Windows Application event log may have none.",
            io::Error::from_raw_os_error(code as i32)
        ),
    }
}

/// Polls until the service reaches `wanted`. Polling is fine here: this is
/// a command the user is watching, not the resident service.
fn wait_for_state(service: &ScHandle, wanted: SERVICE_STATUS_CURRENT_STATE) -> Result<(), String> {
    let deadline = Instant::now() + STATE_TIMEOUT;
    loop {
        let status = current_status(service)?;
        let state = status.dwCurrentState;
        if state == wanted {
            return Ok(());
        }
        // A service that was asked to start and is stopped again has failed.
        if wanted == SERVICE_RUNNING && state == SERVICE_STOPPED {
            return Err(stopped_after_starting(
                status.dwWin32ExitCode,
                status.dwServiceSpecificExitCode,
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "(service state): expected {wanted} within {} seconds | received: {state}",
                STATE_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The command line Windows runs to start the service.
fn service_command_line(executable: &Path, instance: &Instance) -> String {
    format!("\"{}\" service --instance {}", executable.display(), instance.name())
}

/// Whether `executable` may be registered for `instance`.
///
/// The product service must run from under Program Files, where only
/// administrators can replace the file: a LocalSystem service whose binary
/// a standard user can overwrite hands that user the machine. Named
/// instances exist for development and tests and are not restricted.
fn check_location(
    executable: &Path,
    instance: &Instance,
    program_files: &[PathBuf],
) -> Result<(), String> {
    if !instance.is_product() || program_files.iter().any(|root| executable.starts_with(root)) {
        return Ok(());
    }
    Err(format!(
        "(install location): expected the executable under Program Files | received: {}. \
         Copy it there first (the install script does), or pass --instance for a test instance.",
        executable.display()
    ))
}

fn program_files_roots() -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramW6432"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect()
}

fn configure(service: &ScHandle, executable: &Path) -> Result<(), String> {
    let mut description = wide(&description(executable));
    let info = SERVICE_DESCRIPTIONW { lpDescription: description.as_mut_ptr() };
    // SAFETY: `service` is valid; `info` matches the info level and points
    // at a NUL-terminated string that outlives the call.
    if unsafe {
        ChangeServiceConfig2W(
            service.raw(),
            SERVICE_CONFIG_DESCRIPTION,
            ptr::from_ref(&info).cast(),
        )
    } == 0
    {
        return Err(failure("set the service description", last_error_code()));
    }
    // Restart twice after a crash, then stay down: a service that keeps
    // crashing should not keep re-applying settings. The count resets after
    // a day without a crash.
    let mut actions = [
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 },
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30_000 },
        SC_ACTION { Type: SC_ACTION_NONE, Delay: 0 },
    ];
    let recovery = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        lpRebootMsg: ptr::null_mut(),
        lpCommand: ptr::null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `service` is valid; `recovery` matches the info level and
    // points at `actions`, which outlives the call.
    if unsafe {
        ChangeServiceConfig2W(
            service.raw(),
            SERVICE_CONFIG_FAILURE_ACTIONS,
            ptr::from_ref(&recovery).cast(),
        )
    } == 0
    {
        return Err(failure("set the service recovery actions", last_error_code()));
    }
    Ok(())
}

/// Registers the running executable as the service of `instance` (or
/// updates an existing registration) and starts it.
pub fn install(instance: &Instance, start: bool) -> Result<String, String> {
    if !is_process_elevated() {
        return Err(NEEDS_ELEVATION.into());
    }
    let executable =
        std::env::current_exe().map_err(|error| format!("locate this executable: {error}"))?;
    check_location(&executable, instance, &program_files_roots())?;
    DataDir::for_instance(instance).secure()?;

    let manager = open_manager()?;
    let name = wide(instance.name());
    let command_line = wide(&service_command_line(&executable, instance));
    // SAFETY: `manager` is valid; every string is NUL-terminated and
    // outlives the call; null account and password mean LocalSystem.
    let created = unsafe {
        CreateServiceW(
            manager.raw(),
            name.as_ptr(),
            name.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            command_line.as_ptr(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
        )
    };
    // SAFETY: `created` is what `CreateServiceW` just returned and nothing
    // else holds it.
    let (service, verb) = if let Some(created) = unsafe { ScHandle::new(created) } {
        (created, "installed")
    } else {
        match last_error_code() {
            ERROR_SERVICE_EXISTS => {}
            code => return Err(failure("create the service", code)),
        }
        let Some(service) = open_service(&manager, instance)? else {
            return Err("The service is being removed. Try again in a moment.".into());
        };
        // SAFETY: `service` is valid; only the type, start type and binary
        // path are changed, everything else is left as it is.
        let changed = unsafe {
            ChangeServiceConfigW(
                service.raw(),
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_NO_CHANGE,
                command_line.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        };
        if changed == 0 {
            return Err(failure("update the service", last_error_code()));
        }
        (service, "updated")
    };
    configure(&service, &executable)?;

    if !start {
        return Ok(format!("{} service {verb}.", instance.name()));
    }
    // SAFETY: `service` is valid; no arguments are passed.
    if unsafe { StartServiceW(service.raw(), 0, ptr::null()) } == 0 {
        match last_error_code() {
            ERROR_SERVICE_ALREADY_RUNNING => {}
            code => return Err(failure("start the service", code)),
        }
    }
    wait_for_state(&service, SERVICE_RUNNING)?;
    Ok(format!("{} service {verb} and running.", instance.name()))
}

/// Stops the service of `instance` if it is installed and running.
fn stop(service: &ScHandle) -> Result<(), String> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: `service` is valid and `status` a valid out-pointer.
    if unsafe { ControlService(service.raw(), SERVICE_CONTROL_STOP, &mut status) } == 0 {
        match last_error_code() {
            ERROR_SERVICE_NOT_ACTIVE => return Ok(()),
            code => return Err(failure("stop the service", code)),
        }
    }
    wait_for_state(service, SERVICE_STOPPED)
}

/// Whether a console run of `instance` is serving requests.
///
/// A pipe that merely accepts a connection is not enough to tell: a service
/// that has just reported itself stopped keeps its pipe until the process
/// is gone, but it no longer answers. Only an answer counts.
pub(crate) fn console_run_is_active(instance: &Instance) -> bool {
    Client::connect(instance)
        .and_then(|mut client| client.status())
        .is_ok_and(|status| status.console)
}

/// The note for process scheduling settings that couldn't be put back, if
/// any. A failure doesn't stop the uninstall: priority and Efficiency mode
/// end with each program, while an error here would block every removal for
/// as long as one saved state stays unreadable.
fn process_restore_note(restored: Result<(), String>) -> Option<String> {
    restored.err().map(|problem| {
        format!(
            "Priority and Efficiency mode weren't put back for some programs ({problem}). \
             They last until those programs close."
        )
    })
}

/// Puts every changed setting back. Returns a note for each thing that
/// wasn't, and the job that puts tuned devices back to their defaults, which
/// is the caller's to run.
fn revert_everything(
    instance: &Instance,
    data: &DataDir,
) -> Result<(Vec<String>, Option<TuneJob>), String> {
    let catalog = catalog::builtin().map_err(|error| format!("built-in catalog: {error}"))?;
    let store = FileStore::new(data.clone());
    let processes = process_restore_note(
        Rules::load(NativeProcesses, store.clone()).and_then(|mut rules| rules.restore_all()),
    );
    // The power settings are the user's own and stay as they are; only the
    // power options themselves are needed to stop keeping them.
    let power = Box::new(win::WinPowerOptions);
    // So are the time and language settings; this core starts no job.
    let region = RegionKeeper::new(Box::new(win::WinTimeAndLanguage), Box::new(NoRegionRunner));
    let mut core = Core::new(win::os(), power, region, store.clone(), catalog, os_build(), false);
    let tuning = crate::tuning::reset_job(&core.profile().tuning);
    // Asked before the change below, which replaces the profile.
    let unknown_tuning = unknown_tuning_note(&core.problems());
    match core.handle(Request::SetProfile(Profile::default()), true).0 {
        Response::Ok => {
            let enforcer = core.enforcer();
            let pending = pending_note(enforcer.pending_reverts());
            let unknown = unknown_originals_note(enforcer.originals_unread(), &store);
            let notes = [processes, pending, unknown, unknown_tuning];
            Ok((notes.into_iter().flatten().collect(), tuning))
        }
        Response::Refused(error) => {
            Err(format!("restore the settings of {}: {error}", instance.name()))
        }
        _ => Err("(revert): expected Ok or an error from the core".into()),
    }
}

/// Where Windows keeps the user profiles, e.g. `C:\Users`.
fn profiles_root() -> PathBuf {
    // The public profile sits beside the others, and its place is in the
    // environment of every account, LocalSystem's included.
    std::env::var_os("PUBLIC")
        .map(PathBuf::from)
        .and_then(|public| public.parent().map(Path::to_owned))
        .unwrap_or_else(|| {
            let mut root = std::env::var_os("SystemDrive").unwrap_or_else(|| "C:".into());
            root.push(r"\Users");
            PathBuf::from(root)
        })
}

/// The disposition that deletes a file when its last handle closes. The field
/// is a BOOLEAN: one byte, 1 for yes.
const DELETE_ON_CLOSE: FILE_DISPOSITION_INFO = FILE_DISPOSITION_INFO { DeleteFile: 1 };

/// Deletes the file at `path`, and only that file.
///
/// A path can be redirected between a check and the use that follows: a
/// user who owns a folder on the way may swap it for a junction at any
/// moment. So the file is opened first, without following a link, and what
/// the handle refers to is checked and deleted through that same handle.
/// It must be a plain file whose final path is `path` itself (compared
/// without regard to case), which fails when any folder on the way is a
/// link, whenever it became one.
fn remove_file_itself(path: &Path) -> io::Result<()> {
    let os_error = |code: u32| io::Error::from_raw_os_error(code as i32);
    let path_w = wide(&path.to_string_lossy());
    let file = open_itself(&path_w, DELETE | FILE_READ_ATTRIBUTES).map_err(os_error)?;
    let attributes = attributes_of(&file).map_err(os_error)?;
    if attributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(io::Error::other(format!(
            "(preferences file): expected a plain file | received: a link or directory at {}",
            path.display()
        )));
    }
    let text = path.to_string_lossy();
    let expected =
        if text.starts_with(r"\\?\") { text.into_owned() } else { format!(r"\\?\{text}") };
    let found = final_path_of(&file)?;
    if found.to_lowercase() != expected.to_lowercase() {
        return Err(io::Error::other(format!(
            "(preferences file): expected the file at {expected} | received: {found}"
        )));
    }
    let disposition = DELETE_ON_CLOSE;
    // SAFETY: `file` is open with `DELETE`; `disposition` matches the info
    // class and size passed. The file goes when the handle closes.
    let marked = unsafe {
        SetFileInformationByHandle(
            file.raw(),
            FileDispositionInfo,
            ptr::from_ref(&disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if marked == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Where the open `file` really is, as `\\?\C:\...`.
fn final_path_of(file: &OwnedHandle) -> io::Result<String> {
    let mut buffer = vec![0u16; 512];
    loop {
        // SAFETY: `file` is open; `buffer` is writable for its length.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.raw(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                VOLUME_NAME_DOS,
            )
        } as usize;
        match length {
            0 => return Err(io::Error::last_os_error()),
            // Too small: the call says how many units it needs, NUL included.
            needed if needed >= buffer.len() => buffer.resize(needed, 0),
            length => return Ok(String::from_utf16_lossy(&buffer[..length])),
        }
    }
}

/// Removes what the app of `instance` kept for each user under
/// `profiles`: its preferences file and the directory around it. Returns
/// how many users had one.
///
/// This runs as an administrator or LocalSystem inside directories their
/// owners control, so the file goes through [`remove_file_itself`], which
/// follows no link, and its directory only if that leaves it empty.
fn remove_user_preferences(instance: &Instance, profiles: &Path) -> usize {
    let Ok(users) = fs::read_dir(profiles) else { return 0 };
    let mut removed = 0;
    for user in users.flatten() {
        let directory = user.path().join("AppData").join("Local").join(instance.name());
        if remove_file_itself(&directory.join(APP_PREFERENCES_FILE)).is_ok() {
            removed += 1;
            // Fails when anything else is in it, which is then not ours.
            let _ = fs::remove_dir(&directory);
        }
    }
    removed
}

/// Deletes `data` and says what stopped it, if anything did: a user may
/// hold a file open in the logs, which they can read.
fn unremovable_data_note(data: &DataDir) -> Option<String> {
    data.remove()
        .err()
        .map(|error| format!("Some data couldn't be removed ({}: {error}).", data.root().display()))
}

/// Stops and removes the service of `instance` and deletes its data: the
/// profile, the state, the logs, downloaded updates and what the app kept
/// for each user. Unless `keep_tweaks` is set, every setting it changed is
/// restored first.
///
/// With `wait_for_processes`, it also waits (see [`processes::EXIT_WAIT`])
/// until no SysPilot program runs from this executable's folder, and ends
/// those that still do. That is for the installer, which deletes the
/// folder's files and then the folder as soon as this returns: a program
/// still running would hold some of them open and keep the folder from being
/// removed. What was ended, and anything that could not be, is reported on
/// the error output and the removal goes on, so a stuck program cannot keep
/// SysPilot from being removed.
pub fn uninstall(
    instance: &Instance,
    keep_tweaks: bool,
    wait_for_processes: bool,
) -> Result<String, String> {
    if !is_process_elevated() {
        return Err(NEEDS_ELEVATION.into());
    }
    let manager = open_manager()?;
    let service = open_service(&manager, instance)?;
    if let Some(service) = &service {
        stop(service)?;
    }
    // A console run would keep enforcing while this reverts.
    if console_run_is_active(instance) {
        return Err(format!(
            "{} is running in a console. Stop it there first (Ctrl+C).",
            instance.name()
        ));
    }

    let data = DataDir::for_instance(instance);
    let mut notes = Vec::new();
    if !keep_tweaks && data.root().is_dir() {
        // Only act on state from a directory nobody else could have written.
        match data.secure() {
            Ok(()) => {
                let (not_put_back, tuning) = revert_everything(instance, &data)?;
                notes.extend(not_put_back);
                // The values would otherwise stay until the next restart of
                // the machine or the driver.
                if let Some(Err(problem)) = tuning.map(crate::tuning::run_and_wait) {
                    notes.push(format!(
                        "Tuning values weren't put back to their defaults ({problem}). \
                         They last until the machine restarts."
                    ));
                }
            }
            Err(problem) => notes.push(format!("Settings weren't put back. {problem}")),
        }
    }
    // Every note so far says something wasn't put back.
    let all_put_back = notes.is_empty();
    if let Some(service) = &service {
        // SAFETY: `service` is valid.
        if unsafe { DeleteService(service.raw()) } == 0 {
            return Err(failure("remove the service", last_error_code()));
        }
    }
    // After the revert, which may have run the tuner from this folder, and
    // before the data goes, which the programs of the folder may still use.
    if wait_for_processes && let Some(report) = processes::wait_for_own_folder() {
        eprintln!("{report}");
    }
    // The service is gone: failing now would leave the installer rolling back
    // with nothing to bring it back, and a retry could not succeed while a
    // user holds a handle in `logs`. What stays is reported.
    notes.extend(unremovable_data_note(&data));
    remove_user_preferences(instance, &profiles_root());

    let summary = uninstall_summary(service.is_some(), keep_tweaks, all_put_back);
    notes.insert(0, format!("{} {summary}", instance.name()));
    Ok(notes.join("\n"))
}

/// The note for `pending` settings that couldn't be put back now, if any.
fn pending_note(pending: usize) -> Option<String> {
    match pending {
        0 => None,
        1 => Some(
            "1 setting couldn't be put back now (it belongs to a user who isn't signed in, \
             or Windows refused the change)."
                .to_owned(),
        ),
        _ => Some(format!(
            "{pending} settings couldn't be put back now (they belong to users who aren't \
             signed in, or Windows refused the change)."
        )),
    }
}

/// The note for settings nobody can put back because their original values
/// aren't known: `applied.toml` is `unread`, or a damaged one was set aside,
/// now or by an earlier start. They would otherwise count as put back.
fn unknown_originals_note(unread: bool, store: &impl StateStore) -> Option<String> {
    // One that can't be read is there too.
    let set_aside = store.read(REJECTED_APPLIED_STATE_NAME) != Ok(None);
    (unread || set_aside).then(|| {
        "Some original values couldn't be read, so settings SysPilot changed may stay changed."
            .to_owned()
    })
}

/// The note for tuned devices nobody can put back because the profile that
/// names them was damaged and set aside.
fn unknown_tuning_note(problems: &[StatusProblem]) -> Option<String> {
    problems.iter().any(|problem| matches!(problem, StatusProblem::ProfileSetAside { .. })).then(
        || {
            "The saved profile couldn't be read, so tuning values may last until the machine \
             restarts."
                .to_owned()
        },
    )
}

/// The first line of what `uninstall` reports. It says the settings were
/// put back only when `all_put_back`: otherwise the notes after it say
/// what wasn't.
fn uninstall_summary(removed_service: bool, keep_tweaks: bool, all_put_back: bool) -> &'static str {
    match (removed_service, keep_tweaks) {
        (true, false) if all_put_back => "service removed and settings put back.",
        (true, false) => "service removed. Some settings weren't put back:",
        (true, true) => "service removed. Settings were left as they are.",
        (false, _) => "wasn't installed as a service.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_engine::store::MemoryStateStore;

    /// Regression test: the summary said "settings restored" above the
    /// notes that said some weren't.
    #[test]
    fn the_summary_says_settings_were_put_back_only_when_they_were() {
        assert_eq!(uninstall_summary(true, false, true), "service removed and settings put back.");
        assert_eq!(
            uninstall_summary(true, false, false),
            "service removed. Some settings weren't put back:"
        );
        assert_eq!(
            uninstall_summary(true, true, true),
            "service removed. Settings were left as they are."
        );
    }

    /// Regression test: one pending setting read "1 setting(s) ... (they
    /// belong to users ...)".
    #[test]
    fn a_pending_note_agrees_with_its_count() {
        assert_eq!(pending_note(0), None);
        let one = pending_note(1).unwrap_or_default();
        assert!(
            one.starts_with("1 setting couldn't") && one.contains("it belongs to a user"),
            "{one}"
        );
        let three = pending_note(3).unwrap_or_default();
        assert!(
            three.starts_with("3 settings couldn't") && three.contains("they belong"),
            "{three}"
        );
    }

    /// Regression test: with the originals unread or set aside nothing was
    /// put back or pending, and the summary said everything was put back.
    #[test]
    fn unknown_originals_are_a_note() {
        let store = MemoryStateStore::default();
        assert_eq!(unknown_originals_note(false, &store), None, "(all known): expected no note");

        let expected = "may stay changed";
        let unread = unknown_originals_note(true, &store);
        assert!(
            unread.as_deref().is_some_and(|note| note.contains(expected)),
            "(applied.toml unread): expected a note with {expected:?} | received: {unread:?}"
        );
        store.save_bytes(REJECTED_APPLIED_STATE_NAME, b"damaged");
        let aside = unknown_originals_note(false, &store);
        assert!(
            aside.as_deref().is_some_and(|note| note.contains(expected)),
            "(applied.toml set aside): expected a note with {expected:?} | received: {aside:?}"
        );
    }

    /// Regression test: with a damaged profile no device was known to be
    /// tuned, and the summary said everything was put back.
    #[test]
    fn a_profile_set_aside_is_a_note_about_tuning() {
        let detail = || "damaged".to_owned();
        let aside = StatusProblem::ProfileSetAside {
            kept: "profile.rejected.toml".into(),
            detail: detail(),
        };
        let note = unknown_tuning_note(&[aside]);
        assert!(
            note.as_deref().is_some_and(|note| note.contains("tuning values")),
            "(profile set aside): expected a note about tuning | received: {note:?}"
        );
        let other = StatusProblem::NotSaved { detail: detail() };
        assert_eq!(unknown_tuning_note(&[other]), None, "(another problem): expected no note");
    }

    /// Regression test: a process restoration that failed stopped the
    /// uninstall, and an unreadable saved state stopped every later one too.
    #[test]
    fn a_failed_process_restoration_is_a_note() {
        assert_eq!(process_restore_note(Ok(())), None);
        let note = process_restore_note(Err("process-rules.state: damaged".into()));
        assert!(
            note.as_deref().is_some_and(|note| note.contains("process-rules.state: damaged")
                && note.contains("until those programs close")),
            "(process restoration note): expected the problem and when it ends | received: {note:?}"
        );
    }
    use crate::testing::make_junction;

    #[test]
    fn the_description_points_windows_at_the_string_table_of_the_executable() {
        let executable = Path::new(r"C:\Program Files\SysPilot\syspilot-svc.exe");
        assert_eq!(
            description(executable),
            r"@C:\Program Files\SysPilot\syspilot-svc.exe,-101",
            "(service description): expected an indirect string to string 101"
        );
    }

    #[test]
    fn delete_on_close_is_the_one_byte_the_kernel_reads() {
        assert_eq!(
            size_of::<FILE_DISPOSITION_INFO>(),
            1,
            "(FILE_DISPOSITION_INFO size): expected 1 byte"
        );
        // SAFETY: the structure is one initialised byte with no padding.
        let byte = unsafe { *ptr::from_ref(&DELETE_ON_CLOSE).cast::<u8>() };
        assert_eq!(byte, 1, "(DeleteFile byte): expected 1 | received: {byte}");
    }

    fn roots() -> Vec<PathBuf> {
        vec![PathBuf::from(r"C:\Program Files")]
    }

    #[test]
    fn command_line_quotes_the_path_and_names_the_instance() {
        let instance = Instance::named("SysPilot-Test").unwrap();
        let line = service_command_line(
            Path::new(r"C:\Program Files\SysPilot\syspilot-svc.exe"),
            &instance,
        );
        assert_eq!(
            line,
            r#""C:\Program Files\SysPilot\syspilot-svc.exe" service --instance SysPilot-Test"#
        );
    }

    #[test]
    fn a_service_that_stopped_after_starting_says_what_its_exit_codes_mean() {
        // (Win32 exit code, service-specific exit code, parts the text must
        // have, parts it must not have)
        let cases: [(u32, u32, &[&str], &[&str]); 4] = [
            (NO_ERROR, 0, &["stopped right after starting and reported no error."], &["event log"]),
            (
                ERROR_SERVICE_SPECIFIC_ERROR,
                7,
                &["reported its own error code 7", "Application event log has the reason"],
                &["os error"],
            ),
            // ERROR_PROCESS_ABORTED: the process ended without reporting.
            (1067, 0, &["Windows reported: ", "os error 1067", "gave no reason of its own"], &[]),
            // ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION: Windows App Control.
            (4551, 0, &["os error 4551", "gave no reason of its own"], &["has the reason"]),
        ];
        for (win32, specific, wanted, unwanted) in cases {
            let text = stopped_after_starting(win32, specific);
            assert!(
                text.starts_with("The service stopped right after starting"),
                "(exit codes {win32}/{specific}): expected the sentence to start with the state | received: {text}"
            );
            for part in wanted {
                assert!(
                    text.contains(part),
                    "(exit codes {win32}/{specific}): expected {part:?} | received: {text}"
                );
            }
            for part in unwanted {
                assert!(
                    !text.contains(part),
                    "(exit codes {win32}/{specific}): expected no {part:?} | received: {text}"
                );
            }
        }
    }

    #[test]
    fn product_service_must_live_under_program_files() {
        let product = Instance::product();
        let inside = Path::new(r"C:\Program Files\SysPilot\syspilot-svc.exe");
        let outside = Path::new(r"C:\Users\someone\Downloads\syspilot-svc.exe");
        assert_eq!(check_location(inside, &product, &roots()), Ok(()));
        let problem = check_location(outside, &product, &roots()).unwrap_err();
        assert!(
            problem.starts_with("(install location): expected the executable under Program Files"),
            "{problem}"
        );
        assert!(problem.contains(r"C:\Users\someone\Downloads\syspilot-svc.exe"), "{problem}");
    }

    #[test]
    fn similarly_named_directory_is_not_program_files() {
        let impostor = Path::new(r"C:\Program Files Evil\syspilot-svc.exe");
        let problem = check_location(impostor, &Instance::product(), &roots());
        assert_eq!(
            problem,
            Err("(install location): expected the executable under Program Files | received: \
                 C:\\Program Files Evil\\syspilot-svc.exe. Copy it there first (the install \
                 script does), or pass --instance for a test instance."
                .to_owned()),
            "(location check of a sibling of Program Files)"
        );
    }

    #[test]
    fn test_instances_may_run_from_anywhere() {
        let instance = Instance::named("SysPilot-Test").unwrap();
        let outside = Path::new(r"C:\src\syspilot\target\release\syspilot-svc.exe");
        assert_eq!(check_location(outside, &instance, &roots()), Ok(()));
    }

    #[test]
    fn program_files_is_known_on_this_machine() {
        assert!(!program_files_roots().is_empty());
    }

    /// A stand-in for `C:\Users` under the system temp directory, removed
    /// on drop.
    struct FakeProfiles(PathBuf);

    impl FakeProfiles {
        fn new(tag: &str) -> Self {
            // The temp directory may be spelled with 8.3 short names, while
            // a file's final path never is.
            let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
            let temp = temp.to_string_lossy();
            let temp = temp.strip_prefix(r"\\?\").unwrap_or(&temp);
            let path = PathBuf::from(temp)
                .join(format!("SysPilot-Test-profiles-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        /// The app's directory of `user` for `instance`, created.
        fn app_directory(&self, user: &str, instance: &str) -> PathBuf {
            let directory = self.0.join(user).join("AppData").join("Local").join(instance);
            fs::create_dir_all(&directory).unwrap();
            directory
        }
    }

    impl Drop for FakeProfiles {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn data_a_user_holds_open_is_reported_and_removed_once_released() {
        use std::os::windows::fs::OpenOptionsExt;
        let scratch = FakeProfiles::new("held-data");
        let data = DataDir::at(scratch.0.join("SysPilot-Test.held"));
        fs::create_dir_all(data.logs()).unwrap();
        let log = data.logs().join("held.csv");
        fs::write(&log, "time\n").unwrap();
        // Shared for reading and writing but not for deletion, as a reader
        // that opens a log with a restrictive share mode does.
        let held = fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(&log).unwrap();

        let note = unremovable_data_note(&data).expect("a held file stops the removal");
        let root = data.root().display().to_string();
        assert!(
            note.starts_with("Some data couldn't be removed (") && note.contains(&root),
            "(note): expected the cause and {root} | received: {note}"
        );
        drop(held);
        assert_eq!(unremovable_data_note(&data), None);
        assert!(!data.root().exists());
    }

    #[test]
    fn uninstalling_removes_each_users_preferences_and_nothing_else() {
        let profiles = FakeProfiles::new("preferences");
        let instance = Instance::named("SysPilot-Test.profiles").unwrap();
        let ana = profiles.app_directory("ana", instance.name());
        let bruno = profiles.app_directory("bruno", instance.name());
        let other = profiles.app_directory("ana", "SomethingElse");
        let never_ran = profiles.app_directory("carla", "Unrelated");
        for directory in [&ana, &bruno, &other] {
            fs::write(directory.join(APP_PREFERENCES_FILE), "level = \"simple\"\n").unwrap();
        }
        // Something that is not the app's, in the app's directory.
        fs::write(bruno.join("notes.txt"), "mine").unwrap();

        assert_eq!(remove_user_preferences(&instance, &profiles.0), 2);
        assert!(!ana.exists(), "an emptied directory goes too");
        assert!(!bruno.join(APP_PREFERENCES_FILE).exists());
        assert!(bruno.join("notes.txt").is_file(), "(uninstall): expected a foreign file kept");
        assert!(other.join(APP_PREFERENCES_FILE).is_file(), "another program's file is kept");
        assert!(never_ran.is_dir());
        assert_eq!(remove_user_preferences(&instance, &profiles.0), 0, "nothing is left");
    }

    #[test]
    fn uninstalling_does_not_follow_a_link_in_a_users_profile() {
        let profiles = FakeProfiles::new("link");
        let instance = Instance::named("SysPilot-Test.profiles").unwrap();
        // Where a user would like LocalSystem to delete a file for them.
        let target = profiles.0.join("elsewhere");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join(APP_PREFERENCES_FILE), "not the app's").unwrap();
        let local = profiles.0.join("mallory").join("AppData").join("Local");
        fs::create_dir_all(&local).unwrap();
        make_junction(&local.join(instance.name()), &target);

        assert_eq!(remove_user_preferences(&instance, &profiles.0), 0);
        assert!(target.join(APP_PREFERENCES_FILE).is_file(), "the link's target is untouched");
    }

    #[test]
    fn a_plain_file_is_removed_whatever_the_case_of_its_path() {
        let profiles = FakeProfiles::new("plain");
        let directory = profiles.app_directory("ana", "SysPilot-Test.plain");
        let file = directory.join(APP_PREFERENCES_FILE);
        fs::write(&file, "level = \"simple\"\n").unwrap();
        let shouted = PathBuf::from(file.to_string_lossy().to_uppercase());

        remove_file_itself(&shouted).unwrap();
        assert!(!file.exists(), "(plain file): expected it deleted | received: still there");
        let again = remove_file_itself(&file).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::NotFound, "(missing file): {again}");
    }

    #[test]
    fn a_directory_is_not_removed_as_a_file() {
        let profiles = FakeProfiles::new("directory");
        let directory = profiles.app_directory("ana", "SysPilot-Test.directory");
        let problem = remove_file_itself(&directory).unwrap_err().to_string();
        assert!(problem.starts_with("(preferences file): expected a plain file"), "{problem}");
        assert!(directory.is_dir());
    }

    /// The path of the file is checked as it is used, not before: here the
    /// link already exists when the call starts, which is the state the race
    /// ends in. The race itself, a swap between a check and the delete, is
    /// not reproduced; it cannot happen with the handle open, which is what
    /// this refusal comes from.
    #[test]
    fn a_file_reached_through_a_junction_is_refused_and_kept() {
        let profiles = FakeProfiles::new("through-link");
        let target = profiles.0.join("elsewhere");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join(APP_PREFERENCES_FILE), "not the app's").unwrap();
        let link = profiles.0.join("mallory");
        make_junction(&link, &target);

        let problem = remove_file_itself(&link.join(APP_PREFERENCES_FILE)).unwrap_err();
        assert!(
            problem.to_string().starts_with("(preferences file): expected the file at "),
            "(junction in the path): expected a refusal | received: {problem}"
        );
        assert!(target.join(APP_PREFERENCES_FILE).is_file(), "the link's target is untouched");
    }

    /// `final_path_of` starts with a 512-unit buffer, and the call reports the
    /// size it needs when that is too small. A path past 512 units takes the
    /// resize and a second call.
    #[test]
    fn a_final_path_longer_than_the_first_buffer_is_read_in_full() {
        let profiles = FakeProfiles::new("long-path");
        let mut directory = profiles.0.clone();
        // 100-unit names: each is well under the 255-unit limit for one name.
        while directory.to_string_lossy().encode_utf16().count() <= 600 {
            directory.push("d".repeat(100));
        }
        // Without the verbatim prefix, a path past MAX_PATH is refused.
        let verbatim = |path: &Path| format!(r"\\?\{}", path.display());
        fs::create_dir_all(verbatim(&directory)).unwrap();
        let file = directory.join("long.txt");
        fs::write(verbatim(&file), "x").unwrap();

        let handle = open_itself(&wide(&verbatim(&file)), FILE_READ_ATTRIBUTES)
            .expect("(long path): expected the file to open");
        let found = final_path_of(&handle).unwrap();
        assert!(
            found.encode_utf16().count() > 512,
            "(final path): expected more than 512 UTF-16 units to need the larger buffer | received: {} units",
            found.encode_utf16().count()
        );
        assert_eq!(
            found.to_lowercase(),
            verbatim(&file).to_lowercase(),
            "(final path of a file {} units deep): expected the whole path",
            found.encode_utf16().count()
        );
    }

    #[test]
    fn the_profiles_directory_holds_the_public_profile() {
        assert!(profiles_root().join("Public").is_dir(), "{}", profiles_root().display());
    }
}
