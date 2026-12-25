// Roch Viewer -- a read-only memory-controller and timing viewer.
// Copyright (C) 2026 Roch Studio
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

//! What the graphics card reports about itself.
//!
//! CPU-Z's Graphics tab is part reading and part database. This module ships the
//! reading half, from three sources that need no driver of our own: the adapter's
//! PNP device id for what the card is, and NVAPI and NVML for what it holds.
//!
//! The NVAPI entry points are not in NVIDIA's published header -- they are
//! resolved by ID through nvapi_QueryInterface, the same way GPU-Z and HWiNFO
//! reach them -- so every value was checked against CPU-Z's report for this card
//! before being trusted:
//!
//! ```text
//!     board GIGABYTE (subsystem 0x1458), revision A1, AD104-A, 5888 cores,
//!     12282 MB of GDDR6X by Micron on a 192-bit bus.
//! ```
//!
//! All of them agreed, and the two a second interface also answers (cores, via
//! NVML; bus width, via GetRamBusWidth) agreed with themselves as well.
//!
//! Two values on that tab cannot be read at all: ROP and TM unit counts, which
//! have no entry point on this driver, and a chip's SKU, which has none anywhere.
//! Neither is shown. The code name is the one the driver reports -- the core
//! family, "AD104" -- rather than a SKU a table would have to claim.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_ulong, c_void};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use libloading::os::windows::{
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, Library,
};
#[cfg(not(windows))]
use libloading::os::unix::Library;
use regex::Regex;

use crate::memo::Memo;
use crate::numfmt;
use crate::system_identity::{
    AdapterIdentity, PCI_EXPRESS_CAPABILITY, PciLocation, parse_pnp_identity, pci_capability, pci_config_dword, trim_spaces,
};
use crate::wmi_util;

pub const NVIDIA_VENDOR_ID: u16 = 0x10DE;

/// PCI subsystem vendors, i.e. who assembled the board. 0x1458 is measured on
/// this bench, where CPU-Z names it GIGABYTE Technology; the rest are the other
/// major add-in-board vendors. Unlisted vendors print their ID rather than a
/// guess, as elsewhere in this project.
pub const BOARD_VENDORS: &[(u16, &str)] = crate::system_identity::BOARD_VENDORS;

/// Bench-verified NVIDIA PCI device IDs -> (marketing chip cut, ROP count fallback),
/// shared with Roch GPU. Applied only when live NVAPI answers and its reported chip family
/// matches, so an unlisted card or offline driver never borrows another card's specs.
const NVIDIA_PARTS: &[(u16, &str, u32)] = &[
    (0x2684, "AD102-300", 176),
    (0x2704, "AD103-300", 112),
    (0x2782, "AD104-400", 80),
    (0x2786, "AD104-250", 64),
    (0x2C05, "GB203-300", 96),
    (0x2D04, "GB206-300", 48),
];

/// NVML architecture -> process node, keyed on the architecture because that is
/// what the node is a property of. 8 is Ada, measured here against CPU-Z's 4 nm;
/// the others are the neighbouring client architectures. A datacentre part of
/// the same generation can be built on a different node, so an unlisted
/// architecture reports nothing.
pub const NVML_ARCHITECTURE_NODES: &[(u32, &str)] = &[
    (6, "12 nm"),  // Turing
    (7, "8 nm"),   // Ampere, GA10x client
    (8, "4 nm"),   // Ada -- verified against CPU-Z on this bench
    (10, "4 nm"),  // Blackwell, GB20x client
];

/// NVAPI's memory type and maker enumerations, neither of which is published.
/// Memory type values a bench has returned are named, each beside what CPU-Z or GPU-Z
/// read from the same card: 15 and 10 with GDDR6X by Micron, and 16 and 6 on
/// an RTX 5070 Ti (GB203) whose GPU-Z line reads "GDDR7 (Hynix)". The first
/// measurement contradicted the ordering these enumerations are usually quoted
/// with, which is why nothing here is filled in from memory -- an unmeasured
/// code prints as itself.
pub const NVAPI_RAM_TYPES: &[(u32, &str)] = &[
    (1, "SDRAM"),
    (2, "DDR1"),
    (3, "DDR2"),
    (4, "GDDR2"),
    (5, "GDDR3"),
    (6, "GDDR4"),
    (7, "DDR3"),
    (8, "GDDR5"),
    (9, "LPDDR2"),
    (10, "GDDR5X"),
    (14, "GDDR6"),
    (15, "GDDR6X"),
    (16, "GDDR7"),
];
pub const NVAPI_RAM_MAKERS: &[(u32, &str)] = &[(1, "Samsung"), (6, "SK hynix"), (10, "Micron")];

pub const NVAPI_QUERIES: &[(&str, u32)] = &[
    ("initialize", 0x0150E828),
    ("enum_gpus", 0xE5AC921F),
    ("core_count", 0xC7026A87),
    ("short_name", 0xD988F0F3),
    ("ram_type", 0x57F7CAAC),
    ("ram_maker", 0x42AEA16A),
    ("ram_bus_width", 0x7975C581),
    ("frame_buffer_kb", 0x46FBEB03),
    // Core voltage. Undocumented, like the four above it, and confirmed the
    // same way: it returns 960000 uV where HWiNFO reads 0.960 V on this card.
    ("core_voltage", 0x465F9BCF),
    // The temperature sensors behind the public one, as LibreHardwareMonitor
    // and Roch GPU read them.
    ("thermal_sensors", 0x65FE3AAD),
    // Published in NVIDIA's nvapi_interface.h.
    ("pci_bus", 0x1BE0B8E5),
    ("pci_ids", 0x2DDFB66E),
    ("rop_count", 0xFDC129FA),
    ("clock_frequencies", 0xDCB616C3),
];

// The entry point shapes. The Python built each CFUNCTYPE once rather than per
// call, because a CFUNCTYPE is a type and rebuilding it on every read cost more
// than the call it wrapped; here they are types to begin with. NVAPI is
// __cdecl, which on x64 is the one calling convention there is.
type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *mut c_void;
type StatusFn = unsafe extern "C" fn() -> i32;
type EnumFn = unsafe extern "C" fn(*mut *mut c_void, *mut u32) -> i32;
type UintOutFn = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;
type TextOutFn = unsafe extern "C" fn(*mut c_void, *mut c_char) -> i32;
type StructOutFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PciIdsFn = unsafe extern "C" fn(*mut c_void, *mut u32, *mut u32, *mut u32, *mut u32) -> i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NvidiaPciKey {
    bus: u32,
    device_id: u32,
    subsystem_id: u32,
}

#[derive(Clone, Copy)]
struct NvapiPciDevice {
    key: NvidiaPciKey,
    handle: usize,
    revision: u32,
}

/// The core-voltage status block: the value, with padding either side.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvapiVoltStatus {
    version: u32,
    flags: u32,
    unknown1: [u32; 8],
    value_uv: u32,
    unknown2: [u32; 8],
}

// 76 bytes, as ctypes sized it; the version word below is built from this.
const _: () = assert!(std::mem::size_of::<NvapiVoltStatus>() == 76);

/// The temperature sensors: 32 slots in 1/256 C, the ones asked for in `mask`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvapiThermalSensors {
    version: u32,
    mask: u32,
    reserved: [i32; 8],
    temperatures: [i32; 32],
}

const _: () = assert!(std::mem::size_of::<NvapiThermalSensors>() == 168);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvapiClockDomain {
    is_present: u32,
    frequency_khz: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvapiClockFrequencies {
    version: u32,
    clock_type: u32,
    domains: [NvapiClockDomain; 32],
}

const _: () = assert!(std::mem::size_of::<NvapiClockFrequencies>() == 264);
const NVAPI_CLOCK_DOMAIN_GRAPHICS: usize = 0;
const NVAPI_CLOCK_DOMAIN_MEMORY: usize = 4;

/// "PCI\VEN_10DE&DEV_2786&SUBSYS_40C61458&REV_A1\4&256A0AA8&0&0008"
static PNP_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)VEN_([0-9A-F]{4})&DEV_([0-9A-F]{4})&SUBSYS_([0-9A-F]{4})([0-9A-F]{4})&REV_([0-9A-F]{2})",
    )
    .expect("the PNP identity pattern is valid")
});

/// What the card reports, keyed by field ("code_name", "memory_size", ...),
/// as display strings. Missing keys mean the card did not answer.
pub type GpuInfo = BTreeMap<&'static str, String>;

/// Live readings keyed by row name ("GPU Clock", "GPU Temperature", ...).
pub type GpuSensors = BTreeMap<&'static str, String>;

static CACHE: Memo<GpuInfo> = Memo::new();

/// Load a vendor library the way ctypes does on Python 3.8 and later: the
/// application directory, System32 and the added DLL directories for a bare
/// name -- not the current directory or PATH -- and a full path as given.
///
/// Kept loaded for the life of the process once it has loaded, as ctypes
/// keeps every library it loads: NVAPI is initialised and never unloaded,
/// and freeing the library under it would pull its code out from under the
/// session the voltage row keeps. A failed load is tried again next time,
/// as constructing the ctypes library again did.
fn load_library(name: &'static str) -> Result<&'static Library, String> {
    static LOADED: Mutex<Vec<(&'static str, &'static Library)>> = Mutex::new(Vec::new());
    let mut loaded = LOADED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, library)) = loaded.iter().find(|(known, _)| *known == name) {
        return Ok(library);
    }
    let library = open_library(name)?;
    let library: &'static Library = Box::leak(Box::new(library));
    loaded.push((name, library));
    Ok(library)
}

#[cfg(windows)]
fn open_library(name: &str) -> Result<Library, String> {
    let mut flags = LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;
    if name.contains('\\') || name.contains('/') {
        flags |= LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR;
    }
    // SAFETY: loading a vendor library runs its initialisation routines,
    // which is what loading it in the Python did too; nothing else is
    // assumed about it here.
    unsafe { Library::load_with_flags(name, flags) }.map_err(|error| error.to_string())
}

#[cfg(not(windows))]
fn open_library(name: &str) -> Result<Library, String> {
    // SAFETY: loading a vendor library runs its initialisation routines; nothing
    // else is assumed about it here.
    unsafe { Library::new(name) }.map_err(|error| error.to_string())
}

/// One export of `library` as the function type `T`, or `None`.
fn symbol<T: Copy>(library: &Library, name: &str) -> Option<T> {
    // SAFETY: every caller names `T` as the export's documented signature, a
    // plain function pointer the size of FARPROC (libloading checks the size).
    unsafe { library.get::<T>(name) }.ok().map(|found| *found)
}

/// A NUL-terminated buffer as Python's `buffer.value.decode("ascii",
/// "ignore").strip()`.
fn c_text(buffer: &[u8]) -> String {
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    let text: String = buffer[..end].iter().filter(|b| b.is_ascii()).map(|b| *b as char).collect();
    trim_spaces(&text).to_string()
}

/// Ask WMI for the display adapters, when the caller has not already.
fn own_pnp_device_ids() -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    for adapter in wmi_util::query("Win32_VideoController")? {
        let name = adapter.str_or_empty("Name");
        let name = trim_spaces(&name);
        if !name.is_empty() && !name.contains("Basic Display") {
            found.push(adapter.str_or_empty("PNPDeviceID"));
        }
    }
    Ok(found)
}

/// The display adapter's PCI identity, or `None`.
///
/// Read from the PNP device id Windows already holds, which carries all four
/// fields: vendor, device, subsystem and revision. Walking PCI configuration
/// space for the same four cost a map/unmap pair per dword across 64
/// functions, and returned the first VGA-class device it found -- the
/// integrated graphics, on a machine that has both.
///
/// The ids are taken from the caller where it has them. Opening a WMI
/// connection of our own costs about 90 ms, and the one caller in this
/// project has already queried and cached that class for the card's name.
///
/// The NVIDIA adapter is the one wanted, wherever it sits in the list. WMI
/// lists adapters in no promised order, and an integrated GPU with its driver
/// installed -- a Ryzen's Radeon Graphics, an Intel UHD -- listed before the
/// GeForce made the vendor check below refuse the whole card. Without an
/// NVIDIA adapter the first one stands, and is refused there as before.
fn adapter_identity(pnp_device_ids: Option<&[String]>) -> Option<AdapterIdentity> {
    let own;
    let ids = match pnp_device_ids {
        Some(ids) => ids,
        None => {
            own = own_pnp_device_ids().ok()?;
            &own
        }
    };
    let identities: Vec<AdapterIdentity> = ids.iter().filter_map(|id| parse_pnp_identity(&PNP_IDENTITY, id)).collect();
    identities.iter().find(|identity| identity.vendor_id == NVIDIA_VENDOR_ID).or(identities.first()).copied()
}

#[cfg(test)]
thread_local! {
    /// The nvapi_QueryInterface a test stands in for the real one.
    static TEST_NVAPI: std::cell::Cell<Option<QueryInterfaceFn>> = const { std::cell::Cell::new(None) };
    /// What `nvml_query` answers on a test thread.
    static TEST_NVML: std::cell::RefCell<Option<Box<dyn Fn() -> Result<NvmlFacts, String>>>> =
        const { std::cell::RefCell::new(None) };
}

/// The handful of NVAPI entry points this module uses.
struct Nvapi {
    /// Entry point addresses by name, for the ones the driver resolved.
    resolved: HashMap<&'static str, usize>,
    gpus: Vec<usize>,
}

impl Nvapi {
    fn open() -> Result<Nvapi, String> {
        #[cfg(test)]
        {
            match TEST_NVAPI.with(|slot| slot.get()) {
                Some(query) => Nvapi::resolve(query),
                None => Err("NVAPI is not loaded in unit tests".into()),
            }
        }
        #[cfg(not(test))]
        {
            // The Linux driver ships the same interface under its own name, from release 525 on. It
            // leaves out a few entry points Windows has, which read as not answering.
            const NAME: &str = if cfg!(windows) { "nvapi64.dll" } else { "libnvidia-api.so.1" };
            let library = load_library(NAME)?;
            let query: QueryInterfaceFn = symbol(library, "nvapi_QueryInterface")
                .ok_or_else(|| format!("{NAME} has no nvapi_QueryInterface"))?;
            Nvapi::resolve(query)
        }
    }

    fn resolve(query: QueryInterfaceFn) -> Result<Nvapi, String> {
        let mut resolved = HashMap::new();
        for (name, identifier) in NVAPI_QUERIES {
            // SAFETY: nvapi_QueryInterface takes an interface id and returns
            // an address or null; it has no other requirement.
            let pointer = unsafe { query(*identifier) };
            if !pointer.is_null() {
                resolved.insert(*name, pointer as usize);
            }
        }
        if !resolved.contains_key("initialize") || !resolved.contains_key("enum_gpus") {
            return Err("NVAPI is present but its entry points are not".into());
        }
        // SAFETY: the address was resolved for NvAPI_Initialize, which takes
        // nothing and returns a status.
        let initialize: StatusFn = unsafe { std::mem::transmute(resolved["initialize"]) };
        // SAFETY: as above; the call has no arguments.
        if unsafe { initialize() } != 0 {
            return Err("NvAPI_Initialize failed".into());
        }
        let mut handles = [std::ptr::null_mut::<c_void>(); 64];
        let mut count = 0u32;
        // SAFETY: NvAPI_EnumPhysicalGPUs fills an array of 64 handles (its
        // NVAPI_MAX_PHYSICAL_GPUS) and a count; both are live locals.
        let enum_gpus: EnumFn = unsafe { std::mem::transmute(resolved["enum_gpus"]) };
        // SAFETY: see above.
        let status = unsafe { enum_gpus(handles.as_mut_ptr(), &mut count) };
        if status != 0 || count == 0 || count as usize > handles.len() {
            return Err("no NVIDIA GPU enumerated".into());
        }
        let gpus: Vec<_> = handles[..count as usize].iter()
            .filter(|handle| !handle.is_null())
            .map(|&handle| handle as usize)
            .collect();
        if gpus.is_empty() {
            return Err("no NVIDIA GPU enumerated".into());
        }
        Ok(Nvapi { resolved, gpus })
    }

    /// Call an entry point shaped (handle, uint32*), or return `None`.
    fn unsigned(&self, gpu: usize, name: &str) -> Option<u32> {
        let pointer = *self.resolved.get(name)?;
        // SAFETY: every name asked for here is an entry point of the
        // (handle, uint32*) shape, resolved by its interface id.
        let call: UintOutFn = unsafe { std::mem::transmute(pointer) };
        let mut value = 0u32;
        // SAFETY: the handle came from NvAPI_EnumPhysicalGPUs and `value` is
        // a live local.
        let status = unsafe { call(gpu as *mut c_void, &mut value) };
        // A negative status is NVAPI reporting the call unsupported on this
        // part; the out parameter is meaningless then and must not be used.
        if status != 0 { None } else { Some(value) }
    }

    fn pci_device(&self, handle: usize) -> Option<NvapiPciDevice> {
        let bus = self.unsigned(handle, "pci_bus")?;
        let pointer = *self.resolved.get("pci_ids")?;
        // SAFETY: the pointer is NvAPI_GPU_GetPCIIdentifiers from NVIDIA's
        // interface table. The handle and all four outputs are valid.
        let read: PciIdsFn = unsafe { std::mem::transmute(pointer) };
        let (mut device_id, mut subsystem_id, mut revision, mut external) = (0, 0, 0, 0);
        let status = unsafe { read(handle as *mut c_void, &mut device_id, &mut subsystem_id, &mut revision, &mut external) };
        let key = NvidiaPciKey { bus, device_id, subsystem_id };
        (status == 0).then_some(NvapiPciDevice { key, handle, revision })
    }

    /// The card NVML's first one is, in NVAPI's own order. The two order cards
    /// differently, so with more than one the PCI identity decides, and a card
    /// not found by it goes without rather than showing another's readings.
    fn device_for(&self, nvml_card: Option<NvidiaPciKey>) -> Option<usize> {
        let devices: Vec<_> = self.gpus.iter().filter_map(|&handle| self.pci_device(handle)).collect();
        match nvml_card {
            Some(key) if !devices.is_empty() => {
                matching_nvapi_device(key, std::iter::once(key), &devices).map(|device| device.handle)
            }
            // Nothing to compare: the only card there is, or none.
            _ => (self.gpus.len() == 1).then(|| self.gpus[0]),
        }
    }

    /// The core rail in microvolts, or `None`.
    ///
    /// Shaped (handle, struct*) rather than the uint-out shape above, so it
    /// does not go through `unsigned()`. The struct is the layout the open
    /// implementations use: version, flags, eight words this does not read,
    /// the value, and eight more. Version is size with 1 in the high half,
    /// which is how every NVAPI struct carries its version.
    fn core_voltage_uv(&self, gpu: usize) -> Option<u32> {
        let pointer = *self.resolved.get("core_voltage")?;
        let mut status = NvapiVoltStatus {
            version: std::mem::size_of::<NvapiVoltStatus>() as u32 | (1 << 16),
            ..NvapiVoltStatus::default()
        };
        // SAFETY: the address was resolved for the core-voltage entry point,
        // of the (handle, struct*) shape.
        let call: StructOutFn = unsafe { std::mem::transmute(pointer) };
        // SAFETY: the handle came from NvAPI_EnumPhysicalGPUs and `status` is
        // a live, versioned block of the size its version word states.
        if unsafe { call(gpu as *mut c_void, (&mut status as *mut NvapiVoltStatus).cast()) } != 0 {
            return None;
        }
        if status.value_uv == 0 { None } else { Some(status.value_uv) }
    }

    /// The hot spot and the memory junction in Celsius, each `None` where the
    /// card has no such sensor or this driver keeps it back.
    ///
    /// Which slot is which depends on the generation, NVML's `architecture`
    /// (LibreHardwareMonitor's table, checked by Roch GPU on Ada and
    /// Blackwell). Blackwell answers with two slots and no hot spot among them.
    fn hidden_temperatures(&self, gpu: usize, architecture: Option<u32>) -> (Option<f64>, Option<f64>) {
        let (hot_spot, memory) = match architecture {
            Some(10) => (None, Some(2)),
            Some(8) => (Some(1), Some(7)),
            Some(6 | 7) => (Some(1), Some(9)),
            _ => return (None, None),
        };
        let read = |slot: usize| {
            let pointer = *self.resolved.get("thermal_sensors")?;
            let mut sensors = NvapiThermalSensors {
                version: std::mem::size_of::<NvapiThermalSensors>() as u32 | (2 << 16),
                // The driver refuses a mask with a bit past its last sensor, so
                // no more is asked for than the slot itself needs.
                mask: (1 << (slot + 1)) - 1,
                ..NvapiThermalSensors::default()
            };
            // SAFETY: resolved for the thermal-sensor entry point, of the
            // (handle, struct*) shape.
            let call: StructOutFn = unsafe { std::mem::transmute(pointer) };
            // SAFETY: the handle came from NvAPI_EnumPhysicalGPUs and `sensors`
            // is a live, versioned block of the size its version word states.
            if unsafe { call(gpu as *mut c_void, (&mut sensors as *mut NvapiThermalSensors).cast()) } != 0 {
                return None;
            }
            let celsius = f64::from(sensors.temperatures[slot]) / 256.0;
            // 255 is an absent sensor's answer.
            (celsius > 0.0 && celsius < 200.0).then_some(celsius)
        };
        (hot_spot.and_then(read), memory.and_then(read))
    }

    /// Call an entry point shaped (handle, char*), or return `None`.
    fn text(&self, gpu: usize, name: &str) -> Option<String> {
        let pointer = *self.resolved.get(name)?;
        // SAFETY: every name asked for here is an entry point of the
        // (handle, char*) shape, resolved by its interface id.
        let call: TextOutFn = unsafe { std::mem::transmute(pointer) };
        let mut buffer = [0u8; 64];
        // SAFETY: NVAPI's short strings are NvAPI_ShortString, 64 bytes,
        // which is what `buffer` holds.
        if unsafe { call(gpu as *mut c_void, buffer.as_mut_ptr().cast()) } != 0 {
            return None;
        }
        let text = c_text(&buffer);
        if text.is_empty() { None } else { Some(text) }
    }

    /// Stock clock frequencies via `NvAPI_GPU_GetAllClockFrequencies` (type 1 = base, 2 = boost).
    fn clock_frequencies(&self, gpu: usize, clock_type: u32) -> Option<NvapiClockFrequencies> {
        let pointer = *self.resolved.get("clock_frequencies")?;
        let mut clocks = NvapiClockFrequencies {
            version: std::mem::size_of::<NvapiClockFrequencies>() as u32 | (2 << 16),
            clock_type,
            ..NvapiClockFrequencies::default()
        };
        // SAFETY: resolved for NvAPI_GPU_GetAllClockFrequencies (handle, struct*).
        let call: StructOutFn = unsafe { std::mem::transmute(pointer) };
        // SAFETY: handle came from NvAPI_EnumPhysicalGPUs and clocks carries its V2 version word.
        if unsafe { call(gpu as *mut c_void, (&mut clocks as *mut NvapiClockFrequencies).cast()) } != 0 {
            return None;
        }
        Some(clocks)
    }
}

/// nvmlMemory_t and nvmlBAR1Memory_t: both are three 64-bit totals.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

const _: () = assert!(std::mem::size_of::<NvmlMemory>() == 24);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

const _: () = assert!(std::mem::size_of::<NvmlUtilization>() == 8);

/// nvmlFanSpeedInfo_v1_t.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlFanSpeed {
    version: u32,
    fan: u32,
    rpm: u32,
}

const _: () = assert!(std::mem::size_of::<NvmlFanSpeed>() == 12);

const NVML_PCIE_UTIL_TX_BYTES: i32 = 0;
const NVML_PCIE_UTIL_RX_BYTES: i32 = 1;
const NVML_FI_DEV_PCIE_REPLAY_ROLLOVER_COUNTER: u32 = 95;

#[repr(C)]
union NvmlCounterValue {
    unsigned_int: u32,
    unsigned_long: c_ulong,
    unsigned_long_long: u64,
}

/// Native nvmlFieldValue_t layout for retrieving unsigned counters.
#[repr(C)]
struct NvmlCounterField {
    field_id: u32,
    scope_id: u32,
    timestamp: i64,
    latency: i64,
    value_type: i32,
    status: i32,
    value: NvmlCounterValue,
}

const _: () = assert!(std::mem::size_of::<NvmlCounterField>() == 40);

impl NvmlCounterField {
    fn counter(&self) -> Option<u64> {
        if self.status != 0 {
            return None;
        }
        // SAFETY: NVML reports the active union member in value_type when
        // the query succeeded. Only its unsigned integer types are read.
        unsafe {
            match self.value_type {
                1 => Some(self.value.unsigned_int as u64),
                2 => Some(self.value.unsigned_long as u64),
                3 => Some(self.value.unsigned_long_long),
                _ => None,
            }
        }
    }
}

/// The public nvmlPciInfo_t layout used by nvmlDeviceGetPciInfo_v3.
#[repr(C)]
#[derive(Default)]
struct NvmlPciInfo {
    legacy_bus_id: [u8; 16],
    domain: u32,
    bus: u32,
    device: u32,
    device_id: u32,
    subsystem_id: u32,
    bus_id: [u8; 32],
}

impl NvmlPciInfo {
    fn key(&self) -> NvidiaPciKey {
        NvidiaPciKey { bus: self.bus, device_id: self.device_id, subsystem_id: self.subsystem_id }
    }

    fn location(&self) -> Option<PciLocation> {
        if self.domain != 0 {
            return None;
        }
        let bus_id = c_text(&self.bus_id);
        let function = u8::from_str_radix(bus_id.rsplit_once('.')?.1, 16).ok()?;
        let bus = u8::try_from(self.bus).ok()?;
        let device = u8::try_from(self.device).ok()?;
        (device < 32 && function < 8).then_some((bus, device, function))
    }

    fn verified_location(&self) -> Option<PciLocation> {
        let (bus, device, function) = self.location()?;
        let matches = pci_config_dword(device, function, 0, bus)? == self.device_id
            && pci_config_dword(device, function, 0x2c, bus)? == self.subsystem_id;
        matches.then_some((bus, device, function))
    }
}

const _: () = assert!(std::mem::size_of::<NvmlPciInfo>() == 68);

type NvmlStatusFn = unsafe extern "C" fn() -> i32;
type NvmlCountFn = unsafe extern "C" fn(*mut u32) -> i32;
type NvmlSystemTextFn = unsafe extern "C" fn(*mut c_char, u32) -> i32;
type NvmlHandleByIndexFn = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
type NvmlDeviceUintFn = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;
type NvmlClockEventMaskFn = unsafe extern "C" fn(*mut c_void, *mut u64) -> i32;
type NvmlVideoUtilizationFn = unsafe extern "C" fn(*mut c_void, *mut u32, *mut u32) -> i32;
type NvmlDeviceKindUintFn = unsafe extern "C" fn(*mut c_void, i32, *mut u32) -> i32;
type NvmlDeviceTextFn = unsafe extern "C" fn(*mut c_void, *mut c_char, u32) -> i32;
type NvmlDeviceMemoryFn = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> i32;
type NvmlDeviceUtilizationFn = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> i32;
type NvmlFanSpeedFn = unsafe extern "C" fn(*mut c_void, *mut NvmlFanSpeed) -> i32;
type NvmlDevicePciFn = unsafe extern "C" fn(*mut c_void, *mut NvmlPciInfo) -> i32;
type NvmlDeviceFieldValuesFn = unsafe extern "C" fn(*mut c_void, i32, *mut NvmlCounterField) -> i32;

/// The loaded NVML library.
struct Nvml {
    library: &'static Library,
}

impl Nvml {
    /// An export by name. A missing one is an error, as the attribute lookup
    /// raised in the Python: callers decide how far that error reaches.
    fn function<T: Copy>(&self, name: &str) -> Result<T, String> {
        symbol(self.library, name).ok_or_else(|| format!("nvml.dll has no {name}"))
    }

    fn device(&self, index: u32) -> Option<usize> {
        let by_index: NvmlHandleByIndexFn = self.function("nvmlDeviceGetHandleByIndex_v2").ok()?;
        let mut handle = std::ptr::null_mut();
        // SAFETY: NVML is initialized and handle is a valid out pointer.
        (unsafe { by_index(index, &mut handle) } == 0 && !handle.is_null()).then_some(handle as usize)
    }

    fn device_text<const N: usize>(&self, device: usize, symbol: &str) -> Option<String> {
        let read: NvmlDeviceTextFn = self.function(symbol).ok()?;
        let mut buffer = [0u8; N];
        // SAFETY: the device came from NVML and the call sees the actual buffer length.
        if unsafe { read(device as *mut c_void, buffer.as_mut_ptr().cast(), N as u32) } != 0 {
            return None;
        }
        let text = c_text(&buffer);
        (!text.is_empty()).then_some(text)
    }

    fn device_pci_info(&self, device: usize) -> Option<NvmlPciInfo> {
        let read: NvmlDevicePciFn = self.function("nvmlDeviceGetPciInfo_v3").ok()?;
        let mut info = NvmlPciInfo::default();
        // SAFETY: the device came from NVML and info has the native v3 layout.
        if unsafe { read(device as *mut c_void, &mut info) } != 0 {
            return None;
        }
        Some(info)
    }

    fn device_uint(&self, device: usize, symbol: &str) -> Option<u32> {
        let read: NvmlDeviceUintFn = self.function(symbol).ok()?;
        let mut value = 0;
        // SAFETY: the device came from NVML and the output value is a live u32.
        (unsafe { read(device as *mut c_void, &mut value) } == 0).then_some(value)
    }

    fn clock_event_mask(&self, device: usize, symbol: &str, legacy_symbol: &str) -> Option<u64> {
        let read: NvmlClockEventMaskFn = self.function(symbol).or_else(|_| self.function(legacy_symbol)).ok()?;
        let mut mask = 0;
        // SAFETY: both NVML exports take a device and a writable unsigned long long.
        (unsafe { read(device as *mut c_void, &mut mask) } == 0).then_some(mask)
    }

    fn video_utilization(&self, device: usize, symbol: &str) -> Option<u32> {
        let read: NvmlVideoUtilizationFn = self.function(symbol).ok()?;
        let mut percent = 0;
        let mut sampling_period_us = 0;
        // SAFETY: NVML receives its own device handle and two writable unsigned ints.
        (unsafe { read(device as *mut c_void, &mut percent, &mut sampling_period_us) } == 0 && percent <= 100)
            .then_some(percent)
    }

    fn device_kind_uint(&self, device: usize, symbol: &str, selector: i32) -> Option<u32> {
        let read: NvmlDeviceKindUintFn = self.function(symbol).ok()?;
        let mut value = 0;
        // SAFETY: this is an initialized NVML device with a documented
        // selector and a writable u32 output.
        (unsafe { read(device as *mut c_void, selector, &mut value) } == 0).then_some(value)
    }

    /// The first fan's speed, from driver 565 on.
    fn fan_rpm(&self, device: usize) -> Option<u32> {
        let read: NvmlFanSpeedFn = self.function("nvmlDeviceGetFanSpeedRPM").ok()?;
        let mut speed = NvmlFanSpeed {
            version: std::mem::size_of::<NvmlFanSpeed>() as u32 | (1 << 24),
            ..NvmlFanSpeed::default()
        };
        // SAFETY: the device came from NVML and `speed` is a live v1 block.
        (unsafe { read(device as *mut c_void, &mut speed) } == 0).then_some(speed.rpm)
    }

    fn max_operating_temperature(&self, device: usize) -> Option<u32> {
        const NVML_TEMPERATURE_THRESHOLD_GPU_MAX: i32 = 3;
        self.device_kind_uint(device, "nvmlDeviceGetTemperatureThreshold", NVML_TEMPERATURE_THRESHOLD_GPU_MAX)
            .filter(|celsius| (1..=150).contains(celsius))
    }

    fn current_pcie_link(&self, device: usize) -> Option<String> {
        let generation = self.device_uint(device, "nvmlDeviceGetCurrPcieLinkGeneration")?;
        let width = self.device_uint(device, "nvmlDeviceGetCurrPcieLinkWidth")?;
        (generation != 0 && width != 0).then(|| pcie_link_text(generation, width))
    }

    fn pcie_replay_rollovers(&self, device: usize) -> Option<u64> {
        let read: NvmlDeviceFieldValuesFn = self.function("nvmlDeviceGetFieldValues").ok()?;
        let mut field = NvmlCounterField {
            field_id: NVML_FI_DEV_PCIE_REPLAY_ROLLOVER_COUNTER,
            scope_id: 0,
            timestamp: 0,
            latency: 0,
            value_type: 0,
            status: -1,
            value: NvmlCounterValue { unsigned_long_long: 0 },
        };
        // SAFETY: NVML has a valid device and a one-element field array.
        if unsafe { read(device as *mut c_void, 1, &mut field) } != 0 {
            return None;
        }
        field.counter()
    }

    fn device_memory_total(&self, device: usize, symbol: &str) -> Option<u64> {
        let read: NvmlDeviceMemoryFn = self.function(symbol).ok()?;
        let mut memory = NvmlMemory::default();
        // SAFETY: both memory structs used here have the same three-u64 layout.
        (unsafe { read(device as *mut c_void, &mut memory) } == 0 && memory.total != 0).then_some(memory.total)
    }

    fn driver_version(&self) -> Result<Option<String>, String> {
        let read: NvmlSystemTextFn = self.function("nvmlSystemGetDriverVersion")?;
        let mut buffer = [0u8; 80];
        // SAFETY: the array holds the advertised number of bytes.
        let value = (unsafe { read(buffer.as_mut_ptr().cast(), buffer.len() as u32) } == 0)
            .then(|| c_text(&buffer));
        Ok(value.filter(|text| !text.is_empty()))
    }
}

/// The NVML library, or `None`.
///
/// On PATH for a normal driver install, and under NVSMI for the older
/// layout that did not put it there.
fn load_nvml() -> Option<Nvml> {
    if cfg!(test) {
        // Unit tests never load a vendor library.
        return None;
    }
    // NVML is the same interface on Linux, with the driver.
    #[cfg(windows)]
    const NAMES: [&str; 2] = ["nvml.dll", "C:\\Program Files\\NVIDIA Corporation\\NVSMI\\nvml.dll"];
    #[cfg(not(windows))]
    const NAMES: [&str; 2] = ["libnvidia-ml.so.1", "libnvidia-ml.so"];
    for name in NAMES {
        if let Ok(library) = load_library(name) {
            return Some(Nvml { library });
        }
    }
    None
}

/// What NVML reports about the first GPU.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NvmlFacts {
    pub driver_version: Option<String>,
    pub architecture: Option<u32>,
    pub vbios_version: Option<String>,
    /// The fastest link generation and negotiated lane width: (generation, width).
    pub pcie_link: Option<(u32, u32)>,
    pub bar1_total: Option<u64>,
    pub frame_buffer_total: Option<u64>,
    pub default_power_limit_mw: Option<u32>,
    pub pci_address: Option<String>,
    pub pci_device_id: Option<u32>,
    pub pci_subsystem_id: Option<u32>,
    pub num_cores: Option<u32>,
    pub memory_bus_width: Option<u32>,
    pub model_name: Option<String>,
}

impl NvmlFacts {
    fn pci_key(&self) -> Option<NvidiaPciKey> {
        let bus = u32::from_str_radix(self.pci_address.as_deref()?.rsplit(':').nth(1)?, 16).ok()?;
        Some(NvidiaPciKey { bus, device_id: self.pci_device_id?, subsystem_id: self.pci_subsystem_id.unwrap_or(0) })
    }
}

pub const NVML_VBIOS_LENGTH: usize = 32;

/// What NVML reports about the first GPU.
///
/// Opened once for everything wanted from it: each init/shutdown pair costs
/// more than all the calls between them.
///
/// An error only when the library is there and has no nvmlInit_v2: that
/// lookup sat outside the Python's try, so it failed the whole card read.
fn nvml_query() -> Result<NvmlFacts, String> {
    #[cfg(test)]
    {
        let faked = TEST_NVML.with(|slot| slot.borrow().as_ref().map(|answer| answer()));
        if let Some(answer) = faked {
            return answer;
        }
    }
    let Some(nvml) = load_nvml() else {
        return Ok(NvmlFacts::default());
    };
    let init: NvmlStatusFn = nvml.function("nvmlInit_v2")?;
    // SAFETY: nvmlInit_v2 takes nothing and returns a status.
    if unsafe { init() } != 0 {
        return Ok(NvmlFacts::default());
    }
    let mut found = NvmlFacts::default();
    // An NVML too old for one of these exports raises rather than returning
    // a status. Whatever was gathered before that still stands.
    let _ = nvml_gather(&nvml, &mut found);
    if let Ok(shutdown) = nvml.function::<NvmlStatusFn>("nvmlShutdown") {
        // SAFETY: paired with the successful nvmlInit_v2 above.
        unsafe {
            shutdown();
        }
    }
    Ok(found)
}

/// The body of [`nvml_query`]: each optional NVML export is tried independently so a missing
/// export on an older driver never aborts subsequent fields.
fn nvml_gather(nvml: &Nvml, found: &mut NvmlFacts) -> Result<(), String> {
    found.driver_version = nvml.driver_version().ok().flatten();

    let Some(handle) = nvml.device(0) else {
        return Ok(());
    };

    found.architecture = nvml.device_uint(handle, "nvmlDeviceGetArchitecture");
    found.vbios_version = nvml.device_text::<NVML_VBIOS_LENGTH>(handle, "nvmlDeviceGetVbiosVersion");
    found.model_name = nvml.device_text::<96>(handle, "nvmlDeviceGetName");
    found.num_cores = nvml.device_uint(handle, "nvmlDeviceGetNumGpuCores").filter(|&v| v != 0);
    found.memory_bus_width = nvml.device_uint(handle, "nvmlDeviceGetMemoryBusWidth").filter(|&v| v != 0);
    found.default_power_limit_mw = nvml
        .device_uint(handle, "nvmlDeviceGetPowerManagementDefaultLimit")
        .filter(|&mw| mw > 0);

    if let Some(pci) = nvml.device_pci_info(handle) {
        let raw = c_text(&pci.bus_id);
        let addr = normalize_pci_address(&raw);
        if !addr.is_empty() {
            found.pci_address = Some(addr);
        }
        if pci.device_id != 0 {
            found.pci_device_id = Some(pci.device_id);
        }
        if pci.subsystem_id != 0 {
            found.pci_subsystem_id = Some(pci.subsystem_id);
        }
    }

    // Maximum generation (link drops to Gen 1 at idle) paired with negotiated current width,
    // falling back to max width only when current width is unavailable (matching Roch GPU: NVML's
    // max_width reports x16 even for an x8 card or an x8/x4 slot).
    let generation = nvml.device_uint(handle, "nvmlDeviceGetMaxPcieLinkGeneration").unwrap_or(0);
    let width = nvml
        .device_uint(handle, "nvmlDeviceGetCurrPcieLinkWidth")
        .filter(|&w| w != 0)
        .or_else(|| nvml.device_uint(handle, "nvmlDeviceGetMaxPcieLinkWidth").filter(|&w| w != 0))
        .unwrap_or(0);
    if generation != 0 && width != 0 {
        found.pcie_link = Some((generation, width));
    }

    // Resizable BAR, without touching a BAR register.
    if let (Some(bar1), Some(memory)) = (
        nvml.device_memory_total(handle, "nvmlDeviceGetBAR1MemoryInfo"),
        nvml.device_memory_total(handle, "nvmlDeviceGetMemoryInfo"),
    ) {
        found.bar1_total = Some(bar1);
        found.frame_buffer_total = Some(memory);
    }
    Ok(())
}

/// "PCIe 5.0 x16", the way GPU-Z's bus interface line writes it.
pub fn pcie_link_text(generation: u32, width: u32) -> String {
    format!("PCIe {generation}.0 x{width}")
}

fn resizable_bar_state(bar1: Option<u64>, frame_buffer: Option<u64>) -> Option<&'static str> {
    let (bar1, frame_buffer) = (bar1?, frame_buffer?);
    if bar1 == 0 || frame_buffer == 0 {
        return None;
    }
    // The aperture is a power of two. The driver's usable frame buffer can
    // be slightly larger or smaller than the nearest aperture size.
    Some(if bar1 as u128 * 10 >= frame_buffer as u128 * 9 { "Enabled" } else { "Disabled" })
}

fn named(table: &[(u32, &str)], code: Option<u32>, prefix: &str) -> Option<String> {
    let code = code?;
    Some(
        table
            .iter()
            .find(|(known, _)| *known == code)
            .map(|(_, name)| name.to_string())
            .unwrap_or_else(|| format!("{prefix} {code}")),
    )
}

fn board_vendor_text(vendor: u16) -> Option<String> {
    if vendor == 0 || vendor == u16::MAX {
        return None;
    }
    Some(
        BOARD_VENDORS
            .iter()
            .find(|(id, _)| *id == vendor)
            .map(|(_, name)| name.to_string())
            .unwrap_or_else(|| format!("0x{vendor:04X}")),
    )
}

/// GPU-Z's device id: `10DE 2782 - 19DA 5696`.
pub(crate) fn format_device_id(vendor: u16, device: u16, subsys_vendor: u16, subsys_device: u16) -> Option<String> {
    if vendor == 0 || device == 0 {
        return None;
    }
    if subsys_vendor == 0 || subsys_vendor == u16::MAX {
        Some(format!("{vendor:04X} {device:04X}"))
    } else {
        Some(format!("{vendor:04X} {device:04X} - {subsys_vendor:04X} {subsys_device:04X}"))
    }
}

fn format_device_id_words(vendor_device: u32, subsystem: u32) -> Option<String> {
    format_device_id(
        (vendor_device & 0xFFFF) as u16,
        (vendor_device >> 16) as u16,
        (subsystem & 0xFFFF) as u16,
        (subsystem >> 16) as u16,
    )
}

/// Normalize NVML's 8-digit domain `00000000:01:00.0` to standard 4-digit `0000:01:00.0`.
pub(crate) fn normalize_pci_address(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(short) = trimmed.strip_prefix("0000")
        && short.len() == 12
        && short.as_bytes()[4] == b':'
    {
        return short.to_ascii_lowercase();
    }
    trimmed.to_ascii_lowercase()
}

fn tmus_for(cores: u32, code: &str) -> u32 {
    if cores == 0 {
        return 0;
    }
    let upper = code.to_ascii_uppercase();
    if upper.starts_with("GB") || upper.starts_with("AD") || upper.starts_with("GA") || upper.starts_with("GH") {
        cores / 32
    } else if upper.starts_with("TU") || upper.starts_with("GP") || upper.starts_with("GM") || upper.starts_with("GV") {
        cores / 16
    } else if upper.starts_with("GK") {
        cores / 12
    } else {
        0
    }
}

fn clocks_text(base_mhz: f64, boost_mhz: f64) -> Option<String> {
    match (base_mhz > 0.0, boost_mhz > 0.0) {
        (true, true) => Some(format!("{} / {} MHz", base_mhz.round(), boost_mhz.round())),
        (true, false) => Some(format!("{} MHz", base_mhz.round())),
        (false, true) => Some(format!("{} MHz boost", boost_mhz.round())),
        (false, false) => None,
    }
}

fn fill_rate_text(rops: u32, tmus: u32, boost_mhz: f64) -> Option<String> {
    if rops == 0 || tmus == 0 || boost_mhz <= 0.0 {
        return None;
    }
    Some(format!(
        "{:.1} GPixel/s / {:.1} GTexel/s",
        rops as f64 * boost_mhz / 1000.0,
        tmus as f64 * boost_mhz / 1000.0
    ))
}

fn bandwidth_text(transfers_mt_s: f64, bus_bits: u32) -> Option<String> {
    if transfers_mt_s <= 0.0 || bus_bits == 0 {
        return None;
    }
    Some(format!("{:.1} GB/s", transfers_mt_s * bus_bits as f64 / 8.0 / 1000.0))
}

fn technology_from_code(code: &str) -> Option<&'static str> {
    let upper = code.to_ascii_uppercase();
    if upper.starts_with("GA100") {
        Some("7 nm")
    } else if upper.starts_with("GB") || upper.starts_with("AD") || upper.starts_with("GH") {
        Some("4 nm")
    } else if upper.starts_with("GA") {
        Some("8 nm")
    } else if upper.starts_with("TU") || upper.starts_with("GV") {
        Some("12 nm")
    } else {
        None
    }
}

/// What the card reports, as a map of display strings.
///
/// Cached: none of it changes while the machine runs, and the callers are row
/// getters that run at startup and again on every Advanced window tick.
/// Missing keys mean the card did not answer, and callers show nothing rather
/// than a placeholder.
///
/// `pnp_device_ids` are the display adapters' PNP ids when the caller has
/// them already; `None` asks WMI.
pub fn read_gpu(refresh: bool, pnp_device_ids: Option<&[String]>) -> GpuInfo {
    if !refresh {
        if let Some(cached) = CACHE.get() {
            return cached;
        }
    }
    let found = read_gpu_uncached(pnp_device_ids).unwrap_or_default();
    // Written on every exit, including the failed ones. Cached only on success,
    // a machine whose driver lacks one export would repeat the whole probe --
    // two DLL loads and an NVAPI init -- for all thirteen rows, every second.
    CACHE.set(found.clone());
    found
}

/// Forget the cached card (`_CACHE[:] = []`), for tests and identity resets.
pub fn clear_cache() {
    CACHE.clear();
}

fn read_gpu_uncached(pnp_device_ids: Option<&[String]>) -> Result<GpuInfo, String> {
    let mut found = GpuInfo::new();
    let pci = adapter_identity(pnp_device_ids);
    if let Some(pci) = pci {
        if pci.vendor_id != NVIDIA_VENDOR_ID {
            // An AMD or Intel card: the board vendors below are add-in-board
            // makers who ship both brands, and NVAPI will not answer for it, so
            // reporting half a row would be reporting someone else's card.
            return Ok(found);
        }
        found.insert("revision", format!("{:02X}", pci.revision));
        if let Some(vendor) = board_vendor_text(pci.subsystem_vendor_id) {
            found.insert("board_manufacturer", vendor);
        }
        if let Some(id) = format_device_id(pci.vendor_id, pci.device_id, pci.subsystem_vendor_id, pci.subsystem_device_id) {
            found.insert("device_id", id);
        }
    }

    let nvml = nvml_query()?;
    let nvml_card = nvml.pci_key();
    if let Some(version) = nvml.driver_version.filter(|text| !text.is_empty()) {
        found.insert("driver_version", version);
    }
    let node = nvml.architecture.and_then(|architecture| {
        if architecture == 7 && nvml.model_name.as_deref().is_some_and(|n| n.contains("A100")) {
            return Some("7 nm");
        }
        NVML_ARCHITECTURE_NODES.iter().find(|(known, _)| *known == architecture).map(|(_, node)| *node)
    });
    if let Some(node) = node {
        found.insert("technology", node.to_string());
    }
    if let Some(vbios) = nvml.vbios_version.filter(|text| !text.is_empty()) {
        found.insert("vbios_version", vbios);
    }
    if let Some((generation, width)) = nvml.pcie_link.filter(|(generation, _)| *generation != 0) {
        found.insert("pcie_link", pcie_link_text(generation, width));
    }
    if let Some(state) = resizable_bar_state(nvml.bar1_total, nvml.frame_buffer_total) {
        found.insert("resizable_bar", state.into());
    }
    if let Some(mw) = nvml.default_power_limit_mw.filter(|&v| v > 0) {
        found.insert("tdp", format!("{} W", (mw as f64 / 1000.0).round()));
    }
    if let Some(addr) = nvml.pci_address.filter(|text| !text.is_empty()) {
        found.insert("pci_address", addr);
    }
    if !found.contains_key("device_id")
        && let Some(dev_word) = nvml.pci_device_id
        && let Some(id) = format_device_id_words(dev_word, nvml.pci_subsystem_id.unwrap_or(0))
    {
        found.insert("device_id", id);
    }
    if let Some(cores) = nvml.num_cores {
        found.insert("cores", cores.to_string());
    }
    if let Some(width) = nvml.memory_bus_width {
        found.insert("bus_width", format!("{width} bits"));
    }
    if let Some(fb) = nvml.frame_buffer_total.filter(|&bytes| bytes > 0) {
        found.insert("memory_size", format!("{} GB", numfmt::round_int(fb as f64 / (1024.0 * 1024.0 * 1024.0))));
    }

    let Ok(nvapi) = Nvapi::open() else {
        return Ok(found);
    };
    let dev_id = pci.map(|p| p.device_id).or_else(|| nvml.pci_device_id.map(|w| (w >> 16) as u16));
    if let Some(gpu) = nvapi.device_for(nvml_card) {
        gather_nvapi(&nvapi, gpu, dev_id, &mut found);
    }
    Ok(found)
}

fn gather_nvapi(nvapi: &Nvapi, gpu: usize, pci_device_id: Option<u16>, found: &mut GpuInfo) {
    let part = pci_device_id.and_then(|id| NVIDIA_PARTS.iter().find(|&&(dev, _, _)| dev == id).copied());
    // Refine the driver's family name (e.g. "AD104-A") to the verified marketing cut ("AD104-400")
    // when the reported family prefix matches the verified PCI device ID, matching Roch GPU.
    let code_name = nvapi.text(gpu, "short_name").map(|raw| {
        if let Some((_, sku, _)) = part {
            let family = sku.split('-').next().unwrap_or(sku);
            if raw.to_ascii_uppercase().starts_with(&family.to_ascii_uppercase()) {
                return sku.to_string();
            }
        }
        raw
    });
    if let Some(ref code) = code_name {
        found.insert("code_name", code.clone());
        if let Some(node) = technology_from_code(code) {
            found.insert("technology", node.to_string());
        }
    }
    let cores = nvapi.unsigned(gpu, "core_count").filter(|&c| c != 0);
    if let Some(cores) = cores {
        found.insert("cores", cores.to_string());
    }
    let total_cores = cores.or_else(|| found.get("cores").and_then(|s| s.parse::<u32>().ok())).unwrap_or(0);
    let rops = nvapi
        .unsigned(gpu, "rop_count")
        .filter(|&r| r != 0)
        .or_else(|| part.map(|(_, _, r)| r))
        .unwrap_or(0);
    let tmus = code_name.as_deref().map_or(0, |code| tmus_for(total_cores, code));
    if rops > 0 && tmus > 0 {
        found.insert("rops_tmus", format!("{rops} / {tmus}"));
    }

    // Reported in kilobytes, less the part of the frame buffer the driver
    // keeps for itself: 12576256 KB on a 12 GB card, 15.89 GB on a 16 GB one.
    // Shown as the memory the card carries, the whole gigabytes GPU-Z gives
    // (16384 MB); what is held back is well under half a gigabyte.
    if let Some(frame_buffer_kb) = nvapi.unsigned(gpu, "frame_buffer_kb").filter(|kb| *kb != 0) {
        found.insert(
            "memory_size",
            format!("{} GB", numfmt::round_int(frame_buffer_kb as f64 / 1048576.0)),
        );
    }
    let bus_width = nvapi.unsigned(gpu, "ram_bus_width").filter(|&w| w != 0);
    if let Some(width) = bus_width {
        found.insert("bus_width", format!("{width} bits"));
    }
    let resolved_bus_width = bus_width
        .or_else(|| found.get("bus_width").and_then(|s| s.split_whitespace().next()?.parse::<u32>().ok()))
        .unwrap_or(0);

    // Stock base / boost graphics clocks and stock memory clock (for Bandwidth & Fill Rate),
    // matching Roch GPU's Info window.
    let read_domain = |clocks: Option<&NvapiClockFrequencies>, domain: usize| {
        clocks
            .and_then(|c| c.domains.get(domain))
            .filter(|d| d.is_present != 0 && d.frequency_khz > 0)
            .map(|d| d.frequency_khz as f64 / 1000.0)
            .unwrap_or(0.0)
    };
    let base_clocks = nvapi.clock_frequencies(gpu, 1);
    let boost_clocks = nvapi.clock_frequencies(gpu, 2);
    let base_mhz = read_domain(base_clocks.as_ref(), NVAPI_CLOCK_DOMAIN_GRAPHICS);
    let boost_mhz = read_domain(boost_clocks.as_ref(), NVAPI_CLOCK_DOMAIN_GRAPHICS);
    let memory_mhz = read_domain(base_clocks.as_ref(), NVAPI_CLOCK_DOMAIN_MEMORY);
    if let Some(clocks) = clocks_text(base_mhz, boost_mhz) {
        found.insert("clocks", clocks);
    }
    if let Some(fill) = fill_rate_text(rops, tmus, boost_mhz) {
        found.insert("fill_rate", fill);
    }
    if let Some(bw) = bandwidth_text(memory_mhz * 2.0, resolved_bus_width) {
        found.insert("bandwidth", bw);
    }

    for (key, table, query, prefix) in [
        ("memory_type", NVAPI_RAM_TYPES, "ram_type", "Type"),
        ("memory_vendor", NVAPI_RAM_MAKERS, "ram_maker", "Maker"),
    ] {
        if let Some(name) = named(table, nvapi.unsigned(gpu, query), prefix) {
            found.insert(key, name);
        }
    }
}

// --- Live card readings, for the Telemetry window.
//
// Separate from read_gpu above, which answers what the card *is* and is cached
// for the run. These move, so they are read on every tick.
//
// NVML is held open rather than initialised per call: an init/shutdown pair
// costs more than every reading between them, and the window ticks once a
// second. The AM5 side reads the same figures through AMD's own libraries; the
// labels match it wherever the two report the same thing, so a row means one
// thing across both platforms.
pub const NVML_TEMPERATURE_GPU: i32 = 0;
pub const NVML_CLOCK_GRAPHICS: i32 = 0;
pub const NVML_CLOCK_MEM: i32 = 2;
pub const NVML_CLOCK_VIDEO: i32 = 3;

/// An open NVML session, with the first card cached for existing sensor rows.
struct SensorSession {
    nvml: Nvml,
    /// The nvmlDevice_t, kept as an address.
    handle: Option<usize>,
    /// The same card to NVAPI, looked up once.
    nvapi_device: std::sync::OnceLock<Option<usize>>,
}

/// One live session: unset before the first attempt, `None` once it has
/// failed.
static SENSOR_SESSION: Memo<Option<Arc<SensorSession>>> = Memo::new();
static SENSOR_LOCK: Mutex<()> = Mutex::new(());

/// The NVML session, opened once per process.
fn sensor_session() -> Option<Arc<SensorSession>> {
    SENSOR_SESSION.get_or_init(open_sensor_session)
}

fn open_sensor_session() -> Option<Arc<SensorSession>> {
    let nvml = load_nvml()?;
    let init: NvmlStatusFn = nvml.function("nvmlInit_v2").ok()?;
    // SAFETY: nvmlInit_v2 takes nothing and returns a status.
    if unsafe { init() } != 0 {
        return None;
    }
    let handle = nvml.device(0);
    Some(Arc::new(SensorSession { nvml, handle, nvapi_device: Default::default() }))
}

pub(crate) struct NvidiaAdapter {
    pub index: u32,
    pub fields: GpuInfo,
    pub pci_location: Option<PciLocation>,
    device: usize,
    nvapi_device: Option<usize>,
    sensors: Mutex<Option<AdapterSample>>,
}

struct AdapterSample {
    sampled_at: Instant,
    readings: GpuSensors,
    pcie_replays: Option<u32>,
}

fn performance_state_text(state: u32) -> Option<String> {
    (state <= 15).then(|| format!("P{state}"))
}

fn clock_event_reasons(mut mask: u64) -> String {
    // The flag values come from NVIDIA's nvml.h.
    let mut reasons = Vec::new();
    for (flag, reason) in [
        (0x001, "GPU idle"),
        (0x002, "Application clocks"),
        (0x004, "Software power cap"),
        (0x008, "Hardware slowdown"),
        (0x010, "Sync boost"),
        (0x020, "Software thermal slowdown"),
        (0x040, "Hardware thermal slowdown"),
        (0x080, "Hardware power brake"),
        (0x100, "Display clock setting"),
        (0x200, "Board limit"),
        (0x400, "Reliability"),
    ] {
        if mask & flag != 0 {
            reasons.push(reason.to_owned());
            mask &= !flag;
        }
    }
    if mask != 0 {
        reasons.push(format!("Other (0x{mask:X})"));
    }
    if reasons.is_empty() { "None".to_owned() } else { reasons.join(", ") }
}

fn replay_rate(previous: u32, current: u32, elapsed: Duration) -> Option<f64> {
    // Resetting the GPU or wrapping the counter creates a new baseline.
    if elapsed.is_zero() {
        return None;
    }
    Some(f64::from(current.checked_sub(previous)?) / elapsed.as_secs_f64())
}

impl NvidiaAdapter {
    pub(crate) fn current_link(&self) -> Option<String> {
        let _guard = SENSOR_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = sensor_session()?;
        session.nvml.current_pcie_link(self.device)
    }

    pub(crate) fn sensor_value(&self, label: &str) -> Option<String> {
        // Several Telemetry rows read one device during the same tick.
        // Cache by adapter and time so a hidden row cannot drive sampling.
        let mut sample = self.sensors.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if sample.as_ref().is_none_or(|sample| sample.sampled_at.elapsed() >= Duration::from_millis(500)) {
            *sample = Some(self.sensor_snapshot(sample.as_ref()));
        }
        sample.as_ref()?.readings.get(label).cloned()
    }

    fn sensor_snapshot(&self, previous: Option<&AdapterSample>) -> AdapterSample {
        let _guard = SENSOR_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(session) = sensor_session() else {
            return AdapterSample { sampled_at: Instant::now(), readings: GpuSensors::new(), pcie_replays: None };
        };
        let nvml = &session.nvml;
        let mut found = read_device_sensors(nvml, self.device, "MiB", || Some((nvapi_session()?, self.nvapi_device?)));
        if let Some(state) = nvml.device_uint(self.device, "nvmlDeviceGetPerformanceState").and_then(performance_state_text) {
            found.insert("GPU Performance State", state);
        }
        if let Some(mask) = nvml.clock_event_mask(
            self.device, "nvmlDeviceGetCurrentClocksEventReasons", "nvmlDeviceGetCurrentClocksThrottleReasons",
        ) {
            found.insert("GPU Clock Event Reasons", clock_event_reasons(mask));
        }
        for (label, symbol) in [
            ("GPU Video Encoder Utilization", "nvmlDeviceGetEncoderUtilization"),
            ("GPU Video Decoder Utilization", "nvmlDeviceGetDecoderUtilization"),
        ] {
            if let Some(percent) = nvml.video_utilization(self.device, symbol) {
                found.insert(label, format!("{percent} %"));
            }
        }
        if let Some(celsius) = nvml.max_operating_temperature(self.device) {
            found.insert("GPU Max Operating Temp", format!("{celsius} °C"));
        }
        if let Some(link) = nvml.current_pcie_link(self.device) {
            found.insert("GPU PCIe Active Link", link);
        }
        for (label, direction) in [
            ("GPU PCIe TX", NVML_PCIE_UTIL_TX_BYTES), ("GPU PCIe RX", NVML_PCIE_UTIL_RX_BYTES),
        ] {
            if let Some(rate) = nvml.device_kind_uint(self.device, "nvmlDeviceGetPcieThroughput", direction) {
                found.insert(label, format!("{rate} KB/s"));
            }
        }
        let sampled_at = Instant::now();
        let pcie_replays = nvml.device_uint(self.device, "nvmlDeviceGetPcieReplayCounter");
        if let Some(current) = pcie_replays {
            found.insert("GPU PCIe Replays", current.to_string());
            if let Some(previous) = previous
                && let Some(prior) = previous.pcie_replays
                && let Some(rate) = replay_rate(prior, current, sampled_at.duration_since(previous.sampled_at))
            {
                found.insert("GPU PCIe Replay Rate", format!("{rate:.1} /s"));
            }
        }
        if let Some(rollovers) = nvml.pcie_replay_rollovers(self.device) {
            found.insert("GPU PCIe Replay Rollovers", rollovers.to_string());
        }
        AdapterSample { sampled_at, readings: found, pcie_replays }
    }
}

fn matching_nvapi_device(
    key: NvidiaPciKey,
    nvml_keys: impl Iterator<Item = NvidiaPciKey>,
    nvapi_devices: &[NvapiPciDevice],
) -> Option<NvapiPciDevice> {
    // NVAPI provides a bus number without a domain. Require one match on
    // both sides so cards on several domains cannot share NVAPI readings.
    if nvml_keys.filter(|&candidate| candidate == key).take(2).count() != 1 {
        return None;
    }
    let mut matches = nvapi_devices.iter().filter(|device| device.key == key);
    let device = *matches.next()?;
    matches.next().is_none().then_some(device)
}

#[cfg(test)]
#[test]
fn adapter_matching_is_independent_of_index_and_refuses_ambiguous_pci_keys() {
    let asus = NvidiaPciKey { bus: 1, device_id: 0x2d04_10de, subsystem_id: 0x8a07_1043 };
    let msi = NvidiaPciKey { bus: 2, device_id: 0x2d04_10de, subsystem_id: 0x5351_1462 };
    let wrong_board = NvidiaPciKey { subsystem_id: msi.subsystem_id, ..asus };
    let asus_api = NvapiPciDevice { key: asus, handle: 10, revision: 0xa1 };
    let msi_api = NvapiPciDevice { key: msi, handle: 20, revision: 0xa1 };
    let reversed = [msi_api, asus_api];

    assert_eq!(matching_nvapi_device(asus, [asus, msi].into_iter(), &reversed).unwrap().handle, 10);
    assert_eq!(matching_nvapi_device(msi, [asus, msi].into_iter(), &reversed).unwrap().handle, 20);
    assert!(matching_nvapi_device(wrong_board, [wrong_board].into_iter(), &reversed).is_none());
    assert!(matching_nvapi_device(asus, [asus, asus].into_iter(), &reversed).is_none());
    assert!(matching_nvapi_device(asus, [asus].into_iter(), &[asus_api, asus_api]).is_none());
}

fn architecture_name(code: u32) -> Option<&'static str> {
    // NVML's published NVML_DEVICE_ARCH_* identifiers.
    match code {
        2 => Some("Kepler"),
        3 => Some("Maxwell"),
        4 => Some("Pascal"),
        5 => Some("Volta"),
        6 => Some("Turing"),
        7 => Some("Ampere"),
        8 => Some("Ada Lovelace"),
        9 => Some("Hopper"),
        10 => Some("Blackwell"),
        _ => None,
    }
}

fn endpoint_link((bus, device, function): PciLocation) -> Option<String> {
    let read = |offset| pci_config_dword(device, function, offset, bus);
    let cap = pci_capability((bus, device, function), PCI_EXPRESS_CAPABILITY)?;
    let link = read(cap + 0x0c)?;
    let generation = link & 0xf;
    let width = (link >> 4) & 0x3f;
    (matches!(generation, 1..=7) && matches!(width, 1 | 2 | 4 | 8 | 12 | 16 | 32))
        .then(|| pcie_link_text(generation, width))
}

#[cfg(windows)]
mod windows_driver {
    use super::*;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_PRESENT, GUID_DEVCLASS_DISPLAY, HDEVINFO, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW,
    };
    use windows::Win32::Devices::Properties::{
        DEVPKEY_Device_Address, DEVPKEY_Device_BusNumber, DEVPKEY_Device_DriverDate,
        DEVPROP_TYPE_FILETIME, DEVPROP_TYPE_INT32, DEVPROP_TYPE_UINT32, DEVPROPTYPE,
    };
    use windows::Win32::Foundation::{DEVPROPKEY, FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::FileTimeToSystemTime;
    use windows::core::PCWSTR;

    type DriverDates = BTreeMap<(PciLocation, u32, u32), Option<String>>;

    struct DisplayDeviceSet(HDEVINFO);

    impl Drop for DisplayDeviceSet {
        fn drop(&mut self) {
            // SAFETY: The owned device information set came from SetupDiGetClassDevsW.
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }

    fn property<const N: usize>(
        set: HDEVINFO, device: &SP_DEVINFO_DATA, key: &DEVPROPKEY, types: &[DEVPROPTYPE],
    ) -> Option<[u8; N]> {
        let (mut data, mut kind, mut length) = ([0u8; N], DEVPROPTYPE(0), 0u32);
        // SAFETY: The device belongs to the open set, and all output buffers are live.
        unsafe { SetupDiGetDevicePropertyW(set, device, key, &mut kind, Some(&mut data), Some(&mut length), 0) }.ok()?;
        (length as usize == N && types.contains(&kind)).then_some(data)
    }

    fn driver_date(set: HDEVINFO, device: &SP_DEVINFO_DATA) -> Option<((PciLocation, u32, u32), String)> {
        let mut instance = [0u16; 200];
        let mut length = 0;
        // SAFETY: The device belongs to the open set, and the output has space for the instance ID.
        unsafe { SetupDiGetDeviceInstanceIdW(set, device, Some(&mut instance), Some(&mut length)) }.ok()?;
        let instance = String::from_utf16(instance.get(..length.checked_sub(1)? as usize)?).ok()?;
        let identity = parse_pnp_identity(&PNP_IDENTITY, instance.strip_prefix("PCI\\")?)?;
        if identity.vendor_id != NVIDIA_VENDOR_ID {
            return None;
        }
        let numbers = [DEVPROP_TYPE_UINT32, DEVPROP_TYPE_INT32];
        let bus = u8::try_from(u32::from_le_bytes(property(set, device, &DEVPKEY_Device_BusNumber, &numbers)?)).ok()?;
        let address = u32::from_le_bytes(property(set, device, &DEVPKEY_Device_Address, &numbers)?);
        let (slot, function) = (address >> 16, address & 0xffff);
        if slot >= 32 || function >= 8 {
            return None;
        }
        let date = u64::from_le_bytes(property(set, device, &DEVPKEY_Device_DriverDate, &[DEVPROP_TYPE_FILETIME])?);
        if date == 0 {
            return None;
        }
        let date = FILETIME { dwLowDateTime: date as u32, dwHighDateTime: (date >> 32) as u32 };
        let mut day = SYSTEMTIME::default();
        // SAFETY: The date and output structure are initialized.
        unsafe { FileTimeToSystemTime(&date, &mut day) }.ok()?;
        let location = (bus, slot as u8, function as u8);
        let id = (u32::from(identity.device_id) << 16) | u32::from(identity.vendor_id);
        let subsystem = (u32::from(identity.subsystem_device_id) << 16) | u32::from(identity.subsystem_vendor_id);
        Some(((location, id, subsystem), format!("{:04}-{:02}-{:02}", day.wYear, day.wMonth, day.wDay)))
    }

    pub(super) fn read() -> DriverDates {
        // SAFETY: A valid class GUID and a null enumerator and parent select present display devices.
        let set = unsafe { SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_DISPLAY), PCWSTR::null(), None, DIGCF_PRESENT) };
        let Ok(set) = set else { return BTreeMap::new() };
        let set = DisplayDeviceSet(set);
        let mut dates = BTreeMap::new();
        for index in 0.. {
            let mut device = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            // SAFETY: The device set is open and cbSize describes the output structure.
            if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut device) }.is_err() {
                break;
            }
            if let Some((key, date)) = driver_date(set.0, &device) {
                dates.entry(key).and_modify(|date| *date = None).or_insert(Some(date));
            }
        }
        dates
    }

    pub(super) fn for_adapter<'a>(pci: &NvmlPciInfo, dates: &'a DriverDates) -> Option<&'a str> {
        dates.get(&(pci.location()?, pci.device_id, pci.subsystem_id))?.as_deref()
    }

    #[cfg(test)]
    #[test]
    fn driver_date_matches_the_exact_pci_function_and_subsystem() {
        let dates = BTreeMap::from([
            (((1, 0, 0), 0x2d04_10de, 0x8a07_1043), Some("2025-06-24".into())),
            (((2, 0, 0), 0x2d04_10de, 0x5351_1462), Some("2025-09-10".into())),
        ]);
        let mut pci = NvmlPciInfo { bus: 2, device_id: 0x2d04_10de, subsystem_id: 0x5351_1462, ..Default::default() };
        let bdf = b"00000000:02:00.0";
        pci.bus_id[..bdf.len()].copy_from_slice(bdf);
        assert_eq!(for_adapter(&pci, &dates), Some("2025-09-10"));
        pci.subsystem_id = 0x8a07_1043;
        assert_eq!(for_adapter(&pci, &dates), None);
        pci.subsystem_id = 0x5351_1462;
        pci.bus_id[bdf.len() - 1] = b'1';
        assert_eq!(for_adapter(&pci, &dates), None);
    }
}

#[cfg(test)]
#[test]
fn card_capability_checks_pci_identity_and_uses_endpoint_width() {
    let mut pci = NvmlPciInfo { bus: 2, device_id: 0x2d04_10de, subsystem_id: 0x5351_1462, ..Default::default() };
    let bdf = b"00000000:02:00.0";
    pci.bus_id[..bdf.len()].copy_from_slice(bdf);
    crate::system_identity::set_thread_config_space(Some(Box::new(|device, function, offset, bus| {
        if (bus, device, function) != (2, 0, 0) {
            return None;
        }
        match offset {
            0x00 => Some(0x2d04_10de),
            0x2c => Some(0x5351_1462),
            0x34 => Some(0x70),
            0x70 => Some(0x10),
            0x7c => Some((8 << 4) | 5),
            _ => None,
        }
    })));
    assert_eq!(pci.verified_location().and_then(endpoint_link).as_deref(), Some("PCIe 5.0 x8"));
    pci.subsystem_id = 0x8a07_1043;
    assert_eq!(pci.verified_location().and_then(endpoint_link), None);
    crate::system_identity::set_thread_config_space(None);
}

fn nvml_adapter_fields(
    nvml: &Nvml, device: usize, driver_version: Option<&str>, pci: Option<&NvmlPciInfo>,
    pci_location: Option<PciLocation>,
) -> GpuInfo {
    let mut fields = GpuInfo::new();
    let architecture = nvml.device_uint(device, "nvmlDeviceGetArchitecture");
    let name = nvml.device_text::<96>(device, "nvmlDeviceGetName");
    let technology = name.as_deref()
        .filter(|model| model.contains("GeForce"))
        .and(architecture)
        .and_then(|code| NVML_ARCHITECTURE_NODES.iter().find(|&&(id, _)| id == code))
        .map(|&(_, node)| node.to_string());
    let frame_buffer = nvml.device_memory_total(device, "nvmlDeviceGetMemoryInfo");
    let bar1 = nvml.device_memory_total(device, "nvmlDeviceGetBAR1MemoryInfo");
    let generation_text = |symbol| {
        nvml.device_uint(device, symbol).filter(|&generation| (1..=7).contains(&generation))
            .map(|generation| format!("PCIe {generation}.0"))
    };
    for (field, value) in [
        ("technology", technology),
        ("name", name),
        ("driver_version", driver_version.map(str::to_string)),
        ("vbios_version", nvml.device_text::<NVML_VBIOS_LENGTH>(device, "nvmlDeviceGetVbiosVersion")),
        ("pci_address", pci.map(|pci| normalize_pci_address(&c_text(&pci.bus_id))).filter(|text| !text.is_empty())),
        ("device_id", pci.and_then(|pci| format_device_id_words(pci.device_id, pci.subsystem_id))),
        ("board_manufacturer", pci.and_then(|pci| board_vendor_text(pci.subsystem_id as u16))),
        ("tdp", nvml.device_uint(device, "nvmlDeviceGetPowerManagementDefaultLimit")
            .filter(|&mw| mw > 0)
            .map(|mw| format!("{} W", (mw as f64 / 1000.0).round()))),
        ("architecture", architecture.and_then(architecture_name).map(str::to_string)),
        ("cores", nvml.device_uint(device, "nvmlDeviceGetNumGpuCores").filter(|&value| value != 0)
            .map(|value| value.to_string())),
        ("bus_width", nvml.device_uint(device, "nvmlDeviceGetMemoryBusWidth").filter(|&value| value != 0)
            .map(|value| format!("{value} bits"))),
        ("usable_vram", frame_buffer.map(|bytes| format!("{} MiB", bytes >> 20))),
        ("bar1_aperture", bar1.map(|bytes| format!("{} MiB", bytes >> 20))),
        ("resizable_bar", resizable_bar_state(bar1, frame_buffer).map(str::to_string)),
        ("pcie_device_capability", pci_location.and_then(endpoint_link)
            .or_else(|| generation_text("nvmlDeviceGetGpuMaxPcieLinkGeneration"))),
        ("pcie_system_max_generation", generation_text("nvmlDeviceGetMaxPcieLinkGeneration")),
        ("supported_clock_event_mask", nvml.clock_event_mask(
            device, "nvmlDeviceGetSupportedClocksEventReasons", "nvmlDeviceGetSupportedClocksThrottleReasons",
        ).map(|mask| format!("0x{mask:016X}"))),
    ] {
        if let Some(value) = value {
            fields.insert(field, value);
        }
    }
    fields
}

/// Read separate identities for every NVIDIA adapter on the same NVML session.
pub(crate) fn graphics_adapters() -> Vec<NvidiaAdapter> {
    let _guard = SENSOR_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(session) = sensor_session() else { return Vec::new() };
    let nvml = &session.nvml;
    let Ok(count_devices) = nvml.function::<NvmlCountFn>("nvmlDeviceGetCount_v2") else { return Vec::new() };
    let mut count = 0;
    // SAFETY: NVML is initialized and count is a valid output value.
    if unsafe { count_devices(&mut count) } != 0 {
        return Vec::new();
    }
    let nvml_devices: Vec<_> = (0..count).filter_map(|index| {
        let device = nvml.device(index)?;
        Some((index, device, nvml.device_pci_info(device)))
    }).collect();
    let version = nvml.driver_version().ok().flatten();
    #[cfg(windows)]
    let driver_dates = if nvml_devices.is_empty() { BTreeMap::new() } else { windows_driver::read() };
    let nvapi = (!nvml_devices.is_empty()).then(nvapi_session).flatten();
    let nvapi_devices: Vec<_> = nvapi.as_ref().into_iter()
        .flat_map(|api| api.gpus.iter().filter_map(|&handle| api.pci_device(handle)))
        .collect();
    nvml_devices.iter().map(|(index, device, pci)| {
        let pci_location = pci.as_ref().and_then(NvmlPciInfo::verified_location);
        let mut fields = nvml_adapter_fields(nvml, *device, version.as_deref(), pci.as_ref(), pci_location);
        #[cfg(windows)]
        if let Some(date) = pci.as_ref().and_then(|pci| windows_driver::for_adapter(pci, &driver_dates)) {
            fields.insert("driver_date", date.to_string());
        }
        let mut nvapi_device = None;
        if let (Some(api), Some(pci)) = (&nvapi, pci) {
            let keys = nvml_devices.iter().filter_map(|(_, _, pci)| pci.as_ref().map(NvmlPciInfo::key));
            if let Some(adapter) = matching_nvapi_device(pci.key(), keys, &nvapi_devices) {
                gather_nvapi(api, adapter.handle, Some((pci.device_id >> 16) as u16), &mut fields);
                fields.insert("revision", format!("{:02X}", adapter.revision));
                nvapi_device = Some(adapter.handle);
            }
        }
        NvidiaAdapter {
            index: *index, fields, device: *device, nvapi_device,
            pci_location,
            sensors: Mutex::new(None),
        }
    }).collect()
}

/// Live readings keyed by row name, or empty when the card cannot be read.
///
/// A reading NVML declines is left out rather than zeroed: a card that does
/// not report a fan is not a card whose fan is stopped.
pub fn read_gpu_sensors() -> GpuSensors {
    let _guard = SENSOR_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(session) = sensor_session() else {
        return GpuSensors::new();
    };
    let Some(handle) = session.handle else {
        return GpuSensors::new();
    };
    read_device_sensors(&session.nvml, handle, "MB", || {
        let nvapi = nvapi_session()?;
        let card = session.nvapi_device.get_or_init(|| {
            nvapi.device_for(session.nvml.device_pci_info(handle).as_ref().map(NvmlPciInfo::key))
        });
        Some((nvapi, (*card)?))
    })
}

fn read_device_sensors(
    nvml: &Nvml,
    handle: usize,
    memory_unit: &str,
    nvapi: impl FnOnce() -> Option<(Arc<Nvapi>, usize)>,
) -> GpuSensors {
    let mut found = GpuSensors::new();
    if read_session_sensors(nvml, handle, memory_unit, &mut found).is_err() {
        // An export missing from this NVML ends the reading where it stood.
        return found;
    }

    if let Some(rpm) = nvml.fan_rpm(handle) {
        found.insert("GPU Fan", format!("{rpm} RPM"));
    }

    // Core voltage and the two hidden temperatures are NVAPI's, not NVML's. Its
    // own session, opened once and kept: a card whose driver has NVML but not
    // NVAPI still gets everything above.
    if let Some((nvapi, gpu)) = nvapi() {
        if let Some(microvolts) = nvapi.core_voltage_uv(gpu) {
            found.insert("GPU Core Voltage", format!("{:.3} V", microvolts as f64 / 1e6));
        }
        let (hot_spot, memory) =
            nvapi.hidden_temperatures(gpu, nvml.device_uint(handle, "nvmlDeviceGetArchitecture"));
        for (label, celsius) in [("GPU Hot Spot", hot_spot), ("GPU Memory Junction", memory)] {
            if let Some(celsius) = celsius {
                found.insert(label, format!("{celsius:.0} °C"));
            }
        }
    }
    found
}

fn read_session_sensors(nvml: &Nvml, handle: usize, memory_unit: &str, found: &mut GpuSensors) -> Result<(), String> {
    let handle = handle as *mut c_void;
    let unsigned = |call: NvmlDeviceUintFn| {
        let mut value = 0u32;
        // SAFETY: a device handle NVML gave out, and a live out parameter.
        if unsafe { call(handle, &mut value) } == 0 { Some(value) } else { None }
    };
    let unsigned_of = |call: NvmlDeviceKindUintFn, kind: i32| {
        let mut value = 0u32;
        // SAFETY: as above, with the sensor or clock selector NVML defines.
        if unsafe { call(handle, kind, &mut value) } == 0 { Some(value) } else { None }
    };

    let temperature = unsigned_of(nvml.function("nvmlDeviceGetTemperature")?, NVML_TEMPERATURE_GPU);
    if let Some(temperature) = temperature {
        found.insert("GPU Temperature", format!("{temperature} °C"));
    }

    for (label, clock) in [
        ("GPU Clock", NVML_CLOCK_GRAPHICS),
        ("GPU Memory Clock", NVML_CLOCK_MEM),
        ("GPU Video Clock", NVML_CLOCK_VIDEO),
    ] {
        if let Some(megahertz) = unsigned_of(nvml.function("nvmlDeviceGetClockInfo")?, clock) {
            found.insert(label, format!("{megahertz} MHz"));
        }
    }

    // Milliwatts from NVML both times. Board power is what the card
    // is drawing; the limit is what it is allowed, and the pair is
    // only useful together -- which is why AM5 carries the limit too.
    if let Some(milliwatts) = unsigned(nvml.function("nvmlDeviceGetPowerUsage")?) {
        found.insert("GPU Board Power (TBP)", format!("{:.1} W", milliwatts as f64 / 1000.0));
    }
    if let Some(limit) = unsigned(nvml.function("nvmlDeviceGetEnforcedPowerLimit")?) {
        found.insert("GPU Board Power Limit", format!("{:.0} W", limit as f64 / 1000.0));
    }

    // NVML reports the fan as a percentage of its range. AM5 has both
    // RPM and PWM from ADL; this card exposes only the percentage, so
    // it takes the PWM name rather than claiming an RPM it never read.
    if let Some(fan) = unsigned(nvml.function("nvmlDeviceGetFanSpeed")?) {
        found.insert("GPU Fan PWM", format!("{fan} %"));
    }

    let mut utilization = NvmlUtilization::default();
    let get_utilization: NvmlDeviceUtilizationFn = nvml.function("nvmlDeviceGetUtilizationRates")?;
    // SAFETY: a device handle NVML gave out; nvmlUtilization_t is two u32s.
    if unsafe { get_utilization(handle, &mut utilization) } == 0 {
        found.insert("GPU Utilization", format!("{} %", utilization.gpu));
        if utilization.memory <= 100 {
            found.insert("GPU Memory Controller Utilization", format!("{} %", utilization.memory));
        }
    }

    let mut memory = NvmlMemory::default();
    let get_memory: NvmlDeviceMemoryFn = nvml.function("nvmlDeviceGetMemoryInfo")?;
    // SAFETY: a device handle NVML gave out; nvmlMemory_t is three u64s.
    if unsafe { get_memory(handle, &mut memory) } == 0 {
        found.insert("GPU Memory Used", format!("{} {memory_unit}", memory.used / 1048576));
    }
    Ok(())
}

/// The NVAPI session those rows use: unset before the first attempt,
/// `None` once it has failed, so a card without it is asked once rather than
/// every tick.
static NVAPI_SESSION: Memo<Option<Arc<Nvapi>>> = Memo::new();

fn nvapi_session() -> Option<Arc<Nvapi>> {
    NVAPI_SESSION.get_or_init(|| Nvapi::open().ok().map(Arc::new))
}

#[cfg(test)]
mod tests {
    //! Cover the graphics rows, and which of them are readings.
    //!
    //! Everything nvidia_gpu shows is asked of the card. ROP/TMU counts and the
    //! chip's SKU have no entry point on this driver, so they are not shown at
    //! all; these tests pin that, because a table that answers for a card reads
    //! exactly like a measurement.

    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn performance_state_requires_a_known_nvml_state() {
        assert_eq!(performance_state_text(0).as_deref(), Some("P0"));
        assert_eq!(performance_state_text(15).as_deref(), Some("P15"));
        assert_eq!(performance_state_text(32), None);
    }

    #[test]
    fn clock_event_reasons_distinguish_clear_active_and_unknown_flags() {
        assert_eq!(clock_event_reasons(0), "None");
        assert_eq!(clock_event_reasons(0x024), "Software power cap, Software thermal slowdown");
        assert_eq!(clock_event_reasons(0x8000_0000_0000_0400), "Reliability, Other (0x8000000000000000)");
    }

    #[test]
    fn replay_rate_uses_the_elapsed_sample_time_and_discards_counter_resets() {
        assert_eq!(replay_rate(20, 26, Duration::from_millis(500)), Some(12.0));
        assert_eq!(replay_rate(20, 20, Duration::from_millis(500)), Some(0.0));
        assert_eq!(replay_rate(20, 1, Duration::from_millis(500)), None);
        assert_eq!(replay_rate(20, 26, Duration::ZERO), None);
    }

    #[test]
    fn nvml_counter_fields_require_a_successful_unsigned_value() {
        let mut field = NvmlCounterField {
            field_id: NVML_FI_DEV_PCIE_REPLAY_ROLLOVER_COUNTER,
            scope_id: 0,
            timestamp: 0,
            latency: 0,
            value_type: 1,
            status: 0,
            value: NvmlCounterValue { unsigned_int: 0 },
        };
        assert_eq!(field.counter(), Some(0));
        field.value_type = 3;
        field.value = NvmlCounterValue { unsigned_long_long: u64::from(u32::MAX) + 2 };
        assert_eq!(field.counter(), Some(u64::from(u32::MAX) + 2));
        field.status = 3;
        assert_eq!(field.counter(), None);
        field.status = 0;
        field.value_type = 0;
        assert_eq!(field.counter(), None);
    }

    const BENCH_CARD: u16 = 0x2786; // AD104, the RTX 4070 on the bench
    const OTHER_CARD: u16 = 0x1B80; // Pascal, a GTX 1080
    const GIGABYTE: u16 = 0x1458;

    #[derive(Clone, Copy)]
    struct Card {
        device: u16,
        subsystem: u16,
        revision: u8,
        vendor: u16,
    }

    fn card() -> Card {
        Card { device: BENCH_CARD, subsystem: GIGABYTE, revision: 0xA1, vendor: NVIDIA_VENDOR_ID }
    }

    /// The card as Windows names it, which is what the identity is read from.
    fn pnp(card: Option<Card>) -> Vec<String> {
        card.map(|c| {
            format!(
                "PCI\\VEN_{:04X}&DEV_{:04X}&SUBSYS_40C6{:04X}&REV_{:02X}\\4&256A0AA8&0&0008",
                c.vendor, c.device, c.subsystem, c.revision
            )
        })
        .into_iter()
        .collect()
    }

    // --- A stand-in for nvapi_QueryInterface: the entry points it resolves
    // write what the test thread put in these cells.

    thread_local! {
        static SHORT_NAME: RefCell<Option<&'static str>> = const { RefCell::new(None) };
        static UNSIGNED: RefCell<BTreeMap<&'static str, u32>> = const { RefCell::new(BTreeMap::new()) };
        static VOLTAGE_VERSION: Cell<u32> = const { Cell::new(0) };
    }

    const FAKE_GPU: usize = 0x6000;

    unsafe extern "C" fn fake_initialize() -> i32 {
        0
    }

    unsafe extern "C" fn fake_enum(handles: *mut *mut c_void, count: *mut u32) -> i32 {
        // SAFETY: the caller passes its 64-handle array and a count.
        unsafe {
            *handles = FAKE_GPU as *mut c_void;
            *count = 1;
        }
        0
    }

    unsafe extern "C" fn fake_short_name(gpu: *mut c_void, buffer: *mut c_char) -> i32 {
        assert_eq!(gpu as usize, FAKE_GPU);
        let Some(name) = SHORT_NAME.with(|n| *n.borrow()) else { return -1 };
        // SAFETY: the caller's buffer is 64 bytes and the name is shorter.
        unsafe {
            std::ptr::copy_nonoverlapping(name.as_ptr(), buffer.cast::<u8>(), name.len());
            *buffer.add(name.len()) = 0;
        }
        0
    }

    unsafe extern "C" fn fake_unsigned<const INDEX: usize>(gpu: *mut c_void, out: *mut u32) -> i32 {
        assert_eq!(gpu as usize, FAKE_GPU);
        let name = NVAPI_QUERIES[INDEX].0;
        match UNSIGNED.with(|values| values.borrow().get(name).copied()) {
            // SAFETY: the caller passes a live u32.
            Some(value) => unsafe {
                *out = value;
                0
            },
            // NVAPI_NOT_SUPPORTED.
            None => -104,
        }
    }

    unsafe extern "C" fn fake_voltage(gpu: *mut c_void, status: *mut c_void) -> i32 {
        assert_eq!(gpu as usize, FAKE_GPU);
        let status = status.cast::<NvapiVoltStatus>();
        // SAFETY: the caller passes its versioned status block.
        unsafe {
            VOLTAGE_VERSION.with(|v| v.set((*status).version));
            (*status).value_uv = 960_000;
        }
        0
    }

    unsafe extern "C" fn fake_query(identifier: u32) -> *mut c_void {
        let index = NVAPI_QUERIES.iter().position(|(_, id)| *id == identifier);
        let address: usize = match index {
            Some(0) => fake_initialize as StatusFn as usize,
            Some(1) => fake_enum as EnumFn as usize,
            Some(3) => fake_short_name as TextOutFn as usize,
            Some(2) => fake_unsigned::<2> as UintOutFn as usize,
            Some(4) => fake_unsigned::<4> as UintOutFn as usize,
            Some(5) => fake_unsigned::<5> as UintOutFn as usize,
            Some(6) => fake_unsigned::<6> as UintOutFn as usize,
            Some(7) => fake_unsigned::<7> as UintOutFn as usize,
            Some(8) => fake_voltage as StructOutFn as usize,
            _ => 0,
        };
        address as *mut c_void
    }

    /// The card's NVAPI, answering `short_name` and the `unsigned` values.
    fn nvapi(short_name: Option<&'static str>, values: &[(&'static str, u32)]) {
        SHORT_NAME.with(|n| *n.borrow_mut() = short_name);
        UNSIGNED.with(|v| *v.borrow_mut() = values.iter().copied().collect());
        TEST_NVAPI.with(|slot| slot.set(Some(fake_query)));
    }

    fn nvml(facts: NvmlFacts) {
        TEST_NVML.with(|slot| *slot.borrow_mut() = Some(Box::new(move || Ok(facts.clone()))));
    }

    /// Read the card as it would be on a described machine.
    ///
    /// NVAPI is off unless a test installs it: it cannot be faked usefully
    /// for most of these, and every value it supplies is already covered by
    /// the values it does not.
    fn read(pci: Option<Card>, facts: NvmlFacts) -> GpuInfo {
        clear_cache();
        nvml(facts);
        read_gpu(true, Some(&pnp(pci)))
    }

    // --- UnitCountTest

    #[test]
    fn the_bench_card_reports_what_cpuz_reports() {
        let found = read(Some(card()), NvmlFacts { architecture: Some(8), ..Default::default() });
        assert_eq!(found["technology"], "4 nm");
        assert_eq!(found["revision"], "A1");
        assert_eq!(found["board_manufacturer"], "GIGABYTE Technology");
    }

    #[test]
    fn nothing_is_claimed_from_the_device_id_alone() {
        // Unit counts and a SKU have no entry point to read them from, so a
        // card is never answered for from a table keyed on its id: with NVAPI
        // down there is no code name at all. (The Python also checked that no
        // GPU_DEVICE_TABLE exists; here that is the module not declaring one.)
        for device in [BENCH_CARD, OTHER_CARD] {
            let found = read(Some(Card { device, ..card() }), NvmlFacts::default());
            assert!(!found.contains_key("rops_tmus"), "device 0x{device:X}");
            assert!(!found.contains_key("code_name"), "device 0x{device:X}");
        }
    }

    #[test]
    fn the_code_name_is_the_one_the_driver_reports() {
        nvapi(Some("GB203"), &[]);
        let found = read(Some(card()), NvmlFacts::default());
        assert_eq!(found["code_name"], "GB203");
    }

    #[test]
    fn the_memory_reads_as_the_card_carries_it() {
        // This RTX 5070 Ti: what the driver leaves usable is 15.89 GB of its
        // 16, and GPU-Z reads the codes beside it as "GDDR7 (Hynix)".
        nvapi(None, &[("frame_buffer_kb", 16662528), ("ram_type", 16), ("ram_maker", 6)]);
        let found = read(Some(card()), NvmlFacts::default());
        assert_eq!(found["memory_size"], "16 GB");
        assert_eq!(found["memory_type"], "GDDR7");
        assert_eq!(found["memory_vendor"], "SK hynix");
    }

    #[test]
    fn an_unlisted_board_vendor_prints_its_id() {
        let found = read(Some(Card { subsystem: 0x1234, ..card() }), NvmlFacts::default());
        assert_eq!(found["board_manufacturer"], "0x1234");
    }

    #[test]
    fn no_card_at_all_is_an_empty_answer_rather_than_an_error() {
        assert_eq!(read(None, NvmlFacts::default()), GpuInfo::new());
    }

    #[test]
    fn another_vendors_card_is_not_reported_as_this_one() {
        // The board-vendor table is add-in-board makers, who ship both brands,
        // so an AMD card would otherwise pick up a plausible-looking vendor and
        // revision with nothing behind them.
        assert_eq!(read(Some(Card { vendor: 0x1002, ..card() }), NvmlFacts::default()), GpuInfo::new());
    }

    // --- CacheTest

    #[test]
    fn a_failed_read_is_cached_too() {
        // Cached only on success, a driver missing one export would repeat two
        // DLL loads and an NVAPI init for all thirteen rows, every second.
        thread_local! { static CALLS: Cell<u32> = const { Cell::new(0) }; }
        TEST_NVML.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(|| {
                CALLS.with(|calls| calls.set(calls.get() + 1));
                Err("nvml.dll has no nvmlInit_v2".into())
            }))
        });
        clear_cache();
        assert_eq!(read_gpu(false, Some(&[])), GpuInfo::new());
        assert_eq!(read_gpu(false, Some(&[])), GpuInfo::new());
        assert_eq!(CALLS.with(Cell::get), 1);
        assert_eq!(CACHE.get(), Some(GpuInfo::new()));
    }

    #[test]
    fn a_refresh_replaces_the_cache_rather_than_growing_it() {
        // It appended, so the list grew on every refresh and _CACHE[0] kept
        // handing back the first answer.
        read(Some(card()), NvmlFacts::default());
        nvml(NvmlFacts { architecture: Some(8), ..Default::default() });
        let second = read_gpu(true, Some(&pnp(Some(card()))));
        assert_eq!(CACHE.get(), Some(second.clone()));
        assert_eq!(read_gpu(false, None)["technology"], "4 nm");
    }

    // --- ResizableBarTest: the aperture is the reading; Enabled/Disabled is
    // what it means.

    fn bar(bar1_total: u64, frame_buffer_total: u64) -> Option<String> {
        read(
            None,
            NvmlFacts {
                bar1_total: Some(bar1_total),
                frame_buffer_total: Some(frame_buffer_total),
                ..Default::default()
            },
        )
        .get("resizable_bar")
        .cloned()
    }

    #[test]
    fn the_legacy_window_reads_as_disabled() {
        // 256 MB against a 12 GB card: what this bench reports today.
        assert_eq!(bar(268435456, 12878610432).as_deref(), Some("Disabled"));
    }

    #[test]
    fn an_aperture_spanning_the_frame_buffer_reads_as_enabled() {
        assert_eq!(bar(12884901888, 12878610432).as_deref(), Some("Enabled"));
    }

    #[test]
    fn an_aperture_just_under_the_frame_buffer_still_reads_enabled() {
        // The aperture is a power of two and the frame buffer is not, so an
        // enabled card can report slightly under its own memory size. Exact
        // comparison would call that disabled.
        assert_eq!(bar(12884901888, 13958643712).as_deref(), Some("Enabled"));
    }

    #[test]
    fn no_aperture_reported_means_no_row() {
        assert_eq!(bar(0, 12878610432), None);
    }

    // --- MeasuredTableTest

    #[test]
    fn only_measured_memory_codes_are_named() {
        assert!(NVAPI_RAM_TYPES.contains(&(14, "GDDR6")));
        assert!(NVAPI_RAM_TYPES.contains(&(15, "GDDR6X")));
        assert!(NVAPI_RAM_TYPES.contains(&(16, "GDDR7")));
        assert_eq!(NVAPI_RAM_MAKERS, &[(1, "Samsung"), (6, "SK hynix"), (10, "Micron")]);
    }

    #[test]
    fn an_unmeasured_code_prints_itself() {
        assert_eq!(named(NVAPI_RAM_TYPES, Some(12), "Type").as_deref(), Some("Type 12"));
        assert_eq!(named(NVAPI_RAM_TYPES, None, "Type"), None);
    }

    // --- AdapterIdentityTest: the PNP device id carries what the PCI bus scan
    // used to walk for.

    #[test]
    fn the_bench_adapter_decodes_to_its_pci_identity() {
        let found = adapter_identity(Some(&[
            r"PCI\VEN_10DE&DEV_2786&SUBSYS_40C61458&REV_A1\4&256A0AA8&0&0008".to_string(),
        ]))
        .unwrap();
        assert_eq!(found.vendor_id, 0x10DE);
        assert_eq!(found.device_id, 0x2786);
        // SUBSYS is device then vendor: 40C6 is the board, 1458 GIGABYTE.
        assert_eq!(found.subsystem_vendor_id, 0x1458);
        assert_eq!(found.subsystem_device_id, 0x40C6);
        assert_eq!(found.revision, 0xA1);
    }

    #[test]
    fn an_integrated_gpu_listed_first_does_not_hide_the_geforce() {
        // A Ryzen's Radeon Graphics with its driver installed, ahead of the
        // card in WMI's order: the vendor check refused the whole card.
        let found = adapter_identity(Some(&[
            r"PCI\VEN_1002&DEV_13C0&SUBSYS_D0001458&REV_E6\4&16012499&0&0041".to_string(),
            r"PCI\VEN_10DE&DEV_2C05&SUBSYS_89F61043&REV_A1\9DC3FF60522DB04800".to_string(),
        ]))
        .unwrap();
        assert_eq!((found.vendor_id, found.device_id, found.subsystem_vendor_id), (0x10DE, 0x2C05, 0x1043));
        // Without one, the first adapter stands, and is refused as before.
        let other = adapter_identity(Some(&[r"PCI\VEN_1002&DEV_7550&SUBSYS_2426148C&REV_C0\6&1".to_string()]));
        assert_eq!(other.map(|found| found.vendor_id), Some(0x1002));
    }

    #[test]
    fn an_id_that_is_not_a_pci_device_is_ignored() {
        assert_eq!(adapter_identity(Some(&["ROOT\\BASICDISPLAY".to_string()])), None);
        assert_eq!(adapter_identity(Some(&[String::new()])), None);
        assert_eq!(adapter_identity(Some(&[])), None);
    }

    // --- Beyond the Python tests: the NVAPI layer itself, through a stand-in
    // QueryInterface, so the shapes and the voltage block's version word are
    // pinned.

    #[test]
    fn nvapi_resolves_by_interface_id_and_reads_through_the_shapes() {
        nvapi(Some("  AD104 "), &[("core_count", 5888), ("ram_bus_width", 192)]);
        let session = Nvapi::open().unwrap();
        let gpu = session.gpus[0];
        assert_eq!(session.text(gpu, "short_name").as_deref(), Some("AD104"));
        assert_eq!(session.unsigned(gpu, "core_count"), Some(5888));
        assert_eq!(session.unsigned(gpu, "ram_type"), None);
        assert_eq!(session.core_voltage_uv(gpu), Some(960_000));
        assert_eq!(VOLTAGE_VERSION.with(Cell::get), 76 | (1 << 16));
    }

    #[test]
    fn without_nvapi_the_card_is_what_the_pnp_id_and_nvml_say() {
        let found = read(
            Some(card()),
            NvmlFacts {
                driver_version: Some("576.02".into()),
                vbios_version: Some("95.04.31.00.A1".into()),
                pcie_link: Some((4, 16)),
                ..Default::default()
            },
        );
        assert_eq!(found["driver_version"], "576.02");
        assert_eq!(found["vbios_version"], "95.04.31.00.A1");
        assert_eq!(found["pcie_link"], "PCIe 4.0 x16");
        assert!(!found.contains_key("cores"));
    }
}
