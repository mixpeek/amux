//! A screen written down whole and read back the same: what lets a terminal's program
//! be replaced under it. `state_formatted` draws a screen; this is the screen.
//! Every field is here, so a field added to a type is a compile error until it is too.
use crate::attrs::{Attrs, Color};
use crate::grid::{Grid, Kept, Pos, Size};
use crate::screen::{MouseProtocolEncoding as Enc, MouseProtocolMode as Mode};

/// Reads what [`State::put`] wrote. `None` is a damaged or a different layout.
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }
}

pub trait State: Sized {
    fn put(&self, b: &mut Vec<u8>);
    fn get(r: &mut Reader<'_>) -> Option<Self>;
}

macro_rules! numbers { ($($t:ty),*) => { $(impl State for $t {
    fn put(&self, b: &mut Vec<u8>) { b.extend(self.to_le_bytes()); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { Some(Self::from_le_bytes(r.take(std::mem::size_of::<$t>())?.try_into().ok()?)) }
})* } }
numbers!(u8, u16, u32, u64, i32);

impl State for usize {
    fn put(&self, b: &mut Vec<u8>) { (*self as u64).put(b); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { Self::try_from(u64::get(r)?).ok() }
}
impl State for bool {
    fn put(&self, b: &mut Vec<u8>) { b.push(u8::from(*self)); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { match u8::get(r)? { 0 => Some(false), 1 => Some(true), _ => None } }
}
impl State for char {
    fn put(&self, b: &mut Vec<u8>) { u32::from(*self).put(b); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { Self::from_u32(u32::get(r)?) }
}
impl State for String {
    fn put(&self, b: &mut Vec<u8>) { self.len().put(b); b.extend(self.as_bytes()); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { let n = usize::get(r)?; Self::from_utf8(r.take(n)?.to_vec()).ok() }
}
impl<T: State> State for Option<T> {
    fn put(&self, b: &mut Vec<u8>) { self.is_some().put(b); if let Some(v) = self { v.put(b); } }
    fn get(r: &mut Reader<'_>) -> Option<Self> { Some(if bool::get(r)? { Some(T::get(r)?) } else { None }) }
}
impl<T: State> State for Vec<T> {
    fn put(&self, b: &mut Vec<u8>) { self.len().put(b); for v in self { v.put(b); } }
    fn get(r: &mut Reader<'_>) -> Option<Self> {
        let n = usize::get(r)?;
        // Each takes a byte at least: a damaged length asks for no memory.
        if n > r.0.len() { return None }
        (0..n).map(|_| T::get(r)).collect()
    }
}
impl<A: State, B: State> State for (A, B) {
    fn put(&self, b: &mut Vec<u8>) { self.0.put(b); self.1.put(b); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { Some((A::get(r)?, B::get(r)?)) }
}

/// `state!(Type { field, field })`: the fields in order. The type is taken apart by
/// name with nothing left out.
#[macro_export]
macro_rules! state { ($t:ident { $($f:ident),* $(,)? }) => {
    impl $crate::state::State for $t {
        fn put(&self, b: &mut Vec<u8>) { let Self { $($f),* } = self; $($crate::state::State::put($f, b);)* }
        fn get(r: &mut $crate::state::Reader<'_>) -> Option<Self> { $(let $f = $crate::state::State::get(r)?;)* Some(Self { $($f),* }) }
    }
} }

impl State for Color {
    fn put(&self, b: &mut Vec<u8>) {
        match *self { Self::Default => b.push(0), Self::Idx(i) => b.extend([1, i]), Self::Rgb(x, y, z) => b.extend([2, x, y, z]) }
    }
    fn get(r: &mut Reader<'_>) -> Option<Self> {
        Some(match u8::get(r)? { 0 => Self::Default, 1 => Self::Idx(u8::get(r)?), 2 => Self::Rgb(u8::get(r)?, u8::get(r)?, u8::get(r)?), _ => return None })
    }
}
state!(Attrs { fgcolor, bgcolor, mode });
state!(Size { rows, cols });
state!(Pos { row, col });
state!(Kept { bytes, width, wrapped });

impl State for Box<[u8]> {
    fn put(&self, b: &mut Vec<u8>) { self.len().put(b); b.extend(&self[..]); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { let n = usize::get(r)?; Some(r.take(n)?.into()) }
}
impl State for std::collections::VecDeque<Kept> {
    fn put(&self, b: &mut Vec<u8>) { self.len().put(b); for v in self { v.put(b); } }
    fn get(r: &mut Reader<'_>) -> Option<Self> { Some(Vec::get(r)?.into()) }
}
impl State for Mode {
    fn put(&self, b: &mut Vec<u8>) { b.push(match self { Self::None => 0, Self::Press => 1, Self::PressRelease => 2, Self::ButtonMotion => 3, Self::AnyMotion => 4 }); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { Some(match u8::get(r)? { 0 => Self::None, 1 => Self::Press, 2 => Self::PressRelease, 3 => Self::ButtonMotion, 4 => Self::AnyMotion, _ => return None }) }
}
impl State for Enc {
    fn put(&self, b: &mut Vec<u8>) { b.push(match self { Self::Default => 0, Self::Utf8 => 1, Self::Sgr => 2 }); }
    fn get(r: &mut Reader<'_>) -> Option<Self> { Some(match u8::get(r)? { 0 => Self::Default, 1 => Self::Utf8, 2 => Self::Sgr, _ => return None }) }
}

impl Grid {
    /// The parts agree with each other, so nothing indexes past an end later.
    pub(crate) fn sound(&self, blank: bool) -> bool {
        let s = self.size();
        self.fits(blank) && self.pos().row < s.rows.max(1) && self.pos().col <= s.cols
    }
}
