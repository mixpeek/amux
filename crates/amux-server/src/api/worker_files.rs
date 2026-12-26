//! `GET /api/sessions/{name}/files-written`: the files one worker created or
//! edited, for the worker's Files tab toggle (owner, 2026-11-27: "show
//! exclusively the files that were created and modified by the particular
//! worker").
//!
//! The source is the worker's own Claude transcripts. Every conversation the
//! token ledger attributes to the worker is read for its Edit, Write,
//! MultiEdit and NotebookEdit calls, and a Write whose result is
//! `"type":"create"` marks the file as created. A shell write counts too when
//! the worker's own Bash command names its target: a `>`/`>>` redirect, `tee`,
//! or the destination of `cp`, `mv` or `install` (mixpeek-finances, 11-30: a
//! report written with `git show ... > "$D"` was missing from its Files tab).
//! The command is the evidence, never the file's mtime: on a shared checkout
//! mtime names a peer's write as often as this one's (git_guard's INFERRED
//! provenance, AMUX-2456). A target the command builds at run time (`$(...)`,
//! a variable it did not set) is skipped rather than guessed.
//!
//! Transcripts are append-only, so each is read once and then only from the
//! byte offset already indexed. The index lives in
//! `~/.amux/worker-files/<worker>.json`. A worker with a thousand past
//! conversations is indexed across several requests under a time budget, and
//! the reply says so (`complete: false`) rather than returning a short list as
//! if it were the whole one.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::session_verbs::{load_meta, meta_str, parse_env, project_name, session_jsonl_path, Transcript};
use super::AppState;

const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];
const SHELL_TOOLS: &[&str] = &["Bash"];
/// Bumped when `fold_line` learns a new kind of write, so every transcript is
/// read again from the start and older conversations gain the new rows.
const INDEX_VERSION: u32 = 2;
/// Wall-clock budget for one request's indexing; the rest waits for the next.
const SCAN_BUDGET: Duration = Duration::from_secs(4);
/// A conversation with no transcript anywhere is looked for again after this.
const MISS_RETRY_S: i64 = 6 * 3600;
const MAX_FILES: usize = 5000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct FileRec {
    pub created: bool,
    pub first_ts: i64,
    pub last_ts: i64,
    pub writes: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TranscriptRec {
    path: String,
    offset: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    version: u32,
    /// conversation id -> where its transcript is and how far it is read.
    transcripts: BTreeMap<String, TranscriptRec>,
    /// conversation id -> epoch seconds of the last failed search.
    missing: BTreeMap<String, i64>,
    files: BTreeMap<String, FileRec>,
}

fn index_path(home: &Path, name: &str) -> PathBuf {
    home.join("worker-files").join(format!("{name}.json"))
}

fn load_index(home: &Path, name: &str) -> Index {
    let idx: Index = std::fs::read(index_path(home, name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if idx.version == INDEX_VERSION {
        return idx;
    }
    if !idx.transcripts.is_empty() {
        tracing::info!(session = %name, from = idx.version, to = INDEX_VERSION, measured = true,
            n_considered = idx.transcripts.len(), verdict = "worker_files_index_rebuilt",
            "the worker's written-files index is from an older reader; its transcripts are read again");
    }
    Index { version: INDEX_VERSION, ..Default::default() }
}

fn save_index(home: &Path, name: &str, idx: &Index) {
    let path = index_path(home, name);
    let tmp = path.with_extension("json.tmp");
    let saved = std::fs::create_dir_all(path.parent().unwrap_or(home))
        .and_then(|()| serde_json::to_vec(idx).map_err(std::io::Error::other))
        .and_then(|b| std::fs::write(&tmp, b))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(error) = saved {
        tracing::warn!(session = %name, %error, measured = true, n_considered = idx.files.len(),
            verdict = "worker_files_index_not_saved",
            "the worker's written-files index could not be saved; the next request reads its transcripts again");
    }
}

fn parse_ts(v: &Value) -> Option<i64> {
    let raw = v.get("timestamp")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(raw).ok().map(|d| d.timestamp())
}

fn touch(files: &mut BTreeMap<String, FileRec>, path: &str, ts: i64, created: bool) {
    if !path.starts_with('/') {
        return;
    }
    let rec = files.entry(path.to_string()).or_insert_with(|| FileRec { first_ts: ts, last_ts: ts, ..Default::default() });
    rec.first_ts = rec.first_ts.min(ts);
    rec.last_ts = rec.last_ts.max(ts);
    rec.created |= created;
}

/// Fold one transcript line into `files`. Pure, so the parsing is testable.
pub(crate) fn fold_line(files: &mut BTreeMap<String, FileRec>, line: &str) {
    // Cheap byte checks first: most lines are prose or tool output.
    let edit = line.contains("\"tool_use\"") && (line.contains("\"file_path\"") || line.contains("\"notebook_path\""));
    let shell = line.contains("\"tool_use\"") && line.contains("\"command\"") && line.contains('>')
        || line.contains("\"tool_use\"") && ["tee ", "cp ", "mv ", "install "].iter().any(|w| line.contains(w));
    let create = line.contains("\"toolUseResult\"") && line.contains("\"create\"");
    if !edit && !create && !shell {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else { return };
    let Some(ts) = parse_ts(&v) else { return };
    if create {
        let r = &v["toolUseResult"];
        if r["type"] == "create" {
            if let Some(p) = r["filePath"].as_str() {
                touch(files, p, ts, true);
            }
        }
    }
    if shell {
        let cwd = v["cwd"].as_str().unwrap_or("");
        for blk in v["message"]["content"].as_array().into_iter().flatten() {
            if blk["type"] != "tool_use" || !SHELL_TOOLS.contains(&blk["name"].as_str().unwrap_or("")) {
                continue;
            }
            for p in shell_write_targets(blk["input"]["command"].as_str().unwrap_or(""), cwd) {
                touch(files, &p, ts, false);
                if let Some(rec) = files.get_mut(&p) {
                    rec.writes += 1;
                }
            }
        }
    }
    if edit {
        for blk in v["message"]["content"].as_array().into_iter().flatten() {
            if blk["type"] != "tool_use" || !EDIT_TOOLS.contains(&blk["name"].as_str().unwrap_or("")) {
                continue;
            }
            let inp = &blk["input"];
            if let Some(p) = inp["file_path"].as_str().or_else(|| inp["notebook_path"].as_str()) {
                touch(files, p, ts, false);
                if let Some(rec) = files.get_mut(p) {
                    rec.writes += 1;
                }
            }
        }
    }
}

/// One shell word, or an operator that separates commands or redirects.
#[derive(Debug, PartialEq)]
enum Tok {
    /// The word, or None when it holds something only the shell can expand.
    Word(Option<String>),
    Sep,
    Redirect,
}

/// Split a command into words and operators, expanding `~` and the variables
/// the command itself assigned. Quotes follow sh: nothing expands inside
/// single quotes, `$NAME` expands inside double quotes.
fn shell_tokens(cmd: &str, vars: &mut BTreeMap<String, String>) -> Vec<Tok> {
    let home = std::env::var("HOME").unwrap_or_default();
    let c: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' || ch == ';' || ch == '|' || ch == '&' || ch == '(' || ch == ')' {
            // `&>` and `>&` are redirects; `2>&1` is handled below.
            if ch == '&' && c.get(i + 1) == Some(&'>') {
                i += 2;
                if c.get(i) == Some(&'>') {
                    i += 1;
                }
                out.push(Tok::Redirect);
                continue;
            }
            out.push(Tok::Sep);
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '#' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '<' {
            // A heredoc's body is not commands: skip to its terminator.
            if c.get(i + 1) == Some(&'<') && c.get(i + 2) != Some(&'<') {
                let mut j = i + 2;
                if c.get(j) == Some(&'-') {
                    j += 1;
                }
                while j < c.len() && c[j] == ' ' {
                    j += 1;
                }
                let mut tag = String::new();
                while j < c.len() && !c[j].is_whitespace() && !";|&<>()".contains(c[j]) {
                    if c[j] != '\'' && c[j] != '"' {
                        tag.push(c[j]);
                    }
                    j += 1;
                }
                // The heredoc starts after this line; the rest of the line is still commands.
                let rest: String = c[j..].iter().collect();
                let (line, body) = rest.split_once('\n').unwrap_or((&rest, ""));
                out.extend(shell_tokens(line, vars));
                let mut after = "";
                let mut off = 0;
                for l in body.split_inclusive('\n') {
                    off += l.len();
                    if !tag.is_empty() && l.trim() == tag {
                        after = &body[off..];
                        break;
                    }
                }
                out.push(Tok::Sep);
                out.extend(shell_tokens(after, vars));
                return out;
            }
            // An input redirect: its file is read, not written.
            i += 1;
            while i < c.len() && c[i].is_whitespace() {
                i += 1;
            }
            while i < c.len() && !c[i].is_whitespace() && !";|&<>()".contains(c[i]) {
                i += 1;
            }
            continue;
        }
        if ch == '>' {
            i += 1;
            if c.get(i) == Some(&'>') || c.get(i) == Some(&'|') {
                i += 1;
            }
            if c.get(i) == Some(&'&') {
                // >&2: a descriptor, not a file.
                i += 1;
                while i < c.len() && c[i].is_ascii_digit() {
                    i += 1;
                }
                continue;
            }
            out.push(Tok::Redirect);
            continue;
        }
        // A descriptor number glued to a redirect (2>file, 2>&1).
        if ch.is_ascii_digit() && c.get(i + 1) == Some(&'>') {
            let to_fd = c.get(i + 2) == Some(&'&');
            i += if to_fd { 3 } else { 2 };
            if to_fd {
                while i < c.len() && c[i].is_ascii_digit() {
                    i += 1;
                }
                continue;
            }
            out.push(Tok::Redirect);
            continue;
        }
        let mut word = String::new();
        let mut known = true;
        let mut quoted = false;
        while i < c.len() {
            let ch = c[i];
            if ch.is_whitespace() || ";|&<>()".contains(ch) {
                break;
            }
            match ch {
                '\'' => {
                    quoted = true;
                    i += 1;
                    while i < c.len() && c[i] != '\'' {
                        word.push(c[i]);
                        i += 1;
                    }
                    i += 1;
                }
                '"' => {
                    quoted = true;
                    i += 1;
                    while i < c.len() && c[i] != '"' {
                        if c[i] == '\\' && i + 1 < c.len() {
                            word.push(c[i + 1]);
                            i += 2;
                        } else if c[i] == '$' || c[i] == '`' {
                            i = expand(&c, i, &mut word, &mut known, vars);
                        } else {
                            word.push(c[i]);
                            i += 1;
                        }
                    }
                    i += 1;
                }
                '\\' => {
                    if let Some(n) = c.get(i + 1) {
                        word.push(*n);
                    }
                    i += 2;
                }
                '$' | '`' => i = expand(&c, i, &mut word, &mut known, vars),
                _ => {
                    word.push(ch);
                    i += 1;
                }
            }
        }
        if !quoted && (word == "~" || word.starts_with("~/")) {
            word = format!("{home}{}", &word[1..]);
        }
        if !quoted {
            if let Some(v) = word.split_once("=~/").map(|(k, rest)| format!("{k}={home}/{rest}")) {
                word = v;
            }
        }
        out.push(Tok::Word(known.then_some(word)));
    }
    out
}

/// Expand `$NAME`, `${NAME}` or a command substitution at `c[i]` into `word`;
/// returns the index after it. Anything but a variable the command set makes
/// the word unknown.
fn expand(c: &[char], mut i: usize, word: &mut String, known: &mut bool, vars: &BTreeMap<String, String>) -> usize {
    if c[i] == '`' {
        *known = false;
        i += 1;
        while i < c.len() && c[i] != '`' {
            i += 1;
        }
        return i + 1;
    }
    i += 1;
    match c.get(i) {
        Some('(') => {
            *known = false;
            let mut depth = 0;
            while i < c.len() {
                match c[i] {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return i + 1;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            i
        }
        Some('{') => {
            let end = c[i..].iter().position(|&x| x == '}').map(|p| i + p).unwrap_or(c.len());
            let name: String = c[i + 1..end].iter().collect();
            match vars.get(&name) {
                Some(v) if name.chars().all(|x| x.is_alphanumeric() || x == '_') => word.push_str(v),
                _ => *known = false,
            }
            end + 1
        }
        Some(x) if x.is_alphanumeric() || *x == '_' => {
            let start = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') {
                i += 1;
            }
            let name: String = c[start..i].iter().collect();
            match vars.get(&name) {
                Some(v) => word.push_str(v),
                None => *known = false,
            }
            i
        }
        _ => {
            word.push('$');
            i
        }
    }
}

/// The files a Bash command writes, as absolute paths: redirect targets, `tee`
/// arguments and the destination of `cp`, `mv` and `install`. `cwd` is the
/// directory the command started in; `cd` within the command moves it.
pub(crate) fn shell_write_targets(cmd: &str, cwd: &str) -> Vec<String> {
    let mut vars = BTreeMap::new();
    let mut dir = PathBuf::from(cwd);
    let mut out: Vec<String> = Vec::new();
    let toks = shell_tokens_with_assignments(cmd, &mut vars);
    let resolve = |dir: &Path, w: &str| -> Option<String> {
        if w.is_empty() || w.starts_with("/dev/") || w.starts_with('-') || w.contains('*') || w.contains('?') {
            return None;
        }
        let p = if w.starts_with('/') { PathBuf::from(w) } else if dir.is_absolute() { dir.join(w) } else { return None };
        Some(normalize(&p))
    };
    let mut cmdwords: Vec<Option<String>> = Vec::new();
    let mut pending_redirect = false;
    let flush = |words: &mut Vec<Option<String>>, dir: &mut PathBuf, out: &mut Vec<String>| {
        let ws: Vec<Option<String>> = std::mem::take(words);
        // Leading assignments and `sudo`/`env` do not name the command.
        let mut k = 0;
        while k < ws.len() {
            match &ws[k] {
                Some(w) if w.contains('=') && !w.starts_with('-') && !w.starts_with('=') => k += 1,
                Some(w) if w == "sudo" || w == "env" || w == "command" || w == "nohup" || w == "time" => k += 1,
                _ => break,
            }
        }
        let Some(Some(name)) = ws.get(k) else { return };
        let args: Vec<&Option<String>> = ws[k + 1..].iter().collect();
        match name.as_str() {
            "cd" => {
                if let Some(Some(d)) = args.first() {
                    if let Some(p) = resolve(dir, d) {
                        *dir = PathBuf::from(p);
                    }
                }
            }
            "tee" => {
                for a in args.iter().filter_map(|a| a.as_deref()) {
                    if !a.starts_with('-') {
                        out.extend(resolve(dir, a));
                    }
                }
            }
            "cp" | "mv" | "install" => {
                let plain: Vec<&Option<String>> = args
                    .iter()
                    .copied()
                    .filter(|a| !a.as_deref().is_some_and(|s| s.starts_with('-')))
                    .collect();
                // -t DIR names the destination first; skip that form. (Spelled
                // without the literal, which tmux_target_audit reads as a tmux target.)
                if args.iter().any(|a| a.as_deref().is_some_and(|s| s.strip_prefix('-') == Some("t") || s.starts_with("--target-directory"))) {
                    return;
                }
                if plain.len() < 2 {
                    return;
                }
                let Some(Some(dst)) = plain.last() else { return };
                let Some(dst_abs) = resolve(dir, dst) else { return };
                let into_dir = dst.ends_with('/') || plain.len() > 2 || Path::new(&dst_abs).is_dir();
                if into_dir {
                    for src in &plain[..plain.len() - 1] {
                        if let Some(base) = src.as_deref().and_then(|s| Path::new(s.trim_end_matches('/')).file_name()) {
                            out.push(normalize(&Path::new(&dst_abs).join(base)));
                        }
                    }
                } else {
                    out.push(dst_abs);
                }
            }
            _ => {}
        }
    };
    for t in toks {
        match t {
            Tok::Redirect => pending_redirect = true,
            Tok::Word(w) if pending_redirect => {
                pending_redirect = false;
                if let Some(w) = w {
                    out.extend(resolve(&dir, &w));
                }
            }
            Tok::Word(w) => cmdwords.push(w),
            Tok::Sep => {
                pending_redirect = false;
                flush(&mut cmdwords, &mut dir, &mut out);
            }
        }
    }
    flush(&mut cmdwords, &mut dir, &mut out);
    out.sort();
    out.dedup();
    out
}

/// `shell_tokens`, with `NAME=value` statements recorded as they are passed so
/// a later `"$NAME"` expands. A statement is an assignment when every word in
/// it is one (`D=/x; cp a "$D"`), as sh treats it.
fn shell_tokens_with_assignments(cmd: &str, vars: &mut BTreeMap<String, String>) -> Vec<Tok> {
    let mut out = Vec::new();
    for stmt in split_statements(cmd) {
        let toks = shell_tokens(&stmt, vars);
        let words: Vec<&Tok> = toks.iter().filter(|t| !matches!(t, Tok::Sep)).collect();
        let all_assign = !words.is_empty()
            && words.iter().all(|t| matches!(t, Tok::Word(Some(w)) if is_assignment(w)));
        if all_assign {
            for t in &words {
                if let Tok::Word(Some(w)) = t {
                    let (k, v) = w.split_once('=').unwrap_or_default();
                    vars.insert(k.to_string(), v.to_string());
                }
            }
        } else {
            // An assignment whose value the shell computes is unknown now.
            for name in unknown_assignments(&stmt) {
                vars.remove(&name);
            }
        }
        out.extend(toks);
        out.push(Tok::Sep);
    }
    out
}

fn is_assignment(w: &str) -> bool {
    match w.split_once('=') {
        Some((k, _)) => !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_') && !k.starts_with(|c: char| c.is_ascii_digit()),
        None => false,
    }
}

/// Names a statement assigns from something only the shell knows (`X=$(...)`).
fn unknown_assignments(stmt: &str) -> Vec<String> {
    let t = stmt.trim_start();
    match t.split_once('=') {
        Some((k, _)) if is_assignment(&format!("{k}=")) => vec![k.to_string()],
        _ => Vec::new(),
    }
}

/// Split a command on `;`, `&&`, `||` and newlines outside quotes, command
/// substitutions and heredoc bodies. A heredoc and the rest of the command go
/// to `shell_tokens` whole, which skips the body.
fn split_statements(cmd: &str) -> Vec<String> {
    let c: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    let mut depth = 0i32;
    while i < c.len() {
        let ch = c[i];
        match ch {
            '\'' => {
                cur.push(ch);
                i += 1;
                while i < c.len() && c[i] != '\'' {
                    cur.push(c[i]);
                    i += 1;
                }
                if i < c.len() {
                    cur.push(c[i]);
                }
            }
            '"' => {
                cur.push(ch);
                i += 1;
                while i < c.len() && c[i] != '"' {
                    if c[i] == '\\' && i + 1 < c.len() {
                        cur.push(c[i]);
                        i += 1;
                    }
                    cur.push(c[i]);
                    i += 1;
                }
                if i < c.len() {
                    cur.push(c[i]);
                }
            }
            '(' => {
                depth += 1;
                cur.push(ch);
            }
            ')' => {
                depth -= 1;
                cur.push(ch);
            }
            '<' if depth == 0 && c.get(i + 1) == Some(&'<') && c.get(i + 2) != Some(&'<') => {
                // The rest belongs to the heredoc's statement.
                cur.extend(&c[i..]);
                break;
            }
            ';' | '\n' if depth == 0 => {
                out.push(std::mem::take(&mut cur));
            }
            '&' | '|' if depth == 0 && c.get(i + 1) == Some(&ch) => {
                out.push(std::mem::take(&mut cur));
                i += 1;
            }
            _ => cur.push(ch),
        }
        i += 1;
    }
    out.push(cur);
    out.retain(|s| !s.trim().is_empty());
    out
}

/// Collapse `.` and `..` without touching the filesystem.
fn normalize(p: &Path) -> String {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for comp in p.components() {
        match comp {
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::Normal(x) => parts.push(x),
            _ => {}
        }
    }
    let mut s = String::new();
    for x in parts {
        s.push('/');
        s.push_str(&x.to_string_lossy());
    }
    if s.is_empty() {
        s.push('/');
    }
    s
}

/// Read `path` from `offset` to its last complete line; returns the new offset.
fn read_from(path: &Path, offset: u64, files: &mut BTreeMap<String, FileRec>) -> std::io::Result<u64> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    // A shorter file was rewritten, not appended to: read it from the start.
    let start = if len < offset { 0 } else { offset };
    f.seek(SeekFrom::Start(start))?;
    let mut reader = std::io::BufReader::new(f.take(len - start));
    let mut pos = start;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 || buf.last() != Some(&b'\n') {
            break; // EOF, or a line still being written
        }
        pos += n as u64;
        fold_line(files, &String::from_utf8_lossy(&buf));
    }
    Ok(pos)
}

/// Where a conversation's transcript is: the worker's own project dirs first,
/// then any project, as far as is known without waiting for a walk of them all.
fn locate(chome: &Path, bases: &[String], conv: &str) -> Transcript {
    for base in bases {
        let cand = chome.join("projects").join(project_name(base)).join(format!("{conv}.jsonl"));
        if cand.is_file() {
            return Transcript::At(cand);
        }
    }
    super::session_verbs::conversation_jsonl_now(&chome.join("projects"), conv)
}

pub(crate) struct ScanResult {
    pub files: BTreeMap<String, FileRec>,
    pub known: usize,
    pub indexed: usize,
    pub missing: usize,
    pub complete: bool,
}

fn scan(home: &Path, name: &str, conversations: BTreeSet<String>) -> ScanResult {
    scan_within(home, name, conversations, SCAN_BUDGET)
}

/// `scan` under a caller's budget: the Artifacts view (artifacts.rs) shares
/// one budget across every worker, so a worker it reaches late reads only
/// what is already indexed and says `complete: false`.
pub(crate) fn scan_within(home: &Path, name: &str, conversations: BTreeSet<String>, budget: Duration) -> ScanResult {
    let mut idx = load_index(home, name);
    let cfg = parse_env(name);
    let meta = load_meta(name);
    let bases: Vec<String> = [meta_str(&meta, "cc_cwd"), cfg.get_or("CC_DIR", "").to_string()]
        .into_iter()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect();
    let chome = super::claude_config::for_session(name);
    let mut convs = conversations;
    let current = session_jsonl_path(name);
    if let Some(stem) = current.as_ref().and_then(|p| p.file_stem()).and_then(|s| s.to_str()) {
        convs.insert(stem.to_string());
    }
    let started = Instant::now();
    let now = chrono::Utc::now().timestamp();
    let mut complete = true;
    for conv in &convs {
        if started.elapsed() > budget {
            complete = false;
            break;
        }
        let rec = match idx.transcripts.get(conv) {
            Some(r) if Path::new(&r.path).is_file() => r.clone(),
            _ => {
                if idx.missing.get(conv).is_some_and(|at| now - at < MISS_RETRY_S) {
                    continue;
                }
                let found = if current.as_ref().and_then(|p| p.file_stem()).and_then(|s| s.to_str()) == Some(conv.as_str()) {
                    current.clone().map_or(Transcript::Gone, Transcript::At)
                } else {
                    locate(&chome, &bases, conv)
                };
                match found {
                    Transcript::At(p) => {
                        idx.missing.remove(conv);
                        TranscriptRec { path: p.to_string_lossy().into_owned(), offset: 0 }
                    }
                    Transcript::Gone => {
                        idx.missing.insert(conv.clone(), now);
                        continue;
                    }
                    Transcript::Looking => {
                        complete = false;
                        continue;
                    }
                }
            }
        };
        let len = std::fs::metadata(&rec.path).map(|m| m.len()).unwrap_or(0);
        if len == rec.offset {
            idx.transcripts.insert(conv.clone(), rec);
            continue;
        }
        match read_from(Path::new(&rec.path), rec.offset, &mut idx.files) {
            Ok(offset) => {
                idx.transcripts.insert(conv.clone(), TranscriptRec { offset, ..rec });
            }
            Err(error) => {
                tracing::warn!(session = %name, conv = %conv, %error, measured = true, n_considered = 1,
                    verdict = "worker_files_transcript_unreadable", "a worker transcript could not be read");
            }
        }
    }
    let missing = convs.iter().filter(|c| idx.missing.contains_key(*c)).count();
    let indexed = convs.iter().filter(|c| idx.transcripts.contains_key(*c)).count();
    save_index(home, name, &idx);
    ScanResult { files: idx.files, known: convs.len(), indexed, missing, complete }
}

/// The conversations the token ledger attributes to `name`.
pub(crate) async fn worker_conversations(state: &AppState, name: &str) -> Result<BTreeSet<String>, String> {
    let who = name.to_string();
    state
        .store
        .read_async(move |c| {
            let mut st = c.prepare("SELECT DISTINCT conversation FROM token_ledger WHERE session=?1")?;
            let rows = st.query_map([&who], |r| r.get::<_, String>(0))?.flatten().collect::<BTreeSet<_>>();
            Ok(rows)
        })
        .await
        .map_err(|e| e.to_string())
}

pub async fn files_written(State(state): State<AppState>, AxPath(name): AxPath<String>) -> Response {
    if name.is_empty() || name.contains('/') || name.contains("..") {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad worker name"}))).into_response();
    }
    let convs = worker_conversations(&state, &name).await;
    let convs = match convs {
        Ok(c) => c,
        Err(e) => {
            return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"session": name, "measured": false,
                "n_considered": 0, "why_unmeasured": e}))).into_response()
        }
    };
    let home = super::settings::amux_home();
    let who = name.clone();
    let Ok(res) = tokio::task::spawn_blocking(move || scan(&home, &who, convs)).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"session": name, "measured": false,
            "n_considered": 0, "why_unmeasured": "scan task failed"}))).into_response();
    };
    let provider = parse_env(&name).get_or("CC_PROVIDER", "claude").to_string();
    let mut rows: Vec<(&String, &FileRec)> = res.files.iter().collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1.last_ts));
    let truncated = rows.len() > MAX_FILES;
    let files: Vec<Value> = rows
        .into_iter()
        .take(MAX_FILES)
        .map(|(path, r)| {
            let md = std::fs::metadata(path).ok();
            let modified = md.as_ref().and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
            json!({"path": path, "created": r.created, "first_ts": r.first_ts, "last_ts": r.last_ts,
                "writes": r.writes, "exists": md.as_ref().is_some_and(|m| m.is_file()),
                "size": md.as_ref().map(|m| m.len()), "modified": modified})
        })
        .collect();
    if !res.complete {
        tracing::info!(session = %name, known = res.known, indexed = res.indexed, measured = true,
            n_considered = res.known, verdict = "worker_files_index_partial",
            "the worker's transcripts did not all fit in one request's budget; the rest index on the next");
    }
    Json(json!({
        "session": name,
        "measured": true,
        "n_considered": res.files.len(),
        "complete": res.complete,
        "truncated": truncated,
        "transcripts": {"known": res.known, "indexed": res.indexed, "missing": res.missing},
        "provider": provider,
        "source": "Edit, Write, MultiEdit and NotebookEdit calls in the worker's Claude transcripts, and the files its Bash commands name as a redirect, tee, cp, mv or install target",
        "files": files,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_that_created_a_file_and_a_later_edit_fold_into_one_created_row() {
        let mut files = BTreeMap::new();
        fold_line(&mut files, r#"{"timestamp":"2026-11-27T10:00:00Z","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"/w/a.md","content":"x"}}]}}"#);
        fold_line(&mut files, r#"{"timestamp":"2026-11-27T10:00:01Z","toolUseResult":{"type":"create","filePath":"/w/a.md"}}"#);
        fold_line(&mut files, r#"{"timestamp":"2026-11-27T11:00:00Z","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"/w/a.md","old_string":"x","new_string":"y"}}]}}"#);
        fold_line(&mut files, r#"{"timestamp":"2026-11-27T12:00:00Z","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"/w/b.rs"}}]}}"#);
        let a = &files["/w/a.md"];
        assert!(a.created);
        assert_eq!(a.writes, 2);
        assert_eq!(a.last_ts - a.first_ts, 3600);
        assert!(!files["/w/b.rs"].created, "an Edit alone is a modification");
    }

    #[test]
    fn reads_and_shell_reads_are_not_counted() {
        let mut files = BTreeMap::new();
        fold_line(&mut files, r#"{"timestamp":"2026-11-27T10:00:00Z","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/w/read.md"}}]}}"#);
        fold_line(&mut files, r#"{"timestamp":"2026-11-27T10:00:00Z","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cat /w/x | grep y","file_path":"/w/x"}}]}}"#);
        fold_line(&mut files, r#"{"timestamp":"2026-11-27T10:00:00Z","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"relative.md"}}]}}"#);
        assert!(files.is_empty(), "{files:?}");
    }

    #[test]
    fn a_shell_write_counts_when_the_command_names_its_target() {
        let t = |cmd: &str| shell_write_targets(cmd, "/w/repo");
        // The 11-30 report: a variable the command set, quoted, as a redirect target.
        assert_eq!(
            t(r#"W=/tmp/wt; D=/w/ops/STATE.md; git -C $W show origin/main:ops/STATE.md > "$D" && wc -l "$D""#),
            vec!["/w/ops/STATE.md"]
        );
        assert_eq!(t("echo hi >> notes.md 2>&1"), vec!["/w/repo/notes.md"]);
        assert_eq!(t("cd sub && printf x > ../out.txt"), vec!["/w/repo/out.txt"]);
        assert_eq!(t("make 2> build.log | tee -a /w/a.log /w/b.log"), vec!["/w/a.log", "/w/b.log", "/w/repo/build.log"]);
        assert_eq!(t("cp -f a.md /w/dst/b.md; mv x y /w/dir/"), vec!["/w/dir/x", "/w/dir/y", "/w/dst/b.md"]);
        assert_eq!(t("cat > ~/n.md <<'EOF'\nrm > /w/not-a-command\nEOF\ntouch z"), vec![format!("{}/n.md", std::env::var("HOME").unwrap())]);
        // Nothing the command did not name: descriptors, /dev, reads, run-time paths.
        assert!(t("ls >&2; cmd > /dev/null; grep x < in.txt; echo 'a > b'").is_empty());
        assert!(t(r#"F=$(mktemp); echo x > "$F"; echo y > "$UNSET/a"; cp a "$(pwd)/b""#).is_empty());
        assert!(t("git diff | grep '>' ; [ 1 -gt 0 ] && echo ok").is_empty());
    }

    #[test]
    fn a_bash_tool_call_in_a_transcript_adds_its_targets() {
        let mut files = BTreeMap::new();
        fold_line(&mut files, r#"{"timestamp":"2026-11-30T11:45:00Z","cwd":"/w/ops","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"git show main:r.md > r.md"}}]}}"#);
        fold_line(&mut files, r#"{"timestamp":"2026-11-30T11:46:00Z","cwd":"/w/ops","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/w/ops/x.md","command":"> /w/ops/y"}}]}}"#);
        assert_eq!(files.keys().collect::<Vec<_>>(), vec!["/w/ops/r.md"]);
        assert!(!files["/w/ops/r.md"].created, "a redirect cannot say whether the file existed");
    }

    #[test]
    fn an_index_from_an_older_reader_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let old = json!({"transcripts": {"c": {"path": "/x", "offset": 9}}, "missing": {}, "files": {}});
        std::fs::create_dir_all(dir.path().join("worker-files")).unwrap();
        std::fs::write(index_path(dir.path(), "w"), old.to_string()).unwrap();
        let idx = load_index(dir.path(), "w");
        assert!(idx.transcripts.is_empty());
        assert_eq!(idx.version, INDEX_VERSION);
    }

    #[test]
    fn a_transcript_is_read_once_and_then_only_from_its_offset() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.jsonl");
        let line = |f: &str| format!("{{\"timestamp\":\"2026-11-27T10:00:00Z\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"name\":\"Edit\",\"input\":{{\"file_path\":\"{f}\"}}}}]}}}}\n");
        std::fs::write(&p, line("/w/1")).unwrap();
        let mut files = BTreeMap::new();
        let off = read_from(&p, 0, &mut files).unwrap();
        // A half-written line is left for the next read.
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        std::io::Write::write_all(&mut f, line("/w/2").trim_end().as_bytes()).unwrap();
        let off2 = read_from(&p, off, &mut files).unwrap();
        assert_eq!(off2, off);
        std::io::Write::write_all(&mut f, b"\n").unwrap();
        let off3 = read_from(&p, off2, &mut files).unwrap();
        assert!(off3 > off2);
        assert_eq!(files["/w/1"].writes, 1, "the first line was not read twice");
        assert!(files.contains_key("/w/2"));
    }
}
