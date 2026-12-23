//! Intel X299 (LGA2066): Skylake-X and Cascade Lake-X, quad-channel DDR4.
//!
//! These processors carry the server memory controller. Nothing here is behind
//! MCHBAR, so none of the desktop decoders apply: each channel has its own PCI
//! function, and its timings are in that function's extended configuration
//! space. Reads go through the firmware's ECAM window.
//!
//! The channel timing block keeps the layout of the Xeon E5 v3 generation. The
//! fields shown here were each checked on an MSI X299 PRO with a Core i9-10900X
//! and eight DDR4-2666 modules, against CPU-Z 3.01 (CL, tRCD, tRP, tRAS, tRFC,
//! command rate and the tCCD group) or the JEDEC value at the running clock
//! (tREFI, tFAW, tRRD, tWTR, tWR, tRTP, tCKE). tCWL is confirmed by the
//! controller's own MR2 shadow. A field without such a check is not shown.
//! memtest86+ and EdgeBites/intel-ddr4-timings map the same registers.
//!
//! SAFETY - this module only reads. The modules' SPD is behind a controller that
//! has to be commanded; that is [`imc_smbus`](super::imc_smbus).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub use crate::intel::imc_smbus::finish as finish_transfers;
use crate::intel::intel_rapl::{MAX_SAMPLE_AGE_S, decode_units, energy_rate, validate_power};
use crate::intel::intel_timings::{identity, sensors};
use crate::intel::x299_training::{self, Termination};
use crate::intel::z270;
use crate::platform_profiles::Platform;
use crate::row::{Extra, Row};
use crate::system_identity::pci_config_dword;

const INTEL: u32 = 0x8086;
/// 0:8.2, whose register 0xCC holds the bus numbers of the processor's own
/// devices. Firmware chooses them, so they are read rather than assumed.
const UBOX: (u8, u8, u32) = (8, 2, 0x2016);
const BUS_NUMBERS: u32 = 0xcc;

/// Power control unit functions, on the uncore bus.
const PCU_DEVICE: u8 = 30;
const PCU_POWER: (u8, u32) = (0, 0x2080);
const PCU_CLOCK: (u8, u32) = (1, 0x2081);
const PCU_DRAM: (u8, u32) = (2, 0x2082);

const PACKAGE_POWER_SKU: u32 = 0x80;
const POWER_UNITS: u32 = 0x8c;
const PACKAGE_ENERGY: u32 = 0x90;
const PACKAGE_TEMPERATURE: u32 = 0xc8;
const TEMPERATURE_TARGET: u32 = 0xe4;
const DRAM_ENERGY: u32 = 0x7c;
/// The memory multiplier, in steps of 66⅔ MHz of MCLK.
const MEMORY_RATIO: u32 = 0x98;

const DIMM_POPULATION: u32 = 0x80;
const DIMMS_PER_CHANNEL: u32 = 2;
/// Controller-wide memory technology register, in the first channel's function.
const MEMORY_TECHNOLOGY: u32 = 0x87c;

const TIMING_PRIMARY: u32 = 0x200;
const TIMING_ACTIVATE: u32 = 0x204;
const TIMING_TURNAROUND: u32 = 0x208;
const TIMING_REFRESH: u32 = 0x214;
const MR2_SHADOW: u32 = 0x21c;
const TIMING_BANK_GROUP: u32 = 0x2a0;
/// Round-trip latency per rank, in the function after the timings: a byte for
/// each of the four ranks a slot can carry, one register per slot.
const ROUND_TRIP: u32 = 0x80;
/// The I/O latency beside it: a nibble per rank, sixteen bits per slot.
const IO_LATENCY: u32 = 0x8c;

/// Extended PCI configuration read, `None` for an absent function.
pub(crate) fn config(bus: u8, device: u8, function: u8, offset: u32) -> Option<u32> {
    pci_config_dword(device, function, offset, bus).filter(|&value| value != u32::MAX)
}

fn is_device(bus: u8, device: u8, function: u8, id: u32) -> bool {
    config(bus, device, function, 0) == Some(id << 16 | INTEL)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Buses {
    pub uncore: u8,
    pub memory: u8,
}

/// Every root bus of the processor. The graphics slots hang off one of the
/// later ones rather than bus 0, as they do on the desktop parts.
pub(crate) fn root_buses() -> Vec<u8> {
    let (device, function, id) = UBOX;
    if !is_device(0, device, function, id) {
        return vec![0];
    }
    let mut found: Vec<u8> = config(0, device, function, BUS_NUMBERS).unwrap_or(0).to_le_bytes().into();
    found.dedup();
    found
}

pub(crate) fn buses() -> Option<Buses> {
    let (device, function, id) = UBOX;
    if !is_device(0, device, function, id) {
        return None;
    }
    let raw = config(0, device, function, BUS_NUMBERS)?;
    let [_, uncore, memory, _] = raw.to_le_bytes();
    (uncore != 0 && memory != 0).then_some(Buses { uncore, memory })
}

fn pcu(buses: Buses, (function, id): (u8, u32), offset: u32) -> Option<u32> {
    is_device(buses.uncore, PCU_DEVICE, function, id)
        .then(|| config(buses.uncore, PCU_DEVICE, function, offset))
        .flatten()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dimm {
    capacity_gb: u64,
    ranks: u32,
    width: u32,
    rows: u32,
    columns: u32,
}

impl Dimm {
    fn decode(raw: u32) -> Option<Self> {
        if raw & (1 << 15) == 0 {
            return None;
        }
        // Four is the most a slot carries; the last code is not used.
        let ranks = Some((raw >> 12) & 3).filter(|&code| code < 3).map(|code| 1 << code)?;
        let rows = 12 + ((raw >> 2) & 7);
        let columns = 10 + (raw & 3);
        let width = 4u32 << ((raw >> 8) & 3);
        // Sixteen banks to a rank for x4 and x8 DRAM, eight for x16, over a
        // 64-bit bus.
        let banks = if width == 16 { 3 } else { 4 };
        let bytes = u64::from(ranks) << (rows + columns + banks + 3);
        Some(Dimm { capacity_gb: bytes >> 30, ranks, width, rows, columns })
    }
}

/// A physical slot, by the board's own label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Socket {
    controller: u8,
    index: u8,
    dimm: usize,
}

impl Socket {
    /// `A1` to `D2`. The letters run through the first controller's two channels
    /// and then the second's. ASRock Timing Configurator labels them the same way,
    /// and the firmware's saved training lists the bench's eight serials in this
    /// order.
    fn parse(label: &str) -> Option<Self> {
        let &[letter @ b'A'..=b'D', dimm @ b'1'..=b'2'] = label.as_bytes() else { return None };
        let channel = letter - b'A';
        Some(Socket { controller: channel / 2, index: channel % 2, dimm: usize::from(dimm - b'1') })
    }

    fn holds(self, channel: &Channel) -> bool {
        (channel.controller, channel.index) == (self.controller, self.index)
    }
}

thread_local! {
    static SELECTED: Cell<Option<Socket>> = const { Cell::new(None) };
}

/// Narrow the timing rows this thread reads to one module, or `None` for all.
/// Per thread, so that the module the main window shows does not change what
/// the Advanced and Telemetry windows read for themselves.
pub fn select_module(label: Option<&str>) {
    SELECTED.set(label.and_then(Socket::parse));
}

/// Each module's own serial by slot. The SPD bus follows the same order: one
/// controller per memory controller, two addresses per channel.
pub(crate) fn module_serials() -> BTreeMap<String, String> {
    crate::memory::ddr4_spd::read_identity(None, false)
        .into_iter()
        .filter_map(|module| Some((spd_slot(module.controller, module.address)?, module.serial_number)))
        .collect()
}

fn spd_slot(controller: u8, address: u8) -> Option<String> {
    let position = address.checked_sub(0x50).filter(|position| *position < 4)?;
    let letter = char::from(b'A' + controller.min(1) * 2 + position / 2);
    Some(format!("{letter}{}", position % 2 + 1))
}

/// One populated memory channel.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Channel {
    controller: u8,
    index: u8,
    bus: u8,
    device: u8,
    /// The function holding the timings.
    function: u8,
    dimms: Vec<Option<Dimm>>,
}

impl Channel {
    fn label(&self) -> String {
        self.letter().map_or_else(|| format!("MC{}.{}", self.controller, self.index), String::from)
    }

    fn letter(&self) -> Option<char> {
        (self.index < 2).then(|| char::from(b'A' + self.controller * 2 + self.index))
    }

    /// `offset` in the function that carries this channel's latencies.
    fn read_latency(&self, offset: u32) -> Option<u32> {
        let function = self.function + 1;
        // The timing function's ID, one up.
        let (.., timing_id) = CHANNELS[usize::from(self.index)];
        let id = timing_id + 1;
        is_device(self.bus, self.device, function, id).then(|| config(self.bus, self.device, function, offset)).flatten()
    }

    /// One value for a module whose ranks agree, each rank's own otherwise.
    fn ranks(&self, slot: usize, value: impl Fn(u32) -> u32) -> Option<String> {
        let dimm = (*self.dimms.get(slot)?)?;
        let ranks: Vec<u32> = (0..dimm.ranks).map(value).collect();
        if ranks.contains(&0) {
            return None;
        }
        let same = ranks.windows(2).all(|pair| pair[0] == pair[1]);
        let texts: Vec<String> = ranks.iter().map(u32::to_string).collect();
        if same { texts.into_iter().next() } else { Some(texts.join("-")) }
    }

    fn round_trip(&self, slot: usize) -> Option<String> {
        let raw = self.read_latency(ROUND_TRIP + 4 * slot as u32)?;
        self.ranks(slot, |rank| (raw >> (8 * rank)) & 0x7f)
    }

    fn io_latency(&self, slot: usize) -> Option<String> {
        let raw = self.read_latency(IO_LATENCY)? >> (16 * slot);
        self.ranks(slot, |rank| (raw >> (4 * rank)) & 0xf)
    }

    fn read(&self, offset: u32) -> Option<u32> {
        config(self.bus, self.device, self.function, offset)
    }

    fn field(&self, field: Field) -> Option<u32> {
        let value = (self.read(field.offset)? >> field.start) & ((1 << field.width) - 1);
        (value >= field.minimum).then_some(value + field.add)
    }
}

/// `(device, population function and ID, timing function and ID)` per channel.
/// Both controllers repeat the same three, the second one two devices up.
const CHANNELS: [(u8, u8, u32, u8, u32); 3] =
    [(10, 0, 0x2040, 2, 0x2042), (10, 4, 0x2044, 6, 0x2046), (11, 0, 0x2048, 2, 0x204a)];

fn channels(buses: Buses) -> Vec<Channel> {
    let mut found = Vec::new();
    for controller in 0..2u8 {
        for (index, (device, population, population_id, function, timing_id)) in CHANNELS.into_iter().enumerate() {
            let (bus, device) = (buses.memory, device + 2 * controller);
            if !is_device(bus, device, population, population_id) || !is_device(bus, device, function, timing_id) {
                continue;
            }
            let dimms: Vec<Option<Dimm>> = (0..DIMMS_PER_CHANNEL)
                .map(|slot| config(bus, device, population, DIMM_POPULATION + 4 * slot).and_then(Dimm::decode))
                .collect();
            if dimms.iter().any(Option::is_some) {
                found.push(Channel { controller, index: index as u8, bus, device, function, dimms });
            }
        }
    }
    found
}

#[derive(Clone, Copy, Debug)]
struct Field {
    offset: u32,
    start: u32,
    width: u32,
    /// Below this the register is not a programmed timing.
    minimum: u32,
    /// What the encoding leaves out.
    add: u32,
}

const fn field(offset: u32, start: u32, width: u32) -> Field {
    Field { offset, start, width, minimum: 1, add: 0 }
}

const TCL: Field = field(TIMING_PRIMARY, 9, 5);
const TRCD: Field = field(TIMING_PRIMARY, 0, 5);
const TRP: Field = field(TIMING_PRIMARY, 27, 5);
const TRAS: Field = field(TIMING_PRIMARY, 19, 6);
const TCWL: Field = field(TIMING_PRIMARY, 14, 5);
const TRFC: Field = field(TIMING_REFRESH, 15, 10);
const TREFI: Field = field(TIMING_REFRESH, 0, 15);
/// Counted in units of 1024 clocks.
const TREFI_X9: Field = field(TIMING_REFRESH, 25, 7);

const SECONDARY: &[(&str, Field)] = &[
    ("tCWL", TCWL),
    ("tRRD_S", field(TIMING_ACTIVATE, 0, 4)),
    ("tRRD_L", field(TIMING_BANK_GROUP, 0, 4)),
    ("tFAW", field(TIMING_ACTIVATE, 16, 6)),
    ("tWR", field(TIMING_ACTIVATE, 24, 6)),
    ("tWTR_S", field(TIMING_ACTIVATE, 12, 4)),
    ("tWTR_L", field(TIMING_BANK_GROUP, 8, 4)),
    ("tRTP", field(TIMING_ACTIVATE, 4, 4)),
];

/// The register holds the clocks past the four a burst takes.
const CAS_TO_CAS: &[(&str, Field)] = &[
    ("tCCD_S", Field { offset: TIMING_TURNAROUND, start: 27, width: 3, minimum: 0, add: 4 }),
    ("tCCD_L", Field { offset: TIMING_BANK_GROUP, start: 16, width: 4, minimum: 0, add: 4 }),
    ("tCCD_L_WR", Field { offset: TIMING_BANK_GROUP, start: 24, width: 4, minimum: 0, add: 4 }),
];

const TURNAROUNDS: &[(&str, u32, &str)] = &[
    ("tRDRD_dr", 0, "Read to read, different rank on the same DIMM"),
    ("tRDRD_dd", 3, "Read to read, different DIMM"),
    ("tWRWR_dr", 6, "Write to write, different rank on the same DIMM"),
    ("tWRWR_dd", 9, "Write to write, different DIMM"),
    ("tWRRD_dr", 18, "Write to read, different rank on the same DIMM"),
    ("tWRRD_dd", 21, "Write to read, different DIMM"),
];

/// One reading for the set: a single value when every channel agrees, each
/// channel's own in order when they do not.
fn agreed(values: Vec<Option<String>>) -> Option<String> {
    if values.iter().all(Option::is_none) {
        return None;
    }
    let texts: Vec<String> = values.into_iter().map(|value| value.unwrap_or_else(|| "—".into())).collect();
    if texts.windows(2).all(|pair| pair[0] == pair[1]) { texts.into_iter().next() } else { Some(texts.join("/")) }
}

type Channels = Arc<Vec<Channel>>;

fn across(channels: &Channels, read: impl Fn(&Channel) -> Option<String>) -> Option<String> {
    match SELECTED.get() {
        Some(socket) => channels.iter().find(|channel| socket.holds(channel)).and_then(read),
        None => agreed(channels.iter().map(read).collect()),
    }
}

/// The same for a value each module has of its own.
fn across_modules(channels: &Channels, read: impl Fn(&Channel, usize) -> Option<String>) -> Option<String> {
    across(channels, |channel| match SELECTED.get() {
        Some(socket) => read(channel, socket.dimm),
        None => {
            let mut values: Vec<String> = (0..channel.dimms.len()).filter_map(|slot| read(channel, slot)).collect();
            values.dedup();
            (!values.is_empty()).then(|| values.join(","))
        }
    })
}

fn command_rate(channel: &Channel) -> Option<String> {
    match channel.read(TIMING_ACTIVATE)? >> 30 {
        0 => Some("1T".into()),
        2 => Some("2T".into()),
        3 => Some("3T".into()),
        _ => None,
    }
}

/// CWL as the controller last programmed it into the DRAM.
fn mr2_cwl(raw: u32) -> Option<u32> {
    [9, 10, 11, 12, 14, 16, 18, 20].get(((raw >> 3) & 7) as usize).copied()
}

fn cycles_ns(cycles: u32, mclk: f64) -> String {
    format!("{:.1} ns", f64::from(cycles) * 1000.0 / mclk)
}

type TerminationText = fn(Termination) -> Option<String>;

const TERMINATIONS: [(&str, TerminationText); 3] =
    [("RTT WR", Termination::write), ("RTT NOM", Termination::nominal), ("RTT PARK", Termination::park)];

/// One value for a module whose ranks agree, each rank's own otherwise.
fn termination(channel: &Channel, slot: usize, read: TerminationText) -> Option<String> {
    (*channel.dimms.get(slot)?)?;
    let label = format!("{}{}", channel.letter()?, slot + 1);
    let mut ranks: Vec<String> =
        x299_training::modules(&module_serials()).get(&label)?.ranks.iter().map(|&rank| read(rank)).collect::<Option<_>>()?;
    ranks.dedup();
    Some(ranks.join(" / "))
}

/// The span of VREF DQ steps over the selected module's chips, or all of them.
fn reference_steps() -> Option<String> {
    let modules = x299_training::modules(&module_serials());
    let wanted = SELECTED.get().map(|socket| {
        format!("{}{}", char::from(b'A' + socket.controller * 2 + socket.index), socket.dimm + 1)
    });
    let spans: Vec<(u8, u8)> = modules
        .iter()
        .filter(|(slot, _)| wanted.as_ref().is_none_or(|wanted| wanted == *slot))
        .map(|(_, module)| module.reference)
        .collect::<Option<_>>()?;
    let (low, high) = (spans.iter().map(|span| span.0).min()?, spans.iter().map(|span| span.1).max()?);
    Some(if low == high { low.to_string() } else { format!("{low}–{high}") })
}

fn timing_rows(channels: &Channels, mclk: Option<f64>) -> Vec<Row> {
    let row = |name: &str, category: &str, column: &str, read: Box<dyn Fn(&Channel) -> Option<String> + Send + Sync>| {
        let channels = channels.clone();
        Row::new(name, category, "Timings", column).with_lazy(move || across(&channels, &read))
    };
    let number = |name: &str, category: &str, column: &str, field: Field| {
        row(name, category, column, Box::new(move |channel| channel.field(field).map(|value| value.to_string())))
    };
    let mut rows = vec![
        number("tCL", "Primary", "Left", TCL),
        number("tRCD", "Primary", "Left", TRCD),
        number("tRP", "Primary", "Left", TRP),
        number("tRAS", "Primary", "Left", TRAS),
        row("tRC", "Primary", "Left", Box::new(|channel| Some((channel.field(TRAS)? + channel.field(TRP)?).to_string())))
            .with_display_name("tRC (tRAS + tRP)"),
        row("CR", "Primary", "Left", Box::new(command_rate)),
    ];
    if let Some(mclk) = mclk {
        rows.push(row("CAS Latency", "Primary", "Left", Box::new(move |channel| {
            channel.field(TCL).map(|cycles| format!("{:.2} ns", f64::from(cycles) * 1000.0 / mclk))
        })));
    }
    rows.extend(SECONDARY.iter().map(|&(name, field)| number(name, "Secondary", "Left", field)));
    rows.push(number("tRFC", "Refresh timings", "Right", TRFC));
    rows.push(number("tREFI", "Refresh timings", "Right", TREFI));
    rows.push(
        row("tREFIx9", "Refresh timings", "Right", Box::new(|channel| {
            channel.field(TREFI_X9).map(|value| (value * 1024).to_string())
        })),
    );
    if let Some(mclk) = mclk {
        for (name, field) in [("tRFCns", TRFC), ("tREFIns", TREFI)] {
            rows.push(row(name, "Refresh timings", "Right", Box::new(move |channel| {
                channel.field(field).map(|cycles| cycles_ns(cycles, mclk))
            })));
        }
    }
    rows.extend(CAS_TO_CAS.iter().map(|&(name, field)| number(name, "CAS to CAS", "Right", field)));
    for (name, description, read) in [
        ("RTL", "Round-trip latency, in clocks", Channel::round_trip as fn(&Channel, usize) -> Option<String>),
        ("IOL", "I/O latency, in clocks", Channel::io_latency),
    ] {
        let channels = channels.clone();
        rows.push(
            Row::new(name, "Round trip", "Timings", "Right")
                .with_lazy(move || across_modules(&channels, read))
                .with_extra("search_alias", Extra::Str(description.into()))
                .with_extra(
                    "advanced_details",
                    Extra::Str(format!("{description}. Channels A to D in order; select a module for its own value.")),
                ),
        );
    }
    for (name, read) in TERMINATIONS {
        let channels = channels.clone();
        rows.push(
            Row::new(name, "RTT", "Timings", "Right")
                .with_lazy(move || across_modules(&channels, |channel, slot| termination(channel, slot, read)))
                .with_extra(
                    "advanced_details",
                    Extra::Str("As the firmware saved it when it last trained the memory. The DRAM's own registers cannot be read back.".into()),
                ),
        );
    }
    rows.push(
        Row::new("VREF DQ Step", "RTT", "Timings", "Right")
            .with_lazy(reference_steps)
            .with_extra("hide_when_blank", Extra::Bool(true))
            .with_extra(
                "advanced_details",
                Extra::Str("The lowest and highest reference the firmware trained over the module's chips. One step is 0.65 % of the DRAM voltage. The starting point is not known, so compare steps, not percentages.".into()),
            ),
    );
    rows.push(number("tCKE", "Power down", "Right", field(TIMING_ACTIVATE, 8, 4)));
    rows.extend(TURNAROUNDS.iter().map(|&(name, start, description)| {
        number(name, "Tertiary", "Right", Field { offset: TIMING_TURNAROUND, start, width: 3, minimum: 0, add: 0 })
            .with_extra("search_alias", Extra::Str(description.into()))
            .with_extra("advanced_details", Extra::Str(format!("{description}. Register value, as MemTweakIt shows it.")))
    }));
    rows
}

/// The IMC page, set out as the desktop chipsets' is: a section to a subject, a
/// setting to a row, and every channel's value in the one row. Selecting a module
/// narrows each row to it. Names are looked up across pages and Timings has some of these
/// already, so each name here starts with the page's.
fn controller_rows(buses: Buses, channels: &Channels) -> Vec<Row> {
    let row = |label: &str, category: &str, column: &str| {
        Row::new(format!("IMC {label}"), category, "IMC", column).with_display_name(label)
    };
    let shared = |label: &str, category: &str, column: &str, read: fn(&Channel) -> Option<String>| {
        let channels = channels.clone();
        row(label, category, column).with_lazy(move || across(&channels, read))
    };
    let module = |label: &str, category: &str, column: &str, read: fn(&Channel, usize) -> Option<String>| {
        let channels = channels.clone();
        row(label, category, column).with_lazy(move || across_modules(&channels, read))
    };
    fn number(channel: &Channel, field: Field) -> Option<String> {
        channel.field(field).map(|value| value.to_string())
    }
    fn dimm(channel: &Channel, slot: usize) -> Option<Dimm> {
        channel.dimms.get(slot).copied().flatten()
    }

    let own = channels.clone();
    let mut rows = vec![
        row("VREF DQ Step", "VREF", "Left").with_lazy(reference_steps).with_extra("hide_when_blank", Extra::Bool(true)),
        shared("CMD Stretch", "Command", "Left", command_rate),
        shared("tCWL", "Command", "Left", |channel| number(channel, TCWL)),
        shared("tCWL in MR2", "Command", "Left", |channel| Some(mr2_cwl(channel.read(MR2_SHADOW)?)?.to_string()))
            .with_extra("advanced_details", Extra::Str("The write latency the controller last sent the DRAM. It should equal tCWL.".into())),
        shared("tREFI", "Refresh", "Left", |channel| number(channel, TREFI)),
        shared("tREFIx9", "Refresh", "Left", |channel| channel.field(TREFI_X9).map(|value| (value * 1024).to_string())),
        shared("tRFC", "Refresh", "Left", |channel| number(channel, TRFC)),
    ];
    if let Some(mode) = config(buses.memory, 10, 0, MEMORY_TECHNOLOGY) {
        rows.push(row("Error Correction", "Features", "Left").with_value(if mode & 4 != 0 { "Enabled" } else { "Disabled" }));
        rows.push(row("Page Policy", "Features", "Left").with_value(if mode & 1 != 0 { "Closed" } else { "Open" }));
    }
    rows.push(row("Channel", "Modules", "Right").with_lazy(move || match SELECTED.get() {
        Some(socket) => own.iter().find(|channel| socket.holds(channel)).map(Channel::label),
        None => Some(own.iter().map(Channel::label).collect::<Vec<_>>().join(", ")),
    }));
    rows.push(module("Size", "Modules", "Right", |channel, slot| Some(format!("{} GB", dimm(channel, slot)?.capacity_gb))));
    rows.push(module("Ranks", "Modules", "Right", |channel, slot| Some(dimm(channel, slot)?.ranks.to_string())));
    rows.push(module("Chip Width", "Modules", "Right", |channel, slot| Some(format!("x{}", dimm(channel, slot)?.width))));
    rows.push(module("Row Bits", "Modules", "Right", |channel, slot| Some(dimm(channel, slot)?.rows.to_string())));
    rows.push(module("Column Bits", "Modules", "Right", |channel, slot| Some(dimm(channel, slot)?.columns.to_string())));
    for (name, read) in TERMINATIONS {
        let channels = channels.clone();
        rows.push(
            row(name, "RTT", "Right").with_lazy(move || across_modules(&channels, |channel, slot| termination(channel, slot, read))),
        );
    }
    rows.push(module("RTL", "Round trip", "Right", Channel::round_trip));
    rows.push(module("IOL", "Round trip", "Right", Channel::io_latency));
    rows
}

/// Watts from one free-running energy counter; nothing on the first sample.
fn power_row(name: &str, buses: Buses, function: (u8, u32), register: u32) -> Row {
    let last: Mutex<Option<(u32, Instant)>> = Mutex::new(None);
    Row::new(name, "Thermal & Power", sensors::SENSOR_TAB, "Left")
        .with_lazy(move || {
            let unit = decode_units(pcu(buses, PCU_POWER, POWER_UNITS)?).energy;
            let sample = (pcu(buses, function, register)?, Instant::now());
            let (previous, taken) = last.lock().unwrap_or_else(|e| e.into_inner()).replace(sample)?;
            let seconds = sample.1.duration_since(taken).as_secs_f64();
            if seconds > MAX_SAMPLE_AGE_S {
                return None;
            }
            validate_power(energy_rate(previous, sample.0, seconds, unit)?).map(|watts| format!("{watts:.1} W"))
        })
        .live()
}

fn power_and_temperature_rows(buses: Buses) -> Vec<Row> {
    let info = |name| Row::new(name, "Processor", "System Info", "Left");
    let mut rows = Vec::new();
    if let (Some(sku), Some(units)) = (pcu(buses, PCU_POWER, PACKAGE_POWER_SKU), pcu(buses, PCU_POWER, POWER_UNITS)) {
        rows.push(info("TDP").with_value(format!("{:.0} W", f64::from(sku & 0x7fff) * decode_units(units).power)));
        if let Some(most) = pcu(buses, PCU_POWER, PACKAGE_POWER_SKU + 4).map(|raw| raw & 0x7fff).filter(|&raw| raw > 0) {
            rows.push(info("Max Power").with_value(format!("{:.0} W", f64::from(most) * decode_units(units).power)));
        }
    }
    if let Some(target) = pcu(buses, PCU_POWER, TEMPERATURE_TARGET).map(|raw| (raw >> 16) & 0xff).filter(|t| (50..=125).contains(t)) {
        rows.push(info("Tjmax").with_value(format!("{target} °C")));
    }
    rows.push(
        Row::new("CPU Package Temp", "Thermal & Power", sensors::SENSOR_TAB, "Right")
            .with_lazy(move || {
                let celsius = pcu(buses, PCU_POWER, PACKAGE_TEMPERATURE)? & 0xff;
                (1..=125).contains(&celsius).then(|| format!("{celsius} °C"))
            })
            .live(),
    );
    rows.push(power_row("CPU Package Power", buses, PCU_POWER, PACKAGE_ENERGY));
    rows.push(power_row("DRAM Power", buses, PCU_DRAM, DRAM_ENERGY).with_extra(
        "advanced_details",
        Extra::Str("Counted in the package's energy unit. That is inferred: eight idle dual-rank modules read 9.8 W with it, and 2.4 W, less than their chips' standby draw, with the 15.3 µJ Linux uses for this processor's server models.".into()),
    ));
    rows
}

#[cfg(target_arch = "x86_64")]
fn vector_instructions() -> Option<String> {
    let mut names = Vec::new();
    if is_x86_feature_detected!("avx2") {
        names.push("AVX2");
    }
    if is_x86_feature_detected!("fma") {
        names.push("FMA3");
    }
    if is_x86_feature_detected!("avx512f") {
        names.push(if is_x86_feature_detected!("avx512vnni") { "AVX-512 VNNI" } else { "AVX-512" });
    }
    (!names.is_empty()).then(|| names.join(", "))
}

#[cfg(not(target_arch = "x86_64"))]
fn vector_instructions() -> Option<String> {
    None
}

pub(crate) fn build_timings() -> Vec<Row> {
    let buses = buses();
    let channels: Channels = Arc::new(buses.map(channels).unwrap_or_default());
    let ratio = buses.and_then(|buses| pcu(buses, PCU_CLOCK, MEMORY_RATIO)).map(|raw| raw & 0x3f).filter(|&ratio| ratio > 0);
    let mclk = ratio.map(|ratio| f64::from(ratio) * 200.0 / 3.0);
    let info = |name: &str, category: &str, column: &str| Row::new(name, category, "System Info", column);
    let capacity: u64 = channels.iter().flat_map(|channel| channel.dimms.iter().flatten()).map(|dimm| dimm.capacity_gb).sum();
    let slots_used = channels.iter().flat_map(|channel| channel.dimms.iter()).filter(|dimm| dimm.is_some()).count();
    let count = channels.len();
    let selected = channels.clone();
    let mode = move || identity::channel_layout_name(count, Some(Platform::X299Ddr4));
    let capacity = move || Some(if capacity > 0 { format!("{capacity} GB") } else { identity::get_total_physical_memory(Platform::X299Ddr4) });

    let mut rows = vec![
        info("Platform", "General", "Left").with_value("Intel X299 DDR4"),
        info("Read Status", "General", "Left").with_value(if channels.is_empty() {
            "Memory controller readings unavailable"
        } else {
            "DDR4 channels detected"
        }),
        info("OS", "General", "Left").with_lazy(identity::get_os_edition),
        info("OS Version", "General", "Left").with_lazy(identity::get_os_version),
        info("CPU", "Processor", "Left").with_lazy(identity::cpu_name_from_wmi),
        info("Cores / Threads", "Processor", "Left").with_lazy(identity::cpu_cores_threads_from_wmi),
        info("Microcode", "Processor", "Left").with_lazy(|| Some(identity::get_microcode())),
        info("CPU Signature", "Processor", "Left").with_lazy(identity::get_cpu_signature),
        info("Code Name", "Processor", "Left").with_lazy(identity::get_cpu_codename),
        info("Package", "Processor", "Left").with_value("LGA2066"),
        info("Technology", "Processor", "Left").with_lazy(identity::get_cpu_technology),
        info("Vector Instructions", "Processor", "Left").with_lazy(vector_instructions),
        info("Chipset", "Motherboard", "Left").with_lazy(identity::get_chipset_name),
        info("Southbridge", "Motherboard", "Left").with_lazy(identity::get_southbridge_name),
        info("Manufacturer", "Motherboard", "Left").with_lazy(|| Some(identity::get_board_manufacturer())),
        info("Model", "Motherboard", "Left").with_lazy(identity::get_motherboard_name),
        info("Board Revision", "Motherboard", "Left").with_lazy(identity::get_motherboard_version),
        info("LPCIO", "Motherboard", "Left").with_lazy(identity::get_lpcio_name),
        info("BIOS", "Motherboard", "Left").with_lazy(|| Some(identity::get_bios_version())),
        info("BIOS Date", "Motherboard", "Left").with_lazy(identity::get_bios_date),
        info("Memory Type", "Memory", "Right").with_value("DDR4"),
        info("Channels", "Memory", "Right").with_lazy(mode),
        info("Slots Used", "Memory", "Right").with_lazy(move || {
            identity::get_slots_used().or_else(|| (slots_used > 0).then(|| slots_used.to_string()))
        }),
        info("Memory Capacity", "Memory", "Right").with_lazy(capacity),
        info("Peak Bandwidth", "Memory", "Right").with_lazy(move || {
            // Eight bytes on both clock edges of every channel.
            mclk.filter(|_| count > 0).map(|mhz| format!("{:.1} GB/s", mhz * 2.0 * 8.0 * count as f64 / 1000.0))
        }),
        info("Configured DRAM Voltage", "Memory", "Right").with_lazy(z270::configured_dram_voltage),
        info("DRAM Frequency", "Clocks", "Right").with_lazy(move || mclk.map(|mhz| format!("{:.0} MT/s", (mhz * 2.0).floor()))),
        info("MCLK", "Clocks", "Right").with_lazy(move || mclk.map(|mhz| format!("{mhz:.1} MHz"))),
        info("FSB:DRAM", "Clocks", "Right")
            .with_lazy(move || ratio.map(|ratio| format!("1:{ratio}")))
            .with_extra("search_alias", Extra::Str("DRAM Ratio".into()))
            .with_extra(
                "advanced_details",
                Extra::Str("The controller's memory multiplier, written as CPU-Z and ASRock Timing Configurator write it here. It counts steps of 66.67 MHz.".into()),
            ),
        info("GPU", "Graphics", "Right").with_lazy(identity::get_gpu_name),
        // The SPD page shows the system beside each module.
        Row::new("Channels", "Memory", "SPD", "Left").with_lazy(mode),
        Row::new("Memory Capacity", "Memory", "SPD", "Left").with_lazy(capacity),
        Row::new("Timings Capacity", "General", "Timings", "Left").with_display_name("Capacity").with_lazy(move || {
            let Some(socket) = SELECTED.get() else { return capacity() };
            let dimm = selected.iter().find(|channel| socket.holds(channel))?.dimms.get(socket.dimm).copied().flatten()?;
            Some(format!("{} GB", dimm.capacity_gb))
        }),
        Row::new("Timings Channels", "General", "Timings", "Left").with_display_name("Channels").with_lazy(move || {
            match SELECTED.get() {
                Some(socket) => Some(format!("Channel {}", char::from(b'A' + socket.controller * 2 + socket.index))),
                None => mode(),
            }
        }),
    ];
    let shared = channels.clone();
    rows.push(info("CMD Stretch", "Memory", "Right").with_display_name("Command Rate").with_lazy(move || across(&shared, command_rate)));
    // CPUID leaves the crystal out here, and it is not the same across the family.
    rows.extend(z270::cpu_identification_rows(None));
    rows.extend(z270::graphics_rows(Vec::new()));
    if !channels.is_empty() {
        rows.extend(timing_rows(&channels, mclk));
    }
    if let Some(buses) = buses {
        rows.extend(controller_rows(buses, &channels));
        rows.extend(power_and_temperature_rows(buses));
    }
    rows.push(
        Row::new("PCH Temp", "Thermal & Power", sensors::SENSOR_TAB, "Right")
            .with_lazy(|| z270::pch_temperature_text(|offset| pci_config_dword(20, 2, offset, 0)))
            .with_extra("hide_when_blank", Extra::Bool(true))
            .live(),
    );
    rows.extend(sensors::x299_live_rows());
    group_system_info(&mut rows);
    rows
}

/// A section is a run of rows, so rows added to one later are moved up to it.
fn group_system_info(rows: &mut Vec<Row>) {
    // Line sizes and set counts would push the page past a 1080-line screen.
    rows.retain(|row| row.category != "CPU Cache Geometry");
    let mut order: Vec<String> = Vec::new();
    for row in rows.iter().filter(|row| row.tab == "System Info") {
        if !order.contains(&row.category) {
            order.push(row.category.clone());
        }
    }
    rows.sort_by_key(|row| match row.tab.as_str() {
        "System Info" => order.iter().position(|category| *category == row.category),
        _ => Some(order.len()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_identity::set_thread_config_space;
    use std::collections::HashMap;

    // The registers read on the MSI X299 PRO: Core i9-10900X, 8 x 32 GB
    // DDR4-2666 at 19-19-19-43 2T, with the third channel of each controller
    // empty.
    fn bench() -> HashMap<(u8, u8, u8, u32), u32> {
        let mut space = HashMap::from([
            ((0, 8, 2, 0), 0x2016_8086),
            ((0, 8, 2, 0xcc), 0xb264_1600),
            ((0x16, 30, 0, 0), 0x2080_8086),
            ((0x16, 30, 0, 0x80), 0x01f0_0528),
            ((0x16, 30, 0, 0x84), 0x0000_0b58),
            ((0x16, 30, 0, 0x8c), 0x000a_0e03),
            ((0x16, 30, 0, 0xc8), 0x0000_002b),
            ((0x16, 30, 0, 0xe4), 0x0064_0a00),
            ((0x16, 30, 1, 0), 0x2081_8086),
            ((0x16, 30, 1, 0x98), 0x14),
        ]);
        for controller in [0, 2] {
            for (device, population, population_id, function, id) in CHANNELS {
                let device = device + controller;
                let populated = device < 11 || device == 12;
                space.insert((0x64, device, population, 0), population_id << 16 | INTEL);
                space.insert((0x64, device, function, 0), id << 16 | INTEL);
                // 61 on each controller's first channel and 63 on its second, with
                // the two ranks a slot leaves empty at the reset value.
                let trip = if device & 1 == 0 && population == 0 { 0x0b0b_3d3d } else { 0x0b0b_3f3f };
                space.insert((0x64, device, function + 1, 0), (id + 1) << 16 | INTEL);
                for (offset, value) in [(0x80, trip), (0x84, trip), (0x8c, 0x0066_0066)] {
                    space.insert((0x64, device, function + 1, offset), value);
                }
                for slot in [0x80, 0x84] {
                    space.insert((0x64, device, population, slot), if populated { 0x000c_9194 } else { 0x000f_000c });
                }
                let timings = if populated {
                    [0x995c_a613, 0x949c_47a4, 0x0045_26d2, 0xb76f_28a0, 0x0304_0030, 0x0303_0a07]
                } else {
                    [0x50e1_d40a, 0x0c60_63a5, 0x0249_2492, 0x1240_062c, 0x0002_0018, 0x0000_0605]
                };
                for (offset, value) in [0x200, 0x204, 0x208, 0x214, 0x21c, 0x2a0].into_iter().zip(timings) {
                    space.insert((0x64, device, function, offset), value);
                }
            }
        }
        space
    }

    fn install(space: HashMap<(u8, u8, u8, u32), u32>) {
        set_thread_config_space(Some(Box::new(move |device, function, offset, bus| {
            space.get(&(bus, device, function, offset)).copied().or(Some(u32::MAX))
        })));
    }

    fn value(rows: &[Row], name: &str) -> String {
        let row = rows.iter().find(|row| row.name == name).unwrap_or_else(|| panic!("no {name} row"));
        row.value.as_ref().unwrap().resolve("N/A")
    }

    #[test]
    fn the_bench_timings_match_cpu_z() {
        install(bench());
        let channels = Arc::new(channels(buses().unwrap()));
        assert_eq!(root_buses(), [0, 0x16, 0x64, 0xb2]);
        assert_eq!(channels.len(), 4, "the empty third channels are left out");
        let rows = timing_rows(&channels, Some(4000.0 / 3.0));
        for (name, expected) in [
            ("tCL", "19"), ("tRCD", "19"), ("tRP", "19"), ("tRAS", "43"), ("tRC", "62"), ("CR", "2T"),
            ("tCWL", "18"), ("tRRD_S", "4"), ("tRRD_L", "7"), ("tFAW", "28"), ("tWR", "20"),
            ("tWTR_S", "4"), ("tWTR_L", "10"), ("tRTP", "10"), ("tCKE", "7"),
            ("tRFC", "734"), ("tREFI", "10400"), ("tREFIx9", "93184"), ("tRFCns", "550.5 ns"), ("tREFIns", "7800.0 ns"),
            ("tCCD_S", "4"), ("tCCD_L", "7"), ("tCCD_L_WR", "7"), ("tRDRD_dr", "2"), ("tWRRD_dd", "2"),
        ] {
            assert_eq!(value(&rows, name), expected, "{name}");
        }
        set_thread_config_space(None);
    }

    #[test]
    fn a_channel_that_differs_is_shown_rather_than_hidden() {
        let mut space = bench();
        space.insert((0x64, 12, 2, 0x200), 0x995c_a813); // tCL 20
        install(space);
        let channels = Arc::new(channels(buses().unwrap()));
        assert_eq!(value(&timing_rows(&channels, None), "tCL"), "19/19/20/19");
        assert_eq!(value(&timing_rows(&channels, None), "tRCD"), "19");
        set_thread_config_space(None);
    }

    /// ASRock Timing Configurator 4.1.5 on the same boot: RTL 61, 61, 63, 63, 61,
    /// 61, 63, 63 and IOL 6 for A1 to D2.
    #[test]
    fn round_trip_latencies_match_asrock_timing_configurator() {
        install(bench());
        let channels = Arc::new(channels(buses().unwrap()));
        let rows = timing_rows(&channels, Some(4000.0 / 3.0));
        assert_eq!(value(&rows, "RTL"), "61/63/61/63");
        assert_eq!(value(&rows, "IOL"), "6");
        assert_eq!(value(&rows, "CAS Latency"), "14.25 ns");
        for (slot, expected) in ["A1", "A2", "B1", "B2", "C1", "C2", "D1", "D2"].into_iter().zip([61, 61, 63, 63, 61, 61, 63, 63]) {
            select_module(Some(slot));
            assert_eq!((value(&rows, "RTL"), value(&rows, "IOL")), (expected.to_string(), "6".into()), "{slot}");
        }
        select_module(None);
        set_thread_config_space(None);
    }

    #[test]
    fn a_selected_module_shows_its_own_channel_and_latencies() {
        let mut space = bench();
        space.insert((0x64, 12, 2, 0x200), 0x995c_a813); // tCL 20 on channel C
        space.insert((0x64, 12, 3, 0x84), 0x0b0b_3e40); // C2's ranks differ
        install(space);
        let channels = Arc::new(channels(buses().unwrap()));
        let rows = timing_rows(&channels, None);
        assert_eq!(value(&rows, "RTL"), "61/63/61,64-62/63");
        for (slot, tcl, trip) in [("A1", "19", "61"), ("C1", "20", "61"), ("C2", "20", "64-62"), ("D2", "19", "63")] {
            select_module(Some(slot));
            assert_eq!((value(&rows, "tCL"), value(&rows, "RTL")), (tcl.into(), trip.into()), "{slot}");
        }
        select_module(Some("E1"));
        assert_eq!(value(&rows, "tCL"), "19/19/20/19", "a label that is not a slot selects nothing");
        select_module(None);
        set_thread_config_space(None);
    }

    #[test]
    fn the_imc_page_has_one_row_for_each_setting() {
        let mut space = bench();
        space.insert((0x64, 12, 2, 0x200), 0x995d_2613); // tCWL 20 on channel C, which its MR2 lacks
        install(space);
        let channels = Arc::new(channels(buses().unwrap()));
        let rows = controller_rows(buses().unwrap(), &channels);
        let labels: Vec<&str> = rows.iter().map(|row| row.label()).collect();
        let distinct: std::collections::BTreeSet<&str> = labels.iter().copied().collect();
        assert_eq!(labels.len(), distinct.len(), "{labels:?}");
        for (name, all, stick) in [
            ("Channel", "A, B, C, D", "C"), ("Size", "32 GB", "32 GB"), ("Ranks", "2", "2"), ("Chip Width", "x8", "x8"),
            ("Row Bits", "17", "17"), ("CMD Stretch", "2T", "2T"), ("tCWL", "18/18/20/18", "20"), ("tCWL in MR2", "18", "18"),
            ("tRFC", "734", "734"), ("tREFIx9", "93184", "93184"), ("RTL", "61/63/61/63", "61"), ("IOL", "6", "6"),
        ] {
            select_module(None);
            assert_eq!(value(&rows, &format!("IMC {name}")), all, "{name}");
            select_module(Some("C2"));
            assert_eq!(value(&rows, &format!("IMC {name}")), stick, "{name} on C2");
        }
        select_module(None);
        set_thread_config_space(None);
    }

    #[test]
    fn spd_addresses_follow_the_slots() {
        let slots: Vec<String> = [0, 1].into_iter().flat_map(|c| (0x50..0x54).filter_map(move |a| spd_slot(c, a))).collect();
        assert_eq!(slots, ["A1", "A2", "B1", "B2", "C1", "C2", "D1", "D2"]);
        assert_eq!(spd_slot(0, 0x54), None);
    }

    #[test]
    fn dimm_geometry_and_the_mr2_shadow_decode() {
        let dimm = Dimm::decode(0x000c_9194).unwrap();
        assert_eq!(dimm, Dimm { capacity_gb: 32, ranks: 2, width: 8, rows: 17, columns: 10 });
        assert_eq!(Dimm::decode(0x000f_000c), None);
        assert_eq!(mr2_cwl(0x0304_0030), Some(18));
    }

    #[test]
    fn nothing_is_read_from_a_processor_without_this_controller() {
        install(HashMap::from([((0, 8, 2, 0), 0x1911_8086), ((0, 8, 2, 0xcc), 0xb264_1600)]));
        assert_eq!(buses(), None);
        // Bus numbers that point at something else find no channels.
        install(HashMap::from([((0, 8, 2, 0), 0x2016_8086), ((0, 8, 2, 0xcc), 0xb264_1600)]));
        assert!(channels(buses().unwrap()).is_empty());
        set_thread_config_space(None);
    }

    #[test]
    fn each_system_info_section_is_one_run() {
        let mut rows = vec![
            Row::new("CPU", "Processor", "System Info", "Left"),
            Row::new("tCL", "Primary", "Timings", "Left"),
            Row::new("MCLK", "Clocks", "System Info", "Right"),
            Row::new("TDP", "Processor", "System Info", "Left"),
        ];
        group_system_info(&mut rows);
        assert_eq!(rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(), ["CPU", "TDP", "MCLK", "tCL"]);
    }

    #[test]
    fn power_limits_and_temperature_use_the_units_register() {
        install(bench());
        let rows = power_and_temperature_rows(buses().unwrap());
        assert_eq!(value(&rows, "TDP"), "165 W");
        assert_eq!(value(&rows, "Max Power"), "363 W");
        assert_eq!(value(&rows, "Tjmax"), "100 °C");
        assert_eq!(value(&rows, "CPU Package Temp"), "43 °C");
        set_thread_config_space(None);
    }
}
