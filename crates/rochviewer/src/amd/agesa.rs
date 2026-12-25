// Roch Viewer -- a read-only memory-controller and timing viewer.
// Copyright (C) 2026 Roch Studio
//
// This file follows ZenStates-Core and ZenTimings by irusanov
// (https://github.com/irusanov), both GPL-3.0. Register numbers, bit fields
// and the bounds applied to decoded values were taken from or checked against
// that work, and the comments below say where. Copyright in those parts
// remains with their authors; this file is distributed under the same licence
// they are, which is what makes that use permitted.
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

//! Read-only AGESA version discovery from mapped physical memory.
//!
//! Mirrors the ZenTimings / ZenStates approach: scan a fixed low-memory
//! window for the `AGESA!V9` / `AGESA!BB` markers and parse the printable
//! version string that follows (e.g. `ComboAm5PI 1.3.0.0`).

use std::sync::LazyLock;

use regex::Regex;

pub const AGESA_MARKERS: [&[u8]; 2] = [b"AGESA!V9", b"AGESA!BB"];
// ZenTimings scans 0x09000000 .. 0x09FFFFFF in 256 KiB chunks.
pub const DEFAULT_SCAN_START: u64 = 0x0900_0000;
pub const DEFAULT_SCAN_END: u64 = 0x0A00_0000;
pub const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;
/// How far each chunk is read past its end, so a marker and version string
/// that straddle the boundary are whole in one of them. The marker, the
/// separators after it and a "ComboAm5PI 1.2.0.3e Patch A" fit many times
/// over.
pub const CHUNK_OVERLAP: usize = 256;

const ALLOWED: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz .-";

fn allowed(byte: u8) -> bool {
    ALLOWED.contains(&byte)
}

static VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:ComboAm5(?:PI)?|ComboAM5(?:PI)?|ComboAm4(?:v2)?PI|AM5|AM4)",
        r"[A-Za-z0-9 ._-]{0,40}",
        r"\d+\.\d+(?:\.\d+){0,3}[A-Za-z0-9]*$",
    ))
    .expect("valid version pattern")
});

static NUMERIC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+\.\d+(?:\.\d+){0,3}[A-Za-z0-9]*$").expect("valid numeric pattern"));

// Python's `\s` on a str is every character str.isspace() accepts; over the
// Latin-1 range that is these, which is one more than Unicode White_Space
// (0x1C-0x1F, the information separators).
const SPACE_CLASS: &str = r"\t\n\x0B\x0C\r\x1C-\x1F \x{85}\x{A0}";

static FALLBACK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)(ComboAm5PI[{SPACE_CLASS}]+\d+\.\d+(?:\.\d+){{0,3}}[A-Za-z0-9]*)"))
        .expect("valid fallback pattern")
});

fn is_py_space(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\x0B' | '\x0C' | '\r' | '\x1C'..='\x1F' | ' ' | '\u{85}' | '\u{A0}')
}

fn find_bytes(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if start > haystack.len() {
        return None;
    }
    haystack[start..].windows(needle.len()).position(|window| window == needle).map(|index| index + start)
}

/// The first AGESA version string found in `blob`, or "".
pub fn parse_agesa_version(blob: &[u8]) -> String {
    let version = parse_marked_version(blob);
    if version.is_empty() { parse_unmarked_version(blob) } else { version }
}

/// The version after the first `AGESA!` marker in `blob` that carries one.
fn parse_marked_version(blob: &[u8]) -> String {
    for marker in AGESA_MARKERS {
        let mut start = 0;
        while let Some(index) = find_bytes(blob, marker, start) {
            let version = extract_version(blob, index + marker.len());
            if !version.is_empty() {
                return version;
            }
            start = index + 1;
        }
    }
    String::new()
}

/// Fallback: some dumps expose the PI name without the AGESA! prefix.
fn parse_unmarked_version(blob: &[u8]) -> String {
    // Quick ASCII case-insensitive prefilter so 256 KiB binary chunks without
    // "ComboAm5PI" do not allocate a 384 KiB Latin-1 String just to miss.
    if blob.len() < 10 || !blob.windows(10).any(|w| w.eq_ignore_ascii_case(b"ComboAm5PI")) {
        return String::new();
    }
    let text: String = blob.iter().map(|byte| *byte as char).collect();
    if let Some(found) = FALLBACK_RE.captures(&text).and_then(|captures| captures.get(1)) {
        return found.as_str().trim_matches(is_py_space).to_string();
    }
    String::new()
}

fn extract_version(blob: &[u8], offset: usize) -> String {
    let mut i = offset;
    let n = blob.len();
    while i < n && !allowed(blob[i]) {
        // skip NULs / noise immediately after the marker
        if !matches!(blob[i], 0x00 | 0x20 | 0x09) {
            // hard stop on binary garbage that is not separator whitespace
            if i - offset > 8 {
                return String::new();
            }
        }
        i += 1;
    }
    let begin = i;
    while i < n && allowed(blob[i]) {
        i += 1;
    }
    if i <= begin {
        return String::new();
    }
    // Every allowed byte is ASCII, so the decode is the bytes themselves.
    let version = String::from_utf8_lossy(&blob[begin..i]).trim_matches([' ', '\0']).to_string();
    if version.chars().count() < 5 || !version.chars().any(|ch| ch.is_ascii_digit()) {
        return String::new();
    }
    // Prefer strings that look like AGESA PI identifiers.
    if VERSION_RE.is_match(&version) || version.contains("Combo") || version.contains("PI") {
        return version;
    }
    // Still accept short numeric x.y.z forms right after the marker.
    if NUMERIC_RE.is_match(&version) {
        return version;
    }
    String::new()
}

/// Scan physical memory via `read_chunk(addr, size) -> Option<bytes>`.
///
/// A version after an `AGESA!` marker anywhere in the window wins over a bare
/// PI name, which is only the answer when no chunk has a marker at all. The
/// window is ordinary RAM: on the X870 bench it held one `AGESA!V9` marker
/// (ComboAm5PI 1.2.0.3e Patch A, the BIOS's own) and, in an earlier chunk on
/// some boots, a stray unmarked "ComboAm5PI 1.0.0.7b". Taking the first match
/// chunk by chunk showed the stray one whenever it landed below the marker.
pub fn find_agesa_version(
    mut read_chunk: impl FnMut(u64, usize) -> Option<Vec<u8>>,
    start: u64,
    end: u64,
    chunk_size: usize,
) -> String {
    if end <= start || chunk_size == 0 {
        return String::new();
    }
    let mut unmarked = String::new();
    let mut addr = start;
    while addr < end {
        let size = (chunk_size as u64).min(end - addr) as usize;
        // Read a little past the chunk: cut at its boundary, "AGESA!V9" with
        // the version a few bytes on read as neither in this chunk nor in
        // the next, and the scan fell back to a stray unmarked name.
        let read = ((chunk_size + CHUNK_OVERLAP) as u64).min(end - addr) as usize;
        if let Some(blob) = read_chunk(addr, read)
            && !blob.is_empty()
        {
            let version = parse_marked_version(&blob);
            if !version.is_empty() {
                return version;
            }
            if unmarked.is_empty() {
                unmarked = parse_unmarked_version(&blob);
            }
        }
        addr += size as u64;
    }
    unmarked
}

/// Live helper using the driver's MapPhysToLin path, over the default window.
pub fn read_agesa_version_inpout() -> String {
    // On Linux `/dev/mem` refuses all System RAM ranges, so scanning 16 MiB
    // would only produce 64 refused IPC round-trips and stderr lines. The
    // SMBIOS table carries the same marked string.
    #[cfg(target_os = "linux")]
    if !cfg!(test) {
        return crate::wmi_util::real::smbios_bytes().map(|table| parse_marked_version(&table)).unwrap_or_default();
    }
    find_agesa_version(
        crate::hardware::read::read_physical_memory,
        DEFAULT_SCAN_START,
        DEFAULT_SCAN_END,
        DEFAULT_CHUNK_SIZE,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- AgesaParseTest (test_am5_clocks_agesa.py) ---------------------------

    /// As the X870 AORUS TACHYON ICE has it, in a type 40 structure of its SMBIOS table.
    #[test]
    fn the_smbios_table_carries_the_marked_version() {
        let table = b"\x28\x0e\x28\x00\x01\x0a\x00\x00\x00\x00\x01\x00\x00\x00AGESA!V9 ComboAm5PI 1.2.0.3e Patch A\x00\x00";
        assert_eq!(parse_marked_version(table), "ComboAm5PI 1.2.0.3e Patch A");
    }

    #[test]
    fn parse_agesa_v9_marker() {
        let blob = b"xxxxAGESA!V9ComboAm5PI 1.3.0.0\x00junk";
        assert_eq!(parse_agesa_version(blob), "ComboAm5PI 1.3.0.0");
    }

    #[test]
    fn scan_chunks() {
        let mut payload = vec![0u8; 100];
        payload.extend_from_slice(b"AGESA!V9ComboAm5PI 1.2.0.3e");
        payload.extend_from_slice(&[0u8; 50]);
        let reader = |addr: u64, size: usize| {
            if addr == 0x0900_0000 { Some(payload.clone()) } else { Some(vec![0u8; size]) }
        };
        assert_eq!(find_agesa_version(reader, 0x0900_0000, 0x0900_1000, 256), "ComboAm5PI 1.2.0.3e");
    }

    #[test]
    fn fallback_finds_the_pi_name_without_a_marker() {
        let blob = b"\x00\x00combo am5pi\x00ComboAm5PI\xA01.2.0.3\x00";
        assert_eq!(parse_agesa_version(blob), "ComboAm5PI\u{A0}1.2.0.3");
    }

    #[test]
    fn a_marker_in_a_later_chunk_beats_a_bare_name_in_an_earlier_one() {
        // The X870 bench: a stray unmarked PI name low in the window, the
        // BIOS's marked string further up.
        let reader = |addr: u64, size: usize| {
            let mut chunk = vec![0u8; size];
            let text: &[u8] = match addr {
                0x0900_0000 => b"\x00ComboAm5PI 1.0.0.7b\x00",
                0x0900_0200 => b"AGESA!V9\x00ComboAm5PI 1.2.0.3e Patch A\x00",
                _ => b"",
            };
            chunk[16..16 + text.len()].copy_from_slice(text);
            Some(chunk)
        };
        assert_eq!(find_agesa_version(reader, 0x0900_0000, 0x0900_0400, 0x100), "ComboAm5PI 1.2.0.3e Patch A");
        // With no marker anywhere, the bare name is still the answer.
        let unmarked = |addr: u64, size: usize| {
            let mut chunk = vec![0u8; size];
            if addr == 0x0900_0100 {
                chunk[..20].copy_from_slice(b"\x00ComboAm5PI 1.0.0.7b");
            }
            Some(chunk)
        };
        assert_eq!(find_agesa_version(unmarked, 0x0900_0000, 0x0900_0400, 0x100), "ComboAm5PI 1.0.0.7b");
    }

    #[test]
    fn a_marker_cut_by_a_chunk_boundary_is_still_found() {
        // The marked string runs across the boundary at 0x100; a stray
        // unmarked name sits earlier, which is what the scan used to return.
        let mut memory = vec![0u8; 0x400];
        memory[0x10..0x10 + 20].copy_from_slice(b"\x00ComboAm5PI 1.0.0.7b");
        let marked = b"AGESA!V9\x00ComboAm5PI 1.2.0.3e Patch A\x00";
        memory[0xFA..0xFA + marked.len()].copy_from_slice(marked);
        let reader = |addr: u64, size: usize| {
            let at = addr as usize - 0x0900_0000;
            Some(memory[at..(at + size).min(memory.len())].to_vec())
        };
        assert_eq!(find_agesa_version(reader, 0x0900_0000, 0x0900_0400, 0x100), "ComboAm5PI 1.2.0.3e Patch A");
    }

    #[test]
    fn a_failed_chunk_is_skipped() {
        let reader = |addr: u64, _size: usize| {
            if addr == 0 { None } else { Some(b"AGESA!BB1.2.3".to_vec()) }
        };
        assert_eq!(find_agesa_version(reader, 0, 0x20, 0x10), "1.2.3");
        assert_eq!(find_agesa_version(|_, _| None, 0, 0x20, 0), "");
    }
}
