//! Starting other things: an elevated copy of the app, the service
//! installer, a web page, a folder.

use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};

use crate::folder_checks::{open_real_directory, require_volume, windows_volume_serial};
use syspilot_proto::Instance;
use syspilot_proto::message::{ServiceStatus, UpdateState};
use syspilot_proto::update::{COMPANION_EXECUTABLE, CompanionTheme};
use syspilot_proto::win::{
    OwnedHandle, SecurityDescriptor, create_dir_with, current_process_token,
    is_owned_by_system_or_administrators, last_error_code, program_data_directory,
    token_is_elevated, wide,
};
use syspilot_text::LanguageChoice;
use windows_sys::Win32::Foundation::SetLastError;
use windows_sys::Win32::Security::Authorization::{SE_KERNEL_OBJECT, SetSecurityInfo};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, WRITE_DAC,
};
use windows_sys::Win32::UI::Shell::{
    SE_ERR_ACCESSDENIED, SE_ERR_ASSOCINCOMPLETE, SE_ERR_DDEBUSY, SE_ERR_DDEFAIL, SE_ERR_DDETIMEOUT,
    SE_ERR_DLLNOTFOUND, SE_ERR_FNF, SE_ERR_NOASSOC, SE_ERR_OOM, SE_ERR_PNF, SE_ERR_SHARE,
    ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// Argument [`relaunch_elevated`] adds, so the copy it starts knows it was
/// started for elevation and does not ask again if Windows did not elevate it.
pub const RELAUNCHED_ARGUMENT: &str = "--elevated-restart";

/// File name of the service executable, expected next to the app.
const SERVICE_EXECUTABLE: &str = "syspilot-svc.exe";

/// The folder of the update companion's copy, in the data directory.
const COMPANION_FOLDER: &str = "companion";

/// File name of the window icon, expected next to the app.
const ICON_FILE: &str = "syspilot.ico";

/// Why something couldn't be started or opened, as data the app words in its
/// language ([`crate::model::launch_error_text`]). [`std::fmt::Display`] is
/// the English of the tests and the log.
#[derive(Debug)]
pub enum LaunchError {
    /// Windows refused with this Win32 error code; Windows words it.
    Windows(u32),
    /// `ShellExecuteW` failed with this result and no Windows error behind it.
    Shell(ShellFailure, usize),
    /// The service executable isn't next to the app.
    ServiceMissing,
    /// The folder to open isn't there yet.
    FolderMissing(String),
    /// Anything else, in technical words: a link that isn't an https://
    /// address, or the app's own path that couldn't be read.
    Other(io::Error),
}

/// A failure `ShellExecuteW` reports by its result alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFailure {
    /// Windows ran out of memory.
    OutOfMemory,
    /// The file is in use by another program.
    FileInUse,
    /// No program is set to open this kind of file.
    NoProgram,
    /// The program for this kind of file isn't set up correctly.
    ProgramNotSetUp,
    /// The program for this kind of file didn't answer.
    NoAnswer,
    /// A library the program needs wasn't found.
    LibraryMissing,
    /// Any other result.
    Unknown,
}

impl ShellFailure {
    /// The failure in English, as a sentence.
    pub fn english(self) -> &'static str {
        match self {
            Self::OutOfMemory => "Windows ran out of memory.",
            Self::FileInUse => "The file is in use by another program.",
            Self::NoProgram => "No program is set to open this kind of file.",
            Self::ProgramNotSetUp => "The program for this kind of file isn't set up correctly.",
            Self::NoAnswer => "The program for this kind of file didn't answer.",
            Self::LibraryMissing => "A library the program needs wasn't found.",
            Self::Unknown => "Windows couldn't start it.",
        }
    }
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Windows(code) => {
                #[expect(
                    clippy::cast_possible_wrap,
                    reason = "a Win32 error code, as std reads one"
                )]
                let code = *code as i32;
                write!(f, "{}", io::Error::from_raw_os_error(code))
            }
            Self::Shell(failure, code) => {
                write!(f, "{} (ShellExecute result {code})", failure.english())
            }
            Self::ServiceMissing => write!(f, "{SERVICE_EXECUTABLE} isn't next to the app"),
            Self::FolderMissing(folder) => write!(f, "The folder {folder} doesn't exist yet."),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl From<io::Error> for LaunchError {
    fn from(error: io::Error) -> Self {
        match error.raw_os_error().and_then(|code| u32::try_from(code).ok()) {
            Some(code) => Self::Windows(code),
            None => Self::Other(error),
        }
    }
}

/// Where the icon file is if it sits beside `executable`.
fn icon_beside(executable: &Path) -> Option<String> {
    let icon = executable.with_file_name(ICON_FILE);
    if icon.is_file() { icon.to_str().map(str::to_owned) } else { None }
}

/// The window icon's path, or `None` when the file is not beside the app
/// (the window then keeps the default icon). The toolkit wants a path
/// that lives as long as the program, so it is looked up once and kept.
pub fn window_icon() -> Option<&'static str> {
    static ICON: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ICON.get_or_init(|| icon_beside(&std::env::current_exe().ok()?)).as_deref()
}

/// Quotes one argument the way `CommandLineToArgvW` splits it again.
fn quote_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for character in argument.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote would escape it: double them.
                quoted.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        quoted.push(character);
    }
    // Likewise before the closing quote.
    quoted.extend(std::iter::repeat_n('\\', backslashes));
    quoted.push('"');
    quoted
}

/// Joins arguments into one command-line tail.
fn join_arguments(arguments: &[String]) -> String {
    arguments.iter().map(|argument| quote_argument(argument)).collect::<Vec<_>>().join(" ")
}

/// Whether `link` is a web address the app is willing to open. Links come
/// from the catalog and the service; anything but HTTPS is not followed.
fn is_web_link(link: &str) -> bool {
    link.strip_prefix("https://")
        .is_some_and(|rest| !rest.is_empty() && !rest.contains(char::is_whitespace))
}

fn shell_execute(verb: &str, file: &str, parameters: &str) -> Result<(), LaunchError> {
    let (verb, file, parameters) = (wide(verb), wide(file), wide(parameters));
    // SAFETY: trivially safe; it only sets this thread's last error. Cleared so
    // that what is read after the call is the call's own and not an older one.
    unsafe { SetLastError(0) };
    // SAFETY: the three strings are NUL-terminated buffers that outlive the
    // call; the remaining pointers are optional and null.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            parameters.as_ptr(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    // Read at once, before anything else can replace it.
    shell_execute_outcome(result as usize, last_error_code())
}

/// What `ShellExecuteW` returned and the last error it left, as a result.
///
/// It reports success as a value above 32 and failure as a code of 32 or
/// less (`SE_ERR_*`, some of them also Win32 error numbers). It does not
/// always set the last error: the value can be 0 (nothing was set) or left
/// over from an earlier call, so the code is the answer unless Windows says
/// more. A refused consent prompt is the case that does set one: the code is
/// `SE_ERR_ACCESSDENIED` and the last error `ERROR_CANCELLED`, which says
/// "canceled by the user" where the code says "access denied".
fn shell_execute_outcome(code: usize, last_error: u32) -> Result<(), LaunchError> {
    if code > 32 {
        return Ok(());
    }
    if last_error != 0 {
        return Err(LaunchError::Windows(last_error));
    }
    // At most 32 here, so it fits.
    let result = u32::try_from(code).unwrap_or(u32::MAX);
    let failure = match result {
        // These three are Win32 error numbers as well: Windows words them.
        SE_ERR_FNF | SE_ERR_PNF | SE_ERR_ACCESSDENIED => return Err(LaunchError::Windows(result)),
        0 | SE_ERR_OOM => ShellFailure::OutOfMemory,
        SE_ERR_SHARE => ShellFailure::FileInUse,
        SE_ERR_NOASSOC => ShellFailure::NoProgram,
        SE_ERR_ASSOCINCOMPLETE => ShellFailure::ProgramNotSetUp,
        SE_ERR_DDEBUSY | SE_ERR_DDEFAIL | SE_ERR_DDETIMEOUT => ShellFailure::NoAnswer,
        SE_ERR_DLLNOTFOUND => ShellFailure::LibraryMissing,
        _ => ShellFailure::Unknown,
    };
    Err(LaunchError::Shell(failure, code))
}

/// Whether this process runs with an elevated (full administrator) token.
/// An administrator who has not elevated gets `false`, like a standard user.
pub fn is_elevated() -> bool {
    current_process_token().and_then(|token| token_is_elevated(&token)).unwrap_or(false)
}

/// The arguments for the elevated copy: the given ones plus
/// [`RELAUNCHED_ARGUMENT`], once.
fn elevated_arguments(arguments: &[String]) -> Vec<String> {
    let mut carried = arguments.to_vec();
    if !carried.iter().any(|argument| argument == RELAUNCHED_ARGUMENT) {
        carried.push(RELAUNCHED_ARGUMENT.to_owned());
    }
    carried
}

/// Starts this executable again with administrator rights and the given
/// arguments. Windows asks for consent; a refusal is an error.
pub fn relaunch_elevated(arguments: &[String]) -> Result<(), LaunchError> {
    let executable = std::env::current_exe()?;
    let carried = elevated_arguments(arguments);
    shell_execute("runas", &executable.to_string_lossy(), &join_arguments(&carried))
}

/// Runs the service executable that sits next to the app with
/// administrator rights, e.g. to install and start the service.
pub fn run_service_command_elevated(arguments: &[String]) -> Result<(), LaunchError> {
    let executable = std::env::current_exe()?.with_file_name(SERVICE_EXECUTABLE);
    if !executable.is_file() {
        return Err(LaunchError::ServiceMissing);
    }
    shell_execute("runas", &executable.to_string_lossy(), &join_arguments(arguments))
}

/// What the update companion is told about an update it is to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handover {
    /// The instance being updated.
    pub instance: Instance,
    /// The version that runs now.
    pub from: String,
    /// The version being installed, when a look has found it.
    pub to: Option<String>,
    /// The app's theme, for the companion's window.
    pub theme: CompanionTheme,
    /// The app's language, for the companion's window.
    pub language: LanguageChoice,
}

impl Handover {
    /// The handover for updating `instance`, whose service reports
    /// `status`, from an app in `theme` and `language`. `None` for a copy that
    /// does not update itself.
    pub fn for_update(
        instance: &Instance,
        status: &ServiceStatus,
        theme: CompanionTheme,
        language: LanguageChoice,
    ) -> Option<Self> {
        let to = match &status.update.state {
            UpdateState::Unavailable => return None,
            UpdateState::Available { version } => Some(version.clone()),
            _ => None,
        };
        Some(Self { instance: instance.clone(), from: status.version.clone(), to, theme, language })
    }

    /// The companion's command line, for opening `app` again.
    fn arguments(&self, app: &Path) -> Vec<String> {
        let mut arguments = vec![
            "--instance".to_owned(),
            self.instance.name().to_owned(),
            "--from".to_owned(),
            self.from.clone(),
            "--app".to_owned(),
            app.display().to_string(),
            "--theme".to_owned(),
            self.theme.argument().to_owned(),
            "--language".to_owned(),
            self.language.argument().to_owned(),
        ];
        if let Some(to) = &self.to {
            arguments.extend(["--to".to_owned(), to.clone()]);
        }
        arguments
    }
}

/// The data directory of `instance`, which the service creates and locks
/// down so that only SYSTEM and administrators can write it.
///
/// It is `X:\ProgramData\<instance>` on the drive the kernel says Windows
/// runs from, never a path taken from the environment or from the known
/// folder API. An elevated process takes its variables from the signed-in
/// user's profile, where the user can set `ProgramData`, and also
/// `SystemDrive`, which `SHGetKnownFolderPath` expands the folder with: the
/// answer can then be a UNC share or a volume the user controls. Whether the
/// directory is on the Windows volume is checked on its handle (see
/// [`open_companion_folder`]).
fn data_directory(instance: &Instance) -> io::Result<PathBuf> {
    Ok(program_data_directory()?.join(instance.name()))
}

/// Opens the directory at `directory` itself, and refuses it unless it is a
/// real directory that SYSTEM or Administrators own. `what` names it in the
/// message. The returned handle keeps it in place.
///
/// Existing is not enough. Any user can make folders in `%ProgramData%`, and
/// can put a junction there whose target is a folder that SYSTEM owns; an
/// elevated companion run from a folder the user can write would run whatever
/// the user swapped in, or a DLL they put beside it. So the directory is
/// opened by [`open_real_directory`], which follows no link and holds it, and
/// the owner is read from that same handle. The service gives its directory
/// the Administrators owner, and only an elevated process can.
fn open_privileged_directory(
    directory: &Path,
    what: &str,
    extra_access: u32,
) -> io::Result<OwnedHandle> {
    let handle = open_real_directory(directory, what, extra_access)?;
    if is_owned_by_system_or_administrators(&handle)? {
        Ok(handle)
    } else {
        Err(foreign_owner(directory, what))
    }
}

/// The refusal of a directory that SYSTEM and Administrators don't own.
fn foreign_owner(directory: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "({what} {}): expected owner SYSTEM or Administrators | received: another owner",
            directory.display()
        ),
    )
}

/// The companion's folder, checked and held open together with the data
/// directory around it, so that neither can be replaced while they are held.
#[derive(Debug)]
struct CompanionFolder {
    path: PathBuf,
    _data_directory: OwnedHandle,
    _folder: OwnedHandle,
}

/// Opens the companion's folder in `data_directory`, making it when it is not
/// there. Both must be real directories owned by SYSTEM or Administrators,
/// the folder whether it was there or just made, and on the volume with
/// serial number `volume`, the Windows directory's: a path that leads
/// anywhere else, such as a share or a USB drive, is refused however it is
/// written.
fn open_companion_folder(data_directory: &Path, volume: u32) -> io::Result<CompanionFolder> {
    let data = open_privileged_directory(data_directory, "data directory", 0)?;
    require_volume(&data, volume, "data directory", data_directory)?;
    let path = data_directory.join(COMPANION_FOLDER);
    // Not `create_dir_all`: the data directory exists and is locked down
    // while the service runs. Were it missing, a folder made in its place
    // would take the open permissions of %ProgramData%, and an elevated
    // program must not run what any user could have put there.
    match create_administrators_directory(&path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    // Whatever is at the path now, made by this call or by someone else
    // before it, is looked at through the handle that then holds it. A link
    // or a file is refused here and is never removed.
    let mut folder = open_real_directory(&path, "companion folder", WRITE_DAC)?;
    if !is_owned_by_system_or_administrators(&folder)? {
        // Older versions made this folder with plain `create_dir`, so its owner
        // is the administrator's own account, and that account's unelevated
        // session can rewrite its access list. It sits in the data directory
        // checked above and held open, which only SYSTEM and administrators can
        // write: nobody else can have put it there or can swap it while this
        // runs. Replace it by one that Administrators own.
        drop(folder);
        replace_companion_folder(&path)?;
        folder = open_privileged_directory(&path, "companion folder", WRITE_DAC)?;
    }
    require_volume(&folder, volume, "companion folder", &path)?;
    // The owner says who made the folder, not who can write in it: it
    // inherits the access list of its parent, which is the service's only when
    // the service made that. So the list is set, every time, before anything
    // is copied: SYSTEM and Administrators, nobody else. What was put in the
    // folder before that, by anyone who could write it, is removed.
    secure_companion_folder(&folder, &path)?;
    empty_directory(&path)?;
    Ok(CompanionFolder { path, _data_directory: data, _folder: folder })
}

/// The access list of the companion's folder: SYSTEM and Administrators with
/// full control, passed on to what is made inside, nobody else, and not
/// taking anything from the parent. The shape of the service's
/// (`crates/svc/src/storage.rs`).
const COMPANION_FOLDER_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// The access list inside `descriptor`, for a call that sets it. The pointer
/// lives as long as `descriptor`. Fails when the descriptor has none, and
/// also when it has a null one: a null access list is present but grants
/// everyone full access, which `SetSecurityInfo` would then set on the
/// folder.
fn dacl_of(descriptor: &SecurityDescriptor) -> io::Result<*mut ACL> {
    let mut dacl: *mut ACL = null_mut();
    let (mut present, mut defaulted) = (0, 0);
    // SAFETY: `descriptor` is a valid security descriptor; the three
    // out-pointers are valid.
    let found = unsafe {
        GetSecurityDescriptorDacl(descriptor.raw(), &mut present, &mut dacl, &mut defaulted)
    };
    if found == 0 {
        return Err(io::Error::last_os_error());
    }
    if present == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the descriptor has no access list",
        ));
    }
    if dacl.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the descriptor has a null access list, which gives everyone full access",
        ));
    }
    Ok(dacl)
}

/// Gives the open directory `folder` (opened with `WRITE_DAC`) the
/// [`COMPANION_FOLDER_SDDL`] list, through the handle. Fails, with the reason,
/// when it can't be set.
fn secure_companion_folder(folder: &OwnedHandle, path: &Path) -> io::Result<()> {
    let refused = |error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "(companion folder {}): expected an access list for SYSTEM and Administrators only | received: {error}",
                path.display()
            ),
        )
    };
    let descriptor = SecurityDescriptor::from_sddl(COMPANION_FOLDER_SDDL).map_err(refused)?;
    let dacl = dacl_of(&descriptor).map_err(refused)?;
    // As a kernel object, not a file object: for a file object the call also
    // walks everything already in the folder to pass the list on, and what
    // is in there may have been arranged by whoever could write to it (a
    // hard link is the file it names). The folder is emptied next anyway.
    // SAFETY: `folder` is an open handle with `WRITE_DAC`; `dacl` points into
    // `descriptor`, which outlives the call; owner, group and SACL are not
    // being set.
    let status = unsafe {
        SetSecurityInfo(
            folder.raw(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null(),
        )
    };
    if status == 0 { Ok(()) } else { Err(refused(io::Error::from_raw_os_error(status as i32))) }
}

/// Removes everything inside the directory `path`, not the directory.
/// Nothing is followed: a link, to a file or to a folder, goes as the link and
/// what it points at is left alone, and a real folder goes with what is in it
/// (`remove_dir_all` does the same for links within).
fn empty_directory(path: &Path) -> io::Result<()> {
    let refused = |error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "(companion folder {}): expected it emptied before the copy | received: {error}",
                path.display()
            ),
        )
    };
    for entry in std::fs::read_dir(path).map_err(refused)? {
        let child = entry.map_err(refused)?.path();
        // `symlink_metadata` describes the link itself, not what it leads to.
        let attributes = std::fs::symlink_metadata(&child).map_err(refused)?.file_attributes();
        let is_link = attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        let is_folder = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let removed = match (is_link, is_folder) {
            // A link to a folder is removed like an empty folder.
            (true, true) => std::fs::remove_dir(&child),
            (false, true) => std::fs::remove_dir_all(&child),
            (_, false) => std::fs::remove_file(&child),
        };
        removed.map_err(refused)?;
    }
    Ok(())
}

/// Removes the real directory `path` with what is in it and makes it again
/// with Administrators as the owner. Fails, with the reason, when something
/// in it can't be removed, such as a companion still running from it.
///
/// Nothing is followed: `remove_dir_all` deletes a link inside the folder as
/// the link, never what it points at, so a junction that someone put in there
/// costs only the junction.
fn replace_companion_folder(path: &Path) -> io::Result<()> {
    let refused = |error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "(companion folder {}): expected the folder an older version made replaced | received: {error}",
                path.display()
            ),
        )
    };
    std::fs::remove_dir_all(path).map_err(refused)?;
    create_administrators_directory(path).map_err(refused)
}

/// Makes the directory `path`, owned by Administrators.
///
/// The owner is named because the default is the account that makes it: an
/// elevated administrator on Windows 11 makes folders their own account owns,
/// and their unelevated session, which owns the folder then, can rewrite its
/// access list. The access list itself is inherited from the parent.
fn create_administrators_directory(path: &Path) -> io::Result<()> {
    let descriptor = SecurityDescriptor::from_sddl("O:BA")?;
    // Something already there is refused (`ERROR_ALREADY_EXISTS`): whatever it
    // is, it isn't the folder this made, and its owner is unknown.
    create_dir_with(path, &descriptor)
}

/// The companion's copy, with the folders it sits in held open.
#[derive(Debug)]
struct PlacedCompanion {
    copy: PathBuf,
    /// Kept so that the folders stay as checked until the copy has started.
    _folders: CompanionFolder,
}

/// Copies the companion at `source` into its folder in `data_directory`
/// and returns the copy's path.
///
/// The companion runs from there and not from the installation folder:
/// Windows Installer would find it holding a file it has to replace, and
/// leave the update for a restart.
///
/// The folders are checked through handles that stay open until the returned
/// value drops, which the caller does once the copy has started. The copy and
/// the start still name the file by path, but nothing along that path can be
/// renamed or deleted meanwhile. The folder's access list is set to SYSTEM and
/// Administrators only through its handle, and what was in it is removed,
/// before the copy goes in, so the copy is the only thing there. What remains
/// is the data directory's own access list, which is read as far as its
/// owner and is the service's to have set.
///
/// `volume` is the serial number of the volume the folders must be on.
fn place_companion(
    source: &Path,
    data_directory: &Path,
    volume: u32,
) -> io::Result<PlacedCompanion> {
    if !source.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("(companion): expected {} | received: no such file", source.display()),
        ));
    }
    let folders = open_companion_folder(data_directory, volume)?;
    let copy = folders.path.join(COMPANION_EXECUTABLE);
    // Fails while an earlier companion still runs from the copy; the
    // caller then goes on without one.
    std::fs::copy(source, &copy)?;
    Ok(PlacedCompanion { copy, _folders: folders })
}

/// Starts the update companion for `handover`, from a copy of the one next
/// to the app, with this app's rights.
pub fn start_update_companion(handover: &Handover) -> io::Result<()> {
    let app = std::env::current_exe()?;
    let source = app.with_file_name(COMPANION_EXECUTABLE);
    let data = data_directory(&handover.instance)?;
    let placed = place_companion(&source, &data, windows_volume_serial()?)?;
    let mut command = Command::new(&placed.copy);
    command.args(handover.arguments(&app));
    // Its working folder is its own, so that it holds nothing open in the
    // installation folder.
    if let Some(folder) = placed.copy.parent() {
        command.current_dir(folder);
    }
    // `placed` holds the folders until here: the process has started by the
    // time the function returns.
    command.spawn().map(drop)
}

/// Opens an HTTPS link in the default browser.
pub fn open_web_link(link: &str) -> Result<(), LaunchError> {
    if !is_web_link(link) {
        return Err(LaunchError::Other(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("(link): expected an https:// address | received: {link:?}"),
        )));
    }
    shell_execute("open", link, "")
}

/// Opens a folder in File Explorer.
pub fn open_folder(folder: &str) -> Result<(), LaunchError> {
    if !Path::new(folder).is_dir() {
        return Err(LaunchError::FolderMissing(folder.to_owned()));
    }
    shell_execute("explore", folder, "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder_checks::volume_serial;
    use crate::scratch::{ScratchDirectory, make_junction};
    use std::os::windows::fs::OpenOptionsExt;
    use syspilot_proto::win::LocalMemory;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Security::Authorization::SE_FILE_OBJECT;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::PSECURITY_DESCRIPTOR;
    use windows_sys::core::PWSTR;

    #[test]
    fn the_icon_is_found_only_when_it_is_beside_the_executable() {
        let scratch = ScratchDirectory::new("icon");
        let executable = scratch.path().join("syspilot.exe");
        assert_eq!(icon_beside(&executable), None);

        let icon = scratch.path().join(ICON_FILE);
        std::fs::write(&icon, b"icon").unwrap();
        assert_eq!(icon_beside(&executable).as_deref(), icon.to_str());
    }

    #[test]
    fn plain_arguments_stay_as_they_are() {
        assert_eq!(quote_argument("--instance"), "--instance");
        assert_eq!(quote_argument(r"C:\Tools\app.exe"), r"C:\Tools\app.exe");
    }

    #[test]
    fn arguments_with_spaces_quotes_or_nothing_are_quoted() {
        assert_eq!(quote_argument(""), r#""""#);
        assert_eq!(quote_argument("two words"), r#""two words""#);
        assert_eq!(quote_argument(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_argument(r"C:\Program Files\"), r#""C:\Program Files\\""#);
        assert_eq!(quote_argument(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn arguments_join_with_single_spaces() {
        let arguments = ["--instance".to_owned(), "SysPilot-Test.ui".to_owned(), "a b".to_owned()];
        assert_eq!(join_arguments(&arguments), r#"--instance SysPilot-Test.ui "a b""#);
    }

    #[test]
    fn elevation_is_what_windows_says_of_this_process() {
        // `whoami /groups` lists the integrity level of the token: High
        // (S-1-16-12288) is an elevated administrator.
        let groups = std::process::Command::new("whoami").arg("/groups").output().unwrap();
        let high = String::from_utf8_lossy(&groups.stdout).contains("S-1-16-12288");
        assert_eq!(is_elevated(), high, "(elevation): whoami says high integrity: {high}");
    }

    #[test]
    fn a_result_above_32_is_success_whatever_the_last_error_says() {
        for (code, last_error) in [(33, 0), (42, 0), (33, 5), (usize::MAX, 1223)] {
            let outcome = shell_execute_outcome(code, last_error);
            assert!(
                outcome.is_ok(),
                "(ShellExecute result {code}, last error {last_error}): expected success | received: {outcome:?}"
            );
        }
    }

    /// `ShellExecuteW` reports most failures by the code alone and leaves the
    /// last error at 0, which reads as "The operation completed successfully.
    /// (os error 0)".
    #[test]
    fn a_failure_code_with_no_last_error_says_what_failed() {
        let no_program = shell_execute_outcome(31, 0).unwrap_err();
        assert_eq!(
            no_program.to_string(),
            "No program is set to open this kind of file. (ShellExecute result 31)",
            "(SE_ERR_NOASSOC, last error 0)"
        );
        assert!(
            matches!(no_program, LaunchError::Shell(ShellFailure::NoProgram, 31)),
            "(SE_ERR_NOASSOC): expected the failure as data, not os error 0 | received: {no_program:?}"
        );

        let missing = shell_execute_outcome(2, 0).unwrap_err();
        assert!(
            matches!(missing, LaunchError::Windows(2)),
            "(SE_ERR_FNF, last error 0): expected os error 2 | received: {missing}"
        );
        let denied = shell_execute_outcome(5, 0).unwrap_err();
        assert!(
            matches!(denied, LaunchError::Windows(5)),
            "(SE_ERR_ACCESSDENIED, last error 0): expected os error 5 | received: {denied}"
        );

        let nothing = shell_execute_outcome(0, 0).unwrap_err();
        assert_eq!(
            nothing.to_string(),
            "Windows ran out of memory. (ShellExecute result 0)",
            "(result 0, last error 0)"
        );
        let unknown = shell_execute_outcome(17, 0).unwrap_err();
        assert_eq!(
            unknown.to_string(),
            "Windows couldn't start it. (ShellExecute result 17)",
            "(result 17, last error 0)"
        );
    }

    /// Declining the consent prompt: the code is "access denied", the last
    /// error is what names it.
    #[test]
    fn a_last_error_wins_over_the_code() {
        let refused = shell_execute_outcome(0, 1223).unwrap_err();
        assert!(
            matches!(refused, LaunchError::Windows(1223)),
            "(result 0, ERROR_CANCELLED): expected os error 1223 | received: {refused}"
        );
        let canceled = shell_execute_outcome(5, 1223).unwrap_err();
        assert!(
            matches!(canceled, LaunchError::Windows(1223)),
            "(SE_ERR_ACCESSDENIED, ERROR_CANCELLED): expected os error 1223 | received: {canceled}"
        );
    }

    #[test]
    fn the_elevated_copy_is_marked_once() {
        let given = ["--page".to_owned(), "sensors".to_owned()];
        let marked = elevated_arguments(&given);
        assert_eq!(marked, ["--page", "sensors", RELAUNCHED_ARGUMENT]);
        assert_eq!(elevated_arguments(&marked), marked, "marked twice");
    }

    #[test]
    fn only_https_links_are_followed() {
        assert!(is_web_link("https://pawnio.eu/"));
        assert!(!is_web_link("http://pawnio.eu/"));
        assert!(!is_web_link("https://"));
        assert!(!is_web_link("https://example.com/ & calc.exe"));
        assert!(!is_web_link(r"C:\Windows\System32\calc.exe"));
        assert!(!is_web_link("file:///C:/Windows"));

        let refused = open_web_link("calc.exe").unwrap_err();
        assert!(
            matches!(refused, LaunchError::Other(_)),
            "(link): expected a refusal | received: {refused:?}"
        );
        assert_eq!(
            refused.to_string(),
            "(link): expected an https:// address | received: \"calc.exe\""
        );
    }

    fn status(version: &str, state: UpdateState) -> ServiceStatus {
        let mut status = crate::demo::status(crate::demo::Scenario::Healthy);
        status.version = version.into();
        status.update.state = state;
        status
    }

    #[test]
    fn the_handover_names_both_versions_when_a_look_found_the_new_one() {
        let instance = Instance::named("SysPilot-Test.ui").unwrap();
        let found = UpdateState::Available { version: "0.3.1".into() };
        let handover = Handover::for_update(
            &instance,
            &status("0.3.0", found),
            CompanionTheme::Dark,
            LanguageChoice::PortugueseBrazil,
        )
        .unwrap();
        assert_eq!(
            handover.arguments(Path::new(r"C:\Program Files\SysPilot\syspilot.exe")),
            [
                "--instance",
                "SysPilot-Test.ui",
                "--from",
                "0.3.0",
                "--app",
                r"C:\Program Files\SysPilot\syspilot.exe",
                "--theme",
                "dark",
                "--language",
                "pt-br",
                "--to",
                "0.3.1",
            ]
        );
    }

    #[test]
    fn the_handover_leaves_the_target_out_when_it_is_not_known() {
        let instance = Instance::product();
        let idle = status("0.3.0", UpdateState::Idle);
        let handover =
            Handover::for_update(&instance, &idle, CompanionTheme::System, LanguageChoice::System);
        let handover = handover.expect("(idle): expected a handover");
        assert_eq!(handover.to, None);
        assert!(!handover.arguments(Path::new("a.exe")).contains(&"--to".to_owned()));
    }

    #[test]
    fn a_copy_that_does_not_update_itself_hands_over_nothing() {
        let unavailable = status("0.3.0", UpdateState::Unavailable);
        let handover = Handover::for_update(
            &Instance::product(),
            &unavailable,
            CompanionTheme::System,
            LanguageChoice::System,
        );
        assert_eq!(handover, None);
    }

    #[test]
    fn the_data_directory_is_the_instances_under_program_data() {
        let directory = data_directory(&Instance::named("SysPilot-Test.ui").unwrap()).unwrap();
        let program_data = program_data_directory().unwrap();
        assert!(
            program_data.is_dir(),
            "(ProgramData folder): expected a directory | received: {program_data:?}"
        );
        assert_eq!(directory, program_data.join("SysPilot-Test.ui"));
    }

    /// The child half of the next test: prints what `data_directory` answers
    /// in a process whose `ProgramData` variable points elsewhere.
    const PROGRAM_DATA_CHILD: &str = "SYSPILOT_TEST_PROGRAM_DATA_CHILD";

    /// A user sets `ProgramData` and `SystemDrive` in `HKCU\Environment`, and
    /// an elevated process takes its environment from there. The data
    /// directory followed `ProgramData`, and the known folder API expands
    /// `%SystemDrive%\ProgramData` with `SystemDrive`: `\\localhost\c$`
    /// gave `\\localhost\c$\ProgramData`, `\\?\GLOBALROOT\Device\...` that
    /// prefix, and `Z:` an error.
    #[test]
    fn the_data_directory_ignores_the_variables_the_user_set() {
        let instance = Instance::named("SysPilot-Test.ui").unwrap();
        if std::env::var_os(PROGRAM_DATA_CHILD).is_some() {
            match data_directory(&instance) {
                Ok(directory) => println!("data-directory={}", directory.display()),
                Err(error) => println!("data-directory-error={error}"),
            }
            return;
        }
        let real = data_directory(&instance).unwrap();
        let planted = ScratchDirectory::new("planted-program-data");
        for system_drive in [r"\\localhost\c$", r"\\?\GLOBALROOT\Device\HarddiskVolume3", "Z:"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "launch::tests::the_data_directory_ignores_the_variables_the_user_set",
                    "--nocapture",
                ])
                .env("ProgramData", planted.path())
                .env("SystemDrive", system_drive)
                .env(PROGRAM_DATA_CHILD, "1")
                .output()
                .unwrap();
            let printed = String::from_utf8_lossy(&output.stdout);
            let expected = format!("data-directory={}", real.display());
            assert!(
                printed.lines().any(|line| line == expected),
                "(data directory with ProgramData={} SystemDrive={system_drive}): expected {expected} | received: {printed}",
                planted.path().display()
            );
        }
    }

    /// Makes `path` the way a standard user does, owned by their own account.
    /// The owner is set explicitly because it differs by machine: an elevated
    /// administrator on Windows 11 makes folders their own account owns, and on
    /// Windows Server, as on CI, Administrators does.
    fn make_user_owned_directory(path: &Path) {
        let own_sid = syspilot_engine::win::process_user_sid().unwrap();
        make_directory_with(path, &format!("O:{own_sid}"));
    }

    /// Makes `path` with the owner and access list `sddl` names.
    fn make_directory_with(path: &Path, sddl: &str) {
        let descriptor = SecurityDescriptor::from_sddl(sddl).unwrap();
        let created = create_dir_with(path, &descriptor);
        assert!(
            created.is_ok(),
            "(directory with {sddl}): expected it made | received: {created:?}"
        );
    }

    /// The access list of the directory at `path`, as SDDL.
    fn access_list_of(path: &Path) -> String {
        let handle = open_real_directory(path, "directory", 0).unwrap();
        access_list_through(handle.raw(), path)
    }

    /// The access list of the file at `path`, as SDDL.
    fn access_list_of_file(path: &Path) -> String {
        use std::os::windows::io::AsRawHandle;
        let file = std::fs::File::open(path).unwrap();
        access_list_through(file.as_raw_handle(), path)
    }

    /// The access list of what `handle`, open with `READ_CONTROL`, refers to.
    fn access_list_through(handle: HANDLE, path: &Path) -> String {
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `handle` is open with READ_CONTROL; the out-pointers are
        // valid and the unused ones null.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, 0, "(GetSecurityInfo {}): expected success", path.display());
        // SAFETY: on success `descriptor` is a `LocalAlloc` block that
        // nothing else owns. Owning it frees it when the assertions below
        // fail as well.
        let descriptor = unsafe { LocalMemory::from_raw(descriptor) }.unwrap_or_else(|| {
            panic!("(GetSecurityInfo {}): expected a descriptor", path.display())
        });
        let mut text: PWSTR = null_mut();
        // SAFETY: `descriptor` was returned by the call above and is alive;
        // `text` is a valid out-pointer.
        let converted = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor.as_ptr(),
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                null_mut(),
            )
        };
        assert_ne!(converted, 0, "(SDDL of {}): {}", path.display(), io::Error::last_os_error());
        // SAFETY: on success `text` is a NUL-terminated string allocated with
        // `LocalAlloc`; nothing else owns it.
        let text = unsafe { LocalMemory::from_raw(text) }
            .unwrap_or_else(|| panic!("(SDDL of {}): expected a string", path.display()));
        text.text()
    }

    /// Whether this test run can make directories that Administrators own
    /// (`create_administrators_directory`): an elevated process can, a plain
    /// one can't. The tests that need that say so and stop, as
    /// `crates/engine/tests/os.rs` does.
    fn can_make_administrator_owned_directories() -> bool {
        let elevated = is_elevated();
        if !elevated {
            eprintln!("skipped: needs an elevated terminal to make Administrators-owned folders");
        }
        elevated
    }

    /// A scratch directory with a stand-in companion in it.
    struct CompanionScratch {
        root: PathBuf,
        source: PathBuf,
        /// Removes `root` when the test is done.
        _directory: ScratchDirectory,
    }

    impl CompanionScratch {
        fn new(name: &str) -> Self {
            let directory = ScratchDirectory::new(&format!("companion-{name}"));
            let root = directory.path().to_path_buf();
            let installed = root.join("installed");
            std::fs::create_dir_all(&installed).unwrap();
            let source = installed.join(COMPANION_EXECUTABLE);
            std::fs::write(&source, b"first build").unwrap();
            Self { root, source, _directory: directory }
        }

        /// The serial number of the volume the scratch directory is on, which
        /// stands in for the Windows volume: `%TEMP%` need not be on it.
        fn volume(&self) -> u32 {
            volume_serial(&open_real_directory(&self.root, "scratch directory", 0).unwrap())
                .unwrap()
        }

        /// `place_companion` with this scratch's companion, on its own volume.
        fn place(&self, data: &Path) -> io::Result<PlacedCompanion> {
            place_companion(&self.source, data, self.volume())
        }
    }

    #[test]
    fn the_windows_volume_holds_program_data() {
        // The check at launch compares a data directory's volume with the
        // Windows directory's, so the real one must pass it.
        let program_data =
            open_real_directory(&program_data_directory().unwrap(), "ProgramData", 0).unwrap();
        assert_eq!(
            volume_serial(&program_data).unwrap(),
            windows_volume_serial().unwrap(),
            "(volume of ProgramData): expected the Windows directory's"
        );
    }

    /// A data directory that is on another volume is refused, whatever path
    /// led there: a share or a stick the user controls can hold a folder with
    /// the right owner.
    #[test]
    fn a_data_directory_on_another_volume_than_windows_is_refused() {
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("other-volume");
        let data = scratch.root.join("data");
        create_administrators_directory(&data).unwrap();

        let elsewhere = scratch.volume() ^ 1;
        let refused = place_companion(&scratch.source, &data, elsewhere).unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::PermissionDenied,
            "(other volume): expected PermissionDenied | received: {refused}"
        );
        assert!(
            refused.to_string().contains("expected the volume of the Windows directory"),
            "(other volume): expected the volume rule | received: {refused}"
        );
        assert!(
            !data.join(COMPANION_FOLDER).exists(),
            "(other volume): expected no companion folder made there"
        );
    }

    #[test]
    fn the_companion_is_copied_into_its_folder_and_replaced_by_a_newer_copy() {
        // The data directory is owned by Administrators, as the service
        // leaves the real one.
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("copied");
        let data = scratch.root.join("data");
        create_administrators_directory(&data).unwrap();

        let placed = scratch.place(&data).unwrap();
        assert_eq!(placed.copy, data.join(COMPANION_FOLDER).join(COMPANION_EXECUTABLE));
        assert_eq!(std::fs::read(&placed.copy).unwrap(), b"first build");
        drop(placed);

        std::fs::write(&scratch.source, b"second build").unwrap();
        let again = scratch.place(&data).unwrap();
        assert_eq!(
            std::fs::read(&again.copy).unwrap(),
            b"second build",
            "(second copy): expected the newer companion over the older one"
        );
    }

    /// The window the handles close: the folders are checked, then the copy
    /// is made and started by path. While the placed copy is held, neither
    /// folder can be renamed away and replaced by a link.
    #[test]
    fn the_folders_stay_in_place_until_the_placed_copy_is_dropped() {
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("pinned");
        let data = scratch.root.join("data");
        create_administrators_directory(&data).unwrap();
        let placed = scratch.place(&data).unwrap();

        let companion_folder = data.join(COMPANION_FOLDER);
        let moved_folder = scratch.root.join("moved-companion");
        let moved_data = scratch.root.join("moved-data");
        // ERROR_SHARING_VIOLATION: the handles refuse it, not some other
        // failure such as a missing right.
        let sharing_violation = Some(32);
        let companion_rename = std::fs::rename(&companion_folder, &moved_folder);
        assert_eq!(
            companion_rename.as_ref().err().and_then(io::Error::raw_os_error),
            sharing_violation,
            "(companion folder while held): expected os error 32 | received: {companion_rename:?}"
        );
        let data_rename = std::fs::rename(&data, &moved_data);
        assert_eq!(
            data_rename.as_ref().err().and_then(io::Error::raw_os_error),
            sharing_violation,
            "(data directory while held): expected os error 32 | received: {data_rename:?}"
        );

        drop(placed);
        std::fs::rename(&data, &moved_data).unwrap_or_else(|error| {
            panic!("(data directory once released): expected it can be renamed | received: {error}")
        });
    }

    /// A user points `%ProgramData%` at a folder of their own and makes a
    /// junction there, named as the data directory, to the real one, which
    /// SYSTEM owns. The owner check followed the junction and accepted it.
    #[test]
    fn a_junction_where_the_data_directory_should_be_is_refused() {
        // The target is owned by Administrators, like `C:\ProgramData` is by
        // SYSTEM: a junction to a folder the user owns would be refused by the
        // owner rule alone and prove nothing about the link check.
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("junction-data");
        let target = scratch.root.join("target");
        create_administrators_directory(&target).unwrap();
        let link = scratch.root.join("data");
        make_junction(&link, &target);

        let refused = scratch.place(&link).unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::PermissionDenied,
            "(junction as data directory): expected PermissionDenied | received: {refused}"
        );
        assert!(
            refused.to_string().contains("expected a directory | received: a link"),
            "(junction as data directory): expected the link named | received: {refused}"
        );
        let inside: Vec<_> = std::fs::read_dir(&target).unwrap().flatten().collect();
        assert!(
            inside.is_empty(),
            "(junction target): expected nothing made in it | received: {inside:?}"
        );
        // Removes the junction itself, not its target.
        std::fs::remove_dir(&link).unwrap();
    }

    /// The same junction one level down: the data directory is real, and the
    /// `companion` folder in it is a link to a folder the user can write.
    #[test]
    fn a_junction_where_the_companion_folder_should_be_is_refused() {
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("junction-folder");
        let data = scratch.root.join("data");
        create_administrators_directory(&data).unwrap();
        // Owned by Administrators, so that only the link check can refuse it.
        let target = scratch.root.join("target");
        create_administrators_directory(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"not the companion's").unwrap();
        let link = data.join(COMPANION_FOLDER);
        make_junction(&link, &target);

        let refused = scratch.place(&data).unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::PermissionDenied,
            "(junction as companion folder): expected PermissionDenied | received: {refused}"
        );
        assert!(
            refused.to_string().contains("companion folder")
                && refused.to_string().contains("expected a directory | received: a link"),
            "(junction as companion folder): expected the link named | received: {refused}"
        );
        assert!(
            !target.join(COMPANION_EXECUTABLE).exists(),
            "(junction target): expected no companion copied into it"
        );
        // Refused, not removed through: the link is still there and what it
        // points at is as it was.
        assert!(link.is_dir(), "(junction as companion folder): expected it left in place");
        assert_eq!(
            std::fs::read(target.join("keep.txt")).unwrap(),
            b"not the companion's",
            "(junction target): expected its content untouched"
        );
        std::fs::remove_dir(&link).unwrap();
    }

    #[test]
    fn a_file_where_the_data_directory_should_be_is_refused() {
        let scratch = CompanionScratch::new("file-data");
        let data = scratch.root.join("data");
        std::fs::write(&data, b"not a directory").unwrap();

        let refused = scratch.place(&data).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "(file as data): {refused}");
        assert!(
            refused.to_string().contains("expected a directory | received: a file"),
            "(file as data directory): expected the file named | received: {refused}"
        );
    }

    #[test]
    fn no_data_directory_is_made_where_the_service_made_none() {
        let scratch = CompanionScratch::new("no-data");
        let data = scratch.root.join("data");
        let refused = scratch.place(&data).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::NotFound, "(missing data directory): {refused}");
        assert!(!data.exists(), "(missing data directory): expected it still missing");
    }

    #[test]
    fn a_data_directory_the_user_owns_is_refused() {
        // What a standard user makes, here or under a %ProgramData% they
        // pointed elsewhere: owned by their own account.
        let scratch = CompanionScratch::new("user-owned");
        let data = scratch.root.join("data");
        make_user_owned_directory(&data);

        let refused = scratch.place(&data).unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::PermissionDenied,
            "(user-owned data directory): expected PermissionDenied | received: {refused}"
        );
        assert!(
            refused.to_string().contains("expected owner SYSTEM or Administrators"),
            "{refused}"
        );
        assert!(
            !data.join(COMPANION_FOLDER).exists(),
            "(user-owned data directory): expected no companion folder made in it"
        );
    }

    /// The owner says who made a folder, not who can write in it. A
    /// `companion` folder that Administrators own but that inherited an open
    /// list (the service never ran, or an administrator made the data
    /// directory by hand) would let any user plant a library between the copy
    /// and the start.
    #[test]
    fn a_companion_folder_with_an_open_access_list_ends_with_the_protected_one() {
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("open-list");
        let data = scratch.root.join("data");
        make_directory_with(&data, "O:BAD:(A;OICI;FA;;;WD)");
        let folder = data.join(COMPANION_FOLDER);
        make_directory_with(&folder, "O:BAD:(A;OICI;FA;;;WD)");
        let before = access_list_of(&folder);
        assert!(
            before.contains(";FA;;;WD)"),
            "(companion folder before): expected Everyone with full control | received: {before}"
        );

        let placed = scratch.place(&data).unwrap();
        // `P` is the protection; the list is put on the folder alone, so
        // nothing marks it as passed on (`AI`).
        assert_eq!(
            access_list_of(&folder),
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            "(companion folder after): expected SYSTEM and Administrators only, protected"
        );
        // The copy takes its list from the folder and from nowhere else.
        assert_eq!(
            access_list_of_file(&placed.copy),
            "D:(A;ID;FA;;;SY)(A;ID;FA;;;BA)",
            "(placed copy): expected the folder's two entries, inherited"
        );
        drop(placed);

        // A folder the call makes itself gets the same list, whatever its
        // parent's list says.
        let fresh = scratch.root.join("fresh");
        make_directory_with(&fresh, "O:BAD:(A;OICI;FA;;;WD)");
        let placed = scratch.place(&fresh).unwrap();
        assert_eq!(
            access_list_of(&fresh.join(COMPANION_FOLDER)),
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            "(new companion folder): expected SYSTEM and Administrators only, protected"
        );
        drop(placed);
    }

    /// Something may be planted before the list is set. Only the copy is in
    /// the folder when the companion starts.
    #[test]
    fn what_was_planted_in_the_companion_folder_is_gone_before_the_copy() {
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("planted");
        let data = scratch.root.join("data");
        create_administrators_directory(&data).unwrap();
        let elsewhere = scratch.root.join("elsewhere");
        create_administrators_directory(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep.txt"), b"not the companion's").unwrap();
        let folder = data.join(COMPANION_FOLDER);
        make_directory_with(&folder, "O:BAD:(A;OICI;FA;;;WD)");
        std::fs::write(folder.join("dwmapi.dll"), b"planted library").unwrap();
        std::fs::write(folder.join(COMPANION_EXECUTABLE), b"planted companion").unwrap();
        std::fs::create_dir(folder.join("subfolder")).unwrap();
        std::fs::write(folder.join("subfolder").join("d2d1.dll"), b"planted").unwrap();
        make_junction(&folder.join("link-out"), &elsewhere);

        let placed = scratch.place(&data).unwrap_or_else(|error| {
            panic!("(planted companion folder): expected it emptied | received: {error}")
        });
        let left: Vec<_> =
            std::fs::read_dir(&folder).unwrap().flatten().map(|entry| entry.file_name()).collect();
        assert_eq!(
            left,
            [std::ffi::OsString::from(COMPANION_EXECUTABLE)],
            "(companion folder after the copy): expected only the copy"
        );
        assert_eq!(std::fs::read(&placed.copy).unwrap(), b"first build");
        assert_eq!(
            std::fs::read(elsewhere.join("keep.txt")).unwrap(),
            b"not the companion's",
            "(junction in the companion folder): expected its target untouched"
        );
    }

    /// Older versions made the `companion` folder with the administrator's
    /// own account as its owner, and every install that has run an update has
    /// one. It is replaced by a folder Administrators own, and the launch goes
    /// on. A junction someone put inside it is removed as the junction: what
    /// it points at is left alone.
    #[test]
    fn a_companion_folder_an_older_version_made_is_replaced_and_the_launch_goes_on() {
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("older-folder");
        let data = scratch.root.join("data");
        create_administrators_directory(&data).unwrap();
        let elsewhere = scratch.root.join("elsewhere");
        create_administrators_directory(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep.txt"), b"not the companion's").unwrap();
        let older = data.join(COMPANION_FOLDER);
        make_user_owned_directory(&older);
        std::fs::write(older.join(COMPANION_EXECUTABLE), b"older build").unwrap();
        std::fs::create_dir(older.join("leftover")).unwrap();
        std::fs::write(older.join("leftover").join("note.txt"), b"x").unwrap();
        make_junction(&older.join("link-out"), &elsewhere);

        let placed = scratch.place(&data).unwrap_or_else(|error| {
            panic!("(older companion folder): expected it replaced | received: {error}")
        });
        assert_eq!(placed.copy, older.join(COMPANION_EXECUTABLE));
        assert_eq!(std::fs::read(&placed.copy).unwrap(), b"first build");
        let left: Vec<_> =
            std::fs::read_dir(&older).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(
            left,
            [std::ffi::OsString::from(COMPANION_EXECUTABLE)],
            "(replaced companion folder): expected only the new copy in it"
        );
        assert_eq!(
            std::fs::read(elsewhere.join("keep.txt")).unwrap(),
            b"not the companion's",
            "(junction inside the older folder): expected its target untouched"
        );
        drop(placed);
        // The handle is the answer: a folder with another owner comes back
        // as the refusal instead.
        let _owned =
            open_privileged_directory(&older, "companion folder", 0).unwrap_or_else(|refused| {
                panic!(
                    "(replaced companion folder): expected a privileged owner | received: {refused}"
                )
            });
    }

    /// What can't be removed keeps the old folder, and the launch is refused
    /// with the reason, as it was before folders were replaced.
    #[test]
    fn an_older_companion_folder_that_cannot_be_removed_refuses_the_launch() {
        if !can_make_administrator_owned_directories() {
            return;
        }
        let scratch = CompanionScratch::new("older-stuck");
        let data = scratch.root.join("data");
        create_administrators_directory(&data).unwrap();
        let older = data.join(COMPANION_FOLDER);
        make_user_owned_directory(&older);
        // A companion still running from its copy holds the file the same way.
        let held = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(older.join(COMPANION_EXECUTABLE))
            .unwrap();

        let refused = scratch.place(&data).unwrap_err();
        assert!(
            refused.to_string().contains("expected the folder an older version made replaced"),
            "(older companion folder held open): expected the reason | received: {refused}"
        );
        assert!(
            older.is_dir(),
            "(older companion folder): expected it kept when it can't be removed"
        );
        drop(held);
    }

    #[test]
    fn a_directory_owned_by_system_is_accepted() {
        // %ProgramData% itself belongs to SYSTEM on every Windows install.
        let program_data = program_data_directory().unwrap();
        let _accepted = open_privileged_directory(&program_data, "data directory", 0)
            .unwrap_or_else(|refused| {
                panic!("(%ProgramData%): expected accepted | received: {refused}")
            });
    }

    #[test]
    fn a_missing_data_directory_is_refused_as_missing() {
        let scratch = CompanionScratch::new("owner-missing");
        let refused =
            open_privileged_directory(&scratch.root.join("data"), "data directory", 0).unwrap_err();
        assert_eq!(
            refused.kind(),
            io::ErrorKind::NotFound,
            "(missing data directory): expected NotFound | received: {refused}"
        );
    }

    #[test]
    fn a_missing_companion_is_reported_by_name() {
        let scratch = CompanionScratch::new("missing");
        std::fs::remove_file(&scratch.source).unwrap();
        let refused = scratch.place(&scratch.root).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::NotFound);
        assert_eq!(
            refused.to_string(),
            format!("(companion): expected {} | received: no such file", scratch.source.display())
        );
    }

    #[test]
    fn missing_folder_is_reported_instead_of_opened() {
        let missing = open_folder(r"C:\SysPilot-Test.no-such-folder").unwrap_err();
        assert!(
            matches!(&missing, LaunchError::FolderMissing(folder) if folder == r"C:\SysPilot-Test.no-such-folder"),
            "(missing folder): expected FolderMissing | received: {missing:?}"
        );
    }

    /// Regression test: a descriptor whose access list is present but null
    /// (`D:NO_ACCESS_CONTROL`) used to be taken as a list, and setting it
    /// would have given Everyone full access to the folder.
    #[test]
    fn a_null_access_list_is_refused_not_set() {
        let descriptor = SecurityDescriptor::from_sddl("D:NO_ACCESS_CONTROL").unwrap();
        let refused = dacl_of(&descriptor).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the descriptor has a null access list, which gives everyone full access",
            "(D:NO_ACCESS_CONTROL): expected the null list refused"
        );
    }

    #[test]
    fn a_descriptor_without_an_access_list_is_refused() {
        let descriptor = SecurityDescriptor::from_sddl("O:BA").unwrap();
        let refused = dacl_of(&descriptor).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the descriptor has no access list",
            "(O:BA): expected a descriptor without a list refused"
        );
    }

    #[test]
    fn the_companion_folders_list_is_found() {
        let descriptor = SecurityDescriptor::from_sddl(COMPANION_FOLDER_SDDL).unwrap();
        let dacl = dacl_of(&descriptor).unwrap_or_else(|error| {
            panic!("({COMPANION_FOLDER_SDDL}): expected an access list | received: {error}")
        });
        assert!(!dacl.is_null(), "({COMPANION_FOLDER_SDDL}): expected a non-null list");
    }
}
