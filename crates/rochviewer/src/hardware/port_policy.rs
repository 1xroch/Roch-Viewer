//! Which I/O port writes the Linux register helper makes, and which it refuses.
//!
//! The helper runs with `CAP_SYS_RAWIO` for whoever may start it, without a
//! password once `rochviewer setup` has installed it. Its port rule used to be
//! a range: any port from 0x200 up, CF8-CFF aside, could be written. That
//! range holds the SMBus host controllers, so a client could drive a DDR5
//! PMIC's voltage registers or an SPD EEPROM directly, past the allowlist the
//! kernel path enforces in [`smbus_is_allowed`]; and it holds the ACPI power
//! management block, where one write powers the machine off.
//!
//! Reads keep the range. Writes now have to fall in a place the transports
//! actually write, each with what they write there. The rule does not trust
//! what a client says it has set up, nor a record of what it wrote before:
//! another process can move the same registers between two of its requests.
//! (Only one process at a time holds register access -- `direct` takes a
//! system-wide lock for that -- but the kernel's own drivers and other tools
//! still share the hardware.) So the steps that decide what a write does are
//! done here, back to back, rather than taken from the client:
//!
//! * **An SMBus host controller** -- the PCH's at its BAR, the AMD FCH's two at
//!   0xB00 and 0xB20. The address, command and data registers are held here
//!   and reach the controller only when a transfer starts: the start is
//!   checked against the same allowlists that guard the kernel path (the byte
//!   and word reads, the PMIC's telemetry selector, an SPD hub's page number,
//!   DDR4's page selectors, and the PCH's page-select Process Call), refused
//!   while the controller reports a transfer still running, and then written
//!   whole -- every register the transfer uses, then its start. What was held
//!   is forgotten once it has started, so nothing a client wrote for one
//!   transfer, nor what a read left in the data registers, reaches the next.
//!   Writing the status register only clears its flags.
//! * **A Super I/O's configuration pair**, 0x2E/0x2F or 0x4E/0x4F. The index
//!   port takes anything, which includes the unlock and lock keys. The data
//!   port takes only what the readers write there -- logical device 0x0B or
//!   0x04, and ITE's leave-configuration value -- and each such write is made
//!   here as the index write and the data write together.
//! * **A Super I/O's hardware-monitor window.** When a client reads a chip's
//!   base address, the helper reads the chip's selected logical device, its ID
//!   and its base itself, and opens a window only for a monitor it knows by
//!   that ID: an NCT668x's embedded-controller window takes its page and index
//!   registers; an NCT679x's takes its index, and its data register only as a
//!   bank select, a bank number, written here with the index; an ITE's takes
//!   its index.
//! * **The FCH's PMIO index**, 0xCD6, never its data port.
//!
//! Every other write is refused, the ACPI and TCO blocks among them, and the
//! embedded controller's 0x62/0x66: on Linux EC RAM is read through the
//! kernel's own driver, so nothing writes those ports. An FCH whose PMIO puts
//! its SMBus elsewhere than 0xB00, which no AM4 or AM5 part does, would have its
//! raw transfers refused; with the kernel's adapter bound they never happen.
//!
//! The rule performs what it allows through [`RawPorts`], so it is plain
//! logic checked on every platform; `hardware::linux::direct` supplies the
//! ports.

use super::KernelSmbus;
use crate::intel::intel_pch_smbus::{
    CONTROL_START, DDR4_SPD_PAGE_SELECT_ADDRESSES, DDR5_ADDRESSES, PROTOCOL_BYTE,
    PROTOCOL_BYTE_DATA, PROTOCOL_PROC_CALL, PROTOCOL_WORD_DATA, REG_HOST_ADDRESS, REG_HOST_COMMAND,
    REG_HOST_CONTROL, REG_HOST_DATA0, REG_HOST_DATA1, REG_HOST_STATUS, SPD_HUB_ADDRESSES,
    SPD_HUB_PAGE_MASK, SPD_HUB_PAGE_REGISTER, THERMAL_SENSOR_ADDRESSES, WRITE_ALLOWLIST,
};

/// Whether an SMBus transfer is one the raw transports would also make.
pub fn smbus_is_allowed(address: u8, transfer: KernelSmbus) -> bool {
    match transfer {
        KernelSmbus::ReadByte { .. } => DDR5_ADDRESSES.contains(&address),
        KernelSmbus::ReadWord { .. } => THERMAL_SENSOR_ADDRESSES.contains(&address),
        // The PMIC's ADC selector, and an SPD hub's page selector and only as a
        // page number: never its EEPROM window, where a stray write would corrupt a
        // module's SPD. AMD selects pages this way; Intel has SPD Write Disable to
        // get past, which is why it does not, and the armed bit refuses this anyway.
        KernelSmbus::WriteByte { register, value } => {
            WRITE_ALLOWLIST.contains(&(address, register))
                || (SPD_HUB_ADDRESSES.contains(&address)
                    && register == SPD_HUB_PAGE_REGISTER
                    && value & !SPD_HUB_PAGE_MASK == 0)
        }
        KernelSmbus::SendByte { value } => {
            value == 0 && DDR4_SPD_PAGE_SELECT_ADDRESSES.contains(&address)
        }
    }
}

/// The FCH's PMIO index port; its data port, 0xCD7, is only read.
pub const PMIO_INDEX_PORT: u16 = 0xCD6;
/// Where every AM4 and AM5 FCH puts its two SMBus controllers.
pub const FCH_SMBUS_BASE: u16 = 0x0B00;
const FCH_SECOND_CONTROLLER: u16 = 0x20;
/// HOST_BUSY, bit 0 of the status register on both controller layouts.
const STATUS_HOST_BUSY: u8 = 0x01;

/// The Super I/O configuration index ports; each one's data port follows it.
pub const CONFIG_INDEX_PORTS: [u16; 2] = [0x2E, 0x4E];
const CONFIG_CONTROL: u8 = 0x02;
const CONFIG_LOGICAL_DEVICE: u8 = 0x07;
const CONFIG_CHIP_ID_HIGH: u8 = 0x20;
const CONFIG_CHIP_ID_LOW: u8 = 0x21;
const CONFIG_BASE_HIGH: u8 = 0x60;
const CONFIG_BASE_LOW: u8 = 0x61;
/// ITE's "return to wait for key": bit 0 of the same register resets every
/// logical device, so this is the one value the register takes.
const ITE_LEAVE_CONFIGURATION: u8 = 0x02;
/// The hardware-monitor logical devices: Nuvoton's, then ITE's. The only two
/// the readers select.
const NUVOTON_MONITOR_LDN: u8 = 0x0B;
const ITE_MONITOR_LDN: u8 = 0x04;
/// A monitor window's page, index and data registers, from its base.
const WINDOW_PAGE: u16 = 4;
const WINDOW_INDEX: u16 = 5;
const WINDOW_DATA: u16 = 6;
const WINDOW_SIZE: u16 = 8;
/// NCT679x's bank select register, the one register its data port is written
/// for, and the banks it has.
const BANK_SELECT_REGISTER: u8 = 0x4E;
const LAST_BANK: u8 = 0x0F;

/// Byte access to the ports, for the rule to make what it allows.
pub trait RawPorts {
    fn inb(&mut self, port: u16) -> u8;
    fn outb(&mut self, port: u16, value: u8);
}

/// Which register layout an SMBus host controller has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostKind {
    /// AMD's FCH, PIIX4-compatible: no second data register, 16 ports.
    Piix4,
    /// Intel's PCH: 32 ports at its BAR.
    I801,
}

impl HostKind {
    fn size(self) -> u16 {
        match self {
            HostKind::Piix4 => 0x10,
            HostKind::I801 => 0x20,
        }
    }
}

/// One SMBus host controller's register block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmbusHost {
    pub base: u16,
    pub kind: HostKind,
}

impl SmbusHost {
    fn offset_of(&self, port: u16) -> Option<u16> {
        let offset = port.checked_sub(self.base)?;
        (offset < self.kind.size()).then_some(offset)
    }
}

/// The registers a client has set up for the next transfer, held here until
/// it starts.
#[derive(Clone, Copy, Debug, Default)]
struct Held {
    address: Option<u8>,
    command: Option<u8>,
    data0: Option<u8>,
    data1: Option<u8>,
}

/// What a monitor window lets a client write, by the chip that answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowKind {
    /// NCT668x's embedded-controller window: page and index. Its data
    /// register writes EC RAM.
    NuvotonEc,
    /// NCT679x's bank-switched monitor: index, and the bank select.
    NuvotonBanked,
    /// ITE's environment controller: index.
    Ite,
}

impl WindowKind {
    /// The kind of monitor a chip ID names behind `logical_device`, if the
    /// readers know it there.
    fn of(logical_device: u8, chip_id: u16) -> Option<Self> {
        use crate::sensors::{ite_superio, nct679x, superio_lpc};
        match logical_device {
            NUVOTON_MONITOR_LDN => {
                if superio_lpc::chip_id_name(chip_id)
                    .is_some_and(|name| superio_lpc::EC_WINDOW_CHIPS.contains(&name))
                {
                    Some(WindowKind::NuvotonEc)
                } else if nct679x::chip_name(chip_id).is_some() {
                    Some(WindowKind::NuvotonBanked)
                } else {
                    None
                }
            }
            ITE_MONITOR_LDN => ite_superio::CHIP_IDS
                .iter()
                .any(|(id, _)| *id == chip_id)
                .then_some(WindowKind::Ite),
            _ => None,
        }
    }
}

/// A hardware-monitor window, and the index last written to it.
#[derive(Clone, Copy, Debug)]
struct Window {
    base: u16,
    kind: WindowKind,
    index: Option<u8>,
}

/// The write rule, and the little it holds: each host's set-up registers, the
/// configuration ports' selected registers, and the windows it has opened.
#[derive(Debug)]
pub struct PortWrites {
    hosts: Vec<(SmbusHost, Held)>,
    config_index: [Option<u8>; 2],
    windows: Vec<Window>,
}

impl PortWrites {
    /// The rule for a machine whose SMBus hosts are `hosts`; `amd_fch` adds
    /// the FCH's pair.
    pub fn new(mut hosts: Vec<SmbusHost>, amd_fch: bool) -> Self {
        if amd_fch {
            for base in [FCH_SMBUS_BASE, FCH_SMBUS_BASE + FCH_SECOND_CONTROLLER] {
                hosts.push(SmbusHost {
                    base,
                    kind: HostKind::Piix4,
                });
            }
        }
        let mut unique: Vec<(SmbusHost, Held)> = Vec::new();
        for host in hosts {
            if !unique.iter().any(|(known, _)| known.base == host.base) {
                unique.push((host, Held::default()));
            }
        }
        PortWrites {
            hosts: unique,
            config_index: [None; 2],
            windows: Vec::new(),
        }
    }

    /// Read a port. A read of a chip's base address is also when the helper
    /// asks that chip, itself, what it is and where its monitor is.
    pub fn read(&mut self, ports: &mut dyn RawPorts, port: u16) -> u8 {
        let value = ports.inb(port);
        if let Some((pair, true)) = config_pair(port)
            && matches!(
                self.config_index[pair],
                Some(CONFIG_BASE_HIGH | CONFIG_BASE_LOW)
            )
        {
            self.learn_window(ports, CONFIG_INDEX_PORTS[pair], self.config_index[pair]);
        }
        value
    }

    /// Read the chip at `index_port` -- selected logical device, ID, base --
    /// and open its monitor window if it is one the readers know. Every
    /// value comes from the chip now, back to back, not from what a client
    /// wrote or read before. The index is left as the client had it.
    fn learn_window(&mut self, ports: &mut dyn RawPorts, index_port: u16, restore: Option<u8>) {
        let mut register = |number: u8| {
            ports.outb(index_port, number);
            ports.inb(index_port + 1)
        };
        let logical_device = register(CONFIG_LOGICAL_DEVICE);
        let chip_id =
            u16::from_be_bytes([register(CONFIG_CHIP_ID_HIGH), register(CONFIG_CHIP_ID_LOW)]);
        let raw_base = u16::from_be_bytes([register(CONFIG_BASE_HIGH), register(CONFIG_BASE_LOW)]);
        if let Some(index) = restore {
            ports.outb(index_port, index);
        }
        let Some(kind) = WindowKind::of(logical_device, chip_id) else {
            return;
        };
        let base = raw_base & !(WINDOW_SIZE - 1);
        // Below 0x200 nothing is reachable at all; a window may not lie over
        // an SMBus controller, whose registers have their own rule.
        let end = base.saturating_add(WINDOW_SIZE);
        let over_host = self
            .hosts
            .iter()
            .any(|(host, _)| base < host.base.saturating_add(host.kind.size()) && host.base < end);
        if !(0x200..=0xFFFF - WINDOW_SIZE).contains(&base) || over_host {
            return;
        }
        if !self.windows.iter().any(|window| window.base == base) {
            self.windows.push(Window {
                base,
                kind,
                index: None,
            });
        }
    }

    /// Make a byte write to `port`, if the rule allows it: see the module
    /// docs for what it allows where.
    pub fn write(&mut self, ports: &mut dyn RawPorts, port: u16, value: u8) -> Result<(), String> {
        if let Some(position) = self
            .hosts
            .iter()
            .position(|(host, _)| host.offset_of(port).is_some())
        {
            return self.host_write(ports, position, port, value);
        }
        if let Some((pair, data)) = config_pair(port) {
            let index_port = CONFIG_INDEX_PORTS[pair];
            if !data {
                self.config_index[pair] = Some(value);
                ports.outb(port, value);
                return Ok(());
            }
            let register = self.config_index[pair];
            return match (register, value) {
                (Some(CONFIG_LOGICAL_DEVICE), NUVOTON_MONITOR_LDN | ITE_MONITOR_LDN)
                | (Some(CONFIG_CONTROL), ITE_LEAVE_CONFIGURATION) => {
                    // The register written is the one named here, whatever
                    // has been written to the index port since.
                    ports.outb(index_port, register.unwrap_or_default());
                    ports.outb(port, value);
                    Ok(())
                }
                _ => Err(format!(
                    "Refused writing 0x{value:02X} to Super I/O configuration register {}",
                    register.map_or("(none selected)".to_string(), |index| format!(
                        "0x{index:02X}"
                    ))
                )),
            };
        }
        if port == PMIO_INDEX_PORT {
            ports.outb(port, value);
            return Ok(());
        }
        if let Some(window) = self
            .windows
            .iter_mut()
            .find(|window| (window.base..window.base + WINDOW_SIZE).contains(&port))
        {
            let window_base = window.base;
            let refused = move || {
                Err(format!(
                    "Refused a write to 0x{port:04X} in the monitor window at 0x{window_base:04X}"
                ))
            };
            return match (port - window.base, window.kind) {
                (WINDOW_PAGE, WindowKind::NuvotonEc) => {
                    ports.outb(port, value);
                    Ok(())
                }
                (WINDOW_INDEX, _) => {
                    window.index = Some(value);
                    ports.outb(port, value);
                    Ok(())
                }
                (WINDOW_DATA, WindowKind::NuvotonBanked)
                    if window.index == Some(BANK_SELECT_REGISTER) && value <= LAST_BANK =>
                {
                    // As the bank select, whatever was written to the index since.
                    ports.outb(window.base + WINDOW_INDEX, BANK_SELECT_REGISTER);
                    ports.outb(port, value);
                    Ok(())
                }
                _ => refused(),
            };
        }
        Err(format!("Refused a write to port 0x{port:04X}"))
    }

    /// Whether a dword may be written to `port`. The transports write dwords
    /// only to CF8 and CFC, which never reach the ports here.
    pub fn check_outl(&self, port: u16) -> Result<(), String> {
        Err(format!("Refused a dword write to port 0x{port:04X}"))
    }

    fn host_write(
        &mut self,
        ports: &mut dyn RawPorts,
        position: usize,
        port: u16,
        value: u8,
    ) -> Result<(), String> {
        let (host, held) = &mut self.hosts[position];
        let base = host.base;
        match port - base {
            // Write-one-to-clear flags, INUSE_STS among them: only ever cleared.
            REG_HOST_STATUS => {
                ports.outb(port, value);
                Ok(())
            }
            // Held, not written: these reach the controller with the start.
            REG_HOST_ADDRESS => {
                held.address = Some(value);
                Ok(())
            }
            REG_HOST_COMMAND => {
                held.command = Some(value);
                Ok(())
            }
            REG_HOST_DATA0 => {
                held.data0 = Some(value);
                Ok(())
            }
            REG_HOST_DATA1 if host.kind == HostKind::I801 => {
                held.data1 = Some(value);
                Ok(())
            }
            REG_HOST_CONTROL => {
                let transfer = std::mem::take(held);
                let Some(writes) = transfer_writes(host.kind, value, &transfer) else {
                    return Err(format!(
                        "Refused an SMBus transfer at 0x{port:04X}: {}",
                        describe(value, &transfer)
                    ));
                };
                // A controller still running a transfer may yet take its
                // command or data from the registers: none is written under it.
                if ports.inb(base + REG_HOST_STATUS) & STATUS_HOST_BUSY != 0 {
                    return Err(format!(
                        "Refused an SMBus transfer at 0x{port:04X}: the controller is busy"
                    ));
                }
                for (register, value) in writes {
                    ports.outb(base + register, value);
                }
                ports.outb(port, value);
                Ok(())
            }
            _ => Err(format!(
                "Refused a write to SMBus host register 0x{port:04X}"
            )),
        }
    }
}

/// `(which pair, whether it is the data port)` for a Super I/O config port.
fn config_pair(port: u16) -> Option<(usize, bool)> {
    CONFIG_INDEX_PORTS
        .iter()
        .enumerate()
        .find_map(|(pair, index)| match port.checked_sub(*index) {
            Some(0) => Some((pair, false)),
            Some(1) => Some((pair, true)),
            _ => None,
        })
}

/// The registers a transfer started with `control` is written with, from what
/// was held for it, or `None` when the allowlists refuse that transfer.
fn transfer_writes(kind: HostKind, control: u8, held: &Held) -> Option<Vec<(u16, u8)>> {
    let (address, command) = (held.address?, held.command?);
    if control & CONTROL_START == 0 {
        return None;
    }
    let (device, read) = (address >> 1, address & 1 != 0);
    let mut writes = vec![(REG_HOST_ADDRESS, address), (REG_HOST_COMMAND, command)];
    let allowed = match (control & !CONTROL_START, read) {
        (PROTOCOL_BYTE_DATA, true) => {
            smbus_is_allowed(device, KernelSmbus::ReadByte { register: command })
        }
        (PROTOCOL_BYTE_DATA, false) => {
            let value = held.data0?;
            writes.push((REG_HOST_DATA0, value));
            smbus_is_allowed(
                device,
                KernelSmbus::WriteByte {
                    register: command,
                    value,
                },
            )
        }
        (PROTOCOL_WORD_DATA, true) => {
            smbus_is_allowed(device, KernelSmbus::ReadWord { register: command })
        }
        (PROTOCOL_BYTE, false) => {
            smbus_is_allowed(device, KernelSmbus::SendByte { value: command })
        }
        // The PCH reader's page select: a Process Call carrying the page in
        // DATA0 and nothing in DATA1, sent with the read bit set because that
        // is what gets it past SPD Write Disable. Its whole effect is the page
        // number written to MR11, which the byte write above allows too.
        (PROTOCOL_PROC_CALL, _) => {
            let (page, second) = (held.data0?, held.data1?);
            writes.push((REG_HOST_DATA0, page));
            writes.push((REG_HOST_DATA1, second));
            kind == HostKind::I801
                && SPD_HUB_ADDRESSES.contains(&device)
                && command == SPD_HUB_PAGE_REGISTER
                && page & !SPD_HUB_PAGE_MASK == 0
                && second == 0
        }
        _ => false,
    };
    allowed.then_some(writes)
}

fn describe(control: u8, held: &Held) -> String {
    let hex = |value: Option<u8>| value.map_or("--".to_string(), |value| format!("{value:02X}"));
    format!(
        "control {control:02X}, address {}, command {}, data {} {}",
        hex(held.address),
        hex(held.command),
        hex(held.data0),
        hex(held.data1)
    )
}

/// An I/O BAR from one line of a PCI function's sysfs `resource` file:
/// `start end flags`, in hex. `None` for an unassigned or memory BAR.
pub fn io_bar(line: &str) -> Option<u16> {
    const IORESOURCE_IO: u64 = 0x100;
    let mut fields = line
        .split_whitespace()
        .map(|field| u64::from_str_radix(field.trim_start_matches("0x"), 16));
    let (Some(Ok(start)), Some(Ok(_end)), Some(Ok(flags))) =
        (fields.next(), fields.next(), fields.next())
    else {
        return None;
    };
    if flags & IORESOURCE_IO == 0 || start == 0 {
        return None;
    }
    u16::try_from(start).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const PCH: u16 = 0xEFA0;

    /// Ports that remember what was written and answer reads from it, with a
    /// Super I/O behind 0x2E/0x2F answering from `config`.
    #[derive(Default)]
    struct Fake {
        latched: BTreeMap<u16, u8>,
        config: BTreeMap<u8, u8>,
        written: Vec<(u16, u8)>,
    }

    impl RawPorts for Fake {
        fn inb(&mut self, port: u16) -> u8 {
            if port == 0x2F {
                let index = self.latched.get(&0x2E).copied().unwrap_or(0);
                return self.config.get(&index).copied().unwrap_or(0xFF);
            }
            self.latched.get(&port).copied().unwrap_or(0)
        }
        fn outb(&mut self, port: u16, value: u8) {
            self.written.push((port, value));
            // A status register's flags are write-one-to-clear: a write does
            // not become what it reads.
            if [PCH, 0x0B00, 0x0B20].contains(&port) {
                return;
            }
            if port == 0x2F {
                let index = self.latched.get(&0x2E).copied().unwrap_or(0);
                self.config.insert(index, value);
            } else {
                self.latched.insert(port, value);
            }
        }
    }

    fn intel() -> PortWrites {
        PortWrites::new(
            vec![SmbusHost {
                base: PCH,
                kind: HostKind::I801,
            }],
            false,
        )
    }

    /// The writes one transfer of the transports makes, then its start.
    fn transfer(
        writes: &mut PortWrites,
        ports: &mut Fake,
        base: u16,
        setup: &[(u16, u8)],
        control: u8,
    ) -> Result<(), String> {
        writes.write(ports, base + REG_HOST_STATUS, 0x1F)?;
        for &(register, value) in setup {
            writes.write(ports, base + register, value)?;
        }
        writes.write(ports, base + REG_HOST_CONTROL, control)
    }

    #[test]
    fn the_transfers_the_readers_make_still_start() {
        let (mut writes, mut ports) = (intel(), Fake::default());
        let start = |protocol: u8| protocol | CONTROL_START;
        // A DDR5 register read, and a DDR4 thermal sensor's word read.
        let read_byte = [
            (REG_HOST_ADDRESS, (0x49 << 1) | 1),
            (REG_HOST_COMMAND, 0x31),
        ];
        assert_eq!(
            transfer(
                &mut writes,
                &mut ports,
                PCH,
                &read_byte,
                start(PROTOCOL_BYTE_DATA)
            ),
            Ok(())
        );
        let read_word = [
            (REG_HOST_ADDRESS, (0x18 << 1) | 1),
            (REG_HOST_COMMAND, 0x05),
        ];
        assert_eq!(
            transfer(
                &mut writes,
                &mut ports,
                PCH,
                &read_word,
                start(PROTOCOL_WORD_DATA)
            ),
            Ok(())
        );
        // The PMIC's telemetry selector, and DDR4's page select.
        let selector = [
            (REG_HOST_ADDRESS, 0x48 << 1),
            (REG_HOST_COMMAND, 0x30),
            (REG_HOST_DATA0, 0x80),
        ];
        assert_eq!(
            transfer(
                &mut writes,
                &mut ports,
                PCH,
                &selector,
                start(PROTOCOL_BYTE_DATA)
            ),
            Ok(())
        );
        let ddr4_page = [(REG_HOST_ADDRESS, 0x37 << 1), (REG_HOST_COMMAND, 0x00)];
        assert_eq!(
            transfer(
                &mut writes,
                &mut ports,
                PCH,
                &ddr4_page,
                start(PROTOCOL_BYTE)
            ),
            Ok(())
        );
        // The page-select Process Call, read bit set.
        let page = [
            (REG_HOST_ADDRESS, (0x51 << 1) | 1),
            (REG_HOST_COMMAND, SPD_HUB_PAGE_REGISTER),
            (REG_HOST_DATA0, 0x04),
            (REG_HOST_DATA1, 0x00),
        ];
        assert_eq!(
            transfer(
                &mut writes,
                &mut ports,
                PCH,
                &page,
                start(PROTOCOL_PROC_CALL)
            ),
            Ok(())
        );
        // What reached the controller for that last one, start last.
        let tail: Vec<(u16, u8)> = ports.written[ports.written.len() - 5..].to_vec();
        assert_eq!(
            tail,
            [
                (PCH + REG_HOST_ADDRESS, (0x51 << 1) | 1),
                (PCH + REG_HOST_COMMAND, SPD_HUB_PAGE_REGISTER),
                (PCH + REG_HOST_DATA0, 0x04),
                (PCH + REG_HOST_DATA1, 0x00),
                (PCH + REG_HOST_CONTROL, PROTOCOL_PROC_CALL | CONTROL_START),
            ]
        );
        // The INUSE_STS release.
        assert_eq!(
            writes.write(&mut ports, PCH + REG_HOST_STATUS, 0x5F),
            Ok(())
        );
    }

    #[test]
    fn a_pmic_rail_or_the_spd_array_cannot_be_written_through_the_ports() {
        // The writes a raw `outb` could once send: a PMIC's VID registers and
        // the SPD hub's EEPROM window.
        let (mut writes, mut ports) = (intel(), Fake::default());
        let start = PROTOCOL_BYTE_DATA | CONTROL_START;
        for register in [0x21, 0x25, 0x27, 0x2B] {
            let rail = [
                (REG_HOST_ADDRESS, 0x48 << 1),
                (REG_HOST_COMMAND, register),
                (REG_HOST_DATA0, 0x7F),
            ];
            assert!(
                transfer(&mut writes, &mut ports, PCH, &rail, start).is_err(),
                "{register:#x}"
            );
        }
        let eeprom = [
            (REG_HOST_ADDRESS, 0x50 << 1),
            (REG_HOST_COMMAND, 0x80),
            (REG_HOST_DATA0, 0x00),
        ];
        assert!(transfer(&mut writes, &mut ports, PCH, &eeprom, start).is_err());
        // The page register, but as two-byte addressing rather than a page.
        let addressing = [
            (REG_HOST_ADDRESS, 0x50 << 1),
            (REG_HOST_COMMAND, 0x0B),
            (REG_HOST_DATA0, 0x08),
        ];
        assert!(transfer(&mut writes, &mut ports, PCH, &addressing, start).is_err());
        // A device off the list entirely, and a block transfer to a listed one.
        let other = [
            (REG_HOST_ADDRESS, (0x69 << 1) | 1),
            (REG_HOST_COMMAND, 0x00),
        ];
        assert!(transfer(&mut writes, &mut ports, PCH, &other, start).is_err());
        let block = [(REG_HOST_ADDRESS, 0x48 << 1), (REG_HOST_COMMAND, 0x30)];
        assert!(transfer(&mut writes, &mut ports, PCH, &block, 0x14 | CONTROL_START).is_err());
        // A start before anything was held, and a host register no transport
        // touches.
        assert!(
            intel()
                .write(&mut ports, PCH + REG_HOST_CONTROL, start)
                .is_err()
        );
        assert!(
            writes.write(&mut ports, PCH + 0x0D, 0x01).is_err(),
            "AUX_CTL"
        );
        // And not one refused transfer put anything in the address, command
        // or data registers, let alone started.
        assert!(
            ports
                .written
                .iter()
                .all(|(port, _)| *port == PCH + REG_HOST_STATUS),
            "{:?}",
            ports.written
        );
    }

    #[test]
    fn the_registers_reach_the_controller_only_with_an_allowed_start() {
        // What another process -- a second helper, a kernel driver -- writes
        // between a client's requests cannot pair with what the client set up
        // here: the registers are written by the helper, all of them, at the
        // start. The client's COMMAND write on its own goes nowhere.
        let (mut writes, mut ports) = (intel(), Fake::default());
        let selector = [
            (REG_HOST_ADDRESS, 0x48 << 1),
            (REG_HOST_COMMAND, 0x30),
            (REG_HOST_DATA0, 0x80),
        ];
        writes
            .write(&mut ports, PCH + REG_HOST_COMMAND, 0x21)
            .unwrap();
        assert!(
            ports.written.is_empty(),
            "a held register was written: {:?}",
            ports.written
        );
        ports.latched.insert(PCH + REG_HOST_COMMAND, 0x21); // another master's write
        transfer(
            &mut writes,
            &mut ports,
            PCH,
            &selector,
            PROTOCOL_BYTE_DATA | CONTROL_START,
        )
        .unwrap();
        assert_eq!(ports.latched[&(PCH + REG_HOST_COMMAND)], 0x30);
    }

    #[test]
    fn nothing_held_for_one_transfer_carries_into_the_next() {
        // DATA0 written for a page select, then a read in between: the read
        // leaves its result in DATA0 (here 0x08, the two-byte addressing bit),
        // and the next page select, written without a DATA0 of its own, was
        // passed as page 3 while the hub was sent 0x08.
        let (mut writes, mut ports) = (PortWrites::new(Vec::new(), true), Fake::default());
        let start = PROTOCOL_BYTE_DATA | CONTROL_START;
        writes
            .write(&mut ports, 0x0B00 + REG_HOST_DATA0, 0x03)
            .unwrap();
        let read = [
            (REG_HOST_ADDRESS, (0x51 << 1) | 1),
            (REG_HOST_COMMAND, 0x31),
        ];
        transfer(&mut writes, &mut ports, 0x0B00, &read, start).unwrap();
        ports.latched.insert(0x0B00 + REG_HOST_DATA0, 0x08);
        let page_without_data = [(REG_HOST_ADDRESS, 0x51 << 1), (REG_HOST_COMMAND, 0x0B)];
        assert!(transfer(&mut writes, &mut ports, 0x0B00, &page_without_data, start).is_err());
        // With its own page, the page is what the hub is sent.
        let page = [
            (REG_HOST_ADDRESS, 0x51 << 1),
            (REG_HOST_COMMAND, 0x0B),
            (REG_HOST_DATA0, 0x03),
        ];
        transfer(&mut writes, &mut ports, 0x0B00, &page, start).unwrap();
        assert_eq!(ports.latched[&(0x0B00 + REG_HOST_DATA0)], 0x03);
    }

    #[test]
    fn nothing_starts_while_the_controller_is_busy() {
        // A transfer still running may take its command or data from the
        // registers late; none is written under it.
        let (mut writes, mut ports) = (intel(), Fake::default());
        ports
            .latched
            .insert(PCH + REG_HOST_STATUS, STATUS_HOST_BUSY);
        let read = [
            (REG_HOST_ADDRESS, (0x49 << 1) | 1),
            (REG_HOST_COMMAND, 0x31),
        ];
        for &(register, value) in &read {
            writes.write(&mut ports, PCH + register, value).unwrap();
        }
        assert!(
            writes
                .write(
                    &mut ports,
                    PCH + REG_HOST_CONTROL,
                    PROTOCOL_BYTE_DATA | CONTROL_START
                )
                .is_err()
        );
        assert!(ports.written.is_empty(), "{:?}", ports.written);
    }

    #[test]
    fn the_power_off_and_reset_registers_are_out_of_reach() {
        // PM1a_CNT at the usual ACPI bases on both vendors, a TCO register,
        // the FCH's PMIO data port, the EC, and windows never opened.
        let (mut writes, mut ports) = (PortWrites::new(Vec::new(), true), Fake::default());
        for port in [
            0x0804u16, 0x1804, 0x0460, 0x0400, 0x0CD7, 0x62, 0x66, 0x0290, 0x0A45,
        ] {
            assert!(writes.write(&mut ports, port, 0x20).is_err(), "{port:#x}");
        }
        assert!(writes.check_outl(0x0804).is_err());
        assert!(ports.written.is_empty());
    }

    #[test]
    fn the_fch_controllers_are_held_to_the_same_transfers() {
        let (mut writes, mut ports) = (PortWrites::new(Vec::new(), true), Fake::default());
        let read = [
            (REG_HOST_ADDRESS, (0x51 << 1) | 1),
            (REG_HOST_COMMAND, 0x31),
        ];
        assert_eq!(
            transfer(
                &mut writes,
                &mut ports,
                0x0B00,
                &read,
                PROTOCOL_BYTE_DATA | CONTROL_START
            ),
            Ok(())
        );
        let page = [
            (REG_HOST_ADDRESS, 0x51 << 1),
            (REG_HOST_COMMAND, 0x0B),
            (REG_HOST_DATA0, 0x03),
        ];
        assert_eq!(
            transfer(
                &mut writes,
                &mut ports,
                0x0B20,
                &page,
                PROTOCOL_BYTE_DATA | CONTROL_START
            ),
            Ok(())
        );
        // The PCH's Process Call is not one the FCH reader makes.
        assert!(
            transfer(
                &mut writes,
                &mut ports,
                0x0B00,
                &page,
                PROTOCOL_PROC_CALL | CONTROL_START
            )
            .is_err()
        );
        // The PMIO index takes its selector; nothing else at the FCH does.
        assert_eq!(writes.write(&mut ports, PMIO_INDEX_PORT, 0x2C), Ok(()));
        assert!(
            writes
                .write(&mut ports, 0x0C00 + REG_HOST_STATUS, 0x1F)
                .is_err()
        );
    }

    #[test]
    fn a_super_io_is_unlocked_and_read_but_never_set_up() {
        let (mut writes, mut ports) = (PortWrites::new(Vec::new(), false), Fake::default());
        // Nuvoton's key, a chip-id read, the monitor's logical device, ITE's exit.
        for (port, value) in [
            (0x2E, 0x87),
            (0x2E, 0x87),
            (0x2E, 0x20),
            (0x2E, 0x07),
            (0x2F, 0x0B),
            (0x4E, 0xAA),
        ] {
            assert_eq!(
                writes.write(&mut ports, port, value),
                Ok(()),
                "{port:#x} {value:#x}"
            );
        }
        assert_eq!(writes.write(&mut ports, 0x4E, 0x02), Ok(()));
        assert_eq!(writes.write(&mut ports, 0x4F, 0x02), Ok(()));
        // ITE's reset bit, another logical device, a base, an activation bit.
        assert!(writes.write(&mut ports, 0x4F, 0x01).is_err());
        writes.write(&mut ports, 0x2E, 0x07).unwrap();
        assert!(
            writes.write(&mut ports, 0x2F, 0x08).is_err(),
            "logical device 8"
        );
        for register in [0x60, 0x61, 0x30] {
            writes.write(&mut ports, 0x2E, register).unwrap();
            assert!(
                writes.write(&mut ports, 0x2F, 0x0A).is_err(),
                "{register:#x}"
            );
        }
    }

    #[test]
    fn the_selected_register_is_the_one_written_whatever_moved_the_index() {
        // Another process writing the index between the client's index write
        // and its data write would have sent the logical device number to,
        // say, the base address register.
        let (mut writes, mut ports) = (PortWrites::new(Vec::new(), false), Fake::default());
        writes.write(&mut ports, 0x2E, 0x07).unwrap();
        ports.latched.insert(0x2E, 0x60); // another master's index write
        writes.write(&mut ports, 0x2F, 0x0B).unwrap();
        assert_eq!(ports.config.get(&0x07), Some(&0x0B));
        assert_eq!(ports.config.get(&0x60), None);
    }

    /// A chip at 0x2E answering `chip_id`, with `device` selected and `base`
    /// as its base; then a client reading the base, as the readers do.
    fn chip(device: u8, chip_id: u16, base: u16) -> (PortWrites, Fake) {
        let mut ports = Fake {
            config: BTreeMap::from([
                (0x07, device),
                (0x20, (chip_id >> 8) as u8),
                (0x21, chip_id as u8),
                (0x60, (base >> 8) as u8),
                (0x61, base as u8),
            ]),
            ..Fake::default()
        };
        let mut writes = PortWrites::new(Vec::new(), false);
        writes.write(&mut ports, 0x2E, 0x60).unwrap();
        writes.read(&mut ports, 0x2F);
        writes.write(&mut ports, 0x2E, 0x61).unwrap();
        writes.read(&mut ports, 0x2F);
        (writes, ports)
    }

    #[test]
    fn a_monitor_window_opens_only_where_the_chip_itself_says() {
        // NCT6798D: index, and the data port only as a bank select.
        let (mut writes, mut ports) = chip(0x0B, 0xD42B, 0x0290);
        assert_eq!(
            writes.write(&mut ports, 0x0295, BANK_SELECT_REGISTER),
            Ok(())
        );
        assert_eq!(writes.write(&mut ports, 0x0296, 0x04), Ok(()));
        assert_eq!(writes.write(&mut ports, 0x0295, 0x80), Ok(()));
        assert!(
            writes.write(&mut ports, 0x0296, 0x04).is_err(),
            "after another index"
        );
        writes
            .write(&mut ports, 0x0295, BANK_SELECT_REGISTER)
            .unwrap();
        assert!(
            writes.write(&mut ports, 0x0296, 0x80).is_err(),
            "not a bank"
        );
        assert!(
            writes.write(&mut ports, 0x0294, 0x00).is_err(),
            "no page register"
        );
        // The client's index is put back where it left it.
        assert_eq!(ports.latched[&0x2E], 0x61);
        // Every other chip that reader knows, by its ID range: the MSI X299 PRO's
        // NCT6797D and the NCT6793D of the Z270 boards.
        for (chip_id, base) in [(0xD451, 0x0A20), (0xD121, 0x0290)] {
            let (mut writes, mut ports) = chip(0x0B, chip_id, base);
            for (offset, value) in [(5, BANK_SELECT_REGISTER), (6, 0x04), (5, 0x80)] {
                assert_eq!(
                    writes.write(&mut ports, base + offset, value),
                    Ok(()),
                    "{chip_id:#x}"
                );
            }
            assert!(writes.write(&mut ports, base + 6, 0x04).is_err());
        }
        // ITE: the index only.
        let (mut writes, mut ports) = chip(0x04, 0x8696, 0x0A40);
        assert_eq!(writes.write(&mut ports, 0x0A45, 0x20), Ok(()));
        writes
            .write(&mut ports, 0x0A45, BANK_SELECT_REGISTER)
            .unwrap();
        assert!(writes.write(&mut ports, 0x0A46, 0x00).is_err());
        // A chip the readers do not know, or another logical device, opens
        // nothing; nor does a base the client only claims to have read.
        let (mut writes, mut ports) = chip(0x0B, 0x1234, 0x0290);
        assert!(writes.write(&mut ports, 0x0295, 0x00).is_err());
        let (mut writes, mut ports) = chip(0x08, 0xD42B, 0x0800);
        assert!(
            writes.write(&mut ports, 0x0804, 0x00).is_err(),
            "PM1a_CNT on an AMD board"
        );
    }

    #[test]
    fn an_nct668x_ec_window_takes_its_page_and_index_but_no_data() {
        // Its data register writes EC RAM: the bank-select allowance is
        // NCT679x's alone.
        let (mut writes, mut ports) = chip(0x0B, 0xD592, 0x0A20);
        for (port, value) in [
            (0x0A24, 0xFF),
            (0x0A24, 0x01),
            (0x0A25, BANK_SELECT_REGISTER),
        ] {
            assert_eq!(writes.write(&mut ports, port, value), Ok(()), "{port:#x}");
        }
        assert!(writes.write(&mut ports, 0x0A26, 0x01).is_err());
    }

    #[test]
    fn an_io_bar_reads_from_the_resource_file() {
        assert_eq!(
            io_bar("0x000000000000efa0 0x000000000000efbf 0x0000000000040101"),
            Some(0xEFA0)
        );
        assert_eq!(
            io_bar("0x0000000000000000 0x0000000000000000 0x0000000000000000"),
            None
        );
        assert_eq!(
            io_bar("0x00000000fe010000 0x00000000fe0100ff 0x0000000000140204"),
            None,
            "a memory BAR"
        );
        assert_eq!(io_bar(""), None);
    }
}
