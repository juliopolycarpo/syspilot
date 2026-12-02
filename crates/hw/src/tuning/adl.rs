//! The AMD driver's library, `atiadlxx.dll` (AMD Display Library, ADL).
//!
//! The library ships with the Radeon driver in the system directory. It is
//! loaded from there by name and from nowhere else, so nothing a user can
//! write is ever loaded in its place. A machine without the driver has no
//! such file, which is the normal case and not an error to show. A file that
//! is there and fails to load is one ([`AdlError::Load`]).
//!
//! Only the handful of Overdrive N functions [`AdlApi`] names are bound.
//! Their signatures and structures are from AMD's public ADL SDK
//! (`adl_sdk.h`, `adl_structures.h`, and the `OverdriveN` sample).

use std::ffi::{CStr, c_char, c_void};
use std::ptr;

use syspilot_proto::win::{last_error_code, wide};

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MOD_NOT_FOUND, FreeLibrary, HMODULE,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapAlloc};

use super::radeon::{
    AdlAdapter, AdlApi, AdlError, MAX_LEVELS, OdnCapabilities, OdnFan, OdnLevel, OdnLevels,
    OdnPower,
};
use crate::os::text::clean_text;

/// The library's file name. No path: the loader is told to look in the
/// system directory only.
const LIBRARY: &str = "atiadlxx.dll";
/// `ADL_OK`.
const ADL_OK: i32 = 0;
/// `ADL_MAX_PATH`.
const ADL_MAX_PATH: usize = 256;
/// Most outputs the library is believed about. A machine has a few per card.
const MAX_ADAPTERS: usize = 256;

/// `AdapterInfo` as the library fills it on Windows.
#[repr(C)]
#[derive(Clone, Copy)]
struct AdapterInfo {
    size: i32,
    adapter_index: i32,
    udid: [c_char; ADL_MAX_PATH],
    bus_number: i32,
    device_number: i32,
    function_number: i32,
    vendor_id: i32,
    adapter_name: [c_char; ADL_MAX_PATH],
    display_name: [c_char; ADL_MAX_PATH],
    present: i32,
    exist: i32,
    driver_path: [c_char; ADL_MAX_PATH],
    driver_path_ext: [c_char; ADL_MAX_PATH],
    pnp_string: [c_char; ADL_MAX_PATH],
    os_display_index: i32,
}

impl AdapterInfo {
    /// A record of zeroes, which is what the SDK's sample clears its buffer to
    /// before the library fills it.
    const BLANK: Self = Self {
        size: 0,
        adapter_index: 0,
        udid: [0; ADL_MAX_PATH],
        bus_number: 0,
        device_number: 0,
        function_number: 0,
        vendor_id: 0,
        adapter_name: [0; ADL_MAX_PATH],
        display_name: [0; ADL_MAX_PATH],
        present: 0,
        exist: 0,
        driver_path: [0; ADL_MAX_PATH],
        driver_path_ext: [0; ADL_MAX_PATH],
        pnp_string: [0; ADL_MAX_PATH],
        os_display_index: 0,
    };
}

/// The fixed part of `ADLODNPerformanceLevelsX2`; the levels follow it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LevelsHeader {
    size: i32,
    mode: i32,
    count: i32,
}

/// The library's context handle.
type Context = *mut c_void;
/// `ADL_MAIN_MALLOC_CALLBACK`.
type Malloc = unsafe extern "system" fn(i32) -> *mut c_void;

type MainCreate = unsafe extern "C" fn(Malloc, i32, *mut Context) -> i32;
type MainDestroy = unsafe extern "C" fn(Context) -> i32;
type AdapterCount = unsafe extern "C" fn(Context, *mut i32) -> i32;
type AdapterInfoGet = unsafe extern "C" fn(Context, *mut AdapterInfo, i32) -> i32;
type OverdriveCaps = unsafe extern "C" fn(Context, i32, *mut i32, *mut i32, *mut i32) -> i32;
type CapabilitiesGet = unsafe extern "C" fn(Context, i32, *mut OdnCapabilities) -> i32;
type LevelsCall = unsafe extern "C" fn(Context, i32, *mut LevelsHeader) -> i32;
type FanCall = unsafe extern "C" fn(Context, i32, *mut OdnFan) -> i32;
type PowerCall = unsafe extern "C" fn(Context, i32, *mut OdnPower) -> i32;

/// Memory for the library's own allocations. None of the functions bound
/// here allocates through it; it exists because creating a context requires
/// one.
///
/// Safe to call with any size, so it is a safe function: it still coerces to
/// the unsafe function pointer type of [`Malloc`].
extern "system" fn allocate(size: i32) -> *mut c_void {
    let Ok(size) = usize::try_from(size) else { return ptr::null_mut() };
    // SAFETY: `GetProcessHeap` has no preconditions.
    let heap = unsafe { GetProcessHeap() };
    // SAFETY: the process heap is valid for the life of the process, and
    // `HeapAlloc` returns null when it cannot give `size` bytes.
    unsafe { HeapAlloc(heap, 0, size) }
}

/// The text of a fixed-size C string field, cleaned like every other device
/// string (see [`clean_text`], which also drops what follows the NUL).
fn text(field: &[c_char]) -> String {
    let bytes: Vec<u8> = field.iter().map(|&byte| byte as u8).collect();
    clean_text(&String::from_utf8_lossy(&bytes))
}

/// A levels structure as the library takes it: the header, then `count`
/// states, in one buffer of 32-bit integers (every field is one).
fn levels_buffer(mode: i32, levels: &[OdnLevel]) -> Vec<i32> {
    let header = size_of::<LevelsHeader>() / size_of::<i32>();
    let per_level = size_of::<OdnLevel>() / size_of::<i32>();
    let mut buffer = vec![0i32; header + per_level * levels.len()];
    buffer[0] = i32::try_from(buffer.len() * size_of::<i32>()).unwrap_or(0);
    buffer[1] = mode;
    buffer[2] = i32::try_from(levels.len()).unwrap_or(0);
    for (index, level) in levels.iter().enumerate() {
        let at = header + per_level * index;
        buffer[at..at + per_level].copy_from_slice(&[
            level.clock,
            level.vddc,
            level.enabled,
            level.control,
        ]);
    }
    buffer
}

/// The states in a buffer [`levels_buffer`] made and the library filled: as
/// many as the count the library left in the header, and no more than the
/// buffer holds. A library that reports fewer states than were asked for
/// leaves the rest of the buffer as it was (zeroes), which are not states.
fn levels_from(buffer: &[i32], mode: i32) -> OdnLevels {
    let header = size_of::<LevelsHeader>() / size_of::<i32>();
    // The count is the third integer of the header (see `levels_buffer`); a
    // negative or missing one is none.
    let reported = buffer.get(2).map_or(0, |&count| usize::try_from(count).unwrap_or(0));
    // A level is four integers, as `OdnLevel` lays them out.
    let levels = buffer
        .get(header..)
        .unwrap_or_default()
        .as_chunks::<4>()
        .0
        .iter()
        .take(reported)
        .map(|&[clock, vddc, enabled, control]| OdnLevel { clock, vddc, enabled, control })
        .collect();
    // The mode asked for, whatever the library left in the field: a write of
    // what was read in default mode is how the defaults are put back.
    OdnLevels { mode, levels }
}

/// How many outputs to read the records of, for a library that counts
/// `reported`. A negative count is none. More than [`MAX_ADAPTERS`] is
/// refused: a list cut short would hide the cards after the cut.
fn adapter_count(reported: i32) -> Result<usize, AdlError> {
    let count = usize::try_from(reported).unwrap_or(0);
    if count > MAX_ADAPTERS {
        return Err(AdlError::TooMany {
            function: "ADL2_Adapter_NumberOfAdapters_Get",
            what: "outputs",
            count,
            limit: MAX_ADAPTERS,
        });
    }
    Ok(count)
}

/// The functions bound from the library.
#[derive(Clone, Copy)]
struct Functions {
    destroy: MainDestroy,
    adapter_count: AdapterCount,
    adapter_info: AdapterInfoGet,
    overdrive_caps: OverdriveCaps,
    capabilities: CapabilitiesGet,
    system_clocks_get: LevelsCall,
    system_clocks_set: LevelsCall,
    memory_clocks_get: LevelsCall,
    memory_clocks_set: LevelsCall,
    fan_get: FanCall,
    fan_set: FanCall,
    power_get: PowerCall,
    power_set: PowerCall,
}

/// The loaded library with an open context.
pub struct AdlLibrary {
    /// Unloads the library after [`Drop`] has destroyed the context: a
    /// struct's fields drop once its own `drop` has run.
    _module: ModuleGuard,
    context: Context,
    functions: Functions,
}

/// Unloads the library when dropped: when binding it fails half way, and once
/// an [`AdlLibrary`] owns it, after the context is destroyed.
struct ModuleGuard(HMODULE);

impl Drop for ModuleGuard {
    fn drop(&mut self) {
        // SAFETY: the handle came from `LoadLibraryExW` and is freed once.
        unsafe { FreeLibrary(self.0) };
    }
}

/// The address of `name` in `module` as a function pointer of type `F`.
///
/// # Safety
///
/// `module` must be the loaded ADL library and `F` the `extern "C"` function
/// pointer type the SDK declares for `name`.
unsafe fn export<F: Copy>(module: HMODULE, name: &'static CStr) -> Result<F, AdlError> {
    // SAFETY: `module` is a loaded module and `name` is NUL-terminated.
    let address = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    let Some(address) = address else {
        return Err(AdlError::MissingExport(name.to_str().unwrap_or("?")));
    };
    assert_eq!(size_of::<F>(), size_of_val(&address), "F is a function pointer type");
    // SAFETY: both are function pointers of the same size; the caller
    // guarantees `F` is the function's real signature.
    Ok(unsafe { std::mem::transmute_copy(&address) })
}

fn checked(function: &'static str, code: i32) -> Result<(), AdlError> {
    if code == ADL_OK { Ok(()) } else { Err(AdlError::Call { function, code }) }
}

/// What a failed `LoadLibraryExW` means for the library, from the Win32 error
/// it set.
///
/// Only a library the loader can't find is not installed. Any other error
/// comes from a library that was found and could not be loaded (a file that
/// is not a program, an initialisation that failed, access denied), which is
/// not the same as having no driver. A library whose own dependency is
/// missing fails with `ERROR_MOD_NOT_FOUND` as well and so is taken for an
/// absent one: the code doesn't tell them apart.
fn load_error(code: u32) -> AdlError {
    match code {
        ERROR_MOD_NOT_FOUND | ERROR_FILE_NOT_FOUND => AdlError::NotInstalled,
        code => AdlError::Load { code },
    }
}

/// Loads `file`, searching the system directory only.
fn load_module(file: &str) -> Result<ModuleGuard, AdlError> {
    let name = wide(file);
    // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the
    // call; the flag restricts the search to the system directory.
    let module =
        unsafe { LoadLibraryExW(name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        // Read before anything else runs: `name` is freed only when this
        // function returns, and no other Win32 call comes between.
        return Err(load_error(last_error_code()));
    }
    Ok(ModuleGuard(module))
}

impl AdlLibrary {
    /// Loads the driver's library from the system directory and opens a
    /// context for the cards that are present.
    pub fn load() -> Result<Self, AdlError> {
        // Owns the module until the library value takes it over below, so
        // that a binding that fails on the way unloads it.
        let guard = load_module(LIBRARY)?;
        let module = guard.0;
        // In each binding below the annotated type is the function pointer
        // type `adl_sdk.h` or the Overdrive N sample declares for that export.
        // SAFETY: `module` is the ADL library, loaded above, and `MainCreate`
        // is the signature of `ADL2_Main_Control_Create`.
        let create: MainCreate = unsafe { export(module, c"ADL2_Main_Control_Create") }?;
        // SAFETY: `module` is still that library; `MainDestroy` is the
        // signature of `ADL2_Main_Control_Destroy`.
        let destroy: MainDestroy = unsafe { export(module, c"ADL2_Main_Control_Destroy") }?;
        // SAFETY: `AdapterCount` is the signature of
        // `ADL2_Adapter_NumberOfAdapters_Get`.
        let adapter_count: AdapterCount =
            unsafe { export(module, c"ADL2_Adapter_NumberOfAdapters_Get") }?;
        // SAFETY: `AdapterInfoGet` is the signature of
        // `ADL2_Adapter_AdapterInfo_Get`.
        let adapter_info: AdapterInfoGet =
            unsafe { export(module, c"ADL2_Adapter_AdapterInfo_Get") }?;
        // SAFETY: `OverdriveCaps` is the signature of `ADL2_Overdrive_Caps`.
        let overdrive_caps: OverdriveCaps = unsafe { export(module, c"ADL2_Overdrive_Caps") }?;
        // SAFETY: `CapabilitiesGet` is the signature of
        // `ADL2_OverdriveN_CapabilitiesX2_Get`.
        let capabilities: CapabilitiesGet =
            unsafe { export(module, c"ADL2_OverdriveN_CapabilitiesX2_Get") }?;
        // SAFETY: `LevelsCall` is the signature of
        // `ADL2_OverdriveN_SystemClocksX2_Get`.
        let system_clocks_get: LevelsCall =
            unsafe { export(module, c"ADL2_OverdriveN_SystemClocksX2_Get") }?;
        // SAFETY: `LevelsCall` is also the signature of
        // `ADL2_OverdriveN_SystemClocksX2_Set`.
        let system_clocks_set: LevelsCall =
            unsafe { export(module, c"ADL2_OverdriveN_SystemClocksX2_Set") }?;
        // SAFETY: `LevelsCall` is the signature of
        // `ADL2_OverdriveN_MemoryClocksX2_Get`.
        let memory_clocks_get: LevelsCall =
            unsafe { export(module, c"ADL2_OverdriveN_MemoryClocksX2_Get") }?;
        // SAFETY: `LevelsCall` is also the signature of
        // `ADL2_OverdriveN_MemoryClocksX2_Set`.
        let memory_clocks_set: LevelsCall =
            unsafe { export(module, c"ADL2_OverdriveN_MemoryClocksX2_Set") }?;
        // SAFETY: `FanCall` is the signature of `ADL2_OverdriveN_FanControl_Get`.
        let fan_get: FanCall = unsafe { export(module, c"ADL2_OverdriveN_FanControl_Get") }?;
        // SAFETY: `FanCall` is also the signature of
        // `ADL2_OverdriveN_FanControl_Set`.
        let fan_set: FanCall = unsafe { export(module, c"ADL2_OverdriveN_FanControl_Set") }?;
        // SAFETY: `PowerCall` is the signature of
        // `ADL2_OverdriveN_PowerLimit_Get`.
        let power_get: PowerCall = unsafe { export(module, c"ADL2_OverdriveN_PowerLimit_Get") }?;
        // SAFETY: `PowerCall` is also the signature of
        // `ADL2_OverdriveN_PowerLimit_Set`.
        let power_set: PowerCall = unsafe { export(module, c"ADL2_OverdriveN_PowerLimit_Set") }?;
        let functions = Functions {
            destroy,
            adapter_count,
            adapter_info,
            overdrive_caps,
            capabilities,
            system_clocks_get,
            system_clocks_set,
            memory_clocks_get,
            memory_clocks_set,
            fan_get,
            fan_set,
            power_get,
            power_set,
        };
        let mut context: Context = ptr::null_mut();
        // SAFETY: `allocate` matches the callback type, 1 asks for present
        // adapters only, and `context` is valid for the write.
        let code = unsafe { create(allocate, 1, &mut context) };
        checked("ADL2_Main_Control_Create", code)?;
        // The library value owns the module from here and frees it on drop.
        Ok(Self { _module: guard, context, functions })
    }
}

/// The number of states a levels call may be given, which must be one to
/// [`MAX_LEVELS`].
///
/// `ADLODNPerformanceLevelsX2` declares `aLevels[1]`, so the library reads and
/// writes at least one state whatever the size field says: a buffer for none
/// is 16 bytes short of what it touches. More than the maximum is refused
/// because a read cut short would be written back as if it were the whole card.
fn checked_level_count(count: usize) -> Result<usize, AdlError> {
    match count {
        0 => Err(AdlError::NoLevels { count: 0 }),
        1..=MAX_LEVELS => Ok(count),
        _ => Err(AdlError::too_many_levels(count)),
    }
}

/// Reads `count` states with `call`, a `System` or `Memory` clocks getter.
fn read_levels(
    context: Context,
    call: LevelsCall,
    function: &'static str,
    adapter: i32,
    mode: i32,
    count: usize,
) -> Result<OdnLevels, AdlError> {
    let count = checked_level_count(count)?;
    let blank = vec![OdnLevel::default(); count];
    let mut buffer = levels_buffer(mode, &blank);
    // SAFETY: the buffer is the header plus `count` states, and `count` is at
    // least one, so it holds the one state the library fills at minimum. The
    // size field counts the whole buffer, which is what the library is told it
    // may fill.
    let code = unsafe { call(context, adapter, buffer.as_mut_ptr().cast()) };
    checked(function, code)?;
    Ok(levels_from(&buffer, mode))
}

/// Writes `levels` with `call`, a `System` or `Memory` clocks setter.
fn write_levels(
    context: Context,
    call: LevelsCall,
    function: &'static str,
    adapter: i32,
    levels: &OdnLevels,
) -> Result<(), AdlError> {
    checked_level_count(levels.levels.len())?;
    let mut buffer = levels_buffer(levels.mode, &levels.levels);
    // SAFETY: the buffer is the header plus at least one state, as in
    // `read_levels`, and the library reads no more than the size field counts.
    let code = unsafe { call(context, adapter, buffer.as_mut_ptr().cast()) };
    checked(function, code)
}

impl Drop for AdlLibrary {
    fn drop(&mut self) {
        // SAFETY: the context was created by this library and is destroyed
        // once. The module is still loaded: `_module` is dropped, and so
        // unloads it, only after this body.
        unsafe { (self.functions.destroy)(self.context) };
    }
}

impl AdlApi for AdlLibrary {
    fn adapters(&mut self) -> Result<Vec<AdlAdapter>, AdlError> {
        let mut count = 0i32;
        // SAFETY: `count` is valid for the write.
        let code = unsafe { (self.functions.adapter_count)(self.context, &mut count) };
        checked("ADL2_Adapter_NumberOfAdapters_Get", code)?;
        let count = adapter_count(count)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut records = vec![AdapterInfo::BLANK; count];
        let bytes = i32::try_from(size_of_val(records.as_slice())).unwrap_or(0);
        // SAFETY: `records` holds `count` records and `bytes` is their size.
        let code =
            unsafe { (self.functions.adapter_info)(self.context, records.as_mut_ptr(), bytes) };
        checked("ADL2_Adapter_AdapterInfo_Get", code)?;
        Ok(records
            .iter()
            .map(|record| AdlAdapter {
                index: record.adapter_index,
                bus: record.bus_number,
                device: record.device_number,
                function: record.function_number,
                name: text(&record.adapter_name),
                pnp: text(&record.pnp_string),
            })
            .collect())
    }

    fn overdrive_version(&mut self, adapter: i32) -> Option<i32> {
        let (mut supported, mut enabled, mut version) = (0i32, 0i32, 0i32);
        // SAFETY: the three integers are valid for the writes.
        let code = unsafe {
            (self.functions.overdrive_caps)(
                self.context,
                adapter,
                &mut supported,
                &mut enabled,
                &mut version,
            )
        };
        (code == ADL_OK && supported != 0 && enabled != 0).then_some(version)
    }

    fn capabilities(&mut self, adapter: i32) -> Result<OdnCapabilities, AdlError> {
        let mut capabilities = OdnCapabilities::default();
        // SAFETY: `OdnCapabilities` has the layout of `ADLODNCapabilitiesX2`
        // and is valid for the write.
        let code =
            unsafe { (self.functions.capabilities)(self.context, adapter, &mut capabilities) };
        checked("ADL2_OverdriveN_CapabilitiesX2_Get", code)?;
        Ok(capabilities)
    }

    fn system_clocks(
        &mut self,
        adapter: i32,
        mode: i32,
        count: usize,
    ) -> Result<OdnLevels, AdlError> {
        let call = self.functions.system_clocks_get;
        read_levels(self.context, call, "ADL2_OverdriveN_SystemClocksX2_Get", adapter, mode, count)
    }

    fn set_system_clocks(&mut self, adapter: i32, levels: &OdnLevels) -> Result<(), AdlError> {
        let call = self.functions.system_clocks_set;
        write_levels(self.context, call, "ADL2_OverdriveN_SystemClocksX2_Set", adapter, levels)
    }

    fn memory_clocks(
        &mut self,
        adapter: i32,
        mode: i32,
        count: usize,
    ) -> Result<OdnLevels, AdlError> {
        let call = self.functions.memory_clocks_get;
        read_levels(self.context, call, "ADL2_OverdriveN_MemoryClocksX2_Get", adapter, mode, count)
    }

    fn set_memory_clocks(&mut self, adapter: i32, levels: &OdnLevels) -> Result<(), AdlError> {
        let call = self.functions.memory_clocks_set;
        write_levels(self.context, call, "ADL2_OverdriveN_MemoryClocksX2_Set", adapter, levels)
    }

    fn fan(&mut self, adapter: i32) -> Result<OdnFan, AdlError> {
        let mut fan = OdnFan::default();
        // SAFETY: `OdnFan` has the layout of `ADLODNFanControl`.
        let code = unsafe { (self.functions.fan_get)(self.context, adapter, &mut fan) };
        checked("ADL2_OverdriveN_FanControl_Get", code)?;
        Ok(fan)
    }

    fn set_fan(&mut self, adapter: i32, fan: &OdnFan) -> Result<(), AdlError> {
        let mut fan = *fan;
        // SAFETY: as in `fan`; the library reads the structure.
        let code = unsafe { (self.functions.fan_set)(self.context, adapter, &mut fan) };
        checked("ADL2_OverdriveN_FanControl_Set", code)
    }

    fn power(&mut self, adapter: i32) -> Result<OdnPower, AdlError> {
        let mut power = OdnPower::default();
        // SAFETY: `OdnPower` has the layout of `ADLODNPowerLimitSetting`.
        let code = unsafe { (self.functions.power_get)(self.context, adapter, &mut power) };
        checked("ADL2_OverdriveN_PowerLimit_Get", code)?;
        Ok(power)
    }

    fn set_power(&mut self, adapter: i32, power: &OdnPower) -> Result<(), AdlError> {
        let mut power = *power;
        // SAFETY: as in `power`; the library reads the structure.
        let code = unsafe { (self.functions.power_set)(self.context, adapter, &mut power) };
        checked("ADL2_OverdriveN_PowerLimit_Set", code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuning::radeon::{OdnRange, mode};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_BAD_EXE_FORMAT, ERROR_DLL_INIT_FAILED,
    };

    #[test]
    fn the_structures_have_the_sizes_the_sdk_declares() {
        // adl_structures.h: every field is an `int` or a 256-byte string.
        assert_eq!(size_of::<AdapterInfo>(), 4 * 9 + ADL_MAX_PATH * 6);
        assert_eq!(size_of::<OdnRange>(), 4 * 5);
        assert_eq!(size_of::<OdnCapabilities>(), 4 * 2 + size_of::<OdnRange>() * 10);
        assert_eq!(size_of::<OdnLevel>(), 4 * 4);
        assert_eq!(size_of::<OdnFan>(), 4 * 8);
        assert_eq!(size_of::<OdnPower>(), 4 * 3);
        assert_eq!(size_of::<LevelsHeader>(), 4 * 3);
    }

    #[test]
    fn a_blank_adapter_record_is_zero_in_every_field_the_library_reads() {
        let blank = AdapterInfo::BLANK;
        let strings = [
            blank.udid,
            blank.adapter_name,
            blank.display_name,
            blank.driver_path,
            blank.driver_path_ext,
            blank.pnp_string,
        ];
        assert!(strings.iter().all(|field| field.iter().all(|&byte| byte == 0)), "(strings)");
        let numbers = [
            blank.size,
            blank.adapter_index,
            blank.bus_number,
            blank.device_number,
            blank.function_number,
            blank.vendor_id,
            blank.present,
            blank.exist,
            blank.os_display_index,
        ];
        assert_eq!(numbers, [0; 9], "(integers): expected zeroes");
    }

    #[test]
    fn a_levels_buffer_carries_its_size_mode_and_states_and_reads_back() {
        let levels = [
            OdnLevel { clock: 21_400, vddc: 700, enabled: 1, control: 4 },
            OdnLevel { clock: 118_300, vddc: 1050, enabled: 1, control: 7 },
        ];
        let buffer = levels_buffer(mode::MANUAL, &levels);
        // sizeof(ADLODNPerformanceLevelsX2) + one more level, as the sample
        // computes it: 28 + 16 bytes.
        assert_eq!(buffer[..3], [44, mode::MANUAL, 2]);
        assert_eq!(buffer[3..], [21_400, 700, 1, 4, 118_300, 1050, 1, 7]);
        assert_eq!(
            levels_from(&buffer, mode::DEFAULT),
            OdnLevels { mode: mode::DEFAULT, levels: levels.to_vec() }
        );
        assert_eq!(levels_from(&[], mode::CURRENT).levels, Vec::new());
        assert_eq!(levels_buffer(mode::CURRENT, &[]), [12, 0, 0]);
    }

    /// Regression test: the levels read back used to be every state in the
    /// buffer, so a library that reported 2 of the 4 states asked for
    /// returned two zeroed states as if they were on the card.
    #[test]
    fn only_the_levels_the_library_counted_are_read_back() {
        let levels = [
            OdnLevel { clock: 21_400, vddc: 700, enabled: 1, control: 4 },
            OdnLevel { clock: 118_300, vddc: 1050, enabled: 1, control: 7 },
            OdnLevel::default(),
            OdnLevel::default(),
        ];
        let mut buffer = levels_buffer(mode::CURRENT, &levels);
        assert_eq!(buffer[2], 4, "(count asked for): expected the buffer made for 4 states");
        // The library fills two states and says so.
        buffer[2] = 2;
        assert_eq!(
            levels_from(&buffer, mode::CURRENT).levels,
            levels[..2].to_vec(),
            "(states read with a count of 2 in a buffer of 4): expected the first two"
        );
        // A count above the buffer is cut to what the buffer holds, and a
        // negative or zero count is none.
        buffer[2] = 9;
        assert_eq!(
            levels_from(&buffer, mode::CURRENT).levels,
            levels.to_vec(),
            "(count of 9 in a buffer of 4): expected the 4 the buffer holds"
        );
        for count in [0, -1] {
            buffer[2] = count;
            assert_eq!(
                levels_from(&buffer, mode::CURRENT).levels,
                Vec::new(),
                "(count of {count}): expected no states"
            );
        }
    }

    /// What [`reaching_levels_call`] returns, so that a test can tell a call
    /// that reached the library from one refused before it.
    const REACHED: i32 = -77;

    /// A levels function that only reports it was called. It reads nothing
    /// from the buffer, so the null context is never used.
    extern "C" fn reaching_levels_call(_: Context, _: i32, _: *mut LevelsHeader) -> i32 {
        REACHED
    }

    fn reached(function: &'static str) -> Result<OdnLevels, AdlError> {
        Err(AdlError::Call { function, code: REACHED })
    }

    #[test]
    fn a_levels_count_is_one_to_the_limit() {
        for (count, expected) in [
            (0, Err(AdlError::NoLevels { count: 0 })),
            (1, Ok(1)),
            (MAX_LEVELS, Ok(MAX_LEVELS)),
            (MAX_LEVELS + 1, Err(AdlError::too_many_levels(MAX_LEVELS + 1))),
        ] {
            assert_eq!(checked_level_count(count), expected, "(levels count {count})");
        }
    }

    #[test]
    fn a_read_of_no_states_or_too_many_is_refused_before_the_library_is_called() {
        let read = |count| {
            read_levels(
                ptr::null_mut(),
                reaching_levels_call,
                "ADL2_OverdriveN_SystemClocksX2_Get",
                0,
                mode::CURRENT,
                count,
            )
        };
        assert_eq!(read(0), Err(AdlError::NoLevels { count: 0 }), "(read of 0 states)");
        assert_eq!(
            read(MAX_LEVELS + 1),
            Err(AdlError::too_many_levels(MAX_LEVELS + 1)),
            "(read of {} states)",
            MAX_LEVELS + 1
        );
        // The fake is reachable: the bounds are the only thing that stopped the
        // two reads above.
        for count in [1, MAX_LEVELS] {
            assert_eq!(
                read(count),
                reached("ADL2_OverdriveN_SystemClocksX2_Get"),
                "(read of {count} states): expected the call to be made"
            );
        }
    }

    #[test]
    fn a_write_of_no_states_or_too_many_is_refused_before_the_library_is_called() {
        let write = |count| {
            let levels = OdnLevels { mode: mode::MANUAL, levels: vec![OdnLevel::default(); count] };
            write_levels(
                ptr::null_mut(),
                reaching_levels_call,
                "ADL2_OverdriveN_SystemClocksX2_Set",
                0,
                &levels,
            )
        };
        assert_eq!(write(0), Err(AdlError::NoLevels { count: 0 }), "(write of 0 states)");
        assert_eq!(
            write(MAX_LEVELS + 1),
            Err(AdlError::too_many_levels(MAX_LEVELS + 1)),
            "(write of {} states)",
            MAX_LEVELS + 1
        );
        assert_eq!(
            write(1),
            Err(AdlError::Call { function: "ADL2_OverdriveN_SystemClocksX2_Set", code: REACHED }),
            "(write of 1 state): expected the call to be made"
        );
    }

    #[test]
    fn a_string_field_ends_at_its_terminator() {
        let mut field: [c_char; 16] = [0; 16];
        for (slot, byte) in field.iter_mut().zip(b" RX 550 \0junk") {
            *slot = *byte as c_char;
        }
        assert_eq!(text(&field), "RX 550");
        assert_eq!(text(&[0; 4]), "");
        let mut padded: [c_char; 16] = [0; 16];
        for (slot, byte) in padded.iter_mut().zip(b"Radeon  RX\t550") {
            *slot = *byte as c_char;
        }
        assert_eq!(text(&padded), "Radeon RX 550", "runs of whitespace collapse");
    }

    #[test]
    fn the_output_count_is_read_whole_or_refused() {
        assert_eq!(adapter_count(-1), Ok(0), "(negative count)");
        assert_eq!(adapter_count(0), Ok(0), "(no outputs)");
        assert_eq!(adapter_count(6), Ok(6), "(six outputs)");
        assert_eq!(adapter_count(256), Ok(256), "(the most there is room for)");
        assert_eq!(
            adapter_count(257).map_err(|error| error.to_string()),
            Err("(ADL2_Adapter_NumberOfAdapters_Get): expected at most 256 outputs | \
                 received: 257"
                .to_owned()),
            "(one more than there is room for)"
        );
    }

    #[test]
    fn a_failed_call_names_its_function() {
        assert_eq!(checked("ADL2_Main_Control_Create", ADL_OK), Ok(()));
        assert_eq!(
            checked("ADL2_Main_Control_Create", -1),
            Err(AdlError::Call { function: "ADL2_Main_Control_Create", code: -1 })
        );
    }

    #[test]
    fn the_allocator_gives_memory_and_refuses_a_negative_size() {
        let memory = allocate(16);
        // A negative size is refused before the heap is touched.
        let refused = allocate(-1);
        assert!(!memory.is_null(), "(allocate(16)): expected memory | received: null");
        assert!(refused.is_null(), "(allocate(-1)): expected null | received: {refused:?}");
        // SAFETY: `GetProcessHeap` has no preconditions.
        let heap = unsafe { GetProcessHeap() };
        // SAFETY: `memory` is 16 bytes from the process heap, freed once.
        unsafe { windows_sys::Win32::System::Memory::HeapFree(heap, 0, memory) };
    }

    #[test]
    fn a_loader_error_means_no_library_only_for_a_module_or_file_not_found() {
        for (code, expected) in [
            (ERROR_MOD_NOT_FOUND, AdlError::NotInstalled),
            (ERROR_FILE_NOT_FOUND, AdlError::NotInstalled),
            (ERROR_DLL_INIT_FAILED, AdlError::Load { code: ERROR_DLL_INIT_FAILED }),
            (ERROR_BAD_EXE_FORMAT, AdlError::Load { code: ERROR_BAD_EXE_FORMAT }),
            (ERROR_ACCESS_DENIED, AdlError::Load { code: ERROR_ACCESS_DENIED }),
        ] {
            assert_eq!(load_error(code), expected, "(loader error {code})");
        }
    }

    #[test]
    fn a_library_the_loader_cannot_find_is_not_installed() {
        let absent = load_module("SysPilot-Test-no-such-library.dll").err();
        assert_eq!(
            absent,
            Some(AdlError::NotInstalled),
            "(load of a name no system directory holds): expected no library | received: {absent:?}"
        );
    }

    /// Removes a directory when the test ends, also when it fails.
    struct RemoveOnDrop(std::path::PathBuf);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The error read after a real failed load, not a made-up code: a file the
    /// loader finds and refuses must come out as a load failure, not as no
    /// library.
    #[test]
    fn a_file_the_loader_refuses_is_a_load_failure_with_the_loaders_error() {
        let directory =
            std::env::temp_dir().join(format!("SysPilot-Test-adl-load-{}", std::process::id()));
        let _removed = RemoveOnDrop(directory.clone());
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("not-a-library.dll");
        std::fs::write(&file, b"text, not a portable executable").unwrap();
        let refused = load_module(file.to_str().unwrap()).err();
        assert_eq!(
            refused,
            Some(AdlError::Load { code: ERROR_BAD_EXE_FORMAT }),
            "(load of {file:?}): expected the loader's refusal | received: {refused:?}"
        );
    }

    /// Reads only. On a machine without the AMD driver the library is not
    /// there, which is what `load` must say; with it, every card the driver
    /// lists must be describable. A library that is there and won't load is
    /// neither, so it fails the test.
    #[test]
    fn this_machines_library_loads_and_describes_its_cards_or_is_not_installed() {
        let mut library = match AdlLibrary::load() {
            Ok(library) => library,
            Err(error) => {
                assert_eq!(
                    error,
                    AdlError::NotInstalled,
                    "(load): expected the library to load or to be absent | received: {error}"
                );
                return;
            }
        };
        let adapters = library.adapters().unwrap();
        for adapter in &adapters {
            assert!(!adapter.name.is_empty(), "(adapter {}): expected a name", adapter.index);
            if library.overdrive_version(adapter.index) != Some(crate::tuning::radeon::OVERDRIVE_N)
            {
                continue;
            }
            let capabilities = library.capabilities(adapter.index).unwrap();
            let count = usize::try_from(capabilities.maximum_levels).unwrap();
            assert!(
                (1..=MAX_LEVELS).contains(&count),
                "(maximum levels): expected 1..={MAX_LEVELS} | received: {count}"
            );
            let current = library.system_clocks(adapter.index, mode::CURRENT, count).unwrap();
            let defaults = library.system_clocks(adapter.index, mode::DEFAULT, count).unwrap();
            assert_eq!((current.levels.len(), defaults.levels.len()), (count, count));
            assert!(
                defaults.levels[0].clock > 0,
                "(default state 0): expected a clock | received: {:?}",
                defaults.levels[0]
            );
            library.memory_clocks(adapter.index, mode::CURRENT, count).unwrap();
            library.fan(adapter.index).unwrap();
            library.power(adapter.index).unwrap();
        }
    }
}
