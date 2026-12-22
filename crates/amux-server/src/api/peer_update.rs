//! Peer messages keep the full original in Messages. Only an unchanged,
//! explicitly labelled evidence paragraph can travel by a previous receipt.
//! Never equate "same commit" with "same verdict".
use super::{session_verbs as sv, AppState};
use rusqlite::Connection;

pub(super) fn enabled(name: &str) -> bool {
    !sv::session_is_isolated(name) && sv::scoped_gate_on(name, "AMUX_PEER_UPDATES")
}

fn evidence(p: &str) -> bool {
    p.len() > 128
        && (["Evidence:", "Verification:", "Logs:", "Proof:"]
            .iter()
            .any(|label| p.starts_with(label))
            || p.lines().all(|line| line.starts_with("> ")))
}

// Require a new update outside the cited paragraph. An identical resend
// can itself be a request to reconsider. Do not alter fenced code.
fn eligible(text: &str) -> bool {
    !text.contains("~~~")
        && !text.contains("\x60\x60\x60")
        && text.split("\n\n").skip(1).any(evidence)
}

fn compact(
    conn: &Connection,
    name: &str,
    peer: &str,
    text: &str,
) -> rusqlite::Result<Option<String>> {
    let mut stmt = conn.prepare(
        "SELECT id,text FROM cmd_history
        WHERE session=?1 AND origin=?2 AND source_kind='worker' AND relayed_from IS NULL
          AND submit_verdict IN ('confirmed','retried') AND delivery IN ('direct','queued')
        ORDER BY ts DESC,id DESC LIMIT 8",
    )?;
    let mut rows = stmt.query([name, peer])?;
    let mut parts: Vec<_> = text.split("\n\n").map(str::to_owned).collect();
    let mut n = 0;
    while let Some(row) = rows.next()? {
        let old = row.get_ref(1)?.as_str()?;
        if old == text {
            return Ok(None);
        }
        let id: i64 = row.get(0)?;
        for part in parts.iter_mut().skip(1) {
            if evidence(part) && old.split("\n\n").skip(1).any(|p| p == part) {
                *part = format!("[Same evidence as MSG-{id}. GET /api/history/{id}]");
                n += 1;
            }
        }
    }
    Ok((n > 0).then(|| parts.join("\n\n")))
}

pub(super) async fn update(state: &AppState, name: &str, peer: &str, text: &str) -> Option<String> {
    if peer.is_empty()
        || peer == name
        || peer.contains('@')
        || sv::is_slash_command(text)
        || !eligible(text)
        || !enabled(name)
        || sv::speaks_for_owner(peer)
    {
        return None;
    }
    let (worker, sender, body) = (name.to_owned(), peer.to_owned(), text.to_owned());
    match super::owner_direction::advisory_read(state, move |c| {
        Ok(compact(c, &worker, &sender, &body)?)
    })
    .await
    {
        Ok(Some(short)) => {
            tracing::info!(
                session = name,
                peer,
                measured = true,
                n_considered = 1,
                original_bytes = text.len(),
                delivered_bytes = short.len(),
                verdict = "peer_evidence_referenced",
                "sent changes with a link to unchanged evidence"
            );
            Some(short)
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(session=name,peer,measured=false,n_considered=0,why_unmeasured=%error,
                verdict="peer_evidence_unread","sent the complete peer update");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keep_reversals_on_the_same_commit_and_cite_only_verified_evidence() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE cmd_history(id INTEGER PRIMARY KEY,session TEXT,origin TEXT,text TEXT,
            source_kind TEXT DEFAULT 'worker',relayed_from TEXT,submit_verdict TEXT DEFAULT 'confirmed',
            delivery TEXT DEFAULT 'direct',ts INTEGER DEFAULT 1)").unwrap();
        let proof = format!(
            "Evidence: {}",
            "previously delivered log line\n".repeat(20).trim_end()
        );
        let first = format!("Hold abcdef1234\n\n{proof}");
        let next = format!("Correction. Run abcdef1234\n\n{proof}\n\nCheck earlier jobs.");
        c.execute(
            "INSERT INTO cmd_history(session,origin,text) VALUES('w','ci',?1)",
            [&first],
        )
        .unwrap();
        assert!(eligible(&next));
        assert!(!eligible(&format!("\x60\x60\x60\n{next}")));
        assert!(compact(&c, "w", "ci", &first).unwrap().is_none());
        assert!(compact(&c, "w", "other", &next).unwrap().is_none());
        assert!(compact(&c, "v", "ci", &next).unwrap().is_none());
        let delta = compact(&c, "w", "ci", &next).unwrap().unwrap();
        assert!(delta.starts_with("Correction. Run abcdef1234"));
        assert!(delta.ends_with("Check earlier jobs."));
        assert!(delta.contains("GET /api/history/1"));
        assert!(delta.len() * 3 < next.len());
        let saved: String = c
            .query_row("SELECT text FROM cmd_history WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(saved, first);
        assert!(
            compact(&c, "w", "ci", &next.replace("log line", "new line"))
                .unwrap()
                .is_none()
        );
        c.execute("UPDATE cmd_history SET submit_verdict='unverified'", [])
            .unwrap();
        assert!(compact(&c, "w", "ci", &next).unwrap().is_none());
    }
}
