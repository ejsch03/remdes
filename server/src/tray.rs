//! The tray icon (a StatusNotifierItem: KDE shows it, GNOME with the AppIndicator
//! extension too): what's shared and with how many viewers, and switching to another
//! screen or window.

use crate::audio::Audio;
use crate::control::Control;
use crate::screencast::{Pick, Switcher};
use crate::*;
use common::router::{self, Forward};
use ksni::{
    MenuItem, ToolTip,
    blocking::TrayMethods,
    menu::{CheckmarkItem, StandardItem},
};

/// How often the icon's status catches up.
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);

struct Tray {
    switcher: Switcher,
    audio: Arc<Audio>,
    control: Arc<Control>,
    status: Status,
}

/// What the icon tells, beyond whether there's sound.
#[derive(Clone, PartialEq)]
struct Status {
    sharing: String,
    viewers: usize,
    /// Whether the router forwards the port, if it's asked to.
    router: Option<String>,
}

impl Status {
    fn now(switcher: &Switcher, audience: &Audience, forward: Option<&Forward>) -> Self {
        let router = forward.map(|forward| match forward.status() {
            None => "Asking the router to forward a port...".into(),
            Some(router::Status::Forwarded(public, _)) if router::is_private(*public.ip()) => {
                "The router forwards a port, but another router stands in the way".into()
            }
            Some(router::Status::Forwarded(public, _)) => {
                format!("Viewers on the internet can connect to {public}")
            }
            Some(router::Status::Failed(why)) => {
                format!("The router doesn't forward a port: {why}")
            }
        });
        Self {
            sharing: switcher.sharing(),
            viewers: audience.viewer_count(),
            router,
        }
    }
}

impl Tray {
    fn status(&self) -> String {
        let sound = if self.audio.is_on() {
            ""
        } else {
            " (no audio)"
        };
        let sharing = &self.status.sharing;
        match self.status.viewers {
            0 => format!("Sharing {sharing}{sound}, nobody watching"),
            1 => format!("Sharing {sharing}{sound} with 1 viewer"),
            n => format!("Sharing {sharing}{sound} with {n} viewers"),
        }
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "remdes".into()
    }

    fn title(&self) -> String {
        "remdes".into()
    }

    fn icon_name(&self) -> String {
        "video-display".into()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "remdes".into(),
            description: self.status(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let note = |label| {
            StandardItem {
                label,
                enabled: false,
                ..Default::default()
            }
            .into()
        };
        let mut menu = vec![note(self.status())];
        menu.extend(self.status.router.clone().map(note));
        menu.extend([
            MenuItem::Separator,
            StandardItem {
                label: "Share another screen or window...".into(),
                icon_name: "video-display".into(),
                activate: Box::new(|tray: &mut Self| tray.switcher.pick(Pick::Once)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Change what's shared by default...".into(),
                icon_name: "configure".into(),
                activate: Box::new(|tray: &mut Self| tray.switcher.pick(Pick::NewDefault)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: "Share audio".into(),
                checked: self.audio.is_on(),
                enabled: self.audio.is_available(),
                activate: Box::new(|tray: &mut Self| tray.audio.set(!tray.audio.is_on())),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: if self.control.can_allow() {
                    "Let viewers control this computer (with a 2FA code)".into()
                } else {
                    "Let viewers control this computer (set up 2FA and a password first)".into()
                },
                checked: self.control.is_allowed(),
                enabled: self.control.can_allow(),
                activate: Box::new(|tray: &mut Self| {
                    let on = !tray.control.is_allowed();
                    match tray.control.allow(on) {
                        std::result::Result::Ok(()) if on => {
                            println!("Viewers that give a 2FA code may control this computer");
                        }
                        std::result::Result::Ok(()) => {
                            println!("Viewers can't control this computer")
                        }
                        Err(e) => eprintln!("Can't let viewers control this computer: {e:#}"),
                    }
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|_| quit(0, QUIT)),
                ..Default::default()
            }
            .into(),
        ]);
        menu
    }
}

/// Shows the tray icon, if the desktop has a tray.
pub fn start(
    switcher: Switcher,
    audience: Arc<Audience>,
    audio: Arc<Audio>,
    forward: Option<Arc<Forward>>,
    control: Arc<Control>,
) {
    let mut status = Status::now(&switcher, &audience, forward.as_deref());
    let tray = Tray {
        switcher: switcher.clone(),
        audio,
        control,
        status: status.clone(),
    };
    let handle = match tray.spawn() {
        std::result::Result::Ok(handle) => handle,
        Err(e) => {
            eprintln!("No tray icon: {e}");
            return;
        }
    };
    switcher.can_pick();
    let refresh = move || {
        loop {
            thread::sleep(REFRESH_INTERVAL);
            let now = Status::now(&switcher, &audience, forward.as_deref());
            if now == status {
                continue;
            }
            status = now.clone();
            let updated = handle.update(|tray| tray.status = now);
            if updated.is_none() {
                return; // the tray is gone
            }
        }
    };
    if let Err(e) = thread::Builder::new().name("tray".into()).spawn(refresh) {
        eprintln!("The tray icon won't follow viewers: {e}");
    }
}
