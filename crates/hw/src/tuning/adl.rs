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
/// A function that takes the context, an adapter index and one structure `T`
/// to fill or read, which [`AdlLibrary::adapter_call`] calls.
type AdapterCall<T> = unsafe extern "C" fn(Context, i32, *mut T) -> i32;
type CapabilitiesGet = AdapterCall<OdnCapabilities>;
type LevelsCall = unsafe extern "C" fn(Context, i32, *mut LevelsHeader) -> i32;
type FanCall = AdapterCall<OdnFan>;
type PowerCall = AdapterCall<OdnPower>;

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
    _module: Option<ModuleGuard>,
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
        Self::open(Some(guard), create, functions)
    }

    /// Opens the context with `create` and takes `module` and `functions`
    /// over. `module` is `None` for the functions of a test, which load
    /// nothing.
    ///
    /// A `create` that fails is not followed by a destroy: the SDK says
    /// nothing of a context to free after a failed create, and its sample
    /// never calls destroy then. What the library did allocate lives as long
    /// as the process, which is one tuning job.
    fn open(
        module: Option<ModuleGuard>,
        create: MainCreate,
        functions: Functions,
    ) -> Result<Self, AdlError> {
        let mut context: Context = ptr::null_mut();
        // SAFETY: `create` has the signature of `ADL2_Main_Control_Create`,
        // `allocate` matches the callback type, 1 asks for present adapters
        // only, and `context` is valid for the write.
        let code = unsafe { create(allocate, 1, &mut context) };
        checked("ADL2_Main_Control_Create", code)?;
        // The library value owns the module from here and frees it on drop.
        Ok(Self { _module: module, context, functions })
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

impl AdlLibrary {
    /// Calls `call`, one of the library's per-adapter functions bound as
    /// `AdapterCall<T>`, with the open context, `adapter` and `value`, and
    /// turns its code into a result named after `function`.
    fn adapter_call<T>(
        &self,
        function: &'static str,
        call: AdapterCall<T>,
        adapter: i32,
        value: &mut T,
    ) -> Result<(), AdlError> {
        // SAFETY: `call` was bound by `open` with the signature the SDK
        // declares, and `export`'s contract fixes the structure it takes as
        // `T`, whose layout is that of the SDK's structure. `value` is an
        // exclusive reference, valid for the reads and writes of one `T`, and
        // the context is open until `self` drops.
        let code = unsafe { call(self.context, adapter, value) };
        checked(function, code)
    }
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
        let call = self.functions.capabilities;
        self.adapter_call("ADL2_OverdriveN_CapabilitiesX2_Get", call, adapter, &mut capabilities)?;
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
        let call = self.functions.fan_get;
        self.adapter_call("ADL2_OverdriveN_FanControl_Get", call, adapter, &mut fan)?;
        Ok(fan)
    }

    fn set_fan(&mut self, adapter: i32, fan: &OdnFan) -> Result<(), AdlError> {
        // A copy: the library takes a mutable pointer, though it only reads.
        let mut fan = *fan;
        let call = self.functions.fan_set;
        self.adapter_call("ADL2_OverdriveN_FanControl_Set", call, adapter, &mut fan)
    }

    fn power(&mut self, adapter: i32) -> Result<OdnPower, AdlError> {
        let mut power = OdnPower::default();
        let call = self.functions.power_get;
        self.adapter_call("ADL2_OverdriveN_PowerLimit_Get", call, adapter, &mut power)?;
        Ok(power)
    }

    fn set_power(&mut self, adapter: i32, power: &OdnPower) -> Result<(), AdlError> {
        // A copy, as in `set_fan`.
        let mut power = *power;
        let call = self.functions.power_set;
        self.adapter_call("ADL2_OverdriveN_PowerLimit_Set", call, adapter, &mut power)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuning::radeon::{OdnRange, mode};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_BAD_EXE_FORMAT, ERROR_DLL_INIT_FAILED,
    };
    use windows_sys::Win32::System::Memory::{HeapFree, HeapSize};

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

    #[test]
    fn the_allocation_is_the_size_asked() {
        let memory = allocate(48);
        // SAFETY: `GetProcessHeap` has no preconditions.
        let heap = unsafe { GetProcessHeap() };
        // SAFETY: `memory` is a block of the process heap, still allocated.
        let size = unsafe { HeapSize(heap, 0, memory) };
        // SAFETY: `memory` came from the process heap and is freed once.
        unsafe { HeapFree(heap, 0, memory) };
        assert_eq!(size, 48, "(size of allocate(48)): expected 48 bytes | received: {size}");
    }

    /// The context the fake library hands out: no memory behind it, only an
    /// address to tell from any other.
    const FAKE_CONTEXT_ADDRESS: usize = 0xAD1_C0DE;

    /// Bytes the fake `ADL2_Main_Control_Create` asks the callback for.
    const FAKE_ALLOCATION: i32 = 48;

    /// What the fake functions remember and answer, per thread: a test runs on
    /// one, and [`FakeAdlFunctions::install`] starts it clean.
    #[derive(Default)]
    struct FakeAdlState {
        /// Every function called, in order, with the adapter it was given.
        calls: Vec<(&'static str, Option<i32>)>,
        /// The functions called with a context other than the one `create`
        /// handed out.
        foreign_context: Vec<&'static str>,
        /// Functions that return this code and do nothing else.
        failing: BTreeMap<&'static str, i32>,
        /// What `ADL2_Main_Control_Create` was asked: present adapters only.
        enumerate_connected: Vec<i32>,
        /// The size of the block the callback gave `create`, when it did.
        allocated: Option<usize>,
        /// The outputs the library lists.
        adapters: Vec<AdapterInfo>,
        /// The count `ADL2_Adapter_NumberOfAdapters_Get` reports, when it is
        /// not the number of outputs.
        reported_count: Option<i32>,
        /// The byte counts `ADL2_Adapter_AdapterInfo_Get` was given.
        info_bytes: Vec<i32>,
        /// What `ADL2_Overdrive_Caps` reports: supported, enabled, version.
        overdrive: (i32, i32, i32),
        capabilities: OdnCapabilities,
        fan: OdnFan,
        power: OdnPower,
        /// What the setters were given, oldest first.
        fans_written: Vec<OdnFan>,
        powers_written: Vec<OdnPower>,
        /// The mode and count in the header of each levels call.
        levels_calls: Vec<(&'static str, i32, i32)>,
    }

    thread_local! {
        static FAKE_ADL: RefCell<FakeAdlState> = RefCell::new(FakeAdlState::default());
    }

    /// The ADL functions of a library that exists only in memory: the table
    /// [`AdlLibrary::open`] takes, over the state of [`FakeAdlState`]. They
    /// are `extern "C"` as the real ones are, so the calls cross the same
    /// pointers.
    struct FakeAdlFunctions;

    impl FakeAdlFunctions {
        /// Starts the fake over `state`, replacing what this thread had.
        fn install(state: FakeAdlState) {
            FAKE_ADL.with_borrow_mut(|fake| *fake = state);
        }

        fn with<R>(use_state: impl FnOnce(&mut FakeAdlState) -> R) -> R {
            FAKE_ADL.with_borrow_mut(use_state)
        }

        /// A library opened over the fake, without a module to unload.
        fn library() -> Result<AdlLibrary, AdlError> {
            AdlLibrary::open(None, Self::create, Self::table())
        }

        /// The names of the functions called so far, in order.
        fn called() -> Vec<&'static str> {
            Self::with(|state| state.calls.iter().map(|&(function, _)| function).collect())
        }

        fn table() -> Functions {
            Functions {
                destroy: Self::destroy,
                adapter_count: Self::adapter_count,
                adapter_info: Self::adapter_info,
                overdrive_caps: Self::overdrive_caps,
                capabilities: Self::capabilities,
                system_clocks_get: Self::system_clocks_get,
                system_clocks_set: Self::system_clocks_set,
                memory_clocks_get: Self::memory_clocks_get,
                memory_clocks_set: Self::memory_clocks_set,
                fan_get: Self::fan_get,
                fan_set: Self::fan_set,
                power_get: Self::power_get,
                power_set: Self::power_set,
            }
        }

        /// Records a call and returns the code it answers with. `context` is
        /// checked against the one `create` handed out, except for `create`.
        fn enter(function: &'static str, context: Context, adapter: Option<i32>) -> i32 {
            Self::with(|state| {
                state.calls.push((function, adapter));
                let is_create = function == "ADL2_Main_Control_Create";
                if !is_create && context.addr() != FAKE_CONTEXT_ADDRESS {
                    state.foreign_context.push(function);
                }
                state.failing.get(function).copied().unwrap_or(ADL_OK)
            })
        }

        /// Writes `value` through `out`, a pointer the library was given.
        ///
        /// # Safety
        ///
        /// `out` must be valid for a write of one `T`.
        unsafe fn write_to<T>(out: *mut T, value: T) {
            // SAFETY: the caller promises `out` is valid for the write.
            unsafe { out.write(value) };
        }

        /// Reads the `T` at `from`, a pointer the library was given.
        ///
        /// # Safety
        ///
        /// `from` must be valid for a read of one initialised `T`.
        unsafe fn read_from<T: Copy>(from: *const T) -> T {
            // SAFETY: the caller promises `from` is valid for the read.
            unsafe { *from }
        }

        extern "C" fn create(malloc: Malloc, enumerate: i32, out: *mut Context) -> i32 {
            let code = Self::enter("ADL2_Main_Control_Create", ptr::null_mut(), None);
            Self::with(|state| state.enumerate_connected.push(enumerate));
            // The library allocates through the callback it is given.
            // SAFETY: `malloc` is the callback `open` passes, which is safe
            // to call with any size.
            let block = unsafe { malloc(FAKE_ALLOCATION) };
            // SAFETY: `GetProcessHeap` has no preconditions.
            let heap = unsafe { GetProcessHeap() };
            if !block.is_null() {
                // SAFETY: `block` is a block of the process heap.
                let size = unsafe { HeapSize(heap, 0, block) };
                Self::with(|state| state.allocated = Some(size));
                // SAFETY: `block` came from the process heap and is freed once.
                unsafe { HeapFree(heap, 0, block) };
            }
            if code == ADL_OK {
                // SAFETY: `out` is the `&mut context` that `open` passes.
                unsafe { Self::write_to(out, ptr::without_provenance_mut(FAKE_CONTEXT_ADDRESS)) };
            }
            code
        }

        extern "C" fn destroy(context: Context) -> i32 {
            Self::enter("ADL2_Main_Control_Destroy", context, None)
        }

        extern "C" fn adapter_count(context: Context, count: *mut i32) -> i32 {
            let code = Self::enter("ADL2_Adapter_NumberOfAdapters_Get", context, None);
            if code == ADL_OK {
                let listed =
                    Self::with(|state| state.reported_count.unwrap_or(state.adapters.len() as i32));
                // SAFETY: `count` is the `&mut count` that `adapters` passes.
                unsafe { Self::write_to(count, listed) };
            }
            code
        }

        extern "C" fn adapter_info(context: Context, records: *mut AdapterInfo, bytes: i32) -> i32 {
            let code = Self::enter("ADL2_Adapter_AdapterInfo_Get", context, None);
            let listed = Self::with(|state| {
                state.info_bytes.push(bytes);
                state.adapters.clone()
            });
            if code == ADL_OK {
                // The records the caller's byte count has room for, no more.
                let room = usize::try_from(bytes).unwrap_or(0) / size_of::<AdapterInfo>();
                // SAFETY: the caller allocated `bytes` bytes of records at
                // `records`, which is `room` records.
                let out = unsafe { std::slice::from_raw_parts_mut(records, room) };
                for (slot, record) in out.iter_mut().zip(&listed) {
                    *slot = *record;
                }
            }
            code
        }

        extern "C" fn overdrive_caps(
            context: Context,
            adapter: i32,
            supported: *mut i32,
            enabled: *mut i32,
            version: *mut i32,
        ) -> i32 {
            let code = Self::enter("ADL2_Overdrive_Caps", context, Some(adapter));
            let (is_supported, is_enabled, generation) = Self::with(|state| state.overdrive);
            // SAFETY: the three pointers are the integers that
            // `overdrive_version` passes, each valid for a write.
            unsafe { Self::write_to(supported, is_supported) };
            // SAFETY: as above.
            unsafe { Self::write_to(enabled, is_enabled) };
            // SAFETY: as above.
            unsafe { Self::write_to(version, generation) };
            code
        }

        extern "C" fn capabilities(
            context: Context,
            adapter: i32,
            out: *mut OdnCapabilities,
        ) -> i32 {
            let code = Self::enter("ADL2_OverdriveN_CapabilitiesX2_Get", context, Some(adapter));
            if code == ADL_OK {
                let capabilities = Self::with(|state| state.capabilities);
                // SAFETY: `out` is the `&mut OdnCapabilities` that
                // `adapter_call` passes.
                unsafe { Self::write_to(out, capabilities) };
            }
            code
        }

        /// A levels function: notes the mode and count in the header it was
        /// given and leaves the buffer as it is.
        fn levels(
            function: &'static str,
            context: Context,
            adapter: i32,
            header: *mut LevelsHeader,
        ) -> i32 {
            let code = Self::enter(function, context, Some(adapter));
            // SAFETY: `header` is the start of the buffer `read_levels` or
            // `write_levels` passes, which holds at least a header.
            let LevelsHeader { mode, count, .. } = unsafe { Self::read_from(header) };
            Self::with(|state| state.levels_calls.push((function, mode, count)));
            code
        }

        extern "C" fn system_clocks_get(c: Context, adapter: i32, h: *mut LevelsHeader) -> i32 {
            Self::levels("ADL2_OverdriveN_SystemClocksX2_Get", c, adapter, h)
        }

        extern "C" fn system_clocks_set(c: Context, adapter: i32, h: *mut LevelsHeader) -> i32 {
            Self::levels("ADL2_OverdriveN_SystemClocksX2_Set", c, adapter, h)
        }

        extern "C" fn memory_clocks_get(c: Context, adapter: i32, h: *mut LevelsHeader) -> i32 {
            Self::levels("ADL2_OverdriveN_MemoryClocksX2_Get", c, adapter, h)
        }

        extern "C" fn memory_clocks_set(c: Context, adapter: i32, h: *mut LevelsHeader) -> i32 {
            Self::levels("ADL2_OverdriveN_MemoryClocksX2_Set", c, adapter, h)
        }

        extern "C" fn fan_get(context: Context, adapter: i32, out: *mut OdnFan) -> i32 {
            let code = Self::enter("ADL2_OverdriveN_FanControl_Get", context, Some(adapter));
            if code == ADL_OK {
                let fan = Self::with(|state| state.fan);
                // SAFETY: `out` is the `&mut OdnFan` that `adapter_call` passes.
                unsafe { Self::write_to(out, fan) };
            }
            code
        }

        extern "C" fn fan_set(context: Context, adapter: i32, fan: *mut OdnFan) -> i32 {
            let code = Self::enter("ADL2_OverdriveN_FanControl_Set", context, Some(adapter));
            // SAFETY: `fan` is the `&mut OdnFan` that `adapter_call` passes.
            let written = unsafe { Self::read_from(fan) };
            Self::with(|state| state.fans_written.push(written));
            code
        }

        extern "C" fn power_get(context: Context, adapter: i32, out: *mut OdnPower) -> i32 {
            let code = Self::enter("ADL2_OverdriveN_PowerLimit_Get", context, Some(adapter));
            if code == ADL_OK {
                let power = Self::with(|state| state.power);
                // SAFETY: `out` is the `&mut OdnPower` that `adapter_call` passes.
                unsafe { Self::write_to(out, power) };
            }
            code
        }

        extern "C" fn power_set(context: Context, adapter: i32, power: *mut OdnPower) -> i32 {
            let code = Self::enter("ADL2_OverdriveN_PowerLimit_Set", context, Some(adapter));
            // SAFETY: `power` is the `&mut OdnPower` that `adapter_call` passes.
            let written = unsafe { Self::read_from(power) };
            Self::with(|state| state.powers_written.push(written));
            code
        }
    }

    /// A C string field of `ADL_MAX_PATH` bytes holding `text`.
    fn c_field(text: &str) -> [c_char; ADL_MAX_PATH] {
        let mut field = [0; ADL_MAX_PATH];
        for (slot, byte) in field.iter_mut().zip(text.bytes()) {
            *slot = byte as c_char;
        }
        field
    }

    /// An output as the library lists it.
    fn output(index: i32, bus: i32, name: &str, pnp: &str) -> AdapterInfo {
        AdapterInfo {
            adapter_index: index,
            bus_number: bus,
            device_number: 0,
            function_number: 0,
            adapter_name: c_field(name),
            pnp_string: c_field(pnp),
            ..AdapterInfo::BLANK
        }
    }

    /// The fake over `state`, opened, as a test that needs the context wants
    /// it.
    fn open_fake(state: FakeAdlState) -> AdlLibrary {
        FakeAdlFunctions::install(state);
        match FakeAdlFunctions::library() {
            Ok(library) => library,
            Err(error) => {
                panic!("(open over the fake): expected a library | received: {error}")
            }
        }
    }

    /// The fake with a call that fails with `code`.
    fn failing(function: &'static str, code: i32) -> FakeAdlState {
        FakeAdlState { failing: BTreeMap::from([(function, code)]), ..FakeAdlState::default() }
    }

    #[test]
    fn a_library_opens_a_context_for_present_adapters_with_a_working_allocator() {
        let library = open_fake(FakeAdlState::default());
        assert_eq!(FakeAdlFunctions::called(), ["ADL2_Main_Control_Create"]);
        FakeAdlFunctions::with(|state| {
            assert_eq!(
                state.enumerate_connected,
                [1],
                "(adapters asked for): expected present only"
            );
            assert_eq!(
                state.allocated,
                Some(FAKE_ALLOCATION as usize),
                "(block the callback gave create): expected {FAKE_ALLOCATION} bytes"
            );
        });
        assert_eq!(library.context.addr(), FAKE_CONTEXT_ADDRESS, "(context kept)");
    }

    #[test]
    fn a_create_that_fails_is_an_error_naming_the_call_and_destroys_nothing() {
        FakeAdlFunctions::install(failing("ADL2_Main_Control_Create", -3));
        let error = FakeAdlFunctions::library().err();
        assert_eq!(
            error.map(|error| error.to_string()),
            Some("(ADL2_Main_Control_Create): expected ADL_OK (0) | received: -3".to_owned()),
            "(open with a create that fails)"
        );
        assert_eq!(
            FakeAdlFunctions::called(),
            ["ADL2_Main_Control_Create"],
            "(calls after a failed create): expected no destroy of a context never handed out"
        );
    }

    #[test]
    fn dropping_a_library_destroys_its_context_once() {
        let library = open_fake(FakeAdlState::default());
        assert!(
            !FakeAdlFunctions::called().contains(&"ADL2_Main_Control_Destroy"),
            "(destroy while the library is open): expected none"
        );
        drop(library);
        assert_eq!(
            FakeAdlFunctions::called(),
            ["ADL2_Main_Control_Create", "ADL2_Main_Control_Destroy"],
            "(calls after the drop): expected one destroy"
        );
        let foreign = FakeAdlFunctions::with(|state| state.foreign_context.clone());
        assert_eq!(foreign, Vec::<&str>::new(), "(destroy): expected the created context");
    }

    #[test]
    fn a_destroy_that_fails_on_drop_is_left_alone() {
        let library = open_fake(failing("ADL2_Main_Control_Destroy", -1));
        drop(library);
        assert_eq!(
            FakeAdlFunctions::called().last(),
            Some(&"ADL2_Main_Control_Destroy"),
            "(last call): expected the destroy to be tried"
        );
    }

    #[test]
    fn the_adapters_are_read_with_the_byte_count_allocated_for_their_records() {
        let mut library = open_fake(FakeAdlState {
            adapters: vec![
                output(0, 3, "Radeon RX 550 Series", "PCI\\VEN_1002&DEV_699F&SUBSYS_0"),
                output(1, 7, "Radeon RX 580 Series", "PCI\\VEN_1002&DEV_67DF&SUBSYS_1"),
            ],
            ..FakeAdlState::default()
        });
        let adapters = library.adapters().unwrap();
        let wanted = |index, bus, name: &str, pnp: &str| AdlAdapter {
            index,
            bus,
            device: 0,
            function: 0,
            name: name.to_owned(),
            pnp: pnp.to_owned(),
        };
        assert_eq!(
            adapters,
            [
                wanted(0, 3, "Radeon RX 550 Series", "PCI\\VEN_1002&DEV_699F&SUBSYS_0"),
                wanted(1, 7, "Radeon RX 580 Series", "PCI\\VEN_1002&DEV_67DF&SUBSYS_1"),
            ],
            "(adapters read through the function table)"
        );
        let bytes = FakeAdlFunctions::with(|state| state.info_bytes.clone());
        let expected = i32::try_from(2 * size_of::<AdapterInfo>()).unwrap();
        assert_eq!(bytes, [expected], "(byte count given for 2 records)");
        let foreign = FakeAdlFunctions::with(|state| state.foreign_context.clone());
        assert_eq!(foreign, Vec::<&str>::new(), "(calls): expected the created context");
    }

    #[test]
    fn no_outputs_are_listed_without_asking_for_their_records() {
        for reported in [Some(0), Some(-1), None] {
            let mut library =
                open_fake(FakeAdlState { reported_count: reported, ..FakeAdlState::default() });
            assert_eq!(library.adapters(), Ok(Vec::new()), "(count {reported:?})");
            assert!(
                !FakeAdlFunctions::called().contains(&"ADL2_Adapter_AdapterInfo_Get"),
                "(count {reported:?}): expected no call for records"
            );
        }
    }

    #[test]
    fn more_outputs_than_there_is_room_for_are_an_error_not_a_short_list() {
        let mut library = open_fake(FakeAdlState {
            reported_count: Some(MAX_ADAPTERS as i32 + 1),
            ..FakeAdlState::default()
        });
        assert_eq!(
            library.adapters().map_err(|error| error.to_string()),
            Err("(ADL2_Adapter_NumberOfAdapters_Get): expected at most 256 outputs | \
                 received: 257"
                .to_owned())
        );
        assert!(!FakeAdlFunctions::called().contains(&"ADL2_Adapter_AdapterInfo_Get"));
    }

    #[test]
    fn a_failed_adapter_call_is_an_error_naming_the_call_and_the_code() {
        for (function, code) in
            [("ADL2_Adapter_NumberOfAdapters_Get", -2), ("ADL2_Adapter_AdapterInfo_Get", -9)]
        {
            let mut library = open_fake(FakeAdlState {
                adapters: vec![output(0, 3, "Radeon RX 550 Series", "PCI\\VEN_1002")],
                ..failing(function, code)
            });
            assert_eq!(
                library.adapters().map_err(|error| error.to_string()),
                Err(format!("({function}): expected ADL_OK (0) | received: {code}")),
                "(adapters with {function} failing)"
            );
        }
    }

    #[test]
    fn overdrive_is_reported_only_when_supported_and_enabled() {
        for (overdrive, code, expected) in [
            ((1, 1, 7), ADL_OK, Some(7)),
            ((0, 1, 7), ADL_OK, None),
            ((1, 0, 7), ADL_OK, None),
            ((1, 1, 7), -1, None),
        ] {
            let mut library = open_fake(FakeAdlState { overdrive, ..FakeAdlState::default() });
            FakeAdlFunctions::with(|state| {
                if code != ADL_OK {
                    state.failing.insert("ADL2_Overdrive_Caps", code);
                }
            });
            assert_eq!(
                library.overdrive_version(4),
                expected,
                "(overdrive {overdrive:?}, code {code})"
            );
            let asked = FakeAdlFunctions::with(|state| state.calls.last().copied());
            assert_eq!(asked, Some(("ADL2_Overdrive_Caps", Some(4))), "(adapter asked about)");
        }
    }

    #[test]
    fn capabilities_are_read_for_the_adapter_asked_about() {
        let capabilities = OdnCapabilities { maximum_levels: 8, flags: 3, ..Default::default() };
        let mut library = open_fake(FakeAdlState { capabilities, ..FakeAdlState::default() });
        assert_eq!(library.capabilities(5), Ok(capabilities));
        let asked = FakeAdlFunctions::with(|state| state.calls.last().copied());
        assert_eq!(asked, Some(("ADL2_OverdriveN_CapabilitiesX2_Get", Some(5))));

        FakeAdlFunctions::with(|state| {
            state.failing.insert("ADL2_OverdriveN_CapabilitiesX2_Get", -8);
        });
        assert_eq!(
            library.capabilities(5).map_err(|error| error.to_string()),
            Err("(ADL2_OverdriveN_CapabilitiesX2_Get): expected ADL_OK (0) | received: -8"
                .to_owned())
        );
    }

    #[test]
    fn an_adapter_call_passes_the_context_and_adapter_and_fills_the_structure() {
        let fan = OdnFan { mode: mode::MANUAL, target_fan_speed: 1800, ..OdnFan::default() };
        let library = open_fake(FakeAdlState { fan, ..FakeAdlState::default() });
        let mut received = OdnFan::default();
        let call = library.functions.fan_get;
        let result = library.adapter_call("ADL2_OverdriveN_FanControl_Get", call, 7, &mut received);
        assert_eq!(result, Ok(()), "(adapter call): expected ADL_OK");
        assert_eq!(received, fan, "(structure filled by the call)");
        FakeAdlFunctions::with(|state| {
            assert_eq!(
                state.calls.last().copied(),
                Some(("ADL2_OverdriveN_FanControl_Get", Some(7))),
                "(last call): expected the fan getter for adapter 7"
            );
            assert!(
                state.foreign_context.is_empty(),
                "(context passed): expected the open one | received: {:?}",
                state.foreign_context
            );
        });
    }

    #[test]
    fn the_fan_is_read_and_written_through_its_own_calls() {
        let fan = OdnFan { mode: mode::MANUAL, target_fan_speed: 2400, ..OdnFan::default() };
        let mut library = open_fake(FakeAdlState { fan, ..FakeAdlState::default() });
        assert_eq!(library.fan(2), Ok(fan), "(fan read)");
        let written = OdnFan { target_temperature: 70, ..fan };
        assert_eq!(library.set_fan(2, &written), Ok(()), "(fan written)");
        assert_eq!(FakeAdlFunctions::with(|state| state.fans_written.clone()), [written]);

        FakeAdlFunctions::with(|state| {
            state.failing.insert("ADL2_OverdriveN_FanControl_Get", -1);
            state.failing.insert("ADL2_OverdriveN_FanControl_Set", -2);
        });
        assert_eq!(
            library.fan(2).map_err(|error| error.to_string()),
            Err("(ADL2_OverdriveN_FanControl_Get): expected ADL_OK (0) | received: -1".to_owned())
        );
        assert_eq!(
            library.set_fan(2, &written).map_err(|error| error.to_string()),
            Err("(ADL2_OverdriveN_FanControl_Set): expected ADL_OK (0) | received: -2".to_owned())
        );
    }

    #[test]
    fn the_power_limit_is_read_and_written_through_its_own_calls() {
        let power = OdnPower { mode: mode::MANUAL, tdp_limit: -10, max_operating_temperature: 90 };
        let mut library = open_fake(FakeAdlState { power, ..FakeAdlState::default() });
        assert_eq!(library.power(2), Ok(power), "(power read)");
        assert_eq!(library.set_power(2, &power), Ok(()), "(power written)");
        assert_eq!(FakeAdlFunctions::with(|state| state.powers_written.clone()), [power]);

        FakeAdlFunctions::with(|state| {
            state.failing.insert("ADL2_OverdriveN_PowerLimit_Get", -1);
            state.failing.insert("ADL2_OverdriveN_PowerLimit_Set", -2);
        });
        assert_eq!(
            library.power(2).map_err(|error| error.to_string()),
            Err("(ADL2_OverdriveN_PowerLimit_Get): expected ADL_OK (0) | received: -1".to_owned())
        );
        assert_eq!(
            library.set_power(2, &power).map_err(|error| error.to_string()),
            Err("(ADL2_OverdriveN_PowerLimit_Set): expected ADL_OK (0) | received: -2".to_owned())
        );
    }

    #[test]
    fn the_core_and_memory_states_go_to_their_own_functions() {
        let mut library = open_fake(FakeAdlState::default());
        let levels = OdnLevels { mode: mode::MANUAL, levels: vec![OdnLevel::default(); 2] };
        library.system_clocks(1, mode::CURRENT, 2).unwrap();
        library.set_system_clocks(1, &levels).unwrap();
        library.memory_clocks(1, mode::DEFAULT, 3).unwrap();
        library.set_memory_clocks(1, &levels).unwrap();
        assert_eq!(
            FakeAdlFunctions::with(|state| state.levels_calls.clone()),
            [
                ("ADL2_OverdriveN_SystemClocksX2_Get", mode::CURRENT, 2),
                ("ADL2_OverdriveN_SystemClocksX2_Set", mode::MANUAL, 2),
                ("ADL2_OverdriveN_MemoryClocksX2_Get", mode::DEFAULT, 3),
                ("ADL2_OverdriveN_MemoryClocksX2_Set", mode::MANUAL, 2),
            ],
            "(levels calls, in order, with the mode and count each was given)"
        );
        let foreign = FakeAdlFunctions::with(|state| state.foreign_context.clone());
        assert_eq!(foreign, Vec::<&str>::new(), "(calls): expected the created context");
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
