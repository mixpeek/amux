//! Meeting notes as blocks that know who wrote them and where they came from
//! (owner, 2026-12-21, MSG-160399).
//!
//! `{"id":"b7","kind":"bullet","text":"...","by":"model","note_line":null,"src":["system-0-42"],"at_ms":61200}`
//!
//! The helper answers in blocks; nothing it says about them is taken on trust.
//! `by: "you"` is set here, only where a block is one of the typed lines word for
//! word or a line the person edited. Every typed line is in the notes exactly
//! once. A source that is not a line of the transcript is dropped. Writing the
//! notes again keeps what is yours.

use serde_json::{json, Value};
use std::collections::HashMap;

/// A line the person typed: what it says, and when when it was stamped.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Typed {
    pub text: String,
    pub at_ms: Option<i64>,
}

/// `[12:34] words` or `[1:02:03] words`, or plain words.
fn stamped(l: &str) -> Typed {
    let plain = Typed { text: l.trim().to_string(), at_ms: None };
    let Some((t, rest)) = l.trim().strip_prefix('[').and_then(|r| r.split_once(']')) else { return plain };
    let Some(n) = t.split(':').map(|p| p.trim().parse::<i64>().ok().filter(|n| *n >= 0)).collect::<Option<Vec<i64>>>() else { return plain };
    if !(2..=3).contains(&n.len()) || rest.trim().is_empty() {
        return plain;
    }
    Typed { text: rest.trim().to_string(), at_ms: Some(n.iter().fold(0, |a, b| a * 60 + b) * 1000) }
}

pub(crate) fn typed_lines(notes: &str) -> Vec<Typed> {
    notes.lines().filter(|l| !l.trim().is_empty()).map(stamped).collect()
}

/// The same words, whatever the case, the spacing or a list marker in front.
fn same(a: &str, b: &str) -> bool {
    let n = |s: &str| s.trim().trim_start_matches(['-', '*', '•']).split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    n(a) == n(b)
}

/// The blocks a person made theirs, to carry into notes written again.
pub(crate) fn yours(notes: &Value) -> Vec<Value> {
    let from = if notes["blocks"].is_array() { &notes["blocks"] } else { &notes["kept"] };
    from.as_array().into_iter().flatten().filter(|b| b["edited"] == true).cloned().collect()
}

/// The helper's blocks, checked. `lines` are the transcript's, `kept` what the
/// person edited in the notes before these.
pub(crate) fn checked(answer: &Value, typed: &[Typed], lines: &[Value], kept: &[Value]) -> Vec<Value> {
    let at: HashMap<&str, i64> = lines.iter().filter_map(|s| Some((s["id"].as_str()?, s["from_ms"].as_i64()?))).collect();
    // An edited typed line stands in for the line it was.
    let edited: HashMap<usize, &Value> = kept.iter().filter_map(|b| Some((b["note_line"].as_u64()? as usize, b))).collect();
    let mut used = vec![false; typed.len()];
    let mut out: Vec<Value> = Vec::new();
    let place = |n: usize, src: &[&str], used: &mut Vec<bool>, out: &mut Vec<Value>, at_end: bool| {
        if std::mem::replace(&mut used[n], true) {
            return;
        }
        let b = match edited.get(&n) {
            Some(b) => (*b).clone(),
            None => json!({"kind": "bullet", "text": typed[n].text, "by": "you", "note_line": n, "src": src,
                "at_ms": src.iter().filter_map(|s| at.get(s)).min().copied().or(typed[n].at_ms)}),
        };
        // One the helper left out goes back after the typed line before it.
        let i = if at_end { out.len() } else {
            out.iter().rposition(|x| x["note_line"].as_u64().is_some_and(|m| (m as usize) < n)).map(|i| i + 1).unwrap_or(0)
        };
        out.insert(i, b);
    };
    for b in answer.as_array().into_iter().flatten() {
        let Some(text) = b["text"].as_str().map(str::trim).filter(|t| !t.is_empty()) else { continue };
        let kind = b["kind"].as_str().filter(|k| ["heading", "bullet", "text"].contains(k)).unwrap_or("bullet");
        let src: Vec<&str> = b["src"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|s| at.contains_key(s)).collect();
        let named = b["note_line"].as_u64().map(|n| n as usize).filter(|n| *n < typed.len());
        let exact = named.filter(|n| same(text, &typed[*n].text)).or_else(|| typed.iter().position(|t| same(text, &t.text)));
        if let (Some(n), true) = (exact, kind != "heading") {
            place(n, &src, &mut used, &mut out, true);
            continue;
        }
        // Reworded: the person's own words first, this below them as an addition.
        if let Some(n) = named { place(n, &[], &mut used, &mut out, true); }
        // What the person edited an earlier version of is not said again.
        if kept.iter().any(|k| k["orig"].as_str().is_some_and(|o| same(o, text)) || k["text"].as_str().is_some_and(|o| same(o, text))) {
            continue;
        }
        out.push(json!({"kind": kind, "text": text, "by": "model", "src": src, "at_ms": src.iter().map(|s| at[s]).min()}));
    }
    for n in 0..typed.len() { place(n, &[], &mut used, &mut out, false); }
    for k in kept {
        let placed = k["note_line"].as_u64().is_some_and(|n| (n as usize) < typed.len());
        if !placed { out.push(k.clone()); }
    }
    // Edited blocks keep their id; the rest are numbered around them.
    let taken: Vec<String> = kept.iter().filter_map(|k| k["id"].as_str().map(str::to_string)).collect();
    let mut n = 0;
    for b in out.iter_mut().filter(|b| b["id"].is_null()) {
        loop {
            n += 1;
            if !taken.contains(&format!("b{n}")) { break; }
        }
        b["id"] = json!(format!("b{n}"));
    }
    out
}

/// The person rewrote a block: it is theirs, and what it said is kept.
pub(crate) fn edit(blocks: &mut Value, id: &str, text: &str) -> Result<(), String> {
    let text = text.trim();
    if text.is_empty() || text.len() > 20_000 {
        return Err("a line of notes needs some text, 20,000 characters at most".into());
    }
    let b = blocks.as_array_mut().and_then(|a| a.iter_mut().find(|b| b["id"] == id)).ok_or("no such line in these notes")?;
    if b["text"] == text {
        return Ok(());
    }
    if b["orig"].is_null() { b["orig"] = b["text"].clone(); }
    b["text"] = json!(text);
    b["by"] = json!("you");
    b["edited"] = json!(true);
    Ok(())
}

pub(crate) fn markdown(blocks: &Value) -> String {
    let mut s = String::new();
    let mut was = "";
    for b in blocks.as_array().into_iter().flatten() {
        let (kind, text) = (b["kind"].as_str().unwrap_or("bullet"), b["text"].as_str().unwrap_or(""));
        if !s.is_empty() && !(kind == "bullet" && was == "bullet") { s.push('\n'); }
        s.push_str(&match kind { "heading" => format!("## {text}\n"), "text" => format!("{text}\n"), _ => format!("- {text}\n") });
        was = kind;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines() -> Vec<Value> {
        vec![json!({"id": "system-0-1", "from_ms": 4000}), json!({"id": "mic-0-2", "from_ms": 9000})]
    }
    fn show(b: &[Value]) -> Vec<(&str, &str)> {
        b.iter().map(|b| (b["by"].as_str().unwrap(), b["text"].as_str().unwrap())).collect()
    }

    #[test]
    fn every_typed_line_is_there_once_as_typed_and_is_yours() {
        let typed = typed_lines("[1:05] Launch in March\n\nask Dana   about budget\nhire a designer\n");
        assert_eq!(typed[0], Typed { text: "Launch in March".into(), at_ms: Some(65_000) });
        let a = json!([
            {"kind": "heading", "text": "Launch"},
            {"text": "launch in  march", "note_line": 0, "src": ["system-0-1", "system-0-77"], "by": "you"},
            {"text": "Launch in March", "note_line": 0},
            {"text": "Dana owns the budget and answers Friday", "note_line": 1, "src": ["mic-0-2"], "by": "you"},
            {"text": "The review took longer", "src": ["made-up"], "by": "you"},
        ]);
        let b = checked(&a, &typed, &lines(), &[]);
        assert_eq!(show(&b), [("model", "Launch"), ("you", "Launch in March"), ("you", "ask Dana   about budget"), ("you", "hire a designer"),
            ("model", "Dana owns the budget and answers Friday"), ("model", "The review took longer")]);
        assert_eq!(b[1]["src"], json!(["system-0-1"]), "a source that is not a line is dropped");
        assert_eq!(b[5]["src"], json!([]));
        assert_eq!((b[1]["at_ms"].as_i64(), b[4]["at_ms"].as_i64()), (Some(4000), Some(9000)));
        let mut ids: Vec<&str> = b.iter().map(|x| x["id"].as_str().unwrap()).collect();
        ids.sort_unstable(); ids.dedup();
        assert_eq!(ids.len(), b.len());
    }

    #[test]
    fn an_edited_block_survives_notes_written_again() {
        let typed = typed_lines("ship it");
        let first = json!([{"text": "The team meets Monday", "src": ["system-0-1"]}, {"text": "ship it", "note_line": 0}]);
        let mut notes = json!({"blocks": checked(&first, &typed, &lines(), &[])});
        edit(&mut notes["blocks"], "b1", "The team meets Tuesday").unwrap();
        edit(&mut notes["blocks"], "b2", "ship it on Friday").unwrap();
        assert_eq!(notes["blocks"][0]["orig"], "The team meets Monday");
        assert_eq!(notes["blocks"][0]["src"], json!(["system-0-1"]));
        // The helper says the old line again, a new one, and the typed line.
        let again = json!([{"text": "the team meets monday"}, {"text": "New point"}, {"text": "ship it", "note_line": 0}]);
        let b = checked(&again, &typed, &lines(), &yours(&notes));
        assert_eq!(show(&b), [("model", "New point"), ("you", "ship it on Friday"), ("you", "The team meets Tuesday")]);
        // Twice more, through a failed attempt that holds only what was kept.
        let b = checked(&json!([]), &typed, &lines(), &yours(&json!({"kept": yours(&json!({"blocks": b}))})));
        assert_eq!(show(&b), [("you", "ship it on Friday"), ("you", "The team meets Tuesday")]);
        assert!(edit(&mut notes["blocks"], "b99", "x").is_err() && edit(&mut notes["blocks"], "b1", "  ").is_err());
    }

    #[test]
    fn blocks_are_written_as_markdown() {
        let b = json!([{"kind": "heading", "text": "Launch"}, {"kind": "bullet", "text": "a"}, {"kind": "bullet", "text": "b"}, {"kind": "text", "text": "c"}]);
        assert_eq!(markdown(&b), "## Launch\n\n- a\n- b\n\nc\n");
    }
}
