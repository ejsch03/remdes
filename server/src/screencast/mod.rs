//! Linux capture: the desktop's ScreenCast portal picks a screen or window and hands
//! over a PipeWire stream of it. Each frame is copied into an OpenGL texture on the
//! NVIDIA GPU, which NVENC encodes from. Frames arrive as DMA-BUFs (GPU memory, copied
//! on the GPU) when the compositor can share them, otherwise in shared memory.
//!
//! The cast starts when the server starts (with the remembered default, so the user is
//! asked only the first time) and runs for the server's lifetime, or until what's shared
//! goes away; frames are only encoded while a viewer is connected. A [`Switcher`] moves
//! it to another screen or window without disturbing viewers.
//!
//! Compositors send a frame when the picture changes, and nothing else. While it doesn't,
//! [`Pace`] decides when it's sent again.

mod gl;
mod inbox;
mod pointer;
mod portal;
mod scale;
mod timer;
mod warm;

pub use portal::Pick;

use crate::audio::{Scope, SharedScope};
use crate::*;
use common::{
    cursor::{Place, cursor_packet},
    proto::MAX_PACKET,
};
pub(crate) use gl::{DmaBuf, Gpu, Images, Plane};
use inbox::{BUFFERS, Bell, Frame, Inbox};
use pipewire as pw;
use pointer::{Pointer, meta_size};
use portal::Wait;
use pw::{properties::properties, spa};
use spa::{
    buffer::{Data, DataType},
    param::{
        ParamType,
        format::{FormatProperties, MediaSubtype, MediaType},
        format_utils,
        video::{VideoFlags, VideoFormat, VideoInfoRaw},
    },
    pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value, serialize::PodSerializer},
    utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, SpaTypes},
};
use std::{
    cell::{Cell, RefCell},
    io::Cursor,
    os::fd::OwnedFd,
    path::Path,
    rc::Rc,
    sync::{atomic::AtomicBool, mpsc},
};
use timer::Timer;

/// What to capture: a PipeWire node, through the portal's connection when the portal
/// picked it.
struct Source {
    /// Keeps the portal's cast going; `None` for a node given with `--node`.
    cast: Option<portal::ScreenCast>,
    pipewire: Option<OwnedFd>,
    node: u32,
    /// What's shared: "a screen", "a window", ...
    description: String,
    /// Whose sound goes with it.
    scope: Scope,
    /// Its cursor comes as metadata, not drawn into the frames.
    cursor_meta: bool,
}

/// What the capture thread is told.
enum Message {
    /// Share this instead.
    Switch(Source),
    /// What a cast (the number says which) showed is gone, and why.
    Gone(u64, String),
    /// Viewers came, left or need something.
    Wake,
}

/// Whose sound goes with what a video node shows.
const fn scope_of(node: u32, is_window: bool) -> Scope {
    if is_window {
        Scope::Window { node }
    } else {
        Scope::Everything
    }
}

impl Source {
    /// Whether it's a screen the desktop shared, which it can share again by itself when
    /// the stream ends (as KDE's does when the screen wakes up).
    const fn is_restorable(&self) -> bool {
        self.cast.is_some() && matches!(self.scope, Scope::Everything)
    }

    fn from_portal(pick: Pick, wait: Wait) -> Result<Self> {
        let stream = portal::open(pick, wait)?;
        Ok(Self {
            node: stream.node,
            description: stream.description.into(),
            scope: scope_of(stream.node, stream.is_window()),
            cast: Some(stream.cast),
            pipewire: Some(stream.pipewire),
            cursor_meta: stream.cursor_meta,
        })
    }
}

/// The screen cast, running on a thread of its own.
pub struct Capture {
    audience: Arc<Audience>,
    switcher: Switcher,
}

impl Capture {
    /// Starts the screen cast: of the default screen or window, through the desktop's
    /// portal (which asks the user the first time, and gets as long as they take to
    /// answer), or straight from a PipeWire node given with `--node`.
    pub fn new(cfg: &Config) -> Result<Self> {
        let source = match cfg.node() {
            Some(node) => Source {
                cast: None,
                pipewire: None,
                node,
                description: format!("PipeWire node {node}"),
                scope: scope_of(node, cfg.node_is_window()),
                cursor_meta: cfg.node_cursor_meta(),
            },
            None => Source::from_portal(Pick::Default, Wait::Unbounded)?,
        };
        println!("Sharing {}", source.description);
        let audience = Arc::<Audience>::default();
        let (encoder, send, interval) = (cfg.encoder(), cfg.send_config(), cfg.tps());
        let (gpu, warm) = (cfg.gpu().map(Path::to_owned), cfg.warm_gpu());
        let switcher = Switcher {
            messages: Arc::new(Mutex::new(None)),
            sharing: Arc::new(Mutex::new(Some(source.description.clone()))),
            format: Arc::default(),
            scope: SharedScope::new(source.scope),
            picking: Arc::default(),
            can_pick: Arc::default(),
            restorable: Arc::new(AtomicBool::new(source.is_restorable())),
        };

        let (ready, started) = mpsc::channel();
        let thread_audience = audience.clone();
        let thread_switcher = switcher.clone();
        thread::Builder::new()
            .name("capture".into())
            .spawn(move || {
                let renditions = Renditions::new(encoder, send, interval);
                let run = run(
                    source,
                    gpu.as_deref(),
                    warm,
                    &thread_switcher,
                    renditions,
                    thread_audience,
                    &ready,
                );
                let error = match run {
                    std::result::Result::Ok(()) => anyhow!("the screen cast ended"),
                    Err(e) => e,
                };
                // Before the cast starts, the error goes back to `new`. After that the
                // server can't stream anything anymore, so it stops.
                if let Err(mpsc::SendError(Err(e))) = ready.send(Err(error)) {
                    eprintln!("Nothing to share anymore: {e:#}");
                    quit(1, GONE);
                }
            })?;
        started.recv()??;
        Ok(Self { audience, switcher })
    }

    /// Moves the capture to another screen or window.
    pub fn switcher(&self) -> Switcher {
        self.switcher.clone()
    }

    /// Whose sound goes with what's shared.
    pub fn scope(&self) -> SharedScope {
        self.switcher.scope.clone()
    }

    /// Everyone watching.
    pub fn audience(&self) -> Arc<Audience> {
        self.audience.clone()
    }

    /// Streams to `viewer`, along with everyone else watching, until the returned
    /// session is stopped.
    pub fn start(&self, _cfg: &Config, viewer: Arc<Viewer>) -> Result<Session> {
        let session = Session {
            id: self.audience.join(viewer),
            audience: self.audience.clone(),
        };
        // Once joined, it's told when that ends.
        if self.switcher.sharing.lock().unwrap().is_none() {
            session.stop();
            bail!("nothing is shared at the moment");
        }
        Ok(session)
    }
}

/// Moves the capture to another screen or window; viewers stay connected and see the
/// new one from its first frame.
#[derive(Clone)]
pub struct Switcher {
    /// To the capture thread, once it's running.
    messages: Arc<Mutex<Option<pw::channel::Sender<Message>>>>,
    /// What's shared: "a screen", "a window", ...; nothing once it's gone.
    sharing: Arc<Mutex<Option<String>>>,
    /// Its size and frame rate, once the stream has negotiated them.
    format: Arc<Mutex<Option<String>>>,
    /// Whose sound goes with it.
    scope: SharedScope,
    /// The desktop's dialog is open: one at a time (taken with Acquire, given back with
    /// Release, as a lock is).
    picking: Arc<AtomicBool>,
    /// Whether the user can pick something else once what's shared is gone.
    can_pick: Arc<AtomicBool>,
    /// What's shared is a screen that can be shared again without asking.
    restorable: Arc<AtomicBool>,
}

impl Switcher {
    /// What's shared, such as "a screen (2560x1440, up to 144 fps)".
    pub fn sharing(&self) -> String {
        let sharing = self.sharing.lock().unwrap().clone();
        match (sharing, &*self.format.lock().unwrap()) {
            (Some(sharing), Some(format)) => format!("{sharing} ({format})"),
            (Some(sharing), None) => sharing,
            (None, _) => "nothing".into(),
        }
    }

    /// Keeps the capture thread waiting for another pick when what's shared is gone.
    pub fn can_pick(&self) {
        self.can_pick.store(true, Ordering::Relaxed);
    }

    /// Shares the default screen again once the desktop lets it, on a thread of its own:
    /// it tries after a second, then less and less often, until something is shared.
    fn restore(&self) {
        let switcher = self.clone();
        let restore = move || {
            let mut complained = false;
            for attempt in 1..u32::MAX {
                thread::sleep(RESTORE_DELAY * attempt.min(RESTORE_BACKOFF));
                // Something was picked meanwhile.
                if switcher.sharing.lock().unwrap().is_some() {
                    return;
                }
                if switcher.picking.swap(true, Ordering::Acquire) {
                    continue;
                }
                let source = Source::from_portal(Pick::Default, Wait::Bounded);
                switcher.picking.store(false, Ordering::Release);
                match source {
                    std::result::Result::Ok(source) => {
                        let messages = switcher.messages.lock().unwrap();
                        if let Some(messages) = messages.as_ref() {
                            let _ = messages.send(Message::Switch(source));
                        }
                        return;
                    }
                    Err(e) if !std::mem::replace(&mut complained, true) => {
                        eprintln!("Can't share the screen again yet ({e:#}): trying on");
                    }
                    Err(_) => {}
                }
            }
        };
        if let Err(e) = thread::Builder::new().name("restore".into()).spawn(restore) {
            eprintln!("Can't share the screen again: {e}");
        }
    }

    /// Asks the desktop what to share instead, on a thread of its own (the dialog waits
    /// for the user), unless it's asking already.
    pub fn pick(&self, pick: Pick) {
        if self.picking.swap(true, Ordering::Acquire) {
            return;
        }
        let switcher = self.clone();
        let spawned = thread::Builder::new().name("pick".into()).spawn(move || {
            match Source::from_portal(pick, Wait::Bounded) {
                std::result::Result::Ok(source) => {
                    let messages = switcher.messages.lock().unwrap();
                    let switch = messages.as_ref().map(|m| m.send(Message::Switch(source)));
                    if !matches!(switch, Some(std::result::Result::Ok(()))) {
                        eprintln!("The capture isn't running");
                    }
                }
                Err(e) => eprintln!("Still sharing {}: {e:#}", switcher.sharing()),
            }
            switcher.picking.store(false, Ordering::Release);
        });
        if let Err(e) = spawned {
            eprintln!("Can't ask what to share: {e}");
            self.picking.store(false, Ordering::Release);
        }
    }
}

/// One viewer's stream.
pub struct Session {
    audience: Arc<Audience>,
    id: u64,
}

impl Session {
    /// Whether streaming failed, e.g. because NVENC couldn't start.
    pub fn is_finished(&self) -> bool {
        self.audience.failure(self.id).is_some()
    }

    /// Stops streaming to this viewer; returns why streaming failed, if it did.
    pub fn stop(self) -> Option<String> {
        self.audience.leave(self.id)
    }
}

/// What viewers are told when what's shared goes away.
const GONE: &str = "what was shared is gone";

/// The first try at sharing a screen again comes this long after it's gone...
const RESTORE_DELAY: Duration = Duration::from_secs(1);

/// ...and each later one a delay longer, up to this many delays.
const RESTORE_BACKOFF: u32 = 15;

/// Pixel formats taken: PipeWire's name, the DRM name (for DMA-BUFs), and whether the
/// bytes are in BGR order (else RGB). All are 4 bytes per pixel.
const FORMATS: [(VideoFormat, u32, bool); 4] = [
    (VideoFormat::BGRx, fourcc(b"XR24"), true),
    (VideoFormat::BGRA, fourcc(b"AR24"), true),
    (VideoFormat::RGBx, fourcc(b"XB24"), false),
    (VideoFormat::RGBA, fourcc(b"AB24"), false),
];

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

fn property(key: FormatProperties, value: Value) -> Property {
    Property {
        key: key.as_raw(),
        flags: PropertyFlags::empty(),
        value,
    }
}

/// Choice among `values`, the first being the preferred one.
fn choose<T: Copy + spa::pod::CanonicalFixedSizedPod>(
    values: &[T],
    wrap: impl Fn(Choice<T>) -> ChoiceValue,
) -> Value {
    let choice = ChoiceEnum::Enum {
        default: values[0],
        alternatives: values.to_vec(),
    };
    Value::Choice(wrap(Choice(ChoiceFlags::empty(), choice)))
}

fn range<T: spa::pod::CanonicalFixedSizedPod>(default: T, min: T, max: T) -> ChoiceEnum<T> {
    ChoiceEnum::Range { default, min, max }
}

/// A format to offer the producer: any frame rate, in one of `formats`, as a DMA-BUF in
/// one of the `modifiers` layouts or (if there are none) in shared memory. It says
/// nothing of the size: KWin offers to scale the picture to any, and a size wished for
/// here would win over the screen's own.
fn format_param(formats: &[VideoFormat], modifiers: &[u64]) -> Result<Vec<u8>> {
    let ids: Vec<Id> = formats.iter().map(|f| Id(f.as_raw())).collect();
    let mut properties = vec![
        property(
            FormatProperties::MediaType,
            Value::Id(Id(MediaType::Video.as_raw())),
        ),
        property(
            FormatProperties::MediaSubtype,
            Value::Id(Id(MediaSubtype::Raw.as_raw())),
        ),
        property(FormatProperties::VideoFormat, choose(&ids, ChoiceValue::Id)),
        property(
            FormatProperties::VideoFramerate,
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                range(
                    Fraction { num: 0, denom: 1 },
                    Fraction { num: 0, denom: 1 },
                    Fraction {
                        num: 1000,
                        denom: 1,
                    },
                ),
            ))),
        ),
    ];
    if !modifiers.is_empty() {
        // The producer picks the layout (and allocates the buffers).
        let modifiers: Vec<i64> = modifiers.iter().map(|&m| m as i64).collect();
        properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: choose(&modifiers, ChoiceValue::Long),
        });
    }
    serialize(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties,
    })
}

/// Every format to offer, preferred first: DMA-BUFs in the layouts this GPU can import,
/// then shared memory.
fn format_params(gpu: &Gpu) -> Result<Vec<Vec<u8>>> {
    let mut params = Vec::new();
    for (format, fourcc, _) in FORMATS {
        let modifiers = gpu.dmabuf_modifiers(fourcc);
        if !modifiers.is_empty() {
            params.push(format_param(&[format], &modifiers)?);
        }
    }
    let all: Vec<VideoFormat> = FORMATS.iter().map(|(format, ..)| *format).collect();
    params.push(format_param(&all, &[])?);
    Ok(params)
}

/// The buffers to receive frames in, preferred first: enough of them, or as many as the
/// producer has; with the cursor's metadata, if it's to come.
fn buffers_params(dmabuf: bool, cursor_meta: bool) -> Result<Vec<Vec<u8>>> {
    let types = if dmabuf {
        1 << DataType::DmaBuf.as_raw()
    } else {
        1 << DataType::MemFd.as_raw() | 1 << DataType::MemPtr.as_raw()
    };
    let property = |key, value| Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    };
    let count = range(BUFFERS, BUFFERS, 64);
    let count = Value::Choice(ChoiceValue::Int(Choice(ChoiceFlags::empty(), count)));
    let param = |properties| {
        serialize(Object {
            type_: SpaTypes::ObjectParamBuffers.as_raw(),
            id: ParamType::Buffers.as_raw(),
            properties,
        })
    };
    let types = property(spa::sys::SPA_PARAM_BUFFERS_dataType, Value::Int(types));
    let count = property(spa::sys::SPA_PARAM_BUFFERS_buffers, count);
    let mut params = vec![param(vec![count, types.clone()])?, param(vec![types])?];
    if cursor_meta {
        let size = range(meta_size(64), meta_size(1), meta_size(256));
        params.push(serialize(Object {
            type_: SpaTypes::ObjectParamMeta.as_raw(),
            id: ParamType::Meta.as_raw(),
            properties: vec![
                property(
                    spa::sys::SPA_PARAM_META_type,
                    Value::Id(spa::utils::Id(spa::sys::SPA_META_Cursor)),
                ),
                property(
                    spa::sys::SPA_PARAM_META_size,
                    Value::Choice(ChoiceValue::Int(Choice(ChoiceFlags::empty(), size))),
                ),
            ],
        })?);
    }
    Ok(params)
}

fn serialize(object: Object) -> Result<Vec<u8>> {
    let (pod, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .map_err(|e| anyhow!("building a PipeWire parameter: {e:?}"))?;
    Ok(pod.into_inner())
}

/// Runs the screen cast until it ends, switching to the sources the [`Switcher`] hands
/// over. Reports `Ok` on `ready` once frames can flow.
fn run(
    source: Source,
    wanted: Option<&Path>,
    warm: Option<u8>,
    switcher: &Switcher,
    renditions: Renditions<Gpu>,
    audience: Arc<Audience>,
    ready: &mpsc::Sender<Result<()>>,
) -> Result<()> {
    let gpu = Gpu::new(wanted)?;
    let warm = match warm {
        Some(percent) => Some((gpu.share()?, percent)),
        None => None,
    };
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let timer = Rc::new(Timer::new()?);
    let bell = Arc::new(Bell::new()?);
    let state = Rc::new(RefCell::new(State {
        renditions,
        gpu,
        audience: audience.clone(),
        timer: timer.clone(),
        format: None,
        shown_format: switcher.format.clone(),
        captured: false,
        complained: false,
        pointer: Arc::default(),
        cursor_meta: false,
        told: Told::default(),
    }));
    let (messages, receiver) = pw::channel::channel();
    let all: Vec<VideoFormat> = FORMATS.iter().map(|(format, ..)| *format).collect();
    let connector = Connector {
        context,
        state: state.clone(),
        messages: messages.clone(),
        bell: bell.clone(),
    };

    let cast = Rc::new(RefCell::new(Some(connector.connect(0, source)?)));
    let current = cast.clone();
    let number = Cell::new(0);
    let (capture, quit, handled) = (state.clone(), mainloop.clone(), switcher.clone());
    let error = Rc::new(RefCell::new(None));
    let last_error = error.clone();
    let gone = move |cast: &RefCell<Option<Cast>>, why: String| {
        cast.borrow_mut().take();
        *handled.sharing.lock().unwrap() = None;
        handled.scope.set(Scope::Nothing);
        capture.borrow_mut().reset();
        // A screen comes back: viewers keep the last picture until it does.
        if handled.restorable.load(Ordering::Relaxed) {
            println!("What was shared is gone ({why}): sharing it again");
            handled.restore();
            return;
        }
        // From here on viewers are turned away; those already here are told.
        capture.borrow_mut().stop(GONE);
        if handled.can_pick.load(Ordering::Relaxed) {
            println!("What was shared is gone ({why}): pick something else from the tray icon");
        } else {
            *error.borrow_mut() = Some(why);
            quit.quit();
        }
    };
    let (capture, handled) = (state.clone(), switcher.clone());
    let _receiver = receiver.attach(mainloop.loop_(), move |message| match message {
        Message::Wake => capture.borrow_mut().advance(),
        Message::Gone(which, why) => {
            if cast.borrow().is_some() && which == number.get() {
                gone(&cast, why);
            }
        }
        Message::Switch(source) => {
            // The old stream stops before the new one starts: they may show the same
            // screen. From here on, no sound that doesn't go with the new one.
            cast.borrow_mut().take();
            handled.scope.set(source.scope);
            (handled.restorable).store(source.is_restorable(), Ordering::Relaxed);
            capture.borrow_mut().reset();
            println!("Now sharing {}", source.description);
            *handled.sharing.lock().unwrap() = Some(source.description.clone());
            number.set(number.get() + 1);
            match connector.connect(number.get(), source) {
                std::result::Result::Ok(new) => *cast.borrow_mut() = Some(new),
                Err(e) => gone(&cast, format!("{e:#}")),
            }
        }
    });
    let shared_memory = format_param(&all, &[])?;
    let newest = state.clone();
    let _bell = mainloop
        .loop_()
        .add_io(bell.fd(), spa::support::system::IoFlags::IN, move |_| {
            bell.clear();
            let Some(cast) = &*current.borrow() else {
                return;
            };
            // Its buffer goes back, and the borrow ends, before anything else happens:
            // updating params may call back into the listener.
            let copied = match cast.inbox.take(&cast.stream) {
                Some(frame) => newest.borrow_mut().receive(frame),
                None => Copied::No,
            };
            match copied {
                Copied::Yes => newest.borrow_mut().advance(),
                // The pointer may have moved.
                Copied::No => newest.borrow_mut().reschedule(),
                Copied::Unsupported => {
                    eprintln!("Capture: falling back to shared memory");
                    if let Some(pod) = Pod::from_bytes(&shared_memory) {
                        let _ = cast.stream.update_params(&mut [pod]);
                    }
                }
            }
        });
    let due = state.clone();
    let _timer =
        mainloop
            .loop_()
            .add_io(timer.fd(), spa::support::system::IoFlags::IN, move |_| {
                timer.clear();
                due.borrow_mut().advance();
            });

    let waker = messages.clone();
    audience.set_waker(move || drop(waker.send(Message::Wake)));
    *switcher.messages.lock().unwrap() = Some(messages);
    // Gone before the GPU it shares.
    let _warm = warm
        .map(|(shared, percent)| warm::Warm::start(shared, percent))
        .transpose()?;
    let _ = ready.send(std::result::Result::Ok(()));
    mainloop.run();
    *switcher.messages.lock().unwrap() = None;
    match last_error.borrow_mut().take() {
        Some(e) => bail!("{e}"),
        None => Ok(()),
    }
}

/// A connected stream and what keeps it going. Fields drop in order: the listeners first,
/// so nothing comes anymore, and tearing the stream down for a switch doesn't look like
/// the cast ending.
struct Cast {
    _receiver: pw::stream::StreamListener<Arc<Inbox>>,
    _listener: pw::stream::StreamListener<Rc<RefCell<State>>>,
    inbox: Arc<Inbox>,
    stream: pw::stream::StreamRc,
    _node_listener: pw::registry::Listener,
    _listed_listener: pw::core::Listener,
    _registry: pw::registry::RegistryRc,
    _core: pw::core::CoreRc,
    _portal: Option<portal::ScreenCast>,
}

/// Connects to sources.
struct Connector {
    context: pw::context::ContextRc,
    state: Rc<RefCell<State>>,
    /// To the capture thread, for listeners: they can't end a cast themselves, being part
    /// of it.
    messages: pw::channel::Sender<Message>,
    /// Rung when there's a frame.
    bell: Arc<Bell>,
}

impl Connector {
    /// Connects to `source`, as the cast with this number.
    fn connect(&self, number: u64, source: Source) -> Result<Cast> {
        let core = match source.pipewire {
            Some(fd) => self.context.connect_fd_rc(fd, None)?,
            None => self.context.connect_rc(None)?,
        };
        let gone = {
            let messages = self.messages.clone();
            move |why: &str| drop(messages.send(Message::Gone(number, why.into())))
        };

        let registry = core.get_registry_rc()?;
        let (node, node_gone) = (source.node, gone.clone());
        let exists = Rc::new(Cell::new(false));
        let listed = exists.clone();
        let node_listener = registry
            .add_listener_local()
            .global(move |object| listed.set(listed.get() || object.id == node))
            .global_remove(move |id| {
                if id == node {
                    node_gone("it was closed, or the desktop stopped sharing it");
                }
            })
            .register();
        // The registry lists what exists. (The portal's node certainly does.)
        let is_portal = source.cast.is_some();
        let no_node = gone.clone();
        let listed_listener = core
            .add_listener_local()
            .done(move |_, _| {
                if !is_portal && !exists.get() {
                    no_node(&format!("there's no PipeWire node {node}"));
                }
            })
            .register();
        core.sync(0)?;

        let stream = pw::stream::StreamRc::new(
            core.clone(),
            "remdes",
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
                // Never anything else instead (such as a camera).
                "node.dont-fallback" => "true",
                "node.linger" => "true",
            },
        )?;
        let pointer = {
            let mut state = self.state.borrow_mut();
            state.cursor_meta = source.cursor_meta;
            state.pointer.clone()
        };
        let inbox = Arc::new(Inbox::new(self.bell.clone(), pointer));
        let removed = inbox.clone();
        let listener = stream
            .add_local_listener_with_user_data(self.state.clone())
            .state_changed(move |_, _, _, new| match new {
                pw::stream::StreamState::Error(e) => gone(&e),
                pw::stream::StreamState::Unconnected => gone("the PipeWire stream ended"),
                _ => {}
            })
            .param_changed(|stream, state, id, param| {
                // Outside the borrow: updating params may call back into the listener.
                let buffers = state.borrow_mut().param_changed(id, param);
                match buffers {
                    std::result::Result::Ok(Some(params)) => {
                        let mut pods: Vec<&Pod> =
                            params.iter().filter_map(|p| Pod::from_bytes(p)).collect();
                        if let Err(e) = stream.update_params(&mut pods) {
                            eprintln!("Capture: requesting buffers: {e}");
                        }
                    }
                    std::result::Result::Ok(None) => {}
                    Err(e) => eprintln!("Capture: {e:#}"),
                }
            })
            .remove_buffer(move |_, _, buffer| removed.forget(buffer))
            .register()?;
        // Called on the data thread, so it has nothing in common with the other listener.
        let receiver = stream
            .add_local_listener_with_user_data(inbox.clone())
            .process(|stream, inbox| inbox.receive(stream))
            .register()?;

        let formats = format_params(&self.state.borrow().gpu)?;
        let mut params: Vec<&Pod> = formats.iter().filter_map(|f| Pod::from_bytes(f)).collect();
        stream.connect(
            Direction::Input,
            Some(source.node),
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )?;
        Ok(Cast {
            _receiver: receiver,
            _listener: listener,
            inbox,
            stream,
            _node_listener: node_listener,
            _listed_listener: listed_listener,
            _registry: registry,
            _core: core,
            _portal: source.cast,
        })
    }
}

/// What became of a frame from the producer.
#[derive(PartialEq, Eq)]
enum Copied {
    Yes,
    No,
    /// Its DMA-BUF couldn't be imported: negotiate shared memory instead.
    Unsupported,
}

/// The negotiated stream format.
#[derive(Clone, Copy)]
struct Format {
    width: u32,
    height: u32,
    fourcc: u32,
    bgr: bool,
    /// The DMA-BUF layout, if frames come as DMA-BUFs.
    modifier: Option<u64>,
}

struct State {
    // Dropped before `gpu`, which its encoders use.
    renditions: Renditions<Gpu>,
    gpu: Gpu,
    audience: Arc<Audience>,
    /// Calls [`State::advance`] when the next frame is due.
    timer: Rc<Timer>,
    format: Option<Format>,
    /// The format as the tray shows it.
    shown_format: Arc<Mutex<Option<String>>>,
    /// The frame texture shows the current source, and not the one before.
    captured: bool,
    /// Frames that couldn't be copied were told of: once is enough, until one is.
    complained: bool,
    /// The producer's pointer, if it gives it apart from the frames...
    pointer: Arc<Pointer>,
    /// ...which the stream asks it to.
    cursor_meta: bool,
    /// What viewers were told of it.
    told: Told,
}

/// The earlier of two times, if there's either.
fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// What viewers were told of the pointer.
#[derive(Default)]
struct Told {
    /// Where it was, and when that was sent to everyone.
    place: Option<Place>,
    at: Option<Instant>,
    /// Which shape was sent to each viewer that lacked it, and when.
    shapes: HashMap<u64, (u32, Instant)>,
}

/// Viewers are told where the pointer is this often, even if it stays put, in case they
/// missed it...
const POINTER_INTERVAL: Duration = Duration::from_secs(1);

/// ...and get its shape again this long after, while their reports say they still lack it.
const SHAPE_RETRY: Duration = Duration::from_millis(300);

impl State {
    /// Handles the negotiated format; returns the buffer parameters to request.
    fn param_changed(&mut self, id: u32, param: Option<&Pod>) -> Result<Option<Vec<Vec<u8>>>> {
        let Some(param) = param else {
            return Ok(None);
        };
        if id != ParamType::Format.as_raw() {
            return Ok(None);
        }
        let (media_type, media_subtype) = format_utils::parse_format(param)?;
        if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
            return Ok(None);
        }
        let mut info = VideoInfoRaw::default();
        info.parse(param)?;
        let &(_, fourcc, bgr) = FORMATS
            .iter()
            .find(|(format, ..)| *format == info.format())
            .with_context(|| format!("unexpected pixel format {:?}", info.format()))?;
        // The producer settles the DMA-BUF layout first, then sends the format again.
        if info
            .flags()
            .contains(VideoFlags::MODIFIER_FIXATION_REQUIRED)
        {
            return Ok(None);
        }
        let modifier = info
            .flags()
            .contains(VideoFlags::MODIFIER)
            .then(|| info.modifier());
        // The highest frame rate the producer will send, if it says.
        let rate = |f: Fraction| (f.num > 0 && f.denom > 0).then(|| f.num.div_ceil(f.denom));
        let fps = rate(info.max_framerate()).or_else(|| rate(info.framerate()));

        let size = info.size();
        let shown = format!(
            "{}x{}{}",
            size.width,
            size.height,
            fps.map_or(String::new(), |fps| format!(", up to {fps} fps")),
        );
        println!(
            "Capturing {shown}, {}",
            if modifier.is_some() {
                "zero-copy (DMA-BUF)"
            } else {
                "through shared memory"
            }
        );
        *self.shown_format.lock().unwrap() = Some(shown);
        self.renditions.set_rate(fps);
        // New buffers come with a new format.
        self.gpu.forget_imports();
        self.complained = false;
        self.format = Some(Format {
            width: size.width,
            height: size.height,
            fourcc,
            bgr,
            modifier,
        });
        buffers_params(modifier.is_some(), self.cursor_meta).map(Some)
    }

    /// Tells viewers where the pointer is, if that changed or it's time, and its shape if
    /// they lack it. Returns when to do so next, if nothing happens before.
    fn tell_pointer(&mut self) -> Option<Instant> {
        let (Some(seen), Some(format)) = (self.pointer.seen(), self.format) else {
            return None;
        };
        let (width, height) = (format.width as i32, format.height as i32);
        let shown = seen
            .at
            .zip(seen.shape.as_ref())
            .and_then(|((x, y), (number, _))| {
                let on = (0..width).contains(&x) && (0..height).contains(&y);
                on.then_some((x as u16, y as u16, *number))
            });
        let (x, y, shape) = shown.unwrap_or_default();
        let place = Place {
            x,
            y,
            width: width.min(u16::MAX.into()) as u16,
            height: height.min(u16::MAX.into()) as u16,
            shape,
        };
        let now = Instant::now();
        let changed = self.told.place != Some(place);
        let due = changed || self.told.at.is_none_or(|at| now >= at + POINTER_INTERVAL);
        let viewers = self.audience.viewers();
        let (mut packet, now_us) = ([0; MAX_PACKET], self.audience.now_us());
        if due {
            (self.told.place, self.told.at) = (Some(place), Some(now));
        }
        let told_at = self.told.at.unwrap_or(now);
        let mut next = (!viewers.is_empty()).then(|| told_at + POINTER_INTERVAL);
        for (id, viewer) in &viewers {
            let lacks = shape != 0 && viewer.cursor() != shape;
            let told = self.told.shapes.get(id);
            let retry = told.is_none_or(|(sent, at)| *sent != shape || now >= *at + SHAPE_RETRY);
            match (lacks, &seen.shape) {
                (true, Some((_, pieces))) if retry => {
                    for i in 0..pieces.pieces() {
                        viewer.tell(cursor_packet(&mut packet, now_us, place, Some((pieces, i))));
                    }
                    self.told.shapes.insert(*id, (shape, now));
                }
                _ if due => viewer.tell(cursor_packet(&mut packet, now_us, place, None)),
                _ => {}
            }
            if lacks {
                let again = self
                    .told
                    .shapes
                    .get(id)
                    .map_or(now, |(_, at)| *at + SHAPE_RETRY);
                next = earliest(next, Some(again));
            }
        }
        self.told
            .shapes
            .retain(|id, _| viewers.iter().any(|(v, _)| v == id));
        next
    }

    /// Tells viewers of the pointer, if it's time, and sets the timer for whatever is due
    /// next: a frame, or the pointer.
    fn reschedule(&mut self) {
        let pointer = self.tell_pointer();
        let frames = self.renditions.due().filter(|_| self.captured);
        self.timer.set(earliest(frames, pointer));
    }

    /// A new frame from the producer. It may draw over it from then on.
    fn receive(&mut self, mut frame: Frame) -> Copied {
        let Some(format) = self.format else {
            return Copied::No;
        };
        let copied = self.copy(frame.datas(), &format);
        if copied == Copied::Yes {
            self.captured = true;
            self.renditions.captured();
        }
        copied
    }

    /// Copies a frame into the frame texture.
    fn copy(&mut self, datas: &mut [Data], format: &Format) -> Copied {
        let (width, height) = (format.width, format.height);
        let Some(data) = datas.first() else {
            return Copied::No;
        };
        let kind = data.type_();
        let chunk = data.chunk();
        let (offset, stride) = (chunk.offset(), chunk.stride());
        let stride = if stride > 0 { stride as u32 } else { width * 4 };
        // A new size needs new encoders, which must let go of the old texture first.
        if !self.gpu.fits(width, height) {
            self.renditions.release();
        }
        let copied = match (kind, format.modifier) {
            (DataType::DmaBuf, Some(modifier)) => self.gpu.import(&DmaBuf {
                fourcc: format.fourcc,
                modifier,
                width,
                height,
                planes: (datas.iter().enumerate())
                    .map(|(i, data)| Plane {
                        fd: data.fd(),
                        offset: data.chunk().offset(),
                        stride: match i {
                            0 => stride,
                            _ => data.chunk().stride().max(0) as u32,
                        },
                    })
                    .collect(),
            }),
            (DataType::MemFd | DataType::MemPtr, _) => {
                let pixels = datas[0].data().and_then(|d| d.get(offset as usize..));
                let Some(pixels) = pixels else {
                    return Copied::No;
                };
                self.gpu.upload(pixels, width, height, stride, format.bgr)
            }
            _ => return Copied::No,
        };
        match (copied, kind) {
            (std::result::Result::Ok(()), _) => {
                self.complained = false;
                Copied::Yes
            }
            (Err(e), DataType::DmaBuf) => {
                eprintln!("Capture: {e:#}");
                Copied::Unsupported
            }
            (Err(e), _) => {
                if !std::mem::replace(&mut self.complained, true) {
                    eprintln!("Capture: {e:#}");
                }
                Copied::No
            }
        }
    }

    /// Another source is about to be captured, or none.
    fn reset(&mut self) {
        self.format = None;
        self.gpu.forget_imports();
        *self.shown_format.lock().unwrap() = None;
        self.captured = false;
        self.renditions.reset();
        self.timer.set(None);
        self.pointer.reset();
        self.told = Told::default();
    }

    /// Ends everyone's stream.
    fn stop(&mut self, why: &str) {
        self.audience.fail_all(why);
        self.renditions.clear();
    }

    /// Follows viewers coming and going, sends what's due, and sees to it that this runs
    /// again when the next frame is.
    fn advance(&mut self) {
        // Viewers share the GPU: what fails one fails them all.
        let synced = self.renditions.sync(&self.audience, self.gpu.size());
        let sent = match synced {
            std::result::Result::Ok(()) if self.captured => {
                self.renditions.send_due(&self.audience, &mut self.gpu)
            }
            synced => synced,
        };
        if let Err(e) = sent {
            self.stop(&format!("{e:#}"));
        }
        // Otherwise it's up to viewers and the producer (and the pointer).
        self.reschedule();
    }
}
