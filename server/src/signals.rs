//! Being told to end: by Ctrl+C, or by the system. Viewers hear of it first.

use crate::*;

/// From here on, signals that mean so end the server properly. (Call this before starting any
/// threads: they mustn't take the signals.)
#[cfg(target_os = "linux")]
pub fn handle() -> Result<()> {
    use std::{mem, ptr};

    // SAFETY: plain system calls, with sets and handlers that live long enough.
    unsafe {
        let mut signals = mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // Whoever started the server may want some ignored (nohup does).
            let mut current: libc::sigaction = mem::zeroed();
            libc::sigaction(signal, ptr::null(), &mut current);
            if current.sa_sigaction != libc::SIG_IGN {
                libc::sigaddset(&mut signals, signal);
            }
        }
        let blocked = libc::pthread_sigmask(libc::SIG_BLOCK, &signals, ptr::null_mut());
        ensure!(blocked == 0, "can't block signals: error {blocked}");
        thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                let mut ending = false;
                loop {
                    let mut signal = 0;
                    if libc::sigwait(&signals, &mut signal) != 0 {
                        continue;
                    }
                    let code = 128 + signal;
                    // Asked twice, it ends at once.
                    if std::mem::replace(&mut ending, true) {
                        hub::exit_now(code);
                    }
                    thread::spawn(move || quit(code, QUIT));
                }
            })?;
    }
    Ok(())
}

/// From here on, Ctrl+C and closing the console end the server properly.
#[cfg(windows)]
pub fn handle() -> Result<()> {
    use windows::{Win32::System::Console::SetConsoleCtrlHandler, core::BOOL};

    /// Windows calls this on a thread of its own.
    unsafe extern "system" fn end(_event: u32) -> BOOL {
        quit(0, QUIT)
    }

    unsafe { SetConsoleCtrlHandler(Some(end), true)? };
    Ok(())
}
