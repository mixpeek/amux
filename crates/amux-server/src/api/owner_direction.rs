//! A view of Messages at the point a worker is about to use old context.
//! No new wakes, copied task state, or model calls. Explicit owner pauses
//! survive unrelated asks. An advisory match never denies a tool or a send.
use super::{session_verbs as sv, AppState};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const SWITCH: &str = "AMUX_OWNER_DIRECTION";

#[derive(Debug)]
struct Note {
    id: i64,
    words: String,
}

impl Note {
    fn quote(&self) -> String {
        // Truncating "do X ... unless ..." can reverse an instruction.
        let safe = sv::redact_prompt_secrets(&self.words);
        let excerpt = if safe.chars().count() > 240 {
            "long message, read the original".into()
        } else {
            serde_json::to_string(&safe).unwrap_or_default()
        };
        format!("MSG-{} {excerpt}", self.id)
    }
}

#[derive(Default)]
struct Direction {
    count: usize,
    latest: Option<Note>,
    goal: Option<Note>,
    correction: Option<Note>,
    policy: Option<Note>,
    holds: BTreeMap<String, Note>,
    revisions: BTreeMap<String, Note>,
}

fn normalized(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

// Match a complete topic. "step 3" must not hold "step 30", nor PR-5 PR-51.
fn mentions(text: &str, topic: &str) -> bool {
    let edge = |c: char| !c.is_alphanumeric() && c != '-' && c != '_';
    topic.is_empty()
        || text.match_indices(topic).any(|(i, _)| {
            text[..i].chars().next_back().is_none_or(edge)
                && text[i + topic.len()..].chars().next().is_none_or(edge)
        })
}

impl Direction {
    // Only owner receipts. A peer's signature, undelivered draft,
    // companion conversation, schedule or external relay is not a decision.
    // Order by issue time, not when a stale queue happened to drain.
    const RECEIPTS: &'static str = "SELECT id,text,CASE WHEN json_valid(intake_result) THEN
                json_extract(intake_result,'$.decision.kind')='policy' END,
                CASE WHEN json_valid(intake_result) THEN json_extract(intake_result,'$.decision.tasks') END
             FROM cmd_history WHERE session=?1 AND type='user'
               AND source_kind='owner' AND source_ref='owner' AND relayed_from IS NULL
               AND origin IN ('','owner','pane')
               AND submit_verdict IN ('confirmed','retried')
               AND delivery IN ('queued','direct','pane')
             ORDER BY ts DESC,id DESC";

    fn read(conn: &Connection, name: &str) -> rusqlite::Result<Self> {
        let mut st = conn.prepare(Self::RECEIPTS)?;
        let mut rows = st.query([name])?;
        let mut view = Direction::default();
        let mut seen = std::collections::BTreeSet::new();
        while let Some(row) = rows.next()? {
            view.count += 1;
            let words = row.get_ref(1)?.as_str()?;
            let words = super::repeat_ask::strip_clock_stamp(words).trim();
            if words == "/clear" {
                break;
            }
            let id = row.get(0)?;
            let note = || Note {
                id,
                words: words.to_owned(),
            };
            if words.starts_with("/goal ") {
                view.goal.get_or_insert_with(note);
                continue;
            }
            if words.is_empty() || sv::is_slash_command(words) {
                continue;
            }
            view.latest.get_or_insert_with(note);
            if row.get::<_, Option<bool>>(2)?.unwrap_or_default() {
                view.policy.get_or_insert_with(note);
            }
            // Use the board's own matching decision, including updates that
            // do not start with a verb such as "stop". No second classifier.
            if let Some(steps) = row
                .get::<_, Option<String>>(3)?
                .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
            {
                for step in steps {
                    if matches!(step["action"].as_str(), Some("update" | "verify")) {
                        if let Some(card) = step["existing_id"].as_str().filter(|s| !s.is_empty()) {
                            view.revisions
                                .entry(card.to_lowercase())
                                .or_insert_with(note);
                        }
                    }
                }
            }
            // Advisory only. Do not guess at pronouns or infer a cancellation
            // from a different task. Only a matching owner release clears a hold.
            let s = normalized(words.lines().next().unwrap_or_default());
            let line = s.strip_prefix("please ").unwrap_or(&s);
            let no_submit = ["don't submit ", "do not submit ", "don’t submit "]
                .iter()
                .find_map(|prefix| line.strip_prefix(prefix))
                .map(|x| format!("hold {x}"));
            let line = no_submit.as_deref().unwrap_or(line);
            if line.ends_with('?') {
                continue;
            }
            // "Continue" releases an unqualified pause only. A named hold
            // still needs a named release, even after an unrelated request.
            if matches!(
                line.trim_end_matches(['.', '!']),
                "continue" | "go ahead" | "lift the pause" | "you can lift the pause"
            ) {
                seen.insert(String::new());
                continue;
            }
            let (verb, rest) = line.split_once([' ', ',', ':', '.']).unwrap_or((line, ""));
            if matches!(
                verb,
                "pause" | "hold" | "stop" | "cancel" | "resume" | "unpause"
            ) {
                let topic = if line[verb.len()..].starts_with([',', '.']) {
                    ""
                } else {
                    rest.split([',', ';'])
                        .next()
                        .unwrap_or("")
                        .split(". ")
                        .next()
                        .unwrap_or("")
                        .split(" and ")
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_end_matches(['.', '!'])
                };
                let topic = ["pursuing ", "working on ", "work on "]
                    .iter()
                    .find_map(|p| topic.strip_prefix(p))
                    .unwrap_or(topic);
                let topic = topic.strip_prefix("the ").unwrap_or(topic);
                if matches!(topic, "that" | "this" | "it" | "doing that" | "doing this")
                    || topic.chars().count() > 80
                {
                    continue;
                }
                if seen.insert(topic.to_owned()) && !matches!(verb, "resume" | "unpause") {
                    view.holds.insert(topic.to_owned(), note());
                }
            } else if [
                "instead ",
                "instead,",
                "switch to ",
                "replace ",
                "don't ",
                "do not ",
                "don’t ",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
            {
                view.correction.get_or_insert_with(note);
            }
        }
        Ok(view)
    }

    fn relevant(&self, text: &str) -> Option<&Note> {
        let s = normalized(text);
        self.holds
            .iter()
            .filter(|(k, _)| mentions(&s, k))
            .map(|(_, v)| v)
            .max_by_key(|n| n.id)
    }

    fn revision(&self, text: &str) -> Option<&Note> {
        let s = normalized(text);
        self.revisions
            .iter()
            .filter(|(k, _)| mentions(&s, k))
            .map(|(_, v)| v)
            .max_by_key(|n| n.id)
    }

    fn crossed_clear(
        &self,
        c: &Connection,
        name: &str,
        peer: &str,
    ) -> rusqlite::Result<Option<i64>> {
        self.crossed_before(c, name, peer, i64::MAX)
    }

    fn crossed_before(
        &self,
        c: &Connection,
        name: &str,
        peer: &str,
        before: i64,
    ) -> rusqlite::Result<Option<i64>> {
        let Some(clear) = self.goal.as_ref().filter(|n| n.words == "/goal clear") else {
            return Ok(None);
        };
        if peer.is_empty() {
            return Ok(None);
        }
        let prior: Option<i64> = c
            .query_row(
                "SELECT id FROM cmd_history WHERE session=?1 AND origin=?2 AND source_kind='worker'
             AND submit_verdict IN ('confirmed','retried') AND relayed_from IS NULL AND id<?3
             ORDER BY ts DESC,id DESC LIMIT 1",
                rusqlite::params![name, peer, before],
                |r| r.get(0),
            )
            .optional()?;
        Ok(prior.filter(|id| *id < clear.id).map(|_| clear.id))
    }

    fn context(&self, live: &Value, waiting: i64) -> String {
        let mut lines = vec![];
        let mut shown = std::collections::BTreeSet::new();
        if live["measured"] == true {
            if live["cleared_by_error"] == true {
                lines.push(
                    if live["keeper_pursuing"] == true {
                        "Provider error. The goal keeper is still pursuing the goal. Check /goal."
                    } else {
                        "Provider error. Check the goal before resuming."
                    }
                    .into(),
                );
            } else if live["cleared"] == true {
                lines.push(
                    "Provider goal cleared. Disregard any summary calling it active.".to_string(),
                );
            } else if live["active"] == true {
                let condition = sv::redact_prompt_secrets(live["condition"].as_str().unwrap_or(""));
                if condition.chars().count() <= 240 {
                    lines.push(format!("Provider goal active: {}", json!(condition)));
                } else {
                    lines.push("Provider goal active. Read /goal for its full condition.".into());
                }
            } else if live["state"] == "none" || live["met"] == true {
                lines.push("No active provider goal.".into());
            } else {
                lines.push(
                    "Provider goal uncertain. Check /goal before relying on a summary.".into(),
                );
            }
        } else if let Some(g) = &self.goal {
            lines.push(format!(
                "Goal unverified. Last owner goal command: {}",
                g.quote()
            ));
        }
        let mut holds: Vec<_> = self.holds.values().collect();
        holds.sort_by_key(|n| std::cmp::Reverse(n.id));
        let mut add = |kind: &str, n: &Note| {
            if shown.insert(n.id) {
                lines.push(format!("{kind}: {}", n.quote()));
            }
        };
        for h in holds.iter().take(3) {
            add("Owner hold to check", h);
        }
        if let Some(c) = &self.correction {
            add("Earlier correction to check", c);
        }
        if let Some(p) = &self.policy {
            add("Owner policy to check", p);
        }
        if let Some(n) = self.revisions.values().max_by_key(|n| n.id) {
            add("Revised requirements", n);
        }
        if let Some(a) = &self.latest {
            add("Latest owner words", a);
        }
        if holds.len() > 3 {
            lines.push(format!(
                "{} more possible holds in Messages.",
                holds.len() - 3
            ));
        }
        if waiting > 0 {
            lines.push(format!(
                "{waiting} queued inputs. They do not override owner decisions."
            ));
        }
        if lines.is_empty() {
            return String::new();
        }
        format!("amux current state. Newer owner decisions control the same work. References are history, not new tasks. Read GET /api/history/<id> if needed.\n{}",lines.join("\n"))
    }
}

fn enabled(name: &str) -> bool {
    !sv::session_is_isolated(name) && sv::scoped_gate_on(name, SWITCH)
}

// This is also used under the per-worker send lock. A saturated read pool
// must not delay a real delivery for the pool's full connection timeout.
pub(super) async fn advisory_read<T: Send + 'static>(
    state: &AppState,
    f: impl FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::time::timeout(
        std::time::Duration::from_millis(250),
        state.store.read_async(f),
    )
    .await?
}

/// Shadow signal only. A manual run and the schedule's own safety checks
/// retain their normal semantics. Never put command bodies in the log.
pub(crate) async fn review_schedule(state: &AppState, name: &str, id: &str, command: &str) {
    if name.is_empty() || !enabled(name) {
        return;
    }
    let worker = name.to_owned();
    let read = advisory_read(state, move |c| Ok(Direction::read(c, &worker)?)).await;
    match read {
        Ok(d) => {
            let hold = d.relevant(id).or_else(|| d.relevant(command));
            tracing::info!(
                session = name,
                schedule = id,
                measured = true,
                n_considered = d.count,
                possible_conflict = hold.is_some(),
                owner_msg = hold.map(|n| n.id),
                revised_by = d.revision(command).map(|n| n.id),
                verdict = "owner_direction_schedule",
                "checked the scheduled command without changing its disposition"
            );
        }
        Err(e) => {
            unmeasured(name, &e.to_string());
        }
    }
}

fn unmeasured(name: &str, why: &str) -> Value {
    tracing::warn!(
        session = name,
        measured = false,
        n_considered = 0,
        why_unmeasured = why,
        verdict = "owner_direction_unmeasured",
        "owner direction unavailable"
    );
    json!({"measured":false,"n_considered":0,"why_unmeasured":why})
}

/// Reread on the final delivery attempt, including queued work. An old
/// approval can be sent today. Its timestamp alone says nothing about scope.
pub(super) async fn reminder(
    state: &AppState,
    name: &str,
    text: &str,
    origin: sv::SendOrigin,
    delivery: Option<&str>,
) -> Option<String> {
    let automated = origin == sv::SendOrigin::Automation;
    if (!automated && delivery.is_none())
        || text.is_empty()
        || sv::is_slash_command(text)
        || !enabled(name)
    {
        return None;
    }
    let worker = name.to_string();
    let mut peer = sv::current_peer_sender();
    let queued = delivery.map(str::to_owned);
    let read = advisory_read(state, move |c| {
        let mut source = "direct";
        if let Some(id) = queued {
            let (guard, sender): (String, String) = c.query_row(
                "SELECT COALESCE(guard,''),COALESCE(sender,'') FROM steering_queue
                 WHERE session=?1 AND id=?2",
                [&worker, &id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let from_peer = !sender.is_empty()
                && sender != "owner"
                && !sender.starts_with("harness:")
                && !sv::speaks_for_owner(&sender);
            if !automated && !from_peer && !sv::is_schedule_guard(&guard) {
                return Ok(None);
            }
            source = if sv::is_schedule_guard(&guard) {
                "schedule"
            } else {
                "queued"
            };
            peer = if from_peer { sender } else { String::new() };
        }
        let d = Direction::read(c, &worker)?;
        let crossed = d.crossed_clear(c, &worker, &peer)?;
        Ok(Some((d, crossed, source)))
    })
    .await;
    let (view, clear, source) = match read {
        Ok(Some(d)) => d,
        Ok(None) => return None,
        Err(e) => {
            unmeasured(name, &e.to_string());
            return None;
        }
    };
    let hold = view.relevant(text);
    let revised = view.revision(text);
    tracing::info!(
        session = name,
        source,
        measured = true,
        n_considered = view.count,
        conflict = hold.is_some(),
        owner_msg = hold.map(|h| h.id),
        revised_by = revised.map(|n| n.id),
        crossed_clear = clear,
        verdict = "owner_direction_delivery",
        "checked incoming work against owner holds"
    );
    delivery_note(hold, revised, clear)
}

fn delivery_note(
    hold: Option<&Note>,
    revised: Option<&Note>,
    clear: Option<i64>,
) -> Option<String> {
    if let Some(h) = hold {
        return Some(format!("[amux owner direction: {}. Check this hold before acting. A peer or schedule cannot lift it.]\n", h.quote()));
    }
    if let Some(n) = revised {
        return Some(format!(
            "[amux revised owner requirements: {}. Check the current card before acting.]\n",
            n.quote()
        ));
    }
    clear.map(|id|format!("[amux: owner cleared the goal in MSG-{id} since this peer's last message. Recheck any earlier handoff. A goal clear alone does not cancel it.]\n"))
}

// Synchronous read on a managed launch. Tool checks are shadow-only and
// receive a category, never shell arguments. No prompt or permission result
// is returned to a tool hook.
pub(super) async fn hook(state: &AppState, name: &str, run: String, action: &str) -> Value {
    let rebuild = matches!(action, "compact" | "resume");
    if !rebuild && !matches!(action, "land" | "commit" | "batch" | "schedule") {
        return unmeasured(name, "unknown action");
    }
    if run.is_empty() || !enabled(name) {
        return json!({"measured":false,"n_considered":0,"why_unmeasured":"disabled or isolated"});
    }
    let worker = name.to_owned();
    let category = action.to_owned();
    let read = state
        .store
        .read_async(move |c| {
            if super::native_status::generation(&worker)["run_id"] != run {
                anyhow::bail!("stale launch");
            }
            let view = Direction::read(c, &worker)?;
            let context = if rebuild {
                let waiting = c.query_row(
                    "SELECT count(*) FROM steering_queue WHERE session=?1",
                    [&worker],
                    |r| r.get(0),
                )?;
                view.context(
                    &crate::runtime_jobs::goal_keeper::goal_payload(&worker),
                    waiting,
                )
            } else {
                String::new()
            };
            // The latest peer input is a hint for review, never proof that this
            // action is on that task. A shadow check cannot stop a submission.
            let input: Option<(i64, String, String)> = if rebuild {
                None
            } else {
                c.query_row(
                    "SELECT id,CASE WHEN source_kind IN ('worker','schedule') THEN text ELSE '' END,
                     CASE WHEN source_kind='worker' THEN origin ELSE '' END
                FROM cmd_history WHERE session=?1 AND submit_verdict IN ('confirmed','retried')
                ORDER BY ts DESC,id DESC LIMIT 1",
                    [&worker],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
            };
            let conflict = if rebuild {
                None
            } else {
                view.relevant(&category)
                    .or_else(|| input.as_ref().and_then(|(_, t, _)| view.relevant(t)))
                    .map(|h| h.id)
            };
            let (clear, revision) = match &input {
                Some((id, t, peer)) => (
                    view.crossed_before(c, &worker, peer, *id)?,
                    view.revision(t).map(|r| r.id),
                ),
                None => (None, None),
            };
            Ok((
                view.count,
                context,
                conflict,
                input.map(|i| i.0),
                view.holds.len(),
                clear,
                revision,
            ))
        })
        .await;
    match read {
        Err(e) => unmeasured(name, &e.to_string()),
        Ok((count, context, hold, input, holds, clear, revision)) => {
            tracing::info!(
                session = name,
                action,
                measured = true,
                n_considered = count,
                holds,
                owner_msg = hold,
                last_input = input,
                crossed_clear = clear,
                revised_by = revision,
                possible_conflict = hold.is_some(),
                context_chars = context.chars().count(),
                verdict = "owner_direction_review",
                "checked direction without changing tool permission"
            );
            json!({"measured":true,"n_considered":count,"owner_msg":hold,"context":context,
                "crossed_clear":clear,"revised_by":revision,"shadow":!rebuild})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE cmd_history(id INTEGER PRIMARY KEY, text TEXT, session TEXT DEFAULT 'w',
            ts INTEGER DEFAULT 0, origin TEXT DEFAULT '',type TEXT DEFAULT 'user',source_kind TEXT DEFAULT 'owner',
            source_ref TEXT DEFAULT 'owner',relayed_from TEXT,delivery TEXT DEFAULT 'direct',
            submit_verdict TEXT DEFAULT 'confirmed',intake_result TEXT);").unwrap();
        c
    }
    fn add(c: &Connection, s: &str) {
        c.execute("INSERT INTO cmd_history(text) VALUES(?1)", [s])
            .unwrap();
    }
    #[test]
    fn a_direction_check_skips_peer_history_even_on_a_busy_worker() {
        let c = fixture();
        c.execute_batch(
            "CREATE INDEX idx_cmd_history_session_ts ON cmd_history(session,ts);
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
            INSERT INTO cmd_history(text,type,source_kind) SELECT 'go','session','worker' FROM n;",
        )
        .unwrap();
        add(&c, "Pause step 3");
        sv::ensure_fleet_tables(&c).unwrap();
        sv::ensure_fleet_tables(&c).unwrap();
        let plan: String = c
            .query_row(
                &format!("EXPLAIN QUERY PLAN {}", Direction::RECEIPTS),
                ["w"],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("idx_cmd_history_owner_session_ts"), "{plan}");
        let d = Direction::read(&c, "w").unwrap();
        assert_eq!(d.count, 1);
        assert!(d.relevant("submit step 3").is_some());
    }

    #[test]
    fn a_named_pivot_stays_scoped_and_can_be_released_by_name() {
        let c = fixture();
        add(&c, "Stop pursuing the rollout, we're doing discovery");
        add(&c, "Pause work on deploy.py.");
        add(&c, "Save the meeting notes");
        let d = Direction::read(&c, "w").unwrap();
        assert_eq!(d.relevant("Go ahead with the rollout").unwrap().id, 1);
        assert_eq!(d.relevant("Run deploy.py").unwrap().id, 2);
        assert!(d.relevant("Run deploy.sh").is_none());
        assert!(d.relevant("Continue discovery").is_none());
        add(&c, "Resume the rollout");
        assert!(Direction::read(&c, "w")
            .unwrap()
            .relevant("rollout")
            .is_none());
    }

    #[test]
    fn a_provider_error_is_never_an_owner_clear() {
        let d = Direction::default();
        let state = json!({"measured":true, "cleared":true, "cleared_by_error":true, "keeper_pursuing":true});
        let context = d.context(&state, 0);
        assert!(
            context.contains("error") && context.contains("pursuing"),
            "{context}"
        );
    }

    #[test]
    fn an_owner_continue_resolves_a_general_pause_but_never_a_named_one() {
        let c = fixture();
        add(&c, "Pause, we need to evaluate");
        add(&c, "Pause the batch");
        add(&c, "Cancel that");
        add(&c, "[07:01 AM] continue");
        let d = Direction::read(&c, "w").unwrap();
        assert!(d.relevant("we saw that issue").is_none());
        assert!(d.relevant("submit the batch").is_some());
        assert_eq!(d.holds.len(), 1);
    }
    #[test]
    fn a_clear_marks_only_the_first_followup_and_never_cancels_a_batch() {
        let c = fixture();
        let peer = || {
            c.execute("INSERT INTO cmd_history(origin,source_kind,text) VALUES('ci','worker','Wait for me')",[]).unwrap()
        };
        peer();
        add(&c, "/goal clear");
        add(&c, "save meeting notes");
        let d = Direction::read(&c, "w").unwrap();
        assert_eq!(d.crossed_clear(&c, "w", "ci").unwrap(), Some(2));
        assert_eq!(d.crossed_clear(&c, "w", "other").unwrap(), None);
        assert!(d.relevant("submit batch").is_none());
        peer();
        assert_eq!(d.crossed_clear(&c, "w", "ci").unwrap(), None);
        add(&c, "Do not submit step 3");
        assert!(Direction::read(&c, "w")
            .unwrap()
            .relevant("submit step 3")
            .is_some());
    }
    #[test]
    fn a_revision_is_scoped_to_its_card_and_the_latest_owner_message_wins() {
        let c = fixture();
        for s in ["use the old plan", "use the new plan"] {
            c.execute("INSERT INTO cmd_history(text,intake_result) VALUES(?1,?2)",
                [s,&json!({"decision":{"kind":"tasks","tasks":[{"action":"update","existing_id":"APP-9"}]}}).to_string()]).unwrap();
        }
        let d = Direction::read(&c, "w").unwrap();
        assert_eq!(d.revision("Go on APP-9").unwrap().id, 2);
        assert!(d.revision("APP-90").is_none());
        assert!(!d.context(&Value::Null, 0).contains("old plan"));
    }
    #[test]
    fn old_wait_fresh_go_and_independent_work() {
        let c = fixture();
        add(&c, "/goal finish the batch");
        add(&c, "/goal clear");
        add(&c, "save the notes");
        let d = Direction::read(&c, "w").unwrap();
        assert!(
            d.relevant("submit step 3").is_none(),
            "clearing a provider goal is not a batch cancellation"
        );
        add(&c, "[08:25 AM] Pause step 3, let's evaluate");
        add(&c, "save the notes");
        c.execute_batch(
            "INSERT INTO cmd_history(text,source_kind) VALUES('resume step 3','worker'),
          ('resume step 3','schedule'),('resume step 3','member');
          INSERT INTO cmd_history(text,submit_verdict) VALUES('resume step 3','unverified');
          INSERT INTO cmd_history(text,relayed_from) VALUES('resume step 3','email:example');
          INSERT INTO cmd_history(text,session) VALUES('resume step 3','other');",
        )
        .unwrap();
        let d = Direction::read(&c, "w").unwrap();
        assert_eq!(d.relevant("SUBMIT step 3 now").unwrap().id, 4);
        assert!(d.relevant("step 30").is_none());
        assert!(d.relevant("save notes").is_none());
        add(&c, "resume step 4");
        assert!(Direction::read(&c, "w")
            .unwrap()
            .relevant("step 3")
            .is_some());
        add(&c, "Resume step 3");
        assert!(Direction::read(&c, "w")
            .unwrap()
            .relevant("step 3")
            .is_none());
    }
    #[test]
    fn compact_uses_live_goal_even_if_a_summary_disagrees() {
        let c = fixture();
        add(&c, "/goal keep going");
        add(&c, "/goal clear");
        add(&c, "Don't ship the old version");
        add(&c, "Save the notes");
        let d = Direction::read(&c, "w").unwrap();
        let context = d.context(&json!({"measured":true,"active":false,"cleared":true}), 2);
        assert!(
            context.contains("goal cleared") && !context.contains("keep going"),
            "{context}"
        );
        assert!(
            context.contains("MSG-3") && context.contains("MSG-4") && context.contains("2 queued")
        );
        let changed = d.context(
            &json!({"measured":true,"active":true,"condition":"check the docs"}),
            0,
        );
        assert!(changed.contains("check the docs") && !changed.contains("goal cleared"));
        assert!(d.context(&Value::Null, 0).contains("unverified"));
    }
    #[test]
    fn session_reset_drops_old_state_and_ambiguous_questions_are_not_holds() {
        let c = fixture();
        add(&c, "pause");
        assert!(Direction::read(&c, "w")
            .unwrap()
            .relevant("scheduled fire")
            .is_some());
        add(&c, "/clear");
        add(&c, "pause the rollout?");
        add(&c, "don't stop until everything is done");
        let d = Direction::read(&c, "w").unwrap();
        assert!(d.holds.is_empty());
        assert_eq!(d.context(&Value::Null, 0).matches("MSG-4").count(), 1);
    }
}
