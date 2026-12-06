//! Stands in for the sharer: streams a recorded HEVC file to a viewer over the same
//! protocol, so the viewer can be developed and tested without NVENC. Record a file with
//! `server --dump`, or make one with FFmpeg (see the README).
//!
//!     cargo run -p common --release --example replay -- <file.h265> [fps] [loss %] [fec % or auto] [bind address]
//!
//! A lost frame or a keyframe request restarts the file, which must begin with a keyframe.
//! It has one viewer at a time: whoever came last. It takes the password, if there's to be
//! one, from `REMDES_PASSWORD`. With `REMDES_OPEN_PORT` set, it asks the router to forward its port, like `server --open-port`.

use common::{
    crypt::{Opener, Sealer},
    gate::Gate,
    handshake::{Sharer, split_report},
    proto::*,
    router::{Forward, Status},
    udp::{Received, Udp},
    *,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    ops::Range,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};

/// An access unit (one frame) of the file, and whether it's a keyframe.
type Unit = (Range<usize>, bool);

/// The viewer's session.
struct Watching {
    viewer: SocketAddr,
    session: u64,
    stream: Sealer,
    reports: Opener,
    heard: Instant,
    loss: LossEstimate,
    /// The file starts over, for the viewer to see all of the picture.
    restart: bool,
    /// The frame it last did with, and when.
    restarted: Option<(u32, Instant)>,
}

impl Watching {
    fn report(&mut self, report: &Report) {
        self.heard = Instant::now();
        self.loss.report(report);
        // A recording can't be encoded anew to repair a loss.
        let wanted = report.keyframe || report.lost.is_some();
        let on_its_way = self.restarted.is_some_and(|(id, at)| {
            at.elapsed() < SECOND / 2 && report.newest.is_none_or(|newest| !is_newer(newest, id))
        });
        if wanted && !on_its_way && !self.restart {
            match report.lost {
                Some((first, last)) => println!("Viewer lost frames {first}..={last}"),
                None => println!("Keyframe requested"),
            }
            self.restart = true;
        }
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .context("usage: replay <file.h265> [fps] [loss %] [fec % or auto] [bind address]")?;
    let fps: f64 = args.next().as_deref().unwrap_or("60").parse()?;
    let loss: f64 = args.next().as_deref().unwrap_or("0").parse()?;
    // `None` follows the viewer's loss reports, like the server's default.
    let fec: Option<f32> = match args.next().as_deref().unwrap_or("auto") {
        "auto" => None,
        percent => Some(percent.parse()?),
    };
    let bind: SocketAddr = match args.next() {
        Some(addr) => addr
            .parse()
            .context("a bind address is like 0.0.0.0:54287")?,
        None => (Ipv4Addr::LOCALHOST, UDP_PORT).into(),
    };
    ensure!(
        fps > 0.0
            && (0.0..=100.0).contains(&loss)
            && fec.is_none_or(|f| (0.0..=100.0).contains(&f)),
        "bad fps, loss or fec"
    );

    let data = std::fs::read(&path).with_context(|| format!("reading {path}"))?;
    let units = access_units(&data);
    ensure!(
        units.first().is_some_and(|u| u.1),
        "{path} must start with a keyframe"
    );
    let keyframes = units.iter().filter(|u| u.1).count();
    println!("{path}: {} frames, {keyframes} keyframes", units.len());

    let udp = Arc::new(Udp::bind(bind)?);
    let fec_text = fec.map_or("adaptive".into(), |f| format!("{f}%"));
    let local = udp.local_addr()?;
    println!("Replaying at {fps} fps, {loss}% packet loss, {fec_text} FEC, on {local}");
    let forward = std::env::var_os("REMDES_OPEN_PORT").map(|_| Forward::new(local.port()));
    let watching = Mutex::new(None);
    thread::scope(|s| {
        s.spawn(|| receive(&udp, &watching));
        if let Some(forward) = &forward {
            s.spawn(|| {
                forward.run(|status| match status {
                    Status::Forwarded(public, by) => println!("Forwarded by {by} from {public}"),
                    Status::Failed(why) => println!("Not forwarded: {why}"),
                })
            });
        }
        stream(
            &udp,
            &watching,
            &data,
            &units,
            fps,
            loss / 100.0,
            fec.map(|f| f / 100.0),
        )
    })
}

/// Lets viewers in, and hears what they say.
fn receive(udp: &Udp, watching: &Mutex<Option<Watching>>) {
    let password = std::env::var("REMDES_PASSWORD").unwrap_or_default();
    let mut gate = Gate::new(&password);
    let mut buf = [0; MAX_DATAGRAM];
    loop {
        let (len, from) = match udp.receive(&mut buf) {
            std::result::Result::Ok(Received::Datagram(len, from)) => (len, from),
            std::result::Result::Ok(_) => continue,
            Err(e) => {
                eprintln!("UDP: {e}");
                thread::sleep(SECOND / 10);
                continue;
            }
        };
        if let Some((session, sealed)) = split_report(&mut buf[..len]) {
            let mut current = watching.lock().unwrap();
            if let Some(watching) = current.as_mut().filter(|w| w.session == session)
                && let Some(report) = watching.reports.open_newest(sealed)
                && let Some(report) = Report::read(report)
            {
                watching.viewer = from;
                watching.report(&report);
                if report.leaving {
                    println!("Viewer {from} left");
                    *current = None;
                }
            }
            continue;
        }
        let Some(reply) = gate.receive(&buf[..len], from, Instant::now()) else {
            continue;
        };
        let _ = udp.send_to(&reply.datagram, from);
        match reply.outcome {
            Some(std::result::Result::Ok(sharer)) => {
                println!("Viewer {from} joined");
                let Sharer {
                    session,
                    stream,
                    reports,
                    ..
                } = sharer;
                *watching.lock().unwrap() = Some(Watching {
                    viewer: from,
                    session,
                    stream,
                    reports,
                    heard: Instant::now(),
                    loss: LossEstimate::default(),
                    restart: true,
                    restarted: None,
                });
            }
            Some(Err(refusal)) => println!("Viewer {from}: {refusal}"),
            None => {}
        }
    }
}

/// Streams to whoever is watching.
fn stream(
    udp: &Udp,
    watching: &Mutex<Option<Watching>>,
    data: &[u8],
    units: &[Unit],
    fps: f64,
    loss: f64,
    fec: Option<f32>,
) -> Result<()> {
    let interval = Duration::from_secs_f64(1.0 / fps);
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos() as u64;
    let mut rng = Rng(seed | 1);
    let mut packetizer = Packetizer::default();
    let (mut packet, mut datagram) = ([0; MAX_PACKET], [0; MAX_DATAGRAM]);
    let (start, mut next, mut beat) = (Instant::now(), Instant::now(), Instant::now());
    let (mut i, mut frame_id) = (0, 0u32);
    // Packets sent since the last overhead printout: data, recovery.
    let (mut since, mut data_sent, mut recovery_sent) = (Instant::now(), 0, 0);

    loop {
        next += interval;
        thread::sleep(next.saturating_duration_since(Instant::now()));
        let mut current = watching.lock().unwrap();
        let Some(watching) = current.as_mut() else {
            continue;
        };
        if watching.heard.elapsed() >= TIMEOUT {
            println!("Viewer {} stopped answering", watching.viewer);
            *current = None;
            continue;
        }
        if std::mem::take(&mut watching.restart) {
            watching.restarted = Some((frame_id, Instant::now()));
            i = 0;
        }
        let sent_us = start.elapsed().as_micros() as u64;
        if beat.elapsed() >= HEARTBEAT_INTERVAL {
            let heartbeat = notice_packet(
                &mut packet,
                sent_us,
                Notice::Heartbeat {
                    control: false,
                    admin: false,
                    echo: None,
                },
            );
            let sealed = watching.stream.seal(heartbeat, &mut datagram);
            let _ = udp.send_to(sealed, watching.viewer);
            beat = Instant::now();
        }
        let (range, keyframe) = &units[i];
        let header = PacketHeader {
            sent_us,
            frame_id,
            kind: KIND_VIDEO,
            depth: u8::from(!*keyframe),
            ..Default::default()
        };
        let fec = match fec {
            Some(fec) => Fec::Fixed(fec),
            None => Fec::Adaptive(watching.loss),
        };
        // Send errors are ignored, like any other loss.
        let mut datagrams = 0;
        let sent = packetizer.send(&data[range.clone()], header, fec, |d| {
            datagrams += 1;
            if !rng.chance(loss) {
                udp.send_to(watching.stream.seal(d, &mut datagram), watching.viewer)?;
            }
            std::result::Result::Ok(())
        });
        watching.loss.sent(datagrams);
        data_sent += range.len().div_ceil(MAX_PAYLOAD);
        recovery_sent += sent.unwrap_or(0);
        if since.elapsed() >= 2 * SECOND {
            let overhead = recovery_sent as f64 / data_sent.max(1) as f64 * 100.0;
            let reported = watching.loss.loss * 100.0;
            println!("FEC overhead {overhead:4.1}%  (viewer reports {reported:.2}% loss)");
            (since, data_sent, recovery_sent) = (Instant::now(), 0, 0);
        }
        (i, frame_id) = ((i + 1) % units.len(), frame_id.wrapping_add(1));
    }
}

/// Splits an HEVC Annex B stream into access units.
fn access_units(data: &[u8]) -> Vec<Unit> {
    let mut units = Vec::new();
    let (mut start, mut has_picture, mut keyframe) = (0, false, false);

    // Offsets just past each 00 00 01 start code, where a NAL unit header begins.
    let nals = (0..data.len().saturating_sub(3))
        .filter(|&i| data[i..i + 3] == [0, 0, 1])
        .map(|i| i + 3);
    for nal in nals {
        let code = if nal >= 4 && data[nal - 4] == 0 {
            nal - 4
        } else {
            nal - 3
        };
        let kind = (data[nal] >> 1) & 0x3f;
        let picture = kind < 32;
        // The next frame begins at its first slice, or at the access unit delimiter,
        // parameter sets or prefix SEI that come before it.
        let first_slice = picture && data.get(nal + 2).is_some_and(|b| b & 0x80 != 0);
        if has_picture && (first_slice || matches!(kind, 32..=35 | 39 | 41..=44 | 48..=55)) {
            units.push((start..code, keyframe));
            (start, has_picture, keyframe) = (code, false, false);
        }
        has_picture |= picture;
        keyframe |= (16..=23).contains(&kind); // IRAP pictures
    }
    if has_picture {
        units.push((start..data.len(), keyframe));
    }
    units
}

/// xorshift64, for simulated packet loss.
struct Rng(u64);

impl Rng {
    fn chance(&mut self, p: f64) -> bool {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64) < p
    }
}
