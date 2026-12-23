//! The SPD tab: per-slot module identity and the SPD timing profiles.
//!
//! The modules are read off the UI thread the first time the page is opened
//! (or when something else, such as Advanced, asks for them): an SMBus walk
//! of every SPD takes long enough to be felt. Until then the page shows its
//! labels with dashes, and the selector says what it is waiting for.

use std::collections::BTreeMap;
use std::sync::Arc;

use eframe::egui::{self, Id, Rect, ScrollArea, Ui, UiBuilder, pos2, vec2};

use rochviewer::display_values::EM_DASH;
use rochviewer::memory::spd_profiles::{SpdRecord, SpdValue};
use rochviewer::platform_profiles::Platform;
#[cfg(test)]
use rochviewer::row::Row;
use rochviewer::timings::Backend;

use super::draw::{self, COLUMN_GAP, Edge, PANEL_COLUMN_SPACING, PANEL_GAP, PANEL_PADX, PANEL_PADY};
use super::layout::{spd_tab_fields, spd_tab_profile_fields};
use super::popouts::SpdSource;
#[cfg(test)]
use super::reader::Values;
use super::selector::{self, SELECTOR_HEIGHT};
use super::theme::{self, Palette};

const TIMINGS_TABLE_TITLE: &str = "TIMINGS TABLE";

/// Where the read stands.
#[derive(Clone, Debug, Default)]
pub enum SpdState {
    #[default]
    NotStarted,
    Loading,
    Loaded(Vec<SpdRecord>),
}

/// The SPD page's state: the read it shares with Advanced, and which of
/// its modules the page shows.
#[derive(Clone, Default)]
pub struct SpdTab {
    source: SpdSource,
    /// The module the page's own selector shows.
    selected: usize,
    /// A slot picked on another page, shown here once the modules are read.
    follow: Option<String>,
}

/// The rows the SPD page moved from System Info: the whole system's channel
/// layout and capacity, keyed by the module field they stand in for.
pub const SPD_SYSTEM_ROWS: &[(&str, &str)] = &[("Channels", "system_channels"), ("Memory Capacity", "system_capacity")];

/// The selector's text before and during the read, and when nothing reads.
pub const SPD_NOT_READ: &str = "Open SPD tab to read modules";
pub const SPD_READING: &str = "Reading SPD…";
pub const SPD_NONE: &str = "No readable SPD modules";

impl SpdTab {
    pub fn state(&self) -> SpdState {
        match self.source.status() {
            (_, true) => SpdState::Loaded(self.source.snapshot().0),
            (true, false) => SpdState::Loading,
            (false, false) => SpdState::NotStarted,
        }
    }

    /// Show the module in this slot, as another page's selector now does.
    pub fn show_slot(&mut self, slot: &str) {
        self.follow = Some(slot.to_string());
    }

    /// The read itself, for Advanced to list from.
    pub fn source(&self) -> &SpdSource {
        &self.source
    }

    /// The modules once read, for anything else that lists them: the
    /// Advanced window's SPD section reads these.
    #[allow(dead_code)]
    pub fn modules(&self) -> Vec<SpdRecord> {
        match self.state() {
            SpdState::Loaded(modules) => modules,
            _ => Vec::new(),
        }
    }

    /// Read SPD once off the UI thread; later calls, from here or from
    /// Advanced, do nothing.
    pub fn load(&self, ctx: &egui::Context, backend: Arc<Backend>) {
        let ctx = ctx.clone();
        self.source.load_async(backend, move || {
            ctx.request_repaint();
            ctx.request_repaint_of(egui::ViewportId::from_hash_of("advanced"));
        });
    }

    /// The selector's choices: "slot: part" per module.
    #[cfg(test)]
    pub fn choices(modules: &[SpdRecord]) -> Vec<String> {
        Self::picks(modules).into_iter().map(|(choice, _)| choice).collect()
    }

    /// Keep every EEPROM selectable even with duplicate firmware labels.
    pub fn picks(modules: &[SpdRecord]) -> Vec<(String, usize)> {
        let labels: Vec<_> = modules.iter().enumerate().map(|(index, module)| {
            let slot = module.text("slot").filter(|s| !s.is_empty()).unwrap_or_else(|| format!("DIMM {}", index + 1));
            // An unbranded module is told from the next by its serial.
            let named = |field: &str| module.text(field).filter(|s| !matches!(s.as_str(), "" | "0" | EM_DASH));
            let part = named("part_number")
                .or_else(|| named("serial_number").map(|serial| format!("S/N {serial}")))
                .unwrap_or_else(|| "Unknown module".into());
            format!("{slot}: {part}")
        }).collect();
        labels.iter().enumerate().map(|(index, label)| {
            if labels.iter().filter(|other| *other == label).count() == 1 {
                return (label.clone(), index);
            }
            let address = |module: &SpdRecord| module.get("address").and_then(SpdValue::as_int);
            let suffix = match address(&modules[index]) {
                Some(addr) if modules.iter().filter(|m| address(m) == Some(addr)).count() == 1 => format!("0x{addr:02X}"),
                _ => format!("#{}", index + 1),
            };
            (format!("{label} [{suffix}]"), index)
        }).collect()
    }
}

/// The system-wide values the SPD page shows, from their rows.
#[cfg(test)]
pub fn spd_system_values(rows: &[Row], values: &Values) -> BTreeMap<&'static str, String> {
    let mut found = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        if row.tab != "SPD" {
            continue;
        }
        if let Some((_, key)) = SPD_SYSTEM_ROWS.iter().find(|(name, _)| *name == row.name) {
            found.insert(*key, values.text(index));
        }
    }
    found
}

/// One SPD field as the page shows it; Advanced reads it the same way.
///
/// The system-wide values moved here from System Info win over the module's
/// own, the SPD address reads in hex, and nothing reads as a dash.
pub fn spd_field_text(module: &SpdRecord, key: &str, system: &BTreeMap<&'static str, String>) -> String {
    if let Some(value) = system.get(key) {
        return if value.is_empty() { EM_DASH.to_string() } else { value.clone() };
    }
    match module.get(key) {
        Some(SpdValue::Int(address)) if key == "address" => format!("0x{address:02X}"),
        Some(value) => value.display().filter(|s| !s.is_empty()).unwrap_or_else(|| EM_DASH.to_string()),
        None => EM_DASH.to_string(),
    }
}

/// One profile cell: the value, or nothing.
pub fn spd_profile_text(module: &SpdRecord, profile: usize, key: &str) -> String {
    module.profile_text(profile, key).unwrap_or_default()
}

/// Draw the page into `area` (the content frame; its selector sits at the
/// foot of it).
pub fn show(ui: &mut Ui, spd: &mut SpdTab, palette: &Palette, platform: Platform, area: Rect) {
    let (loading, loaded, modules_arc, resolved) = spd.source.snapshot_arc();
    let fields = spd_tab_fields(platform);
    let profile_fields = spd_tab_profile_fields(platform);
    let pitch = theme::pitch(theme::ROW_HEIGHT);

    let modules: &[SpdRecord] = if loaded { &modules_arc } else { &[] };
    let picks = SpdTab::picks(modules);
    if loaded
        && let Some(slot) = spd.follow.take()
        && let Some(index) = picks.iter().position(|(_, module)| modules[*module].text("slot").as_deref() == Some(slot.as_str()))
    {
        spd.selected = index;
    }
    if spd.selected >= picks.len() {
        spd.selected = 0;
    }
    let module = picks.get(spd.selected).map(|(_, index)| &modules[*index]);
    // Before the read every value is a dash; after it, the system values
    // the read resolved fill in even when no module answered.
    let system: BTreeMap<&'static str, String> =
        SPD_SYSTEM_ROWS.iter().filter_map(|(_, key)| resolved.get(*key).map(|value| (*key, value.clone()))).collect();
    let field_text = |key: &str| match module {
        Some(module) => spd_field_text(module, key, &system),
        None => system.get(key).filter(|v| !v.is_empty()).cloned().unwrap_or_else(|| EM_DASH.to_string()),
    };

    let selector_rect = Rect::from_min_max(pos2(area.left(), area.bottom() - 1.0 - SELECTOR_HEIGHT - 2.0), pos2(area.right(), area.bottom() - 1.0));
    let panels = Rect::from_min_max(area.min, pos2(area.right(), selector_rect.top() - 3.0));
    let rows = fields.len().div_ceil(2) + profile_fields.len() + 2;
    let panels_height = rows as f32 * pitch + 4.0 * PANEL_PADY + PANEL_GAP;
    let profile_edges = profile_column_edges(ui, module, platform);
    let table_width = profile_edges.last().copied().unwrap_or_default() + 2.0 * PANEL_PADX;
    let draw_panels = |ui: &mut Ui, area| {
        draw_spd_panels(ui, area, palette, fields, profile_fields, &profile_edges, module, field_text);
    };
    if platform == Platform::Z270Ddr4 && (panels_height > panels.height() || table_width > panels.width()) {
        let mut body = ui.new_child(UiBuilder::new().max_rect(panels));
        body.set_clip_rect(body.clip_rect().intersect(panels));
        ScrollArea::both().id_salt("z270-spd").auto_shrink([false, false]).show(&mut body, |ui| {
            let size = vec2(ui.available_width().max(table_width), ui.available_height().max(panels_height));
            let (_, rect) = ui.allocate_space(size);
            draw_panels(ui, rect);
        });
    } else {
        draw_panels(ui, panels);
    }

    let (display, choices) = if loaded {
        if modules.is_empty() {
            (SPD_NONE.to_string(), vec![SPD_NONE.to_string()])
        } else {
            let choices: Vec<String> = picks.iter().map(|(choice, _)| choice.clone()).collect();
            (choices[spd.selected].clone(), choices)
        }
    } else if loading {
        (SPD_READING.to_string(), vec![SPD_READING.to_string()])
    } else {
        (SPD_NOT_READ.to_string(), vec![SPD_NOT_READ.to_string()])
    };
    if let Some(index) = selector::selector(ui, Id::unique("spd-selector"), selector_rect, palette, &display, &choices)
        && index < picks.len()
    {
        spd.selected = index;
    }
}

fn profile_column_edges(ui: &Ui, module: Option<&SpdRecord>, platform: Platform) -> Vec<f32> {
    let Some(module) = module else { return Vec::new() };
    let fields = spd_tab_profile_fields(platform);
    let font = theme::font(theme::FONT_SIZE);
    let bold = theme::bold(theme::FONT_SIZE);
    let width = |text: &str, font: &egui::FontId| draw::text_width(ui.painter(), text, font);
    let mut edge = fields.iter().map(|(label, _)| width(label, &font))
        .fold(width(TIMINGS_TABLE_TITLE, &bold), f32::max);
    // Each right-aligned profile column is as wide as its widest visible entry.
    let count = if platform == Platform::Z270Ddr4 { module.profiles.len() } else { module.profiles.len().min(5) };
    (0..count).map(|profile| {
        let header = spd_profile_text(module, profile, "name");
        let widest = fields.iter().map(|(_, key)| width(&spd_profile_text(module, profile, key), &font))
            .fold(width(&header, &bold), f32::max);
        edge += widest + COLUMN_GAP;
        edge
    }).collect()
}

#[allow(clippy::too_many_arguments)]
fn draw_spd_panels(
    ui: &Ui, area: Rect, palette: &Palette, fields: &[(&str, &str)],
    profile_fields: &[(&str, &str)], profile_edges: &[f32], module: Option<&SpdRecord>,
    field_text: impl Fn(&str) -> String,
) {
    let font = theme::font(theme::FONT_SIZE);
    let bold = theme::bold(theme::FONT_SIZE);
    let pitch = theme::pitch(theme::ROW_HEIGHT);
    let painter = ui.painter_at(area);
    let width = |text: &str, font: &egui::FontId| draw::text_width(&painter, text, font);

    // The two info halves: names, the 25px gap, values ending on one edge.
    let per_column = fields.len().div_ceil(2);
    let halves: Vec<&[(&str, &str)]> = vec![&fields[..per_column.min(fields.len())], &fields[per_column.min(fields.len())..]];
    let info_height = 2.0 * PANEL_PADY + pitch * (per_column + 1) as f32;
    let mut left = area.left();
    for (column, half) in halves.iter().enumerate() {
        let texts: Vec<(&str, String)> = half.iter().map(|(label, key)| (*label, field_text(key))).collect();
        let names_w = texts.iter().map(|(label, _)| width(label, &font)).fold(0.0, f32::max);
        let values_w = texts.iter().map(|(_, value)| width(value, &font)).fold(0.0, f32::max);
        let edge = names_w + COLUMN_GAP + values_w;
        // The first half ends on its values; the second takes the rest.
        // The first half's trailing filler cell is an empty label, which
        // took a pixel in the Tk grid.
        let right = if column == 0 { left + PANEL_PADX + edge + 1.0 + PANEL_PADX } else { area.right() };
        let panel = Rect::from_min_max(pos2(left, area.top()), pos2(right, area.top() + info_height));
        draw::panel(&painter, panel, palette);
        let x = left + PANEL_PADX;
        let top = area.top() + PANEL_PADY;
        let heading = draw::row_rect(x, right - PANEL_PADX, top, pitch, 0);
        draw::text_in_row(&painter, heading, x, Edge::Left, if column == 0 { "MODULE" } else { "IDENTITY" }, &bold, palette.value);
        for (n, (label, value)) in texts.iter().enumerate() {
            let rect = draw::row_rect(x, right - PANEL_PADX, top, pitch, n + 1);
            draw::text_in_row(&painter, rect, x, Edge::Left, label, &font, palette.text);
            draw::text_in_row(&painter, rect, x + edge, Edge::Right, value, &font, palette.value);
        }
        left = right + PANEL_COLUMN_SPACING;
    }

    // The timings table and the space below it share one panel, which runs
    // down to the module selector.
    let table_top = area.top() + info_height + PANEL_GAP;
    let table = Rect::from_min_max(pos2(area.left(), table_top), pos2(area.right(), area.bottom()));
    draw::panel(&painter, table, palette);
    let x = area.left() + PANEL_PADX;
    let top = table_top + PANEL_PADY;
    let row_painter = painter.with_clip_rect(table.shrink(1.0));
    let heading = draw::row_rect(x, table.right() - PANEL_PADX, top, pitch, 0);
    draw::text_in_row(&row_painter, heading, x, Edge::Left, TIMINGS_TABLE_TITLE, &bold, palette.value);
    if let Some(module) = module {
        for (profile, edge) in profile_edges.iter().enumerate() {
            draw::text_in_row(&row_painter, heading, x + edge, Edge::Right, &spd_profile_text(module, profile, "name"), &bold, palette.text);
        }
    }
    for (n, (label, key)) in profile_fields.iter().enumerate() {
        let rect = draw::row_rect(x, table.right() - PANEL_PADX, top, pitch, n + 1);
        draw::text_in_row(&row_painter, rect, x, Edge::Left, label, &font, palette.text);
        if let Some(module) = module {
            for (profile, edge) in profile_edges.iter().enumerate() {
                draw::text_in_row(&row_painter, rect, x + edge, Edge::Right, &spd_profile_text(module, profile, key), &font, palette.value);
            }
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use rochviewer::memory::spd_profiles::SpdProfile;

    fn module() -> SpdRecord {
        let mut record = SpdRecord::default();
        record.set("slot", "A1");
        record.set("part_number", "TMXFL1680838KWK");
        record.set("address", 0x50i64);
        record.set("capacity", "16 GB");
        record.set("dram_die", "");
        let mut profile = SpdProfile::new();
        profile.insert("name", SpdValue::text("XMP-8000"));
        profile.insert("cl", SpdValue::Int(38));
        profile.insert("trrd_l", SpdValue::None);
        record.profiles.push(profile);
        record
    }

    #[test]
    fn spd_field_text_reads_hex_dashes_and_system_values() {
        let module = module();
        let mut system = BTreeMap::new();
        assert_eq!(spd_field_text(&module, "address", &system), "0x50");
        assert_eq!(spd_field_text(&module, "capacity", &system), "16 GB");
        assert_eq!(spd_field_text(&module, "dram_die", &system), EM_DASH);
        assert_eq!(spd_field_text(&module, "pmic", &system), EM_DASH);
        system.insert("system_capacity", "32 GB".to_string());
        assert_eq!(spd_field_text(&module, "system_capacity", &system), "32 GB");
    }

    #[test]
    fn profile_cells_show_nothing_for_a_missing_value() {
        let module = module();
        assert_eq!(spd_profile_text(&module, 0, "name"), "XMP-8000");
        assert_eq!(spd_profile_text(&module, 0, "cl"), "38");
        assert_eq!(spd_profile_text(&module, 0, "trrd_l"), "");
        assert_eq!(spd_profile_text(&module, 3, "cl"), "");
    }

    #[test]
    fn long_z270_cas_lists_contribute_to_the_timings_table_width() {
        let mut dimm = module();
        let mut profile = dimm.profiles.remove(0);
        profile.insert("cas_options", "14, 16, 18, 20, 22, 24, 26, 28, 30, 32".into());
        dimm.profiles = vec![profile; 9];
        super::super::ui_tests::with_ui(|ui| {
            let edges = profile_column_edges(ui, Some(&dimm), Platform::Z270Ddr4);
            assert_eq!(edges.len(), 9);
            assert!(edges.windows(2).all(|w| w[1] > w[0]));
            assert!(edges[4] + 2.0 * PANEL_PADX > 780.0);
            let legacy = profile_column_edges(ui, Some(&dimm), Platform::Lga1700Ddr4);
            assert_eq!(legacy.len(), 5);
            assert!(legacy[4] + 2.0 * PANEL_PADX < 780.0);
        });
    }

    #[test]
    fn choices_name_the_slot_and_part() {
        let mut unnamed = SpdRecord::default();
        unnamed.set("part_number", "");
        assert_eq!(SpdTab::choices(&[module(), unnamed]), vec!["A1: TMXFL1680838KWK", "DIMM 2: Unknown module"]);
    }

    #[test]
    fn modules_that_read_alike_are_selectable_by_address_or_index() {
        let mut second = module();
        second.set("address", 0x52i64);
        assert_eq!(SpdTab::picks(&[module(), second]), vec![
            ("A1: TMXFL1680838KWK [0x50]".to_string(), 0), ("A1: TMXFL1680838KWK [0x52]".to_string(), 1),
        ]);
        assert_eq!(SpdTab::choices(&[module(), module()]), ["A1: TMXFL1680838KWK [#1]", "A1: TMXFL1680838KWK [#2]"]);
    }

    #[test]
    fn the_page_and_advanced_share_one_read() {
        // The Python's page and window both listed `_spd_modules`; the port
        // started a second SMBus walk for Advanced.
        let tab = SpdTab::default();
        let advanced = tab.source().clone();
        assert_eq!(advanced.status(), (false, false));
        let source = super::super::popouts::SpdSource::with(vec![module()], Default::default());
        let tab = SpdTab { source: source.clone(), selected: 0, follow: None };
        assert!(matches!(tab.state(), SpdState::Loaded(ref m) if m.len() == 1));
        assert_eq!(tab.source().snapshot().0.len(), 1);
    }

    // --- tests/test_window_fit.py: test_spd_resolves_the_moved_system_memory_values

    #[test]
    fn spd_resolves_the_moved_system_memory_values() {
        let rows = vec![
            Row::new("Memory Capacity", "System", "SPD", "FullWidth").with_value("32 GB"),
            Row::new("Channels", "System", "SPD", "FullWidth").with_value("Dual Channel"),
            Row::new("Channels", "System", "System Info", "Left").with_value("ignored"),
        ];
        let values = Values::default();
        let backend = rochviewer::timings::Backend { platform: Platform::Lga1700Ddr5, rows, unavailable: "N/A" };
        for (index, row) in backend.rows.iter().enumerate() {
            values.set(index, super::super::reader::read_row(&backend, row, None));
        }
        let system = spd_system_values(&backend.rows, &values);
        assert_eq!(system.get("system_capacity").map(String::as_str), Some("32 GB"));
        assert_eq!(system.get("system_channels").map(String::as_str), Some("Dual Channel"));
    }
}
