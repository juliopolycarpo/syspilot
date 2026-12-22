//! ITE IT87xx hardware monitors.
//!
//! The monitor is a flat 8-bit register file behind an index/data pair at
//! `base + 5` / `base + 6`. After writing an index the address port reads
//! back the index it holds; a mismatch means the access did not take, and
//! the value is dropped (the IT8688E does not read the index back, so it is
//! exempt).
//!
//! Chips whose temperature and fan registers sit behind the bank-select
//! register (`0x06`: IT8655E and IT8665E) are detected but not read: reading
//! them correctly means writing that register on every pass, and SysPilot
//! writes no register that is not an index, a bank for a read or an SPD page.

use syspilot_proto::sensor::SensorKind;

use crate::bus::{BusError, SuperIo};

use super::{Channel, MonitorChip};

/// Logical device of the environment controller.
pub const HWM_LOGICAL_DEVICE: u8 = 0x04;
/// Configuration register holding the chip version in its low nibble.
pub const VERSION_REGISTER: u8 = 0x22;

const VENDOR_REGISTER: u8 = 0x58;
/// What the vendor register holds on ITE monitors.
const VENDOR_IDS: [u8; 2] = [0x90, 0x7F];
const CONFIGURATION_REGISTER: u8 = 0x00;
/// Bit that is always set in the configuration register of a live monitor.
const CONFIGURATION_ALIVE: u8 = 0x10;
/// Temperatures 1 to 6. The last three are `0x2C` to `0x2E`, which are also
/// voltage inputs 10 to 12: see [`SHARED_INPUT_SELECT`]. There is no seventh
/// temperature, `0x2F` is voltage input 9.
const TEMPERATURE_REGISTERS: [u8; 6] = [0x29, 0x2A, 0x2B, 0x2C, 0x2D, 0x2E];
/// Inputs 0..8 are `0x20..=0x28`; the rest are scattered.
const VOLTAGE_REGISTERS: [u8; 13] =
    [0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2F, 0x2C, 0x2D, 0x2E];
/// On chips with [`Spec::shared_inputs`], two bits of this register for each
/// of the registers `0x2C`, `0x2D` and `0x2E` (the low pair for `0x2C`) say
/// what the register holds: 0 nothing, 1 a voltage (inputs 10 to 12), 2 or 3 a
/// temperature (4 to 6). The BIOS sets it, so it is read once at discovery.
const SHARED_INPUT_SELECT: u8 = 0x77;
/// Index of the first temperature and of the first voltage whose register is
/// shared: the temperature 4 and the voltage input 10 both live at `0x2C`.
const FIRST_SHARED_TEMPERATURE: usize = 3;
const FIRST_SHARED_VOLTAGE: usize = 10;
const SHARED_INPUTS: usize = 3;
const TACHOMETER: [u8; 6] = [0x0D, 0x0E, 0x0F, 0x80, 0x82, 0x4C];
const TACHOMETER_EXTENDED: [u8; 6] = [0x18, 0x19, 0x1A, 0x81, 0x83, 0x4D];
/// IT8625E and IT8665E keep the sixth tachometer elsewhere.
const TACHOMETER_ALT_SIXTH: (u8, u8) = (0x93, 0x94);
const FAN_16_BIT_REGISTER: u8 = 0x0C;
const FAN_16_BIT_REGISTER_IT8665E: u8 = 0x0B;
const FAN_DIVISOR_REGISTER: u8 = 0x0B;
/// Bit of [`FAN_DIVISOR_REGISTER`] that makes fan 3 divide by 8 instead of 2.
const FAN_THREE_DIVIDES_BY_EIGHT: u8 = 0x40;
const DUTY_CONTROL: [u8; 6] = [0x15, 0x16, 0x17, 0x7F, 0xA7, 0xAF];
const DUTY_CONTROL_ALT: [u8; 6] = [0x15, 0x16, 0x17, 0x1E, 0x1F, 0x92];
const DUTY_EXTENDED: [u8; 6] = [0x63, 0x6B, 0x73, 0x7B, 0xA3, 0xAB];
/// Fan tachometer constant.
const FAN_COUNTS_PER_MINUTE: f64 = 1.35e6;
/// A voltage register at full scale is clipped.
const VOLTAGE_CLIPPED: u8 = 0xFF;
/// Voltage inputs the Linux `it87` driver doubles (`in_scaled`) because the
/// chip feeds them through an internal 2:1 divider. Input 7 is the standby
/// rail and input 8 the battery, on every chip with a scaled converter.
const STANDBY_AND_BATTERY_INPUTS: u16 = (1 << 7) | (1 << 8);
/// Input 9 is AVCC on a chip with the AVCC3 feature (`has_avcc3`), always
/// behind the divider.
const AVCC3_INPUT: u16 = 1 << 9;
/// Input 3 is AVCC only when [`PIN_SELECT_REGISTER`] says the pin carries it.
const AVCC_VIN3_INPUT: u16 = 1 << 3;
/// Logical device of the GPIO block, which holds [`PIN_SELECT_REGISTER`].
pub const GPIO_LOGICAL_DEVICE: u8 = 0x07;
/// Super I/O configuration register "pin selection 2" (`IT87_SIO_PINX2_REG`).
pub const PIN_SELECT_REGISTER: u8 = 0x2C;
/// Bit of [`PIN_SELECT_REGISTER`] that routes AVCC to a voltage input: input 9
/// on the IT8686E, input 3 on the other chips that have the bit.
const PIN_SELECT_AVCC: u8 = 0x01;

/// The chips this module knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Chip {
    It8613E,
    It8620E,
    It8625E,
    It8628E,
    It8631E,
    It8638E,
    It8655E,
    It8665E,
    It8686E,
    It8688E,
    It8689E,
    It8696E,
    It8705F,
    It8712F,
    It8716F,
    It8718F,
    It8720F,
    It8721F,
    It8726F,
    It8728F,
    It8771E,
    It8772E,
    It8790E,
    It8792E,
    It87952E,
}

/// What distinguishes the chips: how many inputs they have and how the
/// duty registers work.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Spec {
    /// Voltage inputs that are always there: inputs 0 to `voltages - 1`.
    voltages: usize,
    temperatures: usize,
    fans: usize,
    controls: usize,
    /// Duty is read from an 8-bit extended register, not the 7-bit field of
    /// the control register.
    extended_duty: bool,
    /// Volts per count.
    gain: f64,
    /// IT8625E and IT8665E move the sixth duty and tachometer registers.
    alternate_sixth: bool,
    /// Registers `0x2C` to `0x2E` hold a temperature or a voltage as
    /// [`SHARED_INPUT_SELECT`] says. Chips with temperatures 4 to 6 and without
    /// this read all three as temperatures (IT8655E and IT8665E).
    shared_inputs: bool,
    /// Bit `n` is set when voltage input `n` sits behind a divider inside the
    /// chip, so a count is half the rail and the input reads double.
    doubled_inputs: u16,
}

impl Spec {
    /// How many voltage inputs the chip can show: the fixed ones, which
    /// `voltages` counts, and on a chip with shared inputs also inputs 10 to
    /// 12, which [`SHARED_INPUT_SELECT`] adds when the firmware configures them.
    const fn voltage_slots(&self) -> usize {
        if self.shared_inputs { FIRST_SHARED_VOLTAGE + SHARED_INPUTS } else { self.voltages }
    }
}

const fn spec(
    voltages: usize,
    temperatures: usize,
    fans: usize,
    controls: usize,
    extended_duty: bool,
    gain: f64,
) -> Spec {
    Spec {
        voltages,
        temperatures,
        fans,
        controls,
        extended_duty,
        gain,
        alternate_sixth: false,
        shared_inputs: false,
        doubled_inputs: 0,
    }
}

impl Chip {
    /// Every known chip.
    pub const ALL: [Chip; 25] = [
        Chip::It8613E,
        Chip::It8620E,
        Chip::It8625E,
        Chip::It8628E,
        Chip::It8631E,
        Chip::It8638E,
        Chip::It8655E,
        Chip::It8665E,
        Chip::It8686E,
        Chip::It8688E,
        Chip::It8689E,
        Chip::It8696E,
        Chip::It8705F,
        Chip::It8712F,
        Chip::It8716F,
        Chip::It8718F,
        Chip::It8720F,
        Chip::It8721F,
        Chip::It8726F,
        Chip::It8728F,
        Chip::It8771E,
        Chip::It8772E,
        Chip::It8790E,
        Chip::It8792E,
        Chip::It87952E,
    ];

    /// The marketing name.
    pub fn name(self) -> &'static str {
        match self {
            Self::It8613E => "IT8613E",
            Self::It8620E => "IT8620E",
            Self::It8625E => "IT8625E",
            Self::It8628E => "IT8628E",
            Self::It8631E => "IT8631E",
            Self::It8638E => "IT8638E",
            Self::It8655E => "IT8655E",
            Self::It8665E => "IT8665E",
            Self::It8686E => "IT8686E",
            Self::It8688E => "IT8688E",
            Self::It8689E => "IT8689E",
            Self::It8696E => "IT8696E",
            Self::It8705F => "IT8705F",
            Self::It8712F => "IT8712F",
            Self::It8716F => "IT8716F",
            Self::It8718F => "IT8718F",
            Self::It8720F => "IT8720F",
            Self::It8721F => "IT8721F",
            Self::It8726F => "IT8726F",
            Self::It8728F => "IT8728F",
            Self::It8771E => "IT8771E",
            Self::It8772E => "IT8772E",
            Self::It8790E => "IT8790E",
            Self::It8792E => "IT8792E",
            Self::It87952E => "IT87952E",
        }
    }

    /// Whether reading the chip needs the bank-select register written.
    pub fn needs_bank_select(self) -> bool {
        matches!(self, Self::It8655E | Self::It8665E)
    }

    fn spec(self) -> Spec {
        self.spec_with(false)
    }

    /// The spec of the chip when [`PIN_SELECT_REGISTER`] does (`avcc_routed`)
    /// or does not route AVCC to a voltage input. Without it the IT8686E has no
    /// input 9: both Linux drivers skip it.
    fn spec_with(self, avcc_routed: bool) -> Spec {
        let mut spec = self.base_spec();
        if self == Self::It8686E && !avcc_routed {
            spec.voltages = 9;
        }
        Spec { doubled_inputs: self.doubled_inputs(avcc_routed), ..spec }
    }

    /// Whether detection has to read [`PIN_SELECT_REGISTER`]: the chips for
    /// which mainline `it87_find` marks input 3 as AVCC (`internal |= BIT(0)`)
    /// when its bit 0 is set, and whose converter the driver scales. The IT8620E
    /// and IT8628E have a branch of their own; the IT8721F, IT8728F, IT8771E,
    /// IT8772E, IT8792E and IT87952E fall to the shared branch, which reads
    /// the same register of the same GPIO device. On the IT8686E the bit says
    /// that input 9 is AVCC, in both Linux drivers. Left out: the chips without
    /// that bit in mainline (IT8613E and IT8689E read no such register), the
    /// IT8790E (unscaled here, its gain is disputed) and the out-of-tree-only
    /// chips, which nobody has checked against a board.
    pub fn reads_avcc_pin_select(self) -> bool {
        matches!(
            self,
            Self::It8620E
                | Self::It8628E
                | Self::It8686E
                | Self::It8721F
                | Self::It8728F
                | Self::It8771E
                | Self::It8772E
                | Self::It8792E
                | Self::It87952E
        )
    }

    /// Whether the chip has the AVCC3 feature: input 9 is AVCC behind the
    /// divider. Mainline `it87` sets `FEAT_AVCC3` on the IT8603E, IT8613E,
    /// IT8622E, IT8686E and IT8689E, of which this module knows three. The
    /// IT8686E has the input only when [`PIN_SELECT_REGISTER`] says so.
    fn has_avcc3(self) -> bool {
        matches!(self, Self::It8613E | Self::It8686E | Self::It8689E)
    }

    /// The inputs that read double, as a bit set (see [`Spec::doubled_inputs`]).
    fn doubled_inputs(self, avcc_routed: bool) -> u16 {
        if !self.has_internal_rails() {
            return 0;
        }
        let mut inputs = STANDBY_AND_BATTERY_INPUTS;
        if self.has_avcc3() {
            inputs |= AVCC3_INPUT;
        }
        if avcc_routed && self.reads_avcc_pin_select() && self != Self::It8686E {
            inputs |= AVCC_VIN3_INPUT;
        }
        inputs
    }

    /// Whether inputs 7 and 8 read half their rail. The Linux `it87` driver
    /// doubles them for every chip with a 12, 10.9 or 11 mV converter. Mainline
    /// has no IT8625E, IT8655E, IT8665E, IT8688E or IT8696E, so for those
    /// the out-of-tree driver alone backs it. The older 16 mV chips stay
    /// unscaled, and so do the IT8631E and IT8638E (in neither driver) and the
    /// IT8790E, whose own gain the drivers dispute.
    fn has_internal_rails(self) -> bool {
        matches!(
            self,
            Self::It8613E
                | Self::It8620E
                | Self::It8625E
                | Self::It8628E
                | Self::It8655E
                | Self::It8665E
                | Self::It8686E
                | Self::It8688E
                | Self::It8689E
                | Self::It8696E
                | Self::It8721F
                | Self::It8728F
                | Self::It8771E
                | Self::It8772E
                | Self::It8792E
                | Self::It87952E
        )
    }

    fn base_spec(self) -> Spec {
        match self {
            // Both Linux drivers know three temperatures of the IT8613E; the
            // fourth that LibreHardwareMonitor reads is not confirmed.
            Self::It8613E => spec(10, 3, 5, 4, true, 0.011),
            Self::It8620E => Spec { shared_inputs: true, ..spec(9, 6, 5, 5, true, 0.012) },
            Self::It8625E => Spec { alternate_sixth: true, ..spec(7, 3, 6, 6, true, 0.011) },
            Self::It8628E => Spec { shared_inputs: true, ..spec(10, 6, 6, 6, true, 0.012) },
            Self::It8631E | Self::It8638E => spec(9, 2, 2, 2, true, 0.012),
            Self::It8655E => spec(9, 6, 3, 3, true, 0.0109),
            Self::It8665E => Spec { alternate_sixth: true, ..spec(9, 6, 6, 6, true, 0.0109) },
            // Neither Linux driver has a seventh temperature: the "7" of the
            // IT8686E is its number of selectable temperature sources.
            Self::It8686E => Spec { shared_inputs: true, ..spec(10, 6, 6, 5, true, 0.012) },
            Self::It8688E => Spec { shared_inputs: true, ..spec(10, 6, 6, 5, true, 0.012) },
            Self::It8689E | Self::It8696E => {
                Spec { shared_inputs: true, ..spec(10, 6, 6, 6, true, 0.012) }
            }
            Self::It8705F => spec(9, 3, 3, 3, false, 0.016),
            Self::It8721F | Self::It8728F | Self::It8772E => spec(9, 3, 5, 3, true, 0.012),
            Self::It8771E => spec(9, 3, 5, 3, false, 0.012),
            Self::It8792E | Self::It87952E => spec(9, 3, 3, 3, true, 0.011),
            Self::It8712F
            | Self::It8716F
            | Self::It8718F
            | Self::It8720F
            | Self::It8726F
            | Self::It8790E => spec(9, 3, 5, 3, false, 0.016),
        }
    }

    /// Whether the chip's index register does not read back what was
    /// written, which disables the read-back check.
    fn index_is_not_readable(self) -> bool {
        self == Self::It8688E
    }

    /// The duty control registers of the chip.
    fn duty_registers(self) -> &'static [u8] {
        match self {
            Self::It8665E | Self::It8625E => &DUTY_CONTROL_ALT,
            Self::It8792E => &DUTY_CONTROL[..3],
            _ => &DUTY_CONTROL,
        }
    }
}

/// The chip behind the 16-bit ID in configuration registers `0x20`/`0x21`.
pub fn identify(id: u16) -> Option<Chip> {
    Some(match id {
        0x8613 => Chip::It8613E,
        0x8620 => Chip::It8620E,
        0x8625 => Chip::It8625E,
        0x8628 => Chip::It8628E,
        0x8631 => Chip::It8631E,
        0x8638 => Chip::It8638E,
        0x8655 => Chip::It8655E,
        0x8665 => Chip::It8665E,
        0x8686 => Chip::It8686E,
        0x8688 => Chip::It8688E,
        0x8689 => Chip::It8689E,
        0x8696 => Chip::It8696E,
        0x8705 => Chip::It8705F,
        0x8712 => Chip::It8712F,
        0x8716 => Chip::It8716F,
        0x8718 => Chip::It8718F,
        0x8720 => Chip::It8720F,
        0x8721 => Chip::It8721F,
        0x8726 => Chip::It8726F,
        0x8728 => Chip::It8728F,
        0x8771 => Chip::It8771E,
        0x8772 => Chip::It8772E,
        0x8790 => Chip::It8790E,
        // These two carry the ID of the family member they extend.
        0x8733 => Chip::It8792E,
        0x8695 => Chip::It87952E,
        _ => return None,
    })
}

/// Whether the value of [`PIN_SELECT_REGISTER`] routes AVCC to a voltage input.
pub fn avcc_is_routed(pin_select: u8) -> bool {
    pin_select & PIN_SELECT_AVCC != 0
}

/// Reads one monitor register. `None` when the address port did not read
/// back the index (the access did not take).
fn read_checked(
    io: &mut dyn SuperIo,
    base: u16,
    chip: Chip,
    register: u8,
) -> Result<Option<u8>, BusError> {
    io.hwm_set_index(base, register)?;
    let value = io.hwm_read_data(base)?;
    let accepted = chip.index_is_not_readable() || io.hwm_read_index(base)? == register;
    Ok(accepted.then_some(value))
}

/// Whether the monitor behind `base` is a live ITE monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// Vendor ID and configuration register are as expected.
    Verified,
    /// Not an ITE monitor, or not alive; the text names the value found.
    Rejected(String),
}

/// Checks the vendor ID (`0x58`) and that the configuration register's
/// "alive" bit is set. The IT8655E and IT8665E do not set that bit.
pub fn verify(io: &mut dyn SuperIo, base: u16, chip: Chip) -> Result<Verification, BusError> {
    let Some(vendor) = read_checked(io, base, chip, VENDOR_REGISTER)? else {
        return Ok(Verification::Rejected(
            "(it87xx): expected the address port to read back the vendor index | received: a \
             different index"
                .to_owned(),
        ));
    };
    if !VENDOR_IDS.contains(&vendor) {
        return Ok(Verification::Rejected(format!(
            "(it87xx): expected vendor id 0x90 or 0x7f | received: {vendor:#04x}"
        )));
    }
    let exempt = matches!(chip, Chip::It8655E | Chip::It8665E);
    let configuration = read_checked(io, base, chip, CONFIGURATION_REGISTER)?;
    match configuration {
        Some(value) if value & CONFIGURATION_ALIVE != 0 || exempt => Ok(Verification::Verified),
        Some(value) => Ok(Verification::Rejected(format!(
            "(it87xx): expected configuration register bit 4 set | received: {value:#04x}"
        ))),
        None => Ok(Verification::Rejected(
            "(it87xx): expected the address port to read back the configuration index | \
             received: a different index"
                .to_owned(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Temperature(usize),
    Voltage(usize),
    Fan(usize),
    Duty(usize),
}

struct Snapshot {
    temperatures: Vec<Option<f64>>,
    voltages: Vec<Option<f64>>,
    fans: Vec<Option<f64>>,
    duty: Vec<Option<f64>>,
}

/// Which channels a pass reads: every one the chip has while discovering,
/// the declared ones afterwards. A channel that is not wanted costs no
/// register read, and its entry of the [`Snapshot`] is `None`.
#[derive(Debug, Clone)]
struct Wanted {
    temperatures: Vec<bool>,
    voltages: Vec<bool>,
    fans: Vec<bool>,
    duty: Vec<bool>,
}

impl Wanted {
    fn none(spec: &Spec) -> Self {
        Self {
            temperatures: vec![false; spec.temperatures],
            voltages: vec![false; spec.voltage_slots()],
            fans: vec![false; spec.fans],
            duty: vec![false; spec.controls],
        }
    }

    fn everything(spec: &Spec) -> Self {
        Self {
            temperatures: vec![true; spec.temperatures],
            voltages: (0..spec.voltage_slots()).map(|index| index < spec.voltages).collect(),
            fans: vec![true; spec.fans],
            duty: vec![true; spec.controls],
        }
    }

    fn declared(spec: &Spec, declared: &[Source]) -> Self {
        let mut wanted = Self::none(spec);
        for &source in declared {
            let flag = match source {
                Source::Temperature(index) => wanted.temperatures.get_mut(index),
                Source::Voltage(index) => wanted.voltages.get_mut(index),
                Source::Fan(index) => wanted.fans.get_mut(index),
                Source::Duty(index) => wanted.duty.get_mut(index),
            };
            if let Some(flag) = flag {
                *flag = true;
            }
        }
        wanted
    }
}

/// A detected ITE chip.
#[derive(Debug)]
pub struct It87xx {
    chip: Chip,
    base: u16,
    spec: Spec,
    /// Whether the tachometers are 16 bit. Early IT8705F and IT8712F
    /// revisions have 8-bit counters with a divisor.
    sixteen_bit_fans: bool,
    /// Fan inputs that are not enabled for 16-bit counting.
    fans_disabled: Vec<bool>,
    /// [`SHARED_INPUT_SELECT`] as discovery read it; `None` until then, and
    /// when the read did not take, which leaves the shared registers unread.
    shared_select: Option<u8>,
    declared: Vec<Source>,
    wanted: Wanted,
}

/// What a register shared by a temperature and a voltage holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SharedInput {
    Nothing,
    Voltage,
    Temperature,
}

impl It87xx {
    /// A reader for `chip` of chip `version` (the low nibble of
    /// configuration register `0x22`) whose monitor ports start at `base`.
    pub fn new(chip: Chip, version: u8, base: u16) -> Self {
        let spec = chip.spec();
        let sixteen_bit_fans =
            (chip != Chip::It8705F || version >= 3) && (chip != Chip::It8712F || version >= 8);
        let mut reader = Self {
            chip,
            base,
            spec,
            sixteen_bit_fans,
            fans_disabled: vec![false; spec.fans],
            shared_select: None,
            declared: Vec::new(),
            wanted: Wanted::none(&spec),
        };
        reader.wanted = reader.everything_present();
        reader
    }

    /// Tells the reader what detection read from [`PIN_SELECT_REGISTER`]:
    /// whether bit 0 routes AVCC to a voltage input, which then reads double.
    /// It counts only on the chips [`Chip::reads_avcc_pin_select`] names.
    #[must_use]
    pub fn with_avcc_routed(mut self, avcc_routed: bool) -> Self {
        self.spec = self.chip.spec_with(avcc_routed);
        self.wanted = self.everything_present();
        self
    }

    fn read_register(&self, io: &mut dyn SuperIo, register: u8) -> Result<Option<u8>, BusError> {
        read_checked(io, self.base, self.chip, register)
    }

    /// Reads [`SHARED_INPUT_SELECT`] on a chip that has it.
    fn read_shared_select(&mut self, io: &mut dyn SuperIo) -> Result<(), BusError> {
        if self.spec.shared_inputs {
            self.shared_select = self.read_register(io, SHARED_INPUT_SELECT)?;
        }
        Ok(())
    }

    /// What the `slot`th of the registers `0x2C` to `0x2E` holds.
    fn shared_input(&self, slot: usize) -> SharedInput {
        match self.shared_select.map(|select| (select >> (2 * slot)) & 0b11) {
            Some(1) => SharedInput::Voltage,
            Some(2 | 3) => SharedInput::Temperature,
            _ => SharedInput::Nothing,
        }
    }

    /// Every channel the chip has: all of them, except that a shared register
    /// counts only for what the BIOS configured it to hold.
    fn everything_present(&self) -> Wanted {
        let mut present = Wanted::everything(&self.spec);
        if self.spec.shared_inputs {
            for slot in 0..SHARED_INPUTS {
                let input = self.shared_input(slot);
                if let Some(flag) = present.temperatures.get_mut(FIRST_SHARED_TEMPERATURE + slot) {
                    *flag = input == SharedInput::Temperature;
                }
                if let Some(flag) = present.voltages.get_mut(FIRST_SHARED_VOLTAGE + slot) {
                    *flag = input == SharedInput::Voltage;
                }
            }
        }
        present
    }

    /// Which fan inputs count with 16 bits: inputs 4 and 5 and (on bigger
    /// chips) 6 have an enable bit.
    fn read_fan_enables(&mut self, io: &mut dyn SuperIo) -> Result<(), BusError> {
        self.fans_disabled = vec![false; self.spec.fans];
        if !self.sixteen_bit_fans {
            return Ok(());
        }
        let Some(modes) = self.read_register(io, FAN_16_BIT_REGISTER)? else { return Ok(()) };
        if self.spec.fans >= 5 {
            self.fans_disabled[3] = modes & (1 << 4) == 0;
            self.fans_disabled[4] = modes & (1 << 5) == 0;
        }
        if self.spec.fans >= 6 {
            self.fans_disabled[5] = if self.chip == Chip::It8665E {
                match self.read_register(io, FAN_16_BIT_REGISTER_IT8665E)? {
                    Some(alternate) => alternate & (1 << 3) == 0,
                    None => false,
                }
            } else {
                modes & (1 << 2) == 0
            };
        }
        Ok(())
    }

    /// Volts for the count read from voltage input `index`.
    fn volts(&self, index: usize, raw: u8) -> f64 {
        let doubled = index < u16::BITS as usize && self.spec.doubled_inputs & (1 << index) != 0;
        let divider = if doubled { 2.0 } else { 1.0 };
        f64::from(raw) * self.spec.gain * divider
    }

    fn read_voltages(&self, io: &mut dyn SuperIo) -> Result<Vec<Option<f64>>, BusError> {
        let mut values = Vec::with_capacity(self.spec.voltage_slots());
        for (index, &register) in VOLTAGE_REGISTERS[..self.spec.voltage_slots()].iter().enumerate()
        {
            if !self.wanted.voltages[index] {
                values.push(None);
                continue;
            }
            values.push(
                self.read_register(io, register)?
                    .filter(|&raw| raw != 0 && raw != VOLTAGE_CLIPPED)
                    .map(|raw| self.volts(index, raw)),
            );
        }
        Ok(values)
    }

    fn read_temperatures(&self, io: &mut dyn SuperIo) -> Result<Vec<Option<f64>>, BusError> {
        let mut values = Vec::with_capacity(self.spec.temperatures);
        for index in 0..self.spec.temperatures {
            if !self.wanted.temperatures[index] {
                values.push(None);
                continue;
            }
            let register = TEMPERATURE_REGISTERS[index];
            // 0 and 127 and above are "no sensor"; negative values do not occur.
            values.push(
                self.read_register(io, register)?
                    .map(|raw| raw as i8)
                    .filter(|&degrees| degrees > 0 && degrees < i8::MAX)
                    .map(f64::from),
            );
        }
        Ok(values)
    }

    fn read_fans(&self, io: &mut dyn SuperIo) -> Result<Vec<Option<f64>>, BusError> {
        let mut values = Vec::with_capacity(self.spec.fans);
        // The divisor register serves fans 1 and 2 of one pass: read it once,
        // when the first 8-bit fan needs it.
        let mut divisors = None;
        for index in 0..self.spec.fans {
            if self.fans_disabled[index] || !self.wanted.fans[index] {
                values.push(None);
                continue;
            }
            values.push(if self.sixteen_bit_fans {
                self.read_fan_16_bit(io, index)?
            } else {
                self.read_fan_8_bit(io, index, &mut divisors)?
            });
        }
        Ok(values)
    }

    fn read_fan_16_bit(&self, io: &mut dyn SuperIo, index: usize) -> Result<Option<f64>, BusError> {
        let (low_register, high_register) = if self.spec.alternate_sixth && index == 5 {
            TACHOMETER_ALT_SIXTH
        } else {
            (TACHOMETER[index], TACHOMETER_EXTENDED[index])
        };
        let Some(low) = self.read_register(io, low_register)? else { return Ok(None) };
        let Some(high) = self.read_register(io, high_register)? else { return Ok(None) };
        let count = u32::from(low) | (u32::from(high) << 8);
        Ok(if count > 0x3F {
            // 0xFFFF is the counter's overflow: stopped or absent.
            Some(if count < 0xFFFF { FAN_COUNTS_PER_MINUTE / f64::from(count * 2) } else { 0.0 })
        } else {
            None
        })
    }

    /// `divisors` is the divisor register as this pass read it, `None` until
    /// a read took: one that did not is tried again for the next fan.
    fn read_fan_8_bit(
        &self,
        io: &mut dyn SuperIo,
        index: usize,
        divisors: &mut Option<u8>,
    ) -> Result<Option<f64>, BusError> {
        let Some(count) = self.read_register(io, TACHOMETER[index])? else { return Ok(None) };
        // Fans 1 and 2 have a programmable divisor, three bits each. Fan 3
        // divides by 2, or by 8 when bit 6 is set (Linux's `it87` has
        // `fan_div[2] = (reg & 0x40) ? 3 : 1`, a divisor of 2^3 or 2^1).
        // Any other fan divides by 2.
        if divisors.is_none() {
            *divisors = self.read_register(io, FAN_DIVISOR_REGISTER)?;
        }
        let Some(divisors) = *divisors else { return Ok(None) };
        let divisor = match index {
            0 | 1 => 1u32 << ((divisors >> (3 * index)) & 0x7),
            2 if divisors & FAN_THREE_DIVIDES_BY_EIGHT != 0 => 8,
            _ => 2,
        };
        Ok(match count {
            0 => None,
            0xFF => Some(0.0),
            count => Some(FAN_COUNTS_PER_MINUTE / f64::from(u32::from(count) * divisor)),
        })
    }

    fn read_duty(&self, io: &mut dyn SuperIo) -> Result<Vec<Option<f64>>, BusError> {
        let registers = self.chip.duty_registers();
        let mut values = Vec::with_capacity(self.spec.controls);
        for index in 0..self.spec.controls {
            if !self.wanted.duty[index] {
                values.push(None);
                continue;
            }
            let Some(control) = self.read_register(io, registers[index])? else {
                values.push(None);
                continue;
            };
            // Bit 7 set: the chip's automatic mode owns the output and the
            // register does not hold the duty.
            if control & 0x80 != 0 {
                values.push(None);
            } else if self.spec.extended_duty {
                values.push(
                    self.read_register(io, DUTY_EXTENDED[index])?
                        .map(|raw| (f64::from(raw) * 100.0 / 255.0).round()),
                );
            } else {
                values.push(Some((f64::from(control & 0x7F) * 100.0 / 127.0).round()));
            }
        }
        Ok(values)
    }

    fn snapshot(&self, io: &mut dyn SuperIo) -> Result<Snapshot, BusError> {
        Ok(Snapshot {
            temperatures: self.read_temperatures(io)?,
            voltages: self.read_voltages(io)?,
            fans: self.read_fans(io)?,
            duty: self.read_duty(io)?,
        })
    }

    fn value_of(snapshot: &Snapshot, source: Source) -> Option<f64> {
        match source {
            Source::Temperature(index) => snapshot.temperatures.get(index).copied().flatten(),
            Source::Voltage(index) => snapshot.voltages.get(index).copied().flatten(),
            Source::Fan(index) => snapshot.fans.get(index).copied().flatten(),
            Source::Duty(index) => snapshot.duty.get(index).copied().flatten(),
        }
    }
}

impl MonitorChip for It87xx {
    fn name(&self) -> String {
        self.chip.name().to_owned()
    }

    fn discover(&mut self, io: &mut dyn SuperIo) -> Result<Vec<Channel>, BusError> {
        self.read_fan_enables(io)?;
        self.read_shared_select(io)?;
        // Discovery reads every channel the chip has; only later passes are
        // narrowed to what it declared.
        self.wanted = self.everything_present();
        let snapshot = self.snapshot(io)?;
        let mut declared = Vec::new();
        let mut channels = Vec::new();
        for (index, value) in snapshot.temperatures.iter().enumerate() {
            if value.is_some() {
                declared.push(Source::Temperature(index));
                channels.push(Channel::new(
                    format!("board.temp.temp{}", index + 1),
                    format!("Temperature {}", index + 1),
                    SensorKind::Temperature,
                ));
            }
        }
        for (index, value) in snapshot.voltages.iter().enumerate() {
            if value.is_some() {
                declared.push(Source::Voltage(index));
                channels.push(Channel::new(
                    format!("board.vin{index}"),
                    format!("VIN{index}"),
                    SensorKind::Voltage,
                ));
            }
        }
        for (index, value) in snapshot.fans.iter().enumerate() {
            if value.is_some() {
                declared.push(Source::Fan(index));
                channels.push(Channel::new(
                    format!("board.fan{}", index + 1),
                    format!("Fan {}", index + 1),
                    SensorKind::Fan,
                ));
            }
        }
        for (index, value) in snapshot.duty.iter().enumerate() {
            if value.is_some() {
                declared.push(Source::Duty(index));
                channels.push(Channel::new(
                    format!("board.pwm{}", index + 1),
                    format!("Fan {} duty", index + 1),
                    SensorKind::Duty,
                ));
            }
        }
        self.wanted = Wanted::declared(&self.spec, &declared);
        self.declared = declared;
        Ok(channels)
    }

    fn read(&mut self, io: &mut dyn SuperIo) -> Result<Vec<Option<f64>>, BusError> {
        let snapshot = self.snapshot(io)?;
        Ok(self.declared.iter().map(|&source| Self::value_of(&snapshot, source)).collect())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::bus::replay::{ReplaySuperIo, SuperIoWrite, superio_hwm_key};
    use crate::bus::{Fixture, SuperIoSlot, Unlock};

    const BASE: u16 = 0x0290;

    fn replay(registers: &[(u8, u8)]) -> ReplaySuperIo {
        let mut fixture = Fixture::new();
        for &(register, value) in registers {
            fixture.set(superio_hwm_key(SuperIoSlot::Primary, 0, register), u64::from(value));
        }
        let mut io = ReplaySuperIo::new(fixture);
        io.select_slot(SuperIoSlot::Primary).unwrap();
        io.enter_config_mode(Unlock::Ite).unwrap();
        io.discover_io_ranges().unwrap();
        io.exit_config_mode(Unlock::Ite).unwrap();
        io
    }

    /// A chip whose address port does not read back the index it was given,
    /// as a stuck bus would behave.
    struct StaleIndexSuperIo(ReplaySuperIo);

    /// A chip whose address port reads back wrong the first time `register`
    /// is selected, as when something else moved the port in between, and
    /// right from then on.
    struct StaleOnceSuperIo {
        io: ReplaySuperIo,
        register: u8,
        selected: u8,
        was_stale: bool,
    }

    impl SuperIo for StaleOnceSuperIo {
        fn select_slot(&mut self, slot: SuperIoSlot) -> Result<(), BusError> {
            self.io.select_slot(slot)
        }
        fn enter_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
            self.io.enter_config_mode(unlock)
        }
        fn exit_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
            self.io.exit_config_mode(unlock)
        }
        fn select_logical_device(&mut self, device: u8) -> Result<(), BusError> {
            self.io.select_logical_device(device)
        }
        fn config_read(&mut self, register: u8) -> Result<u8, BusError> {
            self.io.config_read(register)
        }
        fn discover_io_ranges(&mut self) -> Result<(), BusError> {
            self.io.discover_io_ranges()
        }
        fn hwm_set_index(&mut self, base: u16, index: u8) -> Result<(), BusError> {
            self.selected = index;
            self.io.hwm_set_index(base, index)
        }
        fn hwm_write_bank(&mut self, base: u16, bank: u8) -> Result<(), BusError> {
            self.io.hwm_write_bank(base, bank)
        }
        fn hwm_read_index(&mut self, base: u16) -> Result<u8, BusError> {
            if self.selected == self.register && !self.was_stale {
                self.was_stale = true;
                return Ok(0xFF);
            }
            self.io.hwm_read_index(base)
        }
        fn hwm_read_data(&mut self, base: u16) -> Result<u8, BusError> {
            self.io.hwm_read_data(base)
        }
    }

    impl SuperIo for StaleIndexSuperIo {
        fn select_slot(&mut self, slot: SuperIoSlot) -> Result<(), BusError> {
            self.0.select_slot(slot)
        }
        fn enter_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
            self.0.enter_config_mode(unlock)
        }
        fn exit_config_mode(&mut self, unlock: Unlock) -> Result<(), BusError> {
            self.0.exit_config_mode(unlock)
        }
        fn select_logical_device(&mut self, device: u8) -> Result<(), BusError> {
            self.0.select_logical_device(device)
        }
        fn config_read(&mut self, register: u8) -> Result<u8, BusError> {
            self.0.config_read(register)
        }
        fn discover_io_ranges(&mut self) -> Result<(), BusError> {
            self.0.discover_io_ranges()
        }
        fn hwm_set_index(&mut self, base: u16, index: u8) -> Result<(), BusError> {
            self.0.hwm_set_index(base, index)
        }
        fn hwm_write_bank(&mut self, base: u16, bank: u8) -> Result<(), BusError> {
            self.0.hwm_write_bank(base, bank)
        }
        fn hwm_read_index(&mut self, _base: u16) -> Result<u8, BusError> {
            Ok(0xFF)
        }
        fn hwm_read_data(&mut self, base: u16) -> Result<u8, BusError> {
            self.0.hwm_read_data(base)
        }
    }

    /// All-zero registers for a chip with `spec`, overlaid with `overrides`.
    fn registers(overrides: &[(u8, u8)]) -> Vec<(u8, u8)> {
        let mut all: Vec<(u8, u8)> = (0..=0xFFu8).map(|register| (register, 0)).collect();
        for &(register, value) in overrides {
            all[usize::from(register)].1 = value;
        }
        all
    }

    #[test]
    fn identify_maps_the_published_ids() {
        assert_eq!(identify(0x8686), Some(Chip::It8686E));
        assert_eq!(identify(0x8733), Some(Chip::It8792E));
        assert_eq!(identify(0x8695), Some(Chip::It87952E));
        assert_eq!(identify(0x8790), Some(Chip::It8790E));
        assert_eq!(identify(0x0000), None);
        assert_eq!(identify(0xFFFF), None);
        assert_eq!(identify(0x8883), None, "the ID a bugged IT8792E reports");
    }

    #[test]
    fn every_chip_has_one_id_and_one_name() {
        let ids: Vec<u16> =
            (0..=0xFFFFu32).map(|id| id as u16).filter(|id| identify(*id).is_some()).collect();
        assert_eq!(ids.len(), Chip::ALL.len());
        let chips: BTreeSet<_> = ids.iter().map(|id| identify(*id).unwrap().name()).collect();
        assert_eq!(chips.len(), Chip::ALL.len(), "names are unique");
        assert!(Chip::ALL.iter().all(|chip| ids.iter().any(|id| identify(*id) == Some(*chip))));
    }

    #[test]
    fn only_the_two_banked_chips_are_refused() {
        let refused: Vec<_> =
            Chip::ALL.iter().filter(|c| c.needs_bank_select()).map(|c| c.name()).collect();
        assert_eq!(refused, ["IT8655E", "IT8665E"]);
    }

    #[test]
    fn channel_counts_follow_the_chip() {
        let counts = |chip: Chip| {
            let spec = chip.spec();
            (spec.voltages, spec.temperatures, spec.fans, spec.controls)
        };
        assert_eq!(counts(Chip::It8613E), (10, 3, 5, 4));
        assert_eq!(counts(Chip::It8620E), (9, 6, 5, 5));
        assert_eq!(counts(Chip::It8686E), (9, 6, 6, 5), "(IT8686E without AVCC on input 9)");
        assert_eq!(counts(Chip::It8688E), (10, 6, 6, 5));
        assert_eq!(counts(Chip::It8792E), (9, 3, 3, 3));
        assert_eq!(counts(Chip::It8712F), (9, 3, 5, 3));
        for chip in Chip::ALL {
            let spec = chip.spec();
            assert!(spec.voltages <= VOLTAGE_REGISTERS.len(), "{}", chip.name());
            assert!(spec.fans <= TACHOMETER.len() && spec.controls <= DUTY_CONTROL.len());
            assert!(chip.duty_registers().len() >= spec.controls, "{}", chip.name());
        }
    }

    #[test]
    fn the_voltage_gain_follows_the_chip_generation() {
        assert_eq!(Chip::It8686E.spec().gain, 0.012);
        assert_eq!(Chip::It8625E.spec().gain, 0.011);
        assert_eq!(Chip::It8665E.spec().gain, 0.0109);
        assert_eq!(Chip::It8712F.spec().gain, 0.016);
    }

    /// Volts per count for each chip, from the `FEAT_12MV_ADC`,
    /// `FEAT_10_9MV_ADC` and `FEAT_11MV_ADC` bits of the Linux `it87` drivers
    /// (`adc_lsb`), and whether inputs 7 and 8 are doubled (`in_scaled`).
    /// Mainline has no IT8625E, IT8655E, IT8665E, IT8688E or IT8696E:
    /// for those the out-of-tree driver alone backs the row. Chips the drivers
    /// dispute or lack are noted on their rows.
    const GAIN_AND_DIVIDER: [(Chip, f64, bool); 25] = [
        // Mainline L525 and out-of-tree L831: FEAT_11MV_ADC. LibreHardwareMonitor
        // says 12 mV, which is what this chip had before.
        (Chip::It8613E, 0.011, true),
        (Chip::It8620E, 0.012, true),
        (Chip::It8625E, 0.011, true),
        (Chip::It8628E, 0.012, true),
        // In neither Linux driver: LibreHardwareMonitor's 12 mV, nothing doubled.
        (Chip::It8631E, 0.012, false),
        (Chip::It8638E, 0.012, false),
        (Chip::It8655E, 0.0109, true),
        (Chip::It8665E, 0.0109, true),
        (Chip::It8686E, 0.012, true),
        (Chip::It8688E, 0.012, true),
        (Chip::It8689E, 0.012, true),
        (Chip::It8696E, 0.012, true),
        // No scaling feature: 16 mV, nothing doubled. The IT8726F is an IT8716F.
        (Chip::It8705F, 0.016, false),
        (Chip::It8712F, 0.016, false),
        (Chip::It8716F, 0.016, false),
        (Chip::It8718F, 0.016, false),
        (Chip::It8720F, 0.016, false),
        (Chip::It8726F, 0.016, false),
        (Chip::It8721F, 0.012, true),
        (Chip::It8728F, 0.012, true),
        (Chip::It8771E, 0.012, true),
        (Chip::It8772E, 0.012, true),
        // The drivers disagree (mainline 12 mV, out-of-tree 10.9 mV) and neither
        // says 16 mV; left as it was, with nothing doubled, until one is measured.
        (Chip::It8790E, 0.016, false),
        // Mainline 10.9 mV, out-of-tree 11 mV; the code follows the second.
        (Chip::It8792E, 0.011, true),
        (Chip::It87952E, 0.011, true),
    ];

    /// The chips of this module that mainline `it87` gives `FEAT_AVCC3`
    /// (the IT8603E, IT8613E, IT8622E and IT8689E) whatever the pin selection
    /// says: input 9 is AVCC behind the divider, and `it87_find` marks it
    /// internal. The IT8686E follows its pin selection, see
    /// `vin9_of_the_it8686e_follows_the_avcc_pin_select_bit`.
    const AVCC3_CHIPS: [Chip; 2] = [Chip::It8613E, Chip::It8689E];

    #[test]
    fn the_table_of_gains_names_every_chip_once() {
        let named: Vec<Chip> = GAIN_AND_DIVIDER.iter().map(|&(chip, ..)| chip).collect();
        for chip in Chip::ALL {
            assert_eq!(
                named.iter().filter(|&&listed| listed == chip).count(),
                1,
                "(gain table): expected {} once | received: {named:?}",
                chip.name()
            );
        }
    }

    /// Regression: the IT8613E read 12 mV a count where both Linux drivers
    /// give it 11 mV, so every voltage on it was 9% high.
    #[test]
    fn each_chip_scales_a_count_by_its_converter_step() {
        for (chip, gain, _) in GAIN_AND_DIVIDER {
            assert_eq!(chip.spec().gain, gain, "(gain of {}): expected {gain}", chip.name());
        }
    }

    /// Regression: inputs 7 (standby rail) and 8 (battery) read half their
    /// rail, because the chip's converter tops out near 3 V and the 3.3 V rails
    /// reach it through an internal 2:1 divider. The Linux driver doubles
    /// them (`in_scaled`); this code published 1.6 V for a 3.3 V battery. A
    /// fixed count of 137 on each of inputs 3, 7, 8 and 9 gives the expected
    /// volts per chip: input 3 stays as the converter reports it here (see
    /// `the_avcc_pin_select_bit_doubles_voltage_input_3`) and input 9 is
    /// doubled only on the chips in `AVCC3_CHIPS`.
    #[test]
    fn the_standby_rail_and_the_battery_read_twice_the_converter_count() {
        for (chip_kind, gain, doubled) in GAIN_AND_DIVIDER {
            let chip = It87xx::new(chip_kind, 0, BASE);
            let avcc3 = if AVCC3_CHIPS.contains(&chip_kind) { 2.0 * gain } else { gain } * 137.0;
            let mut io = replay(&registers(&[(0x23, 137), (0x27, 137), (0x28, 137), (0x2F, 137)]));
            let volts = chip.read_voltages(&mut io).unwrap();
            let rail = if doubled { 2.0 * gain } else { gain } * 137.0;
            let expected = |index: usize, volts_here: f64| -> Option<f64> {
                (index < chip.spec.voltages).then_some(volts_here)
            };
            for (index, want) in [
                (3, expected(3, gain * 137.0)),
                (7, expected(7, rail)),
                (8, expected(8, rail)),
                (9, expected(9, avcc3)),
            ] {
                let got = volts.get(index).copied().flatten();
                assert!(
                    match (got, want) {
                        (Some(got), Some(want)) => (got - want).abs() < 1e-9,
                        (None, None) => true,
                        _ => false,
                    },
                    "({} input {index}): expected {want:?} V | received: {got:?} V",
                    chip_kind.name()
                );
            }
        }
    }

    /// Regression: VIN9 (register `0x2F`) is AVCC behind the divider on the
    /// chips with `FEAT_AVCC3`, and it showed half of its 3.3 V rail. 150
    /// counts of the IT8613E's 11 mV is 1.65 V at the converter, 3.30 V at the
    /// rail.
    #[test]
    fn vin9_reads_twice_its_count_on_the_chips_with_an_avcc3_input() {
        for chip_kind in AVCC3_CHIPS {
            let mut chip = It87xx::new(chip_kind, 0, BASE);
            let mut io = replay(&registers(&[(SHARED_INPUT_SELECT, 0), (0x2F, 0x96)]));
            let channels = chip.discover(&mut io).unwrap();
            let values = chip.read(&mut io).unwrap();
            let vin9 = channels
                .iter()
                .position(|channel| channel.key == "board.vin9")
                .and_then(|position| values[position])
                .unwrap_or(f64::NAN);
            let gain = chip_kind.spec().gain;
            assert!(
                (vin9 - 150.0 * gain * 2.0).abs() < 1e-9,
                "({} VIN9 at 150 counts): expected {} V | received: {vin9} V",
                chip_kind.name(),
                150.0 * gain * 2.0
            );
        }
        let it8613e = It87xx::new(Chip::It8613E, 0, BASE);
        let mut io = replay(&registers(&[(0x2F, 0x96)]));
        let volts = it8613e.read_voltages(&mut io).unwrap();
        assert!(
            volts[9].is_some_and(|volts| (volts - 3.30).abs() < 1e-9),
            "(IT8613E VIN9 at 0x96): expected 3.30 V | received: {:?}",
            volts[9]
        );
    }

    /// Only the out-of-tree driver gives the IT8688E `FEAT_AVCC3`, so its VIN9
    /// stays as the converter reports it (#408).
    #[test]
    fn vin9_is_not_doubled_on_a_chip_without_the_avcc3_feature() {
        let chip = It87xx::new(Chip::It8688E, 0, BASE);
        let mut io = replay(&registers(&[(SHARED_INPUT_SELECT, 0), (0x2F, 100)]));
        let volts = chip.read_voltages(&mut io).unwrap();
        assert!(
            volts[9].is_some_and(|volts| (volts - 1.2).abs() < 1e-9),
            "(IT8688E VIN9 at 100 counts): expected 1.2 V | received: {:?}",
            volts[9]
        );
    }

    /// Regression test for #408: VIN9 of an IT8686E showed half of AVCC, and
    /// was shown on a board that doesn't route AVCC there. VIN3 is never AVCC on
    /// this chip.
    #[test]
    fn vin9_of_the_it8686e_follows_the_avcc_pin_select_bit() {
        for (avcc_routed, expected) in [(true, Some(3.3)), (false, None)] {
            let mut chip = It87xx::new(Chip::It8686E, 0, BASE).with_avcc_routed(avcc_routed);
            let mut io = replay(&registers(&[(SHARED_INPUT_SELECT, 0), (0x23, 100), (0x2F, 0x89)]));
            let channels = chip.discover(&mut io).unwrap();
            let values = chip.read(&mut io).unwrap();
            let volts = |key: &str| {
                let position = channels.iter().position(|channel| channel.key == key)?;
                values[position].map(|volts| (volts * 10.0).round() / 10.0)
            };
            assert_eq!(volts("board.vin9"), expected, "(IT8686E VIN9, AVCC bit {avcc_routed})");
            assert_eq!(volts("board.vin3"), Some(1.2), "(IT8686E VIN3, AVCC bit {avcc_routed})");
        }
    }

    /// The chips whose own branch of mainline `it87_find` reads the bit for input 3.
    const AVCC_PIN_SELECT_OWN_BRANCH: [Chip; 2] = [Chip::It8620E, Chip::It8628E];
    /// The scaled chips that fall to the shared branch of `it87_find`, which
    /// reads the same register of the same GPIO device.
    const AVCC_PIN_SELECT_SHARED_BRANCH: [Chip; 6] =
        [Chip::It8721F, Chip::It8728F, Chip::It8771E, Chip::It8772E, Chip::It8792E, Chip::It87952E];

    fn vin3_at_100_counts(chip_kind: Chip, avcc_routed: bool) -> f64 {
        let chip = It87xx::new(chip_kind, 0, BASE).with_avcc_routed(avcc_routed);
        let mut io = replay(&registers(&[(0x23, 100)]));
        chip.read_voltages(&mut io).unwrap()[3].unwrap_or(f64::NAN)
    }

    /// Voltage input 3 reads double only when the pin-selection bit says AVCC
    /// is on it, on every chip whose `it87_find` marks it. Regression: the
    /// shared-branch chips showed half of the rail.
    #[test]
    fn the_avcc_pin_select_bit_doubles_voltage_input_3() {
        for (group, chips) in [
            ("own branch", AVCC_PIN_SELECT_OWN_BRANCH.as_slice()),
            ("shared branch", AVCC_PIN_SELECT_SHARED_BRANCH.as_slice()),
        ] {
            for &chip_kind in chips {
                let gain = chip_kind.spec().gain;
                let (with_bit, without_bit) =
                    (vin3_at_100_counts(chip_kind, true), vin3_at_100_counts(chip_kind, false));
                assert!(
                    (with_bit - 100.0 * gain * 2.0).abs() < 1e-9,
                    "({} VIN3, {group}, AVCC bit set): expected {} V | received: {with_bit} V",
                    chip_kind.name(),
                    100.0 * gain * 2.0
                );
                assert!(
                    (without_bit - 100.0 * gain).abs() < 1e-9,
                    "({} VIN3, {group}, AVCC bit clear): expected {} V | received: {without_bit} V",
                    chip_kind.name(),
                    100.0 * gain
                );
            }
        }
    }

    /// Input 3 keeps the converter's reading on a chip whose meaning of the bit
    /// is not checked here, and on the IT8686E, where the bit is about input 9.
    #[test]
    fn the_avcc_pin_select_bit_leaves_input_3_alone_on_the_other_chips() {
        for chip_kind in Chip::ALL {
            if chip_kind.reads_avcc_pin_select() && chip_kind != Chip::It8686E {
                continue;
            }
            let gain = chip_kind.spec().gain;
            let received = vin3_at_100_counts(chip_kind, true);
            assert!(
                (received - 100.0 * gain).abs() < 1e-9,
                "({} VIN3 told AVCC is on it): expected {} V, the bit is not about input 3 there | \
                 received: {received} V",
                chip_kind.name(),
                100.0 * gain
            );
        }
    }

    #[test]
    fn the_pin_select_bit_is_bit_zero() {
        assert!(avcc_is_routed(0x01));
        assert!(avcc_is_routed(0xFF));
        assert!(!avcc_is_routed(0x00));
        assert!(!avcc_is_routed(0xFE));
    }

    #[test]
    fn only_the_chips_whose_bit_mainline_reads_are_asked_for_the_pin_selection() {
        let reading: Vec<_> =
            Chip::ALL.iter().filter(|c| c.reads_avcc_pin_select()).map(|c| c.name()).collect();
        assert_eq!(
            reading,
            [
                "IT8620E", "IT8628E", "IT8686E", "IT8721F", "IT8728F", "IT8771E", "IT8772E",
                "IT8792E", "IT87952E"
            ]
        );
        let listed: Vec<Chip> = AVCC_PIN_SELECT_OWN_BRANCH
            .iter()
            .chain(&AVCC_PIN_SELECT_SHARED_BRANCH)
            .chain(&[Chip::It8686E])
            .copied()
            .collect();
        assert!(
            Chip::ALL.iter().all(|chip| chip.reads_avcc_pin_select() == listed.contains(chip)),
            "(pin-select chips): expected the two input 3 lists and the IT8686E to match the chips read | \
             received: {listed:?}"
        );
    }

    #[test]
    fn a_live_monitor_verifies() {
        let mut io = replay(&registers(&[(0x58, 0x90), (0x00, 0x1B)]));
        assert_eq!(verify(&mut io, BASE, Chip::It8686E), Ok(Verification::Verified));
        let mut io = replay(&registers(&[(0x58, 0x7F), (0x00, 0x10)]));
        assert_eq!(verify(&mut io, BASE, Chip::It8686E), Ok(Verification::Verified));
    }

    #[test]
    fn a_foreign_vendor_id_is_rejected_with_the_value_found() {
        let mut io = replay(&registers(&[(0x58, 0x23), (0x00, 0x1B)]));
        let Ok(Verification::Rejected(reason)) = verify(&mut io, BASE, Chip::It8686E) else {
            panic!("expected a rejection");
        };
        assert_eq!(reason, "(it87xx): expected vendor id 0x90 or 0x7f | received: 0x23");
    }

    #[test]
    fn a_monitor_without_the_alive_bit_is_rejected_unless_the_chip_is_exempt() {
        let dead = registers(&[(0x58, 0x90), (0x00, 0x00)]);
        let mut io = replay(&dead);
        let Ok(Verification::Rejected(reason)) = verify(&mut io, BASE, Chip::It8686E) else {
            panic!("expected a rejection");
        };
        assert!(reason.contains("bit 4 set | received: 0x00"), "{reason}");
        let mut io = replay(&dead);
        assert_eq!(verify(&mut io, BASE, Chip::It8665E), Ok(Verification::Verified));
        let mut io = replay(&dead);
        assert_eq!(verify(&mut io, BASE, Chip::It8655E), Ok(Verification::Verified));
    }

    #[test]
    fn an_index_that_does_not_read_back_fails_verification() {
        let mut io = StaleIndexSuperIo(replay(&registers(&[(0x58, 0x90), (0x00, 0x1B)])));
        let Ok(Verification::Rejected(reason)) = verify(&mut io, BASE, Chip::It8686E) else {
            panic!("expected a rejection");
        };
        assert!(reason.contains("read back the vendor index"), "{reason}");
    }

    #[test]
    fn the_it8688e_is_exempt_from_the_index_read_back() {
        let mut io = StaleIndexSuperIo(replay(&registers(&[(0x58, 0x90), (0x00, 0x1B)])));
        assert_eq!(verify(&mut io, BASE, Chip::It8688E), Ok(Verification::Verified));
    }

    #[test]
    fn temperatures_need_a_value_between_1_and_126() {
        let mut chip = It87xx::new(Chip::It8686E, 0, BASE);
        let mut io = replay(&registers(&[
            // Registers 0x2C to 0x2E all configured as temperatures.
            (SHARED_INPUT_SELECT, 0b10_10_10),
            (0x29, 40),
            (0x2A, 0),
            (0x2B, 127),
            (0x2C, 0x80),
            (0x2D, 126),
            (0x2E, 1),
            // Voltage input 9, not a seventh temperature.
            (0x2F, 50),
        ]));
        chip.read_shared_select(&mut io).unwrap();
        chip.wanted = chip.everything_present();
        let temperatures = chip.read_temperatures(&mut io).unwrap();
        assert_eq!(
            temperatures,
            [Some(40.0), None, None, None, Some(126.0), Some(1.0)],
            "0, 127 and negative values are not readings"
        );
    }

    /// The readings of every temperature and of voltage inputs 9 to 12 a
    /// discovered `chip` reports, by key, from a discovery and a later pass.
    fn temperature_and_shared_voltage_readings(
        chip: &mut It87xx,
        io: &mut ReplaySuperIo,
    ) -> Vec<(String, Option<f64>)> {
        let channels = chip.discover(io).unwrap();
        let values = chip.read(io).unwrap();
        assert_eq!(channels.len(), values.len(), "(channels and values of one pass)");
        channels
            .into_iter()
            .zip(values)
            .filter(|(channel, _)| {
                channel.key.starts_with("board.temp.")
                    || ["board.vin9", "board.vin10", "board.vin11", "board.vin12"]
                        .contains(&channel.key.as_str())
            })
            .map(|(channel, value)| (channel.key, value))
            .collect()
    }

    /// Regression: registers `0x2C` to `0x2E` were published as temperatures 4
    /// to 6 whatever they held, so a voltage byte of 100 on an IT8688E showed
    /// as 100 degrees. Every register here holds a different byte, so a
    /// reader that takes the wrong register or the wrong kind shows.
    #[test]
    fn registers_2c_to_2e_hold_what_the_shared_input_select_says() {
        // Field of 0x2C varies; 0x2D is a voltage (no temperature 5) and 0x2E
        // a temperature (temperature 6).
        let with_slot_zero = |slot_zero: u8| {
            registers(&[
                (SHARED_INPUT_SELECT, (0b10 << 4) | (0b01 << 2) | slot_zero),
                (0x29, 41),
                (0x2A, 42),
                (0x2B, 43),
                (0x2C, 61),
                (0x2D, 62),
                (0x2E, 63),
                (0x2F, 64),
            ])
        };
        let twelve_millivolts = |counts: f64| counts * 0.012;
        let temperatures = |keys: &[(&str, f64)]| -> Vec<(String, Option<f64>)> {
            keys.iter().map(|&(key, value)| (key.to_owned(), Some(value))).collect()
        };
        for (slot_zero, expected) in [
            (
                0b00,
                temperatures(&[
                    ("board.temp.temp1", 41.0),
                    ("board.temp.temp2", 42.0),
                    ("board.temp.temp3", 43.0),
                    ("board.temp.temp6", 63.0),
                    ("board.vin9", twelve_millivolts(64.0)),
                    ("board.vin11", twelve_millivolts(62.0)),
                ]),
            ),
            (
                0b01,
                temperatures(&[
                    ("board.temp.temp1", 41.0),
                    ("board.temp.temp2", 42.0),
                    ("board.temp.temp3", 43.0),
                    ("board.temp.temp6", 63.0),
                    ("board.vin9", twelve_millivolts(64.0)),
                    ("board.vin10", twelve_millivolts(61.0)),
                    ("board.vin11", twelve_millivolts(62.0)),
                ]),
            ),
            (
                0b10,
                temperatures(&[
                    ("board.temp.temp1", 41.0),
                    ("board.temp.temp2", 42.0),
                    ("board.temp.temp3", 43.0),
                    ("board.temp.temp4", 61.0),
                    ("board.temp.temp6", 63.0),
                    ("board.vin9", twelve_millivolts(64.0)),
                    ("board.vin11", twelve_millivolts(62.0)),
                ]),
            ),
        ] {
            let mut chip = It87xx::new(Chip::It8688E, 0, BASE);
            let mut io = replay(&with_slot_zero(slot_zero));
            // Temperatures come before voltages in the declared order.
            let got = temperature_and_shared_voltage_readings(&mut chip, &mut io);
            assert_eq!(
                got, expected,
                "(IT8688E, select field of register 0x2C = {slot_zero:#04b}): expected the \
                 registers the select register names | received: {got:?}"
            );
        }
    }

    /// Regression: the IT8686E declared a seventh temperature at `0x2F`,
    /// which is voltage input 9, and read `0x2C` to `0x2E` as temperatures
    /// while the BIOS had them off.
    #[test]
    fn a_voltage_byte_is_not_published_as_a_temperature() {
        let mut chip = It87xx::new(Chip::It8686E, 0, BASE).with_avcc_routed(true);
        // Nothing selected for 0x2C to 0x2E; each of 0x2C to 0x2F holds 100.
        let mut io = replay(&registers(&[
            (SHARED_INPUT_SELECT, 0),
            (0x2C, 100),
            (0x2D, 100),
            (0x2E, 100),
            (0x2F, 100),
        ]));
        let got = temperature_and_shared_voltage_readings(&mut chip, &mut io);
        assert_eq!(
            got,
            [("board.vin9".to_owned(), Some(100.0 * 0.012 * 2.0))],
            "(IT8686E with registers 0x2C to 0x2F at 100): expected only voltage input 9 | \
             received: {got:?}"
        );
        // Even with all three registers configured as temperatures, 0x2F is
        // not one of them.
        let mut chip = It87xx::new(Chip::It8686E, 0, BASE).with_avcc_routed(true);
        let mut io = replay(&registers(&[(SHARED_INPUT_SELECT, 0b10_10_10), (0x2F, 100)]));
        let keys: Vec<String> = temperature_and_shared_voltage_readings(&mut chip, &mut io)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(keys, ["board.vin9"], "(IT8686E, 0x2F at 100): expected no seventh temperature");
    }

    /// A chip the Linux drivers give three temperatures has no fourth, and
    /// the register of a would-be fourth is not read as one.
    #[test]
    fn a_chip_with_three_temperatures_reads_nothing_at_0x2c() {
        let mut chip = It87xx::new(Chip::It8613E, 0, BASE);
        let mut io = replay(&registers(&[(0x29, 41), (0x2C, 50)]));
        let got = temperature_and_shared_voltage_readings(&mut chip, &mut io);
        assert_eq!(
            got,
            [("board.temp.temp1".to_owned(), Some(41.0))],
            "(IT8613E with 0x2C at 50): expected temperature 1 only"
        );
    }

    /// The chips whose registers `0x2C` to `0x2E` follow [`SHARED_INPUT_SELECT`]
    /// (`FEAT_SIX_TEMP` in both Linux drivers).
    const SHARED_INPUT_CHIPS: [Chip; 6] =
        [Chip::It8620E, Chip::It8628E, Chip::It8686E, Chip::It8688E, Chip::It8689E, Chip::It8696E];

    /// Regression: voltage inputs 10 to 12 were published only when the
    /// chip's voltage count reached them (10 or 11), so a register the
    /// firmware set to voltage (field 1) showed as neither a voltage nor a
    /// temperature. Every value of the two-bit field on each of the three
    /// registers, on each chip with a select register, including one that
    /// declared 10 voltages (IT8686E) and one that declared 11 (IT8688E).
    #[test]
    fn each_value_of_each_select_field_publishes_one_kind_or_none() {
        for chip_kind in SHARED_INPUT_CHIPS {
            let gain = chip_kind.spec().gain;
            for slot in 0..SHARED_INPUTS {
                for field in 0..=3u8 {
                    let raw = 61 + slot as u8;
                    let mut chip = It87xx::new(chip_kind, 0, BASE);
                    let mut io = replay(&registers(&[
                        (SHARED_INPUT_SELECT, field << (2 * slot)),
                        (TEMPERATURE_REGISTERS[FIRST_SHARED_TEMPERATURE + slot], raw),
                    ]));
                    let got = temperature_and_shared_voltage_readings(&mut chip, &mut io);
                    let expected: Vec<(String, Option<f64>)> = match field {
                        0 => vec![],
                        1 => vec![(format!("board.vin{}", 10 + slot), Some(f64::from(raw) * gain))],
                        _ => vec![(format!("board.temp.temp{}", 4 + slot), Some(f64::from(raw)))],
                    };
                    assert_eq!(
                        got,
                        expected,
                        "({} register {:#04x}, select field {field:#04b}): expected {} | \
                         received: {got:?}",
                        chip_kind.name(),
                        TEMPERATURE_REGISTERS[FIRST_SHARED_TEMPERATURE + slot],
                        ["nothing", "a voltage", "a temperature", "a temperature"]
                            [usize::from(field)],
                    );
                }
            }
        }
    }

    #[test]
    fn voltage_inputs_10_to_12_have_a_key_and_a_label() {
        let mut chip = It87xx::new(Chip::It8688E, 0, BASE);
        let mut io = replay(&registers(&[
            (SHARED_INPUT_SELECT, 0b01_01_01),
            (0x2C, 61),
            (0x2D, 62),
            (0x2E, 63),
        ]));
        let channels = chip.discover(&mut io).unwrap();
        let named: Vec<(&str, &str)> = channels
            .iter()
            .filter(|channel| channel.kind == SensorKind::Voltage)
            .map(|channel| (channel.key.as_str(), channel.label.as_str()))
            .collect();
        assert_eq!(
            named,
            [("board.vin10", "VIN10"), ("board.vin11", "VIN11"), ("board.vin12", "VIN12")]
        );
    }

    /// The inputs the select register doesn't govern are as they were: a
    /// chip declares exactly its own fixed voltages and temperatures when the
    /// select register says nothing.
    #[test]
    fn inputs_outside_the_select_register_keep_their_keys() {
        let keys = |chip_kind: Chip| {
            let mut chip = It87xx::new(chip_kind, 0, BASE);
            let mut all = vec![(SHARED_INPUT_SELECT, 0)];
            all.extend((0x20..=0x2F).map(|register| (register, 50)));
            let mut io = replay(&registers(&all));
            let channels = chip.discover(&mut io).unwrap();
            channels
                .into_iter()
                .map(|channel| channel.key)
                .filter(|key| key.starts_with("board.temp.") || key.starts_with("board.vin"))
                .collect::<Vec<_>>()
        };
        let vins = |count: usize| (0..count).map(|n| format!("board.vin{n}")).collect::<Vec<_>>();
        let temps = |count: usize| (1..=count).map(|n| format!("board.temp.temp{n}"));
        let expect = |temperatures: usize, voltages: Vec<String>| -> Vec<String> {
            temps(temperatures).chain(voltages).collect()
        };
        assert_eq!(keys(Chip::It8686E), expect(3, vins(9)), "(IT8686E without AVCC on input 9)");
        assert_eq!(keys(Chip::It8688E), expect(3, vins(10)));
        assert_eq!(keys(Chip::It8628E), expect(3, vins(10)));
        assert_eq!(keys(Chip::It8620E), expect(3, vins(9)), "(IT8620E has no input 9)");
    }

    /// A read of the select register that did not take leaves the three
    /// registers unread: neither a voltage nor a temperature is published.
    #[test]
    fn a_select_register_read_that_did_not_take_publishes_neither_kind() {
        let mut chip = It87xx::new(Chip::It8686E, 0, BASE);
        let mut io = StaleOnceSuperIo {
            io: replay(&registers(&[
                (SHARED_INPUT_SELECT, 0b10_01_10),
                (0x29, 41),
                (0x2C, 61),
                (0x2D, 62),
                (0x2E, 63),
            ])),
            register: SHARED_INPUT_SELECT,
            selected: 0,
            was_stale: false,
        };
        let channels = chip.discover(&mut io).unwrap();
        let keys: Vec<&str> = channels.iter().map(|channel| channel.key.as_str()).collect();
        assert!(
            keys.contains(&"board.temp.temp1")
                && !keys.iter().any(|key| {
                    ["board.temp.temp4", "board.temp.temp5", "board.temp.temp6"].contains(key)
                        || ["board.vin10", "board.vin11", "board.vin12"].contains(key)
                }),
            "(IT8686E, select register read stale): expected temperature 1 and none of 4 to 6 or \
             voltages 10 to 12 | received: {keys:?}"
        );
    }

    /// The out-of-tree driver gives the IT8655E and IT8665E temperatures 4 to
    /// 6 without reading `0x77` (`it87.c` at the `has_six_temp` probe), and
    /// they have no voltage inputs 10 to 12.
    #[test]
    fn the_it8655e_and_it8665e_read_registers_2c_to_2e_as_temperatures_without_the_select() {
        for chip_kind in [Chip::It8655E, Chip::It8665E] {
            let mut chip = It87xx::new(chip_kind, 0, BASE);
            let mut io = replay(&registers(&[(0x2C, 61), (0x2D, 62), (0x2E, 63)]));
            let log = io.write_log();
            log.lock().unwrap().clear();
            let got = temperature_and_shared_voltage_readings(&mut chip, &mut io);
            assert_eq!(
                got,
                [
                    ("board.temp.temp4".to_owned(), Some(61.0)),
                    ("board.temp.temp5".to_owned(), Some(62.0)),
                    ("board.temp.temp6".to_owned(), Some(63.0)),
                ],
                "({}, select register 0): expected temperatures 4 to 6",
                chip_kind.name()
            );
            let selected = log.lock().unwrap().iter().any(|write| {
                matches!(write, SuperIoWrite::HwmIndex { index, .. } if *index == SHARED_INPUT_SELECT)
            });
            assert!(!selected, "({}): expected register 0x77 never to be read", chip_kind.name());
        }
    }

    #[test]
    fn a_temperature_register_is_a_voltage_register_only_where_the_chip_shares_inputs() {
        for chip in Chip::ALL {
            let spec = chip.spec();
            assert!(spec.temperatures <= TEMPERATURE_REGISTERS.len(), "{}", chip.name());
            let temperature_registers = &TEMPERATURE_REGISTERS[..spec.temperatures];
            let voltage_registers = &VOLTAGE_REGISTERS[..spec.voltage_slots()];
            let overlap: Vec<u8> = temperature_registers
                .iter()
                .copied()
                .filter(|register| voltage_registers.contains(register))
                .collect();
            assert!(
                overlap.is_empty() || spec.shared_inputs,
                "({}): expected no register read as a temperature and a voltage without a \
                 select register | received: {overlap:02x?}",
                chip.name()
            );
        }
    }

    #[test]
    fn voltages_scale_by_the_chip_gain_and_drop_zero_and_clipped() {
        let chip = It87xx::new(Chip::It8688E, 0, BASE);
        let mut io = replay(&registers(&[(0x20, 100), (0x21, 0), (0x22, 0xFF), (0x2F, 255 - 1)]));
        let volts = chip.read_voltages(&mut io).unwrap();
        assert_eq!(volts.len(), 13, "(voltage slots): inputs 10 to 12 exist on this chip");
        assert!(volts[10..].iter().all(Option::is_none), "(inputs 10 to 12 not selected)");
        assert!((volts[0].unwrap() - 1.2).abs() < 1e-9);
        assert_eq!(volts[1], None);
        assert_eq!(volts[2], None);
        // Input 9 is register 0x2F, not 0x29.
        assert!((volts[9].unwrap() - 254.0 * 0.012).abs() < 1e-9);
    }

    #[test]
    fn sixteen_bit_fans_convert_the_count_and_flag_overflow_and_tiny_counts() {
        let chip = It87xx::new(Chip::It8686E, 0, BASE);
        let mut io = replay(&registers(&[
            // fan 1: count 0x0258 = 600 -> 1.35e6 / 1200 = 1125 rpm
            (0x0D, 0x58),
            (0x18, 0x02),
            // fan 2: overflow
            (0x0E, 0xFF),
            (0x19, 0xFF),
            // fan 3: count 0x3F, too small to be a tachometer value
            (0x0F, 0x3F),
            (0x1A, 0x00),
            // fan 4: count 0x40, the smallest valid
            (0x80, 0x40),
            (0x81, 0x00),
        ]));
        let fans = chip.read_fans(&mut io).unwrap();
        assert_eq!(fans[0], Some(1125.0));
        assert_eq!(fans[1], Some(0.0));
        assert_eq!(fans[2], None);
        assert_eq!(fans[3], Some(1_350_000.0 / 128.0));
    }

    #[test]
    fn fans_four_to_six_are_skipped_unless_enabled_for_16_bit_counting() {
        let mut chip = It87xx::new(Chip::It8686E, 0, BASE);
        // Bits 4 and 5 enable fans 4 and 5; bit 2 enables fan 6.
        let mut io = replay(&registers(&[(0x0C, 0b0011_0000)]));
        chip.read_fan_enables(&mut io).unwrap();
        assert_eq!(chip.fans_disabled, [false, false, false, false, false, true]);
        let mut io = replay(&registers(&[(0x0C, 0b0000_0100)]));
        chip.read_fan_enables(&mut io).unwrap();
        assert_eq!(chip.fans_disabled, [false, false, false, true, true, false]);
    }

    #[test]
    fn the_it8665e_reads_its_sixth_fan_enable_elsewhere() {
        let mut chip = It87xx::new(Chip::It8665E, 0, BASE);
        let mut io = replay(&registers(&[(0x0C, 0b0011_0100), (0x0B, 0b0000_1000)]));
        chip.read_fan_enables(&mut io).unwrap();
        assert!(!chip.fans_disabled[5], "bit 3 of 0x0B enables it");
        let mut io = replay(&registers(&[(0x0C, 0b0011_0100), (0x0B, 0b0000_0000)]));
        chip.read_fan_enables(&mut io).unwrap();
        assert!(chip.fans_disabled[5]);
    }

    #[test]
    fn the_alternate_sixth_tachometer_is_used_on_the_it8625e() {
        let chip = It87xx::new(Chip::It8625E, 0, BASE);
        let mut io = replay(&registers(&[(0x93, 0x58), (0x94, 0x02), (0x4C, 0x11), (0x4D, 0x11)]));
        assert_eq!(chip.read_fan_16_bit(&mut io, 5), Ok(Some(1125.0)));
    }

    #[test]
    fn eight_bit_fans_use_the_divisor_of_fans_one_and_two() {
        // IT8705F below version 3: 8-bit counters. Divisor register 0x0B:
        // fan 1 field 2 -> /4, fan 2 field 0 -> /1.
        let chip = It87xx::new(Chip::It8705F, 2, BASE);
        assert!(!chip.sixteen_bit_fans);
        let mut io =
            replay(&registers(&[(0x0B, 0b0000_0010), (0x0D, 100), (0x0E, 100), (0x0F, 100)]));
        let fans = chip.read_fans(&mut io).unwrap();
        assert_eq!(fans[0], Some(1_350_000.0 / 400.0));
        assert_eq!(fans[1], Some(1_350_000.0 / 100.0));
        assert_eq!(fans[2], Some(1_350_000.0 / 200.0), "fan 3 divides by 2");
    }

    /// Regression: fan 3 always divided by 2, so with bit 6 of the divisor
    /// register set (divide by 8, as Linux's `it87` reads it) the speed came
    /// out four times too high.
    #[test]
    fn eight_bit_fan_three_divides_by_eight_when_bit_six_of_the_divisor_register_is_set() {
        for (version, chip_kind) in [(2, Chip::It8705F), (7, Chip::It8712F)] {
            let chip = It87xx::new(chip_kind, version, BASE);
            assert!(!chip.sixteen_bit_fans, "(8-bit fans of {chip_kind:?} version {version})");
            let read = |divisors: u8| {
                let mut io =
                    replay(&registers(&[(0x0B, divisors), (0x0D, 100), (0x0E, 100), (0x0F, 100)]));
                chip.read_fans(&mut io).unwrap()[2]
            };
            assert_eq!(
                read(0x00),
                Some(1_350_000.0 / 200.0),
                "(fan 3 of {chip_kind:?}, bit 6 clear): expected a divisor of 2"
            );
            assert_eq!(
                read(0x40),
                Some(1_350_000.0 / 800.0),
                "(fan 3 of {chip_kind:?}, bit 6 set): expected a divisor of 8"
            );
            // The other bits of the register are fans 1 and 2's.
            assert_eq!(
                read(0x3F),
                Some(1_350_000.0 / 200.0),
                "(fan 3 of {chip_kind:?}, bit 6 clear, fans 1 and 2 at /128): expected a divisor of 2"
            );
        }
    }

    #[test]
    fn an_eight_bit_count_of_zero_is_invalid_and_of_0xff_is_a_stopped_fan() {
        let chip = It87xx::new(Chip::It8705F, 2, BASE);
        let mut io = replay(&registers(&[(0x0B, 0), (0x0D, 0), (0x0E, 0xFF), (0x0F, 0)]));
        let fans = chip.read_fans(&mut io).unwrap();
        assert_eq!(fans, [None, Some(0.0), None]);
    }

    #[test]
    fn the_16_bit_counter_threshold_depends_on_the_chip_version() {
        assert!(!It87xx::new(Chip::It8705F, 2, BASE).sixteen_bit_fans);
        assert!(It87xx::new(Chip::It8705F, 3, BASE).sixteen_bit_fans);
        assert!(!It87xx::new(Chip::It8712F, 7, BASE).sixteen_bit_fans);
        assert!(It87xx::new(Chip::It8712F, 8, BASE).sixteen_bit_fans);
        assert!(It87xx::new(Chip::It8686E, 0, BASE).sixteen_bit_fans);
    }

    #[test]
    fn duty_in_automatic_mode_is_not_readable() {
        let chip = It87xx::new(Chip::It8686E, 0, BASE);
        // Control 1 in automatic mode (bit 7), control 2 manual with the
        // extended duty register at 0xFF -> 100 %, control 3 manual at 0x80.
        let mut io = replay(&registers(&[
            (0x15, 0x80),
            (0x63, 0x55),
            (0x16, 0x00),
            (0x6B, 0xFF),
            (0x17, 0x00),
            (0x73, 0x80),
        ]));
        let duty = chip.read_duty(&mut io).unwrap();
        assert_eq!(duty[0], None);
        assert_eq!(duty[1], Some(100.0));
        assert_eq!(duty[2], Some(50.0));
    }

    #[test]
    fn chips_without_the_extended_register_use_the_seven_bit_field() {
        let chip = It87xx::new(Chip::It8705F, 3, BASE);
        let mut io = replay(&registers(&[(0x15, 0x7F), (0x16, 0x40), (0x17, 0x00)]));
        let duty = chip.read_duty(&mut io).unwrap();
        assert_eq!(duty, [Some(100.0), Some(50.0), Some(0.0)]);
    }

    #[test]
    fn declared_channels_follow_what_reads_at_probe_and_read_matches_them() {
        let mut chip = It87xx::new(Chip::It8613E, 0, BASE);
        let mut io = replay(&registers(&[
            (0x29, 33),
            (0x2B, 45),
            (0x20, 120),
            (0x0C, 0xFF),
            (0x0D, 0x58),
            (0x18, 0x02),
            (0x63, 0xFF),
        ]));
        let channels = chip.discover(&mut io).unwrap();
        let keys: Vec<&str> = channels.iter().map(|c| c.key.as_str()).collect();
        // Temperature 2 reads 0 (no sensor); fans 2 to 5 have a count
        // of 0 (no tachometer); all four duty controls are in manual mode, so
        // they read, three of them as 0 %.
        assert_eq!(
            keys,
            [
                "board.temp.temp1",
                "board.temp.temp3",
                "board.vin0",
                "board.fan1",
                "board.pwm1",
                "board.pwm2",
                "board.pwm3",
                "board.pwm4",
            ]
        );
        let values = chip.read(&mut io).unwrap();
        assert_eq!(
            values,
            [
                Some(33.0),
                Some(45.0),
                Some(120.0 * 0.011),
                Some(1125.0),
                Some(100.0),
                Some(0.0),
                Some(0.0),
                Some(0.0)
            ]
        );
    }

    /// A discovered IT8613E with one fan, two temperatures, one voltage and
    /// four manual duty controls, its replay and what `discover` returned.
    fn discovered_it8613e() -> (It87xx, ReplaySuperIo) {
        let mut chip = It87xx::new(Chip::It8613E, 0, BASE);
        let mut io = replay(&registers(&[
            (0x29, 33),
            (0x2B, 45),
            (0x20, 120),
            (0x0C, 0xFF),
            (0x0D, 0x58),
            (0x18, 0x02),
            (0x63, 0xFF),
        ]));
        chip.discover(&mut io).unwrap();
        (chip, io)
    }

    #[test]
    fn a_steady_state_pass_reads_only_the_registers_of_declared_channels() {
        let (mut chip, mut io) = discovered_it8613e();
        let log = io.write_log();
        log.lock().unwrap().clear();
        let accesses = io.hwm_access_count();
        let before = accesses.load(std::sync::atomic::Ordering::Relaxed);
        chip.read(&mut io).unwrap();
        let calls = accesses.load(std::sync::atomic::Ordering::Relaxed) - before;

        let mut read: Vec<u8> = log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|write| match write {
                SuperIoWrite::HwmIndex { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        read.sort_unstable();
        let mut expected = vec![0x29, 0x2B, 0x20, 0x0D, 0x18];
        let duty = Chip::It8613E.duty_registers();
        expected.extend(&duty[..4]);
        expected.extend(&DUTY_EXTENDED[..4]);
        expected.sort_unstable();
        assert_eq!(read, expected, "(registers of one steady-state pass)");
        // Three driver calls per register: set index, read data, read index.
        // Reading every register of the chip made 32 * 3 = 96.
        assert_eq!(calls, 39, "(it8613e steady-state pass): expected 39 driver calls");
    }

    #[test]
    fn the_fan_divisor_register_is_read_once_per_pass_for_both_eight_bit_fans() {
        let chip = It87xx::new(Chip::It8705F, 2, BASE);
        let mut io = replay(&registers(&[(0x0B, 0), (0x0D, 100), (0x0E, 100), (0x0F, 100)]));
        let log = io.write_log();
        log.lock().unwrap().clear();
        chip.read_fans(&mut io).unwrap();
        let divisor_reads = log
            .lock()
            .unwrap()
            .iter()
            .filter(|write| {
                matches!(write, SuperIoWrite::HwmIndex { index, .. } if *index == FAN_DIVISOR_REGISTER)
            })
            .count();
        assert_eq!(divisor_reads, 1, "(divisor register reads): expected one per pass");
    }

    #[test]
    fn a_divisor_read_that_did_not_take_is_tried_again_for_the_next_fan() {
        let chip = It87xx::new(Chip::It8705F, 2, BASE);
        // Divisor bits 0b001_001: both fans divide by 2. 1350000 / (100 * 2).
        let mut io = StaleOnceSuperIo {
            io: replay(&registers(&[(0x0B, 0b00_1001), (0x0D, 100), (0x0E, 100), (0x0F, 100)])),
            register: FAN_DIVISOR_REGISTER,
            selected: 0,
            was_stale: false,
        };
        let fans = chip.read_fans(&mut io).unwrap();
        assert_eq!(
            fans[..2],
            [None, Some(6750.0)],
            "(fans 1 and 2 of a pass whose first divisor read did not take)"
        );
    }

    #[test]
    fn a_pass_writes_only_indices() {
        let mut chip = It87xx::new(Chip::It8686E, 0, BASE);
        let mut io = replay(&registers(&[(0x29, 33), (0x20, 100), (0x0C, 0xFF), (0x0D, 0x58)]));
        let log = io.write_log();
        log.lock().unwrap().clear();
        chip.discover(&mut io).unwrap();
        chip.read(&mut io).unwrap();
        let writes = log.lock().unwrap();
        assert!(
            !writes.is_empty(),
            "(it87xx read): expected index writes to check | received: none"
        );
        for write in writes.iter() {
            assert!(
                matches!(write, SuperIoWrite::HwmIndex { .. }),
                "(it87xx read): expected only index writes | received: {write:?}"
            );
        }
    }

    #[test]
    fn a_value_whose_index_did_not_read_back_is_none() {
        let chip = It87xx::new(Chip::It8686E, 0, BASE);
        let mut io = StaleIndexSuperIo(replay(&registers(&[(0x29, 40)])));
        assert!(chip.read_temperatures(&mut io).unwrap().iter().all(Option::is_none));
        // The same bus on an IT8688E, which cannot be checked, yields the value.
        let chip = It87xx::new(Chip::It8688E, 0, BASE);
        let mut io = StaleIndexSuperIo(replay(&registers(&[(0x29, 40)])));
        assert_eq!(chip.read_temperatures(&mut io).unwrap()[0], Some(40.0));
    }

    #[test]
    fn the_chip_names_itself() {
        assert_eq!(It87xx::new(Chip::It87952E, 0, BASE).name(), "IT87952E");
    }

    /// The registers `chip` selects, in order, during discovery and during
    /// one later pass. A monitor write other than an index fails the test.
    fn register_sequences(mut chip: It87xx, overrides: &[(u8, u8)]) -> (Vec<u8>, Vec<u8>) {
        let mut io = replay(&registers(overrides));
        let log = io.write_log();
        let indices = || {
            log.lock()
                .unwrap()
                .drain(..)
                .map(|write| match write {
                    SuperIoWrite::HwmIndex { index, .. } => index,
                    other => panic!("(it87xx pass): expected an index write | received: {other:?}"),
                })
                .collect::<Vec<u8>>()
        };
        log.lock().unwrap().clear();
        chip.discover(&mut io).unwrap();
        let discovery = indices();
        chip.read(&mut io).unwrap();
        (discovery, indices())
    }

    #[test]
    fn a_chip_with_shared_inputs_is_read_in_this_register_order() {
        let (discovery, pass) = register_sequences(
            It87xx::new(Chip::It8686E, 0, BASE),
            &[
                // 0x2C is a temperature, 0x2D a voltage, 0x2E nothing.
                (SHARED_INPUT_SELECT, 0b00_01_10),
                // Fans 4 and 5 count with 16 bits, fan 6 does not.
                (0x0C, 0b0011_0000),
                (0x29, 40),
                (0x2C, 50),
                (0x21, 80),
                (0x2D, 90),
                (0x0D, 0x58),
                (0x18, 0x02),
                (0x80, 0x58),
                (0x81, 0x02),
                // Control 2 is in automatic mode.
                (0x16, 0x80),
            ],
        );
        assert_eq!(
            discovery,
            [
                0x0C, 0x77, // fan enables, shared select
                0x29, 0x2A, 0x2B, 0x2C, // temperatures
                0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2D, // voltages
                0x0D, 0x18, 0x0E, 0x19, 0x0F, 0x1A, 0x80, 0x81, 0x82, 0x83, // fans
                0x15, 0x63, 0x16, 0x17, 0x73, 0x7F, 0x7B, 0xA7, 0xA3, // duty
            ]
        );
        assert_eq!(
            pass,
            [
                0x29, 0x2C, 0x21, 0x2D, 0x0D, 0x18, 0x80, 0x81, 0x15, 0x63, 0x17, 0x73, 0x7F, 0x7B,
                0xA7, 0xA3
            ]
        );
    }

    #[test]
    fn a_chip_with_8_bit_fans_is_read_in_this_register_order() {
        // Fan 1 has no tachometer, so a later pass reads the divisor register
        // right after the count of fan 2.
        let (discovery, pass) = register_sequences(
            It87xx::new(Chip::It8705F, 2, BASE),
            &[
                (0x29, 40),
                (0x2B, 45),
                (0x20, 100),
                (0x22, 100),
                (0x0E, 100),
                (0x0F, 100),
                (0x15, 0x80),
                (0x16, 0x40),
            ],
        );
        assert_eq!(
            discovery,
            [
                0x29, 0x2A, 0x2B, // temperatures
                0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, // voltages
                0x0D, 0x0B, 0x0E, 0x0F, // fans, with the divisor register
                0x15, 0x16, 0x17, // duty
            ]
        );
        assert_eq!(pass, [0x29, 0x2B, 0x20, 0x22, 0x0E, 0x0B, 0x0F, 0x16, 0x17]);
    }
}
