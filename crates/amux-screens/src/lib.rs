//! The Screens host that runs inside the server on Linux
//! (docs/design/screens.md). On a Mac the amux app is the host; it speaks the
//! same protocol (desktop/amux-screens-core.swift).
//!
//! A session is one viewer. It owns a capture source, an encoder and the
//! input it has pressed, and it runs on its own threads so neither a slow grab
//! nor a slow encoder holds an async worker.
//!
//! The viewer decides the pace: it says how large, how many frames a second,
//! how many bits and how many frames may be on their way at once. A frame that
//! does not fit is never encoded, so nothing late is ever sent and no picture
//! depends on one that was dropped.

pub mod encoder;
pub mod flv;
pub mod hosts;
#[cfg(target_os = "linux")]
pub mod keysym;
pub mod session;
pub mod synthetic;
#[cfg(target_os = "linux")]
pub mod x11;

use tokio::sync::mpsc;

/// For a step whose failure changes nothing here, because the end that would
/// care is already going: it leaves a trace and the session carries on. A
/// failure that matters shows up again as a capture or encoder error.
pub(crate) fn unheeded<T, E: std::fmt::Display>(what: &'static str, r: Result<T, E>) {
    if let Err(e) = r {
        tracing::debug!(what, error = %e, measured = true, n_considered = 1, verdict = "screens_step_failed", "[screens] a step that is not waited on failed");
    }
}

/// One message on a session, either way.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Text(String),
    Bin(Vec<u8>),
}

/// The host's end of a session.
pub struct Link {
    pub tx: mpsc::Sender<Msg>,
    pub rx: mpsc::Receiver<Msg>,
}

/// A display the viewer can pick.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub id: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub main: bool,
}

/// The pointer's picture, straight RGBA.
#[derive(Debug, Clone, PartialEq)]
pub struct Cursor {
    pub rgba: Vec<u8>,
    pub w: u32,
    pub h: u32,
    pub hx: u32,
    pub hy: u32,
}

/// What the viewer did, in screen terms. Positions are 0..1 of the display.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Move { x: f64, y: f64 },
    Button { x: f64, y: f64, button: u8, down: bool },
    Wheel { dx: f64, dy: f64 },
    Key { key: String, down: bool },
    Text(String),
}

/// Where pictures come from and input goes.
pub trait Screen: Send {
    fn displays(&mut self) -> Vec<Display>;
    fn select(&mut self, id: &str) -> Result<(), String>;
    /// Pixels of the selected display.
    fn size(&self) -> (u32, u32);
    /// Has anything been drawn since the last grab?
    fn changed(&mut self) -> bool;
    /// BGRA, tightly packed, `size()` large.
    fn grab(&mut self, into: &mut Vec<u8>) -> Result<(), String>;
    /// The pointer's picture, only when it is a new one.
    fn cursor(&mut self) -> Option<Cursor>;
    /// Where the pointer is, 0..1 of the display, when it is on it.
    fn pointer(&mut self) -> Option<(f64, f64)>;
    fn input(&mut self, input: Input) -> Result<(), String>;
    fn set_clipboard(&mut self, text: String);
    /// Text copied on this computer since the last call.
    fn clipboard(&mut self) -> Option<String>;
}
