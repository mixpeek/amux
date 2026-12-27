//! Read one stretch of time out of a Claude Code transcript without reading the rest.
//!
//! Transcripts are append-only, so their assistant lines are in time order, and they reach
//! 3 GB. What a worker answered at 14:05 is found by halving the file on the time stamps and
//! reading from there. Until 2026-12-26 every such question read its file from the first byte:
//! right after each restart the server did that for every worker's recent questions, about 15 GB
//! in 30 s.
//!
//! The order is a rule of thumb, not a promise: a resumed or joined conversation may copy older
//! lines after newer ones. So a jump that does not find its turn proves nothing. The reader then
//! goes back from there in growing blocks, and at last over the whole file, before it says the
//! turn is not in it.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

/// Stop halving here and read on.
const SPAN: u64 = 256 * 1024;
/// How far out of order two lines may be and still be found.
const SLACK_S: f64 = 600.0;
/// The first step back after a miss; each next one is four times as long.
const BLOCK: u64 = 4 * 1024 * 1024;

/// The time of an assistant line, read off the raw text. The top-level timestamp follows
/// `message`, so the LAST one is it; a tool input's own timestamp key comes earlier. Other
/// lines are not asked: a tool result may carry any date.
pub(crate) fn assistant_time(line: &str) -> Option<f64> {
    if !line.contains("\"assistant\"") {
        return None;
    }
    let key = "\"timestamp\":\"";
    let raw = line.rfind(key).map(|i| &line[i + key.len()..]).and_then(|r| r.split('"').next())?;
    Some(chrono::DateTime::parse_from_rfc3339(raw).ok()?.timestamp_millis() as f64 / 1000.0)
}

/// What a read cost, for the caller's log line.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Cost {
    pub read: u64,
    pub file: u64,
    /// The jump missed, so more was read.
    pub widened: bool,
}

struct Lines<'a> {
    r: BufReader<&'a File>,
    at: u64,
    buf: Vec<u8>,
}

impl<'a> Lines<'a> {
    /// The whole lines from `from` on. Past the start, the line `from` falls in is skipped.
    fn from(f: &'a File, from: u64, cost: &mut Cost) -> io::Result<Self> {
        let mut r = BufReader::with_capacity(64 * 1024, f);
        r.seek(SeekFrom::Start(from))?;
        let mut l = Lines { r, at: from, buf: Vec::new() };
        if from > 0 {
            l.next(cost)?;
        }
        Ok(l)
    }

    /// The next line's offset, with the line in `buf`. `None` at the end, a partial last line
    /// included: a record still being written is no record yet.
    fn next(&mut self, cost: &mut Cost) -> io::Result<Option<u64>> {
        self.buf.clear();
        let n = self.r.read_until(b'\n', &mut self.buf)? as u64;
        cost.read += n;
        let at = self.at;
        self.at += n;
        Ok((n > 0 && self.buf.last() == Some(&b'\n')).then_some(at))
    }

    fn time(&self) -> Option<f64> {
        std::str::from_utf8(&self.buf).ok().and_then(assistant_time)
    }
}

/// Where to start reading so that no assistant line stamped `at` or later is missed.
fn offset_before(f: &File, len: u64, at: f64, span: u64, cost: &mut Cost) -> io::Result<u64> {
    let (mut lo, mut hi) = (0u64, len);
    while hi - lo > span {
        let mid = lo + (hi - lo) / 2;
        // From one byte back, so a line that starts exactly at `mid` is not skipped.
        let mut l = Lines::from(f, mid - 1, cost)?;
        let mut earlier = None;
        while let Some(start) = l.next(cost)? {
            if start >= hi {
                break;
            }
            if let Some(t) = l.time() {
                earlier = (t < at).then_some(start);
                break;
            }
        }
        match earlier {
            Some(start) => lo = start,
            None => hi = mid,
        }
    }
    Ok(lo)
}

/// Give `each` the assistant lines stamped between `from` and `to`, in file order. It answers
/// whether a line is what the caller came for; until one is, the search goes on to the whole file.
pub(crate) fn for_assistant_lines(path: &Path, from: f64, to: f64, each: impl FnMut(&str) -> bool) -> io::Result<Cost> {
    let (found, cost) = search(path, from, to, SPAN, BLOCK, each)?;
    if cost.widened {
        tracing::info!(target: "amux::transcripts", path = %path.display(), found, read_mb = cost.read >> 20, file_mb = cost.file >> 20,
            measured = true, n_considered = 1, verdict = if found { "transcript_turn_out_of_order" } else { "transcript_turn_absent" },
            "a turn was not where its time pointed, so the transcript was searched further");
    }
    Ok(cost)
}

fn search(path: &Path, from: f64, to: f64, span: u64, block: u64, mut each: impl FnMut(&str) -> bool) -> io::Result<(bool, Cost)> {
    let f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut cost = Cost { file: len, ..Default::default() };
    let mut take = |l: &Lines, t: f64| (from..=to).contains(&t) && each(std::str::from_utf8(&l.buf).unwrap_or_default().trim_end());

    let start = offset_before(&f, len, from - SLACK_S, span, &mut cost)?;
    // `start` is a line's own offset: from one byte back, so that line is read too.
    let mut l = Lines::from(&f, start.saturating_sub(1), &mut cost)?;
    let (mut found, mut past) = (false, len);
    while let Some(at) = l.next(&mut cost)? {
        let Some(t) = l.time() else { continue };
        if t > to + SLACK_S {
            past = at;
            break;
        }
        found |= take(&l, t);
    }

    // Back from the jump. A line belongs to the block its first byte is in: one that a block's edge
    // cuts is read whole with the next block, one that starts on the edge with this one.
    let (mut floor, mut step) = (start, block);
    while !found && floor > 0 {
        cost.widened = true;
        let lo = floor.saturating_sub(step);
        step = step.saturating_mul(4);
        let mut l = Lines::from(&f, lo.saturating_sub(1), &mut cost)?;
        while let Some(at) = l.next(&mut cost)? {
            if at >= floor {
                break;
            }
            if let Some(t) = l.time() {
                found |= take(&l, t);
            }
        }
        floor = lo;
    }
    // What lies after the point where the first read stopped.
    if !found && past < len {
        cost.widened = true;
        let mut l = Lines::from(&f, past.saturating_sub(1), &mut cost)?;
        while l.next(&mut cost)?.is_some() {
            if let Some(t) = l.time() {
                found |= take(&l, t);
            }
        }
    }
    Ok((found, cost))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_790_000_000;

    fn line(i: i64, pad: usize) -> String {
        let ts = chrono::DateTime::from_timestamp(T0 + i * 60, 0).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        format!("{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"a{i} {}\"}}]}},\"timestamp\":\"{ts}\"}}\n", "x".repeat(pad))
    }

    /// Answers of uneven size, with tool results between them that carry dates of their own.
    fn transcript(n: i64) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut s = String::from("{\"type\":\"summary\"}\n");
        for i in 0..n {
            s += &format!("{{\"type\":\"user\",\"toolUseResult\":{{\"timestamp\":\"1999-01-01T00:00:00Z\"}},\"pad\":\"{}\"}}\n", "y".repeat((i as usize * 7919) % 9000));
            s += &line(i, (i as usize * 104_729) % 3000);
        }
        std::fs::write(f.path(), s).unwrap();
        f
    }

    fn seen(path: &Path, from: i64, to: i64) -> (Vec<String>, Cost) {
        seen_with(path, from, to, SPAN, BLOCK)
    }

    fn seen_with(path: &Path, from: i64, to: i64, span: u64, block: u64) -> (Vec<String>, Cost) {
        let mut out = vec![];
        let (found, cost) = search(path, (T0 + from * 60) as f64, (T0 + to * 60) as f64, span, block, |l| {
            out.push(l.split("\"text\":\"").nth(1).unwrap().split(' ').next().unwrap().to_string());
            true
        })
        .unwrap();
        assert_eq!(found, !out.is_empty());
        (out, cost)
    }

    #[test]
    fn every_window_is_whole_and_the_rest_of_the_file_is_not_read() {
        let f = transcript(6000); // 36 MB
        for at in [0, 1, 17, 1234, 2999, 3000, 4500, 5997, 5999] {
            let (got, cost) = seen(f.path(), at, at + 2);
            let want: Vec<String> = (at..=(at + 2).min(5999)).map(|i| format!("a{i}")).collect();
            assert_eq!(got, want, "window at {at}");
            assert!(!cost.widened && cost.read < cost.file / 8, "window at {at} read {} of {}", cost.read, cost.file);
        }
        // Only the whole file proves that a turn is not in it.
        for (from, to) in [(7000, 7001), (-50, -40)] {
            let (got, cost) = seen(f.path(), from, to);
            assert!(got.is_empty() && cost.widened && cost.read >= cost.file, "{from}: {cost:?}");
        }
    }

    #[test]
    fn one_very_long_line_and_a_line_still_being_written() {
        use std::io::Write;
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut s = line(0, 10);
        s += &format!("{{\"type\":\"user\",\"pad\":\"{}\"}}\n", "z".repeat(3_000_000));
        for i in 1..40 {
            s += &line(i, 20_000);
        }
        std::fs::write(f.path(), &s).unwrap();
        for i in 0..40 {
            assert_eq!(seen(f.path(), i, i).0, vec![format!("a{i}")]);
        }
        let partial = line(40, 10);
        std::fs::OpenOptions::new().append(true).open(f.path()).unwrap().write_all(partial.trim_end().as_bytes()).unwrap();
        assert!(seen(f.path(), 40, 40).0.is_empty());
        assert_eq!(seen(f.path(), 39, 40).0, vec!["a39"]);
    }

    #[test]
    fn lines_a_little_out_of_order_are_found_by_the_jump() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut order: Vec<i64> = (0..400).collect();
        for c in order.chunks_mut(5) {
            c.reverse();
        }
        std::fs::write(f.path(), order.iter().map(|i| line(*i, 4000)).collect::<String>()).unwrap();
        for i in 0..400 {
            let (got, cost) = seen_with(f.path(), i, i, 8192, BLOCK);
            assert_eq!((got, cost.widened), (vec![format!("a{i}")], false), "minute {i}");
        }
        assert!(for_assistant_lines(Path::new("/nonexistent/x.jsonl"), 0.0, 1.0, |_| true).is_err());
    }

    /// A conversation joined from two: the later half first, then lines hours older.
    #[test]
    fn a_turn_hours_out_of_order_is_still_found() {
        let f = tempfile::NamedTempFile::new().unwrap();
        for order in [(200..400).chain(0..200).collect::<Vec<i64>>(), (0..150).chain(300..400).chain(150..300).collect()] {
            std::fs::write(f.path(), order.iter().map(|i| line(*i, 4000)).collect::<String>()).unwrap();
            let mut widened = 0;
            for i in 0..400 {
                let (got, cost) = seen_with(f.path(), i, i, 8192, 65_536);
                assert_eq!(got, vec![format!("a{i}")], "minute {i}");
                widened += u32::from(cost.widened);
            }
            assert!(widened > 0, "the jump alone found every one, so this file tests nothing");
        }
    }

    /// The turns looked for come first and more, older ones after them, so the jump lands on the
    /// last line and only the way back can find them. The first block back ends one byte before,
    /// exactly on, and one byte after the start of the line looked for, and of the one after it.
    #[test]
    fn a_turn_cut_by_a_blocks_edge_is_still_found() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let lines: Vec<String> = (100..130).chain(0..60).map(|i| line(i, (i as usize * 37) % 211)).collect();
        std::fs::write(f.path(), lines.concat()).unwrap();
        let start = |n: usize| lines[..n].iter().map(|l| l.len() as u64).sum::<u64>();
        for n in 1..30 {
            for edge in [start(n), start(n + 1)] {
                for block in [-1, 0, 1].map(|d| (start(lines.len() - 1) - edge).checked_add_signed(d).unwrap()) {
                    let i = 100 + n as i64;
                    let (got, cost) = seen_with(f.path(), i, i, 1, block);
                    assert_eq!((got, cost.widened), (vec![format!("a{i}")], true), "block {block}, minute {i}");
                }
            }
        }
    }

    /// The caller decides what counts: a line that is only a tool call is not the answer yet.
    #[test]
    fn the_search_goes_on_until_the_caller_has_what_it_came_for() {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), (0..50).chain(0..50).map(|i| line(i, 3000)).collect::<String>()).unwrap();
        let mut asked = 0;
        let at = (T0 + 45 * 60) as f64;
        let (found, cost) = search(f.path(), at, at, 4096, 4096, |_| {
            asked += 1;
            false
        })
        .unwrap();
        assert!(!found && cost.widened && asked == 2, "both copies were offered: {asked}");
    }
}
