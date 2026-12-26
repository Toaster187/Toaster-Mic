//! `settings.json` (written by the UI), `pairing.json` and `pcs.json` (written
//! by the engine, by the UI only while no engine runs) in the app's private
//! files directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toaster_core::phone::{Pairing, PcCommand};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Mono,
    Stereo,
    Studio,
}

/// Physical microphone map from the guided calibration, bound to the OS build.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Calibration {
    pub build: String,
    pub channels: usize,
    /// Raw channel index of top, bottom and (if present) rear microphone.
    pub top: i32,
    pub bottom: i32,
    pub rear: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PhoneSettings {
    pub port: u16,
    pub mode: Mode,
    /// Capture gain in percent, 0..=200.
    pub gain: u32,
    /// 0: left = bottom/first, 1: swapped.
    pub left: u8,
    /// Preferred input device id for mono/stereo (0 = automatic).
    pub device: i32,
    /// Mono microphone: 0 automatic, 1 bottom, 2 top, 3 rear (needs the guided assignment).
    pub mono_mic: u8,
    /// 0 lowest latency, 1 balanced, 2 battery.
    pub profile: u8,
    pub muted: bool,
    /// Do-not-disturb while transmitting.
    pub live: bool,
    pub always_on: bool,
    pub calibration: Option<Calibration>,
    /// Names the user gave to paired PCs, by [`Pairing::id`].
    pub pc_names: BTreeMap<u32, String>,
}

impl Default for PhoneSettings {
    fn default() -> Self {
        PhoneSettings {
            port: toaster_core::wire::PHONE_PORT,
            mode: Mode::Mono,
            gain: 100,
            left: 0,
            device: 0,
            mono_mic: 0,
            profile: 0,
            muted: false,
            live: false,
            always_on: false,
            calibration: None,
            pc_names: BTreeMap::new(),
        }
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path)
}

impl PhoneSettings {
    pub fn path(files: &Path) -> PathBuf {
        files.join("settings.json")
    }
    pub fn load(files: &Path) -> PhoneSettings {
        let mut s: PhoneSettings = read_json(&Self::path(files)).unwrap_or_default();
        if s.port < 1024 {
            s.port = toaster_core::wire::PHONE_PORT;
        }
        s.gain = s.gain.min(200);
        s.left = s.left.min(1);
        s.profile = s.profile.min(2);
        s.mono_mic = s.mono_mic.min(3);
        s
    }
    pub fn save(&self, files: &Path) -> std::io::Result<()> {
        write_json(&Self::path(files), self)
    }
    pub fn calibrated_for(&self, build: &str, channels: usize) -> Option<&Calibration> {
        self.calibration.as_ref().filter(|c| c.build == build && c.channels == channels && c.valid())
    }
}

impl Calibration {
    pub fn valid(&self) -> bool {
        let idx: Vec<i32> = if self.channels >= 3 { vec![self.top, self.bottom, self.rear] } else { vec![self.top, self.bottom] };
        toaster_core::calibration::distinct(&idx, self.channels)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
struct StoredPc {
    secret: String,
    last_counter: u64,
    pc: Option<String>,
    name: String,
    blocked: bool,
}

/// The paired PCs plus the ANNOUNCE counter.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct PairingFile {
    pcs: Vec<StoredPc>,
    /// Ids of removed PCs: they have to ask again.
    pub removed: Vec<u32>,
    pub announce_counter: u64,
    /// The only PC of versions before 0.6.
    #[serde(skip_serializing)]
    secret: String,
    #[serde(skip_serializing)]
    last_counter: u64,
    #[serde(skip_serializing)]
    pc: Option<String>,
}

fn secret_bytes(hex: &str) -> Option<[u8; 32]> {
    let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect();
    bytes?.try_into().ok()
}

impl PairingFile {
    pub fn path(files: &Path) -> PathBuf {
        files.join("pairing.json")
    }
    pub fn load(files: &Path) -> PairingFile {
        let mut f: PairingFile = read_json(&Self::path(files)).unwrap_or_default();
        let old = StoredPc { secret: std::mem::take(&mut f.secret), last_counter: f.last_counter, pc: f.pc.take(), ..Default::default() };
        f.last_counter = 0;
        if f.pcs.is_empty() && !old.secret.is_empty() {
            f.pcs.push(old);
        }
        f
    }
    pub fn save(&self, files: &Path) -> std::io::Result<()> {
        write_json(&Self::path(files), self)
    }
    pub fn pairings(&self) -> Vec<Pairing> {
        self.pcs
            .iter()
            .filter_map(|p| {
                Some(Pairing {
                    secret: secret_bytes(&p.secret)?,
                    last_counter: p.last_counter,
                    pc: p.pc.as_ref().and_then(|ip| ip.parse().ok()),
                    name: p.name.clone(),
                    blocked: p.blocked,
                })
            })
            .collect()
    }
    pub fn set(&mut self, pairings: &[Pairing]) {
        self.pcs = pairings
            .iter()
            .map(|p| StoredPc {
                secret: p.secret.iter().map(|b| format!("{b:02x}")).collect(),
                last_counter: p.last_counter,
                pc: p.pc.map(|ip| ip.to_string()),
                name: p.name.clone(),
                blocked: p.blocked,
            })
            .collect();
    }
    /// Applies a decision of the user while no engine runs.
    pub fn command(&mut self, command: PcCommand) {
        let mut phone = toaster_core::phone::PhoneControl::new(self.pairings());
        phone.removed = std::mem::take(&mut self.removed);
        phone.command(command, &mut Vec::new());
        self.set(&phone.pairings());
        self.removed = phone.removed;
    }
}

/// Live state of one paired PC.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct PcLive {
    pub id: u32,
    /// Unix time in seconds of the last report, 0: never.
    pub seen: u64,
    /// Bits of `toaster_core::wire::link` from that report.
    pub flags: u8,
}

/// Another PC wants to pair.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct PcRequest {
    pub id: u32,
    pub name: String,
    pub ip: String,
}

/// What the engine knows about the PCs right now, for the UI.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct PcsFile {
    pub pcs: Vec<PcLive>,
    /// Id of the PC that gets the audio, 0: none.
    pub active: u32,
    pub request: Option<PcRequest>,
}

impl PcsFile {
    pub fn load(files: &Path) -> PcsFile {
        read_json(&files.join("pcs.json")).unwrap_or_default()
    }
    pub fn save(&self, files: &Path) -> std::io::Result<()> {
        write_json(&files.join("pcs.json"), self)
    }
    pub fn pc(&self, id: u32) -> Option<&PcLive> {
        self.pcs.iter().find(|p| p.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_and_pairing_roundtrip() {
        let dir = std::env::temp_dir().join(format!("tm-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = PhoneSettings { mode: Mode::Studio, live: true, gain: 150, pc_names: [(5, "Zuhause".to_string())].into(), ..Default::default() };
        s.save(&dir).unwrap();
        assert_eq!(PhoneSettings::load(&dir), s);
        let mut pf = PairingFile::default();
        let a = Pairing { last_counter: 42, pc: Some("192.168.1.2".parse().unwrap()), name: "Büro".into(), ..Pairing::new([7; 32]) };
        let b = Pairing::new([8; 32]);
        pf.set(&[a.clone(), b.clone()]);
        pf.save(&dir).unwrap();
        let mut pf = PairingFile::load(&dir);
        assert_eq!(pf.pairings(), [a.clone(), b.clone()]);
        pf.command(PcCommand::Block(b.id(), true));
        pf.command(PcCommand::Remove(a.id()));
        assert_eq!(pf.pairings(), [Pairing { blocked: true, ..b }]);
        assert_eq!(pf.removed, [a.id()]);

        let live = PcsFile { pcs: vec![PcLive { id: 5, seen: 9, flags: 3 }], active: 5, request: Some(PcRequest { id: 6, name: "\"x\"".into(), ip: "1.2.3.4".into() }) };
        live.save(&dir).unwrap();
        assert_eq!(PcsFile::load(&dir), live);

        // The single pairing of 0.5 is kept.
        let old = format!(r#"{{"secret":"{}","last_counter":42,"pc":"192.168.1.2","announce_counter":9}}"#, "07".repeat(32));
        std::fs::write(PairingFile::path(&dir), old).unwrap();
        let pf = PairingFile::load(&dir);
        assert_eq!(pf.pairings(), [Pairing { name: String::new(), ..a.clone() }]);
        pf.save(&dir).unwrap();
        assert_eq!(PairingFile::load(&dir), pf);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn calibration_validity() {
        let c = Calibration { build: "b".into(), channels: 3, top: 2, bottom: 0, rear: 1 };
        assert!(c.valid());
        let s = PhoneSettings { calibration: Some(c.clone()), ..Default::default() };
        assert!(s.calibrated_for("b", 3).is_some());
        assert!(s.calibrated_for("other", 3).is_none());
        assert!(!Calibration { rear: 2, ..c }.valid());
    }
}
