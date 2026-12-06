//! The sharer's side of the network: who joins, who's watching, and what they say. It all
//! comes through one UDP socket.
//!
//! Viewers watch; one may be admin (see `common::gate`), who controls the computer, and may
//! lend that to another viewer, take it back whenever it likes (by taking the mouse and
//! keyboard, say), or kick a viewer out, turning its device away for good. One viewer
//! controls the computer at a time: the input of all others goes nowhere.

use crate::*;
use common::{
    auth::{GUESS_REFILL, MAX_GUESSES},
    crypt::Opener,
    device::DeviceId,
    gate::{Gate, MAX_CODE_GUESSES},
    handshake::{Refusal, Sharer, split_report},
    input::{InputReceiver, split_input},
    proto::*,
    roster::{Member, roster_packet},
    router::{self, Forward, Status},
    udp::{Received, Udp},
};
use std::{
    io::{self, Write},
    sync::{Condvar, MutexGuard, OnceLock},
};

/// What viewers are told when the server ends because someone wants it to.
pub const QUIT: &str = "it quit";

/// How often a viewer is told that its session is over, until it says that it has heard...
const BYE_INTERVAL: Duration = Duration::from_millis(100);

/// ...or for this long.
const BYE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the server waits for that when it ends.
const QUIT_TIMEOUT: Duration = SECOND;

/// How long to wait after receiving failed.
const RECEIVE_RETRY: Duration = Duration::from_millis(100);

static HUB: OnceLock<Hub> = OnceLock::new();

/// Ends the server, after telling viewers why.
pub fn quit(code: i32, why: &str) -> ! {
    if let Some(hub) = HUB.get() {
        hub.close(why);
    }
    exit_now(code)
}

/// Ends the process on the spot. The usual way would have the graphics driver clean up under
/// the threads that use it, which hangs at times.
pub fn exit_now(code: i32) -> ! {
    let _ = io::stdout().flush();
    #[cfg(target_os = "linux")]
    // SAFETY: there's nothing left to do for anyone.
    unsafe {
        libc::_exit(code)
    }
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: as above.
        let _ = unsafe { TerminateProcess(GetCurrentProcess(), code as u32) };
        loop {
            thread::park();
        }
    }
}

pub struct Hub {
    udp: Arc<Udp>,
    audience: Arc<Audience>,
    /// Gets the router to forward the port, if it's to.
    forward: Option<Arc<Forward>>,
    /// Whether viewers may control the computer, and how they do.
    control: Arc<Control>,
    /// Which devices may join, and as what.
    roles: Arc<Roles>,
    sessions: Mutex<Sessions>,
    /// One ended.
    ended: Condvar,
}

/// The viewers' sessions.
#[derive(Default)]
struct Sessions {
    by_id: HashMap<u64, Arc<Connection>>,
    /// The admin's.
    admin: Option<u64>,
    /// The one the admin lent control to, if it did.
    lent: Option<u64>,
    /// The number of the last that joined.
    numbered: u32,
    /// The server ends: there won't be more.
    closed: bool,
}

impl Sessions {
    /// The session that controls the computer, if viewers may.
    fn controls(&self, allowed: bool) -> Option<u64> {
        self.lent.or(self.admin).filter(|_| allowed)
    }
}

/// A viewer's session.
struct Connection {
    viewer: Arc<Viewer>,
    /// Its number, as others are told (see `Member::number`).
    number: u32,
    /// Opens its reports.
    reports: Mutex<Opener>,
    /// Whether it's the admin.
    admin: bool,
    /// Which device it is.
    device: DeviceId,
    /// Makes sense of its input.
    input: Mutex<InputReceiver>,
    /// The number of the last order it gave, which was done.
    ordered: Mutex<u32>,
    ending: Mutex<Ending>,
    changed: Condvar,
}

#[derive(Default)]
struct Ending {
    /// The viewer left.
    left: bool,
    /// The server ends it, for this reason.
    why: Option<String>,
}

impl Connection {
    fn new(udp: Arc<Udp>, addr: SocketAddr, sharer: Sharer, number: u32) -> Self {
        Self {
            viewer: Arc::new(Viewer::new(udp, addr, sharer.stream)),
            number,
            reports: Mutex::new(sharer.reports),
            admin: sharer.admin,
            device: sharer.device,
            input: Mutex::new(sharer.input),
            ordered: Mutex::new(0),
            ending: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    /// Takes a sealed report that came from `from`; returns whether the viewer needs
    /// something it didn't before, and the admin's order, if it's new.
    fn report(&self, sealed: &mut [u8], from: SocketAddr) -> (bool, Option<Command>) {
        let mut reports = self.reports.lock().unwrap();
        // An old one that comes late (or again) says nothing about now.
        let Some(report) = reports.open_newest(sealed).and_then(Report::read) else {
            return (false, None);
        };
        if report.leaving {
            self.end(|ending| ending.left = true);
            return (false, None);
        }
        let mut ordered = self.ordered.lock().unwrap();
        let order = (report.order)
            .filter(|order| self.admin && order.number > *ordered)
            .map(|order| {
                *ordered = order.number;
                order.what
            });
        (self.viewer.report(&report, from), order)
    }

    fn end(&self, end: impl FnOnce(&mut Ending)) {
        end(&mut self.ending.lock().unwrap());
        self.changed.notify_all();
    }

    /// Waits until `done`, for `timeout` at most.
    fn wait(&self, timeout: Duration, done: impl Fn(&Ending) -> bool) -> MutexGuard<'_, Ending> {
        let ending = self.ending.lock().unwrap();
        let wait = self
            .changed
            .wait_timeout_while(ending, timeout, |e| !done(e));
        wait.unwrap().0
    }
}

/// How a session ended.
enum End {
    /// The viewer left.
    Left,
    /// It stopped answering.
    Silent,
    /// The server ended it, for this reason.
    Over(String),
}

impl Hub {
    /// The program's only one.
    pub fn open(
        udp: Arc<Udp>,
        audience: Arc<Audience>,
        forward: Option<Arc<Forward>>,
        control: Arc<Control>,
        roles: Arc<Roles>,
    ) -> &'static Self {
        HUB.get_or_init(|| Self {
            udp,
            audience,
            forward,
            control,
            roles,
            sessions: Mutex::default(),
            ended: Condvar::new(),
        })
    }

    /// Takes what comes in, forever.
    pub fn run(&self, cfg: &Config, capture: &Capture, mut gate: Gate) {
        thread::scope(|s| {
            if let Some(forward) = &self.forward {
                s.spawn(|| forward.run(describe_forwarding));
            }
            let mut buf = [0; MAX_DATAGRAM];
            loop {
                let (len, from) = match self.udp.receive(&mut buf) {
                    std::result::Result::Ok(Received::Datagram(len, from)) => (len, from),
                    std::result::Result::Ok(Received::Nothing | Received::Refused) => continue,
                    Err(e) => {
                        eprintln!("UDP: {e}");
                        thread::sleep(RECEIVE_RETRY);
                        continue;
                    }
                };
                let datagram = &mut buf[..len];
                if let Some((session, sealed)) = split_report(datagram) {
                    self.report(session, sealed, from);
                } else if let Some((session, sealed)) = split_input(datagram) {
                    self.input(session, sealed);
                } else if let Some((session, connection)) =
                    self.handshake(&mut gate, datagram, from)
                {
                    // Each viewer on a thread of its own; they all watch the same capture.
                    let serve = move || self.serve(session, &connection, cfg, capture);
                    let thread = thread::Builder::new().name("viewer".into());
                    if let Err(e) = thread.spawn_scoped(s, serve) {
                        eprintln!("Viewer {from}: {e}");
                        self.forget(session);
                    }
                }
            }
        })
    }

    /// A sealed report came for a session.
    fn report(&self, session: u64, sealed: &mut [u8], from: SocketAddr) {
        let connection = self.sessions.lock().unwrap().by_id.get(&session).cloned();
        let Some(connection) = connection else {
            return;
        };
        let (wants, order) = connection.report(sealed, from);
        if wants {
            self.audience.wake();
        }
        if let Some(order) = order {
            self.order(&connection, order);
        }
    }

    /// Does what the admin says.
    fn order(&self, admin: &Connection, order: Command) {
        let mut sessions = self.sessions.lock().unwrap();
        let find = |number| {
            (sessions.by_id.iter())
                .find(|(_, connection)| connection.number == number && !connection.admin)
                .map(|(session, connection)| (*session, connection.clone()))
        };
        match order {
            Command::Lend(number) => {
                let Some((session, to)) = find(number) else {
                    return;
                };
                if sessions.lent != Some(session) {
                    self.let_go(sessions.controls(true));
                    sessions.lent = Some(session);
                    println!(
                        "Viewer {} controls this computer now (the admin lent it)",
                        to.viewer.name()
                    );
                }
            }
            Command::TakeBack => {
                if let Some(lent) = sessions.lent.take() {
                    self.let_go(Some(lent));
                    println!(
                        "The admin, {}, controls this computer again",
                        admin.viewer.name()
                    );
                }
            }
            Command::Kick(number) => {
                let Some((session, kicked)) = find(number) else {
                    return;
                };
                if sessions.lent == Some(session) {
                    sessions.lent = None;
                    self.let_go(Some(session));
                }
                let name = kicked.viewer.name();
                match self.roles.ban(kicked.device, &name) {
                    std::result::Result::Ok(path) => println!(
                        "The admin kicked viewer {name} out, and turned its device away ({} in {})",
                        kicked.device,
                        path.display()
                    ),
                    Err(e) => eprintln!("Turning viewer {name}'s device away: {e:#}"),
                }
                kicked.end(|ending| {
                    ending.why = Some("the sharer's admin turned this device away".into());
                });
            }
        }
    }

    /// Lets go of all a session held, if it controlled the computer: keys and buttons, and
    /// its game controllers.
    fn let_go(&self, session: Option<u64>) {
        if let Some(session) = session {
            self.control.release_all();
            self.control.unplug(session);
        }
    }

    /// Input came for a session: it's done if the viewer controls the computer.
    fn input(&self, session: u64, sealed: &mut [u8]) {
        let (connection, controls) = {
            let sessions = self.sessions.lock().unwrap();
            let controls = sessions.controls(self.control.is_allowed());
            (sessions.by_id.get(&session).cloned(), controls)
        };
        // Others' input goes nowhere (and stays to be done, if it's recent, when the viewer
        // gets control).
        let Some(connection) = connection.filter(|_| controls == Some(session)) else {
            return;
        };
        let mut input = connection.input.lock().unwrap();
        let viewer = &connection.viewer;
        if input.receive(sealed, |action| self.control.act(session, viewer, action)) {
            self.control.heard(session);
        }
    }

    /// Goes on with a handshake; returns the session, if the viewer is in with that.
    fn handshake(
        &self,
        gate: &mut Gate,
        datagram: &[u8],
        from: SocketAddr,
    ) -> Option<(u64, Arc<Connection>)> {
        let reply = gate.receive(datagram, from, Instant::now())?;
        // If it doesn't get there, the viewer asks again.
        let _ = self.udp.send_to(&reply.datagram, from);
        let sharer = match reply.outcome? {
            std::result::Result::Ok(sharer) => sharer,
            Err(refusal) => {
                eprintln!("Viewer {from}: {}", describe(refusal));
                return None;
            }
        };
        let session = sharer.session;
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.closed {
            return None;
        }
        sessions.numbered += 1;
        let number = sessions.numbered;
        let connection = Arc::new(Connection::new(self.udp.clone(), from, sharer, number));
        if connection.admin {
            // The same device again: its old session gives way.
            if let Some(old) = self.roles.lead(connection.device, session, from)
                && let Some(old) = sessions.by_id.get(&old)
            {
                old.end(|ending| {
                    ending.why = Some("this device joined as admin again".into());
                });
            }
            self.let_go(sessions.controls(true));
            (sessions.admin, sessions.lent) = (Some(session), None);
        }
        sessions.by_id.insert(session, connection.clone());
        Some((session, connection))
    }

    /// Streams to a viewer until its session ends.
    fn serve(&self, session: u64, connection: &Connection, cfg: &Config, capture: &Capture) {
        let role = if connection.admin {
            "as admin"
        } else {
            "to watch"
        };
        let (name, device) = (connection.viewer.name(), connection.device);
        println!("Viewer {name} joined {role} (device {device})");
        let end = match capture.start(cfg, connection.viewer.clone()) {
            std::result::Result::Ok(stream) => {
                let end = self.watch(session, connection, &stream);
                match (stream.stop(), end) {
                    // It stopped by itself.
                    (Some(why), _) => End::Over(format!("streaming failed: {why}")),
                    (None, Some(end)) => end,
                    (None, None) => End::Over("the capture stopped".into()),
                }
            }
            Err(e) => End::Over(format!("{e:#}")),
        };
        {
            let mut sessions = self.sessions.lock().unwrap();
            if sessions.controls(true) == Some(session) {
                self.control.release_all();
            }
            // Without its admin, nobody keeps control the admin lent.
            if sessions.admin == Some(session) {
                self.roles.step_down(session);
                self.let_go(sessions.lent);
                (sessions.admin, sessions.lent) = (None, None);
            }
            if sessions.lent == Some(session) {
                sessions.lent = None;
            }
            self.control.unplug(session);
        }
        let viewer = connection.viewer.name();
        match end {
            End::Left => println!("Viewer {viewer} left"),
            End::Silent => println!("Viewer {viewer} stopped answering"),
            End::Over(why) => {
                eprintln!("Viewer {viewer}: {why}");
                self.say_bye(connection, &why);
            }
        }
        self.forget(session);
    }

    /// Tells a viewer that the server is there, until its session ends. Returns how, unless
    /// streaming ended by itself.
    fn watch(&self, session: u64, connection: &Connection, stream: &Session) -> Option<End> {
        let viewer = &connection.viewer;
        while !stream.is_finished() {
            let allowed = self.control.is_allowed();
            let control = self.sessions.lock().unwrap().controls(allowed) == Some(session);
            let admin = connection.admin && allowed;
            let echo = viewer.echo();
            let heartbeat = Notice::Heartbeat {
                control,
                admin,
                echo,
            };
            viewer.notify(heartbeat, self.audience.now_us());
            let mut packet = [0; MAX_PACKET];
            let members = self.roster(connection);
            viewer.tell(roster_packet(&mut packet, self.audience.now_us(), &members));
            let ending = connection.wait(HEARTBEAT_INTERVAL, |e| e.left || e.why.is_some());
            if ending.left {
                return Some(End::Left);
            }
            if let Some(why) = &ending.why {
                return Some(End::Over(why.clone()));
            }
            if viewer.silence() >= TIMEOUT {
                return Some(End::Silent);
            }
        }
        None
    }

    /// Who's watching, as `to` is to be told: where the others are only if it's the admin.
    fn roster(&self, to: &Connection) -> Vec<Member> {
        self.roster_while(to, self.control.is_allowed())
    }

    /// The same, while viewers may control the computer, or not.
    fn roster_while(&self, to: &Connection, allowed: bool) -> Vec<Member> {
        let sessions = self.sessions.lock().unwrap();
        let controls = sessions.controls(allowed);
        let mut members: Vec<_> = (sessions.by_id.iter())
            .map(|(session, connection)| {
                let you = std::ptr::eq(&**connection, to);
                Member {
                    number: connection.number,
                    addr: (to.admin || you).then(|| connection.viewer.addr()),
                    device: connection.device.number(),
                    control: controls == Some(*session),
                    admin: connection.admin,
                    you,
                }
            })
            .collect();
        // The same order each time: the one told first, the admin next, then as they came.
        members.sort_by_key(|member| (!member.you, !member.admin, member.number));
        members
    }

    /// Tells a viewer that its session is over, until it has heard.
    fn say_bye(&self, connection: &Connection, why: &str) {
        let start = Instant::now();
        while start.elapsed() < BYE_TIMEOUT {
            let now_us = self.audience.now_us();
            connection.viewer.notify(Notice::Bye(why), now_us);
            if connection.wait(BYE_INTERVAL, |e| e.left).left {
                return;
            }
        }
    }

    fn forget(&self, session: u64) {
        self.sessions.lock().unwrap().by_id.remove(&session);
        self.ended.notify_all();
    }

    /// Ends all sessions, for this reason.
    fn close(&self, why: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.closed = true;
        for connection in sessions.by_id.values() {
            connection.end(|ending| {
                ending.why.get_or_insert_with(|| why.to_owned());
            });
        }
        // Their threads tell the viewers.
        let wait = self
            .ended
            .wait_timeout_while(sessions, QUIT_TIMEOUT, |s| !s.by_id.is_empty());
        drop(wait);
        if let Some(forward) = &self.forward {
            forward.close();
        }
    }
}

/// Says whether viewers on the internet can connect straight to the sharer.
fn describe_forwarding(status: &Status) {
    match status {
        Status::Forwarded(public, by) if router::is_private(*public.ip()) => eprintln!(
            "The router forwards port {} ({by}), but its own address, {}, is private: another \
             router stands between it and the internet, and viewers out there can't connect \
             unless that one forwards the port too",
            public.port(),
            public.ip(),
        ),
        Status::Forwarded(public, by) => {
            println!(
                "The router forwards a port ({by}): viewers on the internet can connect to {public}"
            )
        }
        Status::Failed(why) => eprintln!("The router doesn't forward a port: {why} (trying on)"),
    }
}

/// Why a viewer wasn't let in, for the sharer to read.
fn describe(refusal: Refusal) -> String {
    match refusal {
        Refusal::LockedOut { retry } => format!("locked out for {}", hours(retry)),
        Refusal::WrongPassword { left: 0 } => format!(
            "wrong password, no guesses left (one comes back every {})",
            hours(GUESS_REFILL)
        ),
        Refusal::WrongPassword { left } => {
            format!("wrong password, {left} of {MAX_GUESSES} guesses left")
        }
        Refusal::WrongCode { left: 0 } => format!(
            "wrong code, no guesses left (one comes back every {})",
            hours(GUESS_REFILL)
        ),
        Refusal::WrongCode { left } => {
            format!("wrong code, {left} of {MAX_CODE_GUESSES} guesses left")
        }
        Refusal::CodesLockedOut { retry } => {
            format!("too many wrong codes, locked out for {}", hours(retry))
        }
        Refusal::TooManyCodes { retry } => format!(
            "too many wrong codes from everywhere lately (someone may know the password): the \
             next is taken in {}",
            hours(retry)
        ),
        Refusal::NotAdmin => "asked to join as admin, from a device that isn't on the list".into(),
        Refusal::AdminTaken => "asked to join as admin, but another device is admin".into(),
        Refusal::Banned => "its device was turned away".into(),
        Refusal::NoControl => "asked to join as admin, but control is off".into(),
        Refusal::Failed => refusal.to_string(),
    }
}

/// A duration as hours and minutes, rounded up.
fn hours(duration: Duration) -> String {
    let minutes = duration.as_secs().div_ceil(60);
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{
        handshake::{Join, Step, Viewer as Joined},
        udp::Udp,
    };

    /// Where the sharer is, and a viewer there.
    fn meet() -> (Connection, Joined, Udp, u64) {
        meet_as(false, 1)
    }

    /// The same, the viewer admin if `admin`, with this number.
    fn meet_as(admin: bool, number: u32) -> (Connection, Joined, Udp, u64) {
        let bind = || Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (sharer, viewer) = (bind(), bind());
        let (from, to) = (viewer.local_addr().unwrap(), sharer.local_addr().unwrap());
        let (mut gate, mut join) = (Gate::new(""), Join::new(""));
        let now = Instant::now();
        let offer = gate.receive(&join.knock(to), from, now).unwrap();
        join.receive(&offer.datagram, to).unwrap();
        let reply = gate.receive(&join.answer().unwrap(), from, now).unwrap();
        let Step::Joined(joined) = join.receive(&reply.datagram, to).unwrap() else {
            panic!("not let in");
        };
        let mut admitted = reply.outcome.unwrap().ok().unwrap();
        admitted.admin = admin;
        let session = admitted.session;
        let connection = Connection::new(Arc::new(sharer), from, admitted, number);
        (connection, *joined, viewer, session)
    }

    /// What the viewer is told next.
    fn told(joined: &mut Joined, viewer: &Udp) -> Option<String> {
        let mut buf = [0; MAX_DATAGRAM];
        viewer.set_timeout(Some(SECOND)).unwrap();
        let Received::Datagram(len, _) = viewer.receive(&mut buf).unwrap() else {
            return None;
        };
        let packet = joined.stream.open(&mut buf[..len]).unwrap();
        Some(match parse_notice(packet).unwrap() {
            Notice::Heartbeat { .. } => String::new(),
            Notice::Bye(why) => why.to_owned(),
        })
    }

    #[test]
    fn reports_are_for_one_session() {
        let (connection, joined, viewer, session) = meet();
        let (other, ..) = meet();
        let from = viewer.local_addr().unwrap();
        let report = Report {
            keyframe: true,
            ..Default::default()
        };
        let sealed = joined.reports.seal(&report);
        let (id, sealed) = (session, &sealed[8..]);
        assert_eq!(
            split_report(&mut joined.reports.seal(&report)).unwrap().0,
            id
        );
        assert!(!other.report(&mut sealed.to_vec(), from).0);
        assert!(connection.report(&mut sealed.to_vec(), from).0);
        assert_eq!(connection.viewer.pending(), Repair::Keyframe);
        // Once only.
        connection.viewer.keyframe_sent(1);
        assert!(!connection.report(&mut sealed.to_vec(), from).0);
        assert_eq!(connection.viewer.pending(), Repair::None);
    }

    #[test]
    fn viewers_hear_why_it_ends() {
        let (connection, mut joined, viewer, _) = meet();
        let from = viewer.local_addr().unwrap();
        let hub = Hub {
            udp: connection.viewer.udp(),
            audience: Arc::default(),
            forward: None,
            control: Arc::new(Control::load(false)),
            roles: Arc::new(Roles::load(false)),
            sessions: Mutex::default(),
            ended: Condvar::new(),
        };
        let start = Instant::now();
        thread::scope(|s| {
            let bye = s.spawn(|| hub.say_bye(&connection, "because"));
            // It's said again until the viewer leaves.
            for _ in 0..3 {
                assert_eq!(told(&mut joined, &viewer).as_deref(), Some("because"));
            }
            assert!(!bye.is_finished());
            let leaving = Report {
                leaving: true,
                ..Default::default()
            };
            connection.report(&mut joined.reports.seal(&leaving)[8..], from);
            bye.join().unwrap();
        });
        assert!(start.elapsed() < BYE_TIMEOUT / 2);
        // Or not for long, if there's no telling.
        let (silent, ..) = meet();
        let start = Instant::now();
        hub.say_bye(&silent, "because");
        assert!(start.elapsed() < BYE_TIMEOUT + BYE_INTERVAL);
    }

    #[test]
    fn closing_waits_for_everyone() {
        let (connection, ..) = meet();
        let connection = Arc::new(connection);
        let hub = Hub {
            udp: connection.viewer.udp(),
            audience: Arc::default(),
            forward: None,
            control: Arc::new(Control::load(false)),
            roles: Arc::new(Roles::load(false)),
            sessions: Mutex::default(),
            ended: Condvar::new(),
        };
        let start = Instant::now();
        hub.close("nobody's there");
        assert!(start.elapsed() < QUIT_TIMEOUT / 2);

        let sessions = &hub.sessions;
        sessions.lock().unwrap().by_id.insert(7, connection.clone());
        thread::scope(|s| {
            s.spawn(|| {
                let ending = connection.wait(5 * SECOND, |e| e.why.is_some());
                assert_eq!(ending.why.as_deref(), Some("it's late"));
                drop(ending);
                thread::sleep(Duration::from_millis(100));
                hub.forget(7);
            });
            let start = Instant::now();
            hub.close("it's late");
            let took = start.elapsed();
            assert!(
                took >= Duration::from_millis(100) && took < QUIT_TIMEOUT,
                "{took:?}"
            );
        });
        assert!(sessions.lock().unwrap().by_id.is_empty());
        // But not forever.
        sessions.lock().unwrap().by_id.insert(8, connection.clone());
        let start = Instant::now();
        hub.close("it's late");
        assert!(start.elapsed() < 2 * QUIT_TIMEOUT);
    }

    #[test]
    fn durations_read_well() {
        assert_eq!(hours(Duration::from_secs(59)), "1 min");
        assert_eq!(hours(GUESS_REFILL), "6 h");
        assert_eq!(hours(Duration::from_secs(3601)), "1 h 1 min");
    }

    /// An admin's orders, as they come in its reports: each once, and only an admin's.
    #[test]
    fn orders_are_the_admins_and_done_once() {
        let (admin, joined, viewer, _) = meet_as(true, 1);
        let (member, member_joined, member_viewer, _) = meet_as(false, 2);
        let order = |number, what| Report {
            order: Some(Order { number, what }),
            ..Default::default()
        };
        let from = viewer.local_addr().unwrap();
        let lend = order(1, Command::Lend(2));
        let sealed = joined.reports.seal(&lend);
        assert_eq!(
            admin.report(&mut sealed[8..].to_vec(), from).1,
            Some(Command::Lend(2))
        );
        // Said again in the next report, it's done already.
        let sealed = joined.reports.seal(&lend);
        assert_eq!(admin.report(&mut sealed[8..].to_vec(), from).1, None);
        let sealed = joined.reports.seal(&order(2, Command::TakeBack));
        assert_eq!(
            admin.report(&mut sealed[8..].to_vec(), from).1,
            Some(Command::TakeBack)
        );
        // A viewer that isn't admin gives none.
        let from = member_viewer.local_addr().unwrap();
        let sealed = member_joined.reports.seal(&order(9, Command::Kick(1)));
        assert_eq!(member.report(&mut sealed[8..].to_vec(), from).1, None);
    }

    #[test]
    fn the_admin_lends_control_takes_it_back_and_kicks_viewers_out() {
        let dir = std::env::temp_dir().join(format!(
            "remdes-hub-{:016x}",
            u64::from_le_bytes(common::util::random())
        ));
        let (admin, ..) = meet_as(true, 1);
        let (guest, ..) = meet_as(false, 2);
        let (pest, ..) = meet_as(false, 3);
        let hub = Hub {
            udp: admin.viewer.udp(),
            audience: Arc::default(),
            forward: None,
            control: Arc::new(Control::load(false)),
            roles: Arc::new(Roles::in_dir(&dir)),
            sessions: Mutex::default(),
            ended: Condvar::new(),
        };
        let (admin, guest, pest) = (Arc::new(admin), Arc::new(guest), Arc::new(pest));
        {
            let mut sessions = hub.sessions.lock().unwrap();
            for (session, connection) in [(10, &admin), (20, &guest), (30, &pest)] {
                sessions.by_id.insert(session, connection.clone());
            }
            sessions.admin = Some(10);
        }
        let controls = || hub.sessions.lock().unwrap().controls(true);
        assert_eq!(controls(), Some(10));
        hub.order(&admin, Command::Lend(2));
        assert_eq!(controls(), Some(20));
        // Not to itself, nor to nobody.
        hub.order(&admin, Command::Lend(1));
        hub.order(&admin, Command::Lend(77));
        assert_eq!(controls(), Some(20));
        hub.order(&admin, Command::TakeBack);
        assert_eq!(controls(), Some(10));
        // Everyone hears who's there, and which controls the computer; only the admin where
        // they are.
        hub.order(&admin, Command::Lend(3));
        let told = hub.roster_while(&guest, true);
        assert_eq!(told.iter().map(|m| m.number).collect::<Vec<_>>(), [2, 1, 3]);
        assert!(told[0].you && told[0].addr.is_some());
        assert!(told[1].admin && told[1].addr.is_none() && !told[1].control);
        assert!(told[2].control && told[2].addr.is_none());
        assert!(
            hub.roster(&admin)
                .iter()
                .all(|m| m.addr.is_some() && !m.control)
        );
        assert_eq!(told[2].device, pest.device.number());
        // A kick ends the session, turns the device away, and takes back what it held.
        hub.order(&admin, Command::Kick(3));
        assert_eq!(controls(), Some(10));
        let ending = pest.wait(SECOND, |e| e.why.is_some());
        assert_eq!(
            ending.why.as_deref(),
            Some("the sharer's admin turned this device away")
        );
        use common::gate::Roles as _;
        assert!(hub.roles.is_banned(&pest.device) && !hub.roles.is_banned(&guest.device));
        // The admin is never kicked.
        hub.order(&admin, Command::Kick(1));
        assert!(admin.ending.lock().unwrap().why.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
