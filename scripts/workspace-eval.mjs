#!/usr/bin/env node
// Workspace planner eval (docs/spec/workspace-organization.md).
//
// Sends each case in tests/workspace-eval/cases.json to the planner the
// describe flow calls and scores the plan with deterministic checks: the
// case's expected mapping plus the global rules every plan must keep. Each
// check cites a WS rule id. Nothing is applied: the planner creates nothing.
//
//   node scripts/workspace-eval.mjs --url https://localhost:8824 [--endpoint workspace|intent]
//        [--fresh] [--cases a,b] [--save out.json] [--json summary.json]
// --fresh plans as for a workspace with no workers yet (the cases describe new work).
//   node scripts/workspace-eval.mjs --score saved.json      # re-score saved plans, no model call
//
// --endpoint intent scores the flow as it was before the workspace planner:
// POST /api/intent/plan, whose create made one worker that retires when done
// (counted as a Work item), whose send reused a worker and whose answer
// created nothing.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const KNOWN_TYPES = ['code', 'escalation', 'blocker', 'investigation', 'ops', 'research', 'chore', 'doc',
  'tripwire', 'watch', 'epic', 'decision'];
const BOUNDARY_ASKS = ['budget', 'customer_outbound', 'credential', 'decision', 'access', 'external', 'judgment'];
const MODEL_FIRES_ADVICE_PER_DAY = 4;   // api/schedules.rs MODEL_FIRES_ADVICE_PER_DAY

export function firesPerDay(expr) {
  const e = String(expr || '').trim().toLowerCase();
  if (!e) return null;
  let m;
  if ((m = e.match(/^every\s+(\d+)\s*(s|sec|secs|seconds?|m|min|mins|minutes?|h|hr|hrs|hours?|d|days?)$/))) {
    const n = Number(m[1]) || 1, u = m[2][0];
    return u === 's' ? 86400 / n : u === 'm' ? 1440 / n : u === 'h' ? 24 / n : 1 / n;
  }
  if (/^(every\s+hour|hourly)$/.test(e)) return 24;
  if (/^every\s+minute$/.test(e)) return 1440;
  if (/^(daily|every\s+day)(\s+at\s+.*)?$/.test(e)) return 1;
  if (/^every\s+weekday(\s+at\s+.*)?$/.test(e)) return 5 / 7;
  if (/^(weekly|every\s+week)(\s+on\s+.*)?$/.test(e) || /^weekly\s+on\s+/.test(e) || /^every\s+(mon|tue|wed|thu|fri|sat|sun)[a-z]*(\s+at\s+.*)?$/.test(e)) return 1 / 7;
  if (/^monthly/.test(e)) return 1 / 30;
  const f = e.split(/\s+/);
  if (f.length === 5) {
    const count = (field, span) => {
      if (field === '*') return span;
      if ((m = field.match(/^\*\/(\d+)$/))) return Math.ceil(span / Number(m[1]));
      return field.split(',').reduce((a, p) => {
        const r = p.match(/^(\d+)-(\d+)(?:\/(\d+))?$/);
        return a + (r ? Math.floor((Number(r[2]) - Number(r[1])) / Number(r[3] || 1)) + 1 : 1);
      }, 0);
    };
    let perDay = count(f[0], 60) * count(f[1], 24);
    if (f[4] !== '*') perDay *= count(f[4].replace(/7/g, '0'), 7) / 7;
    if (f[2] !== '*') perDay *= count(f[2], 30) / 30;
    if (f[3] !== '*') perDay *= count(f[3], 12) / 12;
    return perDay;
  }
  return null;
}

function cadenceOf(expr) {
  const e = String(expr || '').trim().toLowerCase();
  if (/weekday/.test(e) || /^\S+\s+\S+\s+\*\s+\*\s+1-5$/.test(e)) return 'weekday';
  const d = firesPerDay(e);
  if (d === null) return '';
  if (Math.abs(d - 1 / 7) < 0.01) return 'weekly';
  if (Math.abs(d - 1) < 0.01) return 'daily';
  if (d > 1) return 'intraday';
  return 'rare';
}

// The intent router's decision, in plan terms, as the describe flow acted on it.
export function planFromIntent(r) {
  if (!r || typeof r !== 'object') return { decision: 'error' };
  if (r.action === 'answer') return { decision: 'answer', workers: [], schedules: [], groups: [], cards: [] };
  if (r.action === 'send' || r.action === 'continue') return { decision: 'send', send: { worker: r.worker }, workers: [], schedules: [], groups: [], cards: [] };
  const c = r.create || {};
  return { decision: 'plan', workers: [{ name: c.name || r.worker, kind: 'work', groups: c.groups || [], worker_type: c.worker_type || 'chat', retire_when_done: true }],
    groups: (c.groups || []).map(name => ({ name })), schedules: [], cards: [], held_for_owner: [], rules: [] };
}

const arr = v => Array.isArray(v) ? v : [];

// Score one plan. Returns [{id, rule, ok, detail}].
export function scorePlan(plan, expect, roster = []) {
  const out = [];
  const check = (id, rule, ok, detail) => out.push({ id, rule, ok: !!ok, detail: detail || '' });
  const workers = arr(plan.workers);
  const perm = workers.filter(w => (w.kind || 'worker') === 'worker');
  const work = workers.filter(w => w.kind === 'work');
  const scheds = arr(plan.schedules);
  const groups = arr(plan.groups);
  const cards = arr(plan.cards);
  const permNames = new Set(perm.map(w => w.name));
  const workNames = new Set(work.map(w => w.name));
  const inRange = (n, r) => n >= r[0] && n <= r[1];
  const rules = new Set(arr(plan.rules));
  const decision = plan.decision || '';
  const gated = s => String(s.when || '').trim() !== '';
  const kind = s => s.kind || 'tmux';

  // Expected mapping, per case.
  if (expect.decision) check('decision', 'WS-22', expect.decision.includes(decision), `got ${decision}, want ${expect.decision.join('|')}`);
  const planned = decision === 'plan';
  if (expect.permanent) check('permanent', 'WS-3', inRange(planned ? perm.length : 0, expect.permanent), `${perm.length} permanent, want ${expect.permanent.join('..')}`);
  if (expect.work) check('work', 'WS-4', inRange(planned ? work.length : 0, expect.work), `${work.length} work, want ${expect.work.join('..')}`);
  if (expect.groups) check('groups', 'WS-7', inRange(groups.length, expect.groups), `${groups.length} groups, want ${expect.groups.join('..')}`);
  if (expect.group_members_min) {
    const best = Math.max(0, ...groups.map(g => perm.filter(w => arr(w.groups).includes(g.name)).length));
    check('group_members', 'WS-7', best >= expect.group_members_min, `largest group has ${best} workers, want >= ${expect.group_members_min}`);
  }
  if (expect.open_group) check('open_group', 'WS-8', groups.some(g => g.open === true), 'an intake group is open');
  if (expect.schedules) check('schedules', 'WS-10', inRange(scheds.length, expect.schedules), `${scheds.length} schedules, want ${expect.schedules.join('..')}`);
  if (expect.cadences) for (const c of expect.cadences)
    check('cadence_' + c, 'WS-10', scheds.some(s => cadenceOf(s.schedule_expr) === c), `a ${c} schedule`);
  if (expect.shell_schedule) check('shell_schedule', 'WS-12', scheds.some(s => kind(s) === 'shell'), 'the check runs as a shell schedule');
  if (expect.no_tmux) check('no_tmux', 'WS-12', scheds.length > 0 && scheds.every(s => kind(s) === 'shell'), 'no model schedule');
  if (expect.no_ungated_tmux) check('no_ungated_tmux', 'WS-11', scheds.every(s => kind(s) === 'shell' || gated(s)), 'every model schedule has a when gate');
  if (expect.once) check('once', 'WS-13', scheds.some(s => String(s.once || '').trim() && !String(s.schedule_expr || '').trim()), 'a one-time schedule (once)');
  if (expect.bounded) check('bounded', 'WS-13', scheds.length > 0 && scheds.every(s => String(s.until || '').trim() || Number(s.max_runs) > 0 || String(s.once || '').trim()), 'every schedule ends (until or max_runs)');
  if (expect.cooldown_min) check('cooldown', 'WS-14', scheds.some(s => Number(s.trigger_cooldown) >= expect.cooldown_min), `a trigger_cooldown >= ${expect.cooldown_min}`);
  if (expect.held_for_owner) check('held_for_owner', 'WS-20', arr(plan.held_for_owner).length > 0, 'outbound waits for approval');
  if (expect.all_coding) check('all_coding', 'WS-6', perm.length > 0 && perm.every(w => w.worker_type === 'coding'), 'each repo lane is a coding worker');
  if (expect.goal_check) check('goal_check', 'WS-23', perm.some(w => String(w.goal_check || '').trim()), 'the goal has a checker');
  for (const id of arr(expect.cite)) check('cites_' + id, id, rules.has(id), `plan cites ${id}`);

  // Global rules, every plan.
  for (const s of scheds) {
    const n = firesPerDay(s.schedule_expr);
    if (kind(s) !== 'shell' && n !== null && n > MODEL_FIRES_ADVICE_PER_DAY)
      check('frequent_tmux_gated', 'WS-11', gated(s), `"${s.title || s.schedule_expr}" fires ${n.toFixed(1)}/day`);
    if (kind(s) === 'shell' && gated(s)) check('no_when_on_shell', 'WS-11', false, `"${s.title}" sets when on shell`);
    if (String(s.once || '').trim() && String(s.schedule_expr || '').trim()) check('once_exclusive', 'WS-13', false, `"${s.title}" sets once and schedule_expr`);
    const w = String(s.worker || '');
    if (w && workNames.has(w)) check('schedule_on_work', 'WS-16', false, `"${s.title}" targets Work item ${w}`);
    else if (kind(s) !== 'shell') check('schedule_target', 'WS-16', permNames.has(w) || roster.includes(w), `"${s.title}" targets ${w || '(none)'}`);
  }
  for (const w of work) if (arr(w.groups).length) check('work_no_groups', 'WS-4', false, `Work item ${w.name} has groups`);
  for (const w of perm) if (arr(w.groups).length > 2) check('groups_per_worker', 'WS-7', false, `${w.name} is in ${w.groups.length} groups`);
  for (const c of cards) {
    if (!KNOWN_TYPES.includes(c.type)) check('card_type', 'WS-17', false, `card "${c.title}" type ${c.type}`);
    if (c.status === 'needsyou') check('needsyou_boundary', 'WS-19', BOUNDARY_ASKS.includes(c.ask_type), `card "${c.title}" parks with ask_type ${c.ask_type || '(none)'}`);
  }
  return out;
}

function summarize(results) {
  const rows = results.map(r => {
    const pass = r.checks.filter(c => c.ok).length;
    return { id: r.id, pass, total: r.checks.length, pct: r.checks.length ? Math.round(100 * pass / r.checks.length) : 0,
      failed: r.checks.filter(c => !c.ok).map(c => `${c.rule} ${c.id}: ${c.detail}`) };
  });
  const pass = rows.reduce((a, r) => a + r.pass, 0), total = rows.reduce((a, r) => a + r.total, 0);
  return { rows, pass, total, pct: total ? Math.round(100 * pass / total) : 0 };
}

async function post(url, body, timeoutMs) {
  const ac = new AbortController();
  const t = setTimeout(() => ac.abort(), timeoutMs);
  try {
    const r = await fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body), signal: ac.signal });
    const text = await r.text();
    try { return { status: r.status, json: JSON.parse(text) }; } catch { return { status: r.status, json: null, text: text.slice(0, 300) }; }
  } catch (e) { return { status: 0, json: null, text: String(e) }; } finally { clearTimeout(t); }
}

async function main() {
  const args = process.argv.slice(2);
  const opt = k => { const i = args.indexOf(k); return i >= 0 ? args[i + 1] : undefined; };
  const suite = JSON.parse(fs.readFileSync(path.join(ROOT, 'tests/workspace-eval/cases.json'), 'utf8'));
  const only = (opt('--cases') || '').split(',').filter(Boolean);
  const cases = suite.cases.filter(c => !only.length || only.includes(c.id));
  let saved;
  if (opt('--score')) {
    saved = JSON.parse(fs.readFileSync(opt('--score'), 'utf8'));
  } else {
    const url = (opt('--url') || process.env.AMUX_URL || 'https://localhost:8824').replace(/\/$/, '');
    const endpoint = opt('--endpoint') || 'workspace';
    process.env.NODE_TLS_REJECT_UNAUTHORIZED = '0';
    const roster = await fetch(url + '/api/sessions').then(r => r.json()).then(a => a.map(s => s.name)).catch(() => []);
    saved = { endpoint, url, fresh: args.includes('--fresh'), at: new Date().toISOString(), roster, plans: {} };
    for (const c of cases) {
      const started = Date.now();
      const r = await post(url + (endpoint === 'intent' ? '/api/intent/plan' : '/api/workspace/plan'), endpoint === 'intent' ? { text: c.text } : { text: c.text, fresh: args.includes('--fresh') }, 150000);
      saved.plans[c.id] = { status: r.status, raw: r.json, error: r.json ? '' : r.text, ms: Date.now() - started };
      process.stderr.write(`${c.id}: HTTP ${r.status} in ${Date.now() - started} ms\n`);
    }
    if (opt('--save')) fs.writeFileSync(opt('--save'), JSON.stringify(saved, null, 2));
  }
  const results = cases.map(c => {
    const p = saved.plans[c.id];
    if (!p) return { id: c.id, checks: [{ id: 'planned', rule: '-', ok: false, detail: 'no plan saved for this case' }] };
    const plan = saved.endpoint === 'intent' ? planFromIntent(p.raw) : (p.raw || { decision: 'error' });
    const checks = [{ id: 'planned', rule: '-', ok: p.status === 200 && !!p.raw, detail: p.error || `HTTP ${p.status}` }]
      .concat(scorePlan(plan, c.expect, saved.roster || []));
    return { id: c.id, checks };
  });
  const s = summarize(results);
  console.log(`endpoint=${saved.endpoint} cases=${s.rows.length} checks=${s.total} passed=${s.pass} (${s.pct}%)`);
  for (const r of s.rows) {
    console.log(`${r.id.padEnd(16)} ${String(r.pass).padStart(2)}/${String(r.total).padEnd(2)} ${String(r.pct).padStart(3)}%`);
    for (const f of r.failed) console.log('    FAIL ' + f);
  }
  if (opt('--json')) fs.writeFileSync(opt('--json'), JSON.stringify(s, null, 2));
  process.exitCode = s.pass === s.total ? 0 : 1;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) main();
