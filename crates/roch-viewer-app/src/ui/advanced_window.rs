//! One searchable window holding every row the tabs show.
//!
//! The tabs are organised for reading a timing set at a glance, which is the
//! wrong shape when you know the name of the one field you want. This window
//! is the other half: everything in one list, filtered as you type.
//!
//! The Python built the rows once as widgets and hid rather than destroyed
//! them when the filter changed, because a keystroke that rebuilt three
//! hundred label pairs was visibly slow. egui draws every frame from the
//! list, so the same idea is kept as data: the rows are worked out once (their
//! group, their search text, whether they pair) and the filter only changes
//! which of them are drawn.
//!
//! Each row lays its name and value out against the full width of its own
//! line rather than a grid shared by the whole list. A shared grid sized each
//! column to its widest cell anywhere in the list, so the motherboard string
//! -- 378px of "ASUSTeK COMPUTER INC. ROG MAXIMUS Z790 APEX (Rev 1.xx)" --
//! set the width of the value column for all 235 rows and left the name
//! column 5px to live in. Per-row layout keeps a long value's cost to its own
//! row, and gives the band something that spans the full width to paint on.
//!
//! The values are read on a worker rather than in the frame: a register, the
//! SMU or WMI can each take milliseconds, and the window should never wait.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Align, Color32, CornerRadius, FontId, Rect, Sense, Ui, UiBuilder, pos2, vec2};

use super::popouts::{self, ChannelLabels, PopoutStyle};
use super::theme::Palette;

pub const REFRESH_MS: u64 = 1000;

/// The dump lands on the desktop under one name, overwritten each time. A
/// timestamped name would leave a pile of files behind after a tuning
/// session, and the thing people do with this is paste the latest one.
pub const DUMP_NAME: &str = "RochViewer.txt";

/// Two spaces in, the name padded to here, then " : ", which puts the
/// separator at column 38 -- measured off the reference tool's own dump
/// rather than guessed, so the two files line up when read side by side. A
/// longer name pushes its own colon right rather than being truncated, which
/// is what that dump does and what keeps a long register name readable.
pub const DUMP_NAME_WIDTH: usize = 36;
#[cfg_attr(not(test), allow(dead_code))]
pub const DUMP_SEPARATOR_COLUMN: usize = 38;

pub const ROW_HEIGHT: f32 = 19.0;

/// A row's height with the chosen text size and spacing.
fn row_height() -> f32 {
    super::theme::pitch(ROW_HEIGHT)
}

/// The pitch of a wrapped value's lines: Consolas at 12px, as Tk spaced it.
const WRAPPED_LINE_HEIGHT: f32 = 14.0;

/// Each channel column, sized to the widest paired reading the tabs produce:
/// 126px of "120 ns / 98 ns" on the tRFC pair, with "RZQ/6 (40)" close
/// behind. It was 58, which reserved less than half of that, so two RTT
/// values ran into each other with four pixels between them.
pub const CHANNEL_WIDTH: f32 = 130.0;

/// Sized to the widest row the tabs actually produce rather than to the
/// widest name plus the widest value, which never share a row: the longest
/// names are on Misc against Enabled/Disabled, and the longest values are on
/// System Info against names like OS and CPU. 520 fit every row but the OS
/// string, "Microsoft Windows 11 Professional (x64)", which wrapped to a
/// second line; the 40px added here all go to the value, where that string
/// needed them.
pub const WINDOW_WIDTH: f32 = 560.0;
pub const WINDOW_HEIGHT: f32 = 800.0;

/// What a row keeps for its name and the paddings either side of the value.
/// Every name fits in it: it is what the two channel columns left of the
/// 520px the window was before.
pub const NAME_RESERVE: f32 = 260.0;

/// The width is fixed, so the space a value gets is known and a long one can
/// be wrapped instead of left to crowd its name. A single-channel row spans
/// both channel columns and whatever else the name does not keep.
pub const VALUE_WRAP: f32 = WINDOW_WIDTH - NAME_RESERVE;

/// A paired row's two values each get one channel column, less the 4px
/// either side of the cell.
pub const PAIRED_VALUE_WRAP: f32 = CHANNEL_WIDTH - 8.0;

// The header strip: the search box and the Dump button beside it.
const HEADER_PAD: f32 = 6.0;
/// The strip is as tall as the "Search:" label in it; the entry and the
/// button are 24px, centred on it.
const HEADER_HEIGHT: f32 = 28.0;
const CONTROL_HEIGHT: f32 = 24.0;
const SEARCH_LABEL_WIDTH: f32 = 54.0;
const DUMP_WIDTH: f32 = 62.0;
const COUNT_HEIGHT: f32 = 28.0;

/// Where egui centres a 12.75px line against where Tk set the same label,
/// measured off the two windows side by side: the names sat a pixel low,
/// and the values, headings, search label and count line a pixel high.
const NAME_NUDGE: f32 = -1.0;
const VALUE_NUDGE: f32 = 1.0;
const HEADING_NUDGE: f32 = 1.0;
const HEADER_TEXT_NUDGE: f32 = 1.0;
const BODY_PAD: f32 = 4.0;

/// What one row read: one displayed value, or both channels of a row that
/// reads two. `None` is a reading with nothing in it (Python's `None`).
#[derive(Clone, Debug, PartialEq)]
pub enum Reading {
    Single(Option<String>),
    Pair(Option<String>, Option<String>),
}

#[cfg_attr(not(test), allow(dead_code))]
impl Reading {
    pub fn single(text: impl Into<String>) -> Self {
        Reading::Single(Some(text.into()))
    }

    pub fn pair(a: impl Into<String>, b: impl Into<String>) -> Self {
        Reading::Pair(Some(a.into()), Some(b.into()))
    }
}

/// Read one row. An `Err` (or a panic) is a row that raised.
pub type EntryRead = Arc<dyn Fn() -> Result<Reading, String> + Send + Sync>;

/// One row of the list: `(tab, category, name, read[, label])` in the Python.
///
/// `paired` says whether the row reads two channels. The Python found that
/// out by calling the reader once while building; here every feeder knows it
/// from the row, so the window never reads on the frame to decide a layout.
#[derive(Clone)]
pub struct Entry {
    pub tab: String,
    pub category: String,
    /// The row's own name: what the dump writes.
    pub name: String,
    /// What the tab calls the row, shown in place of the name; a search
    /// matches either.
    pub label: String,
    pub details: String,
    pub paired: bool,
    /// Whether the worker should keep re-reading this entry on every timer
    /// tick once it has been read once. Static timings/training/IMC/RTL rows
    /// cannot change without a reboot and need only be read once.
    pub live: bool,
    pub read: EntryRead,
}

impl Entry {
    pub fn new(
        tab: impl Into<String>,
        category: impl Into<String>,
        name: impl Into<String>,
        paired: bool,
        read: impl Fn() -> Result<Reading, String> + Send + Sync + 'static,
    ) -> Self {
        let name = name.into();
        Entry {
            tab: tab.into(),
            category: category.into(),
            details: String::new(),
            label: name.clone(),
            name,
            paired,
            live: true,
            read: Arc::new(read),
        }
    }

    pub fn with_live(mut self, live: bool) -> Self {
        self.live = live;
        self
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        let label = label.into();
        if !label.is_empty() {
            self.label = label;
        }
        self
    }

    /// Call the reader, a panic counting as a raise.
    pub fn reading(&self) -> Result<Reading, String> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.read)()))
            .unwrap_or_else(|_| Err("the reader panicked".to_string()))
    }
}

/// The user's Desktop, where the desktop says it is. Many Linux setups do not have
/// one at all, and a dump written into a folder this just made is one the user
/// cannot find, so without one it goes in the home folder.
#[cfg(not(windows))]
pub fn desktop_directory() -> PathBuf {
    let desktop = super::screenshot::user_directory("XDG_DESKTOP_DIR", "Desktop");
    if desktop.is_dir() {
        return desktop;
    }
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or(desktop)
}

/// The user's Desktop, asked of Windows rather than assumed.
///
/// ~/Desktop is wrong on any machine whose desktop is redirected -- OneDrive
/// does it by default -- and a dump written there is one the user cannot
/// find. SHGetFolderPathW answers where it actually is; the expanded home is
/// the fallback for when that call is unavailable.
#[cfg(windows)]
pub fn desktop_directory() -> PathBuf {
    use windows::Win32::UI::Shell::SHGetFolderPathW;

    let mut buffer = [0u16; 260];
    // CSIDL_DESKTOPDIRECTORY, current user, no creation.
    // SAFETY: a MAX_PATH buffer, as the call requires.
    match unsafe { SHGetFolderPathW(None, 0x0010, None, 0, &mut buffer) } {
        Ok(()) => {
            let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
            if end > 0 {
                return PathBuf::from(String::from_utf16_lossy(&buffer[..end]));
            }
        }
        Err(error) => eprintln!("Could not ask Windows for the desktop: {error}"),
    }
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join("Desktop")
}

fn na_if_blank(part: &Option<String>) -> String {
    match part.as_deref() {
        None | Some("") => "N/A".to_string(),
        Some(text) => text.to_string(),
    }
}

/// Render `entries` as the aligned "name : value" text of the dump.
///
/// Pure, so the layout can be checked without a window or a machine to read.
/// A row that raises is written as N/A rather than dropped, because a dump
/// that silently omits what it could not read is a dump you cannot trust to
/// be complete.
pub fn format_dump(entries: &[Entry]) -> String {
    let mut lines = Vec::with_capacity(entries.len());
    // The dump keeps each row's own name, lined up with the reference tool's
    // dump; the label a tab shows it under is the window's business.
    for entry in entries {
        let value = match entry.reading() {
            Err(_) => "N/A".to_string(),
            // Both channels, in the order the tab shows them.
            Ok(Reading::Pair(a, b)) => format!("{} | {}", na_if_blank(&a), na_if_blank(&b)),
            Ok(Reading::Single(value)) => na_if_blank(&value),
        };
        lines.push(format!("  {:<width$} : {}", entry.name, value, width = DUMP_NAME_WIDTH));
    }
    lines.join("\n") + "\n"
}

/// An I/O error as Python's `str(OSError)` wrote it for a failed `open`:
/// `[Errno 13] Permission denied: 'C:\\...'` -- the errno Python mapped the
/// Windows error to, and the path as its repr. An error with no errno of
/// its own keeps the system's message.
pub fn python_os_error(error: &std::io::Error, path: &std::path::Path) -> String {
    // On Linux the error already is the errno.
    #[cfg(not(windows))]
    let errno = match error.raw_os_error() {
        Some(2) => Some((2, "No such file or directory")),
        Some(13) => Some((13, "Permission denied")),
        Some(28) => Some((28, "No space left on device")),
        Some(22) => Some((22, "Invalid argument")),
        _ => None,
    };
    #[cfg(windows)]
    let errno = match error.raw_os_error() {
        Some(2) | Some(3) => Some((2, "No such file or directory")),
        Some(5) | Some(32) | Some(33) => Some((13, "Permission denied")),
        Some(112) => Some((28, "No space left on device")),
        Some(123) => Some((22, "Invalid argument")),
        _ => None,
    };
    let text = path.to_string_lossy().replace('\\', r"\\");
    let repr = if text.contains('\'') && !text.contains('"') { format!("\"{text}\"") } else { format!("'{}'", text.replace('\'', r"\'")) };
    match errno {
        Some((number, message)) => format!("[Errno {number}] {message}: {repr}"),
        None => error.to_string(),
    }
}

/// What a row shows for one reading: the channel-A (or only) text and the
/// channel-B text.
///
/// A pair means the row reads two channels; anything else is one value,
/// which sits in the channel-A column so it lines up with the readings above
/// and below it. Both columns always, even where the channels agree.
/// Blanking the matching side saved width but emptied B1 on almost every
/// row, since most settings are the same on both modules -- and an empty
/// column reads as no reading rather than as agreement.
pub fn shown_text(reading: Result<Reading, String>) -> (String, String) {
    match reading {
        Err(_) => ("N/A".to_string(), String::new()),
        Ok(Reading::Pair(a, b)) => (a.unwrap_or_default(), b.unwrap_or_default()),
        Ok(Reading::Single(value)) => (value.unwrap_or_default(), String::new()),
    }
}

/// Every word must appear somewhere in the row, so "skew vref" narrows
/// rather than widening the way a single substring would. Folded here as well
/// as on the way in: the haystack is built lowercase, and a filter that
/// skipped the fold would silently match nothing.
pub fn matches(filter: &str, haystack: &str) -> bool {
    filter.to_lowercase().split_whitespace().all(|word| {
        // "MCHBAR" itself contains "ChB". Match a channel selector as
        // a whole word when the row includes register metadata.
        if matches!(word, "cha" | "chb") && haystack.contains("mchbar +") {
            haystack.split_whitespace().any(|token| token == word)
        } else {
            haystack.contains(word)
        }
    })
}

/// One row high, or two when the value has to wrap to fit.
///
/// Measured rather than guessed from the character count: the row names are
/// monospaced but the values are not all the same width, and a value that
/// wrapped in a row kept at one line would lose its second half with nothing
/// on screen to say so. `None` is a value that could not be measured.
pub fn value_height(measured: Option<f32>) -> f32 {
    match measured {
        Some(width) if width > VALUE_WRAP => row_height() * 2.0,
        _ => row_height(),
    }
}

/// The background for one line of the list, headings included.
pub fn band(palette: &Palette, line: usize) -> Color32 {
    if line % 2 == 1 { palette.band } else { palette.bg }
}

/// The count line under the search box.
pub fn count_text(visible: usize, total: usize) -> String {
    if visible == total { format!("{total} rows") } else { format!("{visible} of {total} rows") }
}

type Group = (String, String);

/// What a row shows: the channel-A (or only) text and the channel-B text.
type Shown = (String, String);

struct RowInfo {
    group: Group,
    haystacks: Vec<String>,
}

/// Every row from the requested tabs, searchable and refreshing live.
pub struct AdvancedWindow {
    pub open: bool,
    pub palette: Palette,
    entries: Arc<Vec<Entry>>,
    live_count: usize,
    pub(super) pending_spd: Option<popouts::SpdSource>,
    spd_headers: HashMap<Group, [String; 2]>,
    /// The two channel headings, filled in off the UI thread once the
    /// installed modules are known.
    pub(crate) channel_labels: ChannelLabels,
    rows: Vec<RowInfo>,
    /// Which sections have a row that reads two channels. A section of
    /// single-channel rows carrying A1/B1 labels names two columns that
    /// nothing beneath it fills.
    paired_groups: HashSet<Group>,
    search: String,
    filter: String,
    visible: Vec<usize>,
    count: String,
    /// What each row shows, by entry index; written by the worker.
    values: Arc<Mutex<Vec<Option<Shown>>>>,
    /// Which rows the worker reads: only what is on screen, so a filtered
    /// list costs a filtered read.
    wanted: Arc<Mutex<Vec<usize>>>,
    wake: Option<Sender<()>>,
    paused: Arc<std::sync::atomic::AtomicBool>,
    dump_result: Arc<Mutex<Option<String>>>,
    focused: bool,
    refresh: Duration,
}

impl AdvancedWindow {
    pub fn new(entries: Vec<Entry>, channel_labels: ChannelLabels, palette: Palette) -> Self {
        let rows: Vec<RowInfo> = entries
            .iter()
            .map(|e| RowInfo {
                group: (e.tab.clone(), e.category.clone()),
                // Keep each channel's offset and bits together. Otherwise
                // "ChB 0x4070" also matches a row with 0x4070 only on ChA.
                haystacks: {
                    let mut common = format!("{} {} {} {}", e.tab, e.category, e.name, e.label);
                    let mut channels = Vec::new();
                    for line in e.details.lines() {
                        if line.starts_with("ChA  ") || line.starts_with("ChB  ") {
                            channels.push(line);
                        } else {
                            common.push(' ');
                            common.push_str(line);
                        }
                    }
                    if channels.is_empty() {
                        vec![common.to_lowercase()]
                    } else {
                        channels.into_iter().map(|line| format!("{common} {line}").to_lowercase()).collect()
                    }
                },
            })
            .collect();
        let paired_groups = entries.iter().filter(|e| e.paired).map(|e| (e.tab.clone(), e.category.clone())).collect();
        let count = entries.len();
        let mut window = AdvancedWindow {
            open: true,
            palette,
            entries: Arc::new(entries),
            live_count: count,
            pending_spd: None,
            spd_headers: HashMap::new(),
            channel_labels,
            rows,
            paired_groups,
            search: String::new(),
            filter: String::new(),
            visible: Vec::new(),
            count: String::new(),
            values: Arc::new(Mutex::new(vec![None; count])),
            wanted: Arc::new(Mutex::new(Vec::new())),
            wake: None,
            paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dump_result: Arc::new(Mutex::new(None)),
            focused: false,
            refresh: Duration::from_millis(REFRESH_MS),
        };
        window.apply_filter();
        window
    }

    /// The rows the current filter shows, by entry index.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn visible(&self) -> &[usize] {
        &self.visible
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn count(&self) -> &str {
        &self.count
    }

    /// Set the search text, as typing it would.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_search(&mut self, text: &str) {
        self.search = text.to_string();
        self.filter_changed();
    }

    fn filter_changed(&mut self) {
        let text = self.search.trim().to_lowercase();
        if text == self.filter {
            return;
        }
        self.filter = text;
        self.apply_filter();
    }

    fn apply_filter(&mut self) {
        self.visible = (0..self.rows.len()).filter(|&i| {
            self.rows[i].haystacks.iter().any(|text| matches(&self.filter, text))
        }).collect();
        self.count = count_text(self.visible.len(), self.rows.len());
        if let Ok(mut wanted) = self.wanted.lock() {
            // Snapshot entries are appended after the live reader's range.
            let end = self.visible.partition_point(|&index| index < self.live_count);
            wanted.clear();
            wanted.extend_from_slice(&self.visible[..end]);
        }
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
    }

    fn finish_spd(&mut self, ctx: &egui::Context) {
        let Some(source) = &self.pending_spd else { return };
        if source.status().0 {
            ctx.request_repaint_after(Duration::from_millis(150));
            return;
        }
        let sections = popouts::z270_spd_sections(source);
        self.pending_spd = None;
        {
            let entries = Arc::make_mut(&mut self.entries);
            let mut values = self.values.lock().unwrap_or_else(|e| e.into_inner());
            for (headers, section) in sections {
                for entry in section {
                    let group = (entry.tab.clone(), entry.category.clone());
                    self.spd_headers.entry(group.clone()).or_insert_with(|| headers.clone());
                    let (a, b) = shown_text(entry.reading());
                    // Search one socket at a time so a part number on B2
                    // cannot satisfy a query for that part on A2.
                    let haystacks = headers.iter().zip([&a, &b])
                        .filter(|(_, value)| !value.is_empty())
                        .map(|(slot, value)| format!("SPD {slot} {} {} {value}", entry.category, entry.label).to_lowercase())
                        .collect::<Vec<_>>();
                    if haystacks.is_empty() { continue }
                    self.rows.push(RowInfo { group, haystacks });
                    values.push(Some((a, b)));
                    entries.push(entry);
                }
            }
        }
        self.apply_filter();
    }

    fn start_worker(&mut self, ctx: &egui::Context) {
        if self.wake.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel::<()>();
        self.wake = Some(sender);
        let entries = self.entries.clone();
        let wanted = self.wanted.clone();
        let values = self.values.clone();
        let paused = self.paused.clone();
        let ctx = ctx.clone();
        let viewport = ctx.viewport_id();
        let refresh = self.refresh;
        let spawned = std::thread::Builder::new()
            .name("advanced-reader".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                loop {
                    if paused.load(std::sync::atomic::Ordering::Relaxed) {
                        if receiver.recv().is_err() {
                            return;
                        }
                        while receiver.try_recv().is_ok() {}
                        continue;
                    }
                    let rows = wanted.lock().map(|w| w.clone()).unwrap_or_default();
                    let mut changed = false;
                    for index in rows {
                        if !entries[index].live {
                            let already_read = values.lock().unwrap_or_else(|e| e.into_inner())[index].is_some();
                            if already_read {
                                continue;
                            }
                        }
                        let shown = shown_text(entries[index].reading());
                        let mut values = values.lock().unwrap_or_else(|e| e.into_inner());
                        if values[index].as_ref() != Some(&shown) {
                            values[index] = Some(shown);
                            changed = true;
                        }
                    }
                    if changed {
                        ctx.request_repaint_of(viewport);
                    }
                    match receiver.recv_timeout(refresh) {
                        Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                    // Collapse a burst of keystrokes into one pass.
                    while receiver.try_recv().is_ok() {}
                }
            });
        if let Err(error) = spawned {
            eprintln!("Advanced window cannot read: {error}");
        }
    }

    /// Write every row to RochViewer.txt on the desktop.
    ///
    /// Reported in the count line under the search box rather than a
    /// dialog: the window stays usable, and the path is the one thing worth
    /// saying. Written off the frame, since it reads every row.
    fn dump(&self, ctx: &egui::Context) {
        let entries = self.entries.clone();
        let result = self.dump_result.clone();
        let ctx = ctx.clone();
        let viewport = ctx.viewport_id();
        let _ = std::thread::Builder::new().name("advanced-dump".into()).stack_size(256 * 1024).spawn(move || {
            let path = desktop_directory().join(DUMP_NAME);
            let mut text = format_dump(&entries);
            // Windows line endings there, as the Python opened the file with
            // newline="\r\n".
            if cfg!(windows) {
                text = text.replace('\n', "\r\n");
            }
            let message = match std::fs::write(&path, text) {
                Ok(()) => format!("Wrote {} rows to {}", entries.len(), path.display()),
                Err(error) => format!("Could not write {}: {}", path.display(), python_os_error(&error, &path)),
            };
            *result.lock().unwrap_or_else(|e| e.into_inner()) = Some(message);
            ctx.request_repaint_of(viewport);
        });
    }

    /// Draw the window. Called from the viewport's own frame.
    pub fn ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        if ctx.input(|i| i.viewport().close_requested()) {
            self.open = false;
            return;
        }
        self.finish_spd(&ctx);
        self.start_worker(&ctx);
        let minimized = ctx.input(|i| i.viewport().minimized) == Some(true);
        let was_paused = self.paused.swap(minimized, std::sync::atomic::Ordering::Relaxed);
        if was_paused && !minimized {
            if let Some(wake) = &self.wake {
                let _ = wake.send(());
            }
        }
        if let Some(message) = self.dump_result.lock().ok().and_then(|mut r| r.take()) {
            self.count = message;
        }
        let palette = self.palette;
        let style = PopoutStyle::new(&palette);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(palette.bg)).show(ui, |ui| {
            let full = ui.max_rect();
            self.header(ui, &style, full);
            let count_rect = Rect::from_min_size(
                pos2(full.left() + 8.0, full.top() + HEADER_PAD + HEADER_HEIGHT + 4.0),
                vec2(full.width() - 16.0, COUNT_HEIGHT),
            );
            ui.painter().text(count_rect.left_center() + vec2(0.0, HEADER_TEXT_NUDGE), egui::Align2::LEFT_CENTER, &self.count, style.font.clone(), palette.text);
            let body = Rect::from_min_max(
                pos2(full.left() + BODY_PAD, count_rect.bottom() + 2.0),
                pos2(full.right() - BODY_PAD, full.bottom() - 6.0),
            );
            ui.scope_builder(UiBuilder::new().max_rect(body), |ui| self.body(ui, &style));
        });
    }

    fn header(&mut self, ui: &mut Ui, style: &PopoutStyle, full: Rect) {
        let palette = self.palette;
        let top = full.top() + HEADER_PAD;
        let left = full.left() + HEADER_PAD;
        let right = full.right() - HEADER_PAD;
        let label_rect = Rect::from_min_size(pos2(left, top), vec2(SEARCH_LABEL_WIDTH, HEADER_HEIGHT));
        ui.painter().text(label_rect.left_center() + vec2(0.0, HEADER_TEXT_NUDGE), egui::Align2::LEFT_CENTER, "Search:", style.font.clone(), palette.text);

        let control_top = top + (HEADER_HEIGHT - CONTROL_HEIGHT) / 2.0;
        let dump_rect = Rect::from_min_max(pos2(right - DUMP_WIDTH, control_top), pos2(right, control_top + CONTROL_HEIGHT));
        let search_rect =
            Rect::from_min_max(pos2(label_rect.right(), control_top), pos2(dump_rect.left() - 6.0, control_top + CONTROL_HEIGHT));
        let edit = egui::TextEdit::singleline(&mut self.search)
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(7, 4)))
            .font(style.font.clone())
            .text_color(palette.text)
            .align(egui::Align2::LEFT_CENTER)
            .desired_width(search_rect.width());
        let response = ui.put(search_rect, edit);
        if !self.focused {
            self.focused = true;
            response.request_focus();
        }
        // Escape clears rather than closing: the window is meant to stay open
        // while you look several things up in a row.
        // A key Windows synthesises from text (VK_PACKET: an on-screen
        // keyboard, an input tool) reaches winit as an Escape that carries a
        // character; only a bare Escape clears.
        let escape = ui.input(|i| {
            i.key_pressed(egui::Key::Escape) && !i.events.iter().any(|e| matches!(e, egui::Event::Text(_)))
        });
        if (response.has_focus() || response.lost_focus()) && escape {
            self.search.clear();
            response.request_focus();
        }
        if response.changed() || self.search.trim().to_lowercase() != self.filter {
            self.filter_changed();
        }

        // Beside the search rather than under it: the window is a long list
        // and a control at the bottom would be scrolled away from.
        if self.pending_spd.is_some() {
            ui.painter().text(dump_rect.center(), egui::Align2::CENTER_CENTER, "SPD…", style.font.clone(), palette.text);
            return;
        }
        let dump = ui.interact(dump_rect, ui.scope_id().with("dump"), Sense::click());
        let fill = if dump.hovered() { palette.tab_unselected_hover } else { palette.bg };
        ui.painter().rect_filled(dump_rect, CornerRadius::ZERO, fill);
        ui.painter().text(dump_rect.center(), egui::Align2::CENTER_CENTER, "Dump", style.font.clone(), palette.text);
        if dump.clicked() {
            self.dump(ui.ctx());
        }
    }

    fn body(&mut self, ui: &mut Ui, style: &PopoutStyle) {
        let palette = self.palette;
        style.apply_scrollbar(ui);
        let values = self.values.lock().map(|v| v.clone()).unwrap_or_default();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            // The bar keeps its place when everything fits, so a filter
            // never moves the value columns sideways.
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .show(ui, |ui| {
            let width = ui.available_width();
            let mut line = 0usize;
            let mut group: Option<&Group> = None;
            for &index in &self.visible {
                let row = &self.rows[index];
                if group != Some(&row.group) {
                    group = Some(&row.group);
                    self.heading(ui, style, width, line, &row.group);
                    line += 1;
                }
                let entry = &self.entries[index];
                let (left, right) = values[index].clone().unwrap_or_default();
                draw_row(ui, style, &palette, width, line, entry, &left, &right);
                line += 1;
            }
        });
    }

    fn heading(&self, ui: &mut Ui, style: &PopoutStyle, width: f32, line: usize, group: &Group) {
        let palette = self.palette;
        let (tab, category) = group;
        let title = if category.is_empty() { tab } else { category };
        // No colour of its own: a heading is a row of the table and takes the
        // band its position calls for, which is what the Timings and Training
        // tabs do. Given one, the alternation would visibly restart at every
        // section.
        let (rect, _) = ui.allocate_exact_size(vec2(width, row_height()), Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::ZERO, band(&palette, line));
        let text = format!("{tab} — {title}").to_uppercase();
        let y = rect.center().y + HEADING_NUDGE;
        painter.text(pos2(rect.left() + 6.0, y), egui::Align2::LEFT_CENTER, text, style.bold.clone(), palette.value);
        // The channel names ride on the section heading rather than taking a
        // row of their own, which would break the band and cost a line per
        // section. Only where the section has a row to put under them.
        if self.paired_groups.contains(group) || self.spd_headers.contains_key(group) {
            let default = self.channel_labels.lock().unwrap_or_else(|e| e.into_inner());
            let (a, b) = self.spd_headers.get(group).map_or((&default.0, &default.1), |[a, b]| (a, b));
            let a_right = rect.right() - CHANNEL_WIDTH - 4.0;
            let b_right = rect.right() - 8.0;
            painter.text(pos2(a_right, y), egui::Align2::RIGHT_CENTER, a, style.bold.clone(), palette.text);
            painter.text(pos2(b_right, y), egui::Align2::RIGHT_CENTER, b, style.bold.clone(), palette.text);
        }
    }
}

fn wrapped(ui: &Ui, text: &str, font: &FontId, color: Color32, wrap: f32) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple(text.to_string(), font.clone(), color, wrap);
    job.halign = Align::RIGHT;
    // Wrapped lines sit as close as Tk set them.
    for section in &mut job.sections {
        section.format.line_height = Some(WRAPPED_LINE_HEIGHT);
    }
    ui.painter().layout_job(job)
}

#[allow(clippy::too_many_arguments)]
fn draw_row(ui: &mut Ui, style: &PopoutStyle, palette: &Palette, width: f32, line: usize, entry: &Entry, left: &str, right: &str) {
    let paired = entry.paired;
    let label = entry.label.as_str();
    // A single-channel row spans both channel columns rather than leaving
    // the second empty: the long values are all single-channel -- the
    // motherboard string, the ECS and preamble text -- and they need the
    // width the second column would otherwise hold open. A paired row's two
    // values each wrap inside their own column: left to grow, the two copies
    // of "Timer Stops at 2048th clocks" took the name's width between them
    // and cut "DQS Interval Timer RT" short.
    let font = &style.font;
    let (a, b, height) = if paired {
        let a = wrapped(ui, left, font, palette.value, PAIRED_VALUE_WRAP);
        let b = wrapped(ui, right, font, palette.value, PAIRED_VALUE_WRAP);
        let height = row_height().max(a.size().y.max(b.size().y).ceil());
        (a, Some(b), height)
    } else {
        let a = wrapped(ui, left, font, palette.value, VALUE_WRAP);
        let height = if a.rows.len() > 1 {
            row_height().max(a.size().y.ceil())
        } else {
            value_height(Some(a.size().x)).max(a.size().y.ceil())
        };
        (a, None, height)
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    if !entry.details.is_empty() {
        response.on_hover_text(&entry.details);
    }
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, band(palette, line));
    // The name keeps the top line, which keeps every row at the same pitch.
    painter.text(pos2(rect.left() + 6.0, rect.top() + row_height() / 2.0 + NAME_NUDGE), egui::Align2::LEFT_CENTER, label, font.clone(), palette.text);
    let place = |galley: Arc<egui::Galley>, right_edge: f32| {
        let y = VALUE_NUDGE
            + if paired { rect.top() + (row_height() - WRAPPED_LINE_HEIGHT) / 2.0 } else { rect.center().y - galley.size().y / 2.0 };
        painter.galley(pos2(right_edge, y), galley, palette.value);
    };
    match b {
        Some(b) => {
            place(a, rect.right() - CHANNEL_WIDTH - 4.0);
            place(b, rect.right() - 8.0);
        }
        None => place(a, rect.right() - 8.0),
    }
}

/// The builder for the Advanced viewport, placed at `position`.
pub fn viewport_builder(position: Option<(f32, f32)>) -> egui::ViewportBuilder {
    // Width fixed, height not: the list is long and worth resizing
    // vertically, while the columns are laid out against a known width.
    // Tk's resizable(False, True) kept the maximize button, which takes the
    // window to the screen's full height at its fixed width; so does this.
    let builder = egui::ViewportBuilder::default()
        .with_title("Advanced")
        .with_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT])
        .with_min_inner_size([WINDOW_WIDTH, 200.0])
        .with_max_inner_size([WINDOW_WIDTH, f32::INFINITY])
        .with_maximize_button(true)
        .with_resizable(true);
    popouts::finish_builder(builder, position)
}

impl Drop for AdvancedWindow {
    fn drop(&mut self) {
        // Dropping the sender stops the worker at its next wake.
        self.wake = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, value: &str) -> Entry {
        let value = value.to_string();
        Entry::new("Timings", "Primary", name, false, move || Ok(Reading::single(value.clone())))
    }

    fn spd_window(modules: Vec<rochviewer::memory::spd_profiles::SpdRecord>) -> AdvancedWindow {
        let mut window = AdvancedWindow::new(vec![entry("tCL", "15")], popouts::channel_labels("A1", "B1"), Palette::new(false));
        window.pending_spd = Some(popouts::SpdSource::with(modules, HashMap::new()));
        window.set_search("spd A2 part number");
        window.finish_spd(&egui::Context::default());
        window
    }

    #[test]
    fn all_four_spd_records_survive_search_and_dump_in_socket_order() {
        use rochviewer::memory::spd_profiles::{SpdRecord, SpdProfile};
        let modules = ["B2", "A1", "A2", "B1"].map(|slot| {
            let mut module = SpdRecord::default();
            module.set("verified_slot", slot);
            module.set("part_number", format!("kit-{slot}"));
            module.profiles.push(SpdProfile::from([("name", "JEDEC 2400".into()), ("cl", 15i64.into())]));
            module
        });
        let mut window = spd_window(modules.to_vec());
        assert_eq!(window.visible.len(), 1);
        let i = window.visible[0];
        assert_eq!(window.spd_headers[&window.rows[i].group], ["A2", "B2"]);
        assert_eq!(window.entries[i].reading().unwrap(), Reading::pair("kit-A2", "kit-B2"));
        window.set_search("SPD A2 kit-B2");
        assert!(window.visible.is_empty());
        assert!(window.wanted.lock().unwrap().is_empty());
        window.set_search("");
        assert_eq!(*window.wanted.lock().unwrap(), [0]);
        let dump = format_dump(&window.entries);
        assert!(dump.contains("kit-A1 | kit-B1") && dump.contains("kit-A2 | kit-B2"));
        assert_eq!(dump.matches("JEDEC 2400").count(), 4);
        assert!(!dump.contains("Profile 2"));
        assert_eq!(window.entries.len(), window.values.lock().unwrap().len());
    }

    #[test]
    fn unmatched_spd_is_not_placed_in_a_verified_socket() {
        use rochviewer::memory::spd_profiles::SpdRecord;
        let mut a = SpdRecord::default();
        a.set("verified_slot", "A2");
        a.set("part_number", "known");
        let mut other = SpdRecord::default();
        other.set("slot", "B2");
        other.set("address", 0x52i64);
        other.set("part_number", "unassigned");
        let mut window = spd_window(vec![other, a]);
        let i = window.visible[0];
        assert_eq!(window.entries[i].reading().unwrap(), Reading::Pair(Some("known".into()), None));
        window.set_search("spd 0x52 part number");
        assert_eq!(window.visible.len(), 1);
        let i = window.visible[0];
        assert_eq!(window.entries[i].reading().unwrap(), Reading::Pair(Some("unassigned".into()), None));
    }

    #[test]
    #[ignore = "needs readable Z270 SPD modules"]
    fn z270_live_advanced_includes_every_spd_record() {
        let backend = Arc::new(rochviewer::timings::load_active_backend());
        if backend.platform != rochviewer::platform_profiles::Platform::Z270Ddr4 { return }
        let source = popouts::SpdSource::default();
        let (done, wait) = mpsc::channel();
        source.load_async(backend, move || { let _ = done.send(()); });
        wait.recv_timeout(Duration::from_secs(45)).unwrap();
        let (modules, _) = source.snapshot();
        assert!(!modules.is_empty());
        let mut window = spd_window(modules.clone());
        let dump = format_dump(&window.entries);
        for module in &modules {
            let slot = module.text("verified_slot").unwrap();
            let part = module.text("part_number").unwrap();
            window.set_search(&format!("spd {slot} part number"));
            assert_eq!(window.visible.len(), 1);
            let i = window.visible[0];
            let labels = &window.spd_headers[&window.rows[i].group];
            let (left, right) = shown_text(window.entries[i].reading());
            assert_eq!(if labels[0] == slot { left } else { assert_eq!(labels[1], slot); right }, part);
            assert!(dump.contains(&part));
            println!("Advanced SPD {slot} {part} profiles {}", module.profiles.len());
            for byte in 0..8 {
                let Some(map) = module.text(&format!("dq_map_{byte}")) else { continue };
                println!("Live SPD wiring {slot} byte {byte} {map}");
                assert_eq!(module.text("spd_base_crc").as_deref(), Some("Valid"));
                assert!(dump.contains(&map));
                assert_eq!(map.split_whitespace().count(), 2);
                assert_eq!(map.chars().filter(char::is_ascii_digit).count(), 8);
            }
            for index in 0..module.profiles.len() {
                let name = module.profile_text(index, "name").unwrap();
                let primary = ["cl_cycles", "trcd_cycles", "trp_cycles", "tras_cycles"]
                    .map(|key| module.profile_text(index, key));
                assert!(dump.contains(&name));
                for text in primary.iter().flatten() { assert!(dump.contains(text)) }
                println!("SPD grade {slot} {name} {primary:?}");
                let common = ["common_cas", "common_primary", "common_running"]
                    .map(|key| module.profile_text(index, key));
                println!("SPD shared {slot} {name} CAS {:?} {common:?}", module.profile_text(index, "cas_options"));
                let secondary = ["common_activation", "common_write", "common_cas_delay", "common_refresh", "common_secondary"]
                    .map(|key| module.profile_text(index, key));
                let individual = ["trrd_s_nck", "trrd_l_nck", "tfaw_nck", "twr_nck", "twtr_s_nck", "twtr_l_nck",
                    "tccd_l_nck", "trc", "trfc1_nck", "trfc2_nck", "trfc4_nck"].map(|key| module.profile_text(index, key));
                println!("SPD minima {slot} {name} {individual:?} shared {secondary:?}");
                let exits = ["txs", "txs_fast", "txpr", "common_exit"].map(|key| module.profile_text(index, key));
                println!("SPD exit {slot} {name} {exits:?}");
                let comparisons = ["txs_cycles", "txsdll_cycles"].map(|key| module.profile_text(index, key));
                println!("SPD exit checks {slot} {name} {comparisons:?}");
                for text in comparisons.iter().flatten() { assert!(dump.contains(text)) }
                if module.profile_text(index, "trfc1_cycles").is_some() && exits[0].is_some() {
                    assert!(comparisons[0].is_some());
                }
                for text in exits.iter().flatten() { assert!(dump.contains(text)) }
                for text in secondary.iter().flatten() { assert!(dump.contains(text)) }
                if secondary[4].is_some() {
                    assert!(module.profile_text(index, "secondary_minima").is_some());
                }
                for text in common.iter().flatten() { assert!(dump.contains(text)) }
                if common[2].is_some() {
                    assert!(module.profile_text(index, "running_cas_check").is_some());
                }
                let recovery = ["twr_bl8_estimate", "twr_bc4_estimate"].map(|key| module.profile_text(index, key));
                for text in recovery.iter().flatten() { assert!(dump.contains(text)) }
                println!("SPD recovery {slot} {name} stored {:?} {recovery:?}", module.profile_text(index, "twr"));
            }
        }
    }

    fn haystack_matches(filter: &str, haystack: &str) -> bool {
        matches(filter, haystack)
    }

    // -- the dump (test_advanced_dump.py) --------------------------------

    #[test]
    fn the_separator_sits_where_the_reference_dump_puts_it() {
        let text = format_dump(&[entry("tCL", "38"), entry("MOBO", "Micro-Star International Co., Ltd.")]);
        for line in text.lines() {
            assert_eq!(line.find(" : "), Some(DUMP_SEPARATOR_COLUMN), "{line}");
        }
    }

    #[test]
    fn a_long_name_pushes_its_own_separator() {
        // Truncating would lose which register a row is, which is the one
        // thing a dump has to keep.
        let name = "RXDQSCOMP_RXCODE_dllcomp_cmn_picoderxdqsnref";
        let text = format_dump(&[entry(name, "0")]);
        let line = text.lines().next().unwrap();
        assert!(line.contains(name));
        assert!(line.find(" : ").unwrap() > DUMP_SEPARATOR_COLUMN);
    }

    #[test]
    fn both_channels_are_written() {
        let row = Entry::new("Timings", "Primary", "tRCD", true, || Ok(Reading::pair("50", "50")));
        let text = format_dump(&[row]);
        assert!(text.lines().next().unwrap().ends_with("50 | 50"), "{text}");
    }

    #[test]
    fn a_row_that_cannot_be_read_is_kept_as_na() {
        // Dropping it would make the dump quietly incomplete, and a reader
        // comparing two dumps would see a row appear and disappear rather
        // than a value they could not read.
        let text = format_dump(&[
            Entry::new("Misc", "Features", "Broken", false, || Err("no driver".into())),
            Entry::new("Misc", "Features", "Panics", false, || panic!("no driver")),
            Entry::new("Timings", "Primary", "Blank", false, || Ok(Reading::Single(None))),
            entry("Empty", ""),
            Entry::new("Timings", "Primary", "Half", true, || Ok(Reading::Pair(Some("1".into()), None))),
        ]);
        for name in ["Broken", "Panics", "Blank", "Empty"] {
            assert!(text.contains(&format!("  {name:<36} : N/A\n")), "{name}: {text}");
        }
        assert!(text.contains(": 1 | N/A\n"));
    }

    #[test]
    fn every_row_is_written_once() {
        let rows: Vec<Entry> = (0..40).map(|i| entry(&format!("t{i}"), &i.to_string())).collect();
        assert_eq!(format_dump(&rows).lines().count(), 40);
    }

    #[test]
    fn the_text_ends_with_a_newline() {
        assert!(format_dump(&[entry("tCL", "38")]).ends_with('\n'));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_failed_write_says_what_happened_and_where() {
        let path = std::path::Path::new("/home/someone/RochViewer.txt");
        let denied = std::io::Error::from_raw_os_error(13);
        assert_eq!(python_os_error(&denied, path), "[Errno 13] Permission denied: '/home/someone/RochViewer.txt'");
        let missing = std::io::Error::from_raw_os_error(2);
        assert_eq!(python_os_error(&missing, path), "[Errno 2] No such file or directory: '/home/someone/RochViewer.txt'");
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_write_is_reported_in_the_pythons_words() {
        let path = std::path::Path::new(r"C:\Users\arrow\Desktop\RochViewer.txt");
        let denied = std::io::Error::from_raw_os_error(5);
        assert_eq!(python_os_error(&denied, path), r"[Errno 13] Permission denied: 'C:\\Users\\arrow\\Desktop\\RochViewer.txt'");
        let missing = std::io::Error::from_raw_os_error(3);
        assert_eq!(python_os_error(&missing, path), r"[Errno 2] No such file or directory: 'C:\\Users\\arrow\\Desktop\\RochViewer.txt'");
        let quoted = std::path::Path::new(r"C:\Bob's\RochViewer.txt");
        assert_eq!(python_os_error(&denied, quoted), r#"[Errno 13] Permission denied: "C:\\Bob's\\RochViewer.txt""#);
    }

    #[test]
    fn the_file_is_named_for_the_app() {
        assert_eq!(DUMP_NAME, "RochViewer.txt");
    }

    // -- labels (test_advanced_window.py LabelTest) -----------------------

    #[test]
    fn the_dump_keeps_the_rows_own_name() {
        let row = Entry::new("System Info", "Clocks", "QCLK Ratio", false, || Ok(Reading::single("100.00 MHz")))
            .with_label("QCLK Reference");
        let text = format_dump(&[row]);
        assert!(text.contains("QCLK Ratio"));
        assert!(!text.contains("QCLK Reference"));
    }

    // -- search (test_advanced_window.py SearchTest) ----------------------

    #[test]
    fn an_empty_search_matches_everything() {
        assert!(haystack_matches("", "timings primary tcl"));
    }

    #[test]
    fn a_word_matches_anywhere_in_the_row() {
        assert!(haystack_matches("tcl", "timings primary tcl"));
        assert!(haystack_matches("primary", "timings primary tcl"));
        assert!(haystack_matches("timings", "timings primary tcl"));
    }

    #[test]
    fn every_word_must_match() {
        // Two words narrow rather than widen, which is what makes searching
        // "skew vref" useful when both tabs carry a VREF block.
        assert!(haystack_matches("skew vref", "skew vref dq vrefup"));
        assert!(!haystack_matches("skew vref", "misc features row hammer"));
        assert!(!haystack_matches("skew vref", "timings primary tcl"));
    }

    #[test]
    fn the_tab_name_is_searchable() {
        assert!(haystack_matches("imc", "imc power down idle length"));
    }

    #[test]
    fn matching_ignores_case() {
        assert!(haystack_matches("vref", "skew vref ca vref"));
        assert!(haystack_matches("CA", &"skew vref ca vref".to_lowercase()));
    }

    #[test]
    fn the_window_filters_and_counts() {
        let rows = vec![
            entry("tCL", "38"),
            Entry::new("Training", "Skew VREF", "DQ VrefUp", false, || Ok(Reading::single("1"))).with_label("DQ Vref Up"),
            entry("tRCD", "50"),
        ];
        let mut window = AdvancedWindow::new(rows, popouts::channel_labels("A1", "B1"), Palette::new(false));
        assert_eq!(window.count(), "3 rows");
        window.set_search("  SKEW vref ");
        assert_eq!(window.visible(), &[1]);
        assert_eq!(window.count(), "1 of 3 rows");
        // The label a tab shows is searchable as well as the row's name.
        window.set_search("vref up");
        assert_eq!(window.visible(), &[1]);
        window.set_search("");
        assert_eq!(window.visible(), &[0, 1, 2]);
    }

    // -- value height (test_advanced_window.py ValueHeightTest) -----------

    #[test]
    fn a_value_inside_the_column_stays_one_line() {
        // The board model at its real rendered width. This is the case that
        // regressed: it fits, and used to be given two lines anyway.
        assert_eq!(value_height(Some(224.0)), ROW_HEIGHT);
        assert_eq!(value_height(Some(VALUE_WRAP)), ROW_HEIGHT);
    }

    #[test]
    fn a_value_wider_than_the_column_gets_a_second_line() {
        // The OS string, which genuinely wraps.
        assert_eq!(value_height(Some(427.0)), ROW_HEIGHT * 2.0);
        assert_eq!(value_height(Some(VALUE_WRAP + 1.0)), ROW_HEIGHT * 2.0);
    }

    #[test]
    fn no_font_means_the_default_height() {
        assert_eq!(value_height(None), ROW_HEIGHT);
    }

    // -- what a row shows --------------------------------------------------

    #[test]
    fn a_reading_fills_its_columns() {
        assert_eq!(shown_text(Ok(Reading::pair("40", "38"))), ("40".into(), "38".into()));
        assert_eq!(shown_text(Ok(Reading::Pair(None, Some("x".into())))), (String::new(), "x".into()));
        assert_eq!(shown_text(Ok(Reading::single("8000 MT/s"))), ("8000 MT/s".into(), String::new()));
        assert_eq!(shown_text(Ok(Reading::Single(None))), (String::new(), String::new()));
        assert_eq!(shown_text(Err("boom".into())), ("N/A".into(), String::new()));
    }

    #[test]
    fn the_band_alternates_from_the_top_of_the_list() {
        let mut palette = Palette::new(false);
        palette.band = Color32::RED;
        assert_eq!(band(&palette, 0), palette.bg);
        assert_eq!(band(&palette, 1), Color32::RED);
        assert_eq!(band(&palette, 2), palette.bg);
    }

    #[test]
    fn dropping_the_window_stops_its_reader() {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reads.clone();
        let row = Entry::new("Timings", "Primary", "tCL", false, move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Reading::single("38"))
        });
        let mut window = AdvancedWindow::new(vec![row], popouts::channel_labels("A1", "B1"), Palette::new(false));
        window.refresh = Duration::from_millis(5);
        window.start_worker(&egui::Context::default());
        std::thread::sleep(Duration::from_millis(60));
        assert!(reads.load(std::sync::atomic::Ordering::SeqCst) > 1);
        drop(window);
        std::thread::sleep(Duration::from_millis(30));
        let after = reads.load(std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), after);
    }
}
