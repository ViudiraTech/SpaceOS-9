/*
 *
 *       user/desktop/src/desktop_entries.rs
 *       Freedesktop .desktop entry parser, built-in app registry and live hot-reload fingerprint
 *
 *       2026/11/22 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Discovers installed applications from built-in SPUI applets and standard
//! Freedesktop `.desktop` files under `/usr/share/applications/` and
//! `~/.local/share/applications/`, so packaged apps appear automatically on
//! installation and disappear on removal.

use crate::icons::Icon;
use spui_ui::launch::resolve_binary;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const SYSTEM_APPLICATIONS_DIR: &str = "/usr/share/applications";
pub const APPS_RELOAD_STAMP: &str = "/run/spui-apps.stamp";

/// A `[Desktop Action]`: something an application can be opened with.
#[derive(Clone, Debug)]
pub struct AppAction {
    pub id: String,
    pub name: String,
    pub keywords: String,
    pub icon: Option<Icon>,
    pub exec: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ResolvedApp {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub keywords: String,
    pub icon: Icon,
    icon_key: Option<String>,
    pub sprite: Option<std::sync::Arc<crate::draw::Sprite>>,
    /// Program path followed by its fixed arguments.
    pub exec: Vec<String>,
    pub actions: Vec<AppAction>,
    pub desktop_shortcut: bool,
    /// Position in application lists; entries without one sort last.
    pub order: u32,
}

fn parse_exec_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {
                if ch == '\\' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    cur.push(ch);
                }
            }
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            None if ch == '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
        .into_iter()
        .filter(|tok| {
            !matches!(
                tok.as_str(),
                "%u" | "%U"
                    | "%f"
                    | "%F"
                    | "%i"
                    | "%c"
                    | "%k"
                    | "%d"
                    | "%D"
                    | "%n"
                    | "%N"
                    | "%v"
                    | "%m"
            )
        })
        .collect()
}

fn icon_from_desktop_key(raw: &str) -> Icon {
    let key = raw.trim();
    if let Some(icon) = Icon::from_prop_name(key) {
        return icon;
    }
    match key.to_ascii_lowercase().as_str() {
        "store" | "space-store" | "system-software-install" => Icon::Store,
        "store-check" | "system-software-update" => Icon::StoreCheck,
        "browser" | "space-browser" | "web-browser" => Icon::Browser,
        "shield" | "dialog-password" | "security-high" => Icon::Shield,
        "utilities-terminal" | "terminal" => Icon::Terminal,
        "system-file-manager" | "files" => Icon::Files,
        "accessories-text-editor" | "editor" => Icon::Editor,
        "document"
        | "space-editor"
        | "x-office-document"
        | "application-vnd.openxmlformats-officedocument.wordprocessingml.document" => {
            Icon::Document
        }
        "preferences-system" | "settings" => Icon::Settings,
        "utilities-system-monitor" | "monitor" => Icon::Monitor,
        "accessories-calculator" | "calculator" => Icon::Calculator,
        "gwenview" | "image-viewer" => Icon::ImageViewer,
        "audio-x-generic" | "multimedia-player" | "music" => Icon::Music,
        "help-browser" | "help" => Icon::Help,
        "preferences-desktop-theme" | "preferences-desktop-theme-global" => Icon::Appearance,
        "minesweeper" => Icon::Minesweeper,
        "preferences-system-network" => Icon::Network,
        "preferences-desktop-display" => Icon::Display,
        "audio-volume-high" => Icon::Sound,
        "preferences-desktop-font" | "text-x-log" => Icon::FileText,
        "preferences-desktop" => Icon::Panel,
        "preferences-system-windows" => Icon::WindowManager,
        "preferences-desktop-keyboard" => Icon::InputDevices,
        "preferences-system-time" => Icon::DateTime,
        "help-about" => Icon::About,
        _ => Icon::Applications,
    }
}

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes"
    )
}

/// Parse one Freedesktop `[Desktop Entry]` file into a `ResolvedApp`.
/// Skips non-applications, `NoDisplay=true`/`Hidden=true`, or missing binaries
/// when `check_exec_exists` is true.
pub fn parse_desktop_entry(
    id: &str,
    content: &str,
    check_exec_exists: bool,
) -> Option<ResolvedApp> {
    let mut sections: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    let mut section = "";
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
        } else if let Some((k, v)) = line.split_once('=') {
            sections
                .entry(section)
                .or_default()
                .insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let fields = sections.remove("Desktop Entry")?;

    if fields.get("Type").map(String::as_str) != Some("Application") {
        return None;
    }
    if fields.get("NoDisplay").is_some_and(|v| parse_bool(v))
        || fields.get("Hidden").is_some_and(|v| parse_bool(v))
    {
        return None;
    }

    let exec_raw = fields.get("Exec")?;
    let mut exec = parse_exec_tokens(exec_raw);
    if exec.is_empty() {
        return None;
    }

    if check_exec_exists {
        if let Some(try_exec) = fields.get("TryExec").filter(|s| !s.is_empty()) {
            resolve_binary(try_exec)?;
        }
        let resolved = resolve_binary(&exec[0])?;
        exec[0] = resolved.to_string_lossy().into_owned();
    }

    let name = fields
        .get("Name[zh_CN]")
        .or_else(|| fields.get("Name[zh]"))
        .or_else(|| fields.get("Name"))
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.to_string());

    let subtitle = fields
        .get("Comment[zh_CN]")
        .or_else(|| fields.get("Comment[zh]"))
        .or_else(|| fields.get("Comment"))
        .or_else(|| fields.get("GenericName[zh_CN]"))
        .or_else(|| fields.get("GenericName"))
        .cloned()
        .unwrap_or_default();

    let mut kw_parts = vec![name.clone(), subtitle.clone(), id.to_string()];
    for key in [
        "Keywords[zh_CN]",
        "Keywords",
        "GenericName[zh_CN]",
        "GenericName",
        "Name",
    ] {
        if let Some(v) = fields.get(key) {
            kw_parts.push(v.replace(';', " "));
        }
    }
    let keywords = kw_parts.join(" ");

    let icon = fields
        .get("Icon")
        .map(|s| icon_from_desktop_key(s))
        .unwrap_or(Icon::Applications);
    let desktop_shortcut = fields
        .get("X-SpaceOS-DesktopShortcut")
        .is_some_and(|v| parse_bool(v));

    // The settings and tile layout refer to applications by this short name,
    // which need not match the file name.
    let id = fields
        .get("X-SpaceOS-AppId")
        .filter(|s| !s.is_empty())
        .map_or(id, String::as_str);
    let order = fields
        .get("X-SpaceOS-Order")
        .and_then(|s| s.parse().ok())
        .unwrap_or(u32::MAX);

    let actions = fields
        .get("Actions")
        .into_iter()
        .flat_map(|list| list.split(';'))
        .filter(|action| !action.is_empty())
        .filter_map(|action| {
            let fields = sections.get(format!("Desktop Action {action}").as_str())?;
            let mut exec = parse_exec_tokens(fields.get("Exec")?);
            let program = exec.first_mut()?;
            if check_exec_exists {
                *program = resolve_binary(program)?.to_string_lossy().into_owned();
            }
            Some(AppAction {
                id: action.to_string(),
                name: fields
                    .get("Name[zh_CN]")
                    .or_else(|| fields.get("Name"))?
                    .clone(),
                keywords: fields
                    .get("X-SpaceOS-Keywords")
                    .map(|k| k.replace(';', " "))
                    .unwrap_or_default(),
                icon: fields.get("Icon").map(|icon| icon_from_desktop_key(icon)),
                exec,
            })
        })
        .collect();

    Some(ResolvedApp {
        id: id.to_string(),
        name,
        subtitle,
        keywords,
        icon,
        icon_key: fields.get("Icon").cloned(),
        sprite: None,
        exec,
        actions,
        desktop_shortcut,
        order,
    })
}

fn system_applications_dir() -> PathBuf {
    if let Ok(root) = std::env::var("SPUI_SYSROOT") {
        let trimmed = root.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed.trim_end_matches('/'))
                .join(SYSTEM_APPLICATIONS_DIR.trim_start_matches('/'));
        }
    }
    PathBuf::from(SYSTEM_APPLICATIONS_DIR)
}

fn user_applications_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".local/share/applications"))
}

pub fn discover_applications() -> Vec<ResolvedApp> {
    let dirs: Vec<PathBuf> = [Some(system_applications_dir()), user_applications_dir()]
        .into_iter()
        .flatten()
        .collect();
    let mut apps = discover_applications_in(&dirs, true);
    let mut icons = BTreeMap::new();
    for app in &mut apps {
        if let Some(key) = app.icon_key.as_ref().filter(|key| Icon::from_prop_name(key).is_none()) {
            app.sprite = icons.entry(key).or_insert_with(|| crate::shell::desktop_asset(key).map(std::sync::Arc::new)).clone();
        }
    }
    apps
}

pub fn discover_applications_in(dirs: &[PathBuf], check_exec_exists: bool) -> Vec<ResolvedApp> {
    let mut from_disk: BTreeMap<String, ResolvedApp> = BTreeMap::new();

    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
            .collect();
        files.sort();
        for path in files {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let id = stem.to_string();
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(app) = parse_desktop_entry(&id, &text, check_exec_exists) {
                from_disk.insert(app.id.clone(), app);
            }
        }
    }

    let mut apps: Vec<ResolvedApp> = from_disk.into_values().collect();
    apps.sort_by_key(|app| app.order);
    apps
}

/// The applications in this source tree, as an installed system lists them.
#[cfg(test)]
pub fn bundled_apps() -> Vec<ResolvedApp> {
    let user = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut dirs = vec![user.join("browser")];
    let entries = fs::read_dir(user.join("apps")).expect("user/apps");
    dirs.extend(entries.flatten().map(|entry| entry.path()));
    discover_applications_in(&dirs, false)
}

fn hash_bytes(state: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *state ^= u64::from(b);
        *state = state.wrapping_mul(0x1000_0000_01b3);
    }
}

pub fn applications_fingerprint() -> u64 {
    let dirs: Vec<PathBuf> = [Some(system_applications_dir()), user_applications_dir()]
        .into_iter()
        .flatten()
        .collect();
    applications_fingerprint_in(&dirs, Some(Path::new(APPS_RELOAD_STAMP)))
}

pub fn applications_fingerprint_in(dirs: &[PathBuf], stamp_path: Option<&Path>) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    if let Some(stamp) = stamp_path {
        if let Ok(raw) = fs::read(stamp) {
            hash_bytes(&mut hash, &raw);
        }
    }
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".desktop") {
                continue;
            }
            hash_bytes(&mut hash, name.as_bytes());
            if let Ok(meta) = fs::metadata(&path) {
                hash_bytes(&mut hash, &meta.len().to_le_bytes());
                let secs = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                hash_bytes(&mut hash, &secs.to_le_bytes());
            }
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_zh_desktop_entry_and_shortcut_flag() {
        let desktop = "\
[Desktop Entry]
Type=Application
Name=Space Store
Name[zh_CN]=Space 商店
Comment[zh_CN]=浏览与安装软件包
Exec=/bin/sh %U
TryExec=/bin/sh
Icon=store
Categories=System;PackageManager;
X-SpaceOS-DesktopShortcut=true
";
        let app = parse_desktop_entry("space-store", desktop, true).expect("must parse");
        assert_eq!(app.id, "space-store");
        assert_eq!(app.name, "Space 商店");
        assert_eq!(app.subtitle, "浏览与安装软件包");
        assert_eq!(app.icon, Icon::Store);
        assert_eq!(app.icon_key.as_deref(), Some("store"));
        assert!(app.desktop_shortcut);
        assert_eq!(
            app.exec,
            ["/bin/sh"]
        );
    }

    #[test]
    fn skips_nodisplay_and_missing_executable_entries() {
        let hidden = "\
[Desktop Entry]
Type=Application
Name=Theme Helper
Exec=/bin/sh
NoDisplay=true
";
        assert!(parse_desktop_entry("helper", hidden, false).is_none());

        let uninstalled = "\
[Desktop Entry]
Type=Application
Name=Space 商店
Exec=/nonexistent/space-store-missing
TryExec=/nonexistent/space-store-missing
X-SpaceOS-DesktopShortcut=true
";
        assert!(parse_desktop_entry("space-store", uninstalled, true).is_none());
    }

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let pid = std::process::id();
            let seq = std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!("{prefix}_{pid}_{seq}"));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fingerprint_changes_when_desktop_file_added_or_removed() {
        let dir = TempDirGuard::new("spui_desktop_fp");
        let dir_path = dir.path().to_path_buf();
        let before = applications_fingerprint_in(std::slice::from_ref(&dir_path), None);
        assert!(
            discover_applications_in(std::slice::from_ref(&dir_path), false)
                .iter()
                .all(|a| a.id != "sample-app")
        );

        let file = dir.path().join("sample-app.desktop");
        fs::write(
            &file,
            "[Desktop Entry]\nType=Application\nName=示例\nExec=/bin/sh\nX-SpaceOS-DesktopShortcut=true\n",
        )
        .unwrap();
        let after_add = applications_fingerprint_in(std::slice::from_ref(&dir_path), None);
        assert_ne!(before, after_add);
        assert!(
            discover_applications_in(std::slice::from_ref(&dir_path), true)
                .iter()
                .any(|a| a.id == "sample-app" && a.desktop_shortcut)
        );

        fs::remove_file(&file).unwrap();
        let after_del = applications_fingerprint_in(std::slice::from_ref(&dir_path), None);
        assert_eq!(before, after_del);
    }

    #[test]
    fn bundled_apps_keep_their_short_ids_and_order() {
        let ids: Vec<String> = bundled_apps().into_iter().map(|a| a.id).collect();
        assert_eq!(
            ids,
            [
                "files", "term", "edit", "settings", "browser", "monitor", "music", "view",
                "calc", "mines", "help"
            ]
        );
    }
}

// ---------------------------------------------------------------------------
// XDG autostart
// ---------------------------------------------------------------------------

pub const SYSTEM_AUTOSTART_DIR: &str = "/etc/xdg/autostart";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutostartEntry {
    pub id: String,
    pub exec: String,
}

fn autostart_dirs() -> Vec<PathBuf> {
    let system = std::env::var("SPUI_SYSROOT")
        .ok()
        .map(|root| root.trim().trim_end_matches('/').to_string())
        .filter(|root| !root.is_empty())
        .map(|root| PathBuf::from(root).join(SYSTEM_AUTOSTART_DIR.trim_start_matches('/')))
        .unwrap_or_else(|| PathBuf::from(SYSTEM_AUTOSTART_DIR));
    let mut dirs = vec![system];
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        dirs.push(PathBuf::from(home).join(".config/autostart"));
    }
    dirs
}

/// Autostart entries that should run in this session.
///
/// `Hidden=true`, `X-GNOME-Autostart-enabled=false` and an unavailable
/// `TryExec` are honoured; `OnlyShowIn`/`NotShowIn` are not, because the
/// session has exactly one desktop name and every entry is meant for it.
/// A user entry overrides a system entry with the same file name.
pub fn discover_autostart() -> Vec<AutostartEntry> {
    let mut by_name: BTreeMap<String, AutostartEntry> = BTreeMap::new();
    for dir in autostart_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "desktop"))
            .collect();
        files.sort();
        for path in files {
            let Some(id) = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let mut exec = None;
            let mut hidden = false;
            let mut try_exec_ok = true;
            for line in text.lines() {
                let line = line.trim();
                if let Some(value) = line.strip_prefix("Exec=") {
                    exec.get_or_insert_with(|| value.trim().to_string());
                } else if line == "Hidden=true" {
                    hidden = true;
                } else if line == "X-GNOME-Autostart-enabled=false" {
                    hidden = true;
                } else if let Some(value) = line.strip_prefix("TryExec=") {
                    try_exec_ok = Path::new(value.trim()).is_file();
                }
            }
            let Some(exec) = exec else {
                continue;
            };
            if hidden || !try_exec_ok || exec.is_empty() {
                continue;
            }
            by_name.insert(id.clone(), AutostartEntry { id, exec });
        }
    }
    by_name.into_values().collect()
}

/// Start one entry. Field codes (`%f`, `%U`, …) are dropped and the command
/// runs through the shell so quoting in `Exec=` keeps working.
pub fn spawn_autostart(entry: &AutostartEntry) -> bool {
    let cleaned: Vec<&str> = entry
        .exec
        .split_whitespace()
        .filter(|word| !word.starts_with('%'))
        .collect();
    if cleaned.is_empty() {
        return false;
    }
    std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("{} >/dev/null 2>&1 &", cleaned.join(" ")))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}
