//! Per-user settings, in the same file and keys the Python build used, so an
//! upgrade keeps the chosen appearance.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::{Map, Value};

/// What a first run opens in, and what an unreadable setting falls back to.
#[cfg(test)]
pub const DEFAULT_APPEARANCE_MODE: &str = "Light";

static SAVER: LazyLock<Saver> = LazyLock::new(|| Saver::new(Settings::path()));

/// Finish every save started in the background. For when the program is about
/// to end, which would otherwise end the threads writing them.
pub fn finish_saving() {
    SAVER.flush();
}

/// The way into the settings file.
///
/// Changes are queued by whoever makes them, in order, and written by whichever
/// thread gets to the file next, all of them at once. Each thread carrying its
/// own change could write the older one last.
struct Saver {
    path: PathBuf,
    queued: Mutex<Map<String, Value>>,
    /// Held from reading the file to having replaced it.
    file: Mutex<()>,
}

impl Saver {
    fn new(path: PathBuf) -> Self {
        Saver { path, queued: Mutex::default(), file: Mutex::default() }
    }

    fn queue(&self, entries: &[(&str, Value)]) {
        let mut queued = self.queued.lock().unwrap_or_else(|e| e.into_inner());
        for (key, value) in entries {
            queued.insert((*key).to_string(), value.clone());
        }
    }

    /// Merge what is queued into the file and return all it then holds, or
    /// `None` when nothing was queued.
    fn flush(&self) -> Option<Map<String, Value>> {
        let _file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let queued = std::mem::take(&mut *self.queued.lock().unwrap_or_else(|e| e.into_inner()));
        if queued.is_empty() {
            return None;
        }
        // Re-read first: another window of this program may have saved since.
        let mut values = Settings::load_from(&self.path).values;
        values.extend(queued.clone());
        if let Err(error) = replace_file(&self.path, &Value::Object(values.clone()).to_string()) {
            eprintln!("Could not save settings: {error}");
            // For the next save to take along, where nothing newer is waiting.
            let mut waiting = self.queued.lock().unwrap_or_else(|e| e.into_inner());
            for (key, value) in queued {
                waiting.entry(key).or_insert(value);
            }
        }
        Some(values)
    }
}

/// Put `text` at `path` whole or not at all: a full disk or a lost process
/// halfway through the file would take every setting with it.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    // Through a symlink, as a dotfiles folder leaves one, to the file itself.
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = target.with_file_name(name);
    let written = std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, &target));
    let Err(error) = written else { return Ok(()) };
    let _ = std::fs::remove_file(&temporary);
    // A folder that takes no new file, or a file mounted on its own, can still
    // be written the plain way.
    if matches!(error.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ResourceBusy) {
        return std::fs::write(&target, text);
    }
    Err(error)
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
    values: Map<String, Value>,
}

impl Settings {
    /// `~/.config/RochViewer/settings.json`, wherever the desktop keeps config.
    #[cfg(not(windows))]
    pub fn path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .unwrap_or_default();
        base.join("RochViewer").join("settings.json")
    }

    /// `%LOCALAPPDATA%\RochViewer\settings.json`, or beside the home folder.
    #[cfg(windows)]
    pub fn path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .unwrap_or_default();
        base.join("RochViewer").join("settings.json")
    }

    /// The saved settings, or none when there are none or they do not parse.
    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Self {
        let values = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| match value {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .unwrap_or_default();
        Settings { values }
    }

    /// Every saved key.
    pub fn map(&self) -> &Map<String, Value> {
        &self.values
    }

    #[cfg(test)]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    pub fn get_bool(&self, key: &str) -> bool {
        self.values.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    /// Merge one setting into the file, leaving the others alone.
    pub fn save(&mut self, key: &str, value: Value) {
        self.save_many(&[(key, value)]);
    }

    /// Merge several settings into the file in a single read-modify-write.
    pub fn save_many(&mut self, entries: &[(&str, Value)]) {
        self.remember(entries);
        SAVER.queue(entries);
        // The file as it is now: another window of this program may have saved.
        if let Some(values) = SAVER.flush() {
            self.values = values;
        }
    }

    /// Update in-memory settings immediately and write the file on a background
    /// thread so tab clicks and preference saves never stall the UI thread.
    pub fn save_many_async(&mut self, entries: &[(&str, Value)]) {
        self.remember(entries);
        SAVER.queue(entries);
        let spawned = std::thread::Builder::new()
            .name("settings-save".into())
            .stack_size(128 * 1024)
            .spawn(|| drop(SAVER.flush()));
        if spawned.is_err() {
            SAVER.flush();
        }
    }

    fn remember(&mut self, entries: &[(&str, Value)]) {
        for (key, value) in entries {
            self.values.insert((*key).to_string(), value.clone());
        }
    }

    #[cfg(test)]
    pub fn save_to(&mut self, path: &Path, key: &str, value: Value) {
        let saver = Saver::new(path.to_path_buf());
        saver.queue(&[(key, value)]);
        self.values = saver.flush().unwrap_or_default();
    }

    /// "Light" or "Dark".
    #[cfg(test)]
    pub fn appearance_mode(&self) -> &'static str {
        match self.get("appearance_mode").and_then(Value::as_str).map(str::to_lowercase).as_deref() {
            Some("dark") => "Dark",
            Some("light") => "Light",
            _ => DEFAULT_APPEARANCE_MODE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("rochviewer-settings-test-{}-{name}", std::process::id()))
            .join("settings.json")
    }

    #[test]
    fn light_is_the_default_and_bad_values_fall_back() {
        assert_eq!(Settings::default().appearance_mode(), "Light");
        let path = temp_path("bad");
        let mut settings = Settings::load_from(&path);
        settings.save_to(&path, "appearance_mode", Value::from("purple"));
        assert_eq!(Settings::load_from(&path).appearance_mode(), "Light");
        settings.save_to(&path, "appearance_mode", Value::from("DARK"));
        assert_eq!(Settings::load_from(&path).appearance_mode(), "Dark");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn saving_one_key_keeps_the_others() {
        let path = temp_path("merge");
        let mut settings = Settings::load_from(&path);
        settings.save_to(&path, "telemetry_auto_open", Value::from(true));
        settings.save_to(&path, "appearance_mode", Value::from("Dark"));
        let reloaded = Settings::load_from(&path);
        assert!(reloaded.get_bool("telemetry_auto_open"));
        assert_eq!(reloaded.appearance_mode(), "Dark");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_newest_value_is_the_one_kept() {
        let path = temp_path("order");
        let saver = Saver::new(path.clone());
        std::thread::scope(|scope| {
            for round in 0..200 {
                saver.queue(&[("tab", Value::from(round)), ("other", Value::from(true))]);
                scope.spawn(|| saver.flush());
            }
        });
        assert_eq!(saver.flush(), None, "nothing left behind");
        let reloaded = Settings::load_from(&path);
        assert_eq!(reloaded.get("tab"), Some(&Value::from(199)));
        assert!(reloaded.get_bool("other"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_save_that_failed_goes_with_the_next_one() {
        let path = temp_path("failed");
        let folder = path.parent().unwrap();
        // A file where the folder belongs.
        std::fs::write(folder, "").unwrap();
        let saver = Saver::new(path.clone());
        saver.queue(&[("tab", Value::from(1)), ("other", Value::from(true))]);
        saver.flush();
        std::fs::remove_file(folder).unwrap();
        saver.queue(&[("tab", Value::from(2))]);
        saver.flush();
        let reloaded = Settings::load_from(&path);
        assert_eq!(reloaded.get("tab"), Some(&Value::from(2)));
        assert!(reloaded.get_bool("other"));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_takes_no_new_file_still_saves() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_path("closed");
        let folder = path.parent().unwrap();
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        Settings::default().save_to(&path, "appearance_mode", Value::from("Dark"));
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(Settings::load_from(&path).appearance_mode(), "Dark");
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn a_save_replaces_the_file_and_leaves_nothing_beside_it() {
        let path = temp_path("replace");
        let mut settings = Settings::default();
        settings.save_to(&path, "appearance_mode", Value::from("Dark"));
        settings.save_to(&path, "appearance_mode", Value::from("Light"));
        let folder = path.parent().unwrap();
        let names: Vec<_> = std::fs::read_dir(folder).unwrap().flatten().map(|entry| entry.file_name()).collect();
        assert_eq!(names, ["settings.json"]);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_settings_file_stays_a_link() {
        let path = temp_path("link");
        let folder = path.parent().unwrap();
        std::fs::create_dir_all(folder).unwrap();
        let real = folder.join("dotfiles.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        Settings::default().save_to(&path, "appearance_mode", Value::from("Dark"));
        assert!(path.symlink_metadata().unwrap().is_symlink());
        assert_eq!(Settings::load_from(&real).appearance_mode(), "Dark");
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn unreadable_file_is_empty() {
        let path = temp_path("garbage");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[1, 2").unwrap();
        assert!(Settings::load_from(&path).get("appearance_mode").is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
