//! Noticing apps as they are added, taken out or put back: the folders
//! the apps are found in are watched with the system's own notifications
//! (FSEvents on macOS, inotify on Linux, ReadDirectoryChangesW on
//! Windows), so nothing is read while nothing changes.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use notify::{RecursiveMode, Watcher};

/// How long the folders are to be quiet before a change is passed on: a
/// copy, an unpacking or an install is many changes in a row, and is
/// passed on as one.
const SETTLE: Duration = Duration::from_millis(400);

/// Watches `folders()` and calls `changed` after each change has settled,
/// on a thread of its own, until `changed` returns false. Folders made in
/// them meanwhile (a new folder in Applications) are watched from then on.
pub fn watch(folders: impl Fn() -> Vec<PathBuf> + Send + 'static, changed: impl Fn() -> bool + Send + 'static) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
        // Reads alone change nothing.
        if e.is_ok_and(|e| !e.kind.is_access()) {
            let _ = tx.send(());
        }
    })
    .map_err(|e| format!("could not watch the app folders: {e}"))?;
    let mut watched: Vec<PathBuf> = Vec::new();
    let mut watch_new = move |watcher: &mut notify::RecommendedWatcher| {
        for folder in folders() {
            // On Windows apps are kept in folders inside folders.
            let mode = if cfg!(windows) { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
            if !watched.contains(&folder) && watcher.watch(&folder, mode).is_ok() {
                watched.push(folder);
            }
        }
    };
    watch_new(&mut watcher);
    std::thread::Builder::new()
        .name("app folders".into())
        .spawn(move || {
            while rx.recv().is_ok() {
                // Wait for the folders to be quiet.
                while rx.recv_timeout(SETTLE).is_ok() {}
                watch_new(&mut watcher);
                if !changed() {
                    return;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_change_is_passed_on_once_it_has_settled() {
        let dir = std::env::temp_dir().join(format!("neo-launcher-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seen = Arc::new(Mutex::new(0));
        let (folder, count) = (dir.clone(), seen.clone());
        watch(move || vec![folder.clone()], move || {
            *count.lock().unwrap() += 1;
            true
        })
        .unwrap();
        // An app copied in: many changes in a row, passed on as one.
        for i in 0..20 {
            std::fs::write(dir.join(format!("org.example.App{i}.desktop")), "[Desktop Entry]").unwrap();
        }
        let waited = std::time::Instant::now();
        while *seen.lock().unwrap() == 0 && waited.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(SETTLE * 3);
        assert_eq!(*seen.lock().unwrap(), 1);
        // Taken out: passed on too.
        std::fs::remove_file(dir.join("org.example.App3.desktop")).unwrap();
        std::thread::sleep(SETTLE * 4);
        assert_eq!(*seen.lock().unwrap(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
