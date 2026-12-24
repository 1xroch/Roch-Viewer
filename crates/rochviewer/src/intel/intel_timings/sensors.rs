//! The Sensors tab and the Voltages snapshot.
//!
//! Voltages are live readings, unlike everything on the Timings tab, which
//! cannot change without a reboot. They were previously stranded: VCCSA and
//! VDDQ TX sat at the bottom of System Info among configuration rows, and the
//! SA/TX Voltage copies on the CPU tab were never displayed at all, because
//! "CPU" is not one of the tabs select_tab_names renders. Both move here, onto
//! the same Sensors tab the AM5 profile uses.
//!
//! The rows carry a callable rather than a value, so the one-second refresh in
//! the window re-reads them instead of showing whatever was true at startup.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::memo::Memo;
use crate::memory::ddr_generation::{DdrGeneration, detect_ddr_generation};
use crate::platform_profiles::Platform;
use crate::row::{Extra, Row, TextFn};

use super::build::Build;
use super::dict::{T, V, lazy, text};
use super::identity::{get_board_manufacturer, get_motherboard_display};
use super::registers::{
    get_bclk_rd, get_core_max_temp, get_dram_frequency, get_mclk, get_ring_freq, get_sa, get_tx, get_uclk,
    is_arrow_lake_platform,
};
use super::DDR5_TIMING_PLATFORMS;

pub const SENSOR_TAB: &str = "Sensors";

/// Read one Super I/O rail, importing that path only when it is used.
fn board_rail(key: &str) -> Option<String> {
    crate::sensors::board_sensors::rail_text(key)
}

/// Read one channel's DIMM temperature, importing SMBus only when used.
///
/// Where the sensor lives depends on the memory generation, so both are
/// tried. A DDR4 module carries a separate JC-42.4 sensor at 0x18-0x1F; on
/// DDR5 that part is gone and the sensor moved inside the SPD5 hub at
/// 0x50-0x57. Sweeping 0x18-0x1F on a DDR5 board finds nothing at all, which
/// is why these two rows read blank on one.
///
/// DDR5 is tried first because its answer is the identified one: the hub is
/// asked to confirm it is a hub before its reading is used, while a JC-42.4
/// sensor has no such handshake.
fn dimm_temperature(channel: &str) -> Option<String> {
    if let Some(celsius) = ddr5_dimm_temperature(channel) {
        return Some(format!("{celsius:.1} °C"));
    }
    crate::memory::ddr4_tsod::temperature_text(channel, None)
}

/// Short-TTL cache for per-tick SMBus snapshots (DIMM temperatures & PMIC rails).
const SMBUS_SNAPSHOT_TTL: Duration = Duration::from_millis(400);
static DIMM_TEMP_SNAPSHOT: Memo<(Instant, Arc<BTreeMap<&'static str, f64>>)> = Memo::new();
static DRAM_RAIL_SNAPSHOT: Memo<(Instant, Arc<BTreeMap<&'static str, f64>>)> = Memo::new();

/// Read one channel's SPD5 hub sensor, or `None` when there is no hub.
fn ddr5_dimm_temperature(channel: &str) -> Option<f64> {
    if detect_ddr_generation() == DdrGeneration::Ddr4 {
        return None;
    }
    let now = Instant::now();
    let temps = match DIMM_TEMP_SNAPSHOT.get() {
        Some((taken, temps)) if now.duration_since(taken) <= SMBUS_SNAPSHOT_TTL => temps,
        _ => {
            use crate::intel::intel_pch_smbus::{CONTROLLER_OFFSETS, SPD_HUB_ADDRESSES, new_reader};
            let factory = || new_reader();
            let temps = Arc::new(crate::memory::ddr5_pmic::read_dimm_temperatures(
                Some(&factory),
                Some(&CONTROLLER_OFFSETS),
                Some(&SPD_HUB_ADDRESSES),
            ));
            DIMM_TEMP_SNAPSHOT.set((now, temps.clone()));
            temps
        }
    };
    temps.get(channel).copied()
}

/// Read one board sensor, importing those paths only when they are used.
///
/// The Super I/O first, then the ACPI EC for what it does not carry. On this
/// bench the VRM channel is absent from the Super I/O entirely and lives only
/// on the EC, which is why that row was blank rather than the board lacking
/// the sensor.
fn board_temperature(key: &str) -> Option<String> {
    if let Some(text) = crate::sensors::board_sensors::temperature_text(key).filter(|t| !t.is_empty()) {
        return Some(text);
    }
    ec_temperature(key)
}

/// Read one sensor from the ACPI EC, on boards whose map is known.
///
/// Gated on the board vendor: the EC protocol is standard but the register
/// map is not, and an unknown vendor's byte at the same address would decode
/// to a plausible temperature rather than an error.
fn ec_temperature(key: &str) -> Option<String> {
    if !crate::sensors::asus_ec::is_asus_board(&get_motherboard_display()) {
        return None;
    }
    crate::sensors::asus_ec::temperature_text(key)
}

/// Read one RAPL domain, importing that path only when it is used.
fn package_power(domain: &str) -> Option<String> {
    crate::intel::intel_rapl::power_text(domain)
}

/// Read one DRAM rail from the DIMM's own PMIC over the PCH SMBus.
///
/// The decode is JESD301 and shared with the AM5 path; only the bus differs,
/// so this passes the Intel transport and its address lists into the same
/// reader rather than duplicating the VID arithmetic.
///
/// Nothing to do on DDR4, where the module has no PMIC and its rails come
/// from the board. Asked anyway, the reader sweeps 0x48-0x4F looking for one:
/// 0x4F answers on the Z790-P bench, it is not a PMIC, and its registers
/// decoded to a VPP of 1.500 V -- a value DDR4's 2.5 V rail cannot hold, read
/// off a device that was never asked what it was. The rows are absent on that
/// generation, so this is the second line rather than the first; a sweep that
/// can find a wrong answer should not be run at all.
fn dram_rail(key: &str) -> Option<String> {
    if detect_ddr_generation() == DdrGeneration::Ddr4 {
        return None;
    }
    let now = Instant::now();
    let rails = match DRAM_RAIL_SNAPSHOT.get() {
        Some((taken, rails)) if now.duration_since(taken) <= SMBUS_SNAPSHOT_TTL => rails,
        _ => {
            use crate::intel::intel_pch_smbus::{CONTROLLER_OFFSETS, PMIC_ADDRESSES, new_reader};
            let factory = || new_reader();
            let rails = Arc::new(crate::memory::ddr5_pmic::read_dram_rails(
                Some(&factory),
                Some(&CONTROLLER_OFFSETS),
                Some(&PMIC_ADDRESSES),
            ));
            DRAM_RAIL_SNAPSHOT.set((now, rails.clone()));
            rails
        }
    };
    let volts = rails.get(key).copied()?;
    Some(format!("{volts:.3} V"))
}

// VCCSA and VDDQ TX come from the memory controller; DRAM and CPU AUX are
// board measurements that only the Super I/O reports. The temperatures come
// from the modules themselves over SMBus, and are the only readings in the
// Intel path that do not originate in the CPU or the board.
//
// A DDR4 module's thermal sensor is optional. A kit built without one does not
// answer, and that row reports nothing rather than a substitute.
/// One core clock from the performance counters, or `None`.
fn core_clock(key: &str) -> Option<String> {
    crate::sensors::cpu_clocks::clock_text(key)
}

// The row the per-processor breakdown hangs under, and the key that marks a
// row as one of those children. The telemetry window folds them away behind
// the parent: sixteen logical processors is a useful thing to be able to open
// and a poor thing to have to scroll past to reach the temperatures.
pub const CORE_EFFECTIVE_CLOCK_ROW: &str = "Core Effective Clock";
pub const PARENT_ROW_KEY: &str = "Parent";

/// One row per logical processor, folded under the aggregate row.
///
/// Built at import from what the counters actually enumerate rather than
/// from a core count: a machine whose counters do not answer gets no
/// children, and the parent row stands alone exactly as it did before.
fn per_core_clock_rows(category: &str, column: &str) -> Vec<T> {
    crate::sensors::cpu_clocks::core_labels()
        .into_iter()
        .enumerate()
        .map(|(index, label)| {
            T::new()
                .s("name", &label)
                .with("value", lazy(move || crate::sensors::cpu_clocks::core_clock_text(index)))
                .s("Category", category)
                .s("Tab", SENSOR_TAB)
                .s("Column", column)
                .s("read_type", "standard")
                .with("live", V::Bool(true))
                .s(PARENT_ROW_KEY, CORE_EFFECTIVE_CLOCK_ROW)
        })
        .collect()
}

// --- The card, live.
//
// The AM5 profile reads these through AMD's own libraries; here they come from
// NVML, which the graphics identity rows already use. Labels match the AM5
// side wherever the two report the same thing, so a row means one thing across
// both platforms rather than two names for one reading.
//
// Read once per tick rather than once per row: eight rows asking separately
// would open the same session eight times a second. The first row of the group
// refreshes the set and the rest read what it left, which is why the order
// below is load-bearing.
static GRAPHICS_SENSOR_CACHE: Mutex<Option<BTreeMap<String, String>>> = Mutex::new(None);

fn graphics_sensors(refresh: bool) -> BTreeMap<String, String> {
    let mut cache = GRAPHICS_SENSOR_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if refresh || cache.is_none() {
        let readings = crate::gpu::nvidia_gpu::read_gpu_sensors();
        let readings: BTreeMap<String, String> = readings.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        // The kernel has a Radeon's readings as readily as NVML has a GeForce's,
        // so where NVML has nothing to say, a card it does not drive can.
        #[cfg(target_os = "linux")]
        let readings = if readings.is_empty() {
            let location = super::identity::radeon_location();
            crate::gpu::amdgpu::read_board_sensors(location).into_iter().map(|(k, v)| (k.to_string(), v)).collect()
        } else {
            readings
        };
        // And on Windows AMD's own libraries have them, as the AM5 profile
        // reads them: an Intel board with a Radeon in it left every one of
        // these rows blank, under identity rows that named the card.
        #[cfg(windows)]
        let readings = if readings.is_empty() { radeon_readings() } else { readings };
        *cache = Some(readings);
    }
    cache.clone().unwrap_or_default()
}

/// A Radeon's readings through atiadlxx, with the board power limit from ADLX
/// -- the one row atiadlxx has no answer for -- under the labels NVML's use.
#[cfg(windows)]
fn radeon_readings() -> BTreeMap<String, String> {
    // From the card the identity rows name, at its own PCI location.
    let location = super::identity::radeon_location();
    let mut readings: BTreeMap<String, String> =
        crate::amd::adl::read_sensors(location).into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    if !readings.is_empty()
        && let Some(watts) = crate::amd::adlx::cached_limit(None)
    {
        readings.insert("GPU Board Power Limit".to_string(), format!("{watts} W"));
    }
    readings
}

/// One card reading. The first row of the group refreshes the set.
fn graphics_sensor(label: &str, first: bool) -> Option<String> {
    graphics_sensors(first).get(label).cloned()
}

pub const GRAPHICS_SENSOR_LABELS: [&str; 10] = [
    "GPU Clock",
    "GPU Memory Clock",
    "GPU Video Clock",
    "GPU Core Voltage",
    "GPU Temperature",
    "GPU Fan PWM",
    "GPU Utilization",
    "GPU Board Power (TBP)",
    // Directly under the power it is heading for: a power figure means little
    // without the number it is measured against.
    "GPU Board Power Limit",
    "GPU Memory Used",
];

/// One declared sensor row: (name, category, getter, column).
#[derive(Clone)]
pub struct SensorRow {
    pub name: &'static str,
    pub category: &'static str,
    pub getter: TextFn,
    pub column: &'static str,
}

fn sensor(name: &'static str, category: &'static str, column: &'static str, getter: impl Fn() -> Option<String> + Send + Sync + 'static) -> SensorRow {
    SensorRow { name, category, getter: Arc::new(getter), column }
}

fn graphics_sensor_rows() -> Vec<SensorRow> {
    GRAPHICS_SENSOR_LABELS
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let label: &'static str = label;
            sensor(label, "Graphics", "Right", move || graphics_sensor(label, index == 0))
        })
        .collect()
}

/// How many hardware errors Windows has logged since this boot.
fn whea_errors() -> Option<String> {
    Some(crate::sensors::whea_errors::error_text())
}

// The one counter that belongs beside the readings rather than in them. A kit
// that boots and benchmarks can still be quietly correcting errors, and this
// is the only place in the tool that would say so.
//
// It reads the Windows event log, which has nothing to do with whose memory
// controller this is. It was on the AM5 profile alone only because that is
// where it happened to be written.
//
// It sits in the window that keeps a maximum, which is the shape that matters
// here: a count that ticked up once during a run is the whole point, and a tab
// showing the current value would lose it.
fn error_sensor_rows() -> Vec<SensorRow> {
    vec![sensor("WHEA Errors", "Errors", "Right", whea_errors)]
}

fn core_clock_sensor_rows() -> [SensorRow; 2] {
    [
        sensor("Core Clock (avg)", "Clocks", "Left", || core_clock("core_avg")),
        sensor(CORE_EFFECTIVE_CLOCK_ROW, "Clocks", "Left", || core_clock("core_effective")),
    ]
}

/// Counter and device-family telemetry that can run without modern Intel
/// memory-controller or board voltage registers.
pub(crate) fn z270_live_rows(include_generic_graphics: bool) -> Vec<Row> {
    let mut rows = vec![
        Row::new("Fastest Core Clock", "Clocks", SENSOR_TAB, "Left")
            .with_display_name("Fastest Core Clock (sampled)")
            .with_lazy(|| core_clock("core_max"))
            .live(),
    ];
    let graphics = include_generic_graphics.then(graphics_sensor_rows).into_iter().flatten();
    for sensor in core_clock_sensor_rows().into_iter().chain(graphics).chain(error_sensor_rows()) {
        let row = Row::new(sensor.name, sensor.category, SENSOR_TAB, sensor.column)
            .with_lazy(move || (sensor.getter)())
            .live();
        rows.push(row);
        if sensor.name == CORE_EFFECTIVE_CLOCK_ROW {
            rows.extend(per_core_clock_rows(sensor.category, sensor.column).iter().map(super::build::convert));
        }
    }
    for (name, channel) in [("DIMM A Temp", "a"), ("DIMM B Temp", "b")] {
        rows.push(
            Row::new(name, "Thermal & Power", SENSOR_TAB, "Right")
                .with_lazy(move || crate::memory::ddr4_tsod::temperature_text(channel, None))
                .with_extra("hide_when_blank", Extra::Bool(true))
                .live(),
        );
    }
    let strix_z270e = super::identity::get_board_model().eq_ignore_ascii_case("STRIX Z270E GAMING");
    #[cfg(target_os = "linux")]
    if let Some(board_rows) = z270_hwmon_rows(std::path::Path::new("/sys/class/hwmon"), strix_z270e) {
        rows.extend(board_rows);
        return rows;
    }

    use crate::sensors::board_sensors::{BoardSensorProfile, board_sensor_profile};
    use crate::sensors::nct679x::{MonitorAccess, nct6793d_duty, nct6793d_rpm};

    let profile = board_sensor_profile();
    if let Some(BoardSensorProfile::Nct679x { reader, .. }) = profile.as_deref()
        && reader.chip_name == Some("NCT6793D")
    {
        let reader = reader.clone();
        let access = reader.monitor_access();
        let volts_reader = reader.clone();
        let rpm_reader = reader.clone();
        rows.extend(z270_monitor_rows(
            access.map_or("Direct I/O status unavailable", MonitorAccess::description),
            strix_z270e,
            move |register, scale| match access {
                None | Some(MonitorAccess::Direct) => {
                    let raw = volts_reader.read_byte(register).ok()?;
                    (raw != u8::MAX).then_some(f64::from(raw) * scale)
                }
                Some(MonitorAccess::ReadOnly(mirror)) => mirror.voltage(register, scale),
                _ => None,
            },
            move |address| match access {
                None | Some(MonitorAccess::Direct) => nct6793d_rpm(&rpm_reader, address),
                Some(MonitorAccess::ReadOnly(mirror)) => mirror.fan_rpm(address),
                _ => None,
            },
            move |channel| match access {
                None | Some(MonitorAccess::Direct) => nct6793d_duty(&reader, channel),
                Some(MonitorAccess::ReadOnly(mirror)) => mirror.fan_duty(channel),
                _ => None,
            },
        ));
        if strix_z270e && let Some(MonitorAccess::ReadOnly(mirror)) = access {
            for (label, cpu) in [("Board CPU Temp", true), ("Motherboard Temp", false)] {
                rows.push(Row::new(label, "Thermal & Power", SENSOR_TAB, "Right")
                    .with_lazy(move || mirror.strix_z270e_temperature(cpu).map(|celsius| format!("{celsius} °C")))
                    .with_extra("hide_when_blank", Extra::Bool(true))
                    .live());
            }
        }
    }
    rows
}

/// Live rows for X299: the performance-counter clocks, the board monitor, the
/// card and the error count, with a Voltages copy of each rail.
pub(crate) fn x299_live_rows() -> Vec<Row> {
    use crate::sensors::board_sensors::{BoardSensorProfile, board_sensor_profile};
    use crate::sensors::nct679x::{nct6793d_duty, nct6793d_rpm};

    let mut rows = Vec::new();
    for sensor in core_clock_sensor_rows().into_iter().chain(graphics_sensor_rows()).chain(error_sensor_rows()) {
        rows.push(
            Row::new(sensor.name, sensor.category, SENSOR_TAB, sensor.column).with_lazy(move || (sensor.getter)()).live(),
        );
        if sensor.name == CORE_EFFECTIVE_CLOCK_ROW {
            rows.extend(per_core_clock_rows(sensor.category, sensor.column).iter().map(super::build::convert));
        }
    }
    // With its driver loaded the kernel has the chip to itself, and its readings.
    #[cfg(target_os = "linux")]
    {
        let (temperatures, rails) = crate::sensors::board_sensors::nct6797d_maps();
        let root = std::path::Path::new("/sys/class/hwmon");
        if let Some(board_rows) = x299_hwmon_rows(root, temperatures, rails) {
            rows.extend(board_rows);
            return rows;
        }
    }
    let Some(profile) = board_sensor_profile() else { return rows };
    rows.extend(x299_board_rows(&profile.temperature_keys(), &profile.rail_keys(), board_temperature, board_rail));
    if let BoardSensorProfile::Nct679x { reader, rails, .. } = &*profile
        && !rails.is_empty()
    {
        let duty_reader = reader.clone();
        let speed_reader = reader.clone();
        rows.extend(x299_fan_rows(
            move |channel| nct6793d_rpm(&speed_reader, 0x4c0 + channel as u16 * 2),
            move |channel| nct6793d_duty(&duty_reader, channel),
        ));
    }
    rows
}

/// The board's temperatures and rails, and a Voltages copy of each rail.
fn x299_board_rows(
    temperature_keys: &[&'static str],
    rail_keys: &[&'static str],
    temperature: impl Fn(&'static str) -> Option<String> + Clone + Send + Sync + 'static,
    rail: impl Fn(&'static str) -> Option<String> + Clone + Send + Sync + 'static,
) -> Vec<Row> {
    use crate::sensors::board_sensors::{INTEL_RAILS, INTEL_TEMPERATURES};

    let mut rows = Vec::new();
    for &key in temperature_keys {
        let Some(&(_, (label, ..))) = INTEL_TEMPERATURES.iter().find(|(name, _)| *name == key) else { continue };
        let temperature = temperature.clone();
        rows.push(
            Row::new(label, "Thermal & Power", SENSOR_TAB, "Right")
                .with_lazy(move || temperature(key))
                .with_extra("hide_when_blank", Extra::Bool(true))
                .live(),
        );
    }
    for &key in rail_keys {
        let Some(&(_, (label, ..))) = INTEL_RAILS.iter().find(|(name, _)| *name == key) else { continue };
        let (live, snapshot) = (rail.clone(), rail.clone());
        rows.push(
            Row::new(label, "Voltages", SENSOR_TAB, "Left")
                .with_lazy(move || live(key))
                .with_extra("hide_when_blank", Extra::Bool(true))
                .live(),
        );
        // The Summary carries the rails a memory tuner sets.
        let on_summary = matches!(key, "vccin" | "vdimm" | "cpu_uncore");
        rows.push(
            Row::new(format!("{label} snapshot"), "CPU and motherboard", "Voltages", "Left")
                .with_display_name(label)
                .with_lazy(move || snapshot(key))
                .with_extra("show_on_summary", Extra::Bool(on_summary)),
        );
    }
    rows
}

/// Each fan header's speed and duty. One with nothing turning on it is left
/// out, with its duty.
fn x299_fan_rows(
    rpm: impl Fn(usize) -> Option<u16> + Clone + Send + Sync + 'static,
    duty: impl Fn(usize) -> Option<u8> + Clone + Send + Sync + 'static,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for (channel, (input, output)) in crate::sensors::nct679x::NCT6793D_FANS.into_iter().enumerate() {
        let speed = rpm.clone();
        rows.push(
            Row::new(input, "Fans", SENSOR_TAB, "Right")
                .with_lazy(move || speed(channel).filter(|&rpm| rpm > 0).map(|rpm| format!("{rpm} RPM")))
                .with_extra("hide_when_blank", Extra::Bool(true))
                .live(),
        );
        let (speed, duty) = (rpm.clone(), duty.clone());
        rows.push(
            Row::new(output, "Fans", SENSOR_TAB, "Right")
                .with_lazy(move || {
                    speed(channel).filter(|&rpm| rpm > 0)?;
                    let raw = duty(channel)?;
                    Some(format!("{} %", crate::sensors::board_sensors::decode_fan_duty(u32::from(raw))))
                })
                .with_extra("hide_when_blank", Extra::Bool(true))
                .live(),
        );
    }
    rows
}

/// The one hwmon device under `root` with this name.
#[cfg(any(target_os = "linux", test))]
fn hwmon_device(root: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    let mut monitors = std::fs::read_dir(root).ok()?.filter_map(|entry| {
        let path = entry.ok()?.path();
        (std::fs::read_to_string(path.join("name")).ok()?.trim() == name).then_some(path)
    });
    let path = monitors.next()?.canonicalize().ok()?;
    monitors.next().is_none().then_some(path)
}

/// What the kernel's scaled reading of an NCT679x voltage input is multiplied
/// by for `scale` volts a count: it undoes four internal dividers itself, and
/// knows nothing of the board's.
#[cfg(any(target_os = "linux", test))]
fn hwmon_divider(register: u16, scale: f64) -> f64 {
    let internal = if matches!(register - 0x480, 2 | 3 | 7 | 8) { 2.0 } else { 1.0 };
    scale / (crate::sensors::nct679x::VOLTAGE_STEP_VOLTS * internal)
}

/// The X299 board rows from the kernel's nct6775 driver, or `None` when it is
/// not loaded or this board's wiring is not known.
#[cfg(any(target_os = "linux", test))]
fn x299_hwmon_rows(
    root: &std::path::Path,
    temperatures: crate::sensors::board_sensors::AddressMap,
    rails: crate::sensors::board_sensors::RailMap,
) -> Option<Vec<Row>> {
    use crate::sensors::board_sensors::{validate_rail, validate_temperature};
    use std::fs;

    // The thermistor inputs at 0x490 and up, as the driver labels them.
    const INPUTS: [&str; 5] = ["SYSTIN", "CPUTIN", "AUXTIN0", "AUXTIN1", "AUXTIN2"];

    if rails.is_empty() {
        return None;
    }
    let path = hwmon_device(root, "nct6797")?;
    // Which temperature is which input is the driver's choice, and told by label.
    let inputs: BTreeMap<&'static str, String> = (1..=32)
        .filter_map(|index| {
            let label = fs::read_to_string(path.join(format!("temp{index}_label"))).ok()?;
            let input = INPUTS.iter().position(|input| *input == label.trim())?;
            let &(key, _) = temperatures.iter().find(|(_, address)| usize::from(address - 0x490) == input)?;
            Some((key, format!("temp{index}_input")))
        })
        .collect();
    let read =
        move |attribute: &str| -> Option<i32> { fs::read_to_string(path.join(attribute)).ok()?.trim().parse().ok() };
    let (thermistor, input, fan) = (read.clone(), read.clone(), read.clone());
    let mut rows = x299_board_rows(
        &temperatures.iter().map(|&(key, _)| key).collect::<Vec<_>>(),
        &rails.iter().map(|&(key, _)| key).collect::<Vec<_>>(),
        move |key| {
            let celsius = f64::from(thermistor(inputs.get(key)?)?) / 1000.0;
            validate_temperature(key, celsius).map(|celsius| format!("{celsius:.1} °C"))
        },
        move |key| {
            let &(_, (register, scale)) = rails.iter().find(|(name, _)| *name == key)?;
            let volts = f64::from(input(&format!("in{}_input", register - 0x480))?) / 1000.0;
            validate_rail(key, volts * hwmon_divider(register, scale)).map(|volts| format!("{volts:.3} V"))
        },
    );
    rows.extend(x299_fan_rows(
        move |channel| fan(&format!("fan{}_input", channel + 1)).and_then(|rpm| u16::try_from(rpm).ok()),
        move |channel| read(&format!("pwm{}", channel + 1)).and_then(|duty| u8::try_from(duty).ok()),
    ));
    Some(kernel_readings(rows))
}

/// Mark rows as the kernel driver's readings, for the window's notice about it.
#[cfg(any(target_os = "linux", test))]
fn kernel_readings(rows: Vec<Row>) -> Vec<Row> {
    rows.into_iter().map(|row| row.with_extra("kernel_reading", Extra::Bool(true))).collect()
}

pub(crate) const Z270_ADC_CATEGORY: &str = "Board ADC Inputs";

fn z270_monitor_rows(
    access: &'static str,
    strix_z270e: bool,
    voltage: impl Fn(u16, f64) -> Option<f64> + Send + Sync + 'static,
    fan: impl Fn(u16) -> Option<u16> + Send + Sync + 'static,
    duty: impl Fn(usize) -> Option<u8> + Send + Sync + 'static,
) -> Vec<Row> {
    use crate::sensors::board_sensors::{INTEL_RAILS, NCT6793D_RAILS, decode_fan_duty, validate_rail};
    use crate::sensors::nct679x::{NCT6793D_FANS, VOLTAGE_STEP_VOLTS};

    // Datasheet §8.5.2.1. Label the chip inputs without assuming external
    // voltage-divider ratios or assigning the board's rails to VIN pins.
    const ADC_INPUTS: [(&str, u16); 10] = [
        ("Vcore ADC", 0x480), ("VTT ADC", 0x489),
        ("VIN0 ADC", 0x484), ("VIN1 ADC", 0x481), ("VIN2 ADC", 0x48c), ("VIN3 ADC", 0x48d),
        ("VIN4 ADC", 0x486), ("VIN5 ADC", 0x48a), ("VIN6 ADC", 0x48b), ("VIN7 ADC", 0x48e),
    ];
    // STRIX Z270E BIOS 1302 monitor driver. Its voltage table (RVA 0x2b40)
    // selects the inputs and its voltage handlers supply the divider ratios.
    // Keep this table tied to the exact board model. The same chip can be
    // wired differently by other manufacturers or on another ASUS board.
    const STRIX_Z270E_RAILS: [(&str, u16, f64, std::ops::RangeInclusive<f64>); 7] = [
        ("Vcore", 0x480, 0.016, 0.50..=1.80),
        ("+12V", 0x484, 0.096, 10.80..=13.20),
        ("+5V", 0x481, 0.040, 4.50..=5.50),
        ("CPU VCCSA", 0x48b, 0.008, 0.60..=1.70),
        ("Memory Controller Voltage", 0x48e, 0.008, 0.60..=1.80),
        ("DRAM", 0x48a, 0.016, 0.90..=2.10),
        ("VCCPRIM_1p0", 0x48c, 0.008, 0.80..=1.20),
    ];
    // The firmware's tachometer table names these inputs. It handles
    // CPU_OPT separately, so keep the fourth input's chip label.
    const STRIX_Z270E_FAN_LABELS: [&str; NCT6793D_FANS.len()] = [
        "Chassis Fan 1", "CPU Fan", "Chassis Fan 2", "Aux Fan Input 1", "AIO Pump", "HAMP Fan",
    ];

    let mut rows = vec![
        Row::new("Board Monitor Access", "Motherboard", "System Info", "Left").with_value(access),
    ];
    let rail = |label: &str, register: u16, scale: f64| {
        Row::new(label, "Voltages", SENSOR_TAB, "Left")
            .with_extra("monitor_register", Extra::Int(i64::from(register)))
            .with_extra("rail_step_mv", Extra::Int((scale * 1000.0).round() as i64))
            .with_extra("hide_when_blank", Extra::Bool(true))
    };
    let voltage = Arc::new(voltage);
    for &(key, (register, scale)) in NCT6793D_RAILS {
        if key != "vcore" && let Some(&(_, (label, ..))) = INTEL_RAILS.iter().find(|&&(name, _)| name == key) {
            let voltage = voltage.clone();
            rows.push(rail(label, register, scale)
                .with_lazy(move || validate_rail(key, voltage(register, scale)?).map(|volts| format!("{volts:.3} V")))
                .live());
        }
    }
    if strix_z270e {
        for (label, register, scale, range) in STRIX_Z270E_RAILS {
            let voltage = voltage.clone();
            rows.push(rail(label, register, scale)
                .with_lazy(move || {
                    let volts = voltage(register, scale)?;
                    range.contains(&volts).then(|| format!("{volts:.3} V"))
                })
                .live());
        }
    }
    for (label, register) in ADC_INPUTS {
        let voltage = voltage.clone();
        rows.push(Row::new(label, Z270_ADC_CATEGORY, SENSOR_TAB, "Left")
            .with_lazy(move || {
                let volts = voltage(register, VOLTAGE_STEP_VOLTS)?;
                (0.0 < volts && volts < f64::from(u8::MAX) * VOLTAGE_STEP_VOLTS).then(|| format!("{volts:.3} V"))
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live());
    }
    let fan = Arc::new(fan);
    let duty = Arc::new(duty);
    for (channel, (input_label, duty_label)) in NCT6793D_FANS.into_iter().enumerate() {
        let fan = fan.clone();
        let label = if strix_z270e { STRIX_Z270E_FAN_LABELS[channel] } else { input_label };
        rows.push(Row::new(input_label, "Fans", SENSOR_TAB, "Right")
            .with_display_name(label)
            .with_lazy(move || fan(0x4c0 + channel as u16 * 2).map(|rpm| format!("{rpm} RPM")))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live());
        let duty = duty.clone();
        rows.push(Row::new(duty_label, "Fans", SENSOR_TAB, "Right")
            .with_lazy(move || duty(channel).map(|raw| format!("{} %", decode_fan_duty(u32::from(raw)))))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live());
    }
    rows
}

#[cfg(any(target_os = "linux", test))]
fn z270_hwmon_rows(root: &std::path::Path, strix_z270e: bool) -> Option<Vec<Row>> {
    use std::fs;

    let path = hwmon_device(root, "nct6793")?;
    // Linux publishes the scaled voltages in mV and tachometers in RPM.
    // The nct6793 driver's indices follow the corresponding ADC and fan
    // register order used by our direct reader.
    let read = move |attribute: &str| -> Option<u16> {
        fs::read_to_string(path.join(attribute)).ok()?.trim().parse().ok()
    };
    let voltage = read.clone();
    let fan = read.clone();
    Some(kernel_readings(z270_monitor_rows(
        "Linux hwmon (nct6793)",
        strix_z270e,
        move |register, scale| {
            let mv = voltage(&format!("in{}_input", register - 0x480))?;
            Some(f64::from(mv) / 1000.0 * hwmon_divider(register, scale))
        },
        move |register| {
            let channel = (register - 0x4c0) / 2 + 1;
            if fan(&format!("fan{channel}_fault")).is_some_and(|fault| fault != 0) {
                return None;
            }
            fan(&format!("fan{channel}_input")).filter(|&rpm| rpm != u16::MAX)
        },
        move |channel| {
            let index = channel + 1;
            if channel == 0 && read("pwm1_mode") != Some(1) {
                return None;
            }
            u8::try_from(read(&format!("pwm{index}"))?).ok()
        },
    )))
}

#[cfg(test)]
mod hwmon_tests {
    use super::*;
    use crate::display_values::{EM_DASH, NOT_AVAILABLE, read_value};
    use std::fs;

    /// The kernel's own readings of the MSI X299 PRO, with nct6775 loaded.
    #[test]
    fn x299_reads_the_kernels_inputs_as_this_board_wires_them() {
        use crate::sensors::board_sensors::{X299_PRO_RAILS, X299_PRO_TEMPERATURES};
        let root = std::env::temp_dir().join(format!("rochviewer-x299-hwmon-{}", std::process::id()));
        let monitor = root.join("hwmon4");
        fs::create_dir_all(&monitor).unwrap();
        assert!(x299_hwmon_rows(&root, X299_PRO_TEMPERATURES, X299_PRO_RAILS).is_none(), "no driver");
        for (key, value) in [
            ("name", "nct6797"), ("in0_input", "1000"), ("in1_input", "1008"), ("in3_input", "3344"),
            ("in4_input", "992"), ("in7_input", "3344"), ("in8_input", "0"), ("in12_input", "600"),
            ("in13_input", "1032"), ("temp1_label", "SYSTIN"), ("temp1_input", "39000"),
            ("temp2_label", "CPUTIN"), ("temp2_input", "56500"), ("temp3_label", "AUXTIN2"),
            ("temp3_input", "36000"), ("temp7_label", "PECI Agent 0"), ("temp7_input", "40500"),
            ("fan1_input", "0"), ("fan2_input", "413"), ("pwm1", "255"), ("pwm2", "41"),
        ] {
            fs::write(monitor.join(key), format!("{value}\n")).unwrap();
        }
        let rows = x299_hwmon_rows(&root, X299_PRO_TEMPERATURES, X299_PRO_RAILS).unwrap();
        for (name, expected) in [
            ("VCCIN", "2.000 V"), ("+5V", "5.040 V"), ("+3.3V", "3.344 V"), ("+12V", "11.904 V"),
            ("DRAM", "1.200 V"), ("CPU Uncore", "1.032 V"), ("CPU Uncore snapshot", "1.032 V"),
            // The battery input takes a moment to convert after the driver loads.
            ("BAT_3V", EM_DASH), ("System Temp", "39.0 °C"), ("VRM Temp", "56.5 °C"), ("M2_2 Temp", "36.0 °C"),
            ("PCIE_1 Temp", EM_DASH), ("CPU Fan Input", "413 RPM"), ("CPU Fan Duty", "16 %"),
            ("System Fan Input", EM_DASH), ("System Fan Duty", EM_DASH),
        ] {
            let row = rows.iter().find(|row| row.name == name).unwrap_or_else(|| panic!("no {name}"));
            assert_eq!(read_value(row, None, NOT_AVAILABLE), expected, "{name}");
        }
        assert!(rows.iter().all(|row| row.extra_bool("kernel_reading")));
        assert!(x299_hwmon_rows(&root, &[], &[]).is_none(), "another board");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn z270_reads_kernel_scaled_rails_adc_inputs_fan_speed_and_duty() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("rochviewer-hwmon-{}-{stamp}", std::process::id()));
        let monitor = root.join("hwmon1");
        fs::create_dir_all(&monitor).unwrap();
        let attributes = [
            ("name", "nct6793\n"), ("in0_input", "1120\n"), ("in3_input", "3312\n"),
            ("in1_input", "1008\n"), ("in4_input", "1000\n"), ("in9_input", "1000\n"),
            ("in10_input", "592\n"), ("in11_input", "1080\n"), ("in12_input", "1024\n"),
            ("in13_input", "0\n"), ("in14_input", "928\n"),
            ("fan1_input", "800\n"), ("fan1_fault", "1\n"), ("fan2_input", "950\n"),
            ("pwm1", "220\n"), ("pwm1_mode", "0\n"), ("pwm2", "128\n"), ("pwm3", "256\n"),
        ];
        for (key, value) in attributes {
            fs::write(monitor.join(key), value).unwrap();
        }
        let rows = z270_hwmon_rows(&root, false).unwrap();
        let value = |name| read_value(rows.iter().find(|row| row.name == name).unwrap(), None, NOT_AVAILABLE);
        assert_eq!(value("Board Monitor Access"), "Linux hwmon (nct6793)");
        assert_eq!(value("Vcore ADC"), "1.120 V");
        assert_eq!(value("VTT ADC"), "1.000 V");
        assert_eq!(value("VIN2 ADC"), "1.024 V");
        assert_eq!(value("VIN3 ADC"), EM_DASH);
        assert_eq!(value("3VCC"), "3.312 V");
        assert_eq!(value("AVSB"), EM_DASH);
        assert_eq!(value("CPU Fan Input"), "950 RPM");
        assert_eq!(value("System Fan Input"), EM_DASH);
        assert_eq!(value("CPU Fan Duty"), "50 %");
        assert_eq!(value("System Fan Duty"), EM_DASH);
        assert_eq!(value("Aux Fan Duty 0"), EM_DASH);
        fs::write(monitor.join("pwm1_mode"), "1\n").unwrap();
        assert_eq!(value("System Fan Duty"), "86 %");
        fs::write(monitor.join("fan2_input"), "980\n").unwrap();
        assert_eq!(value("CPU Fan Input"), "980 RPM");

        assert!(rows.iter().all(|row| row.name != "+12V"));
        fs::write(monitor.join("in0_input"), "560\n").unwrap();
        let strix_rows = z270_hwmon_rows(&root, true).unwrap();
        for (label, reading) in [
            ("Vcore", "1.120 V"), ("Vcore ADC", "0.560 V"), ("+12V", "12.000 V"),
            ("+5V", "5.040 V"), ("3VCC", "3.312 V"), ("CPU VCCSA", "1.080 V"),
            ("Memory Controller Voltage", "0.928 V"), ("DRAM", "1.184 V"), ("VCCPRIM_1p0", "1.024 V"),
        ] {
            let row = strix_rows.iter().find(|row| row.name == label).unwrap();
            assert_eq!(read_value(row, None, NOT_AVAILABLE), reading);
        }
        let pump = strix_rows.iter().find(|row| row.name == "Aux Fan Input 2").unwrap();
        for (name, register, step) in [("DRAM", 0x48a, 16), ("CPU VCCSA", 0x48b, 8), ("+12V", 0x484, 96), ("3VCC", 0x483, 16)] {
            let row = strix_rows.iter().find(|r| r.name == name).unwrap();
            assert_eq!(row.extra_int("monitor_register"), Some(register));
            assert_eq!(row.extra_int("rail_step_mv"), Some(step));
        }
        assert_eq!(pump.label(), "AIO Pump");

        for (key, _) in attributes {
            fs::remove_file(monitor.join(key)).unwrap();
        }
        fs::remove_dir(monitor).unwrap();
        fs::remove_dir(root).unwrap();
    }
}

pub(crate) fn nvidia_adapter_rows(
    adapter: Arc<crate::gpu::nvidia_gpu::NvidiaAdapter>,
    title: String,
) -> impl Iterator<Item = Row> {
    [
        ("Temperature", "GPU Temperature"),
        ("Max Operating Temp", "GPU Max Operating Temp"),
        ("Fan Target", "GPU Fan PWM"),
        ("Utilization", "GPU Utilization"),
        ("Memory Controller Utilization", "GPU Memory Controller Utilization"),
        ("Video Encoder Utilization", "GPU Video Encoder Utilization"),
        ("Video Decoder Utilization", "GPU Video Decoder Utilization"),
        ("Performance State", "GPU Performance State"),
        ("Clock Event Reasons", "GPU Clock Event Reasons"),
        ("Board Power (TBP)", "GPU Board Power (TBP)"),
        ("Enforced Power Limit", "GPU Board Power Limit"),
        ("Core Clock", "GPU Clock"),
        ("Memory Clock", "GPU Memory Clock"),
        ("Video Clock", "GPU Video Clock"),
        ("Core Voltage", "GPU Core Voltage"),
        ("VRAM Used", "GPU Memory Used"),
        ("PCIe Active Link", "GPU PCIe Active Link"),
        ("PCIe RX", "GPU PCIe RX"),
        ("PCIe TX", "GPU PCIe TX"),
        ("PCIe Replays", "GPU PCIe Replays"),
        ("PCIe Replay Rate", "GPU PCIe Replay Rate"),
        ("PCIe Replay Rollovers", "GPU PCIe Replay Rollovers"),
    ].into_iter().map(move |(label, key)| {
        let name = format!("GPU {} {label}", adapter.index);
        let adapter = Arc::clone(&adapter);
        Row::new(name, &title, SENSOR_TAB, "Right")
            .with_display_name(label)
            .with_lazy(move || adapter.sensor_value(key))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    })
}

/// The declared live rows (the Python's `SENSOR_ROWS`).
pub fn sensor_rows(platform: Platform) -> Vec<SensorRow> {
    let [average_core, effective_core] = core_clock_sensor_rows();
    let mut rows = vec![
        // The clocks, which a tab can only ever show as an instant. What BCLK does
        // across a stability run, and how far the ring falls back under load, are
        // exactly the readings worth having a minimum and a maximum for.
        //
        // Bus and ring come out of MCHBAR and agree with HWiNFO exactly -- 100.0
        // MHz and 5000.0 MHz on this bench. The memory clocks follow them because
        // this is a memory tool and they are the reason the window is open.
        //
        // The core clocks are a different measurement and are named for it. There
        // is no RDMSR here, so the P-state ratio HWiNFO reads is out of reach;
        // these come from the Windows performance counters, which average across
        // the sampling interval. See cpu_clocks for the two routes measured and
        // rejected before that one.
        sensor("Bus Clock", "Clocks", "Left", move || Some(get_bclk_rd(platform))),
        average_core,
        effective_core,
        sensor("Ring/LLC Clock", "Clocks", "Left", move || Some(get_ring_freq(platform))),
        sensor("MCLK", "Clocks", "Left", || Some(get_mclk())),
        sensor("UCLK", "Clocks", "Left", || Some(get_uclk())),
        sensor("DRAM Frequency", "Clocks", "Left", move || Some(get_dram_frequency(platform))),
        // Temperatures and power share one section, the way the AM5 profile's
        // THERMAL & POWER block does, and read in that order: what the parts are
        // sitting at, then what the package is drawing to get there. They were two
        // groups only because the Intel profile grew the power rows last.
        //
        // One row per DIMM channel: the two sit in different airflow, and the
        // hotter one is what matters when tuning. Each carries its own peak.
        sensor("DIMM A Temp", "Thermal & Power", "Right", || dimm_temperature("a")),
        sensor("DIMM B Temp", "Thermal & Power", "Right", || dimm_temperature("b")),
        // The VRM leads the board sensors: it is what delivers the DRAM rail, so
        // it is the one that matters while that rail is being pushed.
        sensor("VRM Temp", "Thermal & Power", "Right", || board_temperature("vrm")),
        sensor("CPU Temp", "Thermal & Power", "Right", || board_temperature("cpu")),
        // Directly under the board's CPU channel, because the two are the same
        // subject measured in different places and the difference is the point.
        sensor("Core Max", "Thermal & Power", "Right", get_core_max_temp),
        sensor("CPU Socket Temp", "Thermal & Power", "Right", || board_temperature("socket")),
        sensor("PCH Temp", "Thermal & Power", "Right", || board_temperature("pch")),
        sensor("System Temp", "Thermal & Power", "Right", || board_temperature("system")),
        sensor("CPU Package Power", "Thermal & Power", "Left", || package_power("package")),
        sensor("CPU Cores Power", "Thermal & Power", "Left", || package_power("cores")),
        // VCCSA and CPU SA are the same rail measured in two places, the memory
        // controller and the board VRM, so they sit adjacent for comparison.
        sensor("DLVR Vcore", "Voltages", "Left", || board_rail("vcore")),
        sensor("VCCSA", "Voltages", "Left", || Some(get_sa())),
        sensor("CPU SA (VRM)", "Voltages", "Left", || board_rail("cpu_sa")),
        sensor("VDDQ TX", "Voltages", "Left", || Some(get_tx())),
        // VDD2 is the memory controller's own supply and the rail a DDR5 tuner
        // reaches for first, so it leads the memory side of the list rather than
        // trailing the auxiliary CPU rails.
        sensor("VDD2", "Voltages", "Left", || board_rail("vdd2")),
        sensor("VTT", "Voltages", "Left", || board_rail("vtt")),
        sensor("VCCIO", "Voltages", "Left", || board_rail("vccio")),
        sensor("CPU VNNAON", "Voltages", "Left", || board_rail("vnnaon")),
        sensor("CPU AUX", "Voltages", "Left", || board_rail("cpu_aux")),
        // DRAM against DRAM VDD is the same rail measured in two places, like
        // VCCSA against CPU SA above: the board's own sense point, then the
        // module's PMIC. A board that reports only one of them leaves the other
        // blank rather than borrowing.
        sensor("DRAM", "Voltages", "Left", || board_rail("vdimm")),
        sensor("DRAM VDD", "Voltages", "Left", || dram_rail("dram_vdd")),
        sensor("DRAM VDDQ", "Voltages", "Left", || dram_rail("dram_vddq")),
        sensor("DRAM VPP", "Voltages", "Left", || dram_rail("dram_vpp")),
    ];
    rows.extend(graphics_sensor_rows());
    rows.extend(error_sensor_rows());
    rows
}

// Extra NCT6798D readings shown by HWiNFO on the ASUS Z790-A D4. The common
// rows above already provide Vcore, VTT, DRAM, CPU VCCSA and VCCIN_AUX; these
// complete that chip's voltage block and its two additional CPU temperatures.
// They are installed only when the detected board sensor is an NCT6798D, so
// another Super I/O does not gain a page of blank, board-specific inputs.
fn nct6798d_sensor_rows() -> Vec<SensorRow> {
    vec![
        sensor("CPU (Weighted Value)", "Thermal & Power", "Right", || board_temperature("cpu_weighted")),
        sensor("CPU Package", "Thermal & Power", "Right", || board_temperature("cpu_package")),
        sensor("+5V", "Voltages", "Left", || board_rail("plus5v")),
        sensor("AVSB", "Voltages", "Left", || board_rail("avsb")),
        sensor("3VCC", "Voltages", "Left", || board_rail("v3cc")),
        sensor("+12V", "Voltages", "Left", || board_rail("plus12v")),
        sensor("VIN8", "Voltages", "Left", || board_rail("vin8")),
        sensor("VIN4", "Voltages", "Left", || board_rail("vin4")),
        sensor("3VSB_ATX", "Voltages", "Left", || board_rail("v3sb_atx")),
        sensor("BAT_3V", "Voltages", "Left", || board_rail("bat_3v")),
        sensor("CPU L2", "Voltages", "Left", || board_rail("cpu_l2")),
        sensor("VIN2", "Voltages", "Left", || board_rail("vin2")),
        sensor("VIN9", "Voltages", "Left", || board_rail("vin9")),
        sensor("VHIF", "Voltages", "Left", || board_rail("vhif")),
    ]
}

/// Fan headers observed spinning (> 0 RPM) at least once this session. Empty headers stay
/// hidden in the Telemetry window until they report a non-zero speed, matching Roch Monitor.
static SPUN_FANS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();

fn spun_fans() -> &'static Mutex<HashSet<&'static str>> {
    SPUN_FANS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Read one board fan, returning `None` for an unconnected header that has never spun.
fn board_fan(key: &'static str) -> Option<String> {
    let rpm = crate::sensors::board_sensors::fan_rpm_cached(key)?;
    let mut spun = spun_fans().lock().unwrap_or_else(|e| e.into_inner());
    if rpm > 0 {
        spun.insert(key);
        Some(format!("{rpm} RPM"))
    } else if spun.contains(key) {
        Some("0 RPM".to_string())
    } else {
        None
    }
}

/// Read one board fan's duty, refreshing the shared snapshot when `refresh` is set, and hiding
/// duties whose paired fan header has never reported a non-zero RPM.
fn board_fan_duty(key: &'static str, refresh: bool) -> Option<String> {
    let duty = crate::sensors::board_sensors::fan_duty_text(key, refresh);
    let spun = spun_fans().lock().unwrap_or_else(|e| e.into_inner());
    if spun.contains(key) { duty } else { None }
}

// The NCT6687D's own inputs beyond the common rows, as HWiNFO lists them on
// MSI Z790 boards (MS-7E01, MS-7E06). Each carries the board-sensor key it
// reads; a row is installed only when this board's map has that key, so the
// same chip on an unmapped board does not gain unconfirmed rows.
fn nct6687d_sensor_rows() -> Vec<(SensorRow, &'static str)> {
    vec![
        (sensor("T0", "Thermal & Power", "Right", || board_temperature("t0")), "t0"),
        (sensor("T1", "Thermal & Power", "Right", || board_temperature("t1")), "t1"),
        (sensor("+12V", "Voltages", "Left", || board_rail("plus12v")), "plus12v"),
        (sensor("+5V", "Voltages", "Left", || board_rail("plus5v")), "plus5v"),
        (sensor("VIN3", "Voltages", "Left", || board_rail("vin3")), "vin3"),
        (sensor("VIN7", "Voltages", "Left", || board_rail("vin7")), "vin7"),
        (sensor("+3.3V", "Voltages", "Left", || board_rail("plus3v3")), "plus3v3"),
        (sensor("CPU Fan", "Fans", "Left", || board_fan("cpu_fan")), "cpu_fan"),
        // The first duty row refreshes every mapped header; see fan_duty_text.
        (sensor("CPU Fan Duty", "Fans", "Left", || board_fan_duty("cpu_fan", true)), "duty:cpu_fan"),
        (sensor("PUMP1", "Fans", "Left", || board_fan("pump1")), "pump1"),
        (sensor("PUMP1 Duty", "Fans", "Left", || board_fan_duty("pump1", false)), "duty:pump1"),
        (sensor("System 1", "Fans", "Left", || board_fan("system1")), "system1"),
        (sensor("System 1 Duty", "Fans", "Left", || board_fan_duty("system1", false)), "duty:system1"),
        (sensor("System 2", "Fans", "Left", || board_fan("system2")), "system2"),
        (sensor("System 2 Duty", "Fans", "Left", || board_fan_duty("system2", false)), "duty:system2"),
        (sensor("System 3", "Fans", "Left", || board_fan("system3")), "system3"),
        (sensor("System 3 Duty", "Fans", "Left", || board_fan_duty("system3", false)), "duty:system3"),
        (sensor("System 4", "Fans", "Left", || board_fan("system4")), "system4"),
        (sensor("System 4 Duty", "Fans", "Left", || board_fan_duty("system4", false)), "duty:system4"),
        (sensor("System 5", "Fans", "Left", || board_fan("system5")), "system5"),
        (sensor("System 5 Duty", "Fans", "Left", || board_fan_duty("system5", false)), "duty:system5"),
        (sensor("System 6", "Fans", "Left", || board_fan("system6")), "system6"),
        (sensor("System 6 Duty", "Fans", "Left", || board_fan_duty("system6", false)), "duty:system6"),
    ]
}

/// The NCT6687D rows this board's sensor maps can actually fill.
pub fn nct6687d_rows() -> Vec<SensorRow> {
    use crate::sensors::board_sensors::{nct668x_fan_duties, nct668x_fans, nct668x_rails, nct668x_temperatures};
    let mut mapped: Vec<String> = Vec::new();
    mapped.extend(nct668x_rails().iter().map(|(key, _)| key.to_string()));
    mapped.extend(nct668x_temperatures().iter().map(|(key, _)| key.to_string()));
    mapped.extend(nct668x_fans().iter().map(|(key, _)| key.to_string()));
    mapped.extend(nct668x_fan_duties().iter().map(|(key, _)| format!("duty:{key}")));
    nct6687d_sensor_rows()
        .into_iter()
        .filter(|(_, key)| mapped.iter().any(|m| m == key))
        .map(|(row, _)| row)
        .collect()
}

/// Stable-sort one category's rows by a declared name order; unnamed rows
/// keep their order after the named ones.
fn ordered(rows: &[SensorRow], category: &str, names: &[&str]) -> Vec<SensorRow> {
    let mut group: Vec<SensorRow> = rows.iter().filter(|row| row.category == category).cloned().collect();
    group.sort_by_key(|row| names.iter().position(|n| *n == row.name).unwrap_or(names.len()));
    group
}

fn of_category(rows: &[SensorRow], category: &str) -> Vec<SensorRow> {
    rows.iter().filter(|row| row.category == category).cloned().collect()
}

/// Return live rows for the detected board-monitor chip.
pub fn sensor_rows_for_chip(chip_name: Option<&str>, platform: Platform) -> Vec<SensorRow> {
    let chip = chip_name.unwrap_or("").to_uppercase();
    let base = sensor_rows(platform);
    if chip == "NCT6687D" {
        let extra = nct6687d_rows();
        if extra.is_empty() {
            return base;
        }
        let mut rows = base;
        rows.extend(extra);
        // HWiNFO's own order for this chip.
        let thermal_order = [
            "DIMM A Temp", "DIMM B Temp", "CPU Temp", "Core Max",
            "System Temp", "VRM Temp", "PCH Temp", "CPU Socket Temp",
            "T0", "T1", "CPU Package Power", "CPU Cores Power",
        ];
        let voltage_order = [
            "+12V", "+5V", "DLVR Vcore", "VIN3", "VDD2", "DRAM", "CPU SA (VRM)",
            "VDDQ TX", "CPU AUX", "VIN7", "+3.3V",
        ];
        let mut out = of_category(&rows, "Clocks");
        out.extend(ordered(&rows, "Thermal & Power", &thermal_order));
        out.extend(ordered(&rows, "Voltages", &voltage_order));
        out.extend(of_category(&rows, "Fans"));
        out.extend(of_category(&rows, "Graphics"));
        out.extend(of_category(&rows, "Errors"));
        return out;
    }
    if chip != "NCT6798D" {
        return base;
    }

    let mut rows = base;
    rows.extend(nct6798d_sensor_rows());
    let thermal_order = [
        "DIMM A Temp", "DIMM B Temp", "VRM Temp", "System Temp",
        "CPU (Weighted Value)", "CPU Package", "CPU Temp", "Core Max",
        "CPU Socket Temp", "PCH Temp", "CPU Package Power",
        "CPU Cores Power",
    ];
    let voltage_order = [
        "DLVR Vcore", "+5V", "AVSB", "3VCC", "+12V", "VIN8", "VIN4",
        "3VSB_ATX", "BAT_3V", "VTT", "DRAM", "CPU L2", "VIN2",
        "CPU SA (VRM)", "CPU AUX", "VIN9", "VHIF",
    ];
    let mut out = of_category(&rows, "Clocks");
    out.extend(ordered(&rows, "Thermal & Power", &thermal_order));
    out.extend(ordered(&rows, "Voltages", &voltage_order));
    out.extend(of_category(&rows, "Graphics"));
    out.extend(of_category(&rows, "Errors"));
    out
}

fn board_sensor_chip_name() -> Option<String> {
    crate::sensors::board_sensors::board_sensor_profile().and_then(|profile| profile.chip_name())
}

// Rows the sensor rows replace, wherever the earlier passes left them.
pub const SUPERSEDED_SENSOR_ROWS: [(&str, &str); 4] =
    [("VCCSA", "System Info"), ("VDDQ TX", "System Info"), ("SA Voltage", "CPU"), ("TX Voltage", "CPU")];

// Rows for hardware LGA 1851 does not have, dropped rather than left blank.
//
// A row is listed here only when the reading does not exist on this platform,
// never when it exists but is not implemented yet. DRAM VDD/VDDQ/VPP and the
// DIMM temperatures stay on the tab for exactly that reason: the modules do
// report them, they are simply not reachable until the DDR5 SPD transport is
// written. A blank there means "not read yet"; a row here would mean "not
// there at all", and the two must not look the same.
//
//   VDDQ TX          not a rail on this socket.
//   VCCSA            MCHBAR 0x591C fed it on earlier sockets and reads 0 here;
//                    "CPU SA (VRM)" is the live measurement of the same rail.
//   CPU AUX          not a rail on this socket.
//   CPU Socket Temp  neither ITE chip carries a socket channel: IT8696E
//                    reports System1/PCH/CPU/PCIEX16/VRM MOS and IT87952E
//                    reports PCIEX4/System2.
//   DRAM             the board has no VDIMM sense channel; the module's own
//                    PMIC rail in DRAM VDD is the measurement that exists.
pub const ARROW_LAKE_ABSENT_SENSOR_ROWS: &[&str] = &["VDDQ TX", "VCCSA", "CPU AUX", "CPU Socket Temp", "DRAM"];

// Rows an LGA 1700 DDR5 board has no reading for. Same rule as the list above:
// listed only where the reading does not reach this platform at all.
//
//   VCCIO       not on the Super I/O this project drives. HWiNFO reports an
//               "IVR VCCIO Analog" on the Z790 bench, but through the ASUS EC
//               -- a transport nothing here speaks. The rail is real and
//               unreachable, which is why it is dropped rather than blank.
//   CPU VNNAON  an LGA 1851 rail. Nothing on the Z790 bench reports one, on
//               the Super I/O or anywhere else.
//   DRAM        the NCT6798D carries no VDIMM sense channel. The module's own
//               PMIC is the only VDD measurement this board has.
// VTT joins them for the reason the DDR4 list already gives at length: it is
// a Skylake-era board rail, and no LGA 1700 VRM or Super I/O channel reports
// one. That was written about DDR4 and is not a DDR4 fact -- it is about the
// socket. Confirmed on MSI Z790MPOWER, where HWiNFO enumerates every channel
// this board's NCT6687D answers on and none of them is a VTT.
pub const LGA1700_DDR5_ABSENT_SENSOR_ROWS: &[&str] = &["VCCIO", "CPU VNNAON", "DRAM", "VTT"];

// Rows that read correctly here and still come off the tab, which is a
// different thing from the list above and is kept separate so the two are
// never read as the same statement.
//
// All of these are reported per module in the Telemetry window instead, each
// with its own minimum, maximum and average:
//
//   DRAM VDD/VDDQ/VPP  one aggregated row has to pick a module to believe, and
//                      cannot show that the two sticks differ -- which they do
//                      here, by 15 mV on VPP.
//   DIMM A/B Temp      the same reading, under the panel of the module it
//                      belongs to. The tab pair named a channel; the panels
//                      name the slot, the part and the PMIC alongside it.
pub const LGA1700_DDR5_PER_DIMM_SENSOR_ROWS: &[&str] =
    &["DRAM VDD", "DRAM VDDQ", "DRAM VPP", "DIMM A Temp", "DIMM B Temp"];

// Rows an LGA 1700 DDR4 board has no reading for. Two kinds, both absences:
//
//   VDD2        DDR4 has no VDD2 rail.  NCT6798D input 10 is the board's DIMM
//               voltage on the ASUS Z790-A D4, so this platform exposes that
//               live channel as DRAM instead.  The same input is VDD2 on the
//               tested DDR5 Z790 APEX; the platform filter chooses the label.
//   CPU VNNAON  an LGA 1851 rail, as on the DDR5 list. Raptor Lake has none.
//   VTT         DDR4 terminates the command bus at half VDDQ, but that is
//               derived on the module. The separate VTT supply this row was
//               written for is a Skylake-era board rail, and no LGA 1700 VRM
//               or Super I/O channel reports one.
//   VCCIO       folded into VCCSA and VDDQ TX on this socket, and unreachable
//               for the same reason it is on the DDR5 list.
//
// The three PMIC rails are the second kind. A DDR4 module has no PMIC at all
// -- its rails are supplied by the board -- so there is nothing to read, and
// what the code did instead is why DRAM VPP is on this list despite having
// printed a value. read_dram_rails sweeps 0x48-0x4F for a PMIC; on this bench
// 0x4F answers, it is not a PMIC, and its registers decoded to a VPP of
// 1.500 V. DDR4 VPP is 2.5 V, so the number was not merely from the wrong
// device, it was not a voltage this rail can hold. See _dram_rail, which now
// declines the sweep on DDR4 rather than relying on the row being absent.
//
// VCCSA is on the list for neither reason. It reads correctly here -- 1.201 V
// against the VRM's 1.200 V -- and comes off because that is the same rail
// twice, which is exactly why it comes off the DDR5 board. See
// LGA1700_DDR5_DUPLICATE_SENSOR_ROWS; what remains is the VRM-side figure,
// under the rail's own name.
pub const LGA1700_DDR4_ABSENT_SENSOR_ROWS: &[&str] =
    &["VDD2", "VTT", "VCCIO", "CPU VNNAON", "DRAM VDD", "DRAM VDDQ", "DRAM VPP", "VCCSA"];

// Rows dropped because the row beside them already carries the reading.
//
//   VCCSA  the system agent rail measured on-die through MCHBAR. "SA" below is
//          the same rail measured at the board VRM, and the two sat adjacent
//          precisely to be compared. Keeping one means the tab reports the
//          rail once; they differ by about 20 mV here, and what remains is the
//          VRM-side figure.
pub const LGA1700_DDR5_DUPLICATE_SENSOR_ROWS: &[&str] = &["VCCSA"];

// Row labels that differ by platform: {platform: {declared name: label}}.
//
// A rename, not a different row -- the rail, the register and the reading are
// the same either way, and only the name a tuner is looking for changes.
//
// The row is declared "DLVR Vcore" because on LGA 1851 the Super I/O channel
// is the DLVR output, and naming that stage is the point there. On LGA 1700 the
// same channel is the VRM's core rail: HWiNFO calls it plain "Vcore" reading
// this chip, so carrying "DLVR" here would name a stage the reading does not
// come from.
// "CPU SA (VRM)" said which of two measurement points it was, because VCCSA
// sat beside it reading the same rail on-die. With VCCSA gone from this
// platform the qualifier distinguishes it from nothing, so the row takes the
// rail's own name.
//
// Both LGA 1700 memory variants take the same two names. They are one socket
// reading one Super I/O; which DRAM generation is fitted has nothing to do
// with what the core and system-agent channels are called, and listing only
// the DDR5 half left the DDR4 board saying "DLVR" for a stage it does not have.
pub const LGA1700_SENSOR_ROW_LABELS: &[(&str, &str)] = &[
    ("DLVR Vcore", "Vcore"),
    ("CPU SA (VRM)", "CPU VCCSA"),
    ("CPU Temp", "CPU"),
    ("PCH Temp", "PCH"),
    ("System Temp", "Motherboard"),
];

/// `{platform: labels}`.
pub fn sensor_row_labels(platform: Platform) -> &'static [(&'static str, &'static str)] {
    match platform {
        Platform::Lga1700Ddr4 | Platform::Lga1700Ddr5 => LGA1700_SENSOR_ROW_LABELS,
        _ => &[],
    }
}

/// The label a row carries on this platform. Pure, so it can be tested.
pub fn sensor_row_label(platform: Platform, name: &str) -> String {
    sensor_row_labels(platform)
        .iter()
        .find(|(declared, _)| *declared == name)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| name.to_string())
}

// Rows a particular board does not wire, whatever its socket supports. Kept
// apart from the platform lists because the reason is different: those rows
// are absent from the silicon, these are present in it and not brought out.
//
//   CPU Socket Temp  the NCT6798D on the ASUS Z790 APEX has no socket channel.
//                    It reports Motherboard, CPU (weighted), CPU Package, CPU
//                    and PCH -- the same five HWiNFO lists against that chip
//                    -- and none of them is the socket. The row read blank on
//                    every tick, which in this tool means "not read yet" and
//                    said the wrong thing about a channel that is not there.
pub const ASUS_ABSENT_SENSOR_ROWS: &[&str] = &["CPU Socket Temp"];

pub const BOARD_ABSENT_SENSOR_ROWS: &[(&str, &[&str])] = &[("ASUS", ASUS_ABSENT_SENSOR_ROWS)];

/// Rows the named board maker does not wire. Pure, so it can be tested
/// without being on that board.
///
/// Matched on a prefix of the upper-cased name: SMBIOS spells the same maker
/// "ASUSTeK COMPUTER INC." here and "ASUS" elsewhere.
pub fn board_absent_sensor_rows(manufacturer: Option<&str>) -> Vec<&'static str> {
    let name = manufacturer.unwrap_or("").to_uppercase();
    for (prefix, rows) in BOARD_ABSENT_SENSOR_ROWS {
        if name.starts_with(prefix) {
            return rows.to_vec();
        }
    }
    Vec::new()
}

/// Return the sensor rows this platform does not install.
///
/// Pure, so which rows a platform drops can be checked without importing the
/// table and without being on that platform.
pub fn absent_sensor_rows(platform: Platform, arrow_lake: bool, manufacturer: Option<&str>) -> Vec<&'static str> {
    let board = board_absent_sensor_rows(manufacturer);
    let mut rows: Vec<&'static str> = if arrow_lake {
        ARROW_LAKE_ABSENT_SENSOR_ROWS.to_vec()
    } else if platform == Platform::Lga1700Ddr5 {
        [LGA1700_DDR5_ABSENT_SENSOR_ROWS, LGA1700_DDR5_PER_DIMM_SENSOR_ROWS, LGA1700_DDR5_DUPLICATE_SENSOR_ROWS]
            .concat()
    } else if platform == Platform::Lga1700Ddr4 {
        LGA1700_DDR4_ABSENT_SENSOR_ROWS.to_vec()
    } else {
        Vec::new()
    };
    rows.extend(board);
    rows
}

/// `{"a": "A1", ...}` for each channel exactly one installed module fills.
///
/// The DIMM telemetry names its channel by SPD hub, "a" or "b", and the slot
/// inventory names a module's channel by its slot's letter, so the two meet
/// on that letter -- the same pairing the rows' CHA and CHB names already
/// stood on. A channel with two modules, or none, is left out.
pub fn dimm_slots_by_channel(modules: &[(Option<String>, Option<String>)]) -> BTreeMap<String, String> {
    let mut slots: Vec<(String, Vec<String>)> = Vec::new();
    for (slot, channel) in modules {
        let slot = crate::system_identity::trim_spaces(slot.as_deref().unwrap_or("")).to_string();
        let channel = crate::system_identity::trim_spaces(channel.as_deref().unwrap_or("")).to_lowercase();
        if !slot.is_empty() && !channel.is_empty() {
            match slots.iter_mut().find(|(c, _)| *c == channel) {
                Some((_, found)) => found.push(slot),
                None => slots.push((channel, vec![slot])),
            }
        }
    }
    slots.into_iter().filter(|(_, found)| found.len() == 1).map(|(channel, found)| (channel, found[0].clone())).collect()
}

fn installed_dimm_slots() -> BTreeMap<String, String> {
    let modules: Vec<(Option<String>, Option<String>)> = crate::memory::dimm_inventory::read_modules(false)
        .into_iter()
        .map(|module| (module.slot, module.channel))
        .collect();
    dimm_slots_by_channel(&modules)
}

const DIMM_RAILS: [(&str, &str); 6] = [
    ("vdd", "VDD"),
    ("vddq", "VDDQ"),
    ("vpp", "VPP"),
    ("vin_bulk", "VIN"),
    ("vout_1v8", "1.8V output"),
    ("vout_1v0", "1.0V output"),
];

/// Build one startup voltage snapshot from the Intel telemetry readers.
///
/// The live rows remain on ``Sensors`` for the Telemetry window, where their
/// changing values have min/max/average context.  This second view deliberately
/// caches the same readers once for the whole app session, matching the AM5
/// Voltages tab rather than polling a settings page once a second.
pub(crate) fn voltage_snapshot_rows(
    platform: Platform,
    absent: &[&str],
    sensor_rows: &[SensorRow],
    slot_names: Option<BTreeMap<String, String>>,
) -> Vec<T> {
    let summary_voltage_names: Vec<&str> =
        self::sensor_rows(platform).iter().filter(|row| row.category == "Voltages").map(|row| row.name).collect();
    let voltage_rows: Vec<SensorRow> = sensor_rows
        .iter()
        .filter(|row| row.category == "Voltages" && !absent.contains(&row.name))
        .cloned()
        .collect();

    let snapshot_rows = voltage_rows.clone();
    let cache: Arc<OnceLock<BTreeMap<String, String>>> = Arc::new(OnceLock::new());
    let snapshot = {
        let cache = cache.clone();
        move || -> BTreeMap<String, String> {
            cache
                .get_or_init(|| {
                    let mut values = BTreeMap::new();
                    for row in &snapshot_rows {
                        let label = sensor_row_label(platform, row.name);
                        let reading = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (row.getter)()))
                            .ok()
                            .flatten()
                            .filter(|text| !text.is_empty())
                            .unwrap_or_else(|| "\u{2014}".to_string());
                        values.insert(label, reading);
                    }
                    if DDR5_TIMING_PLATFORMS.contains(&platform) {
                        let modules =
                            crate::memory::ddr5_telemetry::read_dimm_telemetry(None, None, None, None, None);
                        for channel in ["a", "b"] {
                            let entries: Vec<_> =
                                modules.iter().filter(|module| module.channel.to_lowercase() == channel).collect();
                            for (key, _label) in DIMM_RAILS {
                                // One controller channel can address more than one DIMM.
                                // A shared row must not silently choose which module wins.
                                let raw = if entries.len() == 1 { entries[0].get(key) } else { None };
                                values.insert(
                                    format!("{channel}{key}"),
                                    match raw {
                                        Some(raw) => format!("{:.3} V", raw / 1000.0),
                                        None => "\u{2014}".to_string(),
                                    },
                                );
                            }
                        }
                    }
                    values
                })
                .clone()
        }
    };
    let snapshot = Arc::new(snapshot);

    // On LGA1700 DDR5 the memory rails are named for the module each PMIC is
    // on, "DIMM A1", rather than the channel; and the reading-mode note says
    // just what it is, as the tab has no refresh to point at.
    let lga1700_ddr5 = platform == Platform::Lga1700Ddr5;
    let slot_names = slot_names.unwrap_or_else(|| if lga1700_ddr5 { installed_dimm_slots() } else { BTreeMap::new() });
    let mut rows = vec![T::new()
        .s("name", "Reading mode")
        .with(
            "value",
            text(if lga1700_ddr5 {
                "Snapshot at startup"
            } else {
                "Snapshot at startup \u{2014} reopen app to update"
            }),
        )
        .s("Category", "Snapshot")
        .s("Tab", "Voltages")
        .s("Column", "Left")
        .s("read_type", "standard")];
    for row in &voltage_rows {
        let label = sensor_row_label(platform, row.name);
        let snapshot = snapshot.clone();
        let key = label.clone();
        rows.push(
            T::new()
                .s("name", &format!("{label} snapshot"))
                .s("display_name", &label)
                .with(
                    "value",
                    lazy(move || Some(snapshot().get(&key).cloned().unwrap_or_else(|| "\u{2014}".to_string()))),
                )
                .s("Category", "CPU and motherboard")
                .s("Tab", "Voltages")
                .s("Column", row.column)
                .s("read_type", "standard")
                // Chip-specific diagnostic inputs remain available in Voltages,
                // while Summary keeps its compact set of primary rails.
                .with("show_on_summary", V::Bool(summary_voltage_names.contains(&row.name))),
        );
    }
    if DDR5_TIMING_PLATFORMS.contains(&platform) {
        for (channel, channel_label) in [("a", "CHA"), ("b", "CHB")] {
            let slot = slot_names.get(channel).cloned();
            for (key, rail_label) in DIMM_RAILS {
                let name = format!("{channel_label} {rail_label}");
                let cache_key = format!("{channel}{key}");
                let snapshot = snapshot.clone();
                let category = match &slot {
                    Some(slot) => format!("DIMM {slot}"),
                    None => format!("{channel_label} memory"),
                };
                let display = match &slot {
                    Some(slot) => format!("{slot} {rail_label}"),
                    None => name.clone(),
                };
                rows.push(
                    T::new()
                        .s("name", &name)
                        .with(
                            "value",
                            lazy(move || {
                                Some(snapshot().get(&cache_key).cloned().unwrap_or_else(|| "\u{2014}".to_string()))
                            }),
                        )
                        .s("Category", &category)
                        .s("display_name", &display)
                        .s("Tab", "Voltages")
                        .s("Column", "Right")
                        .s("read_type", "standard"),
                );
            }
        }
    }
    rows
}

impl Build {
    pub(crate) fn install_sensors_tab(&mut self) {
        self.rows.retain(|timing| {
            let key = (timing.name().unwrap_or_default(), timing.tab().unwrap_or_default());
            !SUPERSEDED_SENSOR_ROWS.iter().any(|(name, tab)| (*name, *tab) == key)
        });

        let platform = self.platform;
        let chip_name = board_sensor_chip_name();
        let mut absent = absent_sensor_rows(platform, is_arrow_lake_platform(), Some(&get_board_manufacturer()));
        if chip_name.as_deref().unwrap_or("").to_uppercase() == "NCT6798D" {
            // This chip exposes the 1.040 V VTT input shown by HWiNFO. Other
            // LGA1700 board profiles keep the platform fallback that omits it.
            absent.retain(|name| *name != "VTT");
        }

        let live_rows = sensor_rows_for_chip(chip_name.as_deref(), platform);
        self.rows.extend(voltage_snapshot_rows(platform, &absent, &live_rows, None));

        for row in live_rows {
            if absent.contains(&row.name) {
                continue;
            }
            let label = sensor_row_label(platform, row.name);
            // Keep the declared name as the lookup key.  LGA1700 displays
            // "CPU Temp" as HWiNFO's shorter "CPU", but making that display
            // label the key collides with the processor identity row and lets
            // Summary show a temperature where the CPU model belongs.
            let mut timing = T::new()
                .s("name", row.name)
                .with("value", V::Text(row.getter.clone()))
                .s("Category", row.category)
                .s("Tab", SENSOR_TAB)
                .s("Column", row.column)
                .s("read_type", "standard")
                .with("live", V::Bool(true));
            if row.category == "Fans" {
                timing = timing.with("hide_when_blank", V::Bool(true));
            }
            if label != row.name {
                timing.set_str("display_name", &label);
            }
            self.rows.push(timing);
            if row.name == CORE_EFFECTIVE_CLOCK_ROW {
                self.rows.extend(per_core_clock_rows(row.category, row.column));
            }
        }
    }
}
