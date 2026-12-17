//! The reading tabs: System Info, Timings, Training, IMC, RTL and Voltages.
//!
//! Each is drawn the same way. Rows are grouped by category into sections,
//! the sections by their `Column` into side-by-side columns, and each column
//! is one continuous table on its own bordered panel: the section name is a
//! row of the table in the value colour, the names run down the left, and
//! the values end on one edge 25px past the column's longest name. A column
//! whose sections read two channels names the module it shows once, on the
//! heading of its first such section.
//!
//! [`detail_layout`] decides what goes where without drawing anything;
//! [`show_detail`] measures and paints it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use eframe::egui::{Color32, FontId, Galley, Rect, ScrollArea, Ui, UiBuilder, pos2, vec2};

use rochviewer::display_values::{EM_DASH, module_pair_text};
use rochviewer::platform_profiles::Platform;
use rochviewer::row::{Channel, Row};
use rochviewer::timings::Backend;

use super::draw::{self, COLUMN_GAP, DETAIL_COLUMN_GAP, Edge, PANEL_COLUMN_SPACING, PANEL_PADX, PANEL_PADY, TRAINING_COLUMN_GAP};
use super::layout::{
    CONTINUOUS_SECTION_TABS, IMC_SECTION_ORDER, SHADED_TABS, SKEW_SECTION_ORDER, TIMINGS_SECTION_ORDER, ordered_sections,
    timings_three_column_layout,
};
use super::reader::{Values, compact_dual_text};
use super::theme::{self, Palette};

/// What a tab draws from: the table, what has been read, the colours, and
/// the module selection.
#[derive(Clone, Copy)]
pub struct TabContext<'a> {
    pub backend: &'a Backend,
    pub values: &'a Values,
    pub palette: &'a Palette,
    /// The module the selector names, or `None` for all modules.
    pub selected: Option<Channel>,
    /// Physical Z270 socket, when the inventory supplies an explicit label.
    pub socket: Option<&'a str>,
    /// Slot names for the two channel columns: see
    /// [`super::layout::channel_slot_labels`].
    pub channel_labels: &'a BTreeMap<String, String>,
}

impl TabContext<'_> {
    pub fn rows(&self) -> &[Row] {
        &self.backend.rows
    }

    pub fn platform(&self) -> Platform {
        self.backend.platform
    }

    /// The same value the compact views show: Python's
    /// `_read_compact_value`, under the current module selection.
    pub fn compact_value(&self, index: usize) -> String {
        let row = &self.rows()[index];
        self.values
            .with_row(index, |value| {
                if row.is_dual()
                    && let Some((a, b)) = &value.sides
                {
                    return compact_dual_text(row, a, b, self.selected);
                }
                value.text.clone()
            })
            .unwrap_or_else(|| EM_DASH.to_string())
    }

    /// One channel of a dual row as read, or the pair when none is chosen:
    /// `_read_compact_side`.
    pub fn side(&self, index: usize, channel: Channel) -> String {
        self.values
            .with_row(index, |value| match &value.sides {
                Some((a, b)) => if channel == Channel::A { a.clone() } else { b.clone() },
                None => EM_DASH.to_string(),
            })
            .unwrap_or_else(|| EM_DASH.to_string())
    }

    /// A detailed table value after applying the module choice.
    ///
    /// Timings and Training share one module presentation: the all-modules
    /// view shows one value when A1/B1 match and an ordered slash pair when
    /// they differ. Selecting one physical module collapses either table to
    /// that module in the first value column.
    pub fn detail_channel_text(&self, index: usize) -> String {
        self.values
            .with_row(index, |value| match (self.selected, &value.sides) {
                (Some(Channel::A), Some((a, _))) => a.clone(),
                (Some(Channel::B), Some((_, b))) => b.clone(),
                (None, Some((a, b))) => module_pair_text(a, b),
                (_, None) => value.text.clone(),
            })
            .unwrap_or_else(|| EM_DASH.to_string())
    }

    fn filtered_text(&self, index: usize, filter: &DetailFilter) -> String {
        if let Some(bit) = filter.dq && self.rows()[index].extra_bool("dq_codes") {
            return self
                .values
                .with_row(index, |value| {
                    let Some((a, b)) = &value.sides else { return EM_DASH.into() };
                    let (a, b) = (dq_code(a, bit), dq_code(b, bit));
                    match self.selected {
                        Some(Channel::A) => a.into(),
                        Some(Channel::B) => b.into(),
                        None => module_pair_text(a, b),
                    }
                })
                .unwrap_or_else(|| EM_DASH.into());
        }
        self.detail_text(index, filter.show_ns, filter.byte, filter.show_refs)
    }

    fn detail_text(&self, index: usize, show_ns: bool, byte: Option<usize>, show_refs: bool) -> String {
        let row = &self.rows()[index];
        if !row.is_dual() { return self.compact_value(index) }
        // A slash already separates the two codes on each channel.
        let special = self.values.with_row(index, |value| {
            let Some((a, b)) = &value.sides else { return None };
            if self.selected.is_none()
                && matches!(row.category.as_str(), "Command Phases (PI 0–1)" | "Command Buffer Drive" | "PI Code Differences")
                && a != b
                && (a.contains(" / ") || b.contains(" / "))
            {
                return Some(format!("A [{a}]  B [{b}]"));
            }
            if let Some(lane) = byte && row.extra_bool("phy_bytes") {
                let a = phy_bytes(a)[lane];
                let b = phy_bytes(b)[lane];
                return Some(match self.selected {
                    Some(Channel::A) => a.into(),
                    Some(Channel::B) => b.into(),
                    None => module_pair_text(a, b),
                });
            }
            let rate = row.extra_int("ddr_transfers_per_second").filter(|&v| v > 0);
            if (show_ns && rate.is_some()) || (show_refs && row.extra.contains_key("timing_ref_minimum")) {
                let format_side = |src: &str, key: &str| {
                    let mut text = src.to_string();
                    let Ok(cycles) = text.strip_suffix(" DCLK").unwrap_or(&text).parse::<u32>() else { return text };
                    if show_ns && let Some(rate) = rate {
                        text.push_str(&format!(" ({:.2} ns)", f64::from(cycles) * 2e9 / rate as f64));
                    }
                    if show_refs && let Some(value) = row.extra_int(key) {
                        let kind = if row.extra_bool("timing_ref_minimum") { "min" } else { "ref" };
                        text.push_str(&format!(" [{kind} {value}]"));
                    }
                    text
                };
                return Some(match self.selected {
                    Some(Channel::A) => format_side(a, "timing_ref_a"),
                    Some(Channel::B) => format_side(b, "timing_ref_b"),
                    None => module_pair_text(&format_side(a, "timing_ref_a"), &format_side(b, "timing_ref_b")),
                });
            }
            None
        });
        if let Some(Some(text)) = special {
            return text;
        }
        self.detail_channel_text(index)
    }

    /// Dim a value the hardware is not currently acting on.
    ///
    /// Some rows stay readable but no longer apply -- tRFC outside Normal
    /// refresh mode, for instance, where the controller refreshes on tRFC2.
    /// Showing them at full weight implies they are in effect.
    pub fn value_color(&self, index: usize) -> Color32 {
        if self.values.dimmed(index) { self.palette.disabled_text } else { self.palette.value }
    }

    /// The two channel column headings for a dual row.
    ///
    /// The slot name wins when one is known, so a column reads A2 rather
    /// than ChA; otherwise the row's own labels stand, which keeps a
    /// platform that reports no usable DeviceLocator on ChA/ChB.
    pub fn channel_headers(&self, index: Option<usize>, default_a: &str, default_b: &str) -> (String, String) {
        let row = index.map(|i| &self.rows()[i]);
        let side_name = |channel: Channel, default: &str| {
            row.and_then(|r| r.side(channel)).and_then(|s| s.name.clone()).unwrap_or_else(|| default.to_string())
        };
        let a = self.channel_labels.get("a").cloned().unwrap_or_else(|| side_name(Channel::A, default_a));
        let b = self.channel_labels.get("b").cloned().unwrap_or_else(|| side_name(Channel::B, default_b));
        (a, b)
    }

    /// The same context in the all-modules view, which is what the column
    /// widths are measured in.
    pub fn all_modules(&self) -> TabContext<'_> {
        TabContext { selected: None, socket: None, ..*self }
    }

    /// Name the selected module, or the shared all-modules value column.
    pub fn detail_channel_header(&self, a_text: &str, b_text: &str) -> String {
        if let Some(socket) = self.socket { return socket.to_owned() }
        detail_channel_header(self.selected, a_text, b_text)
    }

    pub fn matches_socket(&self, row: &Row) -> bool {
        let Some(channel) = self.selected else { return true };
        if let (Some(selected), Some(socket)) = (self.socket, row.extra_str("firmware_socket")) {
            return selected.eq_ignore_ascii_case(socket);
        }
        let (slot, mask) = match (channel, self.socket) {
            (Channel::A, Some("A1")) => (0, 1),
            (Channel::A, Some("A2")) => (1, 1),
            (Channel::B, Some("B1")) => (0, 2),
            (Channel::B, Some("B2")) => (1, 2),
            _ => return true,
        };
        if let Some(rank) = row.extra_int("controller_rank") {
            return rank / 2 == slot && row.extra_int("rank_channels").is_some_and(|bits| bits & mask != 0)
                && row.is_dual();
        }
        row.extra_int("dimm_slot").is_none_or(|id| id == slot)
            && row.extra_int("rank_channels").is_none_or(|bits| bits & mask != 0)
    }

    fn ranks(&self, tab: &str) -> [bool; 4] {
        let mut available = [false; 4];
        for row in self.rows() {
            if row.tab == tab && let Some(id @ 0..=3) = row.extra_int("controller_rank")
                && row.extra_int("rank_channels").is_some_and(|mask| mask != 0) && self.matches_socket(row)
            {
                available[id as usize] = true;
            }
        }
        available
    }
}

/// `_detail_channel_header` for the first value column: the selected
/// module's name, or "All modules". The second column's header is always
/// blank -- both tables collapse the two modules into one column.
pub fn detail_channel_header(selected: Option<Channel>, a_text: &str, b_text: &str) -> String {
    match selected {
        Some(Channel::A) => a_text.to_string(),
        Some(Channel::B) => b_text.to_string(),
        None => "All modules".to_string(),
    }
}

/// A frame on a detail tab asks for at least this much width: the Tk build's
/// columns never came out narrower, because the part-row that carried their
/// banding to the foot of the window was a frame, and an empty CustomTkinter
/// frame asks for 200px. A short column such as RTL's therefore keeps its
/// panel at that width rather than shrinking to its text.
pub const DETAIL_COLUMN_MIN_WIDTH: f32 = 200.0;

/// One section of a detail column: its category and the rows it draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailSection {
    pub name: String,
    pub rows: Vec<usize>,
}

/// One column of a detail tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailColumn {
    pub key: &'static str,
    pub sections: Vec<DetailSection>,
}

/// The columns a detail tab has room for. Timings uses three. Training
/// selects three only when its active profile has a middle group; the other
/// tabs use two wider columns.
pub fn detail_column_keys(rows: &[Row], tab: &str) -> &'static [&'static str] {
    let training_has_middle = tab == "Training" && rows.iter().any(|row| row.tab == "Training" && row.column == "Middle");
    if tab == "Timings" || training_has_middle { &["Left", "Middle", "Right"] } else { &["Left", "Right"] }
}

fn column_of(row: &Row) -> &str {
    if row.column.is_empty() { "Left" } else { &row.column }
}

/// What goes where on a detail tab: `load_all_tabs_content` without the
/// widgets. Empty columns are left out, so a tab whose rows all sit on the
/// left is drawn as one column across the tab.
pub fn detail_layout(rows: &[Row], tab: &str) -> Vec<DetailColumn> {
    // Diagnostic rows are summarised into one line on the tab, and kept in
    // full in the table, which is where anyone chasing a blank reading will
    // look.
    let tab_rows: Vec<&Row> = rows.iter().filter(|row| row.tab == tab && !row.extra_bool("diagnostic")).collect();
    // A category is a section for each run of consecutive rows that carry it.
    let mut categories: Vec<(String, Vec<String>)> = Vec::new();
    for row in &tab_rows {
        match categories.last_mut() {
            Some((category, names)) if *category == row.category => names.push(row.name.clone()),
            _ => categories.push((row.category.clone(), vec![row.name.clone()])),
        }
    }
    let keys = detail_column_keys(rows, tab);
    let has = |key: &str| keys.contains(&key);
    let timings_layout: &[(&str, &str)] =
        if tab == "Timings" && has("Middle") { timings_three_column_layout(categories.iter().map(|(c, _)| c.as_str())) } else { &[] };
    // A tab whose rows all name one column is drawn as one column, the
    // channel-pinned blocks included.
    let single_column = !tab_rows.iter().any(|row| column_of(row) != "Left" && has(column_of(row)));

    let mut left = Vec::new();
    let mut middle = Vec::new();
    let mut right = Vec::new();
    for (category, names) in categories {
        let mut column = tab_rows.iter().find(|row| row.category == category).map_or("Left", |row| column_of(row));
        if let Some((_, mapped)) = timings_layout.iter().find(|(c, _)| *c == category) {
            column = mapped;
        }
        if single_column {
            column = "Left";
        }
        match column {
            "Left" => left.push((category, names)),
            "Middle" if has("Middle") => middle.push((category, names)),
            _ => right.push((category, names)),
        }
    }
    let order: Option<&[&str]> = match tab {
        "Timings" => Some(TIMINGS_SECTION_ORDER),
        "Training" => Some(SKEW_SECTION_ORDER),
        "IMC" => Some(IMC_SECTION_ORDER),
        _ => None,
    };
    // Index the first matching row per (category, name) once in O(R) so
    // building sections below is O(R) instead of O(R^2).
    let mut first_index: HashMap<(&str, &str), usize> = HashMap::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        first_index.entry((row.category.as_str(), row.name.as_str())).or_insert(index);
    }
    let mut columns = Vec::new();
    for (key, sections) in [("Left", left), ("Middle", middle), ("Right", right)] {
        let sections = match order {
            Some(order) => ordered_sections(sections, order),
            None => sections,
        };
        // A name with no matching row is skipped when the section is built.
        let sections: Vec<DetailSection> = sections
            .into_iter()
            .map(|(name, names)| {
                let rows = names
                    .iter()
                    .filter_map(|n| first_index.get(&(name.as_str(), n.as_str())).copied())
                    .collect();
                DetailSection { name, rows }
            })
            .collect();
        if !sections.is_empty() {
            columns.push(DetailColumn { key, sections });
        }
    }
    columns
}

/// One drawn line of a detail column, holding the galleys already shaped during
/// measurement so `show_detail` paints each line without shaping text twice.
enum Line {
    Heading {
        text: Option<Arc<Galley>>,
        channel: Option<Arc<Galley>>,
    },
    Row {
        label: Option<Arc<Galley>>,
        value: Option<Arc<Galley>>,
        color: Color32,
    },
}

/// A column's lines and where its values end.
struct Measured {
    lines: Vec<Line>,
    /// The values' right edge, from the column's left.
    text_width: f32,
    /// Whether any section reads two channels.
    dual: bool,
}

/// Round a leading column up to an even width, as the Tk build had to:
/// CustomTkinter's draw engine fills an even number of pixels and drops the
/// remainder, so an odd column left a hairline down the seam. The pixel it
/// is rounded up by went to the values, which are right-aligned, so they
/// move with it and the gutter stays 25.
pub fn even_text_width(text_width: f32, gap: f32) -> f32 {
    let with_gap = (text_width + gap).round() as i64;
    text_width + (with_gap % 2) as f32
}

fn measure_column(ui: &Ui, ctx: &TabContext, tab: &str, column: &DetailColumn, font: &FontId, bold: &FontId, filter: &DetailFilter) -> Measured {
    let painter = ui.painter();
    let palette = ctx.palette;
    let shape = |text: &str, font: &FontId, color: Color32| -> (Option<Arc<Galley>>, f32) {
        if text.is_empty() {
            return (None, 0.0);
        }
        let g = draw::galley(painter, text, font, color);
        let w = g.size().x.round();
        (Some(g), w)
    };
    let width = |text: &str, font: &FontId| draw::text_width(painter, text, font);
    let gap = if tab == "Training" { TRAINING_COLUMN_GAP } else { COLUMN_GAP };
    // System Info pairs a long OS name and motherboard model on the left
    // with Graphics on the right. Sharing one name/value width across every
    // section made both halves request the sum of their unrelated longest
    // strings and overflow the window, so there each section keeps its own
    // widths and only the values' edge is shared; the dense timing tabs
    // share one name width down the whole column.
    let per_section = tab == "System Info" || tab == "Training";
    let continuous = CONTINUOUS_SECTION_TABS.contains(&tab);

    let all = ctx.all_modules();
    let mut lines = Vec::new();
    let mut labelled = false;
    let (mut names_w, mut values_w) = (0.0f32, 0.0f32);
    let mut edge = 0.0f32;
    let mut all_modules_header_w: Option<f32> = None;
    for section in &column.sections {
        let dual = section.rows.iter().any(|&i| ctx.rows()[i].is_dual());
        let mut heading = section.name.to_uppercase();
        if let Some(bit) = filter.dq { heading = heading.replace("DQ0–7", &format!("DQ{bit}")); }
        if let Some(lane) = filter.byte {
            heading = heading.replace("BYTE 0–7", &format!("BYTE {lane}"));
        }
        let (heading_galley, heading_w) = shape(&heading, bold, palette.value);
        let channel = if continuous && dual && !labelled && !filter.by_channel {
            let (a, b) = ctx.channel_headers(section.rows.first().copied(), "A", "B");
            Some(ctx.detail_channel_header(&a, &b))
        } else {
            None
        };
        labelled |= dual;
        let (mut section_names, mut section_values) = (0.0f32, 0.0f32);
        // The heading shares the row grid only when it carries channel
        // names; a plain heading sits above the grid and is not measured.
        if dual && continuous {
            section_names = section_names.max(heading_w);
        }
        let channel_galley = if let Some(text) = &channel {
            let (g, w) = shape(text, bold, palette.text);
            section_values = section_values.max(w);
            // The Tk grid measured its columns once, in the all-modules
            // view, and a narrower selection never shrank them.
            let all_w = *all_modules_header_w
                .get_or_insert_with(|| width(&detail_channel_header(None, "", ""), bold));
            section_values = section_values.max(all_w);
            g
        } else {
            None
        };
        lines.push(Line::Heading { text: heading_galley, channel: channel_galley });
        for &index in &section.rows {
            let row = &ctx.rows()[index];
            let (label, value) = if filter.by_channel {
                let ch = if column.key == "CHA" { Channel::A } else { Channel::B };
                if tab == "Timings" {
                    let one = TabContext { selected: Some(ch), ..*ctx };
                    (row.name.clone(), one.filtered_text(index, filter))
                } else {
                    (rtl_label(row, column.key), ctx.side(index, ch))
                }
            } else {
                let label = match filter.imc {
                    Some(ImcView::Refresh) if row.name == "Nominal 1× Refresh Gap Check" => row.label().into(),
                    Some(ImcView::SpdLimits) if row.name == "tRC" => "tRC lower bound (tRAS + tRP)".into(),
                    None | Some(ImcView::Clocks | ImcView::MrTimings | ImcView::RailHistory | ImcView::SpdLimits) =>
                        row.label().to_string(),
                    _ => row.name.clone(),
                };
                (label, ctx.filtered_text(index, filter))
            };
            let color = ctx.value_color(index);
            let (label_galley, lw) = shape(&label, font, palette.text);
            let (value_galley, vw) = shape(&value, font, color);
            section_names = section_names.max(lw);
            section_values = section_values.max(vw);
            if ctx.selected.is_some() && row.is_dual() && !filter.by_channel {
                section_values = section_values.max(width(&all.filtered_text(index, filter), font));
            }
            lines.push(Line::Row { label: label_galley, value: value_galley, color });
        }
        if per_section {
            // Only a section with values keeps the gap after its names.
            let gap = if section_values > 0.0 { gap } else { 0.0 };
            edge = edge.max(section_names + gap + section_values);
        }
        names_w = names_w.max(section_names);
        values_w = values_w.max(section_values);
    }
    if !per_section {
        edge = names_w + if values_w > 0.0 { gap } else { 0.0 } + values_w;
    }
    let dual = column.sections.iter().any(|section| section.rows.iter().any(|&i| ctx.rows()[i].is_dual()));
    Measured { lines, text_width: edge, dual }
}

/// Whether a tab bands its rows, and on which: only the tabs in
/// SHADED_TABS, alternating from an unshaded first row.
pub fn shade_row(tab: Option<&str>, data_row: usize) -> bool {
    tab.is_some_and(|tab| SHADED_TABS.contains(&tab)) && data_row % 2 == 1
}

/// Where one detail column goes.
pub struct ColumnGeometry {
    /// Its bordered panel.
    pub panel: Rect,
    /// Where its names start.
    pub left: f32,
    /// Where its values end.
    pub value_edge: f32,
    /// What the column's text needs across, from `left` to its frame's edge.
    pub frame_width: f32,
    lines: Vec<Line>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl ColumnGeometry {
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The channel names this column's headings carry: one, on its first
    /// two-channel section, or none.
    pub fn channel_labels(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter_map(|line| match line {
                Line::Heading { channel: Some(galley), .. } => Some(galley.text()),
                _ => None,
            })
            .collect()
    }
}

/// A detail tab laid out in `area`.
pub struct DetailGeometry {
    pub columns: Vec<ColumnGeometry>,
    pub pitch: f32,
}

impl DetailGeometry {
    /// The height the tab's tallest column needs, insets included.
    pub fn needed_height(&self) -> f32 {
        let lines = self.columns.iter().map(ColumnGeometry::line_count).max().unwrap_or(0);
        2.0 * PANEL_PADY + self.pitch * lines as f32
    }

    /// The width the columns need: every panel at its content's width.
    pub fn needed_width(&self) -> f32 {
        match (self.columns.first(), self.columns.last()) {
            (Some(first), Some(last)) => last.left + last.frame_width + PANEL_PADX - first.panel.left(),
            _ => 0.0,
        }
    }

    /// Reposition an already-measured geometry from `from` into `to` (e.g. a ScrollArea's inner
    /// rect) without re-running layout or text measurement.
    fn reposition(&mut self, from: Rect, to: Rect) {
        let dx = to.left() - from.left();
        let last = self.columns.len().saturating_sub(1);
        for (index, col) in self.columns.iter_mut().enumerate() {
            let panel_left = col.panel.left() + dx;
            let panel_right = if index == last {
                to.right().max(panel_left)
            } else {
                col.panel.right() + dx
            };
            col.panel = Rect::from_min_max(pos2(panel_left, to.top()), pos2(panel_right, to.bottom()));
            col.left += dx;
            col.value_edge += dx;
        }
    }
}

// The PHY override uses two words for a selected register file (e.g. Rx R2).
// Reject incomplete vectors so a missing position cannot shift later lanes.
fn phy_bytes(mut text: &str) -> [&str; 8] {
    let mut lanes = [EM_DASH; 8];
    for lane in &mut lanes {
        let first = text.split(' ').next().unwrap_or_default();
        if first.is_empty() { return [EM_DASH; 8] }
        let start = if matches!(first, "Rx" | "Tx" | "Rx+Tx") {
            let Some(rest) = text.get(first.len() + 1..) else { return [EM_DASH; 8] };
            if !matches!(rest.split(' ').next(), Some("R0" | "R1" | "R2" | "R3")) { return [EM_DASH; 8] }
            first.len() + 1
        } else { 0 };
        let end = text[start..].find(' ').map_or(text.len(), |n| start + n);
        *lane = &text[..end];
        text = text.get(end + 1..).unwrap_or_default();
    }
    if text.is_empty() { lanes } else { [EM_DASH; 8] }
}

fn dq_code(text: &str, bit: usize) -> &str {
    if text == "Disabled" { return text }
    let codes = phy_bytes(text);
    if !codes.iter().all(|v| v.len() == 1 && v.as_bytes()[0].is_ascii_hexdigit()) { return EM_DASH }
    codes.get(bit).copied().unwrap_or(EM_DASH)
}

fn filter_sections(columns: &mut Vec<DetailColumn>, rows: &[Row], query: &str, different: Option<&Values>, byte: Option<usize>, dq: Option<usize>) {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() && different.is_none() && byte.is_none() && dq.is_none() { return }
    columns.retain_mut(|column| {
        column.sections.retain_mut(|section| {
            section.rows.retain(|&index| {
                let row = &rows[index];
                if dq.is_some() && !row.extra_bool("dq_codes") { return false }
                if let Some(lane) = byte && !row.extra_bool("phy_bytes") && row.extra_int("phy_byte") != Some(lane as i64) {
                    return false;
                }
                if let Some(values) = different {
                    let Some((a, b)) = values.sides(index) else { return false };
                    let valid = |value: &str| !matches!(value.trim(), "" | "N/A" | EM_DASH);
                    if let Some(bit) = dq {
                        let (a, b) = (dq_code(&a, bit), dq_code(&b, bit));
                        if !valid(a) || !valid(b) || a == b { return false }
                    } else if row.extra_bool("phy_bytes") {
                        let a = phy_bytes(&a);
                        let b = phy_bytes(&b);
                        let differs = |i: usize| valid(a[i]) && valid(b[i]) && a[i] != b[i];
                        if !byte.map_or_else(|| (0..8).any(differs), differs) { return false }
                    } else if !valid(&a) || !valid(&b) || a == b { return false }
                }
                if query.is_empty() { return true }
                let target = format!("{} {} {} {} {}", section.name, row.name, row.label(),
                    row.extra_str("search_alias").unwrap_or_default(),
                    row.extra_str("related_timing").unwrap_or_default()).to_ascii_lowercase();
                query.split_whitespace().all(|word| target.contains(word))
            });
            !section.rows.is_empty()
        });
        !column.sections.is_empty()
    });
}

fn filter_id(tab: &str) -> eframe::egui::Id {
    eframe::egui::Id::unique(("z270-filter", tab))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModeView {
    All,
    Words,
    Bits,
    Register(i64),
    Source(&'static str),
}

impl ModeView {
    const SOURCES: [(Self, &'static str); 9] = [
        (Self::All, "All mode registers"),
        (Self::Words, "Command words"),
        (Self::Bits, "Address bits"),
        (Self::Source("shadow"), "Live MR2 shadow"),
        (Self::Source("retained"), "Last MR6 command"),
        (Self::Source("rank_buffer"), "Staged rank MRS"),
        (Self::Source("bios"), "BIOS references"),
        (Self::Source("estimate"), "Estimates"),
        (Self::Source("comparison"), "Comparisons"),
    ];

    fn matches(self, row: &Row) -> bool {
        let Some(mr) = row.extra_int("mr_number") else { return false };
        match self {
            Self::All => true,
            Self::Words => row.extra_bool("mr_word"),
            Self::Bits => row.extra_bool("mr_bits"),
            Self::Register(number) => mr == number,
            Self::Source(source) => row.extra_str("mr_source") == Some(source),
        }
    }

    fn apply(self, columns: &mut Vec<DetailColumn>, rows: &[Row]) {
        columns.retain_mut(|column| {
            column.sections.retain_mut(|section| {
                section.rows.retain(|&index| self.matches(&rows[index]));
                !section.rows.is_empty()
            });
            !column.sections.is_empty()
        });
    }
}

// Keep the original row indices so Training and IMC use the same samples.
fn vref_section(row: &Row) -> Option<(&'static str, &'static str)> {
    if !matches!(row.tab.as_str(), "Training" | "IMC") { return None }
    match row.category.as_str() {
        "RX Vref Summary" => Some(("Left", "RX Vref Summary")),
        "RX Vref Codes" => Some(("Left", "RX Vref Codes")),
        "Receive Reference (Byte 0–7)" if row.name.starts_with("Rx Vref") => Some(("Left", "RX Vref Estimates (Byte 0–7)")),
        "DRAM Command Vref" => Some(("Left", "DRAM Command Vref")),
        "Last MR6 Command" if row.name.contains("VrefDQ") || row.name.ends_with("DQ VREF") || row.name.ends_with("Training A7")
            => Some(("Right", "DQ Vref · Last MR6 Command")),
        "MR6 VrefDQ Boot Estimates" => Some(("Right", "DQ Vref · Boot Estimates")),
        "Rx Vref Boot Estimates" | "Rx Vref Boot Estimates (Byte 0–7)" => Some(("Left", "RX Vref · Boot Estimates")),
        "Vref Regulation" => Some(("Right", "Vref Regulation")),
        _ if row.name.ends_with("Drive Vref Code") || row.name == "DQ ODT Vref Code" => Some(("Right", "Shared Drive and ODT Vref")),
        _ if row.name == "Rx Vref Scan Limits" => Some(("Left", "RX Vref Scan (Byte 0–7)")),
        _ if row.name.starts_with("Rx Vref Offset DIMM") => Some(("Left", "RX Vref by Rank (Byte 0–7)")),
        _ if row.name.contains("MR6 Staged DQ VREF") => Some(("Right", "DQ Vref · Staged MR6")),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImcView { Vref, Odt, Phy, Command, Power, Drive, Refresh, Dq, Routes, Topology, Clocks, Thermal, MrTimings, Leveling, RailHistory, SpdLimits }

impl ImcView {
    fn section(self, row: &Row) -> Option<(&'static str, &'static str)> {
        if self == Self::Vref { return vref_section(row) }
        if self == Self::SpdLimits {
            return match (row.tab.as_str(), row.category.as_str(), row.name.as_str()) {
                ("Timings", "JEDEC Channel Limits (nCK)", _) => Some(("Right", "JEDEC Channel Limits (nCK)")),
                ("Timings", _, "tCL" | "tRCD" | "tRP" | "tRAS" | "tRC") => Some(("Left", "Controller Primary")),
                ("Timings", _, "tRRD_S" | "tRRD_L" | "tFAW" | "tWR" | "tWTR_S" | "tWTR_L" | "tCCD_L") =>
                    Some(("Left", "Controller Secondary")),
                ("Timings", _, "tREFI" | "tRFC" | "tXSR" | "tXSDLL") => Some(("Left", "Programmed Refresh and Exit")),
                ("Timings", "General", "Timings DDR Rate" | "Timings MCLK" | "DDR Clock Period") => Some(("Right", "Timing Clock")),
                (_, "DRAM Thermal State", "Thermal 2× Refresh") => Some(("Left", "Thermal Refresh")),
                _ => None,
            }
        }
        if self == Self::RailHistory {
            return match (row.tab.as_str(), row.category.as_str()) {
                ("Voltages", "Rail sample vs startup") => Some(("Left", "Latest vs Startup")),
                ("Voltages", "Min / Mean / Max (valid samples)") => Some(("Right", "Min / Mean / Max (valid samples)")),
                _ => None,
            }
        }
        if self == Self::Leveling {
            let name = row.name.as_str();
            return match (row.tab.as_str(), row.category.as_str()) {
                ("RTL", "Write Leveling") if row.extra_int("rtl_channels") != Some(0) => Some(("Right", "Write Delay")),
                ("RTL", "BIOS 1302 Read Leveling" | "I/O Latency" | "Round Trip Latency")
                    if row.extra_int("rtl_channels") != Some(0) => Some(("Left", "Read Delay")),
                ("Training", _) if name.starts_with("Receive Enable PI DIMM") => Some(("Left", "Receive PI by Byte")),
                ("Training", _) if name.starts_with("Tx DQ PI DIMM") || name.starts_with("Tx DQS PI DIMM") =>
                    Some(("Right", "Transmit PI by Byte")),
                ("Training", group) if group.starts_with("BIOS 1302 Write Leveling ") =>
                    Some(("Right", "PI at BIOS Write Reference")),
                _ => None,
            }
        }
        if self == Self::MrTimings {
            return match (row.tab.as_str(), row.category.as_str(), row.name.as_str()) {
                ("Timings", _, "tCL" | "tCWL" | "tWRPRE" | "tRDPRE" | "tWR") => Some(("Left", "Controller and Recovery")),
                ("Timings", _, "tCWL (DRAM)") | ("Training", "DDR4 MR2 Shadow", "MR2 Payload" | "DRAM Write CRC") =>
                    Some(("Left", "MR2 Shadow")),
                ("Timings", _, "tCCD_L" | "tRDRD_sg" | "tWRWR_sg") => Some(("Left", "Same Bank Group")),
                ("Timings", "MR Command Timings", _) => Some(("Left", "Command Snapshots")),
                ("Timings", "DDR4 Timing Comparison", _) => Some(("Right", "Recovery Comparisons")),
                ("Training", "MR Code Matches (calculated)", _) => Some(("Right", "Calculated MR Codes")),
                _ => None,
            }
        }
        if self == Self::Thermal {
            return match (row.tab.as_str(), row.category.as_str(), row.name.as_str()) {
                ("IMC", "DRAM Thermal Policy", _) => Some(("Left", "Programmed Policy")),
                ("IMC", "DIMM 0 Thermal Policy" | "DIMM 1 Thermal Policy", _) => Some(("Left", "DIMM Threshold and Budget Codes")),
                ("IMC", _, "CKE Thermal Throttle Policy") => Some(("Left", "CKE Policy")),
                ("IMC", "Thermal Monitoring", _) => Some(("Right", "Status and Selected Budget")),
                (_, "DRAM Thermal State", "DRAM Thermal Events") => Some(("Right", "Recorded Events")),
                (_, "DRAM Thermal State", name) if name.ends_with("Throttle Counter") => Some(("Right", "DIMM Throttle Time")),
                (_, "DRAM Thermal State" | "DRAM Power Limits", _) if row.extra_bool("main_window_live") =>
                    Some(("Right", if row.category == "DRAM Power Limits" { "DRAM Power Limits" } else { "Current Events" })),
                _ => None,
            };
        }
        if self == Self::Clocks {
            return match (row.tab.as_str(), row.category.as_str(), row.name.as_str()) {
                ("IMC", "Memory Clock Setup", "Active Reference · Run / Fuse") =>
                    Some(("Right", "Reference Limits")),
                ("IMC", "Memory Clock Setup", "Running MCLK" | "Running QCLK") =>
                    Some(("Left", "Controller Clocks")),
                ("IMC", "Memory Clock Setup", "BIOS Requested MCLK" | "MRC Latched MCLK")
                    | ("System Info", "Memory Clock Setup", _)
                    | ("IMC", "Features", "Realtime Memory" | "Memory Clock Request") =>
                    Some(("Left", "BIOS Request and MRC Latch")),
                ("IMC", "Memory Clock Setup", _) => Some(("Left", "Timing Snapshot and Firmware")),
                (_, "Clocks", _) if row.extra_bool("main_window_live") => Some(("Left", "Controller Clocks")),
                ("IMC", "CPU Capabilities", "CPU DDR4 100 MHz Reference Fuse Rate" | "CPU DDR4 Fused Rate Limit"
                    | "CPU Memory Overclocking") => Some(("Right", "Reference Limits")),
                ("IMC", "DLL Bandwidth", _) => Some(("Right", "DLL Bandwidth at Startup")),
                ("System Info", "Clocks", "Uncore" | "Uncore Ratio" | "FCLK" | "FCLK Ratio" | "BCLK" | "Core Ratio")
                    | ("System Info", "Processor", "CPU Base Ratio" | "CPU Max Ratio" | "CPU Base Frequency" | "CPU Max Frequency")
                    => Some(("Right", "CPU, Ring and System Agent")),
                _ => None,
            };
        }
        if self == Self::Topology {
            return match (row.tab.as_str(), row.category.as_str(), row.name.as_str()) {
                ("System Info", "Memory", "Channels" | "Memory Capacity") => Some(("Left", "Memory Configuration")),
                ("IMC", "DIMM Geometry", _) => Some(("Left", "Sockets and Trained Ranks")),
                ("IMC", "Channel Interleave", _) => Some(("Left", "Channel Selection")),
                ("IMC", "Features", "Rank Interleave" | "Enhanced Interleave Mode" | "High-order Rank Interleave"
                    | "High-order Interleave Address") => Some(("Left", "Interleave Settings")),
                ("Training", "Command", name) if name.starts_with("DIMM ") => Some(("Left", "Scheduler Wiring")),
                ("IMC", "CPU Capabilities", _) => Some(("Right", "CPU Capabilities")),
                ("IMC", "Features", "Error Correction" | "Memory Scrambler") => Some(("Right", "Controller Features")),
                ("IMC", "Firmware Memory Map", _) => Some(("Right", "Address Spans and Reservations")),
                ("IMC", "Firmware Memory Locks", _) => Some(("Right", "Firmware Locks")),
                ("IMC", "DMA Protected Range", _) => Some(("Right", "DMA Protected Range")),
                _ => None,
            };
        }
        if self == Self::Routes {
            return match (row.tab.as_str(), row.category.as_str()) {
                ("Training", "Controller DQ Routing") => Some(("Left", "Controller Selectors")),
                ("Training", group) if group.starts_with("Routed DQ DIMM") => Some(("Left", "Groups · DQ0 / 16 / 32 / 48")),
                ("IMC", "Routed Pin Codes") => Some(("Right", "Pin · Rx Delay / Tx Delay / Rx Vref")),
                _ => None,
            };
        }
        if self == Self::Dq {
            return match (row.tab.as_str(), row.category.as_str()) {
                ("IMC", "DQ Deskew (Byte 0–7)") => Some(("Left", "Deskew by Byte")),
                ("Training", group) if group.starts_with("DQ Skew DIMM") => Some(("Left", "PI Differences and Bit Spans")),
                ("Training", group) if group.starts_with("DQ Endpoints DIMM") => Some(("Right", "Hex Code @ DQ Indices by Byte")),
                ("Training", group) if row.extra_bool("dq_codes") => match group {
                    g if g.starts_with("Rx DQ Bit Delay") => Some(("Left", "Rx Delay · DQ0–7")),
                    g if g.starts_with("Rx DQ Bit Vref") => Some(("Right", "Rx Vref · DQ0–7")),
                    g if g.starts_with("Tx DQ Bit Delay") => Some(("Left", "Tx Delay · DQ0–7")),
                    _ => None,
                },
                _ => None,
            };
        }
        if self == Self::Refresh {
            return match (row.tab.as_str(), row.category.as_str(), row.name.as_str()) {
                ("Timings", "Refresh timings", "tXS Offset" | "tXSDLL" | "tXSR" | "tZQOPER" | "tZQCS" | "ZQCS Period"
                    | "ZQCS Interval" | "Rank Idle" | "tREFIns" | "tRFCns") => None,
                ("Timings", "Refresh timings", _) => Some(("Left", "Channel Refresh Timings")),
                ("Timings", "JEDEC Channel Limits (nCK)", "SPD tRFC1" | "SPD tRFC2" | "SPD tRFC4") =>
                    Some(("Right", "JEDEC Refresh Limits (nCK)")),
                ("Timings", _, "Nominal 1× Refresh Gap Check") => Some(("Left", "Timing Checks")),
                ("IMC", "DDR4 Low Power References", "Max gap vs 70.2 µs") => Some(("Left", "Timing Checks")),
                ("IMC", "Refresh", _) => Some(("Left", "Scheduling and Stagger")),
                ("IMC", "DRAM Thermal Policy", "Refresh Mode" | "Temperature-controlled Refresh" | "DRAM Thermal Loop"
                    | "External Thermal Input" | "DRAM Thermal Policy Lock")
                    | (_, "DRAM Thermal State", "Thermal 2× Refresh") => Some(("Right", "Thermal Refresh Policy")),
                ("IMC", "Temperature-controlled Refresh by Rank", _) => Some(("Right", "Rank Temperature Codes")),
                ("IMC", "Refresh Interval by Rank", _) => Some(("Right", "Rank Estimates · Before Thermal Overrides")),
                _ => None,
            };
        }
        if self == Self::Drive {
            if !matches!(row.tab.as_str(), "Training" | "IMC") { return None }
            return match row.category.as_str() {
                "DQ Code Ranges" => Some(("Left", "DQ Ranges by Byte")),
                "Data Compensation (Byte 0–7)" => Some(("Left", "Signed Trims (Byte 0–7)")),
                "DQ Base + Trim (Byte 0–7)" => Some(("Left", "Combined Codes (Byte 0–7)")),
                "Data Compensation" => Some(("Left", "Shared DQ and ODT")),
                "Command Compensation" => Some(("Right", "Command")),
                "Control Compensation" => Some(("Right", "Control")),
                "Clock Compensation" => Some(("Right", "Clock")),
                "Compensation Change" => Some(("Right", "Pull-up / Pull-down Change")),
                "SComp (current / initial / change)" => Some(("Right", "SComp · Current / Initial / Change")),
                "Slew Timing" => Some(("Right", "Slew DLL Intervals")),
                "Slew Timing (Byte 0–7)" => Some(("Left", "Slew Model (Byte 0–7)")),
                "Command Buffer Drive" => Some(("Right", "Command Buffer Drive")),
                _ if row.name == "DQ Fixed ODT Check" => Some(("Left", "Shared DQ and ODT")),
                _ => None,
            };
        }
        if self == Self::Power {
            return match (row.tab.as_str(), row.category.as_str(), row.name.as_str()) {
                ("IMC", "DDR4 Low Power References", "Max gap vs 70.2 µs") => None,
                ("IMC", "DDR4 Low Power References", "tPD range (normal 1×)") => Some(("Left", "Power-down Reference")),
                ("IMC", "DDR4 Low Power References", _) => Some(("Right", "Self-refresh Timing Estimates")),
                ("IMC", "Power Down", "Active Power Down Enable" | "Precharge Power Down Enable") =>
                    Some(("Left", "Power-down Policy")),
                ("IMC", "Power Down", "Power Down Entry Delay" | "Read to PD (tRDPDEN)" | "Write to PD (tWRPDEN)"
                    | "Precharge to PD (tPRPDEN)" | "PD CKE Low (tCKE)") => Some(("Left", "Power-down Entry")),
                ("IMC", _, "Self-refresh" | "Self-refresh Idle Counter") => Some(("Right", "Self-refresh")),
                ("IMC", "Idle Counters", _) => Some(("Left", "Programmed Idle Counts")),
                (_, "DRAM Power State", "DRAM Self-refresh Status") => Some(("Right", "Self-refresh")),
                ("IMC", _, "Power Down Control" | "Power Down" | "Power Down Scope" | "Precharge Power Down Exit"
                    | "CKE Thermal Throttle Policy" | "Page Close Idle Timeout" | "Page Close Idle Timer Code"
                    | "APD to PPD Timer Check") => Some(("Left", "Power-down Policy")),
                ("IMC", "Power Down", "APD Exit (tXP)" | "PPD Exit to CAS" | "APD tCKE + Exit" | "PPD tCKE + Exit")
                    => Some(("Left", "Power-down Exit")),
                ("IMC", group, _) if group.ends_with("Energy Model") => Some(("Right", "DIMM Energy Model")),
                ("Timings", _, "tXSR" | "tXSDLL" | "tXS Exit Margin Check" | "tXSDLL vs DLL Minimum")
                    => Some(("Right", "Self-refresh Exit")),
                ("Timings", "DDR4 Low Power Minimums", _) => Some(("Right", "DDR4 Minimums · CA Parity Off")),
                ("Timings", "Power down", _) => Some(("Left", "Programmed Timings")),
                ("Training" | "IMC", _, "Low-power Auto Self Refresh") => Some(("Right", "DDR4 MR2 Shadow")),
                _ => None,
            };
        }
        if self == Self::Command {
            return match (row.tab.as_str(), row.category.as_str(), row.name.as_str()) {
                ("System Info", _, "CMD Stretch") => Some(("Left", "Command Rate")),
                ("IMC" | "Training", "Command", name) if name.starts_with("N:1") => Some(("Left", "N:1 Scheduler")),
                ("IMC", "Command", "CMD Stretch Code") => Some(("Left", "Command Rate")),
                ("Training", "Command", name) if name.starts_with("DIMM ") => Some(("Left", "DIMM Routing")),
                ("Training", "Command", _) => Some(("Left", "Command Bus")),
                ("Timings", _, "tCPDED" | "tMOD" | "tCAL") => Some(("Left", "Command Timings")),
                ("Timings", _, "tMOD Minimum Check" | "tCPDED Minimum Check") => Some(("Left", "Timing Checks")),
                ("Training", _, "MR4 Init vs Controller tCAL") => Some(("Left", "BIOS Init Comparison")),
                ("Training", "Command Phases (PI 0–1)", _) => Some(("Right", "Command Phases (PI 0–1)")),
                ("Training", "Command Equalization", _) => Some(("Right", "Command Equalization")),
                ("Training", "Command Buffer Drive", _) => Some(("Right", "Command Buffer Drive")),
                ("Training", "Signal Buffer Drive", name) if name.contains("Command") => Some(("Right", "Command Buffer Drive")),
                ("Training", "Rank Command Buffer", _) => Some(("Right", "Staged Rank Command")),
                _ => None,
            };
        }
        if self == Self::Phy {
            if !matches!(row.tab.as_str(), "Training" | "IMC" | "RTL") { return None }
            return match row.category.as_str() {
                "DDR I/O Control" => Some(("Left", "DDR I/O Control")),
                "DLL Bandwidth" => Some(("Left", "DLL Bandwidth")),
                "PHY Maintenance" => Some(("Left", "PHY Maintenance")),
                "PHY DLL" if row.extra_bool("phy_bytes") => Some(("Left", "Data DLL (Byte 0–7)")),
                "PHY DLL" => Some(("Right", "Signal DLL")),
                "Signal DLL Policy" => Some(("Right", "Signal DLL Policy")),
                "PHY Rank Selection" => Some(("Right", "PHY Rank Selection")),
                "PHY Reference PI" | "Command Phases (PI 0–1)" => Some(("Right", "Reference and Command PI")),
                "PHY Buffer Overrides" => Some(("Right", "Signal Buffer Overrides")),
                "Rank Signal Phases" => Some(("Right", "Rank Signal Phases")),
                "PI Code Differences" => Some(("Right", "PI Code Differences")),
                "BIOS 1302 DLL Check (Byte 0–7)" => Some(("Left", "DLL vs BIOS (Byte 0–7)")),
                "PHY Buffer Policy (Byte 0–7)" => Some(("Left", "Buffer Policy (Byte 0–7)")),
                "Receive Controls (Byte 0–7)" => Some(("Left", "Receive Controls (Byte 0–7)")),
                _ if row.name.starts_with("Receive Enable PI Range DIMM") => Some(("Left", "Receive Enable PI Range")),
                _ if row.name.starts_with("Receive Enable PI DIMM") => Some(("Left", "Receive Enable PI (Byte 0–7)")),
                _ => None,
            };
        }
        if !matches!(row.tab.as_str(), "Training" | "IMC" | "Timings") { return None }
        match row.category.as_str() {
            "ODT" | "ODT DELAY" => Some(("Left", "Controller ODT Pins")),
            "ODT Pin Matrix" | "ODT Pin Timing by Rank" => Some(("Left", "Pin Windows by Target Rank")),
            "ODT Pin Routing" => Some(("Left", "Target Ranks by Pin")),
            "ODT Timing Checks" => Some(("Left", "Read Timing Checks")),
            "ODTL (controller, 1 tCK)" => Some(("Left", "Controller ODTL · 1 tCK")),
            "DDR4 MR2 Shadow" if row.name != "Low-power Auto Self Refresh" => Some(("Right", "DDR4 MR2 Shadow")),
            "ODTL (MR2 CWL, 1 tCK)" | "Nominal Write ODT (1 tCK Preamble)" => Some(("Right", "Nominal DRAM ODT · 1 tCK")),
            "Nominal ODT (2 tCK Preamble)" => Some(("Right", "Nominal DRAM ODT · 2 tCK")),
            "DDR4 Preamble Reference" => Some(("Right", "Preamble Options")),
            category if category.ends_with("RTT BIOS Init Reference") => Some(("Right", "RTT · BIOS Init Reference")),
            _ if matches!(row.name.as_str(), "tCL" | "tCWL") => Some(("Left", "Controller Latencies")),
            _ if row.extra_bool("phy_bytes") && row.name.contains("ODT") && row.name.contains(" if ") => Some(("Right", "ODT Estimates (Byte 0–7)")),
            _ if row.extra_bool("phy_bytes") && row.name.contains("ODT") => Some(("Left", "PHY ODT (Byte 0–7)")),
            _ if row.name.starts_with("DQ ODT ") || row.name.starts_with("DQ Fixed ODT") || row.name == "DQ Static ODT"
                => Some(("Right", "DQ ODT Compensation")),
            _ if row.name.contains("Staged RTT") || row.name.ends_with("Staged RON") => Some(("Right", "Staged Rank Command")),
            _ => None,
        }
    }
}

fn imc_layout(rows: &[Row], view: ImcView) -> Vec<DetailColumn> {
    let mut columns = ["Left", "Right"].map(|key| DetailColumn { key, sections: vec![] });
    for (index, row) in rows.iter().enumerate() {
        let Some((key, name)) = view.section(row) else { continue };
        let sections = &mut columns[usize::from(key == "Right")].sections;
        if let Some(s) = sections.iter_mut().find(|s| s.name == name) {
            s.rows.push(index);
        } else {
            sections.push(DetailSection { name: name.into(), rows: vec![index] });
        }
    }
    columns.into_iter().filter(|c| !c.sections.is_empty()).collect()
}

#[derive(Default, Clone)]
struct DetailFilter {
    query: String,
    by_channel: bool,
    populated_only: bool,
    imc: Option<ImcView>,
    mode: Option<ModeView>,
    register: Option<i64>,
    differences: bool,
    show_ns: bool,
    show_refs: bool,
    byte: Option<usize>,
    dq: Option<usize>,
    rank: Option<i64>,
}

impl DetailFilter {
    fn matches_mode(&self, row: &Row) -> bool {
        self.mode.is_none_or(|source| source.matches(row))
            && self.register.is_none_or(|mr| ModeView::Register(mr).matches(row))
    }

    // Keep compatible selections when narrowing a mode view. A channel
    // shadow has no rank, and a per-device command has just one byte.
    fn training_choices(&mut self, ctx: &TabContext) -> ([bool; 4], [bool; 8]) {
        let mut ranks = [false; 4];
        let mut bytes = [false; 8];
        let eligible = ctx.rows().iter().filter(|row| {
            let included = self.imc.map_or_else(|| row.tab == "Training", |view| view.section(row).is_some());
            included && ctx.matches_socket(row)
        });
        if self.mode.is_some_and(|mode| !eligible.clone().any(|r| mode.matches(r))) {
            self.mode = None;
            self.register = None;
        }
        if let Some(mr) = self.register
            && !eligible.clone().any(|r| r.extra_int("mr_number") == Some(mr) && self.mode.is_none_or(|m| m.matches(r)))
        {
            self.register = None;
        }
        for row in eligible.clone().filter(|r| self.matches_mode(r)) {
            if let Some(rank @ 0..=3) = row.extra_int("controller_rank")
                && row.extra_int("rank_channels").is_some_and(|mask| mask != 0)
            {
                ranks[rank as usize] = true;
            }
        }
        if self.rank.is_some_and(|r| !ranks[r as usize]) { self.rank = None }
        for row in eligible.filter(|r| self.matches_mode(r)
            && self.rank.is_none_or(|id| r.extra_int("controller_rank") == Some(id)))
        {
            if row.extra_bool("phy_bytes") { bytes.fill(true); break }
            if let Some(lane @ 0..=7) = row.extra_int("phy_byte") { bytes[lane as usize] = true }
        }
        if self.byte.is_some_and(|b| !bytes[b]) { self.byte = None }
        (ranks, bytes)
    }
}

fn filter_bar(ui: &mut Ui, ctx: &TabContext, tab: &str, area: &mut Rect) -> bool {
    let mut sample = false;
    let id = filter_id(tab);
    let mut filter = ui.data(|data| data.get_temp::<DetailFilter>(id)).unwrap_or_default();
    let mut bar = ui.new_child(UiBuilder::new().id_salt(id).max_rect(*area));
    let response = bar.horizontal_wrapped(|ui| {
        ui.add(eframe::egui::TextEdit::singleline(&mut filter.query)
            .desired_width(220.0).hint_text("Filter settings or sections"));
        if matches!(tab, "Timings" | "Training" | "IMC" | "RTL")
            && let Some(index) = ctx.rows().iter().position(|r| r.name == "Timing Snapshot Clock Check")
        {
            let status = ctx.values.text(index);
            if status.starts_with("Rate changed") || status == "Reference changed" {
                ui.colored_label(ui.visuals().warn_fg_color, format!("{status} · Reopen Viewer to refresh timing calculations"));
            }
        }
        if tab == "Voltages" && ctx.rows().iter().any(|r| r.tab == tab && r.refresh.is_some()) {
            sample = ui.button("Sample now")
                .on_hover_text("Read the board rails once and compare with startup. Summary and SPD keep their original readings.").clicked();
            let selected = filter.imc == Some(ImcView::RailHistory);
            if ui.selectable_label(selected, "Rail history")
                .on_hover_text("Successful Voltages samples since launch. Excludes startup and continuous Telemetry readings.").clicked()
            {
                filter.imc = (!selected).then_some(ImcView::RailHistory);
            }
        }
        if tab == "Training" {
            let title = ModeView::SOURCES.iter().find(|(view, _)| Some(*view) == filter.mode)
                .map_or("Mode registers", |(_, label)| *label);
            ui.menu_button(title, |ui| {
                if ui.selectable_value(&mut filter.mode, None, "All training").clicked() {
                    filter.register = None;
                    ui.close();
                }
                for (mode, label) in ModeView::SOURCES {
                    if ctx.rows().iter().any(|row| ctx.matches_socket(row) && mode.matches(row))
                        && ui.selectable_value(&mut filter.mode, Some(mode), label).clicked()
                    {
                        ui.close();
                    }
                }
            });
            let title = filter.register.map_or_else(|| "Any MR".into(), |n| format!("MR{n}"));
            ui.menu_button(title, |ui| {
                if ui.selectable_value(&mut filter.register, None, "Any MR").clicked() { ui.close() }
                for number in 0..=6 {
                    if ctx.rows().iter().any(|r| ctx.matches_socket(r) && ModeView::Register(number).matches(r)
                        && filter.mode.is_none_or(|m| m.matches(r)))
                        && ui.selectable_value(&mut filter.register, Some(number), format!("MR{number}")).clicked()
                    {
                        if filter.mode.is_none() { filter.mode = Some(ModeView::All) }
                        ui.close();
                    }
                }
            });
        }
        if tab == "RTL" && ctx.rows().iter().any(|r| r.extra_int("rtl_channels").is_some_and(|v| v != 0)) {
            if ui.checkbox(&mut filter.by_channel, "By channel")
                .on_hover_text("Compare RTL, IOL, write delay and encoding limits by rank. B numbers identify bytes that block the next step.").changed()
            {
                filter.imc = None;
                filter.byte = None;
            }
            if ctx.rows().iter().any(|r| r.tab == "RTL" && r.extra_bool("phy_bytes")) {
                let selected = filter.imc == Some(ImcView::Leveling);
                if ui.selectable_label(selected, "Leveling")
                    .on_hover_text("Read and write codes, phase values and limits for each byte. All eight bytes share one rank code.").clicked()
                {
                    filter.by_channel = false;
                    filter.imc = (!selected).then_some(ImcView::Leveling);
                    filter.byte = None;
                }
            }
        }
        if tab == "Timings" {
            if ctx.rows().iter().any(|r| r.category == "Tertiary")
                && ui.selectable_label(filter.by_channel, "Turnarounds")
                    .on_hover_text("Compare read and write delays by channel, bank group, rank and DIMM. R0–R3 are controller ranks.").clicked()
            {
                filter.by_channel = !filter.by_channel;
                filter.imc = None;
                filter.populated_only = false;
                filter.rank = None;
                filter.byte = None;
            }
            for (view, label, hint) in [
                (ImcView::MrTimings, "MR comparison", "Compare controller timings with MR2 shadow, calculated MR codes and available command snapshots."),
                (ImcView::SpdLimits, "SPD limits", "JEDEC requirements across all verified DIMMs on each channel at the captured rate. Includes inactive refresh modes."),
            ] {
                if view == ImcView::SpdLimits && !ctx.rows().iter().any(|r| r.category == "JEDEC Channel Limits (nCK)") { continue }
                let selected = filter.imc == Some(view);
                if ui.selectable_label(selected, label).on_hover_text(hint).clicked() {
                    filter.imc = (!selected).then_some(view);
                    filter.by_channel = false;
                    filter.populated_only = false;
                    filter.rank = None;
                    filter.byte = None;
                }
            }
            if filter.by_channel {
                ui.checkbox(&mut filter.populated_only, "Populated only")
                    .on_hover_text("Keep paths confirmed by both the trained rank map and DIMM geometry. Unknown paths are excluded.");
            }
        }
        if tab == "IMC" {
            for (view, label, hint) in [
                (ImcView::Vref, "Vref", "Receive, command and DQ references. Drive directions share a reference code on Z270."),
                (ImcView::Odt, "ODT", "Compare controller pin timing, nominal DRAM latencies, MR2 and termination settings."),
                (ImcView::Phy, "PHY", "Compare DLL controls, weak lock, receive enable and signal phase codes by channel, rank and byte."),
                (ImcView::Dq, "DQ", "Controller bit codes in hex. A@37 means DQ3 and DQ7 share code A. Select a bit to isolate its value across bytes."),
                (ImcView::Routes, "Routes", "The twelve signals with known controller selectors. B identifies the controller byte. Codes are hexadecimal."),
                (ImcView::Topology, "Topology", "Compare trained ranks, dual-channel coverage, channel selection and firmware reservations. Address spans include reserved memory."),
                (ImcView::Clocks, "Clocks", "Compare the running memory clock with the BIOS request, MRC latch, timing snapshot and active CPU reference fuse."),
                (ImcView::Thermal, "Thermal", "Compare programmed DIMM codes with the selected budget, current events and throttle timers. The codes are raw register values."),
                (ImcView::Command, "Command", "Compare command rates, N:1 triggers, DIMM routing and staged commands. Buffered commands do not confirm current DRAM settings."),
                (ImcView::Power, "Power", "Compare normal and thermal idle counters, power-down delays, self-refresh and modeled DIMM energy."),
                (ImcView::Drive, "Drive", "Inspect drive, ODT and slew codes. B identifies bytes at the low and high ends of each range."),
                (ImcView::Refresh, "Refresh", "Compare channel timings, refresh scheduling and thermal status. Rank estimates exclude independent thermal overrides."),
            ] {
                let selected = filter.imc == Some(view);
                if ctx.rows().iter().any(|r| view.section(r).is_some())
                    && ui.selectable_label(selected, label).on_hover_text(hint).clicked() {
                    filter.imc = (!selected).then_some(view);
                    if filter.imc.is_none() && filter.rank.is_some() { filter.byte = None; }
                }
            }
        }
        if filter.imc != Some(ImcView::Dq) { filter.dq = None }
        let (ranks, bytes) = if tab == "Training" || filter.imc.is_some() {
            filter.training_choices(ctx)
        } else if tab == "Timings" && filter.by_channel {
            let mask = turnaround_masks(ctx).into_iter().map(|(_, sources)| sources).fold(0, |a, b| a | b);
            if filter.rank.is_some_and(|id| mask & (1 << id) == 0) { filter.rank = None }
            ([0, 1, 2, 3].map(|id| mask & (1 << id) != 0), [false; 8])
        } else if filter.by_channel {
            let mut ranks = [false; 4];
            for column in rtl_layout(ctx, &DetailFilter::default()) {
                for index in column.sections.into_iter().flat_map(|s| s.rows) {
                    ranks[ctx.rows()[index].extra_int("controller_rank").unwrap() as usize] = true;
                }
            }
            if filter.rank.is_some_and(|id| !ranks[id as usize]) { filter.rank = None }
            (ranks, [false; 8])
        } else {
            let ranks = ctx.ranks(tab);
            if filter.rank.is_some_and(|id| !ranks[id as usize]) { filter.rank = None }
            (ranks, [ctx.rows().iter().any(|row| row.tab == tab && row.extra_bool("phy_bytes")); 8])
        };
        if ranks.contains(&true) {
            let title = filter.rank.map_or_else(|| "All ranks".to_owned(), |id| format!("MC0 R{id}"));
            ui.menu_button(title, |ui| {
                if ui.selectable_value(&mut filter.rank, None, "All ranks").clicked() { ui.close() }
                for (id, present) in ranks.into_iter().enumerate() {
                    if !present { continue }
                    let label = format!("MC0 R{id} · DIMM {} Rank {}", id / 2, id % 2);
                    if ui.selectable_value(&mut filter.rank, Some(id as i64), label).clicked() {
                        if tab == "IMC" && filter.imc.is_none() { filter.byte = None }
                        ui.close();
                    }
                }
            });
        }
        if bytes.contains(&true) {
            let title = filter.byte.map_or_else(|| "All bytes".to_owned(), |i| format!("Byte {i}"));
            ui.menu_button(title, |ui| {
                if ui.selectable_value(&mut filter.byte, None, "All bytes").clicked() { ui.close() }
                for (i, present) in bytes.into_iter().enumerate() {
                    if !present { continue }
                    if ui.selectable_value(&mut filter.byte, Some(i), format!("Byte {i}")).clicked() {
                        if tab == "IMC" && filter.imc.is_none() { filter.rank = None }
                        ui.close();
                    }
                }
            });
        }
        if filter.imc == Some(ImcView::Dq) {
            ui.menu_button(filter.dq.map_or_else(|| "All DQ".into(), |i| format!("DQ{i}")), |ui| {
                if ui.selectable_value(&mut filter.dq, None, "All DQ").clicked() { ui.close() }
                for bit in 0..8 {
                    if ui.selectable_value(&mut filter.dq, Some(bit), format!("DQ{bit}")).clicked() { ui.close() }
                }
            });
        }
        if matches!(filter.imc, None | Some(ImcView::Odt | ImcView::Command | ImcView::Power | ImcView::Refresh | ImcView::MrTimings | ImcView::SpdLimits)) && matches!(tab, "Timings" | "IMC") && ctx.rows().iter().any(|row| row.tab == tab && row.extra_int("ddr_transfers_per_second").is_some()) {
            ui.checkbox(&mut filter.show_ns, "Show ns");
        }
        if tab == "Timings" && ctx.rows().iter().any(|r| r.extra.contains_key("timing_ref_minimum")) {
            ui.checkbox(&mut filter.show_refs, "Show refs")
                .on_hover_text("Compare CWL, recovery, precharge, CAS spacing, turnaround, power-down, refresh and tMOD in their original units. [ref] uses BIOS 1302 rules. [min] shows a DDR4 lower bound.");
        }
        if ctx.selected.is_none() && ctx.rows().iter().any(|row| row.tab == tab && row.is_dual()) {
            ui.checkbox(&mut filter.differences, "Channel differences")
                .on_hover_text("Show only rows with two available, unequal readings.");
        }
        let all = filter.imc.is_none() && !filter.by_channel && filter.mode.is_none() && filter.register.is_none() && filter.query.is_empty() && !filter.differences && filter.byte.is_none() && filter.rank.is_none();
        if ui.selectable_label(all, "All").clicked() {
            filter.imc = None;
            filter.by_channel = false;
            filter.populated_only = false;
            filter.mode = None;
            filter.register = None;
            filter.query.clear();
            filter.differences = false;
            filter.byte = None;
            filter.dq = None;
            filter.rank = None;
        }
    });
    area.min.y = (response.response.rect.bottom() + 6.0).min(area.bottom());
    ui.data_mut(|data| data.insert_temp(id, filter));
    sample
}

fn filter_rank(layout: &mut Vec<DetailColumn>, ctx: &TabContext, rank: Option<i64>) {
    if ctx.socket.is_none() && rank.is_none() { return }
    layout.retain_mut(|column| {
        column.sections.retain_mut(|section| {
            section.rows.retain(|&index| {
                let row = &ctx.rows()[index];
                ctx.matches_socket(row) && rank.is_none_or(|id| row.extra_int("controller_rank") == Some(id))
            });
            !section.rows.is_empty()
        });
        !column.sections.is_empty()
    });
}

fn rtl_label(row: &Row, key: &str) -> String {
    format!("{} MC0 {key} R{}", row.extra_str("rtl_metric").unwrap(), row.extra_int("controller_rank").unwrap())
}

// RTL metadata already requires the trained rank map to agree with DIMM
// geometry. A selected socket narrows the sources, never the destinations.
fn turnaround_masks(ctx: &TabContext) -> [(u8, u8); 2] {
    let mut masks = [(0, 0); 2];
    for row in ctx.rows().iter().filter(|r| r.extra_str("rtl_metric") == Some("RTL")) {
        let Some(id @ 0..=3) = row.extra_int("controller_rank") else { continue };
        let channels = row.extra_int("rtl_channels").unwrap_or_default();
        for (i, ch) in [Channel::A, Channel::B].into_iter().enumerate() {
            if ctx.selected.is_some_and(|selected| selected != ch) || channels & (1 << i) == 0 { continue }
            masks[i].0 |= 1 << id;
            if ctx.matches_socket(row) { masks[i].1 |= 1 << id; }
        }
    }
    masks
}

fn turnaround_sources(suffix: &str, populated: u8, sources: u8) -> Option<u8> {
    if populated == 0 { return None }
    let mut valid = 0;
    for rank in 0..4 {
        let destinations = match suffix {
            "sg" | "dg" => 1 << rank,
            "dr" => 1 << (rank ^ 1),
            "dd" => if rank < 2 { 0b1100 } else { 0b0011 },
            _ => return None,
        };
        if populated & destinations != 0 { valid |= 1 << rank; }
    }
    Some(valid & sources & populated)
}

fn turnaround_layout(ctx: &TabContext, filter: &DetailFilter) -> Vec<DetailColumn> {
    let masks = turnaround_masks(ctx);
    let timings: Vec<_> = ctx.rows().iter().enumerate()
        .filter(|(_, r)| r.tab == "Timings" && r.category == "Tertiary").collect();
    let mut columns = Vec::new();
    for (i, (key, ch)) in [("CHA", Channel::A), ("CHB", Channel::B)].into_iter().enumerate() {
        if ctx.selected.is_some_and(|selected| selected != ch) { continue }
        let (populated, mut sources) = masks[i];
        if let Some(rank) = filter.rank { sources &= 1 << rank; }
        if sources == 0 && (filter.rank.is_some() || populated != 0) { continue }
        let mut sections = Vec::new();
        for (suffix, scope) in [("sg", "Same bank group"), ("dg", "Other bank group"),
                                ("dr", "Other rank on DIMM"), ("dd", "Other DIMM")] {
            let paths = match turnaround_sources(suffix, populated, sources) {
                None | Some(0) if filter.populated_only => continue,
                None => "unverified".into(),
                Some(0) => "unused".into(),
                Some(mask) => (0..4).filter(|id| mask & (1 << id) != 0)
                    .map(|id| format!("R{id}")).collect::<Vec<_>>().join(","),
            };
            let rows: Vec<_> = timings.iter().filter_map(|&(index, row)| {
                (row.name.rsplit_once('_')?.1 == suffix
                    && row.side(ch)?.read.is_some()).then_some(index)
            }).collect();
            if !rows.is_empty() {
                sections.push(DetailSection { name: format!("{key} · {scope} · {paths}"), rows });
            }
        }
        if !sections.is_empty() { columns.push(DetailColumn { key, sections }); }
    }
    let different = (filter.differences && ctx.selected.is_none()).then_some(ctx.values);
    filter_sections(&mut columns, ctx.rows(), &filter.query, different, None, None);
    columns
}

// Project the original dual rows into two columns. Reuse the cached samples
// so switching views never triggers a second set of controller reads.
fn rtl_layout(ctx: &TabContext, filter: &DetailFilter) -> Vec<DetailColumn> {
    let query = filter.query.to_ascii_lowercase();
    let mut columns = Vec::new();
    for (ch, key, mask) in [(Channel::A, "CHA", 1), (Channel::B, "CHB", 2)] {
        if ctx.selected.is_some_and(|selected| selected != ch) { continue }
        let mut sections: Vec<DetailSection> = Vec::new();
        for (index, row) in ctx.rows().iter().enumerate() {
            let Some(metric) = row.extra_str("rtl_metric") else { continue };
            let Some(rank @ 0..=3) = row.extra_int("controller_rank") else { continue };
            let channels = row.extra_int("rtl_channels").unwrap_or_default();
            if channels & mask == 0 || !ctx.matches_socket(row) || filter.rank.is_some_and(|id| id != rank) { continue }
            let valid = |channel| {
                let value = ctx.side(index, channel);
                let available = match metric {
                    "RTL" => value.parse::<u32>().is_ok_and(|n| n > 0),
                    "IOL" | "WR Add Delay" => value.parse::<u32>().is_ok(),
                    _ => !matches!(value.as_str(), "" | "N/A" | EM_DASH),
                };
                available.then_some(value)
            };
            let Some(value) = valid(ch) else { continue };
            if filter.differences && ctx.selected.is_none() {
                let other = if ch == Channel::A { Channel::B } else { Channel::A };
                if channels != 3 || valid(other).is_none_or(|v| v == value) { continue }
            }
            let target = format!("{} {} {}", rtl_label(row, key), row.label(), row.category).to_ascii_lowercase();
            if !query.split_whitespace().all(|word| target.contains(word)) { continue }
            let name = format!("{metric} {key}");
            if let Some(section) = sections.iter_mut().find(|s| s.name == name) {
                section.rows.push(index);
            } else {
                sections.push(DetailSection { name, rows: vec![index] });
            }
        }
        sections.sort_by_key(|section| match ctx.rows()[section.rows[0]].extra_str("rtl_metric") {
            Some("RTL") => 0,
            Some("IOL") => 1,
            Some("WR Add Delay") => 2,
            Some(name) if name.starts_with("IOL ") => 3,
            _ => 4,
        });
        if !sections.is_empty() { columns.push(DetailColumn { key, sections }); }
    }
    columns
}

/// Lay a detail tab out in `area` without drawing it.
pub fn detail_geometry(ui: &Ui, ctx: &TabContext, tab: &str, area: Rect) -> DetailGeometry {
    let platform = ctx.platform();
    let pitch = theme::row_height_for_tab(platform, tab);
    let size = theme::font_size_for_tab(platform, tab);
    let font = theme::font(size);
    let bold = theme::bold(size);
    let filter = if platform == Platform::Z270Ddr4 {
        ui.data(|data| data.get_temp::<DetailFilter>(filter_id(tab))).unwrap_or_default()
    } else {
        DetailFilter::default()
    };
    let layout = if tab == "Timings" && filter.by_channel {
        turnaround_layout(ctx, &filter)
    } else if filter.by_channel {
        rtl_layout(ctx, &filter)
    } else {
        let mut layout = if let Some(view) = filter.imc { imc_layout(ctx.rows(), view) } else { detail_layout(ctx.rows(), tab) };
        let different = (filter.differences && ctx.selected.is_none()).then_some(ctx.values);
        if platform == Platform::Z270Ddr4 { filter_rank(&mut layout, ctx, filter.rank) }
        if let Some(mode) = filter.mode { mode.apply(&mut layout, ctx.rows()) }
        if let Some(mr) = filter.register { ModeView::Register(mr).apply(&mut layout, ctx.rows()) }
        filter_sections(&mut layout, ctx.rows(), &filter.query, different, filter.byte, filter.dq);
        layout
    };
    let measured: Vec<Measured> = layout.iter().map(|c| measure_column(ui, ctx, tab, c, &font, &bold, &filter)).collect();
    let last = measured.len().saturating_sub(1);
    let mut cell_left = area.left();
    let mut columns = Vec::new();
    for (index, column) in measured.into_iter().enumerate() {
        // Each leading column is its own content plus the gap; the last
        // takes whatever is left, so a narrow tab still fills the window.
        let text_width = if index == last { column.text_width } else { even_text_width(column.text_width, DETAIL_COLUMN_GAP) };
        // A two-channel column keeps an empty second value column, which
        // took a pixel in the Tk grid.
        let frame_width = (text_width + if column.dual { 1.0 } else { 0.0 }).max(DETAIL_COLUMN_MIN_WIDTH);
        let panel_right = if index == last { area.right().max(cell_left) } else { cell_left + PANEL_PADX + frame_width + PANEL_PADX };
        let panel = Rect::from_min_max(pos2(cell_left, area.top()), pos2(panel_right, area.bottom()));
        let left = cell_left + PANEL_PADX;
        columns.push(ColumnGeometry { panel, left, value_edge: left + text_width, frame_width, lines: column.lines });
        cell_left = panel_right + PANEL_COLUMN_SPACING;
    }
    DetailGeometry { columns, pitch }
}

/// Draw one detail tab into `area`, the space below the tab strip. Returns
/// the width its columns need, which can be more than `area` has.
pub fn show_detail(ui: &mut Ui, ctx: &TabContext, tab: &str, mut area: Rect, sample: impl FnOnce()) -> f32 {
    if ctx.platform() == Platform::Z270Ddr4 && matches!(tab, "System Info" | "Timings" | "Training" | "IMC" | "RTL" | "Voltages")
        && filter_bar(ui, ctx, tab, &mut area) {
        sample();
    }
    let geometry = detail_geometry(ui, ctx, tab, area);
    if geometry.columns.is_empty() && ctx.platform() == Platform::Z270Ddr4 {
        ui.new_child(UiBuilder::new().max_rect(area)).label("No matching settings");
        return 0.0;
    }
    let needed = vec2(geometry.needed_width(), geometry.needed_height());
    if needed.y > area.height() + 1.0 || (ctx.platform() == Platform::Z270Ddr4 && needed.x > area.width()) {
        return show_scrolled_detail_with_geometry(ui, ctx, tab, area, needed, geometry).inner;
    }
    paint_detail(ui, ctx, tab, area, geometry);
    needed.x
}

fn show_scrolled_detail_with_geometry(
    ui: &mut Ui, ctx: &TabContext, tab: &str, area: Rect, needed: eframe::egui::Vec2, mut geometry: DetailGeometry,
) -> eframe::egui::scroll_area::ScrollAreaOutput<f32> {
    let mut body = ui.new_child(UiBuilder::new().max_rect(area));
    body.set_clip_rect(body.clip_rect().intersect(area));
    ScrollArea::both().id_salt(("z270-detail", tab)).auto_shrink([false, false]).show(&mut body, |ui| {
        let (_, rect) = ui.allocate_space(needed.max(ui.available_size()));
        geometry.reposition(area, rect);
        paint_detail(ui, ctx, tab, rect, geometry);
        needed.x + (area.width() - rect.width()).max(0.0)
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn show_scrolled_detail(
    ui: &mut Ui, ctx: &TabContext, tab: &str, area: Rect, needed: eframe::egui::Vec2,
) -> eframe::egui::scroll_area::ScrollAreaOutput<f32> {
    let geometry = detail_geometry(ui, ctx, tab, area);
    show_scrolled_detail_with_geometry(ui, ctx, tab, area, needed, geometry)
}

fn paint_detail(ui: &mut Ui, ctx: &TabContext, tab: &str, area: Rect, geometry: DetailGeometry) {
    let painter = ui.painter_at(area);
    let palette = ctx.palette;
    let pitch = geometry.pitch;
    for column in geometry.columns {
        draw::panel(&painter, column.panel, palette);
        let top = area.top() + PANEL_PADY;
        let row_painter = painter.with_clip_rect(column.panel.shrink(1.0));
        for (n, line) in column.lines.into_iter().enumerate() {
            let rect = draw::row_rect(column.left, column.panel.right() - PANEL_PADX, top, pitch, n);
            draw::band(&row_painter, rect, palette, shade_row(Some(tab), n));
            match line {
                Line::Heading { text, channel } => {
                    // On a continuous tab the heading is a row among rows, so
                    // it takes the value colour to stand out from the names
                    // beside it.
                    if let Some(galley) = text {
                        draw::galley_in_row(&row_painter, rect, column.left, Edge::Left, galley, palette.value);
                    }
                    if let Some(galley) = channel {
                        draw::galley_in_row(&row_painter, rect, column.value_edge, Edge::Right, galley, palette.text);
                    }
                }
                Line::Row { label, value, color } => {
                    if let Some(galley) = label {
                        draw::galley_in_row(&row_painter, rect, column.left, Edge::Left, galley, palette.text);
                    }
                    if let Some(galley) = value {
                        draw::galley_in_row(&row_painter, rect, column.value_edge, Edge::Right, galley, color);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Line {
        fn row_text(&self) -> Option<(String, String)> {
            let Line::Row { label, value, .. } = self else { return None };
            let text = |g: &Option<Arc<Galley>>| g.as_ref().map_or_else(String::new, |g| g.text().to_owned());
            Some((text(label), text(value)))
        }
    }
    use crate::ui::layout::tests::row;
    use rochviewer::row::{Side, Value};

    #[test]
    fn z270_system_info_allocates_scroll_space_for_both_gpu_panels() {
        let rows = ["GPU 0", "GPU 1"].into_iter().flat_map(|card| {
            (0..20).map(move |index| Row::new(format!("{card} detail {index}"), card, "System Info", "Right"))
        }).collect();
        let backend = Backend { platform: Platform::Z270Ddr4, rows, unavailable: "N/A" };
        let values = Values::default();
        let palette = Palette::new(false);
        let channel_labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &channel_labels };
        super::super::ui_tests::with_ui(|ui| {
            let area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let height = detail_geometry(ui, &ctx, "System Info", area).needed_height();
            let scroll = show_scrolled_detail(ui, &ctx, "System Info", area, vec2(1111.0, height));
            assert!(scroll.content_size.x >= 1111.0);
            assert!(scroll.content_size.x > scroll.inner_rect.width());
            assert!(scroll.content_size.y >= height);
            assert!(scroll.content_size.y > scroll.inner_rect.height());
            assert!(scroll.inner_rect.bottom() <= area.bottom());
        });
    }

    #[test]
    #[ignore = "needs Z270 hardware"]
    fn z270_mode_register_filter_renders_the_live_payload_once() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        for row in backend.rows.iter().filter(|r| matches!(r.category.as_str(), "Rank Command Buffer" | "DDR4 Command Wiring")) {
            println!("Rank port {} A {} B {}", row.name, backend.read_value(row, Some(Channel::A)),
                backend.read_value(row, Some(Channel::B)));
            if row.name.contains(" ZQ ") { assert!(!ModeView::All.matches(row)); }
        }
        for name in ["tZQinit", "tMRD"] {
            if let Some(row) = backend.row(name) {
                println!("DDR4 minimum {name} {}", backend.read_value(row, None));
            }
        }
        let palette = Palette::new(true);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(982.0, 647.0));
            let full = detail_geometry(ui, &ctx, "Training", area);
            ui.data_mut(|data| data.insert_temp(filter_id("Training"), DetailFilter { mode: Some(ModeView::All), ..Default::default() }));
            filter_bar(ui, &ctx, "Training", &mut area);
            let filtered = detail_geometry(ui, &ctx, "Training", area);
            assert!(filtered.needed_height() < full.needed_height());
            let mut count = 0;
            let mut matches = 0;
            let mut rtt = 0;
            let mut init_fields = 0;
            for line in filtered.columns.iter().flat_map(|column| &column.lines) {
                if let Some((label, value)) = line.row_text()
                    && matches!(label.as_str(), "VrefDQ Train Value" | "VrefDQ Train Range" | "VrefDQ Train Enable"
                        | "tCCD_L" | "TDQS Enable" | "Max Power Down" | "Soft PPR" | "Hard PPR" | "ODT Buffer (PD)")
                {
                    println!("Cold init reference {label} {value}");
                    assert!(!matches!(value.as_str(), "" | "N/A" | EM_DASH));
                    init_fields += 1;
                }
                if let Some((label, value)) = line.row_text()
                    && matches!(label.as_str(), "MR2 RTT WR" | "MR1 RTT Nom" | "MR5 RTT Park" | "MR2 WR vs Shadow")
                {
                    println!("Live RTT reference {label} {value}");
                    assert!(!matches!(value.as_str(), "" | "N/A" | EM_DASH));
                    rtt += 1;
                }
                if let Some((label, value)) = line.row_text()
                    && matches!(label.as_str(), "MR0 CL from IMC" | "MR0 WR/RTP BL8" | "MR0 WR/RTP fixed BC4" | "MR6 tCCD_L from IMC")
                {
                    println!("Live MR comparison {label} {value}");
                    assert!(value.contains('→'), "{label} {value}");
                    matches += 1;
                }
                if let Some((label, value)) = line.row_text() && label == "MR2 Payload" {
                    assert!(value.contains("0x"), "{value}");
                    count += 1;
                }
            }
            assert_eq!(count, 1);
            assert_eq!(matches, 4);
            if backend.row("BIOS MR6 Init Reference tCCD_L").is_some() {
                assert_eq!(init_fields, 9);
            }
            assert_eq!(rtt, backend.rows.iter().filter(|r| r.category.ends_with("RTT BIOS Init Reference")).count());
            for channel in [Channel::A, Channel::B] {
                for name in ["MR0 Cold Init Estimate", "MR2 ASR and CRC vs BIOS", "MR2 Payload"] {
                    if let Some(row) = backend.row(name) {
                        println!("Live BIOS comparison {channel:?} {name} {}", backend.read_value(row, Some(channel)));
                    }
                }
                let wr = backend.read_value(backend.row("RTT WR").unwrap(), Some(channel));
                println!("Live RTT shadow {channel:?} {wr}");
                for row in backend.rows.iter().filter(|r| r.category == "Write Termination and VrefDQ Estimates") {
                    let text = backend.read_value(row, Some(channel));
                    println!("Live write model {channel:?} {} {text}", row.name);
                    assert_eq!(row.extra_str("mr_source"), Some("estimate"));
                    assert!(!row.extra_bool("mr_word"));
                }
                for row in backend.rows.iter().filter(|r| r.category == "MR6 VrefDQ Boot Estimates") {
                    let text = backend.read_value(row, Some(channel));
                    if text == EM_DASH { continue }
                    println!("Live MR6 candidate {channel:?} {} {text}", row.name);
                    assert_eq!(row.extra_str("mr_source"), Some("estimate"));
                    assert_eq!(row.extra_int("mr_number"), Some(6));
                    assert!(row.extra_bool("mr_word"));
                    let word = u32::from_str_radix(&text[2..6], 16).unwrap();
                    assert_eq!(word & 0x80, 0);
                    assert!(word & 63 <= 50);
                    let pct = if word & 64 == 0 { 60.0 } else { 45.0 } + f64::from(word & 63) * 0.65;
                    assert!(text.ends_with(&format!("{pct:.2}%")));
                }
                for row in backend.rows.iter().filter(|row| row.name.ends_with("MR2 Cold Init Estimate")) {
                    let read = |name: &str| backend.read_value(backend.row(name).unwrap(), Some(channel));
                    let slot = row.extra_int("dimm_slot").unwrap();
                    let estimate = backend.read_value(row, Some(channel));
                    if !estimate.starts_with("0x") { continue }
                    assert_eq!(row.extra_str("mr_source"), Some("estimate"));
                    let shadow = read("MR2 Payload");
                    let comparison = read(&format!("DIMM {slot} MR2 Differences vs Shadow"));
                    let cwl = read("tCWL").parse::<u32>().unwrap();
                    println!("Live MR2 replay {channel:?} DIMM {slot} controller {cwl} estimate {estimate} shadow {shadow} {comparison}");
                    assert!(estimate.ends_with(&format!("(CWL {})", cwl + 1)));
                    if shadow.starts_with("0x") {
                        assert_eq!(comparison == "Match", estimate.split_whitespace().next() == Some(shadow.as_str()));
                    }
                }
                for estimate in backend.rows.iter().filter(|row| row.name.ends_with("MR5 RTT Park Estimate")) {
                    let value = backend.read_value(estimate, Some(channel));
                    println!("Live RTT {channel:?} {} {value}", estimate.name);
                    if value == EM_DASH { continue }
                    assert_eq!(estimate.extra_str("mr_source"), Some("estimate"));
                    let slot = estimate.extra_int("dimm_slot").unwrap();
                    let check = backend.row(&format!("BIOS DIMM {slot} Init Reference MR2 WR vs Shadow")).unwrap();
                    assert_eq!(backend.read_value(check, Some(channel)), "Match");
                    assert!(value.contains("A8:6="));
                }
            }
            println!("MR filter needs {} x {} in {:?}", filtered.needed_width(), filtered.needed_height(), area.size());
            for (mode, label) in ModeView::SOURCES {
                ui.data_mut(|data| data.insert_temp(filter_id("Training"), DetailFilter { mode: Some(mode), ..Default::default() }));
                let view = detail_geometry(ui, &ctx, "Training", area);
                let count = view.columns.iter().flat_map(|c| &c.lines).filter(|l| matches!(l, Line::Row { .. })).count();
                println!("MR view {label} {count} rows");
                if mode == ModeView::Words {
                    let mut displayed = 0;
                    for line in view.columns.iter().flat_map(|c| &c.lines) {
                        if let Some((label, value)) = line.row_text() {
                            println!("MR word {label} {value}");
                            displayed += 1;
                        }
                    }
                    assert_eq!(displayed, backend.rows.iter().filter(|r| r.extra_bool("mr_word")).count());
                }
                if mode == ModeView::Source("shadow") { assert_eq!(count, 6) }
                if mode == ModeView::Bits {
                    let mut shown = 0;
                    for line in view.columns.iter().flat_map(|c| &c.lines) {
                        if let Some((label, value)) = line.row_text() {
                            println!("Live MR bits {label} {value}");
                            shown += 1;
                        }
                    }
                    assert_eq!(shown, backend.rows.iter().filter(|r| r.extra_bool("mr_bits")).count());
                    for ch in [Channel::A, Channel::B] {
                        let read = |r: &Row| backend.read_value(r, Some(ch));
                        let shadow = read(backend.row("MR2 Payload").unwrap());
                        if let Some(hex) = shadow.strip_prefix("0x") {
                            let bits = read(backend.row("MR2 Shadow A13–A0").unwrap()).replace(' ', "");
                            assert_eq!(bits, format!("{:014b}", u32::from_str_radix(hex, 16).unwrap()));
                        }
                        for port in backend.rows.iter().filter(|r| r.name.ends_with(" MR6 Port")) {
                            let raw = read(port);
                            let Some(hex) = raw.strip_prefix("0x") else { continue };
                            let raw = u32::from_str_radix(hex, 16).unwrap();
                            let address = ((raw >> 3) & 31) * 256 + ((raw >> 8) & 255);
                            let prefix = port.name.trim_end_matches(" Port");
                            let bits = read(backend.row(&format!("{prefix} Retained A13–A0")).unwrap());
                            assert_eq!(bits.replace(' ', ""), format!("?{address:013b}"));
                        }
                    }
                }
                if mode == ModeView::Source("retained") {
                    let captured: Vec<_> = backend.rows.iter().filter(|r| mode.matches(r)).collect();
                    assert_eq!(count, captured.len());
                    for row in captured {
                        println!("Captured MR6 {} A {} B {}", row.name,
                            backend.read_value(row, Some(Channel::A)), backend.read_value(row, Some(Channel::B)));
                        assert_eq!(row.extra_int("mr_number"), Some(6));
                        assert!(row.extra_int("phy_byte").is_some());
                        if let Some(drive) = row.extra_int("estimate_drive") {
                            let rank = row.extra_int("controller_rank").unwrap();
                            let byte = row.extra_int("phy_byte").unwrap();
                            let boot = backend.row(&format!("Rank {rank} MR6 if {drive} Ω")).unwrap();
                            let captured = backend.row(&format!("R{rank} B{byte} MR6 VrefDQ")).unwrap();
                            for ch in [Channel::A, Channel::B] {
                                let percent = |r| backend.read_value(r, Some(ch)).split_whitespace().last()?
                                    .strip_suffix('%')?.parse::<f64>().ok();
                                let text = backend.read_value(row, Some(ch));
                                match (percent(captured), percent(boot)) {
                                    (Some(a), Some(b)) => assert!(text.starts_with(&format!("{:+.2} pp", a - b)), "{text}"),
                                    _ => assert_eq!(text, EM_DASH),
                                }
                            }
                        }
                    }
                }
            }
            for row in backend.rows.iter().filter(|r| r.extra_str("mr_source") == Some("retained") && r.name.ends_with("MR6 VrefDQ Offset")) {
                let combined = DetailFilter { mode: Some(ModeView::Source("retained")), register: Some(6),
                    rank: row.extra_int("controller_rank"), byte: row.extra_int("phy_byte").map(|n| n as usize),
                    query: "VrefDQ Offset".into(), ..Default::default() };
                ui.data_mut(|data| data.insert_temp(filter_id("Training"), combined));
                let mut panel = area;
                filter_bar(ui, &ctx, "Training", &mut panel);
                let filtered = detail_geometry(ui, &ctx, "Training", panel);
                let labels: Vec<_> = filtered.columns.iter().flat_map(|col| &col.lines).filter_map(|line| {
                    if let Some((label, value)) = line.row_text() {
                        println!("MR6 combined filter {label} {value}");
                        Some(label)
                    } else { None }
                }).collect();
                assert_eq!(labels, [row.label()]);
            }
            ui.data_mut(|data| data.remove::<DetailFilter>(filter_id("Training")));
        });
    }

    #[test]
    fn training_filters_keep_compatible_rank_byte_and_source_selections() {
        use rochviewer::row::Extra;
        let command = |rank, lane| Row::new("MR6 VrefDQ", "Command", "Training", "Left")
            .with_extra("mr_number", Extra::Int(6)).with_extra("mr_source", Extra::Str("retained".into()))
            .with_extra("controller_rank", Extra::Int(rank)).with_extra("rank_channels", Extra::Int(3))
            .with_extra("phy_byte", Extra::Int(lane));
        let rows = vec![command(0, 3), command(2, 7), Row::new("MR2", "Shadow", "Training", "Left")
            .with_extra("mr_number", Extra::Int(2)).with_extra("mr_source", Extra::Str("shadow".into()))];
        let backend = Backend { platform: Platform::Z270Ddr4, rows, unavailable: "N/A" };
        let values = Values::default();
        let palette = Palette::new(true);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        let mut f = DetailFilter { mode: Some(ModeView::Source("retained")), register: Some(6), rank: Some(2),
            byte: Some(7), differences: true, query: "VrefDQ".into(), ..Default::default() };
        let (ranks, bytes) = f.training_choices(&ctx);
        assert_eq!(ranks, [true, false, true, false]);
        assert_eq!(bytes, std::array::from_fn(|i| i == 7));
        assert_eq!((f.register, f.rank, f.byte), (Some(6), Some(2), Some(7)));
        f.rank = Some(0);
        assert_eq!(f.training_choices(&ctx).1, std::array::from_fn(|i| i == 3));
        assert_eq!(f.byte, None);
        f.mode = Some(ModeView::Source("shadow"));
        assert_eq!(f.training_choices(&ctx), ([false; 4], [false; 8]));
        assert_eq!((f.register, f.rank, f.byte), (None, None, None));
        assert!(f.differences && f.query == "VrefDQ");
    }

    #[test]
    fn mode_views_keep_live_and_reference_fields_separate_and_searchable() {
        use rochviewer::row::Extra;
        let mode = |name, number, source: &str| Row::new(name, "Training data", "Training", "Left")
            .with_extra("mr_number", Extra::Int(number))
            .with_extra("mr_source", Extra::Str(source.into()));
        let rows = [
            mode("MR2 Payload", 2, "shadow").with_extra("mr_word", Extra::Bool(true)),
            mode("MR2 CRC vs BIOS", 2, "comparison"),
            mode("MR4 temperature", 4, "estimate"),
            mode("MR4 Preamble", 4, "bios"),
            Row::new("MR0 WR/RTP BL8", "Training data", "Training", "Left")
                .with_extra("related_timing", Extra::Str("tWR_MR / tRTP_MR".into())),
            Row::new("Command Drive Pull-up Code", "Training data", "Training", "Left")
                .with_extra("search_alias", Extra::Str("CMD Drv Up".into())),
        ];
        let select = |mode: Option<ModeView>, query| {
            let mut layout = detail_layout(&rows, "Training");
            if let Some(mode) = mode { mode.apply(&mut layout, &rows) }
            filter_sections(&mut layout, &rows, query, None, None, None);
            layout.into_iter().flat_map(|c| c.sections).flat_map(|s| s.rows).collect::<Vec<_>>()
        };
        assert_eq!(select(Some(ModeView::All), ""), [0, 1, 2, 3]);
        assert_eq!(select(Some(ModeView::Words), ""), [0]);
        assert_eq!(select(Some(ModeView::Register(2)), ""), [0, 1]);
        assert_eq!(select(Some(ModeView::Register(4)), "preamble"), [3]);
        assert_eq!(select(Some(ModeView::Source("shadow")), ""), [0]);
        assert_eq!(select(Some(ModeView::Source("estimate")), ""), [2]);
        assert_eq!(select(Some(ModeView::Source("comparison")), ""), [1]);
        assert_eq!(select(None, "cmd drv up"), [5]);
        assert_eq!(select(None, "tWr_MR"), [4]);
        assert_eq!(select(None, "trtp_mr"), [4]);
        assert!(select(Some(ModeView::Source("shadow")), "twr_mr").is_empty());
    }

    #[test]
    fn detail_filter_matches_sections_and_labels_without_renumbering_readings() {
        let rows = [
            Row::new("PHY DLL", "PHY", "Training", "Left"),
            Row::new("RTT WR", "DDR4 MR2 Shadow", "Training", "Right"),
            Row::new("BIOS MR4 Init", "MR4 BIOS Init Reference", "Training", "Left").with_display_name("Write Preamble"),
        ];
        let select = |query| {
            let mut layout = detail_layout(&rows, "Training");
            filter_sections(&mut layout, &rows, query, None, None, None);
            layout.into_iter().flat_map(|c| c.sections).flat_map(|s| s.rows).collect::<Vec<_>>()
        };
        assert_eq!(select("MR"), [2, 1]);
        assert_eq!(select("preamble  mr4"), [2]);
        assert_eq!(select("RTT shadow"), [1]);
        assert!(select("missing").is_empty());
        assert_eq!(select(""), [0, 2, 1]);
        assert_ne!(filter_id("Training"), filter_id("Timings"));
    }

    #[test]
    fn z270_training_scroll_covers_all_rows_and_uses_its_own_position() {
        let rows = (0..75).map(|index| {
            Row::new(format!("DLL setting {index}"), "PHY DLL", "Training", "Right")
        }).collect();
        let backend = Backend { platform: Platform::Z270Ddr4, rows, unavailable: "N/A" };
        let values = Values::default();
        let palette = Palette::new(false);
        let channel_labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &channel_labels };
        super::super::ui_tests::with_ui(|ui| {
            use eframe::egui::scroll_area::State;

            let area = Rect::from_min_size(pos2(14.0, 79.0), vec2(900.0, 643.0));
            let height = detail_geometry(ui, &ctx, "Training", area).needed_height();
            let training = show_scrolled_detail(ui, &ctx, "Training", area, vec2(1462.0, height));
            assert!(training.content_size.y >= height);
            assert!(training.content_size.y > 2.0 * training.inner_rect.height());
            assert!(training.inner_rect.bottom() <= area.bottom());
            let info = show_scrolled_detail(ui, &ctx, "System Info", area, vec2(1111.0, height));
            assert_ne!(training.id, info.id);
            ui.ctx().data_mut(|data| data.remove::<State>(training.id));
            show_detail(ui, &ctx, "Training", area, || panic!("unexpected sample"));
            assert!(State::load(ui.ctx(), training.id).is_some());
        });
    }

    type ColumnNames = (&'static str, Vec<(String, Vec<String>)>);

    fn names(rows: &[Row], layout: &[DetailColumn]) -> Vec<ColumnNames> {
        layout
            .iter()
            .map(|c| {
                (
                    c.key,
                    c.sections
                        .iter()
                        .map(|s| (s.name.clone(), s.rows.iter().map(|&i| rows[i].name.clone()).collect()))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn timings_take_the_platform_three_column_layout_and_order() {
        let mut rows = Vec::new();
        for (category, name) in [
            ("Tertiary", "tRDRD_sg"),
            ("Primary", "tCL"),
            ("Other Timings", "tZQCAL"),
            ("Refresh timings", "tREFI"),
            ("Secondary", "tWR"),
            ("CAS to CAS", "tCCD_S"),
            ("Command", "tCSH"),
            ("Power down", "tCKE"),
        ] {
            rows.push(Row::new(name, category, "Timings", "Left"));
        }
        // One row on another column, or the tab is a single column and the
        // layout below does not apply.
        rows[0].column = "Middle".into();
        let layout = detail_layout(&rows, "Timings");
        let shown = names(&rows, &layout);
        let sections = |key: &str| -> Vec<String> {
            shown.iter().find(|(k, _)| *k == key).unwrap().1.iter().map(|(s, _)| s.clone()).collect()
        };
        assert_eq!(sections("Left"), vec!["Primary", "Secondary", "Command"]);
        assert_eq!(sections("Middle"), vec!["Refresh timings", "Tertiary"]);
        assert_eq!(sections("Right"), vec!["CAS to CAS", "Power down", "Other Timings"]);
    }

    #[test]
    fn a_category_is_a_section_per_run_and_rows_resolve_by_name() {
        let rows = vec![
            Row::new("CPU", "Processor", "System Info", "Left"),
            Row::new("GPU", "Graphics", "System Info", "Right"),
            Row::new("Microcode", "Processor", "System Info", "Left"),
            Row::new("Diag", "Processor", "System Info", "Left").with_extra("diagnostic", rochviewer::row::Extra::Bool(true)),
        ];
        let layout = detail_layout(&rows, "System Info");
        assert_eq!(
            names(&rows, &layout),
            vec![
                ("Left", vec![("Processor".into(), vec!["CPU".into()]), ("Processor".into(), vec!["Microcode".into()])]),
                ("Right", vec![("Graphics".into(), vec!["GPU".into()])]),
            ]
        );
    }

    #[test]
    fn a_tab_on_one_column_draws_as_one_column() {
        let rows = vec![row("a", "One", "Voltages"), row("b", "Two", "Voltages")];
        let layout = detail_layout(&rows, "Voltages");
        assert_eq!(layout.len(), 1);
        assert_eq!(layout[0].sections.len(), 2);
    }

    #[test]
    fn training_has_a_middle_column_only_when_a_row_asks_for_one() {
        let two = vec![Row::new("a", "RTT", "Training", "Left"), Row::new("b", "VREF", "Training", "Middle")];
        assert_eq!(detail_column_keys(&two, "Training"), &["Left", "Middle", "Right"]);
        let one = vec![Row::new("a", "RTT", "Training", "Left"), Row::new("b", "VREF", "Training", "Right")];
        assert_eq!(detail_column_keys(&one, "Training"), &["Left", "Right"]);
        // A Middle row with no middle column falls to the right; a tab whose
        // other rows all sit on the left is drawn as one column.
        let layout = detail_layout(
            &[Row::new("a", "RTT", "IMC", "Left"), Row::new("b", "X", "IMC", "Middle"), Row::new("c", "Y", "IMC", "Right")],
            "IMC",
        );
        assert_eq!(layout.iter().map(|c| c.key).collect::<Vec<_>>(), vec!["Left", "Right"]);
        assert_eq!(layout[1].sections.len(), 2);
        let layout = detail_layout(&[Row::new("a", "RTT", "IMC", "Left"), Row::new("b", "X", "IMC", "Middle")], "IMC");
        assert_eq!(layout.iter().map(|c| c.key).collect::<Vec<_>>(), vec!["Left"]);
    }

    #[test]
    fn rtl_blank_rows_stay_as_spacers() {
        let rows = vec![
            Row::new("RTL MC0 CHA R7", "RTL CHA", "RTL", "Left"),
            Row::new("", "RTL CHA", "RTL", "Left"),
            Row::new("RTL MC1 CHA R0", "RTL CHA", "RTL", "Left"),
        ];
        let layout = detail_layout(&rows, "RTL");
        assert_eq!(layout[0].sections[0].rows, vec![0, 1, 2]);
    }

    // --- tests/test_module_selector.py: the detail tables' module view.

    fn context_rows() -> Vec<Row> {
        vec![
            Row::new("tCL", "Primary", "Timings", "Left").with_sides(Side::value(Value::text("38")), Side::value(Value::text("40"))),
            Row::new("tRCD", "Primary", "Timings", "Left").with_sides(Side::value(Value::text("38")), Side::value(Value::text("38"))),
        ]
    }

    #[test]
    fn four_sockets_keep_rank_rows_separate_even_on_the_same_channel() {
        use rochviewer::row::Extra;
        use super::super::selector::ModuleChoices;
        let choices = ModuleChoices::new(
            &[("A1".into(), "same".into()), ("A2".into(), "same".into())],
            &[("B1".into(), "same".into()), ("B2".into(), "same".into())],
        );
        let row = |name: &str| Row::new(name, "Test", "Training", "Left")
            .with_sides(Side::value(Value::text("A")), Side::value(Value::text("B")));
        let mut rows = vec![row("Shared"), row("First").with_extra("dimm_slot", Extra::Int(0)),
            row("Second").with_extra("dimm_slot", Extra::Int(1))];
        for (id, mask) in [3, 1, 3, 2].into_iter().enumerate() {
            rows.push(row(&format!("Rank {id}")).with_extra("controller_rank", Extra::Int(id as i64))
                .with_extra("rank_channels", Extra::Int(mask)));
        }
        let backend = Backend { platform: Platform::Z270Ddr4, rows, unavailable: "N/A" };
        let values = Values::default();
        let palette = Palette::new(true);
        let labels = BTreeMap::new();
        for (choice, expected) in [
            ("A1: same", vec![0, 1, 3, 4]), ("A2: same", vec![0, 2, 5]),
            ("B1: same", vec![0, 1, 3]), ("B2: same", vec![0, 2, 5, 6]),
            ("All modules", vec![0, 1, 2, 3, 4, 5, 6]),
        ] {
            let ctx = TabContext { backend: &backend, values: &values, palette: &palette,
                selected: choices.select(choice).unwrap(), socket: choices.socket(Some(choice)), channel_labels: &labels };
            let mut layout = detail_layout(ctx.rows(), "Training");
            filter_rank(&mut layout, &ctx, None);
            assert_eq!(layout[0].sections[0].rows, expected, "{choice}");
            assert_eq!(ctx.ranks("Training"), [3, 4, 5, 6].map(|i| expected.contains(&i)));
            filter_rank(&mut layout, &ctx, Some(2));
            assert_eq!(!layout.is_empty(), expected.contains(&5));
        }
    }

    #[test]
    #[ignore = "needs STRIX Z270E calibrated voltage sensors and firmware targets"]
    fn z270_summary_and_selected_voltage_rows_use_one_board_snapshot() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let summary = super::super::summary::summary_plan(&backend.rows, backend.platform);
        let voltages: Vec<_> = summary.row_indices().into_iter().filter(|&i| backend.rows[i].tab == "Voltages").collect();
        let mut shared = None;
        for &i in &voltages {
            let row = &backend.rows[i];
            let text = values.text(i);
            assert!(!row.live && row.category == "Measured board rails");
            println!("Live voltage {} {text}", row.name);
            assert!(text.ends_with(" V"));
            if row.name == "DRAM snapshot" { shared = Some(text) }
        }
        assert_eq!(voltages.len(), 4);
        let shared = shared.unwrap();
        let refresh = super::super::app::reread_rows(&backend.rows, "Voltages");
        let action = backend.rows[refresh[0]].refresh.as_ref().unwrap();
        assert!(refresh.iter().all(|&i| std::sync::Arc::ptr_eq(backend.rows[i].refresh.as_ref().unwrap(), action)));
        action();
        for index in refresh {
            values.set(index, super::super::reader::read_row(&backend, &backend.rows[index], None));
            println!("Live rail {} {}", backend.rows[index].name, values.text(index));
        }
        let sampled = values.text(backend.rows.iter().position(|r| r.name == "DRAM vs startup").unwrap());
        let sampled_mv = (sampled.split_whitespace().next().unwrap().parse::<f64>().unwrap() * 1000.0).round() as i64;
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let choices = super::super::selector::ModuleChoices::from_modules(
            &rochviewer::memory::dimm_inventory::read_modules(false));
        assert!(choices.names().len() > 1);
        for choice in choices.names() {
            let Some(socket) = choices.socket(Some(&choice)) else { continue };
            let ctx = TabContext { backend: &backend, values: &values, palette: &palette,
                selected: choices.select(&choice).unwrap(), socket: Some(socket), channel_labels: &labels };
            let mut layout = detail_layout(ctx.rows(), "Voltages");
            filter_rank(&mut layout, &ctx, None);
            let indices: Vec<_> = layout.iter().flat_map(|c| &c.sections).flat_map(|s| &s.rows).copied().collect();
            assert!(voltages.iter().all(|i| indices.contains(i)));
            assert!(indices.iter().all(|&i| ctx.rows()[i].extra_str("firmware_socket").is_none_or(|s| s == socket)));
            let get = |label| values.text(*indices.iter().find(|&&i| ctx.rows()[i].label() == label).unwrap());
            let target = get("Configured Voltage");
            let delta = get("Shared rail − configured");
            let mv = |text: &str| (text.strip_suffix(" V").unwrap().parse::<f64>().unwrap() * 1000.0).round() as i64;
            assert_eq!(delta, format!("{:+} mV", mv(&shared) - mv(&target)));
            assert_eq!(get("Sample − configured"), format!("{:+} mV", sampled_mv - mv(&target)));
            assert!(sampled.ends_with(&format!("({:+} mV)", sampled_mv - mv(&shared))));
            println!("Live voltage {socket} {target} {delta}");
        }
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette,
            selected: None, socket: None, channel_labels: &labels };
        let mut totals = BTreeMap::<String, Vec<i64>>::new();
        for pass in 1..=3 {
            if pass > 1 {
                action();
                for index in super::super::app::reread_rows(&backend.rows, "Voltages") {
                    values.set(index, super::super::reader::read_row(&backend, &backend.rows[index], None));
                }
            }
            super::super::ui_tests::with_ui(|ui| {
                let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
                let filter = DetailFilter { imc: Some(ImcView::RailHistory), ..Default::default() };
                ui.data_mut(|data| data.insert_temp(filter_id("Voltages"), filter));
                filter_bar(ui, &ctx, "Voltages", &mut area);
                let columns = detail_geometry(ui, &ctx, "Voltages", area).columns;
                assert_eq!(columns.len(), 2);
                for line in columns.into_iter().flat_map(|column| column.lines) {
                    let Some((label, value)) = line.row_text() else { continue };
                    if let Some((rail, _)) = label.split_once(" (") {
                        let samples = &totals[rail];
                        let count = samples.len();
                        let mean = (samples.iter().sum::<i64>() as f64 / count as f64).round() as i64;
                        assert_eq!(value, format!("{} / {mean} / {} mV ({count})", samples.iter().min().unwrap(), samples.iter().max().unwrap()));
                        if pass == 3 { println!("Live rail history {label} {value}"); }
                    } else if let Some((volts, _)) = value.split_once(" V ") {
                        totals.entry(label).or_default().push((volts.parse::<f64>().unwrap() * 1000.0).round() as i64);
                    }
                }
            });
        }
        assert_eq!(totals["DRAM"].len(), 3);
    }

    #[test]
    fn turnaround_scope_distinguishes_rank_changes_from_dimm_changes() {
        // A single-rank DIMM in slot 0 and a dual-rank DIMM in slot 1.
        for (suffix, all, first, second) in [
            ("sg", 13, 1, 12), ("dg", 13, 1, 12), ("dr", 12, 0, 12), ("dd", 13, 1, 12),
        ] {
            assert_eq!(turnaround_sources(suffix, 13, 13), Some(all));
            assert_eq!(turnaround_sources(suffix, 13, 1), Some(first));
            assert_eq!(turnaround_sources(suffix, 13, 12), Some(second));
            assert_eq!(turnaround_sources(suffix, 0, 0), None);
        }
        assert_eq!(turnaround_sources("dd", 12, 4), Some(0));
        assert_eq!(turnaround_sources("dr", 12, 4), Some(4));
        assert_eq!(turnaround_sources("dr", 5, 5), Some(0));
        assert_eq!(turnaround_sources("dd", 5, 5), Some(5));
    }

    #[test]
    #[ignore = "needs Z270E BIOS 1302 with a single rank on A2 and B2"]
    fn z270_turnarounds_match_both_channel_registers() {
        use rochviewer::hardware::read::{ReadSpec, read_dword};
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette,
            selected: None, socket: None, channel_labels: &labels };
        assert_eq!(turnaround_masks(&ctx), [(4, 4); 2]);
        for populated_only in [false, true] {
            super::super::ui_tests::with_ui(|ui| {
                let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
                let filter = DetailFilter { by_channel: true, rank: Some(2), populated_only,
                    show_ns: true, show_refs: true, ..Default::default() };
                ui.data_mut(|data| data.insert_temp(filter_id("Timings"), filter));
                filter_bar(ui, &ctx, "Timings", &mut area);
                let columns = detail_geometry(ui, &ctx, "Timings", area).columns;
                assert_eq!(columns.len(), 2);
                for (ch, column) in [Channel::A, Channel::B].into_iter().zip(columns) {
                    let mut count = 0;
                    for line in column.lines {
                        let Some((label, value)) = line.row_text() else { continue };
                        let row = backend.row(&label).unwrap();
                        let Some(ReadSpec::Field(field)) = row.side(ch).unwrap().read.as_ref() else { panic!("missing register") };
                        let shift = match label.rsplit_once('_').unwrap().1 {
                            "sg" => 0, "dg" => 8, "dr" => 16, "dd" => 24, _ => unreachable!(),
                        };
                        let raw = read_dword(field.address).unwrap();
                        let expected = (raw >> shift) & if label == "tWRRD_sg" { 127 } else { 63 };
                        assert_eq!(value.split_whitespace().next().unwrap(), expected.to_string());
                        assert!(value.contains(" ns)") && value.contains('['));
                        if populated_only { assert!(shift < 16); }
                        else { println!("Live turnaround paths {ch:?} {label} {value}"); }
                        count += 1;
                    }
                    assert_eq!(count, if populated_only { 8 } else { 16 });
                }
            });
        }
        let selected = TabContext { selected: Some(Channel::B), socket: Some("B2"), ..ctx };
        let filter = DetailFilter { by_channel: true, query: "chb unused".into(), ..Default::default() };
        let layout = turnaround_layout(&selected, &filter);
        assert_eq!(layout.len(), 1);
        assert_eq!(layout[0].sections.len(), 2);
    }

    #[test]
    fn rtl_channel_view_keeps_zero_iol_and_rejects_stale_or_missing_comparisons() {
        use rochviewer::row::Extra;
        let row = |metric: &str, id, mask, a: &str, b: &str| Row::new(metric, "Test", "RTL", "Left")
            .with_sides(Side::value(Value::text(a)), Side::value(Value::text(b)))
            .with_extra("rtl_metric", Extra::Str(metric.into()))
            .with_extra("controller_rank", Extra::Int(id)).with_extra("rank_channels", Extra::Int(3))
            .with_extra("rtl_channels", Extra::Int(mask));
        let rows = vec![row("RTL", 0, 1, "52", "55"), row("RTL", 1, 3, "0", "54"),
            row("RTL", 2, 3, "53", "54"), row("RTL", 3, 3, "51", "N/A"), row("IOL", 2, 3, "0", "0")];
        let backend = Backend { platform: Platform::Z270Ddr4, rows, unavailable: "N/A" };
        let values = Values::default();
        for (i, row) in backend.rows.iter().enumerate() {
            values.set(i, super::super::reader::read_row(&backend, row, None));
        }
        let palette = Palette::new(true);
        let labels = BTreeMap::new();
        let mut ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        let mut filter = DetailFilter { by_channel: true, ..Default::default() };
        let layout = rtl_layout(&ctx, &filter);
        assert_eq!(layout[0].sections[0].rows, [0, 2, 3]);
        assert_eq!(layout[1].sections[0].rows, [1, 2]);
        assert_eq!(layout[1].sections[1].rows, [4]);
        filter.differences = true;
        let diff = rtl_layout(&ctx, &filter);
        assert_eq!(diff.len(), 2);
        assert!(diff.iter().all(|c| c.sections.len() == 1 && c.sections[0].rows == [2]));
        filter.query = "rtl mc0 chb r2".into();
        let found = rtl_layout(&ctx, &filter);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, "CHB");
        ctx.selected = Some(Channel::B);
        ctx.socket = Some("B1");
        assert!(rtl_layout(&ctx, &filter).is_empty());
        ctx.socket = Some("B2");
        filter.rank = Some(3);
        assert!(rtl_layout(&ctx, &filter).is_empty());
        filter.rank = Some(2);
        assert_eq!(rtl_layout(&ctx, &filter)[0].sections[0].rows, [2]);
    }

    #[test]
    #[ignore = "needs Z270 DDR4 rank data"]
    fn z270_live_rank_selection_across_training_imc_and_rtl() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let choices = super::super::selector::ModuleChoices::from_modules(
            &rochviewer::memory::dimm_inventory::read_modules(false));
        assert!(choices.names().len() > 1);
        for choice in choices.names() {
            let ctx = TabContext { backend: &backend, values: &values, palette: &palette,
                selected: choices.select(&choice).unwrap(), socket: choices.socket(Some(&choice)), channel_labels: &labels };
            for tab in ["Training", "IMC", "RTL"] {
                if tab == "RTL" {
                    let filter = DetailFilter { by_channel: true, ..Default::default() };
                    let layout = rtl_layout(&ctx, &filter);
                    assert!(!layout.is_empty());
                    super::super::ui_tests::with_ui(|ui| {
                        ui.data_mut(|data| data.insert_temp(filter_id("RTL"), filter.clone()));
                        let area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
                        let view = detail_geometry(ui, &ctx, "RTL", area);
                        assert_eq!(view.columns.len(), layout.len());
                        for (panel, col) in view.columns.iter().zip(&layout) {
                            let ch = if col.key == "CHA" { Channel::A } else { Channel::B };
                            let shown: Vec<_> = panel.lines.iter().filter_map(|line| line.row_text()).collect();
                            let expected: Vec<_> = col.sections.iter().flat_map(|s| &s.rows)
                                .map(|&i| (rtl_label(&ctx.rows()[i], col.key), ctx.side(i, ch))).collect();
                            assert_eq!(shown, expected);
                        }
                    });
                    for col in layout {
                        let ch = if col.key == "CHA" { Channel::A } else { Channel::B };
                        assert!(ctx.selected.is_none_or(|selected| selected == ch));
                        for i in col.sections.iter().flat_map(|s| s.rows.iter().copied()) {
                            let row = &ctx.rows()[i];
                            let value = ctx.side(i, ch);
                            assert_eq!(value, backend.read_value(row, Some(ch)));
                            println!("Live channel RTL {:?} {} {value}", ctx.socket, rtl_label(row, col.key));
                        }
                    }
                }
                let ranks = ctx.ranks(tab);
                assert!(ranks.contains(&true), "{choice} {tab}");
                for (id, present) in ranks.into_iter().enumerate() {
                    if !present { continue }
                    let mut layout = detail_layout(ctx.rows(), tab);
                    filter_rank(&mut layout, &ctx, Some(id as i64));
                    let indices: Vec<_> = layout.iter().flat_map(|c| &c.sections).flat_map(|s| &s.rows).copied().collect();
                    assert!(!indices.is_empty());
                    assert!(indices.iter().all(|&i| ctx.rows()[i].extra_int("controller_rank") == Some(id as i64)));
                    let sample = indices.iter().find_map(|&i| {
                        let value = ctx.detail_channel_text(i);
                        (!matches!(value.as_str(), "" | "N/A" | EM_DASH)).then(|| format!("{} {value}", ctx.rows()[i].name))
                    }).unwrap();
                    println!("Live rank {:?} {tab} R{id} rows {} {sample}", ctx.socket, indices.len());
                    if tab == "Training" {
                        filter_sections(&mut layout, ctx.rows(), "", None, Some(0), None);
                        assert!(!layout.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn byte_selection_keeps_bit_codes_and_compares_only_available_lanes() {
        use rochviewer::row::Extra;
        assert_eq!(phy_bytes("Rx R2 — — Off — Rx+Tx R1 — Tx R3"),
            ["Rx R2", EM_DASH, EM_DASH, "Off", EM_DASH, "Rx+Tx R1", EM_DASH, "Tx R3"]);
        assert_eq!(phy_bytes("1 2 3 4 5 6 7"), [EM_DASH; 8]);
        assert_eq!(phy_bytes("0 1 2 3 4 5 6 7 8"), [EM_DASH; 8]);
        let row = |name: &str, a: &str, b: &str| Row::new(name, "Skew", "Training", "Left")
            .with_sides(Side::value(Value::text(a)), Side::value(Value::text(b)));
        let rows = vec![
            row("PI", "1 — 3 4 5 6 7 8", "1 2 3 4 5 6 7 8").with_extra("phy_bytes", Extra::Bool(true)),
            row("Vref", "1 2 3 4 5 6 7 8", "1 2 3 4 5 6 7 9").with_extra("phy_bytes", Extra::Bool(true)),
            row("Byte 7", "0 1 2 3 4 5 6 A", "0 1 2 3 4 5 6 B").with_extra("phy_byte", Extra::Int(7))
                .with_extra("dq_codes", Extra::Bool(true)),
            row("Global", "1", "1"),
        ];
        let backend = Backend { platform: Platform::Z270Ddr4, rows, unavailable: "N/A" };
        let values = Values::default();
        for (i, row) in backend.rows.iter().enumerate() {
            values.set(i, super::super::reader::read_row(&backend, row, None));
        }
        let palette = Palette::new(true);
        let labels = BTreeMap::new();
        let mut ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        let filtered = |byte, different| {
            let mut layout = detail_layout(&backend.rows, "Training");
            filter_sections(&mut layout, &backend.rows, "", different, byte, None);
            layout.iter().flat_map(|c| &c.sections).flat_map(|s| s.rows.iter().copied()).collect::<Vec<_>>()
        };
        assert_eq!(filtered(None, Some(&values)), [1, 2]);
        assert_eq!(filtered(Some(1), None), [0, 1]);
        assert!(filtered(Some(1), Some(&values)).is_empty());
        assert_eq!(filtered(Some(7), Some(&values)), [1, 2]);
        for bit in 0..8 {
            let mut layout = detail_layout(&backend.rows, "Training");
            filter_sections(&mut layout, &backend.rows, "", Some(&values), Some(7), Some(bit));
            assert_eq!(layout.is_empty(), bit != 7);
        }
        let single = DetailFilter { dq: Some(7), ..Default::default() };
        assert_eq!(ctx.filtered_text(2, &single), "A/B");
        assert_eq!(dq_code("Disabled", 7), "Disabled");
        assert_eq!(dq_code("0 1 2 3 4 5 6", 0), EM_DASH);
        assert_eq!(dq_code("0 1 2 3 4 5 6 G", 0), EM_DASH);
        assert_eq!(ctx.detail_text(1, false, Some(7), false), "8/9");
        ctx.selected = Some(Channel::B);
        assert_eq!(ctx.detail_text(1, false, Some(7), false), "9");
        assert_eq!(ctx.detail_text(2, false, Some(7), false), "0 1 2 3 4 5 6 B");
        assert_eq!(ctx.filtered_text(2, &single), "B");
    }

    #[test]
    fn timing_display_converts_each_channel_and_ignores_missing_comparisons() {
        let mut rows = context_rows();
        rows[0].extra.insert("timing_ref_minimum".into(), rochviewer::row::Extra::Bool(false));
        rows[0].extra.insert("timing_ref_a".into(), rochviewer::row::Extra::Int(37));
        rows[0].extra.insert("timing_ref_b".into(), rochviewer::row::Extra::Int(42));
        rows.push(Row::new("tXP", "Power down", "Timings", "Left")
            .with_sides(Side::value(Value::text("8")), Side::value(Value::text("N/A"))));
        rows.push(Row::new("Refresh Stagger Interval", "Refresh", "IMC", "Right")
            .with_sides(Side::value(Value::text("327 DCLK")), Side::value(Value::text("Inactive"))));
        let rows = rows.into_iter().map(|r| r.with_extra("ddr_transfers_per_second",
            rochviewer::row::Extra::Int(2_400_000_000))).collect();
        let backend = Backend { platform: Platform::Z270Ddr4, rows, unavailable: "N/A" };
        let values = Values::default();
        for (i, row) in backend.rows.iter().enumerate() {
            values.set(i, super::super::reader::read_row(&backend, row, None));
        }
        let palette = Palette::new(true);
        let labels = BTreeMap::new();
        let mut ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        assert_eq!(ctx.detail_text(0, true, None, false), "38 (31.67 ns)/40 (33.33 ns)");
        assert_eq!(ctx.detail_text(3, true, None, false), "327 DCLK (272.50 ns)/Inactive");
        assert_eq!(ctx.detail_text(1, true, None, false), "38 (31.67 ns)");
        assert_eq!(ctx.detail_text(0, false, None, false), "38/40");
        assert_eq!(ctx.detail_text(0, false, None, true), "38 [ref 37]/40 [ref 42]");
        let mut layout = detail_layout(ctx.rows(), "Timings");
        filter_sections(&mut layout, ctx.rows(), "", Some(&values), None, None);
        assert_eq!(layout.len(), 1);
        assert_eq!(layout[0].sections.len(), 1);
        assert_eq!(layout[0].sections[0].rows, [0]);
        ctx.selected = Some(Channel::B);
        assert_eq!(ctx.detail_text(0, true, None, false), "40 (33.33 ns)");
        assert_eq!(ctx.detail_text(0, true, None, true), "40 (33.33 ns) [ref 42]");
        assert_eq!(ctx.detail_text(2, true, None, false), "N/A");
    }

    #[test]
    fn imc_vref_keeps_rank_and_byte_provenance_and_shared_aliases() {
        use rochviewer::row::Extra;
        let rows = vec![
            Row::new("Clock Drive Vref Code", "Clock Compensation", "Training", "Left")
                .with_extra("search_alias", Extra::Str("Clk Vref Up / Clk Vref Dn (shared)".into())),
            Row::new("Rx Vref Offset DIMM 1 Rank 0", "Lane Codes", "Training", "Left")
                .with_extra("phy_bytes", Extra::Bool(true)),
            Row::new("R2 B7 MR6 DQ VREF", "Last MR6 Command", "Training", "Right")
                .with_extra("phy_byte", Extra::Int(7)),
            Row::new("R2 B7 MR6 Port", "Last MR6 Command", "Training", "Right"),
            Row::new("RX VREF Byte Spread", "RX Vref Summary", "IMC", "Left"),
        ];
        let indices = |query: &str, lane| {
            let mut view = imc_layout(&rows, ImcView::Vref);
            filter_sections(&mut view, &rows, query, None, lane, None);
            view.into_iter().flat_map(|c| c.sections).flat_map(|s| s.rows).collect::<Vec<_>>()
        };
        assert_eq!(indices("clk vref dn", None), [0]);
        assert_eq!(indices("clk vref up", None), [0]);
        assert_eq!(indices("", Some(0)), [1]);
        assert_eq!(indices("", Some(7)), [1, 2]);
        assert_eq!(indices("spread", None), [4]);
        assert!(indices("port", None).is_empty());
    }

    #[test]
    fn odt_view_separates_controller_shadow_and_nominal_values() {
        let rows = vec![
            Row::new("ODTL WR ON", "ODTL (controller, 1 tCK)", "IMC", "Right"),
            Row::new("RTT WR", "DDR4 MR2 Shadow", "Training", "Right"),
            Row::new("Low-power Auto Self Refresh", "DDR4 MR2 Shadow", "Training", "Right"),
            Row::new("Nominal Direct ODT On / Off", "ODTL (MR2 CWL, 1 tCK)", "Training", "Left"),
            Row::new("ODT Pin 0 Targets", "ODT Pin Routing", "IMC", "Right"),
        ];
        let columns = imc_layout(&rows, ImcView::Odt);
        assert_eq!(columns.len(), 2);
        assert_eq!(columns[0].sections[0].rows, [0]);
        assert_eq!(columns[0].sections[1].rows, [4]);
        assert_eq!(columns[1].sections[0].rows, [1]);
        assert_eq!(columns[1].sections[1].rows, [3]);
    }

    #[test]
    #[ignore = "needs STRIX Z270E BIOS 1302 trained byte readings"]
    fn z270_leveling_view_matches_each_rank_and_byte() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        for (channel, socket) in [(Channel::A, "A2"), (Channel::B, "B2")] {
            let ctx = TabContext { backend: &backend, values: &values, palette: &palette,
                selected: Some(channel), socket: Some(socket), channel_labels: &labels };
            super::super::ui_tests::with_ui(|ui| {
                let render = |ui: &mut Ui, byte| {
                    let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
                    let filter = DetailFilter { imc: Some(ImcView::Leveling), byte, ..Default::default() };
                    ui.data_mut(|data| data.insert_temp(filter_id("RTL"), filter));
                    filter_bar(ui, &ctx, "RTL", &mut area);
                    let mut entries = BTreeMap::new();
                    for line in detail_geometry(ui, &ctx, "RTL", area).columns.into_iter().flat_map(|c| c.lines) {
                        if let Some((label, value)) = line.row_text() {
                            assert!(!label.contains("DIMM 0"));
                            if byte.is_none() { println!("Live leveling {socket} {label} {value}"); }
                            assert!(entries.insert(label, value).is_none());
                        }
                    }
                    entries
                };
                let all = render(ui, None);
                assert!(all.contains_key("Dec WRD"));
                for metric in ["IOL", "WR Add Delay"] {
                    let key = format!("{metric} by Byte DIMM 1 Rank 0");
                    let bounds = phy_bytes(&all[&key]);
                    let mut low = 0;
                    let mut high = 15;
                    for (byte, text) in bounds.into_iter().enumerate() {
                        let (l, h) = text.split_once('–').unwrap();
                        low = low.max(l.parse::<i32>().unwrap());
                        high = high.min(h.parse::<i32>().unwrap());
                        assert_eq!(render(ui, Some(byte))[&key], text);
                    }
                    assert_eq!(all[&format!("{metric} Code Bounds DIMM 1 Rank 0")], format!("{low} to {high}"));
                }
            });
        }
    }

    #[test]
    #[ignore = "needs Z270 DDR4 controller and MR2 shadow"]
    fn z270_mr_comparison_keeps_sources_visible() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let filter = DetailFilter { imc: Some(ImcView::MrTimings), show_ns: true, ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("Timings"), filter));
            filter_bar(ui, &ctx, "Timings", &mut area);
            let mut entries = BTreeMap::new();
            for line in detail_geometry(ui, &ctx, "Timings", area).columns.into_iter().flat_map(|c| c.lines) {
                if let Some((label, value)) = line.row_text() {
                    println!("Live MR timings {label} {value}");
                    assert!(entries.insert(label, value).is_none());
                }
            }
            for key in ["tCWL (controller)", "tCWL (DRAM)", "tWRPRE", "tRTP (tRDPRE)"] {
                assert!(entries[key].contains(" ns)"), "{key}");
            }
            assert!(entries["MR2 Payload"].contains("0x"));
            assert!(entries["MR0 WR/RTP BL8"].contains('→'));
            assert!(entries["tWRPRE delta (BL8 / fixed BC4)"].contains("DCLK"));
        });
    }

    #[test]
    #[ignore = "needs Z270 memory thermal registers"]
    fn z270_thermal_view_keeps_threshold_codes_separate_from_current_state() {
        use rochviewer::hardware::read::{ReadSpec, read_dword};
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let filter = DetailFilter { imc: Some(ImcView::Thermal), ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
            filter_bar(ui, &ctx, "IMC", &mut area);
            let mut entries = BTreeMap::new();
            for line in detail_geometry(ui, &ctx, "IMC", area).columns.into_iter().flat_map(|c| c.lines) {
                if let Some((label, value)) = line.row_text() {
                    println!("Live thermal view {label} {value}");
                    assert!(entries.insert(label, value).is_none());
                }
            }
            for row in backend.rows.iter().filter(|r| ImcView::Thermal.section(r).is_some()) {
                assert!(super::super::reader::shown_in_main_window(row), "{}", row.name);
            }
            let policy = backend.row("DRAM Thermal Loop").unwrap();
            let Some(ReadSpec::Field(field)) = policy.read.as_ref() else { panic!("missing thermal control register") };
            let control = read_dword(field.address).unwrap();
            let base = field.address - 0x5880;
            println!("Live thermal view control {control:#010x}");
            assert_ne!(control, u32::MAX);
            if control & 0x13 == 0 {
                assert_eq!(entries["Thermal Status Sources"], "No thermal input");
                assert_eq!(entries["Monitored DRAM Thresholds"], "None");
            }
            for name in ["DRAM Thermal Events", "DRAM Thermal Thresholds", "Thermal 2× Refresh"] {
                assert!(entries.contains_key(name));
            }
            let mut checked = 0;
            for (i, channel) in [Channel::A, Channel::B].into_iter().enumerate() {
                for slot in 0..2 {
                    let read = |name: &str| backend.read_value(backend.row(&format!("DIMM {slot} {name}")).unwrap(), Some(channel));
                    let installed = backend.row(&format!("Controller DIMM {slot}")).unwrap();
                    if !backend.read_value(installed, Some(channel)).contains(" GB") { continue }
                    checked += 1;
                    if control & 0x13 == 0 { assert_eq!(read("State / Budget"), "No thermal input") }
                    if control & 2 == 0 { assert_eq!(read("PCU Temperature Code"), EM_DASH) }
                    for (name, offset) in [("Warm Threshold Code", 0x5890), ("Hot Threshold Code", 0x5898),
                        ("Warm Throttle Budget Code", 0x58d0), ("Hot Throttle Budget Code", 0x58d8)] {
                        let word = read_dword(base + offset + 4 * i as u64).unwrap();
                        assert_eq!(read(name), ((word >> (8 * slot)) & 255).to_string());
                    }
                    assert!(entries.contains_key(&format!("DIMM {slot} Thermal Throttle Counter")));
                }
            }
            assert!(checked > 0);
        });
    }

    #[test]
    #[ignore = "needs Z270 clock and capability registers"]
    fn z270_clock_view_uses_the_selected_reference() {
        use rochviewer::hardware::read::{ReadSpec, read_dword};
        use rochviewer::system_identity::pci_config_dword;
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let filter = DetailFilter { imc: Some(ImcView::Clocks), ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
            filter_bar(ui, &ctx, "IMC", &mut area);
            let mut entries = BTreeMap::new();
            for line in detail_geometry(ui, &ctx, "IMC", area).columns.into_iter().flat_map(|c| c.lines) {
                if let Some((label, value)) = line.row_text() {
                    println!("Live clock view {label} {value}");
                    assert!(entries.insert(label, value).is_none());
                }
            }
            for row in backend.rows.iter().filter(|r| ImcView::Clocks.section(r).is_some()) {
                assert!(super::super::reader::shown_in_main_window(row), "{}", row.name);
            }
            let init = backend.row("DRAM Clock Output").unwrap();
            let Some(ReadSpec::Field(field)) = init.read.as_ref() else { panic!("missing MC init register") };
            let raw = read_dword(field.address - 0x5030 + 0x5918).unwrap();
            let ref100 = raw & 128 != 0;
            let rate = f64::from(raw & 127) * if ref100 { 100.0 } else { 400.0 / 3.0 };
            let cap = pci_config_dword(0, 0, if ref100 { 0xe8 } else { 0xec }, 0).unwrap();
            println!("Live clock view SA {raw:#010x} active CAPID {cap:#010x}");
            assert_eq!(entries["Controller DDR Rate"], format!("{rate:.0} MT/s"));
            assert_eq!(entries["Controller MCLK"], format!("{:.1} MHz", rate / 2.0));
            assert_eq!(entries["Controller tCK"], format!("{:.3} ns", 2000.0 / rate));
            assert_eq!(entries["Timing Snapshot Clock Check"], "Unchanged");
            let name = if ref100 { "CPU DDR4 100 MHz Reference Fuse Rate" } else { "CPU DDR4 133 MHz Reference Fuse Rate" };
            let comparison = &entries["Active Reference · Run / Fuse"];
            assert!(comparison.contains(&entries[name]));
            if !ref100 && (cap >> 17) & 7 == 2 { assert_eq!(entries[name], "2400 MT/s") }
        });
    }

    #[test]
    #[ignore = "needs Z270 channel decoders"]
    fn z270_topology_tracks_channel_registers_and_memory_spans() {
        use rochviewer::hardware::read::{ReadSpec, read_dword};
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let filter = DetailFilter { imc: Some(ImcView::Topology), ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
            filter_bar(ui, &ctx, "IMC", &mut area);
            let mut entries = BTreeMap::new();
            for line in detail_geometry(ui, &ctx, "IMC", area).columns.into_iter().flat_map(|c| c.lines) {
                if let Some((label, value)) = line.row_text() {
                    println!("Live topology {label} {value}");
                    assert!(entries.insert(label, value).is_none());
                }
            }
            let init = backend.row("DRAM Clock Output").unwrap();
            let Some(ReadSpec::Field(field)) = init.read.as_ref() else { panic!("missing MC init register") };
            let base = field.address - 0x5030;
            let capacity = [0, 1].map(|i| {
                let dimms = read_dword(base + 0x500c + i * 4).unwrap();
                let gb = (dimms & 63) + ((dimms >> 16) & 63);
                if gb != 0 {
                    let mask = read_dword(base + 0x4254 + i * 0x400).unwrap() & 15;
                    let ch = if i == 0 { Channel::A } else { Channel::B };
                    let read = |name| backend.read_value(backend.row(name).unwrap(), Some(ch));
                    assert_eq!(read("Trained Ranks per Channel"), mask.count_ones().to_string());
                    if mask.count_ones() == 1 { assert_eq!(read("Rank Interleave Eligibility"), "Single rank") }
                }
                gb
            });
            let total = capacity[0] + capacity[1];
            let dual = capacity[0].min(capacity[1]) * 2;
            assert_eq!(entries["Dual-channel Share of DRAM"], format!("{:.1} %", 100.0 * f64::from(dual) / f64::from(total)));
            if dual != 0 {
                let hash = read_dword(base + 0x5024).unwrap();
                println!("Live topology hash {hash:#010x}");
                if hash & (1 << 28) != 0 {
                    let index = 6 + ((hash >> 24) & 7);
                    assert_eq!(entries["Channel Interleave Bit"], format!("A{index}"));
                    let bits: Vec<_> = entries["Channel XOR Inputs (model)"].split(" ⊕ ").collect();
                    for bit in 6..=19 {
                        assert_eq!(bits.contains(&format!("A{bit}").as_str()), bit == index || hash & (1 << bit) != 0);
                    }
                }
            }
            let mib = |name: &str| entries[name].strip_suffix(" MiB").unwrap().parse::<u32>().unwrap();
            assert_eq!(mib("Installed DRAM (TOM)"), total * 1024);
            assert_eq!(mib("Combined DRAM Address Spans"), mib("Low DRAM Address Span") + mib("Upper DRAM Address Span"));
            assert_eq!(mib("Combined DRAM Address Spans") + mib("Installed Outside Spans"), total * 1024);
        });
    }

    #[test]
    #[ignore = "needs Z270 DQ selectors"]
    fn z270_pin_view_matches_routed_training_triplets() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let filter = DetailFilter { imc: Some(ImcView::Routes), ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
            filter_bar(ui, &ctx, "IMC", &mut area);
            let entries = detail_geometry(ui, &ctx, "IMC", area).columns.into_iter().flat_map(|c| c.lines)
                .filter_map(|line| line.row_text()).collect::<BTreeMap<_, _>>();
            if !entries.contains_key("DQ0–2 Routing") { return }
            let mut count = 0;
            for row in backend.rows.iter().filter(|r| r.category == "Routed Pin Codes") {
                let (dq, suffix) = row.name.split_once(' ').unwrap();
                let pin = dq[2..].parse::<usize>().unwrap();
                println!("Live route {} {}", row.name, entries[&row.name]);
                for ch in [Channel::A, Channel::B] {
                    let text = backend.read_value(row, Some(ch));
                    if text == backend.unavailable { continue }
                    let (_, codes) = text.split_once(" · ").unwrap();
                    let expected = ["Rx DQ Bit Delay", "Tx DQ Bit Delay", "Rx DQ Bit Vref"].map(|group| {
                        let name = format!("Routed {group} {suffix}");
                        let Some(source) = backend.row(&name) else { return EM_DASH.to_owned() };
                        let groups = backend.read_value(source, Some(ch));
                        match groups.split_whitespace().nth(pin / 16).unwrap() {
                            "Off" => "Off".into(),
                            EM_DASH => EM_DASH.into(),
                            word => word.chars().nth(pin % 16).unwrap().to_string(),
                        }
                    });
                    assert_eq!(codes, expected.join(" "));
                    count += 1;
                }
            }
            println!("Live route samples {count}");
            assert!(count > 0);
        });
    }

    #[test]
    #[ignore = "needs Z270 per-bit training"]
    fn z270_dq_view_matches_each_controller_bit() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let render = |ui: &mut Ui, dq, byte| {
                let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
                let filter = DetailFilter { imc: Some(ImcView::Dq), dq, byte, ..Default::default() };
                ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
                filter_bar(ui, &ctx, "IMC", &mut area);
                detail_geometry(ui, &ctx, "IMC", area).columns.into_iter().flat_map(|c| c.lines)
                    .filter_map(|line| line.row_text()).collect::<BTreeMap<_, _>>()
            };
            let full = render(ui, None, None);
            assert!(full.contains_key("Rx DQ Deskew"));
            assert!(full.keys().any(|k| k.starts_with("Rx DQ Bit Vref High")));
            for (name, value) in &full {
                if name.contains(" High ") || name.contains(" Low ") { println!("Live DQ {name} {value}") }
            }
            let codes: Vec<_> = backend.rows.iter().filter(|r| r.extra_bool("dq_codes")).collect();
            assert!(!codes.is_empty());
            for bit in 0..8 {
                let projected = render(ui, Some(bit), None);
                assert_eq!(projected.len(), codes.len());
                for row in &codes {
                    let pair = [Channel::A, Channel::B].map(|ch| {
                        let raw = backend.read_value(row, Some(ch));
                        if raw == "Disabled" { return raw }
                        raw.split_whitespace().nth(bit).unwrap_or(EM_DASH).to_owned()
                    });
                    assert_eq!(projected[&row.name], module_pair_text(&pair[0], &pair[1]), "{} DQ{bit}", row.name);
                }
                let lane = render(ui, Some(bit), Some(bit));
                assert_eq!(lane.len(), codes.iter().filter(|r| r.extra_int("phy_byte") == Some(bit as i64)).count());
                for (name, value) in lane { assert_eq!(projected[&name], value) }
            }
            println!("Live DQ verified {} bit positions", codes.len() * 8);
        });
    }

    #[test]
    #[ignore = "needs Z270 compensation registers"]
    fn z270_drive_view_shows_byte_ranges_and_shared_references() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let render = |ui: &mut Ui, byte, query: &str| {
                let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
                let filter = DetailFilter { imc: Some(ImcView::Drive), byte, query: query.into(), ..Default::default() };
                ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
                filter_bar(ui, &ctx, "IMC", &mut area);
                detail_geometry(ui, &ctx, "IMC", area).columns.into_iter().flat_map(|c| c.lines)
                    .filter_map(|line| line.row_text()).collect::<BTreeMap<_, _>>()
            };
            let full = render(ui, None, "");
            for (alias, expected) in [("WrDS Up", "DQ Drive Vref Code"), ("RdODT Dn", "DQ ODT Vref Code"),
                ("WrDSCmd Up", "Command Drive Vref Code"), ("WrDSCtl Dn", "Control Drive Vref Code"),
                ("WrDSClk Up", "Clock Drive Vref Code")] {
                assert!(render(ui, None, alias).contains_key(expected), "{alias}");
            }
            let mut verified = 0;
            for (i, row) in backend.rows.iter().enumerate().filter(|(_, r)| r.category == "DQ Code Ranges") {
                assert_eq!(full[&row.name], ctx.detail_channel_text(i));
                let signal = row.name.strip_suffix(" Range").unwrap();
                let offset = backend.row(&format!("{signal} Offset")).unwrap();
                for ch in [Channel::A, Channel::B] {
                    let range = ctx.side(i, ch);
                    if matches!(range.as_str(), "N/A" | EM_DASH) { continue }
                    let trims = backend.read_value(offset, Some(ch));
                    println!("Live drive {ch:?} {signal} trims {trims} range {range}");
                    let numeric = trims.split_whitespace().enumerate()
                        .filter_map(|(lane, t)| Some((lane, t.parse::<i32>().ok()?))).collect::<Vec<_>>();
                    let low = numeric.iter().map(|v| v.1).min().unwrap();
                    let high = numeric.iter().map(|v| v.1).max().unwrap();
                    let ends = range.split(" to ").collect::<Vec<_>>();
                    let code = |s: &str| s.split_whitespace().next().unwrap().parse::<i32>().unwrap();
                    assert_eq!(code(ends.last().unwrap()) - code(ends[0]), high - low);
                    for (end, value) in [(ends[0], low), (*ends.last().unwrap(), high)] {
                        let lanes = numeric.iter().filter(|v| v.1 == value).map(|v| v.0.to_string()).collect::<Vec<_>>();
                        if lanes.len() == 8 { assert!(end.ends_with("(all bytes)")); }
                        else { assert!(end.ends_with(&format!("(B{})", lanes.join(",")))); }
                    }
                    verified += 1;
                }
            }
            assert!(verified > 0);
            for lane in 0..8 {
                let filtered = render(ui, Some(lane), "");
                assert!(!filtered.contains_key("DQ Drive Pull-up Range"));
                assert!(filtered.contains_key("DQ Drive Pull-up Combined Code"));
            }
        });
    }

    #[test]
    fn refresh_view_separates_channel_timings_from_rank_estimates() {
        let rows = [
            Row::new("tREFI", "Refresh timings", "Timings", "Right"),
            Row::new("tXSR", "Refresh timings", "Timings", "Right"),
            Row::new("Rank 2 tREFI Estimate", "Refresh Interval by Rank", "IMC", "Right"),
            Row::new("DRAM Thermal Thresholds", "DRAM Thermal State", "Sensors", "Right"),
        ];
        let layout = imc_layout(&rows, ImcView::Refresh);
        assert_eq!(layout.len(), 2);
        assert_eq!(layout[0].sections[0].rows, vec![0]);
        assert_eq!(layout[1].sections[0].rows, vec![2]);
    }

    #[test]
    #[ignore = "needs Z270 and verified SPD records on both channels"]
    fn z270_spd_limits_match_the_running_grade() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        for (channel, socket) in [(Channel::A, "A2"), (Channel::B, "B2")] {
            let ctx = TabContext { backend: &backend, values: &values, palette: &palette,
                selected: Some(channel), socket: Some(socket), channel_labels: &labels };
            super::super::ui_tests::with_ui(|ui| {
                let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
                let filter = DetailFilter { imc: Some(ImcView::SpdLimits), show_ns: true, ..Default::default() };
                ui.data_mut(|data| data.insert_temp(filter_id("Timings"), filter));
                filter_bar(ui, &ctx, "Timings", &mut area);
                let mut entries = BTreeMap::new();
                for line in detail_geometry(ui, &ctx, "Timings", area).columns.into_iter().flat_map(|c| c.lines) {
                    if let Some((label, value)) = line.row_text() {
                        println!("Live SPD limits {socket} {label} {value}");
                        assert!(entries.insert(label, value).is_none());
                    }
                }
                for timing in ["tRFC", "SPD tRFC1", "SPD tRFC2", "SPD tRFC4", "SPD tXS", "SPD tXS_FAST / tXS_ABORT"] {
                    assert!(entries[timing].contains(" ns)"), "{timing}");
                }
                assert_eq!(entries["SPD tXPR"], entries["SPD tXS"]);
                assert!(entries.contains_key("tRC lower bound (tRAS + tRP)"));
                assert!(entries.contains_key("SPD tXSDLL"));
                assert!(entries["SPD CAS options"].chars().any(|c| c.is_ascii_digit()));
            });
        }
    }

    #[test]
    #[ignore = "needs Z270 refresh registers"]
    fn z270_imc_refresh_includes_live_status_and_rank_estimates() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        for name in ["Thermal 2× Refresh", "DRAM Self-refresh Status"] {
            let row = backend.row(name).unwrap();
            assert!(row.live && super::super::reader::shown_in_main_window(row));
        }
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let filter = DetailFilter { imc: Some(ImcView::Refresh), show_ns: true, ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
            filter_bar(ui, &ctx, "IMC", &mut area);
            let view = detail_geometry(ui, &ctx, "IMC", area);
            let mut entries = BTreeMap::new();
            for line in view.columns.into_iter().flat_map(|c| c.lines) {
                if let Some((label, value)) = line.row_text() {
                    println!("Live rank refresh {label} {value}");
                    assert!(entries.insert(label, value).is_none());
                }
            }
            for name in ["tREFI", "tRFC", "Refresh Mode", "Thermal 2× Refresh", "DRAM Refresh Engine"] {
                assert!(entries.contains_key(name), "{name}");
            }
            assert!(entries.keys().any(|label| label.ends_with("Refresh Code")));
            assert!(entries["Max gap vs 70.2 µs"].ends_with(" ns"));
            assert!(entries["Max gap vs 9 × programmed tREFI"].contains("DCLK"));
            assert!(!entries.contains_key("tXSR"));
        });
    }

    #[test]
    #[ignore = "needs Z270 power management registers"]
    fn z270_imc_power_matches_idle_counters() {
        use rochviewer::hardware::read::{ReadSpec, read_dword};
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let filter = DetailFilter { imc: Some(ImcView::Power), show_ns: true, ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
            filter_bar(ui, &ctx, "IMC", &mut area);
            let view = detail_geometry(ui, &ctx, "IMC", area);
            let mut entries = BTreeMap::new();
            for line in view.columns.into_iter().flat_map(|c| c.lines) {
                if let Some((label, value)) = line.row_text() {
                    println!("Live idle {label} {value}");
                    assert!(entries.insert(label, value).is_none());
                }
            }
            for name in ["Power Down", "Self-refresh Idle Counter", "Thermal Minus Normal Idle", "tXP", "tXSR", "DRAM Self-refresh Status"] {
                assert!(entries.contains_key(name), "{name}");
            }
            assert!(!entries.contains_key("Power Down Idle Timer"));
            let init = backend.row("DRAM Clock Output").unwrap();
            let Some(ReadSpec::Field(field)) = init.read.as_ref() else { panic!("missing MC init register") };
            let sr = read_dword(field.address - 0x5030 + 0x5060).unwrap();
            println!("Live idle SR {sr:#010x}");
            assert_ne!(sr, u32::MAX);
            assert_eq!(entries["Self-refresh"], if sr & 0x10000 != 0 { "Enabled" } else { "Disabled" });
            assert_eq!(entries["Self-refresh Idle Counter"].split_whitespace().next().unwrap(), (sr & 0xffff).to_string());
            let mode = backend.row("Power Down").unwrap();
            let mut checked = 0;
            for (ch, side) in [(Channel::A, &mode.a), (Channel::B, &mode.b)] {
                let Some(ReadSpec::Field(field)) = side.as_ref().and_then(|s| s.read.as_ref()) else { continue };
                let raw = read_dword(field.address).unwrap();
                println!("Live idle {ch:?} {raw:#010x}");
                let read = |name: &str| backend.read_value(backend.row(name).unwrap(), Some(ch));
                let channel = field.address - 0x4040;
                let refresh = read_dword(channel + 0x423c).unwrap();
                let timing = read_dword(channel + 0x4240).unwrap();
                let trfc = (refresh >> 16) & 1023;
                let xs = trfc + 8 + ((timing >> 12) & 15);
                let low: u32 = read("tCKESR").split_whitespace().next().unwrap().parse().unwrap();
                if sr & 0x10000 != 0 {
                    for (name, ticks) in [
                        ("tCKESR min + tXS", low + xs),
                        ("tCKESR min + tXSDLL", low + (timing & 4095)),
                        ("SR exit to re-entry (tXS + tRFC)", xs + trfc),
                    ] {
                        assert!(entries.contains_key(name));
                        assert_eq!(read(name).split_whitespace().next().unwrap(), ticks.to_string());
                    }
                }
                if raw & 0x3000 != 0 {
                    assert!(read("tPD range (normal 1×)").ends_with("70.2 µs"));
                }
                let normal = (raw & 4095) as i32;
                let thermal = ((raw >> 16) & 255) as i32;
                assert_eq!(read("PD Idle Counter").split_whitespace().next().unwrap(), normal.to_string());
                assert_eq!(read("Thermal Idle Counter").split_whitespace().next().unwrap(), thermal.to_string());
                let expected = if raw & 0x3000 == 0 || raw & 0x0100_0000 != 0 {
                    "Inactive".to_owned()
                } else {
                    format!("{:+} cycles", thermal - normal)
                };
                assert_eq!(read("Thermal Minus Normal Idle"), expected);
                checked += 1;
            }
            assert!(checked > 0);
        });
    }

    #[test]
    #[ignore = "needs Z270 scheduler readings"]
    fn z270_imc_command_matches_scheduler() {
        use rochviewer::hardware::read::{ReadSpec, read_dword};
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let mut area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let filter = DetailFilter { imc: Some(ImcView::Command), show_ns: true, ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
            filter_bar(ui, &ctx, "IMC", &mut area);
            let view = detail_geometry(ui, &ctx, "IMC", area);
            let mut names = Vec::new();
            for line in view.columns.into_iter().flat_map(|c| c.lines) {
                if let Some((label, value)) = line.row_text() {
                    println!("Live scheduler {label} {value}");
                    if label == "North Command PI" {
                        assert!(value.matches('/').count() <= 1 || (value.starts_with("A [") && value.contains("]  B [")));
                    }
                    names.push(label);
                }
            }
            let code = backend.row("CMD Stretch Code").unwrap();
            for (ch, side) in [(Channel::A, &code.a), (Channel::B, &code.b)] {
                let Some(ReadSpec::Field(field)) = side.as_ref().and_then(|s| s.read.as_ref()) else { continue };
                let raw = read_dword(field.address).unwrap();
                println!("Live scheduler {ch:?} {raw:#010x}");
                let mode = (raw >> 2) & 3;
                assert_eq!(backend.read_value(code, Some(ch)), mode.to_string());
                for (bit, command) in ["WR", "RD", "ACT", "PRE"].iter().enumerate() {
                    let label = format!("N:1 Reset on {command}");
                    assert!(names.contains(&label));
                    let suffix = if mode != 3 { " (inactive)" } else if raw & 0x70 == 0 { " (invalid ratio)" } else { "" };
                    let state = if raw & (1 << (16 + bit)) == 0 { "Off" } else { "On" };
                    assert_eq!(backend.read_value(backend.row(&label).unwrap(), Some(ch)), format!("{state}{suffix}"));
                }
            }
            assert!(names.iter().any(|name| name == "CMD Stretch"));
        });
    }

    #[test]
    #[ignore = "needs Z270 PHY training data"]
    fn z270_imc_phy_displays_receive_enable_by_rank_and_byte() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let render = |ui: &mut Ui, filter: DetailFilter| {
                ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
                let mut panel = area;
                filter_bar(ui, &ctx, "IMC", &mut panel);
                let view = detail_geometry(ui, &ctx, "IMC", panel);
                view.columns.into_iter().flat_map(|c| c.lines).filter_map(|line| line.row_text()).collect::<BTreeMap<_, _>>()
            };
            let filter = DetailFilter { imc: Some(ImcView::Phy), ..Default::default() };
            let full = render(ui, filter.clone());
            assert!(full.contains_key("Weak Lock Latency Code"));
            for (label, value) in &full {
                if label.ends_with("Enabled Ranks") || label.starts_with("Receive Enable PI") || label == "DLL BWSEL" {
                    println!("Live PHY {label} {value}");
                }
            }
            let mut checked = 0;
            for (index, row) in backend.rows.iter().enumerate().filter(|(_, r)| r.name.starts_with("Receive Enable PI DIMM")) {
                assert_eq!(full[&row.name], ctx.detail_channel_text(index));
                for lane in 0..8 {
                    let view = render(ui, DetailFilter { rank: row.extra_int("controller_rank"), byte: Some(lane), ..filter.clone() });
                    assert_eq!(view.len(), 1);
                    let a = ctx.side(index, Channel::A);
                    let b = ctx.side(index, Channel::B);
                    assert_eq!(view[&row.name], module_pair_text(phy_bytes(&a)[lane], phy_bytes(&b)[lane]));
                    checked += 1;
                }
            }
            assert!(checked >= 8);
        });
    }

    #[test]
    #[ignore = "needs Z270 ODT pin timing"]
    fn z270_imc_odt_view_checks_routing_and_latency_sources() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let filter = DetailFilter { imc: Some(ImcView::Odt), show_ns: true, ..Default::default() };
            ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter));
            let area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            let view = detail_geometry(ui, &ctx, "IMC", area);
            assert_eq!(view.columns.len(), 2);
            let shown: BTreeMap<_, _> = view.columns.iter().flat_map(|c| &c.lines).filter_map(|line| {
                let Some((label, value)) = line.row_text() else { return None };
                println!("IMC ODT {label} {value}");
                Some((label, value))
            }).collect();
            for name in ["ODT Read Duration", "ODT Write Duration", "ODTL RD NT ON"] {
                assert!(shown[name].contains(" ns)"), "{name} {}", shown[name]);
            }
            assert!(shown.contains_key("RTT WR") && shown.contains_key("Nominal Direct ODT On / Off"));
            for ch in [Channel::A, Channel::B] {
                for pin in 0..4 {
                    let name = format!("ODT Pin {pin} Targets");
                    let Some(route) = backend.row(&name) else { continue };
                    assert!(shown.contains_key(name.as_str()));
                    let text = backend.read_value(route, Some(ch));
                    let Some((rd, wr)) = text.split_once(" / ") else { continue };
                    for row in backend.rows.iter().filter(|r| r.category == "ODT Pin Matrix") {
                        let matrix = backend.read_value(row, Some(ch));
                        let Some((read, write)) = matrix.split_once(" / ") else { continue };
                        let rank = row.extra_int("controller_rank").unwrap();
                        for (source, targets) in [(read, rd), (write, wr)] {
                            assert_eq!(source.contains(&pin.to_string()), targets.contains(&format!("R{rank}")), "{matrix} {text}");
                        }
                    }
                }
            }
        });
    }

    #[test]
    #[ignore = "needs Z270 controller Vref readings"]
    fn z270_imc_vref_matches_training_for_each_byte() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        super::super::ui_tests::with_ui(|ui| {
            let area = Rect::from_min_size(pos2(14.0, 79.0), vec2(752.0, 643.0));
            for byte in std::iter::once(None).chain((0..8).map(Some)) {
                let mut filter = DetailFilter { imc: Some(ImcView::Vref), byte, ..Default::default() };
                filter.training_choices(&ctx);
                ui.data_mut(|data| data.insert_temp(filter_id("IMC"), filter.clone()));
                let view = detail_geometry(ui, &ctx, "IMC", area);
                let mut count = 0;
                for line in view.columns.iter().flat_map(|c| &c.lines) {
                    let Some((label, value)) = line.row_text() else { continue };
                    let index = backend.rows.iter().position(|r| r.name == *label && vref_section(r).is_some()).unwrap();
                    let row = &backend.rows[index];
                    if let Some(b) = filter.byte {
                        assert!(row.extra_bool("phy_bytes") || row.extra_int("phy_byte") == Some(b as i64));
                    }
                    assert_eq!(value, ctx.detail_text(index, false, filter.byte, false));
                    if byte.is_none() || byte == Some(7) { println!("IMC Vref {byte:?} {label} {value}"); }
                    count += 1;
                }
                assert!(count > 0);
            }
        });
    }

    #[test]
    #[ignore = "needs Z270 hardware and a controller clock"]
    fn z270_live_duration_and_channel_filters_use_the_same_samples() {
        let (backend, values) = super::super::ui_tests::live();
        if backend.platform != Platform::Z270Ddr4 { return }
        let palette = Palette::new(false);
        let labels = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        let find = |name| backend.rows.iter().position(|row| row.name == name && row.tab == "Timings").unwrap();
        for name in ["tCWL", "tCWL (DRAM)", "tXP", "tWR", "tRDRD_sg", "tREFI"] {
            let text = ctx.detail_text(find(name), true, None, false);
            assert!(text.contains(" ns)"), "{name} {text}");
            println!("Live DCLK {name} {text}");
        }
        for name in ["Refresh Stagger Interval", "Maximum Refresh Interval", "Opportunistic Refresh Idle"] {
            let i = backend.rows.iter().position(|row| row.name == name && row.tab == "IMC").unwrap();
            let text = ctx.detail_text(i, true, None, false);
            println!("Live IMC refresh {name} {text}");
            if text.contains("DCLK") { assert!(text.contains(" ns)")); }
        }
        for (i, row) in backend.rows.iter().enumerate().filter(|(_, r)| r.category == "MR Command Timings") {
            let text = ctx.detail_text(i, true, None, false);
            if row.extra_int("ddr_transfers_per_second").is_some() {
                assert!(text.contains(" ns)"), "{} {text}", row.name);
            } else {
                assert!(text.contains("DCLK"), "{} {text}", row.name);
            }
            println!("Live MR timing {} {text}", row.name);
        }
        let busy = backend.read_value(backend.row("Realtime Memory").unwrap(), None);
        if backend.row("Shared PHY DDR4 Mode").is_some() {
            for name in ["tCWL", "tCWL (DRAM)", "tWR", "tWTR_S", "tWTR_L", "tRDPRE", "tWRPRE", "tCCD_S", "tCCD_L"] {
                let i = find(name);
                let text = ctx.detail_text(i, true, None, true);
                let kind = if name.starts_with("tCW") || name.starts_with("tCCD") { "[ref " } else { "[min " };
                println!("Live spacing {name} {text}");
                assert!(text.contains(kind) && text.contains(" ns)"), "{name} {text}");
                assert!(!ctx.detail_text(i, false, None, false).contains('['));
            }
            for (i, row) in backend.rows.iter().enumerate().filter(|(_, r)| r.category == "Tertiary") {
                let text = ctx.detail_text(i, false, None, true);
                let kind = if matches!(row.name.as_str(), "tWRRD_sg" | "tWRRD_dg") { "[min " } else { "[ref " };
                println!("Live turnaround {} {text}", row.name);
                assert!(text.contains(kind));
                assert!(ctx.detail_text(i, true, None, true).contains(" ns)"));
            }
            for name in ["tREFI", "tREFIx9", "tXS Offset", "tXSDLL", "tZQOPER", "tZQCS", "ZQCS Period", "tMOD"] {
                let i = find(name);
                let text = ctx.detail_text(i, false, None, true);
                println!("Live refresh {name} {text}");
                assert!(text.contains("[ref "));
                let encoded = matches!(name, "tREFIx9" | "tXS Offset" | "ZQCS Period");
                assert_eq!(ctx.detail_text(i, true, None, true).contains(" ns)"), !encoded);
            }
            for name in ["tCKE", "tXP", "tXPDLL", "tPRPDEN", "tRDPDEN", "tWRPDEN", "tAONPD", "tCPDED"] {
                let i = find(name);
                let text = ctx.detail_text(i, false, None, true);
                println!("Live power {name} {text}");
                let kind = if matches!(name, "tWRPDEN" | "tCPDED") { "[min " } else { "[ref " };
                assert!(text.contains(kind));
                assert!(ctx.detail_text(i, true, None, true).contains(" ns)"));
            }
        }
        println!("Live CKE request {busy}");
        assert!(matches!(busy.as_str(), "Idle" | "Pending"));
        for ch in [Channel::A, Channel::B] {
            let read = |name: &str| backend.read_value(backend.row(name).unwrap(), Some(ch));
            let mode = read("Power Down");
            if backend.row("Shared PHY DDR4 Mode").is_some() {
                let cwl = read("tCWL (DRAM)").parse::<u32>().unwrap();
                for (name, source, extra) in [("tWR", "tWRPRE", 4), ("tWTR_L", "tWRRD_sg", 6), ("tWTR_S", "tWRRD_dg", 6)] {
                    let actual = read(name).parse::<u32>().unwrap();
                    let combined = read(source).parse::<u32>().unwrap();
                    let check = read(&format!("{name} DDR4 Minimum"));
                    println!("Live recovery {ch:?} {name} {actual} + {cwl} + {extra} = {source} {combined} {check}");
                    assert_eq!(actual + cwl + extra, combined);
                    assert!(check.starts_with(&format!("{actual} / ")));
                }
                assert_eq!(read("tWR"), read("tWR Estimate BL8"));
                println!("Live recovery {ch:?} MR0 {}", read("Controller WR/RTP MR0 Encoding"));
            }
            if !matches!(mode.as_str(), "Disabled" | "APD" | "PPD" | "APD + PPD") { continue }
            let apd = read("Active Power Down Enable");
            let ppd = read("Precharge Power Down Enable");
            println!("Live CKE {ch:?} {mode} APD {apd} PPD {ppd}");
            assert_eq!(apd == "Enabled", mode.contains("APD"));
            assert_eq!(ppd == "Enabled", mode.contains("PPD"));
            for slot in 0..2 {
                let Some(pair) = backend.row(&format!("DIMM {slot} Idle Power CKE On / Off")) else { continue };
                let power = backend.read_value(pair, Some(ch));
                let Some((on, off)) = power.trim_end_matches(" mW").split_once(" / ") else { continue };
                let mclk = backend.read_value(backend.row("Timings MCLK").unwrap(), None);
                let mhz = mclk.trim_end_matches(" MHz").parse::<f64>().unwrap();
                let delta = read(&format!("DIMM {slot} Idle Power On Minus Off"));
                println!("Live CKE {ch:?} DIMM {slot} {power} delta {delta} MCLK {mclk}");
                for (name, value) in [("Idle", on), ("Power Down", off)] {
                    let energy = read(&format!("DIMM {slot} {name} Energy"));
                    let pj = energy.trim_end_matches(" pJ/cycle").parse::<f64>().unwrap();
                    assert!((pj * mhz / 1000.0 - value.parse::<f64>().unwrap()).abs() < 0.25);
                }
                let diff = on.parse::<f64>().unwrap() - off.parse::<f64>().unwrap();
                assert!((diff - delta.trim_end_matches(" mW").parse::<f64>().unwrap()).abs() < 0.16);
            }
        }
        assert_eq!(ctx.detail_text(find("tREFIx9"), true, None, false), ctx.detail_text(find("tREFIx9"), false, None, false));
        if backend.read_value(&backend.rows[find("Timings DDR Rate")], None) == "2400 MT/s" {
            for (name, expected) in [
                ("tCKESR", "7 DCLK (5.83 ns)"),
                ("tCKSRE", "12 DCLK (10.00 ns)"),
                ("tCKSRX", "12 DCLK (10.00 ns)"),
                ("tPD", "6 DCLK (5.00 ns)"),
                ("tACTPDEN", "2 DCLK (1.67 ns)"),
            ] {
                let text = ctx.detail_text(find(name), true, None, false);
                println!("Live minimum {name} {text}");
                assert_eq!(text, expected);
                assert_eq!(ctx.detail_text(find(name), false, None, false), text);
            }
        }
        for name in ["ODTL WR ON", "ODTL WR OFF", "ODTL WR NT ON", "ODTL WR NT OFF", "ODTL RD NT ON", "ODTL RD NT OFF"] {
            let index = backend.rows.iter().position(|row| row.name == name && row.tab == "IMC").unwrap();
            let text = ctx.detail_text(index, true, None, false);
            assert!(text.contains(" ns)"), "{name} {text}");
            println!("Live ODTL {name} {text}");
            for ch in [Channel::A, Channel::B] {
                let read = |name: &str| backend.read_value(backend.row(name).unwrap(), Some(ch));
                let expected = match name {
                    "ODTL RD NT ON" => read("tCL").parse::<u32>().unwrap() + 4,
                    "ODTL RD NT OFF" => read("tCL").parse::<u32>().unwrap() - 2,
                    _ => read("tCWL").parse::<u32>().unwrap() - 2,
                };
                assert_eq!(read(name), expected.to_string(), "{name} {ch:?}");
            }
        }
        for row in &backend.rows {
            if matches!(row.category.as_str(), "Temperature-controlled Refresh by Rank" | "Refresh Interval by Rank")
                || row.name == "Refresh Mode"
                || matches!(row.name.as_str(), "MR4 Temp Ctrl Refresh Estimate" | "Temperature-controlled Refresh"
                    | "DRAM Thermal Policy Lock" | "APD Exit (tXP)" | "PPD Exit to CAS" | "Power Down")
                || row.category == "Power Down" && row.tab == "IMC"
            {
                if row.is_dual() {
                    for ch in [Channel::A, Channel::B] {
                        let value = backend.read_value(row, Some(ch));
                        println!("Live policy {:?} {} {value}", ch, row.name);
                        if let Some(mode) = row.name.strip_suffix(" tCKE + Exit") {
                            let clocks = |name| backend.read_value(backend.row(name).unwrap(), Some(ch))
                                .split_whitespace().next()?.parse::<u32>().ok();
                            let exit = if mode == "PPD" { "PPD Exit to CAS" } else { "APD Exit (tXP)" };
                            if let (Some(cke), Some(delay)) = (clocks("tCKE"), clocks(exit)) {
                                assert_eq!(clocks(row.name.as_str()), Some(cke + delay));
                            } else {
                                assert!(clocks(row.name.as_str()).is_none());
                            }
                        }
                        if row.category == "Refresh Interval by Rank" {
                            let id = row.extra_int("controller_rank").unwrap();
                            let code = backend.row(&format!("Rank {id} Refresh Code")).unwrap();
                            let divisor = match backend.read_value(code, Some(ch)).as_str() {
                                "Cold (single refresh)" => 1.0,
                                "Hot (double refresh)" => 2.0,
                                _ => continue,
                            };
                            let trefi = backend.read_value(backend.row("tREFI").unwrap(), Some(ch)).parse::<f64>().unwrap();
                            let cycles = trefi / divisor;
                            if row.name.ends_with("tREFI Estimate") {
                                assert!(value.starts_with(&format!("{cycles} DCLK")), "{value}");
                            } else {
                                let trfc = backend.read_value(backend.row("tRFC").unwrap(), Some(ch)).parse::<f64>().unwrap();
                                assert!(value.ends_with(&format!(" / {:.2} %", 100.0 * trfc / cycles)), "{value}");
                                if divisor == 1.0 && let Some(rate) = backend.row("Nominal Refresh Cadence") {
                                    assert!(value.starts_with(&backend.read_value(rate, Some(ch))), "{value}");
                                }
                            }
                        }
                        if row.category == "Temperature-controlled Refresh by Rank" {
                            let id = row.extra_int("controller_rank").unwrap();
                            let sensor = format!("Ch{ch:?} DIMM {} R{} Refresh Temperature", id / 2, id % 2);
                            if let Some(sensor) = backend.row(&sensor) {
                                assert_eq!(value, backend.read_value(sensor, None));
                            }
                        }
                    }
                } else {
                    println!("Live policy {} {}", row.name, backend.read_value(row, None));
                }
            }
        }
        if let Some(peak) = backend.row("Peak Rx DQS PI") {
            use rochviewer::hardware::read::{ReadSpec, read_dword};
            let Some(ReadSpec::Field(field)) = backend.row("VSSHi Target Code").unwrap().read.as_ref() else { panic!() };
            let base = field.address - 0x3a24;
            let control = read_dword(field.address).unwrap();
            if let Some(row) = backend.row("VSSHi Target / Panic vs BIOS") {
                println!("Live VSSHi reference {}", backend.read_value(row, None));
            }
            for (index, ch) in [Channel::A, Channel::B].into_iter().enumerate() {
                let read = |name: &str| backend.read_value(backend.row(name).unwrap(), Some(ch));
                let words = (0..8).map(|lane| read_dword(base + index as u64 * 0x100 + lane * 0x200 + 0x78).unwrap()).collect::<Vec<_>>();
                println!("Live VSSHi {ch:?} shared {control:08X} lanes {words:08X?}");
                for (name, shift, mask) in [("Data VSSHi Target", 0, 63_u32), ("Data VSSHi Panic Code", 18, 15)] {
                    let codes = words.iter().map(|word| ((word >> shift) & mask).to_string()).collect::<Vec<_>>();
                    assert_eq!(read(name), codes.join(" "));
                }
                let output = read("Data VSSHi Raw Output Byte");
                let check = read("Data VSSHi vs Shared");
                println!("Live VSSHi {ch:?} output {output} settings {check}");
                assert_eq!(output.split_whitespace().filter(|v| v.parse::<u8>().is_ok()).count(), 8);
                assert_eq!(check, words.iter().map(|word| if (word ^ control) & 0x007d_ffff == 0 { "OK" } else { "Diff" }).collect::<Vec<_>>().join(" "));
            }
            let shared = |name: &str| backend.read_value(backend.row(name).unwrap(), None);
            if let Some(model) = backend.row("DQ Slew Model (ps)") {
                for signal in ["DQ", "Command", "Control", "Clock"] {
                    println!("Live slew {signal} code {} interval {}", shared(&format!("{signal} Slew Control Code")), shared(&format!("{signal} DLL Interval")));
                }
                for ch in [Channel::A, Channel::B] {
                    let trims = backend.read_value(backend.row("DQ Slew Offset").unwrap(), Some(ch));
                    let text = backend.read_value(model, Some(ch));
                    println!("Live slew {ch:?} trims {trims} model {text}");
                    if text == EM_DASH || text == "N/A" { continue }
                    assert_eq!(text.split_whitespace().count(), 8);
                    assert!(text.split_whitespace().all(|v| v == EM_DASH || v.parse::<u32>().is_ok_and(|n| (10..=100).contains(&n))));
                }
            }
            for row in backend.rows.iter().filter(|r| r.category == "BIOS 1302 RCOMP") {
                println!("Live RCOMP {} {}", row.name, shared(&row.name));
            }
            let comparisons: Vec<_> = backend.rows.iter().filter(|r| r.category.starts_with("RCOMP Vref")).collect();
            let candidates = backend.rows.iter().filter(|r| r.name.starts_with("RCOMP Candidate ")).count();
            assert_eq!(comparisons.len(), 5 * candidates);
            for group in comparisons.as_chunks::<5>().0 {
                for (row, signal) in group.iter().zip(["DQ ODT", "DQ Drive", "Command Drive", "Control Drive", "Clock Drive"]) {
                    let value = shared(&row.name);
                    let snapshot = shared(&format!("{signal} Vref Code"));
                    println!("Live Vref {} {value} register {snapshot}", row.name);
                    assert_eq!(value.split_whitespace().nth(2), Some(snapshot.as_str()));
                }
            }
            for row in backend.rows.iter().filter(|r| r.category.starts_with("RCOMP Estimates")) {
                assert!(row.extra_bool("phy_bytes"));
                for ch in [Channel::A, Channel::B] {
                    let text = backend.read_value(row, Some(ch));
                    println!("Live RCOMP {ch:?} {} {text}", row.name);
                    if text == EM_DASH || text == "N/A" { continue }
                    let lanes: Vec<_> = text.split_whitespace().collect();
                    assert_eq!(lanes.len(), 8);
                    assert!(lanes.iter().all(|v| *v == EM_DASH || v.parse::<u32>().is_ok_and(|n| n > 0)));
                }
            }
            let weak = shared("Shared DLL Weak Lock");
            let mode = shared("Shared PHY DDR4 Mode");
            println!("Live misc DQ interleave {} DDR4 {mode} weak lock {weak} update {}",
                shared("DQ Pin Interleave"), shared("Force Compensation Update"));
            assert_eq!(mode, "Enabled");
            assert!(matches!(weak.as_str(), "Enabled" | "Disabled"));
            for ch in [Channel::A, Channel::B] {
                let read = |name: &str| backend.read_value(backend.row(name).unwrap(), Some(ch));
                for (name, reference, comparison) in [
                    ("Data DLL Weak Lock", &weak, "DLL Weak Lock vs Shared"),
                    ("PHY DDR4 Mode", &mode, "DDR4 Mode vs Shared"),
                ] {
                    let lanes = read(name);
                    let expected = if reference == "Enabled" { "On" } else { "Off" };
                    let matches: Vec<_> = lanes.split_whitespace().map(|v| match v {
                        "On" | "Off" if v == expected => "OK",
                        "On" | "Off" => "Diff",
                        _ => "—",
                    }).collect();
                    assert_eq!(matches.len(), 8);
                    println!("Live misc {ch:?} {name} {lanes} {}", read(comparison));
                    assert_eq!(read(comparison), matches.join(" "));
                }
                for signal in ["North Command", "South Command", "Control", "CKE"] {
                    let actual = read(&format!("{signal} DLL Weak Lock"));
                    let check = read(&format!("{signal} Weak Lock vs Shared"));
                    println!("Live misc {ch:?} {signal} weak lock {actual} {check}");
                    let expected = if weak == "Enabled" { "On" } else { "Off" };
                    if matches!(actual.as_str(), "On" | "Off") {
                        assert_eq!(check, if actual == expected { "OK" } else { "Diff" });
                    }
                }
                let peaks = backend.read_value(peak, Some(ch));
                for id in 0..4 {
                    let suffix = format!("DIMM {} Rank {}", id / 2, id % 2);
                    let Some(clock) = backend.row(&format!("Clock PI {suffix}")) else { continue };
                    let Ok(ck) = backend.read_value(clock, Some(ch)).parse::<i32>() else { continue };
                    let check_steps = |prefix: &str, current: i32, valid: &[i32], phases: &[i32], max: i32, increment: i32| {
                        for (label, end, direction) in [("Decrease", valid[0], -1), ("Increase", *valid.last().unwrap(), 1)] {
                            let next = end + direction;
                            let cause = if (0..=max).contains(&next) {
                                let blocked = (0..8).filter(|&lane| phases.iter().skip(lane).step_by(8)
                                    .any(|v| !(0..=511).contains(&(v + increment * (next - current)))))
                                    .map(|lane| lane.to_string()).collect::<Vec<_>>();
                                assert!(!blocked.is_empty());
                                format!("B{}", blocked.join(","))
                            } else { "code limit".into() };
                            let actual = read(&format!("{prefix} {label} Steps {suffix}"));
                            assert_eq!(actual, format!("{} ({cause})", (end - current).abs()));
                        }
                    };
                    if let Some(row) = backend.row(&format!("IOL Code Bounds {suffix}"))
                        && backend.read_value(row, Some(ch)).contains(" to ")
                    {
                        let iol_name = suffix.trim_end_matches(" Rank 0");
                        let current = read(&format!("IOL {iol_name}")).parse::<i32>().unwrap();
                        let raw = read(&format!("Receive Enable PI {suffix}"));
                        let phases = raw.split_whitespace().map(str::parse::<i32>).collect::<Result<Vec<_>, _>>().unwrap();
                        assert_eq!(phases.len(), 8);
                        let valid: Vec<_> = (0..=15).filter(|code| {
                            phases.iter().all(|v| (0..=511).contains(&(v + 64 * (code - current))))
                        }).collect();
                        let bounds = backend.read_value(row, Some(ch));
                        let offset = read("IOL Offset").parse::<i32>().unwrap();
                        let rfr = read("RFR Delay").parse::<i32>().unwrap();
                        println!("Live IOL {ch:?} {suffix} code {current} bounds {bounds} offset {offset} RFR {rfr} phases {raw}");
                        check_steps("IOL", current, &valid, &phases, 15, 64);
                        assert_eq!(bounds, format!("{} to {}", valid.first().unwrap(), valid.last().unwrap()));
                        assert_eq!(read("IOL Offset / RFR vs BIOS"), format!("{:+} / {:+}", offset - 21, rfr - 14));
                    }
                    if let Some(row) = backend.row(&format!("WR Add Delay Code Bounds {suffix}"))
                        && backend.read_value(row, Some(ch)).contains(" to ")
                    {
                        let value = |name: &str| backend.read_value(backend.row(&format!("{name} {suffix}")).unwrap(), Some(ch));
                        let bounds = backend.read_value(row, Some(ch));
                        let current = value("WR Add Delay").parse::<i32>().unwrap();
                        let offset = 128 * (current - 1 - i32::from(read("Dec WRD") == "Enabled"));
                        assert_eq!(value("Write Delay Adjustment"), format!("{offset:+} PI"));
                        let mut phases = Vec::new();
                        for signal in ["Tx DQ", "Tx DQS"] {
                            let raw = value(&format!("{signal} PI")).split_whitespace()
                                .map(str::parse::<i32>).collect::<Result<Vec<_>, _>>().unwrap();
                            assert_eq!(raw.len(), 8);
                            assert_eq!(value(&format!("{signal} at BIOS WR Reference")),
                                raw.iter().map(|v| (v + offset).to_string()).collect::<Vec<_>>().join(" "));
                            phases.extend(raw);
                        }
                        let valid: Vec<_> = (0..=3).filter(|code| phases.iter().all(|v| (0..=511).contains(&(v + 128 * (current - code))))).collect();
                        println!("Live WR {ch:?} {suffix} code {current} offset {offset} bounds {bounds}");
                        check_steps("WR Add Delay", current, &valid, &phases, 3, -128);
                        assert_eq!(bounds, format!("{} to {}", valid.first().unwrap(), valid.last().unwrap()));
                    }
                    for signal in ["Control", "CKE Control", "North Command", "South Command", "CKE Command"] {
                        let Some(raw) = backend.row(&format!("{signal} PI {suffix}"))
                            .or_else(|| backend.row(&format!("{signal} PI"))) else { continue };
                        let raw = backend.read_value(raw, Some(ch));
                        let name = format!("{} − Clock {suffix}", if signal.ends_with("Command") {
                            format!("{signal} PI")
                        } else { signal.to_string() });
                        let Ok(codes) = raw.split(" / ").map(str::parse::<i32>).collect::<Result<Vec<_>, _>>() else { continue };
                        let actual = backend.read_value(backend.row(&name).unwrap(), Some(ch));
                        println!("Live PI {ch:?} {name} {raw} minus {ck} = {actual}");
                        assert_eq!(actual, codes.iter().map(|v| (v - ck).to_string()).collect::<Vec<_>>().join(" / "));
                    }
                }
                let actual = read("Data DLL Segment Disable Code");
                let expected = read("BIOS DLL Disable Code");
                let check = read("DLL Actual vs BIOS");
                println!("Live DLL {ch:?} peak {peaks} actual {actual} BIOS {expected} check {check}");
                let shifts = read("Rx DQS Shift Limits");
                println!("Live Rx {ch:?} DQS limits {shifts}");
                let vref = backend.row("Shared Rx Vref Code").map(|r| backend.read_value(r, Some(ch)));
                let scans = vref.as_ref().map(|_| read("Rx Vref Scan Limits"));
                if let (Some(v), Some(s)) = (&vref, &scans) {
                    println!("Live Rx {ch:?} Vref {v} scan limits {s}");
                    for odt in [60, 100] {
                        let name = format!("Rx Start if ODT {odt} Ω");
                        if backend.row(&name).is_none() { continue }
                        let start = read(&name);
                        let delta = read(&format!("Rx Δ if ODT {odt} Ω"));
                        println!("Live divider {ch:?} {odt} {start} delta {delta}");
                        if start == EM_DASH || start == "N/A" { continue }
                        let code = start.split_whitespace().last().unwrap().parse::<i32>().unwrap();
                        for (current, change) in phy_bytes(v).into_iter().zip(phy_bytes(&delta)) {
                            if change != EM_DASH {
                                assert_eq!(current.parse::<i32>().unwrap() - code, change.parse::<i32>().unwrap());
                            }
                        }
                    }
                }
                let command = read("Command Vref Adjustment Limits");
                let delta = read("Clock Buffer Code Delta");
                let clock = read("Data Clock Buffer Enable Code");
                let initial = shared("Shared Data Clock Buffer Enable Code").parse::<i32>().unwrap();
                let source = shared("Shared ODT Reference");
                let policy = read("ODT Reference vs Shared");
                println!("Live reference {ch:?} {source} {policy} clock delta {delta} command limits {command}");
                if read("DRAM Command Vref Status") == "Settled" {
                    let offset = read("DRAM Command Vref Offset Code").parse::<i32>().unwrap();
                    if offset != -64 { assert_eq!(command, format!("{:+}…{:+}", -63-offset, 63-offset)); }
                }
                let levels = backend.row("Rx Vref Est. (% VDDQ)").map(|r| backend.read_value(r, Some(ch)));
                let mv = backend.row("Rx Vref Est. (mV)").map(|r| backend.read_value(r, Some(ch)));
                println!("Live reference {ch:?} percent {levels:?} mV {mv:?}");
                let configured = shared("Configured DRAM Voltage");
                for lane in 0..8 {
                    if let Ok(value) = phy_bytes(&clock)[lane].parse::<i32>() {
                        assert_eq!(phy_bytes(&delta)[lane], format!("{:+}", value - initial));
                    }
                    let Ok(code) = phy_bytes(&peaks)[lane].parse::<u32>() else { continue };
                    let lane_codes = |label: &str| backend.rows.iter().filter(|r| r.label() == label && r.extra_bool("phy_bytes"))
                        .filter_map(|r| phy_bytes(&backend.read_value(r, Some(ch)))[lane].parse::<i32>().ok())
                        .collect::<Vec<_>>();
                    let mut edges = lane_codes("Rx DQS P PI");
                    edges.extend(lane_codes("Rx DQS N PI"));
                    let lo = *edges.iter().min().unwrap();
                    let hi = *edges.iter().max().unwrap();
                    assert_eq!(hi as u32, code);
                    assert_eq!(phy_bytes(&shifts)[lane], format!("{:+}…+{}", -lo, 63 - hi));
                    if let (Some(v), Some(s)) = (&vref, &scans)
                        && let Ok(offset) = phy_bytes(v)[lane].parse::<i32>()
                    {
                        let copies = lane_codes("Rx Vref Offset");
                        assert!(!copies.is_empty() && copies.iter().all(|&c| c == offset));
                        if let Some(levels) = &levels
                            && let Ok(pct) = phy_bytes(levels)[lane].parse::<f64>()
                        {
                            assert_eq!(source, "VDDQ");
                            assert_eq!(phy_bytes(&policy)[lane], "OK");
                            assert_eq!(((pct - 75.0) * 1.92).round() as i32, offset);
                            if let Some(mv) = &mv && configured == "1.200 V" {
                                assert_eq!(phy_bytes(mv)[lane], format!("{:.2}", 900.0 + 6.25 * f64::from(offset)));
                            }
                        }
                        assert_eq!(phy_bytes(s)[lane], format!("{:+}…+{}", -64 - offset * 2, 62 - offset * 2));
                    }
                    assert_eq!(phy_bytes(&expected)[lane], (6 - 2 * (code / 16)).to_string());
                    let a = phy_bytes(&actual)[lane];
                    let b = phy_bytes(&expected)[lane];
                    if a != EM_DASH {
                        assert_eq!(phy_bytes(&check)[lane], if a == b { "OK".into() } else { format!("{a}≠{b}") });
                    }
                }
                for row in backend.rows.iter().filter(|r| r.category.starts_with("BIOS 1302 Phase Offsets")) {
                    println!("Live phase {ch:?} {} {}", row.name, backend.read_value(row, Some(ch)));
                }
            }
        }
        for tab in ["Timings", "RTL", "Training", "IMC"] {
            let mut layout = detail_layout(ctx.rows(), tab);
            filter_sections(&mut layout, ctx.rows(), "", Some(&values), None, None);
            let indices = layout.iter().flat_map(|c| &c.sections).flat_map(|s| &s.rows);
            let mut count = 0;
            for &index in indices {
                let (a, b) = values.sides(index).unwrap();
                assert_ne!(a, b);
                count += 1;
            }
            println!("Live channel differences {tab} {count}");
            if matches!(tab, "Training" | "IMC") {
                for lane in 0..8 {
                    let mut layout = detail_layout(ctx.rows(), tab);
                    filter_sections(&mut layout, ctx.rows(), "", None, Some(lane), None);
                    let mut total = 0;
                    for &i in layout.iter().flat_map(|c| &c.sections).flat_map(|s| &s.rows) {
                        let row = &ctx.rows()[i];
                        let text = ctx.detail_text(i, false, Some(lane), false);
                        if row.extra_bool("phy_bytes") {
                            let (a, b) = values.sides(i).unwrap();
                            for side in [&a, &b] {
                                if !matches!(side.as_str(), "N/A" | EM_DASH | "") {
                                    assert_ne!(phy_bytes(side), [EM_DASH; 8], "{} {side}", row.name);
                                }
                            }
                            if row.label() == "Rx DQS P PI" || row.name == "Rx DQ Deskew" {
                                println!("Live byte {lane} {} {text}", row.name);
                            }
                        } else {
                            assert_eq!(row.extra_int("phy_byte"), Some(lane as i64));
                            assert_eq!(text, ctx.detail_channel_text(i));
                        }
                        total += 1;
                    }
                    assert!(total > 0);
                    println!("Live byte {lane} {tab} rows {total}");
                }
            }
        }
    }

    #[test]
    fn timings_and_training_share_the_compact_all_modules_view() {
        let backend = Backend { platform: Platform::Lga1700Ddr5, rows: context_rows(), unavailable: "N/A" };
        let values = Values::default();
        for (index, row) in backend.rows.iter().enumerate() {
            values.set(index, super::super::reader::read_row(&backend, row, None));
        }
        let palette = Palette::new(true);
        let labels = BTreeMap::new();
        let mut ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &labels };
        assert_eq!(ctx.detail_channel_text(0), "38/40");
        assert_eq!(detail_channel_header(None, "A1", "B1"), "All modules");
        assert_eq!(ctx.detail_channel_text(1), "38");
        ctx.selected = Some(Channel::B);
        assert_eq!(ctx.detail_channel_text(0), "40");
        assert_eq!(ctx.detail_channel_header("A1", "B1"), "B1");
        ctx.selected = Some(Channel::A);
        assert_eq!(ctx.compact_value(0), "38");
        assert_eq!(ctx.detail_channel_header("A1", "B1"), "A1");
    }

    #[test]
    fn channel_headers_prefer_the_slot_names() {
        let backend = Backend {
            platform: Platform::Lga1700Ddr5,
            rows: vec![Row::new("tCL", "Primary", "Timings", "Left").with_sides(
                Side::value(Value::text("1")).named("ChA"),
                Side::value(Value::text("2")).named("ChB"),
            )],
            unavailable: "N/A",
        };
        let values = Values::default();
        let palette = Palette::new(false);
        let none = BTreeMap::new();
        let ctx = TabContext { backend: &backend, values: &values, palette: &palette, selected: None, socket: None, channel_labels: &none };
        assert_eq!(ctx.channel_headers(Some(0), "A", "B"), ("ChA".into(), "ChB".into()));
        assert_eq!(ctx.channel_headers(None, "A1", "B1"), ("A1".into(), "B1".into()));
        let labels = BTreeMap::from([("a".to_string(), "A2".to_string())]);
        let ctx = TabContext { channel_labels: &labels, ..ctx };
        assert_eq!(ctx.channel_headers(Some(0), "A", "B"), ("A2".into(), "ChB".into()));
    }

    // --- ShadedTabTest

    #[test]
    fn system_info_alternates_starting_unshaded() {
        assert!(!shade_row(Some("System Info"), 0));
        assert!(shade_row(Some("System Info"), 1));
        assert!(!shade_row(Some("System Info"), 2));
    }

    #[test]
    fn a_tab_that_did_not_ask_for_banding_keeps_the_plain_background() {
        assert!(!SHADED_TABS.contains(&"Jedec"));
        assert!(!shade_row(Some("Jedec"), 1));
    }

    #[test]
    fn a_section_built_without_a_tab_name_is_not_shaded() {
        assert!(!shade_row(None, 1));
    }
}
