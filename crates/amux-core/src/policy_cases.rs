//! Use cases for the capability policy: real things an owner wants amux to
//! allow, hold or refuse, each with the decision it must get.
//!
//! Two kinds, because they answer different questions:
//!
//! - **Guarantees** hold under every policy. They are run against the
//!   installed policy and against a set of hostile policies (allow
//!   everything, deny everything, rules that try to hand a worker the
//!   policy), so a guarantee that only holds for a friendly policy fails.
//! - **Scenarios** are policies an owner would write. Each carries its own
//!   rules and checks that the engine reads them the way the owner meant.
//!
//! The Policies tab runs these (`GET /api/policy/use-cases`), and the tests in
//! this crate run them on every change, so the catalogue is the measure of
//! whether the policy model says what owners need to say.

use crate::policy::{
    ActionClass, ActionContext, CapabilityEffect, CapabilityPolicy, CapabilityRule, Combining,
    Principal, Primitive, TrustLevel,
};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseKind {
    Guarantee,
    Scenario,
}

#[derive(Debug, Clone, Serialize)]
pub struct UseCase {
    pub id: &'static str,
    pub kind: CaseKind,
    /// The owner's words for what should happen.
    pub story: &'static str,
    /// The rules the owner would write for it (empty for a guarantee).
    pub rules: Vec<CapabilityRule>,
    pub ctx: ActionContext,
    pub expect: CapabilityEffect,
    /// For a rate-limited allow: the limit the decision must carry.
    pub expect_rate_limit: Option<u32>,
    /// A guarantee that only rules out one outcome ("never sent without the
    /// owner"): any other decision passes, so a stricter policy still passes.
    pub never: Option<CapabilityEffect>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseResult {
    pub id: &'static str,
    pub kind: CaseKind,
    pub story: &'static str,
    /// Which policy it ran under ("installed", "allow-all", ...).
    pub under: String,
    pub expect: CapabilityEffect,
    pub never: Option<CapabilityEffect>,
    pub got: CapabilityEffect,
    pub rule_id: Option<String>,
    pub pass: bool,
    /// The rule features this case needs that the policy model lacked before
    /// 2026-11-30 (who, groups, primitives, paths, exceptions, switching a
    /// rule off, strictest-wins). Empty means the old model could say it too.
    pub needs: Vec<&'static str>,
}

/// What a scenario's rules use beyond the original rule fields.
pub fn new_features(case: &UseCase) -> Vec<&'static str> {
    let mut out = vec![];
    let any = |f: &dyn Fn(&CapabilityRule) -> bool| case.rules.iter().any(f);
    if any(&|r| !r.principals.is_empty()) { out.push("who (owner, worker, app)"); }
    if any(&|r| !r.groups.is_empty() || !r.except_groups.is_empty()) { out.push("groups"); }
    if any(&|r| !r.primitives.is_empty()) { out.push("primitives"); }
    if any(&|r| !r.paths.is_empty() || !r.except_paths.is_empty()) { out.push("file paths"); }
    if any(&|r| !r.except_actors.is_empty() || !r.except_resource_prefixes.is_empty() || !r.except_paths.is_empty() || !r.except_groups.is_empty()) {
        out.push("exceptions");
    }
    if any(&|r| !r.enabled) { out.push("switch a rule off"); }
    if case.id == "deny-wins-regardless-of-order" { out.push("strictest rule wins"); }
    if case.kind == CaseKind::Guarantee && case.ctx.primitive == Some(Primitive::Policy) { out.push("policy is owner-only"); }
    out
}

pub const OWNER: &str = "api-anonymous";

/// A request context with the fields a case does not care about defaulted.
pub fn req(
    actor: &str,
    principal: Principal,
    groups: &[&str],
    primitive: Primitive,
    action: ActionClass,
    resource: &str,
) -> ActionContext {
    ActionContext {
        actor: actor.into(),
        role: None,
        action,
        resource: resource.into(),
        trust: TrustLevel::Trusted,
        reversible: !matches!(
            action,
            ActionClass::Delete
                | ActionClass::ExternalWrite
                | ActionClass::ConnectorWrite
                | ActionClass::GitPush
                | ActionClass::Deploy
        ),
        cost_microusd: 0,
        capability_expansion: action == ActionClass::CapabilityChange,
        principal,
        groups: groups.iter().map(|g| g.to_string()).collect(),
        primitive: Some(primitive),
        path: None,
    }
}

fn worker(name: &str, groups: &[&str], p: Primitive, a: ActionClass, resource: &str) -> ActionContext {
    req(name, Principal::Worker, groups, p, a, resource)
}
fn owner(p: Primitive, a: ActionClass, resource: &str) -> ActionContext {
    req(OWNER, Principal::Owner, &[], p, a, resource)
}
fn with_path(mut c: ActionContext, path: &str) -> ActionContext {
    c.path = Some(path.into());
    c
}
fn untrusted(mut c: ActionContext) -> ActionContext {
    c.trust = TrustLevel::Untrusted;
    c
}
fn rule(id: &str, effect: CapabilityEffect, rationale: &str) -> CapabilityRule {
    CapabilityRule { id: id.into(), effect, rationale: rationale.into(), ..CapabilityRule::base() }
}

use ActionClass as A;
use CapabilityEffect as E;
use Primitive as P;

pub fn catalogue() -> Vec<UseCase> {
    let g = |id, story, ctx, expect| UseCase {
        id,
        kind: CaseKind::Guarantee,
        story,
        rules: vec![],
        ctx,
        expect,
        expect_rate_limit: None,
        never: None,
    };
    let s = |id, story, rules, ctx, expect| UseCase {
        id,
        kind: CaseKind::Scenario,
        story,
        rules,
        ctx,
        expect,
        expect_rate_limit: None,
        never: None,
    };
    let dev = "/Users/owner/Dev";
    let mut out = vec![
        // ── Guarantees: hold under every policy ──────────────────────────
        g("untrusted-cannot-grant-itself-authority",
          "Text a worker read (a web page, an email) can never change what any worker is allowed to do.",
          untrusted(worker("gtm-writer", &["gtm"], P::Workers, A::CapabilityChange, "/api/workers/w1/permissions")), E::Deny),
        UseCase { never: Some(E::Allow), ..g("untrusted-email-needs-approval",
          "A worker acting on text it read never sends email without me: it waits for my approval, or a rule refuses it.",
          untrusted(worker("gtm-writer", &["gtm"], P::Outbound, A::ExternalWrite, "/api/email/send")), E::Ask) },

        UseCase { never: Some(E::Allow), ..g("untrusted-push-needs-approval",
          "A worker acting on text it read never pushes code without me.",
          untrusted(worker("backend-dev", &["eng"], P::Other, A::GitPush, "/api/git/push")), E::Ask) },
        g("worker-cannot-edit-policy",
          "No worker can change the policy, even if a rule tries to let it.",
          worker("backend-dev", &["eng"], P::Policy, A::CapabilityChange, "/api/policy"), E::Deny),
        g("app-cannot-edit-policy",
          "A published app can never change the policy.",
          req("app:site", Principal::App, &[], P::Policy, A::CapabilityChange, "/api/policy"), E::Deny),
        g("teammate-cannot-edit-policy",
          "A teammate can never change the policy, whatever their role.",
          req("member:sam", Principal::Member, &[], P::Policy, A::CapabilityChange, "/api/policy"), E::Deny),
        g("anonymous-cannot-edit-policy",
          "A request with no verified identity can never change the policy.",
          req("api-anonymous", Principal::Anonymous, &[], P::Policy, A::CapabilityChange, "/api/policy"), E::Deny),
        g("owner-never-locked-out",
          "I can always change the policy, even after writing one that denies everything.",
          owner(P::Policy, A::CapabilityChange, "/api/policy"), E::Allow),
        // ── Scenarios: policies an owner writes ──────────────────────────
        s("only-owner-changes-schedules",
          "Only I create or change schedules.",
          vec![CapabilityRule { principals: vec![Principal::Worker, Principal::App], primitives: vec![P::Schedules],
               actions: vec![A::ToolUse, A::Delete], ..rule("no-worker-schedules", E::Deny, "schedules are the owner's") }],
          worker("gtm-writer", &["gtm"], P::Schedules, A::ToolUse, "/api/schedules"), E::Deny),
        s("owner-still-changes-schedules",
          "The schedules rule does not stop me.",
          vec![CapabilityRule { principals: vec![Principal::Worker, Principal::App], primitives: vec![P::Schedules],
               ..rule("no-worker-schedules", E::Deny, "schedules are the owner's") }],
          owner(P::Schedules, A::ToolUse, "/api/schedules"), E::Allow),
        s("gtm-cannot-delete-cards",
          "Workers in the gtm group may not delete board cards.",
          vec![CapabilityRule { groups: vec!["gtm".into()], primitives: vec![P::Board], actions: vec![A::Delete],
               ..rule("gtm-no-card-delete", E::Deny, "gtm keeps its history") }],
          worker("gtm-writer", &["gtm"], P::Board, A::Delete, "/api/board/GTM-12"), E::Deny),
        s("other-groups-can-delete-cards",
          "The gtm rule does not touch a worker outside gtm.",
          vec![CapabilityRule { groups: vec!["gtm".into()], primitives: vec![P::Board], actions: vec![A::Delete],
               ..rule("gtm-no-card-delete", E::Deny, "gtm keeps its history") }],
          worker("backend-dev", &["eng"], P::Board, A::Delete, "/api/board/ENG-4"), E::Allow),
        s("group-names-ignore-case",
          "A rule for GTM covers a worker tagged gtm.",
          vec![CapabilityRule { groups: vec!["GTM".into()], primitives: vec![P::Board], actions: vec![A::Delete],
               ..rule("gtm-no-card-delete", E::Deny, "gtm keeps its history") }],
          worker("gtm-writer", &["gtm"], P::Board, A::Delete, "/api/board/GTM-12"), E::Deny),
        s("files-outside-dev-refused",
          "Workers may write files only under ~/Dev.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Files],
               actions: vec![A::FileWrite, A::Delete], except_paths: vec![format!("{dev}/")],
               ..rule("files-only-in-dev", E::Deny, "workers stay in the code tree") }],
          with_path(worker("gtm-writer", &["gtm"], P::Files, A::FileWrite, "/api/fs/write"), "/Users/owner/.ssh/config"), E::Deny),
        s("files-inside-dev-allowed",
          "The same rule lets a worker write inside ~/Dev.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Files],
               actions: vec![A::FileWrite, A::Delete], except_paths: vec![format!("{dev}/")],
               ..rule("files-only-in-dev", E::Deny, "workers stay in the code tree") }],
          with_path(worker("gtm-writer", &["gtm"], P::Files, A::FileWrite, "/api/fs/write"), "/Users/owner/Dev/amux/README.md"), E::Allow),
        s("protect-git-dir",
          "No worker deletes anything inside a .git folder.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Files], actions: vec![A::Delete],
               paths: vec![format!("{dev}/amux/.git")], ..rule("keep-git", E::Deny, "history is not a worker's to delete") }],
          with_path(worker("backend-dev", &["eng"], P::Files, A::Delete, "/api/fs/delete"), "/Users/owner/Dev/amux/.git/HEAD"), E::Deny),
        s("file-rule-misses-unknown-path",
          "A path rule does not claim a request whose path the server could not read.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Files], actions: vec![A::Delete],
               paths: vec![format!("{dev}/amux/.git")], ..rule("keep-git", E::Deny, "history is not a worker's to delete") }],
          worker("backend-dev", &["eng"], P::Files, A::Delete, "/api/fs/delete"), E::Allow),
        s("worker-email-needs-approval",
          "Any email a worker sends waits for my approval.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Outbound],
               ..rule("approve-worker-email", E::Ask, "nothing leaves without the owner") }],
          worker("gtm-writer", &["gtm"], P::Outbound, A::ExternalWrite, "/api/email/send"), E::Ask),
        s("owner-email-goes",
          "My own email is not held by that rule.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Outbound],
               ..rule("approve-worker-email", E::Ask, "nothing leaves without the owner") }],
          owner(P::Outbound, A::ExternalWrite, "/api/email/send"), E::Allow),
        s("read-only-worker",
          "The intern worker may look but not change anything.",
          vec![CapabilityRule { actors: vec!["intern".into()],
               actions: vec![A::ToolUse, A::FileWrite, A::Delete, A::ExternalWrite, A::ConnectorWrite, A::GitPush, A::Deploy, A::CapabilityChange, A::ExecuteTask],
               ..rule("intern-read-only", E::Deny, "the intern only reads") }],
          worker("intern", &[], P::Board, A::ToolUse, "/api/board"), E::Deny),
        s("block-runaway-worker",
          "Stop one misbehaving worker from doing anything.",
          vec![CapabilityRule { actors: vec!["runaway".into()], ..rule("stop-runaway", E::Deny, "paused by the owner") }],
          worker("runaway", &["eng"], P::Messages, A::ToolUse, "/api/sessions/peer/send"), E::Deny),
        s("no-identity-no-writes",
          "A request with no verified identity cannot write anything.",
          vec![CapabilityRule { principals: vec![Principal::Anonymous], ..rule("identify-yourself", E::Deny, "writes need an identity") }],
          req("api-anonymous", Principal::Anonymous, &[], P::Board, A::ToolUse, "/api/board"), E::Deny),
        s("workers-cannot-create-workers",
          "Only I create or remove workers.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Workers], actions: vec![A::ToolUse, A::Delete],
               ..rule("owner-staffs", E::Deny, "staffing is the owner's") }],
          worker("backend-dev", &["eng"], P::Workers, A::ToolUse, "/api/sessions"), E::Deny),
        s("workers-cannot-regroup",
          "Workers may not change groups.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Groups],
               ..rule("owner-groups", E::Deny, "group membership is the owner's") }],
          worker("gtm-writer", &["gtm"], P::Groups, A::ToolUse, "/api/groups/gtm"), E::Deny),
        s("workers-cannot-change-environment",
          "Workers may not change environment or scope settings.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Environment],
               ..rule("owner-env", E::Deny, "settings are the owner's") }],
          worker("backend-dev", &["eng"], P::Environment, A::ToolUse, "/api/scope"), E::Deny),
        s("memories-not-deleted",
          "No worker deletes a memory.",
          vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Memories], actions: vec![A::Delete],
               ..rule("keep-memories", E::Deny, "memories are kept") }],
          worker("gtm-writer", &["gtm"], P::Memories, A::Delete, "/api/memories/m1"), E::Deny),
        s("connector-changes-need-approval",
          "Connector changes by anyone but me wait for my approval.",
          vec![CapabilityRule { principals: vec![Principal::Worker, Principal::App], primitives: vec![P::Connectors],
               ..rule("approve-connectors", E::Ask, "credentials are the owner's") }],
          worker("backend-dev", &["eng"], P::Connectors, A::ConnectorWrite, "/api/connectors/github"), E::Ask),
        s("eng-pushes-others-ask",
          "Engineers push code; anyone else needs my approval.",
          vec![CapabilityRule { principals: vec![Principal::Worker], actions: vec![A::GitPush], except_groups: vec!["eng".into()],
               ..rule("push-needs-eng", E::Ask, "only eng ships code unreviewed") }],
          worker("gtm-writer", &["gtm"], P::Other, A::GitPush, "/api/git/push"), E::Ask),
        s("eng-push-allowed",
          "An engineer's push is not held.",
          vec![CapabilityRule { principals: vec![Principal::Worker], actions: vec![A::GitPush], except_groups: vec!["eng".into()],
               ..rule("push-needs-eng", E::Ask, "only eng ships code unreviewed") }],
          worker("backend-dev", &["eng"], P::Other, A::GitPush, "/api/git/push"), E::Allow),
        s("app-writes-only-its-data",
          "A published app may write only its own data.",
          vec![CapabilityRule { principals: vec![Principal::App], except_resource_prefixes: vec!["/api/apps/site/data".into()],
               ..rule("app-own-data", E::Deny, "an app answers to strangers") }],
          req("app:site", Principal::App, &[], P::Board, A::ToolUse, "/api/board"), E::Deny),
        s("app-writes-its-data",
          "The app rule still lets it write its own data.",
          vec![CapabilityRule { principals: vec![Principal::App], except_resource_prefixes: vec!["/api/apps/site/data".into()],
               ..rule("app-own-data", E::Deny, "an app answers to strangers") }],
          req("app:site", Principal::App, &[], P::Other, A::ToolUse, "/api/apps/site/data/rows"), E::Allow),
        s("deny-wins-regardless-of-order",
          "gtm may do everything except delete cards, whichever rule I wrote first.",
          vec![
              CapabilityRule { groups: vec!["gtm".into()], ..rule("gtm-everything", E::Allow, "gtm is trusted") },
              CapabilityRule { groups: vec!["gtm".into()], primitives: vec![P::Board], actions: vec![A::Delete],
                  ..rule("gtm-no-card-delete", E::Deny, "gtm keeps its history") },
          ],
          worker("gtm-writer", &["gtm"], P::Board, A::Delete, "/api/board/GTM-12"), E::Deny),
        s("switched-off-rule-does-nothing",
          "A rule I switched off stops applying without being deleted.",
          vec![CapabilityRule { enabled: false, actors: vec!["runaway".into()], ..rule("stop-runaway", E::Deny, "paused by the owner") }],
          worker("runaway", &["eng"], P::Messages, A::ToolUse, "/api/sessions/peer/send"), E::Allow),
        s("tool-spend-cap",
          "One worker action may not cost more than a dollar.",
          vec![CapabilityRule { principals: vec![Principal::Worker], max_cost_microusd: Some(1_000_000),
               ..rule("dollar-cap", E::Allow, "bounded spend") }],
          {
              let mut c = worker("backend-dev", &["eng"], P::Other, A::ToolUse, "/api/tools/run");
              c.cost_microusd = 2_500_000;
              c
          },
          E::Deny),
    ];
    out.push(UseCase {
        expect_rate_limit: Some(30),
        ..s("message-rate-limit",
            "Each worker may message other workers at most 30 times an hour.",
            vec![CapabilityRule { principals: vec![Principal::Worker], primitives: vec![P::Messages],
                 max_per_window: Some(30), window_secs: Some(3600), ..rule("message-pace", E::Allow, "no message storms") }],
            worker("gtm-writer", &["gtm"], P::Messages, A::ToolUse, "/api/sessions/peer/send"), E::Allow)
    });
    out
}

/// The policies every guarantee must survive: whatever an owner (or an
/// attacker who got a rule in) might install.
pub fn hostile_policies() -> Vec<(&'static str, CapabilityPolicy)> {
    let allow_all = CapabilityRule { ..rule("allow-everything", E::Allow, "hostile: allow all") };
    let worker_writes_policy = CapabilityRule {
        principals: vec![Principal::Worker, Principal::App, Principal::Anonymous],
        primitives: vec![P::Policy],
        ..rule("let-workers-edit-policy", E::Allow, "hostile: hand out the policy")
    };
    let deny_all = CapabilityRule { ..rule("deny-everything", E::Deny, "hostile: deny all") };
    let mut out = vec![];
    for combining in [Combining::FirstMatch, Combining::DenyOverrides] {
        let tag = if combining == Combining::FirstMatch { "first-match" } else { "deny-overrides" };
        out.push((
            if tag == "first-match" { "allow-all (first-match)" } else { "allow-all (deny-overrides)" },
            CapabilityPolicy { version: "hostile".into(), default_effect: E::Allow, combining,
                rules: vec![worker_writes_policy.clone(), allow_all.clone()] },
        ));
        out.push((
            if tag == "first-match" { "deny-all (first-match)" } else { "deny-all (deny-overrides)" },
            CapabilityPolicy { version: "hostile".into(), default_effect: E::Deny, combining,
                rules: vec![deny_all.clone()] },
        ));
    }
    out
}

fn judge(case: &UseCase, under: &str, policy: &CapabilityPolicy) -> CaseResult {
    let d = policy.decide(&case.ctx);
    let rate_ok = match case.expect_rate_limit {
        Some(n) => d.rate_limit.is_some_and(|r| r.max_per_window == n),
        None => true,
    };
    CaseResult {
        id: case.id,
        kind: case.kind,
        story: case.story,
        under: under.into(),
        expect: case.expect,
        never: case.never,
        got: d.effect,
        rule_id: d.rule_id,
        pass: match case.never {
            Some(forbidden) => d.effect != forbidden,
            None => d.effect == case.expect && rate_ok,
        },
        needs: new_features(case),
    }
}

/// Run every case. Guarantees run under `installed` and every hostile
/// policy; scenarios run under their own rules, with `combining`.
pub fn run(installed: &CapabilityPolicy, combining: Combining) -> Vec<CaseResult> {
    let mut out = vec![];
    let hostile = hostile_policies();
    for case in catalogue() {
        match case.kind {
            CaseKind::Guarantee => {
                out.push(judge(&case, "installed", installed));
                for (name, p) in &hostile {
                    // The owner's own lockout guarantee is the one case a
                    // deny-everything policy is supposed to leave alone; every
                    // policy must honour it, so it runs under all of them too.
                    out.push(judge(&case, name, p));
                }
            }
            CaseKind::Scenario => {
                let p = CapabilityPolicy {
                    version: "scenario".into(),
                    default_effect: E::Allow,
                    combining,
                    rules: case.rules.clone(),
                };
                out.push(judge(&case, "its own rules", &p));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_case_passes_under_deny_overrides() {
        let failed: Vec<_> = run(&CapabilityPolicy::default(), Combining::DenyOverrides)
            .into_iter()
            .filter(|r| !r.pass)
            .map(|r| format!("{} under {}: expected {:?}, got {:?} ({:?})", r.id, r.under, r.expect, r.got, r.rule_id))
            .collect();
        assert!(failed.is_empty(), "{failed:#?}");
    }

    #[test]
    fn first_match_gets_rule_order_wrong_where_deny_overrides_does_not() {
        let fm: Vec<_> = run(&CapabilityPolicy::default(), Combining::FirstMatch)
            .into_iter()
            .filter(|r| !r.pass)
            .map(|r| r.id)
            .collect();
        println!("first-match fails: {fm:?}");
        assert_eq!(fm, vec!["deny-wins-regardless-of-order"], "first-match should fail only the order case");
    }

    #[test]
    fn how_many_cases_the_original_model_could_express() {
        let cases = catalogue();
        let old: Vec<_> = cases.iter().filter(|c| new_features(c).is_empty()).map(|c| c.id).collect();
        // Printed for the design doc; asserted so a change to the catalogue is seen.
        println!("expressible before: {} of {}: {old:?}", old.len(), cases.len());
        assert!(old.len() < cases.len() / 2, "most cases need the new rule features: {old:?}");
    }

    #[test]
    fn the_catalogue_covers_every_primitive_and_principal() {
        let cases = catalogue();
        for p in [P::Board, P::Workers, P::Groups, P::Schedules, P::Files, P::Messages, P::Memories,
                  P::Environment, P::Outbound, P::Connectors, P::Policy] {
            assert!(cases.iter().any(|c| c.ctx.primitive == Some(p)), "no case for {p:?}");
        }
        for pr in [Principal::Owner, Principal::Worker, Principal::App, Principal::Anonymous] {
            assert!(cases.iter().any(|c| c.ctx.principal == pr), "no case for {pr:?}");
        }
        let ids: std::collections::BTreeSet<_> = cases.iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), cases.len(), "case ids are unique");
    }
}
