//! Timing constraints common to all verified DDR4 modules on Z270.
use super::{SpdProfile, SpdRecord, Z270_SECONDARY_TIMINGS, cas_ranges};
use std::collections::BTreeMap;

// The Timings view uses the JEDEC grade on each channel, including a
// single-DIMM channel. The SPD view compares whole kits and XMP slots too.
pub(crate) const CHANNEL_LIMITS: [(&str, &[&str]); 12] = [
    ("CAS options", &["cas_options_mask"]),
    ("tRCD / tRP / tRAS / tRC", &["trcd", "trp", "tras", "trc"]),
    (
        "tRRD_S / tRRD_L / tFAW",
        &["trrd_s_nck", "trrd_l_nck", "tfaw_nck"],
    ),
    (
        "tWR / tWTR_S / tWTR_L",
        &["twr_nck", "twtr_s_nck", "twtr_l_nck"],
    ),
    ("tCCD_L", &["tccd_l_nck"]),
    ("tRFC1", &["trfc1_nck"]),
    ("tRFC2", &["trfc2_nck"]),
    ("tRFC4", &["trfc4_nck"]),
    ("tXS", &["txs_nck"]),
    ("tXS_FAST / tXS_ABORT", &["txs_fast_nck"]),
    ("tXPR", &["txpr"]),
    ("tXSDLL", &["txsdll_nck"]),
];

fn highest<'a>(mut profiles: impl Iterator<Item = &'a SpdProfile>, key: &str) -> Option<i64> {
    profiles.try_fold(0, |highest, p| {
        let clocks = p.get(key)?.as_int()?;
        (clocks > 0).then_some(highest.max(clocks))
    })
}

fn common_cas<'a>(mut profiles: impl Iterator<Item = &'a SpdProfile>) -> Option<Vec<i64>> {
    let mask = profiles.try_fold(i64::MAX, |bits, p| {
        let options = p.get("cas_options_mask")?.as_int()?;
        (options >= 0).then_some(bits & options)
    })?;
    Some((7..=52).filter(|cl| mask & (1_i64 << cl) != 0).collect())
}

pub(crate) fn channel_limits(
    modules: &[SpdRecord],
    inventory: &[super::DimmModule],
    ranks: [[u32; 2]; 2],
    rate: u32,
) -> [[Option<String>; CHANNEL_LIMITS.len()]; 2] {
    let verified = super::verified_spd_slots(modules, inventory);
    [0, 1].map(|ch| {
        let slots = [["A1", "A2"], ["B1", "B2"]][ch];
        let mut profiles = Vec::new();
        for (slot, count) in slots.into_iter().zip(ranks[ch]) {
            let installed = inventory
                .iter()
                .any(|d| d.slot.as_deref() == Some(slot) && d.capacity_gb > 0);
            if installed != (count > 0) {
                return Default::default();
            }
            if !installed {
                continue;
            }
            let Some(index) = verified.iter().position(|s| *s == Some(slot)) else {
                return Default::default();
            };
            let mut matches = modules[index].profiles.iter().filter(|p| {
                p.get("name")
                    .and_then(super::SpdValue::as_str)
                    .is_some_and(|s| s.starts_with("JEDEC "))
                    && super::ddr4_profile_rate(p) == Some(super::grade(rate))
            });
            let Some(mut profile) = matches.next().cloned() else {
                return Default::default();
            };
            if matches.next().is_some()
                || !profile
                    .get("tck_ps")
                    .and_then(super::SpdValue::as_int)
                    .is_some_and(|v| v > 0)
                || profiles
                    .first()
                    .is_some_and(|p: &SpdProfile| p.get("tck_ps") != profile.get("tck_ps"))
            {
                return Default::default();
            }
            super::secondary_minima(&mut profile, None);
            profiles.push(profile);
        }
        if profiles.is_empty() {
            return Default::default();
        }
        CHANNEL_LIMITS.map(|(_, keys)| {
            if keys == ["cas_options_mask"] {
                return common_cas(profiles.iter()).map(|codes| cas_ranges(&codes));
            }
            group_text(
                &keys
                    .iter()
                    .map(|key| highest(profiles.iter(), key))
                    .collect::<Vec<_>>(),
            )
        })
    })
}

type Secondary = [Option<i64>; Z270_SECONDARY_TIMINGS.len()];
const OUTPUTS: [&str; 9] = [
    "common_cas",
    "common_primary",
    "common_running",
    "common_activation",
    "common_write",
    "common_cas_delay",
    "common_refresh",
    "common_exit",
    "common_secondary",
];

fn group_text(values: &[Option<i64>]) -> Option<String> {
    values.iter().any(Option::is_some).then(|| {
        values
            .iter()
            .map(|v| v.map_or_else(|| "—".into(), |v| v.to_string()))
            .collect::<Vec<_>>()
            .join(" / ")
    })
}

fn secondary_check(profile: &SpdProfile, limits: Secondary, active: Secondary) -> Option<String> {
    let mut checked = 0;
    let mut below = Vec::new();
    for (i, &(_, name, comparison, _)) in Z270_SECONDARY_TIMINGS.iter().enumerate() {
        // The per-DIMM pass clears these keys before checking the running
        // rate and refresh policy. Reuse its eligibility and numeric sample.
        if !profile.contains_key(comparison) {
            continue;
        }
        let (Some(actual), Some(minimum)) = (active[i], limits[i]) else {
            continue;
        };
        checked += 1;
        if actual < minimum {
            below.push(name);
        }
    }
    (checked > 0).then(|| {
        if below.is_empty() {
            format!("Meets minima ({checked} checked)")
        } else {
            format!("{} below shared min.", below.join(", "))
        }
    })
}

// Match the actual period and voltage as well as the rounded grade. Two
// same-speed XMP profiles can use different clocks or different slots.
fn identity(profile: &SpdProfile) -> Option<(String, i64, i64, i64)> {
    let name = profile.get("name")?.as_str()?;
    let slot = if name.starts_with("JEDEC ") {
        0
    } else if name.starts_with("XMP-") {
        let n = profile.get("xmp_slot")?.as_int()?;
        (1..=2).contains(&n).then_some(n)?
    } else {
        return None;
    };
    let ps = profile.get("tck_ps")?.as_int()?;
    let mv = profile.get("voltage_mv")?.as_int()?;
    (ps > 0 && mv > 0).then(|| (name.to_owned(), slot, ps, mv))
}

pub(super) fn compare(
    modules: &mut [SpdRecord],
    channels: &[Option<usize>],
    population: [Option<i64>; 2],
    inventory_count: usize,
    live: [[Option<i64>; 4]; 2],
    secondary: [Secondary; 2],
) {
    for profile in modules.iter_mut().flat_map(|m| &mut m.profiles) {
        for key in OUTPUTS {
            profile.remove(key);
        }
    }
    if modules.len() < 2 || modules.len() != inventory_count || channels.len() != modules.len() {
        return;
    }
    let mut counts = [0_i64; 2];
    for &channel in channels {
        let Some(ch @ 0..=1) = channel else { return };
        counts[ch] += 1;
    }
    if counts.map(Some) != population {
        return;
    }
    let mut groups = BTreeMap::new();
    for (module, record) in modules.iter().enumerate() {
        for (index, profile) in record.profiles.iter().enumerate() {
            if let Some(key) = identity(profile) {
                groups
                    .entry(key)
                    .or_insert_with(Vec::new)
                    .push((module, index));
            }
        }
    }
    for positions in groups.into_values() {
        // Records were visited in module order. Require one entry per DIMM.
        if positions.len() != modules.len()
            || positions.iter().enumerate().any(|(i, &(m, _))| m != i)
        {
            continue;
        }
        let profiles = || positions.iter().map(|&(m, p)| &modules[m].profiles[p]);
        let maximum = |key: &str| highest(profiles(), key);
        let shared = Z270_SECONDARY_TIMINGS.map(|(_, _, _, key)| maximum(key));
        let grouped = [
            (
                "common_exit",
                group_text(&[maximum("txs_nck"), maximum("txs_fast_nck")]),
            ),
            ("common_activation", group_text(&shared[0..3])),
            ("common_write", group_text(&shared[3..6])),
            ("common_cas_delay", group_text(&[shared[6], maximum("trc")])),
            (
                "common_refresh",
                group_text(&[shared[7], maximum("trfc2_nck"), maximum("trfc4_nck")]),
            ),
        ];
        let limits = ["trcd", "trp", "tras"].map(maximum);
        let available = common_cas(profiles());
        let options = available.as_deref().unwrap_or_default();
        let ranges = cas_ranges(options);
        let primary = match (options.first(), limits) {
            (Some(cl), [Some(rcd), Some(rp), Some(ras)]) => Some(format!("{cl}-{rcd}-{rp}-{ras}")),
            _ => None,
        };
        for (m, p) in positions {
            let profile = &mut modules[m].profiles[p];
            let Some(ch) = channels[m] else { continue };
            for (key, text) in &grouped {
                if let Some(text) = text {
                    profile.insert(*key, text.clone().into());
                }
            }
            if let Some(check) = secondary_check(profile, shared, secondary[ch]) {
                profile.insert("common_secondary", check.into());
            }
            if available.is_none() {
                continue;
            }
            profile.insert("common_cas", ranges.clone().into());
            if let Some(text) = &primary {
                profile.insert("common_primary", text.clone().into());
            }
            // Running CAS was set only for the verified current speed.
            if !profile.contains_key("running_cas_check") {
                continue;
            }
            let [Some(cl), Some(rcd), Some(rp), Some(ras)] = live[ch] else {
                continue;
            };
            let [Some(min_rcd), Some(min_rp), Some(min_ras)] = limits else {
                continue;
            };
            let mut failed = Vec::new();
            if !options.contains(&cl) {
                failed.push("CL");
            }
            if rcd < min_rcd {
                failed.push("tRCD");
            }
            if rp < min_rp {
                failed.push("tRP");
            }
            if ras < min_ras {
                failed.push("tRAS");
            }
            let result = if failed.is_empty() {
                "Meets shared timings".into()
            } else {
                format!("Check {}", failed.join(", "))
            };
            profile.insert("common_running", result.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(mask: i64, rcd: i64) -> SpdRecord {
        let profile = SpdProfile::from([
            ("name", "XMP-2400".into()),
            ("xmp_slot", 1_i64.into()),
            ("tck_ps", 833_i64.into()),
            ("voltage_mv", 1200_i64.into()),
            ("cas_options_mask", mask.into()),
            ("trcd", rcd.into()),
            ("trp", 15_i64.into()),
            ("tras", 35_i64.into()),
            ("running_cas_check", "CL16 supported".into()),
        ]);
        SpdRecord {
            profiles: vec![profile],
            ..Default::default()
        }
    }

    fn check(modules: &mut [SpdRecord]) {
        compare(
            modules,
            &[Some(0), Some(1)],
            [Some(1); 2],
            2,
            [[16, 15, 15, 35].map(Some), [18, 17, 15, 36].map(Some)],
            [[None; Z270_SECONDARY_TIMINGS.len()]; 2],
        );
    }

    #[test]
    fn channel_limits_require_complete_verified_jedec_population() {
        use super::super::DimmModule;
        let inventory = ["A1", "A2", "B2"].map(|slot| DimmModule {
            slot: Some(slot.into()),
            capacity_gb: 4,
            serial_number: format!("123456{slot}"),
            ..Default::default()
        });
        let mut records: Vec<_> = inventory
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let mut record = module((1 << 16) | (1 << (13 + i)), 15 + i as i64);
                record.set("slot", d.slot.clone().unwrap());
                record.set("serial_number", d.serial_number.clone());
                record.set("spd_base_crc", "Valid");
                let mut p = record.profiles[0].clone();
                p.insert("name", "JEDEC 2400".into());
                p.insert("data_rate", "DDR4-2400".into());
                p.insert("trfc2", if i == 1 { "160 ns" } else { "110 ns" }.into());
                record.profiles.push(p);
                record
            })
            .collect();
        let ranks = [[1, 1], [0, 1]];
        let check = |m: &[SpdRecord]| channel_limits(m, &inventory, ranks, 2400);
        let [a, b] = check(&records);
        assert_eq!(a[0].as_deref(), Some("16"));
        assert_eq!(a[1].as_deref(), Some("16 / 15 / 35 / —"));
        assert_eq!(a[6].as_deref(), Some("193"));
        assert_eq!(b[6].as_deref(), Some("133"));
        assert!(
            channel_limits(&records, &inventory, ranks, 2133)
                .iter()
                .flatten()
                .all(Option::is_none)
        );
        assert!(
            channel_limits(&records, &inventory, [[0, 1], [0, 1]], 2400)[0]
                .iter()
                .all(Option::is_none)
        );
        records[1].profiles[1].remove("trfc2");
        assert!(check(&records)[0][6].is_none());
        let duplicate = records[1].profiles[1].clone();
        records[1].profiles.push(duplicate);
        assert!(check(&records)[0].iter().all(Option::is_none));
        records[1].profiles.pop();
        records[0].set("spd_base_crc", "Invalid");
        let [a, remaining] = check(&records);
        assert!(a.iter().all(Option::is_none));
        assert_eq!(remaining, b);
    }

    #[test]
    fn shared_secondary_requires_each_minimum_but_not_a_cas_bitmap() {
        let mut modules = [module(1 << 16, 15), module(1 << 16, 15)];
        modules[1].profiles[0].remove("cas_options_mask");
        let samples = [
            [4, 7, 24, 18, 3, 9, 6, 310, 322, 768],
            [5, 8, 25, 18, 3, 9, 6, 315, 327, 768],
        ];
        for (module, values) in modules.iter_mut().zip(samples) {
            let profile = &mut module.profiles[0];
            for ((_, _, output, nck), value) in Z270_SECONDARY_TIMINGS.into_iter().zip(values) {
                profile.insert(nck, i64::from(value).into());
                profile.insert(output, "available".into());
            }
            profile.insert("trfc2_nck", 193_i64.into());
            profile.insert("trc", 55_i64.into());
        }
        modules[0].profiles[0].remove("twr_nck");
        let run = |modules: &mut [SpdRecord]| {
            compare(
                modules,
                &[Some(0), Some(1)],
                [Some(1); 2],
                2,
                [[None; 4]; 2],
                samples.map(|row| row.map(|v| Some(i64::from(v)))),
            )
        };
        run(&mut modules);
        let show = |m: &SpdRecord, key| m.profile_text(0, key).unwrap();
        assert_eq!(show(&modules[0], "common_activation"), "5 / 8 / 25");
        assert_eq!(show(&modules[1], "common_write"), "— / 3 / 9");
        assert_eq!(show(&modules[0], "common_cas_delay"), "6 / 55");
        assert_eq!(show(&modules[1], "common_refresh"), "315 / 193 / —");
        assert_eq!(
            show(&modules[0], "common_secondary"),
            "tRRD_S, tRRD_L, tFAW, tRFC1, tXS below shared min."
        );
        assert_eq!(
            show(&modules[1], "common_secondary"),
            "Meets minima (9 checked)"
        );
        modules[0].profiles[0].remove("trfc1_cycles");
        modules[0].profiles[0].remove("txs_cycles");
        for (_, _, output, _) in Z270_SECONDARY_TIMINGS {
            modules[1].profiles[0].remove(output);
        }
        run(&mut modules);
        assert_eq!(
            show(&modules[0], "common_secondary"),
            "tRRD_S, tRRD_L, tFAW below shared min."
        );
        assert_eq!(modules[1].profile_text(0, "common_secondary"), None);
        modules[0].profiles[0].insert("tck_ps", 834_i64.into());
        run(&mut modules);
        for key in OUTPUTS {
            assert_eq!(modules[0].profile_text(0, key), None);
        }
    }

    #[test]
    fn common_mask_and_slowest_constraints_check_each_channel_separately() {
        let mut modules = [module(0b1111 << 15, 15), module(0b101 << 16, 17)];
        check(&mut modules);
        assert_eq!(
            modules[0].profile_text(0, "common_cas").as_deref(),
            Some("16, 18")
        );
        assert_eq!(
            modules[1].profile_text(0, "common_primary").as_deref(),
            Some("16-17-15-35")
        );
        assert_eq!(
            modules[0].profile_text(0, "common_running").as_deref(),
            Some("Check tRCD")
        );
        assert_eq!(
            modules[1].profile_text(0, "common_running").as_deref(),
            Some("Meets shared timings")
        );
        modules[1].profiles[0].insert("cas_options_mask", (1_i64 << 19).into());
        check(&mut modules);
        assert_eq!(
            modules[0].profile_text(0, "common_cas").as_deref(),
            Some("None")
        );
        assert_eq!(modules[0].profile_text(0, "common_primary"), None);
        assert_eq!(
            modules[1].profile_text(0, "common_running").as_deref(),
            Some("Check CL")
        );
    }

    #[test]
    fn four_dimms_use_all_slots_and_reject_duplicate_profiles() {
        let mut modules = [
            module(0b111 << 15, 15),
            module(0b110 << 15, 16),
            module(0b111 << 15, 15),
            module(0b101 << 15, 18),
        ];
        modules[2].profiles[0].insert("trp", 17_i64.into());
        modules[0].profiles[0].insert("tras", 38_i64.into());
        let run = |modules: &mut [SpdRecord]| {
            compare(
                modules,
                &[Some(1), Some(0), Some(0), Some(1)],
                [Some(2); 2],
                4,
                [[17, 18, 17, 38].map(Some), [17, 18, 16, 35].map(Some)],
                [[None; Z270_SECONDARY_TIMINGS.len()]; 2],
            )
        };
        run(&mut modules);
        for module in &modules {
            assert_eq!(
                module.profile_text(0, "common_primary").as_deref(),
                Some("17-18-17-38")
            );
        }
        assert_eq!(
            modules[0].profile_text(0, "common_running").as_deref(),
            Some("Check tRP, tRAS")
        );
        assert_eq!(
            modules[1].profile_text(0, "common_running").as_deref(),
            Some("Meets shared timings")
        );
        let duplicate = modules[0].profiles[0].clone();
        modules[0].profiles.push(duplicate);
        run(&mut modules);
        assert!(
            modules
                .iter()
                .all(|m| m.profile_text(0, "common_cas").is_none())
        );
    }

    #[test]
    fn incomplete_or_ambiguous_matches_clear_shared_results() {
        let mut modules = [module(1 << 16, 15), module(1 << 16, 15)];
        modules[0].profiles[0].remove("running_cas_check");
        check(&mut modules);
        assert_eq!(modules[0].profile_text(0, "common_running"), None);
        assert!(modules[0].profile_text(0, "common_cas").is_some());
        for (key, value) in [("xmp_slot", 2_i64), ("voltage_mv", 1350), ("tck_ps", 834)] {
            let mut other = modules.clone();
            other[1].profiles[0].insert(key, value.into());
            check(&mut other);
            assert_eq!(other[0].profile_text(0, "common_cas"), None);
        }
        for (channels, counts, n) in [
            ([Some(0), None], [Some(1); 2], 2),
            ([Some(0), Some(1)], [Some(1), Some(2)], 2),
            ([Some(0), Some(1)], [Some(1); 2], 3),
        ] {
            let mut other = modules.clone();
            compare(
                &mut other,
                &channels,
                counts,
                n,
                [[None; 4]; 2],
                [[None; Z270_SECONDARY_TIMINGS.len()]; 2],
            );
            assert_eq!(other[0].profile_text(0, "common_cas"), None);
        }
        modules[1].profiles[0].remove("cas_options_mask");
        check(&mut modules);
        assert_eq!(modules[0].profile_text(0, "common_cas"), None);
    }
}
