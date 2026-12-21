//! Small status file the engine rewrites about ten times per second while it
//! runs (and only on changes while idle); the UI reads it while visible.
//! A sequence number at both ends detects torn reads.

use std::fs::File;
use std::path::{Path, PathBuf};

const MAGIC: u32 = 0x544D_5331; // "TMS1"
pub const SIZE: usize = 320;
const MESSAGE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum StatusCode {
    #[default]
    Stopped = 0,
    Starting = 1,
    /// Capturing, waiting for a PC.
    Ready = 2,
    Streaming = 3,
    /// Always-On: idle, waiting until the PC needs the microphone.
    Standby = 4,
    Error = 5,
}

impl StatusCode {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => StatusCode::Starting,
            2 => StatusCode::Ready,
            3 => StatusCode::Streaming,
            4 => StatusCode::Standby,
            5 => StatusCode::Error,
            _ => StatusCode::Stopped,
        }
    }
}

pub mod flag {
    pub const MUTED: u8 = 1;
    pub const LIVE: u8 = 2;
    pub const PAIRED: u8 = 4;
    pub const STUDIO: u8 = 8;
    pub const FAST_START: u8 = 16;
    /// Started with the button in the app, not by Always-On.
    pub const MANUAL: u8 = 32;
    /// Stopped by the user until the PC no longer needs the microphone.
    pub const PAUSED: u8 = 64;
    /// Another PC (address in `peer`) wants to pair.
    pub const PAIR_REQUEST: u8 = 128;
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Status {
    pub code: StatusCode,
    pub channels: u8,
    pub flags: u8,
    pub peak: u16,
    pub left_peak: u16,
    pub right_peak: u16,
    pub peer: [u8; 4],
    pub packets: u32,
    /// Process id of the writing engine (diagnostics).
    pub pid: u32,
    /// Milliseconds since the PC's last sign of life (HELLO), 0 without PC.
    pub link_age_ms: u16,
    /// Unix time in seconds of the paired PC's last Always-On report, 0: none.
    pub pc_seen: u32,
    /// Bits of `toaster_core::wire::link` from that report.
    pub pc_flags: u8,
    pub message: String,
}

impl Status {
    pub fn path(files: &Path) -> PathBuf {
        files.join("status.bin")
    }

    pub fn encode(&self, seq: u32) -> [u8; SIZE] {
        let mut b = [0u8; SIZE];
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&seq.to_le_bytes());
        b[8] = self.code as u8;
        b[9] = self.channels;
        b[10] = self.flags;
        b[12..14].copy_from_slice(&self.peak.to_le_bytes());
        b[14..16].copy_from_slice(&self.left_peak.to_le_bytes());
        b[16..18].copy_from_slice(&self.right_peak.to_le_bytes());
        b[18..22].copy_from_slice(&self.peer);
        b[22..26].copy_from_slice(&self.packets.to_le_bytes());
        let msg = self.message.as_bytes();
        let mut n = msg.len().min(MESSAGE);
        while !self.message.is_char_boundary(n) {
            n -= 1;
        }
        b[26..28].copy_from_slice(&(n as u16).to_le_bytes());
        b[28..28 + n].copy_from_slice(&msg[..n]);
        b[SIZE - 20..SIZE - 16].copy_from_slice(&self.pc_seen.to_le_bytes());
        b[SIZE - 16] = self.pc_flags;
        b[SIZE - 12..SIZE - 10].copy_from_slice(&self.link_age_ms.to_le_bytes());
        b[SIZE - 8..SIZE - 4].copy_from_slice(&self.pid.to_le_bytes());
        b[SIZE - 4..].copy_from_slice(&seq.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Option<Status> {
        if b.len() < SIZE || b[0..4] != MAGIC.to_le_bytes() || b[4..8] != b[SIZE - 4..SIZE] {
            return None;
        }
        let n = (u16::from_le_bytes([b[26], b[27]]) as usize).min(MESSAGE);
        Some(Status {
            code: StatusCode::from_u8(b[8]),
            channels: b[9],
            flags: b[10],
            peak: u16::from_le_bytes([b[12], b[13]]),
            left_peak: u16::from_le_bytes([b[14], b[15]]),
            right_peak: u16::from_le_bytes([b[16], b[17]]),
            peer: b[18..22].try_into().unwrap(),
            packets: u32::from_le_bytes(b[22..26].try_into().unwrap()),
            pid: u32::from_le_bytes(b[SIZE - 8..SIZE - 4].try_into().unwrap()),
            link_age_ms: u16::from_le_bytes([b[SIZE - 12], b[SIZE - 11]]),
            pc_seen: u32::from_le_bytes(b[SIZE - 20..SIZE - 16].try_into().unwrap()),
            pc_flags: b[SIZE - 16],
            message: String::from_utf8_lossy(&b[28..28 + n]).into_owned(),
        })
    }

    pub fn read(files: &Path) -> Option<Status> {
        for _ in 0..3 {
            if let Some(s) = std::fs::read(Self::path(files)).ok().and_then(|b| Status::decode(&b)) {
                return Some(s);
            }
        }
        None
    }
}

/// Held by the running engine for its whole lifetime. The kernel releases it
/// when the process ends, so the UI can tell a live engine from a stale
/// status file without any polling or wake-ups in the engine.
#[cfg(target_os = "android")]
pub struct EngineLock(File);

#[cfg(target_os = "android")]
impl EngineLock {
    fn path(files: &Path) -> PathBuf {
        files.join("engine.lock")
    }
    pub fn acquire(files: &Path) -> Option<EngineLock> {
        use std::os::fd::AsRawFd;
        let f = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(Self::path(files)).ok()?;
        // Never block the caller (JNI on the main thread).
        (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(EngineLock(f))
    }
    /// True while some process holds the engine lock.
    pub fn engine_running(files: &Path) -> bool {
        use std::os::fd::AsRawFd;
        let Ok(f) = std::fs::OpenOptions::new().read(true).open(Self::path(files)) else { return false };
        let fd = f.as_raw_fd();
        if unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            unsafe { libc::flock(fd, libc::LOCK_UN) };
            false
        } else {
            true
        }
    }
}

/// Writer side: keeps the file open and overwrites it in place.
pub struct StatusWriter {
    file: Option<File>,
    seq: u32,
    last: Status,
}

impl StatusWriter {
    pub fn open(files: &Path) -> StatusWriter {
        let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(Status::path(files)).ok();
        StatusWriter { file, seq: 0, last: Status { message: "\u{0}".into(), ..Default::default() } }
    }

    /// Writes only when something changed.
    pub fn write(&mut self, status: &Status) {
        if *status == self.last {
            return;
        }
        self.seq = self.seq.wrapping_add(1);
        let bytes = status.encode(self.seq);
        if let Some(f) = &self.file {
            write_at(f, &bytes);
        }
        self.last = status.clone();
    }
}

#[cfg(unix)]
fn write_at(f: &File, b: &[u8]) {
    use std::os::unix::fs::FileExt;
    let _ = f.write_all_at(b, 0);
}

#[cfg(windows)]
fn write_at(f: &File, b: &[u8]) {
    use std::os::windows::fs::FileExt;
    let _ = f.seek_write(b, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_torn_detection() {
        let s = Status { code: StatusCode::Streaming, channels: 3, flags: flag::STUDIO, peak: 1234, peer: [192, 168, 1, 5], packets: 99, pid: 4321, link_age_ms: 250, pc_seen: 1_790_000_000, pc_flags: 3, message: "Überträgt · Studio".into(), ..Default::default() };
        let b = s.encode(7);
        assert_eq!(Status::decode(&b), Some(s.clone()));
        let mut torn = b;
        torn[SIZE - 1] ^= 1;
        assert!(Status::decode(&torn).is_none());
        let long = Status { message: "ä".repeat(300), ..s };
        assert!(Status::decode(&long.encode(1)).unwrap().message.len() <= MESSAGE);
    }
}
