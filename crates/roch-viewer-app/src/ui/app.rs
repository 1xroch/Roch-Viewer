//! The main window: its own title bar, the tab strip with the Telemetry and
//! Advanced tools, the driver notice, the active tab and the footer.
//!
//! The window draws its own top strip rather than wearing the Windows one,
//! so the chrome follows the app's own light/dark colours instead of sitting
//! in a band that ignores them. There is no maximize control: the layout is
//! fitted to its content and a maximized window only adds empty space.
//!
//! Everything is placed on the pixel grid the Tk window used -- its frames,
//! paddings and insets are spelled out in [`Chrome`] -- so a tab starts,
//! and its selector and footer sit, where they always did.

use std::collections::BTreeMap;
use std::sync::Arc;

use eframe::egui::{self, Color32, Id, Rect, Sense, Stroke, TextureHandle, Ui, Vec2, pos2, vec2};

use rochviewer::hardware;
use rochviewer::memory::dimm_inventory::{read_modules, read_modules_with_spd_ic};
use rochviewer::platform_profiles::Platform;
use rochviewer::row::Channel;
use rochviewer::timings::{Backend, load_active_backend};
use rochviewer::version::{APP_NAME, VERSION};

use super::admin;
use super::asset_path;
use super::draw::{self, Edge};
use super::fixture;
use super::layout::channel_slot_labels;
use super::popouts::{Popouts, Shared};
use super::reader::Reader;
use super::selector::{self, ModuleChoices, SELECTOR_HEIGHT};
use super::settings::Settings;
use super::spd_tab::{self, SpdTab};
use super::summary::{self, SummaryPlan};
use super::tabs::{self, TabContext};
use super::theme::{self, Palette};
use super::prefs::Prefs;
use super::timing;
use super::window_tools;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub const TITLE_BAR_HEIGHT: f32 = 30.0;
pub const TITLE_BUTTON_WIDTH: f32 = 44.0;
pub const TITLE_THEME_WIDTH: f32 = 36.0;
pub const LOGO_SIZE: u32 = 24;
/// The Settings button: everything about the look, the theme included.
#[allow(dead_code)]
pub const SETTINGS_ICON: &str = "\u{2699}";
#[allow(dead_code)]
pub const SCREENSHOT_ICON: &str = "\u{1F4F7}";

/// The compact window has room for the tab list and the two utility buttons
/// on one line, so the tools sit on the tab strip's own baseline.
pub const TOOL_BUTTON_HEIGHT: f32 = 24.0;
pub const TOOL_BUTTON_WIDTH: f32 = 60.0;
pub const TOOL_BUTTON_GAP: f32 = 4.0;

pub const TWITTER_URL: &str = "https://x.com/1xroch";
#[allow(dead_code)]
pub const TWITTER_HANDLE: &str = "@1xroch";
pub const TWITTER_LABEL: &str = "X";
pub const YOUTUBE_URL: &str = "https://www.youtube.com/@MateoPcTech";
pub const YOUTUBE_LABEL: &str = "YouTube";
pub const DISCORD_URL: &str = "https://discord.gg/KfzExpKQHB";
pub const DISCORD_LABEL: &str = "Discord";
pub const FOOTER_HEIGHT: f32 = 24.0;
pub const GRIP_SIZE: f32 = 14.0;

/// Shown only when the driver is missing, which is the state every new user
/// starts in: it is not distributed with this project, so the first run has
/// no way to read a register.
///
/// Without this the window comes up looking healthy -- the CPU, the board,
/// the BIOS and the module identity all arrive over WMI and need no driver
/// at all -- while every register row reads N/A. There is nothing on screen
/// to say why, so the honest conclusions available to a user are "my
/// hardware is not supported" or "this is broken", and neither is true.
pub const DRIVER_NOTICE_HEIGHT: f32 = 34.0;

pub const MIN_WINDOW_WIDTH: f32 = super::prefs::TAB_WIDTH_RANGE.0;
/// Lowered from 650 so users can size any tab down in Settings while every
/// built-in preset stays well above it.
pub const MIN_WINDOW_HEIGHT: f32 = super::prefs::TAB_HEIGHT_RANGE.0;

/// Tabs drawn without a scrollbar, because the window is sized to fit them
/// whole. Anything taller than the window would be cut off unseen here
/// rather than reachable, so a tab only belongs on this list while its
/// content clears the viewport. Every main tab fits at its requested height,
/// including the tall Training table, so none gives up width to a scrollbar
/// gutter at its standard size. Z270 detail tabs scroll if they overflow.
#[allow(dead_code)]
pub const UNSCROLLED_TABS: &[&str] = &["Summary", "System Info", "SPD", "Timings", "Training", "IMC", "RTL", "Voltages"];

/// The tabs that carry the module selector at their foot.
pub const MODULE_SELECTOR_TABS: &[&str] = &["Summary", "Timings", "Training"];

/// Each page gets enough room for its own column count and row density.
/// Training is the one wider page: on DDR5 its right column carries the
/// mode-register rows, worded as the reference tools word them ("Package
/// Output Driver Test Mode", "Timer Stops at 2048th clocks"), and at 750
/// that column ran 260px past the window's edge.
///
/// System Info is 780 wide on every platform: its two halves came to the
/// whole of a 750px window with nothing to spare, so its right-hand values
/// ran against the border on a display whose font renders a little wider.
pub const TAB_WINDOW_SIZES: &[(&str, (f32, f32))] = &[
    // Compact width and height for the three bordered Summary columns.
    ("Summary", (640.0, 670.0)),
    ("System Info", (780.0, 910.0)),
    ("SPD", (750.0, 750.0)),
    ("Timings", (750.0, 750.0)),
    ("Training", (640.0, 800.0)),
    ("IMC", (750.0, 1100.0)),
    ("RTL", (600.0, 654.0)),
    ("Voltages", (600.0, 654.0)),
];

/// LGA1700 DDR5, where the per-channel controller registers, MR2-MR4 and
/// Add/Dec tCWL joined Training: 43 lines to each of three columns, with
/// Refresh's names widening the middle one. Held under 960px tall, what a
/// 1080p screen leaves once window_size_for_tab takes its 120 off -- at 1000
/// the last row was cut off there, with no scrollbar to reach it. IMC gave
/// up the same rows, and shares one size with the other pages that are not
/// wide tables. Training's three column panels need 954px since the
/// capability rows left it; 975 is the size chosen for them.
pub const LGA1700_DDR5_TAB_WINDOW_SIZES: &[(&str, (f32, f32))] = &[
    ("Summary", (640.0, 690.0)),
    ("System Info", (775.0, 910.0)),
    ("SPD", (700.0, 816.0)),
    ("Timings", (700.0, 750.0)),
    ("Training", (800.0, 950.0)),
    ("IMC", (700.0, 750.0)),
    ("RTL", (600.0, 750.0)),
    ("Voltages", (600.0, 750.0)),
];

const Z270_TAB_WINDOW_SIZES: &[(&str, (f32, f32))] = &[
    ("SPD", (780.0, 1850.0)),
    ("RTL", (815.0, 654.0)),
];

/// X299: four channels share each value, so no page is long. Summary has room for its
/// widest terminations: growing to fit them just after opening could leave the window
/// white on the bench's Radeon driver.
const X299_TAB_WINDOW_SIZES: &[(&str, (f32, f32))] = &[
    ("Summary", (690.0, 660.0)),
    // Its processor and board names with a Radeon's identity need 788 on Linux.
    ("System Info", (795.0, 910.0)),
    ("Timings", (750.0, 650.0)),
    ("IMC", (750.0, 650.0)),
    ("Voltages", (600.0, 650.0)),
];

/// LGA1851, measured on the Z890 bench: the pages whose base size does not
/// hold their content there.
///
/// Arrow Lake's Training tab carries the widest mode-register wording of any
/// platform ("Package Output Driver Test Mode", "Timer Stops at 2048th
/// clocks") in a third column that also runs the longest, and the base 1010
/// x 800 cut both -- the column's values were clipped against the frame and
/// its last rows fell past the bottom edge, with no scrollbar to reach
/// either. Its three panels need 1023px across and 673 of content, so the
/// window needs 1051 x 826.
///
/// IMC is the other way round: it asked for 1100px of height for 518px of
/// content, which on a 1080p screen opened a window capped at 960 and left
/// 400px of empty panel under both columns. 529 x 637 is what it needs; the
/// width stays at the base 750 so the window does not jump narrower than the
/// pages either side of it.
///
/// Summary needs 787px of height for its three bordered blocks, 12 more than
/// the 775 it had, which cut the foot of the panels on this platform alone.
///
/// SPD draws the DDR5 page here as on the other DDR5 platforms, 699px of
/// content: their 816 of height, at the base width.
pub const LGA1851_TAB_WINDOW_SIZES: &[(&str, (f32, f32))] = &[
    ("Summary", (640.0, 725.0)),
    ("SPD", (750.0, 816.0)),
    ("Training", (860.0, 840.0)),
    ("IMC", (750.0, 660.0)),
    ("Voltages", (680.0, 654.0)),
];

/// Each AM5 page at the least size that holds it, measured on the X870
/// bench.
pub const AM5_TAB_WINDOW_SIZES: &[(&str, (f32, f32))] = &[
    // The strip has a fourth row Intel's does not (Power Down, Refresh
    // Mode); 690 tall holds it cleanly at Summary's compact row pitch.
    ("Summary", (640.0, 690.0)),
    // Two halves: the OS edition on the left and the graphics names on the
    // right. With an RTX 5070 Ti's names in the graphics rows (they were
    // dashes until NVIDIA was read here) they need 795px across, which 830
    // holds; a longer card name widens the window further (fit_detail). The
    // power limits in the right column make the content 630px tall; 747 is
    // the least.
    ("System Info", (830.0, 940.0)),
    // The DDR5 page, with organization, PMIC, SPD hub and raw card, and
    // tCCD_L_WR, tWTR_L and tWTR_S in the profile table: 699px of content.
    // 700 wide like the Summary. LGA1700 DDR5 draws the same page and takes
    // the same height.
    ("SPD", (700.0, 816.0)),
    // PHY closes the middle column, so the tallest column is the first at
    // 22 rows, and 650 -- the window minimum -- holds it with rows to spare.
    // 750 wide: the three equal columns need 718px, which a 700 window cuts
    // off.
    ("Timings", (750.0, 650.0)),
    // With the preambles worded briefly and FGR off the tab, Training's
    // columns need ~465px across and fit the 650 height with rows spare; 640
    // wide matches Summary.
    ("Training", (640.0, 650.0)),
    // Compact width matching RTL/Voltages on Intel: the columns need ~465px.
    ("Voltages", (600.0, 650.0)),
];

/// Every tab's size on `platform`: the base table with the platform's own
/// sizes laid over it.
pub fn tab_window_sizes(platform: Platform) -> Vec<(&'static str, (f32, f32))> {
    let overlay: &[(&str, (f32, f32))] = match platform {
        Platform::Z270Ddr4 => Z270_TAB_WINDOW_SIZES,
        Platform::X299Ddr4 => X299_TAB_WINDOW_SIZES,
        Platform::Lga1700Ddr5 => LGA1700_DDR5_TAB_WINDOW_SIZES,
        Platform::Lga1851 => LGA1851_TAB_WINDOW_SIZES,
        Platform::Am5 => AM5_TAB_WINDOW_SIZES,
        _ => &[],
    };
    TAB_WINDOW_SIZES
        .iter()
        .map(|(tab, size)| (*tab, overlay.iter().find(|(t, _)| t == tab).map_or(*size, |(_, s)| *s)))
        .collect()
}

/// The requested size of one main tab on `platform`, capped to what the
/// screen leaves. An unknown tab takes the Summary's size.
/// Where the driver notice breaks its line: the Python label's wraplength,
/// the Summary's width less 40 whatever tab is showing -- so the wide tabs
/// break it where the Summary does, rather than running it out to one line.
pub fn notice_wrap_width(platform: Platform) -> f32 {
    window_size_for_tab(platform, "Summary", None).0 - 40.0
}

/// What a window `preset` wide lacks to be `needed` wide, with 2px to spare
/// as the Summary's fit keeps; nothing when it already has the room.
pub fn detail_extra_for(preset: f32, needed: f32) -> f32 {
    let lack = needed - preset;
    if lack > 0.5 { lack + 2.0 } else { 0.0 }
}

pub fn window_size_for_tab(platform: Platform, tab: &str, screen_height: Option<f32>) -> (f32, f32) {
    let sizes = tab_window_sizes(platform);
    let summary = sizes.iter().find(|(t, _)| *t == "Summary").map(|(_, s)| *s).unwrap_or((640.0, 670.0));
    let (width, mut height) = sizes.iter().find(|(t, _)| *t == tab).map_or(summary, |(_, s)| *s);
    if let Some(screen) = screen_height {
        height = height.min(MIN_WINDOW_HEIGHT.max(screen - 120.0));
    }
    (width.max(MIN_WINDOW_WIDTH), height.max(MIN_WINDOW_HEIGHT))
}

/// The window size to apply for `tab`: the user's explicit per-tab size when
/// configured, otherwise the platform preset. Clamped to valid bounds and (when
/// known) the active monitor.
pub fn resolved_tab_size(platform: Platform, tab: &str, custom: Option<(f32, f32)>, screen: Option<Vec2>) -> (f32, f32) {
    if let Some((w, h)) = custom {
        let mut w = w.round().clamp(super::prefs::TAB_WIDTH_RANGE.0, super::prefs::TAB_WIDTH_RANGE.1);
        let mut h = h.round().clamp(super::prefs::TAB_HEIGHT_RANGE.0, super::prefs::TAB_HEIGHT_RANGE.1);
        if let Some(screen) = screen {
            w = w.min(screen.x.max(MIN_WINDOW_WIDTH));
            h = h.min(screen.y.max(MIN_WINDOW_HEIGHT));
        }
        return (w, h);
    }
    window_size_for_tab(platform, tab, screen.map(|s| s.y))
}

/// Where the window opens: centred across, and down from the middle by the
/// tallest tab's height, so shorter tabs then grow downward from the same
/// title-bar position when selected.
pub fn startup_position(platform: Platform, screen: Vec2) -> egui::Pos2 {
    let (width, _) = window_size_for_tab(platform, "Summary", Some(screen.y));
    let tallest = tab_window_sizes(platform)
        .iter()
        .map(|(tab, _)| window_size_for_tab(platform, tab, Some(screen.y)).1)
        .fold(0.0, f32::max);
    pos2(((screen.x - width) / 2.0).max(0.0).floor(), ((screen.y - tallest) / 2.0).max(0.0).floor())
}

/// The notice for a register-access problem, or `None` when there is not one.
/// The reason already says what to do about it here.
#[cfg(not(windows))]
pub fn driver_notice_text(problem: Option<&str>, _missing: bool) -> Option<String> {
    let problem = problem.filter(|p| !p.is_empty())?;
    Some(format!("{problem} The readings below come from the memory controller and are unavailable without it."))
}

/// Why the board's sensors are missing while a kernel driver has the Super I/O,
/// or `None` when it does not, or when the rows are that driver's own readings.
#[cfg(not(windows))]
fn kernel_driver_notice(rows: &[rochviewer::row::Row]) -> Option<String> {
    if rows.iter().any(|row| row.extra_bool("kernel_reading")) {
        return None;
    }
    hardware::lowlevel_io::superio_owned_by_kernel().map(|driver| {
        format!(
            "The kernel's {driver} driver is using the Super I/O, so the board's sensors are not read: sharing it could wedge the chip."
        )
    })
}

/// The notice for a driver problem, or `None` when there is not one.
/// Separate from the widget so it can be checked without a display.
#[cfg(windows)]
pub fn driver_notice_text(problem: Option<&str>, missing: bool) -> Option<String> {
    let problem = problem.filter(|p| !p.is_empty())?;
    // The message opens with the sentence that matters and follows it with
    // the directories searched -- more than one line can hold. It is split
    // on ". " rather than "." because the first sentence ends in a filename
    // that has a dot of its own, and splitting there left the notice reading
    // "inpoutx64".
    let headline = problem.split(". ").next().unwrap_or("").trim().trim_end_matches('.');
    let advice = if missing {
        "Put it beside this program and restart."
    } else {
        "Restart as administrator, or check it is the 64-bit build."
    };
    Some(format!(
        "{headline} — the readings below come from the memory controller and \
         are unavailable without it. {advice}"
    ))
}

/// The Tk window's frames as rects: the title bar, the main frame inside the
/// root's padding, the footer packed to its foot, the notice, the tab view
/// and the tab page inside the tab view's rounded inset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chrome {
    pub title_bar: Rect,
    pub footer: Rect,
    pub notice: Option<Rect>,
    pub tabview: Rect,
    pub page: Rect,
}

impl Chrome {
    pub fn new(window: Rect, notice: bool) -> Self {
        let title_bar = Rect::from_min_size(window.min, vec2(window.width(), TITLE_BAR_HEIGHT));
        // The main frame: 2px in from the sides, 2 below the title bar and 4
        // above the window's foot.
        let main = Rect::from_min_max(pos2(window.left() + 2.0, title_bar.bottom() + 2.0), pos2(window.right() - 2.0, window.bottom() - 4.0));
        // Packed first, so it claims the bottom of the frame and the tabs
        // take what is left.
        let footer =
            Rect::from_min_max(pos2(main.left() + 4.0, main.bottom() - 1.0 - FOOTER_HEIGHT), pos2(main.right() - 4.0, main.bottom() - 1.0));
        let notice = notice.then(|| {
            Rect::from_min_size(pos2(main.left() + 4.0, main.top() + 4.0), vec2(main.width() - 8.0, DRIVER_NOTICE_HEIGHT))
        });
        let top = notice.map_or(main.top(), |n| n.bottom());
        let tabview = Rect::from_min_max(pos2(main.left() + 2.0, top + 2.0), pos2(main.right() - 2.0, footer.top() - 2.0));
        let page = Rect::from_min_max(pos2(tabview.left() + 8.0, tabview.top() + 44.0), pos2(tabview.right() - 8.0, tabview.bottom() - 8.0));
        Chrome { title_bar, footer, notice, tabview, page }
    }

    /// The module selector at the foot of a tab page, border included.
    pub fn selector(&self) -> Rect {
        Rect::from_min_max(pos2(self.page.left(), self.page.bottom() - 1.0 - SELECTOR_HEIGHT - 2.0), pos2(self.page.right(), self.page.bottom() - 1.0))
    }

    /// Where a tab's own content goes: the page less the selector below it
    /// and the 2px (Summary: 0px) margin the content frame keeps.
    pub fn content(&self, tab: &str) -> Rect {
        let bottom = if MODULE_SELECTOR_TABS.contains(&tab) { self.selector().top() - 3.0 } else { self.page.bottom() };
        // Summary is sized close to its content, so the 1px margin above and
        // below is left off rather than spent.
        let pady = if tab == "Summary" { 0.0 } else { 1.0 };
        Rect::from_min_max(pos2(self.page.left() + 2.0, self.page.top() + pady), pos2(self.page.right() - 2.0, bottom - pady))
    }
}

pub struct TimingApp {
    backend: Arc<Backend>,
    reader: Reader,
    tab_names: Vec<String>,
    current: usize,
    settings: Settings,
    palette: Palette,
    logo: Option<TextureHandle>,
    driver_notice: Option<String>,
    sized_for: Option<usize>,
    /// The pass a new scale was last set in. egui takes it up from the next one,
    /// and would convert a size given before then with the scale it replaces.
    rescaled_in: Option<u64>,
    positioned: bool,
    popouts: Popouts,
    started: bool,
    pending: Vec<Action>,
    /// The module selection every module-aware tab shows.
    selected: Option<Channel>,
    /// The choice picked, as its text: what every selector shows.
    selected_choice: Option<String>,
    choices: ModuleChoices,
    channel_labels: BTreeMap<String, String>,
    summary: SummaryPlan,
    spd: SpdTab,
    first_frame_drawn: bool,
    /// The module inventory being read; taken on the frame it finishes.
    inventory: Option<std::thread::JoinHandle<(ModuleChoices, BTreeMap<String, String>)>>,
    switched_at: Option<std::time::Instant>,
    /// What the Settings window edits; it bumps the revision on each change.
    prefs: Arc<Mutex<Prefs>>,
    prefs_revision: Arc<AtomicU64>,
    /// The preferences and revision the window was last drawn with.
    applied: Prefs,
    applied_revision: u64,
    applied_dark: bool,
    /// The main window's native handle, once found.
    #[cfg(windows)]
    main_hwnd: Option<isize>,
    /// Frames drawn since the window opened, until its compositor has decided
    /// that it floats. See `window_tools::floating`.
    #[cfg(not(windows))]
    frames_shown: u32,
    /// Where the main window opens, in screen pixels, once it exists.
    #[cfg(windows)]
    restore_main: Option<(i32, i32)>,
    /// A debug build's remaining remote-control steps, and when the next is due.
    demo: (Vec<String>, std::time::Instant),
    /// When the preferences next need writing out.
    save_due: Option<std::time::Instant>,
    saved: serde_json::Value,
    /// The Summary layout the plan was built from; none is the built-in one.
    summary_layout: Option<super::summary_layout::SummaryLayout>,
    /// Make the window big enough for a hand-made Summary on its next frame.
    fit_summary: bool,
    /// What the Summary needs beyond its preset size.
    summary_extra: Vec2,
    /// What each other tab needs across beyond its preset width; see
    /// `fit_detail`.
    detail_extra: BTreeMap<String, f32>,
    /// True while the main window is minimized (pauses live reader).
    minimized: bool,
    /// True once one-time startup pages have been trimmed from the working set.
    startup_trimmed: bool,
    /// When the main window finished creating (used to delay working-set trim so
    /// the user's first tab click never hits hard page faults).
    started_at: std::time::Instant,
    #[cfg(windows)]
    applied_opacity: Option<u8>,
    #[cfg(windows)]
    last_outer_rect: Option<Rect>,
    #[cfg(windows)]
    last_pos_check: Option<std::time::Instant>,
}

/// What a click asked for, carried out after the frame's layout so the
/// windows can borrow the whole app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Advanced,
    Telemetry,
    Screenshot,
    OpenScreenshotFolder,
    Settings,
}

/// The tabs the window offers for these rows.
pub fn tab_names_for(rows: &[rochviewer::row::Row]) -> Vec<String> {
    let mut tab_names = rochviewer::display_values::select_tab_names(rows);
    // SPD is a hardware-inventory page rather than a timing-profile row, so
    // it has no synthetic entry in the table. Keep it beside System Info,
    // where the physical module selector and profile table belong.
    if !tab_names.iter().any(|t| t == "SPD") {
        let at = tab_names.iter().position(|t| t == "System Info").map_or(1, |i| i + 1);
        tab_names.insert(at.min(tab_names.len()), "SPD".into());
    }
    tab_names
}

/// The Summary to draw: the hand-made layout saved for this platform, or
/// the built-in one.
pub fn summary_plan_for(backend: &Backend, prefs: &Prefs) -> SummaryPlan {
    match prefs.summary_layouts.get(backend.platform.id()) {
        Some(layout) => layout.to_plan(&backend.rows),
        None => summary::summary_plan(&backend.rows, backend.platform),
    }
}

/// The rows on `tab` that are re-taken each time it is opened: those that
/// carry a `refresh`.
pub fn reread_rows(rows: &[rochviewer::row::Row], tab: &str) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| row.tab == tab && row.refresh.is_some() && !row.extra_bool("diagnostic"))
        .map(|(i, _)| i)
        .collect()
}

/// Background work started before `eframe::run_native` creates the Win32/OpenGL window so
/// font loading, backend construction, initial row reads and module inventory overlap with GL init.
pub(crate) struct PreBoot {
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    fonts_thread: Option<std::thread::JoinHandle<()>>,
    backend_thread: Option<std::thread::JoinHandle<(Arc<Backend>, SummaryPlan, Reader, Option<String>)>>,
    inventory: Option<std::thread::JoinHandle<(ModuleChoices, BTreeMap<String, String>)>>,
}

impl PreBoot {
    pub(crate) fn start(prefs: &Prefs) -> Self {
        let repaint_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
        let font_family = prefs.font_family.clone();
        let fonts_thread = std::thread::Builder::new()
            .name("font-prewarm".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let _ = theme::build_fonts(&font_family);
            })
            .ok();

        let prefs_for_backend = prefs.clone();
        let repaint_reader = repaint_ctx.clone();
        let backend_thread = std::thread::Builder::new()
            .name("backend-preboot".into())
            .spawn(move || {
                let backend = Arc::new(timing::span("build the table", || {
                    fixture::backend_from_env().unwrap_or_else(load_active_backend)
                }));
                let summary = timing::span("summary plan", || summary_plan_for(&backend, &prefs_for_backend));
                let reader = Reader::start(backend.clone(), summary.row_indices(), move || {
                    if let Ok(guard) = repaint_reader.lock()
                        && let Some(ctx) = guard.as_ref()
                    {
                        ctx.request_repaint_after(std::time::Duration::from_millis(1));
                    }
                });
                let driver_notice = driver_notice_text(
                    hardware::driver_error().as_deref(),
                    hardware::driver_path::find_driver().is_none(),
                );
                #[cfg(not(windows))]
                let driver_notice = driver_notice
                    .or_else(|| kernel_driver_notice(&backend.rows))
                    .or_else(|| hardware::closed_memory_notice(backend.platform));
                (backend, summary, reader, driver_notice)
            })
            .ok();

        let repaint_inv = repaint_ctx.clone();
        let inventory = std::thread::Builder::new()
            .name("module inventory".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let started = std::time::Instant::now();
                let found = (
                    ModuleChoices::from_modules(&read_modules_with_spd_ic(false)),
                    channel_slot_labels(&read_modules(false)),
                );
                timing::took("module inventory", started);
                if let Ok(guard) = repaint_inv.lock()
                    && let Some(ctx) = guard.as_ref()
                {
                    ctx.request_repaint();
                }
                found
            })
            .ok();

        Self { repaint_ctx, fonts_thread, backend_thread, inventory }
    }
}

impl TimingApp {
    pub(crate) fn new(cc: &eframe::CreationContext<'_>, settings: Settings, mut preboot: PreBoot) -> Self {
        timing::mark("window created");
        let prefs = Prefs::from_settings(settings.map());
        theme::set_look(theme::Look::from_prefs(&prefs));
        if let Some(handle) = preboot.fonts_thread.take() {
            let _ = handle.join();
        }
        timing::span("install fonts", || theme::install_fonts(&cc.egui_ctx, &prefs.font_family));
        let system_dark = theme::system_is_dark(&cc.egui_ctx);
        let dark = prefs.theme.is_dark(system_dark);
        let palette = Palette::from_prefs(&prefs, dark);
        theme::apply(&cc.egui_ctx, &palette);
        cc.egui_ctx.set_zoom_factor(prefs.ui_scale);
        super::reader::set_live_refresh(prefs.refresh_ms);
        super::screenshot::COPY_TO_CLIPBOARD.store(prefs.screenshot_to_clipboard, Ordering::Relaxed);
        window_tools::set_target_opacity(prefs.opacity);
        #[cfg(windows)]
        let restore_main = prefs
            .remember_positions
            .then(|| prefs.positions.get("main").copied())
            .flatten()
            .filter(|&at| window_tools::on_screen(at));

        if let Ok(mut guard) = preboot.repaint_ctx.lock() {
            *guard = Some(cc.egui_ctx.clone());
        }
        let (backend, summary, reader, driver_notice) = preboot
            .backend_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_else(|| {
                let backend = Arc::new(timing::span("build the table", || {
                    fixture::backend_from_env().unwrap_or_else(load_active_backend)
                }));
                let summary = timing::span("summary plan", || summary_plan_for(&backend, &prefs));
                let ctx = cc.egui_ctx.clone();
                let reader = Reader::start(backend.clone(), summary.row_indices(), move || {
                    ctx.request_repaint_after(std::time::Duration::from_millis(1))
                });
                let driver_notice = driver_notice_text(
                    hardware::driver_error().as_deref(),
                    hardware::driver_path::find_driver().is_none(),
                );
                #[cfg(not(windows))]
                let driver_notice = driver_notice
                    .or_else(|| kernel_driver_notice(&backend.rows))
                    .or_else(|| hardware::closed_memory_notice(backend.platform));
                (backend, summary, reader, driver_notice)
            });
        let tab_names = tab_names_for(&backend.rows);

        let logo = asset_path::logo_image(LOGO_SIZE).map(|img| cc.egui_ctx.load_texture("logo", img, egui::TextureOptions::LINEAR));
        let inventory = preboot.inventory.take();

        let current = if prefs.remember_tab { tab_names.iter().position(|t| *t == prefs.last_tab).unwrap_or(0) } else { 0 };
        let spd = SpdTab::default();
        if tab_names.get(current).is_some_and(|tab| *tab == "SPD") {
            spd.load(&cc.egui_ctx, backend.clone());
        }
        let saved = prefs.to_json();
        let summary_layout = prefs.summary_layouts.get(backend.platform.id()).cloned();
        selector::draw_menus_inside(backend.platform == Platform::X299Ddr4);
        // `ui/mod.rs` already opened the viewport at the opening tab's exact size, so mark it
        // sized when at default scale (avoiding a redundant Frame 1 Win32 resize).
        let already_sized = (prefs.ui_scale - 1.0).abs() < 0.001 && cfg!(windows);
        TimingApp {
            backend,
            reader,
            tab_names,
            current,
            settings,
            palette,
            logo,
            driver_notice,
            sized_for: already_sized.then_some(current),
            rescaled_in: None,
            // A remembered place replaces the opening position.
            #[cfg(windows)]
            positioned: restore_main.is_some(),
            #[cfg(not(windows))]
            positioned: false,
            popouts: Popouts::new(),
            started: false,
            pending: Vec::new(),
            selected: None,
            selected_choice: None,
            choices: ModuleChoices::new(&[], &[]),
            channel_labels: BTreeMap::new(),
            inventory,
            summary,
            spd,
            first_frame_drawn: false,
            switched_at: None,
            prefs: Arc::new(Mutex::new(prefs.clone())),
            prefs_revision: Arc::new(AtomicU64::new(0)),
            applied: prefs,
            applied_revision: 0,
            applied_dark: dark,
            #[cfg(windows)]
            main_hwnd: None,
            #[cfg(not(windows))]
            frames_shown: 0,
            #[cfg(windows)]
            restore_main,
            demo: (fixture::demo_steps(), std::time::Instant::now() + std::time::Duration::from_millis(1500)),
            save_due: None,
            saved,
            fit_summary: true,
            summary_extra: Vec2::ZERO,
            detail_extra: BTreeMap::new(),
            summary_layout,
            minimized: false,
            startup_trimmed: false,
            started_at: std::time::Instant::now(),
            #[cfg(windows)]
            applied_opacity: None,
            #[cfg(windows)]
            last_outer_rect: None,
            #[cfg(windows)]
            last_pos_check: None,
        }
    }

    /// Take up whatever the Settings window changed, and follow Windows'
    /// own theme when the preferences say to.
    fn follow_prefs(&mut self, ctx: &egui::Context) {
        let revision = self.prefs_revision.load(Ordering::SeqCst);
        let system_dark = theme::system_is_dark(ctx);
        let prefs = {
            let guard = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            let dark = guard.theme.is_dark(system_dark);
            if revision == self.applied_revision && dark == self.applied_dark {
                // Only places or the last tab may have moved: saved, nothing to redraw.
                if *guard != self.applied {
                    self.applied = guard.clone();
                    self.save_due.get_or_insert_with(|| std::time::Instant::now() + std::time::Duration::from_millis(800));
                }
                return;
            }
            guard.clone()
        };
        let dark = prefs.theme.is_dark(system_dark);
        let previous = std::mem::replace(&mut self.applied, prefs.clone());
        self.applied_revision = revision;
        self.applied_dark = dark;
        theme::set_look(theme::Look::from_prefs(&prefs));
        if previous.font_family != prefs.font_family {
            theme::install_fonts(ctx, &prefs.font_family);
        }
        if previous.font_family != prefs.font_family
            || previous.text_delta != prefs.text_delta
            || previous.row_delta != prefs.row_delta
            || previous.bold_headings != prefs.bold_headings
            || previous.ui_scale != prefs.ui_scale
        {
            self.detail_extra.clear();
            if self.summary_layout.is_some() {
                self.fit_summary = true;
            }
        }
        self.palette = Palette::from_prefs(&prefs, dark);
        theme::apply(ctx, &self.palette);
        let layout = prefs.summary_layouts.get(self.backend.platform.id()).cloned();
        if layout != self.summary_layout {
            self.summary = summary_plan_for(&self.backend, &prefs);
            self.reader.show(self.summary.row_indices());
            self.fit_summary = true;
            self.summary_layout = layout;
        }
        if previous.ui_scale != prefs.ui_scale {
            ctx.set_zoom_factor(prefs.ui_scale);
            self.rescaled_in = Some(ctx.cumulative_pass_nr());
        }
        if previous.always_on_top != prefs.always_on_top {
            let level = if prefs.always_on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
        }
        super::reader::set_live_refresh(prefs.refresh_ms);
        super::screenshot::COPY_TO_CLIPBOARD.store(prefs.screenshot_to_clipboard, Ordering::Relaxed);
        window_tools::set_target_opacity(prefs.opacity);
        if previous.tab_sizes != prefs.tab_sizes {
            if !prefs.tab_sizes.contains_key("Summary") {
                self.summary_extra = Vec2::ZERO;
                self.fit_summary = true;
            }
            for tab in previous.tab_sizes.keys() {
                if !prefs.tab_sizes.contains_key(tab) {
                    self.detail_extra.remove(tab);
                }
            }
        }
        // The text or spacing may have changed how much room each tab needs.
        self.sized_for = None;
        self.save_due = Some(std::time::Instant::now() + std::time::Duration::from_millis(400));
        ctx.request_repaint();
    }

    /// The main window's native chores. Off Windows there is one: a few frames
    /// in, once it has been floated, drop the fixed size it opened with. The tab
    /// size waits until then too, since it would only land on the fixed limits.
    #[cfg(not(windows))]
    fn follow_native_window(&mut self, ctx: &egui::Context) {
        if self.frames_shown > window_tools::FRAMES_TO_MAP {
            return;
        }
        self.frames_shown += 1;
        if self.frames_shown > window_tools::FRAMES_TO_MAP {
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(Vec2::new(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)));
            ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(Vec2::INFINITY));
            // Whatever the tab asked for while the window could not move.
            self.sized_for = None;
        }
        ctx.request_repaint();
    }

    /// The main window's native chores: put it where it was, give it the
    /// chosen opacity, and note where it is now.
    #[cfg(windows)]
    fn follow_native_window(&mut self, ctx: &egui::Context) {
        if self.main_hwnd.is_none() {
            self.main_hwnd = super::popouts::own_window(&format!("{APP_NAME} {VERSION}"), false).map(|h| h.0 as isize);
        }
        let Some(raw) = self.main_hwnd else { return };
        let native = window_tools::hwnd(raw);
        if let Some(at) = self.restore_main {
            // The window was created there; move it only if it landed
            // elsewhere (a monitor whose scale the conversion missed).
            if let Some(now) = window_tools::position(native) {
                self.restore_main = None;
                if (now.0 - at.0).abs() > 1 || (now.1 - at.1).abs() > 1 {
                    window_tools::move_to(native, at);
                }
            }
        }
        let target = window_tools::target_opacity();
        if self.applied_opacity != Some(target) {
            window_tools::apply_opacity(native, target);
            self.applied_opacity = Some(target);
        }
        if self.applied.remember_positions {
            let outer = ctx.input(|i| i.viewport().outer_rect);
            let moved = outer != self.last_outer_rect;
            let due = self.last_pos_check.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1));
            if moved || due {
                self.last_outer_rect = outer;
                self.last_pos_check = Some(std::time::Instant::now());
                if let Some(at) = window_tools::position(native) {
                    let mut prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
                    if prefs.remember_positions && prefs.positions.get("main") != Some(&at) {
                        prefs.positions.insert("main".into(), at);
                    }
                }
            }
        }
    }

    /// Take the next remote-control step, when one is due.
    fn follow_demo(&mut self, ctx: &egui::Context) {
        let Some(step) = self.demo.0.last().cloned() else { return };
        if std::time::Instant::now() < self.demo.1 {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        self.demo.0.pop();
        self.demo.1 = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        match step.split_once(':') {
            Some(("tab", tab)) => {
                if let Some(index) = self.tab_names.iter().position(|name| name == tab) {
                    self.select_tab(ctx, index);
                }
            }
            Some(("module", slot)) => {
                let choice = self.choices.names().into_iter().find(|name| self.choices.socket(Some(name)) == Some(slot));
                if let Some(choice) = choice
                    && let Some(channel) = self.choices.select(&choice)
                {
                    self.select_module(choice, channel);
                }
            }
            Some(("open", "Advanced")) => self.pending.push(Action::Advanced),
            Some(("open", "Telemetry")) => self.pending.push(Action::Telemetry),
            Some(("open", "Settings")) => self.pending.push(Action::Settings),
            Some(("do", "Screenshot")) => self.pending.push(Action::Screenshot),
            _ => eprintln!("Unknown demo step: {step}"),
        }
        ctx.request_repaint();
    }

    /// Write the preferences out once they have settled.
    fn save_prefs_when_due(&mut self, ctx: &egui::Context, sync: bool) {
        let Some(due) = self.save_due else { return };
        let now = std::time::Instant::now();
        if !sync && now < due {
            ctx.request_repaint_after(due - now);
            return;
        }
        self.save_due = None;
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let json = prefs.to_json();
        if json != self.saved {
            let system_dark = theme::system_is_dark(ctx);
            let mode = serde_json::Value::from(prefs.legacy_appearance_mode(system_dark));
            let entries = [("preferences", json.clone()), ("appearance_mode", mode)];
            if sync {
                self.settings.save_many(&entries);
            } else {
                self.settings.save_many_async(&entries);
            }
            self.saved = json;
        }
    }

    fn current_tab(&self) -> &str {
        &self.tab_names[self.current]
    }

    /// Apply the active page's size, below the current top-left corner.
    fn resize_for_current_tab(&mut self, ctx: &egui::Context) {
        let screen = ctx.input(|i| i.viewport().monitor_size);
        if !self.positioned
            && let Some(screen) = screen
        {
            self.positioned = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(startup_position(self.backend.platform, screen)));
        }
        if self.sized_for == Some(self.current) {
            return;
        }
        if self.rescaled_in == Some(ctx.cumulative_pass_nr()) {
            ctx.request_repaint();
            return;
        }
        self.sized_for = Some(self.current);
        let tab = self.current_tab();
        let (w, h) = if let Some(custom) = self.applied.tab_sizes.get(tab).copied() {
            resolved_tab_size(self.backend.platform, tab, Some(custom), screen)
        } else {
            let (w, h) = window_size_for_tab(self.backend.platform, tab, screen.map(|s| s.y));
            // Bigger text and roomier rows need a bigger window, in proportion.
            let (across, down) = theme::size_factor();
            let (mut w, mut h) = (w * across, h * down);
            if tab == "Summary" {
                w += self.summary_extra.x;
                h += self.summary_extra.y;
            } else {
                w += self.detail_extra.get(tab).copied().unwrap_or(0.0);
            }
            if let Some(screen) = screen {
                w = w.min(screen.x);
                h = h.min((screen.y - 120.0).max(MIN_WINDOW_HEIGHT));
            }
            (w, h)
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(w, h)));
        // Not while the window still has the fixed size it opened with.
        #[cfg(not(windows))]
        if self.frames_shown > window_tools::FRAMES_TO_MAP {
            let zoom = ctx.zoom_factor();
            window_tools::resize_through_compositor(w * zoom, h * zoom);
        }
    }

    /// Widen a tab whose columns outgrow its preset width: their right-hand
    /// values ran past the window's edge, cut off, as AM5's System Info did
    /// at 788 wide once its graphics rows carried an NVIDIA card's names.
    /// `window` is the width the columns need the window to be. Measured
    /// against the preset rather than the window as it stands, so the frame
    /// drawn before a tab's resize lands cannot carry the previous tab's
    /// size over; and it only grows, so a reading that changes length cannot
    /// set the window jumping back and forth.
    fn fit_detail(&mut self, ctx: &egui::Context, tab: &str, window: f32) {
        if self.applied.tab_sizes.contains_key(tab) {
            return;
        }
        let preset = window_size_for_tab(self.backend.platform, tab, None).0 * theme::size_factor().0;
        let extra = detail_extra_for(preset, window);
        if extra > self.detail_extra.get(tab).copied().unwrap_or(0.0) + 0.5 {
            self.detail_extra.insert(tab.to_string(), extra);
            self.sized_for = None;
            // Apply the widened size on the same frame instead of waiting a full extra frame.
            self.resize_for_current_tab(ctx);
            ctx.request_repaint();
        }
    }

    /// A tab was chosen: its size, its SPD read, and a fresh read of its
    /// snapshot rows.
    fn select_tab(&mut self, ctx: &egui::Context, index: usize) {
        if index == self.current {
            return;
        }
        self.current = index;
        self.switched_at = Some(std::time::Instant::now());
        // Issue the viewport resize immediately on the click frame and request a repaint so
        // tab switches never wait a frame (or stall until pointer movement / next live tick).
        self.resize_for_current_tab(ctx);
        ctx.request_repaint();
        let tab = self.current_tab().to_string();
        {
            let mut prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            if prefs.remember_tab {
                prefs.last_tab = tab.clone();
            }
        }
        if tab == "SPD" {
            self.spd.load(ctx, self.backend.clone());
        }
        // A row may carry `refresh`, which drops its cached reading; every
        // such row on the tab is refreshed and re-read each time the tab is
        // opened. Z270 rail comparisons share one refresh action.
        let reread = reread_rows(&self.backend.rows, &tab);
        if !reread.is_empty() {
            self.reader.reread(reread);
        }
    }

    /// Select one physical DIMM across every module-aware tab.
    fn select_module(&mut self, choice: String, channel: Option<Channel>) {
        let socket_of = |choice: Option<&str>| self.choices.socket(choice).filter(|_| self.by_socket()).map(str::to_string);
        let socket = socket_of(Some(&choice));
        let changed = self.selected != channel || socket_of(self.selected_choice.as_deref()) != socket;
        self.selected_choice = Some(choice);
        if changed {
            if let Some(slot) = &socket {
                self.spd.show_slot(slot);
            }
            self.selected = channel;
            self.reader.select_module(channel, socket);
        }
    }

    /// Whether a choice names its rows by slot: X299's have no A and B sides.
    fn by_socket(&self) -> bool {
        self.backend.platform == Platform::X299Ddr4
    }

    fn title_bar(&mut self, ui: &mut Ui, rect: Rect) {
        let palette = self.palette;
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        // The strip, its title and the logo all drag: registered first, so
        // the buttons on it take their own clicks.
        let drag = ui.interact(rect, Id::unique("title-drag"), Sense::click_and_drag());
        if drag.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if let Some(logo) = &self.logo {
            let logo_rect = Rect::from_min_size(pos2(rect.left() + 8.0, rect.top() + 3.0), Vec2::splat(LOGO_SIZE as f32));
            painter.image(logo.id(), logo_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        // The window's own name, in the plain text colour rather than the
        // brand red. The logo beside it already carries the brand, and the
        // red is what the tab strip and the section headings use to mark
        // what is selected or what a block is.
        draw::text_in_row(&painter, rect, rect.left() + 38.0, Edge::Left, &format!("{APP_NAME} {VERSION}"), &theme::bold(theme::FONT_SIZE), palette.text);

        let mut right = rect.right();
        let mut button = |ui: &mut Ui, width: f32, id: &str| {
            let r = Rect::from_min_max(pos2(right - width, rect.top()), pos2(right, rect.bottom()));
            right -= width;
            (r, ui.interact(r, Id::unique(id), Sense::click()))
        };
        let (close, response) = button(ui, TITLE_BUTTON_WIDTH, "title-close");
        title_glyph(&painter, close, &response, palette.close_hover, "×", theme::TITLE_CLOSE_SIZE, palette.text);
        if response.clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        let (minimize, response) = button(ui, TITLE_BUTTON_WIDTH, "title-minimize");
        title_glyph(&painter, minimize, &response, palette.tab_unselected_hover, "−", theme::TITLE_MINIMIZE_SIZE, palette.text);
        if response.clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        // Settings, where the sun and moon used to be: the theme is one of
        // the things it holds.
        let (settings_rect, response) = button(ui, TITLE_THEME_WIDTH, "title-settings");
        title_gear(&painter, settings_rect, &response, palette.tab_unselected_hover, palette.text);
        let response = response.on_hover_text("Settings");
        if response.clicked() {
            self.pending.push(Action::Settings);
        }
        // A picture of the window, saved and put on the clipboard. In the
        // title bar rather than beside Telemetry and Advanced because the tab
        // strip has no room to spare on the 700px presets.
        let (shot, response) = button(ui, TITLE_THEME_WIDTH, "title-screenshot");
        title_camera(&painter, shot, &response, palette.tab_unselected_hover, palette.text);
        if response.clicked() {
            self.pending.push(Action::Screenshot);
        }
        // Where the last picture went, for a few seconds; a click opens the
        // folder.
        if let Some(status) = self.popouts.screenshot_status() {
            let font = theme::font(theme::FONT_SIZE);
            let width = draw::text_width(&painter, status, &font);
            let r = Rect::from_min_max(pos2(right - 4.0 - width, rect.top()), pos2(right - 4.0, rect.bottom()));
            draw::text_in_row(&painter, r, r.left(), Edge::Left, status, &font, palette.text);
            let response = ui.interact(r, Id::unique("screenshot-status"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if response.clicked() {
                self.pending.push(Action::OpenScreenshotFolder);
            }
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    fn tab_strip(&mut self, ui: &mut Ui, chrome: &Chrome) {
        let palette = self.palette;
        let painter = ui.painter().clone();
        let start_x = chrome.page.left() + 1.0;
        let end_x = chrome.tabview.right() - 4.0;
        let available = (end_x - start_x).max(0.0);
        let strip = tab_strip_layout(&painter, &self.tab_names, available);
        let font = theme::bold(strip.font_size);
        // The segmented button sits on the tab page's left edge, one pixel
        // in for its border; padding adapts when a tab is narrowed so tabs
        // stay clear of the Telemetry and Advanced buttons.
        let top = chrome.tabview.top() + 11.0;
        let mut x = start_x;
        let mut clicked = None;
        for (i, name) in self.tab_names.iter().enumerate() {
            let width = draw::text_width(&painter, name, &font) + strip.tab_pad;
            let rect = Rect::from_min_size(pos2(x, top), vec2(width, 24.0));
            x = rect.right() + strip.tab_gap;
            let response = ui.interact(rect, Id::unique(("tab", i)), Sense::click());
            let selected = i == self.current;
            let fill = match (selected, response.hovered()) {
                (true, true) => palette.tab_hover,
                (true, false) => palette.tab_selected,
                (false, true) => palette.tab_unselected_hover,
                (false, false) => palette.bg,
            };
            painter.rect_filled(rect, theme::radius(6), fill);
            // White on the selected red tab in both modes.
            let color = if selected { palette.tab_selected_text } else { palette.text };
            draw::text_in_row(&painter, rect, rect.center().x, Edge::Center, name, &font, color);
            if response.clicked() {
                clicked = Some(i);
            }
        }
        if let Some(i) = clicked {
            self.select_tab(ui.ctx(), i);
        }

        let mut right = end_x;
        let tool_top = chrome.tabview.top() + 10.0;
        // Every row from the reading tabs in one searchable list. The tabs
        // are laid out for reading a set at a glance, which is the wrong
        // shape when you already know the name of the field you want.
        if tool_button(ui, &palette, "Advanced", &font, strip, &mut right, tool_top).clicked() {
            self.pending.push(Action::Advanced);
        }
        right -= TOOL_BUTTON_GAP;
        // Everything that moves, in its own window: it polls and keeps
        // min/max/average, which does not belong on a tab that reads
        // settings.
        if tool_button(ui, &palette, "Telemetry", &font, strip, &mut right, tool_top).clicked() {
            self.pending.push(Action::Telemetry);
        }
    }

    fn footer(&mut self, ui: &mut Ui, rect: Rect) {
        let palette = self.palette;
        let painter = ui.painter().clone();
        let bold = theme::bold(theme::FONT_SIZE);
        let font = theme::font(theme::FONT_SIZE);
        let mut x = rect.left() + 4.0;
        let links = if self.applied.show_footer_links { 3 } else { 0 };
        for (i, (label, url)) in [(YOUTUBE_LABEL, YOUTUBE_URL), (TWITTER_LABEL, TWITTER_URL), (DISCORD_LABEL, DISCORD_URL)].into_iter().enumerate().take(links) {
            if i > 0 {
                x += 2.0;
                let sep = draw::text_in_row(&painter, rect, x, Edge::Left, "|", &font, palette.text);
                x = sep.right() + 2.0 + 3.0;
            }
            let width = draw::text_width(&painter, label, &bold);
            let link = Rect::from_min_max(pos2(x, rect.top()), pos2(x + width, rect.bottom()));
            // Colour is the whole affordance here -- there is no button edge
            // to tell you it is clickable, so it lifts a shade under the
            // pointer.
            let response = ui.interact(link, Id::unique(("footer-link", i)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            let color = if response.hovered() { palette.brand_hover } else { palette.brand };
            draw::text_in_row(&painter, link, x, Edge::Left, label, &bold, color);
            if response.clicked() {
                admin::shell_open(url);
            }
            x = link.right() + 3.0;
        }
        // No glyph: the corner is the only handle -- there is no native
        // border to drag -- and the pointer announces it.
        let grip = Rect::from_min_max(pos2(rect.right() - 2.0 - GRIP_SIZE, rect.top()), pos2(rect.right() - 2.0, rect.bottom()));
        let response = ui.interact(grip, Id::unique("resize-grip"), Sense::drag()).on_hover_cursor(egui::CursorIcon::ResizeSouthEast);
        if response.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::BeginResize(egui::ResizeDirection::SouthEast));
        }
    }

    /// Say why every reading is empty, when that is why.
    fn notice(&self, ui: &mut Ui, rect: Rect) {
        let Some(text) = &self.driver_notice else { return };
        let palette = self.palette;
        let painter = ui.painter();
        painter.rect(rect, theme::radius(6), palette.bg, Stroke::new(1.0, palette.brand), egui::StrokeKind::Inside);
        let job = {
            let mut job = theme::job(text.clone(), theme::bold(theme::FONT_SIZE), palette.brand);
            job.wrap.max_width = notice_wrap_width(self.backend.platform).min(rect.width() - 16.0);
            job
        };
        let galley = painter.layout_job(job);
        let y = rect.center().y - galley.size().y / 2.0;
        painter.galley(pos2(rect.left() + 8.0, y.round()), galley, palette.brand);
    }

    /// The module selector at the foot of Summary, Timings and Training.
    fn module_selector(&mut self, ui: &mut Ui, chrome: &Chrome) {
        let tab = self.current_tab().to_string();
        let display = self.choices.shown(self.selected_choice.as_deref());
        let names = self.choices.names();
        if let Some(index) = selector::selector(ui, Id::unique(("module-selector", tab)), chrome.selector(), &self.palette, &display, &names)
            && let Some(channel) = self.choices.select(&names[index])
        {
            self.select_module(names[index].clone(), channel);
        }
    }

    fn tab_body(&mut self, ui: &mut Ui, chrome: &Chrome) {
        let tab = self.current_tab().to_string();
        let z270 = self.backend.platform == Platform::Z270Ddr4;
        let extra_selector = z270 && matches!(tab.as_str(), "IMC" | "RTL" | "Voltages") || self.by_socket() && tab == "IMC";
        let mut area = chrome.content(&tab);
        if extra_selector { area.max.y = chrome.selector().top() - 4.0 }
        if tab == "SPD" {
            spd_tab::show(ui, &mut self.spd, &self.palette, self.backend.platform, area);
            return;
        }
        // Snapshot row values once per frame so layout and painting take zero mutex locks.
        let values = self.reader.values.snapshot();
        let context = TabContext {
            backend: &self.backend,
            values: &values,
            palette: &self.palette,
            selected: self.selected,
            socket: if z270 || self.by_socket() { self.choices.socket(self.selected_choice.as_deref()) } else { None },
            channel_labels: &self.channel_labels,
        };
        if tab == "Summary" {
            if std::mem::take(&mut self.fit_summary) && !self.applied.tab_sizes.contains_key("Summary") {
                // A hand-made Summary can need more room than the preset
                // size: the Summary's size becomes the preset plus whatever
                // it lacks, measured against the scaled preset rather than
                // against whatever transient size the window currently has.
                let needed = summary::needed_size(ui, &context, &self.summary);
                let (pw, ph) = window_size_for_tab(self.backend.platform, "Summary", None);
                let (across, down) = theme::size_factor();
                let chrome_w = chrome.title_bar.width() - area.width();
                let chrome_h = (chrome.footer.bottom() - chrome.title_bar.top()) - area.height();
                let preset = vec2((pw * across - chrome_w).max(0.0), (ph * down - chrome_h).max(0.0));
                let extra = vec2((needed.x - preset.x).max(0.0), (needed.y - preset.y).max(0.0));
                let extra = if extra.x > 0.5 || extra.y > 0.5 { extra + vec2(2.0, 2.0) } else { Vec2::ZERO };
                if extra != self.summary_extra {
                    self.summary_extra = extra;
                    self.sized_for = None;
                    ui.ctx().request_repaint();
                }
            }
            summary::show(ui, &context, &self.summary, area);
        } else {
            let needed = tabs::show_detail(ui, &context, &tab, area, || {
                self.reader.reread(reread_rows(&self.backend.rows, &tab));
            });
            // The window's width less the content's is the same on every tab.
            self.fit_detail(ui.ctx(), &tab, chrome.title_bar.width() - area.width() + needed);
        }
        if extra_selector || MODULE_SELECTOR_TABS.contains(&tab.as_str()) {
            self.module_selector(ui, chrome);
        }
    }
}

fn title_glyph(painter: &egui::Painter, rect: Rect, response: &egui::Response, hover: Color32, text: &str, size: f32, color: Color32) {
    if response.hovered() {
        painter.rect_filled(rect, 0.0, hover);
    }
    // A pixel below centre, where Tk's button set the glyph.
    painter.text(rect.center() + vec2(0.0, 1.0), egui::Align2::CENTER_CENTER, text, theme::symbol(size), color);
}

/// The screenshot button's camera, drawn. U+1F4F7 is in Segoe UI Symbol on Windows
/// and in no font that can be counted on anywhere else, where a colour emoji font
/// or nothing is what a system has for it, and neither can be drawn here.
fn title_camera(painter: &egui::Painter, rect: Rect, response: &egui::Response, hover: Color32, color: Color32) {
    if response.hovered() {
        painter.rect_filled(rect, 0.0, hover);
    }
    let center = rect.center() + vec2(0.0, 1.0);
    let body = Rect::from_center_size(center, vec2(14.0, 10.0));
    painter.rect_stroke(body, 2.0, Stroke::new(1.2, color), egui::StrokeKind::Middle);
    painter.circle_stroke(center, 2.5, Stroke::new(1.2, color));
    let finder = Rect::from_min_size(pos2(center.x - 3.0, body.top() - 2.0), vec2(6.0, 2.0));
    painter.rect_filled(finder, 0.5, color);
}

/// The settings button's gear, drawn for the same reason as [`title_camera`]:
/// egui's built-in fonts, the last resort off Windows, do not have U+2699.
fn title_gear(painter: &egui::Painter, rect: Rect, response: &egui::Response, hover: Color32, color: Color32) {
    if response.hovered() {
        painter.rect_filled(rect, 0.0, hover);
    }
    let center = rect.center() + vec2(0.0, 1.0);
    painter.circle_stroke(center, 3.4, Stroke::new(1.4, color));
    for tooth in 0..8 {
        let angle = tooth as f32 * std::f32::consts::TAU / 8.0;
        let direction = vec2(angle.cos(), angle.sin());
        painter.line_segment([center + direction * 4.0, center + direction * 6.2], Stroke::new(1.8, color));
    }
}

/// Horizontal spacing chosen for the tab strip so tabs and the Telemetry /
/// Advanced buttons stay cleanly separated on compact and custom widths.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StripLayout {
    pub(crate) font_size: f32,
    pub(crate) tab_pad: f32,
    pub(crate) tab_gap: f32,
    pub(crate) tool_pad: f32,
    pub(crate) tool_min_width: f32,
}

pub(crate) fn strip_total_width(painter: &egui::Painter, tabs: &[String], layout: StripLayout) -> f32 {
    let font = theme::bold(layout.font_size);
    let tabs_w: f32 = tabs.iter().map(|name| draw::text_width(painter, name, &font) + layout.tab_pad).sum::<f32>()
        + layout.tab_gap * tabs.len().saturating_sub(1) as f32;
    let tool = |label: &str| (draw::text_width(painter, label, &font) + layout.tool_pad).max(layout.tool_min_width);
    let tools_w = tool("Advanced") + TOOL_BUTTON_GAP + tool("Telemetry");
    tabs_w + 6.0 + tools_w
}

pub(crate) fn tab_strip_layout(painter: &egui::Painter, tabs: &[String], available: f32) -> StripLayout {
    let normal = StripLayout {
        font_size: theme::TAB_FONT_SIZE,
        tab_pad: 16.0,
        tab_gap: 2.0,
        tool_pad: 18.0,
        tool_min_width: TOOL_BUTTON_WIDTH,
    };
    let normal_w = strip_total_width(painter, tabs, normal);
    if normal_w <= available {
        return normal;
    }
    let compact = StripLayout {
        font_size: theme::TAB_FONT_SIZE,
        tab_pad: 6.0,
        tab_gap: 2.0,
        tool_pad: 10.0,
        tool_min_width: 0.0,
    };
    let compact_w = strip_total_width(painter, tabs, compact);
    if compact_w <= available {
        let span = (normal_w - compact_w).max(1.0);
        let t = ((available - compact_w) / span).clamp(0.0, 1.0);
        return StripLayout {
            font_size: theme::TAB_FONT_SIZE,
            tab_pad: (compact.tab_pad + (normal.tab_pad - compact.tab_pad) * t).floor(),
            tab_gap: 2.0,
            tool_pad: (compact.tool_pad + (normal.tool_pad - compact.tool_pad) * t).floor(),
            tool_min_width: (TOOL_BUTTON_WIDTH * t).floor(),
        };
    }
    let mut size = theme::TAB_FONT_SIZE - 0.5;
    let mut tight = StripLayout {
        font_size: size,
        tab_pad: 4.0,
        tab_gap: 1.0,
        tool_pad: 6.0,
        tool_min_width: 0.0,
    };
    while size > 8.5 && strip_total_width(painter, tabs, tight) > available {
        size -= 0.5;
        tight.font_size = size;
    }
    tight
}

/// One of the two tools on the tab strip, laid right to left from `right`.
fn tool_button(
    ui: &mut Ui,
    palette: &Palette,
    text: &str,
    font: &egui::FontId,
    strip: StripLayout,
    right: &mut f32,
    top: f32,
) -> egui::Response {
    let width = (draw::text_width(ui.painter(), text, font) + strip.tool_pad).max(strip.tool_min_width);
    let rect = Rect::from_min_max(pos2(*right - width, top), pos2(*right, top + TOOL_BUTTON_HEIGHT));
    *right = rect.left();
    let response = ui.interact(rect, Id::unique(("tool", text)), Sense::click());
    let fill = if response.hovered() { palette.tab_unselected_hover } else { palette.bg };
    ui.painter().rect(rect, theme::radius(8), fill, Stroke::new(1.0, palette.border), egui::StrokeKind::Inside);
    draw::text_in_row(ui.painter(), rect, rect.center().x, Edge::Center, text, font, palette.text);
    response
}

impl eframe::App for TimingApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let frame_started = std::time::Instant::now();
        let ctx = ui.ctx().clone();
        let is_minimized = ctx.input(|i| i.viewport().minimized) == Some(true);
        if is_minimized != self.minimized {
            self.minimized = is_minimized;
            self.reader.set_paused(is_minimized);
            if is_minimized {
                window_tools::trim_working_set();
            }
        }
        self.follow_prefs(&ctx);
        self.follow_native_window(&ctx);
        self.follow_demo(&ctx);
        if self.inventory.as_ref().is_some_and(|t| t.is_finished()) {
            if let Some(Ok((choices, labels))) = self.inventory.take().map(|t| t.join()) {
                self.choices = choices;
                self.channel_labels = labels;
            }
        }
        self.resize_for_current_tab(&ctx);
        let palette = self.palette;
        egui::CentralPanel::default().frame(egui::Frame::new().fill(palette.bg)).show(ui, |ui| {
            // An undecorated window on Windows keeps a one-pixel frame
            // above its client area, which pushes everything a pixel below
            // where the Tk window drew it. Laying out from the window's own
            // top puts it back.
            let (inner, outer) = ui.ctx().input(|i| (i.viewport().inner_rect, i.viewport().outer_rect));
            let frame = match (inner, outer) {
                (Some(inner), Some(outer)) => (inner.top() - outer.top()).clamp(0.0, 2.0),
                _ => 0.0,
            };
            let client = ui.max_rect();
            let window = Rect::from_min_max(pos2(client.left(), client.top() - frame), pos2(client.right(), client.bottom() - frame));
            let chrome = Chrome::new(window, self.driver_notice.is_some());
            self.title_bar(ui, chrome.title_bar);
            if let Some(notice) = chrome.notice {
                self.notice(ui, notice);
            }
            self.tab_strip(ui, &chrome);
            self.tab_body(ui, &chrome);
            self.footer(ui, chrome.footer);
        });

        let actions: Vec<Action> = self.pending.drain(..).collect();
        let current_tab = self.tab_names[self.current].clone();
        if actions.contains(&Action::Advanced) && self.tab_names.iter().any(|t| t == "SPD") {
            // The SPD rows in Advanced fill in from the SPD tab's read; start
            // it if the tab has not been opened yet.
            self.spd.load(&ctx, self.backend.clone());
        }
        let mut shared = Shared {
            backend: &self.backend,
            values: &self.reader.values,
            palette: &self.palette,
            settings: &mut self.settings,
            tab_names: &self.tab_names,
            current_tab: &current_tab,
            spd: self.spd.source(),
            channel_labels: &self.channel_labels,
            prefs: &self.prefs,
            prefs_revision: &self.prefs_revision,
        };
        if !self.started {
            self.started = true;
            self.popouts.startup(&ctx, &mut shared);
        }
        for action in actions {
            match action {
                Action::Advanced => self.popouts.open_advanced(&ctx, &mut shared),
                Action::Telemetry => self.popouts.open_telemetry(&ctx, &mut shared),
                Action::Screenshot => self.popouts.take_screenshot(&ctx, &mut shared),
                Action::OpenScreenshotFolder => self.popouts.open_screenshot_folder(),
                Action::Settings => self.popouts.open_settings(&ctx, &mut shared),
            }
        }
        self.popouts.show(&ctx, &mut shared);
        if let Some(tab) = self.popouts.take_select_tab()
            && let Some(index) = self.tab_names.iter().position(|name| name == &tab)
        {
            self.select_tab(&ctx, index);
            ctx.request_repaint();
        }
        self.save_prefs_when_due(&ctx, false);
        if ctx.input(|i| i.viewport().close_requested()) {
            // Leaving: whatever is pending is written synchronously before exit.
            self.save_due = Some(std::time::Instant::now());
            self.save_prefs_when_due(&ctx, true);
        }
        if !self.first_frame_drawn {
            self.first_frame_drawn = true;
            timing::took("first frame", frame_started);
        } else if !self.startup_trimmed
            && self.inventory.is_none()
            && self.started_at.elapsed() >= std::time::Duration::from_secs(3)
        {
            self.startup_trimmed = true;
            window_tools::trim_working_set();
        }
        if let Some(at) = self.switched_at.take() {
            timing::took(&format!("switch to {current_tab} (frame {:.1} ms)", frame_started.elapsed().as_secs_f64() * 1000.0), at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rochviewer::hardware::driver_path::missing_message;

    // --- tests/test_window_fit.py: ChromeTest

    #[test]
    fn sizes_follow_the_platform_and_the_screen() {
        assert_eq!(window_size_for_tab(Platform::Lga1700Ddr4, "Summary", None), (640.0, 670.0));
        assert_eq!(window_size_for_tab(Platform::Am5, "Timings", None), (750.0, 650.0));
        assert_eq!(window_size_for_tab(Platform::Lga1700Ddr5, "Training", None), (800.0, 950.0));
        let spd_size = window_size_for_tab(Platform::Z270Ddr4, "SPD", None);
        assert_eq!(spd_size, (780.0, 1850.0));
        let spd_body = Chrome::new(Rect::from_min_size(pos2(0.0, 0.0), vec2(spd_size.0, spd_size.1)), false).content("SPD");
        let info_rows = super::super::layout::spd_tab_fields(Platform::Z270Ddr4).len().div_ceil(2) + 1;
        let profile_rows = super::super::layout::spd_tab_profile_fields(Platform::Z270Ddr4).len() + 1;
        let rows_height = (info_rows + profile_rows) as f32 * theme::ROW_HEIGHT;
        let panels_height = rows_height + 4.0 * draw::PANEL_PADY + draw::PANEL_GAP;
        assert!(spd_body.height() >= panels_height + SELECTOR_HEIGHT + 6.0);
        // An unknown tab takes the platform's Summary size.
        assert_eq!(window_size_for_tab(Platform::Am5, "Jedec", None), (640.0, 690.0));
    }

    #[test]
    fn resolved_tab_size_honors_custom_dimensions_and_clamps() {
        // Explicit per-tab sizes override presets, including narrower/shorter widths.
        assert_eq!(resolved_tab_size(Platform::Lga1700Ddr4, "Summary", Some((580.0, 620.0)), None), (580.0, 620.0));
        // Out-of-range values clamp to the configured tab size bounds.
        assert_eq!(
            resolved_tab_size(Platform::Am5, "Timings", Some((200.0, 9000.0)), None),
            (crate::ui::prefs::TAB_WIDTH_RANGE.0, crate::ui::prefs::TAB_HEIGHT_RANGE.1)
        );
        // Capped to the active monitor when known.
        assert_eq!(
            resolved_tab_size(Platform::Am5, "Timings", Some((2200.0, 1400.0)), Some(vec2(1920.0, 1080.0))),
            (1920.0, 1080.0)
        );
        // None falls back to the platform preset.
        assert_eq!(
            resolved_tab_size(Platform::Lga1700Ddr4, "Summary", None, None),
            window_size_for_tab(Platform::Lga1700Ddr4, "Summary", None)
        );
    }

    #[test]
    fn a_tab_wider_than_its_preset_asks_for_what_it_lacks() {
        // AM5's System Info at 788 with an RTX 5070 Ti's names: its columns
        // needed an 823px window, and the values past 788 were cut off.
        assert_eq!(detail_extra_for(788.0, 823.0), 37.0);
        // A tab that fits asks for nothing, and half a pixel is rounding.
        assert_eq!(detail_extra_for(830.0, 823.0), 0.0);
        assert_eq!(detail_extra_for(830.0, 830.4), 0.0);
    }

    #[test]
    fn summary_owns_the_startup_size() {
        for platform in [Platform::Lga1700Ddr4, Platform::Lga1700Ddr5, Platform::Am5, Platform::Lga1851] {
            let sizes = tab_window_sizes(platform);
            let summary = sizes.iter().find(|(t, _)| *t == "Summary").unwrap().1;
            assert_eq!(window_size_for_tab(platform, "Summary", None), summary);
        }
        assert!(UNSCROLLED_TABS.contains(&"Summary"));
        assert!(UNSCROLLED_TABS.contains(&"System Info"));
    }

    #[test]
    fn each_main_tab_has_its_own_size() {
        let base: Vec<&str> = TAB_WINDOW_SIZES.iter().map(|(t, _)| *t).collect();
        assert_eq!(base, vec!["Summary", "System Info", "SPD", "Timings", "Training", "IMC", "RTL", "Voltages"]);
        // AM5 has no IMC or RTL page of its own, so those keep the base size.
        let am5 = tab_window_sizes(Platform::Am5);
        assert_eq!(am5.iter().find(|(t, _)| *t == "IMC").unwrap().1, (750.0, 1100.0));
        assert_eq!(am5.iter().find(|(t, _)| *t == "Training").unwrap().1, (640.0, 650.0));
        let ddr5 = tab_window_sizes(Platform::Lga1700Ddr5);
        assert_eq!(ddr5, LGA1700_DDR5_TAB_WINDOW_SIZES.to_vec());
        assert_eq!(tab_window_sizes(Platform::Lga1700Ddr4), TAB_WINDOW_SIZES.to_vec());
    }

    #[test]
    fn every_size_is_within_the_window_minimum() {
        for sizes in [TAB_WINDOW_SIZES, LGA1700_DDR5_TAB_WINDOW_SIZES, AM5_TAB_WINDOW_SIZES] {
            for (tab, (width, height)) in sizes {
                assert!(*width >= MIN_WINDOW_WIDTH, "{tab}");
                assert!(*height >= MIN_WINDOW_HEIGHT, "{tab}");
            }
        }
    }

    #[test]
    fn ddr5_training_fits_a_1080p_screen_uncapped() {
        let (_, height) = LGA1700_DDR5_TAB_WINDOW_SIZES.iter().find(|(t, _)| *t == "Training").unwrap().1;
        assert!(height <= 1080.0 - 120.0);
        assert_eq!(window_size_for_tab(Platform::Lga1700Ddr5, "Training", Some(1080.0)).1, height);
    }

    #[test]
    fn a_short_screen_caps_each_tab_height() {
        let width = TAB_WINDOW_SIZES.iter().find(|(t, _)| *t == "IMC").unwrap().1.0;
        assert_eq!(window_size_for_tab(Platform::Lga1700Ddr4, "IMC", Some(800.0)), (width, 680.0));
        // IMC is 1100 tall on DDR4; a 1080p screen leaves 960.
        assert_eq!(window_size_for_tab(Platform::Lga1700Ddr4, "IMC", Some(1080.0)), (750.0, 960.0));
        // Never below the minimum, however small the screen.
        assert_eq!(window_size_for_tab(Platform::Am5, "Summary", Some(450.0)).1, MIN_WINDOW_HEIGHT);
    }

    #[test]
    fn the_window_opens_where_the_tallest_tab_fits() {
        // 1920x1080: Training is the tallest LGA1700 DDR5 tab at 950, Summary is 640 wide.
        assert_eq!(startup_position(Platform::Lga1700Ddr5, vec2(1920.0, 1080.0)), pos2(640.0, 65.0));
    }

    #[test]
    fn the_title_bar_asks_for_a_size_the_icon_actually_stores() {
        assert_eq!(LOGO_SIZE, 24);
        assert!((LOGO_SIZE as f32) < TITLE_BAR_HEIGHT);
        let widths: Vec<u32> = asset_path::ico_png_entries(asset_path::ICON_ICO).iter().map(|(w, _)| *w).collect();
        assert!(widths.contains(&LOGO_SIZE));
        assert_eq!(asset_path::choose_icon_size(&widths, LOGO_SIZE), Some(LOGO_SIZE));
    }

    #[test]
    fn the_title_bar_has_a_settings_gear() {
        // U+2699 is in Segoe UI Symbol, which draws the other title glyphs.
        assert_eq!(SETTINGS_ICON, "\u{2699}");
    }

    #[test]
    fn chrome_lays_out_on_the_tk_grid() {
        // Measured from the 700x750 Python window.
        let chrome = Chrome::new(Rect::from_min_size(pos2(0.0, 0.0), vec2(700.0, 750.0)), false);
        assert_eq!(chrome.footer, Rect::from_min_max(pos2(6.0, 721.0), pos2(694.0, 745.0)));
        assert_eq!(chrome.page.min, pos2(12.0, 78.0));
        assert_eq!(chrome.selector(), Rect::from_min_max(pos2(12.0, 680.0), pos2(688.0, 710.0)));
        assert_eq!(chrome.content("Summary").min, pos2(14.0, 78.0));
        assert_eq!(chrome.content("Timings"), Rect::from_min_max(pos2(14.0, 79.0), pos2(686.0, 676.0)));
        assert_eq!(chrome.content("IMC").max, pos2(686.0, 710.0));
        // The notice pushes the tabs down by its height and padding.
        let with_notice = Chrome::new(Rect::from_min_size(pos2(0.0, 0.0), vec2(700.0, 750.0)), true);
        assert_eq!(with_notice.page.top(), 78.0 + 4.0 + DRIVER_NOTICE_HEIGHT);
    }

    #[test]
    fn spd_sits_beside_system_info() {
        let rows = vec![
            rochviewer::row::Row::new("CPU", "Processor", "System Info", "Left"),
            rochviewer::row::Row::new("tCL", "Primary", "Timings", "Left"),
            rochviewer::row::Row::new("Fan", "Fans", "Sensors", "Left"),
        ];
        assert_eq!(tab_names_for(&rows), vec!["Summary", "System Info", "SPD", "Timings"]);
    }

    // --- tests/test_driver_notice.py

    fn notice(problem: &str) -> Option<String> {
        driver_notice_text(Some(problem), true)
    }

    #[test]
    fn the_notice_breaks_where_the_summary_width_puts_it() {
        // wraplength=self.WINDOW_WIDTH - 40: 600 on the 640px Summary width,
        // whichever tab is open.
        assert_eq!(notice_wrap_width(Platform::Lga1700Ddr4), 600.0);
        assert_eq!(notice_wrap_width(Platform::Lga1851), 600.0);
        assert_eq!(notice_wrap_width(Platform::Lga1700Ddr5), 600.0);
        assert_eq!(notice_wrap_width(Platform::Am5), 600.0);
    }

    #[test]
    fn a_working_driver_gets_no_notice() {
        assert_eq!(driver_notice_text(None, true), None);
        assert_eq!(driver_notice_text(Some(""), true), None);
    }

    #[test]
    fn the_real_missing_message_keeps_its_filename() {
        // The bug this guards: the first sentence ends in "inpoutx64.dll", so
        // splitting on "." cut the headline down to "inpoutx64".
        assert!(notice(&missing_message()).unwrap().contains("inpoutx64.dll"));
    }

    #[cfg(not(windows))]
    #[test]
    fn the_reason_is_passed_on_with_what_it_affects() {
        // Off Windows the reason already says what to do, and is written to be
        // shown whole: there is no list of directories to leave out.
        let text = notice("Register readings need administrator access, and the prompt was declined. Open the viewer again to be asked again.").unwrap();
        assert!(text.contains("the prompt was declined"));
        assert!(text.contains("to be asked again"));
        assert!(text.contains("readings below"));
        assert!(!text.contains('\n'));
    }

    #[test]
    fn it_says_the_readings_are_the_thing_affected() {
        // A notice that names a missing DLL without connecting it to the
        // empty rows leaves the two looking unrelated.
        assert!(notice(&missing_message()).unwrap().contains("readings below"));
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_driver_is_told_where_to_put_it() {
        assert!(notice(&missing_message()).unwrap().contains("beside this program"));
    }

    #[test]
    fn a_driver_that_will_not_load_gets_different_advice() {
        // It is already beside the program, so telling them to put it there
        // would be the one instruction that cannot help.
        let text = driver_notice_text(
            Some(
                "Found C:/app/inpoutx64.dll but could not load it. It may be the wrong architecture, or the process \
                 may not be running as administrator (126).",
            ),
            false,
        )
        .unwrap();
        assert!(!text.contains("beside this program"));
        assert!(text.contains("administrator"));
    }

    #[cfg(windows)]
    #[test]
    fn the_directory_list_is_left_out() {
        // missing_message names every directory searched, over several
        // lines. A one-line strip cannot hold them and should not try.
        assert!(!notice(&missing_message()).unwrap().contains('\n'));
    }

    #[cfg(windows)]
    #[test]
    fn it_is_one_line_of_reasonable_length() {
        let text = notice(&missing_message()).unwrap();
        assert!(text.chars().count() < 200, "{text}");
    }

    #[cfg(windows)]
    #[test]
    fn driver_notice_keeps_the_first_sentence() {
        let problem = "inpoutx64.dll not found. It is a third-party component and is not distributed";
        assert_eq!(
            notice(problem).unwrap(),
            "inpoutx64.dll not found — the readings below come from the memory controller and \
             are unavailable without it. Put it beside this program and restart."
        );
    }
}
