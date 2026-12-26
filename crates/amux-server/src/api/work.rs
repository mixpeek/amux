//! Work: a raw terminal for one piece of work (Home, the Work side).
//!
//! Owner, 2026-12-22: "spin up the terminal, do the work then never think about
//! it again and it doesnt use any resources ... no schedulers, directories tied
//! to it, descriptions, board, no coordination. but i can export it + context to
//! a worker (or promote it to a worker anytime)".
//!
//! No new primitive (A1): it is an isolated worker (the raw CLI, A9) carrying
//! `CC_WORK=1`. It runs in a scratch folder of its own, is left out of the
//! Workers list, and is archived once it has sat idle at a prompt
//! (`board_drive::retire_intent_workers`), which ends its processes and keeps
//! its conversation. The owner's next send wakes it (`session_verbs::send_post`).
//!
//! - `POST /api/work {text?, yolo?, dir?, worker?, checkout?, expire_minutes?}`: start one, already working on `text`,
//!   in `dir`, its own copy of `worker`'s repo (`checkout: copy`) or a scratch folder of its own. A
//!   person, an MCP client or a worker may; a worker's is the owner's to read.
//!   `worker` tracks it as that worker's job: a link on the job's own env, and nothing
//!   else. The worker is sent no message and the job is given none of its
//!   conversation, inbox or orders. `checkout: "copy"` runs it in its own
//!   worktree of the worker's repo, so no two sessions write in one checkout.
//!   `expire_minutes` is how long it may sit idle before it shuts down (0: never). One a
//!   worker starts gets `WORKER_STARTED_IDLE_MINUTES` unless it says otherwise; one the
//!   owner starts stays up unless they, or a scope, set a limit.
//! - `GET  /api/work`: every one, newest first.
//! - `GET  /api/work/{name}`: its state, its last answer and `tail` of the conversation.
//! - `PATCH /api/work/{name} {title}`: rename it (the owner's); its folder stays.
//! - `POST /api/work/{name}/send {text}`: say more; it wakes if it had shut down.
//! - `POST /api/work/{name}/track {worker}`: track it later, or not ("").
//! - `GET /api/work/{worker}/jobs`: a worker's jobs, with their messages and commits.
//! - `POST /api/work/{name}/promote`: make it an ordinary worker.
//! - `POST /api/work/{name}/export {worker?, note?}`: write its conversation to
//!   a file and, when a worker is named, send that worker the file.

use super::{outcome_plan, session_verbs as sv, AppState};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

pub(crate) const WORK_KEY: &str = "CC_WORK";
pub(crate) const TITLE_KEY: &str = "CC_WORK_TITLE";
/// The worker this job is tracked under.
pub(crate) const FOR_KEY: &str = "CC_WORK_FOR";
/// Jobs one read returns, newest first; each costs two bounded git reads.
const JOBS_MAX: usize = 30;
const JOB_COMMITS_MAX: &str = "20";
/// Minutes a Work terminal sits idle before it shuts down; scoped. Unset or 0
/// keeps it up: idle shutdown is opt-in (owner, 2026-12-24).
pub(crate) const IDLE_MINUTES_KEY: &str = "AMUX_WORK_IDLE_MINUTES";
pub(crate) const IDLE_MINUTES_DEFAULT: f64 = 0.0;
/// The limit a terminal gets when a WORKER started it and named none. Nobody is
/// watching a worker's scratch terminal: "Say pineapple and stop" sat idle for 20
/// hours on 2026-12-25 because every limit was opt-in and its creator set none.
const WORKER_STARTED_IDLE_MINUTES: f64 = 30.0;
/// A week; a longer limit is a typo or means "never", which is 0.
const IDLE_MINUTES_MAX: f64 = 10_080.0;

/// The idle limit to write on a new terminal. `None` writes nothing, which leaves
/// it to the group and global scopes (and to "never" when they are silent too).
fn idle_limit(asked: &Value, by_worker: bool, scoped: bool) -> Result<Option<f64>, String> {
    if asked.is_null() {
        return Ok((by_worker && !scoped).then_some(WORKER_STARTED_IDLE_MINUTES));
    }
    asked.as_f64().filter(|m| *m == 0.0 || (1.0..=IDLE_MINUTES_MAX).contains(m)).map(Some)
        .ok_or_else(|| format!("expire_minutes is 0 (never) or 1 to {IDLE_MINUTES_MAX} minutes idle, not {asked}"))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/work", get(list).post(start))
        .route("/api/work/{name}", get(read).patch(rename))
        .route("/api/work/{name}/send", post(send))
        .route("/api/work/{name}/jobs", get(jobs))
        .route("/api/work/{name}/track", post(track))
        .route("/api/work/{name}/promote", post(promote))
        .route("/api/work/{name}/export", post(export))
}

fn refuse(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

pub(crate) fn is_work(name: &str) -> bool {
    sv::env_flag_on(sv::parse_env(name).get(WORK_KEY))
}

/// The words of a request that say what it is about: no small words, none of
/// the asking ("I want you to make sure"), no links.
fn telling_words(text: &str) -> Vec<&str> {
    const SMALL: &[&str] = &["a", "an", "and", "are", "at", "be", "can", "could", "do", "for", "from", "go", "i", "if", "im", "in", "is", "it", "its", "me",
        "my", "of", "on", "or", "please", "should", "so", "tell", "that", "the", "their", "them", "this", "through", "thru", "to", "u", "up", "we", "what",
        "with", "you", "your", "all",
        "every", "our", "us", "these", "those", "some", "any", "there", "as", "by", "but", "not", "when", "how", "why", "who", "which", "where", "will", "would", "was", "were", "has", "have", "had",
        "want", "need", "needs", "make", "sure", "help", "let", "lets", "give", "get", "use", "try", "just", "also", "now", "maybe", "think", "like", "really",
        "able", "going", "doing", "yourself", "couple", "thing", "things", "stuff", "hey", "ok", "okay", "dont",
        "s", "t", "re", "ve", "ll", "d", "m", "don"];
    let words: Vec<&str> = text.split_whitespace().filter(|w| !w.contains("://"))
        .flat_map(|w| w.split(|c: char| !c.is_ascii_alphanumeric())).filter(|w| !w.is_empty()).collect();
    let telling: Vec<&str> = words.iter().copied().filter(|w| !SMALL.contains(&w.to_lowercase().as_str())).collect();
    if telling.is_empty() { words } else { telling }
}

/// The words an id and its folder carry before the short code.
const ID_WORDS: usize = 3;
/// The words a title has until the model has named the task.
const TITLE_WORDS: usize = 4;
/// The longest name taken from the model; it is asked for five words at most.
const NAME_WORDS_MAX: usize = 7;
const NAME_CHARS_MAX: usize = 60;

/// The worker and folder name: the title's first words.
fn slug_of(title: &str) -> String {
    let s = title.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).take(ID_WORDS).collect::<Vec<_>>().join("-");
    let s: String = s.chars().take(40).collect();
    let s = s.trim_end_matches('-');
    if s.is_empty() { "terminal".into() } else { s.into() }
}

/// Four letters and digits that are not misread for each other, always starting with a letter.
fn short_code() -> String {
    const A: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let r = ulid::Ulid::new().random().to_le_bytes();
    r[..4].iter().enumerate().map(|(i, b)| A[*b as usize % if i == 0 { 23 } else { A.len() }] as char).collect()
}

fn title_of(text: &str) -> String {
    if text.trim().is_empty() {
        return BLANK_TITLE.into();
    }
    // A folder and a list row are read by more than the prompt is.
    let text = sv::redact_prompt_secrets(text);
    let words = telling_words(&text);
    let mut c = words.iter().take(TITLE_WORDS).copied().collect::<Vec<_>>().join(" ");
    if c.is_empty() {
        return BLANK_TITLE.into();
    }
    c[..1].make_ascii_uppercase();
    c
}

/// A model's name for a task, whole or not at all: a name cut mid-phrase says
/// the wrong thing ("Old worktree" for "Old worktree cleanup"). None when it is
/// too long or is an answer to the task.
pub(crate) fn name_from_model(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    // `typed_title` also takes out what an env file cannot carry.
    let name = typed_title(line);
    let name = name.trim_matches(|c: char| matches!(c, '\'' | '*' | '#' | '.' | '“' | '”') || c.is_whitespace());
    let first = name.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '’' | ',')).next().unwrap_or("").to_lowercase();
    let answer = matches!(first.as_str(), "i" | "sure" | "sorry" | "okay");
    let fits = name.split_whitespace().count() <= NAME_WORDS_MAX && name.chars().count() <= NAME_CHARS_MAX;
    (fits && !answer && name.chars().any(char::is_alphanumeric)).then(|| name.to_string())
}

/// The model was slow or the terminal was blank: name it when it answers. Its
/// folder keeps the name it was made with.
fn name_later(name: &str, text: &str) {
    if cfg!(test) || text.trim().is_empty() {
        return;
    }
    let (name, text) = (name.to_string(), text.to_string());
    let given = sv::parse_env(&name).get(TITLE_KEY).unwrap_or("").to_string();
    tokio::spawn(async move {
        if let Some(title) = sv::name_for_task(&text, std::time::Duration::from_secs(60)).await {
            // Renamed meanwhile: what the owner typed stays.
            if is_work(&name) && sv::parse_env(&name).get(TITLE_KEY).unwrap_or("") == given {
                sv::set_work_title(&name, &title);
            }
        }
    });
}

const REQUEST_KEY: &str = "CC_WORK_REQUEST";

fn started_by_request(request: &str) -> Option<(String, String)> {
    if request.is_empty() {
        return None;
    }
    std::fs::read_dir(crate::config::amux_home().join("sessions")).ok()?.flatten().find_map(|e| {
        let file = e.file_name().to_string_lossy().into_owned();
        let name = file.strip_suffix(".env")?;
        let env = sv::parse_env(name);
        (env.get(REQUEST_KEY) == Some(request)).then(|| (name.to_string(), env.get(TITLE_KEY).unwrap_or("").to_string()))
    })
}

const BLANK_TITLE: &str = "Terminal";

/// A Work terminal still waiting for the message that names it.
pub(crate) fn is_blank_work(name: &str) -> bool {
    is_work(name) && sv::parse_env(name).get(TITLE_KEY) == Some(BLANK_TITLE)
}

/// The first message into a blank terminal is what it is about.
pub(crate) fn title_if_blank(name: &str, text: &str) {
    if is_work(name) && sv::parse_env(name).get(TITLE_KEY) == Some(BLANK_TITLE) {
        sv::set_work_title(name, &title_of(text));
        name_later(name, text);
    }
}

/// The engine picked for it; empty is the fleet default.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Engine {
    pub provider: String,
    pub model: String,
}

impl Engine {
    pub(crate) fn from_body(body: &Value) -> Self {
        let s = |k: &str| body[k].as_str().unwrap_or("").trim().to_string();
        Engine { provider: s("provider").to_ascii_lowercase(), model: s("model") }
    }
}

fn create_body(name: &str, title: &str, text: &str, yolo: bool, dir: &str, engine: &Engine) -> Value {
    let mut b = json!({"name": name, "dir": dir, "prompt": text, "isolated": true, "chat": false, "tags": [],
        "yolo": yolo, "worktree": false, "retire_when_done": true, "work_title": title});
    if !engine.provider.is_empty() {
        b["provider"] = json!(engine.provider);
    }
    if !engine.model.is_empty() {
        b["model"] = json!(engine.model);
    }
    b
}

/// The folder the owner picked for a new terminal or chat: absolute, there, and
/// one amux may open. `Ok(None)` when none was picked.
pub(crate) fn picked_dir(body: &Value) -> Result<Option<String>, String> {
    let raw = body["dir"].as_str().unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let p = super::fs::expanduser(raw);
    let why = if !p.is_absolute() {
        "is not a full path"
    } else if !super::fs::is_path_allowed(&p) {
        "is not a folder amux may open"
    } else if !p.is_dir() {
        "is not a folder on this machine"
    } else {
        return Ok(Some(p.to_string_lossy().into_owned()));
    };
    tracing::warn!(dir = raw, why, measured = true, n_considered = 1, verdict = "home_start_dir_refused", "a start named a folder it cannot run in");
    Err(format!("{raw} {why}"))
}

/// A worker a job can be tracked under: one that exists, is not itself a Work
/// terminal, and is not archived.
#[allow(clippy::result_large_err)]
fn trackable(worker: &str) -> Result<(), Response> {
    let known = !worker.contains(['/', '\\']) && sv::env_path(worker).is_file();
    if !known || is_work(worker) {
        return Err(refuse(StatusCode::NOT_FOUND, format!("there is no worker named {worker}")));
    }
    if sv::env_flag_on(sv::parse_env(worker).get("CC_ARCHIVED")) {
        return Err(refuse(StatusCode::CONFLICT, format!("{worker} is archived; restore it to track work under it")));
    }
    Ok(())
}

/// The repo a worker works in, for a job's own copy of it.
async fn repo_of(worker: &str) -> Option<String> {
    let dir = sv::parse_env(worker).get("CC_DIR").unwrap_or("").trim().to_string();
    if dir.is_empty() {
        return None;
    }
    git(&dir, &["rev-parse", "--show-toplevel"]).await.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub(crate) async fn git(dir: &str, args: &[&str]) -> Option<String> {
    let run = tokio::process::Command::new("git").arg("-C").arg(dir).args(args)
        .stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(8), run).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Minutes this terminal may sit idle before it shuts down; 0 is never.
pub(crate) fn idle_minutes(name: &str) -> f64 {
    crate::environment::resolve(crate::environment::Scope::Lane(name), IDLE_MINUTES_KEY)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(IDLE_MINUTES_DEFAULT)
}

fn scratch_dir(name: &str) -> std::path::PathBuf {
    crate::config::amux_home().join("work").join(name)
}

async fn start(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let text = body["text"].as_str().unwrap_or("").trim().to_string();
    // A retry of a start whose answer was lost names the terminal it made.
    let request: String = body["request_id"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(64).collect();
    if let Some(r) = repeated(&request) {
        return r;
    }
    let picked = match picked_dir(&body) {
        Ok(d) => d,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, e),
    };
    // The creator's own group is not the terminal's, so only the global scope can already set one.
    let scoped = crate::environment::resolve(crate::environment::Scope::Global, IDLE_MINUTES_KEY).is_some();
    let expire = match idle_limit(&body["expire_minutes"], headers.contains_key("x-amux-session"), scoped) {
        Ok(m) => m,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, e),
    };
    let worker = body["worker"].as_str().unwrap_or("").trim().to_string();
    if !worker.is_empty() {
        // A worker's own job is its own; nobody files work under a peer.
        if headers.get("x-amux-session").is_some_and(|v| v.to_str().ok() != Some(worker.as_str())) {
            return refuse(StatusCode::FORBIDDEN, "a worker may track work only under itself");
        }
        if let Err(r) = trackable(&worker) {
            return r;
        }
    }
    // The repo a job works in its own copy of; None is the picked or a scratch folder.
    let repo = match body["checkout"].as_str().unwrap_or("scratch") {
        "scratch" => None,
        "copy" if picked.is_some() => return refuse(StatusCode::BAD_REQUEST, "choose a folder or a copy of the worker's repo, not both"),
        "copy" if worker.is_empty() => return refuse(StatusCode::BAD_REQUEST, "choose the worker whose repo this should work in"),
        "copy" => match repo_of(&worker).await {
            Some(repo) => Some(repo),
            None => return refuse(StatusCode::CONFLICT, format!("{worker} does not work in a git repo, so there is no copy to make; use a scratch folder")),
        },
        other => return refuse(StatusCode::BAD_REQUEST, format!("checkout is \"scratch\" or \"copy\", not \"{other}\"")),
    };
    let shell = body["worker_type"].as_str() == Some("shell");
    // Not said: the owner's "new workers start in YOLO" setting, as the dashboard sends it.
    // The Mac app's Scratch > in iTerm starts one without saying. A plain shell has no
    // agent to give it to.
    let yolo = match body["yolo"].as_bool() {
        _ if shell => false,
        Some(y) => y,
        None => state.store.read_async(|c| Ok(super::prefs::yolo_default(c))).await.unwrap_or_else(|error| {
            tracing::warn!(%error, measured = false, n_considered = 0, verdict = "work_yolo_default_unread", "the YOLO default could not be read; the terminal starts without it");
            false
        }),
    };
    let mut engine = Engine::from_body(&body);
    if shell {
        if !engine.provider.is_empty() && engine.provider != "shell" {
            return refuse(StatusCode::BAD_REQUEST, "A plain shell has no agent provider");
        }
        engine.provider = "shell".into();
    }
    launch(state, headers, Launch { text, title: None, request, worker, picked, repo, yolo, engine, expire }).await
}

/// The answer to a start whose first answer was lost.
fn repeated(request: &str) -> Option<Response> {
    let (name, title) = started_by_request(request)?;
    tracing::info!(session = %name, measured = true, n_considered = 1, verdict = "work_start_repeated", "a repeated start was answered with the terminal it already made");
    Some(Json(json!({"ok": true, "name": name, "title": title, "repeated": true})).into_response())
}

/// A start with its choices made: `POST /api/work`, and an opportunity's (`opportunities.rs`).
#[derive(Default)]
pub(crate) struct Launch {
    pub text: String,
    /// Named by the caller; None names it from the text.
    pub title: Option<String>,
    pub request: String,
    pub worker: String,
    pub picked: Option<String>,
    /// The repository it gets its own copy of.
    pub repo: Option<String>,
    pub yolo: bool,
    pub engine: Engine,
    /// Its own idle limit in minutes; None leaves it to the scopes.
    pub expire: Option<f64>,
}

pub(crate) async fn launch(state: AppState, headers: HeaderMap, l: Launch) -> Response {
    let Launch { text, title: named, request, worker, picked, repo, yolo, engine, expire } = l;
    static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one_at_a_time = STARTING.lock().await;
    if let Some(r) = repeated(&request) {
        return r;
    }
    let mut taken = outcome_plan::taken_names(&crate::config::amux_home());
    if let Some(repo) = &repo {
        // A folder already there is someone's checkout, and a start would reuse it.
        let copies = std::path::Path::new(repo).join(".worktrees");
        taken.extend(std::fs::read_dir(copies).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()));
    }
    // Named from what it is about, folder and all: "u-go-thru" was the first
    // words of "Can u go thru all the wt- folders" (owner, 2026-12-22).
    // The words name it at once and the model's name follows: waiting for the
    // model cost 2.4 s before anything had started.
    let shell = engine.provider == "shell";
    let title = named.clone().unwrap_or_else(|| title_of(&text));
    let base = if shell { "shell".to_string() } else if text.is_empty() { "terminal".to_string() } else { slug_of(&title) };
    // The id, folder and tmux session are never reused: a short code follows the words
    // ("speech-to-7k2f"), so an old terminal's folder, conversation or history is never
    // taken for a new one's (owner, 2026-12-22). The title shows without it.
    let name = outcome_plan::unique(&format!("{base}-{}", short_code()), &taken);
    let title = if shell { format!("Plain shell · {}", name.trim_start_matches("shell-")) } else { title };
    let in_picked = picked.is_some();
    let dir = picked.unwrap_or_else(|| scratch_dir(&name).to_string_lossy().into_owned());
    let mut create = create_body(&name, &title, &text, yolo, &dir, &engine);
    create["work_for"] = json!(worker);
    if let Some(m) = expire {
        create["work_idle_minutes"] = json!(m);
    }
    if let Some(repo) = repo {
        create["dir"] = json!(repo);
        create["worktree"] = json!(true);
    }
    let made = super::sessions_legacy::create_session_legacy(State(state), headers,
        Some(Json(create))).await;
    if !made.status().is_success() {
        return made;
    }
    if named.is_none() && !shell {
        name_later(&name, &text);
    }
    if !request.is_empty() {
        sv::set_env_key(&name, REQUEST_KEY, &request);
    }
    tracing::info!(session = %name, provider = %engine.provider, model = %engine.model, in_picked_dir = in_picked, tracked_under = %worker, expire_minutes = ?expire, measured = true, n_considered = 1, verdict = "work_started", "a Work terminal was started");
    (StatusCode::CREATED, Json(json!({"ok": true, "name": name, "title": title, "worker": worker, "expire_minutes": idle_minutes(&name)}))).into_response()
}

async fn track(headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "tracking a Work terminal is the owner's call");
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let worker = body["worker"].as_str().unwrap_or("").trim().to_string();
    if !worker.is_empty() {
        if let Err(r) = trackable(&worker) {
            return r;
        }
    }
    if let Err(e) = sv::set_work_for(&name, &worker) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    tracing::info!(session = %name, tracked_under = %worker, measured = true, n_considered = 1, verdict = "work_tracked",
        "a Work terminal's tracking link changed");
    Json(json!({"ok": true, "name": name, "worker": worker})).into_response()
}

struct Job {
    name: String,
    title: String,
    dir: String,
    copy: bool,
    archived: bool,
    messages: i64,
    first_ms: Option<i64>,
    last_ms: Option<i64>,
}

/// A worker's jobs, newest message first. A link made before the worker was
/// renamed still counts.
fn jobs_of(conn: &rusqlite::Connection, worker: &str) -> rusqlite::Result<Vec<Job>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(sv::sessions_dir()).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some(name) = file.strip_suffix(".env") else { continue };
        let env = sv::parse_env(name);
        let under = env.get(FOR_KEY).unwrap_or("");
        if !sv::env_flag_on(env.get(WORK_KEY)) || under.is_empty() || (under != worker && !sv::origin_renamed_to(conn, under, worker)) {
            continue;
        }
        let (messages, first_ms, last_ms) = conn.query_row(
            "SELECT COUNT(*), MIN(ts), MAX(ts) FROM cmd_history WHERE session=?1", [name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        out.push(Job {
            name: name.to_string(), title: env.get(TITLE_KEY).unwrap_or(BLANK_TITLE).to_string(),
            dir: env.get("CC_DIR").unwrap_or("").to_string(), copy: env.get("CC_WORKTREE") == Some("1"),
            archived: sv::env_flag_on(env.get("CC_ARCHIVED")), messages, first_ms, last_ms,
        });
    }
    out.sort_by_key(|j| std::cmp::Reverse(j.last_ms));
    Ok(out)
}

/// `sha \x1f subject` lines as commits, dropping a subject already in `skip`
/// (a landed commit is the same work under a new sha).
fn commits(text: &str, on_main: bool, skip: &[Value]) -> Vec<Value> {
    text.lines().filter_map(|l| l.split_once('\x1f'))
        .filter(|(_, s)| !skip.iter().any(|c| c["subject"] == *s))
        .map(|(sha, s)| json!({"sha": sha, "subject": s, "on_main": on_main})).collect()
}

/// The commits a job made in its own copy: on main by the session stamp every
/// commit carries, and the rest from the copy itself. `None`: not readable.
async fn job_commits(job: &Job) -> Option<Vec<Value>> {
    // At least 1: git reads `@0` as now, which hides every landed commit.
    let since = format!("--since=@{}", (job.first_ms.unwrap_or(0) / 1000).max(1));
    let stamp = format!("--grep=^Amux-Session: {}$", regex::escape(&job.name));
    let copy = std::path::Path::new(&job.dir).join(".worktrees").join(&job.name);
    let copy = copy.to_string_lossy().into_owned();
    let base = crate::base_ref::remote_of_async(&job.dir).await;
    let ahead = format!("{base}..HEAD");
    let on_main = ["log", &base, "-n", JOB_COMMITS_MAX, &since, "-E", &stamp, "--format=%h%x1f%s"];
    let in_copy = ["log", &ahead, "-n", JOB_COMMITS_MAX, "--format=%h%x1f%s"];
    let (landed, waiting) = tokio::join!(git(&job.dir, &on_main), git(&copy, &in_copy));
    if landed.is_none() && waiting.is_none() {
        return None;
    }
    let mut out = commits(&landed.unwrap_or_default(), true, &[]);
    let more = commits(&waiting.unwrap_or_default(), false, &out);
    out.extend(more);
    Some(out)
}

async fn jobs(State(state): State<AppState>, headers: HeaderMap, Path(worker): Path<String>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "a worker's separate jobs are listed for the owner");
    }
    let read = state.store.read_async(move |conn| Ok(jobs_of(conn, &worker)?)).await;
    let mut list = match read {
        Ok(v) => v,
        Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("could not read the jobs: {e}")),
    };
    let total = list.len();
    list.truncate(JOBS_MAX);
    let made = futures::future::join_all(list.iter().map(|j| async move { if j.copy { job_commits(j).await } else { Some(Vec::new()) } })).await;
    let rows: Vec<Value> = list.iter().zip(made).map(|(j, c)| json!({
        "name": j.name, "title": j.title, "checkout": if j.copy { "copy" } else if std::path::Path::new(&j.dir) == scratch_dir(&j.name) { "scratch" } else { "folder" }, "archived": j.archived,
        "messages": j.messages, "started_ms": j.first_ms, "last_message_ms": j.last_ms,
        "commits_measured": c.is_some(), "commits": c.unwrap_or_default(),
    })).collect();
    Json(json!({"jobs": rows, "total": total, "measured": true})).into_response()
}

/// A worker reads only what it started: a Work terminal is isolated (A9).
fn may_read(headers: &HeaderMap, env: &sv::EnvFile) -> bool {
    headers.get("x-amux-session").and_then(|v| v.to_str().ok()).is_none_or(|w| env.get("CC_SPAWNED_BY") == Some(w))
}

/// What the terminal's own lifecycle hook last said, and when (unix seconds):
/// a raw CLI sends no amux report, only this.
pub(crate) fn last_event(state: &AppState, name: &str) -> Option<(&'static str, f64)> {
    let conn = state.store.read().ok()?;
    let v = super::native_status::history(&conn, name).into_iter().next()?;
    Some((state_of(v["event"].as_str().unwrap_or("")), v["event_ts"].as_f64()?))
}

/// When a Work terminal's last turn ended, from its lifecycle events, newest
/// first: the newest `Stop`, not the exit that follows ten idle minutes later.
pub(crate) fn turn_ended_at(events: &[Value]) -> Option<f64> {
    let at = |v: &Value| v["event_ts"].as_f64();
    events.iter().find(|v| v["event"] == "Stop").and_then(at).or_else(|| {
        events.iter().find(|v| state_of(v["event"].as_str().unwrap_or("")) == "ready").and_then(at)
    })
}

fn state_of(event: &str) -> &'static str {
    match event {
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "SubagentStart" | "SubagentStop" | "PreCompact" => "working",
        "PermissionRequest" | "Notification" => "waiting",
        _ => "ready",
    }
}

/// The status Workers shows, from the same signals, in this API's words.
fn worker_status(status: &str, background: bool) -> Option<&'static str> {
    match status {
        "active" => Some("working"),
        "waiting" | "blocked" => Some("waiting"),
        "starting" => Some("starting"),
        "idle" if background => Some("working"),
        "idle" => Some("ready"),
        _ => None,
    }
}

/// This terminal's detached lands still on their way to main (owner,
/// 2026-12-23: "set and forget"; docs/design/set-and-forget-landing.md).
/// `amux land --detach` writes ~/.amux/locks/detached/<pid> with the lane on
/// line 1 and removes it when the land ends, landed or refused. A file whose
/// pid is gone is a land that died, so it is not counted.
pub(crate) fn landing_count(home: &std::path::Path, name: &str) -> usize {
    landing_counts(home).get(name).copied().unwrap_or(0)
}

/// [`landing_count`] for every worker at once: the worker list asks for all of them, and one
/// folder read answers them where one each would read it as many times as there are workers.
pub(crate) fn landing_counts(home: &std::path::Path) -> std::collections::HashMap<String, usize> {
    let mut out = std::collections::HashMap::new();
    let Ok(rd) = std::fs::read_dir(home.join("locks").join("detached")) else { return out };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|f| f.parse::<i32>().ok()) else { continue };
        let Some(lane) = std::fs::read_to_string(e.path()).ok().and_then(|t| t.lines().next().map(|l| l.trim().to_string())) else { continue };
        if !lane.is_empty() && crate::runtime_jobs::shell_detached::pid_alive(pid) {
            *out.entry(lane).or_insert(0) += 1;
        }
    }
    out
}

/// Where this terminal's land is on its way to main, for the row's progress
/// mark (owner, 2026-12-25: "a status indicator instead of landing"): the
/// furthest along of its live lands. `checking` until it has a ticket, then
/// `in_line` with its place, then `merging` once it holds the lease or rides in
/// the holder's batch. Read from what `amux land` keeps: a record in
/// ~/.amux/land-pending (line 3 the queue dir, 4 the ticket, 8 the lane).
/// Call it only for a terminal `landing_count` found landing.
pub(crate) fn landing_step(home: &std::path::Path, name: &str) -> Value {
    let alive = |ticket: &str| ticket.rsplit('-').next().and_then(|p| p.parse::<i32>().ok())
        .is_some_and(crate::runtime_jobs::shell_detached::pid_alive);
    let mut best: Option<usize> = None; // the place in line; 0 is merging
    for e in std::fs::read_dir(home.join("land-pending")).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().contains(".tmp.") { continue }
        let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
        let l: Vec<&str> = text.lines().map(str::trim).collect();
        if l.get(7) != Some(&name) || !alive(l[3]) { continue }
        let (queue, ticket) = (std::path::Path::new(l[2]), l[3]);
        let held = std::fs::read_to_string(queue.with_extension("").join("tname")).is_ok_and(|t| t.trim() == ticket);
        let batched = |t: &str| std::fs::read_to_string(queue.join(format!(".inbatch-{t}"))).ok()
            .and_then(|m| m.lines().nth(1).and_then(|p| p.trim().parse::<i32>().ok()))
            .is_some_and(crate::runtime_jobs::shell_detached::pid_alive);
        let place = if held || batched(ticket) { 0 } else {
            // Ticket names sort in arrival order.
            1 + std::fs::read_dir(queue).into_iter().flatten().flatten()
                .map(|t| t.file_name().to_string_lossy().into_owned())
                .filter(|t| !t.starts_with('.') && t.as_str() < ticket && alive(t) && !batched(t)).count()
        };
        best = Some(best.map_or(place, |b| b.min(place)));
    }
    match best {
        None => json!({"step": "checking"}),
        Some(0) => json!({"step": "merging"}),
        Some(place) => json!({"step": "in_line", "place": place}),
    }
}

/// The row's status with its lands counted: a terminal that has nothing left
/// to do but whose work is still being landed reads `landing`, never
/// `finished` or `ready`, so `finished` means nothing of it is on its way.
fn with_landing(status: &'static str, landing: usize) -> &'static str {
    match status {
        "finished" | "ready" if landing > 0 => "landing",
        s => s,
    }
}

/// A terminal that is not up is still starting for this long.
const START_GRACE_S: f64 = 180.0;

fn row(state: &AppState, name: &str, env: &sv::EnvFile, signals: Option<&super::sessions_legacy::FleetSignals>) -> Value {
    let event = last_event(state, name);
    let running = signals.map(|s| s.agent_running(&format!("amux-{name}")));
    let seen = signals.filter(|_| running == Some(true)).and_then(|s| {
        let (status, ex) = s.derive_status_explain(name, true);
        worker_status(&status, crate::runtime_jobs::board_drive::explain_has_background_work(&ex))
    });
    let asleep = running != Some(true) && sv::env_flag_on(env.get("CC_ARCHIVED"));
    // Not up and nothing heard for a while: it stopped. Without this a dead one
    // read "starting", or the last thing it did, for good.
    let started = std::fs::metadata(sv::env_path(name)).and_then(|m| m.modified()).ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    let heard = event.map_or(started, |e| e.1.max(started));
    let stopped = running == Some(false) && crate::config::now_f64() - heard > START_GRACE_S;
    // Only Claude Code sends the lifecycle events that say a new one is up.
    let provider = sv::provider_of(env);
    let meta = sv::load_meta(name);
    let status = match event {
        _ if asleep => "finished",
        _ if provider == "shell" && running == Some(true) => seen.unwrap_or("ready"),
        _ if provider == "shell" && running == Some(false) && sv::meta_i64(&meta, "last_started") > 0 => "finished",
        _ if stopped => "stopped",
        Some(e) => seen.unwrap_or(e.0),
        None if provider == "claude" => "starting",
        None => seen.unwrap_or("starting"),
    };
    let landing = landing_count(&crate::config::amux_home(), name);
    let status = with_landing(status, landing);
    // Its turn is over: is it done, or is something left with the person?
    let open = (matches!(status, "ready" | "landing") || (status == "working" && event.is_some_and(|e| e.0 == "ready"))).then(|| {
        let events = state.store.read().ok().map(|c| super::native_status::history(&c, name)).unwrap_or_default();
        super::work_turn::open_item(&sv::load_meta(name), &events, status == "ready", crate::config::now_f64())
    }).flatten();
    let status = if open.is_some() { "waiting" } else { status };
    json!({"name": name, "title": env.get(TITLE_KEY).unwrap_or(""), "status": status, "asleep": asleep, "landing": landing,
        "expire_minutes": idle_minutes(name), "landing_step": (landing > 0).then(|| landing_step(&crate::config::amux_home(), name)),
        "waiting_on": open.map(|o| json!({"why": o.source, "text": o.text, "since": o.since})),
        "started_by": env.get("CC_SPAWNED_BY"),
        "created_by": super::attribution::made_by(meta.get("created_by").unwrap_or(&Value::Null),
            env.get("CC_CREATOR").unwrap_or(""), env.get("CC_SPAWNED_BY").unwrap_or("")), "last_event_at": event.map(|e| e.1), "url": format!("/#peek={name}")})
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let dir = crate::config::amux_home().join("sessions");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Json(json!({"work": [], "measured": false, "n_considered": 0, "why_unmeasured": format!("cannot read {}", dir.display())})).into_response();
    };
    let signals = sv::boundary_signals(&state, None).await;
    let mut n = 0;
    let mut rows: Vec<(std::time::SystemTime, Value)> = vec![];
    for e in rd.flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        let Some(name) = file.strip_suffix(".env") else { continue };
        n += 1;
        let env = sv::parse_env(name);
        if sv::env_flag_on(env.get(WORK_KEY)) && may_read(&headers, &env) {
            rows.push((e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), row(&state, name, &env, signals.as_ref())));
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    let n_landing: u64 = rows.iter().map(|r| r.1["landing"].as_u64().unwrap_or(0)).sum();
    Json(json!({"work": rows.into_iter().map(|r| r.1).collect::<Vec<_>>(), "measured": true, "n_considered": n,
        "n_landing": n_landing})).into_response()
}

async fn read(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let env = sv::parse_env(&name);
    if !sv::env_flag_on(env.get(WORK_KEY)) || !may_read(&headers, &env) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let tail: usize = q.get("tail").and_then(|t| t.parse().ok()).unwrap_or(4000).min(200_000);
    // `tail=0` asks for the state alone (a page waiting for its start does, over
    // and over), so the conversation is not rendered to be thrown away.
    let text = if tail == 0 { String::new() } else { sv::plain_transcript(&name).await };
    let skip = text.chars().count().saturating_sub(tail);
    let signals = sv::boundary_signals(&state, Some(&name)).await;
    let mut v = row(&state, &name, &env, signals.as_ref());
    v["conversation"] = json!(text.chars().skip(skip).collect::<String>());
    v["truncated"] = json!(skip > 0);
    Json(v).into_response()
}

async fn send(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let text = body["text"].as_str().unwrap_or("").trim();
    if text.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "text is required");
    }
    // The ordinary send, with the caller's own headers: its gates decide.
    sv::send_post(&state, &name, &headers, &json!({"text": text, "record_history": true})).await
}

/// Make it an ordinary worker. Its conversation is kept: isolation is cleared
/// through the worker's own config route, which records the live conversation.
/// A title as typed, held to one line an env file can carry.
pub(crate) fn typed_title(raw: &str) -> String {
    raw.chars().map(|c| if c.is_control() || matches!(c, '"' | '`' | '$' | '\\') { ' ' } else { c }).collect::<String>()
        .split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect::<String>().trim_end().to_string()
}

async fn rename(headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "renaming a Work terminal is the owner's call");
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let title = typed_title(body["title"].as_str().unwrap_or(""));
    if title.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "a title needs at least one letter");
    }
    if !sv::set_work_title(&name, &title) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the title could not be saved");
    }
    tracing::info!(session = %name, measured = true, n_considered = 1, verdict = "work_renamed", "the owner renamed a Work terminal");
    Json(json!({"ok": true, "name": name, "title": title})).into_response()
}

async fn promote(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "promoting a Work terminal is the owner's call");
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    // A promoted shell keeps the live terminal, including its current directory and jobs.
    let shell = super::worker_exec::is_shell(&name);
    if !shell {
        let cleared = sv::config_patch(&state, &name, &json!({"isolated": false})).await;
        if !cleared.status().is_success() {
            return cleared;
        }
    }
    if let Err(e) = sv::work_to_worker(&name) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    let applied = if shell { "kept" } else { sv::apply_promotion(&state, &name).await };
    tracing::info!(session = %name, applied, measured = true, n_considered = 1, verdict = "work_promoted",
        "a Work terminal became a worker");
    Json(json!({"ok": true, "name": name, "applied": applied, "message": match applied {
        "after_turn" => format!("{name} is a worker now. It is mid-turn, so it joins the others when you restart it."),
        "failed" => format!("{name} is a worker now, but it did not start. Start it from Workers."),
        _ => format!("{name} is a worker now."),
    }})).into_response()
}

async fn export(State(state): State<AppState>, headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if headers.contains_key("x-amux-session") {
        return refuse(StatusCode::FORBIDDEN, "exporting a Work terminal is the owner's call");
    }
    if !is_work(&name) {
        return refuse(StatusCode::NOT_FOUND, format!("{name} is not a Work terminal"));
    }
    let text = sv::plain_transcript(&name).await;
    if text.trim().is_empty() {
        return refuse(StatusCode::CONFLICT, "there is no conversation to export yet");
    }
    let title = sv::parse_env(&name).get(TITLE_KEY).unwrap_or("Terminal").to_string();
    let dir = scratch_dir(&name);
    let path = dir.join(format!("{name}-context.md"));
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, format!("# {title}\n\n{text}\n"))) {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("could not write {}: {e}", path.display()));
    }
    let shown = path.to_string_lossy().into_owned();
    let to = body["worker"].as_str().unwrap_or("").trim();
    if !to.is_empty() {
        if let Err(e) = super::conversations::owner_send_direct(&state, to, &export_message(&title, &shown, body["note"].as_str().unwrap_or(""))).await {
            return refuse(StatusCode::BAD_GATEWAY, format!("saved to {shown}, but {to} did not get it: {e}"));
        }
    }
    tracing::info!(session = %name, to, bytes = text.len(), measured = true, n_considered = 1, verdict = "work_exported",
        "a Work terminal's conversation was exported");
    Json(json!({"ok": true, "path": shown, "sent_to": to})).into_response()
}

fn export_message(title: &str, path: &str, note: &str) -> String {
    let note = note.trim();
    let ask = if note.is_empty() { "Take it from here." } else { note };
    format!("{ask}\n\nI started this in a terminal (\"{title}\"). The whole conversation is in @{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_work_terminal_is_a_raw_isolated_cli_with_nothing_tied_to_it() {
        let b = create_body("fix-nav", "Fix nav", "fix the nav", true, "/h/work/fix-nav", &Engine::default());
        assert_eq!(b["isolated"], true, "no harness, no coordination");
        assert_eq!(b["tags"], json!([]), "no groups");
        assert_eq!(b["retire_when_done"], true, "it ends by itself");
        assert_eq!(b["prompt"], "fix the nav", "what was typed, unchanged");
        assert!(b.get("desc").is_none(), "no description");
    }

    #[tokio::test]
    async fn a_start_in_a_missing_folder_is_refused_and_makes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let r = start(State(st), HeaderMap::new(), Json(json!({"text": "tidy up", "dir": "/no/such/folder/here"}))).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let n = std::fs::read_dir(home.path().join("sessions")).unwrap().count();
        assert_eq!(n, 0, "no terminal was made");
    }

    #[test]
    fn an_idle_limit_is_asked_for_or_comes_from_who_started_it() {
        let none = Value::Null;
        assert_eq!(idle_limit(&none, true, false), Ok(Some(WORKER_STARTED_IDLE_MINUTES)), "a worker's scratch terminal always ends");
        assert_eq!(idle_limit(&none, true, true), Ok(None), "a limit set for everyone already covers it");
        assert_eq!(idle_limit(&none, false, false), Ok(None), "the owner's stays up (2026-12-24)");
        assert_eq!(idle_limit(&json!(10), false, false), Ok(Some(10.0)));
        assert_eq!(idle_limit(&json!(0), true, false), Ok(Some(0.0)), "a worker may ask for one that stays");
        for bad in [json!(-1), json!(0.2), json!(99_999), json!("soon")] {
            assert!(idle_limit(&bad, true, false).is_err(), "{bad}");
        }
    }

    /// The 2026-12-25 case end to end: started by a worker with no limit named,
    /// it carries one in its own env, and promoting it drops that limit.
    #[tokio::test]
    async fn a_terminal_a_worker_starts_carries_an_expiry_and_the_owners_does_not() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/maker.env"), "CC_DIR=\"/tmp\"\n").unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let mut lane = HeaderMap::new();
        lane.insert("x-amux-session", "maker".parse().unwrap());
        let go = |h: HeaderMap, b: Value| start(State(st.clone()), h, Json(b));

        let v = body_of(go(lane.clone(), json!({"text": "say pineapple"})).await).await;
        let name = v["name"].as_str().unwrap().to_string();
        assert_eq!(v["expire_minutes"], WORKER_STARTED_IDLE_MINUTES, "{v}");
        assert_eq!(sv::parse_env(&name).get(IDLE_MINUTES_KEY), Some("30"));
        let v = body_of(go(HeaderMap::new(), json!({"text": "say pineapple"})).await).await;
        assert_eq!(v["expire_minutes"], 0.0);
        assert_eq!(sv::parse_env(v["name"].as_str().unwrap()).get(IDLE_MINUTES_KEY), None);
        assert_eq!(go(lane, json!({"text": "x", "expire_minutes": -5})).await.status(), StatusCode::BAD_REQUEST);

        assert_eq!(promote(State(st.clone()), HeaderMap::new(), Path(name.clone())).await.status(), StatusCode::OK);
        assert_eq!(sv::parse_env(&name).get(IDLE_MINUTES_KEY), None, "a worker does not keep a terminal's limit");
    }

    #[test]
    fn a_title_is_safe_in_an_env_file_and_a_blank_terminal_has_one() {
        assert_eq!(title_of("  "), "Terminal");
        assert_eq!(title_of("say \"hi\" to $USER"), "Say hi USER", "no quote or $ reaches the env file");
    }

    #[tokio::test]
    async fn a_start_repeated_after_a_lost_answer_makes_one_terminal() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let go = |id: &str| start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "tidy up", "request_id": id})));
        assert_eq!(go("r-1").await.status(), StatusCode::CREATED);
        assert_eq!(go("r-1").await.status(), StatusCode::OK, "the same request answers with the same terminal");
        assert_eq!(go("r-2").await.status(), StatusCode::CREATED, "the same words sent again are a new one");
        let n = std::fs::read_dir(home.path().join("sessions")).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "env")).count();
        assert_eq!(n, 2);
    }

    #[test]
    fn a_name_from_the_model_is_kept_whole_or_not_taken() {
        assert_eq!(name_from_model("\"Stale worktree cleanup.\"\n").as_deref(), Some("Stale worktree cleanup"));
        assert_eq!(name_from_model("CI/CD speed for amux").as_deref(), Some("CI/CD speed for amux"), "a slash is part of the name");
        assert_eq!(name_from_model("Agent audit: user management and RL capture").as_deref(), Some("Agent audit: user management and RL capture"));
        assert_eq!(name_from_model("Open source Rust alternatives to each SaaS tool"), None, "too long is refused, never cut");
        assert_eq!(name_from_model("Sure, I will look now"), None, "an answer is not a name");
        assert_eq!(name_from_model("I can't do that"), None);
        assert_eq!(name_from_model("I/O error in backups").as_deref(), Some("I/O error in backups"));
        assert_eq!(name_from_model("Fix $HOME `path`").as_deref(), Some("Fix HOME path"), "safe in an env file");
        assert_eq!(name_from_model(" \n"), None);
        assert_eq!(name_from_model("\"...\""), None);
    }

    #[test]
    fn an_id_says_what_the_task_is_about_and_not_the_asking() {
        let id = |t: &str| slug_of(&title_of(t));
        assert_eq!(id("I want you to audit every asynchronous action across amux"), "audit-asynchronous-action");
        assert_eq!(id("Make sure outbound logs who clicked approve"), "outbound-logs-clicked");
        assert_eq!(id("We're doing an amux ux cleanup for tabs"), "amux-ux-cleanup");
        assert_eq!(id("look at https://github.com/mixpeek/amux and fix the readme"), "look-fix-readme", "a link names nothing");
        assert!(!id("password: Hunter2Winter! for netsuite").contains("hunter2"), "a secret never reaches a folder name");
        assert_eq!(slug_of(&"x".repeat(39).chars().chain(" yy zz".chars()).collect::<String>()), "x".repeat(39), "a cut id does not end in a dash");
        assert_eq!(slug_of("Worktree cleanup"), "worktree-cleanup");
        assert_eq!(slug_of("日本語"), "terminal");
        assert_eq!(title_of("Can u go thru all the wt- folders in /Dev"), "Wt folders Dev", "with no model, its telling words");
        assert_eq!(slug_of(&title_of("Can u go thru all the wt- folders")), "wt-folders");
        assert_eq!(title_of("do it"), "Do it");
    }

    #[test]
    fn a_terminal_with_a_land_in_flight_reads_landing_until_it_ends() {
        let home = tempfile::tempdir().unwrap();
        let d = home.path().join("locks").join("detached");
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(landing_count(home.path(), "fix-it-ab12"), 0, "no detached dir entries: nothing landing");
        let me = std::process::id();
        std::fs::write(d.join(me.to_string()), "fix-it-ab12\n/tmp/log\n/tmp/tree\n").unwrap();
        std::fs::write(d.join(format!("{me}.requeue")), "fix-it-ab12\n").unwrap();
        std::fs::write(d.join("2147483000"), "fix-it-ab12\n").unwrap(); // a land whose process is gone
        std::fs::write(d.join("1"), "someone-else\n").unwrap();
        assert_eq!(landing_count(home.path(), "fix-it-ab12"), 1, "only the live land of this terminal counts");
        assert_eq!(with_landing("finished", 1), "landing", "a retired terminal with a land in flight is not finished");
        assert_eq!(with_landing("ready", 1), "landing");
        assert_eq!(with_landing("working", 1), "working", "a terminal still working says so");
        assert_eq!(with_landing("finished", 0), "finished", "finished once nothing is on its way");
        std::fs::remove_file(d.join(me.to_string())).unwrap();
        assert_eq!(landing_count(home.path(), "fix-it-ab12"), 0, "the land ended: nothing landing");
    }

    #[test]
    fn a_land_says_which_step_it_is_on_and_its_place_in_line() {
        let home = tempfile::tempdir().unwrap();
        let (h, me) = (home.path(), std::process::id());
        let (lock, q) = (h.join("locks/land-ab12"), h.join("locks/land-ab12.q"));
        for d in [&lock, &q, &h.join("land-pending")] { std::fs::create_dir_all(d).unwrap(); }
        assert_eq!(landing_step(h, "fix-it"), json!({"step": "checking"}), "no ticket yet: its checks are running");
        let mine = format!("001798000003-{me}");
        let ahead = format!("001798000001-{me}");
        std::fs::write(h.join("land-pending/ab12-001798000003-fix-it"),
            format!("/tree\n\n{}\n{mine}\norigin\nmain\n1798000003\nfix-it\nsha\n", q.display())).unwrap();
        std::fs::write(q.join(&mine), "fix-it\n").unwrap();
        std::fs::write(q.join(&ahead), "other\n").unwrap();
        std::fs::write(q.join("001798000002-2147483000"), "gone\n").unwrap(); // its process is gone
        std::fs::write(q.join(format!("001798000004-{me}")), "later\n").unwrap();
        assert_eq!(landing_step(h, "fix-it"), json!({"step": "in_line", "place": 2}), "one live ticket is ahead");
        assert_eq!(landing_step(h, "other"), json!({"step": "checking"}), "another lane's record is not its own");
        std::fs::write(q.join(format!(".inbatch-{ahead}")), format!("holder\n{me}\n")).unwrap();
        assert_eq!(landing_step(h, "fix-it"), json!({"step": "in_line", "place": 1}), "one being merged is no longer ahead in line");
        std::fs::write(q.join(format!(".inbatch-{mine}")), "holder\n2147483000\n").unwrap();
        assert_eq!(landing_step(h, "fix-it")["step"], "in_line", "a batch whose holder died carries nothing");
        std::fs::write(q.join(format!(".inbatch-{mine}")), format!("holder\n{me}\n")).unwrap();
        assert_eq!(landing_step(h, "fix-it"), json!({"step": "merging"}), "carried in the holder's batch");
        std::fs::remove_file(q.join(format!(".inbatch-{mine}"))).unwrap();
        std::fs::remove_file(q.join(&mine)).unwrap();
        std::fs::write(lock.join("tname"), format!("{mine}\n")).unwrap();
        assert_eq!(landing_step(h, "fix-it"), json!({"step": "merging"}), "it holds the lease");
    }

    #[test]
    fn a_raw_terminals_state_is_read_from_its_own_events() {
        assert_eq!(state_of("SessionStart"), "ready");
        assert_eq!(state_of("UserPromptSubmit"), "working");
        assert_eq!(state_of("PostToolUse"), "working", "between tools it is still working");
        assert_eq!(state_of("PermissionRequest"), "waiting");
        assert_eq!(state_of("Stop"), "ready");
    }

    #[test]
    fn a_turn_ended_at_its_stop_not_at_the_exit_after_it() {
        let ev = |e: &str, t: f64| json!({"event": e, "event_ts": t});
        assert_eq!(turn_ended_at(&[ev("SessionEnd", 900.0), ev("Stop", 300.0), ev("UserPromptSubmit", 100.0), ev("Stop", 50.0)]), Some(300.0));
        assert_eq!(turn_ended_at(&[ev("SessionEnd", 900.0), ev("PostToolUse", 300.0)]), Some(900.0), "killed mid-turn: when it exited");
        assert_eq!(turn_ended_at(&[ev("PreToolUse", 300.0)]), None);
    }

    #[test]
    fn the_first_message_names_a_blank_terminal_and_only_that() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("b.env"), "CC_WORK=\"1\"\nCC_WORK_TITLE=\"Terminal\"\n").unwrap();
        title_if_blank("b", "convert the video");
        assert_eq!(sv::parse_env("b").get(TITLE_KEY), Some("Convert video"));
        title_if_blank("b", "now something else");
        assert_eq!(sv::parse_env("b").get(TITLE_KEY), Some("Convert video"));
    }

    #[test]
    fn the_picked_engine_reaches_the_create_and_none_means_the_default() {
        let b = create_body("x", "X", "", false, "/h/work/x", &Engine::default());
        assert!(b.get("provider").is_none() && b.get("model").is_none());
        let e = Engine::from_body(&json!({"provider": " Codex ", "model": " gpt-6.3-astra "}));
        let b = create_body("x", "X", "", false, "/h/work/x", &e);
        assert_eq!((b["provider"].as_str(), b["model"].as_str()), (Some("codex"), Some("gpt-6.3-astra")));
    }

    #[tokio::test]
    async fn a_terminal_starts_in_the_folder_picked_and_a_bad_one_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path().to_string_lossy().into_owned();
        let st = super::super::standing_approvals::tests::test_state();
        let r = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "rename the photos", "dir": dir}))).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(sv::parse_env(v["name"].as_str().unwrap()).get("CC_DIR"), Some(dir.as_str()));
        let envs = || std::fs::read_dir(home.path().join("sessions")).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "env")).count();
        let before = envs();
        for bad in ["not/absolute", "/no/such/folder/here", "~/.ssh"] {
            let r = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "sort the notes", "dir": bad}))).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(envs(), before, "a refused start makes nothing");
        assert_eq!(picked_dir(&json!({"dir": "  "})), Ok(None));
    }

    #[test]
    fn an_export_leads_with_the_owners_note_and_names_the_file() {
        let m = export_message("Fix nav", "/h/x.md", "Land this");
        assert!(m.starts_with("Land this\n"), "{m}");
        assert!(m.contains("@/h/x.md"), "{m}");
        assert!(export_message("Fix nav", "/h/x.md", " ").starts_with("Take it from here."));
    }

    #[tokio::test]
    async fn starting_work_writes_an_isolated_flagged_worker_and_promoting_clears_it() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let r = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "rename the photos"}))).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        let name = v["name"].as_str().unwrap().to_string();
        assert!(is_work(&name) && sv::session_is_isolated(&name));
        assert_eq!(sv::parse_env(&name).get(TITLE_KEY), Some("Rename photos"));
        let code = name.strip_prefix("rename-photos-").expect("the id is the words and a code");
        assert!(code.len() == 4 && code.starts_with(|c: char| c.is_ascii_lowercase()), "{name}");
        assert!(sv::parse_env(&name).get_or("CC_DIR", "").ends_with(&name), "the folder is the id");
        let again = start(State(st.clone()), HeaderMap::new(), Json(json!({"text": "rename the photos"}))).await;
        let again: Value = serde_json::from_slice(&axum::body::to_bytes(again.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_ne!(again["name"], v["name"], "the same words never share an id or a folder");
        assert_eq!(sv::parse_env(&name).get("CC_TAGS"), None);

        let mut peer = HeaderMap::new();
        peer.insert("x-amux-session", "someone".parse().unwrap());
        let body = |r: Response| async { serde_json::from_slice::<Value>(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap() };
        let mine = body(list(State(st.clone()), HeaderMap::new()).await).await;
        assert!(mine["work"].as_array().unwrap().iter().any(|w| w["name"] == name.as_str()), "{mine}");
        assert_eq!(mine["measured"], true);
        let theirs = body(list(State(st.clone()), peer.clone()).await).await;
        assert_eq!(theirs["work"], json!([]), "a worker does not see terminals it did not start");
        assert_eq!(read(State(st.clone()), peer.clone(), Path(name.clone()), Query(Default::default())).await.status(), StatusCode::NOT_FOUND);
        let r = rename(peer.clone(), Path(name.clone()), Json(json!({"title": "Mine"}))).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert_eq!(rename(HeaderMap::new(), Path(name.clone()), Json(json!({"title": " \n"}))).await.status(), StatusCode::BAD_REQUEST);
        let r = body(rename(HeaderMap::new(), Path(name.clone()), Json(json!({"title": " Trip \"photos\"\n2026 $(x) "}))).await).await;
        assert_eq!(r["title"], "Trip photos 2026 (x)");
        assert_eq!(sv::parse_env(&name).get(TITLE_KEY), Some("Trip photos 2026 (x)"), "saved, and safe in an env file");
        assert_eq!(rename(HeaderMap::new(), Path("nobody".into()), Json(json!({"title": "x"}))).await.status(), StatusCode::NOT_FOUND);
        sv::set_work_title(&name, "Rename photos");
        let r = promote(State(st.clone()), peer, Path(name.clone())).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(is_work(&name));

        let r = promote(State(st), HeaderMap::new(), Path(name.clone())).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!is_work(&name) && !sv::session_is_isolated(&name));
        let env = sv::parse_env(&name);
        assert_eq!(env.get(crate::runtime_jobs::board_drive::RETIRE_WHEN_DONE_KEY), None, "a worker is not shut down on idle");
        assert_eq!(env.get("CC_DESC"), Some("Rename photos"), "routing can tell what it is for");
    }

    async fn body_of(r: Response) -> Value {
        serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap()
    }

    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let o = std::process::Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"])
            .args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// Tracking is a link: the worker gets no message, the job gets nothing of
    /// the worker's, and the job works in its own copy of the worker's repo.
    #[tokio::test]
    async fn a_job_is_tracked_under_a_worker_that_is_told_nothing() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        std::fs::write(sessions.join("backend.env"), format!("CC_DIR=\"{}\"\nCC_TAGS=\"mvs\"\n", repo.display())).unwrap();
        std::fs::write(sessions.join("old.env"), "CC_ARCHIVED=\"1\"\n").unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let go = |b: Value| start(State(st.clone()), HeaderMap::new(), Json(b));

        assert_eq!(go(json!({"text": "x", "worker": "nobody"})).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(go(json!({"text": "x", "worker": "old"})).await.status(), StatusCode::CONFLICT);
        assert_eq!(go(json!({"text": "x", "checkout": "copy"})).await.status(), StatusCode::BAD_REQUEST);
        let folder = tempfile::tempdir().unwrap();
        let picked = folder.path().to_string_lossy().into_owned();
        assert_eq!(go(json!({"text": "x", "worker": "backend", "checkout": "copy", "dir": picked})).await.status(), StatusCode::BAD_REQUEST, "a folder or a copy, not both");

        let made = body_of(go(json!({"text": "fix the queue", "worker": "backend", "checkout": "copy"})).await).await;
        let job = made["name"].as_str().unwrap().to_string();
        let env = sv::parse_env(&job);
        assert_eq!(env.get(FOR_KEY), Some("backend"));
        assert_eq!(env.get("CC_WORKTREE"), Some("1"), "its own checkout, never the worker's");
        assert_eq!(std::fs::canonicalize(env.get("CC_DIR").unwrap()).unwrap(), std::fs::canonicalize(&repo).unwrap());
        assert_eq!(env.get("CC_TAGS"), None, "none of the worker's groups");
        assert!(sv::session_is_isolated(&job));
        let told: i64 = st.store.read().unwrap().query_row(
            "SELECT (SELECT COUNT(*) FROM cmd_history WHERE session='backend') + (SELECT COUNT(*) FROM steering_queue WHERE session='backend')",
            [], |r| r.get(0)).unwrap();
        assert_eq!(told, 0, "the worker's conversation is left alone");
        std::fs::create_dir_all(repo.join(".worktrees/tidy-logs")).unwrap();
        let other = body_of(go(json!({"text": "tidy logs", "worker": "backend", "checkout": "copy"})).await).await;
        assert_ne!(other["name"], "tidy-logs", "a checkout already there is someone else's");
        assert_eq!(track(HeaderMap::new(), Path(other["name"].as_str().unwrap().into()), Json(json!({"worker": ""}))).await.status(), StatusCode::OK);
        let mut lane = HeaderMap::new();
        lane.insert("x-amux-session", "someone".parse().unwrap());
        assert_eq!(start(State(st.clone()), lane, Json(json!({"text": "x", "worker": "backend"}))).await.status(), StatusCode::FORBIDDEN, "never under a peer");

        let list = |w: &str| jobs(State(st.clone()), HeaderMap::new(), Path(w.to_string()));
        let v = body_of(list("backend").await).await;
        assert_eq!(v["total"], 1);
        assert_eq!(v["jobs"][0]["title"], made["title"]);
        assert_eq!(v["jobs"][0]["checkout"], "copy");

        let mut peer = HeaderMap::new();
        peer.insert("x-amux-session", "backend".parse().unwrap());
        assert_eq!(jobs(State(st.clone()), peer.clone(), Path("backend".to_string())).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(track(peer, Path(job.clone()), Json(json!({"worker": ""}))).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(track(HeaderMap::new(), Path(job.clone()), Json(json!({"worker": ""}))).await.status(), StatusCode::OK);
        assert_eq!(body_of(list("backend").await).await["total"], 0, "untracked");
        let there = body_of(go(json!({"text": "sort the photos", "worker": "backend", "dir": picked})).await).await;
        assert_eq!(sv::parse_env(there["name"].as_str().unwrap()).get("CC_DIR"), Some(picked.as_str()));
        assert_eq!(body_of(list("backend").await).await["jobs"][0]["checkout"], "folder", "not called a scratch folder");
        assert_eq!(track(HeaderMap::new(), Path("backend".into()), Json(json!({"worker": ""}))).await.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_jobs_commits_say_which_are_on_main() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        run_git(repo, &["init", "-q"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        run_git(repo, &["worktree", "add", "-q", "--detach", ".worktrees/job"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "landed one\n\nAmux-Session: job"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "a peer's\n\nAmux-Session: job-2"]);
        run_git(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let wt = repo.join(".worktrees/job");
        run_git(&wt, &["commit", "-q", "--allow-empty", "-m", "landed one\n\nAmux-Session: job"]);
        run_git(&wt, &["commit", "-q", "--allow-empty", "-m", "still here"]);
        let mut job = Job { name: "job".into(), title: String::new(), dir: repo.to_string_lossy().into(), copy: true,
            archived: false, messages: 0, first_ms: Some(1), last_ms: None };
        let got: Vec<(String, bool)> = job_commits(&job).await.unwrap().iter()
            .map(|c| (c["subject"].as_str().unwrap().to_string(), c["on_main"].as_bool().unwrap())).collect();
        assert_eq!(got, [("landed one".to_string(), true), ("still here".to_string(), false)]);
        job.dir = tmp.path().join("gone").to_string_lossy().into();
        assert!(job_commits(&job).await.is_none(), "an unreadable repo is not zero commits");
    }

    #[tokio::test]
    async fn shutting_down_keeps_it_wakeable_and_an_empty_one_exports_nothing() {
        let home = tempfile::tempdir().unwrap();
        let _g = super::super::settings::test_env::set_home(home.path());
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let wd = home.path().join("work/zz-w");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::write(sessions.join("zz-w.env"), format!(
            "CC_DIR=\"{}\"\nCC_ISOLATED=\"1\"\nCC_WORK=\"1\"\nCC_WORK_TITLE=\"Fix nav\"\n",
            wd.display())).unwrap();
        let st = super::super::standing_approvals::tests::test_state();
        let (ok, why) = sv::archive_session(&st, "zz-w").await;
        assert!(ok, "{why}");
        assert_eq!(sv::parse_env("zz-w").get("CC_ARCHIVED"), Some("1"));
        assert!(is_work("zz-w"), "still a Work terminal, so the next send wakes it");
        let r = export(State(st), HeaderMap::new(), Path("zz-w".into()), Json(json!({}))).await;
        assert_eq!(r.status(), StatusCode::CONFLICT, "nothing was said, so there is nothing to export");
    }
}
