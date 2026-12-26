//! Who may do what to an artifact: one pure decision for every kind
//! (docs/design/table-artifacts.md).
//!
//! No IO and no clock. The server gathers the caller, the grants and the time,
//! and asks [`authorize`]. What it answers, an [`Allowed`], has no public
//! constructor and is what every store takes, so a surface that forgets to ask
//! does not compile.
//!
//! Everyone involved is intersected, and each must allow:
//!
//! - the person (or key, or app account) it is for;
//! - the worker doing it, if one is;
//! - the app it goes through, if one is;
//! - the short-lived token presented, and every token that was made from.
//!
//! Nothing granted is a refusal. Conditions only ever add up.
//!
//! WHOM A WORKER SAYS IT ACTS FOR PROVES NOTHING. It is kept where the worker can
//! write, so a worker could write anybody's name, the owner's included. A name
//! that is not proven (`person_proven`) can only narrow: it never makes anyone
//! the owner, never stands in for a person behind the worker (that takes a grant
//! marked `alone`), and never marks a row (mixpeek-security, 2026-12-25).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// The kinds of artifact. Tables and workers are served today; the others share
/// the id, the grants and this decision when their stores move onto them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Table,
    File,
    App,
    Doc,
    Stream,
    /// A worker's definition ([`crate::definition`]), which others use by name.
    Worker,
}

impl Kind {
    pub const ALL: [Kind; 6] = [Kind::Table, Kind::File, Kind::App, Kind::Doc, Kind::Stream, Kind::Worker];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Table => "table",
            Kind::File => "file",
            Kind::App => "app",
            Kind::Doc => "doc",
            Kind::Stream => "stream",
            Kind::Worker => "worker",
        }
    }
}

/// One artifact, by its permanent id. The id is opaque and never changes or
/// comes back, so grants, lineage and the ledger survive a rename. It is a
/// name and not a permission: knowing one gives nothing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Artifact {
    pub id: String,
    pub kind: Kind,
}

/// `<kind>:<workspace>/<path>`, what people read and type. It leads to an id
/// and can be changed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Alias {
    pub kind: Kind,
    pub workspace: String,
    pub path: String,
}

fn segment(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s != "." && s != ".." && !s.chars().any(|c| c.is_control() || c == '\\')
}

impl Alias {
    pub fn parse(s: &str) -> Option<Self> {
        let (kind, rest) = s.split_once(':')?;
        let kind = Kind::ALL.into_iter().find(|k| k.as_str() == kind)?;
        let (workspace, path) = rest.split_once('/')?;
        if !segment(workspace) || !path.split('/').all(segment) {
            return None;
        }
        Some(Self { kind, workspace: workspace.into(), path: path.into() })
    }
}

impl fmt::Display for Alias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}/{}", self.kind.as_str(), self.workspace, self.path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    Read,
    Add,
    Change,
    Delete,
    /// The columns of a table, the shape of a document.
    Shape,
    /// Make a new artifact from this one. Never implied by another verb.
    Fork,
    /// Give somebody else a grant, never wider than one's own.
    Share,
    /// Use a worker by name, without seeing how it is made. Never implied by another verb.
    Run,
}

impl Verb {
    pub const ALL: [Verb; 8] = [Verb::Read, Verb::Add, Verb::Change, Verb::Delete, Verb::Shape, Verb::Fork, Verb::Share, Verb::Run];
}

/// Which rows (or parts) a grant covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rows {
    All,
    /// Those the grant's holder made: a person's rows, a worker's, an app's.
    Own,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    /// `person:<email>`, `worker:<name>`, `app:<name>`, `key:<app>/<id>`,
    /// `user:<app>/<id>`, or a class the server puts a caller in, `users:<app>`.
    pub principal: String,
    pub verbs: BTreeSet<Verb>,
    pub rows: Rows,
    /// The columns it covers; `None` is every one.
    pub columns: Option<BTreeSet<String>>,
    /// Seconds since 1970; `None` has no end.
    pub until: Option<i64>,
    /// A worker may use it with nobody proven to be behind it, as a schedule does.
    #[serde(default)]
    pub alone: bool,
}

/// One short-lived token's own limits. It can narrow and never widen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub artifact: String,
    pub verbs: BTreeSet<Verb>,
    pub rows: Rows,
    pub columns: Option<BTreeSet<String>>,
    pub until: i64,
}

/// The workspace's owner, as a person. Members are `person:<email>`, so no
/// address reads as this.
pub const OWNER: &str = "owner";

/// Who asks, as the server found it. Never built from what a request says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caller {
    /// The person, key or app account it is for. [`OWNER`] is the workspace's owner.
    pub person: Option<String>,
    /// The server proved it: their own sign-in, or a token they made. Off, the
    /// name is what a worker says of itself.
    pub person_proven: bool,
    /// Classes the server puts the person in.
    pub also: Vec<String>,
    /// `worker:<name>`, by its token.
    pub worker: Option<String>,
    /// `app:<name>`, set by the server that runs it.
    pub app: Option<String>,
    /// The token presented, then the ones it was made from.
    pub tokens: Vec<Limits>,
}

/// Whose mark a row must carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Person,
    Worker,
    App,
}

/// The one thing a store accepts. Only [`authorize`] makes it.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct Allowed {
    artifact: Artifact,
    verb: Verb,
    person: Option<String>,
    claimed: Option<String>,
    worker: Option<String>,
    app: Option<String>,
    mine: BTreeMap<Role, String>,
    columns: Option<BTreeSet<String>>,
    until: Option<i64>,
    grants: Vec<String>,
}

impl Allowed {
    pub fn artifact(&self) -> &Artifact {
        &self.artifact
    }
    pub fn verb(&self) -> Verb {
        self.verb
    }
    /// Whom a worker said it acted for, unproven. For the record alone.
    pub fn claimed(&self) -> Option<&str> {
        self.claimed.as_deref()
    }
    /// Who a row made now is marked with, by role. Only those proven.
    pub fn mark(&self, role: Role) -> Option<&str> {
        match role {
            Role::Person => self.person.as_deref(),
            Role::Worker => self.worker.as_deref(),
            Role::App => self.app.as_deref(),
        }
    }
    /// Every mark a row must carry to be touched; none is every row.
    pub fn conditions(&self) -> Vec<(Role, &str)> {
        self.mine.iter().map(|(r, w)| (*r, w.as_str())).collect()
    }
    pub fn column(&self, name: &str) -> bool {
        self.columns.as_ref().is_none_or(|c| c.contains(name))
    }
    /// Every row and every column, with no condition. What was learned from an artifact is given only to
    /// those who hold this, since it does not say which row it came from.
    pub fn whole(&self) -> bool {
        self.mine.is_empty() && self.columns.is_none()
    }
    /// The grants it rests on, for the record.
    pub fn grants(&self) -> &[String] {
        &self.grants
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refused {
    NobodyProven,
    PersonNotGranted,
    WorkerNotGranted,
    /// A worker with nobody proven behind it, on a grant that does not say `alone`.
    WorkerAlone,
    AppNotGranted,
    TokenDoesNotCover,
    TokenEnded,
    /// The grants could not be read. The server's word for "do not know".
    Unknown,
    WiderThanOwn,
}

impl Refused {
    pub fn as_str(self) -> &'static str {
        match self {
            Refused::NobodyProven => "nobody_proven",
            Refused::PersonNotGranted => "person_not_granted",
            Refused::WorkerNotGranted => "worker_not_granted",
            Refused::WorkerAlone => "worker_alone",
            Refused::AppNotGranted => "app_not_granted",
            Refused::TokenDoesNotCover => "token_does_not_cover",
            Refused::TokenEnded => "token_ended",
            Refused::Unknown => "unknown",
            Refused::WiderThanOwn => "wider_than_own",
        }
    }
}

#[derive(Default)]
struct Side {
    mine: BTreeMap<Role, String>,
    columns: Option<BTreeSet<String>>,
    until: Option<i64>,
    grants: Vec<String>,
}

/// What one principal holds for a verb. Two grants to the same principal do not
/// mix: "all rows of two columns" and "my rows of every column" would together
/// say "all rows of every column", which nobody gave. The widest one is used:
/// all rows before own rows, then every column, then more columns.
fn held(grants: &[Grant], role: Role, me: &str, is: impl Fn(&Grant) -> bool, verb: Verb, now: i64) -> Option<Side> {
    grants
        .iter()
        .filter(|g| is(g) && g.verbs.contains(&verb) && g.until.is_none_or(|t| t > now))
        .max_by_key(|g| (g.rows == Rows::All, g.columns.as_ref().map_or(usize::MAX, BTreeSet::len), g.until.unwrap_or(i64::MAX)))
        .map(|g| Side { mine: (g.rows == Rows::Own).then(|| (role, me.to_string())).into_iter().collect(), columns: g.columns.clone(), until: g.until, grants: vec![g.id.clone()] })
}

fn both(a: Side, b: Side) -> Side {
    let columns = match (a.columns, b.columns) {
        (Some(x), Some(y)) => Some(x.intersection(&y).cloned().collect()),
        (x, y) => x.or(y),
    };
    let until = match (a.until, b.until) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    };
    Side { mine: a.mine.into_iter().chain(b.mine).collect(), columns, until, grants: a.grants.into_iter().chain(b.grants).collect() }
}

impl Caller {
    /// Everybody whose grants can bear on this caller. A store may read these alone and leave the rest of an
    /// artifact's grants where they are: `authorize` looks at no others.
    ///
    /// Safe while a grant can only allow. A deny that beats every grant must not be read through this: read
    /// denies whole, with a model case where one on a class the caller is in still refuses.
    pub fn concerned(&self) -> BTreeSet<&str> {
        [&self.person, &self.worker, &self.app].into_iter().flatten().chain(&self.also).map(String::as_str).filter(|s| !s.is_empty()).collect()
    }
}

/// The decision. `grants` are those of this artifact, unrevoked: all of them, or those of
/// [`Caller::concerned`].
pub fn authorize(caller: &Caller, artifact: &Artifact, grants: &[Grant], verb: Verb, now: i64) -> Result<Allowed, Refused> {
    let named = |x: &Option<String>| x.clone().filter(|w| !w.is_empty() && w != "anonymous");
    let (person, worker, app) = (named(&caller.person), named(&caller.worker), named(&caller.app));
    // A worker or an app that is there without a real name is asked about like any other, and nobody has
    // given it anything. Passing over it would answer as if it were not part of the request.
    if caller.worker.is_some() && worker.is_none() {
        return Err(Refused::WorkerNotGranted);
    }
    if caller.app.is_some() && app.is_none() {
        return Err(Refused::AppNotGranted);
    }
    let proven = caller.person_proven && person.is_some();
    if !proven && worker.is_none() {
        return Err(Refused::NobodyProven);
    }
    let mut side = match person.as_deref() {
        // Proven, the owner holds everything. Said by a worker, it limits nothing
        // and gives nothing: the worker is asked about below as if alone.
        Some(OWNER) => Side { grants: proven.then(|| OWNER.to_string()).into_iter().collect(), ..Side::default() },
        Some(p) => held(grants, Role::Person, p, |g| g.principal == p || caller.also.contains(&g.principal), verb, now).ok_or(Refused::PersonNotGranted)?,
        None => Side::default(),
    };
    if let Some(w) = &worker {
        let any = held(grants, Role::Worker, w, |g| g.principal == *w, verb, now).ok_or(Refused::WorkerNotGranted)?;
        let own = if proven { any } else { held(grants, Role::Worker, w, |g| g.principal == *w && g.alone, verb, now).ok_or(Refused::WorkerAlone)? };
        side = both(side, own);
    }
    // The owner's own rights do not reach an app that was never given the table.
    if let Some(a) = &app {
        side = both(side, held(grants, Role::App, a, |g| g.principal == *a, verb, now).ok_or(Refused::AppNotGranted)?);
    }
    for t in &caller.tokens {
        if t.until <= now {
            return Err(Refused::TokenEnded);
        }
        if t.artifact != artifact.id || !t.verbs.contains(&verb) {
            return Err(Refused::TokenDoesNotCover);
        }
        let me = match (&person, &worker) {
            (_, Some(w)) if !proven => (Role::Worker, w.clone()),
            (p, _) => (Role::Person, p.clone().unwrap_or_default()),
        };
        side = both(side, Side { mine: (t.rows == Rows::Own).then_some(me).into_iter().collect(), columns: t.columns.clone(), until: Some(t.until), grants: vec![] });
    }
    let (person, claimed) = if proven { (person, None) } else { (None, person) };
    Ok(Allowed { artifact: artifact.clone(), verb, person, claimed, worker, app, mine: side.mine, columns: side.columns, until: side.until, grants: side.grants })
}

/// What somebody asks to hand on: a grant to give, or a token to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub verbs: BTreeSet<Verb>,
    pub rows: Rows,
    pub columns: Option<BTreeSet<String>>,
    pub until: Option<i64>,
}

/// Whether `caller` holds everything in `offer`, so handing it on widens nothing.
/// Giving a grant also needs [`Verb::Share`]; a token for oneself does not.
pub fn within(caller: &Caller, artifact: &Artifact, grants: &[Grant], offer: &Offer, now: i64) -> Result<(), Refused> {
    if offer.verbs.is_empty() || offer.until.is_some_and(|t| t <= now) {
        return Err(Refused::WiderThanOwn);
    }
    for v in &offer.verbs {
        let a = authorize(caller, artifact, grants, *v, now)?;
        // "Own" follows whoever holds it, so own rows cannot be handed to somebody
        // else as "all", and a grant of "own" shows its holder only their rows.
        let rows = a.mine.is_empty() || offer.rows == Rows::Own;
        let columns = match (&a.columns, &offer.columns) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(mine), Some(theirs)) => theirs.is_subset(mine),
        };
        let time = a.until.is_none_or(|mine| offer.until.is_some_and(|t| t <= mine));
        if !(rows && columns && time) {
            return Err(Refused::WiderThanOwn);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const NOW: i64 = 1_000;
    fn it() -> Artifact {
        Artifact { id: "a_1".into(), kind: Kind::Table }
    }
    fn grant(principal: &str, verbs: &[Verb], rows: Rows) -> Grant {
        Grant { id: format!("g-{principal}"), principal: principal.into(), verbs: verbs.iter().copied().collect(), rows, columns: None, until: None, alone: false }
    }
    fn who(person: &str, worker: &str, app: &str) -> Caller {
        let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
        Caller { person: some(person), person_proven: !person.is_empty(), worker: some(worker), app: some(app), ..Caller::default() }
    }
    /// The same, where the person is only what the worker says.
    fn says(person: &str, worker: &str, app: &str) -> Caller {
        Caller { person_proven: false, ..who(person, worker, app) }
    }

    #[test]
    fn an_alias_is_a_plain_name() {
        for ok in ["worker:acme/triage", "table:acme/repairs.jobs", "file:acme/decks/Q1 plan.pptx", "doc:acme/café.md"] {
            assert_eq!(Alias::parse(ok).unwrap().to_string(), ok);
        }
        for bad in ["table:acme", "table:/x", "table:acme/", "file:acme/../x", "file:acme//x", "sheet:acme/x", "file:acme/a\\b", "file:../me", "file:acme/a\nb", ""] {
            assert!(Alias::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn the_person_the_worker_and_the_app_must_all_be_allowed() {
        let g = [grant("person:dana", &[Verb::Read], Rows::All), grant("worker:w", &[Verb::Read, Verb::Change], Rows::All), grant("app:grid", &[Verb::Read, Verb::Change], Rows::All)];
        let dana = who("person:dana", "worker:w", "app:grid");
        assert!(authorize(&dana, &it(), &g, Verb::Read, NOW).is_ok());
        assert_eq!(authorize(&dana, &it(), &g, Verb::Change, NOW), Err(Refused::PersonNotGranted), "a wide worker and app do not lend their rights");
        for (gone, why) in [(0, Refused::PersonNotGranted), (1, Refused::WorkerNotGranted), (2, Refused::AppNotGranted)] {
            let left: Vec<Grant> = g.iter().enumerate().filter(|(i, _)| *i != gone).map(|(_, g)| g.clone()).collect();
            assert_eq!(authorize(&dana, &it(), &left, Verb::Read, NOW), Err(why));
        }
        assert_eq!(authorize(&dana, &it(), &[], Verb::Read, NOW), Err(Refused::PersonNotGranted), "nothing given is a refusal");
        assert_eq!(authorize(&who(OWNER, "", "app:crm"), &it(), &g, Verb::Read, NOW), Err(Refused::AppNotGranted), "the owner opening an app does not grant it");
        for nobody in ["", "anonymous"] {
            assert_eq!(authorize(&who(nobody, "", "app:grid"), &it(), &[grant(nobody, &[Verb::Read], Rows::All)], Verb::Read, NOW), Err(Refused::NobodyProven));
        }
    }

    /// mixpeek-security's case: the worker writes a name into its own file.
    #[test]
    fn a_name_a_worker_writes_gives_it_nothing() {
        let (mut w, x) = (grant("worker:w", &[Verb::Read, Verb::Change], Rows::All), grant("person:x", &Verb::ALL, Rows::All));
        for name in [OWNER, "person:x", ""] {
            for v in [Verb::Read, Verb::Change] {
                assert_eq!(authorize(&says(name, "worker:w", ""), &it(), &[w.clone(), x.clone()], v, NOW), Err(Refused::WorkerAlone), "{name:?} {v:?}");
            }
            assert_eq!(authorize(&says(name, "worker:other", ""), &it(), &[w.clone(), x.clone()], Verb::Read, NOW), Err(Refused::WorkerNotGranted));
            assert_eq!(authorize(&says(name, "", "app:grid"), &it(), &[w.clone(), x.clone()], Verb::Read, NOW), Err(Refused::NobodyProven), "with no worker a name is nobody");
        }
        assert!(authorize(&who(OWNER, "worker:w", ""), &it(), &[w.clone()], Verb::Read, NOW).is_ok(), "a proven owner is somebody behind it");
        w.alone = true;
        let a = authorize(&says(OWNER, "worker:w", ""), &it(), &[w.clone()], Verb::Read, NOW).unwrap();
        assert_eq!((a.mark(Role::Person), a.claimed(), a.mark(Role::Worker)), (None, Some(OWNER), Some("worker:w")), "and no row is marked as the owner's");
        for v in [Verb::Share, Verb::Fork, Verb::Shape] {
            assert!(authorize(&says(OWNER, "worker:w", ""), &it(), &[w.clone()], v, NOW).is_err(), "{v:?}");
        }
        assert_eq!(authorize(&says("person:y", "worker:w", ""), &it(), &[w], Verb::Read, NOW), Err(Refused::PersonNotGranted), "a name still narrows");
    }

    #[test]
    fn own_rows_are_each_holders_own() {
        let g = [grant("person:dana", &[Verb::Read], Rows::Own), grant("worker:w", &[Verb::Read], Rows::Own)];
        let a = authorize(&who("person:dana", "worker:w", ""), &it(), &g, Verb::Read, NOW).unwrap();
        assert_eq!(a.conditions(), [(Role::Person, "person:dana"), (Role::Worker, "worker:w")], "only what this worker itself made for her");
    }

    #[test]
    fn two_grants_to_one_person_never_make_a_wider_third() {
        let mut few = grant("person:a", &[Verb::Read], Rows::All);
        few.columns = Some(["unit".to_string()].into());
        let mine = grant("person:a", &[Verb::Read], Rows::Own);
        let a = authorize(&who("person:a", "", ""), &it(), &[few, mine], Verb::Read, NOW).unwrap();
        assert!(!a.conditions().is_empty() || !a.column("cost"), "all rows of every column was never given: {a:?}");
    }

    #[test]
    fn fork_share_and_run_are_never_implied() {
        let g = [grant("person:a", &[Verb::Read, Verb::Add, Verb::Change, Verb::Delete, Verb::Shape], Rows::All)];
        for v in [Verb::Fork, Verb::Share, Verb::Run] {
            assert_eq!(authorize(&who("person:a", "", ""), &it(), &g, v, NOW), Err(Refused::PersonNotGranted), "{v:?}");
        }
        let g = [grant("person:a", &[Verb::Run], Rows::All)];
        assert!(authorize(&who("person:a", "", ""), &it(), &g, Verb::Run, NOW).is_ok());
        assert!(authorize(&who("person:a", "", ""), &it(), &g, Verb::Read, NOW).is_err(), "running it does not show how it is made");
    }

    #[test]
    fn only_every_row_and_every_column_is_whole() {
        let ask = |g: Grant| authorize(&who("person:a", "", ""), &it(), &[g], Verb::Read, NOW).unwrap().whole();
        let all = grant("person:a", &[Verb::Read], Rows::All);
        assert!(ask(all.clone()));
        assert!(!ask(Grant { rows: Rows::Own, ..all.clone() }));
        assert!(!ask(Grant { columns: Some(["unit".to_string()].into()), ..all }));
    }

    #[test]
    fn a_child_token_is_held_to_every_token_above_it() {
        let g = [grant("person:a", &Verb::ALL, Rows::All)];
        let t = |verbs: &[Verb], rows, until| Limits { artifact: "a_1".into(), verbs: verbs.iter().copied().collect(), rows, columns: None, until };
        let ask = |tokens, v| authorize(&Caller { tokens, ..who("person:a", "", "") }, &it(), &g, v, NOW);
        let child = t(&[Verb::Read, Verb::Change], Rows::All, NOW + 50);
        let parent = t(&[Verb::Read], Rows::Own, NOW + 90);
        assert_eq!(ask(vec![child.clone(), parent.clone()], Verb::Read).unwrap().conditions(), [(Role::Person, "person:a")]);
        assert_eq!(ask(vec![child.clone(), parent], Verb::Change), Err(Refused::TokenDoesNotCover));
        assert_eq!(ask(vec![child.clone(), t(&[Verb::Read], Rows::All, NOW)], Verb::Read), Err(Refused::TokenEnded), "a parent's end ends the child");
        assert_eq!(ask(vec![Limits { artifact: "a_2".into(), ..child }], Verb::Read), Err(Refused::TokenDoesNotCover));
    }

    fn verbs() -> impl Strategy<Value = BTreeSet<Verb>> {
        proptest::collection::btree_set(proptest::sample::select(Verb::ALL.to_vec()), 0..7)
    }
    fn columns() -> impl Strategy<Value = Option<BTreeSet<String>>> {
        proptest::option::of(proptest::collection::btree_set(proptest::sample::select(vec!["a".to_string(), "b".into(), "c".into()]), 0..3))
    }
    fn rows() -> impl Strategy<Value = Rows> {
        prop_oneof![Just(Rows::All), Just(Rows::Own)]
    }
    fn a_grant() -> impl Strategy<Value = Grant> {
        (proptest::sample::select(vec!["person:a", "person:b", "users:x", "worker:w", "app:x"]), verbs(), rows(), columns(), proptest::option::of(900i64..1100), any::<bool>())
            .prop_map(|(p, verbs, rows, columns, until, alone)| Grant { id: "g".into(), principal: p.into(), verbs, rows, columns, until, alone })
    }
    fn a_caller() -> impl Strategy<Value = Caller> {
        (proptest::sample::select(vec!["person:a", "person:b", "person:none", OWNER, ""]), any::<bool>(), proptest::sample::select(vec!["worker:w", ""]), proptest::sample::select(vec!["app:x", ""]), any::<bool>())
            .prop_map(|(p, class, w, a, sure)| Caller { person_proven: sure && !p.is_empty(), also: if class { vec!["users:x".into()] } else { vec![] }, ..who(p, w, a) })
    }
    /// A row by its three marks, `true` where the mark is this caller's.
    type Marks = [bool; 3];
    fn may_touch(a: &Allowed, row: Marks, column: &str) -> bool {
        a.column(column) && a.conditions().iter().all(|(r, _)| row[*r as usize])
    }
    /// The rule said plainly: some single live grant of this principal covers it.
    fn covers(g: &[Grant], is: &dyn Fn(&str) -> bool, v: Verb, column: &str, its_own: bool) -> bool {
        g.iter().any(|g| is(&g.principal) && g.verbs.contains(&v) && g.until.is_none_or(|t| t > NOW)
            && g.columns.as_ref().is_none_or(|c| c.contains(column)) && (its_own || g.rows == Rows::All))
    }

    proptest! {
        /// Whatever may be touched, each one involved has a single grant covering it.
        #[test]
        fn nothing_is_allowed_that_was_not_given(g in proptest::collection::vec(a_grant(), 0..7), c in a_caller(), v in proptest::sample::select(Verb::ALL.to_vec()), row in any::<Marks>(), col in proptest::sample::select(vec!["a", "b", "c"])) {
            if let Ok(a) = authorize(&c, &it(), &g, v, NOW) {
                prop_assert!(c.person.is_some() || c.worker.is_some());
                if may_touch(&a, row, col) {
                    if let Some(p) = c.person.as_ref().filter(|p| *p != OWNER) { prop_assert!(covers(&g, &|x| x == p || c.also.iter().any(|y| y == x), v, col, row[0])); }
                    if let Some(w) = &c.worker { prop_assert!(covers(&g, &|x| x == w, v, col, row[1])); }
                    if let Some(p) = &c.app { prop_assert!(covers(&g, &|x| x == p, v, col, row[2])); }
                }
            }
        }

        /// Taking an unproven name away never loses anything: it had given nothing.
        #[test]
        fn an_unproven_name_never_widens(g in proptest::collection::vec(a_grant(), 0..7), c in a_caller(), v in proptest::sample::select(Verb::ALL.to_vec()), row in any::<Marks>(), col in proptest::sample::select(vec!["a", "b", "c"])) {
            let c = Caller { person_proven: false, ..c };
            let nameless = Caller { person: None, also: vec![], ..c.clone() };
            if let Ok(a) = authorize(&c, &it(), &g, v, NOW) {
                let b = authorize(&nameless, &it(), &g, v, NOW);
                prop_assert!(b.is_ok_and(|b| !may_touch(&a, row, col) || may_touch(&b, row, col)));
            }
        }

        /// What passes `within`, given to somebody with nothing, is never wider.
        #[test]
        fn a_grant_handed_on_is_never_wider(g in proptest::collection::vec(a_grant(), 0..7), c in a_caller(), offered in verbs(), r in rows(), cols in columns(), until in proptest::option::of(900i64..1100)) {
            let offer = Offer { verbs: offered.clone(), rows: r, columns: cols.clone(), until };
            if within(&c, &it(), &g, &offer, NOW).is_ok() {
                let given = [Grant { id: "n".into(), principal: "person:new".into(), verbs: offered.clone(), rows: r, columns: cols, until, alone: false }];
                for v in &offered {
                    let theirs = authorize(&who("person:new", "", ""), &it(), &given, *v, NOW).unwrap();
                    let mine = authorize(&c, &it(), &g, *v, NOW).unwrap();
                    prop_assert!(mine.conditions().is_empty() || !theirs.conditions().is_empty());
                    for col in ["a", "b", "c"] {
                        prop_assert!(!theirs.column(col) || mine.column(col));
                    }
                    prop_assert!(mine.until.is_none_or(|m| theirs.until.is_some_and(|t| t <= m)));
                }
            }
        }
    }
}
