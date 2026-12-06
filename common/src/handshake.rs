//! How a session starts: viewer and sharer agree on keys nobody else knows, proving to
//! each other that they know the password.
//!
//! That's SPAKE2, a password-authenticated key exchange: someone who records it learns
//! nothing to try passwords against, and someone who takes part in it (as either side)
//! gets to try a single one. The sharer limits how many (see [`crate::auth`]).
//!
//! 1. The viewer knocks.
//! 2. The sharer makes an offer: whether it has a password, and its half of the exchange.
//! 3. The viewer answers with its half, and proof that it came to the same keys. The
//!    viewer goes first, so whoever knocks can't check a guess without spending it.
//! 4. The sharer gives its verdict, with its own proof if it lets the viewer in.
//!
//! Without a password the exchange is the same with an empty one: what's sent can't be
//! read by someone who only listens, but nothing proves who is at the other end.
//!
//! Viewers join to watch, or as admin, which lets them control the sharer (see
//! [`crate::input`]) and hand that to others. One that asks to be admin needs more than the
//! password: its device must be one the sharer lets in as admin, and the sharer's verdict
//! says that the password was right, and that it wants a one-time code (from an
//! authenticator app). The viewer sends one, sealed with a key of the exchange, until the
//! sharer gives its final verdict. A wrong code counts as a wrong guess.
//!
//! Each viewer's answer also proves which device it is (see [`crate::device`]): its ID and
//! a signature of what's unique to the exchange, sealed with a key of it, so that only the
//! sharer learns the ID, and nobody can use the proof again.
//!
//! Datagrams get lost, and anyone can send some in someone else's name. So:
//! - The viewer says the same again until it gets a reply, and the sharer replies the same
//!   again to it.
//! - Everything carries the number of the viewer's attempt, which nobody else can know
//!   unless the datagrams come past them.
//! - The offer has a token in it (see [`crate::token`]), which the answer must have too: so
//!   whoever answers is at the address the answer comes from. When the sharer is short of
//!   room, it asks for the token already when the viewer knocks.
//! - No reply is larger than what it's for, so nobody can flood others by way of a sharer.

use crate::{
    crypt::{Key, Opener, SEAL_LEN, Sealer},
    device::{DeviceId, DeviceKey, ID_LEN, SIGNATURE_LEN},
    input::{Controller, INPUT_DATAGRAM_LEN, InputReceiver},
    proto::{MAX_DATAGRAM, REPORT_LEN, Report},
    token::Token,
    util::random,
};
use anyhow::{Context, Result, bail, ensure};
use bytemuck::{Pod, Zeroable};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::{net::SocketAddr, time::Duration};
use subtle::ConstantTimeEq;

/// Starts every datagram of the handshake.
pub(crate) const MAGIC: [u8; 4] = *b"rmds";

/// Version of the protocol; sharer and viewer must agree.
pub const VERSION: u8 = 11;

/// Size of one side's half of the key exchange.
const HALF_LEN: usize = 33;

/// Size of a proof of having the keys.
const PROOF_LEN: usize = 32;

/// A viewer's attempt to join, numbered at random.
pub type Attempt = [u8; 8];

// What a datagram of the handshake is.
pub(crate) const KNOCK: u8 = 0;
pub(crate) const RETRY: u8 = 1;
pub(crate) const OFFER: u8 = 2;
pub(crate) const ANSWER: u8 = 3;
pub(crate) const VERDICT: u8 = 4;
/// A knock was in another version than the sharer's, which the prefix says.
pub(crate) const OTHER_VERSION: u8 = 5;
pub(crate) const CODE: u8 = 6;

/// Starts every datagram of the handshake, in every version of the protocol: that's how
/// versions are told apart.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Prefix {
    magic: [u8; 4],
    pub version: u8,
    pub kind: u8,
    pub attempt: Attempt,
}

impl Prefix {
    pub const fn new(kind: u8, attempt: Attempt) -> Self {
        Self {
            magic: MAGIC,
            version: VERSION,
            kind,
            attempt,
        }
    }

    /// The prefix of a datagram of the handshake.
    pub fn read(datagram: &[u8]) -> Option<Self> {
        let prefix: Self = bytemuck::pod_read_unaligned(datagram.get(..size_of::<Self>())?);
        (prefix.magic == MAGIC).then_some(prefix)
    }
}

/// Reads a datagram that should be a `T`.
pub(crate) fn read<T: Pod>(datagram: &[u8]) -> Option<T> {
    bytemuck::try_pod_read_unaligned(datagram).ok()
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Knock {
    pub prefix: Prefix,
    /// Zeros, if the viewer has none.
    pub token: Token,
    /// 1 if the viewer has the password for watching (see [`Join::watching`]).
    pub watch: u8,
    /// 1 if it asks to join as admin (see [`Join::admin`]).
    pub admin: u8,
    /// Makes it as large as the offer.
    unused: [u8; size_of::<Offer>() - size_of::<(Prefix, Token)>() - 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Retry {
    pub prefix: Prefix,
    pub token: Token,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Offer {
    pub prefix: Prefix,
    pub token: Token,
    /// Whether the sharer has a password.
    pub password: u8,
    /// 1 if it's the password for watching, which lets viewers watch without a code, and
    /// never control the sharer.
    pub watch: u8,
    /// 1 if the viewer asked to join as admin, and may.
    pub admin: u8,
    pub half: [u8; HALF_LEN],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Answer {
    pub prefix: Prefix,
    pub token: Token,
    pub half: [u8; HALF_LEN],
    pub proof: [u8; PROOF_LEN],
    /// Which device the viewer is: its ID and signature, sealed (see [`device_proof`]).
    pub device: [u8; SEALED_DEVICE_LEN],
}

/// A device's proof, before it's sealed: its ID, then its signature.
const DEVICE_PROOF_LEN: usize = ID_LEN + SIGNATURE_LEN;

const SEALED_DEVICE_LEN: usize = DEVICE_PROOF_LEN + SEAL_LEN;

/// What a device signs to prove which it is, in an exchange that `challenge` is unique to.
fn device_proof(challenge: &[u8; PROOF_LEN]) -> Vec<u8> {
    [b"remdes device proof ".as_slice(), challenge].concat()
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Verdict {
    pub prefix: Prefix,
    code: u8,
    /// The sharer's proof, or what comes with the code.
    value: [u8; PROOF_LEN],
}

/// Digits in a one-time code.
pub const CODE_DIGITS: usize = 6;

/// Size of the secret of a login that a code let in, which the sharer remembers for
/// [`crate::gate::REMEMBERED_FOR`]: it stands in for a code until then.
pub const REMEMBER_LEN: usize = 32;

/// What a viewer gives when the sharer wants a one-time code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A code's digits.
    Digits([u8; CODE_DIGITS]),
    /// The secret of an earlier login that a code let in ([`Viewer::remember`]).
    Remembered([u8; REMEMBER_LEN]),
}

/// An [`Entry`] before it's sealed: what it is, then its bytes.
const ENTRY_LEN: usize = 1 + REMEMBER_LEN;

impl Entry {
    fn to_bytes(self) -> [u8; ENTRY_LEN] {
        let mut bytes = [0; ENTRY_LEN];
        match self {
            Self::Digits(digits) => bytes[1..=CODE_DIGITS].copy_from_slice(&digits),
            Self::Remembered(secret) => {
                bytes[0] = 1;
                bytes[1..].copy_from_slice(&secret);
            }
        }
        bytes
    }

    fn read(bytes: &[u8]) -> Option<Self> {
        let (&kind, rest) = bytes.split_first()?;
        let rest: &[u8; REMEMBER_LEN] = rest.try_into().ok()?;
        match kind {
            0 => Some(Self::Digits(rest[..CODE_DIGITS].try_into().ok()?)),
            1 => Some(Self::Remembered(*rest)),
            _ => None,
        }
    }
}

const SEALED_CODE_LEN: usize = ENTRY_LEN + SEAL_LEN;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Code {
    pub prefix: Prefix,
    /// The [`Entry`], sealed.
    pub sealed: [u8; SEALED_CODE_LEN],
}

// Nobody can have a sharer send someone more than they send it themselves.
const _: () = assert!(
    size_of::<Retry>() <= size_of::<Knock>()
        && size_of::<Offer>() <= size_of::<Knock>()
        && size_of::<Verdict>() <= size_of::<Answer>()
        && size_of::<Verdict>() <= size_of::<Code>()
);

const ACCEPTED: u8 = 0;
const WRONG_PASSWORD: u8 = 1;
const LOCKED_OUT: u8 = 2;
const FAILED: u8 = 3;
/// The password is right, and a one-time code is needed too.
const CODE_NEEDED: u8 = 4;
const WRONG_CODE: u8 = 5;
/// The login the viewer gave instead of a code is forgotten (or was never remembered): a
/// code will do. It costs no guess.
const CODE_AGAIN: u8 = 6;
/// Too many wrong codes from all addresses: see [`Refusal::TooManyCodes`].
const TOO_MANY_CODES: u8 = 7;
/// Too many wrong codes from the viewer's address: see [`Refusal::CodesLockedOut`].
const CODES_LOCKED_OUT: u8 = 8;
const NOT_ADMIN: u8 = 9;
const ADMIN_TAKEN: u8 = 10;
const BANNED: u8 = 11;
const NO_CONTROL: u8 = 12;

/// Why the sharer doesn't let a viewer in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The viewer's address may guess `left` more times.
    WrongPassword { left: u32 },
    /// Too many wrong passwords from the viewer's address; it may try again after
    /// `retry`.
    LockedOut { retry: Duration },
    /// The exchange went wrong, with no password to get wrong.
    Failed,
    /// The password was right, but not the one-time code. The viewer's address may guess
    /// `left` more times.
    WrongCode { left: u32 },
    /// Too many wrong codes from the viewer's address (see
    /// [`crate::gate::MAX_CODE_GUESSES`]); it may try again after `retry`.
    CodesLockedOut { retry: Duration },
    /// Too many wrong codes, from all addresses together (see
    /// [`crate::gate::MAX_WRONG_CODES`]): the next may be tried after `retry`.
    TooManyCodes { retry: Duration },
    /// The viewer asked to join as admin, but its device isn't one the sharer lets in as
    /// admin.
    NotAdmin,
    /// The viewer asked to join as admin, but another device is admin now: there's one at a
    /// time.
    AdminTaken,
    /// The sharer's admin turned the viewer's device away, for good.
    Banned,
    /// The viewer asked to join as admin, but the sharer lets nobody control it now.
    NoControl,
}

impl Refusal {
    /// The verdict that says so.
    pub(crate) fn verdict(self, attempt: Attempt) -> Verdict {
        let (code, number) = match self {
            Self::WrongPassword { left } => (WRONG_PASSWORD, u64::from(left)),
            Self::LockedOut { retry } => (LOCKED_OUT, retry.as_secs()),
            Self::Failed => (FAILED, 0),
            Self::WrongCode { left } => (WRONG_CODE, u64::from(left)),
            Self::TooManyCodes { retry } => (TOO_MANY_CODES, retry.as_secs()),
            Self::CodesLockedOut { retry } => (CODES_LOCKED_OUT, retry.as_secs()),
            Self::NotAdmin => (NOT_ADMIN, 0),
            Self::AdminTaken => (ADMIN_TAKEN, 0),
            Self::Banned => (BANNED, 0),
            Self::NoControl => (NO_CONTROL, 0),
        };
        let mut value = [0; PROOF_LEN];
        value[..8].copy_from_slice(&number.to_le_bytes());
        Verdict {
            prefix: Prefix::new(VERDICT, attempt),
            code,
            value,
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongPassword { left: 0 } => write!(
                f,
                "wrong password, and no more guesses: one comes back every {} hours",
                crate::auth::GUESS_REFILL.as_secs() / 3600
            ),
            Self::WrongPassword { left: 1 } => write!(f, "wrong password (1 more guess)"),
            Self::WrongPassword { left } => write!(f, "wrong password ({left} more guesses)"),
            Self::LockedOut { retry } => {
                let minutes = retry.as_secs().div_ceil(60);
                write!(
                    f,
                    "too many wrong passwords: try again in {} h {} min",
                    minutes / 60,
                    minutes % 60
                )
            }
            Self::CodesLockedOut { retry } => {
                let minutes = retry.as_secs().div_ceil(60);
                write!(
                    f,
                    "too many wrong codes: try again in {} h {} min",
                    minutes / 60,
                    minutes % 60
                )
            }
            Self::Failed => write!(
                f,
                "the handshake failed: something may have changed it on the way"
            ),
            Self::WrongCode { left: 0 } => write!(
                f,
                "wrong code, and no more guesses: one comes back every {} hours",
                crate::auth::GUESS_REFILL.as_secs() / 3600
            ),
            Self::WrongCode { left: 1 } => write!(f, "wrong code (1 more guess)"),
            Self::WrongCode { left } => write!(f, "wrong code ({left} more guesses)"),
            Self::TooManyCodes { retry } => {
                let minutes = retry.as_secs().div_ceil(60);
                write!(
                    f,
                    "too many wrong codes lately, from anywhere: the sharer takes the next in {} h {} min",
                    minutes / 60,
                    minutes % 60
                )
            }
            Self::NotAdmin => write!(
                f,
                "this device isn't one the sharer lets in as admin: join without \"Join as admin\" to watch"
            ),
            Self::AdminTaken => write!(
                f,
                "another device is the sharer's admin now (there's one at a time): join without \"Join as admin\" to watch"
            ),
            Self::Banned => write!(f, "the sharer's admin turned this device away"),
            Self::NoControl => write!(
                f,
                "the sharer lets nobody control it now, so nobody joins as admin: join without \"Join as admin\" to watch"
            ),
        }
    }
}

impl std::error::Error for Refusal {}

/// What both sides know after the exchange, if they know the same password.
struct Secrets {
    viewer_proof: [u8; PROOF_LEN],
    sharer_proof: [u8; PROOF_LEN],
    /// The sharer's proof that it took the one-time code.
    code_proof: [u8; PROOF_LEN],
    /// What stands in for a code next time, if a code let this login in.
    remember: [u8; REMEMBER_LEN],
    /// What the viewer's device signs, to prove which it is.
    device_challenge: [u8; PROOF_LEN],
    session: u64,
    from_sharer: Key,
    from_viewer: Key,
    /// Seals the one-time code.
    code: Key,
    /// Seals the viewer's input.
    input: Key,
    /// Seals the device's proof.
    device: Key,
}

impl Secrets {
    /// Derives everything from the exchange's outcome, bound to all that was said (but for
    /// the token, which depends on the address).
    fn derive(outcome: &[u8], offer: &Offer, half: &[u8; HALF_LEN]) -> Self {
        let said = Sha256::new()
            .chain_update(bytemuck::bytes_of(&offer.prefix))
            .chain_update([offer.password, offer.watch, offer.admin])
            .chain_update(offer.half)
            .chain_update(half);
        let keys = Hkdf::<Sha256>::new(Some(&said.finalize()), outcome);
        fn expand<const N: usize>(keys: &Hkdf<Sha256>, label: &str) -> [u8; N] {
            let mut bytes = [0; N];
            keys.expand_multi_info(&[b"remdes ", label.as_bytes()], &mut bytes)
                .expect("a valid length");
            bytes
        }
        Self {
            viewer_proof: expand(&keys, "viewer proof"),
            sharer_proof: expand(&keys, "sharer proof"),
            code_proof: expand(&keys, "code proof"),
            remember: expand(&keys, "remember"),
            device_challenge: expand(&keys, "device challenge"),
            session: u64::from_le_bytes(expand(&keys, "session")),
            from_sharer: expand(&keys, "from sharer"),
            from_viewer: expand(&keys, "from viewer"),
            code: expand(&keys, "code"),
            input: expand(&keys, "input"),
            device: expand(&keys, "device"),
        }
    }
}

/// The sharer's end of a session.
pub struct Sharer {
    /// Names the session in the viewer's reports.
    pub session: u64,
    /// For the stream.
    pub stream: Sealer,
    /// For the viewer's reports.
    pub reports: Opener,
    /// Whether the viewer joined as admin: its device is one the sharer lets in as admin,
    /// and it gave a one-time code.
    pub admin: bool,
    /// Which device it is.
    pub device: DeviceId,
    /// For the viewer's input, which counts while it may control the sharer.
    pub input: InputReceiver,
}

/// The viewer's end of a session.
pub struct Viewer {
    /// For the stream.
    pub stream: Opener,
    /// For its reports.
    pub reports: Reporter,
    /// For its input, which counts while the sharer lets it control it.
    pub input: Controller,
    /// Whether it joined as admin.
    pub admin: bool,
    /// What stands in for a code next time, if one let it in just now (see
    /// [`Entry::Remembered`]).
    pub remember: Option<[u8; REMEMBER_LEN]>,
}

/// Size of a viewer's report, as it's sent. Nothing else that's sent to sharers has that size.
pub const SEALED_REPORT_LEN: usize = 8 + REPORT_LEN + SEAL_LEN;

// The sharer tells what the viewer sends by its size.
const _: () = {
    let sizes = [
        SEALED_REPORT_LEN,
        INPUT_DATAGRAM_LEN,
        size_of::<Knock>(),
        size_of::<Answer>(),
        size_of::<Code>(),
    ];
    let mut i = 0;
    while i < sizes.len() {
        let mut j = i + 1;
        while j < sizes.len() {
            assert!(sizes[i] != sizes[j]);
            j += 1;
        }
        i += 1;
    }
};

/// Seals a viewer's reports.
pub struct Reporter {
    session: u64,
    sealer: Sealer,
}

impl Reporter {
    /// The datagram to send for `report`: the session's name, and proof that the report is
    /// from its viewer.
    pub fn seal(&self, report: &Report) -> [u8; SEALED_REPORT_LEN] {
        let mut datagram = [0; SEALED_REPORT_LEN];
        datagram[..8].copy_from_slice(&self.session.to_le_bytes());
        let mut buf = [0; MAX_DATAGRAM];
        datagram[8..].copy_from_slice(self.sealer.seal(&report.to_bytes(), &mut buf));
        datagram
    }
}

/// The session a report claims to be from, and the rest, for that session's
/// [`Sharer::reports`] to check.
pub fn split_report(datagram: &mut [u8]) -> Option<(u64, &mut [u8])> {
    if datagram.len() != SEALED_REPORT_LEN {
        return None;
    }
    let (session, sealed) = datagram.split_first_chunk_mut::<8>()?;
    Some((u64::from_le_bytes(*session), sealed))
}

fn identities() -> (Identity, Identity) {
    (
        Identity::new(b"remdes sharer"),
        Identity::new(b"remdes viewer"),
    )
}

/// The sharer's side of the exchange.
pub(crate) struct Exchange {
    spake: Spake2<Ed25519Group>,
    offer: Offer,
}

/// What came of a viewer's answer.
pub(crate) enum Checked {
    /// It doesn't prove knowing the password.
    WrongPassword,
    /// It does, but not which device it is.
    NoDevice,
    /// It proves both: the verdict to send, the session, and what it takes to check a
    /// one-time code next.
    Right(Verdict, Box<Sharer>, Box<CodeCheck>),
}

impl Exchange {
    /// Starts the exchange with a viewer; `watch` if `password` is the one for watching,
    /// `admin` if the viewer asks to join as admin. An empty password is none.
    pub fn new(password: &str, attempt: Attempt, watch: bool, admin: bool) -> Self {
        let (sharer, viewer) = identities();
        let secret = Password::new(password.as_bytes());
        let (spake, half) = Spake2::start_a(&secret, &sharer, &viewer);
        let offer = Offer {
            prefix: Prefix::new(OFFER, attempt),
            token: Token::default(),
            password: u8::from(!password.is_empty()),
            watch: u8::from(watch),
            admin: u8::from(admin),
            half: half.try_into().expect("a half has a fixed size"),
        };
        Self { spake, offer }
    }

    /// Whether the viewer asks to join as admin.
    pub const fn is_for_admin(&self) -> bool {
        self.offer.admin != 0
    }

    /// What to offer whoever `token` is for.
    pub const fn offer(&self, token: Token) -> Offer {
        Offer {
            token,
            ..self.offer
        }
    }

    /// Checks the viewer's answer: whether it proves knowing the password, and which device
    /// the viewer is.
    pub fn check(self, answer: &Answer) -> Checked {
        let Ok(outcome) = self.spake.finish(&answer.half) else {
            return Checked::WrongPassword;
        };
        let secrets = Secrets::derive(&outcome, &self.offer, &answer.half);
        if !bool::from(secrets.viewer_proof.ct_eq(&answer.proof)) {
            return Checked::WrongPassword;
        }
        let mut sealed = answer.device;
        let proof = Opener::new(&secrets.device)
            .open(&mut sealed)
            .map(<[u8]>::to_vec);
        let device = proof.and_then(|proof| {
            let (id, signature) = proof.split_first_chunk::<ID_LEN>()?;
            let device = DeviceId::from_bytes(*id);
            let signed = device_proof(&secrets.device_challenge);
            device
                .signed(&signed, signature.try_into().ok()?)
                .then_some(device)
        });
        let Some(device) = device else {
            return Checked::NoDevice;
        };
        let attempt = self.offer.prefix.attempt;
        let verdict = |code, value| Verdict {
            prefix: Prefix::new(VERDICT, attempt),
            code,
            value,
        };
        let sharer = Sharer {
            session: secrets.session,
            stream: Sealer::new(&secrets.from_sharer),
            reports: Opener::new(&secrets.from_viewer),
            admin: false,
            device,
            input: InputReceiver::new(Opener::new(&secrets.input)),
        };
        let code = CodeCheck {
            opener: Opener::new(&secrets.code),
            wanted: verdict(CODE_NEEDED, secrets.sharer_proof),
            accepted: verdict(ACCEPTED, secrets.code_proof),
            again: verdict(CODE_AGAIN, [0; PROOF_LEN]),
            remember: secrets.remember,
        };
        let accepted = verdict(ACCEPTED, secrets.sharer_proof);
        Checked::Right(accepted, Box::new(sharer), Box::new(code))
    }
}

/// What the sharer takes a one-time code with, after the password.
pub(crate) struct CodeCheck {
    /// Opens it.
    pub opener: Opener,
    /// Tells the viewer that the password was right, and a code is needed.
    pub wanted: Verdict,
    /// Tells it that the code was right too.
    pub accepted: Verdict,
    /// Tells it that what it gave won't do, but a code will.
    pub again: Verdict,
    /// What the viewer remembers this login by, if a code lets it in.
    pub remember: [u8; REMEMBER_LEN],
}

impl CodeCheck {
    /// What a [`Code`] says, if it's from the viewer, and new.
    pub fn open(&mut self, code: &Code) -> Option<Entry> {
        let mut sealed = code.sealed;
        Entry::read(self.opener.open(&mut sealed)?)
    }
}

/// The viewer's side of the handshake.
pub struct Join {
    attempt: Attempt,
    password: String,
    /// Whether it's the sharer's password for watching.
    watch: bool,
    /// Whether it asks to join as admin.
    admin: bool,
    /// Which device it is.
    device: DeviceKey,
    /// Tokens that sharers asked for, with the addresses they came from.
    tokens: Vec<(SocketAddr, Token)>,
    stage: Stage,
}

enum Stage {
    Knocking,
    Offered(Offer),
    Answered(Box<Secrets>),
    /// The sharer wants a one-time code; whether the viewer gave one's digits last.
    Coding(Box<Secrets>, Box<Sealer>, bool),
}

/// What became of a datagram.
pub enum Step {
    /// It's nothing to do with this, or nothing new.
    Nothing,
    /// The sharer at this address wants to see a token with the knock.
    KnockAgain(SocketAddr),
    /// The sharer makes an offer, from this address.
    Offered(SocketAddr),
    /// The viewer is in.
    Joined(Box<Viewer>),
    /// The password was right, and the sharer wants a one-time code too (see
    /// [`Join::code`]). If one was given, it was wrong, and the viewer's address may guess
    /// `left` more times.
    CodeWanted { left: Option<u32> },
}

impl Join {
    /// To join whichever sharer answers, to watch, as a device made up for it. An empty
    /// password is none.
    pub fn new(password: &str) -> Self {
        Self {
            attempt: random(),
            password: password.to_owned(),
            watch: false,
            admin: false,
            device: DeviceKey::new(),
            tokens: Vec::new(),
            stage: Stage::Knocking,
        }
    }

    /// With the sharer's password for watching, if `watch`: that one lets the viewer watch,
    /// but never join as admin.
    pub fn watching(self, watch: bool) -> Self {
        Self { watch, ..self }
    }

    /// Asks to join as admin, if `admin`: which takes the device to be one the sharer lets
    /// in as admin, and a one-time code after the password.
    pub fn admin(self, admin: bool) -> Self {
        Self { admin, ..self }
    }

    /// As this device.
    pub fn device(self, device: DeviceKey) -> Self {
        Self { device, ..self }
    }

    pub const fn attempt(&self) -> Attempt {
        self.attempt
    }

    /// Whether a sharer is there, but has no room for more viewers that are joining.
    pub const fn is_crowded(&self) -> bool {
        !self.tokens.is_empty() && matches!(self.stage, Stage::Knocking)
    }

    /// What to send the sharer at `addr`, until it makes an offer.
    pub fn knock(&self, addr: SocketAddr) -> [u8; size_of::<Knock>()] {
        let token = (self.tokens.iter()).find(|(from, _)| *from == addr);
        bytemuck::cast(Knock {
            prefix: Prefix::new(KNOCK, self.attempt),
            token: token.map(|(_, token)| *token).unwrap_or_default(),
            watch: u8::from(self.watch),
            admin: u8::from(self.admin),
            unused: Zeroable::zeroed(),
        })
    }

    /// What to send back for the offer, until the verdict comes.
    pub fn answer(&mut self) -> Result<[u8; size_of::<Answer>()]> {
        let Stage::Offered(offer) = &self.stage else {
            bail!("there's no offer to answer");
        };
        let (sharer, viewer) = identities();
        let secret = Password::new(self.password.as_bytes());
        let (spake, half) = Spake2::<Ed25519Group>::start_b(&secret, &sharer, &viewer);
        let half = half.try_into().expect("a half has a fixed size");
        let outcome = spake
            .finish(&offer.half)
            .map_err(|e| anyhow::anyhow!("the sharer's key exchange is wrong: {e:?}"))?;
        let secrets = Secrets::derive(&outcome, offer, &half);
        let signature = (self.device).sign(&device_proof(&secrets.device_challenge));
        let proof = [self.device.id().to_bytes().as_slice(), &signature].concat();
        let mut buf = [0; MAX_DATAGRAM];
        let sealed = Sealer::new(&secrets.device).seal(&proof, &mut buf);
        let answer = Answer {
            prefix: Prefix::new(ANSWER, self.attempt),
            token: offer.token,
            half,
            proof: secrets.viewer_proof,
            device: sealed.try_into().expect("a proof seals to a fixed size"),
        };
        self.stage = Stage::Answered(Box::new(secrets));
        Ok(bytemuck::cast(answer))
    }

    /// Takes a datagram that came from `from`. Fails if this viewer can't join the sharer
    /// that sent it.
    pub fn receive(&mut self, datagram: &[u8], from: SocketAddr) -> Result<Step> {
        let Some(prefix) = Prefix::read(datagram).filter(|p| p.attempt == self.attempt) else {
            return Ok(Step::Nothing);
        };
        ensure!(
            prefix.version == VERSION,
            "the sharer speaks protocol version {}, this viewer {VERSION}: update both to the same release",
            prefix.version
        );
        Ok(match (prefix.kind, &self.stage) {
            (RETRY, Stage::Knocking) => match read(datagram) {
                Some(retry) => self.keep(retry, from),
                None => Step::Nothing,
            },
            (OFFER, Stage::Knocking) => match read(datagram) {
                Some(offer) => self.take(offer, from)?,
                None => Step::Nothing,
            },
            (VERDICT, Stage::Answered(secrets)) => match read(datagram) {
                Some(verdict) => {
                    let step = enter(secrets, &verdict)?;
                    if matches!(step, Step::CodeWanted { .. }) {
                        self.stage = match std::mem::replace(&mut self.stage, Stage::Knocking) {
                            Stage::Answered(secrets) => {
                                let sealer = Box::new(Sealer::new(&secrets.code));
                                Stage::Coding(secrets, sealer, false)
                            }
                            _ => unreachable!(),
                        };
                    }
                    step
                }
                None => Step::Nothing,
            },
            (VERDICT, Stage::Coding(secrets, _, digits)) => match read(datagram) {
                Some(verdict) => coded(secrets, &verdict, *digits)?,
                None => Step::Nothing,
            },
            _ => Step::Nothing,
        })
    }

    /// What to send for a one-time code the sharer wants (see [`Step::CodeWanted`]), until
    /// it gives its verdict.
    pub fn code(&mut self, code: &str) -> Result<[u8; size_of::<Code>()]> {
        let code = code.trim();
        let digits: [u8; CODE_DIGITS] = (code.as_bytes().try_into().ok())
            .filter(|digits: &[u8; CODE_DIGITS]| digits.iter().all(u8::is_ascii_digit))
            .with_context(|| format!("a code is {CODE_DIGITS} digits"))?;
        self.enter(Entry::Digits(digits))
    }

    /// What to send instead of a code: the secret of an earlier login that one let in (see
    /// [`Viewer::remember`]). Until the sharer gives its verdict.
    pub fn enter(&mut self, entry: Entry) -> Result<[u8; size_of::<Code>()]> {
        let Stage::Coding(_, sealer, digits) = &mut self.stage else {
            bail!("the sharer wants no code");
        };
        *digits = matches!(entry, Entry::Digits(_));
        let mut buf = [0; MAX_DATAGRAM];
        let sealed = sealer.seal(&entry.to_bytes(), &mut buf);
        Ok(bytemuck::cast(Code {
            prefix: Prefix::new(CODE, self.attempt),
            sealed: sealed.try_into().expect("an entry seals to a fixed size"),
        }))
    }

    fn keep(&mut self, retry: Retry, from: SocketAddr) -> Step {
        match self.tokens.iter_mut().find(|(addr, _)| *addr == from) {
            Some((_, token)) if *token == retry.token => return Step::Nothing,
            Some((_, token)) => *token = retry.token,
            None => self.tokens.push((from, retry.token)),
        }
        Step::KnockAgain(from)
    }

    fn take(&mut self, offer: Offer, from: SocketAddr) -> Result<Step> {
        match (offer.password != 0, self.password.is_empty()) {
            (true, true) => {
                bail!("the sharer has a password: enter it, or give it with --password")
            }
            // Someone who can't know the password may pretend to be the sharer.
            (false, false) => bail!(
                "the sharer has no password, so nothing proves it's the right one: leave the password empty to join anyway"
            ),
            _ => {}
        }
        match (offer.password != 0, self.watch, offer.watch != 0) {
            (true, true, false) => bail!(
                "the sharer has no password for guests: turn off \"Guest password\" to use its password"
            ),
            (_, false, true) => {
                bail!("the sharer offers watching, which this viewer didn't ask for")
            }
            _ => {}
        }
        ensure!(
            !(self.admin && self.watch),
            "the password for guests doesn't let anyone join as admin"
        );
        ensure!(
            (offer.admin != 0) == self.admin,
            "the sharer took this viewer for another than it asked to be"
        );
        self.stage = Stage::Offered(offer);
        Ok(Step::Offered(from))
    }
}

/// Goes by the sharer's verdict on the password.
fn enter(secrets: &Secrets, verdict: &Verdict) -> Result<Step> {
    let number = u64::from_le_bytes(verdict.value[..8].try_into().unwrap());
    match verdict.code {
        ACCEPTED | CODE_NEEDED => {}
        WRONG_PASSWORD => bail!(Refusal::WrongPassword {
            left: u32::try_from(number)?,
        }),
        LOCKED_OUT => bail!(Refusal::LockedOut {
            retry: Duration::from_secs(number),
        }),
        FAILED => bail!(Refusal::Failed),
        NOT_ADMIN => bail!(Refusal::NotAdmin),
        ADMIN_TAKEN => bail!(Refusal::AdminTaken),
        BANNED => bail!(Refusal::Banned),
        NO_CONTROL => bail!(Refusal::NoControl),
        code => bail!("the sharer answered {code}, which this viewer doesn't know"),
    }
    ensure!(
        bool::from(secrets.sharer_proof.ct_eq(&verdict.value)),
        "the sharer doesn't prove knowing the password: something may be intercepting the connection"
    );
    Ok(match verdict.code {
        CODE_NEEDED => Step::CodeWanted { left: None },
        _ => Step::Joined(Box::new(viewer(secrets, false, false))),
    })
}

/// Goes by the sharer's verdict on a one-time code; `digits` says whether those were given.
fn coded(secrets: &Secrets, verdict: &Verdict, digits: bool) -> Result<Step> {
    let number = u64::from_le_bytes(verdict.value[..8].try_into().unwrap());
    let proves = |proof: &[u8; PROOF_LEN]| {
        ensure!(
            bool::from(proof.ct_eq(&verdict.value)),
            "the sharer doesn't prove knowing the password: something may be intercepting the connection"
        );
        Ok(())
    };
    Ok(match verdict.code {
        ACCEPTED => {
            proves(&secrets.code_proof)?;
            Step::Joined(Box::new(viewer(secrets, true, digits)))
        }
        CODE_AGAIN => Step::CodeWanted { left: None },
        WRONG_CODE => Step::CodeWanted {
            left: Some(u32::try_from(number)?),
        },
        TOO_MANY_CODES => bail!(Refusal::TooManyCodes {
            retry: Duration::from_secs(number),
        }),
        CODES_LOCKED_OUT => bail!(Refusal::CodesLockedOut {
            retry: Duration::from_secs(number),
        }),
        LOCKED_OUT => bail!(Refusal::LockedOut {
            retry: Duration::from_secs(number),
        }),
        ADMIN_TAKEN => bail!(Refusal::AdminTaken),
        NOT_ADMIN => bail!(Refusal::NotAdmin),
        NO_CONTROL => bail!(Refusal::NoControl),
        // The first verdict again, late.
        CODE_NEEDED => Step::Nothing,
        code => bail!("the sharer answered {code}, which this viewer doesn't know"),
    })
}

/// The viewer's side of a session, as admin if `admin`; `remember` if a code let it in.
fn viewer(secrets: &Secrets, admin: bool, remember: bool) -> Viewer {
    Viewer {
        remember: remember.then_some(secrets.remember),
        stream: Opener::new(&secrets.from_sharer),
        reports: Reporter {
            session: secrets.session,
            sealer: Sealer::new(&secrets.from_viewer),
        },
        input: Controller {
            session: secrets.session,
            sealer: Sealer::new(&secrets.input),
        },
        admin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{Gate, Reply};
    use std::time::Instant;

    /// Where the viewer is, to the sharer, and the sharer to the viewer.
    const VIEWER: &str = "198.51.100.7:4000";
    const SHARER: &str = "203.0.113.5:54287";

    /// Runs a handshake. `meddle` may change what goes over the network.
    fn meet(
        sharer: &str,
        viewer: &str,
        meddle: impl Fn(u8, &mut [u8]),
    ) -> (Option<Sharer>, Result<Viewer>) {
        let (viewer_addr, sharer_addr) = (VIEWER.parse().unwrap(), SHARER.parse().unwrap());
        let mut gate = Gate::new(sharer);
        let mut join = Join::new(viewer);
        let mut session = None;
        // The sharer's reply to a datagram.
        let mut ask = |datagram: &[u8]| {
            let mut datagram = datagram.to_vec();
            meddle(datagram[5], &mut datagram);
            let Reply { datagram, outcome } =
                gate.receive(&datagram, viewer_addr, Instant::now())?;
            if let Some(Ok(admitted)) = outcome {
                session = Some(admitted);
            }
            let mut datagram = datagram;
            meddle(datagram[5], &mut datagram);
            Some(datagram)
        };
        let joined = (|| {
            let reply = ask(&join.knock(sharer_addr)).ok_or(anyhow::anyhow!("no offer"))?;
            let Step::Offered(_) = join.receive(&reply, sharer_addr)? else {
                bail!("no offer");
            };
            let reply = ask(&join.answer()?).ok_or(anyhow::anyhow!("no verdict"))?;
            match join.receive(&reply, sharer_addr)? {
                Step::Joined(viewer) => Ok(*viewer),
                _ => bail!("no verdict"),
            }
        })();
        (session, joined)
    }

    fn works(mut sharer: Sharer, mut viewer: Viewer) {
        let mut buf = [0; MAX_DATAGRAM];
        let len = sharer.stream.seal(b"frame", &mut buf).len();
        let frame = buf[..len].to_vec();
        assert_eq!(viewer.stream.open(&mut buf[..len]), Some(&b"frame"[..]));
        let report = Report {
            keyframe: true,
            ..Default::default()
        };
        let mut datagram = viewer.reports.seal(&report);
        let (session, sealed) = split_report(&mut datagram).unwrap();
        assert_eq!(session, sharer.session);
        let opened = sharer.reports.open_newest(sealed).unwrap();
        assert_eq!(Report::read(opened), Some(report));
        // What's sent back to where it came from isn't taken.
        assert_eq!(sharer.reports.open_newest(&mut frame.clone()), None);
        assert!(split_report(&mut [0; SEALED_REPORT_LEN - 1]).is_none());
    }

    #[test]
    fn the_right_password_gets_in() {
        for password in ["hunter22", "", "пароль 🔑"] {
            let (sharer, viewer) = meet(password, password, |_, _| {});
            works(sharer.unwrap(), viewer.unwrap());
        }
    }

    #[test]
    fn sessions_have_keys_of_their_own() {
        let (a, _) = meet("same", "same", |_, _| {});
        let (b, mut viewer) = meet("same", "same", |_, _| {});
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a.session, b.session);
        let mut buf = [0; MAX_DATAGRAM];
        let len = a.stream.seal(b"frame", &mut buf).len();
        let viewer = viewer.as_mut().unwrap();
        assert_eq!(viewer.stream.open(&mut buf[..len]), None);
    }

    #[test]
    fn a_wrong_password_does_not() {
        let (sharer, viewer) = meet("hunter22", "hunter23", |_, _| {});
        assert!(sharer.is_none());
        let refusal = viewer.err().unwrap().downcast::<Refusal>().unwrap();
        assert_eq!(refusal, Refusal::WrongPassword { left: 7 });
    }

    #[test]
    fn both_must_agree_on_having_a_password() {
        for (sharer, viewer, why) in [
            ("hunter22", "", "has a password"),
            ("", "hunter22", "has no password"),
        ] {
            let (sharer, viewer) = meet(sharer, viewer, |_, _| {});
            assert!(sharer.is_none());
            let error = format!("{:#}", viewer.err().unwrap());
            assert!(error.contains(why), "{error}");
        }
        // Nor can someone on the way make either believe so.
        let flag = size_of::<Prefix>() + size_of::<Token>();
        for (sharer, viewer, pretend) in [("hunter22", "", 0), ("", "hunter22", 1)] {
            let (sharer, viewer) = meet(sharer, viewer, |kind, datagram| {
                if kind == OFFER {
                    datagram[flag] = pretend;
                }
            });
            assert!(sharer.is_none() && viewer.is_err());
        }
    }

    #[test]
    fn meddling_fails() {
        for (kind, len) in [
            (OFFER, size_of::<Offer>()),
            (ANSWER, size_of::<Answer>()),
            (VERDICT, size_of::<Verdict>()),
        ] {
            for i in 0..len {
                let (sharer, viewer) = meet("pw", "pw", |of, datagram| {
                    if of == kind {
                        datagram[i] ^= 4;
                    }
                });
                assert!(viewer.is_err(), "{kind}, byte {i}");
                assert!(sharer.is_none() || kind == VERDICT, "{kind}, byte {i}");
            }
        }
        // A sharer that doesn't know the password can't just say the viewer is in.
        let (sharer, viewer) = meet("other", "pw", |kind, datagram| {
            if kind == VERDICT {
                datagram[size_of::<Prefix>()] = ACCEPTED;
            }
        });
        assert!(sharer.is_none());
        let error = format!("{:#}", viewer.err().unwrap());
        assert!(error.contains("doesn't prove"), "{error}");
    }

    #[test]
    fn other_versions_are_told_apart() {
        // The sharer's is newer, and says so whatever the knock looks like to it.
        let (_, viewer) = meet("", "", |kind, datagram| {
            if kind == KNOCK {
                datagram[4] = VERSION + 1;
            }
        });
        // (It says its own, which to this viewer is the right one, so make it wrong.)
        assert!(viewer.is_err());
        let (_, viewer) = meet("", "", |kind, datagram| match kind {
            KNOCK => datagram[4] = VERSION + 1,
            OTHER_VERSION => datagram[4] = VERSION + 2,
            _ => {}
        });
        let error = format!("{:#}", viewer.err().unwrap());
        let says = format!("protocol version {}, this viewer {VERSION}", VERSION + 2);
        assert!(error.contains(&says), "{error}");
    }

    #[test]
    fn only_replies_to_this_attempt_count() {
        let addr: SocketAddr = SHARER.parse().unwrap();
        let mut join = Join::new("");
        let mut other = Exchange::new("", random(), false, false).offer(Token::default());
        let nothing = |step| matches!(step, Ok(Step::Nothing));
        assert!(nothing(join.receive(bytemuck::bytes_of(&other), addr)));
        assert!(nothing(join.receive(b"rmds", addr)));
        assert!(nothing(join.receive(&[0; 200], addr)));
        // Not even if they say they're of another version.
        other.prefix.version = 99;
        assert!(nothing(join.receive(bytemuck::bytes_of(&other), addr)));
        // Nor anything out of turn.
        let verdict = Refusal::WrongPassword { left: 0 }.verdict(join.attempt);
        assert!(nothing(join.receive(bytemuck::bytes_of(&verdict), addr)));
        assert!(join.answer().is_err());
    }

    #[test]
    fn refusals_read_well() {
        let (retry, left) = (Duration::from_secs(5 * 3600 + 61), 3);
        assert_eq!(
            Refusal::LockedOut { retry }.to_string(),
            "too many wrong passwords: try again in 5 h 2 min"
        );
        assert_eq!(
            Refusal::WrongPassword { left }.to_string(),
            "wrong password (3 more guesses)"
        );
        // And arrive as they left.
        let secrets = Secrets::derive(
            b"outcome",
            &Exchange::new("", random(), false, false).offer(Token::default()),
            &[0; HALF_LEN],
        );
        for refusal in [
            Refusal::LockedOut { retry },
            Refusal::WrongPassword { left },
            Refusal::Failed,
        ] {
            let error = enter(&secrets, &refusal.verdict(random())).err().unwrap();
            assert_eq!(error.downcast::<Refusal>().unwrap(), refusal);
        }
    }
}
