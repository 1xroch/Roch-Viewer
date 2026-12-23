//! The Summary tab: the About panels across the top, then three bordered
//! timing columns.
//!
//! The first About panel is the identity -- CPU, cores, microcode; board and
//! BIOS -- packed tight so a long board name stays readable, each entry
//! pushed out to the start of the timing column under it where it can be.
//! The second is the clock block, one entry per Summary column, so DRAM
//! Frequency starts where tCL does and ends where its value does.
//!
//! Below them: the primary and secondary timings with the four RTL rows; the
//! tertiary turnarounds (with the PHY rows and the DIMM rails on AM5); and
//! the voltage snapshot followed by the RTT, ODT and RON groups.
//!
//! [`summary_plan`] decides all of that from the rows by name, without
//! drawing; [`show`] measures and paints it.

use std::collections::{BTreeMap, BTreeSet};

use eframe::egui::{self, Color32, Rect, Ui, pos2, vec2};

use rochviewer::display_values::{module_pair_text, summary_compact_ohm};
use rochviewer::platform_profiles::Platform;
use rochviewer::row::Row;

use super::draw::{self, Edge, PANEL_PADX};
use super::layout::{
    AM5_SUMMARY_OMITTED, AM5_SUMMARY_PHY_NAMES, AM5_SUMMARY_TIMING_PRIORITY, INTEL_DDR5_SUMMARY_ADDED,
    INTEL_DDR5_SUMMARY_OMITTED, SUMMARY_ABOUT_LABELS, SUMMARY_BASE_COLUMNS, SUMMARY_COLUMN_TAIL, SUMMARY_DIMM_RAIL_CATEGORIES,
    SUMMARY_SIGNAL_GROUPS, SUMMARY_STATIC_ROWS, SummaryEntry, am5_summary_timing_columns, insert_summary_rows_after,
    intel_summary_timing_columns, row_named, summary_signal_timings, summary_snapshot_voltage_rows, summary_system_memory_blocks,
    summary_system_memory_names,
};
use super::tabs::TabContext;
use super::theme;

/// How a timing-column row reads its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// `_read_compact_value`, dimmed when the row says so.
    Compact,
    /// The signal groups: a dual row as the Training tab shows it.
    Signal,
    /// The AM5 PHY block: always the pair, ohms compacted.
    Dual,
}

/// One line of a Summary timing column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Row { index: usize, label: String, reading: Reading },
    /// Two rows slashed together, or the first alone.
    Rows { label: String, first: Option<usize>, second: Option<usize>, has_second: bool },
    /// One dual row's own A and B.
    Sides { label: String, index: Option<usize> },
    /// A heading in the accent colour; only a custom layout has them.
    Heading { label: String },
    /// An empty line; only a custom layout has them.
    Blank,
}

/// One About entry: the row and the label it shows (empty for none).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AboutPair {
    pub index: usize,
    pub label: String,
}

/// Everything the Summary draws, by row index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SummaryPlan {
    /// The rows packed tight: CPU / Cores / Microcode, Model / BIOS, AGESA.
    pub identity: Vec<Vec<AboutPair>>,
    /// The rows on the Summary columns, a hole as `None`.
    pub aligned: Vec<Vec<Option<AboutPair>>>,
    /// The three timing columns.
    pub columns: Vec<Vec<Line>>,
}

impl SummaryPlan {
    /// Every row the Summary shows, in the order it draws them.
    pub fn row_indices(&self) -> Vec<usize> {
        let mut out = Vec::new();
        out.extend(self.identity.iter().flatten().map(|pair| pair.index));
        out.extend(self.aligned.iter().flatten().flatten().map(|pair| pair.index));
        for line in self.columns.iter().flatten() {
            match line {
                Line::Row { index, .. } => out.push(*index),
                Line::Rows { first, second, .. } => out.extend(first.iter().chain(second.iter()).copied()),
                Line::Sides { index, .. } => out.extend(index.iter().copied()),
                Line::Heading { .. } | Line::Blank => {}
            }
        }
        out
    }
}

/// The rows the About panel draws from, by name.
///
/// The Telemetry copy of a row shares its name and is appended after it, so
/// it would win here and put the Summary on the live refresh. For the static
/// rows the Summary keeps the reading taken once; otherwise the last row of
/// a name wins, as it did when the Python built a dict from the table.
fn about_rows(rows: &[Row]) -> BTreeMap<&'static str, usize> {
    let eligible = summary_system_memory_names();
    let mut by_name: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(name) = eligible.iter().find(|n| **n == row.name) else { continue };
        if SUMMARY_STATIC_ROWS.contains(name) && row.live && by_name.contains_key(name) {
            continue;
        }
        by_name.insert(name, index);
    }
    by_name
}

fn about_label(row: &Row) -> String {
    SUMMARY_ABOUT_LABELS
        .iter()
        .find(|(name, _)| *name == row.name)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| row.label().to_string())
}

fn entry_lines(rows: &[Row], entries: &[SummaryEntry], labels: &BTreeMap<String, String>, reading: Reading) -> Vec<Line> {
    let mut lines = Vec::new();
    for entry in entries {
        match entry {
            SummaryEntry::Name(name) => {
                // Keep the exact requested order; a name with no row is
                // skipped.
                if let Some(index) = row_named(rows, name) {
                    let label = labels.get(name).cloned().unwrap_or_else(|| rows[index].name.clone());
                    lines.push(Line::Row { index, label, reading });
                }
            }
            SummaryEntry::Rows { label, first, second } => {
                let first_index = row_named(rows, first);
                let second_index = second.and_then(|n| row_named(rows, n));
                if first_index.is_some() || second_index.is_some() {
                    lines.push(Line::Rows {
                        label: label.to_string(),
                        first: first_index,
                        second: second_index,
                        has_second: second.is_some(),
                    });
                }
            }
            SummaryEntry::Sides { label, name } => {
                if let Some(index) = row_named(rows, name) {
                    lines.push(Line::Sides { label: label.to_string(), index: Some(index) });
                }
            }
        }
    }
    lines
}

// Keep the source in the label even if the user moves the row to a
// different column in the layout editor. DIMM numbers follow Training.
fn z270_signal_label(row: &Row) -> Option<String> {
    let slot = || row.extra_int("dimm_slot").filter(|s| (0..=1).contains(s));
    match (row.name.as_str(), row.extra_str("mr_source")) {
        ("BIOS MR1 Init Reference RON", Some("bios")) => Some("RON (BIOS)".into()),
        (_, Some("bios")) if row.label() == "MR1 RTT Nom" =>
            Some(format!("RTT NOM D{} (BIOS)", slot()?)),
        (name, Some("estimate")) if name.ends_with("MR5 RTT Park Estimate") =>
            Some(format!("RTT PARK D{} (est.)", slot()?)),
        (_, Some("retained")) if row.extra_bool("mr_word") =>
            Some(format!("Last MR6 R{} B{}", row.extra_int("controller_rank")?, row.extra_int("phy_byte")?)),
        (_, Some("estimate")) if row.extra_int("mr_number") == Some(6) && row.extra_bool("mr_word") =>
            Some(format!("DQ Vref R{} {}Ω (est.)", row.extra_int("controller_rank")?, row.extra_int("dq_drive_ohms")?)),
        ("DQ Static ODT" | "DLL BWSEL", _) => Some(row.name.clone()),
        _ => None,
    }
}

// Training keeps the RZQ divisor and MR5 command bits. Summary has room
// for the resistance. Preserve reserved codes, High-Z and missing values.
fn compact_termination(text: &str) -> String {
    let mut tokens = text.split_whitespace();
    let first = tokens.next().unwrap_or_default();
    let number = if first.starts_with("0x") { tokens.next().unwrap_or_default() } else { first };
    if first.starts_with("0x") && (number.starts_with("R1:") || number.starts_with("R2:"))
        && let Some(percent) = tokens.next().filter(|s| s.ends_with('%'))
    {
        return percent.into();
    }
    if let Ok(ohms) = number.parse::<u16>()
        && tokens.next().is_some_and(|unit| unit == "RZQ" || unit.starts_with("RZQ/"))
    {
        return if ohms == 0 { "Off".into() } else { format!("{ohms} Ω") };
    }
    text.into()
}

/// Build the full-width system strip and dense three-column Summary view.
pub fn summary_plan(rows: &[Row], platform: Platform) -> SummaryPlan {
    let mut plan = SummaryPlan::default();

    let about = about_rows(rows);
    let available: BTreeSet<&str> = about.keys().copied().collect();
    let pair = |name: &str| about.get(name).map(|&index| AboutPair { index, label: about_label(&rows[index]) });
    for (names, aligned) in summary_system_memory_blocks(&available) {
        // An aligned row is laid out on the Summary columns, so its first
        // entry starts where tCL does, its second where tREFI does, and its
        // third where RTT WR does. Every other row packs tight, each entry
        // beginning where the previous value ended.
        if aligned && names.len() > 1 && names.len() <= SUMMARY_BASE_COLUMNS {
            plan.aligned.push(names.iter().map(|name| name.and_then(pair)).collect());
        } else {
            plan.identity.push(names.iter().flatten().filter_map(|name| pair(name)).collect());
        }
    }

    let names: BTreeSet<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    let am5 = names.contains("Gear Down Mode");
    let (mut primary_secondary, tertiary): (Vec<SummaryEntry>, Vec<SummaryEntry>) = if am5 {
        let (first, leftover) = am5_summary_timing_columns(rows);
        (first.iter().map(|n| SummaryEntry::name(n)).collect(), leftover.iter().map(|n| SummaryEntry::name(n)).collect())
    } else {
        let ddr5 = platform == Platform::Lga1700Ddr5;
        intel_summary_timing_columns(
            rows,
            if ddr5 { INTEL_DDR5_SUMMARY_OMITTED } else { &[] },
            if ddr5 || platform == Platform::Z270Ddr4 { INTEL_DDR5_SUMMARY_ADDED } else { &[] },
        )
    };
    // The command rate reads as a timing, so it belongs under tRC rather
    // than in the system strip. Named both ways because the platforms spell
    // the row differently; the one that does not exist here is skipped when
    // the section looks its row up.
    primary_secondary = insert_summary_rows_after(primary_secondary, "tRC", vec![SummaryEntry::name("CR")]);
    if platform == Platform::Z270Ddr4 {
        primary_secondary = insert_summary_rows_after(
            primary_secondary, "tRRD_L", vec![SummaryEntry::name("tCCD_S"), SummaryEntry::name("tCCD_L")],
        );
    }

    // Always pin the precharge/mode/power-down group at the end of column 0
    // so those rows cannot disappear if category filters drift. The order
    // comes from AM5_SUMMARY_TIMING_PRIORITY rather than being written again
    // here, and an omitted row stays omitted.
    let tail: Vec<&str> = AM5_SUMMARY_TIMING_PRIORITY
        .iter()
        .copied()
        .filter(|n| SUMMARY_COLUMN_TAIL.contains(n) && names.contains(n) && !AM5_SUMMARY_OMITTED.contains(n))
        .collect();
    if am5 && !tail.is_empty() {
        primary_secondary.retain(|e| !e.as_name().is_some_and(|n| tail.contains(&n)));
        primary_secondary.extend(tail.iter().map(|n| SummaryEntry::name(n)));
    }

    let none = BTreeMap::new();
    let timing_labels = if platform == Platform::Z270Ddr4 {
        BTreeMap::from([
            ("tCWL".into(), "tCWL (IMC)".into()),
            ("tRC".into(), "tRC bound".into()),
        ])
    } else { BTreeMap::new() };
    let mut tertiary = tertiary;
    if platform == Platform::X299Ddr4 {
        // One value per stick here, not the per-rank table other boards have.
        tertiary.extend([SummaryEntry::name("RTL"), SummaryEntry::name("IOL")]);
    }
    let first = entry_lines(rows, &primary_secondary, &timing_labels, Reading::Compact);
    let mut middle = entry_lines(rows, &tertiary, &none, Reading::Compact);
    let mut third = Vec::new();

    // Dual ChA/ChB PHY block under tertiary; the omitted ones are dropped.
    let phy: Vec<SummaryEntry> = AM5_SUMMARY_PHY_NAMES
        .iter()
        .filter(|n| names.contains(*n) && !AM5_SUMMARY_OMITTED.contains(n))
        .map(|n| SummaryEntry::name(n))
        .collect();
    if am5 && !phy.is_empty() {
        middle.extend(entry_lines(rows, &phy, &none, Reading::Dual));
    }

    let voltage_lines = |indices: &[usize]| -> Vec<Line> {
        let entries: Vec<SummaryEntry> = indices.iter().map(|&i| SummaryEntry::name(&rows[i].name)).collect();
        let labels: BTreeMap<String, String> = indices.iter().map(|&i| {
            let row = &rows[i];
            let label = if platform == Platform::Z270Ddr4 && row.name == "Memory Controller Voltage snapshot" {
                "IMC Voltage"
            } else { row.label() };
            (row.name.clone(), label.to_owned())
        }).collect();
        entry_lines(rows, &entries, &labels, Reading::Compact)
    };
    let mut snapshot = summary_snapshot_voltage_rows(rows);
    // On AM5 the DIMMs' own PMIC rails close the middle column, under
    // tPHYRDL: the middle column is the short one, and the rails are
    // per-module readings rather than the CPU's. The CPU and board rails
    // keep the head of the third column.
    let dimm: Vec<usize> =
        snapshot.iter().copied().filter(|&i| SUMMARY_DIMM_RAIL_CATEGORIES.contains(&rows[i].category.as_str())).collect();
    if !dimm.is_empty() && am5 {
        snapshot.retain(|i| !dimm.contains(i));
        middle.extend(voltage_lines(&dimm));
    }
    if !snapshot.is_empty() {
        third.extend(voltage_lines(&snapshot));
    }
    if platform == Platform::Z270Ddr4 && rows.iter().any(|row| row.category == "DDR4 MR2 Shadow" && row.name == "RTT WR") {
        // Z270 groups write termination with its source register on Training.
        // Keep that provenance there and put it beside ODT on Summary.
        third.extend(entry_lines(rows, &[SummaryEntry::name("RTT WR")], &none, Reading::Signal));
    }
    // Summary keeps the high-level electrical groups: Voltages, RTT, ODT and
    // RON. The IMC VREF levels are on IMC, with the per-device DQ VREF and
    // the rest.
    let signal = summary_signal_timings(rows);
    for group in SUMMARY_SIGNAL_GROUPS {
        for &index in &signal {
            // X299's IMC page repeats the Timings page's terminations.
            let repeated = platform == Platform::X299Ddr4 && rows[index].tab == "IMC";
            if group.contains(&rows[index].category.as_str()) && !repeated {
                third.push(Line::Row { index, label: rows[index].name.clone(), reading: Reading::Signal });
            }
        }
    }
    if platform == Platform::Z270Ddr4 {
        for (index, row) in rows.iter().enumerate() {
            if let Some(label) = z270_signal_label(row) {
                third.push(Line::Row { index, label, reading: Reading::Signal });
            }
        }
        let delays = ["ODT Read Delay", "ODT Write Delay", "ODT Read Duration", "ODT Write Duration"]
            .map(SummaryEntry::name);
        third.extend(entry_lines(rows, &delays, &none, Reading::Dual));
        // One Z270 row already covers both channels. Empty ranks only have
        // placeholder values, so use the presence of a read on either side.
        for (index, row) in rows.iter().enumerate() {
            if row.tab == "RTL" && (row.name.starts_with("RTL DIMM ") || row.name.starts_with("IOL DIMM "))
                && row.a.iter().chain(&row.b).any(|side| side.read.is_some())
            {
                third.push(Line::Row { index, label: row.label().to_owned(), reading: Reading::Dual });
            }
        }
    }
    plan.columns = vec![first, middle];
    if platform != Platform::Z270Ddr4 || !third.is_empty() {
        plan.columns.push(third);
    }
    plan
}

/// The text and colour of one timing-column line.
fn line_value(ctx: &TabContext, line: &Line) -> (String, String, Color32) {
    let palette = ctx.palette;
    match line {
        Line::Row { index, label, reading } => {
            let row = &ctx.rows()[*index];
            if ctx.platform() == Platform::Z270Ddr4 && !ctx.matches_socket(row) {
                return (label.clone(), rochviewer::display_values::EM_DASH.into(), palette.value);
            }
            match reading {
                Reading::Compact => (label.clone(), ctx.compact_value(*index), ctx.value_color(*index)),
                Reading::Signal => {
                    if ctx.platform() == Platform::Z270Ddr4 && row.extra_str("mr_source").is_some() {
                        let value = match (ctx.selected, ctx.values.sides(*index)) {
                            (None, Some((a, b))) => module_pair_text(&compact_termination(&a), &compact_termination(&b)),
                            _ => compact_termination(&ctx.detail_channel_text(*index)),
                        };
                        return (label.clone(), value, palette.value);
                    }
                    let value = if row.is_dual() { ctx.detail_channel_text(*index) } else { ctx.compact_value(*index) };
                    (label.clone(), value, palette.value)
                }
                Reading::Dual => {
                    let value = match (row.is_dual(), ctx.selected) {
                        (true, Some(channel)) => summary_compact_ohm(&ctx.side(*index, channel)),
                        (true, None) => match ctx.values.sides(*index) {
                            Some((a, b)) => module_pair_text(&a, &b),
                            None => ctx.values.text(*index),
                        },
                        (false, _) => summary_compact_ohm(&ctx.compact_value(*index)),
                    };
                    (label.clone(), value, palette.value)
                }
            }
        }
        Line::Rows { label, first, second, has_second } => {
            let read = |index: &Option<usize>| index.map_or_else(|| "N/A".to_string(), |i| ctx.compact_value(i));
            let value = if *has_second { format!("{}/{}", read(first), read(second)) } else { read(first) };
            (label.clone(), value, palette.value)
        }
        Line::Sides { label, index } => {
            let value = match (index, ctx.selected) {
                (None, _) => "N/A".to_string(),
                (Some(i), Some(channel)) => ctx.side(*i, channel),
                (Some(i), None) => match ctx.values.sides(*i) {
                    Some((a, b)) => module_pair_text(&a, &b),
                    None => ctx.values.text(*i),
                },
            };
            (label.clone(), value, palette.value)
        }
        Line::Heading { label } => (label.clone(), String::new(), palette.brand),
        Line::Blank => (String::new(), String::new(), palette.value),
    }
}

/// Tighter spacing for Summary so its three panels sit snugly inside the
/// compact Summary window while staying clear and balanced.
const SUMMARY_ROW_HEIGHT: f32 = 18.0;
const SUMMARY_PANEL_PADY: f32 = 3.0;
const SUMMARY_PANEL_GAP: f32 = 5.0;
const SUMMARY_COLUMN_GAP: f32 = 16.0;
const SUMMARY_MIN_COLUMN_GAP: f32 = 4.0;
const SUMMARY_PANEL_SPACING: f32 = 8.0;
const SUMMARY_MIN_PANEL_SPACING: f32 = 4.0;
const IDENTITY_PAIR_GAP: f32 = 20.0;
const IDENTITY_MIN_LABEL_GAP: f32 = 6.0;
const IDENTITY_MIN_PAIR_GAP: f32 = 10.0;

/// Draw the Summary into `area`, the content rect under the tab strip.
/// The timing columns' text and where each column starts and its values end.
struct Columns {
    texts: Vec<Vec<(String, String, Color32)>>,
    edges: Vec<f32>,
    starts: Vec<f32>,
    panel_spacing: f32,
}

fn measure(painter: &egui::Painter, ctx: &TabContext, plan: &SummaryPlan, left: f32, available_width: Option<f32>) -> Columns {
    let font = theme::font(theme::FONT_SIZE);
    let width = |text: &str| draw::text_width(painter, text, &font);
    // Each timing column's lines as text.
    let texts: Vec<Vec<(String, String, Color32)>> =
        plan.columns.iter().map(|lines| lines.iter().map(|line| line_value(ctx, line)).collect()).collect();

    // A column's names are as wide as its longest name -- timing or clock --
    // and its values end where its widest value does, so the clock values
    // and the timing values under them stop on one edge.
    let count = texts.len();
    let mut names_w = vec![0.0f32; count];
    let mut values_w = vec![0.0f32; count];
    // Measured in the all-modules view as well: the Tk grid sized its
    // columns once, at build, and a selection never shrank them.
    let all = ctx.all_modules();
    // A heading is not a name: it spans the column, and only makes the
    // column as wide as it is.
    let mut headings_w = vec![0.0f32; count];
    let bold = theme::bold(theme::FONT_SIZE);
    for (c, lines) in plan.columns.iter().enumerate() {
        for (line, (label, value, _)) in lines.iter().zip(&texts[c]) {
            if let Line::Heading { label } = line {
                headings_w[c] = headings_w[c].max(draw::text_width(painter, label, &bold));
                continue;
            }
            names_w[c] = names_w[c].max(width(label));
            values_w[c] = values_w[c].max(width(value));
            if ctx.selected.is_some() {
                values_w[c] = values_w[c].max(width(&line_value(&all, line).1));
            }
        }
    }
    for row in &plan.aligned {
        for (c, pair) in row.iter().enumerate().take(count) {
            if let Some(pair) = pair {
                names_w[c] = names_w[c].max(width(&pair.label));
                values_w[c] = values_w[c].max(width(&ctx.compact_value(pair.index)));
            }
        }
    }

    let mut panel_spacing = SUMMARY_PANEL_SPACING;
    let total_for = |edges: &[f32], spacing: f32| -> f32 {
        if edges.is_empty() {
            return 0.0;
        }
        let panels: f32 = edges.iter().map(|e| e + 2.0 * PANEL_PADX).sum();
        panels + spacing * (edges.len().saturating_sub(1)) as f32
    };
    let edges_for = |gap: f32| -> Vec<f32> {
        (0..count).map(|c| (names_w[c] + gap + values_w[c]).max(headings_w[c])).collect()
    };

    let mut edges = edges_for(SUMMARY_COLUMN_GAP);
    if let Some(avail) = available_width
        && count > 0
    {
        let natural = total_for(&edges, panel_spacing);
        if avail > natural {
            // Distribute spare room evenly across the columns so all panels
            // stay balanced and column values align cleanly to each panel's
            // right edge instead of leaving empty space on the last panel.
            let extra = (avail - natural) / count as f32;
            for edge in &mut edges {
                *edge += extra;
            }
        } else if avail < natural {
            // Shrink internal label-to-value gaps first, then inter-panel
            // spacing, so narrower custom widths fit cleanly without clipping.
            let min_edges = edges_for(SUMMARY_MIN_COLUMN_GAP);
            let min_with_normal_spacing = total_for(&min_edges, panel_spacing);
            if avail >= min_with_normal_spacing {
                let span = (natural - min_with_normal_spacing).max(1.0);
                let t = ((avail - min_with_normal_spacing) / span).clamp(0.0, 1.0);
                let gap = SUMMARY_MIN_COLUMN_GAP + (SUMMARY_COLUMN_GAP - SUMMARY_MIN_COLUMN_GAP) * t;
                edges = edges_for(gap);
            } else {
                edges = min_edges;
                let min_total = total_for(&edges, SUMMARY_MIN_PANEL_SPACING);
                let span = (min_with_normal_spacing - min_total).max(1.0);
                let t = ((avail - min_total) / span).clamp(0.0, 1.0);
                panel_spacing = SUMMARY_MIN_PANEL_SPACING + (SUMMARY_PANEL_SPACING - SUMMARY_MIN_PANEL_SPACING) * t;
            }
        }
    }

    let gutter = 2.0 * PANEL_PADX + panel_spacing;
    let mut starts = Vec::with_capacity(count);
    let mut x = left + PANEL_PADX;
    for edge in &edges {
        starts.push(x);
        x += edge + gutter;
    }
    Columns { texts, edges, starts, panel_spacing }
}

/// What the Summary needs: its columns' width at their content's size, and
/// the height of its panels.
#[cfg_attr(not(test), allow(dead_code))]
pub fn needed_size(ui: &Ui, ctx: &TabContext, plan: &SummaryPlan) -> egui::Vec2 {
    let columns = measure(ui.painter(), ctx, plan, 0.0, None);
    let width = match (columns.starts.last(), columns.edges.last()) {
        (Some(start), Some(edge)) => start + edge + PANEL_PADX,
        _ => 0.0,
    };
    let panel = |rows: usize| 2.0 * SUMMARY_PANEL_PADY + theme::pitch(SUMMARY_ROW_HEIGHT) * rows as f32;
    let mut height = panel(plan.columns.iter().map(Vec::len).max().unwrap_or(0));
    for rows in [plan.identity.len(), plan.aligned.len()] {
        if rows > 0 {
            height += panel(rows) + SUMMARY_PANEL_GAP;
        }
    }
    egui::vec2(width, height)
}

/// Draw the Summary into `area`, the content rect under the tab strip.
pub fn show(ui: &mut Ui, ctx: &TabContext, plan: &SummaryPlan, area: Rect) {
    let palette = ctx.palette;
    let font = theme::font(theme::FONT_SIZE);
    let painter = ui.painter_at(area);
    let width = |text: &str| draw::text_width(&painter, text, &font);
    let pitch = theme::pitch(SUMMARY_ROW_HEIGHT);
    let Columns { texts: columns, edges, starts, panel_spacing } = measure(&painter, ctx, plan, area.left(), Some(area.width()));
    let count = columns.len();
    let about_text = |pair: &AboutPair| (pair.label.clone(), ctx.compact_value(pair.index));

    let mut top = area.top();
    let full = |top: f32, rows: usize| {
        Rect::from_min_max(pos2(area.left(), top), pos2(area.right(), top + 2.0 * SUMMARY_PANEL_PADY + pitch * rows as f32))
    };

    // The identity panel: each pair packed after the last, its name pushed
    // out to the start of the timing column under it when the whole row still
    // fits inside the panel. Narrower windows tighten the row's gaps instead
    // of cutting off the trailing fields.
    if !plan.identity.is_empty() {
        let panel = full(top, plan.identity.len());
        draw::panel(&painter, panel, palette);
        let row_painter = painter.with_clip_rect(panel.shrink(1.0));
        let inner_width = (area.width() - 2.0 * PANEL_PADX).max(0.0);
        let row_start = starts.first().copied().unwrap_or(area.left() + PANEL_PADX);
        for (n, pairs) in plan.identity.iter().enumerate() {
            let rect = draw::row_rect(area.left(), area.right(), top + SUMMARY_PANEL_PADY, pitch, n);
            let measured: Vec<(String, f32, String, f32)> = pairs
                .iter()
                .map(|pair| {
                    let (label, value) = about_text(pair);
                    let lw = width(&label);
                    let vw = width(&value);
                    (label, lw, value, vw)
                })
                .collect();
            let row_end = |snap: bool, label_gap: f32, pair_gap: f32| -> f32 {
                let mut x = row_start;
                for (i, (label, lw, _, vw)) in measured.iter().enumerate() {
                    if snap && i > 0 && i < starts.len() {
                        x = x.max(starts[i]);
                    }
                    if !label.is_empty() {
                        x += *lw + label_gap;
                    }
                    x += *vw;
                    if i + 1 < measured.len() {
                        x += pair_gap;
                    }
                }
                x - row_start
            };
            let (snap, label_gap, pair_gap) = if row_end(true, SUMMARY_COLUMN_GAP, IDENTITY_PAIR_GAP) <= inner_width {
                (true, SUMMARY_COLUMN_GAP, IDENTITY_PAIR_GAP)
            } else {
                let packed = row_end(false, SUMMARY_COLUMN_GAP, IDENTITY_PAIR_GAP);
                if packed <= inner_width {
                    (false, SUMMARY_COLUMN_GAP, IDENTITY_PAIR_GAP)
                } else {
                    let tight = row_end(false, IDENTITY_MIN_LABEL_GAP, IDENTITY_MIN_PAIR_GAP);
                    let span = (packed - tight).max(1.0);
                    let t = ((inner_width - tight) / span).clamp(0.0, 1.0);
                    (
                        false,
                        IDENTITY_MIN_LABEL_GAP + (SUMMARY_COLUMN_GAP - IDENTITY_MIN_LABEL_GAP) * t,
                        IDENTITY_MIN_PAIR_GAP + (IDENTITY_PAIR_GAP - IDENTITY_MIN_PAIR_GAP) * t,
                    )
                }
            };
            let mut x = row_start;
            for (i, (label, lw, value, vw)) in measured.iter().enumerate() {
                if snap && i > 0 && i < starts.len() {
                    x = x.max(starts[i]);
                }
                if !label.is_empty() {
                    draw::text_in_row(&row_painter, rect, x, Edge::Left, label, &font, palette.text);
                    x += *lw + label_gap;
                }
                draw::text_in_row(&row_painter, rect, x, Edge::Left, value, &font, palette.value);
                x += *vw + pair_gap;
            }
        }
        top = panel.bottom() + SUMMARY_PANEL_GAP;
    }

    // The clock block, on the columns.
    if !plan.aligned.is_empty() {
        let panel = full(top, plan.aligned.len());
        draw::panel(&painter, panel, palette);
        let row_painter = painter.with_clip_rect(panel.shrink(1.0));
        for (n, row) in plan.aligned.iter().enumerate() {
            let rect = draw::row_rect(area.left(), area.right(), top + SUMMARY_PANEL_PADY, pitch, n);
            for (c, pair) in row.iter().enumerate().take(count) {
                let Some(pair) = pair else { continue };
                let (label, value) = about_text(pair);
                draw::text_in_row(&row_painter, rect, starts[c], Edge::Left, &label, &font, palette.text);
                draw::text_in_row(&row_painter, rect, starts[c] + edges[c], Edge::Right, &value, &font, palette.value);
            }
        }
        top = panel.bottom() + SUMMARY_PANEL_GAP;
    }

    // The timing columns, each on its own panel, all as tall as the tallest.
    let rows = columns.iter().map(Vec::len).max().unwrap_or(0);
    let bottom = top + 2.0 * SUMMARY_PANEL_PADY + pitch * rows as f32;
    let bold = theme::bold(theme::FONT_SIZE);
    for (c, (lines, kinds)) in columns.iter().zip(&plan.columns).enumerate() {
        let left = starts[c] - PANEL_PADX;
        let right = if c + 1 == count {
            area.right().max(left)
        } else {
            (starts[c + 1] - PANEL_PADX - panel_spacing).max(left)
        };
        let panel = Rect::from_min_max(pos2(left, top), pos2(right, bottom));
        draw::panel(&painter, panel, palette);
        let row_painter = painter.with_clip_rect(panel.shrink(1.0));
        let visible = lines.iter().zip(kinds).filter(|(_, line)| match line {
            Line::Row { index, .. } => ctx.matches_socket(&ctx.rows()[*index]),
            _ => true,
        });
        for (n, ((label, value, color), line)) in visible.enumerate() {
            let rect = draw::row_rect(starts[c], (right - PANEL_PADX).max(starts[c]), top + SUMMARY_PANEL_PADY, pitch, n);
            // Row shading, when it is on; the default band is the
            // background, so this draws nothing unless asked.
            draw::band(&row_painter, rect.expand2(vec2(PANEL_PADX - 1.0, 0.0)), palette, n % 2 == 1);
            match line {
                Line::Heading { .. } => {
                    draw::text_in_row(&row_painter, rect, starts[c], Edge::Left, label, &bold, *color);
                    continue;
                }
                Line::Blank => continue,
                _ => {}
            }
            draw::text_in_row(&row_painter, rect, starts[c], Edge::Left, label, &font, palette.text);
            draw::text_in_row(&row_painter, rect, starts[c] + edges[c], Edge::Right, value, &font, *color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rochviewer::row::{Side, Value};

    fn r(name: &str, category: &str, tab: &str) -> Row {
        Row::new(name, category, tab, "Left").with_value("1")
    }

    fn lga1700_ddr5_rows() -> Vec<Row> {
        let mut rows = vec![
            r("CPU", "Processor", "System Info"),
            r("Cores / Threads", "Processor", "System Info"),
            r("Microcode", "Processor", "System Info"),
            r("Manufacturer", "Motherboard", "System Info"),
            r("Model", "Motherboard", "System Info"),
            r("BIOS", "Motherboard", "System Info"),
            r("DRAM Frequency", "Clocks", "System Info"),
            r("QCLK Ratio", "Clocks", "System Info"),
            r("MCLK", "Clocks", "System Info"),
            r("UCLK", "Clocks", "System Info"),
            r("Gear Mode", "Clocks", "System Info"),
            r("Memory Capacity", "System", "SPD"),
            r("Power Down", "Features", "Training"),
            r("Uncore", "General", "Summary").with_display_name("Ring Clock"),
            r("BCLK", "Frequency", "CPU"),
        ];
        for name in ["tCL", "tRCD", "tRP", "tRAS", "tRC", "CR"] {
            rows.push(r(name, "Primary", "Timings"));
        }
        for name in ["tWR", "tRTP", "tCWL"] {
            rows.push(r(name, "Secondary", "Timings"));
        }
        for name in ["tREFI", "tREFIx9", "tRFCns", "tRFC2", "tRFCpb"] {
            rows.push(r(name, "Refresh timings", "Timings"));
        }
        for name in ["tRDRD_sg", "tWRWR_dd"] {
            rows.push(r(name, "Tertiary", "Timings"));
        }
        for name in ["tCKE", "tXP"] {
            rows.push(r(name, "Power down", "Timings"));
        }
        rows.push(r("tMOD", "Command", "Timings"));
        for name in ["RTL MC0 CHA R0", "RTL MC0 CHB R0", "RTL MC1 CHA R0", "RTL MC1 CHB R0"] {
            rows.push(r(name, "RTL", "RTL"));
        }
        rows.push(r("Vcore snapshot", "CPU and motherboard", "Voltages").with_display_name("Vcore"));
        rows.push(r("Reading mode", "Snapshot", "Voltages"));
        rows.push(
            Row::new("RTT Wr", "RTT", "Training", "Left")
                .with_sides(Side::value(Value::text("40")), Side::value(Value::text("40"))),
        );
        rows.push(r("RTT Loopback", "RTT", "Training"));
        rows.push(r("CA ODT Group A", "ODT", "Training"));
        rows.push(r("Pull Up Drv", "RON", "Training"));
        rows
    }

    fn line_labels(lines: &[Line]) -> Vec<&str> {
        lines
            .iter()
            .map(|line| match line {
                Line::Row { label, .. } | Line::Rows { label, .. } | Line::Sides { label, .. } | Line::Heading { label } => {
                    label.as_str()
                }
                Line::Blank => "",
            })
            .collect()
    }

    #[test]
    fn x299_summary_takes_its_terminations_from_timings_alone() {
        let rows: Vec<Row> = [("RTT WR", "Timings"), ("RTT NOM", "Timings"), ("IMC RTT WR", "IMC"), ("IMC RTT NOM", "IMC")]
            .into_iter()
            .map(|(name, tab)| Row::new(name, "RTT", tab, "Right").with_value("240 RZQ"))
            .collect();
        let labels = |platform| -> Vec<String> {
            summary_plan(&rows, platform).columns[2]
                .iter()
                .filter_map(|line| if let Line::Row { label, .. } = line { Some(label.clone()) } else { None })
                .collect()
        };
        assert_eq!(labels(Platform::X299Ddr4), ["RTT WR", "RTT NOM"]);
    }

    #[test]
    fn z270_termination_preserves_sources_slots_and_channel_differences() {
        use rochviewer::row::{Channel, Extra};
        use super::super::{summary_layout::SummaryLayout, ui_tests};
        let park = Row::new("DIMM 1 MR5 RTT Park Estimate", "MR5 Cold Init Estimates", "Training", "Right")
            .with_extra("dimm_slot", Extra::Int(1))
            .with_extra("mr_source", Extra::Str("estimate".into()))
            .with_sides(Side::value(Value::text("0x0100 240 RZQ (A8:6=100)")),
                        Side::value(Value::text("0x0000 0 RZQ OFF (A8:6=000)")));
        let backend = rochviewer::timings::Backend {
            platform: Platform::Z270Ddr4, unavailable: "N/A",
            rows: vec![park, r("BIOS MR1 Init Reference RON", "MR1 BIOS Init Reference", "Training")
                .with_extra("mr_source", Extra::Str("bios".into())).with_value("34 RZQ/7"),
                r("BIOS DIMM 1 Init Reference MR1 RTT Nom", "DIMM 1 RTT BIOS Init Reference", "Training")
                    .with_extra("dimm_slot", Extra::Int(1)).with_extra("mr_source", Extra::Str("bios".into()))
                    .with_display_name("MR1 RTT Nom").with_value("0 RZQ OFF"),
                r("DQ Static ODT", "Data Compensation", "Training"),
                r("DLL BWSEL", "DLL Bandwidth", "IMC")],
        };
        let plan = summary_plan(&backend.rows, backend.platform);
        let lines = &plan.columns[2];
        assert_eq!(line_labels(lines), ["RTT PARK D1 (est.)", "RON (BIOS)", "RTT NOM D1 (BIOS)", "DQ Static ODT", "DLL BWSEL"]);
        let saved = SummaryLayout::from_plan(&backend.rows, &plan);
        assert_eq!(saved.to_plan(&backend.rows).columns[2], *lines);
        let values = ui_tests::values_for(&backend);
        let palette = theme::Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        assert_eq!(line_value(&ctx, &lines[0]).1, "240 Ω/Off");
        assert_eq!(line_value(&ctx, &lines[1]).1, "34 Ω");
        assert_eq!(line_value(&ctx, &lines[2]).1, "Off");
        for (channel, socket, expected) in [(Channel::A, "A2", "240 Ω"), (Channel::B, "B2", "Off"), (Channel::A, "A1", "—")] {
            let selected = TabContext { selected: Some(channel), socket: Some(socket), ..ctx };
            assert_eq!(line_value(&selected, &lines[0]).1, expected);
        }
        for text in ["—", "N/A", "High-Z", "Reserved (101b)"] { assert_eq!(compact_termination(text), text); }
    }

    #[test]
    fn z270_summary_vref_keeps_the_rank_drive_and_estimate_label() {
        use rochviewer::row::Extra;
        let row = Row::new("Rank 2 MR6 if 26 Ω", "MR6 VrefDQ Boot Estimates", "Training", "Left")
            .with_extra("mr_number", Extra::Int(6))
            .with_extra("mr_source", Extra::Str("estimate".into()))
            .with_extra("controller_rank", Extra::Int(2))
            .with_extra("dq_drive_ohms", Extra::Int(26))
            .with_extra("mr_word", Extra::Bool(true));
        assert_eq!(z270_signal_label(&row).as_deref(), Some("DQ Vref R2 26Ω (est.)"));
        assert_eq!(compact_termination("0x080B R1:11 67.15%"), "67.15%");
        assert_eq!(compact_termination("0x0853 R2:19 57.35%"), "57.35%");
        assert_eq!(compact_termination("0x080B R1:11"), "0x080B R1:11");
    }

    #[test]
    #[ignore = "needs the Z270E BIOS 1302 termination references"]
    fn z270_live_summary_termination() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 || backend.row("BIOS MR1 Init Reference RON").is_none() { return }
        let palette = theme::Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        let plan = summary_plan(&backend.rows, backend.platform);
        let mut seen = BTreeSet::new();
        for line in &plan.columns[2] {
            let (label, value, _) = line_value(&ctx, line);
            println!("Summary signal {label} {value}");
            if label.starts_with("Last MR6") {
                assert!(value.contains('%') && !value.contains("0x"));
            }
            if label.starts_with("DQ Vref") {
                assert!(label.ends_with("(est.)") && value.contains('%') && !value.contains("0x"));
                seen.insert(label.clone());
            }
            if label.starts_with("RTT ") || label.starts_with("RON ") {
                assert!(!value.contains("0x") && !value.contains("RZQ"), "{label} {value}");
                seen.insert(label);
            }
        }
        assert!(seen.contains("RTT WR") && seen.contains("RON (BIOS)"));
        assert!(seen.iter().any(|s| s.starts_with("RTT NOM")));
        assert!(seen.iter().any(|s| s.starts_with("RTT PARK")));
        assert_eq!(seen.iter().filter(|s| s.starts_with("DQ Vref")).count(),
            backend.rows.iter().filter(|r| r.extra_int("dq_drive_ohms").is_some()).count());
    }

    #[test]
    fn z270_summary_includes_mr2_odt_and_only_populated_rank_latencies() {
        use rochviewer::hardware::read::{FieldRead, ReadSpec};
        let present = || Side::read(ReadSpec::Field(FieldRead::new(0x1000, 0, 7)));
        let empty = || Side::value(Value::text("N/A"));
        let rows = [
            r("RTT WR", "DDR4 MR2 Shadow", "Training"),
            r("ODT Matrix", "ODT", "Training"),
            r("ODT Write Delay", "ODT DELAY", "Training"),
            r("RTL DIMM 0", "Round Trip Latency", "RTL").with_sides(empty(), empty()),
            r("RTL DIMM 1", "Round Trip Latency", "RTL").with_display_name("RTL DIMM 1 Rank 0")
                .with_sides(present(), present()),
            r("IOL DIMM 1 Rank 1", "I/O Latency", "RTL").with_sides(empty(), present()),
            r("tCCD_S", "CAS to CAS", "Timings"),
            r("tCCD_L", "CAS to CAS", "Timings"),
        ];
        let plan = summary_plan(&rows, Platform::Z270Ddr4);
        assert_eq!(line_labels(&plan.columns[0]), ["tCCD_S", "tCCD_L"]);
        assert_eq!(line_labels(&plan.columns[2]), [
            "RTT WR", "ODT Matrix", "ODT Write Delay", "RTL DIMM 1 Rank 0", "IOL DIMM 1 Rank 1",
        ]);
        let other = summary_plan(&rows, Platform::Lga1700Ddr4);
        assert_eq!(line_labels(&other.columns[2]), ["ODT Matrix"]);
    }

    #[test]
    fn z270_summary_shows_precharge_delays_once_without_an_empty_panel() {
        let rows = [
            r("tCL", "Primary", "Timings"),
            r("tCWL", "Secondary", "Timings"),
            r("tCWL (DRAM)", "Secondary", "Timings"),
            r("tCKE", "Power down", "Timings"),
            r("tXP", "Power down", "Timings"),
            r("tRFC", "Refresh timings", "Timings"),
            r("tREFI", "Refresh timings", "Timings"),
            r("tRDPRE", "Precharge delays", "Timings"),
            r("tWRPRE", "Precharge delays", "Timings"),
        ];
        let plan = summary_plan(&rows, Platform::Z270Ddr4);
        assert_eq!(plan.columns.len(), 2);
        assert_eq!(line_labels(&plan.columns[0]), ["tCL", "tCWL (IMC)", "tCWL (DRAM)", "tRFC"]);
        assert_eq!(line_labels(&plan.columns[1]), ["tREFI", "tCKE", "tXP", "tRDPRE", "tWRPRE"]);
    }

    #[test]
    fn the_intel_ddr5_summary_reads_as_the_python_one() {
        let rows = lga1700_ddr5_rows();
        let plan = summary_plan(&rows, Platform::Lga1700Ddr5);
        let identity: Vec<Vec<&str>> =
            plan.identity.iter().map(|row| row.iter().map(|p| p.label.as_str()).collect()).collect();
        assert_eq!(identity, vec![vec!["CPU", "Cores / Threads", "Microcode"], vec!["Model", "BIOS"]]);
        let aligned: Vec<Vec<Option<&str>>> =
            plan.aligned.iter().map(|row| row.iter().map(|p| p.as_ref().map(|p| p.label.as_str())).collect()).collect();
        // Uncore reads as Ring on the strip, overriding its own label.
        assert_eq!(
            aligned,
            vec![
                vec![Some("DRAM Frequency"), Some("BCLK"), Some("MCLK")],
                vec![Some("Memory Capacity"), Some("QCLK Ratio"), Some("Ring")],
                vec![Some("Gear Mode"), Some("Power Down"), Some("UCLK")],
            ]
        );
        // CR under tRC, the refresh cycle rows under tWR, the RTL rows last.
        assert_eq!(
            line_labels(&plan.columns[0]),
            vec![
                "tCL", "tRCD", "tRP", "tRAS", "tRC", "CR", "tWR", "tRFCns", "tRFC2", "tRFCpb", "tRTP", "tCWL",
                "RTL MC0 CHA R0", "RTL MC0 CHB R0", "RTL MC1 CHA R0", "RTL MC1 CHB R0",
            ]
        );
        // tREFI heads the middle column; DDR5 leaves tREFIx9 and tMOD off and
        // puts tXP under tCKE.
        assert_eq!(line_labels(&plan.columns[1]), vec!["tREFI", "tCKE", "tXP", "tRDRD_sg", "tWRWR_dd"]);
        // The rails by their display names, then the signal groups by their
        // own names, without the loopback.
        assert_eq!(line_labels(&plan.columns[2]), vec!["Vcore", "RTT Wr", "CA ODT Group A", "Pull Up Drv"]);
    }

    #[test]
    fn the_static_row_keeps_the_reading_taken_once() {
        let mut rows = vec![r("DRAM Frequency", "Clocks", "System Info")];
        rows.push(r("DRAM Frequency", "Clocks", "Sensors").live());
        let plan = summary_plan(&rows, Platform::Lga1700Ddr5);
        assert_eq!(plan.aligned[0][0].as_ref().unwrap().index, 0);
        // Any other name: the later row wins.
        let rows = vec![r("MCLK", "Clocks", "System Info"), r("MCLK", "Clocks", "Sensors").live()];
        let plan = summary_plan(&rows, Platform::Lga1700Ddr5);
        assert_eq!(plan.aligned[0][2].as_ref().unwrap().index, 1);
    }

    #[test]
    fn am5_moves_the_dimm_rails_and_phy_to_the_middle() {
        let mut rows = vec![
            r("Gear Down Mode", "Controller", "Training"),
            r("AGESA", "Firmware", "System Info"),
            r("tCL", "Primary", "Timings"),
            r("tRDRDSCL", "Read to read", "Timings"),
            r("tREFI", "Refresh timings", "Timings"),
        ];
        rows.push(
            Row::new("tPHYRDL", "PHY", "Timings", "Left")
                .with_sides(Side::value(Value::text("34")), Side::value(Value::text("36"))),
        );
        rows.push(r("VDD", "CHA memory", "Voltages"));
        rows.push(r("VDDCR_VDD", "CPU", "Voltages"));
        let plan = summary_plan(&rows, Platform::Am5);
        assert_eq!(line_labels(&plan.columns[0]), vec!["tCL"]);
        assert_eq!(line_labels(&plan.columns[1]), vec!["tREFI", "tRDRDSCL", "tPHYRDL", "VDD"]);
        assert_eq!(line_labels(&plan.columns[2]), vec!["VDDCR_VDD"]);
        // AGESA is identity, on its own tight row.
        assert!(plan.identity.iter().any(|row| row.iter().any(|p| p.label == "AGESA")));
    }
}
