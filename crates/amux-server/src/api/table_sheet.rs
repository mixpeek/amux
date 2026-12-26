//! A spreadsheet as a shared table, and a shared table as a file
//! (docs/design/platform-plan.md, journey 2).
//!
//! `POST /api/tables/import?app=&name=` takes the bytes of an .xlsx or a CSV. The first row names the
//! fields. Each column gets one kind, the narrowest that holds every value in it, so nothing is bent to
//! fit: `0044` stays text, and a column with one word in it is text throughout. A cell that cannot be kept
//! as it is (a formula error, a sheet over the limits) refuses the import and names the cell; a table is
//! never made from part of a sheet.
//!
//! `GET /api/tables/{id}/export` gives the rows and fields the asker may read, as CSV.
//!
//! This module reads and writes files only. Rows reach the table through `table_store`, with leave.

use super::access::{No, Res};
use calamine::{DataRef, Reader, Xlsx};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};

pub(super) const MAX_BYTES: usize = 20 * 1024 * 1024;
/// What a workbook may grow to when unpacked: a small file can hold a very large one. Counted by
/// unpacking it, since the size a zip states is whatever its maker wrote.
const MAX_UNPACKED: u64 = 100 * 1024 * 1024;
/// Cells and text kept, however few bytes said to keep them: one long string can be named by every cell.
/// Two imports at these limits hold several hundred megabytes; a small server needs a lower one.
const MAX_CELLS: usize = 2_000_000;
const MAX_TEXT: usize = 100 * 1024 * 1024;
pub(super) const MAX_IMPORT_ROWS: usize = 100_000;
const MAX_COLUMNS: usize = 200;
/// The largest whole number a spreadsheet, and JSON in a browser, keep exactly.
const EXACT: f64 = 9_007_199_254_740_992.0;

#[derive(Debug, Clone, PartialEq)]
enum Cell {
    Empty,
    Text(String),
    Number(f64),
    Bool(bool),
    Date(String),
}

#[derive(Debug)]
pub(super) struct Field {
    pub name: String,
    pub label: String,
    pub kind: &'static str,
}

#[derive(Debug)]
pub(super) struct Sheet {
    pub fields: Vec<Field>,
    pub rows: Vec<Map<String, Value>>,
}

impl Sheet {
    /// Each field and its kind, in the sheet's own order.
    pub fn kinds(&self) -> Vec<(String, String)> {
        self.fields.iter().map(|f| (f.name.clone(), f.kind.to_string())).collect()
    }
    /// What each column became, for the person to check.
    pub fn columns(&self) -> Value {
        self.fields.iter().map(|f| json!({ "column": f.label, "field": f.name, "kind": f.kind })).collect()
    }
}

/// `A1` for the first cell.
fn at(row: usize, col: usize) -> String {
    let (mut c, mut s) = (col + 1, String::new());
    while c > 0 {
        s.insert(0, (b'A' + ((c - 1) % 26) as u8) as char);
        c = (c - 1) / 26;
    }
    format!("{s}{}", row + 1)
}

/// The cells in use and nothing between them, held to the limits as each arrives. A sheet may put one
/// cell at A1 and the next at ALL1048576, so its size on paper is never what gets allocated.
#[derive(Default)]
struct Grid {
    rows: BTreeMap<usize, BTreeMap<usize, Cell>>,
    left: usize,
    right: usize,
    cells: usize,
    text: usize,
}

impl Grid {
    fn put(&mut self, row: usize, col: usize, c: Cell) -> Res<()> {
        if c == Cell::Empty {
            return Ok(());
        }
        (self.left, self.right) = if self.cells == 0 { (col, col) } else { (self.left.min(col), self.right.max(col)) };
        if self.right - self.left >= MAX_COLUMNS {
            return Err(No::bad("a sheet has 1 to 200 columns"));
        }
        self.cells += 1;
        if let Cell::Text(t) | Cell::Date(t) = &c {
            self.text += t.len();
        }
        if self.cells > MAX_CELLS || self.text > MAX_TEXT {
            return Err(No::bad("the sheet holds too much; split it into smaller ones"));
        }
        self.rows.entry(row).or_default().insert(col, c);
        let first = self.rows.first_key_value().map_or(row, |r| *r.0);
        let last = self.rows.last_key_value().map_or(row, |r| *r.0);
        if last - first > MAX_IMPORT_ROWS {
            return Err(No::bad("a sheet can have up to 100,000 rows"));
        }
        Ok(())
    }
}

pub(super) fn read(bytes: &[u8], sheet: Option<&str>) -> Res<Sheet> {
    if bytes.is_empty() {
        return Err(No::bad("send the file's bytes"));
    }
    if bytes.len() > MAX_BYTES {
        return Err(No::bad("a sheet can be up to 20 MB"));
    }
    shape(if bytes.starts_with(b"PK") { workbook(bytes, sheet)? } else { csv(bytes)? })
}

fn workbook(bytes: &[u8], sheet: Option<&str>) -> Res<Grid> {
    let unread = |e: String| No::bad(format!("this is not an Excel file amux can read: {e}"));
    let mut z = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| unread(e.to_string()))?;
    let mut left = MAX_UNPACKED;
    for i in 0..z.len() {
        let part = z.by_index(i).map_err(|e| unread(e.to_string()))?;
        let n = std::io::copy(&mut part.take(left + 1), &mut std::io::sink()).map_err(|e| unread(e.to_string()))?;
        left = left.checked_sub(n).ok_or_else(|| No::bad("the workbook is too large once unpacked"))?;
    }
    let mut wb: Xlsx<_> = Xlsx::new(Cursor::new(bytes)).map_err(|e| unread(e.to_string()))?;
    let names = wb.sheet_names();
    let name = match sheet {
        Some(s) => names.iter().find(|n| *n == s).ok_or_else(|| No::bad(format!("there is no sheet {s:?}; it has {}", names.join(", "))))?,
        None => names.first().ok_or_else(|| No::bad("the workbook has no sheet"))?,
    }.clone();
    let mut cells = wb.worksheet_cells_reader(&name).map_err(|e| unread(e.to_string()))?;
    let mut g = Grid::default();
    while let Some(cell) = cells.next_cell().map_err(|e| unread(e.to_string()))? {
        let (row, col) = (cell.get_position().0 as usize, cell.get_position().1 as usize);
        let text = |s: &str| if s.is_empty() { Cell::Empty } else { Cell::Text(s.to_string()) };
        g.put(row, col, match cell.get_value() {
            DataRef::Empty => Cell::Empty,
            DataRef::String(s) => text(s),
            DataRef::SharedString(s) => text(s),
            DataRef::Int(n) => Cell::Number(*n as f64),
            DataRef::Float(n) => Cell::Number(*n),
            DataRef::Bool(b) => Cell::Bool(*b),
            DataRef::DateTimeIso(s) => Cell::Date(s.clone()),
            DataRef::DurationIso(s) => text(s),
            DataRef::DateTime(t) => {
                let (y, m, d, h, min, s, _) = t.to_ymd_hms_milli();
                Cell::Date(if (h, min, s) == (0, 0, 0) { format!("{y:04}-{m:02}-{d:02}") } else { format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}") })
            }
            DataRef::Error(e) => return Err(No::bad(format!("cell {} holds the error {e}; fix it and import again", at(row, col)))),
        })?;
    }
    Ok(g)
}

/// CSV as spreadsheets write it: quoted fields, doubled quotes, line breaks inside quotes.
fn csv(bytes: &[u8]) -> Res<Grid> {
    let text = std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).map_err(|_| No::bad("the CSV is not UTF-8; save it as CSV UTF-8"))?;
    if text.contains('\0') {
        return Err(No::bad("this is not a CSV or an .xlsx file"));
    }
    let (mut g, mut row, mut col, mut cur) = (Grid::default(), 0, 0, String::new());
    let (mut quoted, mut was_quoted) = (false, false);
    let mut chars = text.chars().peekable();
    // Quotes say "this is text": "0044" in quotes and 0044 without are both kept as typed.
    let end = |cur: &mut String, was: &mut bool| {
        let s = std::mem::take(cur);
        if std::mem::take(was) && !s.is_empty() { Cell::Text(s) } else { plain(s) }
    };
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => { chars.next(); cur.push('"') }
            '"' if quoted => quoted = false,
            '"' if cur.is_empty() && !was_quoted => (quoted, was_quoted) = (true, true),
            ',' if !quoted => {
                g.put(row, col, end(&mut cur, &mut was_quoted))?;
                col += 1;
                // Counted while reading, so a line of five million commas stops here.
                if col >= MAX_COLUMNS * 2 {
                    return Err(No::bad("a sheet has 1 to 200 columns"));
                }
            }
            '\r' if !quoted && chars.peek() == Some(&'\n') => {}
            '\n' if !quoted => {
                g.put(row, col, end(&mut cur, &mut was_quoted))?;
                (row, col) = (row + 1, 0);
            }
            c => cur.push(c),
        }
    }
    if quoted {
        return Err(No::bad("the CSV ends inside a quoted field"));
    }
    g.put(row, col, end(&mut cur, &mut was_quoted))?;
    Ok(g)
}

/// An unquoted CSV value is a number or a yes-no only when it would be written back the same way.
fn plain(s: String) -> Cell {
    match s.as_str() {
        "" => Cell::Empty,
        "true" | "TRUE" => Cell::Bool(true),
        "false" | "FALSE" => Cell::Bool(false),
        t => match t.parse::<f64>() {
            Ok(n) if n.is_finite() && n.to_string() == t => Cell::Number(n),
            _ => Cell::Text(s),
        },
    }
}

/// A column's name as a field: small letters, digits and _, and not one already taken.
fn field_of(label: &str, i: usize, taken: &mut BTreeSet<String>) -> String {
    let mut s = String::new();
    for c in label.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() { s.push(c) } else if !s.ends_with('_') && !s.is_empty() { s.push('_') }
    }
    let s = s.trim_end_matches('_');
    let base: String = match s.chars().next() {
        None => format!("column_{}", i + 1),
        Some(c) if c.is_ascii_digit() => format!("c_{s}"),
        _ => s.to_string(),
    }.chars().take(34).collect();
    let mut name = base.clone();
    let mut n = 2;
    while !taken.insert(name.clone()) {
        name = format!("{base}_{n}");
        n += 1;
    }
    name
}

/// What a column can still be, as its cells are seen.
#[derive(Clone, Copy)]
struct Could { any: bool, whole: bool, number: bool, yes: bool, date: bool }

impl Could {
    const ANYTHING: Could = Could { any: false, whole: true, number: true, yes: true, date: true };
    fn see(&mut self, c: &Cell) {
        self.any |= *c != Cell::Empty;
        let (whole, number, yes, date) = match c {
            Cell::Empty => return,
            Cell::Number(n) => (n.fract() == 0.0 && n.abs() <= EXACT, true, false, false),
            Cell::Bool(_) => (false, false, true, false),
            Cell::Date(_) => (false, false, false, true),
            Cell::Text(_) => (false, false, false, false),
        };
        self.whole &= whole;
        self.number &= number;
        self.yes &= yes;
        self.date &= date;
    }
    fn kind(self) -> &'static str {
        match self {
            Could { any: false, .. } => "text",
            Could { whole: true, .. } => "whole",
            Could { number: true, .. } => "number",
            Could { yes: true, .. } => "yes-no",
            Could { date: true, .. } => "date",
            _ => "text",
        }
    }
}

fn shape(g: Grid) -> Res<Sheet> {
    let mut grid = g.rows.into_iter();
    // The first row with anything in it names the fields.
    let (_, head) = grid.next().ok_or_else(|| No::bad("the sheet is empty; its first row names the fields"))?;
    let body: Vec<BTreeMap<usize, Cell>> = grid.map(|r| r.1).collect();
    // A column with no name and nothing under it is not there. One with values is kept.
    let mut used: BTreeMap<usize, Could> = head.keys().map(|c| (*c, Could::ANYTHING)).collect();
    for (col, c) in body.iter().flatten() {
        used.entry(*col).or_insert(Could::ANYTHING).see(c);
    }
    let mut taken = BTreeSet::new();
    let fields: BTreeMap<usize, Field> = used.into_iter().map(|(i, could)| {
        let label = head.get(&i).map(text_of).unwrap_or_default();
        (i, Field { name: field_of(&label, i - g.left, &mut taken), label, kind: could.kind() })
    }).collect();
    let rows = body.into_iter().map(|r| {
        r.into_iter().filter_map(|(i, c)| {
            let f = fields.get(&i)?;
            let v = match (f.kind, &c) {
                ("whole", Cell::Number(n)) => json!(*n as i64),
                ("number", Cell::Number(n)) => json!(n),
                ("yes-no", Cell::Bool(b)) => json!(b),
                (_, c) => json!(text_of(c)),
            };
            Some((f.name.clone(), v))
        }).collect()
    }).collect();
    Ok(Sheet { fields: fields.into_values().collect(), rows })
}

fn text_of(c: &Cell) -> String {
    match c {
        Cell::Empty => String::new(),
        Cell::Text(s) | Cell::Date(s) => s.clone(),
        Cell::Number(n) => n.to_string(),
        Cell::Bool(b) => b.to_string(),
    }
}

/// Rows as CSV. Text a spreadsheet would run as a formula gets a leading apostrophe, which is how a
/// spreadsheet itself marks text: a table holds what strangers typed into a form.
pub(super) fn to_csv(fields: &[String], rows: &[Map<String, Value>]) -> String {
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    // Spaces before it, or the full-width form of the sign, do not stop a spreadsheet from running it.
    let runs = |s: &str| s.starts_with(['\t', '\r', '\n']) || s.trim_start().starts_with(['=', '+', '-', '@', '\u{ff1d}', '\u{ff0b}', '\u{ff0d}', '\u{ff20}']);
    let mut out = fields.iter().map(|f| quote(f)).collect::<Vec<_>>().join(",") + "\r\n";
    for r in rows {
        let line: Vec<String> = fields.iter().map(|f| match r.get(f) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) if runs(s) => quote(&format!("'{s}")),
            Some(Value::String(s)) => quote(s),
            Some(v) => v.to_string(),
        }).collect();
        out += &line.join(",");
        out += "\r\n";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(s: &str) -> Sheet {
        read(s.as_bytes(), None).unwrap()
    }
    fn why(s: &[u8]) -> String {
        read(s, None).unwrap_err().1["error"].as_str().unwrap().to_string()
    }

    #[test]
    fn each_column_gets_the_narrowest_kind_that_holds_every_value() {
        let s = sheet("Unit,Phone,Cost,Count,Paid,Mixed\r\n4B,0044 20,120.5,3,true,1\r\n\"5,C\",007,9,4,false,n/a\r\n");
        let kinds: Vec<_> = s.fields.iter().map(|f| (f.name.as_str(), f.kind)).collect();
        assert_eq!(kinds, [("unit", "text"), ("phone", "text"), ("cost", "number"), ("count", "whole"), ("paid", "yes-no"), ("mixed", "text")]);
        assert_eq!(json!(s.rows[1]), json!({"unit": "5,C", "phone": "007", "cost": 9.0, "count": 4, "paid": false, "mixed": "n/a"}));
        assert_eq!(s.rows[0]["mixed"], json!("1"), "a number in a text column is kept as it was written");
    }

    #[test]
    fn names_that_clash_or_cannot_be_fields_are_made_into_ones() {
        let s = sheet("Unit #,unit,2024,,Ünit\r\na,b,c,d,e\r\n");
        assert_eq!(s.fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["unit", "unit_2", "c_2024", "column_4", "nit"]);
        assert_eq!(s.fields[0].label, "Unit #");
    }

    #[test]
    fn numbers_a_spreadsheet_would_lose_stay_text() {
        let s = sheet("card,big\r\n4111111111111111111,1e400\r\n");
        assert_eq!(json!(s.rows[0]), json!({"card": "4111111111111111111", "big": "1e400"}));
    }

    #[test]
    fn quotes_breaks_and_a_byte_order_mark_are_read() {
        let s = sheet("\u{feff}a,b\n\"line 1\nline \"\"2\"\"\",x\n,\n");
        assert_eq!(s.rows.len(), 1, "a blank row is not a row");
        assert_eq!(s.rows[0]["a"], json!("line 1\nline \"2\""));
    }

    #[test]
    fn what_cannot_be_kept_whole_is_refused_and_says_why() {
        assert!(why(b"").contains("bytes"));
        assert!(why(b"a,b\n\"never closed").contains("quoted"));
        assert!(why(b"\xff\xfe\x00").contains("UTF-8"));
        assert!(why(b"PK not a zip").contains("Excel"));
        assert!(why(b"\n\n").contains("empty"));
        let many = "a\n".to_string() + &"1\n".repeat(MAX_IMPORT_ROWS + 1);
        assert!(why(many.as_bytes()).contains("100,000"));
    }

    #[test]
    fn an_export_reads_back_the_same_and_runs_no_formula() {
        let s = sheet("unit,cost\r\n\"say \"\"hi\"\"\",2.5\r\n4B,\r\n");
        let names: Vec<String> = s.fields.iter().map(|f| f.name.clone()).collect();
        assert_eq!(sheet(&to_csv(&names, &s.rows)).rows, s.rows);
        for t in ["=1", "  =1", "\u{ff1d}1", "\t=1", "+1", "-1", "@SUM(A1)", " \u{ff20}x"] {
            let bad = json!({ "unit": t }).as_object().unwrap().clone();
            assert!(to_csv(&names, &[bad]).contains(&format!("\"'{t}")), "{t:?}: a stranger's text must not run on the owner's computer");
        }
    }

    /// A workbook of one sheet, from its rows and shared strings as XML.
    fn xlsx(rows: &str, strings: &str) -> Vec<u8> {
        use std::io::Write;
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let main = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        let rel = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let pack = "http://schemas.openxmlformats.org/package/2006";
        for (name, body) in [
            ("[Content_Types].xml", format!("<Types xmlns=\"{pack}/content-types\"/>")),
            ("_rels/.rels", format!("<Relationships xmlns=\"{pack}/relationships\"><Relationship Id=\"r1\" Type=\"{rel}/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>")),
            ("xl/workbook.xml", format!("<workbook xmlns=\"{main}\" xmlns:r=\"{rel}\"><sheets><sheet name=\"S\" sheetId=\"1\" r:id=\"r1\"/></sheets></workbook>")),
            ("xl/_rels/workbook.xml.rels", format!("<Relationships xmlns=\"{pack}/relationships\"><Relationship Id=\"r1\" Type=\"{rel}/worksheet\" Target=\"worksheets/sheet1.xml\"/><Relationship Id=\"r2\" Type=\"{rel}/sharedStrings\" Target=\"sharedStrings.xml\"/></Relationships>")),
            ("xl/sharedStrings.xml", format!("<sst xmlns=\"{main}\">{strings}</sst>")),
            ("xl/worksheets/sheet1.xml", format!("<worksheet xmlns=\"{main}\"><sheetData>{rows}</sheetData></worksheet>")),
        ] {
            z.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    #[test]
    fn a_workbook_is_read_by_its_cells() {
        let b = xlsx(r#"<row r="3"><c r="B3" t="s"><v>0</v></c><c r="C3" t="s"><v>1</v></c></row><row r="5"><c r="B5" t="s"><v>2</v></c><c r="C5"><v>2.5</v></c></row>"#, "<si><t>Unit</t></si><si><t>Cost</t></si><si><t>4B</t></si>");
        let s = read(&b, None).unwrap();
        assert_eq!(s.fields.iter().map(|f| (f.name.as_str(), f.kind)).collect::<Vec<_>>(), [("unit", "text"), ("cost", "number")]);
        assert_eq!(json!(s.rows), json!([{"unit": "4B", "cost": 2.5}]));
        assert!(why_of(read(&b, Some("Nope"))).contains("no sheet"));
    }
    fn why_of(r: Res<Sheet>) -> String {
        r.unwrap_err().1["error"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_small_file_cannot_ask_for_a_large_amount_of_memory() {
        let start = std::time::Instant::now();
        // Two cells, a hundred million apart on paper.
        assert!(why_of(read(&xlsx(r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="500000"><c r="A500000"><v>1</v></c></row>"#, ""), None)).contains("100,000"));
        assert!(why_of(read(&xlsx(r#"<row r="1"><c r="A1"><v>1</v></c><c r="XFD1"><v>1</v></c></row>"#, ""), None)).contains("columns"));
        // One long string that every cell names.
        let cells: String = (1..=400).map(|r| format!(r#"<row r="{r}"><c r="A{r}" t="s"><v>0</v></c></row>"#)).collect();
        assert!(why_of(read(&xlsx(&cells, &format!("<si><t>{}</t></si>", "x".repeat(1 << 20))), None)).contains("too much"));
        // More than it may unpack to, whatever size it states.
        let mut b = xlsx("", &format!("<si><t>{}</t></si>", "x".repeat(MAX_UNPACKED as usize)));
        assert!(b.len() < MAX_BYTES, "it is small enough to be sent");
        assert!(why_of(read(&b, None)).contains("unpacked"));
        let stated = (MAX_UNPACKED as u32 + 60..MAX_UNPACKED as u32 + 200).map(u32::to_le_bytes).collect::<Vec<_>>();
        let mut lies = 0;
        for i in 0..b.len() - 4 {
            if stated.iter().any(|s| b[i..i + 4] == s[..]) {
                b[i..i + 4].copy_from_slice(&1000u32.to_le_bytes());
                lies += 1;
            }
        }
        assert!(lies > 0, "the stated size was found and changed");
        assert!(read(&b, None).is_err(), "a zip that lies about its size");
        assert!(why(&b",".repeat(5_000_000)).contains("columns"));
        assert!(start.elapsed().as_secs() < 90, "took {:?}", start.elapsed());
    }

    #[test]
    fn cells_are_named_the_way_a_spreadsheet_names_them() {
        assert_eq!([at(0, 0), at(9, 25), at(1, 26), at(0, 701)], ["A1", "Z10", "AA2", "ZZ1"]);
    }
}
