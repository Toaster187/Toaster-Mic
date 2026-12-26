use std::net::SocketAddr;

use toaster_core::keyx::{self, KeyExchange, FROM_PC, FROM_PHONE};
use toaster_core::phone::{pairing_id, Event, Pairing, PcCommand, PhoneControl, LINK_VALID_MS};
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
    let mut ctl = PhoneControl::new(Vec::new());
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
    let mut ctl = PhoneControl::new(Vec::new());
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

const NAME: &str = "BÜRO-PC";

fn pair(ctl: &mut PhoneControl, key: &SessionKey, from: SocketAddr, session: u64, secret: [u8; 32], now: u64) -> (u8, Vec<Event>) {
    let mut ev = Vec::new();
    ctl.on_datagram(&wire::seal_pair(key, session, 500, &secret, NAME), from, now, &mut ev);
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

fn standby_phone(pairings: &[[u8; 32]]) -> PhoneControl {
    let mut ctl = PhoneControl::new(pairings.iter().map(|s| Pairing::new(*s)).collect());
    ctl.standby = true;
    ctl.always_on = true;
    ctl
}

fn no_audio(ev: &[Event]) -> bool {
    !ev.iter().any(|e| matches!(e, Event::Woken(_) | Event::Active(_)))
}

#[test]
fn first_contact_pairs_in_standby_without_starting_the_microphone() {
    let mut ctl = standby_phone(&[]);
    let pc = addr("192.168.1.10:8126");
    let key = exchange(&mut ctl, pc, 5, 1000);
    let (result, ev) = pair(&mut ctl, &key, pc, 5, [3; 32], 1050);
    assert_eq!(result, pair_result::OK);
    assert!(no_audio(&ev) && ctl.standby);
    assert_eq!(ctl.pairings(), [Pairing { secret: [3; 32], last_counter: 500, pc: Some(pc.ip()), name: NAME.into(), blocked: false }]);
    // The answer got lost: the PC repeats everything and gets OK again.
    let key = exchange(&mut ctl, pc, 6, 2000);
    assert_eq!(pair(&mut ctl, &key, pc, 6, [3; 32], 2050).0, pair_result::OK);
    // A plain connection never starts the microphone in standby.
    let mut ev = Vec::new();
    ctl.on_datagram(&key.control().seal(HELLO, 6, 0, &[]), pc, 2100, &mut ev);
    assert!(ev.is_empty() && ctl.standby);
}

#[test]
fn further_pcs_need_the_users_consent() {
    let mut ctl = standby_phone(&[[1; 32]]);
    let (second, third) = (addr("192.168.1.66:8126"), addr("192.168.1.77:8126"));
    let (id2, id3) = (pairing_id(&[2; 32]), pairing_id(&[3; 32]));
    let mut ev = Vec::new();
    let key2 = exchange(&mut ctl, second, 5, 1000);
    assert_eq!(pair(&mut ctl, &key2, second, 5, [2; 32], 1050).0, pair_result::ASK);
    let r = ctl.request.clone().expect("the user is asked");
    assert_eq!((r.id, r.name.as_str(), r.ip), (id2, NAME, second.ip()));
    assert_eq!(ctl.pcs.len(), 1, "nothing is stored without consent");

    // A third PC does not push the open question away.
    let key3 = exchange(&mut ctl, third, 6, 2000);
    assert_eq!(pair(&mut ctl, &key3, third, 6, [3; 32], 2050).0, pair_result::ASK);
    assert_eq!(ctl.request.as_ref().unwrap().id, id2);

    ctl.command(PcCommand::Allow(id3), &mut ev);
    assert_eq!(ctl.pcs.len(), 1, "an answer to another question has no effect");
    ctl.command(PcCommand::Allow(id2), &mut ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Save)) && ctl.request.is_none());
    let key2 = exchange(&mut ctl, second, 5, 3000);
    assert_eq!(pair(&mut ctl, &key2, second, 5, [2; 32], 3050).0, pair_result::OK);

    // Declined: no further question until Always-On is switched on anew there.
    let key3 = exchange(&mut ctl, third, 6, 4000);
    pair(&mut ctl, &key3, third, 6, [3; 32], 4050);
    ctl.command(PcCommand::Deny(id3), &mut ev);
    assert_eq!(pair(&mut ctl, &key3, third, 6, [3; 32], 4100).0, pair_result::DENIED);
    assert!(ctl.request.is_none());
    let key3 = exchange(&mut ctl, third, 7, 5000);
    assert_eq!(pair(&mut ctl, &key3, third, 7, [3; 32], 5050).0, pair_result::ASK);
    assert!(ctl.request.is_some());
    assert_eq!(ctl.pcs.len(), 2);
}

#[test]
fn a_removed_pc_never_comes_back_by_itself() {
    let mut ctl = standby_phone(&[[1; 32]]);
    let pc = addr("192.168.1.10:8126");
    let mut ev = Vec::new();
    ctl.pcs[0].pairing.pc = Some(pc.ip());
    ctl.command(PcCommand::Remove(pairing_id(&[1; 32])), &mut ev);
    let (_, state) = wire::open_link(&ControlKey::new(&[1; 32]), ANNOUNCE, &replies(&ev)[0]).unwrap();
    assert_eq!(state.flags, link::UNPAIR, "the PC is told");
    assert!(ctl.pcs.is_empty());
    // It was switched off meanwhile and asks again: although it would now be
    // the first PC, the user decides.
    let key = exchange(&mut ctl, pc, 5, 1000);
    assert_eq!(pair(&mut ctl, &key, pc, 5, [1; 32], 1050).0, pair_result::ASK);
    // The same with a new secret (Always-On switched on again there).
    let mut again = standby_phone(&[]);
    again.removed = ctl.removed.clone();
    let new_key = exchange(&mut again, pc, 6, 1000);
    assert_eq!(pair(&mut again, &new_key, pc, 6, [3; 32], 1050).0, pair_result::ASK);
    assert!(again.pcs.is_empty());
    ctl.command(PcCommand::Allow(pairing_id(&[1; 32])), &mut ev);
    assert!(ctl.pcs.len() == 1 && ctl.removed.is_empty());
}

/// Two paired PCs with their link and wake messages.
struct TwoPcs {
    ctl: PhoneControl,
    counter: u64,
}

const A: usize = 0;
const B: usize = 1;

impl TwoPcs {
    fn new() -> TwoPcs {
        TwoPcs { ctl: standby_phone(&[[1; 32], [2; 32]]), counter: 1000 }
    }
    fn secret(pc: usize) -> [u8; 32] {
        [pc as u8 + 1; 32]
    }
    fn id(pc: usize) -> u32 {
        pairing_id(&Self::secret(pc))
    }
    fn addr(pc: usize) -> SocketAddr {
        addr(["192.168.1.10:8126", "192.168.1.20:8126"][pc])
    }
    /// Reports the demand; returns the flags of the phone's answer.
    fn link(&mut self, pc: usize, demand: bool, now: u64) -> u8 {
        self.counter += 1;
        let k = ControlKey::new(&Self::secret(pc));
        let flags = link::ALWAYS_ON | if demand { link::DEMAND } else { 0 };
        let mut ev = Vec::new();
        self.ctl.on_datagram(&wire::seal_link(&k, LINK, 1, self.counter, LinkState { flags, ..Default::default() }), Self::addr(pc), now, &mut ev);
        wire::open_link(&k, ANNOUNCE, &replies(&ev).pop().unwrap()).unwrap().1.flags
    }
    fn wake(&mut self, pc: usize, now: u64) -> Vec<Event> {
        self.counter += 1;
        let k = ControlKey::new(&Self::secret(pc));
        let mut ev = Vec::new();
        let offer = KeyExchange::new().offer(FROM_PC, self.counter);
        self.ctl.on_datagram(&k.seal(WAKE, self.counter, self.counter, &offer), Self::addr(pc), now, &mut ev);
        ev
    }
    fn active(&self, now: u64) -> Option<usize> {
        let id = self.ctl.active(now)?.pairing?;
        (0..2).find(|pc| Self::id(*pc) == id)
    }
    /// Flags of the unsolicited ANNOUNCE for this PC.
    fn told(pc: usize, ev: &[Event]) -> Option<u8> {
        let k = ControlKey::new(&Self::secret(pc));
        replies(ev).iter().rev().find_map(|d| wire::open_link(&k, ANNOUNCE, d)).map(|(_, s)| s.flags)
    }
}

#[test]
fn the_newest_demand_gets_the_microphone_without_ping_pong() {
    let mut t = TwoPcs::new();
    t.link(A, true, 1000);
    t.wake(A, 1010);
    assert_eq!(t.active(1020), Some(A));
    assert!(t.wake(B, 1100).is_empty(), "without a program B does not take over");

    t.link(B, true, 1200);
    let ev = t.wake(B, 1210);
    assert_eq!(t.active(1220), Some(B));
    assert!(TwoPcs::told(A, &ev).unwrap() & link::TAKEN != 0, "A is told at once");
    assert_eq!(TwoPcs::told(B, &ev).unwrap() & link::TAKEN, 0);
    for now in [1300, 1500, 2500] {
        assert!(t.wake(A, now).is_empty(), "A does not take it back");
    }
    assert!(t.link(A, true, 2600) & link::TAKEN != 0);

    // B is done: A, whose program still runs, gets it back.
    let mut ev = Vec::new();
    t.ctl.poll(1210 + 3500, &mut ev);
    assert_eq!(TwoPcs::told(A, &ev).unwrap() & link::TAKEN, 0);
    t.link(B, false, 4800);
    t.wake(A, 4900);
    assert_eq!(t.active(4910), Some(A));

    // B again, then a new program on A: A is the newest now.
    t.link(B, true, 5000);
    t.wake(B, 5010);
    assert_eq!(t.active(5020), Some(B));
    t.link(A, false, 5100);
    t.link(A, true, 5200);
    t.wake(A, 5210);
    assert_eq!(t.active(5220), Some(A));
}

#[test]
fn a_blocked_pc_stays_paired_but_cannot_start_the_microphone() {
    let mut t = TwoPcs::new();
    let mut ev = Vec::new();
    t.link(A, true, 1000);
    t.wake(A, 1010);
    t.ctl.command(PcCommand::Block(TwoPcs::id(A), true), &mut ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Stopped)) && t.active(1100).is_none(), "ends a running transmission");
    assert!(TwoPcs::told(A, &ev).unwrap() & link::BLOCKED != 0);
    assert!(t.wake(A, 1200).is_empty());
    t.link(B, true, 1300);
    t.wake(B, 1310);
    assert_eq!(t.active(1320), Some(B), "the other PC is not affected");
    t.ctl.command(PcCommand::Block(TwoPcs::id(B), true), &mut ev);
    t.ctl.command(PcCommand::Block(TwoPcs::id(A), false), &mut ev);
    assert_eq!(t.link(A, true, 1400) & link::BLOCKED, 0);
    t.wake(A, 1410);
    assert_eq!(t.active(1420), Some(A));
}

#[test]
fn stop_on_the_phone_holds_for_all_pcs_until_their_programs_end() {
    let mut t = TwoPcs::new();
    t.link(A, true, 1000);
    t.link(B, true, 1000);
    t.ctl.pause(1100);
    assert!(t.link(A, true, 1200) & link::PAUSED != 0 && t.link(B, true, 1200) & link::PAUSED != 0);
    assert!(t.wake(A, 1300).is_empty() && t.wake(B, 1300).is_empty());
    assert_eq!(t.link(B, false, 1400) & link::PAUSED, 0);
    assert!(t.wake(A, 1500).is_empty(), "A's program still runs");
    t.link(B, true, 1600);
    t.wake(B, 1610);
    assert_eq!(t.active(1620), Some(B));
}

#[test]
fn a_pc_can_pair_while_another_one_uses_the_microphone() {
    let mut ctl = PhoneControl::new(vec![Pairing::new([1; 32])]);
    ctl.always_on = true;
    let (pc, other) = (addr("192.168.1.10:50000"), addr("192.168.1.20:8126"));
    connect(&mut ctl, pc, 42, 1000);
    let key = exchange(&mut ctl, other, 5, 1500);
    assert_eq!(pair(&mut ctl, &key, other, 5, [2; 32], 1550).0, pair_result::ASK);
    let mut ev = Vec::new();
    ctl.on_datagram(&key.control().seal(HELLO, 5, 0, &[]), other, 1600, &mut ev);
    assert!(ev.is_empty(), "but it cannot take the connection over");
    assert_eq!(ctl.active(1700).unwrap().addr, pc);
}

#[test]
fn names_reach_the_phone_and_old_versions_still_fit() {
    let mut ctl = standby_phone(&[[1; 32]]);
    let (k, pc) = (ControlKey::new(&[1; 32]), addr("192.168.1.10:8126"));
    let state = LinkState { flags: link::ALWAYS_ON, ..Default::default() };
    let mut ev = Vec::new();
    // 0.5.2 sends four bytes without a name.
    ctl.on_datagram(&wire::seal_link(&k, LINK, 1, 10, state), pc, 1000, &mut ev);
    assert!(wire::open_link(&k, ANNOUNCE, &replies(&ev)[0]).unwrap().1.names);
    let long = "Ä".repeat(60);
    let d = wire::seal_link_named(&k, LINK, 1, 11, state, &long);
    assert!(!d.windows(4).any(|w| w == "ÄÄ".as_bytes()), "the name is not readable on the wire");
    ctl.on_datagram(&d, pc, 1100, &mut ev);
    assert_eq!(ctl.pcs[0].pairing.name, "Ä".repeat(24), "cut at a character");
    assert_eq!(wire::clean_name(" a\u{7}\nb "), "ab");
}

#[test]
fn both_sides_need_always_on() {
    let mut ctl = PhoneControl::new(Vec::new());
    let pc = addr("192.168.1.10:50000");
    // Started by hand, Always-On off on the phone: audio works, pairing and WAKE do not.
    let key = connect(&mut ctl, pc, 42, 1000);
    assert_eq!(pair(&mut ctl, &key, pc, 42, [3; 32], 1100).0, pair_result::ALWAYS_ON_OFF);
    assert!(ctl.pcs.is_empty());
    let mut ctl = PhoneControl::new(vec![Pairing::new([3; 32])]);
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
    let mut ctl = standby_phone(&[secret]);
    ctl.port = 9000;
    let k = ControlKey::new(&secret);
    let pc = addr("192.168.1.10:8126");
    let send = |ctl: &mut PhoneControl, counter: u64, flags: u8, now: u64| {
        let mut ev = Vec::new();
        ctl.on_datagram(&wire::seal_link(&k, LINK, 1, counter, LinkState { flags, ..Default::default() }), pc, now, &mut ev);
        let answer = replies(&ev).pop().map(|d| wire::open_link(&k, ANNOUNCE, &d).unwrap());
        (ev, answer)
    };
    let (ev, answer) = send(&mut ctl, 10, link::ALWAYS_ON, 1000);
    let (h, state) = answer.unwrap();
    assert_eq!((h.session, h.counter, state), (1, 10, LinkState { flags: link::ALWAYS_ON, port: 9000, names: true }));
    assert!(ev.iter().any(|e| matches!(e, Event::Save)) && ctl.pcs[0].pairing.pc == Some(pc.ip()), "PC address is kept");
    assert!(no_audio(&ev), "LINK never starts the microphone");
    assert!(ctl.pcs[0].present(2000) && !ctl.pcs[0].present(1000 + LINK_VALID_MS));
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
    assert!(ev.iter().any(|e| matches!(e, Event::Save)) && ctl.pcs.is_empty());
}

#[test]
fn link_messages_are_encrypted_and_bound_to_their_direction() {
    let k = ControlKey::new(&[9; 32]);
    let state = LinkState { flags: link::ALWAYS_ON, port: 8125, names: false };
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
    let mut ctl = PhoneControl::new(Vec::new());
    ctl.always_on = true;
    let pc = addr("192.168.1.10:50000");
    let key = connect(&mut ctl, pc, 42, 1000);
    let secret = [3u8; 32];
    let mut ev = Vec::new();
    ctl.on_datagram(&wire::seal_pair(&key, 42, 500, &secret, ""), pc, 1100, &mut ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Save)));
    assert_eq!(ctl.pairings(), [Pairing { last_counter: 500, pc: Some(pc.ip()), ..Pairing::new(secret) }]);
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
