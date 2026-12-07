// Capture and encoding exist for Windows (Windows Graphics Capture, NVENC on D3D11)
// and Linux (the desktop's ScreenCast portal and PipeWire, NVENC or VA-API on OpenGL).
#![cfg_attr(
    not(any(windows, target_os = "linux")),
    allow(dead_code, unused_imports)
)]

#[cfg(any(windows, target_os = "linux"))]
mod audio;
mod base;
#[cfg(any(windows, target_os = "linux"))]
mod control;
#[cfg(any(windows, target_os = "linux"))]
mod encoder;
#[cfg(any(windows, target_os = "linux"))]
mod hub;
#[cfg(any(windows, target_os = "linux"))]
mod nvenc;
#[cfg(target_os = "linux")]
mod power;
#[cfg(any(windows, target_os = "linux"))]
mod roles;
#[cfg(target_os = "linux")]
mod screencast;
#[cfg(any(windows, target_os = "linux"))]
mod signals;
#[cfg(target_os = "linux")]
mod tray;
#[cfg(target_os = "linux")]
mod vaapi;
#[cfg(windows)]
mod wgc;

#[cfg(any(windows, target_os = "linux"))]
use control::Control;
#[cfg(any(windows, target_os = "linux"))]
use hub::{Hub, QUIT, quit};
#[cfg(any(windows, target_os = "linux"))]
use roles::Roles;
#[cfg(target_os = "linux")]
use screencast::{Capture, Session};
#[cfg(windows)]
use wgc::{Capture, Session};

use base::*;
use common::{gate::Gate, router::Forward, *};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    eprintln!("The server runs on Windows and Linux only.");
    std::process::exit(1);
}

#[cfg(any(windows, target_os = "linux"))]
fn main() -> Result<()> {
    let cfg = Config::default();
    if let Some(reset) = cfg.setup_2fa() {
        return control::setup(reset);
    }
    signals::handle()?;
    let udp = Arc::new(cfg.bind()?);
    let local = udp.local_addr()?;
    let forward = match cfg.open_port() {
        true => {
            ensure!(
                !cfg.password().is_empty(),
                "--open-port needs a password (see --password): anyone on the internet could \
                 watch otherwise"
            );
            ensure!(
                !local.ip().is_loopback(),
                "--open-port is for a server that listens on the network, not on {local} (see --lu)"
            );
            Some(Arc::new(Forward::new(local.port())))
        }
        false => None,
    };
    let control = Arc::new(Control::load(!cfg.password().is_empty()));
    if cfg.control() {
        control.allow(true)?;
    }
    let roles = Arc::new(Roles::load(cfg.enroll_admin()));
    let mut gate = Gate::new(cfg.password()).with_roles(roles.clone());
    if gate.has_password() {
        gate = gate.with_codes(control.clone());
    }
    if !cfg.watch_password().is_empty() {
        ensure!(
            gate.has_password(),
            "--watch-password takes --password too: anyone could watch otherwise"
        );
        ensure!(
            cfg.watch_password() != cfg.password(),
            "--watch-password must be another than --password, which is for admins too"
        );
        gate = gate.with_watch_password(cfg.watch_password());
    }
    let capture = Capture::new(&cfg)?;
    // Viewers can't connect to a computer that sleeps. Not before something's shared: the
    // desktop's dialog may wait long for the user.
    #[cfg(target_os = "linux")]
    let _awake = (!cfg.allow_sleep()).then(power::keep_awake).flatten();
    let audio = audio::Audio::new(&cfg, &capture);
    #[cfg(target_os = "linux")]
    if cfg.tray() {
        let (switcher, audience) = (capture.switcher(), capture.audience());
        tray::start(switcher, audience, audio, forward.clone(), control.clone());
    }
    #[cfg(not(target_os = "linux"))]
    drop(audio); // the capture runs on by itself

    println!("Listening @ {local} (UDP)\n");
    if control.is_allowed() {
        println!(
            "Viewers need the password; to join as admin and control this computer, a device on the list and a code from the authenticator app too"
        );
        println!("{}", roles.describe());
    } else if gate.has_password() {
        println!("Viewers need the password");
    } else if !local.ip().is_loopback() {
        println!("No password: anyone who can reach this computer can watch (see --password)");
    }
    println!("Waiting for viewers...");
    let hub = Hub::open(udp, capture.audience(), forward, control, roles);
    hub.run(&cfg, &capture, gate);
    Ok(())
}
