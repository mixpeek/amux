//! Keeps the Ledger tab's totals current (api/ledger_view.rs).
//!
//! Every tick reads the ledger rows written since the last one, then a slice
//! of older rows until the whole kept ledger is counted. The reading and the
//! counting run on a read connection; the writer only adds up the result, so a
//! backlog of millions of rows never holds it.
//!
//! The cursor moves in the same transaction as the totals, so a crash between
//! ticks neither loses nor repeats a row (A11).
//!
//! `scripts/ledger-rejoin.py` renumbers rows and ends with a `ledger.rejoined`
//! one. Meeting it clears the totals and counts again from the rows.

use crate::api::ledger_words::{self as words, Row};
use crate::api::AppState;
use crate::db::{SharedStore, WriteOutcome};
use rusqlite::{params, Connection, OptionalExtension};

const JOB: &str = super::registry::ids::LEDGER_ROLLUP;
const TICK_SECS: u64 = 15;
/// Rows read per slice.
const SLICE: i64 = 10_000;
/// New rows caught up per tick, in slices.
const MAX_FORWARD: usize = 10;

pub fn spawn(state: AppState) -> super::PeriodicTask {
    super::spawn_periodic(JOB, TICK_SECS, move || {
        let store = state.store.clone();
        async move {
            if let Err(e) = tick(&store).await {
                tracing::warn!(target: "amux::ledger", job = JOB, error = %e, measured = false, n_considered = 0,
                    verdict = "ledger_rollup_failed", "the Ledger tab's totals did not move; the next tick retries");
            }
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Cursor {
    hi: i64,
    lo: i64,
}

fn cursor(c: &Connection) -> rusqlite::Result<Option<Cursor>> {
    c.query_row("SELECT hi, lo FROM _amux_ledger_rollup_state WHERE id = 1", [], |r| Ok(Cursor { hi: r.get(0)?, lo: r.get(1)? })).optional()
}

fn ends(c: &Connection) -> rusqlite::Result<(i64, i64)> {
    Ok((
        c.query_row("SELECT COALESCE(MIN(seq), 1) - 1 FROM _amux_ledger", [], |r| r.get(0))?,
        c.query_row("SELECT COALESCE(MAX(seq), 0) FROM _amux_ledger", [], |r| r.get(0))?,
    ))
}

/// Count rows with `from < seq <= to`, and move the cursor from `was` to `now`.
/// Nothing is written when another tick moved the cursor first.
async fn slice(store: &SharedStore, from: i64, to: i64, was: Cursor, now: Cursor) -> anyhow::Result<usize> {
    let rows: Vec<Row> = store.read_async(move |c| Ok(words::rows(c, "seq > ?1 AND seq <= ?2 ORDER BY seq", &[&from, &to])?)).await?;
    let n = rows.len();
    let oldest = rows.iter().map(|r| r.ts).min();
    if from == was.hi && rows.iter().any(|r| r.kind == "ledger.rejoined") {
        return start_over(store, was).await.map(|_| n);
    }
    let (totals, stops) = words::tally(&rows);
    store
        .write_async(move |c| {
            if cursor(c)? != Some(was) {
                return Ok(WriteOutcome { applied: false, events: vec![] });
            }
            let mut st = c.prepare_cached(
                "INSERT INTO _amux_ledger_rollup (hour, actor, category, trust, verdict, n) VALUES (?1,?2,?3,?4,?5,?6)
                 ON CONFLICT DO UPDATE SET n = n + excluded.n",
            )?;
            for ((hour, actor, cat, trust, verdict), n) in &totals {
                st.execute(params![hour, actor, cat, trust, verdict, n])?;
            }
            let mut st = c.prepare_cached("INSERT OR IGNORE INTO _amux_ledger_stops (seq, ts) VALUES (?1, ?2)")?;
            for (seq, ts) in &stops {
                st.execute(params![seq, ts])?;
            }
            c.execute(
                "UPDATE _amux_ledger_rollup_state SET hi = ?1, lo = ?2,
                    lo_ts = CASE WHEN ?3 IS NULL THEN lo_ts ELSE MIN(COALESCE(lo_ts, ?3), ?3) END WHERE id = 1",
                params![now.hi, now.lo, oldest],
            )?;
            Ok(WriteOutcome { applied: false, events: vec![] })
        })
        .await?;
    Ok(n)
}

/// The rows were renumbered, so what was counted says nothing about them.
async fn start_over(store: &SharedStore, was: Cursor) -> anyhow::Result<()> {
    store
        .write_async(move |c| {
            if cursor(c)? == Some(was) {
                c.execute_batch("DELETE FROM _amux_ledger_rollup; DELETE FROM _amux_ledger_stops; DELETE FROM _amux_ledger_rollup_state;")?;
            }
            Ok(WriteOutcome { applied: false, events: vec![] })
        })
        .await?;
    tracing::info!(target: "amux::ledger", job = JOB, measured = true, n_considered = 1, verdict = "ledger_rollup_restarted",
        "the ledger was rejoined and its rows renumbered; the Ledger tab's totals are counted again from the start");
    Ok(())
}

pub async fn tick(store: &SharedStore) -> anyhow::Result<()> {
    let (state, (floor, top)) = store.read_async(|c| Ok((cursor(c)?, ends(c)?))).await?;
    let mut at = match state {
        Some(s) => s,
        None => {
            store
                .write_async(move |c| {
                    c.execute("INSERT OR IGNORE INTO _amux_ledger_rollup_state (id, hi, lo) VALUES (1, ?1, ?1)", [top])?;
                    Ok(WriteOutcome { applied: false, events: vec![] })
                })
                .await?;
            Cursor { hi: top, lo: top }
        }
    };
    let mut counted = 0;
    for _ in 0..MAX_FORWARD {
        if at.hi >= top {
            break;
        }
        let next = Cursor { hi: (at.hi + SLICE).min(top), lo: at.lo };
        counted += slice(store, at.hi, next.hi, at, next).await?;
        at = next;
    }
    if at.lo > floor {
        let next = Cursor { hi: at.hi, lo: (at.lo - SLICE).max(floor) };
        counted += slice(store, next.lo, at.lo, at, next).await?;
        if next.lo == floor {
            tracing::info!(target: "amux::ledger", job = JOB, measured = true, n_considered = counted,
                verdict = "ledger_rollup_caught_up", "every kept ledger row is now in the Ledger tab's totals");
        }
    } else if at.lo < floor {
        // Retention pruned the ledger's oldest rows: the totals follow it.
        store
            .write_async(move |c| {
                let first: Option<i64> = c.query_row("SELECT MIN(ts) FROM _amux_ledger", [], |r| r.get(0))?;
                if let Some(ts) = first {
                    c.execute("DELETE FROM _amux_ledger_rollup WHERE hour < ?1", [ts - ts.rem_euclid(words::HOUR_MS)])?;
                }
                c.execute("DELETE FROM _amux_ledger_stops WHERE seq <= ?1", [floor])?;
                c.execute("UPDATE _amux_ledger_rollup_state SET lo = ?1, lo_ts = COALESCE(?2, lo_ts) WHERE id = 1", params![floor, first])?;
                Ok(WriteOutcome { applied: false, events: vec![] })
            })
            .await?;
    }
    Ok(())
}
