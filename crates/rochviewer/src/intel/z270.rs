//! Read-only DDR4 timings on Z270 with a Skylake or Kaby Lake desktop host bridge.
//!
//! Register locations come from Intel's 6th and 7th Generation S Platform
//! datasheets, Volume 2 (332688 and 335196), sections 3.12 and 7.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod rcomp;
mod read_vref;
mod slew;
mod write_vref;
mod retained_mr6;
mod rank_command;

use crate::display_values::{EM_DASH, NOT_AVAILABLE};
use crate::gpu::nvidia_gpu::{NvidiaAdapter, graphics_adapters, pcie_link_text};
use crate::hardware::read::{ALL_ONES_DWORD, FieldRead, ReadSpec, read_dword, read_physical_memory_int};
use crate::intel::intel_pch_smbus::{SMBUS_BUS, SMBUS_CLASS_CODE, SMBUS_DEVICE};
use crate::intel::intel_rapl::{self, RaplUnits, read_units_at, validate_power};
use crate::intel::intel_timings::formulas::{
    DDR4_MR_CAS_LATENCY, DDR4_MR_CWL, DDR4_MR_LP_ASR, DDR4_MR_SWITCH, DDR4_MR_WR_RTP, DDR4_RTT_WR_LIVE_FORMULA, Table,
};
use crate::intel::intel_timings::{identity, sensors};
use crate::intel::intel_timings::formulas::{DDR4_RON_LIVE_FORMULA, DDR4_RTT_NOM_PARK_FORMULA};
use crate::intel::intel_timings::registers::{DDR4_ADVANCED_MODE_REGISTER_FIELDS, DDR4_MISC_MODE_REGISTER_FIELDS, DDR4_TCCD_L};
use crate::memory::ddr4_tsod;
use crate::memory::dimm_inventory::{DimmModule, read_modules, shared_value};
use crate::memory::spd_profiles::{SpdRecord, SpdValue, read_spd_modules, verified_spd_slots};
use crate::platform_profiles::Platform;
use crate::row::{Extra, Formula, Row, Side, Value};
use crate::system_identity::{
    PCI_EXPRESS_CAPABILITY, PCIE_ROOT_PORT, PciLocation, find_display_path_at,
    pci_capability, pci_config_dword, pci_extended_capability, pcie_link, resizable_bar_sizes,
};
use crate::wmi_util::static_class;

const KABY_LAKE_HOSTS: [u32; 2] = [0x590f_8086, 0x591f_8086];
const SKYLAKE_HOSTS: [u32; 2] = [0x190f_8086, 0x191f_8086];
const Z270_LPC: u32 = 0xa2c5_8086;
const PCH_SMBUS_ID: u32 = 0xa2a3_8086;
const PCH_THERMAL_ID: u32 = 0xa2b1_8086;
const DEVICE_ENABLE: u32 = 0x54;
const INTEGRATED_GRAPHICS_ENABLE: u32 = 1 << 4;
const INTEGRATED_GRAPHICS: &str = "Integrated Graphics";
const CAPID0_A: u32 = 0xe4;
const CAPID0_B: u32 = 0xe8;
const CAPID0_C: u32 = 0xec;
const CAPID_MEMORY_OC: u32 = 1 << 3;
const CAPID_ECC_DISABLED: u32 = 1 << 25;
const MCHBAR_MASK: u64 = ((1 << 39) - 1) & !((1 << 15) - 1);
const DMIBAR_MASK: u64 = ((1 << 39) - 1) & !0xfff;
const MIB: u64 = 1 << 20;
const FOUR_GIB: u64 = 1 << 32;
const DRAM_ADDRESS_MASK: u64 = (1 << 39) - MIB;
const DMI_LINK_CONTROL: u64 = 0x88;
const DMI_LINK_STATUS: u64 = 0x8a;
const DMI_LINK_CONTROL_2: u64 = 0x98;
const DMI_LINK_STATUS_2: u64 = 0x9a;
const DMI_LINK_TRAINING: u16 = 1 << 11;
const DMI_RATES: [&str; 3] = ["2.5", "5.0", "8.0"];
const DMI_CORRECTABLE_FLAGS: &[(u32, &str)] = &[
    (0, "Receiver error"),
    (6, "Bad TLP"),
    (7, "Bad DLLP"),
    (8, "Replay rollover"),
    (12, "Replay timeout"),
    (13, "Advisory non-fatal"),
];
const DMI_UNCORRECTABLE_FLAGS: &[(u32, &str)] = &[
    (4, "Data link protocol"),
    (12, "Poisoned TLP"),
    (14, "Completion timeout"),
    (16, "Unexpected completion"),
    (17, "Receiver overflow"),
    (18, "Malformed TLP"),
    (20, "Unsupported request"),
];
const PCI_POWER_MANAGEMENT_CAPABILITY: u32 = 1;
const PCIE_AER_CAPABILITY: u32 = 1;
const PCIE_LTR_CAPABILITY: u32 = 0x18;
const PCIE_SECONDARY_CAPABILITY: u32 = 0x19;
const PCIE_L1_SUBSTATES_CAPABILITY: u32 = 0x1e;
const PCIE_ASPM_MODES: [&str; 4] = ["Disabled", "L0s", "L1", "L0s and L1"];
const PEG_AER_OFFSET: u32 = 0x1c0;
// The PCIe AER registers share several flags with the DMI status registers
// but have additional standard error types and independent status bits.
const PCIE_CORRECTABLE_FLAGS: &[(u32, &str)] = &[
    (0, "Receiver"), (6, "Bad TLP"), (7, "Bad DLLP"),
    (8, "Rollover"), (12, "Timeout"), (13, "Advisory"),
    (14, "Internal"), (15, "Log overflow"),
];
const PCIE_UNCORRECTABLE_FLAGS: &[(u32, &str)] = &[
    (4, "Data link"), (5, "Surprise down"), (12, "Poisoned TLP"),
    (13, "Flow control"), (14, "Completion timeout"), (15, "Completer abort"),
    (16, "Unexpected completion"), (17, "Receiver overflow"), (18, "Malformed TLP"),
    (19, "ECRC"), (20, "Unsupported request"), (21, "ACS violation"),
    (22, "Internal"), (23, "MC blocked"), (24, "Atomic blocked"), (25, "TLP prefix blocked"),
];
const CHANNEL_STRIDE: u64 = 0x400;
const DDR_IO_CHANNEL_STRIDE: u64 = 0x100;
const DDR_IO_BYTE_STRIDE: u64 = 0x200;
const DDR_IO_RX_PER_BIT: u64 = 0x10;
const DDR_IO_TX_TRAIN: u64 = 0x20;
const DDR_IO_TX_PER_BIT: u64 = 0x30;
const DDR_IO_RX_VREF_PER_BIT: u64 = 0x50;
const DDR_IO_DATA_OFFSET_COMP: u64 = 0x68;
const DDR_IO_DATA_CONTROL_1: u64 = 0x6c;
const DDR_IO_DATA_CONTROL_2: u64 = 0x70;
const DDR_IO_DATA_VSSHI: u64 = 0x78;
const DDR_IO_DATA_CONTROL_0: u64 = 0x80;
const DDR_IO_VREF_ADJUST: u64 = 0x84;
const DDR_IO_MISC_CONTROL: u64 = 0x2008;
const DDR_IO_DQ_DRIVE_COMP: u64 = 0x3a00;
const DDR_IO_COMMAND_COMP: u64 = 0x3a08;
const DDR_IO_CONTROL_COMP: u64 = 0x3a0c;
const DDR_IO_CLOCK_COMP: u64 = 0x3a10;
const COMMAND_DRIVE_SHIFTS: [u32; 2] = [12, 18];
const DQ_DRIVE_SHIFTS: [u32; 2] = [0, 9];
const DQ_ODT_SHIFTS: [u32; 2] = [0, 26];
const CONTROL_DRIVE_SHIFTS: [u32; 2] = [12, 18];
const CLOCK_DRIVE_SHIFTS: [u32; 2] = [11, 17];
const DDR_IO_DQ_ODT_COMP: u64 = 0x3a04;
const DDR_IO_COMP_VREF_CONTROL: u64 = 0x3a14;
const VSSHI_COMP: u64 = 0x3a1c;
const VSSHI_CONTROL: u64 = 0x3a24;
const DATA_CLOCK_BUFFER_COMP: u64 = 0x3a28;
const DDR_IO_TX_DESKEW_DISABLED: u32 = 1 << 29;
const DDR_IO_RX_DESKEW_DISABLED: u32 = 1 << 30;
const DDR_IO_DQ_SLEW_BYPASSED: u32 = 1 << 31;
const DDR4_DATA_BYTES: usize = 8;
const PRECHARGE: u64 = 0x4000;
const ACTIVATE: u64 = 0x4004;
const POWER_DOWN: u64 = 0x4008;
const READ_TO_READ: u64 = 0x400c;
const READ_TO_WRITE: u64 = 0x4010;
const WRITE_TO_READ: u64 = 0x4014;
const WRITE_TO_WRITE: u64 = 0x4018;
const SCHEDULER: u64 = 0x401c;
const ROUND_TRIP_LATENCY: u64 = 0x4020;
const IO_LATENCY: u64 = 0x4024;
const SCHEDULER_CONTROL: u64 = 0x4028;
const PAGE_CLOSE_IDLE_TIMER: u64 = 0x403c;
const POWER_DOWN_CONFIG: u64 = 0x4040;
const ECC_ERROR_LOG: u64 = 0x4048;
const ODT_TIMING: u64 = 0x4070;
const ODT_PIN_MATRIX: u64 = 0x4080;
const DDR4_MPR_RANK_TEMPERATURE: u64 = 0x4228;
const REFRESH_POLICY: u64 = 0x4238;
const REFRESH_TIMING: u64 = 0x423c;
const SELF_REFRESH_TIMING: u64 = 0x4240;
const REFRESH_STAGGER: u64 = 0x4244;
const ZQ_CALIBRATION: u64 = 0x4248;
const DDR4_MR2_SHADOW: u64 = 0x424c;
const RANK_OCCUPANCY: u64 = 0x4254;
const DIMM_IDLE_ENERGY: u64 = 0x4260;
const DIMM_POWER_DOWN_ENERGY: u64 = 0x4264;
const DIMM_ACTIVATE_ENERGY: u64 = 0x4268;
const DIMM_READ_ENERGY: u64 = 0x426c;
const DIMM_WRITE_ENERGY: u64 = 0x4270;
const WRITE_ADDITIONAL_DELAY: u64 = 0x4278;
const INTER_CHANNEL: u64 = 0x5000;
const INTRA_CHANNEL: [u64; 2] = [0x5004, 0x5008];
const DIMM_DECODE: [u64; 2] = [0x500c, 0x5010];
const CHANNEL_HASH: u64 = 0x5024;
const CONTROLLER_INIT_STATE: u64 = 0x5030;
const SELF_REFRESH_CONFIG: u64 = 0x5060;
const KABY_LAKE_SELF_REFRESH_STATUS: u64 = 0x5074;
const DDR_RCOMP_STATUS: u64 = 0x5084;
const MRC_REVISION: u64 = 0x5034;
const MEMORY_CONTROLLER_LOCK: u64 = 0x50fc;
const DIMM_SIZE_MASK: u32 = 0x3f;
const DDR_THERMAL_CONTROL: u64 = 0x5880;
const DDR_ENERGY_SCALE: u64 = 0x5884;
const DDR_RAPL_FLOOR: u64 = 0x5888;
const DDR_DIMM_THERMAL_STATUS: u64 = 0x588c;
const DDR_THERMAL_INTERRUPTS: u64 = 0x58a0;
const CPU_COOLING_MARGIN: u64 = 0x58a8;
const DIMM_PCU_TEMPERATURE: [u64; 2] = [0x58b0, 0x58b4];
const DIMM_THROTTLE_DURATION: [u64; 2] = [0x58c0, 0x58c8];
const DIMM_WARM_BUDGET: u64 = 0x58d0;
const DIMM_HOT_BUDGET: u64 = 0x58d8;
const DRAM_POWER_LIMIT_1: u64 = 0x58e0;
const DRAM_POWER_LIMIT_2: u64 = 0x58e4;
const DRAM_ENERGY_STATUS: u64 = 0x58e8;
const DRAM_RAPL_PERFORMANCE: u64 = 0x58ec;
const PACKAGE_RAPL_PERFORMANCE: u64 = 0x58f0;
const IA_PERFORMANCE_LIMIT: u64 = 0x58fc;
const SA_PERFORMANCE_STATUS: u64 = 0x5918;
const PACKAGE_POWER_SKU: u64 = 0x5930;
const PACKAGE_POWER_LIMIT_1: u64 = 0x59a0;
const PACKAGE_POWER_LIMIT_2: u64 = 0x59a4;
const POWER_LIMIT_ENABLE: u32 = 1 << 15;
const BIOS_RESET_COMPLETION: u64 = 0x5da8;
const MC_BIOS_REQUEST: u64 = 0x5e00;
const MC_BIOS_DATA: u64 = 0x5e04;
#[cfg(target_arch = "x86_64")]
const CRYSTAL_HZ: u32 = 24_000_000;
const PACKAGE_THERMAL_INTERRUPT: u64 = 0x5820;
const PACKAGE_THERMAL_STATUS: u64 = 0x6200;
const DDR_THERMAL_STATUS: u64 = 0x6204;
const DDR_THERMAL_INPUTS: u32 = 0x13;
const DDR4_TEMPERATURE_CONTROLLED_REFRESH: u32 = 1 << 8;
const DDR_THERMAL_EVENTS: [(u32, &str); 5] = [
    (0, "Warm"), (2, "Hot"), (4, "2× Refresh"), (8, "Threshold 1"), (10, "Threshold 2"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Qclk {
    ratio: u32,
    reference_100mhz: bool,
}

impl Qclk {
    fn from_status(status: u32) -> Option<Self> {
        // Intel 332688 and 335196, System Agent Performance Status.
        let ratio = status & 0x7f;
        (status != ALL_ONES_DWORD && ratio != 0).then_some(Self {
            ratio,
            reference_100mhz: status & (1 << 7) != 0,
        })
    }

    fn reference_mhz(self) -> f64 {
        if self.reference_100mhz { 100.0 } else { 400.0 / 3.0 }
    }

    fn mhz(self) -> f64 {
        let ratio = f64::from(self.ratio);
        if self.reference_100mhz { ratio * 100.0 } else { ratio * 400.0 / 3.0 }
    }

    fn dram_ratio(self) -> f64 {
        // DCLK runs at half QCLK. An odd QCLK ratio gives a half-step DCLK multiplier.
        f64::from(self.ratio) / 2.0
    }

    fn reference_ratio(self) -> &'static str {
        if self.reference_100mhz { "100:100" } else { "100:133" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum MemoryClock {
    SystemAgent(Qclk),
    Mrc(u32),
    Smbios(u32),
}

impl MemoryClock {
    fn mts(self) -> f64 {
        match self {
            Self::SystemAgent(qclk) => qclk.mhz(),
            Self::Mrc(ratio) => f64::from(ratio) * 800.0 / 3.0,
            Self::Smbios(rate) => f64::from(rate),
        }
    }

    // Divide the exact reference period by the multiplier. Inverting an
    // already rounded 2133⅓ MT/s puts 0.9375 ns just below the rounding tie.
    fn tck_ns(self) -> f64 {
        match self {
            Self::SystemAgent(q) => (if q.reference_100mhz { 20.0 } else { 15.0 }) / f64::from(q.ratio),
            Self::Mrc(ratio) => 7.5 / f64::from(ratio),
            Self::Smbios(rate) => 2000.0 / f64::from(rate),
        }
    }

    fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::SystemAgent(_) => ("Controller DDR rate", "Controller MCLK"),
            Self::Mrc(_) => ("MRC DDR rate", "MRC MCLK"),
            Self::Smbios(_) => ("Configured DDR rate", "Configured MCLK"),
        }
    }
}

fn legacy_mrc_clock(raw: u32) -> Option<MemoryClock> {
    // Fuchsia's MemoryControllerBiosDataSkylake describes the MRC-latched
    // multiplier on Skylake and Kaby Lake. For this documented encoding,
    // DCLK is ratio × 133⅓ MHz and the DDR rate is twice DCLK.
    (3..=15).contains(&raw).then_some(MemoryClock::Mrc(raw))
}

fn memory_clock(qclk: Option<Qclk>, bios_data: Option<u32>, firmware_rate: Option<u32>) -> Option<MemoryClock> {
    let mrc = bios_data.and_then(legacy_mrc_clock);
    // The ratios use nominal reference clocks. If memory was configured with
    // a different base clock, prefer a matching source or the configured rate.
    [qclk.map(MemoryClock::SystemAgent), mrc].into_iter().flatten()
        .find(|clock| firmware_rate.is_none_or(|rate| (clock.mts() - f64::from(rate)).abs() <= 1.0))
        .or_else(|| firmware_rate.map(MemoryClock::Smbios))
}

// Summary takes its clock labels from System Info. Never combine a fallback
// rate with the multiplier of a different, rejected source.
fn memory_ratio_rows(clock: Option<MemoryClock>) -> Vec<Row> {
    let info = |name| Row::new(name, "Clocks", "System Info", "Right");
    match clock {
        Some(MemoryClock::SystemAgent(q)) => vec![
            info("QCLK").with_value(format!("{:.1} MHz", q.mhz())),
            info("QCLK Ratio").with_value(format!("{} ×", q.ratio)),
            info("QCLK Reference").with_value(format!("{:.1} MHz", q.reference_mhz())),
            info("DRAM Ratio").with_display_name("DRAM Clock Ratio").with_value(format!("{} ×", q.dram_ratio())),
            info("DRAM Reference Ratio").with_value(q.reference_ratio()),
        ],
        Some(MemoryClock::Mrc(ratio)) => vec![
            info("MRC Multiplier").with_value(format!("{ratio} ×")),
            info("MRC Reference").with_value("133.3 MHz"),
        ],
        _ => Vec::new(),
    }
}

fn memory_request_rows(base: u64) -> [Row; 3] {
    let row = |name| Row::new(name, "Memory Clock Setup", "System Info", "Right");
    let mrc_clock = move |offset| legacy_mrc_clock(populated_register(base, offset)?);
    let rate_text = |clock: MemoryClock| format!("{:.0} MT/s", clock.mts());
    [
        row("BIOS Requested DDR Rate")
            .with_lazy(move || mrc_clock(MC_BIOS_REQUEST).map(rate_text))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
        row("MRC Latched DDR Rate")
            .with_lazy(move || mrc_clock(MC_BIOS_DATA).map(rate_text))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
        row("Controller vs. MRC DDR Rate")
            .with_lazy(move || {
                let latched = mrc_clock(MC_BIOS_DATA)?.mts();
                let current = Qclk::from_status(populated_register(base, SA_PERFORMANCE_STATUS)?)?.mhz();
                Some(if (latched - current).abs() <= 1.0 { "Match" } else { "Differs" }.into())
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
    ]
}

#[cfg(any(windows, test))]
fn read_dll_bandwidth(
    base: u64,
    mut read: impl FnMut(u64) -> Option<u32>,
    query: impl FnOnce(u64, u32) -> Option<()>,
) -> Option<[u32; 4]> {
    const BUSY: u32 = 1 << 31;
    const READ_DLL_BANDWIDTH: u32 = 0x29;
    let interface = base + 0x5da4;
    let data = base + 0x5da0;
    if read(interface)? & BUSY != 0 {
        return None;
    }
    // The STRIX Z270E MRC uses the power-control mailbox to read the
    // bandwidth codes. This command uses only the interface register.
    query(interface, BUSY | READ_DLL_BANDWIDTH)?;
    let start = Instant::now();
    let status = loop {
        let status = read(interface)?;
        if status == ALL_ONES_DWORD || start.elapsed() >= Duration::from_millis(20) {
            return None;
        }
        if status & BUSY == 0 {
            break status;
        }
        std::hint::spin_loop();
    };
    if status != 0 {
        return None;
    }
    let reply = read(data)?;
    if reply == ALL_ONES_DWORD || read(interface) != Some(0)
        || read(data) != Some(reply) || read(interface) != Some(0)
    {
        return None;
    }
    Some([0, 3, 6, 9].map(|shift| (reply >> shift) & 7))
}

#[cfg(any(windows, test))]
fn dll_bandwidth_rows(codes: [u32; 4], clock: Option<MemoryClock>) -> Vec<Row> {
    let row = |name, label, code: u32| {
        Row::new(name, "DLL Bandwidth", "IMC", "Right")
            .with_display_name(label)
            .with_value(code.to_string())
    };
    let rate = clock.filter(|clock| !matches!(clock, MemoryClock::Smbios(_)))
        .map(|clock| clock.mts().round() as u32);
    let active = match rate {
        Some(1067) => Some(0),
        Some(1333) => Some(1),
        Some(1600) => Some(2),
        Some(1867..) => Some(3),
        _ => None,
    };
    let mut rows = Vec::new();
    if let Some(bucket) = active {
        rows.push(row("DLL BWSEL", "DLL Bandwidth (current rate)", codes[bucket]));
    }
    rows.extend([
        row("DLL Bandwidth 1067 MT/s", "DDR4-1067", codes[0]),
        row("DLL Bandwidth 1333 MT/s", "DDR4-1333", codes[1]),
        row("DLL Bandwidth 1600 MT/s", "DDR4-1600", codes[2]),
        row("DLL Bandwidth 1867+ MT/s", "DDR4-1867 and up", codes[3]),
    ]);
    rows
}

#[cfg(windows)]
fn query_dll_bandwidth(base: u64) -> Option<[u32; 4]> {
    static PCU_MAILBOX: Mutex<()> = Mutex::new(());
    let _guard = PCU_MAILBOX.try_lock().ok()?;
    let hardware = crate::hardware::hw();
    read_dll_bandwidth(base, read_dword, |address, command| {
        hardware.set_phys_long(address, command).ok()
    })
}

fn sa_ratio(base: u64, shift: u32) -> Option<u32> {
    let ratio = (populated_register(base, SA_PERFORMANCE_STATUS)? >> shift) & 0xff;
    (ratio != 0).then_some(ratio)
}

fn sa_clock_text(base: u64, shift: u32, reference_mhz: u32) -> Option<String> {
    sa_ratio(base, shift).map(|ratio| format!("{} MHz", ratio * reference_mhz))
}

#[cfg(target_arch = "x86_64")]
fn cpu_frequency_rows(base: u32, maximum: u32, reference: u32) -> Vec<Row> {
    // CPUID.16H reports nominal MHz. Its bus reference is independent of
    // both the 100/133 MHz DRAM reference selection and any BCLK overclock.
    let mut rows = Vec::new();
    let reference = u16::try_from(reference).ok().filter(|&mhz| mhz != 0);
    for (name, ratio_name, raw) in [
        ("CPU Base Frequency", "CPU Base Ratio", base),
        ("CPU Max Frequency", "CPU Max Ratio", maximum),
    ] {
        if let Some(mhz) = u16::try_from(raw).ok().filter(|&mhz| mhz != 0) {
            rows.push(Row::new(name, "Processor", "System Info", "Left")
                .with_value(format!("{mhz} MHz")));
            if let Some(reference) = reference {
                let ratio = f64::from(mhz) / f64::from(reference);
                rows.push(Row::new(ratio_name, "Processor", "System Info", "Left")
                    .with_value(format!("{ratio:.1} ×")));
            }
        }
    }
    if let Some(reference) = reference {
        let sampled_ratio = move || {
            let clock = crate::intel::intel_timings::registers::core_clock_mhz()?;
            Some(format!("{:.1} ×", clock / f64::from(reference)))
        };
        rows.push(Row::new("BCLK", "Clocks", "System Info", "Right")
            .with_display_name("Nominal Bus Clock")
            .with_value(format!("{reference} MHz")));
        rows.push(Row::new("Core Ratio", "Clocks", "System Info", "Right")
            .with_display_name("Core Ratio (sampled)")
            .with_lazy(sampled_ratio)
            .live());
        rows.push(Row::new("Nominal Bus Clock", "Clocks", sensors::SENSOR_TAB, "Left")
            .with_value(format!("{reference} MHz")));
        rows.push(Row::new("Sampled Core Ratio", "Clocks", sensors::SENSOR_TAB, "Left")
            .with_lazy(sampled_ratio)
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live());
    }
    rows
}

fn cpu_clock_policy_rows(base: u64) -> Vec<Row> {
    // Intel 332688/335196, configurable TDP and turbo activation registers.
    let row = |name| Row::new(name, "CPU Clock Policy", "System Info", "Left");
    let lock = |raw| if raw & (1u32 << 31) != 0 { "Locked" } else { "Unlocked" };
    let mut rows = Vec::new();
    if let Some(nominal) = populated_register(base, 0x5f3c).filter(|value| (1..=0xff).contains(value))
        && let Some(control) = populated_register(base, 0x5f50).filter(|&raw| raw & !0x8000_0003 == 0)
    {
        let profile = match control & 3 {
            0 => Some(format!("Nominal ({nominal} ×)")),
            level @ (1 | 2) => {
                let register = 0x5f40 + u64::from(level - 1) * 8;
                populated_register(base, register).and_then(|raw| {
                    let ratio = (raw >> 16) & 0xff;
                    (ratio != 0).then(|| format!("Level {level} ({ratio} ×)"))
                })
            }
            _ => None,
        };
        if let Some(profile) = profile {
            rows.push(row("Configurable TDP Profile").with_value(profile));
            rows.push(row("Configurable TDP Lock").with_value(lock(control)));
        }
    }
    if let Some(turbo) = populated_register(base, 0x5f54).filter(|&raw| raw & !0x8000_00ff == 0) {
        let ratio = turbo & 0xff;
        rows.push(row("Turbo Activation Ratio (MMIO)")
            .with_value(if ratio == 0 { "Unset".into() } else { format!("{ratio} ×") }));
        rows.push(row("Turbo Activation Ratio Lock (MMIO)").with_value(lock(turbo)));
    }
    rows
}

fn core_layout_rows(model: &str, cores: usize, smt: usize) -> Vec<Row> {
    if !matches!(model, "Skylake" | "Kaby Lake") || cores == 0 || smt > cores { return Vec::new() }
    let layout = match smt {
        0 => "1 thread per core".into(),
        n if n == cores => "2 threads per core".into(),
        n => format!("{} single-threaded, {n} dual-threaded", cores - n),
    };
    let row = |name| Row::new(name, "Processor", "System Info", "Left");
    vec![
        row("Core Types").with_value(format!("{cores} × {model}"))
            .with_extra("advanced_details", Extra::Str("Enabled physical cores reported by the OS on this non-hybrid desktop processor.".into())),
        row("Thread Layout").with_value(layout)
            .with_extra("advanced_details", Extra::Str("Logical processors visible per core. A single thread does not distinguish disabled SMT from hardware without SMT.".into())),
    ]
}

#[cfg(target_arch = "x86_64")]
fn cpu_cache_rows(eax: u32, ebx: u32, ecx: u32, edx: u32) -> Option<[Row; 2]> {
    // CPUID.04H encodes one cache's size and associativity.
    let level = (eax >> 5) & 7;
    let name = match (level, eax & 0x1f) {
        (1, 1) => "L1 Data",
        (1, 2) => "L1 Instruction",
        (1, 3) => "L1 Unified",
        (2, 3) => "L2",
        (3, 3) => "L3",
        _ => return None,
    };
    let line = u64::from((ebx & 0xfff) + 1);
    let partitions = u64::from(((ebx >> 12) & 0x3ff) + 1);
    let ways = u64::from((ebx >> 22) + 1);
    let sets = u64::from(ecx) + 1;
    let bytes = (line * partitions * ways).checked_mul(sets)?;
    let capacity = if bytes.is_multiple_of(1 << 20) {
        format!("{} MiB", bytes >> 20)
    } else if bytes.is_multiple_of(1 << 10) {
        format!("{} KiB", bytes >> 10)
    } else {
        format!("{bytes} bytes")
    };
    let scope = if level < 3 { "per core" } else { "shared" };
    let indexing = if edx & 4 == 0 { "Direct" } else { "Complex" };
    let inclusion = if edx & 2 == 0 { "Non-inclusive" } else { "Inclusive" };
    Some([
        Row::new(name, "CPU Cache", "System Info", "Left")
            .with_display_name(format!("{name} ({scope})"))
            .with_value(format!("{capacity}, {ways}-way")),
        Row::new(format!("{name} Geometry"), "CPU Cache Geometry", "System Info", "Left")
            .with_display_name(format!("{name} line / sets"))
            .with_value(format!("{line} B / {sets}"))
            .with_extra("advanced_details", Extra::Str(format!(
                "CPUID.04H. {sets} sets × {ways} ways × {partitions} partitions × {line} bytes per line. {indexing} indexing. {inclusion} of lower cache levels."
            ))),
    ])
}

#[cfg(target_arch = "x86_64")]
fn cpu_timebase_rows(denominator: u32, numerator: u32, crystal_hz: u32) -> Vec<Row> {
    use crate::intel::intel_timings::registers::mhz;

    // CPUID.15H sometimes omits ECX on these desktop processors. The
    // Linux Skylake/Kaby Lake TSC calibration uses the 24 MHz crystal.
    let crystal_hz = if crystal_hz == 0 { CRYSTAL_HZ } else { crystal_hz };
    let crystal_mhz = f64::from(crystal_hz) / 1_000_000.0;
    let clock = |name, value| Row::new(name, "Clocks", "System Info", "Right")
        .with_value(mhz(value, 3));
    let mut rows = vec![clock("Core Crystal Clock", crystal_mhz)];
    if numerator != 0 && denominator != 0 {
        let tsc_mhz = crystal_mhz * f64::from(numerator) / f64::from(denominator);
        rows.push(clock("Nominal TSC Frequency", tsc_mhz));
    }
    rows
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn cpu_identification_rows(crystal_hz: Option<u32>) -> Vec<Row> {
    use std::arch::x86_64::{__cpuid, __cpuid_count};

    let limit = __cpuid(0).eax;
    let mut rows = Vec::new();
    if limit >= 0x16 {
        let leaf = __cpuid(0x16);
        rows.extend(cpu_frequency_rows(leaf.eax, leaf.ebx, leaf.ecx));
    }
    if limit >= 0x15 {
        let leaf = __cpuid(0x15);
        if let Some(crystal_hz) = Some(leaf.ecx).filter(|&hz| hz != 0).or(crystal_hz) {
            rows.extend(cpu_timebase_rows(leaf.eax, leaf.ebx, crystal_hz));
        }
    }
    if limit >= 4 {
        for index in 0..8 {
            let cache = __cpuid_count(4, index);
            if cache.eax & 0x1f == 0 {
                break;
            }
            if let Some(pair) = cpu_cache_rows(cache.eax, cache.ebx, cache.ecx, cache.edx) {
                rows.extend(pair);
            }
        }
    }
    rows
}

#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn cpu_identification_rows(_crystal_hz: Option<u32>) -> Vec<Row> {
    Vec::new()
}

fn mchbar(read_config: impl Fn(u8, u32) -> Option<u32>) -> Option<(u64, &'static str)> {
    let host_id = read_config(0, 0)?;
    let code_name = if KABY_LAKE_HOSTS.contains(&host_id) {
        "Kaby Lake"
    } else if SKYLAKE_HOSTS.contains(&host_id) {
        "Skylake"
    } else {
        return None;
    };
    if read_config(31, 0)? != Z270_LPC {
        return None;
    }
    let lower = u64::from(read_config(0, 0x48)?);
    let upper = u64::from(read_config(0, 0x4c)?);
    let bar = (upper << 32) | lower;
    let base = bar & MCHBAR_MASK;
    // A disabled, unassigned, or malformed BAR must never turn into a read.
    (bar & 1 != 0 && bar & !(MCHBAR_MASK | 1) == 0 && base != 0).then_some((base, code_name))
}

fn system_bridge() -> Option<(u64, &'static str)> {
    mchbar(|device, offset| pci_config_dword(device, 0, offset, 0))
}

fn smbus_policy_rows(read_config: impl Fn(u32) -> Option<u32>) -> Option<[Row; 3]> {
    if read_config(0)? != PCH_SMBUS_ID || read_config(0x08)? >> 16 != SMBUS_CLASS_CODE {
        return None;
    }
    // Intel 335193 §7.1.16. This read checks host policy without accessing the bus.
    let config = read_config(0x40).filter(|value| *value as u8 != u8::MAX)?;
    let row = |name| Row::new(name, "SMBus", "System Info", "Left");
    let state = |mask: u32| if config & mask == mask { "Enabled" } else { "Disabled" };
    Some([
        row("SMBus Host Interface").with_value(state(1)),
        row("SMBus Host Event Routing").with_value(if config & 2 != 0 { "SMI" } else { "PCI interrupt" }),
        row("SMBus SPD Write Protection").with_value(state(1 << 4)),
    ])
}

fn dmi_base(read_config: impl Fn(u32) -> Option<u32>) -> Option<u64> {
    // Intel 332688 and 335196 §3.18. Called after identifying the host and PCH.
    let low = u64::from(read_config(0x68)?);
    let high = u64::from(read_config(0x6c)?);
    let bar = (high << 32) | low;
    let base = bar & DMIBAR_MASK;
    (bar & 1 != 0 && bar & !(DMIBAR_MASK | 1) == 0 && base != 0).then_some(base)
}

#[derive(Clone, Copy)]
struct DmiLink {
    generation: u32,
    width: u32,
}

impl DmiLink {
    // DMILCAP and DMILSTS share the speed and width encoding, §6.21–6.23.
    fn decode(register: u32) -> Option<Self> {
        let generation = register & 0xf;
        let width = (register >> 4) & 0x3f;
        (matches!(generation, 1..=3) && matches!(width, 1 | 2 | 4))
            .then_some(Self { generation, width })
    }

    fn negotiated(status: u16, capability: Self) -> Option<Self> {
        if status & DMI_LINK_TRAINING != 0 {
            return None;
        }
        let link = Self::decode(u32::from(status))?;
        (link.generation <= capability.generation && link.width <= capability.width).then_some(link)
    }

    fn text(self) -> String {
        let rate = DMI_RATES[(self.generation - 1) as usize];
        format!("DMI {}.0 x{} ({rate} GT/s)", self.generation, self.width)
    }
}

fn dmi_read_word(base: u64, offset: u64) -> Option<u16> {
    let value = read_physical_memory_int(base + offset, 2)? as u16;
    (value != u16::MAX).then_some(value)
}

fn pcie_equalization(status: u32) -> &'static str {
    match (status & 0x20 != 0, status & 0x1e) {
        (true, _) => "Requested",
        (false, 0x1e) => "Complete (phases 1–3 passed)",
        (false, bits) if bits & 2 != 0 => "Complete",
        _ => "No completion reported",
    }
}

fn dmi_rows(base: u64, capability: DmiLink) -> [Row; 9] {
    // Intel 332688 and 335196 §6.22–6.30, host-side link status and settings.
    let info = |name| Row::new(name, "Motherboard", "System Info", "Left");
    let errors = |name, offset, flags: &'static [(u32, &'static str)]| {
        Row::new(name, "Chipset Link", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                // The hardware flags are sticky. Reading them leaves the
                // bits available to the system's error handler.
                let status = populated_register(base, offset)?;
                let events: Vec<_> = flags.iter()
                    .filter_map(|&(bit, label)| (status & (1 << bit) != 0).then_some(label))
                    .collect();
                Some(if events.is_empty() { "Clear".into() } else { events.join(", ") })
            })
            .live()
    };
    let status2 = move |generation| {
        let link = DmiLink::negotiated(dmi_read_word(base, DMI_LINK_STATUS)?, capability)?;
        if link.generation != generation {
            return None;
        }
        dmi_read_word(base, DMI_LINK_STATUS_2)
    };
    [
        info("DMI Link").with_lazy(move || {
            let status = dmi_read_word(base, DMI_LINK_STATUS)?;
            if status & DMI_LINK_TRAINING != 0 {
                return Some("Training".into());
            }
            DmiLink::negotiated(status, capability).map(DmiLink::text)
        }).live(),
        info("DMI Link Capability").with_value(capability.text()),
        info("DMI Target Speed").with_lazy(move || {
            let generation = u32::from(dmi_read_word(base, DMI_LINK_CONTROL_2)? & 0xf);
            if !(1..=capability.generation).contains(&generation) {
                return None;
            }
            let rate = DMI_RATES[(generation - 1) as usize];
            Some(format!("DMI {generation}.0 ({rate} GT/s)"))
        }),
        info("DMI Host ASPM").with_lazy(move || {
            let control = dmi_read_word(base, DMI_LINK_CONTROL)?;
            Some(PCIE_ASPM_MODES[(control & 3) as usize].into())
        }),
        info("DMI Automatic Speed Changes").with_lazy(move || {
            let control = dmi_read_word(base, DMI_LINK_CONTROL_2)?;
            Some(if control & (1 << 6) == 0 { "Allowed" } else { "Recovery only" }.into())
        }),
        info("DMI Equalization").with_lazy(move || {
            Some(pcie_equalization(u32::from(status2(3)?)).into())
        }).with_extra("hide_when_blank", Extra::Bool(true)).live(),
        info("DMI De-emphasis")
            .with_lazy(move || {
                let status = status2(2)?;
                Some(if status & 1 != 0 { "-3.5 dB" } else { "-6 dB" }.into())
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
        errors("DMI Correctable Errors", 0x1d0, DMI_CORRECTABLE_FLAGS),
        errors("DMI Uncorrectable Errors", 0x1c4, DMI_UNCORRECTABLE_FLAGS),
    ]
}

fn pch_thermal_base(read_config: impl Fn(u32) -> Option<u32>) -> Option<u64> {
    // Intel chipset datasheet 335193 §21.1: D20:F2, D0, memory decoding on.
    if read_config(0)? != PCH_THERMAL_ID || read_config(0x04)? & 2 == 0 || read_config(0x54)? & 3 != 0 {
        return None;
    }
    // TBAR is the OS-assigned, non-prefetchable 64-bit BAR. The low 12
    // bits encode the BAR type rather than an address.
    let low = read_config(0x10)?;
    if low & 0xfff != 4 {
        return None;
    }
    let high = read_config(0x14)?;
    let base = (u64::from(high) << 32) | u64::from(low & !0xfff);
    (high != ALL_ONES_DWORD && base != 0).then_some(base)
}

fn pch_temperature(base: u64, read: impl Fn(u64, usize) -> Option<u64>) -> Option<f64> {
    // §21.2: a disabled sensor can retain its last temperature. Check TSEL
    // and the live TSS state before reading the two-byte thermometer field.
    let enabled = read(base + 0x08, 1)?;
    let status = read(base + 0x06, 1)?;
    if enabled == 0xff || status == 0xff || enabled & 1 == 0 || status & 0x10 == 0 {
        return None;
    }
    let reading = read(base, 2)?;
    (1..=354).contains(&reading).then(|| reading as f64 / 2.0 - 50.0)
}

/// The 200-series PCH thermometer, which X299 boards carry as well.
pub(crate) fn pch_temperature_text(read_config: impl Fn(u32) -> Option<u32>) -> Option<String> {
    pch_temperature(pch_thermal_base(read_config)?, read_physical_memory_int).map(|value| format!("{value:.1} °C"))
}

fn pch_thermal_policy_rows(
    base: impl Fn() -> Option<u64> + Copy + Send + Sync + 'static,
    read: impl Fn(u64, usize) -> Option<u64> + Copy + Send + Sync + 'static,
) -> [Row; 8] {
    // Intel PCH datasheet 335193, §§21.2.2–21.2.13. Keep programmed
    // thresholds separate from event flags and from the live temperature.
    let sample = move |offset, width| {
        let raw = read(base()? + offset, width)?;
        let all_ones = u64::MAX >> (64 - 8 * width);
        (raw < all_ones).then_some(raw)
    };
    let row = |name| Row::new(name, "PCH Thermal", sensors::SENSOR_TAB, "Right")
        .with_extra("hide_when_blank", Extra::Bool(true))
        .live();
    let flag = |name, offset, width, bit: u32, clear: &'static str, set: &'static str| row(name).with_lazy(move || {
        Some(if sample(offset, width)? & (1u64 << bit) != 0 { set } else { clear }.into())
    });
    let degrees = |code: u64| format!("{:.1} °C", code as f64 / 2.0 - 50.0);
    [
        row("PCH Thermal Sensor").with_lazy(move || {
            if sample(0x08, 1)? & 1 == 0 {
                return Some("Disabled".into());
            }
            let active = sample(0x06, 1)? & (1 << 4) != 0;
            Some(if active { "Active" } else { "Dynamic shutdown" }.into())
        }),
        flag("PCH SMBus Temperature Reporting", 0x0a, 1, 0, "Disabled", "Enabled"),
        flag("PCH Throttling Policy", 0x40, 4, 29, "Disabled", "Enabled"),
        row("PCH Throttle Boundaries").with_lazy(move || {
            let raw = sample(0x40, 4)?;
            if raw & (1 << 29) == 0 {
                return Some("Inactive".into());
            }
            let [t0, t1, t2] = [0, 10, 20].map(|shift| (raw >> shift) & 0x1ff);
            (t0 < t1 && t1 < t2).then(|| format!("T0 {} / T1 {} / T2 {}", degrees(t0), degrees(t1), degrees(t2)))
        }),
        flag("PCH Throttle Configuration Lock", 0x40, 4, 31, "Unlocked", "Locked"),
        row("PCH Critical Shutdown").with_lazy(move || {
            if sample(0x04, 1)? & 1 == 0 {
                return Some("Disabled".into());
            }
            let trip = sample(0x10, 2)? & 0x1ff;
            Some(if trip == 0x1ff { "Enabled (default trip code)".into() } else { format!("Enabled at {}", degrees(trip)) })
        }),
        row("PCH Hot Signal Threshold").with_lazy(move || {
            let raw = sample(0x60, 2)?;
            Some(if raw & (1 << 15) == 0 { "Disabled".into() } else { degrees(raw & 0x1ff) })
        }),
        row("PCH Pending Thermal Events").with_lazy(move || {
            let raw = sample(0x06, 1)? as u32;
            Some(limit_reason_text(raw, &[(2, "SMI"), (3, "GPE")]))
        }),
    ]
}

fn channel_capacity(dimms: u32) -> u32 {
    (dimms & DIMM_SIZE_MASK) + ((dimms >> 16) & DIMM_SIZE_MASK)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MemoryLayout {
    capacity: [u32; 2],
    populated_slots: usize,
}

impl MemoryLayout {
    fn interleaved(self) -> u32 {
        2 * self.capacity[0].min(self.capacity[1])
    }

    fn non_interleaved(self) -> u32 {
        self.capacity[0].abs_diff(self.capacity[1])
    }

    fn mode(self) -> &'static str {
        match (self.interleaved(), self.non_interleaved()) {
            (0, _) => "Single Channel",
            (_, 0) => "Dual Channel",
            _ => "Flex Mode",
        }
    }
}

fn memory_layout(base: u64, read: impl Fn(u64) -> Option<u32>) -> Option<MemoryLayout> {
    let get = |offset| read(base + offset).filter(|&word| word != ALL_ONES_DWORD);
    let inter_channel = get(INTER_CHANNEL)?;
    let [left, right] = DIMM_DECODE.map(get);
    let dimms = [left?, right?];
    let capacity = dimms.map(channel_capacity);
    let channel_l = ((inter_channel >> 4) & 1) as usize;
    let channel_s_size = (inter_channel >> 12) & 0x7f;
    // The inter-channel decoder and the individual DIMM sizes must agree.
    if inter_channel & 3 != 0 || capacity[channel_l] == 0
        || channel_s_size != capacity[1 - channel_l] || capacity[channel_l] < channel_s_size
    {
        return None;
    }
    let populated_slots = dimms.into_iter().flat_map(|word| [word, word >> 16])
        .filter(|word| word & DIMM_SIZE_MASK != 0)
        .count();
    Some(MemoryLayout { capacity, populated_slots })
}

fn channel_bases(base: u64, read: impl Fn(u64) -> Option<u32>) -> [Option<u64>; 2] {
    [0, 1].map(|channel| {
        let dimms = read(base + DIMM_DECODE[channel])?;
        if dimms == ALL_ONES_DWORD || channel_capacity(dimms) == 0 {
            return None;
        }
        let channel_base = base + channel as u64 * CHANNEL_STRIDE;
        // The scheduler's DRAM technology field is zero for DDR4.
        (read(channel_base + SCHEDULER)? & 0b11 == 0).then_some(channel_base)
    })
}

fn verified_memory_layout(base: u64, channels: [Option<u64>; 2]) -> Option<MemoryLayout> {
    memory_layout(base, read_dword).filter(|layout| {
        channels.into_iter().zip(layout.capacity).all(|(channel, gb)| channel.is_some() == (gb != 0))
    })
}

pub(crate) fn detect_ddr4() -> bool {
    system_bridge().is_some_and(|(base, _)| verified_memory_layout(base, channel_bases(base, read_dword)).is_some())
}

fn channel_row(
    name: &str,
    category: &str,
    tab: &str,
    column: &str,
    fields: [Option<FieldRead>; 2],
    formula: Formula,
) -> Row {
    let side = |field, label| {
        match field {
            Some(field) => Side::read(ReadSpec::Field(field)),
            None => Side::value(Value::text(NOT_AVAILABLE)),
        }
        .named(label)
    };
    Row::new(name, category, tab, column)
        .with_sides(side(fields[0], "ChA"), side(fields[1], "ChB"))
        .with_formula(formula)
}

fn command_rate_row(name: &str, category: &str, tab: &str, column: &str, bases: [Option<u64>; 2]) -> Row {
    channel_row(name, category, tab, column,
        bases.map(|base| base.map(|base| FieldRead::new(base + SCHEDULER, 2, 2))),
        Formula::map(&[(0, "1N"), (1, "2N"), (2, "3N"), (3, "N:1")]))
}

fn timing_clock_rows(clock: MemoryClock) -> Vec<Row> {
    let (rate_label, mclk_label) = clock.labels();
    let rate = clock.mts();
    let row = |name, label| Row::new(name, "General", "Timings", "Left").with_display_name(label);
    let mut rows = vec![
        row("Timings DDR Rate", rate_label).with_value(format!("{rate:.0} MT/s")),
        row("Timings MCLK", mclk_label).with_value(format!("{:.1} MHz", rate / 2.0)),
        row("DDR Clock Period", "tCK").with_value(format!("{:.3} ns", clock.tck_ns())),
    ];
    if let MemoryClock::SystemAgent(qclk) = clock {
        rows.extend([
            row("Timings DRAM Ratio", "DRAM Clock Ratio").with_value(format!("{} ×", qclk.dram_ratio())),
            row("Timings DRAM Reference", "DRAM Reference Ratio").with_value(qclk.reference_ratio()),
        ]);
    } else if let MemoryClock::Mrc(ratio) = clock {
        rows.push(row("Timings DRAM Ratio", "MRC Multiplier").with_value(format!("{ratio} ×")));
        rows.push(row("Timings DRAM Reference", "MRC Reference").with_value("133.3 MHz"));
    }
    rows
}

#[derive(Clone, Copy)]
struct WriteSpacing {
    name: &'static str,
    register: u64,
    shift: u32,
    mask: u32,
    overhead: u32,
    min_clocks: u32,
    min_ns: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum WriteBasis {
    Controller,
    Z270e1302,
}

impl WriteSpacing {
    fn minimum(self, rate: f64) -> u32 {
        self.min_clocks.max(ddr4_cycles(rate, self.min_ns))
    }

    fn cycles(self, base: u64, basis: WriteBasis) -> Option<u32> {
        self.decode(base, populated_register(base, self.register)?, basis)
    }

    fn decode(self, base: u64, raw: u32, basis: WriteBasis) -> Option<u32> {
        let encoded = (raw >> self.shift) & self.mask;
        let mut cwl = controller_cwl(base)?;
        if basis == WriteBasis::Z270e1302 {
            // SiliconPreMem fff96574..fff96641 uses profile CWL + WR + 4.
            // fff969a9..fff96a96 uses that same CWL + WTR + 6. TC_ODT
            // stores CWL - 1. Require corroboration from the channel shadow.
            let mr2 = ddr4_mr2_shadow(base)?;
            let dram = ddr4_mode_field(mr2, 3, 3, DDR4_MR_CWL)?.parse::<u32>().ok()?;
            if mr2 & 0x1000 != 0 || dram != cwl + 1 { return None }
            // A saturated field no longer identifies the original delay.
            let cap = match (self.register, self.shift) {
                (PRECHARGE, _) => 96,
                (WRITE_TO_READ, 0) => 86,
                _ => 54,
            };
            if encoded >= cap { return None }
            cwl = dram;
        }
        encoded.checked_sub(cwl + self.overhead).filter(|&v| basis == WriteBasis::Controller || v != 0)
    }
}

const DDR4_WRITE_SPACINGS: [WriteSpacing; 3] = [
    WriteSpacing { name: "tWR", register: PRECHARGE, shift: 24, mask: 0x7f, overhead: 4, min_clocks: 0, min_ns: 15.0 },
    WriteSpacing { name: "tWTR_L", register: WRITE_TO_READ, shift: 0, mask: 0x7f, overhead: 6, min_clocks: 4, min_ns: 7.5 },
    WriteSpacing { name: "tWTR_S", register: WRITE_TO_READ, shift: 8, mask: 0x3f, overhead: 6, min_clocks: 2, min_ns: 2.5 },
];

fn controller_timing_rows(bases: [Option<u64>; 2], clock: Option<MemoryClock>, basis: WriteBasis) -> Vec<Row> {
    let mut rows = timing_rows(bases, clock.map(MemoryClock::mts), basis);
    rows.extend(controller_odtl_rows(bases));
    let Some(clock @ (MemoryClock::SystemAgent(_) | MemoryClock::Mrc(_))) = clock else { return rows };
    if basis == WriteBasis::Z270e1302 {
        z270e_timing_references(&mut rows, bases, clock.mts());
    }
    rows.extend(ddr4_low_power_minima(clock.mts()));
    // Keep the clock precision through the UI conversion, including 133⅓ MHz
    // ratios. Encoded offsets, command rates and interval multipliers are not DCLK.
    let transfers = (clock.mts() * 1_000_000.0).round() as i64;
    for row in &mut rows {
        let cycles = match row.category.as_str() {
            "Primary" => row.name != "CR",
            "Secondary" | "CAS to CAS" | "Tertiary" | "Precharge delays" | "Power down" => true,
            "Command" => matches!(row.name.as_str(), "tMOD" | "tCAL"),
            "ODTL (controller, 1 tCK)" => true,
            "Refresh timings" => matches!(row.name.as_str(), "tRFC" | "tREFI" | "tXSDLL" | "tZQOPER" | "tZQCS"),
            _ => false,
        };
        if cycles && row.is_dual() {
            row.extra.insert("ddr_transfers_per_second".into(), Extra::Int(transfers));
        }
    }
    rows
}

// SiliconPreMem BIOS 1302, 9-byte frequency records (period in fs,
// MT/s, flags) at file offset 0x54213. Use only listed speed grades.
fn z270e_period_fs(grade: u32) -> Option<u32> {
    Some(match grade {
        1600 => 1_250_000, 1700 => 1_176_471, 1733 => 1_153_846,
        1800 => 1_111_111, 1867 => 1_071_429, 1900 => 1_052_632,
        2000 => 1_000_000, 2100 => 952_381, 2133 => 938_000,
        2200 => 909_091, 2267 => 882_353, 2300 => 869_565,
        2400 => 833_333, 2500 => 800_000, 2533 => 789_474,
        2600 => 769_231, 2667 => 750_000, 2700 => 740_741,
        2800 => 714_286, 2900 => 689_655, 2933 => 681_818,
        3000 => 666_667, 3067 => 652_174, 3100 => 645_161,
        3200 => 625_000,
        _ => return None,
    })
}

fn z270e_refresh_reference(name: &str, grade: u32) -> Option<(u32, &'static str)> {
    let period = z270e_period_fs(grade)?;
    // fff7e9ce truncates tCK to ps before rounding the normal interval
    // up. fff9713e computes the maximum gap in whole 1024-clock blocks.
    let interval = 7_800_000_u32.div_ceil(period / 1000);
    Some(match name {
        "tREFI" => (interval, "DCLK, normal automatic refresh"),
        "tREFIx9" => ((interval * 89 / 10240).min(127), "blocks of 1024 DCLK, normal automatic refresh"),
        // fff97398 computes the exit margin using the full fs period.
        "tXS Offset" => (10_000_000_u32.div_ceil(period).saturating_sub(8).min(15), "encoded units (margin minus 8 DCLK)"),
        "tXSDLL" => (ddr4_dll_lock_minimum(f64::from(grade))?, "DCLK"),
        "tZQOPER" => (512, "DCLK"),
        "tMOD" => (24, "DCLK, initial DDR4 setting"),
        // fff97512..fff9753f writes both fields at offset 0x4248.
        "tZQCS" => (128, "DCLK"),
        "ZQCS Period" => (128, "blocks of 128 tREFI"),
        _ => return None,
    })
}

// SiliconPreMem fff96950..fff96b16 prepares these groups before
// fff968a2 writes 0x400c..0x4018. Training can change the initial values.
fn z270e_timing_references(rows: &mut [Row], bases: [Option<u64>; 2], rate: f64) {
    if !(1600.0..=3200.0).contains(&rate) { return }
    let grade = rate.round() as u32;
    let cwl_pairs = bases.map(|base| {
        let base = base?;
        let raw = populated_register(base, ODT_TIMING)?;
        let cl = i64::from((raw >> 16) & 31);
        let cwl = i64::from((raw >> 21) & 31) + 1;
        let shadow = ddr4_mr2_shadow(base)?;
        let dram = ddr4_mode_field(shadow, 3, 3, DDR4_MR_CWL)?.parse::<i64>().ok()?;
        Some((cl, cwl, dram, shadow & 0x1000 != 0))
    });
    let confirmed_cwl = cwl_pairs.map(|pair| {
        let (_, cwl, dram, crc) = pair?;
        (cwl == dram && !crc).then_some(cwl)
    });
    let latencies = cwl_pairs.map(|pair| {
        let (cl, cwl, dram, crc) = pair?;
        (cl >= 9 && cwl == dram && !crc).then_some((cl, cwl))
    });
    // SiliconPreMem fff96b22 programs POWER_DOWN using the DDR4
    // tXP table at fff964c0. fff96834 sets tAONPD in ODT_TIMING.
    for row in rows.iter_mut().filter(|r| matches!(r.category.as_str(), "Tertiary" | "Power down" | "Refresh timings" | "Command" | "Secondary" | "Precharge delays" | "CAS to CAS")) {
        let refresh = z270e_refresh_reference(&row.name, grade);
        let (group, target) = row.name.split_once('_').unwrap_or((&row.name, ""));
        let recovery = DDR4_WRITE_SPACINGS.iter().find(|s| s.name == row.name);
        let minimum = recovery.is_some() || matches!(row.name.as_str(), "tRDPRE" | "tWRPRE" | "tWRRD_sg" | "tWRRD_dg" | "tWRPDEN" | "tCPDED");
        let mut details = Vec::new();
        for (ch, key, label) in [(0, "timing_ref_a", "ChA"), (1, "timing_ref_b", "ChB")] {
            if bases[ch].is_none() { continue }
            let value = match (group, target) {
                // Compare the two independent sources before gating derived
                // write minima on agreement. Keep mismatches visible.
                ("tCWL", _) => {
                    let Some((_, _, dram, _)) = cwl_pairs[ch] else { continue };
                    dram - 1
                }
                ("tCWL (DRAM)", _) => {
                    let Some((_, cwl, _, _)) = cwl_pairs[ch] else { continue };
                    if !DDR4_MR_CWL.iter().any(|(_, text)| text.parse::<i64>() == Ok(cwl)) { continue }
                    cwl
                }
                ("tCCD", "S") => 4,
                ("tCCD", "L") => i64::from(4 + z270e_mr6_tccd_code(grade)),
                ("tRDPRE", _) => i64::from(ddr4_cycles(rate, 7.5).max(4)),
                ("tWR" | "tWTR", _) => {
                    let (Some(spacing), Some(_)) = (recovery, confirmed_cwl[ch]) else { continue };
                    i64::from(spacing.minimum(rate))
                }
                ("tCKE", _) => match grade {
                    ..=1600 => 4,
                    1601..=1867 => 5,
                    1868..=2400 => 6,
                    2401..=2800 => 7,
                    _ => 8,
                },
                ("tXP", _) => match grade {
                    ..=1600 => 5,
                    1601..=1867 => 6,
                    1868..=2133 => 7,
                    _ => 8,
                },
                ("tXPDLL" | "tAONPD", _) => {
                    let Some(period) = z270e_period_fs(grade) else { continue };
                    let fs: u32 = if group == "tXPDLL" { 24_000_000 } else { 8_500_000 };
                    i64::from(fs.div_ceil(period))
                }
                ("tPRPDEN", _) => 1 + i64::from(grade >= 2133),
                ("tRDPDEN", _) => {
                    let Some((cl, _)) = latencies[ch] else { continue };
                    cl + 5
                }
                ("tWRPDEN" | "tWRPRE", _) => {
                    let Some(cwl) = confirmed_cwl[ch] else { continue };
                    // BL8 floor. The trained tWR input is private to MRC.
                    cwl + 4 + i64::from(ddr4_cycles(rate, 15.0))
                }
                ("tCPDED", _) => 4,
                ("tRDRD" | "tWRWR", "sg") => i64::from(4 + z270e_mr6_tccd_code(grade)),
                ("tRDRD" | "tWRWR", "dg") => 4,
                ("tRDRD", "dr") => 6,
                ("tRDRD", "dd") | ("tWRWR", "dr" | "dd") => 7,
                ("tRDWR", "sg" | "dg" | "dr" | "dd") => {
                    let Some((cl, cwl)) = latencies[ch] else { continue };
                    let delay = cl - cwl + 8 + i64::from(grade > 1600) + i64::from(target == "dd");
                    if delay <= 0 { continue }
                    delay.min(54)
                }
                ("tWRRD", "dr" | "dd") => {
                    let Some((cl, cwl)) = latencies[ch] else { continue };
                    (cwl - cl + 7).clamp(4, 54)
                }
                ("tWRRD", "sg" | "dg") => {
                    // WTR depends on private profile inputs. Show the floor.
                    let Some((_, cwl)) = latencies[ch] else { continue };
                    let name = if target == "sg" { "tWTR_L" } else { "tWTR_S" };
                    let Some(spacing) = DDR4_WRITE_SPACINGS.iter().find(|s| s.name == name) else { continue };
                    cwl + 6 + i64::from(spacing.minimum(rate))
                }
                _ => {
                    let Some((value, _)) = refresh else { continue };
                    i64::from(value)
                }
            };
            row.extra.insert(key.into(), Extra::Int(value));
            details.push(format!("{label} {value}"));
        }
        if !details.is_empty() {
            let kind = match row.name.as_str() {
                "tCWL" => "BIOS 1302 controller reference from MR2 CWL minus one",
                "tCWL (DRAM)" => "BIOS 1302 DRAM reference from controller CWL plus one",
                "tCCD_L" => "BIOS 1302 MR6 boot reference, trained MR6 unknown",
                "tCPDED" | "tRDPRE" | "tWR" | "tWTR_L" | "tWTR_S" => "DDR4 minimum",
                "tWRPDEN" | "tWRPRE" => "DDR4 BL8 lower bound",
                _ if minimum => "DDR4 minimum with BIOS 1302 overhead",
                _ => "BIOS 1302 initialization reference",
            };
            row.extra.insert("timing_ref_minimum".into(), Extra::Bool(minimum));
            let units = refresh.map_or("DCLK", |(_, units)| units);
            let reference = format!("{kind} in {units}. {}", details.join(", "));
            let text = row.extra_str("advanced_details").map_or_else(|| reference.clone(), |prior| format!("{prior}\n{reference}"));
            row.extra.insert("advanced_details".into(), Extra::Str(text));
        }
    }
}

// JESD79-4C, Reset/Self Refresh Timing and Power Down Timing.
// These are requirements at the selected rate, independent of the
// controller's programmed tCKE. MR5 parity latency is unavailable.
fn minimum_cke(rate: f64) -> u32 {
    ddr4_cycles(rate, 5.0).max(3)
}

fn ddr4_low_power_minima(rate: f64) -> Vec<Row> {
    if !(1600.0..=3200.0).contains(&rate) {
        return Vec::new();
    }
    let cycles = |ns: f64| ddr4_cycles(rate, ns);
    let cke = minimum_cke(rate);
    let valid_clock = cycles(10.0).max(5);
    let act = if rate.round() >= 2133.0 { 2 } else { 1 };
    [
        ("tCKESR", cke + 1, "Minimum CKE low time in self-refresh with CA parity off. Add parity latency when enabled."),
        ("tCKSRE", valid_clock, "Valid clock after self-refresh or power-down entry with CA parity off. Add parity latency when enabled."),
        ("tCKSRX", valid_clock, "Valid clock before self-refresh, power-down or reset exit."),
        ("tPD", cke, "Minimum power-down entry to exit time, based on the minimum CKE pulse width."),
        ("tACTPDEN", act, "Minimum delay from ACT to power-down entry."),
    ].into_iter().map(|(name, ticks, details)| {
        Row::new(name, "DDR4 Low Power Minimums", "Timings", "Left")
            .with_display_name(format!("{name} (min)"))
            .with_value(format!("{ticks} DCLK ({:.2} ns)", f64::from(ticks) * 2000.0 / rate))
            .with_extra("advanced_details", Extra::Str(format!("{details} JEDEC reference at {rate:.1} MT/s.")))
    }).collect()
}

fn timing_rows(bases: [Option<u64>; 2], data_rate: Option<f64>, basis: WriteBasis) -> Vec<Row> {
    let timing = |name, category, column, register, start, width, formula| {
        channel_row(
            name, category, "Timings", column,
            bases.map(|base| base.map(|base| FieldRead::new(base + register, start, width))),
            formula,
        )
    };
    let numeric = |name, category, column, register, start, width, min| {
        timing(name, category, column, register, start, width, Formula::func(move |value| {
            if value >= min { value.to_string() } else { NOT_AVAILABLE.into() }
        }))
    };
    let mut rows = vec![
        numeric("tCL", "Primary", "Left", ODT_TIMING, 16, 5, 5),
        // The controller uses one constraint for both delays.
        numeric("tRCD", "Primary", "Left", PRECHARGE, 0, 6, 8),
        numeric("tRCDW", "Primary", "Left", PRECHARGE, 0, 6, 8)
            .with_display_name("tRCDW (shared)"),
        numeric("tRP", "Primary", "Left", PRECHARGE, 0, 6, 8),
        numeric("tRAS", "Primary", "Left", PRECHARGE, 8, 7, 28),
        timing("tRC", "Primary", "Left", PRECHARGE, 0, 15, Formula::func(|value| {
            // The same-bank ACT-to-ACT minimum spans tRAS and tRP.
            let trp = value & 0x3f;
            let tras = value >> 8;
            if trp >= 8 && tras >= 28 { (tras + trp).to_string() } else { NOT_AVAILABLE.into() }
        })).with_display_name("tRC (tRAS + tRP)"),
        command_rate_row("CR", "Primary", "Timings", "Left", bases),
        numeric("tCWL", "Secondary", "Left", ODT_TIMING, 21, 5, 5)
            .with_display_name("tCWL (controller)"),
        mr2_row(Row::new("tCWL (DRAM)", "Secondary", "Timings", "Left"), bases, 3, 3, DDR4_MR_CWL),
        numeric("tRRD_S", "Secondary", "Left", ACTIVATE, 12, 4, 1),
        numeric("tRRD_L", "Secondary", "Left", ACTIVATE, 8, 4, 1),
        numeric("tFAW", "Secondary", "Left", ACTIVATE, 0, 6, 1),
        numeric("tRDPRE", "Precharge delays", "Right", PRECHARGE, 16, 4, 6)
            .with_display_name("tRTP (tRDPRE)"),
        numeric("tWRPRE", "Precharge delays", "Right", PRECHARGE, 24, 7, 23),
        numeric("tRFC", "Refresh timings", "Right", REFRESH_TIMING, 16, 10, 1),
        numeric("tREFI", "Refresh timings", "Right", REFRESH_TIMING, 0, 16, 1),
        numeric("tREFIx9", "Refresh timings", "Right", REFRESH_POLICY, 25, 7, 1),
        numeric("tXSDLL", "Refresh timings", "Right", SELF_REFRESH_TIMING, 0, 12, 0),
        numeric("tXS Offset", "Refresh timings", "Right", SELF_REFRESH_TIMING, 12, 4, 0)
            .with_display_name("tXS Offset (encoded)"),
        numeric("tZQOPER", "Refresh timings", "Right", SELF_REFRESH_TIMING, 16, 10, 0),
        numeric("ZQCS Period", "Refresh timings", "Right", ZQ_CALIBRATION, 0, 10, 0),
        numeric("tZQCS", "Refresh timings", "Right", ZQ_CALIBRATION, 10, 10, 0),
        numeric("tMOD", "Command", "Left", SELF_REFRESH_TIMING, 26, 5, 0),
        numeric("tCKE", "Power down", "Left", POWER_DOWN, 0, 4, 0),
        numeric("tXP", "Power down", "Left", POWER_DOWN, 4, 4, 0),
        numeric("tXPDLL", "Power down", "Left", POWER_DOWN, 8, 6, 0),
        numeric("tPRPDEN", "Power down", "Left", POWER_DOWN, 14, 2, 0),
        numeric("tRDPDEN", "Power down", "Left", POWER_DOWN, 16, 7, 0),
        numeric("tWRPDEN", "Power down", "Left", POWER_DOWN, 24, 7, 0),
        numeric("tAONPD", "Power down", "Left", ODT_TIMING, 26, 5, 4),
        numeric("tCPDED", "Power down", "Left", SCHEDULER, 12, 3, 1),
        timing(
            "tCAL", "Command", "Left", SCHEDULER, 29, 3,
            Formula::map(&[(0, "Disabled"), (3, "3"), (4, "4"), (5, "5")]),
        ),
    ];
    // The read paths in ASRock Timing Configurator 4.1.7 confirm these
    // Skylake-family layouts. Each field starts on a byte boundary. Only
    // the same-bank-group write-to-read constraint uses seven bits.
    for (register, first_width, names) in [
        (READ_TO_READ, 6, ["tRDRD_sg", "tRDRD_dg", "tRDRD_dr", "tRDRD_dd"]),
        (READ_TO_WRITE, 6, ["tRDWR_sg", "tRDWR_dg", "tRDWR_dr", "tRDWR_dd"]),
        (WRITE_TO_READ, 7, ["tWRRD_sg", "tWRRD_dg", "tWRRD_dr", "tWRRD_dd"]),
        (WRITE_TO_WRITE, 6, ["tWRWR_sg", "tWRWR_dg", "tWRWR_dr", "tWRWR_dd"]),
    ] {
        for (index, name) in names.into_iter().enumerate() {
            let width = if index == 0 { first_width } else { 6 };
            let direction = match register {
                READ_TO_READ => "Read to read",
                READ_TO_WRITE => "Read to write",
                WRITE_TO_READ => "Write to read",
                _ => "Write to write",
            };
            let scope = ["same bank group", "different bank group", "different rank on the same DIMM", "different DIMM"][index];
            let description = format!("{direction}, {scope}");
            rows.push(numeric(name, "Tertiary", "Right", register, (index * 8) as u32, width, 0)
                .with_extra("search_alias", Extra::Str(description.clone()))
                .with_extra("advanced_details", Extra::Str(format!(
                    "{description}. Programmed delay in DCLK. Timings → Turnarounds shows which source ranks have a populated destination."
                ))));
        }
    }
    // Remove column-address latency and bus overhead to express the
    // effective recovery and turnaround intervals in memory clock cycles.
    for spacing in DDR4_WRITE_SPACINGS {
        let side = |base: Option<u64>, label| {
            Side::value(Value::lazy(move || {
                spacing.cycles(base?, basis).map(|cycles| cycles.to_string())
            }))
            .named(label)
        };
        let mut row = Row::new(spacing.name, "Secondary", "Timings", "Left")
            .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"));
        if basis == WriteBasis::Z270e1302 {
            row = row.with_extra("advanced_details", Extra::Str(format!(
                "BIOS 1302 uses profile CWL (controller CWL + 1) plus {} clocks. Requires matching MR2 CWL, CRC off and an unsaturated timing field.", spacing.overhead)));
        }
        rows.push(row);
    }
    rows.extend(cas_spacing_rows(bases));
    rows.extend(ddr4_recovery_comparison_rows(bases, basis));
    rows.extend(derived_refresh_rows(bases, data_rate));
    rows.extend(refresh_priority_rows(bases, data_rate));
    rows.extend(ddr4_timing_check_rows(bases, data_rate, basis));
    rows.extend(ddr4_power_and_zq_check_rows(bases, data_rate));
    if let Some(rate) = data_rate {
        for (name, category, register, start, width, min) in [
            ("tRFCns", "Refresh timings", REFRESH_TIMING, 16, 10, 1),
            ("tREFIns", "Refresh timings", REFRESH_TIMING, 0, 16, 1),
            ("tCLns", "Timing Durations", ODT_TIMING, 16, 5, 5),
            ("tRCDns", "Timing Durations", PRECHARGE, 0, 6, 8),
            ("tRPns", "Timing Durations", PRECHARGE, 0, 6, 8),
            ("tRASns", "Timing Durations", PRECHARGE, 8, 7, 28),
            ("tCWLns", "Timing Durations", ODT_TIMING, 21, 5, 5),
        ] {
            rows.push(timing(
                name, category, "Right", register, start, width,
                Formula::func(move |cycles| {
                    if cycles < min {
                        NOT_AVAILABLE.into()
                    } else {
                        format!("{:.2} ns", cycles as f64 * 2000.0 / rate)
                    }
                }),
            ));
        }
    }
    rows
}

fn controller_cwl(base: u64) -> Option<u32> {
    let cwl = (populated_register(base, ODT_TIMING)? >> 21) & 0x1f;
    (cwl >= 5).then_some(cwl)
}

fn controller_wr_rtp_pair(base: u64, basis: WriteBasis) -> Option<(u32, u32)> {
    let precharge = populated_register(base, PRECHARGE)?;
    let wr = DDR4_WRITE_SPACINGS.iter().find(|s| s.register == PRECHARGE)?.decode(base, precharge, basis)?;
    let rtp = precharge >> 16 & 0xf;
    (wr != 0 && rtp >= 6).then_some((wr, rtp))
}

// Micron DDR4 WRITE to PRECHARGE: WL + burst clocks + tWR.
// Assume zero additive and parity latency. CRC changes the timing rule.
fn mr2_recovery(base: u64, burst_clocks: u32) -> Option<(u32, u32)> {
    let shadow = ddr4_mr2_shadow(base)?;
    if shadow & (1 << 12) != 0 { return None }
    let cwl = ddr4_mode_field(shadow, 3, 3, DDR4_MR_CWL)?.parse::<u32>().ok()?;
    let timing = populated_register(base, PRECHARGE)?;
    let wrpre = (timing >> 24) & 0x7f;
    let rtp = (timing >> 16) & 0xf;
    if !(23..=95).contains(&wrpre) { return None }
    let wr = wrpre.checked_sub(cwl + burst_clocks)?;
    (wr > 0).then_some((wr, rtp))
}

fn ddr4_recovery_comparison_rows(bases: [Option<u64>; 2], basis: WriteBasis) -> [Row; 6] {
    let row = |name, read: fn(u64, WriteBasis) -> Option<String>| {
        let side = |base: Option<u64>, label| Side::value(Value::lazy(move || read(base?, basis))).named(label);
        Row::new(name, "DDR4 Timing Comparison", "Timings", "Right")
            .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
    };
    [
        row("Controller WR/RTP MR0 Encoding", |base, basis| {
            let pair = controller_wr_rtp_pair(base, basis)?;
            let code = DDR4_MR_WR_RTP.iter().find(|&&(_, candidate)| candidate == pair);
            Some(match code {
                Some(&(code, _)) if code < 8 => format!("Code {code} ({} / {})", pair.0, pair.1),
                Some(&(code, _)) => format!("Extended code {code} ({} / {})", pair.0, pair.1),
                None => format!("No MR0 code for {} / {}", pair.0, pair.1),
            })
        }),
        row("Minimum Common MR0 WR/RTP Pair", |base, basis| {
            let (wr, rtp) = controller_wr_rtp_pair(base, basis)?;
            // Codes that use A13 are optional on some DDR4 parts. Search
            // the common codes by delay, since code 7 is shorter than code 6.
            let pair = DDR4_MR_WR_RTP.iter()
                .filter(|&&(code, (write, read))| code < 8 && write >= wr && read >= rtp)
                .map(|&(_, pair)| pair)
                .min();
            Some(pair.map_or_else(|| "No common code meets both".into(), |(wr, rtp)| format!("{wr} / {rtp} DCLK")))
        }),
        row("DRAM Minus Controller CWL", |base, _| {
            let raw = ddr4_mr2_shadow(base)?;
            let reported = ddr4_mode_field(raw, 3, 3, DDR4_MR_CWL)?.parse::<i32>().ok()?;
            let difference = reported - controller_cwl(base)? as i32;
            Some(format!("{difference} DCLK"))
        }),
        row("tWR Estimate BL8", |base, _| Some(mr2_recovery(base, 4)?.0.to_string()))
            .with_extra("advanced_details", Extra::Str("tWRPRE − MR2 CWL − 4. BL8 or on-the-fly BC4, AL and parity latency zero, CRC off. Calculated, no MR0 read.".into())),
        row("tWR Estimate Fixed BC4", |base, _| Some(mr2_recovery(base, 2)?.0.to_string()))
            .with_extra("advanced_details", Extra::Str("tWRPRE − MR2 CWL − 2. Fixed BC4, AL and parity latency zero, CRC off. Calculated, no MR0 read.".into())),
        row("tWRPRE delta (BL8 / fixed BC4)", |base, _| {
            let (estimate, rtp) = mr2_recovery(base, 4)?;
            let (_, (wr, _)) = DDR4_MR_WR_RTP.iter().find(|&&(_, (_, read))| read == rtp)?;
            let delta = estimate as i32 - *wr as i32;
            Some(format!("{delta:+} / {:+} DCLK", delta + 2))
        }).with_extra("advanced_details", Extra::Str("Programmed tWRPRE minus MR2 CWL, burst clocks and the MR0 tWR paired with tRDPRE. Assumes zero additive and parity latency, CRC off. Zero indicates agreement only. Burst mode and MR0 are unknown.".into())),
    ]
}

fn cas_spacing_rows(bases: [Option<u64>; 2]) -> [Row; 2] {
    // tCCD applies to both pairs of reads and pairs of writes. The smaller
    // scheduler limit is the one to compare with the DIMM's tCCD minimum.
    [("tCCD_S", 8), ("tCCD_L", 0)].map(|(name, shift)| {
        let side = |base: Option<u64>, label| {
            Side::value(Value::lazy(move || Some(cas_spacing(base?, shift)?.to_string()))).named(label)
        };
        Row::new(name, "CAS to CAS", "Timings", "Right")
            .with_display_name(format!("{name} (controller)"))
            .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
    })
}

fn cas_spacing(base: u64, shift: u32) -> Option<u32> {
    let read = (populated_register(base, READ_TO_READ)? >> shift) & 0x3f;
    let write = (populated_register(base, WRITE_TO_WRITE)? >> shift) & 0x3f;
    let spacing = read.min(write);
    (spacing >= 4).then_some(spacing)
}

fn z270e_mr6_tccd_reference(board: &str, bios: &str, clock: Option<MemoryClock>) -> Option<u32> {
    if !board.eq_ignore_ascii_case("STRIX Z270E GAMING") || bios != "1302" {
        return None;
    }
    let clock @ (MemoryClock::SystemAgent(_) | MemoryClock::Mrc(_)) = clock? else { return None };
    // STRIX Z270E BIOS 1302 builds MR6[12:10] from these frequency
    // bands during DDR4 initialization. Its Vref routine preserves them.
    Some(4 + z270e_mr6_tccd_code(clock.mts().round() as u32))
}

fn z270e_mr6_tccd_code(rate: u32) -> u32 {
    match rate {
        ..=1333 => 0,
        1334..=1867 => 1,
        1868..=2400 => 2,
        _ => 3,
    }
}

fn mr6_tccd_reference_row(bases: [Option<u64>; 2], reference: u32) -> Row {
    let side = |base: Option<u64>, label| {
        Side::value(Value::lazy(move || {
            Some(ddr4_timing_comparison(cas_spacing(base?, 0)?, reference))
        })).named(label)
    };
    Row::new("tCCD_L vs MR6 Boot Reference", "Timing Checks", "Timings", "Right")
        .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
}

pub(crate) fn ddr4_dll_lock_minimum(rate: f64) -> Option<u32> {
    // JESD79-4C tables 169–170 and the Z270E MRC select the DLL
    // lock cycles by rate band. Apply the thresholds to the whole MT/s rate.
    if !(1.0..=3200.0).contains(&rate) {
        return None;
    }
    Some(match rate.round() as u32 {
        ..=1867 => 597,
        1868..=2400 => 768,
        _ => 1024,
    })
}

fn ddr4_cycles(rate: f64, ns: f64) -> u32 {
    // Keep thirds exact until the final division. Rounding 6400/3
    // before multiplying by 15 ns can turn 16 clocks into 17.
    let triple_rate = match rate.round() as u32 {
        1866 | 1867 => 5600.0,
        2133 => 6400.0,
        2666 | 2667 => 8000.0,
        2933 => 8800.0,
        _ => rate * 3.0,
    };
    (triple_rate * ns / 6000.0).ceil() as u32
}

pub(crate) fn jedec_write_recovery(rate: u32) -> Option<i64> {
    if !matches!(rate, 1600 | 1866 | 1867 | 2133 | 2400 | 2666 | 2667 | 2933 | 3200) { return None }
    let wr = DDR4_WRITE_SPACINGS.iter().find(|s| s.name == "tWR")?;
    Some(i64::from(wr.minimum(f64::from(rate))))
}

fn ddr4_recovery_checks(bases: [Option<u64>; 2], rate: f64, basis: WriteBasis) -> Vec<Row> {
    fn check(bases: [Option<u64>; 2], name: &str, minimum: u32, read: impl Fn(u64) -> Option<u32> + Copy + Send + Sync + 'static) -> Row {
        let side = |base: Option<u64>, label| {
            Side::value(Value::lazy(move || Some(ddr4_timing_comparison(read(base?)?, minimum)))).named(label)
        };
        Row::new(format!("{name} DDR4 Minimum"), "Timing Checks", "Timings", "Right")
            .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
    }
    let mut rows = vec![check(bases, "tRTP", ddr4_cycles(rate, 7.5).max(4), |base| {
        let rtp = populated_register(base, PRECHARGE)? >> 16 & 0xf;
        (rtp >= 6).then_some(rtp)
    })];
    for spacing in DDR4_WRITE_SPACINGS {
        rows.push(check(bases, spacing.name, spacing.minimum(rate), move |base| {
            // CRC with data masking requires additional cycles. MR5's
            // masking state isn't available, so don't assume it is off.
            if ddr4_mr2_shadow(base)? & (1 << 12) != 0 {
                return None;
            }
            spacing.cycles(base, basis)
        }));
    }
    rows
}

fn ddr4_timing_check_rows(bases: [Option<u64>; 2], rate: Option<f64>, basis: WriteBasis) -> Vec<Row> {
    let row = |name| Row::new(name, "Timing Checks", "Timings", "Right");
    let precharge = |base: Option<u64>, label| {
        Side::value(Value::lazy(move || {
            let base = base?;
            let raw = populated_register(base, PRECHARGE)?;
            let read_precharge = (raw >> 16) & 0xf;
            let write_precharge = (raw >> 24) & 0x7f;
            let write_to_read = populated_register(base, WRITE_TO_READ)? & 0x7f;
            // Intel 332688/335196 require tWRRD_sg + tRDPRE >= tWRPRE.
            ((6..=15).contains(&read_precharge) && (23..=95).contains(&write_precharge) && write_to_read != 0)
                .then(|| ddr4_timing_comparison(write_to_read + read_precharge, write_precharge))
        })).named(label)
    };
    let mut rows = Vec::new();
    if let Some(rate) = rate.filter(|rate| *rate > 0.0 && *rate <= 3200.0) {
        if rate >= 1600.0 {
            rows.extend(ddr4_recovery_checks(bases, rate, basis));
            for (name, label, cycles, details) in [
                ("tZQinit", "tZQinit (DDR4 minimum)", 1024, "Long ZQ calibration at power-up or reset. Subsequent long calibrations use tZQOPER."),
                ("tMRD", "tMRD (DDR4 minimum)", 8, "Standard spacing between mode register writes. Special sequences such as VrefDQ training have separate requirements."),
            ] {
                rows.push(row(name).with_display_name(label)
                    .with_value(format!("{cycles} DCLK ({:.2} ns)", f64::from(cycles) * 2000.0 / rate))
                    .with_extra("advanced_details", Extra::Str(details.into())));
            }
        }
        if let Some(minimum) = ddr4_dll_lock_minimum(rate) {
            rows.push(row("tDLLK").with_display_name("tDLLK (JEDEC minimum)")
                .with_value(format!("{minimum} DCLK ({:.2} ns)", f64::from(minimum) * 2000.0 / rate)));
            rows.push(channel_row(
                "tXSDLL vs DLL Minimum", "Timing Checks", "Timings", "Right",
                bases.map(|base| base.map(|base| FieldRead::new(base + SELF_REFRESH_TIMING, 0, 12))),
                Formula::func(move |cycles| ddr4_timing_comparison(cycles as u32, minimum)),
            ));
        }
        // JESD79-4C specifies each minimum as the larger of cycles and time.
        for (name, start, width, min_cycles, min_ns) in [
            ("tCKE Minimum Check", 0, 4, 3, 5.0),
            ("tXP Minimum Check", 4, 4, 4, 6.0),
        ] {
            let minimum = min_cycles.max(ddr4_cycles(rate, min_ns));
            rows.push(channel_row(
                name, "Timing Checks", "Timings", "Right",
                bases.map(|base| base.map(|base| FieldRead::new(base + POWER_DOWN, start, width))),
                Formula::func(move |cycles| ddr4_timing_comparison(cycles as u32, minimum)),
            ));
        }
        let minimum_margin = ddr4_cycles(rate, 10.0);
        let margin = |base: Option<u64>, label| {
            Side::value(Value::lazy(move || {
                let cycles = self_refresh_exit_margin(base?)?;
                Some(ddr4_timing_comparison(cycles, minimum_margin))
            })).named(label)
        };
        rows.push(row("tXS Exit Margin Check").with_sides(margin(bases[0], "ChA"), margin(bases[1], "ChB")));
        let tmod = ddr4_cycles(rate, 15.0).max(24);
        let mode_register = |base: Option<u64>, label| {
            Side::value(Value::lazy(move || {
                let base = base?;
                let tcal = populated_register(base, SCHEDULER)? >> 29;
                // In DDR4 CAL mode the controller waits tMOD plus tCAL.
                let minimum = match tcal {
                    0 | 3..=5 => tmod + tcal,
                    _ => return None,
                };
                let cycles = (populated_register(base, SELF_REFRESH_TIMING)? >> 26) & 0x1f;
                Some(ddr4_timing_comparison(cycles, minimum))
            })).named(label)
        };
        rows.push(row("tMOD Minimum Check").with_sides(mode_register(bases[0], "ChA"), mode_register(bases[1], "ChB")));
    }
    rows.push(row("Write-to-Precharge Check").with_sides(precharge(bases[0], "ChA"), precharge(bases[1], "ChB")));
    let refresh_gap = |base: Option<u64>, label| {
        Side::value(Value::lazy(move || {
            let base = base?;
            let programmed = maximum_refresh_cycles(base)?;
            let trefi = populated_register(base, REFRESH_TIMING)? & 0xffff;
            if trefi == 0 {
                return None;
            }
            // JESD79-4C §4.26 allows a gap of at most nine nominal refresh intervals in 1× mode.
            let maximum = trefi * 9;
            let status = if programmed <= maximum { "Within limit" } else { "Above limit" };
            Some(format!("{programmed} / {maximum} DCLK ({status})"))
        })).named(label)
    };
    rows.push(row("Nominal 1× Refresh Gap Check").with_sides(refresh_gap(bases[0], "ChA"), refresh_gap(bases[1], "ChB"))
        .with_display_name("Max gap vs 9 × programmed tREFI")
        .with_extra("advanced_details", Extra::Str("This checks only the ratio of programmed counters. An extended tREFI raises this comparison value. See the independent 70.2 µs reference under IMC → Refresh.".into())));
    rows
}

fn ddr4_timing_comparison(actual: u32, minimum: u32) -> String {
    let status = if actual >= minimum { "Meets" } else { "Below" };
    format!("{actual} / {minimum} DCLK ({status})")
}

fn ddr4_power_and_zq_check_rows(bases: [Option<u64>; 2], rate: Option<f64>) -> Vec<Row> {
    // JESD79-4C tables 169–170 specify these DDR4 limits in DRAM clocks.
    let field = |name, register, start, width, minimum| {
        channel_row(
            name, "Timing Checks", "Timings", "Right",
            bases.map(|base| base.map(|base| FieldRead::new(base + register, start, width))),
            Formula::func(move |value| ddr4_timing_comparison(value as u32, minimum)),
        )
    };
    let mut rows = vec![
        field("tZQCS Minimum Check", ZQ_CALIBRATION, 10, 10, 128),
        field("tZQOPER Minimum Check", SELF_REFRESH_TIMING, 16, 10, 512),
        field("tCPDED Minimum Check", SCHEDULER, 12, 3, 4),
    ];
    // The read rule is RL + 5. Use controller CL as the floor for RL.
    rows.push(ddr4_power_down_floor_row(bases, "tRDPDEN Lower Bound", 16, |base| {
        let cl = (populated_register(base, ODT_TIMING)? >> 16) & 0x1f;
        (cl >= 5).then_some(cl + 5)
    }));
    if let Some(rate) = rate.filter(|rate| (1600.0..=3200.0).contains(&rate.round())) {
        let minimum = if rate.round() >= 2133.0 { 2 } else { 1 };
        rows.push(field("tPRPDEN Minimum Check", POWER_DOWN, 14, 2, minimum));
        let write_recovery = ddr4_cycles(rate, 15.0);
        // For BL8 or on-the-fly BC4, the write rule is WL + 4 + tWR.
        // MR2 CWL excludes possible additive and parity latency.
        rows.push(ddr4_power_down_floor_row(bases, "tWRPDEN BL8 Lower Bound", 24, move |base| {
            let cwl = ddr4_mode_field(ddr4_mr2_shadow(base)?, 3, 3, DDR4_MR_CWL)?.parse::<u32>().ok()?;
            Some(cwl + 4 + write_recovery)
        }));
    }
    rows
}

fn ddr4_power_down_floor_row(
    bases: [Option<u64>; 2], name: &str, start: u32,
    minimum: impl Fn(u64) -> Option<u32> + Copy + Send + Sync + 'static,
) -> Row {
    let side = |base: Option<u64>, label| {
        Side::value(Value::lazy(move || {
            let base = base?;
            let programmed = (populated_register(base, POWER_DOWN)? >> start) & 0x7f;
            let floor = minimum(base)?;
            let status = if programmed >= floor { "At or above floor" } else { "Below floor" };
            Some(format!("{programmed} / {floor} DCLK ({status})"))
        })).named(label)
    };
    Row::new(name, "Timing Checks", "Timings", "Right")
        .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
}

fn exit_margin_cycles(timing: u32) -> u32 {
    // The Z270E MRC encodes the normal exit margin above tRFC as cycles minus eight.
    8 + ((timing >> 12) & 0xf)
}

fn self_refresh_exit_margin(base: u64) -> Option<u32> {
    Some(exit_margin_cycles(populated_register(base, SELF_REFRESH_TIMING)?))
}

fn maximum_refresh_cycles(base: u64) -> Option<u32> {
    let blocks = populated_register(base, REFRESH_POLICY)? >> 25;
    (blocks != 0).then_some(blocks * 1024)
}

fn refresh_priority_rows(bases: [Option<u64>; 2], rate: Option<f64>) -> [Row; 4] {
    // Intel 332688/335196, TC at 4238h. Unlike the later controllers,
    // bits 24:16 are reserved. Watermarks count nominal tREFI intervals.
    let rate = rate.filter(|r| r.is_finite() && *r > 0.0);
    let row = |name, render: fn(u64, u32, Option<f64>) -> Option<String>| {
        let side = |base: Option<u64>, label| {
            Side::value(Value::lazy(move || {
                let base = base?;
                render(base, populated_register(base, REFRESH_POLICY)?, rate)
            })).named(label)
        };
        Row::new(name, "Refresh timings", "Timings", "Right")
            .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
    };
    fn threshold(base: u64, count: u32, rate: Option<f64>) -> Option<String> {
        let interval = populated_register(base, REFRESH_TIMING)? & 0xffff;
        if interval == 0 || count == 0 {
            return None;
        }
        let cycles = interval * count;
        Some(match rate {
            Some(rate) => format!("{cycles} DCLK ({:.2} µs)", f64::from(cycles) * 2.0 / rate),
            None => format!("{cycles} DCLK"),
        })
    }
    [
        row("Rank Idle", |_, policy, rate| {
            let idle = policy & 0xff;
            Some(match rate {
                Some(rate) => format!("{idle} DCLK ({:.2} ns)", f64::from(idle) * 2000.0 / rate),
                None => format!("{idle} DCLK"),
            })
        }),
        row("Nominal High-priority Refresh", |base, policy, rate| threshold(base, (policy >> 8) & 15, rate)),
        row("Nominal Panic Refresh", |base, policy, rate| threshold(base, (policy >> 12) & 15, rate)),
        row("Refresh Priority Check", |_, policy, _| {
            let high = (policy >> 8) & 15;
            let panic = (policy >> 12) & 15;
            let result = match (high, panic) {
                (_, 10..) => "Panic above limit",
                (0, _) | (_, 0) => return None,
                (h, p) if h > p => "High after panic",
                (h, p) if h == p => "Same threshold",
                _ => "High before panic",
            };
            Some(format!("{high} / {panic} ({result})"))
        }),
    ]
}

fn derived_refresh_rows(bases: [Option<u64>; 2], data_rate: Option<f64>) -> [Row; 5] {
    let row = |name, decode: fn(u64, Option<f64>) -> Option<String>| {
        let side = |base: Option<u64>, label| {
            Side::value(Value::lazy(move || decode(base?, data_rate))).named(label)
        };
        Row::new(name, "Refresh timings", "Timings", "Right")
            .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
    };
    [
        row("tXSR", |base, rate| {
            let trfc = (populated_register(base, REFRESH_TIMING)? >> 16) & 0x3ff;
            if trfc == 0 {
                return None;
            }
            let cycles = trfc + self_refresh_exit_margin(base)?;
            Some(match rate {
                Some(rate) => format!("{cycles} DCLK ({:.2} ns)", f64::from(cycles) * 2000.0 / rate),
                None => format!("{cycles} DCLK"),
            })
        }).with_display_name("tXSR (normal exit)"),
        row("ZQCS Interval", |base, rate| {
            // Intel 615212 documents this field in units of 128 tREFI.
            let period = populated_register(base, ZQ_CALIBRATION)? & 0x3ff;
            if period < 2 {
                return None;
            }
            let intervals = period * 128;
            let elapsed_ms = rate.and_then(|rate| {
                let trefi = populated_register(base, REFRESH_TIMING)? & 0xffff;
                (trefi != 0).then(|| f64::from(intervals) * f64::from(trefi) / (500.0 * rate))
            });
            Some(match elapsed_ms {
                Some(ms) => format!("{intervals} × tREFI ({ms:.2} ms)"),
                None => format!("{intervals} × tREFI"),
            })
        }).with_display_name("ZQCS Interval (nominal)"),
        row("Nominal Refresh Cadence", |base, rate| {
            let trefi = populated_register(base, REFRESH_TIMING)? & 0xffff;
            let dclk_khz = rate? * 500.0;
            (trefi != 0).then(|| format!("{:.2} kHz", dclk_khz / f64::from(trefi)))
        }),
        row("Nominal Refresh Recovery Share", |base, _| {
            let raw = populated_register(base, REFRESH_TIMING)?;
            let trefi = raw & 0xffff;
            let trfc = (raw >> 16) & 0x3ff;
            (trefi != 0 && trfc != 0).then(|| format!("{:.2} %", f64::from(trfc) * 100.0 / f64::from(trefi)))
        }),
        row("Max Refresh Interval Time", |base, rate| {
            let cycles = maximum_refresh_cycles(base)?;
            Some(format!("{:.2} µs", f64::from(cycles) * 2.0 / rate?))
        }),
    ]
}

fn on_off() -> Formula {
    Formula::map(&[(0, "Disabled"), (1, "Enabled")])
}

fn ddr4_mr2_shadow(base: u64) -> Option<u32> {
    // The Z270E firmware's Intel memory initialization copies MR2[13:0]
    // here immediately before issuing the MR2 command. Bits 14 and 15
    // are separate per-slot flags (fff97351), outside the DDR4 payload.
    let word = populated_register(base, DDR4_MR2_SHADOW)?;
    let timing = populated_register(base, ODT_TIMING)?;
    (word & 0x2107 == 0 && (timing >> 21) & 0x1f >= 5).then_some(word & 0x3fff)
}

fn ddr4_mode_field(raw: u32, start: u32, width: u32, table: Table) -> Option<&'static str> {
    let code = u64::from((raw >> start) & ((1 << width) - 1));
    table.iter().find_map(|&(value, text)| (code == value).then_some(text))
}

// Display the address bus in descending order, grouped like the hex payload.
// The PDA port only carries A12..A0. Never pad a missing bit with zero.
fn mr_address_bits(word: u32, known: u32) -> String {
    let mut text = String::with_capacity(17);
    for bit in (0..14).rev() {
        if matches!(bit, 11 | 7 | 3) { text.push(' '); }
        text.push(match (known & (1 << bit), word & (1 << bit)) {
            (0, _) => '?',
            (_, 0) => '0',
            _ => '1',
        });
    }
    text
}

fn mr_bit_row(mut row: Row, note: &str) -> Row {
    let source = row.extra_str("advanced_details").unwrap_or_default();
    let details = format!("{source}\n{note} A13 through A0, most significant first. ? marks an unknown bit.").trim().to_owned();
    row.extra.insert("advanced_details".into(), Extra::Str(details));
    row.with_extra("mr_bits", Extra::Bool(true))
}

// Compare only fields established by the cold path. Staged words have
// already been restored to logical order by the rank buffer decoder.
fn mr_init_difference(mr: u64, word: u32, rate: Option<u32>) -> Option<String> {
    let (reference, known) = z270e_init_word(mr, rate)?;
    let changed = (word ^ reference) & known;
    if changed == 0 { return Some("Known bits match".into()) }
    let mut fields = Vec::new();
    let mut remaining = changed;
    for &(name, register, start, width, _) in DDR4_MISC_MODE_REGISTER_FIELDS.iter()
        .chain(DDR4_ADVANCED_MODE_REGISTER_FIELDS)
        .chain([&("RON", 1, 1, 2, None), &("tCCD_L", 6, 10, 3, None)])
    {
        let bits = ((1 << width) - 1) << start;
        if register == mr && changed & bits != 0 && known & bits == bits {
            fields.push(name);
            remaining &= !bits;
        }
    }
    if remaining != 0 { fields.push("Other bits"); }
    Some(format!("0x{changed:04X} {}", fields.join(", ")))
}

// STRIX Z270E 1302 SiliconPreMem, non-restore path at fff8adc8.
// (Command bits, known mask). Never decode an unknown bit as a default zero.
fn z270e_init_word(mr: u64, rate: Option<u32>) -> Option<(u32, u32)> {
    match mr {
        0 => Some((0x100, 0x18b)), // DLL reset command, no CL or WR/RTP
        // fff7bb1b builds the word from zero-extended arguments. TDQS
        // remains clear when fff7a74e replaces just RTT_NOM [10:8].
        1 => Some((1, 0x189f)),
        // fff8ae99 supplies CRC=0. fff7ba50 sets both LP ASR bits on
        // the non-restore path. CWL and termination are selected separately.
        2 => Some((0xc0, 0x10c0)),
        3 => Some(match rate {
            None => (0, 0x19ff),
            Some(0..=1600) => (0, 0x1fff),
            Some(1601..=2400) => (1 << 9, 0x1fff),
            Some(_) => (2 << 9, 0x1fff),
        }),
        // fff7a0bf starts with only A1 from the first (zero) argument.
        // A5 and A13 remain clear. A3 depends on private thermal policy.
        4 => Some((0, 0x3ff6)),
        // Desktop Kaby Lake (906e0) takes the A5=0 path at fff7b75e.
        // Exclude error commands and the separately selected RTT_PARK.
        5 => Some((0, 0x1e27)),
        // fff8ae4b pushes three zeros for A7, A6 and A5:0. The restore
        // branch at fff7a016 can substitute a previously trained word.
        6 => Some(match rate {
            Some(rate) => (z270e_mr6_tccd_code(rate) << 10, 0x1cff),
            None => (0, 0xff),
        }),
        _ => None,
    }
}

// STRIX Z270E 1302 SiliconPreMem. The two-slot DDR4 branch at fff7a7a9
// indexes fffa83c0 by slot * 6 + population (fff7b271). Triplets below
// are MR2 WR, MR1 NOM and MR5 PARK codes after the firmware encoders
// fff7a661, fff7a70d and fff7a6a9. The last code precedes the PARK override.
fn z270e_rtt_codes(ranks: [u32; 2], slot: usize) -> Option<[u32; 3]> {
    const CODES: [[[u32; 3]; 6]; 2] = [
        [[4, 0, 4], [4, 0, 4], [2, 5, 0], [2, 3, 4], [2, 5, 2], [2, 1, 2]],
        [[4, 0, 4], [4, 0, 4], [2, 5, 0], [2, 5, 4], [2, 3, 2], [2, 1, 2]],
    ];
    if *ranks.get(slot)? == 0 { return None }
    let index = match ranks {
        [1, 0] | [0, 1] => 0,
        [2, 0] | [0, 2] => 1,
        [1, 1] => 2,
        [1, 2] => 3,
        [2, 1] => 4,
        [2, 2] => 5,
        _ => return None,
    };
    Some(CODES[slot][index])
}

// BIOS 1302 fff93ff3..fff94028 copies MrcData[2473] bit 0 to
// 3a28[1]. It allows 3a28[0] only when the entire byte is zero.
// The very same byte forces RTT_PARK off at fff7b8d6. Both bits
// can be cleared temporarily at fff84147, then restored at fff84993.
fn z270e_park_override(base: u64) -> Option<bool> {
    let control = populated_register(base, DATA_CLOCK_BUFFER_COMP)?;
    match control & 0x0080_0003 {
        0x0080_0001 => Some(false),
        0x0080_0002 => Some(true),
        _ => None,
    }
}

// SiliconPreMem fff96767..fff96810 stores profile CWL minus one in
// TC_ODT for DDR4. The extra decrement is LPDDR only. fff7b9c7 uses
// the original profile CWL for MR2. Do not round unencodable inputs.
fn z270e_mr2_candidate(controller: u32, wr: u32) -> Option<u32> {
    let cwl = controller.checked_add(1)?;
    let code = DDR4_MR_CWL.iter().find(|(_, text)| text.parse::<u32>() == Ok(cwl))?.0 as u32;
    if wr > 4 { return None }
    let (fixed, _) = z270e_init_word(2, None)?;
    Some(fixed | (code << 3) | (wr << 9))
}

fn z270e_mr2_difference(expected: u32, shadow: u32) -> String {
    let diff = expected ^ shadow;
    if diff == 0 { return "Match".into() }
    [(0x38, "CWL"), (0xc0, "ASR"), (0xe00, "RTT WR"), (0x1000, "CRC")]
        .into_iter().filter_map(|(mask, name)| (diff & mask != 0).then_some(name))
        .collect::<Vec<_>>().join(", ")
}

fn z270e_rtt_rows(base: u64, bases: [Option<u64>; 2], ranks: [[u32; 2]; 2]) -> Vec<Row> {
    let verified = [0, 1].map(|ch| {
        let occupied = populated_register(bases[ch]?, RANK_OCCUPANCY)? & 0xf;
        (occupied == expected_rank_mask(ranks[ch])).then_some(ranks[ch])
    });
    let mut rows = Vec::new();
    for slot in 0..2 {
        let codes = verified.map(|r| z270e_rtt_codes(r?, slot));
        if codes == [None, None] { continue }
        for (field, (mr, name)) in [(2, "MR2 RTT WR"), (1, "MR1 RTT Nom"), (5, "MR5 RTT Park"), (2, "MR2 WR vs Shadow")].into_iter().enumerate() {
            let side = |ch: usize, label| {
                let code = codes[ch];
                let base = bases[ch];
                Side::value(Value::lazy(move || {
                    let codes = code?;
                    if field == 3 {
                        let actual = (ddr4_mr2_shadow(base?)? >> 9) & 7;
                        return Some(match actual {
                            5..=7 => "Reserved shadow".into(),
                            _ if actual == codes[0] => "Match".into(),
                            _ => "Differs".into(),
                        });
                    }
                    let table = if field == 0 { DDR4_RTT_WR_LIVE_FORMULA } else { DDR4_RTT_NOM_PARK_FORMULA };
                    let text = ddr4_mode_field(codes[field], 0, 3, table)?;
                    Some(if field == 2 && codes[field] != 0 { format!("{text} or OFF") } else { text.into() })
                })).named(label)
            };
            rows.push(Row::new(format!("BIOS DIMM {slot} Init Reference {name}"),
                format!("DIMM {slot} RTT BIOS Init Reference"), "Training", "Right")
                .with_extra("mr_number", Extra::Int(mr))
                .with_extra("mr_source", Extra::Str(if field == 3 { "comparison" } else { "bios" }.into()))
                .with_display_name(name)
                .with_sides(side(0, "ChA"), side(1, "ChB"))
                .with_extra("dimm_slot", Extra::Int(slot as i64))
                .with_extra("advanced_details", Extra::Str(
                    "STRIX Z270E BIOS 1302 two-slot cold init table. Firmware can disable PARK. Only the channel MR2 shadow is live. Restore or later training can change termination.".into())));
        }
        // fff8aeac passes DLL enable and four zeros. fff7bc42 selects
        // the slot's NOM code, which replaces A10:8 at fff7a758.
        let nominal = |ch: usize, label| {
            let code = codes[ch];
            Side::value(Value::lazy(move || {
                let [_, nom, _] = code?;
                Some(format!("0x{:04X} (A10:8={nom:03b})", 1 | (nom << 8)))
            })).named(label)
        };
        rows.push(Row::new(format!("DIMM {slot} MR1 BIOS Word"), "MR1 Cold Init Reference", "Training", "Left")
            .with_extra("mr_number", Extra::Int(1))
            .with_extra("mr_source", Extra::Str("bios".into()))
            .with_extra("mr_word", Extra::Bool(true))
            .with_extra("dimm_slot", Extra::Int(slot as i64))
            .with_extra("advanced_details", Extra::Str(
                "BIOS 1302 cold MR1 command with DLL enabled and RTT_NOM from the two-slot population table. Restore and training can change it.".into()))
            .with_sides(nominal(0, "ChA"), nominal(1, "ChB")));
        let park = |ch: usize, label| {
            let channel = bases[ch];
            let codes = codes[ch];
            Side::value(Value::lazy(move || {
                let [wr, _, park] = codes?;
                // A different WR code weakens the cold-table assumption.
                if (ddr4_mr2_shadow(channel?)? >> 9) & 7 != wr { return None }
                let code = if z270e_park_override(base)? { 0 } else { park };
                let text = ddr4_mode_field(code, 0, 3, DDR4_RTT_NOM_PARK_FORMULA)?;
                // fff8ae61 supplies zero for A3/A4 (clear commands).
                // These command bits cannot establish live error status.
                Some(format!("0x{:04X} {text} (A8:6={code:03b})", code << 6))
            })).named(label)
        };
        rows.push(Row::new(format!("DIMM {slot} MR5 RTT Park Estimate"),
            "MR5 Cold Init Estimates", "Training", "Right")
            .with_extra("mr_number", Extra::Int(5))
            .with_extra("mr_word", Extra::Bool(true))
            .with_extra("mr_source", Extra::Str("estimate".into()))
            .with_extra("dimm_slot", Extra::Int(slot as i64))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .with_extra("advanced_details", Extra::Str(
                "BIOS 1302 cold RTT_PARK estimate from DIMM population and MCHBAR + 0x3A28[1:0]. Requires matching MR2 RTT_WR. Later training or restore may differ. No live MR5 read.".into()))
            .with_sides(park(0, "ChA"), park(1, "ChB")));
        for (name, source) in [("MR2 Cold Init Estimate", "estimate"), ("MR2 Differences vs Shadow", "comparison")] {
            let side = |ch: usize, label| {
                let channel = bases[ch];
                let codes = codes[ch];
                Side::value(Value::lazy(move || {
                    let base = channel?;
                    let cwl = controller_cwl(base)?;
                    let expected = z270e_mr2_candidate(cwl, codes?[0])?;
                    if source == "estimate" {
                        return Some(format!("0x{expected:04X} (CWL {})", cwl + 1));
                    }
                    Some(z270e_mr2_difference(expected, ddr4_mr2_shadow(base)?))
                })).named(label)
            };
            rows.push(Row::new(format!("DIMM {slot} {name}"), "MR2 Cold Init Check", "Training", "Right")
                .with_extra("mr_number", Extra::Int(2))
                .with_extra("mr_source", Extra::Str(source.into()))
                .with_extra("mr_word", Extra::Bool(source == "estimate"))
                .with_extra("dimm_slot", Extra::Int(slot as i64))
                .with_extra("hide_when_blank", Extra::Bool(true))
                .with_extra("advanced_details", Extra::Str(
                    "BIOS 1302 cold command using controller CWL + 1, slot RTT_WR, automatic self-refresh and CRC off. Differences list fields against the shared channel shadow. Restore or later training may differ.".into()))
                .with_sides(side(0, "ChA"), side(1, "ChB")));
        }
    }
    rows
}

// Replay the 1302 cold-start encoder with *estimated* timing inputs.
// This firmware has only 16 CL entries (fffa842c). Index 12 is empty.
fn z270e_mr0_candidate(rate: u32, cl: u32, wr: u32, rtp: u32) -> String {
    const CL: [u32; 16] = [9, 10, 11, 12, 13, 14, 15, 16, 18, 20, 22, 24, 0, 17, 19, 21];
    let Some(index) = CL.iter().position(|&v| v != 0 && v == cl) else {
        return format!("CL{cl} absent from BIOS table");
    };
    // fff7a4ca checks these inputs up to 0x8a2 MT/s. Higher rates
    // bypass the check, but the encoder still has only three WR bits.
    if rate <= 0x8a2 && (!matches!(wr, 10 | 12 | 14 | 16 | 18 | 20 | 24) || wr != 2 * rtp) {
        return "WR/RTP rejected by BIOS rule".into();
    }
    if wr < 10 { return "WR below table".into() }
    let wr_code = if wr <= 20 { (wr - 10) / 2 } else { (wr >> 2) & 7 };
    let Some(&(_, pair)) = DDR4_MR_WR_RTP.iter().find(|&&(code, _)| code == u64::from(wr_code)) else {
        return "Unknown WR code".into();
    };
    if pair != (wr, rtp) {
        return format!("Encodes {} / {} instead", pair.0, pair.1);
    }
    let cl_code = index as u32;
    let word = 0x100 | ((cl_code & 1) << 2) | ((cl_code >> 1) << 4) | (wr_code << 9);
    format!("0x{word:04X} (CL{cl}, {wr} / {rtp})")
}

fn z270e_mr4_refresh_reference(base: u64) -> Row {
    // SiliconPreMem fff7a0dd tests offsets 3965/3966 relative to
    // MrcOutput (+249e). fff7c741 tests those same bytes at 5e03/5e04
    // relative to MrcData to program DDR_PTM_CTL[8] on DDR4.
    Row::new("MR4 Temp Ctrl Refresh Estimate", "MR4 Init vs Controller", "Training", "Left")
        .with_extra("mr_number", Extra::Int(4))
        .with_extra("mr_word", Extra::Bool(true))
        .with_extra("mr_source", Extra::Str("estimate".into()))
        .with_extra("advanced_details", Extra::Str(
            "STRIX Z270E BIOS 1302 cold MR4 A3 estimate from locked MCHBAR + 0x5880 [8]. Restore and later MRS commands can differ. No live MR4 read.".into()))
        .with_lazy(move || {
            let control = populated_register(base, DDR_THERMAL_CONTROL)?;
            if control & (1 << 5) == 0 { return None }
            let enabled = control & DDR4_TEMPERATURE_CONTROLLED_REFRESH != 0;
            Some(if enabled { "0x0008 Enabled (A3=1)" } else { "0x0000 Disabled (A3=0)" }.into())
        })
}

fn z270e_init_rows(bases: [Option<u64>; 2], clock: Option<MemoryClock>) -> Vec<Row> {
    let rate = clock.filter(|c| !matches!(c, MemoryClock::Smbios(_))).map(|c| c.mts().round() as u32);
    let ron = ("RON", 1, 1, 2, Some(DDR4_RON_LIVE_FORMULA));
    let tccd = ("tCCD_L", 6, 10, 3, None);
    let mut rows = Vec::new();
    for &(name, mr, start, width, table) in DDR4_MISC_MODE_REGISTER_FIELDS.iter()
        .chain(DDR4_ADVANCED_MODE_REGISTER_FIELDS).chain([&ron, &tccd])
    {
        let Some((word, known)) = z270e_init_word(mr, rate) else { continue };
        let bits = ((1 << width) - 1) << start;
        if known & bits != bits { continue }
        let code = (word & bits) >> start;
        let value = match table {
            Some(t) => {
                let Some(text) = ddr4_mode_field(word, start, width, t) else { continue };
                text.to_owned()
            }
            None if (mr, start) == (6, 10) => format!("{} DCLK", code + 4),
            None => code.to_string(),
        };
        let column = if matches!(mr, 0 | 1 | 5) { "Left" } else { "Right" };
        rows.push(Row::new(format!("BIOS MR{mr} Init Reference {name}"), format!("MR{mr} BIOS Init Reference"), "Training", column)
            .with_extra("mr_number", Extra::Int(mr as i64))
            .with_extra("mr_source", Extra::Str("bios".into()))
            .with_display_name(name).with_value(value)
            .with_extra("advanced_details", Extra::Str(format!(
                "STRIX Z270E BIOS 1302 cold init MR{mr}[{}:{start}]\nReference only. Restore or later training can change this value.",
                start + width - 1))));
    }
    // The shared tables separate basic and advanced fields. Keep one heading per MR.
    rows.sort_by(|a, b| a.category.cmp(&b.category));
    for mr in 0..=6 {
        let Some((word, known)) = z270e_init_word(mr, rate) else { continue };
        let row = Row::new(format!("MR{mr} Cold A13–A0"), "BIOS 1302 Known Bits", "Training", "Left")
            .with_extra("mr_number", Extra::Int(mr as i64))
            .with_extra("mr_source", Extra::Str("bios".into()))
            .with_value(mr_address_bits(word, known));
        rows.push(mr_bit_row(row, &format!("Cold initialization reference only. Known mask 0x{known:04X}.")));
    }
    if let Some(rate) = rate {
        // Only the speed-dependent fields vary in these cold commands.
        // In particular MR6 here precedes Vref training and restore.
        for mr in [3, 6] {
            let Some((word, _)) = z270e_init_word(mr, Some(rate)) else { continue };
            rows.push(Row::new(format!("MR{mr} BIOS Word"), "Cold Init Command References", "Training", "Left")
                .with_extra("mr_number", Extra::Int(mr as i64))
                .with_extra("mr_source", Extra::Str("bios".into()))
                .with_extra("mr_word", Extra::Bool(true))
                .with_extra("advanced_details", Extra::Str(format!(
                    "BIOS 1302 cold MR{mr} command at {rate} MT/s before Vref training. Restore or later commands can differ.")))
                .with_value(format!("0x{word:04X}")));
        }
        rows.push(odt_timing_row("MR0 Cold Init Estimate", "MR0 BIOS Comparison", bases, move |base, raw| {
            let (wr, rtp) = mr2_recovery(base, 4)?;
            if rtp < 6 { return None }
            Some(z270e_mr0_candidate(rate, (raw >> 16) & 31, wr, rtp))
        }).with_extra("mr_number", Extra::Int(0))
          .with_extra("mr_word", Extra::Bool(true))
          .with_extra("mr_source", Extra::Str("estimate".into()))
          .with_extra("advanced_details", Extra::Str(
            "BIOS 1302 encoder with controller CL, tRDPRE and estimated BL8 tWR from MR2 CWL. Assumes AL and parity latency zero. Includes DLL reset. No live MR0 read.".into())));
    }
    let (expected, mask) = z270e_init_word(2, rate).unwrap();
    rows.push(mr2_display(Row::new("MR2 Shadow vs Cold XOR", "MR2 BIOS Comparison", "Training", "Left"),
        bases, 0, 14, move |word| mr_init_difference(2, word, rate))
        .with_extra("mr_bits", Extra::Bool(true))
        .with_extra("mr_number", Extra::Int(2))
        .with_extra("mr_source", Extra::Str("comparison".into()))
        .with_extra("advanced_details", Extra::Str(
            "MR2 shadow XOR BIOS 1302 cold reference. Only ASR and CRC are known in this reference. CWL and RTT WR are selected separately.".into())));
    rows.push(mr2_display(Row::new("MR2 ASR and CRC vs BIOS", "MR2 BIOS Comparison", "Training", "Left"),
        bases, 0, 14, move |raw| Some(match (raw ^ expected) & mask {
            0 => "Both match",
            0x1000 => "CRC differs",
            diff if diff & 0x1000 == 0 => "ASR differs",
            _ => "Both differ",
        }.into())).with_extra("mr_number", Extra::Int(2))
            .with_extra("mr_source", Extra::Str("comparison".into())));
    let group = "MR4 Init vs Controller";
    rows.push(channel_row("MR4 Init vs Controller tCAL", group, "Training", "Left",
        bases.map(|base| base.map(|b| FieldRead::new(b + SCHEDULER, 29, 3))),
        Formula::map(&[(0, "Both disabled"), (3, "Off vs 3"), (4, "Off vs 4"), (5, "Off vs 5")]))
        .with_extra("mr_number", Extra::Int(4))
        .with_extra("mr_source", Extra::Str("comparison".into())));
    if let Some(rate) = rate.filter(|&r| write_preamble_options(r, 0).is_some()) {
        rows.push(odt_timing_row("MR4 Init vs CWL Table", group, bases, move |base, _| {
            let cwl = ddr4_mode_field(ddr4_mr2_shadow(base)?, 3, 3, DDR4_MR_CWL)?.parse().ok()?;
            Some(format!("1 vs {}", write_preamble_options(rate, cwl)?))
        }).with_extra("mr_number", Extra::Int(4))
            .with_extra("mr_source", Extra::Str("comparison".into())));
    }
    rows
}

fn mr2_row(row: Row, bases: [Option<u64>; 2], start: u32, width: u32, table: Table) -> Row {
    mr2_display(row, bases, start, width, move |word| {
        ddr4_mode_field(word, start, width, table).map(str::to_string)
    })
}

fn mr2_display(
    row: Row, bases: [Option<u64>; 2], start: u32, width: u32,
    render: impl Fn(u32) -> Option<String> + Send + Sync + Copy + 'static,
) -> Row {
    let mut source = String::from("DDR4 MR2 shadow");
    for (index, label) in ["ChA", "ChB"].into_iter().enumerate() {
        if bases[index].is_some() {
            let field = describe_field(DDR4_MR2_SHADOW + index as u64 * CHANNEL_STRIDE, start, width);
            source.push_str(&format!("\n{label}  {field}"));
        }
    }
    let row = row.with_extra("mr2_source", Extra::Str(source));
    let side = |base: Option<u64>, label| {
        Side::value(Value::lazy(move || {
            render(ddr4_mr2_shadow(base?)?)
        })).named(label)
    };
    row.with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
}

// Match timing constraints against the same DDR4 tables used to decode
// newer Intel shadows. Multiple commands can satisfy those constraints,
// so these rows never supply MR payloads or replace the scheduler timings.
fn mr_timing_matches(bases: [Option<u64>; 2]) -> [Row; 4] {
    let row = |mr, name, details: &str, read: fn(u64) -> Option<String>| {
        let side = |base: Option<u64>, label| Side::value(Value::lazy(move || read(base?))).named(label);
        Row::new(name, "MR Code Matches (calculated)", "Training", "Left")
            .with_extra("mr_number", Extra::Int(mr))
            .with_extra("mr_source", Extra::Str("comparison".into()))
            .with_extra("advanced_details", Extra::Str(format!("{details}\nTable comparison only. No live MR0 or MR6 read.")))
            .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
    };
    fn recovery(base: u64, burst_clocks: u32) -> Option<String> {
        let (wr, rtp) = mr2_recovery(base, burst_clocks)?;
        if rtp < 6 { return None }
        let code = DDR4_MR_WR_RTP.iter().find(|&&(_, pair)| pair == (wr, rtp));
        let result = code.map_or_else(|| "no match".into(), |(code, _)| format!("{code:04b}"));
        Some(format!("{wr} / {rtp} → {result}"))
    }
    [
        row(0, "MR0 CL from IMC", "MR0 A12,A6:A4,A2 for the controller CAS latency.", |base| {
            let cl = (populated_register(base, ODT_TIMING)? >> 16) & 0x1f;
            if cl < 5 { return None }
            let code = DDR4_MR_CAS_LATENCY.iter().find(|&&(_, text)| text.parse::<u32>() == Ok(cl));
            Some(code.map_or_else(|| format!("CL{cl} → no match"), |(code, _)| format!("CL{cl} → {code:05b}")))
        }),
        row(0, "MR0 WR/RTP BL8",
            "MR0 A13,A11:A9. tWRPRE − MR2 CWL − 4, paired with tRDPRE. BL8 or BC4 on the fly, AL and parity latency zero.",
            |base| recovery(base, 4)),
        row(0, "MR0 WR/RTP fixed BC4",
            "MR0 A13,A11:A9. tWRPRE − MR2 CWL − 2, paired with tRDPRE. Fixed BC4, AL and parity latency zero.",
            |base| recovery(base, 2)),
        row(6, "MR6 tCCD_L from IMC", "MR6 A12:A10 for the shorter of tRDRD_sg and tWRWR_sg.", |base| {
            let delay = cas_spacing(base, 0)?;
            let code = DDR4_TCCD_L.iter().find(|&&(_, clocks)| clocks == u64::from(delay));
            Some(code.map_or_else(|| format!("{delay} → no match"), |(code, _)| format!("{delay} → {code:03b}")))
        }),
    ]
}

fn mr2_training_rows(bases: [Option<u64>; 2]) -> [Row; 6] {
    let row = |name| Row::new(name, "DDR4 MR2 Shadow", "Training", "Right")
        .with_extra("mr_number", Extra::Int(2))
        .with_extra("mr_source", Extra::Str("shadow".into()));
    [
        mr2_display(row("MR2 Payload").with_extra("mr_word", Extra::Bool(true)),
            bases, 0, 14, |word| Some(format!("0x{word:04X}"))),
        mr2_row(row("MR2 CAS Write Latency"), bases, 3, 3, DDR4_MR_CWL),
        mr2_row(row("RTT WR"), bases, 9, 3, DDR4_RTT_WR_LIVE_FORMULA),
        mr2_row(row("Low-power Auto Self Refresh"), bases, 6, 2, DDR4_MR_LP_ASR),
        mr2_row(row("DRAM Write CRC"), bases, 12, 1, DDR4_MR_SWITCH),
        mr_bit_row(mr2_display(row("MR2 Shadow A13–A0"), bases, 0, 14,
            |word| Some(mr_address_bits(word, 0x3fff))), "Controller shadow without the slot flags."),
    ]
}

fn odt_timing_row(
    name: &str, category: &str, bases: [Option<u64>; 2],
    read: impl Fn(u64, u32) -> Option<String> + Copy + Send + Sync + 'static,
) -> Row {
    let side = |base: Option<u64>, label| {
        Side::value(Value::lazy(move || {
            let base = base?;
            let raw = populated_register(base, ODT_TIMING)?;
            let tcl = u64::from((raw >> 16) & 0x1f);
            let tcwl = u64::from((raw >> 21) & 0x1f);
            if tcl < 5 || tcwl < 5 {
                return None;
            }
            read(base, raw)
        })).named(label)
    };
    Row::new(name, category, "Training", "Left")
        .with_sides(side(bases[0], "ChA"), side(bases[1], "ChB"))
}

fn odt_pin_window(raw: u32) -> (u32, u32) {
    let start = (raw >> 4) & 7;
    (start, start + 6 + (raw & 7))
}

// JESD79-4C Table 21. MR2 encodes CWL, while the actual preamble
// selector lives in MR4. The second CWL set can match either preamble.
fn write_preamble_options(rate: u32, cwl: u32) -> Option<&'static str> {
    let (short, long, second) = match rate {
        1600 => (9, None, 11),
        1866 | 1867 => (10, None, 12),
        2133 => (11, None, 14),
        2400 => (12, Some(14), 16),
        2666 | 2667 => (14, Some(16), 18),
        2933 | 3200 => (16, Some(18), 20),
        _ => return None,
    };
    Some(if cwl == short || (long.is_none() && cwl == second) {
        "1 tCK"
    } else if Some(cwl) == long {
        "2 tCK"
    } else if cwl == second {
        "1 or 2 tCK"
    } else {
        "Outside CWL table"
    })
}

fn write_odt_window(mr2: u32, burst_duration: u32, preamble: u32) -> Option<String> {
    match (mr2 >> 9) & 7 {
        0 => return Some("Disabled".into()),
        1..=4 => {}
        _ => return None,
    }
    let cwl = ddr4_mode_field(mr2, 3, 3, DDR4_MR_CWL)?.parse::<u32>().ok()?;
    // Table 111. With AL=PL=0, the longer preamble advances the
    // start by one clock. The release time is independent of preamble.
    let start = cwl - 1 - preamble;
    let stop = cwl - 2 + if mr2 & (1 << 12) == 0 { burst_duration } else { 7 };
    Some(format!("{start}–{stop} DCLK"))
}

fn preamble_rows(bases: [Option<u64>; 2], clock: Option<MemoryClock>) -> Vec<Row> {
    let Some(clock @ (MemoryClock::SystemAgent(_) | MemoryClock::Mrc(_))) = clock else {
        return Vec::new();
    };
    let rate = clock.mts().round() as u32;
    if !matches!(rate, 1600 | 1866 | 1867 | 2133 | 2400 | 2666 | 2667 | 2933 | 3200) {
        return Vec::new();
    }
    let mut rows = vec![odt_timing_row("Write Preamble Options (CWL)", "DDR4 Preamble Reference", bases, move |base, _| {
        let cwl = ddr4_mode_field(ddr4_mr2_shadow(base)?, 3, 3, DDR4_MR_CWL)?.parse().ok()?;
        write_preamble_options(rate, cwl).map(str::to_owned)
    })];
    if !matches!(rate, 2400 | 2666 | 2667 | 2933 | 3200) {
        return rows;
    }
    let group = "Nominal ODT (2 tCK Preamble)";
    rows.push(odt_timing_row("Direct ODT On / Off (2 tCK)", group, bases, |base, _| {
        let mr2 = ddr4_mr2_shadow(base)?;
        let cwl = ddr4_mode_field(mr2, 3, 3, DDR4_MR_CWL)?.parse::<u32>().ok()?;
        (mr2 & (1 << 12) == 0).then(|| format!("{} DCLK", cwl - 3))
    }));
    for (name, duration) in [("RTT(WR) BC4 (2 tCK)", 4), ("RTT(WR) BL8 (2 tCK)", 6)] {
        rows.push(odt_timing_row(name, group, bases, move |base, _| {
            write_odt_window(ddr4_mr2_shadow(base)?, duration, 2)
        }));
    }
    // Table 109. MR4 selects the read preamble independently of write.
    for (name, duration) in [("Read ODT Off (2 tCK)", 0), ("Read RTT(Park) On BC4 (2 tCK)", 5), ("Read RTT(Park) On BL8 (2 tCK)", 7)] {
        rows.push(odt_timing_row(name, group, bases, move |_, raw| {
            let tcl = (raw >> 16) & 0x1f;
            Some(format!("{} DCLK", tcl - 3 + duration))
        }));
    }
    rows
}

fn controller_odtl_rows(bases: [Option<u64>; 2]) -> [Row; 6] {
    use crate::intel::intel_timings::registers::{DDR4_CONTROLLER_ODTL, ddr4_nominal_odtl};

    // Use the same nominal controller basis as the LGA1700 DDR4 view.
    // Training separately uses the MR2 CWL, which can differ by a clock.
    DDR4_CONTROLLER_ODTL.map(|(name, kind)| {
        let write = matches!(kind, "write_on" | "write_off");
        let mut row = odt_timing_row(name, "ODTL (controller, 1 tCK)", bases, move |base, raw| {
            if write && ddr4_mr2_shadow(base)? & (1 << 12) != 0 { return None }
            let cl = u64::from((raw >> 16) & 31);
            let cwl = u64::from((raw >> 21) & 31);
            ddr4_nominal_odtl(kind, cl, cwl).map(|cycles| cycles.to_string())
        });
        row.tab = "IMC".into();
        row.column = "Right".into();
        let basis = if write { "Controller CWL, write CRC off" } else { "Controller CL, BL8" };
        row.with_extra("advanced_details", Extra::Str(format!(
            "{basis}. Nominal DCLK for a one-clock preamble, AL and parity latency zero. NT means non-target. See Training for DRAM CWL and ODT pin timing.")))
    })
}

fn odt_latency_rows(bases: [Option<u64>; 2]) -> [Row; 8] {
    use crate::intel::intel_timings::registers::ddr4_nominal_odtl;

    let nominal_row = |name, kind| {
        odt_timing_row(name, "ODTL (MR2 CWL, 1 tCK)", bases, move |base, raw| {
            let tcl = u64::from((raw >> 16) & 0x1f);
            let tcwl = if kind == "write_on" {
                let mr2 = ddr4_mr2_shadow(base)?;
                (mr2 & (1 << 12) == 0).then_some(())?;
                ddr4_mode_field(mr2, 3, 3, DDR4_MR_CWL)?.parse().ok()?
            } else {
                0
            };
            let clocks = ddr4_nominal_odtl(kind, tcl, tcwl)?;
            Some(format!("{clocks} DCLK"))
        })
    };
    let write_window = |name, burst_duration| {
        odt_timing_row(name, "Nominal Write ODT (1 tCK Preamble)", bases, move |base, _| {
            write_odt_window(ddr4_mr2_shadow(base)?, burst_duration, 1)
        })
    };
    [
        // Intel 335196 §§7.3, 7.13: the controller's ODT pin timing
        // is relative to CAS, with six cycles added to the duration code.
        odt_timing_row("Read ODT Pin Window", "ODT DELAY", bases, |_, raw| {
            let (start, stop) = odt_pin_window(raw);
            Some(format!("{start}–{stop} DCLK"))
        }),
        odt_timing_row("Write ODT Pin Window", "ODT DELAY", bases, |_, raw| {
            let (start, stop) = odt_pin_window(raw >> 8);
            let early = if raw & (1 << 15) != 0 { " + early ODT" } else { "" };
            Some(format!("{start}–{stop} DCLK{early}"))
        }),
        nominal_row("Nominal Direct ODT On / Off", "write_on"),
        nominal_row("Nominal Read ODT Off", "read_off"),
        nominal_row("Nominal Read RTT(Park) On (BC4)", "read_on_bc4"),
        nominal_row("Nominal Read RTT(Park) On (BL8)", "read_on"),
        write_window("RTT(WR) Window (BC4)", 4),
        write_window("RTT(WR) Window (BL8)", 6),
    ]
}

// Controller ranks 0/1 are on the first socket, 2/3 on the second.
// Keep the population mask separate from the value. A missing sample
// must not move a rank to the other DIMM or create a phantom choice.
fn tag_rank(row: &mut Row, id: u32, ranks: [[u32; 2]; 2]) {
    let present = ranks.map(|slots| i64::from(id % 2 < slots[(id / 2) as usize]));
    row.extra.insert("controller_rank".into(), Extra::Int(i64::from(id)));
    row.extra.insert("rank_channels".into(), Extra::Int(present[0] | (present[1] << 1)));
}

fn tag_sampled_rank<T>(row: &mut Row, id: u32, samples: &[Option<T>; 2]) {
    let visible = i64::from(samples[0].is_some()) | (i64::from(samples[1].is_some()) << 1);
    row.extra.insert("controller_rank".into(), Extra::Int(i64::from(id)));
    row.extra.insert("rank_channels".into(), Extra::Int(visible));
}

fn odt_matrix_rows(channels: [Option<u64>; 2], ranks: [[u32; 2]; 2]) -> Vec<Row> {
    // Kaby Lake MRC writes 0x4080 immediately before enabling the matrix.
    // Intel documents one pin mask per target rank for reads, then writes.
    let mut rows = Vec::new();
    let mut timing_rows = Vec::new();
    for slot in 0..2 {
        for rank in 0..2 {
            if ranks.iter().all(|channel| rank >= channel[slot]) {
                continue;
            }
            let shift = (slot as u32 * 2 + rank) * 4;
            let side = |channel: usize, label, show_timing| {
                Side::value(Value::lazy(move || {
                    let base = channels[channel]?;
                    (rank < ranks[channel][slot]).then_some(())?;
                    if populated_register(base, SCHEDULER)? & (1 << 27) == 0 {
                        return Some("Controller default".into());
                    }
                    let matrix = populated_register(base, ODT_PIN_MATRIX)?;
                    let read_pins = (matrix >> shift) & 0xf;
                    let write_pins = (matrix >> (shift + 16)) & 0xf;
                    if show_timing {
                        if read_pins == 0 && write_pins == 0 {
                            return Some("RD none / WR none".into());
                        }
                        let timing = populated_register(base, ODT_TIMING)?;
                        let window = |pins, timing| {
                            if pins == 0 {
                                "none".into()
                            } else {
                                let (start, stop) = odt_pin_window(timing);
                                format!("{start}–{stop}")
                            }
                        };
                        let read = window(read_pins, timing);
                        let write = window(write_pins, timing >> 8);
                        // The timing register can send a separate clock
                        // before WR-CAS on the matrix-selected pins.
                        let early = if write_pins != 0 && timing & (1 << 15) != 0 { " (early −1)" } else { "" };
                        return Some(format!("RD {read} / WR {write}{early} DCLK"));
                    }
                    let pins = |mask: u32| {
                        let names: Vec<_> = ["0", "1", "2", "3"].into_iter().enumerate()
                            .filter_map(|(pin, name)| (mask & (1 << pin) != 0).then_some(name))
                            .collect();
                        if names.is_empty() { "none".into() } else { names.join(", ") }
                    };
                    Some(format!("Read {} / Write {}", pins(read_pins), pins(write_pins)))
                })).named(label)
            };
            let label = format!("DIMM {slot} Rank {rank}");
            let entry = |name: &str, category: &str, timing| {
                let mut row = Row::new(format!("ODT {name} {label}"), category, "Training", "Right")
                    .with_display_name(&label)
                    .with_sides(side(0, "ChA", timing), side(1, "ChB", timing));
                tag_rank(&mut row, shift / 4, ranks);
                row
            };
            rows.push(entry("Matrix", "ODT Pin Matrix", false));
            timing_rows.push(entry("Window", "ODT Pin Timing by Rank", true));
        }
    }
    rows.extend(timing_rows);
    rows
}

// Invert the target-rank matrix. Pin numbers identify controller outputs,
// not a particular DIMM or the rank providing termination.
fn odt_pin_routes(channels: [Option<u64>; 2], ranks: [[u32; 2]; 2]) -> Vec<Row> {
    let routes = [0, 1].map(|ch| {
        let base = channels[ch]?;
        let mask = populated_register(base, RANK_OCCUPANCY)? & 15;
        if mask == 0 || mask != expected_rank_mask(ranks[ch]) { return None; }
        let enabled = populated_register(base, SCHEDULER)? & (1 << 27) != 0;
        let matrix = if enabled { Some(populated_register(base, ODT_PIN_MATRIX)?) } else { None };
        Some((mask, matrix))
    });
    if !routes.iter().any(|r| matches!(r, Some((_, Some(_))))) { return vec![]; }
    (0..4u32).map(|pin| {
        let [a, b] = routes.map(|route| {
            let text = match route {
                None => EM_DASH.into(),
                Some((_, None)) => "Controller default".into(),
                Some((mask, Some(matrix))) => {
                    let targets = |shift: u32| {
                        let ids = (0..4u32).filter(|&id| mask & (1 << id) != 0
                            && matrix & (1 << (shift + 4 * id + pin)) != 0)
                            .map(|id| format!("R{id}")).collect::<Vec<_>>();
                        if ids.is_empty() { "none".into() } else { ids.join(", ") }
                    };
                    format!("RD {} / WR {}", targets(0), targets(16))
                }
            };
            Side::value(Value::text(text))
        });
        Row::new(format!("ODT Pin {pin} Targets"), "ODT Pin Routing", "IMC", "Right")
            .with_sides(a.named("ChA"), b.named("ChB"))
            .with_extra("advanced_details", Extra::Str(
                "Populated read and write target ranks that select this output in the controller matrix. The pin number does not establish board wiring or termination resistance.".into()))
    }).collect()
}

fn odt_read_check_rows(channels: [Option<u64>; 2], ranks: [[u32; 2]; 2]) -> [Row; 2] {
    let build = |name, compare: fn(u64, u32) -> Option<String>| {
        let side = |channel: usize, label| {
            Side::value(Value::lazy(move || {
                let base = channels[channel]?;
                if populated_register(base, SCHEDULER)? & (1 << 27) == 0 {
                    return Some("Controller default".into());
                }
                let matrix = populated_register(base, ODT_PIN_MATRIX)?;
                let has_read_pins = ranks[channel].into_iter().enumerate().any(|(slot, count)| {
                    (0..count.min(2)).any(|rank| matrix & (0xf << (slot as u32 * 8 + rank * 4)) != 0)
                });
                if !has_read_pins {
                    return Some("Inactive (no read pins)".into());
                }
                compare(base, populated_register(base, ODT_TIMING)?)
            })).named(label)
        };
        Row::new(name, "ODT Timing Checks", "Training", "Right")
            .with_sides(side(0, "ChA"), side(1, "ChB"))
    };
    [
        // Intel 332688/335196: the RD ODT assertion must begin no later
        // than any programmed RD-to-RD or RD-to-WR turnaround.
        build("Read ODT Turnaround Check", |base, timing| {
            let mut minimum = u32::MAX;
            for offset in [READ_TO_READ, READ_TO_WRITE] {
                let raw = populated_register(base, offset)?;
                for shift in [0, 8, 16, 24] {
                    minimum = minimum.min((raw >> shift) & 0x3f);
                }
            }
            let (start, _) = odt_pin_window(timing);
            Some(ddr4_timing_comparison(minimum, start))
        }),
        build("Read ODT CAS Latency Check", |_, timing| {
            let tcl = (timing >> 16) & 0x1f;
            let (_, stop) = odt_pin_window(timing);
            (tcl >= 5).then(|| ddr4_timing_comparison(stop, tcl))
        }),
    ]
}

// Scheduler fields below start at CMD_stretch (bit 2), including the ratio at bits 6:4.
const RESET_COMMANDS: [&str; 4] = ["WR", "RD", "ACT", "PRE"];

enum RatioError { Inactive, Invalid }

impl RatioError {
    fn label(self) -> String {
        match self {
            Self::Inactive => "Inactive",
            Self::Invalid => "Invalid (0)",
        }.into()
    }
}

fn n_to_one(raw: u64) -> Result<u64, RatioError> {
    match (raw & 3, (raw >> 2) & 7) {
        (3, 0) => Err(RatioError::Invalid),
        (3, ratio) => Ok(ratio),
        _ => Err(RatioError::Inactive),
    }
}

fn training_rows(bases: [Option<u64>; 2]) -> Vec<Row> {
    let field = |name, category, register, start, width, formula| {
        channel_row(
            name, category, "Training", "Left",
            bases.map(|base| base.map(|base| FieldRead::new(base + register, start, width))),
            formula,
        )
    };
    vec![
        field("ODT Matrix", "ODT", SCHEDULER, 27, 1, on_off()),
        field("Write Early ODT", "ODT", ODT_TIMING, 15, 1, on_off()),
        field("ODT Read Delay", "ODT DELAY", ODT_TIMING, 4, 3, Formula::func(|value| value.to_string())),
        field("ODT Write Delay", "ODT DELAY", ODT_TIMING, 12, 3, Formula::func(|value| value.to_string())),
        field("ODT Read Duration", "ODT DELAY", ODT_TIMING, 0, 3, Formula::func(|value| (value + 6).to_string())),
        field("ODT Write Duration", "ODT DELAY", ODT_TIMING, 8, 3, Formula::func(|value| (value + 6).to_string())),
        field("Probeless Write Data Path", "Command", SCHEDULER, 28, 1,
            Formula::map(&[(0, "High-frequency"), (1, "Low-frequency")])),
        field(
            "Command Bus Drive", "Command", SCHEDULER, 23, 1,
            Formula::map(&[(0, "Active only"), (1, "Always")]),
        ),
        field(
            "N:1 Bubble Interval", "Command", SCHEDULER, 2, 5,
            Formula::func(|value| {
                n_to_one(value).map_or_else(RatioError::label, |interval| interval.to_string())
            }),
        ),
        field(
            "N:1 Reset Commands", "Command", SCHEDULER, 2, 18,
            Formula::func(|value| {
                if let Err(reason) = n_to_one(value) { return reason.label(); }
                // The field starts at CMD_stretch [3:2]. Reset commands are in [19:16].
                let commands: Vec<_> = RESET_COMMANDS.into_iter().enumerate()
                    .filter_map(|(index, name)| (value & (1 << (14 + index)) != 0).then_some(name))
                    .collect();
                if commands.is_empty() { "None".into() } else { commands.join(", ") }
            }),
        ),
        field(
            "N:1 Reset Delay", "Command", SCHEDULER, 2, 21,
            Formula::func(|value| {
                if let Err(reason) = n_to_one(value) { return reason.label(); }
                if (value >> 14) & 0xf == 0 {
                    "Inactive".into()
                } else {
                    format!("{} DCLK", value >> 18)
                }
            }),
        ),
    ]
}

fn populated_register(base: u64, offset: u64) -> Option<u32> {
    read_dword(base + offset).filter(|&value| value != ALL_ONES_DWORD)
}

fn mrc_revision(base: u64) -> Option<String> {
    // Intel 335196 §7.36. The Z270E MRC packs the revision components
    // from most to least significant byte.
    let value = populated_register(base, MRC_REVISION).filter(|&value| value != 0)?;
    let [major, minor, revision, build] = value.to_be_bytes();
    Some(format!("{major}.{minor}.{revision}.{build}"))
}

fn dimm_slot_data(intra: u32, dimms: u32, slot: u32) -> u32 {
    // The decoder stores the larger DIMM first, independent of socket order.
    if intra & 1 == slot { dimms & 0xffff } else { dimms >> 16 }
}

fn dimm_rank_count(dimm: u32) -> u32 {
    if dimm & DIMM_SIZE_MASK == 0 { 0 } else { 1 + ((dimm >> 10) & 1) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Ddr4DimmGeometry {
    pub capacity_mib: u32,
    pub package_ranks: u32,
    pub device_width: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ddr4DimmConfiguration {
    pub slot: Option<u32>,
    pub geometry: Ddr4DimmGeometry,
    pub scheduler_x8: Option<bool>,
    pub rank1_mirrored: Option<bool>,
}

fn dimm_geometry(half: u32) -> Option<Ddr4DimmGeometry> {
    let package_ranks = dimm_rank_count(half);
    let capacity_mib = (half & DIMM_SIZE_MASK) * 1024;
    let device_width = match (half >> 8) & 0b11 {
        0 => 8,
        1 => 16,
        2 => 32,
        _ => return None,
    };
    (package_ranks != 0).then_some(Ddr4DimmGeometry { capacity_mib, package_ranks, device_width })
}

fn dimm_info(intra: u32, dimms: u32, slot: u32) -> Option<String> {
    let half = dimm_slot_data(intra, dimms, slot);
    if half & DIMM_SIZE_MASK == 0 {
        return Some("Empty".into());
    }
    let geometry = dimm_geometry(half)?;
    Some(format!("{} GB, {}R ×{}", geometry.capacity_mib / 1024, geometry.package_ranks, geometry.device_width))
}

/// Controller geometry and scheduler settings by channel.
pub(crate) fn controller_dimm_configurations() -> [Option<Vec<Ddr4DimmConfiguration>>; 2] {
    let Some((base, _)) = system_bridge() else { return [None, None] };
    let channels = channel_bases(base, read_dword);
    [0, 1].map(|channel| {
        let channel_base = channels[channel]?;
        let raw = populated_register(base, DIMM_DECODE[channel])?;
        let largest_slot = populated_register(base, INTRA_CHANNEL[channel]).map(|intra| intra & 1);
        let scheduler = populated_register(channel_base, SCHEDULER);
        dimm_configurations(raw, largest_slot.zip(scheduler))
    })
}

fn dimm_configurations(raw: u32, scheduler: Option<(u32, u32)>) -> Option<Vec<Ddr4DimmConfiguration>> {
    [raw & 0xffff, raw >> 16].into_iter().enumerate()
        .filter(|&(_, dimm)| dimm & DIMM_SIZE_MASK != 0)
        .map(|(index, dimm)| {
            let geometry = dimm_geometry(dimm)?;
            // The decoder puts the largest DIMM first. The scheduler flags
            // follow socket order. Intel 335196 §7.2 covers both bit pairs.
            let slot = scheduler.map(|(largest_slot, _)| largest_slot ^ index as u32);
            let scheduler_bit = |bit| scheduler.zip(slot).map(|((_, value), slot)| value & (1u32 << (bit + slot)) != 0);
            Some(Ddr4DimmConfiguration { slot, geometry, scheduler_x8: scheduler_bit(10), rank1_mirrored: scheduler_bit(8) })
        })
        .collect()
}

fn populated_slot_ranks(base: u64, channels: [Option<u64>; 2]) -> [[u32; 2]; 2] {
    let slot_ranks = |channel: usize| {
        channels[channel]?;
        let intra = populated_register(base, INTRA_CHANNEL[channel])?;
        let dimms = populated_register(base, DIMM_DECODE[channel])?;
        Some([0, 1].map(|slot| dimm_rank_count(dimm_slot_data(intra, dimms, slot))))
    };
    [0, 1].map(|channel| slot_ranks(channel).unwrap_or_default())
}

fn expected_rank_mask([first, second]: [u32; 2]) -> u32 {
    ((1 << first) - 1) | (((1 << second) - 1) << 2)
}

fn rank_occupancy_rows(channels: [Option<u64>; 2], ranks: [[u32; 2]; 2]) -> [Row; 2] {
    // The Z270E MRC writes the trained rank mask at this offset. Intel
    // 615212 describes the same four-bit DDR4 rank map, with two bits per DIMM.
    let occupancy = channel_row(
        "MRC Rank Occupancy", "DIMM Geometry", "IMC", "Middle",
        channels.map(|base| base.map(|base| FieldRead::new(base + RANK_OCCUPANCY, 0, 4))),
        Formula::func(|mask| {
            let occupied: Vec<_> = ["DIMM 0 R0", "DIMM 0 R1", "DIMM 1 R0", "DIMM 1 R1"]
                .into_iter().enumerate()
                .filter_map(|(bit, rank)| (mask & (1 << bit) != 0).then_some(rank))
                .collect();
            if occupied.is_empty() { "None".into() } else { occupied.join(", ") }
        }),
    );
    let comparison = |channel: usize, label| Side::value(Value::lazy(move || {
        let [dimm0, dimm1] = ranks[channel];
        if dimm0 == 0 && dimm1 == 0 {
            return None;
        }
        let expected = expected_rank_mask(ranks[channel]);
        let trained = populated_register(channels[channel]?, RANK_OCCUPANCY)? & 0xf;
        Some(if trained == expected { "Matches DIMM geometry" } else { "Differs from DIMM geometry" }.into())
    })).named(label);
    [
        occupancy,
        Row::new("MRC Rank Map Check", "DIMM Geometry", "IMC", "Middle")
            .with_sides(comparison(0, "ChA"), comparison(1, "ChB")),
    ]
}

fn ddr_io_lane_offset(channel: usize, lane: usize) -> u64 {
    channel as u64 * DDR_IO_CHANNEL_STRIDE + lane as u64 * DDR_IO_BYTE_STRIDE
}

fn phy_lane_summary(lanes: &[Option<String>; DDR4_DATA_BYTES], label: &str) -> Side {
    Side::value(Value::text(phy_lane_summary_text(lanes))).named(label)
}

fn phy_lane_summary_text(lanes: &[Option<String>; DDR4_DATA_BYTES]) -> String {
    if lanes.iter().all(Option::is_none) {
        NOT_AVAILABLE.into()
    } else {
        lanes.iter().map(|lane| lane.as_deref().unwrap_or(EM_DASH)).collect::<Vec<_>>().join(" ")
    }
}

fn compensation_delta(raw: u32, [up, down]: [u32; 2]) -> i32 {
    phy_field_code(raw, down, 6, false) - phy_field_code(raw, up, 6, false)
}

fn phy_field_code(raw: u32, start: u32, width: u32, signed: bool) -> i32 {
    let value = ((raw >> start) & ((1 << width) - 1)) as i32;
    if signed { (value << (32 - width)) >> (32 - width) } else { value }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DqRoute {
    lane: usize,
    bits: [usize; 3],
}

// STRIX Z270E BIOS 1302 MRC at fff9054f selects bytes 0, 2, 4 and 6,
// then locates the first three DQs of each group in the controller map.
// The two writes at fff9078f advance by 0x400 for each channel.
fn dq_routes(words: [u32; 2]) -> Option<[DqRoute; 4]> {
    let mut seen = 0u8;
    let mut routes = [DqRoute { lane: 0, bits: [0; 3] }; 4];
    for (i, route) in routes.iter_mut().enumerate() {
        let word = words[i / 2];
        if word & 0x8888_8888 != 0 {
            return None;
        }
        let field = |n: usize| ((word >> (4 * n)) & 7) as usize;
        let lane = field(6 + i % 2);
        let bits = std::array::from_fn(|bit| field(3 * (i % 2) + bit));
        if seen & (1 << lane) != 0 || bits[0] == bits[1] || bits[1] == bits[2] || bits[0] == bits[2] {
            return None;
        }
        seen |= 1 << lane;
        *route = DqRoute { lane, bits };
    }
    Some(routes)
}

#[derive(Clone, Copy)]
enum BitTraining {
    Unavailable,
    Disabled,
    Codes(u32),
}

impl BitTraining {
    fn from_lane(trained: Option<u32>, control: Option<u32>, disable: u32, word: Option<u32>) -> Self {
        if trained.is_none() || (disable != 0 && control.is_none()) {
            Self::Unavailable
        } else if control.is_some_and(|v| v & disable != 0) {
            Self::Disabled
        } else {
            word.map_or(Self::Unavailable, Self::Codes)
        }
    }

    fn bounds(word: u32) -> (u32, u32) {
        (0..8).fold((15, 0), |(lo, hi), bit| {
            let code = (word >> (4 * bit)) & 15;
            (lo.min(code), hi.max(code))
        })
    }

    fn endpoint(self, high: bool) -> Option<String> {
        let word = match self {
            Self::Unavailable => return None,
            Self::Disabled => return Some("Off".into()),
            Self::Codes(word) => word,
        };
        let (lo, hi) = Self::bounds(word);
        if lo == hi { return Some(format!("{lo:X}@all")) }
        let code = if high { hi } else { lo };
        let bits = (0..8).filter(|bit| (word >> (4 * bit)) & 15 == code)
            .map(|bit| char::from(b'0' + bit)).collect::<String>();
        Some(format!("{code:X}@{bits}"))
    }

    fn span(self) -> Option<String> {
        match self {
            Self::Unavailable => None,
            Self::Disabled => Some("Off".into()),
            Self::Codes(word) => {
                let (lo, hi) = Self::bounds(word);
                Some((hi - lo).to_string())
            }
        }
    }
}

type LaneWords = [[Option<u32>; DDR4_DATA_BYTES]; 2];

type BitLanes = [[BitTraining; DDR4_DATA_BYTES]; 2];

// Project the exact samples used by Training. The four selectors describe
// only three signals each, and only on channels with a validated route.
fn routed_pin_rows(
    routes: [Option<[DqRoute; 4]>; 2], rank: u32, rx: &BitLanes, tx: &BitLanes, vref: &BitLanes,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for group in 0..4 {
        for position in 0..3 {
            let pin = group * 16 + position;
            let values = [0, 1].map(|ch| {
                let DqRoute { lane, bits } = routes[ch]?[group];
                let bit = bits[position];
                let samples = [rx, tx, vref].map(|codes| codes[ch][lane]);
                if samples.iter().all(|state| matches!(state, BitTraining::Unavailable)) { return None }
                let codes = samples.map(|state| match state {
                    BitTraining::Unavailable => EM_DASH.to_owned(),
                    BitTraining::Disabled => "Off".into(),
                    BitTraining::Codes(word) => format!("{:X}", (word >> (4 * bit)) & 15),
                });
                Some(format!("B{lane}.DQ{bit} · {}", codes.join(" ")))
            });
            if values.iter().all(Option::is_none) { continue }
            let side = |ch: usize, label| Side::value(Value::text(values[ch].as_deref().unwrap_or(NOT_AVAILABLE))).named(label);
            let mut row = Row::new(format!("DQ{pin} DIMM {} Rank {}", rank / 2, rank % 2), "Routed Pin Codes", "IMC", "Right")
                .with_extra("diagnostic", Extra::Bool(true))
                .with_extra("advanced_only", Extra::Bool(true))
                .with_extra("advanced_details", Extra::Str(
                    "Controller byte and bit, then Rx delay, Tx delay and Rx Vref in hex. Off means delay deskew is disabled.".into()))
                .with_sides(side(0, "ChA"), side(1, "ChB"));
            tag_sampled_rank(&mut row, rank, &values);
            rows.push(row);
        }
    }
    rows
}

#[derive(Clone, Copy)]
struct RxBounds {
    low: u32,
    high: u32,
    vref: Option<i32>,
}

impl RxBounds {
    // fff705ab, selector 1 compares both DQS phases of every requested
    // rank. Selector 4 uses one signed Vref code per byte (fff7231e).
    // Require all copies to agree before treating the offset as shared.
    fn from_ranks(mut words: impl Iterator<Item = Option<u32>>) -> Option<Self> {
        let decode = |raw: u32| {
            let p = (raw >> 9) & 63;
            let n = (raw >> 20) & 63;
            Self { low: p.min(n), high: p.max(n), vref: Some(phy_field_code(raw, 26, 6, true)) }
        };
        let first = decode(words.next()??);
        words.try_fold(first, |bounds, word| {
            let next = decode(word?);
            Some(Self {
                low: bounds.low.min(next.low),
                high: bounds.high.max(next.high),
                vref: bounds.vref.filter(|&v| next.vref == Some(v)),
            })
        })
    }
}

#[derive(Clone, Copy)]
struct LevelingLimit {
    steps: i32,
    blocked: u8,
}

impl LevelingLimit {
    fn describe(self) -> String {
        let cause = if self.blocked == 0 {
            "code limit".to_owned()
        } else {
            let lanes = (0..8).filter(|i| self.blocked & (1 << i) != 0)
                .map(|i| i.to_string()).collect::<Vec<_>>().join(",");
            format!("B{lanes}")
        };
        format!("{} ({cause})", self.steps)
    }
}

#[derive(Clone, Copy)]
struct LevelingRange {
    current: i32,
    limits: [LevelingLimit; 2],
    lanes: [[i32; 2]; DDR4_DATA_BYTES],
}

// BIOS 1302 fff8efe4..fff8f036 adds 64 receive PI per IOL increment.
// fff95a42..fff95ab9 adds 128 to both transmit phases per WR decrement.
fn leveling_limits(bytes: [Option<u32>; DDR4_DATA_BYTES], current: i32, write: bool) -> Option<LevelingRange> {
    let max = if write { 3 } else { 15 };
    if !(0..=max).contains(&current) { return None }
    let available = [current, max - current];
    let mut limits = available.map(|steps| LevelingLimit { steps, blocked: 0 });
    let mut lanes = [[0; 2]; DDR4_DATA_BYTES];
    for (lane, word) in bytes.into_iter().enumerate() {
        let raw = word?;
        let phase = (raw & 511) as i32;
        let steps = if write {
            let dqs = ((raw >> 9) & 511) as i32;
            [(511 - phase.max(dqs)) / 128, phase.min(dqs) / 128]
        } else {
            [phase / 64, (511 - phase) / 64]
        };
        lanes[lane] = [(current - steps[0]).max(0), (current + steps[1]).min(max)];
        for (limit, count) in limits.iter_mut().zip(steps) {
            if count < limit.steps {
                *limit = LevelingLimit { steps: count, blocked: 1 << lane };
            } else if count == limit.steps && limit.blocked != 0 {
                limit.blocked |= 1 << lane;
            }
        }
    }
    Some(LevelingRange { current, limits, lanes })
}

fn leveling_rows(id: u32, write: bool, values: [Option<LevelingRange>; 2]) -> Vec<Row> {
    if values.iter().all(Option::is_none) { return Vec::new() }
    let (prefix, category, column, basis) = if write {
        ("WR Add Delay", "Write Leveling", "Left", "Tx DQ and DQS at fixed Dec WRD")
    } else {
        ("IOL", "BIOS 1302 Read Leveling", "Right", "receive enable at fixed RTL and IOL offset")
    };
    let mut rows: Vec<_> = ["Code Bounds", "Decrease Steps", "Increase Steps"].into_iter().enumerate().map(|(index, label)| {
        let metric = format!("{prefix} {label}");
        let side = |ch: usize, name| {
            let text = values[ch].map(|LevelingRange { current: code, limits, .. }| match index {
                0 => format!("{} to {}", code - limits[0].steps, code + limits[1].steps),
                _ => limits[index - 1].describe(),
            });
            Side::value(Value::text(text.unwrap_or_else(|| NOT_AVAILABLE.into()))).named(name)
        };
        let mut row = Row::new(format!("{metric} DIMM {} Rank {}", id / 2, id % 2), category, "RTL", column)
            .with_sides(side(0, "ChA"), side(1, "ChB"))
            .with_extra("rtl_metric", Extra::Str(metric))
            .with_extra("advanced_details", Extra::Str(format!(
                "Encoding limits for {basis}. B lists bytes that would exceed 0–511 on the next step. Code limit means the rank field ends first. No stability margin is implied."
            )));
        tag_sampled_rank(&mut row, id, &values);
        row.extra.insert("rtl_channels".into(), Extra::Int(row.extra_int("rank_channels").unwrap()));
        row
    }).collect();
    let side = |ch: usize, label| {
        let lanes = values[ch].map(|range| range.lanes.map(|[low, high]| Some(format!("{low}–{high}"))))
            .unwrap_or_default();
        phy_lane_summary(&lanes, label)
    };
    let mut row = Row::new(format!("{prefix} by Byte DIMM {} Rank {}", id / 2, id % 2), category, "RTL", column)
        .with_sides(side(0, "ChA"), side(1, "ChB"))
        .with_extra("phy_bytes", Extra::Bool(true))
        .with_extra("advanced_details", Extra::Str(format!(
            "Bytes 0–7. Each range keeps {basis} inside 0–511 PI on that byte. The rank shares one code and must satisfy all eight ranges. These are encoding limits only."
        )));
    tag_sampled_rank(&mut row, id, &values);
    rows.push(row);
    rows
}

fn z270e_read_leveling(
    channels: [Option<u64>; 2], trained: &[LaneWords; 4], occupancy: [Option<u32>; 2], ranks: [[u32; 2]; 2],
) -> Vec<Row> {
    let valid = [0, 1].map(|ch| {
        let mask = expected_rank_mask(ranks[ch]);
        channels[ch].filter(|_| mask != 0 && occupancy[ch].map(|v| v & 15) == Some(mask))
    });
    let io = valid.map(|base| base.and_then(|b| populated_register(b, IO_LATENCY)));
    let rtl = valid.map(|base| base.and_then(|b| populated_register(b, ROUND_TRIP_LATENCY)));
    let mut rows = Vec::new();
    let mut add = |name: &str, values: [Option<String>; 2], details: &str| {
        if values.iter().all(Option::is_none) { return }
        let [a, b] = values;
        let side = |value: Option<String>, label| {
            Side::value(Value::text(value.unwrap_or_else(|| NOT_AVAILABLE.into()))).named(label)
        };
        let row = Row::new(name, "BIOS 1302 Read Leveling", "RTL", "Right")
            .with_sides(side(a, "ChA"), side(b, "ChB"))
            .with_extra("advanced_details", Extra::Str(details.into()));
        rows.push(row);
    };
    // fff8e8f1 seeds IOL offset with 21. fff9760b packs RFR delay 14.
    add("IOL Offset / RFR vs BIOS", io.map(|v| v.map(|raw| {
        let offset = ((raw >> 16) & 127) as i32;
        let rfr = ((raw >> 24) & 127) as i32;
        format!("{:+} / {:+}", offset - 21, rfr - 14)
    })), "Signed differences from the BIOS 1302 IOL offset (21) and RFR delay (14) codes.");
    // fff8e641..fff8e6f8 clamps the rank spread using the smaller
    // of tRDRD_dr and tRDRD_dd in the cached 0x400c register.
    let spread = [0, 1].map(|ch| {
        let mask = expected_rank_mask(ranks[ch]);
        if mask.count_ones() < 2 { return None }
        let mut low = 127;
        let mut high = 0;
        for id in 0..4 {
            if mask & (1 << id) == 0 { continue }
            let code = (rtl[ch]? >> (8 * id)) & 127;
            if code == 0 { return None }
            low = low.min(code);
            high = high.max(code);
        }
        let timing = populated_register(valid[ch]?, READ_TO_READ)?;
        let shortest = ((timing >> 16) & 63).min((timing >> 24) & 63);
        if shortest == 0 { return None }
        let limit = 2 * shortest.saturating_sub(4);
        let status = if high - low <= limit { "Within" } else { "Above" };
        Some(format!("{} / {limit} ({status})", high - low))
    });
    add("RTL Rank Spread / BIOS Limit", spread,
        "Highest minus lowest RTL code across populated ranks on this channel. The BIOS comparison uses twice the smaller of tRDRD_dr and tRDRD_dd minus eight, floored at zero.");
    for (id, rx) in trained.iter().enumerate() {
        let values = [0, 1].map(|ch| {
            if expected_rank_mask(ranks[ch]) & (1 << id) == 0 { return None }
            let code = ((io[ch]? >> (4 * id)) & 15) as i32;
            leveling_limits(rx[ch], code, false)
        });
        rows.extend(leveling_rows(id as u32, false, values));
    }
    rows
}

// fff93ff3..fff94028 sets 3A28[1:0]. fff940e3..fff9410b copies
// these bits and the buffer code to DataControl2 on every byte.
fn z270e_rx_reference_rows(
    shared: u32, controls: &LaneWords, codes: [[Option<i32>; DDR4_DATA_BYTES]; 2], mv: Option<u16>,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let source = shared & 3;
    let group = "Receive Reference (Byte 0–7)";
    let buffers = controls.map(|bytes| bytes.map(|v| v.map(|word| (word >> 26) & 7)));
    rows.push(phase_row("Clock Buffer Code Delta", group, buffers, |v| format!("{:+}", v as i32 - ((shared >> 17) & 7) as i32))
        .with_extra("advanced_details", Extra::Str("DataControl2 bits 28–26 minus the shared clock buffer code at 0x3A28 bits 19–17. Training can change individual lanes.".into())));
    let label = match source {
        1 => "VDDQ",
        2 => "VTT",
        _ => return rows,
    };
    rows.push(Row::new("Shared ODT Reference", "RX Vref Codes", "IMC", "Left").with_value(label)
        .with_extra("advanced_details", Extra::Str("BIOS 1302 termination reference from 0x3A28 bits 1–0.".into())));
    let sources = controls.map(|bytes| bytes.map(|v| v.map(|word| (word >> 21) & 3)));
    rows.push(phase_row("ODT Reference vs Shared", group, sources, |v| if v == source { "OK" } else { "Diff" }.into())
        .with_extra("advanced_details", Extra::Str("DataControl2 VDDQ and VTT flags compared with the shared ODT reference.".into())));
    if source != 1 { return rows }
    // fff740cc..fff74153 rounds 192 * Vref / VDDQ - 144 to
    // the signed receive code. Invert only the DDR4 VDDQ branch.
    let levels = [0, 1].map(|ch| std::array::from_fn(|lane| {
        let word = controls[ch][lane]?;
        if (word >> 20) & 7 != 3 { return None }
        Some(144 + codes[ch][lane]?)
    }));
    if levels.iter().flatten().all(Option::is_none) { return rows }
    rows.extend(read_vref::summary(levels, mv));
    rows.push(phase_row("Rx Vref Est. (% VDDQ)", group, levels, |n| format!("{:.2}", f64::from(n) * 100.0 / 192.0))
        .with_extra("advanced_details", Extra::Str("BIOS 1302 equivalent of the signed receive code, (144 + code) / 192 of VDDQ. Requires DDR4, VDDQ termination and agreement across ranks. Not a measured voltage.".into())));
    if let Some(mv) = mv.filter(|v| (900..=2100).contains(v)) {
        rows.push(phase_row("Rx Vref Est. (mV)", group, levels, |n| format!("{:.2}", f64::from(n) * f64::from(mv) / 192.0))
            .with_extra("advanced_details", Extra::Str(format!("BIOS 1302 receive code equivalent using the common configured DIMM voltage of {mv} mV. Excludes per-bit trims and rail variation."))));
    }
    rows
}

fn z270e_rx_checks(
    base: u64, trained: &[LaneWords; 4], occupancy: [Option<u32>; 2], ranks: [[u32; 2]; 2],
    controls: &LaneWords, mv: Option<u16>, clock: Option<MemoryClock>,
) -> Vec<Row> {
    let bounds = [0, 1].map(|ch| {
        let mask = expected_rank_mask(ranks[ch]);
        std::array::from_fn::<_, DDR4_DATA_BYTES, _>(|lane| {
            if occupancy[ch]? & 15 != mask { return None }
            RxBounds::from_ranks(trained.iter().enumerate()
                .filter(|(id, _)| mask & (1 << id) != 0)
                .map(|(_, rx)| rx[ch][lane]))
        })
    });
    if bounds.iter().flatten().all(Option::is_none) { return Vec::new() }
    let peaks = bounds.map(|bytes| bytes.map(|v| v.map(|b| b.high)));
    let mut rows = Vec::from(z270e_dll_comparison(base, peaks));
    let group = "Rx Code Limits (Byte 0–7)";
    rows.push(phase_row("Rx DQS Shift Limits", group, bounds, |b| {
        format!("{:+}…+{}", -(b.low as i32), 63 - b.high)
    }).with_extra("advanced_details", Extra::Str(
        "Common PI shift before either DQS edge on any populated rank leaves codes 0–63. Excludes scan caps and electrical limits.".into())));
    let vref = bounds.map(|bytes| bytes.map(|b| b.and_then(|b| b.vref)));
    if let Some(shared) = populated_register(base, DATA_CLOCK_BUFFER_COMP).filter(|word| word & (1 << 23) != 0) {
        rows.extend(z270e_rx_reference_rows(shared, controls, vref, mv));
        if shared & 3 == 1 && let Some(mv @ 1200..=1500) = mv {
            let targets = rcomp::odt_targets(base, mv, clock);
            rows.extend(read_vref::rows(ranks, controls, vref, mv, &targets));
        }
    }
    if vref.iter().flatten().any(Option::is_some) {
        let mut shared = phase_row("Shared Rx Vref Code", "RX Vref Codes", vref, |v| format!("{v:+}"));
        shared.tab = "IMC".into();
        shared.column = "Left".into();
        rows.push(shared.with_extra("advanced_details", Extra::Str(
            "Signed Rx Vref offset shared by all populated ranks of each byte. A missing or inconsistent rank leaves that byte blank.".into())));
        // fff70657..fff706cc biases the signed code by 32 and doubles
        // the resulting distance for the firmware's scan-step units.
        rows.push(phase_row("Rx Vref Scan Limits", group, vref, |v| {
            format!("{:+}…+{}", -2 * (32 + v), 2 * (31 - v))
        }).with_extra("advanced_details", Extra::Str(
            "BIOS 1302 scan steps to the signed Vref endpoints −32 and +31, two steps per code. Excludes the caller's scan cap. These are not measured voltage margins.".into())));
    }
    rows
}

fn phase_row<T: Copy>(
    name: &str, category: &str, samples: [[Option<T>; DDR4_DATA_BYTES]; 2], decode: impl Fn(T) -> String,
) -> Row {
    let side = |ch: usize, label| phy_lane_summary(&samples[ch].map(|word| word.map(&decode)), label);
    Row::new(name, category, "Training", "Right")
        .with_extra("phy_bytes", Extra::Bool(true))
        .with_sides(side(0, "ChA"), side(1, "ChB"))
}

// SiliconPreMem fff82e9c takes the larger of both DQS codes across
// all populated ranks on this byte. fff82edb..fff82ef3 clears bit 7
// and writes the complemented upper two bits of the segment index.
fn z270e_dll_segment(peak: u32) -> u32 {
    (!(peak >> 3)) & 6
}

fn z270e_dll_comparison(base: u64, peaks: LaneWords) -> [Row; 3] {
    let category = "BIOS 1302 DLL Check (Byte 0–7)";
    let paired = std::array::from_fn(|ch| std::array::from_fn(|lane| {
        let peak = peaks[ch][lane]?;
        let control = populated_register(base, ddr_io_lane_offset(ch, lane) + DDR_IO_DATA_CONTROL_1)?;
        Some(((control >> 7) & 7, z270e_dll_segment(peak)))
    }));
    [
        phase_row("Peak Rx DQS PI", category, peaks, |v| v.to_string()),
        phase_row("BIOS DLL Disable Code", category, peaks, |v| z270e_dll_segment(v).to_string()),
        phase_row("DLL Actual vs BIOS", category, paired, |(actual, expected)| {
            if actual == expected { "OK".into() } else { format!("{actual}≠{expected}") }
        })
            .with_extra("advanced_details", Extra::Str(
                "DataControl1[9:7] / BIOS 1302 calculation from the highest P or N code across trained ranks. A difference alone does not imply a fault.".into())),
    ]
}

// SiliconPreMem fff96d0a..fff96d64 seeds each rank with 1 + Dec_WRD.
// fff95a42..fff95ab9 trades one rank step for 128 codes on both Tx phases.
// Hold the sampled Dec_WRD fixed. Training can change it after initial setup.
fn z270e_write_leveling(tx: LaneWords, delays: [Option<u32>; 2], id: u32) -> Vec<Row> {
    let suffix = format!("DIMM {} Rank {}", id / 2, id % 2);
    let delays = [0, 1].map(|ch| {
        if tx[ch].iter().all(Option::is_none) { return None }
        let raw = delays[ch]?;
        let code = ((raw >> (2 * id)) & 3) as i32;
        let seed = 1 + (raw >> 31) as i32;
        Some((code, (code - seed) * 128))
    });
    if delays.iter().all(Option::is_none) { return Vec::new() }
    let rank_row = |name: &str, values: [Option<String>; 2], details: &str| {
        let side = |value: Option<String>, label| {
            Side::value(Value::text(value.unwrap_or_else(|| NOT_AVAILABLE.into()))).named(label)
        };
        let [a, b] = values;
        Row::new(format!("{name} {suffix}"), "Write Leveling", "RTL", "Left")
            .with_sides(side(a, "ChA"), side(b, "ChB"))
            .with_extra("advanced_details", Extra::Str(details.into()))
    };
    let mut rows = vec![rank_row("Write Delay Adjustment",
        delays.map(|pair| pair.map(|(_, offset)| format!("{offset:+} PI"))),
        "128 × (WR Add Delay − 1 − Dec WRD). BIOS 1302 reference with the current Dec WRD flag held fixed.")];
    tag_sampled_rank(&mut rows[0], id, &delays);
    let channels = rows[0].extra_int("rank_channels").unwrap();
    rows[0].extra.insert("rtl_metric".into(), Extra::Str("Write Delay Adjustment".into()));
    rows[0].extra.insert("rtl_channels".into(), Extra::Int(channels));
    for (signal, shift) in [("Tx DQ", 0), ("Tx DQS", 9)] {
        let codes: LaneWords = tx.map(|bytes| bytes.map(|v| v.map(|raw| (raw >> shift) & 511)));
        let adjusted = [0, 1].map(|ch| codes[ch].map(|v| Some(v? as i32 + delays[ch]?.1)));
        let name = format!("{signal} at BIOS WR Reference");
        rows.push(phase_row(&format!("{name} {suffix}"),
            &format!("BIOS 1302 Write Leveling {suffix} (Byte 0–7)"), adjusted, |v| v.to_string())
            .with_display_name(name)
            .with_extra("advanced_details", Extra::Str(
                "Trained PI plus the rank write adjustment at the current Dec WRD. Values outside 0–511 cannot fit the reference setting.".into())));
    }
    let limits = [0, 1].map(|ch| {
        let (current, _) = delays[ch]?;
        leveling_limits(tx[ch], current, true)
    });
    rows.extend(leveling_rows(id, true, limits));
    rows
}

fn phy_training_rows(base: u64, channels: [Option<u64>; 2], ranks: [[u32; 2]; 2], use_routes: bool, mv: Option<u16>, clock: Option<MemoryClock>) -> Vec<Row> {
    let routes = channels.map(|channel| {
        let base = channel.filter(|_| use_routes)?;
        dq_routes([populated_register(base, 0x4230)?, populated_register(base, 0x4234)?])
    });
    // The Z270E MRC assembles these receive and transmit words per byte,
    // with the same lane, channel, and rank layout as Haswell DDR I/O.
    let rx_fields = [
        ("Receive Enable PI", 0, 9, false),
        ("Rx DQS P PI", 9, 6, false),
        ("Rx DQS N PI", 20, 6, false),
        ("Rx Equalization", 15, 5, false),
        ("Rx Vref Offset", 26, 6, true),
    ];
    let tx_fields = [
        ("Tx DQ PI", 0, 9, false),
        ("Tx DQS PI", 9, 9, false),
        ("Tx Equalization", 20, 6, false),
    ];
    let occupancy = channels.map(|channel| channel.and_then(|base| populated_register(base, RANK_OCCUPANCY)));
    let bios_phases = use_routes && mrc_revision(base).as_deref() == Some("1.8.0.2");
    let write_delays = [0, 1].map(|ch| {
        if !bios_phases || occupancy[ch]? & 15 != expected_rank_mask(ranks[ch]) { return None }
        populated_register(channels[ch]?, WRITE_ADDITIONAL_DELAY)
    });
    let mut trained_rx = [[[None; DDR4_DATA_BYTES]; 2]; 4];
    let mut trained_tx = [[[None; DDR4_DATA_BYTES]; 2]; 4];
    let deskew: [[Option<u32>; DDR4_DATA_BYTES]; 2] = [0, 1].map(|channel| {
        std::array::from_fn(|lane| {
            channels[channel]?;
            populated_register(base, ddr_io_lane_offset(channel, lane) + DDR_IO_DATA_CONTROL_2)
        })
    });
    let mut rows = Vec::new();
    if deskew.iter().flatten().any(Option::is_some) {
        for (name, disable) in [("Rx DQ Deskew", DDR_IO_RX_DESKEW_DISABLED), ("Tx DQ Deskew", DDR_IO_TX_DESKEW_DISABLED)] {
            let side = |ch: usize, label| {
                let states = deskew[ch].map(|raw| raw.map(|v| if v & disable == 0 { "On".into() } else { "Off".into() }));
                phy_lane_summary(&states, label)
            };
            rows.push(Row::new(name, "DQ Deskew (Byte 0–7)", "IMC", "Left")
                .with_extra("phy_bytes", Extra::Bool(true))
                .with_sides(side(0, "ChA"), side(1, "ChB")));
        }
    }
    if routes.iter().any(Option::is_some) {
        for i in 0..4 {
            let side = |channel: usize, label| {
                let text = routes[channel].map(|map| {
                    let DqRoute { lane, bits: [a, b, c] } = map[i];
                    format!("Byte {lane}, bits {a} {b} {c}")
                });
                Side::value(Value::text(text.unwrap_or_else(|| NOT_AVAILABLE.into()))).named(label)
            };
            rows.push(Row::new(format!("DQ{}–{} Routing", i * 16, i * 16 + 2), "Controller DQ Routing", "Training", "Right")
                .with_sides(side(0, "ChA"), side(1, "ChB")));
        }
    }
    for (slot, (&a, &b)) in ranks[0].iter().zip(&ranks[1]).enumerate() {
        for rank in 0..2 {
            let controller_rank = 2 * slot as u32 + rank;
            let start = rows.len();
            let sample = |register| {
                [0, 1].map(|channel: usize| {
                    if rank >= [a, b][channel]
                        || !occupancy[channel].is_some_and(|mask| mask & (1 << controller_rank) != 0)
                    {
                        return [None; DDR4_DATA_BYTES];
                    }
                    let offset = register + u64::from(controller_rank) * 4;
                    std::array::from_fn(|lane| populated_register(base, ddr_io_lane_offset(channel, lane) + offset))
                })
            };
            let rx = sample(0).map(|channel| channel.map(|lane| lane.filter(|&raw| raw != 0)));
            let tx = sample(DDR_IO_TX_TRAIN).map(|channel| channel.map(|lane| lane.filter(|&raw| raw != 0)));
            if bios_phases {
                trained_rx[controller_rank as usize] = rx;
                trained_tx[controller_rank as usize] = tx;
                rows.extend(z270e_write_leveling(tx, write_delays, controller_rank));
                // fff74fe5/fff74fed start both receive phases at 32.
                // fff75023 and fff96333 set Tx DQ to Tx DQS + 32.
                let category = format!("BIOS 1302 Phase Offsets DIMM {slot} R{rank} (Byte 0–7)");
                for (name, samples, shift, mask, relative) in [
                    ("Rx DQS P vs 32", rx, 9, 63, false),
                    ("Rx DQS N vs 32", rx, 20, 63, false),
                    ("Tx DQ vs DQS+32", tx, 0, 511, true),
                ] {
                    if samples.iter().flatten().all(Option::is_none) { continue }
                    let full = format!("{name} DIMM {slot} Rank {rank}");
                    rows.push(phase_row(&full, &category, samples, |raw| {
                        let reference = 32 + if relative { (raw >> 9) & 511 } else { 0 };
                        format!("{:+}", ((raw >> shift) & mask) as i32 - reference as i32)
                    }).with_display_name(name)
                      .with_extra("advanced_details", Extra::Str(
                        "Signed PI code difference from the BIOS 1302 training reference. No phase wrapping or time conversion.".into())));
                }
            }
            for (group, column, samples, fields) in [
                ("Receive Training", "Left", rx, rx_fields.as_slice()),
                ("Transmit Training", "Right", tx, tx_fields.as_slice()),
            ] {
                if samples.iter().flatten().all(Option::is_none) {
                    continue;
                }
                let category = format!("{group} DIMM {slot} R{rank}");
                for &(name, shift, width, signed) in fields {
                    let codes = samples.map(|lanes| lanes.map(|value| value.map(|raw| phy_field_code(raw, shift, width, signed))));
                    let range = |channel: usize, label| {
                        let mut values = codes[channel].iter().flatten().copied();
                        let text = values.next().map(|first| {
                            let (lo, hi, count) = values.fold((first, first, 1), |(lo, hi, n), v| {
                                (lo.min(v), hi.max(v), n + 1)
                            });
                            format!("{lo} to {hi} ({count}/{DDR4_DATA_BYTES})")
                        }).unwrap_or_else(|| NOT_AVAILABLE.to_owned());
                        Side::value(Value::text(text)).named(label)
                    };
                    if name == "Rx Vref Offset" {
                        rows.push(Row::new(format!("Rx Vref Range DIMM {slot} Rank {rank}"), "RX Vref Codes", "IMC", "Left")
                            .with_sides(range(0, "ChA"), range(1, "ChB")));
                    } else if name.ends_with(" PI") {
                        rows.push(Row::new(format!("{name} Range DIMM {slot} Rank {rank}"),
                            format!("MC0 R{controller_rank} Lane Codes"), "RTL", column)
                            .with_display_name(format!("{name} Range"))
                            .with_sides(range(0, "ChA"), range(1, "ChB")));
                    }
                    let side = |channel: usize, label| {
                        let lanes = codes[channel].map(|v| v.map(|code| code.to_string()));
                        phy_lane_summary(&lanes, label)
                    };
                    rows.push(Row::new(format!("{name} DIMM {slot} Rank {rank}"), &category, "Training", column)
                        .with_extra("phy_bytes", Extra::Bool(true))
                        .with_display_name(name)
                        .with_sides(side(0, "ChA"), side(1, "ChB")));
                }
            }
            // Subtract codes on the same byte only. These are signed code
            // differences, not calibrated time offsets or eye margins.
            let mut skew = Vec::new();
            let mut endpoints = Vec::new();
            let category = format!("DQ Skew DIMM {slot} R{rank} (Byte 0–7)");
            for (name, samples, high, low, mask) in [
                ("Rx DQS N minus P PI", rx, 20, 9, 0x3fu32),
                ("Tx DQ minus DQS PI", tx, 0, 9, 0x1ff),
            ] {
                if samples.iter().flatten().all(Option::is_none) { continue }
                let side = |ch: usize, label| {
                    let lanes = samples[ch].map(|raw| raw.map(|v| {
                        let delta = ((v >> high) & mask) as i32 - ((v >> low) & mask) as i32;
                        format!("{delta:+}")
                    }));
                    phy_lane_summary(&lanes, label)
                };
                skew.push(Row::new(format!("{name} DIMM {slot} Rank {rank}"), &category, "Training", "Left")
                    .with_extra("phy_bytes", Extra::Bool(true))
                    .with_display_name(name).with_sides(side(0, "ChA"), side(1, "ChB")));
            }
            // Kaby Lake MRC packs DQ0 through DQ7 as consecutive four-bit
            // codes. A programmed lane can have zero in any or all fields.
            let mut pin_samples = [[[BitTraining::Unavailable; DDR4_DATA_BYTES]; 2]; 3];
            for (index, (group, column, register, trained, disable_bit)) in [
                ("Rx DQ Bit Delay", "Left", DDR_IO_RX_PER_BIT, rx, DDR_IO_RX_DESKEW_DISABLED),
                ("Rx DQ Bit Vref", "Left", DDR_IO_RX_VREF_PER_BIT, rx, 0),
                ("Tx DQ Bit Delay", "Right", DDR_IO_TX_PER_BIT, tx, DDR_IO_TX_DESKEW_DISABLED),
            ].into_iter().enumerate() {
                let values = sample(register);
                let lanes: [[BitTraining; DDR4_DATA_BYTES]; 2] = [0, 1].map(|ch| std::array::from_fn(|lane| {
                    BitTraining::from_lane(trained[ch][lane], deskew[ch][lane], disable_bit, values[ch][lane])
                }));
                if lanes.iter().flatten().all(|state| matches!(state, BitTraining::Unavailable)) { continue }
                pin_samples[index] = lanes;
                if lanes.iter().flatten().any(|state| matches!(state, BitTraining::Codes(_))) {
                    for (edge, high) in [("Low", false), ("High", true)] {
                        let side = |ch: usize, label| phy_lane_summary(&lanes[ch].map(|lane| lane.endpoint(high)), label);
                        endpoints.push(Row::new(format!("{group} {edge} DIMM {slot} Rank {rank}"),
                            format!("DQ Endpoints DIMM {slot} R{rank} (Byte 0–7)"), "Training", "Right")
                            .with_display_name(format!("{group} {edge}"))
                            .with_extra("phy_bytes", Extra::Bool(true))
                            .with_extra("advanced_details", Extra::Str(
                                "Hex code @ controller DQ indices within each byte. A@37 means DQ3 and DQ7 both have code A. These codes do not measure eye margins.".into()))
                            .with_sides(side(0, "ChA"), side(1, "ChB")));
                    }
                }
                skew.push(Row::new(format!("{group} Span DIMM {slot} Rank {rank}"), &category, "Training", "Left")
                    .with_extra("phy_bytes", Extra::Bool(true))
                    .with_display_name(format!("{group} Span"))
                    .with_sides(phy_lane_summary(&lanes[0].map(BitTraining::span), "ChA"),
                                phy_lane_summary(&lanes[1].map(BitTraining::span), "ChB")));
                if routes.iter().any(Option::is_some) {
                    let side = |channel: usize, label| {
                        let text = routes[channel].map(|map| {
                            map.map(|DqRoute { lane, bits }| {
                                match lanes[channel][lane] {
                                    BitTraining::Unavailable => EM_DASH.to_owned(),
                                    BitTraining::Disabled => "Off".into(),
                                    BitTraining::Codes(raw) => bits.map(|bit| format!("{:X}", raw >> (4 * bit) & 15)).join(""),
                                }
                            }).join(" ")
                        });
                        Side::value(Value::text(text.unwrap_or_else(|| NOT_AVAILABLE.into()))).named(label)
                    };
                    rows.push(Row::new(format!("Routed {group} DIMM {slot} Rank {rank}"),
                        format!("Routed DQ DIMM {slot} R{rank} (0/16/32/48)"), "Training", "Right")
                        .with_display_name(group).with_sides(side(0, "ChA"), side(1, "ChB")));
                }
                let category = format!("{group} DIMM {slot} R{rank} (DQ0–7)");
                for lane in 0..DDR4_DATA_BYTES {
                    if lanes.iter().all(|ch| matches!(ch[lane], BitTraining::Unavailable)) {
                        continue;
                    }
                    let side = |channel: usize, label| {
                        let text = match lanes[channel][lane] {
                            BitTraining::Unavailable => NOT_AVAILABLE.into(),
                            BitTraining::Disabled => "Disabled".into(),
                            BitTraining::Codes(raw) => (0..8).map(|bit| format!("{:X}", (raw >> (4 * bit)) & 0xf))
                                .collect::<Vec<_>>().join(" "),
                        };
                        Side::value(Value::text(text)).named(label)
                    };
                    rows.push(Row::new(
                        format!("{group} DIMM {slot} Rank {rank} Byte {lane}"), &category, "Training", column,
                    ).with_extra("phy_byte", Extra::Int(lane as i64)).with_extra("dq_codes", Extra::Bool(true))
                        .with_display_name(format!("Byte {lane}")).with_sides(side(0, "ChA"), side(1, "ChB")));
                }
            }
            rows.extend(skew);
            rows.extend(endpoints);
            if routes.iter().any(Option::is_some) {
                let [rx_delay, rx_vref, tx_delay] = &pin_samples;
                rows.extend(routed_pin_rows(routes, controller_rank, rx_delay, tx_delay, rx_vref));
            }
            for row in &mut rows[start..] {
                if row.extra_int("controller_rank").is_none() {
                    tag_rank(row, controller_rank, ranks);
                }
            }
        }
    }
    if bios_phases {
        rows.extend(z270e_rx_checks(base, &trained_rx, occupancy, ranks, &deskew, mv, clock));
        rows.extend(z270e_read_leveling(channels, &trained_rx, occupancy, ranks));
        let trims = trained_compensation_trims(base, occupancy, ranks);
        rows.extend(slew::rows(base, clock, &trims, &deskew));
        rows.extend(rcomp::rows(base, &trained_tx, &trims, ranks, mv, clock));
    }
    rows
}

// BIOS 1302 fff93c2c..fff93c7b inverts the DQ pin interleave option,
// sets bit 20 for DDR4 and copies the weak-lock option to bit 22.
fn z270e_misc_rows(base: u64) -> [Row; 4] {
    let field = |name, bit, formula, details: &str| {
        Row::new(name, "DDR I/O Control", "IMC", "Left")
            .with_field(FieldRead::new(base + DDR_IO_MISC_CONTROL, bit, 1))
            .with_formula(formula)
            .with_extra("advanced_details", Extra::Str(details.into()))
    };
    [
        field("DQ Pin Interleave", 10, Formula::map(&[(0, "Enabled"), (1, "Disabled")]),
            "Board DQ pin routing. Channel address interleaving and rank interleaving are separate settings."),
        field("Shared PHY DDR4 Mode", 20, on_off(),
            "Shared DDR I/O mode flag. Training also shows the DDR4 flag on each data byte."),
        field("Shared DLL Weak Lock", 22, on_off(),
            "BIOS 1302 uses this policy for the data, command, control and CKE buffers. See PHY DLL for individual flags."),
        field("Force Compensation Update", 5, Formula::map(&[(0, "Clear"), (1, "Set")]),
            "Instantaneous request bit. A clear bit does not indicate whether an earlier update completed.").live(),
    ]
}

// A missing trim could conceal an extreme. Only a confirmed bypass may
// remove a byte from the comparison. Preserve ties and signed sums.
fn compensation_range(trims: [Option<i32>; DDR4_DATA_BYTES], bypass: u8, shared: i32) -> Option<String> {
    let mut low = i32::MAX;
    let mut high = i32::MIN;
    for (byte, trim) in trims.iter().enumerate() {
        if bypass & (1 << byte) != 0 { continue }
        let code = (*trim)?;
        low = low.min(code);
        high = high.max(code);
    }
    if low > high { return None }
    let describe = |value| {
        let bytes = (0..DDR4_DATA_BYTES).filter(|&i| bypass & (1 << i) == 0 && trims[i] == Some(value))
            .map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        format!("{} (B{bytes})", shared + value)
    };
    Some(if low == high && bypass == 0 {
        format!("{} (all bytes)", shared + low)
    } else if low == high {
        describe(low)
    } else {
        format!("{} to {}", describe(low), describe(high))
    })
}

fn phy_lane_control_rows(base: u64, channels: [Option<u64>; 2], misc: Option<u32>) -> Vec<Row> {
    let sample = |register| -> [[Option<u32>; DDR4_DATA_BYTES]; 2] {
        [0, 1].map(|channel| std::array::from_fn(|lane| {
            channels[channel]?;
            populated_register(base, ddr_io_lane_offset(channel, lane) + register)
        }))
    };
    let offsets = sample(DDR_IO_DATA_OFFSET_COMP);
    let windows = sample(DDR_IO_DATA_CONTROL_1);
    let controls = sample(DDR_IO_DATA_CONTROL_2);
    let odt = sample(DDR_IO_DATA_CONTROL_0);
    // Kaby Lake MRC programs signed DataOffsetComp trims per byte. DataControl2
    // contains the receive codes and a bypass bit for the DQ slew trim.
    let make_row = |name: &str, category, column, read: &dyn Fn(usize, usize) -> Option<String>| {
        let lanes = [0, 1].map(|channel| std::array::from_fn(|lane| read(channel, lane)));
        if lanes.iter().flatten().all(Option::is_none) {
            return None;
        }
        Some(Row::new(name, category, "Training", column)
            .with_extra("phy_bytes", Extra::Bool(true))
            .with_sides(phy_lane_summary(&lanes[0], "ChA"), phy_lane_summary(&lanes[1], "ChB")))
    };
    let mut rows = Vec::new();
    for (name, start, width, bypass, (register, shared_start, shared_width)) in [
        ("DQ Drive Pull-up", 0, 6, false, (DDR_IO_DQ_DRIVE_COMP, 0, 6)),
        ("DQ Drive Pull-down", 6, 6, false, (DDR_IO_DQ_DRIVE_COMP, 9, 6)),
        ("DQ ODT Pull-up", 12, 5, false, (DDR_IO_DQ_ODT_COMP, 0, 6)),
        ("DQ ODT Pull-down", 17, 5, false, (DDR_IO_DQ_ODT_COMP, 26, 6)),
        ("DQ Tx Clock Output", 22, 5, false, (DDR_IO_DQ_DRIVE_COMP, 26, 6)),
        ("DQ Slew", 27, 5, true, (DDR_IO_DQ_DRIVE_COMP, 20, 5)),
    ] {
        let offset_row = make_row(&format!("{name} Offset"), "Data Compensation (Byte 0–7)", "Left", &|channel, lane| {
            if bypass && controls[channel][lane]? & DDR_IO_DQ_SLEW_BYPASSED != 0 {
                return Some("Bypassed".into());
            }
            offsets[channel][lane].map(|raw| phy_field_code(raw, start, width, true).to_string())
        });
        let Some(offset_row) = offset_row else { continue };
        rows.push(offset_row);
        // The Kaby Lake MRC uses the current shared compensation code and
        // each signed byte trim when calculating the trained lane values.
        let side = |channel: usize, label| {
            Side::value(Value::lazy(move || {
                let shared = populated_register(base, register)
                    .map(|raw| phy_field_code(raw, shared_start, shared_width, false));
                let values = std::array::from_fn(|lane| {
                    if bypass && controls[channel][lane]? & DDR_IO_DQ_SLEW_BYPASSED != 0 {
                        return Some("Bypassed".into());
                    }
                    let trim = phy_field_code(offsets[channel][lane]?, start, width, true);
                    Some((shared? + trim).to_string())
                });
                Some(phy_lane_summary_text(&values))
            })).named(label)
        };
        rows.push(Row::new(format!("{name} Combined Code"), "DQ Base + Trim (Byte 0–7)", "Training", "Right")
            .with_extra("phy_bytes", Extra::Bool(true))
            .with_sides(side(0, "ChA"), side(1, "ChB")).live());
        let ranges = [0, 1].map(|ch| {
            let mut skipped = 0_u8;
            for lane in 0..DDR4_DATA_BYTES {
                if bypass && controls[ch][lane]? & DDR_IO_DQ_SLEW_BYPASSED != 0 {
                    skipped |= 1 << lane;
                } else {
                    offsets[ch][lane]?;
                }
            }
            let trims = offsets[ch].map(|word| word.map(|raw| phy_field_code(raw, start, width, true)));
            (skipped != u8::MAX).then_some((trims, skipped))
        });
        if ranges.iter().any(Option::is_some) {
            let range = |ch: usize, label| Side::value(Value::lazy(move || {
                let (trims, skipped) = ranges[ch]?;
                let raw = populated_register(base, register)?;
                compensation_range(trims, skipped, phy_field_code(raw, shared_start, shared_width, false))
            })).named(label);
            rows.push(Row::new(format!("{name} Range"), "DQ Code Ranges", "IMC", "Left")
                .with_extra("advanced_details", Extra::Str(
                    "Lowest and highest shared code plus signed trim, with all matching bytes. Bypassed slew lanes are excluded. Sums are shown before hardware limiting.".into()))
                .with_sides(range(0, "ChA"), range(1, "ChB")).live());
        }
    }
    // Both directions share a single live register. Apply the signed
    // trained trims to that same sample before taking the difference.
    for (name, register, shifts, up, down, width) in [
        ("DQ Drive", DDR_IO_DQ_DRIVE_COMP, DQ_DRIVE_SHIFTS, 0, 6, 6),
        ("DQ ODT", DDR_IO_DQ_ODT_COMP, DQ_ODT_SHIFTS, 12, 17, 5),
    ] {
        if offsets.iter().flatten().all(Option::is_none) { break }
        let side = |channel: usize, label| {
            let trims = offsets[channel].map(|raw| raw.map(|v| {
                phy_field_code(v, down, width, true) - phy_field_code(v, up, width, true)
            }));
            Side::value(Value::lazy(move || {
                if trims.iter().all(Option::is_none) { return Some(NOT_AVAILABLE.into()) }
                let shared = populated_register(base, register).map(|raw| compensation_delta(raw, shifts));
                Some(phy_lane_summary_text(&trims.map(|trim| Some(format!("{:+}", shared? + trim?)))))
            })).named(label)
        };
        rows.push(Row::new(format!("{name} Byte Down Minus Up"), "DQ Base + Trim (Byte 0–7)", "Training", "Right")
            .with_extra("phy_bytes", Extra::Bool(true))
            .with_extra("advanced_details", Extra::Str(
                "Pull-down minus pull-up code for each byte, including signed training offsets. Code units only.".into()))
            .with_sides(side(0, "ChA"), side(1, "ChB")).live());
    }
    rows.extend([
        // The Kaby Lake MRC puts the two signed start offsets and unsigned
        // durations one bit higher than Haswell's DataControl1 layout.
        ("PHY ODT Delay", &windows, 14, 4, true),
        ("PHY ODT Duration", &windows, 18, 3, false),
        ("Sense Amp Delay", &windows, 21, 4, true),
        ("Sense Amp Duration", &windows, 25, 3, false),
        ("Rx Bias Code", &windows, 10, 4, false),
        ("Data Reference PI Code", &windows, 0, 4, true),
        ("Rx Stagger Code", &controls, 0, 5, false),
        // The MRC clears the leaker trim while forcing the receive bias
        // and receiver on. These are separate fields in DataControl2.
        ("Rx Leakage Compensation Code", &controls, 7, 2, false),
        ("Rx DQS Sense Amp Code", &controls, 9, 4, false),
        ("Rx Clock Stage Code", &controls, 13, 5, false),
        ("Data Clock Buffer Enable Code", &controls, 26, 3, false),
    ].into_iter().filter_map(|(name, samples, start, width, signed)| {
        make_row(name, "Receive Controls (Byte 0–7)", "Right", &|channel, lane| {
            samples[channel][lane].map(|raw| phy_field_code(raw, start, width, signed).to_string())
        })
    }));
    // DataControl2 holds the Vref power-down and ODT reference enables.
    rows.extend([("Vref Power Down", 19), ("VDDQ ODT", 21), ("VTT ODT", 22)].into_iter().filter_map(|(name, bit)| {
        make_row(name, "Receive Controls (Byte 0–7)", "Right", &|channel, lane| {
            controls[channel][lane].map(|raw| if raw & (1 << bit) != 0 { "On" } else { "Off" }.into())
        })
    }));
    // The MRC mirrors the shared static ODT disable flag into each channel's
    // data buffers. Force ODT is a separate PHY override in the same word.
    rows.extend([
        ("PHY Static ODT Legs", &odt, 26, true),
        ("PHY Force ODT", &odt, 24, false),
        ("PHY Constant-Impedance TX EQ", &controls, 23, false),
        ("PHY DDR4 Mode", &controls, 20, false),
        ("PHY Force Rx Bias", &controls, 5, false),
        ("PHY Force Rx Buffer", &controls, 6, false),
        ("PHY Write Leveling Long Delay", &controls, 18, false),
    ].into_iter().filter_map(|(name, words, bit, inverted)| {
        make_row(name, "PHY Buffer Policy (Byte 0–7)", "Right", &|channel, lane| {
            words[channel][lane].map(|raw| {
                if (raw & (1 << bit) != 0) ^ inverted { "On" } else { "Off" }.into()
            })
        })
    }));
    // The Z270E MRC uses these DataControl0 bits during receive enable,
    // write leveling, read leveling and sampler training, then restores them.
    let training_state = "PHY Training State (Byte 0–7)";
    rows.extend([
        ("PHY Receive Enable Training", 0),
        ("PHY Write Leveling Training", 1),
        ("PHY Read Leveling Training", 2),
        ("PHY Sampler Training", 3),
        ("PHY Force Rx PI", 6),
        ("PHY Force Tx PI", 7),
    ].into_iter().filter_map(|(name, bit)| {
        make_row(name, training_state, "Right", &|channel, lane| {
            odt[channel][lane].map(|raw| if raw & (1 << bit) != 0 { "On" } else { "Off" }.into())
        })
    }));
    rows.extend(make_row("PHY Training Register File Override", training_state, "Right", &|channel, lane| {
        let raw = odt[channel][lane]?;
        let rank = (raw >> 22) & 3;
        Some(match (raw >> 20) & 3 {
            1 => format!("Rx R{rank}"),
            2 => format!("Tx R{rank}"),
            3 => format!("Rx+Tx R{rank}"),
            _ => "Off".into(),
        })
    }));
    if odt.iter().flatten().any(Option::is_some) {
        let side = |channel: usize, label| {
            let lanes = odt[channel];
            if lanes.iter().all(Option::is_none) {
                return Side::value(Value::text(NOT_AVAILABLE)).named(label);
            }
            Side::value(Value::lazy(move || {
                let disabled = populated_register(base, DDR_IO_COMP_VREF_CONTROL)? & 8 != 0;
                let mut verified = 0;
                let mut mismatches = Vec::new();
                for (lane, raw) in lanes.into_iter().enumerate() {
                    if let Some(raw) = raw {
                        verified += 1;
                        if (raw & (1 << 26) != 0) != disabled {
                            mismatches.push(lane.to_string());
                        }
                    }
                }
                let text = if mismatches.is_empty() {
                    format!("{verified} / {DDR4_DATA_BYTES} bytes match")
                } else {
                    format!("Mismatch at bytes [{}]", mismatches.join(", "))
                };
                Some(text)
            })).named(label)
        };
        rows.push(Row::new("PHY Static ODT Policy Check", "PHY Buffer Policy (Byte 0–7)", "Training", "Right")
            .with_sides(side(0, "ChA"), side(1, "ChB")));
    }
    // MRC programs the mask at initialization, then parks unused receive
    // DLL segments based on the largest trained DQS phase for each byte.
    rows.extend([
        ("Data DLL Mask Code", 4, 2),
        ("Data DLL Segment Disable Code", 7, 3),
    ].into_iter().filter_map(|(name, start, width)| {
        make_row(name, "PHY DLL", "Right", &|channel, lane| {
            windows[channel][lane].map(|raw| phy_field_code(raw, start, width, false).to_string())
        })
    }));
    rows.extend(make_row("Data DLL Weak Lock", "PHY DLL", "Right", &|channel, lane| {
        windows[channel][lane].map(|raw| if raw & (1 << 6) != 0 { "On" } else { "Off" }.into())
    }));
    if let Some(shared) = misc {
        for (name, words, bit, policy) in [
            ("DDR4 Mode vs Shared", controls, 20, 20),
            ("DLL Weak Lock vs Shared", windows, 6, 22),
        ] {
            rows.extend(make_row(name, "PHY Buffer Policy (Byte 0–7)", "Right", &|ch, lane| {
                words[ch][lane].map(|raw| {
                    if (raw >> bit) & 1 == (shared >> policy) & 1 { "OK" } else { "Diff" }.into()
                })
            }));
        }
    }
    rows
}

fn phy_signal_training_rows(base: u64, channels: [Option<u64>; 2], ranks: [[u32; 2]; 2], misc: Option<u32>) -> Vec<Row> {
    let sample = |register| {
        [0, 1].map(|channel| {
            channels[channel]?;
            populated_register(base + channel as u64 * DDR_IO_CHANNEL_STRIDE, register)
        })
    };
    let row = |name, category, column, values: [Option<String>; 2]| {
        if values.iter().all(Option::is_none) {
            return None;
        }
        let [a, b] = values;
        let side = |value: Option<String>, label| {
            Side::value(Value::text(value.unwrap_or_else(|| NOT_AVAILABLE.into()))).named(label)
        };
        Some(Row::new(name, category, "Training", column).with_sides(side(a, "ChA"), side(b, "ChB")))
    };
    // The Z270E MRC programs the same DLL mask field for each signal buffer.
    // It enables weak lock on the command, control and CKE buffers in DDR4.
    let north = sample(0x140c);
    let south = sample(0x1a0c);
    let control = sample(0x1c1c);
    let cke = sample(0x121c);
    let buffers = [
        ("North Command", north, false),
        ("South Command", south, false),
        ("Control", control, false),
        ("CKE", cke, false),
        ("Clock", sample(0x1810), true),
    ];
    let mut rows: Vec<_> = buffers.iter().filter(|(_, _, is_clock)| !is_clock).filter_map(|(signal, values, _)| {
        let values = values.map(|sample| sample.map(|raw| {
            if raw & (1 << 28) != 0 { "On" } else { "Off" }.into()
        }));
        row(format!("{signal} DLL Weak Lock"), "PHY DLL", "Right", values)
    }).collect();
    rows.extend(buffers.into_iter().filter_map(|(signal, values, _)| {
        let values = values.map(|sample| sample.map(|raw| ((raw >> 4) & 3).to_string()));
        row(format!("{signal} DLL Mask Code"), "PHY DLL", "Right", values)
    }));
    if let Some(shared) = misc {
        // BIOS 1302 copies the policy to bit 28 of these four buffers.
        // The clock buffer has a different layout and is excluded.
        let expected = (shared >> 22) & 1;
        for (signal, samples, is_clock) in buffers {
            if is_clock { continue; }
            let checks = samples.map(|sample| sample.map(|raw| {
                if (raw >> 28) & 1 == expected { "OK" } else { "Diff" }.into()
            }));
            rows.extend(row(format!("{signal} Weak Lock vs Shared"), "Signal DLL Policy", "Right", checks)
                .map(|r| r.with_extra("advanced_details", Extra::Str(
                    "Signal buffer bit 28 compared with DDR I/O Misc Control bit 22 at capture. Diff indicates a policy difference only.".into()
                ))));
        }
    }
    // The clock reference is unsigned. The command, control and CKE
    // buffers use signed reference offsets with the same four-bit width.
    for (signal, values, is_clock) in buffers {
        let reference = values.map(|value| value.map(|raw| phy_field_code(raw, 0, 4, !is_clock).to_string()));
        rows.extend(row(format!("{signal} Reference PI Code"), "PHY Reference PI", "Left", reference));
        let overrides = values.map(|value| value.map(|raw| {
            let enabled: Vec<_> = [(7, "TX driver"), (8, "Internal clocks"), (9, "Repeater clocks")]
                .into_iter().filter_map(|(bit, label)| (raw & (1 << bit) != 0).then_some(label)).collect();
            if enabled.is_empty() { "None".into() } else { enabled.join(", ") }
        }));
        rows.extend(row(format!("{signal} Buffer Overrides"), "PHY Buffer Overrides", "Right", overrides));
    }
    // The MRC packs a seven-bit phase interpolator code for each command
    // group and each enabled DDR4 rank signal.
    let commands = [
        ("North Command PI", 0x1408),
        ("South Command PI", 0x1a08),
        ("CKE Command PI", 0x1208),
    ].map(|(name, register)| {
        (name, sample(register).map(|word| word.map(|raw| [(raw & 127) as i32, ((raw >> 7) & 127) as i32])))
    });
    rows.extend(commands.into_iter().filter_map(|(name, codes)| {
        let values = codes.map(|pair| pair.map(|[a, b]| format!("{a} / {b}")));
        row(name.to_string(), "Command Phases (PI 0–1)", "Left", values)
    }));
    // The MRC programs separate two-bit equalization and drive fields in
    // the command, CKE and control buffer registers.
    rows.extend([
        ("North Command TX Equalization", "Command Equalization", "Left", north, 13),
        ("South Command TX Equalization", "Command Equalization", "Left", south, 13),
        ("CKE Command TX Equalization", "Command Equalization", "Left", cke, 13),
        ("CKE TX Equalization", "Signal Equalization", "Right", cke, 17),
        ("Control TX Equalization", "Signal Equalization", "Right", control, 17),
        ("North Command Early Weak Drive Code", "Signal Buffer Drive", "Right", north, 15),
        ("South Command Early Weak Drive Code", "Signal Buffer Drive", "Right", south, 15),
        ("CKE Early Weak Drive Code", "Signal Buffer Drive", "Right", cke, 15),
        ("CKE Slew Drive Code", "Signal Buffer Drive", "Right", cke, 19),
        ("Control Slew Drive Code", "Signal Buffer Drive", "Right", control, 19),
    ].into_iter().filter_map(|(name, category, column, samples, start)| {
        let values = samples.map(|sample| sample.map(|raw| phy_field_code(raw, start, 2, false).to_string()));
        row(name.to_string(), category, column, values)
    }));
    for (signal, register) in [("North Command", 0x1404), ("South Command", 0x1a04)] {
        let category = "Command Buffer Drive";
        let samples = sample(register);
        let trims = samples.map(|sample| sample.map(|raw| phy_field_code(raw, 0, 5, true)));
        rows.extend(row(format!("{signal} Slew Trim"), category, "Left", trims.map(|trim| trim.map(|code| code.to_string()))));

        // MRC writes the delta from the shared compensation code and places
        // the two signed drive trims in adjacent fields.
        let drive = samples.map(|sample| sample.map(|raw| [9, 13].map(|shift| phy_field_code(raw, shift, 4, true))));
        let pairs = drive.map(|pair| pair.map(|[a, b]| format!("{a} / {b}")));
        rows.extend(row(format!("{signal} Drive Trim Pair"), category, "Left", pairs));
        if trims.iter().any(Option::is_some) {
            // SiliconPreMem fff83dd9 subtracts the shared code, limits the
            // delta to -8..7 and duplicates it into bits 12:9 and 16:13.
            // Unequal fields have no proven direction order on this BIOS.
            let drive_side = |pair: Option<[i32; 2]>, label| {
                let value = match pair {
                    None => Value::text(NOT_AVAILABLE),
                    Some([a, b]) if a != b => Value::text("Unequal trims"),
                    Some([trim, _]) => Value::lazy(move || {
                        let raw = populated_register(base, DDR_IO_COMMAND_COMP)?;
                        let [up, down] = COMMAND_DRIVE_SHIFTS.map(|shift| phy_field_code(raw, shift, 6, false) + trim);
                        Some(format!("{up} / {down}"))
                    }),
                };
                Side::value(value).named(label)
            };
            rows.push(Row::new(format!("{signal} Combined Drive Up / Down"), category, "Training", "Left")
                .with_extra("advanced_details", Extra::Str(format!(
                    "Live command pull-up / pull-down codes at MCHBAR + 0x3A08 plus the matching signed trims at ChA + 0x{register:X}, ChB + 0x{:X}. Arithmetic sums before any hardware limiting.",
                    register + DDR_IO_CHANNEL_STRIDE)))
                .with_sides(drive_side(drive[0], "ChA"), drive_side(drive[1], "ChB")).live());
            let side = |trim: Option<i32>, label| {
                let value = match trim {
                    Some(trim) => Value::lazy(move || {
                        Some(populated_register(base, DDR_IO_COMMAND_COMP)
                            .map(|shared| (phy_field_code(shared, 0, 6, false) + trim).to_string())
                            .unwrap_or_else(|| NOT_AVAILABLE.into()))
                    }),
                    None => Value::text(NOT_AVAILABLE),
                };
                Side::value(value).named(label)
            };
            rows.push(Row::new(format!("{signal} Combined Slew Code"), category, "Training", "Left")
                .with_sides(side(trims[0], "ChA"), side(trims[1], "ChB")).live());
        }
    }
    let clock_offset = sample(0x1808).map(|sample| sample.map(|raw| format!("0x{raw:08X}")));
    rows.extend(row("Clock Compensation Offset".to_string(), "Clock Compensation", "Right", clock_offset));
    let occupancy = channels.map(|channel| channel.and_then(|base| populated_register(base, RANK_OCCUPANCY)));
    let signals = [
        ("Clock", 0x180c, 0x1800),
        ("Control", 0x1c18, 0x1c20),
        ("CKE Control", 0x1218, 0x1220),
    ].map(|(signal, register, rank_use)| (signal, sample(register), sample(rank_use)));
    for (signal, _, enabled) in signals {
        let selected = [0, 1].map(|ch| {
            let occupied = occupancy[ch]? & 15;
            if occupied == 0 || occupied != expected_rank_mask(ranks[ch]) { return None; }
            let mask = enabled[ch]? & occupied;
            let ids = (0..4).filter(|&i| mask & (1 << i) != 0)
                .map(|i| format!("R{i}")).collect::<Vec<_>>();
            Some(if ids.is_empty() { "None".into() } else { ids.join(", ") })
        });
        rows.extend(row(format!("{signal} Enabled Ranks"), "PHY Rank Selection", "Right", selected)
            .map(|r| r.with_extra("advanced_details", Extra::Str(
                "Populated controller ranks selected by this signal's PHY enable mask. Requires agreement between rank occupancy and DIMM geometry.".into()
            ))));
    }
    for index in 0..4 {
        let slot = (index / 2) as usize;
        let rank = index % 2;
        let phases = signals.map(|(signal, codes, enabled)| {
            let values = [0, 1].map(|channel| {
                if rank >= ranks[channel][slot] || (occupancy[channel]? & enabled[channel]?) & (1 << index) == 0 {
                    return None;
                }
                Some(((codes[channel]? >> (7 * index)) & 0x7f) as i32)
            });
            let text = values.map(|code| code.map(|v| v.to_string()));
            if let Some(mut phase) = row(format!("{signal} PI DIMM {slot} Rank {rank}"), "Rank Signal Phases", "Right", text) {
                tag_sampled_rank(&mut phase, index, &values);
                rows.push(phase);
            }
            (signal, values)
        });
        let clock = phases[0].1;
        let mut difference = |name: &str, values: [Option<String>; 2]| {
            let label = format!("{name} − Clock DIMM {slot} Rank {rank}");
            let present = values.each_ref().map(|v| v.as_ref().map(|_| ()));
            if let Some(mut delta) = row(label, "PI Code Differences", "Left", values) {
                tag_sampled_rank(&mut delta, index, &present);
                rows.push(delta.with_extra("advanced_details", Extra::Str(
                    "Signal PI code minus this rank’s clock PI code, without wrap correction. Command pairs follow group 0 / 1. These are code differences, not timing margins.".into()
                )));
            }
        };
        for (signal, values) in phases.into_iter().skip(1) {
            difference(signal, [0, 1].map(|ch| Some((values[ch]? - clock[ch]?).to_string())));
        }
        for (name, codes) in commands {
            difference(name, [0, 1].map(|ch| {
                let [a, b] = codes[ch]?;
                let ck = clock[ch]?;
                Some(format!("{} / {}", a - ck, b - ck))
            }));
        }
    }
    rows
}

// SiliconPreMem fff94238..fff942b2 programs the byte broadcast at
// 0x3678 and the shared regulator at 0x3a24 with the same control word.
// Exclude the changing output byte and the two undocumented bits.
const VSSHI_SETTINGS: u32 = 0x007d_ffff;

fn z270e_vsshi_reference(mv: u16) -> Option<u32> {
    let mv = u32::from(mv);
    let target = (mv.checked_sub(950)? * 192 / mv).checked_sub(20)?;
    let panic = (4608 + mv / 2) / mv;
    (target <= 63 && panic <= 15).then_some(0x0041_8140 | (panic << 18) | target)
}

fn z270e_vsshi_rows(base: u64, channels: [Option<u64>; 2], configured_mv: Option<u16>) -> Vec<Row> {
    let mut rows = Vec::new();
    let control = populated_register(base, VSSHI_CONTROL).filter(|&raw| raw != 0);
    let category = "Data VSSHi (Byte 0–7)";
    let lane = move |ch: usize, byte: usize| {
        channels[ch]?;
        populated_register(base, ddr_io_lane_offset(ch, byte) + DDR_IO_DATA_VSSHI).filter(|&raw| raw != 0)
    };
    let samples: [[Option<u32>; DDR4_DATA_BYTES]; 2] = [0, 1].map(|ch| std::array::from_fn(|i| lane(ch, i)));
    let compare = |raw: u32, reference: u32, mask: u32| if (raw ^ reference) & mask == 0 { "OK" } else { "Diff" };
    if let (Some(raw), Some(mv)) = (control, configured_mv)
        && let Some(reference) = z270e_vsshi_reference(mv)
    {
        rows.push(Row::new("VSSHi Target / Panic vs BIOS", "VSSHi Compensation", "IMC", "Right")
            .with_extra("advanced_details", Extra::Str(format!(
                "BIOS 1302 reference at {mv} mV from configured DIMM voltage. Target / panic codes at 0x3A24 compared with the cold initialization values.")))
            .with_value(format!("{} / {} vs {} / {} ({})", raw & 63, (raw >> 18) & 15,
                reference & 63, (reference >> 18) & 15, compare(raw, reference, (15 << 18) | 63))));
    }
    if samples.iter().flatten().all(Option::is_none) { return rows }
    for (name, start, mask, details) in [
        ("Data VSSHi Target", 0, 63_u32, "Target code in bits 5–0."),
        ("Data VSSHi High BW Divider", 6, 3, "High bandwidth divider code in bits 7–6."),
        ("Data VSSHi Low BW Divider", 8, 3, "Low bandwidth divider code in bits 9–8."),
        ("Data VSSHi Sample Divider", 10, 7, "Sample divider code in bits 12–10."),
        ("Data VSSHi Open Loop", 13, 1, "Bit 13. Off means closed loop."),
        ("Data VSSHi BW Error Code", 14, 3, "Bandwidth error code in bits 15–14."),
        ("Data VSSHi Panic Driver", 16, 1, "Panic driver enable in bit 16."),
        ("Data VSSHi Panic Code", 18, 15, "Panic voltage code in bits 21–18."),
        ("Data VSSHi Gain Boost", 22, 1, "Gain boost enable in bit 22."),
        ("Data VSSHi vs Shared", 0, 0, "Compares the nine settings with 0x3A24, excluding bits 17, 23 and the output byte."),
    ] {
        if mask == 0 && control.is_none() { continue }
        let side = |ch: usize, label| phy_lane_summary(&samples[ch].map(|word| {
            let word = word?;
            Some(match mask {
                0 => compare(word, control?, VSSHI_SETTINGS).into(),
                1 => if word & (1 << start) != 0 { "On" } else { "Off" }.into(),
                _ => ((word >> start) & mask).to_string(),
            })
        }), label);
        rows.push(Row::new(name, category, "Training", "Left")
            .with_extra("phy_bytes", Extra::Bool(true))
            .with_extra("advanced_details", Extra::Str(format!("DDR I/O byte offset 0x78. {details}")))
            .with_sides(side(0, "ChA"), side(1, "ChB")));
    }
    let output = |ch, label| {
        Side::value(Value::lazy(move || {
            let codes = std::array::from_fn(|byte| Some((lane(ch, byte)? >> 24).to_string()));
            Some(phy_lane_summary_text(&codes))
        })).named(label)
    };
    rows.push(Row::new("Data VSSHi Raw Output Byte", category, "Training", "Left")
        .with_extra("phy_bytes", Extra::Bool(true))
        .with_extra("advanced_details", Extra::Str("Upper byte at DDR I/O offset 0x78, sampled sequentially. Zero can occur on lanes without an independent output. No voltage conversion.".into()))
        .with_sides(output(0, "ChA"), output(1, "ChB")).live());
    rows
}

fn dram_command_vref_rows(base: u64, channels: [Option<u64>; 2], bios_1302: bool) -> Vec<Row> {
    let row = |name, decode: fn(u32, usize) -> String| {
        let side = |channel: usize, label| {
            let value = if channels[channel].is_some() {
                Value::lazy(move || Some(decode(populated_register(base, DDR_IO_VREF_ADJUST)?, channel)))
            } else {
                Value::text(NOT_AVAILABLE)
            };
            Side::value(value).named(label)
        };
        Row::new(name, "DRAM Command Vref", "Training", "Left")
            .with_sides(side(0, "ChA"), side(1, "ChB"))
            .live()
    };
    // Intel's DDR4 pin assignment uses the VrefCA circuit for ChA and the
    // DDR1_VREF_DQ circuit for ChB. The MRC reads both at the same address.
    let mut rows = vec![
        row("DRAM Command Vref Offset Code", |raw, channel| {
            phy_field_code(raw, 7 * channel as u32, 7, true).to_string()
        }),
        row("DRAM Command Vref Status", |raw, channel| {
            let (enable, ready) = [(21, 29), (22, 31)][channel];
            if raw & (1 << enable) == 0 {
                "Disabled"
            } else if raw & (1 << ready) == 0 {
                "Settling"
            } else {
                "Settled"
            }.into()
        }),
    ];
    if bios_1302 {
        // fff73f97..fff73fa7 clamps the updated signed seven-bit
        // field to ±63, excluding the otherwise encodable -64.
        rows.push(row("Command Vref Adjustment Limits", |raw, channel| {
            let (enable, ready) = [(21, 29), (22, 31)][channel];
            let required = (1 << enable) | (1 << ready);
            let code = phy_field_code(raw, 7 * channel as u32, 7, true);
            if raw & required != required || code == -64 { return NOT_AVAILABLE.into() }
            format!("{:+}…{:+}", -63 - code, 63 - code)
        }).with_extra("advanced_details", Extra::Str(
            "BIOS 1302 code changes to reach −63 and +63 from this channel's settled command Vref offset. These are encoding limits, not stability margins.".into())));
    }
    rows
}

// Adjacent sensor rows can share a packed register. Sample it once per
// short burst, including failed reads, so the fields describe one update.
fn compensation_sensors(base: u64, rows: &[Row], now: impl Fn() -> Instant + Clone + Send + Sync + 'static) -> Vec<Row> {
    let mut samples = std::collections::BTreeMap::new();
    let fields = rows.iter().filter_map(|row| {
        if row.tab != "Training" || !row.live { return None }
        let ReadSpec::Field(field) = row.read.as_ref()? else { return None };
        Some((row.name.as_str(), field.address, field.bit_start, field.bit_length.unsigned_abs(), None))
    });
    let differences = [
        ("DQ Drive Down Minus Up", DDR_IO_DQ_DRIVE_COMP, DQ_DRIVE_SHIFTS),
        ("DQ ODT Down Minus Up", DDR_IO_DQ_ODT_COMP, DQ_ODT_SHIFTS),
        ("Command Drive Down Minus Up", DDR_IO_COMMAND_COMP, COMMAND_DRIVE_SHIFTS),
        ("Control Drive Down Minus Up", DDR_IO_CONTROL_COMP, CONTROL_DRIVE_SHIFTS),
        ("Clock Drive Down Minus Up", DDR_IO_CLOCK_COMP, CLOCK_DRIVE_SHIFTS),
    ].map(|(name, register, [up, down])| (name, base + register, down, 6, Some(up)));
    fields.chain(differences).map(|(name, address, start, width, subtract)| {
        let sample = samples.entry(address).or_insert_with(|| Arc::new(Mutex::new(None::<(Instant, Option<u32>)>))).clone();
        let now = now.clone();
        Row::new(format!("{name} Live"), "DDR4 Compensation", sensors::SENSOR_TAB, "Left")
            .with_display_name(name)
            .with_extra("hide_when_blank", Extra::Bool(true))
            .with_lazy(move || {
                let mut cached = sample.lock().ok()?;
                let time = now();
                let raw = match *cached {
                    Some((then, value)) if time.saturating_duration_since(then) < Duration::from_millis(25) => value,
                    _ => {
                        let value = populated_register(address, 0);
                        *cached = Some((time, value));
                        value
                    }
                }?;
                Some(match subtract {
                    Some(up) => compensation_delta(raw, [up, start]),
                    None => phy_field_code(raw, start, width, false),
                }.to_string())
            }).live()
    }).collect()
}

// STRIX Z270E BIOS 1302, SiliconPreMem fff838ad selector 2. The
// pull-up alone selects the comparison direction, including at code 32.
fn z270e_drive_selection_rows(base: u64) -> [Row; 4] {
    [
        ("DQ", DDR_IO_DQ_DRIVE_COMP, DQ_DRIVE_SHIFTS),
        ("Command", DDR_IO_COMMAND_COMP, COMMAND_DRIVE_SHIFTS),
        ("Control", DDR_IO_CONTROL_COMP, CONTROL_DRIVE_SHIFTS),
        ("Clock", DDR_IO_CLOCK_COMP, CLOCK_DRIVE_SHIFTS),
    ].map(|(signal, register, shifts)| {
        Row::new(format!("{signal} BIOS Drive Selection"), "BIOS 1302 Drive Selection", "IMC", "Right")
            .with_extra("advanced_details", Extra::Str(format!(
                "BIOS 1302 selector 2 applied to live pull-up / pull-down codes. Shows the lower code when pull-up ≤ 32, otherwise the higher. This is a calculation, not a saved boot value.\n{}\n{}",
                describe_field(register, shifts[0], 6), describe_field(register, shifts[1], 6))))
            .with_lazy(move || {
                let raw = populated_register(base, register)?;
                let [up, down] = shifts.map(|shift| (raw >> shift) & 63);
                let code = if up <= 32 { up.min(down) } else { up.max(down) };
                let source = if up == down { "both" } else if up == code { "up" } else { "down" };
                Some(format!("{up} / {down} → {code} ({source})"))
            }).live()
    })
}

const SLEW_CONTROL: u64 = 0x3a18;

fn trained_compensation_trims(base: u64, occupancy: [Option<u32>; 2], ranks: [[u32; 2]; 2]) -> LaneWords {
    [0, 1].map(|ch| {
        let mask = expected_rank_mask(ranks[ch]);
        std::array::from_fn(|lane| {
            if mask == 0 || occupancy[ch]? & 15 != mask {
                return None;
            }
            populated_register(base, ddr_io_lane_offset(ch, lane) + DDR_IO_DATA_OFFSET_COMP)
        })
    })
}

fn phy_compensation_rows(base: u64) -> Vec<Row> {
    const VREF_CONTROL: u64 = DDR_IO_COMP_VREF_CONTROL;
    const DDR_IO_VREF_CONTROL: u64 = 0x74;
    let number = || Formula::func(|value| value.to_string());
    let signed = |width: u32| Formula::func(move |value| {
        let shift = 64 - width;
        (((value as i64) << shift) >> shift).to_string()
    });
    let row = |name, category, column, register, start, width, formula| {
        Row::new(name, category, "Training", column)
            .with_field(FieldRead::new(base + register, start, width))
            .with_formula(formula)
    };
    // The Kaby Lake MRC reads the trained drive and slew codes at these
    // offsets. The programmed Vref and slew control fields are shared.
    let drives = [
        ("DQ", "Data Compensation", "Left", DDR_IO_DQ_DRIVE_COMP, DQ_DRIVE_SHIFTS, (20, 5), 11, 0),
        ("Command", "Command Compensation", "Left", DDR_IO_COMMAND_COMP, COMMAND_DRIVE_SHIFTS, (0, 6), 20, 5),
        ("Control", "Control Compensation", "Right", DDR_IO_CONTROL_COMP, CONTROL_DRIVE_SHIFTS, (0, 6), 24, 10),
        ("Clock", "Clock Compensation", "Right", DDR_IO_CLOCK_COMP, CLOCK_DRIVE_SHIFTS, (0, 5), 28, 15),
    ];
    let mut rows: Vec<_> = drives.into_iter().flat_map(|(signal, category, column, register, [up, down], (slew, width), vref, control)| {
        let field = |label, register, start, width, formula| {
            row(format!("{signal} {label}"), category, column, register, start, width, formula)
        };
        [
            field("Drive Pull-up Code", register, up, 6, number()).live(),
            field("Drive Pull-down Code", register, down, 6, number()).live(),
            field("Slew Compensation Code", register, slew, width, number()).live(),
            field("Drive Vref Code", VREF_CONTROL, vref, 4, signed(4)),
            field("Slew Control Code", SLEW_CONTROL, control, 5, number()),
            // Kaby Lake stores a zero-based stage count and the DLL cycle
            // select in each five-bit group.
            field("Slew DLL Lock", SLEW_CONTROL, control, 5, Formula::func(|raw| {
                let reference = if raw & 0x10 == 0 { "Phase" } else { "Cycle" };
                format!("{reference}, {} stages", (raw & 0xf) + 1)
            })),
        ]
    }).collect();
    // The older Intel CMD/CTL/CLK layout places TCO between slew and
    // drive. Only the surrounding fields are confirmed by the Kaby Lake
    // reader, so keep the raw values separate from confirmed DQ TCO.
    for (signal, register, start) in [
        ("Command", DDR_IO_COMMAND_COMP, 6),
        ("Control", DDR_IO_CONTROL_COMP, 6),
        ("Clock", DDR_IO_CLOCK_COMP, 5),
    ] {
        rows.push(row(format!("{signal} TCO Candidate"), "Clock-to-Output Candidates", "Right",
            register, start, 6, number())
            .with_extra("advanced_details", Extra::Str(format!(
                "{}\nRaw six-bit field. The earlier Intel layout identifies this position as clock-to-output compensation. Its function on Z270 is unverified.",
                describe_field(register, start, 6))))
            .live());
    }
    // Both drive directions share a Vref field on this generation. Sample
    // the pair from one register so a compensation update cannot split it.
    let pair = |signal: &str, register, [up, down]: [u32; 2], vref, width| {
        Row::new(format!("{signal} Up / Down / Vref"), "Compensation Codes", "IMC", "Right")
            .with_lazy(move || {
                let raw = populated_register(base, register)?;
                let reference = phy_field_code(populated_register(base, VREF_CONTROL)?, vref, width, true);
                let up = phy_field_code(raw, up, 6, false);
                let down = phy_field_code(raw, down, 6, false);
                Some(format!("{up} / {down} / {reference}"))
            })
            .live()
    };
    rows.extend(drives.map(|(signal, _, _, register, shifts, _, vref, _)| pair(signal, register, shifts, vref, 4)));
    rows.push(pair("DQ ODT", DDR_IO_DQ_ODT_COMP, DQ_ODT_SHIFTS, 15, 5));
    // Keep both directions in the same snapshot even during recalibration.
    let drive_change = |signal: &str, register: u64, shifts: [u32; 2]| {
        let initial = OnceLock::new();
        Row::new(format!("{signal} Up / Down Change"), "Compensation Change", "IMC", "Right")
            .with_extra("advanced_details", Extra::Str(format!(
                "Signed pull-up / pull-down change from the first valid pair.\n{}\n{}",
                describe_field(register, shifts[0], 6), describe_field(register, shifts[1], 6))))
            .with_lazy(move || {
                let raw = populated_register(base, register)?;
                let pair = shifts.map(|shift| phy_field_code(raw, shift, 6, false));
                let first = initial.get_or_init(|| pair);
                Some(format!("{:+} / {:+}", pair[0] - first[0], pair[1] - first[1]))
            }).live()
    };
    rows.extend(drives.map(|(signal, _, _, register, shifts, _, _, _)| drive_change(signal, register, shifts)));
    rows.push(drive_change("DQ ODT", DDR_IO_DQ_ODT_COMP, DQ_ODT_SHIFTS));
    rows.push(Row::new("DQ Fixed ODT Check", "Compensation Codes", "IMC", "Right")
        .with_extra("advanced_details", Extra::Str(
            "Shared ODT pull-down minus pull-up compared with the signed fixed offset. Excludes byte trims.".into()))
        .with_lazy(move || {
            let policy = populated_register(base, VREF_CONTROL)?;
            if policy & (1 << 10) == 0 { return Some("Inactive".into()) }
            let expected = phy_field_code(policy, 4, 6, true);
            let actual = compensation_delta(populated_register(base, DDR_IO_DQ_ODT_COMP)?, DQ_ODT_SHIFTS);
            let status = if actual == expected { "Match" } else { "Differs" };
            Some(format!("{actual:+} / {expected:+} ({status})"))
        }).live());
    // Each signal has its own SComp result on Z270. Keep the initial
    // valid sample for comparison; a driver failure is not a zero code.
    rows.extend(drives.map(|(signal, _, _, register, _, (shift, width), _, _)| {
        let initial = OnceLock::new();
        Row::new(format!("{signal} SComp Code Live"), "SComp (current / initial / change)", "IMC", "Right")
            .with_extra("advanced_details", Extra::Str(format!(
                "{}\nShared slew compensation code, first valid sample and signed change.",
                describe_field(register, shift, width as u32))))
            .with_lazy(move || {
                let current = phy_field_code(populated_register(base, register)?, shift, width as u32, false);
                let first = *initial.get_or_init(|| current);
                Some(format!("{current} / {first} / {:+}", current - first))
            }).live()
    }));
    let data = |name: &str, register, start, width, formula| {
        row(name.to_string(), "Data Compensation", "Left", register, start, width, formula)
    };
    rows.extend([
        data("DQ Tx Clock Output Code", DDR_IO_DQ_DRIVE_COMP, 26, 6, number()).live(),
        data("DQ ODT Pull-up Code", DDR_IO_DQ_ODT_COMP, 0, 6, number()).live(),
        data("DQ ODT Pull-down Code", DDR_IO_DQ_ODT_COMP, 26, 6, number()).live(),
        data("DQ ODT Vref Code", VREF_CONTROL, 15, 5, signed(5)),
        data("DQ Static ODT", VREF_CONTROL, 3, 1, Formula::map(&[(0, "Enabled"), (1, "Disabled")])),
        data("DQ Fixed ODT Offset", VREF_CONTROL, 10, 1, on_off()),
        // MRC stores pull-down minus pull-up as a six-bit code and enables
        // the offset separately in bit 10.
        data("DQ Fixed ODT Delta Code", VREF_CONTROL, 4, 7, Formula::func(|raw| {
            if raw & (1 << 6) == 0 {
                "Inactive".into()
            } else {
                phy_field_code(raw as u32, 0, 6, true).to_string()
            }
        })),
    ]);
    let loop_mode = || Formula::map(&[(0, "Closed loop"), (1, "Open loop")]);
    // Kaby Lake uses Broadwell's VSSHi compensation layout. The regulator
    // target and output are codes in the controller's own scale.
    let vsshi = |name: &str, register, start, width, formula| {
        row(name.to_string(), "VSSHi Compensation", "Left", register, start, width, formula)
    };
    rows.extend([
        vsshi("VSSHi Pull-up Vref Code", VSSHI_COMP, 0, 6, number()),
        vsshi("VSSHi VT Offset Code", VSSHI_COMP, 6, 5, number()),
        vsshi("VSSHi VT Slope A Code", VSSHI_COMP, 11, 3, number()),
        vsshi("VSSHi VT Slope B Code", VSSHI_COMP, 14, 3, number()),
        vsshi("VSSHi Pull-up Multiplier", VSSHI_COMP, 17, 7, number()),
        vsshi("VSSHi Pull-down Multiplier", VSSHI_COMP, 24, 7, number()),
        vsshi("VSSHi Target Code", VSSHI_CONTROL, 0, 6, number()),
        vsshi("VSSHi High BW Divider Code", VSSHI_CONTROL, 6, 2, number()),
        vsshi("VSSHi Low BW Divider Code", VSSHI_CONTROL, 8, 2, number()),
        vsshi("VSSHi Sample Divider Code", VSSHI_CONTROL, 10, 3, number()),
        vsshi("VSSHi Loop Mode", VSSHI_CONTROL, 13, 1, loop_mode()),
        vsshi("VSSHi Bandwidth Error Code", VSSHI_CONTROL, 14, 2, number()),
        vsshi("VSSHi Panic Driver", VSSHI_CONTROL, 16, 1, on_off()),
        vsshi("VSSHi Panic Voltage Code", VSSHI_CONTROL, 18, 4, number()),
        vsshi("VSSHi Gain Boost", VSSHI_CONTROL, 22, 1, on_off()),
        vsshi("VSSHi Output Code", VSSHI_CONTROL, 24, 8, number()).live(),
    ]);
    // The Kaby Lake MRC programs the shared Vref regulator at byte 0.
    // This register controls the loop that supplies the trained references.
    let vref = |name: &str, start, width, formula| {
        row(name.to_string(), "Vref Regulation", "Right", DDR_IO_VREF_CONTROL, start, width, formula)
    };
    rows.extend([
        vref("Vref High BW Divider Code", 0, 2, number()),
        vref("Vref Low BW Divider Code", 2, 2, number()),
        vref("Vref Sample Divider Code", 4, 3, number()),
        vref("Vref Loop Mode", 7, 1, loop_mode()),
        vref("Vref Low BW Error Code", 8, 2, number()),
        vref("Vref High Bandwidth", 10, 1, on_off()),
        vref("Vref VT Slope A Code", 15, 3, number()),
        vref("Vref VT Slope B Code", 12, 3, number()),
        vref("Vref VT Offset Code", 18, 3, number()),
        vref("Vref Output Code", 24, 8, number()).live(),
    ]);
    let sensors = compensation_sensors(base, &rows, Instant::now);
    rows.extend(sensors);
    rows
}

fn phy_maintenance_rows(base: u64) -> [Row; 8] {
    const PERIODIC_COMP: u64 = 0x5f08;
    const COMP_OVERRIDE: u64 = 0x3a20;
    let row = |name, register, start, width, formula| {
        Row::new(name, "PHY Maintenance", "Training", "Right")
            .with_field(FieldRead::new(base + register, start, width))
            .with_formula(formula)
    };
    let code = || Formula::func(|value| value.to_string());
    // The MRC sets bit 0 while training to suspend periodic compensation.
    // DDR I/O Misc Control holds the weak-lock timing codes.
    [
        row("Periodic DDR Compensation", PERIODIC_COMP, 0, 1, Formula::map(&[(0, "Enabled"), (1, "Disabled")])).live(),
        row("DDR Compensation Interval Code", PERIODIC_COMP, 1, 4, code()).live(),
        row("Weak Lock Wake Code", DDR_IO_MISC_CONTROL, 0, 2, code()),
        row("Weak Lock Sleep Code", DDR_IO_MISC_CONTROL, 2, 3, code()),
        row("Weak Lock Latency Code", DDR_IO_MISC_CONTROL, 6, 4, code()),
        row("Level Shifter Compensation Override", COMP_OVERRIDE, 24, 3, code()),
        // The MRC programs this shared CBEN field from the byte codes.
        row("Shared Data Clock Buffer Enable Code", DATA_CLOCK_BUFFER_COMP, 17, 3, code()),
        // The MRC waits for RCOMP status bit 16 before proceeding.
        row("DDR Compensation Ready", DDR_RCOMP_STATUS, 16, 1, Formula::map(&[(0, "Waiting"), (1, "Ready")])).live(),
    ]
}

fn scheduler_reset_rows(channels: [Option<u64>; 2]) -> impl Iterator<Item = Row> {
    RESET_COMMANDS.into_iter().enumerate().map(move |(bit, command)| {
        channel_row(
            &format!("N:1 Reset on {command}"), "Command", "IMC", "Left",
            channels.map(|base| base.map(|b| FieldRead::new(b + SCHEDULER, 2, 18))),
            Formula::func(move |raw| {
                let state = if raw & (1 << (14 + bit)) != 0 { "On" } else { "Off" };
                match n_to_one(raw) {
                    Ok(_) => state.into(),
                    Err(RatioError::Inactive) => format!("{state} (inactive)"),
                    Err(RatioError::Invalid) => format!("{state} (invalid ratio)"),
                }
            }),
        ).with_extra("advanced_details", Extra::Str(
            "Programmed command trigger for resetting the N:1 counter after the reset delay. Requires N:1 mode and a ratio of 1–7.".into(),
        ))
    })
}

fn dimm_scheduler_rows(channels: [Option<u64>; 2], ranks: [[u32; 2]; 2]) -> impl Iterator<Item = Row> {
    // Intel 332688 and 335196 document one scheduler bit per physical DIMM.
    (0..2).flat_map(move |slot| [
        ("×8 Devices", 10, Formula::map(&[(0, "No"), (1, "Yes")])),
        ("Address Mirroring", 8, on_off()),
    ].into_iter().filter_map(move |(label, shift, formula)| {
        let fields = [0, 1].map(|channel| {
            let base = channels[channel]?;
            (ranks[channel][slot] != 0).then(|| FieldRead::new(base + SCHEDULER, shift + slot as u32, 1))
        });
        fields.iter().any(Option::is_some).then(|| channel_row(
            &format!("DIMM {slot} {label}"), "Command", "Training", "Left", fields, formula,
        ).with_extra("dimm_slot", Extra::Int(slot as i64)))
    }))
}

fn latency_masks(channels: [Option<u64>; 2], ranks: [[u32; 2]; 2]) -> [u32; 2] {
    // Empty ranks can retain plausible reset values. Only compare snapshots
    // when the MRC occupancy and the controller DIMM geometry agree.
    [0, 1].map(|ch| {
        let mask = channels[ch].and_then(|base| populated_register(base, RANK_OCCUPANCY))
            .map_or(0, |raw| raw & 15);
        if mask == expected_rank_mask(ranks[ch]) { mask } else { 0 }
    })
}

fn trained_rank_latencies(channels: [Option<u64>; 2], masks: [u32; 2]) -> Vec<Row> {
    let samples = [0, 1].map(|ch| {
        let base = channels[ch]?;
        if masks[ch] == 0 { return None; }
        Some((masks[ch], populated_register(base, ROUND_TRIP_LATENCY)?, populated_register(base, IO_LATENCY)?))
    });
    let mut rows = Vec::new();
    for id in 0..4 {
        let values = samples.map(|sample| {
            let (mask, rtl, iol) = sample?;
            let rtl = ((rtl >> (8 * id)) & 0x7f) as i32;
            let iol = ((iol >> (4 * id)) & 15) as i32;
            (mask & (1 << id) != 0 && rtl > 0).then_some((rtl, iol))
        });
        if values == [None, None] {
            continue;
        }
        let side = |ch: usize, label| {
            let pair = values[ch].map(|(rtl, iol)| format!("{rtl} / {iol}"));
            Side::value(Value::text(pair.unwrap_or_else(|| NOT_AVAILABLE.into()))).named(label)
        };
        let slot = id / 2;
        let rank = id % 2;
        let start = rows.len();
        rows.push(Row::new(format!("MC0 R{id} RTL / IOL"), "Trained Ranks", "RTL", "Left")
            .with_display_name(format!("R{id} DIMM {slot} R{rank} RTL / IOL"))
            .with_sides(side(0, "ChA"), side(1, "ChB")));
        if let [Some((a, ia)), Some((b, ib))] = values {
            rows.push(Row::new(format!("MC0 R{id} RTL / IOL Difference"), "Channel B minus A", "RTL", "Right")
                .with_display_name(format!("R{id} RTL / IOL"))
                .with_value(format!("{:+} / {:+}", b - a, ib - ia)));
        }
        for row in &mut rows[start..] {
            tag_sampled_rank(row, id, &values);
        }
    }
    rows
}

fn latency_rows(channels: [Option<u64>; 2], ranks: [[u32; 2]; 2]) -> Vec<Row> {
    let row = |name: &str, category: &str, column: &str, register, start, width, slot_rank: Option<(usize, u32)>| {
        let fields = [0, 1].map(|channel| {
            let channel_base = channels[channel]?;
            if let Some((slot, rank)) = slot_rank
                && rank >= ranks[channel][slot]
            {
                return None;
            }
            Some(FieldRead::new(channel_base + register, start, width))
        });
        let mut row = channel_row(name, category, "RTL", column, fields, Formula::func(|value| value.to_string()));
        if let Some((slot, rank)) = slot_rank {
            tag_rank(&mut row, slot as u32 * 2 + rank, ranks);
        }
        row
    };
    let masks = latency_masks(channels, ranks);
    let mut rows = trained_rank_latencies(channels, masks);
    // ASUS MemTweakIt's Skylake/Kaby Lake read path uses DIMM 0 R0/R1
    // followed by DIMM 1 R0/R1 for all three registers.
    for (label, category, column, register, stride, width, legacy_rank_zero) in [
        ("RTL", "Round Trip Latency", "Left", ROUND_TRIP_LATENCY, 8, 7, true),
        ("IOL", "I/O Latency", "Right", IO_LATENCY, 4, 4, true),
        ("WR Add Delay", "Write Leveling", "Left", WRITE_ADDITIONAL_DELAY, 2, 2, false),
    ] {
        for slot in 0..2 {
            let base_name = format!("{label} DIMM {slot}");
            for rank in 0..2 {
                let display_name = format!("{base_name} Rank {rank}");
                // Keep existing row names for rank 0 in snapshots and exports.
                let name = if legacy_rank_zero && rank == 0 { base_name.as_str() } else { display_name.as_str() };
                let shift = (slot as u32 * 2 + rank) * stride;
                let id = slot as u32 * 2 + rank;
                let [a, b] = masks.map(|mask| i64::from((mask >> id) & 1));
                rows.push(row(name, category, column, register, shift, width, Some((slot, rank)))
                    .with_extra("rtl_metric", Extra::Str(label.into()))
                    .with_extra("rtl_channels", Extra::Int(a | (b << 1)))
                    .with_display_name(&display_name));
            }
        }
    }
    rows.extend([
        row("Dec WRD", "Write Leveling", "Left", WRITE_ADDITIONAL_DELAY, 31, 1, None)
            .with_formula(on_off()),
        row("IOL Offset", "I/O Latency", "Right", IO_LATENCY, 16, 7, None),
        row("RFR Delay", "I/O Latency", "Right", IO_LATENCY, 24, 7, None),
    ]);
    rows
}

fn refresh_stagger_rows(channels: [Option<u64>; 2]) -> [Row; 5] {
    // The Z270E MRC programs the per-channel refresh stagger register here.
    // Intel 615212 documents this field layout, including refresh type on BA.
    let field = |name, start, width, formula| channel_row(
        name, "Refresh", "IMC", "Right",
        channels.map(|base| base.map(|base| FieldRead::new(base + REFRESH_STAGGER, start, width))),
        formula,
    );
    [
        field("Refresh Stagger", 11, 1, on_off()),
        field("Refresh Stagger Mode", 11, 2, Formula::map(&[
            (0, "Inactive"), (1, "Per DIMM"), (2, "Inactive"), (3, "Per Channel"),
        ])),
        field("Refresh Stagger Interval", 0, 12, Formula::func(|value| {
            if value & (1 << 11) == 0 { "Inactive".into() } else { format!("{} DCLK", value & 0x7ff) }
        })),
        field("Stolen Refresh", 13, 1, Formula::map(&[(0, "Enabled"), (1, "Disabled")])),
        field("Refresh Type on BA Pins", 14, 1, on_off()),
    ]
}

fn memory_request_status(base: u64) -> Option<String> {
    // Z270E BIOS 1302 polls MC_BIOS_REQ[31] until the request finishes.
    // This bit indicates a pending transaction, not an overclocking switch.
    let request = populated_register(base, MC_BIOS_REQUEST)?;
    if request & (1 << 31) != 0 {
        return Some("Pending".into());
    }
    let rate = legacy_mrc_clock(request)?;
    let latched = populated_register(base, MC_BIOS_DATA).and_then(legacy_mrc_clock);
    if populated_register(base, MC_BIOS_REQUEST)? != request {
        return None;
    }
    Some(match latched {
        Some(actual) if actual == rate => "Idle (rate matched)",
        Some(_) => "Idle (rate differs)",
        None => "Idle",
    }.into())
}

fn controller_rows(base: u64, channels: [Option<u64>; 2]) -> Vec<Row> {
    const DDR_SCRAMBLER: u64 = 0x2000;
    let config = |name, bit| {
        channel_row(
            name, "Features", "IMC", "Left",
            [0, 1].map(|channel| channels[channel].map(|_| FieldRead::new(base + INTRA_CHANNEL[channel], bit, 1))),
            on_off(),
        )
    };
    let refresh = |name, start, width, formula| {
        channel_row(
            name, "Refresh", "IMC", "Right",
            channels.map(|base| base.map(|base| FieldRead::new(base + REFRESH_POLICY, start, width))),
            formula,
        )
    };
    let dimm = |slot| {
        let side = |channel: usize, label| {
            Side::value(Value::lazy(move || {
                channels[channel]?;
                let intra = populated_register(base, INTRA_CHANNEL[channel])?;
                let data = populated_register(base, DIMM_DECODE[channel])?;
                dimm_info(intra, data, slot)
            })).named(label)
        };
        Row::new(format!("Controller DIMM {slot}"), "DIMM Geometry", "IMC", "Middle")
            .with_extra("dimm_slot", Extra::Int(i64::from(slot)))
            .with_sides(side(0, "ChA"), side(1, "ChB"))
    };
    let population = |channel: usize, label| Side::value(Value::lazy(move || {
        let dimms = populated_register(base, DIMM_DECODE[channel])?;
        let occupied = [dimms, dimms >> 16].into_iter().filter(|data| data & DIMM_SIZE_MASK != 0).count();
        Some(occupied.to_string())
    })).named(label);
    vec![
        Row::new("Realtime Memory", "Features", "IMC", "Right")
            .with_display_name("Memory Request Busy")
            .with_field(FieldRead::new(base + MC_BIOS_REQUEST, 31, 1))
            .with_formula(Formula::map(&[(0, "Idle"), (1, "Pending")]))
            .with_extra("advanced_details", Extra::Str(
                "MC_BIOS_REQ run/busy status. This flag tracks a memory clock request, independent of the requested ratio encoding.".into()))
            .live(),
        Row::new("Memory Clock Request", "Features", "IMC", "Right")
            .with_lazy(move || memory_request_status(base))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
        // The IMC view mirrors the newer platforms' raw scheduler codes.
        // System Info and Training decode the active mode and bubble interval.
        channel_row("CMD Stretch Code", "Command", "IMC", "Left",
            channels.map(|base| base.map(|base| FieldRead::new(base + SCHEDULER, 2, 2))),
            Formula::func(|code| code.to_string())),
        channel_row("N:1 Ratio", "Command", "IMC", "Left",
            channels.map(|base| base.map(|base| FieldRead::new(base + SCHEDULER, 2, 5))),
            Formula::func(|raw| match n_to_one(raw) {
                Ok(ratio) => ratio.to_string(),
                Err(RatioError::Inactive) => format!("{} (inactive)", raw >> 2),
                Err(reason) => reason.label(),
            })),
        // The Z270E MRC sets bit 0 when it enables scrambling on a channel.
        channel_row(
            "Memory Scrambler", "Features", "IMC", "Left",
            [0, 1].map(|channel| {
                channels[channel].map(|_| FieldRead::new(base + DDR_SCRAMBLER + 4 * channel as u64, 0, 1))
            }),
            on_off(),
        ).live(),
        config("Rank Interleave", 4),
        config("Enhanced Interleave Mode", 8),
        config("High-order Rank Interleave", 24),
        channel_row(
            "High-order Interleave Address", "Features", "IMC", "Left",
            [0, 1].map(|channel| {
                channels[channel].map(|_| FieldRead::new(base + INTRA_CHANNEL[channel], 24, 7))
            }),
            Formula::func(|value| {
                if value & 1 == 0 { "Inactive".into() } else { format!("Bit {}", 20 + (value >> 4)) }
            }),
        ),
        Row::new("Channel L Mapping", "DIMM Geometry", "IMC", "Middle")
            .with_field(FieldRead::new(base + INTER_CHANNEL, 4, 1))
            .with_formula(Formula::map(&[(0, "ChA"), (1, "ChB")])),
        Row::new("Channel S Capacity", "DIMM Geometry", "IMC", "Middle")
            .with_field(FieldRead::new(base + INTER_CHANNEL, 12, 7))
            .with_formula(Formula::func(|value| format!("{value} GB"))),
        dimm(0),
        dimm(1),
        Row::new("DIMMs per Channel", "DIMM Geometry", "IMC", "Middle")
            .with_sides(population(0, "ChA"), population(1, "ChB")),
        refresh("Opportunistic Refresh Idle", 0, 8, Formula::func(|value| format!("{value} DCLK"))),
        refresh("High-priority Refresh Threshold", 8, 4, Formula::func(|value| format!("{value} × tREFI"))),
        refresh("Panic Refresh Threshold", 12, 4, Formula::func(|value| format!("{value} × tREFI"))),
        refresh("Maximum Refresh Interval", 25, 7, Formula::func(|value| {
            format!("{} DCLK", value * 1024)
        })),
        // The Z270E MRC enables refresh at bit 3 and waits for bit 5
        // after asserting the completion request at bit 7.
        Row::new("DRAM Refresh Engine", "Refresh", "IMC", "Right")
            .with_field(FieldRead::new(base + CONTROLLER_INIT_STATE, 3, 1))
            .with_formula(on_off())
            .live(),
        Row::new("Self-refresh", "Power Down", "IMC", "Right")
            .with_lazy(move || {
                let raw = populated_register(base, SELF_REFRESH_CONFIG)?;
                Some(if raw & (1 << 16) != 0 { "Enabled" } else { "Disabled" }.into())
            })
            .live(),
        Row::new("Self-refresh Idle Timer", "Power Down", "IMC", "Right")
            .with_lazy(move || {
                let raw = populated_register(base, SELF_REFRESH_CONFIG)?;
                if raw & (1 << 16) == 0 {
                    return Some("Inactive".into());
                }
                let cycles = raw & 0xffff;
                (cycles >= 512).then(|| format!("{cycles} cycles"))
            })
            .live(),
        Row::new("MRC Revision", "Features", "IMC", "Left")
            .with_lazy(move || mrc_revision(base)),
        Row::new("MRC Initialization", "Features", "IMC", "Left")
            .with_field(FieldRead::new(base + CONTROLLER_INIT_STATE, 5, 3))
            .with_formula(Formula::func(|bits| match bits & 0b101 {
                0b101 => "Complete".into(),
                0b100 => "Awaiting acknowledgment".into(),
                _ => "In progress".into(),
            })),
        Row::new("DRAM Clock Output", "Features", "IMC", "Left")
            .with_field(FieldRead::new(base + CONTROLLER_INIT_STATE, 22, 1))
            .with_formula(on_off())
            .live(),
        Row::new("Memory Controller Lock Mask", "Features", "IMC", "Left")
            .with_field(FieldRead::new(base + MEMORY_CONTROLLER_LOCK, 0, 32))
            .with_formula(Formula::func(|value| format!("0x{value:02X}"))),
    ]
}

fn power_down_rows(channels: [Option<u64>; 2]) -> [Row; 10] {
    let field = |name, register, start, width, formula| {
        let fields = channels.map(|base| base.map(|base| FieldRead::new(base + register, start, width)));
        channel_row(name, "Power Down", "IMC", "Right", fields, formula).live()
    };
    // Intel §7.22 describes the common 0x4c40 view. Kaby Lake exposes the
    // same layout at 0x4040 and 0x4440 in the individual channel blocks.
    let mut mode = field("Power Down", POWER_DOWN_CONFIG, 12, 2, Formula::map(&[
        (0, "Disabled"), (1, "APD"), (2, "PPD"), (3, "APD + PPD"),
    ]));
    mode.lone_channel_alone = true;
    [
        mode,
        field("Power Down Idle Timer", POWER_DOWN_CONFIG, 0, 14, Formula::func(|value| {
            if value >> 12 == 0 { "Inactive".into() } else { format!("{} DCLK", value & 0xfff) }
        })),
        field("Power Down Scope", POWER_DOWN_CONFIG, 15, 1, Formula::map(&[(0, "Per rank"), (1, "Whole channel")])),
        field("Precharge Power Down Exit", POWER_DOWN_CONFIG, 13, 2, Formula::map(&[
            (0, "Inactive"), (1, "Fast (tXP)"), (2, "Inactive"), (3, "Slow (tXPDLL)"),
        ])),
        field("CKE Thermal Throttle Policy", POWER_DOWN_CONFIG, 24, 1, Formula::map(&[(0, "Enabled"), (1, "Disabled")])),
        field("Thermal Power Down Idle Timer", POWER_DOWN_CONFIG, 16, 9, Formula::func(|value| {
            if value & (1 << 8) != 0 { "Inactive".into() } else { format!("{value} cycles") }
        })),
        // The Z270E MRC programs SCHED_CBIT[6] through the broadcast address
        // and adjusts the low byte of the separate idle timer during training.
        field("Page Close Idle Timeout", SCHEDULER_CONTROL, 6, 1, Formula::map(&[(0, "Enabled"), (1, "Disabled")])),
        field("Page Close Idle Timer Code", PAGE_CLOSE_IDLE_TIMER, 0, 8, Formula::func(|value| value.to_string())),
        field("Active Power Down Enable", POWER_DOWN_CONFIG, 12, 1, on_off()),
        field("Precharge Power Down Enable", POWER_DOWN_CONFIG, 13, 1, on_off()),
    ]
}

fn current_controller_clock(base: u64, source: Option<MemoryClock>) -> Option<MemoryClock> {
    match source {
        Some(MemoryClock::SystemAgent(_)) => populated_register(base, SA_PERFORMANCE_STATUS)
            .and_then(Qclk::from_status).map(MemoryClock::SystemAgent),
        Some(MemoryClock::Mrc(_)) => populated_register(base, MC_BIOS_DATA).and_then(legacy_mrc_clock),
        _ => None,
    }
}

// Normal 1× refresh at 7.8 µs. Keep the time reference independent of
// the controller's tREFI, which can be changed by the memory profile.
const NORMAL_GAP_NS: f64 = 9.0 * 7800.0;

fn low_power_window_rows(base: u64, channels: [Option<u64>; 2], clock: Option<MemoryClock>) -> Vec<Row> {
    if !matches!(clock, Some(MemoryClock::SystemAgent(_) | MemoryClock::Mrc(_))) { return Vec::new() }
    #[derive(Clone, Copy)]
    enum Window { Gap, PowerDown, Normal, Locked, Reentry }
    use Window::*;
    [
        (Gap, "Max gap vs 70.2 µs", "Programmed tREFIx9 minus nine nominal 7.8 µs intervals. Positive means longer. Assumes normal 1× refresh without a temperature override."),
        (PowerDown, "tPD range (normal 1×)", "DDR4 power-down residence reference, minimum tCKE to 9 × 7.8 µs. Assumes normal temperature and 1× refresh. Actual time in power-down is unknown."),
        (Normal, "tCKESR min + tXS", "Minimum CKE low pulse plus normal exit for commands that do not require DLL lock. Assumes CA parity off, clock running, no extra time asleep."),
        (Locked, "tCKESR min + tXSDLL", "Minimum CKE low pulse plus programmed exit for commands requiring a locked DLL. Assumes CA parity off, clock running, no extra time asleep."),
        (Reentry, "SR exit to re-entry (tXS + tRFC)", "Normal exit followed by one refresh before re-entering self-refresh or power-down. Excludes scheduling delays and special exit modes."),
    ].into_iter().map(|(window, name, details)| {
        let side = |channel: Option<u64>, label| Side::value(Value::lazy(move || {
            let channel = channel?;
            let c = current_controller_clock(base, clock)?;
            let rate = c.mts();
            if !(1600.0..=3200.0).contains(&rate) { return None }
            let ns = |cycles: u32| f64::from(cycles) * c.tck_ns();
            let low = minimum_cke(rate);
            let self_refresh = || {
                if populated_register(base, SELF_REFRESH_CONFIG)? & (1 << 16) == 0 { return None }
                populated_register(channel, SELF_REFRESH_TIMING)
            };
            let cycles = match window {
                Gap => {
                    let difference = ns(maximum_refresh_cycles(channel)?) - NORMAL_GAP_NS;
                    return Some(format!("{difference:+.2} ns"));
                }
                PowerDown => {
                    if populated_register(channel, POWER_DOWN_CONFIG)? & 0x3000 == 0 { return None }
                    return Some(format!("{:.2} ns to {:.1} µs", ns(low), NORMAL_GAP_NS / 1000.0));
                }
                Locked => {
                    let dll = self_refresh()? & 0xfff;
                    if dll == 0 { return None }
                    low + 1 + dll
                }
                Normal | Reentry => {
                    let trfc = (populated_register(channel, REFRESH_TIMING)? >> 16) & 0x3ff;
                    if trfc == 0 { return None }
                    let xs = trfc + exit_margin_cycles(self_refresh()?);
                    xs + if matches!(window, Reentry) { trfc } else { low + 1 }
                }
            };
            Some(format!("{cycles} DCLK ({:.2} ns)", ns(cycles)))
        })).named(label);
        Row::new(name, "DDR4 Low Power References", "IMC", "Right")
            .with_sides(side(channels[0], "ChA"), side(channels[1], "ChB"))
            .with_extra("advanced_details", Extra::Str(details.into())).live()
    }).collect()
}

fn idle_counter_rows(base: u64, channels: [Option<u64>; 2], clock: Option<MemoryClock>) -> [Row; 4] {
    // Intel 335196 §§7.22 and 7.42. These counts survive their enable bits
    // being cleared. Compare the two CKE timers from a single policy sample.
    let channel = |name, render: fn(u32) -> String, details: &str| {
        let side = |address: Option<u64>, label| Side::value(Value::lazy(move || {
            Some(render(populated_register(address?, POWER_DOWN_CONFIG)?))
        })).named(label);
        Row::new(name, "Idle Counters", "IMC", "Right")
            .with_sides(side(channels[0], "ChA"), side(channels[1], "ChB"))
            .with_extra("advanced_details", Extra::Str(details.into())).live()
    };
    [
        channel("PD Idle Counter", |policy| {
            let count = policy & 0xfff;
            if policy & 0x3000 == 0 { format!("{count} (inactive)") } else { count.to_string() }
        }, "Programmed 12-bit idle count. APD or PPD must be enabled for normal power-down entry."),
        channel("Thermal Idle Counter", |policy| {
            let count = (policy >> 16) & 0xff;
            if policy & (1 << 24) != 0 { format!("{count} (inactive)") } else { count.to_string() }
        }, "Programmed 8-bit count selected when CKE thermal throttling is asserted. This does not indicate current throttling."),
        channel("Thermal Minus Normal Idle", |policy| {
            if policy & 0x3000 == 0 || policy & (1 << 24) != 0 { return "Inactive".into(); }
            let normal = (policy & 0xfff) as i32;
            let thermal = ((policy >> 16) & 0xff) as i32;
            format!("{:+} cycles", thermal - normal)
        }, "Negative values mean a shorter countdown under thermal throttling. Both countdown policies must be enabled."),
        Row::new("Self-refresh Idle Counter", "Idle Counters", "IMC", "Right")
            .with_lazy(move || {
                let raw = populated_register(base, SELF_REFRESH_CONFIG)?;
                let count = raw & 0xffff;
                Some(if raw & (1 << 16) == 0 {
                    format!("{count} (inactive)")
                } else if count < 512 {
                    format!("{count} (below minimum)")
                } else if let Some(c) = current_controller_clock(base, clock) {
                    format!("{count} ({:.2} ns)", f64::from(count) * c.tck_ns())
                } else {
                    count.to_string()
                })
            })
            .with_extra("advanced_details", Extra::Str(
                "Controller-wide idle threshold for self-refresh. Valid counts are 512–65535. Time uses the sampled controller clock and excludes entry and exit latency.".into(),
            )).live(),
    ]
}

fn power_down_policy_rows(base: u64, channels: [Option<u64>; 2], clock: Option<MemoryClock>) -> [Row; 10] {
    // Intel 335196 §7.22. The controller can update the idle timer and
    // power-down selection at runtime. Read the current policy per channel.
    let duration = move |cycles: u32| {
        match current_controller_clock(base, clock) {
            Some(c) => format!("{cycles} DCLK ({:.2} ns)", f64::from(cycles) * c.tck_ns()),
            None => format!("{cycles} DCLK"),
        }
    };
    #[derive(Clone, Copy)]
    enum Delay {
        Idle,
        PageTimer,
        Field(u32, u32),
        Exit { ppd: bool, include_cke: bool },
    }
    use Delay::*;
    [
        ("Power Down Entry Delay", Idle),
        ("PPD Exit to CAS", Exit { ppd: true, include_cke: false }),
        ("APD to PPD Timer Check", PageTimer),
        ("APD Exit (tXP)", Exit { ppd: false, include_cke: false }),
        ("Read to PD (tRDPDEN)", Field(16, 127)),
        ("Write to PD (tWRPDEN)", Field(24, 127)),
        ("Precharge to PD (tPRPDEN)", Field(14, 3)),
        ("PD CKE Low (tCKE)", Field(0, 15)),
        ("APD tCKE + Exit", Exit { ppd: false, include_cke: true }),
        ("PPD tCKE + Exit", Exit { ppd: true, include_cke: true }),
    ].map(|(name, delay)| {
        let side = |channel: Option<u64>, label| Side::value(Value::lazy(move || {
            let channel = channel?;
            let policy = populated_register(channel, POWER_DOWN_CONFIG)?;
            let mode = (policy >> 12) & 3;
            match delay {
                Idle => (mode != 0).then(|| duration(policy & 0xfff)),
                Field(shift, mask) => {
                    if mode == 0 { return None; }
                    let cycles = (populated_register(channel, POWER_DOWN)? >> shift) & mask;
                    (cycles != 0).then(|| duration(cycles))
                }
                Exit { ppd, include_cke } => {
                    let required = if ppd { 2 } else { 1 };
                    if mode & required == 0 {
                        return None;
                    }
                    let timing = populated_register(channel, POWER_DOWN)?;
                    let slow = ppd && policy & (1 << 14) != 0;
                    let exit = if slow { (timing >> 8) & 63 } else { (timing >> 4) & 15 };
                    let cke = timing & 15;
                    if exit == 0 || (include_cke && cke == 0) { return None; }
                    Some(duration(if include_cke { cke + exit } else { exit }))
                }
                PageTimer => {
                    if mode != 3 {
                        return Some("Not required".into());
                    }
                    let disabled = populated_register(channel, SCHEDULER_CONTROL)? & (1 << 6) != 0;
                    Some(if disabled { "Required timer disabled" } else { "Timer enabled" }.into())
                }
            }
        })).named(label);
        let row = Row::new(name, "Power Down", "IMC", "Right")
            .with_sides(side(channels[0], "ChA"), side(channels[1], "ChB"))
            .live();
        if matches!(delay, Exit { include_cke: true, .. }) {
            row.with_extra("advanced_details", Extra::Str(
                "Programmed tCKE plus tXP (tXPDLL for slow PPD). Excludes the idle timer, command scheduling and extra time asleep. Actual latency varies.".into()
            ))
        } else {
            row
        }
    })
}

fn ddr_energy_unit_pj(scale: u64) -> f64 {
    1e12 / (1u64 << (30 + (scale & 7))) as f64
}

fn dimm_energy_rows(base: u64, ranks: [[u32; 2]; 2], clock: Option<MemoryClock>) -> Vec<Row> {
    let mut rows = Vec::new();
    // §7.53: the base energy unit is 2^(-30-scale) joules. The tables in
    // §§7.6–7.10 and 7.16–7.20 store firmware coefficients per physical slot.
    let Some(scale) = populated_register(base, DDR_ENERGY_SCALE) else { return rows };
    let picajoules_per_count = ddr_energy_unit_pj(u64::from(scale));
    for slot in 0..2 {
        if ranks[0][slot] == 0 && ranks[1][slot] == 0 {
            continue;
        }
        for (name, offset, bits, unit) in [
            ("Idle Energy", DIMM_IDLE_ENERGY, 6, "pJ/cycle"),
            ("Power Down Energy", DIMM_POWER_DOWN_ENERGY, 6, "pJ/cycle"),
            ("Activate + Precharge Energy", DIMM_ACTIVATE_ENERGY, 8, "pJ"),
            ("Read CAS Energy", DIMM_READ_ENERGY, 8, "pJ"),
            ("Write CAS Energy", DIMM_WRITE_ENERGY, 8, "pJ"),
        ] {
            let fields = [0, 1].map(|channel| {
                (ranks[channel][slot] != 0).then(|| FieldRead::new(
                    base + offset + channel as u64 * CHANNEL_STRIDE, slot as u32 * 8, bits,
                ))
            });
            rows.push(channel_row(
                &format!("DIMM {slot} {name}"), &format!("DIMM {slot} Energy Model"), "IMC", "Middle", fields,
                Formula::func(move |coefficient| format!("{:.1} {unit}", coefficient as f64 * picajoules_per_count)),
            ).with_extra("dimm_slot", Extra::Int(slot as i64)));
        }
        let Some(clock @ (MemoryClock::SystemAgent(_) | MemoryClock::Mrc(_))) = clock else { continue };
        // Intel 335196 §§7.6–7.7 specify energy for one idle DIMM clock
        // with CKE on/off. pJ per clock divided by ns per clock gives mW.
        let mw_per_count = picajoules_per_count / clock.tck_ns();
        let model = [0, 1].map(|ch| {
            if ranks[ch][slot] == 0 { return None }
            let coefficient = |reg| {
                let raw = populated_register(base + ch as u64 * CHANNEL_STRIDE, reg)?;
                let count = (raw >> (slot * 8)) & 63;
                (count != 0).then_some(f64::from(count) * mw_per_count)
            };
            Some((coefficient(DIMM_IDLE_ENERGY)?, coefficient(DIMM_POWER_DOWN_ENERGY)?))
        });
        if model.iter().all(Option::is_none) { continue }
        for (name, delta) in [("Idle Power CKE On / Off", false), ("Idle Power On Minus Off", true)] {
            let side = |ch: usize, label| {
                let value = model[ch].map(|(on, off)| if delta {
                    format!("{:+.1} mW", on - off)
                } else {
                    format!("{on:.1} / {off:.1} mW")
                });
                Side::value(Value::text(value.unwrap_or_else(|| NOT_AVAILABLE.into()))).named(label)
            };
            rows.push(Row::new(format!("DIMM {slot} {name}"), format!("DIMM {slot} Energy Model"), "IMC", "Middle")
                .with_sides(side(0, "ChA"), side(1, "ChB"))
                .with_extra("dimm_slot", Extra::Int(slot as i64))
                .with_extra("advanced_details", Extra::Str(format!(
                    "Modeled idle power from firmware CKE-on and CKE-off energy coefficients at {:.1} MHz MCLK. Actual power depends on state residency and memory traffic.",
                    clock.mts() / 2.0))));
        }
    }
    rows
}

fn memory_layout_rows(layout: MemoryLayout) -> [Row; 3] {
    let row = |name| Row::new(name, "DIMM Geometry", "IMC", "Middle");
    let capacity = |gb| format!("{gb} GB");
    let side = |gb, label| Side::value(Value::text(capacity(gb))).named(label);
    [
        row("Per-channel Capacity").with_sides(side(layout.capacity[0], "ChA"), side(layout.capacity[1], "ChB")),
        row("Dual-channel Capacity").with_value(capacity(layout.interleaved())),
        row("Single-channel Capacity").with_value(capacity(layout.non_interleaved())),
    ]
}

fn topology_rows(base: u64, channels: [Option<u64>; 2], layout: MemoryLayout) -> Vec<Row> {
    // Match the decoded sockets to the MRC mask before reporting how
    // many ranks could participate. An enabled policy alone is insufficient.
    let topology = [0, 1].map(|ch| {
        let channel = channels[ch]?;
        let intra = populated_register(base, INTRA_CHANNEL[ch])?;
        let dimms = populated_register(base, DIMM_DECODE[ch])?;
        if channel_capacity(dimms) != layout.capacity[ch] { return None }
        let halves = [0, 1].map(|slot| dimm_slot_data(intra, dimms, slot));
        if halves.iter().any(|&h| h & DIMM_SIZE_MASK != 0 && dimm_geometry(h).is_none()) { return None }
        let ranks = halves.map(dimm_rank_count);
        let mask = expected_rank_mask(ranks);
        let trained = populated_register(channel, RANK_OCCUPANCY)? & 15;
        if mask == 0 || mask != trained { return None }
        let large = intra & 1;
        if ranks[large as usize] == 0 { return None }
        let small = if ranks[(1 - large) as usize] == 0 { EM_DASH.into() } else { format!("DIMM {}", 1 - large) };
        let count = mask.count_ones();
        let policy = match (count, intra & (1 << 4) != 0) {
            (1, _) => "Single rank",
            (_, false) => "Disabled",
            (_, true) => "Enabled, multiple ranks",
        };
        Some([format!("DIMM {large} / {small}"), count.to_string(), policy.into()])
    });
    let mut rows = Vec::new();
    if topology.iter().any(Option::is_some) {
        for (i, name) in ["DIMM L / S Mapping", "Trained Ranks per Channel", "Rank Interleave Eligibility"].into_iter().enumerate() {
            let side = |ch: usize, label| Side::value(Value::text(
                topology[ch].as_ref().map_or(NOT_AVAILABLE, |values| values[i].as_str())
            )).named(label);
            rows.push(Row::new(name, "DIMM Geometry", "IMC", "Middle").with_sides(side(0, "ChA"), side(1, "ChB")));
        }
    }
    let total = layout.capacity.iter().sum::<u32>();
    if total != 0 {
        let percent = 100.0 * f64::from(layout.interleaved()) / f64::from(total);
        rows.push(Row::new("Dual-channel Share of DRAM", "Channel Interleave", "IMC", "Middle")
            .with_value(format!("{percent:.1} %")));
        if layout.non_interleaved() != 0 {
            let channel = if layout.capacity[0] > layout.capacity[1] { "ChA" } else { "ChB" };
            rows.push(Row::new("Single-channel Region", "Channel Interleave", "IMC", "Middle")
                .with_value(format!("{channel} · {} GB", layout.non_interleaved())));
        }
    }
    rows
}

fn channel_interleave_rows(base: u64, layout: MemoryLayout) -> [Row; 5] {
    let row = |name, decode: fn(u32) -> String| {
        Row::new(name, "Channel Interleave", "IMC", "Middle").with_lazy(move || {
            if layout.interleaved() == 0 {
                return Some("Inactive".into());
            }
            populated_register(base, CHANNEL_HASH).map(decode)
        })
    };
    // The Z270E MRC writes these fields at the offset documented for Comet
    // Lake. They describe the interleaved region on Flex Memory setups.
    const HASH_ENABLED: u32 = 1 << 28;
    [
        row("Channel Hash", |raw| {
            if raw & HASH_ENABLED != 0 { "Enabled".into() } else { "Disabled".into() }
        }),
        row("Channel Interleave Granularity", |raw| {
            let index = if raw & HASH_ENABLED != 0 { (raw >> 24) & 7 } else { 0 };
            format!("{} B", 64 << index)
        }),
        row("Channel Hash Mask", |raw| {
            if raw & HASH_ENABLED != 0 {
                format!("0x{:04X}", (raw >> 6) & 0x3fff)
            } else {
                "Inactive".into()
            }
        }),
        row("Channel Interleave Bit", |raw| {
            let index = if raw & HASH_ENABLED != 0 { (raw >> 24) & 7 } else { 0 };
            format!("A{}", 6 + index)
        }),
        row("Channel XOR Inputs (model)", |raw| {
            if raw & HASH_ENABLED == 0 { return "Inactive".into() }
            // Intel 615212 §3.2.40 includes the interleave bit even
            // when firmware omits it from the explicit address mask.
            let effective = raw | (1 << (6 + ((raw >> 24) & 7)));
            (6..=19).filter(|bit| effective & (1 << bit) != 0)
                .map(|bit| format!("A{bit}")).collect::<Vec<_>>().join(" ⊕ ")
        }).with_extra("advanced_details", Extra::Str(
            "Modeled request address bits for the interleaved region. Includes the selected interleave bit exactly once. Does not identify the channel serving a physical address.".into())),
    ]
}

fn memory_map_rows(read: impl Fn(u32) -> Option<u32>) -> Option<Vec<Row>> {
    // Host bridge registers from Intel 335196 §3.19–3.20 and §3.30–3.37.
    // Addresses are MiB-aligned. Some low bits hold a configuration lock.
    let wide = |offset| Some(u64::from(read(offset)?) | (u64::from(read(offset + 4)?) << 32));
    let address = |offset| {
        let value = wide(offset)?;
        (value & !(DRAM_ADDRESS_MASK | 1) == 0).then_some(value & DRAM_ADDRESS_MASK)
    };
    let low_address = |offset| {
        let value = u64::from(read(offset)?);
        let mask = FOUR_GIB - MIB;
        (value & !(mask | 1) == 0).then_some(value & mask)
    };
    let installed = address(0xa0)?;
    let low = low_address(0xbc)?;
    let high = address(0xa8)?;
    if low == 0 || low > installed || (high != 0 && high < low) {
        return None;
    }
    let remap_base = address(0x90)?;
    let remap_limit = address(0x98)?;
    let reclaimed = if remap_base <= remap_limit {
        // The low 20 bits of the limit decode as ones, so the end is inclusive.
        let end = remap_limit + MIB;
        let size = end - remap_base;
        if remap_base < FOUR_GIB || end != high || size > FOUR_GIB - low {
            return None;
        }
        size
    } else {
        if high > installed {
            return None;
        }
        0
    };

    let mib = |bytes| format!("{} MiB", bytes / MIB);
    let row = |name, value| Row::new(name, "Firmware Memory Map", "IMC", "Left").with_value(value);
    let mut rows = vec![
        row("Installed DRAM (TOM)", mib(installed)),
        row("Low DRAM Address Span", mib(low)),
        row("Upper DRAM Address Span", mib(high.saturating_sub(FOUR_GIB))),
        row("Address Gap Below 4 GiB", mib(FOUR_GIB - low)),
        row("DRAM Remapping", if reclaimed == 0 { "Disabled".into() } else {
            format!("Enabled ({} reclaimed)", mib(reclaimed))
        }),
    ];

    if let (Some(me_base), Some(mask)) = (address(0x70), wide(0x78))
        && mask & !(DRAM_ADDRESS_MASK | (1 << 11) | (1 << 10)) == 0
    {
        if mask & (1 << 11) == 0 {
            rows.push(row("DRAM Reserved for Intel ME", mib(0)));
        } else {
            let size = (!mask & DRAM_ADDRESS_MASK) + MIB;
            if size.is_power_of_two() && me_base & (size - 1) == 0 && me_base + size <= installed {
                rows.push(row("DRAM Reserved for Intel ME", mib(size)));
            }
        }
    }
    if let (Some(tseg), Some(gtt), Some(graphics)) = (low_address(0xb8), low_address(0xb4), low_address(0xb0))
        && tseg != 0 && tseg <= gtt && gtt <= graphics && graphics <= low
    {
        rows.push(row("DRAM Reserved for SMM", mib(gtt - tseg)));
        rows.push(row("DRAM Reserved for iGPU", mib(low - gtt)));
        rows.push(row("DRAM Reserved for Graphics Page Tables", mib(graphics - gtt)));
        rows.push(row("DRAM Reserved for Graphics Data", mib(low - graphics)));
    }
    // Address spans include firmware reservations. Do not label their
    // sum as usable RAM or subtract the low reservations a second time.
    let upper = high.saturating_sub(FOUR_GIB);
    let mapped = low + upper;
    if mapped <= installed && upper >= reclaimed {
        rows.push(row("Upper Span Excluding Reclaim", mib(upper - reclaimed)));
        rows.push(row("Combined DRAM Address Spans", mib(mapped)));
        rows.push(row("Installed Outside Spans", mib(installed - mapped)));
    }
    Some(rows)
}

fn memory_map_policy_rows(read: impl Fn(u32) -> Option<u32>) -> Vec<Row> {
    // Intel 335196 §§3.13, 3.16, 3.20, and 3.30–3.37. The address
    // registers carry individual locks independent of the IMC lock mask.
    let register = |offset| {
        read(offset).filter(|&raw| raw != ALL_ONES_DWORD && (offset != 0x50 || raw & 0xffff != 0xffff))
    };
    let dpr = register(0x5c);
    let locks = [
        ("Installed DRAM Boundary Lock", register(0xa0), 0),
        ("Low DRAM Boundary Lock", register(0xbc), 0),
        ("Upper DRAM Boundary Lock", register(0xa8), 0),
        ("DRAM Remap Base Lock", register(0x90), 0),
        ("DRAM Remap Limit Lock", register(0x98), 0),
        ("Intel ME Reservation Lock", register(0x78), 10),
        ("SMM Reservation Lock", register(0xb8), 0),
        ("Graphics Page Table Reservation Lock", register(0xb4), 0),
        ("Graphics Data Reservation Lock", register(0xb0), 0),
        ("Graphics Memory Setup Lock", register(0x50), 0),
        ("DMA Protected Range Lock", dpr, 0),
    ];
    let mut rows: Vec<_> = locks.into_iter().filter_map(|(name, raw, bit)| {
        let locked = raw? & (1 << bit) != 0;
        Some(Row::new(name, "Firmware Memory Locks", "IMC", "Middle")
            .with_value(if locked { "Locked" } else { "Unlocked" }))
    }).collect();
    if let Some(raw) = dpr {
        let row = |name| Row::new(name, "DMA Protected Range", "IMC", "Right");
        rows.extend([
            row("DMA Protected Range Policy").with_value(if raw & 4 != 0 { "Enabled" } else { "Disabled" }),
            row("DMA Protected Range Status").with_value(if raw & 2 != 0 { "Active" } else { "Inactive" }),
            row("DMA Protected Range Size").with_value(format!("{} MiB", (raw >> 4) & 0xff)),
        ]);
    }
    rows
}

fn capability_rows(capabilities: u32) -> [Row; 4] {
    // CAPID0.A describes CPU SKU capabilities, independent of the board
    // sockets or the active memory configuration.
    let row = |name| Row::new(name, "CPU Capabilities", "IMC", "Left");
    [
        row("CPU ECC Capability").with_value(if capabilities & CAPID_ECC_DISABLED == 0 { "Supported" } else { "Unsupported" }),
        row("CPU Max DIMMs per Channel").with_value(if capabilities & (1 << 14) == 0 { "2" } else { "1" }),
        row("CPU Max Memory Channels").with_value(if capabilities & (1 << 12) == 0 { "2" } else { "1" }),
        // Kaby Lake MRC uses CAPID0.A bit 3 to enable the memory OC path.
        row("CPU Memory Overclocking").with_value(if capabilities & CAPID_MEMORY_OC != 0 {
            "Supported"
        } else {
            "Unsupported"
        }),
    ]
}

fn vtd_rows(base: u64, capabilities: u32) -> Vec<Row> {
    let row = |name: &str| Row::new(name, "Intel VT-d", "System Info", "Left");
    // CAPID0.A.VTDD describes SKU support. The remapping unit's read-only
    // global status describes what software has enabled on that unit.
    let supported = capabilities & (1 << 23) == 0;
    let mut rows = vec![row("CPU VT-d Capability")
        .with_value(if supported { "Supported" } else { "Unsupported" })];
    if !supported {
        return rows;
    }

    const ADDRESS_MASK: u64 = ((1 << 39) - 1) & !0xfff;
    // Intel 335196 §§7.43–7.44, 8.1–8.5 and 10.1–10.5.
    for (unit, offset) in [("PCIe/DMI", 0x5410), ("Integrated Graphics", 0x5400)] {
        let bar = base + offset;
        let Some(raw) = read_physical_memory_int(bar, 8).filter(|&raw| raw & !(ADDRESS_MASK | 1) == 0)
        else { continue };
        let interface = row(&format!("{unit} Remapping Interface"));
        if raw & 1 == 0 {
            rows.push(interface.with_value("Disabled"));
            continue;
        }
        let registers = raw & ADDRESS_MASK;
        let version = if registers == 0 { None } else { read_dword(registers) };
        let Some(version) = version.filter(|&value| (0x10..=0xff).contains(&value)) else {
            rows.push(interface.with_value(NOT_AVAILABLE));
            continue;
        };
        rows.push(interface.with_value(format!("Enabled (VT-d {}.{})", version >> 4, version & 0xf)));
        let status_row = |name: &str, bit: u32| row(&format!("{unit} {name}"))
            .with_lazy(move || {
                // Firmware or the OS may change the aperture across suspend.
                // Verify it still points to the sampled unit before reading.
                if read_physical_memory_int(bar, 8) != Some(raw) {
                    return None;
                }
                let enabled = populated_register(registers, 0x1c)? & (1 << bit) != 0;
                Some(if enabled { "Enabled" } else { "Disabled" }.into())
            })
            .live();
        rows.push(status_row("DMA Translation", 31));
        if let Some(extended) = populated_register(registers, 0x10) {
            for (name, feature, bit) in [("Interrupt Remapping", 3, 25), ("Queued Invalidation", 1, 26)] {
                rows.push(if extended & (1 << feature) != 0 {
                    status_row(name, bit)
                } else {
                    row(&format!("{unit} {name}")).with_value("Unsupported")
                });
            }
        }
    }
    rows
}

fn pci_link_capability_rows(capabilities: u32) -> [Row; 2] {
    // Intel 335196 §3.40. Each fuse disables Gen 3 on its own CPU link.
    let row = |name, bit: u32| Row::new(name, "Motherboard", "System Info", "Left")
        .with_value(if (capabilities >> bit) & 1 == 0 { "Supported" } else { "Unsupported" });
    [
        row("CPU PCIe Gen 3 Capability", 20),
        row("CPU DMI Gen 3 Capability", 15),
    ]
}

#[derive(Clone, Copy)]
enum DdrFuse {
    Disabled,
    Uncapped,
    Rate(u32),
}

impl DdrFuse {
    fn label(self) -> String {
        match self {
            Self::Disabled => "Disabled".into(),
            Self::Uncapped => "No fuse cap".into(),
            Self::Rate(rate) => format!("{rate} MT/s"),
        }
    }

    fn comparison(self, q: Qclk) -> String {
        let reference = if q.reference_100mhz { "100 MHz" } else { "133⅓ MHz" };
        match self {
            Self::Disabled | Self::Uncapped => format!("{reference} · {}", self.label()),
            Self::Rate(limit) => {
                let rate = q.mhz().round() as u32;
                let delta = i64::from(rate) - i64::from(limit);
                format!("{reference} · {rate} / {limit} MT/s ({delta:+})")
            }
        }
    }
}

fn ddr4_reference_100_fuse(capabilities: u32) -> DdrFuse {
    // Kaby Lake MRC also applies the PLL_REF100_CFG fuse from CAPID0.B
    // to DDR4. The firmware can override capped ratios when memory OC is fused on.
    match (capabilities >> 21) & 7 {
        0 => DdrFuse::Disabled,
        7 => DdrFuse::Uncapped,
        code => DdrFuse::Rate((code + 6) * 200),
    }
}

fn ddr4_reference_100_fuse_row(capabilities: u32) -> Row {
    Row::new("CPU DDR4 100 MHz Reference Fuse Rate", "CPU Capabilities", "IMC", "Left")
        .with_value(ddr4_reference_100_fuse(capabilities).label())
}

fn ddr4_reference_133_fuse(capabilities: u32) -> Option<DdrFuse> {
    // CAPID0.C names DMFC_DDR4 on Skylake/Kaby Lake. The common frequency
    // codes are documented on later parts. The Kaby Lake bench has code 2.
    if capabilities & !0x000f_c000 != 0 {
        return None;
    }
    Some(match (capabilities >> 17) & 7 {
        0 => DdrFuse::Uncapped,
        1 => DdrFuse::Rate(2667),
        2 => DdrFuse::Rate(2400),
        3 => DdrFuse::Rate(2133),
        4 => DdrFuse::Rate(1867),
        5 => DdrFuse::Rate(1600),
        _ => return None,
    })
}

fn ddr4_fused_rate_row(capabilities: u32) -> Option<Row> {
    Some(Row::new("CPU DDR4 Fused Rate Limit", "CPU Capabilities", "IMC", "Left")
        .with_display_name("CPU DDR4 133 MHz Reference Fuse Rate")
        .with_value(ddr4_reference_133_fuse(capabilities)?.label()))
}

fn active_fuse_row(base: u64, cap_b: Option<u32>, cap_c: Option<u32>) -> Option<Row> {
    let ref100 = cap_b.filter(|&v| v != ALL_ONES_DWORD).map(ddr4_reference_100_fuse);
    let ref133 = cap_c.and_then(ddr4_reference_133_fuse);
    if ref100.is_none() && ref133.is_none() { return None }
    Some(Row::new("Active Reference · Run / Fuse", "Memory Clock Setup", "IMC", "Left")
        .with_lazy(move || {
            let q = Qclk::from_status(populated_register(base, SA_PERFORMANCE_STATUS)?)?;
            let limit = if q.reference_100mhz { ref100 } else { ref133 }?;
            Some(limit.comparison(q))
        })
        .with_extra("advanced_details", Extra::Str(
            "Nominal running DDR rate minus the CPU fuse rate for the selected DRAM reference. Memory overclocking can override this value. A positive difference does not establish instability.".into()))
        .with_extra("hide_when_blank", Extra::Bool(true)).live())
}

fn timing_clock_check(base: u64, snapshot: MemoryClock) -> Option<Row> {
    if matches!(snapshot, MemoryClock::Smbios(_)) { return None }
    Some(Row::new("Timing Snapshot Clock Check", "Memory Clock Setup", "IMC", "Left")
        .with_lazy(move || {
            let now = current_controller_clock(base, Some(snapshot))?;
            Some(if now == snapshot {
                "Unchanged".into()
            } else if (now.mts() - snapshot.mts()).abs() <= 1.0 {
                "Reference changed".into()
            } else {
                format!("Rate changed · {:.0} → {:.0} MT/s", snapshot.mts(), now.mts())
            })
        })
        .with_extra("advanced_details", Extra::Str(
            "Compares the original timing source with its current ratio and reference. Reopen Viewer after changing memory clocks to refresh the startup timing calculations.".into()))
        .with_extra("hide_when_blank", Extra::Bool(true)).live())
}

fn ecc_mode(intra_channel: u32) -> u32 {
    // Intel 335197 §§7.38–7.39 document both channel decoder fields.
    (intra_channel >> 12) & 3
}

fn ecc_rows(base: u64, channels: [Option<u64>; 2], capabilities: u32) -> Vec<Row> {
    let row = Row::new("Error Correction", "Features", "IMC", "Left");
    if capabilities & CAPID_ECC_DISABLED != 0 {
        return vec![row.with_value("Unsupported by CPU")];
    }
    let mode = |channel: usize, label| Side::value(Value::lazy(move || {
        channels[channel]?;
        match ecc_mode(populated_register(base, INTRA_CHANNEL[channel])?) {
            0 => Some("Disabled".into()),
            3 => Some("Enabled".into()),
            _ => None,
        }
    })).named(label);
    let mut rows = vec![row.with_sides(mode(0, "ChA"), mode(1, "ChB"))];
    for (channel, channel_base) in channels.into_iter().enumerate() {
        let Some(channel_base) = channel_base else { continue };
        if populated_register(base, INTRA_CHANNEL[channel]).map(ecc_mode) != Some(3) {
            continue;
        }
        let label = ["ChA", "ChB"][channel];
        rows.push(Row::new(format!("ECC {label} Error Flags"), "Errors", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                // The OS may clear these latches while servicing an error.
                // Intel 335197 §§7.3 and 7.15, also used by Linux ie31200_edac.
                let log = populated_register(channel_base, ECC_ERROR_LOG)?;
                Some(match log & 3 {
                    0 => "Clear",
                    1 => "Correctable",
                    2 => "Uncorrectable",
                    _ => "Correctable, Uncorrectable",
                }.into())
            }).live());
    }
    rows
}

fn ddr_thermal_policy_rows(base: u64, channels: [Option<u64>; 2]) -> [Row; 11] {
    let field = |name, start, width, formula| {
        Row::new(name, "DRAM Thermal Policy", "IMC", "Right")
            .with_field(FieldRead::new(base + DDR_THERMAL_CONTROL, start, width))
            .with_formula(formula)
    };
    [
        field("DRAM Thermal Loop", 0, 2, Formula::map(&[(0, "Disabled"), (1, "Open loop"),
            (2, "Closed loop"), (3, "Closed loop")])),
        field("Refresh Mode", 2, 2, Formula::map(&[(0, "Normal"), (1, "2x (Warm/Hot)"), (2, "2x (Hot)")]))
            .with_extra("advanced_details", Extra::Str(
                "2× Refresh Policy from DDR_PTM_CTL[3:2]. Normal disables thermal doubling here. Rank temperature control is independent of this policy.".into())),
        field("External Thermal Input", 4, 1, on_off()),
        field("Power Down Control", 6, 1, Formula::map(&[(0, "Hardware"), (1, "BIOS")])),
        field("Temperature-controlled Refresh", 8, 1, on_off()),
        field("DRAM Thermal Policy Lock", 5, 1, Formula::map(&[(0, "Unlocked"), (1, "Locked")])),
        channel_row(
            "DRAM RAPL Power Floor", "DRAM Thermal Policy", "IMC", "Right",
            [0, 1].map(|channel| {
                channels[channel].map(|_| FieldRead::new(base + DDR_RAPL_FLOOR, channel as u32 * 8, 8))
            }),
            // Intel §7.54 specifies an unsigned 5.3 W power-budget floor.
            Formula::func(|value| format!("{:.3} W", value as f64 / 8.0)),
        ),
        Row::new("DRAM Thermal Interrupts", "DRAM Thermal Policy", "IMC", "Right")
            .with_field(FieldRead::new(base + DDR_THERMAL_INTERRUPTS, 0, 11))
            .with_formula(Formula::func(|value| ddr_thermal_events(value as u32, "Disabled"))),
        Row::new("DRAM Interrupt Threshold 1 Code", "DRAM Thermal Policy", "IMC", "Right")
            .with_field(FieldRead::new(base + DDR_THERMAL_INTERRUPTS, 16, 8)),
        Row::new("DRAM Interrupt Threshold 2 Code", "DRAM Thermal Policy", "IMC", "Right")
            .with_field(FieldRead::new(base + DDR_THERMAL_INTERRUPTS, 24, 8)),
        Row::new("DRAM Energy Model Scale", "DRAM Thermal Policy", "IMC", "Right")
            .with_field(FieldRead::new(base + DDR_ENERGY_SCALE, 0, 3))
            .with_formula(Formula::func(|scale| format!("{scale} ({:.1} pJ/code)", ddr_energy_unit_pj(scale)))),
    ]
}

fn dimm_thermal_policy_rows(base: u64, ranks: [[u32; 2]; 2]) -> Vec<Row> {
    let mut rows = Vec::new();
    for slot in 0..2 {
        if ranks.iter().all(|channel| channel[slot] == 0) {
            continue;
        }
        // Intel 335196 defines one byte per slot. The channel register stride
        // is four bytes in the PCU window.
        for (name, register) in [
            ("Warm Threshold Code", 0x5890),
            ("Hot Threshold Code", 0x5898),
            ("Warm Throttle Budget Code", DIMM_WARM_BUDGET),
            ("Hot Throttle Budget Code", DIMM_HOT_BUDGET),
        ] {
            let fields = [0, 1].map(|channel| {
                (ranks[channel][slot] != 0).then(|| {
                    FieldRead::new(base + register + 4 * channel as u64, 8 * slot as u32, 8)
                })
            });
            rows.push(channel_row(
                &format!("DIMM {slot} {name}"), &format!("DIMM {slot} Thermal Policy"), "IMC", "Right", fields,
                Formula::func(|code| code.to_string()),
            ).with_extra("dimm_slot", Extra::Int(slot as i64)));
        }
    }
    rows
}

fn thermal_source(control: u32) -> &'static str {
    // CLTM takes precedence over OLTM. EXTTS can raise the loop's
    // reported state, or supply the only state when both loops are off.
    match (control & 3, control & 16 != 0) {
        (0, false) => "No thermal input",
        (0, true) => "External only",
        (1, false) => "Open loop",
        (1, true) => "Open loop + external",
        (_, false) => "Closed loop",
        (_, true) => "Closed loop + external",
    }
}

fn eligible_thermal_flags(control: u32) -> u32 {
    let warm_hot = if control & DDR_THERMAL_INPUTS != 0 { 0x005 } else { 0 };
    let programmable = if control & 2 != 0 { 0x500 } else { 0 };
    warm_hot | programmable
}

fn dimm_state_code(base: u64, channel: usize, slot: usize) -> Option<u32> {
    let raw = populated_register(base, DDR_DIMM_THERMAL_STATUS)?;
    let code = (raw >> (channel * 8 + slot * 2)) & 3;
    (code != 2).then_some(code)
}

fn thermal_monitor_rows(base: u64, ranks: [[u32; 2]; 2]) -> Vec<Row> {
    let row = |name| Row::new(name, "Thermal Monitoring", "IMC", "Right")
        .with_extra("hide_when_blank", Extra::Bool(true)).live();
    let mut rows = vec![
        row("Thermal Status Sources".to_string()).with_lazy(move || {
            Some(thermal_source(populated_register(base, DDR_THERMAL_CONTROL)?).into())
        }),
        row("Monitored DRAM Thresholds".to_string()).with_lazy(move || {
            let control = populated_register(base, DDR_THERMAL_CONTROL)?;
            let interrupts = populated_register(base, DDR_THERMAL_INTERRUPTS)?;
            Some(ddr_thermal_events(eligible_thermal_flags(control) & interrupts, "None"))
        }),
    ];
    for slot in 0..2 {
        if !ranks.iter().any(|ch| ch[slot] > 0) { continue }
        let budget = |channel: usize, label| Side::value(Value::lazy(move || {
            if ranks[channel][slot] == 0 { return None }
            if populated_register(base, DDR_THERMAL_CONTROL)? & DDR_THERMAL_INPUTS == 0 {
                return Some("No thermal input".into());
            }
            let state = dimm_state_code(base, channel, slot)?;
            let (name, offset) = match state {
                0 => return Some("Cold · no warm/hot budget".into()),
                1 => ("Warm", DIMM_WARM_BUDGET),
                3 => ("Hot", DIMM_HOT_BUDGET),
                _ => return None,
            };
            let raw = populated_register(base, offset + 4 * channel as u64)?;
            let code = (raw >> (8 * slot)) & 255;
            Some(format!("{name} · code {code}"))
        })).named(label);
        rows.push(row(format!("DIMM {slot} State / Budget"))
            .with_extra("dimm_slot", Extra::Int(slot as i64))
            .with_extra("advanced_details", Extra::Str(
                "Budget code associated with the current thermal state. See the throttle counter for actual accumulated throttling.".into()))
            .with_sides(budget(0, "ChA"), budget(1, "ChB")));
        // DDR 58B0h/58B4h store PCU temperature bytes. Keep these
        // separate from SPD sensor measurements and MPR refresh codes.
        let temperature = |channel: usize, label| Side::value(Value::lazy(move || {
            if ranks[channel][slot] == 0 || populated_register(base, DDR_THERMAL_CONTROL)? & 2 == 0 {
                return None;
            }
            let raw = populated_register(base, DIMM_PCU_TEMPERATURE[channel])?;
            let code = (raw >> (8 * slot)) & 255;
            (1..255).contains(&code).then(|| code.to_string())
        })).named(label);
        rows.push(row(format!("DIMM {slot} PCU Temperature Code"))
            .with_extra("dimm_slot", Extra::Int(slot as i64))
            .with_extra("advanced_details", Extra::Str(
                "Raw closed-loop PCU temperature byte. Reset and all-ones codes are suppressed. For degrees Celsius use the DIMM's own sensor when available.".into()))
            .with_sides(temperature(0, "ChA"), temperature(1, "ChB")));
    }
    rows
}

fn ddr_thermal_events(flags: u32, empty: &str) -> String {
    let events: Vec<_> = DDR_THERMAL_EVENTS.into_iter()
        .filter_map(|(bit, name)| (flags & (1 << bit) != 0).then_some(name))
        .collect();
    if events.is_empty() { empty.into() } else { events.join(", ") }
}

fn self_refresh_status_row(base: u64) -> Option<Row> {
    // The Kaby Lake MRC on the STRIX Z270E waits for bit 8 to clear
    // after disabling self-refresh, and to assert on forced entry.
    populated_register(base, KABY_LAKE_SELF_REFRESH_STATUS)?;
    Some(Row::new("DRAM Self-refresh Status", "DRAM Power State", sensors::SENSOR_TAB, "Right")
        .with_display_name("Self-refresh (sampled)")
        .with_extra("main_window_live", Extra::Bool(true))
        .with_lazy(move || {
            let status = populated_register(base, KABY_LAKE_SELF_REFRESH_STATUS)?;
            Some(if status & (1 << 8) != 0 { "Active" } else { "Inactive" }.into())
        })
        .with_extra("hide_when_blank", Extra::Bool(true))
        .live())
}

fn ddr_thermal_status_rows(base: u64) -> [Row; 3] {
    let row = |name| Row::new(name, "DRAM Thermal State", sensors::SENSOR_TAB, "Right")
        .with_extra("main_window_live", Extra::Bool(true)).live();
    [
        row("Thermal 2× Refresh").with_lazy(move || {
            // Intel §7.52, §7.60 and §7.90. This is the thermal refresh
            // status flag, independent of the DRAM mode register settings.
            let status = populated_register(base, DDR_THERMAL_STATUS)?;
            if status & (1 << 4) != 0 {
                return Some("Active".into());
            }
            let control = populated_register(base, DDR_THERMAL_CONTROL)?;
            match (control >> 2) & 3 {
                0 => Some("Disabled by firmware".into()),
                1 | 2 => {
                    let interrupts = populated_register(base, DDR_THERMAL_INTERRUPTS)?;
                    let monitored = control & DDR_THERMAL_INPUTS != 0 && interrupts & (1 << 4) != 0;
                    Some(if monitored { "Inactive" } else { "Monitoring disabled" }.into())
                }
                _ => None,
            }
        }),
        row("DRAM Thermal Thresholds").with_lazy(move || {
            let status = populated_register(base, DDR_THERMAL_STATUS)?;
            let control = populated_register(base, DDR_THERMAL_CONTROL)?;
            let interrupts = populated_register(base, DDR_THERMAL_INTERRUPTS)?;
            // The programmable thresholds require closed-loop operation.
            // Warm/hot can use any of the three DDR4 thermal inputs.
            let eligible = eligible_thermal_flags(control);
            let monitored = interrupts & eligible;
            let empty = if monitored != 0 { "Clear" } else { "Monitoring disabled" };
            Some(ddr_thermal_events(status & eligible, empty))
        }),
        row("DRAM Thermal Events").with_lazy(move || {
            // Adjacent sticky log bits capture prior assertions, even when
            // the corresponding current status bit has cleared.
            let status = populated_register(base, DDR_THERMAL_STATUS)?;
            Some(ddr_thermal_events(status >> 1, "Clear"))
        }),
    ]
}

// Preserve dual-channel rows for Advanced and exports. Telemetry needs one
// time series per installed controller slot, even when both values agree.
fn dimm_telemetry(mut row: Row, label: &str, slot: usize, ranks: [[u32; 2]; 2]) -> Row {
    for (ch, key, channel) in [(0, "telemetry_group_a", "ChA"), (1, "telemetry_group_b", "ChB")] {
        if ranks[ch][slot] != 0 {
            row = row.with_extra(key, Extra::Str(format!("DDR4 {channel} DIMM {slot}")));
        }
    }
    row.with_extra("telemetry_label", Extra::Str(label.into()))
        .with_extra("dimm_slot", Extra::Int(slot as i64))
}

// These timers all count 1/1024 s. Keep a baseline per domain/slot.
// A falling count could be either a wrap or a reset, so skip that interval.
fn limiting_share(
    read: impl Fn() -> Option<u32> + Send + Sync + 'static,
    clock: impl Fn() -> Instant + Send + Sync + 'static,
) -> impl Fn() -> Option<String> + Send + Sync {
    let sample = Mutex::new(None::<(Instant, u32, Option<f64>)>);
    move || {
        let mut sample = sample.lock().ok()?;
        let render = |percent: f64| format!("{percent:.2} %");
        // Advanced and Telemetry may request the same sensor in one poll.
        if let Some((then, _, cached)) = *sample
            && clock().saturating_duration_since(then) < Duration::from_millis(100)
        {
            return cached.map(render);
        }
        let Some(count) = read() else {
            *sample = None;
            return None;
        };
        let now = clock();
        let (then, before, _) = sample.replace((now, count, None))?;
        let elapsed = now.checked_duration_since(then)?;
        if elapsed > Duration::from_secs(10) { return None }
        let ticks = elapsed.as_secs_f64() * 1024.0;
        let delta = f64::from(count.checked_sub(before)?);
        // One tick of quantization can straddle a sample boundary.
        if delta > ticks.ceil() { return None }
        let percent = (100.0 * delta / ticks).min(100.0);
        *sample = Some((now, count, Some(percent)));
        Some(render(percent))
    }
}

fn limiting_share_rows(
    base: u64, ranks: [[u32; 2]; 2], clock: impl Fn() -> Instant + Send + Sync + Clone + 'static,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for (name, category, register) in [
        ("Package Power-limited Share", "CPU Frequency Limits", PACKAGE_RAPL_PERFORMANCE),
        ("DRAM Power-limited Share", "DRAM Power Limits", DRAM_RAPL_PERFORMANCE),
    ] {
        let read = move || {
            if register == DRAM_RAPL_PERFORMANCE {
                populated_register(base, DRAM_ENERGY_STATUS).filter(|&raw| raw != 0)?;
            }
            populated_register(base, register)
        };
        rows.push(Row::new(name, category, sensors::SENSOR_TAB, "Right")
            .with_lazy(limiting_share(read, clock.clone()))
            .with_extra("hide_when_blank", Extra::Bool(true)).live());
    }
    for slot in 0..2 {
        if ranks.iter().all(|channel| channel[slot] == 0) { continue }
        let side = |channel: usize, label| {
            let read = move || {
                if ranks[channel][slot] == 0 { return None }
                let raw = populated_register(base, DIMM_THROTTLE_DURATION[channel])?;
                Some((raw >> (16 * slot)) & 0xffff)
            };
            Side::value(Value::lazy(limiting_share(read, clock.clone()))).named(label)
        };
        let row = Row::new(format!("DIMM {slot} Thermal Throttle Share"), "DRAM Thermal State", sensors::SENSOR_TAB, "Right")
            .with_sides(side(0, "ChA"), side(1, "ChB"))
            .with_extra("hide_when_blank", Extra::Bool(true)).live();
        rows.push(dimm_telemetry(row, "Thermal throttle share", slot, ranks));
    }
    rows
}

fn dimm_throttle_rows(base: u64, ranks: [[u32; 2]; 2]) -> Vec<Row> {
    (0..2).filter(|&slot| ranks.iter().any(|channel| channel[slot] != 0))
        .map(|slot| {
            // Each register holds two independent 16-bit timers, in
            // 1/1024-second units. RAPL events are not included (§7.64–7.65).
            let fields = [0, 1].map(|channel| {
                (ranks[channel][slot] != 0).then(|| {
                    FieldRead::new(base + DIMM_THROTTLE_DURATION[channel], (slot * 16) as u32, 16)
                })
            });
            let counter = channel_row(
                &format!("DIMM {slot} Thermal Throttle Counter"), "DRAM Thermal State", sensors::SENSOR_TAB, "Right",
                fields, Formula::func(|ticks| format!("{:.3} s", ticks as f64 / 1024.0)),
            ).live();
            dimm_telemetry(counter, "Throttle time", slot, ranks).with_extra("main_window_live", Extra::Bool(true))
        })
        .collect()
}

fn dimm_thermal_rows(base: u64, ranks: [[u32; 2]; 2]) -> [Row; 2] {
    [0, 1].map(|slot| {
        let side = |channel: usize, label| {
            Side::value(Value::lazy(move || {
                // An idle status register defaults to Cold. Require an active
                // thermal input or loop before interpreting that status.
                if ranks[channel][slot] == 0
                    || populated_register(base, DDR_THERMAL_CONTROL)? & DDR_THERMAL_INPUTS == 0
                {
                    return None;
                }
                match dimm_state_code(base, channel, slot)? {
                    0 => Some("Cold".into()),
                    1 => Some("Warm".into()),
                    3 => Some("Hot".into()),
                    _ => None,
                }
            })).named(label)
        };
        let state = Row::new(format!("DIMM {slot} Thermal State"), "DRAM Thermal State", sensors::SENSOR_TAB, "Right")
            .with_sides(side(0, "ChA"), side(1, "ChB"))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live();
        dimm_telemetry(state, "Thermal state", slot, ranks)
    })
}

fn rank_refresh_temperature(base: u64, channel: u64, rank: u32) -> Option<u8> {
    if populated_register(base, DDR_THERMAL_CONTROL)? & DDR4_TEMPERATURE_CONTROLLED_REFRESH == 0 {
        return None;
    }
    let raw = populated_register(channel, DDR4_MPR_RANK_TEMPERATURE)?;
    Some(raw.to_le_bytes()[rank as usize])
}

fn rank_refresh_code(base: u64, channel: u64, rank: u32) -> Option<&'static str> {
    match rank_refresh_temperature(base, channel, rank)? {
        0 => Some("Cold (single refresh)"),
        1 => Some("Normal (default code)"),
        2 => Some("Hot (double refresh)"),
        _ => None,
    }
}

fn rank_refresh_cycles(base: u64, channel: u64, rank: u32) -> Option<(f64, u32)> {
    let divisor = match rank_refresh_temperature(base, channel, rank)? {
        0 => 1.0,
        2 => 2.0,
        _ => return None,
    };
    let timing = populated_register(channel, REFRESH_TIMING)?;
    let trefi = timing & 0xffff;
    if trefi == 0 { return None }
    // An odd tREFI can give a half-cycle average. Don't assume a rounding
    // direction or that individual refresh commands are evenly spaced.
    Some((f64::from(trefi) / divisor, (timing >> 16) & 0x3ff))
}

fn refresh_us(cycles: f64, clock: MemoryClock) -> String {
    format!("{:.3} µs", cycles * clock.tck_ns() / 1000.0)
}

fn refresh_rate(cycles: f64, clock: MemoryClock) -> String {
    format!("{:.2} kHz", clock.mts() * 500.0 / cycles)
}

fn refresh_share(cycles: f64, recovery: u32) -> Option<String> {
    (recovery > 0 && f64::from(recovery) < cycles)
        .then(|| format!("{:.2} %", f64::from(recovery) * 100.0 / cycles))
}

fn rank_refresh_interval(base: u64, channel: u64, rank: u32, clock: Option<MemoryClock>) -> Option<String> {
    let (cycles, _) = rank_refresh_cycles(base, channel, rank)?;
    match current_controller_clock(base, clock) {
        Some(c) => Some(format!("{cycles} DCLK ({})", refresh_us(cycles, c))),
        _ => Some(format!("{cycles} DCLK")),
    }
}

fn rank_refresh_cost(base: u64, channel: u64, rank: u32, clock: Option<MemoryClock>) -> Option<String> {
    let (cycles, recovery) = rank_refresh_cycles(base, channel, rank)?;
    let rate = current_controller_clock(base, clock).map(|c| refresh_rate(cycles, c));
    let share = refresh_share(cycles, recovery);
    if rate.is_none() && share.is_none() { return None; }
    Some(format!("{} / {}", rate.as_deref().unwrap_or(EM_DASH), share.as_deref().unwrap_or(EM_DASH)))
}

fn rank_refresh_imc_rows(
    base: u64, channels: [Option<u64>; 2], ranks: [[u32; 2]; 2], clock: Option<MemoryClock>,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for id in 0..4u32 {
        let present = ranks.map(|slots| id % 2 < slots[(id / 2) as usize]);
        if !present.contains(&true) { continue }
        let side = |ch: usize, label| {
            let channel = channels[ch].filter(|_| present[ch]);
            Side::value(Value::lazy(move || Some(rank_refresh_code(base, channel?, id)?.into()))).named(label)
        };
        let mut row = Row::new(format!("Rank {id} Refresh Code"), "Temperature-controlled Refresh by Rank", "IMC", "Right")
            .with_sides(side(0, "ChA"), side(1, "ChB"))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .with_extra("advanced_details", Extra::Str(format!(
                "MPR temperature code for DIMM {} rank {}. The default code alone does not establish a refresh multiplier.", id / 2, id % 2)))
            .live();
        tag_rank(&mut row, id, ranks);
        rows.push(row);
        type Estimate = fn(u64, u64, u32, Option<MemoryClock>) -> Option<String>;
        for (label, read, details) in [
            ("tREFI Estimate", rank_refresh_interval as Estimate,
             "Nominal average from channel tREFI and the rank temperature code alone. Cold uses tREFI, hot uses half. Actual command spacing can vary."),
            ("Refresh Rate / tRFC Share", rank_refresh_cost as Estimate,
             "Estimated cadence and fraction of the rank interval occupied by programmed tRFC. Uses only the rank temperature code. Excludes independent thermal overrides. This is not measured bandwidth loss."),
        ] {
            let side = |ch: usize, label| {
                let channel = channels[ch].filter(|_| present[ch]);
                Side::value(Value::lazy(move || read(base, channel?, id, clock))).named(label)
            };
            let mut estimate = Row::new(format!("Rank {id} {label}"), "Refresh Interval by Rank", "IMC", "Right")
                .with_sides(side(0, "ChA"), side(1, "ChB"))
                .with_extra("hide_when_blank", Extra::Bool(true))
                .with_extra("advanced_details", Extra::Str(details.into()))
                .live();
            tag_rank(&mut estimate, id, ranks);
            rows.push(estimate);
        }
    }
    rows
}

fn rank_refresh_temperature_rows(
    base: u64, channels: [Option<u64>; 2], ranks: [[u32; 2]; 2], clock: Option<MemoryClock>,
) -> Vec<Row> {
    // Intel 615212 §8.16 documents one DDR4 MPR result per rank byte.
    // The installed ranks on the Z270E report a different code from the
    // unused ranks' reset value even on DIMMs without an SPD thermal sensor.
    let mut rows = Vec::new();
    for ((label, channel), ranks) in ["ChA", "ChB"].into_iter().zip(channels).zip(ranks) {
        let Some(channel) = channel else { continue };
        for (slot, count) in ranks.into_iter().enumerate() {
            for rank in 0..count {
                let id = slot as u32 * 2 + rank;
                let sensor = |name, short| {
                    Row::new(format!("{label} DIMM {slot} R{rank} {name}"), "DRAM Refresh", sensors::SENSOR_TAB, "Right")
                        .with_extra("telemetry_group", Extra::Str(format!("DDR4 {label} DIMM {slot}")))
                        .with_extra("telemetry_label", Extra::Str(format!("Rank {rank} {short}")))
                        .with_extra("hide_when_blank", Extra::Bool(true))
                        .live()
                };
                rows.push(sensor("Refresh Temperature", "refresh code")
                    .with_display_name(format!("{label} DIMM {slot} R{rank} Temperature Code"))
                    .with_lazy(move || Some(rank_refresh_code(base, channel, id)?.into())));
                // Keep each statistic in a single unit. An unavailable clock
                // must never put a DCLK count into the microsecond history.
                for (name, render) in [
                    ("tREFI estimate", refresh_us as fn(f64, MemoryClock) -> String),
                    ("refresh rate estimate", refresh_rate),
                ] {
                    rows.push(sensor(name, name).with_lazy(move || {
                        let (cycles, _) = rank_refresh_cycles(base, channel, id)?;
                        Some(render(cycles, current_controller_clock(base, clock)?))
                    }));
                }
                rows.push(sensor("tRFC share estimate", "tRFC share estimate").with_lazy(move || {
                    let (cycles, recovery) = rank_refresh_cycles(base, channel, id)?;
                    refresh_share(cycles, recovery)
                }));
            }
        }
    }
    rows
}

const DIMM_SLOTS: [&str; 4] = ["A1", "A2", "B1", "B2"];

fn spd_limit_rows(ranks: [[u32; 2]; 2], clock: Option<MemoryClock>) -> Vec<Row> {
    use crate::memory::spd_profiles::{CHANNEL_LIMITS, channel_limits};
    let Some(clock @ (MemoryClock::SystemAgent(_) | MemoryClock::Mrc(_))) = clock else { return Vec::new() };
    let rate = clock.mts().round() as u32;
    let cache = Arc::new(OnceLock::new());
    CHANNEL_LIMITS.into_iter().enumerate().map(|(index, (label, keys))| {
        let side = |ch: usize, name| {
            let cache = cache.clone();
            Side::value(Value::lazy(move || {
                let table = cache.get_or_init(|| {
                    let modules = read_spd_modules(None, false).unwrap_or_default();
                    channel_limits(&modules, &read_modules(false), ranks, rate)
                });
                table[ch][index].clone()
            })).named(name)
        };
        let mut row = Row::new(format!("SPD {label}"), "JEDEC Channel Limits (nCK)", "Timings", "Left")
            .with_sides(side(0, "ChA"), side(1, "ChB"))
            .with_extra("advanced_details", Extra::Str(format!(
                "JEDEC profiles matching the {rate} MT/s snapshot. CAS options are shared by every DIMM on the channel. Other values are the largest required clock counts. Includes inactive refresh modes. These are profile references, independent of the selected socket."
            )));
        if keys.len() == 1 && keys[0] != "cas_options_mask" {
            row.extra.insert("ddr_transfers_per_second".into(), Extra::Int((clock.mts() * 1_000_000.0).round() as i64));
        }
        row
    }).collect()
}

fn dimm_sensor_addresses(modules: &[SpdRecord], inventory: &[DimmModule]) -> [Option<u8>; 4] {
    let slots = verified_spd_slots(modules, inventory);
    DIMM_SLOTS.map(|label| {
        let (module, _) = modules.iter().zip(&slots).find(|(_, slot)| **slot == Some(label))?;
        if module.get("thermal_sensor").and_then(SpdValue::as_str) != Some("Present") {
            return None;
        }
        let address = u8::try_from(module.get("address")?.as_int()?).ok()?;
        ddr4_tsod::sensor_address(address)
    })
}

fn dimm_temperature_rows(
    discover: impl Fn() -> [Option<u8>; 4] + Send + Sync + 'static,
    read: impl Fn(u8) -> Option<f64> + Send + Sync + 'static,
) -> [Row; 4] {
    let addresses = OnceLock::new();
    let read_slot = Arc::new(move |index: usize| {
        let address = addresses.get_or_init(&discover)[index]?;
        read(address).map(|celsius| format!("{celsius:.1} °C"))
    });
    std::array::from_fn(|index| {
        let read_slot = read_slot.clone();
        Row::new(format!("DIMM {} Temp", DIMM_SLOTS[index]), "Thermal & Power", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || read_slot(index))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    })
}

fn peci_cooling_margin(raw: u32) -> Option<f64> {
    // §7.61: signed 8.8 PECI margin. The reset value precedes a reading.
    let value = u16::try_from(raw).ok()?;
    (value != 0x7f00).then(|| f64::from(value as i16) / 256.0)
}

fn package_thermal_rows(base: u64) -> [Row; 4] {
    let row = |name, bit, formula| Row::new(name, "Thermal & Power", sensors::SENSOR_TAB, "Right")
        .with_field(FieldRead::new(base + PACKAGE_THERMAL_STATUS, bit, 1))
        .with_formula(formula)
        .live();
    [
        row("CPU Thermal Throttling", 0, Formula::map(&[(0, "Inactive"), (1, "Active")])),
        row("CPU Throttle Event", 1, Formula::map(&[(0, "Clear"), (1, "Recorded")])),
        Row::new("CPU Thermal Headroom", "Thermal & Power", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                // §7.89: the valid digital reading is an offset from the fused trip point.
                let value = populated_register(base, PACKAGE_THERMAL_STATUS)?;
                (value & (1 << 31) != 0).then(|| format!("{} °C", (value >> 16) & 0x7f))
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
        Row::new("CPU Cooling Margin", "Thermal & Power", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                let margin = peci_cooling_margin(populated_register(base, CPU_COOLING_MARGIN)?)?;
                Some(format!("{margin:.1} °C"))
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
    ]
}

fn package_thermal_event_rows(base: u64) -> [Row; 2] {
    // MCHBAR §7.89 interleaves each status flag with its sticky event bit.
    const EVENTS: &[(u32, &str)] = &[
        (0, "Thermal monitor"),
        (2, "PROCHOT"),
        (4, "Out of specification"),
        (6, "Threshold 1"),
        (8, "Threshold 2"),
        (10, "Power limitation"),
    ];
    [
        ("Active Package Thermal Flags", 0),
        ("Recorded Package Thermal Events", 1),
    ].map(|(name, shift)| {
        Row::new(name, "CPU Thermal Events", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                let flags = populated_register(base, PACKAGE_THERMAL_STATUS)? >> shift;
                Some(limit_reason_text(flags, EVENTS))
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    })
}

fn package_thermal_policy_rows(base: u64) -> [Row; 4] {
    // MCHBAR §7.45 carries its own interrupt configuration. Report the
    // programmed offsets separately from the flags in the status register.
    const INTERRUPTS: &[(u32, &str)] = &[
        (0, "High temperature"),
        (1, "Low temperature"),
        (2, "PROCHOT"),
        (4, "Out of specification"),
        (15, "Threshold 1"),
        (23, "Threshold 2"),
        (24, "Power limitation"),
    ];
    let row = |name, format: fn(u32, u64) -> Option<String>| {
        Row::new(name, "CPU Thermal Policy (MMIO)", "System Info", "Left")
            .with_lazy(move || format(populated_register(base, PACKAGE_THERMAL_INTERRUPT)?, base))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    };
    [
        row("Enabled Package Thermal Interrupts", |raw, _| Some(limit_reason_text(raw, INTERRUPTS))),
        row("Package Thermal Threshold 1 Offset", |raw, _| Some(format!("{} °C below TjMax", (raw >> 8) & 0x7f))),
        row("Package Thermal Threshold 2 Offset", |raw, _| Some(format!("{} °C below TjMax", (raw >> 16) & 0x7f))),
        row("Package Temperature Averaging Window", |raw, base| {
            if raw >> 25 == 0 {
                return Some("Disabled".into());
            }
            let seconds = rapl_averaging_seconds(raw >> 8, read_units_at(base)?.time);
            Some(format!("{:.3} ms", seconds * 1000.0))
        }),
    ]
}

fn rapl_averaging_seconds(raw: u32, time_unit: f64) -> f64 {
    let x = f64::from((raw >> 22) & 3);
    let y = (raw >> 17) & 0x1f;
    (1.0 + x / 4.0) * f64::from(1u32 << y) * time_unit
}

fn package_power_rows(base: u64) -> [Row; 5] {
    fn watts(raw: u32, units: RaplUnits) -> f64 {
        f64::from(raw & 0x7fff) * units.power
    }

    let row = |name, offset, format: fn(u32, RaplUnits) -> Option<String>| {
        Row::new(name, "Package Power Limits", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                let raw = populated_register(base, offset)?;
                format(raw, read_units_at(base)?)
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    };
    // These controls belong to the MMIO register. The MSR interface can have
    // different limits on the same CPU, so label each setting explicitly.
    [
        row("CPU Rated TDP", PACKAGE_POWER_SKU, |raw, units| {
            (raw & 0x7fff != 0).then(|| format!("{} W", watts(raw, units)))
        }),
        row("Package PL1 (MMIO)", PACKAGE_POWER_LIMIT_1, |raw, units| {
            Some(if raw & POWER_LIMIT_ENABLE == 0 {
                "Disabled".to_owned()
            } else {
                let clamp = if raw & (1 << 16) != 0 { " (clamp enabled)" } else { "" };
                format!("{} W{clamp}", watts(raw, units))
            })
        }),
        row("PL1 Averaging Window (MMIO)", PACKAGE_POWER_LIMIT_1, |raw, units| {
            (raw & POWER_LIMIT_ENABLE != 0)
                .then(|| format!("{:.3} s", rapl_averaging_seconds(raw, units.time)))
        }),
        row("Package PL2 (MMIO)", PACKAGE_POWER_LIMIT_2, |raw, units| {
            Some(if raw & POWER_LIMIT_ENABLE == 0 {
                "Disabled".to_owned()
            } else {
                format!("{} W", watts(raw, units))
            })
        }),
        row("Package Power Limit Lock (MMIO)", PACKAGE_POWER_LIMIT_2, |raw, _| {
            Some(if raw & (1 << 31) != 0 { "Locked" } else { "Unlocked" }.to_owned())
        }),
    ]
}

fn dram_rapl_limit_rows(base: u64) -> [Row; 6] {
    // Intel desktop Core datasheet 332377, §§5.2.34–5.2.36. The memory
    // domain has fixed units and accumulates energy across all channels.
    const POWER_UNIT: f64 = 0.125;
    const TIME_UNIT: f64 = 1.0 / 1024.0;

    let row = |name, offset, format: fn(u32) -> Option<String>| {
        Row::new(name, "DRAM Power Limits", sensors::SENSOR_TAB, "Right")
            .with_extra("main_window_live", Extra::Bool(true))
            .with_lazy(move || {
                // A blank energy register can indicate an absent DRAM domain.
                populated_register(base, DRAM_ENERGY_STATUS).filter(|&raw| raw != 0)?;
                format(populated_register(base, offset)?)
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    };
    let limit = |raw| Some(if raw & POWER_LIMIT_ENABLE != 0 {
        format!("{} W", f64::from(raw & 0x7fff) * POWER_UNIT)
    } else {
        "Disabled".to_owned()
    });
    let window = |raw| (raw & POWER_LIMIT_ENABLE != 0)
        .then(|| format!("{:.3} s", rapl_averaging_seconds(raw, TIME_UNIT)));
    [
        row("DRAM PL1 (MMIO)", DRAM_POWER_LIMIT_1, limit),
        row("DRAM PL1 Averaging Window (MMIO)", DRAM_POWER_LIMIT_1, window),
        row("DRAM PL2 (MMIO)", DRAM_POWER_LIMIT_2, limit),
        row("DRAM PL2 Averaging Window (MMIO)", DRAM_POWER_LIMIT_2, window),
        row("DRAM Power Limit Lock (MMIO)", DRAM_POWER_LIMIT_2, |raw| {
            Some(if raw & (1 << 31) != 0 { "Locked" } else { "Unlocked" }.to_owned())
        }),
        row("DRAM Power-limited Time", DRAM_RAPL_PERFORMANCE, |raw| {
            Some(format!("{:.3} s", f64::from(raw) * TIME_UNIT))
        }),
    ]
}

fn limit_reason_text(flags: u32, names: &[(u32, &str)]) -> String {
    let reasons: Vec<_> = names.iter()
        .filter_map(|&(bit, label)| (flags & (1u32 << bit) != 0).then_some(label))
        .collect();
    if reasons.is_empty() { "None".into() } else { reasons.join(", ") }
}

fn frequency_limit_rows(base: u64) -> [Row; 3] {
    // §7.71: status flags are in the low word and their sticky logs are in the high word.
    const REASONS: &[(u32, &str)] = &[
        (0, "PROCHOT"), (1, "Thermal"), (4, "Residency"), (5, "Average thermal limit"),
        (6, "VR thermal"), (7, "VR current"), (8, "Other"), (10, "PL1"), (11, "PL2/PL3"),
        (12, "Max turbo"), (13, "Multi-core turbo"),
    ];
    let reasons = |name, shift: u32| {
        Row::new(name, "CPU Frequency Limits", sensors::SENSOR_TAB, "Left")
            .with_lazy(move || {
                let flags = populated_register(base, IA_PERFORMANCE_LIMIT)? >> shift;
                Some(limit_reason_text(flags, REASONS))
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    };
    [
        reasons("Active CPU Limit Reasons", 0),
        reasons("Recorded CPU Limit Reasons", 16),
        Row::new("Package Power-limited Time", "CPU Frequency Limits", sensors::SENSOR_TAB, "Left")
            .with_lazy(move || {
                // §7.70: each count is a 1/1024-second interval affected by RAPL.
                let count = populated_register(base, PACKAGE_RAPL_PERFORMANCE)?;
                Some(format!("{:.3} s", f64::from(count) / 1024.0))
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
    ]
}

fn firmware_handoff_rows(base: u64) -> [Row; 4] {
    // Intel 335196 §7.82. Bit 3 permits gating if all PEG functions are disabled.
    let row = |name, bit, formula| Row::new(name, "Firmware Handoff", "System Info", "Left")
        .with_field(FieldRead::new(base + BIOS_RESET_COMPLETION, bit, 1))
        .with_formula(formula)
        .live();
    [
        row("BIOS Power Management Setup", 0, Formula::map(&[(0, "Pending"), (1, "Complete")])),
        row("PCIe Enumeration", 1, Formula::map(&[(0, "In progress"), (1, "Complete")])),
        row("Unused PEG Power Gating Policy", 3, on_off()),
        Row::new("Memory Reference Code Version", "Firmware Handoff", "System Info", "Left")
            .with_lazy(move || mrc_revision(base))
            .with_extra("hide_when_blank", Extra::Bool(true)),
    ]
}

fn integrated_graphics_device(read_config: impl Fn(u32) -> Option<u32>) -> Option<(u16, u8)> {
    let identity = read_config(0)?;
    let device = (identity >> 16) as u16;
    let class = read_config(8)?;
    (identity & 0xffff == 0x8086 && !matches!(device, 0 | u16::MAX) && class >> 24 == 3)
        .then_some((device, class as u8))
}

fn integrated_model(device: u16) -> &'static str {
    match device {
        0x1902 => "Intel HD Graphics 510",
        0x1912 => "Intel HD Graphics 530",
        0x5902 => "Intel HD Graphics 610",
        0x5912 => "Intel HD Graphics 630",
        _ => "Intel Processor Graphics",
    }
}

fn integrated_graphics_rows(base: u64, deven: Option<u32>, device: Option<(u16, u8)>) -> Vec<Row> {
    // Intel 332688/335196 §3.14 and §§7.72–7.74, 7.78–7.80.
    let info = |name| Row::new(format!("iGPU {name}"), INTEGRATED_GRAPHICS, "System Info", "Right")
        .with_display_name(name);
    let Some((device, revision)) = device else {
        let state = match deven.filter(|&raw| raw != ALL_ONES_DWORD) {
            Some(raw) if raw & INTEGRATED_GRAPHICS_ENABLE == 0 => "Disabled in PCI configuration",
            _ => "Unavailable",
        };
        return vec![info("State").with_value(state)];
    };

    let model = integrated_model(device);
    let mut rows = vec![
        info("State").with_value("Enabled"),
        info("Model").with_value(model),
        info("PCI Address").with_value("00:02.0"),
        info("Device ID").with_value(format!("8086:{device:04X} (rev {revision:02X})")),
    ];
    if let Some(raw) = populated_register(base, 0x5998) {
        let [max, nominal, min, reserved] = raw.to_le_bytes();
        if reserved == 0 && min != 0 && min <= nominal && nominal <= max {
            for (name, ratio) in [("Minimum Frequency (RPn)", min), ("Nominal Frequency (RP1)", nominal), ("Maximum Frequency (RP0)", max)] {
                rows.push(info(name).with_value(format!("{} MHz", u32::from(ratio) * 50)));
            }
        }
    }

    let sensor = |name| Row::new(format!("iGPU {name}"), INTEGRATED_GRAPHICS, sensors::SENSOR_TAB, "Right")
        .with_display_name(name).with_extra("hide_when_blank", Extra::Bool(true)).live();
    // The imaging clock uses a 25 MHz reference, separate from GT slice
    // clocks and the 100 MHz reference for the system agent and ring.
    rows.extend([
        sensor("Imaging Clock (ICLK)").with_lazy(move || sa_clock_text(base, 16, 25)),
        sensor("P-state VID").with_lazy(move || {
            let raw = populated_register(base, 0x5948)?;
            (raw >> 26 == 0 && raw >> 8 != 0).then(|| format!("0x{:02X}", raw & 0xff))
        }),
        sensor("RP0 Limit Code").with_lazy(move || {
            let raw = populated_register(base, 0x5994)?;
            if raw >> 8 != 0 {
                return None;
            }
            Some(if raw == 0xff { "Default (0xFF)".into() } else { format!("0x{raw:02X}") })
        }),
    ]);
    for (name, shift) in [("Render Clock", 17), ("Unslice Clock", 8)] {
        rows.push(sensor(name).with_lazy(move || {
            let raw = populated_register(base, 0x5948)?;
            let ratio = (raw >> shift) & 0x1ff;
            (raw >> 26 == 0).then(|| format!("{:.1} MHz", f64::from(ratio) * (50.0 / 3.0)))
        }));
    }
    rows.push(sensor("Temperature").with_lazy(move || {
        let degrees = populated_register(base, 0x5980)?;
        (1..=125).contains(&degrees).then(|| format!("{degrees} °C"))
    }));

    const GT_LIMIT_REASONS: &[(u32, &str)] = &[
        (0, "PROCHOT"), (1, "Thermal"), (5, "Average thermal limit"), (6, "VR thermal alert"),
        (7, "VR current"), (8, "Other electrical limit"), (10, "PL1"), (11, "PL2/PL3"), (12, "Below target clock"),
    ];
    for (name, shift) in [("Active Frequency Limits", 0), ("Recorded Frequency Limits", 16)] {
        rows.push(sensor(name).with_lazy(move || {
            let flags = populated_register(base, 0x5900)? >> shift;
            Some(limit_reason_text(flags, GT_LIMIT_REASONS))
        }));
    }
    rows
}

fn dram_counter_rate(previous: u32, current: u32, elapsed: Duration) -> Option<f64> {
    // Start a fresh interval after resuming telemetry. A stale traffic sample
    // can straddle several wraps at DDR4 speeds.
    if !(Duration::from_millis(100)..=Duration::from_secs(3)).contains(&elapsed) {
        return None;
    }
    Some(f64::from(current.wrapping_sub(previous)) / elapsed.as_secs_f64())
}

// Intel 335196 §§7.37–7.41. Read and write CAS each transfer 64 bytes.
// The next three counters measure requests from IA, I/O and GT.
// Intel 615212 §8.45 documents the separate command counter at 0x5058.
// Sample DRAM energy with CAS counts so power and traffic cover the same
// interval, including when Advanced and Telemetry poll in quick succession.
const DRAM_TRAFFIC_REGISTERS: [u64; 7] = [0x5050, 0x5054, 0x5044, 0x5048, 0x5040, 0x5058, DRAM_ENERGY_STATUS];
const COMMAND_COUNTER_INDEX: usize = 5;
const ENERGY_COUNTER_INDEX: usize = 6;
type DramRates = [Option<f64>; DRAM_TRAFFIC_REGISTERS.len()];
const GB_PER_CAS: f64 = 64.0 / 1e9;
const MILLION_REQUESTS: f64 = 1.0 / 1e6;
const TRAFFIC_SAMPLE_MIN: Duration = Duration::from_millis(100);

#[derive(Default)]
struct DramTraffic {
    previous: Option<(Instant, [Option<u32>; DRAM_TRAFFIC_REGISTERS.len()])>,
    rates: DramRates,
    clock: Option<MemoryClock>,
    unchanged: bool,
}

impl DramTraffic {
    fn sample(
        &mut self, now: Instant, base: u64, source: Option<MemoryClock>,
    ) {
        if self.previous.is_some_and(|(then, _)| now.saturating_duration_since(then) < TRAFFIC_SAMPLE_MIN) {
            return;
        }
        // Sample the same source selected for the timing snapshot. Never
        // substitute a firmware speed for an unreadable live register.
        let clock = match source {
            Some(MemoryClock::Smbios(_)) => source,
            _ => current_controller_clock(base, source),
        };
        self.unchanged = clock.is_some() && self.clock == clock;
        self.clock = clock;
        let current = DRAM_TRAFFIC_REGISTERS.map(|offset| populated_register(base, offset));
        self.rates = match self.previous.replace((now, current)) {
            Some((then, previous)) => {
                let elapsed = now.duration_since(then);
                std::array::from_fn(|index| {
                    let prior = previous[index]?;
                    let current = current[index]?;
                    // A command or energy register stuck at zero may be absent.
                    if matches!(index, COMMAND_COUNTER_INDEX | ENERGY_COUNTER_INDEX) && prior == 0 && current == 0 {
                        return None;
                    }
                    dram_counter_rate(prior, current, elapsed)
                })
            }
            None => [None; DRAM_TRAFFIC_REGISTERS.len()],
        };
    }
}

// Compare only counters from the same family and sample. An idle interval
// has no share, and an unavailable source cannot be treated as zero traffic.
fn traffic_share<const N: usize>(counts: [Option<f64>; N], index: usize) -> Option<f64> {
    let total = counts.into_iter().sum::<Option<f64>>()?;
    if total <= 0.0 { return None }
    Some(counts[index]? * 100.0 / total)
}

fn dram_watts(rates: DramRates) -> Option<f64> {
    // Intel 332377 §§5.2.34–5.2.36, fixed DRAM energy unit.
    validate_power(rates[ENERGY_COUNTER_INDEX]? / 16_384.0)
}

fn dram_gbps(rates: DramRates) -> Option<f64> {
    Some((rates[0]? + rates[1]?) * GB_PER_CAS)
}

fn dram_traffic_rows(
    base: u64,
    clock: Option<MemoryClock>,
    layout: Option<MemoryLayout>,
    now: impl Fn() -> Instant + Clone + Send + Sync + 'static,
) -> Vec<Row> {
    let sample = Arc::new(Mutex::new(DramTraffic::default()));
    // A DDR4 channel carries 8 payload bytes per transfer. For Flex Mode,
    // the combined peak applies to the part of memory served by both channels.
    let channels = layout.map_or(0, |l| l.capacity.into_iter().filter(|&gb| gb != 0).count());
    let scale = channels as f64 * 8.0 / 1000.0;
    let row = |name, group, unit, get: fn(DramRates, &DramTraffic) -> Option<f64>| {
        let sample = Arc::clone(&sample);
        let now = now.clone();
        let column = if group == "Thermal & Power" { "Right" } else { "Left" };
        Row::new(name, group, sensors::SENSOR_TAB, column)
            .with_lazy(move || {
                let mut sample = sample.lock().ok()?;
                sample.sample(now(), base, clock);
                get(sample.rates, &sample).map(|value| format!("{value:.2} {unit}"))
            })
            .live()
    };
    let bandwidth = "Memory Bandwidth";
    let requests = "Memory Requests";
    let mut rows = vec![
        row("DRAM Read Bandwidth", bandwidth, "GB/s", |r, _| Some(r[0]? * GB_PER_CAS)),
        row("DRAM Write Bandwidth", bandwidth, "GB/s", |r, _| Some(r[1]? * GB_PER_CAS)),
        row("DRAM Total Bandwidth", bandwidth, "GB/s", |r, _| dram_gbps(r)),
        row("DRAM Read Share", bandwidth, "%", |r, _| traffic_share([r[0], r[1]], 0)),
        row("DRAM Write Share", bandwidth, "%", |r, _| traffic_share([r[0], r[1]], 1)),
        row("DRAM Read CAS Rate", bandwidth, "MCAS/s", |r, _| Some(r[0]? / 1e6)),
        row("DRAM Write CAS Rate", bandwidth, "MCAS/s", |r, _| Some(r[1]? / 1e6)),
        row("DRAM Energy per Byte", bandwidth, "pJ/B", |r, _| {
            let watts = dram_watts(r)?;
            let gbps = dram_gbps(r)?;
            (watts > 0.0 && gbps > 0.0).then(|| 1000.0 * watts / gbps)
        }).with_extra("hide_when_blank", Extra::Bool(true))
          .with_extra("advanced_details", Extra::Str(
              "DRAM RAPL energy divided by read and write bytes over one sample. Includes background power across all channels. Low traffic can raise this ratio.".into())),
        row("DRAM Power (RAPL)", "Thermal & Power", "W", |r, _| dram_watts(r))
            .with_extra("hide_when_blank", Extra::Bool(true)),
    ];
    if channels > 0 && let Some(source) = clock {
        let basis = match source {
            MemoryClock::SystemAgent(_) => "System Agent",
            MemoryClock::Mrc(_) => "MRC latch",
            MemoryClock::Smbios(_) => "SMBIOS estimate",
        };
        rows.push(row("DRAM Bandwidth Basis", bandwidth, "MT/s", |_, s| Some(s.clock?.mts()))
            .with_display_name(format!("DDR Rate ({basis})")));
        #[derive(Clone, Copy)]
        enum Metric { Peak, Total, Read, Write }
        for (name, metric) in [
            ("Theoretical DRAM Bandwidth", Metric::Peak),
            ("DRAM Bandwidth Utilization", Metric::Total),
            ("Read Bandwidth Utilization", Metric::Read),
            ("Write Bandwidth Utilization", Metric::Write),
        ] {
            let sample = Arc::clone(&sample);
            let now = now.clone();
            rows.push(Row::new(name, bandwidth, sensors::SENSOR_TAB, "Left")
                .with_lazy(move || {
                    let mut sample = sample.lock().ok()?;
                    sample.sample(now(), base, clock);
                    let peak = sample.clock?.mts() * scale;
                    if peak <= 0.0 { return None; }
                    let traffic = match metric {
                        Metric::Peak => return Some(format!("{peak:.2} GB/s")),
                        _ if !sample.unchanged => return None,
                        Metric::Read => sample.rates[0]? * GB_PER_CAS,
                        Metric::Write => sample.rates[1]? * GB_PER_CAS,
                        Metric::Total => dram_gbps(sample.rates)?,
                    };
                    Some(format!("{:.2} %", traffic * 100.0 / peak))
                })
                .with_extra("advanced_details", Extra::Str(format!(
                    "{basis} DDR rate × {channels} channel(s) × 8 bytes per transfer. Flex Mode peak applies to the interleaved region. Utilization requires matching rates at both sample boundaries.")))
                .live());
        }
    }
    rows.extend([
        row("CPU DRAM Requests", requests, "Mreq/s", |r, _| Some(r[2]? * MILLION_REQUESTS)),
        row("I/O DRAM Requests", requests, "Mreq/s", |r, _| Some(r[3]? * MILLION_REQUESTS)),
        row("iGPU DRAM Requests", requests, "Mreq/s", |r, _| Some(r[4]? * MILLION_REQUESTS)),
        row("Total DRAM Requests", requests, "Mreq/s", |r, _| Some((r[2]? + r[3]? + r[4]?) * MILLION_REQUESTS)),
        row("CPU Request Share", requests, "%", |r, _| traffic_share([r[2], r[3], r[4]], 0)),
        row("I/O Request Share", requests, "%", |r, _| traffic_share([r[2], r[3], r[4]], 1)),
        row("iGPU Request Share", requests, "%", |r, _| traffic_share([r[2], r[3], r[4]], 2)),
        row("Memory Controller Command Rate", requests, "Mcmd/s", |r, _| {
            Some(r[COMMAND_COUNTER_INDEX]? * MILLION_REQUESTS)
        }).with_extra("hide_when_blank", Extra::Bool(true)),
    ]);
    rows
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
enum ActivityScale {
    ActiveCores,
    Percent,
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
enum ActivityClock {
    Tsc,
    Crystal,
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
struct ActivitySample {
    time: Instant,
    tsc: u64,
    count: u64,
}

#[cfg(target_arch = "x86_64")]
fn activity_counter(base: u64, offset: u64) -> Option<u64> {
    // A low dword can wrap between the driver's separate reads.
    for _ in 0..2 {
        let high = read_dword(base + offset + 4)?;
        let low = read_dword(base + offset)?;
        if read_dword(base + offset + 4)? == high {
            let count = (u64::from(high) << 32) | u64::from(low);
            return (count != u64::MAX).then_some(count);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
fn activity_text(
    previous: ActivitySample, current: ActivitySample, clock: ActivityClock, scale: ActivityScale,
) -> Option<String> {
    let elapsed = current.time.checked_duration_since(previous.time)?;
    let count = current.count.checked_sub(previous.count)? as f64;
    let reference = match clock {
        ActivityClock::Tsc => current.tsc.checked_sub(previous.tsc)? as f64,
        ActivityClock::Crystal => elapsed.as_secs_f64() * f64::from(CRYSTAL_HZ),
    };
    if reference == 0.0 {
        return None;
    }
    let ratio = count / reference;
    match scale {
        // Desktop Skylake and Kaby Lake hosts covered here have up to four
        // physical cores. Permit a little sampling skew at the upper limit.
        ActivityScale::ActiveCores if ratio <= 4.04 => Some(format!("{:.2} cores", ratio.min(4.0))),
        ActivityScale::Percent if ratio <= 1.01 => {
            Some(format!("{:.1} %", ratio.min(1.0) * 100.0))
        }
        _ => None,
    }
}

#[cfg(target_arch = "x86_64")]
fn cpu_activity_rows(base: u64, integrated_graphics: bool) -> Vec<Row> {
    use std::arch::x86_64::{__cpuid, _rdtsc};

    // The Kaby Lake desktop PCU counted at 23.995 MHz with one, two and
    // four cores busy on the STRIX Z270E. The public Skylake documentation
    // specifies the TSC. Render/media counters specify 24 MHz on both hosts.
    let package_clock = if pci_config_dword(0, 0, 0, 0).is_some_and(|id| KABY_LAKE_HOSTS.contains(&id)) {
        ActivityClock::Crystal
    } else {
        if __cpuid(0x8000_0000).eax < 0x8000_0007 || __cpuid(0x8000_0007).edx & (1 << 8) == 0 {
            return Vec::new();
        }
        ActivityClock::Tsc
    };
    let row = |name, category, offset, clock, scale| {
        let sample = Mutex::new(None::<ActivitySample>);
        let tsc = move || match clock {
            // SAFETY: the TSC path is enabled only for hosts with invariant TSC.
            ActivityClock::Tsc => unsafe { _rdtsc() },
            ActivityClock::Crystal => 0,
        };
        Row::new(name, category, sensors::SENSOR_TAB, "Left")
            .with_lazy(move || {
                let mut sample = sample.lock().ok()?;
                let now = Instant::now();
                if sample.is_some_and(|previous| now.duration_since(previous.time) < Duration::from_millis(100)) {
                    return None;
                }
                let before = tsc();
                let count = activity_counter(base, offset);
                let after = tsc();
                let current = count.zip(after.checked_sub(before)).map(|(count, span)| ActivitySample {
                    time: now,
                    tsc: before + span / 2,
                    count,
                });
                let previous = std::mem::replace(&mut *sample, current)?;
                activity_text(previous, current?, clock, scale)
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    };
    // Intel desktop MCHBAR §7.46–7.51. The first counter integrates the
    // number of active cores and the second counts when at least one is in C0.
    let mut rows = vec![
        row("Average Active CPU Cores", "CPU Activity", 0x5828, package_clock, ActivityScale::ActiveCores),
        row("CPU Any Core Active", "CPU Activity", 0x5830, package_clock, ActivityScale::Percent),
    ];
    if integrated_graphics {
        rows.extend([
            row("iGPU Active", INTEGRATED_GRAPHICS, 0x5838, package_clock, ActivityScale::Percent),
            row("CPU and iGPU Active Together", INTEGRATED_GRAPHICS, 0x5840, package_clock, ActivityScale::Percent),
            row("iGPU Render Active", INTEGRATED_GRAPHICS, 0x5848, ActivityClock::Crystal, ActivityScale::Percent),
            row("iGPU Media Active", INTEGRATED_GRAPHICS, 0x5858, ActivityClock::Crystal, ActivityScale::Percent),
        ]);
    }
    rows
}

fn imc_clock_comparisons(base: u64, clock: Option<MemoryClock>, configured: Option<u32>) -> Vec<Row> {
    let row = |name| Row::new(name, "Memory Clock Setup", "IMC", "Left");
    let mut rows = Vec::new();
    if let Some(source) = clock {
        let label = match source {
            MemoryClock::SystemAgent(_) => "System Agent",
            MemoryClock::Mrc(_) => "MRC latch",
            MemoryClock::Smbios(_) => "SMBIOS estimate",
        };
        rows.push(row("Timing Snapshot Source").with_value(format!("{label} · {:.0} MT/s", source.mts())));
    }
    if let Some(rate) = configured {
        rows.push(row("Firmware Configured DDR Rate").with_value(format!("{rate} MT/s")));
        for (name, register) in [("Controller vs Configured", SA_PERFORMANCE_STATUS), ("MRC vs Configured", MC_BIOS_DATA)] {
            rows.push(row(name).with_lazy(move || {
                let raw = populated_register(base, register)?;
                let current = if register == SA_PERFORMANCE_STATUS {
                    Qclk::from_status(raw)?.mhz()
                } else {
                    legacy_mrc_clock(raw)?.mts()
                };
                let delta = current - f64::from(rate);
                let state = if delta.abs() <= 1.0 { "Match" } else { "Differs" };
                Some(format!("{delta:+.1} MT/s ({state})"))
            }).with_extra("advanced_details", Extra::Str(
                "Nominal rate minus the configured speed reported by all populated DIMMs. A difference up to 1 MT/s allows for firmware rounding.".into()
            )).live());
        }
    }
    rows
}

fn imc_clock_rows(base: u64) -> [Row; 4] {
    let row = |name| Row::new(name, "Memory Clock Setup", "IMC", "Left")
        .with_extra("hide_when_blank", Extra::Bool(true)).live();
    // Keep the requested and latched multipliers independent of the SA
    // status. Never attribute a pending request to the running clock.
    let mrc = |name, register| row(name).with_lazy(move || {
        let raw = populated_register(base, register)?;
        let clock = legacy_mrc_clock(raw)?;
        Some(format!("{raw} × 133.33 ≈ {:.1} MHz", clock.mts() / 2.0))
    });
    let status = move || Qclk::from_status(populated_register(base, SA_PERFORMANCE_STATUS)?);
    [
        mrc("BIOS Requested MCLK", MC_BIOS_REQUEST),
        mrc("MRC Latched MCLK", MC_BIOS_DATA),
        row("Running MCLK").with_lazy(move || {
            let q = status()?;
            Some(format!("{} × {:.2} ≈ {:.1} MHz", q.dram_ratio(), q.reference_mhz(), q.mhz() / 2.0))
        }),
        row("Running QCLK").with_lazy(move || {
            let q = status()?;
            Some(format!("{} × {:.2} ≈ {:.1} MHz", q.ratio, q.reference_mhz(), q.mhz()))
        }),
    ]
}

fn controller_clock_sensors(base: u64) -> [Row; 8] {
    let sensor = |name, render: fn(Qclk) -> String| {
        Row::new(name, "Clocks", sensors::SENSOR_TAB, "Left")
            .with_lazy(move || Qclk::from_status(populated_register(base, SA_PERFORMANCE_STATUS)?).map(render))
            .live()
    };
    [
        sensor("Controller MCLK", |q| format!("{:.1} MHz", q.mhz() / 2.0)),
        sensor("Controller DDR Rate", |q| format!("{:.0} MT/s", q.mhz())),
        sensor("DRAM Reference Clock", |q| format!("{:.1} MHz", q.reference_mhz())),
        sensor("Controller QCLK Ratio", |q| format!("{} ×", q.ratio)),
        sensor("Controller DRAM Ratio", |q| format!("{} ×", q.dram_ratio())),
        sensor("Controller tCK", |q| format!("{:.3} ns", MemoryClock::SystemAgent(q).tck_ns())),
        sensor("Controller QCLK", |q| format!("{:.1} MHz", q.mhz())),
        sensor("QCLK Period", |q| format!("{:.3} ns", MemoryClock::SystemAgent(q).tck_ns() / 2.0)),
    ]
}

fn mrc_clock_sensors(base: u64) -> [Row; 5] {
    let sensor = |name| Row::new(name, "Memory Clock Setup", sensors::SENSOR_TAB, "Left")
        .with_extra("hide_when_blank", Extra::Bool(true)).live();
    let latched = move || legacy_mrc_clock(populated_register(base, MC_BIOS_DATA)?);
    [
        sensor("MRC MCLK").with_lazy(move || Some(format!("{:.1} MHz", latched()?.mts() / 2.0))),
        sensor("MRC DDR Rate").with_lazy(move || Some(format!("{:.0} MT/s", latched()?.mts()))),
        sensor("MRC DRAM Ratio").with_lazy(move || {
            let MemoryClock::Mrc(ratio) = latched()? else { return None };
            Some(format!("{ratio} ×"))
        }),
        sensor("MRC tCK").with_lazy(move || Some(format!("{:.3} ns", latched()?.tck_ns()))),
        sensor("Controller minus MRC").with_lazy(move || {
            let rate = latched()?.mts();
            let running = Qclk::from_status(populated_register(base, SA_PERFORMANCE_STATUS)?)?.mhz();
            Some(format!("{:+.1} MT/s", running - rate))
        }),
    ]
}

#[derive(Default)]
struct PackageSample {
    previous: Option<(Instant, RaplUnits, [Option<u32>; 2])>,
    watts: [Option<f64>; 2],
}

impl PackageSample {
    // A row refresh can request the domains in either order. Take one pair
    // and reuse it for the derived readings, including across counter wrap.
    fn sample(&mut self, base: u64, now: Instant) -> [Option<f64>; 2] {
        if self.previous.is_some_and(|(then, ..)| now.saturating_duration_since(then) < Duration::from_millis(100)) {
            return self.watts;
        }
        let Some(units) = read_units_at(base) else {
            *self = Self::default();
            return self.watts;
        };
        let current = [intel_rapl::PACKAGE_ENERGY, intel_rapl::CORE_ENERGY]
            .map(|offset| populated_register(base, offset));
        self.watts = [None; 2];
        if let Some((then, prior_units, prior)) = self.previous.replace((now, units, current)) {
            let elapsed = now.duration_since(then).as_secs_f64();
            if units == prior_units && elapsed <= intel_rapl::MAX_SAMPLE_AGE_S {
                self.watts = std::array::from_fn(|i| {
                    let (start, end) = (prior[i]?, current[i]?);
                    if start == 0 && end == 0 { return None }
                    validate_power(intel_rapl::energy_rate(start, end, elapsed, units.energy)?)
                });
            }
        }
        self.watts
    }
}

fn cpu_power_rows(base: u64, now: impl Fn() -> Instant + Clone + Send + Sync + 'static) -> [Row; 5] {
    type PowerFormatter = fn(Option<f64>, Option<f64>, u64, RaplUnits) -> Option<String>;
    let sample = Arc::new(Mutex::new(PackageSample::default()));
    let row = |name, render: PowerFormatter| {
        let sample = sample.clone();
        let now = now.clone();
        Row::new(name, "Thermal & Power", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                let mut sample = sample.lock().ok()?;
                let [package, cores] = sample.sample(base, now());
                render(package, cores, base, sample.previous?.1)
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    };
    [
        row("CPU Package Power", |p, _, _, _| Some(format!("{:.1} W", p?))),
        row("CPU Cores Power", |_, c, _, _| Some(format!("{:.1} W", c?))),
        row("Package Minus Cores", |p, c, _, _| {
            let rest = p? - c?;
            (rest >= 0.0).then(|| format!("{rest:.1} W"))
        }).with_extra("advanced_details", Extra::Str("RAPL package power less IA core power over the same interval. Includes all remaining package domains.".into())),
        row("Core Share of Package", |p, c, _, _| {
            let (p, c) = (p?, c?);
            (p > 0.0 && c <= p).then(|| format!("{:.1} %", 100.0 * c / p))
        }),
        row("Package Power / TDP", |p, _, base, units| {
            let p = p?;
            let tdp = f64::from(populated_register(base, PACKAGE_POWER_SKU)? & 0x7fff) * units.power;
            (tdp > 0.0).then(|| format!("{:.1} %", 100.0 * p / tdp))
        }).with_extra("advanced_details", Extra::Str("Package power relative to rated TDP. Can exceed 100% and does not indicate throttling.".into())),
    ]
}

fn controller_telemetry(base: u64, clock: Option<MemoryClock>, layout: Option<MemoryLayout>) -> Vec<Row> {
    let sa_clock = |name, shift| {
        Row::new(name, "Clocks", sensors::SENSOR_TAB, "Left")
            .with_lazy(move || sa_clock_text(base, shift, 100))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    };
    let temperature = |name, offset| {
        Row::new(name, "Thermal & Power", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                let value = populated_register(base, offset)? & 0xff;
                (1..=125).contains(&value).then(|| format!("{value} °C"))
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live()
    };
    let mut rows = vec![
        sa_clock("Ring Clock", 24),
        sa_clock("System Agent Clock", 8),
        temperature("CPU Package Temp", 0x5978),
        temperature("CPU Cores Temp", 0x597c),
    ];
    rows.extend(cpu_power_rows(base, Instant::now));
    rows.extend(dram_traffic_rows(base, clock, layout, Instant::now));
    // Telemetry shows the independent observations even when one of them
    // disagreed with firmware at startup. Missing registers stay blank.
    rows.extend(controller_clock_sensors(base).map(|r| r.with_extra("hide_when_blank", Extra::Bool(true))
        .with_extra("main_window_live", Extra::Bool(true))));
    rows.extend(mrc_clock_sensors(base));
    rows
}

fn configured_ddr_rate() -> Option<u32> {
    let modules = static_class("Win32_PhysicalMemory");
    let mut rates = modules
        .iter()
        .filter(|module| module.int("Capacity").unwrap_or(0) > 0)
        .map(|module| module.int("ConfiguredClockSpeed").filter(|&rate| rate > 0));
    let rate = rates.next()??;
    if !rates.all(|item| item == Some(rate)) {
        return None;
    }
    u32::try_from(rate).ok()
}

pub(crate) fn configured_dram_voltage() -> Option<String> {
    let mut millivolts: Vec<_> = read_modules(false).iter()
        .filter(|module| module.capacity_gb > 0)
        .filter_map(|module| module.voltages.configured_mv)
        .collect();
    if millivolts.is_empty() {
        return None;
    }
    millivolts.sort_unstable();
    millivolts.dedup();
    let values: Vec<_> = millivolts.into_iter().map(millivolts_text).collect();
    Some(values.join(" / "))
}

fn millivolts_text(millivolts: u16) -> String {
    format!("{:.3} V", f64::from(millivolts) / 1000.0)
}

// Use the same millivolt precision as the calibrated board sensor row.
pub(crate) fn dram_rail_mv(text: &str) -> Option<i64> {
    let volts = text.strip_suffix(" V")?.parse::<f64>().ok()?;
    (0.90..=2.10).contains(&volts).then(|| (volts * 1000.0).round() as i64)
}

fn common_dram_mv(modules: &[DimmModule]) -> Option<u16> {
    let mut targets = modules.iter().filter(|m| m.capacity_gb > 0).map(|m| m.voltages.configured_mv);
    let target = targets.next()??;
    (target != 0 && targets.all(|other| other == Some(target))).then_some(target)
}

fn live_dram_delta(sensors: &[Row], modules: &[DimmModule]) -> Option<Row> {
    let target = common_dram_mv(modules)?;
    let rail = sensors.iter().find(|r| r.tab == sensors::SENSOR_TAB && r.category == "Voltages" && r.name == "DRAM")?.value.clone()?;
    Some(Row::new("Shared DRAM vs Configured", "Voltages", sensors::SENSOR_TAB, "Left")
        .with_extra("dram_target_mv", Extra::Int(i64::from(target)))
        .with_lazy(move || {
            let delta = dram_rail_mv(&rail.resolve(EM_DASH))? - i64::from(target);
            Some(format!("{delta:+} mV"))
        })
        .with_extra("hide_when_blank", Extra::Bool(true))
        .live())
}

fn board_rail_mv(text: &str) -> Option<i64> {
    let v = text.strip_suffix(" V")?.parse::<f64>().ok()?;
    (v > 0.0 && v < 100.0).then(|| (v * 1000.0).round() as i64)
}

#[derive(Clone, Copy, Default)]
struct RailHistory {
    low: i64,
    high: i64,
    total: i64,
    count: i64,
}

impl RailHistory {
    fn record(&mut self, mv: i64) {
        self.low = if self.count == 0 { mv } else { self.low.min(mv) };
        self.high = self.high.max(mv);
        self.total += mv;
        self.count += 1;
    }

    fn summary(self) -> Option<String> {
        if self.count == 0 { return None }
        let mean = (self.total + self.count / 2) / self.count;
        Some(format!("{} / {mean} / {} mV ({})", self.low, self.high, self.count))
    }
}

struct RailSamples {
    sequence: u64,
    latest: Vec<String>,
    history: Vec<RailHistory>,
}

fn voltage_rows(sensors: &[Row], modules: &[DimmModule]) -> Vec<Row> {
    let measured: Vec<_> = sensors.iter()
        .filter(|row| row.tab == sensors::SENSOR_TAB && matches!(row.category.as_str(), "Voltages" | sensors::Z270_ADC_CATEGORY))
        .filter(|row| row.value.is_some())
        .collect();
    let dram_index = measured.iter().position(|r| r.category == "Voltages" && r.label() == "DRAM");
    // Read calibrated rails once per request. The board ADC inputs and the
    // Summary/SPD baseline remain the original startup snapshot.
    let inputs: Vec<_> = measured.iter().map(|r| (r.category == "Voltages", r.value.clone().unwrap())).collect();
    let readings = OnceLock::new();
    let rails = Arc::new(inputs);
    let startup = rails.clone();
    let read = Arc::new(move |index: usize| {
        let samples = readings.get_or_init(|| startup.iter().map(|(_, value)| value.resolve(EM_DASH)).collect::<Vec<_>>());
        samples[index].clone()
    });
    let comparison = Arc::new(Mutex::new(RailSamples {
        sequence: 0, latest: Vec::new(), history: vec![RailHistory::default(); measured.len()],
    }));
    let sample = comparison.clone();
    let baseline = read.clone();
    let refresh: crate::row::ActionFn = Arc::new(move || {
        // The background reader can request a refresh before any snapshot cell resolves.
        if !rails.is_empty() { baseline(0); }
        let values: Vec<_> = rails.iter().map(|(rail, value)| {
            if *rail { value.resolve(EM_DASH) } else { String::new() }
        }).collect();
        let mut sample = sample.lock().unwrap_or_else(|e| e.into_inner());
        for (history, value) in sample.history.iter_mut().zip(&values) {
            if let Some(mv) = board_rail_mv(value) { history.record(mv) }
        }
        sample.sequence += 1;
        sample.latest = values;
    });
    let refreshable = |mut row: Row| {
        row.refresh = Some(refresh.clone());
        row.with_extra("show_on_summary", Extra::Bool(false))
    };
    let mut rows = Vec::new();
    if !measured.is_empty() {
        rows.push(Row::new("Reading mode", "Snapshot", "Voltages", "Left").with_value("Startup snapshot"));
    }
    let mut comparisons = Vec::new();
    if measured.iter().any(|r| r.category == "Voltages") {
        let sample = comparison.clone();
        comparisons.push(refreshable(Row::new("Board rail sample", "Rail sample vs startup", "Voltages", "Left")
            .with_lazy(move || {
                let sequence = sample.lock().unwrap_or_else(|e| e.into_inner()).sequence;
                Some(if sequence == 0 { "No sample yet".into() } else { format!("Sample #{sequence}") })
            })));
    }
    let mut history = Vec::new();
    for (index, sensor) in measured.into_iter().enumerate() {
        let name = sensor.label();
        let is_adc = sensor.category == sensors::Z270_ADC_CATEGORY;
        if !is_adc {
            let sample = comparison.clone();
            let mut stats = Row::new(format!("{name} sample history"), "Min / Mean / Max (valid samples)", "Voltages", "Right")
                .with_display_name(name)
                .with_lazy(move || sample.lock().unwrap_or_else(|e| e.into_inner()).history[index].summary());
            if let (Some(reg), Some(step)) = (sensor.extra_int("monitor_register"), sensor.extra_int("rail_step_mv")) {
                stats = stats.with_display_name(format!("{name} ({step} mV/step)"))
                    .with_extra("advanced_details", Extra::Str(format!(
                        "NCT6793D 0x{reg:03X}, {step} mV per count. Minimum, rounded mean and maximum of successful Voltages samples since launch. Startup and continuous Telemetry readings are excluded."
                    )));
            }
            history.push(refreshable(stats));
            let baseline = read.clone();
            let sample = comparison.clone();
            comparisons.push(refreshable(Row::new(format!("{name} vs startup"), "Rail sample vs startup", "Voltages", "Left")
                .with_display_name(name)
                .with_lazy(move || {
                    let start = baseline(index);
                    let latest = sample.lock().unwrap_or_else(|e| e.into_inner()).latest.get(index).cloned()?;
                    let now = board_rail_mv(&latest)?;
                    Some(match board_rail_mv(&start) {
                        Some(first) => format!("{latest} ({:+} mV)", now - first),
                        None => format!("{latest} (no baseline)"),
                    })
                })));
        }
        let read = read.clone();
        let (category, column) = if is_adc { (sensors::Z270_ADC_CATEGORY, "Right") } else { ("Measured board rails", "Left") };
        let primary = !is_adc && matches!(name, "Vcore" | "CPU VCCSA" | "Memory Controller Voltage" | "DRAM");
        rows.push(Row::new(format!("{name} snapshot"), category, "Voltages", column)
            .with_display_name(name)
            .with_lazy(move || Some(read(index)))
            .with_extra("show_on_summary", Extra::Bool(primary)));
    }
    rows.extend(comparisons);
    rows.extend(history);
    for (index, module) in modules.iter().filter(|module| module.capacity_gb > 0).enumerate() {
        let slot = module.slot.as_deref().filter(|slot| !slot.is_empty()).map(str::to_string)
            .unwrap_or_else(|| format!("Module {}", index + 1));
        let firmware = |label: &str| Row::new(format!("{slot} {label}"), format!("DIMM {slot} Firmware"), "Voltages", "Right")
            .with_extra("firmware_socket", Extra::Str(slot.clone()))
            .with_extra("show_on_summary", Extra::Bool(false));
        if let (Some(rail), Some(target)) = (dram_index, module.voltages.configured_mv.filter(|&mv| mv > 0)) {
            let read = read.clone();
            rows.push(firmware("Shared DRAM vs Configured")
                .with_display_name("Shared rail − configured")
                .with_lazy(move || {
                    let delta = dram_rail_mv(&read(rail))? - i64::from(target);
                    Some(format!("{delta:+} mV"))
                }));
            let sample = comparison.clone();
            rows.push(refreshable(firmware("Sampled DRAM vs Configured")
                .with_display_name("Sample − configured")
                .with_lazy(move || {
                    let latest = sample.lock().unwrap_or_else(|e| e.into_inner());
                    let delta = dram_rail_mv(latest.latest.get(rail)?)? - i64::from(target);
                    Some(format!("{delta:+} mV"))
                })));
        }
        for (label, voltage) in [
            ("Configured Voltage", module.voltages.configured_mv),
            ("Minimum Voltage", module.voltages.minimum_mv),
            ("Maximum Voltage", module.voltages.maximum_mv),
        ] {
            if let Some(millivolts) = voltage.filter(|&mv| mv > 0) {
                rows.push(firmware(&format!("Firmware {label}"))
                    .with_display_name(label)
                    .with_value(millivolts_text(millivolts)));
            }
        }
    }
    rows
}

fn slots_used(layout: Option<MemoryLayout>) -> Option<String> {
    if let Some(layout) = layout {
        let reported = static_class("Win32_PhysicalMemory").iter()
            .filter(|module| module.int("Capacity").is_some_and(|bytes| bytes > 0))
            .count();
        if reported != layout.populated_slots {
            return Some(format!("{} populated", layout.populated_slots));
        }
        // The array's declared capacity can come from a reference design.
        // Type 17 records include the actual empty sockets when firmware lists them.
        let arrays = static_class("Win32_PhysicalMemoryArray");
        if let [array] = arrays.as_slice()
            && let Some(total) = array.uint("EnumeratedMemoryDevices")
            && (reported as u64 + 1..=4).contains(&total)
        {
            return Some(format!("{reported} of {total}"));
        }
    }
    identity::get_slots_used()
}

fn pcie_error_flags(status: u32, flags: &[(u32, &str)], empty: &str) -> String {
    if status == 0 {
        return empty.into();
    }
    let known = flags.iter().fold(0, |mask, &(bit, _)| mask | (1 << bit));
    let mut set: Vec<_> = flags.iter()
        .filter_map(|&(bit, name)| (status & (1 << bit) != 0).then_some(name))
        .collect();
    let unknown = status & !known;
    let other;
    if unknown != 0 {
        other = format!("Other (0x{unknown:08X})");
        set.push(&other);
    }
    // A compact value retains the full mask when the names do not fit.
    let details = set.join(", ");
    if details.len() <= 58 { details } else { format!("{} flags (0x{status:08X})", status.count_ones()) }
}

fn root_aer_offset(root @ (bus, device, function): PciLocation, pci_id: u32) -> Option<u32> {
    pci_extended_capability(root, PCIE_AER_CAPABILITY).or_else(|| {
        // The STRIX Z270E publishes an AER header at the Intel PEG offset
        // outside its extended-capability chain. Check both the known CPU
        // port identity and the header before sampling the registers.
        if (bus, device) != (0, 1)
            || !matches!((function, pci_id), (0, 0x1901_8086) | (1, 0x1905_8086) | (2, 0x1909_8086))
        {
            return None;
        }
        let header = pci_config_dword(device, function, PEG_AER_OFFSET, bus)?;
        (header & 0x000f_ffff == 0x0001_0001).then_some(PEG_AER_OFFSET)
    })
}

fn pcie_error_reporting(control: u32) -> String {
    pcie_error_flags(control & 0xf, &[
        (0, "Correctable"), (1, "Non-fatal"), (2, "Fatal"), (3, "Unsupported request"),
    ], "Disabled")
}

fn pcie_prefetch_window(read: impl Fn(u32) -> Option<u32>) -> Option<String> {
    if read(0x04).filter(|&word| word != ALL_ONES_DWORD)? & 2 == 0 {
        return None;
    }
    // Type-1 bridge memory window. Each boundary has a type nibble,
    // 12 low address bits in MiB units, and optional upper dwords.
    let boundaries = read(0x24).filter(|&word| word != ALL_ONES_DWORD)?;
    let address_type = boundaries & 0xf;
    if address_type > 1 || (boundaries >> 16) & 0xf != address_type {
        return None;
    }
    let (upper_base, upper_limit) = if address_type == 1 {
        (read(0x28)?, read(0x2c)?)
    } else {
        (0, 0)
    };
    if upper_base == ALL_ONES_DWORD || upper_limit == ALL_ONES_DWORD {
        return None;
    }
    let base = (u64::from(upper_base) << 32) | (u64::from(boundaries & 0xfff0) << 16);
    let limit = (u64::from(upper_limit) << 32) | u64::from(boundaries & 0xfff0_0000);
    if base == 0 || limit < base {
        return None;
    }
    let region = if base >= FOUR_GIB {
        "above 4 GiB"
    } else if limit >= FOUR_GIB {
        "crosses 4 GiB"
    } else {
        "below 4 GiB"
    };
    Some(format!("{} MiB {region}", (limit - base) / MIB + 1))
}

fn pcie_feature_state(supported: bool, enabled: bool) -> Option<&'static str> {
    match (supported, enabled) {
        (true, true) => Some("Enabled"),
        (true, false) => Some("Disabled"),
        (false, false) => Some("Unsupported"),
        (false, true) => None,
    }
}

fn pcie_completion_timeout(capabilities: u32, control: u32) -> Option<&'static str> {
    if control & (1 << 4) != 0 {
        return (capabilities & (1 << 4) != 0).then_some("Disabled");
    }
    let (range, time) = match control & 0xf {
        0 => return Some("50 µs–50 ms (default)"),
        1 => (0, "50–100 µs"),
        2 => (0, "1–10 ms"),
        5 => (1, "16–55 ms"),
        6 => (1, "65–210 ms"),
        9 => (2, "260–900 ms"),
        10 => (2, "1–3.5 s"),
        13 => (3, "4–13 s"),
        14 => (3, "17–64 s"),
        _ => return None,
    };
    (capabilities & (1 << range) != 0).then_some(time)
}

fn pcie_ltr_latency(raw: u16) -> Option<String> {
    // LTR maximum latency capability registers, with a 10-bit mantissa
    // and 3-bit scale. The top three bits are reserved in this structure.
    let scale = (raw >> 10) & 7;
    (raw & 0xe000 == 0 && scale <= 5)
        .then(|| format!("{} ns", u64::from(raw & 0x3ff) << (5 * scale)))
}

fn pcie_config_register((bus, device, function): PciLocation, offset: u32) -> Option<u32> {
    pci_config_dword(device, function, offset, bus).filter(|&word| word != ALL_ONES_DWORD)
}

fn pcie_extended_last_register(location: PciLocation, start: u32, id: u32, max_version: u32) -> Option<u32> {
    let header = pcie_config_register(location, start)?;
    let next = header >> 20;
    if header & 0xffff != id
        || !(1..=max_version).contains(&((header >> 16) & 0xf))
        || next == start
        || (next != 0 && (next < 0x100 || next & 3 != 0))
    {
        return None;
    }
    Some(if next > start { next - 4 } else { 0xffc })
}

fn pcie_extended_block(location: PciLocation, id: u32) -> Option<(u32, u32)> {
    let start = pci_extended_capability(location, id)?;
    Some((start, pcie_extended_last_register(location, start, id, 1)?))
}

fn pcie_slot_limit(value: u32, scale: u32) -> Option<String> {
    if value == 0 || scale > 3 {
        return None;
    }
    if scale == 0 {
        let watts = match value {
            0xf0 => 250,
            0xf1 => 275,
            0xf2 => 300,
            1..=0xef => value,
            _ => return None,
        };
        return Some(format!("{watts} W"));
    }
    let watts = f64::from(value) / f64::from(10u32.pow(scale));
    Some(format!("{watts:.precision$} W", precision = scale as usize))
}

fn pcie_slot_rows(
    header: u32,
    read: impl Fn(u32) -> Option<u32> + Copy + Send + Sync + 'static,
    row: impl Fn(&str) -> Row,
) -> Vec<Row> {
    if header & (1 << 24) == 0 {
        return Vec::new();
    }
    let Some(capabilities) = read(0x14) else { return Vec::new() };
    let mut rows = Vec::new();
    let slot = capabilities >> 19;
    if slot != 0 {
        rows.push(row("PCIe Slot Number").with_value(slot.to_string()));
    }
    if let Some(power) = pcie_slot_limit((capabilities >> 7) & 0xff, (capabilities >> 15) & 3) {
        rows.push(row("PCIe Slot Power Limit").with_value(power));
    }
    rows.push(row("PCIe Slot Presence").with_lazy(move || {
        Some(if read(0x18)? & (1 << 22) != 0 { "Occupied" } else { "Empty" }.into())
    }).live());
    let hot_plug = capabilities & (1 << 6) != 0;
    rows.push(row("PCIe Slot Hot-Plug").with_value(if hot_plug { "Supported" } else { "Unsupported" }));
    if hot_plug {
        rows.push(row("PCIe Slot Surprise Removal").with_value(
            if capabilities & (1 << 5) != 0 { "Supported" } else { "Unsupported" },
        ));
    }
    if capabilities & (1 << 1) != 0 {
        rows.push(row("PCIe Slot Power Control").with_lazy(move || {
            Some(if read(0x18)? & (1 << 10) != 0 { "Off" } else { "On" }.into())
        }).live());
    }
    rows
}

fn pci_power_rows(location: PciLocation, row: impl Fn(&str) -> Row) -> Vec<Row> {
    let Some(cap) = pci_capability(location, PCI_POWER_MANAGEMENT_CAPABILITY).filter(|&cap| cap <= 0xf8)
    else { return Vec::new() };
    let Some(capabilities) = pcie_config_register(location, cap) else { return Vec::new() };
    let version = (capabilities >> 16) & 7;
    if !(1..=3).contains(&version) {
        return Vec::new();
    }
    let control = move || pcie_config_register(location, cap + 4);
    let mut rows = vec![row("Power State").with_lazy(move || {
        let state = match control()? & 3 {
            0 => "D0",
            1 if capabilities & (1 << 25) != 0 => "D1",
            2 if capabilities & (1 << 26) != 0 => "D2",
            3 => "D3hot",
            _ => return None,
        };
        Some(state.into())
    }).live()];
    let wake_states: Vec<_> = ["D0", "D1", "D2", "D3hot", "D3cold"].into_iter().enumerate()
        .filter_map(|(index, name)| (capabilities & (1 << (27 + index)) != 0).then_some(name))
        .collect();
    if !wake_states.is_empty() {
        rows.push(row("PME Wake States").with_value(wake_states.join(", ")));
        rows.push(row("PME Enable").with_lazy(move || {
            Some(if control()? & (1 << 8) != 0 { "Enabled" } else { "Disabled" }.into())
        }).live());
        rows.push(row("PME Status").with_lazy(move || {
            Some(if control()? & (1 << 15) != 0 { "Raised" } else { "Clear" }.into())
        }).live());
    }
    if version == 3 && let Some(control) = control() {
        rows.push(row("D3hot to D0 Reset").with_value(if control & (1 << 3) != 0 { "Skipped" } else { "Required" }));
    }
    rows
}

fn pcie_aer_rows(location: PciLocation, start: u32, root: bool, row: impl Fn(&str) -> Row) -> Vec<Row> {
    let Some(last) = pcie_extended_last_register(location, start, PCIE_AER_CAPABILITY, 2) else {
        return Vec::new();
    };
    let read = move |offset| {
        (start + offset <= last).then_some(())?;
        pcie_config_register(location, start + offset)
    };
    let mut rows = Vec::new();
    // Status is read live. The hardware retains the flags until cleared.
    for (name, offset, flags) in [
        ("Correctable Flags", 0x10, PCIE_CORRECTABLE_FLAGS),
        ("Uncorrectable Flags", 0x04, PCIE_UNCORRECTABLE_FLAGS),
    ] {
        if start + offset <= last {
            rows.push(row(name).with_lazy(move || Some(pcie_error_flags(read(offset)?, flags, "Clear"))).live());
        }
    }
    if root && start + 0x2c <= last {
        rows.push(row("Error Interrupts").with_lazy(move || {
            let command = read(0x2c)? & 7;
            Some(pcie_error_flags(command, &[(0, "Correctable"), (1, "Non-fatal"), (2, "Fatal")], "Disabled"))
        }).live());
    }
    for (name, offset, flags) in [
        ("Correctable Error Mask", 0x14, PCIE_CORRECTABLE_FLAGS),
        ("Uncorrectable Error Mask", 0x08, PCIE_UNCORRECTABLE_FLAGS),
        ("Fatal Error Classes", 0x0c, PCIE_UNCORRECTABLE_FLAGS),
    ] {
        if let Some(word) = read(offset) {
            rows.push(row(name).with_value(pcie_error_flags(word, flags, "None")));
        }
    }
    if let Some(control) = read(0x18) {
        for (name, bit) in [("ECRC Generation", 5), ("ECRC Checking", 7)] {
            if let Some(state) = pcie_feature_state(control & (1 << bit) != 0, control & (2 << bit) != 0) {
                rows.push(row(name).with_value(state));
            }
        }
    }
    rows
}

fn pcie_lane_rows(
    location: PciLocation,
    link_capabilities: Option<u32>,
    root_port: bool,
    row: impl Fn(&str) -> Row,
) -> Vec<Row> {
    let Some((start, last)) = pcie_extended_block(location, PCIE_SECONDARY_CAPABILITY)
        .filter(|&(start, last)| start + 8 <= last)
    else {
        return Vec::new();
    };
    let read = move |offset| pcie_config_register(location, start + offset);
    // The RW1C bits describe recorded receiver errors. Keep the complete
    // mask even when the current link is narrower than an earlier setup.
    let mut rows = vec![row("Recorded Lane Errors").with_lazy(move || {
        let flags = read(8)?;
        Some(if flags == 0 { "Clear".into() } else { format!("0x{flags:08X}") })
    }).live()];
    if root_port && let Some(control) = read(4) {
        let enabled = if control & (1 << 1) != 0 { "Enabled" } else { "Disabled" };
        rows.push(row("Gen 3 Equalization Interrupt").with_value(enabled));
    }
    let Some(width) = link_capabilities.map(|cap| (cap >> 4) & 0x3f)
        .filter(|&width| matches!(width, 1 | 2 | 4 | 8 | 12 | 16 | 32))
    else {
        return rows;
    };
    let dwords = width.div_ceil(2);
    if start + 8 + dwords * 4 > last {
        return rows;
    }
    let lanes = (0..dwords).flat_map(|index| {
        let pair = read(0xc + index * 4);
        [pair.map(|word| word as u16), pair.map(|word| (word >> 16) as u16)]
    }).take(width as usize).collect::<Vec<_>>();
    // Initial transmit presets and receive hints for 8 GT/s equalization.
    // An endpoint's Upstream fields are local. At the root those fields
    // hold the settings the downstream port offers to its link partner.
    let fields = if root_port {
        &[
            ("Gen 3 TX Presets", 0, 0xf, 10, "P"),
            ("Gen 3 RX Hints", 4, 7, 6, ""),
            ("Gen 3 Partner TX Presets", 8, 0xf, 10, "P"),
            ("Gen 3 Partner RX Hints", 12, 7, 6, ""),
        ][..]
    } else {
        &[("Gen 3 TX Presets", 8, 0xf, 10, "P"), ("Gen 3 RX Hints", 12, 7, 6, "")]
    };
    let common_code = |codes: &[Option<u16>]| {
        let code = codes.first().copied().flatten()?;
        codes.iter().all(|&other| other == Some(code)).then_some(code)
    };
    for &(name, shift, mask, limit, prefix) in fields {
        let codes = lanes.iter().map(|word| {
            word.map(|raw| (raw >> shift) & mask).filter(|code| *code <= limit)
        }).collect::<Vec<_>>();
        if let Some(code) = common_code(&codes) {
            let lanes = if width == 1 { "lane 0".into() } else { format!("all {width} lanes") };
            rows.push(row(name).with_value(format!("{prefix}{code} ({lanes})")));
            continue;
        }
        for (group, codes) in codes.chunks(8).enumerate() {
            if codes.iter().all(Option::is_none) {
                continue;
            }
            let first = group * 8;
            let label = format!("{name} (lanes {first}–{})", first + codes.len() - 1);
            let values = if let Some(code) = common_code(codes) {
                format!("{prefix}{code}")
            } else {
                codes.iter().map(|code| {
                    code.map_or_else(|| EM_DASH.into(), |code| format!("{prefix}{code}"))
                }).collect::<Vec<_>>().join(" ")
            };
            rows.push(row(&label).with_value(values));
        }
    }
    rows
}

fn pcie_transaction_rows(
    root: bool,
    version: u32,
    command: Option<u32>,
    read: impl Fn(u32) -> Option<u32>,
    row: impl Fn(&str) -> Row,
) -> Vec<Row> {
    let enabled = |active| if active { "Enabled" } else { "Disabled" };
    let supported = |capable| if capable { "Supported" } else { "Unsupported" };
    let mut rows = Vec::new();
    if let Some(command) = command {
        rows.push(row("Bus Mastering").with_value(enabled(command & (1 << 2) != 0)));
        rows.push(row("Memory Space Decode").with_value(enabled(command & (1 << 1) != 0)));
    }
    let capabilities = read(0x04);
    let max_payload = capabilities.map(|cap| cap & 7).filter(|&code| code <= 5);
    if let Some(max_payload) = max_payload {
        rows.push(row("Supported Max Payload").with_value(format!("{} bytes", 128 << max_payload)));
    }
    if !root && let Some(capabilities) = capabilities {
        rows.push(row("Function-Level Reset Capability").with_value(supported(capabilities & (1 << 28) != 0)));
    }
    if let Some(control) = read(0x08) {
        let payload = (control >> 5) & 7;
        if max_payload.is_some_and(|maximum| payload <= maximum) {
            rows.push(row("Max Payload").with_value(format!("{} bytes", 128 << payload)));
        }
        let request = (control >> 12) & 7;
        if request <= 5 {
            rows.push(row("Max Read Request").with_value(format!("{} bytes", 128 << request)));
        }
        if let Some(capabilities) = capabilities
            && let Some(state) = pcie_feature_state(capabilities & (1 << 5) != 0, control & (1 << 8) != 0)
        {
            rows.push(row("Extended Tags").with_value(state));
        }
        rows.push(row("Relaxed Ordering").with_value(enabled(control & (1 << 4) != 0)));
        rows.push(row("No Snoop").with_value(enabled(control & (1 << 11) != 0)));
        rows.push(row("Device Error Reporting").with_value(pcie_error_reporting(control)));
    }
    if version < 2 {
        return rows;
    }

    // Device Capabilities 2 advertises completion widths. AtomicOp
    // requester capability has no corresponding discovery bit.
    let capabilities = read(0x24);
    if let Some(capabilities) = capabilities {
        rows.push(row("10-bit Tag Completion").with_value(supported(capabilities & (1 << 16) != 0)));
        let widths: Vec<_> = ["32-bit", "64-bit", "128-bit CAS"].into_iter().enumerate()
            .filter_map(|(index, width)| (capabilities & (1 << (7 + index)) != 0).then_some(width))
            .collect();
        rows.push(row("AtomicOp Completion Capability").with_value(
            if widths.is_empty() { "Unsupported".into() } else { widths.join(", ") },
        ));
    }
    if let Some(control) = read(0x28) {
        if let Some(capabilities) = capabilities
            && let Some(state) = pcie_feature_state(capabilities & (1 << 17) != 0, control & (1 << 12) != 0)
        {
            rows.push(row("10-bit Tag Requester").with_value(state));
        }
        rows.push(row("AtomicOp Requester").with_value(enabled(control & (1 << 6) != 0)));
        if root {
            rows.push(row("AtomicOp Egress Blocking").with_value(enabled(control & (1 << 7) != 0)));
        }
    }
    rows
}

fn pcie_link_policy_rows(
    location: PciLocation,
    version: u32,
    read: impl Fn(u32) -> Option<u32>,
    row: impl Fn(&str) -> Row,
) -> Vec<Row> {
    const L0S_EXIT: [&str; 8] = [
        "<64 ns", "64–128 ns", "128–256 ns", "256–512 ns",
        "512 ns–1 µs", "1–2 µs", "2–4 µs", ">4 µs",
    ];
    const L1_EXIT: [&str; 8] = [
        "<1 µs", "1–2 µs", "2–4 µs", "4–8 µs",
        "8–16 µs", "16–32 µs", "32–64 µs", ">64 µs",
    ];
    let mut rows = Vec::new();
    let link_capabilities = read(0x0c).filter(|&value| value & 0x3ff != 0);
    if let Some(control) = read(0x10) {
        rows.push(row("ASPM").with_value(PCIE_ASPM_MODES[(control & 3) as usize]));
        let boundary = if control & (1 << 3) != 0 { "128 bytes" } else { "64 bytes" };
        rows.push(row("Read Completion Boundary").with_value(boundary));
        rows.push(row("Common Clock").with_value(if control & (1 << 6) != 0 { "Enabled" } else { "Disabled" }));
        rows.push(row("Clock Source").with_value(if control & (1 << 28) != 0 { "Slot reference" } else { "Independent" }));
        if let Some(capabilities) = link_capabilities
            && let Some(state) = pcie_feature_state(capabilities & (1 << 18) != 0, control & (1 << 8) != 0)
        {
            rows.push(row("Clock Power Management").with_value(state));
        }
    }
    if let Some(capabilities) = link_capabilities {
        let aspm = ((capabilities >> 10) & 3) as usize;
        rows.push(row("ASPM Capability").with_value(if aspm == 0 { "Unsupported" } else { PCIE_ASPM_MODES[aspm] }));
        if aspm & 1 != 0 {
            rows.push(row("ASPM L0s Exit Latency").with_value(L0S_EXIT[((capabilities >> 12) & 7) as usize]));
        }
        if aspm & 2 != 0 {
            rows.push(row("ASPM L1 Exit Latency").with_value(L1_EXIT[((capabilities >> 15) & 7) as usize]));
        }
    }
    if version < 2 {
        return rows;
    }

    if let Some(capabilities) = read(0x2c) {
        let generations = (1..=6).filter(|generation| capabilities & (1 << generation) != 0)
            .map(|generation| generation.to_string()).collect::<Vec<_>>();
        if !generations.is_empty() {
            rows.push(row("Supported Link Generations").with_value(format!("Gen {}", generations.join(", "))));
        }
    }
    let config = |offset| pcie_config_register(location, offset);
    let extended = |id, last_field| {
        let (start, last) = pcie_extended_block(location, id)?;
        (start + last_field <= last).then_some(start)
    };
    if let (Some(capabilities), Some(control)) = (read(0x24), read(0x28)) {
        let ranges = ["A", "B", "C", "D"].into_iter().enumerate()
            .filter_map(|(bit, name)| (capabilities & (1 << bit) != 0).then_some(name))
            .collect::<Vec<_>>();
        let ranges = if ranges.is_empty() { "Default only".into() } else { ranges.join(", ") };
        rows.push(row("Completion Timeout Ranges").with_value(ranges));
        if let Some(setting) = pcie_completion_timeout(capabilities, control) {
            rows.push(row("Completion Timeout").with_value(setting));
        }
        let ltr = capabilities & (1 << 11) != 0;
        if let Some(state) = pcie_feature_state(ltr, control & (1 << 10) != 0) {
            rows.push(row("Latency Tolerance Reporting").with_value(state));
        }
        if ltr && let Some(offset) = extended(PCIE_LTR_CAPABILITY, 4)
            && let Some(maximum) = config(offset + 4)
        {
            for (name, raw) in [("Max Snoop Latency", maximum as u16), ("Max No-Snoop Latency", (maximum >> 16) as u16)] {
                if let Some(latency) = pcie_ltr_latency(raw) {
                    rows.push(row(name).with_value(latency));
                }
            }
        }
    }
    if let Some(offset) = extended(PCIE_L1_SUBSTATES_CAPABILITY, 0xc)
        && let Some(capabilities) = config(offset + 4).filter(|value| value & (1 << 4) != 0)
        && let Some(control) = config(offset + 8)
    {
        let modes = ["Disabled", "L1.2", "L1.1", "L1.1 and L1.2"];
        for (name, capability, shift) in [
            ("ASPM L1 Substates", "ASPM L1 Substate Capability", 2),
            ("PCI-PM L1 Substates", "PCI-PM L1 Substate Capability", 0),
        ] {
            let supported = ((capabilities >> shift) & 3) as usize;
            let enabled = ((control >> shift) & 3) as usize;
            if supported != 0 {
                rows.push(row(capability).with_value(modes[supported]));
            }
            if supported != 0 && enabled & !supported == 0 {
                rows.push(row(name).with_value(modes[enabled]));
            }
        }
    }
    rows
}

fn graphics_slot_rows(path: Vec<PciLocation>, row: impl Fn(&str) -> Row) -> Option<Vec<Row>> {
    if path.len() < 2 {
        return None;
    }
    let root @ (bus, device, function) = path[0];
    let cap = pci_capability(root, PCI_EXPRESS_CAPABILITY)?;
    let read = move |offset| {
        (cap + offset <= 0xfc).then_some(())?;
        pcie_config_register(root, cap + offset)
    };
    let header = read(0)?;
    if (header >> 20) & 0xf != PCIE_ROOT_PORT {
        return None;
    }
    let pci_id = pci_config_dword(device, function, 0, bus)?;
    let root_name = if pci_id & 0xffff == 0x8086 {
        match device {
            // Intel 335196 §12–14 and the 200-series PCH device table.
            1 if function <= 2 => "CPU",
            0x1b..=0x1d => "Chipset",
            _ => "PCIe",
        }
    } else {
        "PCIe"
    };
    let mut rows = vec![row("PCIe Root Port").with_value(format!("{root_name} ({bus:02x}:{device:02x}.{function})"))];
    if let Some(link) = pcie_link(Some(&path))
        && matches!(link.max_gen, 1..=3) && matches!(link.max_width, 1 | 2 | 4 | 8 | 16)
    {
        rows.push(row("PCIe Slot Capability").with_value(pcie_link_text(link.max_gen, link.max_width)));
    }
    if let Some(window) = pcie_prefetch_window(|offset| pci_config_dword(device, function, offset, bus)) {
        rows.push(row("PCIe Prefetchable Window").with_value(window));
    }
    if path.len() > 2 {
        // The endpoint's link is internal to the bridge or switch. Display
        // the separate link at the root so the motherboard lane count is visible.
        rows.push(row("PCIe Slot Link").with_lazy(move || {
            let link = pcie_link(Some(&path))?;
            (link.generation <= link.max_gen && link.width <= link.max_width)
                .then(|| pcie_link_text(link.generation, link.width))
        }).live());
    }
    let version = (header >> 16) & 0xf;
    let root_row = |name: &str| row(&format!("PCIe Root Port {name}"));
    rows.extend(pcie_slot_rows(header, read, &row));
    rows.extend(pci_power_rows(root, root_row));
    rows.extend(pcie_transaction_rows(true, version, pcie_config_register(root, 0x04), read, root_row));
    rows.extend(pcie_link_policy_rows(root, version, read, root_row));
    if let Some(control) = read(0x10) {
        let width_policy = if control & (1 << 9) == 0 { "Allowed" } else { "Recovery only" };
        rows.push(root_row("Automatic Width Changes").with_value(width_policy));
        if read(0x0c).is_some_and(|capabilities| capabilities & (1 << 21) != 0) {
            let events = ["Disabled", "Managed", "Autonomous", "Managed and autonomous"];
            rows.push(root_row("Bandwidth Event Interrupts").with_value(events[((control >> 10) & 3) as usize]));
            rows.push(root_row("Recorded Bandwidth Events").with_lazy(move || {
                let events = ["Clear", "Managed", "Autonomous", "Managed and autonomous"];
                Some(events[(read(0x10)? >> 30) as usize].into())
            }).live());
        }
    }
    if version >= 2 && let Some(control) = read(0x30) {
        let speed_policy = if control & (1 << 5) == 0 { "Allowed" } else { "Recovery only" };
        rows.push(root_row("Automatic Speed Changes").with_value(speed_policy));
    }
    if version >= 2
        && let Some(generation) = read(0x30).map(|control| control & 0xf).filter(|&speed| matches!(speed, 1..=3))
    {
        rows.push(row("PCIe Root Port Target").with_value(format!("PCIe {generation}.0")));
    }
    if version >= 2 {
        rows.extend(pcie_lane_rows(root, read(0x0c), true, root_row));
        let status2_at_speed = move |generation| {
            let link = read(0x10)? >> 16;
            // Ignore generation-specific fields during link training.
            if link & (1 << 11) != 0 || link & 0xf != generation || link & 0x3f0 == 0 {
                return None;
            }
            Some(read(0x30)? >> 16)
        };
        rows.push(row("PCIe Root Gen 3 Equalization")
            .with_lazy(move || Some(pcie_equalization(status2_at_speed(3)?).into()))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live());
        rows.push(row("PCIe Root Gen 2 De-emphasis")
            .with_lazy(move || {
                let status = status2_at_speed(2)?;
                Some(if status & 1 != 0 { "-3.5 dB" } else { "-6 dB" }.into())
            })
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live());
    }
    if let Some(aer) = root_aer_offset(root, pci_id) {
        rows.extend(pcie_aer_rows(root, aer, true, |name| row(&format!("PCIe Root {name}"))));
    }
    Some(rows)
}

fn graphics_endpoint_rows(location: PciLocation, row: impl Fn(&str) -> Row) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(cap) = pci_capability(location, PCI_EXPRESS_CAPABILITY) {
        let read = |offset| {
            (cap + offset <= 0xfc).then_some(())?;
            pcie_config_register(location, cap + offset)
        };
        if let Some(header) = read(0) {
            let version = (header >> 16) & 0xf;
            let endpoint_row = |name: &str| row(&format!("PCIe {name}"));
            rows.extend(pcie_transaction_rows(false, version, pcie_config_register(location, 0x04), read, endpoint_row));
            if matches!((header >> 20) & 0xf, 0 | 1)
                && let Some(capabilities) = read(0x04)
                && let Some(power) = pcie_slot_limit((capabilities >> 18) & 0xff, (capabilities >> 26) & 3)
            {
                rows.push(endpoint_row("Captured Slot Power Limit").with_value(power));
            }
            rows.extend(pcie_link_policy_rows(location, version, read, endpoint_row));
            rows.extend(pci_power_rows(location, endpoint_row));
            if let Some(aer) = pci_extended_capability(location, PCIE_AER_CAPABILITY) {
                rows.extend(pcie_aer_rows(location, aer, false, endpoint_row));
            }
            if version >= 2 {
                rows.extend(pcie_lane_rows(location, read(0x0c), false, endpoint_row));
            }
        }
    }
    if let Some(sizes) = resizable_bar_sizes(location, 1) {
        let size = |mib: u64| {
            const UNITS: [&str; 5] = ["MiB", "GiB", "TiB", "PiB", "EiB"];
            let unit = mib.ilog2() / 10;
            format!("{} {}", mib >> (unit * 10), UNITS[unit as usize])
        };
        rows.push(row("PCIe BAR 1 Size").with_value(size(sizes.current_mib)));
        rows.push(row("PCIe BAR 1 Max Size").with_value(size(sizes.maximum_mib)));
    }
    rows
}

fn graphics_summary<'a>(names: impl Iterator<Item = &'a str>, integrated: Option<u16>, wmi: Option<&str>) -> Option<String> {
    // WMI collapses identical display names. Preserve the device count
    // from NVML and keep other Windows adapters in the summary.
    let mut models: Vec<(&str, usize)> = Vec::new();
    for name in names.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((_, count)) = models.iter_mut().find(|(model, _)| model.eq_ignore_ascii_case(name)) {
            *count += 1;
        } else {
            models.push((name, 1));
        }
    }
    for name in wmi.into_iter().flat_map(|list| list.split(" / ")).map(str::trim).filter(|s| !s.is_empty()) {
        if !models.iter().any(|(model, _)| model.eq_ignore_ascii_case(name)) {
            models.push((name, 1));
        }
    }
    if wmi.is_none() && let Some(id) = integrated {
        models.push((integrated_model(id), 1));
    }
    (!models.is_empty()).then(|| models.into_iter().map(|(model, count)| {
        if count == 1 { model.to_owned() } else { format!("{count} × {model}") }
    }).collect::<Vec<_>>().join(" / "))
}

pub(crate) fn graphics_rows(adapters: Vec<NvidiaAdapter>) -> Vec<Row> {
    if adapters.is_empty() {
        return identity::GPU_ROWS.iter()
            .map(|&(name, field)| {
                Row::new(format!("Graphics {name}"), "Graphics", "System Info", "Right")
                    .with_display_name(name)
                    .with_lazy(move || identity::gpu_field(field))
            })
            .chain(std::iter::once(
                Row::new("Graphics Driver Date", "Graphics", "System Info", "Right")
                    .with_display_name("Driver Date")
                    .with_lazy(identity::get_gpu_driver_date),
            ))
            .collect();
    }
    let mut rows = Vec::new();
    for mut adapter in adapters {
        let category = format!("GPU {}", adapter.index);
        let sensor_title = adapter.fields.get("pci_address").map_or_else(
            || category.clone(),
            |address| format!("{category} ({})", address.strip_prefix("00000000:").unwrap_or(address)),
        );
        let row = |name: &str| {
            Row::new(format!("{category} {name}"), &category, "System Info", "Right")
                .with_display_name(name)
        };
        for (name, field) in [
            ("Model", "name"),
            ("Board Manufacturer", "board_manufacturer"),
            ("PCI Address", "pci_address"),
            ("Device ID", "device_id"),
            ("GPU Code Name", "code_name"),
            ("Architecture", "architecture"),
            ("GPU Revision", "revision"),
            ("GPU Technology", "technology"),
            ("CUDA Cores", "cores"),
            ("ROPs / TMUs", "rops_tmus"),
            ("Base / Boost Clock", "clocks"),
            ("Pixel / Texture Fill", "fill_rate"),
            ("Default Power Limit", "tdp"),
            ("Memory Size", "memory_size"),
            ("Usable VRAM", "usable_vram"),
            ("Memory Type", "memory_type"),
            ("Memory Vendor", "memory_vendor"),
            ("Bus Width", "bus_width"),
            ("Bandwidth", "bandwidth"),
            ("VBIOS Version", "vbios_version"),
            ("BAR1 Aperture", "bar1_aperture"),
            ("Resizable BAR", "resizable_bar"),
            ("PCIe Advertised Capability", "pcie_device_capability"),
            ("PCIe System Max Generation", "pcie_system_max_generation"),
            ("Supported Clock Event Mask", "supported_clock_event_mask"),
            ("Driver Version", "driver_version"),
            ("Driver Date", "driver_date"),
        ] {
            if let Some(value) = adapter.fields.remove(field) {
                rows.push(row(name).with_value(value));
            }
        }
        if let Some(path) = adapter.pci_location
            .and_then(|location| find_display_path_at(0x10de, location))
        {
            if let Some(&location) = path.last() {
                rows.extend(graphics_endpoint_rows(location, row));
            }
            if let Some(slot_rows) = graphics_slot_rows(path, row) {
                rows.extend(slot_rows);
            }
        }
        let adapter = Arc::new(adapter);
        let link_adapter = Arc::clone(&adapter);
        rows.push(row("PCIe Link").with_lazy(move || link_adapter.current_link()).live());
        rows.extend(sensors::nvidia_adapter_rows(adapter, sensor_title));
    }
    rows
}

// Only index fields bound to this controller. A calculated or lazy value
// has no implied source address. MR2 rows supply their own shadow metadata.
fn describe_field(offset: u64, start: u32, width: u32) -> String {
    let bits = if width == 1 { start.to_string() } else { format!("{}:{start}", start + width - 1) };
    format!("MCHBAR + 0x{offset:04X} [{bits}]")
}

fn index_controller_rows(rows: &mut [Row], base: u64, clock: Option<MemoryClock>) {
    let source = |read: &ReadSpec| {
        let ReadSpec::Field(field) = read else { return None };
        let offset = field.address.checked_sub(base)?;
        let width = field.bit_length.unsigned_abs();
        (offset < 0x8000 && width > 0).then(|| describe_field(offset, field.bit_start, width))
    };
    for row in rows {
        if row.is_dual()
            && matches!(row.name.as_str(), "Refresh Stagger Interval" | "Opportunistic Refresh Idle" | "Maximum Refresh Interval"
                | "ODT Read Delay" | "ODT Read Duration" | "ODT Write Delay" | "ODT Write Duration"
                | "Nominal Direct ODT On / Off" | "Nominal Read ODT Off"
                | "Nominal Read RTT(Park) On (BC4)" | "Nominal Read RTT(Park) On (BL8)"
                | "Direct ODT On / Off (2 tCK)" | "Read ODT Off (2 tCK)"
                | "Read RTT(Park) On BC4 (2 tCK)" | "Read RTT(Park) On BL8 (2 tCK)")
            && let Some(c @ (MemoryClock::SystemAgent(_) | MemoryClock::Mrc(_))) = clock
        {
            row.extra.insert("ddr_transfers_per_second".into(), Extra::Int((c.mts() * 1_000_000.0).round() as i64));
        }
        let mut details: Vec<_> = row.extra_str("advanced_details").map(str::to_owned).into_iter().collect();
        if let Some(alias) = match row.name.as_str() {
            "Realtime Memory" => Some("MC_BIOS_REQ Run Busy"),
            "Self-refresh" => Some("Self Refresh Enable"),
            "Active Power Down Enable" => Some("APD Enable"),
            "Precharge Power Down Enable" => Some("PPD Enable"),
            "tCWL (DRAM)" => Some("tCWL_MR"),
            "Low-power Auto Self Refresh" => Some("Low Power ASR"),
            "High-priority Refresh Threshold" => Some("Refresh HP WM"),
            "Panic Refresh Threshold" => Some("Refresh Panic WM"),
            "Refresh Stagger Interval" => Some("Refresh Interval"),
            "Refresh Type on BA Pins" => Some("Refresh Type Display"),
            "Write Early ODT" => Some("ODT Write Early ODT"),
            "DQ Drive Pull-up Code" => Some("Data Drv Up"),
            "DQ Drive Vref Code" => Some("Dq Vref Up / Dq Vref Dn (shared), WrDS Up / WrDS Dn"),
            "DQ ODT Vref Code" => Some("Dq Odt Vref Up / Dq Odt Vref Dn (shared), RdODT Up / RdODT Dn"),
            "Command Drive Vref Code" => Some("Cmd Vref Up / Cmd Vref Dn (shared), WrDSCmd Up / WrDSCmd Dn"),
            "Control Drive Vref Code" => Some("Ctl Vref Up / Ctl Vref Dn (shared), WrDSCtl Up / WrDSCtl Dn"),
            "Clock Drive Vref Code" => Some("Clk Vref Up / Clk Vref Dn (shared), WrDSClk Up / WrDSClk Dn"),
            "DQ Drive Pull-down Code" => Some("Data Drv Dn"),
            "DQ ODT Pull-up Code" => Some("Data ODT Up"),
            "DQ ODT Pull-down Code" => Some("Data ODT Dn"),
            "Command Drive Pull-up Code" => Some("CMD Drv Up"),
            "Command Drive Pull-down Code" => Some("CMD Drv Dn"),
            "Command Slew Compensation Code" => Some("CMD SComp"),
            "Clock Drive Pull-up Code" => Some("CLK Drv Up"),
            "Clock Drive Pull-down Code" => Some("CLK Drv Dn"),
            "Clock Slew Compensation Code" => Some("CLK SComp"),
            "Control Drive Pull-up Code" => Some("CTL Drv Up"),
            "Control Drive Pull-down Code" => Some("CTL Drv Dn"),
            "Control Slew Compensation Code" => Some("CTL SComp"),
            _ => None,
        } {
            details.push(format!("Also known as {alias}"));
            row.extra.insert("search_alias".into(), Extra::Str(alias.into()));
        }
        // A controller setting or calculated encoding helps locate a timing
        // even when no matching MRS is staged. Keep it distinct from aliases.
        let related = match row.name.as_str() {
            "tCL" | "MR0 CL from IMC" => Some("tCL_MR (CAS Latency)"),
            "Controller WR/RTP MR0 Encoding" | "MR0 WR/RTP BL8" | "MR0 WR/RTP fixed BC4" =>
                Some("tWR_MR / tRTP_MR"),
            "tCCD_L" | "MR6 tCCD_L from IMC" | "tCCD_L vs MR6 Boot Reference" =>
                Some("tCCD_L_MR"),
            _ => None,
        };
        if let Some(term) = related {
            details.push(format!("Related timing {term}. This row does not read the DRAM mode register."));
            row.extra.insert("related_timing".into(), Extra::Str(term.into()));
        }
        if let Some(shadow) = row.extra_str("mr2_source") {
            details.push(shadow.to_owned());
        }
        if let Some(field) = row.read.as_ref().and_then(source) {
            details.push(field);
        }
        for (channel, side) in [("ChA", &row.a), ("ChB", &row.b)] {
            if let Some(field) = side.as_ref().and_then(|s| s.read.as_ref()).and_then(source) {
                details.push(format!("{channel}  {field}"));
            }
        }
        if !details.is_empty() {
            row.extra.insert("advanced_details".into(), Extra::Str(details.join("\n")));
        }
    }
}

pub(crate) fn build_timings() -> Vec<Row> {
    let bridge = system_bridge();
    let integrated_graphics = bridge.and_then(|_| integrated_graphics_device(|offset| pci_config_dword(2, 0, offset, 0)));
    let controller = bridge.map(|(base, _)| base);
    let channels = controller.map_or([None; 2], |base| channel_bases(base, read_dword));
    let controller = controller.filter(|_| channels.iter().any(Option::is_some));
    let layout = controller.and_then(|base| verified_memory_layout(base, channels));
    let status = if controller.is_some() {
        "DDR4 channels detected"
    } else {
        "Memory controller readings unavailable"
    };
    let bios_data = controller.and_then(|base| populated_register(base, MC_BIOS_DATA));
    let qclk = controller.and_then(|base| populated_register(base, SA_PERFORMANCE_STATUS)).and_then(Qclk::from_status);
    let configured_rate = configured_ddr_rate();
    let clock = memory_clock(qclk, bios_data, configured_rate);
    let data_rate = clock.map(MemoryClock::mts);
    let (ddr_label, mclk_label) = clock.map_or(("Configured DDR rate", "Configured MCLK"), MemoryClock::labels);
    let channel_mode = move || layout.map(|layout| layout.mode().to_string()).or_else(|| {
        identity::channel_layout_name(channels.iter().flatten().count(), Some(Platform::Z270Ddr4))
    });
    let capacity = move || Some(layout.map_or_else(
        || identity::get_total_physical_memory(Platform::Z270Ddr4),
        |layout| format!("{} GB", layout.capacity.iter().sum::<u32>()),
    ));
    let native_identity = bridge.is_some();
    let counts = native_identity.then(identity::native_core_counts).flatten();
    let adapters = graphics_adapters();
    let models: Vec<_> = adapters.iter().filter_map(|a| a.fields.get("name").cloned()).collect();
    let modules = read_modules(false);
    let info = |name, category, column| Row::new(name, category, "System Info", column);
    let mut rows = vec![
        info("Platform", "General", "Left").with_value("Intel Z270 DDR4"),
        info("Read Status", "General", "Left").with_value(status),
        info("OS", "General", "Left").with_lazy(|| {
            identity::get_os_edition().or_else(|| identity::registry_windows_os().map(|(edition, _)| edition))
        }),
        info("OS Version", "General", "Left").with_lazy(|| {
            identity::get_os_version().or_else(|| identity::registry_windows_os().and_then(|(_, version)| version))
        }),
        info("CPU", "Processor", "Left").with_lazy(move || {
            identity::cpu_name_from_wmi().filter(|name| !name.is_empty())
                .or_else(|| native_identity.then(identity::native_cpu_name).flatten())
        }),
        info("Cores / Threads", "Processor", "Left").with_lazy(move || {
            identity::cpu_cores_threads_from_wmi()
                .or_else(|| counts.map(|(cores, smt)| format!("{cores} / {}", cores + smt)))
        }),
        info("Microcode", "Processor", "Left").with_lazy(|| Some(identity::get_microcode())),
        info("CPU Signature", "Processor", "Left").with_lazy(move || {
            identity::get_cpu_signature().or_else(|| native_identity.then(identity::native_cpu_signature).flatten())
        }),
        info("Code Name", "Processor", "Left").with_lazy(move || bridge.map(|(_, name)| name.to_string())),
        info("Package", "Processor", "Left").with_lazy(move || {
            identity::get_cpu_package().or_else(|| native_identity.then(|| "LGA1151".to_string()))
        }),
        info("Technology", "Processor", "Left")
            .with_lazy(move || native_identity.then(|| "14 nm".to_string())),
        info("Chipset", "Motherboard", "Left").with_lazy(identity::get_chipset_name),
        info("Southbridge", "Motherboard", "Left").with_lazy(identity::get_southbridge_name),
        info("Manufacturer", "Motherboard", "Left").with_lazy(|| Some(identity::get_board_manufacturer())),
        info("Model", "Motherboard", "Left").with_lazy(identity::get_motherboard_name),
        info("Board Revision", "Motherboard", "Left").with_lazy(identity::get_motherboard_version),
        info("LPCIO", "Motherboard", "Left").with_lazy(identity::get_lpcio_name),
        info("BIOS", "Motherboard", "Left").with_lazy(|| Some(identity::get_bios_version())),
        info("BIOS Date", "Motherboard", "Left").with_lazy(identity::get_bios_date),
        info("Memory Type", "Memory", "Right").with_value("DDR4"),
        info("Configured DRAM Voltage", "Memory", "Right").with_lazy(configured_dram_voltage),
        info("Channels", "Memory", "Right").with_lazy(channel_mode),
        info("Slots Used", "Memory", "Right").with_lazy(move || slots_used(layout)),
        info("Memory Capacity", "Memory", "Right").with_lazy(capacity),
        info("RAM Manufacturer", "Memory", "Right").with_display_name("Module Manufacturer")
            .with_value(shared_value(&modules, |module| {
                let name = module.module_manufacturer.trim();
                (!name.eq_ignore_ascii_case("unknown")).then(|| name.to_owned())
            })),
        command_rate_row("CMD Stretch", "Memory", "System Info", "Right", channels)
            .with_display_name("Command Rate"),
        info("DRAM Frequency", "Clocks", "Right")
            .with_display_name(ddr_label)
            .with_lazy(move || data_rate.map(|rate| format!("{rate:.0} MT/s"))),
        info("MCLK", "Clocks", "Right")
            .with_display_name(mclk_label)
            .with_lazy(move || data_rate.map(|rate| format!("{:.1} MHz", rate / 2.0))),
        info("GPU", "Graphics", "Right").with_lazy(move || {
            graphics_summary(models.iter().map(String::as_str), integrated_graphics.map(|(id, _)| id), identity::get_gpu_name().as_deref())
        }),
    ];
    if let (Some((_, model)), Some((cores, smt))) = (bridge, counts) {
        rows.extend(core_layout_rows(model, cores, smt));
    }
    rows.extend(memory_ratio_rows(clock));
    rows.extend([
        Row::new("Timings Capacity", "General", "Timings", "Left").with_display_name("Capacity").with_lazy(capacity),
        Row::new("Timings Channels", "General", "Timings", "Left").with_display_name("Channels").with_lazy(channel_mode),
    ]);
    if let Some(clock) = clock {
        rows.extend(timing_clock_rows(clock));
    }
    let use_routes = matches!(bridge, Some((_, "Kaby Lake")))
        && identity::get_board_model().eq_ignore_ascii_case("STRIX Z270E GAMING")
        && identity::get_bios_version() == "1302";
    let bios_1302 = use_routes && controller.and_then(mrc_revision).as_deref() == Some("1.8.0.2");
    let basis = if bios_1302 { WriteBasis::Z270e1302 } else { WriteBasis::Controller };
    rows.extend(controller_timing_rows(channels, clock, basis));
    if matches!(bridge, Some((_, "Kaby Lake")))
        && let Some(reference) = z270e_mr6_tccd_reference(
            &identity::get_board_model(), &identity::get_bios_version(), clock,
        )
    {
        rows.push(mr6_tccd_reference_row(channels, reference));
    }
    rows.extend(training_rows(channels));
    rows.extend(mr2_training_rows(channels));
    rows.extend(mr_timing_matches(channels));
    rows.extend(odt_latency_rows(channels));
    rows.extend(preamble_rows(channels, clock));
    if let Some(base) = controller {
        rows.extend(cpu_clock_policy_rows(base));
        rows.extend(package_thermal_policy_rows(base));
        rows.extend(memory_request_rows(base));
        rows.extend(imc_clock_rows(base));
        rows.extend(imc_clock_comparisons(base, clock, configured_rate));
        rows.extend(clock.and_then(|source| timing_clock_check(base, source)));
        rows.extend([
            info("Uncore", "Clocks", "Right").with_display_name("Ring Clock")
                .with_lazy(move || sa_clock_text(base, 24, 100)).live(),
            info("Uncore Ratio", "Clocks", "Right").with_display_name("Ring Ratio")
                .with_lazy(move || sa_ratio(base, 24).map(|ratio| format!("{ratio} ×"))).live(),
            info("FCLK", "Clocks", "Right").with_display_name("System Agent FCLK")
                .with_lazy(move || sa_clock_text(base, 8, 100)).live(),
            info("FCLK Ratio", "Clocks", "Right").with_display_name("System Agent FCLK Ratio")
                .with_lazy(move || sa_ratio(base, 8).map(|ratio| format!("{ratio} ×"))).live(),
        ]);
        let ranks = populated_slot_ranks(base, channels);
        rows.extend(spd_limit_rows(ranks, clock));
        rows.extend(odt_matrix_rows(channels, ranks));
        rows.extend(odt_pin_routes(channels, ranks));
        rows.extend(odt_read_check_rows(channels, ranks));
        rows.extend(scheduler_reset_rows(channels));
        rows.extend(dimm_scheduler_rows(channels, ranks));
        rows.extend(controller_rows(base, channels));
        rows.extend(rank_occupancy_rows(channels, ranks));
        let configured_mv = common_dram_mv(&modules);
        rows.extend(phy_training_rows(base, channels, ranks, use_routes, configured_mv, clock));
        let misc = bios_1302.then(|| populated_register(base, DDR_IO_MISC_CONTROL)).flatten();
        if bios_1302 {
            rows.extend(z270e_misc_rows(base));
            rows.extend(z270e_vsshi_rows(base, channels, configured_mv));
            rows.extend(z270e_init_rows(channels, clock));
            rows.push(z270e_mr4_refresh_reference(base));
            rows.extend(z270e_rtt_rows(base, channels, ranks));
            let boot = write_vref::model(base, channels, ranks, clock, configured_mv);
            rows.extend(boot.rows);
            rows.extend(retained_mr6::rows(channels, ranks, clock, configured_mv, &boot.estimates));
            rows.extend(rank_command::rows(base, channels, ranks, clock));
            rows.extend(z270e_drive_selection_rows(base));
        }
        rows.extend(phy_compensation_rows(base));
        rows.extend(phy_lane_control_rows(base, channels, misc));
        rows.extend(phy_signal_training_rows(base, channels, ranks, misc));
        rows.extend(dram_command_vref_rows(base, channels, bios_1302));
        rows.extend(phy_maintenance_rows(base));
        rows.extend(refresh_stagger_rows(channels));
        rows.extend(power_down_rows(channels));
        rows.extend(idle_counter_rows(base, channels, clock));
        rows.extend(low_power_window_rows(base, channels, clock));
        rows.extend(power_down_policy_rows(base, channels, clock));
        rows.extend(dimm_energy_rows(base, ranks, clock));
        rows.extend(latency_rows(channels, ranks));
        rows.extend(ddr_thermal_policy_rows(base, channels));
        rows.extend(dimm_thermal_policy_rows(base, ranks));
        rows.extend(thermal_monitor_rows(base, ranks));
        rows.extend(controller_telemetry(base, clock, layout));
        #[cfg(target_arch = "x86_64")]
        rows.extend(cpu_activity_rows(base, integrated_graphics.is_some()));
        rows.extend(package_thermal_rows(base));
        rows.extend(package_thermal_event_rows(base));
        rows.extend(package_power_rows(base));
        rows.extend(dram_rapl_limit_rows(base));
        rows.extend(frequency_limit_rows(base));
        if let Some((_, "Kaby Lake")) = bridge {
            rows.extend(self_refresh_status_row(base));
        }
        rows.extend(ddr_thermal_status_rows(base));
        rows.extend(dimm_thermal_rows(base, ranks));
        rows.extend(rank_refresh_temperature_rows(base, channels, ranks, clock));
        rows.extend(rank_refresh_imc_rows(base, channels, ranks, clock));
        rows.extend(dimm_temperature_rows(
            || read_spd_modules(None, false).map_or([None; 4], |modules| {
                dimm_sensor_addresses(&modules, &read_modules(false))
            }),
            |address| ddr4_tsod::temperature_at_address(address, None),
        ));
        rows.extend(dimm_throttle_rows(base, ranks));
        rows.extend(limiting_share_rows(base, ranks, Instant::now));
    }
    if let Some((base, layout)) = controller.zip(layout) {
        rows.extend(memory_layout_rows(layout));
        rows.extend(topology_rows(base, channels, layout));
        rows.extend(channel_interleave_rows(base, layout));
    }
    if let Some((base, _)) = bridge {
        let host_config = |offset| pci_config_dword(0, 0, offset, 0);
        if let Some(policy) = smbus_policy_rows(|offset| pci_config_dword(SMBUS_DEVICE, 4, offset, SMBUS_BUS)) {
            rows.extend(policy);
        }
        rows.extend(cpu_identification_rows(Some(CRYSTAL_HZ)));
        rows.extend(firmware_handoff_rows(base));
        rows.extend(integrated_graphics_rows(base, pci_config_dword(0, 0, DEVICE_ENABLE, 0), integrated_graphics));
        if let Some(map_rows) = memory_map_rows(host_config) {
            rows.extend(map_rows);
        }
        rows.extend(memory_map_policy_rows(host_config));
        if let Some(dmi) = dmi_base(|offset| pci_config_dword(0, 0, offset, 0))
            && let Some(capability) = populated_register(dmi, 0x84).and_then(DmiLink::decode)
        {
            rows.extend(dmi_rows(dmi, capability));
        }
        if let Some(capabilities) = pci_config_dword(0, 0, CAPID0_A, 0).filter(|&value| value != ALL_ONES_DWORD) {
            rows.extend(capability_rows(capabilities));
            rows.extend(vtd_rows(base, capabilities));
            if let Some(base) = controller {
                rows.extend(ecc_rows(base, channels, capabilities));
            }
            #[cfg(windows)]
            if matches!(bridge, Some((_, "Kaby Lake")))
                && layout.is_some()
                && capabilities & CAPID_MEMORY_OC != 0
                && let Some(codes) = query_dll_bandwidth(base)
            {
                rows.extend(dll_bandwidth_rows(codes, clock));
            }
        }
        let cap_b = pci_config_dword(0, 0, CAPID0_B, 0).filter(|&value| value != ALL_ONES_DWORD);
        let cap_c = pci_config_dword(0, 0, CAPID0_C, 0);
        if let Some(capabilities) = cap_b {
            rows.extend(pci_link_capability_rows(capabilities));
            rows.push(ddr4_reference_100_fuse_row(capabilities));
        }
        rows.extend(cap_c.and_then(ddr4_fused_rate_row));
        rows.extend(controller.and_then(|base| active_fuse_row(base, cap_b, cap_c)));
        let pch_thermal = || pch_thermal_base(|offset| pci_config_dword(20, 2, offset, 0));
        rows.push(
            Row::new("PCH Temp", "Thermal & Power", sensors::SENSOR_TAB, "Right")
                .with_lazy(move || {
                    pch_temperature(pch_thermal()?, read_physical_memory_int).map(|value| format!("{value:.1} °C"))
                })
                .with_extra("hide_when_blank", Extra::Bool(true))
                .live(),
        );
        rows.extend(pch_thermal_policy_rows(pch_thermal, read_physical_memory_int));
    }
    let live_rows = sensors::z270_live_rows(adapters.is_empty());
    rows.extend(voltage_rows(&live_rows, &modules));
    rows.extend(live_dram_delta(&live_rows, &modules));
    rows.extend(live_rows);
    rows.extend(graphics_rows(adapters));
    if let Some(base) = controller {
        index_controller_rows(&mut rows, base, clock);
    }
    rows
}

#[cfg(test)]
mod tests;
