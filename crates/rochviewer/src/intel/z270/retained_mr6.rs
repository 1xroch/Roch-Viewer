//! The DDR4 per-device command port retains one transaction per channel.
//! It is not a mode-register shadow. Never issue a command to retrieve it.
use super::write_vref::{BootEstimate, encoded_offset, offset_limits};
use super::{
    EM_DASH, Extra, MemoryClock, RANK_OCCUPANCY, Row, Side, Value, expected_rank_mask,
    populated_register, z270e_mr6_tccd_code,
};
use crate::intel::intel_timings::registers::ddr4_vref_hundredths;

const COMMAND: u64 = 0x4214;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Command {
    raw: u32,
    rank: u32,
    byte: u32,
    word: u32,
    percent: u32,
}

// STRIX Z270E 1302 SiliconPreMem fff73e11..fff73ec4 passes a one-hot
// byte mask and MR index 6. fff7ae27..fff7ae6e packs the inverted mask,
// rank, opcode 2, A7:0, A12:8 and MR number. Bit 31 is the busy flag.
fn decode(raw: u32, occupied: u32, tccd: u32) -> Option<Command> {
    if raw & 0x800c_0007 != 0x0008_0006 {
        return None;
    }
    let selected = (!raw >> 20) & 0x1ff;
    let rank = (raw >> 16) & 3;
    if !selected.is_power_of_two() || selected > 0x80 || occupied & (1 << rank) == 0 {
        return None;
    }
    let word = ((raw >> 8) & 0xff) | ((raw & 0xf8) << 5);
    // Only accept the final command, with A7 cleared, A9:8 reserved
    // and tCCD_L consistent with the current firmware speed bucket.
    if word >> 7 != tccd << 3 {
        return None;
    }
    Some(Command {
        raw,
        rank,
        byte: selected.trailing_zeros(),
        word,
        percent: ddr4_vref_hundredths(word)?,
    })
}

pub(super) fn rows(
    channels: [Option<u64>; 2],
    ranks: [[u32; 2]; 2],
    clock: Option<MemoryClock>,
    configured_mv: Option<u16>,
    estimates: &[BootEstimate],
) -> Vec<Row> {
    let Some(clock @ (MemoryClock::Mrc(_) | MemoryClock::SystemAgent(_))) = clock else {
        return vec![];
    };
    let tccd = z270e_mr6_tccd_code(clock.mts().round() as u32);
    let samples = [0, 1].map(|ch| {
        let base = channels[ch]?;
        let slots = ranks[ch];
        let occupied = populated_register(base, RANK_OCCUPANCY)? & 15;
        if slots.iter().any(|&n| n > 2) || occupied != expected_rank_mask(slots) {
            return None;
        }
        let raw = populated_register(base, COMMAND)?;
        let cmd = decode(raw, occupied, tccd)?;
        (populated_register(base, COMMAND)? == raw).then_some(cmd)
    });
    let mut result = Vec::new();
    for (i, &sample) in samples.iter().enumerate() {
        let Some(Command { rank, byte, .. }) = sample else {
            continue;
        };
        let matching = samples.map(|s| s.filter(|c| (c.rank, c.byte) == (rank, byte)));
        if i == 1 && matching[0].is_some() {
            continue;
        }
        let make_row = |label: &str, values: [Option<String>; 2]| {
            let mask = i64::from(values[0].is_some()) | (i64::from(values[1].is_some()) << 1);
            let [a, b] =
                values.map(|s| Side::value(Value::text(s.unwrap_or_else(|| EM_DASH.into()))));
            Row::new(
                format!("R{rank} B{byte} {label}"), "Last MR6 Command", "Training", "Right",
            )
            .with_sides(a.named("ChA"), b.named("ChB"))
            .with_extra("mr_source", Extra::Str("retained".into()))
            .with_extra("mr_number", Extra::Int(6))
            .with_extra("controller_rank", Extra::Int(i64::from(rank)))
            .with_extra("rank_channels", Extra::Int(mask))
            .with_extra("phy_byte", Extra::Int(i64::from(byte)))
            .with_extra("dimm_slot", Extra::Int(i64::from(rank / 2)))
            .with_extra("advanced_details", Extra::Str(
                "BIOS 1302 per-device command retained at channel offset 0x4214. Snapshot of one controller byte only. Later commands may change DRAM state. Voltage uses configured VDDQ.".into(),
            ))
        };
        let row = |label: &str, render: &dyn Fn(Command) -> String| {
            make_row(label, matching.map(|s| s.map(render)))
        };
        result.push(row("MR6 Port", &|c| format!("0x{:08X}", c.raw)));
        result.push(
            row("MR6 VrefDQ", &|c| {
                format!(
                    "0x{:04X} R{}:{} {}.{:02}%",
                    c.word,
                    1 + ((c.word >> 6) & 1),
                    c.word & 63,
                    c.percent / 100,
                    c.percent % 100,
                )
            })
            .with_extra("mr_word", Extra::Bool(true)),
        );
        result.push(row("MR6 tCCD_L", &|c| {
            format!("{} DCLK", (c.word >> 10) + 4)
        }));
        result.push(
            row("MR6 Training A7", &|_| "0 (exit)".into())
                .with_extra("search_alias", Extra::Str("VrefDQ Train Enable".into())),
        );
        if let Some(mv @ 1200..=1500) = configured_mv {
            result.push(row("MR6 Nominal VrefDQ", &|c| {
                format!("{:.2} mV", f64::from(c.percent * u32::from(mv)) / 10_000.0)
            }));
        }
        if matching
            .iter()
            .flatten()
            .any(|c| encoded_offset(c.word).is_some())
        {
            for (label, limits) in [("MR6 VrefDQ Offset", false), ("MR6 VrefDQ Limits", true)] {
                result.push(row(label, &|c| {
                    match encoded_offset(c.word) {
                        Some(n) if limits => offset_limits(n),
                        Some(n) => format!("{n:+} steps"),
                        None => EM_DASH.into(),
                    }
                }).with_extra("advanced_details", Extra::Str(
                    "Last per-device MR6 command. BIOS 1302 offset from range 1 code 13 and available steps down / up to encoder limits −35 and +36. These counts do not measure stability margins.".into()
                )));
            }
        }
        result.push(row("MR6 VrefDQ Train Value", &|c| {
            (c.word & 63).to_string()
        }));
        result.push(row("MR6 VrefDQ Train Range", &|c| {
            format!("Range {}", 1 + ((c.word >> 6) & 1))
        }));
        result.push(row("MR6 DQ VREF", &|c| {
            format!("{}.{:02}%", c.percent / 100, c.percent % 100)
        }));
        result.push(super::mr_bit_row(
            row("MR6 Retained A13–A0", &|c| super::mr_address_bits(c.word, 0x1fff)),
            "The command port omits A13.",
        ));
        result.push(row("MR6 Retained vs Cold XOR", &|c| {
            super::mr_init_difference(6, c.word, Some(clock.mts().round() as u32))
                .unwrap_or_else(|| EM_DASH.into())
        }).with_extra("mr_bits", Extra::Bool(true))
            .with_extra("mr_source", Extra::Str("comparison".into()))
            .with_extra("advanced_details", Extra::Str(
                "Last per-device command XOR BIOS 1302 cold reference, limited to known fields. Training can change VrefDQ. Current DRAM state is unknown.".into()
            )));
        // Subtract decoded percentages. The ranges overlap and their zero
        // points differ, so subtracting raw codes can reverse the sign.
        for estimate in estimates.iter().filter(|e| e.rank == rank) {
            let deltas = [0, 1]
                .map(|ch| Some(matching[ch]?.percent as i32 - estimate.hundredths[ch]? as i32));
            if deltas == [None, None] {
                continue;
            }
            let values = deltas.map(|delta| {
                delta.map(|n| {
                    let pp = f64::from(n) / 100.0;
                    match configured_mv {
                        Some(mv @ 1200..=1500) => {
                            format!("{pp:+.2} pp ({:+.2} mV)", pp * f64::from(mv) / 100.0)
                        }
                        _ => format!("{pp:+.2} pp"),
                    }
                })
            });
            let drive = estimate.drive;
            result.push(make_row(&format!("VrefDQ vs {drive} Ω estimate"), values)
                .with_extra("estimate_drive", Extra::Int(i64::from(drive)))
                .with_extra("advanced_details", Extra::Str(format!(
                    "Last MR6 command for this byte minus the encoded BIOS 1302 cold estimate at {drive} Ω, in percentage points of VDDQ and nominal mV. The difference cannot identify the active drive or establish a stability margin."
                ))));
        }
        result.extend(super::rank_command::timing_rows(
            channels,
            Some(clock),
            rank,
            Some(byte),
            6,
            matching.map(|s| s.map(|v| v.word)),
        ));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_commands_require_a_complete_matching_transaction() {
        let a = 0x17fa_1146;
        let c = decode(a, 4, 2).unwrap();
        assert_eq!((c.rank, c.byte, c.word, c.percent), (2, 7, 0x811, 7105));
        assert_eq!(decode(0x17fa_1246, 4, 2).unwrap().percent, 7170);
        assert_eq!(decode(0x1fe8_4146, 1, 2).unwrap().percent, 4565);
        for raw in [
            0,
            u32::MAX,
            a | 1 << 31,
            a ^ 1,
            a ^ (1 << 18),
            a | 0x8000,
            a | 8,
            a | 16,
            0x17fa_3346,
            0x1ffa_1146,
            0x0ffa_1146,
            0x17ea_1146,
        ] {
            assert_eq!(decode(raw, 4, 2), None, "{raw:08X}");
        }
        assert_eq!(decode(a, 1, 2), None);
        assert_eq!(decode(a, 4, 3), None);
    }
}
