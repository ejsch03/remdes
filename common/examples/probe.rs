//! Test viewer: connects to a sharer, reassembles its video stream and writes it to a
//! file you can play with `ffplay` or `mpv`. Useful to check the sharer on its own.
//!
//!     cargo run -p common --release --example probe -- [sharer] [out.h265] [lines]
//!
//! Give the sharer's password, if it has one, in `REMDES_PASSWORD`, and a one-time code in
//! `REMDES_CODE` if it lets viewers control it. With `lines`, it asks for a picture no larger
//! than that (like the client's Resolution option); with `PROBE_FULL_COLOR` set, for full
//! color. Each second it says how many frames came, and the longest wait for one.
//!
//! With `PROBE_WATCH` set, the password is the sharer's one for guests. With `PROBE_ADMIN`
//! set, it asks to join as admin (which takes the code). With `PROBE_DEVICE` naming a file,
//! it's the device whose key is kept there (made if there's none), else one made up for the
//! run. With `PROBE_REMEMBER` naming a file, it keeps there the login a code let in, and
//! gives it instead of a code next time.
//!
//! With `PROBE_CONTROL` set, it tries out control: it moves the pointer to a quarter of the
//! picture's width and height after 2 seconds, to three quarters after 5, and presses
//! Caps Lock after 8 seconds and again after 10.
//!
//! As admin, `PROBE_ORDERS` gives orders, at seconds after it joined, about viewers by their
//! numbers in the roster (which it prints): `3 lend 2, 6 take, 9 kick 2`.

use common::{
    cursor::{CursorReceiver, Place},
    device::DeviceKey,
    dial::{self, Target},
    handshake::Join,
    input::{InputSender, Press},
    proto::*,
    roster,
    udp::Udp,
    *,
};
use std::{
    fs::File,
    io::Write,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let address = args.next().unwrap_or_else(|| "127.0.0.1".into());
    let path = args.next().unwrap_or_else(|| "probe.h265".into());
    let wishes = Wishes {
        quality: Quality {
            lines: args
                .next()
                .map(|lines| lines.parse())
                .transpose()?
                .unwrap_or(0),
            full_color: std::env::var_os("PROBE_FULL_COLOR").is_some_and(|v| !v.is_empty()),
            ..Default::default()
        },
        ..Default::default()
    };

    // Gets in the same way as the client.
    let udp = Udp::bind_any(0)?;
    udp.set_receive_buffer(2 * 1024 * 1024)?;
    let target = Target::resolve(&address)?;
    let password = std::env::var("REMDES_PASSWORD").unwrap_or_default();
    let never = AtomicBool::new(false);
    let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let device = match std::env::var_os("PROBE_DEVICE") {
        Some(path) => {
            let seed = std::fs::read(&path).ok().and_then(|b| b.try_into().ok());
            let key = seed.map_or_else(DeviceKey::new, DeviceKey::from_seed);
            std::fs::write(&path, key.seed())?;
            key
        }
        None => DeviceKey::new(),
    };
    println!("Device {}", device.id());
    let join = (Join::new(&password).watching(set("PROBE_WATCH")))
        .admin(set("PROBE_ADMIN"))
        .device(device);
    let door = dial::reach(&udp, &target, join, &never)?.context("stopped")?;
    let way = door.sharer();
    let mut code = std::env::var("REMDES_CODE").ok();
    // A file that keeps the login a code let in, standing in for codes after.
    let remember = std::env::var_os("PROBE_REMEMBER").map(std::path::PathBuf::from);
    let remembered = (remember.as_ref())
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| bytes.try_into().ok());
    let mut link = (door.enter(&never, remembered, |_| code.take()))?.context("stopped")?;
    if let (Some(path), Some(secret)) = (&remember, link.remember) {
        std::fs::write(path, secret)?;
        println!("Remembered the login in {}", path.display());
    }
    println!(
        "Connected to {way}{}; writing {path}",
        if link.admin { " as admin" } else { "" }
    );
    let mut control = Some(InputSender::new(link.input));
    let trying = std::env::var_os("PROBE_CONTROL").is_some();
    let joined = Instant::now();
    let mut orders = orders()?;
    let mut order = None;
    // What to do when, trying out control.
    let caps = Press::Key(0x39);
    let mut script: Vec<(u64, Option<(f32, f32)>)> = vec![
        (2, Some((0.25, 0.25))),
        (5, Some((0.75, 0.75))),
        (8, None),
        (10, None),
    ];
    let mut may = None;

    let mut out = File::create(&path)?;
    let mut datagram = [0; MAX_DATAGRAM];
    let mut reassembler = Reassembler::default();
    let mut damage = Damage::default();
    let mut started = false;
    let (mut heard, mut reported) = (Instant::now(), None::<Instant>);
    let (mut since, mut frames, mut bytes, mut lost) = (Instant::now(), 0, 0, 0);
    let (mut last_frame, mut longest) = (None::<Instant>, Duration::ZERO);
    udp.set_timeout(Some(REPORT_INTERVAL))?;
    // What the sharer says of its pointer, and of who's watching.
    let mut pointer = CursorReceiver::default();
    let mut members = Vec::new();

    loop {
        if let Some(input) = control.as_mut().filter(|_| trying) {
            let now = Instant::now();
            let due = script
                .first()
                .is_some_and(|(at, _)| joined.elapsed().as_secs() >= *at);
            if due {
                match script.remove(0).1 {
                    Some((x, y)) => {
                        println!("Pointer to ({x}, {y})");
                        input.point(x, y);
                    }
                    None => {
                        println!("Caps Lock");
                        input.press(caps, true, now);
                        input.press(caps, false, now);
                    }
                }
            }
            if due || input.is_due(now) {
                udp.send(&input.datagram(now))?;
            }
        }
        // The orders that are due, the newest told from then on.
        let due = orders
            .iter()
            .take_while(|(at, _)| joined.elapsed() >= *at)
            .count();
        let mut urgent = false;
        for (_, what) in orders.drain(..due) {
            let number = order.map_or(1, |o: Order| o.number + 1);
            println!("Order {number}: {what:?}");
            order = Some(Order { number, what });
            urgent = true;
        }
        // As the client does, so losses get repaired.
        if urgent || reported.is_none_or(|at| at.elapsed() >= REPORT_INTERVAL) {
            reported = Some(Instant::now());
            let report = Report {
                keyframe: !started,
                newest: reassembler.newest(),
                lost: damage.lost(),
                wishes,
                cursor: pointer.complete(),
                order,
                ..Default::default()
            };
            udp.send(&link.reports.seal(&report))?;
        }
        ensure!(heard.elapsed() < TIMEOUT, "the sharer stopped answering");
        let elapsed = since.elapsed();
        if elapsed >= SECOND {
            let secs = elapsed.as_secs_f64();
            println!(
                "{:5.1} fps  {:6.2} Mbps  lost frames {lost}  longest wait {:5.1} ms",
                f64::from(frames) / secs,
                bytes as f64 * 8.0 / secs / 1e6,
                longest.as_secs_f64() * 1e3,
            );
            (since, frames, bytes, longest) = (Instant::now(), 0, 0, Duration::ZERO);
        }

        let udp::Received::Datagram(n, _) = udp.receive(&mut datagram)? else {
            continue;
        };
        let Some(packet) = link.stream.open(&mut datagram[..n]) else {
            continue;
        };
        heard = Instant::now();
        if PacketHeader::read(packet).is_some_and(|h| h.kind == KIND_CURSOR) {
            let changed = pointer.receive(packet);
            if let (true, Some(shape)) = (changed.shape, pointer.shape()) {
                let (w, h, x, y) = (shape.width, shape.height, shape.hot_x, shape.hot_y);
                let n = pointer.complete();
                println!(
                    "Pointer shape {n}: {w}x{h}, hot spot ({x}, {y}), scale {}",
                    shape.scale
                );
            }
            if let (true, Some(place)) = (changed.place, pointer.place()) {
                let Place {
                    x,
                    y,
                    width,
                    height,
                    shape,
                } = place;
                println!("Pointer at ({x}, {y}) of {width}x{height}, shape {shape}");
            }
            continue;
        }
        if let Some((_, now)) = roster::parse_roster(packet) {
            if now != members {
                println!("Watching: {now:?}");
                members = now;
            }
            continue;
        }
        match parse_notice(packet) {
            Some(Notice::Bye(why)) => bail!("the sharer ended the stream: {why}"),
            Some(Notice::Heartbeat { control: now, .. }) if may != Some(now) => {
                may = Some(now);
                let can = if now { "may" } else { "may not" };
                println!("This viewer {can} control the sharer now");
            }
            _ => {}
        }
        let Some(frame) = reassembler.push(packet) else {
            continue;
        };
        lost += frame.lost;

        // Decoding can only start at a keyframe.
        if !started && !frame.is_keyframe() {
            continue;
        }
        if started && frame.lost > 0 {
            let id = frame.header.frame_id;
            damage.add(id.wrapping_sub(frame.lost), id.wrapping_sub(1));
        }
        damage.repaired_by(&frame.header);
        started = true;
        let now = Instant::now();
        if let Some(last) = last_frame.replace(now) {
            longest = longest.max(now - last);
        }
        out.write_all(frame.data)?;
        frames += 1;
        bytes += frame.data.len();
    }
}

/// The orders in `PROBE_ORDERS`, by when they're due.
fn orders() -> Result<Vec<(Duration, Command)>> {
    let text = std::env::var("PROBE_ORDERS").unwrap_or_default();
    let mut orders = Vec::new();
    for order in text.split(',').map(str::trim).filter(|o| !o.is_empty()) {
        let words: Vec<_> = order.split_whitespace().collect();
        let member = || -> Result<u32> { Ok(words.get(2).context("whom?")?.parse()?) };
        let what = match words.get(1).copied() {
            Some("lend") => Command::Lend(member()?),
            Some("take") => Command::TakeBack,
            Some("kick") => Command::Kick(member()?),
            _ => bail!("PROBE_ORDERS: {order:?} isn't lend, take or kick"),
        };
        orders.push((Duration::from_secs_f64(words[0].parse()?), what));
    }
    Ok(orders)
}
