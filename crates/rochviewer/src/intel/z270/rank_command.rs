//! Snapshot of the rank command staging port. Its contents can be
//! overwritten independently of the per-device MR6 port at 0x4214.
use super::{
    DDR4_ADVANCED_MODE_REGISTER_FIELDS, DDR4_MISC_MODE_REGISTER_FIELDS, DDR4_MR_CAS_LATENCY,
    DDR4_MR_CWL, DDR4_MR_WR_RTP, DDR4_RON_LIVE_FORMULA, DDR4_RTT_NOM_PARK_FORMULA,
    DDR4_RTT_WR_LIVE_FORMULA, DDR4_TCCD_L, DIMM_DECODE, EM_DASH, Extra, INTRA_CHANNEL, MemoryClock,
    RANK_OCCUPANCY, READ_TO_READ, Row, SCHEDULER, Side, Value, WRITE_TO_WRITE, ddr4_mode_field,
    ddr4_timing_comparison, dimm_configurations, expected_rank_mask, populated_register, tag_rank,
};

const DATA: u64 = 0x41c8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Calibration,
    Mode(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Command {
    rank: u32,
    kind: Kind,
    data: u32,
    raw: u32,
    control: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wiring {
    mirrored: bool,
    x8: bool,
}

impl Wiring {
    // SiliconPreMem fff79888..fff7991e. Each exchange is its own inverse.
    // A3/A4, A5/A6, A7/A8, A11/A13, BA0/BA1 and (x8 only) BG0/BG1.
    fn remap(self, mut data: u32) -> u32 {
        if self.mirrored {
            for (a, b) in [(3, 4), (5, 6), (7, 8), (11, 13), (24, 25), (26, 27)] {
                if a == 26 && !self.x8 {
                    continue;
                }
                let different = ((data >> a) ^ (data >> b)) & 1;
                data ^= (different << a) | (different << b);
            }
        }
        data
    }
}

type RankMap = [Option<Wiring>; 4];

fn wiring(base: u64, ch: usize, channel: u64, ranks: [u32; 2]) -> Option<RankMap> {
    let scheduler = populated_register(channel, SCHEDULER)?;
    if scheduler & 3 != 0 {
        return None;
    }
    // fff97c2f..fff97d4f copies MRC bytes 4942h and 4965h into
    // scheduler bits 8+slot and 10+slot, the same inputs used by
    // fff7995b and fff798f1. Slot order can differ from size order.
    let largest = populated_register(base, INTRA_CHANNEL[ch])? & 1;
    let dimms = dimm_configurations(
        populated_register(base, DIMM_DECODE[ch])?,
        Some((largest, scheduler)),
    )?;
    let mut map = [None; 4];
    for dimm in dimms {
        let slot = dimm.slot? as usize;
        let x8 = dimm.scheduler_x8?;
        if dimm.geometry.package_ranks != ranks[slot]
            || dimm.geometry.device_width != if x8 { 8 } else { 16 }
        {
            continue;
        }
        map[slot * 2] = Some(Wiring {
            mirrored: false,
            x8,
        });
        if ranks[slot] == 2 {
            map[slot * 2 + 1] = Some(Wiring {
                mirrored: dimm.rank1_mirrored?,
                x8,
            });
        }
    }
    Some(map)
}

// BIOS 1302 SiliconPreMem fff799be..fff79a59. Low dword carries
// bank and address, high dword carries command and active-low CS.
fn decode_port(raw: u32, control: u32, occupied: u32, map: RankMap) -> Option<Command> {
    let selected = !control & 15;
    if !selected.is_power_of_two() || occupied & selected == 0 {
        return None;
    }
    let rank = selected.trailing_zeros();
    let data = if control & !15 == 0x0f00_0800 && rank % 2 == 1 {
        map[rank as usize]?.remap(raw)
    } else {
        raw
    };
    let kind = match control & !15 {
        // fff7b0ca..fff7b0e4, fff7b1ce and fff7b216. A10 selects
        // long calibration and is unchanged by rank mirroring.
        0x0f00_0e00 if matches!(data, 0 | 0x400) => Kind::Calibration,
        // Check MR number only after undoing any bank swaps.
        0x0f00_0800 if data & 0x00ff_c000 == 0 && data >> 24 <= 6 => Kind::Mode(data >> 24),
        _ => return None,
    };
    Some(Command {
        rank,
        kind,
        data,
        raw,
        control,
    })
}

fn sample(base: u64, mask: u32, map: RankMap) -> Option<Command> {
    let read = || {
        Some((
            populated_register(base, DATA)?,
            populated_register(base, DATA + 4)?,
        ))
    };
    let pair = read()?;
    if read()? != pair {
        return None;
    }
    decode_port(pair.0, pair.1, mask, map)
}

fn cl(word: u32) -> Option<&'static str> {
    let code = ((word >> 8) & 16) | ((word >> 3) & 14) | ((word >> 2) & 1);
    ddr4_mode_field(code, 0, 5, DDR4_MR_CAS_LATENCY)
}

fn wr_rtp(word: u32) -> Option<(u32, u32)> {
    let code = ((word >> 10) & 8) | ((word >> 9) & 7);
    DDR4_MR_WR_RTP
        .iter()
        .find_map(|&(k, pair)| (k == u64::from(code)).then_some(pair))
}

fn tccd(word: u32) -> Option<u32> {
    let code = (word >> 10) & 7;
    DDR4_TCCD_L
        .iter()
        .find_map(|&(k, v)| (k == u64::from(code)).then_some(v as u32))
}

pub(super) fn timing_rows(
    channels: [Option<u64>; 2],
    clock: Option<MemoryClock>,
    rank: u32,
    byte: Option<u32>,
    mr: u32,
    words: [Option<u32>; 2],
) -> Vec<Row> {
    let (source, details) = match byte {
        Some(b) => (
            format!("last MR6 R{rank} B{b}"),
            "Last per-device command at 0x4214 for this byte only. Later commands can change DRAM state.",
        ),
        None => (
            format!("staged MR{mr} R{rank}"),
            "Rank buffer at 0x41C8/0x41CC. Execution and current DRAM state are unknown.",
        ),
    };
    let mut result = Vec::new();
    let mut add = |name: &str, values: [Option<String>; 2], cycles: bool| {
        let mask = i64::from(values[0].is_some()) | (i64::from(values[1].is_some()) << 1);
        if mask == 0 {
            return;
        }
        let [a, b] = values.map(|v| Side::value(Value::text(v.unwrap_or_else(|| EM_DASH.into()))));
        let mut row = Row::new(
            format!("{name} ({source})"),
            "MR Command Timings",
            "Timings",
            "Left",
        )
        .with_sides(a.named("ChA"), b.named("ChB"))
        .with_extra("dimm_slot", Extra::Int(i64::from(rank / 2)))
        .with_extra("rank_channels", Extra::Int(mask))
        .with_extra(
            "advanced_details",
            Extra::Str(if cycles {
                details.into()
            } else if mr == 6 {
                format!(
                    "{details} Controller same-group spacing / command tCCD_L in DCLK at capture."
                )
            } else {
                let note = if name == "Estimated tWR delta" {
                    " Uses MR2 shadow CWL and staged burst mode with zero additive and parity latency, CRC off."
                } else {
                    ""
                };
                format!("{details} Indicated source minus staged timing in DCLK at capture.{note}")
            }),
        );
        if cycles && let Some(rate @ (MemoryClock::SystemAgent(_) | MemoryClock::Mrc(_))) = clock {
            row = row.with_extra(
                "ddr_transfers_per_second",
                Extra::Int((rate.mts() * 1_000_000.0).round() as i64),
            );
        }
        result.push(row);
    };
    let delta = |actual: u32, staged: u32| format!("{:+} DCLK", actual as i32 - staged as i32);
    match mr {
        0 => {
            add(
                "tCL_MR",
                words.map(|w| w.and_then(cl).map(String::from)),
                true,
            );
            let pairs = words.map(|w| w.and_then(wr_rtp));
            add(
                "tWR_MR",
                pairs.map(|p| p.map(|(wr, _)| wr.to_string())),
                true,
            );
            add(
                "tRTP_MR",
                pairs.map(|p| p.map(|(_, rtp)| rtp.to_string())),
                true,
            );
            add(
                "Controller tCL delta",
                [0, 1].map(|ch| {
                    let actual = (populated_register(channels[ch]?, super::ODT_TIMING)? >> 16) & 31;
                    let staged = cl(words[ch]?)?.parse().ok()?;
                    (actual >= 5).then(|| delta(actual, staged))
                }),
                false,
            );
            add(
                "Controller tRTP delta",
                [0, 1].map(|ch| {
                    let actual = (populated_register(channels[ch]?, super::PRECHARGE)? >> 16) & 15;
                    let (_, staged) = pairs[ch]?;
                    (actual >= 6).then(|| delta(actual, staged))
                }),
                false,
            );
            add(
                "Estimated tWR delta",
                [0, 1].map(|ch| {
                    let burst = match words[ch]? & 3 {
                        0 | 1 => 4,
                        2 => 2,
                        _ => return None,
                    };
                    let (actual, _) = super::mr2_recovery(channels[ch]?, burst)?;
                    Some(delta(actual, pairs[ch]?.0))
                }),
                false,
            );
        }
        2 => {
            let cwl = |word| ddr4_mode_field(word, 3, 3, DDR4_MR_CWL);
            let staged = words.map(|w| cwl(w?));
            add("tCWL_MR", staged.map(|v| v.map(String::from)), true);
            add(
                "Controller CWL delta",
                [0, 1].map(|ch| {
                    Some(delta(
                        super::controller_cwl(channels[ch]?)?,
                        staged[ch]?.parse().ok()?,
                    ))
                }),
                false,
            );
            add(
                "Shadow CWL delta",
                [0, 1].map(|ch| {
                    let actual = cwl(super::ddr4_mr2_shadow(channels[ch]?)?)?.parse().ok()?;
                    Some(delta(actual, staged[ch]?.parse().ok()?))
                }),
                false,
            );
        }
        6 => {
            let minimum = words.map(|w| w.and_then(tccd));
            add("tCCD_L_MR", minimum.map(|v| v.map(|n| n.to_string())), true);
            for (name, offset) in [
                ("tRDRD_sg vs MR6", READ_TO_READ),
                ("tWRWR_sg vs MR6", WRITE_TO_WRITE),
            ] {
                add(
                    name,
                    [0, 1].map(|ch| {
                        let required = minimum[ch]?;
                        let spacing = populated_register(channels[ch]?, offset)? & 63;
                        (spacing >= 4).then(|| ddr4_timing_comparison(spacing, required))
                    }),
                    false,
                );
            }
        }
        _ => {}
    }
    result
}

pub(super) fn rows(
    base: u64,
    channels: [Option<u64>; 2],
    ranks: [[u32; 2]; 2],
    clock: Option<MemoryClock>,
) -> Vec<Row> {
    let masks = [0, 1].map(|ch| {
        let mask = populated_register(channels[ch]?, RANK_OCCUPANCY)? & 15;
        (mask != 0 && ranks[ch].iter().all(|&n| n <= 2) && mask == expected_rank_mask(ranks[ch]))
            .then_some(mask)
    });
    let maps = [0, 1].map(|ch| {
        masks[ch]
            .and_then(|_| wiring(base, ch, channels[ch]?, ranks[ch]))
            .unwrap_or([None; 4])
    });
    let samples = [0, 1].map(|ch| masks[ch].and_then(|mask| sample(channels[ch]?, mask, maps[ch])));
    let mut rows = Vec::new();
    for rank in 0..4 {
        let devices = maps.map(|map| map[rank]);
        if devices == [None, None] {
            continue;
        }
        let visible = [0, 1].map(|ch| {
            if devices[ch].is_some() {
                ranks[ch]
            } else {
                [0, 0]
            }
        });
        let mut add = |name: &str, render: fn(Wiring) -> String| {
            let [a, b] = devices
                .map(|w| Side::value(Value::text(w.map(render).unwrap_or_else(|| EM_DASH.into()))));
            let mut row = Row::new(format!("Rank {rank} {name}"), "DDR4 Command Wiring", "Training", "Right")
                .with_sides(a.named("ChA"), b.named("ChB"))
                .with_extra("dimm_slot", Extra::Int((rank / 2) as i64))
                .with_extra("advanced_details", Extra::Str(
                    "BIOS 1302 rank wiring from DIMM geometry and scheduler settings. Bank codes are hexadecimal in logical MR0 through MR6 order. Mirroring exchanges A3/A4, A5/A6, A7/A8, A11/A13, BA0/BA1 and, for x8 devices, BG0/BG1.".into()));
            tag_rank(&mut row, rank as u32, visible);
            rows.push(row);
        };
        add("Command Address", |w| {
            format!(
                "{} ×{}",
                if w.mirrored { "Mirrored" } else { "Standard" },
                if w.x8 { 8 } else { 16 }
            )
        });
        add("MR0–6 Bank Codes", |w| {
            (0..=6)
                .map(|mr| format!("{:X}", w.remap(mr << 24) >> 24))
                .collect::<Vec<_>>()
                .join(" ")
        });
    }
    for (index, &entry) in samples.iter().enumerate() {
        let Some(Command { rank, kind, .. }) = entry else {
            continue;
        };
        let matching = samples.map(|s| s.filter(|c| c.rank == rank && c.kind == kind));
        if index == 1 && matching[0].is_some() {
            continue;
        }
        let visible = [0, 1].map(|ch| {
            if matching[ch].is_some() {
                ranks[ch]
            } else {
                [0, 0]
            }
        });
        let prefix = match kind {
            Kind::Calibration => format!("Rank {rank} ZQ"),
            Kind::Mode(mr) => format!("Rank {rank} MR{mr}"),
        };
        let row = |label: &str, render: &dyn Fn(Command) -> String| {
            let [a, b] = matching
                .map(|s| Side::value(Value::text(s.map(render).unwrap_or_else(|| EM_DASH.into()))));
            let mut row = Row::new(format!("{prefix} {label}"), "Rank Command Buffer", "Training", "Right")
                .with_sides(a.named("ChA"), b.named("ChB"))
                .with_extra("dimm_slot", Extra::Int(i64::from(rank / 2)))
                .with_extra("advanced_details", Extra::Str(
                    "BIOS 1302 staging buffer at channel offsets 0x41C8 and 0x41CC. Snapshot only. A staged command cannot confirm execution or current DRAM state.".into()
                ));
            if let Kind::Mode(mr) = kind {
                row = row
                    .with_extra("mr_source", Extra::Str("rank_buffer".into()))
                    .with_extra("mr_number", Extra::Int(i64::from(mr)));
            }
            tag_rank(&mut row, rank, visible);
            row
        };
        rows.push(row("Buffer Control", &|c| format!("0x{:08X}", c.control)));
        rows.push(row("Buffer Data", &|c| format!("0x{:08X}", c.raw)));
        rows.push(match kind {
            Kind::Calibration => row("Calibration Command", &|c| {
                if c.data == 0 {
                    "ZQCS (short)".into()
                } else {
                    "ZQCL (long)".into()
                }
            }),
            Kind::Mode(_) => row("Staged Payload", &|c| format!("0x{:04X}", c.data & 0x3fff))
                .with_extra("mr_word", Extra::Bool(true)),
        });
        let Kind::Mode(mr) = kind else { continue };
        let rate = clock
            .filter(|c| !matches!(c, MemoryClock::Smbios(_)))
            .map(|c| c.mts().round() as u32);
        rows.push(super::mr_bit_row(
            row("Staged A13–A0", &|c| {
                super::mr_address_bits(c.data, 0x3fff)
            }),
            "Logical address after reversing rank mirroring.",
        ));
        rows.push(row("Staged vs Cold XOR", &|c| {
            super::mr_init_difference(u64::from(mr), c.data, rate).unwrap_or_else(|| EM_DASH.into())
        }).with_extra("mr_bits", Extra::Bool(true))
            .with_extra("mr_source", Extra::Str("comparison".into()))
            .with_extra("advanced_details", Extra::Str(
                "Staged logical address XOR BIOS 1302 cold reference, limited to known fields. A staged command does not confirm execution.".into()
            )));
        rows.extend(timing_rows(
            channels,
            clock,
            rank,
            None,
            mr,
            matching.map(|s| s.map(|v| v.data & 0x3fff)),
        ));
        let termination = [
            ("RON", 1, 1, 2, Some(DDR4_RON_LIVE_FORMULA)),
            ("RTT NOM", 1, 8, 3, Some(DDR4_RTT_NOM_PARK_FORMULA)),
            ("CWL", 2, 3, 3, Some(DDR4_MR_CWL)),
            ("RTT WR", 2, 9, 3, Some(DDR4_RTT_WR_LIVE_FORMULA)),
            ("RTT PARK", 5, 6, 3, Some(DDR4_RTT_NOM_PARK_FORMULA)),
        ];
        for &(name, register, start, width, table) in DDR4_MISC_MODE_REGISTER_FIELDS
            .iter()
            .chain(DDR4_ADVANCED_MODE_REGISTER_FIELDS)
            .chain(&termination)
        {
            if register != u64::from(mr) {
                continue;
            }
            rows.push(row(&format!("Staged {name}"), &|c| match table {
                Some(t) => ddr4_mode_field(c.data, start, width, t)
                    .unwrap_or("Reserved")
                    .into(),
                None => ((c.data >> start) & ((1 << width) - 1)).to_string(),
            }));
        }
        if mr == 0 {
            rows.push(row("Staged CL", &|c| {
                cl(c.data).unwrap_or("Reserved").into()
            }));
            rows.push(row("Staged WR / RTP", &|c| {
                wr_rtp(c.data)
                    .map_or_else(|| "Reserved".into(), |(wr, rtp)| format!("{wr} / {rtp}"))
            }));
        } else if mr == 6 {
            rows.push(row("Staged DQ VREF", &|c| {
                crate::intel::intel_timings::registers::ddr4_vref_hundredths(c.data).map_or_else(
                    || "Reserved".into(),
                    |pct| format!("{}.{:02}%", pct / 100, pct % 100),
                )
            }));
            rows.push(row("Staged tCCD_L", &|c| {
                tccd(c.data).map_or_else(|| "Reserved".into(), |clocks| format!("{clocks} DCLK"))
            }));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrored_banks_and_addresses_reverse_the_firmware_encoder() {
        for x8 in [false, true] {
            let wiring = Wiring { mirrored: true, x8 };
            let banks = if x8 {
                [0, 2, 1, 3, 8, 10, 9]
            } else {
                [0, 2, 1, 3, 4, 6, 5]
            };
            for (mr, bank) in banks.into_iter().enumerate() {
                for address in 0..0x4000_u32 {
                    // Independent mask-and-shift encoding from fff79888.
                    let wire =
                        (address & 0xfe07) | ((address >> 1) & 0xa8) | ((address & 0xa8) << 1);
                    let wire = (wire & 0xd7ff) | ((wire >> 2) & 0x800) | ((wire & 0x800) << 2);
                    assert_eq!(
                        wiring.remap((bank << 24) | wire),
                        ((mr as u32) << 24) | address
                    );
                }
            }
        }
    }

    #[test]
    fn only_recognized_single_rank_commands_are_decoded() {
        let decode = |data, control, occupied| decode_port(data, control, occupied, [None; 4]);
        let control = 0x0f00_0e0b;
        assert_eq!(decode(0, control, 4).unwrap().kind, Kind::Calibration);
        assert_eq!(decode(0x400, control, 4).unwrap().rank, 2);
        assert_eq!(decode(0x400, 0x0f00_0e07, 12).unwrap().rank, 3);
        assert_eq!(
            decode(0x0300_0200, 0x0f00_080b, 4).unwrap().kind,
            Kind::Mode(3)
        );
        for (data, ctrl) in [
            (0, 0),
            (0, control | 4),
            (0, control & !1),
            (1, control),
            (0, 0x0f00_0807),
            (0x0700_0000, 0x0f00_080b),
            (0x4000, 0x0f00_080b),
            (0, 0x0f00_060b),
            (0, u32::MAX),
        ] {
            assert!(decode(data, ctrl, 15).is_none());
        }
        assert!(decode(0, control, 1).is_none());
    }
}
