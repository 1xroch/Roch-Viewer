//! The privileged primitives on Linux, and what they refuse.
//!
//! This runs with `CAP_SYS_RAWIO` -- as root, or in the helper -- so the
//! project's rule that there is no general write API is enforced here rather
//! than by convention:
//!
//! * `/dev/mem` is opened read-only. A physical write has nowhere to go: the
//!   only ones the readers issue are the AMD SMN selector and data window, and
//!   those are PCI configuration registers, which are served through sysfs.
//! * RAM cannot be read. Kernels built with `CONFIG_STRICT_DEVMEM` refuse it
//!   anyway; this refuses it on the ones that are not, since nothing here has any
//!   business in it and the helper may be runnable without a password.
//! * A PCI configuration write can reach exactly those two registers, on the
//!   host bridge, and the command register of X299's memory-module bus, with
//!   nothing but a read of an SPD or its page selector. See
//!   [`imc_smbus::command_is_allowed`].
//! * The legacy ports below 0x200 are refused except the Super I/O and EC index
//!   pairs, and 0xCF8-0xCFF always are. 0xCF9 is the reset control register: one
//!   byte there restarts the machine.
//! * A port is written only where a transport writes, and only with what it
//!   writes there: an SMBus host controller starts nothing the allowlists below
//!   refuse, and the ACPI power-management block is not reachable at all. See
//!   [`crate::hardware::port_policy`].
//! * One process at a time has this access, the helper or a viewer run as root:
//!   see [`REGISTER_LOCK_PATH`].
//! * An SMBus transfer goes through the same allowlists the raw transports use.
//! * Only firmware tables can be read as files.
//!
//! Three things differ from reading through a Windows driver, each because the
//! kernel is using the same hardware:
//!
//! * **Configuration space goes through sysfs, not ECAM or CF8/CFC.** The kernel
//!   uses CF8/CFC itself for the first 256 bytes of bus 0, under a lock user
//!   space cannot take, so moving the selector under it could send one of its
//!   own writes to the wrong register. ECAM is usually refused anyway: the kernel
//!   claims it busy and `CONFIG_IO_STRICT_DEVMEM` blocks busy regions. The callers
//!   keep asking in ECAM addresses, and this translates them.
//! * **A card powered down to D3cold reads as absent.** Touching its configuration
//!   space would wake it, and on some machines a card that fails to come back
//!   blocks everything that touches it, unkillably.
//! * **SMBus transfers go through `/dev/i2c-*`** where the kernel has an adapter,
//!   so the adapter's own lock serialises them. See `intel_pch_smbus`.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::Mutex;

use super::super::pci_mcfg::{McfgAllocation, parse_mcfg};
pub use super::super::port_policy::smbus_is_allowed;
use super::super::port_policy::{HostKind, PortWrites, RawPorts, SmbusHost, io_bar};
use super::super::{Hardware, HwError, HwResult, KernelSmbus};
use crate::intel::imc_smbus;
use crate::hardware::lowlevel_io::{CF8_PORT, CFC_PORT, PCI_CONFIG_ENABLE, SMN_DATA_REG, SMN_INDEX_REG};

const PAGE_SIZE: u64 = 4096;
const IOMEM_PATH: &str = "/proc/iomem";
const MCFG_PATH: &str = "/sys/firmware/acpi/tables/MCFG";
const LOCKDOWN_PATH: &str = "/sys/kernel/security/lockdown";
/// EC RAM as the `ec_sys` module publishes it. Every byte read through this goes
/// through the kernel's EC driver and its lock; the ports themselves are that
/// driver's, and interleaving a raw transaction with it can wedge the controller.
const EC_IO_PATH: &str = "/sys/kernel/debug/ec/ec0/io";

/// The most a single physical read may ask for.
pub const MAX_PHYS_READ: usize = 1 << 22;

/// Files the helper will read, as prefixes. Firmware tables only.
pub const FIRMWARE_FILE_PREFIXES: [&str; 3] =
    ["/sys/firmware/acpi/tables/", "/sys/firmware/dmi/tables/", "/sys/class/dmi/id/"];

// linux/i2c-dev.h.
const I2C_SLAVE_FORCE: libc::c_ulong = 0x0706;
const I2C_SMBUS: libc::c_ulong = 0x0720;
// linux/i2c.h.
const I2C_SMBUS_READ: u8 = 1;
const I2C_SMBUS_WRITE: u8 = 0;
const I2C_SMBUS_BYTE: u32 = 1;
const I2C_SMBUS_BYTE_DATA: u32 = 2;
const I2C_SMBUS_WORD_DATA: u32 = 3;

/// `union i2c_smbus_data`: a byte, a word, or a 34-byte block.
#[repr(C)]
union I2cSmbusData {
    byte: u8,
    word: u16,
    block: [u8; 34],
}

/// `struct i2c_smbus_ioctl_data`.
#[repr(C)]
struct I2cSmbusIoctlData {
    read_write: u8,
    command: u8,
    size: u32,
    data: *mut I2cSmbusData,
}

/// The physical ranges the kernel calls System RAM, from `/proc/iomem`.
///
/// A process without the capability to see them gets zeros there instead, which
/// parse as an empty range and refuse nothing; but such a process could not open
/// `/dev/mem` either.
pub fn system_ram_ranges(iomem: &str) -> Vec<(u64, u64)> {
    iomem
        .lines()
        .filter_map(|line| {
            let (range, name) = line.split_once(" : ")?;
            if name.trim() != "System RAM" {
                return None;
            }
            let (first, last) = range.trim().split_once('-')?;
            let (first, last) = (u64::from_str_radix(first, 16).ok()?, u64::from_str_radix(last, 16).ok()?);
            (last > first).then_some((first, last))
        })
        .collect()
}

/// Whether `size` bytes at `address` touch any of `ranges`.
pub fn overlaps(ranges: &[(u64, u64)], address: u64, size: u64) -> bool {
    let end = address.saturating_add(size.saturating_sub(1));
    ranges.iter().any(|(first, last)| address <= *last && end >= *first)
}

/// `/dev/i2c-*` only exists with the `i2c-dev` module loaded, which most
/// distributions leave to whoever needs it, so as root this asks for it. It lasts
/// until the next boot and changes nothing on disk. The helper `rochviewer setup`
/// installs has capabilities rather than root and cannot, so that setup arranges
/// it. Without it the SMBus falls back to the raw transport.
fn load_i2c_support() {
    if !super::is_root() || std::path::Path::new("/sys/class/i2c-dev").exists() {
        return;
    }
    super::modprobe("i2c-dev");
}

/// Whether a port may be touched at all: read, or written if
/// [`PortWrites`] also agrees.
///
/// 0xCF8-0xCFF are served without touching the ports (see the module docs), and
/// nothing below 0x200 is needed but the Super I/O index pairs and the EC. What
/// lives down there includes the keyboard controller's reset line at 0x64 and
/// fast reset at 0x92; 0xCF9 is the reset control register.
pub fn port_is_allowed(port: u16) -> bool {
    if (0xCF8..=0xCFF).contains(&port) {
        return false;
    }
    port >= 0x200 || matches!(port, 0x2E | 0x2F | 0x4E | 0x4F | 0x62 | 0x66)
}

/// The SMBus host controllers on this machine, for the port-write rule, and
/// whether one of them is an AMD FCH's.
///
/// Every PCI function of the SMBus class: Intel's by the I/O BAR it decodes,
/// which is the base the PCH reader finds; AMD's and Hygon's have no BAR, and
/// the rule places them itself (see [`PortWrites::new`]).
fn smbus_hosts() -> (Vec<SmbusHost>, bool) {
    const SMBUS_CLASS: &str = "0x0c0500";
    let mut hosts = Vec::new();
    let mut amd_fch = false;
    let Ok(devices) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return (hosts, amd_fch);
    };
    for device in devices.flatten() {
        let path = device.path();
        let read = |leaf: &str| std::fs::read_to_string(path.join(leaf)).unwrap_or_default();
        if read("class").trim() != SMBUS_CLASS {
            continue;
        }
        match read("vendor").trim() {
            "0x8086" => {
                if let Some(base) = read("resource").lines().nth(4).and_then(io_bar) {
                    hosts.push(SmbusHost { base, kind: HostKind::I801 });
                }
            }
            "0x1022" | "0x1d94" => amd_fch = true,
            _ => {}
        }
    }
    (hosts, amd_fch)
}

/// Whether a path is a firmware table this will read for a client.
pub fn firmware_file_is_allowed(path: &str) -> bool {
    !path.split('/').any(|part| part == "..")
        && FIRMWARE_FILE_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
}

/// Which of X299's memory-module controllers a configuration write commands,
/// or `None` for any other register. Its function is only told from its place
/// here; [`Direct::command_memory_bus`] asks it what it is.
pub fn memory_bus_controller(location: PciFunction, register: u32) -> Option<u8> {
    if (location.segment, location.device, location.function) != (0, imc_smbus::DEVICE, imc_smbus::FUNCTION) {
        return None;
    }
    imc_smbus::CONTROLLERS.into_iter().find(|index| register == u32::from(imc_smbus::COMMAND) + 4 * u32::from(*index))
}

/// Whether a PCI configuration write is one of the two the SMN reads need.
pub fn pci_write_is_allowed(location: PciFunction, register: u32) -> bool {
    location == (PciFunction { segment: 0, bus: 0, device: 0, function: 0 })
        && (register == SMN_INDEX_REG || register == SMN_DATA_REG)
}

/// One PCI function's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PciFunction {
    pub segment: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciFunction {
    fn sysfs(&self, leaf: &str) -> String {
        format!(
            "/sys/bus/pci/devices/{:04x}:{:02x}:{:02x}.{}/{leaf}",
            self.segment, self.bus, self.device, self.function
        )
    }
}

/// Where in configuration space an ECAM address falls, or `None`.
///
/// The inverse of [`super::super::pci_mcfg::ecam_address`]: an entry's base is
/// bus 0's, and its window runs from its start bus to its end bus above that.
pub fn ecam_location(allocations: &[McfgAllocation], address: u64) -> Option<(PciFunction, u32)> {
    let entry = allocations.iter().find(|entry| {
        let first = entry.base_address + ((entry.start_bus as u64) << 20);
        let end = entry.base_address + ((entry.end_bus as u64 + 1) << 20);
        address >= first && address < end
    })?;
    let offset = address - entry.base_address;
    Some((
        PciFunction {
            segment: entry.segment,
            bus: (offset >> 20) as u8,
            device: ((offset >> 15) & 0x1F) as u8,
            function: ((offset >> 12) & 0x7) as u8,
        },
        (offset & 0xFFF) as u32,
    ))
}

/// What a CF8 value selects, or `None` with the enable bit clear.
pub fn cf8_location(cf8: u32) -> Option<(PciFunction, u32)> {
    if cf8 & PCI_CONFIG_ENABLE == 0 {
        return None;
    }
    Some((
        PciFunction {
            segment: 0,
            bus: ((cf8 >> 16) & 0xFF) as u8,
            device: ((cf8 >> 11) & 0x1F) as u8,
            function: ((cf8 >> 8) & 0x7) as u8,
        },
        cf8 & 0xFC,
    ))
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

thread_local! {
    /// `iopl` is per thread, and a thread that has not asked faults on its
    /// first `in`. Threads started before the first port access never inherit it.
    static IOPL_RAISED: Cell<bool> = const { Cell::new(false) };
}

fn raise_iopl() -> Result<(), std::io::Error> {
    // SAFETY: a plain syscall that changes nothing but this thread's I/O
    // privilege level, and which fails cleanly without CAP_SYS_RAWIO.
    if unsafe { libc::syscall(libc::SYS_iopl, 3 as libc::c_long) } == 0 { Ok(()) } else { Err(last_error()) }
}

/// Held, exclusively, by whichever process has register access, for as long
/// as it has it: the helper, or a viewer run as root.
///
/// The port rule keeps a little state about the hardware -- the monitor windows
/// it has opened, the registers a client has set up -- and checks each request
/// against it. Two helpers, each with its own, could take turns at the same
/// registers and make a pair of requests each allowed alone do together what
/// neither may: anyone who can start the helper can start two. With this held,
/// a second one refuses rather than waits, and says why.
///
/// In /run, where only root can create anything, so nobody can put a symlink
/// or a file of their own here first. Whoever can start the helper can open
/// the file the helper made and hold it themselves, which keeps the helper
/// from starting and nothing more.
pub const REGISTER_LOCK_PATH: &str = "/run/rochviewer-registers.lock";

/// Take `path`'s exclusive lock, without waiting, or say why not.
pub fn exclusive_lock(path: &str) -> Result<File, String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| format!("Could not open {path}: {error}"))?;
    // SAFETY: a descriptor this function owns, and a flag set flock accepts.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = last_error();
        return Err(if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            "Another Roch Viewer already has register access. Close it, and open this one again.".to_string()
        } else {
            format!("Could not lock {path}: {error}")
        });
    }
    Ok(file)
}

/// The ports themselves, for the port rule to make what it allows. Every port
/// it reaches has passed [`port_is_allowed`]: the rule only ever touches the
/// configuration pairs, the SMBus controllers and the monitor windows.
#[cfg(target_arch = "x86_64")]
struct Ports;

#[cfg(target_arch = "x86_64")]
impl RawPorts for Ports {
    fn inb(&mut self, port: u16) -> u8 {
        debug_assert!(port_is_allowed(port));
        // SAFETY: the caller raised the privilege level; see above for the port.
        unsafe { port::inb(port) }
    }
    fn outb(&mut self, port: u16, value: u8) {
        debug_assert!(port_is_allowed(port));
        // SAFETY: as above.
        unsafe { port::outb(port, value) }
    }
}

fn ensure_iopl() -> HwResult<()> {
    if IOPL_RAISED.with(Cell::get) {
        return Ok(());
    }
    raise_iopl().map_err(|error| HwError(format!("Could not get port access: {error}")))?;
    IOPL_RAISED.with(|raised| raised.set(true));
    Ok(())
}

#[cfg(target_arch = "x86_64")]
mod port {
    use std::arch::asm;

    // SAFETY for all four: the caller has raised the I/O privilege level and
    // checked the port. None of these touches memory.
    pub unsafe fn inb(port: u16) -> u8 {
        let value: u8;
        unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags)) };
        value
    }
    pub unsafe fn outb(port: u16, value: u8) {
        unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags)) };
    }
    pub unsafe fn inl(port: u16) -> u32 {
        let value: u32;
        unsafe { asm!("in eax, dx", in("dx") port, out("eax") value, options(nomem, nostack, preserves_flags)) };
        value
    }
    pub unsafe fn outl(port: u16, value: u32) {
        unsafe { asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags)) };
    }
}

/// The real thing: `/dev/mem`, the ports, sysfs and `/dev/i2c-*`.
pub struct Direct {
    memory: File,
    /// Physical page to the address it is mapped at. Kept for the process: a
    /// reader revisits the same few pages a thousand times a second, and a
    /// map/unmap pair per read is what made this slow on the driver.
    pages: Mutex<HashMap<u64, usize>>,
    ecam: Vec<McfgAllocation>,
    system_ram: Vec<(u64, u64)>,
    configuration: Mutex<HashMap<PciFunction, Option<File>>>,
    /// Cached writable config handles, for the functions a write may reach.
    configuration_write: Mutex<HashMap<PciFunction, File>>,
    /// What each memory-module controller's command register held before the
    /// first command given here. Held across each check and its write.
    memory_bus_idle: Mutex<HashMap<(PciFunction, u8), u32>>,
    /// Which port writes go out: see [`crate::hardware::port_policy`].
    port_writes: Mutex<PortWrites>,
    /// [`REGISTER_LOCK_PATH`], held while this exists.
    _exclusive: File,
    i2c: Mutex<HashMap<u32, File>>,
    i2c_transfer: Mutex<()>,
    /// Cached `/sys/kernel/debug/ec/ec0/io` handle and one-shot `ec_sys` probe.
    ec_probe: std::sync::Once,
    ec_file: Mutex<Option<File>>,
    /// The CF8 selector a caller believes it wrote. Kept here so the real port,
    /// which the kernel is using, is never moved.
    cf8: Mutex<u32>,
}

impl Drop for Direct {
    fn drop(&mut self) {
        // A window that went away in the middle of a transfer cannot resume the
        // firmware's polling of the modules' temperatures.
        let idle = std::mem::take(&mut *self.memory_bus_idle.lock().unwrap_or_else(|e| e.into_inner()));
        for ((location, controller), found) in idle {
            let register = u32::from(imc_smbus::COMMAND) + 4 * u32::from(controller);
            let _ = self.write_configuration_dword(location, register, imc_smbus::resting_command(found));
        }
        if let Ok(mut pages) = self.pages.lock() {
            for (_, addr) in pages.drain() {
                // SAFETY: each entry came from a successful `PAGE_SIZE` mmap
                // in `Direct::page` and is unmapped once on drop.
                unsafe {
                    libc::munmap(addr as *mut libc::c_void, PAGE_SIZE as usize);
                }
            }
        }
    }
}

impl Direct {
    /// Open everything, or say why not. Fails quickly and quietly without
    /// access, which is how an ordinary process finds out it needs the helper.
    pub fn open() -> Result<Direct, String> {
        let memory = std::fs::OpenOptions::new()
            .read(true)
            // O_SYNC is what asks for an uncached mapping. Registers must not
            // be read through the cache.
            .custom_flags(libc::O_SYNC)
            .open("/dev/mem")
            .map_err(|error| access_refused("/dev/mem", &error))?;
        raise_iopl().map_err(|error| access_refused("the I/O ports", &error))?;
        IOPL_RAISED.with(|raised| raised.set(true));
        // Only once the access is there: a process without it has nothing to
        // hold, and could not create the file anyway.
        let exclusive = exclusive_lock(REGISTER_LOCK_PATH)?;
        // Not fatal. Without it every configuration read answers as absent,
        // and the reason is that the machine has no ECAM to translate.
        let ecam = std::fs::read(MCFG_PATH).ok().and_then(|table| parse_mcfg(&table).ok()).unwrap_or_default();
        let system_ram = std::fs::read_to_string(IOMEM_PATH).map(|text| system_ram_ranges(&text)).unwrap_or_default();
        load_i2c_support();
        let (hosts, amd_fch) = smbus_hosts();
        Ok(Direct {
            memory,
            pages: Mutex::new(HashMap::new()),
            ecam,
            system_ram,
            configuration: Mutex::new(HashMap::new()),
            configuration_write: Mutex::new(HashMap::new()),
            memory_bus_idle: Mutex::new(HashMap::new()),
            port_writes: Mutex::new(PortWrites::new(hosts, amd_fch)),
            _exclusive: exclusive,
            i2c: Mutex::new(HashMap::new()),
            i2c_transfer: Mutex::new(()),
            ec_probe: std::sync::Once::new(),
            ec_file: Mutex::new(None),
            cf8: Mutex::new(0),
        })
    }

    fn page(&self, physical: u64) -> HwResult<usize> {
        let mut pages = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mapped) = pages.get(&physical) {
            return Ok(*mapped);
        }
        // SAFETY: a fresh read-only shared mapping of one page, at an address
        // the kernel chooses. The pointer is only ever read through, volatile.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE_SIZE as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                self.memory.as_raw_fd(),
                physical as libc::off_t,
            )
        };
        if mapped == libc::MAP_FAILED {
            let error = last_error();
            return Err(HwError(format!("Failed to map physical address 0x{physical:016X}: {error}")));
        }
        pages.insert(physical, mapped as usize);
        Ok(mapped as usize)
    }

    /// `size` bytes of MMIO, as aligned dwords where the size allows: MMIO
    /// decodes the access width, and a byte read of a dword register is not
    /// guaranteed to return the same bits.
    fn read_mmio(&self, address: u64, size: usize) -> HwResult<Vec<u8>> {
        let Some(end) = address.checked_add(size as u64) else {
            return Err(HwError(format!("Physical read range overflows at 0x{address:016X}+{size}")));
        };
        if overlaps(&self.system_ram, address, size as u64) {
            return Err(HwError(format!("Refused a read of system memory at 0x{address:016X}")));
        }
        let mut out = Vec::with_capacity(size);
        let as_dwords = size.is_multiple_of(4) && address.is_multiple_of(4);
        let mut at = address;
        while at < end {
            let page_start = at & !(PAGE_SIZE - 1);
            let within = (at - page_start) as usize;
            let page_end = page_start.saturating_add(PAGE_SIZE).min(end);
            let base = self.page(page_start)?;
            // SAFETY: `base` is a live one-page mapping that is never unmapped,
            // and `within` plus the count stays inside it. The loads are
            // volatile because these are registers.
            unsafe {
                let start = (base + within) as *const u8;
                let count = (page_end - at) as usize;
                if as_dwords {
                    for index in 0..count / 4 {
                        out.extend_from_slice(&std::ptr::read_volatile((start as *const u32).add(index)).to_le_bytes());
                    }
                } else {
                    for index in 0..count {
                        out.push(std::ptr::read_volatile(start.add(index)));
                    }
                }
            }
            at = page_end;
        }
        Ok(out)
    }

    /// One configuration dword. All ones for a function that is not there, or
    /// one asleep in D3cold, as a bus with nothing answering reads.
    fn read_configuration(&self, location: PciFunction, register: u32) -> HwResult<u32> {
        let is_host_bridge = location == PciFunction { segment: 0, bus: 0, device: 0, function: 0 };
        if !is_host_bridge
            && std::fs::read_to_string(location.sysfs("power_state")).is_ok_and(|state| state.trim() == "D3cold")
        {
            return Ok(u32::MAX);
        }
        let mut files = self.configuration.lock().unwrap_or_else(|e| e.into_inner());
        let file = files.entry(location).or_insert_with(|| File::open(location.sysfs("config")).ok());
        let Some(file) = file else { return Ok(u32::MAX) };
        let aligned = register & !3;
        let mut bytes = [0xFFu8; 4];
        // Short past the end: a conventional function has 256 bytes, and only
        // CAP_SYS_ADMIN is shown more than the first 64.
        let count = file
            .read_at(&mut bytes, aligned as u64)
            .map_err(|error| HwError(format!("Could not read the configuration of {location:?}: {error}")))?;
        if count < 4 {
            return Ok(u32::MAX);
        }
        Ok(u32::from_le_bytes(bytes))
    }

    fn write_configuration(&self, location: PciFunction, register: u32, value: u32) -> HwResult<()> {
        if let Some(controller) = memory_bus_controller(location, register) {
            return self.command_memory_bus(location, controller, register, value);
        }
        if !pci_write_is_allowed(location, register) {
            return Err(refused_write(location, register));
        }
        self.write_configuration_dword(location, register, value)
    }

    /// Give X299's memory-module bus a command, if it is one of its own and
    /// the function really is that controller.
    fn command_memory_bus(&self, location: PciFunction, controller: u8, register: u32, value: u32) -> HwResult<()> {
        let mut idle = self.memory_bus_idle.lock().unwrap_or_else(|e| e.into_inner());
        let found = match idle.get(&(location, controller)) {
            Some(found) => *found,
            None => {
                if self.read_configuration(location, 0)? != imc_smbus::PCI_ID {
                    return Err(refused_write(location, register));
                }
                self.read_configuration(location, register)?
            }
        };
        if found == u32::MAX || !imc_smbus::command_is_allowed(value, found) {
            return Err(refused_write(location, register));
        }
        idle.insert((location, controller), found);
        self.write_configuration_dword(location, register, value)
    }

    /// The write itself. Whoever calls this has checked it.
    fn write_configuration_dword(&self, location: PciFunction, register: u32, value: u32) -> HwResult<()> {
        let mut files = self.configuration_write.lock().unwrap_or_else(|e| e.into_inner());
        let file = match files.entry(location) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let opened = std::fs::OpenOptions::new()
                    .write(true)
                    .open(location.sysfs("config"))
                    .map_err(|error| HwError(format!("Could not open the configuration of {location:?}: {error}")))?;
                entry.insert(opened)
            }
        };
        file.write_all_at(&value.to_le_bytes(), register as u64)
            .map_err(|error| HwError(format!("Could not write the configuration of {location:?}: {error}")))
    }

    /// The adapter's device, opened the first time it is asked for.
    fn i2c_device(&self, adapter: u32) -> HwResult<i32> {
        let mut devices = self.i2c.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = devices.get(&adapter) {
            return Ok(file.as_raw_fd());
        }
        let path = format!("/dev/i2c-{adapter}");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| HwError(format!("Could not open {path}: {error}")))?;
        let descriptor = file.as_raw_fd();
        devices.insert(adapter, file);
        Ok(descriptor)
    }
}

fn refused_write(location: PciFunction, register: u32) -> HwError {
    HwError(format!("Refused a configuration write to {location:?} register 0x{register:02X}"))
}

/// What to say when the access itself is refused. Lockdown gets its own answer,
/// because no amount of privilege gets past it.
fn access_refused(what: &str, error: &std::io::Error) -> String {
    let lockdown = std::fs::read_to_string(LOCKDOWN_PATH).unwrap_or_default();
    if lockdown_is_active(&lockdown) {
        return format!(
            "The kernel is in lockdown ({}), which blocks {what} for every process, root included. \
             Secure Boot usually turns it on.",
            lockdown.trim()
        );
    }
    format!("Could not open {what}: {error}")
}

/// `[none] integrity confidentiality`: the active mode is the bracketed one.
pub fn lockdown_is_active(text: &str) -> bool {
    !text.trim().is_empty() && !text.contains("[none]")
}

impl Hardware for Direct {
    fn read_phys(&self, address: u64, size: usize) -> HwResult<Vec<u8>> {
        if size > MAX_PHYS_READ {
            return Err(HwError(format!("Refused a physical read of {size} bytes")));
        }
        if size == 0 {
            return Ok(Vec::new());
        }
        if ecam_location(&self.ecam, address).is_none() {
            return self.read_mmio(address, size);
        }
        // Configuration space, a dword at a time, however it was asked for.
        let mut out = Vec::with_capacity(size + 4);
        let mut at = address & !3;
        while (out.len() as u64) < (address & 3) + size as u64 {
            let (location, register) = ecam_location(&self.ecam, at)
                .ok_or_else(|| HwError(format!("0x{at:016X} is outside configuration space")))?;
            out.extend_from_slice(&self.read_configuration(location, register)?.to_le_bytes());
            at += 4;
        }
        let skip = (address & 3) as usize;
        Ok(out[skip..skip + size].to_vec())
    }

    fn get_phys_long(&self, address: u64) -> HwResult<u32> {
        match ecam_location(&self.ecam, address) {
            Some((location, register)) => self.read_configuration(location, register),
            None => {
                let bytes = self.read_mmio(address, 4)?;
                Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            }
        }
    }

    fn set_phys_long(&self, address: u64, value: u32) -> HwResult<()> {
        match ecam_location(&self.ecam, address) {
            Some((location, register)) => self.write_configuration(location, register, value),
            None => Err(HwError(format!("Refused a physical write to 0x{address:016X}"))),
        }
    }

    fn inb(&self, port: u16) -> HwResult<u8> {
        check_port(port)?;
        ensure_iopl()?;
        #[cfg(target_arch = "x86_64")]
        {
            // Through the rule: a read of a chip's base is when it asks the
            // chip itself where its monitor is.
            Ok(self.port_writes.lock().unwrap_or_else(|e| e.into_inner()).read(&mut Ports, port))
        }
        #[cfg(not(target_arch = "x86_64"))]
        Err(HwError("There are no I/O ports on this architecture".into()))
    }

    fn outb(&self, port: u16, value: u8) -> HwResult<()> {
        check_port(port)?;
        ensure_iopl()?;
        #[cfg(target_arch = "x86_64")]
        {
            // The rule makes the write, and whatever goes with it, itself.
            self.port_writes.lock().unwrap_or_else(|e| e.into_inner()).write(&mut Ports, port, value).map_err(HwError)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = value;
            Err(HwError("There are no I/O ports on this architecture".into()))
        }
    }

    fn inl(&self, port: u16) -> HwResult<u32> {
        if port == CF8_PORT {
            return Ok(*self.cf8.lock().unwrap_or_else(|e| e.into_inner()));
        }
        if port == CFC_PORT {
            let selected = *self.cf8.lock().unwrap_or_else(|e| e.into_inner());
            return match cf8_location(selected) {
                Some((location, register)) => self.read_configuration(location, register),
                None => Ok(u32::MAX),
            };
        }
        check_port(port)?;
        ensure_iopl()?;
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: the privilege level is raised and the port is checked.
            Ok(unsafe { port::inl(port) })
        }
        #[cfg(not(target_arch = "x86_64"))]
        Err(HwError("There are no I/O ports on this architecture".into()))
    }

    fn outl(&self, port: u16, value: u32) -> HwResult<()> {
        if port == CF8_PORT {
            *self.cf8.lock().unwrap_or_else(|e| e.into_inner()) = value;
            return Ok(());
        }
        if port == CFC_PORT {
            let selected = *self.cf8.lock().unwrap_or_else(|e| e.into_inner());
            let Some((location, register)) = cf8_location(selected) else { return Ok(()) };
            return self.write_configuration(location, register, value);
        }
        check_port(port)?;
        self.port_writes.lock().unwrap_or_else(|e| e.into_inner()).check_outl(port).map_err(HwError)?;
        ensure_iopl()?;
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: the privilege level is raised and the port is checked.
            unsafe { port::outl(port, value) };
            Ok(())
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = value;
            Err(HwError("There are no I/O ports on this architecture".into()))
        }
    }

    fn is_driver_open(&self) -> bool {
        true
    }

    fn read_firmware_file(&self, path: &str) -> HwResult<Vec<u8>> {
        if !firmware_file_is_allowed(path) {
            return Err(HwError(format!("Refused to read {path}")));
        }
        std::fs::read(path).map_err(|error| HwError(format!("Could not read {path}: {error}")))
    }

    fn kernel_smbus(&self, adapter: u32, address: u8, transfer: KernelSmbus) -> HwResult<u16> {
        if !smbus_is_allowed(address, transfer) {
            return Err(HwError(format!("Refused the SMBus transfer {transfer:?} at 0x{address:02X}")));
        }
        // Held across the transfer: the slave address is state on the descriptor,
        // and another thread must not change it between these two calls.
        let device = self.i2c_device(adapter)?;
        let _transfer = self.i2c_transfer.lock().unwrap_or_else(|e| e.into_inner());
        // FORCE, because the kernel's spd5118 driver holds the SPD hubs. Going
        // through the adapter is still what serialises this against it.
        // SAFETY: an fd of ours and an integer argument.
        if unsafe { libc::ioctl(device, I2C_SLAVE_FORCE, address as libc::c_ulong) } < 0 {
            return Err(HwError(format!("Could not address 0x{address:02X}: {}", last_error())));
        }
        let mut data = I2cSmbusData { block: [0; 34] };
        let (read_write, command, size) = match transfer {
            KernelSmbus::ReadByte { register } => (I2C_SMBUS_READ, register, I2C_SMBUS_BYTE_DATA),
            KernelSmbus::ReadWord { register } => (I2C_SMBUS_READ, register, I2C_SMBUS_WORD_DATA),
            KernelSmbus::WriteByte { register, value } => {
                data.byte = value;
                (I2C_SMBUS_WRITE, register, I2C_SMBUS_BYTE_DATA)
            }
            // Send Byte carries its one byte in the command.
            KernelSmbus::SendByte { value } => (I2C_SMBUS_WRITE, value, I2C_SMBUS_BYTE),
        };
        let mut request = I2cSmbusIoctlData { read_write, command, size, data: &mut data };
        // SAFETY: `request` and the union it points at are live locals of the
        // layouts the ioctl documents.
        if unsafe { libc::ioctl(device, I2C_SMBUS, &mut request as *mut I2cSmbusIoctlData) } < 0 {
            return Err(HwError(format!("SMBus transfer at 0x{address:02X} failed: {}", last_error())));
        }
        // SAFETY: every bit pattern of the union is valid for a u16, and the
        // block was zeroed first.
        Ok(match transfer {
            KernelSmbus::ReadByte { .. } => unsafe { data.byte as u16 },
            KernelSmbus::ReadWord { .. } => unsafe { data.word },
            _ => 0,
        })
    }

    fn kernel_ec_byte(&self, register: u8) -> HwResult<u8> {
        self.ec_probe.call_once(|| {
            if !std::path::Path::new(EC_IO_PATH).exists() && super::is_root() {
                // Lasts until the next boot and is read-only unless asked otherwise.
                super::modprobe("ec_sys");
            }
        });
        let mut slot = self.ec_file.lock().unwrap_or_else(|e| e.into_inner());
        let file = match slot.as_ref() {
            Some(file) => file,
            None => {
                let opened = File::open(EC_IO_PATH)
                    .map_err(|error| HwError(format!("Could not open {EC_IO_PATH}: {error}")))?;
                slot.insert(opened)
            }
        };
        let mut byte = [0u8];
        match file.read_at(&mut byte, register as u64) {
            Ok(1) => Ok(byte[0]),
            Ok(_) => Err(HwError(format!("{EC_IO_PATH} has no register 0x{register:02X}"))),
            Err(error) => Err(HwError(format!("Could not read EC register 0x{register:02X}: {error}"))),
        }
    }
}

fn check_port(port: u16) -> HwResult<()> {
    if port_is_allowed(port) { Ok(()) } else { Err(HwError(format!("Refused access to port 0x{port:04X}"))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOCATION: McfgAllocation =
        McfgAllocation { base_address: 0xC000_0000, segment: 0, start_bus: 0, end_bus: 255 };

    const IOMEM: &str = "\
00000000-00000fff : Reserved
00001000-0009efff : System RAM
000a0000-000fffff : Reserved
00100000-5fffffff : System RAM
  1a000000-1b7fffff : Kernel code
c0000000-cfffffff : PCI ECAM 0000 [bus 00-ff]
fedc0000-fedcffff : pnp 00:04
100000000-107fffffff : System RAM
";

    #[test]
    fn system_memory_is_found_and_refused() {
        let ranges = system_ram_ranges(IOMEM);
        assert_eq!(ranges, vec![(0x1000, 0x9EFFF), (0x10_0000, 0x5FFF_FFFF), (0x1_0000_0000, 0x10_7FFF_FFFF)]);
        assert!(overlaps(&ranges, 0x10_0000, 4), "the first byte");
        assert!(overlaps(&ranges, 0x5FFF_FFFF, 1), "the last byte");
        assert!(overlaps(&ranges, 0xFFFF_FFFC, 8), "a read running into it");
        assert!(!overlaps(&ranges, 0xFEDC_0000, 4), "MCHBAR");
        assert!(!overlaps(&ranges, 0x6000_0000, 4), "just past it");
    }

    #[test]
    fn an_iomem_this_process_may_not_see_refuses_nothing() {
        // Without the capability every address reads as zero, and the process
        // could not open /dev/mem to use the answer anyway.
        assert_eq!(system_ram_ranges("00000000-00000000 : System RAM\n"), vec![]);
    }

    #[test]
    fn a_second_holder_of_register_access_is_refused() {
        let path = std::env::temp_dir().join(format!("rochviewer-lock-test-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let first = exclusive_lock(path).unwrap();
        assert!(exclusive_lock(path).unwrap_err().starts_with("Another Roch Viewer"));
        drop(first);
        assert!(exclusive_lock(path).is_ok());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_reset_ports_can_never_be_reached() {
        for port in [0xCF9u16, 0x64, 0x92, 0x60, 0x70, 0x20, 0xA0] {
            assert!(!port_is_allowed(port), "{port:#x}");
        }
    }

    #[test]
    fn the_ports_the_readers_use_are_reachable() {
        for port in [0x2Eu16, 0x2F, 0x4E, 0x4F, 0x62, 0x66, 0x290, 0x295, 0xA45, 0xCD6, 0xCD7, 0xB00, 0x5000, 0xEFA0] {
            assert!(port_is_allowed(port), "{port:#x}");
        }
    }

    #[test]
    fn the_config_ports_are_never_touched_for_real() {
        for port in 0xCF8u16..=0xCFF {
            assert!(!port_is_allowed(port), "{port:#x}");
        }
    }

    #[test]
    fn an_ecam_address_comes_apart_into_its_function_and_register() {
        // The Z890's SMBus function, as the search reads it.
        let (location, register) = ecam_location(&[ALLOCATION], 0xC000_0000 + (0x80 << 20) + (0x1F << 15) + (4 << 12) + 0x20).unwrap();
        assert_eq!(location, PciFunction { segment: 0, bus: 0x80, device: 0x1F, function: 4 });
        assert_eq!(register, 0x20);
        assert_eq!(location.sysfs("config"), "/sys/bus/pci/devices/0000:80:1f.4/config");
    }

    #[test]
    fn mmio_is_not_mistaken_for_configuration_space() {
        // MCHBAR, above the ECAM window here.
        assert_eq!(ecam_location(&[ALLOCATION], 0xFEDC_0000), None);
        assert_eq!(ecam_location(&[ALLOCATION], 0xBFFF_FFFF), None);
        assert!(ecam_location(&[ALLOCATION], 0xCFFF_FFFF).is_some());
        assert_eq!(ecam_location(&[ALLOCATION], 0xD000_0000), None);
    }

    #[test]
    fn a_partial_allocation_ends_where_its_buses_do() {
        // The base is bus 0's: an entry for buses 0x10-0x1F starts 0x10 buses
        // above it, as pci_mcfg::ecam_address computes the addresses asked.
        let entry = McfgAllocation { base_address: 0xE000_0000, segment: 1, start_bus: 0x10, end_bus: 0x1F };
        assert_eq!(ecam_location(&[entry], 0xE000_0000), None);
        let (location, _) = ecam_location(&[entry], 0xE000_0000 + (0x10 << 20)).unwrap();
        assert_eq!((location.segment, location.bus), (1, 0x10));
        assert_eq!(ecam_location(&[entry], 0xE000_0000 + (0x20 << 20)), None);
        let asked = crate::hardware::pci_mcfg::ecam_address(&entry, 0x1A, 3, 1, 0x44).unwrap();
        let (location, register) = ecam_location(&[entry], asked).unwrap();
        assert_eq!((location.bus, location.device, location.function, register), (0x1A, 3, 1, 0x44));
    }

    #[test]
    fn cf8_decodes_as_the_port_would() {
        let (location, register) = cf8_location(0x8000_FC20).unwrap();
        assert_eq!(location, PciFunction { segment: 0, bus: 0, device: 0x1F, function: 4 });
        assert_eq!(register, 0x20);
        assert_eq!(cf8_location(0x0000_FC20), None);
    }

    #[test]
    fn a_config_write_reaches_only_the_smn_window() {
        let host = PciFunction { segment: 0, bus: 0, device: 0, function: 0 };
        assert!(pci_write_is_allowed(host, 0x60));
        assert!(pci_write_is_allowed(host, 0x64));
        assert!(!pci_write_is_allowed(host, 0x04), "the command register");
        assert!(!pci_write_is_allowed(host, 0x68));
        assert!(!pci_write_is_allowed(PciFunction { function: 1, ..host }, 0x60));
        assert!(!pci_write_is_allowed(PciFunction { bus: 1, ..host }, 0x60));
    }

    #[test]
    fn the_memory_bus_is_commanded_only_where_it_is() {
        let bus = PciFunction { segment: 0, bus: 0x16, device: 30, function: 5 };
        assert_eq!(memory_bus_controller(bus, 0x9c), Some(0));
        assert_eq!(memory_bus_controller(bus, 0xa0), Some(1));
        // The other uncore root bus some boards number differently.
        assert_eq!(memory_bus_controller(PciFunction { bus: 0x64, ..bus }, 0x9c), Some(0));
        for register in (0..0x1000).step_by(4).filter(|register| !matches!(register, 0x9c | 0xa0)) {
            assert_eq!(memory_bus_controller(bus, register), None, "0x{register:02X}");
        }
        assert_eq!(memory_bus_controller(bus, 0x9d), None, "part of the register");
        assert_eq!(memory_bus_controller(PciFunction { function: 4, ..bus }, 0x9c), None);
        assert_eq!(memory_bus_controller(PciFunction { device: 31, ..bus }, 0x9c), None);
        assert_eq!(memory_bus_controller(PciFunction { segment: 1, ..bus }, 0x9c), None);
        // The rule for everything else does not let it through either.
        assert!(!pci_write_is_allowed(bus, 0x9c));
    }

    #[test]
    fn the_smbus_allowlists_hold_on_this_path_too() {
        // The one PMIC selector, and no rail.
        assert!(smbus_is_allowed(0x48, KernelSmbus::WriteByte { register: 0x30, value: 5 }));
        for register in [0x21, 0x25, 0x27, 0x2B, 0x31] {
            assert!(!smbus_is_allowed(0x48, KernelSmbus::WriteByte { register, value: 5 }), "{register:#x}");
        }
        // Nothing can be written to an SPD hub through here but its page number:
        // not its EEPROM window, and not a value that is not a page.
        assert!(smbus_is_allowed(0x50, KernelSmbus::WriteByte { register: 0x0B, value: 7 }));
        assert!(!smbus_is_allowed(0x50, KernelSmbus::WriteByte { register: 0x0B, value: 8 }));
        for register in [0x00, 0x0A, 0x0C, 0x80, 0xFF] {
            assert!(!smbus_is_allowed(0x50, KernelSmbus::WriteByte { register, value: 0 }), "{register:#x}");
        }
        assert!(smbus_is_allowed(0x50, KernelSmbus::ReadByte { register: 0x80 }));
        assert!(!smbus_is_allowed(0x77, KernelSmbus::ReadByte { register: 0 }));
        assert!(smbus_is_allowed(0x18, KernelSmbus::ReadWord { register: 5 }));
        assert!(!smbus_is_allowed(0x50, KernelSmbus::ReadWord { register: 5 }));
        // Only DDR4's two fixed page selectors, only as zero.
        assert!(smbus_is_allowed(0x36, KernelSmbus::SendByte { value: 0 }));
        assert!(!smbus_is_allowed(0x36, KernelSmbus::SendByte { value: 1 }));
        assert!(!smbus_is_allowed(0x50, KernelSmbus::SendByte { value: 0 }));
    }

    #[test]
    fn only_firmware_tables_can_be_read_as_files() {
        assert!(firmware_file_is_allowed("/sys/firmware/acpi/tables/MCFG"));
        assert!(firmware_file_is_allowed("/sys/firmware/dmi/tables/DMI"));
        assert!(firmware_file_is_allowed("/sys/class/dmi/id/board_serial"));
        assert!(!firmware_file_is_allowed("/etc/shadow"));
        assert!(!firmware_file_is_allowed("/sys/firmware/dmi/tables/../../../../etc/shadow"));
    }

    #[test]
    fn lockdown_reads_from_the_bracketed_mode() {
        assert!(!lockdown_is_active("[none] integrity confidentiality\n"));
        assert!(lockdown_is_active("none [integrity] confidentiality\n"));
        assert!(!lockdown_is_active(""));
    }
}
