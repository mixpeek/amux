#!/usr/bin/env node
// END-TO-END: the owner issues a request and it reaches a working agent, whatever
// happens (owner, 2026-12-26: "I issue a request, it gets done no matter what. Scratch
// workers or named workers. Across every worker permutation/configuration").
//
// Every kind of worker, on every CLI, is put through the same faults. The stand-in
// CLI's own log is the truth: a request must reach it exactly once (typed in, or as the
// prompt it was started with). An answer that says accepted for a request that never
// arrives is the failure this looks for; so is one that arrives twice.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/request-durability.mjs
//   REQUEST_CELLS=scratch/codex,named/claude   only these cells
//   REQUEST_FAULTS=repeat,cli-broken           only these faults
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { startAmux, waitFor, git } from './harness.mjs';

const checks = [];
const check = (cell, fault, ok, detail) => {
  checks.push({ cell, fault, ok: !!ok, ...(ok ? {} : { detail }) });
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${cell} · ${fault}${ok ? '' : ' ' + JSON.stringify(detail ?? null).slice(0, 700)}`);
};
const only = (k, v) => !process.env[k] || process.env[k].split(',').includes(v);
const WAIT = Number(process.env.REQUEST_WAIT_S || 90) * 1000;
const brokenDir = fs.mkdtempSync('/tmp/amux-chaos-broken-');
const amux = await startAmux({ binary: process.env.AMUX_CHAOS_BINARY, env: {
  RUST_LOG: 'info', AMUX_ISOLATED: '0', AMUX_RS_SCHEDULER: '0', AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0',
  AMUX_MODEL_CATALOG_REFRESH_SECS: '0', AMUX_STORAGE_SWEEP_SECS: '86400', FAKE_CLAUDE_BROKEN_DIR: brokenDir, FAKE_CLAUDE_FULL: '1',
  AMUX_RATE_LIMIT_SWEEP_S: '10', AMUX_RELEASE_KEEPER_EVERY_S: '10', AMUX_RELEASE_KEEPER_SETTLE_S: '6' } });
const sleep = ms => new Promise(s => setTimeout(s, ms));
const owner = () => ({ Authorization: 'Bearer ' + fs.readFileSync(path.join(amux.home, 'auth_token'), 'utf8').trim() });
let ui = '';
const uiToken = async () => ui ||= (/_AMUX_UI_TOKEN\s*=\s*['"]([^'"]+)/.exec(JSON.stringify((await amux.req('GET', '/')).body).replace(/\\"/g, '"')) || [])[1] || '';
const call = async (m, p, b) => amux.req(m, p, b, 90000, { ...owner(), 'X-Amux-UI-Token': await uiToken() });
const verb = (n, v, b = {}) => call('POST', `/api/${v === 'pause' || v === 'resume' ? 'workers' : 'sessions'}/${n}/${v}`, b);
const alive = pid => { try { process.kill(pid, 0); } catch { return false; } try { return !/^Z/.test(execFileSync('ps', ['-o', 'stat=', '-p', String(pid)], { encoding: 'utf8' }).trim()); } catch { return false; } };
const real = d => { try { return fs.realpathSync(d); } catch { return d; } };
const live = w => amux.fakeLog().filter(e => e.event === 'launch' && real(e.cwd) === real(w.dir) && alive(e.pid));
const got = text => amux.fakeLog().filter(e => (e.text || '').includes(text) || (e.argv || []).some(a => a.includes(text))).length;
const within = (what, f, ms = WAIT) => waitFor(what, f, ms).then(() => true, () => false);
const accepted = r => r.status >= 200 && r.status < 300 && r.body?.ok !== false;

// The dashboard's own send: an id that makes a retry the same message, and a Messages row.
let serial = 0;
const send = (w, text, msg_id = `m-${w.n}-${++serial}`) => verb(w.n, 'send', { text, msg_id, record_history: true })
  .catch(e => ({ status: 0, body: { error: String(e.message || e) } }));

/** Every text arrived `times` times, and what Messages says about the last one agrees. */
async function arrived(w, fault, sent, times = 1) {
  const all = Array.isArray(sent) ? sent : [sent];
  const came = await within('arrival', () => all.every(s => got(s.text) >= times));
  await sleep(1500);
  const ok = came && all.every(s => got(s.text) === times);
  let detail = null;
  if (!ok) {
    const q = (await call('GET', `/api/sessions/${w.n}/steer`).catch(() => ({}))).body;
    detail = { want: times, got: all.map(s => got(s.text)), answers: all.map(s => ({ status: s.r?.status, ...(({ ok, message, error, submission, code }) => ({ ok, message, error, submission, code }))(s.r?.body || {}) })), live: live(w).length, queue: JSON.stringify(q).slice(0, 300) };
  }
  check(w.cell, fault, ok, detail);
  return ok;
}
const say = async (w, text, id) => ({ text, r: await send(w, text, id) });
const up = w => within('up', () => live(w).length >= 1);
const words = (w, f) => `${w.n} ${f} request`;
const flag = w => path.join(brokenDir, w.n);

const FAULTS = {
  async idle(w, f) { await up(w); await arrived(w, f, await say(w, words(w, f))); },
  // The same words again are a new request once the first was taken ("continue").
  async repeat(w, f) {
    const a = await say(w, words(w, f)); await within('first', () => got(a.text) >= 1);
    const b = await say(w, words(w, f)); await arrived(w, f, b, 2);
  },
  // A client that never heard the answer sends the same message again.
  async 'same-message-retried'(w, f) {
    const a = await say(w, words(w, f), `retry-${w.n}`); await sleep(300);
    await say(w, words(w, f), `retry-${w.n}`); await arrived(w, f, a);
  },
  async busy(w, f) {
    await say(w, `${w.n} long task [busy 8]`); await sleep(800);
    const s = []; for (const i of [1, 2, 3]) s.push(await say(w, `${words(w, f)} ${i}`));
    await arrived(w, f, s);
  },
  async stopped(w, f) { await verb(w.n, 'stop'); await arrived(w, f, await say(w, words(w, f))); },
  // Stopped and the same words again: a boot takes its message under a name of its own.
  async 'stopped-repeat'(w, f) {
    await verb(w.n, 'stop'); const a = await say(w, words(w, f)); await within('first', () => got(a.text) >= 1);
    await verb(w.n, 'stop'); await arrived(w, f, await say(w, words(w, f)), 2);
  },
  async booting(w, f) {
    await verb(w.n, 'stop'); const starting = verb(w.n, 'start');
    const s = await Promise.all([1, 2, 3].map(i => say(w, `${words(w, f)} ${i}`)));
    await starting; await arrived(w, f, s);
  },
  async 'agent-killed'(w, f) { for (const e of live(w)) process.kill(e.pid, 'SIGKILL'); await arrived(w, f, await say(w, words(w, f))); },
  async 'terminal-killed'(w, f) { try { amux.tmux('kill-session', '-t', '=amux-' + w.n); } catch { /* gone */ } await arrived(w, f, await say(w, words(w, f))); },
  async 'restart-race'(w, f) { const r = verb(w.n, 'restart'); await sleep(150); const s = await say(w, words(w, f)); await r.catch(() => {}); await arrived(w, f, s); },
  // The CLI cannot start when the request comes and can a while later: nobody presses start.
  async 'cli-broken'(w, f) {
    await verb(w.n, 'stop'); fs.writeFileSync(flag(w), '');
    const s = await say(w, words(w, f)); await sleep(12000); fs.rmSync(flag(w), { force: true });
    await arrived(w, f, s);
  },
  // The turn ends on a 529 and the CLI waits at its prompt: somebody has to say go on.
  async 'api-error'(w, f) {
    if (!w.cell.endsWith('/claude')) return;   // the others keep no transcript to read it from
    await up(w); const s = await say(w, `${words(w, f)} [api error]`); await within('taken', () => got(s.text) >= 1);
    const before = amux.fakeLog().length;
    // AUTO_RESUME_API_IDLE_S (two minutes) and a sweep.
    const on = await within('continue', () => amux.fakeLog().slice(before).some(e => real(e.cwd || '') === real(w.dir) || live(w).some(l => l.pid === e.pid && /^continue/.test(e.text || ''))), 200000);
    check(w.cell, f, on, { answer: s.r?.body?.message });
  },
  // `amux land --detach` tells its own worker that a land was refused: `amux send <itself>`.
  async 'own-land-result'(w, f) {
    await up(w); const text = `amux land (detached) finished with rc 1 for ${w.n}`;
    const r = await amux.req('POST', `/api/sessions/${w.n}/send`, { text }, 60000, { ...owner(), 'X-Amux-Session': w.n });
    await arrived(w, f, { text, r });
  },
  // The CLI dies with the request taken and the work unfinished.
  async 'dies-mid-turn'(w, f) {
    await up(w); const n = amux.fakeLog().filter(e => e.event === 'launch' && real(e.cwd) === real(w.dir)).length;
    const s = await say(w, `${words(w, f)} [die]`); await within('taken', () => got(s.text) >= 1);
    const back = await within('back', () => live(w).length === 1 && amux.fakeLog().filter(e => e.event === 'launch' && real(e.cwd) === real(w.dir)).length > n);
    check(w.cell, f, back, { taken: got(s.text), live: live(w).length, answer: s.r?.body?.message });
    if (!back) await verb(w.n, 'start');
  },
  async archived(w, f) { await verb(w.n, 'archive'); await within('down', () => !live(w).length, 30000); await refusedOrArrived(w, f, await say(w, words(w, f))); },
  async 'archive-race'(w, f) { await verb(w.n, 'wake'); await up(w); const a = verb(w.n, 'archive'); const s = await say(w, words(w, f)); await a.catch(() => {}); await refusedOrArrived(w, f, s); },
  async paused(w, f) {
    await verb(w.n, 'wake'); await up(w); await verb(w.n, 'pause'); await within('down', () => !live(w).length, 30000);
    const s = await say(w, words(w, f)); await sleep(3000);
    if (!got(s.text)) { await verb(w.n, 'resume'); await verb(w.n, 'start'); }
    await arrived(w, f, s);
  },
};
// Dead is not paused, stopped or archived (owner, 2026-12-26): a worker a person put down in
// the middle of a turn stays down, through a server restart, however long amux looks at it.
async function staysDown() {
  for (const [how, bring] of [['stop', 'start'], ['pause', 'resume'], ['archive', 'wake']]) {
    await Promise.all(made.map(async w => { await verb(w.n, 'wake'); await verb(w.n, 'resume'); await verb(w.n, 'start'); await up(w); await say(w, `${w.n} long ${how} task [busy 600]`); }));
    await sleep(3000);
    await Promise.all(made.map(w => verb(w.n, how)));
    await Promise.all(made.map(w => within('down', () => !live(w).length, 60000)));
    await amux.down(); await amux.up(); await sleep(45000);
    for (const w of made) check(w.cell, `${how} in the middle of a turn: it stays down`, live(w).length === 0, { live: live(w).length });
    await Promise.all(made.map(w => verb(w.n, bring)));
  }
}
/** A worker that will not take it must say so at once: accepted means it arrives. */
async function refusedOrArrived(w, fault, s) {
  if (!accepted(s.r)) { await sleep(2000); check(w.cell, fault + ' (refused aloud)', got(s.text) === 0 && !!(s.r.body?.error || s.r.body?.message), s.r); await verb(w.n, 'wake'); return; }
  await arrived(w, fault, s);
}

/**
 * The tab cleanup of 2026-12-25: commits in a checkout of the terminal's own, more in its
 * working tree, two background jobs it was waiting for, a machine that went down. It came
 * back idle, in no queue. Each worker is told once what is left and what stopped it, the
 * request stands as stopped with its next step in Pipelines, and a worker whose work is on
 * main, is being landed, or whose request was closed hears nothing.
 */
async function leftBehind() {
  const mine = made.filter(w => !w.cell.startsWith('worktree'));
  const cases = ['left', 'landed', 'closed', 'landing'];
  // Some worker works in the repository: that is how amux knows of it.
  await call('POST', '/api/sessions', { name: 'repo-keeper', dir: repo, start: false });
  const all = mine.map((w, i) => ({ w, kind: i < 1 ? 'left' : i < 4 ? cases[i] : 'left' }));
  for (const x of all) {
    const s = await say(x.w, words(x.w, 'left-behind')); await within('taken', () => got(s.text) >= 1);
    const rows = (await call('GET', `/api/history?session=${x.w.n}&limit=50`)).body;
    x.msg = `MSG-${rows.find(r => r.text === s.text)?.id}`;
    x.wt = path.join(amux.root, 'left', x.w.n); git(repo, 'worktree', 'add', '-q', '--detach', x.wt, 'origin/main');
    fs.writeFileSync(path.join(x.wt, x.w.n + '.txt'), 'work'); git(x.wt, 'add', '.');
    x.subject = `feat: work of ${x.w.n}`;
    git(x.wt, 'commit', '-qm', `${x.subject}\n\nAmux-Request: ${x.msg}\nAmux-Session: ${x.w.n}`);
    fs.writeFileSync(path.join(x.wt, 'a'), 'an edit that was never committed');
    x.sha = git(x.wt, 'rev-parse', 'HEAD');
    if (x.kind === 'landed') { git(repo, 'commit', '-q', '--allow-empty', '-m', x.subject); git(repo, 'push', '-q', 'origin', 'main'); }
    if (x.kind === 'closed') fs.writeFileSync(path.join(amux.home, 'requests-closed.json'), JSON.stringify({ [x.msg.slice(4)]: { reason: 'not wanted' } }));
    if (x.kind === 'landing') {
      fs.mkdirSync(path.join(amux.home, 'land-pending'), { recursive: true });
      fs.writeFileSync(path.join(amux.home, 'land-pending', 'k-1-' + x.w.n), [x.wt, '', '/q', `001-${process.pid}`, 'origin', 'main', '1', x.w.n].join('\n'));
    }
    if (x.kind === 'left') {
      const logs = path.join(amux.home, 'logs', 'land'); fs.mkdirSync(logs, { recursive: true });
      fs.writeFileSync(path.join(logs, `20261225T204200Z-${x.w.n}-detached.log`), 'amux land: the gate failed: route completeness, /api/slow is not registered\n');
    }
  }
  // The machine went down with it all: every agent and the server.
  for (const x of all) for (const e of live(x.w)) process.kill(e.pid, 'SIGKILL');
  await amux.down(); await amux.up();
  const told = x => amux.fakeLog().filter(e => (e.text || '').includes('is not released') && (e.text || '').includes(x.sha.slice(0, 9)));
  for (const x of all.filter(x => x.kind === 'left')) await within('told', () => told(x).length >= 1);
  await sleep(25000);
  const page = (await call('GET', '/api/pipelines?parts=asked')).body?.asked?.rows || [];
  for (const x of all) {
    const t = told(x), row = page.find(r => r.id === x.msg);
    if (x.kind !== 'left') { check(x.w.cell, `left-behind: ${x.kind}: not told`, t.length === 0, t); continue; }
    check(x.w.cell, 'left-behind: told once, with what stopped it, the request and the uncommitted file',
      t.length === 1 && ['/api/slow', x.msg, '1 changed file', 'amux unreleased'].every(p => t[0].text.includes(p)), { times: t.length, text: t[0]?.text });
    check(x.w.cell, 'left-behind: Pipelines shows it stopped, why and what is next', row?.state === 'Stopped' && /\/api\/slow/.test(row.why) && /Next: /.test(row.why), row);
    check(x.w.cell, 'left-behind: its checkout is untouched', git(x.wt, 'rev-parse', 'HEAD') === x.sha && fs.readFileSync(path.join(x.wt, 'a'), 'utf8').startsWith('an edit'));
  }
}

// ── the workers ──
const repo = path.join(amux.root, 'repo'); fs.mkdirSync(repo, { recursive: true });
git(repo, 'init', '-q', '-b', 'main'); fs.writeFileSync(path.join(repo, 'a'), 'a'); git(repo, 'add', '.'); git(repo, 'commit', '-qm', 'one');
const origin = path.join(amux.root, 'origin.git'); fs.mkdirSync(origin); git(origin, 'init', '-q', '--bare', '-b', 'main');
git(repo, 'remote', 'add', 'origin', origin); git(repo, 'push', '-q', 'origin', 'main'); git(repo, 'fetch', '-q', 'origin');
const PROVIDERS = ['claude', 'codex', 'gemini'];
const KINDS = {
  named: (n, dir, provider) => ['/api/sessions', { name: n, dir, provider }],
  isolated: (n, dir, provider) => ['/api/sessions', { name: n, dir, provider, isolated: true }],
  scratch: (n, dir, provider) => ['/api/work', { text: `${n} first request`, provider, yolo: true }],
};
const CONFIGS = {   // each on one CLI: what differs is amux's side
  'board/claude': (n, dir) => ['/api/sessions', { name: n, dir, provider: 'claude', board: true, tags: ['chaos'] }],
  'worktree/claude': n => ['/api/sessions', { name: n, dir: repo, provider: 'claude', worktree: true }],
  'scratch-in-folder/claude': (n, dir) => ['/api/work', { text: `${n} first request`, dir }],
};
const cells = [];
for (const [k, f] of Object.entries(KINDS)) for (const p of PROVIDERS) cells.push([`${k}/${p}`, (n, d) => f(n, d, p)]);
for (const [c, f] of Object.entries(CONFIGS)) cells.push([c, f]);
const made = [];
try {
  await Promise.all(cells.filter(([c]) => only('REQUEST_CELLS', c)).map(async ([cell, f]) => {
    const n = cell.replace('/', '-'), dir = path.join(amux.root, 'work', n); fs.mkdirSync(dir, { recursive: true });
    const [route, body] = f(n, dir); const r = await call('POST', route, body);
    if (r.status !== 201) return check(cell, 'create', false, r);
    const w = { cell, n: r.body.name || n, dir };
    const info = (await call('GET', '/api/sessions/' + w.n)).body || {};
    w.dir = info.work_dir || info.cwd || info.dir || dir;
    if (cell.startsWith('worktree')) w.dir = path.join(repo, '.worktrees', w.n);
    if (route === '/api/work') await arrived(w, 'first request', { text: `${n} first request`, r });
    else if (!(await within('up', () => live(w).length === 1, 15000))) await verb(w.n, 'start');
    check(cell, 'create', await up(w), { dir: w.dir, log: amux.fakeLog().slice(-3) });
    made.push(w);
  }));
  // ── one worker's trouble ──
  await Promise.all(made.map(async w => {
    for (const [f, run] of Object.entries(FAULTS)) {
      if (!only('REQUEST_FAULTS', f)) continue;
      try { await run(w, f); } catch (e) { check(w.cell, f, false, String(e && e.stack || e)); }
      fs.rmSync(flag(w), { force: true });
    }
  }));
  // ── committed, and nobody is landing it (re-doing-z4uk, 2026-12-25) ──
  if (only('REQUEST_FAULTS', 'left-behind')) await leftBehind();
  if (only('REQUEST_FAULTS', 'stays-down')) await staysDown();
  // ── the server's trouble, for every worker at once ──
  if (only('REQUEST_FAULTS', 'server-killed')) {
    for (const [i, ms] of [40, 250, 700, 1500].entries()) {
      for (const w of made) await up(w) || await verb(w.n, 'start');
      const sent = made.map(w => ({ w, text: `${words(w, 'server-killed')} ${i}`, id: `kill-${i}-${w.n}` }));
      const posts = sent.map(s => send(s.w, s.text, s.id).then(r => { s.r = r; }));
      await sleep(ms); await amux.down(); await Promise.all(posts); await amux.up();
      // Cut off without an answer: the client still holds it and sends it again, as itself.
      await Promise.all(sent.map(async s => {
        for (let k = 0; k < 20 && !accepted(s.r); k++) { s.r = await send(s.w, s.text, s.id); if (!accepted(s.r)) await sleep(3000); }
        await arrived(s.w, `server-killed after ${ms} ms`, s);
      }));
    }
  }
} catch (e) { check('-', 'the scenario ran to its end', false, String(e && e.stack || e)); } finally { if (!process.env.REQUEST_KEEP) await amux.stop(); fs.rmSync(brokenDir, { recursive: true, force: true }); }
const failed = checks.filter(c => !c.ok);
console.log(JSON.stringify({ measured: checks.length > 0, n_considered: checks.length, failed: failed.length, artifacts: amux.root,
  failures: failed.map(c => `${c.cell} · ${c.fault}`) }, null, 1));
console.log('VERDICT:', checks.length && !failed.length ? 'PASS' : 'FAIL');
process.exit(checks.length && !failed.length ? 0 : 1);
