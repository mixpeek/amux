//! A second, separate answer to "who may do what to an artifact", and a test
//! that asks both the same random questions.
//!
//! The model below was written from docs/design/table-artifacts.md and the public
//! types alone, before the body of `authorize` was read. It is slow on purpose: it
//! says yes or no for one row and one column at a time, and never builds a filter.
//! Where the two differ, the document decides which is wrong.
//!
//! Two answers were settled after the first run, and are marked SETTLED below: the
//! document is silent on the first, and the model had misread it on the second.
//!
//! `AMUX_MODEL_CASES` sets how many cases (20,000 unless set) and
//! `AMUX_MODEL_SEED` where the generator starts. `scripts/safe-cargo.sh` drops
//! `AMUX_*` variables from tests, so there it also takes `AMUX_TEST_KEEP_ENV=1`:
//!
//! ```text
//! AMUX_TEST_KEEP_ENV=1 AMUX_MODEL_CASES=1000000 scripts/safe-cargo.sh test -p amux-core --test access_model -- --nocapture
//! ```

use amux_core::access::{authorize, Artifact, Caller, Grant, Kind, Limits, Refused, Role, Rows, Verb, OWNER};
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------- the model

/// A row, by the three marks the server set when it was made.
#[derive(Debug, Clone, Copy)]
struct Row {
    person: Option<&'static str>,
    worker: Option<&'static str>,
    app: Option<&'static str>,
}

/// One answer the document permits, held as the single grant each party rests on.
struct Answer<'a> {
    /// (the party's role, its name, the one grant it uses)
    rests_on: Vec<(Role, &'a str, &'a Grant)>,
}

/// "An end": from that second on the grant or token is over.
fn over(until: Option<i64>, now: i64) -> bool {
    match until {
        None => false,
        Some(end) => now >= end,
    }
}

fn is_wider(a: &Grant, b: &Grant) -> bool {
    if a.rows != b.rows {
        return a.rows == Rows::All;
    }
    match (&a.columns, &b.columns) {
        (None, None) => false,
        (None, Some(_)) => true,
        (Some(_), None) => false,
        (Some(x), Some(y)) => x.len() > y.len(),
    }
}

/// "The widest single one is used." Equally wide ones are all acceptable, because
/// the document does not order them.
fn widest<'a>(usable: Vec<&'a Grant>) -> Vec<&'a Grant> {
    let mut best = Vec::new();
    for g in &usable {
        if !usable.iter().any(|other| is_wider(other, g)) {
            best.push(*g);
        }
    }
    best
}

/// Every answer the document permits, or every reason it gives for refusing.
fn model<'a>(c: &'a Caller, artifact: &Artifact, grants: &'a [Grant], verb: Verb, now: i64) -> Result<Vec<Answer<'a>>, Vec<Refused>> {
    let mut why = Vec::new();
    let mut parties: Vec<(Role, &str, Vec<&Grant>)> = Vec::new();
    let live = |g: &Grant| g.verbs.contains(&verb) && !over(g.until, now);
    let proven_person = c.person.is_some() && c.person_proven;

    // SETTLED: an app with nobody proven behind it and no worker. The document says
    // each party must be allowed and does not say what an app may do when there is
    // no person at all. The first draft let the app's own grant stand. `authorize`
    // refuses, which gives a stranger nothing, so the model takes that reading.
    if !proven_person && c.worker.is_none() {
        why.push(Refused::NobodyProven);
    }

    // The person. The workspace's owner needs no grant. A claimed "owner" is not
    // made the owner, and has nothing to narrow by.
    if let Some(name) = c.person.as_deref() {
        if name != OWNER {
            let mut usable = Vec::new();
            for g in grants {
                let theirs = g.principal == name || c.also.contains(&g.principal);
                if theirs && live(g) {
                    usable.push(g);
                }
            }
            if usable.is_empty() {
                why.push(Refused::PersonNotGranted);
            }
            parties.push((Role::Person, name, widest(usable)));
        }
    }

    // The worker. With nobody proven behind it, only a grant marked `alone` counts.
    if let Some(name) = c.worker.as_deref() {
        let mut any = Vec::new();
        for g in grants {
            if g.principal == name && live(g) {
                any.push(g);
            }
        }
        if any.is_empty() {
            why.push(Refused::WorkerNotGranted);
        }
        let mut usable = Vec::new();
        for g in any.iter() {
            if proven_person || g.alone {
                usable.push(*g);
            }
        }
        if usable.is_empty() && !any.is_empty() {
            why.push(Refused::WorkerAlone);
        }
        parties.push((Role::Worker, name, widest(usable)));
    }

    // The app.
    if let Some(name) = c.app.as_deref() {
        let mut usable = Vec::new();
        for g in grants {
            if g.principal == name && live(g) {
                usable.push(g);
            }
        }
        if usable.is_empty() {
            why.push(Refused::AppNotGranted);
        }
        parties.push((Role::App, name, widest(usable)));
    }

    // The token, and every one above it.
    for t in &c.tokens {
        if over(Some(t.until), now) {
            why.push(Refused::TokenEnded);
        }
        if t.artifact != artifact.id || !t.verbs.contains(&verb) {
            why.push(Refused::TokenDoesNotCover);
        }
    }

    if !why.is_empty() {
        return Err(why);
    }

    // One grant for each party, every way of choosing among equally wide ones.
    let mut answers = vec![Answer { rests_on: Vec::new() }];
    for (role, name, choices) in &parties {
        let mut next = Vec::new();
        for a in &answers {
            for g in choices {
                let mut rests_on = a.rests_on.clone();
                rests_on.push((*role, *name, *g));
                next.push(Answer { rests_on });
            }
        }
        answers = next;
    }
    Ok(answers)
}

fn row_mark(row: &Row, role: Role) -> Option<&'static str> {
    match role {
        Role::Person => row.person,
        Role::Worker => row.worker,
        Role::App => row.app,
    }
}

/// `own` on a token is the rows of whoever is proven to hold it: the person, or
/// with nobody proven the worker. SETTLED: the first draft used a claimed name
/// here, but the document says a claim proves nothing and never marks a row.
fn token_holder(c: &Caller) -> (Role, &str) {
    if c.person_proven {
        if let Some(p) = c.person.as_deref() {
            return (Role::Person, p);
        }
    }
    (Role::Worker, c.worker.as_deref().expect("nobody proven and no worker is refused"))
}

fn may_touch_row(c: &Caller, a: &Answer, row: &Row) -> bool {
    for (role, name, g) in &a.rests_on {
        if g.rows == Rows::Own && row_mark(row, *role) != Some(*name) {
            return false;
        }
    }
    for t in &c.tokens {
        if t.rows == Rows::Own {
            let (role, name) = token_holder(c);
            if row_mark(row, role) != Some(name) {
                return false;
            }
        }
    }
    true
}

fn may_touch_column(c: &Caller, a: &Answer, column: &str) -> bool {
    let lists = a.rests_on.iter().map(|(_, _, g)| &g.columns).chain(c.tokens.iter().map(|t| &t.columns));
    for list in lists {
        if let Some(names) = list {
            if !names.contains(column) {
                return false;
            }
        }
    }
    true
}

// ----------------------------------------------------------- the generator

/// SplitMix64: the same seed gives the same cases on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, T>(&mut self, of: &'a [T]) -> &'a T {
        &of[self.below(of.len())]
    }
}

const NOW: i64 = 1_800_000_000;
const PEOPLE: [&str; 5] = [OWNER, "person:dana@acme.com", "person:lee@acme.com", "user:repairs/7", "key:repairs/k1"];
const CLASSES: [&str; 2] = ["users:repairs", "users:gridcraft"];
const WORKERS: [&str; 2] = ["worker:fixer", "worker:sweeper"];
const APPS: [&str; 2] = ["app:repairs", "app:gridcraft"];
/// The last is in no grant, as a column added later would be.
const COLUMNS: [&str; 4] = ["id", "status", "price", "added_later"];

struct Case {
    caller: Caller,
    artifact: Artifact,
    grants: Vec<Grant>,
    verb: Verb,
    /// A grant taken away after the token was made.
    revoked: Option<Grant>,
}

fn verbs(r: &mut Rng, wanted: Verb) -> BTreeSet<Verb> {
    let mut set: BTreeSet<Verb> = Verb::ALL.into_iter().filter(|_| r.chance(40)).collect();
    if r.chance(85) {
        set.insert(wanted);
    }
    set
}

fn columns(r: &mut Rng) -> Option<BTreeSet<String>> {
    if r.chance(50) {
        return None;
    }
    Some(COLUMNS[..3].iter().filter(|_| r.chance(60)).map(|c| c.to_string()).collect())
}

fn rows(r: &mut Rng) -> Rows {
    if r.chance(50) { Rows::All } else { Rows::Own }
}

/// Ends long past, a second ago, this second, the next, and later.
fn end(r: &mut Rng) -> i64 {
    if r.chance(80) {
        return NOW + *r.pick(&[1, 2, 600, 3600]);
    }
    NOW + *r.pick(&[-100_000, -1, 0])
}

fn grant(r: &mut Rng, principal: &str, wanted: Verb) -> Grant {
    Grant {
        id: String::new(),
        principal: principal.to_string(),
        verbs: verbs(r, wanted),
        rows: rows(r),
        columns: columns(r),
        until: if r.chance(60) { None } else { Some(end(r)) },
        alone: r.chance(50),
    }
}

fn case(r: &mut Rng) -> Case {
    let verb = *r.pick(&Verb::ALL);
    let artifact = Artifact { id: "a_1".into(), kind: *r.pick(&Kind::ALL) };
    let mut caller = Caller::default();
    if r.chance(85) {
        caller.person = Some(r.pick(&PEOPLE).to_string());
        caller.also = CLASSES.iter().filter(|_| r.chance(25)).map(|c| c.to_string()).collect();
    }
    // Now and then "proven" with no name at all, which must prove nobody.
    caller.person_proven = r.chance(65);
    if r.chance(50) {
        caller.worker = Some(r.pick(&WORKERS).to_string());
    }
    if r.chance(50) {
        caller.app = Some(r.pick(&APPS).to_string());
    }

    // Each party usually holds one grant, sometimes several, sometimes none.
    let mut grants = Vec::new();
    let mut parties: Vec<String> = Vec::new();
    parties.extend(caller.person.clone());
    parties.extend(caller.also.clone());
    parties.extend(caller.worker.clone());
    parties.extend(caller.app.clone());
    for p in &parties {
        for _ in 0..*r.pick(&[0, 1, 1, 1, 1, 2, 2, 3]) {
            grants.push(grant(r, p, verb));
        }
    }
    // And grants to others, which must not matter.
    for _ in 0..r.below(3) {
        let other = *r.pick(&[PEOPLE[1], PEOPLE[2], CLASSES[0], WORKERS[0], WORKERS[1], APPS[0], APPS[1], "person:", "app:repair", "worker:FIXER"]);
        grants.push(grant(r, other, verb));
    }
    for i in (1..grants.len()).rev() {
        grants.swap(i, r.below(i + 1));
    }
    for (i, g) in grants.iter_mut().enumerate() {
        g.id = format!("g{i}");
    }

    // A token, the one it was made from, and the one above that.
    if r.chance(35) {
        for _ in 0..1 + r.below(3) {
            caller.tokens.push(Limits {
                artifact: if r.chance(95) { "a_1".into() } else { "a_2".into() },
                verbs: verbs(r, verb),
                rows: rows(r),
                columns: columns(r),
                until: end(r),
            });
        }
    }
    // The token still says yes; a grant below it is gone.
    let mut revoked = None;
    if !caller.tokens.is_empty() && !grants.is_empty() && r.chance(30) {
        revoked = Some(grants.remove(r.below(grants.len())));
    }
    Case { caller, artifact, grants, verb, revoked }
}

// ---------------------------------------------------------- the comparison

fn every_row() -> Vec<Row> {
    let with_none = |names: &[&'static str]| -> Vec<Option<&'static str>> { names.iter().map(|n| Some(*n)).chain([None]).collect() };
    let mut all = Vec::new();
    for person in with_none(&PEOPLE) {
        for worker in with_none(&WORKERS) {
            for app in with_none(&APPS) {
                all.push(Row { person, worker, app });
            }
        }
    }
    all
}

/// Asks both and says how they differ. `Ok(true)` is allowed by both.
fn compare(k: &Case, table: &[Row]) -> Result<bool, String> {
    let c = &k.caller;
    let real = authorize(c, &k.artifact, &k.grants, k.verb, NOW);
    let answers = match (model(c, &k.artifact, &k.grants, k.verb, NOW), &real) {
        (Err(why), Err(said)) if why.contains(said) => return Ok(false),
        (Err(why), Err(said)) => return Err(format!("both refuse, but it says {said:?} and the true reasons are {why:?}")),
        (Err(why), Ok(_)) => return Err(format!("the model REFUSES ({why:?}), authorize ALLOWS")),
        (Ok(_), Err(said)) => return Err(format!("the model ALLOWS, authorize REFUSES ({said:?})")),
        (Ok(answers), Ok(_)) => answers,
    };
    let real = real.expect("both allow");

    // It must rest on one grant for each party, a widest one.
    // A proven owner needs none, and is on the record under that name.
    let mut rests: Vec<&str> = real.grants().iter().map(String::as_str).collect();
    let owner_asks = c.person_proven && c.person.as_deref() == Some(OWNER);
    if owner_asks != rests.contains(&OWNER) {
        return Err(format!("the record of the owner is wrong: it rests on {rests:?}"));
    }
    rests.retain(|id| *id != OWNER);
    rests.sort_unstable();
    let chosen = answers.iter().find(|a| {
        let mut ids: Vec<&str> = a.rests_on.iter().map(|(_, _, g)| g.id.as_str()).collect();
        ids.sort_unstable();
        ids == rests
    });
    let Some(chosen) = chosen else {
        let ok: Vec<Vec<&str>> = answers.iter().map(|a| a.rests_on.iter().map(|(_, _, g)| g.id.as_str()).collect()).collect();
        return Err(format!("it rests on {rests:?}, the model on one of {ok:?}"));
    };

    for row in table {
        let ours = may_touch_row(c, chosen, row);
        let theirs = real.conditions().iter().all(|(role, name)| row_mark(row, *role) == Some(*name));
        if ours != theirs {
            return Err(format!("a row: the model says {ours}, authorize says {theirs} by {:?}, for {row:?}", real.conditions()));
        }
    }
    for column in COLUMNS {
        let ours = may_touch_column(c, chosen, column);
        if ours != real.column(column) {
            return Err(format!("column {column}: the model says {ours}, authorize says {}", !ours));
        }
    }

    // A new row is marked with those proven, and a claim is only on the record.
    let person = c.person.as_deref();
    let (proven, said) = if c.person_proven { (person, None) } else { (None, person) };
    let marks = [(Role::Person, proven), (Role::Worker, c.worker.as_deref()), (Role::App, c.app.as_deref())];
    for (role, want) in marks {
        if real.mark(role) != want {
            return Err(format!("a new row's {role:?} mark is {:?}, the model says {want:?}", real.mark(role)));
        }
    }
    if real.claimed() != said {
        return Err(format!("claimed is {:?}, the model says {said:?}", real.claimed()));
    }
    if real.artifact() != &k.artifact || real.verb() != k.verb {
        return Err("it answers for another artifact or verb".into());
    }
    Ok(true)
}

/// Which of the situations that matter this case is in.
fn situations(k: &Case) -> Vec<&'static str> {
    let c = &k.caller;
    let live = |g: &&Grant| g.verbs.contains(&k.verb) && !over(g.until, NOW);
    let held = |p: &str| k.grants.iter().filter(live).filter(|g| g.principal == p).count();
    let mut s = Vec::new();
    let named = [c.person.as_deref(), c.worker.as_deref(), c.app.as_deref()];
    if c.worker.is_some() && c.person.is_some() && !c.person_proven {
        s.push("a worker's claim");
        if c.person.as_deref() == Some(OWNER) {
            s.push("a worker claiming the owner");
        }
    }
    if c.worker.is_none() && c.person.is_some() && !c.person_proven {
        s.push("an unproven person, no worker");
    }
    if c.worker.is_none() && c.app.is_some() && !(c.person.is_some() && c.person_proven) {
        s.push("an app with nobody proven");
    }
    if c.tokens.iter().any(|t| t.rows == Rows::Own) {
        s.push("a token for own rows");
    }
    if c.worker.is_some() && !(c.person.is_some() && c.person_proven) {
        s.push("a worker with nobody proven");
        if k.grants.iter().filter(live).any(|g| Some(&g.principal) == c.worker.as_ref() && g.alone) {
            s.push("a worker with an `alone` grant and nobody proven");
        }
    }
    if c.tokens.len() > 1 {
        s.push("a token made from a token");
    }
    if k.revoked.as_ref().is_some_and(|g| named.contains(&Some(g.principal.as_str()))) {
        s.push("a token older than a revoke");
    }
    if k.grants.iter().any(|g| over(g.until, NOW) && named.contains(&Some(g.principal.as_str()))) {
        s.push("an expired grant");
    }
    if named.iter().flatten().any(|p| held(p) > 1) {
        s.push("two grants to one principal");
    }
    if c.person.as_deref().is_some_and(|p| p != OWNER && held(p) == 0 && c.also.iter().all(|a| held(a) == 0)) {
        s.push("no person grant");
    }
    if c.worker.as_deref().is_some_and(|p| held(p) == 0) {
        s.push("no worker grant");
    }
    if c.app.as_deref().is_some_and(|p| held(p) == 0) {
        s.push("no app grant");
    }
    s
}

const SITUATIONS: [&str; 14] = [
    "a worker's claim",
    "a worker claiming the owner",
    "an unproven person, no worker",
    "an app with nobody proven",
    "a token for own rows",
    "a worker with nobody proven",
    "a worker with an `alone` grant and nobody proven",
    "a token made from a token",
    "a token older than a revoke",
    "an expired grant",
    "two grants to one principal",
    "no person grant",
    "no worker grant",
    "no app grant",
];

fn env(name: &str, or: u64) -> u64 {
    match std::env::var(name) {
        Err(_) => or,
        Ok(v) => v.trim().replace('_', "").parse().unwrap_or_else(|_| panic!("{name}={v} is not a number")),
    }
}

#[test]
fn authorize_agrees_with_the_model() {
    let cases = env("AMUX_MODEL_CASES", 20_000);
    let seed = env("AMUX_MODEL_SEED", 20_261_225);
    assert!(cases >= 1_000, "{cases} cases are too few to say anything");
    let mut r = Rng(seed);
    let table = every_row();
    let (mut allowed, mut refused, mut differ) = (0u64, 0u64, 0u64);
    let mut seen: BTreeMap<&str, u64> = BTreeMap::new();
    let mut kinds: BTreeMap<String, u64> = BTreeMap::new();
    for n in 0..cases {
        let k = case(&mut r);
        for s in situations(&k) {
            *seen.entry(s).or_default() += 1;
        }
        match compare(&k, &table) {
            Ok(true) => allowed += 1,
            Ok(false) => refused += 1,
            Err(how) => {
                differ += 1;
                // The first words say which kind of difference it is.
                let kind = how.split_whitespace().take(5).collect::<Vec<_>>().join(" ");
                let times = kinds.entry(kind).or_default();
                *times += 1;
                if *times <= 2 {
                    println!("DIFFER case {n} (seed {seed}): {how}\n  verb {:?}, now {NOW}\n  {:?}\n  grants {:#?}", k.verb, k.caller, k.grants);
                }
            }
        }
    }
    println!("access model: compared {cases} cases (seed {seed}): {allowed} allowed, {refused} refused, {differ} differ");
    for s in SITUATIONS {
        println!("  {:>8}  {s}", seen.get(s).copied().unwrap_or(0));
    }
    for (kind, times) in &kinds {
        println!("  differ {times} times: {kind}");
    }
    assert_eq!(differ, 0, "authorize and the model differ in {differ} of {cases} cases, first ones above");
    assert!(allowed * 20 >= cases, "only {allowed} of {cases} allowed: under 5%, so allowing is not tested");
    assert!(refused * 20 >= cases, "only {refused} of {cases} refused: under 5%, so refusing is not tested");
    for s in SITUATIONS {
        assert!(seen.contains_key(s), "no case had {s}");
    }
}

/// A worker or an app that is part of the request without a real name is refused, never passed over.
#[test]
fn a_party_without_a_real_name_is_refused() {
    let artifact = Artifact { id: "a_1".into(), kind: Kind::Table };
    let mut wrong = 0;
    for name in ["", "anonymous"] {
        for is_app in [true, false] {
            let mut c = Caller { person: Some(OWNER.into()), person_proven: true, ..Caller::default() };
            *(if is_app { &mut c.app } else { &mut c.worker }) = Some(name.into());
            assert!(model(&c, &artifact, &[], Verb::Read, NOW).is_err());
            if let Ok(a) = authorize(&c, &artifact, &[], Verb::Read, NOW) {
                println!("ALLOWED with no grant: {c:?} rests on {:?}, conditions {:?}", a.grants(), a.conditions());
                wrong += 1;
            }
        }
    }
    assert_eq!(wrong, 0, "{wrong} of 4 allowed with no grant for the app or worker");
}

/// Reading only the grants of [`Caller::concerned`] never changes the answer, which is what lets a store
/// leave the others unread.
#[test]
fn the_grants_of_those_concerned_are_enough() {
    let artifact = Artifact { id: "a_1".into(), kind: Kind::Table };
    let grant = |id: &str, p: &str, rows, alone| Grant { id: id.into(), principal: p.into(), verbs: [Verb::Read].into(), rows, columns: None, until: None, alone };
    let all = vec![
        grant("g1", "person:ann@x", Rows::Own, false), grant("g2", "members", Rows::All, false), grant("g3", "worker:mia", Rows::All, true),
        grant("g4", "app:repairs", Rows::Own, false), grant("g5", "person:bob@x", Rows::All, false), grant("g6", "worker:leo", Rows::All, false),
    ];
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let (mut yes, mut no) = (0, 0);
    for person in ["", OWNER, "person:ann@x", "person:cat@x"] {
        for worker in ["", "worker:mia", "worker:leo", "worker:zed"] {
            for app in ["", "app:repairs", "app:other"] {
                for (proven, also) in [(true, vec![]), (false, vec![]), (true, vec!["members".to_string()])] {
                    let c = Caller { person: some(person), person_proven: proven && !person.is_empty(), also, worker: some(worker), app: some(app), ..Caller::default() };
                    let few: Vec<Grant> = all.iter().filter(|g| c.concerned().contains(g.principal.as_str())).cloned().collect();
                    let (a, b) = (authorize(&c, &artifact, &all, Verb::Read, NOW), authorize(&c, &artifact, &few, Verb::Read, NOW));
                    assert_eq!(a, b, "{c:?}");
                    if a.is_ok() { yes += 1 } else { no += 1 }
                }
            }
        }
    }
    assert!(yes > 10 && no > 10, "{yes} allowed, {no} refused");
}

/// Every verb is its own right, for a worker's definition as for a table: holding all the others does not
/// give it, and holding it gives none of them.
#[test]
fn no_verb_stands_in_for_another() {
    let who = Caller { person: Some("person:ann@x".into()), person_proven: true, ..Caller::default() };
    let mut asked = 0;
    for kind in Kind::ALL {
        let artifact = Artifact { id: "a_1".into(), kind };
        for held in Verb::ALL {
            for (verbs, has) in [(BTreeSet::from([held]), true), (Verb::ALL.into_iter().filter(|v| *v != held).collect(), false)] {
                let g = [Grant { id: "g".into(), principal: "person:ann@x".into(), verbs, rows: Rows::All, columns: None, until: None, alone: false }];
                for v in Verb::ALL {
                    let want = (v == held) == has;
                    assert_eq!(authorize(&who, &artifact, &g, v, NOW).is_ok(), want, "{kind:?} {v:?} with {:?}", g[0].verbs);
                    assert_eq!(model(&who, &artifact, &g, v, NOW).is_ok(), want, "the model: {kind:?} {v:?}");
                    asked += 1;
                }
            }
        }
    }
    assert_eq!(asked, Kind::ALL.len() * Verb::ALL.len() * Verb::ALL.len() * 2);
}
