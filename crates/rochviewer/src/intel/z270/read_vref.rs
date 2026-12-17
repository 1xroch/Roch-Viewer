//! BIOS 1302 cold Rx reference. Only the VDDQ termination path is modeled.
use super::{
    DDR4_DATA_BYTES, EM_DASH, Extra, LaneWords, Row, Side, Value, phase_row,
    write_vref::passive_load,
};

// fff93fa2 selects table mode. fff74227..fff742ae gives priority to
// dual-rank DIMMs and averages the non-writing load across selected ranks.
fn channel_load(ranks: [u32; 2]) -> Option<u32> {
    let peak = ranks[0].max(ranks[1]);
    if !(1..=2).contains(&peak) {
        return None;
    }
    let mut sum = 0;
    let mut count = 0;
    for slot in 0..2 {
        if ranks[slot] == peak {
            sum += passive_load(ranks, slot, false)?;
            count += 1;
        }
    }
    Some(sum / count)
}

// fff742b2..fff742ca uses integer parallel resistance and a fixed 49 Ω
// driver. fff740cc truncates the divider before rounding the signed code.
fn reference(load: u32, odt: u32, mv: u16) -> (u32, u32, i32) {
    let effective = load * odt / (load + odt);
    let mv = i32::from(mv);
    let target = mv * (effective as i32 + 98) / (effective as i32 + 49) / 2;
    let numerator = 192 * target - 144 * mv;
    let code = (numerator + numerator.signum() * (mv / 2)) / mv;
    (effective, target as u32, code)
}

// Only summarize complete channels. Missing bytes could hide either extreme.
pub(super) fn summary(levels: [[Option<i32>; DDR4_DATA_BYTES]; 2], mv: Option<u16>) -> Vec<Row> {
    let stats = levels.map(|lanes| {
        let values = lanes.into_iter().collect::<Option<Vec<_>>>()?;
        let low = *values.iter().min()?;
        let high = *values.iter().max()?;
        let mean = f64::from(values.iter().sum::<i32>()) / DDR4_DATA_BYTES as f64;
        Some((low, mean, high))
    });
    if stats.iter().all(Option::is_none) {
        return vec![];
    }
    let row = |name, values: [Option<String>; 2], details: &str| {
        let [a, b] = values.map(|v| Side::value(Value::text(v.unwrap_or_else(|| EM_DASH.into()))));
        Row::new(name, "RX Vref Summary", "IMC", "Left")
            .with_sides(a.named("ChA"), b.named("ChB"))
            .with_extra("advanced_details", Extra::Str(details.into()))
    };
    let percent = |n: f64| n * 100.0 / 192.0;
    let ranges = stats.map(|s| {
        let (lo, mean, hi) = s?;
        Some(format!(
            "{:.2} / {:.2} / {:.2} %",
            percent(lo.into()),
            percent(mean),
            percent(hi.into())
        ))
    });
    let spread = stats.map(|s| {
        let (lo, _, hi) = s?;
        let delta = f64::from(hi - lo);
        let pp = percent(delta);
        Some(match mv {
            Some(v @ 900..=2100) => format!("{pp:.2} pp ({:.2} mV)", delta * f64::from(v) / 192.0),
            _ => format!("{pp:.2} pp"),
        })
    });
    vec![
        row(
            "RX VREF Min / Mean / Max",
            ranges,
            "Estimated percentage of VDDQ across all eight receive bytes. Uses unrounded codes shared by all populated ranks. Excludes per-bit trims.",
        ),
        row(
            "RX VREF Byte Spread",
            spread,
            "Highest minus lowest receive estimate in percentage points of VDDQ. Nominal mV uses configured DRAM voltage. This is not a stability margin.",
        ),
    ]
}

pub(super) fn rows(
    ranks: [[u32; 2]; 2],
    controls: &LaneWords,
    codes: [[Option<i32>; DDR4_DATA_BYTES]; 2],
    mv: u16,
    targets: &[u32],
) -> Vec<Row> {
    let mut rows = Vec::new();
    let loads = ranks.map(channel_load);
    for &odt in targets {
        let predictions = loads.map(|load| load.map(|r| reference(r, odt, mv)));
        let deltas = [0, 1].map(|ch| {
            std::array::from_fn(|lane| {
                if (controls[ch][lane]? >> 20) & 7 != 3 {
                    return None;
                }
                Some(codes[ch][lane]? - predictions[ch]?.2)
            })
        });
        if deltas.iter().flatten().all(Option::is_none) {
            continue;
        }
        let side = |ch: usize, label| {
            let text = predictions[ch]
                .filter(|_| deltas[ch].iter().any(Option::is_some))
                .map(|(r, target, code)| format!("{r} Ω / {target} mV / {code:+}"))
                .unwrap_or_else(|| EM_DASH.into());
            Side::value(Value::text(text)).named(label)
        };
        rows.push(Row::new(format!("Rx Start if ODT {odt} Ω"), "Rx Vref Boot Estimates", "IMC", "Left")
            .with_sides(side(0, "ChA"), side(1, "ChB"))
            .with_extra("advanced_details", Extra::Str(format!(
                "BIOS 1302 effective termination / divider target / initial signed code at {mv} mV configured voltage. Assumes the indicated CPU ODT target and cold rank table. The active target is unknown."))));
        rows.push(phase_row(&format!("Rx Δ if ODT {odt} Ω"), "Rx Vref Boot Estimates (Byte 0–7)", deltas, |d| format!("{d:+}"))
            .with_extra("advanced_details", Extra::Str(
                "Shared trained Rx Vref code minus the predicted starting code. Excludes per-bit trims. This difference does not measure training margin.".into())));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receive_summary_requires_every_byte_and_uses_unrounded_levels() {
        use crate::display_values::read_value;
        use crate::row::Channel;
        let mut levels = [[Some(144); 8]; 2];
        levels[0][0] = Some(142);
        levels[0][7] = Some(145);
        levels[1][3] = None;
        let rows = summary(levels, Some(1200));
        let read = |i: usize, ch| read_value(&rows[i], Some(ch), "N/A");
        assert_eq!(read(0, Channel::A), "73.96 / 74.93 / 75.52 %");
        assert_eq!(read(1, Channel::A), "1.56 pp (18.75 mV)");
        assert_eq!(read(1, Channel::B), EM_DASH);
        assert_eq!(
            read_value(&summary(levels, None)[1], Some(Channel::A), "N/A"),
            "1.56 pp"
        );
        levels[0][6] = None;
        assert!(summary(levels, Some(1200)).is_empty());
    }

    #[test]
    fn receive_load_excludes_writer_and_prefers_dual_rank_slots() {
        assert_eq!(channel_load([0, 0]), None);
        assert_eq!(channel_load([0, 1]), Some(65535));
        assert_eq!(channel_load([2, 0]), Some(255));
        assert_eq!(channel_load([1, 1]), Some(63));
        assert_eq!(channel_load([1, 2]), Some(45));
        assert_eq!(channel_load([2, 1]), Some(39));
        assert_eq!(channel_load([2, 2]), Some(36));
    }

    #[test]
    fn divider_truncates_before_signed_rounding() {
        assert_eq!(reference(65535, 100, 1200), (99, 798, -16));
        assert_eq!(reference(65535, 60, 1200), (59, 872, -4));
        assert_eq!(reference(63, 100, 1200), (38, 937, 6));
    }
}
