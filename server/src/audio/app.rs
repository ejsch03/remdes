//! Linux: which of the sound streams PipeWire plays belong to the app whose window is
//! shared, and links from those (and only those) to our recording stream.
//!
//! The desktop doesn't say which app a shared window belongs to, but KWin names the
//! window's video node after the app's desktop file, and knows every window's process.
//! So a sound stream is the app's if its process, or else the closest ancestor with a
//! window, has one of the app's windows. For processes without any window above them,
//! the systemd unit decides (desktops start each app in one of its own, named after the
//! desktop file too), or the name the stream goes by.

use super::windows::{Windows, app_name};
use crate::*;
use ::pipewire as pw;
use pw::{
    client::{Client, ClientListener},
    link::Link,
    node::{Node, NodeListener},
    properties::properties,
    spa::utils::dict::DictRef,
    types::ObjectType,
};
use std::{
    cell::RefCell,
    fs,
    rc::{Rc, Weak},
};

/// How KWin names its video nodes: this, then the window's desktop file (or the screen).
const KWIN_PREFIX: &str = "kwin-screencast-";

/// Last parts of reverse-DNS app IDs that say nothing about the app
/// (`com.spotify.Client`).
const GENERIC: [&str; 6] = ["app", "browser", "client", "desktop", "main", "player"];

/// How long a list of the windows stays good. Apps that start playing are looked up in
/// it, which rarely happens more often.
const WINDOWS_AGE: Duration = Duration::from_secs(1);

/// The app a KWin video node shows a window of, as its desktop file's name: empty if it
/// has none.
fn app_of_video_node(name: &str) -> Option<String> {
    name.strip_prefix(KWIN_PREFIX).map(app_name)
}

/// Undoes systemd's escaping of unit names (`\x2d` for `-`, ...).
fn unescape(unit: &str) -> String {
    let mut bytes = Vec::with_capacity(unit.len());
    let mut rest = unit.as_bytes();
    while let [first, tail @ ..] = rest {
        let code = (rest.starts_with(b"\\x"))
            .then(|| rest.get(2..4))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match code {
            Some(byte) => {
                bytes.push(byte);
                rest = &rest[4..];
            }
            None => {
                bytes.push(*first);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The app whose unit a process runs in, from its `/proc/<pid>/cgroup`: units are named
/// `app[-launcher]-<app>[@random].service` or `app[-launcher]-<app>-<random>.scope`.
fn app_of_cgroup(cgroup: &str) -> Option<String> {
    cgroup.trim().split('/').rev().find_map(|unit| {
        let unit = unit.strip_prefix("app-")?;
        let name = match unit.strip_suffix(".service") {
            Some(service) => service.split('@').next()?,
            None => unit.strip_suffix(".scope")?.rsplit_once('-')?.0,
        };
        // The app's own dashes are escaped.
        let app = name.rsplit('-').next()?;
        (!app.is_empty()).then(|| unescape(app))
    })
}

fn app_of_process(pid: u32) -> Option<String> {
    app_of_cgroup(&fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?)
}

/// Letters and digits only, in lower case: "Google Chrome" and "google-chrome" are one.
fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether an app goes by `name`: its desktop file's name, or the last part of it
/// (`org.mozilla.firefox` is firefox).
fn goes_by(app: &str, name: &str) -> bool {
    let name = normalize(name);
    if name.is_empty() {
        return false;
    }
    let last = normalize(app.rsplit('.').next().unwrap_or(app));
    name == normalize(app) || (name == last && !GENERIC.contains(&last.as_str()))
}

/// Who plays a sound stream, as the stream and its client tell.
#[derive(Clone, Debug, Default)]
struct Identity {
    names: Vec<String>,
    pids: Vec<u32>,
}

impl Identity {
    fn of(props: &DictRef) -> Self {
        let get =
            |keys: &[&str]| -> Vec<&str> { keys.iter().filter_map(|k| props.get(k)).collect() };
        let names = get(&[
            "application.process.binary",
            "application.name",
            "application.id",
            "pipewire.access.portal.app_id",
        ]);
        // What the kernel says (the sound server, for clients of PulseAudio's kind), and
        // what the client says.
        let pids = get(&["pipewire.sec.pid", "application.process.id"]);
        Self {
            names: names.into_iter().map(str::to_owned).collect(),
            pids: pids.into_iter().filter_map(|p| p.parse().ok()).collect(),
        }
    }

    /// Whether it's one of the app's processes, going by the windows; then by its unit
    /// or name.
    fn is(&self, app: &str, windows: &Windows, unit: impl Fn(u32) -> Option<String>) -> bool {
        if let Some(ours) = (self.pids.iter()).find_map(|&pid| windows.belongs_to(pid, app)) {
            return ours;
        }
        // Everything without a name would go by the same.
        let app_name = normalize(app);
        !app_name.is_empty()
            && ((self.pids.iter().filter_map(|&pid| unit(pid)))
                .any(|unit| normalize(&unit) == app_name)
                || self.names.iter().any(|name| goes_by(app, name)))
    }
}

/// A sound stream some app plays.
struct Playing {
    client: Option<u32>,
    identity: Identity,
    /// Whether it's the shared window's app that plays it.
    ours: bool,
    // Declared first, so it unregisters before the proxy goes.
    _listener: NodeListener,
    _proxy: Node,
}

struct Owner {
    identity: Identity,
    _listener: ClientListener,
    _proxy: Client,
}

struct Port {
    node: u32,
    output: bool,
    channel: String,
}

/// Which of our channels (left, right) a port's channel goes to.
fn sides(channel: &str) -> &'static [&'static str] {
    match channel {
        "FL" | "SL" | "RL" | "FLC" => &["FL"],
        "FR" | "SR" | "RR" | "FRC" => &["FR"],
        "LFE" => &[],
        // Mono, the center, and whatever has no name.
        _ => &["FL", "FR"],
    }
}

/// What a stream and its client go by.
fn names_of(playing: &Playing, owner: Option<&Owner>) -> Vec<String> {
    let owner = owner.into_iter().flat_map(|owner| &owner.identity.names);
    owner.chain(&playing.identity.names).cloned().collect()
}

/// The processes of a stream and its client: the client's first, which the kernel knows.
fn pids_of(playing: &Playing, owner: Option<&Owner>) -> Vec<u32> {
    let owner = owner.into_iter().flat_map(|owner| &owner.identity.pids);
    owner.chain(&playing.identity.pids).copied().collect()
}

/// What's on PipeWire that matters here.
struct Graph {
    core: pw::core::CoreRc,
    registry: pw::registry::RegistryRc,
    /// The node that shows the window, and the app it belongs to once that's known.
    video: u32,
    app: Option<String>,
    /// The windows on the desktop, and since when they're known.
    windows: Windows,
    windows_at: Option<Instant>,
    /// Our recording stream's node, once it has one.
    own: Option<u32>,
    playing: HashMap<u32, Playing>,
    owners: HashMap<u32, Owner>,
    ports: HashMap<u32, Port>,
    /// Links by output and input port. They go away with their proxies.
    links: HashMap<(u32, u32), Link>,
}

impl Graph {
    /// Takes in a new object.
    fn add(
        &mut self,
        this: &Weak<RefCell<Self>>,
        object: &pw::registry::GlobalObject<&DictRef>,
    ) -> Result<()> {
        let Some(props) = object.props else {
            return Ok(());
        };
        let (id, this) = (object.id, this.clone());
        match object.type_ {
            ObjectType::Node if id == self.video => {
                self.app = props.get("node.name").and_then(app_of_video_node);
                self.identify(|_| true);
            }
            ObjectType::Node if props.get("media.class") == Some("Stream/Output/Audio") => {
                let proxy: Node = self.registry.bind(object)?;
                let listener = proxy
                    .add_listener_local()
                    .info(move |info| {
                        let (Some(graph), Some(props)) = (this.upgrade(), info.props()) else {
                            return;
                        };
                        let mut graph = graph.borrow_mut();
                        if let Some(playing) = graph.playing.get_mut(&id) {
                            playing.identity = Identity::of(props);
                            graph.identify(|node| node == id);
                            graph.link();
                        }
                    })
                    .register();
                let playing = Playing {
                    client: props.get("client.id").and_then(|id| id.parse().ok()),
                    identity: Identity::default(),
                    ours: false,
                    _listener: listener,
                    _proxy: proxy,
                };
                self.playing.insert(id, playing);
            }
            ObjectType::Client => {
                let proxy: Client = self.registry.bind(object)?;
                let listener = proxy
                    .add_listener_local()
                    .info(move |info| {
                        let (Some(graph), Some(props)) = (this.upgrade(), info.props()) else {
                            return;
                        };
                        let mut graph = graph.borrow_mut();
                        if let Some(owner) = graph.owners.get_mut(&id) {
                            owner.identity = Identity::of(props);
                            let playing = graph.playing.iter();
                            let streams: Vec<u32> = playing
                                .filter(|(_, p)| p.client == Some(id))
                                .map(|(&node, _)| node)
                                .collect();
                            if !streams.is_empty() {
                                graph.identify(|node| streams.contains(&node));
                                graph.link();
                            }
                        }
                    })
                    .register();
                let owner = Owner {
                    identity: Identity::default(),
                    _listener: listener,
                    _proxy: proxy,
                };
                self.owners.insert(id, owner);
            }
            ObjectType::Port => {
                let Some(node) = props.get("node.id").and_then(|id| id.parse().ok()) else {
                    return Ok(());
                };
                let port = Port {
                    node,
                    output: props.get("port.direction") == Some("out"),
                    channel: props.get("audio.channel").unwrap_or_default().to_owned(),
                };
                self.ports.insert(id, port);
            }
            _ => return Ok(()),
        }
        self.link();
        Ok(())
    }

    fn remove(&mut self, id: u32) {
        self.playing.remove(&id);
        self.owners.remove(&id);
        if self.ports.remove(&id).is_some() {
            self.links
                .retain(|(output, input), _| *output != id && *input != id);
        }
        if id == self.video {
            // Node ids are reused: whatever gets this one next isn't the window.
            self.video = pw::constants::ID_ANY;
            self.app = None;
            self.links.clear();
        }
    }

    /// Finds out whether the shared window's app plays these streams.
    fn identify(&mut self, which: impl Fn(u32) -> bool) {
        let Some(app) = &self.app else { return };
        for (&node, playing) in &mut self.playing {
            let owner = playing.client.and_then(|id| self.owners.get(&id));
            let identity = Identity {
                names: names_of(playing, owner),
                pids: pids_of(playing, owner),
            };
            if !which(node) || identity.pids.is_empty() && identity.names.is_empty() {
                continue;
            }
            if self.windows_at.is_none_or(|at| at.elapsed() > WINDOWS_AGE) {
                self.windows = Windows::list();
                self.windows_at = Some(Instant::now());
            }
            playing.ours = identity.is(app, &self.windows, app_of_process);
        }
    }

    /// Links the app's streams to ours, where they aren't yet, and unlinks the rest.
    fn link(&mut self) {
        let Some(own) = self.own else { return };
        let mut wanted = Vec::new();
        for (&output, from) in self.ports.iter().filter(|(_, p)| p.output) {
            if !self.playing.get(&from.node).is_some_and(|p| p.ours) {
                continue;
            }
            for (&input, to) in self
                .ports
                .iter()
                .filter(|(_, p)| !p.output && p.node == own)
            {
                if sides(&from.channel).contains(&to.channel.as_str()) {
                    wanted.push((output, input));
                }
            }
        }
        self.links.retain(|ports, _| wanted.contains(ports));
        for ports @ (output, input) in wanted {
            if self.links.contains_key(&ports) {
                continue;
            }
            let props = properties! {
                "link.output.port" => output.to_string(),
                "link.input.port" => input.to_string(),
                "object.linger" => "false",
            };
            match self.core.create_object::<Link>("link-factory", &props) {
                std::result::Result::Ok(link) => {
                    self.links.insert(ports, link);
                }
                Err(e) => eprintln!("Audio: can't link a stream: {e}"),
            }
        }
    }
}

/// Links the sound streams of the app whose window a video node shows to a recording
/// stream, as they come and go, for as long as this lives.
pub struct AppLinks {
    graph: Rc<RefCell<Graph>>,
    _done: pw::core::Listener,
    _listener: pw::registry::Listener,
}

impl AppLinks {
    pub fn new(core: &pw::core::CoreRc, video: u32) -> Result<Self> {
        let registry = core.get_registry_rc()?;
        let graph = Rc::new(RefCell::new(Graph {
            core: core.clone(),
            registry: registry.clone(),
            video,
            app: None,
            windows: Windows::default(),
            windows_at: None,
            own: None,
            playing: HashMap::new(),
            owners: HashMap::new(),
            ports: HashMap::new(),
            links: HashMap::new(),
        }));
        let (added, removed) = (Rc::downgrade(&graph), Rc::downgrade(&graph));
        let listener = registry
            .add_listener_local()
            .global(move |object| {
                if let Some(graph) = added.upgrade()
                    && let Err(e) = graph.borrow_mut().add(&added, object)
                {
                    eprintln!("Audio: {e:#}");
                }
            })
            .global_remove(move |id| {
                if let Some(graph) = removed.upgrade() {
                    graph.borrow_mut().remove(id);
                }
            })
            .register();
        // The registry lists what exists; after that, the window's node is known or
        // there's none.
        let listed = Rc::downgrade(&graph);
        let done = core
            .add_listener_local()
            .done(move |_, _| {
                let Some(graph) = listed.upgrade() else {
                    return;
                };
                match &graph.borrow().app {
                    Some(app) if app.is_empty() => println!("Sharing only the window's audio"),
                    Some(app) => println!("Sharing only the audio of {app}"),
                    None => println!(
                        "Sharing no audio: the desktop doesn't say which app the window belongs to"
                    ),
                }
            })
            .register();
        core.sync(0)?;
        Ok(Self {
            graph,
            _done: done,
            _listener: listener,
        })
    }

    /// Tells which node the recording stream is.
    pub fn record_into(&self) -> impl Fn(u32) + use<> {
        let graph = Rc::downgrade(&self.graph);
        move |node| {
            if let Some(graph) = graph.upgrade() {
                let mut graph = graph.borrow_mut();
                if graph.own != Some(node) {
                    graph.own = Some(node);
                    graph.link();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_nodes_name_the_app() {
        let app = |name| app_of_video_node(name);
        assert_eq!(app("kwin-screencast-firefox").as_deref(), Some("firefox"));
        assert_eq!(
            app("kwin-screencast-/usr/share/applications/org.kde.konsole.desktop").as_deref(),
            Some("org.kde.konsole")
        );
        assert_eq!(app("kwin-screencast-").as_deref(), Some(""));
        assert_eq!(app("gnome-shell"), None);
    }

    #[test]
    fn units_name_the_app() {
        let app = |unit: &str| {
            app_of_cgroup(&format!(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}\n"
            ))
        };
        assert_eq!(app("app-discord-136782.scope").as_deref(), Some("discord"));
        assert_eq!(
            app("app-dev.zed.Zed@e6175ed838b5412895361c8f7075c1c6.service").as_deref(),
            Some("dev.zed.Zed")
        );
        assert_eq!(
            app("app-flatpak-com.spotify.Client-1234.scope").as_deref(),
            Some("com.spotify.Client")
        );
        assert_eq!(
            app("app-google\\x2dchrome@abc.service").as_deref(),
            Some("google-chrome")
        );
        assert_eq!(
            app("app-org.kde.konsole@abc.service/tab(12).scope").as_deref(),
            Some("org.kde.konsole")
        );
        assert_eq!(app("pipewire-pulse.service"), None);
        assert_eq!(app_of_cgroup("0::/"), None);
    }

    #[test]
    fn streams_without_windows_match_by_unit_or_name() {
        // Process IDs stand for the units they run in here.
        let units = ["discord", "org.kde.konsole"];
        let is = |names: &[&str], pids: &[u32], app: &str| {
            let identity = Identity {
                names: names.iter().map(|s| s.to_string()).collect(),
                pids: pids.to_vec(),
            };
            identity.is(app, &Windows::default(), |pid| {
                units.get(pid as usize).map(|unit| unit.to_string())
            })
        };
        // Discord's stream goes by another name, but runs in its unit.
        assert!(is(&["WEBRTC VoiceEngine"], &[9, 0], "discord"));
        assert!(!is(&["WEBRTC VoiceEngine"], &[9, 0], "firefox"));
        // Started from a terminal, so it's in the terminal's unit.
        assert!(is(&["mpv"], &[1], "mpv"));
        assert!(is(&["Firefox"], &[], "org.mozilla.firefox"));
        assert!(is(&["chrome", "Google Chrome"], &[], "google-chrome"));
        // "client" isn't a name to go by.
        assert!(!is(&["client"], &[], "com.spotify.Client"));
        assert!(is(&["com.spotify.Client"], &[], "com.spotify.Client"));
        assert!(!is(&["firefox-dev"], &[], "firefox"));
        // Nothing goes by no name.
        assert!(!is(&[""], &[], ""));
        assert!(!is(&[""], &[], "..."));
    }

    #[test]
    fn channels_go_to_their_side() {
        assert_eq!(sides("FL"), ["FL"]);
        assert_eq!(sides("RR"), ["FR"]);
        assert_eq!(sides("MONO"), ["FL", "FR"]);
        assert!(sides("LFE").is_empty());
    }
}
