//! Always-On: the permanent, very sparse contact with the phone. Pairs on the
//! first contact (key exchange, then a secret only both devices know), keeps
//! track of whether the phone is reachable and has Always-On switched on, and
//! tells the phone whether a program needs the microphone. Never starts the
//! microphone itself; that is the [`crate::receiver`]'s WAKE.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use toaster_core::keyx::{self, KeyExchange, FROM_PC, FROM_PHONE};
use toaster_core::phone::LINK_INTERVAL_MS;
use toaster_core::wire::{self, link, pair_result, LinkState, ANNOUNCE, LINK, PAIR};
use toaster_core::{now_ms, ControlKey, SessionKey};

use crate::receiver::search_targets;

/// Repetition while an answer is missing.
const RETRY_MS: u64 = 1_000;
/// Unanswered messages until the phone counts as unreachable.
const TRIES: u32 = 4;
/// Repetition while the phone stays away (faster at first and on demand).
const LOST_FAST_WINDOW_MS: u64 = 60_000;
const LOST_RETRY_MS: u64 = 5_000;
const SEARCH_INTERVAL_MS: u64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    /// No answer from the phone.
    Unreachable,
    /// The phone knows other PCs and asks its user about this one.
    Asking,
    /// The user declined on the phone.
    Denied,
    /// The phone answers, but Always-On is switched off there.
    PhoneOff,
    /// Stopped on the phone until the current demand ends.
    Paused,
    /// The user does not let this PC start the microphone.
    Blocked,
    /// Another PC took the microphone over.
    Taken,
    /// Both sides have Always-On: the microphone can start at any time.
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkEvent {
    Status(LinkStatus),
    /// The phone stored the pairing secret.
    Paired,
    /// The pairing was removed on the phone.
    Unpaired,
    /// The phone answered under this address.
    Address(SocketAddrV4),
    /// Highest accepted ANNOUNCE counter (persist it).
    AnnounceCounter(u64),
}

pub struct LinkConfig {
    pub phone: SocketAddrV4,
    pub secret: [u8; 32],
    /// Local UDP port ([`wire::ANNOUNCE_PORT`]); any free port if it is taken.
    pub bind_port: u16,
    pub announce_counter: u64,
    /// The phone confirmed the pairing before.
    pub paired: bool,
    /// Shown in the phone's list of PCs.
    pub name: String,
}

struct Shared {
    stop: AtomicBool,
    demand: AtomicBool,
    /// The demand counts as new although it did not end in between.
    renew: AtomicBool,
    /// Something changed: talk to the phone right away.
    kick: AtomicBool,
    phone: Mutex<SocketAddrV4>,
    status: Mutex<LinkStatus>,
}

pub struct Link {
    shared: Arc<Shared>,
    port: u16,
    thread: Option<JoinHandle<()>>,
}

impl Link {
    pub fn start(config: LinkConfig, on_event: impl Fn(LinkEvent) + Send + 'static) -> std::io::Result<Link> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, config.bind_port))
            .or_else(|_| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)))?;
        let _ = socket.set_broadcast(true);
        let port = socket.local_addr()?.port();
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            demand: AtomicBool::new(false),
            renew: AtomicBool::new(false),
            kick: AtomicBool::new(false),
            phone: Mutex::new(config.phone),
            status: Mutex::new(LinkStatus::Unreachable),
        });
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("toaster-link".into())
                .spawn(move || Worker::new(shared, socket, config, Box::new(on_event)).run())?
        };
        Ok(Link { shared, port, thread: Some(thread) })
    }

    pub fn local_port(&self) -> u16 {
        self.port
    }

    pub fn status(&self) -> LinkStatus {
        *self.shared.status.lock().unwrap()
    }

    pub fn phone(&self) -> SocketAddrV4 {
        *self.shared.phone.lock().unwrap()
    }

    /// A program started or stopped recording from the virtual microphone.
    pub fn set_demand(&self, demand: bool) {
        if self.shared.demand.swap(demand, Ordering::AcqRel) != demand {
            self.kick();
        }
    }

    /// The user wants the microphone here now, also if another PC has it.
    pub fn renew_demand(&self) {
        self.shared.renew.store(true, Ordering::Release);
        self.shared.demand.store(true, Ordering::Release);
        self.kick();
    }

    /// The user entered another address.
    pub fn set_phone(&self, addr: SocketAddrV4) {
        let mut phone = self.shared.phone.lock().unwrap();
        if *phone != addr {
            *phone = addr;
            drop(phone);
            self.kick();
        }
    }

    fn kick(&self) {
        self.shared.kick.store(true, Ordering::Release);
        self.wake_thread();
    }

    /// The thread sleeps in `recv`; an empty local datagram wakes it.
    fn wake_thread(&self) {
        if let Ok(s) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) {
            let _ = s.send_to(&[], (Ipv4Addr::LOCALHOST, self.port));
        }
    }
}

impl Drop for Link {
    /// Tells the phone that Always-On is off here.
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.wake_thread();
        let Some(t) = self.thread.take() else { return };
        // Never block the user interface for long.
        for _ in 0..50 {
            if t.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Tell the phone that the pairing was removed on this PC (best effort).
pub fn send_unpair(phone: SocketAddrV4, secret: &[u8; 32]) {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return };
    let key = ControlKey::new(secret);
    let session = toaster_core::random_u64();
    let mut counter = 0;
    for _ in 0..3 {
        counter = wire::next_counter(counter);
        let _ = socket.send_to(&wire::seal_link(&key, LINK, session, counter, LinkState { flags: link::UNPAIR, ..Default::default() }), phone);
    }
}

/// After "Ablehnen" on the phone the PC asks only this often.
const DENIED_RETRY_MS: u64 = 30_000;

/// Pause until the next message to a phone that answered. A phone without
/// Always-On is asked more often: its report about switching it on may get lost.
fn interval(state: LinkState) -> u64 {
    if state.flags & link::ALWAYS_ON != 0 {
        LINK_INTERVAL_MS
    } else {
        LOST_RETRY_MS
    }
}

struct Worker {
    shared: Arc<Shared>,
    socket: UdpSocket,
    on_event: Box<dyn Fn(LinkEvent) + Send>,
    key: ControlKey,
    secret: [u8; 32],
    exchange: KeyExchange,
    /// Session key of the last key exchange (only used to hand over the secret).
    pair_key: Option<SessionKey>,
    session: u64,
    paired: bool,
    name: String,
    /// The phone understands names in LINK (since 0.6).
    names: bool,
    announce_counter: u64,
    /// Counter of the last LINK sent and of the first one with the current state.
    sent: u64,
    fresh_from: u64,
    answered: u64,
    /// The phone answered the last messages.
    alive: bool,
    tries: u32,
    lost_since: u64,
    next_send: u64,
    next_search: u64,
}

impl Worker {
    fn new(shared: Arc<Shared>, socket: UdpSocket, config: LinkConfig, on_event: Box<dyn Fn(LinkEvent) + Send>) -> Worker {
        let now = now_ms();
        Worker {
            shared,
            socket,
            on_event,
            key: ControlKey::new(&config.secret),
            secret: config.secret,
            exchange: KeyExchange::new(),
            pair_key: None,
            session: toaster_core::random_u64(),
            paired: config.paired,
            name: config.name,
            names: false,
            announce_counter: config.announce_counter,
            sent: 0,
            fresh_from: 0,
            answered: 0,
            alive: false,
            tries: 0,
            lost_since: now,
            next_send: 0,
            next_search: now + SEARCH_INTERVAL_MS,
        }
    }

    fn phone(&self) -> SocketAddrV4 {
        *self.shared.phone.lock().unwrap()
    }

    fn set_status(&self, status: LinkStatus) {
        let mut s = self.shared.status.lock().unwrap();
        if *s != status {
            *s = status;
            drop(s);
            (self.on_event)(LinkEvent::Status(status));
        }
    }

    fn link_datagram(&mut self, flags: u8) -> Vec<u8> {
        self.sent = wire::next_counter(self.sent);
        let name = if self.names { self.name.as_str() } else { "" };
        wire::seal_link_named(&self.key, LINK, self.session, self.sent, LinkState { flags, ..Default::default() }, name)
    }

    fn run(mut self) {
        let mut buf = [0u8; 512];
        let mut known = self.phone();
        while !self.shared.stop.load(Ordering::Acquire) {
            let now = now_ms();
            if self.shared.kick.swap(false, Ordering::AcqRel) {
                // Only an answer to a message from now on confirms the new state.
                self.fresh_from = self.sent + 1;
                self.tries = 0;
                self.next_send = now;
                if known != self.phone() {
                    known = self.phone();
                    self.alive = false;
                    self.lost_since = now;
                    self.next_search = now + SEARCH_INTERVAL_MS;
                    self.set_status(LinkStatus::Unreachable);
                }
            }
            if self.shared.renew.swap(false, Ordering::AcqRel) && self.paired {
                let ended = self.link_datagram(link::ALWAYS_ON);
                let _ = self.socket.send_to(&ended, self.phone());
                self.fresh_from = self.sent + 1;
            }
            if now >= self.next_send {
                self.send(now);
            }
            let wait = self.next_send.saturating_sub(now_ms()).clamp(1, LINK_INTERVAL_MS);
            let _ = self.socket.set_read_timeout(Some(Duration::from_millis(wait)));
            match self.socket.recv_from(&mut buf) {
                Ok((n, SocketAddr::V4(from))) if n > 0 => {
                    if self.receive(&buf[..n], from) {
                        return; // unpaired: nothing left to do
                    }
                    known = self.phone();
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                // ICMP port unreachable: the app on the phone is not running.
                Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
                // Adapter gone or changing; keep trying.
                Err(_) => std::thread::sleep(Duration::from_millis(500)),
            }
        }
        if self.paired {
            for _ in 0..2 {
                let bye = self.link_datagram(0);
                let _ = self.socket.send_to(&bye, self.phone());
            }
        }
    }

    fn send(&mut self, now: u64) {
        let phone = self.phone();
        let demand = self.shared.demand.load(Ordering::Acquire);
        if self.tries >= TRIES && self.alive {
            self.alive = false;
            self.lost_since = now;
            self.next_search = now;
        }
        if self.tries >= TRIES && !matches!(*self.shared.status.lock().unwrap(), LinkStatus::PhoneOff) {
            self.set_status(LinkStatus::Unreachable);
        }
        self.tries = self.tries.saturating_add(1);
        if self.paired {
            let d = self.link_datagram(link::ALWAYS_ON | if demand { link::DEMAND } else { 0 });
            let _ = self.socket.send_to(&d, phone);
            if !self.alive && now >= self.next_search {
                // The phone may have a new address.
                self.next_search = now + SEARCH_INTERVAL_MS;
                for target in search_targets(phone) {
                    let _ = self.socket.send_to(&d, target);
                }
            }
        }
        if !self.alive {
            // First contact, or the phone lost the pairing (reinstalled).
            let _ = self.socket.send_to(&self.exchange.offer(FROM_PC, self.session), phone);
        }
        let fast = self.alive || demand || now.saturating_sub(self.lost_since) < LOST_FAST_WINDOW_MS;
        self.next_send = now + if fast { RETRY_MS } else { LOST_RETRY_MS };
    }

    /// True when the pairing was removed on the phone.
    fn receive(&mut self, data: &[u8], from: SocketAddrV4) -> bool {
        let now = now_ms();
        if keyx::is_offer(data, FROM_PHONE) {
            // Hand over the secret, but only to the phone the user entered.
            if !self.alive && from.ip() == self.phone().ip() && keyx::offer_session(data) == self.session {
                if let Some(k) = self.exchange.derive(data) {
                    let k = SessionKey::new(&k);
                    // Versions before 0.6 only understand the one without a name.
                    let _ = self.socket.send_to(&wire::seal_pair(&k, self.session, 1, &self.secret, &self.name), from);
                    let _ = self.socket.send_to(&wire::seal_pair(&k, self.session, 2, &self.secret, ""), from);
                    self.pair_key = Some(k);
                }
            }
            return false;
        }
        let Some(h) = wire::parse_header(data) else { return false };
        if h.kind == PAIR && h.session == self.session && !self.alive {
            let Some(result) = self.pair_key.as_ref().and_then(|k| k.control().open(data)).map(|(_, p)| p.first().copied()) else {
                return false;
            };
            self.tries = 0;
            match result {
                None | Some(pair_result::OK) => {
                    self.next_send = now;
                    if !std::mem::replace(&mut self.paired, true) {
                        (self.on_event)(LinkEvent::Paired);
                    }
                }
                Some(pair_result::ALWAYS_ON_OFF) => self.set_status(LinkStatus::PhoneOff),
                Some(pair_result::DENIED) => {
                    self.next_send = now + DENIED_RETRY_MS;
                    self.set_status(LinkStatus::Denied);
                }
                Some(_) => self.set_status(LinkStatus::Asking),
            }
            return false;
        }
        if h.kind != ANNOUNCE {
            return false;
        }
        let Some((h, state)) = wire::open_link(&self.key, ANNOUNCE, data) else { return false };
        if h.session == self.session {
            // Answer to one of our messages.
            if h.counter <= self.answered || h.counter > self.sent {
                return false;
            }
            self.answered = h.counter;
            self.tries = 0;
            if h.counter < self.fresh_from {
                return false;
            }
            self.next_send = now + interval(state);
        } else {
            // The phone reports on its own (start, network change, switch).
            if h.counter <= self.announce_counter {
                return false;
            }
            self.announce_counter = h.counter;
            (self.on_event)(LinkEvent::AnnounceCounter(h.counter));
            if state.flags & link::UNPAIR != 0 {
                (self.on_event)(LinkEvent::Unpaired);
                return true;
            }
            self.tries = 0;
            // Introduce ourselves to a phone that just became ready.
            self.next_send = if state.flags & link::ALWAYS_ON != 0 { now } else { now + interval(state) };
        }
        self.alive = true;
        if state.names && !self.names {
            self.names = true; // introduce ourselves by name
            self.next_send = now;
        }
        let port = if state.port >= 1024 { state.port } else { self.phone().port() };
        // NATs (emulator) answer from a translated port: keep ours then.
        let addr = SocketAddrV4::new(*from.ip(), port);
        if addr != self.phone() {
            *self.shared.phone.lock().unwrap() = addr;
            (self.on_event)(LinkEvent::Address(addr));
        }
        self.set_status(if state.flags & link::ALWAYS_ON == 0 {
            LinkStatus::PhoneOff
        } else if state.flags & link::BLOCKED != 0 {
            LinkStatus::Blocked
        } else if state.flags & link::PAUSED != 0 {
            LinkStatus::Paused
        } else if state.flags & link::TAKEN != 0 {
            LinkStatus::Taken
        } else {
            LinkStatus::Ready
        });
        false
    }
}
