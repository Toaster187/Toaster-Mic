//! Lifecycle of the real PC receiver against the simulated phone (same
//! control logic as the Android engine). The audio device is simulated.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use toaster_core::phone::{pairing_id, Pairing, PcCommand};
use toaster_core::sim::{SimConfig, SimPhone};
use toaster_core::Playout;
use toaster_core::wire::link;
use toaster_windows::link::{Link, LinkConfig, LinkEvent, LinkStatus};
use toaster_windows::receiver::{Config, OutputFactory, Receiver, WakeConfig};

struct FakeDevice {
    stop: Arc<AtomicBool>,
    release: Option<Arc<AtomicBool>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for FakeDevice {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(r) = &self.release {
            // A slow driver: shutting down takes until the test releases it.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !r.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn device(release: Option<Arc<AtomicBool>>) -> OutputFactory {
    Box::new(move |playout: Arc<Mutex<Playout>>, _fault| {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = vec![0i16; 960];
            while !s.load(Ordering::Acquire) {
                playout.lock().unwrap().read(&mut buf);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(Box::new(FakeDevice { stop, release, thread: Some(thread) }) as Box<dyn Send>)
    })
}

fn config(phone: SocketAddr) -> Config {
    Config {
        host: Ipv4Addr::LOCALHOST,
        port: phone.port(),
        target_ms: 15,
        gain: 1.0,
        muted: false,
        wake: None,
        studio: Some(Box::new(toaster_dsp::Studio::new(toaster_dsp::NoiseLevel::Medium))),
        persistent: false,
    }
}

fn wait(timeout: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    ok()
}

#[test]
fn handshake_audio_nonblocking_disconnect_and_stop() {
    let phone = SimPhone::start(SimConfig { channels: 2, ..Default::default() }).unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let r = Receiver::start(config(phone.addr), device(Some(release.clone()))).unwrap();
    assert!(wait(Duration::from_secs(5), || r.connected()), "receiver completes encrypted handshake and gets audio");
    assert!(wait(Duration::from_secs(2), || r.snapshot().stats.received > 20));
    assert_eq!(r.channels(), 2);
    assert!(r.status().contains("Stereo"), "{}", r.status());

    let t = Instant::now();
    let done = r.shutdown();
    assert!(t.elapsed() < Duration::from_millis(100), "disconnect does not wait for a slow audio driver");
    assert!(!done.is_finished());
    release.store(true, Ordering::Release);
    assert!(wait(Duration::from_secs(3), || done.is_finished()), "output released exactly once");
    assert!(wait(Duration::from_secs(2), || phone.state.stopped.load(Ordering::Relaxed) >= 1), "disconnect sends STOP");
}

#[test]
fn rapid_connect_disconnect_cycles() {
    let phone = SimPhone::start(SimConfig::default()).unwrap();
    for _ in 0..20 {
        let r = Receiver::start(config(phone.addr), device(None)).unwrap();
        let _ = r.shutdown().join();
    }
    let r = Receiver::start(config(phone.addr), device(None)).unwrap();
    assert!(wait(Duration::from_secs(6), || r.connected()), "a new connection works after 20 cycles");
    let _ = r.shutdown().join();
}

struct TestLink {
    link: Link,
    events: Arc<Mutex<Vec<LinkEvent>>>,
}

impl TestLink {
    fn start(phone: SocketAddr, secret: [u8; 32], paired: bool, bind_port: u16) -> TestLink {
        Self::named(phone, secret, paired, bind_port, "Test-PC")
    }
    fn named(phone: SocketAddr, secret: [u8; 32], paired: bool, bind_port: u16, name: &str) -> TestLink {
        let SocketAddr::V4(phone) = phone else { unreachable!() };
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let link = Link::start(LinkConfig { phone, secret, bind_port, announce_counter: 0, paired, name: name.into() }, move |e| sink.lock().unwrap().push(e)).unwrap();
        TestLink { link, events }
    }
    fn reaches(&self, status: LinkStatus) -> bool {
        wait(Duration::from_secs(8), || self.link.status() == status)
    }
    fn saw(&self, event: LinkEvent) -> bool {
        wait(Duration::from_secs(3), || self.events.lock().unwrap().contains(&event))
    }
}

fn stored(phone: &SimPhone) -> Vec<Pairing> {
    phone.state.pairings.lock().unwrap().clone()
}

fn decide(phone: &SimPhone, command: PcCommand) {
    phone.state.commands.lock().unwrap().push(command);
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn always_on_phone(announce_port: u16) -> SimConfig {
    SimConfig { standby: true, always_on: true, announce_port, ..Default::default() }
}

fn wake_config(phone: SocketAddr, secret: [u8; 32], counter: u64) -> Config {
    let mut c = config(phone);
    c.wake = Some(WakeConfig { secret, counter });
    c.persistent = true;
    c
}

#[test]
fn first_contact_pairs_then_audio_runs_only_on_demand() {
    let secret = [9u8; 32];
    let phone = SimPhone::start(SimConfig { channels: 3, studio: true, fast_start_ms: 300, ..always_on_phone(free_port()) }).unwrap();
    let l = TestLink::start(phone.addr, secret, false, 0);
    assert!(l.reaches(LinkStatus::Ready), "both switches on: devices find each other: {:?}", l.link.status());
    assert!(l.saw(LinkEvent::Paired));
    assert_eq!(stored(&phone)[0].secret, secret);
    assert!(wait(Duration::from_secs(1), || stored(&phone)[0].name == "Test-PC"), "the phone knows the name of the PC");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(phone.state.packets.load(Ordering::Relaxed), 0, "no audio without demand");
    assert_eq!(phone.state.woken.load(Ordering::Relaxed), 0);

    // A manual connection does not start a phone that is only in standby.
    let r = Receiver::start(config(phone.addr), device(None)).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!r.connected());
    let _ = r.shutdown().join();

    for counter in [2_000u64, 4_000] {
        l.link.set_demand(true);
        assert!(wait(Duration::from_secs(2), || phone.state.pc_flags.load(Ordering::Relaxed) & link::DEMAND as u32 != 0));
        let r = Receiver::start(wake_config(phone.addr, secret, counter), device(None)).unwrap();
        assert!(wait(Duration::from_secs(3), || r.connected()), "paired WAKE starts audio");
        let first = r.first_audio_after_ms().unwrap();
        assert!(first < 500, "first audio after {first} ms (loopback)");
        assert!(wait(Duration::from_secs(2), || r.status().contains("Studio")), "{}", r.status());
        let _ = r.shutdown().join();
        l.link.set_demand(false);
        assert!(wait(Duration::from_secs(5), || phone.state.standby.load(Ordering::Acquire)), "phone returns to standby");
    }
    assert_eq!(phone.state.woken.load(Ordering::Relaxed), 2);

    let r = Receiver::start(wake_config(phone.addr, secret, 150), device(None)).unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!r.connected(), "WAKE with an old counter is rejected");
    let _ = r.shutdown().join();
}

#[test]
fn switches_on_both_sides_are_needed_and_reported() {
    let (secret, pc_port) = ([5u8; 32], free_port());
    let phone = SimPhone::start(always_on_phone(pc_port)).unwrap();
    let l = TestLink::start(phone.addr, secret, false, pc_port);
    assert_eq!(l.link.local_port(), pc_port);
    assert!(l.reaches(LinkStatus::Ready));

    phone.state.always_on.store(false, Ordering::Release);
    assert!(wait(Duration::from_secs(1), || l.link.status() == LinkStatus::PhoneOff), "phone reports its switch at once");
    let r = Receiver::start(wake_config(phone.addr, secret, 1_000), device(None)).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert!(!r.connected(), "Always-On off on the phone: no wake-up");
    let _ = r.shutdown().join();

    phone.state.always_on.store(true, Ordering::Release);
    assert!(wait(Duration::from_secs(1), || l.link.status() == LinkStatus::Ready));

    assert!(phone.state.pc_flags.load(Ordering::Relaxed) & link::ALWAYS_ON as u32 != 0);
    drop(l);
    assert!(wait(Duration::from_secs(2), || phone.state.pc_flags.load(Ordering::Relaxed) == 0), "PC reports its switch at once");
}

#[test]
fn phone_reports_changes_even_if_the_fixed_port_is_taken() {
    let taken = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let pc_port = taken.local_addr().unwrap().port();
    let phone = SimPhone::start(always_on_phone(pc_port)).unwrap();
    let l = TestLink::start(phone.addr, [7; 32], false, pc_port);
    assert_ne!(l.link.local_port(), pc_port);
    assert!(l.reaches(LinkStatus::Ready));
    phone.state.always_on.store(false, Ordering::Release);
    assert!(wait(Duration::from_secs(1), || l.link.status() == LinkStatus::PhoneOff));
    // Switched on again: a new process on the phone that does not know the port.
    let (port, pairings) = (phone.addr.port(), stored(&phone));
    drop(phone);
    let _phone = SimPhone::start(SimConfig { port, pairings, ..always_on_phone(pc_port) }).unwrap();
    assert!(l.reaches(LinkStatus::Ready));
}

#[test]
fn stop_on_the_phone_holds_until_the_program_releases_the_microphone() {
    let (secret, pc_port) = ([6u8; 32], free_port());
    let phone = SimPhone::start(always_on_phone(pc_port)).unwrap();
    let l = TestLink::start(phone.addr, secret, false, pc_port);
    assert!(l.reaches(LinkStatus::Ready));
    l.link.set_demand(true);
    let r = Receiver::start(wake_config(phone.addr, secret, 1_000), device(None)).unwrap();
    assert!(wait(Duration::from_secs(3), || r.connected()));
    phone.state.stop_pressed.store(true, Ordering::Release);
    assert!(l.reaches(LinkStatus::Paused));
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(phone.state.woken.load(Ordering::Relaxed), 1, "WAKE does not restart a stopped microphone");
    let _ = r.shutdown().join();
    l.link.set_demand(false);
    assert!(l.reaches(LinkStatus::Ready), "ready for the next program");
}

#[test]
fn a_second_pc_pairs_after_consent_on_the_phone() {
    let phone = SimPhone::start(always_on_phone(free_port())).unwrap();
    let first = TestLink::named(phone.addr, [1; 32], false, 0, "Büro");
    assert!(first.reaches(LinkStatus::Ready), "the first PC needs no tap");
    let second = TestLink::named(phone.addr, [2; 32], false, 0, "Zuhause");
    assert!(second.reaches(LinkStatus::Asking), "waiting is visible on the PC");
    let request = phone.state.request.lock().unwrap().clone().expect("the user is asked");
    assert_eq!((request.id, request.name.as_str()), (pairing_id(&[2; 32]), "Zuhause"));
    assert_eq!(stored(&phone).len(), 1);

    decide(&phone, PcCommand::Deny(request.id));
    assert!(second.reaches(LinkStatus::Denied));
    drop(second);
    let second = TestLink::named(phone.addr, [2; 32], false, 0, "Zuhause");
    assert!(second.reaches(LinkStatus::Asking), "switched off and on: asks again");
    decide(&phone, PcCommand::Allow(request.id));
    assert!(second.reaches(LinkStatus::Ready) && second.saw(LinkEvent::Paired), "pairs by itself afterwards");
    let names: Vec<String> = stored(&phone).into_iter().map(|p| p.name).collect();
    assert_eq!(names, ["Büro", "Zuhause"]);
    assert_eq!(first.link.status(), LinkStatus::Ready, "the first PC stays paired");
}

#[test]
fn the_pc_that_opened_the_microphone_last_gets_it() {
    let phone = SimPhone::start(SimConfig { pairings: vec![Pairing::new([1; 32]), Pairing::new([2; 32])], ..always_on_phone(free_port()) }).unwrap();
    let (a, b) = (TestLink::start(phone.addr, [1; 32], true, 0), TestLink::start(phone.addr, [2; 32], true, 0));
    assert!(a.reaches(LinkStatus::Ready) && b.reaches(LinkStatus::Ready));
    let active = |secret: [u8; 32]| wait(Duration::from_secs(3), || phone.state.active_pc.load(Ordering::Acquire) == pairing_id(&secret));

    a.link.set_demand(true);
    let ra = Receiver::start(wake_config(phone.addr, [1; 32], 1_000), device(None)).unwrap();
    assert!(wait(Duration::from_secs(3), || ra.connected()) && active([1; 32]));

    b.link.set_demand(true);
    let rb = Receiver::start(wake_config(phone.addr, [2; 32], 1_000), device(None)).unwrap();
    assert!(wait(Duration::from_secs(3), || rb.connected()) && active([2; 32]), "the newer program takes over");
    assert!(wait(Duration::from_secs(1), || a.link.status() == LinkStatus::Taken), "the first PC is told at once");
    // Its receiver keeps trying (the app would stop it): no ping-pong.
    std::thread::sleep(Duration::from_millis(4500));
    assert!(rb.connected() && !ra.connected());
    let _ = ra.shutdown().join();

    let _ = rb.shutdown().join();
    b.link.set_demand(false);
    assert!(a.reaches(LinkStatus::Ready), "free again: the first PC may continue");
    let ra = Receiver::start(wake_config(phone.addr, [1; 32], 5_000), device(None)).unwrap();
    assert!(wait(Duration::from_secs(3), || ra.connected()) && active([1; 32]));

    // B again; then "Verbinden" by hand on A counts as the newest demand.
    b.link.set_demand(true);
    let rb = Receiver::start(wake_config(phone.addr, [2; 32], 5_000), device(None)).unwrap();
    assert!(active([2; 32]) && a.reaches(LinkStatus::Taken));
    let _ = ra.shutdown().join();
    a.link.renew_demand();
    let ra = Receiver::start(wake_config(phone.addr, [1; 32], 9_000), device(None)).unwrap();
    assert!(wait(Duration::from_secs(3), || ra.connected()) && active([1; 32]));
    assert!(b.reaches(LinkStatus::Taken));
    let _ = (ra.shutdown().join(), rb.shutdown().join());
}

#[test]
fn a_pc_can_be_blocked_and_removed_on_the_phone() {
    let phone = SimPhone::start(SimConfig { pairings: vec![Pairing::new([1; 32]), Pairing::new([2; 32])], ..always_on_phone(free_port()) }).unwrap();
    let (a, b) = (TestLink::start(phone.addr, [1; 32], true, 0), TestLink::start(phone.addr, [2; 32], true, 0));
    assert!(a.reaches(LinkStatus::Ready) && b.reaches(LinkStatus::Ready));
    a.link.set_demand(true);
    let r = Receiver::start(wake_config(phone.addr, [1; 32], 1_000), device(None)).unwrap();
    assert!(wait(Duration::from_secs(3), || r.connected()));

    let id = pairing_id(&[1; 32]);
    decide(&phone, PcCommand::Block(id, true));
    assert!(wait(Duration::from_secs(1), || a.link.status() == LinkStatus::Blocked));
    assert!(wait(Duration::from_secs(4), || !r.connected() && phone.state.standby.load(Ordering::Acquire)), "a running transmission ends");
    assert_eq!(b.link.status(), LinkStatus::Ready);
    decide(&phone, PcCommand::Block(id, false));
    assert!(wait(Duration::from_secs(3), || r.connected()), "allowed again");
    let _ = r.shutdown().join();

    decide(&phone, PcCommand::Remove(id));
    assert!(a.saw(LinkEvent::Unpaired));
    assert_eq!(stored(&phone).iter().map(|p| p.secret).collect::<Vec<_>>(), [[2; 32]]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(b.link.status(), LinkStatus::Ready);
}

#[test]
fn unpairing_reaches_the_other_side() {
    let (secret, pc_port) = ([8u8; 32], free_port());
    let phone = SimPhone::start(always_on_phone(pc_port)).unwrap();
    let l = TestLink::start(phone.addr, secret, false, pc_port);
    assert!(l.reaches(LinkStatus::Ready));
    decide(&phone, PcCommand::Remove(pairing_id(&secret)));
    assert!(l.saw(LinkEvent::Unpaired));
    drop(l);

    // The PC starts over with a new secret, like the app does.
    let secret = [18u8; 32];

    let l = TestLink::start(phone.addr, secret, false, pc_port);
    assert!(l.reaches(LinkStatus::Asking), "not without the user after a removal");
    decide(&phone, PcCommand::Allow(pairing_id(&secret)));
    assert!(l.reaches(LinkStatus::Ready), "can be paired again");
    drop(l);
    let SocketAddr::V4(addr) = phone.addr else { unreachable!() };
    toaster_windows::link::send_unpair(addr, &secret);
    assert!(wait(Duration::from_secs(2), || stored(&phone).is_empty()));
}

#[test]
fn reconnects_by_itself_after_restarts_on_either_side() {
    let (secret, pc_port) = ([4u8; 32], free_port());
    let phone = SimPhone::start(always_on_phone(pc_port)).unwrap();
    let port = phone.addr.port();
    let l = TestLink::start(phone.addr, secret, false, pc_port);
    assert!(l.reaches(LinkStatus::Ready));
    let known = stored(&phone);
    drop(phone);
    // PC restarts while the phone is away; "paired" comes from its settings.
    drop(l);
    let l = TestLink::start(format!("127.0.0.1:{port}").parse().unwrap(), secret, true, pc_port);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(l.link.status(), LinkStatus::Unreachable);
    let phone = SimPhone::start(SimConfig { port, pairings: known, ..always_on_phone(pc_port) }).unwrap();
    assert!(wait(Duration::from_secs(2), || l.link.status() == LinkStatus::Ready), "phone is back");
    drop(phone);
    // The app was reinstalled: the phone forgot the pairing.
    let phone = SimPhone::start(SimConfig { port, ..always_on_phone(pc_port) }).unwrap();
    l.link.set_demand(true);
    assert!(wait(Duration::from_secs(12), || !stored(&phone).is_empty()), "pairs again without a tap");
    assert!(l.reaches(LinkStatus::Ready));
}

#[test]
fn phone_with_a_new_address_reports_itself() {
    let (secret, pc_port) = ([3u8; 32], free_port());
    let dead: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let l = TestLink::start(dead, secret, true, pc_port);
    let pairing = Pairing { pc: Some(Ipv4Addr::LOCALHOST.into()), ..Pairing::new(secret) };
    let phone = SimPhone::start(SimConfig { pairings: vec![pairing], ..always_on_phone(pc_port) }).unwrap();
    let SocketAddr::V4(addr) = phone.addr else { unreachable!() };
    assert!(l.reaches(LinkStatus::Ready));
    assert!(l.saw(LinkEvent::Address(addr)));
    assert_eq!(l.link.phone(), addr);
}

#[test]
fn persistent_receiver_follows_a_new_phone_address() {
    let phone = SimPhone::start(SimConfig::default()).unwrap();
    // Start against an address where nothing answers (old IP / port).
    let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut c = config(dead.local_addr().unwrap());
    c.persistent = true;
    let r = Receiver::start(c, device(None)).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert!(!r.connected());
    let std::net::SocketAddr::V4(target) = phone.addr else { unreachable!() };
    r.set_phone(target);
    assert!(wait(Duration::from_secs(4), || r.connected()), "switches to the new address without reconnecting: {}", r.status());
    assert_eq!(r.phone(), target);
    let _ = r.shutdown().join();
}

#[test]
fn persistent_wake_keeps_trying_until_the_phone_appears() {
    let secret = [6u8; 32];
    // Reserve a port, then start the phone there only after the PC began waking.
    let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut c = config(addr);
    c.wake = Some(WakeConfig { secret, counter: 1_000 });
    c.persistent = true;
    let r = Receiver::start(c, device(None)).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let phone = SimPhone::start(SimConfig { port, standby: true, always_on: true, pairings: vec![Pairing::new(secret)], ..Default::default() }).unwrap();
    assert!(wait(Duration::from_secs(4), || r.connected()), "late phone is woken: {}", r.status());
    assert!(phone.state.woken.load(Ordering::Relaxed) >= 1);
    assert!(r.next_wake_counter().unwrap() > 1_000, "counters advance");
    let _ = r.shutdown().join();
}
