//! `GET /api/config/export` · `PUT /api/config/apply` — the whole instance as
//! declarative config (AMUX-2679).
//!
//! The owner: "a way to configure a client/server using yaml entirely (workers,
//! tabs visible, etc.)… preload their shit using the IaC".
//!
//! # Why the server speaks JSON and the CLI speaks YAML
//!
//! Every other amux contract is JSON, and adding a YAML parser to the server
//! would add a dependency to make ONE endpoint different from all the others.
//! `amux config apply file.yaml` converts with python3 (already this CLI's
//! interpreter, and pyyaml is present) and PUTs JSON. YAML stays the human's
//! format, which is where it belongs; the wire stays uniform.
//!
//! # What it covers, and what it deliberately does not
//!
//! Covered: skins (all three scope levels), board columns, and worker
//! DECLARATIONS. Those are the three the owner named and all three are pure
//! configuration — declaring them twice produces the same instance.
//!
//! NOT covered, on purpose: starting workers. Apply writes a worker's
//! declaration (its dir, tags, flags) and stops. Spawning processes from a
//! config file means a mistyped apply starts 40 agents, and the difference
//! between "declare" and "run" is exactly the difference IaC exists to keep.
//! `amux workers start` is the verb for the second half, and it already exists.
//!
//! # Idempotence is the property, not a nice-to-have
//!
//! Apply reports what it CHANGED versus what already matched, per item. A
//! config tool that cannot tell you "nothing to do" is one nobody dares run
//! twice, and the whole point of preloading a vertical is running it against
//! an instance that may be half-configured already.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde_json::{json, Map, Value};

use super::AppState;

/// Everything an instance's configuration consists of, in one payload.
pub async fn export(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    match export_doc(&state) {
        Ok(doc) => (StatusCode::OK, Json(doc)),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e})),
        ),
    }
}

/// The export document itself. Shared with the move bundle
/// (`api/move_bundle.rs`), whose `config` part is exactly this.
pub(crate) fn export_doc(state: &AppState) -> Result<Value, String> {
    let conn = state
        .store
        .read()
        .map_err(|e| format!("store unreadable: {e}"))?;

    // ---- skins, all three levels ------------------------------------------
    let mut skins = Map::new();
    if let Ok(mut st) = conn.prepare("SELECT key, value FROM prefs WHERE key LIKE 'skin:%'") {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for (k, v) in rows.flatten() {
                let parsed: Value = serde_json::from_str(&v).unwrap_or(Value::Null);
                // `skin:group:ops` -> skins.group.ops ; `skin:global` -> skins.global
                let rest = k.trim_start_matches("skin:");
                match rest.split_once(':') {
                    Some((lvl, name)) => {
                        skins
                            .entry(lvl.to_string())
                            .or_insert_with(|| json!({}))
                            .as_object_mut()
                            .map(|m| m.insert(name.to_string(), parsed));
                    }
                    None => {
                        skins.insert(rest.to_string(), parsed);
                    }
                }
            }
        }
    }

    // ---- board columns ----------------------------------------------------
    let mut columns: Vec<Value> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT id, label, position, COALESCE(is_builtin,0), gate, mode, COALESCE(gate_custom,0) \
         FROM statuses ORDER BY position",
    ) {
        if let Ok(rows) = st.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "label": r.get::<_, Option<String>>(1)?,
                "position": r.get::<_, Option<i64>>(2)?,
                "builtin": r.get::<_, i64>(3)? == 1,
                // Only export a gate a HUMAN set. A seeded gate is not
                // configuration, and exporting it would make every instance's
                // config file claim an intent nobody expressed (AMUX-2641).
                "gate": if r.get::<_, i64>(6)? == 1 {
                    r.get::<_, Option<String>>(4)?
                        .and_then(|g| serde_json::from_str::<Value>(&g).ok())
                } else { None },
                "mode": r.get::<_, Option<String>>(5)?,
            }))
        }) {
            columns.extend(rows.flatten());
        }
    }

    // ---- worker declarations ---------------------------------------------
    let home = super::groups::amux_home();
    let mut workers: Vec<Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(home.join("sessions")) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                (p.extension().and_then(|x| x.to_str()) == Some("env"))
                    .then(|| p.file_stem()?.to_str().map(String::from))
                    .flatten()
            })
            .collect();
        names.sort();
        for name in names {
            let env =
                crate::config::parse_env_file(&home.join("sessions").join(format!("{name}.env")));
            if env.get("CC_ARCHIVED").map(|v| v == "1").unwrap_or(false) {
                continue;
            }
            workers.push(json!({
                "name": name,
                "dir": env.get("CC_DIR").cloned().unwrap_or_default(),
                // A LIST, not the raw CC_TAGS string: the config file is the
                // human-facing artifact and "tags: [ops, gtm]" is what a person
                // writes. (An earlier version passed CC_TAGS as the worker NAME
                // to session_tags_of — clippy flagged the awkward chain, and the
                // real defect underneath was the wrong argument.)
                "tags": env.get("CC_TAGS")
                    .map(|raw| raw.split([',', ' '])
                        .map(str::trim).filter(|t| !t.is_empty())
                        .map(String::from).collect::<Vec<_>>())
                    .unwrap_or_default(),
                "flags": env.get("CC_FLAGS").cloned().unwrap_or_default(),
            }));
        }
    }

    Ok(json!({
        "version": 1,
        "skins": Value::Object(skins),
        "columns": columns,
        "workers": workers,
        "note": "apply is idempotent; workers are DECLARED here, not started \
                 (`amux workers start <name>` is the separate verb, on purpose)",
    }))
}

/// Who may write instance configuration: the owner, proven. It writes worker env
/// files, so it can make a worker an admin. Until 2026-12-23 only a request that
/// named a session was refused, so a worker passed by leaving its name off
/// (mixpeek-security, S1). A member is refused too. Returns the refusal text.
pub(crate) fn owner_write_refusal(headers: &HeaderMap, gate: &'static str, what: &str) -> Option<String> {
    let member = super::org::local_member_actor(headers).is_some();
    if !member && super::connectors::owner_request(headers, gate) {
        return None;
    }
    tracing::warn!(target: "amux::config", gate, member, measured = true, n_considered = 1, verdict = "config_write_refused",
        "a request that did not prove it is the owner tried to write instance configuration; refused");
    Some(format!("only the owner may {what}, and this request did not prove it is the owner. Use the dashboard, or the \
                  amux CLI in the owner's own terminal; a worker cannot, whatever name it sends."))
}

/// The worker declarations a document may carry. A name becomes a file name
/// and each value one line of that file, so a name with a path in it, or a value
/// with a line break, would write somewhere or something else.
pub(crate) fn check_workers(doc: &Value) -> Result<(), String> {
    for w in doc.get("workers").and_then(Value::as_array).into_iter().flatten() {
        let Some(name) = w.get("name").and_then(Value::as_str) else { continue }; // reported by apply_doc
        let ok = name.len() <= 64
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !ok {
            return Err(format!("{name:?} is not a worker name: use letters, digits, - and _, up to 64, starting with a letter or digit"));
        }
        for (key, _) in WORKER_KEYS {
            if w.get(*key).is_some_and(|v| env_value(v).contains(['\n', '\r', '\0'])) {
                return Err(format!("worker {name}: {key} holds a line break or a NUL, and each setting is one line"));
            }
        }
    }
    Ok(())
}

const WORKER_KEYS: &[(&str, &str)] = &[("dir", "CC_DIR"), ("tags", "CC_TAGS"), ("flags", "CC_FLAGS"), ("creator", "CC_CREATOR")];

/// A declared value as the env file holds it.
fn env_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// Apply a config document. Reports per-item `changed` vs `unchanged` so a
/// second run visibly does nothing.
pub async fn apply(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(doc): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if let Some(error) = owner_write_refusal(&headers, "config_apply", "apply instance config") {
        return (StatusCode::FORBIDDEN, Json(json!({ "code": "owner_only", "error": error })));
    }
    if let Err(error) = check_workers(&doc) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": error })));
    }
    let (ok, report) = apply_doc(&state, &doc, false).await;
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::MULTI_STATUS
    };
    (status, Json(report))
}

/// Apply (or, with `dry_run`, only compare) a config document. In a dry run
/// `changed` lists what apply WOULD change and nothing is written. The move
/// bundle's import uses both modes. Returns (no errors, report).
pub(crate) async fn apply_doc(state: &AppState, doc: &Value, dry_run: bool) -> (bool, Value) {
    // Checked by each caller before it writes anything; again here so a new
    // caller cannot skip it.
    if let Err(e) = check_workers(doc) {
        return (false, json!({"ok": false, "dry_run": dry_run, "changed": [], "unchanged": [],
            "errors": [{"item": "workers", "error": e}], "summary": "nothing written"}));
    }
    let mut changed: Vec<String> = Vec::new();
    let mut unchanged: Vec<String> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();

    // ---- skins -----------------------------------------------------------
    if let Some(skins) = doc.get("skins").and_then(Value::as_object) {
        for (level, v) in skins {
            let pairs: Vec<(String, Value)> = if level == "global" {
                vec![("skin:global".to_string(), v.clone())]
            } else {
                v.as_object()
                    .map(|m| {
                        m.iter()
                            .map(|(n, sv)| (format!("skin:{level}:{n}"), sv.clone()))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            for (key, val) in pairs {
                let want = val.to_string();
                let have: Option<String> = state.store.read().ok().and_then(|c| {
                    c.query_row(
                        "SELECT value FROM prefs WHERE key=?1",
                        rusqlite::params![key],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                });
                if have.as_deref() == Some(want.as_str()) {
                    unchanged.push(key);
                    continue;
                }
                if dry_run {
                    changed.push(key);
                    continue;
                }
                let k2 = key.clone();
                let res = state
                    .store
                    .write_async(move |conn| {
                        conn.execute(
                            "INSERT INTO prefs (key, value) VALUES (?1, ?2) \
                             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                            rusqlite::params![k2, want],
                        )?;
                        Ok(crate::db::WriteOutcome {
                            applied: true,
                            events: vec![],
                        })
                    })
                    .await;
                match res {
                    Ok(_) => changed.push(key),
                    Err(e) => errors.push(json!({"item": key, "error": e.to_string()})),
                }
            }
        }
    }

    // ---- board columns ---------------------------------------------------
    if let Some(cols) = doc.get("columns").and_then(Value::as_array) {
        for c in cols {
            let Some(id) = c.get("id").and_then(Value::as_str) else {
                errors.push(json!({"item": "column", "error": "column needs an id"}));
                continue;
            };
            let label = c.get("label").and_then(Value::as_str).map(String::from);
            let position = c.get("position").and_then(Value::as_i64);
            let gate = c
                .get("gate")
                .and_then(|g| g.as_array())
                .map(|_| c["gate"].to_string());
            let id2 = id.to_string();
            let tag = format!("column:{id}");
            // COMPARE FIRST. Writing unconditionally made a re-apply report
            // "2 changed" when nothing had, which destroys the one property
            // this endpoint promises — a config tool that claims to have
            // changed things it did not is one you cannot trust to tell you
            // when it DID.
            let current: Option<(Option<String>, Option<i64>, Option<String>)> =
                state.store.read().ok().and_then(|c| {
                    c.query_row(
                        "SELECT label, position, gate FROM statuses WHERE id=?1",
                        rusqlite::params![id2],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .ok()
                });
            if let Some((cur_label, cur_pos, cur_gate)) = &current {
                let label_ok = label.is_none() || label.as_deref() == cur_label.as_deref();
                let pos_ok = position.is_none() || position == *cur_pos;
                let gate_ok = gate.is_none() || gate.as_deref() == cur_gate.as_deref();
                if label_ok && pos_ok && gate_ok {
                    unchanged.push(tag);
                    continue;
                }
            }
            if dry_run {
                changed.push(tag);
                continue;
            }
            let res = state
                .store
                .write_async(move |conn| {
                    conn.execute(
                        "INSERT INTO statuses (id, label, position, is_builtin) VALUES (?1, ?2, ?3, 0) \
                         ON CONFLICT(id) DO NOTHING",
                        rusqlite::params![id2, label, position],
                    )?;
                    if let Some(l) = &label {
                        conn.execute("UPDATE statuses SET label=?1 WHERE id=?2", rusqlite::params![l, id2])?;
                    }
                    if let Some(p) = position {
                        conn.execute("UPDATE statuses SET position=?1 WHERE id=?2", rusqlite::params![p, id2])?;
                    }
                    if let Some(g) = &gate {
                        // gate_custom=1: a config file IS a human expressing
                        // intent, so the gate must be enforced (AMUX-2641).
                        conn.execute(
                            "UPDATE statuses SET gate=?1, gate_custom=1 WHERE id=?2",
                            rusqlite::params![g, id2],
                        )?;
                    }
                    Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                })
                .await;
            match res {
                Ok(_) => changed.push(tag),
                Err(e) => errors.push(json!({"item": tag, "error": e.to_string()})),
            }
        }
    }

    // ---- worker declarations ---------------------------------------------
    if let Some(ws) = doc.get("workers").and_then(Value::as_array) {
        let home = super::groups::amux_home();
        for w in ws {
            let Some(name) = w.get("name").and_then(Value::as_str) else {
                errors.push(json!({"item": "worker", "error": "worker needs a name"}));
                continue;
            };
            let f = home.join("sessions").join(format!("{name}.env"));
            let mut env = crate::config::parse_env_file(&f);
            let before = env.clone();
            for (yaml_key, env_key) in WORKER_KEYS {
                if let Some(v) = w.get(*yaml_key) {
                    env.insert(env_key.to_string(), env_value(v));
                }
            }
            let tag = format!("worker:{name}");
            if env == before && f.exists() {
                unchanged.push(tag);
                continue;
            }
            if dry_run {
                changed.push(tag);
                continue;
            }
            let body: String = env.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
            if let Some(p) = f.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            match std::fs::write(&f, body) {
                Ok(_) => changed.push(tag),
                Err(e) => errors.push(json!({"item": tag, "error": e.to_string()})),
            }
        }
    }

    let ok = errors.is_empty();
    let verb = if dry_run { "would change" } else { "changed" };
    (
        ok,
        json!({
            "ok": ok,
            "dry_run": dry_run,
            "changed": changed,
            "unchanged": unchanged,
            "errors": errors,
            // The number people actually want on a second run.
            "summary": format!("{} {verb}, {} already matched", changed.len(), unchanged.len()),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::human_proof::{test_override, Mode, OWNER_PROOF_HEADER};
    use axum::http::HeaderValue;

    fn state() -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("config-test.db")).unwrap();
        crate::test_tempdirs::keep(dir);
        AppState {
            store: std::sync::Arc::new(store),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    fn hdr(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (axum::http::HeaderName::from_static(k), HeaderValue::from_static(v))).collect()
    }

    /// Nothing here reaches the file system: every write is refused first, and
    /// the owner's document declares no worker.
    #[tokio::test]
    async fn only_the_proven_owner_applies_configuration() {
        let st = state();
        let doc = json!({"skins": {"global": {"mark": "x"}}});
        let skin = || st.store.read().unwrap().query_row("SELECT COUNT(*) FROM prefs WHERE key='skin:global'", [], |r| r.get::<_, i64>(0)).unwrap();
        for mode in [Mode::parse(None), Mode::Off] {
            let _g = test_override::set(mode, true);
            for h in [hdr(&[]), hdr(&[("x-amux-session", "w")]), hdr(&[("x-amux-worker", "w")]),
                hdr(&[("x-amux-session", "w"), (OWNER_PROOF_HEADER, "1")]), hdr(&[("authorization", "Bearer guess")])] {
                let (code, Json(v)) = apply(State(st.clone()), h.clone(), Json(doc.clone())).await;
                assert_eq!(code, StatusCode::FORBIDDEN, "{h:?}: {v}");
            }
            assert_eq!(skin(), 0, "a refused apply writes nothing");
        }
        let _g = test_override::set(Mode::parse(None), true);
        let (code, Json(v)) = apply(State(st.clone()), hdr(&[(OWNER_PROOF_HEADER, "1")]), Json(doc)).await;
        assert_eq!((code, skin()), (StatusCode::OK, 1), "{v}");
    }

    #[tokio::test]
    async fn a_name_with_a_path_or_a_value_with_a_line_break_writes_nothing() {
        let st = state();
        let _g = test_override::set(Mode::parse(None), true);
        let bad = [
            json!({"name": "../server", "dir": "/x"}), json!({"name": "/etc/x"}), json!({"name": "a/b"}), json!({"name": ".."}),
            json!({"name": ""}), json!({"name": "-x"}), json!({"name": "a.b"}), json!({"name": "a\n"}), json!({"name": "a".repeat(65)}),
            json!({"name": "w", "dir": "x\nAMUX_SCOPE_WRITE_AGENTS=1"}), json!({"name": "w", "tags": ["ops", "a\rb"]}),
            json!({"name": "w", "flags": "a\u{0}b"}), json!({"name": "w", "creator": {"k": "v"}, "dir": "\n"}),
        ];
        for w in bad {
            let doc = json!({"skins": {"global": {"mark": "x"}}, "workers": [w.clone()]});
            assert!(check_workers(&doc).is_err(), "{w}");
            let (code, Json(v)) = apply(State(st.clone()), hdr(&[(OWNER_PROOF_HEADER, "1")]), Json(doc.clone())).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{w}: {v}");
            assert!(!apply_doc(&st, &doc, false).await.0, "a caller that skipped the check is refused too: {w}");
        }
        let n: i64 = st.store.read().unwrap().query_row("SELECT COUNT(*) FROM prefs WHERE key LIKE 'skin:%'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "the rest of the document was not applied either");
        assert!(check_workers(&json!({"workers": [{"name": "gs12-data_2", "tags": ["ops", "gtm"], "dir": "/a b"}]})).is_ok());
        assert!(check_workers(&json!({"workers": [{"name": "a".repeat(64)}]})).is_ok());
    }
}
