//! The system's light or dark theme and its accent color, which the window's controls follow
//! as they change: on Linux what the desktop says through its portal (KDE, GNOME and others),
//! on Windows its own settings. Elsewhere, or if the system says nothing, the controls are
//! dark.

use crate::*;
use egui::{Color32, Visuals};
use sdl2::event::EventSender;
use std::thread;

/// How the window's controls look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub dark: bool,
    /// The system's accent color, if it has one: for what's selected.
    pub accent: Option<[u8; 3]>,
}

impl Default for Theme {
    /// The program's own: dark, which is easy on the eyes next to video.
    fn default() -> Self {
        Self {
            dark: true,
            accent: None,
        }
    }
}

/// How long the window waits for the system's theme before it first shows: it would rather
/// not show in the wrong one, nor wait long for a system that doesn't answer.
const FIRST_WAIT: Duration = Duration::from_millis(300);

/// Follows the system's theme: returns what it is (the program's own if the system doesn't
/// say soon enough), and tells of it again with [`UserEvent::Theme`] whenever it changes.
pub fn follow_theme(events: EventSender) -> Theme {
    let (first, answer) = std::sync::mpsc::channel();
    let spawned = thread::Builder::new().name("theme".into()).spawn(move || {
        let mut first = Some(first);
        let mut last = None;
        system::follow(|theme| {
            if let Some(first) = first.take() {
                let _ = first.send(theme);
            } else if theme == last {
                return;
            }
            last = theme;
            // Also the first: the window may not have waited for it.
            let _ = events.push_custom_event(UserEvent::Theme(theme.unwrap_or_default()));
        });
    });
    if spawned.is_err() {
        return Theme::default();
    }
    answer
        .recv_timeout(FIRST_WAIT)
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// The controls' colors for a theme: egui's light or dark ones, with the system's accent for
/// what's selected (toned so that text on it reads).
pub fn visuals(theme: Theme) -> Visuals {
    let mut visuals = if theme.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    if let Some([r, g, b]) = theme.accent {
        let accent = Color32::from_rgb(r, g, b);
        let (fill, link) = if theme.dark {
            let fill = accent.lerp_to_gamma(Color32::BLACK, 0.25);
            (fill, accent.lerp_to_gamma(Color32::WHITE, 0.35))
        } else {
            let fill = accent.lerp_to_gamma(Color32::WHITE, 0.5);
            (fill, accent.lerp_to_gamma(Color32::BLACK, 0.2))
        };
        visuals.selection.bg_fill = fill;
        visuals.selection.stroke.color = if lightness(fill) > 0.5 {
            Color32::from_gray(15)
        } else {
            Color32::from_gray(245)
        };
        visuals.hyperlink_color = link;
    }
    visuals
}

/// How light a color looks, from 0 to 1 (roughly).
fn lightness(color: Color32) -> f32 {
    let [r, g, b, _] = color.to_array().map(f32::from);
    (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0
}

/// Text on the panels over the pictures, which are the theme's but more see-through.
pub fn ink(visuals: &Visuals) -> Color32 {
    Color32::from_gray(if visuals.dark_mode { 235 } else { 20 })
}

/// Less important text there.
pub fn faint_ink(visuals: &Visuals) -> Color32 {
    Color32::from_gray(if visuals.dark_mode { 165 } else { 85 })
}

/// What's worth noticing: which viewer has input.
pub fn notice_ink(visuals: &Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(255, 170, 80)
    } else {
        Color32::from_rgb(150, 70, 0)
    }
}

/// What went wrong.
pub fn error_ink(visuals: &Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(255, 120, 110)
    } else {
        Color32::from_rgb(190, 35, 25)
    }
}

#[cfg(target_os = "linux")]
mod system {
    use super::Theme;
    use zbus::{
        blocking::{Connection, Proxy},
        zvariant::{OwnedValue, Value},
    };

    const NAMESPACE: &str = "org.freedesktop.appearance";

    /// Says what the desktop's theme is, and again each time its appearance changes; says
    /// `None` if it doesn't tell, and once only if there's no desktop portal to ask.
    pub fn follow(mut tell: impl FnMut(Option<Theme>)) {
        let portal = Connection::session().and_then(|connection| {
            let proxy = Proxy::new(
                &connection,
                "org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.Settings",
            )?;
            // Listening first, so nothing that changes after the first look goes unheard.
            let changes = proxy.receive_signal("SettingChanged")?;
            Ok((proxy, changes))
        });
        let Ok((proxy, changes)) = portal else {
            tell(None);
            return;
        };
        tell(read(&proxy));
        for change in changes {
            let namespace = change.body().deserialize::<(String, String, OwnedValue)>();
            if namespace.is_ok_and(|(namespace, ..)| namespace == NAMESPACE) {
                tell(read(&proxy));
            }
        }
    }

    fn read(portal: &Proxy) -> Option<Theme> {
        // 1 is dark, 2 light, and 0 no preference, which is light (GNOME's light style).
        let scheme = setting(portal, "color-scheme")?.downcast::<u32>().ok()?;
        let accent = setting(portal, "accent-color")
            .and_then(|value| value.downcast::<(f64, f64, f64)>().ok())
            .and_then(|(r, g, b)| {
                // Out of range: there's none.
                let rgb = [r, g, b];
                (rgb.iter().all(|c| (0.0..=1.0).contains(c)))
                    .then(|| rgb.map(|c| (c * 255.0).round() as u8))
            });
        Some(Theme {
            dark: scheme == 1,
            accent,
        })
    }

    /// A setting of the appearance (older portals only know `Read`, which wraps it twice).
    fn setting(portal: &Proxy, key: &str) -> Option<Value<'static>> {
        let value: OwnedValue = (portal.call("ReadOne", &(NAMESPACE, key)))
            .or_else(|_| portal.call("Read", &(NAMESPACE, key)))
            .ok()?;
        let mut value = Value::from(value);
        while let Value::Value(inner) = value {
            value = *inner;
        }
        Some(value)
    }
}

#[cfg(windows)]
mod system {
    use super::Theme;
    use std::time::Duration;
    use windows::{
        Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        core::{PCWSTR, w},
    };

    /// How often Windows' settings are looked at: changing them is rare, and reading them
    /// costs next to nothing.
    const LOOK_EVERY: Duration = Duration::from_secs(2);

    /// Says what the theme is, and again and again.
    pub fn follow(mut tell: impl FnMut(Option<Theme>)) {
        loop {
            tell(read());
            std::thread::sleep(LOOK_EVERY);
        }
    }

    fn read() -> Option<Theme> {
        let personalize = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
        let light = dword(personalize, w!("AppsUseLightTheme"))?;
        // 0xAABBGGRR.
        let accent = dword(w!("Software\\Microsoft\\Windows\\DWM"), w!("AccentColor"))
            .map(|abgr| [abgr as u8, (abgr >> 8) as u8, (abgr >> 16) as u8]);
        Some(Theme {
            dark: light == 0,
            accent,
        })
    }

    fn dword(key: PCWSTR, name: PCWSTR) -> Option<u32> {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: room for a DWORD, which is all it may write.
        let read = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key,
                name,
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast()),
                Some(&mut size),
            )
        };
        read.is_ok().then_some(value)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod system {
    use super::Theme;

    /// Nothing to ask.
    pub fn follow(mut tell: impl FnMut(Option<Theme>)) {
        tell(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What this computer's desktop says.
    #[test]
    #[ignore = "asks this computer's desktop"]
    fn the_desktop_tells() {
        let (told, heard) = std::sync::mpsc::channel();
        thread::spawn(move || {
            system::follow(|theme| {
                let _ = told.send(theme);
            })
        });
        let theme = heard.recv_timeout(Duration::from_secs(5)).unwrap();
        eprintln!("the desktop says {theme:?}");
        assert!(theme.is_some());
    }

    #[test]
    fn text_reads_on_the_accent() {
        for (rgb, dark) in [
            ([255, 255, 0], true),
            ([0, 0, 128], false),
            ([61, 174, 233], true),
        ] {
            let visuals = visuals(Theme {
                dark,
                accent: Some(rgb),
            });
            let (fill, text) = (visuals.selection.bg_fill, visuals.selection.stroke.color);
            assert!(
                (lightness(fill) - lightness(text)).abs() > 0.4,
                "{rgb:?}: {fill:?} under {text:?}"
            );
        }
        // Without an accent, egui's own.
        assert_eq!(
            visuals(Theme {
                dark: false,
                accent: None
            }),
            Visuals::light()
        );
    }
}
