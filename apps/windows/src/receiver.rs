//! Network side of the PC: key exchange, heartbeat, authenticated audio
//! reception into the jitter buffer, optional Always-On wake-up. Pairing and
//! presence are handled by [`crate::link`].
//! Platform independent; the audio output is injected as a factory.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use toaster_core::keyx::{self, KeyExchange, FROM_PC, FROM_PHONE};
use toaster_core::wire::{self, flags, AUDIO, HELLO, STOP, WAKE};
use toaster_core::{now_ms, AudioPacket, ConnectionLease, ControlKey, Playout, Processor, Profile, SessionKey, Stats};

pub type FaultSink = Arc<dyn Fn(String) + Send + Sync>;
/// Starts the audio output that drains the playout. Dropping the returned
/// value stops it (may block while the driver shuts down).
pub type OutputFactory = Box<dyn FnOnce(Arc<Mutex<Playout>>, FaultSink) -> std::io::Result<Box<dyn Send>> + Send>;

#[derive(Clone)]
pub struct WakeConfig {
    pub secret: [u8; 32],
    /// First counter of a block reserved for this wake-up.
    pub counter: u64,
}

pub struct Config {
    pub host: Ipv4Addr,
    pub port: u16,
    pub target_ms: u32,
    pub gain: f32,
    pub muted: bool,
    /// Wake a paired phone from standby instead of plain offers.
    pub wake: Option<WakeConfig>,
    pub studio: Option<Box<dyn Processor>>,
    /// Always-On: never give up, and look for the paired phone by broadcast
    /// when it stopped answering at its last address (new IP).
    pub persistent: bool,
}

struct Shared {
    playout: Arc<Mutex<Playout>>,
    stop: AtomicBool,
    lease: ConnectionLease,
    last_audio: AtomicU64,
    channels: AtomicU8,
    flags: AtomicU8,
    fault: Mutex<Option<String>>,
    key: Mutex<Option<SessionKey>>,
    session: u64,
    first_audio_ms: AtomicU64,
    started_ms: u64,
    /// Current address of the phone; follows ANNOUNCE, search replies and the user.
    phone: Mutex<SocketAddrV4>,
    /// Last WAKE counter sent (0: none).
    wake_counter: AtomicU64,
    /// Since when no audio arrives (0 while connected).
    lost_since: AtomicU64,
    /// Send offers / WAKE right away (new address).
    kick: AtomicBool,
    persistent: bool,
}

pub struct Receiver {
    shared: Arc<Shared>,
    socket: UdpSocket,
    thread: Option<JoinHandle<()>>,
    output: Option<Box<dyn Send>>,
    pub woke: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Snapshot {
    pub stats: Stats,
    pub target_ms: u32,
    pub trimmed_ms: u32,
    pub peak: i32,
    pub silent_frames: u64,
    pub studio: bool,
}

impl Receiver {
    pub fn start(mut config: Config, output: OutputFactory) -> std::io::Result<Receiver> {
        // Not connected: NATs (e.g. the Android emulator) may answer from
        // another port. Datagrams are filtered by the phone's address and all
        // audio/control is authenticated with the session key anyway.
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))?;
        let phone = SocketAddrV4::new(config.host, config.port);
        let mut playout = Playout::new(config.target_ms, true, config.studio.take());
        playout.gain = config.gain;
        playout.muted = config.muted;
        let shared = Arc::new(Shared {
            playout: Arc::new(Mutex::new(playout)),
            stop: AtomicBool::new(false),
            lease: ConnectionLease::new(Duration::from_secs(3)),
            last_audio: AtomicU64::new(0),
            channels: AtomicU8::new(0),
            flags: AtomicU8::new(0),
            fault: Mutex::new(None),
            key: Mutex::new(None),
            session: toaster_core::random_u64(),
            first_audio_ms: AtomicU64::new(0),
            started_ms: now_ms(),
            phone: Mutex::new(phone),
            wake_counter: AtomicU64::new(0),
            lost_since: AtomicU64::new(now_ms()),
            kick: AtomicBool::new(false),
            persistent: config.persistent,
        });
        let fault: FaultSink = {
            let shared = shared.clone();
            Arc::new(move |m| *shared.fault.lock().unwrap() = Some(format!("Audioausgabe: {m}")))
        };
        let output = output(shared.playout.clone(), fault)?;
        let net_socket = socket.try_clone()?;
        let woke = config.wake.is_some();
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("toaster-net".into())
                .spawn(move || network(shared, net_socket, config.wake))?
        };
        Ok(Receiver { shared, socket, thread: Some(thread), output: Some(output), woke })
    }

    /// Address the receiver currently talks to.
    pub fn phone(&self) -> SocketAddrV4 {
        *self.shared.phone.lock().unwrap()
    }

    /// Talk to the phone at a new address from now on (no reconnect needed).
    pub fn set_phone(&self, addr: SocketAddrV4) {
        let mut phone = self.shared.phone.lock().unwrap();
        if *phone != addr {
            *phone = addr;
            if !self.shared.lease.is_active() {
                self.shared.lost_since.store(now_ms(), Ordering::Release);
            }
            self.shared.kick.store(true, Ordering::Release);
        }
    }

    /// First WAKE counter that has not been used yet (persist it).
    pub fn next_wake_counter(&self) -> Option<u64> {
        match self.shared.wake_counter.load(Ordering::Acquire) {
            0 => None,
            c => Some(c + 1),
        }
    }

    /// The network or the audio output failed; the receiver must be restarted.
    pub fn failed(&self) -> bool {
        self.shared.fault.lock().unwrap().is_some()
    }

    /// Milliseconds without audio (0 while connected).
    pub fn lost_for_ms(&self) -> u64 {
        match self.shared.lost_since.load(Ordering::Acquire) {
            0 => 0,
            t => now_ms().saturating_sub(t),
        }
    }

    pub fn connected(&self) -> bool {
        self.shared.fault.lock().unwrap().is_none() && self.shared.lease.is_active()
    }

    pub fn channels(&self) -> u8 {
        self.shared.channels.load(Ordering::Relaxed)
    }

    /// Milliseconds from start until the first audio packet, if any.
    pub fn first_audio_after_ms(&self) -> Option<u64> {
        match self.shared.first_audio_ms.load(Ordering::Acquire) {
            0 => None,
            t => Some(t.saturating_sub(self.shared.started_ms)),
        }
    }

    pub fn status(&self) -> String {
        if let Some(f) = self.shared.fault.lock().unwrap().clone() {
            return f;
        }
        let flags_now = self.shared.flags.load(Ordering::Relaxed);
        let unreachable = self.lost_for_ms() >= 10_000;
        if self.shared.last_audio.load(Ordering::Relaxed) == 0 {
            return match (unreachable, self.woke) {
                (false, true) => "Wecke Handy …".into(),
                (false, false) => "Warte auf Handy …".into(),
                (true, true) => format!("Handy unter {} nicht erreichbar · suche weiter …", self.phone().ip()),
                (true, false) => format!("Keine Antwort von {} · Handy-IP prüfen oder am Handy „Mikrofon starten“", self.phone().ip()),
            };
        }
        if !self.connected() {
            return if unreachable { format!("Verbindung verloren · suche Handy ({}) …", self.phone().ip()) } else { "Verbinde erneut …".into() };
        }
        if flags_now & flags::MUTED != 0 {
            return "Verbunden · Handy stumm".into();
        }
        let mode = match (self.channels(), flags_now & flags::STUDIO != 0) {
            (_, true) if flags_now & flags::FAST_START != 0 => "Studio · Schnellstart",
            (_, true) => "Studio",
            (1, _) => "Mono",
            _ => "Stereo",
        };
        format!("Verbunden · {mode}")
    }

    pub fn snapshot(&self) -> Snapshot {
        let p = self.shared.playout.lock().unwrap();
        Snapshot {
            stats: p.jitter.stats(),
            target_ms: p.jitter.target_ms(),
            trimmed_ms: p.jitter.trimmed_ms(),
            peak: p.peak(),
            silent_frames: p.silent_frames,
            studio: p.studio_active(),
        }
    }

    pub fn set_gain(&self, gain: f32) {
        self.shared.playout.lock().unwrap().gain = gain;
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.playout.lock().unwrap().muted = muted;
    }

    /// Non-blocking disconnect: STOP is sent immediately, network thread and
    /// audio output are released on a background thread.
    pub fn shutdown(mut self) -> JoinHandle<()> {
        self.shared.playout.lock().unwrap().muted = true;
        self.shared.lease.clear();
        self.shared.stop.store(true, Ordering::Release);
        if let Some(key) = self.shared.key.lock().unwrap().clone() {
            let _ = self.socket.send_to(&key.control().seal(STOP, self.shared.session, 0, &[]), self.phone());
        }
        let thread = self.thread.take();
        let output = self.output.take();
        std::thread::spawn(move || {
            if let Some(t) = thread {
                let _ = t.join();
            }
            drop(output);
        })
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.shared.stop.store(true, Ordering::Release);
        }
    }
}

/// WAKE repetition right after a connection was lost or started.
const WAKE_FAST_MS: u64 = 150;
const WAKE_FAST_WINDOW_MS: u64 = 10_000;
/// Slow keep-trying interval afterwards (Always-On never gives up).
const RETRY_MS: u64 = 1000;
/// Look for a phone with a new address after this long without audio.
const SEARCH_AFTER_MS: u64 = 3_000;
const SEARCH_INTERVAL_MS: u64 = 5_000;

/// Broadcast targets for the search: limited broadcast and the /24
/// broadcast of the last known address (Windows sends 255.255.255.255 on
/// one adapter only).
pub(crate) fn search_targets(phone: SocketAddrV4) -> Vec<SocketAddrV4> {
    let mut t = vec![SocketAddrV4::new(Ipv4Addr::BROADCAST, phone.port())];
    let o = phone.ip().octets();
    if phone.ip().is_private() && o[3] != 255 {
        t.push(SocketAddrV4::new(Ipv4Addr::new(o[0], o[1], o[2], 255), phone.port()));
    }
    t
}

fn network(shared: Arc<Shared>, socket: UdpSocket, wake: Option<WakeConfig>) {
    let exchange = KeyExchange::new();
    let session = shared.session;
    let offer = exchange.offer(FROM_PC, session);
    let wake_key = wake.as_ref().map(|w| ControlKey::new(&w.secret));
    let mut wake_counter = wake.as_ref().map_or(0, |w| w.counter);
    let mut send_wake = |to: SocketAddrV4| {
        if let Some(wk) = &wake_key {
            let _ = socket.send_to(&wk.seal(WAKE, session, wake_counter, &offer), to);
            shared.wake_counter.store(wake_counter, Ordering::Release);
            wake_counter += 1;
        }
    };
    if shared.persistent {
        let _ = socket.set_broadcast(true);
    }
    let (mut next_wake, mut next_offer, mut next_beat, mut next_search) = (0u64, 0u64, 0u64, 0u64);
    let mut timeout = Duration::ZERO;
    let mut buf = vec![0u8; 2048];

    while !shared.stop.load(Ordering::Acquire) {
        let now = now_ms();
        if shared.kick.swap(false, Ordering::AcqRel) {
            (next_wake, next_offer, next_search) = (0, 0, now + SEARCH_AFTER_MS);
        }
        let mut phone = *shared.phone.lock().unwrap();
        let key = shared.key.lock().unwrap().clone();
        let connected = shared.lease.is_active_at(now);
        let lost_since = shared.lost_since.load(Ordering::Acquire);
        if connected && lost_since != 0 {
            shared.lost_since.store(0, Ordering::Release);
        } else if !connected && lost_since == 0 {
            shared.lost_since.store(now, Ordering::Release);
            (next_wake, next_search) = (0, now + SEARCH_AFTER_MS);
        }
        let lost_for = if connected { 0 } else { now.saturating_sub(shared.lost_since.load(Ordering::Acquire)) };
        let fast = wake_key.is_some() && !connected && lost_for < WAKE_FAST_WINDOW_MS;
        if !connected {
            // WAKE first: a paired phone in standby only reacts to it; the
            // offer right after gets the same reply from an awake phone.
            if wake_key.is_some() && now >= next_wake {
                send_wake(phone);
                next_wake = now + if fast { WAKE_FAST_MS } else { RETRY_MS };
            }
            if wake_key.is_some() && shared.persistent && lost_for >= SEARCH_AFTER_MS && now >= next_search {
                for target in search_targets(phone) {
                    send_wake(target);
                }
                next_search = now + SEARCH_INTERVAL_MS;
            }
            if now >= next_offer {
                let _ = socket.send_to(&offer, phone);
                next_offer = now + RETRY_MS;
            }
        }
        if now >= next_beat {
            if let Some(k) = &key {
                let _ = socket.send_to(&k.control().seal(HELLO, session, 0, &[]), phone);
            }
            next_beat = now + 1000;
        }
        let wanted = Duration::from_millis(if fast { WAKE_FAST_MS } else { 250 });
        if wanted != timeout {
            timeout = wanted;
            let _ = socket.set_read_timeout(Some(timeout));
        }
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok((n, SocketAddr::V4(from))) => (n, from),
            Ok(_) => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => {
                // ICMP port unreachable: phone app not running yet.
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => {
                if !shared.stop.load(Ordering::Acquire) {
                    *shared.fault.lock().unwrap() = Some(format!("Netzwerk: {e}"));
                }
                break;
            }
        };
        let data = &mut buf[..n];
        if from.ip() != phone.ip() {
            // Reply to a search: the paired phone answers from its new address.
            let found = shared.persistent
                && wake_key.is_some()
                && !shared.lease.is_active()
                && keyx::is_offer(data, FROM_PHONE)
                && keyx::offer_session(data) == session;
            if !found {
                continue;
            }
            phone = SocketAddrV4::new(*from.ip(), phone.port());
            *shared.phone.lock().unwrap() = phone;
        }
        if keyx::is_offer(data, FROM_PHONE) && keyx::offer_session(data) == session {
            if shared.lease.is_active() {
                continue;
            }
            if let Some(next) = exchange.derive(data) {
                let fresh = SessionKey::new(&next);
                let mut slot = shared.key.lock().unwrap();
                // Reset only when the phone negotiated a different key (restart).
                if slot.is_none() || !same_key(slot.as_ref().unwrap(), &fresh, session) {
                    shared.playout.lock().unwrap().reset();
                    *slot = Some(fresh.clone());
                }
                drop(slot);
                let _ = socket.send_to(&fresh.control().seal(HELLO, session, 0, &[]), phone);
            }
            continue;
        }
        let Some(key) = key.or_else(|| shared.key.lock().unwrap().clone()) else { continue };
        let Some(h) = wire::parse_header(data) else { continue };
        if h.session != session {
            continue;
        }
        if h.kind == AUDIO {
            if key.open_audio(data).is_none() {
                continue;
            }
            let mut samples = vec![0i16; (n - wire::HEADER - wire::TAG) / 2];
            wire::read_pcm(&data[wire::HEADER..n - wire::TAG], &mut samples);
            let now = now_ms();
            shared.lease.observe_at(now);
            if shared.last_audio.swap(now, Ordering::Relaxed) == 0 {
                shared.first_audio_ms.store(now, Ordering::Release);
            }
            shared.channels.store(h.channels, Ordering::Relaxed);
            shared.flags.store(h.flags, Ordering::Relaxed);
            let packet = AudioPacket { sequence: h.sequence, channels: h.channels, flags: h.flags, samples };
            let mut p = shared.playout.lock().unwrap();
            p.jitter.set_profile_floor_ms(Profile::from_flags(h.flags).min_reserve_ms());
            p.jitter.push(packet);
        }
    }
}

/// Two `SessionKey`s are equal when they authenticate the same HELLO.
fn same_key(a: &SessionKey, b: &SessionKey, session: u64) -> bool {
    a.control().seal(HELLO, session, 0, &[]) == b.control().seal(HELLO, session, 0, &[])
}
