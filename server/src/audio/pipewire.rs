//! Linux: records sound through PipeWire: what the default output plays (its monitor)
//! while a screen is shared, or only what the shared window's app plays.

use super::{AudioSender, app::AppLinks};
use crate::*;
use ::pipewire as pw;
use common::proto::{AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE};
use pw::{properties::properties, spa, stream::StreamFlags};
use spa::{
    param::{
        ParamType,
        audio::{AudioFormat, AudioInfoRaw},
    },
    pod::{Object, Pod, Value, serialize::PodSerializer},
    utils::{Direction, SpaTypes},
};
use std::{cell::RefCell, io::Cursor, rc::Rc};

/// Whose sound belongs to what's shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Nothing is shared.
    Nothing,
    /// Everything: a screen is shared.
    Everything,
    /// Only the app's whose window this video node shows.
    Window { node: u32 },
}

/// The current [`Scope`]: the screen capture sets it, the audio capture follows.
#[derive(Clone)]
pub struct SharedScope(Arc<Mutex<(Scope, Option<pw::channel::Sender<Scope>>)>>);

impl SharedScope {
    pub fn new(scope: Scope) -> Self {
        Self(Arc::new(Mutex::new((scope, None))))
    }

    pub fn set(&self, scope: Scope) {
        let mut shared = self.0.lock().unwrap();
        shared.0 = scope;
        if let Some(follower) = &shared.1 {
            let _ = follower.send(scope);
        }
    }

    fn get(&self) -> Scope {
        self.0.lock().unwrap().0
    }

    fn follow(&self) -> (Scope, pw::channel::Receiver<Scope>) {
        let (sender, changes) = pw::channel::channel();
        let mut shared = self.0.lock().unwrap();
        shared.1 = Some(sender);
        (shared.0, changes)
    }
}

/// What to record.
#[derive(Clone)]
enum Target {
    /// What belongs to the scope, while it's the current one.
    Scope(Scope, SharedScope),
    /// One node (`--audio-node`), whatever is shared.
    Node(u32),
}

impl Target {
    /// Whether this still is what should be recorded.
    fn is_current(&self) -> bool {
        match self {
            Self::Scope(scope, shared) => shared.get() == *scope,
            Self::Node(_) => true,
        }
    }
}

type Sender = Rc<RefCell<AudioSender>>;

/// Records for as long as it lives.
struct Recording {
    // Dropped in this order: the links and listener before the stream, that before the
    // connection.
    _links: Option<AppLinks>,
    _listener: pw::stream::StreamListener<Sender>,
    _stream: pw::stream::StreamRc,
    _core: pw::core::CoreRc,
}

impl Recording {
    fn start(context: &pw::context::ContextRc, target: Target, sender: &Sender) -> Result<Self> {
        let core = context.connect_rc(None)?;
        let mut props = properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            // One packet's worth at a time, so nothing waits for a bigger chunk.
            *pw::keys::NODE_LATENCY => format!("{AUDIO_FRAME}/{AUDIO_RATE}"),
        };
        let mut flags = StreamFlags::MAP_BUFFERS;
        let (mut node, mut links) = (None, None);
        match target {
            Target::Scope(Scope::Everything, _) => {
                props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
                flags |= StreamFlags::AUTOCONNECT;
                println!("Sharing audio from the default output");
            }
            // Connected to nothing.
            Target::Scope(Scope::Nothing, _) => {
                props.insert(*pw::keys::NODE_AUTOCONNECT, "false");
            }
            Target::Scope(Scope::Window { node: video }, _) => {
                // Connected by hand, and never to anything else (a microphone, say).
                props.insert(*pw::keys::NODE_AUTOCONNECT, "false");
                links = Some(AppLinks::new(&core, video)?);
            }
            Target::Node(target) => {
                node = Some(target);
                flags |= StreamFlags::AUTOCONNECT;
                println!("Sharing audio from PipeWire node {target}");
            }
        }
        let stream = pw::stream::StreamRc::new(core.clone(), "remdes-audio", props)?;

        let record_into = links.as_ref().map(AppLinks::record_into);
        let listener = stream
            .add_local_listener_with_user_data(sender.clone())
            .state_changed(move |stream, _, _, _| {
                let node = stream.node_id();
                if let Some(record_into) = &record_into
                    && node != pw::constants::ID_ANY
                {
                    record_into(node);
                }
            })
            .process(move |stream, sender| {
                // Something else may be shared since a moment ago.
                let current = target.is_current();
                while let Some(mut buffer) = stream.dequeue_buffer() {
                    let Some(data) = buffer.datas_mut().first_mut().filter(|_| current) else {
                        continue;
                    };
                    let chunk = data.chunk();
                    let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
                    if let Some(bytes) = data.data().and_then(|d| d.get(offset..offset + size)) {
                        let (samples, _) = bytes.as_chunks::<4>();
                        let samples = samples.iter().map(|s| f32::from_le_bytes(*s));
                        sender.borrow_mut().push(samples);
                    }
                }
            })
            .register()?;

        let format = format_param()?;
        let mut params = [Pod::from_bytes(&format).context("building the audio format")?];
        stream.connect(Direction::Input, node, flags, &mut params)?;
        Ok(Self {
            _links: links,
            _listener: listener,
            _stream: stream,
            _core: core,
        })
    }
}

/// Interleaved float stereo at 48 kHz, whatever plays: PipeWire converts.
fn format_param() -> Result<Vec<u8>> {
    let mut format = AudioInfoRaw::new();
    format.set_format(AudioFormat::F32LE);
    format.set_rate(AUDIO_RATE);
    format.set_channels(AUDIO_CHANNELS as u32);
    let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[..2].copy_from_slice(&[
        spa::sys::SPA_AUDIO_CHANNEL_FL,
        spa::sys::SPA_AUDIO_CHANNEL_FR,
    ]);
    format.set_position(position);
    let object = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: format.into(),
    };
    let (pod, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .map_err(|e| anyhow!("building the audio format: {e:?}"))?;
    Ok(pod.into_inner())
}

/// Captures until PipeWire goes away: what belongs to `scope`, as it changes, or always
/// `node`.
pub fn capture(node: Option<u32>, scope: &SharedScope, sender: AudioSender) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let sender = Rc::new(RefCell::new(sender));
    if let Some(node) = node {
        let _recording = Recording::start(&context, Target::Node(node), &sender)?;
        mainloop.run();
        return Ok(());
    }

    let (first, changes) = scope.follow();
    let start = move |scope: &SharedScope, current: Scope| {
        // What's left of another scope's sound stays unsent.
        sender.borrow_mut().reset();
        Recording::start(&context, Target::Scope(current, scope.clone()), &sender)
            .map(|recording| (current, recording))
    };
    let recording = RefCell::new(Some(start(scope, first)?));
    let shared = scope.clone();
    let _changes = changes.attach(mainloop.loop_(), move |scope| {
        if recording
            .borrow()
            .as_ref()
            .is_some_and(|(s, _)| *s == scope)
        {
            return;
        }
        // The old one stops before the new one starts.
        drop(recording.borrow_mut().take());
        match start(&shared, scope) {
            std::result::Result::Ok(started) => *recording.borrow_mut() = Some(started),
            Err(e) => eprintln!("Audio stopped: {e:#}"),
        }
    });
    mainloop.run();
    Ok(())
}
