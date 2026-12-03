use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime},
};
use tauri::{Emitter, Manager, PhysicalPosition};
use tauri_plugin_dialog::DialogExt;

mod system_controls;

#[derive(Serialize)]
struct Metrics {
    cpu_percent: Option<f64>,
    gpu_percent: Option<f64>,
    storage_percent: Option<f64>,
    storage_used_gb: Option<f64>,
    storage_total_gb: Option<f64>,
    disk_read_bytes_sec: Option<f64>,
    disk_write_bytes_sec: Option<f64>,
    fps: Option<f64>,
}

fn mangohud_log_directory() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("MangoHud")
}

fn ensure_mangohud_log_directory() -> Result<(), String> {
    let directory = mangohud_log_directory();
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not prepare MangoHud log folder: {error}"))?;
    Ok(())
}

#[tauri::command]
fn get_mangohud_log_directory() -> String {
    mangohud_log_directory().to_string_lossy().into_owned()
}

fn recent_mangohud_fps() -> Option<f64> {
    let directory = mangohud_log_directory();
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(8))?;
    let latest = fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_string_lossy();
            if path.extension().and_then(|extension| extension.to_str()) != Some("csv")
                || name.ends_with("_summary.csv")
            {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            (modified >= cutoff).then_some((modified, path))
        })
        .max_by_key(|(modified, _)| *modified)?
        .1;

    // MangoHud appends one sample per log interval. Read only the tail so a
    // long game session does not make each metrics poll reread its full log.
    const MAX_TAIL_BYTES: u64 = 64 * 1024;
    let mut file = fs::File::open(latest).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(MAX_TAIL_BYTES)))
        .ok()?;
    let mut tail = Vec::with_capacity(length.min(MAX_TAIL_BYTES) as usize);
    file.read_to_end(&mut tail).ok()?;
    String::from_utf8_lossy(&tail)
        .lines()
        .rev()
        .filter_map(|line| {
            let value = line.split(',').next()?.trim().trim_matches('"').parse::<f64>().ok()?;
            (value.is_finite() && value >= 0.0).then_some(value)
        })
        .next()
}

fn disk_io_counters() -> Option<(u64, u64)> {
    let contents = fs::read_to_string("/proc/diskstats").ok()?;
    let (mut read_sectors, mut written_sectors) = (0_u64, 0_u64);
    for line in contents.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 14 {
            continue;
        }
        let (major, minor, name) = (fields[0], fields[1], fields[2]);
        if name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("zram")
            || name.starts_with("dm-")
            || name.starts_with("md")
            || Path::new("/sys/dev/block")
                .join(format!("{major}:{minor}/partition"))
                .exists()
        {
            continue;
        }
        read_sectors += fields[5].parse::<u64>().ok()?;
        written_sectors += fields[9].parse::<u64>().ok()?;
    }
    Some((read_sectors * 512, written_sectors * 512))
}

fn disk_io_rates() -> (Option<f64>, Option<f64>) {
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    static PREVIOUS: OnceLock<Mutex<Option<(Instant, u64, u64)>>> = OnceLock::new();
    let current = disk_io_counters();
    let Some((read_bytes, written_bytes)) = current else {
        return (None, None);
    };
    let now = Instant::now();
    let previous = PREVIOUS.get_or_init(|| Mutex::new(None));
    let mut previous = previous.lock().unwrap_or_else(|error| error.into_inner());
    let rates = previous.as_ref().and_then(|(at, old_read, old_written)| {
        let elapsed = now.duration_since(*at).as_secs_f64();
        (elapsed > 0.0).then(|| {
            (
                read_bytes.saturating_sub(*old_read) as f64 / elapsed,
                written_bytes.saturating_sub(*old_written) as f64 / elapsed,
            )
        })
    });
    *previous = Some((now, read_bytes, written_bytes));
    rates.map_or((None, None), |(read, written)| (Some(read), Some(written)))
}

fn cpu_counters() -> Option<(u64, u64)> {
    let line = fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .next()?
        .to_owned();
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    if values.len() < 4 {
        return None;
    }
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    Some((values.iter().sum(), idle))
}

fn gpu_usage() -> Option<f64> {
    let roots = ["/sys/class/drm"];
    for root in roots {
        let entries = fs::read_dir(root).ok()?;
        for entry in entries.flatten() {
            let path = entry.path().join("device/gpu_busy_percent");
            if let Ok(value) = fs::read_to_string(path) {
                if let Ok(percent) = value.trim().parse::<f64>() {
                    return Some(percent.clamp(0.0, 100.0));
                }
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn storage_usage() -> Option<(f64, f64, f64)> {
    use std::ffi::CString;
    let path = CString::new("/").ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let total = (stat.f_blocks as f64 * stat.f_frsize as f64) / 1_000_000_000.0;
    let free = (stat.f_bavail as f64 * stat.f_frsize as f64) / 1_000_000_000.0;
    if total <= 0.0 {
        return None;
    }
    let used = total - free;
    Some(((used / total * 100.0).clamp(0.0, 100.0), used, total))
}

#[cfg(not(target_os = "linux"))]
fn storage_usage() -> Option<(f64, f64, f64)> {
    None
}

#[tauri::command]
async fn read_metrics() -> Metrics {
    let before = cpu_counters();
    std::thread::sleep(std::time::Duration::from_millis(120));
    let after = cpu_counters();
    let cpu_percent = before
        .zip(after)
        .and_then(|((total_a, idle_a), (total_b, idle_b))| {
            let total = total_b.checked_sub(total_a)?;
            let idle = idle_b.checked_sub(idle_a)?;
            if total == 0 {
                None
            } else {
                Some(((total - idle) as f64 / total as f64 * 100.0).clamp(0.0, 100.0))
            }
        });
    let storage = storage_usage();
    let (disk_read_bytes_sec, disk_write_bytes_sec) = disk_io_rates();
    Metrics {
        cpu_percent,
        gpu_percent: gpu_usage(),
        storage_percent: storage.map(|v| v.0),
        storage_used_gb: storage.map(|v| v.1),
        storage_total_gb: storage.map(|v| v.2),
        disk_read_bytes_sec,
        disk_write_bytes_sec,
        fps: recent_mangohud_fps(),
    }
}

fn application_directories() -> Vec<std::path::PathBuf> {
    let mut data_dirs = Vec::new();

    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        data_dirs.push(std::path::PathBuf::from(data_home));
    } else if let Some(home) = std::env::var_os("HOME") {
        data_dirs.push(std::path::PathBuf::from(home).join(".local/share"));
    }

    let system_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    data_dirs.extend(std::env::split_paths(&system_dirs));
    data_dirs
        .into_iter()
        .map(|directory| directory.join("applications"))
        .collect()
}

fn collect_desktop_files(directory: &Path, depth: usize, files: &mut Vec<std::path::PathBuf>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_desktop_files(&path, depth + 1, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "desktop")
        {
            files.push(path);
        }
    }
}

#[derive(Serialize)]
struct InstalledApplication {
    desktop_id: String,
    name: String,
    icon: Option<String>,
    desktop_path: String,
    command: String,
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        output.push(TABLE[(a >> 2) as usize] as char);
        output.push(TABLE[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        output.push(if chunk.len() > 1 { TABLE[(((b & 15) << 2) | (c >> 6)) as usize] as char } else { '=' });
        output.push(if chunk.len() > 2 { TABLE[(c & 63) as usize] as char } else { '=' });
    }
    output
}

fn resolve_icon(icon: &str) -> Option<String> {
    let direct = Path::new(icon);
    let mut candidates = Vec::new();
    if direct.is_absolute() { candidates.push(direct.to_path_buf()); }
    let dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    let mut roots = vec![std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from).unwrap_or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default().join(".local/share"))];
    roots.extend(std::env::split_paths(&dirs));
    for root in roots {
        for theme in ["hicolor", "Adwaita", "breeze"] {
            for size in ["scalable/apps", "256x256/apps", "128x128/apps", "96x96/apps", "64x64/apps", "48x48/apps", "32x32/apps"] {
                for extension in ["svg", "png", "xpm"] {
                    candidates.push(root.join("icons").join(theme).join(size).join(format!("{icon}.{extension}")));
                }
            }
        }
        for extension in ["png", "svg", "xpm"] { candidates.push(root.join("pixmaps").join(format!("{icon}.{extension}"))); }
    }
    for path in candidates {
        let Ok(bytes) = fs::read(&path) else { continue };
        let mime = match path.extension().and_then(|value| value.to_str()) { Some("svg") => "image/svg+xml", Some("xpm") => "image/x-xpixmap", _ => "image/png" };
        return Some(format!("data:{mime};base64,{}", base64(&bytes)));
    }
    None
}

fn desktop_application(path: &Path) -> Option<InstalledApplication> {
    let contents = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut name = None;
    let mut icon = None;
    let mut command = None;
    let mut hidden = false;
    for line in contents.lines() {
        if line.starts_with('[') { in_entry = line == "[Desktop Entry]"; continue; }
        if !in_entry { continue; }
        if let Some(value) = line.strip_prefix("Name=") { if name.is_none() { name = Some(value.to_owned()); } }
        if let Some(value) = line.strip_prefix("Icon=") { icon = Some(value.to_owned()); }
        if let Some(value) = line.strip_prefix("Exec=") { command = Some(value.to_owned()); }
        if line == "NoDisplay=true" || line == "Hidden=true" { hidden = true; }
    }
    if hidden { return None; }
    Some(InstalledApplication {
        desktop_id: path.file_name()?.to_str()?.to_owned(),
        name: name.filter(|value| !value.is_empty()).unwrap_or_else(|| path.file_stem().and_then(|value| value.to_str()).unwrap_or("Application").replace(['-', '_'], " ")),
        icon: icon.and_then(|value| resolve_icon(&value)),
        desktop_path: path.to_string_lossy().into_owned(),
        command: command.unwrap_or_default(),
    })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct AppPreferences {
    initialized: bool,
    theme: String,
    visual_style: String,
    accent_color: String,
    visible_gauges: Vec<String>,
    compact_gauge_mode: bool,
    sound_enabled: bool,
    sound_volume: u8,
    long_press_duration_ms: u16,
    power_enabled: bool,
    confirm_power_actions: bool,
    start_screen: String,
    window_width: u32,
    window_height: u32,
    launcher_app_ids: Vec<String>,
    launch_at_startup: bool,
    touchscreen_monitor: String,
}

impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            initialized: false,
            theme: "dark".into(),
            visual_style: "glossy".into(),
            accent_color: "blue".into(),
            visible_gauges: vec!["cpu".into(), "gpu".into(), "disk".into()],
            compact_gauge_mode: false,
            sound_enabled: true,
            sound_volume: 65,
            long_press_duration_ms: 560,
            power_enabled: false,
            confirm_power_actions: true,
            start_screen: "deck".into(),
            window_width: 1024,
            window_height: 600,
            launcher_app_ids: Vec::new(),
            launch_at_startup: false,
            touchscreen_monitor: String::new(),
        }
    }
}

fn preferences_file(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|directory| directory.join("preferences.json"))
        .map_err(|error| format!("Could not find the app settings folder: {error}"))
}

fn read_preferences(app: &tauri::AppHandle) -> Result<AppPreferences, String> {
    let path = preferences_file(app)?;
    match fs::read_to_string(path) {
        Ok(contents) => serde_json::from_str(&contents)
            .map_err(|error| format!("Could not read app settings: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(AppPreferences::default()),
        Err(error) => Err(format!("Could not read app settings: {error}")),
    }
}

fn show_window_on_primary_monitor(window: &tauri::WebviewWindow) {
    let Ok(Some(monitor)) = window.primary_monitor() else {
        return;
    };
    let position = monitor.position();
    let _ = window.set_fullscreen_on_monitor(PhysicalPosition::new(position.x as f64, position.y as f64));
}

#[derive(Serialize)]
struct DisplayOption {
    id: String,
    label: String,
    is_primary: bool,
}

fn display_id(monitor: &tauri::Monitor) -> String {
    let position = monitor.position();
    let size = monitor.size();
    format!("{}@{},{}:{}x{}", monitor.name().map(String::as_str).unwrap_or("Display"), position.x, position.y, size.width, size.height)
}

#[tauri::command]
fn list_display_options(app: tauri::AppHandle) -> Result<Vec<DisplayOption>, String> {
    let monitors = app.available_monitors().map_err(|error| format!("Could not list displays: {error}"))?;
    let primary_id = app.primary_monitor().ok().flatten().as_ref().map(display_id);
    let mut options: Vec<_> = monitors.into_iter().map(|monitor| {
        let id = display_id(&monitor);
        let size = monitor.size();
        let name = monitor.name().map(String::as_str).unwrap_or("Display");
        let is_primary = primary_id.as_deref() == Some(id.as_str());
        let label = format!("{name} · {} × {}{}", size.width, size.height, if is_primary { " · Primary" } else { "" });
        (is_primary, size.width as u64 * size.height as u64, DisplayOption { id, label, is_primary })
    }).collect();
    options.sort_by_key(|(is_primary, area, _)| (*is_primary, *area));
    Ok(options.into_iter().map(|(_, _, option)| option).collect())
}

fn apply_main_display(window: &tauri::WebviewWindow, requested_id: &str) {
    let Ok(monitors) = window.available_monitors() else { return; };
    let Ok(primary) = window.primary_monitor() else { return; };
    let primary_id = primary.as_ref().map(display_id);
    let selected = monitors.iter().find(|monitor| display_id(monitor) == requested_id)
        .or_else(|| monitors.iter().filter(|monitor| Some(display_id(monitor)) != primary_id)
            .min_by_key(|monitor| monitor.size().width as u64 * monitor.size().height as u64))
        .or(primary.as_ref());
    let Some(monitor) = selected else { return; };
    let position = monitor.position();
    let _ = window.set_decorations(false);
    let _ = window.set_always_on_bottom(true);
    let _ = window.set_fullscreen_on_monitor(PhysicalPosition::new(position.x as f64, position.y as f64));
}

#[cfg(target_os = "linux")]
fn update_session_autostart(enabled: bool) -> Result<(), String> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config")))
        .ok_or("Could not find the user config directory")?;
    let directory = config_dir.join("autostart");
    let entry = directory.join("dev.ctrlboard.app.desktop");
    if !enabled {
        return match fs::remove_file(entry) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("Could not disable startup launch: {error}")),
        };
    }
    let executable = std::env::current_exe().map_err(|error| format!("Could not locate Ctrlboard: {error}"))?;
    let escaped_executable = executable.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        .replace('`', "\\`")
        .replace('%', "%%");
    fs::create_dir_all(&directory).map_err(|error| format!("Could not create the startup folder: {error}"))?;
    let contents = format!("[Desktop Entry]\nType=Application\nName=Ctrlboard\nExec=\"{escaped_executable}\"\nX-GNOME-Autostart-enabled=true\n");
    fs::write(&entry, contents).map_err(|error| format!("Could not enable startup launch: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&entry, fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn find_kwin_script_package(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let bundled = app.path().resource_dir()
        .map(|directory| directory.join("kwin/open-on-primary"))
        .ok();
    let development = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../integrations/kwin/open-on-primary");
    [bundled, Some(development)]
        .into_iter()
        .flatten()
        .find(|directory| directory.join("metadata.json").is_file()
            && directory.join("contents/code/main.js").is_file())
        .ok_or_else(|| "The KWin window placement script was not included with this Ctrlboard build.".to_owned())
}

#[cfg(target_os = "linux")]
fn run_first_available(programs: &[&str], arguments: &[String]) -> Result<std::process::Output, String> {
    let mut last_error = None;
    for program in programs {
        match std::process::Command::new(program).args(arguments).output() {
            Ok(output) => return Ok(output),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => last_error = Some(error),
            Err(error) => return Err(format!("Could not run {program}: {error}")),
        }
    }
    Err(format!("Could not find a required KDE command: {}", last_error.unwrap_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))))
}

#[cfg(target_os = "linux")]
#[tauri::command]
fn install_kwin_window_placement(app: tauri::AppHandle) -> Result<String, String> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_lowercase();
    if !desktop.split(':').any(|name| name == "kde") {
        return Err("This helper requires a KDE Plasma session running KWin.".into());
    }
    let package = find_kwin_script_package(&app)?;
    let package = package.to_string_lossy().into_owned();
    let tool_args = vec!["--type".into(), "KWin/Script".into(), "--show".into(), "open-on-primary".into()];
    let installed = run_first_available(&["kpackagetool6", "kpackagetool5"], &tool_args)?;
    let action = if installed.status.success() { "--upgrade" } else { "--install" };
    let install_args = vec!["--type".into(), "KWin/Script".into(), action.into(), package];
    let result = run_first_available(&["kpackagetool6", "kpackagetool5"], &install_args)?;
    if !result.status.success() {
        let details = String::from_utf8_lossy(&result.stderr).trim().to_owned();
        let details = if details.is_empty() { String::from_utf8_lossy(&result.stdout).trim().to_owned() } else { details };
        return Err(format!("Could not install the KWin window placement script{}", if details.is_empty() { String::new() } else { format!(": {details}") }));
    }

    let config_args = vec!["--file".into(), "kwinrc".into(), "--group".into(), "Plugins".into(), "--key".into(), "open-on-primaryEnabled".into(), "true".into()];
    let config = run_first_available(&["kwriteconfig6", "kwriteconfig5"], &config_args)?;
    if !config.status.success() {
        return Err("The script was installed, but KDE could not enable it. Enable Open Windows on Primary Screen in System Settings → Window Management → KWin Scripts.".into());
    }
    let reconfigure_args = vec!["org.kde.KWin".into(), "/KWin".into(), "reconfigure".into()];
    let reconfigured = run_first_available(&["qdbus6", "qdbus-qt6", "qdbus"], &reconfigure_args)?;
    if !reconfigured.status.success() {
        return Err("The script was installed and enabled. Log out and back in to activate it, or enable it in System Settings → Window Management → KWin Scripts.".into());
    }
    Ok("Window placement helper installed and enabled. New normal windows will open on the primary display.".into())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
fn install_kwin_window_placement(_app: tauri::AppHandle) -> Result<String, String> {
    Err("The window placement helper is available for KDE Plasma on Linux.".into())
}

#[tauri::command]
async fn pick_launcher_desktop_file(window: tauri::Window, app: tauri::AppHandle) -> Result<Option<String>, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    app.dialog().file()
        .set_parent(&window)
        .set_title("Choose an application to add")
        .set_directory("/usr/share/applications")
        .add_filter("Linux application launchers", &["desktop"])
        .pick_file(move |path| { let _ = sender.send(path); });
    let path = tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await.map_err(|error| format!("Application picker task failed: {error}"))?
        .map_err(|error| format!("Application picker closed unexpectedly: {error}"))?;
    path.map(|path| path.into_path().map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| format!("Invalid application path: {error}"))).transpose()
}

#[tauri::command]
fn load_app_preferences(app: tauri::AppHandle) -> Result<AppPreferences, String> {
    let preferences = read_preferences(&app)?;
    if preferences.visible_gauges.iter().any(|gauge| gauge == "fps") {
        ensure_mangohud_log_directory()?;
    }
    Ok(preferences)
}

#[tauri::command]
fn save_app_preferences(app: tauri::AppHandle, preferences: AppPreferences) -> Result<(), String> {
    if !["light", "dark", "contrast"].contains(&preferences.theme.as_str()) {
        return Err("Unknown appearance mode".into());
    }
    if !["glossy", "flat"].contains(&preferences.visual_style.as_str()) {
        return Err("Unknown visual style".into());
    }
    if !["system", "blue", "teal", "green", "amber", "orange", "red", "pink", "purple", "slate"].contains(&preferences.accent_color.as_str()) {
        return Err("Unknown accent color".into());
    }
    if preferences.visible_gauges.is_empty() || preferences.visible_gauges.len() > 4 {
        return Err("Select at least one gauge".into());
    }
    if preferences.visible_gauges.iter().any(|gauge| !["fps", "cpu", "gpu", "disk"].contains(&gauge.as_str())) {
        return Err("Unknown gauge".into());
    }
    let unique_gauges: std::collections::HashSet<_> = preferences.visible_gauges.iter().collect();
    if unique_gauges.len() != preferences.visible_gauges.len() {
        return Err("Visible gauges must be unique".into());
    }
    if preferences.visible_gauges.iter().any(|gauge| gauge == "fps") {
        ensure_mangohud_log_directory()?;
    }
    if !["deck", "gauges", "controls"].contains(&preferences.start_screen.as_str()) {
        return Err("Unknown startup screen".into());
    }
    if preferences.sound_volume > 100
        || !(300..=1200).contains(&preferences.long_press_duration_ms)
        || !(640..=3840).contains(&preferences.window_width)
        || !(420..=2160).contains(&preferences.window_height)
        || preferences.launcher_app_ids.len() > 12
    {
        return Err("One or more settings are outside the supported range".into());
    }
    let unique_ids: std::collections::HashSet<_> = preferences.launcher_app_ids.iter().collect();
    if unique_ids.len() != preferences.launcher_app_ids.len() {
        return Err("Launcher applications must be unique".into());
    }
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let path = preferences_file(&app)?;
    let directory = path.parent().ok_or("Invalid app settings path")?;
    fs::create_dir_all(directory).map_err(|error| format!("Could not create app settings folder: {error}"))?;
    let temporary = path.with_extension("json.tmp");
    let contents = serde_json::to_vec_pretty(&preferences)
        .map_err(|error| format!("Could not encode app settings: {error}"))?;
    fs::write(&temporary, contents).map_err(|error| format!("Could not save app settings: {error}"))?;
    fs::rename(&temporary, &path).map_err(|error| format!("Could not update app settings: {error}"))?;
    #[cfg(target_os = "linux")]
    if !tauri::is_dev() || !preferences.launch_at_startup {
        update_session_autostart(preferences.launch_at_startup)?;
    }
    if let Some(window) = app.get_webview_window("main") {
        apply_main_display(&window, &preferences.touchscreen_monitor);
    }
    app.emit("preferences-updated", preferences)
        .map_err(|error| format!("Could not notify the app about new settings: {error}"))
}

#[tauri::command]
fn open_settings_window(app: tauri::AppHandle, section: Option<String>) -> Result<(), String> {
    if section.as_deref().is_some_and(|value| {
        !["appearance", "feedback", "controls", "gauges", "launcher", "display", "about"].contains(&value)
    }) {
        return Err("Unknown settings section".into());
    }
    if let Some(window) = app.get_webview_window("settings") {
        show_window_on_primary_monitor(&window);
        let _ = window.show();
        let _ = window.set_focus();
        if let Some(section) = section {
            app.emit_to("settings", "settings-navigate", section)
                .map_err(|error| format!("Could not navigate to settings section: {error}"))?;
        }
        return Ok(());
    }
    let url = section.map_or_else(
        || "index.html?window=settings".to_owned(),
        |section| format!("index.html?window=settings&section={section}"),
    );
    tauri::WebviewWindowBuilder::new(
        &app,
        "settings",
        tauri::WebviewUrl::App(url.into()),
    )
    .title("Ctrlboard Settings")
    .inner_size(980.0, 720.0)
    .min_inner_size(720.0, 540.0)
    .resizable(true)
    .build()
    .map(|window| {
        show_window_on_primary_monitor(&window);
    })
    .map_err(|error| format!("Could not open settings: {error}"))
}

#[tauri::command]
fn set_main_window_size(app: tauri::AppHandle, width: u32, height: u32) -> Result<(), String> {
    if !(640..=3840).contains(&width) || !(420..=2160).contains(&height) {
        return Err("Window size must be between 640×420 and 3840×2160".into());
    }
    let window = app.get_webview_window("main").ok_or("Main window is not open")?;
    window.set_size(tauri::LogicalSize::new(width as f64, height as f64))
        .map_err(|error| format!("Could not resize the main window: {error}"))
}

#[tauri::command]
fn list_applications() -> Vec<InstalledApplication> {
    let mut files = Vec::new();
    for directory in application_directories() {
        collect_desktop_files(&directory, 0, &mut files);
    }
    files.sort();
    files.dedup();
    files.into_iter().filter_map(|path| desktop_application(&path)).collect()
}

#[cfg(target_os = "linux")]
fn unescape_systemd_value(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix("$'").and_then(|value| value.strip_suffix('\'')) else {
        return raw.to_owned();
    };
    let bytes = inner.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'\\' || index + 1 >= bytes.len() {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        index += 1;
        match bytes[index] {
            b'a' => { decoded.push(0x07); index += 1; }
            b'b' => { decoded.push(0x08); index += 1; }
            b'e' | b'E' => { decoded.push(0x1b); index += 1; }
            b'f' => { decoded.push(0x0c); index += 1; }
            b'n' => { decoded.push(b'\n'); index += 1; }
            b'r' => { decoded.push(b'\r'); index += 1; }
            b't' => { decoded.push(b'\t'); index += 1; }
            b'v' => { decoded.push(0x0b); index += 1; }
            b'\\' => { decoded.push(b'\\'); index += 1; }
            b'\'' => { decoded.push(b'\''); index += 1; }
            b'"' => { decoded.push(b'"'); index += 1; }
            b'x' if index + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[index + 1..index + 3]) {
                    if let Ok(byte) = u8::from_str_radix(hex, 16) {
                        decoded.push(byte);
                        index += 3;
                        continue;
                    }
                }
                decoded.push(b'x');
                index += 1;
            }
            byte @ b'0'..=b'7' => {
                let mut value = byte - b'0';
                let mut count = 1;
                while count < 3 && index + count < bytes.len() {
                    let next = bytes[index + count];
                    if !(b'0'..=b'7').contains(&next) {
                        break;
                    }
                    value = value.saturating_mul(8).saturating_add(next - b'0');
                    count += 1;
                }
                decoded.push(value);
                index += count;
            }
            other => {
                decoded.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(target_os = "linux")]
fn parse_systemd_environment(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let (key, raw_value) = line.split_once('=')?;
            if key.is_empty() || key.contains('\0') {
                return None;
            }
            Some((key.to_owned(), unescape_systemd_value(raw_value)))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn resolve_missing_session_env<F>(
    systemd_output: Option<&str>,
    is_missing: F,
    wayland_socket_exists: bool,
) -> Vec<(String, String)>
where
    F: Fn(&str) -> bool,
{
    let mut env = Vec::new();
    let mut has_wayland = !is_missing("WAYLAND_DISPLAY");

    if let Some(text) = systemd_output {
        for (key, value) in parse_systemd_environment(text) {
            if value.is_empty() {
                continue;
            }
            if key == "WAYLAND_DISPLAY" {
                has_wayland = true;
            }
            if is_missing(&key) {
                env.push((key, value));
            }
        }
    }

    if !has_wayland && wayland_socket_exists {
        env.push(("WAYLAND_DISPLAY".into(), "wayland-0".into()));
    }

    env
}

#[cfg(target_os = "linux")]
fn desktop_session_environment() -> Vec<(String, String)> {
    let systemd_output = std::process::Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());

    let wayland_socket_exists = std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|runtime_dir| Path::new(&runtime_dir).join("wayland-0").exists());

    resolve_missing_session_env(
        systemd_output.as_deref(),
        |key| std::env::var_os(key).is_none_or(|existing| existing.is_empty()),
        wayland_socket_exists,
    )
}

pub(crate) fn spawn_desktop_command(mut command: std::process::Command) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    command.envs(desktop_session_environment());
    let mut child = command.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn launch_application_blocking(desktop_id: String) -> Result<(), String> {
    if desktop_id.contains('/') || !desktop_id.ends_with(".desktop") {
        return Err("Invalid application id".into());
    }
    let application = application_directories()
        .into_iter()
        .find_map(|directory| {
            let mut files = Vec::new();
            collect_desktop_files(&directory, 0, &mut files);
            files.into_iter().find(|path| {
                path.file_name().and_then(|name| name.to_str()) == Some(desktop_id.as_str())
            })
        })
        .ok_or_else(|| "Application not found".to_owned())?;

    let mut command = std::process::Command::new("gio");
    command.arg("launch").arg(application);
    spawn_desktop_command(command).map_err(|error| format!("Could not launch application: {error}"))
}

#[tauri::command]
async fn launch_application(desktop_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || launch_application_blocking(desktop_id))
        .await
        .map_err(|error| format!("Application launch task failed: {error}"))?
}

fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
}

fn current_session_id() -> Result<String, String> {
    let loginctl = std::process::Command::new("loginctl")
        .args(["show-session", "auto", "--property=Id", "--value"])
        .output();
    if let Ok(output) = loginctl {
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if output.status.success() && is_valid_session_id(&id) {
            return Ok(id);
        }
    }

    if let Ok(id) = std::env::var("XDG_SESSION_ID") {
        if is_valid_session_id(&id) {
            return Ok(id);
        }
    }

    Err("Could not determine the current desktop session from logind".to_owned())
}

fn run_system_action_blocking(action: String) -> Result<(), String> {
    let (program, arguments): (&str, Vec<String>) = match action.as_str() {
        "lock" => (
            "loginctl",
            vec!["lock-session".into(), current_session_id()?],
        ),
        "logout" => (
            "loginctl",
            vec!["terminate-session".into(), current_session_id()?],
        ),
        "shutdown" => ("systemctl", vec!["poweroff".into()]),
        "restart" => ("systemctl", vec!["reboot".into()]),
        _ => return Err("Unsupported system action".into()),
    };

    let output = std::process::Command::new(program)
        .args(arguments)
        .output()
        .map_err(|error| format!("Could not start {program}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let details = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if details.is_empty() {
            format!("{program} exited with {}", output.status)
        } else {
            details
        })
    }
}

#[tauri::command]
async fn run_system_action(action: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || run_system_action_blocking(action))
        .await
        .map_err(|error| format!("System action task failed: {error}"))?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            if let Some(window) = app.get_webview_window("main") {
                let preferences = read_preferences(app.handle()).unwrap_or_default();
                #[cfg(target_os = "linux")]
                let _ = window.set_focusable(false);
                let _ = window.set_size(tauri::LogicalSize::new(
                    preferences.window_width as f64,
                    preferences.window_height as f64,
                ));
                apply_main_display(&window, &preferences.touchscreen_monitor);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            read_metrics,
            get_mangohud_log_directory,
            list_applications,
            launch_application,
            load_app_preferences,
            save_app_preferences,
            list_display_options,
            install_kwin_window_placement,
            pick_launcher_desktop_file,
            open_settings_window,
            set_main_window_size,
            run_system_action,
            system_controls::read_system_controls,
            system_controls::set_audio_volume,
            system_controls::set_audio_muted,
            system_controls::control_media_player,
            system_controls::read_application_volumes,
            system_controls::set_application_volume,
            system_controls::open_system_settings,
            system_controls::set_display_brightness,
            system_controls::set_default_audio_output,
            system_controls::set_keyboard_layout
        ])
        .run(tauri::generate_context!())
        .expect("error while running Ctrlboard");
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{parse_systemd_environment, resolve_missing_session_env};

    #[test]
    fn parses_plain_and_escaped_systemd_environment_entries() {
        let input = "\
DISPLAY=:0
WAYLAND_DISPLAY=wayland-0
XAUTHORITY=/run/user/1000/xauth_tvnEiZ
SESSION_MANAGER=local/unix:@/tmp/.ICE-unix/3138,unix/unix:/tmp/.ICE-unix/3138
LESSOPEN=$'||/usr/bin/lesspipe.sh %s'
ESCAPED=$'line1\\nline2\\t\\'quoted\\'\\\\slash\\x21\\040end'
EMPTY=
INVALID_NO_EQUALS
=missing_key
";
        let parsed = parse_systemd_environment(input);
        assert_eq!(
            parsed,
            vec![
                ("DISPLAY".to_owned(), ":0".to_owned()),
                ("WAYLAND_DISPLAY".to_owned(), "wayland-0".to_owned()),
                (
                    "XAUTHORITY".to_owned(),
                    "/run/user/1000/xauth_tvnEiZ".to_owned()
                ),
                (
                    "SESSION_MANAGER".to_owned(),
                    "local/unix:@/tmp/.ICE-unix/3138,unix/unix:/tmp/.ICE-unix/3138".to_owned()
                ),
                ("LESSOPEN".to_owned(), "||/usr/bin/lesspipe.sh %s".to_owned()),
                (
                    "ESCAPED".to_owned(),
                    "line1\nline2\t'quoted'\\slash! end".to_owned()
                ),
                ("EMPTY".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn hydrates_only_missing_variables_and_falls_back_to_wayland_socket() {
        let systemd = "DISPLAY=:0\nWAYLAND_DISPLAY=wayland-0\nXAUTHORITY=/run/user/1000/xauth_abc\nPATH=/usr/bin\nEMPTY=\n";
        let resolved = resolve_missing_session_env(
            Some(systemd),
            |key| matches!(key, "DISPLAY" | "WAYLAND_DISPLAY" | "XAUTHORITY" | "EMPTY"),
            true,
        );
        assert_eq!(
            resolved,
            vec![
                ("DISPLAY".to_owned(), ":0".to_owned()),
                ("WAYLAND_DISPLAY".to_owned(), "wayland-0".to_owned()),
                (
                    "XAUTHORITY".to_owned(),
                    "/run/user/1000/xauth_abc".to_owned()
                ),
            ]
        );

        let fallback = resolve_missing_session_env(None, |_| true, true);
        assert_eq!(
            fallback,
            vec![("WAYLAND_DISPLAY".to_owned(), "wayland-0".to_owned())]
        );
    }
}
