//! SMBIOS structure and memory decoding shared by the OS metadata readers.

use super::WmiObject;

// --- SMBIOS

/// One SMBIOS structure: its formatted area and its strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmbiosStructure {
    pub kind: u8,
    formatted: Vec<u8>,
    strings: Vec<String>,
}

impl SmbiosStructure {
    pub fn byte(&self, offset: usize) -> Option<u8> {
        self.formatted.get(offset).copied()
    }

    pub fn word(&self, offset: usize) -> Option<u16> {
        let bytes = self.formatted.get(offset..offset + 2)?;
        Some(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    pub fn dword(&self, offset: usize) -> Option<u32> {
        let bytes = self.formatted.get(offset..offset + 4)?;
        Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub fn qword(&self, offset: usize) -> Option<u64> {
        let bytes = self.formatted.get(offset..offset + 8)?;
        Some(u64::from_le_bytes(bytes.try_into().ok()?))
    }

    /// The string whose 1-based index is stored at `offset`.
    pub fn string(&self, offset: usize) -> Option<String> {
        let index = self.byte(offset)? as usize;
        if index == 0 {
            return None;
        }
        self.strings.get(index - 1).cloned()
    }
}

/// Walk a raw SMBIOS table. A truncated structure ends the walk.
pub fn parse_smbios(table: &[u8]) -> Vec<SmbiosStructure> {
    let mut found = Vec::new();
    let mut at = 0usize;
    while at + 4 <= table.len() {
        let kind = table[at];
        let length = table[at + 1] as usize;
        if length < 4 || at + length > table.len() {
            break;
        }
        let formatted = table[at..at + length].to_vec();
        let rest = &table[at + length..];
        let Some(end) = rest.windows(2).position(|bytes| bytes == [0, 0]) else {
            break;
        };
        let strings = rest[..end].split(|&byte| byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        found.push(SmbiosStructure { kind, formatted, strings });
        if kind == 127 {
            break;
        }
        at += length + end + 2;
    }
    found
}

/// A module's capacity in bytes from its Size and Extended Size fields, or
/// `None` for an empty socket.
pub fn module_capacity(size: u16, extended_mb: Option<u32>) -> Option<u64> {
    match size {
        0 | 0xFFFF => None,
        0x7FFF => Some(((extended_mb? & 0x7FFF_FFFF) as u64) << 20),
        size if size & 0x8000 != 0 => Some(((size & 0x7FFF) as u64) << 10),
        size => Some((size as u64) << 20),
    }
}

/// A speed field, with the extended field that replaces it when it reads 0xFFFF.
fn module_speed(speed: Option<u16>, extended: Option<u32>) -> Option<u64> {
    match speed? {
        0 => None,
        0xFFFF => extended.map(|value| (value & 0x7FFF_FFFF) as u64).filter(|value| *value != 0),
        speed => Some(speed as u64),
    }
}

/// `Win32_PhysicalMemory` from Type 17. Installed modules only, as WMI lists
/// them: a socket with nothing in it has no capacity and is not an object.
pub fn physical_memory_from(structures: &[SmbiosStructure]) -> Vec<WmiObject> {
    let mut modules = Vec::new();
    for (index, device) in structures.iter().filter(|s| s.kind == 17).enumerate() {
        let Some(capacity) = device.word(0x0C).and_then(|size| module_capacity(size, device.dword(0x1C))) else {
            continue;
        };
        let mut module = WmiObject::new()
            .with("Name", "Physical Memory")
            .with("Description", "Physical Memory")
            .with("Tag", format!("Physical Memory {index}"))
            .with("Capacity", capacity.to_string());
        for (field, offset) in [
            ("DeviceLocator", 0x10),
            ("BankLabel", 0x11),
            ("Manufacturer", 0x17),
            ("SerialNumber", 0x18),
            ("AssetTag", 0x19),
            ("PartNumber", 0x1A),
        ] {
            if let Some(value) = device.string(offset) {
                module = module.with(field, value);
            }
        }
        for (field, offset) in [
            ("TotalWidth", 0x08),
            ("DataWidth", 0x0A),
            ("MinVoltage", 0x22),
            ("MaxVoltage", 0x24),
            ("ConfiguredVoltage", 0x26),
            ("TypeDetail", 0x13),
        ] {
            if let Some(value) = device.word(offset).filter(|value| *value != 0xFFFF) {
                module = module.with(field, value as u64);
            }
        }
        if let Some(form_factor) = device.byte(0x0E) {
            module = module.with("FormFactor", form_factor as u64);
        }
        if let Some(memory_type) = device.byte(0x12) {
            module = module.with("SMBIOSMemoryType", memory_type as u64).with("MemoryType", memory_type as u64);
        }
        // Bits 3:0 are the rank count, which is what WMI's Attributes reports.
        if let Some(attributes) = device.byte(0x1B) {
            module = module.with("Attributes", (attributes & 0x0F) as u64);
        }
        if let Some(speed) = module_speed(device.word(0x15), device.dword(0x54)) {
            module = module.with("Speed", speed);
        }
        if let Some(speed) = module_speed(device.word(0x20), device.dword(0x58)) {
            module = module.with("ConfiguredClockSpeed", speed);
        }
        modules.push(module);
    }
    modules
}

/// `Win32_PhysicalMemoryArray` from Type 16.
pub fn physical_memory_array_from(structures: &[SmbiosStructure]) -> Vec<WmiObject> {
    structures
        .iter()
        .filter(|s| s.kind == 16)
        .enumerate()
        .map(|(index, array)| {
            let mut object = WmiObject::new().with("Tag", format!("Physical Memory Array {index}"));
            if let Some(devices) = array.word(0x0D) {
                object = object.with("MemoryDevices", devices as u64);
            }
            if let Some(handle) = array.word(2) {
                let enumerated = structures.iter()
                    .filter(|device| device.kind == 17 && device.word(4) == Some(handle))
                    .count();
                if enumerated != 0 {
                    object = object.with("EnumeratedMemoryDevices", enumerated as u64);
                }
            }
            let kilobytes = match array.dword(0x07) {
                Some(0x8000_0000) => array.qword(0x0F).map(|bytes| bytes >> 10),
                other => other.map(u64::from),
            };
            if let Some(kilobytes) = kilobytes {
                object = object.with("MaxCapacity", kilobytes);
            }
            object
        })
        .collect()
}

#[cfg(windows)]
pub(super) mod windows {
    use std::sync::OnceLock;

    use ::windows::Win32::System::SystemInformation::{FIRMWARE_TABLE_PROVIDER, GetSystemFirmwareTable};

    use super::{SmbiosStructure, WmiObject, parse_smbios, physical_memory_array_from, physical_memory_from};

    const RAW_HEADER_SIZE: usize = 8;
    static TABLE: OnceLock<Option<Vec<SmbiosStructure>>> = OnceLock::new();

    pub(in super::super) fn with_fallback(
        class: &str,
        result: Result<Vec<WmiObject>, String>,
    ) -> Result<Vec<WmiObject>, String> {
        if result.as_ref().is_ok_and(|objects| !objects.is_empty()) {
            return result;
        }
        if !matches!(class, "Win32_PhysicalMemory" | "Win32_PhysicalMemoryArray" | "Win32_BaseBoard" | "Win32_BIOS") {
            return result;
        }
        let Some(table) = TABLE.get_or_init(read_table) else {
            return result;
        };
        let objects = records_for_class(class, table);
        if objects.is_empty() { result } else { Ok(objects) }
    }

    /// Fast native platform metadata (`(cpu_vendor, cpu_name, smbios_memory_types, board_product)`)
    /// read directly from CPUID + `GetSystemFirmwareTable(RSMB)` in under 0.5 ms, avoiding cold
    /// WMI COM startup before the window opens.
    #[cfg(target_arch = "x86_64")]
    pub(in super::super) fn fast_platform_metadata() -> Option<(String, String, Vec<i64>, String)> {
        let (vendor, brand) = cpuid_vendor_and_brand()?;
        let table = TABLE.get_or_init(read_table).as_ref()?;
        let mut memory_types = Vec::new();
        for device in table.iter().filter(|s| s.kind == 17) {
            if device.word(0x0C).and_then(|size| super::module_capacity(size, device.dword(0x1C))).is_none() {
                continue;
            }
            if let Some(kind) = device.byte(0x12) {
                memory_types.push(i64::from(kind));
            }
        }
        if memory_types.is_empty() {
            return None;
        }
        let board_product = table
            .iter()
            .find(|entry| entry.kind == 2)
            .and_then(|entry| entry.string(5))
            .unwrap_or_default();
        Some((vendor, brand, memory_types, board_product))
    }

    #[cfg(target_arch = "x86_64")]
    fn cpuid_vendor_and_brand() -> Option<(String, String)> {
        use std::arch::x86_64::__cpuid;
        let leaf0 = __cpuid(0);
        let mut vendor_bytes = [0u8; 12];
        vendor_bytes[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
        vendor_bytes[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
        vendor_bytes[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());
        let vendor = String::from_utf8_lossy(&vendor_bytes).trim().to_string();

        let ext_max = __cpuid(0x8000_0000).eax;
        if ext_max < 0x8000_0004 {
            return None;
        }
        let mut brand_bytes = [0u8; 48];
        for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].into_iter().enumerate() {
            let r = __cpuid(leaf);
            let base = i * 16;
            brand_bytes[base..base + 4].copy_from_slice(&r.eax.to_le_bytes());
            brand_bytes[base + 4..base + 8].copy_from_slice(&r.ebx.to_le_bytes());
            brand_bytes[base + 8..base + 12].copy_from_slice(&r.ecx.to_le_bytes());
            brand_bytes[base + 12..base + 16].copy_from_slice(&r.edx.to_le_bytes());
        }
        let end = brand_bytes.iter().position(|&b| b == 0).unwrap_or(brand_bytes.len());
        let brand = String::from_utf8_lossy(&brand_bytes[..end]).trim().to_string();
        if vendor.is_empty() || brand.is_empty() {
            return None;
        }
        Some((vendor, brand))
    }

    fn read_table() -> Option<Vec<SmbiosStructure>> {
        let provider = FIRMWARE_TABLE_PROVIDER(u32::from_be_bytes(*b"RSMB"));
        // SAFETY: the first call queries the size and the second call receives a
        // writable buffer of that size. A larger returned size means no read.
        let size = unsafe { GetSystemFirmwareTable(provider, 0, None) } as usize;
        if size < RAW_HEADER_SIZE {
            return None;
        }
        let mut raw = vec![0; size];
        let read = unsafe { GetSystemFirmwareTable(provider, 0, Some(&mut raw)) } as usize;
        let data = raw.get(..read).and_then(table_payload)?;
        Some(parse_smbios(data))
    }

    fn table_payload(raw: &[u8]) -> Option<&[u8]> {
        // RawSMBIOSData has four version bytes, then a little-endian length.
        let size = u32::from_le_bytes(raw.get(4..RAW_HEADER_SIZE)?.try_into().ok()?) as usize;
        raw.get(RAW_HEADER_SIZE..)?.get(..size)
    }

    fn records_for_class(class: &str, table: &[SmbiosStructure]) -> Vec<WmiObject> {
        let (kind, fields): (u8, &[(&str, usize)]) = match class {
            "Win32_PhysicalMemory" => return physical_memory_from(table),
            "Win32_PhysicalMemoryArray" => return physical_memory_array_from(table),
            "Win32_BaseBoard" => (2, &[("Manufacturer", 4), ("Product", 5), ("Version", 6)]),
            "Win32_BIOS" => (0, &[("Manufacturer", 4), ("SMBIOSBIOSVersion", 5)]),
            _ => return Vec::new(),
        };
        table.iter().filter(|entry| entry.kind == kind).map(|entry| {
            let mut object = WmiObject::new();
            for &(field, offset) in fields {
                if let Some(value) = entry.string(offset) {
                    object = object.with(field, value);
                }
            }
            if kind == 0
                && let Some(date) = entry.string(8).as_deref().and_then(bios_date)
            {
                object = object.with("ReleaseDate", date);
            }
            object
        }).collect()
    }

    fn bios_date(date: &str) -> Option<String> {
        // Convert SMBIOS MM/DD/YYYY to the date prefix of a WMI datetime.
        let mut parts = date.trim().split('/');
        let month = parts.next()?.parse::<u8>().ok()?;
        let day = parts.next()?.parse::<u8>().ok()?;
        let year = parts.next()?;
        (parts.next().is_none() && year.len() == 4 && year.bytes().all(|byte| byte.is_ascii_digit())
            && (1..=12).contains(&month) && (1..=31).contains(&day))
            .then(|| format!("{year}{month:02}{day:02}000000.000000+000"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn raw_windows_table_decodes_bios_board_and_installed_memory() {
            let mut data = Vec::new();
            data.extend([0, 9, 0, 0, 1, 2, 0, 0, 3]);
            data.extend(b"Vendor\x001302\x0003/15/2018\0\0");
            data.extend([2, 7, 0, 0, 1, 2, 3]);
            data.extend(b"ASUSTeK\0STRIX Z270E GAMING\0Rev 1\0\0");
            let mut array = [0; 15];
            array[0] = 16;
            array[1] = 15;
            array[13] = 4;
            data.extend(array);
            data.extend([0, 0]);
            let mut dimm = [0; 40];
            dimm[0] = 17;
            dimm[1] = 40;
            dimm[12..14].copy_from_slice(&4096u16.to_le_bytes());
            dimm[0x10] = 1;
            dimm[0x12] = 0x1a;
            dimm[0x20..0x22].copy_from_slice(&2400u16.to_le_bytes());
            dimm[0x26..0x28].copy_from_slice(&1200u16.to_le_bytes());
            data.extend(dimm);
            data.extend(b"ChannelA-DIMM2\0\0");
            dimm[12..14].fill(0);
            data.extend(dimm);
            data.extend(b"ChannelA-DIMM1\0\0");
            data.extend([127, 4, 0, 0, 0, 0]);
            let mut raw = vec![0, 3, 0, 0];
            raw.extend((data.len() as u32).to_le_bytes());
            raw.extend(data);

            assert!(table_payload(&raw[..raw.len() - 1]).is_none());
            let table = parse_smbios(table_payload(&raw).unwrap());
            let bios = records_for_class("Win32_BIOS", &table);
            assert_eq!(bios[0].str_or_empty("SMBIOSBIOSVersion"), "1302");
            assert_eq!(bios[0].str_or_empty("ReleaseDate"), "20180315000000.000000+000");
            let boards = records_for_class("Win32_BaseBoard", &table);
            assert_eq!(boards[0].str_or_empty("Product"), "STRIX Z270E GAMING");
            let arrays = records_for_class("Win32_PhysicalMemoryArray", &table);
            assert_eq!(arrays[0].int("MemoryDevices"), Some(4));
            assert_eq!(arrays[0].int("EnumeratedMemoryDevices"), Some(2));
            let memory = records_for_class("Win32_PhysicalMemory", &table);
            assert_eq!(memory.len(), 1);
            assert_eq!(memory[0].str_or_empty("DeviceLocator"), "ChannelA-DIMM2");
            assert_eq!(memory[0].int("ConfiguredClockSpeed"), Some(2400));
            assert_eq!(memory[0].int("ConfiguredVoltage"), Some(1200));
        }
    }
}
