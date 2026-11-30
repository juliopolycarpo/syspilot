//! Power plans and their settings through `powrprof`, hibernation through
//! `CallNtPowerInformation`, and fast startup in the registry.

use std::ptr;

use syspilot_proto::action::parse_guid;
use syspilot_proto::power::PowerHardware;
use syspilot_proto::win::wide;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, LocalFree};
use windows_sys::Win32::Security::SE_CREATE_PAGEFILE_NAME;
use windows_sys::Win32::System::Power::{
    ACCESS_SCHEME, CallNtPowerInformation, GetPwrCapabilities, GetSystemPowerStatus,
    PowerDeleteScheme, PowerDuplicateScheme, PowerEnumerate, PowerGetActiveScheme,
    PowerReadACValueIndex, PowerReadDCValueIndex, PowerReadFriendlyName, PowerSetActiveScheme,
    PowerWriteACValueIndex, PowerWriteDCValueIndex, PowerWriteFriendlyName,
    SYSTEM_POWER_CAPABILITIES, SYSTEM_POWER_STATUS, SystemReserveHiberFile,
};
use windows_sys::core::GUID;

use super::{WinRegistry, last_error, os_error, with_privilege};
use crate::os::{
    FAST_STARTUP_KEY, FAST_STARTUP_VALUE, Hive, OsError, OsErrorKind, PowerOptions, PowerPlan,
    PowerValues, RegValue, Registry, reg_type,
};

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

/// What `PowerReadACValueIndex` and `PowerReadDCValueIndex` made of a
/// missing setting: the same code as for a plan that doesn't exist, so the
/// plan has to be looked at to tell them apart.
fn read_missing(
    scheme: &GUID,
    context: impl FnOnce() -> String,
) -> Result<Option<PowerValues>, OsError> {
    if plan_exists(scheme) { Ok(None) } else { Err(os_error(context(), ERROR_FILE_NOT_FOUND)) }
}

/// Reads a setting's values in `scheme`; `Ok(None)` when it has no such
/// setting, and a not-found error when the plan itself is gone. The GUIDs
/// are checked before the system is asked anything.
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
        ERROR_FILE_NOT_FOUND => return read_missing(scheme, context),
        code => return Err(os_error(context(), code)),
    }
    // SAFETY: as above, with `dc` as the out-pointer.
    let status = unsafe {
        PowerReadDCValueIndex(ptr::null_mut(), scheme, &subgroup_guid, &setting_guid, &mut dc)
    };
    match status {
        0 => Ok(Some(PowerValues { ac, dc })),
        ERROR_FILE_NOT_FOUND => read_missing(scheme, context),
        code => Err(os_error(context(), code)),
    }
}

/// Whether Windows has a plan `scheme`. Asks for the size of its name and
/// nothing more: "file not found" says the plan is gone. Any other answer
/// (a vendor plan's name can be unreadable) leaves it as existing, so a
/// plan is never taken for deleted on a guess.
fn plan_exists(scheme: &GUID) -> bool {
    let mut size = 0u32;
    // SAFETY: a null buffer asks for the size, written to `size`; the GUID
    // refers to a value that outlives the call.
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
    status != ERROR_FILE_NOT_FOUND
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

/// The machine's power options.
pub struct WinPowerOptions;

/// How many walks of the plans [`stable_listing`] takes before it gives up.
const LISTING_WALKS: usize = 5;

/// What `walk` lists once two walks in a row list the same: the plan GUIDs
/// in their order. A walk goes by index, so a plan deleted during one
/// shifts the others and one that still exists can be missed (#139); a
/// walk that missed one holds the deleted plan's GUID, which no later walk
/// does, so two walks that agree missed nothing. A walk that fails, as one
/// can when its plan is deleted under it, counts as one that disagrees.
/// Fails when no two walks in a row agree over [`LISTING_WALKS`] walks,
/// which callers already take as "the plans are unknown", not "a plan is
/// gone" (decision 27).
fn stable_listing<T: PartialEq>(
    mut walk: impl FnMut() -> Result<Vec<T>, OsError>,
) -> Result<Vec<T>, OsError> {
    let mut previous: Option<Vec<T>> = None;
    let mut last_error = None;
    for _ in 0..LISTING_WALKS {
        match walk() {
            Ok(next) if previous.as_ref() == Some(&next) => return Ok(next),
            Ok(next) => previous = Some(next),
            Err(error) => {
                previous = None;
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        OsError::new(
            OsErrorKind::Other,
            format!(
                "(power plans): expected two walks in a row to list the same plans | received: no two alike in {LISTING_WALKS} walks"
            ),
            0,
        )
    }))
}

/// One walk of the plans by index: their GUIDs, in order.
fn walk_plans() -> Result<Vec<GUID>, OsError> {
    let mut schemes = Vec::new();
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
            0 => schemes.push(scheme),
            ERROR_NO_MORE_ITEMS => break,
            code => return Err(os_error("list the power plans", code)),
        }
    }
    Ok(schemes)
}

impl PowerOptions for WinPowerOptions {
    fn plans(&self) -> Result<Vec<PowerPlan>, OsError> {
        // Names are read once, for the plans the walks agree on.
        Ok(self
            .plan_guids()?
            .into_iter()
            .map(|text| {
                // A name Windows won't give (a vendor plan's, say) must not
                // cost every plan: the plan is listed by its GUID, which
                // still says which plan it is, and the power tweaks still
                // reach it.
                let name = guid(&text, "plan")
                    .ok()
                    .and_then(|scheme| plan_name(&scheme).ok())
                    .unwrap_or_else(|| text.clone());
                PowerPlan { guid: text, name }
            })
            .collect())
    }

    fn plan_guids(&self) -> Result<Vec<String>, OsError> {
        // The stable listing only: no name is read, so no allocation per plan.
        stable_listing(|| {
            walk_plans().map(|schemes| schemes.iter().map(guid_text).collect::<Vec<_>>())
        })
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
        // A BOOLEAN: one byte, 1 to reserve the hibernation file, 0 to
        // remove it.
        let reserve = u8::from(on);
        let context = format!("enable the privilege to {what}");
        let status = with_privilege(SE_CREATE_PAGEFILE_NAME, &context, || {
            // SAFETY: the input is one byte that outlives the call, as its
            // length says; this level returns no output.
            Ok(unsafe {
                CallNtPowerInformation(
                    SystemReserveHiberFile,
                    (&raw const reserve).cast(),
                    1,
                    ptr::null_mut(),
                    0,
                )
            })
        })?;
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

    /// The Balanced plan, the same on every PC.
    const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";

    fn ok_walk(guids: &[&str]) -> Result<Vec<String>, OsError> {
        Ok(guids.iter().map(|guid| (*guid).to_owned()).collect())
    }

    /// Hands out `walks` in turn and counts them.
    fn scripted(
        walks: Vec<Result<Vec<String>, OsError>>,
    ) -> (impl FnMut() -> Result<Vec<String>, OsError>, std::rc::Rc<std::cell::Cell<usize>>) {
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = count.clone();
        let mut walks = walks.into_iter();
        let walk = move || {
            seen.set(seen.get() + 1);
            walks.next().unwrap_or_else(|| ok_walk(&[]))
        };
        (walk, count)
    }

    #[test]
    fn a_plan_missed_while_another_is_deleted_is_listed_once_the_walks_agree() {
        // A deleted during the first walk after it was read: C shifted onto
        // A's index and was missed. The next two walks agree on B and C.
        let (walk, count) =
            scripted(vec![ok_walk(&["a", "b"]), ok_walk(&["b", "c"]), ok_walk(&["b", "c"])]);
        let plans = stable_listing(walk);
        assert_eq!(
            plans.as_deref().ok(),
            Some(&["b".to_owned(), "c".to_owned()][..]),
            "(plan missed by one walk): expected the plans two walks agree on | received: {plans:?}"
        );
        assert_eq!(count.get(), 3, "(walks): expected three | received: {}", count.get());
    }

    #[test]
    fn a_walk_that_fails_is_tried_again() {
        let failed = || Err(OsError::new(OsErrorKind::Other, "list the power plans", 2));
        let (walk, count) =
            scripted(vec![ok_walk(&["a"]), failed(), ok_walk(&["a"]), ok_walk(&["a"])]);
        let plans = stable_listing(walk);
        assert_eq!(
            plans.as_deref().ok(),
            Some(&["a".to_owned()][..]),
            "(one failed walk): expected the listing of the walks after it | received: {plans:?}"
        );
        assert_eq!(
            count.get(),
            4,
            "(walks): expected two to agree after the failed one | received: {}",
            count.get()
        );
    }

    #[test]
    fn plans_that_keep_changing_are_not_taken_for_a_listing() {
        let walks = (0..LISTING_WALKS).map(|n| ok_walk(&[["a", "b"][n % 2]])).collect();
        let (walk, count) = scripted(walks);
        let plans = stable_listing(walk);
        let message = plans.as_ref().err().map(|error| error.context.clone()).unwrap_or_default();
        assert!(
            message.starts_with("(power plans): expected two walks in a row"),
            "(plans changing each walk): expected a failure saying so | received: {plans:?}"
        );
        assert_eq!(
            count.get(),
            LISTING_WALKS,
            "(walks): expected the limit | received: {}",
            count.get()
        );
    }

    #[test]
    fn malformed_guid_is_rejected_before_any_call() {
        let error = WinPowerOptions.read_value(BALANCED, "not-a-guid", "also-not").unwrap_err();
        assert_eq!(error.context, "(power subgroup): expected a GUID | received: \"not-a-guid\"");
        let error = WinPowerOptions.delete_plan("not-a-guid").unwrap_err();
        assert_eq!(error.context, "(power plan): expected a GUID | received: \"not-a-guid\"");
    }

    #[test]
    fn a_guid_prints_in_the_form_it_was_parsed_from() {
        let parsed = guid(BALANCED, "plan").unwrap();
        assert_eq!(guid_text(&parsed), BALANCED);
    }

    #[test]
    fn a_plan_name_is_written_as_utf16_with_its_terminator() {
        assert_eq!(name_bytes("Aé"), [0x41, 0, 0xe9, 0, 0, 0]);
    }

    /// Reads only: the size of a plan's name says whether the plan exists.
    #[test]
    fn a_plan_exists_when_windows_has_it_and_not_when_it_does_not() {
        let active = guid(&WinPowerOptions.active_plan().unwrap(), "plan").unwrap();
        assert!(plan_exists(&active), "(active plan): expected it to exist");
        // Version-4 GUID no plan has.
        let missing = guid("00000000-0000-4000-8000-5359534e4f50", "plan").unwrap();
        assert!(!plan_exists(&missing), "(plan 5359534e4f50): expected it not to exist");
    }

    /// Reads only: the GUID listing is the listing of `plans`, without names.
    #[test]
    fn the_plan_guids_are_those_of_the_listed_plans_in_order() {
        let guids = WinPowerOptions.plan_guids().unwrap();
        let listed: Vec<String> =
            WinPowerOptions.plans().unwrap().into_iter().map(|plan| plan.guid).collect();
        assert_eq!(guids, listed, "(plan GUIDs): expected the GUIDs `plans` lists, in order");
        let active = WinPowerOptions.active_plan().unwrap();
        assert!(guids.contains(&active), "(plan GUIDs): expected {active} among {guids:?}");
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
