//! Who talked, how much and how (owner, 2026-12-23, MSG-164008). Counted from
//! the transcript's own lines when a recording is opened: no model call, and
//! nothing stored that could disagree with the transcript.
//!
//! `insights` on `GET /api/recordings/{id}`:
//! ```text
//! {"questions": 7, "speakers": [{"name":"Them","talk_ms":61200,"share_pct":71,"words":180,
//!   "words_per_min":176,"longest_ms":32000,"turns":6,"questions":4,"fillers":3}]}
//! ```

use serde_json::{json, Value};
use std::collections::BTreeMap;

/// A turn goes on across a silence this long; past it, the next line is a new one.
const TURN_GAP_MS: i64 = 5_000;
const FILLERS: [&str; 7] = ["um", "uh", "umm", "uhh", "erm", "hmm", "mhm"];

#[derive(Default)]
struct Voice {
    talk_ms: i64,
    words: usize,
    longest_ms: i64,
    turns: usize,
    questions: usize,
    fillers: usize,
}

/// The side a line is from and its words without the label.
fn side(s: &Value) -> (&str, &str) {
    let text = s["text"].as_str().unwrap_or("").trim();
    if let Some(name) = s["who"].as_str().filter(|n| !n.is_empty()) {
        return (name, s["said"].as_str().unwrap_or(text).trim());
    }
    for who in ["You", "Them"] {
        if let Some(rest) = text.strip_prefix(who).and_then(|r| r.strip_prefix(':')) {
            return (who, rest.trim());
        }
    }
    match s["track"].as_str() {
        Some("system") => ("Them", text),
        Some("mic") => ("You", text),
        _ => ("Everyone", text),
    }
}

/// None when no line says anything.
pub(crate) fn of(segments: &Value) -> Option<Value> {
    let mut lines: Vec<(i64, i64, &str, &str)> = segments.as_array()?.iter()
        .filter(|s| s["echo"] != true)
        .filter_map(|s| {
            let (from, to) = (s["from_ms"].as_i64()?, s["to_ms"].as_i64()?);
            let (who, said) = side(s);
            (!said.is_empty() && to >= from).then_some((from, to, who, said))
        }).collect();
    lines.sort_by_key(|l| (l.0, l.1));
    let mut voices: BTreeMap<&str, Voice> = BTreeMap::new();
    // The turn being counted: whose, since when, until when.
    let mut turn: Option<(&str, i64, i64)> = None;
    for (from, to, who, said) in lines {
        let v = voices.entry(who).or_default();
        v.talk_ms += to - from;
        v.questions += said.matches('?').count();
        for w in said.split_whitespace() {
            v.words += 1;
            let w = w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
            if FILLERS.contains(&w.as_str()) { v.fillers += 1; }
        }
        let since = match turn {
            Some((w, since, end)) if w == who && from - end <= TURN_GAP_MS => since,
            _ => { v.turns += 1; from }
        };
        let end = match turn { Some((w, s, e)) if w == who && s == since => e.max(to), _ => to };
        v.longest_ms = v.longest_ms.max(end - since);
        turn = Some((who, since, end));
    }
    if voices.is_empty() {
        return None;
    }
    let total: i64 = voices.values().map(|v| v.talk_ms).sum();
    let questions: usize = voices.values().map(|v| v.questions).sum();
    let pct = |ms: i64| if total > 0 { (ms as f64 * 100.0 / total as f64).round() as i64 } else { 0 };
    // Under 5 s of speech a pace is noise.
    let pace = |v: &Voice| (v.talk_ms >= 5_000).then(|| (v.words as f64 * 60_000.0 / v.talk_ms as f64).round() as i64);
    let mut speakers: Vec<Value> = voices.iter().map(|(name, v)| json!({
        "name": name, "talk_ms": v.talk_ms, "share_pct": pct(v.talk_ms), "words": v.words, "words_per_min": pace(v),
        "longest_ms": v.longest_ms, "turns": v.turns, "questions": v.questions, "fillers": v.fillers})).collect();
    speakers.sort_by_key(|s| -s["talk_ms"].as_i64().unwrap_or(0));
    Some(json!({"questions": questions, "speakers": speakers}))
}

/// The helper's chapters, each at a line that exists, in time order. A chapter
/// whose line is not in the transcript is dropped. `points` are the two to four
/// short lines under its title.
pub(crate) fn chapters(answer: &Value, lines: &[Value]) -> Vec<Value> {
    let mut out: Vec<(i64, Value)> = answer.as_array().into_iter().flatten().filter_map(|c| {
        let title = c["title"].as_str().map(str::trim).filter(|t| !t.is_empty())?;
        let src = c["src"].as_str().or_else(|| c["src"][0].as_str())?;
        let at = lines.iter().find(|l| l["id"] == src)?["from_ms"].as_i64()?;
        let points: Vec<&str> = c["points"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim)
            .filter(|p| !p.is_empty()).take(4).collect();
        Some((at, json!({"title": title, "src": [src], "at_ms": at, "points": points})))
    }).collect();
    out.sort_by_key(|c| c.0);
    out.dedup_by_key(|c| c.0);
    out.into_iter().map(|c| c.1).collect()
}

/// Who the other side of a call is, when that is one person: the name somebody
/// typed, else the calendar event's only other guest. "" keeps "Them".
pub(crate) fn them_name(sidecar: &Value) -> String {
    let own = sidecar["them"].as_str().map(str::trim).filter(|s| !s.is_empty());
    own.or(sidecar["meeting"]["with"].as_str()).unwrap_or("").to_string()
}

/// The one other guest of a calendar event (Google's attendee objects), or None
/// when there are more, none, or no way to tell which guest is the owner. Rooms
/// and people who declined do not count.
pub(crate) fn only_other(attendees: &Value) -> Option<String> {
    let all: Vec<&Value> = attendees.as_array()?.iter().filter(|a| {
        // A room is a guest too; the synced copy keeps only its address.
        a["resource"] != true && !a["email"].as_str().is_some_and(|e| e.ends_with("resource.calendar.google.com"))
    }).collect();
    if !all.iter().any(|a| a["self"] == true) {
        return None;
    }
    let mut others = all.into_iter().filter(|a| a["self"] != true && a["responseStatus"] != "declined" && a["response_status"] != "declined");
    let one = others.next()?;
    if others.next().is_some() {
        return None;
    }
    let named = one["displayName"].as_str().or(one["display_name"].as_str()).map(str::trim).filter(|n| !n.is_empty() && !n.contains('@'));
    if let Some(n) = named {
        return Some(n.to_string());
    }
    // sarah.jones@example.com reads as Sarah Jones.
    let local = one["email"].as_str()?.split('@').next()?;
    let words: Vec<String> = local.split(['.', '_', '-']).filter(|w| !w.is_empty()).map(|w| {
        let mut c = w.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    }).collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// The shapes notes can take: id, name, and what the helper is told.
pub(crate) const FORMATS: [(&str, &str, &str); 7] = [
    ("general", "General", "headings for the subjects discussed, in order"),
    ("one_on_one", "1:1", "headings for how things are going, what is in the way, feedback given either way, and what each person will do next"),
    ("customer", "Customer call", "headings for who they are and what they use now, the problem in their words, what they need, objections and open questions, and the agreed next step"),
    ("interview", "Interview", "headings for background, evidence for each skill discussed with what the candidate actually said, their questions, and what is still unknown; give no verdict"),
    ("standup", "Standup", "one heading per person or area, each with what is done, what is next and what is blocked"),
    ("review", "Project review", "headings for status against the plan, risks, decisions needed, and changes to dates or scope"),
    ("brainstorm", "Brainstorm", "headings for the question being answered, the ideas grouped by theme, and the ones people wanted to pursue"),
];

/// What the prompt says about the shape: the one chosen, or the list to pick from.
pub(crate) fn format_ask(chosen: &str) -> String {
    match FORMATS.iter().find(|f| f.0 == chosen) {
        Some((id, name, how)) => format!("Shape the blocks as {name} notes: {how}. Leave out a heading nothing was said about. Answer \"format\": \"{id}\"."),
        None => format!("Pick the shape that fits this meeting, general when none clearly does, and answer its id as \"format\". Leave out a heading nothing was said about. The shapes: {}.",
            FORMATS.iter().map(|(id, _, how)| format!("{id} ({how})")).collect::<Vec<_>>().join("; ")),
    }
}

/// A format id that exists, or "general".
pub(crate) fn format_id(v: &Value) -> &'static str {
    FORMATS.iter().find(|f| v == f.0).map_or("general", |f| f.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_side_is_counted_and_an_echo_is_not() {
        let v = of(&json!([
            {"track": "system", "from_ms": 0, "to_ms": 6000, "text": "Them: Um, can we ship it? When?"},
            {"track": "system", "from_ms": 8000, "to_ms": 12000, "text": "Them: I mean this week."},
            {"track": "mic", "from_ms": 8100, "to_ms": 12000, "text": "You: I mean this week.", "echo": true},
            {"track": "mic", "from_ms": 13000, "to_ms": 15000, "text": "You: Yes, Friday."},
            {"track": "system", "from_ms": 40000, "to_ms": 48000, "text": "Them: Good."},
        ])).unwrap();
        assert_eq!(v["questions"], 2);
        let (them, you) = (&v["speakers"][0], &v["speakers"][1]);
        assert_eq!((&them["name"], &them["talk_ms"], &them["share_pct"], &them["turns"]), (&json!("Them"), &json!(18000), &json!(90), &json!(2)));
        assert_eq!(them["longest_ms"], 12000, "a two second pause does not end a turn");
        assert_eq!((&them["fillers"], &them["words"]), (&json!(1), &json!(11)));
        assert_eq!((&you["words"], &you["turns"], &you["words_per_min"]), (&json!(2), &json!(1), &Value::Null));
    }

    #[test]
    fn lines_from_one_microphone_are_everyone() {
        let v = of(&json!([{"from_ms": 0, "to_ms": 60000, "text": "one two three"}])).unwrap();
        assert_eq!((&v["speakers"][0]["name"], &v["speakers"][0]["words_per_min"]), (&json!("Everyone"), &json!(3)));
        assert!(of(&json!([])).is_none() && of(&Value::Null).is_none());
    }

    #[test]
    fn the_other_side_is_named_only_when_it_is_one_person() {
        let me = json!({"email": "me@x.com", "self": true});
        let sarah = json!({"email": "sarah.jones@y.com"});
        assert_eq!(only_other(&json!([me, sarah])).as_deref(), Some("Sarah Jones"));
        assert_eq!(only_other(&json!([me, {"email": "s@y.com", "displayName": "Sarah J"}, {"email": "room@x.com", "resource": true}, {"email": "c_1@resource.calendar.google.com"},
            {"email": "no@y.com", "responseStatus": "declined"}])).as_deref(), Some("Sarah J"));
        assert_eq!(only_other(&json!([me, sarah, {"email": "bob@y.com"}])), None);
        assert_eq!(only_other(&json!([sarah])), None, "nobody is marked as the owner");
        assert_eq!(only_other(&json!([me])), None);
        assert_eq!(them_name(&json!({"meeting": {"with": "Sarah"}})), "Sarah");
        assert_eq!(them_name(&json!({"them": "Sally", "meeting": {"with": "Sarah"}})), "Sally");
        assert_eq!(them_name(&json!({})), "");
    }

    #[test]
    fn a_format_is_one_that_exists() {
        assert_eq!((format_id(&json!("standup")), format_id(&json!("haiku")), format_id(&Value::Null)), ("standup", "general", "general"));
        assert!(format_ask("customer").contains("Customer call") && !format_ask("customer").contains("brainstorm"));
        assert!(format_ask("").contains("brainstorm") && format_ask("").contains("general when none"));
    }

    #[test]
    fn a_chapter_needs_a_line_that_was_said() {
        let lines = [json!({"id": "a", "from_ms": 0}), json!({"id": "b", "from_ms": 9000})];
        let c = chapters(&json!([{"title": "Budget", "src": "b", "points": ["Two days", " ", "3", "4", "5", "6"]}, {"title": "Hello", "src": ["a"]}, {"title": "Made up", "src": "z"}, {"title": " ", "src": "a"}]), &lines);
        assert_eq!(c, [json!({"title": "Hello", "src": ["a"], "at_ms": 0, "points": []}), json!({"title": "Budget", "src": ["b"], "at_ms": 9000, "points": ["Two days", "3", "4", "5"]})]);
    }
}
