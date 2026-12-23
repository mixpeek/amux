//! Merging a change made against one version of a text into another version of
//! it. Shared by the edit call (`doc_api.rs`) and the realtime rooms
//! (`rt_y.rs`), so a worker's stale edit and a stale whole-file write follow
//! one rule (docs/design/document-edits.md).
//!
//! Offsets are UTF-16 units, as in the rooms and in the browser.

use super::rt_y::line_edits;

/// (offset, deleted length, inserted text), against one text.
pub(crate) type Change = (u32, u32, String);

pub(crate) fn units(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// `old` with `changes` (in order, not overlapping) applied.
pub(crate) fn apply(old: &str, changes: &[Change]) -> String {
    let mut u: Vec<u16> = old.encode_utf16().collect();
    for (at, del, ins) in changes.iter().rev() {
        u.splice(*at as usize..(*at + *del) as usize, ins.encode_utf16());
    }
    String::from_utf16_lossy(&u)
}

/// One change moved onto the other side's text.
#[derive(Debug, PartialEq)]
struct Moved {
    at: u32,
    /// What is still there of the text this change removes, in order.
    del: Vec<(u32, u32)>,
    ins: String,
    /// The other side left everything this change touches alone.
    clean: bool,
}

/// Move `mine`, a change to a base text, onto the text `theirs` (the other
/// side's changes to the same base, in order) turned that base into.
fn moved(theirs: &[Change], mine: &Change) -> Moved {
    let (a, b) = (mine.0, mine.0 + mine.1);
    if theirs.contains(mine) {
        // Both sides made the same change: it is already there.
        let at = place(theirs, a).0;
        return Moved { at, del: vec![], ins: String::new(), clean: true };
    }
    let (at, inside) = place(theirs, a);
    let mut clean = !inside;
    let mut del = Vec::new();
    let mut from = a;
    for (h, d, _) in theirs {
        let end = h + d;
        if *d == 0 {
            if *h > a && *h < b {
                clean = false;
                piece(theirs, from, *h, &mut del);
                from = *h;
            }
        } else if *h < b && end > a {
            clean = false;
            if *h > from {
                piece(theirs, from, *h, &mut del);
            }
            from = from.max(end);
        }
    }
    if from < b {
        piece(theirs, from, b, &mut del);
    }
    Moved { at, del, ins: mine.2.clone(), clean }
}

fn piece(theirs: &[Change], from: u32, to: u32, out: &mut Vec<(u32, u32)>) {
    if to > from {
        out.push((place(theirs, from).0, to - from));
    }
}

/// Where base offset `p` is now, and whether it was inside removed text.
/// Text the other side inserted exactly at `p` stays before it.
fn place(theirs: &[Change], p: u32) -> (u32, bool) {
    let mut shift: i64 = 0;
    for (h, d, ins) in theirs {
        let end = h + d;
        if end <= p {
            shift += i64::from(units(ins)) - i64::from(*d);
        } else if *h < p {
            return ((i64::from(*h) + shift) as u32 + units(ins), true);
        } else {
            break;
        }
    }
    ((i64::from(p) + shift) as u32, false)
}

/// `new` was written from `base`, and `ours` is what `base` has become since:
/// `ours` with only what `new` changed. Text on either side alone is kept; a
/// line both changed keeps both.
pub(crate) fn merge3(base: &str, ours: &str, new: &str) -> String {
    let theirs = line_edits(base, ours);
    let mut u: Vec<u16> = ours.encode_utf16().collect();
    for c in line_edits(base, new).iter().rev() {
        let m = moved(&theirs, c);
        // Every piece still there is at or after where the new text goes.
        for (at, len) in m.del.iter().rev() {
            u.drain(*at as usize..(*at + *len) as usize);
        }
        u.splice(m.at as usize..m.at as usize, m.ins.encode_utf16());
    }
    String::from_utf16_lossy(&u)
}

/// What an edit names: a range of the version it was made against, or a piece
/// of text to find.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Edit {
    Range { start: u32, end: u32, text: String },
    Replace { find: String, replace: String, all: bool },
}

/// Why an edit was not applied. `edit` is its place in the list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Refused {
    /// The text it names is not there any more.
    Gone { edit: usize },
    NotUnique { edit: usize, count: usize },
    /// A range against a version amux no longer has the text of.
    VersionUnknown { edit: usize },
    Invalid { edit: usize, why: &'static str },
}

fn find_all(text: &str, what: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let (mut byte, mut unit) = (0, 0);
    for (at, _) in text.match_indices(what) {
        unit += units(&text[byte..at]);
        byte = at;
        out.push(unit);
    }
    out
}

/// The text between two offsets, or None when one is outside the text or
/// inside a surrogate pair.
fn slice(u: &[u16], start: u32, end: u32) -> Option<String> {
    (start <= end).then_some(())?;
    String::from_utf16(u.get(start as usize..end as usize)?).ok()
}

/// The changes to make to `cur` for `edits`, which were made against `base`
/// (None when that version's text is not known). All of them or none.
pub(crate) fn plan(base: Option<&str>, cur: &str, edits: &[Edit]) -> Result<Vec<Change>, Refused> {
    let theirs: Vec<Change> = base.map(|b| line_edits(b, cur)).unwrap_or_default();
    // (start, the text there now, what it becomes), against `cur`.
    let mut spots: Vec<(usize, u32, String, String)> = Vec::new();
    let onto_cur = |at: u32, target: &str| -> Option<u32> {
        let m = moved(&theirs, &(at, units(target), "\u{0}".into()));
        m.clean.then_some(m.at)
    };
    for (i, e) in edits.iter().enumerate() {
        match e {
            Edit::Range { start, end, text } => {
                let Some(b) = base else { return Err(Refused::VersionUnknown { edit: i }) };
                let u: Vec<u16> = b.encode_utf16().collect();
                let Some(target) = slice(&u, *start, *end) else {
                    return Err(Refused::Invalid { edit: i, why: "the range is not inside that version of the text" });
                };
                let at = onto_cur(*start, &target).ok_or(Refused::Gone { edit: i })?;
                spots.push((i, at, target, text.clone()));
            }
            Edit::Replace { find, replace, all } => {
                if find.is_empty() {
                    return Err(Refused::Invalid { edit: i, why: "find is empty" });
                }
                let in_base = base.map(|b| find_all(b, find)).unwrap_or_default();
                if in_base.len() > 1 && !all {
                    return Err(Refused::NotUnique { edit: i, count: in_base.len() });
                }
                let mapped: Option<Vec<u32>> = in_base.iter().map(|at| onto_cur(*at, find)).collect();
                let at = match mapped {
                    Some(v) if !v.is_empty() => v,
                    // Not in that version, or changed around it since: the
                    // same words may still stand once in the current text.
                    _ => {
                        let now = find_all(cur, find);
                        if now.is_empty() {
                            return Err(Refused::Gone { edit: i });
                        }
                        if now.len() > 1 && !all {
                            return Err(Refused::NotUnique { edit: i, count: now.len() });
                        }
                        now
                    }
                };
                spots.extend(at.into_iter().map(|at| (i, at, find.clone(), replace.clone())));
            }
        }
    }
    spots.sort_by_key(|s| s.1);
    let mut out: Vec<Change> = Vec::new();
    let mut end = 0;
    for (i, at, target, text) in spots {
        if at < end {
            return Err(Refused::Invalid { edit: i, why: "two edits change the same text" });
        }
        end = at + units(&target);
        // Only what differs, so the words an edit repeats keep their author.
        out.extend(line_edits(&target, &text).into_iter().map(|(o, d, ins)| (at + o, d, ins)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(find: &str, replace: &str) -> Edit {
        Edit::Replace { find: find.into(), replace: replace.into(), all: false }
    }

    fn run(base: &str, cur: &str, edits: &[Edit]) -> Result<String, Refused> {
        plan(Some(base), cur, edits).map(|c| apply(cur, &c))
    }

    #[test]
    fn a_stale_edit_merges_and_keeps_what_came_after_its_version() {
        let base = "# Plan\n\none\ntwo\nthree\n";
        let cur = "# Plan\n\nMINE\none\ntwo\nthree 😀\n";
        assert_eq!(run(base, cur, &[rep("two", "2")]).unwrap(), "# Plan\n\nMINE\none\n2\nthree 😀\n");
        // A range names offsets of the version it was read at.
        let at = base.find("three").unwrap() as u32;
        let e = Edit::Range { start: at, end: at + 5, text: "3".into() };
        assert_eq!(run(base, cur, &[e]).unwrap(), "# Plan\n\nMINE\none\ntwo\n3 😀\n");
        // Both added a line at the end: both are there, theirs first.
        let e = Edit::Range { start: units(base), end: units(base), text: "worker\n".into() };
        assert_eq!(run(base, &format!("{base}person\n"), &[e]).unwrap(), format!("{base}person\nworker\n"));
    }

    #[test]
    fn a_whole_text_written_from_an_older_one_changes_only_what_it_changed() {
        let base = "a\nb\nc\nd\n";
        assert_eq!(merge3(base, "a\nNEW\nb\nc\nd\n", "a\nb\nc\nD\n"), "a\nNEW\nb\nc\nD\n");
        // Deleted on one side and untouched on the other: gone.
        assert_eq!(merge3(base, "a\nc\nd\n", "a\nb\nc\nd\ne\n"), "a\nc\nd\ne\n");
        assert_eq!(merge3(base, base, "x\n"), "x\n");
        assert_eq!(merge3(base, "x\n", base), "x\n");
        // The same change on both sides is made once.
        assert_eq!(merge3(base, "a\nB2\nc\nd\n", "a\nB2\nc\nD\n"), "a\nB2\nc\nD\n");
        // Text typed inside lines the other side deleted is kept.
        let m = merge3(base, "a\nb\nTYPED\nc\nd\n", "a\nd\n");
        assert_eq!(m, "a\nTYPED\nd\n");
    }

    #[test]
    fn an_edit_whose_text_is_gone_is_refused_and_nothing_is_applied() {
        let base = "one\ntwo\nthree\n";
        let cur = "one\nTWO, by hand\nthree\n";
        assert_eq!(run(base, cur, &[rep("one", "1"), rep("two", "2")]), Err(Refused::Gone { edit: 1 }));
        let e = Edit::Range { start: 4, end: 7, text: "2".into() };
        assert_eq!(run(base, cur, &[e]), Err(Refused::Gone { edit: 0 }));
        // Someone typed inside the words this edit replaces.
        assert_eq!(run("a b c d\n", "a b NEW c d\n", &[rep("a b c d", "x")]), Err(Refused::Gone { edit: 0 }));
    }

    #[test]
    fn ambiguous_overlapping_and_unknown_edits_are_refused() {
        assert_eq!(run("a\na\n", "a\na\n", &[rep("a", "b")]), Err(Refused::NotUnique { edit: 0, count: 2 }));
        let all = Edit::Replace { find: "a".into(), replace: "bb".into(), all: true };
        assert_eq!(run("a\na\n", "a\nx\na\n", &[all]).unwrap(), "bb\nx\nbb\n");
        assert!(matches!(run("abc", "abc", &[rep("ab", "x"), rep("bc", "y")]), Err(Refused::Invalid { .. })));
        assert!(matches!(run("😀", "😀", &[Edit::Range { start: 1, end: 2, text: "".into() }]), Err(Refused::Invalid { .. })));
        assert_eq!(plan(None, "abc", &[Edit::Range { start: 0, end: 1, text: "".into() }]), Err(Refused::VersionUnknown { edit: 0 }));
        assert_eq!(plan(None, "abc", &[rep("b", "B")]).unwrap(), vec![(1, 1, "B".to_string())]);
    }
}
