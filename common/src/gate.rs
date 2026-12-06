//! The sharer's side of the handshake (see [`crate::handshake`]): who may watch, and who
//! may be admin. Viewers prove that they know the password, if there is one, and each
//! address gets a limited number of wrong guesses. They prove which device they are too, and
//! devices the sharer turned away stay out (see [`Roles`]). Viewers that ask to join as admin,
//! which lets them control the sharer, need a device the sharer lets in as admin, nobody else
//! admin, and a one-time code: each address gets [`MAX_CODE_GUESSES`] wrong ones, and there's
//! a limit to all wrong codes as well, from whatever addresses. A login that a code let in is
//! remembered for [`REMEMBERED_FOR`]. A sharer may have a second password, for guests: it
//! lets them watch, never be admin.

use crate::{
    auth::{GUESS_REFILL, GuessLimit, group},
    device::DeviceId,
    handshake::{
        ANSWER, Answer, Attempt, CODE, CODE_DIGITS, Checked, Code, CodeCheck, Entry, Exchange,
        KNOCK, Knock, OTHER_VERSION, Prefix, REMEMBER_LEN, RETRY, Refusal, Retry, Sharer, VERSION,
        Verdict, read,
    },
    token::Tokens,
};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

/// How long an attempt to join may take, and takes up room.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a viewer that knows the password has for a one-time code (each).
pub const CODE_TIMEOUT: Duration = Duration::from_secs(3 * 60);

/// How long a login that a code let in stands in for a code, on the device it was on.
pub const REMEMBERED_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Wrong codes allowed from one address, at most (one comes back every
/// [`crate::auth::GUESS_REFILL`]).
pub const MAX_CODE_GUESSES: u32 = 3;

/// Wrong codes allowed from all addresses together, at most...
pub const MAX_WRONG_CODES: u32 = 10;

/// ...each coming back after this long.
pub const WRONG_CODE_REFILL: Duration = Duration::from_secs(24 * 60 * 60 / 10);

/// One-time codes, for a sharer that viewers may control: a code proves they have the
/// device that makes them (a phone, say), as well as the password.
pub trait Codes: Send + Sync {
    /// Whether viewers may control the sharer now, so admins may join (with a code).
    fn wanted(&self) -> bool;

    /// Whether `digits` is a right code now. Each is right only once.
    fn check(&self, digits: &[u8; CODE_DIGITS]) -> bool;

    /// Keeps a login that a code let in, by its secret, for [`REMEMBERED_FOR`].
    fn remember(&self, secret: &[u8; REMEMBER_LEN]);

    /// Whether a login is remembered (and not for too long yet).
    fn remembered(&self, secret: &[u8; REMEMBER_LEN]) -> bool;
}

/// Which devices may join, and as what.
pub trait Roles: Send + Sync {
    /// Whether the sharer turned the device away, for good.
    fn is_banned(&self, device: &DeviceId) -> bool;

    /// Whether the device may be admin now: it's one the sharer lets in as admin, and no
    /// other is admin. If not, why not ([`Refusal::NotAdmin`] or [`Refusal::AdminTaken`]).
    fn may_lead(&self, device: &DeviceId) -> Result<(), Refusal>;
}

/// Attempts at once, at most: what's more has to wait, so that floods of them take neither
/// memory nor time.
const MAX_ATTEMPTS: usize = 64;

/// The same for one address (see [`group`]), so it can't keep everyone else out.
const MAX_ATTEMPTS_EACH: usize = 8;

/// This part of the room is kept for viewers that have shown to be where their knocks claim
/// to come from.
const RESERVED: usize = 2;

pub struct Gate {
    /// Empty if there is none.
    password: String,
    /// The password for watching only, without codes: empty if there is none.
    watch_password: String,
    tokens: Tokens,
    guesses: GuessLimit,
    attempts: HashMap<Attempt, Pending>,
    codes: Option<Arc<dyn Codes>>,
    /// Wrong codes from each address: see [`MAX_CODE_GUESSES`].
    code_guesses: GuessLimit,
    /// Wrong codes from all addresses: see [`MAX_WRONG_CODES`].
    wrong_codes: GuessLimit,
    /// Without them, all devices may join, and be admin.
    roles: Option<Arc<dyn Roles>>,
}

/// An attempt to join.
struct Pending {
    since: Instant,
    /// The address it came from, as [`group`] counts it.
    group: IpAddr,
    stage: Stage,
}

enum Stage {
    Offered(Box<Exchange>),
    /// The password was right; waiting for a one-time code.
    Coding(Box<Coding>),
    /// Decided: the viewer gets the same verdict again if it asks again.
    Accepted(Verdict),
    Refused(Verdict),
}

/// A session that awaits a one-time code.
struct Coding {
    sharer: Sharer,
    check: CodeCheck,
    /// What the viewer was told last, which it gets again if it asks again.
    last: Verdict,
}

impl Stage {
    /// How long the attempt may take in this stage.
    const fn timeout(&self) -> Duration {
        match self {
            Self::Coding(_) => CODE_TIMEOUT,
            _ => ATTEMPT_TIMEOUT,
        }
    }
}

/// What to do about a datagram.
pub struct Reply {
    /// Send this back.
    pub datagram: Vec<u8>,
    /// And what became of the attempt with it, if it's news: once in, a viewer is in.
    pub outcome: Option<Result<Sharer, Refusal>>,
}

impl Reply {
    fn new(datagram: &impl bytemuck::NoUninit) -> Self {
        Self {
            datagram: bytemuck::bytes_of(datagram).to_vec(),
            outcome: None,
        }
    }
}

impl Gate {
    /// For a sharer with this password (none if it's empty).
    pub fn new(password: &str) -> Self {
        Self {
            password: password.to_owned(),
            watch_password: String::new(),
            tokens: Tokens::default(),
            guesses: GuessLimit::default(),
            attempts: HashMap::new(),
            codes: None,
            code_guesses: GuessLimit::with(MAX_CODE_GUESSES, GUESS_REFILL),
            wrong_codes: GuessLimit::with(MAX_WRONG_CODES, WRONG_CODE_REFILL),
            roles: None,
        }
    }

    /// Lets in only the devices that `roles` lets in, as what it lets them be.
    pub fn with_roles(self, roles: Arc<dyn Roles>) -> Self {
        Self {
            roles: Some(roles),
            ..self
        }
    }

    /// Asks viewers for codes as well, when `codes` wants them (which takes a password).
    pub fn with_codes(self, codes: Arc<dyn Codes>) -> Self {
        assert!(self.has_password(), "one-time codes come after a password");
        Self {
            codes: Some(codes),
            ..self
        }
    }

    /// Lets viewers with `password` watch (but never be admin). It takes a password for
    /// everything else, and a different one.
    pub fn with_watch_password(self, password: &str) -> Self {
        assert!(
            self.has_password(),
            "watching takes a password where all else does"
        );
        assert!(
            password != self.password,
            "the password for watching is another"
        );
        Self {
            watch_password: password.to_owned(),
            ..self
        }
    }

    pub const fn has_password(&self) -> bool {
        !self.password.is_empty()
    }

    /// Takes a datagram that came from `from` at `now`. Nothing is to be done about those
    /// that aren't part of a handshake.
    pub fn receive(&mut self, datagram: &[u8], from: SocketAddr, now: Instant) -> Option<Reply> {
        let prefix = Prefix::read(datagram)?;
        if prefix.version != VERSION {
            let reply = Prefix::new(OTHER_VERSION, prefix.attempt);
            return (prefix.kind == KNOCK).then(|| Reply::new(&reply));
        }
        (self.attempts).retain(|_, attempt| now - attempt.since < attempt.stage.timeout());
        match prefix.kind {
            KNOCK => self.knock(&read(datagram)?, from, now),
            ANSWER => self.answer(&read(datagram)?, from, now),
            CODE => self.code(&read(datagram)?, from, now),
            _ => None,
        }
    }

    fn knock(&mut self, knock: &Knock, from: SocketAddr, now: Instant) -> Option<Reply> {
        let attempt = knock.prefix.attempt;
        let token = self.tokens.make(from, &attempt, now);
        if !self.attempts.contains_key(&attempt) {
            let is_there = (self.tokens).check(&knock.token, from, &attempt, now);
            if !self.has_room(group(from.ip()), is_there) {
                let retry = Retry {
                    prefix: Prefix::new(RETRY, attempt),
                    token,
                };
                return (!is_there).then(|| Reply::new(&retry));
            }
            let watch = knock.watch != 0 && !self.watch_password.is_empty();
            let password = if watch {
                &self.watch_password
            } else {
                &self.password
            };
            // Guests are never admin.
            let admin = knock.admin != 0 && !watch;
            let exchange = Box::new(Exchange::new(password, attempt, watch, admin));
            let pending = Pending {
                since: now,
                group: group(from.ip()),
                stage: Stage::Offered(exchange),
            };
            self.attempts.insert(attempt, pending);
        }
        match &self.attempts[&attempt].stage {
            Stage::Offered(exchange) => Some(Reply::new(&exchange.offer(token))),
            // Knocks that come late: it's decided.
            Stage::Coding(_) | Stage::Accepted(_) | Stage::Refused(_) => None,
        }
    }

    /// Whether there's room for another attempt from `from`.
    fn has_room(&self, from: IpAddr, is_there: bool) -> bool {
        // Those let in know the password, and are done.
        let taking = |pending: &&Pending| !matches!(pending.stage, Stage::Accepted(_));
        let all = self.attempts.values().filter(taking);
        let (total, same) = all.fold((0, 0), |(total, same), pending| {
            (total + 1, same + usize::from(pending.group == from))
        });
        let part = if is_there { 1 } else { RESERVED };
        total < MAX_ATTEMPTS / part && same < MAX_ATTEMPTS_EACH / part
    }

    fn answer(&mut self, answer: &Answer, from: SocketAddr, now: Instant) -> Option<Reply> {
        let attempt = answer.prefix.attempt;
        // Otherwise anyone could spend someone else's guesses.
        if !(self.tokens).check(&answer.token, from, &attempt, now) {
            return None;
        }
        let mut pending = self.attempts.remove(&attempt)?;
        let (stage, outcome) = match pending.stage {
            Stage::Offered(exchange) => {
                let admin = exchange.is_for_admin();
                let admitted = self.check(*exchange, answer, from, now).and_then(|right| {
                    self.admit(&right.1.device, admin)?;
                    Ok(right)
                });
                match admitted {
                    // Admins give a code next.
                    Ok((_, sharer, check)) if admin => {
                        pending.since = now;
                        let last = check.wanted;
                        let coding = Coding {
                            sharer: *sharer,
                            check: *check,
                            last,
                        };
                        (Stage::Coding(Box::new(coding)), None)
                    }
                    Ok((verdict, sharer, _)) => (Stage::Accepted(verdict), Some(Ok(*sharer))),
                    Err(refusal) => {
                        let verdict = refusal.verdict(attempt);
                        (Stage::Refused(verdict), Some(Err(refusal)))
                    }
                }
            }
            decided => (decided, None),
        };
        let reply = match &stage {
            Stage::Accepted(verdict) | Stage::Refused(verdict) => Reply {
                outcome,
                ..Reply::new(verdict)
            },
            Stage::Coding(coding) => Reply::new(&coding.last),
            Stage::Offered(_) => unreachable!(),
        };
        pending.stage = stage;
        self.attempts.insert(attempt, pending);
        Some(reply)
    }

    /// Takes a one-time code. Whoever sends it knows the keys of the exchange, so needs
    /// no token.
    fn code(&mut self, code: &Code, from: SocketAddr, now: Instant) -> Option<Reply> {
        let attempt = code.prefix.attempt;
        let mut pending = self.attempts.remove(&attempt)?;
        let (stage, outcome) = match pending.stage {
            Stage::Coding(mut coding) => match coding.check.open(code) {
                // Said again, or not by the viewer: it gets the same reply again.
                None => (Stage::Coding(coding), None),
                Some(entry) => match self.check_entry(entry, &coding.check, from, now) {
                    // Someone else may have become admin meanwhile.
                    Ok(()) => match self.admit(&coding.sharer.device, true) {
                        Ok(()) => {
                            let Coding {
                                mut sharer, check, ..
                            } = *coding;
                            sharer.admin = true;
                            (Stage::Accepted(check.accepted), Some(Ok(sharer)))
                        }
                        Err(refusal) => {
                            let verdict = refusal.verdict(attempt);
                            (Stage::Refused(verdict), Some(Err(refusal)))
                        }
                    },
                    // A forgotten login: it costs nothing, and a code will do.
                    Err(None) => {
                        coding.last = coding.check.again;
                        (Stage::Coding(coding), None)
                    }
                    Err(Some(refusal)) => {
                        refused(refusal, coding, attempt, &mut pending.since, now)
                    }
                },
            },
            decided => (decided, None),
        };
        let reply = match &stage {
            Stage::Accepted(verdict) | Stage::Refused(verdict) => Reply::new(verdict),
            Stage::Coding(coding) => Reply::new(&coding.last),
            Stage::Offered(_) => return None,
        };
        pending.stage = stage;
        self.attempts.insert(attempt, pending);
        Some(Reply { outcome, ..reply })
    }

    /// Goes by what a viewer gave for a code: `Err(None)` if it was a login that's
    /// forgotten, and a code is wanted after all.
    fn check_entry(
        &mut self,
        entry: Entry,
        check: &CodeCheck,
        from: SocketAddr,
        now: Instant,
    ) -> Result<(), Option<Refusal>> {
        let codes = self.codes.clone();
        // Codes stop being wanted when control is turned off: then nothing is right.
        let codes = codes.as_deref().filter(|codes| codes.wanted());
        match entry {
            Entry::Digits(digits) => {
                self.check_code(&digits, from, now).map_err(Some)?;
                if let Some(codes) = codes {
                    codes.remember(&check.remember);
                }
                Ok(())
            }
            Entry::Remembered(secret) => match codes.is_some_and(|c| c.remembered(&secret)) {
                true => Ok(()),
                false => Err(None),
            },
        }
    }

    /// Checks a one-time code, which counts as a guess if it's wrong: one of the viewer's
    /// address's codes, and one of all wrong codes.
    fn check_code(
        &mut self,
        digits: &[u8; CODE_DIGITS],
        from: SocketAddr,
        now: Instant,
    ) -> Result<(), Refusal> {
        let ip = from.ip();
        // All wrong codes count as one address's.
        let all = IpAddr::from([0, 0, 0, 0]);
        let locked = |retry| Refusal::CodesLockedOut { retry };
        let left = (self.code_guesses.take(ip, now)).map_err(locked)?;
        if let Err(retry) = self.wrong_codes.take(all, now) {
            self.code_guesses.refund(ip, now);
            return Err(Refusal::TooManyCodes { retry });
        }
        // Codes stop being wanted when control is turned off: then none is right.
        let codes = self.codes.as_ref().filter(|codes| codes.wanted());
        if codes.is_some_and(|codes| codes.check(digits)) {
            self.code_guesses.refund(ip, now);
            self.wrong_codes.refund(all, now);
            return Ok(());
        }
        Err(Refusal::WrongCode { left })
    }

    /// Whether a viewer that proved knowing the password may join with its device, as admin
    /// if `admin`.
    fn admit(&self, device: &DeviceId, admin: bool) -> Result<(), Refusal> {
        let roles = self.roles.as_deref();
        if roles.is_some_and(|roles| roles.is_banned(device)) {
            return Err(Refusal::Banned);
        }
        if admin {
            if !self.codes.as_ref().is_some_and(|codes| codes.wanted()) {
                return Err(Refusal::NoControl);
            }
            if let Some(roles) = roles {
                roles.may_lead(device)?;
            }
        }
        Ok(())
    }

    /// Checks a viewer's answer, which counts as a guess if it's wrong.
    fn check(
        &mut self,
        exchange: Exchange,
        answer: &Answer,
        from: SocketAddr,
        now: Instant,
    ) -> Result<(Verdict, Box<Sharer>, Box<CodeCheck>), Refusal> {
        let ip = from.ip();
        // Without a password there's nothing to guess.
        let left = match self.has_password() {
            true => (self.guesses.take(ip, now)).map_err(|retry| Refusal::LockedOut { retry })?,
            false => 0,
        };
        match exchange.check(answer) {
            Checked::WrongPassword if self.has_password() => Err(Refusal::WrongPassword { left }),
            Checked::WrongPassword => Err(Refusal::Failed),
            checked => {
                if self.has_password() {
                    self.guesses.refund(ip, now);
                }
                match checked {
                    Checked::Right(verdict, sharer, check) => Ok((verdict, sharer, check)),
                    _ => Err(Refusal::Failed),
                }
            }
        }
    }
}

/// A refused code: the end of the attempt if the viewer is locked out, else it may try
/// again.
fn refused(
    refusal: Refusal,
    mut coding: Box<Coding>,
    attempt: Attempt,
    since: &mut Instant,
    now: Instant,
) -> (Stage, Option<Result<Sharer, Refusal>>) {
    match refusal {
        Refusal::LockedOut { .. }
        | Refusal::CodesLockedOut { .. }
        | Refusal::TooManyCodes { .. } => {
            (Stage::Refused(refusal.verdict(attempt)), Some(Err(refusal)))
        }
        refusal => {
            *since = now;
            coding.last = refusal.verdict(attempt);
            (Stage::Coding(coding), Some(Err(refusal)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::{GUESS_REFILL, MAX_GUESSES},
        device::DeviceKey,
        handshake::{Join, Step},
    };
    use std::sync::Mutex;

    const SHARER: &str = "203.0.113.5:54287";

    fn sharer() -> SocketAddr {
        SHARER.parse().unwrap()
    }

    /// A viewer's address, of those that end in `i`.
    fn viewer(i: u8) -> SocketAddr {
        ([198, 51, 100, i], 4000).into()
    }

    /// The step the viewer takes for the sharer's reply.
    fn step(join: &mut Join, reply: Option<Reply>) -> Step {
        let reply = reply.expect("a reply");
        join.receive(&reply.datagram, sharer()).unwrap()
    }

    fn knock(gate: &mut Gate, join: &Join, from: SocketAddr, now: Instant) -> Option<Reply> {
        gate.receive(&join.knock(sharer()), from, now)
    }

    /// Knocks and answers with `password`; returns what became of it.
    fn attempt(
        gate: &mut Gate,
        password: &str,
        from: SocketAddr,
        now: Instant,
    ) -> Result<Sharer, Refusal> {
        let mut join = Join::new(password);
        let offer = knock(gate, &join, from, now);
        assert!(matches!(step(&mut join, offer), Step::Offered(_)));
        let reply = gate.receive(&join.answer().unwrap(), from, now).unwrap();
        reply.outcome.unwrap()
    }

    /// Codes for tests: "123456" is right, while they're wanted.
    struct Fixed(
        std::sync::atomic::AtomicBool,
        std::sync::Mutex<Vec<[u8; REMEMBER_LEN]>>,
    );

    impl Codes for Fixed {
        fn wanted(&self) -> bool {
            self.0.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn check(&self, digits: &[u8; CODE_DIGITS]) -> bool {
            digits == b"123456"
        }

        fn remember(&self, secret: &[u8; REMEMBER_LEN]) {
            self.1.lock().unwrap().push(*secret);
        }

        fn remembered(&self, secret: &[u8; REMEMBER_LEN]) -> bool {
            self.1.lock().unwrap().contains(secret)
        }
    }

    fn with_codes(wanted: bool) -> (Gate, Arc<Fixed>) {
        let codes = Arc::new(Fixed(wanted.into(), Default::default()));
        (Gate::new("right").with_codes(codes.clone()), codes)
    }

    /// To join as admin.
    fn admin(password: &str) -> Join {
        Join::new(password).admin(true)
    }

    /// Knocks and answers with `password` until the sharer wants a code.
    fn to_code(gate: &mut Gate, join: &mut Join, from: SocketAddr, now: Instant) {
        let offer = knock(gate, join, from, now);
        assert!(matches!(step(join, offer), Step::Offered(_)));
        let reply = gate.receive(&join.answer().unwrap(), from, now);
        assert!(matches!(step(join, reply), Step::CodeWanted { left: None }));
    }

    #[test]
    fn a_login_a_code_let_in_stands_in_for_codes() {
        let ((mut gate, codes), now) = (with_codes(true), Instant::now());
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(1), now);
        let reply = gate.receive(&join.code("123456").unwrap(), viewer(1), now);
        let Step::Joined(first) = step(&mut join, reply) else {
            panic!("not joined");
        };
        let secret = first.remember.expect("a login to remember");
        assert_eq!(*codes.1.lock().unwrap(), [secret]);
        // Next time it's given instead of a code, and lets the viewer control the sharer.
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(1), now);
        let reply = gate.receive(
            &join.enter(Entry::Remembered(secret)).unwrap(),
            viewer(1),
            now,
        );
        let Some(Ok(sharer)) = &reply.as_ref().unwrap().outcome else {
            panic!("not let in");
        };
        assert!(sharer.admin);
        let Step::Joined(again) = step(&mut join, reply) else {
            panic!("not joined");
        };
        assert!(again.admin);
        // It's not new: what the viewer remembers stays the same, and expires as it was.
        assert!(again.remember.is_none());
    }

    #[test]
    fn a_forgotten_login_costs_nothing_and_a_code_will_do() {
        let ((mut gate, _), now) = (with_codes(true), Instant::now());
        for _ in 0..2 * MAX_GUESSES {
            let mut join = admin("right");
            to_code(&mut gate, &mut join, viewer(1), now);
            let forgotten = join.enter(Entry::Remembered([7; REMEMBER_LEN])).unwrap();
            let reply = gate.receive(&forgotten, viewer(1), now);
            assert!(reply.as_ref().unwrap().outcome.is_none(), "no guess spent");
            assert!(matches!(
                step(&mut join, reply),
                Step::CodeWanted { left: None }
            ));
            let reply = gate.receive(&join.code("123456").unwrap(), viewer(1), now);
            assert!(matches!(step(&mut join, reply), Step::Joined(_)));
        }
    }

    #[test]
    fn logins_are_remembered_only_while_codes_are_wanted() {
        let ((mut gate, codes), now) = (with_codes(true), Instant::now());
        codes.remember(&[9; REMEMBER_LEN]);
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(1), now);
        codes.0.store(false, std::sync::atomic::Ordering::Relaxed);
        let reply = gate.receive(
            &join.enter(Entry::Remembered([9; REMEMBER_LEN])).unwrap(),
            viewer(1),
            now,
        );
        assert!(matches!(
            step(&mut join, reply),
            Step::CodeWanted { left: None }
        ));
    }

    #[test]
    fn the_password_for_guests_is_never_for_admins() {
        let ((gate, _), now) = (with_codes(true), Instant::now());
        let mut gate = gate.with_watch_password("friends");
        let mut join = Join::new("friends").watching(true);
        let offer = knock(&mut gate, &join, viewer(1), now);
        assert!(matches!(step(&mut join, offer), Step::Offered(_)));
        let reply = gate.receive(&join.answer().unwrap(), viewer(1), now);
        let Some(Ok(sharer)) = &reply.as_ref().unwrap().outcome else {
            panic!("not let in");
        };
        assert!(!sharer.admin);
        let Step::Joined(watcher) = step(&mut join, reply) else {
            panic!("not joined");
        };
        assert!(!watcher.admin && watcher.remember.is_none());
        // It doesn't ask to be admin with it.
        let mut join = Join::new("friends").watching(true).admin(true);
        let offer = knock(&mut gate, &join, viewer(1), now).unwrap();
        assert!(join.receive(&offer.datagram, self::sharer()).is_err());
        // The password for everything else isn't the one for watching, and wrong ones are
        // guesses.
        let mut join = Join::new("right").watching(true);
        let offer = knock(&mut gate, &join, viewer(1), now);
        step(&mut join, offer);
        let reply = gate
            .receive(&join.answer().unwrap(), viewer(1), now)
            .unwrap();
        let refusal = Refusal::WrongPassword {
            left: MAX_GUESSES - 1,
        };
        assert_eq!(reply.outcome.unwrap().err(), Some(refusal));
        // Nor is the one for watching any good for anything else.
        assert!(matches!(
            attempt(&mut gate, "friends", viewer(1), now),
            Err(Refusal::WrongPassword { .. })
        ));
        // With the other password, admins still need a code.
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(1), now);
    }

    #[test]
    fn watching_takes_a_password_for_it() {
        let ((mut gate, _), now) = (with_codes(true), Instant::now());
        let mut join = Join::new("right").watching(true);
        let offer = knock(&mut gate, &join, viewer(1), now).unwrap();
        let err = join.receive(&offer.datagram, sharer()).err().unwrap();
        assert!(err.to_string().contains("no password for guests"), "{err}");
        // A sharer with no password needs none, for watching or not.
        let mut gate = Gate::new("");
        let mut join = Join::new("").watching(true);
        let offer = knock(&mut gate, &join, viewer(1), now);
        assert!(matches!(step(&mut join, offer), Step::Offered(_)));
    }

    #[test]
    fn three_wrong_codes_lock_an_address_out() {
        let ((mut gate, _), now) = (with_codes(true), Instant::now());
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(1), now);
        for left in (0..MAX_CODE_GUESSES).rev() {
            let reply = gate.receive(&join.code("000000").unwrap(), viewer(1), now);
            assert_eq!(
                reply.unwrap().outcome.unwrap().err(),
                Some(Refusal::WrongCode { left })
            );
        }
        let reply = gate
            .receive(&join.code("123456").unwrap(), viewer(1), now)
            .unwrap();
        let refusal = Refusal::CodesLockedOut {
            retry: GUESS_REFILL,
        };
        assert_eq!(reply.outcome.unwrap().err(), Some(refusal));
        let err = join.receive(&reply.datagram, sharer()).err().unwrap();
        assert!(
            err.to_string()
                .contains("too many wrong codes: try again in 6 h"),
            "{err}"
        );
        // The address still has its password guesses; others have their codes.
        assert_eq!(gate.guesses.take(viewer(1).ip(), now), Ok(MAX_GUESSES - 1));
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(2), now);
        let reply = gate.receive(&join.code("123456").unwrap(), viewer(2), now);
        assert!(matches!(step(&mut join, reply), Step::Joined(_)));
        // One comes back after a while.
        let later = now + GUESS_REFILL;
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(1), later);
        let reply = gate.receive(&join.code("123456").unwrap(), viewer(1), later);
        assert!(matches!(step(&mut join, reply), Step::Joined(_)));
    }

    #[test]
    fn wrong_codes_are_limited_from_everywhere() {
        let ((mut gate, _), now) = (with_codes(true), Instant::now());
        // From many addresses, each with guesses left.
        for i in 0..MAX_WRONG_CODES {
            let mut join = admin("right");
            to_code(&mut gate, &mut join, viewer(i as u8), now);
            let reply = gate.receive(&join.code("000000").unwrap(), viewer(i as u8), now);
            assert!(matches!(
                reply.unwrap().outcome,
                Some(Err(Refusal::WrongCode { .. }))
            ));
        }
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(200), now);
        // Even the right code waits, so guessing can't go faster than this.
        let reply = gate
            .receive(&join.code("123456").unwrap(), viewer(200), now)
            .unwrap();
        let Some(Err(Refusal::TooManyCodes { retry })) = reply.outcome else {
            panic!("not refused: {:?}", reply.outcome.map(|o| o.map(|_| ())));
        };
        assert_eq!(retry, WRONG_CODE_REFILL);
        let err = join.receive(&reply.datagram, sharer()).err().unwrap();
        assert!(err.to_string().contains("too many wrong codes"), "{err}");
        // A remembered login isn't a guess, so it still does.
        let codes = gate.codes.clone().unwrap();
        codes.remember(&[5; REMEMBER_LEN]);
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(202), now);
        let reply = gate.receive(
            &join.enter(Entry::Remembered([5; REMEMBER_LEN])).unwrap(),
            viewer(202),
            now,
        );
        assert!(matches!(step(&mut join, reply), Step::Joined(_)));
        // One comes back in a while.
        let later = now + WRONG_CODE_REFILL;
        let mut join = admin("right");
        to_code(&mut gate, &mut join, viewer(201), later);
        let reply = gate.receive(&join.code("123456").unwrap(), viewer(201), later);
        assert!(matches!(step(&mut join, reply), Step::Joined(_)));
    }

    #[test]
    fn control_takes_a_code_after_the_password() {
        use crate::input::{Action, InputSender, Press, split_input};
        let ((mut gate, _), now) = (with_codes(true), Instant::now());
        let mut join = admin("right");
        let offer = knock(&mut gate, &join, viewer(1), now);
        assert!(matches!(step(&mut join, offer), Step::Offered(_)));
        let reply = gate
            .receive(&join.answer().unwrap(), viewer(1), now)
            .unwrap();
        assert!(reply.outcome.is_none());
        let reply = Some(reply);
        assert!(matches!(
            step(&mut join, reply),
            Step::CodeWanted { left: None }
        ));
        assert!(join.code("12345").is_err());
        // A wrong code is a guess, and the viewer may try again.
        let wrong = join.code("654321").unwrap();
        let reply = gate.receive(&wrong, viewer(1), now).unwrap();
        let refusal = Refusal::WrongCode {
            left: MAX_CODE_GUESSES - 1,
        };
        assert_eq!(
            reply.outcome.as_ref().unwrap().as_ref().err(),
            Some(&refusal)
        );
        let left = Some(MAX_CODE_GUESSES - 1);
        assert!(matches!(step(&mut join, Some(reply)), Step::CodeWanted { left: l } if l == left));
        // Said again, it gets the same reply, and costs nothing more.
        let again = gate.receive(&wrong, viewer(1), now).unwrap();
        assert!(again.outcome.is_none());
        // The right one lets it in, from wherever it comes: the sealed code proves who it is.
        let right = join.code("123456").unwrap();
        let reply = gate.receive(&right, viewer(2), now).unwrap();
        let verdict = reply.datagram.clone();
        let Some(Ok(mut sharer)) = reply.outcome else {
            panic!("not let in");
        };
        assert!(sharer.admin);
        let Step::Joined(viewer) = join.receive(&verdict, self::sharer()).unwrap() else {
            panic!("not joined");
        };
        assert!(viewer.admin);
        // And its input gets there.
        let mut input = InputSender::new(viewer.input);
        input.press(Press::Key(4), true, now);
        let mut datagram = input.datagram(now);
        let (session, sealed) = split_input(&mut datagram).unwrap();
        assert_eq!(session, sharer.session);
        let mut actions = Vec::new();
        sharer.input.receive(sealed, |action| actions.push(action));
        assert_eq!(actions, [Action::Press(Press::Key(4), true)]);
    }

    #[test]
    fn without_control_nobody_is_admin() {
        let ((mut gate, codes), now) = (with_codes(false), Instant::now());
        let joined = attempt(&mut gate, "right", viewer(1), now).unwrap();
        assert!(!joined.admin);
        let mut join = admin("right");
        let offer = knock(&mut gate, &join, viewer(1), now);
        step(&mut join, offer);
        let reply = gate.receive(&join.answer().unwrap(), viewer(1), now);
        assert_eq!(
            reply.unwrap().outcome.unwrap().err(),
            Some(Refusal::NoControl)
        );
        // Codes stop being right once control is turned off.
        codes.0.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut join = admin("right");
        let offer = knock(&mut gate, &join, viewer(1), now);
        step(&mut join, offer);
        let reply = gate.receive(&join.answer().unwrap(), viewer(1), now);
        assert!(matches!(step(&mut join, reply), Step::CodeWanted { .. }));
        codes.0.store(false, std::sync::atomic::Ordering::Relaxed);
        let reply = gate
            .receive(&join.code("123456").unwrap(), viewer(1), now)
            .unwrap();
        assert!(matches!(
            reply.outcome,
            Some(Err(Refusal::WrongCode { .. }))
        ));
        // A wrong password gets no further than before.
        let refused = attempt(&mut gate, "wrong", viewer(1), now).err();
        assert!(matches!(refused, Some(Refusal::WrongPassword { .. })));
    }

    #[test]
    fn guesses_are_limited_per_address() {
        let (mut gate, now) = (Gate::new("right"), Instant::now());
        let later = |secs| now + Duration::from_secs(secs);
        for left in (0..MAX_GUESSES).rev() {
            let refusal = Refusal::WrongPassword { left };
            let at = later(20 * u64::from(MAX_GUESSES - left));
            assert_eq!(
                attempt(&mut gate, "wrong", viewer(1), at).err(),
                Some(refusal)
            );
        }
        // Not even the right one gets in now...
        let locked = attempt(&mut gate, "right", viewer(1), later(300)).err();
        assert!(matches!(locked, Some(Refusal::LockedOut { .. })));
        // ...except from elsewhere, or when a guess came back.
        assert!(attempt(&mut gate, "right", viewer(2), later(300)).is_ok());
        let back = later(400) + GUESS_REFILL;
        assert!(attempt(&mut gate, "right", viewer(1), back).is_ok());
        // Right ones cost nothing.
        for i in 0..20 {
            let at = back + Duration::from_secs(i);
            assert!(attempt(&mut gate, "right", viewer(1), at).is_ok());
        }
    }

    #[test]
    fn a_datagram_that_comes_again_gets_the_same_reply() {
        let (mut gate, now) = (Gate::new("right"), Instant::now());
        for (password, left) in [("right", 8), ("wrong", 7)] {
            let mut join = Join::new(password);
            let offers: Vec<_> = (0..3)
                .map(|_| knock(&mut gate, &join, viewer(1), now).unwrap().datagram)
                .collect();
            assert!(offers.iter().all(|offer| *offer == offers[0]));
            join.receive(&offers[0], sharer()).unwrap();
            let answer = join.answer().unwrap();
            let verdicts: Vec<_> = (0..20)
                .map(|_| gate.receive(&answer, viewer(1), now).unwrap())
                .collect();
            assert!(verdicts.iter().all(|v| v.datagram == verdicts[0].datagram));
            // It counts once.
            let outcomes = verdicts.iter().filter(|v| v.outcome.is_some()).count();
            assert_eq!(outcomes, 1);
            let taken = gate.guesses.take(viewer(1).ip(), now).unwrap();
            assert_eq!(taken, left - 1);
            gate.guesses.refund(viewer(1).ip(), now);
            // So does a late knock.
            assert!(knock(&mut gate, &join, viewer(1), now).is_none());
        }
    }

    #[test]
    fn one_answer_per_offer() {
        let (mut gate, now) = (Gate::new("right"), Instant::now());
        let mut join = Join::new("wrong");
        let offer = knock(&mut gate, &join, viewer(1), now).unwrap();
        join.receive(&offer.datagram, sharer()).unwrap();
        let wrong = join.answer().unwrap();
        // The same offer, answered with another guess.
        let mut again = Join::new("right");
        let mut other = wrong;
        let prefix = size_of::<Prefix>() + size_of::<crate::token::Token>();
        again.receive(&offer.datagram, sharer()).unwrap();
        other[prefix..].fill(7);
        assert!(
            gate.receive(&wrong, viewer(1), now)
                .unwrap()
                .outcome
                .is_some()
        );
        assert!(
            gate.receive(&other, viewer(1), now)
                .unwrap()
                .outcome
                .is_none()
        );
    }

    #[test]
    fn answers_must_come_from_where_the_offer_went() {
        let (mut gate, now) = (Gate::new("right"), Instant::now());
        let mut join = Join::new("right");
        let offer = knock(&mut gate, &join, viewer(1), now).unwrap();
        // Someone else's offer for the same attempt: it isn't theirs to answer, but it's the
        // same one otherwise.
        let elsewhere = knock(&mut gate, &join, viewer(2), now).unwrap();
        assert_ne!(offer.datagram, elsewhere.datagram);
        join.receive(&offer.datagram, sharer()).unwrap();
        let answer = join.answer().unwrap();
        assert!(gate.receive(&answer, viewer(2), now).is_none());
        let mut blind = answer;
        blind[size_of::<Prefix>()] ^= 1;
        assert!(gate.receive(&blind, viewer(1), now).is_none());
        // Nobody spent a guess with that, nor the offer.
        assert!(gate.guesses.take(viewer(2).ip(), now).unwrap() == MAX_GUESSES - 1);
        let reply = gate.receive(&answer, viewer(1), now).unwrap();
        assert!(matches!(reply.outcome, Some(Ok(_))));
    }

    #[test]
    fn floods_leave_room_for_those_that_are_there() {
        let (mut gate, now) = (Gate::new("right"), Instant::now());
        // Knocks in others' names: all get an offer, until the room for those is gone.
        for i in 0..200 {
            let from = viewer(i / 2);
            let reply = knock(&mut gate, &Join::new(""), from, now).unwrap();
            let kind = reply.datagram[5];
            let expected = if usize::from(i) < MAX_ATTEMPTS / RESERVED {
                crate::handshake::OFFER
            } else {
                RETRY
            };
            assert_eq!(kind, expected, "{i}");
        }
        assert_eq!(gate.attempts.len(), MAX_ATTEMPTS / RESERVED);
        // A viewer that gets to see the replies gets in all the same.
        let mut join = Join::new("right");
        let reply = knock(&mut gate, &join, viewer(250), now);
        assert!(matches!(step(&mut join, reply), Step::KnockAgain(addr) if addr == sharer()));
        let reply = knock(&mut gate, &join, viewer(250), now);
        assert!(matches!(step(&mut join, reply), Step::Offered(_)));
        let reply = gate.receive(&join.answer().unwrap(), viewer(250), now);
        assert!(matches!(step(&mut join, reply), Step::Joined(_)));
        // A token from someone else is worth nothing.
        let mut thief = Join::new("");
        let reply = knock(&mut gate, &thief, viewer(251), now);
        step(&mut thief, reply);
        let reply = knock(&mut gate, &thief, viewer(252), now).unwrap();
        assert_eq!(reply.datagram[5], RETRY);
        // Time makes room.
        let later = now + ATTEMPT_TIMEOUT;
        let reply = knock(&mut gate, &Join::new(""), viewer(1), later).unwrap();
        assert_eq!(reply.datagram[5], crate::handshake::OFFER);
        assert_eq!(gate.attempts.len(), 1);
    }

    #[test]
    fn one_address_cannot_take_every_place() {
        let (mut gate, now) = (Gate::new("right"), Instant::now());
        // Even one that really is there.
        let mut kinds = Vec::new();
        for _ in 0..2 * MAX_ATTEMPTS_EACH {
            let mut join = Join::new("");
            let reply = knock(&mut gate, &join, viewer(1), now);
            let reply = match reply.map(|r| r.datagram) {
                Some(datagram) if datagram[5] == RETRY => {
                    join.receive(&datagram, sharer()).unwrap();
                    knock(&mut gate, &join, viewer(1), now).map(|r| r.datagram)
                }
                reply => reply,
            };
            kinds.push(reply.map(|datagram| datagram[5]));
        }
        let offers = kinds.iter().filter(|kind| kind.is_some()).count();
        assert_eq!(offers, MAX_ATTEMPTS_EACH);
        assert!(kinds[MAX_ATTEMPTS_EACH..].iter().all(Option::is_none));
        assert!(attempt(&mut gate, "right", viewer(2), now).is_ok());
        // Those turned away still take up room, those let in don't.
        let (mut gate, now) = (Gate::new("right"), Instant::now());
        for _ in 0..3 * MAX_ATTEMPTS_EACH {
            assert!(attempt(&mut gate, "right", viewer(1), now).is_ok());
        }
        for _ in 0..MAX_ATTEMPTS_EACH / RESERVED {
            assert!(attempt(&mut gate, "wrong", viewer(1), now).is_err());
        }
        let reply = knock(&mut gate, &Join::new(""), viewer(1), now).unwrap();
        assert_eq!(reply.datagram[5], RETRY);
    }

    #[test]
    fn nonsense_gets_no_reply() {
        let (mut gate, now) = (Gate::new(""), Instant::now());
        let join = Join::new("");
        let good = join.knock(sharer());
        let mut junk: Vec<Vec<u8>> = vec![Vec::new(), b"rmds".to_vec(), vec![0; 64]];
        junk.push(good[..good.len() - 1].to_vec());
        junk.push([&good[..], &[0]].concat());
        // What a sharer sends, sent to one: in another version too, or two of them would
        // keep telling each other that they don't understand.
        for kind in (0..=255).filter(|kind| *kind != KNOCK) {
            for version in [VERSION, VERSION + 1] {
                let mut datagram = good.to_vec();
                (datagram[4], datagram[5]) = (version, kind);
                junk.push(datagram);
            }
        }
        for datagram in junk {
            let reply = gate.receive(&datagram, viewer(1), now);
            assert!(reply.is_none(), "{datagram:?}");
        }
        assert!(gate.attempts.is_empty());
    }

    /// The handshake works out however many datagrams get lost, doubled or overtaken.
    #[test]
    fn bad_networks_are_no_matter() {
        for seed in 0..50u64 {
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut chance = |percent: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 33) % 100 < percent
            };
            let (mut gate, start) = (Gate::new("pw"), Instant::now());
            let mut join = Join::new("pw");
            let mut answer: Option<Vec<u8>> = None;
            let (mut admitted, mut joined) = (0, None);
            // What's on its way, each way.
            let (mut to_sharer, mut to_viewer): (Vec<Vec<u8>>, Vec<Vec<u8>>) = Default::default();
            for round in 0..80 {
                let now = start + round * Duration::from_millis(100);
                let say = match &answer {
                    Some(answer) => answer.clone(),
                    None => join.knock(sharer()).to_vec(),
                };
                for _ in 0..1 + usize::from(chance(30)) {
                    to_sharer.push(say.clone());
                }
                if chance(30) {
                    to_sharer.reverse();
                }
                for datagram in to_sharer.drain(..) {
                    if chance(40) {
                        continue;
                    }
                    let Some(reply) = gate.receive(&datagram, viewer(1), now) else {
                        continue;
                    };
                    admitted += usize::from(matches!(reply.outcome, Some(Ok(_))));
                    for _ in 0..1 + usize::from(chance(30)) {
                        to_viewer.push(reply.datagram.clone());
                    }
                }
                if chance(30) {
                    to_viewer.reverse();
                }
                for datagram in to_viewer.drain(..) {
                    if chance(40) || joined.is_some() {
                        continue;
                    }
                    match join.receive(&datagram, sharer()).unwrap() {
                        Step::Offered(_) => answer = Some(join.answer().unwrap().to_vec()),
                        Step::Joined(viewer) => joined = Some(viewer),
                        _ => {}
                    }
                }
            }
            assert!(joined.is_some(), "seed {seed}");
            assert_eq!(admitted, 1, "seed {seed}");
        }
    }

    /// Roles for tests: devices that may be admin, devices turned away, and the admin.
    #[derive(Default)]
    struct Lists {
        admins: Mutex<Vec<DeviceId>>,
        banned: Mutex<Vec<DeviceId>>,
        admin: Mutex<Option<DeviceId>>,
    }

    impl Roles for Lists {
        fn is_banned(&self, device: &DeviceId) -> bool {
            self.banned.lock().unwrap().contains(device)
        }

        fn may_lead(&self, device: &DeviceId) -> Result<(), Refusal> {
            if !self.admins.lock().unwrap().contains(device) {
                return Err(Refusal::NotAdmin);
            }
            match *self.admin.lock().unwrap() {
                Some(admin) if admin != *device => Err(Refusal::AdminTaken),
                _ => Ok(()),
            }
        }
    }

    fn with_roles() -> (Gate, Arc<Lists>) {
        let lists = Arc::new(Lists::default());
        let (gate, _) = with_codes(true);
        (gate.with_roles(lists.clone()), lists)
    }

    /// Knocks and answers; returns the sharer's reply.
    fn answered(gate: &mut Gate, join: &mut Join, from: SocketAddr, now: Instant) -> Reply {
        let offer = knock(gate, join, from, now);
        assert!(matches!(step(join, offer), Step::Offered(_)));
        gate.receive(&join.answer().unwrap(), from, now).unwrap()
    }

    /// The same device again (a key is kept by its seed).
    fn again(key: &DeviceKey) -> DeviceKey {
        DeviceKey::from_seed(key.seed())
    }

    #[test]
    fn viewers_watch_without_a_code() {
        let ((mut gate, _), now) = (with_codes(true), Instant::now());
        let mut join = Join::new("right");
        let reply = answered(&mut gate, &mut join, viewer(1), now);
        let Some(Ok(sharer)) = &reply.outcome else {
            panic!("not let in");
        };
        assert!(!sharer.admin);
        let Step::Joined(watcher) = step(&mut join, Some(reply)) else {
            panic!("not joined");
        };
        assert!(!watcher.admin && watcher.remember.is_none());
    }

    #[test]
    fn devices_prove_which_they_are() {
        let (mut gate, now) = (Gate::new("right"), Instant::now());
        let key = DeviceKey::new();
        let mut join = Join::new("right").device(again(&key));
        let reply = answered(&mut gate, &mut join, viewer(1), now);
        let Some(Ok(sharer)) = reply.outcome else {
            panic!("not let in");
        };
        assert_eq!(sharer.device, key.id());
        // A proof that changed on the way doesn't do; the password was right, so it costs
        // no guess.
        let mut join = Join::new("right");
        let offer = knock(&mut gate, &join, viewer(1), now);
        step(&mut join, offer);
        let mut answer = join.answer().unwrap();
        *answer.last_mut().unwrap() ^= 1;
        let reply = gate.receive(&answer, viewer(1), now).unwrap();
        assert_eq!(reply.outcome.unwrap().err(), Some(Refusal::Failed));
        assert_eq!(gate.guesses.take(viewer(1).ip(), now), Ok(MAX_GUESSES - 1));
    }

    #[test]
    fn devices_turned_away_stay_out() {
        let ((mut gate, lists), now) = (with_roles(), Instant::now());
        let key = DeviceKey::new();
        lists.banned.lock().unwrap().push(key.id());
        let mut join = Join::new("right").device(again(&key));
        let reply = answered(&mut gate, &mut join, viewer(1), now);
        assert_eq!(reply.outcome.unwrap().err(), Some(Refusal::Banned));
        let err = join.receive(&reply.datagram, sharer()).err().unwrap();
        assert_eq!(err.downcast::<Refusal>().unwrap(), Refusal::Banned);
        // Nor as admin, even listed.
        lists.admins.lock().unwrap().push(key.id());
        let mut join = admin("right").device(again(&key));
        let reply = answered(&mut gate, &mut join, viewer(1), now);
        assert_eq!(reply.outcome.unwrap().err(), Some(Refusal::Banned));
        // Others get in.
        let mut join = Join::new("right");
        let reply = answered(&mut gate, &mut join, viewer(1), now);
        assert!(matches!(reply.outcome, Some(Ok(_))));
    }

    #[test]
    fn admins_need_a_device_on_the_list_and_nobody_else_admin() {
        let ((mut gate, lists), now) = (with_roles(), Instant::now());
        let (laptop, other) = (DeviceKey::new(), DeviceKey::new());
        lists.admins.lock().unwrap().push(laptop.id());
        // Another device is refused before a code is asked for (so it can't guess codes),
        // and may still watch.
        let mut join = admin("right").device(again(&other));
        let reply = answered(&mut gate, &mut join, viewer(1), now);
        assert_eq!(reply.outcome.unwrap().err(), Some(Refusal::NotAdmin));
        let err = join.receive(&reply.datagram, sharer()).err().unwrap();
        assert_eq!(err.downcast::<Refusal>().unwrap(), Refusal::NotAdmin);
        let mut join = Join::new("right").device(again(&other));
        let reply = answered(&mut gate, &mut join, viewer(1), now);
        assert!(matches!(reply.outcome, Some(Ok(_))));
        // The listed one gives a code, and is admin.
        let mut join = admin("right").device(again(&laptop));
        to_code(&mut gate, &mut join, viewer(2), now);
        let reply = gate.receive(&join.code("123456").unwrap(), viewer(2), now);
        let Some(Ok(sharer)) = &reply.as_ref().unwrap().outcome else {
            panic!("not let in");
        };
        assert!(sharer.admin && sharer.device == laptop.id());
        assert!(matches!(step(&mut join, reply), Step::Joined(_)));
        // While it's admin, another listed device is refused...
        lists.admins.lock().unwrap().push(other.id());
        *lists.admin.lock().unwrap() = Some(laptop.id());
        let mut join = admin("right").device(again(&other));
        let reply = answered(&mut gate, &mut join, viewer(1), now);
        assert_eq!(reply.outcome.unwrap().err(), Some(Refusal::AdminTaken));
        // ...but the same device may come again (its old session gives way).
        let mut join = admin("right").device(again(&laptop));
        to_code(&mut gate, &mut join, viewer(2), now);
        let reply = gate.receive(&join.code("123456").unwrap(), viewer(2), now);
        assert!(matches!(step(&mut join, reply), Step::Joined(_)));
        // One that becomes admin while another gives its code beats it.
        *lists.admin.lock().unwrap() = None;
        let mut join = admin("right").device(again(&other));
        to_code(&mut gate, &mut join, viewer(1), now);
        *lists.admin.lock().unwrap() = Some(laptop.id());
        let reply = gate
            .receive(&join.code("123456").unwrap(), viewer(1), now)
            .unwrap();
        assert_eq!(reply.outcome.unwrap().err(), Some(Refusal::AdminTaken));
        let err = join.receive(&reply.datagram, self::sharer()).err().unwrap();
        assert_eq!(err.downcast::<Refusal>().unwrap(), Refusal::AdminTaken);
    }
}
