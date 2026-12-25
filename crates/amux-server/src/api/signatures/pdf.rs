//! The PDF side of Signatures: read an uploaded PDF, draw values onto its pages,
//! add the certificate pages, and leave a place for the seal (seal.rs).
//!
//! Positions are in points from the top-left corner of the page AS IT IS SHOWN:
//! after its crop box and its rotation. A browser drawing the page sees the same
//! corner, so a field lands where the sender put it on every page, including a
//! landscape scan stored sideways ([`Page::matrix`]).
//!
//! Text is drawn with an embedded, subset font (Inter), so a completed document
//! looks the same everywhere and can be searched. A character Inter has no shape
//! for (Chinese, Arabic) is drawn from the picture the signer's own browser made
//! of the same words.

use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream, StringFormat};
use std::collections::BTreeMap;
use std::io::Read;

pub const MAX_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_PAGES: usize = 500;
/// A signature picture larger than this is refused before it is unpacked.
pub const MAX_IMAGE_SIDE: u32 = 2400;

static REGULAR: &[u8] = include_bytes!("fonts/Inter-Regular.ttf");
static SEMIBOLD: &[u8] = include_bytes!("fonts/Inter-SemiBold.ttf");

type Res<T> = Result<T, String>;

fn e(x: impl std::fmt::Display) -> String {
    x.to_string()
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

/// One page, as shown.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Page {
    /// Width and height in points, after rotation.
    pub width: f32,
    pub height: f32,
    #[serde(skip)]
    pub rotate: i64,
    /// The visible box in the page's own space: x0, y0, x1, y1.
    #[serde(skip)]
    pub crop: [f32; 4],
}

impl Page {
    /// Shown space (origin bottom-left of the page as it is shown, y up) to the
    /// page's own space.
    pub fn matrix(&self) -> [f32; 6] {
        let [x0, y0, x1, y1] = self.crop;
        match self.rotate {
            90 => [0.0, 1.0, -1.0, 0.0, x1, y0],
            180 => [-1.0, 0.0, 0.0, -1.0, x1, y1],
            270 => [0.0, -1.0, 1.0, 0.0, x0, y1],
            _ => [1.0, 0.0, 0.0, 1.0, x0, y0],
        }
    }
}

#[derive(Debug)]
pub struct Info {
    pub pages: Vec<Page>,
    /// It already carries a digital signature, which stamping would break.
    pub signed: bool,
}

/// Open and check an uploaded PDF. The error is a sentence for the person who
/// chose the file.
pub fn open(bytes: &[u8]) -> Res<(Document, Info)> {
    if bytes.len() > MAX_BYTES {
        return Err(format!("This PDF is {:.0} MB. The limit is {} MB.", bytes.len() as f64 / 1048576.0, MAX_BYTES / 1048576));
    }
    if !bytes[..bytes.len().min(1024)].windows(5).any(|w| w == b"%PDF-") {
        return Err("This file is not a PDF.".into());
    }
    // A malformed file must cost its uploader an error, never the server a thread.
    let doc = std::panic::catch_unwind(|| Document::load_mem(bytes))
        .map_err(|_| "This PDF is damaged and could not be read.".to_string())?
        .map_err(|x| format!("This PDF could not be read ({x})."))?;
    if doc.is_encrypted() {
        return Err("This PDF is protected with a password. Save a copy without the password and use that.".into());
    }
    let ids: Vec<ObjectId> = doc.get_pages().into_values().collect();
    if ids.is_empty() {
        return Err("This PDF has no pages.".into());
    }
    if ids.len() > MAX_PAGES {
        return Err(format!("This PDF has {} pages. The limit is {MAX_PAGES}.", ids.len()));
    }
    let pages = ids.iter().map(|id| page_of(&doc, *id)).collect::<Res<Vec<_>>>()?;
    let signed = bytes.windows(10).any(|w| w == b"/ByteRange");
    Ok((doc, Info { pages, signed }))
}

fn resolve<'a>(doc: &'a Document, o: &'a Object) -> &'a Object {
    let mut at = o;
    for _ in 0..32 {
        match at {
            Object::Reference(id) => match doc.get_object(*id) {
                Ok(n) => at = n,
                Err(_) => return &Object::Null,
            },
            _ => return at,
        }
    }
    &Object::Null
}

/// A page attribute, its own or inherited from the page tree.
fn inherited(doc: &Document, page: ObjectId, key: &[u8]) -> Option<Object> {
    let mut at = page;
    for _ in 0..64 {
        let d = doc.get_object(at).ok()?.as_dict().ok()?;
        if let Ok(v) = d.get(key) {
            let v = resolve(doc, v);
            if !matches!(v, Object::Null) {
                return Some(v.clone());
            }
        }
        at = d.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}

fn real(v: f32) -> Object {
    Object::Real(v.into())
}

fn number(o: &Object) -> Option<f32> {
    match o {
        Object::Integer(i) => Some(*i as f32),
        Object::Real(r) => Some(*r as f32),
        _ => None,
    }
}

fn rect(doc: &Document, o: &Object) -> Option<[f32; 4]> {
    let a = o.as_array().ok()?;
    let v: Vec<f32> = a.iter().filter_map(|x| number(resolve(doc, x))).filter(|n| n.is_finite()).collect();
    let [a, b, c, d]: [f32; 4] = v.try_into().ok()?;
    Some([a.min(c), b.min(d), a.max(c), b.max(d)])
}

fn page_of(doc: &Document, id: ObjectId) -> Res<Page> {
    let media = inherited(doc, id, b"MediaBox").and_then(|o| rect(doc, &o)).unwrap_or([0.0, 0.0, 612.0, 792.0]);
    let crop = inherited(doc, id, b"CropBox").and_then(|o| rect(doc, &o)).map(|c| {
        [c[0].max(media[0]), c[1].max(media[1]), c[2].min(media[2]), c[3].min(media[3])]
    }).filter(|c| c[2] - c[0] > 1.0 && c[3] - c[1] > 1.0).unwrap_or(media);
    let rotate = inherited(doc, id, b"Rotate").and_then(|o| number(&o)).map(|r| (r as i64).rem_euclid(360)).unwrap_or(0);
    let (w, h) = (crop[2] - crop[0], crop[3] - crop[1]);
    if !(1.0..=20000.0).contains(&w) || !(1.0..=20000.0).contains(&h) {
        return Err("A page of this PDF has an impossible size.".into());
    }
    let (width, height) = if rotate == 90 || rotate == 270 { (h, w) } else { (w, h) };
    Ok(Page { width, height, rotate, crop })
}

// ---------------------------------------------------------------------------
// Fonts: a subset of Inter, embedded
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Face {
    Regular,
    Semibold,
}

impl Face {
    fn data(self) -> &'static [u8] {
        match self {
            Face::Regular => REGULAR,
            Face::Semibold => SEMIBOLD,
        }
    }
    fn parsed(self) -> Res<ttf_parser::Face<'static>> {
        ttf_parser::Face::parse(self.data(), 0).map_err(e)
    }
}

/// Whether every character of `s` has a shape in the bundled font.
pub fn can_draw(s: &str) -> bool {
    let Ok(f) = Face::Regular.parsed() else { return false };
    s.chars().all(|c| c.is_whitespace() || f.glyph_index(c).is_some())
}

/// Glyphs used so far, per face, and the object each face will become.
struct Fonts {
    ids: BTreeMap<Face, ObjectId>,
    used: BTreeMap<Face, BTreeMap<u16, char>>,
    faces: BTreeMap<Face, ttf_parser::Face<'static>>,
}

impl Fonts {
    fn new(doc: &mut Document) -> Res<Fonts> {
        let mut f = Fonts { ids: BTreeMap::new(), used: BTreeMap::new(), faces: BTreeMap::new() };
        for face in [Face::Regular, Face::Semibold] {
            f.ids.insert(face, doc.new_object_id());
            f.used.insert(face, BTreeMap::new());
            f.faces.insert(face, face.parsed()?);
        }
        Ok(f)
    }

    fn width(&self, face: Face, s: &str, size: f32) -> f32 {
        let f = &self.faces[&face];
        let units = f.units_per_em() as f32;
        s.chars().map(|c| f.glyph_index(c).and_then(|g| f.glyph_hor_advance(g)).unwrap_or(0) as f32).sum::<f32>() / units * size
    }

    /// `<hex> Tj` operand for `s`, remembering its glyphs.
    fn encode(&mut self, face: Face, s: &str) -> String {
        let f = &self.faces[&face];
        let used = self.used.entry(face).or_default();
        let mut out = String::with_capacity(s.len() * 4 + 2);
        out.push('<');
        for c in s.chars() {
            let g = f.glyph_index(c).map(|g| g.0).unwrap_or(0);
            used.entry(g).or_insert(c);
            out.push_str(&format!("{g:04X}"));
        }
        out.push('>');
        out
    }

    fn finish(self, doc: &mut Document) {
        for (face, used) in &self.used {
            let f = &self.faces[face];
            let units = f.units_per_em() as f32;
            let scale = |v: i16| (v as f32 / units * 1000.0).round() as i64;
            let name = match face {
                Face::Regular => "AMUXSG+Inter-Regular",
                Face::Semibold => "AMUXSG+Inter-SemiBold",
            };
            let mut s = Stream::new(dictionary! { "Length1" => face.data().len() as i64 }, subset(face.data(), used.keys().copied()));
            compress(&mut s);
            let file = doc.add_object(s);
            let b = f.global_bounding_box();
            let desc = doc.add_object(dictionary! {
                "Type" => "FontDescriptor", "FontName" => name, "Flags" => 4,
                "FontBBox" => vec![scale(b.x_min).into(), scale(b.y_min).into(), scale(b.x_max).into(), scale(b.y_max).into()],
                "ItalicAngle" => 0, "Ascent" => scale(f.ascender()), "Descent" => scale(f.descender()),
                "CapHeight" => scale(f.capital_height().unwrap_or(1490)), "StemV" => 80, "FontFile2" => file,
            });
            let mut widths: Vec<Object> = Vec::new();
            for g in used.keys() {
                let w = f.glyph_hor_advance(ttf_parser::GlyphId(*g)).unwrap_or(0) as f32 / units * 1000.0;
                widths.push((*g as i64).into());
                widths.push(Object::Array(vec![real(w)]));
            }
            let cid = doc.add_object(dictionary! {
                "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => name,
                "CIDSystemInfo" => dictionary! { "Registry" => Object::string_literal("Adobe"), "Ordering" => Object::string_literal("Identity"), "Supplement" => 0 },
                "FontDescriptor" => desc, "W" => widths, "CIDToGIDMap" => "Identity",
            });
            let mut map = Stream::new(Dictionary::new(), to_unicode(used).into_bytes());
            compress(&mut map);
            let map = doc.add_object(map);
            doc.objects.insert(self.ids[face], dictionary! {
                "Type" => "Font", "Subtype" => "Type0", "BaseFont" => name, "Encoding" => "Identity-H",
                "DescendantFonts" => vec![cid.into()], "ToUnicode" => map,
            }.into());
        }
    }

    fn resources(&self) -> Dictionary {
        dictionary! { "F1" => self.ids[&Face::Regular], "F2" => self.ids[&Face::Semibold] }
    }
}

fn compress(s: &mut Stream) {
    // Failing to compress leaves the stream as it was, which is a valid PDF.
    if let Err(error) = s.compress() {
        tracing::debug!(%error, "a PDF stream was written uncompressed");
    }
}

fn to_unicode(used: &BTreeMap<u16, char>) -> String {
    let mut s = String::from("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CMapType 2 def\n/CMapName /AmuxSign def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n");
    let rows: Vec<String> = used.iter().map(|(g, c)| {
        let mut b = [0u16; 2];
        let u: String = c.encode_utf16(&mut b).iter().map(|x| format!("{x:04X}")).collect();
        format!("<{g:04X}> <{u}>")
    }).collect();
    for chunk in rows.chunks(100) {
        s.push_str(&format!("{} beginbfchar\n{}\nendbfchar\n", chunk.len(), chunk.join("\n")));
    }
    s.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    s
}

fn be16(b: &[u8], at: usize) -> usize {
    b.get(at..at + 2).map(|x| u16::from_be_bytes([x[0], x[1]]) as usize).unwrap_or(0)
}
fn be32(b: &[u8], at: usize) -> usize {
    b.get(at..at + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]) as usize).unwrap_or(0)
}

/// The font with only the outlines of `keep` (and the parts they are built from).
/// Glyph numbers do not change, so nothing else has to be rewritten. The whole
/// font when it is not laid out as expected.
fn subset(font: &[u8], keep: impl Iterator<Item = u16>) -> Vec<u8> {
    let mut tables: BTreeMap<[u8; 4], &[u8]> = BTreeMap::new();
    for i in 0..be16(font, 4) {
        let r = 12 + i * 16;
        let (Some(tag), off, len) = (font.get(r..r + 4), be32(font, r + 8), be32(font, r + 12)) else { return font.to_vec() };
        let Some(body) = font.get(off..off + len) else { return font.to_vec() };
        tables.insert([tag[0], tag[1], tag[2], tag[3]], body);
    }
    let (Some(head), Some(loca), Some(glyf), Some(maxp)) = (tables.get(b"head"), tables.get(b"loca"), tables.get(b"glyf"), tables.get(b"maxp")) else {
        return font.to_vec();
    };
    let long = be16(head, 50) == 1;
    let n = be16(maxp, 4);
    let at = |g: usize| if long { be32(loca, g * 4) } else { be16(loca, g * 2) * 2 };
    let mut want: std::collections::BTreeSet<u16> = keep.collect();
    want.insert(0);
    let mut todo: Vec<u16> = want.iter().copied().collect();
    while let Some(g) = todo.pop() {
        let Some(d) = glyf.get(at(g as usize)..at(g as usize + 1)) else { continue };
        if d.len() < 10 || (be16(d, 0) as i16) >= 0 {
            continue;
        }
        let mut p = 10;
        while p + 4 <= d.len() {
            let (flags, part) = (be16(d, p), be16(d, p + 2) as u16);
            if want.insert(part) {
                todo.push(part);
            }
            p += 4 + if flags & 1 != 0 { 4 } else { 2 };
            p += if flags & 8 != 0 { 2 } else if flags & 0x40 != 0 { 4 } else if flags & 0x80 != 0 { 8 } else { 0 };
            if flags & 0x20 == 0 {
                break;
            }
        }
    }
    let (mut new_glyf, mut new_loca) = (Vec::new(), Vec::with_capacity((n + 1) * 4));
    for g in 0..n {
        new_loca.extend((new_glyf.len() as u32).to_be_bytes());
        if want.contains(&(g as u16)) {
            if let Some(d) = glyf.get(at(g)..at(g + 1)) {
                new_glyf.extend_from_slice(d);
                while new_glyf.len() % 4 != 0 {
                    new_glyf.push(0);
                }
            }
        }
    }
    new_loca.extend((new_glyf.len() as u32).to_be_bytes());
    let mut new_head = head.to_vec();
    new_head[8..12].fill(0);
    new_head[50..52].copy_from_slice(&1u16.to_be_bytes());
    let mut out: BTreeMap<[u8; 4], Vec<u8>> = BTreeMap::new();
    for t in [b"hhea", b"hmtx", b"maxp", b"cvt ", b"fpgm", b"prep"] {
        if let Some(b) = tables.get(t) {
            out.insert(*t, b.to_vec());
        }
    }
    out.insert(*b"head", new_head);
    out.insert(*b"loca", new_loca);
    out.insert(*b"glyf", new_glyf);
    let count = out.len() as u16;
    let entry = 15 - count.leading_zeros() as u16;
    let mut file = Vec::new();
    file.extend([0, 1, 0, 0]);
    for v in [count, 16 << entry, entry, count * 16 - (16 << entry)] {
        file.extend(v.to_be_bytes());
    }
    let sum = |b: &[u8]| b.chunks(4).fold(0u32, |s, c| {
        let mut w = [0u8; 4];
        w[..c.len()].copy_from_slice(c);
        s.wrapping_add(u32::from_be_bytes(w))
    });
    let mut off = 12 + out.len() * 16;
    let mut body = Vec::new();
    for (tag, b) in &out {
        file.extend(tag);
        file.extend(sum(b).to_be_bytes());
        file.extend((off as u32).to_be_bytes());
        file.extend((b.len() as u32).to_be_bytes());
        let mut padded = b.clone();
        while padded.len() % 4 != 0 {
            padded.push(0);
        }
        off += padded.len();
        body.extend(padded);
    }
    file.extend(body);
    file
}

// ---------------------------------------------------------------------------
// Signature pictures
// ---------------------------------------------------------------------------

/// A decoded picture: RGB and alpha, 8 bits each.
#[derive(Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    rgb: Vec<u8>,
    alpha: Vec<u8>,
}

/// Decode the PNG a browser's canvas writes: 8-bit RGB or RGBA, not interlaced.
/// Checked fully when it arrives, so a value that is accepted can always be drawn
/// and a bad picture never blocks the finished document. The size is bounded
/// before anything is unpacked.
pub fn png(bytes: &[u8]) -> Res<Image> {
    let bad = || "The signature picture could not be read. Draw or type it again.".to_string();
    if bytes.get(..8) != Some(&[0x89, b'P', b'N', b'G', 13, 10, 26, 10]) {
        return Err(bad());
    }
    let (mut p, mut idat, mut head) = (8, Vec::new(), None);
    while p + 12 <= bytes.len() {
        let len = be32(bytes, p);
        let (Some(tag), Some(body)) = (bytes.get(p + 4..p + 8), bytes.get(p + 8..(p + 8).saturating_add(len))) else { return Err(bad()) };
        match tag {
            b"IHDR" if len >= 13 => head = Some((be32(body, 0) as u32, be32(body, 4) as u32, body[8], body[9], body[12])),
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        p += 12 + len;
    }
    let (w, h, depth, color, interlace) = head.ok_or_else(bad)?;
    let channels = match color { 6 => 4usize, 2 => 3, _ => return Err(bad()) };
    if w == 0 || h == 0 || w > MAX_IMAGE_SIDE || h > MAX_IMAGE_SIDE || depth != 8 || interlace != 0 {
        return Err(bad());
    }
    let stride = w as usize * channels;
    let want = (stride + 1) * h as usize;
    let mut raw = Vec::with_capacity(want);
    flate2::read::ZlibDecoder::new(&idat[..]).take(want as u64 + 1).read_to_end(&mut raw).map_err(|_| bad())?;
    if raw.len() != want {
        return Err(bad());
    }
    let mut prev = vec![0u8; stride];
    let (mut rgb, mut alpha) = (Vec::with_capacity(w as usize * h as usize * 3), Vec::with_capacity(w as usize * h as usize));
    for row in raw.chunks_mut(stride + 1) {
        let (kind, line) = (row[0], &mut row[1..]);
        for i in 0..stride {
            let a = if i >= channels { line[i - channels] as i32 } else { 0 };
            let b = prev[i] as i32;
            let c = if i >= channels { prev[i - channels] as i32 } else { 0 };
            let add = match kind {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) / 2,
                4 => {
                    let q = a + b - c;
                    let (pa, pb, pc) = ((q - a).abs(), (q - b).abs(), (q - c).abs());
                    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
                }
                _ => return Err(bad()),
            };
            line[i] = (line[i] as i32 + add) as u8;
        }
        prev.copy_from_slice(line);
        for px in line.chunks(channels) {
            rgb.extend_from_slice(&px[..3]);
            alpha.push(if channels == 4 { px[3] } else { 255 });
        }
    }
    Ok(Image { width: w, height: h, rgb, alpha })
}

impl Image {
    /// Whether there is any ink: an empty canvas is not a signature.
    pub fn has_ink(&self) -> bool {
        self.alpha.iter().zip(self.rgb.chunks(3)).filter(|(a, c)| **a > 40 && c.iter().any(|v| *v < 235)).take(12).count() >= 12
    }

    fn object(&self, doc: &mut Document) -> ObjectId {
        let base = |cs: &str| dictionary! {
            "Type" => "XObject", "Subtype" => "Image", "Width" => self.width as i64, "Height" => self.height as i64,
            "ColorSpace" => cs, "BitsPerComponent" => 8,
        };
        let mut mask = Stream::new(base("DeviceGray"), self.alpha.clone());
        compress(&mut mask);
        let mask = doc.add_object(mask);
        let mut d = base("DeviceRGB");
        d.set("SMask", mask);
        let mut s = Stream::new(d, self.rgb.clone());
        compress(&mut s);
        doc.add_object(s)
    }
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// A box on a page: page number from 1, points from the top-left as shown.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Place {
    pub page: u32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub enum Mark {
    Text(String),
    Picture(Image),
    /// A ticked box.
    Check,
}

/// One page's worth of drawing operators in shown space, with y from the top.
struct Canvas {
    ops: String,
    images: Vec<(String, ObjectId)>,
    height: f32,
}

type Rgb = [f32; 3];
const INK: Rgb = [0.09, 0.11, 0.16];
const DIM: Rgb = [0.38, 0.42, 0.49];
const LINE: Rgb = [0.84, 0.86, 0.89];

impl Canvas {
    fn new(height: f32) -> Canvas {
        Canvas { ops: String::new(), images: Vec::new(), height }
    }

    /// Text with its baseline `y` points from the top.
    #[allow(clippy::too_many_arguments)]
    fn text(&mut self, fonts: &mut Fonts, face: Face, size: f32, color: Rgb, x: f32, y: f32, s: &str) {
        let f = if face == Face::Regular { "F1" } else { "F2" };
        let hex = fonts.encode(face, s);
        self.ops.push_str(&format!("BT /{f} {size:.2} Tf {:.3} {:.3} {:.3} rg {x:.2} {:.2} Td {hex} Tj ET\n", color[0], color[1], color[2], self.height - y));
    }

    fn line(&mut self, color: Rgb, x0: f32, x1: f32, y: f32) {
        let v = self.height - y;
        self.ops.push_str(&format!("{:.3} {:.3} {:.3} RG 0.6 w {x0:.2} {v:.2} m {x1:.2} {v:.2} l S\n", color[0], color[1], color[2]));
    }

    /// A picture fitted inside a box, its shape kept, sitting on the box's floor.
    fn picture(&mut self, doc: &mut Document, img: &Image, x: f32, y: f32, w: f32, h: f32) {
        let k = (w / img.width as f32).min(h / img.height as f32);
        let (iw, ih) = (img.width as f32 * k, img.height as f32 * k);
        let name = format!("Im{}", self.images.len() + 1);
        self.images.push((name.clone(), img.object(doc)));
        self.ops.push_str(&format!("q {iw:.3} 0 0 {ih:.3} {x:.2} {:.2} cm /{name} Do Q\n", self.height - y - h));
    }

    fn check(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let s = w.min(h);
        let (l, b) = (x + (w - s) / 2.0, self.height - y - h + (h - s) / 2.0);
        self.ops.push_str(&format!("{:.3} {:.3} {:.3} RG {:.2} w 1 J 1 j {:.2} {:.2} m {:.2} {:.2} l {:.2} {:.2} l S\n", INK[0], INK[1], INK[2],
            (s * 0.12).max(0.8), l + s * 0.2, b + s * 0.5, l + s * 0.42, b + s * 0.26, l + s * 0.82, b + s * 0.78));
    }

    fn form(self, doc: &mut Document, fonts: &Fonts, page: &Page) -> ObjectId {
        let mut x = Dictionary::new();
        for (n, id) in self.images {
            x.set(n, id);
        }
        let m = page.matrix();
        let mut s = Stream::new(dictionary! {
            "Type" => "XObject", "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), real(page.width), real(page.height)],
            "Matrix" => m.iter().map(|v| real(*v)).collect::<Vec<_>>(),
            "Resources" => dictionary! { "Font" => fonts.resources(), "XObject" => x },
        }, self.ops.into_bytes());
        compress(&mut s);
        doc.add_object(s)
    }
}

/// Draw `text` inside a box, shrunk to fit, never cut. Text that would be under
/// 5 points on one line wraps.
fn fit_text(c: &mut Canvas, fonts: &mut Fonts, p: &Place, text: &str) {
    let text = text.trim();
    let base = (p.h * 0.62).clamp(5.0, 12.0);
    let wide = fonts.width(Face::Regular, text, 1.0).max(0.001);
    let one = base.min((p.w - 2.0).max(4.0) / wide);
    if one >= 5.0 && !text.contains('\n') {
        c.text(fonts, Face::Regular, one, INK, p.x + 1.0, p.y + p.h / 2.0 + one * 0.36, text);
        return;
    }
    let mut size = base;
    loop {
        let lines = wrap(fonts, Face::Regular, size, text, (p.w - 2.0).max(4.0));
        if lines.len() as f32 * size * 1.25 <= p.h || size <= 3.0 {
            let mut y = p.y + size;
            for l in lines {
                c.text(fonts, Face::Regular, size, INK, p.x + 1.0, y, &l);
                y += size * 1.25;
            }
            return;
        }
        size -= 0.5;
    }
}

/// Lines no wider than `width`; a word longer than a line is broken.
fn wrap(fonts: &Fonts, face: Face, size: f32, text: &str, width: f32) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let joined = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if fonts.width(face, &joined, size) <= width {
                line = joined;
                continue;
            }
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }
            for ch in word.chars() {
                if !line.is_empty() && fonts.width(face, &format!("{line}{ch}"), size) > width {
                    out.push(std::mem::take(&mut line));
                }
                line.push(ch);
            }
        }
        out.push(line);
    }
    out
}

// ---------------------------------------------------------------------------
// The certificate
// ---------------------------------------------------------------------------

pub struct Signer {
    pub name: String,
    pub email: String,
    pub role: String,
    /// "Signed", "Approved" and so on.
    pub status: String,
    /// Label and value, such as ("Signed", "2026-12-24 22:10:03 UTC").
    pub facts: Vec<(String, String)>,
    pub signature: Option<Image>,
}

pub struct Certificate {
    pub title: String,
    pub id: String,
    pub sender: String,
    pub facts: Vec<(String, String)>,
    pub signers: Vec<Signer>,
    /// Time, what happened, where from.
    pub trail: Vec<(String, String, String)>,
    pub notes: Vec<String>,
}

struct Sheet<'a> {
    doc: &'a mut Document,
    fonts: &'a mut Fonts,
    done: Vec<Canvas>,
    c: Canvas,
    y: f32,
}

const PW: f32 = 612.0;
const PH: f32 = 792.0;
const M: f32 = 48.0;

impl Sheet<'_> {
    fn room(&mut self, need: f32) {
        if self.y + need > PH - M - 14.0 {
            let full = std::mem::replace(&mut self.c, Canvas::new(PH));
            self.done.push(full);
            self.y = M + 10.0;
        }
    }

    fn para(&mut self, face: Face, size: f32, color: Rgb, x: f32, width: f32, text: &str) {
        for l in wrap(self.fonts, face, size, text, width) {
            self.room(size * 1.4);
            self.y += size * 1.1;
            let y = self.y;
            self.c.text(self.fonts, face, size, color, x, y, &l);
            self.y += size * 0.35;
        }
    }

    fn fact(&mut self, label: &str, value: &str, x: f32, label_w: f32, width: f32) {
        let lines = wrap(self.fonts, Face::Regular, 8.5, value, width - label_w);
        self.room(12.5);
        self.y += 9.5;
        let y = self.y;
        self.c.text(self.fonts, Face::Regular, 8.5, DIM, x, y, label);
        for (i, l) in lines.iter().enumerate() {
            if i > 0 {
                self.room(12.5);
                self.y += 11.5;
            }
            let y = self.y;
            self.c.text(self.fonts, Face::Regular, 8.5, INK, x + label_w, y, l);
        }
        self.y += 3.0;
    }

    fn heading(&mut self, text: &str) {
        self.room(46.0);
        self.y += 24.0;
        let y = self.y;
        self.c.text(self.fonts, Face::Semibold, 11.5, INK, M, y, text);
        self.y += 6.0;
        let y = self.y;
        self.c.line(LINE, M, PW - M, y);
        self.y += 4.0;
    }
}

fn certificate(doc: &mut Document, fonts: &mut Fonts, cert: &Certificate) -> Vec<Canvas> {
    let mut s = Sheet { doc, fonts, done: vec![], c: Canvas::new(PH), y: M };
    s.para(Face::Semibold, 18.0, INK, M, PW - 2.0 * M, "Certificate of completion");
    s.y += 2.0;
    s.para(Face::Regular, 10.5, DIM, M, PW - 2.0 * M, &cert.title);
    s.y += 6.0;
    s.fact("Document ID", &cert.id, M, 104.0, PW - 2.0 * M);
    s.fact("Sent by", &cert.sender, M, 104.0, PW - 2.0 * M);
    for (k, v) in &cert.facts {
        s.fact(k, v, M, 104.0, PW - 2.0 * M);
    }
    s.heading(if cert.signers.len() == 1 { "Signer" } else { "Signers" });
    for p in &cert.signers {
        s.room(30.0 + 15.0 * p.facts.len() as f32);
        let top = s.y;
        s.y += 13.0;
        let y = s.y;
        s.c.text(s.fonts, Face::Semibold, 10.5, INK, M, y, &p.name);
        let w = s.fonts.width(Face::Semibold, &p.name, 10.5);
        let tag = format!("{}  ·  {}", p.role, p.status);
        s.c.text(s.fonts, Face::Regular, 8.5, DIM, (M + w + 10.0).min(PW - M - 160.0), y, &tag);
        s.y += 3.0;
        s.fact("Email", &p.email, M, 104.0, 330.0);
        for (k, v) in &p.facts {
            s.fact(k, v, M, 104.0, 330.0);
        }
        if let Some(img) = &p.signature {
            if top < s.y {
                s.c.picture(s.doc, img, PW - M - 150.0, top + 16.0, 150.0, 46.0);
                s.c.line(LINE, PW - M - 150.0, PW - M, top + 66.0);
                s.y = s.y.max(top + 70.0);
            }
        }
        s.y += 7.0;
        let y = s.y;
        s.c.line(LINE, M, PW - M, y);
    }
    s.heading("What happened");
    for (at, what, from) in &cert.trail {
        let lines = wrap(s.fonts, Face::Regular, 8.5, what, 230.0);
        let froms = wrap(s.fonts, Face::Regular, 7.5, from, 150.0);
        s.room(12.0 * lines.len().max(froms.len()) as f32 + 4.0);
        let top = s.y + 9.5;
        s.c.text(s.fonts, Face::Regular, 8.5, DIM, M, top, at);
        for (i, l) in lines.iter().enumerate() {
            s.c.text(s.fonts, Face::Regular, 8.5, INK, M + 122.0, top + 11.5 * i as f32, l);
        }
        for (i, l) in froms.iter().enumerate() {
            s.c.text(s.fonts, Face::Regular, 7.5, DIM, M + 364.0, top + 10.0 * i as f32, l);
        }
        s.y = top + 11.5 * (lines.len() as f32 - 1.0).max((froms.len() as f32 - 1.0) * 0.9) + 4.0;
    }
    s.y += 12.0;
    for n in &cert.notes {
        s.para(Face::Regular, 8.0, DIM, M, PW - 2.0 * M, n);
        s.y += 3.0;
    }
    let Sheet { mut done, c, .. } = s;
    done.push(c);
    let total = done.len();
    for (i, c) in done.iter_mut().enumerate() {
        c.text(fonts, Face::Regular, 7.5, DIM, M, PH - 28.0, &format!("{}  ·  certificate page {} of {total}", cert.id, i + 1));
    }
    done
}

// ---------------------------------------------------------------------------
// Putting it together
// ---------------------------------------------------------------------------

/// Where the seal goes (seal.rs fills it in).
pub struct SealSpot<'a> {
    pub name: &'a str,
    pub reason: &'a str,
    pub at: chrono::DateTime<chrono::Utc>,
}

/// Room for the seal: the signature, its certificates and a timestamp.
pub const SEAL_BYTES: usize = 16384;
/// What the four byte-range numbers are until the file is laid out.
pub const RANGE_HOLD: i64 = 9_999_999_999;

/// Draw `marks` on `src`, a small document ID on each page, then the certificate
/// and an unsigned seal when asked. Returns the finished file.
pub fn render(src: &[u8], marks: &[(Place, Mark)], id_line: Option<&str>, cert: Option<&Certificate>, seal: Option<&SealSpot>) -> Res<Vec<u8>> {
    let (mut doc, info) = open(src)?;
    let ids: Vec<ObjectId> = doc.get_pages().into_values().collect();
    let mut fonts = Fonts::new(&mut doc)?;
    for (i, page) in info.pages.iter().enumerate() {
        let mut c = Canvas::new(page.height);
        for (p, m) in marks.iter().filter(|(p, _)| p.page as usize == i + 1) {
            match m {
                Mark::Text(t) => fit_text(&mut c, &mut fonts, p, t),
                Mark::Picture(img) => c.picture(&mut doc, img, p.x, p.y, p.w, p.h),
                Mark::Check => c.check(p.x, p.y, p.w, p.h),
            }
        }
        if let Some(t) = id_line {
            c.text(&mut fonts, Face::Regular, 6.0, DIM, 18.0, 11.0, t);
        }
        let form = c.form(&mut doc, &fonts, page);
        let filled = take_widgets(&mut doc, ids[i])?;
        overlay(&mut doc, ids[i], form, &filled)?;
    }
    // What was typed into the file's own form is on the page now; the form is gone,
    // so nobody can type over a finished document.
    let cat = root(&doc)?;
    doc.get_object_mut(cat).and_then(|c| c.as_dict_mut()).map_err(e)?.remove(b"AcroForm");
    if let Some(cert) = cert {
        let sheet = Page { width: PW, height: PH, rotate: 0, crop: [0.0, 0.0, PW, PH] };
        for c in certificate(&mut doc, &mut fonts, cert) {
            let form = c.form(&mut doc, &fonts, &sheet);
            add_page(&mut doc, form)?;
        }
    }
    if let Some(s) = seal {
        seal_spot(&mut doc, ids[0], s)?;
    }
    fonts.finish(&mut doc);
    // Written as one plain file: an old cross-reference stream's keys in the
    // trailer would contradict the table that is written.
    for k in [&b"Prev"[..], b"XRefStm", b"W", b"Index", b"Filter", b"DecodeParms", b"Length", b"Type"] {
        doc.trailer.remove(k);
    }
    if doc.version.as_str() < "1.7" {
        doc.version = "1.7".into();
    }
    let mut out = Vec::new();
    doc.save_to(&mut out).map_err(e)?;
    Ok(out)
}

/// A drawing and where it goes: scale x, scale y, move x, move y.
type Placed = (ObjectId, [f32; 4]);

/// Take a page's form fields off it, returning what each one looked like.
fn take_widgets(doc: &mut Document, page: ObjectId) -> Res<Vec<Placed>> {
    let annots = doc.get_object(page).and_then(|p| p.as_dict()).map_err(e)?.get(b"Annots").ok()
        .and_then(|a| resolve(doc, a).as_array().ok().cloned()).unwrap_or_default();
    let (mut keep, mut out) = (Vec::new(), Vec::new());
    for a in &annots {
        let d = resolve(doc, a).as_dict().ok();
        if d.and_then(|d| d.get(b"Subtype").ok()).and_then(|s| s.as_name().ok()) != Some(b"Widget") {
            keep.push(a.clone());
        } else if let Some(p) = d.and_then(|d| appearance(doc, d)) {
            out.push(p);
        }
    }
    if keep.len() != annots.len() {
        doc.get_object_mut(page).and_then(|p| p.as_dict_mut()).map_err(e)?.set("Annots", keep);
    }
    Ok(out)
}

/// A form field's drawing, fitted to its rectangle (ISO 32000-1, 12.5.5).
fn appearance(doc: &Document, field: &Dictionary) -> Option<Placed> {
    let flags = field.get(b"F").ok().and_then(|f| resolve(doc, f).as_i64().ok()).unwrap_or(0);
    if flags & (2 | 32) != 0 {
        return None; // hidden, or not shown on screen
    }
    let to = rect(doc, resolve(doc, field.get(b"Rect").ok()?))?;
    let normal = resolve(doc, field.get(b"AP").ok()?).as_dict().ok()?.get(b"N").ok()?;
    let id = match resolve(doc, normal) {
        Object::Stream(_) => normal.as_reference().ok()?,
        Object::Dictionary(states) => states.get(field.get(b"AS").ok()?.as_name().ok()?).ok()?.as_reference().ok()?,
        _ => return None,
    };
    let form = &doc.get_object(id).ok()?.as_stream().ok()?.dict;
    let b = rect(doc, resolve(doc, form.get(b"BBox").ok()?))?;
    let m: Vec<f32> = form.get(b"Matrix").ok().and_then(|m| resolve(doc, m).as_array().ok())
        .map(|m| m.iter().filter_map(number).collect()).filter(|m: &Vec<f32>| m.len() == 6).unwrap_or_else(|| vec![1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let corners = [(b[0], b[1]), (b[2], b[1]), (b[0], b[3]), (b[2], b[3])].map(|(x, y)| (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]));
    let low = corners.iter().fold((f32::MAX, f32::MAX), |a, c| (a.0.min(c.0), a.1.min(c.1)));
    let high = corners.iter().fold((f32::MIN, f32::MIN), |a, c| (a.0.max(c.0), a.1.max(c.1)));
    let (w, h) = (high.0 - low.0, high.1 - low.1);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let (sx, sy) = ((to[2] - to[0]) / w, (to[3] - to[1]) / h);
    Some((id, [sx, sy, to[0] - low.0 * sx, to[1] - low.1 * sy]))
}

/// Put the form fields' drawings and then ours on top of a page. The page's own
/// drawing is wrapped, because one that ends with its coordinates moved would
/// move ours too.
fn overlay(doc: &mut Document, page: ObjectId, form: ObjectId, filled: &[Placed]) -> Res<()> {
    let mut res = inherited(doc, page, b"Resources").and_then(|o| o.as_dict().ok().cloned()).unwrap_or_default();
    let mut xo = res.get(b"XObject").ok().map(|o| resolve(doc, o)).and_then(|o| o.as_dict().ok().cloned()).unwrap_or_default();
    let mut ops = String::from("\nQ\n");
    let mut free = (0..).map(|i| format!("AmuxSign{i}"));
    for (id, at) in filled.iter().copied().chain([(form, [1.0, 1.0, 0.0, 0.0])]) {
        let name = free.find(|n| !xo.has(n.as_bytes())).ok_or("This PDF could not be drawn on.")?;
        ops.push_str(&format!("q {:.5} 0 0 {:.5} {:.3} {:.3} cm /{name} Do Q\n", at[0], at[1], at[2], at[3]));
        xo.set(name, id);
    }
    res.set("XObject", xo);
    let old: Vec<Object> = match doc.get_object(page).map_err(e)?.as_dict().map_err(e)?.get(b"Contents") {
        Ok(Object::Array(a)) => a.clone(),
        Ok(Object::Reference(r)) => match doc.get_object(*r) {
            Ok(Object::Array(a)) => a.clone(),
            _ => vec![Object::Reference(*r)],
        },
        _ => vec![],
    };
    let before = doc.add_object(Stream::new(Dictionary::new(), b"q\n".to_vec()));
    let after = doc.add_object(Stream::new(Dictionary::new(), ops.into_bytes()));
    let mut contents = vec![before.into()];
    contents.extend(old);
    contents.push(after.into());
    let d = doc.get_object_mut(page).map_err(e)?.as_dict_mut().map_err(e)?;
    d.set("Contents", contents);
    d.set("Resources", res);
    Ok(())
}

fn root(doc: &Document) -> Res<ObjectId> {
    doc.trailer.get(b"Root").and_then(|r| r.as_reference()).map_err(|_| "This PDF has no catalog.".to_string())
}

fn add_page(doc: &mut Document, form: ObjectId) -> Res<()> {
    let tree = doc.get_object(root(doc)?).and_then(|c| c.as_dict()).and_then(|c| c.get(b"Pages")).and_then(|p| p.as_reference()).map_err(e)?;
    let contents = doc.add_object(Stream::new(Dictionary::new(), b"q /AmuxSign0 Do Q".to_vec()));
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => tree, "Contents" => contents, "Rotate" => 0,
        "MediaBox" => vec![0.into(), 0.into(), real(PW), real(PH)],
        "CropBox" => vec![0.into(), 0.into(), real(PW), real(PH)],
        "Resources" => dictionary! { "XObject" => dictionary! { "AmuxSign0" => form } },
    });
    let mut kids = doc.get_object(tree).and_then(|t| t.as_dict()).and_then(|t| t.get(b"Kids")).map(|k| resolve(doc, k).clone()).ok()
        .and_then(|k| k.as_array().ok().cloned()).ok_or("This PDF's page list could not be read.")?;
    kids.push(page.into());
    let t = doc.get_object_mut(tree).map_err(e)?.as_dict_mut().map_err(e)?;
    let count = t.get(b"Count").ok().and_then(|c| c.as_i64().ok()).unwrap_or(kids.len() as i64 - 1);
    t.set("Kids", kids);
    t.set("Count", count + 1);
    Ok(())
}

/// A signature field nobody sees on the page, listed in the reader's signature
/// panel, with its value left blank at a known width.
fn seal_spot(doc: &mut Document, page: ObjectId, s: &SealSpot) -> Res<()> {
    let text = |t: &str| {
        if t.is_ascii() {
            return Object::string_literal(t);
        }
        let mut b = vec![0xFE, 0xFF];
        b.extend(t.encode_utf16().flat_map(|u| u.to_be_bytes()));
        Object::String(b, StringFormat::Hexadecimal)
    };
    let sig = doc.add_object(dictionary! {
        "Type" => "Sig", "Filter" => "Adobe.PPKLite", "SubFilter" => "ETSI.CAdES.detached",
        "ByteRange" => vec![0.into(), RANGE_HOLD.into(), RANGE_HOLD.into(), RANGE_HOLD.into()],
        "Contents" => Object::String(vec![0; SEAL_BYTES], StringFormat::Hexadecimal),
        "Name" => text(s.name), "Reason" => text(s.reason),
        "M" => Object::string_literal(s.at.format("D:%Y%m%d%H%M%S+00'00'").to_string()),
    });
    let field = doc.add_object(dictionary! {
        "Type" => "Annot", "Subtype" => "Widget", "FT" => "Sig", "T" => Object::string_literal("AmuxSeal"),
        "V" => sig, "P" => page, "Rect" => vec![0.into(), 0.into(), 0.into(), 0.into()], "F" => 132,
    });
    let mut annots = doc.get_object(page).and_then(|p| p.as_dict()).map_err(e)?.get(b"Annots").ok().map(|a| resolve(doc, a).clone())
        .and_then(|a| a.as_array().ok().cloned()).unwrap_or_default();
    annots.push(field.into());
    doc.get_object_mut(page).and_then(|p| p.as_dict_mut()).map_err(e)?.set("Annots", annots);
    let cat = root(doc)?;
    let form = dictionary! { "Fields" => vec![field.into()], "SigFlags" => 3 };
    let cat = doc.get_object_mut(cat).and_then(|c| c.as_dict_mut()).map_err(e)?;
    cat.set("AcroForm", form);
    // Usage rights and certification from an earlier life of the file name
    // signatures that no longer hold.
    cat.remove(b"Perms");
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A one-font PDF: each page `(w, h, rotate, crop)` with a line of text.
    pub(crate) fn sample(pages: &[(f32, f32, i64, Option<[f32; 4]>)]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let tree = doc.new_object_id();
        let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" });
        let kids: Vec<Object> = pages.iter().enumerate().map(|(i, (w, h, r, crop))| {
            // Ends with the coordinates moved, on purpose.
            let body = format!("BT /F1 14 Tf 60 {} Td (Agreement page {}) Tj ET 1 0 0 1 200 200 cm", h - 80.0, i + 1);
            let c = doc.add_object(Stream::new(Dictionary::new(), body.into_bytes()));
            let mut d = dictionary! {
                "Type" => "Page", "Parent" => tree, "Contents" => c, "Rotate" => *r,
                "MediaBox" => vec![0.into(), 0.into(), real(*w), real(*h)],
            };
            if let Some(c) = crop {
                d.set("CropBox", c.iter().map(|v| real(*v)).collect::<Vec<_>>());
            }
            doc.add_object(d).into()
        }).collect();
        doc.objects.insert(tree, dictionary! {
            "Type" => "Pages", "Count" => kids.len() as i64, "Kids" => kids,
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        }.into());
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => tree });
        doc.trailer.set("Root", cat);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    /// An RGBA PNG with a black bar in it, as a canvas would write one.
    pub(crate) fn scribble(w: u32, h: u32) -> Vec<u8> {
        use std::io::Write;
        let mut raw = Vec::new();
        for y in 0..h {
            raw.push(0);
            for x in 0..w {
                let on = y > h / 3 && y < h / 2 && x > 4 && x + 4 < w;
                raw.extend(if on { [10, 20, 60, 255] } else { [0, 0, 0, 0] });
            }
        }
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&raw).unwrap();
        let mut out = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10];
        let mut chunk = |t: &[u8], b: &[u8]| {
            out.extend((b.len() as u32).to_be_bytes());
            out.extend(t);
            out.extend(b);
            out.extend([0; 4]);
        };
        let mut head = Vec::new();
        head.extend(w.to_be_bytes());
        head.extend(h.to_be_bytes());
        head.extend([8, 6, 0, 0, 0]);
        chunk(b"IHDR", &head);
        chunk(b"IDAT", &z.finish().unwrap());
        chunk(b"IEND", b"");
        out
    }

    pub(crate) fn cert() -> Certificate {
        Certificate {
            title: "Master services agreement".into(),
            id: "sig_01TEST".into(),
            sender: "Ada Lovelace <ada@example.com>".into(),
            facts: vec![("Original SHA-256".into(), "ab".repeat(32))],
            signers: vec![Signer {
                name: "Zoë Müller-Łukasz".into(), email: "zoe@example.com".into(), role: "Customer".into(), status: "Signed".into(),
                facts: vec![("Signed".into(), "2026-12-24 22:10:03 UTC".into()), ("Verified by".into(), "Code sent to this email".into())],
                signature: Some(png(&scribble(300, 80)).unwrap()),
            }],
            trail: (0..60).map(|i| (format!("2026-12-24 22:{i:02}:00 UTC"), "Zoë Müller-Łukasz opened the document".into(), "203.0.113.9 · Safari on iPhone".into())).collect(),
            notes: vec!["Each signer agreed to sign electronically.".into()],
        }
    }

    #[test]
    fn a_page_is_measured_as_it_is_shown() {
        let b = sample(&[(612.0, 792.0, 0, None), (612.0, 792.0, 90, None), (612.0, 792.0, 0, Some([36.0, 50.0, 500.0, 700.0])), (400.0, 300.0, 270, None)]);
        let (_, i) = open(&b).unwrap();
        let s: Vec<(f32, f32)> = i.pages.iter().map(|p| (p.width, p.height)).collect();
        assert_eq!(s, vec![(612.0, 792.0), (792.0, 612.0), (464.0, 650.0), (300.0, 400.0)]);
        assert!(!i.signed);
        // The shown top-left corner of each, in the page's own space.
        let corner = |p: &Page| { let m = p.matrix(); (m[2] * p.height + m[4], m[3] * p.height + m[5]) };
        assert_eq!(i.pages.iter().map(corner).collect::<Vec<_>>(), vec![(0.0, 792.0), (0.0, 0.0), (36.0, 700.0), (400.0, 300.0)]);
    }

    #[test]
    fn a_file_that_cannot_be_used_says_why() {
        assert_eq!(open(b"hello").unwrap_err(), "This file is not a PDF.");
        assert!(open(b"%PDF-1.7\ngarbage").unwrap_err().starts_with("This PDF"));
        assert!(open(&vec![0; MAX_BYTES + 1]).unwrap_err().contains("The limit is 25 MB"));
    }

    #[test]
    fn a_finished_document_opens_again_with_its_certificate_and_an_empty_seal() {
        let src = sample(&[(612.0, 792.0, 0, None), (612.0, 792.0, 90, None)]);
        let at = |page, x, y, w, h| Place { page, x, y, w, h };
        let marks = vec![
            (at(1, 72.0, 600.0, 180.0, 40.0), Mark::Picture(png(&scribble(400, 120)).unwrap())),
            (at(1, 300.0, 610.0, 60.0, 18.0), Mark::Text("A very long company name that must shrink".into())),
            (at(2, 20.0, 30.0, 14.0, 14.0), Mark::Check),
        ];
        let seal = SealSpot { name: "Contoso", reason: "Completed", at: chrono::Utc::now() };
        let out = render(&src, &marks, Some("Document sig_01TEST"), Some(&cert()), Some(&seal)).unwrap();
        let (_, i) = open(&out).unwrap();
        assert_eq!(i.pages.len(), 4, "two pages and a two page certificate");
        assert!(i.signed);
        assert!(out.len() < 140_000, "fonts are cut down to the glyphs used: {}", out.len());
        assert_eq!(out.windows(10).filter(|w| *w == b"9999999999").count(), 3);
    }

    #[test]
    fn a_filled_form_field_becomes_part_of_the_page() {
        let mut doc = Document::load_mem(&sample(&[(612.0, 792.0, 0, None)])).unwrap();
        let page = *doc.get_pages().get(&1).unwrap();
        let look = doc.add_object(Stream::new(dictionary! { "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 50.into(), 10.into()] }, b"0 0 50 10 re f".to_vec()));
        let field = doc.add_object(dictionary! { "Subtype" => "Widget", "FT" => "Tx", "Rect" => vec![100.into(), 200.into(), 200.into(), 220.into()], "AP" => dictionary! { "N" => look } });
        let link = doc.add_object(dictionary! { "Subtype" => "Link" });
        doc.get_object_mut(page).unwrap().as_dict_mut().unwrap().set("Annots", vec![field.into(), link.into()]);
        assert_eq!(take_widgets(&mut doc, page).unwrap(), vec![(look, [2.0, 2.0, 100.0, 200.0])]);
        let left = doc.get_object(page).unwrap().as_dict().unwrap().get(b"Annots").unwrap().as_array().unwrap();
        assert_eq!(left, &vec![Object::Reference(link)], "a link stays");
    }

    #[test]
    fn a_picture_is_checked_before_it_is_accepted() {
        assert!(png(&scribble(300, 80)).unwrap().has_ink());
        assert!(png(b"AAAA").is_err());
        let mut huge = scribble(10, 10);
        huge[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        assert!(png(&huge).is_err(), "a small file that claims to be enormous is refused before it is unpacked");
        let mut cut = scribble(40, 40);
        cut.truncate(60);
        assert!(png(&cut).is_err());
        let blank = Image { width: 4, height: 4, rgb: vec![0; 48], alpha: vec![0; 16] };
        assert!(!blank.has_ink());
    }

    #[test]
    fn the_font_covers_european_names_and_says_when_it_cannot() {
        assert!(can_draw("Zoë Łukasz Ωmega Жанна O’Brien"));
        assert!(!can_draw("山田太郎"));
    }
}
