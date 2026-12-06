//! Audio: the sound of what's shared, captured as it plays (PipeWire on Linux, WASAPI
//! process loopback on Windows), encoded with Opus in its lowest-delay mode and sent to everyone
//! watching. For a whole screen that's everything the default output plays; for a window,
//! only what its app plays. libopus is loaded at runtime (Windows builds made with
//! scripts/build-windows.sh have it built in); without it, sharing is video only. The
//! tray icon turns it on and off while the server runs.

#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(windows)]
mod wasapi;
#[cfg(target_os = "linux")]
mod windows;

#[cfg(target_os = "linux")]
pub use pipewire::{Scope, SharedScope};
#[cfg(windows)]
pub use wasapi::SharedScope;

use crate::*;
use common::proto::*;
#[cfg(not(opus_static))]
use std::mem;
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    sync::{OnceLock, atomic::AtomicBool},
};

/// Opus bitrate: transparent for stereo music.
const BITRATE: c_int = 128_000;

// From opus_defines.h.
const OPUS_OK: c_int = 0;
const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;

/// Audio sharing, which can be turned on and off while the server runs.
pub struct Audio {
    audience: Arc<Audience>,
    simulate_loss: f32,
    #[cfg(target_os = "linux")]
    node: Option<u32>,
    /// Whose sound belongs to what's shared.
    scope: SharedScope,
    /// Whether audio goes out. The capture keeps running while it's off.
    on: Arc<AtomicBool>,
    /// Whether the capture started, once it was tried: it starts the first time audio
    /// is turned on.
    started: Mutex<Option<bool>>,
}

impl Audio {
    /// Starts sharing audio, unless `--no-audio` says to start without.
    pub fn new(cfg: &Config, capture: &Capture) -> Arc<Self> {
        let audio = Arc::new(Self {
            audience: capture.audience(),
            simulate_loss: cfg.simulate_loss(),
            #[cfg(target_os = "linux")]
            node: cfg.audio_node(),
            scope: capture.scope(),
            on: Arc::default(),
            started: Mutex::new(None),
        });
        if cfg.audio() && audio.start_once() {
            audio.on.store(true, Ordering::Relaxed);
        }
        audio
    }

    #[cfg(target_os = "linux")]
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// Whether audio can be shared: false once starting the capture failed.
    #[cfg(target_os = "linux")]
    pub fn is_available(&self) -> bool {
        *self.started.lock().unwrap() != Some(false)
    }

    /// Turns audio on or off. Turning it on fails when the capture can't start.
    #[cfg(target_os = "linux")]
    pub fn set(&self, on: bool) {
        if self.is_on() == on || on && !self.start_once() {
            return;
        }
        self.on.store(on, Ordering::Relaxed);
        println!("Audio {}", if on { "on" } else { "off" });
    }

    /// Starts the capture unless it was tried already; returns whether it runs.
    fn start_once(&self) -> bool {
        let mut started = self.started.lock().unwrap();
        *started.get_or_insert_with(|| match self.start() {
            std::result::Result::Ok(()) => true,
            Err(e) => {
                eprintln!("No audio: {e:#}");
                false
            }
        })
    }

    /// Starts capturing on a thread of its own.
    fn start(&self) -> Result<()> {
        let sender = AudioSender::new(self.audience.clone(), self.on.clone(), self.simulate_loss)?;
        #[cfg(target_os = "linux")]
        let capture = {
            let (node, scope) = (self.node, self.scope.clone());
            move || pipewire::capture(node, &scope, sender)
        };
        #[cfg(windows)]
        let capture = {
            let scope = self.scope.clone();
            move || wasapi::capture(&scope, sender)
        };
        thread::Builder::new().name("audio".into()).spawn(move || {
            if let Err(e) = capture() {
                eprintln!("Audio stopped: {e:#}");
            }
        })?;
        Ok(())
    }
}

type Create = unsafe extern "C" fn(i32, c_int, c_int, *mut c_int) -> *mut c_void;
type Ctl = unsafe extern "C" fn(*mut c_void, c_int, ...) -> c_int;
type Encode = unsafe extern "C" fn(*mut c_void, *const f32, c_int, *mut u8, i32) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);
type Strerror = unsafe extern "C" fn(c_int) -> *const c_char;

/// libopus's encoder functions.
struct Api {
    create: Create,
    ctl: Ctl,
    encode: Encode,
    destroy: Destroy,
    strerror: Strerror,
}

#[cfg(target_os = "linux")]
const LIBRARY: &str = "libopus.so.0";
#[cfg(all(windows, not(opus_static)))]
const LIBRARY: &str = "opus.dll";

/// Loads libopus once.
fn api() -> Result<&'static Api> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    match API.get_or_init(|| load().map_err(|e| format!("{e:#}"))) {
        std::result::Result::Ok(api) => Ok(api),
        Err(e) => Err(anyhow!("{e}")),
    }
}

/// The addresses of `names` in libopus.
#[cfg(target_os = "linux")]
unsafe fn symbols(names: &[&CStr]) -> Result<Vec<*const c_void>> {
    unsafe {
        let lib = libc::dlopen(c"libopus.so.0".as_ptr(), libc::RTLD_NOW);
        ensure!(
            !lib.is_null(),
            "{LIBRARY} isn't installed (it comes with libopus)"
        );
        names
            .iter()
            .map(|name| {
                let symbol = libc::dlsym(lib, name.as_ptr());
                ensure!(!symbol.is_null(), "{LIBRARY} lacks {name:?}");
                Ok(symbol.cast_const())
            })
            .collect()
    }
}

#[cfg(all(windows, not(opus_static)))]
unsafe fn symbols(names: &[&CStr]) -> Result<Vec<*const c_void>> {
    use windows::{
        Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW},
        core::{PCSTR, w},
    };
    unsafe {
        // MSYS2 calls it libopus-0.dll.
        let lib = LoadLibraryW(w!("opus.dll"))
            .or_else(|_| LoadLibraryW(w!("libopus-0.dll")))
            .map_err(|e| anyhow!("{LIBRARY} not found ({e}); put it next to server.exe"))?;
        names
            .iter()
            .map(|name| {
                let symbol = GetProcAddress(lib, PCSTR(name.as_ptr().cast()))
                    .ok_or_else(|| anyhow!("{LIBRARY} lacks {name:?}"))?;
                Ok(symbol as *const c_void)
            })
            .collect()
    }
}

#[cfg(not(opus_static))]
fn load() -> Result<Api> {
    // SAFETY: the library is never unloaded, and the signatures match opus.h.
    unsafe {
        let s = symbols(&[
            c"opus_encoder_create",
            c"opus_encoder_ctl",
            c"opus_encode_float",
            c"opus_encoder_destroy",
            c"opus_strerror",
        ])?;
        Ok(Api {
            create: mem::transmute::<*const c_void, Create>(s[0]),
            ctl: mem::transmute::<*const c_void, Ctl>(s[1]),
            encode: mem::transmute::<*const c_void, Encode>(s[2]),
            destroy: mem::transmute::<*const c_void, Destroy>(s[3]),
            strerror: mem::transmute::<*const c_void, Strerror>(s[4]),
        })
    }
}

/// libopus linked into the program (`OPUS_STATIC_DIR` at build time, see server/build.rs).
#[cfg(opus_static)]
fn load() -> Result<Api> {
    // Signatures from opus.h.
    unsafe extern "C" {
        fn opus_encoder_create(
            fs: i32,
            channels: c_int,
            application: c_int,
            error: *mut c_int,
        ) -> *mut c_void;
        fn opus_encoder_ctl(st: *mut c_void, request: c_int, ...) -> c_int;
        fn opus_encode_float(
            st: *mut c_void,
            pcm: *const f32,
            frame_size: c_int,
            data: *mut u8,
            max_data_bytes: i32,
        ) -> i32;
        fn opus_encoder_destroy(st: *mut c_void);
        fn opus_strerror(error: c_int) -> *const c_char;
    }
    Ok(Api {
        create: opus_encoder_create,
        ctl: opus_encoder_ctl,
        encode: opus_encode_float,
        destroy: opus_encoder_destroy,
        strerror: opus_strerror,
    })
}

/// An Opus encoder for 10 ms stereo frames.
struct Encoder {
    api: &'static Api,
    state: *mut c_void,
    packet: Vec<u8>,
}

// SAFETY: the encoder state is only touched through `&mut self`.
unsafe impl Send for Encoder {}

impl Encoder {
    fn new() -> Result<Self> {
        let api = api()?;
        let mut error = OPUS_OK;
        let state = unsafe {
            (api.create)(
                AUDIO_RATE as i32,
                AUDIO_CHANNELS as c_int,
                OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut error,
            )
        };
        let encoder = Self {
            api,
            state,
            packet: vec![0; MAX_AUDIO_PACKET],
        };
        encoder.check(error, "creating an Opus encoder")?;
        ensure!(!state.is_null(), "creating an Opus encoder failed");
        let set = unsafe { (api.ctl)(state, OPUS_SET_BITRATE_REQUEST, BITRATE) };
        encoder.check(set, "setting the Opus bitrate")?;
        Ok(encoder)
    }

    /// Encodes one frame of [`AUDIO_FRAME`] interleaved stereo samples.
    fn encode(&mut self, pcm: &[f32]) -> Result<&[u8]> {
        debug_assert_eq!(pcm.len(), AUDIO_FRAME * AUDIO_CHANNELS);
        let len = unsafe {
            (self.api.encode)(
                self.state,
                pcm.as_ptr(),
                AUDIO_FRAME as c_int,
                self.packet.as_mut_ptr(),
                self.packet.len() as i32,
            )
        };
        self.check(len, "encoding audio")?;
        Ok(&self.packet[..len as usize])
    }

    fn check(&self, code: c_int, what: &str) -> Result<()> {
        if code >= OPUS_OK {
            return Ok(());
        }
        let why = unsafe { CStr::from_ptr((self.api.strerror)(code)) };
        bail!("{what}: {}", why.to_string_lossy())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if !self.state.is_null() {
            unsafe { (self.api.destroy)(self.state) };
        }
    }
}

/// Encodes captured audio and sends it to everyone who wants to hear it.
pub struct AudioSender {
    audience: Arc<Audience>,
    /// Whether audio goes out.
    on: Arc<AtomicBool>,
    encoder: Encoder,
    /// Samples waiting for a whole frame.
    pcm: Vec<f32>,
    seq: u32,
    /// The last packet sent, which goes again with the next one.
    previous: Vec<u8>,
    packet: Box<[u8; MAX_PACKET]>,
    simulate_loss: f32,
    rng: Rng,
}

impl AudioSender {
    fn new(audience: Arc<Audience>, on: Arc<AtomicBool>, simulate_loss: f32) -> Result<Self> {
        Ok(Self {
            audience,
            on,
            encoder: Encoder::new()?,
            pcm: Vec::new(),
            seq: 0,
            previous: Vec::new(),
            packet: Box::new([0; MAX_PACKET]),
            simulate_loss,
            rng: Rng::new(),
        })
    }

    /// Drops what's waiting to be sent: it belongs to something no longer shared.
    fn reset(&mut self) {
        self.pcm.clear();
        self.previous.clear();
    }

    /// Takes captured audio: interleaved stereo samples at [`AUDIO_RATE`].
    pub fn push(&mut self, samples: impl IntoIterator<Item = f32>) {
        if !self.on.load(Ordering::Relaxed) || !self.audience.is_heard() {
            self.pcm.clear();
            self.previous.clear();
            return;
        }
        self.pcm.extend(samples);
        let frame = AUDIO_FRAME * AUDIO_CHANNELS;
        let mut start = 0;
        while self.pcm.len() - start >= frame {
            match self.encoder.encode(&self.pcm[start..start + frame]) {
                std::result::Result::Ok(packet) => {
                    let sent_us = self.audience.now_us();
                    let audio =
                        audio_packet(&mut self.packet, sent_us, self.seq, packet, &self.previous);
                    let (rng, loss) = (&mut self.rng, self.simulate_loss);
                    self.audience.send_audio(audio, || rng.chance(loss));
                    self.previous.clear();
                    self.previous.extend_from_slice(packet);
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    // Its copy would come with the wrong number.
                    self.previous.clear();
                }
            }
            self.seq = self.seq.wrapping_add(1);
            start += frame;
        }
        self.pcm.drain(..start);
    }
}
