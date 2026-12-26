//! Finding the apps installed on this computer, and opening them.

use std::path::{Path, PathBuf};

use neo::Image;

/// An app that can be opened.
#[derive(Clone, Debug, PartialEq)]
pub struct AppEntry {
    pub name: String,
    /// What to open: an `.app` bundle, a `.desktop` file or a shortcut.
    pub path: PathBuf,
    /// Where it lives, shown beside the name: "Applications", "Utilities"…
    pub place: String,
    /// The command to run on Linux, from the desktop entry's `Exec` line.
    pub exec: Option<String>,
    /// Its icon on Linux, from the desktop entry's `Icon` line: a name in
    /// the icon theme, or a file.
    pub icon: Option<String>,
}

fn by_name(apps: &mut Vec<AppEntry>) {
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.path.cmp(&b.path)));
    // The same app can be listed twice, as a system copy and a user copy.
    apps.dedup_by(|a, b| a.name == b.name && a.place == b.place);
}

/// App bundles in the usual folders and one level of subfolders, such as Utilities.
#[cfg(target_os = "macos")]
pub fn discover() -> Vec<AppEntry> {
    let home = neo_desktop::fs::home_dir();
    let roots = [PathBuf::from("/Applications"), PathBuf::from("/System/Applications"), PathBuf::from("/System/Library/CoreServices/Applications"), home.join("Applications"), PathBuf::from("/System/Library/CoreServices/Finder.app")];
    let mut apps = Vec::new();
    fn add(path: &Path, apps: &mut Vec<AppEntry>) {
        let Some(name) = path.file_stem().map(|n| n.to_string_lossy().into_owned()) else { return };
        let place = path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let place = if place == "CoreServices" || place == "Applications" && path.starts_with("/System") { "System".to_string() } else { place };
        apps.push(AppEntry { name, path: path.to_path_buf(), place, exec: None, icon: None });
    }
    let is_app = |p: &Path| p.extension().is_some_and(|e| e == "app");
    for root in roots {
        if is_app(&root) {
            add(&root, &mut apps);
            continue;
        }
        for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let path = entry.path();
            if is_app(&path) {
                add(&path, &mut apps);
            } else if path.is_dir() {
                // One level down: Utilities, and folders people make themselves.
                for inner in std::fs::read_dir(&path).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| is_app(p)) {
                    add(&inner, &mut apps);
                }
            }
        }
    }
    by_name(&mut apps);
    apps
}

/// Reads the fields the launcher needs from a desktop entry. `None` for
/// entries that are hidden or are not apps.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn parse_desktop_entry(text: &str, path: &Path) -> Option<AppEntry> {
    let (mut name, mut exec, mut kind, mut hidden, mut main, mut icon) = (None, None, None, false, false, None);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            // Only the main group describes the app; actions come after it.
            main = line == "[Desktop Entry]";
            continue;
        }
        if !main {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        match key.trim() {
            "Name" => name = Some(value.trim().to_string()),
            "Exec" => exec = Some(value.trim().to_string()),
            "Type" => kind = Some(value.trim().to_string()),
            "Icon" => icon = Some(value.trim().to_string()).filter(|i| !i.is_empty()),
            "NoDisplay" | "Hidden" if value.trim() == "true" => hidden = true,
            _ => {}
        }
    }
    if hidden || kind.as_deref() != Some("Application") {
        return None;
    }
    Some(AppEntry { name: name?, path: path.to_path_buf(), place: "Applications".into(), exec: Some(exec?), icon })
}

/// Desktop entries from every `applications` folder the session lists.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn discover() -> Vec<AppEntry> {
    let home = neo_desktop::fs::home_dir();
    let data_home = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let data_dirs = std::env::var("XDG_DATA_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut dirs = vec![data_home];
    dirs.extend(data_dirs.split(':').map(PathBuf::from));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share"));
    dirs.push(home.join(".local/share/flatpak/exports/share"));
    let mut apps = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        for entry in std::fs::read_dir(dir.join("applications")).into_iter().flatten().flatten() {
            let path = entry.path();
            // An entry earlier in the list overrides one of the same file name later.
            if path.extension().is_some_and(|e| e == "desktop")
                && seen.insert(entry.file_name())
                && let Some(app) = std::fs::read_to_string(&path).ok().and_then(|t| parse_desktop_entry(&t, &path))
            {
                apps.push(app);
            }
        }
    }
    by_name(&mut apps);
    apps
}

/// Shortcuts in the Start menu, for this user and for everyone.
#[cfg(windows)]
pub fn discover() -> Vec<AppEntry> {
    let mut roots = Vec::new();
    for var in ["APPDATA", "ProgramData"] {
        if let Some(base) = std::env::var_os(var) {
            roots.push(PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs"));
        }
    }
    let mut apps = Vec::new();
    fn walk(dir: &Path, depth: usize, apps: &mut Vec<AppEntry>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() && depth < 3 {
                walk(&path, depth + 1, apps);
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
                let name = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                // Skip the uninstallers and read-me files that live beside apps.
                let lower = name.to_lowercase();
                if lower.contains("uninstall") || lower.contains("readme") {
                    continue;
                }
                let place = path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                apps.push(AppEntry { name, path, place: if place == "Programs" { "Start menu".into() } else { place }, exec: None, icon: None });
            }
        }
    }
    for root in roots {
        walk(&root, 0, &mut apps);
    }
    by_name(&mut apps);
    apps
}

/// The command in a desktop entry's `Exec` line without its `%f`-style
/// placeholders, which stand for files the launcher is not passing.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn exec_command(exec: &str) -> String {
    let mut out = String::new();
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            // "%%" is a literal percent sign; any other code is dropped.
            if let Some('%') = chars.next() {
                out.push('%');
            }
        } else {
            out.push(c);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Opens the app.
pub fn launch(app: &AppEntry) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        neo_desktop::command("open").arg(&app.path).spawn().map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let command = exec_command(app.exec.as_deref().unwrap_or_default());
        if command.is_empty() {
            return Err(std::io::Error::other("this entry has no command to run"));
        }
        // The Exec line is a shell-like command; let the shell split it.
        neo_desktop::command("sh").arg("-c").arg(format!("exec {command}")).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().map(|_| ())
    }
    #[cfg(windows)]
    {
        neo_desktop::command("cmd").args(["/C", "start", ""]).arg(&app.path).spawn().map(|_| ())
    }
}

/// The folders [`discover`] reads apps from, for watching: an app added to
/// one, or taken out, is noticed when it happens.
pub fn folders() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = neo_desktop::fs::home_dir();
        let mut out = Vec::new();
        for root in [PathBuf::from("/Applications"), PathBuf::from("/System/Applications"), PathBuf::from("/System/Library/CoreServices/Applications"), home.join("Applications")] {
            if !root.is_dir() {
                continue;
            }
            // And the folders one level down that discover looks in.
            for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() && path.extension().is_none_or(|e| e != "app") {
                    out.push(path);
                }
            }
            out.push(root);
        }
        out
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = neo_desktop::fs::home_dir();
        let data_home = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
        let data_dirs = std::env::var("XDG_DATA_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        let mut dirs = vec![data_home];
        dirs.extend(data_dirs.split(':').map(PathBuf::from));
        dirs.push(PathBuf::from("/var/lib/flatpak/exports/share"));
        dirs.push(home.join(".local/share/flatpak/exports/share"));
        dirs.into_iter().map(|d| d.join("applications")).filter(|d| d.is_dir()).collect()
    }
    #[cfg(windows)]
    {
        ["APPDATA", "ProgramData"].iter().filter_map(std::env::var_os).map(|b| PathBuf::from(b).join(r"Microsoft\Windows\Start Menu\Programs")).filter(|d| d.is_dir()).collect()
    }
}

/// Whether the app is all there: on a Mac, a bundle being copied in has
/// its Info.plist, and the icon file it names, only once the copy is far
/// enough along, and an icon read before then would be the plain one.
pub fn ready(app: &AppEntry) -> bool {
    if app.path.extension().is_none_or(|e| e != "app") {
        return true;
    }
    let Ok(plist) = std::fs::read_to_string(app.path.join("Contents/Info.plist")) else { return false };
    let Some(icon) = plist_string(&plist, "CFBundleIconFile") else { return true };
    let file = if icon.ends_with(".icns") { icon } else { format!("{icon}.icns") };
    app.path.join("Contents/Resources").join(file).is_file()
}

/// What tells one copy of the app from the next put in its place: when its
/// Info.plist, or the entry or shortcut, was last written.
pub fn stamp(app: &AppEntry) -> Option<std::time::SystemTime> {
    let file = if app.path.extension().is_some_and(|e| e == "app") { app.path.join("Contents/Info.plist") } else { app.path.clone() };
    std::fs::metadata(file).and_then(|m| m.modified()).ok()
}

/// The text of `key` in a plain-text property list, if it is a string.
fn plist_string(plist: &str, key: &str) -> Option<String> {
    let tag = format!("<key>{key}</key>");
    let after = &plist[plist.find(&tag)? + tag.len()..];
    let start = after.find("<string>")? + "<string>".len();
    let end = after[start..].find("</string>")?;
    // Only the very next value: a key with no string value names nothing.
    after[..after.find("<string>")?].trim().is_empty().then(|| after[start..start + end].trim().to_owned())
}

/// The app's own icon: from the system on macOS and Windows, and on Linux
/// the one its desktop entry names, from the icon theme.
pub fn icon(app: &AppEntry) -> Option<Image> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CString, c_char, c_int};
        unsafe extern "C" {
            fn neo_app_icon(path: *const c_char, side: c_int, rgba: *mut u8) -> c_int;
        }
        // Twice the size it is shown at, for high-density screens.
        const SIDE: usize = 64;
        let path = CString::new(app.path.to_string_lossy().as_bytes()).ok()?;
        let mut pixels = vec![0u8; SIDE * SIDE * 4];
        // SAFETY: the path is a valid C string and the buffer holds SIDE × SIDE × 4 bytes.
        let ok = unsafe { neo_app_icon(path.as_ptr(), SIDE as c_int, pixels.as_mut_ptr()) } != 0;
        ok.then(|| Image::frame(SIDE as u32, SIDE as u32, pixels))
    }
    #[cfg(windows)]
    {
        const SIDE: usize = 64;
        neo_desktop::icons::of_file(&app.path, SIDE)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        // The themes' indexes are read the once, for all the apps.
        static THEMES: std::sync::OnceLock<neo_desktop::icons::theme::Themes> = std::sync::OnceLock::new();
        let themes = THEMES.get_or_init(neo_desktop::icons::theme::Themes::current);
        neo_desktop::icons::theme::named(themes, app.icon.as_deref()?, 64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_desktop_entries() {
        let text = "[Desktop Entry]\nType=Application\nName=Files\nExec=neo-files %f\nIcon=org.neo.Files\n\n[Desktop Action new]\nName=New Window\nExec=neo-files --new\n";
        let app = parse_desktop_entry(text, Path::new("/usr/share/applications/org.neo.Files.desktop")).unwrap();
        assert_eq!((app.name.as_str(), app.exec.as_deref(), app.icon.as_deref()), ("Files", Some("neo-files %f"), Some("org.neo.Files")), "actions do not override the app's own name");
        assert!(parse_desktop_entry("[Desktop Entry]\nType=Application\nName=Hidden\nExec=x\nNoDisplay=true\n", Path::new("x")).is_none());
        assert!(parse_desktop_entry("[Desktop Entry]\nType=Link\nName=Site\nURL=https://example.org\n", Path::new("x")).is_none());
    }

    #[test]
    fn a_bundle_is_ready_once_its_icon_file_is_there() {
        let dir = std::env::temp_dir().join(format!("neo-launcher-ready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = AppEntry { name: "Foo".into(), path: dir.join("Foo.app"), place: "Applications".into(), exec: None, icon: None };
        std::fs::create_dir_all(app.path.join("Contents/Resources")).unwrap();
        assert!(!ready(&app) && stamp(&app).is_none(), "no Info.plist yet: still being copied");
        std::fs::write(app.path.join("Contents/Info.plist"), "<plist><dict><key>CFBundleIconFile</key>\n<string>AppIcon</string></dict></plist>").unwrap();
        assert!(!ready(&app), "its icon file is not there yet");
        std::fs::write(app.path.join("Contents/Resources/AppIcon.icns"), "icns").unwrap();
        assert!(ready(&app) && stamp(&app).is_some());
        std::fs::write(app.path.join("Contents/Info.plist"), "<plist><dict><key>CFBundleName</key><string>Foo</string></dict></plist>").unwrap();
        assert!(ready(&app), "an app that names no icon file is ready with its Info.plist");
        let entry = AppEntry { name: "Bar".into(), path: dir.join("bar.desktop"), place: "Applications".into(), exec: Some("bar".into()), icon: None };
        assert!(ready(&entry));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn strips_field_codes_from_exec() {
        assert_eq!(exec_command("neo-files %f"), "neo-files");
        assert_eq!(exec_command("firefox --name=%c %U"), "firefox --name=");
        assert_eq!(exec_command("sh -c \"echo 100%%\""), "sh -c \"echo 100%\"");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn an_app_has_the_icon_its_entry_names() {
        let file = std::env::temp_dir().join(format!("neo-launcher-icon-{}.svg", std::process::id()));
        std::fs::write(&file, r##"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48"><circle cx="24" cy="24" r="20" fill="#3f5bc4"/></svg>"##).unwrap();
        let text = format!("[Desktop Entry]\nType=Application\nName=Mine\nExec=mine\nIcon={}\n", file.display());
        let app = parse_desktop_entry(&text, Path::new("/x/mine.desktop")).unwrap();
        let picture = icon(&app).expect("the file it names");
        assert_eq!((picture.width(), picture.height()), (64, 64));
        assert!(icon(&AppEntry { icon: None, ..app.clone() }).is_none() && icon(&AppEntry { icon: Some("no-such-icon-anywhere".into()), ..app }).is_none());
        std::fs::remove_file(file).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finds_the_apps_every_mac_has() {
        let apps = discover();
        for name in ["Safari", "Finder", "System Settings", "Terminal"] {
            assert!(apps.iter().any(|a| a.name == name), "{name} is listed");
        }
        let safari = apps.iter().find(|a| a.name == "Safari").unwrap();
        let icon = icon(safari).expect("Safari has an icon");
        assert_eq!((icon.width(), icon.height()), (64, 64));
    }
}
