//! STRIX Z270E 1302 slew DLL timing and the DQ input to the MRC power model.
use super::{
    DDR_IO_DQ_SLEW_BYPASSED, Extra, LaneWords, MemoryClock, Row, SLEW_CONTROL, phase_row,
    phy_field_code, populated_register, z270e_period_fs,
};

// fff86c48..fff86c7b: phase lock doubles the divisor after decoding N-1.
fn interval(half_ps: u32, control: u32) -> u32 {
    let divisor = ((control & 15) + 1) * if control & 16 == 0 { 2 } else { 1 };
    (half_ps + divisor / 2) / divisor
}

// fff707b7 and fff86c7d..fff86cda truncate at each step, then limit the
// input to the fitted range. This scaling is specific to the DQ model.
fn dq_input(ps: u32, trim: i32) -> u32 {
    let factor = if trim < 0 { 95 } else { 105 };
    let percent = (0..trim.unsigned_abs()).fold(100, |p, _| p * factor / 100);
    (ps * percent / 100).clamp(10, 100)
}

pub(super) fn rows(
    base: u64,
    clock: Option<MemoryClock>,
    trims: &LaneWords,
    controls: &LaneWords,
) -> Vec<Row> {
    let Some(clock @ (MemoryClock::Mrc(_) | MemoryClock::SystemAgent(_))) = clock else {
        return vec![];
    };
    let Some(period) = z270e_period_fs(clock.mts().round() as u32) else {
        return vec![];
    };
    let Some(word) = populated_register(base, SLEW_CONTROL) else {
        return vec![];
    };
    let half = period / 2000;
    let mut rows = Vec::new();
    for (signal, shift) in [("DQ", 0), ("Command", 5), ("Control", 10), ("Clock", 15)] {
        let ps = interval(half, word >> shift);
        rows.push(
            Row::new(format!("{signal} DLL Interval"), "Slew Timing", "Training", "Left")
                .with_value(format!("{ps} ps"))
                .with_extra("advanced_details", Extra::Str(format!(
                    "Nominal interval from a {half} ps half clock and the programmed slew DLL stages at load. Phase lock doubles the divisor. This is not a measured signal rise time."
                ))),
        );
    }
    let dq = interval(half, word);
    let lanes: LaneWords = [0, 1].map(|ch| {
        std::array::from_fn(|lane| {
            if controls[ch][lane]? & DDR_IO_DQ_SLEW_BYPASSED != 0 {
                return None;
            }
            let trim = phy_field_code(trims[ch][lane]?, 27, 5, true);
            Some(dq_input(dq, trim))
        })
    });
    if lanes.iter().flatten().any(Option::is_some) {
        rows.push(
            phase_row("DQ Slew Model (ps)", "Slew Timing (Byte 0–7)", lanes, |v| v.to_string())
                .with_extra("advanced_details", Extra::Str(
                    "BIOS 1302 power model input from the DQ interval and each signed byte trim. Limited to 10–100 ps. Bypassed and unavailable lanes are blank.".into(),
                )),
        );
    }
    rows
}
