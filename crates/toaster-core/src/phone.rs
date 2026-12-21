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
//!   starting audio. An existing pairing is never replaced silently: the PC
//!   gets a refusal and the user decides on the phone.
//! * Paired devices exchange LINK/ANNOUNCE, so each side knows whether the
//!   other one is reachable and has Always-On switched on.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use crate::keyx::{self, KeyExchange, FROM_PC, FROM_PHONE, OFFER_LEN};
use crate::wire::{self, link, pair_result, ControlKey, LinkState, SessionKey, ANNOUNCE, HELLO, LINK, PAIR, STOP, WAKE};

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

pub struct Peer {
    pub addr: SocketAddr,
    pub session: u64,
    pub key: SessionKey,
    request: [u8; OFFER_LEN],
    reply: [u8; OFFER_LEN],
    pub woken: bool,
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
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pairing {
    pub secret: [u8; 32],
    /// Highest WAKE counter accepted so far.
    pub last_counter: u64,
    pub pc: Option<IpAddr>,
}

pub enum Event {
    Send(Vec<u8>, SocketAddr),
    /// HELLO confirmed (or WAKE accepted): send audio to this peer.
    Active(Arc<Peer>),
    /// The active peer sent STOP.
    Stopped,
    /// A WAKE was accepted; the engine should leave standby.
    Woken(Arc<Peer>),
    /// The PC handed over a (new) pairing secret, or the counter advanced.
    PairingChanged(Pairing),
    /// The PC removed the pairing.
    Unpaired,
    /// The paired PC reported its state.
    Link,
    /// Another PC wants to pair, but a pairing exists.
    PairRequest,
}

/// Last report of the paired PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcLink {
    pub at: u64,
    /// Where the report came from. ANNOUNCE goes there too: it works when the
    /// PC could not use the fixed port and passes its firewall as an answer.
    pub from: SocketAddr,
    /// Bits of [`wire::link`].
    pub flags: u8,
}

pub struct PhoneControl {
    peer: Option<Arc<Peer>>,
    pending: Option<(Arc<Peer>, u64)>,
    last_hello: u64,
    last_exchange: Option<u64>,
    pub pairing: Option<Pairing>,
    pairing_key: Option<ControlKey>,
    /// In standby only an authenticated WAKE starts the microphone.
    pub standby: bool,
    /// Always-On is switched on: allows pairing and WAKE.
    pub always_on: bool,
    /// Stopped by the user: no WAKE until the PC reports the end of the demand.
    pub paused: bool,
    /// Until when the PC has to confirm that `paused` concerns a real demand.
    pause_open_until: Option<u64>,
    /// Own UDP port, reported to the PC.
    pub port: u16,
    pub link: Option<PcLink>,
    link_counter: u64,
    /// Address of another PC that was refused.
    pub pair_request: Option<IpAddr>,
    wake_blocked_until: u64,
}

impl PhoneControl {
    pub fn new(pairing: Option<Pairing>) -> Self {
        let pairing_key = pairing.as_ref().map(|p| ControlKey::new(&p.secret));
        PhoneControl {
            peer: None,
            pending: None,
            last_hello: 0,
            last_exchange: None,
            pairing,
            pairing_key,
            standby: false,
            always_on: false,
            paused: false,
            pause_open_until: None,
            port: wire::PHONE_PORT,
            link: None,
            link_counter: 0,
            pair_request: None,
            wake_blocked_until: 0,
        }
    }

    pub fn set_pairing(&mut self, pairing: Option<Pairing>) {
        if self.pairing.as_ref().map(|p| p.secret) != pairing.as_ref().map(|p| p.secret) {
            self.link = None;
            self.link_counter = 0;
        }
        self.pairing_key = pairing.as_ref().map(|p| ControlKey::new(&p.secret));
        self.pairing = pairing;
        self.pair_request = None;
    }

    /// The user stopped the microphone: stay quiet until the demand ends.
    /// Without a PC that needs the microphone right now this has no effect on
    /// later programs.
    pub fn pause(&mut self, now: u64) {
        self.paused = true;
        self.pause_open_until = Some(now + PAUSE_CONFIRM_MS);
    }

    /// The microphone could not start (or broke): do not retry right away.
    pub fn block_wake(&mut self, now: u64) {
        self.wake_blocked_until = now + WAKE_BACKOFF_MS;
    }

    /// The state reported to the paired PC.
    pub fn link_state(&self) -> LinkState {
        let mut flags = 0;
        if self.always_on {
            flags |= link::ALWAYS_ON;
        }
        if self.paused {
            flags |= link::PAUSED;
        }
        if !self.standby {
            flags |= link::CAPTURING;
        }
        LinkState { flags, port: self.port }
    }

    /// Unsolicited ANNOUNCE for the paired PC.
    pub fn announce(&self, session: u64, counter: u64, state: LinkState) -> Option<Vec<u8>> {
        self.pairing_key.as_ref().map(|k| wire::seal_link(k, ANNOUNCE, session, counter, state))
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
                if now < until && pending.addr == from && (self.peer.is_none() || !lease_valid) {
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
            PAIR if payload.len() == 32 => {
                let masked: [u8; 32] = payload[..].try_into().unwrap();
                let secret = wire::pair_payload(&peer.key, h.session, h.counter, &masked);
                let result = if !self.always_on {
                    pair_result::ALWAYS_ON_OFF
                } else if self.pairing.as_ref().is_some_and(|p| p.secret != secret) {
                    // Ask the user only while the known PC is away.
                    if !self.pc_present(now) && self.pair_request != Some(from.ip()) {
                        self.pair_request = Some(from.ip());
                        events.push(Event::PairRequest);
                    }
                    pair_result::OTHER_PC
                } else {
                    let last = self.pairing.as_ref().map_or(0, |p| p.last_counter);
                    let pairing = Pairing { secret, last_counter: last.max(h.counter), pc: Some(from.ip()) };
                    if self.pairing.as_ref() != Some(&pairing) {
                        self.set_pairing(Some(pairing.clone()));
                        events.push(Event::PairingChanged(pairing));
                    }
                    pair_result::OK
                };
                // Tell the PC whether the pairing is stored.
                let ack = peer.key.control().seal(PAIR, peer.session, h.counter, &[result]);
                events.push(Event::Send(ack, from));
            }
            _ => {}
        }
    }

    fn on_offer(&mut self, data: &[u8], from: SocketAddr, now: u64, events: &mut Vec<Event>) {
        let reply = if let Some(cur) = self.peer.clone().filter(|p| p.addr == from && p.request[..] == data[..]) {
            cur
        } else {
            if self.peer.is_some() && now.saturating_sub(self.last_hello) < LEASE_MS {
                return; // never take over an active connection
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

    /// The paired PC reported recently.
    pub fn pc_present(&self, now: u64) -> bool {
        self.link.is_some_and(|l| now.saturating_sub(l.at) < LINK_VALID_MS)
    }

    fn on_link(&mut self, data: &[u8], from: SocketAddr, now: u64, events: &mut Vec<Event>) {
        let Some(key) = self.pairing_key.clone() else { return };
        let Some((h, state)) = wire::open_link(&key, LINK, data) else { return };
        if h.counter < self.link_counter {
            return; // replay
        }
        // Broadcast copies repeat a counter: answered again, applied once.
        if h.counter > self.link_counter {
            self.link_counter = h.counter;
            if state.flags & link::UNPAIR != 0 {
                self.set_pairing(None);
                events.push(Event::Unpaired);
                return;
            }
            let outdated = self.pause_open_until.take().is_some_and(|until| now > until);
            if outdated || state.flags & link::DEMAND == 0 {
                self.paused = false;
            }
            self.link = Some(PcLink { at: now, from, flags: state.flags });
            self.pair_request = None;
            if let Some(p) = self.pairing.as_mut().filter(|p| p.pc != Some(from.ip())) {
                p.pc = Some(from.ip());
                events.push(Event::PairingChanged(p.clone()));
            }
            events.push(Event::Link);
        }
        events.push(Event::Send(wire::seal_link(&key, ANNOUNCE, h.session, h.counter, self.link_state()), from));
    }

    fn on_wake(&mut self, data: &[u8], from: SocketAddr, now: u64, events: &mut Vec<Event>) {
        if !self.always_on || self.paused || now < self.wake_blocked_until {
            return;
        }
        let (Some(key), Some(pairing)) = (self.pairing_key.as_ref(), self.pairing.as_mut()) else { return };
        let Some((h, offer)) = key.open(data) else { return };
        if !keyx::is_offer(offer, FROM_PC) || keyx::offer_session(offer) != h.session {
            return;
        }
        // Retries of the same wake-up re-send the same reply.
        if let Some(cur) = self.peer.clone().filter(|p| p.addr == from && p.request[..] == offer[..]) {
            events.push(Event::Send(cur.reply.to_vec(), from));
            return;
        }
        if h.counter <= pairing.last_counter {
            return; // replay
        }
        let active_elsewhere = self.peer.as_ref().is_some_and(|p| p.addr.ip() != from.ip())
            && now.saturating_sub(self.last_hello) < LEASE_MS;
        if active_elsewhere {
            return;
        }
        let Some(mut peer) = Peer::new(from, offer) else { return };
        pairing.last_counter = h.counter;
        pairing.pc = Some(from.ip());
        let pairing = pairing.clone();
        peer.woken = true;
        let peer = Arc::new(peer);
        self.pending = None;
        self.peer = Some(peer.clone());
        self.last_hello = now;
        self.standby = false;
        events.push(Event::Send(peer.reply.to_vec(), from));
        events.push(Event::PairingChanged(pairing));
        events.push(Event::Woken(peer.clone()));
        events.push(Event::Active(peer));
    }
}
