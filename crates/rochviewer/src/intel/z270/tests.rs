use super::*;

#[test]
fn cold_rtt_table_round_trips_the_firmware_ohms_in_slot_order() {
    // SiliconPreMem PE file offset 0x53604, 0xfffa83c0 VA.
    let bytes = [
        80,0,240, 80,0,240, 240,48,0, 240,40,240, 240,48,120, 240,60,120,
        80,0,240, 80,0,240, 240,48,0, 240,48,240, 240,40,120, 240,60,120,
    ];
    let mut actual = Vec::new();
    for slot in 0..2 {
        let mut single = [0, 0];
        single[slot] = 1;
        let dual = single.map(|n| n * 2);
        for ranks in [single, dual, [1, 1], [1, 2], [2, 1], [2, 2]] {
            let codes = z270e_rtt_codes(ranks, slot).unwrap();
            for (i, code) in codes.into_iter().enumerate() {
                let table = if i == 0 { DDR4_RTT_WR_LIVE_FORMULA } else { DDR4_RTT_NOM_PARK_FORMULA };
                let text = ddr4_mode_field(code, 0, 3, table).unwrap();
                actual.push(text.split_whitespace().next().unwrap().parse::<u8>().unwrap());
            }
        }
    }
    assert_eq!(actual, bytes);
    assert_eq!(z270e_rtt_codes([0, 1], 0), None);
    assert_eq!(z270e_rtt_codes([1, 3], 0), None);
}

#[test]
fn slew_intervals_use_lock_mode_and_skip_untrusted_or_bypassed_bytes() {
    let hw = FakeHardware::new().with_dword(BASE + SLEW_CONTROL, 0x040a_0e96).install();
    let mut trims = [[None; 8]; 2];
    trims[0] = [0, 2, 10, 31, 15, 1, 1, 1].map(|v| Some(v << 27));
    let mut controls = [[Some(0); 8]; 2];
    controls[0][6] = None;
    controls[0][7] = Some(DDR_IO_DQ_SLEW_BYPASSED);
    let build = |clock| slew::rows(BASE, Some(clock), &trims, &controls);
    assert!(build(MemoryClock::Smbios(2400)).is_empty());
    let rows = build(MemoryClock::Mrc(9));
    for (row, expected) in rows.iter().take(4).zip(["59 ps", "83 ps", "52 ps", "83 ps"]) {
        assert_eq!(read_value(row, None, NOT_AVAILABLE), expected);
    }
    assert_eq!(read_value(&rows[4], Some(Channel::A), NOT_AVAILABLE), "59 64 93 56 100 61 — —");
    hw.set_dword(BASE + SLEW_CONTROL, ALL_ONES_DWORD);
    assert!(build(MemoryClock::Mrc(9)).is_empty());
}

#[test]
fn rcomp_estimates_require_firmware_inputs_and_consistent_ranks() {
    let hw = FakeHardware::new()
        .with_dword(BASE + 0x3a1c, 0x1160_e7d4)
        .with_dword(BASE + 0x3a28, 0x0082_0001)
        .with_dword(BASE + 0x3a14, 0xf007_4fa0)
        .with_dword(BASE + 0x3a00, 21)
        .with_dword(BASE + 0x3a04, 25)
        .with_dword(BASE + 0x68, 0x1008_3fff)
        .with_dword(BASE + 0x168, 0x1008_3fff)
        .install();
    let mut tx = [[[None; 8]; 2]; 4];
    tx[2][0][0] = Some(58 << 20);
    tx[2][1][0] = Some(58 << 20);
    let trims = trained_compensation_trims(BASE, [Some(4), Some(1)], [[0, 1]; 2]);
    let build = |clock, mv| rcomp::rows(BASE, &tx, &trims, [[0, 1]; 2], mv, clock);
    let clock = Some(MemoryClock::Mrc(9));
    assert!(build(None, Some(1200)).is_empty());
    assert!(build(Some(MemoryClock::Smbios(2400)), Some(1200)).is_empty());
    assert!(build(clock, None).is_empty());
    let rows = build(clock, Some(1200));
    let row = |name| rows.iter().find(|r| r.name == name).unwrap();
    let read = |name| read_value(row(name), Some(Channel::A), NOT_AVAILABLE);
    assert_eq!(read("DQ ODT if R0=121 Ω"), "31 — — — — — — —");
    let comparison = |name| read_value(row(name), None, NOT_AVAILABLE);
    assert_eq!(comparison("C1 DQ ODT (100 Ω)"), "-12 → 14 (+26)");
    assert_eq!(comparison("C2 DQ Drive (26 Ω)"), "-1 → -7 (-6)");
    assert_eq!(comparison("C1 Clock (26 Ω)"), "1 → -1 (-2)");
    assert_eq!(comparison("C2 Clock (26 Ω)"), "-1 → -1 (+0)");
    assert_eq!(rows.iter().filter(|r| r.category.starts_with("RCOMP Vref")).count(), 10);
    assert_eq!(read("Rank 2 Drive if R1=75 Ω"), "39 — — — — — — —");
    assert_eq!(read("Rank 2 Tx EQ if R1=81 Ω"), "247 — — — — — — —");
    assert_eq!(row("Rank 2 Drive if R1=75 Ω").extra_int("rank_channels"), Some(1));
    assert_eq!(rows.iter().filter(|r| r.name.starts_with("DQ ODT if")).count(), 1);
    hw.set_dword(BASE + 0x3a00, ALL_ONES_DWORD);
    assert!(build(clock, Some(1200)).iter().all(|r| !r.name.contains("R1=")));
    hw.set_dword(BASE + 0x3a14, ALL_ONES_DWORD);
    assert!(build(clock, Some(1200)).is_empty());
}

#[test]
fn receive_boot_rows_require_agreeing_termination_and_trained_rank_masks() {
    let hw = FakeHardware::new()
        .with_dword(BASE + VSSHI_COMP, 0x1160_e7d4)
        .with_dword(BASE + DATA_CLOCK_BUFFER_COMP, 0x0082_0001)
        .install();
    let mut trained = [[[None; 8]; 2]; 4];
    trained[2] = [[Some(1 << 26); 8]; 2];
    let mut controls = [[Some(3 << 20); 8]; 2];
    controls[0][1] = Some(5 << 20);
    controls[0][2] = None;
    let build = |clock| z270e_rx_checks(BASE, &trained, [Some(4), Some(1)], [[0, 1]; 2],
        &controls, Some(1200), Some(clock)).into_iter()
        .filter(|r| r.category.starts_with("Rx Vref Boot")).collect::<Vec<_>>();
    assert!(build(MemoryClock::Smbios(2400)).is_empty());
    let rows = build(MemoryClock::Mrc(9));
    assert_eq!(rows.len(), 4);
    let read = |name, ch| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(ch), NOT_AVAILABLE);
    assert_eq!(read("Rx Start if ODT 60 Ω", Channel::A), "59 Ω / 872 mV / -4");
    assert_eq!(read("Rx Start if ODT 60 Ω", Channel::B), EM_DASH);
    assert_eq!(read("Rx Δ if ODT 100 Ω", Channel::A), "+17 — — +17 +17 +17 +17 +17");
    hw.set_dword(BASE + DATA_CLOCK_BUFFER_COMP, 0x0082_0002);
    assert!(build(MemoryClock::Mrc(9)).is_empty());
}

#[test]
fn mirrored_rank_commands_use_the_correct_socket_width_and_preserve_raw_data() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 12)
        .with_dword(BASE + INTRA_CHANNEL[0], 1)
        .with_dword(BASE + DIMM_DECODE[0], 0x408)
        .with_dword(BASE + SCHEDULER, (1 << 9) | (1 << 11))
        .with_dword(BASE + 0x41c8, 0x0900_2009)
        .with_dword(BASE + 0x41cc, 0x0f00_0807)
        .with_dword(b + RANK_OCCUPANCY, 3)
        .with_dword(BASE + INTRA_CHANNEL[1], 0)
        .with_dword(BASE + DIMM_DECODE[1], 0x508)
        .with_dword(b + SCHEDULER, 1 << 8)
        .with_dword(b + 0x41c8, 0x0500_2009)
        .with_dword(b + 0x41cc, 0x0f00_080d)
        .install();
    let build = || rank_command::rows(BASE, [Some(BASE), Some(b)], [[0, 2], [2, 0]], None);
    let rows = build();
    let read = |name, ch| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(ch), NOT_AVAILABLE);
    assert_eq!(read("Rank 2 Command Address", Channel::A), "Standard ×8");
    assert_eq!(read("Rank 3 Command Address", Channel::A), "Mirrored ×8");
    assert_eq!(read("Rank 1 Command Address", Channel::B), "Mirrored ×16");
    assert_eq!(read("Rank 3 MR0–6 Bank Codes", Channel::A), "0 2 1 3 8 A 9");
    assert_eq!(read("Rank 1 MR0–6 Bank Codes", Channel::B), "0 2 1 3 4 6 5");
    assert_eq!(read("Rank 3 MR6 Buffer Data", Channel::A), "0x09002009");
    assert_eq!(read("Rank 3 MR6 Staged Payload", Channel::A), "0x0811");
    assert_eq!(read("Rank 1 MR6 Staged Payload", Channel::B), "0x0811");
    assert_eq!(read("Rank 3 MR6 Staged A13–A0", Channel::A), "00 1000 0001 0001");
    assert_eq!(read("Rank 1 MR6 Staged vs Cold XOR", Channel::B), "0x0011 VrefDQ Train Value");
    assert_eq!(read("Rank 3 MR6 Staged tCCD_L", Channel::A), "6 DCLK");
    hw.set_dword(BASE + SCHEDULER, 1 << 11);
    hw.set_dword(BASE + 0x41c8, 0x0600_0811);
    assert!(build().iter().any(|r| r.name == "Rank 3 MR6 Staged Payload"));
    hw.set_dword(BASE + SCHEDULER, ALL_ONES_DWORD);
    hw.set_dword(b + SCHEDULER, (1 << 8) | (1 << 10));
    assert!(build().is_empty());
}

#[test]
fn rank_buffer_keeps_calibration_separate_from_mode_payloads() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 4)
        .with_dword(b + RANK_OCCUPANCY, 4)
        .with_dword(BASE + 0x41c8, 0)
        .with_dword(BASE + 0x41cc, 0x0f00_0e0b)
        .with_dword(b + 0x41c8, 0x400)
        .with_dword(b + 0x41cc, 0x0f00_0e0b)
        .install();
    let build = || rank_command::rows(BASE, [Some(BASE), Some(b)], [[0, 1]; 2], None);
    let rows = build();
    assert_eq!(rows.len(), 3);
    assert_eq!(read_value(&rows[2], Some(Channel::A), NOT_AVAILABLE), "ZQCS (short)");
    assert_eq!(read_value(&rows[2], Some(Channel::B), NOT_AVAILABLE), "ZQCL (long)");
    assert!(rows.iter().all(|r| r.extra_int("mr_number").is_none()));
    hw.set_dword(b + 0x41c8, 0x0500_0100);
    hw.set_dword(b + 0x41cc, 0x0f00_080b);
    let mixed = build();
    assert_eq!(mixed.iter().filter(|r| r.extra_bool("mr_word")).count(), 1);
    let word = mixed.iter().find(|r| r.extra_bool("mr_word")).unwrap();
    assert_eq!(word.extra_int("mr_number"), Some(5));
    assert_eq!(word.extra_int("rank_channels"), Some(2));
    assert_eq!(read_value(word, Some(Channel::A), NOT_AVAILABLE), EM_DASH);
    assert_eq!(read_value(word, Some(Channel::B), NOT_AVAILABLE), "0x0100");
    for (mr, payload, field, expected) in [
        (0, 0x0930, "CL", "15"), (0, 0x0930, "WR / RTP", "18 / 9"),
        (1, 0x0001, "RTT NOM", "0 RZQ OFF"), (2, 0x08e0, "CWL", "14"),
        (3, 0, "MPR Page Select", "Page 0"), (4, 0x0008, "Temp Ctrl Refresh", "Enabled"),
        (5, 0x0100, "RTT PARK", "240 RZQ"), (6, 0x0811, "tCCD_L", "6 DCLK"),
        (6, 0x08c1, "DQ VREF", "45.65%"), (6, 0x0833, "DQ VREF", "Reserved"),
    ] {
        hw.set_dword(b + 0x41c8, (mr << 24) | payload);
        let rows = build();
        let name = format!("Rank 2 MR{mr} Staged {field}");
        let decoded = rows.iter().find(|r| r.name == name).unwrap();
        assert_eq!(read_value(decoded, Some(Channel::B), NOT_AVAILABLE), expected, "{name}");
        let bits = rows.iter().find(|r| r.name == format!("Rank 2 MR{mr} Staged A13–A0")).unwrap();
        assert_eq!(bits.extra_int("rank_channels"), Some(2));
        assert_eq!(read_value(bits, Some(Channel::A), NOT_AVAILABLE), EM_DASH);
        assert_eq!(read_value(bits, Some(Channel::B), NOT_AVAILABLE).replace(' ', ""), format!("{payload:014b}"));
        let diff = rows.iter().find(|r| r.name == format!("Rank 2 MR{mr} Staged vs Cold XOR")).unwrap();
        assert_eq!(diff.extra_str("mr_source"), Some("comparison"));
        assert_eq!(diff.extra_int("mr_number"), Some(i64::from(mr)));
        assert!(bits.extra_bool("mr_bits") && diff.extra_bool("mr_bits"));
        let timings: &[(&str,&str)] = match mr {
            0 => &[("tCL_MR","15"), ("tWR_MR","18"), ("tRTP_MR","9")],
            2 => &[("tCWL_MR","14")],
            6 => &[("tCCD_L_MR","6")],
            _ => &[],
        };
        assert_eq!(rows.iter().filter(|r| r.tab == "Timings").count(), timings.len());
        for &(key, value) in timings {
            let row = rows.iter().find(|r| r.name == format!("{key} (staged MR{mr} R2)")).unwrap();
            assert_eq!(row.extra_int("rank_channels"), Some(2));
            assert_eq!(read_value(row, Some(Channel::B), NOT_AVAILABLE), value);
            assert_eq!(row.extra_int("ddr_transfers_per_second"), None);
        }
    }
    hw.set_dword(b + 0x41c8, 0x0600_1c00);
    assert!(build().iter().all(|r| r.tab != "Timings"));
    hw.set_dword(b + RANK_OCCUPANCY, 5);
    hw.set_dword(BASE + 0x41cc, ALL_ONES_DWORD);
    assert!(build().is_empty());
}

#[test]
fn retained_mr6_keeps_different_devices_separate_and_rejects_stale_rank_masks() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 4)
        .with_dword(b + RANK_OCCUPANCY, 4)
        .with_dword(BASE + 0x4214, 0x17fa_1146)
        .with_dword(b + 0x4214, 0x17fa_1246)
        .with_dword(BASE + READ_TO_READ, 0x105)
        .with_dword(b + READ_TO_READ, 6)
        .with_dword(BASE + WRITE_TO_WRITE, 7)
        .with_dword(b + WRITE_TO_WRITE, ALL_ONES_DWORD)
        .install();
    let build = |clock| retained_mr6::rows([Some(BASE), Some(b)], [[0, 1]; 2], Some(clock), Some(1200), &[]);
    let clock = MemoryClock::Mrc(9);
    let rows = build(clock);
    assert_eq!(rows.len(), 15);
    let field = |name: &str| rows.iter().find(|r| r.name.ends_with(name)).unwrap();
    assert_eq!(read_value(field("Retained A13–A0"), Some(Channel::A), NOT_AVAILABLE), "?0 1000 0001 0001");
    assert_eq!(read_value(field("Retained vs Cold XOR"), Some(Channel::B), NOT_AVAILABLE), "0x0012 VrefDQ Train Value");
    assert_eq!(read_value(field("VrefDQ Train Value"), Some(Channel::A), NOT_AVAILABLE), "17");
    assert_eq!(read_value(field("VrefDQ Train Range"), Some(Channel::B), NOT_AVAILABLE), "Range 1");
    assert_eq!(read_value(field("DQ VREF"), Some(Channel::B), NOT_AVAILABLE), "71.70%");
    let timing = |key: &str| rows.iter().find(|r| r.name == format!("{key} (last MR6 R2 B7)")).unwrap();
    assert_eq!(timing("tCCD_L_MR").extra_int("ddr_transfers_per_second"), Some(2_400_000_000));
    assert_eq!(read_value(timing("tRDRD_sg vs MR6"), Some(Channel::A), NOT_AVAILABLE), "5 / 6 DCLK (Below)");
    assert_eq!(read_value(timing("tRDRD_sg vs MR6"), Some(Channel::B), NOT_AVAILABLE), "6 / 6 DCLK (Meets)");
    assert_eq!(read_value(timing("tWRWR_sg vs MR6"), Some(Channel::A), NOT_AVAILABLE), "7 / 6 DCLK (Meets)");
    assert_eq!(timing("tWRWR_sg vs MR6").extra_int("rank_channels"), Some(1));
    assert_eq!(read_value(&rows[1], Some(Channel::A), NOT_AVAILABLE), "0x0811 R1:17 71.05%");
    assert_eq!(read_value(&rows[1], Some(Channel::B), NOT_AVAILABLE), "0x0812 R1:18 71.70%");
    assert_eq!(read_value(&rows[4], Some(Channel::A), NOT_AVAILABLE), "852.60 mV");
    assert_eq!(read_value(&rows[5], Some(Channel::A), NOT_AVAILABLE), "+4 steps");
    assert_eq!(read_value(&rows[6], Some(Channel::B), NOT_AVAILABLE), "−40 / +31 steps");
    assert_eq!(rows[1].extra_int("rank_channels"), Some(3));
    assert!(build(MemoryClock::Smbios(2400)).is_empty());
    hw.set_dword(b + 0x4214, 0x1fea_1246);
    let split: Vec<_> = build(clock).into_iter().filter(|r| r.tab == "Training").collect();
    assert_eq!(split.len(), 24);
    assert_eq!(split[1].extra_int("rank_channels"), Some(1));
    assert_eq!(split[13].extra_int("phy_byte"), Some(0));
    assert_eq!(read_value(&split[1], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    hw.set_dword(b + RANK_OCCUPANCY, 5);
    hw.set_dword(BASE + 0x4214, ALL_ONES_DWORD);
    assert!(build(clock).is_empty());
}

#[test]
fn retained_vref_compares_only_matching_boot_estimates_in_voltage_space() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 4)
        .with_dword(b + RANK_OCCUPANCY, 4)
        .with_dword(BASE + 0x4214, 0x17fa_4146)
        .with_dword(b + 0x4214, 0x17fa_1246)
        .install();
    let estimates = [
        write_vref::BootEstimate { rank: 0, drive: 26, hundredths: [Some(6715); 2] },
        write_vref::BootEstimate { rank: 2, drive: 40, hundredths: [Some(7040), None] },
    ];
    let build = |mv| retained_mr6::rows([Some(BASE), Some(b)], [[0, 1]; 2], Some(MemoryClock::Mrc(9)), mv, &estimates)
        .into_iter().filter(|r| r.extra_int("estimate_drive").is_some()).collect::<Vec<_>>();
    let rows = build(Some(1200));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].extra_int("rank_channels"), Some(1));
    assert_eq!(rows[0].extra_int("estimate_drive"), Some(40));
    assert_eq!(read_value(&rows[0], Some(Channel::A), NOT_AVAILABLE), "-24.75 pp (-297.00 mV)");
    assert_eq!(read_value(&rows[0], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    hw.set_dword(BASE + 0x4214, 0x17fa_1146);
    assert_eq!(read_value(&build(None)[0], Some(Channel::A), NOT_AVAILABLE), "+0.65 pp");
    hw.set_dword(BASE + 0x4214, ALL_ONES_DWORD);
    assert!(build(Some(1200)).is_empty());
}

#[test]
fn mr6_write_estimates_follow_validated_channels_and_rank_masks() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + DATA_CLOCK_BUFFER_COMP, 0x0082_0001)
        .with_dword(BASE + RANK_OCCUPANCY, 4)
        .with_dword(b + RANK_OCCUPANCY, 4)
        .with_dword(BASE + ODT_TIMING, 13 << 21)
        .with_dword(b + ODT_TIMING, 13 << 21)
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .with_dword(b + DDR4_MR2_SHADOW, 0x08e0)
        .install();
    let build = |clock, mv| write_vref::model(BASE, [Some(BASE), Some(b)], [[0, 1]; 2], clock, mv).rows;
    let clock = Some(MemoryClock::Mrc(9));
    let rows = build(clock, Some(1200));
    assert_eq!(rows.len(), 9);
    let read = |name, ch| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(ch), NOT_AVAILABLE);
    assert_eq!(read("Rank 2 MR6 if 26 Ω", Channel::A), "0x080B R1:11 67.15%");
    assert_eq!(read("Rank 2 MR6 if 40 Ω", Channel::B), "0x0810 R1:16 70.40%");
    assert_eq!(read("Rank 2 RTT WR / Write Load", Channel::A), "80 Ω / 95 Ω");
    assert_eq!(read("Rank 2 VrefDQ if 26 Ω", Channel::A), "802 → 805.80 mV");
    assert_eq!(read("Rank 2 VrefDQ if 40 Ω", Channel::B), "843 → 844.80 mV");
    assert_eq!(read("Rank 2 MR6 sequence if 26 Ω", Channel::A), "0x088B ×2 → 0x080B");
    assert_eq!(read("Rank 2 MR6 sequence if 40 Ω", Channel::B), "0x0890 ×2 → 0x0810");
    assert_eq!(read("Rank 2 VrefDQ limits if 26 Ω", Channel::A), "−33 / +38 steps");
    assert_eq!(read("Rank 2 VrefDQ limits if 40 Ω", Channel::B), "−38 / +33 steps");
    assert_eq!(rows.iter().filter(|r| r.extra_bool("mr_word")).count(), 2);
    assert!(rows.iter().all(|r| r.extra_int("controller_rank") == Some(2) && r.extra_int("rank_channels") == Some(3)));
    hw.set_dword(BASE + VSSHI_COMP, (77 << 17) | 20);
    let narrowed = build(clock, Some(1200));
    assert_eq!(narrowed.len(), 5);
    assert_eq!(narrowed.iter().filter_map(|r| r.extra_int("dq_drive_ohms")).collect::<Vec<_>>(), [40]);
    hw.set_dword(BASE + VSSHI_COMP, 0x1160_e7d4);
    assert_eq!(build(clock, Some(1200)).len(), 9);
    assert!(build(clock, None).is_empty());
    assert!(build(Some(MemoryClock::Smbios(2400)), Some(1200)).is_empty());
    hw.set_dword(b + RANK_OCCUPANCY, 1);
    let rows = build(clock, Some(1200));
    assert_eq!(rows[0].extra_int("rank_channels"), Some(1));
    assert!(rows.iter().all(|r| read_value(r, Some(Channel::B), NOT_AVAILABLE) == EM_DASH));
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 0x08e8);
    assert!(build(clock, Some(1200)).is_empty());
}

#[test]
fn cold_rtt_reference_checks_rank_occupancy_and_keeps_shadow_separate() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 4)
        .with_dword(b + RANK_OCCUPANCY, 1)
        .with_dword(BASE + ODT_TIMING, 13 << 21)
        .with_dword(BASE + DDR4_MR2_SHADOW, 4 << 9)
        .install();
    let rows = z270e_rtt_rows(BASE, [Some(BASE), Some(b)], [[0, 1], [0, 1]]);
    assert_eq!(rows.len(), 8);
    assert!(rows.iter().all(|row| row.extra_int("dimm_slot") == Some(1)));
    let read = |i: usize| read_value(&rows[i], Some(Channel::A), NOT_AVAILABLE);
    assert_eq!(read(0), "80 RZQ/3");
    assert_eq!(read(1), "0 RZQ OFF");
    assert_eq!(read(2), "240 RZQ or OFF");
    assert_eq!(read(3), "Match");
    hw.set_dword(BASE + DATA_CLOCK_BUFFER_COMP, 0x0082_0001);
    assert_eq!(read(4), "0x0001 (A10:8=000)");
    assert_eq!(read(5), "0x0100 240 RZQ (A8:6=100)");
    assert_eq!(read_value(&rows[5], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    assert_eq!(read_value(&rows[4], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    assert_eq!(read_value(&rows[1], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 1 << 9);
    assert_eq!(read(3), "Differs");
    assert_eq!(read(5), EM_DASH);
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 6 << 9);
    assert_eq!(read(3), "Reserved shadow");
    hw.set_dword(BASE + DDR4_MR2_SHADOW, ALL_ONES_DWORD);
    assert_eq!(read(3), EM_DASH);
    assert_eq!(read(0), "80 RZQ/3");
    assert_eq!(read(6), "0x08E0 (CWL 14)");
    assert_eq!(read(7), EM_DASH);
    assert_eq!(read_value(&rows[6], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 0xc8e0);
    assert_eq!(read(7), "Match");
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 0x18e8);
    assert_eq!(read(7), "CWL, CRC");
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 0x0420);
    assert_eq!(read(7), "ASR, RTT WR");
    hw.set_dword(BASE + ODT_TIMING, 12 << 21);
    assert_eq!(read(6), EM_DASH);
    assert_eq!(read(7), EM_DASH);
}

#[test]
fn cold_mr2_replay_requires_an_exact_ddr4_latency_code() {
    for (code, cwl) in [9, 10, 11, 12, 14, 16, 18, 20].into_iter().enumerate() {
        assert_eq!(z270e_mr2_candidate(cwl - 1, 2), Some(0x04c0 | ((code as u32) << 3)));
    }
    for invalid in [0, 7, 12, 14, 16, 18, 20, u32::MAX] {
        assert_eq!(z270e_mr2_candidate(invalid, 4), None);
    }
    assert_eq!(z270e_mr2_candidate(13, 5), None);
}

#[test]
fn mr5_cold_park_estimate_requires_an_unambiguous_override_and_matching_wr() {
    let hw = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 13)
        .with_dword(BASE + ODT_TIMING, 13 << 21)
        .with_dword(BASE + DDR4_MR2_SHADOW, 2 << 9)
        .install();
    let rows = z270e_rtt_rows(BASE, [Some(BASE), None], [[1, 2], [0, 0]]);
    let estimates: Vec<_> = rows.iter().filter(|row| row.extra_str("mr_source") == Some("estimate")
        && row.extra_int("mr_number") == Some(5)).collect();
    assert_eq!(estimates.len(), 2);
    let read = |idx: usize| read_value(estimates[idx], Some(Channel::A), NOT_AVAILABLE);
    for raw in [0, 1, 2, 0x0086_0000, 0x0082_0003, ALL_ONES_DWORD] {
        hw.set_dword(BASE + DATA_CLOCK_BUFFER_COMP, raw);
        assert_eq!(read(0), EM_DASH);
        assert_eq!(read(1), EM_DASH);
    }
    hw.set_dword(BASE + DATA_CLOCK_BUFFER_COMP, 0x0086_0002);
    assert_eq!(read(0), "0x0000 0 RZQ OFF (A8:6=000)");
    assert_eq!(read(1), "0x0000 0 RZQ OFF (A8:6=000)");
    hw.set_dword(BASE + DATA_CLOCK_BUFFER_COMP, 0x0086_0001);
    assert_eq!(read(0), "0x0100 240 RZQ (A8:6=100)");
    assert_eq!(read(1), "0x0100 240 RZQ (A8:6=100)");
    hw.set_dword(BASE + DDR4_MR2_SHADOW, ALL_ONES_DWORD);
    assert_eq!(read(1), EM_DASH);
}

#[test]
fn cold_command_words_preserve_slot_codes_and_sources() {
    let _hw = FakeHardware::new().with_dword(BASE + RANK_OCCUPANCY, 13).install();
    let slots = z270e_rtt_rows(BASE, [Some(BASE), None], [[1, 2], [0, 0]]);
    let nominal: Vec<_> = slots.iter().filter(|r| r.extra_bool("mr_word") && r.extra_int("mr_number") == Some(1))
        .map(|r| read_value(r, Some(Channel::A), NOT_AVAILABLE)).collect();
    assert_eq!(nominal, ["0x0301 (A10:8=011)", "0x0501 (A10:8=101)"]);
    let rows = z270e_init_rows([None; 2], Some(MemoryClock::Mrc(9)));
    let words = rows.iter().filter(|r| r.extra_bool("mr_word") && r.extra_str("mr_source") == Some("bios"))
        .map(|r| (r.extra_int("mr_number").unwrap(), read_value(r, None, NOT_AVAILABLE))).collect::<Vec<_>>();
    assert_eq!(words, [(3, "0x0200".to_owned()), (6, "0x0800".to_owned())]);
    for clock in [None, Some(MemoryClock::Smbios(2400))] {
        assert!(!z270e_init_rows([None; 2], clock).iter().any(|r| r.extra_bool("mr_word")));
    }
}

#[test]
fn address_bits_compare_only_known_fields_across_all_seven_registers() {
    for mr in 0..=6 {
        for rate in [None, Some(2400)] {
            let (reference, known) = z270e_init_word(mr, rate).unwrap();
            let bits = mr_address_bits(reference, known).replace(' ', "");
            assert_eq!(bits.len(), 14);
            for bit in 0..14 {
                let changed = reference ^ (1 << bit);
                let result = mr_init_difference(mr, changed, rate).unwrap();
                let unknown = known & (1 << bit) == 0;
                assert_eq!(bits.as_bytes()[13 - bit] == b'?', unknown);
                assert_eq!(result == "Known bits match", unknown, "MR{mr} bit {bit}");
                assert!(!result.contains("Other bits"), "MR{mr} bit {bit} {result}");
            }
        }
    }
    assert_eq!(mr_init_difference(2, 0x08e0, None).unwrap(), "Known bits match");
    assert_eq!(mr_init_difference(2, 0x1000, None).unwrap(), "0x10C0 Low Power ASR, Write CRC");
    assert_eq!(mr_init_difference(3, 0, Some(2400)).unwrap(), "0x0200 Write CMD Latency");
    assert_eq!(mr_init_difference(3, 0, None).unwrap(), "Known bits match");
    assert!(mr_init_difference(7, 0, None).is_none());
}

#[test]
fn cold_init_references_exclude_dynamic_fields_and_saved_state() {
    let rows = z270e_init_rows([None; 2], Some(MemoryClock::Mrc(9)));
    let refs: Vec<_> = rows.iter().filter(|r| r.name.starts_with("BIOS MR")).collect();
    assert_eq!(refs.len(), 40);
    assert_eq!(refs.chunk_by(|a, b| a.category == b.category).count(), 7);
    assert!(refs.iter().all(|r| r.tab == "Training" && r.extra_str("advanced_details").is_some()));
    for field in ["Temp Ctrl Refresh", "CA Parity Err Status", "CRC Error Clear"] {
        assert!(!refs.iter().any(|r| r.name.ends_with(field)));
    }
    assert_eq!(z270e_init_word(2, None), Some((0xc0, 0x10c0)));
    assert_eq!(z270e_init_word(6, None), Some((0, 0xff)));
    for (mr, field, expected) in [
        (1, "TDQS Enable", "Disable"),
        (2, "Low Power ASR", "Auto Self Refresh"),
        (2, "Write CRC", "Disabled"),
        (4, "Max Power Down", "Disabled"),
        (4, "Soft PPR", "Disabled"),
        (4, "Hard PPR", "Disabled"),
        (5, "ODT Buffer (PD)", "Activated"),
        (6, "VrefDQ Train Value", "0"),
        (6, "VrefDQ Train Range", "Range 1"),
        (6, "VrefDQ Train Enable", "Disabled"),
        (6, "tCCD_L", "6 DCLK"),
    ] {
        let row = refs.iter().find(|r| r.name == format!("BIOS MR{mr} Init Reference {field}")).unwrap();
        assert_eq!(read_value(row, None, NOT_AVAILABLE), expected, "{field}");
    }
}

#[test]
fn bios_mr0_encoder_distinguishes_table_matches_from_firmware_limits() {
    assert_eq!(z270e_mr0_candidate(2400, 15, 18, 9), "0x0930 (CL15, 18 / 9)");
    assert_eq!(z270e_mr0_candidate(2400, 17, 24, 12), "0x0D64 (CL17, 24 / 12)");
    assert_eq!(z270e_mr0_candidate(2400, 23, 18, 9), "CL23 absent from BIOS table");
    assert_eq!(z270e_mr0_candidate(2210, 15, 22, 11), "WR/RTP rejected by BIOS rule");
    assert_eq!(z270e_mr0_candidate(2211, 15, 22, 11), "Encodes 20 / 10 instead");
    assert_eq!(z270e_mr0_candidate(2400, 15, 18, 8), "Encodes 18 / 9 instead");
}

#[test]
fn cold_init_comparison_ignores_routing_bits_and_skips_crc_recovery() {
    let hw = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, (15 << 16) | (13 << 21))
        .with_dword(BASE + PRECHARGE, (36 << 24) | (9 << 16))
        .install();
    let rows = z270e_init_rows([Some(BASE), None], Some(MemoryClock::Mrc(9)));
    let read = |name| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(Channel::A), NOT_AVAILABLE);
    for (word, status) in [(0xc8e0, "Both match"), (0x18e0, "CRC differs"), (0x0860, "ASR differs"), (0x1820, "Both differ")] {
        hw.set_dword(BASE + DDR4_MR2_SHADOW, word);
        assert_eq!(read("MR2 ASR and CRC vs BIOS"), status);
        assert_eq!(read("MR0 Cold Init Estimate"), if word & 0x1000 != 0 { EM_DASH } else { "0x0930 (CL15, 18 / 9)" });
    }
    hw.set_dword(BASE + DDR4_MR2_SHADOW, ALL_ONES_DWORD);
    assert_eq!(read("MR2 ASR and CRC vs BIOS"), EM_DASH);
    assert_eq!(read("MR0 Cold Init Estimate"), EM_DASH);
}

#[test]
fn cold_mr6_fields_follow_firmware_rate_boundaries_without_guessing_clock() {
    for (rate, word) in [(1333, 0), (1334, 0x400), (1867, 0x400), (1868, 0x800), (2400, 0x800), (2401, 0xc00)] {
        assert_eq!(z270e_init_word(6, Some(rate)), Some((word, 0x1cff)));
    }
    for clock in [None, Some(MemoryClock::Smbios(2400))] {
        let rows = z270e_init_rows([None; 2], clock);
        assert!(!rows.iter().any(|r| r.name == "BIOS MR6 Init Reference tCCD_L"));
        assert!(!rows.iter().any(|r| r.name == "MR0 Cold Init Estimate"));
        assert_eq!(rows.iter().filter(|r| r.category == "MR6 BIOS Init Reference").count(), 3);
    }
}

#[test]
fn bios_command_latency_requires_a_controller_clock() {
    for (rate, code) in [(1600, 0), (1601, 1), (2400, 1), (2401, 2)] {
        assert_eq!(z270e_init_word(3, Some(rate)), Some((code << 9, 0x1fff)));
    }
    for clock in [None, Some(MemoryClock::Smbios(2400))] {
        let rows = z270e_init_rows([None; 2], clock);
        assert!(!rows.iter().any(|r| r.name.ends_with("Write CMD Latency") || r.name == "MR4 Init vs CWL Table"));
    }
}

#[test]
fn advanced_sources_use_relative_offsets_and_only_present_channels() {
    let mut rows = timing_rows([Some(BASE), None], None, WriteBasis::Controller);
    rows.extend(phy_compensation_rows(BASE));
    rows.extend(z270e_misc_rows(BASE));
    rows.extend(controller_rows(BASE, [Some(BASE), None]));
    rows.push(Row::new("Other", "", "", "").with_field(FieldRead::new(BASE + 0x8000, 1, 1)));
    rows.extend(refresh_stagger_rows([Some(BASE), None]));
    index_controller_rows(&mut rows, BASE, Some(MemoryClock::Mrc(9)));
    for name in ["Refresh Stagger Interval", "Opportunistic Refresh Idle", "Maximum Refresh Interval"] {
        let row = rows.iter().find(|r| r.name == name).unwrap();
        assert_eq!(row.extra_int("ddr_transfers_per_second"), Some(2_400_000_000));
    }
    let details = |name| rows.iter().find(|r| r.name == name).unwrap().extra_str("advanced_details");
    assert!(details("tCL").unwrap().ends_with("ChA  MCHBAR + 0x4070 [20:16]"));
    for (name, term) in [("tCL", "tCL_MR"), ("Controller WR/RTP MR0 Encoding", "tWR_MR / tRTP_MR"),
                         ("tCCD_L", "tCCD_L_MR")] {
        let row = rows.iter().find(|r| r.name == name).unwrap();
        assert!(row.extra_str("related_timing").unwrap().contains(term));
        assert_eq!(row.extra_str("search_alias"), None);
        assert!(details(name).unwrap().contains("does not read the DRAM mode register"));
    }
    assert_eq!(details("tCWL (DRAM)"), Some("Also known as tCWL_MR\nDDR4 MR2 shadow\nChA  MCHBAR + 0x424C [5:3]"));
    assert_eq!(details("DQ Drive Pull-up Code"), Some("Also known as Data Drv Up\nMCHBAR + 0x3A00 [5:0]"));
    assert_eq!(details("tWR"), None);
    assert_eq!(details("Other"), None);
    let misc = details("DQ Pin Interleave").unwrap();
    assert!(misc.contains("Board DQ pin routing") && misc.contains("0x2008 [10]"));
    let busy = details("Realtime Memory").unwrap();
    assert!(busy.contains("run/busy status") && busy.contains("0x5E00 [31]"));
}

#[test]
fn z270e_mr6_boot_reference_compares_with_the_smaller_live_cas_spacing() {
    let board = "STRIX Z270E GAMING";
    let clock = |ratio| Some(MemoryClock::SystemAgent(Qclk { ratio, reference_100mhz: false }));
    for (ratio, expected) in [(10, 4), (11, 5), (14, 5), (15, 6), (18, 6), (19, 7)] {
        assert_eq!(z270e_mr6_tccd_reference(board, "1302", clock(ratio)), Some(expected));
    }
    assert_eq!(z270e_mr6_tccd_reference(board, "1203", clock(18)), None);
    assert_eq!(z270e_mr6_tccd_reference("PRIME Z270-A", "1302", clock(18)), None);
    assert_eq!(z270e_mr6_tccd_reference(board, "1302", Some(MemoryClock::Smbios(2400))), None);
    assert_eq!(z270e_mr6_tccd_reference(board, "1302", Some(MemoryClock::Mrc(9))), Some(6));
    let b = BASE + CHANNEL_STRIDE;
    let hardware = FakeHardware::new()
        .with_dword(BASE + READ_TO_READ, 7)
        .with_dword(BASE + WRITE_TO_WRITE, 6)
        .with_dword(b + READ_TO_READ, 5)
        .with_dword(b + WRITE_TO_WRITE, 7)
        .install();
    let row = mr6_tccd_reference_row([Some(BASE), Some(b)], 6);
    assert_eq!(read_value(&row, Some(Channel::A), NOT_AVAILABLE), "6 / 6 DCLK (Meets)");
    assert_eq!(read_value(&row, Some(Channel::B), NOT_AVAILABLE), "5 / 6 DCLK (Below)");
    hardware.set_dword(b + WRITE_TO_WRITE, ALL_ONES_DWORD);
    assert_eq!(read_value(&row, Some(Channel::B), NOT_AVAILABLE), EM_DASH);
}

#[test]
fn dll_bandwidth_mailbox_requires_a_stable_successful_reply() {
    let run = |statuses: &[u32], replies: &[u32]| {
        let mut statuses = statuses.iter().copied();
        let mut replies = replies.iter().copied();
        let mut request = None;
        let codes = read_dll_bandwidth(BASE, |address| match address - BASE {
            0x5da4 => statuses.next(),
            0x5da0 => replies.next(),
            _ => panic!("Unexpected mailbox register"),
        }, |address, command| {
            request = Some((address, command));
            Some(())
        });
        (codes, request)
    };
    let query = Some((BASE + 0x5da4, 0x8000_0029));
    assert_eq!(
        run(&[2, 0x8000_0029, 0, 0, 0], &[0xa000_0f45, 0xa000_0f45]),
        (Some([5, 0, 5, 7]), query),
    );
    assert_eq!(run(&[0x8000_0029], &[]), (None, None));
    assert_eq!(run(&[ALL_ONES_DWORD], &[]), (None, None));
    assert_eq!(run(&[0, 3], &[]), (None, query));
    assert_eq!(run(&[0, 0], &[ALL_ONES_DWORD]), (None, query));
    assert_eq!(run(&[0, 0, 0], &[0x488, 0x489]), (None, query));
    assert_eq!(run(&[0, 0, 0, 1], &[0x488, 0x488]), (None, query));
}

#[test]
fn dll_bandwidth_marks_the_current_range_only_when_the_controller_rate_is_known() {
    let codes = [6, 5, 4, 3];
    for (ratio, expected) in [(4, "6"), (5, "5"), (6, "4"), (7, "3"), (9, "3")] {
        let rows = dll_bandwidth_rows(codes, Some(MemoryClock::Mrc(ratio)));
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].name, "DLL BWSEL");
        assert_eq!(read_value(&rows[0], None, NOT_AVAILABLE), expected);
        assert!(rows.iter().all(|row| row.tab == "IMC" && !row.live));
    }
    let intermediate = MemoryClock::SystemAgent(Qclk { ratio: 15, reference_100mhz: true });
    for clock in [None, Some(MemoryClock::Smbios(2400)), Some(intermediate)] {
        let rows = dll_bandwidth_rows(codes, clock);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3].name, "DLL Bandwidth 1867+ MT/s");
        assert!(rows.iter().all(|row| row.name != "DLL BWSEL"));
    }
}

#[test]
fn package_thermal_policy_and_status_decode_independent_bits() {
    let interrupt = (2 << 30) | (3 << 25) | (1 << 24) | (20 << 16) | (1 << 15) | (40 << 8) | (1 << 2);
    let status = (1 << 31) | (1 << 11) | (1 << 8) | (1 << 7) | (1 << 2);
    let hardware = FakeHardware::new()
        .with_dword(BASE + PACKAGE_THERMAL_INTERRUPT, interrupt)
        .with_dword(BASE + PACKAGE_THERMAL_STATUS, status)
        .with_dword(BASE + 0x5938, 0x000a_0e03)
        .install();
    let read = |rows: &[Row]| rows.iter().map(|row| read_value(row, None, NOT_AVAILABLE)).collect::<Vec<_>>();
    assert_eq!(read(&package_thermal_policy_rows(BASE)), [
        "PROCHOT, Threshold 1, Power limitation",
        "40 °C below TjMax",
        "20 °C below TjMax",
        "11.719 ms",
    ]);
    assert_eq!(read(&package_thermal_event_rows(BASE)), [
        "PROCHOT, Threshold 2",
        "Threshold 1, Power limitation",
    ]);

    hardware.set_dword(BASE + PACKAGE_THERMAL_INTERRUPT, 0);
    hardware.set_dword(BASE + PACKAGE_THERMAL_STATUS, ALL_ONES_DWORD);
    assert_eq!(read(&package_thermal_policy_rows(BASE)), ["None", "0 °C below TjMax", "0 °C below TjMax", "Disabled"]);
    assert_eq!(read(&package_thermal_event_rows(BASE)), [EM_DASH, EM_DASH]);
}

#[test]
fn dram_thermal_status_keeps_live_thresholds_and_sticky_events_separate() {
    let rows = ddr_thermal_status_rows(BASE);
    let values = || rows.each_ref().map(|row| read_value(row, None, NOT_AVAILABLE));
    let hardware = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_CONTROL, (1 << 8) | (1 << 2) | (1 << 1))
        .with_dword(BASE + DDR_THERMAL_INTERRUPTS, 0x515)
        .with_dword(BASE + DDR_THERMAL_STATUS, 0x61f)
        .install();
    assert_eq!(values(), ["Active", "Warm, Hot, Threshold 2", "Warm, Hot, Threshold 1"]);
    drop(hardware);

    let hardware = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_CONTROL, 0)
        .with_dword(BASE + DDR_THERMAL_INTERRUPTS, 0)
        .with_dword(BASE + DDR_THERMAL_STATUS, 0x20)
        .install();
    assert_eq!(values(), ["Disabled by firmware", "Monitoring disabled", "2× Refresh"]);
    drop(hardware);

    let hardware = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_CONTROL, 0x11a)
        .with_dword(BASE + DDR_THERMAL_INTERRUPTS, 0x15)
        .with_dword(BASE + DDR_THERMAL_STATUS, 0)
        .install();
    assert_eq!(values(), ["Inactive", "Clear", "Clear"]);
    hardware.set_dword(BASE + DDR_THERMAL_INTERRUPTS, 0);
    hardware.set_dword(BASE + DDR_THERMAL_STATUS, 0x401);
    assert_eq!(values(), ["Monitoring disabled", "Warm, Threshold 2", "Clear"]);
    drop(hardware);

    let _hardware = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_STATUS, ALL_ONES_DWORD)
        .install();
    assert_eq!(values(), [EM_DASH, EM_DASH, EM_DASH]);
}

#[test]
fn dram_delta_shares_the_snapshot_and_requires_a_common_live_target() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let sensors = [Row::new("DRAM", "Voltages", sensors::SENSOR_TAB, "Left").with_lazy(move || {
        match count.fetch_add(1, Ordering::Relaxed) {
            0 => Some("1.184 V".into()),
            1 => Some("1.216 V".into()),
            _ => None,
        }
    }).live()];
    let mut modules = ["A2", "B2"].map(|slot| {
        let mut module = DimmModule { capacity_gb: 4, slot: Some(slot.into()), ..Default::default() };
        module.voltages.configured_mv = Some(1200);
        module
    });
    let rows = voltage_rows(&sensors, &modules);
    for name in ["A2 Shared DRAM vs Configured", "B2 Shared DRAM vs Configured"] {
        let row = rows.iter().find(|r| r.name == name).unwrap();
        assert_eq!(read_value(row, None, NOT_AVAILABLE), "-16 mV");
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    let live = live_dram_delta(&sensors, &modules).unwrap();
    assert!(live.live);
    assert_eq!(read_value(&live, None, NOT_AVAILABLE), "+16 mV");
    assert_eq!(read_value(&live, None, NOT_AVAILABLE), EM_DASH);
    assert!(live_dram_delta(&[], &modules).is_none());
    for other in [None, Some(1350)] {
        modules[1].voltages.configured_mv = other;
        assert!(live_dram_delta(&sensors, &modules).is_none());
    }
    for text in ["NaN V", "0.000 V", "1.200", "1200 mV", "—"] {
        assert_eq!(dram_rail_mv(text), None);
    }
}

#[test]
fn voltage_samples_share_a_refresh_and_preserve_startup_on_missing_reads() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let reads = count.clone();
    let sensors = [
        Row::new("VIN0 ADC", sensors::Z270_ADC_CATEGORY, sensors::SENSOR_TAB, "Left").with_value("1.000 V"),
        Row::new("DRAM", "Voltages", sensors::SENSOR_TAB, "Left").with_lazy(move || {
            match reads.fetch_add(1, Ordering::Relaxed) {
                0 => Some("1.184 V".into()),
                1 => Some("1.216 V".into()),
                3 => Some("1.168 V".into()),
                _ => None,
            }
        }).live(),
    ];
    let modules = [("A2", 1200), ("B2", 1350)].map(|(slot, mv)| {
        let mut module = DimmModule { capacity_gb: 4, slot: Some(slot.into()), ..Default::default() };
        module.voltages.configured_mv = Some(mv);
        module
    });
    let rows = voltage_rows(&sensors, &modules);
    let read = |name: &str| read_value(rows.iter().find(|r| r.name == name).unwrap(), None, NOT_AVAILABLE);
    let callbacks: Vec<_> = rows.iter().filter_map(|r| r.refresh.as_ref()).collect();
    assert_eq!(callbacks.len(), 5);
    assert!(callbacks.iter().all(|f| Arc::ptr_eq(f, callbacks[0])));
    assert_eq!(read("DRAM snapshot"), "1.184 V");
    assert_eq!(read("DRAM vs startup"), EM_DASH);
    assert_eq!(read("DRAM sample history"), EM_DASH);
    callbacks[0]();
    assert_eq!(read("Board rail sample"), "Sample #1");
    assert_eq!(read("DRAM vs startup"), "1.216 V (+32 mV)");
    assert_eq!(read("A2 Sampled DRAM vs Configured"), "+16 mV");
    assert_eq!(read("B2 Sampled DRAM vs Configured"), "-134 mV");
    callbacks[0]();
    assert_eq!(read("DRAM vs startup"), EM_DASH);
    assert_eq!(read("A2 Sampled DRAM vs Configured"), EM_DASH);
    assert_eq!(read("DRAM sample history"), "1216 / 1216 / 1216 mV (1)");
    callbacks[0]();
    assert_eq!(read("DRAM vs startup"), "1.168 V (-16 mV)");
    assert_eq!(read("DRAM sample history"), "1168 / 1192 / 1216 mV (2)");
    assert_eq!(read("A2 Shared DRAM vs Configured"), "-16 mV");
    assert_eq!(read("DRAM snapshot"), "1.184 V");
    assert_eq!(count.load(Ordering::Relaxed), 4);
}

#[test]
fn first_voltage_refresh_captures_startup_before_sampling() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let rails = [Row::new("Vcore", "Voltages", sensors::SENSOR_TAB, "Left").with_lazy(move || {
        ["1.104 V", "1.120 V", "NaN V", "1.168 V"].get(count.fetch_add(1, Ordering::Relaxed)).map(|s| s.to_string())
    })];
    let rows = voltage_rows(&rails, &[]);
    let read = |name: &str| read_value(rows.iter().find(|r| r.name == name).unwrap(), None, NOT_AVAILABLE);
    let sample = rows.iter().find_map(|r| r.refresh.as_ref()).unwrap();
    sample();
    assert_eq!(read("Vcore snapshot"), "1.104 V");
    assert_eq!(read("Vcore vs startup"), "1.120 V (+16 mV)");
    sample();
    assert_eq!(read("Vcore vs startup"), EM_DASH);
    sample();
    assert_eq!(read("Vcore sample history"), "1120 / 1144 / 1168 mV (2)");
    assert_eq!(reads.load(Ordering::Relaxed), 4);
}

#[test]
fn voltage_snapshot_keeps_firmware_settings_and_sensor_readings() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use crate::memory::dimm_inventory::DimmVoltages;

    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let sensors = [
        Row::new("Vcore", "Voltages", sensors::SENSOR_TAB, "Left").with_lazy(move || {
            let i = count.fetch_add(1, Ordering::Relaxed);
            Some(if i == 0 { "1.104 V" } else { "1.120 V" }.into())
        }).live(),
        Row::new("AVSB", "Voltages", sensors::SENSOR_TAB, "Left").with_lazy(|| None).live(),
    ];
    let modules = [
        DimmModule { slot: Some("A2".into()), capacity_gb: 4, voltages: DimmVoltages {
            configured_mv: Some(1200), minimum_mv: None, maximum_mv: None,
        }, ..Default::default() },
        DimmModule { slot: Some("B2".into()), capacity_gb: 4, voltages: DimmVoltages {
            configured_mv: Some(1350), minimum_mv: Some(1200), maximum_mv: Some(1400),
        }, ..Default::default() },
    ];
    let rows = voltage_rows(&sensors, &modules);
    let read = |name| {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row.tab, "Voltages");
        assert!(!row.live);
        crate::display_values::read_value(row, None, NOT_AVAILABLE)
    };
    assert_eq!(read("Vcore snapshot"), "1.104 V");
    assert_eq!(read("Vcore snapshot"), "1.104 V");
    let primary: Vec<_> = rows.iter().filter(|r| r.extra_bool("show_on_summary")).map(|r| r.name.as_str()).collect();
    assert_eq!(primary, ["Vcore snapshot"]);
    let target = rows.iter().find(|r| r.name == "A2 Firmware Configured Voltage").unwrap();
    assert_eq!(target.extra_str("firmware_socket"), Some("A2"));
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    assert_eq!(read("AVSB snapshot"), EM_DASH);
    assert_eq!(read("A2 Firmware Configured Voltage"), "1.200 V");
    assert_eq!(read("B2 Firmware Configured Voltage"), "1.350 V");
    assert_eq!(read("B2 Firmware Maximum Voltage"), "1.400 V");
    assert!(rows.iter().all(|row| row.name != "A2 Firmware Maximum Voltage"));
}

#[test]
fn dimm_temperatures_follow_the_verified_slots_and_sensor_flags() {
    let modules = [
        ("A1", "ABCD0001", 0x56, "Present"),
        ("A2", "ABCD0002", 0x53, "Present"),
        ("B1", "ABCD0003", 0x52, "Absent"),
        ("B2", "ABCD0004", 0x51, "Present"),
    ].map(|(slot, serial, address, sensor)| {
        let mut module = SpdRecord::default();
        module.set("slot", slot);
        module.set("serial_number", serial);
        module.set("address", SpdValue::Int(address));
        module.set("thermal_sensor", sensor);
        module.set("spd_base_crc", "Valid");
        module
    });
    let mut inventory = std::array::from_fn::<_, 4, _>(|index| DimmModule {
        slot: modules[index].text("slot"),
        serial_number: modules[index].text("serial_number").unwrap(),
        ..Default::default()
    });
    let addresses = dimm_sensor_addresses(&modules, &inventory);
    assert_eq!(addresses, [Some(0x1E), Some(0x1B), None, Some(0x19)]);
    let rows = dimm_temperature_rows(move || addresses, |address| match address {
        0x1E => Some(34.0),
        0x1B => Some(32.0),
        0x19 => Some(30.5),
        _ => panic!("unpopulated sensor read"),
    });
    assert_eq!(rows.each_ref().map(|row| row.name.as_str()), [
        "DIMM A1 Temp", "DIMM A2 Temp", "DIMM B1 Temp", "DIMM B2 Temp",
    ]);
    assert!(rows.iter().all(|row| row.live && row.extra_bool("hide_when_blank")));
    assert_eq!(rows.each_ref().map(|row| crate::display_values::read_value(row, None, NOT_AVAILABLE)), [
        "34.0 °C", "32.0 °C", crate::display_values::EM_DASH, "30.5 °C",
    ]);

    inventory[3].serial_number = inventory[0].serial_number.clone();
    assert_eq!(dimm_sensor_addresses(&modules, &inventory), [None, Some(0x1B), None, None]);
}
use crate::display_values::{EM_DASH, read_value};
use crate::row::Channel;
use crate::testing::FakeHardware;

const BASE: u64 = 0xfed1_0000;

#[test]
fn integrated_graphics_requires_an_intel_display_function() {
    let device = |identity, class| integrated_graphics_device(|offset| match offset {
        0 => Some(identity),
        8 => Some(class),
        _ => None,
    });
    assert_eq!(device(0x5912_8086, 0x0300_0004), Some((0x5912, 4)));
    assert_eq!(device(0x1912_8086, 0x0380_0007), Some((0x1912, 7)));
    assert_eq!(device(0x5912_10de, 0x0300_0004), None);
    assert_eq!(device(0x5912_8086, 0x0604_0004), None);
    assert_eq!(device(ALL_ONES_DWORD, ALL_ONES_DWORD), None);

    let hidden = integrated_graphics_rows(BASE, Some(0x2d), None);
    assert_eq!(hidden.len(), 1);
    assert_eq!(read_value(&hidden[0], None, NOT_AVAILABLE), "Disabled in PCI configuration");
    let unknown = integrated_graphics_rows(BASE, Some(ALL_ONES_DWORD), None);
    assert_eq!(unknown.len(), 1);
    assert_eq!(read_value(&unknown[0], None, NOT_AVAILABLE), "Unavailable");
}

#[test]
fn integrated_graphics_decodes_frequency_units_and_separates_limit_flags() {
    let read = |rows: &[Row], name| read_value(rows.iter().find(|row| row.name == name).unwrap(), None, NOT_AVAILABLE);
    {
        let _hardware = FakeHardware::new()
            .with_dword(BASE + SA_PERFORMANCE_STATUS, 0x2718_0a12)
            .with_dword(BASE + 0x5994, 18)
            .with_dword(BASE + 0x5998, (7 << 16) | (9 << 8) | 23)
            .with_dword(BASE + 0x5948, (54 << 17) | (43 << 8) | 42)
            .with_dword(BASE + 0x5980, 47)
            .with_dword(BASE + 0x5900, (1 << 27) | (1 << 17) | (1 << 12) | (1 << 10))
            .install();
        let rows = integrated_graphics_rows(BASE, Some(0x3d), Some((0x5912, 4)));
        assert_eq!(read(&rows, "iGPU Model"), "Intel HD Graphics 630");
        assert_eq!(read(&rows, "iGPU State"), "Enabled");
        assert_eq!(read(&rows, "iGPU Device ID"), "8086:5912 (rev 04)");
        assert_eq!(read(&rows, "iGPU Minimum Frequency (RPn)"), "350 MHz");
        assert_eq!(read(&rows, "iGPU Nominal Frequency (RP1)"), "450 MHz");
        assert_eq!(read(&rows, "iGPU Maximum Frequency (RP0)"), "1150 MHz");
        assert_eq!(read(&rows, "iGPU Render Clock"), "900.0 MHz");
        assert_eq!(read(&rows, "iGPU Unslice Clock"), "716.7 MHz");
        assert_eq!(read(&rows, "iGPU Imaging Clock (ICLK)"), "600 MHz");
        assert_eq!(read(&rows, "iGPU P-state VID"), "0x2A");
        assert_eq!(read(&rows, "iGPU RP0 Limit Code"), "0x12");
        assert_eq!(read(&rows, "iGPU Temperature"), "47 °C");
        assert_eq!(read(&rows, "iGPU Active Frequency Limits"), "PL1, Below target clock");
        assert_eq!(read(&rows, "iGPU Recorded Frequency Limits"), "Thermal, PL2/PL3");
        assert!(rows.iter().filter(|row| row.tab == sensors::SENSOR_TAB).all(|row| row.live));
    }
    let hardware = FakeHardware::new()
        .with_dword(BASE + 0x5998, ALL_ONES_DWORD)
        .with_dword(BASE + 0x5994, 0xff)
        .with_dword(BASE + 0x5948, 0x2a)
        .with_dword(BASE + 0x5980, 0)
        .with_dword(BASE + 0x5900, ALL_ONES_DWORD)
        .install();
    let rows = integrated_graphics_rows(BASE, Some(0x3d), Some((0x1912, 7)));
    assert!(rows.iter().all(|row| !row.name.contains("Frequency (RP")));
    assert_eq!(read(&rows, "iGPU Render Clock"), "0.0 MHz");
    assert_eq!(read(&rows, "iGPU Imaging Clock (ICLK)"), EM_DASH);
    assert_eq!(read(&rows, "iGPU P-state VID"), EM_DASH);
    assert_eq!(read(&rows, "iGPU RP0 Limit Code"), "Default (0xFF)");
    assert_eq!(read(&rows, "iGPU Temperature"), EM_DASH);
    assert_eq!(read(&rows, "iGPU Active Frequency Limits"), EM_DASH);
    hardware.set_dword(BASE + 0x5994, 0x100ff);
    hardware.set_dword(BASE + 0x5948, 0x8000_012a);
    assert_eq!(read(&rows, "iGPU RP0 Limit Code"), EM_DASH);
    assert_eq!(read(&rows, "iGPU P-state VID"), EM_DASH);
}

#[test]
fn ecc_status_requires_cpu_support_and_skips_disabled_or_unreadable_logs() {
    let _hardware = FakeHardware::new()
        .with_dword(BASE + INTRA_CHANNEL[0], 3 << 12)
        .with_dword(BASE + INTRA_CHANNEL[1], 0)
        .with_dword(BASE + ECC_ERROR_LOG, 3)
        .with_dword(BASE + CHANNEL_STRIDE + ECC_ERROR_LOG, ALL_ONES_DWORD)
        .install();
    let channels = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
    let unsupported = ecc_rows(BASE, channels, CAPID_ECC_DISABLED);
    assert_eq!(unsupported.len(), 1);
    assert_eq!(read_value(&unsupported[0], None, NOT_AVAILABLE), "Unsupported by CPU");

    let rows = ecc_rows(BASE, channels, 0);
    assert_eq!(rows.len(), 2);
    assert_eq!(read_value(&rows[0], Some(Channel::A), NOT_AVAILABLE), "Enabled");
    assert_eq!(read_value(&rows[0], Some(Channel::B), NOT_AVAILABLE), "Disabled");
    assert_eq!(rows[1].name, "ECC ChA Error Flags");
    assert_eq!(rows[1].category, "Errors");
    assert!(rows[1].live);
    assert_eq!(read_value(&rows[1], None, NOT_AVAILABLE), "Correctable, Uncorrectable");
    drop(_hardware);

    let _hardware = FakeHardware::new()
        .with_dword(BASE + INTRA_CHANNEL[0], 3 << 12)
        .with_dword(BASE + INTRA_CHANNEL[1], 1 << 12)
        .with_dword(BASE + ECC_ERROR_LOG, ALL_ONES_DWORD)
        .install();
    let rows = ecc_rows(BASE, channels, 0);
    assert_eq!(rows.len(), 2);
    assert_eq!(read_value(&rows[0], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    assert_eq!(read_value(&rows[1], None, NOT_AVAILABLE), EM_DASH);
}

#[test]
fn firmware_memory_map_decodes_reclaim_and_dram_reservations() {
    let mut registers = std::collections::BTreeMap::from([
        (0x70, 0xff00_0000), (0x74, 1),
        (0x78, 0xff00_0c00), (0x7c, 0x7f),
        (0x90, 0xff00_0001), (0x94, 1),
        (0x98, 0x7ef0_0001), (0x9c, 2),
        (0xa0, 1), (0xa4, 2),
        (0xa8, 0x7f00_0001), (0xac, 2),
        (0xb0, 0x8000_0001), (0xb4, 0x8000_0001),
        (0xb8, 0x7fc0_0001), (0xbc, 0x8000_0001),
    ]);
    let values = |registers: &std::collections::BTreeMap<u32, u32>| {
        memory_map_rows(|offset| registers.get(&offset).copied()).map(|rows| {
            rows.iter().map(|row| read_value(row, None, NOT_AVAILABLE)).collect::<Vec<_>>()
        })
    };
    assert_eq!(values(&registers).unwrap(), [
        "8192 MiB", "2048 MiB", "6128 MiB", "2048 MiB", "Enabled (2048 MiB reclaimed)",
        "16 MiB", "4 MiB", "0 MiB", "0 MiB", "0 MiB",
        "4080 MiB", "8176 MiB", "16 MiB",
    ]);

    registers.insert(0x98, 0x7ee0_0001);
    assert_eq!(values(&registers), None);

    registers.extend([
        (0x90, 0xfff0_0000), (0x94, 0x7f), (0x98, 0), (0x9c, 0),
        (0xa8, 0xff00_0001), (0xac, 1),
        (0xb0, 0x7c00_0001), (0xb4, 0x7be0_0001), (0xb8, 0x7ba0_0001),
    ]);
    assert_eq!(values(&registers).unwrap(), [
        "8192 MiB", "2048 MiB", "4080 MiB", "2048 MiB", "Disabled", "16 MiB", "4 MiB", "66 MiB",
        "2 MiB", "64 MiB",
        "4080 MiB", "6128 MiB", "2064 MiB",
    ]);
}

#[test]
fn memory_map_policy_keeps_ranges_locks_and_protection_status_independent() {
    let rows = memory_map_policy_rows(|offset| match offset {
        0x50 => Some(0xffff),
        0x5c => Some(0x7fc0_0124),
        0x78 => Some(1 << 10),
        0x90 => Some(0xff00_0001),
        0x98 => Some(0x7ef0_0000),
        0xa0 => Some(ALL_ONES_DWORD),
        _ => None,
    });
    let read = |name| read_value(rows.iter().find(|row| row.name == name).unwrap(), None, NOT_AVAILABLE);
    assert_eq!(read("DRAM Remap Base Lock"), "Locked");
    assert_eq!(read("DRAM Remap Limit Lock"), "Unlocked");
    assert_eq!(read("Intel ME Reservation Lock"), "Locked");
    assert_eq!(read("DMA Protected Range Lock"), "Unlocked");
    assert_eq!(read("DMA Protected Range Policy"), "Enabled");
    assert_eq!(read("DMA Protected Range Status"), "Inactive");
    assert_eq!(read("DMA Protected Range Size"), "18 MiB");
    assert!(!rows.iter().any(|row| matches!(row.name.as_str(), "Graphics Memory Setup Lock" | "Installed DRAM Boundary Lock")));
}

#[test]
fn pcie_prefetch_window_checks_decode_type_and_64_bit_boundaries() {
    let window = |command, boundaries, upper_base, upper_limit| pcie_prefetch_window(|offset| {
        match offset {
            0x04 => Some(command),
            0x24 => Some(boundaries),
            0x28 => upper_base,
            0x2c => upper_limit,
            _ => None,
        }
    });
    assert_eq!(window(7, 0xc1f1_b001, Some(0), Some(0)).as_deref(), Some("288 MiB below 4 GiB"));
    assert_eq!(window(7, 0xc1f0_b000, None, None).as_deref(), Some("288 MiB below 4 GiB"));
    assert_eq!(window(7, 0xc1f1_b001, Some(2), Some(2)).as_deref(), Some("288 MiB above 4 GiB"));
    assert_eq!(window(7, 0x00f1_ff01, Some(0), Some(1)).as_deref(), Some("32 MiB crosses 4 GiB"));
    assert_eq!(window(5, 0xc1f1_b001, Some(0), Some(0)), None);
    assert_eq!(window(7, 0xc1f0_b001, Some(0), Some(0)), None);
    assert_eq!(window(7, 0xc1f1_b001, Some(0), None), None);
    assert_eq!(window(7, 0x0001_fff1, Some(0), Some(0)), None);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn activity_uses_the_counter_clock_and_distinguishes_core_count_from_residency() {
    let start = ActivitySample { time: Instant::now(), tsc: 5_000_000_000, count: 1_000_000_000 };
    let mut end = ActivitySample {
        time: start.time + Duration::from_secs(1),
        tsc: start.tsc + 3_800_000_000,
        count: start.count + 7_600_000_000,
    };
    let measure = |end, clock, scale| activity_text(start, end, clock, scale);
    assert_eq!(measure(end, ActivityClock::Tsc, ActivityScale::ActiveCores).as_deref(), Some("2.00 cores"));
    assert_eq!(measure(end, ActivityClock::Tsc, ActivityScale::Percent), None);
    end.count = start.count + 1_900_000_000;
    assert_eq!(measure(end, ActivityClock::Tsc, ActivityScale::Percent).as_deref(), Some("50.0 %"));
    end.count = start.count + 6_000_000;
    assert_eq!(measure(end, ActivityClock::Crystal, ActivityScale::Percent).as_deref(), Some("25.0 %"));
    end.count = start.count + 48_000_000;
    assert_eq!(measure(end, ActivityClock::Crystal, ActivityScale::ActiveCores).as_deref(), Some("2.00 cores"));
    end.count = 0;
    assert_eq!(measure(end, ActivityClock::Tsc, ActivityScale::Percent), None);
}

#[test]
fn unlinked_peg_aer_requires_the_known_intel_port_and_header() {
    crate::system_identity::set_thread_config_space(Some(Box::new(|device, function, offset, bus| {
        match (bus, device, function, offset) {
            (0, 1, 0 | 1, 0x100) => Some(0x0001_0002),
            (0, 1, 1, 0x1c0) => Some(0xd941_0001),
            _ => None,
        }
    })));
    assert_eq!(root_aer_offset((0, 1, 1), 0x1905_8086), Some(0x1c0));
    assert_eq!(root_aer_offset((0, 1, 1), 0x1905_10de), None);
    assert_eq!(root_aer_offset((0, 1, 0), 0x1901_8086), None);
    crate::system_identity::set_thread_config_space(None);
}

#[test]
fn gpu_slot_rows_use_the_root_port_and_show_links_behind_bridges() {
    crate::system_identity::set_thread_config_space(Some(Box::new(|device, function, offset, bus| {
        match (bus, device, function, offset) {
            (0, 0x1c, 4, 0x00) => Some(0xa294_8086),
            (0, 0x1c, 4, 0x34) | (1, 0, 0, 0x34) => Some(0x40),
            (0, 0x1c, 4, 0x40) => Some(0x0042_0010),
            (1, 0, 0, 0x40) => Some(0x0052_0010),
            (0, 0x1c, 4, 0x4c) => Some((2 << 10) | 0x43),
            (1, 0, 0, 0x4c) => Some(0x103),
            (0, 0x1c, 4, 0x50) => Some(0x0022_0002),
            (0, 0x1c, 4, 0x70) => Some(0x0001_0003),
            (0, 0x1c, 4, 0x100) => Some(0x1c01_0002),
            (0, 0x1c, 4, 0x1c0) => Some(0x0001_0001),
            (0, 0x1c, 4, 0x1c4) => Some(1 << 14),
            (0, 0x1c, 4, 0x1d0) => Some((1 << 8) | (1 << 6)),
            (0, 0x1c, 4, 0x1ec) => Some(7),
            _ => None,
        }
    })));
    let path = vec![(0, 0x1c, 4), (1, 0, 0), (2, 0, 0)];
    let rows = graphics_slot_rows(path, |name| Row::new(name, "Graphics", "System Info", "Right")).unwrap();
    let values: Vec<_> = rows.iter().map(|row| read_value(row, None, NOT_AVAILABLE)).collect();
    assert_eq!(values, [
        "Chipset (00:1c.4)", "PCIe 3.0 x4", "PCIe 2.0 x2", "L1", "64 bytes", "Disabled", "Independent",
        "Unsupported", "L1", "<1 µs", "Allowed", "Allowed", "PCIe 3.0", EM_DASH, "-3.5 dB",
        "Bad TLP, Rollover", "Completion timeout", "Correctable, Non-fatal, Fatal",
    ]);
    crate::system_identity::set_thread_config_space(None);
}

#[test]
fn graphics_endpoint_reads_payload_request_tags_and_configured_bar_from_the_card() {
    let values = |device_control| {
        crate::system_identity::set_thread_config_space(Some(Box::new(move |device, function, offset, bus| {
            if (bus, device, function) != (1, 0, 0) {
                return None;
            }
            match offset {
                0x34 => Some(0x60),
                0x60 => Some(0x0012_9c10),
                0x64 => Some(0x112c_8e21),
                0x68 => Some(device_control),
                0x100 => Some(0x10c1_0015),
                0x104 => Some(0x0007_fc00),
                0x108 => Some(0x0000_0821),
                _ => None,
            }
        })));
        let rows = graphics_endpoint_rows((1, 0, 0), |name| Row::new(name, "Graphics", "System Info", "Right"));
        crate::system_identity::set_thread_config_space(None);
        rows.iter().map(|row| read_value(row, None, NOT_AVAILABLE)).collect::<Vec<_>>()
    };
    assert_eq!(values(0x0021_2130), [
        "256 bytes", "Supported", "256 bytes", "512 bytes", "Enabled", "Enabled", "Disabled",
        "Disabled", "75 W", "256 MiB", "16 GiB",
    ]);
    assert_eq!(values(0x0000_7040), [
        "256 bytes", "Supported", "Disabled", "Disabled", "Disabled", "Disabled",
        "75 W", "256 MiB", "16 GiB",
    ]);
    assert_eq!(values(ALL_ONES_DWORD), ["256 bytes", "Supported", "75 W", "256 MiB", "16 GiB"]);
}

#[test]
fn pcie_transaction_rows_distinguish_tag_and_atomic_capabilities_from_controls() {
    let rows = |root, version, capabilities, control| {
        pcie_transaction_rows(root, version, Some(0x6), |offset| match offset {
            0x04 => Some((1 << 28) | (1 << 5) | 1),
            0x08 => Some((2 << 12) | (1 << 11) | (1 << 8) | (1 << 5)),
            0x24 => Some(capabilities),
            0x28 => Some(control),
            _ => None,
        }, |name| Row::new(name, "Graphics", "System Info", "Right"))
            .into_iter().map(|row| {
                let value = read_value(&row, None, NOT_AVAILABLE);
                (row.name, value)
            }).collect::<std::collections::HashMap<_, _>>()
    };
    let card = rows(false, 2, (1 << 17) | (1 << 16) | (1 << 8) | (1 << 7), 0);
    for (name, value) in [
        ("Bus Mastering", "Enabled"),
        ("Memory Space Decode", "Enabled"),
        ("Function-Level Reset Capability", "Supported"),
        ("No Snoop", "Enabled"),
        ("10-bit Tag Completion", "Supported"),
        ("10-bit Tag Requester", "Disabled"),
        ("AtomicOp Completion Capability", "32-bit, 64-bit"),
        ("AtomicOp Requester", "Disabled"),
    ] {
        assert_eq!(card[name], value, "{name}");
    }
    assert!(!card.contains_key("AtomicOp Egress Blocking"));

    let root = rows(true, 2, (1 << 17) | (1 << 9), (1 << 12) | (1 << 7) | (1 << 6));
    assert_eq!(root["10-bit Tag Completion"], "Unsupported");
    assert_eq!(root["10-bit Tag Requester"], "Enabled");
    assert_eq!(root["AtomicOp Completion Capability"], "128-bit CAS");
    assert_eq!(root["AtomicOp Requester"], "Enabled");
    assert_eq!(root["AtomicOp Egress Blocking"], "Enabled");
    assert!(!root.contains_key("Function-Level Reset Capability"));

    let legacy = rows(false, 1, (1 << 17) | (1 << 16), 1 << 12);
    assert_eq!(legacy["Extended Tags"], "Enabled");
    assert!(!legacy.contains_key("10-bit Tag Completion"));
    assert!(!legacy.contains_key("AtomicOp Requester"));
}

#[test]
fn pcie_slot_and_power_readouts_use_the_reported_device_capabilities() {
    let row = |name: &str| Row::new(name, "Graphics", "System Info", "Right");
    for (value, scale, expected) in [
        (75, 0, Some("75 W")), (75, 1, Some("7.5 W")), (75, 2, Some("0.75 W")),
        (75, 3, Some("0.075 W")), (0xf0, 0, Some("250 W")), (0xf1, 0, Some("275 W")),
        (0xf2, 0, Some("300 W")), (0xf3, 0, None), (0, 0, None),
    ] {
        assert_eq!(pcie_slot_limit(value, scale).as_deref(), expected);
    }
    let slot_read = |offset| match offset {
        0x14 => Some((2 << 19) | (75 << 7) | 0x62),
        0x18 => Some((1 << 22) | (1 << 10)),
        _ => None,
    };
    assert!(pcie_slot_rows(0, slot_read, row).is_empty());
    let slot = pcie_slot_rows(1 << 24, slot_read, row);
    assert_eq!(slot.iter().map(|row| read_value(row, None, NOT_AVAILABLE)).collect::<Vec<_>>(),
        ["2", "75 W", "Occupied", "Supported", "Supported", "Off"]);

    let power = |control| {
        crate::system_identity::set_thread_config_space(Some(Box::new(move |device, function, offset, bus| {
            match (bus, device, function, offset) {
                (1, 0, 0, 0x34) => Some(0x40),
                (1, 0, 0, 0x40) => Some(0x4c03_0001),
                (1, 0, 0, 0x44) => Some(control),
                _ => None,
            }
        })));
        let values = pci_power_rows((1, 0, 0), row).iter()
            .map(|row| read_value(row, None, NOT_AVAILABLE)).collect::<Vec<_>>();
        crate::system_identity::set_thread_config_space(None);
        values
    };
    assert_eq!(power(0x810a), ["D2", "D0, D3hot", "Enabled", "Raised", "Skipped"]);
    assert_eq!(power(1), [EM_DASH, "D0, D3hot", "Disabled", "Clear", "Required"]);
    assert_eq!(power(ALL_ONES_DWORD), [EM_DASH, "D0, D3hot", EM_DASH, EM_DASH]);
}

#[test]
fn pcie_aer_keeps_status_masks_and_endpoint_controls_separate() {
    let read = |next: u32, root| {
        crate::system_identity::set_thread_config_space(Some(Box::new(move |device, function, offset, bus| {
            match (bus, device, function, offset) {
                (1, 0, 0, 0x1b8) => Some((next << 20) | 0x0002_0001),
                (1, 0, 0, 0x1bc) => Some(0),
                (1, 0, 0, 0x1c0) => Some(1 << 22),
                (1, 0, 0, 0x1c4) => Some((1 << 18) | (1 << 22)),
                (1, 0, 0, 0x1c8) => Some((1 << 6) | (1 << 31)),
                (1, 0, 0, 0x1cc) => Some(0xe000),
                (1, 0, 0, 0x1d0) => Some(0xe0),
                (1, 0, 0, 0x1e4) => Some(3),
                _ => None,
            }
        })));
        let rows = pcie_aer_rows((1, 0, 0), 0x1b8, root, |name| Row::new(name, "Graphics", "System Info", "Right"));
        let values = rows.into_iter().map(|row| {
            let value = read_value(&row, None, NOT_AVAILABLE);
            (row.name, (value, row.live))
        }).collect::<std::collections::HashMap<_, _>>();
        crate::system_identity::set_thread_config_space(None);
        values
    };
    let endpoint = read(0x200, false);
    assert_eq!(endpoint["Uncorrectable Flags"], ("Clear".into(), true));
    assert_eq!(endpoint["Correctable Flags"].0, "Bad TLP, Other (0x80000000)");
    assert_eq!(endpoint["Uncorrectable Error Mask"].0, "Internal");
    assert_eq!(endpoint["Correctable Error Mask"].0, "Advisory, Internal, Log overflow");
    assert_eq!(endpoint["Fatal Error Classes"].0, "Malformed TLP, Internal");
    assert_eq!(endpoint["ECRC Generation"].0, "Enabled");
    assert_eq!(endpoint["ECRC Checking"].0, "Disabled");
    assert!(!endpoint.contains_key("Error Interrupts"));
    assert_eq!(read(0x200, true)["Error Interrupts"].0, "Correctable, Non-fatal");
    assert!(!read(0x1d0, false).contains_key("ECRC Generation"));
}

#[test]
fn pcie_link_policy_distinguishes_local_support_from_configured_state() {
    let rows = |version, device_control, latency, substate_control, next: u32| {
        crate::system_identity::set_thread_config_space(Some(Box::new(move |device, function, offset, bus| {
            match (bus, device, function, offset) {
                (1, 0, 0, 0x100) => Some((next << 20) | 0x0001_0018),
                (1, 0, 0, 0x104) => Some(latency),
                (1, 0, 0, 0x110) => Some(0x0001_001e),
                (1, 0, 0, 0x114) => Some(0x1e),
                (1, 0, 0, 0x118) => Some(substate_control),
                _ => None,
            }
        })));
        let result = pcie_link_policy_rows((1, 0, 0), version, |offset| match offset {
            0x0c => Some(0x0047_f905),
            0x10 => Some(0x1083_0148),
            0x24 => Some(0x0007_0993),
            0x28 => Some(device_control),
            0x2c => Some(0x0180_003e),
            _ => None,
        }, |name| Row::new(name, "Graphics", "System Info", "Right"));
        crate::system_identity::set_thread_config_space(None);
        result.into_iter().map(|row| {
            let value = read_value(&row, None, NOT_AVAILABLE);
            (row.name, value)
        }).collect::<std::collections::HashMap<_, _>>()
    };
    let enabled = rows(2, 0x405, 0x0420_0846, 0xa, 0x110);
    for (name, value) in [
        ("ASPM", "Disabled"),
        ("Read Completion Boundary", "128 bytes"),
        ("ASPM Capability", "L1"),
        ("ASPM L1 Exit Latency", ">64 µs"),
        ("Common Clock", "Enabled"),
        ("Clock Source", "Slot reference"),
        ("Clock Power Management", "Enabled"),
        ("Completion Timeout", "16–55 ms"),
        ("Completion Timeout Ranges", "A, B"),
        ("Latency Tolerance Reporting", "Enabled"),
        ("Max Snoop Latency", "71680 ns"),
        ("Max No-Snoop Latency", "1024 ns"),
        ("ASPM L1 Substate Capability", "L1.1 and L1.2"),
        ("ASPM L1 Substates", "L1.1"),
        ("PCI-PM L1 Substate Capability", "L1.1"),
        ("PCI-PM L1 Substates", "L1.1"),
        ("Supported Link Generations", "Gen 1, 2, 3, 4, 5"),
    ] {
        assert_eq!(enabled[name], value, "{name}");
    }
    assert!(!enabled.contains_key("ASPM L0s Exit Latency"));

    let reserved = rows(2, 9, 0xe420_1846, 1, 0x110);
    assert!(!reserved.contains_key("Completion Timeout"));
    assert_eq!(reserved["Latency Tolerance Reporting"], "Disabled");
    assert!(!reserved.contains_key("Max Snoop Latency"));
    assert!(!reserved.contains_key("Max No-Snoop Latency"));
    assert!(!reserved.contains_key("PCI-PM L1 Substates"));
    let overlapping = rows(2, 0x10, 0x0420_0846, 0, 0x104);
    assert_eq!(overlapping["Completion Timeout"], "Disabled");
    assert!(!overlapping.contains_key("Max Snoop Latency"));
    assert_eq!(rows(1, 0x405, 0x0420_0846, 0xa, 0x110).len(), 7);
}

#[test]
fn pcie_lane_readouts_keep_recorded_errors_and_preset_directions_separate() {
    let rows = |root, flags, next: u32, presets: [u32; 2]| {
        crate::system_identity::set_thread_config_space(Some(Box::new(move |device, function, offset, bus| {
            match (bus, device, function, offset) {
                (1, 0, 0, 0x100) => Some((next << 20) | 0x0001_0019),
                (1, 0, 0, 0x104) => Some(2),
                (1, 0, 0, 0x108) => Some(flags),
                (1, 0, 0, 0x10c) => Some(presets[0]),
                (1, 0, 0, 0x110) => Some(presets[1]),
                _ => None,
            }
        })));
        let values = pcie_lane_rows((1, 0, 0), Some(0x43), root, |name| {
            Row::new(name, "Graphics", "System Info", "Right")
        }).into_iter().map(|row| {
            let value = read_value(&row, None, NOT_AVAILABLE);
            (row.name, (value, row.live))
        }).collect::<std::collections::HashMap<_, _>>();
        crate::system_identity::set_thread_config_space(None);
        values
    };
    let root = rows(true, 0xffff, 0x114, [0x2707_2707; 2]);
    assert_eq!(root["Recorded Lane Errors"], ("0x0000FFFF".into(), true));
    assert_eq!(root["Gen 3 Equalization Interrupt"].0, "Enabled");
    assert_eq!(root["Gen 3 TX Presets"].0, "P7 (all 4 lanes)");
    assert_eq!(root["Gen 3 RX Hints"].0, "0 (all 4 lanes)");
    assert_eq!(root["Gen 3 Partner RX Hints"].0, "2 (all 4 lanes)");
    let endpoint = rows(false, 0, 0x114, [0x7700_7700, 0x7f00_7f00]);
    assert_eq!(endpoint["Recorded Lane Errors"].0, "Clear");
    assert_eq!(endpoint["Gen 3 TX Presets (lanes 0–3)"].0, "P7 P7 — —");
    assert_eq!(endpoint.len(), 2);
    let short = rows(false, ALL_ONES_DWORD, 0x110, [0x2707_2707; 2]);
    assert_eq!(short.len(), 1);
    assert_eq!(short["Recorded Lane Errors"].0, EM_DASH);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn cpuid_frequency_rows_use_the_reported_reference_and_skip_missing_values() {
    let rows = cpu_frequency_rows(3800, 4200, 100);
    let value = |name| read_value(rows.iter().find(|row| row.name == name).unwrap(), None, NOT_AVAILABLE);
    assert_eq!(value("CPU Base Frequency"), "3800 MHz");
    assert_eq!(value("CPU Max Frequency"), "4200 MHz");
    assert_eq!(value("CPU Base Ratio"), "38.0 ×");
    assert_eq!(value("CPU Max Ratio"), "42.0 ×");
    assert_eq!(value("BCLK"), "100 MHz");
    assert_eq!(value("Nominal Bus Clock"), "100 MHz");
    assert!(rows.iter().any(|r| r.name == "Sampled Core Ratio" && r.tab == "Sensors" && r.live));
    let sampled = rows.iter().find(|row| row.name == "Core Ratio").unwrap();
    assert_eq!(sampled.label(), "Core Ratio (sampled)");
    assert!(sampled.live);
    let rows = cpu_frequency_rows(3800, 0, 0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "CPU Base Frequency");
    assert!(cpu_frequency_rows(u32::MAX, u32::MAX, u32::MAX).is_empty());
}

#[test]
fn controller_clock_sensors_follow_ratio_and_reference_changes() {
    let hardware = FakeHardware::new().with_dword(BASE + SA_PERFORMANCE_STATUS, 0x2700_0a12).install();
    let rows = controller_clock_sensors(BASE);
    assert!(rows.iter().all(|r| r.tab == "Sensors" && r.live));
    let values = || rows.each_ref().map(|row| read_value(row, None, NOT_AVAILABLE));
    assert_eq!(values(), ["1200.0 MHz", "2400 MT/s", "133.3 MHz", "18 ×", "9 ×", "0.833 ns", "2400.0 MHz", "0.417 ns"]);
    hardware.set_dword(BASE + SA_PERFORMANCE_STATUS, 0x80 | 23);
    assert_eq!(values(), ["1150.0 MHz", "2300 MT/s", "100.0 MHz", "23 ×", "11.5 ×", "0.870 ns", "2300.0 MHz", "0.435 ns"]);
    for raw in [0, 0x80, u32::MAX] {
        hardware.set_dword(BASE + SA_PERFORMANCE_STATUS, raw);
        assert!(values().iter().all(|v| v == EM_DASH));
    }
}

#[test]
fn cpu_clock_policy_reports_selected_profiles_and_checks_register_validity() {
    let values = || cpu_clock_policy_rows(BASE).iter()
        .map(|row| read_value(row, None, NOT_AVAILABLE)).collect::<Vec<_>>();
    {
        let _hardware = FakeHardware::new()
            .with_dword(BASE + 0x5f3c, 38)
            .with_dword(BASE + 0x5f50, 0x8000_0000)
            .with_dword(BASE + 0x5f54, 0)
            .install();
        assert_eq!(values(), ["Nominal (38 ×)", "Locked", "Unset", "Unlocked"]);
    }
    {
        let _hardware = FakeHardware::new()
            .with_dword(BASE + 0x5f3c, 38)
            .with_dword(BASE + 0x5f48, (32 << 16) | 520)
            .with_dword(BASE + 0x5f50, 2)
            .with_dword(BASE + 0x5f54, 0x8000_0020)
            .install();
        assert_eq!(values(), ["Level 2 (32 ×)", "Unlocked", "32 ×", "Locked"]);
    }
    let _hardware = FakeHardware::new()
        .with_dword(BASE + 0x5f3c, 38)
        .with_dword(BASE + 0x5f50, 1)
        .with_dword(BASE + 0x5f54, ALL_ONES_DWORD)
        .install();
    assert!(values().is_empty());
}

#[cfg(target_arch = "x86_64")]
#[test]
fn cpuid_cache_size_uses_lines_partitions_ways_and_sets() {
    let [row, geometry] = cpu_cache_rows((3 << 5) | 3, (11 << 22) | 63, 8191, 6).unwrap();
    assert_eq!(row.name, "L3");
    assert_eq!(read_value(&row, None, NOT_AVAILABLE), "6 MiB, 12-way");
    assert_eq!(read_value(&geometry, None, NOT_AVAILABLE), "64 B / 8192");
    assert!(geometry.extra_str("advanced_details").unwrap().contains("Complex indexing. Inclusive"));
    let [row, geometry] = cpu_cache_rows((1 << 5) | 2, (7 << 22) | (1 << 12) | 63, 31, 0).unwrap();
    assert_eq!(row.name, "L1 Instruction");
    assert_eq!(read_value(&row, None, NOT_AVAILABLE), "32 KiB, 8-way");
    assert_eq!(read_value(&geometry, None, NOT_AVAILABLE), "64 B / 32");
    assert!(cpu_cache_rows(0, 0, 0, 0).is_none());
    assert!(cpu_cache_rows((3 << 5) | 3, u32::MAX, u32::MAX, 0).is_none());
}

#[test]
fn core_layout_counts_enabled_threads_without_guessing_smt_support() {
    let read = |row: &Row| read_value(row, None, NOT_AVAILABLE);
    let rows = core_layout_rows("Kaby Lake", 4, 0);
    assert_eq!(read(&rows[0]), "4 × Kaby Lake");
    assert_eq!(read(&rows[1]), "1 thread per core");
    assert_eq!(read(&core_layout_rows("Skylake", 2, 2)[1]), "2 threads per core");
    assert_eq!(read(&core_layout_rows("Kaby Lake", 4, 2)[1]), "2 single-threaded, 2 dual-threaded");
    assert!(core_layout_rows("Unknown", 4, 4).is_empty());
    assert!(core_layout_rows("Skylake", 0, 0).is_empty());
    assert!(core_layout_rows("Kaby Lake", 2, 3).is_empty());
}

#[test]
fn gpu_summary_keeps_identical_devices_and_falls_back_without_wmi() {
    let cards = ["NVIDIA A", "NVIDIA A", " NVIDIA B ", ""];
    let summary = |wmi| graphics_summary(cards.into_iter(), None, wmi);
    assert_eq!(summary(None).as_deref(), Some("2 × NVIDIA A / NVIDIA B"));
    assert_eq!(summary(Some("NVIDIA A / NVIDIA B / AMD C")).as_deref(), Some("2 × NVIDIA A / NVIDIA B / AMD C"));
    assert_eq!(graphics_summary([].into_iter(), Some(0x5912), None).as_deref(), Some("Intel HD Graphics 630"));
    assert_eq!(graphics_summary([].into_iter(), None, Some("AMD C")).as_deref(), Some("AMD C"));
    assert!(graphics_summary([].into_iter(), None, None).is_none());
}

#[test]
fn dmi_bar_requires_enable_and_a_valid_address() {
    let decode = |low, high| dmi_base(|offset| match offset {
        0x68 => Some(low),
        0x6c => Some(high),
        _ => None,
    });
    assert_eq!(decode(0xfed1_8001, 0), Some(0xfed1_8000));
    assert_eq!(decode(0xfed1_8001, 1), Some(0x1_fed1_8000));
    assert_eq!(decode(0xfed1_8000, 0), None);
    assert_eq!(decode(0xfed1_8003, 0), None);
    assert_eq!(decode(0xfed1_8001, 0x80), None);
    assert_eq!(decode(1, 0), None);
    assert_eq!(decode(u32::MAX, u32::MAX), None);
}

#[test]
fn dmi_link_uses_negotiated_speed_and_width() {
    let capability = DmiLink::decode(0x0041_ac43).unwrap();
    assert_eq!(capability.text(), "DMI 3.0 x4 (8.0 GT/s)");
    assert_eq!(DmiLink::negotiated(0x0043, capability).unwrap().text(), capability.text());
    assert_eq!(DmiLink::negotiated(0x0022, capability).unwrap().text(), "DMI 2.0 x2 (5.0 GT/s)");
    assert!(DmiLink::negotiated(0x0843, capability).is_none());
    assert!(DmiLink::negotiated(0xffff, capability).is_none());
    assert!(DmiLink::negotiated(0x0033, capability).is_none());
    assert!(DmiLink::decode(0x0044).is_none());
    assert!(DmiLink::negotiated(0x0043, DmiLink::decode(0x0022).unwrap()).is_none());
}

#[test]
fn dmi_diagnostics_follow_live_generation_and_keep_error_classes_separate() {
    let capability = DmiLink::decode(0x0041_ac43).unwrap();
    let hardware = FakeHardware::new()
        .with_dword(BASE + DMI_LINK_CONTROL, 0x0043_0000)
        .with_dword(BASE + DMI_LINK_CONTROL_2, 0x001e_0043)
        .with_dword(BASE + 0x1d0, (1 << 30) | (1 << 12) | (1 << 6))
        .with_dword(BASE + 0x1c4, (1 << 19) | (1 << 18) | (1 << 4))
        .install();
    let rows = dmi_rows(BASE, capability);
    let value = |row| read_value(&rows[row], None, NOT_AVAILABLE);
    assert_eq!([0, 2, 3, 4, 5, 6, 7, 8].map(value), [
        "DMI 3.0 x4 (8.0 GT/s)", "DMI 3.0 (8.0 GT/s)", "Disabled", "Recovery only",
        "Complete (phases 1–3 passed)", EM_DASH, "Bad TLP, Replay timeout",
        "Data link protocol, Malformed TLP",
    ]);

    hardware.set_dword(BASE + DMI_LINK_CONTROL, 0x0843_0003);
    assert_eq!([0, 3, 5, 6].map(value), ["Training", "L0s and L1", EM_DASH, EM_DASH]);

    hardware.set_dword(BASE + DMI_LINK_CONTROL, 0x0042_0002);
    hardware.set_dword(BASE + DMI_LINK_CONTROL_2, 0x0001_0002);
    assert_eq!([0, 2, 3, 4, 5, 6].map(value), [
        "DMI 2.0 x4 (5.0 GT/s)", "DMI 2.0 (5.0 GT/s)", "L1", "Allowed", EM_DASH, "-3.5 dB",
    ]);

    hardware.set_dword(BASE + DMI_LINK_CONTROL, ALL_ONES_DWORD);
    hardware.set_dword(BASE + DMI_LINK_CONTROL_2, 0x0000_0004);
    hardware.set_dword(BASE + 0x1d0, ALL_ONES_DWORD);
    hardware.set_dword(BASE + 0x1c4, 0);
    assert_eq!([0, 2, 3, 7, 8].map(value), [EM_DASH, EM_DASH, EM_DASH, EM_DASH, "Clear"]);
}

#[test]
fn idle_counters_keep_inactive_codes_and_compare_only_enabled_policies() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + SA_PERFORMANCE_STATUS, 18)
        .with_dword(BASE + SELF_REFRESH_CONFIG, 0x10200)
        .with_dword(BASE + POWER_DOWN_CONFIG, 0x0030_2080)
        .with_dword(b + POWER_DOWN_CONFIG, 0x01ff_cfff)
        .install();
    let clock = Qclk::from_status(18).map(MemoryClock::SystemAgent);
    let rows = idle_counter_rows(BASE, [Some(BASE), Some(b)], clock);
    let read = |ch| rows.each_ref().map(|r| read_value(r, r.is_dual().then_some(ch), NOT_AVAILABLE));
    assert!(rows.iter().all(|row| row.live));
    assert_eq!(read(Channel::A), ["128", "48", "-80 cycles", "512 (426.67 ns)"]);
    assert_eq!(read(Channel::B), ["4095 (inactive)", "255 (inactive)", "Inactive", "512 (426.67 ns)"]);
    hw.set_dword(BASE + POWER_DOWN_CONFIG, 0x00ff_1000);
    hw.set_dword(BASE + SELF_REFRESH_CONFIG, 0x1_01ff);
    assert_eq!(read(Channel::A), ["0", "255", "+255 cycles", "511 (below minimum)"]);
    hw.set_dword(BASE + POWER_DOWN_CONFIG, 0x0100_3001);
    hw.set_dword(BASE + SELF_REFRESH_CONFIG, 65535);
    assert_eq!(read(Channel::A), ["1", "0 (inactive)", "Inactive", "65535 (inactive)"]);
    hw.set_dword(BASE + POWER_DOWN_CONFIG, 0x0001_0002);
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, u32::MAX);
    hw.set_dword(BASE + SELF_REFRESH_CONFIG, 0x1ffff);
    assert_eq!(read(Channel::A), ["2 (inactive)", "1", "Inactive", "65535"]);
    hw.set_dword(BASE + POWER_DOWN_CONFIG, u32::MAX);
    hw.set_dword(BASE + SELF_REFRESH_CONFIG, u32::MAX);
    assert!(read(Channel::A).iter().all(|value| value == EM_DASH));
}

#[test]
fn power_windows_use_current_clock_and_keep_refresh_limit_independent_of_trefi() {
    let hw = FakeHardware::new()
        .with_dword(BASE + SA_PERFORMANCE_STATUS, 18)
        .with_dword(BASE + POWER_DOWN_CONFIG, 0x0030_2080)
        .with_dword(BASE + SELF_REFRESH_CONFIG, 0x10200)
        .with_dword(BASE + REFRESH_POLICY, 81 << 25)
        .with_dword(BASE + REFRESH_TIMING, (313 << 16) | 9364)
        .with_dword(BASE + SELF_REFRESH_TIMING, (5 << 12) | 768)
        .install();
    let bases = [Some(BASE), None];
    let rows = low_power_window_rows(BASE, bases, Qclk::from_status(18).map(MemoryClock::SystemAgent));
    let read = |i: usize| read_value(&rows[i], Some(Channel::A), NOT_AVAILABLE);
    assert_eq!(read(0), "-1080.00 ns");
    assert_eq!(read(1), "5.00 ns to 70.2 µs");
    assert_eq!(read(2), "333 DCLK (277.50 ns)");
    assert_eq!(read(3), "775 DCLK (645.83 ns)");
    assert_eq!(read(4), "639 DCLK (532.50 ns)");
    assert!(rows.iter().all(|r| read_value(r, Some(Channel::B), NOT_AVAILABLE) == EM_DASH));
    hw.set_dword(BASE + REFRESH_TIMING, (313 << 16) | 16000);
    hw.set_dword(BASE + REFRESH_POLICY, 84 << 25);
    assert_eq!(read(0), "+1480.00 ns");
    hw.set_dword(BASE + POWER_DOWN_CONFIG, 0);
    assert_eq!(read(1), EM_DASH);
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, 0x80 | 20);
    assert_eq!(read(2), "332 DCLK (332.00 ns)");
    hw.set_dword(BASE + REFRESH_TIMING, 0);
    assert_eq!(read(2), EM_DASH);
    assert_eq!(read(3), "774 DCLK (774.00 ns)");
    assert_eq!(read(4), EM_DASH);
    hw.set_dword(BASE + SELF_REFRESH_CONFIG, 512);
    assert_eq!(read(3), EM_DASH);
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, ALL_ONES_DWORD);
    assert_eq!(read(0), EM_DASH);
    assert!(low_power_window_rows(BASE, bases, Some(MemoryClock::Smbios(2400))).is_empty());
}

#[test]
fn power_down_delays_follow_live_policy_and_require_a_controller_clock_for_ns() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + SA_PERFORMANCE_STATUS, 18)
        .with_dword(BASE + POWER_DOWN_CONFIG, 0x0030_2080)
        .with_dword(BASE + POWER_DOWN, 0x2414_9d86)
        .with_dword(b + POWER_DOWN_CONFIG, 0x7030)
        .with_dword(b + POWER_DOWN, 0x2414_9d86)
        .with_dword(b + SCHEDULER_CONTROL, 1 << 6)
        .install();
    let clock = Qclk::from_status(18).map(MemoryClock::SystemAgent);
    let rows = power_down_policy_rows(BASE, [Some(BASE), Some(b)], clock);
    let read = |ch| rows.each_ref().map(|r| read_value(r, Some(ch), NOT_AVAILABLE));
    assert!(rows.iter().all(|r| r.live && r.tab == "IMC"));
    assert_eq!(read(Channel::A), ["128 DCLK (106.67 ns)", "8 DCLK (6.67 ns)", "Not required", EM_DASH,
        "20 DCLK (16.67 ns)", "36 DCLK (30.00 ns)", "2 DCLK (1.67 ns)", "6 DCLK (5.00 ns)", EM_DASH, "14 DCLK (11.67 ns)"]);
    assert_eq!(read(Channel::B), ["48 DCLK (40.00 ns)", "29 DCLK (24.17 ns)", "Required timer disabled", "8 DCLK (6.67 ns)",
        "20 DCLK (16.67 ns)", "36 DCLK (30.00 ns)", "2 DCLK (1.67 ns)", "6 DCLK (5.00 ns)", "14 DCLK (11.67 ns)", "35 DCLK (29.17 ns)"]);
    hw.set_dword(b + SCHEDULER_CONTROL, 0);
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, 0x80 | 20);
    assert_eq!(&read(Channel::B)[..4], ["48 DCLK (48.00 ns)", "29 DCLK (29.00 ns)", "Timer enabled", "8 DCLK (8.00 ns)"]);
    assert_eq!(read(Channel::B)[9], "35 DCLK (35.00 ns)");
    hw.set_dword(BASE + MC_BIOS_DATA, 9);
    let mrc = power_down_policy_rows(BASE, [Some(BASE), None], Some(MemoryClock::Mrc(9)));
    assert_eq!(read_value(&mrc[9], Some(Channel::A), NOT_AVAILABLE), "14 DCLK (11.67 ns)");
    hw.set_dword(BASE + MC_BIOS_DATA, ALL_ONES_DWORD);
    assert_eq!(read_value(&mrc[9], Some(Channel::A), NOT_AVAILABLE), "14 DCLK");
    let fallback = power_down_policy_rows(BASE, [Some(BASE), None], Some(MemoryClock::Smbios(2400)));
    assert_eq!(read_value(&fallback[1], Some(Channel::A), NOT_AVAILABLE), "8 DCLK");
    assert!(fallback.iter().all(|r| read_value(r, Some(Channel::B), NOT_AVAILABLE) == EM_DASH));
    hw.set_dword(BASE + POWER_DOWN_CONFIG, 0x1080);
    assert_eq!(read(Channel::A)[1], EM_DASH);
    assert_eq!(read(Channel::A)[3], "8 DCLK (8.00 ns)");
    assert_eq!(read(Channel::A)[9], EM_DASH);
    hw.set_dword(BASE + POWER_DOWN, 0x80);
    assert_eq!(read(Channel::A)[8], EM_DASH);
    hw.set_dword(BASE + POWER_DOWN, ALL_ONES_DWORD);
    assert!(read(Channel::A)[3..].iter().all(|v| v == EM_DASH));
    hw.set_dword(BASE + POWER_DOWN, 0x2414_9d86);
    hw.set_dword(BASE + POWER_DOWN_CONFIG, 0);
    assert!(read(Channel::A)[4..].iter().all(|v| v == EM_DASH));
    assert_eq!(read(Channel::A)[0], EM_DASH);
    hw.set_dword(BASE + POWER_DOWN_CONFIG, u32::MAX);
    assert!(read(Channel::A).iter().all(|value| value == EM_DASH));
}

#[test]
fn power_down_rows_decode_channel_modes_and_inactive_timers() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + POWER_DOWN_CONFIG, 0x0030_2080)
        .with_dword(BASE + CHANNEL_STRIDE + POWER_DOWN_CONFIG, 0x0100_f020)
        .with_dword(BASE + SCHEDULER_CONTROL, 0x1000)
        .with_dword(BASE + CHANNEL_STRIDE + SCHEDULER_CONTROL, 0x1040)
        .with_dword(BASE + PAGE_CLOSE_IDLE_TIMER, 0x0060_0040)
        .with_dword(BASE + CHANNEL_STRIDE + PAGE_CLOSE_IDLE_TIMER, 0x0060_0020)
        .install();
    let rows = power_down_rows([Some(BASE), Some(BASE + CHANNEL_STRIDE)]);
    let read = |channel| rows.each_ref().map(|row| read_value(row, Some(channel), NOT_AVAILABLE));
    assert_eq!(read(Channel::A), ["PPD", "128 DCLK", "Per rank", "Fast (tXP)", "Enabled", "48 cycles", "Enabled", "64", "Disabled", "Enabled"]);
    assert_eq!(read(Channel::B), ["APD + PPD", "32 DCLK", "Whole channel", "Slow (tXPDLL)", "Disabled", "Inactive", "Disabled", "32", "Enabled", "Enabled"]);
    hardware.set_dword(BASE + POWER_DOWN_CONFIG, 1 << 12);
    assert_eq!(&read(Channel::A)[8..], ["Enabled", "Disabled"]);
    hardware.set_dword(BASE + POWER_DOWN_CONFIG, 0);
    assert_eq!(&read(Channel::A)[8..], ["Disabled", "Disabled"]);
    assert_eq!(&read(Channel::A)[..4], ["Disabled", "Inactive", "Per rank", "Inactive"]);
}

#[test]
fn dimm_energy_rows_scale_the_firmware_coefficients_and_skip_empty_slots() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + DDR_ENERGY_SCALE, 5)
        .with_dword(BASE + DIMM_IDLE_ENERGY, 0x0000_0b00)
        .with_dword(BASE + DIMM_POWER_DOWN_ENERGY, 0x0000_0700)
        .with_dword(BASE + DIMM_ACTIVATE_ENERGY, 0x0000_8f00)
        .with_dword(BASE + DIMM_READ_ENERGY, 0x0000_c800)
        .with_dword(BASE + DIMM_WRITE_ENERGY, 0x0000_9600)
        .with_dword(BASE + CHANNEL_STRIDE + DIMM_IDLE_ENERGY, 0x0000_c100)
        .install();
    let ranks = [[0, 1], [0, 1]];
    let rows = dimm_energy_rows(BASE, ranks, None);
    assert!(rows.iter().all(|row| row.name.starts_with("DIMM 1 ")));
    let channel_a: Vec<_> = rows.iter().map(|row| read_value(row, Some(Channel::A), NOT_AVAILABLE)).collect();
    assert_eq!(channel_a, ["320.1 pJ/cycle", "203.7 pJ/cycle", "4161.8 pJ", "5820.8 pJ", "4365.6 pJ"]);
    assert_eq!(read_value(&rows[0], Some(Channel::B), NOT_AVAILABLE), "29.1 pJ/cycle");

    let one_slot = dimm_energy_rows(BASE, [[0, 1], [0, 0]], Some(MemoryClock::Smbios(2400)));
    assert_eq!(one_slot.len(), 5);
    assert_eq!(read_value(&one_slot[0], Some(Channel::B), NOT_AVAILABLE), NOT_AVAILABLE);
    let clock = Some(MemoryClock::Mrc(9));
    let modeled = dimm_energy_rows(BASE, ranks, clock);
    assert_eq!(read_value(&modeled[5], Some(Channel::A), NOT_AVAILABLE), "384.2 / 244.5 mW");
    assert_eq!(read_value(&modeled[6], Some(Channel::A), NOT_AVAILABLE), "+139.7 mW");
    assert_eq!(read_value(&modeled[5], Some(Channel::B), NOT_AVAILABLE), NOT_AVAILABLE);
    hardware.set_dword(BASE + DIMM_POWER_DOWN_ENERGY, 0);
    assert_eq!(dimm_energy_rows(BASE, ranks, clock).len(), 5);
    hardware.set_dword(BASE + DDR_ENERGY_SCALE, ALL_ONES_DWORD);
    assert!(dimm_energy_rows(BASE, ranks, clock).is_empty());
}

#[test]
fn channel_layout_distinguishes_single_dual_and_flex_modes() {
    use crate::wmi_util::{FakeWmi, WmiObject};

    let decode = |inter_channel, a, b| memory_layout(BASE, |address| match address - BASE {
        INTER_CHANNEL => Some(inter_channel),
        0x500c => a,
        0x5010 => b,
        _ => None,
    });
    let dual = decode(4 << 12, Some(4), Some(4)).unwrap();
    assert_eq!((dual.mode(), dual.interleaved(), dual.non_interleaved()), ("Dual Channel", 8, 0));
    let flex = decode((4 << 12) | (1 << 4), Some(4), Some((4 << 16) | 8)).unwrap();
    assert_eq!(flex.capacity, [4, 12]);
    assert_eq!((flex.mode(), flex.interleaved(), flex.non_interleaved()), ("Flex Mode", 8, 8));
    let single = decode(1 << 4, Some(0), Some(8)).unwrap();
    assert_eq!((single.mode(), single.interleaved(), single.non_interleaved()), ("Single Channel", 0, 8));
    assert_eq!([single, dual, flex].map(|layout| layout.populated_slots), [1, 2, 3]);

    let memory_array = || FakeWmi::new().class(
        "Win32_PhysicalMemoryArray", vec![WmiObject::new().with("MemoryDevices", 4i64)],
    );
    memory_array().failing("Win32_PhysicalMemory").install();
    assert_eq!(slots_used(Some(dual)).as_deref(), Some("2 populated"));
    memory_array().class("Win32_PhysicalMemory", vec![WmiObject::new().with("Capacity", 4i64 << 30); 2]).install();
    assert_eq!(slots_used(Some(dual)).as_deref(), Some("2 of 2"));
    FakeWmi::new()
        .class("Win32_PhysicalMemory", vec![WmiObject::new().with("Capacity", 4i64 << 30); 2])
        .class("Win32_PhysicalMemoryArray", vec![WmiObject::new()
            .with("MemoryDevices", 4i64).with("EnumeratedMemoryDevices", 4i64)])
        .install();
    assert_eq!(slots_used(Some(dual)).as_deref(), Some("2 of 4"));

    assert!(decode(4 << 12, Some(4), Some(8)).is_none());
    assert!(decode(2 << 12, Some(4), Some(4)).is_none());
    assert!(decode((4 << 12) | 1, Some(4), Some(4)).is_none());
    assert!(decode(0, Some(0), Some(0)).is_none());
    assert!(decode(0, Some(4), Some(ALL_ONES_DWORD)).is_none());
    assert!(decode(0, Some(4), None).is_none());

    let [capacities, interleaved, non_interleaved] = memory_layout_rows(flex);
    assert_eq!(read_value(&capacities, Some(Channel::A), NOT_AVAILABLE), "4 GB");
    assert_eq!(read_value(&capacities, Some(Channel::B), NOT_AVAILABLE), "12 GB");
    assert_eq!(read_value(&interleaved, None, NOT_AVAILABLE), "8 GB");
    assert_eq!(read_value(&non_interleaved, None, NOT_AVAILABLE), "8 GB");
}

#[test]
fn sku_limit_rows_keep_cpu_capability_separate_from_installed_memory() {
    let values = |capabilities| capability_rows(capabilities).map(|row| read_value(&row, None, NOT_AVAILABLE));
    assert_eq!(values(0), ["Supported", "2", "2", "Unsupported"]);
    assert_eq!(values(1 << 25), ["Unsupported", "2", "2", "Unsupported"]);
    assert_eq!(values(1 << 14), ["Supported", "1", "2", "Unsupported"]);
    assert_eq!(values(1 << 12), ["Supported", "2", "1", "Unsupported"]);
    assert_eq!(values(0x4201_205d), ["Unsupported", "2", "2", "Supported"]);
}

#[test]
fn thermal_policy_and_status_distinguish_configured_and_recorded_values() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_CONTROL, 0x177)
        .with_dword(BASE + DDR_RAPL_FLOOR, 0x0d33)
        .with_dword(BASE + DDR_THERMAL_INTERRUPTS, 0xa947_0451)
        .with_dword(BASE + DDR_ENERGY_SCALE, 3)
        .with_dword(BASE + DDR_DIMM_THERMAL_STATUS, 0x0e0d)
        .with_dword(BASE + PACKAGE_THERMAL_STATUS, 2)
        .with_dword(BASE + CPU_COOLING_MARGIN, 0xfe80)
        .install();
    let channels = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
    let settings = ddr_thermal_policy_rows(BASE, channels);
    let read = |row, channel| read_value(&settings[row], channel, NOT_AVAILABLE);
    assert_eq!([0, 1, 2, 3, 4, 5].map(|row| read(row, None)),
        ["Closed loop", "2x (Warm/Hot)", "Enabled", "BIOS", "Enabled", "Locked"]);
    assert_eq!(read(6, Some(Channel::A)), "6.375 W");
    assert_eq!(read(6, Some(Channel::B)), "1.625 W");
    assert_eq!(read(7, None), "Warm, 2× Refresh, Threshold 2");
    assert_eq!(read(8, None), "71");
    assert_eq!(read(9, None), "169");
    assert_eq!(read(10, None), "3 (116.4 pJ/code)");
    let [slot_0, slot_1] = dimm_thermal_rows(BASE, [[1, 2], [1, 0]]);
    assert_eq!(read_value(&slot_0, Some(Channel::A), NOT_AVAILABLE), "Warm");
    assert_eq!(read_value(&slot_1, Some(Channel::A), NOT_AVAILABLE), "Hot");
    assert_eq!(read_value(&slot_0, Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    assert_eq!(read_value(&slot_1, Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    let [throttling, recorded, headroom, cooling_margin] = package_thermal_rows(BASE);
    assert_eq!(read_value(&throttling, None, NOT_AVAILABLE), "Inactive");
    assert_eq!(read_value(&recorded, None, NOT_AVAILABLE), "Recorded");
    assert_eq!(read_value(&headroom, None, NOT_AVAILABLE), EM_DASH);
    assert_eq!(read_value(&cooling_margin, None, NOT_AVAILABLE), "-1.5 °C");
    assert_eq!(peci_cooling_margin(0), Some(0.0));
    assert_eq!(peci_cooling_margin(0x7f00), None);
    assert_eq!(peci_cooling_margin(u32::MAX), None);
    drop(hardware);

    let _hardware = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_CONTROL, 3 << 2)
        .with_dword(BASE + DDR_DIMM_THERMAL_STATUS, 0)
        .install();
    let row = &ddr_thermal_policy_rows(BASE, channels)[1];
    assert_eq!(read_value(row, None, NOT_AVAILABLE), NOT_AVAILABLE);
    assert_eq!(read_value(&slot_0, Some(Channel::A), NOT_AVAILABLE), EM_DASH);
}

#[test]
fn thermal_monitor_selects_only_supported_sources_and_populated_budgets() {
    let hw = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_CONTROL, 0)
        .with_dword(BASE + DDR_THERMAL_INTERRUPTS, 0x505)
        .with_dword(BASE + DDR_DIMM_THERMAL_STATUS, 0x0c04)
        .with_dword(BASE + DIMM_WARM_BUDGET, 0x2a11)
        .with_dword(BASE + DIMM_HOT_BUDGET + 4, 0x3712)
        .with_dword(BASE + DIMM_PCU_TEMPERATURE[0], 0x3112)
        .with_dword(BASE + DIMM_PCU_TEMPERATURE[1], 0xff42)
        .install();
    let rows = thermal_monitor_rows(BASE, [[0, 1], [0, 2]]);
    assert_eq!(rows.len(), 4);
    let read = |i: usize, ch| read_value(&rows[i], ch, NOT_AVAILABLE);
    let a = Some(Channel::A);
    let b = Some(Channel::B);
    assert_eq!(read(0, None), "No thermal input");
    assert_eq!(read(1, None), "None");
    assert_eq!(read(2, a), "No thermal input");
    assert_eq!(read(3, a), EM_DASH);
    hw.set_dword(BASE + DDR_THERMAL_CONTROL, 16);
    assert_eq!(read(0, None), "External only");
    assert_eq!(read(1, None), "Warm, Hot");
    assert_eq!(read(2, a), "Warm · code 42");
    assert_eq!(read(2, b), "Hot · code 55");
    hw.set_dword(BASE + DDR_THERMAL_CONTROL, 17);
    assert_eq!(read(0, None), "Open loop + external");
    assert_eq!(read(3, a), EM_DASH);
    hw.set_dword(BASE + DDR_THERMAL_CONTROL, 19);
    assert_eq!(read(0, None), "Closed loop + external");
    assert_eq!(read(1, None), "Warm, Hot, Threshold 1, Threshold 2");
    assert_eq!(read(3, a), "49");
    assert_eq!(read(3, b), EM_DASH);
    hw.set_dword(BASE + DIMM_PCU_TEMPERATURE[0], 0);
    hw.set_dword(BASE + DDR_DIMM_THERMAL_STATUS, 0x0800);
    assert_eq!(read(3, a), EM_DASH);
    assert_eq!(read(2, a), "Cold · no warm/hot budget");
    assert_eq!(read(2, b), EM_DASH);
    hw.set_dword(BASE + DDR_THERMAL_CONTROL, ALL_ONES_DWORD);
    assert_eq!(read(0, None), EM_DASH);
    assert_eq!(read(2, a), EM_DASH);
}

#[test]
fn dimm_thermal_settings_follow_channel_registers_and_slot_bytes() {
    let _hardware = FakeHardware::new()
        .with_dword(BASE + 0x5890, 0x0000_483f)
        .with_dword(BASE + 0x5894, 0x0000_ff00)
        .with_dword(BASE + 0x5898, 0x0000_6156)
        .with_dword(BASE + 0x589c, 0x0000_7200)
        .with_dword(BASE + 0x58d0, 0x0000_a522)
        .with_dword(BASE + 0x58d4, 0x0000_0000)
        .with_dword(BASE + 0x58d8, 0x0000_9344)
        .with_dword(BASE + 0x58dc, ALL_ONES_DWORD)
        .install();
    let rows = dimm_thermal_policy_rows(BASE, [[1, 1], [0, 2]]);
    let read = |name, channel| {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row.tab, "IMC");
        read_value(row, Some(channel), NOT_AVAILABLE)
    };
    assert_eq!(read("DIMM 0 Warm Threshold Code", Channel::A), "63");
    assert_eq!(read("DIMM 0 Warm Threshold Code", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("DIMM 1 Warm Threshold Code", Channel::B), "255");
    assert_eq!(read("DIMM 1 Hot Threshold Code", Channel::B), "114");
    assert_eq!(read("DIMM 1 Warm Throttle Budget Code", Channel::A), "165");
    assert_eq!(read("DIMM 1 Warm Throttle Budget Code", Channel::B), "0");
    assert_eq!(read("DIMM 1 Hot Throttle Budget Code", Channel::A), "147");
    assert_eq!(read("DIMM 1 Hot Throttle Budget Code", Channel::B), NOT_AVAILABLE);
    assert!(dimm_thermal_policy_rows(BASE, [[0; 2]; 2]).is_empty());
}

#[test]
fn limiting_shares_keep_slots_and_rapl_domains_independent() {
    let hw = FakeHardware::new()
        .with_dword(BASE + DIMM_THROTTLE_DURATION[0], 0x0001_0000)
        .with_dword(BASE + DIMM_THROTTLE_DURATION[1], 0)
        .with_dword(BASE + DRAM_ENERGY_STATUS, 123)
        .with_dword(BASE + PACKAGE_RAPL_PERFORMANCE, 55)
        .with_dword(BASE + DRAM_RAPL_PERFORMANCE, 10)
        .install();
    let time = Arc::new(Mutex::new(Instant::now()));
    let clock = time.clone();
    let rows = limiting_share_rows(BASE, [[1, 1], [0, 1]], move || *clock.lock().unwrap());
    let read = |i: usize, ch| read_value(&rows[i], ch, NOT_AVAILABLE);
    let all = || [read(0, None), read(1, None), read(2, Some(Channel::A)),
        read(3, Some(Channel::A)), read(3, Some(Channel::B))];
    assert_eq!(all(), [EM_DASH; 5]);
    hw.set_dword(BASE + DIMM_THROTTLE_DURATION[0], (257 << 16) | 128);
    hw.set_dword(BASE + DIMM_THROTTLE_DURATION[1], 512 << 16);
    hw.set_dword(BASE + PACKAGE_RAPL_PERFORMANCE, 1079);
    *time.lock().unwrap() += Duration::from_secs(1);
    assert_eq!(all(), ["100.00 %", "0.00 %", "12.50 %", "25.00 %", "50.00 %"]);
    hw.clear_log();
    assert_eq!(read(3, Some(Channel::B)), "50.00 %");
    assert_eq!(read(2, Some(Channel::B)), EM_DASH);
    assert!(hw.phys_reads().is_empty());
    hw.set_dword(BASE + DRAM_ENERGY_STATUS, 0);
    hw.set_dword(BASE + PACKAGE_RAPL_PERFORMANCE, 0);
    hw.set_dword(BASE + DIMM_THROTTLE_DURATION[0], ALL_ONES_DWORD);
    hw.set_dword(BASE + DIMM_THROTTLE_DURATION[1], 2000 << 16);
    *time.lock().unwrap() += Duration::from_secs(1);
    assert_eq!(all(), [EM_DASH; 5]);
    hw.set_dword(BASE + DRAM_ENERGY_STATUS, 22);
    hw.set_dword(BASE + DIMM_THROTTLE_DURATION[0], 0);
    *time.lock().unwrap() += Duration::from_secs(1);
    assert_eq!(all(), ["0.00 %", EM_DASH, EM_DASH, EM_DASH, "0.00 %"]);
    *time.lock().unwrap() += Duration::from_secs(11);
    assert_eq!(all(), [EM_DASH; 5]);
}

#[test]
fn dimm_throttle_counters_use_independent_slot_fields() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + DIMM_THROTTLE_DURATION[0], 0x0400_0200)
        .with_dword(BASE + DIMM_THROTTLE_DURATION[1], 0xaaaa_ffff)
        .install();
    let rows = dimm_throttle_rows(BASE, [[1, 1], [1, 0]]);
    let read = |index, channel| read_value(&rows[index], Some(channel), NOT_AVAILABLE);
    assert_eq!(read(0, Channel::A), "0.500 s");
    assert_eq!(read(0, Channel::B), "63.999 s");
    assert_eq!(read(1, Channel::A), "1.000 s");
    assert_eq!(read(1, Channel::B), NOT_AVAILABLE);
    hardware.set_dword(BASE + DIMM_THROTTLE_DURATION[0], 0);
    assert_eq!(read(1, Channel::A), "0.000 s");
    assert!(rows.iter().all(|row| row.live));
}

#[test]
fn cpu_power_split_uses_paired_intervals_and_keeps_independent_domains() {
    use crate::intel::intel_rapl::{CORE_ENERGY, PACKAGE_ENERGY, RAPL_POWER_UNIT};
    let hw = FakeHardware::new()
        .with_dword(BASE + RAPL_POWER_UNIT, 0x000a_0e03)
        .with_dword(BASE + PACKAGE_POWER_SKU, 80)
        .with_dword(BASE + PACKAGE_ENERGY, 0u32.wrapping_sub(16384))
        .with_dword(BASE + CORE_ENERGY, 16384)
        .install();
    let time = Arc::new(Mutex::new(Instant::now()));
    let clock = time.clone();
    let rows = cpu_power_rows(BASE, move || *clock.lock().unwrap());
    let read = || rows.each_ref().map(|r| read_value(r, None, NOT_AVAILABLE));
    assert_eq!(read(), [EM_DASH; 5]);
    let advance = |p, c, seconds| {
        hw.set_dword(BASE + PACKAGE_ENERGY, p);
        hw.set_dword(BASE + CORE_ENERGY, c);
        *time.lock().unwrap() += Duration::from_secs(seconds);
    };
    advance(11 * 16384, 10 * 16384, 1);
    assert_eq!(read_value(&rows[3], None, NOT_AVAILABLE), "75.0 %");
    advance(12 * 16384, 12 * 16384, 0);
    assert_eq!(read(), ["12.0 W", "9.0 W", "3.0 W", "75.0 %", "120.0 %"]);
    advance(12 * 16384, 12 * 16384, 1);
    assert_eq!(read(), ["1.0 W", "2.0 W", EM_DASH, EM_DASH, "10.0 %"]);
    advance(14 * 16384, ALL_ONES_DWORD, 1);
    assert_eq!(read(), ["2.0 W", EM_DASH, EM_DASH, EM_DASH, "20.0 %"]);
    advance(15 * 16384, 14 * 16384, 31);
    assert_eq!(read(), [EM_DASH; 5]);
    hw.set_dword(BASE + RAPL_POWER_UNIT, 0);
    advance(16 * 16384, 15 * 16384, 1);
    assert_eq!(read(), [EM_DASH; 5]);
}

#[test]
fn package_power_rows_distinguish_configured_limits_from_cpu_tdp() {
    use crate::intel::intel_rapl::RAPL_POWER_UNIT;

    let hardware = FakeHardware::new()
        .with_dword(BASE + RAPL_POWER_UNIT, 0x000a_0e03)
        .with_dword(BASE + PACKAGE_POWER_SKU, 728)
        .with_dword(BASE + PACKAGE_POWER_LIMIT_1, POWER_LIMIT_ENABLE | (1 << 16) | (14 << 17) | (3 << 22) | 720)
        .with_dword(BASE + PACKAGE_POWER_LIMIT_2, (1 << 31) | POWER_LIMIT_ENABLE | 947)
        .install();
    let rows = || package_power_rows(BASE).map(|row| read_value(&row, None, NOT_AVAILABLE));
    assert_eq!(rows(), ["91 W", "90 W (clamp enabled)", "28.000 s", "118.375 W", "Locked"]);
    drop(hardware);

    let hardware = FakeHardware::new()
        .with_dword(BASE + RAPL_POWER_UNIT, 0x000a_0e03)
        .with_dword(BASE + PACKAGE_POWER_SKU, 728)
        .with_dword(BASE + PACKAGE_POWER_LIMIT_1, (1 << 16) | 720)
        .with_dword(BASE + PACKAGE_POWER_LIMIT_2, 947)
        .install();
    assert_eq!(rows(), ["91 W", "Disabled", EM_DASH, "Disabled", "Unlocked"]);
    drop(hardware);

    let _hardware = FakeHardware::new()
        .with_dword(BASE + RAPL_POWER_UNIT, u32::MAX)
        .with_dword(BASE + PACKAGE_POWER_SKU, 728)
        .with_dword(BASE + PACKAGE_POWER_LIMIT_1, POWER_LIMIT_ENABLE | 720)
        .with_dword(BASE + PACKAGE_POWER_LIMIT_2, POWER_LIMIT_ENABLE | 947)
        .install();
    assert_eq!(rows(), [EM_DASH; 5]);
}

#[test]
fn dram_rapl_rows_show_enabled_limits_and_use_fixed_dram_units() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + DRAM_ENERGY_STATUS, 1000)
        .with_dword(BASE + DRAM_POWER_LIMIT_1, POWER_LIMIT_ENABLE | (10 << 17) | (2 << 22) | 208)
        .with_dword(BASE + DRAM_POWER_LIMIT_2, (1 << 31) | POWER_LIMIT_ENABLE | (2 << 17) | 222)
        .with_dword(BASE + DRAM_RAPL_PERFORMANCE, 1536)
        .install();
    let rows = dram_rapl_limit_rows(BASE);
    let values = || rows.each_ref().map(|row| read_value(row, None, NOT_AVAILABLE));
    assert_eq!(values(), ["26 W", "1.500 s", "27.75 W", "0.004 s", "Locked", "1.500 s"]);

    hardware.set_dword(BASE + DRAM_POWER_LIMIT_2, 0x0054_00de);
    hardware.set_dword(BASE + DRAM_POWER_LIMIT_1, 0);
    hardware.set_dword(BASE + DRAM_RAPL_PERFORMANCE, 0);
    assert_eq!(values(), ["Disabled", EM_DASH, "Disabled", EM_DASH, "Unlocked", "0.000 s"]);

    hardware.set_dword(BASE + DRAM_ENERGY_STATUS, 0);
    assert_eq!(values(), [EM_DASH; 6]);
}

#[test]
fn dram_power_recovers_after_stale_samples_and_register_read_failures() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + DRAM_ENERGY_STATUS, u32::MAX - 8191)
        .install();
    let start = Instant::now();
    let now = Arc::new(Mutex::new(start));
    let clock = Arc::clone(&now);
    let rows = dram_traffic_rows(BASE, None, None, move || *clock.lock().unwrap());
    let power = rows.iter().find(|r| r.name == "DRAM Power (RAPL)").unwrap();
    let read = || read_value(power, None, NOT_AVAILABLE);
    let poll = |millis, counts| {
        *now.lock().unwrap() = start + Duration::from_millis(millis);
        hardware.set_dword(BASE + DRAM_ENERGY_STATUS, counts);
        read()
    };
    assert_eq!(read(), EM_DASH);
    assert_eq!(poll(500, 8192), "2.00 W");
    assert_eq!(poll(4500, 16384), EM_DASH);
    assert_eq!(poll(5000, 24576), "1.00 W");
    assert_eq!(poll(5500, ALL_ONES_DWORD), EM_DASH);
    assert_eq!(poll(6000, 0), EM_DASH);
    assert_eq!(poll(6500, 0), EM_DASH);
    assert_eq!(poll(7000, 8192), "1.00 W");
}

#[test]
fn frequency_limit_rows_keep_current_reasons_separate_from_sticky_flags() {
    let _hardware = FakeHardware::new()
        .with_dword(BASE + PACKAGE_THERMAL_STATUS, 0x8833_0000)
        .with_dword(BASE + IA_PERFORMANCE_LIMIT, (1 << 27) | (1 << 22) | (1 << 10) | (1 << 9) | 1)
        .with_dword(BASE + PACKAGE_RAPL_PERFORMANCE, 1536)
        .install();
    let headroom = &package_thermal_rows(BASE)[2];
    assert_eq!(read_value(headroom, None, NOT_AVAILABLE), "51 °C");
    let reasons = frequency_limit_rows(BASE).map(|row| read_value(&row, None, NOT_AVAILABLE));
    assert_eq!(reasons, ["PROCHOT, PL1", "VR thermal, PL2/PL3", "1.500 s"]);
}

#[test]
fn smbus_policy_requires_the_intel_200_series_smbus_function() {
    let read = |id, class, config| {
        smbus_policy_rows(|offset| match offset {
            0 => Some(id),
            8 => Some(class),
            0x40 => config,
            _ => unreachable!(),
        }).map(|rows| rows.map(|row| read_value(&row, None, NOT_AVAILABLE)))
    };
    assert_eq!(
        read(PCH_SMBUS_ID, 0x0c05_0000, Some(0x11)),
        Some(["Enabled".into(), "PCI interrupt".into(), "Enabled".into()]),
    );
    assert_eq!(
        read(PCH_SMBUS_ID, 0x0c05_0000, Some(2)),
        Some(["Disabled".into(), "SMI".into(), "Disabled".into()]),
    );
    assert!(read(PCH_SMBUS_ID, 0x0c05_0000, None).is_none());
    assert!(read(PCH_SMBUS_ID, 0x0c05_0000, Some(ALL_ONES_DWORD)).is_none());
    assert!(read(PCH_SMBUS_ID, 0x0c03_0000, Some(0x11)).is_none());
    assert!(read(ALL_ONES_DWORD, 0x0c05_0000, Some(0x11)).is_none());
}

#[test]
fn pch_temperature_requires_an_active_sensor_and_os_address() {
    let base = |id, command, power, low, high| pch_thermal_base(|offset| match offset {
        0 => Some(id),
        0x04 => Some(command),
        0x54 => Some(power),
        0x10 => Some(low),
        0x14 => Some(high),
        _ => None,
    });
    assert_eq!(base(PCH_THERMAL_ID, 2, 0, BASE as u32 | 4, 0), Some(BASE));
    assert_eq!(base(PCH_THERMAL_ID, 2, 0, BASE as u32 | 4, 1), Some(BASE | (1 << 32)));
    assert_eq!(base(ALL_ONES_DWORD, 2, 0, BASE as u32 | 4, 0), None);
    assert_eq!(base(PCH_THERMAL_ID, 0, 0, BASE as u32 | 4, 0), None);
    assert_eq!(base(PCH_THERMAL_ID, 2, 3, BASE as u32 | 4, 0), None);
    assert_eq!(base(PCH_THERMAL_ID, 2, 0, BASE as u32 | 5, 0), None);
    assert_eq!(base(PCH_THERMAL_ID, 2, 0, BASE as u32 | 4, ALL_ONES_DWORD), None);
    assert_eq!(base(PCH_THERMAL_ID, 2, 0, 4, 0), None);

    let temp = |enabled, status, raw| pch_temperature(BASE, |address, width| match (address - BASE, width) {
        (8, 1) => Some(enabled),
        (6, 1) => Some(status),
        (0, 2) => Some(raw),
        _ => None,
    });
    assert_eq!(temp(0x81, 0x10, 0x121), Some(94.5));
    assert_eq!(temp(0x01, 0x10, 0xb7), Some(41.5));
    assert_eq!(temp(0, 0x10, 0xb7), None);
    assert_eq!(temp(1, 0, 0xb7), None);
    assert_eq!(temp(0xff, 0x10, 0xb7), None);
    assert_eq!(temp(1, 0xff, 0xb7), None);
    assert_eq!(temp(1, 0x10, 0), None);
    assert_eq!(temp(1, 0x10, 0xffff), None);
}

#[test]
fn pch_thermal_policy_distinguishes_enabled_flags_and_programmed_limits() {
    let rows = pch_thermal_policy_rows(|| Some(BASE), |address, width| match (address - BASE, width) {
        (0x04, 1) => Some(0x81),
        (0x06, 1) => Some(0x1c),
        (0x08, 1) | (0x0a, 1) => Some(0x81),
        (0x10, 2) => Some(320),
        (0x40, 4) => Some((1 << 31) | (1 << 29) | (290 << 20) | (280 << 10) | 270),
        (0x60, 2) => Some((1 << 15) | 301),
        _ => None,
    });
    assert_eq!(rows.each_ref().map(|row| read_value(row, None, EM_DASH)), [
        "Active", "Enabled", "Enabled", "T0 85.0 °C / T1 90.0 °C / T2 95.0 °C",
        "Locked", "Enabled at 110.0 °C", "100.5 °C", "SMI, GPE",
    ]);

    let idle = pch_thermal_policy_rows(|| Some(BASE), |address, width| match (address - BASE, width) {
        (0x04, 1) | (0x08, 1) => Some(1),
        (0x06, 1) => Some(0),
        (0x0a, 1) => Some(0xff),
        (0x10, 2) => Some(0x1ff),
        (0x40, 4) => Some(0),
        (0x60, 2) => Some(301),
        _ => None,
    });
    assert_eq!(idle.each_ref().map(|row| read_value(row, None, EM_DASH)), [
        "Dynamic shutdown", EM_DASH, "Disabled", "Inactive", "Unlocked",
        "Enabled (default trip code)", "Disabled", "None",
    ]);

    let absent = pch_thermal_policy_rows(|| None, |_, _| panic!("missing BAR must prevent register reads"));
    assert!(absent.iter().all(|row| read_value(row, None, EM_DASH) == EM_DASH));
}

#[test]
fn command_codes_distinguish_programmed_and_active_n_to_one_ratios() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + SCHEDULER, 0x0c00_4834)
        .with_dword(b + SCHEDULER, 0x7c)
        .install();
    let bases = [Some(BASE), Some(b)];
    let mut rows = controller_rows(BASE, bases);
    rows.extend(training_rows(bases));
    rows.extend(scheduler_reset_rows(bases));
    let read = |name: &str, ch| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(ch), NOT_AVAILABLE);
    assert_eq!(read("CMD Stretch Code", Channel::A), "1");
    assert_eq!(read("N:1 Ratio", Channel::A), "3 (inactive)");
    assert_eq!(read("CMD Stretch Code", Channel::B), "3");
    assert_eq!(read("N:1 Ratio", Channel::B), "7");
    assert_eq!(read("N:1 Reset Delay", Channel::B), "Inactive");
    hw.set_dword(b + SCHEDULER, 0x007f_000c);
    for name in ["N:1 Ratio", "N:1 Bubble Interval", "N:1 Reset Commands", "N:1 Reset Delay"] {
        assert_eq!(read(name, Channel::B), "Invalid (0)");
    }
    assert_eq!(read("N:1 Reset on WR", Channel::B), "On (invalid ratio)");
    for mask in 0..16 {
        hw.set_dword(b + SCHEDULER, (mask << 16) | 0x0070_001c);
        hw.set_dword(BASE + SCHEDULER, (mask << 16) | 0x0070_0014);
        for (bit, command) in ["WR", "RD", "ACT", "PRE"].iter().enumerate() {
            let name = format!("N:1 Reset on {command}");
            let state = if mask & (1 << bit) != 0 { "On" } else { "Off" };
            assert_eq!(read(&name, Channel::B), state);
            assert_eq!(read(&name, Channel::A), format!("{state} (inactive)"));
        }
        assert_eq!(read("N:1 Reset Delay", Channel::B), if mask == 0 { "Inactive" } else { "7 DCLK" });
    }
}

#[test]
fn memory_request_status_distinguishes_pending_from_a_latched_rate() {
    let hw = FakeHardware::new().with_dword(BASE + MC_BIOS_DATA, 9).install();
    for (request, expected) in [
        (9, Some("Idle (rate matched)")), (10, Some("Idle (rate differs)")),
        (0x8000_0009, Some("Pending")), (u32::MAX, None), (0, None), (0x109, None),
    ] {
        hw.set_dword(BASE + MC_BIOS_REQUEST, request);
        assert_eq!(memory_request_status(BASE).as_deref(), expected);
    }
    hw.set_dword(BASE + MC_BIOS_REQUEST, 9);
    hw.set_dword(BASE + MC_BIOS_DATA, u32::MAX);
    assert_eq!(memory_request_status(BASE).as_deref(), Some("Idle"));
}

#[test]
fn clock_comparisons_keep_source_and_firmware_disagreement_visible() {
    let hw = FakeHardware::new()
        .with_dword(BASE + MC_BIOS_DATA, 8)
        .with_dword(BASE + SA_PERFORMANCE_STATUS, 18)
        .install();
    let selected = memory_clock(Qclk::from_status(18), Some(8), Some(2133));
    let rows = imc_clock_comparisons(BASE, selected, Some(2133));
    let read = |i: usize| read_value(&rows[i], None, NOT_AVAILABLE);
    assert_eq!(read(0), "MRC latch · 2133 MT/s");
    assert_eq!(read(1), "2133 MT/s");
    assert_eq!(read(2), "+267.0 MT/s (Differs)");
    assert_eq!(read(3), "+0.3 MT/s (Match)");
    hw.set_dword(BASE + MC_BIOS_DATA, ALL_ONES_DWORD);
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, 16);
    assert_eq!(read(2), "+0.3 MT/s (Match)");
    assert_eq!(read(3), EM_DASH);
    assert_eq!(imc_clock_comparisons(BASE, selected, None).len(), 1);
    assert!(imc_clock_comparisons(BASE, None, None).is_empty());
}

#[test]
fn compares_the_bios_request_and_mrc_readback_with_the_controller_rate() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + MC_BIOS_REQUEST, 9)
        .with_dword(BASE + MC_BIOS_DATA, 9)
        .with_dword(BASE + SA_PERFORMANCE_STATUS, 0x2700_0a12)
        .install();
    let rows = memory_request_rows(BASE);
    let clocks = imc_clock_rows(BASE);
    assert!(clocks.iter().all(|r| r.tab == "IMC" && r.live));
    let current = || clocks.each_ref().map(|r| read_value(r, None, NOT_AVAILABLE));
    assert_eq!(current(), ["9 × 133.33 ≈ 1200.0 MHz", "9 × 133.33 ≈ 1200.0 MHz",
        "9 × 133.33 ≈ 1200.0 MHz", "18 × 133.33 ≈ 2400.0 MHz"]);
    let values = || rows.each_ref().map(|row| read_value(row, None, NOT_AVAILABLE));
    assert_eq!(values(), ["2400 MT/s", "2400 MT/s", "Match"]);
    hardware.set_dword(BASE + MC_BIOS_REQUEST, 10);
    hardware.set_dword(BASE + SA_PERFORMANCE_STATUS, 0x2700_0a10);
    assert_eq!(values(), ["2667 MT/s", "2400 MT/s", "Differs"]);
    assert_eq!(current()[0], "10 × 133.33 ≈ 1333.3 MHz");
    assert_eq!(current()[1], "9 × 133.33 ≈ 1200.0 MHz");
    hardware.set_dword(BASE + MC_BIOS_REQUEST, 0x8000_0009);
    hardware.set_dword(BASE + SA_PERFORMANCE_STATUS, 0x80 | 23);
    assert_eq!(current(), [EM_DASH, "9 × 133.33 ≈ 1200.0 MHz",
        "11.5 × 100.00 ≈ 1150.0 MHz", "23 × 100.00 ≈ 2300.0 MHz"]);
    hardware.set_dword(BASE + MC_BIOS_REQUEST, 0x109);
    hardware.set_dword(BASE + MC_BIOS_DATA, ALL_ONES_DWORD);
    assert_eq!(values(), [EM_DASH; 3]);
}

#[test]
fn active_reference_and_snapshot_checks_track_changes_without_substituting_clocks() {
    let hw = FakeHardware::new()
        .with_dword(BASE + SA_PERFORMANCE_STATUS, 18)
        .with_dword(BASE + MC_BIOS_DATA, 9)
        .install();
    let fuse = active_fuse_row(BASE, Some(5 << 21), Some(2 << 17)).unwrap();
    let only_100 = active_fuse_row(BASE, Some(7 << 21), None).unwrap();
    let snapshot = timing_clock_check(BASE, MemoryClock::SystemAgent(Qclk::from_status(18).unwrap())).unwrap();
    let latch = timing_clock_check(BASE, MemoryClock::Mrc(9)).unwrap();
    let read = |row: &Row| read_value(row, None, NOT_AVAILABLE);
    assert_eq!(read(&fuse), "133⅓ MHz · 2400 / 2400 MT/s (+0)");
    assert_eq!(read(&only_100), EM_DASH);
    assert_eq!(read(&snapshot), "Unchanged");
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, 0x80 | 24);
    assert_eq!(read(&snapshot), "Reference changed");
    assert_eq!(read(&fuse), "100 MHz · 2400 / 2200 MT/s (+200)");
    assert_eq!(read(&only_100), "100 MHz · No fuse cap");
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, 16);
    assert_eq!(read(&fuse), "133⅓ MHz · 2133 / 2400 MT/s (-267)");
    assert_eq!(read(&snapshot), "Rate changed · 2400 → 2133 MT/s");
    assert_eq!(read(&latch), "Unchanged");
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, ALL_ONES_DWORD);
    hw.set_dword(BASE + MC_BIOS_DATA, 10);
    assert_eq!(read(&fuse), EM_DASH);
    assert_eq!(read(&snapshot), EM_DASH);
    assert_eq!(read(&latch), "Rate changed · 2400 → 2667 MT/s");
    assert!(timing_clock_check(BASE, MemoryClock::Smbios(2400)).is_none());
    assert!(active_fuse_row(BASE, Some(ALL_ONES_DWORD), Some(6 << 17)).is_none());
}

#[test]
fn decodes_the_ddr4_fuse_and_each_gen3_link_capability() {
    let limit = |register| ddr4_fused_rate_row(register).map(|row| read_value(&row, None, NOT_AVAILABLE));
    assert_eq!(ddr4_fused_rate_row(0).unwrap().label(), "CPU DDR4 133 MHz Reference Fuse Rate");
    assert_eq!(limit(0x0004_0000).as_deref(), Some("2400 MT/s"));
    assert_eq!(limit(3 << 17).as_deref(), Some("2133 MT/s"));
    assert_eq!(limit(0).as_deref(), Some("No fuse cap"));
    assert_eq!(limit(6 << 17), None);
    assert_eq!(limit(ALL_ONES_DWORD), None);

    let rate_100 = |register| read_value(&ddr4_reference_100_fuse_row(register), None, NOT_AVAILABLE);
    assert_eq!(rate_100(0), "Disabled");
    assert_eq!(rate_100(1 << 21), "1400 MT/s");
    assert_eq!(rate_100(6 << 21), "2400 MT/s");
    assert_eq!(rate_100(0xa4e4_00c8), "No fuse cap");

    let links = |capabilities| pci_link_capability_rows(capabilities).map(|row| read_value(&row, None, NOT_AVAILABLE));
    assert_eq!(links(0xa4e4_00c8), ["Supported", "Supported"]);
    assert_eq!(links(1 << 20), ["Unsupported", "Supported"]);
    assert_eq!(links(1 << 15), ["Supported", "Unsupported"]);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn calculates_the_tsc_frequency_from_cpuid_ratio_and_crystal() {
    let values = |denominator, numerator, crystal_hz| {
        cpu_timebase_rows(denominator, numerator, crystal_hz).into_iter()
            .map(|row| read_value(&row, None, NOT_AVAILABLE)).collect::<Vec<_>>()
    };
    assert_eq!(values(2, 316, 0), ["24 MHz", "3792 MHz"]);
    assert_eq!(values(2, 316, 25_000_000), ["25 MHz", "3950 MHz"]);
    assert_eq!(values(0, 316, 0), ["24 MHz"]);
    assert_eq!(values(2, 0, 24_000_000), ["24 MHz"]);
}

#[test]
fn prefers_the_clock_matching_the_configured_ddr_rate() {
    let qclk = Qclk::from_status(0x2700_0a12).unwrap();
    assert_eq!(qclk.ratio, 18);
    assert_eq!(qclk.mhz(), 2400.0);
    assert_eq!(qclk.dram_ratio(), 9.0);
    assert_eq!(qclk.reference_ratio(), "100:133");
    assert_eq!(memory_clock(Some(qclk), Some(9), Some(2400)), Some(MemoryClock::SystemAgent(qclk)));
    let qclk_100 = Qclk::from_status(0x2700_0a98).unwrap();
    assert_eq!(qclk_100.reference_mhz(), 100.0);
    assert_eq!(qclk_100.mhz(), 2400.0);
    assert_eq!(qclk_100.reference_ratio(), "100:100");
    assert_eq!(Qclk::from_status(0x2700_0a97).unwrap().dram_ratio(), 11.5);
    assert_eq!(memory_clock(Some(qclk_100), None, None), Some(MemoryClock::SystemAgent(qclk_100)));
    assert_eq!(Qclk::from_status(0x2700_0a80), None);
    assert_eq!(Qclk::from_status(ALL_ONES_DWORD), None);
    assert_eq!(memory_clock(None, Some(9), None), Some(MemoryClock::Mrc(9)));
    assert_eq!(memory_clock(Some(qclk), Some(8), Some(2133)), Some(MemoryClock::Mrc(8)));
    assert_eq!(memory_clock(Some(qclk), Some(9), Some(2600)), Some(MemoryClock::Smbios(2600)));
    for unsupported in [0, 1, 2, 0x19, ALL_ONES_DWORD] {
        assert_eq!(memory_clock(None, Some(unsupported), None), None);
    }
    assert_eq!(memory_clock(None, None, Some(2400)), Some(MemoryClock::Smbios(2400)));

    let hardware = FakeHardware::new().with_dword(BASE + SA_PERFORMANCE_STATUS, 0x2700_0a12).install();
    assert_eq!(sa_clock_text(BASE, 24, 100).as_deref(), Some("3900 MHz"));
    assert_eq!(sa_clock_text(BASE, 8, 100).as_deref(), Some("1000 MHz"));
    drop(hardware);

    let _hardware = FakeHardware::new().with_dword(BASE + SA_PERFORMANCE_STATUS, 0x0000_0a12).install();
    assert_eq!(sa_clock_text(BASE, 24, 100), None);
    assert_eq!(sa_clock_text(BASE, 8, 100).as_deref(), Some("1000 MHz"));
}

#[test]
fn low_power_minima_require_a_hardware_clock_and_round_up_to_whole_cycles() {
    for (rate, expected) in [
        (1600.0, [5, 8, 8, 4, 1]),
        (1866.6667, [6, 10, 10, 5, 1]),
        (2133.3333, [7, 11, 11, 6, 2]),
        (2400.0, [7, 12, 12, 6, 2]),
        (3200.0, [9, 16, 16, 8, 2]),
    ] {
        let rows = ddr4_low_power_minima(rate);
        for (name, ticks) in ["tCKESR", "tCKSRE", "tCKSRX", "tPD", "tACTPDEN"].into_iter().zip(expected) {
            let row = rows.iter().find(|r| r.name == name).unwrap();
            assert!(read_value(row, None, NOT_AVAILABLE).starts_with(&format!("{ticks} DCLK ")), "{name} at {rate}");
        }
    }
    for rate in [1333.0, 3333.0, f64::NAN] {
        assert!(ddr4_low_power_minima(rate).is_empty());
    }
    for clock in [None, Some(MemoryClock::Smbios(2400))] {
        assert!(controller_timing_rows([Some(BASE), None], clock, WriteBasis::Controller).iter().all(|row| row.name != "tCKESR"));
    }
}

#[test]
fn duration_display_requires_a_controller_rate_and_direct_cycle_units() {
    let rows = controller_timing_rows([Some(BASE), None], Some(MemoryClock::Mrc(8)), WriteBasis::Controller);
    let rate = |name| rows.iter().find(|row| row.name == name).unwrap().extra_int("ddr_transfers_per_second");
    for name in ["tCWL", "tCWL (DRAM)", "tWR", "tCCD_L", "tRDWR_sg", "tXP", "tREFI", "tRDPRE", "tMOD",
                 "ODTL WR ON", "ODTL RD NT OFF"] {
        assert_eq!(rate(name), Some(2_133_333_333), "{name}");
    }
    for name in ["CR", "tREFIx9", "ZQCS Period", "tXS Offset", "tCLns", "tRFCns", "Rank Idle"] {
        assert_eq!(rate(name), None, "{name}");
    }
    for clock in [None, Some(MemoryClock::Smbios(2400))] {
        assert!(controller_timing_rows([Some(BASE), None], clock, WriteBasis::Controller).iter()
            .all(|row| row.extra_int("ddr_transfers_per_second").is_none()));
    }
}

#[test]
fn timing_clock_context_only_reports_ratios_supported_by_its_clock_source() {
    let values = |clock| timing_clock_rows(clock).into_iter().map(|row| {
        let value = read_value(&row, None, NOT_AVAILABLE);
        (row.display_name.unwrap(), value)
    }).collect::<Vec<_>>();
    let pairs = |values: &[(&str, &str)]| values.iter()
        .map(|&(label, value)| (label.to_owned(), value.to_owned())).collect::<Vec<_>>();
    assert_eq!(values(MemoryClock::SystemAgent(Qclk { ratio: 23, reference_100mhz: true })), pairs(&[
        ("Controller DDR rate", "2300 MT/s"), ("Controller MCLK", "1150.0 MHz"),
        ("tCK", "0.870 ns"), ("DRAM Clock Ratio", "11.5 ×"), ("DRAM Reference Ratio", "100:100"),
    ]));
    assert_eq!(values(MemoryClock::Mrc(9)), pairs(&[
        ("MRC DDR rate", "2400 MT/s"), ("MRC MCLK", "1200.0 MHz"),
        ("tCK", "0.833 ns"), ("MRC Multiplier", "9 ×"), ("MRC Reference", "133.3 MHz"),
    ]));
    assert_eq!(values(MemoryClock::Smbios(2600)), pairs(&[
        ("Configured DDR rate", "2600 MT/s"), ("Configured MCLK", "1300.0 MHz"), ("tCK", "0.769 ns"),
    ]));
}

#[test]
fn memory_ratios_follow_the_selected_rate_even_if_the_controller_reports_another_speed() {
    let qclk = Qclk::from_status(18);
    let names = |configured| memory_ratio_rows(memory_clock(qclk, Some(8), configured))
        .into_iter().map(|row| row.name).collect::<Vec<_>>();
    assert!(names(Some(2400)).iter().any(|name| name == "QCLK Ratio"));
    assert_eq!(names(Some(2133)), ["MRC Multiplier", "MRC Reference"]);
    assert!(names(Some(2666)).is_empty());
    assert!(memory_ratio_rows(None).is_empty());
}

#[test]
fn latched_clock_readouts_are_independent_of_running_and_configured_speeds() {
    let hw = FakeHardware::new().with_dword(BASE + MC_BIOS_DATA, 9)
        .with_dword(BASE + SA_PERFORMANCE_STATUS, 18).install();
    let rows = mrc_clock_sensors(BASE);
    assert!(rows.iter().all(|row| row.live && row.extra_bool("hide_when_blank")));
    let values = || rows.each_ref().map(|row| read_value(row, None, NOT_AVAILABLE));
    assert_eq!(values(), ["1200.0 MHz", "2400 MT/s", "9 ×", "0.833 ns", "+0.0 MT/s"]);
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, 0x80 | 23);
    assert_eq!(values()[4], "-100.0 MT/s");
    hw.set_dword(BASE + MC_BIOS_DATA, 8);
    assert_eq!(values(), ["1066.7 MHz", "2133 MT/s", "8 ×", "0.938 ns", "+166.7 MT/s"]);
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, ALL_ONES_DWORD);
    assert_eq!(values()[4], EM_DASH);
    assert_eq!(values()[1], "2133 MT/s");
    for raw in [0, 16, ALL_ONES_DWORD] {
        hw.set_dword(BASE + MC_BIOS_DATA, raw);
        assert!(values().iter().all(|v| v == EM_DASH));
    }
}

#[test]
fn identifies_the_host_and_requires_an_enabled_bar() {
    let base = |host, lpc, low, high| {
        mchbar(|device, offset| match (device, offset) {
            (0, 0) => Some(host),
            (31, 0) => Some(lpc),
            (0, 0x48) => Some(low),
            (0, 0x4c) => high,
            _ => unreachable!(),
        })
    };
    assert_eq!(
        base(KABY_LAKE_HOSTS[1], Z270_LPC, BASE as u32 | 1, Some(0)),
        Some((BASE, "Kaby Lake"))
    );
    assert_eq!(
        base(KABY_LAKE_HOSTS[0], Z270_LPC, 0x0001_0001, Some(1)),
        Some((0x1_0001_0000, "Kaby Lake"))
    );
    assert_eq!(
        base(KABY_LAKE_HOSTS[1], Z270_LPC, BASE as u32, Some(0)),
        None
    );
    assert_eq!(base(KABY_LAKE_HOSTS[1], Z270_LPC, 1, Some(0)), None);
    assert_eq!(base(KABY_LAKE_HOSTS[1], Z270_LPC, u32::MAX, Some(0)), None);
    assert_eq!(
        base(KABY_LAKE_HOSTS[1], Z270_LPC, BASE as u32 | 1, None),
        None
    );
    for host in SKYLAKE_HOSTS {
        assert_eq!(base(host, Z270_LPC, BASE as u32 | 1, Some(0)), Some((BASE, "Skylake")));
        assert_eq!(base(host, 0xa145_8086, BASE as u32 | 1, Some(0)), None);
    }
    assert_eq!(base(0x1904_8086, Z270_LPC, BASE as u32 | 1, Some(0)), None);
    assert_eq!(
        base(KABY_LAKE_HOSTS[1], 0xa2c4_8086, BASE as u32 | 1, Some(0)),
        None
    );
}

#[test]
fn channel_timing_tables_follow_populated_ddr4_channels() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + DIMM_DECODE[0], 4)
        .with_dword(BASE + DIMM_DECODE[1], 4 << 16)
        .with_dword(BASE + SCHEDULER, 0)
        .with_dword(BASE + CHANNEL_STRIDE + SCHEDULER, 4)
        .with_dword(BASE + 0x4000, (35 << 8) | 15)
        .with_dword(BASE + 0x4400, (38 << 8) | 17)
        .with_dword(BASE + 0x4070, (12 << 21) | (15 << 16))
        .with_dword(BASE + 0x4470, (14 << 21) | (16 << 16))
        .with_dword(BASE + 0x423c, (312 << 16) | 9360)
        .with_dword(BASE + 0x4238, 81 << 25)
        .with_dword(BASE + 0x463c, ALL_ONES_DWORD)
        .install();
    let read = |name, channel| {
        let rows = timing_rows(channel_bases(BASE, read_dword), Some(2400.0), WriteBasis::Controller);
        read_value(
            rows.iter().find(|row| row.name == name).unwrap(),
            Some(channel),
            NOT_AVAILABLE,
        )
    };
    assert_eq!(read("tCL", Channel::A), "15");
    assert_eq!(read("tCL", Channel::B), "16");
    assert_eq!(read("tRCD", Channel::B), "17");
    assert_eq!(read("tRP", Channel::B), "17");
    assert_eq!(read("tRAS", Channel::B), "38");
    assert_eq!(read("tRC", Channel::B), "55");
    assert_eq!(read("CR", Channel::A), "1N");
    assert_eq!(read("CR", Channel::B), "2N");
    assert_eq!(read("tRFC", Channel::A), "312");
    assert_eq!(read("tREFI", Channel::A), "9360");
    assert_eq!(read("tREFIx9", Channel::A), "81");
    assert_eq!(read("tRFCns", Channel::A), "260.00 ns");
    assert_eq!(read("tREFIns", Channel::A), "7800.00 ns");
    assert_eq!(read("tRFC", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("tCLns", Channel::A), "12.50 ns");
    assert_eq!(read("tCLns", Channel::B), "13.33 ns");
    assert_eq!(read("tRCDns", Channel::B), "14.17 ns");
    assert_eq!(read("tRPns", Channel::B), "14.17 ns");
    assert_eq!(read("tRASns", Channel::B), "31.67 ns");
    assert_eq!(read("tCWLns", Channel::B), "11.67 ns");

    hardware.set_dword(BASE + DIMM_DECODE[1], 0);
    assert_eq!(read("tCL", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("tCLns", Channel::B), NOT_AVAILABLE);
    hardware.set_dword(BASE + DIMM_DECODE[1], 4);
    hardware.set_dword(BASE + CHANNEL_STRIDE + SCHEDULER, 1);
    assert_eq!(read("tCL", Channel::B), NOT_AVAILABLE);
}

#[test]
fn bios_refresh_uses_distinct_period_precision_for_interval_and_exit() {
    for (grade, expected) in [
        (1600, [6240, 54, 0, 597]),
        (2133, [8316, 72, 3, 768]),
        (2400, [9364, 81, 5, 768]),
        (2667, [10400, 90, 6, 1024]),
        (3200, [12480, 108, 8, 1024]),
    ] {
        for (name, value) in ["tREFI", "tREFIx9", "tXS Offset", "tXSDLL"].into_iter().zip(expected) {
            assert_eq!(z270e_refresh_reference(name, grade).unwrap().0, value, "{grade} {name}");
        }
    }
    assert_eq!(z270e_refresh_reference("tREFI", 2450), None);
    assert_eq!(z270e_refresh_reference("tRFC", 2400), None);
}

#[test]
fn refresh_references_preserve_raw_units_and_channel_population() {
    let _hw = FakeHardware::new().with_dword(BASE + ODT_TIMING, 15 << 16).install();
    let rows = controller_timing_rows([None, Some(BASE)], Some(MemoryClock::Mrc(9)), WriteBasis::Z270e1302);
    for (name, value, cycles) in [
        ("tREFI", 9364, true), ("tREFIx9", 81, false), ("tXS Offset", 5, false),
        ("tXSDLL", 768, true), ("tZQOPER", 512, true), ("tMOD", 24, true),
        ("tZQCS", 128, true), ("ZQCS Period", 128, false),
    ] {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row.extra_int("timing_ref_a"), None);
        assert_eq!(row.extra_int("timing_ref_b"), Some(value), "{name}");
        assert_eq!(row.extra_int("ddr_transfers_per_second").is_some(), cycles, "{name}");
    }
}

#[test]
fn ddr4_recovery_uses_exact_thirds_before_rounding_to_cycles() {
    for (rate, wr, wtr_long) in [(1867, 14, 7), (2133, 16, 8), (2667, 20, 10), (2933, 22, 11)] {
        assert_eq!(jedec_write_recovery(rate), Some(wr));
        assert_eq!(ddr4_cycles(f64::from(rate), 7.5), wtr_long);
    }
    assert_eq!(ddr4_cycles(2134.0, 15.0), 17);
}

#[test]
fn inline_cwl_and_recovery_references_preserve_disagreement_and_crc_gates() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, (15 << 16) | (13 << 21))
        .with_dword(b + ODT_TIMING, (15 << 16) | (13 << 21))
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .with_dword(b + DDR4_MR2_SHADOW, 0x08d8)
        .install();
    let build = || controller_timing_rows([Some(BASE), Some(b)], Some(MemoryClock::Mrc(9)), WriteBasis::Z270e1302);
    let rows = build();
    let get = |name: &str| rows.iter().find(|r| r.name == name).unwrap();
    for (name, a, b, minimum) in [
        ("tCWL", 13, Some(11), false), ("tCWL (DRAM)", 14, Some(14), false),
        ("tCCD_S", 4, Some(4), false), ("tCCD_L", 6, Some(6), false),
        ("tRDPRE", 9, Some(9), true), ("tWRPRE", 36, None, true),
        ("tWR", 18, None, true), ("tWTR_S", 3, None, true), ("tWTR_L", 9, None, true),
    ] {
        assert_eq!(get(name).extra_int("timing_ref_a"), Some(a), "{name}");
        assert_eq!(get(name).extra_int("timing_ref_b"), b, "{name}");
        assert_eq!(get(name).extra_bool("timing_ref_minimum"), minimum, "{name}");
    }
    let details = get("tWR").extra_str("advanced_details").unwrap();
    assert!(details.contains("profile CWL") && details.contains("DDR4 minimum"));
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 0x18e0);
    for row in build().iter().filter(|r| matches!(r.name.as_str(), "tWRPRE" | "tWR" | "tWTR_L" | "tWTR_S")) {
        assert_eq!(row.extra_int("timing_ref_a"), None);
    }
}

#[test]
fn power_down_references_follow_bios_bins_and_require_valid_latency_inputs() {
    let _hw = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, (15 << 16) | (13 << 21))
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .install();
    for (rate, expected) in [
        (1600., [4, 5, 20, 1, 20, 30, 7, 4]),
        (1867., [5, 6, 23, 1, 20, 32, 8, 4]),
        (2133., [6, 7, 26, 2, 20, 34, 10, 4]),
        (2400., [6, 8, 29, 2, 20, 36, 11, 4]),
        (2667., [7, 8, 32, 2, 20, 38, 12, 4]),
        (2800., [7, 8, 34, 2, 20, 39, 12, 4]),
        (3200., [8, 8, 39, 2, 20, 42, 14, 4]),
    ] {
        let bases = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
        let mut rows = timing_rows(bases, Some(rate), WriteBasis::Z270e1302);
        z270e_timing_references(&mut rows, bases, rate);
        for (name, value) in ["tCKE", "tXP", "tXPDLL", "tPRPDEN", "tRDPDEN", "tWRPDEN", "tAONPD", "tCPDED"].into_iter().zip(expected) {
            let row = rows.iter().find(|r| r.name == name).unwrap();
            assert_eq!(row.extra_int("timing_ref_a"), Some(value), "{rate} {name}");
            assert_eq!(row.extra_bool("timing_ref_minimum"), matches!(name, "tWRPDEN" | "tCPDED"));
            if matches!(name, "tRDPDEN" | "tWRPDEN") {
                assert_eq!(row.extra_int("timing_ref_b"), None);
            }
        }
    }
}

#[test]
fn turnaround_references_keep_the_two_wtr_minima_separate_from_bios_defaults() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, (15 << 16) | (13 << 21))
        .with_dword(b + ODT_TIMING, (19 << 16) | (11 << 21))
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .with_dword(b + DDR4_MR2_SHADOW, 3 << 3)
        .install();
    let build = |clock, basis| controller_timing_rows([Some(BASE), Some(b)], clock, basis);
    let rows = build(Some(MemoryClock::Mrc(9)), WriteBasis::Z270e1302);
    let refs: Vec<_> = rows.iter().filter(|row| row.category == "Tertiary").collect();
    let codes = |key: &str| refs.iter().map(|r| r.extra_int(key).unwrap()).collect::<Vec<_>>();
    assert_eq!(codes("timing_ref_a"), [6,4,6,7, 10,10,10,11, 29,23,6,6, 6,4,7,7]);
    assert_eq!(codes("timing_ref_b"), [6,4,6,7, 16,16,16,17, 27,21,4,4, 6,4,7,7]);
    let minima: Vec<_> = refs.iter().filter(|r| r.extra_bool("timing_ref_minimum")).map(|r| r.name.as_str()).collect();
    assert_eq!(minima, ["tWRRD_sg", "tWRRD_dg"]);
    for (clock, basis) in [(Some(MemoryClock::Smbios(2400)), WriteBasis::Z270e1302),
        (Some(MemoryClock::Mrc(9)), WriteBasis::Controller), (None, WriteBasis::Z270e1302)] {
        assert!(build(clock, basis).iter().all(|r| r.extra_int("timing_ref_a").is_none()));
    }
    hw.set_dword(b + DDR4_MR2_SHADOW, 0x1018);
    let slow = build(Some(MemoryClock::Mrc(6)), WriteBasis::Z270e1302);
    let get = |name: &str| slow.iter().find(|r| r.name == name).unwrap();
    assert_eq!(get("tRDWR_sg").extra_int("timing_ref_a"), Some(9));
    assert_eq!(get("tRDWR_sg").extra_int("timing_ref_b"), None);
    assert_eq!(get("tWRWR_sg").extra_int("timing_ref_b"), Some(5));
}

#[test]
fn z270e_recovery_uses_profile_cwl_only_with_corroborating_channel_shadow() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, 13 << 21)
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .with_dword(BASE + PRECHARGE, (36 << 24) | (9 << 16))
        .with_dword(BASE + WRITE_TO_READ, (23 << 8) | 29)
        .with_dword(b + ODT_TIMING, 11 << 21)
        .with_dword(b + DDR4_MR2_SHADOW, 3 << 3)
        .with_dword(b + PRECHARGE, (33 << 24) | (9 << 16))
        .with_dword(b + WRITE_TO_READ, (20 << 8) | 26)
        .install();
    let rows = timing_rows([Some(BASE), Some(b)], Some(2400.0), WriteBasis::Z270e1302);
    let read = |name: &str, ch| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(ch), NOT_AVAILABLE);
    for (name, actual) in [("tWR", 18), ("tWTR_L", 9), ("tWTR_S", 3)] {
        assert_eq!(read(name, Channel::A), actual.to_string());
        assert_eq!(read(name, Channel::B), (actual - 1).to_string());
        let check = format!("{name} DDR4 Minimum");
        assert_eq!(read(&check, Channel::A), format!("{actual} / {actual} DCLK (Meets)"));
        assert_eq!(read(&check, Channel::B), format!("{} / {actual} DCLK (Below)", actual - 1));
    }
    assert_eq!(read("Controller WR/RTP MR0 Encoding", Channel::A), "Code 4 (18 / 9)");
    assert_eq!(read("Minimum Common MR0 WR/RTP Pair", Channel::A), "18 / 9 DCLK");
    for invalid in [0x18e0, 0x08d8, ALL_ONES_DWORD] {
        hw.set_dword(BASE + DDR4_MR2_SHADOW, invalid);
        for name in ["tWR", "tWTR_L", "tWTR_S", "Controller WR/RTP MR0 Encoding", "tWR DDR4 Minimum"] {
            assert_eq!(read(name, Channel::A), EM_DASH);
        }
        assert_eq!(read("tCWL", Channel::A), "13");
    }
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 0x08e0);
    hw.set_dword(BASE + PRECHARGE, 96 << 24);
    hw.set_dword(BASE + WRITE_TO_READ, (54 << 8) | 86);
    for name in ["tWR", "tWTR_L", "tWTR_S"] {
        assert_eq!(read(name, Channel::A), EM_DASH);
    }
}

#[test]
fn recovery_minima_use_the_running_grade_and_require_known_write_crc() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, 13 << 21)
        .with_dword(b + ODT_TIMING, 13 << 21)
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .with_dword(b + DDR4_MR2_SHADOW, 0x08e0)
        .with_dword(BASE + PRECHARGE, (36 << 24) | (9 << 16))
        .with_dword(b + PRECHARGE, (34 << 24) | (8 << 16))
        .with_dword(BASE + WRITE_TO_READ, (23 << 8) | 29)
        .with_dword(b + WRITE_TO_READ, (21 << 8) | 27)
        .install();
    let rows = ddr4_recovery_checks([Some(BASE), Some(b)], 2400.0, WriteBasis::Controller);
    let read = |index: usize, ch| read_value(&rows[index], Some(ch), NOT_AVAILABLE);
    for (i, actual, minimum) in [(0, 9, 9), (1, 19, 18), (2, 10, 9), (3, 4, 3)] {
        assert_eq!(read(i, Channel::A), format!("{actual} / {minimum} DCLK (Meets)"));
        assert_eq!(read(i, Channel::B), format!("{} / {minimum} DCLK (Below)", minimum - 1));
    }
    for shadow in [0x18e0, ALL_ONES_DWORD] {
        hw.set_dword(b + DDR4_MR2_SHADOW, shadow);
        for i in 1..4 {
            assert_eq!(read(i, Channel::B), EM_DASH);
        }
        assert_eq!(read(0, Channel::B), "8 / 9 DCLK (Below)");
    }
    for rate in [2666.0, 2667.0, 8000.0 / 3.0] {
        let rows = ddr4_recovery_checks([Some(BASE), None], rate, WriteBasis::Controller);
        assert_eq!(read_value(&rows[1], Some(Channel::A), NOT_AVAILABLE), "19 / 20 DCLK (Below)");
        assert_eq!(read_value(&rows[1], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    }
}

#[test]
fn ddr4_timing_checks_compare_programmed_delays_against_the_correct_limits() {
    let b = BASE + CHANNEL_STRIDE;
    let hardware = FakeHardware::new()
        .with_dword(BASE + SELF_REFRESH_TIMING, (24 << 26) | (5 << 12) | 768)
        .with_dword(b + SELF_REFRESH_TIMING, (26 << 26) | (3 << 12) | 767)
        .with_dword(BASE + REFRESH_TIMING, (313 << 16) | 9364)
        .with_dword(b + REFRESH_TIMING, (313 << 16) | 9364)
        .with_dword(BASE + REFRESH_POLICY, 81 << 25)
        .with_dword(b + REFRESH_POLICY, 83 << 25)
        .with_dword(BASE + SCHEDULER, 0)
        .with_dword(b + SCHEDULER, 3 << 29)
        .with_dword(BASE + POWER_DOWN, (8 << 4) | 6)
        .with_dword(b + POWER_DOWN, (7 << 4) | 5)
        .with_dword(BASE + PRECHARGE, (36 << 24) | (9 << 16))
        .with_dword(b + PRECHARGE, (42 << 24) | (9 << 16))
        .with_dword(BASE + WRITE_TO_READ, 29)
        .with_dword(b + WRITE_TO_READ, 29)
        .install();
    let rows = ddr4_timing_check_rows([Some(BASE), Some(b)], Some(2400.0), WriteBasis::Controller);
    let read = |name, channel| read_value(rows.iter().find(|row| row.name == name).unwrap(), channel, NOT_AVAILABLE);
    assert_eq!(read("tDLLK", None), "768 DCLK (640.00 ns)");
    assert_eq!(read("tZQinit", None), "1024 DCLK (853.33 ns)");
    assert_eq!(read("tMRD", None), "8 DCLK (6.67 ns)");
    for (name, a, b) in [
        ("tXSDLL vs DLL Minimum", "768 / 768 DCLK (Meets)", "767 / 768 DCLK (Below)"),
        ("tCKE Minimum Check", "6 / 6 DCLK (Meets)", "5 / 6 DCLK (Below)"),
        ("tXP Minimum Check", "8 / 8 DCLK (Meets)", "7 / 8 DCLK (Below)"),
        ("tXS Exit Margin Check", "13 / 12 DCLK (Meets)", "11 / 12 DCLK (Below)"),
        ("Nominal 1× Refresh Gap Check", "82944 / 84276 DCLK (Within limit)", "84992 / 84276 DCLK (Above limit)"),
        ("tMOD Minimum Check", "24 / 24 DCLK (Meets)", "26 / 27 DCLK (Below)"),
        ("Write-to-Precharge Check", "38 / 36 DCLK (Meets)", "38 / 42 DCLK (Below)"),
    ] {
        assert_eq!(read(name, Some(Channel::A)), a, "{name}");
        assert_eq!(read(name, Some(Channel::B)), b, "{name}");
    }
    hardware.set_dword(b + SCHEDULER, 7 << 29);
    hardware.set_dword(b + WRITE_TO_READ, ALL_ONES_DWORD);
    hardware.set_dword(b + REFRESH_POLICY, ALL_ONES_DWORD);
    assert_eq!(read("tMOD Minimum Check", Some(Channel::B)), EM_DASH);
    assert_eq!(read("Write-to-Precharge Check", Some(Channel::B)), EM_DASH);
    assert_eq!(read("Nominal 1× Refresh Gap Check", Some(Channel::B)), EM_DASH);
    assert_eq!(ddr4_dll_lock_minimum(1867.0), Some(597));
    assert_eq!(ddr4_dll_lock_minimum(2133.0), Some(768));
    assert_eq!(ddr4_dll_lock_minimum(2666.0), Some(1024));
    assert_eq!(ddr4_dll_lock_minimum(2000.0), Some(768));
    assert_eq!(ddr4_dll_lock_minimum(2500.0), Some(1024));
    assert_eq!(ddr4_dll_lock_minimum(3200.0), Some(1024));
    assert_eq!(ddr4_dll_lock_minimum(3333.0), None);
    let intermediate = ddr4_timing_check_rows([Some(BASE), Some(b)], Some(2500.0), WriteBasis::Controller);
    let reference = intermediate.iter().find(|row| row.name == "tDLLK").unwrap();
    assert_eq!(read_value(reference, None, NOT_AVAILABLE), "1024 DCLK (819.20 ns)");
    let no_reference_clock = ddr4_timing_check_rows([Some(BASE), None], None, WriteBasis::Controller);
    assert_eq!(no_reference_clock.len(), 2);
    assert_eq!(no_reference_clock[0].name, "Write-to-Precharge Check");
    assert_eq!(read_value(&no_reference_clock[1], Some(Channel::A), NOT_AVAILABLE), "82944 / 84276 DCLK (Within limit)");
    assert_eq!(read_value(&no_reference_clock[0], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
}

#[test]
fn ddr4_zq_and_power_down_checks_use_the_programmed_channel_values() {
    let b = BASE + CHANNEL_STRIDE;
    let hardware = FakeHardware::new()
        .with_dword(BASE + ZQ_CALIBRATION, (128 << 10) | 128)
        .with_dword(b + ZQ_CALIBRATION, (127 << 10) | 128)
        .with_dword(BASE + SELF_REFRESH_TIMING, 512 << 16)
        .with_dword(b + SELF_REFRESH_TIMING, 511 << 16)
        .with_dword(BASE + SCHEDULER, 4 << 12)
        .with_dword(b + SCHEDULER, 3 << 12)
        .with_dword(BASE + POWER_DOWN, (36 << 24) | (20 << 16) | (2 << 14))
        .with_dword(b + POWER_DOWN, (35 << 24) | (20 << 16) | (1 << 14))
        .with_dword(BASE + ODT_TIMING, (14 << 21) | (15 << 16))
        .with_dword(b + ODT_TIMING, (14 << 21) | (16 << 16))
        .with_dword(BASE + DDR4_MR2_SHADOW, 4 << 3)
        .with_dword(b + DDR4_MR2_SHADOW, 4 << 3)
        .install();
    let read = |rows: &[Row], name, channel| {
        read_value(rows.iter().find(|row| row.name == name).unwrap(), Some(channel), NOT_AVAILABLE)
    };
    let rows = ddr4_power_and_zq_check_rows([Some(BASE), Some(b)], Some(2400.0));
    for (name, a, b) in [
        ("tZQCS Minimum Check", "128 / 128 DCLK (Meets)", "127 / 128 DCLK (Below)"),
        ("tZQOPER Minimum Check", "512 / 512 DCLK (Meets)", "511 / 512 DCLK (Below)"),
        ("tCPDED Minimum Check", "4 / 4 DCLK (Meets)", "3 / 4 DCLK (Below)"),
        ("tPRPDEN Minimum Check", "2 / 2 DCLK (Meets)", "1 / 2 DCLK (Below)"),
        ("tRDPDEN Lower Bound", "20 / 20 DCLK (At or above floor)", "20 / 21 DCLK (Below floor)"),
        ("tWRPDEN BL8 Lower Bound", "36 / 36 DCLK (At or above floor)", "35 / 36 DCLK (Below floor)"),
    ] {
        assert_eq!(read(&rows, name, Channel::A), a, "{name}");
        assert_eq!(read(&rows, name, Channel::B), b, "{name}");
    }
    hardware.set_dword(b + DDR4_MR2_SHADOW, ALL_ONES_DWORD);
    hardware.set_dword(b + ZQ_CALIBRATION, ALL_ONES_DWORD);
    assert_eq!(read(&rows, "tWRPDEN BL8 Lower Bound", Channel::B), EM_DASH);
    assert_eq!(read(&rows, "tZQCS Minimum Check", Channel::B), NOT_AVAILABLE);

    let slower = ddr4_power_and_zq_check_rows([Some(BASE), Some(b)], Some(1866.67));
    assert_eq!(read(&slower, "tPRPDEN Minimum Check", Channel::B), "1 / 1 DCLK (Meets)");
    let no_clock = ddr4_power_and_zq_check_rows([Some(BASE), None], None);
    assert!(no_clock.iter().all(|row| !matches!(row.name.as_str(),
        "tPRPDEN Minimum Check" | "tWRPDEN BL8 Lower Bound")));
    assert_eq!(read(&no_clock, "tRDPDEN Lower Bound", Channel::B), EM_DASH);
}

#[test]
fn refresh_priority_uses_each_channels_interval_and_checks_the_panic_limit() {
    let b = BASE + CHANNEL_STRIDE;
    let hardware = FakeHardware::new()
        .with_dword(BASE + REFRESH_POLICY, 0xa200_9840)
        .with_dword(BASE + REFRESH_TIMING, 0x0139_2494)
        .with_dword(b + REFRESH_POLICY, 0x46ff_7618)
        .with_dword(b + REFRESH_TIMING, 1200)
        .install();
    let bases = [Some(BASE), Some(b)];
    let rows = refresh_priority_rows(bases, Some(2400.0));
    let values = |channel| rows.each_ref().map(|r| read_value(r, Some(channel), NOT_AVAILABLE));
    assert_eq!(values(Channel::A), [
        "64 DCLK (53.33 ns)", "74912 DCLK (62.43 µs)", "84276 DCLK (70.23 µs)", "8 / 9 (High before panic)",
    ]);
    assert_eq!(values(Channel::B), [
        "24 DCLK (20.00 ns)", "7200 DCLK (6.00 µs)", "8400 DCLK (7.00 µs)", "6 / 7 (High before panic)",
    ]);
    let fallback = refresh_priority_rows([Some(BASE), None], None);
    assert_eq!(read_value(&fallback[1], Some(Channel::A), NOT_AVAILABLE), "74912 DCLK");
    assert!(fallback.iter().all(|r| read_value(r, Some(Channel::B), NOT_AVAILABLE) == EM_DASH));
    hardware.set_dword(b + REFRESH_TIMING, 0);
    assert_eq!(values(Channel::B)[1], EM_DASH);
    for (policy, status) in [(0xa800, "8 / 10 (Panic above limit)"), (0x8900, "9 / 8 (High after panic)"),
        (0x8800, "8 / 8 (Same threshold)"), (0, EM_DASH)] {
        hardware.set_dword(b + REFRESH_POLICY, policy);
        assert_eq!(values(Channel::B)[3], status);
    }
    hardware.set_dword(b + REFRESH_POLICY, u32::MAX);
    assert!(values(Channel::B).iter().all(|v| v == EM_DASH));
}

#[test]
fn derived_refresh_timings_use_channel_offsets_and_nominal_clock() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + REFRESH_TIMING, (313 << 16) | 9364)
        .with_dword(BASE + REFRESH_POLICY, 81 << 25)
        .with_dword(BASE + SELF_REFRESH_TIMING, 0x6200_5300)
        .with_dword(BASE + ZQ_CALIBRATION, 0x0002_0080)
        .with_dword(BASE + CHANNEL_STRIDE + REFRESH_TIMING, 350 << 16)
        .with_dword(BASE + CHANNEL_STRIDE + SELF_REFRESH_TIMING, 0)
        .with_dword(BASE + CHANNEL_STRIDE + ZQ_CALIBRATION, 2)
        .install();
    let bases = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
    let [txsr, zqcs, cadence, recovery, max_interval] = derived_refresh_rows(bases, Some(2400.0));
    let read = |row, channel| read_value(row, Some(channel), NOT_AVAILABLE);
    assert_eq!(read(&txsr, Channel::A), "326 DCLK (271.67 ns)");
    assert_eq!(read(&zqcs, Channel::A), "16384 × tREFI (127.85 ms)");
    assert_eq!(read(&txsr, Channel::B), "358 DCLK (298.33 ns)");
    assert_eq!(read(&zqcs, Channel::B), "256 × tREFI");
    assert_eq!(read(&cadence, Channel::A), "128.15 kHz");
    assert_eq!(read(&recovery, Channel::A), "3.34 %");
    assert_eq!(read(&max_interval, Channel::A), "69.12 µs");
    assert_eq!(read(&cadence, Channel::B), EM_DASH);
    assert_eq!(read(&recovery, Channel::B), EM_DASH);

    let [txsr_no_clock, zqcs_no_clock, cadence_no_clock, recovery_no_clock, _] = derived_refresh_rows(bases, None);
    assert_eq!(read(&txsr_no_clock, Channel::A), "326 DCLK");
    assert_eq!(read(&zqcs_no_clock, Channel::A), "16384 × tREFI");
    assert_eq!(read(&cadence_no_clock, Channel::A), EM_DASH);
    assert_eq!(read(&recovery_no_clock, Channel::A), "3.34 %");
    hardware.set_dword(BASE + REFRESH_TIMING, (313 << 16) | 0xffff);
    hardware.set_dword(BASE + ZQ_CALIBRATION, 1023);
    assert_eq!(read(&zqcs, Channel::A), "130944 × tREFI (7151.18 ms)");
    hardware.set_dword(BASE + SELF_REFRESH_TIMING, ALL_ONES_DWORD);
    hardware.set_dword(BASE + ZQ_CALIBRATION, 1);
    assert_eq!(read(&txsr, Channel::A), EM_DASH);
    assert_eq!(read(&zqcs, Channel::A), EM_DASH);
}

#[test]
fn mr4_refresh_estimate_requires_locked_readable_policy() {
    let hw = FakeHardware::new().install();
    let row = z270e_mr4_refresh_reference(BASE);
    for (raw, expected) in [(0x160, "0x0008 Enabled (A3=1)"), (0x60, "0x0000 Disabled (A3=0)"),
        (0x100, EM_DASH), (0, EM_DASH), (ALL_ONES_DWORD, EM_DASH)] {
        hw.set_dword(BASE + DDR_THERMAL_CONTROL, raw);
        assert_eq!(read_value(&row, None, NOT_AVAILABLE), expected);
    }
}

#[test]
fn refresh_temperature_decodes_only_populated_ranks_with_refresh_policy_enabled() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_CONTROL, DDR4_TEMPERATURE_CONTROLLED_REFRESH)
        .with_dword(BASE + DDR4_MPR_RANK_TEMPERATURE, 0xff00_0101)
        .with_dword(BASE + CHANNEL_STRIDE + DDR4_MPR_RANK_TEMPERATURE, 0x0101_0102)
        .install();
    let rows = rank_refresh_temperature_rows(BASE, [Some(BASE), Some(BASE + CHANNEL_STRIDE)], [[0, 2], [2, 0]], Some(MemoryClock::Mrc(9)));
    assert_eq!(rows.len(), 16);
    let read = |index: usize| read_value(&rows[4 * index], None, NOT_AVAILABLE);
    let history = |index: usize| [1, 2, 3].map(|offset| read_value(&rows[4 * index + offset], None, NOT_AVAILABLE));
    assert_eq!(rows[0].name, "ChA DIMM 1 R0 Refresh Temperature");
    assert_eq!(read(0), "Cold (single refresh)");
    assert_eq!(read(1), EM_DASH);
    assert_eq!(read(2), "Hot (double refresh)");
    assert_eq!(read(3), "Normal (default code)");
    hardware.set_dword(BASE + MC_BIOS_DATA, 9);
    hardware.set_dword(BASE + REFRESH_TIMING, 9364 | (312 << 16));
    hardware.set_dword(BASE + CHANNEL_STRIDE + REFRESH_TIMING, 9001 | (312 << 16));
    assert_eq!(history(0), ["7.803 µs", "128.15 kHz", "3.33 %"]);
    assert_eq!(history(1), [EM_DASH; 3]);
    assert_eq!(history(2), ["3.750 µs", "266.64 kHz", "6.93 %"]);
    assert_eq!(history(3), [EM_DASH; 3]);
    let all = rank_refresh_imc_rows(BASE, [Some(BASE), Some(BASE + CHANNEL_STRIDE)], [[0, 2], [2, 0]], Some(MemoryClock::Mrc(9)));
    let (imc, derived): (Vec<_>, Vec<_>) = all.into_iter().partition(|row| row.name.ends_with("Refresh Code"));
    let (estimates, costs): (Vec<_>, Vec<_>) = derived.into_iter().partition(|r| r.name.ends_with("tREFI Estimate"));
    let cost = |i: usize, ch| read_value(&costs[i], Some(ch), NOT_AVAILABLE);
    assert_eq!(cost(2, Channel::A), "128.15 kHz / 3.33 %");
    assert_eq!(cost(0, Channel::B), "266.64 kHz / 6.93 %");
    assert_eq!(cost(1, Channel::B), EM_DASH);
    assert_eq!(cost(0, Channel::A), EM_DASH);
    assert_eq!(estimates.len(), 4);
    let interval = |i: usize, ch| read_value(&estimates[i], Some(ch), NOT_AVAILABLE);
    assert_eq!(estimates[2].extra_int("controller_rank"), Some(2));
    assert_eq!(estimates[2].extra_int("rank_channels"), Some(1));
    assert_eq!(interval(2, Channel::A), "9364 DCLK (7.803 µs)");
    assert_eq!(interval(0, Channel::B), "4500.5 DCLK (3.750 µs)");
    assert_eq!(interval(0, Channel::A), EM_DASH);
    assert_eq!(interval(1, Channel::B), EM_DASH);
    assert_eq!(interval(3, Channel::A), EM_DASH);
    assert_eq!(imc.len(), 4);
    assert_eq!(imc[2].extra_int("controller_rank"), Some(2));
    assert_eq!(imc[2].extra_int("rank_channels"), Some(1));
    let code = |i: usize, ch| read_value(&imc[i], Some(ch), NOT_AVAILABLE);
    assert_eq!(code(2, Channel::A), read(0));
    assert_eq!(code(2, Channel::B), EM_DASH);
    assert_eq!(code(0, Channel::B), read(2));
    assert_eq!(code(3, Channel::A), EM_DASH);
    hardware.set_dword(BASE + MC_BIOS_DATA, ALL_ONES_DWORD);
    assert_eq!(cost(2, Channel::A), "— / 3.33 %");
    assert_eq!(history(0), [EM_DASH, EM_DASH, "3.33 %"]);
    assert_eq!(interval(2, Channel::A), "9364 DCLK");
    hardware.set_dword(BASE + DDR_THERMAL_CONTROL, 0);
    assert_eq!(cost(2, Channel::A), EM_DASH);
    assert_eq!(history(0), [EM_DASH; 3]);
    assert_eq!(interval(2, Channel::A), EM_DASH);
    assert_eq!(code(2, Channel::A), EM_DASH);
    assert_eq!(read(0), EM_DASH);
    assert_eq!(read(2), EM_DASH);
}

#[test]
fn rank_interval_tracks_temperature_and_trefi_without_assuming_a_clock() {
    let hw = FakeHardware::new()
        .with_dword(BASE + DDR_THERMAL_CONTROL, DDR4_TEMPERATURE_CONTROLLED_REFRESH)
        .with_dword(BASE + DDR4_MPR_RANK_TEMPERATURE, 0)
        .with_dword(BASE + REFRESH_TIMING, 9364)
        .install();
    let read = || rank_refresh_interval(BASE, BASE, 0, Some(MemoryClock::Smbios(2400)));
    assert_eq!(read().as_deref(), Some("9364 DCLK"));
    hw.set_dword(BASE + DDR4_MPR_RANK_TEMPERATURE, 2);
    assert_eq!(read().as_deref(), Some("4682 DCLK"));
    let clock = Qclk::from_status(18).map(MemoryClock::SystemAgent);
    hw.set_dword(BASE + SA_PERFORMANCE_STATUS, 18);
    assert_eq!(rank_refresh_cost(BASE, BASE, 0, clock).as_deref(), Some("256.30 kHz / —"));
    hw.set_dword(BASE + REFRESH_TIMING, 500 | (312 << 16));
    assert_eq!(rank_refresh_cost(BASE, BASE, 0, clock).as_deref(), Some("4800.00 kHz / —"));
    assert_eq!(rank_refresh_cost(BASE, BASE, 0, None), None);
    for invalid in [0, ALL_ONES_DWORD] {
        hw.set_dword(BASE + REFRESH_TIMING, invalid);
        assert_eq!(read(), None);
    }
}

#[test]
fn staged_mr_timing_deltas_keep_source_and_burst_distinct() {
    let hw = FakeHardware::new()
        .with_dword(BASE + PRECHARGE, (36 << 24) | (9 << 16))
        .with_dword(BASE + ODT_TIMING, (15 << 16) | (13 << 21))
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .install();
    let compare = |mr, word| {
        rank_command::timing_rows([Some(BASE), None], None, 2, None, mr, [Some(word), None])
            .iter().map(|row| {
                assert_eq!(read_value(row, Some(Channel::B), NOT_AVAILABLE), EM_DASH);
                read_value(row, Some(Channel::A), NOT_AVAILABLE)
            }).collect::<Vec<_>>()
    };
    assert_eq!(compare(0, 0x0930), ["15", "18", "9", "+0 DCLK", "+0 DCLK", "+0 DCLK"]);
    assert_eq!(compare(0, 0x0931)[5], "+0 DCLK");
    assert_eq!(compare(0, 0x0932)[5], "+2 DCLK");
    assert_eq!(compare(0, 0x0933).len(), 5);
    assert_eq!(compare(2, 0x08e0), ["14", "-1 DCLK", "+0 DCLK"]);
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 0x18e0);
    assert_eq!(compare(0, 0x0930).len(), 5);
    hw.set_dword(BASE + ODT_TIMING, ALL_ONES_DWORD);
    assert_eq!(compare(2, 0x08e0), ["14"]);
}

#[test]
fn mr_code_matches_keep_burst_assumptions_and_unavailable_channels_separate() {
    let hw = FakeHardware::new()
        .with_dword(BASE + PRECHARGE, (36 << 24) | (9 << 16))
        .with_dword(BASE + ODT_TIMING, (15 << 16) | (13 << 21))
        .with_dword(BASE + DDR4_MR2_SHADOW, 4 << 3)
        .with_dword(BASE + READ_TO_READ, 7)
        .with_dword(BASE + WRITE_TO_WRITE, 6)
        .install();
    let rows = mr_timing_matches([Some(BASE), None]);
    let estimates = ddr4_recovery_comparison_rows([Some(BASE), None], WriteBasis::Controller);
    let estimate = |i: usize| read_value(&estimates[i], Some(Channel::A), NOT_AVAILABLE);
    assert_eq!([estimate(3), estimate(4)], ["18", "20"]);
    assert_eq!(estimate(5), "+0 / +2 DCLK");
    assert_eq!(read_value(&estimates[3], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    let read = |channel| rows.each_ref().map(|row| read_value(row, Some(channel), NOT_AVAILABLE));
    assert_eq!(read(Channel::A), ["CL15 → 00110", "18 / 9 → 0100", "20 / 9 → no match", "6 → 010"]);
    assert!(read(Channel::B).iter().all(|s| s == EM_DASH));
    hw.set_dword(BASE + ODT_TIMING, (17 << 16) | (13 << 21));
    hw.set_dword(BASE + PRECHARGE, (38 << 24) | (11 << 16));
    hw.set_dword(BASE + READ_TO_READ, 10);
    hw.set_dword(BASE + WRITE_TO_WRITE, 9);
    assert_eq!(read(Channel::A), ["CL17 → 01101", "20 / 11 → no match", "22 / 11 → 0111", "9 → no match"]);
    assert_eq!(estimate(5), "-2 / +0 DCLK");
    hw.set_dword(BASE + ODT_TIMING, (29 << 16) | (13 << 21));
    hw.set_dword(BASE + PRECHARGE, (46 << 24) | (14 << 16));
    assert_eq!(read(Channel::A)[0], "CL29 → no match");
    assert_eq!(read(Channel::A)[1], "28 / 14 → 1001");
    for raw in [(4 << 3) | (1 << 12), ALL_ONES_DWORD, 1] {
        hw.set_dword(BASE + DDR4_MR2_SHADOW, raw);
        assert_eq!(read(Channel::A)[1..3], [EM_DASH, EM_DASH]);
        assert_eq!([estimate(3), estimate(4)], [EM_DASH, EM_DASH]);
        assert_eq!(estimate(5), EM_DASH);
    }
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 4 << 3);
    hw.set_dword(BASE + PRECHARGE, ALL_ONES_DWORD);
    hw.set_dword(BASE + READ_TO_READ, 0);
    hw.set_dword(BASE + ODT_TIMING, ALL_ONES_DWORD);
    assert!(read(Channel::A).iter().all(|s| s == EM_DASH));
}

#[test]
fn ddr4_controller_timings_keep_shared_delays_and_mr0_options_distinct() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + PRECHARGE, (36 << 24) | (9 << 16) | (35 << 8) | 15)
        .with_dword(BASE + ODT_TIMING, 13 << 21)
        .with_dword(BASE + DDR4_MR2_SHADOW, 4 << 3)
        .with_dword(BASE + CHANNEL_STRIDE + PRECHARGE, (39 << 24) | (11 << 16) | (36 << 8) | 17)
        .with_dword(BASE + CHANNEL_STRIDE + ODT_TIMING, 13 << 21)
        .with_dword(BASE + CHANNEL_STRIDE + DDR4_MR2_SHADOW, 3 << 3)
        .install();
    let rows = timing_rows([Some(BASE), Some(BASE + CHANNEL_STRIDE)], None, WriteBasis::Controller);
    let read = |name, channel| read_value(
        rows.iter().find(|row| row.name == name).unwrap(), Some(channel), NOT_AVAILABLE,
    );
    for (channel, expected) in [(Channel::A, "15"), (Channel::B, "17")] {
        assert_eq!(read("tRCD", channel), expected);
        assert_eq!(read("tRCDW", channel), expected);
        assert_eq!(read("tRP", channel), expected);
    }
    assert_eq!(read("Controller WR/RTP MR0 Encoding", Channel::A), "No MR0 code for 19 / 9");
    assert_eq!(read("Minimum Common MR0 WR/RTP Pair", Channel::A), "20 / 10 DCLK");
    assert_eq!(read("DRAM Minus Controller CWL", Channel::A), "1 DCLK");
    assert_eq!(read("Controller WR/RTP MR0 Encoding", Channel::B), "Code 7 (22 / 11)");
    assert_eq!(read("Minimum Common MR0 WR/RTP Pair", Channel::B), "22 / 11 DCLK");
    assert_eq!(read("DRAM Minus Controller CWL", Channel::B), "-1 DCLK");

    hardware.set_dword(BASE + CHANNEL_STRIDE + PRECHARGE, (45 << 24) | (14 << 16) | 17);
    assert_eq!(read("Controller WR/RTP MR0 Encoding", Channel::B), "Extended code 9 (28 / 14)");
    assert_eq!(read("Minimum Common MR0 WR/RTP Pair", Channel::B), "No common code meets both");
    hardware.set_dword(BASE + CHANNEL_STRIDE + DDR4_MR2_SHADOW, ALL_ONES_DWORD);
    assert_eq!(read("DRAM Minus Controller CWL", Channel::B), EM_DASH);
}

#[test]
fn decodes_turnaround_fields_and_derived_secondary_timings() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + PRECHARGE, 0x2409_230f)
        .with_dword(BASE + ACTIVATE, 0x0002_771a)
        .with_dword(BASE + POWER_DOWN, 0x2414_9d86)
        .with_dword(BASE + READ_TO_READ, 0x0706_0406)
        .with_dword(BASE + READ_TO_WRITE, 0x0b0a_0a0a)
        .with_dword(BASE + WRITE_TO_READ, 0x0606_171d)
        .with_dword(BASE + WRITE_TO_WRITE, 0x0707_0406)
        .with_dword(BASE + ODT_TIMING, 0x2daf_0010)
        .with_dword(BASE + CHANNEL_STRIDE + PRECHARGE, 10 << 24)
        .with_dword(BASE + CHANNEL_STRIDE + READ_TO_READ, 0x0506)
        .with_dword(BASE + CHANNEL_STRIDE + WRITE_TO_READ, 0xff7f_7f40)
        .with_dword(BASE + CHANNEL_STRIDE + WRITE_TO_WRITE, 0x0407)
        .with_dword(BASE + CHANNEL_STRIDE + ODT_TIMING, 13 << 21)
        .install();
    let rows = timing_rows([Some(BASE), Some(BASE + CHANNEL_STRIDE)], None, WriteBasis::Controller);
    let read = |name, channel| {
        read_value(rows.iter().find(|row| row.name == name).unwrap(), Some(channel), NOT_AVAILABLE)
    };
    for (name, expected) in [
        ("tRRD_S", "7"), ("tRRD_L", "7"), ("tFAW", "26"), ("tWR", "19"),
        ("tWTR_L", "10"), ("tWTR_S", "4"), ("tCKE", "6"), ("tXP", "8"),
        ("tRDRD_sg", "6"), ("tRDRD_dg", "4"), ("tRDRD_dr", "6"), ("tRDRD_dd", "7"),
        ("tRDWR_sg", "10"), ("tRDWR_dg", "10"), ("tRDWR_dr", "10"), ("tRDWR_dd", "11"),
        ("tWRRD_sg", "29"), ("tWRRD_dg", "23"), ("tWRRD_dr", "6"), ("tWRRD_dd", "6"),
        ("tWRWR_sg", "6"), ("tWRWR_dg", "4"), ("tWRWR_dr", "7"), ("tWRWR_dd", "7"),
    ] {
        assert_eq!(read(name, Channel::A), expected, "{name}");
    }
    assert_eq!(read("tWRRD_sg", Channel::B), "64");
    assert_eq!(read("tWRRD_dg", Channel::B), "63");
    assert_eq!(read("tWR", Channel::B), EM_DASH);
    assert_eq!(read("tRDPRE", Channel::A), "9");
    for channel in [Channel::A, Channel::B] {
        assert_eq!(read("tCCD_S", channel), "4");
        assert_eq!(read("tCCD_L", channel), "6");
    }
    hardware.set_dword(BASE + CHANNEL_STRIDE + WRITE_TO_WRITE, ALL_ONES_DWORD);
    assert_eq!(read("tCCD_L", Channel::B), EM_DASH);
}

#[test]
fn rtl_and_iol_follow_populated_ranks_in_physical_slots() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 0b1100)
        .with_dword(BASE + CHANNEL_STRIDE + RANK_OCCUPANCY, 0b0111)
        .with_dword(BASE + DIMM_DECODE[0], (1 << 10) | 8)
        .with_dword(BASE + DIMM_DECODE[1], (4 << 16) | (1 << 10) | 8)
        .with_dword(BASE + INTRA_CHANNEL[0], 1)
        .with_dword(BASE + INTRA_CHANNEL[1], 0)
        .with_dword(BASE + ROUND_TRIP_LATENCY, 0xb633_a23f)
        .with_dword(BASE + CHANNEL_STRIDE + ROUND_TRIP_LATENCY, 0x4142_37b6)
        .with_dword(BASE + IO_LATENCY, 0x0a15_87df)
        .with_dword(BASE + CHANNEL_STRIDE + IO_LATENCY, 0x0b15_c569)
        .with_dword(BASE + WRITE_ADDITIONAL_DELAY, (1 << 31) | 0b10_01_11_00)
        .with_dword(BASE + CHANNEL_STRIDE + WRITE_ADDITIONAL_DELAY, 0b11_01_10_00)
        .install();
    let channels = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
    let rows = latency_rows(channels, populated_slot_ranks(BASE, channels));
    for (id, mask) in [2, 2, 3, 1].into_iter().enumerate() {
        let scoped: Vec<_> = rows.iter().filter(|row| row.extra_int("controller_rank") == Some(id as i64)).collect();
        // Three raw fields and the paired RTL/IOL row, plus a dual-channel difference.
        assert_eq!(scoped.len(), 4 + usize::from(mask == 3));
        assert!(scoped.iter().all(|row| row.extra_int("rank_channels") == Some(mask)));
    }
    let read = |name, channel| {
        read_value(rows.iter().find(|row| row.name == name).unwrap(), Some(channel), NOT_AVAILABLE)
    };
    assert_eq!(read("RTL DIMM 0", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("RTL DIMM 0 Rank 1", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("RTL DIMM 1", Channel::A), "51");
    assert_eq!(read("RTL DIMM 1 Rank 1", Channel::A), "54");
    assert_eq!(read("RTL DIMM 0", Channel::B), "54");
    assert_eq!(read("RTL DIMM 0 Rank 1", Channel::B), "55");
    assert_eq!(read("RTL DIMM 1", Channel::B), "66");
    assert_eq!(read("RTL DIMM 1 Rank 1", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("MC0 R2 RTL / IOL", Channel::A), "51 / 7");
    assert_eq!(read("MC0 R2 RTL / IOL", Channel::B), "66 / 5");
    assert_eq!(read("MC0 R3 RTL / IOL", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("MC0 R0 RTL / IOL", Channel::A), NOT_AVAILABLE);
    let diff = rows.iter().find(|row| row.name == "MC0 R2 RTL / IOL Difference").unwrap();
    assert_eq!(read_value(diff, None, NOT_AVAILABLE), "+15 / -2");
    assert_eq!(rows.iter().filter(|row| row.name.ends_with("Difference")).count(), 1);
    assert_eq!(read("IOL DIMM 0", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("IOL DIMM 0 Rank 1", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("IOL DIMM 1", Channel::A), "7");
    assert_eq!(read("IOL DIMM 1 Rank 1", Channel::A), "8");
    assert_eq!(read("IOL DIMM 0", Channel::B), "9");
    assert_eq!(read("IOL DIMM 0 Rank 1", Channel::B), "6");
    assert_eq!(read("IOL DIMM 1", Channel::B), "5");
    assert_eq!(read("IOL DIMM 1 Rank 1", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("IOL Offset", Channel::B), "21");
    assert_eq!(read("RFR Delay", Channel::A), "10");
    assert_eq!(read("WR Add Delay DIMM 0 Rank 0", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("WR Add Delay DIMM 1 Rank 0", Channel::A), "1");
    assert_eq!(read("WR Add Delay DIMM 1 Rank 1", Channel::A), "2");
    assert_eq!(read("WR Add Delay DIMM 0 Rank 0", Channel::B), "0");
    assert_eq!(read("WR Add Delay DIMM 0 Rank 1", Channel::B), "2");
    assert_eq!(read("WR Add Delay DIMM 1 Rank 0", Channel::B), "1");
    assert_eq!(read("WR Add Delay DIMM 1 Rank 1", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("Dec WRD", Channel::A), "Enabled");
    assert_eq!(read("Dec WRD", Channel::B), "Disabled");
    assert!(!rows.iter().any(|r| r.name.starts_with("Write Delay Adjustment")));
    hardware.set_dword(BASE + RANK_OCCUPANCY, 0b0100);
    let masks = latency_masks(channels, [[0, 2], [2, 1]]);
    assert_eq!(masks, [0, 7]);
    let partial = trained_rank_latencies(channels, masks);
    assert_eq!(partial.len(), 3);
    assert!(partial.iter().all(|r| r.extra_int("rank_channels") == Some(2)));
    let raw = latency_rows(channels, [[0, 2], [2, 1]]);
    assert_eq!(raw.iter().find(|r| r.name == "RTL DIMM 1").unwrap().extra_int("rtl_channels"), Some(2));
    assert!(partial.iter().all(|row| read_value(row, Some(Channel::A), NOT_AVAILABLE) == NOT_AVAILABLE));
    hardware.set_dword(BASE + CHANNEL_STRIDE + IO_LATENCY, ALL_ONES_DWORD);
    assert!(trained_rank_latencies(channels, masks).is_empty());
}

#[test]
fn scheduler_wiring_bits_follow_the_socket_not_the_decoder_order() {
    let largest_dimm = (1 << 10) | 8;
    let smaller_dimm = (1 << 8) | 4;
    let raw = largest_dimm | (smaller_dimm << 16);
    let scheduler = (1 << 11) | (1 << 9);
    let configurations = dimm_configurations(raw, Some((1, scheduler))).unwrap();
    assert_eq!(configurations[0].slot, Some(1));
    assert_eq!(configurations[1].slot, Some(0));
    assert_eq!(configurations[0].geometry.device_width, 8);
    assert_eq!(configurations[0].geometry.package_ranks, 2);
    assert_eq!(configurations[0].scheduler_x8, Some(true));
    assert_eq!(configurations[0].rank1_mirrored, Some(true));
    assert_eq!(configurations[1].geometry.device_width, 16);
    assert_eq!(configurations[1].scheduler_x8, Some(false));
    assert_eq!(configurations[1].rank1_mirrored, Some(false));

    let missing_scheduler = dimm_configurations(largest_dimm, None).unwrap();
    assert_eq!(missing_scheduler.len(), 1);
    assert_eq!(missing_scheduler[0].slot, None);
    assert_eq!(missing_scheduler[0].geometry, configurations[0].geometry);
    assert_eq!(missing_scheduler[0].scheduler_x8, None);
    assert_eq!(missing_scheduler[0].rank1_mirrored, None);
}

#[test]
fn reads_training_and_swapped_socket_geometry_per_channel() {
    let larger_dimm = (1 << 10) | (1 << 8) | 8;
    let smaller_dimm = 4 << 16;
    let _hardware = FakeHardware::new()
        .with_dword(BASE + DIMM_DECODE[0], larger_dimm | smaller_dimm)
        .with_dword(BASE + DIMM_DECODE[1], 4)
        .with_dword(BASE + INTRA_CHANNEL[0], (1 << 4) | 1)
        .with_dword(BASE + INTRA_CHANNEL[1], (5 << 28) | (1 << 24))
        .with_dword(BASE + RANK_OCCUPANCY, 0b1101)
        .with_dword(BASE + CHANNEL_STRIDE + RANK_OCCUPANCY, 1)
        .with_dword(BASE + SCHEDULER, (1 << 28) | (1 << 27) | (1 << 10) | (1 << 9))
        .with_dword(BASE + CHANNEL_STRIDE + SCHEDULER, (6 << 20) | (1 << 18) | (1 << 16) | (1 << 10) | (5 << 4) | (3 << 2))
        .with_dword(BASE + ODT_TIMING, (2 << 12) | (3 << 8) | (1 << 4) | 2)
        .with_dword(BASE + CHANNEL_STRIDE + ODT_TIMING, 0)
        .install();
    let bases = channel_bases(BASE, read_dword);
    let mut rows = controller_rows(BASE, bases);
    rows.extend(training_rows(bases));
    rows.extend(dimm_scheduler_rows(bases, populated_slot_ranks(BASE, bases)));
    rows.extend(topology_rows(BASE, bases, MemoryLayout { capacity: [12, 4], populated_slots: 3 }));
    let read = |name, channel| {
        read_value(rows.iter().find(|row| row.name == name).unwrap(), Some(channel), NOT_AVAILABLE)
    };
    assert_eq!(read("Controller DIMM 0", Channel::A), "4 GB, 1R ×8");
    assert_eq!(read("Controller DIMM 1", Channel::A), "8 GB, 2R ×16");
    assert_eq!(read("Controller DIMM 1", Channel::B), "Empty");
    assert_eq!(read("DIMMs per Channel", Channel::A), "2");
    assert_eq!(read("DIMMs per Channel", Channel::B), "1");
    assert_eq!(read("DIMM L / S Mapping", Channel::A), "DIMM 1 / DIMM 0");
    assert_eq!(read("DIMM L / S Mapping", Channel::B), "DIMM 0 / —");
    assert_eq!(read("Trained Ranks per Channel", Channel::A), "3");
    assert_eq!(read("Rank Interleave Eligibility", Channel::A), "Enabled, multiple ranks");
    assert_eq!(read("Rank Interleave Eligibility", Channel::B), "Single rank");
    assert_eq!(read("DIMM 0 ×8 Devices", Channel::A), "Yes");
    assert_eq!(read("DIMM 0 ×8 Devices", Channel::B), "Yes");
    assert_eq!(read("DIMM 1 ×8 Devices", Channel::A), "No");
    assert_eq!(read("DIMM 1 ×8 Devices", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("Rank Interleave", Channel::A), "Enabled");
    assert_eq!(read("Rank Interleave", Channel::B), "Disabled");
    assert_eq!(read("High-order Rank Interleave", Channel::B), "Enabled");
    assert_eq!(read("High-order Interleave Address", Channel::A), "Inactive");
    assert_eq!(read("High-order Interleave Address", Channel::B), "Bit 25");
    assert_eq!(read("ODT Matrix", Channel::A), "Enabled");
    assert_eq!(read("Probeless Write Data Path", Channel::A), "Low-frequency");
    assert_eq!(read("Probeless Write Data Path", Channel::B), "High-frequency");
    assert_eq!(read("DIMM 1 Address Mirroring", Channel::A), "Enabled");
    assert_eq!(read("DIMM 1 Address Mirroring", Channel::B), NOT_AVAILABLE);
    assert!(dimm_scheduler_rows(bases, [[0; 2]; 2]).next().is_none());
    assert_eq!(read("N:1 Bubble Interval", Channel::A), "Inactive");
    assert_eq!(read("N:1 Bubble Interval", Channel::B), "5");
    assert_eq!(read("N:1 Reset Commands", Channel::A), "Inactive");
    assert_eq!(read("N:1 Reset Commands", Channel::B), "WR, ACT");
    assert_eq!(read("N:1 Reset Delay", Channel::A), "Inactive");
    assert_eq!(read("N:1 Reset Delay", Channel::B), "6 DCLK");
    assert_eq!(read("ODT Read Delay", Channel::A), "1");
    assert_eq!(read("ODT Write Delay", Channel::A), "2");
    assert_eq!(read("ODT Read Duration", Channel::A), "8");
    assert_eq!(read("ODT Write Duration", Channel::A), "9");
    assert_eq!(read("ODT Read Duration", Channel::B), "6");
}

#[test]
fn dq_routing_preserves_bit_order_and_rejects_invalid_maps() {
    let routes = dq_routes([0x3121_0546, 0x6421_0210]).unwrap();
    assert_eq!(routes[0], DqRoute { lane: 1, bits: [6, 4, 5] });
    assert_eq!(routes[1], DqRoute { lane: 3, bits: [0, 1, 2] });
    let mut rx = [[BitTraining::Unavailable; DDR4_DATA_BYTES]; 2];
    let mut tx = rx;
    let vref = rx;
    rx[0][1] = BitTraining::Disabled;
    tx[0][1] = BitTraining::Codes(0x9b97_aa76);
    let pins = routed_pin_rows([Some(routes), None], 2, &rx, &tx, &vref);
    assert_eq!(pins.len(), 3);
    assert_eq!(pins[0].name, "DQ0 DIMM 1 Rank 0");
    assert_eq!(pins[0].extra_int("rank_channels"), Some(1));
    assert_eq!(read_value(&pins[0], Some(Channel::A), NOT_AVAILABLE), "B1.DQ6 · Off B —");
    assert_eq!(read_value(&pins[1], Some(Channel::A), NOT_AVAILABLE), "B1.DQ4 · Off 7 —");
    assert_eq!(read_value(&pins[2], Some(Channel::A), NOT_AVAILABLE), "B1.DQ5 · Off 9 —");
    assert_eq!(read_value(&pins[0], Some(Channel::B), NOT_AVAILABLE), NOT_AVAILABLE);
    for invalid in [0, u32::MAX, 0x2021_0211, 0x2421_0210, 0x2021_0218] {
        assert!(dq_routes([invalid, 0x6421_0210]).is_none());
    }
}

#[test]
fn preamble_references_distinguish_second_set_and_unknown_clocks() {
    for (grade, first, second) in [(1600, 9, 11), (1867, 10, 12), (2133, 11, 14)] {
        assert_eq!(write_preamble_options(grade, first), Some("1 tCK"));
        assert_eq!(write_preamble_options(grade, second), Some("1 tCK"));
    }
    for (grade, first) in [(2400, 12), (2666, 14), (2667, 14), (2933, 16), (3200, 16)] {
        assert_eq!(write_preamble_options(grade, first), Some("1 tCK"));
        assert_eq!(write_preamble_options(grade, first + 2), Some("2 tCK"));
        assert_eq!(write_preamble_options(grade, first + 4), Some("1 or 2 tCK"));
    }
    assert_eq!(write_preamble_options(2400, 9), Some("Outside CWL table"));
    assert_eq!(write_preamble_options(2500, 14), None);
    let bases = [Some(BASE), None];
    assert!(preamble_rows(bases, None).is_empty());
    assert!(preamble_rows(bases, Some(MemoryClock::Smbios(2400))).is_empty());
    assert!(preamble_rows(bases, Some(MemoryClock::Mrc(13))).is_empty());
    let hw = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, 0x2daf_0010)
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .install();
    let rows = preamble_rows(bases, Some(MemoryClock::Mrc(9)));
    let read = |i: usize| read_value(&rows[i], Some(Channel::A), NOT_AVAILABLE);
    assert_eq!(rows.len(), 7);
    assert_eq!([0, 1, 2, 3, 4, 5, 6].map(read), [
        "2 tCK", "11 DCLK", "11–16 DCLK", "11–18 DCLK", "12 DCLK", "17 DCLK", "19 DCLK",
    ]);
    assert!(rows.iter().all(|row| read_value(row, Some(Channel::B), NOT_AVAILABLE) == EM_DASH));
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 0x18e0);
    assert_eq!([1, 2, 3].map(read), [EM_DASH, "11–19 DCLK", "11–19 DCLK"]);
    hw.set_dword(BASE + DDR4_MR2_SHADOW, 4 << 3);
    assert_eq!(read(2), "Disabled");
    hw.set_dword(BASE + DDR4_MR2_SHADOW, ALL_ONES_DWORD);
    assert_eq!([0, 1, 2, 3].map(read), [EM_DASH; 4]);
    assert_eq!(read(4), "12 DCLK");
}

#[test]
fn controller_odtl_uses_controller_cwl_and_requires_known_crc_for_writes() {
    let b = BASE + CHANNEL_STRIDE;
    let hardware = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, 0x2daf_0010)
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .with_dword(b + ODT_TIMING, (17 << 16) | (14 << 21))
        .with_dword(b + DDR4_MR2_SHADOW, 0x18e0)
        .install();
    let rows = controller_odtl_rows([Some(BASE), Some(b)]);
    let read = |channel| rows.each_ref().map(|row| read_value(row, Some(channel), NOT_AVAILABLE));
    assert_eq!(read(Channel::A), ["11", "11", "11", "11", "19", "13"]);
    assert_eq!(read(Channel::B), [EM_DASH, EM_DASH, EM_DASH, EM_DASH, "21", "15"]);
    hardware.set_dword(b + DDR4_MR2_SHADOW, 0x08e0);
    assert_eq!(read(Channel::B), ["12", "12", "12", "12", "21", "15"]);
    hardware.set_dword(BASE + DDR4_MR2_SHADOW, ALL_ONES_DWORD);
    assert_eq!(read(Channel::A), [EM_DASH, EM_DASH, EM_DASH, EM_DASH, "19", "13"]);
    hardware.set_dword(b + ODT_TIMING, ALL_ONES_DWORD);
    assert_eq!(read(Channel::B), [EM_DASH; 6]);
}

#[test]
fn odt_training_distinguishes_controller_pulses_from_nominal_device_latency() {
    let a = 0x2daf_0010;
    let b = (17 << 16) | (14 << 21) | (1 << 15) | (3 << 12) | (2 << 8) | (4 << 4) | 1;
    let hardware = FakeHardware::new()
        .with_dword(BASE + ODT_TIMING, a)
        .with_dword(BASE + CHANNEL_STRIDE + ODT_TIMING, b)
        .with_dword(BASE + DDR4_MR2_SHADOW, 0x08e0)
        .with_dword(BASE + CHANNEL_STRIDE + DDR4_MR2_SHADOW, 0xc000 | 0x1000 | (2 << 9) | (1 << 6) | (5 << 3))
        .install();
    let bases = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
    let rows = odt_latency_rows(bases);
    let read = |channel| rows.each_ref().map(|row| read_value(row, Some(channel), NOT_AVAILABLE));
    assert_eq!(read(Channel::A), [
        "1–7 DCLK", "0–6 DCLK", "12 DCLK", "13 DCLK", "17 DCLK", "19 DCLK",
        "12–16 DCLK", "12–18 DCLK",
    ]);
    assert_eq!(read(Channel::B), [
        "4–11 DCLK", "3–11 DCLK + early ODT", EM_DASH, "15 DCLK", "19 DCLK", "21 DCLK",
        "14–21 DCLK", "14–21 DCLK",
    ]);

    let shadow_rows = mr2_training_rows(bases);
    let shadow = |channel| shadow_rows.each_ref().map(|row| read_value(row, Some(channel), NOT_AVAILABLE));
    assert_eq!(shadow(Channel::A), ["0x08E0", "14", "80 RZQ/3", "Auto Self Refresh", "Disabled", "00 1000 1110 0000"]);
    assert_eq!(shadow(Channel::B), ["0x1468", "16", "240 RZQ", "Manual (Reduced)", "Enabled", "01 0100 0110 1000"]);
    let timings = timing_rows(bases, None, WriteBasis::Controller);
    let controller_cwl = timings.iter().position(|row| row.name == "tCWL").unwrap();
    let dram_cwl = &timings[controller_cwl + 1];
    assert_eq!(dram_cwl.name, "tCWL (DRAM)");
    let read_cwl = |channel| read_value(dram_cwl, Some(channel), NOT_AVAILABLE);
    assert_eq!(read_cwl(Channel::A), "14");
    assert_eq!(read_cwl(Channel::B), "16");

    hardware.set_dword(BASE + DDR4_MR2_SHADOW, 3 << 3);
    assert_eq!(read(Channel::A)[2], "10 DCLK");
    assert_eq!(&read(Channel::A)[6..], ["Disabled", "Disabled"]);
    hardware.set_dword(BASE + DDR4_MR2_SHADOW, (5 << 9) | (3 << 3));
    assert_eq!(&read(Channel::A)[6..], [EM_DASH; 2]);
    hardware.set_dword(BASE + DDR4_MR2_SHADOW, (3 << 9) | (7 << 3));
    assert_eq!(&read(Channel::A)[6..], ["18–22 DCLK", "18–24 DCLK"]);
    hardware.set_dword(BASE + DDR4_MR2_SHADOW, 0);
    assert_eq!(shadow(Channel::A), ["0x0000", "9", "0 RZQ OFF", "Manual (Normal)", "Disabled", "00 0000 0000 0000"]);
    assert_eq!(read_cwl(Channel::A), "9");
    hardware.set_dword(BASE + DDR4_MR2_SHADOW, 1 << 13);
    assert_eq!(shadow(Channel::A), [EM_DASH; 6]);
    assert_eq!(read_cwl(Channel::A), EM_DASH);
    assert_eq!(read(Channel::A)[2], EM_DASH);
    hardware.set_dword(BASE + ODT_TIMING, 0);
    hardware.set_dword(BASE + CHANNEL_STRIDE + ODT_TIMING, ALL_ONES_DWORD);
    assert_eq!(read(Channel::A), [EM_DASH; 8]);
    assert_eq!(read(Channel::B), [EM_DASH; 8]);
}

#[test]
fn odt_pin_routing_ignores_empty_targets_and_unverified_channels() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + SCHEDULER, 1 << 27)
        .with_dword(BASE + RANK_OCCUPANCY, 7)
        .with_dword(BASE + ODT_PIN_MATRIX, 0xf431_f043)
        .with_dword(b + SCHEDULER, 0)
        .with_dword(b + RANK_OCCUPANCY, 4)
        .install();
    let build = || odt_pin_routes([Some(BASE), Some(b)], [[2, 1], [0, 1]]);
    let rows = build();
    let read = |i: usize, ch| read_value(&rows[i], Some(ch), NOT_AVAILABLE);
    assert_eq!(read(0, Channel::A), "RD R0 / WR R0, R1");
    assert_eq!(read(1, Channel::A), "RD R0 / WR R1");
    assert_eq!(read(2, Channel::A), "RD R1 / WR R2");
    assert_eq!(read(3, Channel::A), "RD none / WR none");
    assert_eq!(read(2, Channel::B), "Controller default");
    hw.set_dword(b + RANK_OCCUPANCY, 5);
    assert_eq!(read_value(&build()[0], Some(Channel::B), NOT_AVAILABLE), EM_DASH);
    hw.set_dword(BASE + ODT_PIN_MATRIX, ALL_ONES_DWORD);
    assert!(build().is_empty());
    hw.set_dword(BASE + SCHEDULER, 0);
    assert!(build().is_empty());
}

#[test]
fn odt_matrix_decodes_pin_masks_for_populated_target_ranks() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + SCHEDULER, 1 << 27)
        .with_dword(BASE + ODT_PIN_MATRIX, 0x0431_0042)
        .with_dword(BASE + ODT_TIMING, (13 << 21) | (15 << 16) | (1 << 15) | (2 << 12) | (2 << 8) | (3 << 4) | 1)
        .with_dword(BASE + READ_TO_READ, 0x0807_0904)
        .with_dword(BASE + READ_TO_WRITE, 0x0607_0509)
        .with_dword(BASE + CHANNEL_STRIDE + SCHEDULER, 0)
        .with_dword(BASE + CHANNEL_STRIDE + ODT_PIN_MATRIX, 0)
        .install();
    let channels = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
    let ranks = [[2, 1], [0, 1]];
    let mut rows = odt_matrix_rows(channels, ranks);
    assert_eq!(rows.len(), 6);
    rows.extend(odt_read_check_rows(channels, ranks));
    let read = |name: &str, channel| {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        read_value(row, Some(channel), NOT_AVAILABLE)
    };
    assert_eq!(read("ODT Matrix DIMM 0 Rank 0", Channel::A), "Read 1 / Write 0");
    assert_eq!(read("ODT Matrix DIMM 0 Rank 1", Channel::A), "Read 2 / Write 0, 1");
    assert_eq!(read("ODT Matrix DIMM 1 Rank 0", Channel::A), "Read none / Write 2");
    assert_eq!(read("ODT Matrix DIMM 0 Rank 0", Channel::B), EM_DASH);
    assert_eq!(read("ODT Matrix DIMM 1 Rank 0", Channel::B), "Controller default");
    assert_eq!(read("ODT Window DIMM 0 Rank 0", Channel::A), "RD 3–10 / WR 2–10 (early −1) DCLK");
    assert_eq!(read("ODT Window DIMM 1 Rank 0", Channel::A), "RD none / WR 2–10 (early −1) DCLK");
    assert_eq!(read("ODT Window DIMM 0 Rank 0", Channel::B), EM_DASH);
    assert_eq!(read("ODT Window DIMM 1 Rank 0", Channel::B), "Controller default");
    assert_eq!(read("Read ODT Turnaround Check", Channel::A), "4 / 3 DCLK (Meets)");
    assert_eq!(read("Read ODT CAS Latency Check", Channel::A), "10 / 15 DCLK (Below)");
    assert_eq!(read("Read ODT CAS Latency Check", Channel::B), "Controller default");

    hardware.set_dword(BASE + ODT_PIN_MATRIX, 0x0000_1000);
    assert_eq!(read("ODT Window DIMM 0 Rank 0", Channel::A), "RD none / WR none");
    assert_eq!(read("Read ODT Turnaround Check", Channel::A), "Inactive (no read pins)");
    assert_eq!(read("Read ODT CAS Latency Check", Channel::A), "Inactive (no read pins)");
    hardware.set_dword(BASE + ODT_PIN_MATRIX, ALL_ONES_DWORD);
    assert_eq!(read("ODT Matrix DIMM 1 Rank 0", Channel::A), EM_DASH);
    assert_eq!(read("Read ODT Turnaround Check", Channel::A), EM_DASH);
}

#[test]
fn refresh_settings_use_the_documented_units_and_ignore_inactive_idle_time() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + REFRESH_POLICY, (81 << 25) | (9 << 12) | (8 << 8) | 15)
        .with_dword(BASE + SELF_REFRESH_CONFIG, (1 << 16) | 512)
        .install();
    let rows = controller_rows(BASE, [Some(BASE), None]);
    let read = |name| {
        read_value(rows.iter().find(|row| row.name == name).unwrap(), Some(Channel::A), NOT_AVAILABLE)
    };
    assert_eq!(read("Opportunistic Refresh Idle"), "15 DCLK");
    assert_eq!(read("High-priority Refresh Threshold"), "8 × tREFI");
    assert_eq!(read("Panic Refresh Threshold"), "9 × tREFI");
    assert_eq!(read("Maximum Refresh Interval"), "82944 DCLK");
    assert_eq!(read("Self-refresh"), "Enabled");
    assert_eq!(read("Self-refresh Idle Timer"), "512 cycles");
    hardware.set_dword(BASE + SELF_REFRESH_CONFIG, 512);
    assert_eq!(read("Self-refresh"), "Disabled");
    assert_eq!(read("Self-refresh Idle Timer"), "Inactive");
    hardware.set_dword(BASE + SELF_REFRESH_CONFIG, ALL_ONES_DWORD);
    assert_eq!(read("Self-refresh"), EM_DASH);
    assert_eq!(read("Self-refresh Idle Timer"), EM_DASH);
}

#[test]
fn self_refresh_status_reads_the_live_acknowledgement() {
    let register = BASE + KABY_LAKE_SELF_REFRESH_STATUS;
    let hardware = FakeHardware::new().with_dword(register, 1 << 4).install();
    let row = self_refresh_status_row(BASE).unwrap();
    assert!(row.live);
    assert_eq!(row.tab, sensors::SENSOR_TAB);
    assert_eq!(read_value(&row, None, EM_DASH), "Inactive");
    hardware.set_dword(register, (1 << 8) | (1 << 4));
    hardware.clear_log();
    assert_eq!(read_value(&row, None, EM_DASH), "Active");
    assert_eq!(hardware.phys_reads(), vec![register]);
    hardware.set_dword(register, ALL_ONES_DWORD);
    assert_eq!(read_value(&row, None, EM_DASH), EM_DASH);
    assert!(self_refresh_status_row(BASE).is_none());
}

#[test]
fn global_init_bits_separate_refresh_from_training_completion() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + CONTROLLER_INIT_STATE, 0x0040_01ab)
        .install();
    let rows = controller_rows(BASE, [Some(BASE), None]);
    let read = |name| read_value(rows.iter().find(|row| row.name == name).unwrap(), None, NOT_AVAILABLE);
    assert_eq!(read("DRAM Refresh Engine"), "Enabled");
    assert_eq!(read("DRAM Clock Output"), "Enabled");
    assert_eq!(read("MRC Initialization"), "Complete");
    hardware.set_dword(BASE + CONTROLLER_INIT_STATE, 1 << 7);
    assert_eq!(read("DRAM Refresh Engine"), "Disabled");
    assert_eq!(read("DRAM Clock Output"), "Disabled");
    assert_eq!(read("MRC Initialization"), "Awaiting acknowledgment");
    hardware.set_dword(BASE + CONTROLLER_INIT_STATE, 0);
    assert_eq!(read("MRC Initialization"), "In progress");
}

#[test]
fn firmware_handoff_keeps_setup_enumeration_and_gating_separate() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + BIOS_RESET_COMPLETION, 3)
        .with_dword(BASE + MRC_REVISION, 0x0108_0002)
        .install();
    let rows = firmware_handoff_rows(BASE);
    let values = || rows.each_ref().map(|row| read_value(row, None, NOT_AVAILABLE));
    assert_eq!(values(), ["Complete", "Complete", "Disabled", "1.8.0.2"]);
    hardware.set_dword(BASE + BIOS_RESET_COMPLETION, 1 << 3);
    assert_eq!(values(), ["Pending", "In progress", "Enabled", "1.8.0.2"]);
    hardware.set_dword(BASE + BIOS_RESET_COMPLETION, ALL_ONES_DWORD);
    hardware.set_dword(BASE + MRC_REVISION, 0);
    assert_eq!(values(), [NOT_AVAILABLE, NOT_AVAILABLE, NOT_AVAILABLE, EM_DASH]);
}

#[test]
fn topology_omits_unverified_ranks_and_tracks_flex_capacity() {
    let hw = FakeHardware::new()
        .with_dword(BASE + DIMM_DECODE[1], 8)
        .with_dword(BASE + INTRA_CHANNEL[1], 1)
        .with_dword(BASE + CHANNEL_STRIDE + RANK_OCCUPANCY, 1)
        .install();
    let read = |capacity| topology_rows(BASE, [None, Some(BASE + CHANNEL_STRIDE)],
        MemoryLayout { capacity, populated_slots: 2 }).into_iter()
        .map(|row| (row.name.clone(), read_value(&row, row.is_dual().then_some(Channel::B), NOT_AVAILABLE)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let flex = read([4, 8]);
    assert_eq!(flex["Dual-channel Share of DRAM"], "66.7 %");
    assert_eq!(flex["Single-channel Region"], "ChB · 4 GB");
    assert!(!flex.contains_key("Rank Interleave Eligibility"));
    hw.set_dword(BASE + CHANNEL_STRIDE + RANK_OCCUPANCY, 4);
    assert_eq!(read([0, 8])["Trained Ranks per Channel"], "1");
    assert_eq!(read([0, 8])["Dual-channel Share of DRAM"], "0.0 %");
    assert!(!read([8, 8]).contains_key("Single-channel Region"));
    hw.set_dword(BASE + DIMM_DECODE[1], ALL_ONES_DWORD);
    assert!(!read([4, 8]).contains_key("Trained Ranks per Channel"));
}

#[test]
fn channel_interleave_uses_hash_granularity_only_when_active() {
    let hardware = FakeHardware::new().with_dword(BASE + CHANNEL_HASH, 0x120c_3200).install();
    let values = |capacity| {
        channel_interleave_rows(BASE, MemoryLayout { capacity, populated_slots: 2 })
            .map(|row| read_value(&row, None, NOT_AVAILABLE))
    };
    assert_eq!(values([4, 4]), ["Enabled", "256 B", "0x30C8", "A8", "A8 ⊕ A9 ⊕ A12 ⊕ A13 ⊕ A18 ⊕ A19"]);
    assert_eq!(values([4, 8]), values([4, 4]));
    assert_eq!(values([4, 0]), ["Inactive"; 5]);
    hardware.set_dword(BASE + CHANNEL_HASH, 0x1200_0100);
    assert_eq!(values([4, 4])[4], "A8");
    hardware.set_dword(BASE + CHANNEL_HASH, 0x020c_3200);
    assert_eq!(values([4, 4]), ["Disabled", "64 B", "Inactive", "A6", "Inactive"]);
    hardware.set_dword(BASE + CHANNEL_HASH, ALL_ONES_DWORD);
    assert_eq!(values([4, 4]), [EM_DASH; 5]);
}

#[test]
fn refresh_stagger_decodes_legacy_fields_and_hides_inactive_values() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + REFRESH_STAGGER, 0x4000)
        .with_dword(BASE + CHANNEL_STRIDE + REFRESH_STAGGER, (1 << 13) | (1 << 12) | (1 << 11) | 327)
        .install();
    let rows = refresh_stagger_rows([Some(BASE), Some(BASE + CHANNEL_STRIDE)]);
    let read = |name, channel| {
        read_value(rows.iter().find(|row| row.name == name).unwrap(), Some(channel), NOT_AVAILABLE)
    };
    assert_eq!(read("Refresh Stagger", Channel::A), "Disabled");
    assert_eq!(read("Refresh Stagger Interval", Channel::A), "Inactive");
    assert_eq!(read("Refresh Stagger Mode", Channel::A), "Inactive");
    assert_eq!(read("Stolen Refresh", Channel::A), "Enabled");
    assert_eq!(read("Refresh Type on BA Pins", Channel::A), "Enabled");
    assert_eq!(read("Refresh Stagger", Channel::B), "Enabled");
    assert_eq!(read("Refresh Stagger Interval", Channel::B), "327 DCLK");
    assert_eq!(read("Refresh Stagger Mode", Channel::B), "Per Channel");
    assert_eq!(read("Stolen Refresh", Channel::B), "Disabled");
    assert_eq!(read("Refresh Type on BA Pins", Channel::B), "Disabled");
    hardware.set_dword(BASE + REFRESH_STAGGER, (1 << 11) | 0x7ff);
    assert_eq!(read("Refresh Stagger Mode", Channel::A), "Per DIMM");
    assert_eq!(read("Refresh Stagger Interval", Channel::A), "2047 DCLK");
    hardware.set_dword(BASE + CHANNEL_STRIDE + REFRESH_STAGGER, ALL_ONES_DWORD);
    assert_eq!(read("Refresh Stagger", Channel::B), NOT_AVAILABLE);
}

#[test]
fn deskew_requires_valid_controls_but_vref_is_independent() {
    let trained = Some(1);
    let delay = DDR_IO_RX_DESKEW_DISABLED;
    let word = Some(0x1234_567f);
    assert_eq!(BitTraining::from_lane(trained, None, delay, word).span(), None);
    assert_eq!(BitTraining::from_lane(None, Some(0), delay, word).span(), None);
    assert_eq!(BitTraining::from_lane(trained, Some(delay), delay, None).span().as_deref(), Some("Off"));
    assert_eq!(BitTraining::from_lane(trained, None, 0, word).span().as_deref(), Some("14"));
    assert_eq!(BitTraining::from_lane(trained, Some(0), delay, Some(0)).span().as_deref(), Some("0"));
}

#[test]
fn receive_reference_requires_ddr4_vddq_and_valid_shared_codes() {
    let mut controls = [[None; 8]; 2];
    controls[0] = [Some(0x0830_0000), Some(0x0030_0000), Some(0x0050_0000), Some(0x0070_0000),
        Some(0x0020_0000), None, Some(0x0030_0000), Some(0x0030_0000)];
    let mut codes = [[None; 8]; 2];
    codes[0] = [Some(1), Some(-2), Some(0), Some(0), Some(1), Some(0), None, Some(0)];
    let build = |source: u32, mv| z270e_rx_reference_rows(0x0082_0000 | source, &controls, codes, mv);
    let rows = build(1, Some(1200));
    let read = |name| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(Channel::A), NOT_AVAILABLE);
    assert_eq!(read("Clock Buffer Code Delta"), "+1 -1 -1 -1 -1 — -1 -1");
    assert_eq!(read("ODT Reference vs Shared"), "OK OK Diff Diff OK — OK OK");
    assert_eq!(read("Rx Vref Est. (% VDDQ)"), "75.52 73.96 — — — — — 75.00");
    assert_eq!(read("Rx Vref Est. (mV)"), "906.25 887.50 — — — — — 900.00");
    for source in [0, 2, 3] {
        assert!(build(source, Some(1200)).iter().all(|r| !r.name.starts_with("Rx Vref Est.")));
    }
    for voltage in [None, Some(0), Some(65535)] {
        let rows = build(1, voltage);
        assert!(rows.iter().any(|r| r.name == "Rx Vref Est. (% VDDQ)"));
        assert!(rows.iter().all(|r| r.name != "Rx Vref Est. (mV)"));
    }
}

#[test]
fn receive_code_limits_combine_edges_and_reject_disagreeing_vref_copies() {
    let _hw = FakeHardware::new().install();
    let mut trained = [[[None; DDR4_DATA_BYTES]; 2]; 4];
    let word = |p: u32, n: u32, v: i32| Some(1 | (p << 9) | (n << 20) | ((v as u32 & 63) << 26));
    trained[0][0][0] = word(10, 4, -32);
    trained[2][0][0] = word(48, 7, -32);
    trained[0][0][1] = word(0, 63, 31);
    trained[2][0][1] = word(2, 20, 31);
    trained[0][0][2] = word(40, 17, 0);
    trained[2][0][2] = word(5, 55, -1);
    trained[0][0][3] = word(20, 24, 3);
    trained[2][1][0] = word(24, 32, -2);
    let rows = z270e_rx_checks(BASE, &trained, [Some(5), Some(4)], [[1, 1], [0, 1]], &[[None; 8]; 2], None, None);
    let read = |name, ch| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(ch), NOT_AVAILABLE);
    assert_eq!(read("Rx DQS Shift Limits", Channel::A), "-4…+15 +0…+0 -5…+8 — — — — —");
    assert_eq!(read("Shared Rx Vref Code", Channel::A), "-32 +31 — — — — — —");
    assert_eq!(read("Rx Vref Scan Limits", Channel::A), "+0…+126 -126…+0 — — — — — —");
    assert_eq!(read("Rx Vref Scan Limits", Channel::B), "-60…+66 — — — — — — —");
    assert!(z270e_rx_checks(BASE, &trained, [Some(1), None], [[1, 1], [0, 1]], &[[None; 8]; 2], None, None).is_empty());
    assert!(z270e_rx_checks(BASE, &trained, [Some(0), Some(0)], [[0; 2]; 2], &[[None; 8]; 2], None, None).is_empty());
}

#[test]
fn read_leveling_bounds_require_complete_lanes_and_matching_ranks() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + IO_LATENCY, (14 << 24) | (21 << 16) | (6 << 8))
        .with_dword(b + IO_LATENCY, (13 << 24) | (23 << 16) | 15)
        .with_dword(BASE + ROUND_TRIP_LATENCY, (57 << 24) | (53 << 16))
        .with_dword(b + ROUND_TRIP_LATENCY, (50 << 8) | 55)
        .with_dword(BASE + READ_TO_READ, (7 << 24) | (6 << 16))
        .with_dword(b + READ_TO_READ, (6 << 24) | (9 << 16))
        .install();
    let mut rx = [[[None; 8]; 2]; 4];
    rx[2][0] = [Some(192 | (30 << 9)); 8];
    rx[2][0][6] = Some(383);
    rx[0][1] = [Some(63); 8];
    rx[3][0] = [Some(64); 8];
    rx[3][0][7] = None;
    let build = |masks| z270e_read_leveling([Some(BASE), Some(b)], &rx, masks, [[0, 2], [2, 0]]);
    let rows = build([Some(12), Some(3)]);
    let read = |name, ch| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(ch), NOT_AVAILABLE);
    assert_eq!(read("IOL Offset / RFR vs BIOS", Channel::A), "+0 / +0");
    assert_eq!(read("IOL Offset / RFR vs BIOS", Channel::B), "+2 / -1");
    assert_eq!(read("IOL Code Bounds DIMM 1 Rank 0", Channel::A), "3 to 8");
    assert_eq!(read("IOL Decrease Steps DIMM 1 Rank 0", Channel::A), "3 (B0,1,2,3,4,5,7)");
    assert_eq!(read("IOL Increase Steps DIMM 1 Rank 0", Channel::A), "2 (B6)");
    assert_eq!(read("IOL Increase Steps DIMM 0 Rank 0", Channel::B), "0 (code limit)");
    assert_eq!(read("IOL Code Bounds DIMM 0 Rank 0", Channel::B), "15 to 15");
    assert!(!rows.iter().any(|r| r.name.ends_with("DIMM 1 Rank 1")));
    assert_eq!(read("RTL Rank Spread / BIOS Limit", Channel::A), "4 / 4 (Within)");
    assert_eq!(read("RTL Rank Spread / BIOS Limit", Channel::B), "5 / 4 (Above)");
    assert!(build([Some(4), None]).is_empty());
    hw.set_dword(BASE + ROUND_TRIP_LATENCY, 53 << 16);
    hw.set_dword(b + READ_TO_READ, ALL_ONES_DWORD);
    assert!(!build([Some(12), Some(3)]).iter().any(|r| r.name.contains("Spread")));
    let limits = leveling_limits([Some(511); 8], 0, false).unwrap();
    assert_eq!(limits.limits.map(|l| (l.steps, l.blocked)), [(0, 0), (0, 255)]);
}

#[test]
fn leveling_ranges_match_phase_compensation_at_every_code() {
    for write in [false, true] {
        let max = if write { 3 } else { 15 };
        for current in 0..=max {
            for phase in 0..512 {
                let words = std::array::from_fn(|i| {
                    let dqs = [0, 127, 128, 255, 256, 383, 384, 511][i];
                    Some(phase | (dqs << 9))
                });
                let range = leveling_limits(words, current, write).unwrap();
                for code in 0..=max {
                    let mut blocked = 0u8;
                    for (i, raw) in words.into_iter().enumerate() {
                        let delta = (code - current) * if write { -128 } else { 64 };
                        let valid = |pi: u32| (0..512).contains(&(pi as i32 + delta));
                        let fits = valid(phase) && (!write || valid(raw.unwrap() >> 9));
                        let [low, high] = range.lanes[i];
                        assert_eq!((low..=high).contains(&code), fits);
                        if !fits { blocked |= 1 << i; }
                    }
                    let limit = range.limits[usize::from(code > current)];
                    let distance = (code - current).abs();
                    assert_eq!(distance <= limit.steps, blocked == 0);
                    if distance == limit.steps + 1 { assert_eq!(limit.blocked, blocked); }
                }
            }
        }
    }
}

#[test]
fn write_leveling_bounds_preserve_both_phases_on_every_byte() {
    let mut tx = [[Some(128 | (383 << 9)); 8]; 2];
    let delays = [Some((1 << 31) | (1 << 6)), Some(2 << 6)];
    tx[1][5] = Some(127 | (384 << 9));
    let rows = z270e_write_leveling(tx, delays, 3);
    let read = |name, ch| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(ch), NOT_AVAILABLE);
    assert_eq!(read("Write Delay Adjustment DIMM 1 Rank 1", Channel::A), "-128 PI");
    assert_eq!(read("Write Delay Adjustment DIMM 1 Rank 1", Channel::B), "+128 PI");
    assert_eq!(read("Tx DQ at BIOS WR Reference DIMM 1 Rank 1", Channel::A), "0 0 0 0 0 0 0 0");
    assert_eq!(read("Tx DQS at BIOS WR Reference DIMM 1 Rank 1", Channel::B), "511 511 511 511 511 512 511 511");
    assert_eq!(read("WR Add Delay Code Bounds DIMM 1 Rank 1", Channel::A), "0 to 2");
    assert_eq!(read("WR Add Delay Code Bounds DIMM 1 Rank 1", Channel::B), "2 to 2");
    assert_eq!(read("WR Add Delay by Byte DIMM 1 Rank 1", Channel::B), "1–3 1–3 1–3 1–3 1–3 2–2 1–3 1–3");
    assert_eq!(read("WR Add Delay Decrease Steps DIMM 1 Rank 1", Channel::B), "0 (B5)");
    assert_eq!(read("WR Add Delay Increase Steps DIMM 1 Rank 1", Channel::B), "0 (B5)");
    assert_eq!(read("WR Add Delay Decrease Steps DIMM 1 Rank 1", Channel::A), "1 (code limit)");
    tx[0][7] = None;
    let rows = z270e_write_leveling(tx, [delays[0], None], 3);
    assert!(rows.iter().all(|r| !r.name.contains("Bounds")));
    assert!(z270e_write_leveling(tx, [None; 2], 3).is_empty());
}

#[test]
fn bios_phase_offsets_and_dll_selection_require_all_trained_ranks_per_lane() {
    for code in 0..64 {
        assert_eq!(z270e_dll_segment(code), [6, 4, 2, 0][code as usize / 16]);
    }
    let hw = FakeHardware::new()
        .with_dword(BASE + MRC_REVISION, 0x0108_0002)
        .with_dword(BASE + RANK_OCCUPANCY, 3)
        .with_dword(BASE, (18 << 9) | (31 << 20))
        .with_dword(BASE + 4, (33 << 9) | (9 << 20))
        .with_dword(BASE + DDR_IO_TX_TRAIN, (232 << 9) | 254)
        .with_dword(BASE + WRITE_ADDITIONAL_DELAY, 0x8000_0001)
        .with_dword(BASE + DDR_IO_DATA_CONTROL_1, 2 << 7)
        .with_dword(BASE + DDR_IO_BYTE_STRIDE, 51 << 20)
        .with_dword(BASE + DDR_IO_BYTE_STRIDE + 4, ALL_ONES_DWORD)
        .install();
    let build = || phy_training_rows(BASE, [Some(BASE), None], [[2, 0], [0, 0]], true, None, None);
    let rows = build();
    let read = |name| read_value(rows.iter().find(|r| r.name == name).unwrap(), Some(Channel::A), NOT_AVAILABLE);
    assert_eq!(read("Peak Rx DQS PI"), "33 — — — — — — —");
    assert_eq!(read("BIOS DLL Disable Code"), "2 — — — — — — —");
    assert_eq!(read("DLL Actual vs BIOS"), "OK — — — — — — —");
    assert_eq!(read("Tx DQ vs DQS+32 DIMM 0 Rank 0"), "-10 — — — — — — —");
    assert_eq!(read("Write Delay Adjustment DIMM 0 Rank 0"), "-128 PI");
    assert_eq!(read("Tx DQS at BIOS WR Reference DIMM 0 Rank 0"), "104 — — — — — — —");
    let adjustment = rows.iter().find(|r| r.name == "Write Delay Adjustment DIMM 0 Rank 0").unwrap();
    assert_eq!(adjustment.extra_int("controller_rank"), Some(0));
    assert_eq!(adjustment.extra_int("rank_channels"), Some(1));
    assert_eq!(read("Rx DQS P vs 32 DIMM 0 Rank 1"), "+1 — — — — — — —");
    hw.set_dword(BASE + DDR_IO_DATA_CONTROL_1, 4 << 7);
    let rows = build();
    let check = rows.iter().find(|r| r.name == "DLL Actual vs BIOS").unwrap();
    assert_eq!(read_value(check, Some(Channel::A), NOT_AVAILABLE), "4≠2 — — — — — — —");
    hw.set_dword(BASE + RANK_OCCUPANCY, 1);
    assert!(!build().iter().any(|r| r.name == "Peak Rx DQS PI"));
    assert!(!build().iter().any(|r| r.name.starts_with("Write Delay Adjustment")));
    hw.set_dword(BASE + MRC_REVISION, 0);
    assert!(!build().iter().any(|r| r.category.starts_with("BIOS 1302")));
    assert!(!build().iter().any(|r| r.name.starts_with("Write Delay Adjustment")));
}

#[test]
fn phy_training_follows_channel_rank_and_byte_lane_addresses() {
    let a_rank2 = BASE + 8;
    let b_rank0_lane3 = BASE + DDR_IO_CHANNEL_STRIDE + 3 * DDR_IO_BYTE_STRIDE;
    let hardware = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 0b0100)
        .with_dword(BASE + CHANNEL_STRIDE + RANK_OCCUPANCY, 0b0001)
        .with_dword(a_rank2, 0xfa37_bae2)
        .with_dword(BASE + DDR_IO_DATA_CONTROL_2, 0)
        .with_dword(b_rank0_lane3 + DDR_IO_DATA_CONTROL_2, 0)
        .with_dword(a_rank2 + DDR_IO_TX_TRAIN, 0x0361_d0fe)
        .with_dword(a_rank2 + DDR_IO_RX_PER_BIT, 0)
        .with_dword(a_rank2 + DDR_IO_TX_PER_BIT, 0x9b97_aa76)
        .with_dword(a_rank2 + DDR_IO_RX_VREF_PER_BIT, 0xa697_a576)
        .with_dword(a_rank2 + DDR_IO_BYTE_STRIDE, ALL_ONES_DWORD)
        .with_dword(a_rank2 + DDR_IO_BYTE_STRIDE + DDR_IO_RX_PER_BIT, 0x77aa_479b)
        .with_dword(a_rank2 + 2 * DDR_IO_BYTE_STRIDE, 0x0587_acd2)
        .with_dword(a_rank2 + 2 * DDR_IO_BYTE_STRIDE + DDR_IO_RX_VREF_PER_BIT, ALL_ONES_DWORD)
        .with_dword(a_rank2 + 4, 0x0587_acd2)
        .with_dword(a_rank2 + 4 + DDR_IO_RX_PER_BIT, 0x77aa_479b)
        .with_dword(b_rank0_lane3, 0x01a7_ad0d)
        .with_dword(b_rank0_lane3 + DDR_IO_RX_PER_BIT, 0x57ab_5598)
        .install();
    let channels = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
    let rows = phy_training_rows(BASE, channels, [[0, 2], [1, 0]], false, None, None);
    for row in rows.iter().filter(|row| row.name.contains("DIMM ")) {
        let expected = if row.name.contains("DIMM 0") { (0, 2) }
            else if row.name.contains("Rank 1") { (3, 1) } else { (2, 1) };
        assert_eq!(row.extra_int("controller_rank"), Some(expected.0), "{}", row.name);
        assert_eq!(row.extra_int("rank_channels"), Some(expected.1), "{}", row.name);
    }
    let read = |name, channel| {
        read_value(rows.iter().find(|row| row.name == name).unwrap(), Some(channel), NOT_AVAILABLE)
    };
    assert_eq!(read("Receive Enable PI DIMM 1 Rank 0", Channel::A), "226 — 210 — — — — —");
    assert_eq!(read("Receive Enable PI Range DIMM 1 Rank 0", Channel::A), "210 to 226 (2/8)");
    assert_eq!(read("Receive Enable PI Range DIMM 1 Rank 0", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("Tx DQS PI Range DIMM 1 Rank 0", Channel::A), "232 to 232 (1/8)");
    assert_eq!(read("Rx Vref Offset DIMM 1 Rank 0", Channel::A), "-2 — 1 — — — — —");
    assert_eq!(read("Rx Vref Range DIMM 1 Rank 0", Channel::A), "-2 to 1 (2/8)");
    assert_eq!(read("Rx Vref Range DIMM 1 Rank 0", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("Rx Vref Range DIMM 0 Rank 0", Channel::B), "0 to 0 (1/8)");
    assert_eq!(read("Tx DQS PI DIMM 1 Rank 0", Channel::A), "232 — — — — — — —");
    assert_eq!(read("Tx DQ minus DQS PI DIMM 1 Rank 0", Channel::A), "+22 — — — — — — —");
    assert_eq!(read("Rx DQS N minus P PI DIMM 1 Rank 0", Channel::A), "+6 — +2 — — — — —");
    assert_eq!(read("Rx DQ Bit Delay Span DIMM 1 Rank 0", Channel::A), "0 — — — — — — —");
    assert_eq!(read("Rx DQ Bit Delay Low DIMM 1 Rank 0", Channel::A), "0@all — — — — — — —");
    assert_eq!(read("Rx DQ Bit Delay Low DIMM 0 Rank 0", Channel::B), "— — — 5@237 — — — —");
    assert_eq!(read("Tx DQ Bit Delay High DIMM 1 Rank 0", Channel::A), "B@6 — — — — — — —");
    assert_eq!(read("Rx DQ Bit Vref High DIMM 1 Rank 0", Channel::A), "A@37 — — — — — — —");
    assert_eq!(read("Tx DQ Bit Delay Span DIMM 1 Rank 0", Channel::A), "5 — — — — — — —");
    assert_eq!(read("Receive Enable PI DIMM 0 Rank 0", Channel::B), "— — — 269 — — — —");
    assert_eq!(read("Rx Equalization DIMM 1 Rank 0", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("Rx DQ Bit Delay DIMM 1 Rank 0 Byte 0", Channel::A), "0 0 0 0 0 0 0 0");
    assert_eq!(read("Rx DQ Bit Delay DIMM 0 Rank 0 Byte 3", Channel::B), "8 9 5 5 B A 7 5");
    assert_eq!(read("Rx DQ Bit Delay DIMM 0 Rank 0 Byte 3", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("Tx DQ Bit Delay DIMM 1 Rank 0 Byte 0", Channel::A), "6 7 A A 7 9 B 9");
    assert_eq!(read("Rx DQ Bit Vref DIMM 1 Rank 0 Byte 0", Channel::A), "6 7 5 A 7 9 6 A");
    assert!(rows.iter().all(|row| row.name != "Rx DQ Bit Delay DIMM 1 Rank 0 Byte 1"));
    assert!(rows.iter().all(|row| row.name != "Rx DQ Bit Vref DIMM 1 Rank 0 Byte 2"));
    assert!(rows.iter().all(|row| row.name != "Rx DQ Bit Delay DIMM 1 Rank 1 Byte 0"));
    assert!(rows.iter().all(|row| !row.name.ends_with("Rank 1")));
    hardware.set_dword(BASE + DDR_IO_DATA_CONTROL_2, DDR_IO_RX_DESKEW_DISABLED | DDR_IO_TX_DESKEW_DISABLED);
    let disabled = phy_training_rows(BASE, channels, [[0, 2], [1, 0]], false, None, None);
    let read_lane_zero = |group| {
        let name = format!("{group} DIMM 1 Rank 0 Byte 0");
        let row = disabled.iter().find(|row| row.name == name).unwrap();
        read_value(row, Some(Channel::A), NOT_AVAILABLE)
    };
    assert_eq!(read_lane_zero("Rx DQ Bit Delay"), "Disabled");
    assert_eq!(read_lane_zero("Tx DQ Bit Delay"), "Disabled");
    assert_eq!(read_lane_zero("Rx DQ Bit Vref"), "6 7 5 A 7 9 6 A");
    hardware.set_dword(BASE + DDR_IO_DATA_CONTROL_2, ALL_ONES_DWORD);
    let unavailable = phy_training_rows(BASE, channels, [[0, 2], [1, 0]], false, None, None);
    assert!(!unavailable.iter().any(|r| r.name == "Rx DQ Bit Delay DIMM 1 Rank 0 Byte 0"));
    assert!(unavailable.iter().any(|r| r.name == "Rx DQ Bit Vref DIMM 1 Rank 0 Byte 0"));
    hardware.set_dword(BASE + RANK_OCCUPANCY, ALL_ONES_DWORD);
    let rows = phy_training_rows(BASE, channels, [[0, 2], [1, 0]], false, None, None);
    assert!(rows.iter().all(|row| !row.name.contains("DIMM 1")));
}

#[test]
fn dq_ranges_follow_live_shared_codes_and_exclude_only_confirmed_bypasses() {
    let hw = FakeHardware::new()
        .with_dword(BASE + DDR_IO_DQ_DRIVE_COMP, 2 | (12 << 20))
        .with_dword(BASE + DDR_IO_DQ_ODT_COMP, 61)
        .install();
    for lane in 0..8 {
        let base = BASE + ddr_io_lane_offset(0, lane);
        let trim = match lane { 0 | 4 => 0x3d, 7 => 5, _ => 0 };
        hw.set_dword(base + DDR_IO_DATA_OFFSET_COMP, trim | (4 << 12) | ((lane as u32) << 27));
        hw.set_dword(base + DDR_IO_DATA_CONTROL_2, if lane == 7 { DDR_IO_DQ_SLEW_BYPASSED } else { 0 });
    }
    let build = || phy_lane_control_rows(BASE, [Some(BASE), None], None);
    let rows = build();
    let read = |name: &str| {
        let row = rows.iter().find(|r| r.name == name).unwrap();
        assert!(row.live);
        assert_eq!(read_value(row, Some(Channel::B), NOT_AVAILABLE), EM_DASH);
        read_value(row, Some(Channel::A), NOT_AVAILABLE)
    };
    assert_eq!(read("DQ Drive Pull-up Range"), "-1 (B0,4) to 7 (B7)");
    assert_eq!(read("DQ ODT Pull-up Range"), "65 (all bytes)");
    assert_eq!(read("DQ Slew Range"), "12 (B0) to 18 (B6)");
    hw.set_dword(BASE + DDR_IO_DQ_DRIVE_COMP, 17);
    assert_eq!(read("DQ Drive Pull-up Range"), "14 (B0,4) to 22 (B7)");
    hw.set_dword(BASE + DDR_IO_DQ_DRIVE_COMP, ALL_ONES_DWORD);
    assert_eq!(read("DQ Drive Pull-up Range"), EM_DASH);
    hw.set_dword(BASE + ddr_io_lane_offset(0, 7) + DDR_IO_DATA_OFFSET_COMP, ALL_ONES_DWORD);
    let partial = build();
    assert!(!partial.iter().any(|r| r.name == "DQ Drive Pull-up Range"));
    assert!(partial.iter().any(|r| r.name == "DQ Slew Range"));
    hw.set_dword(BASE + DDR_IO_DATA_CONTROL_2, ALL_ONES_DWORD);
    assert!(!build().iter().any(|r| r.name == "DQ Slew Range"));
}

#[test]
fn phy_lane_controls_decode_signed_trims_bypass_and_receive_windows() {
    let lane_a7 = BASE + 7 * DDR_IO_BYTE_STRIDE;
    let lane_b0 = BASE + DDR_IO_CHANNEL_STRIDE;
    let hardware = FakeHardware::new()
        .with_dword(BASE + DDR_IO_DQ_DRIVE_COMP, 0x5c93_a215)
        .with_dword(BASE + DDR_IO_DQ_ODT_COMP, 0x4d20_a199)
        .with_dword(BASE + DDR_IO_COMP_VREF_CONTROL, 0)
        .with_dword(BASE + DDR_IO_DATA_OFFSET_COMP, 0)
        .with_dword(BASE + DDR_IO_DATA_CONTROL_1, 0)
        .with_dword(BASE + DDR_IO_DATA_CONTROL_2, 1 << 5)
        .with_dword(BASE + DDR_IO_DATA_CONTROL_0, (1 << 24) | (2 << 22) | (1 << 20) | (1 << 6) | 5)
        .with_dword(BASE + DDR_IO_BYTE_STRIDE + DDR_IO_DATA_OFFSET_COMP, ALL_ONES_DWORD)
        .with_dword(lane_a7 + DDR_IO_DATA_OFFSET_COMP, 0x17c8_3fff)
        .with_dword(lane_a7 + DDR_IO_DATA_CONTROL_1, 0x0dab_a27b)
        .with_dword(lane_a7 + DDR_IO_DATA_CONTROL_2, 0x485a_51cd)
        .with_dword(lane_a7 + DDR_IO_DATA_CONTROL_0, (1 << 26) | (3 << 22) | (2 << 20) | (1 << 7) | 10)
        .with_dword(lane_b0 + DDR_IO_DATA_OFFSET_COMP, 0x8000_0002)
        .with_dword(lane_b0 + DDR_IO_DATA_CONTROL_2, DDR_IO_DQ_SLEW_BYPASSED | (1 << 23) | (1 << 21) | (1 << 18))
        .with_dword(lane_b0 + DDR_IO_DATA_CONTROL_0, (1 << 22) | (3 << 20))
        .install();
    let rows = phy_lane_control_rows(BASE, [Some(BASE), Some(BASE + CHANNEL_STRIDE)], Some(1 << 20));
    let read = |name, channel| {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row.tab, "Training");
        read_value(row, Some(channel), NOT_AVAILABLE)
    };
    for (name, lane7) in [
        ("DQ Drive Pull-up Offset", "-1"),
        ("DQ Drive Pull-down Offset", "-1"),
        ("DQ ODT Pull-up Offset", "3"),
        ("DQ ODT Pull-down Offset", "4"),
        ("DQ Tx Clock Output Offset", "-1"),
        ("DQ Slew Offset", "2"),
        ("PHY ODT Delay", "-2"),
        ("PHY ODT Duration", "2"),
        ("Sense Amp Delay", "-3"),
        ("Sense Amp Duration", "6"),
        ("Rx Bias Code", "8"),
        ("Data Reference PI Code", "-5"),
        ("Rx Stagger Code", "13"),
        ("Rx Leakage Compensation Code", "3"),
        ("Rx DQS Sense Amp Code", "8"),
        ("Rx Clock Stage Code", "18"),
        ("Data Clock Buffer Enable Code", "2"),
        ("Data DLL Mask Code", "3"),
        ("Data DLL Segment Disable Code", "4"),
    ] {
        assert_eq!(read(name, Channel::A), format!("0 — — — — — — {lane7}"));
    }
    for (name, expected) in [
        ("DQ Drive Pull-up Combined Code", "21 — — — — — — 20"),
        ("DQ Drive Pull-down Combined Code", "17 — — — — — — 16"),
        ("DQ ODT Pull-up Combined Code", "25 — — — — — — 28"),
        ("DQ ODT Pull-down Combined Code", "19 — — — — — — 23"),
        ("DQ Drive Byte Down Minus Up", "-4 — — — — — — -4"),
        ("DQ ODT Byte Down Minus Up", "-6 — — — — — — -5"),
        ("DQ Tx Clock Output Combined Code", "23 — — — — — — 22"),
        ("DQ Slew Combined Code", "9 — — — — — — 11"),
    ] {
        assert_eq!(read(name, Channel::A), expected, "{name}");
    }
    assert_eq!(read("DQ Drive Pull-up Offset", Channel::B), "2 — — — — — — —");
    assert_eq!(read("DQ Drive Pull-up Combined Code", Channel::B), "23 — — — — — — —");
    assert_eq!(read("DQ Slew Offset", Channel::B), "Bypassed — — — — — — —");
    assert_eq!(read("DQ Slew Combined Code", Channel::B), "Bypassed — — — — — — —");
    hardware.set_dword(BASE + DDR_IO_DQ_DRIVE_COMP, 24);
    assert_eq!(read("DQ Drive Byte Down Minus Up", Channel::A), "-24 — — — — — — -24");
    assert_eq!(read("DQ Drive Pull-up Combined Code", Channel::B), "26 — — — — — — —");
    hardware.set_dword(BASE + DDR_IO_DQ_DRIVE_COMP, ALL_ONES_DWORD);
    assert_eq!(read("DQ Drive Pull-up Combined Code", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("DQ Drive Byte Down Minus Up", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("DQ Slew Combined Code", Channel::B), "Bypassed — — — — — — —");
    assert_eq!(read("VDDQ ODT", Channel::B), "On — — — — — — —");
    assert_eq!(read("VTT ODT", Channel::A), "Off — — — — — — On");
    assert_eq!(read("VTT ODT", Channel::B), "Off — — — — — — —");
    assert_eq!(read("PHY Static ODT Legs", Channel::A), "On — — — — — — Off");
    assert_eq!(read("PHY Force ODT", Channel::A), "On — — — — — — Off");
    for name in ["PHY Receive Enable Training", "PHY Read Leveling Training", "PHY Force Rx PI"] {
        assert_eq!(read(name, Channel::A), "On — — — — — — Off");
    }
    for name in ["PHY Write Leveling Training", "PHY Sampler Training", "PHY Force Tx PI"] {
        assert_eq!(read(name, Channel::A), "Off — — — — — — On");
    }
    assert_eq!(read("PHY Training Register File Override", Channel::A), "Rx R2 — — — — — — Tx R3");
    assert_eq!(read("PHY Training Register File Override", Channel::B), "Rx+Tx R1 — — — — — — —");
    assert_eq!(read("PHY Constant-Impedance TX EQ", Channel::B), "On — — — — — — —");
    assert_eq!(read("PHY Force Rx Bias", Channel::A), "On — — — — — — Off");
    assert_eq!(read("PHY DDR4 Mode", Channel::A), "Off — — — — — — On");
    assert_eq!(read("PHY Force Rx Buffer", Channel::A), "Off — — — — — — On");
    assert_eq!(read("PHY Write Leveling Long Delay", Channel::B), "On — — — — — — —");
    assert_eq!(read("PHY Static ODT Policy Check", Channel::A), "Mismatch at bytes [7]");
    assert_eq!(read("PHY Static ODT Policy Check", Channel::B), "1 / 8 bytes match");
    hardware.set_dword(BASE + DDR_IO_COMP_VREF_CONTROL, 8);
    assert_eq!(read("PHY Static ODT Policy Check", Channel::A), "Mismatch at bytes [0]");
    assert_eq!(read("Vref Power Down", Channel::A), "Off — — — — — — On");
    assert_eq!(read("Vref Power Down", Channel::B), "Off — — — — — — —");
    assert_eq!(read("Data DLL Weak Lock", Channel::A), "Off — — — — — — On");
    assert_eq!(read("Data DLL Weak Lock", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("DDR4 Mode vs Shared", Channel::A), "Diff — — — — — — OK");
    assert_eq!(read("DLL Weak Lock vs Shared", Channel::A), "OK — — — — — — Diff");
    assert_eq!(read("DLL Weak Lock vs Shared", Channel::B), NOT_AVAILABLE);
    let rows = phy_lane_control_rows(BASE, [Some(BASE), None], None);
    assert!(rows.iter().all(|r| !r.name.ends_with("vs Shared")));
    assert!(rows.iter().all(|row| read_value(row, Some(Channel::B), NOT_AVAILABLE) == NOT_AVAILABLE));
    assert!(phy_lane_control_rows(BASE, [None; 2], Some(0)).is_empty());
}

#[test]
fn signal_rank_filters_require_the_individual_phy_enable_bit() {
    let b = BASE + CHANNEL_STRIDE;
    let hw = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 4)
        .with_dword(b + RANK_OCCUPANCY, 4)
        .with_dword(BASE + 0x1800, 5)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1800, 0)
        .with_dword(BASE + 0x180c, 42 << 14)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x180c, 53 << 14)
        .with_dword(BASE + 0x1408, 12)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1408, 15)
        .with_dword(BASE + 0x140c, 1 << 28)
        .install();
    let build = || phy_signal_training_rows(BASE, [Some(BASE), Some(b)], [[0, 1]; 2], None);
    let rows = build();
    for name in ["Clock PI DIMM 1 Rank 0", "North Command PI − Clock DIMM 1 Rank 0"] {
        assert_eq!(rows.iter().find(|r| r.name == name).unwrap().extra_int("rank_channels"), Some(1));
    }
    assert!(rows.iter().all(|r| r.category != "Signal DLL Policy"));
    let mask = |rows: &[Row]| read_value(rows.iter().find(|r| r.name == "Clock Enabled Ranks").unwrap(), Some(Channel::A), NOT_AVAILABLE);
    assert_eq!(mask(&rows), "R2");
    hw.set_dword(BASE + RANK_OCCUPANCY, 5);
    assert_eq!(mask(&build()), NOT_AVAILABLE);
}

#[test]
fn phy_phases_follow_rank_positions_and_phy_enable_masks() {
    let _hardware = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 0b1100)
        .with_dword(BASE + CHANNEL_STRIDE + RANK_OCCUPANCY, 0b0011)
        .with_dword(BASE + 0x1408, 2 | (127 << 7))
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1408, 8 | (12 << 7))
        .with_dword(BASE + 0x140c, 0x1001_a010)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x140c, 0)
        .with_dword(BASE + 0x1a0c, ALL_ONES_DWORD)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1a0c, (3 << 13) | (3 << 4))
        .with_dword(BASE + 0x1c1c, 0x1012_0020)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1c1c, 0x0012_0010)
        .with_dword(BASE + 0x121c, 0x1013_a010)
        .with_dword(BASE + 0x1810, 0x20)
        .with_dword(BASE + 0x180c, (54 << 14) | (45 << 21))
        .with_dword(BASE + 0x1800, 0b0100)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x180c, 60 << 7)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1800, 0b0011)
        .with_dword(BASE + 0x1c18, (7 << 14) | (50 << 21))
        .with_dword(BASE + 0x1c20, 0b1100)
        .with_dword(BASE + 0x1218, 101 << 14)
        .with_dword(BASE + 0x1220, 0)
        .install();
    let rows = phy_signal_training_rows(BASE, [Some(BASE), Some(BASE + CHANNEL_STRIDE)], [[0, 2], [2, 0]], Some(1 << 22));
    let read = |name, channel| {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        read_value(row, Some(channel), NOT_AVAILABLE)
    };
    assert_eq!(read("North Command PI", Channel::A), "2 / 127");
    assert_eq!(read("North Command PI", Channel::B), "8 / 12");
    assert_eq!(read("North Command TX Equalization", Channel::A), "1");
    assert_eq!(read("North Command TX Equalization", Channel::B), "0");
    assert_eq!(read("South Command TX Equalization", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("South Command TX Equalization", Channel::B), "3");
    assert_eq!(read("North Command DLL Weak Lock", Channel::A), "On");
    assert_eq!(read("North Command DLL Weak Lock", Channel::B), "Off");
    assert_eq!(read("South Command DLL Weak Lock", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("South Command DLL Weak Lock", Channel::B), "Off");
    assert_eq!(read("Control DLL Weak Lock", Channel::A), "On");
    assert_eq!(read("Control DLL Weak Lock", Channel::B), "Off");
    assert_eq!(read("CKE DLL Weak Lock", Channel::A), "On");
    assert_eq!(read("CKE DLL Weak Lock", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("North Command Weak Lock vs Shared", Channel::A), "OK");
    assert_eq!(read("North Command Weak Lock vs Shared", Channel::B), "Diff");
    assert_eq!(read("South Command Weak Lock vs Shared", Channel::A), NOT_AVAILABLE);
    assert!(rows.iter().all(|row| row.name != "Clock Weak Lock vs Shared"));
    assert_eq!(read("Clock Enabled Ranks", Channel::A), "R2");
    assert_eq!(read("Clock Enabled Ranks", Channel::B), "R0, R1");
    assert_eq!(read("Control Enabled Ranks", Channel::A), "R2, R3");
    assert_eq!(read("CKE Control Enabled Ranks", Channel::A), "None");
    assert_eq!(read("North Command DLL Mask Code", Channel::A), "1");
    assert_eq!(read("North Command DLL Mask Code", Channel::B), "0");
    assert_eq!(read("South Command DLL Mask Code", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("South Command DLL Mask Code", Channel::B), "3");
    assert_eq!(read("Control DLL Mask Code", Channel::A), "2");
    assert_eq!(read("Control DLL Mask Code", Channel::B), "1");
    assert_eq!(read("CKE DLL Mask Code", Channel::A), "1");
    assert_eq!(read("Clock DLL Mask Code", Channel::A), "2");
    assert_eq!(read("Clock PI DIMM 1 Rank 0", Channel::A), "54");
    assert_eq!(read("Clock PI DIMM 1 Rank 0", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("Clock PI DIMM 0 Rank 0", Channel::B), "0");
    assert_eq!(read("Clock PI DIMM 0 Rank 1", Channel::B), "60");
    assert_eq!(read("Control PI DIMM 1 Rank 1", Channel::A), "50");
    assert_eq!(read("Control − Clock DIMM 1 Rank 0", Channel::A), "-47");
    assert_eq!(read("Control − Clock DIMM 1 Rank 0", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("North Command PI − Clock DIMM 1 Rank 0", Channel::A), "-52 / 73");
    assert_eq!(read("North Command PI − Clock DIMM 0 Rank 0", Channel::B), "8 / 12");
    assert_eq!(read("North Command PI − Clock DIMM 0 Rank 1", Channel::B), "-52 / -48");
    assert!(rows.iter().all(|row| !row.name.ends_with("− Clock DIMM 1 Rank 1")));
    assert!(rows.iter().all(|row| !row.name.starts_with("CKE Control −")));
    assert!(rows.iter().all(|row| row.name != "Clock PI DIMM 1 Rank 1"));
    assert!(rows.iter().all(|row| !row.name.starts_with("CKE Control PI")));
}

#[test]
fn command_drive_sums_use_signed_channel_trims_and_live_paired_codes() {
    let hw = FakeHardware::new()
        .with_dword(BASE + DDR_IO_COMMAND_COMP, (26 << 12) | (23 << 18))
        .with_dword(BASE + 0x1404, 0x88 << 9)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1404, 0x77 << 9)
        .with_dword(BASE + 0x1a04, 0x12 << 9)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1a04, ALL_ONES_DWORD)
        .install();
    let rows = phy_signal_training_rows(BASE, [Some(BASE), Some(BASE + CHANNEL_STRIDE)], [[0; 2]; 2], None);
    let read = |signal, channel| {
        let row = rows.iter().find(|r| r.name == format!("{signal} Command Combined Drive Up / Down")).unwrap();
        assert!(row.live);
        read_value(row, Some(channel), NOT_AVAILABLE)
    };
    hw.clear_log();
    assert_eq!(read("North", Channel::A), "18 / 15");
    assert_eq!(hw.phys_reads(), vec![BASE + DDR_IO_COMMAND_COMP]);
    assert_eq!(read("North", Channel::B), "33 / 30");
    assert_eq!(read("South", Channel::A), "Unequal trims");
    assert_eq!(read("South", Channel::B), NOT_AVAILABLE);
    hw.set_dword(BASE + DDR_IO_COMMAND_COMP, (25 << 12) | (24 << 18));
    assert_eq!(read("North", Channel::A), "17 / 16");
    hw.set_dword(BASE + DDR_IO_COMMAND_COMP, ALL_ONES_DWORD);
    assert_eq!(read("North", Channel::A), EM_DASH);
}

#[test]
fn signal_buffer_controls_decode_per_channel_trims_and_shared_slew() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + DDR_IO_COMMAND_COMP, 14)
        .with_dword(BASE + 0x1404, (6 << 13) | (0xd << 9) | 0x18)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1404, ALL_ONES_DWORD)
        .with_dword(BASE + 0x1a04, 0)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1a04, (8 << 13) | (7 << 9) | 0xf)
        .with_dword(BASE + 0x140c, (3 << 15) | (1 << 9) | (1 << 7) | 0xd)
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1a0c, (2 << 15) | (1 << 8) | 3)
        .with_dword(BASE + 0x121c, (2 << 19) | (1 << 17) | (3 << 15) | (2 << 13))
        .with_dword(BASE + DDR_IO_CHANNEL_STRIDE + 0x1c1c, (1 << 19) | (3 << 17))
        .with_dword(BASE + 0x1808, 0x7700)
        .with_dword(BASE + 0x1810, 0xd)
        .install();
    let rows = phy_signal_training_rows(BASE, [Some(BASE), Some(BASE + CHANNEL_STRIDE)], [[0; 2]; 2], None);
    let read = |name, channel| {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        read_value(row, Some(channel), NOT_AVAILABLE)
    };
    assert_eq!(read("North Command Slew Trim", Channel::A), "-8");
    assert_eq!(read("North Command Drive Trim Pair", Channel::A), "-3 / 6");
    assert_eq!(read("North Command Combined Slew Code", Channel::A), "6");
    assert_eq!(read("North Command Combined Slew Code", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("South Command Slew Trim", Channel::B), "15");
    assert_eq!(read("South Command Drive Trim Pair", Channel::B), "7 / -8");
    assert_eq!(read("South Command Combined Slew Code", Channel::B), "29");
    assert_eq!(read("North Command Early Weak Drive Code", Channel::A), "3");
    assert_eq!(read("South Command Early Weak Drive Code", Channel::B), "2");
    assert_eq!(read("CKE Command TX Equalization", Channel::A), "2");
    assert_eq!(read("CKE TX Equalization", Channel::A), "1");
    assert_eq!(read("CKE Early Weak Drive Code", Channel::A), "3");
    assert_eq!(read("CKE Slew Drive Code", Channel::A), "2");
    assert_eq!(read("Control TX Equalization", Channel::B), "3");
    assert_eq!(read("Control Slew Drive Code", Channel::B), "1");
    assert_eq!(read("North Command Reference PI Code", Channel::A), "-3");
    assert_eq!(read("North Command Buffer Overrides", Channel::A), "TX driver, Repeater clocks");
    assert_eq!(read("South Command Reference PI Code", Channel::B), "3");
    assert_eq!(read("South Command Buffer Overrides", Channel::B), "Internal clocks");
    assert_eq!(read("Clock Reference PI Code", Channel::A), "13");
    assert_eq!(read("Clock Buffer Overrides", Channel::A), "None");
    assert_eq!(read("Clock Buffer Overrides", Channel::B), NOT_AVAILABLE);
    assert_eq!(read("Clock Compensation Offset", Channel::A), "0x00007700");
    assert_eq!(read("Clock Compensation Offset", Channel::B), NOT_AVAILABLE);

    hardware.set_dword(BASE + DDR_IO_COMMAND_COMP, 22);
    assert_eq!(read("North Command Combined Slew Code", Channel::A), "14");
    hardware.set_dword(BASE + DDR_IO_COMMAND_COMP, ALL_ONES_DWORD);
    assert_eq!(read("North Command Combined Slew Code", Channel::A), NOT_AVAILABLE);
    assert_eq!(read("North Command Slew Trim", Channel::A), "-8");
    let rows = phy_signal_training_rows(BASE, [Some(BASE), None], [[0; 2]; 2], None);
    assert!(rows.iter().all(|row| row.name != "Control Slew Drive Code"));
}

#[test]
fn dram_command_vref_reads_two_signed_codes_from_the_shared_register() {
    let read = |row: &Row, channel| read_value(row, Some(channel), NOT_AVAILABLE);
    let rows = dram_command_vref_rows(BASE, [Some(BASE), Some(BASE + CHANNEL_STRIDE)], true);
    {
        let _hardware = FakeHardware::new()
            .with_dword(BASE + DDR_IO_VREF_ADJUST, 0x7e | (11 << 7) | (1 << 21) | (1 << 22) | (1 << 29) | (1 << 30))
            .install();
        assert_eq!(read(&rows[0], Channel::A), "-2");
        assert_eq!(read(&rows[0], Channel::B), "11");
        assert_eq!(read(&rows[1], Channel::A), "Settled");
        assert_eq!(read(&rows[1], Channel::B), "Settling");
        assert_eq!(read(&rows[2], Channel::A), "-61…+65");
        assert_eq!(read(&rows[2], Channel::B), NOT_AVAILABLE);
        _hardware.set_dword(BASE + DDR_IO_VREF_ADJUST, 0xa060_0000 | 64 | (63 << 7));
        assert_eq!(read(&rows[2], Channel::A), NOT_AVAILABLE);
        assert_eq!(read(&rows[2], Channel::B), "-126…+0");
        assert_eq!(dram_command_vref_rows(BASE, [Some(BASE), None], false).len(), 2);
    }
    let _hardware = FakeHardware::new()
        .with_dword(BASE + DDR_IO_VREF_ADJUST, (1 << 23) | (1 << 31))
        .install();
    assert_eq!(read(&rows[1], Channel::B), "Disabled");
    let rows = dram_command_vref_rows(BASE, [Some(BASE), None], true);
    assert_eq!(read(&rows[0], Channel::B), NOT_AVAILABLE);
    assert_eq!(read(&rows[1], Channel::B), NOT_AVAILABLE);
}

#[test]
fn data_vsshi_preserves_lane_order_and_compares_only_settings() {
    let hw = FakeHardware::new().with_dword(BASE + 0x3a24, 0x6651_8154).install();
    for (i, word) in [0xb851_8154, 0x0051_8154, 0x00d3_8154, 0x0051_8155, 0, u32::MAX, 0x0000_2000, 0x0051_8154].into_iter().enumerate() {
        hw.set_dword(BASE + 0x78 + i as u64 * 0x200, word);
    }
    hw.set_dword(BASE + 0x178, 0x1251_8154);
    let rows = z270e_vsshi_rows(BASE, [Some(BASE), None], Some(1200));
    let find = |name: &str| rows.iter().find(|r| r.name == name).unwrap();
    let read = |name: &str| read_value(find(name), Some(Channel::A), NOT_AVAILABLE);
    assert_eq!(read_value(find("VSSHi Target / Panic vs BIOS"), None, NOT_AVAILABLE), "20 / 4 vs 20 / 4 (OK)");
    assert_eq!(read("Data VSSHi vs Shared"), "OK OK OK Diff — — Diff OK");
    assert_eq!(read("Data VSSHi Target"), "20 20 20 21 — — 0 20");
    assert_eq!(read("Data VSSHi Panic Code"), "4 4 4 4 — — 0 4");
    assert_eq!(read("Data VSSHi Open Loop"), "Off Off Off Off — — On Off");
    assert_eq!(read("Data VSSHi Gain Boost"), "On On On On — — Off On");
    assert_eq!(read("Data VSSHi BW Error Code"), "2 2 2 2 — — 0 2");
    assert_eq!(read_value(find("Data VSSHi Target"), Some(Channel::B), NOT_AVAILABLE), NOT_AVAILABLE);
    let output = "Data VSSHi Raw Output Byte";
    assert!(find(output).live && find(output).extra_bool("phy_bytes"));
    assert_eq!(read(output), "184 0 0 0 — — 0 0");
    hw.set_dword(BASE + 0x78, 0x4851_8154);
    assert_eq!(read(output), "72 0 0 0 — — 0 0");
    hw.set_dword(BASE + 0x3a24, u32::MAX);
    let rows = z270e_vsshi_rows(BASE, [Some(BASE), None], None);
    assert!(rows.iter().all(|r| !r.name.contains(" vs ")));
}

#[test]
fn vsshi_reference_matches_bios_integer_arithmetic_and_rejects_overflow() {
    assert_eq!(z270e_vsshi_reference(1200), Some(0x0051_8154));
    assert_eq!(z270e_vsshi_reference(1350), Some(0x004d_8164));
    for mv in [0, 900, 950, 1000, 1800, u16::MAX] {
        assert_eq!(z270e_vsshi_reference(mv), None);
    }
}

#[test]
fn shared_ddr_io_flags_use_inverted_pin_interleave_and_independent_policy_bits() {
    let hw = FakeHardware::new().with_dword(BASE + DDR_IO_MISC_CONTROL, 0x0050_0316).install();
    let rows = z270e_misc_rows(BASE);
    let values = || rows.each_ref().map(|r| read_value(r, None, NOT_AVAILABLE));
    assert_eq!(values(), ["Enabled", "Enabled", "Enabled", "Clear"]);
    hw.set_dword(BASE + DDR_IO_MISC_CONTROL, (1 << 23) | (1 << 10) | (1 << 5));
    assert_eq!(values(), ["Disabled", "Disabled", "Disabled", "Set"]);
    hw.set_dword(BASE + DDR_IO_MISC_CONTROL, ALL_ONES_DWORD);
    assert_eq!(values(), [NOT_AVAILABLE; 4]);
}

#[test]
fn phy_maintenance_keeps_compensation_disable_and_interval_independent() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + 0x5f08, 0x14)
        .with_dword(BASE + 0x2008, 0x0050_0316)
        .with_dword(BASE + 0x3a20, 0xe600_8001)
        .with_dword(BASE + 0x3a28, 0x0086_0001)
        .with_dword(BASE + DDR_RCOMP_STATUS, 0x0001_0fff)
        .install();
    let rows = phy_maintenance_rows(BASE);
    let read = |name| {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        assert_eq!(row.tab, "Training");
        read_value(row, None, NOT_AVAILABLE)
    };
    assert_eq!(read("Periodic DDR Compensation"), "Enabled");
    assert_eq!(read("DDR Compensation Interval Code"), "10");
    assert_eq!(read("Weak Lock Wake Code"), "2");
    assert_eq!(read("Weak Lock Sleep Code"), "5");
    assert_eq!(read("Weak Lock Latency Code"), "12");
    assert_eq!(read("Level Shifter Compensation Override"), "6");
    assert_eq!(read("Shared Data Clock Buffer Enable Code"), "3");
    assert_eq!(read("DDR Compensation Ready"), "Ready");
    hardware.set_dword(BASE + 0x5f08, 0x115);
    hardware.set_dword(BASE + DDR_RCOMP_STATUS, 0x0000_0fff);
    assert_eq!(read("Periodic DDR Compensation"), "Disabled");
    assert_eq!(read("DDR Compensation Interval Code"), "10");
    assert_eq!(read("DDR Compensation Ready"), "Waiting");
}

#[test]
fn memory_scrambler_uses_the_enable_bit_of_each_populated_channel() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + 0x2000, 0x003e_0241)
        .with_dword(BASE + 0x2004, 0)
        .with_dword(BASE + MEMORY_CONTROLLER_LOCK, 0x8f)
        .install();
    let rows = controller_rows(BASE, [Some(BASE), Some(BASE + CHANNEL_STRIDE)]);
    let row = rows.iter().find(|row| row.name == "Memory Scrambler").unwrap();
    assert_eq!(row.tab, "IMC");
    assert_eq!(read_value(row, Some(Channel::A), NOT_AVAILABLE), "Enabled");
    assert_eq!(read_value(row, Some(Channel::B), NOT_AVAILABLE), "Disabled");
    let lock = rows.iter().find(|row| row.name == "Memory Controller Lock Mask").unwrap();
    assert_eq!(read_value(lock, None, NOT_AVAILABLE), "0x8F");
    hardware.set_dword(BASE + 0x2004, ALL_ONES_DWORD);
    assert_eq!(read_value(row, Some(Channel::B), NOT_AVAILABLE), NOT_AVAILABLE);
    let rows = controller_rows(BASE, [None, Some(BASE + CHANNEL_STRIDE)]);
    let row = rows.iter().find(|row| row.name == "Memory Scrambler").unwrap();
    assert_eq!(read_value(row, Some(Channel::A), NOT_AVAILABLE), NOT_AVAILABLE);
}

#[test]
fn vtd_rows_distinguish_cpu_support_interface_enable_and_translation() {
    let remapping_unit = BASE + 0x20_000;
    let hardware = FakeHardware::new()
        .with_qword(BASE + 0x5410, remapping_unit | 1)
        .with_qword(BASE + 0x5400, 0)
        .with_dword(remapping_unit, 0x12)
        .with_dword(remapping_unit + 0x10, (1 << 1) | (1 << 3))
        .with_dword(remapping_unit + 0x1c, (1 << 31) | (1 << 25))
        .install();

    let rows = vtd_rows(BASE, 0);
    let read = |name| read_value(rows.iter().find(|row| row.name == name).unwrap(), None, EM_DASH);
    assert_eq!(read("CPU VT-d Capability"), "Supported");
    assert_eq!(read("PCIe/DMI Remapping Interface"), "Enabled (VT-d 1.2)");
    assert_eq!(read("Integrated Graphics Remapping Interface"), "Disabled");
    assert_eq!(read("PCIe/DMI DMA Translation"), "Enabled");
    assert_eq!(read("PCIe/DMI Interrupt Remapping"), "Enabled");
    assert_eq!(read("PCIe/DMI Queued Invalidation"), "Disabled");
    assert!(rows.iter().all(|row| row.name != "Integrated Graphics DMA Translation"));

    hardware.set_dword(remapping_unit + 0x1c, 1 << 26);
    assert_eq!(read("PCIe/DMI DMA Translation"), "Disabled");
    assert_eq!(read("PCIe/DMI Queued Invalidation"), "Enabled");
    hardware.set_dword(remapping_unit + 0x10, 1 << 1);
    let rows_without_interrupts = vtd_rows(BASE, 0);
    let interrupts = rows_without_interrupts.iter().find(|row| row.name == "PCIe/DMI Interrupt Remapping").unwrap();
    assert_eq!(read_value(interrupts, None, EM_DASH), "Unsupported");

    hardware.set_dword(BASE + 0x5410, 0);
    hardware.clear_log();
    assert_eq!(read("PCIe/DMI DMA Translation"), EM_DASH);
    assert_eq!(hardware.phys_reads(), vec![BASE + 0x5410]);
    hardware.set_dword(BASE + 0x5410, 0xfff);
    let invalid = vtd_rows(BASE, 0);
    assert!(invalid.iter().all(|row| !row.name.starts_with("PCIe/DMI")));

    hardware.clear_log();
    let unsupported = vtd_rows(BASE, 1 << 23);
    assert_eq!(unsupported.len(), 1);
    assert_eq!(read_value(&unsupported[0], None, EM_DASH), "Unsupported");
    assert!(hardware.phys_reads().is_empty());
}

#[test]
fn drive_selection_follows_the_firmware_branch_at_32() {
    let hw = FakeHardware::new()
        .with_dword(BASE + DDR_IO_DQ_DRIVE_COMP, 0x5c93_a215)
        .with_dword(BASE + DDR_IO_COMMAND_COMP, 0x045d_a14e)
        .with_dword(BASE + DDR_IO_CONTROL_COMP, 0x005d_a146)
        .with_dword(BASE + DDR_IO_CLOCK_COMP, 0x021c_98ae)
        .install();
    let rows = z270e_drive_selection_rows(BASE);
    let read = || rows.each_ref().map(|r| read_value(r, None, NOT_AVAILABLE));
    assert_eq!(read(), ["21 / 17 → 17 (down)", "26 / 23 → 23 (down)",
                        "26 / 23 → 23 (down)", "19 / 14 → 14 (down)"]);
    for (up, down, expected) in [
        (32, 60, "32 / 60 → 32 (up)"), (33, 60, "33 / 60 → 60 (down)"),
        (33, 1, "33 / 1 → 33 (up)"), (16, 16, "16 / 16 → 16 (both)"),
    ] {
        hw.set_dword(BASE + DDR_IO_DQ_DRIVE_COMP, up | (down << 9));
        assert_eq!(read()[0], expected);
    }
    hw.set_dword(BASE + DDR_IO_DQ_DRIVE_COMP, ALL_ONES_DWORD);
    assert_eq!(read()[0], EM_DASH);
}

#[test]
fn compensation_history_shares_samples_and_recovers_after_a_failed_read() {
    let hardware = FakeHardware::new().with_dword(BASE + 0x3a00, 0x5c93_a215).install();
    let rows = phy_compensation_rows(BASE);
    let time = Arc::new(Mutex::new(Instant::now()));
    let clock = time.clone();
    let sensors = compensation_sensors(BASE, &rows, move || *clock.lock().unwrap());
    assert_eq!(sensors.len(), 25);
    let read = |name| read_value(sensors.iter().find(|r| r.name == name).unwrap(), None, NOT_AVAILABLE);
    hardware.clear_log();
    assert_eq!(read("DQ Drive Pull-up Code Live"), "21");
    hardware.set_dword(BASE + 0x3a00, ALL_ONES_DWORD);
    assert_eq!(read("DQ Drive Pull-down Code Live"), "17");
    assert_eq!(read("DQ Drive Down Minus Up Live"), "-4");
    assert_eq!(read("DQ Slew Compensation Code Live"), "9");
    assert_eq!(hardware.phys_reads(), vec![BASE + 0x3a00]);
    *time.lock().unwrap() += Duration::from_millis(30);
    assert_eq!(read("DQ Drive Pull-up Code Live"), EM_DASH);
    assert_eq!(read("DQ Drive Down Minus Up Live"), EM_DASH);
    hardware.set_dword(BASE + 0x3a00, 0);
    *time.lock().unwrap() += Duration::from_millis(30);
    assert_eq!(read("DQ Drive Pull-up Code Live"), "0");
    hardware.set_dword(BASE + 0x3a00, 63 << 9);
    *time.lock().unwrap() += Duration::from_millis(30);
    assert_eq!(read("DQ Drive Down Minus Up Live"), "63");
}

#[test]
fn phy_compensation_uses_kaby_lake_drive_slew_and_vref_fields() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + 0x3a00, 0x5c93_a215)
        .with_dword(BASE + 0x3a04, 0x4d20_a199)
        .with_dword(BASE + 0x3a08, 0x045d_a14e)
        .with_dword(BASE + 0x3a0c, ALL_ONES_DWORD)
        .with_dword(BASE + 0x3a10, 0x021c_98ae)
        .with_dword(BASE + 0x3a14, 0xf007_4fa0)
        .with_dword(BASE + 0x3a18, 0x040a_0e96)
        .with_dword(BASE + 0x3a1c, 0x1160_e7d4)
        .with_dword(BASE + 0x3a24, 0x6a51_8154)
        .with_dword(BASE + 0x74, 0x5d0a_e51c)
        .install();
    let rows = phy_compensation_rows(BASE);
    let read = |name| read_value(rows.iter().find(|row| row.name == name).unwrap(), None, NOT_AVAILABLE);
    assert_eq!(read("DQ Drive Pull-up Code"), "21");
    assert_eq!(read("DQ Up / Down / Vref"), "21 / 17 / -7");
    assert_eq!(read("Command Up / Down / Vref"), "26 / 23 / 0");
    assert_eq!(read("Control Up / Down / Vref"), EM_DASH);
    assert_eq!(read("Clock Up / Down / Vref"), "19 / 14 / -1");
    assert_eq!(read("DQ ODT Up / Down / Vref"), "25 / 19 / 14");
    assert_eq!(read("DQ Drive Pull-down Code"), "17");
    assert_eq!(read("DQ Slew Compensation Code"), "9");
    assert_eq!(read("DQ Drive Vref Code"), "-7");
    assert_eq!(read("DQ Tx Clock Output Code"), "23");
    assert_eq!(read("Command TCO Candidate"), "5");
    assert_eq!(read("Control TCO Candidate"), NOT_AVAILABLE);
    assert_eq!(read("Clock TCO Candidate"), "5");
    hardware.set_dword(BASE + 0x3a0c, (1 << 12) | (42 << 6) | 63);
    assert_eq!(read("Control TCO Candidate"), "42");
    hardware.set_dword(BASE + 0x3a0c, ALL_ONES_DWORD);
    assert_eq!(read("DQ ODT Pull-up Code"), "25");
    assert_eq!(read("DQ ODT Pull-down Code"), "19");
    assert_eq!(read("DQ ODT Vref Code"), "14");
    assert_eq!(read("DQ Static ODT"), "Enabled");
    assert_eq!(read("DQ Fixed ODT Offset"), "Enabled");
    assert_eq!(read("DQ Fixed ODT Delta Code"), "-6");
    assert_eq!(read("DQ Fixed ODT Check"), "-6 / -6 (Match)");
    hardware.set_dword(BASE + DDR_IO_DQ_ODT_COMP, (24 << 26) | 25);
    assert_eq!(read("DQ Fixed ODT Check"), "-1 / -6 (Differs)");
    hardware.set_dword(BASE + DDR_IO_DQ_ODT_COMP, ALL_ONES_DWORD);
    assert_eq!(read("DQ Fixed ODT Check"), EM_DASH);
    hardware.set_dword(BASE + DDR_IO_DQ_ODT_COMP, 0x4d20_a199);
    assert_eq!(read("Command Drive Pull-up Code"), "26");
    assert_eq!(read("Command Drive Pull-down Code"), "23");
    assert_eq!(read("Clock Drive Pull-up Code"), "19");
    assert_eq!(read("Clock Drive Pull-down Code"), "14");
    assert_eq!(read("Clock Drive Vref Code"), "-1");
    assert_eq!(read("Control Drive Pull-up Code"), NOT_AVAILABLE);
    assert_eq!(read("Control Slew Control Code"), "3");
    assert_eq!(read("DQ Slew DLL Lock"), "Cycle, 7 stages");
    assert_eq!(read("Command Slew DLL Lock"), "Cycle, 5 stages");
    assert_eq!(read("Control Slew DLL Lock"), "Phase, 4 stages");
    assert_eq!(read("Clock Slew DLL Lock"), "Cycle, 5 stages");
    assert_eq!(read("VSSHi Pull-up Vref Code"), "20");
    assert_eq!(read("VSSHi VT Offset Code"), "31");
    assert_eq!(read("VSSHi VT Slope A Code"), "4");
    assert_eq!(read("VSSHi VT Slope B Code"), "3");
    assert_eq!(read("VSSHi Pull-up Multiplier"), "48");
    assert_eq!(read("VSSHi Pull-down Multiplier"), "17");
    assert_eq!(read("VSSHi Target Code"), "20");
    assert_eq!(read("VSSHi High BW Divider Code"), "1");
    assert_eq!(read("VSSHi Low BW Divider Code"), "1");
    assert_eq!(read("VSSHi Sample Divider Code"), "0");
    assert_eq!(read("VSSHi Loop Mode"), "Closed loop");
    assert_eq!(read("VSSHi Bandwidth Error Code"), "2");
    assert_eq!(read("VSSHi Panic Driver"), "Enabled");
    assert_eq!(read("VSSHi Panic Voltage Code"), "4");
    assert_eq!(read("VSSHi Gain Boost"), "Enabled");
    assert_eq!(read("VSSHi Output Code"), "106");
    assert_eq!(read("Vref High BW Divider Code"), "0");
    assert_eq!(read("Vref Low BW Divider Code"), "3");
    assert_eq!(read("Vref Sample Divider Code"), "1");
    assert_eq!(read("Vref Loop Mode"), "Closed loop");
    assert_eq!(read("Vref Low BW Error Code"), "1");
    assert_eq!(read("Vref High Bandwidth"), "Enabled");
    assert_eq!(read("Vref VT Slope A Code"), "5");
    assert_eq!(read("Vref VT Slope B Code"), "6");
    assert_eq!(read("Vref VT Offset Code"), "2");
    assert_eq!(read("Vref Output Code"), "93");
    assert_eq!(read("DQ SComp Code Live"), "9 / 9 / +0");
    hardware.set_dword(BASE + 0x3a00, 6 << 20);
    assert_eq!(read("DQ SComp Code Live"), "6 / 9 / -3");
    hardware.set_dword(BASE + 0x3a00, 12 << 20);
    assert_eq!(read("DQ SComp Code Live"), "12 / 9 / +3");
    assert_eq!(read("Control SComp Code Live"), EM_DASH);
    assert_eq!(read("Control Up / Down Change"), EM_DASH);
    hardware.set_dword(BASE + 0x3a0c, 33);
    assert_eq!(read("Control SComp Code Live"), "33 / 33 / +0");
    assert_eq!(read("Control Up / Down Change"), "+0 / +0");
    assert_eq!(read("Command Up / Down Change"), "+0 / +0");
    hardware.set_dword(BASE + DDR_IO_COMMAND_COMP, ALL_ONES_DWORD);
    assert_eq!(read("Command Up / Down Change"), EM_DASH);
    hardware.set_dword(BASE + DDR_IO_COMMAND_COMP, (23 << 12) | (27 << 18));
    assert_eq!(read("Command Up / Down Change"), "-3 / +4");
    assert_eq!(read("Control Up / Down Change"), "+0 / +0");
    hardware.set_dword(BASE + 0x74, 1 << 7);
    hardware.set_dword(BASE + 0x3a24, 1 << 13);
    hardware.set_dword(BASE + 0x3a14, 0x3f0);
    assert_eq!(read("Vref Loop Mode"), "Open loop");
    assert_eq!(read("Vref High Bandwidth"), "Disabled");
    assert_eq!(read("VSSHi Loop Mode"), "Open loop");
    assert_eq!(read("DQ Fixed ODT Delta Code"), "Inactive");
    assert_eq!(read("DQ Fixed ODT Check"), "Inactive");
    hardware.set_dword(BASE + 0x74, ALL_ONES_DWORD);
    assert_eq!(read("Vref Output Code"), NOT_AVAILABLE);
}

#[test]
fn rank_occupancy_compares_trained_slots_with_dimm_geometry() {
    let hardware = FakeHardware::new()
        .with_dword(BASE + RANK_OCCUPANCY, 0x1f)
        .with_dword(BASE + CHANNEL_STRIDE + RANK_OCCUPANCY, 0b0001)
        .install();
    let bases = [Some(BASE), Some(BASE + CHANNEL_STRIDE)];
    let rows = rank_occupancy_rows(bases, [[2, 2], [0, 1]]);
    let [occupancy, check] = &rows;
    let read = |row, channel| read_value(row, Some(channel), NOT_AVAILABLE);
    assert_eq!(read(occupancy, Channel::A), "DIMM 0 R0, DIMM 0 R1, DIMM 1 R0, DIMM 1 R1");
    assert_eq!(read(check, Channel::A), "Matches DIMM geometry");
    assert_eq!(read(occupancy, Channel::B), "DIMM 0 R0");
    assert_eq!(read(check, Channel::B), "Differs from DIMM geometry");
    hardware.set_dword(BASE + CHANNEL_STRIDE + RANK_OCCUPANCY, 0b0100);
    assert_eq!(read(occupancy, Channel::B), "DIMM 1 R0");
    assert_eq!(read(check, Channel::B), "Matches DIMM geometry");
    let [_, no_geometry] = rank_occupancy_rows(bases, [[2, 2], [0, 0]]);
    assert_eq!(read(&no_geometry, Channel::B), EM_DASH);
    hardware.set_dword(BASE + RANK_OCCUPANCY, ALL_ONES_DWORD);
    assert_eq!(read(occupancy, Channel::A), NOT_AVAILABLE);
    assert_eq!(read(check, Channel::A), EM_DASH);
}

#[test]
fn dram_traffic_rows_share_the_same_samples_and_keep_missing_counters_independent() {
    let mut hardware = FakeHardware::new().with_dword(BASE + MC_BIOS_DATA, 9);
    for offset in DRAM_TRAFFIC_REGISTERS {
        hardware = hardware.with_dword(BASE + offset, 0);
    }
    let hardware = hardware.install();
    let start = Instant::now();
    let time = Arc::new(Mutex::new(start));
    let clock = Arc::clone(&time);
    let ddr = Some(MemoryClock::Mrc(9));
    let dual = MemoryLayout { capacity: [4, 4], populated_slots: 2 };
    let rows = dram_traffic_rows(BASE, ddr, Some(dual), move || *clock.lock().unwrap());
    let read = |name| read_value(rows.iter().find(|row| row.name == name).unwrap(), None, NOT_AVAILABLE);
    assert_eq!(read("Theoretical DRAM Bandwidth"), "38.40 GB/s");
    assert_eq!(read("DRAM Total Bandwidth"), EM_DASH);
    assert_eq!(read("Memory Controller Command Rate"), EM_DASH);

    *time.lock().unwrap() = start + Duration::from_secs(1);
    for (offset, count) in DRAM_TRAFFIC_REGISTERS.into_iter().zip([50_000_000, 25_000_000, 4_000_000, 2_000_000, 0, 80_000_000, 49_152]) {
        hardware.set_dword(BASE + offset, count);
    }
    assert_eq!(read("DRAM Write Bandwidth"), "1.60 GB/s");
    hardware.clear_log();
    assert_eq!(read("DRAM Read Bandwidth"), "3.20 GB/s");
    assert_eq!(read("DRAM Total Bandwidth"), "4.80 GB/s");
    assert_eq!(read("DRAM Read CAS Rate"), "50.00 MCAS/s");
    assert_eq!(read("DRAM Write CAS Rate"), "25.00 MCAS/s");
    assert_eq!(read("DRAM Power (RAPL)"), "3.00 W");
    assert_eq!(read("DRAM Energy per Byte"), "625.00 pJ/B");
    assert_eq!(read("DRAM Read Share"), "66.67 %");
    assert_eq!(read("DRAM Write Share"), "33.33 %");
    assert_eq!(read("CPU Request Share"), "66.67 %");
    assert_eq!(read("I/O Request Share"), "33.33 %");
    assert_eq!(read("iGPU Request Share"), "0.00 %");
    assert_eq!(read("DRAM Bandwidth Utilization"), "12.50 %");
    assert_eq!(read("Read Bandwidth Utilization"), "8.33 %");
    assert_eq!(read("Write Bandwidth Utilization"), "4.17 %");
    assert_eq!(read("DRAM Bandwidth Basis"), "2400.00 MT/s");
    assert_eq!(read("Total DRAM Requests"), "6.00 Mreq/s");
    assert_eq!(read("Memory Controller Command Rate"), "80.00 Mcmd/s");
    assert!(hardware.log().is_empty());

    *time.lock().unwrap() = start + Duration::from_secs(2);
    hardware.set_dword(BASE + DRAM_TRAFFIC_REGISTERS[0], 100_000_000);
    hardware.set_dword(BASE + DRAM_TRAFFIC_REGISTERS[1], ALL_ONES_DWORD);
    hardware.set_dword(BASE + DRAM_ENERGY_STATUS, 65_536);
    assert_eq!(read("DRAM Power (RAPL)"), "1.00 W");
    assert_eq!(read("DRAM Energy per Byte"), EM_DASH);
    assert_eq!(read("DRAM Total Bandwidth"), EM_DASH);
    assert_eq!(read("DRAM Read Share"), EM_DASH);
    assert_eq!(read("DRAM Write Share"), EM_DASH);
    assert_eq!(read("CPU Request Share"), EM_DASH);
    assert_eq!(read("I/O Request Share"), EM_DASH);
    assert_eq!(read("iGPU Request Share"), EM_DASH);
    assert_eq!(read("DRAM Read Bandwidth"), "3.20 GB/s");
    assert_eq!(read("Read Bandwidth Utilization"), "8.33 %");
    assert_eq!(read("Write Bandwidth Utilization"), EM_DASH);
    assert_eq!(read("Memory Controller Command Rate"), "0.00 Mcmd/s");
    *time.lock().unwrap() = start + Duration::from_secs(6);
    assert_eq!(read("DRAM Read Bandwidth"), EM_DASH);

    let single = MemoryLayout { capacity: [4, 0], populated_slots: 1 };
    let rows = dram_traffic_rows(BASE, ddr, Some(single), Instant::now);
    let peak = rows.iter().find(|row| row.name == "Theoretical DRAM Bandwidth").unwrap();
    assert_eq!(read_value(peak, None, NOT_AVAILABLE), "19.20 GB/s");
    let unknown = dram_traffic_rows(BASE, ddr, None, Instant::now);
    assert!(unknown.iter().all(|row| row.name != "DRAM Bandwidth Utilization"));
}

#[test]
fn bandwidth_basis_tracks_live_ratio_and_skips_unstable_intervals() {
    let hw = FakeHardware::new()
        .with_dword(BASE + SA_PERFORMANCE_STATUS, 18)
        .with_dword(BASE + 0x5050, 0)
        .with_dword(BASE + 0x5054, 0)
        .install();
    let start = Instant::now();
    let time = Arc::new(Mutex::new(start));
    let tick = Arc::clone(&time);
    let layout = Some(MemoryLayout { capacity: [4, 8], populated_slots: 2 });
    let rows = dram_traffic_rows(BASE, Qclk::from_status(18).map(MemoryClock::SystemAgent), layout, move || *tick.lock().unwrap());
    let read = |name| read_value(rows.iter().find(|r| r.name == name).unwrap(), None, NOT_AVAILABLE);
    let poll = |seconds, status| {
        *time.lock().unwrap() = start + Duration::from_secs(seconds);
        hw.set_dword(BASE + SA_PERFORMANCE_STATUS, status);
        hw.set_dword(BASE + 0x5050, seconds as u32 * 50_000_000);
        [read("Theoretical DRAM Bandwidth"), read("DRAM Bandwidth Utilization"), read("DRAM Total Bandwidth")]
    };
    assert_eq!(poll(0, 18), ["38.40 GB/s", EM_DASH, EM_DASH]);
    assert_eq!(poll(1, 0x80 | 20), ["32.00 GB/s", EM_DASH, "3.20 GB/s"]);
    assert_eq!(poll(2, 0x80 | 20), ["32.00 GB/s", "10.00 %", "3.20 GB/s"]);
    assert_eq!(poll(3, ALL_ONES_DWORD), [EM_DASH, EM_DASH, "3.20 GB/s"]);
    assert_eq!(poll(4, 18), ["38.40 GB/s", EM_DASH, "3.20 GB/s"]);
    assert_eq!(poll(5, 18), ["38.40 GB/s", "8.33 %", "3.20 GB/s"]);
    let firmware = dram_traffic_rows(BASE, Some(MemoryClock::Smbios(2133)), layout, Instant::now);
    let basis = firmware.iter().find(|r| r.name == "DRAM Bandwidth Basis").unwrap();
    assert!(basis.label().contains("SMBIOS estimate"));
    assert_eq!(read_value(basis, None, NOT_AVAILABLE), "2133.00 MT/s");
}

#[test]
fn dram_energy_ratio_skips_idle_missing_and_stale_intervals() {
    let hw = FakeHardware::new()
        .with_dword(BASE + 0x5050, 0)
        .with_dword(BASE + 0x5054, 0)
        .with_dword(BASE + DRAM_ENERGY_STATUS, 0)
        .install();
    let start = Instant::now();
    let time = Arc::new(Mutex::new(start));
    let clock = Arc::clone(&time);
    let rows = dram_traffic_rows(BASE, None, None, move || *clock.lock().unwrap());
    let ratio = rows.iter().find(|r| r.name == "DRAM Energy per Byte").unwrap();
    let poll = |seconds, count, energy| {
        *time.lock().unwrap() = start + Duration::from_secs(seconds);
        hw.set_dword(BASE + 0x5050, count);
        hw.set_dword(BASE + DRAM_ENERGY_STATUS, energy);
        read_value(ratio, None, NOT_AVAILABLE)
    };
    assert_eq!(poll(0, 0, 0), EM_DASH);
    assert_eq!(poll(1, 0, 16384), EM_DASH);
    assert_eq!(poll(2, 1_000_000, 16384), EM_DASH);
    assert_eq!(poll(3, 2_000_000, ALL_ONES_DWORD), EM_DASH);
    assert_eq!(poll(4, 3_000_000, 0), EM_DASH);
    assert_eq!(poll(5, 28_000_000, 16384), "625.00 pJ/B");
    assert_eq!(poll(9, 53_000_000, 32768), EM_DASH);
    assert_eq!(poll(10, 78_000_000, 49152), "625.00 pJ/B");
}

#[test]
fn dram_counter_rate_handles_one_wrap_and_expires_stale_samples() {
    assert_eq!(dram_counter_rate(u32::MAX - 1, 2, Duration::from_secs(1)), Some(4.0));
    assert_eq!(dram_counter_rate(0, 25_000_000, Duration::from_millis(500)), Some(50_000_000.0));
    assert_eq!(dram_counter_rate(0, 25_000_000, Duration::from_secs(4)), None);
    assert_eq!(dram_counter_rate(0, 25_000_000, Duration::ZERO), None);
}
