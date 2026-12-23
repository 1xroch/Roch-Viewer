//! What the firmware sent the DRAM on X299: on-die termination and VREF DQ.
//!
//! The memory controller does not keep it. The mode registers it is written to
//! are inside the DRAM and cannot be read back, and nothing in the controller's
//! own registers followed a change of RTT NOM. Intel's memory initialisation
//! code does save what it trained, for the next fast boot, in the UEFI variables
//! `MemoryConfig0` upwards. Each is compressed by itself with the algorithm the
//! UEFI specification describes; unpacked and joined they are one structure
//! with a record for every slot in order, holding that module's serial and then
//! a block per rank.
//!
//! Four words of the rank block are the terminations, each already in the bit
//! position its DDR4 mode register uses: WR as in MR2, PARK as in MR5, then NOM
//! twice (for reads and for writes) as in MR1. Found on an MSI X299 PRO by
//! setting every NOM to 60 Ω in the BIOS: all sixteen ranks then held that code
//! in both words. Setting every PARK to 120 Ω, and then every WR to 80 Ω, changed
//! that word of all sixteen and none of the others.
//!
//! On Auto that BIOS has NOM at 240 Ω for reads and 60 Ω for writes. The first word
//! is the one for reads: when it alone went to 60 Ω the controller's receive
//! references rose by seven and the DRAM's, which follow writes, did not move.
//!
//! After a channel's slots comes a byte for each chip of each rank: the DRAM's
//! VREF DQ, set chip by chip in MR6. RTT WR is what shows it, since it acts only
//! on writes. Strengthening it from 240 to 80 Ω raised these by four steps on
//! average and left the controller's receive references, which are elsewhere in
//! the same data and match its live registers, where they were (91.5 to 91.3).
//! Weakening PARK, which acts on both, lowered both. The step is 0.65 % of VDDQ in
//! either of MR6's ranges; which range bit 6 means here is not established, so no
//! percentage is given.
//!
//! SAFETY - this only reads variables. Nothing here can write one.

use std::collections::BTreeMap;

use crate::intel::intel_timings::formulas::{DDR4_RTT_NOM_PARK_FORMULA, DDR4_RTT_WR_LIVE_FORMULA, Table};
use crate::memo::Memo;

const VENDOR: &str = "{80DBD530-B74C-4F11-8C03-418665532831}";
const PARTS: usize = 16;
const RANK_STRIDE: usize = 240;
/// From the module's serial to the first rank's block, and in it.
const FIRST_RANK: usize = 56;
const PRESENT: usize = 2;
const TERMINATION: usize = 12;
/// From the serial of a channel's first module to its references: eighteen
/// bytes per rank, of which an x8 module without ECC uses eight, and room for
/// four ranks per slot.
const REFERENCES: usize = 0x1635;
const REFERENCE_STRIDE: usize = 18;
const CHIPS: usize = 8;

/// What was saved for one module.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Module {
    pub ranks: Vec<Termination>,
    /// The lowest and highest VREF DQ step of its chips.
    pub reference: Option<(u8, u8)>,
}

/// The resistance alone, for text that carries more than one.
fn ohms(text: &str) -> String {
    text.replace("0 RZQ OFF", "Off").split(" RZQ").next().unwrap_or(text).to_string()
}

/// One rank's termination, as mode register bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Termination {
    write: u16,
    park: u16,
    nominal_read: u16,
    nominal_write: u16,
}

fn named(table: Table, code: u16) -> Option<&'static str> {
    table.iter().find(|(value, _)| *value == u64::from(code)).map(|(_, text)| *text)
}

impl Termination {
    /// `None` where a word has bits its mode register field does not.
    fn decode(words: [u16; 4]) -> Option<Self> {
        let [write, park, nominal_read, nominal_write] = words;
        let valid = write & !0x0e00 == 0
            && write >> 9 <= 4
            && park & !0x01c0 == 0
            && (nominal_read | nominal_write) & !0x0700 == 0;
        valid.then_some(Termination { write, park, nominal_read, nominal_write })
    }

    pub(crate) fn write(self) -> Option<String> {
        named(DDR4_RTT_WR_LIVE_FORMULA, self.write >> 9).map(str::to_string)
    }

    pub(crate) fn park(self) -> Option<String> {
        named(DDR4_RTT_NOM_PARK_FORMULA, self.park >> 6).map(str::to_string)
    }

    pub(crate) fn nominal(self) -> Option<String> {
        let read = named(DDR4_RTT_NOM_PARK_FORMULA, self.nominal_read >> 8)?;
        let write = named(DDR4_RTT_NOM_PARK_FORMULA, self.nominal_write >> 8)?;
        // Short, so that the Summary does not have to grow for it.
        Some(if read == write { read.to_string() } else { format!("{} rd, {} wr", ohms(read), ohms(write)) })
    }
}

/// Every module's record by slot, read once: it is set at boot.
pub(crate) fn modules(serials: &BTreeMap<String, String>) -> BTreeMap<String, Module> {
    // Without serials there is nothing to find; a later read of them may succeed.
    if serials.is_empty() {
        return BTreeMap::new();
    }
    static CACHE: Memo<BTreeMap<String, Module>> = Memo::new();
    CACHE.get_or_init(|| saved_training().map(|data| decode(&data, serials)).unwrap_or_default())
}

/// `serials` is in slot order, and so are the records. Anything else -- a
/// module missing, one twice, one out of place -- means this is not the
/// structure it is taken for, and nothing is shown.
fn decode(data: &[u8], serials: &BTreeMap<String, String>) -> BTreeMap<String, Module> {
    let run = || {
        let mut found = BTreeMap::new();
        let mut channel: Option<(char, usize)> = None;
        let mut last = 0;
        for (slot, serial) in serials {
            let serial = serial_bytes(serial)?;
            let mut places = data.windows(4).enumerate().filter(|(_, window)| *window == serial).map(|(at, _)| at);
            let at = places.next().filter(|&at| at > last)?;
            if places.next().is_some() {
                return None;
            }
            last = at;
            let ranks: Vec<Termination> = (0..4).map_while(|rank| rank_block(data, at + FIRST_RANK + rank * RANK_STRIDE)).collect();
            if ranks.is_empty() {
                return None;
            }
            let mut label = slot.chars();
            let (letter, number) = (label.next()?, label.next()?.to_digit(10)? as usize);
            if number == 1 {
                channel = Some((letter, at));
            }
            let reference = channel
                .filter(|(own, _)| *own == letter)
                .and_then(|(_, first)| references(data, first + REFERENCES + (number - 1) * 4 * REFERENCE_STRIDE, ranks.len()));
            found.insert(slot.clone(), Module { ranks, reference });
        }
        Some(found)
    };
    run().unwrap_or_default()
}

fn serial_bytes(serial: &str) -> Option<[u8; 4]> {
    let value = (serial.len() == 8).then(|| u32::from_str_radix(serial, 16).ok()).flatten()?;
    (value != 0 && value != u32::MAX).then(|| value.to_be_bytes())
}

fn rank_block(data: &[u8], at: usize) -> Option<Termination> {
    let block = data.get(at..at + TERMINATION + 8)?;
    if block[PRESENT] != 1 {
        return None;
    }
    let word = |index: usize| u16::from_le_bytes([block[TERMINATION + 2 * index], block[TERMINATION + 2 * index + 1]]);
    Termination::decode([word(0), word(1), word(2), word(3)])
}

/// The span of the chips' steps, if every one reads as an MR6 value of one range.
fn references(data: &[u8], at: usize, ranks: usize) -> Option<(u8, u8)> {
    let mut codes = Vec::new();
    for rank in 0..ranks {
        codes.extend_from_slice(data.get(at + rank * REFERENCE_STRIDE..)?.get(..CHIPS)?);
    }
    let range = codes.first()? & 0x40;
    let steps: Vec<u8> = codes.iter().map(|code| code & 0x3f).collect();
    let valid = codes.iter().all(|code| *code != 0 && code & 0xc0 == range) && steps.iter().all(|step| *step <= 50);
    valid.then(|| Some((*steps.iter().min()?, *steps.iter().max()?))).flatten()
}

fn saved_training() -> Option<Vec<u8>> {
    let mut data = Vec::new();
    for part in 0..PARTS {
        let Some(packed) = firmware_variable(&format!("MemoryConfig{part}")) else { break };
        data.extend(unpack(&packed)?);
    }
    (!data.is_empty()).then_some(data)
}

#[cfg(windows)]
fn firmware_variable(name: &str) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::Win32::System::WindowsProgramming::GetFirmwareEnvironmentVariableW;
    use windows::core::{HSTRING, PCWSTR, w};

    // Reading a variable needs this privilege, which an administrator's token
    // carries switched off.
    // SAFETY: plain Win32 calls on this process's own token; every pointer
    // refers to a local that outlives its call, and the handle is closed.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token).ok()?;
        let mut privileges = TOKEN_PRIVILEGES { PrivilegeCount: 1, ..Default::default() };
        privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        if LookupPrivilegeValueW(PCWSTR::null(), w!("SeSystemEnvironmentPrivilege"), &mut privileges.Privileges[0].Luid).is_ok() {
            let _ = AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None);
        }
        let _ = CloseHandle(token);
    }
    let mut buffer = vec![0u8; 64 * 1024];
    // SAFETY: the buffer is as long as the size given.
    let read = unsafe {
        GetFirmwareEnvironmentVariableW(&HSTRING::from(name), &HSTRING::from(VENDOR), Some(buffer.as_mut_ptr().cast()), buffer.len() as u32)
    };
    buffer.truncate(read as usize);
    (read > 0).then_some(buffer)
}

#[cfg(target_os = "linux")]
fn firmware_variable(name: &str) -> Option<Vec<u8>> {
    let vendor = VENDOR.trim_matches(['{', '}']).to_ascii_lowercase();
    // Four bytes of attributes come first.
    std::fs::read(format!("/sys/firmware/efi/efivars/{name}-{vendor}")).ok()?.get(4..).map(<[u8]>::to_vec)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn firmware_variable(_name: &str) -> Option<Vec<u8>> {
    None
}

// --- UEFI decompression (UEFI specification, "Compression Algorithm
// Specification"): LZ77 whose literals, lengths and distances are Huffman coded
// per block, the code lengths themselves being Huffman coded.

/// More than the whole structure; a header asking for more is not one.
const LARGEST: usize = 1 << 20;
const LITERALS: usize = 510;

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn peek(&self, count: usize) -> u32 {
        (self.at..self.at + count).fold(0, |value, bit| {
            let byte = self.data.get(bit / 8).copied().unwrap_or(0);
            value << 1 | u32::from(byte >> (7 - bit % 8) & 1)
        })
    }

    fn take(&mut self, count: usize) -> u32 {
        let value = self.peek(count);
        self.at += count;
        value
    }
}

enum Code {
    /// A block that uses one symbol spends no bits on it.
    Only(u32),
    /// `(length, code, symbol)`, shortest first.
    Table(Vec<(usize, u32, u32)>),
}

impl Code {
    /// The canonical code for these lengths, if they make a complete one.
    fn from_lengths(lengths: &[u8]) -> Option<Self> {
        let (mut table, mut code, mut covered) = (Vec::new(), 0u32, 0u32);
        for length in 1..=16usize {
            for (symbol, _) in lengths.iter().enumerate().filter(|(_, own)| usize::from(**own) == length) {
                table.push((length, code, symbol as u32));
                code += 1;
                covered += 1 << (16 - length);
            }
            code <<= 1;
        }
        (covered == 1 << 16).then_some(Code::Table(table))
    }

    fn next(&self, bits: &mut Bits) -> Option<u32> {
        match self {
            Code::Only(symbol) => Some(*symbol),
            Code::Table(table) => {
                let ahead = bits.peek(16);
                let &(length, _, symbol) = table.iter().find(|(length, code, _)| ahead >> (16 - length) == *code)?;
                bits.at += length;
                Some(symbol)
            }
        }
    }
}

/// The short codes: of code lengths, and of distances. `pause` is where the
/// first has a two-bit count of zero lengths.
fn short_code(bits: &mut Bits, width: usize, pause: Option<usize>) -> Option<Code> {
    let count = bits.take(width) as usize;
    if count == 0 {
        return Some(Code::Only(bits.take(width)));
    }
    let mut lengths = Vec::new();
    while lengths.len() < count {
        let mut length = bits.take(3);
        if length == 7 {
            while bits.take(1) == 1 {
                length += 1;
                if length > 16 {
                    return None;
                }
            }
        }
        lengths.push(length as u8);
        if pause == Some(lengths.len()) {
            lengths.resize(lengths.len() + bits.take(2) as usize, 0);
        }
    }
    Code::from_lengths(&lengths)
}

fn literal_code(bits: &mut Bits, of_lengths: &Code) -> Option<Code> {
    let count = bits.take(9) as usize;
    if count == 0 {
        return Some(Code::Only(bits.take(9)));
    }
    let mut lengths = Vec::new();
    while lengths.len() < count {
        let zeros = match of_lengths.next(bits)? {
            0 => 1,
            1 => bits.take(4) as usize + 3,
            2 => bits.take(9) as usize + 20,
            length => {
                lengths.push((length - 2) as u8);
                continue;
            }
        };
        lengths.resize(lengths.len() + zeros, 0);
    }
    (lengths.len() <= LITERALS).then(|| Code::from_lengths(&lengths)).flatten()
}

fn unpack(source: &[u8]) -> Option<Vec<u8>> {
    let size = |at: usize| Some(u32::from_le_bytes(source.get(at..at + 4)?.try_into().ok()?) as usize);
    let (packed, whole) = (size(0)?, size(4)?);
    if whole > LARGEST {
        return None;
    }
    let mut bits = Bits { data: source.get(8..8 + packed)?, at: 0 };
    let mut out: Vec<u8> = Vec::with_capacity(whole);
    while out.len() < whole {
        let symbols = bits.take(16);
        if symbols == 0 || bits.at > packed * 8 {
            return None;
        }
        let of_lengths = short_code(&mut bits, 5, Some(3))?;
        let literals = literal_code(&mut bits, &of_lengths)?;
        let distances = short_code(&mut bits, 4, None)?;
        for _ in 0..symbols {
            let symbol = literals.next(&mut bits)?;
            if let Ok(byte) = u8::try_from(symbol) {
                out.push(byte);
            } else {
                let distance = match distances.next(&mut bits)? as usize {
                    code @ 0..=1 => code,
                    code => (1 << (code - 1)) + bits.take(code - 1) as usize,
                };
                for _ in 0..symbol - 253 {
                    out.push(*out.get(out.len().checked_sub(distance + 1)?)?);
                }
            }
            if out.len() >= whole {
                break;
            }
        }
    }
    (out.len() == whole).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `MemoryConfig2` of the X299 PRO bench: 135 bytes that hold 7680.
    const PACKED: &str = "\
7f000000001e00000067526db444ffdfdc8721c21da03016020c44341d86803863283424a342a93da2a78dd0746d4018\
35036a86d411ec22b8ed105407c68b5768b6b233ae3cb664cf35dad94fa7df1b4420a665aa78e3f10e176aa55fbe7bab\
b1963bb0d5369ebefbfcb24afbd27bd2e7d5771b4c3f284f3408000fa9000000000000007f0000";

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len() / 2).map(|at| u8::from_str_radix(&hex[2 * at..2 * at + 2], 16).unwrap()).collect()
    }

    #[test]
    fn a_saved_part_unpacks_to_its_stated_size() {
        let packed = bytes(PACKED);
        let data = unpack(&packed).unwrap();
        assert_eq!(data.len(), 7680);
        let hash = data.iter().fold(0u32, |hash, &byte| hash.wrapping_mul(31).wrapping_add(byte.into()));
        assert_eq!(hash, 0x81df_a231);
        assert_eq!(unpack(&packed[..60]), None, "a truncated variable");
        assert_eq!(unpack(&[0xff; 64]), None);
    }

    /// Two dual-rank modules, laid out as the bench's are.
    fn saved(words: [u16; 4]) -> Vec<u8> {
        let mut data = vec![0u8; 8000];
        for (at, serial) in [(100, 0x00a1_b2c2_u32), (1453, 0x00a1_b2e7)] {
            data[at..at + 4].copy_from_slice(&serial.to_be_bytes());
            for rank in 0..2 {
                let block = at + FIRST_RANK + rank * RANK_STRIDE;
                data[block + PRESENT] = 1;
                for (index, word) in words.iter().enumerate() {
                    data[block + TERMINATION + 2 * index..][..2].copy_from_slice(&word.to_le_bytes());
                }
            }
        }
        // A1 and A2 as read with PARK at 120 Ω.
        for (at, codes) in [
            (0, [0x58, 0x57, 0x56, 0x5a, 0x56, 0x57, 0x59, 0x58]),
            (18, [0x59, 0x58, 0x58, 0x59, 0x55, 0x58, 0x58, 0x59]),
            (72, [0x56, 0x57, 0x56, 0x59, 0x55, 0x56, 0x58, 0x56]),
            (90, [0x56, 0x57, 0x55, 0x5a, 0x55, 0x56, 0x57, 0x55]),
        ] {
            data[100 + REFERENCES + at..][..CHIPS].copy_from_slice(&codes);
        }
        data
    }

    fn serials(pairs: [(&str, &str); 2]) -> BTreeMap<String, String> {
        pairs.into_iter().map(|(slot, serial)| (slot.to_string(), serial.to_string())).collect()
    }

    const BENCH: [(&str, &str); 2] = [("A1", "00A1B2C2"), ("A2", "00A1B2E7")];

    #[test]
    fn a_termination_shortens_to_its_resistance() {
        assert_eq!(["240 RZQ", "60 RZQ/4", "0 RZQ OFF", "High-Z"].map(ohms), ["240", "60", "Off", "High-Z"]);
    }

    #[test]
    fn the_bench_with_nom_set_to_60_ohms() {
        let found = decode(&saved([0x0400, 0x0040, 0x0100, 0x0100]), &serials(BENCH));
        assert_eq!(found.keys().collect::<Vec<_>>(), ["A1", "A2"]);
        for Module { ranks, .. } in found.values() {
            assert_eq!(ranks.len(), 2);
            assert_eq!(ranks[0].nominal().as_deref(), Some("60 RZQ/4"));
            assert_eq!(ranks[0].park().as_deref(), Some("60 RZQ/4"));
            assert_eq!(ranks[0].write().as_deref(), Some("240 RZQ"));
        }
        assert_eq!((found["A1"].reference, found["A2"].reference), (Some((0x15, 0x1a)), Some((0x15, 0x1a))));
        // The bench on Auto.
        let auto = decode(&saved([0x0400, 0x0040, 0x0400, 0x0100]), &serials(BENCH));
        assert_eq!(auto["A1"].ranks[0].nominal().as_deref(), Some("240 rd, 60 wr"));
        // PARK alone set to 120 Ω.
        let weaker = decode(&saved([0x0400, 0x0080, 0x0100, 0x0100]), &serials(BENCH));
        assert_eq!(weaker["A2"].ranks[1].park().as_deref(), Some("120 RZQ/2"));
        assert_eq!(weaker["A2"].ranks[1].nominal().as_deref(), Some("60 RZQ/4"));
        // Then WR alone set to 80 Ω.
        let stronger = decode(&saved([0x0800, 0x0080, 0x0100, 0x0100]), &serials(BENCH));
        assert_eq!(stronger["A1"].ranks[0].write().as_deref(), Some("80 RZQ/3"));
        assert_eq!(stronger["A1"].ranks[0].park().as_deref(), Some("120 RZQ/2"));
        // An unset chip, or one in the other range, leaves the reference out.
        let mut odd = saved([0x0400, 0x0040, 0x0100, 0x0100]);
        for code in [0, 0x1a] {
            odd[100 + REFERENCES + 3] = code;
            assert_eq!(decode(&odd, &serials(BENCH))["A1"].reference, None);
        }
        let split = Termination::decode([0, 0, 0x0100, 0x0300]).unwrap();
        assert_eq!(split.nominal().as_deref(), Some("60 rd, 40 wr"));
    }

    #[test]
    fn a_structure_that_does_not_fit_shows_nothing() {
        let good = saved([0x0400, 0x0040, 0x0100, 0x0100]);
        let empty = BTreeMap::new();
        // Modules in the other order, one that is not there, and no serial.
        assert_eq!(decode(&good, &serials([("A1", "00A1B2E7"), ("A2", "00A1B2C2")])), empty);
        assert_eq!(decode(&good, &serials([("A1", "00A1B2C2"), ("A2", "00A1B2FF")])), empty);
        assert_eq!(decode(&good, &serials([("A1", "00A1B2C2"), ("A2", "0")])), empty);
        // The same serial twice.
        let mut twice = good.clone();
        twice[2900..2904].copy_from_slice(&0x00a1_b2c2_u32.to_be_bytes());
        assert_eq!(decode(&twice, &serials(BENCH)), empty);
        // Bits outside a field, and a WR code DDR4 does not define.
        assert_eq!(decode(&saved([0x0400, 0x0040, 0x0101, 0x0100]), &serials(BENCH)), empty);
        assert_eq!(decode(&saved([0x0e00, 0x0040, 0x0100, 0x0100]), &serials(BENCH)), empty);
    }
}
