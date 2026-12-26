//! An X11 display: shared-memory capture, damage, pointer shape, XTEST input
//! and the clipboard.

use crate::{keysym, Cursor, Display, Input, Screen};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use x11rb::connection::Connection;
use x11rb::protocol::{damage, damage::ConnectionExt as _, randr::ConnectionExt as _, shm, shm::ConnectionExt as _, xfixes, xfixes::ConnectionExt as _, xproto, xproto::ConnectionExt as _, xtest::ConnectionExt as _, Event};
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;

/// Text longer than this is not carried over the clipboard (INCR is not spoken).
const CLIP_MAX: usize = 200_000;
/// Points a finger moves for one wheel click.
const WHEEL_STEP: f64 = 40.0;

struct Segment {
    id: shm::Seg,
    at: *mut libc::c_void,
    len: usize,
}
// SAFETY: the mapping belongs to this session alone and moves with it.
unsafe impl Send for Segment {}
impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: `at` and `len` are what mmap returned, unmapped once.
        unsafe { libc::munmap(self.at, self.len) };
    }
}

struct Atoms {
    clipboard: xproto::Atom,
    utf8: xproto::Atom,
    targets: xproto::Atom,
    property: xproto::Atom,
}

pub struct X11 {
    c: RustConnection,
    root: xproto::Window,
    window: xproto::Window,
    damage: Option<damage::Damage>,
    dirty: bool,
    segment: Option<Segment>,
    display: Display,
    cursor_serial: Option<u32>,
    cursor_moved: bool,
    atoms: Atoms,
    offered: Option<String>,
    arrived: Option<String>,
    /// keysym -> (keycode, needs shift)
    keys: HashMap<u32, (u8, bool)>,
    /// Keycodes with nothing on them, lent to characters the layout lacks.
    spare: Vec<u8>,
    lent: usize,
    per_code: u8,
    down: HashMap<String, u8>,
    wheel: (f64, f64),
}

fn e(what: &'static str) -> impl Fn(x11rb::errors::ReplyError) -> String {
    move |err| format!("{what}: {err}")
}

/// The cookie for `number` in an Xauthority file: (name, data).
fn authority(bytes: &[u8], number: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut at = 0;
    let mut part = |n: Option<usize>| -> Option<Vec<u8>> {
        let len = match n {
            Some(n) => n,
            None => {
                let l = u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize;
                at += 2;
                l
            }
        };
        let v = bytes.get(at..at + len)?.to_vec();
        at += len;
        Some(v)
    };
    loop {
        part(Some(2))?; // family
        let (_address, num, name, data) = (part(None)?, part(None)?, part(None)?, part(None)?);
        if (num.is_empty() || num == number.as_bytes()) && name == b"MIT-MAGIC-COOKIE-1" {
            return Some((name, data));
        }
    }
}

impl X11 {
    pub fn open(display: &str, auth: Option<&str>) -> Result<X11, String> {
        let number = display.trim_start_matches(':').split('.').next().unwrap_or("0").to_string();
        let path = auth.map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".Xauthority")));
        let (name, data) = path.and_then(|p| std::fs::read(p).ok()).and_then(|b| authority(&b, &number)).unwrap_or_default();
        let parsed = x11rb::reexports::x11rb_protocol::parse_display::parse_display(Some(display)).map_err(|e| format!("{display} is not a display: {e}"))?;
        let stream = parsed.connect_instruction()
            .find_map(|a| DefaultStream::connect(&a).ok())
            .ok_or_else(|| format!("the display {display} did not answer"))?
            .0;
        let c = RustConnection::connect_to_stream_with_auth_info(stream, parsed.screen as usize, name, data)
            .map_err(|e| format!("the display {display} refused amux: {e}"))?;
        Self::on(c, parsed.screen as usize)
    }

    fn on(c: RustConnection, screen: usize) -> Result<X11, String> {
        let gone = |err: x11rb::errors::ConnectionError| format!("the display closed: {err}");
        let root = c.setup().roots.get(screen).ok_or("the display has no screen")?.root;
        c.shm_query_version().map_err(gone)?.reply().map_err(e("shared-memory capture is missing"))?;
        c.xfixes_query_version(5, 0).map_err(gone)?.reply().map_err(e("XFIXES is missing"))?;
        c.xtest_get_version(2, 2).map_err(gone)?.reply().map_err(e("XTEST is missing"))?;
        let window = c.generate_id().map_err(|e| e.to_string())?;
        c.create_window(0, window, root, -10, -10, 1, 1, 0, xproto::WindowClass::INPUT_ONLY, 0, &Default::default()).map_err(gone)?;
        let damage = c.damage_query_version(1, 1).ok().and_then(|r| r.reply().ok()).and_then(|_| {
            let d = c.generate_id().ok()?;
            c.damage_create(d, root, damage::ReportLevel::NON_EMPTY).ok()?.check().ok()?;
            Some(d)
        });
        c.xfixes_select_cursor_input(root, xfixes::CursorNotifyMask::DISPLAY_CURSOR).map_err(gone)?;
        let atom = |n: &str| -> Result<u32, String> {
            Ok(c.intern_atom(false, n.as_bytes()).map_err(gone)?.reply().map_err(e("no atom"))?.atom)
        };
        let atoms = Atoms { clipboard: atom("CLIPBOARD")?, utf8: atom("UTF8_STRING")?, targets: atom("TARGETS")?, property: atom("AMUX_SCREENS")? };
        c.xfixes_select_selection_input(window, atoms.clipboard, xfixes::SelectionEventMask::SET_SELECTION_OWNER).map_err(gone)?;
        let mut x = X11 {
            root, window, damage, atoms, c,
            dirty: true, segment: None, cursor_serial: None, cursor_moved: true, offered: None, arrived: None,
            display: Display { id: String::new(), name: String::new(), x: 0, y: 0, w: 0, h: 0, main: true },
            keys: HashMap::new(), spare: vec![], lent: 0, per_code: 0, down: HashMap::new(), wheel: (0.0, 0.0),
        };
        x.read_keys()?;
        let first = x.displays();
        x.display = first.iter().find(|d| d.main).or(first.first()).cloned().ok_or("the display has no monitor")?;
        x.c.flush().map_err(gone)?;
        Ok(x)
    }

    fn read_keys(&mut self) -> Result<(), String> {
        let (lo, hi) = (self.c.setup().min_keycode, self.c.setup().max_keycode);
        let m = self.c.get_keyboard_mapping(lo, hi - lo + 1).map_err(|e| e.to_string())?.reply().map_err(e("no keyboard"))?;
        self.per_code = m.keysyms_per_keycode;
        self.keys.clear();
        self.spare.clear();
        for (i, syms) in m.keysyms.chunks(m.keysyms_per_keycode.max(1) as usize).enumerate() {
            let code = lo + i as u8;
            if syms.iter().all(|s| *s == 0) {
                self.spare.push(code);
            }
            for (level, sym) in syms.iter().take(2).enumerate() {
                if *sym != 0 {
                    self.keys.entry(*sym).or_insert((code, level == 1));
                }
            }
        }
        Ok(())
    }

    /// The key that makes `sym`, lending a spare one when the layout has none.
    fn code(&mut self, sym: u32) -> Result<(u8, bool), String> {
        if let Some(k) = self.keys.get(&sym) {
            return Ok(*k);
        }
        if self.spare.is_empty() {
            return Err("this keyboard layout has no room for that character".into());
        }
        let code = self.spare[self.lent % self.spare.len()];
        self.lent += 1;
        self.keys.retain(|_, k| k.0 != code);
        let syms = vec![sym; self.per_code.max(1) as usize];
        self.c.change_keyboard_mapping(1, code, self.per_code.max(1), &syms).map_err(|e| e.to_string())?.check().map_err(e("could not add that character"))?;
        self.c.sync().map_err(|e| e.to_string())?;
        // Programs read the new map when they are told of it; a press that beats
        // them types the old character.
        std::thread::sleep(std::time::Duration::from_millis(12));
        self.keys.insert(sym, (code, false));
        Ok((code, false))
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), String> {
        self.c.xtest_fake_input(kind, detail, 0, self.root, x, y, 0).map_err(|e| format!("the display closed: {e}"))?;
        Ok(())
    }

    fn point(&self, x: f64, y: f64) -> (i16, i16) {
        let d = &self.display;
        let at = |o: i32, f: f64, len: u32| (o + ((f * len as f64) as i32).clamp(0, len as i32 - 1)) as i16;
        (at(d.x, x, d.w), at(d.y, y, d.h))
    }

    fn tap(&mut self, sym: u32) -> Result<(), String> {
        let (code, shift) = self.code(sym)?;
        let shift = if shift { Some(self.code(0xffe1)?.0) } else { None };
        if let Some(s) = shift {
            self.fake(2, s, 0, 0)?;
        }
        self.fake(2, code, 0, 0)?;
        self.fake(3, code, 0, 0)?;
        if let Some(s) = shift {
            self.fake(3, s, 0, 0)?;
        }
        Ok(())
    }

    fn click(&self, button: u8) -> Result<(), String> {
        self.fake(4, button, 0, 0)?;
        self.fake(5, button, 0, 0)
    }

    fn events(&mut self) {
        while let Ok(Some(ev)) = self.c.poll_for_event() {
            match ev {
                Event::DamageNotify(_) => self.dirty = true,
                Event::XfixesCursorNotify(_) => self.cursor_moved = true,
                Event::MappingNotify(_) => {}
                Event::XfixesSelectionNotify(s) if s.owner != self.window && s.owner != 0 => {
                    crate::unheeded("an X11 request", self.c.convert_selection(self.window, self.atoms.clipboard, self.atoms.utf8, self.atoms.property, s.timestamp));
                }
                Event::SelectionNotify(s) if s.property != 0 => {
                    let got = self.c.get_property(true, self.window, s.property, xproto::AtomEnum::ANY, 0, (CLIP_MAX / 4) as u32)
                        .ok().and_then(|r| r.reply().ok());
                    if let Some(p) = got.filter(|p| p.type_ == self.atoms.utf8 && p.bytes_after == 0 && !p.value.is_empty()) {
                        self.arrived = String::from_utf8(p.value).ok();
                    }
                }
                Event::SelectionRequest(r) => {
                    crate::unheeded("an X11 request", self.answer(&r));
                }
                Event::SelectionClear(_) => self.offered = None,
                _ => {}
            }
        }
        crate::unheeded("an X11 request", self.c.flush());
    }

    /// Another program pastes what the viewer copied.
    fn answer(&self, r: &xproto::SelectionRequestEvent) -> Result<(), x11rb::errors::ConnectionError> {
        let property = if r.property == 0 { r.target } else { r.property };
        let text = self.offered.as_deref().unwrap_or("");
        let given = if r.target == self.atoms.targets {
            self.c.change_property32(xproto::PropMode::REPLACE, r.requestor, property, xproto::AtomEnum::ATOM,
                &[self.atoms.targets, self.atoms.utf8, xproto::AtomEnum::STRING.into()])?;
            property
        } else if r.target == self.atoms.utf8 || r.target == u32::from(xproto::AtomEnum::STRING) {
            self.c.change_property8(xproto::PropMode::REPLACE, r.requestor, property, r.target, text.as_bytes())?;
            property
        } else {
            0
        };
        let done = xproto::SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT, sequence: 0, time: r.time,
            requestor: r.requestor, selection: r.selection, target: r.target, property: given,
        };
        self.c.send_event(false, r.requestor, xproto::EventMask::NO_EVENT, done)?;
        Ok(())
    }

    fn segment(&mut self, len: usize) -> Result<&Segment, String> {
        if self.segment.as_ref().is_none_or(|s| s.len < len) {
            if let Some(old) = self.segment.take() {
                crate::unheeded("an X11 request", self.c.shm_detach(old.id));
            }
            let id = self.c.generate_id().map_err(|e| e.to_string())?;
            let r = self.c.shm_create_segment(id, len as u32, false).map_err(|e| e.to_string())?.reply().map_err(e("no shared memory"))?;
            // SAFETY: the X server sized this descriptor to `len` for this mapping.
            let at = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, r.shm_fd.as_raw_fd(), 0) };
            if at == libc::MAP_FAILED {
                return Err(format!("could not map the screen: {}", std::io::Error::last_os_error()));
            }
            self.segment = Some(Segment { id, at, len });
        }
        self.segment.as_ref().ok_or_else(|| "no shared memory".into())
    }
}

impl Screen for X11 {
    fn displays(&mut self) -> Vec<Display> {
        let mons = self.c.randr_get_monitors(self.root, true).ok().and_then(|r| r.reply().ok()).map(|r| r.monitors).unwrap_or_default();
        let mut out: Vec<Display> = mons.iter().map(|m| {
            let name = self.c.get_atom_name(m.name).ok().and_then(|r| r.reply().ok()).map(|r| String::from_utf8_lossy(&r.name).into_owned()).unwrap_or_default();
            Display { id: name.clone(), name, x: m.x as i32, y: m.y as i32, w: m.width as u32, h: m.height as u32, main: m.primary }
        }).collect();
        if out.is_empty() {
            if let Some(g) = self.c.get_geometry(self.root).ok().and_then(|r| r.reply().ok()) {
                out.push(Display { id: "screen".into(), name: "Screen".into(), x: 0, y: 0, w: g.width as u32, h: g.height as u32, main: true });
            }
        }
        out
    }

    fn select(&mut self, id: &str) -> Result<(), String> {
        self.display = self.displays().into_iter().find(|d| d.id == id).ok_or("that display is not connected any more")?;
        self.dirty = true;
        Ok(())
    }

    fn size(&self) -> (u32, u32) {
        (self.display.w, self.display.h)
    }

    fn changed(&mut self) -> bool {
        self.events();
        let Some(d) = self.damage else { return true };
        if self.dirty {
            // Cleared before the grab: a change made while it runs reports again.
            crate::unheeded("an X11 request", self.c.damage_subtract(d, 0u32, 0u32));
        }
        std::mem::take(&mut self.dirty)
    }

    fn grab(&mut self, into: &mut Vec<u8>) -> Result<(), String> {
        // A monitor that was resized or unplugged is read again rather than
        // asked for outside its bounds.
        let (d, root) = (self.display.clone(), self.root);
        let len = d.w as usize * d.h as usize * 4;
        let seg = self.segment(len)?;
        let (id, at) = (seg.id, seg.at);
        let got = self.c.shm_get_image(root, d.x as i16, d.y as i16, d.w as u16, d.h as u16, !0, xproto::ImageFormat::Z_PIXMAP.into(), id, 0)
            .map_err(|e| format!("the display closed: {e}"))?.reply();
        if let Err(err) = got {
            let now = self.displays();
            let same = now.iter().find(|n| n.id == d.id).or(now.first()).cloned().ok_or("no display is connected")?;
            if same == d {
                return Err(format!("the screen could not be read: {err}"));
            }
            self.display = same;
            self.dirty = true;
            into.clear();
            return Ok(());
        }
        into.resize(len, 0);
        // SAFETY: the reply says the server has written `len` bytes at the start
        // of a mapping at least that long, and nothing else holds it.
        unsafe { std::ptr::copy_nonoverlapping(at as *const u8, into.as_mut_ptr(), len) };
        Ok(())
    }

    fn cursor(&mut self) -> Option<Cursor> {
        if !std::mem::take(&mut self.cursor_moved) {
            return None;
        }
        let i = self.c.xfixes_get_cursor_image().ok()?.reply().ok()?;
        if self.cursor_serial == Some(i.cursor_serial) {
            return None;
        }
        self.cursor_serial = Some(i.cursor_serial);
        // Premultiplied ARGB to straight RGBA.
        let rgba = i.cursor_image.iter().flat_map(|p| {
            let a = p >> 24;
            let ch = |s: u32| (((p >> s) & 255) * 255).checked_div(a).unwrap_or(0).min(255) as u8;
            [ch(16), ch(8), ch(0), a as u8]
        }).collect();
        Some(Cursor { rgba, w: i.width as u32, h: i.height as u32, hx: i.xhot as u32, hy: i.yhot as u32 })
    }

    fn pointer(&mut self) -> Option<(f64, f64)> {
        let p = self.c.query_pointer(self.root).ok()?.reply().ok()?;
        let d = &self.display;
        let (x, y) = ((p.root_x as i32 - d.x) as f64 / d.w as f64, (p.root_y as i32 - d.y) as f64 / d.h as f64);
        ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some((x, y))
    }

    fn input(&mut self, input: Input) -> Result<(), String> {
        match input {
            Input::Move { x, y } => {
                let (x, y) = self.point(x, y);
                self.fake(6, 0, x, y)?;
            }
            Input::Button { x, y, button, down } => {
                let (x, y) = self.point(x, y);
                self.fake(6, 0, x, y)?;
                self.fake(if down { 4 } else { 5 }, button + 1, 0, 0)?;
            }
            Input::Wheel { dx, dy } => {
                self.wheel.0 += dx;
                self.wheel.1 += dy;
                while self.wheel.1.abs() >= WHEEL_STEP {
                    self.click(if self.wheel.1 > 0.0 { 5 } else { 4 })?;
                    self.wheel.1 -= WHEEL_STEP * self.wheel.1.signum();
                }
                while self.wheel.0.abs() >= WHEEL_STEP {
                    self.click(if self.wheel.0 > 0.0 { 7 } else { 6 })?;
                    self.wheel.0 -= WHEEL_STEP * self.wheel.0.signum();
                }
            }
            Input::Key { key, down } => {
                if down {
                    let Some(sym) = keysym::of(&key) else { return Ok(()) };
                    let (code, needs_shift) = self.code(sym)?;
                    self.down.insert(key, code);
                    // A symbol can come with no Shift of its own: Caps Lock, a phone's
                    // keyboard, a layout that has it bare. Without this " types '.
                    let shift = if needs_shift && !self.down.contains_key("Shift") { Some(self.code(0xffe1)?.0) } else { None };
                    if let Some(s) = shift {
                        self.fake(2, s, 0, 0)?;
                    }
                    self.fake(2, code, 0, 0)?;
                    if let Some(s) = shift {
                        self.fake(3, s, 0, 0)?;
                    }
                } else if let Some(code) = self.down.remove(&key) {
                    // The key that went down comes up, whatever Shift has done since.
                    self.fake(3, code, 0, 0)?;
                }
            }
            Input::Text(s) => {
                for c in s.chars() {
                    self.tap(keysym::of_char(c))?;
                }
            }
        }
        self.c.flush().map_err(|e| format!("the display closed: {e}"))
    }

    fn set_clipboard(&mut self, text: String) {
        if text.len() > CLIP_MAX {
            return;
        }
        self.offered = Some(text);
        crate::unheeded("an X11 request", self.c.set_selection_owner(self.window, self.atoms.clipboard, x11rb::CURRENT_TIME));
        crate::unheeded("an X11 request", self.c.flush());
    }

    fn clipboard(&mut self) -> Option<String> {
        self.events();
        self.arrived.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_cookie_of_the_right_display_is_used() {
        let rec = |n: &str, d: &[u8]| {
            let mut o = vec![0xff, 0xff];
            for p in [b"".as_slice(), n.as_bytes(), b"MIT-MAGIC-COOKIE-1", d] {
                o.extend((p.len() as u16).to_be_bytes());
                o.extend(p);
            }
            o
        };
        let file = [rec("1", b"one"), rec("20", b"twenty")].concat();
        assert_eq!(authority(&file, "20").unwrap().1, b"twenty");
        assert!(authority(&file, "3").is_none());
        assert!(authority(&file[..9], "1").is_none());
    }
}
