//! Windows: records what the shared window's app plays, through WASAPI process loopback.

use super::AudioSender;
use crate::*;
use common::proto::{AUDIO_CHANNELS, AUDIO_RATE};
use std::{
    mem::ManuallyDrop,
    slice,
    sync::{Condvar, mpsc},
};
use windows::{
    Win32::{
        Foundation::HWND,
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS,
            AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
            IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
            IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
        },
        System::{
            Com::{
                BLOB, COINIT_MULTITHREADED, CoInitializeEx,
                StructuredStorage::{
                    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
                },
            },
            Threading::{CreateEventW, WaitForSingleObject},
            Variant::VT_BLOB,
        },
        UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId},
    },
    core::{HRESULT, IUnknown, Interface, Owned, Ref, implement, w},
};

/// How long to wait for sound before checking whether something else is shared.
const WAIT_MS: u32 = 50;

/// What the capture buffer holds, in 100 ns units. It's emptied long before.
const BUFFER: i64 = 2_000_000;

/// How long Windows gets to open the capture.
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to wait before trying again when capturing fails.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

// From mmreg.h.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// The process whose sound goes with what's shared, and how often that changed.
#[derive(Clone, Copy, Default)]
struct Scope {
    process: Option<u32>,
    generation: u64,
}

/// Whose sound goes with what's shared: the window capture sets it, the audio capture
/// follows.
#[derive(Clone, Default)]
pub struct SharedScope(Arc<(Mutex<Scope>, Condvar)>);

impl SharedScope {
    /// Records the window's app from now on; `None` records nothing.
    pub fn set(&self, window: Option<HWND>) {
        let (scope, changed) = &*self.0;
        let mut scope = scope.lock().unwrap();
        scope.process = window.and_then(process_of);
        scope.generation += 1;
        changed.notify_all();
    }

    fn generation(&self) -> u64 {
        self.0.0.lock().unwrap().generation
    }

    /// Waits until there's something to record.
    fn wait(&self) -> (u32, u64) {
        let (scope, changed) = &*self.0;
        let scope = scope.lock().unwrap();
        let scope = changed
            .wait_while(scope, |scope| scope.process.is_none())
            .unwrap();
        (scope.process.unwrap(), scope.generation)
    }
}

/// The process of the app a window belongs to.
fn process_of(window: HWND) -> Option<u32> {
    let mut process = 0;
    unsafe {
        // Store apps' windows sit in a frame that belongs to Windows.
        let content = FindWindowExW(Some(window), None, w!("Windows.UI.Core.CoreWindow"), None);
        GetWindowThreadProcessId(content.unwrap_or(window), Some(&mut process));
    }
    (process != 0).then_some(process)
}

/// Captures what belongs to `scope`, as it changes, for good.
pub fn capture(scope: &SharedScope, mut sender: AudioSender) -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    let mut last_error = String::new();
    loop {
        let (process, generation) = scope.wait();
        // What's left of another window's sound stays unsent.
        sender.reset();
        let is_current = || scope.generation() == generation;
        if let Err(e) = capture_process(process, is_current, &mut sender) {
            let error = format!("{e:#}");
            if error != last_error {
                eprintln!("Audio capture stopped: {error}; trying again");
                last_error = error;
            }
            thread::sleep(RETRY_INTERVAL);
        }
    }
}

/// Tells the thread that waits for it that an activation is done.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let _ = self.0.try_send(());
        windows::core::Result::Ok(())
    }
}

/// Opens a capture of what a process and its children play.
fn open(process: u32) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: process,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // Never dropped: that would free `params`, which is on the stack.
    let variant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of_val(&params) as u32,
                        pBlobData: (&raw mut params).cast(),
                    },
                },
            }),
        },
    });

    let (done, activated) = mpsc::sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(done).into();
    let (mut outcome, mut client) = (HRESULT(0), None::<IUnknown>);
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )?;
        activated
            .recv_timeout(ACTIVATE_TIMEOUT)
            .context("Windows doesn't answer")?;
        operation.GetActivateResult(&mut outcome, &mut client)?;
    }
    outcome.ok()?;
    Ok(client.context("Windows gave no capture")?.cast()?)
}

/// Captures what a process and its children play, for as long as `is_current`.
fn capture_process(
    process: u32,
    is_current: impl Fn() -> bool,
    sender: &mut AudioSender,
) -> Result<()> {
    // Declared first, so it outlives the client that signals it.
    let event = unsafe { Owned::new(CreateEventW(None, false, false, None)?) };
    let client = open(process)
        .context("recording only the window's app (needs Windows 10 version 2004 or later)")?;
    // Interleaved float stereo at 48 kHz, whatever plays: Windows converts.
    let bytes_per_frame = (AUDIO_CHANNELS * size_of::<f32>()) as u16;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: AUDIO_CHANNELS as u16,
        nSamplesPerSec: AUDIO_RATE,
        nAvgBytesPerSec: AUDIO_RATE * u32::from(bytes_per_frame),
        nBlockAlign: bytes_per_frame,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
    unsafe {
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER, 0, &format, None)
            .context("recording the window's app")?;
        let captured: IAudioCaptureClient = client.GetService()?;
        client.SetEventHandle(*event)?;
        client.Start()?;
        println!("Sharing only the audio of the window's app");

        while is_current() {
            // Times out while nothing plays.
            WaitForSingleObject(*event, WAIT_MS);
            while captured.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                captured.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let len = frames as usize * AUDIO_CHANNELS;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    sender.push(std::iter::repeat_n(0.0, len));
                } else {
                    let samples = slice::from_raw_parts(data.cast::<f32>(), len);
                    sender.push(samples.iter().copied());
                }
                captured.ReleaseBuffer(frames)?;
            }
        }
        client.Stop()?;
    }
    Ok(())
}
