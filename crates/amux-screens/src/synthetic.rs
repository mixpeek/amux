//! A made-up screen that always moves: the tests and the smoothness bench see
//! the real encoder and transport without anybody's desktop. Each picture
//! carries its own number as a row of black and white blocks, so a viewer can
//! say which picture it is showing and when it was drawn.

use crate::{Cursor, Display, Input, Screen};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Blocks in the number strip, most significant first.
pub const BITS: u32 = 24;

pub struct Synthetic {
    w: u32,
    h: u32,
    started: Instant,
    pub log: Arc<Mutex<Vec<Input>>>,
    clip: Option<String>,
    at: (f64, f64),
    cursor_sent: bool,
}

impl Synthetic {
    pub fn new(w: u32, h: u32) -> Self {
        Synthetic { w: w & !1, h: h & !1, started: Instant::now(), log: Arc::default(), clip: None, at: (0.5, 0.5), cursor_sent: false }
    }
}

impl Screen for Synthetic {
    fn displays(&mut self) -> Vec<Display> {
        let one = |id: &str, name: &str, main| Display { id: id.into(), name: name.into(), x: 0, y: 0, w: self.w, h: self.h, main };
        vec![one("1", "Test screen", true), one("2", "Second screen", false)]
    }
    fn select(&mut self, id: &str) -> Result<(), String> {
        if id == "1" || id == "2" { Ok(()) } else { Err(format!("there is no display {id}")) }
    }
    fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }
    fn changed(&mut self) -> bool {
        true
    }
    fn grab(&mut self, into: &mut Vec<u8>) -> Result<(), String> {
        let (w, h) = (self.w as usize, self.h as usize);
        let ms = self.started.elapsed().as_millis() as u32;
        into.resize(w * h * 4, 0);
        // Lines of "text" scrolling up over a page, a hard case for an encoder.
        let scroll = (ms / 8) as usize;
        for y in 0..h {
            let line = y + scroll;
            let (row, inside) = (line / 18, line % 18 < 11);
            let px = &mut into[y * w * 4..(y + 1) * w * 4];
            for (x, p) in px.chunks_exact_mut(4).enumerate() {
                let ink = inside && x > 24 && (x / 3 * 7919 + row * 104_729 + (line % 18) / 3 * 31) % 5 < 2;
                let v = if ink { 40 } else { 245 };
                p.copy_from_slice(&[v, v, v, 255]);
            }
        }
        // A film in the middle: every patch new each time, so there is more to
        // say than any link carries and the rate really decides.
        let mut r = ms | 1;
        for py in (h / 3..(h * 2 / 3).saturating_sub(8)).step_by(8) {
            for px in (w / 3..(w * 2 / 3).saturating_sub(8)).step_by(8) {
                r ^= r << 13;
                r ^= r >> 17;
                r ^= r << 5;
                for y in py..py + 8 {
                    into[(y * w + px) * 4..(y * w + px + 8) * 4].fill((16 + r % 220) as u8);
                }
            }
        }
        let block = (w / BITS as usize).clamp(2, 32);
        for y in 0..block.min(h) {
            for x in 0..(block * BITS as usize).min(w) {
                let on = ms >> (BITS as usize - 1 - x / block) & 1 == 1;
                let v = if on { 255 } else { 0 };
                into[(y * w + x) * 4..(y * w + x) * 4 + 3].fill(v);
            }
        }
        Ok(())
    }
    fn cursor(&mut self) -> Option<Cursor> {
        if std::mem::replace(&mut self.cursor_sent, true) {
            return None;
        }
        let rgba = (0..16 * 16).flat_map(|i| if i % 16 <= i / 16 { [0, 0, 0, 255] } else { [0; 4] }).collect();
        Some(Cursor { rgba, w: 16, h: 16, hx: 0, hy: 0 })
    }
    fn pointer(&mut self) -> Option<(f64, f64)> {
        Some(self.at)
    }
    fn input(&mut self, input: Input) -> Result<(), String> {
        if let Input::Move { x, y } | Input::Button { x, y, .. } = input {
            self.at = (x, y);
        }
        if let Ok(mut l) = self.log.lock() {
            l.push(input);
        }
        Ok(())
    }
    fn set_clipboard(&mut self, text: String) {
        self.clip = Some(text);
    }
    fn clipboard(&mut self) -> Option<String> {
        self.clip.take()
    }
}
