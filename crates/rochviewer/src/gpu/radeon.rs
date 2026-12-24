//! What can be read about an AMD Radeon, and what cannot.
//!
//! Four sources, none of them a vendor SDK: the PNP device id Windows already
//! holds, which carries the four PCI identifiers; the display class registry key,
//! which carries the adapter string and the memory size; the card's own PCIe
//! Resizable BAR capability, read out of configuration space; and a table below
//! that turns a device id into the names AMD publishes for that silicon.
//!
//! The table is a decode table, not a transcript. "Navi 48" is a name for the
//! code 0x7550 read from the card, the same way "SK hynix" is a name for a JEDEC
//! vendor code. What it is *not* is a substitute for reading: an unlisted device
//! gets no rows at all rather than a neighbouring part's numbers, because a table
//! that guesses is one that is wrong quietly.
//!
//! Memory vendor and type come from a fifth source, AMD's own driver library --
//! see amd_adl, and see the Intel profile doing the same thing through NVAPI.
//! Nothing readable as a register carries the vendor: the expansion ROM BAR is
//! unassigned so there is no VBIOS to parse, MC_SEQ_MISC0 answers all-ones on
//! RDNA4, and the driver's registry subtree has no vendor string in it. The
//! library has it because the driver read the VBIOS at load time.
//!
//! On Linux the registry key and the library are replaced by the kernel driver's
//! own answers, in [`crate::gpu::amdgpu`], which is the same information.

use std::collections::BTreeMap;

use crate::amd::adl::read_memory;
use crate::numfmt;
#[cfg(windows)]
use crate::system_identity::registry::RegKey;
use crate::system_identity::{
    AdapterIdentity, PcieLink, RegValue, adapter_identities, adapter_identity, board_vendor, find_display_path_at,
    find_display_path_for, pcie_link, parse_int, trim_spaces, resizable_bar_megabytes,
};
use crate::wmi_util;

pub const AMD_VENDOR_ID: u16 = 0x1002;

#[cfg(windows)]
pub const DISPLAY_CLASS_KEY: &str =
    r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";

/// What AMD publishes for one cut of a silicon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Silicon {
    pub code_name: &'static str,
    pub technology: &'static str,
    pub cores: u32,
    pub rops: u32,
    pub tmus: u32,
    pub memory_type: &'static str,
    pub bus_width: &'static str,
}

/// Per (device id, revision): the silicon's name, its process node, and the
/// shader, ROP and TM unit counts AMD publishes for the part.
///
/// Keyed on the revision as well as the device, because one device id covers a
/// family: 0x7550 is Navi 48, and the cut a board carries is what decides the
/// unit counts. Only the pair measured on this bench is listed. Every other
/// card reads an em dash, which is the honest answer until one is in front of
/// the tool.
///
/// Bench card: PowerColor Radeon RX 9070 XT, DEV_7550 REV_C0, reporting
/// 17,095,983,104 bytes of memory through the display class key.
pub const GPU_SILICON: &[((u16, u8), Silicon)] = &[(
    (0x7550, 0xC0),
    Silicon {
        code_name: "Navi 48",
        technology: "4 nm",
        cores: 4096,
        rops: 128,
        tmus: 256,
        memory_type: "GDDR6",
        bus_width: "256 bit",
    },
)];

/// What a device id names on its own, whatever cut of the silicon a board
/// carries: the die and the process it is built on.
///
/// Separate from [`GPU_SILICON`] because these two survive the thing that
/// makes the rest unsafe to state. Navi 31 answers 0x744C at revision 0xCC
/// as the RX 7900 GRE, XT and XTX alike, and those differ in shader count
/// and bus width -- so the die and the node are named here for the family,
/// and the per-board counts stay keyed on the pair and unset until a board
/// is measured. The Z890 bench's Sapphire RX 7900 XT is the 0x744C entry.
pub const GPU_FAMILY: &[(u16, (&str, &str))] = &[(0x744C, ("Navi 31", "5 nm"))];

/// Navi 31's cuts answer one device and revision, and are told apart by what is
/// fitted: only the RX 7900 XT carries 20 GB. `(device id, memory, shaders,
/// ROPs, TMUs, bus width)`, for the cut measured on the X299 bench.
const CUTS_BY_MEMORY: &[(u16, &str, u32, u32, u32, &str)] = &[(0x744C, "20 GB", 5376, 192, 336, "320 bit")];
/// Below this the BAR is the 256 MB legacy window every card has had since
/// PCI. Anything larger means the firmware sized it to the card's memory,
/// which is what Resizable BAR being on means.
pub const LEGACY_BAR_MEGABYTES: u64 = 256;

/// Everything known about the installed Radeon. Every field but the PCI
/// identity is optional: a field that could not be read is absent rather
/// than blank, so the caller shows an em dash rather than a zero.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RadeonGpu {
    pub device_id: u16,
    pub revision: u8,
    /// GPU-Z spells the revision as the bare hex byte the card reports.
    pub revision_text: String,
    pub board_manufacturer: Option<String>,
    pub name: Option<String>,
    pub vbios: Option<String>,
    pub memory_size: Option<String>,
    pub code_name: Option<String>,
    pub technology: Option<String>,
    pub cores: Option<u32>,
    pub rops: Option<u32>,
    pub tmus: Option<u32>,
    pub memory_type: Option<String>,
    pub bus_width: Option<String>,
    /// The board power limit the card ships with, and what its memory can move.
    /// Linux only: the driver states both.
    pub tdp: Option<String>,
    pub bandwidth: Option<String>,
    pub resizable_bar: Option<String>,
    pub pcie_link: Option<String>,
    pub driver_version: Option<String>,
    pub driver_date: Option<String>,
    pub memory_vendor: Option<String>,
    pub memory_bytes: Option<i64>,
    pub pci_device_id: Option<String>,
    pub pci_address: Option<String>,
    /// Where the card sits, (bus, device, function), when the walk found it:
    /// what its sensors are read from, so they come from this card too.
    pub location: Option<crate::system_identity::PciLocation>,
}

impl RadeonGpu {
    /// One field by its Python key, as `str(found.get(key))` -- `None` when
    /// the field is absent or falsy (an empty string or a zero), which is
    /// when the profile's `found.get(key) or EM_DASH` showed the dash.
    pub fn text(&self, key: &str) -> Option<String> {
        let number = |value: Option<i64>| value.filter(|v| *v != 0).map(|v| v.to_string());
        let text = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
        match key {
            "device_id" => number(Some(self.device_id as i64)),
            "revision" => number(Some(self.revision as i64)),
            "revision_text" => Some(self.revision_text.clone()).filter(|v| !v.is_empty()),
            "board_manufacturer" => text(&self.board_manufacturer),
            "name" => text(&self.name),
            "vbios" => text(&self.vbios),
            "memory_size" => text(&self.memory_size),
            "code_name" => text(&self.code_name),
            "technology" => text(&self.technology),
            "cores" => number(self.cores.map(i64::from)),
            "rops" => number(self.rops.map(i64::from)),
            "tmus" => number(self.tmus.map(i64::from)),
            "memory_type" => text(&self.memory_type),
            "bus_width" => text(&self.bus_width),
            "tdp" => text(&self.tdp),
            "bandwidth" => text(&self.bandwidth),
            "resizable_bar" => text(&self.resizable_bar),
            "pcie_link" => text(&self.pcie_link),
            "driver_version" => text(&self.driver_version),
            "driver_date" => text(&self.driver_date),
            "memory_vendor" => text(&self.memory_vendor),
            "memory_bytes" => number(self.memory_bytes),
            "pci_device_id" => text(&self.pci_device_id),
            "pci_address" => text(&self.pci_address),
            "rops_tmus" => rops_tmus_text(Some(self)),
            _ => None,
        }
    }
}

/// The display class key's values for the installed card.
fn registry_adapter(identity: &AdapterIdentity) -> BTreeMap<String, RegValue> {
    read_registry_adapter(identity).unwrap_or_default()
}

/// The class subkey whose `MatchingDeviceId` names this card.
///
/// Taking the first subkey that reports memory was wrong on any machine that
/// has held more than one card: Windows keeps a numbered subkey per adapter
/// it has ever installed, and the one in slot 0000 need not be the one in the
/// slot. The Z890 bench has five, and the first answered 15.92 GiB for a card
/// that is not there, so a 20 GB Radeon read as 16 GB, with the memory type
/// and vendor of the stale entry beside it. Matching on the PCI identity
/// picks the card that is; the old behaviour stays as the fallback for
/// firmware that writes no `MatchingDeviceId`.
#[cfg(windows)]
fn read_registry_adapter(identity: &AdapterIdentity) -> Result<BTreeMap<String, RegValue>, String> {
    let parent = RegKey::open_local_machine(DISPLAY_CLASS_KEY)?;
    let wanted = format!("ven_{:04x}&dev_{:04x}", identity.vendor_id, identity.device_id);
    let mut fallback = BTreeMap::new();
    for index in 0..16 {
        let Ok(name) = parent.enum_key(index) else {
            break;
        };
        // Every character a digit, and at least one of them.
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let key = parent.open(&name)?;
        let mut values = BTreeMap::new();
        for slot in 0..key.value_count()? {
            let (value_name, value) = key.enum_value(slot)?;
            values.insert(value_name, value);
        }
        if !values.get("HardwareInformation.qwMemorySize").is_some_and(RegValue::is_truthy) {
            continue;
        }
        if registry_text(values.get("MatchingDeviceId")).to_lowercase().contains(&wanted) {
            return Ok(values);
        }
        if fallback.is_empty() {
            fallback = values;
        }
    }
    Ok(fallback)
}

/// The same values, from the driver. Named as the registry names them so the one
/// reader above serves both.
#[cfg(not(windows))]
fn read_registry_adapter(identity: &AdapterIdentity) -> Result<BTreeMap<String, RegValue>, String> {
    let mut values = BTreeMap::new();
    #[cfg(target_os = "linux")]
    {
        let Some(device) = crate::gpu::amdgpu::device_path_for(identity.device_id, identity.revision) else {
            return Ok(values);
        };
        let read = |leaf: &str| std::fs::read_to_string(device.join(leaf)).ok().map(|text| text.trim().to_string());
        // This card's own entry: the first one listed is the boot display,
        // which beside an integrated GPU need not be this card.
        let adapters = wmi_util::query("Win32_VideoController")?;
        let named = adapters.iter().find(|adapter| {
            let id = adapter.str_or_empty("PNPDeviceID");
            adapter_identity(Some(std::slice::from_ref(&id)))
                .is_some_and(|found| (found.vendor_id, found.device_id) == (identity.vendor_id, identity.device_id))
        });
        if let Some(adapter) = named.or_else(|| adapters.first()) {
            values.insert("HardwareInformation.AdapterString".to_string(), RegValue::Text(adapter.str_or_empty("Name")));
        }
        if let Some(vbios) = read("vbios_version").filter(|text| !text.is_empty()) {
            values.insert("HardwareInformation.BiosString".to_string(), RegValue::Text(vbios));
        }
        if let Some(bytes) = read("mem_info_vram_total").and_then(|text| text.parse::<u64>().ok()) {
            values.insert("HardwareInformation.qwMemorySize".to_string(), RegValue::Int(bytes));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = identity;
    Ok(values)
}

/// `(shader count, bus width)` where the driver can state them rather than a table
/// having to. Linux's can; Windows' answers through the silicon table above.
#[cfg(all(target_os = "linux", not(test)))]
fn driver_silicon(location: Option<crate::system_identity::PciLocation>) -> (Option<u32>, Option<String>) {
    match crate::gpu::amdgpu::read_device_info(location) {
        Some(info) => (info.shaders(), info.bus_width()),
        None => (None, None),
    }
}

#[cfg(not(all(target_os = "linux", not(test))))]
fn driver_silicon(_location: Option<crate::system_identity::PciLocation>) -> (Option<u32>, Option<String>) {
    (None, None)
}

/// Where the card the driver's own answers above came from sits, where that can
/// be told before the walk.
#[cfg(target_os = "linux")]
fn driver_location(identity: &AdapterIdentity) -> Option<crate::system_identity::PciLocation> {
    crate::gpu::amdgpu::location_for(identity.device_id, identity.revision)
}

#[cfg(not(target_os = "linux"))]
fn driver_location(_identity: &AdapterIdentity) -> Option<crate::system_identity::PciLocation> {
    None
}

/// Render the adapter's memory the way a card is sold.
///
/// Rounded to whole gigabytes because the firmware carves a little off what
/// it reports: this card answers 17,095,983,104 bytes, which is 80 MiB under
/// a round 16 GiB. Printing 15.92 would be precise about the wrong thing.
pub fn memory_size_text(byte_count: u64) -> Option<String> {
    if byte_count == 0 {
        return None;
    }
    Some(gigabytes_text(byte_count))
}

/// `"%d GB" % round(int(byte_count) / (1024 ** 3))`.
fn gigabytes_text(byte_count: u64) -> String {
    format!("{} GB", numfmt::round_int(byte_count as f64 / 1073741824.0))
}

/// Python's `int(value)` on a registry value: a number as itself, text and
/// bytes parsed as decimal digits. What int() refused raised, and the whole
/// card read failed with it.
fn registry_int(value: &RegValue) -> Result<u64, String> {
    let parsed = match value {
        RegValue::Int(number) => return Ok(*number),
        RegValue::Text(text) => parse_int(text, 10),
        RegValue::Bytes(bytes) => std::str::from_utf8(bytes).ok().and_then(|text| parse_int(text, 10)),
        _ => None,
    };
    parsed
        .and_then(|number| u64::try_from(number).ok())
        .ok_or_else(|| format!("invalid literal for int(): {}", value.display_text()))
}

/// Render the BAR size as the verdict plus the reading behind it.
pub fn resizable_bar_text(megabytes: Option<u64>) -> Option<String> {
    let megabytes = megabytes.filter(|mb| *mb != 0)?;
    let state = if megabytes > LEGACY_BAR_MEGABYTES { "Enabled" } else { "Disabled" };
    if megabytes >= 1024 && megabytes % 1024 == 0 {
        return Some(format!("{state} ({} GB)", megabytes / 1024));
    }
    Some(format!("{state} ({megabytes} MB)"))
}

/// GPU-Z's names for the link speeds: 2.5 GT/s is "1.1", not "1.0".
pub const PCIE_GENERATIONS: &[(u32, &str)] =
    &[(1, "1.1"), (2, "2.0"), (3, "3.0"), (4, "4.0"), (5, "5.0"), (6, "6.0")];

fn generation_name(code: u32) -> Option<&'static str> {
    PCIE_GENERATIONS.iter().find(|(known, _)| *known == code).map(|(_, name)| *name)
}

/// "PCIe 5.0 x16", with how it runs now after an "@" when that differs.
///
/// The capability first, as the Intel profile's NVIDIA row writes it, then
/// GPU-Z's "@" for the live state: a Radeon narrows and slows its link at
/// idle to save power, so "PCIe 5.0 x16 @ 5.0 x2" is a card resting in a
/// full slot, not a card in the wrong one.
pub fn pcie_link_text(link: Option<&PcieLink>) -> Option<String> {
    let link = link?;
    let best = generation_name(link.max_gen)?;
    let now = generation_name(link.generation)?;
    let mut text = format!("PCIe {best} x{}", link.max_width);
    if (link.generation, link.width) != (link.max_gen, link.max_width) {
        text += &format!(" @ {now} x{}", link.width);
    }
    Some(text)
}

fn registry_text(value: Option<&RegValue>) -> String {
    let text = match value {
        Some(RegValue::Bytes(bytes)) => {
            // UTF-16LE, dropping what does not decode, as "ignore" did.
            let units: Vec<u16> =
                bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
            char::decode_utf16(units).filter_map(Result::ok).collect()
        }
        Some(value) if value.is_truthy() => value.display_text(),
        _ => String::new(),
    };
    trim_spaces(text.trim_matches('\0')).to_string()
}

/// WMI datetime yyyymmddHHMMSS -> yyyy-mm-dd, as the BIOS date reads.
pub fn driver_date_text(raw: Option<&str>) -> Option<String> {
    let raw: Vec<char> = raw.unwrap_or("").chars().collect();
    if raw.len() < 8 || !raw[..8].iter().all(char::is_ascii_digit) {
        return None;
    }
    let part = |range: std::ops::Range<usize>| raw[range].iter().collect::<String>();
    Some(format!("{}-{}-{}", part(0..4), part(4..6), part(6..8)))
}

/// What is known about the installed Radeon: `Ok(None)` when there is no
/// AMD card, which the Python returned as an empty dict.
///
/// An `Err` is the Python raising: a display class key whose memory size is
/// not a number. The profile's getter caught that and showed a dash without
/// caching anything.
pub fn read_gpu(pnp_device_ids: Option<&[String]>) -> Result<Option<RadeonGpu>, String> {
    let Some(identity) = radeon_identity(&adapter_identities(pnp_device_ids)) else {
        return Ok(None);
    };

    let mut found = RadeonGpu {
        device_id: identity.device_id,
        revision: identity.revision,
        // GPU-Z spells the revision as the bare hex byte the card reports.
        revision_text: format!("{:02X}", identity.revision),
        pci_device_id: crate::gpu::nvidia_gpu::format_device_id(
            identity.vendor_id,
            identity.device_id,
            identity.subsystem_vendor_id,
            identity.subsystem_device_id,
        ),
        ..RadeonGpu::default()
    };
    found.board_manufacturer = board_vendor(Some(identity.subsystem_vendor_id));

    let registry = registry_adapter(&identity);
    let name = registry_text(registry.get("HardwareInformation.AdapterString"));
    if !name.is_empty() {
        found.name = Some(name);
    }
    // The VBIOS part number the driver read at load, "113-EXT114484-100":
    // what AMD Software lists as the VBIOS part number. There is no ROM to
    // read it from ourselves -- see the module docs.
    let vbios = registry_text(registry.get("HardwareInformation.BiosString"));
    if !vbios.is_empty() {
        found.vbios = Some(vbios);
    }
    if let Some(value) = registry.get("HardwareInformation.qwMemorySize").filter(|v| v.is_truthy()) {
        // The emptiness test is on the value as stored, before int(): a
        // stored "0" is not empty, and reads as "0 GB".
        found.memory_size = Some(gigabytes_text(registry_int(value)?));
    }

    if let Some((_, silicon)) =
        GPU_SILICON.iter().find(|(key, _)| *key == (identity.device_id, identity.revision))
    {
        found.code_name = Some(silicon.code_name.into());
        found.technology = Some(silicon.technology.into());
        found.cores = Some(silicon.cores);
        found.rops = Some(silicon.rops);
        found.tmus = Some(silicon.tmus);
        found.memory_type = Some(silicon.memory_type.into());
        found.bus_width = Some(silicon.bus_width.into());
    }

    // The die and its node, for a card whose exact cut is not listed above.
    if let Some((_, (code_name, technology))) = GPU_FAMILY.iter().find(|(id, _)| *id == identity.device_id) {
        found.code_name.get_or_insert_with(|| (*code_name).into());
        found.technology.get_or_insert_with(|| (*technology).into());
    }

    if let Some(&(_, _, cores, rops, tmus, bus_width)) = CUTS_BY_MEMORY
        .iter()
        .find(|(id, memory, ..)| *id == identity.device_id && found.memory_size.as_deref() == Some(*memory))
    {
        found.cores = Some(cores);
        found.rops = Some(rops);
        found.tmus = Some(tmus);
        found.bus_width = Some(bus_width.into());
    }

    // The card the PNP id named, not the first AMD display function the walk
    // reaches: beside a Ryzen's integrated graphics those are two cards, and
    // the BAR, the link and ADL's memory below would describe the other one.
    //
    // Nor the first with its device ID, where the driver can say which one the
    // name and the VBIOS were read from: two of the same card share that ID.
    let known = driver_location(&identity);
    let path = match known {
        Some(location) => find_display_path_at(AMD_VENDOR_ID, location),
        None => crate::intel::x299::root_buses()
            .into_iter()
            .find_map(|bus| find_display_path_for(AMD_VENDOR_ID, Some(identity.device_id), bus, 0)),
    };
    let location = known.or_else(|| path.as_ref().and_then(|path| path.last().copied()));
    found.location = location;
    found.pci_address = location.map(|(bus, dev, func)| format!("0000:{bus:02x}:{dev:02x}.{func}"));
    if let Some(bar) = resizable_bar_text(resizable_bar_megabytes(location)) {
        found.resizable_bar = Some(bar);
    }
    if let Some(link) = pcie_link_text(pcie_link(path.as_deref()).as_ref()) {
        found.pcie_link = Some(link);
    }

    let (driver_version, driver_date) = driver_details(&identity);
    if driver_version.is_some() {
        found.driver_version = driver_version;
    }
    if driver_date.is_some() {
        found.driver_date = driver_date;
    }

    // Last, so the driver's own answers win over the table's. It reports the
    // memory type as well, which is the same GDDR6 the table claims -- read
    // rather than looked up is better on principle, and it means a card the
    // table does not know still gets a type.
    let memory = read_memory(location);
    if memory.memory_type.is_some() {
        found.memory_type = memory.memory_type;
    }
    if memory.memory_vendor.is_some() {
        found.memory_vendor = memory.memory_vendor;
    }
    if memory.memory_bytes.is_some() {
        found.memory_bytes = memory.memory_bytes;
    }
    let (shaders, bus_width) = driver_silicon(location);
    if shaders.is_some() {
        found.cores = shaders;
    }
    if bus_width.is_some() {
        found.bus_width = bus_width;
    }
    #[cfg(target_os = "linux")]
    {
        (found.tdp, found.bandwidth) = crate::gpu::amdgpu::read_stock(location);
    }
    Ok(Some(found))
}

/// Ryzen integrated GPUs by device ID: Raven and Picasso, Renoir, Lucienne,
/// Cezanne, Rembrandt, Raphael, Phoenix, Strix Point and Granite Ridge.
///
/// Only a preference between two AMD adapters, never a reason to show
/// nothing: a Ryzen with its graphics driver installed lists its iGPU as an
/// AMD adapter beside the Radeon, often first, and the block then described
/// the iGPU. An ID missing here leaves that machine as it was.
pub const INTEGRATED_DEVICE_IDS: &[u16] =
    &[0x15DD, 0x15D8, 0x1636, 0x164C, 0x1638, 0x1681, 0x164E, 0x15BF, 0x15C8, 0x150E, 0x13C0];

/// The AMD adapter to describe, from every adapter's identity: a discrete
/// card ahead of an integrated one, and otherwise the first AMD adapter.
///
/// Another vendor's adapter listed first no longer hides it either, as it
/// did when only the first adapter was looked at: an Intel board's UHD
/// Graphics ahead of a Radeon left every row of the block blank.
pub fn radeon_identity(identities: &[AdapterIdentity]) -> Option<AdapterIdentity> {
    let amd = || identities.iter().filter(|identity| identity.vendor_id == AMD_VENDOR_ID);
    amd().find(|identity| !INTEGRATED_DEVICE_IDS.contains(&identity.device_id)).or_else(|| amd().next()).copied()
}

/// The installed driver's version and release date, from the WMI entry of the
/// adapter `identity` names; the first real adapter's when none matches.
fn driver_details(identity: &AdapterIdentity) -> (Option<String>, Option<String>) {
    let Ok(adapters) = wmi_util::query("Win32_VideoController") else {
        return (None, None);
    };
    let real: Vec<&wmi_util::WmiObject> =
        adapters.iter().filter(|adapter| !adapter.str_or_empty("Name").contains("Basic Display")).collect();
    let named = real.iter().copied().find(|adapter| {
        let id = adapter.str_or_empty("PNPDeviceID");
        adapter_identity(Some(std::slice::from_ref(&id)))
            .is_some_and(|found| (found.vendor_id, found.device_id) == (identity.vendor_id, identity.device_id))
    });
    let Some(adapter) = named.or_else(|| real.first().copied()) else {
        return (None, None);
    };
    let version = adapter.str_or_empty("DriverVersion");
    let version = trim_spaces(&version);
    let version = if version.is_empty() { None } else { Some(version.to_string()) };
    let date = driver_date_text(adapter.text("DriverDate").as_deref());
    (version, date)
}

/// ROP and TM unit counts as one row, the way GPU-Z pairs them.
pub fn rops_tmus_text(found: Option<&RadeonGpu>) -> Option<String> {
    let found = found?;
    let (rops, tmus) = (found.rops?, found.tmus?);
    Some(format!("{rops} / {tmus}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- tests/test_system_info_additions.py: PcieLinkTextTest

    fn link(max_gen: u32, max_width: u32, generation: u32, width: u32) -> PcieLink {
        PcieLink { max_gen, max_width, generation, width }
    }

    #[test]
    fn a_link_at_its_best_is_one_figure() {
        assert_eq!(pcie_link_text(Some(&link(5, 16, 5, 16))).as_deref(), Some("PCIe 5.0 x16"));
    }

    #[test]
    fn a_resting_link_shows_how_it_runs_now() {
        // The bench card at idle: a Gen 5 x16 slot running Gen 5 x2.
        assert_eq!(
            pcie_link_text(Some(&link(5, 16, 5, 2))).as_deref(),
            Some("PCIe 5.0 x16 @ 5.0 x2")
        );
        assert_eq!(
            pcie_link_text(Some(&link(4, 16, 1, 16))).as_deref(),
            Some("PCIe 4.0 x16 @ 1.1 x16")
        );
    }

    #[test]
    fn nothing_read_is_nothing_shown() {
        assert_eq!(pcie_link_text(None), None);
        assert_eq!(pcie_link_text(Some(&link(9, 16, 5, 16))), None);
    }

    // --- RadeonRegistryTextTest

    #[test]
    fn the_bios_string_decodes_from_utf16() {
        let raw: Vec<u8> =
            "113-EXT114484-100\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(registry_text(Some(&RegValue::Bytes(raw))), "113-EXT114484-100");
        assert_eq!(registry_text(None), "");
    }

    // --- Beyond the Python tests: the pure formatters read_gpu is built from.

    #[test]
    fn the_formatters_render_as_gpu_z_does() {
        // The bench card's 17,095,983,104 bytes are a 16 GB card.
        assert_eq!(memory_size_text(17_095_983_104).as_deref(), Some("16 GB"));
        assert_eq!(memory_size_text(0), None);
        assert_eq!(resizable_bar_text(Some(16384)).as_deref(), Some("Enabled (16 GB)"));
        assert_eq!(resizable_bar_text(Some(256)).as_deref(), Some("Disabled (256 MB)"));
        assert_eq!(resizable_bar_text(Some(0)), None);
        assert_eq!(
            driver_date_text(Some("20250312000000.000000-000")).as_deref(),
            Some("2025-03-12")
        );
        assert_eq!(driver_date_text(Some("2025")), None);
        assert_eq!(registry_int(&RegValue::Text(" 1_024 ".into())), Ok(1024));
        assert!(registry_int(&RegValue::Bytes(vec![0, 0, 0, 4])).is_err());
    }

    #[test]
    fn a_second_sign_is_refused_as_int_refuses_it() {
        // int("+-17095983104") and int("--5") raise ValueError, so the card
        // read failed and every GPU row read the em dash; one sign is fine.
        assert!(registry_int(&RegValue::Text("+-17095983104".into())).is_err());
        assert!(registry_int(&RegValue::Text("--5".into())).is_err());
        assert_eq!(registry_int(&RegValue::Text(" +17095983104 ".into())), Ok(17_095_983_104));
        // The same parse decodes WMI's ProcessorId, where int(tail, 16)
        // raised on a doubled sign too.
        assert!(crate::system_identity::decode_wmi_processor_id(Some("178BFBFF+-B40F40")).is_err());
        assert!(crate::system_identity::decode_wmi_processor_id(Some("178BFBFF0x-40F40")).is_err());
    }

    #[test]
    fn the_radeon_is_picked_over_an_igpu_and_past_another_vendor() {
        let parse = |ids: &[&str]| {
            let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
            adapter_identities(Some(&ids))
        };
        let igpu = r"PCI\VEN_1002&DEV_13C0&SUBSYS_D0001458&REV_E6\4&1";
        let radeon = r"PCI\VEN_1002&DEV_7550&SUBSYS_2426148C&REV_C0\6&1";
        let uhd = r"PCI\VEN_8086&DEV_A780&SUBSYS_7D891462&REV_04\3&1";
        // A Ryzen's graphics listed first, then the card.
        assert_eq!(radeon_identity(&parse(&[igpu, radeon])).map(|found| found.device_id), Some(0x7550));
        // An Intel UHD listed first used to hide the Radeon altogether.
        assert_eq!(radeon_identity(&parse(&[uhd, radeon])).map(|found| found.device_id), Some(0x7550));
        // The iGPU alone is still a Radeon to describe.
        assert_eq!(radeon_identity(&parse(&[igpu])).map(|found| found.device_id), Some(0x13C0));
        assert_eq!(radeon_identity(&parse(&[uhd])), None);
    }

    #[test]
    fn another_vendors_card_is_no_radeon() {
        let ids = vec![r"PCI\VEN_10DE&DEV_2786&SUBSYS_40C61458&REV_A1\4&0".to_string()];
        assert_eq!(read_gpu(Some(&ids)), Ok(None));
        assert_eq!(read_gpu(Some(&[])), Ok(None));
    }

    #[test]
    fn the_bench_card_is_named_from_the_table_and_rops_pair_with_tmus() {
        // No registry, configuration space, WMI or ADL under test: what is left
        // is the PNP identity and the decode table.
        let ids = vec![r"PCI\VEN_1002&DEV_7550&SUBSYS_2426148C&REV_C0\6&0".to_string()];
        let found = read_gpu(Some(&ids)).unwrap().unwrap();
        assert_eq!(found.revision_text, "C0");
        assert_eq!(found.board_manufacturer.as_deref(), Some("PowerColor"));
        assert_eq!(found.code_name.as_deref(), Some("Navi 48"));
        assert_eq!(found.text("cores").as_deref(), Some("4096"));
        assert_eq!(found.text("resizable_bar"), None);
        assert_eq!(rops_tmus_text(Some(&found)).as_deref(), Some("128 / 256"));
        assert_eq!(rops_tmus_text(Some(&RadeonGpu::default())), None);
        assert_eq!(rops_tmus_text(None), None);
    }

    #[test]
    fn the_card_carries_its_own_location_for_its_sensors() {
        // A Ryzen's graphics is reached first in the walk; the Radeon is on bus
        // 3. Its sensors are read at the location the card carries, which must
        // be the Radeon's: asking ADL with none took whichever adapter answered.
        use std::collections::BTreeMap;
        let display = |device_id: u32| BTreeMap::from([(0x00, (device_id << 16) | 0x1002), (0x08, 0x0300_0000)]);
        let bridge = BTreeMap::from([(0x00, 0x14DB_1022), (0x08, 0x0604_0000), (0x0C, 1 << 16), (0x18, 3 << 8)]);
        let functions = BTreeMap::from([((0u8, 1u8, 0u8), display(0x13C0)), ((0, 2, 1), bridge), ((3, 0, 0), display(0x7550))]);
        crate::system_identity::set_thread_config_space(Some(Box::new(move |device, function, offset, bus| {
            functions.get(&(bus, device, function)).and_then(|f| f.get(&offset)).copied()
        })));
        let ids = vec![
            r"PCI\VEN_1002&DEV_13C0&SUBSYS_D0001458&REV_E6\4&1".to_string(),
            r"PCI\VEN_1002&DEV_7550&SUBSYS_2426148C&REV_C0\6&0".to_string(),
        ];
        let found = read_gpu(Some(&ids)).unwrap().unwrap();
        crate::system_identity::set_thread_config_space(None);
        assert_eq!((found.device_id, found.location), (0x7550, Some((3, 0, 0))));
    }

    #[test]
    fn a_card_only_the_family_names_gets_its_die_and_node_and_nothing_else() {
        // The Z890 bench's Sapphire RX 7900 XT. 0x744C is Navi 31 whichever
        // cut is on the board, so the die and the node are named and the
        // shader count and bus width stay absent rather than guessed from a
        // device id three different cards answer to.
        let ids = vec![r"PCI\VEN_1002&DEV_744C&SUBSYS_471E1DA2&REV_CC\6&0".to_string()];
        let found = read_gpu(Some(&ids)).unwrap().unwrap();
        assert_eq!(found.revision_text, "CC");
        assert_eq!(found.board_manufacturer.as_deref(), Some("Sapphire Technology"));
        assert_eq!(found.code_name.as_deref(), Some("Navi 31"));
        assert_eq!(found.technology.as_deref(), Some("5 nm"));
        assert_eq!(found.text("cores"), None);
        assert_eq!(found.text("bus_width"), None);
    }
}
