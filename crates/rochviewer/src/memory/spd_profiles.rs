//! Read and decode the information shown on the SPD tab.
//!
//! The transport remains in the generation-specific SPD modules.  This module
//! turns their byte maps into a small display model and joins each SPD
//! address to the physical slot name reported by SMBIOS.
//!
//! The display model stays keyed by name, as the Python dicts were: a record
//! is a map of field name to [`SpdValue`] plus its profile columns, and each
//! profile column a map of row key to value. The SPD page asks for its rows by
//! key and prints whatever it finds, and the decoders, the identity readers
//! and the slot join each add a different set of fields.

mod shared_ddr4;
pub(crate) use shared_ddr4::{CHANNEL_LIMITS, channel_limits};

use std::collections::BTreeMap;
use std::fmt;

use super::ddr5_spd::{EM_DASH, decode_jep106_id, decode_manufacture_date};
use super::ddr5_telemetry::{ReaderFactory, SpdBytes};
use super::dimm_inventory::DimmModule;
use crate::numfmt;
use crate::platform_profiles::Platform;
use crate::row::Channel;
use crate::system_identity::trim_spaces;
use crate::timings::Backend;

/// One displayed value: what the Python dicts held.
#[derive(Clone, Debug, PartialEq)]
pub enum SpdValue {
    /// Python `None`: the page shows nothing.
    None,
    Int(i64),
    Text(String),
}

impl SpdValue {
    pub fn text(value: &str) -> Self {
        SpdValue::Text(value.to_string())
    }

    /// `str(value)`, or `None` for a missing value.
    pub fn display(&self) -> Option<String> {
        match self {
            SpdValue::None => None,
            SpdValue::Int(i) => Some(i.to_string()),
            SpdValue::Text(s) => Some(s.clone()),
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            SpdValue::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            SpdValue::Text(s) => Some(s),
            _ => None,
        }
    }

    /// Python truthiness: `None`, `0` and `""` are false.
    pub fn is_truthy(&self) -> bool {
        match self {
            SpdValue::None => false,
            SpdValue::Int(i) => *i != 0,
            SpdValue::Text(s) => !s.is_empty(),
        }
    }
}

impl fmt::Display for SpdValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpdValue::None => f.write_str("None"),
            SpdValue::Int(i) => write!(f, "{i}"),
            SpdValue::Text(s) => f.write_str(s),
        }
    }
}

impl From<i64> for SpdValue {
    fn from(value: i64) -> Self {
        SpdValue::Int(value)
    }
}

impl From<&str> for SpdValue {
    fn from(value: &str) -> Self {
        SpdValue::Text(value.to_string())
    }
}

impl From<String> for SpdValue {
    fn from(value: String) -> Self {
        SpdValue::Text(value)
    }
}

impl From<Option<i64>> for SpdValue {
    fn from(value: Option<i64>) -> Self {
        value.map_or(SpdValue::None, SpdValue::Int)
    }
}

/// A record's named fields.
pub type SpdFields = BTreeMap<String, SpdValue>;

/// One profile column: row key -> value.
pub type SpdProfile = BTreeMap<&'static str, SpdValue>;

/// One module as the SPD tab shows it: its fields and its profile columns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpdRecord {
    pub fields: SpdFields,
    pub profiles: Vec<SpdProfile>,
}

impl SpdRecord {
    /// SPD and Advanced share the same display. Only Z270 attaches duration
    /// equivalents, leaving the underlying nanosecond values intact.
    pub fn profile_text(&self, index: usize, key: &str) -> Option<String> {
        let profile = self.profiles.get(index)?;
        let value = profile.get(key)?.display()?;
        if value.ends_with(" ns")
            && let Some(nck) = profile.get(format!("{key}_nck").as_str()).and_then(SpdValue::as_int)
        {
            return Some(format!("{value} ({nck} nCK)"));
        }
        Some(value)
    }

    pub fn get(&self, key: &str) -> Option<&SpdValue> {
        self.fields.get(key)
    }

    /// `str(record[key])`, `None` when absent or `None`.
    pub fn text(&self, key: &str) -> Option<String> {
        self.get(key).and_then(SpdValue::display)
    }

    pub fn set(&mut self, key: &str, value: impl Into<SpdValue>) {
        self.fields.insert(key.to_string(), value.into());
    }

    /// `record.update(fields)`.
    pub fn update(&mut self, fields: &SpdFields) {
        for (key, value) in fields {
            self.fields.insert(key.clone(), value.clone());
        }
    }

    fn truthy(&self, key: &str) -> bool {
        self.get(key).is_some_and(SpdValue::is_truthy)
    }
}

/// Decoding stopped where the Python raised. The message is the Python
/// exception's, which the SPD page printed.
pub type DecodeError = String;

/// The extension block's decode: its name and the profiles it carries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct XmpDecode {
    pub extension: String,
    pub profiles: Vec<SpdProfile>,
    /// EXPO's profiles (DDR5 only), kept apart from XMP's.
    pub expo_profiles: Vec<SpdProfile>,
}

pub const DDR4: u8 = 0x0C;
pub const MTB_PS: i64 = 125;
pub const FTB_PS: i64 = 1;

pub const DDR4_MODULE_TYPES: &[(u8, &str)] = &[
    (0x01, "RDIMM"),
    (0x02, "UDIMM"),
    (0x03, "SO-DIMM"),
    (0x04, "LRDIMM"),
    (0x05, "Mini-RDIMM"),
    (0x06, "Mini-UDIMM"),
    (0x08, "72b SO-RDIMM"),
    (0x09, "72b SO-UDIMM"),
    (0x0C, "16b SO-DIMM"),
    (0x0D, "32b SO-DIMM"),
];

fn table_get<K: PartialEq + Copy, V: Copy>(table: &[(K, V)], key: K) -> Option<V> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn byte(values: &SpdBytes, offset: u32) -> i64 {
    values.get(&offset).copied().unwrap_or(0) as i64
}

fn signed_byte(value: i64) -> i64 {
    let value = value & 0xFF;
    if value & 0x80 != 0 { value - 0x100 } else { value }
}

/// One DDR4 timing in picoseconds: a medium-timebase byte and its signed
/// fine correction.
///
/// Every timing read through here is a single MTB byte in DDR4's layout; the
/// ones with an upper nibble (tRAS, tRC) are decoded where they are read. The
/// Python took an `upper` offset as well and defaulted it to 0, which made it
/// SPD byte 0 -- 0x23 on every DDR4 module, the bytes-used field -- so a dump
/// that included it decoded tCK as nearly 1.1 us. The live reader starts at
/// byte 2, which is the only reason that never showed.
fn time_ps(values: &SpdBytes, coarse_offset: u32, fine_offset: Option<u32>) -> i64 {
    let coarse = byte(values, coarse_offset);
    let fine = fine_offset.map_or(0, |offset| signed_byte(byte(values, offset)));
    coarse * MTB_PS + fine * FTB_PS
}

fn word_time_ps(values: &SpdBytes, offset: u32) -> Option<i64> {
    let value = u16::from_le_bytes([*values.get(&offset)?, *values.get(&(offset + 1))?]);
    (value != u16::MAX).then(|| i64::from(value) * MTB_PS)
}

fn nibble_time_ps(values: &SpdBytes, upper: u32, lower: u32, shift: u32) -> Option<i64> {
    let high = i64::from((*values.get(&upper)? >> shift) & 0x0f);
    Some(((high << 8) | i64::from(*values.get(&lower)?)) * MTB_PS)
}

fn corrected_time_ps(values: &SpdBytes, coarse: u32, fine: u32) -> Option<i64> {
    let coarse = *values.get(&coarse)?;
    let fine = *values.get(&fine)?;
    (coarse != 0).then(|| i64::from(coarse) * MTB_PS + signed_byte(i64::from(fine)) * FTB_PS)
}

fn add_ddr4_times<const N: usize>(profile: &mut SpdProfile, timings: [(&'static str, Option<i64>); N]) {
    for (name, time) in timings {
        if let Some(time) = time.filter(|&time| time > 0) {
            // Keep the encoded duration, including any signed picosecond
            // correction. Firmware selects the actual controller cycle count.
            let ns = format!("{:.3}", time as f64 / 1000.0);
            profile.insert(name, format!("{} ns", ns.trim_end_matches('0').trim_end_matches('.')).into());
        }
    }
}

fn add_ddr4_refresh_and_activation_times(
    profile: &mut SpdProfile,
    values: &SpdBytes,
    start: u32,
    trrd_s_fine: u32,
    trrd_l_fine: u32,
) {
    // The base block and XMP 2.0 keep these six fields in the same order.
    add_ddr4_times(profile, [
        ("trfc1", word_time_ps(values, start)),
        ("trfc2", word_time_ps(values, start + 2)),
        ("trfc4", word_time_ps(values, start + 4)),
        ("tfaw", nibble_time_ps(values, start + 6, start + 7, 0)),
        ("trrd_s", corrected_time_ps(values, start + 8, trrd_s_fine)),
        ("trrd_l", corrected_time_ps(values, start + 9, trrd_l_fine)),
    ]);
}

fn clock_cycles(time_ps: i64, tck_ps: i64) -> Option<i64> {
    if time_ps == 0 || tck_ps == 0 {
        return None;
    }
    // XMP defines a 0.01-clock guardband before rounding up.
    Some(((time_ps as f64 / tck_ps as f64) - 0.01).ceil() as i64)
}

fn jedec_clock_cycles(time_ps: i64, tck_ps: i64) -> Option<i64> {
    // Annex L §8.1.18 uses a 974/1000 correction for integer rounding.
    (time_ps > 0).then(|| (time_ps * 1000 / tck_ps + 974) / 1000)
}

fn data_rate(tck_ps: i64) -> Result<i64, DecodeError> {
    if tck_ps == 0 {
        return Err("float division by zero".into());
    }
    let raw = 2_000_000.0 / tck_ps as f64;
    let jedec_bins = [800, 1066, 1333, 1600, 1866, 2133, 2400, 2666, 2933, 3200];
    let mut nearest = jedec_bins[0];
    for value in jedec_bins {
        if (value as f64 - raw).abs() < (nearest as f64 - raw).abs() {
            nearest = value;
        }
    }
    Ok(if (nearest as f64 - raw).abs() <= 40.0 { nearest } else { numfmt::round_int(raw / 100.0) * 100 })
}

fn supported_cls(values: &SpdBytes, start: u32) -> Vec<i64> {
    // JEDEC Annex L §8.1.21. The last two bits are reserved and the range selector.
    let lowest_cl = if byte(values, start + 3) & 0x80 == 0 { 7 } else { 23 };
    (0..30)
        .filter(|&bit| byte(values, start + bit / 8) & (1 << (bit % 8)) != 0)
        .map(|bit| lowest_cl + i64::from(bit))
        .collect()
}

fn xmp2_supported_cls(values: &SpdBytes, start: u32) -> Option<Vec<i64>> {
    // XMP 2.0 uses a fixed CL7–24 range, without the JEDEC range selector.
    let mask = u32::from_le_bytes([
        *values.get(&start)?,
        *values.get(&(start + 1))?,
        *values.get(&(start + 2))?,
        *values.get(&(start + 3))?,
    ]);
    if mask == 0 || mask >> 18 != 0 {
        return None;
    }
    Some((7..=24).filter(|cl| mask & (1 << (cl - 7)) != 0).collect())
}

fn add_ddr4_cas_options(profile: &mut SpdProfile, options: &[i64]) {
    let mask = options.iter().fold(0i64, |mask, cl| mask | (1 << cl));
    profile.insert("cas_options_mask", mask.into());
    profile.insert("cas_options", cas_ranges(options).into());
}

fn cas_ranges(options: &[i64]) -> String {
    let mut codes = options.iter().copied().peekable();
    let mut ranges = Vec::new();
    while let Some(start) = codes.next() {
        let mut end = start;
        while codes.peek() == Some(&(end + 1)) {
            end += 1;
            codes.next();
        }
        ranges.push(if start == end { start.to_string() } else { format!("{start}–{end}") });
    }
    if ranges.is_empty() { "None".into() } else { ranges.join(", ") }
}

fn ddr4_profile(
    name: String,
    tck_ps: i64,
    rate: i64,
    [cl, trcd, trp, tras, trc]: [Option<i64>; 5],
    voltage_mv: i64,
) -> SpdProfile {
    let clock_mhz = numfmt::round_int(1_000_000.0 / tck_ps as f64);
    let voltage = voltage_mv as f64 / 1000.0;
    SpdProfile::from([
        ("name", SpdValue::Text(name)),
        ("frequency", SpdValue::Text(format!("{clock_mhz} MHz"))),
        ("data_rate", SpdValue::Text(format!("DDR4-{rate}"))),
        ("tck_ps", tck_ps.into()),
        ("cl", cl.into()),
        ("trcd", trcd.into()),
        ("trp", trp.into()),
        ("tras", tras.into()),
        ("trc", trc.into()),
        ("voltage", SpdValue::Text(format!("{voltage:.2} V"))),
        ("voltage_mv", voltage_mv.into()),
    ])
}

/// Die density, ranks, and bus organization from JEDEC DDR4 SPD §8.1.
fn ddr4_makeup(values: &SpdBytes) -> SpdFields {
    let density = values.get(&4)
        .and_then(|code| [256i64, 512, 1024, 2048, 4096, 8192, 16384, 32768, 12288, 24576].get((code & 0xf) as usize))
        .copied();
    let rank_byte = values.get(&12).copied();
    let device_width = rank_byte.map(|code| code & 7).filter(|&code| code <= 3).map(|code| 4i64 << code);
    let rank_count = rank_byte.map(|code| i64::from((code >> 3) & 7) + 1);
    let bus_byte = values.get(&13).copied();
    let bus_width = bus_byte.map(|code| code & 7).filter(|&code| code <= 3).map(|code| 8i64 << code);
    let package = values.get(&6).copied().filter(|code| code & 0x0c == 0);
    let dies = package.filter(|code| code & 0x80 != 0).map(|code| ((code >> 4) & 7) + 1);

    let mut found = SpdFields::new();
    if let Some(ranks) = rank_count {
        found.insert("rank".into(), format!("{ranks}R").into());
    }
    if let Some(code) = rank_byte.filter(|code| code & 0x80 == 0) {
        found.insert("rank_mix".into(), if code & 0x40 == 0 { "Symmetric" } else { "Asymmetric" }.into());
        found.insert("spd_package_ranks".into(), rank_count.into());
        found.insert("spd_device_width".into(), device_width.into());
    }
    if let (Some(density), Some(width)) = (density, device_width) {
        let die_size = if density >= 1024 { format!("{} Gb", density / 1024) } else { format!("{density} Mb") };
        let stack = dies.map_or_else(String::new, |dies| format!(" ({dies} dies/package)"));
        found.insert("organization".into(), format!("{die_size} ×{width}{stack}").into());
    }
    if let (Some(bus), Some(code)) = (bus_width, bus_byte) {
        match (code >> 3) & 3 {
            0 => found.insert("module_bus_width".into(), format!("{bus} bits").into()),
            1 => found.insert("module_bus_width".into(), format!("{bus} bits + 8-bit extension").into()),
            _ => None,
        };
    }
    if let Some(sensor) = values.get(&14).filter(|code| *code & 0x7f == 0) {
        found.insert("thermal_sensor".into(), if sensor & 0x80 == 0 { "Absent" } else { "Present" }.into());
    }
    if let Some(code) = values.get(&4) {
        let group_bits = code >> 6;
        let bank_code = (code >> 4) & 3;
        if group_bits < 3 && bank_code < 2 {
            let banks = 4 << bank_code;
            let layout = if group_bits == 0 {
                format!("{banks} banks, ungrouped")
            } else {
                format!("{} × {banks}", 1 << group_bits)
            };
            found.insert("bank_layout".into(), layout.into());
        }
    }
    if let Some(code) = values.get(&5).filter(|code| **code & 0xc0 == 0) {
        let row_code = (code >> 3) & 7;
        let column_code = code & 7;
        if row_code <= 6 && column_code <= 3 {
            found.insert("address_bits".into(), format!("{} / {}", row_code + 12, column_code + 9).into());
        }
    }
    let package_type = match package {
        Some(0) => Some("Monolithic"),
        Some(code) if code & 0x80 != 0 => match code & 3 {
            0 => Some("Stacked"),
            1 => Some("Multi-load stack"),
            2 => Some("3DS"),
            _ => None,
        },
        _ => None,
    };
    if let Some(package_type) = package_type {
        found.insert("package_type".into(), package_type.into());
    }

    // Multi-load packages already encode every rank in byte 12. 3DS
    // packages multiply logical ranks by the stack height. Asymmetric
    // modules can use the firmware inventory for capacity.
    let logical_ranks_per_package = match package {
        Some(0) => Some(1),
        Some(code) if code & 0x83 == 0x81 => Some(1),
        Some(code) if code & 0x83 == 0x82 => dies.map(i64::from),
        _ => None,
    };
    if let (Some(density), Some(device), Some(bus), Some(ranks), Some(logical)) =
        (density, device_width, bus_width, rank_count, logical_ranks_per_package)
        && rank_byte.is_some_and(|code| code & 0x40 == 0)
        && bus >= device
    {
        let capacity_mib = density * (bus / device) * ranks * logical / 8;
        let capacity = if capacity_mib % 1024 == 0 {
            format!("{} GB", capacity_mib / 1024)
        } else {
            format!("{capacity_mib} MiB")
        };
        found.insert("capacity".into(), capacity.into());
        if rank_byte.is_some_and(|code| code & 0x80 == 0) {
            found.insert("spd_capacity_mib".into(), capacity_mib.into());
        }
    }
    found
}

fn ddr4_optional_features(record: &mut SpdRecord, values: &SpdBytes) {
    // JEDEC DDR4 SPD Tables 22 and 24 describe module capabilities.
    if let Some(code) = values.get(&7).filter(|code| **code >> 4 < 3) {
        let limit = match code & 0xf {
            0 => Some("Untested".to_owned()),
            count @ 1..=6 => {
                let window = 8192 >> (code >> 4);
                Some(format!("{}k / {window} × tREFI", u16::from(8 - count) * 100))
            }
            8 => Some("Unlimited".to_owned()),
            _ => None,
        };
        if let Some(limit) = limit {
            record.set("activate_limit", limit);
        }
    }
    if let Some(code) = values.get(&9).filter(|code| **code & 0xf == 0) {
        let ppr = match code >> 4 {
            0 => Some("Unsupported"),
            4 => Some("Hard"),
            5 => Some("Hard + MBIST"),
            6 => Some("Hard + soft"),
            7 => Some("Hard + soft + MBIST"),
            _ => None,
        };
        if let Some(ppr) = ppr {
            record.set("post_package_repair", ppr);
        }
    }
}

/// Decode the module description and representative JEDEC profiles; `None`
/// when the bytes are not DDR4's.
pub fn decode_ddr4_base(values: &SpdBytes) -> Result<Option<SpdRecord>, DecodeError> {
    ddr4_base_grades(values, false)
}

fn ddr4_base_grades(values: &SpdBytes, all_grades: bool) -> Result<Option<SpdRecord>, DecodeError> {
    if byte(values, 2) != DDR4 as i64 {
        return Ok(None);
    }
    let tck_min = corrected_time_ps(values, 18, 125).filter(|&time| time > 0);
    let tck_max = corrected_time_ps(values, 19, 124).filter(|&time| time > 0);
    let taa_ps = time_ps(values, 24, Some(123));
    let trcd_ps = time_ps(values, 25, Some(122));
    let trp_ps = time_ps(values, 26, Some(121));
    let upper = byte(values, 27);
    let tras_ps = (((upper & 0x0F) << 8) | byte(values, 28)) * MTB_PS;
    let mut trc_ps = (((upper >> 4) << 8) | byte(values, 29)) * MTB_PS;
    trc_ps += signed_byte(byte(values, 120)) * FTB_PS;

    // Annex L Table 42. The compact layout reserves three columns for
    // JEDEC. Z270 has a scrolling table and can compare lower rates too.
    const GRADES: [(i64, i64); 7] = [
        (3200, 625), (2933, 682), (2666, 750), (2400, 833), (2133, 937), (1866, 1071), (1600, 1250),
    ];
    let supported = supported_cls(values, 20);
    let is_3ds = byte(values, 6) & 0x83 == 0x82;
    let mut profiles: Vec<_> = GRADES.into_iter()
        .filter_map(|(rate, tck)| {
            let min = tck_min?;
            // Allow a picosecond for alternate encodings of the same grade.
            let max = tck_max.unwrap_or(min);
            if max < min || tck < min - 1 || tck > max + 1 {
                return None;
            }
            let mut cycles = [taa_ps, trcd_ps, trp_ps, tras_ps, trc_ps].map(|time| jedec_clock_cycles(time, tck));
            let required_cl = cycles[0]?;
            // Conventional DDR4 limits tAA to 18 ns. 3DS limits are device-specific.
            let options = supported.iter().copied()
                .filter(|&cl| cl >= required_cl && (is_3ds || cl * tck <= 18_000))
                .collect::<Vec<_>>();
            cycles[0] = Some(*options.first()?);
            let mut item = ddr4_profile(format!("JEDEC {rate}"), tck, rate, cycles, 1200);
            if (20..24).all(|offset| values.contains_key(&offset)) {
                add_ddr4_cas_options(&mut item, &options);
            }
            add_ddr4_refresh_and_activation_times(&mut item, values, 30, 119, 118);
            add_ddr4_times(&mut item, [
                ("tccd_l", corrected_time_ps(values, 40, 117)),
                ("twr", nibble_time_ps(values, 41, 42, 0)),
                ("twtr_s", nibble_time_ps(values, 43, 44, 0)),
                ("twtr_l", nibble_time_ps(values, 43, 45, 4)),
            ]);
            Some(item)
        })
        .take(if all_grades { GRADES.len() } else { 3 })
        .collect();
    profiles.reverse();

    let module_code = (byte(values, 3) & 0x0F) as u8;
    let module_type = table_get(DDR4_MODULE_TYPES, module_code);
    let mut record = SpdRecord { fields: ddr4_makeup(values), profiles };
    ddr4_optional_features(&mut record, values);
    record.set("memory_type", "DDR4");
    record.set("module_type", module_type.map(str::to_string).unwrap_or_else(|| format!("Type 0x{module_code:X}")));
    record.set(
        "max_bandwidth",
        if let Some(tck_ps) = tck_min {
            format!("DDR4-{} ({} MHz)", data_rate(tck_ps)?, numfmt::round_int(1_000_000.0 / tck_ps as f64))
        } else {
            EM_DASH.to_string()
        },
    );
    if let (Some(min), Some(max)) = (tck_min, tck_max) && max >= min {
        record.set("tck_range", format!("{:.3}–{:.3} ns", min as f64 / 1000.0, max as f64 / 1000.0));
    }
    Ok(Some(record))
}

/// Decode the two profile slots defined by Intel XMP 2.0.
pub fn decode_ddr4_xmp(values: &SpdBytes) -> Result<XmpDecode, DecodeError> {
    if (byte(values, 384), byte(values, 385)) != (0x0C, 0x4A) {
        return Ok(XmpDecode { extension: EM_DASH.to_string(), ..XmpDecode::default() });
    }
    let revision = byte(values, 387);
    let mut result =
        XmpDecode { extension: format!("XMP {}.{}", revision >> 4, revision & 0x0F), ..XmpDecode::default() };
    let enabled = byte(values, 386);
    for (index, base) in [393u32, 440].into_iter().enumerate() {
        if enabled & (1 << index) == 0 {
            continue;
        }
        let fine = if index == 0 { 431 } else { 478 };
        // A damaged optional profile must not discard the base timings,
        // the other profile, or other DIMMs in the same read.
        let Some(tck_ps) = corrected_time_ps(values, base + 3, fine).filter(|&ps| ps > 0) else {
            continue;
        };
        let taa_ps = time_ps(values, base + 8, Some(fine - 1));
        let trcd_ps = time_ps(values, base + 9, Some(fine - 2));
        let trp_ps = time_ps(values, base + 10, Some(fine - 3));
        let upper = byte(values, base + 11);
        let tras_ps = (((upper & 0x0F) << 8) | byte(values, base + 12)) * MTB_PS;
        let mut trc_ps = (((upper >> 4) << 8) | byte(values, base + 13)) * MTB_PS;
        trc_ps += signed_byte(byte(values, fine - 4)) * FTB_PS;
        let voltage_byte = byte(values, base);
        let voltage_mv = (voltage_byte >> 7) * 1000 + (voltage_byte & 0x7f) * 10;
        let rate = data_rate(tck_ps)?;
        let mut cycles = [taa_ps, trcd_ps, trp_ps, tras_ps, trc_ps].map(|time| clock_cycles(time, tck_ps));
        let cas_options = cycles[0].filter(|&required| required > 0).and_then(|required| {
            (revision == 0x20 && values.get(&(388 + index as u32)) == Some(&0)).then_some(())?;
            let mut options = xmp2_supported_cls(values, base + 4)?;
            options.retain(|&cl| cl >= required);
            cycles[0] = options.first().copied();
            Some(options)
        });
        let mut item = ddr4_profile(format!("XMP-{rate}"), tck_ps, rate, cycles, voltage_mv);
        if let Some(options) = cas_options {
            add_ddr4_cas_options(&mut item, &options);
        }
        if revision == 0x20 {
            // Intel XMP 2.0 byte 386, two population bits per profile.
            let dimms = 1 + ((enabled >> (2 + index * 2)) & 3);
            item.insert("xmp_slot", ((index + 1) as i64).into());
            item.insert("xmp_dimms_per_channel", dimms.into());
            item.insert("xmp_population", dimms.into());
            add_ddr4_refresh_and_activation_times(&mut item, values, base + 14, fine - 5, fine - 6);
        }
        result.profiles.push(item);
    }
    Ok(result)
}

fn ddr4_spd_crc_status(values: &SpdBytes, start: u32) -> Option<&'static str> {
    // JEDEC §8.1.53. Each 128-byte block ends with its little-endian CRC16.
    let mut crc = 0u16;
    for index in start..start + 126 {
        crc ^= u16::from(*values.get(&index)?) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    let stored = u16::from_le_bytes([*values.get(&(start + 126))?, *values.get(&(start + 127))?]);
    Some(if crc == stored { "Valid" } else { "Mismatch" })
}

// JEDEC 21-C Annex L §8.1.42, tables 81–85. Within each nibble
// the 24 one-based codes enumerate permutations in lexicographic order.
fn ddr4_nibble_map(code: u8) -> Option<[u8; 4]> {
    if code >> 6 != 0 || !(1..=24).contains(&(code & 31)) { return None }
    let mut index = (code & 31) - 1;
    let mut pins = [0, 1, 2, 3];
    let base = (code >> 5) * 4;
    Some([6, 2, 1, 1].map(|factor| {
        let next = usize::from(index / factor);
        index %= factor;
        let pin = pins[next];
        pins.copy_within(next + 1.., next);
        base + pin
    }))
}

fn add_ddr4_dq_map(record: &mut SpdRecord, values: &SpdBytes) {
    // Rank zero only. For x16 and wider the pin index is local to
    // one SDRAM byte. On x4 each nibble names pins on a separate chip.
    let Some(width) = record.get("spd_device_width").and_then(SpdValue::as_int) else { return };
    let Some(&bus) = values.get(&13) else { return };
    if bus & 0xe0 != 0 || bus & 7 > 3 || (bus >> 3) & 3 > 1 { return }
    for byte in 0..(1_u32 << (bus & 7)) {
        // SPD 68 and 69 describe check bits, not DQ32–39.
        let start = 60 + byte * 2 + if byte >= 4 { 2 } else { 0 };
        let [Some(a), Some(b)] = [start, start + 1].map(|i| values.get(&i).copied().and_then(ddr4_nibble_map))
            else { continue };
        if width == 4 {
            if a[0] >= 4 || b[0] >= 4 { continue }
        } else if a[0] / 4 == b[0] / 4 { continue }
        let digits = |pins: [u8; 4]| pins.map(|pin| char::from(b'0' + pin)).into_iter().collect::<String>();
        record.set(&format!("dq_map_{byte}"), format!("{} {}", digits(a), digits(b)));
    }
}

fn ddr4_raw_card(values: &SpdBytes) -> Option<String> {
    // JEDEC §§9.1–9.3 use the same card and revision encodings.
    table_get(DDR4_MODULE_TYPES, *values.get(&3)? & 0xf)?;
    let card = *values.get(&130)?;
    let index = (card & 0x1f) as usize;
    if index == 31 {
        return Some("No JEDEC card".into());
    }
    const CARDS: [[&str; 31]; 2] = [
        ["A", "B", "C", "D", "E", "F", "G", "H", "J", "K", "L", "M", "N", "P", "R", "T",
         "U", "V", "W", "Y", "AA", "AB", "AC", "AD", "AE", "AF", "AG", "AH", "AJ", "AK", "AL"],
        ["AM", "AN", "AP", "AR", "AT", "AU", "AV", "AW", "AY", "BA", "BB", "BC", "BD", "BE", "BF", "BG",
         "BH", "BJ", "BK", "BL", "BM", "BN", "BP", "BR", "BT", "BU", "BV", "BW", "BY", "CA", "CB"],
    ];
    let mut revision = (card >> 5) & 3;
    if revision == 3 {
        revision += *values.get(&128)? >> 5;
    }
    let name = CARDS[(card >> 7) as usize][index];
    Some(format!("{name} Rev {revision}"))
}

fn ddr4_spd_byte_counts(header: u8) -> Option<(u16, u16)> {
    // JEDEC DDR4 SPD §8.1.1.
    let used = u16::from(header & 0xf) * 128;
    let capacity = match header >> 4 {
        1 => 256,
        2 => 512,
        _ => return None,
    };
    (128..=capacity).contains(&used).then_some((used, capacity))
}

fn add_ddr4_nominal_voltage(record: &mut SpdRecord, voltage: u8) {
    // JEDEC DDR4 SPD §8.1.12.
    let support = match voltage {
        0 => "Unsupported",
        1 => "Operable",
        2 => "Endurant only",
        3 => "Operable and endurant",
        _ => return,
    };
    record.set("spd_nominal_voltage", support);
    if voltage & 1 == 0 {
        for profile in &mut record.profiles {
            profile.remove("voltage");
            profile.remove("voltage_mv");
        }
    }
}

/// One complete DDR4 SPD display record, or `None` when the bytes are not
/// DDR4's. `identity` is merged over the decoded fields.
pub fn decode_ddr4_spd(values: &SpdBytes, identity: Option<&SpdFields>) -> Result<Option<SpdRecord>, DecodeError> {
    decode_ddr4_profiles(values, identity, false)
}

pub(super) fn decode_ddr4_profiles(
    values: &SpdBytes, identity: Option<&SpdFields>, all_grades: bool,
) -> Result<Option<SpdRecord>, DecodeError> {
    let Some(mut record) = ddr4_base_grades(values, all_grades)? else {
        return Ok(None);
    };
    if let Some(revision) = values.get(&1).filter(|&&revision| revision != 0xff) {
        record.set("spd_revision", format!("{}.{}", revision >> 4, revision & 0xf));
    }
    let base_crc = ddr4_spd_crc_status(values, 0);
    let byte_counts = values.get(&0).and_then(|&header| ddr4_spd_byte_counts(header));
    if let Some(check) = base_crc {
        record.set("spd_base_crc", check);
        if check == "Valid" {
            if let Some((used, capacity)) = byte_counts {
                record.set("spd_bytes", format!("{used} / {capacity} bytes"));
            }
            add_ddr4_nominal_voltage(&mut record, values[&11]);
            add_ddr4_dq_map(&mut record, values);
        }
    }
    if values.get(&0).is_some_and(|header| (2..=4).contains(&(header & 0xf))) {
        if let Some(check) = ddr4_spd_crc_status(values, 128) {
            record.set("spd_module_crc", check);
            if check == "Valid" && base_crc == Some("Valid")
                && matches!(values.get(&3).map(|code| code & 0xf), Some(0x02 | 0x03 | 0x06 | 0x09 | 0x0c | 0x0d))
            {
                if byte_counts.is_some() {
                    // JEDEC DDR4 SPD §§9.1.1–9.1.2 use one-millimeter bins.
                    let height = match values[&128] & 0x1f {
                        31 => ">45 mm".to_owned(),
                        code => format!("≤{} mm", 15 + code),
                    };
                    let thickness = |code| match code {
                        15 => ">15 mm".to_owned(),
                        code => format!("≤{} mm", 1 + code),
                    };
                    record.set("module_height", height);
                    record.set("module_thickness_front", thickness(values[&129] & 0xf));
                    record.set("module_thickness_back", thickness(values[&129] >> 4));
                }

                if let Some(wiring) = values.get(&131).filter(|&&code| code <= 1) {
                    let mapping = match record.get("spd_package_ranks").and_then(SpdValue::as_int) {
                        Some(1) => Some("Standard (rank 0 only)"),
                        Some(2) if *wiring == 0 => Some("Standard"),
                        Some(2) => Some("Rank 1 mirrored"),
                        _ => None,
                    };
                    if let Some(mapping) = mapping {
                        record.set("rank_address_mapping", mapping);
                    }
                }
            }
        }
        if let Some(card) = ddr4_raw_card(values) {
            record.set("raw_card", card);
        }
    }
    if let Some(identity) = identity {
        record.update(identity);
    }
    let stepping = record.get("dram_stepping").and_then(SpdValue::as_int)
        .and_then(|value| u8::try_from(value).ok()).filter(|&value| value != 0xff);
    if let Some(stepping) = stepping {
        record.set("dram_revision", format!("0x{stepping:02X}"));
    }
    if !record.truthy("dram_die") {
        let manufacturer = record.text("dram_manufacturer");
        record.set("dram_die", super::ddr5_spd::decode_die(manufacturer.as_deref(), stepping));
    }
    let xmp = decode_ddr4_xmp(values)?;
    record.set("extension", xmp.extension);
    record.profiles.extend(xmp.profiles);
    Ok(Some(record))
}

// --- DDR5 (JESD400-5 base block, Intel XMP 3.0) ---------------------------
//
// DDR5 SPD states every timing in whole picoseconds, little-endian, rather
// than DDR4's medium/fine timebase pair. The offsets below were confirmed on
// an LGA1700 bench kit (V-Color TMXFL1680838KWK): the base block decodes to
// DDR5-4800 40-39-39-77, and XMP profile 1 to DDR5-8000 38-48-48-128 at
// 1.45 V, which is the kit's label and what the board trains it to.

pub const DDR5: u8 = 0x12;

pub const DDR5_MODULE_TYPES: &[(u8, &str)] = &[
    (0x01, "RDIMM"),
    (0x02, "UDIMM"),
    (0x03, "SO-DIMM"),
    (0x04, "LRDIMM"),
    (0x05, "CUDIMM"),
    (0x06, "CSODIMM"),
    (0x07, "MRDIMM"),
    (0x08, "CAMM2"),
];

/// JEDEC DDR5 data rates, each with the tCK the standard rounds it to.
pub const DDR5_SPEED_BINS: &[(i64, i64)] = &[
    (3200, 625),
    (3600, 555),
    (4000, 500),
    (4400, 454),
    (4800, 416),
    (5200, 384),
    (5600, 357),
    (6000, 333),
    (6400, 312),
    (6800, 294),
    (7200, 277),
    (7600, 263),
    (8000, 250),
    (8400, 238),
    (8800, 227),
];

pub const DDR5_TCK_MIN: u32 = 20;
pub const DDR5_CAS_MASK: u32 = 24; // five bytes, bit n = CL 20 + 2n
pub const DDR5_TAA: u32 = 30; // then tRCD, tRP, tRAS, tRC, two bytes each

// The module's nominal VDD, VDDQ and VPP, bits 7:4 of bytes 16, 17 and 18
// (JESD400-5), which the JEDEC profiles run at. Code 0 is the only one the
// standard defines -- 1.1 V for VDD and VDDQ, 1.8 V for VPP -- and the bench
// kit reads 0 in all three. A code it does not define shows as unknown rather
// than being taken for the default.
pub const DDR5_NOMINAL_VOLTAGES: [(u32, &[(i64, f64)]); 3] =
    [(16, &[(0, 1.10)]), (17, &[(0, 1.10)]), (18, &[(0, 1.80)])];

// What follows tAA, the same way in the base block, an XMP 3.0 profile and an
// EXPO profile: two bytes each, in picoseconds, except the three refresh
// cycle times, which are in nanoseconds. Read off the bench kit's base block
// as tWR 30 ns and tRFC1/2/sb 295/160/130 ns, the JEDEC figures for its 16Gb
// dies; its XMP and EXPO profiles carry the same values at the same distance.
pub const DDR5_TAA_FOLLOWERS: [(&str, u32); 5] = [("trcd", 2), ("trp", 4), ("tras", 6), ("trc", 8), ("twr", 10)];
pub const DDR5_TRFC_FOLLOWERS: [(&str, u32); 3] = [("trfc1", 12), ("trfc2", 14), ("trfcsb", 16)];

// Base-block timings stored as picoseconds and then a least number of clocks,
// three bytes each (JESD400-5): tRRD_L 5 ns / 8, tCCD_L 5 ns / 8, tFAW
// 13.333 ns / 32 and tRTP 7.5 ns / 12 on the bench kit.
//
// tCCD_L_WR at 76, tCCD_L_WTR (tWTR_L) at 85 and tCCD_S_WTR (tWTR_S) at 88,
// as i2c-tools' DDR5 decode-dimms reads them. The bench kit gives 20 ns / 32,
// 10 ns / 16 and 2.5 ns / 4 there, the JEDEC minimums for each. 79 between
// them is tCCD_L_WR2, which also reads 10 ns / 16 and is not shown.
pub const DDR5_FLOORED: [(&str, u32); 7] =
    [("trrd_l", 70), ("tccd_l", 73), ("tccd_l_wr", 76), ("tfaw", 82), ("twtr_l", 85), ("twtr_s", 88), ("trtp", 91)];

// The module's makeup (JESD400-5): the first SDRAM's density and dies per
// package, its I/O width, ranks per sub-channel and the bus. The bench kit
// reads 0x04, 0x20, 0x00 and 0x22: 16Gb x8 dies, one rank, two 32-bit
// sub-channels -- 16 GB, the size on its label.
pub const DDR5_DENSITY: u32 = 4;
pub const DDR5_IO_WIDTH: u32 = 6;
pub const DDR5_RANKS: u32 = 234;
pub const DDR5_BUS: u32 = 235;
pub const DDR5_DENSITY_GBIT: &[(i64, i64)] = &[(1, 4), (2, 8), (3, 12), (4, 16), (5, 24), (6, 32), (7, 48), (8, 64)];
pub const DDR5_DIES_PER_PACKAGE: &[(i64, i64)] = &[(0, 1), (2, 2), (3, 4), (4, 8), (5, 16)];
pub const DDR5_IO_WIDTHS: &[(i64, i64)] = &[(0, 4), (1, 8), (2, 16), (3, 32)];
pub const DDR5_ASYMMETRIC_RANKS: i64 = 0x40;

// The module's own devices: the SPD hub and the first PMIC, each a JEP106
// maker ID and then a type byte whose bit 7 says the device is fitted. The
// bench kit reads 0x80B3 (IDT, now Renesas) with 0x80, and 0x8A8C (Richtek)
// with 0x82; the second and third PMIC slots read zero.
pub const DDR5_SPD_HUB_MAKER: u32 = 194;
pub const DDR5_SPD_HUB_TYPE: u32 = 196;
pub const DDR5_PMIC_MAKER: u32 = 198;
pub const DDR5_PMIC_TYPE: u32 = 200;
pub const DDR5_DEVICE_FITTED: i64 = 0x80;

// The reference raw card: the JEDEC PCB design the module follows. Bits 4:0
// name the card, A upward, and bits 7:5 its revision; 0x1F in the low bits
// means the module follows no JEDEC design. The bench kit reads 0x00 -- card
// A, revision 0 -- which a reference tool reports the same way, and its height byte
// beside it (230, 0x11: 17 + 15 = 32 mm) agrees too, which is what places
// this block's offsets.
pub const DDR5_RAW_CARD: u32 = 232;
pub const DDR5_NO_REFERENCE_CARD: i64 = 0x1F;

// The build date, BCD, as the identity block reads it.
pub const DDR5_MFG_YEAR: u32 = 0x203;
pub const DDR5_MFG_WEEK: u32 = 0x204;

pub const XMP3_HEADER: u32 = 0x280;
pub const XMP3_PROFILES: [u32; 5] = [0x2C0, 0x300, 0x340, 0x380, 0x3C0];
// Within an XMP 3.0 profile: the voltages lead, then tCK, the CAS mask, and
// tAA onward in the same order as the base block.
pub const XMP3_VDD: u32 = 1;
pub const XMP3_TCK: u32 = 5;
pub const XMP3_CAS_MASK: u32 = 7;
pub const XMP3_TAA: u32 = 0x0D;
pub const XMP3_VPP: u32 = 0;
pub const XMP3_VDDQ: u32 = 2;
pub const EXPO_HEADER: u32 = 0x340;

// AMD EXPO: a ten-byte header, then 40-byte profiles, each VDD, VDDQ and VPP,
// a reserved byte, tCK, and tAA onward as the base block has it -- down to
// tRTP, since EXPO stores tRRD_L, tCCD_L, tFAW and tRTP as well, with no
// clock floors. Matches the OMI spdr decoder's layout, and the bench kit's
// profile at 0x34A reads 1.45 / 1.45 / 1.80 V, 250 ps (8000) and CL38-48-48,
// the same as its XMP profile. A profile is present when its tCK is not zero.
pub const EXPO_PROFILES: [u32; 2] = [0x34A, 0x372];
pub const EXPO_VDD: u32 = 0;
pub const EXPO_VDDQ: u32 = 1;
pub const EXPO_VPP: u32 = 2;
pub const EXPO_TCK: u32 = 4;
pub const EXPO_TAA: u32 = 6;
pub const EXPO_FLOORED: [(&str, u32); 4] = [("trrd_l", 18), ("tccd_l", 20), ("tfaw", 26), ("trtp", 32)];

fn word(values: &SpdBytes, offset: u32) -> i64 {
    byte(values, offset) | (byte(values, offset + 1) << 8)
}

/// JESD400-5 rounding: nCK = trunc((t x 0.997 / tCK) + 1).
fn ddr5_cycles(time_ps: i64, tck_ps: i64) -> Option<i64> {
    if time_ps == 0 || tck_ps == 0 {
        return None;
    }
    Some(((time_ps * 997).div_euclid(tck_ps) + 1000).div_euclid(1000))
}

fn ddr5_supported_cls(values: &SpdBytes, start: u32) -> Vec<i64> {
    let mut result = Vec::new();
    for byte_index in 0..5 {
        let bits = byte(values, start + byte_index);
        for bit in 0..8 {
            if bits & (1 << bit) != 0 {
                result.push(20 + 2 * (byte_index as i64 * 8 + bit));
            }
        }
    }
    result
}

/// The standard data rate for a tCK, or the raw figure off the table.
fn ddr5_rate(tck_ps: i64) -> i64 {
    for &(rate, bin_tck) in DDR5_SPEED_BINS {
        if (bin_tck - tck_ps).abs() <= 1 {
            return rate;
        }
    }
    numfmt::round_int(2_000_000.0 / tck_ps as f64 / 100.0) * 100
}

/// (VDD, VDDQ, VPP) from the base block, `None` for a code not defined.
fn ddr5_nominal_voltages(values: &SpdBytes) -> [Option<f64>; 3] {
    DDR5_NOMINAL_VOLTAGES.map(|(offset, table)| table_get(table, byte(values, offset) >> 4))
}

fn volts(value: Option<f64>) -> String {
    match value {
        None => EM_DASH.to_string(),
        Some(value) => format!("{value:.2} V"),
    }
}

/// A clock count for the table, or a dash where the profile has none.
fn shown(cycles: Option<i64>) -> SpdValue {
    match cycles {
        None => SpdValue::text(EM_DASH),
        Some(cycles) => SpdValue::Int(cycles),
    }
}

/// The base block's least clock counts for its three-byte timings.
fn ddr5_floors(values: &SpdBytes) -> BTreeMap<&'static str, i64> {
    DDR5_FLOORED.iter().map(|&(key, offset)| (key, byte(values, offset + 2))).collect()
}

/// One table column: timings in clocks at `tck_ps`.
///
/// `taa` is where tAA sits, with the rest of DDR5_TAA_FOLLOWERS and
/// DDR5_TRFC_FOLLOWERS after it. `floored` gives where the picosecond word of
/// tRRD_L, tCCD_L, tFAW and tRTP sits in this profile, or `None` where the
/// profile has no copy of them; `floors` the least clocks each may be.
/// `voltages` is (VDD, VDDQ, VPP), each `None` where it is not known.
#[allow(clippy::too_many_arguments)]
fn ddr5_profile(
    name: String,
    values: &SpdBytes,
    taa: u32,
    tck_ps: i64,
    voltages: [Option<f64>; 3],
    supported: &[i64],
    floored: Option<&[(&str, u32)]>,
    floors: Option<&BTreeMap<&'static str, i64>>,
) -> Option<SpdProfile> {
    let mut cl = ddr5_cycles(word(values, taa), tck_ps)?;
    // CAS latency only comes in the values the module lists as supported.
    if !supported.is_empty() {
        cl = supported.iter().copied().find(|&value| value >= cl).unwrap_or(cl);
    }
    let rate = ddr5_rate(tck_ps);
    let [vdd, vddq, vpp] = voltages;
    let mut profile = SpdProfile::from([
        ("name", SpdValue::Text(name)),
        // Half the data rate, as the speed is named: 416 ps is DDR5-4800 and
        // 2400 MHz, not the 2404 its rounded tCK works out to.
        ("frequency", SpdValue::Text(format!("{} MHz", rate.div_euclid(2)))),
        ("data_rate", SpdValue::Text(format!("DDR5-{rate}"))),
        ("cl", SpdValue::Int(cl)),
        ("voltage", SpdValue::Text(volts(vdd))),
        ("vdd", SpdValue::Text(volts(vdd))),
        ("vddq", SpdValue::Text(volts(vddq))),
        ("vpp", SpdValue::Text(volts(vpp))),
    ]);
    for (key, step) in DDR5_TAA_FOLLOWERS {
        profile.insert(key, shown(ddr5_cycles(word(values, taa + step), tck_ps)));
    }
    for (key, step) in DDR5_TRFC_FOLLOWERS {
        profile.insert(key, shown(ddr5_cycles(word(values, taa + step) * 1000, tck_ps)));
    }
    for (key, _) in DDR5_FLOORED {
        let offset = floored.and_then(|floored| table_get(floored, key));
        let mut cycles = offset.and_then(|offset| ddr5_cycles(word(values, offset), tck_ps));
        if let Some(found) = cycles {
            cycles = Some(found.max(floors.and_then(|f| f.get(key).copied()).unwrap_or(0)));
        }
        profile.insert(key, shown(cycles));
    }
    Some(profile)
}

/// Module size, ranks and DRAM organization from the base block.
fn ddr5_makeup(values: &SpdBytes) -> SpdFields {
    let density = table_get(DDR5_DENSITY_GBIT, byte(values, DDR5_DENSITY) & 0x1F);
    let dies = table_get(DDR5_DIES_PER_PACKAGE, (byte(values, DDR5_DENSITY) >> 5) & 0x07);
    let width = table_get(DDR5_IO_WIDTHS, (byte(values, DDR5_IO_WIDTH) >> 5) & 0x07);
    let ranks_byte = byte(values, DDR5_RANKS);
    let ranks = ((ranks_byte >> 3) & 0x07) + 1;
    let bus = byte(values, DDR5_BUS);
    let bus_width = if (bus & 0x07) <= 3 { 8 << (bus & 0x07) } else { 0 };
    let sub_channels = ((bus >> 5) & 0x03) + 1;
    let mut found = SpdFields::new();
    if let (Some(density), Some(dies), Some(width)) = (density, dies, width) {
        let dies_text = if dies > 1 { format!(" ({dies} dies)") } else { String::new() };
        found.insert("organization".into(), SpdValue::Text(format!("{density}Gb x{width}{dies_text}")));
        found.insert("rank".into(), SpdValue::Text(format!("{ranks}R")));
        // A module mixing two kinds of rank describes the second elsewhere;
        // its size is left to the inventory rather than half computed here.
        if bus_width != 0 && ranks_byte & DDR5_ASYMMETRIC_RANKS == 0 {
            let gigabits = sub_channels * (bus_width / width) * density * dies * ranks;
            found.insert("capacity".into(), SpdValue::Text(format!("{} GB", gigabits.div_euclid(8))));
        }
    }
    found
}

/// The maker of a device the module says is fitted, or a dash.
fn ddr5_device_maker(values: &SpdBytes, maker: u32, device_type: u32) -> String {
    if byte(values, device_type) & DDR5_DEVICE_FITTED == 0 {
        return EM_DASH.to_string();
    }
    decode_jep106_id(Some(byte(values, maker) as u8), Some(byte(values, maker + 1) as u8))
}

/// The reference raw card as "A Rev 0", or a dash where there is none.
///
/// Only A to Z are named. The five codes above Z are left as their number
/// rather than guessed at, since nothing on this bench shows what a module
/// that uses one prints for it.
fn ddr5_raw_card(values: &SpdBytes) -> String {
    let value = byte(values, DDR5_RAW_CARD);
    let (card, revision) = (value & 0x1F, value >> 5);
    if card == DDR5_NO_REFERENCE_CARD {
        return "None (not a JEDEC design)".to_string();
    }
    let name = if card < 26 { ((b'A' + card as u8) as char).to_string() } else { format!("code 0x{card:02X}") };
    format!("{name} Rev {revision}")
}

/// The build date as "Week 4, 2025", or `None` where it is not set.
fn ddr5_week(values: &SpdBytes) -> Option<String> {
    let date =
        decode_manufacture_date(Some(byte(values, DDR5_MFG_YEAR) as u8), Some(byte(values, DDR5_MFG_WEEK) as u8));
    if date == EM_DASH {
        return None;
    }
    let (week, year) = date.split_once(" / ")?;
    Some(format!("Week {}, {}", week.parse::<i64>().ok()?, year))
}

/// Decode the module type and the fastest three JEDEC speed bins; `None` when
/// the bytes are not DDR5's.
pub fn decode_ddr5_base(values: &SpdBytes) -> Result<Option<SpdRecord>, DecodeError> {
    if byte(values, 2) != DDR5 as i64 {
        return Ok(None);
    }
    let tck_min = word(values, DDR5_TCK_MIN);
    let supported = ddr5_supported_cls(values, DDR5_CAS_MASK);
    let taa = word(values, DDR5_TAA);

    let mut profiles = Vec::new();
    let floors = ddr5_floors(values);
    let nominal = ddr5_nominal_voltages(values);
    if tck_min != 0 {
        // From the module's own top bin down, each speed the standard defines
        // that it can run, as CPU-Z and Thaiphoon list them.
        let mut bins = DDR5_SPEED_BINS.to_vec();
        bins.sort_by(|a, b| b.cmp(a));
        for (rate, bin_tck) in bins {
            if bin_tck < tck_min - 1 {
                continue;
            }
            let tck = bin_tck.max(tck_min);
            if let Some(&highest) = supported.last() {
                match ddr5_cycles(taa, tck) {
                    None => return Err("'>' not supported between instances of 'NoneType' and 'int'".into()),
                    Some(cycles) if cycles > highest => continue,
                    Some(_) => {}
                }
            }
            let profile = ddr5_profile(
                format!("JEDEC {rate}"),
                values,
                DDR5_TAA,
                tck,
                nominal,
                &supported,
                Some(&DDR5_FLOORED),
                Some(&floors),
            );
            if let Some(profile) = profile {
                profiles.push(profile);
            }
            if profiles.len() == 3 {
                break;
            }
        }
    }

    let module_code = (byte(values, 3) & 0x0F) as u8;
    let mut record = SpdRecord { fields: ddr5_makeup(values), profiles };
    record.set("pmic", ddr5_device_maker(values, DDR5_PMIC_MAKER, DDR5_PMIC_TYPE));
    record.set("spd_hub", ddr5_device_maker(values, DDR5_SPD_HUB_MAKER, DDR5_SPD_HUB_TYPE));
    record.set("raw_card", ddr5_raw_card(values));
    if let Some(week) = ddr5_week(values) {
        record.set("manufacture_date", week);
    }
    record.set("memory_type", "DDR5");
    record.set(
        "module_type",
        table_get(DDR5_MODULE_TYPES, module_code)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Type 0x{module_code:X}")),
    );
    record.set(
        "max_bandwidth",
        if tck_min != 0 {
            format!("DDR5-{} ({} MHz)", ddr5_rate(tck_min), ddr5_rate(tck_min).div_euclid(2))
        } else {
            EM_DASH.to_string()
        },
    );
    Ok(Some(record))
}

/// Bits 6:5 are whole volts, bits 4:0 count 0.05 V: 0x29 is 1.45 V.
fn xmp3_voltage(value: i64) -> f64 {
    let value = value & 0xFF;
    ((value >> 5) & 0x03) as f64 + (value & 0x1F) as f64 * 0.05
}

/// Decode the enabled Intel XMP 3.0 profiles (and an EXPO block beside them).
pub fn decode_ddr5_xmp(values: &SpdBytes) -> XmpDecode {
    let mut extensions = Vec::new();
    let mut profiles = Vec::new();
    if (byte(values, XMP3_HEADER), byte(values, XMP3_HEADER + 1)) == (0x0C, 0x4A) {
        let revision = byte(values, XMP3_HEADER + 2);
        extensions.push(format!("XMP {}.{}", revision >> 4, revision & 0x0F));
        let enabled = byte(values, XMP3_HEADER + 3);
        for (index, base) in XMP3_PROFILES.into_iter().enumerate() {
            if enabled & (1 << index) == 0 {
                continue;
            }
            let tck = word(values, base + XMP3_TCK);
            if tck == 0 {
                continue;
            }
            // The profile's own tRRD_L, tCCD_L, tFAW and tRTP are not read:
            // the bench kit leaves them zero, so their place in the profile
            // has nothing to be checked against, and those rows show a dash.
            let profile = ddr5_profile(
                format!("XMP-{}", ddr5_rate(tck)),
                values,
                base + XMP3_TAA,
                tck,
                [XMP3_VDD, XMP3_VDDQ, XMP3_VPP].map(|offset| Some(xmp3_voltage(byte(values, base + offset)))),
                &ddr5_supported_cls(values, base + XMP3_CAS_MASK),
                None,
                None,
            );
            if let Some(profile) = profile {
                profiles.push(profile);
            }
        }
    }
    // An EXPO block shares the extension area on kits sold for both
    // platforms, and its profiles are shown beside XMP's.
    let mut expo = Vec::new();
    if (0..4).map(|i| byte(values, EXPO_HEADER + i) as u8).collect::<Vec<u8>>() == b"EXPO" {
        extensions.push("EXPO".to_string());
        let floors = ddr5_floors(values);
        for base in EXPO_PROFILES {
            let tck = word(values, base + EXPO_TCK);
            if tck == 0 {
                continue;
            }
            let taa = base + EXPO_TAA;
            let floored: Vec<(&str, u32)> = EXPO_FLOORED.iter().map(|&(key, step)| (key, taa + step)).collect();
            let profile = ddr5_profile(
                format!("EXPO-{}", ddr5_rate(tck)),
                values,
                taa,
                tck,
                [EXPO_VDD, EXPO_VDDQ, EXPO_VPP].map(|offset| Some(xmp3_voltage(byte(values, base + offset)))),
                &[],
                Some(&floored),
                Some(&floors),
            );
            if let Some(profile) = profile {
                expo.push(profile);
            }
        }
    }
    XmpDecode {
        extension: if extensions.is_empty() { EM_DASH.to_string() } else { extensions.join(", ") },
        profiles,
        expo_profiles: expo,
    }
}

/// One complete DDR5 SPD display record, or `None` when the bytes are not
/// DDR5's. `identity` is merged over the decoded fields.
pub fn decode_ddr5_spd(values: &SpdBytes, identity: Option<&SpdFields>) -> Result<Option<SpdRecord>, DecodeError> {
    let Some(mut record) = decode_ddr5_base(values)? else {
        return Ok(None);
    };
    let xmp = decode_ddr5_xmp(values);
    record.set("extension", xmp.extension);
    // Five columns in the table. XMP and EXPO are the reason anybody opens
    // this page, so they keep their columns and JEDEC gives way.
    let mut tuned = xmp.profiles;
    tuned.extend(xmp.expo_profiles);
    let keep = 5usize.saturating_sub(tuned.len());
    let mut columns: Vec<SpdProfile> = record.profiles.into_iter().take(keep).collect();
    columns.extend(tuned);
    columns.truncate(5);
    record.profiles = columns;
    if let Some(identity) = identity {
        record.update(identity);
    }
    Ok(Some(record))
}

fn is_blank(value: Option<&SpdValue>) -> bool {
    match value {
        None | Some(SpdValue::None) => true,
        Some(SpdValue::Text(text)) => text.is_empty() || text == EM_DASH,
        Some(SpdValue::Int(_)) => false,
    }
}

fn spd_serial(module: &SpdRecord) -> Option<&str> {
    let serial = trim_spaces(module.get("serial_number")?.as_str()?);
    (!matches!(serial, "" | "0" | "00000000" | EM_DASH) && !serial.eq_ignore_ascii_case("FFFFFFFF"))
        .then_some(serial)
}

/// Attach SMBIOS physical slot labels without guessing from addresses.
pub fn join_slots(mut modules: Vec<SpdRecord>, inventory: &[DimmModule]) -> Vec<SpdRecord> {
    let mut remaining: Vec<&DimmModule> = inventory.iter().collect();
    remaining.sort_by_key(|item| item.slot.clone().unwrap_or_default());
    // Reserve every serial match before a weaker part or position match can
    // consume it. Keep the output in EEPROM order for the module selector.
    let mut matches = vec![None; modules.len()];
    for (module, found) in modules.iter().zip(&mut matches) {
        if let Some(serial) = spd_serial(module)
            && let Some(index) = remaining.iter().position(|item| trim_spaces(&item.serial_number).eq_ignore_ascii_case(serial))
        {
            *found = Some(remaining.remove(index));
        }
    }
    for (module, found) in modules.iter().zip(&mut matches) {
        if found.is_none() && let Some(part) = module.get("part_number").and_then(SpdValue::as_str).map(trim_spaces)
            && !matches!(part, "" | EM_DASH)
            && let Some(index) = remaining.iter().position(|item| trim_spaces(&item.part_number).eq_ignore_ascii_case(part))
        {
            *found = Some(remaining.remove(index));
        }
    }
    let mut remaining = remaining.into_iter();
    for (module, matched) in modules.iter_mut().zip(matches) {
        if let Some(found) = matched.or_else(|| remaining.next()) {
            let slot = found.slot.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| found.device_locator.clone());
            module.set("slot", slot);
            for (field, value) in [("capacity", &found.capacity), ("rank", &found.rank)] {
                if is_blank(module.get(field)) {
                    module.set(field, if value.is_empty() { EM_DASH.to_string() } else { value.clone() });
                }
            }
            // The inventory writes its size "16GB", for the compact module
            // selector; on this page a DDR5 size reads as the decoded ones and
            // the system Capacity above it do, "16 GB".
            if module.get("memory_type").and_then(SpdValue::as_str) == Some("DDR5")
                && module.get("capacity").and_then(SpdValue::as_str) == Some(found.capacity.as_str())
                && found.capacity_gb != 0
            {
                module.set("capacity", format!("{} GB", found.capacity_gb));
            }
            let module_vendor = module.text("module_manufacturer").unwrap_or_default();
            if module_vendor.is_empty() || module_vendor == EM_DASH || module_vendor.to_lowercase().starts_with("0x") {
                let replacement = if !found.module_manufacturer.is_empty() {
                    found.module_manufacturer.clone()
                } else if !module_vendor.is_empty() {
                    module_vendor
                } else {
                    EM_DASH.to_string()
                };
                module.set("module_manufacturer", replacement);
            }
            // Do not fill the DRAM maker or die from the inventory's
            // part-number lookup. SPD is a readout page: if those bytes do
            // not identify the component, preserve the unavailable/raw value
            // instead of substituting a result inferred from a known kit.
        }
        if !module.fields.contains_key("slot") {
            let address = module.get("address").and_then(SpdValue::as_int).unwrap_or(0);
            module.set("slot", format!("SPD 0x{address:02X}"));
        }
    }
    modules
}

/// Read installed SPD records once and return display-ready modules.
///
/// An error is a decode the Python raised out of; the SPD page reports it.
pub fn read_spd_modules(reader_factory: Option<ReaderFactory>, refresh: bool) -> Result<Vec<SpdRecord>, DecodeError> {
    use super::ddr_generation::{DdrGeneration, detect_ddr_generation};
    use super::dimm_inventory::read_modules;

    let generation = detect_ddr_generation();
    let mut modules = Vec::new();
    if generation == DdrGeneration::Ddr4 {
        modules = super::ddr4_spd::read_modules(reader_factory, refresh);
    } else if generation == DdrGeneration::Ddr5 {
        use super::ddr5_spd::{read_identity, read_spd_bytes};

        for identity in read_identity(reader_factory, refresh, Some(DdrGeneration::Ddr5)) {
            let mut module = SpdRecord { fields: identity.fields(), profiles: Vec::new() };
            for key in [
                "module_type",
                "capacity",
                "rank",
                "max_bandwidth",
                "extension",
                "organization",
                "pmic",
                "spd_hub",
                "raw_card",
            ] {
                module.set(key, EM_DASH);
            }
            module.set("memory_type", "DDR5");
            let values = read_spd_bytes(Some(identity.address), Some(identity.controller), reader_factory);
            // Identity is already decoded from the same read; only the
            // module description and the timing columns come from here.
            let decoded = if values.is_empty() { None } else { decode_ddr5_spd(&values, None)? };
            if let Some(decoded) = decoded {
                module.update(&decoded.fields);
                module.profiles = decoded.profiles;
            }
            modules.push(module);
        }
    }
    let inventory = read_modules(refresh);
    Ok(join_slots(modules, &inventory))
}

/// Compare stored timings and DIMM wiring with the Z270 controller.
/// A comparison requires a unique serial match to a firmware DIMM slot.
pub fn compare_z270_spd_profiles(modules: &mut [SpdRecord], backend: &Backend) {
    if backend.platform == Platform::Z270Ddr4 && !modules.is_empty() {
        let inventory = super::dimm_inventory::read_modules(false);
        compare_ddr4_timings(modules, backend, &inventory);
        compare_ddr4_topology(modules, &inventory, crate::intel::z270::controller_dimm_configurations());
    }
}

fn compare_ddr4_topology(
    modules: &mut [SpdRecord],
    inventory: &[DimmModule],
    controller: [Option<Vec<crate::intel::z270::Ddr4DimmConfiguration>>; 2],
) {
    use crate::intel::z270::Ddr4DimmGeometry;

    let slots = [["A1", "A2"], ["B1", "B2"]];
    let verified = verified_spd_slots(modules, inventory);
    let channel_indices = slots.map(|slots| {
        verified.iter().enumerate()
            .filter_map(|(index, slot)| slot.filter(|slot| slots.contains(slot)).map(|_| index))
            .collect::<Vec<_>>()
    });
    let checks = ["controller_topology_check", "scheduler_device_width_check", "scheduler_rank_mirroring_check"];
    // A verified physical socket is still useful when two identical DIMMs
    // make the controller's geometry-based slot assignment ambiguous.
    let sockets = verified.into_iter().map(|slot| slot.map(str::to_owned)).collect::<Vec<_>>();
    for (module, socket) in modules.iter_mut().zip(sockets) {
        module.fields.remove("verified_slot");
        if let Some(socket) = socket {
            module.set("verified_slot", socket);
        }
        module.fields.remove("controller_slot");
        for key in checks {
            module.fields.remove(key);
        }
    }
    let spd_geometry = |module: &SpdRecord| {
        let number = |key| u32::try_from(module.get(key)?.as_int()?).ok().filter(|&value| value > 0);
        let geometry = Ddr4DimmGeometry {
            capacity_mib: number("spd_capacity_mib")?,
            package_ranks: number("spd_package_ranks")?,
            device_width: number("spd_device_width")?,
        };
        let text = |key| module.get(key).and_then(SpdValue::as_str);
        let rank1_mirrored = match (text("spd_module_crc"), text("rank_address_mapping")) {
            (Some("Valid"), Some("Standard")) => Some(false),
            (Some("Valid"), Some("Rank 1 mirrored")) => Some(true),
            _ => None,
        };
        Some((geometry, rank1_mirrored))
    };
    for (channel, ((indices, slots), actual)) in ["ChA", "ChB"].into_iter().zip(channel_indices.into_iter().zip(slots).zip(controller)) {
        let Some(mut actual) = actual else { continue };
        let installed = inventory.iter().filter(|module| {
            module.capacity_gb != 0 && module.slot.as_deref().is_some_and(|slot| slots.contains(&slot))
        }).count();
        if indices.is_empty() || indices.len() != installed {
            continue;
        }
        let Some(mut stored) = indices.iter().map(|&index| spd_geometry(&modules[index])).collect::<Option<Vec<_>>>() else {
            continue;
        };
        // Compare the entire channel. Equal-geometry modules may occupy
        // either socket, so compare their mirroring flags as a group.
        stored.sort_unstable();
        actual.sort_unstable_by_key(|dimm| (dimm.geometry, dimm.rank1_mirrored));
        let geometry_matches = stored.iter().map(|(geometry, _)| geometry).eq(actual.iter().map(|dimm| &dimm.geometry));
        let channel_status = |matches| if matches { "Channel matches" } else { "Channel differs" };
        let mut results = [Some(channel_status(geometry_matches)), None, None];
        if geometry_matches {
            results[1] = actual.iter().try_fold(true, |matches, dimm| {
                let same = (dimm.geometry.device_width == 8) == dimm.scheduler_x8?;
                Some(matches && same)
            }).map(channel_status);
            if stored.iter().any(|(geometry, _)| geometry.package_ranks == 2) {
                results[2] = stored.iter().zip(&actual)
                    .filter(|((geometry, _), _)| geometry.package_ranks == 2)
                    .try_fold(true, |matches, ((_, expected), dimm)| {
                        let same = (*expected)? == dimm.rank1_mirrored?;
                        Some(matches && same)
                    })
                    .map(|matches| {
                        let mixed_wiring = stored.windows(2).any(|pair| {
                            let [(first_geometry, first_mirrored), (second_geometry, second_mirrored)] = pair else { return false };
                            first_geometry.package_ranks == 2 && first_geometry == second_geometry && first_mirrored != second_mirrored
                        });
                        if matches && mixed_wiring { "Channel count matches" } else { channel_status(matches) }
                    });
            }
        }
        for index in indices {
            // The serial identifies the socket, while the controller only
            // identifies geometry. Never use enumeration order to break ties.
            if geometry_matches && let Some((geometry, _)) = spd_geometry(&modules[index]) {
                let mut candidates = actual.iter().filter(|dimm| dimm.geometry == geometry);
                if let (Some(dimm), None) = (candidates.next(), candidates.next())
                    && let Some(slot) = dimm.slot
                {
                    modules[index].set("controller_slot", format!("{channel} DIMM {slot}"));
                }
            }
            for (key, result) in checks.into_iter().zip(results) {
                if let Some(status) = result {
                    modules[index].set(key, status);
                }
            }
        }
    }
}

/// Require a valid DDR4 base block and a unique firmware serial match.
pub(crate) fn verified_spd_slots<'a>(modules: &'a [SpdRecord], inventory: &[DimmModule]) -> Vec<Option<&'a str>> {
    modules.iter().map(|module| {
        let serial = spd_serial(module)?;
        if module.get("spd_base_crc")?.as_str()? != "Valid"
            || modules.iter().filter_map(spd_serial).filter(|other| other.eq_ignore_ascii_case(serial)).count() != 1
        {
            return None;
        }
        let slot = module.get("slot")?.as_str()?;
        let mut candidates = inventory.iter().filter(|item| trim_spaces(&item.serial_number).eq_ignore_ascii_case(serial));
        let matched = candidates.next()?;
        (candidates.next().is_none() && matched.slot.as_deref() == Some(slot)
            && inventory.iter().filter(|item| item.slot.as_deref() == Some(slot)).count() == 1).then_some(slot)
    }).collect()
}

// Duration, controller timing, comparison and profile clocks. The last two
// refresh modes have SPD durations but no verified controller counterparts.
const Z270_SECONDARY_TIMINGS: [(&str, &str, &str, &str); 10] = [
    ("trrd_s", "tRRD_S", "trrd_s_cycles", "trrd_s_nck"),
    ("trrd_l", "tRRD_L", "trrd_l_cycles", "trrd_l_nck"),
    ("tfaw", "tFAW", "tfaw_cycles", "tfaw_nck"),
    ("twr", "tWR", "twr_cycles", "twr_nck"),
    ("twtr_s", "tWTR_S", "twtr_s_cycles", "twtr_s_nck"),
    ("twtr_l", "tWTR_L", "twtr_l_cycles", "twtr_l_nck"),
    ("tccd_l", "tCCD_L", "tccd_l_cycles", "tccd_l_nck"),
    ("trfc1", "tRFC1", "trfc1_cycles", "trfc1_nck"),
    ("txs", "tXS", "txs_cycles", "txs_nck"),
    ("txsdll", "tXSDLL", "txsdll_cycles", "txsdll_nck"),
];

fn ddr4_profile_rate(profile: &SpdProfile) -> Option<u32> {
    profile.get("data_rate")?.as_str()?.strip_prefix("DDR4-")?.parse().ok()
}

fn secondary_minima(profile: &mut SpdProfile, active: Option<[Option<i64>; Z270_SECONDARY_TIMINGS.len()]>) -> Option<String> {
    // A recheck may lose the slot match, clock rate or refresh mode.
    for (_, _, output, _) in Z270_SECONDARY_TIMINGS {
        profile.remove(output);
    }
    let tck = profile.get("tck_ps").and_then(SpdValue::as_int).filter(|&ps| ps > 0);
    let name = profile.get("name").and_then(SpdValue::as_str).unwrap_or_default();
    let to_cycles = if name.starts_with("JEDEC ") { jedec_clock_cycles } else { clock_cycles };
    let tck = tck.filter(|_| name.starts_with("JEDEC ") || name.starts_with("XMP-"));
    // Exit constraints are derived below, not independently stored durations.
    let durations = Z270_SECONDARY_TIMINGS.into_iter()
        .filter(|(key, ..)| !matches!(*key, "txs" | "txsdll"))
        .map(|(key, _, _, nck)| (key, nck));
    for key in ["txs", "txs_nck", "txpr", "txs_fast", "txs_fast_nck", "txsdll_nck"] {
        profile.remove(key);
    }
    if tck.is_some() && let Some(rate) = ddr4_profile_rate(profile)
        && let Some(count) = crate::intel::z270::ddr4_dll_lock_minimum(f64::from(rate))
    {
        profile.insert("txsdll_nck", i64::from(count).into());
    }
    for (key, nck) in durations.chain([("trfc2", "trfc2_nck"), ("trfc4", "trfc4_nck")]) {
        profile.remove(nck);
        let Some(tck) = tck else { continue };
        let Some(stored) = profile.get(key) else { continue };
        // Use the profile clock and its format's rounding rules.
        let duration = stored.as_str().and_then(|text| {
            let ns = text.strip_suffix(" ns")?.parse::<f64>().ok()?;
            (ns > 0.0 && ns <= 8192.0).then(|| (ns * 1000.0).round() as i64)
        });
        let Some(ps) = duration else { continue };
        let Some(minimum) = to_cycles(ps, tck).filter(|&cycles| cycles > 0) else { continue };
        profile.insert(nck, minimum.into());
        // JESD79-4C self-refresh and reset timings. Round the complete
        // duration once. FAST and ABORT share a limit but differ in use.
        let (timing, clocks) = match key {
            "trfc1" => ("txs", "txs_nck"),
            "trfc4" => ("txs_fast", "txs_fast_nck"),
            _ => continue,
        };
        if let Some(count) = to_cycles(ps + 10_000, tck) {
            add_ddr4_times(profile, [(timing, Some(ps + 10_000))]);
            profile.insert(clocks, count.into());
            if timing == "txs" {
                profile.insert("txpr", count.max(5).into());
            }
        }
    }
    let mut checked = 0;
    let mut below = Vec::new();
    for ((_, timing, output, nck), actual) in Z270_SECONDARY_TIMINGS.into_iter().zip(active?) {
        if let (Some(actual), Some(minimum)) = (actual, profile.get(nck).and_then(SpdValue::as_int)) {
            profile.insert(output, format!("{actual} / {minimum} ({:+})", actual - minimum).into());
            checked += 1;
            if actual < minimum {
                below.push(timing);
            }
        }
    }
    (checked != 0).then(|| {
        if below.is_empty() { format!("Meets minima ({checked})") }
        else { format!("{} below min.", below.join(", ")) }
    })
}

fn grade(rate: u32) -> u32 {
    match rate {
        1867 => 1866,
        2667 => 2666,
        _ => rate,
    }
}

fn compare_ddr4_timings(modules: &mut [SpdRecord], backend: &Backend, inventory: &[DimmModule]) {
    let rail_mv = backend.row("DRAM snapshot")
        .and_then(|row| crate::intel::z270::dram_rail_mv(&backend.read_value(row, None)));
    let keys = [("cl", "tCL"), ("trcd", "tRCD"), ("trp", "tRP"), ("tras", "tRAS")];
    let rate = backend.row("DRAM Frequency")
        .filter(|row| matches!(row.display_name.as_deref(), Some("Controller DDR rate" | "MRC DDR rate")))
        .and_then(|row| backend.read_value(row, None).strip_suffix(" MT/s")?.parse::<u32>().ok())
        .map(grade);
    let read = |channel, name| {
        backend.row(name).filter(|row| row.is_dual())
            .and_then(|row| backend.read_value(row, Some(channel)).parse::<i64>().ok())
    };
    let read_timing = |channel, name| read(channel, name).filter(|&cycles| cycles > 0);
    let live = [Channel::A, Channel::B].map(|channel| keys.map(|(_, name)| read_timing(channel, name)));
    let normal_refresh = backend.row("Thermal 2× Refresh")
        .is_some_and(|row| backend.read_value(row, None) == "Disabled by firmware");
    let secondary = [Channel::A, Channel::B].map(|channel| {
        Z270_SECONDARY_TIMINGS.map(|(_, name, _, _)| {
            match name {
                "tRFC1" | "tXS" if !normal_refresh => None,
                "tRFC1" => read_timing(channel, "tRFC"),
                // Use the controller's decoded normal exit, including its
                // encoded offset. The fast/abort path has no live readback.
                "tXS" => {
                    let row = backend.row("tXSR").filter(|row| row.is_dual())?;
                    let text = backend.read_value(row, Some(channel));
                    let mut words = text.split_whitespace();
                    let count = words.next()?.parse::<i64>().ok()?;
                    (count > 0 && words.next()? == "DCLK").then_some(count)
                }
                _ => read_timing(channel, name),
            }
        })
    });
    let row_cycle_bounds = [Channel::A, Channel::B].map(|channel| read_timing(channel, "tRC"));
    let recovery = [Channel::A, Channel::B].map(|channel| {
        ["tWR Estimate BL8", "tWR Estimate Fixed BC4"].map(|name| read_timing(channel, name))
    });
    let population = [Channel::A, Channel::B].map(|channel| {
        read(channel, "DIMMs per Channel").filter(|dimms| (0..=2).contains(dimms))
    });
    let matched: Vec<_> = verified_spd_slots(modules, inventory).into_iter().map(|slot| {
        let channel = match slot {
            Some("A1" | "A2") => Some(0),
            Some("B1" | "B2") => Some(1),
            _ => None,
        };
        let voltages = slot.and_then(|slot| inventory.iter().find(|item| item.slot.as_deref() == Some(slot)))
            .map(|module| module.voltages);
        (channel, voltages)
    }).collect();
    let channels: Vec<_> = matched.iter().map(|(channel, _)| *channel).collect();
    for (module, (channel, voltages)) in modules.iter_mut().zip(matched) {
        // Firmware settings belong to the socket, independently of which
        // stored profile matches. Clear old values if verification is lost.
        for key in ["firmware_target", "firmware_min_max", "shared_dram_snapshot", "shared_vs_target"] {
            module.fields.remove(key);
        }
        let millivolts = voltages.and_then(|v| v.configured_mv).filter(|&mv| mv > 0).map(i64::from);
        if let Some(v) = voltages {
            if let Some(mv) = millivolts {
                module.set("firmware_target", format!("{:.3} V", mv as f64 / 1000.0));
            }
            if let (Some(min), Some(max)) = (v.minimum_mv, v.maximum_mv) && min > 0 && max >= min {
                module.set("firmware_min_max", format!("{min} / {max} mV"));
            }
            if let Some(rail) = rail_mv {
                module.set("shared_dram_snapshot", format!("{:.3} V", rail as f64 / 1000.0));
                if let Some(target) = millivolts {
                    module.set("shared_vs_target", format!("{:+} mV", rail - target));
                }
            }
        }
        let active = channel.map(|channel| live[channel]).filter(|timings| !timings.contains(&None));
        for profile in &mut module.profiles {
            let stored_rate = ddr4_profile_rate(profile);
            let same_rate = rate.zip(stored_rate).map(|(rate, stored)| rate == grade(stored));
            // Compare independently so one missing primary does not obscure
            // the other three. A supported CL can exceed the listed CL.
            for (i, output) in ["cl_cycles", "trcd_cycles", "trp_cycles", "tras_cycles"].into_iter().enumerate() {
                profile.remove(output);
                let running = channel.filter(|_| same_rate == Some(true)).and_then(|ch| live[ch][i]);
                let listed = profile.get(keys[i].0).and_then(SpdValue::as_int).filter(|&v| v > 0);
                if let Some((actual, stored)) = running.zip(listed) {
                    profile.insert(output, format!("{actual} / {stored} ({:+})", actual - stored).into());
                }
            }
            let comparison = same_rate.zip(active).and_then(|(same_rate, active)| {
                let stored = keys.map(|(key, _)| profile.get(key).and_then(SpdValue::as_int).filter(|&cycles| cycles > 0));
                (!stored.contains(&None)).then_some(if same_rate && active == stored { "Match" } else { "Differs" })
            });
            if let Some(text) = comparison {
                profile.insert("primary_match", text.into());
            } else {
                profile.remove("primary_match");
            }
            let running_cas = channel.filter(|_| same_rate == Some(true)).and_then(|channel| {
                let cl = live[channel][0]?;
                let mask = profile.get("cas_options_mask")?.as_int()?;
                let bit = 1i64.checked_shl(u32::try_from(cl).ok()?)?;
                let status = if mask & bit != 0 { "supported" } else { "out of range" };
                Some(format!("CL{cl} {status}"))
            });
            if let Some(text) = running_cas {
                profile.insert("running_cas_check", text.into());
            } else {
                profile.remove("running_cas_check");
            }
            let matched_timings = channel.filter(|_| same_rate == Some(true)).map(|channel| secondary[channel]);
            // tRAS + tRP is only a lower bound. Never count it as a failed minimum.
            let bound = channel.filter(|_| same_rate == Some(true)).and_then(|c| row_cycle_bounds[c]);
            let minimum = profile.get("trc").and_then(SpdValue::as_int).filter(|&cycles| cycles > 0);
            if let Some((bound, minimum)) = bound.zip(minimum) {
                profile.insert("trc_bound", format!("{bound} / {minimum}").into());
            } else {
                profile.remove("trc_bound");
            }
            let secondary_result = secondary_minima(profile, matched_timings);
            // Both burst assumptions are hypothetical. Keep them out of the minimum pass count.
            let minimum = profile.get("twr_nck").and_then(SpdValue::as_int).filter(|&v| v > 0);
            let reference = minimum.map(|min| (min, "")).or_else(|| {
                if profile.contains_key("twr") { return None }
                Some((crate::intel::z270::jedec_write_recovery(rate?)?, " JEDEC"))
            });
            for (i, key) in ["twr_bl8_estimate", "twr_bc4_estimate"].into_iter().enumerate() {
                profile.remove(key);
                let estimate = channel.filter(|_| same_rate == Some(true)).and_then(|c| recovery[c][i]);
                if let Some((cycles, (min, source))) = estimate.zip(reference) {
                    profile.insert(key, format!("{cycles} / {min} ({:+}){source}", cycles - min).into());
                }
            }
            if let Some(text) = secondary_result {
                profile.insert("secondary_minima", text.into());
            } else {
                profile.remove("secondary_minima");
            }

            let stored_mv = profile.get("voltage_mv").and_then(SpdValue::as_int).filter(|&mv| mv > 0);
            if let Some((rail, target)) = rail_mv.zip(stored_mv).filter(|_| channel.is_some() && same_rate == Some(true)) {
                profile.insert("shared_rail_delta", format!("{:+} mV", rail - target).into());
            } else {
                profile.remove("shared_rail_delta");
            }
            if let Some((actual, stored)) = millivolts.zip(stored_mv) {
                let status = if actual == stored { "match" } else { "differs" };
                profile.insert("configured_voltage_check", format!("{:.3} V ({status})", actual as f64 / 1000.0).into());
            } else {
                profile.remove("configured_voltage_check");
            }
            if let Some(recommended) = profile.get("xmp_dimms_per_channel").and_then(SpdValue::as_int) {
                let text = match channel.and_then(|channel| population[channel]) {
                    Some(current) if current == recommended => format!("{recommended} (match)"),
                    Some(current) => format!("{recommended} (running {current})"),
                    None => recommended.to_string(),
                };
                profile.insert("xmp_population", text.into());
            }
        }
    }
    shared_ddr4::compare(modules, &channels, population, inventory.len(), live, secondary);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::ddr5_telemetry::{SmbusError, SmbusReader};
    use std::sync::Mutex;

    fn show(value: &SpdValue) -> String {
        value.display().unwrap_or_else(|| "None".into())
    }

    // --- tests/test_spd_profiles.py

    pub(crate) fn sample_spd() -> SpdBytes {
        let mut values: SpdBytes = (0..487).map(|offset| (offset, 0)).collect();
        values.extend([
            (2, 0x0C),  // DDR4
            (3, 0x02),  // UDIMM
            (4, 0x05),  // 8 Gbit SDRAM
            (12, 0x09), // 2 ranks, x8 devices
            (13, 0x03), // 64-bit bus
            (18, 0x08),
            (19, 0x0A), // 1.25 ns tCK maximum
            (20, 0x80), // CL14
            (21, 0x03), // CL15, CL16
            (24, 0x6C), // 13.5 ns tAA
            (25, 0x70),
            (26, 0x70),
            (27, 0x11),
            (28, 0x20),
            (29, 0x90),
            (125, 0xC2), // 8*125-62 = 938 ps, DDR4-2133
            (384, 0x0C),
            (385, 0x4A),
            (386, 0x01),
            (387, 0x20),
            (393, 0xA3), // 1.35 V
            (396, 0x05), // 625 ps, DDR4-3200
            (397, 0x80), // CL14 supported
            (401, 0x46), // 8.75 ns => CL14
            (402, 0x46),
            (403, 0x46),
            (404, 0x00),
            (405, 0xAA), // 21.25 ns => 34 clocks
            (406, 0xF0), // 30 ns => 48 clocks
        ]);
        values
    }

    fn fields(pairs: &[(&str, SpdValue)]) -> SpdFields {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    #[test]
    fn base_module_geometry_and_bandwidth() {
        let decoded = decode_ddr4_base(&sample_spd()).unwrap().unwrap();
        assert_eq!(decoded.text("module_type").as_deref(), Some("UDIMM"));
        assert_eq!(decoded.text("capacity").as_deref(), Some("16 GB"));
        assert_eq!(decoded.text("rank").as_deref(), Some("2R"));
        assert_eq!(decoded.text("organization").as_deref(), Some("8 Gb ×8"));
        assert_eq!(decoded.text("module_bus_width").as_deref(), Some("64 bits"));
        assert_eq!(decoded.text("max_bandwidth").as_deref(), Some("DDR4-2133 (1066 MHz)"));
        assert_eq!(decoded.profiles.iter().map(|p| show(&p["cl"])).collect::<Vec<_>>(), ["14", "14", "15"]);
        assert_eq!(show(&decoded.profiles[2]["cas_options"]), "15–16");
    }

    #[test]
    fn z270_keeps_every_valid_ddr4_grade_before_both_xmp_profiles() {
        let mut values = sample_spd();
        values.extend([(18, 5), (125, 0), (20, 0xff), (21, 0xff), (22, 0xff),
            (386, 3), (440, 0xa3), (443, 5), (444, 0x80), (448, 0x46)]);
        let full = decode_ddr4_profiles(&values, None, true).unwrap().unwrap();
        let names = |module: &SpdRecord| module.profiles.iter().map(|p| show(&p["name"])).collect::<Vec<_>>();
        assert_eq!(names(&full), ["JEDEC 1600", "JEDEC 1866", "JEDEC 2133", "JEDEC 2400",
            "JEDEC 2666", "JEDEC 2933", "JEDEC 3200", "XMP-3200", "XMP-3200"]);
        assert_eq!(full.profile_text(8, "xmp_slot").as_deref(), Some("2"));
        let compact = decode_ddr4_spd(&values, None).unwrap().unwrap();
        assert_eq!(names(&compact), names(&full)[4..]);
    }

    #[test]
    fn ddr4_jedec_profiles_use_standard_grades_within_the_spd_clock_range() {
        let mut values = sample_spd();
        values.extend([
            (18, 0x07), (19, 0x0D), (20, 0xF4), (21, 0x03),
            (24, 0x64), (25, 0x64), (26, 0x64), (124, 0xE7), (125, 0xD6),
        ]);
        let decoded = decode_ddr4_base(&values).unwrap().unwrap();
        let primary = |profile: &SpdProfile| {
            ["name", "data_rate", "cl", "trcd", "trp"].map(|key| show(&profile[key]))
        };
        assert_eq!(decoded.text("tck_range").as_deref(), Some("0.833–1.600 ns"));
        assert_eq!(decoded.profiles.iter().map(primary).collect::<Vec<_>>(), [
            ["JEDEC 1866", "DDR4-1866", "12", "12", "12"],
            ["JEDEC 2133", "DDR4-2133", "14", "14", "14"],
            ["JEDEC 2400", "DDR4-2400", "15", "15", "15"],
        ]);

        // Remove CL15 and CL16, and narrow the clock range to 0.833–0.937 ns.
        values.extend([(19, 0x08), (21, 0), (124, 0xC1)]);
        let decoded = decode_ddr4_base(&values).unwrap().unwrap();
        assert_eq!(decoded.profiles.iter().map(primary).collect::<Vec<_>>(), [
            ["JEDEC 2133", "DDR4-2133", "14", "14", "14"],
        ]);

        values.remove(&124);
        let decoded = decode_ddr4_base(&values).unwrap().unwrap();
        assert!(decoded.profiles.is_empty());
        assert_eq!(decoded.text("tck_range"), None);
    }

    #[test]
    fn ddr4_capacity_accounts_for_3ds_but_defers_mixed_ranks_to_inventory() {
        let mut values = sample_spd();
        values.extend([(6, 0xb2), (13, 0x0b), (14, 0x80)]);
        let decoded = decode_ddr4_base(&values).unwrap().unwrap();
        assert_eq!(decoded.text("capacity").as_deref(), Some("64 GB"));
        assert_eq!(decoded.text("organization").as_deref(), Some("8 Gb ×8 (4 dies/package)"));
        assert_eq!(decoded.text("module_bus_width").as_deref(), Some("64 bits + 8-bit extension"));
        assert_eq!(decoded.text("thermal_sensor").as_deref(), Some("Present"));
        values.insert(12, 0x49);
        let mixed = decode_ddr4_base(&values).unwrap().unwrap();
        assert_eq!(mixed.text("capacity"), None);
        assert_eq!(mixed.text("rank").as_deref(), Some("2R"));
        assert_eq!(mixed.text("rank_mix").as_deref(), Some("Asymmetric"));
        assert_eq!(mixed.text("package_type").as_deref(), Some("3DS"));
    }

    #[test]
    fn ddr4_organization_and_capabilities_use_spd_codes() {
        let mut values = sample_spd();
        values.extend([(4, 0x84), (5, 0x19), (7, 0x25), (9, 0x70)]);
        let identity = fields(&[("dram_stepping", 0i64.into())]);
        let module = decode_ddr4_spd(&values, Some(&identity)).unwrap().unwrap();
        for (field, expected) in [
            ("bank_layout", "4 × 4"),
            ("address_bits", "15 / 10"),
            ("package_type", "Monolithic"),
            ("rank_mix", "Symmetric"),
            ("activate_limit", "300k / 2048 × tREFI"),
            ("post_package_repair", "Hard + soft + MBIST"),
            ("dram_revision", "0x00"),
        ] {
            assert_eq!(module.text(field).as_deref(), Some(expected), "{field}");
        }

        values.extend([(4, 0x94), (7, 0), (9, 0)]);
        let module = decode_ddr4_spd(&values, None).unwrap().unwrap();
        assert_eq!(module.text("bank_layout").as_deref(), Some("4 × 8"));
        assert_eq!(module.text("activate_limit").as_deref(), Some("Untested"));
        assert_eq!(module.text("post_package_repair").as_deref(), Some("Unsupported"));

        values.extend([(4, 0xc4), (5, 0xff), (6, 0x83), (7, 0x37), (9, 0xc0), (12, 0x89)]);
        let identity = fields(&[("dram_stepping", 0xffi64.into())]);
        let module = decode_ddr4_spd(&values, Some(&identity)).unwrap().unwrap();
        for field in ["bank_layout", "address_bits", "package_type", "rank_mix", "activate_limit", "post_package_repair", "dram_revision"] {
            assert_eq!(module.text(field), None, "{field}");
        }
    }

    #[test]
    fn ddr4_checksums_require_every_byte_and_report_corruption() {
        let mut values: SpdBytes = (128..256).map(|offset| (offset, 0u8)).collect();
        // Appending the CRC-16/XMODEM check vector after zero bytes leaves
        // its known check value of 0x31c3 unchanged.
        for (offset, byte) in (245..254).zip(*b"123456789") {
            values.insert(offset, byte);
        }
        values.insert(254, 0xc3);
        values.insert(255, 0x31);
        assert_eq!(ddr4_spd_crc_status(&values, 128), Some("Valid"));
        assert_eq!(ddr4_spd_crc_status(&values, 0), None);
        values.insert(132, 1);
        assert_eq!(ddr4_spd_crc_status(&values, 128), Some("Mismatch"));
        values.remove(&132);
        assert_eq!(ddr4_spd_crc_status(&values, 128), None);
    }

    #[test]
    fn ddr4_raw_card_uses_the_extension_table_and_revision_byte() {
        let mut values = sample_spd();
        values.extend([(0, 0x23), (1, 0x11), (128, 0x40), (130, 0xe0)]);
        let decoded = decode_ddr4_spd(&values, None).unwrap().unwrap();
        assert_eq!(decoded.text("raw_card").as_deref(), Some("AM Rev 5"));
        assert_eq!(decoded.text("spd_revision").as_deref(), Some("1.1"));
        values.insert(130, 0xff);
        let decoded = decode_ddr4_spd(&values, None).unwrap().unwrap();
        assert_eq!(decoded.text("raw_card").as_deref(), Some("No JEDEC card"));
    }

    fn write_ddr4_crc(values: &mut SpdBytes, start: u32) {
        let crc = (start..start + 126).fold(0u16, |crc, offset| {
            (0..8).fold(crc ^ (u16::from(values[&offset]) << 8), |crc, _| {
                (crc << 1) ^ if crc & 0x8000 != 0 { 0x1021 } else { 0 }
            })
        });
        let [low, high] = crc.to_le_bytes();
        values.extend([(start + 126, low), (start + 127, high)]);
    }

    #[test]
    fn ddr4_spd_voltage_and_dimensions_use_verified_blocks() {
        let mut values = sample_spd();
        values.extend([(0, 0x23), (11, 3), (128, 0x51), (129, 0xf1)]);
        write_ddr4_crc(&mut values, 0);
        write_ddr4_crc(&mut values, 128);
        let decode = |values: &SpdBytes| decode_ddr4_spd(values, None).unwrap().unwrap();
        let record = decode(&values);
        for (key, expected) in [
            ("spd_bytes", "384 / 512 bytes"),
            ("spd_nominal_voltage", "Operable and endurant"),
            ("module_height", "≤32 mm"),
            ("module_thickness_front", "≤2 mm"),
            ("module_thickness_back", ">15 mm"),
        ] {
            assert_eq!(record.text(key).as_deref(), Some(expected), "{key}");
        }
        assert_eq!(record.profiles[0]["voltage_mv"].as_int(), Some(1200));

        values.insert(128, 0x1f);
        assert_eq!(decode(&values).text("module_height"), None);
        write_ddr4_crc(&mut values, 128);
        assert_eq!(decode(&values).text("module_height").as_deref(), Some(">45 mm"));

        values.extend([(0, 0x13), (11, 2)]);
        let corrupt = decode(&values);
        for key in ["module_height", "spd_bytes", "spd_nominal_voltage"] {
            assert_eq!(corrupt.text(key), None, "{key}");
        }
        write_ddr4_crc(&mut values, 0);
        let record = decode(&values);
        assert_eq!(record.text("spd_bytes"), None);
        assert_eq!(record.text("module_height"), None);
        assert_eq!(record.text("spd_nominal_voltage").as_deref(), Some("Endurant only"));
        assert!(!record.profiles[0].contains_key("voltage"));
        assert!(!record.profiles[0].contains_key("voltage_mv"));
        assert_eq!(record.profiles.last().unwrap()["voltage_mv"].as_int(), Some(1350));

        values.extend([(0, 0x21), (11, 0xff)]);
        write_ddr4_crc(&mut values, 0);
        let record = decode(&values);
        assert_eq!(record.text("spd_bytes").as_deref(), Some("128 / 512 bytes"));
        assert_eq!(record.text("spd_nominal_voltage"), None);
        assert_eq!(record.text("module_height"), None);
    }

    #[test]
    fn ddr4_connector_maps_preserve_rank_zero_order_and_skip_check_bits() {
        let mut values = sample_spd();
        values.extend([(12, 9), (13, 11), (60, 0x2b), (61, 0x15), (62, 0x0c), (63, 0x35),
            (64, 0x01), (65, 0x02), (66, 0x19), (67, 0x21), (68, 1), (69, 0x21),
            (70, 0x18), (71, 0x38), (72, 0x41), (73, 0x21), (74, 0), (75, 0x21), (76, 1), (77, 0x21)]);
        write_ddr4_crc(&mut values, 0);
        let decode = |v: &SpdBytes| decode_ddr4_spd(v, None).unwrap().unwrap();
        let module = decode(&values);
        assert_eq!(module.text("dq_map_0").as_deref(), Some("5746 3102"));
        assert_eq!(module.text("dq_map_1").as_deref(), Some("1320 7546"));
        assert_eq!(module.text("dq_map_4").as_deref(), Some("3210 7654"));
        assert_eq!(module.text("dq_map_7").as_deref(), Some("0123 4567"));
        for i in [2, 3, 5, 6] { assert_eq!(module.text(&format!("dq_map_{i}")), None) }
        values.insert(13, 1);
        assert_eq!(decode(&values).text("dq_map_0"), None);
        values.extend([(12, 0), (60, 1), (61, 2)]);
        write_ddr4_crc(&mut values, 0);
        let narrow = decode(&values);
        assert_eq!(narrow.text("dq_map_0").as_deref(), Some("0123 0132"));
        assert_eq!(narrow.text("dq_map_1"), None);
        assert_eq!(narrow.text("dq_map_2"), None);
        let mut all = (0..=255).filter_map(ddr4_nibble_map).collect::<Vec<_>>();
        assert_eq!(all.len(), 48);
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 48);
    }

    #[test]
    fn ddr4_rank_wiring_requires_valid_crc_and_an_unbuffered_module() {
        let mut values = sample_spd();
        values.extend([(0, 0x23), (131, 1)]);
        write_ddr4_crc(&mut values, 0);
        write_ddr4_crc(&mut values, 128);
        let read = |values: &SpdBytes| decode_ddr4_spd(values, None).unwrap().unwrap().text("rank_address_mapping");
        assert_eq!(read(&values).as_deref(), Some("Rank 1 mirrored"));
        values.insert(131, 0);
        assert_eq!(read(&values), None);
        write_ddr4_crc(&mut values, 128);
        assert_eq!(read(&values).as_deref(), Some("Standard"));
        values.insert(3, 1);
        write_ddr4_crc(&mut values, 0);
        assert_eq!(read(&values), None);
    }

    #[test]
    fn z270_ddr4_wiring_checks_use_complete_serial_matched_channels() {
        use crate::intel::z270::{Ddr4DimmConfiguration, Ddr4DimmGeometry};

        let inventory = [("A1", "AA000001", 8), ("A2", "AA000002", 8), ("B2", "AA000003", 4)]
            .map(|(slot, serial_number, capacity_gb)| DimmModule {
                slot: Some(slot.into()),
                serial_number: serial_number.into(),
                capacity_gb,
                ..Default::default()
            });
        let geometry = |capacity_mib, package_ranks, device_width| {
            Ddr4DimmGeometry { capacity_mib, package_ranks, device_width }
        };
        let stored = [geometry(8192, 2, 8), geometry(8192, 2, 8), geometry(4096, 1, 16)];
        let mut modules = inventory.iter().zip(stored).map(|(entry, dimm)| SpdRecord {
            fields: fields(&[
                ("slot", entry.slot.clone().unwrap().into()),
                ("serial_number", entry.serial_number.clone().into()),
                ("spd_base_crc", "Valid".into()),
                ("spd_capacity_mib", i64::from(dimm.capacity_mib).into()),
                ("spd_package_ranks", i64::from(dimm.package_ranks).into()),
                ("spd_device_width", i64::from(dimm.device_width).into()),
            ]),
            ..Default::default()
        }).collect::<Vec<_>>();
        for (module, mapping) in modules.iter_mut().zip(["Standard", "Rank 1 mirrored", "Standard (rank 0 only)"]) {
            module.set("spd_module_crc", "Valid");
            module.set("rank_address_mapping", mapping);
        }
        let configuration = |geometry, scheduler_x8, rank1_mirrored| Ddr4DimmConfiguration {
            slot: Some(1), geometry, scheduler_x8: Some(scheduler_x8), rank1_mirrored: Some(rank1_mirrored),
        };
        let live_a = [configuration(stored[1], true, true), configuration(stored[0], true, false)];
        let live_b = configuration(stored[2], false, false);
        let live = [Some(live_a.to_vec()), Some(vec![live_b])];
        let read = |module: &SpdRecord| {
            ["controller_topology_check", "scheduler_device_width_check", "scheduler_rank_mirroring_check"]
                .map(|key| module.text(key))
        };
        compare_ddr4_topology(&mut modules, &inventory, live.clone());
        assert_eq!(modules[0].text("controller_slot"), None);
        assert_eq!(modules[0].text("verified_slot").as_deref(), Some("A1"));
        assert_eq!(modules[1].text("verified_slot").as_deref(), Some("A2"));
        assert_eq!(modules[1].text("controller_slot"), None);
        assert_eq!(modules[2].text("controller_slot").as_deref(), Some("ChB DIMM 1"));
        assert_eq!(read(&modules[0]), [Some("Channel matches".into()), Some("Channel matches".into()), Some("Channel count matches".into())]);
        assert_eq!(read(&modules[1]), read(&modules[0]));
        assert_eq!(read(&modules[2]), [Some("Channel matches".into()), Some("Channel matches".into()), None]);

        let wrong_a = [configuration(stored[1], false, false), live_a[1]];
        let wrong_b = configuration(geometry(4096, 1, 8), true, false);
        compare_ddr4_topology(&mut modules, &inventory, [Some(wrong_a.to_vec()), Some(vec![wrong_b])]);
        assert_eq!(read(&modules[0]), [Some("Channel matches".into()), Some("Channel differs".into()), Some("Channel differs".into())]);
        assert_eq!(read(&modules[2]), [Some("Channel differs".into()), None, None]);
        assert_eq!(modules[2].text("controller_slot"), None);

        modules[1].set("spd_module_crc", "Mismatch");
        compare_ddr4_topology(&mut modules, &inventory, live.clone());
        assert_eq!(read(&modules[0]), [Some("Channel matches".into()), Some("Channel matches".into()), None]);

        let unavailable_a = [wrong_a[0], Ddr4DimmConfiguration { scheduler_x8: None, ..live_a[1] }];
        compare_ddr4_topology(&mut modules, &inventory, [Some(unavailable_a.to_vec()), None]);
        assert_eq!(read(&modules[0]), [Some("Channel matches".into()), None, None]);

        modules[0].set("spd_base_crc", "Mismatch");
        modules[2].set("serial_number", "UNKNOWN");
        compare_ddr4_topology(&mut modules, &inventory, live);
        assert!(modules.iter().all(|module| read(module) == [None, None, None]));
        assert_eq!(modules[0].text("verified_slot"), None);
        assert_eq!(modules[2].text("verified_slot"), None);
    }

    #[test]
    fn a_full_dump_decodes_as_the_live_read_does() {
        // Byte 0, bytes used, is 0x23 on every DDR4 module. The live reader
        // starts at byte 2; a whole 512-byte dump does not, and byte 0 was
        // taken as the upper half of every timing, tCK among them.
        let mut full = sample_spd();
        full.insert(0, 0x23);
        full.insert(1, 0x11);
        assert_eq!(decode_ddr4_base(&full), decode_ddr4_base(&sample_spd()));
        assert_eq!(decode_ddr4_xmp(&full), decode_ddr4_xmp(&sample_spd()));
        let decoded = decode_ddr4_base(&full).unwrap().unwrap();
        assert_eq!(decoded.text("max_bandwidth").as_deref(), Some("DDR4-2133 (1066 MHz)"));
    }

    #[test]
    fn xmp_20_profile() {
        let decoded = decode_ddr4_xmp(&sample_spd()).unwrap();
        assert_eq!(decoded.extension, "XMP 2.0");
        assert_eq!(decoded.profiles.len(), 1);
        let profile = &decoded.profiles[0];
        assert_eq!(show(&profile["name"]), "XMP-3200");
        assert_eq!(show(&profile["frequency"]), "1600 MHz");
        assert_eq!(["cl", "trcd", "trp", "tras", "trc"].map(|key| show(&profile[key])), ["14", "14", "14", "34", "48"]);
        assert_eq!(show(&profile["voltage"]), "1.35 V");
        assert_eq!(profile["voltage_mv"].as_int(), Some(1350));
        assert_eq!(show(&profile["cas_options"]), "14");
    }

    #[test]
    fn xmp2_cas_options_respect_taa_and_require_a_known_bitmap() {
        let mut values = sample_spd();
        values.extend([(397, 0x40), (398, 0x05), (399, 0x01)]);
        let profile = |values: &SpdBytes| decode_ddr4_xmp(values).unwrap().profiles.remove(0);
        let validated = profile(&values);
        assert_eq!(validated["cl"].as_int(), Some(15));
        assert_eq!(show(&validated["cas_options"]), "15, 17, 23");
        assert_eq!(validated["cas_options_mask"].as_int(), Some((1 << 15) | (1 << 17) | (1 << 23)));

        values.extend([(398, 0), (399, 0)]);
        let impossible = profile(&values);
        assert_eq!(impossible["cl"].as_int(), None);
        assert_eq!(show(&impossible["cas_options"]), "None");

        for byte in [0x80, 0xff] {
            values.insert(400, byte);
            let unknown = profile(&values);
            assert_eq!(unknown["cl"].as_int(), Some(14));
            assert!(!unknown.contains_key("cas_options"));
        }
        values.remove(&400);
        assert!(!profile(&values).contains_key("cas_options"));
    }

    #[test]
    fn z270_exit_limits_round_once_and_clear_when_inputs_disappear() {
        let mut p = SpdProfile::from([
            ("name", "JEDEC 1866".into()), ("tck_ps", 1071_i64.into()),
            ("trfc1", "260 ns".into()), ("trfc4", "110 ns".into()),
        ]);
        secondary_minima(&mut p, None);
        assert_eq!(p["txs_nck"].as_int(), Some(253));
        assert_eq!(p["txpr"].as_int(), Some(253));
        assert_eq!(p["txs_fast_nck"].as_int(), Some(113));
        p.remove("trfc4");
        p.insert("tck_ps", 833_i64.into());
        secondary_minima(&mut p, None);
        assert_eq!(p["txs_nck"].as_int(), Some(325));
        assert!(!p.contains_key("txs_fast") && !p.contains_key("txs_fast_nck"));
        p.remove("tck_ps");
        secondary_minima(&mut p, None);
        assert!(!p.contains_key("txs") && !p.contains_key("txs_nck") && !p.contains_key("txpr"));
    }

    #[test]
    fn z270_profile_durations_follow_each_clock_without_claiming_a_live_match() {
        let mut module = SpdRecord::default();
        for (i, (name, tck, expected)) in [
            ("JEDEC 1866", 1071i64, [243, 150, 103]),
            ("JEDEC 2133", 937, [278, 171, 118]),
            ("JEDEC 2400", 833, [313, 193, 133]),
            ("XMP-2400", 833, [313, 193, 133]),
        ].into_iter().enumerate() {
            let mut profile = SpdProfile::from([
                ("name", name.into()), ("tck_ps", tck.into()), ("trfc1", "260 ns".into()),
                ("trfc2", "160 ns".into()), ("trfc4", "110 ns".into()), ("trrd_s", "0 ns".into()),
            ]);
            assert_eq!(secondary_minima(&mut profile, None), None);
            assert!(!profile.contains_key("trfc1_cycles") && !profile.contains_key("trrd_s_nck"));
            module.profiles.push(profile);
            for (key, cycles) in ["trfc1", "trfc2", "trfc4"].into_iter().zip(expected) {
                let raw = show(&module.profiles[i][key]);
                assert_eq!(module.profile_text(i, key), Some(format!("{raw} ({cycles} nCK)")));
            }
        }
        module.profiles[0].remove("tck_ps");
        secondary_minima(&mut module.profiles[0], None);
        assert_eq!(module.profile_text(0, "trfc2").as_deref(), Some("160 ns"));
    }

    #[test]
    fn ddr4_extended_profile_timings_use_each_profiles_own_bytes() {
        let mut values = sample_spd();
        values.extend([
            (30, 0x20), (31, 0x08), (32, 0x00), (33, 0x05), (34, 0x70), (35, 0x03),
            (36, 0), (37, 240), (38, 32), (39, 40), (40, 40), (117, 0), (118, 1), (119, 0xff),
            (41, 1), (42, 1), (43, 0), (44, 20), (45, 60),
            (407, 0x00), (408, 0x08), (409, 0), (410, 0), (411, 0), (412, 0),
            (413, 0), (414, 192), (415, 32), (416, 40), (425, 0xfe), (426, 2),
        ]);

        let base = decode_ddr4_base(&values).unwrap().unwrap();
        let jedec = &base.profiles[0];
        assert_eq!(["trfc1", "trfc2", "trfc4", "tfaw", "trrd_s", "trrd_l", "tccd_l", "twr", "twtr_s", "twtr_l"]
            .map(|key| show(&jedec[key])),
            ["260 ns", "160 ns", "110 ns", "30 ns", "3.999 ns", "5.001 ns", "5 ns", "32.125 ns", "2.5 ns", "7.5 ns"]);

        let first_profile = (393..432).filter_map(|offset| values.get(&offset).map(|&byte| (offset + 47, byte))).collect::<Vec<_>>();
        values.extend(first_profile);
        values.extend([(386, 0x27), (454, 0x20), (455, 0x08), (461, 160), (472, 0), (473, 1)]);
        values.remove(&425);

        let xmp = decode_ddr4_xmp(&values).unwrap();
        let first = &xmp.profiles[0];
        let second = &xmp.profiles[1];
        assert_eq!(first["xmp_slot"].as_int(), Some(1));
        assert_eq!(first["xmp_dimms_per_channel"].as_int(), Some(2));
        assert_eq!(second["xmp_slot"].as_int(), Some(2));
        assert_eq!(second["xmp_dimms_per_channel"].as_int(), Some(3));
        assert_eq!(["trfc1", "tfaw", "trrd_s"].map(|key| show(&first[key])), ["256 ns", "24 ns", "4.002 ns"]);
        assert!(!first.contains_key("trrd_l"));
        assert!(!first.contains_key("trfc2"));
        assert!(!first.contains_key("tccd_l"));
        assert_eq!(["trfc1", "tfaw", "trrd_s", "trrd_l"].map(|key| show(&second[key])),
            ["260 ns", "20 ns", "4.001 ns", "5 ns"]);
    }

    #[test]
    fn identity_and_profiles_are_combined() {
        let decoded =
            decode_ddr4_spd(&sample_spd(), Some(&fields(&[("part_number", "TEST-3200".into())]))).unwrap().unwrap();
        assert_eq!(decoded.text("part_number").as_deref(), Some("TEST-3200"));
        assert_eq!(decoded.profiles.len(), 4);
    }

    #[test]
    fn non_ddr4_data_is_rejected() {
        let mut values = sample_spd();
        values.insert(2, 0x12);
        assert_eq!(decode_ddr4_spd(&values, None), Ok(None));
    }

    #[test]
    fn slot_join_does_not_infer_dram_identity_from_part_number() {
        let module = SpdRecord {
            fields: fields(&[
                ("part_number", "KNOWN-KIT".into()),
                ("serial_number", "1".into()),
                ("dram_manufacturer", "—".into()),
                ("dram_die", "—".into()),
            ]),
            profiles: Vec::new(),
        };
        let inventory = [DimmModule {
            part_number: "KNOWN-KIT".into(),
            serial_number: "1".into(),
            slot: Some("A2".into()),
            ic: "Samsung B-die".into(),
            ..DimmModule::default()
        }];
        let joined = join_slots(vec![module], &inventory).remove(0);
        assert_eq!(joined.text("slot").as_deref(), Some("A2"));
        assert_eq!(joined.text("dram_manufacturer").as_deref(), Some("—"));
        assert_eq!(joined.text("dram_die").as_deref(), Some("—"));
    }

    #[test]
    fn ddr4_cas_bitmap_uses_the_range_selector_and_ignores_the_reserved_bit() {
        let mut bytes = SpdBytes::from([(20, 0x01), (23, 0x60)]);
        assert_eq!(supported_cls(&bytes, 20), [7, 36]);
        bytes.insert(23, 0xe0);
        assert_eq!(supported_cls(&bytes, 20), [23, 52]);
    }

    #[test]
    fn slot_fallback_preserves_later_serial_matches_and_eeprom_order() {
        let inventory = [("abCD1234", "A2"), ("ABCD5678", "B2")].map(|(serial, slot)| DimmModule {
            serial_number: serial.into(), slot: Some(slot.into()), part_number: "KIT".into(), ..Default::default()
        });
        let modules = ["0", "ABCD1234"].map(|serial| SpdRecord {
            fields: fields(&[("serial_number", serial.into()), ("part_number", "KIT".into()), ("spd_base_crc", "Valid".into())]),
            ..Default::default()
        });
        let joined = join_slots(Vec::from(modules), &inventory);
        assert_eq!(joined[0].text("slot").as_deref(), Some("B2"));
        assert_eq!(verified_spd_slots(&joined, &inventory), [None, Some("A2")]);
    }

    #[test]
    fn profile_checks_require_controller_timings_and_a_unique_slot() {
        use crate::row::{Row, Side};

        let rate = |label| Row::new("DRAM Frequency", "Clocks", "System Info", "Right")
            .with_display_name(label)
            .with_value("2400 MT/s");
        let timing = |name, a, b| Row::new(name, "Primary", "Timings", "Left")
            .with_sides(Side::value(a), Side::value(b));
        let mut backend = Backend {
            platform: Platform::Z270Ddr4,
            unavailable: "N/A",
            rows: vec![
                rate("Controller DDR rate"),
                timing("tCL", "15".into(), "16".into()),
                timing("tRCD", "15".into(), "15".into()),
                timing("tRP", "15".into(), "15".into()),
                timing("tRAS", "35".into(), "35".into()),
                timing("tRC", "50".into(), "51".into()),
                timing("tRRD_S", "7".into(), "6".into()),
                timing("tFAW", "26".into(), "25".into()),
                timing("tWR", "—".into(), "0".into()),
                timing("tWR Estimate BL8", "18".into(), "17".into()),
                timing("tWR Estimate Fixed BC4", "20".into(), "19".into()),
                timing("tCCD_L", "6".into(), "4".into()),
                timing("DIMMs per Channel", "1".into(), "2".into()),
                timing("tRFC", "313".into(), "300".into()),
                timing("tXSR", "326 DCLK (271.67 ns)".into(), "313 DCLK".into()),
                timing("tXSDLL", "768".into(), "767".into()),
                Row::new("DRAM snapshot", "Measured board rails", "Voltages", "Left").with_value("1.184 V"),
                Row::new("Thermal 2× Refresh", "DRAM Thermal State", "Sensors", "Right")
                    .with_value("Disabled by firmware"),
            ],
        };
        let inventory = [
            ("ABCD1234", "A2", 1200), ("ABCD5678", "B2", 1250),
        ].map(|(serial, slot, voltage)| DimmModule {
            serial_number: serial.into(), slot: Some(slot.into()),
            voltages: super::super::dimm_inventory::DimmVoltages {
                configured_mv: Some(voltage), minimum_mv: Some(1200), maximum_mv: Some(1350),
            },
            ..Default::default()
        });
        let mut modules = inventory.iter().map(|dimm| SpdRecord {
            fields: fields(&[
                ("serial_number", dimm.serial_number.clone().into()),
                ("slot", dimm.slot.clone().unwrap().into()),
                ("spd_base_crc", "Valid".into()),
            ]),
            profiles: vec![SpdProfile::from([
                ("name", "XMP-2400".into()),
                ("data_rate", "DDR4-2400".into()),
                ("tck_ps", 833i64.into()),
                ("cl", 15i64.into()),
                ("trcd", 15i64.into()),
                ("trp", 15i64.into()),
                ("tras", 35i64.into()),
                ("trc", 56i64.into()),
                ("cas_options_mask", (1i64 << 15).into()),
                ("trrd_s", "5.831 ns".into()),
                ("tfaw", "21.625 ns".into()),
                ("twr", "15 ns".into()),
                ("trfc1", "260 ns".into()),
                ("voltage_mv", 1200i64.into()),
                ("xmp_dimms_per_channel", 1i64.into()),
            ])],
        }).collect::<Vec<_>>();
        let result = |module: &SpdRecord| module.profiles[0].get("primary_match").and_then(SpdValue::display);
        let minima = |module: &SpdRecord| module.profiles[0].get("secondary_minima").and_then(SpdValue::display);
        let cas = |module: &SpdRecord| module.profiles[0].get("running_cas_check").and_then(SpdValue::display);
        let configured_voltage = |module: &SpdRecord| module.profiles[0].get("configured_voltage_check").and_then(SpdValue::display);
        let population = |module: &SpdRecord| module.profiles[0].get("xmp_population").and_then(SpdValue::display);
        let rail = |module: &SpdRecord| module.profiles[0].get("shared_rail_delta").and_then(SpdValue::display);

        compare_ddr4_timings(&mut modules, &backend, &inventory);
        assert_eq!(result(&modules[0]).as_deref(), Some("Match"));
        assert_eq!(result(&modules[1]).as_deref(), Some("Differs"));
        assert_eq!(cas(&modules[0]).as_deref(), Some("CL15 supported"));
        assert_eq!(cas(&modules[1]).as_deref(), Some("CL16 out of range"));
        assert_eq!(minima(&modules[0]).as_deref(), Some("Meets minima (5)"));
        assert_eq!(minima(&modules[1]).as_deref(), Some("tRRD_S, tFAW, tRFC1, tXS, tXSDLL below min."));
        let cycles = |module: &SpdRecord, key: &str| module.profiles[0].get(key).and_then(SpdValue::display);
        assert_eq!(cycles(&modules[0], "cl_cycles").as_deref(), Some("15 / 15 (+0)"));
        assert_eq!(cycles(&modules[1], "cl_cycles").as_deref(), Some("16 / 15 (+1)"));
        assert_eq!(cycles(&modules[1], "tras_cycles").as_deref(), Some("35 / 35 (+0)"));
        assert_eq!(cycles(&modules[0], "trrd_s_cycles").as_deref(), Some("7 / 7 (+0)"));
        assert_eq!(cycles(&modules[1], "tfaw_cycles").as_deref(), Some("25 / 26 (-1)"));
        assert_eq!(cycles(&modules[1], "trfc1_cycles").as_deref(), Some("300 / 313 (-13)"));
        assert_eq!(cycles(&modules[0], "txs_cycles").as_deref(), Some("326 / 325 (+1)"));
        assert_eq!(cycles(&modules[1], "txs_cycles").as_deref(), Some("313 / 325 (-12)"));
        assert_eq!(cycles(&modules[0], "txsdll_cycles").as_deref(), Some("768 / 768 (+0)"));
        assert_eq!(cycles(&modules[0], "trc_bound").as_deref(), Some("50 / 56"));
        assert_eq!(cycles(&modules[1], "trc_bound").as_deref(), Some("51 / 56"));
        assert_eq!(cycles(&modules[0], "twr_cycles"), None);
        assert_eq!(cycles(&modules[0], "twr_bl8_estimate").as_deref(), Some("18 / 18 (+0)"));
        assert_eq!(cycles(&modules[1], "twr_bl8_estimate").as_deref(), Some("17 / 18 (-1)"));
        assert_eq!(cycles(&modules[1], "twr_bc4_estimate").as_deref(), Some("19 / 18 (+1)"));
        assert_eq!(configured_voltage(&modules[0]).as_deref(), Some("1.200 V (match)"));
        assert_eq!(configured_voltage(&modules[1]).as_deref(), Some("1.250 V (differs)"));
        assert_eq!(modules[0].text("firmware_target").as_deref(), Some("1.200 V"));
        assert_eq!(modules[1].text("firmware_min_max").as_deref(), Some("1200 / 1350 mV"));
        assert_eq!(modules[1].text("shared_dram_snapshot").as_deref(), Some("1.184 V"));
        assert_eq!(modules[0].text("shared_vs_target").as_deref(), Some("-16 mV"));
        assert_eq!(modules[1].text("shared_vs_target").as_deref(), Some("-66 mV"));
        assert_eq!(population(&modules[0]).as_deref(), Some("1 (match)"));
        assert_eq!(population(&modules[1]).as_deref(), Some("1 (running 2)"));
        assert_eq!(rail(&modules[0]).as_deref(), Some("-16 mV"));
        assert_eq!(rail(&modules[1]).as_deref(), Some("-16 mV"));

        backend.rows.last_mut().unwrap().value = Some("Active".into());
        compare_ddr4_timings(&mut modules, &backend, &inventory);
        assert_eq!(minima(&modules[1]).as_deref(), Some("tRRD_S, tFAW, tXSDLL below min."));
        assert_eq!(cycles(&modules[1], "txs_cycles"), None);
        assert_eq!(cycles(&modules[1], "txsdll_cycles").as_deref(), Some("767 / 768 (-1)"));
        assert_eq!(cycles(&modules[1], "trfc1_cycles"), None);

        for module in &mut modules {
            module.profiles[0].insert("name", "JEDEC 2400".into());
            module.profiles[0].insert("tccd_l", "4.165 ns".into());
        }
        compare_ddr4_timings(&mut modules, &backend, &inventory);
        assert_eq!(minima(&modules[0]).as_deref(), Some("Meets minima (4)"));
        assert_eq!(minima(&modules[1]).as_deref(), Some("tRRD_S, tFAW, tCCD_L, tXSDLL below min."));
        assert_eq!(cycles(&modules[0], "tccd_l_cycles").as_deref(), Some("6 / 5 (+1)"));
        modules[0].profiles[0].remove("twr");
        modules[1].profiles[0].insert("twr", "0 ns".into());
        compare_ddr4_timings(&mut modules, &backend, &inventory);
        assert_eq!(cycles(&modules[0], "twr_bl8_estimate").as_deref(), Some("18 / 18 (+0) JEDEC"));
        assert_eq!(cycles(&modules[1], "twr_bl8_estimate"), None);

        modules[0].set("spd_base_crc", "Mismatch");
        modules[1].fields.remove("spd_base_crc");
        compare_ddr4_timings(&mut modules, &backend, &inventory);
        for module in &mut modules {
            assert_eq!(result(module), None);
            assert_eq!(minima(module), None);
            assert_eq!(cycles(module, "tccd_l_cycles"), None);
            assert_eq!(cycles(module, "txsdll_cycles"), None);
            assert_eq!(cycles(module, "trc_bound"), None);
            for key in ["cl_cycles", "trcd_cycles", "trp_cycles", "tras_cycles", "twr_bl8_estimate", "twr_bc4_estimate"] {
                assert_eq!(cycles(module, key), None);
            }
            assert_eq!(cas(module), None);
            assert_eq!(configured_voltage(module), None);
            for key in ["firmware_target", "firmware_min_max", "shared_dram_snapshot", "shared_vs_target"] {
                assert_eq!(module.text(key), None);
            }
            assert_eq!(rail(module), None);
            module.set("spd_base_crc", "Valid");
        }

        modules[0].profiles[0].insert("data_rate", "DDR4-2133".into());
        compare_ddr4_timings(&mut modules, &backend, &inventory);
        assert_eq!(result(&modules[0]).as_deref(), Some("Differs"));
        assert_eq!(cycles(&modules[0], "trc_bound"), None);
        assert_eq!(minima(&modules[0]), None);
        assert_eq!(cycles(&modules[0], "trrd_s_cycles"), None);
        assert_eq!(rail(&modules[0]), None);
        assert_eq!(cas(&modules[0]), None);

        let duplicate_serial = [inventory[0].clone(), DimmModule {
            serial_number: inventory[0].serial_number.to_lowercase(),
            ..inventory[1].clone()
        }];
        compare_ddr4_timings(&mut modules, &backend, &duplicate_serial);
        assert!(modules.iter().all(|module| result(module).is_none() && minima(module).is_none()));
        assert!(modules.iter().all(|module| configured_voltage(module).is_none() && population(module).as_deref() == Some("1")));
        assert!(modules.iter().all(|module| cas(module).is_none()));

        backend.rows[0].value = Some("1867 MT/s".into());
        modules[0].profiles[0].insert("data_rate", "DDR4-1866".into());
        compare_ddr4_timings(&mut modules, &backend, &inventory);
        assert_eq!(cas(&modules[0]).as_deref(), Some("CL15 supported"));
        assert_eq!(cas(&modules[1]), None);

        backend.rows[0] = rate("Configured DDR rate");
        compare_ddr4_timings(&mut modules, &backend, &inventory);
        assert!(modules.iter().all(|module| result(module).is_none() && minima(module).is_none()));
    }

    #[test]
    fn a_ddr5_size_from_the_inventory_reads_like_the_rest() {
        let join = |memory_type: &str| {
            let module = SpdRecord {
                fields: fields(&[
                    ("part_number", "KIT".into()),
                    ("serial_number", "1".into()),
                    ("memory_type", memory_type.into()),
                    ("capacity", "—".into()),
                ]),
                profiles: Vec::new(),
            };
            let inventory = [DimmModule {
                part_number: "KIT".into(),
                serial_number: "1".into(),
                slot: Some("A1".into()),
                capacity: "16GB".into(),
                capacity_gb: 16,
                ..DimmModule::default()
            }];
            join_slots(vec![module], &inventory).remove(0).text("capacity").unwrap()
        };
        assert_eq!(join("DDR5"), "16 GB");
        assert_eq!(join("DDR4"), "16GB");
    }

    #[test]
    fn reader_skips_reserved_spd_ranges() {
        // The Python patched ddr4_spd.read_identity and the backend; the
        // identity pass's result is handed straight to the part of
        // ddr4_spd::read_modules that reads the profile bytes, with the
        // addresses the no-backend path uses.
        struct Reader {
            ranges: Mutex<Vec<(i64, i64)>>,
        }

        impl SmbusReader for Reader {
            fn is_driver_open(&self) -> bool {
                true
            }

            fn read_ddr4_spd(
                &self,
                _address: u8,
                offset: i64,
                length: i64,
                _controller: u8,
            ) -> Result<SpdBytes, SmbusError> {
                self.ranges.lock().unwrap().push((offset, length));
                let source = sample_spd();
                Ok((offset..offset + length)
                    .filter_map(|position| source.get(&(position as u32)).map(|v| (position as u32, *v)))
                    .collect())
            }
        }

        let reader = Reader { ranges: Mutex::new(Vec::new()) };
        let identity = [crate::memory::ddr5_spd::SpdIdentity {
            address: 0x51,
            controller: 0,
            part_number: "TEST-3200".into(),
            ..Default::default()
        }];
        use crate::intel::intel_pch_smbus::{CONTROLLER_OFFSETS, SPD_HUB_ADDRESSES};
        let found =
            crate::memory::ddr4_spd::collect_modules(&reader, &CONTROLLER_OFFSETS, &SPD_HUB_ADDRESSES, &identity, false)
                .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(*reader.ranges.lock().unwrap(), vec![(2, 44), (117, 9), (384, 6), (393, 24), (425, 7)]);

        reader.ranges.lock().unwrap().clear();
        let full =
            crate::memory::ddr4_spd::collect_modules(&reader, &CONTROLLER_OFFSETS, &SPD_HUB_ADDRESSES, &identity, true)
                .unwrap();
        assert!(full[0].get("spd_base_crc").is_some());
        assert_eq!(*reader.ranges.lock().unwrap(), vec![(0, 256), (384, 6), (393, 24), (425, 7)]);
    }

    // --- tests/test_ddr5_spd_profiles.py
    //
    // DDR5 SPD: the JEDEC base block and Intel XMP 3.0, from a real module.
    //
    // The bytes are the base block and the extension area of a V-Color
    // TMXFL1680838KWK (DDR5-8000 CL38, 1.45 V) read on an LGA1700 bench. The
    // identity block at 0x200 is left out: it carries the module's serial
    // number. Rows of zeros are omitted.

    const ROWS: &[(u32, &str)] = &[
        (0x000, "30 10 12 02 04 00 20 62 00 00 00 00 10 02 05 00"),
        (0x010, "00 00 00 00 A0 01 F2 03 7A 0D 00 00 00 00 80 3E"),
        (0x020, "80 3E 80 3E 00 7D 80 BB 30 75 27 01 A0 00 82 00"),
        (0x040, "00 00 00 00 00 00 88 13 08 88 13 08 20 4E 20 10"),
        (0x050, "27 10 15 34 20 10 27 10 C4 09 04 4C 1D 0C 00 00"),
        (0x0C0, "10 00 80 B3 80 21 8A 8C 82 20 00 00 00 00 00 00"),
        (0x0E0, "00 00 00 00 00 00 00 00 00 00 00 22 00 00 00 00"),
        (0x280, "0C 4A 30 01 15 8A 8C 01 07 00 00 00 00 00 00 00"),
        (0x2B0, "00 00 00 00 00 00 00 00 00 00 00 00 00 00 5B 11"),
        (0x2C0, "30 29 29 00 22 FA 00 FA EF 02 00 00 00 1C 25 E0"),
        (0x2D0, "2E E0 2E 00 7D E0 AB 30 75 27 01 A0 00 82 00 00"),
        (0x2F0, "00 00 00 00 00 00 00 00 00 00 00 00 00 00 79 89"),
        (0x340, "45 58 50 4F 11 03 01 01 00 00 29 29 30 00 FA 00"),
        (0x350, "1C 25 E0 2E E0 2E 00 7D E0 AB 30 75 27 01 A0 00"),
        (0x360, "82 00 88 13 88 13 20 4E 80 3E CD 37 10 27 C4 09"),
        (0x370, "4C 1D 00 00 00 00 00 00 00 00 00 00 00 00 00 00"),
        (0x3B0, "00 00 00 00 00 00 00 00 00 00 00 00 00 00 D8 A7"),
    ];

    fn module_bytes() -> SpdBytes {
        let mut values: SpdBytes = (0..0x400).map(|offset| (offset, 0)).collect();
        for (base, row) in ROWS {
            for (index, text) in row.split_whitespace().enumerate() {
                values.insert(base + index as u32, u8::from_str_radix(text, 16).unwrap());
            }
        }
        // The build date from the identity block, without the serial beside it.
        values.insert(0x203, 0x25);
        values.insert(0x204, 0x04);
        values
    }

    const ROWS_SHOWN: [&str; 17] = [
        "frequency",
        "cl",
        "trcd",
        "trp",
        "tras",
        "trc",
        "twr",
        "trfc1",
        "trfc2",
        "trfcsb",
        "trrd_l",
        "tccd_l",
        "tfaw",
        "trtp",
        "vdd",
        "vddq",
        "vpp",
    ];

    fn column<'a>(record: &'a SpdRecord, name: &str) -> &'a SpdProfile {
        record.profiles.iter().find(|p| show(&p["name"]) == name).unwrap()
    }

    fn ddr5_record(values: &SpdBytes) -> SpdRecord {
        decode_ddr5_spd(values, None).unwrap().unwrap()
    }

    #[test]
    fn module_description() {
        let record = decode_ddr5_base(&module_bytes()).unwrap().unwrap();
        assert_eq!(record.text("memory_type").as_deref(), Some("DDR5"));
        assert_eq!(record.text("module_type").as_deref(), Some("UDIMM"));
        assert_eq!(record.text("max_bandwidth").as_deref(), Some("DDR5-4800 (2400 MHz)"));
    }

    #[test]
    fn the_three_fastest_jedec_bins() {
        let record = decode_ddr5_base(&module_bytes()).unwrap().unwrap();
        let rows: Vec<Vec<String>> = record
            .profiles
            .iter()
            .map(|p| ["name", "frequency", "cl", "trcd", "trp", "tras", "trc", "voltage"].map(|k| show(&p[k])).to_vec())
            .collect();
        assert_eq!(
            rows,
            vec![
                vec!["JEDEC 4800", "2400 MHz", "40", "39", "39", "77", "116", "1.10 V"],
                vec!["JEDEC 4400", "2200 MHz", "36", "36", "36", "71", "106", "1.10 V"],
                vec!["JEDEC 4000", "2000 MHz", "32", "32", "32", "64", "96", "1.10 V"],
            ]
        );
    }

    #[test]
    fn not_ddr5_is_not_decoded() {
        let mut values = module_bytes();
        values.insert(2, 0x0C);
        assert_eq!(decode_ddr5_base(&values), Ok(None));
    }

    #[test]
    fn profile_one_is_the_kits_rating() {
        let xmp = decode_ddr5_xmp(&module_bytes());
        assert_eq!(xmp.profiles.len(), 1);
        let profile = &xmp.profiles[0];
        assert_eq!(show(&profile["name"]), "XMP-8000");
        assert_eq!(show(&profile["frequency"]), "4000 MHz");
        assert_eq!(["cl", "trcd", "trp", "tras", "trc"].map(|k| show(&profile[k])), ["38", "48", "48", "128", "176"]);
        assert_eq!(show(&profile["voltage"]), "1.45 V");
    }

    #[test]
    fn extension_names_both_blocks() {
        assert_eq!(decode_ddr5_xmp(&module_bytes()).extension, "XMP 3.0, EXPO");
    }

    #[test]
    fn disabled_profiles_are_not_read() {
        // Profile 3's slot at 0x340 holds this kit's EXPO block. With only
        // profile 1 enabled it must not be read as a second XMP profile.
        let names: Vec<String> = decode_ddr5_xmp(&module_bytes()).profiles.iter().map(|p| show(&p["name"])).collect();
        assert_eq!(names, vec!["XMP-8000"]);
    }

    #[test]
    fn no_xmp_header_means_no_xmp() {
        let mut values = module_bytes();
        values.insert(0x280, 0);
        assert_eq!(decode_ddr5_xmp(&values).extension, "EXPO");
        assert_eq!(decode_ddr5_xmp(&values).profiles, vec![]);
    }

    #[test]
    fn jedec_then_xmp_in_five_columns() {
        let record = decode_ddr5_spd(&module_bytes(), Some(&fields(&[("part_number", "X".into())]))).unwrap().unwrap();
        assert_eq!(
            record.profiles.iter().map(|p| show(&p["name"])).collect::<Vec<_>>(),
            vec!["JEDEC 4800", "JEDEC 4400", "JEDEC 4000", "XMP-8000", "EXPO-8000"]
        );
        assert_eq!(record.text("part_number").as_deref(), Some("X"));
    }

    #[test]
    fn every_row_of_every_column() {
        // Counts use the JESD400-5 rounding, whose 0.3% allowance is why
        // tRFC2's 160 ns at 250 ps comes to 639 rather than 640. XMP leaves
        // its own tRRD_L, tCCD_L, tFAW and tRTP zero on this kit.
        let record = ddr5_record(&module_bytes());
        let table: BTreeMap<String, Vec<String>> = record
            .profiles
            .iter()
            .map(|p| (show(&p["name"]), ROWS_SHOWN.iter().map(|k| show(&p[k])).collect()))
            .collect();
        let row = |cells: &str| cells.split(',').map(|c| c.trim().to_string()).collect::<Vec<String>>();
        let expected = BTreeMap::from([
            (
                "JEDEC 4800".to_string(),
                row("2400 MHz, 40, 39, 39, 77, 116, 72, 708, 384, 312, 12, 12, 32, 18, 1.10 V, 1.10 V, 1.80 V"),
            ),
            (
                "JEDEC 4400".to_string(),
                row("2200 MHz, 36, 36, 36, 71, 106, 66, 648, 352, 286, 11, 11, 32, 17, 1.10 V, 1.10 V, 1.80 V"),
            ),
            (
                "JEDEC 4000".to_string(),
                row("2000 MHz, 32, 32, 32, 64, 96, 60, 589, 320, 260, 10, 10, 32, 15, 1.10 V, 1.10 V, 1.80 V"),
            ),
            (
                "XMP-8000".to_string(),
                row("4000 MHz, 38, 48, 48, 128, 176, 120, 1177, 639, 519, —, —, —, —, 1.45 V, 1.45 V, 1.80 V"),
            ),
            (
                "EXPO-8000".to_string(),
                row("4000 MHz, 38, 48, 48, 128, 176, 120, 1177, 639, 519, 20, 20, 57, 30, 1.45 V, 1.45 V, 1.80 V"),
            ),
        ]);
        assert_eq!(table, expected);
    }

    #[test]
    fn the_module_makeup_and_its_devices() {
        let record = ddr5_record(&module_bytes());
        assert_eq!(record.text("capacity").as_deref(), Some("16 GB"));
        assert_eq!(record.text("organization").as_deref(), Some("16Gb x8"));
        assert_eq!(record.text("rank").as_deref(), Some("1R"));
        assert_eq!(record.text("pmic").as_deref(), Some("Richtek"));
        assert_eq!(record.text("spd_hub").as_deref(), Some("Renesas (IDT)"));
        assert_eq!(record.text("manufacture_date").as_deref(), Some("Week 4, 2025"));
    }

    #[test]
    fn jedec_voltages_are_the_modules_nominal_ones() {
        // Bytes 16-18 read 0 on this kit: 1.1 V, 1.1 V and 1.8 V. A code the
        // standard does not define is not taken for the default.
        let mut values = module_bytes();
        values.insert(17, 0x10);
        let record = ddr5_record(&values);
        let jedec = &record.profiles[0];
        assert_eq!(["vdd", "vddq", "vpp"].map(|k| show(&jedec[k])), ["1.10 V", "—", "1.80 V"]);
    }

    #[test]
    fn a_device_not_fitted_is_not_named() {
        let mut values = module_bytes();
        values.insert(200, 0x00);
        assert_eq!(ddr5_record(&values).text("pmic").as_deref(), Some("—"));
    }

    #[test]
    fn an_expo_block_without_profiles_adds_no_column() {
        let mut values = module_bytes();
        values.insert(0x34E, 0);
        values.insert(0x34F, 0);
        let names: Vec<String> = ddr5_record(&values).profiles.iter().map(|p| show(&p["name"])).collect();
        assert!(!names.contains(&"EXPO-8000".to_string()));
        assert_eq!(decode_ddr5_xmp(&values).extension, "XMP 3.0, EXPO");
    }

    #[test]
    fn the_jedec_columns_carry_tccd_l_wr_and_both_twtr() {
        // The bench kit's base block: 20 ns / 32 at byte 76, 10 ns / 16 at
        // 85 and 2.5 ns / 4 at 88 -- 48, 24 and 6 clocks at DDR5-4800.
        let record = ddr5_record(&module_bytes());
        let jedec = column(&record, "JEDEC 4800");
        assert_eq!(["tccd_l_wr", "twtr_l", "twtr_s"].map(|k| show(&jedec[k])), ["48", "24", "6"]);
    }

    #[test]
    fn a_slower_bin_counts_fewer_clocks_but_not_below_the_floor() {
        // At DDR5-4000 (500 ps) 2.5 ns is 5 clocks, above tWTR_S's floor of
        // 4, and 20 ns is 40, above tCCD_L_WR's floor of 32.
        let record = ddr5_record(&module_bytes());
        let jedec = column(&record, "JEDEC 4000");
        assert_eq!(["twtr_s", "tccd_l_wr"].map(|k| show(&jedec[k])), ["5", "40"]);
    }

    #[test]
    fn expo_leaves_them_blank() {
        // EXPO stores tRRD_L, tCCD_L, tFAW and tRTP of the floored timings,
        // and none of these three.
        let record = ddr5_record(&module_bytes());
        let expo = record.profiles.iter().find(|p| show(&p["name"]).starts_with("EXPO")).unwrap();
        for key in ["tccd_l_wr", "twtr_l", "twtr_s"] {
            assert_eq!(show(&expo[key]), "—", "{key}");
        }
    }

    fn raw_card(value: u8) -> String {
        let mut values = module_bytes();
        values.insert(232, value);
        decode_ddr5_base(&values).unwrap().unwrap().text("raw_card").unwrap()
    }

    #[test]
    fn the_bench_kit_is_card_a_revision_0() {
        // Read off both of the X870 bench's G.Skill modules: 0x00, which
        // a reference tool also shows as "A Rev 0".
        assert_eq!(raw_card(0x00), "A Rev 0");
    }

    #[test]
    fn the_card_is_the_low_five_bits_and_the_revision_the_top_three() {
        assert_eq!(raw_card(0x01), "B Rev 0");
        assert_eq!(raw_card(0x21), "B Rev 1");
        assert_eq!(raw_card(0xF9), "Z Rev 7");
    }

    #[test]
    fn a_module_off_the_jedec_designs_says_so() {
        assert_eq!(raw_card(0x1F), "None (not a JEDEC design)");
    }

    #[test]
    fn a_code_past_z_is_shown_as_its_number() {
        assert_eq!(raw_card(0x1A), "code 0x1A Rev 0");
    }

    #[test]
    fn bad_xmp_clock_preserves_jedec_and_the_other_xmp_slot() {
        let mut ddr4 = sample_spd();
        let second = (393..432).map(|offset| (offset + 47, ddr4[&offset])).collect::<Vec<_>>();
        ddr4.extend(second);
        ddr4.extend([(386, 3), (396, 0)]);
        for fine in [Some(0), Some(0xff), None] {
            ddr4.remove(&431);
            if let Some(byte) = fine {
                ddr4.insert(431, byte);
            }
            let module = decode_ddr4_spd(&ddr4, None).unwrap().unwrap();
            assert!(module.profiles.iter().any(|p| show(&p["name"]).starts_with("JEDEC ")));
            let slots = module.profiles.iter().filter_map(|p| p.get("xmp_slot")?.as_int()).collect::<Vec<_>>();
            assert_eq!(slots, [2]);
        }
    }

    #[test]
    fn ddr5_missing_taa_reports_a_decode_error() {
        let mut ddr5 = module_bytes();
        ddr5.insert(30, 0);
        ddr5.insert(31, 0);
        assert!(decode_ddr5_base(&ddr5).unwrap_err().contains("'>' not supported"));
    }

    #[test]
    fn slot_join_strips_serials_the_way_python_strip_does() {
        // Python's str.strip() also takes the 0x1C-0x1F separators, so a
        // serial SMBIOS ends with one still matches the module's own: the
        // Python 1.1.0 join puts this module in B1, not in the first slot.
        let module = SpdRecord {
            fields: fields(&[("part_number", "KIT".into()), ("serial_number", "00004997".into())]),
            profiles: Vec::new(),
        };
        let inventory = [
            DimmModule { part_number: "KIT".into(), serial_number: "00004996".into(), slot: Some("A1".into()), ..DimmModule::default() },
            DimmModule {
                part_number: "KIT".into(),
                serial_number: "00004997\x1c".into(),
                slot: Some("B1".into()),
                ..DimmModule::default()
            },
        ];
        let joined = join_slots(vec![module], &inventory).remove(0);
        assert_eq!(joined.text("slot").as_deref(), Some("B1"));
    }
}
