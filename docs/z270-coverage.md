# Finding newer Intel readings on Z270

This comparison covers the Viewer layouts for Z690/Z790 (LGA1700) and Z890 (LGA1851). The Z270 sample came from a STRIX Z270E GAMING with BIOS 1302, i5-7600K and DDR4-2400 in A2 and B2. The entries below describe readouts. Viewer does not program these timings.

## Where to look

| Newer layout | Z270 reading | Interpretation |
| --- | --- | --- |
| tCWL_MR | Timings → tCWL (DRAM) | Per-channel MR2 shadow. The sample showed 14 DCLK alongside controller tCWL of 13. |
| tCL_MR, CAS Latency | Timings → tCL and Training → MR0 CL from IMC | Controller CL15 gives a possible MR0 encoding. |
| tRTP, tWR_MR, tRTP_MR | Timings → tRTP (tRDPRE) and Controller WR/RTP MR0 Encoding | The controller values corresponded to code 4 (18 / 9) on both channels. Check the burst assumptions under Training. |
| tCCD, tCCD_L_MR | Timings → tCCD_S/L and the last MR6 command | The controller minimum and the retained rank 2 byte 7 command both gave 6 DCLK for long spacing. Other bytes remain unknown. |
| tRFC2 | Timings → SPD tRFC2 | DIMM specification at the selected clock. The programmed refresh timing has its own tRFC row. |
| RTT Nom, RTT Park | Training → BIOS DIMM init references and RTT Park estimate | BIOS defaults or estimates. The separate RTT WR field comes from the MR2 shadow. |
| CRC Error Clear, CA Parity Err Status, Temp Ctrl Refresh | Training → staged DDR4 commands | Requires a matching MR5 or MR4 command. Both channel buffers held short ZQCS in this sample. No DRAM error status can be inferred. |
| DQ, Cmd, Ctl and Clk Vref Up / Dn | Training → drive and ODT Vref codes | Shared codes on this controller. Separate pull-up and pull-down compensation codes are available for drive strength. |
| Data, CMD, CLK and CTL Drv Up / Dn, SComp | Training → drive and slew compensation, Sensors → live codes | Search using the short names for individual codes. Compare code values within the same platform. |
| Refresh HP WM, Refresh Panic WM, Refresh Interval | IMC → refresh thresholds and stagger interval | Check Timings for the calculated cadence and maximum interval. |
| Power Down Enable, Self Refresh | IMC → active and precharge power down, self-refresh | Use the individual enables. The timing windows are calculated bounds. |
| RTL MC0/MC1 CHA/CHB R0–R7 | RTL → DIMM and rank rows, Leveling | One controller. A and B are side by side. The installed pair used R2 on each channel. |
| IMC Frequency, RING, BCLK | Memory clock, Ring Clock, BCLK | MCLK and System Agent Clock describe different domains. Avoid inferring a newer gear ratio. |
| VCCSA, DRAM VDD, channel voltages | Voltages → CPU VCCSA, DRAM, Rail History | The board DRAM measurement is shared. Per-slot comparisons use that same sample. |
| GPU sensors | Sensors → GPU 0 and GPU 1 | Each adapter has separate clocks, temperature, utilization, VRAM and power readings. Fan target is a request. |

Search Timings or Training for `tCL_MR`, `tWR_MR`, `tRTP_MR` or `tCCD_L_MR` to find related controller calculations even when the command buffer changes. Advanced details explain the relationship. Clear any active source filter to include estimates.

## Layout audit

Counts use distinct nonempty row names per tab from the [expected layouts](../crates/rochviewer/src/intel/intel_timings/expected). The union counts each name once per tab. The last column counts names that match a Z270 row name or display label on that tab, ignoring case, across 1,384 sampled rows. This measures naming overlap only. A match can be a boot reference, an unavailable value or a calculation. Renamed fields, dynamic rank labels and separate UI panels can give zero matches even when the data is present.

| Tab | 1700 DDR4 | 1700 DDR5 | 1851 | Union | Same name on Z270 |
| --- | ---: | ---: | ---: | ---: | ---: |
| System Info | 41 | 42 | 41 | 44 | 39 |
| SPD | 2 | 2 | 2 | 2 | 0 |
| Summary | 1 | 1 | 1 | 1 | 0 |
| CPU | 3 | 3 | 3 | 3 | 0 |
| Timings | 75 | 78 | 78 | 81 | 55 |
| Training | 54 | 109 | 72 | 149 | 44 |
| IMC | 94 | 48 | 74 | 95 | 17 |
| RTL | 32 | 32 | 32 | 32 | 0 |
| Voltages | 6 | 18 | 26 | 28 | 4 |
| Sensors | 33 | 31 | 41 | 41 | 9 |

## Names requiring translation or additional evidence

The list groups unmatched names by whether they appear in the LGA1700 DDR4 layout. DDR5 only describes the reference layouts sampled here. The RTL naming pattern above covers all 32 RTL entries. Use this list to check for overlooked equivalents when adding support. A newer field name alone cannot establish a Z270 register offset or bit range.

| Tab | Reference layouts | Names |
| --- | --- | --- |
| System Info | Includes DDR4 | UCLK, PSF0 PLL, Gear Mode, Cores, CPU Package |
| SPD | Includes DDR4 | Memory Capacity, Channels |
| Summary | Includes DDR4 | Uncore |
| CPU | Includes DDR4 | IMC Frequency, BCLK, RING |
| Timings | Includes DDR4 | tWR_MR, tRTP, tRTP_MR, tRFCpb, tRFM, tREFSBRD, tZQCAL, TRPab_EXT, tCSH, tCSL, tCA2CS, tOSCO, tPREMRR, tMRRMRW, tMRR, tCKCKEH, tPPD, tSR, tCCD, tCWL_MR, tCCD_L_MR |
| Timings | DDR5 only | tCL_MR, Refresh Mode, tRFC2, tCCD_L_WR, tCCD_L_WR2 |
| Training | Includes DDR4 | RTT Park, ODT FINETUNE, ODT Write Early ODT, Add tCWL, Dec tCWL, RTT Nom, CAS Latency, CRC Error Clear, CA Parity Err Status, Temp Ctrl Refresh |
| Training | DDR5 only | RTT Nom Rd, RTT Nom Wr, RTT Park Dqs, RTT Loopback, CA ODT Group A, CS ODT Group A, CK ODT Group A, CA ODT Group B, CS ODT Group B, CK ODT Group B, Pull Up Drv, Pull Down Drv, DQ VREF 0, DQ VREF 1, DQ VREF 2, DQ VREF 3, CA VREF, CS VREF, ODTL WR ON, ODTL WR OFF, ODTL WR NT ON, ODTL WR NT OFF, ODTL RD NT ON, ODTL RD NT OFF, DFE Tap 1 Enable, DFE Tap 1 Bias, DFE Tap 2 Enable, DFE Tap 2 Bias, DFE Tap 3 Enable, DFE Tap 3 Bias, DFE Tap 4 Enable, DFE Tap 4 Bias, DFE Gain Enable, DFE Gain, N-Mode, MPSM, CS Assertion Duration, Device 15 MPSM, Internal Write Timing, Write Leveling LB, Write Leveling UB, Minimum Refresh Rate, TUF, Read DQS Offset Timing, DQS Interval Timer RT, Allow 2cyc B2B LPDDR, CMD Stretch, N:1 Ratio, Write 0, Multi-Cycle Command, Read Preamble Training, Read Postamble, Write Postamble, ECS Mode, ECS Reset Counter, ECS Counts, ECS Error Register Index, PBR Disable, PBR OOO Disable, PBR Disable On Hot, PBR Exit On Idle, Refresh ABR Release, Refresh HP WM, Refresh Panic WM, Count tREFI While Ref Disabled, HP Refresh On MRS, Self Refresh Exit Debits, Raise Block Wait, Refresh Interval, Refresh Stagger, Refresh Stagger Mode, Stolen Refresh, Refresh Type Display, tREFI Pulse Stagger, Wake Up On HPM, Power Down, Error Correction, Self Refresh, Row Hammer, Page Close Idle Timeout, Idle Length, Power Down Latency, Power Down Length, Self Refresh Latency, Self Refresh Length, CKE Valid Length, CKE Valid Enable, Idle Enable, Power Down Enable, Self Refresh Enable, Add 1 QCLK Delay, Wide Range, Package Output Driver Test Mode, Refresh Interval Rate Indicator, SRX/NOP Clock-Sync Support |
| IMC | Includes DDR4 | Dq Vref Up, Dq Vref Dn, Dq Odt Vref Up, Dq Odt Vref Dn, Cmd Vref Up, Cmd Vref Dn, Ctl Vref Up, Ctl Vref Dn, Clk Vref Up, Clk Vref Dn, CkeCs Vref Up, RX VREF, QX Count, DLL Code PI, DLL Code WL, BWSEL Low Threshold, DCC Control Code, Receive Enable PI, VTT ODT, VSS ODT, VDDQ ODT, Weak Lock End Delay, SCR DLL Enable Timer, SCR PI Enable Timer, Data Drv Up, Data Drv Dn, Data ODT Up, Data ODT Dn, Data VssHiFFdq, CMD Drv Up, CMD Drv Dn, CMD SComp, CMD VssHiFF, CLK Drv Up, CLK Drv Dn, CLK SComp, CLK VssHiFF, CTL Drv Up, CTL Drv Dn, CTL SComp, CTL VssHiFF, CTL CkeCsUp, CMD SlewStatlegen, SComp Code Live, SComp Common Bonus, DQ VREF, CMD Stretch, Write 0, Multi-Cycle Command, PBR Disable, PBR OOO Disable, PBR Disable On Hot, PBR Exit On Idle, Refresh ABR Release, Refresh HP WM, Refresh Panic WM, Count tREFI While Ref Disabled, HP Refresh On MRS, Self Refresh Exit Debits, Raise Block Wait, Refresh Interval, Refresh Type Display, tREFI Pulse Stagger, Wake Up On HPM, Idle Length, Power Down Latency, Power Down Length, Self Refresh Latency, Self Refresh Length, CKE Valid Length, CKE Valid Enable, Idle Enable, Power Down Enable, Self Refresh Enable, Add 1 QCLK Delay, Self Refresh, Row Hammer |
| IMC | DDR5 only | Allow 2cyc B2B LPDDR |
| Voltages | Includes DDR4 | VDDQ TX snapshot, CPU AUX snapshot |
| Voltages | DDR5 only | VDD2 snapshot, CHA VDD, CHA VDDQ, CHA VPP, CHA VIN, CHA 1.8V output, CHA 1.0V output, CHB VDD, CHB VDDQ, CHB VPP, CHB VIN, CHB 1.8V output, CHB 1.0V output, DLVR Vcore snapshot, VCCSA snapshot, CPU SA (VRM) snapshot, VTT snapshot, VCCIO snapshot, CPU VNNAON snapshot, DRAM VDD snapshot, DRAM VDDQ snapshot, DRAM VPP snapshot |
| Sensors | Includes DDR4 | Bus Clock, Ring/LLC Clock, MCLK, UCLK, DRAM Frequency, VRM Temp, CPU Temp, Core Max, CPU Socket Temp, System Temp, DLVR Vcore, CPU SA (VRM), VDDQ TX, CPU AUX, GPU Clock, GPU Memory Clock, GPU Video Clock, GPU Core Voltage, GPU Temperature, GPU Fan PWM, GPU Utilization, GPU Board Power (TBP), GPU Board Power Limit, GPU Memory Used |
| Sensors | DDR5 only | VDD2, VCCSA, VTT, VCCIO, CPU VNNAON, DRAM VDD, DRAM VDDQ, DRAM VPP |

The main remaining evidence gaps are direct DRAM MR0, MR1 and MR3–6 state, controller-specific PHY controls, per-bank refresh policy and independent rail measurements. For new mappings, verify the register definition, channel and rank scope, and behavior on absent channels before exposing a value. See [Z270 validation notes](z270.md) for source restrictions.
