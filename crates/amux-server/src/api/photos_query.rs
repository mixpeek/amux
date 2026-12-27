//! What a plain-language photo search asks for beside its subject.
//!
//! "videos of the beach last summer" is a subject (the whole phrase, for the
//! embedding), a medium (video) and a time. The medium and the kind of picture
//! (screenshot, document, selfie) come from a 19 KB linear model trained by
//! `scripts/photos/train_query_classifier.py`, which also prints its held-out
//! scores. Dates are rules: a year or a month has one meaning.
//!
//! The page shows every inference as a filter the person can take off, since
//! the model is sometimes wrong ("the video store on 5th street").
use base64::Engine;
use chrono::{Datelike, Duration, NaiveDate};
use serde_json::{json, Value};
use std::sync::OnceLock;

struct Head {
    name: String,
    labels: Vec<String>,
    scale: f32,
    bias: Vec<f32>,
    weights: Vec<i8>,
}
struct Model {
    buckets: usize,
    heads: Vec<Head>,
}

fn load(raw: &str) -> Option<Model> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let buckets = v["buckets"].as_u64()? as usize;
    let mut heads = vec![];
    for (name, h) in v["heads"].as_object()? {
        let labels: Vec<String> = h["labels"].as_array()?.iter().filter_map(|l| l.as_str().map(str::to_string)).collect();
        let bias: Vec<f32> = h["bias"].as_array()?.iter().filter_map(|b| b.as_f64().map(|b| b as f32)).collect();
        let weights: Vec<i8> = base64::engine::general_purpose::STANDARD.decode(h["weights"].as_str()?).ok()?.into_iter().map(|b| b as i8).collect();
        if bias.len() != labels.len() || weights.len() != buckets * labels.len() {
            return None;
        }
        heads.push(Head { name: name.clone(), labels, scale: h["scale"].as_f64()? as f32, bias, weights });
    }
    Some(Model { buckets, heads })
}

fn model() -> &'static Option<Model> {
    static M: OnceLock<Option<Model>> = OnceLock::new();
    M.get_or_init(|| {
        let m = load(include_str!("photos_query_model.json"));
        if m.is_none() {
            tracing::warn!(verdict = "photos_query_model_unreadable", "photo searches run without inferred filters");
        }
        m
    })
}

fn fnv(s: &str) -> usize {
    s.bytes().fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619)) as usize
}

fn words(q: &str) -> Vec<String> {
    q.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// The same hashed n-grams the trainer uses (`features` there).
fn features(words: &[String], buckets: usize) -> Vec<usize> {
    let mut f: Vec<usize> = words.iter().map(|w| fnv(&format!("w:{w}")) % buckets).collect();
    f.extend(words.windows(2).map(|p| fnv(&format!("b:{} {}", p[0], p[1])) % buckets));
    for w in words {
        let p = format!("<{w}>");
        f.extend((0..p.len().saturating_sub(3).max(1)).map(|i| fnv(&format!("c:{}", &p[i..(i + 4).min(p.len())])) % buckets));
    }
    f.sort_unstable();
    f.dedup();
    f
}

fn classify(m: &Model, words: &[String]) -> Vec<(String, String)> {
    let f = features(words, m.buckets);
    if f.is_empty() {
        return vec![];
    }
    let x = 1.0 / (f.len() as f32).sqrt();
    m.heads.iter().filter_map(|h| {
        let k = h.labels.len();
        let z: Vec<f32> = (0..k).map(|j| h.bias[j] + f.iter().map(|i| h.weights[i * k + j] as f32 * h.scale * x).sum::<f32>()).collect();
        let best = (0..k).max_by(|a, b| z[*a].total_cmp(&z[*b]))?;
        Some((h.name.clone(), h.labels[best].clone()))
    }).collect()
}

const MONTHS: [&str; 12] = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];

fn month_start(y: i32, m: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(y + (m as i32 - 1) / 12, (m - 1) % 12 + 1, 1)
}

/// The days a search names, as `[from, to)`, with the words that name them.
fn dates(w: &[String], today: NaiveDate) -> Option<(NaiveDate, NaiveDate, String)> {
    let has = |s: &str| w.iter().any(|x| x == s);
    let pair = |a: &str, b: &str| w.windows(2).any(|p| p[0] == a && p[1] == b);
    let day = |d: NaiveDate, n: i64, l: &str| Some((d, d + Duration::days(n), l.to_string()));
    let year = w.iter().filter(|x| x.len() == 4).filter_map(|x| x.parse::<i32>().ok()).find(|y| (1900..=today.year()).contains(y));
    // "may" is also a verb and a name, so alone it needs a preposition or a year.
    let month = w.iter().enumerate().find_map(|(i, x)| {
        let m = MONTHS.iter().position(|n| n == x)? as u32 + 1;
        (m != 5 || year.is_some() || (i > 0 && matches!(w[i - 1].as_str(), "in" | "last" | "from" | "since"))).then_some(m)
    });
    if let Some(m) = month {
        let y = year.unwrap_or(if m > today.month() || (m == today.month() && has("last")) { today.year() - 1 } else { today.year() });
        let name = MONTHS[m as usize - 1];
        return Some((month_start(y, m)?, month_start(y, m + 1)?, format!("{}{} {y}", name[..1].to_uppercase(), &name[1..])));
    }
    let season = [("spring", 3), ("summer", 6), ("fall", 9), ("autumn", 9), ("winter", 12)].into_iter().find(|(s, _)| has(s) && (year.is_some() || pair("last", s) || pair("this", s)));
    if let Some((s, m)) = season {
        // The most recent one that has begun; "last" steps past one still running.
        let y = year.unwrap_or_else(|| {
            let mut y = today.year();
            while month_start(y, m).is_some_and(|d| d > today) || (pair("last", s) && month_start(y, m + 3).is_some_and(|e| e > today)) { y -= 1; }
            y
        });
        return Some((month_start(y, m)?, month_start(y, m + 3)?, format!("{}{} {y}", s[..1].to_uppercase(), &s[1..])));
    }
    if let Some(y) = year {
        return Some((month_start(y, 1)?, month_start(y + 1, 1)?, y.to_string()));
    }
    let monday = today - Duration::days(today.weekday().num_days_from_monday() as i64);
    if has("today") { return day(today, 1, "Today"); }
    if has("yesterday") { return day(today - Duration::days(1), 1, "Yesterday"); }
    if pair("last", "week") { return day(monday - Duration::days(7), 7, "Last week"); }
    if pair("this", "week") { return day(monday, 7, "This week"); }
    if pair("last", "month") { let e = month_start(today.year(), today.month())?; return Some(((e - Duration::days(1)).with_day(1)?, e, "Last month".into())); }
    if pair("last", "year") { return Some((month_start(today.year() - 1, 1)?, month_start(today.year(), 1)?, (today.year() - 1).to_string())); }
    if pair("this", "year") { return Some((month_start(today.year(), 1)?, month_start(today.year() + 1, 1)?, today.year().to_string())); }
    None
}

/// What a search asks for: `{media, kind, from, to, when}`, each absent when
/// the words do not say. Times are Unix milliseconds in `offset_s`'s zone.
pub fn interpret(q: &str, today: NaiveDate, offset_s: i32) -> Value {
    let w = words(q);
    let mut out = json!({});
    // A year says nothing of the medium or the kind, and the model was not
    // trained on them: it read "photos from 2021" as documents.
    let said: Vec<String> = w.iter().filter(|x| !x.bytes().all(|b| b.is_ascii_digit())).cloned().collect();
    if picks(&w) {
        // Nothing but picking words: each means what it says.
        let any = |l: &[&str]| w.iter().any(|x| l.contains(&x.trim_end_matches('s')));
        if any(&["video", "clip", "movie"]) { out["media"] = json!("video"); } else if any(&["photo", "picture", "pic", "image"]) { out["media"] = json!("photo"); }
        for k in ["screenshot", "selfie", "document"] { if any(&[k]) { out["kind"] = json!(k); } }
    } else if let Some(m) = model() {
        for (head, label) in classify(m, &said) {
            if label != "any" { out[head] = json!(label); }
        }
    }
    if let Some((a, b, when)) = dates(&w, today) {
        let ms = |d: NaiveDate| (d.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc().timestamp() - offset_s as i64) * 1000;
        out["from"] = json!(ms(a));
        out["to"] = json!(ms(b));
        out["when"] = json!(when);
    }
    out
}

/// Does an item pass what a search asked for? A thing the item does not record
/// (no date, no kind) does not pass a filter on it.
pub fn passes(item: &Value, want: &Value) -> bool {
    let same = |w: &str, i: &str| want[w].as_str().is_none_or(|x| item[i].as_str() == Some(x));
    let t = item["taken"].as_f64();
    same("media", "type") && same("kind", "kind")
        && want["from"].as_f64().is_none_or(|f| t.is_some_and(|t| t >= f))
        && want["to"].as_f64().is_none_or(|e| t.is_some_and(|t| t < e))
}

/// Does a document or an item record the kind a search asked for?
pub fn of_kind(d: &Value, want: &Value) -> bool {
    want["kind"].as_str().is_some_and(|k| d["kind"].as_str() == Some(k))
}

/// Words that only pick by medium, kind or date. "photos from last year" has no
/// subject: it asks for all of them, not for pictures that look like the phrase.
const PICKS: &str = " a an all any the my our me i of from in on at during taken took shot show find see get \
 photo photos picture pictures pic pics image images video videos clip clips movie movies screenshot screenshots selfie selfies document documents \
 last this today yesterday week month year spring summer fall autumn winter \
 january february march april may june july august september october november december ";

fn picks_only(x: &str) -> bool {
    PICKS.contains(&format!(" {x} ")) || (x.len() == 4 && x.bytes().all(|b| b.is_ascii_digit()))
}

fn picks(w: &[String]) -> bool {
    !w.is_empty() && w.iter().all(|x| picks_only(x))
}

/// Does the phrase name nothing to look for beyond what was read from it?
pub fn only_picks(q: &str, read: &Value) -> bool {
    let picked = ["media", "kind", "from"].iter().any(|k| !read[*k].is_null());
    // A word outside ascii is dropped by `words`, and it is a subject.
    picked && q.is_ascii() && picks(&words(q))
}

/// The score a photo needs, given the best one of the same search. How high a
/// true match scores depends on the words: a sentence about a photo scores
/// about 0.2 and "dog" 0.1, so no fixed number serves both. On 1,000 labelled
/// photos (2026-12-25, F2, SigLIP2 then SigLIP): sentences 0.81 and 0.80,
/// single words 0.67 and 0.57, against 0.73 and 0.21, 0.05 and 0.50 with the
/// fixed cutoffs. A few words describe many photos, so they keep more.
pub fn near_best(q: &str, best: f64) -> f64 {
    let subject = words(q).iter().filter(|x| !picks_only(x)).count();
    best * if subject <= 3 { 0.7 } else { 0.85 }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn day(y: i32, m: u32, d: u32) -> NaiveDate { NaiveDate::from_ymd_opt(y, m, d).unwrap() }
    fn ask(q: &str) -> Value { interpret(q, day(2026, 12, 24), 0) }

    #[test]
    fn the_shipped_model_loads_and_reads_the_medium_and_the_kind() {
        assert!(model().is_some());
        assert_eq!(ask("videos of the beach")["media"], json!("video"));
        assert_eq!(ask("pictures of my dog")["media"], json!("photo"));
        assert_eq!(ask("screenshot of the wifi password")["kind"], json!("screenshot"));
        assert_eq!(ask("receipt from home depot")["kind"], json!("document"));
        assert_eq!(ask("northern lights"), json!({}));
        assert_eq!(ask("")["media"], Value::Null);
        assert_eq!(ask("été à la plage 🏖"), json!({}), "words outside ascii do not break the hashing");
        assert!(load("{}").is_none() && load(r#"{"buckets":2,"heads":{"m":{"labels":["a"],"scale":1,"bias":[0],"weights":"AA=="}}}"#).is_none());
    }

    #[test]
    fn a_phrase_with_no_subject_is_told_from_one_that_has_one() {
        let p = |q: &str| only_picks(q, &ask(q));
        assert!(p("photos from last year") && p("videos") && p("December 2019") && p("my videos from last summer"));
        assert!(!p("photos of dogs last year") && !p("beach 2021") && !p("sunset") && !p("") && !p("photos de l'\u{e9}t\u{e9} 2021"));
        assert!(!only_picks("photos from last year", &json!({})), "with its chips taken off it is a search again");
        for (q, media, kind) in [("photos from 2021", Some("photo"), None), ("2021", None, None), ("pictures from march", Some("photo"), None), ("videos from 2021", Some("video"), None), ("selfies from 2021", None, Some("selfie")), ("my screenshots", None, Some("screenshot"))] {
            let a = ask(q);
            assert_eq!((a["media"].as_str(), a["kind"].as_str(), p(q)), (media, kind, true), "{q}");
        }
        assert_eq!(ask("receipts 2021")["kind"], ask("receipts")["kind"], "a year does not change the kind");
    }

    #[test]
    fn a_match_is_kept_when_it_is_close_to_the_best_and_one_word_keeps_more() {
        assert!((near_best("dog", 0.1) - 0.07).abs() < 1e-9 && (near_best("photos of my dog from 2021", 0.1) - 0.07).abs() < 1e-9);
        assert!((near_best("two dogs lying on dry grass", 0.2) - 0.17).abs() < 1e-9);
    }

    #[test]
    fn dates_are_read_as_the_days_they_name() {
        let d = |q: &str| dates(&words(q), day(2026, 12, 24)).map(|(a, b, _)| (a, b));
        assert_eq!(d("beach in march 2021"), Some((day(2021, 3, 1), day(2021, 4, 1))));
        assert_eq!(d("december 2019"), Some((day(2019, 12, 1), day(2020, 1, 1))));
        assert_eq!(d("last summer"), Some((day(2026, 6, 1), day(2026, 9, 1))));
        assert_eq!(d("last winter"), Some((day(2025, 12, 1), day(2026, 3, 1))));
        assert_eq!(d("last week"), Some((day(2026, 12, 14), day(2026, 12, 21))));
        assert_eq!(d("last month"), Some((day(2026, 11, 1), day(2026, 12, 1))));
        assert_eq!(d("dog 2016"), Some((day(2016, 1, 1), day(2017, 1, 1))));
        assert_eq!(d("may i see the lake"), None, "a verb is not a month");
        assert_eq!(d("room 9999"), None);
        let est = interpret("yesterday", day(2026, 12, 24), -5 * 3600);
        assert_eq!(est["from"], json!(1_798_002_000_000i64), "midnight where the person is");
    }

    #[test]
    fn a_filter_keeps_only_items_that_record_a_match() {
        let v = json!({"type": "video", "taken": 1000.0, "kind": null});
        assert!(passes(&v, &json!({})) && passes(&v, &json!({"media": "video", "from": 1000, "to": 1001})));
        assert!(!passes(&v, &json!({"media": "photo"})) && !passes(&v, &json!({"to": 1000})) && !passes(&v, &json!({"kind": "selfie"})));
        assert!(!passes(&json!({"type": "photo", "taken": null}), &json!({"from": 0})));
    }
}
