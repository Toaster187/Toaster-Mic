//! Phone-side control state machine, independent of sockets and audio.
//! Shared by the Android engine and the desktop phone simulator.
//!
//! Rules (unchanged from 0.4 unless noted):
//! * A key-exchange offer is answered with an ephemeral reply; identical
//!   repeated offers get the identical reply. At most four new key pairs
//!   per second, a pending exchange is held for 3.5 s.
//! * Only an authenticated HELLO confirms key possession and starts audio.
//! * An active peer (HELLO within 3.5 s) is never taken over by another endpoint.
//! * With a pairing secret and Always-On the phone accepts authenticated WAKE
//!   datagrams (embedded offer + strictly increasing counter) that start audio
//!   immediately. In standby nothing else starts the microphone.
//! * Pairing (first contact of two devices with Always-On): offers are answered
//!   in standby too, PAIR over that fresh session stores the secret without
//!   starting audio. Only the very first PC pairs by itself; every further one
//!   has to be allowed by the user on the phone.
//! * A phone can be paired with several PCs. The PC whose program opened the
//!   microphone last gets it; the one before is told (TAKEN) and stays quiet
//!   until the newer one is done or its own demand starts anew.
//! * Paired devices exchange LINK/ANNOUNCE, so each side knows whether the
//!   other one is reachable and has Always-On switched on.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use crate::keyx::{self, KeyExchange, FROM_PC, FROM_PHONE, OFFER_LEN};
use crate::wire::{self, link, pair_result, ControlKey, LinkState, SessionKey, ANNOUNCE, ANNOUNCE_PORT, HELLO, LINK, PAIR, STOP, WAKE};

pub const LEASE_MS: u64 = 3_500;
const EXCHANGE_INTERVAL_MS: u64 = 250;
/// A paired PC that reported within this time is considered present (it
/// reports at least every [`LINK_INTERVAL_MS`]).
pub const LINK_VALID_MS: u64 = 75_000;
pub const LINK_INTERVAL_MS: u64 = 30_000;
/// After a failed microphone start further WAKEs wait this long.
const WAKE_BACKOFF_MS: u64 = 2_000;
/// A stop counts for the current demand only if the PC reports one this soon.
const PAUSE_CONFIRM_MS: u64 = 10_000;
/// An unanswered pairing request makes room for another PC's after this time.
const REQUEST_HOLD_MS: u64 = 15_000;
/// Remembered removed PCs and declined requests.
const MAX_REMEMBERED: usize = 32;

pub struct Peer {
    pub addr: SocketAddr,
    pub session: u64,
    pub key: SessionKey,
    request: [u8; OFFER_LEN],
    reply: [u8; OFFER_LEN],
    pub woken: bool,
    /// The paired PC that woke the phone ([`Pairing::id`]).
    pub pairing: Option<u32>,
}

impl Peer {
    fn new(addr: SocketAddr, request: &[u8]) -> Option<Peer> {
        let exchange = KeyExchange::new();
        let key = exchange.derive(request)?;
        let session = keyx::offer_session(request);
        Some(Peer {
            addr,
            session,
            key: SessionKey::new(&key),
            request: request.try_into().ok()?,
            reply: exchange.offer(FROM_PHONE, session),
            woken: false,
            pairing: None,
        })
    }
}

/// A PC the user paired. Persistent.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Pairing {
    pub secret: [u8; 32],
    /// Highest WAKE counter accepted so far.
    pub last_counter: u64,
    pub pc: Option<IpAddr>,
    /// Computer name, empty if unknown.
    pub name: String,
    /// Switched off by the user: stays paired, but may not start the microphone.
    pub blocked: bool,
}

/// Names a PC without revealing its secret. Always positive as `i32`, never 0.
pub fn pairing_id(secret: &[u8; 32]) -> u32 {
    let m = ControlKey::new(secret).mask(b"TMIC-ID", 0, 0);
    (u32::from_le_bytes([m[0], m[1], m[2], m[3]]) & 0x7FFF_FFFF).max(1)
}

impl Pairing {
    pub fn new(secret: [u8; 32]) -> Pairing {
        Pairing { secret, ..Default::default() }
    }
    pub fn id(&self) -> u32 {
        pairing_id(&self.secret)
    }
}

/// What the user can do with a PC in the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcCommand {
    Allow(u32),
    Deny(u32),
    Block(u32, bool),
    Remove(u32),
}

/// Another PC wants to pair; the user decides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairRequest {
    pub id: u32,
    pub name: String,
    pub ip: IpAddr,
    secret: [u8; 32],
    session: u64,
    counter: u64,
    at: u64,
}

pub enum Event {
    Send(Vec<u8>, SocketAddr),
    /// HELLO confirmed (or WAKE accepted): send audio to this peer.
    Active(Arc<Peer>),
    /// The active peer is gone (STOP, or its PC was blocked or removed).
    Stopped,
    /// A WAKE was accepted; the engine should leave standby.
    Woken(Arc<Peer>),
    /// Pairings or counters changed: store them.
    Save,
}

/// Last report of a paired PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcLink {
    pub at: u64,
    /// Where the report came from. ANNOUNCE goes there too: it works when the
    /// PC could not use the fixed port and passes its firewall as an answer.
    pub from: SocketAddr,
    /// Bits of [`wire::link`].
    pub flags: u8,
}

/// A paired PC with its current state.
pub struct Pc {
    pub pairing: Pairing,
    pub id: u32,
    key: ControlKey,
    pub link: Option<PcLink>,
    link_counter: u64,
    /// Stopped by the user: no WAKE until this PC reports the end of its demand.
    pub paused: bool,
    /// Until when the PC has to confirm that `paused` concerns a real demand.
    pause_open_until: Option<u64>,
    /// Another PC took the microphone over.
    pub taken: bool,
}

impl Pc {
    fn new(pairing: Pairing) -> Pc {
        Pc {
            id: pairing.id(),
            key: ControlKey::new(&pairing.secret),
            pairing,
            link: None,
            link_counter: 0,
            paused: false,
            pause_open_until: None,
            taken: false,
        }
    }

    /// The PC reported recently.
    pub fn present(&self, now: u64) -> bool {
        self.link.is_some_and(|l| now.saturating_sub(l.at) < LINK_VALID_MS)
    }

    /// The PC needs the microphone right now.
    pub fn demand(&self, now: u64) -> bool {
        self.present(now) && self.link.is_some_and(|l| l.flags & link::DEMAND != 0)
    }

    /// `paused` holds back a program that really uses the microphone.
    pub fn held_back(&self) -> bool {
        self.paused && self.link.is_some_and(|l| l.flags & link::DEMAND != 0)
    }
}

pub struct PhoneControl {
    peer: Option<Arc<Peer>>,
    pending: Option<(Arc<Peer>, u64)>,
    last_hello: u64,
    last_exchange: Option<u64>,
    pub pcs: Vec<Pc>,
    /// Removed by the user (ids): these never pair by themselves again.
    pub removed: Vec<u32>,
    /// Declined requests: id and session of the PC's Always-On run.
    denied: Vec<(u32, u64)>,
    pub request: Option<PairRequest>,
    /// In standby only an authenticated WAKE starts the microphone.
    pub standby: bool,
    /// Always-On is switched on: allows pairing and WAKE.
    pub always_on: bool,
    /// Own UDP port, reported to the PC.
    pub port: u16,
    /// UDP port of the PCs for unsolicited ANNOUNCE.
    pub announce_port: u16,
    /// Also broadcast ANNOUNCE: a PC may have a new address.
    pub announce_broadcast: bool,
    announce_session: u64,
    pub announce_counter: u64,
    wake_blocked_until: u64,
}

impl PhoneControl {
    pub fn new(pairings: Vec<Pairing>) -> Self {
        PhoneControl {
            peer: None,
            pending: None,
            last_hello: 0,
            last_exchange: None,
            pcs: pairings.into_iter().map(Pc::new).collect(),
            removed: Vec::new(),
            denied: Vec::new(),
            request: None,
            standby: false,
            always_on: false,
            port: wire::PHONE_PORT,
            announce_port: ANNOUNCE_PORT,
            announce_broadcast: false,
            announce_session: crate::random_u64(),
            announce_counter: 0,
            wake_blocked_until: 0,
        }
    }

    pub fn pairings(&self) -> Vec<Pairing> {
        self.pcs.iter().map(|p| p.pairing.clone()).collect()
    }

    pub fn pc(&self, id: u32) -> Option<&Pc> {
        self.pcs.iter().find(|p| p.id == id)
    }

    /// The user stopped the microphone: stay quiet until the demand ends.
    /// Without a PC that needs the microphone right now this has no effect on
    /// later programs.
    pub fn pause(&mut self, now: u64) {
        for p in &mut self.pcs {
            p.paused = true;
            p.pause_open_until = Some(now + PAUSE_CONFIRM_MS);
        }
    }

    /// The microphone could not start (or broke): do not retry right away.
    pub fn block_wake(&mut self, now: u64) {
        self.wake_blocked_until = now + WAKE_BACKOFF_MS;
    }

    /// The state reported to one paired PC.
    fn link_state(&self, pc: &Pc) -> LinkState {
        let mut flags = 0;
        for (on, bit) in [
            (self.always_on, link::ALWAYS_ON),
            (pc.paused, link::PAUSED),
            (!self.standby, link::CAPTURING),
            (pc.taken, link::TAKEN),
            (pc.pairing.blocked, link::BLOCKED),
        ] {
            if on {
                flags |= bit;
            }
        }
        LinkState { flags, port: self.port, names: true }
    }

    /// Reports address and state to all paired PCs without being asked.
    pub fn announce(&mut self, events: &mut Vec<Event>) {
        for i in 0..self.pcs.len() {
            let state = self.link_state(&self.pcs[i]);
            self.announce_to(i, state, events);
        }
        if !self.pcs.is_empty() {
            events.push(Event::Save);
        }
    }

    /// Tells all PCs that Always-On ends here.
    pub fn announce_off(&mut self, events: &mut Vec<Event>) {
        self.always_on = false;
        self.standby = true;
        self.announce(events);
    }

    fn announce_to(&mut self, index: usize, state: LinkState, events: &mut Vec<Event>) {
        self.announce_counter = wire::next_counter(self.announce_counter);
        let pc = &self.pcs[index];
        let d = wire::seal_link(&pc.key, ANNOUNCE, self.announce_session, self.announce_counter, state);
        let known = pc.pairing.pc.map(|ip| SocketAddr::new(ip, self.announce_port));
        let last = pc.link.map(|l| l.from).filter(|from| Some(*from) != known);
        // The datagram is authenticated, other PCs ignore it.
        let broadcast = self.announce_broadcast.then(|| SocketAddr::new(Ipv4Addr::BROADCAST.into(), self.announce_port));
        for to in [known, last, broadcast].into_iter().flatten() {
            events.push(Event::Send(d.clone(), to));
        }
    }

    /// A decision of the user about one PC.
    pub fn command(&mut self, command: PcCommand, events: &mut Vec<Event>) {
        match command {
            PcCommand::Allow(id) => {
                let Some(r) = self.request.take_if(|r| r.id == id) else { return };
                if self.pc(id).is_none() {
                    let pairing = Pairing { secret: r.secret, last_counter: r.counter, pc: Some(r.ip), name: r.name, blocked: false };
                    self.add(pairing);
                    events.push(Event::Save);
                }
            }
            PcCommand::Deny(id) => {
                let Some(r) = self.request.take_if(|r| r.id == id) else { return };
                self.denied.push((id, r.session));
                if self.denied.len() > MAX_REMEMBERED {
                    self.denied.remove(0);
                }
            }
            PcCommand::Block(id, blocked) => {
                let Some(i) = self.pcs.iter().position(|p| p.id == id) else { return };
                self.pcs[i].pairing.blocked = blocked;
                if blocked {
                    self.release(id, events);
                }
                let state = self.link_state(&self.pcs[i]);
                self.announce_to(i, state, events);
                events.push(Event::Save);
            }
            PcCommand::Remove(id) => {
                let Some(i) = self.pcs.iter().position(|p| p.id == id) else { return };
                self.announce_to(i, LinkState { flags: link::UNPAIR, port: self.port, names: true }, events);
                self.release(id, events);
                self.pcs.remove(i);
                self.removed.push(id);
                if self.removed.len() > MAX_REMEMBERED {
                    self.removed.remove(0);
                }
                events.push(Event::Save);
            }
        }
    }

    fn add(&mut self, pairing: Pairing) {
        let pc = Pc::new(pairing);
        self.removed.retain(|id| *id != pc.id);
        self.request.take_if(|r| r.id == pc.id);
        self.pcs.push(pc);
    }

    /// Ends the transmission to a PC that may no longer use the microphone.
    fn release(&mut self, id: u32, events: &mut Vec<Event>) {
        if self.peer.as_ref().is_some_and(|p| p.pairing == Some(id)) {
            self.peer = None;
            self.last_hello = 0;
            events.push(Event::Stopped);
        }
    }

    /// Call regularly while capturing: once the microphone is free again, PCs
    /// that had to step back are told so.
    pub fn poll(&mut self, now: u64, events: &mut Vec<Event>) {
        if self.active(now).is_none() && self.pcs.iter().any(|p| p.taken) {
            self.pcs.iter_mut().for_each(|p| p.taken = false);
            self.announce(events);
        }
    }

    /// The peer that currently receives audio, if its lease is valid.
    pub fn active(&self, now: u64) -> Option<&Arc<Peer>> {
        self.peer.as_ref().filter(|_| now.saturating_sub(self.last_hello) < LEASE_MS)
    }

    pub fn last_hello(&self) -> u64 {
        self.last_hello
    }

    /// Forget the current peer (e.g. returning to standby).
    pub fn drop_peer(&mut self) {
        self.peer = None;
        self.pending = None;
        self.last_hello = 0;
        self.pcs.iter_mut().for_each(|p| p.taken = false);
    }

    pub fn on_datagram(&mut self, data: &[u8], from: SocketAddr, now: u64, events: &mut Vec<Event>) {
        if keyx::is_offer(data, FROM_PC) {
            self.on_offer(data, from, now, events);
            return;
        }
        let Some(header) = wire::parse_header(data) else { return };
        if header.kind == WAKE {
            self.on_wake(data, from, now, events);
            return;
        }
        if header.kind == LINK {
            self.on_link(data, from, now, events);
            return;
        }
        let lease_valid = now.saturating_sub(self.last_hello) < LEASE_MS;
        let current = self.peer.clone().filter(|p| p.addr == from);
        let mut candidate = current.clone();
        let mut opened = candidate.as_ref().and_then(|p| p.key.control().open(data).map(|(h, pl)| (h, pl.to_vec())));
        if opened.is_none() {
            if let Some((pending, until)) = self.pending.clone() {
                // Pairing works during another PC's connection, taking it over does not.
                let free = self.peer.is_none() || !lease_valid;
                if now < until && pending.addr == from && (free || header.kind == PAIR) {
                    opened = pending.key.control().open(data).map(|(h, pl)| (h, pl.to_vec()));
                    candidate = Some(pending);
                }
            }
        }
        let (Some((h, payload)), Some(peer)) = (opened, candidate) else { return };
        if h.session != peer.session {
            return;
        }
        match h.kind {
            // Standby: a plain connection never starts the microphone.
            HELLO if self.standby => {}
            HELLO => {
                self.last_hello = now;
                let is_pending = self.pending.as_ref().is_some_and(|(p, _)| Arc::ptr_eq(p, &peer));
                if is_pending {
                    self.pending = None;
                }
                self.peer = Some(peer.clone());
                events.push(Event::Active(peer));
            }
            STOP => {
                if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &peer)) {
                    self.peer = None;
                    self.last_hello = 0;
                    events.push(Event::Stopped);
                }
            }
            PAIR => {
                let Some((secret, name)) = wire::open_pair(&peer.key, &h, &payload) else { return };
                let result = self.on_pair(secret, name, &h, from.ip(), now, events);
                // Tell the PC whether the pairing is stored.
                let ack = peer.key.control().seal(PAIR, peer.session, h.counter, &[result]);
                events.push(Event::Send(ack, from));
            }
            _ => {}
        }
    }

    fn on_pair(&mut self, secret: [u8; 32], name: String, h: &wire::Header, ip: IpAddr, now: u64, events: &mut Vec<Event>) -> u8 {
        if !self.always_on {
            return pair_result::ALWAYS_ON_OFF;
        }
        let id = pairing_id(&secret);
        if let Some(p) = self.pcs.iter_mut().find(|p| p.pairing.secret == secret) {
            let old = p.pairing.clone();
            p.pairing.last_counter = old.last_counter.max(h.counter);
            p.pairing.pc = Some(ip);
            if !name.is_empty() {
                p.pairing.name = name;
            }
            if p.pairing != old {
                events.push(Event::Save);
            }
            return pair_result::OK;
        }
        if self.denied.contains(&(id, h.session)) {
            return pair_result::DENIED;
        }
        // Only the very first PC pairs by itself. A removed PC comes back with
        // a new secret and is not recognizable, so after a removal always ask.
        if self.pcs.is_empty() && self.removed.is_empty() {
            self.add(Pairing { secret, last_counter: h.counter, pc: Some(ip), name, blocked: false });
            events.push(Event::Save);
            return pair_result::OK;
        }
        // One question at a time; the next PC keeps asking until it is its turn.
        match &mut self.request {
            Some(r) if r.id == id => {
                (r.at, r.ip, r.session) = (now, ip, h.session);
                if !name.is_empty() {
                    r.name = name;
                }
            }
            Some(r) if now.saturating_sub(r.at) < REQUEST_HOLD_MS => {}
            _ => self.request = Some(PairRequest { id, name, ip, secret, session: h.session, counter: h.counter, at: now }),
        }
        pair_result::ASK
    }

    fn on_offer(&mut self, data: &[u8], from: SocketAddr, now: u64, events: &mut Vec<Event>) {
        let reply = if let Some(cur) = self.peer.clone().filter(|p| p.addr == from && p.request[..] == data[..]) {
            cur
        } else {
            // An active connection is never taken over this way (HELLO is
            // refused); with Always-On another PC may still pair meanwhile.
            if self.active(now).is_some() && !self.always_on {
                return;
            }
            match self.pending.clone() {
                Some((p, until)) if now < until && p.addr == from && p.request[..] == data[..] => p,
                _ => {
                    if self.last_exchange.is_some_and(|t| now.saturating_sub(t) < EXCHANGE_INTERVAL_MS) {
                        return;
                    }
                    self.last_exchange = Some(now);
                    let Some(p) = Peer::new(from, data) else { return };
                    let p = Arc::new(p);
                    self.pending = Some((p.clone(), now + LEASE_MS));
                    p
                }
            }
        };
        events.push(Event::Send(reply.reply.to_vec(), from));
    }

    fn on_link(&mut self, data: &[u8], from: SocketAddr, now: u64, events: &mut Vec<Event>) {
        let Some((i, (h, state, name))) =
            self.pcs.iter().enumerate().find_map(|(i, p)| wire::open_link_named(&p.key, LINK, data).map(|m| (i, m)))
        else {
            return;
        };
        let pc = &mut self.pcs[i];
        if h.counter < pc.link_counter {
            return; // replay
        }
        // Broadcast copies repeat a counter: answered again, applied once.
        if h.counter > pc.link_counter {
            pc.link_counter = h.counter;
            if state.flags & link::UNPAIR != 0 {
                let id = pc.id;
                self.release(id, events);
                self.pcs.remove(i);
                events.push(Event::Save);
                return;
            }
            let outdated = pc.pause_open_until.take().is_some_and(|until| now > until);
            let demand = state.flags & link::DEMAND != 0;
            if outdated || !demand {
                pc.paused = false;
            }
            if !demand {
                pc.taken = false;
            }
            pc.link = Some(PcLink { at: now, from, flags: state.flags });
            let renamed = !name.is_empty() && name != pc.pairing.name;
            if renamed {
                pc.pairing.name = name;
            }
            if renamed || pc.pairing.pc != Some(from.ip()) {
                pc.pairing.pc = Some(from.ip());
                events.push(Event::Save);
            }
        }
        let pc = &self.pcs[i];
        events.push(Event::Send(wire::seal_link(&pc.key, ANNOUNCE, h.session, h.counter, self.link_state(pc)), from));
    }

    fn on_wake(&mut self, data: &[u8], from: SocketAddr, now: u64, events: &mut Vec<Event>) {
        if !self.always_on || now < self.wake_blocked_until {
            return;
        }
        let Some((i, (h, offer))) = self.pcs.iter().enumerate().find_map(|(i, p)| p.key.open(data).map(|m| (i, m))) else { return };
        let pc = &self.pcs[i];
        let id = pc.id;
        if pc.paused || pc.pairing.blocked || !keyx::is_offer(offer, FROM_PC) || keyx::offer_session(offer) != h.session {
            return;
        }
        // Retries of the same wake-up re-send the same reply.
        if let Some(cur) = self.peer.clone().filter(|p| p.addr == from && p.request[..] == offer[..]) {
            events.push(Event::Send(cur.reply.to_vec(), from));
            return;
        }
        if h.counter <= pc.pairing.last_counter {
            return; // replay
        }
        let other = self.active(now).filter(|p| match p.pairing {
            Some(active) => active != id,
            None => p.addr.ip() != from.ip(),
        });
        if let Some(other) = other {
            // The newest demand wins. A connection made by hand without
            // pairing, and a PC that already had to step back, do not.
            if other.pairing.is_none() || pc.taken || !pc.demand(now) {
                return;
            }
        }
        let Some(mut peer) = Peer::new(from, offer) else { return };
        for (k, p) in self.pcs.iter_mut().enumerate() {
            p.taken = k != i && p.demand(now);
        }
        let took_over = self.pcs.iter().any(|p| p.taken);
        let pairing = &mut self.pcs[i].pairing;
        pairing.last_counter = h.counter;
        pairing.pc = Some(from.ip());
        peer.woken = true;
        peer.pairing = Some(id);
        let peer = Arc::new(peer);
        self.pending = None;
        self.peer = Some(peer.clone());
        self.last_hello = now;
        self.standby = false;
        events.push(Event::Send(peer.reply.to_vec(), from));
        events.push(Event::Save);
        events.push(Event::Woken(peer.clone()));
        events.push(Event::Active(peer));
        if took_over {
            self.announce(events);
        }
    }
}
