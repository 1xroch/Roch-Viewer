//! Conditional resistance estimates from the Z270E 1302 MRC model.
//! The controller retains the codes, not the board's resistor table.
use super::{
    DDR_IO_COMP_VREF_CONTROL, DDR_IO_DQ_DRIVE_COMP, DDR_IO_DQ_ODT_COMP, Extra, LaneWords,
    MemoryClock, Row, VSSHI_COMP, phase_row, phy_field_code, populated_register, tag_rank,
    z270e_park_override, z270e_period_fs, z270e_vsshi_reference,
};

// Board PEI 1051EC65 sets tokens 17h and 18h in pairs. Different
// policies can share the same third resistor and the same multiplier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Profile {
    resistors: [u32; 3],
    targets: [u32; 5],
}

// Board target tables fff54cf8, fff54d20, fff54d0c and fff54c84.
const PROFILES: [Profile; 4] = [
    Profile {
        resistors: [121, 81, 100],
        targets: [100, 40, 20, 20, 26],
    },
    Profile {
        resistors: [121, 75, 100],
        targets: [60, 26, 20, 20, 26],
    },
    Profile {
        resistors: [200, 121, 162],
        targets: [100, 40, 40, 23, 40],
    },
    Profile {
        resistors: [200, 81, 162],
        targets: [100, 40, 40, 23, 40],
    },
];

// fff945bc walks the five targets in selector order. fff839eb rounds
// the resistor division first, then rounds signed ratios away from zero
// at ties and saturates to the destination field at fff82951..fff829a2.
fn initial_codes(profile: Profile, vtt: bool) -> [i32; 5] {
    let [r0, r1, r2] = profile.resistors;
    let legs = [if vtt { 1 } else { 2 }, 3, 5, 5, 3];
    std::array::from_fn(|i| {
        let r = (([r0, r1, r2, r2, r1][i] + legs[i] / 2) / legs[i]) as i32;
        let target = profile.targets[i] as i32;
        let (scale, limit) = if i == 0 { (48, 16) } else { (32, 8) };
        let numerator = (r - target) * scale;
        let denominator = r + target;
        let rounded = (numerator + numerator.signum() * (denominator / 2)) / denominator;
        rounded.clamp(-limit, limit - 1)
    })
}

fn matching_profiles(mv: u16, period: u32, comp: u32) -> Vec<Profile> {
    // fff93bfc stores half a clock in whole ps. fff945e9..fff94659
    // divides 50000 by this value before multiplying by resistor 2.
    let Some(reference) = z270e_vsshi_reference(mv) else {
        return vec![];
    };
    let multiplier = (comp >> 17) & 127;
    let half_ps = period / 2000;
    if half_ps == 0 || multiplier == 0 || multiplier == 127 || (comp ^ reference) & 63 != 0 {
        return vec![];
    }
    let factor = 50_000 / half_ps;
    PROFILES
        .into_iter()
        .filter(|p| p.resistors[2] * factor / (u32::from(mv) - 950) == multiplier)
        .collect()
}

// fff868c7 uses the pull-up result (selector 0 at fff8692e), signed
// DataOffsetComp trims and the rank's six-bit Tx equalization code.
fn reference(resistor: u32, half_scale: i32, code: i32) -> u32 {
    resistor * (half_scale - code) as u32 / (half_scale + code) as u32
}

fn drive_model(reference: u32, up: u32, trim: i32, eq: u32) -> Option<(u32, Option<u32>)> {
    // Desktop Kaby Lake uses three groups. Each static leg contributes
    // 46 units, each dynamic leg 10. EQ uses the low four TxEQ bits.
    let fixed = 3 * (2 + ((eq >> 4) & 3)) * 46;
    let weight = fixed + 10 * up;
    let adjusted = weight.checked_add_signed(10 * trim)?;
    if adjusted == 0 {
        return None;
    }
    let numerator = reference * weight;
    let drive = (numerator + 3 * adjusted / 2) / (3 * adjusted);
    let eq_weight = (eq & 15) * 46;
    let equalization = (eq_weight != 0).then(|| (numerator + eq_weight / 2) / eq_weight);
    Some((drive, equalization))
}

fn odt_model(reference: u32, up: u32, trim: i32, static_legs: bool, vtt: bool) -> Option<u32> {
    let weight = u32::from(static_legs) * 5 * 46 + 10 * up;
    let adjusted = weight.checked_add_signed(10 * trim)?;
    let denominator = if vtt { adjusted } else { 2 * adjusted };
    (denominator > 0).then(|| (reference * weight + denominator / 2) / denominator)
}

fn board_profiles(base: u64, mv: u16, clock: Option<MemoryClock>) -> Vec<Profile> {
    let Some(clock @ (MemoryClock::Mrc(_) | MemoryClock::SystemAgent(_))) = clock else {
        return vec![];
    };
    let Some(period) = z270e_period_fs(clock.mts().round() as u32) else {
        return vec![];
    };
    let Some(comp) = populated_register(base, VSSHI_COMP) else {
        return vec![];
    };
    matching_profiles(mv, period, comp)
}

pub(super) fn odt_targets(base: u64, mv: u16, clock: Option<MemoryClock>) -> Vec<u32> {
    let mut targets: Vec<_> = board_profiles(base, mv, clock)
        .into_iter()
        .map(|p| p.targets[0])
        .collect();
    targets.sort_unstable();
    targets.dedup();
    targets
}

pub(super) fn drive_targets(base: u64, mv: u16, clock: Option<MemoryClock>) -> Vec<u32> {
    let profiles = board_profiles(base, mv, clock);
    // MR2 and rank validation can still support conditional MR6 estimates
    // without a VSSHi match. In that case retain every board possibility.
    let candidates = if profiles.is_empty() {
        &PROFILES[..]
    } else {
        &profiles
    };
    let mut targets: Vec<_> = candidates.iter().map(|p| p.targets[1]).collect();
    targets.sort_unstable();
    targets.dedup();
    targets
}

pub(super) fn rows(
    base: u64,
    tx: &[LaneWords; 4],
    trims: &LaneWords,
    ranks: [[u32; 2]; 2],
    mv: Option<u16>,
    clock: Option<MemoryClock>,
) -> Vec<Row> {
    let Some(clock @ (MemoryClock::Mrc(_) | MemoryClock::SystemAgent(_))) = clock else {
        return vec![];
    };
    let Some(period) = z270e_period_fs(clock.mts().round() as u32) else {
        return vec![];
    };
    let (Some(mv), Some(comp), Some(vtt)) = (
        mv,
        populated_register(base, VSSHI_COMP),
        z270e_park_override(base),
    ) else {
        return vec![];
    };
    let profiles = matching_profiles(mv, period, comp);
    if profiles.is_empty() {
        return vec![];
    }
    let Some(raw) = populated_register(base, DDR_IO_COMP_VREF_CONTROL) else {
        return vec![];
    };
    let code = |start, width| phy_field_code(raw, start, width, true);
    let up = |offset| {
        populated_register(base, offset)
            .map(|word| word & 63)
            .filter(|v| (1..63).contains(v))
    };
    let dq = up(DDR_IO_DQ_DRIVE_COMP);
    let odt = up(DDR_IO_DQ_ODT_COMP);
    let mut rows = Vec::new();
    if let (Some(dq), Some(odt)) = (dq, odt) {
        rows.push(Row::new("DQ / ODT Pull-up Snapshot", "BIOS 1302 RCOMP", "IMC", "Right")
            .with_value(format!("{dq} / {odt}"))
            .with_extra("advanced_details", Extra::Str("Pull-up codes used for the resistance estimates when the viewer loaded. Periodic compensation can change the live codes.".into())));
    }
    let mut drives = Vec::new();
    let mut terminations = Vec::new();
    let snapshot = [
        code(15, 5),
        code(11, 4),
        code(20, 4),
        code(24, 4),
        code(28, 4),
    ];
    for (index, profile) in profiles.into_iter().enumerate() {
        let [r0, r1, r2] = profile.resistors;
        if !drives.contains(&r1) {
            drives.push(r1);
        }
        if !terminations.contains(&r0) {
            terminations.push(r0);
        }
        rows.push(Row::new(format!("RCOMP Candidate {}", index + 1), "BIOS 1302 RCOMP", "IMC", "Right")
            .with_value(format!("{r0} / {r1} / {r2} Ω"))
            .with_extra("advanced_details", Extra::Str(format!(
                "Board table R0 / R1 / R2. R2 predicts the observed VSSHi pull-up multiplier {} at {mv} mV. R0 and R1 are conditional. Firmware overrides are unknown.", (comp >> 17) & 127))));
        let initial = initial_codes(profile, vtt);
        let candidate = index + 1;
        for (i, signal) in ["DQ ODT", "DQ Drive", "Command", "Control", "Clock"]
            .into_iter()
            .enumerate()
        {
            let target = profile.targets[i];
            let start = initial[i];
            let current = snapshot[i];
            let delta = current - start;
            rows.push(Row::new(format!("C{candidate} {signal} ({target} Ω)"), "RCOMP Vref · Boot → Snapshot", "IMC", "Right")
                .with_value(format!("{start} → {current} ({delta:+})"))
                .with_extra("advanced_details", Extra::Str(format!(
                    "Candidate {candidate} target in ohms. Predicted initial Vref code → code at load (difference). Training and overrides can change codes. Agreement does not identify the active profile."
                ))));
        }
    }
    let group = "RCOMP Estimates (Ω, Byte 0–7)";
    if let Some(up) = odt {
        for resistor in terminations {
            let r = reference(resistor, 48, snapshot[0]);
            let values = trims.map(|bytes| {
                bytes.map(|word| {
                    odt_model(r, up, phy_field_code(word?, 12, 5, true), raw & 8 == 0, vtt)
                })
            });
            if values.iter().flatten().all(Option::is_none) {
                continue;
            }
            rows.push(phase_row(&format!("DQ ODT if R0={resistor} Ω"), group, values, |v| v.to_string())
                .with_extra("advanced_details", Extra::Str("BIOS 1302 estimate from the ODT pull-up, signed lane trim, static legs and reference source at load time. Assumes the indicated R0 resistor.".into())));
        }
    }
    let Some(up) = dq else { return rows };
    for resistor in drives {
        let r = reference(resistor, 32, snapshot[1]);
        for (id, words) in tx.iter().enumerate() {
            let values = [0, 1].map(|ch: usize| {
                std::array::from_fn(|lane| {
                    let trim = phy_field_code(trims[ch][lane]?, 0, 6, true);
                    drive_model(r, up, trim, (words[ch][lane]? >> 20) & 63)
                })
            });
            for (name, eq) in [("Drive", false), ("Tx EQ", true)] {
                let samples: LaneWords = values.map(|bytes| {
                    bytes.map(|pair| {
                        let (drive, equalization) = pair?;
                        if eq { equalization } else { Some(drive) }
                    })
                });
                if samples.iter().flatten().all(Option::is_none) {
                    continue;
                }
                let mut row = phase_row(&format!("Rank {id} {name} if R1={resistor} Ω"), group, samples, |v| v.to_string())
                    .with_extra("advanced_details", Extra::Str("BIOS 1302 per-byte resistance model at load time, assuming the indicated R1 resistor. A zero EQ weight has no finite estimate. This does not identify the cold drive target.".into()));
                let visible = [0, 1].map(|ch| {
                    if samples[ch].iter().any(Option::is_some) {
                        ranks[ch]
                    } else {
                        [0, 0]
                    }
                });
                tag_rank(&mut row, id as u32, visible);
                rows.push(row);
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_codes_follow_board_pairs_and_odt_reference() {
        let expected = [
            [-12, -6, 0, 0, 1],
            [0, -1, 0, 0, -1],
            [0, 0, -4, 5, 0],
            [0, -6, -4, 5, -6],
        ];
        for (index, profile) in PROFILES.into_iter().enumerate() {
            assert_eq!(initial_codes(profile, false), expected[index]);
            let mut vtt = expected[index];
            vtt[0] = if index == 0 { 5 } else { 15 };
            assert_eq!(initial_codes(profile, true), vtt);
        }
    }

    #[test]
    fn multiplier_discriminates_only_the_third_resistor() {
        assert_eq!(matching_profiles(1200, 833333, 0x1160_e7d4), PROFILES[..2]);
        assert_eq!(
            matching_profiles(1200, 833333, (77 << 17) | 20),
            PROFILES[2..]
        );
        for word in [0, 20, 0x1160_e7d5, (127 << 17) | 20] {
            assert!(matching_profiles(1200, 833333, word).is_empty());
        }
        assert!(matching_profiles(1350, 833333, 0x1160_e7d4).is_empty());
    }

    #[test]
    fn signed_compensation_and_eq_weights_use_integer_intermediates() {
        assert_eq!(reference(75, 32, -7), 117);
        assert_eq!(reference(121, 48, 14), 66);
        assert_eq!(drive_model(117, 21, -1, 58), Some((39, Some(229))));
        assert_eq!(drive_model(117, 21, 3, 48), Some((38, None)));
        assert_eq!(odt_model(66, 25, 3, true, false), Some(31));
        assert_eq!(odt_model(66, 25, -5, true, false), Some(37));
        assert_eq!(odt_model(66, 25, 0, false, true), Some(66));
        assert_eq!(odt_model(66, 10, -10, false, false), None);
        assert_eq!(odt_model(66, 10, -11, false, false), None);
    }
}
