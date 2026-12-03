//! Physical drive temperature, wear and throughput.
//!
//! Drives are opened as `\\.\PhysicalDriveN` with **zero desired access**,
//! which is enough for every query used here (`IOCTL_STORAGE_QUERY_PROPERTY`,
//! `IOCTL_STORAGE_PREDICT_FAILURE`, `IOCTL_DISK_PERFORMANCE`,
//! `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`) and means a drive is never opened for
//! reading data or writing.
//!
//! Throughput is a pure kernel counter read on every sample. Temperature and
//! wear send commands to the device (a SMART or NVMe log read), which can
//! wake a sleeping disk, so they are read at most every
//! `HEALTH_MIN_INTERVAL` and the last result is repeated in between. The
//! read runs on one thread of the provider for all drives (decision 85), so a
//! drive that takes a few hundred milliseconds to answer delays the health of
//! the drives read after it, and never a sample. A read that is still running
//! after `HEALTH_HUNG_AFTER` blanks every drive's temperature and wear until
//! it returns.
//!
//! A SATA drive's temperature comes from its SMART attribute 194, the one
//! Windows shows (`Get-StorageReliabilityCounter`) and the one SMART tools
//! name "Temperature_Celsius". The ACS-3 Device Statistics "current
//! temperature" is only a fallback: on the reference machine's XrayDisk it
//! reads 5 °C above attribute 194, so the two are different sensors, and a
//! user comparing against Windows or the drive's vendor tool expects 194.

use std::mem::offset_of;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use syspilot_proto::sensor::{DeviceClass, SensorKind};
use syspilot_proto::win::{OwnedHandle, wide};
use windows_sys::Win32::Storage::FileSystem::{
    BusType1394, BusTypeAta, BusTypeAtapi, BusTypeFibre, BusTypeFileBackedVirtual, BusTypeMmc,
    BusTypeNvme, BusTypeSas, BusTypeSata, BusTypeScsi, BusTypeSd, BusTypeSpaces, BusTypeUfs,
    BusTypeUsb, BusTypeVirtual, BusTypeiScsi, CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    AtaDataTypeLogPage, DISK_GEOMETRY_EX, DISK_PERFORMANCE, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    IOCTL_DISK_PERFORMANCE, IOCTL_STORAGE_PREDICT_FAILURE, IOCTL_STORAGE_QUERY_PROPERTY,
    NVMeDataTypeLogPage, PropertyStandardQuery, ProtocolTypeAta, ProtocolTypeNvme,
    STORAGE_DEVICE_DESCRIPTOR, STORAGE_PREDICT_FAILURE, STORAGE_PROPERTY_QUERY,
    STORAGE_PROTOCOL_DATA_DESCRIPTOR, STORAGE_PROTOCOL_SPECIFIC_DATA,
    STORAGE_TEMPERATURE_DATA_DESCRIPTOR, STORAGE_TEMPERATURE_INFO, StorageDeviceProperty,
    StorageDeviceProtocolSpecificProperty, StorageDeviceTemperatureProperty,
};

use super::bytes::{read_u16, read_u32, read_u64};
use super::rate::RateTracker;
use super::text::{clean_text, number_repeated_names};
use crate::hub::{Provider, SensorSpec};

/// Highest `PhysicalDriveN` index probed, exclusive. Drive numbers can have
/// gaps (a removed USB disk keeps its number free), so every index is tried.
const MAX_PHYSICAL_DRIVES: u32 = 32;
/// Shortest time between temperature and wear reads. Slightly under five
/// seconds so that one-second ticks that arrive a little early do not push a
/// read to the following tick.
const HEALTH_MIN_INTERVAL: Duration = Duration::from_millis(4_500);
/// How long a refresh may stay outstanding before the values it would replace
/// are reported as unknown. A read takes up to 0.3 s on a slow drive, so a
/// refresh still running after three intervals (13.5 s) is a drive that
/// doesn't answer, and the last value would otherwise stay on show for good.
const HEALTH_HUNG_AFTER: Duration = Duration::from_millis(3 * 4_500);
/// Stack reserve of the health thread: a few 512-byte replies and the parsers.
const HEALTH_THREAD_STACK_BYTES: usize = 256 * 1024;
/// Desired access for every drive handle: none. Query IOCTLs do not need
/// any, and not asking for read or write access means a drive can be opened
/// even when a file system holds it exclusively.
const DRIVE_DESIRED_ACCESS: u32 = 0;
/// Size of the log pages read: the NVMe health log (`NVME_HEALTH_INFO_LOG`)
/// and an ATA log page are both 512 bytes.
const LOG_PAGE_BYTES: usize = 512;
/// A log-page query's reply: the protocol descriptor, then the page.
const LOG_PAGE_REPLY_BYTES: usize = size_of::<STORAGE_PROTOCOL_DATA_DESCRIPTOR>() + LOG_PAGE_BYTES;
/// `NVME_LOG_PAGE_HEALTH_INFO` (`nvme.h`): the SMART / health log page.
const NVME_LOG_PAGE_HEALTH_INFO: u32 = 2;
/// ATA log address of the ACS-3 Device Statistics log.
const ATA_LOG_DEVICE_STATISTICS: u32 = 0x04;
/// Device Statistics page 5: temperature statistics.
const ATA_STATISTICS_TEMPERATURE_PAGE: u32 = 5;
/// Byte offset of "current temperature" in that page (first statistic after
/// the 8-byte header).
const ATA_CURRENT_TEMPERATURE_OFFSET: usize = 8;
/// Flag bits in the top byte of a statistic: "supported" (bit 7) and "valid"
/// (bit 6). Both must be set for the value to mean anything.
const ATA_STATISTIC_USABLE: u8 = 0xC0;
/// SMART attribute id 194, "Temperature_Celsius".
const SMART_ATTRIBUTE_TEMPERATURE: u8 = 194;
/// Offset of the attribute table in the SMART data: after the two-byte
/// revision number.
const SMART_TABLE_OFFSET: usize = 2;
/// Entries in the table, each [`SMART_ENTRY_BYTES`] long (ATA8-ACS, SMART
/// READ DATA): id, two flag bytes, current, worst, six raw bytes, reserved.
const SMART_ENTRIES: usize = 30;
const SMART_ENTRY_BYTES: usize = 12;
/// Offset of the raw value inside an entry.
const SMART_RAW_OFFSET: usize = 5;
/// Bounds on a believable drive temperature, in degrees Celsius.
const PLAUSIBLE_CELSIUS: std::ops::RangeInclusive<f64> = -20.0..=125.0;

// Offsets used by the byte parsers below, checked against the bindings so a
// layout mistake fails the build instead of misreading a buffer.
const _: () = {
    assert!(offset_of!(STORAGE_DEVICE_DESCRIPTOR, Size) == 4);
    assert!(offset_of!(STORAGE_DEVICE_DESCRIPTOR, VendorIdOffset) == 12);
    assert!(offset_of!(STORAGE_DEVICE_DESCRIPTOR, ProductIdOffset) == 16);
    assert!(offset_of!(STORAGE_DEVICE_DESCRIPTOR, ProductRevisionOffset) == 20);
    assert!(offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType) == 28);
    assert!(offset_of!(STORAGE_TEMPERATURE_DATA_DESCRIPTOR, InfoCount) == 12);
    assert!(offset_of!(STORAGE_TEMPERATURE_DATA_DESCRIPTOR, TemperatureInfo) == 24);
    assert!(size_of::<STORAGE_TEMPERATURE_INFO>() == 16);
    assert!(offset_of!(STORAGE_TEMPERATURE_INFO, Temperature) == 2);
    assert!(offset_of!(STORAGE_PROPERTY_QUERY, AdditionalParameters) == 8);
    assert!(size_of::<STORAGE_PROPERTY_QUERY>() == 12);
    assert!(size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() == 40);
    assert!(size_of::<STORAGE_PROTOCOL_DATA_DESCRIPTOR>() == 48);
    assert!(offset_of!(STORAGE_PROTOCOL_DATA_DESCRIPTOR, ProtocolSpecificData) == 8);
    assert!(offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, ProtocolDataOffset) == 16);
    assert!(offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, ProtocolDataLength) == 20);
    assert!(offset_of!(STORAGE_PREDICT_FAILURE, VendorSpecific) == 4);
    assert!(size_of::<STORAGE_PREDICT_FAILURE>() == 516);
    assert!(offset_of!(DISK_PERFORMANCE, BytesRead) == 0);
    assert!(offset_of!(DISK_PERFORMANCE, BytesWritten) == 8);
    assert!(offset_of!(DISK_GEOMETRY_EX, DiskSize) == 24);
};

/// What a drive reports about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DriveIdentity {
    /// Vendor and product, e.g. `CT500BX500SSD1`.
    pub model: String,
    /// Firmware revision.
    pub firmware: String,
    /// Bus name, e.g. `NVMe` or `SATA`.
    pub bus: &'static str,
    /// Capacity in bytes; zero if unknown.
    pub size_bytes: u64,
}

/// Cumulative bytes moved since the disk was brought online.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IoCounters {
    pub bytes_read: u64,
    pub bytes_written: u64,
}

/// Temperature and wear. A field is `None` when the drive does not report it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Health {
    /// Degrees Celsius.
    pub temperature: Option<f64>,
    /// Percent of rated endurance left (NVMe: 100 minus "percentage used").
    pub life_remaining: Option<f64>,
}

/// The transfer counters of a drive, read on every sample.
pub(crate) trait DriveBackend: Send {
    /// Cumulative transfer counters; `None` if the read failed.
    fn io_counters(&mut self) -> Option<IoCounters>;
}

/// Temperature and wear of a drive. A read can take a few hundred
/// milliseconds, so [`DriveProvider`] runs it on a thread of its own.
pub(crate) trait HealthBackend: Send {
    /// Temperature and wear.
    fn health(&mut self) -> Health;
}

/// What opening a drive gives: the counters and the health read apart, each
/// with its own handle. A handle opened without `FILE_FLAG_OVERLAPPED` runs
/// one request at a time, so a counter read sharing the handle of a slow
/// health read would wait for it. `health` is `None` when the second handle
/// couldn't be opened: the drive then has its counters and no temperature or
/// wear.
pub(crate) struct OpenedDrive {
    pub identity: DriveIdentity,
    pub counters: Box<dyn DriveBackend>,
    pub health: Option<Box<dyn HealthBackend>>,
}

/// Opens drives by number.
pub(crate) trait DriveOpener {
    /// The drive with this `PhysicalDrive` number, or `None` if there is
    /// none (or it cannot be opened).
    fn open(&mut self, index: u32) -> Option<OpenedDrive>;
}

/// An opened physical drive.
pub(crate) struct Drive {
    /// The `PhysicalDriveN` number.
    pub index: u32,
    pub identity: DriveIdentity,
    counters: Box<dyn DriveBackend>,
    health: Option<Box<dyn HealthBackend>>,
}

/// Opens every drive `opener` has, trying all numbers: gaps are normal.
pub(crate) fn enumerate_drives(opener: &mut dyn DriveOpener) -> Vec<Drive> {
    (0..MAX_PHYSICAL_DRIVES)
        .filter_map(|index| {
            let OpenedDrive { identity, counters, health } = opener.open(index)?;
            Some(Drive { index, identity, counters, health })
        })
        .collect()
}

/// Every physical drive of this machine.
pub(crate) fn drives() -> Vec<Drive> {
    enumerate_drives(&mut WindowsDrives)
}

// ---------------------------------------------------------------------
// Parsing of IOCTL buffers (pure)
// ---------------------------------------------------------------------

/// `STORAGE_BUS_TYPE` values and the names shown for them. A table instead
/// of a `match`: the bindings' constants are CamelCase, which Rust rejects as
/// patterns.
const BUS_TYPE_NAMES: [(i32, &str); 16] = [
    (BusTypeScsi, "SCSI"),
    (BusTypeAtapi, "ATAPI"),
    (BusTypeAta, "ATA"),
    (BusType1394, "IEEE 1394"),
    (BusTypeFibre, "Fibre Channel"),
    (BusTypeUsb, "USB"),
    (BusTypeiScsi, "iSCSI"),
    (BusTypeSas, "SAS"),
    (BusTypeSata, "SATA"),
    (BusTypeSd, "SD"),
    (BusTypeMmc, "MMC"),
    (BusTypeVirtual, "Virtual"),
    (BusTypeFileBackedVirtual, "Virtual"),
    (BusTypeSpaces, "Storage Spaces"),
    (BusTypeNvme, "NVMe"),
    (BusTypeUfs, "UFS"),
];

/// Name of a `STORAGE_BUS_TYPE` value.
fn bus_type_name(bus: u32) -> &'static str {
    BUS_TYPE_NAMES
        .iter()
        .find(|(value, _)| u32::try_from(*value) == Ok(bus))
        .map_or("Unknown", |&(_, name)| name)
}

/// The text of the NUL-terminated ASCII string at `offset` in `bytes`.
/// Offset zero means "absent" in `STORAGE_DEVICE_DESCRIPTOR`.
fn descriptor_string(bytes: &[u8], offset: u32) -> Option<String> {
    let start = usize::try_from(offset).ok().filter(|&start| start != 0)?;
    let tail = bytes.get(start..)?;
    let length = tail.iter().position(|&byte| byte == 0).unwrap_or(tail.len());
    Some(clean_text(&String::from_utf8_lossy(&tail[..length])))
}

/// `"vendor product"`, except that the vendor is dropped when it only names
/// the transport: SATA drives behind the SCSI translation layer report
/// `ATA`, and NVMe drives report `NVMe`.
fn drive_model(vendor: &str, product: &str) -> String {
    let transport_vendor = ["", "ATA", "NVMe"].iter().any(|v| v.eq_ignore_ascii_case(vendor));
    if transport_vendor { product.to_owned() } else { clean_text(&format!("{vendor} {product}")) }
}

/// Decodes a `STORAGE_DEVICE_DESCRIPTOR` (`valid` is the number of bytes the
/// IOCTL returned). The serial number is deliberately not read.
fn parse_device_descriptor(bytes: &[u8], valid: usize) -> Option<(String, String, &'static str)> {
    let bytes = bytes.get(..valid.min(bytes.len()))?;
    let declared = read_u32(bytes, offset_of!(STORAGE_DEVICE_DESCRIPTOR, Size))? as usize;
    // Strings are addressed from the start of the descriptor, and must lie
    // inside what the driver says it filled.
    let bytes = bytes.get(..declared.min(bytes.len()))?;
    let field = |offset: usize| descriptor_string(bytes, read_u32(bytes, offset)?);
    let vendor = field(offset_of!(STORAGE_DEVICE_DESCRIPTOR, VendorIdOffset)).unwrap_or_default();
    let product = field(offset_of!(STORAGE_DEVICE_DESCRIPTOR, ProductIdOffset)).unwrap_or_default();
    let firmware =
        field(offset_of!(STORAGE_DEVICE_DESCRIPTOR, ProductRevisionOffset)).unwrap_or_default();
    let bus = bus_type_name(read_u32(bytes, offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType))?);
    Some((drive_model(&vendor, &product), firmware, bus))
}

/// A temperature if it is believable for a drive.
fn plausible_celsius(celsius: f64) -> Option<f64> {
    PLAUSIBLE_CELSIUS.contains(&celsius).then_some(celsius)
}

/// The composite temperature from a `STORAGE_TEMPERATURE_DATA_DESCRIPTOR`:
/// the entry with sensor index 0, else the first valid entry.
fn parse_temperature_descriptor(bytes: &[u8], valid: usize) -> Option<f64> {
    let bytes = bytes.get(..valid.min(bytes.len()))?;
    let count = read_u16(bytes, offset_of!(STORAGE_TEMPERATURE_DATA_DESCRIPTOR, InfoCount))?;
    let first = offset_of!(STORAGE_TEMPERATURE_DATA_DESCRIPTOR, TemperatureInfo);
    let entries = (0..usize::from(count)).filter_map(|entry| {
        let base = first + entry * size_of::<STORAGE_TEMPERATURE_INFO>();
        let index = read_u16(bytes, base)?;
        let celsius = read_u16(bytes, base + offset_of!(STORAGE_TEMPERATURE_INFO, Temperature))?;
        Some((index, plausible_celsius(f64::from(celsius as i16))?))
    });
    let mut best: Option<(u16, f64)> = None;
    for (index, celsius) in entries {
        if best.is_none_or(|(best_index, _)| index < best_index) {
            best = Some((index, celsius));
        }
    }
    best.map(|(_, celsius)| celsius)
}

/// The two figures read from an NVMe health log.
#[derive(Debug, Clone, Copy, PartialEq)]
struct NvmeHealth {
    temperature: Option<f64>,
    life_remaining: f64,
}

/// The log page inside the reply to a protocol-specific query: a
/// `STORAGE_PROTOCOL_DATA_DESCRIPTOR` followed by the page, `valid` bytes in
/// all. Limited to what the driver says it returned and to what is there.
fn protocol_log_page(bytes: &[u8], valid: usize) -> Option<&[u8]> {
    let bytes = bytes.get(..valid.min(bytes.len()))?;
    let protocol = offset_of!(STORAGE_PROTOCOL_DATA_DESCRIPTOR, ProtocolSpecificData);
    let data_offset =
        read_u32(bytes, protocol + offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, ProtocolDataOffset))?;
    let data_length =
        read_u32(bytes, protocol + offset_of!(STORAGE_PROTOCOL_SPECIFIC_DATA, ProtocolDataLength))?;
    // The page lives `ProtocolDataOffset` bytes after the protocol block.
    let start = protocol.checked_add(usize::try_from(data_offset).ok()?)?;
    let end = start.checked_add(usize::try_from(data_length).ok()?)?;
    bytes.get(start..end.min(bytes.len()))
}

/// Decodes the NVMe health log page (log 2).
fn parse_nvme_health(bytes: &[u8], valid: usize) -> Option<NvmeHealth> {
    let log = protocol_log_page(bytes, valid)?;
    // Bytes 0..6 of the page: critical warning, composite temperature (two
    // bytes, Kelvin), available spare, spare threshold, percentage used.
    if log.len() < 6 {
        return None;
    }
    let kelvin = read_u16(log, 1)?;
    let temperature = (kelvin != 0).then(|| f64::from(kelvin) - 273.0).and_then(plausible_celsius);
    let percentage_used = f64::from(log[5]);
    Some(NvmeHealth { temperature, life_remaining: (100.0 - percentage_used).clamp(0.0, 100.0) })
}

/// A `STORAGE_PROPERTY_QUERY` for `property_id`, followed by `extra` bytes
/// of query-specific parameters.
///
/// The input is padded to the full size of the structure (its one-byte
/// `AdditionalParameters` array included): the storage stack rejects a
/// shorter buffer with `ERROR_INVALID_PARAMETER`.
fn property_query(property_id: i32, extra: &[u8]) -> Vec<u8> {
    let header = offset_of!(STORAGE_PROPERTY_QUERY, AdditionalParameters);
    let mut query = Vec::with_capacity(header + extra.len());
    query.extend_from_slice(&property_id.to_le_bytes());
    query.extend_from_slice(&PropertyStandardQuery.to_le_bytes());
    query.extend_from_slice(extra);
    query.resize(query.len().max(size_of::<STORAGE_PROPERTY_QUERY>()), 0);
    query
}

/// A `StorageDeviceProtocolSpecificProperty` query for one 512-byte log page.
/// `address` and `page` are the protocol's log identifier and page number.
fn log_page_query(protocol: i32, data_type: i32, address: u32, page: u32) -> Vec<u8> {
    let fields: [u32; 10] = [
        protocol as u32,
        data_type as u32,
        address,                                            // ProtocolDataRequestValue
        page,                                               // ProtocolDataRequestSubValue
        size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() as u32, // ProtocolDataOffset
        LOG_PAGE_BYTES as u32,                              // ProtocolDataLength
        0,                                                  // FixedProtocolReturnData
        0,                                                  // ProtocolDataRequestSubValue2
        0,                                                  // ProtocolDataRequestSubValue3
        0,                                                  // ProtocolDataRequestSubValue4
    ];
    let extra: Vec<u8> = fields.iter().flat_map(|field| field.to_le_bytes()).collect();
    let mut query = property_query(StorageDeviceProtocolSpecificProperty, &extra);
    // The driver wants the input at least as large as the reply.
    query.resize(query.len().max(LOG_PAGE_REPLY_BYTES), 0);
    query
}

/// The query that asks an NVMe drive for its health log page.
fn nvme_health_query() -> Vec<u8> {
    log_page_query(ProtocolTypeNvme, NVMeDataTypeLogPage, NVME_LOG_PAGE_HEALTH_INFO, 0)
}

/// The query that asks a SATA drive for its Device Statistics temperature
/// page.
fn ata_temperature_query() -> Vec<u8> {
    log_page_query(
        ProtocolTypeAta,
        AtaDataTypeLogPage,
        ATA_LOG_DEVICE_STATISTICS,
        ATA_STATISTICS_TEMPERATURE_PAGE,
    )
}

/// Decodes the ATA Device Statistics temperature page: the current
/// temperature of the drive. `None` when the page is not the one asked for or
/// the drive flags the value as unsupported or invalid.
fn parse_ata_temperature(bytes: &[u8], valid: usize) -> Option<f64> {
    let log = protocol_log_page(bytes, valid)?;
    // Header qword: revision in bits 15:0, page number in bits 23:16.
    if u32::from(*log.get(2)?) != ATA_STATISTICS_TEMPERATURE_PAGE {
        return None;
    }
    // Statistic qword 1: the value in bits 7:0 (signed degrees Celsius) and
    // flags in the top byte, bit 7 "supported" and bit 6 "valid".
    let flags = *log.get(ATA_CURRENT_TEMPERATURE_OFFSET + 7)?;
    if flags & ATA_STATISTIC_USABLE != ATA_STATISTIC_USABLE {
        return None;
    }
    plausible_celsius(f64::from(*log.get(ATA_CURRENT_TEMPERATURE_OFFSET)? as i8))
}

/// The temperature in SMART attribute 194 from the reply to
/// `IOCTL_STORAGE_PREDICT_FAILURE` (`valid` bytes of a
/// `STORAGE_PREDICT_FAILURE`, whose `VendorSpecific` holds the 512-byte SMART
/// data).
///
/// Only the first raw byte is the temperature. Drives pack more after it (the
/// Crucial BX500 keeps the lifetime minimum and maximum in raw bytes 2 to 5),
/// so reading the raw value as one integer would give garbage. A zero byte
/// means the drive does not fill the attribute in.
fn parse_smart_temperature(bytes: &[u8], valid: usize) -> Option<f64> {
    let bytes = bytes.get(..valid.min(bytes.len()))?;
    let table =
        bytes.get(offset_of!(STORAGE_PREDICT_FAILURE, VendorSpecific) + SMART_TABLE_OFFSET..)?;
    let (entries, _partial_entry) = table.as_chunks::<SMART_ENTRY_BYTES>();
    entries.iter().take(SMART_ENTRIES).find_map(|entry| {
        if entry[0] != SMART_ATTRIBUTE_TEMPERATURE || entry[SMART_RAW_OFFSET] == 0 {
            return None;
        }
        plausible_celsius(f64::from(entry[SMART_RAW_OFFSET]))
    })
}

// ---------------------------------------------------------------------
// The Windows backend
// ---------------------------------------------------------------------

/// Sends `code` to `handle`. Returns the number of output bytes.
fn ioctl(handle: &OwnedHandle, code: u32, input: &[u8], output: &mut [u8]) -> Option<usize> {
    let mut returned = 0u32;
    let input_pointer = if input.is_empty() { ptr::null() } else { input.as_ptr().cast() };
    // SAFETY: `handle` is a valid open handle; `input` and `output` are valid
    // for reads and writes of the lengths passed, which fit in `u32` because
    // every buffer in this module is a few hundred bytes; `returned` is a
    // valid out-pointer; the call is synchronous (no overlapped structure).
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            code,
            input_pointer,
            input.len() as u32,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    (ok != 0).then_some(returned as usize)
}

/// The queries a health read sends. The input of an IOCTL is read only (the
/// reply goes to a separate buffer, see [`ioctl`]), so a drive builds them
/// once and every read sends the same bytes.
#[derive(Debug, PartialEq, Eq)]
struct HealthQueries {
    nvme_health: Vec<u8>,
    temperature_property: Vec<u8>,
    ata_temperature: Vec<u8>,
}

impl HealthQueries {
    fn new() -> Self {
        Self {
            nvme_health: nvme_health_query(),
            temperature_property: property_query(StorageDeviceTemperatureProperty, &[]),
            ata_temperature: ata_temperature_query(),
        }
    }
}

/// The counters of one drive, on a handle of their own.
struct PhysicalCounters {
    handle: OwnedHandle,
}

/// The health reads of one drive, on a handle of their own.
struct PhysicalHealth {
    handle: OwnedHandle,
    is_nvme: bool,
    queries: HealthQueries,
    /// The source the last health read got a temperature from; `None` until
    /// one has, and again after a read where none did.
    answered: Option<TemperatureSource>,
    /// Health reads since the sources were last asked in their order.
    reads_since_walk: u32,
}

impl PhysicalHealth {
    /// Sends a log-page query and returns the reply and its valid length.
    fn read_log_page(&self, query: &[u8]) -> Option<([u8; LOG_PAGE_REPLY_BYTES], usize)> {
        let mut output = [0u8; LOG_PAGE_REPLY_BYTES];
        let valid = ioctl(&self.handle, IOCTL_STORAGE_QUERY_PROPERTY, query, &mut output)?;
        Some((output, valid))
    }
}

impl TemperatureSources for PhysicalHealth {
    fn nvme_health(&self) -> Option<NvmeHealth> {
        let (output, valid) = self.read_log_page(&self.queries.nvme_health)?;
        parse_nvme_health(&output, valid)
    }

    /// Drivers that do not implement it (the SATA AHCI driver among them)
    /// fail with `ERROR_INVALID_FUNCTION`.
    fn property_temperature(&self) -> Option<f64> {
        let mut output = [0u8; 256];
        let valid = ioctl(
            &self.handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &self.queries.temperature_property,
            &mut output,
        )?;
        parse_temperature_descriptor(&output, valid)
    }

    /// The SMART data the class driver reads for failure prediction. The
    /// IOCTL takes any access right, like the other queries here, and the
    /// drive is only sent SMART READ DATA.
    fn smart_temperature(&self) -> Option<f64> {
        let mut output = [0u8; size_of::<STORAGE_PREDICT_FAILURE>()];
        let valid = ioctl(&self.handle, IOCTL_STORAGE_PREDICT_FAILURE, &[], &mut output)?;
        parse_smart_temperature(&output, valid)
    }

    /// Drives older than ACS-3 fail the read.
    fn statistics_temperature(&self) -> Option<f64> {
        let (output, valid) = self.read_log_page(&self.queries.ata_temperature)?;
        parse_ata_temperature(&output, valid)
    }
}

/// Where a drive's temperature can come from. A trait so that a test can
/// give two sources different answers and check which one wins.
trait TemperatureSources {
    /// The NVMe health log: temperature and wear.
    fn nvme_health(&self) -> Option<NvmeHealth>;
    /// `StorageDeviceTemperatureProperty`.
    fn property_temperature(&self) -> Option<f64>;
    /// SMART attribute 194.
    fn smart_temperature(&self) -> Option<f64>;
    /// The ACS-3 Device Statistics "current temperature".
    fn statistics_temperature(&self) -> Option<f64>;
}

/// Where a drive's temperature can come from, in the order
/// [`read_health`] tries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemperatureSource {
    /// The NVMe health log (NVMe only).
    NvmeHealth,
    /// `StorageDeviceTemperatureProperty`.
    Property,
    /// SMART attribute 194 (SATA only).
    Smart,
    /// ACS-3 Device Statistics (SATA only).
    Statistics,
}

impl TemperatureSource {
    const IN_ORDER: [Self; 4] = [Self::NvmeHealth, Self::Property, Self::Smart, Self::Statistics];

    /// Whether a drive of this kind is ever asked this source.
    fn applies_to(self, is_nvme: bool) -> bool {
        match self {
            Self::NvmeHealth => is_nvme,
            Self::Property => true,
            Self::Smart | Self::Statistics => !is_nvme,
        }
    }
}

/// Temperature and wear of a drive from the first source that answers, and
/// which source that was.
///
/// Every source is one more command sent to the drive, so the order is the
/// cost and the trust: the NVMe log, then the generic property, then (SATA
/// only) SMART attribute 194, which is what Windows reports, and last the
/// Device Statistics value, which on some drives measures another sensor.
///
/// `preferred` is the source that answered the last time. It is asked first,
/// so a SATA drive whose driver rejects the property query on every read is
/// not sent that query again; only when it fails does the walk start over
/// from the top, skipping it. An NVMe drive's log is read anyway, so its
/// temperature always comes first. [`remembered_source`] decides how long a
/// source is preferred.
fn read_health(
    is_nvme: bool,
    sources: &dyn TemperatureSources,
    preferred: Option<TemperatureSource>,
) -> (Health, Option<TemperatureSource>) {
    let nvme = if is_nvme { sources.nvme_health() } else { None };
    let ask = |source| match source {
        TemperatureSource::NvmeHealth => nvme.and_then(|health| health.temperature),
        TemperatureSource::Property => sources.property_temperature(),
        TemperatureSource::Smart => sources.smart_temperature(),
        TemperatureSource::Statistics => sources.statistics_temperature(),
    };
    let log = is_nvme.then_some(TemperatureSource::NvmeHealth);
    let first = preferred.filter(|&source| source.applies_to(is_nvme) && Some(source) != log);
    let mut order =
        log.into_iter().chain(first).chain(TemperatureSource::IN_ORDER.into_iter().filter(
            |&source| Some(source) != log && Some(source) != first && source.applies_to(is_nvme),
        ));
    let (temperature, answered) = order
        .find_map(|source| ask(source).map(|degrees| (Some(degrees), Some(source))))
        .unwrap_or((None, None));
    (Health { temperature, life_remaining: nvme.map(|health| health.life_remaining) }, answered)
}

/// Health reads a drive stays on the source that answered before the
/// sources are asked in their order again.
const READS_PER_WALK: u32 = 30;

/// The source to ask first on a read that follows `reads_since_walk` reads
/// since the last walk in order: the one that `answered`, or none when a
/// walk is due.
///
/// A source can fail once (a busy drive, another tool's command in the way)
/// and the walk then lands on a later one, which on some drives measures
/// another sensor. Without a walk now and then the drive would report that
/// sensor for as long as it answers.
fn remembered_source(
    answered: Option<TemperatureSource>,
    reads_since_walk: u32,
) -> Option<TemperatureSource> {
    answered.filter(|_| reads_since_walk < READS_PER_WALK)
}

impl DriveBackend for PhysicalCounters {
    fn io_counters(&mut self) -> Option<IoCounters> {
        let mut output = [0u8; size_of::<DISK_PERFORMANCE>()];
        let valid = ioctl(&self.handle, IOCTL_DISK_PERFORMANCE, &[], &mut output)?;
        let bytes = output.get(..valid)?;
        Some(IoCounters {
            bytes_read: read_u64(bytes, offset_of!(DISK_PERFORMANCE, BytesRead))?,
            bytes_written: read_u64(bytes, offset_of!(DISK_PERFORMANCE, BytesWritten))?,
        })
    }
}

impl HealthBackend for PhysicalHealth {
    fn health(&mut self) -> Health {
        let preferred = remembered_source(self.answered, self.reads_since_walk);
        self.reads_since_walk = if preferred.is_some() { self.reads_since_walk + 1 } else { 1 };
        let (health, answered) = read_health(self.is_nvme, self, preferred);
        self.answered = answered;
        health
    }
}

/// Opens `\\.\PhysicalDrive<index>` and identifies the drive.
struct WindowsDrives;

/// Opens `\\.\PhysicalDrive<index>` for queries, or `None` if it can't be
/// opened.
fn open_drive_handle(index: u32) -> Option<OwnedHandle> {
    let path = wide(&format!(r"\\.\PhysicalDrive{index}"));
    // SAFETY: `path` is NUL-terminated and outlives the call; the other
    // arguments are plain values or null.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            DRIVE_DESIRED_ACCESS,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    // SAFETY: `CreateFileW` returned `handle` to this caller alone, or
    // `INVALID_HANDLE_VALUE` on failure, which `new` refuses.
    unsafe { OwnedHandle::new(handle) }.ok()
}

impl DriveOpener for WindowsDrives {
    /// Opens the drive twice, one handle for the counters and one for the
    /// health reads. A drive whose second open fails keeps its counters and
    /// has no health.
    fn open(&mut self, index: u32) -> Option<OpenedDrive> {
        let counters = open_drive_handle(index)?;
        let health = open_drive_handle(index);
        let identity = read_identity(&counters, index);
        let is_nvme = identity.bus == "NVMe";
        Some(OpenedDrive {
            identity,
            counters: Box::new(PhysicalCounters { handle: counters }),
            health: health.map(|handle| -> Box<dyn HealthBackend> {
                Box::new(PhysicalHealth {
                    handle,
                    is_nvme,
                    queries: HealthQueries::new(),
                    answered: None,
                    reads_since_walk: 0,
                })
            }),
        })
    }
}

fn read_identity(handle: &OwnedHandle, index: u32) -> DriveIdentity {
    let query = property_query(StorageDeviceProperty, &[]);
    let mut descriptor = [0u8; 1024];
    let described = ioctl(handle, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut descriptor)
        .and_then(|valid| parse_device_descriptor(&descriptor, valid));
    let (model, firmware, bus) = described.unwrap_or_default();

    let mut geometry = [0u8; 128];
    let size_bytes = ioctl(handle, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geometry)
        .and_then(|valid| read_u64(geometry.get(..valid)?, offset_of!(DISK_GEOMETRY_EX, DiskSize)))
        .unwrap_or(0);

    let model = if model.is_empty() { format!("Physical drive {index}") } else { model };
    DriveIdentity { model, firmware, bus: if bus.is_empty() { "Unknown" } else { bus }, size_bytes }
}

// ---------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------

/// A drive as the provider samples it.
struct SampledDrive {
    index: u32,
    device: String,
    counters: Box<dyn DriveBackend>,
    /// Whether the drive answers the transfer counter query.
    throughput: bool,
    /// Whether the drive reports a temperature / remaining life.
    temperature: bool,
    life: bool,
    read: RateTracker,
    write: RateTracker,
}

/// The last health of each drive (by position in the provider's list) and
/// whether a refresh is under way. Shared by the sampling thread, which reads
/// it, and the health thread, which writes it.
struct SharedHealth {
    latest: Mutex<Vec<Health>>,
    refreshing: AtomicBool,
}

impl SharedHealth {
    fn latest(&self) -> Vec<Health> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn publish(&self, slot: usize, health: Health) {
        if let Some(entry) =
            self.latest.lock().unwrap_or_else(PoisonError::into_inner).get_mut(slot)
        {
            *entry = health;
        }
    }

    /// Makes every value unknown. A health thread that panicked calls it, so
    /// the sensors go blank instead of repeating the last value for good.
    fn blank(&self) {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner).fill(Health::default());
    }
}

/// Blanks the shared health if the thread unwinds.
struct BlankOnPanic<'a>(&'a SharedHealth);

impl Drop for BlankOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.blank();
        }
    }
}

/// The thread that reads temperature and wear for every drive, so a slow
/// drive delays health values and never a sample.
///
/// It sleeps on a channel and reads when [`DriveProvider::sample_at`] says a
/// read is due: the schedule stays with the sampling clock and the thread has
/// no timer. It ends when the worker is dropped.
struct HealthWorker {
    shared: Arc<SharedHealth>,
    /// `None` only while dropping, so the thread sees its channel close.
    requests: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HealthWorker {
    /// Starts the thread over `sources`, each tagged with its drive's
    /// position. `first` holds the values of the probe, one per drive.
    fn start(sources: Vec<(usize, Box<dyn HealthBackend>)>, first: Vec<Health>) -> Option<Self> {
        let shared = Arc::new(SharedHealth {
            latest: Mutex::new(first),
            refreshing: AtomicBool::new(false),
        });
        let (requests, inbox) = mpsc::channel();
        let for_thread = shared.clone();
        let thread = std::thread::Builder::new()
            .name("syspilot-drive-health".to_owned())
            .stack_size(HEALTH_THREAD_STACK_BYTES)
            .spawn(move || Self::serve(sources, &inbox, &for_thread))
            .ok()?;
        Some(Self { shared, requests: Some(requests), thread: Some(thread) })
    }

    fn serve(
        mut sources: Vec<(usize, Box<dyn HealthBackend>)>,
        inbox: &mpsc::Receiver<()>,
        shared: &SharedHealth,
    ) {
        let _blank_on_panic = BlankOnPanic(shared);
        for () in inbox {
            for (slot, source) in &mut sources {
                shared.publish(*slot, source.health());
            }
            shared.refreshing.store(false, Ordering::Release);
        }
    }

    /// Asks for a refresh. `false` when the last one hasn't finished (the
    /// request is dropped, and asked again on a later sample) or the thread
    /// is gone.
    fn request_refresh(&self) -> bool {
        if self.shared.refreshing.swap(true, Ordering::AcqRel) {
            return false;
        }
        let sent = self.requests.as_ref().is_some_and(|requests| requests.send(()).is_ok());
        if !sent {
            self.shared.refreshing.store(false, Ordering::Release);
        }
        sent
    }

    /// Whether a refresh is under way.
    fn is_refreshing(&self) -> bool {
        self.shared.refreshing.load(Ordering::Acquire)
    }
}

impl Drop for HealthWorker {
    fn drop(&mut self) {
        // Closing the channel ends the loop once a read in progress is done.
        self.requests = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Throughput, temperature and remaining life of the physical drives.
pub struct DriveProvider {
    drives: Vec<SampledDrive>,
    /// When a health read was last asked for.
    last_health_read: Instant,
    /// `None` when no drive has a temperature or wear sensor.
    health: Option<HealthWorker>,
}

impl DriveProvider {
    /// Builds the provider from `drives`, or `None` if no drive answers any
    /// sensor query. Which sensors a drive has is decided by probing it once
    /// at `now`; that first health read is kept as the first value.
    fn new(drives: Vec<Drive>, now: Instant) -> Option<Self> {
        let mut names: Vec<String> = drives.iter().map(|d| d.identity.model.clone()).collect();
        number_repeated_names(&mut names);

        let mut sampled = Vec::new();
        let mut first = Vec::new();
        let mut sources = Vec::new();
        for (mut drive, device) in drives.into_iter().zip(names) {
            let throughput = drive.counters.io_counters().is_some();
            let health = drive.health.as_mut().map(|source| source.health()).unwrap_or_default();
            let (temperature, life) =
                (health.temperature.is_some(), health.life_remaining.is_some());
            if !(throughput || temperature || life) {
                continue;
            }
            if let Some(source) = drive.health.filter(|_| temperature || life) {
                sources.push((sampled.len(), source));
            }
            first.push(health);
            sampled.push(SampledDrive {
                index: drive.index,
                device,
                counters: drive.counters,
                throughput,
                temperature,
                life,
                read: RateTracker::default(),
                write: RateTracker::default(),
            });
        }
        if sampled.is_empty() {
            return None;
        }
        let health = if sources.is_empty() { None } else { HealthWorker::start(sources, first) };
        Some(Self { drives: sampled, last_health_read: now, health })
    }

    /// One sample taken at `now`, so tests control the elapsed time.
    ///
    /// Never waits for a drive's health: when a read is due it is handed to
    /// the health thread, and the sample reports what the last read found.
    /// The new values show from the first sample after that read finishes.
    /// A read outstanding for `HEALTH_HUNG_AFTER` makes the health sensors
    /// report none until it returns.
    fn sample_at(&mut self, now: Instant, out: &mut Vec<Option<f64>>) {
        let health_due =
            now.saturating_duration_since(self.last_health_read) >= HEALTH_MIN_INTERVAL;
        if health_due
            && let Some(worker) = &self.health
            && worker.request_refresh()
        {
            self.last_health_read = now;
        }
        // `last_health_read` is when the outstanding request was accepted. A
        // drive that never answers leaves it outstanding, and its values would
        // be repeated for good: report none instead, as a panic does.
        let hung = self.health.as_ref().is_some_and(|worker| {
            worker.is_refreshing()
                && now.saturating_duration_since(self.last_health_read) >= HEALTH_HUNG_AFTER
        });
        let latest = self.health.as_ref().filter(|_| !hung).map(|worker| worker.shared.latest());
        for (position, drive) in self.drives.iter_mut().enumerate() {
            if drive.throughput {
                match drive.counters.io_counters() {
                    Some(counters) => {
                        out.push(drive.read.update(now, counters.bytes_read));
                        out.push(drive.write.update(now, counters.bytes_written));
                    }
                    None => out.extend([None, None]),
                }
            }
            let health = latest
                .as_ref()
                .and_then(|latest| latest.get(position))
                .copied()
                .unwrap_or_default();
            if drive.temperature {
                out.push(health.temperature);
            }
            if drive.life {
                out.push(health.life_remaining);
            }
        }
    }
}

impl Provider for DriveProvider {
    fn sensors(&self) -> Vec<SensorSpec> {
        let mut specs = Vec::new();
        for drive in &self.drives {
            let mut add = |suffix: &str, label: &str, kind| {
                specs.push(SensorSpec {
                    device: drive.device.clone(),
                    class: DeviceClass::Storage,
                    key: format!("disk{}.{suffix}", drive.index),
                    label: label.to_owned(),
                    kind,
                });
            };
            if drive.throughput {
                add("read", "Read", SensorKind::Throughput);
                add("write", "Write", SensorKind::Throughput);
            }
            if drive.temperature {
                add("temp", "Temperature", SensorKind::Temperature);
            }
            if drive.life {
                add("life", "Life remaining", SensorKind::Level);
            }
        }
        specs
    }

    fn sample(&mut self, out: &mut Vec<Option<f64>>) {
        self.sample_at(Instant::now(), out);
    }
}

/// The drive provider, if any physical drive answers a sensor query.
pub fn probe() -> Vec<Box<dyn Provider>> {
    match DriveProvider::new(drives(), Instant::now()) {
        Some(provider) => vec![Box::new(provider)],
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::script::Script;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    const ONE_SECOND: Duration = Duration::from_secs(1);

    // ---- buffer builders -------------------------------------------------

    fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// A `STORAGE_DEVICE_DESCRIPTOR` with the strings appended after the
    /// 36-byte header, as drivers lay it out.
    fn device_descriptor(vendor: &str, product: &str, firmware: &str, bus: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 36];
        for (field, text) in [(12, vendor), (16, product), (20, firmware)] {
            if text.is_empty() {
                continue;
            }
            let string_offset = bytes.len() as u32;
            put_u32(&mut bytes, field, string_offset);
            bytes.extend_from_slice(text.as_bytes());
            bytes.push(0);
        }
        put_u32(&mut bytes, 28, bus);
        let size = bytes.len() as u32;
        put_u32(&mut bytes, 4, size);
        bytes
    }

    /// A `STORAGE_TEMPERATURE_DATA_DESCRIPTOR` with `(index, celsius)` entries.
    fn temperature_descriptor(entries: &[(u16, i16)]) -> Vec<u8> {
        let mut bytes = vec![0u8; 24];
        bytes[12..14].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(index, celsius) in entries {
            let mut entry = [0u8; 16];
            entry[0..2].copy_from_slice(&index.to_le_bytes());
            entry[2..4].copy_from_slice(&celsius.to_le_bytes());
            bytes.extend_from_slice(&entry);
        }
        bytes
    }

    /// The reply to a log-page query: the protocol descriptor, then a
    /// zeroed 512-byte page.
    fn log_reply() -> Vec<u8> {
        let mut bytes = vec![0u8; LOG_PAGE_REPLY_BYTES];
        put_u32(&mut bytes, 24, 40); // ProtocolDataOffset
        put_u32(&mut bytes, 28, LOG_PAGE_BYTES as u32); // ProtocolDataLength
        bytes
    }

    /// The reply to the NVMe health-log query.
    fn nvme_reply(kelvin: u16, percentage_used: u8) -> Vec<u8> {
        let mut bytes = log_reply();
        bytes[48 + 1..48 + 3].copy_from_slice(&kelvin.to_le_bytes());
        bytes[48 + 5] = percentage_used;
        bytes
    }

    /// The reply to an ATA Device Statistics query for `page`, whose current
    /// temperature statistic holds `celsius` with `flags` in its top byte.
    fn ata_reply(page: u8, celsius: u8, flags: u8) -> Vec<u8> {
        let mut bytes = log_reply();
        bytes[48] = 1; // revision
        bytes[48 + 2] = page;
        bytes[48 + 8] = celsius;
        bytes[48 + 15] = flags;
        bytes
    }

    // ---- descriptor parsing ---------------------------------------------

    #[test]
    fn sata_drive_model_drops_the_transport_vendor() {
        let bytes = device_descriptor("ATA     ", "CT500BX500SSD1", "M6CR061", BusTypeSata as u32);
        let (model, firmware, bus) = parse_device_descriptor(&bytes, bytes.len()).unwrap();
        assert_eq!((model.as_str(), firmware.as_str(), bus), ("CT500BX500SSD1", "M6CR061", "SATA"));
    }

    #[test]
    fn real_vendor_is_kept_in_the_model() {
        assert_eq!(drive_model("Samsung", "SSD 970 EVO"), "Samsung SSD 970 EVO");
        assert_eq!(drive_model("NVMe", "Asgard AN4+"), "Asgard AN4+");
        assert_eq!(drive_model("", "Disk"), "Disk");
        assert_eq!(drive_model("ata", "Disk"), "Disk", "the transport check ignores case");
    }

    #[test]
    fn descriptor_without_strings_has_empty_text_and_still_names_the_bus() {
        let bytes = device_descriptor("", "", "", BusTypeUsb as u32);
        assert_eq!(
            parse_device_descriptor(&bytes, bytes.len()),
            Some((String::new(), String::new(), "USB"))
        );
    }

    #[test]
    fn descriptor_string_pointing_outside_the_buffer_is_ignored() {
        let mut bytes = device_descriptor("", "Disk", "", BusTypeNvme as u32);
        put_u32(&mut bytes, 16, 5_000); // ProductIdOffset beyond the data
        let (model, _, bus) = parse_device_descriptor(&bytes, bytes.len()).unwrap();
        assert_eq!((model.as_str(), bus), ("", "NVMe"));
    }

    #[test]
    fn truncated_descriptors_do_not_panic() {
        let bytes = device_descriptor("ATA", "CT500BX500SSD1", "M6CR061", BusTypeSata as u32);
        for valid in 0..bytes.len() {
            // Must neither panic nor invent text beyond the valid bytes.
            let parsed = parse_device_descriptor(&bytes, valid);
            if let Some((model, firmware, _)) = parsed {
                assert!(model.len() <= "CT500BX500SSD1".len() && firmware.len() <= "M6CR061".len());
            }
        }
        assert_eq!(parse_device_descriptor(&bytes, 0), None, "no bytes returned");
        assert_eq!(parse_device_descriptor(&[], 99), None, "empty buffer");
    }

    #[test]
    fn descriptor_size_field_larger_than_the_buffer_is_clamped() {
        let mut bytes = device_descriptor("", "Disk", "", BusTypeSata as u32);
        put_u32(&mut bytes, 4, 1_000_000);
        let (model, _, _) = parse_device_descriptor(&bytes, bytes.len()).unwrap();
        assert_eq!(model, "Disk");
    }

    #[test]
    fn bus_type_values_have_names() {
        let cases = [(0, "Unknown"), (7, "USB"), (11, "SATA"), (17, "NVMe"), (12345, "Unknown")];
        for (value, name) in cases {
            assert_eq!(bus_type_name(value), name, "STORAGE_BUS_TYPE {value}");
        }
    }

    // ---- temperature descriptor -----------------------------------------

    #[test]
    fn temperature_descriptor_gives_the_composite_entry() {
        let bytes = temperature_descriptor(&[(0, 38)]);
        assert_eq!(parse_temperature_descriptor(&bytes, bytes.len()), Some(38.0));
    }

    #[test]
    fn temperature_descriptor_prefers_sensor_index_zero_over_later_sensors() {
        let bytes = temperature_descriptor(&[(2, 60), (0, 41), (1, 55)]);
        assert_eq!(parse_temperature_descriptor(&bytes, bytes.len()), Some(41.0));
    }

    #[test]
    fn temperature_descriptor_skips_invalid_entries() {
        let bytes = temperature_descriptor(&[(0, i16::MIN), (1, 0x7FFF), (2, 44)]);
        assert_eq!(parse_temperature_descriptor(&bytes, bytes.len()), Some(44.0));
        let all_bad = temperature_descriptor(&[(0, 500)]);
        assert_eq!(parse_temperature_descriptor(&all_bad, all_bad.len()), None);
    }

    #[test]
    fn temperature_descriptor_that_claims_more_entries_than_it_holds_is_safe() {
        let mut bytes = temperature_descriptor(&[(0, 36)]);
        bytes[12..14].copy_from_slice(&500u16.to_le_bytes());
        assert_eq!(parse_temperature_descriptor(&bytes, bytes.len()), Some(36.0));
        assert_eq!(parse_temperature_descriptor(&bytes, 20), None, "too short for the first entry");
        assert_eq!(parse_temperature_descriptor(&[], 0), None);
    }

    // ---- NVMe health log --------------------------------------------------

    #[test]
    fn nvme_health_gives_celsius_from_kelvin_and_life_from_percentage_used() {
        let bytes = nvme_reply(313, 7);
        let health = parse_nvme_health(&bytes, bytes.len()).unwrap();
        assert_eq!(health, NvmeHealth { temperature: Some(40.0), life_remaining: 93.0 });
    }

    #[test]
    fn nvme_wear_beyond_the_rated_endurance_leaves_zero_life_not_a_negative_one() {
        let bytes = nvme_reply(300, 255);
        assert_eq!(parse_nvme_health(&bytes, bytes.len()).unwrap().life_remaining, 0.0);
    }

    #[test]
    fn nvme_temperature_of_zero_kelvin_is_absent_but_life_is_kept() {
        let bytes = nvme_reply(0, 10);
        let health = parse_nvme_health(&bytes, bytes.len()).unwrap();
        assert_eq!((health.temperature, health.life_remaining), (None, 90.0));
    }

    #[test]
    fn nvme_reply_with_a_data_offset_outside_the_buffer_is_rejected() {
        let mut bytes = nvme_reply(313, 7);
        put_u32(&mut bytes, 24, 100_000);
        assert_eq!(parse_nvme_health(&bytes, bytes.len()), None);
        let mut short_log = nvme_reply(313, 7);
        put_u32(&mut short_log, 28, 3); // ProtocolDataLength too small for the fields read
        assert_eq!(parse_nvme_health(&short_log, short_log.len()), None);
    }

    #[test]
    fn truncated_nvme_replies_do_not_panic() {
        let bytes = nvme_reply(313, 7);
        for valid in [0, 1, 7, 8, 31, 47, 48, 49, 53, 54] {
            let parsed = parse_nvme_health(&bytes, valid);
            assert!(
                parsed.is_none() || valid >= 54,
                "valid={valid}: expected None | received: {parsed:?}"
            );
        }
    }

    /// A reply to `IOCTL_STORAGE_PREDICT_FAILURE`: the failure flag, the
    /// two-byte SMART revision, then the entries as the drive lists them.
    fn smart_reply(entries: &[[u8; SMART_ENTRY_BYTES]]) -> Vec<u8> {
        let mut bytes = vec![0u8; size_of::<STORAGE_PREDICT_FAILURE>()];
        bytes[4] = 0x10; // revision
        for (slot, entry) in entries.iter().enumerate() {
            let start = 4 + SMART_TABLE_OFFSET + slot * SMART_ENTRY_BYTES;
            bytes[start..start + SMART_ENTRY_BYTES].copy_from_slice(entry);
        }
        bytes
    }

    /// Attribute 12 (power cycles) of the reference machine's XrayDisk.
    const SMART_POWER_CYCLES: [u8; 12] = [12, 0x32, 0, 100, 100, 0x95, 0x05, 0, 0, 0, 0, 0];
    /// Attribute 194 of the XrayDisk: 41 °C, nothing after the first raw byte.
    const SMART_XRAYDISK_194: [u8; 12] = [194, 0x32, 0, 100, 100, 0x29, 0, 0, 0, 0, 0, 0];
    /// Attribute 194 of the CT500BX500SSD1: 38 °C now, lifetime minimum 22
    /// and maximum 51 in raw bytes 2 and 4. Read as a 48-bit integer it is
    /// 0x0033_0016_0026, which is not a temperature.
    const SMART_BX500_194: [u8; 12] = [194, 0x22, 0, 62, 49, 0x26, 0, 0x16, 0, 0x33, 0, 0];

    // ---- SMART attribute 194 --------------------------------------------------

    #[test]
    fn smart_temperature_is_the_first_raw_byte_of_attribute_194() {
        let bytes = smart_reply(&[SMART_POWER_CYCLES, SMART_XRAYDISK_194]);
        assert_eq!(parse_smart_temperature(&bytes, bytes.len()), Some(41.0));
    }

    #[test]
    fn smart_temperature_ignores_the_minimum_and_maximum_packed_after_it() {
        let bytes = smart_reply(&[SMART_BX500_194]);
        assert_eq!(parse_smart_temperature(&bytes, bytes.len()), Some(38.0));
    }

    #[test]
    fn smart_data_without_attribute_194_has_no_temperature() {
        let bytes = smart_reply(&[SMART_POWER_CYCLES]);
        assert_eq!(parse_smart_temperature(&bytes, bytes.len()), None);
        // An empty table: every entry is id 0.
        let empty = smart_reply(&[]);
        assert_eq!(parse_smart_temperature(&empty, empty.len()), None);
    }

    #[test]
    fn smart_temperature_of_zero_or_beyond_the_plausible_range_is_dropped() {
        for raw in [0u8, 200] {
            let mut entry = SMART_XRAYDISK_194;
            entry[SMART_RAW_OFFSET] = raw;
            let bytes = smart_reply(&[entry]);
            assert_eq!(
                parse_smart_temperature(&bytes, bytes.len()),
                None,
                "raw byte {raw}: expected None | received a temperature"
            );
        }
    }

    #[test]
    fn smart_entries_past_the_thirtieth_are_not_part_of_the_table() {
        // The 512 bytes after the revision hold 30 entries and a trailer; an
        // attribute-194 look-alike in the trailer is not an attribute.
        let mut bytes = smart_reply(&[]);
        let trailer = 4 + SMART_TABLE_OFFSET + SMART_ENTRIES * SMART_ENTRY_BYTES;
        bytes[trailer..trailer + SMART_ENTRY_BYTES].copy_from_slice(&SMART_XRAYDISK_194);
        assert_eq!(parse_smart_temperature(&bytes, bytes.len()), None);
    }

    #[test]
    fn truncated_smart_replies_do_not_panic() {
        let bytes = smart_reply(&[SMART_POWER_CYCLES, SMART_XRAYDISK_194]);
        // The temperature entry ends at 4 + 2 + 2 * 12 = 30 bytes, its raw
        // value at 4 + 2 + 12 + 5 = 23.
        for valid in 0..bytes.len() {
            let parsed = parse_smart_temperature(&bytes, valid);
            assert!(
                parsed.is_none() || valid >= 30,
                "valid={valid}: expected None | received: {parsed:?}"
            );
        }
        assert_eq!(parse_smart_temperature(&[], 516), None, "empty buffer");
    }

    // ---- which source wins ------------------------------------------------------

    /// A drive that answers each source with a fixed value and counts nothing.
    #[derive(Default)]
    struct FakeSources {
        nvme: Option<NvmeHealth>,
        property: Option<f64>,
        smart: Option<f64>,
        statistics: Option<f64>,
    }

    impl TemperatureSources for FakeSources {
        fn nvme_health(&self) -> Option<NvmeHealth> {
            self.nvme
        }
        fn property_temperature(&self) -> Option<f64> {
            self.property
        }
        fn smart_temperature(&self) -> Option<f64> {
            self.smart
        }
        fn statistics_temperature(&self) -> Option<f64> {
            self.statistics
        }
    }

    /// The reference machine's XrayDisk: Device Statistics says 46, SMART
    /// attribute 194 and Windows say 41.
    #[test]
    fn a_sata_drive_reports_smart_attribute_194_not_the_device_statistics_value() {
        let xraydisk =
            FakeSources { smart: Some(41.0), statistics: Some(46.0), ..FakeSources::default() };
        assert_eq!(first_health(false, &xraydisk), health(Some(41.0), None));
    }

    /// The CT500BX500SSD1 has no Device Statistics log (the read fails), so it
    /// had no temperature sensor before attribute 194 was read.
    #[test]
    fn a_sata_drive_without_device_statistics_still_has_a_temperature() {
        let bx500 = FakeSources { smart: Some(38.0), ..FakeSources::default() };
        assert_eq!(first_health(false, &bx500), health(Some(38.0), None));
    }

    #[test]
    fn device_statistics_are_the_last_resort_for_a_sata_drive_without_attribute_194() {
        let no_attribute = FakeSources { statistics: Some(46.0), ..FakeSources::default() };
        assert_eq!(first_health(false, &no_attribute), health(Some(46.0), None));
    }

    #[test]
    fn the_generic_property_comes_before_smart() {
        let both = FakeSources { property: Some(40.0), smart: Some(41.0), ..Default::default() };
        assert_eq!(first_health(false, &both), health(Some(40.0), None));
    }

    #[test]
    fn an_nvme_drive_uses_its_health_log_and_never_asks_for_smart_or_statistics() {
        struct NvmeOnly(NvmeHealth);
        impl TemperatureSources for NvmeOnly {
            fn nvme_health(&self) -> Option<NvmeHealth> {
                Some(self.0)
            }
            fn property_temperature(&self) -> Option<f64> {
                None
            }
            fn smart_temperature(&self) -> Option<f64> {
                panic!("(storage): expected no SMART read on an NVMe drive | received: one")
            }
            fn statistics_temperature(&self) -> Option<f64> {
                panic!(
                    "(storage): expected no Device Statistics read on an NVMe drive | received: one"
                )
            }
        }
        let log = NvmeHealth { temperature: None, life_remaining: 88.0 };
        assert_eq!(first_health(true, &NvmeOnly(log)), health(None, Some(88.0)));
        let log = NvmeHealth { temperature: Some(40.0), life_remaining: 88.0 };
        assert_eq!(first_health(true, &NvmeOnly(log)), health(Some(40.0), Some(88.0)));
    }

    /// A drive that counts the commands sent to it, one counter per source.
    #[derive(Default)]
    struct CountingSources {
        answers: FakeSources,
        property_calls: Cell<u32>,
        smart_calls: Cell<u32>,
        statistics_calls: Cell<u32>,
        nvme_calls: Cell<u32>,
    }

    impl CountingSources {
        fn new(answers: FakeSources) -> Self {
            Self { answers, ..Self::default() }
        }

        /// The commands sent so far: (NVMe log, property, SMART, statistics).
        fn commands(&self) -> (u32, u32, u32, u32) {
            (
                self.nvme_calls.get(),
                self.property_calls.get(),
                self.smart_calls.get(),
                self.statistics_calls.get(),
            )
        }
    }

    impl TemperatureSources for CountingSources {
        fn nvme_health(&self) -> Option<NvmeHealth> {
            self.nvme_calls.set(self.nvme_calls.get() + 1);
            self.answers.nvme_health()
        }
        fn property_temperature(&self) -> Option<f64> {
            self.property_calls.set(self.property_calls.get() + 1);
            self.answers.property_temperature()
        }
        fn smart_temperature(&self) -> Option<f64> {
            self.smart_calls.set(self.smart_calls.get() + 1);
            self.answers.smart_temperature()
        }
        fn statistics_temperature(&self) -> Option<f64> {
            self.statistics_calls.set(self.statistics_calls.get() + 1);
            self.answers.statistics_temperature()
        }
    }

    #[test]
    fn a_sata_drive_is_not_sent_the_property_query_again_once_smart_answered() {
        // An AHCI drive: the property query always fails, SMART answers.
        let drive = CountingSources::new(FakeSources {
            smart: Some(41.0),
            statistics: Some(46.0),
            ..FakeSources::default()
        });
        let (health_now, answered) = read_health(false, &drive, None);
        assert_eq!(
            (health_now, answered),
            (health(Some(41.0), None), Some(TemperatureSource::Smart))
        );
        assert_eq!(drive.commands(), (0, 1, 1, 0), "(commands of the probe read)");

        let (health_now, answered) = read_health(false, &drive, answered);
        assert_eq!(
            (health_now, answered),
            (health(Some(41.0), None), Some(TemperatureSource::Smart))
        );
        assert_eq!(
            drive.commands(),
            (0, 1, 2, 0),
            "(commands after the second read): expected only SMART to be sent again"
        );
    }

    #[test]
    fn a_drive_that_only_has_device_statistics_is_asked_for_them_first() {
        let drive =
            CountingSources::new(FakeSources { statistics: Some(46.0), ..FakeSources::default() });
        read_health(false, &drive, Some(TemperatureSource::Statistics));
        assert_eq!(drive.commands(), (0, 0, 0, 1), "(commands): expected one, the statistics log");
    }

    #[test]
    fn when_the_remembered_source_fails_the_walk_starts_over_without_asking_it_twice() {
        // SMART answered at the probe and stopped answering; statistics work.
        let drive =
            CountingSources::new(FakeSources { statistics: Some(46.0), ..FakeSources::default() });
        let (health_now, answered) = read_health(false, &drive, Some(TemperatureSource::Smart));
        assert_eq!(
            (health_now, answered),
            (health(Some(46.0), None), Some(TemperatureSource::Statistics))
        );
        assert_eq!(drive.commands(), (0, 1, 1, 1), "(commands): expected each source once");
    }

    #[test]
    fn a_drive_nobody_answers_for_is_walked_in_full_and_remembers_nothing() {
        let drive = CountingSources::new(FakeSources::default());
        let (health_now, answered) = read_health(false, &drive, Some(TemperatureSource::Smart));
        assert_eq!((health_now, answered), (health(None, None), None));
        assert_eq!(drive.commands(), (0, 1, 1, 1));
    }

    #[test]
    fn an_nvme_drive_reads_its_log_once_whichever_source_it_remembers() {
        let log = NvmeHealth { temperature: Some(40.0), life_remaining: 88.0 };
        for remembered in [None, Some(TemperatureSource::NvmeHealth)] {
            let drive =
                CountingSources::new(FakeSources { nvme: Some(log), ..FakeSources::default() });
            let (health_now, answered) = read_health(true, &drive, remembered);
            assert_eq!(
                (health_now, answered),
                (health(Some(40.0), Some(88.0)), Some(TemperatureSource::NvmeHealth))
            );
            assert_eq!(drive.commands(), (1, 0, 0, 0), "(commands for {remembered:?})");
        }
    }

    #[test]
    fn an_nvme_log_that_answers_again_is_used_over_the_remembered_property() {
        let log = NvmeHealth { temperature: Some(40.0), life_remaining: 88.0 };
        let drive = CountingSources::new(FakeSources {
            nvme: Some(log),
            property: Some(45.0),
            ..FakeSources::default()
        });
        let (health_now, answered) = read_health(true, &drive, Some(TemperatureSource::Property));
        assert_eq!(
            (health_now, answered),
            (health(Some(40.0), Some(88.0)), Some(TemperatureSource::NvmeHealth))
        );
        assert_eq!(drive.commands(), (1, 0, 0, 0), "(commands): expected the log alone");
    }

    #[test]
    fn a_source_is_remembered_for_30_reads_and_then_the_walk_is_in_order_again() {
        let smart = Some(TemperatureSource::Smart);
        let preferred: Vec<_> =
            [0, 1, 29, 30, 31].map(|reads| remembered_source(smart, reads)).to_vec();
        assert_eq!(preferred, [smart, smart, smart, None, None], "(after 0, 1, 29, 30, 31 reads)");
        assert_eq!(remembered_source(None, 0), None, "(nothing answered yet)");
    }

    #[test]
    fn a_walk_in_order_goes_back_to_smart_after_statistics_stood_in_for_it() {
        // SMART failed once, so the drive is on Device Statistics, which
        // reads another sensor. Both answer now.
        let drive = CountingSources::new(FakeSources {
            smart: Some(41.0),
            statistics: Some(46.0),
            ..FakeSources::default()
        });
        let statistics = Some(TemperatureSource::Statistics);
        let (health_now, answered) =
            read_health(false, &drive, remembered_source(statistics, READS_PER_WALK - 1));
        assert_eq!((health_now, answered), (health(Some(46.0), None), statistics));
        let (health_now, answered) =
            read_health(false, &drive, remembered_source(statistics, READS_PER_WALK));
        assert_eq!(
            (health_now, answered),
            (health(Some(41.0), None), Some(TemperatureSource::Smart)),
            "(read where a walk is due): expected SMART's value again"
        );
    }

    #[test]
    fn a_remembered_sata_source_is_ignored_on_an_nvme_drive() {
        let drive =
            CountingSources::new(FakeSources { property: Some(39.0), ..FakeSources::default() });
        let (_, answered) = read_health(true, &drive, Some(TemperatureSource::Smart));
        assert_eq!(answered, Some(TemperatureSource::Property));
        assert_eq!(drive.commands(), (1, 1, 0, 0), "(commands): no SMART on an NVMe drive");
    }

    /// The first read of a drive: nothing is remembered yet.
    fn first_health(is_nvme: bool, sources: &dyn TemperatureSources) -> Health {
        read_health(is_nvme, sources, None).0
    }

    // ---- ATA Device Statistics ----------------------------------------------

    #[test]
    fn ata_statistics_give_the_current_temperature() {
        let bytes = ata_reply(5, 46, 0xC0);
        assert_eq!(parse_ata_temperature(&bytes, bytes.len()), Some(46.0));
    }

    #[test]
    fn ata_statistic_not_flagged_supported_and_valid_is_ignored() {
        for flags in [0x00, 0x40, 0x80] {
            let bytes = ata_reply(5, 46, flags);
            assert_eq!(
                parse_ata_temperature(&bytes, bytes.len()),
                None,
                "flags {flags:#04x}: expected None | received a temperature"
            );
        }
    }

    #[test]
    fn ata_page_other_than_the_temperature_page_is_ignored() {
        let bytes = ata_reply(1, 46, 0xC0);
        assert_eq!(parse_ata_temperature(&bytes, bytes.len()), None);
    }

    #[test]
    fn ata_temperature_is_signed_and_implausible_values_are_dropped() {
        let below_zero = ata_reply(5, (-5i8) as u8, 0xC0);
        assert_eq!(parse_ata_temperature(&below_zero, below_zero.len()), Some(-5.0));
        let too_cold = ata_reply(5, (-100i8) as u8, 0xC0);
        assert_eq!(parse_ata_temperature(&too_cold, too_cold.len()), None);
    }

    #[test]
    fn truncated_ata_replies_do_not_panic() {
        let bytes = ata_reply(5, 46, 0xC0);
        // Header (8 bytes), then the log page; the statistic ends at page
        // offset 16, that is reply offset 48 + 16 = 64.
        for valid in 0..bytes.len() {
            let parsed = parse_ata_temperature(&bytes, valid);
            assert!(
                parsed.is_none() || valid >= 64,
                "valid={valid}: expected None | received: {parsed:?}"
            );
        }
    }

    // ---- query construction ----------------------------------------------

    #[test]
    fn property_query_is_the_property_id_the_standard_query_type_then_parameters() {
        let query = property_query(52, &[9, 8, 7, 6]);
        assert_eq!(query, [52, 0, 0, 0, 0, 0, 0, 0, 9, 8, 7, 6]);
    }

    #[test]
    fn property_query_without_parameters_is_padded_to_the_structure_size() {
        // A shorter input is rejected by the storage stack.
        let query = property_query(0, &[]);
        assert_eq!(query.len(), size_of::<STORAGE_PROPERTY_QUERY>());
        assert!(query[8..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn nvme_health_query_requests_log_page_2_of_512_bytes() {
        let query = nvme_health_query();
        assert_eq!(query.len(), LOG_PAGE_REPLY_BYTES, "input as large as the reply");
        let word = |offset: usize| read_u32(&query, offset).unwrap();
        assert_eq!(word(0), 50, "StorageDeviceProtocolSpecificProperty");
        assert_eq!(word(4), 0, "PropertyStandardQuery");
        assert_eq!(word(8), 3, "ProtocolTypeNvme");
        assert_eq!(word(12), 2, "NVMeDataTypeLogPage");
        assert_eq!(word(16), 2, "health information log page");
        assert_eq!(word(24), 40, "ProtocolDataOffset");
        assert_eq!(word(28), 512, "ProtocolDataLength");
    }

    #[test]
    fn the_health_queries_of_a_drive_are_the_ones_each_source_sends() {
        let queries = HealthQueries::new();
        assert_eq!(queries.nvme_health, nvme_health_query());
        assert_eq!(queries.ata_temperature, ata_temperature_query());
        assert_eq!(
            queries.temperature_property,
            [
                StorageDeviceTemperatureProperty.to_le_bytes().as_slice(),
                &[0; size_of::<STORAGE_PROPERTY_QUERY>() - 4],
            ]
            .concat(),
            "(temperature property query): expected the property ID, the standard query type (0) and padding"
        );
    }

    #[test]
    fn ata_temperature_query_requests_page_5_of_the_device_statistics_log() {
        let query = ata_temperature_query();
        let word = |offset: usize| read_u32(&query, offset).unwrap();
        assert_eq!(word(0), 50, "StorageDeviceProtocolSpecificProperty");
        assert_eq!(word(8), 2, "ProtocolTypeAta");
        assert_eq!(word(12), 2, "AtaDataTypeLogPage");
        assert_eq!(word(16), 4, "Device Statistics log address");
        assert_eq!(word(20), 5, "temperature statistics page");
        assert_eq!(word(28), 512, "ProtocolDataLength");
    }

    // ---- fakes ---------------------------------------------------------------

    /// A drive's counters, replayed from a script.
    struct ScriptedCounters {
        counters: Script<Option<IoCounters>>,
    }

    impl DriveBackend for ScriptedCounters {
        fn io_counters(&mut self) -> Option<IoCounters> {
            self.counters.next()
        }
    }

    /// A drive's health reads, replayed from a script. Each takes `delay`, as
    /// a disk that is slow to answer a SMART command does, and is counted.
    struct ScriptedHealth {
        health: Script<Health>,
        health_reads: Arc<AtomicU32>,
        delay: Duration,
        /// Panics on every read after the first (the probe), as a parser bug
        /// would.
        panics_after_probe: bool,
        /// Blocks every read after the first (the probe) until the test sends
        /// on, or drops, the matching sender: a drive that doesn't answer.
        blocked_after_probe: Option<mpsc::Receiver<()>>,
    }

    impl HealthBackend for ScriptedHealth {
        fn health(&mut self) -> Health {
            let earlier_reads = self.health_reads.fetch_add(1, Ordering::Relaxed);
            assert!(
                !(self.panics_after_probe && earlier_reads > 0),
                "(health read): expected an answer | received: a panic in the test fake"
            );
            if let Some(release) = self.blocked_after_probe.as_ref().filter(|_| earlier_reads > 0) {
                // A closed channel releases it too, and so does the timeout, so
                // a test that fails ends instead of hanging.
                let _ = release.recv_timeout(Duration::from_secs(10));
            }
            std::thread::sleep(self.delay);
            self.health.next()
        }
    }

    /// A machine whose drives are the scripted ones, keyed by drive number.
    #[derive(Default)]
    struct FakeDisks {
        present: BTreeMap<u32, (DriveIdentity, ScriptedCounters, ScriptedHealth)>,
        /// How long each health read of the drives added next takes.
        health_delay: Duration,
        /// Whether the drives added next panic on health reads after the probe.
        health_panics: bool,
        /// Drives whose second handle can't be opened.
        without_health_handle: Vec<u32>,
        /// Gate of the drives added next: their reads after the probe block on it.
        health_gate: Option<mpsc::Receiver<()>>,
    }

    impl FakeDisks {
        /// Adds a drive and returns the counter of its health reads.
        fn add(
            &mut self,
            index: u32,
            model: &str,
            counters: &[Option<IoCounters>],
            healths: &[Health],
        ) -> Arc<AtomicU32> {
            let health_reads = Arc::new(AtomicU32::new(0));
            let identity = DriveIdentity {
                model: model.to_owned(),
                firmware: "FW1".to_owned(),
                bus: "SATA",
                size_bytes: 1 << 40,
            };
            let health = ScriptedHealth {
                health: Script::new(healths.iter().copied()),
                health_reads: health_reads.clone(),
                delay: self.health_delay,
                panics_after_probe: self.health_panics,
                blocked_after_probe: self.health_gate.take(),
            };
            let counters = ScriptedCounters { counters: Script::new(counters.iter().copied()) };
            self.present.insert(index, (identity, counters, health));
            health_reads
        }

        /// Makes the health reads of drives added after this take `delay`.
        fn with_health_delay(mut self, delay: Duration) -> Self {
            self.health_delay = delay;
            self
        }

        /// Makes the drives added after this panic on health reads after the
        /// probe.
        fn with_panicking_health(mut self) -> Self {
            self.health_panics = true;
            self
        }

        /// Makes the next drive added block on every health read after the
        /// probe, until the returned sender sends or is dropped.
        fn with_blocked_health(&mut self) -> mpsc::Sender<()> {
            let (release, gate) = mpsc::channel();
            self.health_gate = Some(gate);
            release
        }

        /// Makes drive `index` open without a health handle, as a failed
        /// second `CreateFileW` does.
        fn without_health_handle(&mut self, index: u32) {
            self.without_health_handle.push(index);
        }

        /// The provider for every drive added so far, built at `now`.
        fn provider(&mut self, now: Instant) -> Option<DriveProvider> {
            DriveProvider::new(enumerate_drives(self), now)
        }
    }

    impl DriveOpener for FakeDisks {
        fn open(&mut self, index: u32) -> Option<OpenedDrive> {
            let (identity, counters, health) = self.present.remove(&index)?;
            let health = (!self.without_health_handle.contains(&index))
                .then(|| -> Box<dyn HealthBackend> { Box::new(health) });
            Some(OpenedDrive { identity, counters: Box::new(counters), health })
        }
    }

    fn counters(bytes_read: u64, bytes_written: u64) -> Option<IoCounters> {
        Some(IoCounters { bytes_read, bytes_written })
    }

    fn health(temperature: Option<f64>, life_remaining: Option<f64>) -> Health {
        Health { temperature, life_remaining }
    }

    /// One sample at `now`.
    fn sample(provider: &mut DriveProvider, now: Instant) -> Vec<Option<f64>> {
        let mut out = Vec::new();
        provider.sample_at(now, &mut out);
        out
    }

    /// Waits until the health thread has finished the read it was handed, or
    /// fails after five seconds.
    fn wait_for_health(provider: &DriveProvider) {
        let worker = provider.health.as_ref().expect("(health thread): expected one");
        let started = Instant::now();
        while worker.shared.refreshing.load(Ordering::Acquire) {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "(health thread): expected the read to finish within 5 s | received: still reading"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Waits until the drive behind `reads` has begun `count` health reads
    /// (the probe included), or fails after five seconds.
    fn wait_for_health_reads_started(reads: &AtomicU32, count: u32) {
        let started = Instant::now();
        while reads.load(Ordering::Relaxed) < count {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "(health thread): expected {count} reads started within 5 s | received: {}",
                reads.load(Ordering::Relaxed)
            );
            std::thread::yield_now();
        }
    }

    /// A sample at `now` that asks for health when it is due, then, once the
    /// health thread is done, a second at the same `now` that shows what the
    /// read found. Returns the second.
    fn sample_after_health_read(provider: &mut DriveProvider, now: Instant) -> Vec<Option<f64>> {
        sample(provider, now);
        wait_for_health(provider);
        sample(provider, now)
    }

    // ---- enumeration -------------------------------------------------------

    #[test]
    fn enumeration_finds_drives_across_gaps_in_the_numbering() {
        let mut disks = FakeDisks::default();
        for index in [0, 2, 31, 32] {
            disks.add(index, "Disk", &[None], &[Health::default()]);
        }
        let found: Vec<_> = enumerate_drives(&mut disks).iter().map(|d| d.index).collect();
        assert_eq!(found, [0, 2, 31], "drive 32 is beyond MAX_PHYSICAL_DRIVES");
    }

    #[test]
    fn machine_without_drives_has_no_provider() {
        assert!(FakeDisks::default().provider(Instant::now()).is_none());
    }

    #[test]
    fn drive_that_answers_nothing_gets_no_sensors_and_no_provider() {
        let mut disks = FakeDisks::default();
        disks.add(0, "Mute", &[None], &[Health::default()]);
        assert!(disks.provider(Instant::now()).is_none());
    }

    // ---- provider ----------------------------------------------------------------

    #[test]
    fn sensors_are_keyed_by_physical_drive_number_and_named_by_model() {
        let mut disks = FakeDisks::default();
        disks.add(1, "XrayDisk 1TB SSD", &[counters(0, 0)], &[health(Some(35.0), None)]);
        disks.add(2, "Asgard", &[counters(0, 0)], &[health(Some(40.0), Some(98.0))]);
        let specs = disks.provider(Instant::now()).unwrap().sensors();
        let keys: Vec<_> = specs.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "disk1.read",
                "disk1.write",
                "disk1.temp",
                "disk2.read",
                "disk2.write",
                "disk2.temp",
                "disk2.life"
            ]
        );
        assert_eq!(specs[0].device, "XrayDisk 1TB SSD");
        assert_eq!(specs[0].kind, SensorKind::Throughput);
        assert_eq!(specs[2].kind, SensorKind::Temperature);
        assert_eq!(specs[6].kind, SensorKind::Level);
        assert!(specs.iter().all(|s| s.class == DeviceClass::Storage));
    }

    #[test]
    fn drive_without_counters_still_gets_its_health_sensors() {
        let mut disks = FakeDisks::default();
        disks.add(0, "NoCounters", &[None], &[health(Some(30.0), None)]);
        let mut provider = disks.provider(Instant::now()).unwrap();
        let keys: Vec<_> = provider.sensors().into_iter().map(|s| s.key).collect();
        assert_eq!(keys, ["disk0.temp"]);
        assert_eq!(sample(&mut provider, Instant::now()), [Some(30.0)]);
    }

    #[test]
    fn drives_of_the_same_model_stay_separate_devices() {
        let mut disks = FakeDisks::default();
        disks.add(0, "Same", &[counters(0, 0)], &[Health::default()]);
        disks.add(1, "Same", &[counters(0, 0)], &[Health::default()]);
        let devices: Vec<_> = disks
            .provider(Instant::now())
            .unwrap()
            .sensors()
            .into_iter()
            .map(|s| s.device)
            .collect();
        assert_eq!(devices, ["Same", "Same", "Same (2)", "Same (2)"]);
    }

    #[test]
    fn throughput_has_no_value_on_the_first_sample_then_uses_the_elapsed_time() {
        // The first frame is consumed by the probe.
        let script =
            [counters(0, 0), counters(1_000, 500), counters(5_000, 500), counters(5_000, 2_500)];
        let mut disks = FakeDisks::default();
        disks.add(0, "D", &script, &[Health::default()]);
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();

        assert_eq!(sample(&mut provider, start), [None, None], "no baseline yet");
        assert_eq!(
            sample(&mut provider, start + ONE_SECOND),
            [Some(4_000.0), Some(0.0)],
            "bytes per second over the one second between the reads"
        );
        assert_eq!(
            sample(&mut provider, start + 3 * ONE_SECOND),
            [Some(0.0), Some(1_000.0)],
            "2 000 bytes over 2 s, from the real elapsed time and not an assumed tick"
        );
    }

    #[test]
    fn failed_counter_read_gives_none_for_that_drive_only_and_keeps_the_baseline() {
        let script = [
            counters(0, 0),
            counters(0, 0),
            None, // transient failure
            counters(3_000, 0),
        ];
        let mut disks = FakeDisks::default();
        disks.add(0, "Flaky", &script, &[Health::default()]);
        disks.add(1, "Steady", &[counters(0, 0)], &[Health::default()]);
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();

        assert_eq!(sample(&mut provider, start), [None, None, None, None]);
        assert_eq!(
            sample(&mut provider, start + ONE_SECOND),
            [None, None, Some(0.0), Some(0.0)],
            "the failing drive has no values, the other is unaffected"
        );
        assert_eq!(
            sample(&mut provider, start + 2 * ONE_SECOND),
            [Some(1_500.0), Some(0.0), Some(0.0), Some(0.0)],
            "the baseline from before the failure is used with the full elapsed time"
        );
    }

    #[test]
    fn counter_reset_after_a_disk_restart_gives_none_not_a_negative_rate() {
        let script = [counters(0, 0), counters(9_000, 9_000), counters(100, 100)];
        let mut disks = FakeDisks::default();
        disks.add(0, "Restarted", &script, &[Health::default()]);
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();
        sample(&mut provider, start);
        assert_eq!(sample(&mut provider, start + ONE_SECOND), [None, None]);
    }

    #[test]
    fn health_is_read_once_at_probe_time_and_then_at_most_every_four_and_a_half_seconds() {
        let healths = [
            health(Some(30.0), Some(99.0)),
            health(Some(31.0), Some(98.0)),
            health(Some(32.0), Some(97.0)),
        ];
        let mut disks = FakeDisks::default();
        let reads = disks.add(0, "Warm", &[counters(0, 0)], &healths);
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();
        let health_reads = || reads.load(Ordering::Relaxed);
        assert_eq!(health_reads(), 1, "the probe read");

        // The probe's reading is the first value; no second device command.
        assert_eq!(sample(&mut provider, start)[2..], [Some(30.0), Some(99.0)]);
        assert_eq!(health_reads(), 1);

        assert_eq!(sample(&mut provider, start + 4 * ONE_SECOND)[2..], [Some(30.0), Some(99.0)]);
        assert_eq!(health_reads(), 1, "4 s is under the minimum interval");

        let due = start + Duration::from_millis(4_500);
        assert_eq!(
            sample(&mut provider, due)[2..],
            [Some(30.0), Some(99.0)],
            "the sample that asks for the read still shows the earlier values"
        );
        wait_for_health(&provider);
        assert_eq!(health_reads(), 2);
        assert_eq!(sample(&mut provider, due)[2..], [Some(31.0), Some(98.0)]);

        // The interval counts from the last read, not from the probe.
        assert_eq!(
            sample_after_health_read(&mut provider, start + 8 * ONE_SECOND)[2..],
            [Some(31.0), Some(98.0)]
        );
        assert_eq!(health_reads(), 2);
        assert_eq!(
            sample_after_health_read(&mut provider, start + 9 * ONE_SECOND)[2..],
            [Some(32.0), Some(97.0)]
        );
        assert_eq!(health_reads(), 3);
    }

    #[test]
    fn health_that_stops_being_reported_gives_none() {
        let healths = [health(Some(30.0), None), Health::default()];
        let mut disks = FakeDisks::default();
        disks.add(0, "Sleepy", &[None], &healths);
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();
        assert_eq!(sample(&mut provider, start), [Some(30.0)]);
        assert_eq!(sample_after_health_read(&mut provider, start + 5 * ONE_SECOND), [None]);
    }

    #[test]
    fn a_clock_that_steps_back_does_not_trigger_a_health_read() {
        let mut disks = FakeDisks::default();
        let reads = disks.add(0, "D", &[counters(0, 0)], &[health(Some(30.0), None)]);
        let start = Instant::now() + 10 * ONE_SECOND;
        let mut provider = disks.provider(start).unwrap();
        sample(&mut provider, start - 5 * ONE_SECOND);
        wait_for_health(&provider);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }

    /// Regression for #418: the health read ran inside `sample_at`, so a drive
    /// that took 115 to 271 ms to answer a SMART or NVMe log command delayed
    /// the whole sample. The read here blocks on a gate the test holds, so a
    /// sample that waited for it would not return before the gate opens.
    #[test]
    fn a_slow_health_read_does_not_hold_up_a_sample() {
        let mut disks = FakeDisks::default();
        let release = disks.with_blocked_health();
        let reads = disks.add(
            0,
            "Slow",
            &[counters(0, 0)],
            &[health(Some(30.0), None), health(Some(41.0), None)],
        );
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), 1, "the probe read is made while building");

        let due = start + 5 * ONE_SECOND;
        let asking = sample(&mut provider, due);
        wait_for_health_reads_started(&reads, 2);
        let while_blocked = sample(&mut provider, due);

        // Open the gate before asserting, so a failure doesn't leave the
        // provider's drop waiting for the read.
        release.send(()).expect("(health thread): expected it to be waiting on the gate");
        wait_for_health(&provider);
        let after = sample(&mut provider, due);
        drop(release);
        drop(provider);

        assert_eq!(
            asking[2..],
            [Some(30.0)],
            "(sample that asks for the read): expected the earlier temperature"
        );
        assert_eq!(
            while_blocked[2..],
            [Some(30.0)],
            "(sample while the read is blocked): expected the earlier temperature"
        );
        assert_eq!(after[2..], [Some(41.0)], "(sample after the read): expected the new one");
    }

    /// Regression: a health read that never returns left `refreshing` set, so
    /// no new request was accepted and every drive's temperature and wear
    /// stayed at the last value with nothing to show it. A panic blanked them;
    /// a hang did not.
    #[test]
    fn a_health_read_that_never_returns_blanks_the_values() {
        let mut disks = FakeDisks::default();
        let release = disks.with_blocked_health();
        let reads = disks.add(
            0,
            "Hung",
            &[counters(0, 0)],
            &[health(Some(30.0), Some(90.0)), health(Some(41.0), Some(89.0))],
        );
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();

        let due = start + 5 * ONE_SECOND;
        let first = sample(&mut provider, due);
        wait_for_health_reads_started(&reads, 2);
        let under_bound = sample(&mut provider, due + HEALTH_HUNG_AFTER - ONE_SECOND);
        let over_bound = sample(&mut provider, due + HEALTH_HUNG_AFTER);
        let still_hung_later = sample(&mut provider, due + 10 * HEALTH_HUNG_AFTER);

        // Release the read before asserting, so a failure doesn't leave the
        // provider's drop waiting for it.
        // Dropping the sender also frees the read the last sample asks for.
        release.send(()).expect("(health thread): expected it to be waiting on the gate");
        drop(release);
        wait_for_health(&provider);
        let after_release = sample(&mut provider, due + 10 * HEALTH_HUNG_AFTER);
        drop(provider);

        assert_eq!(first[2..], [Some(30.0), Some(90.0)], "(sample asking for the read)");
        assert_eq!(
            under_bound[2..],
            [Some(30.0), Some(90.0)],
            "(sample while the read is under the bound): expected the earlier values"
        );
        assert_eq!(
            over_bound[2..],
            [None, None],
            "(sample with the read outstanding for {HEALTH_HUNG_AFTER:?}): expected none"
        );
        assert_eq!(still_hung_later[2..], [None, None], "(sample while the read still hangs)");
        assert_eq!(
            after_release[2..],
            [Some(41.0), Some(89.0)],
            "(sample after the read returns): expected the new values"
        );
    }

    /// Regression: a drive whose second handle failed to open was left out
    /// altogether, where it used to show its throughput.
    #[test]
    fn a_drive_whose_health_handle_cannot_open_still_reports_its_counters() {
        let mut disks = FakeDisks::default();
        let reads = disks.add(
            0,
            "One handle",
            &[counters(0, 0), counters(0, 0), counters(1_000, 500)],
            &[health(Some(30.0), Some(90.0))],
        );
        disks.without_health_handle(0);
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();
        let keys: Vec<_> = provider.sensors().into_iter().map(|s| s.key).collect();
        assert_eq!(keys, ["disk0.read", "disk0.write"], "(sensors): expected counters only");
        assert!(provider.health.is_none(), "(health thread): expected none");
        assert_eq!(reads.load(Ordering::Relaxed), 0, "(health reads): expected none");
        sample(&mut provider, start);
        assert_eq!(
            sample(&mut provider, start + ONE_SECOND),
            [Some(1_000.0), Some(500.0)],
            "(sample): expected the throughput"
        );
    }

    /// A read still running when the next is due is not stacked behind it, and
    /// is asked for again on the next sample.
    #[test]
    fn a_health_read_that_is_still_running_is_not_asked_for_again() {
        let delay = Duration::from_millis(300);
        let mut disks = FakeDisks::default().with_health_delay(delay);
        let reads = disks.add(
            0,
            "Slow",
            &[counters(0, 0)],
            &[health(Some(30.0), None), health(Some(41.0), None), health(Some(42.0), None)],
        );
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();

        sample(&mut provider, start + 5 * ONE_SECOND);
        sample(&mut provider, start + 10 * ONE_SECOND);
        wait_for_health(&provider);
        assert_eq!(
            reads.load(Ordering::Relaxed),
            2,
            "(health reads): expected the probe and one, not a second while the first ran"
        );
        assert_eq!(
            sample_after_health_read(&mut provider, start + 11 * ONE_SECOND)[2..],
            [Some(42.0)],
            "(sample after the refused request): expected a read to start on the next sample"
        );
    }

    #[test]
    fn dropping_the_provider_ends_the_health_thread() {
        let mut disks = FakeDisks::default();
        let reads = disks.add(0, "D", &[counters(0, 0)], &[health(Some(30.0), None)]);
        let provider = disks.provider(Instant::now()).unwrap();
        // The thread's source holds the counter's other handle.
        assert_eq!(
            Arc::strong_count(&reads),
            2,
            "(health read counter handles): expected the test's and the thread's"
        );
        drop(provider);
        assert_eq!(
            Arc::strong_count(&reads),
            1,
            "(health read counter handles after the drop): expected only the test's, so the              health thread has ended"
        );
    }

    #[test]
    fn a_drive_with_no_health_sensor_starts_no_thread() {
        let mut disks = FakeDisks::default();
        let reads = disks.add(0, "Counters only", &[counters(0, 0)], &[Health::default()]);
        let provider = disks.provider(Instant::now()).unwrap();
        assert!(provider.health.is_none(), "(health thread): expected none");
        assert_eq!(
            Arc::strong_count(&reads),
            1,
            "(health source): expected it dropped with the probe"
        );
    }

    /// A health read that panics must not leave the last temperature on show
    /// for good.
    #[test]
    fn a_health_thread_that_panics_blanks_the_values() {
        let mut disks = FakeDisks::default().with_panicking_health();
        disks.add(0, "Buggy", &[counters(0, 0)], &[health(Some(30.0), Some(90.0))]);
        let start = Instant::now();
        let mut provider = disks.provider(start).unwrap();
        assert_eq!(sample(&mut provider, start)[2..], [Some(30.0), Some(90.0)]);

        sample(&mut provider, start + 5 * ONE_SECOND);
        let started = Instant::now();
        loop {
            let shown = sample(&mut provider, start + 5 * ONE_SECOND);
            if shown[2..] == [None, None] {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "(values after the health thread panicked): expected none | received: {shown:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
