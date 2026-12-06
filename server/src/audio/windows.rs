//! Linux: which processes own the windows on the desktop, as KWin tells over D-Bus.

use crate::*;
use dbus::{
    arg::{PropMap, RefArg, prop_cast},
    blocking::Connection,
};
use std::{collections::HashSet, fs};

/// How long KWin gets to answer.
const TIMEOUT: Duration = Duration::from_millis(500);

/// No process is nested deeper than this; a guard against loops while processes come
/// and go.
const MAX_DEPTH: usize = 64;

struct Window {
    pid: u32,
    /// Its app's desktop file's name; empty if it has none (a game, often).
    app: String,
}

/// The windows on the desktop. Empty when the desktop doesn't tell.
#[derive(Default)]
pub struct Windows(Vec<Window>);

impl Windows {
    pub fn list() -> Self {
        Self(list().unwrap_or_default())
    }

    /// Whether a process belongs to `app`, going by the windows: the closest of it and
    /// its ancestors that has windows has one of the app's. `None` if none has any.
    pub fn belongs_to(&self, pid: u32, app: &str) -> Option<bool> {
        self.owner(pid, app, parent)
    }

    fn owner(&self, mut pid: u32, app: &str, parent: impl Fn(u32) -> Option<u32>) -> Option<bool> {
        if self.0.is_empty() {
            return None;
        }
        for _ in 0..MAX_DEPTH {
            let mut windows = self.0.iter().filter(|w| w.pid == pid).peekable();
            if windows.peek().is_some() {
                return Some(windows.any(|w| w.app == app));
            }
            pid = parent(pid).filter(|&pid| pid > 1)?;
        }
        None
    }
}

/// A process's parent.
fn parent(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parent_in_stat(&stat)
}

/// The parent in a `/proc/<pid>/stat`: "pid (name) state parent ...", where the name may
/// hold anything.
fn parent_in_stat(stat: &str) -> Option<u32> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

fn list() -> Result<Vec<Window>> {
    let connection = Connection::new_session()?;
    // The window list of the desktop's search; what matches nothing in particular is
    // everything. (uuid, title, icon, type, relevance, properties)
    type Match = (String, String, String, i32, f64, PropMap);
    let (matches,): (Vec<Match>,) = connection
        .with_proxy("org.kde.KWin", "/WindowsRunner", TIMEOUT)
        .method_call("org.kde.krunner1", "Match", ("",))?;
    let kwin = connection.with_proxy("org.kde.KWin", "/KWin", TIMEOUT);
    let mut seen = HashSet::new();
    let mut windows = Vec::new();
    for (id, ..) in matches {
        // "0_{uuid}": the number is what choosing it would do.
        let Some((_, uuid)) = id.split_once('_') else {
            continue;
        };
        if !seen.insert(uuid.to_owned()) {
            continue;
        }
        let (info,): (PropMap,) = match kwin.method_call("org.kde.KWin", "getWindowInfo", (uuid,)) {
            std::result::Result::Ok(info) => info,
            Err(_) => continue, // closed meanwhile
        };
        let pid = info.get("pid").and_then(|pid| pid.0.as_i64());
        let app = prop_cast::<String>(&info, "desktopFile");
        if let (Some(pid), Some(app)) = (pid.and_then(|pid| u32::try_from(pid).ok()), app) {
            let app = app_name(app);
            windows.push(Window { pid, app });
        }
    }
    Ok(windows)
}

/// The name of a desktop file, which some apps give with its path or ending.
pub fn app_name(desktop_file: &str) -> String {
    let name = desktop_file.rsplit('/').next().unwrap_or_default();
    name.strip_suffix(".desktop").unwrap_or(name).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows(windows: &[(u32, &str)]) -> Windows {
        let window = |&(pid, app): &(u32, &str)| Window {
            pid,
            app: app.into(),
        };
        Windows(windows.iter().map(window).collect())
    }

    #[test]
    fn closest_window_owner_decides() {
        // An editor (10) whose terminal's shell (11) started a game (12), which plays
        // sound from a helper (13); and a player (20) without a window above it.
        let parent = |pid| match pid {
            11..=13 => Some(pid - 1),
            10 | 20 => Some(1),
            _ => None,
        };
        let windows = windows(&[(10, "editor"), (12, "")]);
        let belongs_to = |pid, app| windows.owner(pid, app, parent);
        assert_eq!(belongs_to(13, ""), Some(true));
        assert_eq!(belongs_to(13, "editor"), Some(false));
        assert_eq!(belongs_to(11, "editor"), Some(true));
        assert_eq!(belongs_to(20, "editor"), None);
        assert_eq!(belongs_to(99, "editor"), None);
    }

    #[test]
    fn processes_with_several_apps_belong_to_each() {
        let windows = windows(&[(10, "browser"), (10, "webapp")]);
        assert_eq!(windows.owner(10, "webapp", |_| None), Some(true));
        assert_eq!(windows.owner(10, "browser", |_| None), Some(true));
        assert_eq!(windows.owner(10, "other", |_| None), Some(false));
        assert_eq!(Windows::default().owner(10, "browser", |_| None), None);
    }

    #[test]
    fn loops_end() {
        let windows = windows(&[(1000, "app")]);
        assert_eq!(windows.owner(5, "app", |_| Some(5)), None);
    }

    #[test]
    fn stat_names_the_parent() {
        assert_eq!(parent_in_stat("42 (a) b) (c) S 7 42 42"), Some(7));
        assert_eq!(parent_in_stat(""), None);
        assert_eq!(parent(std::process::id()).map(|pid| pid > 0), Some(true));
    }

    #[test]
    fn desktop_files_have_names() {
        assert_eq!(app_name("firefox"), "firefox");
        assert_eq!(
            app_name("/usr/share/applications/org.x.Y.desktop"),
            "org.x.Y"
        );
    }
}
