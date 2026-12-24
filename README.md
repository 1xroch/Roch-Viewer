# Roch Viewer 1.2.1

A read-only tool for memory timings, hardware details and live telemetry on Intel and AMD, on Windows and Linux. Built in Rust, with customizable themes and Summary layouts.

![Roch Viewer 1.2.0 showing DDR4-2400 timings on a STRIX Z270E GAMING](assets/screenshots/z270-summary.png)

## What's new in 1.2.1

- **Intel X299 (LGA2066) support:** quad-channel DDR4 timings for Skylake-X and Cascade Lake-X, with SPD, package and DRAM power, and the MSI X299 PRO's voltages, temperatures and fans.
- **Pick a memory stick:** Summary, Timings, IMC and SPD show the stick you select, with its own RTL and IOL.
- **RTT and VREF on X299:** RTT WR, NOM and PARK and the VREF DQ steps your BIOS last trained with, plus FSB:DRAM and CAS latency in ns.
- **Fixes:** the X299 PRO's sensor chip is read with the right protocol, and Radeon cards on X299 show their PCIe link, Resizable BAR and bus address.


## What's new in 1.2.0

- **Intel Z270 DDR4 support:** controller timings, SPD comparison, rank/byte training, DDR4 MR2/MR6 comparisons, board voltages, rail history, and multi-GPU NVIDIA readings.
- **Per-tab window sizes & tighter defaults:** set custom width and height per tab in Settings, with more compact default layouts for Summary, Training, RTL, and Voltages.
- **Configurable screenshot folder:** choose, open, or reset the screenshot save directory in Settings.
- **Motherboard-focused Telemetry & titlebar fix:** Telemetry cleanly shows all motherboard sensors (leaving full GPU/system monitoring to Roch Monitor), and fixed the dark/light titlebar flash when opening Telemetry or Advanced windows.
- **GPU Info parity & performance:** aligned GPU System Info rows with Roch GPU, made startup and tab switching significantly faster (instant same-frame resize/repaint, lock-free snapshots, CPUID+SMBIOS detection), and trimmed idle CPU/RAM usage and binary size.

## Supported platforms

| Platform | Memory | Windows | Linux |
| --- | --- | --- | --- |
| Intel LGA1851 (Z890) | DDR5 | Yes | Yes, tested on hardware |
| Intel LGA1700 (Z690/Z790) | DDR5 and DDR4 | Yes | Yes, not yet tested on hardware |
| [Intel Z270](docs/z270.md) with Skylake or Kaby Lake | DDR4 | Tested on STRIX Z270E with i5-7600K | Hardware validation pending |
| Intel X299 (LGA2066) with Skylake-X or Cascade Lake-X | DDR4 | Tested on MSI X299 PRO with i9-10900X | Tested on the same machine, except the board's sensors read directly from the chip |
| AMD AM5 (Ryzen 9000, with Ryzen 7000 experimental) | DDR5 | Yes | Yes, not yet tested on hardware |

Linux hardware testing so far covers LGA1851 and X299.

## Z270 on Windows

These screenshots show a Core i5-7600K and two 4 GB DDR4 modules on a STRIX Z270E GAMING running BIOS 1302. The Summary shows two write latencies. The controller uses 13 clocks and the DRAM MR2 shadow reports 14.

### DDR4 mode registers

Open **Timings → MR comparison** to compare the controller with the MR2 shadow and the last retained MR6 command. The calculated MR codes show how the timings would be encoded. They do not confirm the current state of each DRAM chip.

![Controller timings, MR2 shadow, retained MR6 command and calculated DDR4 codes](assets/screenshots/z270-mr-comparison.png)

### Board voltages

Open **Voltages → Rail history** and select **Sample now** to compare readings with startup and update the minimum, mean and maximum. Both DIMMs share the board's DRAM voltage reading.

![Z270E voltage changes since startup and statistics for each board rail](assets/screenshots/z270-rail-history.png)

See the [Z270 readout guide](docs/z270.md) for register sources and validation, or [compare Z270 with Z690, Z790 and Z890](docs/z270-coverage.md) to find a setting by its newer Intel name.

## Get started

### Linux

No driver to fetch, and no Rust needed. It needs glibc 2.35 or newer, which means Ubuntu 22.04, Debian 12, Fedora 36 or anything since.

1. Download the `RochViewer-<version>-linux-x86_64.tar.gz` archive from [Releases](https://github.com/1xroch/Roch-Viewer/releases/latest) and unpack it.
2. In the folder it unpacks to, run `./rochviewer install`. That adds it to your launcher and to `~/.local/bin`.
3. Open the viewer and accept the password prompt.

See the [Linux guide](docs/linux.md) for how to stop being asked, what differs from Windows and what has been verified on hardware.

### Windows

Windows 10/11 x64. No Python, .NET or Rust installation needed to run.

1. Download `RochViewer.exe` from [Releases](https://github.com/1xroch/Roch-Viewer/releases/latest).
2. Place the separately obtained [inpoutx64.dll](https://www.highrez.co.uk/downloads/inpout32/) beside `RochViewer.exe`.
3. Open the viewer and accept the administrator prompt.

Readings depend on your hardware, BIOS and driver access. See the [reference](docs/reference.md) for support and driver details.

## Build

On Linux, stable Rust is all it needs. `cargo xtask install` builds it and adds it to your launcher, or `cargo build --release --locked` leaves it at `target/release/RochViewer`.

On Windows, with stable Rust and Visual Studio C++ Build Tools installed:

```powershell
cargo build --release --locked
```

Output: `target\release\RochViewer.exe`. Tests: `cargo test --workspace --locked`.

Created by **Roch Studio / [@1xroch](https://x.com/1xroch)**.

[YouTube](https://www.youtube.com/@MateoPcTech) | [X](https://x.com/1xroch) | [Discord](https://discord.gg/KfzExpKQHB)

[License](LICENSE) · [Credits and third-party notices](THIRD_PARTY_NOTICES.txt) · [Changelog](CHANGELOG.md)
