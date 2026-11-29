//! Power plans and their settings through `powrprof`, hibernation through
//! `CallNtPowerInformation`, and fast startup in the registry.

use std::ptr;

use syspilot_proto::action::parse_guid;
use syspilot_proto::power::PowerHardware;
use syspilot_proto::win::{OwnedHandle, wide};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_NOT_ALL_ASSIGNED,
    GetLastError, LUID, LocalFree,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_CREATE_PAGEFILE_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};
use windows_sys::Win32::System::Power::{
    ACCESS_SCHEME, CallNtPowerInformation, GetPwrCapabilities, GetSystemPowerStatus,
    PowerDeleteScheme, PowerDuplicateScheme, PowerEnumerate, PowerGetActiveScheme,
    PowerReadACValueIndex, PowerReadDCValueIndex, PowerReadFriendlyName, PowerSetActiveScheme,
    PowerWriteACValueIndex, PowerWriteDCValueIndex, PowerWriteFriendlyName,
    SYSTEM_POWER_CAPABILITIES, SYSTEM_POWER_STATUS, SystemReserveHiberFile,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::core::GUID;

use super::{WinRegistry, last_error, os_error};
use crate::os::{
    FAST_STARTUP_KEY, FAST_STARTUP_VALUE, Hive, OsError, OsErrorKind, Power, PowerOptions,
    PowerPlan, PowerValues, RegValue, Registry, reg_type,
};

/// The active Windows power scheme.
pub struct WinPower;

fn guid(text: &str, what: &str) -> Result<GUID, OsError> {
    parse_guid(text)
        .map(|(data1, data2, data3, data4)| GUID { data1, data2, data3, data4 })
        .ok_or_else(|| {
            OsError::new(
                OsErrorKind::Other,
                format!("(power {what}): expected a GUID | received: {text:?}"),
                0,
            )
        })
}

fn active_scheme() -> Result<GUID, OsError> {
    let mut scheme: *mut GUID = ptr::null_mut();
    // SAFETY: a null root key selects the current user's power policy;
    // `scheme` is a valid out-pointer.
    let status = unsafe { PowerGetActiveScheme(ptr::null_mut(), &mut scheme) };
    if status != 0 || scheme.is_null() {
        return Err(os_error("read the active power scheme", status));
    }
    // SAFETY: on success `scheme` points to a GUID allocated by the system.
    let copy = unsafe { *scheme };
    // SAFETY: the system allocated `scheme` with `LocalAlloc`; it is freed
    // exactly once and not used afterwards.
    unsafe { LocalFree(scheme.cast()) };
    Ok(copy)
}

impl Power for WinPower {
    fn read(&self, subgroup: &str, setting: &str) -> Result<Option<PowerValues>, OsError> {
        // The GUIDs are checked before the system is asked anything.
        let (_, _) = (guid(subgroup, "subgroup")?, guid(setting, "setting")?);
        read_values(&active_scheme()?, subgroup, setting)
    }

    fn write(
        &self,
        subgroup: &str,
        setting: &str,
        ac: Option<u32>,
        dc: Option<u32>,
    ) -> Result<(), OsError> {
        let (_, _) = (guid(subgroup, "subgroup")?, guid(setting, "setting")?);
        write_values(&active_scheme()?, subgroup, setting, ac, dc, true)
    }
}

/// Reads a setting's values in `scheme`; `Ok(None)` when it has no such
/// setting.
fn read_values(
    scheme: &GUID,
    subgroup: &str,
    setting: &str,
) -> Result<Option<PowerValues>, OsError> {
    let context = || format!("read power setting {subgroup}/{setting}");
    let (subgroup_guid, setting_guid) = (guid(subgroup, "subgroup")?, guid(setting, "setting")?);
    let (mut ac, mut dc) = (0u32, 0u32);
    // SAFETY: all GUID pointers refer to values that outlive the call; `ac`
    // is a valid out-pointer.
    let status = unsafe {
        PowerReadACValueIndex(ptr::null_mut(), scheme, &subgroup_guid, &setting_guid, &mut ac)
    };
    match status {
        0 => {}
        ERROR_FILE_NOT_FOUND => return Ok(None),
        code => return Err(os_error(context(), code)),
    }
    // SAFETY: as above, with `dc` as the out-pointer.
    let status = unsafe {
        PowerReadDCValueIndex(ptr::null_mut(), scheme, &subgroup_guid, &setting_guid, &mut dc)
    };
    match status {
        0 => Ok(Some(PowerValues { ac, dc })),
        ERROR_FILE_NOT_FOUND => Ok(None),
        code => Err(os_error(context(), code)),
    }
}

/// Writes a setting's values in `scheme`; `None` leaves that power source
/// alone. `activate` makes them take effect, which the active scheme needs.
fn write_values(
    scheme: &GUID,
    subgroup: &str,
    setting: &str,
    ac: Option<u32>,
    dc: Option<u32>,
    activate: bool,
) -> Result<(), OsError> {
    let context = || format!("write power setting {subgroup}/{setting}");
    let (subgroup_guid, setting_guid) = (guid(subgroup, "subgroup")?, guid(setting, "setting")?);
    if let Some(ac) = ac {
        // SAFETY: all GUID pointers refer to values that outlive the call.
        let status = unsafe {
            PowerWriteACValueIndex(ptr::null_mut(), scheme, &subgroup_guid, &setting_guid, ac)
        };
        if status != 0 {
            return Err(os_error(context(), status));
        }
    }
    if let Some(dc) = dc {
        // SAFETY: as above.
        let status = unsafe {
            PowerWriteDCValueIndex(ptr::null_mut(), scheme, &subgroup_guid, &setting_guid, dc)
        };
        if status != 0 {
            return Err(os_error(context(), status));
        }
    }
    if !activate {
        return Ok(());
    }
    // Written indexes take effect only when the scheme is activated again,
    // even if it is already the active one.
    // SAFETY: `scheme` refers to a value that outlives the call.
    let status = unsafe { PowerSetActiveScheme(ptr::null_mut(), scheme) };
    if status == 0 { Ok(()) } else { Err(os_error(context(), status)) }
}

/// A GUID in the lower-case form Windows prints and the profile stores.
fn guid_text(guid: &GUID) -> String {
    let [a, b, c, d, e, f, g, h] = guid.data4;
    format!(
        "{:08x}-{:04x}-{:04x}-{a:02x}{b:02x}-{c:02x}{d:02x}{e:02x}{f:02x}{g:02x}{h:02x}",
        guid.data1, guid.data2, guid.data3
    )
}

/// A name as `PowerWriteFriendlyName` takes it: UTF-16 bytes with the NUL.
fn name_bytes(name: &str) -> Vec<u8> {
    wide(name).into_iter().flat_map(u16::to_le_bytes).collect()
}

/// The name Windows shows for a plan.
fn plan_name(scheme: &GUID) -> Result<String, OsError> {
    let context = || format!("read the name of power plan {}", guid_text(scheme));
    let mut size = 0u32;
    // SAFETY: a null buffer asks for the size, written to `size`; the GUID
    // refers to a local that outlives the call.
    let status = unsafe {
        PowerReadFriendlyName(
            ptr::null_mut(),
            scheme,
            ptr::null(),
            ptr::null(),
            ptr::null_mut(),
            &mut size,
        )
    };
    if status != 0 {
        return Err(os_error(context(), status));
    }
    // `u16` elements keep the buffer aligned for the UTF-16 text.
    let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: `buffer` is writable for `size` bytes, as `size` says.
    let status = unsafe {
        PowerReadFriendlyName(
            ptr::null_mut(),
            scheme,
            ptr::null(),
            ptr::null(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != 0 {
        return Err(os_error(context(), status));
    }
    let end = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    Ok(String::from_utf16_lossy(&buffer[..end]))
}

fn write_plan_name(scheme: &GUID, name: &str) -> Result<(), OsError> {
    let bytes = name_bytes(name);
    // SAFETY: `bytes` holds the NUL-terminated name and its length is
    // passed; the GUID refers to a local that outlives the call.
    let status = unsafe {
        PowerWriteFriendlyName(
            ptr::null_mut(),
            scheme,
            ptr::null(),
            ptr::null(),
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(os_error(format!("name power plan {}", guid_text(scheme)), status))
    }
}

fn capabilities() -> Option<SYSTEM_POWER_CAPABILITIES> {
    // SAFETY: all-zero bytes are a valid value of this plain C structure.
    let mut capabilities: SYSTEM_POWER_CAPABILITIES = unsafe { std::mem::zeroed() };
    // SAFETY: `capabilities` is a valid out-pointer.
    unsafe { GetPwrCapabilities(&mut capabilities) }.then_some(capabilities)
}

/// Enables a privilege the process's token holds but has disabled, as
/// LocalSystem's token does with most of its privileges.
fn enable_privilege(name: windows_sys::core::PCWSTR, what: &str) -> Result<(), OsError> {
    let context = || format!("enable the privilege to {what}");
    let mut token = ptr::null_mut();
    // SAFETY: trivially safe; returns a pseudo handle that needs no closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `process` is the current process; `token` is a valid
    // out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_ADJUST_PRIVILEGES, &mut token) } == 0 {
        return Err(last_error(context()));
    }
    let token = OwnedHandle::new(token).map_err(|_| last_error(context()))?;
    let mut luid = LUID { LowPart: 0, HighPart: 0 };
    // SAFETY: `name` is a NUL-terminated constant; a null system name means
    // the local machine; `luid` is a valid out-pointer.
    if unsafe { LookupPrivilegeValueW(ptr::null(), name, &mut luid) } == 0 {
        return Err(last_error(context()));
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
    };
    // SAFETY: the token was opened with TOKEN_ADJUST_PRIVILEGES; the new
    // state is a valid structure; the previous state is not asked for.
    let adjusted = unsafe {
        AdjustTokenPrivileges(token.raw(), 0, &privileges, 0, ptr::null_mut(), ptr::null_mut())
    };
    // It succeeds without enabling a privilege the token does not hold,
    // and says so only through the last error.
    // SAFETY: trivially safe; reads thread-local state.
    let code = unsafe { GetLastError() };
    if adjusted == 0 || code == ERROR_NOT_ALL_ASSIGNED {
        // A privilege the token lacks is a refusal like any other.
        let code = if adjusted == 0 { code } else { ERROR_ACCESS_DENIED };
        return Err(os_error(context(), code));
    }
    Ok(())
}

/// The machine's power options.
pub struct WinPowerOptions;

impl PowerOptions for WinPowerOptions {
    fn plans(&self) -> Result<Vec<PowerPlan>, OsError> {
        let mut plans = Vec::new();
        for index in 0.. {
            let mut scheme = GUID { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
            let mut size = size_of::<GUID>() as u32;
            // SAFETY: with ACCESS_SCHEME and no scheme or subgroup the call
            // writes one scheme GUID to `scheme`, which has `size` bytes.
            let status = unsafe {
                PowerEnumerate(
                    ptr::null_mut(),
                    ptr::null(),
                    ptr::null(),
                    ACCESS_SCHEME,
                    index,
                    (&raw mut scheme).cast(),
                    &mut size,
                )
            };
            match status {
                0 => {}
                ERROR_NO_MORE_ITEMS => break,
                code => return Err(os_error("list the power plans", code)),
            }
            plans.push(PowerPlan { guid: guid_text(&scheme), name: plan_name(&scheme)? });
        }
        Ok(plans)
    }

    fn active_plan(&self) -> Result<String, OsError> {
        active_scheme().map(|scheme| guid_text(&scheme))
    }

    fn set_active_plan(&self, plan: &str) -> Result<(), OsError> {
        let scheme = guid(plan, "plan")?;
        // SAFETY: `scheme` refers to a local that outlives the call.
        let status = unsafe { PowerSetActiveScheme(ptr::null_mut(), &scheme) };
        if status == 0 {
            Ok(())
        } else {
            Err(os_error(format!("activate power plan {plan}"), status))
        }
    }

    fn read_value(
        &self,
        plan: &str,
        subgroup: &str,
        setting: &str,
    ) -> Result<Option<PowerValues>, OsError> {
        let scheme = guid(plan, "plan")?;
        read_values(&scheme, subgroup, setting)
    }

    fn write_value(
        &self,
        plan: &str,
        subgroup: &str,
        setting: &str,
        ac: Option<u32>,
        dc: Option<u32>,
    ) -> Result<(), OsError> {
        let scheme = guid(plan, "plan")?;
        // `GUID` has no `PartialEq`; the printed forms compare the same.
        let active = guid_text(&active_scheme()?) == guid_text(&scheme);
        write_values(&scheme, subgroup, setting, ac, dc, active)
    }

    fn create_plan(&self, from: &str, name: &str) -> Result<String, OsError> {
        let source = guid(from, "plan")?;
        let mut created: *mut GUID = ptr::null_mut();
        // SAFETY: `source` refers to a local; a null destination pointer has
        // the system allocate the new GUID and store its address.
        let status = unsafe { PowerDuplicateScheme(ptr::null_mut(), &source, &mut created) };
        if status != 0 || created.is_null() {
            return Err(os_error(format!("copy power plan {from}"), status));
        }
        // SAFETY: on success `created` points to a GUID the system allocated.
        let scheme = unsafe { *created };
        // SAFETY: the system allocated `created` with `LocalAlloc`; it is
        // freed exactly once and not used afterwards.
        unsafe { LocalFree(created.cast()) };
        if let Err(error) = write_plan_name(&scheme, name) {
            // A copy named like its original would only confuse; it goes.
            // SAFETY: `scheme` refers to a local that outlives the call.
            unsafe { PowerDeleteScheme(ptr::null_mut(), &scheme) };
            return Err(error);
        }
        Ok(guid_text(&scheme))
    }

    fn rename_plan(&self, plan: &str, name: &str) -> Result<(), OsError> {
        write_plan_name(&guid(plan, "plan")?, name)
    }

    fn delete_plan(&self, plan: &str) -> Result<(), OsError> {
        let scheme = guid(plan, "plan")?;
        // SAFETY: `scheme` refers to a local that outlives the call.
        let status = unsafe { PowerDeleteScheme(ptr::null_mut(), &scheme) };
        if status == 0 {
            Ok(())
        } else {
            Err(os_error(format!("delete power plan {plan}"), status))
        }
    }

    fn on_battery(&self) -> bool {
        // SAFETY: all-zero bytes are a valid value of this plain C structure.
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: `status` is a valid out-pointer.
        let read = unsafe { GetSystemPowerStatus(&mut status) } != 0;
        // 0 is offline; 1 online and 255 unknown, which reads as plugged in.
        read && status.ACLineStatus == 0
    }

    fn hardware(&self) -> PowerHardware {
        capabilities().map_or_else(PowerHardware::default, |capabilities| PowerHardware {
            battery: capabilities.SystemBatteriesPresent,
            lid: capabilities.LidPresent,
            power_button: capabilities.PowerButtonPresent,
            sleep_button: capabilities.SleepButtonPresent,
        })
    }

    fn hibernation(&self) -> Result<bool, OsError> {
        capabilities()
            .map(|capabilities| capabilities.HiberFilePresent)
            .ok_or_else(|| last_error("read the power capabilities"))
    }

    fn set_hibernation(&self, on: bool) -> Result<(), OsError> {
        let what = if on { "turn hibernation on" } else { "turn hibernation off" };
        enable_privilege(SE_CREATE_PAGEFILE_NAME, what)?;
        // A BOOLEAN: one byte, 1 to reserve the hibernation file, 0 to
        // remove it.
        let reserve = u8::from(on);
        // SAFETY: the input is one byte that outlives the call, as its
        // length says; this level returns no output.
        let status = unsafe {
            CallNtPowerInformation(
                SystemReserveHiberFile,
                (&raw const reserve).cast(),
                1,
                ptr::null_mut(),
                0,
            )
        };
        if status == 0 {
            return Ok(());
        }
        // An NTSTATUS, not a Win32 error: STATUS_PRIVILEGE_NOT_HELD and
        // STATUS_ACCESS_DENIED are refusals, anything else a failure.
        let code = status as u32;
        let kind = match code {
            0xC000_0061 | 0xC000_0022 => OsErrorKind::AccessDenied,
            _ => OsErrorKind::Other,
        };
        Err(OsError::new(kind, what, code))
    }

    fn fast_startup(&self) -> Result<bool, OsError> {
        let value = WinRegistry.read(&Hive::Machine, FAST_STARTUP_KEY, FAST_STARTUP_VALUE)?;
        // Windows sets the value up as 1; a missing or other value reads as
        // off, as the control panel shows it.
        let on = RegValue { kind: reg_type::DWORD, data: 1u32.to_le_bytes().to_vec() };
        Ok(value == Some(on))
    }

    fn set_fast_startup(&self, on: bool) -> Result<(), OsError> {
        let value = RegValue { kind: reg_type::DWORD, data: u32::from(on).to_le_bytes().to_vec() };
        WinRegistry.write(&Hive::Machine, FAST_STARTUP_KEY, FAST_STARTUP_VALUE, &value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_guid_is_rejected_before_any_call() {
        let error = WinPower.read("not-a-guid", "also-not").unwrap_err();
        assert_eq!(error.context, "(power subgroup): expected a GUID | received: \"not-a-guid\"");
        let error = WinPowerOptions.delete_plan("not-a-guid").unwrap_err();
        assert_eq!(error.context, "(power plan): expected a GUID | received: \"not-a-guid\"");
    }

    #[test]
    fn a_guid_prints_in_the_form_it_was_parsed_from() {
        let text = "381b4222-f694-41f0-9685-ff5bb260df2e";
        let parsed = guid(text, "plan").unwrap();
        assert_eq!(guid_text(&parsed), text);
    }

    #[test]
    fn a_plan_name_is_written_as_utf16_with_its_terminator() {
        assert_eq!(name_bytes("Aé"), [0x41, 0, 0xe9, 0, 0, 0]);
    }

    /// Reads only: lists the plans of this machine and the active one.
    #[test]
    fn the_active_plan_is_one_of_the_listed_plans() {
        let plans = WinPowerOptions.plans().unwrap();
        let active = WinPowerOptions.active_plan().unwrap();
        assert!(
            plans.iter().any(|plan| plan.guid == active && !plan.name.is_empty()),
            "(power plans): expected the active plan {active} among {plans:?}"
        );
        let video = "7516b95f-f776-4464-8c53-06167f40cc99";
        let display_off = "3c0bc021-c8a8-4e07-a973-6b14cbcb2b7e";
        let read = WinPowerOptions.read_value(&active, video, display_off).unwrap();
        assert!(read.is_some(), "(active plan): expected a screen timeout | received: none");
    }
}
