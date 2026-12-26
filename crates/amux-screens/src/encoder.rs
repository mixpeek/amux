//! H.264 through ffmpeg: raw pictures in, one packet out for each, in order.
//!
//! The session only hands over a picture the viewer has room for, so the pipe
//! never holds a backlog. ffmpeg cannot change its bit rate while it runs, so
//! a change starts a new one; `Settings::worth_a_restart` keeps that rare.

use crate::flv::{Packet, Reader};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub source: (u32, u32),
    pub out: (u32, u32),
    pub fps: u32,
    pub kbps: u32,
}

impl Settings {
    /// A new encoder costs a full picture. A new size always needs one; a
    /// lower rate is taken at a quarter less, a higher one only at half more.
    pub fn worth_a_restart(&self, now: &Settings) -> bool {
        self.source != now.source
            || self.out != now.out
            || now.kbps * 4 <= self.kbps * 3
            || now.kbps * 2 >= self.kbps * 3
    }
}

pub fn ffmpeg() -> String {
    std::env::var("AMUX_FFMPEG").ok().filter(|p| !p.is_empty()).unwrap_or_else(|| "ffmpeg".into())
}

/// Remembered once true: the tab asks every few seconds.
pub fn available() -> bool {
    static YES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let yes = YES.load(std::sync::atomic::Ordering::Relaxed) || runs();
    YES.store(yes, std::sync::atomic::Ordering::Relaxed);
    yes
}

fn runs() -> bool {
    Command::new(ffmpeg()).arg("-version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// `-fps_mode` came with ffmpeg 5.1 (Ubuntu 22.04 has 4.4), `-vsync` before it.
fn sync_flag(version_line: &str) -> &'static str {
    let number = version_line.split_whitespace().nth(2).unwrap_or("");
    let mut parts = number.split(|c: char| !c.is_ascii_digit()).map(|p| p.parse::<u32>());
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) if (major, minor) < (5, 1) => "-vsync",
        _ => "-fps_mode",
    }
}

fn this_sync_flag() -> &'static str {
    static FLAG: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    FLAG.get_or_init(|| {
        let out = Command::new(ffmpeg()).arg("-version").stdin(Stdio::null()).output();
        sync_flag(&out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default())
    })
}

pub struct Encoder {
    child: Child,
    stdin: Option<ChildStdin>,
    pub settings: Settings,
}

pub fn args(s: &Settings) -> Vec<String> {
    let pixels = s.out.0 as u64 * s.out.1 as u64;
    // Larger pictures take the cheaper presets, so 60 a second stays reachable.
    let preset = if pixels > 3_000_000 { "ultrafast" } else { "superfast" };
    let filter = if s.source == s.out {
        "format=yuv420p".to_string()
    } else {
        format!("scale={}:{}:flags=bilinear,format=yuv420p", s.out.0, s.out.1)
    };
    [
        // Not -probesize 32 or -fflags nobuffer, the usual "low latency" pair: with
        // either, ffmpeg 8.1 keeps each picture until the next one arrives, a whole
        // frame of delay (measured 2026-12-26; session.rs's window test catches it).
        "-hide_banner", "-loglevel", "error",
        "-f", "rawvideo", "-pixel_format", "bgra",
        "-video_size", &format!("{}x{}", s.source.0, s.source.1),
        "-framerate", &s.fps.to_string(), "-i", "pipe:0", "-an",
        "-vf", &filter, this_sync_flag(), "passthrough",
        "-c:v", "libx264", "-preset", preset, "-tune", "zerolatency",
        "-crf", "21", "-maxrate", &format!("{}k", s.kbps),
        // A sixth of a second of rate: enough for a scroll, little enough that
        // one picture cannot fill the link.
        "-bufsize", &format!("{}k", (s.kbps / 6).max(100)),
        "-x264-params", "keyint=infinite:scenecut=0:sliced-threads=1",
        "-flush_packets", "1", "-flvflags", "no_duration_filesize", "-f", "flv", "pipe:1",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect()
}

impl Encoder {
    /// `on` gets each packet as soon as it is whole, on the encoder's own thread.
    pub fn start(settings: Settings, mut on: impl FnMut(Result<Packet, String>) + Send + 'static) -> Result<Encoder, String> {
        let mut child = Command::new(ffmpeg())
            .args(args(&settings))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("ffmpeg did not start: {e}"))?;
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().ok_or("ffmpeg has no output")?;
        let mut stderr = child.stderr.take().ok_or("ffmpeg has no error output")?;
        #[cfg(target_os = "linux")]
        if let Some(i) = &stdin {
            use std::os::fd::AsRawFd;
            // A megabyte at a time instead of 64 KB: fewer switches per picture.
            // SAFETY: a plain fcntl on a descriptor this process owns.
            unsafe { libc::fcntl(i.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20) };
        }
        std::thread::Builder::new()
            .name("screens-encoded".into())
            .spawn(move || {
                let (mut reader, mut chunk) = (Reader::default(), vec![0u8; 256 << 10]);
                loop {
                    match stdout.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => reader.push(&chunk[..n]),
                    }
                    loop {
                        match reader.next_packet() {
                            Ok(Some(p)) => on(Ok(p)),
                            Ok(None) => break,
                            Err(e) => return on(Err(e)),
                        }
                    }
                }
                let mut said = String::new();
                crate::unheeded("ending the encoder", stderr.read_to_string(&mut said));
                if !said.trim().is_empty() {
                    on(Err(said.trim().lines().last().unwrap_or("").to_string()));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Encoder { child, stdin, settings })
    }

    pub fn feed(&mut self, bgra: &[u8]) -> Result<(), String> {
        let i = self.stdin.as_mut().ok_or("the encoder is closed")?;
        i.write_all(bgra).map_err(|e| format!("the encoder stopped: {e}"))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stdin = None;
        crate::unheeded("ending the encoder", self.child.kill());
        crate::unheeded("ending the encoder", self.child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_ffmpeg_gets_the_flag_it_knows() {
        assert_eq!(sync_flag("ffmpeg version 4.4.2-0ubuntu0.22.04.1 Copyright"), "-vsync");
        assert_eq!(sync_flag("ffmpeg version 5.1.6-0+deb12u1 Copyright"), "-fps_mode");
        assert_eq!(sync_flag("ffmpeg version 8.0 Copyright"), "-fps_mode");
        assert_eq!(sync_flag("ffmpeg version N-117870-g1 Copyright"), "-fps_mode");
    }

    #[test]
    fn a_small_change_of_rate_keeps_the_encoder() {
        let s = Settings { source: (100, 100), out: (100, 100), fps: 60, kbps: 1000 };
        let at = |kbps| s.worth_a_restart(&Settings { kbps, ..s });
        assert!(!at(1000) && !at(800) && !at(1400));
        assert!(at(750) && at(1500));
        assert!(s.worth_a_restart(&Settings { out: (50, 50), ..s }));
    }
}
