use std::net::SocketAddr;

use toaster_core::keyx::{self, KeyExchange, FROM_PC, FROM_PHONE};
use toaster_core::phone::{Event, Pairing, PhoneControl, LINK_VALID_MS};
use toaster_core::wire::{self, link, pair_result, LinkState, ANNOUNCE, HELLO, LINK, PAIR, STOP, WAKE};
use toaster_core::{ControlKey, SessionKey};

fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

fn replies(ev: &[Event]) -> Vec<Vec<u8>> {
    ev.iter().filter_map(|e| if let Event::Send(d, _) = e { Some(d.clone()) } else { None }).collect()
}

/// PC side of a manual connection: offer, derive, HELLO.
fn connect(ctl: &mut PhoneControl, from: SocketAddr, session: u64, now: u64) -> SessionKey {
    let pc = KeyExchange::new();
    let mut ev = Vec::new();
    ctl.on_datagram(&pc.offer(FROM_PC, session), from, now, &mut ev);
    let reply = replies(&ev).pop().expect("reply");
    assert!(keyx::is_offer(&reply, FROM_PHONE));
    let key = SessionKey::new(&pc.derive(&reply).unwrap());
    ev.clear();
    ctl.on_datagram(&key.control().seal(HELLO, session, 0, &[]), from, now + 10, &mut ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Active(_))));
    key
}

#[test]
fn manual_handshake_lease_and_takeover_protection() {
    let mut ctl = PhoneControl::new(None);
    let pc = addr("192.168.1.10:50000");
    let key = connect(&mut ctl, pc, 42, 1000);
    assert!(ctl.active(2000).is_some() && ctl.active(1010 + 3500).is_none());

    let mut ev = Vec::new();
    ctl.on_datagram(&KeyExchange::new().offer(FROM_PC, 7), addr("192.168.1.11:5"), 1500, &mut ev);
    assert!(ev.is_empty(), "active connection is not taken over");
    ctl.on_datagram(&key.control().seal(HELLO, 42, 0, &[]), addr("192.168.1.11:5"), 1500, &mut ev);
    assert!(ev.is_empty(), "HELLO from another endpoint ignored");
    ctl.on_datagram(&key.control().seal(STOP, 42, 0, &[]), pc, 1600, &mut ev);
    assert!(matches!(ev.as_slice(), [Event::Stopped]));
    assert!(ctl.active(1700).is_none());
}

#[test]
fn identical_offer_gets_identical_reply_and_rate_limit() {
    let mut ctl = PhoneControl::new(None);
    let pc = KeyExchange::new();
    let offer = pc.offer(FROM_PC, 9);
    let from = addr("10.0.0.2:4000");
    let mut ev = Vec::new();
    ctl.on_datagram(&offer, from, 0, &mut ev);
    ctl.on_datagram(&offer, from, 100, &mut ev);
    let r = replies(&ev);
    assert_eq!(r.len(), 2);
    assert_eq!(r[0], r[1], "retry gets the same reply");
    ev.clear();
    ctl.on_datagram(&KeyExchange::new().offer(FROM_PC, 10), from, 150, &mut ev);
    assert!(ev.is_empty(), "at most four new key pairs per second");
    ctl.on_datagram(&KeyExchange::new().offer(FROM_PC, 10), from, 400, &mut ev);
    assert_eq!(replies(&ev).len(), 1);
}

fn pair(ctl: &mut PhoneControl, key: &SessionKey, from: SocketAddr, session: u64, secret: [u8; 32], now: u64) -> (u8, Vec<Event>) {
    let masked = wire::pair_payload(key, session, 500, &secret);
    let mut ev = Vec::new();
    ctl.on_datagram(&key.control().seal(PAIR, session, 500, &masked), from, now, &mut ev);
    let answer = replies(&ev).pop().expect("PAIR is always answered");
    let (h, payload) = key.control().open(&answer).unwrap();
    assert_eq!(h.kind, PAIR);
    (payload[0], ev)
}

/// Key exchange with a phone in standby (no HELLO).
fn exchange(ctl: &mut PhoneControl, from: SocketAddr, session: u64, now: u64) -> SessionKey {
    let pc = KeyExchange::new();
    let mut ev = Vec::new();
    ctl.on_datagram(&pc.offer(FROM_PC, session), from, now, &mut ev);
    SessionKey::new(&pc.derive(&replies(&ev).pop().expect("standby answers offers")).unwrap())
}

fn standby_phone(pairing: Option<Pairing>) -> PhoneControl {
    let mut ctl = PhoneControl::new(pairing);
    ctl.standby = true;
    ctl.always_on = true;
    ctl
}

fn no_audio(ev: &[Event]) -> bool {
    !ev.iter().any(|e| matches!(e, Event::Woken(_) | Event::Active(_)))
}

#[test]
fn first_contact_pairs_in_standby_without_starting_the_microphone() {
    let mut ctl = standby_phone(None);
    let pc = addr("192.168.1.10:8126");
    let key = exchange(&mut ctl, pc, 5, 1000);
    let (result, ev) = pair(&mut ctl, &key, pc, 5, [3; 32], 1050);
    assert_eq!(result, pair_result::OK);
    assert!(no_audio(&ev) && ctl.standby);
    assert_eq!(ctl.pairing, Some(Pairing { secret: [3; 32], last_counter: 500, pc: Some(pc.ip()) }));
    // The answer got lost: the PC repeats everything and gets OK again.
    let key = exchange(&mut ctl, pc, 6, 2000);
    assert_eq!(pair(&mut ctl, &key, pc, 6, [3; 32], 2050).0, pair_result::OK);
    // A plain connection never starts the microphone in standby.
    let mut ev = Vec::new();
    ctl.on_datagram(&key.control().seal(HELLO, 6, 0, &[]), pc, 2100, &mut ev);
    assert!(ev.is_empty() && ctl.standby);
}

#[test]
fn existing_pairing_is_not_replaced_and_the_pc_is_told() {
    let mut ctl = standby_phone(Some(Pairing { secret: [1; 32], last_counter: 7, pc: None }));
    let other = addr("192.168.1.66:8126");
    let key = exchange(&mut ctl, other, 5, 1000);
    let (result, ev) = pair(&mut ctl, &key, other, 5, [2; 32], 1050);
    assert_eq!(result, pair_result::OTHER_PC);
    assert!(ev.iter().any(|e| matches!(e, Event::PairRequest)));
    assert_eq!(ctl.pair_request, Some(other.ip()));
    assert_eq!(ctl.pairing.as_ref().unwrap().secret, [1; 32]);
    // The user removes the old pairing on the phone.
    ctl.set_pairing(None);
    assert_eq!(pair(&mut ctl, &key, other, 5, [2; 32], 1100).0, pair_result::OK);
}

#[test]
fn both_sides_need_always_on() {
    let mut ctl = PhoneControl::new(None);
    let pc = addr("192.168.1.10:50000");
    // Started by hand, Always-On off on the phone: audio works, pairing and WAKE do not.
    let key = connect(&mut ctl, pc, 42, 1000);
    assert_eq!(pair(&mut ctl, &key, pc, 42, [3; 32], 1100).0, pair_result::ALWAYS_ON_OFF);
    assert!(ctl.pairing.is_none());
    ctl.set_pairing(Some(Pairing { secret: [3; 32], last_counter: 0, pc: None }));
    ctl.drop_peer();
    let wake = ControlKey::new(&[3; 32]).seal(WAKE, 9, 900, &KeyExchange::new().offer(FROM_PC, 9));
    let mut ev = Vec::new();
    ctl.on_datagram(&wake, pc, 9000, &mut ev);
    assert!(ev.is_empty());
    ctl.always_on = true;
    ctl.on_datagram(&wake, pc, 9100, &mut ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Woken(_))));
}

#[test]
fn link_reports_state_pause_and_unpair() {
    let secret = [3u8; 32];
    let mut ctl = standby_phone(Some(Pairing { secret, last_counter: 0, pc: None }));
    ctl.port = 9000;
    let k = ControlKey::new(&secret);
    let pc = addr("192.168.1.10:8126");
    let send = |ctl: &mut PhoneControl, counter: u64, flags: u8, now: u64| {
        let mut ev = Vec::new();
        ctl.on_datagram(&wire::seal_link(&k, LINK, 1, counter, LinkState { flags, port: 0 }), pc, now, &mut ev);
        let answer = replies(&ev).pop().map(|d| wire::open_link(&k, ANNOUNCE, &d).unwrap());
        (ev, answer)
    };
    let (ev, answer) = send(&mut ctl, 10, link::ALWAYS_ON, 1000);
    let (h, state) = answer.unwrap();
    assert_eq!((h.session, h.counter, state), (1, 10, LinkState { flags: link::ALWAYS_ON, port: 9000 }));
    assert!(ev.iter().any(|e| matches!(e, Event::PairingChanged(p) if p.pc == Some(pc.ip()))), "PC address is kept");
    assert!(no_audio(&ev), "LINK never starts the microphone");
    assert!(ctl.pc_present(2000) && !ctl.pc_present(1000 + LINK_VALID_MS));
    assert!(send(&mut ctl, 9, link::ALWAYS_ON, 1100).1.is_none(), "replay ignored");

    // Stopped by the user while a program records: WAKE is refused ...
    ctl.pause(1150);
    let demand = link::ALWAYS_ON | link::DEMAND;
    assert_eq!(send(&mut ctl, 11, demand, 1200).1.unwrap().1.flags, link::ALWAYS_ON | link::PAUSED);
    let wake = |c: u64| k.seal(WAKE, c, c, &KeyExchange::new().offer(FROM_PC, c));
    let mut ev = Vec::new();
    ctl.on_datagram(&wake(100), pc, 1300, &mut ev);
    assert!(ev.is_empty());
    // ... until the program has released the microphone.
    assert_eq!(send(&mut ctl, 12, link::ALWAYS_ON, 1400).1.unwrap().1.flags, link::ALWAYS_ON);
    ctl.on_datagram(&wake(101), pc, 1500, &mut ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Woken(_))));

    // Stopped while no PC was there: does not block a program that starts later.
    ctl.pause(2000);
    assert_eq!(send(&mut ctl, 13, demand, 60_000).1.unwrap().1.flags & link::PAUSED, 0);

    let (ev, _) = send(&mut ctl, 14, link::UNPAIR, 61_000);
    assert!(ev.iter().any(|e| matches!(e, Event::Unpaired)) && ctl.pairing.is_none());
}

#[test]
fn link_messages_are_encrypted_and_bound_to_their_direction() {
    let k = ControlKey::new(&[9; 32]);
    let state = LinkState { flags: link::ALWAYS_ON, port: 8125 };
    let a = wire::seal_link(&k, LINK, 1, 10, state);
    let b = wire::seal_link(&k, LINK, 1, 11, state);
    let payload = |d: &[u8]| d[wire::HEADER..d.len() - wire::TAG].to_vec();
    assert_ne!(payload(&a), payload(&b), "equal states look different on the wire");
    assert_eq!(wire::open_link(&k, LINK, &a).unwrap().1, state);
    assert!(wire::open_link(&k, ANNOUNCE, &a).is_none(), "reflected datagrams are rejected");
    for i in 0..a.len() {
        let mut bad = a.clone();
        bad[i] ^= 1;
        assert!(wire::open_link(&k, LINK, &bad).is_none(), "byte {i}");
    }
}

#[test]
fn pairing_wake_replay_and_standby() {
    let mut ctl = PhoneControl::new(None);
    ctl.always_on = true;
    let pc = addr("192.168.1.10:50000");
    let key = connect(&mut ctl, pc, 42, 1000);
    let secret = [3u8; 32];
    let masked = wire::pair_payload(&key, 42, 500, &secret);
    let mut ev = Vec::new();
    ctl.on_datagram(&key.control().seal(PAIR, 42, 500, &masked), pc, 1100, &mut ev);
    let pairing = ev.iter().find_map(|e| if let Event::PairingChanged(p) = e { Some(p.clone()) } else { None }).unwrap();
    assert_eq!(pairing, Pairing { secret, last_counter: 500, pc: Some(pc.ip()) });
    let ack = replies(&ev).pop().unwrap();
    assert_eq!(key.control().open(&ack).unwrap().0.kind, PAIR, "pairing acknowledged");

    // PC disconnects, phone goes to standby.
    ev.clear();
    ctl.on_datagram(&key.control().seal(STOP, 42, 0, &[]), pc, 1200, &mut ev);
    ctl.drop_peer();
    ctl.standby = true;
    ev.clear();
    let pk = ControlKey::new(&secret);
    let forged = ControlKey::new(&[4u8; 32]).seal(WAKE, 77, 501, &KeyExchange::new().offer(FROM_PC, 77));
    ctl.on_datagram(&forged, pc, 9000, &mut ev);
    assert!(ev.is_empty(), "WAKE with a wrong secret ignored");

    let exchange = KeyExchange::new();
    let wake = pk.seal(WAKE, 77, 501, &exchange.offer(FROM_PC, 77));
    ctl.on_datagram(&wake, pc, 9000, &mut ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Woken(_))), "paired WAKE wakes the phone");
    assert!(ctl.active(9001).is_some(), "audio starts without waiting for HELLO");
    assert!(!ctl.standby);
    let reply = replies(&ev).pop().unwrap();
    let session_key = SessionKey::new(&exchange.derive(&reply).unwrap());
    ev.clear();
    ctl.on_datagram(&wake, pc, 9150, &mut ev);
    assert_eq!(replies(&ev), vec![reply], "WAKE retry gets the same reply");
    assert!(!ev.iter().any(|e| matches!(e, Event::Woken(_))));
    ev.clear();
    ctl.on_datagram(&session_key.control().seal(HELLO, 77, 0, &[]), pc, 9200, &mut ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Active(_))), "HELLO continues the woken session");

    ctl.on_datagram(&session_key.control().seal(STOP, 77, 0, &[]), pc, 9300, &mut ev);
    ctl.drop_peer();
    ctl.standby = true;
    ev.clear();
    ctl.on_datagram(&wake, pc, 20000, &mut ev);
    assert!(ev.is_empty(), "replayed WAKE ignored");
    let older = pk.seal(WAKE, 78, 400, &KeyExchange::new().offer(FROM_PC, 78));
    ctl.on_datagram(&older, pc, 20000, &mut ev);
    assert!(ev.is_empty(), "older counter ignored");
}
