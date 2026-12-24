//! The window: the main tabs, the searchable Advanced list and the
//! Telemetry pop-out.

pub mod admin;
pub mod advanced_window;
pub mod app;
pub mod asset_path;
pub mod dimm_telemetry_window;
pub mod draw;
pub mod fonts;
pub mod fixture;
pub mod layout;
pub mod popouts;
pub mod prefs;
pub mod reader;
pub mod screenshot;
pub mod selector;
pub mod settings;
pub mod settings_window;
pub mod spd_tab;
pub mod summary;
pub mod summary_layout;
pub mod tabs;
pub mod theme;
pub mod timing;
pub mod window_tools;
#[cfg(test)]
mod ui_tests;

use rochviewer::version::{APP_NAME, VERSION};

/// Open the window, elevating first if this process is not elevated.
pub fn run() {
    #[cfg(windows)]
    {
        if !admin::is_admin() {
            eprintln!("Admin privileges required. Relaunching with UAC prompt...");
            admin::run_as_admin();
        }
        admin::claim_taskbar_identity();
    }
    // The window itself stays an ordinary process. Its access comes from a helper,
    // and asking for that now is what puts the prompt before the window, as UAC's
    // is on Windows.
    #[cfg(not(windows))]
    timing::span("start the register helper", || drop(rochviewer::hardware::hw()));

    let settings = settings::Settings::load();
    let prefs = prefs::Prefs::from_settings(settings.map());
    theme::set_look(theme::Look::from_prefs(&prefs));
    let restore = prefs
        .remember_positions
        .then(|| prefs.positions.get("main").copied())
        .flatten()
        .filter(|&at| window_tools::on_screen(at));
    let platform = timing::span("detect platform", rochviewer::platform_profiles::active_platform);
    // Start font reads, backend table construction, row reader and module inventory BEFORE
    // eframe creates the Win32/OpenGL window so they overlap with ~75 ms of GL context setup.
    let preboot = app::PreBoot::start(&prefs);
    let opening_tab = if prefs.remember_tab { prefs.last_tab.as_str() } else { "Summary" };
    let (width, height) = if let Some(custom) = prefs.tab_sizes.get(opening_tab).copied() {
        app::resolved_tab_size(platform, opening_tab, Some(custom), None)
    } else {
        let (w, h) = app::window_size_for_tab(platform, opening_tab, None);
        let (across, down) = theme::size_factor();
        (w * across, h * down)
    };
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title(format!("{APP_NAME} {VERSION}"))
        .with_decorations(false)
        .with_inner_size([width, height])
        .with_min_inner_size([app::MIN_WINDOW_WIDTH, app::MIN_WINDOW_HEIGHT])
        .with_resizable(true);
    if prefs.always_on_top {
        viewport = viewport.with_window_level(eframe::egui::WindowLevel::AlwaysOnTop);
    }
    #[cfg(not(windows))]
    {
        viewport = window_tools::floating(viewport).with_app_id(admin::APP_ID);
    }
    if let Some(icon) = asset_path::window_icon() {
        viewport = viewport.with_icon(icon);
    }
    if let Some(at) = restore {
        // The root window is created before the scale preference applies,
        // so at a zoom of 1.
        viewport = viewport.with_position(window_tools::to_points(at, 1.0));
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        persist_window: false,
        ..Default::default()
    };
    timing::mark("opening the window");
    let result = eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| Ok(Box::new(app::TimingApp::new(cc, settings, preboot)))),
    );
    if let Err(error) = result {
        eprintln!("Could not open the window: {error}");
    }
    settings::finish_saving();
    rochviewer::intel::x299::finish_transfers();
}
