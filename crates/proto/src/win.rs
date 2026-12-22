//! Win32 plumbing shared by the service and its clients: wide strings,
//! security descriptors, the pipe stream, the shared-memory mapping and
//! read-only access to `HKEY_LOCAL_MACHINE` text.

use std::ffi::{OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, ERROR_PIPE_BUSY,
    ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE, LocalFree, STATUS_SUCCESS,
};
use windows_sys::Win32::Globalization::{EnumUILanguagesW, MUI_LANGUAGE_NAME};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, IsWellKnownSid, LookupAccountNameW, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SidTypeUser, TOKEN_ELEVATION, TOKEN_QUERY,
    TOKEN_USER, TokenElevation, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{CreateDirectoryW, SECURITY_IDENTIFICATION};
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_BASIC_INFORMATION,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
    VirtualQuery,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemWindowsDirectoryW, OSVERSIONINFOW};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::Time::{
    DYNAMIC_TIME_ZONE_INFORMATION, EnumDynamicTimeZoneInformation,
};
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};
use windows_sys::core::{BOOL, PCWSTR, PWSTR};

use crate::sensor::{SECTION_BYTES, SECTION_WORDS, SectionError, SectionReader, SectionWriter};

/// Converts a string to a NUL-terminated UTF-16 buffer for `…W` APIs.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The text in a UTF-16 buffer up to its first NUL, or the whole buffer when
/// it has none. Unpaired surrogates become U+FFFD.
pub fn from_wide(buffer: &[u16]) -> String {
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}

/// Appends `argument` to the command line `out`, quoted when needed, so that
/// the child's C runtime and `CommandLineToArgvW` read exactly `argument` back.
pub fn quote_argument(argument: &str, out: &mut String) {
    let needs_quotes = argument.is_empty() || argument.contains([' ', '\t', '\n', '\x0b', '"']);
    if !needs_quotes {
        out.push_str(argument);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for character in argument.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote
                // itself is escaped.
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(other);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote are doubled so it stays a quote.
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
}

/// The calling thread's last Win32 error (`GetLastError`).
///
/// Call it right after the API call that failed: any other Win32 call in
/// between, including the `Drop` of a handle guard, can replace the code.
/// The standard library reads it the same way, so this needs no `unsafe`
/// block of its own.
pub fn last_error_code() -> u32 {
    // `last_os_error` always carries a code; 0 is the "no error" value.
    io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32
}

/// The Windows directory, from the kernel (`GetSystemWindowsDirectoryW`),
/// not from `%SystemRoot%` or any other variable: an elevated process takes
/// its environment from the signed-in user's profile, which the user can set.
pub fn windows_directory() -> io::Result<PathBuf> {
    let mut buffer = [0u16; 260];
    // SAFETY: `buffer` is valid for writes of the length passed.
    let written = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if written == 0 || written as usize >= buffer.len() {
        return Err(io::Error::other(format!(
            "(Windows directory): expected a path of under {} units | received: {written}",
            buffer.len()
        )));
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..written as usize])))
}

/// The Windows build number, e.g. 26100; 0 when the kernel doesn't answer.
///
/// `RtlGetVersion` reports the real version whatever the caller's manifest
/// declares, which `GetVersionEx` doesn't.
pub fn os_build() -> u32 {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..OSVERSIONINFOW::default()
    };
    // SAFETY: `version` is a valid OSVERSIONINFOW with its size set, which
    // is all `RtlGetVersion` takes.
    let status = unsafe { RtlGetVersion(&mut version) };
    if status == STATUS_SUCCESS { version.dwBuildNumber } else { 0 }
}

/// Whether the `dwFlags` of a `HIGHCONTRAST` structure say a contrast theme
/// is on. The other bits describe the hot key and the settings page.
fn contrast_flags_say_on(flags: u32) -> bool {
    flags & HCF_HIGHCONTRASTON != 0
}

/// Asks Windows whether a contrast theme is on. `None` when the question
/// itself fails.
fn query_high_contrast() -> Option<bool> {
    let mut settings = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        dwFlags: 0,
        lpszDefaultScheme: ptr::null_mut(),
    };
    // SAFETY: `settings` is a correctly sized HIGHCONTRASTW that lives for
    // the call; SPI_GETHIGHCONTRAST only writes into it.
    let answered = unsafe {
        SystemParametersInfoW(SPI_GETHIGHCONTRAST, settings.cbSize, (&raw mut settings).cast(), 0)
    };
    (answered != 0).then(|| contrast_flags_say_on(settings.dwFlags))
}

/// Whether a Windows contrast theme is on now; off when Windows can't say.
pub fn high_contrast() -> bool {
    query_high_contrast().unwrap_or(false)
}

/// `X:\ProgramData` for the drive `windows_directory` is on, where `X:\` is a
/// plain drive letter, backslash and nothing before it. A UNC share
/// (`\\host\share`), a `\\?\` or `\\.\` path, a drive with no root
/// (`C:Windows`) and anything relative are refused: they name something
/// other than the drive Windows runs from, and a program that trusts what
/// it finds under `ProgramData` must not be pointed at one.
pub fn program_data_under(windows_directory: &Path) -> io::Result<PathBuf> {
    let text = windows_directory.to_str().unwrap_or_default();
    let bytes = text.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "(Windows directory): expected a plain drive path like C:\\Windows | received: {}",
                windows_directory.display()
            ),
        ));
    }
    Ok(PathBuf::from(format!("{}:\\ProgramData", char::from(bytes[0]))))
}

/// `%ProgramData%` on the drive Windows runs from, found without the
/// environment: see [`windows_directory`] and [`program_data_under`].
pub fn program_data_directory() -> io::Result<PathBuf> {
    program_data_under(&windows_directory()?)
}

/// A handle that is closed on drop. `Send` and `Sync` like std's handle: a
/// kernel handle is a process-wide token.
#[derive(Debug)]
pub struct OwnedHandle(std::os::windows::io::OwnedHandle);

impl OwnedHandle {
    /// Takes ownership of `handle`, or returns the last OS error when it is
    /// null or `INVALID_HANDLE_VALUE`, in which case nothing is owned.
    ///
    /// Std's `HandleOrNull` and `HandleOrInvalid` each refuse only one of
    /// those two values and report no OS error, and a Win32 call returns one
    /// or the other, so this checks both itself.
    ///
    /// # Safety
    ///
    /// A `handle` that is neither null nor `INVALID_HANDLE_VALUE` must be an
    /// open handle that the caller owns and that nothing else closes. The
    /// result closes it on drop, so the caller must not use or close the raw
    /// value afterwards. A handle a Win32 call just returned to the caller, or
    /// one given up with `into_raw_handle`, meets this.
    ///
    /// # Examples
    ///
    /// Safe code can't call it:
    ///
    /// ```compile_fail,E0133
    /// use syspilot_proto::win::OwnedHandle;
    ///
    /// let _ = OwnedHandle::new(std::ptr::null_mut());
    /// ```
    ///
    /// The same call in an `unsafe` block compiles, and a null handle is
    /// refused:
    ///
    /// ```
    /// use syspilot_proto::win::OwnedHandle;
    ///
    /// // SAFETY: null is the refused case; nothing is owned or closed.
    /// let refused = unsafe { OwnedHandle::new(std::ptr::null_mut()) };
    /// assert!(refused.is_err(), "(OwnedHandle::new(null)): expected an error");
    /// ```
    pub unsafe fn new(handle: HANDLE) -> io::Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: `handle` is neither null nor invalid, and the caller
            // promises it is open, owned and closed by nothing else, so std
            // may close it on drop.
            Ok(Self(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) }))
        }
    }

    /// The raw handle, valid for as long as `self` lives.
    pub fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }
}

impl AsRawHandle for OwnedHandle {
    fn as_raw_handle(&self) -> HANDLE {
        self.raw()
    }
}

/// A block the system allocated with `LocalAlloc` and left to the caller to
/// free (security descriptors, SID strings, power scheme GUIDs), freed with
/// `LocalFree` when this drops, whichever way the caller returns.
///
/// `T` is what the block holds. `T = u16` means a NUL-terminated UTF-16
/// string, which [`LocalMemory::text`] reads; `c_void` stands for a block
/// the caller never reads through this type, such as a descriptor.
pub struct LocalMemory<T>(NonNull<T>);

impl<T> LocalMemory<T> {
    /// Takes ownership of `pointer`; `None` when it is null.
    ///
    /// # Safety
    ///
    /// A non-null `pointer` must be the start of a block allocated with
    /// `LocalAlloc` that nothing else frees, and it must hold an initialised
    /// `T` for as long as the result lives (for `u16`, a NUL-terminated
    /// string; for `c_void`, nothing is ever read).
    pub unsafe fn from_raw(pointer: *mut T) -> Option<Self> {
        NonNull::new(pointer).map(Self)
    }

    /// The block, valid for as long as `self` lives.
    pub fn as_ptr(&self) -> *mut T {
        self.0.as_ptr()
    }
}

impl<T: Copy> LocalMemory<T> {
    /// A copy of the value in the block.
    pub fn read(&self) -> T {
        // SAFETY: `from_raw` requires the block to hold an initialised `T`
        // that stays valid while `self` lives.
        unsafe { *self.0.as_ptr() }
    }
}

impl LocalMemory<u16> {
    /// The string in the block, without its terminator. Unpaired surrogates
    /// become U+FFFD.
    pub fn text(&self) -> String {
        // SAFETY: `from_raw` requires a `u16` block to hold a NUL-terminated
        // string, which stays unchanged while `self` lives.
        unsafe { text_at(self.0.as_ptr()) }
    }
}

impl<T> Drop for LocalMemory<T> {
    fn drop(&mut self) {
        // SAFETY: `from_raw` requires a `LocalAlloc` block that nothing else
        // frees; this is the only owner, and it frees the block once.
        unsafe { LocalFree(self.0.as_ptr().cast()) };
    }
}

/// A security descriptor built from an SDDL string.
pub struct SecurityDescriptor(LocalMemory<c_void>);

// SAFETY: the descriptor is a private heap allocation that is only read
// after construction; nothing about it is tied to the creating thread.
unsafe impl Send for SecurityDescriptor {}

impl SecurityDescriptor {
    /// Parses `sddl`, e.g. `D:(A;;GA;;;SY)(A;;GA;;;BA)`.
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl = wide(sddl);
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated and outlives the call;
        // `descriptor` is a valid out-pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: on success `descriptor` was allocated with `LocalAlloc` by
        // the conversion, and nothing else owns it.
        // A null descriptor after success can't happen; `InvalidData` keeps
        // the path free of a message the service would carry for nothing.
        unsafe { LocalMemory::from_raw(descriptor) }
            .map(Self)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    /// `SECURITY_ATTRIBUTES` referring to this descriptor, for `Create…`
    /// calls. The result borrows `self`, so it can't outlive the descriptor.
    ///
    /// # Examples
    ///
    /// The descriptor must live as long as the attributes. A temporary
    /// descriptor is freed at the end of its statement, and the compiler
    /// refuses the attributes that would point at it:
    ///
    /// ```compile_fail,E0716
    /// use syspilot_proto::win::SecurityDescriptor;
    ///
    /// let attributes = SecurityDescriptor::from_sddl("D:").unwrap().attributes();
    /// let _ = attributes.as_ptr();
    /// ```
    ///
    /// With the descriptor kept in a binding it compiles:
    ///
    /// ```
    /// use syspilot_proto::win::SecurityDescriptor;
    ///
    /// let descriptor = SecurityDescriptor::from_sddl("D:").unwrap();
    /// let attributes = descriptor.attributes();
    /// assert!(!attributes.as_ptr().is_null(), "(attributes): expected a pointer");
    /// ```
    pub fn attributes(&self) -> SecurityAttributes<'_> {
        SecurityAttributes {
            raw: SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.raw(),
                bInheritHandle: 0,
            },
            descriptor: PhantomData,
        }
    }

    /// The raw descriptor, valid for as long as `self` lives.
    pub fn raw(&self) -> PSECURITY_DESCRIPTOR {
        self.0.as_ptr()
    }
}

/// A `SECURITY_ATTRIBUTES` that points at a [`SecurityDescriptor`] and keeps
/// it borrowed, so the pointer inside can't outlive the descriptor. Made by
/// [`SecurityDescriptor::attributes`]; the handle isn't inheritable.
pub struct SecurityAttributes<'descriptor> {
    raw: SECURITY_ATTRIBUTES,
    descriptor: PhantomData<&'descriptor SecurityDescriptor>,
}

impl SecurityAttributes<'_> {
    /// The structure to pass as a `Create…` call's `lpSecurityAttributes`,
    /// valid for as long as `self` lives. That is also as long as the
    /// descriptor it points at.
    pub fn as_ptr(&self) -> *const SECURITY_ATTRIBUTES {
        &self.raw
    }
}

/// Makes the directory `path` with `descriptor` as its security descriptor
/// (`CreateDirectoryW`).
///
/// Anything already at `path`, a directory or not, fails with
/// `ERROR_ALREADY_EXISTS`: the caller made it a moment ago or means to be
/// its maker, and what it finds there isn't what it asked for. A caller that
/// takes an existing directory and inspects it reads the code itself.
pub fn create_dir_with(path: &Path, descriptor: &SecurityDescriptor) -> io::Result<()> {
    let path_w = wide(&path.to_string_lossy());
    // SAFETY: `path_w` is NUL-terminated; the attributes borrow `descriptor`
    // and live to the end of this statement, so the pointer is valid for the
    // call.
    if unsafe { CreateDirectoryW(path_w.as_ptr(), descriptor.attributes().as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether the kernel object behind `handle` is owned by LocalSystem or the
/// Administrators group, i.e. was created by privileged code.
pub fn is_owned_by_system_or_administrators(handle: &impl AsRawHandle) -> io::Result<bool> {
    let (owner, descriptor) = owner_of(handle.as_raw_handle())?;
    // SAFETY: on success `owner` points to a valid SID inside `descriptor`,
    // which is alive until the end of this function; the call only reads it.
    let is_system = unsafe { IsWellKnownSid(owner, WinLocalSystemSid) } != 0;
    // SAFETY: `owner` still points into the live `descriptor` and the call
    // only reads the SID; the `||` skips it when LocalSystem already matched.
    let trusted = is_system || unsafe { IsWellKnownSid(owner, WinBuiltinAdministratorsSid) } != 0;
    drop(descriptor);
    Ok(trusted)
}

/// The SID of LocalSystem, as [`object_owner_sid`] spells it.
pub const LOCAL_SYSTEM_SID: &str = "S-1-5-18";

/// The SID of the Administrators group, as [`object_owner_sid`] spells it.
pub const ADMINISTRATORS_SID: &str = "S-1-5-32-544";

/// The string SID (`S-1-5-21-...`) of the owner of the kernel object behind
/// `handle`, which must be open with `READ_CONTROL`. The error is why the
/// owner couldn't be read.
pub fn object_owner_sid(handle: &impl AsRawHandle) -> io::Result<String> {
    let (owner, descriptor) = owner_of(handle.as_raw_handle())?;
    // SAFETY: `owner` points to a valid SID inside `descriptor`, which is
    // alive until the end of this function.
    let text = unsafe { sid_to_string(owner) };
    drop(descriptor);
    text.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
}

/// The owner SID of the object behind `handle`, with the security descriptor
/// that holds it: the pointer is valid while the descriptor is alive.
fn owner_of(handle: HANDLE) -> io::Result<(PSID, LocalMemory<c_void>)> {
    let mut owner: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `handle` is a valid kernel object handle supplied by the
    // caller; the out-pointers are valid; unused outputs are null.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // SAFETY: on success `descriptor` was allocated with `LocalAlloc` by
    // `GetSecurityInfo`, and nothing else owns it. Owning it frees it on
    // every path out of here.
    let Some(descriptor) = (unsafe { LocalMemory::from_raw(descriptor) }) else {
        // Null after success can't happen; see `SecurityDescriptor::from_sddl`.
        return Err(io::ErrorKind::InvalidData.into());
    };
    Ok((present_owner(owner)?, descriptor))
}

/// `owner` when it is a SID. A descriptor may have no owner (a file system
/// without security, such as FAT, gives one), and the call still succeeds
/// with a null owner, which no SID function may be handed.
fn present_owner(owner: PSID) -> io::Result<PSID> {
    if owner.is_null() {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "(object owner): expected an owner SID | received: none",
        ))
    } else {
        Ok(owner)
    }
}

/// The string SID of the user account named `account` (`DOMAIN\name`, or a
/// bare name for the local machine), from `LookupAccountNameW`. The error is
/// why the name didn't resolve, or that it names a group or another kind of
/// account.
pub fn account_sid(account: &str) -> io::Result<String> {
    let name = wide(account);
    let (mut sid_bytes, mut domain_units) = (0u32, 0u32);
    let mut kind = 0;
    // SAFETY: `name` is NUL-terminated; the first call only asks for the
    // buffer sizes, so the SID and domain buffers are null with length 0.
    let sized = unsafe {
        LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            ptr::null_mut(),
            &mut sid_bytes,
            ptr::null_mut(),
            &mut domain_units,
            &mut kind,
        )
    };
    if sized == 0 && last_error_code() != ERROR_INSUFFICIENT_BUFFER {
        return Err(io::Error::last_os_error());
    }
    // `u64` elements give the SID the alignment it needs.
    let mut sid = vec![0u64; (sid_bytes as usize).div_ceil(8).max(1)];
    let mut domain = vec![0u16; (domain_units as usize).max(1)];
    // SAFETY: `name` is NUL-terminated; both buffers are writable for the
    // sizes passed, which the first call reported.
    let looked_up = unsafe {
        LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_bytes,
            domain.as_mut_ptr(),
            &mut domain_units,
            &mut kind,
        )
    };
    if looked_up == 0 {
        return Err(io::Error::last_os_error());
    }
    // A bare name is looked up among well-known, built-in, local and trusted
    // domain names in turn, so it may name a group; only a user is wanted.
    if kind != SidTypeUser {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("(account {account}): expected a user account | received: SID type {kind}"),
        ));
    }
    // SAFETY: the call succeeded, so `sid` starts with a valid SID, and it
    // is alive for the call.
    unsafe { sid_to_string(sid.as_mut_ptr().cast()) }
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
}

/// The string SID (`S-1-5-21-...`) of the user a token belongs to; `None`
/// when the token can't be queried (it wasn't opened with `TOKEN_QUERY`, or
/// it isn't a token).
pub fn token_user_sid(token: &OwnedHandle) -> Option<String> {
    // TOKEN_USER is followed by the SID it points to; 256 bytes hold any
    // SID. `u64` elements give the buffer the alignment the structure needs.
    let mut buffer = [0u64; 32];
    let mut returned = 0u32;
    // SAFETY: `buffer` is writable for the size passed and suitably
    // aligned; `returned` is a valid out-pointer.
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut returned,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: the call succeeded, so the buffer starts with an initialised
    // `TOKEN_USER` whose SID pointer refers into the same buffer.
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    // SAFETY: `sid` is a valid SID (see above) inside `buffer`, which is
    // alive for the call.
    unsafe { sid_to_string(sid) }
}

/// This process's own token, open for queries (`TOKEN_QUERY`): enough for
/// [`token_user_sid`] and [`token_is_elevated`]. The error is why Windows
/// refused it.
pub fn current_process_token() -> io::Result<OwnedHandle> {
    current_process_token_with(TOKEN_QUERY)
}

/// This process's own token, open with `access` (a combination of the
/// `TOKEN_*` rights, such as `TOKEN_ADJUST_PRIVILEGES`). The error is why
/// Windows refused it.
pub fn current_process_token_with(access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: `GetCurrentProcess` has no preconditions; it returns a
    // pseudo-handle that is always valid and needs no closing.
    let process = unsafe { GetCurrentProcess() };
    open_process_token(process, access)
}

/// The token of the process `process` refers to, open with `access`. The
/// handle needs the right to query information (`PROCESS_QUERY_LIMITED_INFORMATION`
/// is enough for `TOKEN_QUERY`). The error is why Windows refused it.
pub fn process_token(process: &OwnedHandle, access: u32) -> io::Result<OwnedHandle> {
    open_process_token(process.raw(), access)
}

/// Opens the token of `process`, a handle or the current-process
/// pseudo-handle.
fn open_process_token(process: HANDLE, access: u32) -> io::Result<OwnedHandle> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the callers pass a valid process handle or the pseudo-handle;
    // `token` is a valid out-pointer.
    if unsafe { OpenProcessToken(process, access, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `OpenProcessToken` stored a new token
    // handle in `token` that nothing else owns.
    unsafe { OwnedHandle::new(token) }
}

/// Whether a token is elevated (`TokenIsElevated`): set for an elevated
/// administrator and for LocalSystem, clear for a standard user and for an
/// administrator who hasn't elevated. The error is why the token couldn't be
/// queried.
pub fn token_is_elevated(token: &OwnedHandle) -> io::Result<bool> {
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned = 0u32;
    // SAFETY: `elevation` is writable for the size passed, which is what the
    // `TokenElevation` class fills; `returned` is a valid out-pointer.
    let queried = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    if queried == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(elevation.TokenIsElevated != 0)
}

/// The string form of the SID at `sid` (`S-1-5-18`), or `None` when the
/// system refuses it.
///
/// # Safety
///
/// `sid` must point at a valid SID that stays alive during the call.
unsafe fn sid_to_string(sid: PSID) -> Option<String> {
    let mut text: PWSTR = ptr::null_mut();
    // SAFETY: the caller vouches for `sid`; `text` is a valid out-pointer.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return None;
    }
    // SAFETY: on success `text` is a NUL-terminated string the system
    // allocated with `LocalAlloc`; nothing else owns it.
    let text = unsafe { LocalMemory::from_raw(text) }?;
    Some(text.text())
}

/// A connected byte-mode named pipe, client or server end.
///
/// Reads and writes block until they finish, or until another thread
/// cancels them through a [`PipeCanceller`]. The standard library's `File`
/// does the I/O, so the pipe's handle is closed by its owner and no `unsafe`
/// code reads or writes through it.
#[derive(Debug)]
pub struct PipeStream {
    /// Shared with the cancellers: the handle closes when the last of them
    /// and the stream are gone, so a canceller can never use a closed one.
    file: Arc<File>,
}

/// Ends the read or write that another thread is blocked in on a
/// [`PipeStream`]. Made by [`PipeStream::canceller`].
#[derive(Debug, Clone)]
pub struct PipeCanceller {
    file: Arc<File>,
}

impl PipeCanceller {
    /// Fails the read or write blocked on the stream with
    /// `ERROR_OPERATION_ABORTED`. When none is blocked it does nothing, and
    /// an operation that starts afterwards is not cancelled: a caller that
    /// wants the stream to stop repeats this until the blocked thread has
    /// returned.
    pub fn cancel(&self) {
        // SAFETY: the handle is open for as long as `file` is alive, which
        // this holds. A null `OVERLAPPED` cancels every pending operation on
        // the handle, those of a synchronous call from another thread
        // included. Cancelling when nothing is pending fails, which is
        // ignored.
        unsafe { CancelIoEx(self.file.as_raw_handle(), ptr::null()) };
    }
}

impl PipeStream {
    /// Connects to the pipe `name` as a client. While all server instances
    /// are busy it waits for one, up to `timeout_ms` in all: a busy pipe
    /// that stays busy ends in an [`io::ErrorKind::TimedOut`] error. `0` does
    /// not wait.
    ///
    /// The connection allows the server to identify the client but not to
    /// act as it, so a process squatting on the pipe name cannot borrow an
    /// administrator's token.
    pub fn connect(name: &str, timeout_ms: u32) -> io::Result<Self> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let file = connect_before(&NamedPipe { name, wide_name: wide(name) }, deadline)?;
        Ok(Self { file: Arc::new(file) })
    }

    /// Wraps the server end of a connected pipe instance. The instance
    /// should be created for synchronous I/O (no `FILE_FLAG_OVERLAPPED`);
    /// reads and writes then return when they have finished.
    pub fn from_handle(handle: OwnedHandle) -> Self {
        Self { file: Arc::new(File::from(handle.0)) }
    }

    /// A way for another thread to end a read or write blocked on this
    /// stream.
    pub fn canceller(&self) -> PipeCanceller {
        PipeCanceller { file: Arc::clone(&self.file) }
    }
}

/// The way into a pipe, as [`connect_before`] uses it. Behind a trait so that
/// a test can make a pipe that stays busy.
trait PipeEntrance {
    /// Opens the pipe once, without waiting.
    fn open(&self) -> io::Result<File>;
    /// Waits until a server instance is free to connect to, or `timeout_ms`
    /// (at least 1: `0` means the server's default wait) have passed.
    fn wait_for_instance(&self, timeout_ms: u32) -> io::Result<()>;
}

/// A pipe of the system, by name.
struct NamedPipe<'a> {
    name: &'a str,
    /// `name`, NUL-terminated for `WaitNamedPipeW`.
    wide_name: Vec<u16>,
}

impl PipeEntrance for NamedPipe<'_> {
    fn open(&self) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            // Nobody else gets this connection's handle.
            .share_mode(0)
            // Also sets `SECURITY_SQOS_PRESENT`, which the flag needs.
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(self.name)
    }

    fn wait_for_instance(&self, timeout_ms: u32) -> io::Result<()> {
        // SAFETY: `wide_name` is NUL-terminated and outlives the call.
        if unsafe { WaitNamedPipeW(self.wide_name.as_ptr(), timeout_ms) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Opens the pipe, and while every instance is busy waits for one to free up,
/// until `deadline`. The wait that follows a failed open has only the time
/// that is left: a wait that restarted its full time after each lost race for
/// the instance would never have to end.
fn connect_before(pipe: &impl PipeEntrance, deadline: Instant) -> io::Result<File> {
    loop {
        match pipe.open() {
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed()) => {}
            opened => return opened,
        }
        let Some(left) = wait_left(deadline, Instant::now()) else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "(pipe connect): expected a free server instance before the deadline | received: all instances busy",
            ));
        };
        pipe.wait_for_instance(left)?;
    }
}

/// The milliseconds a wait may still take at `now`, for a `deadline`: at
/// least 1 (the API's `0` is the server's own default), rounded up so that a
/// remainder under a millisecond still waits. `None` once the deadline has
/// come.
fn wait_left(deadline: Instant, now: Instant) -> Option<u32> {
    let left = deadline.checked_duration_since(now).filter(|left| !left.is_zero())?;
    let millis = u32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(u32::MAX);
    // `u32::MAX` is `NMPWAIT_WAIT_FOREVER`, so stop one short of it.
    Some(millis.min(u32::MAX - 1))
}

impl AsRawHandle for PipeStream {
    fn as_raw_handle(&self) -> HANDLE {
        self.file.as_raw_handle()
    }
}

impl Read for PipeStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // A read of zero bytes waits until the peer writes something, though
        // nothing is to be read. `Read` says such a read returns 0.
        if buffer.is_empty() {
            return Ok(0);
        }
        // `&File` reads and writes too, which is what lets the file be shared.
        (&*self.file).read(buffer)
    }
}

impl Write for PipeStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        (&*self.file).write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Pipe writes are complete when the write returns. Flushing the
        // file buffers would block until the peer has read everything.
        Ok(())
    }
}

/// A section's view in this process, unmapped when dropped. Private: what
/// a holder may do with the words is decided by its public wrapper,
/// [`MappedSection`] (loads and stores) or [`ReadOnlySection`] (loads).
struct SectionView {
    view: *const AtomicU64,
    // Declared after `view` only for clarity: the view is unmapped in
    // `Drop` before the handle field is dropped.
    _handle: OwnedHandle,
}

// SAFETY: the mapping is plain shared memory accessed only through
// `AtomicU64`, which is safe to share and send across threads.
unsafe impl Send for SectionView {}
// SAFETY: as above.
unsafe impl Sync for SectionView {}

impl SectionView {
    /// Maps `bytes` of the section from offset zero, all of it when `bytes`
    /// is 0. A request past the end of the section fails.
    fn map(handle: OwnedHandle, access: u32, bytes: usize) -> io::Result<Self> {
        // SAFETY: `handle` is a valid section handle; mapping `bytes` from
        // offset zero is within the section, or the call fails and returns
        // null.
        let view = unsafe { MapViewOfFile(handle.raw(), access, 0, 0, bytes) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { view: view.Value.cast::<AtomicU64>(), _handle: handle })
    }

    /// The bytes this view covers (`VirtualQuery`), rounded up to whole
    /// pages. Only [`words`](Self::words)'s `SECTION_WORDS` of them are used.
    fn mapped_bytes(&self) -> io::Result<usize> {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: the view's base address is mapped until `self` is dropped;
        // `info` is writable for the size passed.
        let written = unsafe {
            VirtualQuery(self.view.cast(), &mut info, size_of::<MEMORY_BASIC_INFORMATION>())
        };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.RegionSize)
    }

    fn words(&self) -> &[AtomicU64] {
        // SAFETY: the view is at least `SECTION_BYTES` long (`map` asked for
        // that, and `MappedSection::create` checks an existing section's
        // size), page-aligned (so aligned for `AtomicU64`), and stays mapped
        // until `self` is dropped. Any bytes are a valid `AtomicU64`. A
        // writable view (`MappedSection`) may be
        // loaded from and stored to, as `AtomicU64` permits shared mutation.
        // A read-only view (`ReadOnlySection`) is only ever loaded from, and
        // only with `Ordering::Relaxed`, the one atomic access defined on
        // read-only memory: its words go to `SectionReader`, which loads
        // relaxed and orders them with fences, and to nothing else.
        unsafe { std::slice::from_raw_parts(self.view, SECTION_WORDS) }
    }
}

impl Drop for SectionView {
    fn drop(&mut self) {
        let address = MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view as *mut c_void };
        // SAFETY: `address` is the base of a view mapped in `map` and not
        // yet unmapped; no reference into it outlives `self`.
        unsafe { UnmapViewOfFile(address) };
    }
}

/// The sensor section, created and mapped writable by its one writer.
pub struct MappedSection {
    view: SectionView,
}

impl MappedSection {
    /// Creates the section `name` with the given security descriptor and
    /// maps it writable.
    ///
    /// A section of that name may already exist: a reader that opened the
    /// previous service's section and kept its handle holds the kernel object
    /// alive after that service is gone. It is adopted, with the security
    /// descriptor it has, when LocalSystem or Administrators own it, and an
    /// empty sample is published into it before this returns, so a reader of
    /// the old mapping sees no stale values. The caller must be the only
    /// writer: the service is, because it holds the first instance of its
    /// pipe by then.
    ///
    /// Any other owner, or an existing section smaller than
    /// [`SECTION_BYTES`], is refused with [`io::ErrorKind::AlreadyExists`]
    /// and a message naming what was found: processes other than
    /// administrators (LocalService, NetworkService) may create objects in
    /// `Global\`, so one of them could have prepared it.
    pub fn create(name: &str, security: &SecurityDescriptor) -> io::Result<Self> {
        let wide_name = wide(name);
        let attributes = security.attributes();
        // SAFETY: `attributes` (which borrows `security`) and `wide_name`
        // outlive the call; the size is a constant (the call ignores it for
        // an existing section); `INVALID_HANDLE_VALUE` requests a
        // pagefile-backed section.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                attributes.as_ptr(),
                PAGE_READWRITE,
                0,
                SECTION_BYTES as u32,
                wide_name.as_ptr(),
            )
        };
        // Read before any other API call: it reports an existing section
        // even when the call succeeded.
        let already_exists = last_error_code() == ERROR_ALREADY_EXISTS;
        // SAFETY: `CreateFileMappingW` returned `handle` to this caller alone,
        // or null on failure, which `new` refuses.
        let handle = unsafe { OwnedHandle::new(handle) }?;
        if already_exists {
            refuse_unless_privileged(name, &handle)?;
        }
        // A section that exists has the size its maker gave it, so map all of
        // it and ask how much that is; a new one has `SECTION_BYTES`.
        let requested = if already_exists { 0 } else { SECTION_BYTES };
        let view = SectionView::map(handle, FILE_MAP_READ | FILE_MAP_WRITE, requested)?;
        if already_exists {
            let size = view.mapped_bytes()?;
            if size < SECTION_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "(sensor section {name}): expected a new section or one of at least {SECTION_BYTES} bytes | received: an existing one of {size} bytes"
                    ),
                ));
            }
            // The old writer's last sample and its metadata generation are
            // still in the words, and the new service numbers its sensor
            // sets from 0 again (decision 63). An empty sample, published
            // as any other is, hides them from a reader of the old mapping.
            let mut writer = SectionWriter::new(view.words()).map_err(io::Error::other)?;
            writer.publish(0, 0, []);
        }
        Ok(Self { view })
    }

    /// The section as atomic words, for [`crate::sensor::SectionWriter`].
    /// Only a mapping made by [`MappedSection::create`] has this:
    /// [`ReadOnlySection`] hands out no words, so safe code can't store
    /// through a read-only view, which would fault.
    pub fn words(&self) -> &[AtomicU64] {
        self.view.words()
    }
}

/// Lets an existing section `name` through only when LocalSystem or
/// Administrators own it. The error names the owner it found.
fn refuse_unless_privileged(name: &str, section: &OwnedHandle) -> io::Result<()> {
    match is_owned_by_system_or_administrators(section) {
        Ok(true) => Ok(()),
        Ok(false) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "(sensor section {name}): expected a new section or one owned by SYSTEM or Administrators | received: an existing one owned by {}",
                object_owner_sid(section)
                    .unwrap_or_else(|error| format!("an unreadable owner ({error})"))
            ),
        )),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "(sensor section {name}): expected the owner of the existing section to be readable | received: {error}"
            ),
        )),
    }
}

/// The sensor section as a reader sees it: opened and mapped read-only. It
/// gives a [`SectionReader`] and nothing that could store.
pub struct ReadOnlySection {
    view: SectionView,
}

impl ReadOnlySection {
    /// Opens the existing section `name` read-only.
    pub fn open(name: &str) -> io::Result<Self> {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated and outlives the call.
        let handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr()) };
        // SAFETY: `OpenFileMappingW` returned `handle` to this caller alone,
        // or null on failure, which `new` refuses.
        let handle = unsafe { OwnedHandle::new(handle) }?;
        Ok(Self { view: SectionView::map(handle, FILE_MAP_READ, SECTION_BYTES)? })
    }

    /// A reader of the section, or why it is not one this build can read.
    pub fn reader(&self) -> Result<SectionReader<'_>, SectionError> {
        SectionReader::new(self.view.words())
    }
}

/// The text of the NUL-terminated UTF-16 string at `text`, without the
/// terminator. Unpaired surrogates become U+FFFD.
///
/// # Safety
///
/// `text` must point at a string that is NUL-terminated and stays alive
/// and unchanged during the call.
unsafe fn text_at(text: *const u16) -> String {
    let length = (0..)
        .take_while(|&index| {
            // SAFETY: `take_while` only reaches `index` after every earlier
            // unit was non-NUL, so `index` is at most the terminator's
            // position and stays inside the string the caller vouches for.
            let unit = unsafe { text.add(index) };
            // SAFETY: `unit` points at an initialised unit of that string:
            // a character or the terminator itself.
            unsafe { *unit != 0 }
        })
        .count();
    // SAFETY: `text` is valid for `length` units (measured above).
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
}

/// An enumeration callback that collects the names it is given into the
/// `Vec<String>` its `lparam` points at, as `EnumUILanguagesW` and
/// `EnumSystemLocalesEx` (through a wrapper that adds the flags) want.
/// Always asks for the next name.
///
/// # Safety
///
/// `lparam` must point at a live `Vec<String>` that nothing else uses during
/// the enumeration, and `name` at a NUL-terminated string.
pub unsafe extern "system" fn collect_name(name: PCWSTR, lparam: isize) -> BOOL {
    // SAFETY: the caller passes a NUL-terminated string, alive for the call.
    let text = unsafe { text_at(name) };
    // SAFETY: see the function's safety section.
    let names = unsafe { &mut *(lparam as *mut Vec<String>) };
    names.push(text);
    1
}

/// The tags of the display languages installed (`EnumUILanguagesW`), as
/// Windows spells them (`en-US`), in the order it lists them. Not checked
/// against [`crate::region::validate_tag`]: a caller that passes a tag on
/// does that.
pub fn ui_languages() -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    // SAFETY: `tags` outlives the call and is used by nothing else during
    // it; the callback matches `UILANGUAGE_ENUMPROCW`.
    unsafe {
        EnumUILanguagesW(Some(collect_name), MUI_LANGUAGE_NAME, ptr::from_mut(&mut tags) as isize)
    };
    tags
}

/// Every time zone, in the order Windows lists them
/// (`EnumDynamicTimeZoneInformation`). `TimeZoneKeyName` is a zone's ID, the
/// name of its registry key; `Bias` is its offset in minutes.
pub fn time_zones() -> Vec<DYNAMIC_TIME_ZONE_INFORMATION> {
    let mut found = Vec::new();
    for index in 0.. {
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: `zone` is writable and the size the call expects.
        if unsafe { EnumDynamicTimeZoneInformation(index, &mut zone) } != 0 {
            // `ERROR_NO_MORE_ITEMS` ends the list; any other failure ends
            // what can be listed.
            break;
        }
        found.push(zone);
    }
    found
}

/// The units [`machine_text`] first reads into: 512 bytes hold nearly every
/// value it is asked for, so a read is one call.
const TEXT_START_UNITS: usize = 256;

/// The most units [`machine_text`] buffers: 1 MiB, far above any name or
/// version it reads. A longer value reads as missing.
const TEXT_MAX_UNITS: usize = 512 * 1024;

/// How many reads [`read_text_growing`] makes before it gives up on a value
/// that grew each time.
const TEXT_ATTEMPTS: usize = 8;

/// The buffer, in units, for the read that follows an `ERROR_MORE_DATA` on a
/// buffer of `current` units, given the `needed_bytes` the call reported.
/// `None` when the value needs more than [`TEXT_MAX_UNITS`], or `current` is
/// that already.
///
/// One unit beyond the size reported, where the limit allows: the value may
/// grow between the calls. Always above `current`, so a call that reports a
/// stale size can't hold the loop at the same buffer.
fn next_text_units(needed_bytes: u32, current: usize) -> Option<usize> {
    let needed = (needed_bytes as usize).div_ceil(2);
    if needed > TEXT_MAX_UNITS {
        return None;
    }
    let next = (needed + 1).max(current + 1).min(TEXT_MAX_UNITS);
    (next > current).then_some(next)
}

/// Reads a `REG_SZ` value of any length by calling `read` with a buffer and
/// its size in bytes, as `RegGetValueW` takes them, and with a larger buffer
/// each time it answers `ERROR_MORE_DATA` (and leaves the size it needs in the
/// bytes). Gives the buffer of the call that succeeded; `None` after any other
/// status, a value past [`TEXT_MAX_UNITS`], or [`TEXT_ATTEMPTS`] reads that
/// each found the value larger again.
fn read_text_growing(mut read: impl FnMut(&mut [u16], &mut u32) -> u32) -> Option<Vec<u16>> {
    let mut units = vec![0u16; TEXT_START_UNITS];
    for _ in 0..TEXT_ATTEMPTS {
        let mut bytes = (units.len() * 2) as u32;
        match read(&mut units, &mut bytes) {
            ERROR_SUCCESS => return Some(units),
            ERROR_MORE_DATA => units = vec![0u16; next_text_units(bytes, units.len())?],
            _ => return None,
        }
    }
    None
}

/// The text of a `REG_SZ` value under `HKEY_LOCAL_MACHINE`, cut at its first
/// NUL; `None` when the key or value is missing, has another type or can't
/// be read. `key` is relative to the hive. The value is read whole, whatever
/// its length up to 1 MiB, also when it grows while it is read.
pub fn machine_text(key: &str, name: &str) -> Option<String> {
    machine_text_with(key, name, RRF_RT_REG_SZ)
}

/// Like [`machine_text`] for a `REG_SZ` or `REG_EXPAND_SZ` value, but a
/// `REG_EXPAND_SZ` comes back as stored, `%SystemDrive%` and all.
///
/// [`machine_text`] expands those with the calling process's environment.
/// An elevated process takes its environment from the signed-in user's
/// profile, where the user can set `SystemDrive` (see [`windows_directory`]),
/// so a caller that trusts the answer reads it unexpanded and expands what it
/// accepts itself.
pub fn machine_text_unexpanded(key: &str, name: &str) -> Option<String> {
    machine_text_with(key, name, RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND)
}

/// [`machine_text`] with the `RegGetValueW` flags `flags`.
fn machine_text_with(key: &str, name: &str, flags: u32) -> Option<String> {
    let (key, name) = (wide(key), wide(name));
    let units = read_text_growing(|units, bytes| {
        // SAFETY: `units` is valid for writes of `*bytes` bytes (its length
        // in units, doubled); the names are NUL-terminated and outlive the
        // call.
        unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                flags,
                ptr::null_mut(),
                units.as_mut_ptr().cast::<c_void>(),
                bytes,
            )
        }
    })?;
    // `RegGetValueW` guarantees NUL termination of `REG_SZ` data.
    Some(from_wide(&units))
}

/// A registry key opened for enumeration, closed on drop.
struct EnumerationKey(HKEY);

impl Drop for EnumerationKey {
    fn drop(&mut self) {
        // SAFETY: the key was opened by `machine_subkeys`, is owned by this
        // guard alone and is not used after this call.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The names of the subkeys of `key`, a path under `HKEY_LOCAL_MACHINE`, in
/// registry order. Empty when the key can't be opened. A listing that fails
/// part way keeps the names read so far.
pub fn machine_subkeys(key: &str) -> Vec<String> {
    let key = wide(key);
    let mut handle: HKEY = ptr::null_mut();
    // SAFETY: `key` is NUL-terminated; `handle` is a valid out-pointer. The
    // key is opened for enumeration only.
    let status = unsafe {
        RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_ENUMERATE_SUB_KEYS, &mut handle)
    };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }
    let handle = EnumerationKey(handle);
    let mut names = Vec::new();
    // The longest key name is 255 units, and the call wants room for the NUL.
    let mut buffer = [0u16; 256];
    for index in 0.. {
        let mut length = buffer.len() as u32;
        // SAFETY: `handle` is open; `buffer` is valid for writes of
        // `length` units; the class and time outputs are not asked for.
        let status = unsafe {
            RegEnumKeyExW(
                handle.0,
                index,
                buffer.as_mut_ptr(),
                &mut length,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        match after_enumeration(status) {
            EnumerationStep::Take => {
                names.push(String::from_utf16_lossy(&buffer[..length as usize]));
            }
            EnumerationStep::Skip => {}
            EnumerationStep::Stop => break,
        }
    }
    names
}

/// What a subkey enumeration does after one `RegEnumKeyExW` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnumerationStep {
    /// The call returned a name: keep it and ask for the next index.
    Take,
    /// The name at this index did not fit the buffer: leave it out and ask
    /// for the next index.
    Skip,
    /// There is nothing more to read, or the key can't be read at all.
    Stop,
}

/// What to do after `RegEnumKeyExW` returned `status`.
///
/// Only a name too long for the buffer lets the loop go on: a name that long
/// is not one the caller looks for, and the entries after it still can be.
/// Any other error, such as `ERROR_KEY_DELETED` after the key was removed
/// under us, repeats for every index, so the loop stops instead of running
/// through all four billion of them.
fn after_enumeration(status: u32) -> EnumerationStep {
    match status {
        ERROR_SUCCESS => EnumerationStep::Take,
        ERROR_MORE_DATA => EnumerationStep::Skip,
        // `ERROR_NO_MORE_ITEMS` is the normal end; the rest are failures.
        _ => EnumerationStep::Stop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sensor::{Sample, SampleHeader};
    use crate::test_pipe;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER,
        ERROR_KEY_DELETED, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_UNSUPPORTED_TYPE,
        SetLastError,
    };
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::System::Memory::{LMEM_FIXED, LocalAlloc};

    /// World-readable, so the test also passes for a non-elevated user.
    const TEST_SDDL: &str = "D:(A;;GA;;;WD)";

    fn unique_name(tag: &str) -> String {
        format!(r"Local\SysPilot-Test.{tag}.{}", std::process::id())
    }

    #[test]
    fn the_os_build_is_the_one_the_registry_records() {
        let build = os_build();
        // Windows 10 1809, the oldest this runs on, is build 17763.
        assert!(build >= 17763, "(Windows build): expected 17763 or later | received: {build}");
        let recorded =
            machine_text(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuildNumber")
                .and_then(|text| text.trim().parse::<u32>().ok());
        assert_eq!(
            recorded,
            Some(build),
            "(Windows build): expected RtlGetVersion to match CurrentBuildNumber | received: {build}"
        );
    }

    #[test]
    fn only_the_on_bit_turns_contrast_on() {
        assert!(contrast_flags_say_on(HCF_HIGHCONTRASTON));
        assert!(contrast_flags_say_on(HCF_HIGHCONTRASTON | 0x2));
        assert!(!contrast_flags_say_on(0));
        // HCF_AVAILABLE and HCF_HOTKEYACTIVE alone do not mean on.
        assert!(!contrast_flags_say_on(0x2 | 0x4));
    }

    #[test]
    fn windows_answers_the_high_contrast_question() {
        let answer = query_high_contrast();
        assert!(answer.is_some(), "(SPI_GETHIGHCONTRAST): expected an answer | received: failure");
        assert_eq!(
            high_contrast(),
            answer.unwrap_or(false),
            "(high contrast): expected the asked answer"
        );
    }

    #[test]
    fn program_data_is_on_the_drive_of_a_plain_windows_directory() {
        for (windows, expected) in [
            (r"C:\Windows", r"C:\ProgramData"),
            (r"D:\Windows", r"D:\ProgramData"),
            // Case is kept as the kernel reports it.
            (r"c:\windows", r"c:\ProgramData"),
            (r"C:\WINDOWS", r"C:\ProgramData"),
        ] {
            let found = program_data_under(Path::new(windows)).unwrap();
            assert_eq!(
                found,
                Path::new(expected),
                "(program_data_under({windows})): expected {expected} | received: {found:?}"
            );
        }
    }

    #[test]
    fn program_data_is_not_found_under_anything_but_a_plain_drive_path() {
        for windows in [
            r"\\localhost\c$\Windows",
            r"\\?\C:\Windows",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\Windows",
            r"\\.\C:\Windows",
            r"C:Windows",
            r"C:",
            r"Z",
            r"Windows",
            r"\Windows",
            r"1:\Windows",
            "",
        ] {
            let refused = program_data_under(Path::new(windows)).map_err(|error| error.kind());
            assert_eq!(
                refused,
                Err(io::ErrorKind::InvalidInput),
                "(program_data_under({windows})): expected a refusal as invalid input"
            );
        }
    }

    #[test]
    fn the_windows_directory_is_a_plain_drive_path_whatever_the_environment_says() {
        let windows = windows_directory().unwrap();
        assert!(
            windows.is_dir(),
            "(Windows directory): expected a directory | received: {windows:?}"
        );
        // The drive is the machine's, but the shape is not: its own letter
        // and `ProgramData`, as `program_data_under` builds it.
        let drive = windows.to_str().and_then(|text| text.chars().next());
        let found = program_data_under(&windows).map_err(|error| error.kind());
        assert_eq!(
            found,
            Ok(PathBuf::from(format!("{}:\\ProgramData", drive.unwrap_or('?')))),
            "(Windows directory {windows:?}): expected ProgramData on its own drive"
        );
    }

    #[test]
    fn wide_strings_are_nul_terminated() {
        assert_eq!(wide("ab"), [0x61, 0x62, 0]);
    }

    #[test]
    fn a_wide_buffer_is_read_up_to_its_first_nul() {
        let cases: [(&str, &[u16], &str); 5] = [
            ("no NUL", &[0x61, 0x62], "ab"),
            ("NUL in the middle", &[0x61, 0, 0x62, 0], "a"),
            ("only a NUL", &[0, 0x61], ""),
            ("empty buffer", &[], ""),
            // An unpaired high surrogate, as a corrupt name may hold.
            ("lone surrogate", &[0x61, 0xD800, 0x62, 0], "a\u{FFFD}b"),
        ];
        for (what, buffer, expected) in cases {
            assert_eq!(
                from_wide(buffer),
                expected,
                "({what}): expected the text before the first NUL | buffer: {buffer:?}"
            );
        }
    }

    #[test]
    fn the_last_error_is_the_code_the_thread_set() {
        for code in [ERROR_INVALID_HANDLE, ERROR_PIPE_BUSY, 0] {
            // SAFETY: trivially safe; sets the calling thread's last error.
            unsafe { SetLastError(code) };
            let received = last_error_code();
            assert_eq!(
                received, code,
                "(last_error_code after SetLastError({code})): expected {code} | received: {received}"
            );
        }
    }

    #[test]
    fn the_last_error_is_the_code_of_the_call_that_failed() {
        let name = wide(&unique_name("no-such-section"));
        // SAFETY: `name` is NUL-terminated and outlives the call.
        let handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr()) };
        assert!(handle.is_null(), "(OpenFileMappingW of a missing section): expected null");
        let received = last_error_code();
        assert_eq!(
            received, ERROR_FILE_NOT_FOUND,
            "(last_error_code after a failed open): expected ERROR_FILE_NOT_FOUND | received: {received}"
        );
    }

    #[test]
    fn handle_wrapper_rejects_null_and_invalid_handles_with_the_last_error() {
        for (label, handle) in
            [("null", ptr::null_mut()), ("INVALID_HANDLE_VALUE", INVALID_HANDLE_VALUE)]
        {
            // SAFETY: trivially safe; sets the calling thread's last error.
            unsafe { SetLastError(ERROR_INVALID_HANDLE) };
            // SAFETY: null and `INVALID_HANDLE_VALUE` are the refused cases;
            // nothing is owned or closed.
            let error = unsafe { OwnedHandle::new(handle) }.unwrap_err();
            assert_eq!(
                error.raw_os_error(),
                Some(ERROR_INVALID_HANDLE as i32),
                "(OwnedHandle::new({label})): expected the last OS error | received: {error}"
            );
        }
    }

    #[test]
    fn dropping_a_handle_wrapper_closes_the_handle() {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::IntoRawHandle;

        // A file opened without sharing: a second open works only once the
        // first handle is closed, which shows the close without touching a
        // handle value that another thread may have been given since.
        let path = std::env::temp_dir()
            .join(format!("SysPilot-Test-owned-handle-{}.tmp", std::process::id()));
        let unshared = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(0)
                .open(&path)
        };
        let raw = unshared().unwrap().into_raw_handle();
        // SAFETY: `into_raw_handle` gave up the file's ownership of `raw`, so
        // `owned` is its only owner.
        let owned = unsafe { OwnedHandle::new(raw) }.unwrap();
        assert_eq!(owned.raw(), raw, "(OwnedHandle::raw): expected the wrapped handle");
        let while_held = unshared().map(drop).map_err(|error| error.raw_os_error());
        drop(owned);
        let after_drop = unshared().map(drop).map_err(|error| error.raw_os_error());
        let _ = std::fs::remove_file(&path);
        // 32 is ERROR_SHARING_VIOLATION.
        assert_eq!(while_held, Err(Some(32)), "(second open while the handle is held)");
        assert_eq!(after_drop, Ok(()), "(second open after the drop): expected the file free");
    }

    #[test]
    fn handle_wrapper_can_cross_threads() {
        fn assert_send_and_sync<T: Send + Sync>() {}
        assert_send_and_sync::<OwnedHandle>();
    }

    /// A `LocalAlloc` block holding `text` in UTF-16 and a NUL.
    fn local_string(text: &str) -> LocalMemory<u16> {
        let units: Vec<u16> = wide(text);
        // SAFETY: a fixed block of the size asked for; the result is checked.
        let block = unsafe { LocalAlloc(LMEM_FIXED, units.len() * 2) }.cast::<u16>();
        assert!(!block.is_null(), "(LocalAlloc of {} bytes): expected a block", units.len() * 2);
        // SAFETY: `block` holds room for `units.len()` units and doesn't
        // overlap the vector.
        unsafe { ptr::copy_nonoverlapping(units.as_ptr(), block, units.len()) };
        // SAFETY: `block` is a `LocalAlloc` block that nothing else owns,
        // holding a NUL-terminated string.
        unsafe { LocalMemory::from_raw(block) }.expect("(LocalAlloc block): expected non-null")
    }

    #[test]
    fn a_null_pointer_owns_nothing() {
        // SAFETY: a null pointer is the case `from_raw` answers with `None`.
        let owned = unsafe { LocalMemory::<u32>::from_raw(ptr::null_mut()) };
        assert!(owned.is_none(), "(LocalMemory::from_raw(null)): expected None");
    }

    #[test]
    fn local_memory_reads_what_the_block_holds() {
        // SAFETY: a fixed block of the size asked for; the result is checked.
        let block = unsafe { LocalAlloc(LMEM_FIXED, size_of::<u32>()) }.cast::<u32>();
        assert!(!block.is_null(), "(LocalAlloc): expected a block");
        // SAFETY: `block` is valid for a `u32` write.
        unsafe { block.write(0xC0FF_EE42) };
        // SAFETY: `block` is a `LocalAlloc` block that nothing else owns,
        // now holding an initialised `u32`.
        let owned = unsafe { LocalMemory::from_raw(block) }.expect("(block): expected non-null");
        assert_eq!(owned.as_ptr(), block, "(LocalMemory::as_ptr): expected the block");
        assert_eq!(owned.read(), 0xC0FF_EE42, "(LocalMemory::read): expected the stored value");
    }

    #[test]
    fn local_memory_reads_a_string_up_to_its_terminator() {
        for expected in ["", "S-1-5-18", "pt-BR \u{e9}\u{1f600}"] {
            let received = local_string(expected).text();
            assert_eq!(received, expected, "(LocalMemory::text): expected {expected:?}");
        }
    }

    #[test]
    fn a_sid_is_written_in_its_string_form() {
        for expected in ["S-1-5-18", "S-1-5-32-544", "S-1-1-0"] {
            let text = wide(expected);
            let mut sid: PSID = ptr::null_mut();
            // SAFETY: `text` is NUL-terminated and outlives the call; `sid` is
            // a valid out-pointer.
            let converted = unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) };
            assert_ne!(converted, 0, "(SID {expected}): {}", io::Error::last_os_error());
            // SAFETY: on success `sid` is a `LocalAlloc` block that nothing
            // else owns; it is never read through the guard.
            let owned = unsafe { LocalMemory::from_raw(sid) }.expect("(SID): expected non-null");
            // SAFETY: `owned` holds the valid SID the conversion made.
            let received = unsafe { sid_to_string(owned.as_ptr()) };
            assert_eq!(
                received.as_deref(),
                Some(expected),
                "(sid_to_string): expected {expected} | received: {received:?}"
            );
        }
    }

    /// This process's token, open for queries.
    fn own_token() -> OwnedHandle {
        current_process_token().unwrap_or_else(|error| {
            panic!("(current_process_token): expected a token | received: {error}")
        })
    }

    /// Each call opens a token of its own: closing one leaves the other
    /// usable, and the two name the same account as `whoami` does.
    #[test]
    fn each_call_for_the_process_token_returns_an_owned_handle_of_the_same_user() {
        let first = own_token();
        let second = own_token();
        assert_ne!(
            first.raw(),
            second.raw(),
            "(current_process_token): expected a new handle per call"
        );
        drop(first);
        let sid = token_user_sid(&second);
        assert!(
            sid.as_deref().is_some_and(|sid| sid.starts_with("S-1-")),
            "(token_user_sid after closing the other handle): expected a string SID like S-1-5-... | received: {sid:?}"
        );
        let line = whoami(&["/user", "/fo", "csv", "/nh"]);
        let reported = line.trim().rsplit(',').next().unwrap_or_default().trim_matches('"');
        assert_eq!(sid.as_deref(), Some(reported), "(token user): expected the SID whoami reports");
    }

    /// The access given is the access the handle has: a token opened for
    /// adjusting privileges only can't be asked for its user.
    #[test]
    fn the_token_is_open_with_the_access_asked_for() {
        use windows_sys::Win32::Security::TOKEN_ADJUST_PRIVILEGES;
        let adjust_only =
            current_process_token_with(TOKEN_ADJUST_PRIVILEGES).unwrap_or_else(|error| {
                panic!("(current_process_token_with): expected a token | received: {error}")
            });
        let refused = token_user_sid(&adjust_only);
        assert_eq!(
            refused, None,
            "(token opened without TOKEN_QUERY): expected no user SID | received: {refused:?}"
        );
        let queried = current_process_token_with(TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES)
            .ok()
            .and_then(|token| token_user_sid(&token));
        assert!(
            queried.is_some(),
            "(token opened with TOKEN_QUERY): expected the user SID | received: {queried:?}"
        );
    }

    fn quoted(argument: &str) -> String {
        let mut out = String::new();
        quote_argument(argument, &mut out);
        out
    }

    #[test]
    fn plain_arguments_are_not_quoted() {
        for argument in ["/flushdns", "--instance", r"C:\path\file.txt"] {
            assert_eq!(quoted(argument), argument, "(quoting {argument:?}): expected it as it is");
        }
    }

    #[test]
    fn arguments_with_white_space_quotes_or_nothing_are_quoted_and_escaped() {
        for (argument, expected) in [
            ("", r#""""#),
            ("a b", r#""a b""#),
            ("a\tb", "\"a\tb\""),
            ("a\nb", "\"a\nb\""),
            ("a\x0bb", "\"a\x0bb\""),
            (r#"say "hi""#, r#""say \"hi\"""#),
            (r"C:\dir with space\", r#""C:\dir with space\\""#),
            (r#"a\"b"#, r#""a\\\"b""#),
        ] {
            let actual = quoted(argument);
            assert_eq!(
                actual, expected,
                "(quoting {argument:?}): expected {expected} | received: {actual}"
            );
        }
    }

    /// The token of a process opened by ID is the same user's, and a handle
    /// that is not a process is refused with the system's error.
    #[test]
    fn the_token_of_a_process_handle_is_that_processes_and_a_file_is_refused() {
        use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
        let pid = std::process::id();
        let process = crate::process::open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)
            .unwrap_or_else(|error| panic!("(OpenProcess): expected a handle | received: {error}"));
        let token = process_token(&process, TOKEN_QUERY).unwrap_or_else(|error| {
            panic!("(process_token): expected a token | received: {error}")
        });
        assert_eq!(
            token_user_sid(&token),
            token_user_sid(&own_token()),
            "(process_token of this process): expected this process's user"
        );
        let refused = process_token(&file_handle(), TOKEN_QUERY);
        assert!(
            refused.is_err(),
            "(process_token of a file handle): expected an error | received: a token"
        );
    }

    /// A handle that is not a token: an open file.
    fn file_handle() -> OwnedHandle {
        use std::os::windows::io::IntoRawHandle;
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        // SAFETY: `into_raw_handle` gave up the file's ownership of the
        // handle, so the wrapper is its only owner.
        unsafe { OwnedHandle::new(file.into_raw_handle()) }.unwrap()
    }

    /// What `whoami` prints for `arguments`, which no code of ours produced.
    fn whoami(arguments: &[&str]) -> String {
        let program = windows_directory().unwrap().join(r"System32\whoami.exe");
        let output = std::process::Command::new(program).args(arguments).output().unwrap();
        assert!(
            output.status.success(),
            "(whoami {arguments:?}): expected success | received: {output:?}"
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn the_user_of_a_token_is_the_one_whoami_reports() {
        let sid = token_user_sid(&own_token());
        assert!(
            sid.as_deref().is_some_and(|sid| sid.starts_with("S-1-")),
            "(token_user_sid): expected a string SID like S-1-5-... | received: {sid:?}"
        );
        // `"DOMAIN\user","S-1-5-21-..."`: the SID is the last quoted field.
        let line = whoami(&["/user", "/fo", "csv", "/nh"]);
        let reported = line.trim().rsplit(',').next().unwrap_or_default().trim_matches('"');
        assert_eq!(
            sid.as_deref(),
            Some(reported),
            "(token_user_sid): expected the SID whoami reports | received: {sid:?}"
        );
    }

    #[test]
    fn the_elevation_of_a_token_is_the_one_whoami_reports() {
        let elevated = token_is_elevated(&own_token());
        // An elevated administrator runs at High integrity (S-1-16-12288) and
        // LocalSystem at System (S-1-16-16384); a standard user and an
        // unelevated administrator at Medium. The SID is read, not the
        // level's name, which the system's language translates.
        let groups = whoami(&["/groups", "/fo", "csv", "/nh"]);
        let expected = groups.contains("\"S-1-16-12288\"") || groups.contains("\"S-1-16-16384\"");
        assert_eq!(
            elevated.as_ref().ok(),
            Some(&expected),
            "(token_is_elevated): expected {expected} (integrity level in whoami /groups) | received: {elevated:?}"
        );
    }

    #[test]
    fn a_handle_that_is_not_a_token_has_no_user_and_no_elevation() {
        let file = file_handle();
        let sid = token_user_sid(&file);
        assert_eq!(sid, None, "(token_user_sid of a file handle): expected None");
        let error = token_is_elevated(&file).unwrap_err();
        assert_eq!(
            error.raw_os_error(),
            Some(ERROR_INVALID_HANDLE as i32),
            "(token_is_elevated of a file handle): expected ERROR_INVALID_HANDLE | received: {error}"
        );
    }

    /// A path in the temp folder that is free now and removed when this drops.
    struct ScratchPath(PathBuf);

    impl ScratchPath {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("SysPilot-Test-create-dir-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for ScratchPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_directory_is_made_once_and_refused_as_existing_after() {
        let scratch = ScratchPath::new("once");
        let descriptor = SecurityDescriptor::from_sddl(TEST_SDDL).unwrap();
        let first = create_dir_with(&scratch.0, &descriptor);
        assert!(first.is_ok(), "(create_dir_with a new path): expected Ok | received: {first:?}");
        assert!(scratch.0.is_dir(), "(create_dir_with): expected a directory at the path");
        let second = create_dir_with(&scratch.0, &descriptor).unwrap_err();
        assert_eq!(
            second.raw_os_error(),
            Some(ERROR_ALREADY_EXISTS as i32),
            "(create_dir_with an existing directory): expected ERROR_ALREADY_EXISTS | received: {second}"
        );
    }

    #[test]
    fn a_file_in_the_way_is_refused_as_existing() {
        let scratch = ScratchPath::new("file");
        std::fs::write(&scratch.0, "not a directory").unwrap();
        let descriptor = SecurityDescriptor::from_sddl(TEST_SDDL).unwrap();
        let received = create_dir_with(&scratch.0, &descriptor);
        // The cleanup removes a directory tree, so take the file away here.
        std::fs::remove_file(&scratch.0).unwrap();
        let error = received.unwrap_err();
        assert_eq!(
            error.raw_os_error(),
            Some(ERROR_ALREADY_EXISTS as i32),
            "(create_dir_with over a file): expected ERROR_ALREADY_EXISTS | received: {error}"
        );
    }

    #[test]
    fn a_directory_under_a_missing_parent_is_an_error_with_the_system_code() {
        let scratch = ScratchPath::new("orphan");
        let descriptor = SecurityDescriptor::from_sddl(TEST_SDDL).unwrap();
        let error = create_dir_with(&scratch.0.join("child"), &descriptor).unwrap_err();
        assert_eq!(
            error.raw_os_error(),
            Some(ERROR_PATH_NOT_FOUND as i32),
            "(create_dir_with under a missing parent): expected ERROR_PATH_NOT_FOUND | received: {error}"
        );
    }

    #[test]
    fn attributes_point_at_their_descriptor_and_are_not_inheritable() {
        let descriptor = SecurityDescriptor::from_sddl(TEST_SDDL).unwrap();
        let attributes = descriptor.attributes();
        // SAFETY: `as_ptr` points at the structure inside `attributes`, alive here.
        let raw = unsafe { *attributes.as_ptr() };
        assert_eq!(
            (raw.nLength as usize, raw.lpSecurityDescriptor, raw.bInheritHandle),
            (size_of::<SECURITY_ATTRIBUTES>(), descriptor.raw(), 0),
            "(SecurityDescriptor::attributes): expected its own size, the descriptor, not inheritable"
        );
    }

    #[test]
    fn invalid_sddl_is_an_error() {
        let error = SecurityDescriptor::from_sddl("not sddl").err().unwrap();
        assert_eq!(
            error.raw_os_error(),
            Some(ERROR_INVALID_PARAMETER as i32),
            "(SDDL \"not sddl\"): expected ERROR_INVALID_PARAMETER | received: {error}"
        );
    }

    #[test]
    fn section_written_through_one_mapping_is_read_through_another() {
        let name = unique_name("section");
        let security = SecurityDescriptor::from_sddl(TEST_SDDL).unwrap();
        let writable = MappedSection::create(&name, &security).unwrap();
        let mut writer = SectionWriter::new(writable.words()).unwrap();
        writer.publish(42, 1, [Sample { id: 5, value: Some(36.6) }]);

        let read_only = ReadOnlySection::open(&name).unwrap();
        let mut samples = Vec::new();
        let header = read_only.reader().unwrap().read(&mut samples).unwrap();
        assert_eq!(header.timestamp_ms, 42);
        assert_eq!(samples, [Sample { id: 5, value: Some(36.6) }]);
    }

    #[test]
    fn a_read_only_section_without_a_header_is_no_section_to_read() {
        let name = unique_name("headerless");
        let security = SecurityDescriptor::from_sddl(TEST_SDDL).unwrap();
        // Created but never given a header by a writer.
        let _blank = MappedSection::create(&name, &security).unwrap();
        let read_only = ReadOnlySection::open(&name).unwrap();
        let error = read_only.reader().err();
        assert_eq!(
            error,
            Some(crate::sensor::SectionError::BadMagic { received: 0 }),
            "(reader of a blank section): expected BadMagic with 0 | received: {error:?}"
        );
    }

    /// Only an elevated token can make a section owned by Administrators or
    /// SYSTEM, or gets past the access list of one that is there already to
    /// the check of its owner.
    fn require_elevation(test: &str) {
        let elevated = token_is_elevated(&own_token());
        assert!(
            matches!(elevated, Ok(true)),
            "({test}): expected an elevated terminal | received: {elevated:?}"
        );
    }

    /// Readable by everyone, owned as `owner` says (`BA` or a string SID), the
    /// way the service describes its own section. `SY` is not an option: a
    /// token without `SeRestorePrivilege` enabled, such as the CI runner's,
    /// can't assign it (`ERROR_INVALID_OWNER`). SYSTEM as an owner is covered
    /// by `the_owner_of_a_directory_is_read_through_its_handle`.
    fn section_security_owned_by(owner: &str) -> SecurityDescriptor {
        SecurityDescriptor::from_sddl(&format!("O:{owner}D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;WD)"))
            .unwrap_or_else(|error| {
                panic!("(SDDL with owner {owner}): expected a descriptor | received: {error}")
            })
    }

    /// A section of `bytes` bytes made without `MappedSection`, to stand for
    /// one that something else prepared.
    fn raw_section(name: &str, bytes: u32, security: &SecurityDescriptor) -> OwnedHandle {
        let wide_name = wide(name);
        let attributes = security.attributes();
        // SAFETY: `attributes` (which borrows `security`) and `wide_name`
        // outlive the call; `INVALID_HANDLE_VALUE` requests a pagefile-backed
        // section.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                attributes.as_ptr(),
                PAGE_READWRITE,
                0,
                bytes,
                wide_name.as_ptr(),
            )
        };
        // SAFETY: `CreateFileMappingW` returned `handle` to this caller
        // alone, or null on failure, which `new` refuses.
        unsafe { OwnedHandle::new(handle) }.unwrap_or_else(|error| {
            panic!(
                "(CreateFileMappingW {name}, {bytes} bytes): expected a section | received: {error}"
            )
        })
    }

    /// The service restarts while a reader still has the old section open:
    /// the kernel object outlives the writer, and the new writer must take
    /// it over instead of failing to start.
    fn a_leftover_section_owned_by(owner: &str) {
        let name = unique_name(&format!("leftover-{owner}"));
        let security = section_security_owned_by(owner);
        let first = MappedSection::create(&name, &security).unwrap();
        SectionWriter::new(first.words()).unwrap().publish(
            100,
            7,
            [Sample { id: 1, value: Some(10.0) }],
        );
        // The app's mapping: it outlives the service that made the section.
        let read_only = ReadOnlySection::open(&name).unwrap();
        let reader = read_only.reader().unwrap();
        drop(first);

        let second = MappedSection::create(&name, &security).unwrap_or_else(|error| {
            panic!("(create over a leftover section owned by {owner}): expected it adopted | received: {error}")
        });

        let mut samples = Vec::new();
        let header = reader.read(&mut samples).unwrap();
        assert_eq!(
            (header, samples.len()),
            (SampleHeader { timestamp_ms: 0, generation: 0 }, 0),
            "(old reader before the first publish): expected the empty sample, not the old one"
        );
        let mut writer = SectionWriter::new(second.words()).unwrap();
        writer.publish(200, 1, [Sample { id: 2, value: Some(20.0) }]);
        let header = reader.read(&mut samples).unwrap();
        assert_eq!(
            (header, samples.as_slice()),
            (
                SampleHeader { timestamp_ms: 200, generation: 1 },
                &[Sample { id: 2, value: Some(20.0) }][..]
            ),
            "(old reader after the new writer's publish)"
        );
    }

    #[test]
    fn a_section_left_alive_by_a_reader_is_adopted_when_administrators_own_it() {
        require_elevation("adopt a section owned by Administrators");
        a_leftover_section_owned_by("BA");
    }

    #[test]
    fn a_section_another_owner_made_is_refused() {
        require_elevation("create over a section another account owns");
        let user = token_user_sid(&own_token()).unwrap();
        let name = unique_name("untrusted-owner");
        let security = section_security_owned_by(&user);
        let _first = MappedSection::create(&name, &security).unwrap();

        let error = MappedSection::create(&name, &security).err().unwrap_or_else(|| {
            panic!(
                "(create over a section owned by {user}): expected a refusal | received: adopted"
            )
        });
        assert_eq!(
            error.kind(),
            io::ErrorKind::AlreadyExists,
            "(create over a section owned by {user}): expected AlreadyExists | received: {error}"
        );
        assert!(
            error.to_string().contains(&user),
            "(create over a section owned by {user}): expected the message to name the owner | received: {error}"
        );
    }

    #[test]
    fn a_section_too_small_to_hold_the_layout_is_refused() {
        require_elevation("refuse a small section owned by Administrators");
        let name = unique_name("too-small");
        let security = section_security_owned_by("BA");
        let _small = raw_section(&name, 4096, &security);

        let error = MappedSection::create(&name, &security).err().unwrap_or_else(|| {
            panic!("(create over a 4096-byte section): expected a refusal | received: adopted")
        });
        assert!(
            error.kind() == io::ErrorKind::AlreadyExists
                && error.to_string().contains(&format!("at least {SECTION_BYTES} bytes"))
                && error.to_string().contains("an existing one of 4096 bytes"),
            "(create over a 4096-byte section): expected AlreadyExists naming {SECTION_BYTES} and 4096 bytes | received: {error}"
        );
    }

    #[test]
    fn opening_a_missing_section_fails() {
        let error = ReadOnlySection::open(&unique_name("missing")).err().unwrap();
        assert_eq!(
            error.raw_os_error(),
            Some(ERROR_FILE_NOT_FOUND as i32),
            "(open of a missing section): expected ERROR_FILE_NOT_FOUND | received: {error}"
        );
    }

    #[test]
    fn connecting_to_a_missing_pipe_reports_not_found() {
        let error = PipeStream::connect(r"\\.\pipe\SysPilot-Test.no-such-pipe", 10).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn what_one_end_of_a_pipe_writes_the_other_reads() {
        let name = test_pipe::unique_name("round-trip");
        let mut server = test_pipe::server_instance(&name, 1).unwrap();
        let mut client = PipeStream::connect(&name, 1000).unwrap();
        client.write_all(b"ping").unwrap();
        let mut received = [0u8; 4];
        server.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"ping", "(server read of the client's bytes)");
        server.write_all(b"pong").unwrap();
        client.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"pong", "(client read of the server's bytes)");
    }

    /// A pipe all of whose instances are busy. A wait ends early, as one does
    /// when an instance frees up and another client takes it first, so the
    /// caller goes round again.
    struct FakeBusyPipe {
        opens: std::cell::Cell<u32>,
        waits_asked: std::cell::RefCell<Vec<u32>>,
    }

    impl FakeBusyPipe {
        fn new() -> Self {
            Self { opens: std::cell::Cell::new(0), waits_asked: std::cell::RefCell::default() }
        }
    }

    impl PipeEntrance for FakeBusyPipe {
        fn open(&self) -> io::Result<File> {
            self.opens.set(self.opens.get() + 1);
            // A connect that never gives up would otherwise spin here for ever.
            assert!(
                self.opens.get() <= 500,
                "(connect to a busy pipe): expected it to give up at its deadline | received: {} opens",
                self.opens.get()
            );
            Err(io::Error::from_raw_os_error(ERROR_PIPE_BUSY.cast_signed()))
        }

        fn wait_for_instance(&self, timeout_ms: u32) -> io::Result<()> {
            self.waits_asked.borrow_mut().push(timeout_ms);
            std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(30))));
            Ok(())
        }
    }

    #[test]
    fn a_pipe_that_stays_busy_is_given_up_on_at_one_deadline() {
        let pipe = FakeBusyPipe::new();
        let started = Instant::now();
        let error = connect_before(&pipe, started + Duration::from_millis(200)).unwrap_err();
        let waited = started.elapsed();
        assert_eq!(
            error.kind(),
            io::ErrorKind::TimedOut,
            "(connect to a pipe that stays busy): expected TimedOut | received: {error}"
        );
        assert!(
            waited >= Duration::from_millis(200),
            "(connect to a pipe that stays busy): expected to wait out the 200 ms | received: {waited:?}"
        );
        let asked = pipe.waits_asked.borrow().clone();
        assert!(
            asked.len() > 1 && asked[0] <= 200,
            "(waits asked): expected several, the first within 200 ms | received: {asked:?}"
        );
        // Each wait gets what is left, never the full time again.
        assert!(
            asked.windows(2).all(|pair| pair[1] < pair[0]),
            "(waits asked): expected each shorter than the one before | received: {asked:?}"
        );
    }

    #[test]
    fn the_time_left_to_wait_counts_down_to_the_deadline() {
        let start = Instant::now();
        let at = |millis: u64| start + Duration::from_millis(millis);
        for (deadline, now, expected) in [
            (at(3000), at(0), Some(3000)),
            (at(3000), at(2999), Some(1)),
            // A remainder under a millisecond still waits one.
            (start + Duration::from_micros(100), start, Some(1)),
            (at(1000), at(1000), None),
            (at(1000), at(1500), None),
            (start + Duration::from_secs(u64::from(u32::MAX)), start, Some(u32::MAX - 1)),
        ] {
            assert_eq!(
                wait_left(deadline, now),
                expected,
                "(wait_left of a deadline {:?} ahead): expected {expected:?}",
                deadline.checked_duration_since(now)
            );
        }
    }

    #[test]
    fn a_busy_pipe_is_waited_for_until_an_instance_frees_up() {
        let name = test_pipe::unique_name("freed");
        let server = test_pipe::server_instance(&name, 1).unwrap();
        let _first = PipeStream::connect(&name, 1000).unwrap();
        // The only instance is taken. The server lets the first client go
        // and listens again after a while.
        let serving = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            let served = test_pipe::serve_the_next_client(&server);
            (server, served)
        });
        let started = Instant::now();
        let second = PipeStream::connect(&name, 5000);
        let waited = started.elapsed();
        let (mut server, served) = serving.join().unwrap();
        assert!(served.is_ok(), "(server listening again): expected Ok | received: {served:?}");
        let mut second = second.unwrap_or_else(|error| {
            panic!("(connect while busy): expected to get in when the instance freed | received: {error}")
        });
        assert!(
            waited >= Duration::from_millis(100) && waited < Duration::from_secs(5),
            "(connect while busy): expected to wait for the instance | received: {waited:?}"
        );
        second.write_all(b"in").unwrap();
        let mut received = [0u8; 2];
        server.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"in", "(bytes through the second connection)");
    }

    #[test]
    fn a_pipe_with_every_instance_taken_times_out_after_the_time_given() {
        let name = test_pipe::unique_name("taken");
        let _server = test_pipe::server_instance(&name, 1).unwrap();
        let _first = PipeStream::connect(&name, 1000).unwrap();
        let started = Instant::now();
        let error = PipeStream::connect(&name, 300).unwrap_err();
        let waited = started.elapsed();
        assert_eq!(
            error.kind(),
            io::ErrorKind::TimedOut,
            "(connect to a pipe with every instance taken): expected TimedOut | received: {error}"
        );
        assert!(
            waited >= Duration::from_millis(250) && waited < Duration::from_secs(5),
            "(connect to a pipe with every instance taken): expected about 300 ms | received: {waited:?}"
        );
    }

    /// A read into no bytes has nothing to wait for, so it must not wait for
    /// the peer to write some.
    #[test]
    fn reading_into_an_empty_buffer_returns_at_once_on_a_quiet_pipe() {
        let name = test_pipe::unique_name("empty-read");
        let server = test_pipe::server_instance(&name, 1).unwrap();
        let mut client = PipeStream::connect(&name, 1000).unwrap();
        let (done, outcome) = std::sync::mpsc::channel();
        // On its own thread, so that a read that blocks fails this test
        // instead of hanging it: dropping the server below ends the read.
        let reader = std::thread::spawn(move || {
            let read = client.read(&mut []);
            let _ = done.send(read.map_err(|error| error.to_string()));
        });
        let received = outcome.recv_timeout(std::time::Duration::from_secs(5));
        drop(server);
        let _ = reader.join();
        assert_eq!(
            received,
            Ok(Ok(0)),
            "(read into an empty buffer on a pipe with no data): expected Ok(0) at once"
        );
    }

    /// `RegGetValueW` as the registry answers it for a `REG_SZ` value whose
    /// length in units, terminator included, is the next of `lengths` at each
    /// call (the last one repeats), so a value that grows between two calls
    /// can be had without the registry.
    struct GrowingValue {
        lengths: Vec<usize>,
        status: Option<u32>,
        calls: usize,
    }

    impl GrowingValue {
        fn of_lengths(lengths: &[usize]) -> Self {
            Self { lengths: lengths.to_vec(), status: None, calls: 0 }
        }

        /// A value that can't be read, whatever its length: the call fails
        /// with `status`.
        fn failing_with(status: u32) -> Self {
            Self { lengths: vec![1], status: Some(status), calls: 0 }
        }

        fn read(&mut self, units: &mut [u16], bytes: &mut u32) -> u32 {
            let length = self.lengths[self.calls.min(self.lengths.len() - 1)];
            self.calls += 1;
            if let Some(status) = self.status {
                return status;
            }
            let needed = (length * 2) as u32;
            if *bytes < needed {
                *bytes = needed;
                return ERROR_MORE_DATA;
            }
            units[..length - 1].fill(u16::from(b'a'));
            units[length - 1] = 0;
            *bytes = needed;
            ERROR_SUCCESS
        }
    }

    fn text_read_from(value: &mut GrowingValue) -> Option<String> {
        read_text_growing(|units, bytes| value.read(units, bytes)).map(|units| from_wide(&units))
    }

    #[test]
    fn a_text_that_fits_the_first_buffer_takes_one_read() {
        let mut value = GrowingValue::of_lengths(&[9]);
        assert_eq!(text_read_from(&mut value).as_deref(), Some("aaaaaaaa"), "(text read)");
        assert_eq!(value.calls, 1, "(reads of a value that fits the first buffer)");
    }

    #[test]
    fn a_text_longer_than_the_first_buffer_is_read_whole() {
        let length = TEXT_START_UNITS * 10;
        let mut value = GrowingValue::of_lengths(&[length]);
        let text = text_read_from(&mut value);
        assert_eq!(
            text.as_deref().map(str::len),
            Some(length - 1),
            "(characters read of a value of {length} units): expected all but the terminator"
        );
        assert_eq!(value.calls, 2, "(reads: one that sized the value, one that took it)");
    }

    /// The value was longer again by the time the second call came, which
    /// the read used to answer with nothing.
    #[test]
    fn a_text_that_grows_between_the_reads_is_still_read_whole() {
        let mut value = GrowingValue::of_lengths(&[400, 900, 3000]);
        let text = text_read_from(&mut value);
        assert_eq!(
            text.as_deref().map(str::len),
            Some(2999),
            "(characters read of a value that grew twice): expected 2999"
        );
        assert_eq!(
            value.calls, 4,
            "(reads of a value that grew twice): expected one for each length and one with room for the last"
        );
    }

    #[test]
    fn a_text_that_keeps_growing_is_given_up_after_the_attempts() {
        let lengths: Vec<usize> = (1..=100).map(|step| TEXT_START_UNITS + step * 10).collect();
        let mut value = GrowingValue::of_lengths(&lengths);
        assert_eq!(
            text_read_from(&mut value),
            None,
            "(a value that is longer at every read): expected no text"
        );
        assert_eq!(
            value.calls, TEXT_ATTEMPTS,
            "(reads of a value that is longer at every read): expected the attempts"
        );
    }

    #[test]
    fn a_text_beyond_the_largest_buffer_reads_as_missing() {
        let mut value = GrowingValue::of_lengths(&[TEXT_MAX_UNITS + 1]);
        assert_eq!(
            text_read_from(&mut value),
            None,
            "(a value of {} units): expected no text",
            TEXT_MAX_UNITS + 1
        );
        assert_eq!(value.calls, 1, "(reads of a value past the limit): expected no second try");
        let mut value = GrowingValue::of_lengths(&[TEXT_MAX_UNITS]);
        assert_eq!(
            text_read_from(&mut value).map(|text| text.len()),
            Some(TEXT_MAX_UNITS - 1),
            "(a value of {TEXT_MAX_UNITS} units, the most there is room for)"
        );
    }

    #[test]
    fn a_read_that_fails_for_another_reason_is_not_repeated() {
        for status in [ERROR_FILE_NOT_FOUND, ERROR_ACCESS_DENIED, ERROR_UNSUPPORTED_TYPE] {
            let mut value = GrowingValue::failing_with(status);
            assert_eq!(text_read_from(&mut value), None, "(status {status}): expected no text");
            assert_eq!(value.calls, 1, "(reads that failed with status {status})");
        }
    }

    #[test]
    fn the_next_buffer_covers_what_was_reported_and_a_unit_more() {
        assert_eq!(next_text_units(1000, 256), Some(501), "(1000 bytes: 500 units and one more)");
        assert_eq!(next_text_units(1001, 256), Some(502), "(an odd size rounds up)");
        assert_eq!(next_text_units(0, 256), Some(257), "(nothing reported still grows)");
    }

    #[test]
    fn the_next_buffer_is_always_larger_than_the_last() {
        for (needed_bytes, current) in [(10, 256), (512, 256), (514, 256), (2, 1000)] {
            let next = next_text_units(needed_bytes, current);
            assert!(
                next.is_some_and(|units| units > current),
                "(after {needed_bytes} bytes reported over {current} units): expected more than {current} | received: {next:?}"
            );
        }
    }

    #[test]
    fn the_next_buffer_stops_at_the_largest() {
        let largest = (TEXT_MAX_UNITS * 2) as u32;
        assert_eq!(next_text_units(largest, 256), Some(TEXT_MAX_UNITS), "(a value that just fits)");
        assert_eq!(next_text_units(largest + 2, 256), None, "(a value one unit too long)");
        assert_eq!(next_text_units(u32::MAX, 256), None, "(a size of u32::MAX)");
        assert_eq!(
            next_text_units(largest, TEXT_MAX_UNITS),
            None,
            "(a buffer of the largest size, found too small again)"
        );
    }

    const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

    #[test]
    fn a_machine_text_that_exists_is_read_whole() {
        let build = machine_text(CURRENT_VERSION, "CurrentBuildNumber");
        assert!(
            build.as_deref().is_some_and(|text| text.parse::<u32>().is_ok()),
            "(CurrentBuildNumber): expected digits | received: {build:?}"
        );
    }

    #[test]
    fn a_missing_or_mistyped_machine_text_reads_as_nothing() {
        assert_eq!(
            machine_text(r"SOFTWARE\SysPilot-Test\Never\Created", "Value"),
            None,
            "(missing key): expected no text"
        );
        assert_eq!(
            machine_text(CURRENT_VERSION, "NoSuchValue"),
            None,
            "(missing value): expected no text"
        );
        assert_eq!(
            machine_text(CURRENT_VERSION, "CurrentMajorVersionNumber"),
            None,
            "(a REG_DWORD): expected no text"
        );
    }

    /// `ProfilesDirectory` is a `REG_EXPAND_SZ` on every Windows install:
    /// `%SystemDrive%\Users` as stored.
    const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

    #[test]
    fn an_expandable_machine_text_comes_back_as_stored_and_only_when_asked_for() {
        assert_eq!(
            machine_text_unexpanded(PROFILE_LIST, "ProfilesDirectory").as_deref(),
            Some(r"%SystemDrive%\Users"),
            "(REG_EXPAND_SZ read unexpanded): expected the stored text"
        );
        let expanded = machine_text(PROFILE_LIST, "ProfilesDirectory");
        assert!(
            expanded.as_deref().is_some_and(|text| !text.contains('%')),
            "(REG_EXPAND_SZ read with machine_text): expected it expanded | received: {expanded:?}"
        );
        assert_eq!(
            machine_text_unexpanded(CURRENT_VERSION, "CurrentBuildNumber")
                .map(|text| { text.parse::<u32>().is_ok() }),
            Some(true),
            "(REG_SZ read unexpanded): expected digits"
        );
        assert_eq!(
            machine_text_unexpanded(CURRENT_VERSION, "CurrentMajorVersionNumber"),
            None,
            "(a REG_DWORD): expected no text"
        );
    }

    #[test]
    fn an_account_that_is_not_a_user_is_refused() {
        // A well-known group. Most well-known names are translated; SYSTEM's
        // is the same in every language.
        let account = r"NT AUTHORITY\SYSTEM";
        let refused = account_sid(account);
        assert!(
            refused.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::InvalidInput),
            "(account_sid({account})): expected InvalidInput, not a user | received: {refused:?}"
        );
    }

    #[test]
    fn a_missing_owner_is_an_error_and_a_present_one_passes() {
        let refused = present_owner(ptr::null_mut()).unwrap_err();
        assert_eq!(
            (refused.kind(), refused.to_string()),
            (
                io::ErrorKind::InvalidData,
                "(object owner): expected an owner SID | received: none".to_owned()
            ),
        );
        let sid = 8usize as PSID;
        assert_eq!(present_owner(sid).ok(), Some(sid), "(a non-null owner)");
    }

    #[test]
    fn the_account_whoami_names_resolves_to_the_process_token_sid() {
        let account = whoami(&[]);
        let account = account.trim();
        assert_eq!(
            account_sid(account).ok(),
            token_user_sid(&own_token()),
            "(account_sid({account})): expected the SID of the process token"
        );
    }

    #[test]
    fn an_account_that_does_not_exist_is_an_error() {
        let refused = account_sid(r"SysPilot-Test-Nowhere\NoSuchAccount");
        assert!(
            refused.is_err(),
            "(account_sid of a missing account): expected an error | received: {refused:?}"
        );
    }

    #[test]
    fn the_owner_of_a_directory_is_read_through_its_handle() {
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL};

        let program_data = program_data_directory().unwrap();
        let handle = OpenOptions::new()
            .access_mode(READ_CONTROL)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&program_data)
            .unwrap_or_else(|error| {
                panic!("(open {}): expected it opened | received: {error}", program_data.display())
            });
        assert_eq!(
            object_owner_sid(&handle).ok().as_deref(),
            Some(LOCAL_SYSTEM_SID),
            "(owner of {}): expected SYSTEM",
            program_data.display()
        );
        // The same answer the privileged-owner check gives.
        assert!(is_owned_by_system_or_administrators(&handle).unwrap());
    }

    #[test]
    fn the_subkeys_of_a_key_that_exists_are_listed() {
        let names = machine_subkeys(r"HARDWARE\DESCRIPTION\System\CentralProcessor");
        assert!(
            names.iter().any(|name| name == "0"),
            "(subkeys of CentralProcessor): expected \"0\" | received: {names:?}"
        );
    }

    #[test]
    fn the_subkeys_of_a_missing_key_are_empty() {
        assert!(
            machine_subkeys(r"SOFTWARE\SysPilot-Test\Never\Created").is_empty(),
            "(missing key): expected no subkeys"
        );
    }

    #[test]
    fn a_subkey_listing_goes_on_only_after_a_name_or_one_too_long() {
        assert_eq!(after_enumeration(ERROR_SUCCESS), EnumerationStep::Take, "(success)");
        assert_eq!(after_enumeration(ERROR_MORE_DATA), EnumerationStep::Skip, "(more data)");
        assert_eq!(
            after_enumeration(ERROR_NO_MORE_ITEMS),
            EnumerationStep::Stop,
            "(no more items)"
        );
    }

    /// A key removed during the listing answers every index with the same
    /// error. The loop used to `continue` on it and run through all of the
    /// `u32` indices, and wrapped in a release build.
    #[test]
    fn a_subkey_listing_stops_on_an_error_that_repeats() {
        for code in [ERROR_KEY_DELETED, 5 /* access denied */, 1 /* incorrect function */] {
            assert_eq!(
                after_enumeration(code),
                EnumerationStep::Stop,
                "(RegEnumKeyExW status {code}): expected Stop | received: a step that goes on"
            );
        }
    }

    #[test]
    fn text_is_read_up_to_its_terminator() {
        for expected in ["", "S", "S-1-5-18", "pt-BR \u{e9}\u{1f600}"] {
            let mut units: Vec<u16> = expected.encode_utf16().collect();
            // What follows the terminator is not part of the text.
            units.extend([0, u16::from(b'x'), 0]);
            // SAFETY: `units` is NUL-terminated and alive for the call.
            let received = unsafe { text_at(units.as_ptr()) };
            assert_eq!(received, expected, "(string at a pointer): expected {expected:?}");
        }
    }

    #[test]
    fn the_installed_display_languages_are_named_tags() {
        let tags = ui_languages();
        assert!(
            !tags.is_empty() && tags.iter().all(|tag| !tag.is_empty() && !tag.contains('\0')),
            "(display languages): expected one or more non-empty tags | received: {tags:?}"
        );
    }

    #[test]
    fn the_time_zones_are_listed_once_each_with_the_ones_every_windows_has() {
        let ids: Vec<String> =
            time_zones().iter().map(|zone| from_wide(&zone.TimeZoneKeyName)).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            ids.len(),
            "(time zones): expected each ID once | received: {ids:?}"
        );
        for expected in ["UTC", "Tokyo Standard Time", "Hawaiian Standard Time"] {
            assert!(
                ids.iter().any(|id| id == expected),
                "(time zones): expected {expected} listed | received {} zones",
                ids.len()
            );
        }
    }

    #[test]
    fn an_enumeration_callback_adds_the_name_it_is_given_to_the_list() {
        let mut names: Vec<String> = Vec::new();
        for text in ["en-US", "pt-BR", "", "日本語"] {
            let name = wide(text);
            // SAFETY: `name` is NUL-terminated and `names` is a live
            // `Vec<String>` that nothing else uses during the call.
            let kept = unsafe { collect_name(name.as_ptr(), ptr::from_mut(&mut names) as isize) };
            assert_eq!(kept, 1, "(callback for {text:?}): expected to ask for the next name");
        }
        assert_eq!(names, ["en-US", "pt-BR", "", "日本語"], "(collected names): expected each");
    }
}
