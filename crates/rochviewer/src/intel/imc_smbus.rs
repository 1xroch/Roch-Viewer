//! DDR4 SPD access through the memory controller's own SMBus.
//!
//! Skylake-X and Cascade Lake-X wire the DIMMs' SPD bus to the processor
//! rather than to the PCH. On the X299 bench nothing answers at 0x50-0x57 on
//! the PCH controller; the eight modules sit behind two controllers in the
//! power control unit, device 30 function 5 on the uncore bus.
//!
//! The register layout follows PawnIO's SmbusIntelSkylakeIMC module (LGPL-2.1,
//! github.com/namazso/PawnIO.Modules) and was checked here by reading a module
//! whose lower SPD page is known.
//!
//! SAFETY - this module reads, plus one fixed selector write:
//!
//!   * [`ImcSmbusReader::command`] is the only thing that builds a command. The
//!     write bit is set from [`Transfer::SelectPage`], whose address is not a
//!     parameter: it can only be EE1004's 0x36 or 0x37. No code path can put
//!     the write bit beside an SPD address, 0x50-0x57.
//!   * The controller is identified by vendor and device ID before its
//!     registers are touched.
//!   * The firmware can have the controller polling DIMM temperature sensors.
//!     Its command register is put back as it was found.
//!   * Every transfer runs under the SMBus mutex the monitoring tools share.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::hardware::pci_mcfg::{default_allocation, ecam_address};
use crate::hardware::{self, hw};
use crate::intel::intel_pch_smbus::{DDR4_SPD_PAGE_SIZE, SMBUS_MUTEX_NAME, SPD_HUB_ADDRESSES};
use crate::intel::x299;
use crate::memory::ddr5_telemetry::{BusMutex, NamedBusMutex, SmbusError, SmbusReader, SpdBytes};

/// The two controllers, by index.
pub const CONTROLLERS: [u8; 2] = [0, 1];

pub(crate) const DEVICE: u8 = 30;
pub(crate) const FUNCTION: u8 = 5;
pub(crate) const PCI_ID: u32 = 0x2085_8086;

pub(crate) const COMMAND: u16 = 0x9c;
pub(crate) const STATUS: u16 = 0xa8;
pub(crate) const DATA: u16 = 0xb4;

const COMMAND_WRITE: u32 = 1 << 15;
const COMMAND_START: u32 = 1 << 19;
const COMMAND_SENSOR_POLLING: u32 = 1 << 20;
/// Set in the idle command register, and by every tool that drives it.
const COMMAND_BASE: u32 = 1 << 29;

const STATUS_BUSY: u32 = 1 << 0;
const STATUS_ERROR: u32 = 1 << 1;

const TIMEOUT: Duration = Duration::from_millis(50);

const PAGE_SELECT: [u8; 2] = [0x36, 0x37];

/// What the last transfer leaves behind in the command register: its register,
/// its address and the write bit.
const COMMAND_TRANSFER: u32 = 0xffff;

/// Whether `value` may be written to a command register that held `idle` before
/// anything was asked of it here.
///
/// For Linux, where the write is made by a privileged helper that must not take
/// the window's word for what it is: a transfer [`Transfer`] can describe, or
/// nothing but the firmware's polling stopped or resumed. The bits this module
/// does not know -- one of them drives the bus clock -- stay as they were found.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn command_is_allowed(value: u32, idle: u32) -> bool {
    if value & COMMAND_START == 0 {
        let known = COMMAND_TRANSFER | COMMAND_START | COMMAND_SENSOR_POLLING;
        return value & COMMAND_WRITE == 0 && (value ^ idle) & !known == 0;
    }
    let read = Transfer::ReadByte { address: (value >> 8) as u8, register: value as u8 };
    [read, Transfer::SelectPage { upper: false }, Transfer::SelectPage { upper: true }]
        .into_iter()
        .any(|transfer| transfer.command().is_ok_and(|command| command == value))
}

/// What to leave in a command register that held `idle`: that, without a
/// transfer to replay.
pub(crate) fn resting_command(idle: u32) -> u32 {
    idle & !(COMMAND_START | COMMAND_WRITE)
}

/// The transfers this transport can issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transfer {
    ReadByte { address: u8, register: u8 },
    /// EE1004's volatile page selector. The bytes sent are ignored by the part.
    SelectPage { upper: bool },
}

impl Transfer {
    fn command(self) -> Result<u32, SmbusError> {
        match self {
            Transfer::ReadByte { address, register } => {
                if !SPD_HUB_ADDRESSES.contains(&address) {
                    return Err(SmbusError::Refused(format!("0x{address:02X} is not an SPD EEPROM address")));
                }
                Ok(COMMAND_BASE | COMMAND_START | u32::from(address) << 8 | u32::from(register))
            }
            Transfer::SelectPage { upper } => {
                Ok(COMMAND_BASE | COMMAND_START | COMMAND_WRITE | u32::from(PAGE_SELECT[usize::from(upper)]) << 8)
            }
        }
    }
}

pub struct ImcSmbusReader {
    /// Configuration space of the SMBus function.
    config: u64,
    mutex: Box<dyn BusMutex>,
}

/// Held through each use of the bus by any reader here.
static IN_USE: Mutex<()> = Mutex::new(());

/// Wait for the transfer in progress and start no more. For when the program is about to end: ended
/// between the two halves of a bus use, it would leave the firmware's sensor polling stopped.
pub fn finish() {
    std::mem::forget(IN_USE.lock().unwrap_or_else(|e| e.into_inner()));
}

/// Puts a controller's command register back when dropped, however its use ended.
struct Polling<'a> {
    reader: &'a ImcSmbusReader,
    controller: u8,
    found: u32,
}

impl Drop for Polling<'_> {
    fn drop(&mut self) {
        let _ = self.reader.write_command(self.found, self.controller);
    }
}

pub fn new_reader() -> Result<Arc<dyn SmbusReader>, SmbusError> {
    Ok(Arc::new(ImcSmbusReader::new(Box::new(NamedBusMutex::new(SMBUS_MUTEX_NAME)))?))
}

fn failed(error: hardware::HwError) -> SmbusError {
    SmbusError::Bus(error.0)
}

impl ImcSmbusReader {
    fn new(mutex: Box<dyn BusMutex>) -> Result<Self, SmbusError> {
        if let Some(reason) = hardware::driver_error() {
            return Err(SmbusError::Bus(reason));
        }
        let missing = || SmbusError::Unavailable("No memory-controller SMBus found".into());
        let bus = x299::buses().ok_or_else(missing)?.uncore;
        if x299::config(bus, DEVICE, FUNCTION, 0) != Some(PCI_ID) {
            return Err(missing());
        }
        let config = default_allocation(0, bus)
            .and_then(|entry| ecam_address(&entry, bus, DEVICE, FUNCTION, 0))
            .map_err(SmbusError::Unavailable)?;
        Ok(ImcSmbusReader { config, mutex })
    }

    fn register(&self, register: u16, controller: u8) -> u64 {
        self.config + u64::from(register) + 4 * u64::from(controller)
    }

    fn read(&self, register: u16, controller: u8) -> Result<u32, SmbusError> {
        match hw().get_phys_long(self.register(register, controller)).map_err(failed)? {
            u32::MAX => Err(SmbusError::Bus("SMBus controller did not respond".into())),
            value => Ok(value),
        }
    }

    fn write_command(&self, value: u32, controller: u8) -> Result<(), SmbusError> {
        hw().set_phys_long(self.register(COMMAND, controller), value).map_err(failed)
    }

    /// Wait for the controller to finish what it was given, and return its status.
    fn settle(&self, controller: u8) -> Result<u32, SmbusError> {
        let started = Instant::now();
        loop {
            // The start bit clears once the command is taken, so a status left
            // over from the previous transfer is not mistaken for this one's.
            let pending = self.read(COMMAND, controller)? & COMMAND_START != 0;
            let status = self.read(STATUS, controller)?;
            if !pending && status & STATUS_BUSY == 0 {
                return Ok(status);
            }
            if started.elapsed() > TIMEOUT {
                return Err(SmbusError::Timeout("SMBus transfer did not complete".into()));
            }
            std::thread::yield_now();
        }
    }

    /// Issue one transfer. The caller holds the bus.
    fn transfer(&self, transfer: Transfer, controller: u8) -> Result<u8, SmbusError> {
        let command = transfer.command()?;
        self.write_command(command, controller)?;
        let status = self.settle(controller)?;
        if status & STATUS_ERROR != 0 {
            return Err(SmbusError::Bus(format!("SMBus transfer error, status 0x{status:04X}")));
        }
        Ok((self.read(DATA, controller)? & 0xff) as u8)
    }

    /// Hold the bus, stop the controller's own sensor polling while `body`
    /// runs, and put its command register back.
    fn with_bus<T>(&self, controller: u8, body: impl FnOnce() -> Result<T, SmbusError>) -> Result<T, SmbusError> {
        if !CONTROLLERS.contains(&controller) {
            return Err(SmbusError::Refused(format!("Unknown SMBus controller {controller}")));
        }
        let _in_use = IN_USE.lock().unwrap_or_else(|e| e.into_inner());
        let _bus = self.mutex.acquire()?;
        // Never replay a start bit, nor a write, found in the register.
        let found = resting_command(self.read(COMMAND, controller)?);
        let _polling = Polling { reader: self, controller, found };
        if found & COMMAND_SENSOR_POLLING != 0 {
            self.write_command(found & !COMMAND_SENSOR_POLLING, controller)?;
        }
        self.settle(controller)?;
        body()
    }

    fn select_page(&self, upper: bool, controller: u8) -> Result<(), SmbusError> {
        self.transfer(Transfer::SelectPage { upper }, controller).map(|_| ())
    }

    fn read_range(&self, address: u8, offset: i64, length: i64, controller: u8) -> Result<SpdBytes, SmbusError> {
        let byte = |register| self.transfer(Transfer::ReadByte { address, register }, controller);
        let mut values = SpdBytes::new();
        for upper in [false, true] {
            let page = if upper { DDR4_SPD_PAGE_SIZE } else { 0 };
            let (start, end) = (offset.max(page), (offset + length).min(page + DDR4_SPD_PAGE_SIZE));
            if start >= end {
                continue;
            }
            self.select_page(upper, controller)?;
            if upper {
                // A selector that did not take leaves the lower page in the
                // window, and its bytes decode to a made-up maker, part and
                // serial: CPU-Z 3.01 reports exactly that on this board. The
                // lower page opens with the SPD revision and the DRAM type; the
                // same offsets of the upper page are the module-specific block.
                if byte(2)? == super::super::memory::ddr4_spd::SPD_DEVICE_TYPE_DDR4 && byte(1)? != 0 {
                    return Err(SmbusError::Bus("SPD page 1 was not selected".into()));
                }
            }
            for position in start..end {
                values.insert(position as u32, byte((position - page) as u8)?);
            }
        }
        Ok(values)
    }
}

impl SmbusReader for ImcSmbusReader {
    fn is_driver_open(&self) -> bool {
        hw().is_driver_open()
    }

    fn read_byte(&self, address: u8, register: u8, controller: u8) -> Result<u8, SmbusError> {
        self.with_bus(controller, || self.transfer(Transfer::ReadByte { address, register }, controller))
    }

    fn read_ddr4_spd(&self, address: u8, offset: i64, length: i64, controller: u8) -> Result<SpdBytes, SmbusError> {
        if offset < 0 || length < 0 || offset + length > 2 * DDR4_SPD_PAGE_SIZE {
            return Err(SmbusError::Refused("DDR4 SPD range is outside the 512-byte EEPROM".into()));
        }
        self.with_bus(controller, || {
            let result = self.read_range(address, offset, length, controller);
            let restored = self.select_page(false, controller);
            let values = result?;
            restored?;
            Ok(values)
        })
    }

    /// The modules' temperature sensors are not read through this transport.
    fn responding_addresses(&self, _register: u8) -> Result<Vec<u8>, SmbusError> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::ddr5_telemetry::BusGuard;
    use crate::testing::FakeHardware;

    struct NullMutex;

    impl BusMutex for NullMutex {
        fn acquire(&self) -> Result<BusGuard, SmbusError> {
            Ok(Box::new(()))
        }
    }

    const CONFIG: u64 = 0xE160_0000;

    /// A controller whose firmware polls the DIMMs' temperatures. The fake never clears a start bit,
    /// so a transfer on it times out.
    fn polled() -> (ImcSmbusReader, Arc<FakeHardware>, u32) {
        let idle = COMMAND_BASE | COMMAND_SENSOR_POLLING;
        let fake = FakeHardware::new()
            .with_dword(CONFIG + u64::from(COMMAND), idle)
            .with_dword(CONFIG + u64::from(STATUS), 0)
            .install();
        (ImcSmbusReader { config: CONFIG, mutex: Box::new(NullMutex) }, fake, idle)
    }

    #[test]
    fn the_firmware_s_polling_is_resumed_however_a_transfer_ends() {
        let (reader, _fake, idle) = polled();
        let command = || reader.read(COMMAND, 0).unwrap();
        assert!(reader.with_bus(0, || Ok(assert_eq!(command() & COMMAND_SENSOR_POLLING, 0))).is_ok());
        assert_eq!(command(), idle);
        assert!(matches!(reader.read_byte(0x50, 2, 0), Err(SmbusError::Timeout(_))));
        assert_eq!(command(), idle, "after a timeout");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = reader.with_bus(0, || -> Result<(), SmbusError> { panic!("a bug") });
        }));
        assert!(panicked.is_err());
        assert_eq!(command(), idle, "after a panic");
    }

    /// The privileged side's own check, against everything that could be asked.
    #[test]
    fn a_command_from_outside_is_held_to_the_same_transfers() {
        let idle = COMMAND_BASE | COMMAND_SENSOR_POLLING | 0x1234;
        // Seven bits: an eighth would be the write bit.
        for address in 0..=0x7fu8 {
            for register in [0u8, 0x42, 0xff] {
                let read = COMMAND_BASE | COMMAND_START | u32::from(address) << 8 | u32::from(register);
                assert_eq!(command_is_allowed(read, idle), (0x50..=0x57).contains(&address), "read 0x{address:02X}");
                let write = read | COMMAND_WRITE;
                let selector = matches!(address, 0x36 | 0x37) && register == 0;
                assert_eq!(command_is_allowed(write, idle), selector, "write 0x{address:02X} 0x{register:02X}");
            }
        }
        for bit in 0..32 {
            let read = Transfer::ReadByte { address: 0x50, register: 2 }.command().unwrap();
            let changed = read ^ (1 << bit);
            // The register, the module, and the start bit; nothing else.
            let harmless = matches!(bit, 0..=10 | 19);
            assert_eq!(command_is_allowed(changed, idle), harmless, "bit {bit}");
        }
        // Polling stopped, and resumed as it was found.
        assert!(command_is_allowed(idle & !COMMAND_SENSOR_POLLING, idle));
        assert!(command_is_allowed(resting_command(idle), idle));
        assert!(command_is_allowed(resting_command(idle | COMMAND_START | COMMAND_WRITE), idle | COMMAND_START));
        assert!(!command_is_allowed(idle & !COMMAND_BASE, idle), "the bus clock");
        assert!(!command_is_allowed(idle | 1 << 24, idle), "a bit this does not know");
        assert!(!command_is_allowed(idle | COMMAND_WRITE, idle));
    }

    #[test]
    fn a_write_can_only_reach_the_page_selectors() {
        for address in 0..=0x7f {
            for register in [0u8, 0x42, 0xff] {
                if let Ok(command) = (Transfer::ReadByte { address, register }).command() {
                    assert_eq!(command & COMMAND_WRITE, 0, "0x{address:02X}");
                    assert!((0x50..=0x57).contains(&address));
                }
            }
        }
        for (upper, selector) in [(false, 0x36), (true, 0x37)] {
            let command = Transfer::SelectPage { upper }.command().unwrap();
            assert_ne!(command & COMMAND_WRITE, 0);
            assert_eq!((command >> 8) & 0x7f, selector);
        }
        // An address with its top bit set would land on the write bit.
        assert!(Transfer::ReadByte { address: 0xd0, register: 0 }.command().is_err());
    }
}
