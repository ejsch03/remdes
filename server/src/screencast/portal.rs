//! The desktop's ScreenCast portal (org.freedesktop.portal.ScreenCast): it asks the user
//! which screen or window to share, then hands over a PipeWire stream of it.
//!
//! The default choice is remembered with a restore token, so later runs start without
//! asking.

use crate::base::{save, state_path};
use anyhow::{Context as _, Error, Result, bail, ensure};
use dbus::{
    Path as ObjectPath,
    arg::{AppendAll, PropMap, RefArg, Variant},
    blocking::{Connection, Proxy, stdintf::org_freedesktop_dbus::Properties},
    message::MatchRule,
};
use std::{
    fs,
    os::fd::{FromRawFd, IntoRawFd, OwnedFd},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";

/// `types`: let the user pick a monitor or a window.
const MONITOR_OR_WINDOW: u32 = 1 | 2;
/// `cursor_mode`: the cursor is drawn into the frames...
const CURSOR_EMBEDDED: u32 = 2;
/// ...or comes as metadata with them, for viewers to draw (see `super::pointer`).
const CURSOR_METADATA: u32 = 4;

/// Set to anything for the cursor drawn into the frames even where the desktop can give it
/// as metadata.
const EMBEDDED_CURSOR: &str = "REMDES_EMBEDDED_CURSOR";
/// `persist_mode`: forget the choice when the cast ends.
const DONT_PERSIST: u32 = 0;
/// `persist_mode`: remember the choice until the user revokes it.
const PERSIST_UNTIL_REVOKED: u32 = 2;
/// `source_type` of a stream.
const SOURCE_MONITOR: u64 = 1;
const SOURCE_WINDOW: u64 = 2;

/// What [`describe`] calls a window.
const WINDOW: &str = "a window";

/// Which screen or window to share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    /// The remembered default; the desktop asks (and the answer becomes the default)
    /// only when there's none yet.
    Default,
    /// Ask, and remember the answer as the new default.
    NewDefault,
    /// Ask, for this cast only.
    Once,
}

/// How long to wait for the user to pick what to share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// As long as it takes: there's nothing to share meanwhile (the server is starting).
    Unbounded,
    /// Up to [`PICK_TIMEOUT`], where giving up leaves something: what's shared stays, or a
    /// later try may get it without asking (once the screen is back, say).
    Bounded,
}

/// How long a [`Wait::Bounded`] pick may take.
const PICK_TIMEOUT: Duration = Duration::from_secs(300);
/// How long the portal gets to answer anything else.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// A saved choice comes back at once: after this long, the desktop is asking instead.
const NUDGE_AFTER: Duration = Duration::from_secs(2);

/// A running screen cast. Dropping it ends the cast: the portal closes the session
/// along with this D-Bus connection.
pub struct ScreenCast {
    _connection: Connection,
}

/// What [`open`] gives the capture: a connection to PipeWire and the stream's node.
pub struct Stream {
    pub cast: ScreenCast,
    pub pipewire: OwnedFd,
    pub node: u32,
    /// What's shared: "a screen", "a window", ...
    pub description: &'static str,
    /// The cursor comes as metadata with the frames, not drawn into them.
    pub cursor_meta: bool,
}

impl Stream {
    /// Whether it's a single window.
    pub fn is_window(&self) -> bool {
        self.description == WINDOW
    }
}

/// Where the restore token is kept between runs.
fn token_path() -> Option<PathBuf> {
    state_path("screencast-token")
}

fn load_token() -> Option<String> {
    let token = fs::read_to_string(token_path()?).ok()?;
    Some(token.trim().to_string()).filter(|t| !t.is_empty())
}

fn save_token(token: &str) {
    // It lets anyone who has it share the screen without asking.
    let saved = token_path().map(|path| save(&path, token.as_bytes()));
    if let Some(Err(e)) = saved {
        eprintln!("Couldn't save the screen-sharing choice: {e}");
    }
}

struct Portal {
    connection: Connection,
    /// Our unique bus name as it appears in request object paths.
    sender: String,
    requests: u32,
}

impl Portal {
    fn proxy(&self) -> Proxy<'_, &Connection> {
        self.connection.with_proxy(
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            REPLY_TIMEOUT,
        )
    }

    /// Calls a method that answers through a Request object, and waits for the Response:
    /// up to `timeout`, or for as long as it takes without one. `args` builds the
    /// arguments around the options it is given. `nudge` is said once the Response has
    /// taken [`NUDGE_AFTER`].
    fn request<A: AppendAll>(
        &mut self,
        method: &str,
        args: impl FnOnce(PropMap) -> A,
        timeout: Option<Duration>,
        mut nudge: Option<&str>,
    ) -> Result<PropMap> {
        self.requests += 1;
        let token = format!("remdes{}", self.requests);
        // Subscribe before calling, so a quick Response can't be missed.
        let path = format!(
            "/org/freedesktop/portal/desktop/request/{}/{token}",
            self.sender
        );
        let path = ObjectPath::new(path).map_err(Error::msg)?;
        let response = Arc::new(Mutex::new(None));
        let slot = response.clone();
        let rule =
            MatchRule::new_signal("org.freedesktop.portal.Request", "Response").with_path(path);
        self.connection
            .add_match(rule, move |reply: (u32, PropMap), _, _| {
                *slot.lock().unwrap() = Some(reply);
                false // one Response per request
            })?;

        let mut options = PropMap::new();
        options.insert("handle_token".into(), Variant(Box::new(token)));
        let _: (ObjectPath,) = self
            .proxy()
            .method_call(SCREEN_CAST, method, args(options))
            .with_context(|| format!("ScreenCast.{method}"))?;

        let start = Instant::now();
        loop {
            let reply = response.lock().unwrap().take();
            if let Some((code, results)) = reply {
                return match code {
                    0 => Ok(results),
                    1 => bail!("screen sharing was cancelled"),
                    _ => bail!("ScreenCast.{method} failed"),
                };
            }
            let waited = start.elapsed();
            if let Some(timeout) = timeout {
                ensure!(waited < timeout, "ScreenCast.{method} timed out");
            }
            if waited >= NUDGE_AFTER
                && let Some(nudge) = nudge.take()
            {
                println!("{nudge}");
            }
            self.connection.process(Duration::from_millis(100))?;
        }
    }
}

/// Asks the desktop for a screen cast and connects to the resulting PipeWire stream. If
/// the desktop asks the user, it waits for the answer as `wait` says.
pub fn open(pick: Pick, wait: Wait) -> Result<Stream> {
    let connection = Connection::new_session().context("connecting to the session bus")?;
    let sender = connection
        .unique_name()
        .trim_start_matches(':')
        .replace('.', "_");
    let mut portal = Portal {
        connection,
        sender,
        requests: 0,
    };

    let results = portal.request(
        "CreateSession",
        |mut options| {
            options.insert(
                "session_handle_token".into(),
                Variant(Box::new("remdes".to_string())),
            );
            (options,)
        },
        Some(REPLY_TIMEOUT),
        None,
    )?;
    let session = results
        .get("session_handle")
        .and_then(|v| v.0.as_str())
        .context("the portal returned no session")?;
    let session = ObjectPath::new(session.to_string()).map_err(Error::msg)?;

    let token = (pick == Pick::Default).then(load_token).flatten();
    // The cursor as metadata, where the desktop can give it.
    let modes: u32 = (portal.proxy().get(SCREEN_CAST, "AvailableCursorModes")).unwrap_or(0);
    let cursor_mode =
        match modes & CURSOR_METADATA != 0 && std::env::var_os(EMBEDDED_CURSOR).is_none() {
            true => CURSOR_METADATA,
            false => CURSOR_EMBEDDED,
        };
    let persist = match pick {
        Pick::Default | Pick::NewDefault => PERSIST_UNTIL_REVOKED,
        Pick::Once => DONT_PERSIST,
    };
    portal.request(
        "SelectSources",
        |mut options| {
            let mut set =
                |key: &str, value: Box<dyn RefArg>| options.insert(key.into(), Variant(value));
            set("types", Box::new(MONITOR_OR_WINDOW));
            set("multiple", Box::new(false));
            set("cursor_mode", Box::new(cursor_mode));
            set("persist_mode", Box::new(persist));
            if let Some(token) = token.clone() {
                set("restore_token", Box::new(token));
            }
            (session.clone(), options)
        },
        Some(REPLY_TIMEOUT),
        None,
    )?;

    match pick {
        Pick::Default if token.is_none() => println!(
            "Choose what to share by default in the desktop's dialog (the main screen, say)..."
        ),
        Pick::Default => {}
        Pick::NewDefault => println!("Choose what to share by default in the desktop's dialog..."),
        Pick::Once => println!("Choose what to share in the desktop's dialog..."),
    }
    // Said if the desktop asks after all, or the user can't tell anything waits for them.
    let nudge = (token.is_some() && wait == Wait::Unbounded).then_some(
        "Choose what to share by default in the desktop's dialog (the saved choice didn't work)...",
    );
    let timeout = match wait {
        Wait::Unbounded => None,
        Wait::Bounded => Some(PICK_TIMEOUT),
    };
    let results = portal.request(
        "Start",
        |options| (session.clone(), "", options),
        timeout,
        nudge,
    )?;
    if persist == PERSIST_UNTIL_REVOKED
        && let Some(token) = results.get("restore_token").and_then(|v| v.0.as_str())
    {
        save_token(token);
    }
    // `streams` is a(ua{sv}): each stream's PipeWire node id and properties.
    let stream = results
        .get("streams")
        .and_then(|streams| streams.0.as_iter()?.next())
        .context("the portal returned no stream")?;
    let mut fields = stream.as_iter().context("the portal returned no stream")?;
    let node = fields
        .next()
        .and_then(|node| node.as_u64())
        .context("the portal returned no stream")?;
    let description = fields.next().map_or("a screen", describe);

    let (fd,): (dbus::arg::OwnedFd,) = portal
        .proxy()
        .method_call(SCREEN_CAST, "OpenPipeWireRemote", (session, PropMap::new()))
        .context("ScreenCast.OpenPipeWireRemote")?;
    // SAFETY: the descriptor is ours alone from here on.
    let pipewire = unsafe { OwnedFd::from_raw_fd(fd.into_raw_fd()) };

    Ok(Stream {
        cast: ScreenCast {
            _connection: portal.connection,
        },
        pipewire,
        node: u32::try_from(node)?,
        description,
        cursor_meta: cursor_mode == CURSOR_METADATA,
    })
}

/// Describes a stream from its properties (an a{sv}): "a screen", "a window", ... Its
/// size comes from the stream itself: the portal's can be off (KDE gives virtual screens
/// the main screen's).
fn describe(properties: &dyn RefArg) -> &'static str {
    // A dict reads as a flat sequence of keys and values.
    let mut items = properties.as_iter().into_iter().flatten();
    while let (Some(key), Some(value)) = (items.next(), items.next()) {
        if key.as_str() == Some("source_type") {
            return match value.as_u64() {
                Some(SOURCE_MONITOR) => "a screen",
                Some(SOURCE_WINDOW) => WINDOW,
                _ => "a virtual screen",
            };
        }
    }
    "a screen"
}
