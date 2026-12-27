//! A piece of work as stages, and where it stands (docs/design/pipeline-placement.md, VISION.md A25).
//!
//! Any work is a pipeline: a release, a month-end close, a contract signed. Its worker sets the stages
//! out first, any number of them, each with a way to tell that it is done ([`Check`]). What happens after
//! that arrives as [`Event`]s, and [`fold`] works out where the work stands from the plan and the events
//! alone. Nothing else decides a stage: status, the board and the page all read this one answer.
//!
//! The rules it holds, each with a test below:
//!
//! - **A worker cannot pass its own gate.** [`Check::may_pass`] says whose word closes a stage. A worker's
//!   closes only a stage marked as a judgment.
//! - **An approval is for one version.** When what was approved is made again, the approval opens again, and
//!   so does everything after it.
//! - **A repeat changes nothing** and an older try never overwrites a newer one.
//! - **`Unmeasured` is neither a pass nor a failure:** the stage is waiting to be tried again.
//! - **A plan grows as the worker learns, and never loses a stage that is required or already passed.**

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What a stage means to amux, whatever it is called. The name is free; this is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Make,
    Check,
    Review,
    Approve,
    Send,
    Wait,
    Build,
    Land,
    Deploy,
    Rollout,
    Watch,
    Result,
    #[default]
    Custom,
}

impl Role {
    /// The board column a card sits in while its work is at a stage of this role.
    pub fn column(self) -> &'static str {
        match self {
            Role::Check | Role::Review | Role::Approve => "review",
            Role::Deploy | Role::Rollout | Role::Watch | Role::Result => "done",
            _ => "doing",
        }
    }
}

/// How a stage is told to be done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Check {
    /// The part that does the stage says so: the land gate, a job's machine, the builder.
    Runner,
    /// A command that exits 0. amux runs it; the worker does not.
    Command { run: String },
    /// Something happens: an event of this type whose fields match.
    Event {
        event: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        fields: BTreeMap<String, String>,
    },
    /// A named person says yes. With `of`, their yes is for the version that stage made.
    Approve {
        who: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<String>,
    },
    /// A file is there, and holds this text when one is given.
    File {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has: Option<String>,
    },
    /// This many seconds pass from when the stage began.
    Time { secs: i64 },
    /// An Analytics flag is shown to this share of people, and what they do on it holds for `hold_s`. More than
    /// `errors_max` points more of them meeting a page error than on the old version puts it back.
    Rollout {
        project: String,
        flag: String,
        percent: u8,
        hold_s: i64,
        /// Fewer than this says too little to pass by itself.
        #[serde(default = "enough")]
        people: u32,
        #[serde(default = "points")]
        errors_max: u8,
    },
    /// The worker judges it. Shown as a judgment wherever it is read.
    Judge,
}

fn enough() -> u32 {
    20
}
fn points() -> u8 {
    2
}

/// Who an event comes from. The server fills this in from who called; an event's own text cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Worker,
    Person,
    /// The part of amux that did or checked the stage.
    Amux,
}

impl Check {
    /// Whether this source's word closes a stage checked this way.
    pub fn may_pass(&self, by: Source) -> bool {
        match self {
            Check::Judge => matches!(by, Source::Worker | Source::Person),
            Check::Approve { .. } => by == Source::Person,
            _ => by == Source::Amux,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage {
    /// Short and stable: `staging`, `boss_approves`.
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub role: Role,
    pub check: Check,
    /// The stages it waits for. Absent: the one before it. Empty: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<Vec<String>>,
    /// The owner or the repository says this stage must be there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    /// How long it usually takes, in seconds. Past it by half, it is late.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_s: Option<i64>,
    /// Where its command runs: a place, a provider or `auto`, through Amux Box. Absent or `local`: on this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// What it starts from there, and how big a machine: names from `amux box image ls`, and `s` to `2xl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub title: String,
    pub stages: Vec<Stage>,
}

/// More than this is a log, not a plan a person can read.
pub const MAX_STAGES: usize = 60;

fn good_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 48 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

impl Plan {
    pub fn index(&self, id: &str) -> Option<usize> {
        self.stages.iter().position(|s| s.id == id)
    }

    /// The stages a stage waits for: the ones it names, else the one before it.
    pub fn needs(&self, i: usize) -> Vec<usize> {
        match &self.stages[i].needs {
            Some(ids) => ids.iter().filter_map(|n| self.index(n)).collect(),
            None => i.checked_sub(1).into_iter().collect(),
        }
    }

    /// Every stage that waits for this one, near or far.
    pub fn after(&self, i: usize) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        // A stage only needs earlier ones (`problems`), so one pass in order finds them all.
        for j in i + 1..self.stages.len() {
            if self.needs(j).iter().any(|n| *n == i || out.contains(n)) {
                out.insert(j);
            }
        }
        out
    }

    /// Why this is not a plan, in words for whoever wrote it. Empty when it is one.
    pub fn problems(&self) -> Vec<String> {
        let mut out = vec![];
        if self.title.trim().is_empty() {
            out.push("the plan has no title".into());
        }
        if self.stages.is_empty() {
            out.push("the plan has no stages".into());
        }
        if self.stages.len() > MAX_STAGES {
            out.push(format!("{} stages is more than {MAX_STAGES}", self.stages.len()));
        }
        let mut seen = BTreeSet::new();
        for (i, s) in self.stages.iter().enumerate() {
            if !good_id(&s.id) {
                out.push(format!("stage {}: the id {:?} may hold small letters, digits, _ and - only", i + 1, s.id));
            }
            if !seen.insert(s.id.as_str()) {
                out.push(format!("two stages are called {}", s.id));
            }
            if s.name.trim().is_empty() || s.name.chars().count() > 80 {
                out.push(format!("stage {}: its name is empty or over 80 characters", s.id));
            }
            for n in s.needs.iter().flatten() {
                if !self.index(n).is_some_and(|j| j < i) {
                    out.push(format!("stage {} needs {n}, which is not a stage before it", s.id));
                }
            }
            // Its worker could pass it on its own word, which is no gate.
            if s.required && s.check == Check::Judge {
                out.push(format!("stage {}: a required stage needs evidence or a person, not a judgment", s.id));
            }
            match &s.check {
                Check::Command { run } if run.trim().is_empty() => out.push(format!("stage {}: its command is empty", s.id)),
                Check::Event { event, .. } if event.trim().is_empty() => out.push(format!("stage {}: it names no event", s.id)),
                Check::File { path, .. } if path.trim().is_empty() => out.push(format!("stage {}: it names no file", s.id)),
                Check::Rollout { project, flag, percent, hold_s, .. } if project.is_empty() || flag.is_empty() || !(1..=100).contains(percent) || *hold_s <= 0 => {
                    out.push(format!("stage {}: a rollout names a project and a flag, 1 to 100 percent, and how long to hold", s.id));
                }
                Check::Time { secs } if *secs <= 0 => out.push(format!("stage {}: its time is not above zero", s.id)),
                Check::Approve { who, of } => {
                    if who.trim().is_empty() {
                        out.push(format!("stage {}: it does not say who approves", s.id));
                    }
                    if let Some(o) = of.as_ref().filter(|o| !self.index(o).is_some_and(|j| j < i)) {
                        out.push(format!("stage {} approves {o}, which is not a stage before it", s.id));
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// The plan with every required stage in it: one that is missing goes back where it stood among the
    /// others. Returns the names of what was put back, so the worker is told.
    pub fn with_required(mut self, required: &[Stage]) -> (Plan, Vec<String>) {
        let mut added = vec![];
        let mut at = 0;
        for r in required {
            match self.index(&r.id) {
                Some(i) => {
                    // Its check is the owner's: a worker may not swap it for an easier one.
                    self.stages[i].check = r.check.clone();
                    self.stages[i].role = r.role;
                    self.stages[i].required = true;
                    at = i + 1;
                }
                None => {
                    self.stages.insert(at.min(self.stages.len()), Stage { required: true, needs: None, ..r.clone() });
                    added.push(r.name.clone());
                    at += 1;
                }
            }
        }
        (self, added)
    }

    /// Whether `next` may replace this plan now. A stage that passed or is required stays, with its check.
    pub fn may_become(&self, next: &Plan, now: &Standing) -> Result<(), String> {
        for (s, st) in self.stages.iter().zip(&now.stages) {
            let passed = st.state == State::Passed;
            if !passed && !s.required {
                continue;
            }
            let why = if passed { "has already passed" } else { "is required" };
            match next.index(&s.id) {
                None => return Err(format!("{} {why}, so it cannot be taken out", s.name)),
                Some(j) if next.stages[j].check != s.check => return Err(format!("{} {why}, so how it is checked cannot change", s.name)),
                _ => {}
            }
        }
        match next.problems() {
            p if p.is_empty() => Ok(()),
            p => Err(p.join("; ")),
        }
    }
}

/// What happened to a stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Waiting,
    Started,
    Progress,
    Passed,
    Failed,
    Unmeasured,
    Skipped,
    /// What this stage made has changed since it passed.
    Changed,
}

/// Why a stage waits. The first two may be helped by another machine; the rest may not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "for", rename_all = "snake_case")]
pub enum Wait {
    /// A place in a line, and who is in front.
    Line { line: String, #[serde(default)] place: u32 },
    Machine { place: String },
    Person { who: String },
    Worker { who: String },
    /// Something outside: a reply, a date, a connector.
    Outside { what: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// The same id twice is the same event.
    pub id: String,
    pub stage: String,
    pub kind: Kind,
    /// When it happened, by the clock of whoever saw it, in epoch seconds.
    pub at: i64,
    #[serde(default = "one")]
    pub attempt: u32,
    pub by: Source,
    /// The worker, person or part of amux.
    #[serde(default)]
    pub who: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<Wait>,
    /// In plain words: what failed, what was seen.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub say: String,
    /// The version of what the stage made, or of what was approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Nothing before it has finished yet.
    #[default]
    Todo,
    /// Its turn has come and nobody has said anything about it.
    Ready,
    Waiting,
    Running,
    Passed,
    Failed,
    Skipped,
}

impl State {
    pub fn over(self) -> bool {
        matches!(self, State::Passed | State::Skipped)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct StageNow {
    pub id: String,
    pub state: State,
    pub attempt: u32,
    /// When its turn came.
    pub ready_at: Option<i64>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    /// The last sign of life.
    pub seen_at: Option<i64>,
    pub wait: Option<Wait>,
    pub say: String,
    pub by: Option<Source>,
    pub who: String,
    pub version: Option<String>,
    pub place: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Standing {
    pub stages: Vec<StageNow>,
    /// The first stage that is not over: where a person would say the work is.
    pub at: Option<usize>,
    pub done: bool,
    /// Events that changed nothing, with why, so a lost word can be found.
    pub refused: Vec<(String, String)>,
}

/// Where the work stands. `began` is when the plan was made.
pub fn fold(plan: &Plan, began: i64, events: &[Event]) -> Standing {
    let mut out = Standing {
        stages: plan.stages.iter().map(|s| StageNow { id: s.id.clone(), attempt: 1, ..Default::default() }).collect(),
        ..Default::default()
    };
    let mut seen = BTreeSet::new();
    open_ready(plan, &mut out, began);
    for e in events {
        if !seen.insert(e.id.as_str()) {
            continue;
        }
        if let Err(why) = apply(plan, &mut out, e) {
            out.refused.push((e.id.clone(), why));
        }
        open_ready(plan, &mut out, e.at);
    }
    out.at = out.stages.iter().position(|s| !s.state.over());
    out.done = out.at.is_none() && !out.stages.is_empty();
    out
}

/// Whether an event would count, before it is written down.
pub fn accepts(plan: &Plan, now: &Standing, e: &Event) -> Result<(), String> {
    apply(plan, &mut now.clone(), e)
}

fn ready(plan: &Plan, now: &Standing, i: usize) -> bool {
    plan.needs(i).iter().all(|n| now.stages[*n].state.over())
}

fn open_ready(plan: &Plan, now: &mut Standing, at: i64) {
    for i in 0..plan.stages.len() {
        if now.stages[i].state == State::Todo && ready(plan, now, i) {
            // Its turn came when the last thing it needed was over.
            let when = plan.needs(i).iter().filter_map(|n| now.stages[*n].ended_at).max().unwrap_or(at);
            now.stages[i].state = State::Ready;
            now.stages[i].ready_at = Some(when);
        }
    }
}

/// Back to not done, keeping how many times it was tried.
fn reopen(s: &mut StageNow) {
    let again = matches!(s.state, State::Passed | State::Failed | State::Running);
    *s = StageNow { id: std::mem::take(&mut s.id), attempt: s.attempt + again as u32, ..Default::default() };
}

fn apply(plan: &Plan, now: &mut Standing, e: &Event) -> Result<(), String> {
    let i = plan.index(&e.stage).ok_or_else(|| format!("there is no stage {}", e.stage))?;
    let stage = &plan.stages[i];
    if e.attempt < now.stages[i].attempt {
        return Err(format!("it is about try {} of {}, which is on try {}", e.attempt, stage.name, now.stages[i].attempt));
    }
    let state = now.stages[i].state;
    if e.kind == Kind::Changed {
        if state != State::Passed {
            return Err(format!("{} has not passed, so there is nothing made to change", stage.name));
        }
        return remade(plan, now, i, e.version.clone());
    }
    if !ready(plan, now, i) {
        let first = plan.needs(i).into_iter().find(|n| !now.stages[*n].state.over()).map_or("", |n| plan.stages[n].name.as_str());
        return Err(format!("{} waits for {first}", stage.name));
    }
    match e.kind {
        // The numbers were too few to decide and it was handed to the worker: then its word counts, as a judgment.
        // A required one is handed to a person, and only theirs does.
        Kind::Passed if e.by == Source::Worker && !stage.required && matches!(stage.check, Check::Rollout { .. }) && matches!(now.stages[i].wait, Some(Wait::Worker { .. })) => {}
        Kind::Passed if e.by == Source::Person && now.stages[i].started_at.is_some() && matches!(stage.check, Check::Rollout { .. }) && now.stages[i].wait.is_some() => {}
        Kind::Passed | Kind::Skipped if !stage.check.may_pass(e.by) => {
            return Err(match (&stage.check, e.by) {
                (Check::Approve { who, .. }, _) => format!("{} is {who}'s to approve", stage.name),
                (_, Source::Worker) => format!("{} is checked by amux; a worker's word does not close it", stage.name),
                _ => format!("{} is closed by its own check", stage.name),
            });
        }
        Kind::Skipped if stage.required => return Err(format!("{} is required and cannot be skipped", stage.name)),
        Kind::Failed if matches!(stage.check, Check::Approve { .. }) && e.by != Source::Person => {
            return Err(format!("only a person can say no to {}", stage.name));
        }
        // A result is final for its try. A new version of it comes as the next try, or as `Changed`.
        Kind::Passed if state == State::Passed && e.attempt == now.stages[i].attempt => {
            if e.version.is_some() && e.version != now.stages[i].version {
                return remade(plan, now, i, e.version.clone());
            }
            return Err(format!("{} has already passed", stage.name));
        }
        _ if state.over() && e.attempt == now.stages[i].attempt => return Err(format!("{} is already over", stage.name)),
        _ if state == State::Failed && e.attempt == now.stages[i].attempt => {
            return Err(format!("try {} of {} failed; what comes next is try {}", e.attempt, stage.name, e.attempt + 1));
        }
        _ => {}
    }
    if let (Check::Approve { of: Some(of), .. }, Kind::Passed) = (&stage.check, e.kind) {
        let made = plan.index(of).and_then(|j| now.stages[j].version.clone());
        if made.is_some() && e.version != made {
            return Err(format!("the yes is for version {}, and {} is now {}", e.version.as_deref().unwrap_or("unknown"),
                plan.index(of).map_or(of.as_str(), |j| plan.stages[j].name.as_str()), made.unwrap_or_default()));
        }
    }
    let was_over = state.over();
    let s = &mut now.stages[i];
    if e.attempt > s.attempt {
        let ready_at = s.ready_at;
        reopen(s);
        s.attempt = e.attempt;
        s.ready_at = ready_at;
    }
    s.seen_at = Some(s.seen_at.map_or(e.at, |t| t.max(e.at)));
    s.by = Some(e.by);
    s.who = e.who.clone();
    if e.place.is_some() {
        s.place = e.place.clone();
    }
    if !e.say.is_empty() {
        s.say = e.say.clone();
    }
    match e.kind {
        Kind::Waiting => {
            s.state = State::Waiting;
            s.wait = e.wait.clone();
        }
        Kind::Started | Kind::Progress => {
            s.state = State::Running;
            s.wait = None;
            s.started_at.get_or_insert(e.at);
        }
        Kind::Unmeasured => {
            // No answer: it is tried again from its place, and the time it took is not its time.
            let (id, ready_at, attempt, say) = (s.id.clone(), s.ready_at, s.attempt + 1, s.say.clone());
            *s = StageNow { id, ready_at, attempt, say, state: State::Ready, seen_at: Some(e.at), ..Default::default() };
        }
        Kind::Passed | Kind::Skipped | Kind::Failed => {
            s.state = match e.kind { Kind::Passed => State::Passed, Kind::Skipped => State::Skipped, _ => State::Failed };
            s.ended_at = Some(e.at);
            s.wait = None;
            if e.version.is_some() {
                s.version = e.version.clone();
            }
        }
        Kind::Changed => unreachable!("handled above"),
    }
    // It ran again after it was over: what came after it stood on the earlier result.
    if was_over {
        for j in plan.after(i) {
            reopen(&mut now.stages[j]);
        }
    }
    Ok(())
}

/// What a passed stage made is now another version: the stage stands, and everything that approved, or was
/// built on, the earlier one opens again.
fn remade(plan: &Plan, now: &mut Standing, i: usize, version: Option<String>) -> Result<(), String> {
    if version.is_none() || version == now.stages[i].version {
        return Err(format!("{} is the version it already was", plan.stages[i].name));
    }
    now.stages[i].version = version;
    for j in plan.after(i) {
        reopen(&mut now.stages[j]);
    }
    Ok(())
}

/// What a person should be told about the stage the work is at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Moving,
    /// Someone is in front and the line moves.
    InLine,
    /// Its line takes in more than it lets out, or the wait is past the stage's target.
    SlowLine,
    WaitingOn,
    Late,
    Stalled,
    /// Its turn came and nothing was heard: amux's own fault to look into.
    NotReported,
    Failed,
    Done,
}

/// How a line is doing, from whoever keeps it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LineNow {
    /// Seconds since something last left it.
    pub idle_s: i64,
    /// The usual seconds between two leaving.
    pub gap_s: i64,
    /// Joined and left in the last half hour.
    pub joined: u32,
    pub left: u32,
}

/// Runners and boxes report this often while they work.
pub const BEAT_S: i64 = 30;
/// Longer than this with nothing said about a stage whose turn has come is amux not hearing.
pub const QUIET_S: i64 = 300;

/// How the work is doing where it stands. `line` is asked for the line a stage waits in.
pub fn health(plan: &Plan, now: &Standing, t: i64, line: &dyn Fn(&str) -> Option<LineNow>) -> Health {
    let Some(i) = now.at else { return Health::Done };
    let (stage, s) = (&plan.stages[i], &now.stages[i]);
    let since = |at: Option<i64>| at.map_or(0, |a| (t - a).max(0));
    let past = |secs: i64| stage.target_s.is_some_and(|g| secs * 2 > g * 3 && secs - g > 60);
    match s.state {
        State::Failed => Health::Failed,
        State::Running => {
            // Only a machine beats. A worker or a person at a stage is not gone because they are quiet.
            if s.by == Some(Source::Amux) && s.place.is_some() && since(s.seen_at) > 3 * BEAT_S {
                Health::Stalled
            } else if past(since(s.started_at)) {
                Health::Late
            } else {
                Health::Moving
            }
        }
        State::Waiting => match &s.wait {
            Some(Wait::Line { line: name, .. }) => match line(name) {
                Some(l) if l.joined > l.left || (l.gap_s > 0 && l.idle_s > 2 * l.gap_s) => Health::SlowLine,
                Some(_) if past(since(s.ready_at)) => Health::SlowLine,
                Some(_) => Health::InLine,
                None if past(since(s.ready_at)) => Health::SlowLine,
                None => Health::InLine,
            },
            Some(Wait::Machine { .. }) if past(since(s.ready_at)) => Health::SlowLine,
            Some(Wait::Machine { .. }) => Health::InLine,
            Some(_) => Health::WaitingOn,
            None => Health::NotReported,
        },
        _ => match &stage.check {
            Check::Approve { .. } | Check::Event { .. } | Check::Time { .. } => Health::WaitingOn,
            // The worker's own stages: it is at work or it is not, which its status says.
            Check::Judge | Check::File { .. } | Check::Command { .. } | Check::Rollout { .. } => Health::Moving,
            Check::Runner if since(s.ready_at) > QUIET_S => Health::NotReported,
            Check::Runner => Health::Moving,
        },
    }
}

/// Whether another machine could make this stage finish sooner. Money is spent on nothing else.
pub fn machine_helps(plan: &Plan, now: &Standing) -> bool {
    now.at.is_some_and(|i| plan.stages[i].check == Check::Runner && match &now.stages[i].wait {
        Some(Wait::Machine { .. }) => true,
        // A merge lets one through at a time, however many machines there are.
        Some(Wait::Line { .. }) => !matches!(plan.stages[i].role, Role::Land | Role::Deploy),
        _ => false,
    })
}

fn long(s: i64) -> String {
    match s {
        s if s < 90 => format!("{} s", s.max(0)),
        s if s < 5400 => format!("{} min", (s + 30) / 60),
        s if s < 129_600 => format!("{} h", (s + 1800) / 3600),
        s => format!("{} days", (s + 43_200) / 86_400),
    }
}

/// One short line: where the work is and what it waits for. For a status, and for the worker itself.
pub fn say(plan: &Plan, now: &Standing, t: i64) -> String {
    let Some(i) = now.at else { return "All done".into() };
    let (stage, s) = (&plan.stages[i], &now.stages[i]);
    let n = &stage.name;
    let since = |at: Option<i64>| at.map(|a| long(t - a)).unwrap_or_default();
    match s.state {
        State::Failed if s.say.is_empty() => format!("{n} failed"),
        State::Failed => format!("{n} failed: {}", s.say),
        State::Running => match &stage.check {
            Check::Time { secs } | Check::Rollout { hold_s: secs, .. } => format!("{n}, {} left", long(secs - (t - s.started_at.unwrap_or(t)))),
            _ => format!("{n}, {}", since(s.started_at)),
        },
        State::Waiting => match &s.wait {
            Some(Wait::Line { place, .. }) if *place > 1 => format!("{n}, {} ahead in line", place - 1),
            Some(Wait::Line { .. }) => format!("{n}, next in line"),
            Some(Wait::Machine { place }) => format!("{n}, waiting for a machine on {place}"),
            Some(Wait::Person { who } | Wait::Worker { who }) => format!("{n}, waiting for {who}"),
            Some(Wait::Outside { what }) => format!("{n}, waiting for {what}"),
            None => format!("{n}, waiting"),
        },
        _ => match &stage.check {
            Check::Approve { who, .. } => format!("{n}, waiting for {who}"),
            Check::Time { secs } => format!("{n}, {} left", long(secs - (t - s.ready_at.unwrap_or(t)))),
            _ => n.clone(),
        },
    }
}

/// Whether the worker has anything to do for this work now, or may rest until an event.
pub fn needs_worker(plan: &Plan, now: &Standing) -> bool {
    let Some(i) = now.at else { return false };
    match now.stages[i].state {
        State::Failed => true,
        State::Waiting => matches!(now.stages[i].wait, Some(Wait::Worker { .. })),
        State::Running => now.stages[i].by != Some(Source::Amux),
        _ => matches!(plan.stages[i].check, Check::Judge | Check::File { .. } | Check::Command { .. }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(id: &str, role: Role, check: Check) -> Stage {
        Stage { id: id.into(), name: id.replace('_', " "), role, check, needs: None, required: false, target_s: None, place: None, image: None, size: None }
    }
    fn boss(of: &str) -> Check {
        Check::Approve { who: "the boss".into(), of: Some(of.into()) }
    }
    /// An accountant's month-end.
    fn month_end() -> Plan {
        Plan { title: "Close November".into(), stages: vec![
            st("workbook", Role::Make, Check::File { path: "nov.xlsx".into(), has: None }),
            st("totals", Role::Check, Check::Command { run: "./tie-out.sh".into() }),
            st("email", Role::Send, Check::Event { event: "email.sent".into(), fields: BTreeMap::new() }),
            st("yes", Role::Approve, boss("workbook")),
            st("post", Role::Result, Check::Runner),
        ] }
    }
    fn ev(id: &str, stage: &str, kind: Kind, at: i64, by: Source) -> Event {
        Event { id: id.into(), stage: stage.into(), kind, at, attempt: 1, by, who: String::new(), wait: None, say: String::new(), version: None, place: None }
    }
    fn v(mut e: Event, version: &str) -> Event {
        e.version = Some(version.into());
        e
    }
    fn states(s: &Standing) -> Vec<State> {
        s.stages.iter().map(|x| x.state).collect()
    }
    use Kind::*;
    use Source::*;

    fn to_the_yes() -> Vec<Event> {
        vec![v(ev("1", "workbook", Passed, 10, Amux), "v1"), ev("2", "totals", Passed, 20, Amux), ev("3", "email", Passed, 30, Amux)]
    }

    #[test]
    fn work_goes_through_its_stages_to_the_end() {
        let p = month_end();
        assert!(p.problems().is_empty(), "{:?}", p.problems());
        let mut e = to_the_yes();
        let s = fold(&p, 0, &e);
        assert_eq!((s.at, s.done), (Some(3), false));
        assert_eq!((s.stages[3].state, s.stages[3].ready_at), (State::Ready, Some(30)), "its turn came when the email went");
        assert_eq!(say(&p, &s, 40), "yes, waiting for the boss");
        e.push(v(ev("4", "yes", Passed, 50, Person), "v1"));
        e.push(ev("5", "post", Passed, 60, Amux));
        let s = fold(&p, 0, &e);
        assert!(s.done && s.refused.is_empty(), "{:?}", s.refused);
        assert_eq!(say(&p, &s, 70), "All done");
    }

    #[test]
    fn a_worker_cannot_pass_its_own_gate() {
        let p = month_end();
        for stage in ["workbook", "totals", "email", "yes", "post"] {
            let check = &p.stages[p.index(stage).unwrap()].check;
            assert!(!check.may_pass(Worker), "{stage}");
        }
        let s = fold(&p, 0, &[ev("1", "workbook", Passed, 10, Worker)]);
        assert_eq!(s.stages[0].state, State::Ready);
        assert!(s.refused[0].1.contains("a worker's word does not close it"), "{:?}", s.refused);
        let s = fold(&p, 0, &[to_the_yes(), vec![v(ev("4", "yes", Passed, 40, Amux), "v1")]].concat());
        assert!(s.refused[0].1.contains("the boss's to approve"), "amux cannot say yes for a person either: {:?}", s.refused);
        assert!(Check::Judge.may_pass(Worker), "a stage marked as a judgment is the worker's");
    }

    #[test]
    fn an_approval_is_for_one_version() {
        let p = month_end();
        let mut e = to_the_yes();
        e.push(v(ev("4", "yes", Passed, 40, Person), "v0"));
        assert!(fold(&p, 0, &e).refused[0].1.contains("the yes is for version v0, and workbook is now v1"));
        e.push(v(ev("5", "yes", Passed, 41, Person), "v1"));
        assert_eq!(fold(&p, 0, &e).at, Some(4));
        // The workbook changes after the yes: the yes, and all that stood on it, open again.
        e.push(v(ev("6", "workbook", Changed, 50, Amux), "v2"));
        let s = fold(&p, 0, &e);
        assert_eq!(states(&s), [State::Passed, State::Ready, State::Todo, State::Todo, State::Todo]);
        assert_eq!((s.stages[3].attempt, s.stages[0].version.as_deref()), (2, Some("v2")));
        // The same bytes saved again change nothing.
        e.push(v(ev("7", "workbook", Changed, 51, Amux), "v2"));
        assert_eq!(states(&fold(&p, 0, &e)), states(&s));
    }

    #[test]
    fn a_no_keeps_the_stage_open_for_another_try() {
        let p = month_end();
        let mut e = to_the_yes();
        e.push(Event { say: "the rent is missing".into(), ..ev("4", "yes", Failed, 40, Person) });
        let s = fold(&p, 0, &e);
        assert_eq!((s.at, health(&p, &s, 41, &|_| None)), (Some(3), Health::Failed));
        assert_eq!(say(&p, &s, 41), "yes failed: the rent is missing");
        assert!(needs_worker(&p, &s));
        e.push(v(ev("5", "workbook", Changed, 50, Amux), "v2"));
        e.extend([Event { attempt: 2, ..ev("6", "totals", Passed, 60, Amux) }, Event { attempt: 2, ..ev("7", "email", Passed, 70, Amux) },
                  Event { attempt: 2, ..v(ev("8", "yes", Passed, 80, Person), "v2") }]);
        let s = fold(&p, 0, &e);
        assert_eq!((s.at, s.refused.len()), (Some(4), 0), "{:?}", s.refused);
        assert!(fold(&p, 0, &[to_the_yes(), vec![ev("n", "yes", Failed, 40, Worker)]].concat()).refused[0].1.contains("only a person can say no"));
    }

    #[test]
    fn a_repeat_and_an_old_try_change_nothing() {
        let p = month_end();
        let mut e = to_the_yes();
        let once = fold(&p, 0, &e);
        e.push(e[0].clone());
        e.push(e[1].clone());
        assert_eq!(fold(&p, 0, &e), once);
        e.push(ev("late", "totals", Failed, 90, Amux));
        let s = fold(&p, 0, &e);
        assert_eq!((states(&s), s.refused.len()), (states(&once), 1), "a result is final for its try");
        // Try 2 of the check began; the first copy's answer arrives after it.
        let e = [ev("a", "workbook", Passed, 1, Amux), ev("b", "totals", Unmeasured, 5, Amux), Event { attempt: 2, ..ev("c", "totals", Started, 6, Amux) }, ev("d", "totals", Failed, 7, Amux)];
        let s = fold(&p, 0, &e);
        assert_eq!((s.stages[1].state, s.stages[1].attempt), (State::Running, 2));
        assert!(s.refused[0].1.contains("try 1"));
    }

    #[test]
    fn no_answer_is_neither_a_pass_nor_a_failure() {
        let p = month_end();
        let s = fold(&p, 0, &[ev("a", "workbook", Passed, 1, Amux), Event { say: "the machine ended".into(), ..ev("b", "totals", Unmeasured, 5, Amux) }]);
        let t = &s.stages[1];
        assert_eq!((t.state, t.attempt, t.ready_at, t.started_at), (State::Ready, 2, Some(1), None), "back in its place, with its wait kept");
        assert_eq!(s.at, Some(1));
    }

    #[test]
    fn a_stage_cannot_be_reached_before_what_it_needs() {
        let p = month_end();
        let s = fold(&p, 0, &[ev("a", "post", Passed, 1, Amux)]);
        assert_eq!(s.refused[0].1, "post waits for yes");
        assert!(accepts(&p, &s, &ev("b", "nope", Passed, 2, Amux)).unwrap_err().contains("no stage nope"));
    }

    #[test]
    fn stages_can_run_side_by_side_and_meet() {
        let side = |id: &str, needs: &[&str]| Stage { needs: Some(needs.iter().map(|s| s.to_string()).collect()), ..st(id, Role::Check, Check::Runner) };
        let p = Plan { title: "t".into(), stages: vec![st("build", Role::Build, Check::Runner), side("rust", &["build"]), side("web", &["build"]), side("land", &["rust", "web"]), side("alone", &[])] };
        assert!(p.problems().is_empty());
        let s = fold(&p, 0, &[ev("1", "build", Passed, 1, Amux), ev("2", "web", Passed, 2, Amux)]);
        assert_eq!(states(&s), [State::Passed, State::Ready, State::Passed, State::Todo, State::Ready]);
        assert_eq!(p.after(0), BTreeSet::from([1, 2, 3]));
        let s = fold(&p, 0, &[ev("1", "build", Passed, 1, Amux), ev("2", "web", Passed, 2, Amux), ev("3", "rust", Passed, 9, Amux)]);
        assert_eq!(s.stages[3].ready_at, Some(9), "the last of the two opens it");
    }

    #[test]
    fn a_plan_that_makes_no_sense_says_why() {
        let mut p = month_end();
        p.stages[1].needs = Some(vec!["post".into()]);
        p.stages[2].id = "workbook".into();
        p.stages[4].check = Check::Approve { who: " ".into(), of: Some("later".into()) };
        let said = p.problems().join("\n");
        for want in ["needs post, which is not a stage before it", "two stages are called workbook", "does not say who approves", "approves later"] {
            assert!(said.contains(want), "{want} in {said}");
        }
        assert!(Plan { title: "x".into(), stages: vec![] }.problems()[0].contains("no stages"));
        assert!(!Plan { title: "x".into(), stages: vec![st("Bad Id", Role::Make, Check::Judge)] }.problems().is_empty());
        let word = |required| Plan { title: "x".into(), stages: vec![Stage { required, ..st("ok", Role::Make, Check::Judge) }] }.problems();
        assert!(word(false).is_empty() && word(true)[0].contains("not a judgment"), "a required stage is never the worker's own word");
    }

    #[test]
    fn required_stages_go_back_in_with_their_own_check() {
        let req = [Stage { required: true, ..st("checks", Role::Check, Check::Runner) }, Stage { required: true, ..st("review", Role::Review, Check::Runner) }];
        let p = Plan { title: "t".into(), stages: vec![st("write", Role::Make, Check::Judge), st("checks", Role::Custom, Check::Judge), st("ship", Role::Deploy, Check::Runner)] };
        let (p, added) = p.with_required(&req);
        assert_eq!(p.stages.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["write", "checks", "review", "ship"]);
        assert_eq!((added, &p.stages[1].check, p.stages[1].role), (vec!["review".to_string()], &Check::Runner, Role::Check), "an easier check does not stand");
        let now = fold(&p, 0, &[ev("1", "write", Passed, 1, Worker)]);
        assert!(accepts(&p, &now, &ev("2", "checks", Skipped, 2, Amux)).unwrap_err().contains("required"));
        let without = |id: &str| Plan { stages: p.stages.iter().filter(|s| s.id != id).cloned().collect(), ..p.clone() };
        assert!(p.may_become(&without("review"), &now).unwrap_err().contains("is required"));
        assert!(p.may_become(&without("write"), &now).unwrap_err().contains("already passed"));
        assert!(p.may_become(&without("ship"), &now).is_ok(), "an optional one may go");
        let mut more = p.clone();
        more.stages.push(st("legal_reads_it", Role::Custom, Check::Approve { who: "legal".into(), of: None }));
        assert!(p.may_become(&more, &now).is_ok(), "and a new one may come");
    }

    #[test]
    fn waiting_late_and_stalled_are_told_apart() {
        let mut p = month_end();
        p.stages[0].check = Check::Runner;
        p.stages[0].target_s = Some(600);
        let line = |joined, left, idle_s| move |_: &str| Some(LineNow { idle_s, gap_s: 240, joined, left });
        let wait = |w| [Event { wait: Some(w), ..ev("1", "workbook", Waiting, 0, Amux) }];
        let queued = wait(Wait::Line { line: "runners".into(), place: 3 });
        let at = |e: &[Event], t, l: &dyn Fn(&str) -> Option<LineNow>| health(&p, &fold(&p, 0, e), t, l);
        assert_eq!(at(&queued, 300, &line(4, 5, 60)), Health::InLine, "a line that moves is a wait");
        assert_eq!(at(&queued, 300, &line(9, 2, 60)), Health::SlowLine, "it takes in more than it lets out");
        assert_eq!(at(&queued, 300, &line(1, 1, 500)), Health::SlowLine, "nothing has left for twice the usual gap");
        assert_eq!(at(&queued, 1000, &line(4, 5, 60)), Health::SlowLine, "or the wait is past the stage's target");
        assert_eq!(say(&p, &fold(&p, 0, &queued), 1), "workbook, 2 ahead in line");
        assert_eq!(at(&wait(Wait::Person { who: "Sam".into() }), 90_000, &|_| None), Health::WaitingOn, "however long a person takes");
        let run = |place: Option<&str>, by| [Event { place: place.map(Into::into), ..ev("1", "workbook", Started, 0, by) }];
        assert_eq!(at(&run(Some("modal"), Amux), 80, &|_| None), Health::Moving);
        assert_eq!(at(&run(Some("modal"), Amux), 100, &|_| None), Health::Stalled, "three beats missed");
        assert_eq!(at(&run(None, Worker), 800, &|_| None), Health::Moving, "a quiet worker is not a dead machine");
        assert_eq!(at(&run(None, Worker), 1000, &|_| None), Health::Late);
        let beat = [run(Some("modal"), Amux).to_vec(), vec![ev("2", "workbook", Progress, 990, Amux)]].concat();
        assert_eq!(at(&beat, 1000, &|_| None), Health::Late, "alive and past its time");
        assert_eq!(at(&[], 100, &|_| None), Health::Moving);
        assert_eq!(at(&[], 400, &|_| None), Health::NotReported, "its turn came and nobody spoke");
    }

    #[test]
    fn money_goes_only_where_a_machine_helps() {
        let mut p = month_end();
        p.stages[0].check = Check::Runner;
        let q = |w| fold(&p, 0, &[Event { wait: Some(w), ..ev("1", "workbook", Waiting, 0, Amux) }]);
        let line = Wait::Line { line: "x".into(), place: 9 };
        assert!(machine_helps(&p, &q(line.clone())));
        assert!(!machine_helps(&p, &q(Wait::Person { who: "Sam".into() })));
        let mut merge = p.clone();
        merge.stages[0].role = Role::Land;
        assert!(!machine_helps(&merge, &q(line)), "a merge lets one through at a time");
    }

    #[test]
    fn a_rollout_is_the_workers_to_judge_only_when_the_numbers_are_too_few() {
        let check = Check::Rollout { project: "site".into(), flag: "hero".into(), percent: 10, hold_s: 3600, people: 20, errors_max: 2 };
        let p = Plan { title: "t".into(), stages: vec![st("canary", Role::Rollout, check)] };
        assert!(p.problems().is_empty());
        let on = [ev("1", "canary", Started, 0, Amux)];
        let yes = ev("9", "canary", Passed, 60, Worker);
        assert_eq!(say(&p, &fold(&p, 0, &on), 600), "canary, 50 min left");
        assert!(accepts(&p, &fold(&p, 0, &on), &yes).is_err(), "not while it is being measured");
        let few = [on[0].clone(), Event { wait: Some(Wait::Worker { who: "w".into() }), say: "3 of 20 people".into(), ..ev("2", "canary", Waiting, 3600, Amux) }];
        let s = fold(&p, 0, &few);
        assert!(needs_worker(&p, &s) && accepts(&p, &s, &yes).is_ok());
        assert!(accepts(&p, &fold(&p, 0, &on), &ev("3", "canary", Failed, 60, Worker)).is_ok(), "it may put it back at any time");
        let mut bad = p.clone();
        bad.stages[0].check = Check::Rollout { project: "site".into(), flag: "hero".into(), percent: 0, hold_s: 3600, people: 20, errors_max: 2 };
        assert!(bad.problems()[0].contains("1 to 100 percent"));
    }

    #[test]
    fn a_plan_reads_from_the_words_a_worker_writes() {
        let p: Plan = serde_json::from_value(serde_json::json!({"title": "Close November", "stages": [
            {"id": "workbook", "name": "Workbook", "role": "make", "check": {"by": "file", "path": "nov.xlsx"}},
            {"id": "yes", "name": "Boss approves", "role": "approve", "check": {"by": "approve", "who": "the boss", "of": "workbook"}},
            {"id": "wait", "name": "Settle", "check": {"by": "time", "secs": 86400}}]})).unwrap();
        assert!(p.problems().is_empty());
        assert_eq!((p.stages[2].role, p.needs(1)), (Role::Custom, vec![0]));
        assert!(serde_json::from_value::<Plan>(serde_json::json!({"title": "x", "stages": [{"id": "a", "name": "a", "check": {"by": "magic"}}]})).is_err());
    }
}
