//! STRIX Z270E 1302 cold DDR4 write-reference calculation. All commands
//! here are display values. Only the MR2 shadow is a controller readback.
use super::{
    Extra, MemoryClock, RANK_OCCUPANCY, Row, Side, Value, controller_cwl, ddr4_mr2_shadow,
    expected_rank_mask, populated_register, tag_rank, z270e_init_word, z270e_mr2_candidate,
    z270e_park_override, z270e_rtt_codes,
};
use crate::intel::intel_timings::registers::ddr4_vref_hundredths;

const OPEN: u32 = u16::MAX as u32;

// SiliconPreMem fff83473, tables fffaacc4 and fffaacd4. Keep the
// firmware's 65535 sentinel throughout its rounded parallel calculation.
fn parallel(a: u32, b: u32) -> u32 {
    (a * b + (a + b) / 2) / (a + b)
}

pub(super) fn passive_load(ranks: [u32; 2], slot: usize, park_off: bool) -> Option<u32> {
    let [_, _, park] = z270e_rtt_codes(ranks, slot)?;
    let termination = |code: u32| {
        let ohms = [OPEN, 60, 120, 40, 240, 48, 80, 34][code as usize];
        (ohms + 15).min(OPEN)
    };
    let parked = |slot: usize, code| {
        if ranks[slot] == 2 && !park_off {
            termination(code)
        } else {
            OPEN
        }
    };
    // fff73400..fff73517 adds the 15-ohm series term before combining
    // parked ranks, the opposite DIMM's nominal load and the writing rank.
    let mut load = parked(slot, park);
    let other = 1 - slot;
    if ranks[other] != 0 {
        let [_, nom, park] = z270e_rtt_codes(ranks, other)?;
        if ranks[other] == 2 {
            load = parallel(load, parked(other, park));
        }
        load = parallel(load, termination(nom));
    }
    Some(load)
}

fn write_load(ranks: [u32; 2], slot: usize, park_off: bool) -> Option<(u32, u32)> {
    let wr = match z270e_rtt_codes(ranks, slot)?[0] {
        2 => 240,
        4 => 80,
        _ => return None,
    };
    Some((wr, parallel(passive_load(ranks, slot, park_off)?, wr + 15)))
}

// fff742eb..fff7437a truncates both dividers to whole millivolts.
// The firmware uses fixed 820 mV and 7.8 mV constants for the offset.
fn target_mv(mv: u32, drive: u32, wr: u32, load: u32) -> u32 {
    let midpoint = mv * (load + 2 * drive) / (load + drive) / 2;
    (midpoint * wr + 15 * mv) / (wr + 15)
}

const MIN_OFFSET: i32 = -35;
const MAX_OFFSET: i32 = 36;

fn vref_offset(target: u32) -> i32 {
    let delta = (target as i32 - 820) * 1000;
    // fff7432f tests the sign of a 32-bit product before choosing
    // the rounding bias. Higher voltage inputs can wrap this product.
    let bias = if delta.wrapping_mul(7800) > 0 {
        3900
    } else {
        -3900
    };
    ((delta + bias) / 7800).clamp(MIN_OFFSET, MAX_OFFSET)
}

fn encode_offset(offset: i32) -> u32 {
    // fff7aec8 clamps the offset, biases it by 13 and switches to
    // range 2 below zero. The low seven bits survive the final MRS.
    let biased = offset + 13;
    if biased < 0 {
        (biased + 87) as u32
    } else {
        biased as u32
    }
}

// Only invert codes the BIOS 1302 encoder actually emits. Range 2
// overlaps range 1, so a percentage alone cannot identify a step.
pub(super) fn encoded_offset(word: u32) -> Option<i32> {
    let bits = word & 0x7f;
    let offset = bits as i32 - if bits & 64 == 0 { 13 } else { 100 };
    ((MIN_OFFSET..=MAX_OFFSET).contains(&offset) && encode_offset(offset) == bits).then_some(offset)
}

pub(super) fn offset_limits(offset: i32) -> String {
    let down = offset - MIN_OFFSET;
    let up = MAX_OFFSET - offset;
    match (down, up) {
        (0, _) => format!("0 / +{up} steps"),
        (_, 0) => format!("−{down} / 0 steps"),
        _ => format!("−{down} / +{up} steps"),
    }
}

pub(super) struct BootEstimate {
    pub rank: u32,
    pub drive: u32,
    pub hundredths: [Option<u32>; 2],
}

#[derive(Default)]
pub(super) struct BootModel {
    pub rows: Vec<Row>,
    pub estimates: Vec<BootEstimate>,
}

pub(super) fn model(
    base: u64,
    channels: [Option<u64>; 2],
    ranks: [[u32; 2]; 2],
    clock: Option<MemoryClock>,
    configured_mv: Option<u16>,
) -> BootModel {
    let Some(clock @ (MemoryClock::Mrc(_) | MemoryClock::SystemAgent(_))) = clock else {
        return BootModel::default();
    };
    let Some(mv @ 1200..=1500) = configured_mv else {
        return BootModel::default();
    };
    let Some(park_off) = z270e_park_override(base) else {
        return BootModel::default();
    };
    let Some((initial, _)) = z270e_init_word(6, Some(clock.mts().round() as u32)) else {
        return BootModel::default();
    };
    let verified = [0, 1].map(|ch| {
        let channel = channels[ch]?;
        let occupancy = populated_register(channel, RANK_OCCUPANCY)? & 15;
        let slots = ranks[ch];
        if slots.iter().any(|&r| r > 2) || occupancy != expected_rank_mask(slots) {
            return None;
        }
        let shadow = ddr4_mr2_shadow(channel)?;
        let cwl = controller_cwl(channel)?;
        Some((slots, shadow, cwl))
    });
    let drives = super::rcomp::drive_targets(base, mv, Some(clock));
    let mut rows = Vec::new();
    let mut estimates = Vec::new();
    for id in 0..4_u32 {
        let slot = (id / 2) as usize;
        let loads = verified.map(|v| {
            let (slots, shadow, cwl) = v?;
            if slots[slot] <= id % 2 {
                return None;
            }
            let [wr, _, _] = z270e_rtt_codes(slots, slot)?;
            if shadow != z270e_mr2_candidate(cwl, wr)? {
                return None;
            }
            write_load(slots, slot, park_off)
        });
        if loads == [None, None] {
            continue;
        }
        let visible = [0, 1].map(|ch| {
            if loads[ch].is_some() {
                ranks[ch]
            } else {
                [0, 0]
            }
        });
        let estimate =
            |name: String, category: &str, text: [Option<String>; 2], details: String| {
                let [a, b] = text.map(|value| {
                    Side::value(Value::text(value.unwrap_or_else(|| super::EM_DASH.into())))
                });
                let mut row = Row::new(name, category, "Training", "Left")
                    .with_sides(a.named("ChA"), b.named("ChB"))
                    .with_extra("mr_number", Extra::Int(6))
                    .with_extra("mr_source", Extra::Str("estimate".into()))
                    .with_extra("dimm_slot", Extra::Int(slot as i64))
                    .with_extra("advanced_details", Extra::Str(details));
                tag_rank(&mut row, id, visible);
                row
            };
        let group = "Write Termination and VrefDQ Estimates";
        rows.push(estimate(
            format!("Rank {id} RTT WR / Write Load"), group,
            loads.map(|v| v.map(|(wr, load)| format!("{wr} Ω / {load} Ω"))),
            "BIOS 1302 RTT WR and effective write load. Includes the 15 Ω series term and parallel termination from other ranks. Assumes cold RTT NOM and PARK settings.".into(),
        ));
        // Board PEI 1051EC65 supplies two distinct DQ drive targets
        // across the tables at fff54cf8, fff54d0c and fff54d20.
        for &drive in &drives {
            let predictions = loads.map(|load| {
                let (wr, load) = load?;
                let target = target_mv(u32::from(mv), drive, wr, load);
                let word = initial | encode_offset(vref_offset(target));
                Some((word, ddr4_vref_hundredths(word)?, target))
            });
            estimates.push(BootEstimate {
                rank: id,
                drive,
                hundredths: predictions.map(|v| v.map(|(_, pct, _)| pct)),
            });
            let commands = predictions.map(|value| {
                value.map(|(word, pct, _)| {
                    format!(
                        "0x{word:04X} R{}:{} {}.{:02}%",
                        1 + ((word >> 6) & 1),
                        word & 63,
                        pct / 100,
                        pct % 100
                    )
                })
            });
            rows.push(estimate(format!("Rank {id} MR6 if {drive} Ω"), "MR6 VrefDQ Boot Estimates", commands,
                format!("BIOS 1302 cold write Vref with a hypothetical {drive} Ω DQ drive target and {mv} mV configured voltage. Final command of the initial sequence, range:code and % VDDQ. The active drive target and trained MR6 are unknown."))
                .with_extra("mr_word", Extra::Bool(true))
                .with_extra("dq_drive_ohms", Extra::Int(i64::from(drive))));
            let voltages = predictions.map(|value| {
                value.map(|(_, pct, target)| {
                    let encoded = f64::from(pct * u32::from(mv)) / 10_000.0;
                    format!("{target} → {encoded:.2} mV")
                })
            });
            rows.push(estimate(format!("Rank {id} VrefDQ if {drive} Ω"), group, voltages,
                format!("BIOS divider target → nominal voltage represented by the estimated MR6 code at {mv} mV configured VDDQ. The fixed BIOS offset and step can shift the encoded voltage. Neither voltage is measured.")));
            // fff735a1..fff735fc sets A7 for the first two commands only.
            let sequence = predictions.map(|value| {
                value.map(|(word, _, _)| format!("0x{:04X} ×2 → 0x{word:04X}", word | 0x80))
            });
            rows.push(estimate(format!("Rank {id} MR6 sequence if {drive} Ω"), group, sequence,
                "Estimated BIOS 1302 cold sequence. A7 enables VrefDQ training for two commands and clears on the third. Viewer does not send these commands.".into()));
            let limits = predictions.map(|value| {
                value.map(|(_, _, target)| {
                    let offset = vref_offset(target);
                    offset_limits(offset)
                })
            });
            rows.push(estimate(format!("Rank {id} VrefDQ limits if {drive} Ω"), group, limits,
                format!("Steps down / up from the estimated cold code to BIOS 1302 encoder limits ({MIN_OFFSET} to +{MAX_OFFSET}). Range 2 code 1 to range 1 code 49. These are encoding limits, not measured stability margins.")));
        }
    }
    BootModel { rows, estimates }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_load_follows_rank_population_and_park_override() {
        assert_eq!(write_load([0, 1], 1, false), Some((80, 95)));
        assert_eq!(write_load([0, 1], 0, false), None);
        assert_eq!(write_load([2, 0], 0, false), Some((80, 69)));
        assert_eq!(write_load([2, 0], 0, true), Some((80, 95)));
        assert_eq!(write_load([1, 1], 0, false), Some((240, 51)));
        // The BIOS rounds after each parallel pair: 135 || 135 = 68,
        // 68 || 75 = 36, then 36 || 255 = 32.
        assert_eq!(write_load([2, 2], 0, false), Some((240, 32)));
        assert_eq!(write_load([2, 2], 1, true), Some((240, 58)));
    }

    #[test]
    fn only_firmware_encodings_have_a_unique_offset() {
        for code in 0..128 {
            let expected = (MIN_OFFSET..=MAX_OFFSET).find(|&i| encode_offset(i) == code);
            assert_eq!(encoded_offset(0x800 | code), expected);
        }
        assert_eq!(
            offset_limits(encoded_offset(0x841).unwrap()),
            "0 / +71 steps"
        );
        assert_eq!(
            offset_limits(encoded_offset(0x831).unwrap()),
            "−71 / 0 steps"
        );
    }

    #[test]
    fn vref_encoding_uses_the_firmware_range_switch_and_clamp() {
        let vref_bits = |target| encode_offset(vref_offset(target));
        assert_eq!(vref_offset(0), MIN_OFFSET);
        assert_eq!(encode_offset(MIN_OFFSET), 0x41);
        assert_eq!(encode_offset(-14), 0x56);
        assert_eq!(encode_offset(-13), 0);
        assert_eq!(encode_offset(MAX_OFFSET), 49);
        assert_eq!(target_mv(1200, 26, 80, 95), 802);
        assert_eq!(target_mv(1200, 40, 80, 95), 843);
        assert_eq!(vref_bits(802), 11);
        assert_eq!(vref_bits(843), 16);
        assert_eq!(vref_bits(target_mv(1500, 40, 240, 32)), 49);
        assert_eq!(vref_bits(target_mv(1200, 26, 240, 255)), 83);
        assert_eq!(ddr4_vref_hundredths(0x080b), Some(6715));
        assert_eq!(ddr4_vref_hundredths(0x08d6), Some(5930));
        assert_eq!(ddr4_vref_hundredths(0x0833), None);
        assert_eq!(ddr4_vref_hundredths(0x087f), None);
    }
}
