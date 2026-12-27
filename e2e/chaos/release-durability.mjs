#!/usr/bin/env node
// END-TO-END: a request is driven to live, and a scratch worker ends when that is proven
// (owner, 2026-12-26: "driven to completion = through the full pipeline (release)" and
// "scratch workers continue to completion/release and if theyre verified done they shiould
// complete").
//
// The first case is the owner's tab cleanup of 2026-12-25, rebuilt: re-doing-z4uk had commits
// and uncommitted edits in a checkout of its own and was waiting for two background jobs. The
// Mac went down, both jobs were gone, and it came back idle, in no queue, reading finished.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/release-durability.mjs
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { startAmux, waitFor, git } from './harness.mjs';

const checks = [];
const check = (name, ok, detail) => { checks.push({ name, ok: !!ok }); console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${ok ? '' : ' ' + JSON.stringify(detail ?? null).slice(0, 900)}`); };
const amux = await startAmux({ binary: process.env.AMUX_CHAOS_BINARY, env: {
  RUST_LOG: 'info', AMUX_ISOLATED: '0', AMUX_RS_SCHEDULER: '0', AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0',
  AMUX_STORAGE_SWEEP_SECS: '86400', FAKE_CLAUDE_FULL: '1', AMUX_RELEASE_KEEPER_EVERY_S: '8', AMUX_RELEASE_KEEPER_SETTLE_S: '10', AMUX_WORK_DONE_MINUTES: '0',
  // Archiving is the owner's; this private server has nobody to press the button.
  AMUX_ALLOW_AGENT_SESSION_DELETE: '1' } });
const sleep = ms => new Promise(s => setTimeout(s, ms));
const call = (m, p, b, h = {}) => amux.req(m, p, b, 60000, { Authorization: 'Bearer ' + fs.readFileSync(path.join(amux.home, 'auth_token'), 'utf8').trim(), ...h });
const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
const launched = n => amux.fakeLog().filter(e => e.event === 'launch' && e.cwd.split(path.sep).includes(n));
const pids = n => new Set(launched(n).map(e => e.pid));
const heard = (n, part) => { const p = pids(n); return amux.fakeLog().filter(e => p.has(e.pid) && (e.text || '').includes(part)); };
/** All it was told, whole: the stand-in logs a message line by line. */
const told = n => { const p = pids(n); return amux.fakeLog().filter(e => p.has(e.pid) && e.text).map(e => e.text).join('\n'); };
const within = (f, ms = 90000) => waitFor('it', f, ms).then(() => true, () => false);
const env = n => fs.readFileSync(path.join(amux.home, 'sessions', n + '.env'), 'utf8');
const asleep = n => /CC_ARCHIVED="?1/.test(env(n));

const repo = path.join(amux.root, 'repo'), origin = path.join(amux.root, 'origin.git');
for (const d of [repo, origin]) fs.mkdirSync(d);
git(origin, 'init', '-q', '--bare', '-b', 'main'); git(repo, 'init', '-q', '-b', 'main');
fs.writeFileSync(path.join(repo, 'a'), 'a'); git(repo, 'add', '.'); git(repo, 'commit', '-qm', 'one');
git(repo, 'remote', 'add', 'origin', origin); git(repo, 'push', '-q', 'origin', 'main'); git(repo, 'fetch', '-q', 'origin');

/** A scratch terminal working on `text`, its request's id, and its own checkout. */
async function scratch(text) {
  const r = await call('POST', '/api/work', { text, yolo: true });
  if (r.status !== 201) throw new Error('start: ' + JSON.stringify(r));
  const n = r.body.name;
  await within(() => launched(n).length > 0);
  let msg = '';
  await within(async () => { const rows = (await call('GET', `/api/history?session=${n}&limit=20`)).body; msg = rows.find?.(x => x.text === text)?.id; return !!msg; });
  return { n, msg: `MSG-${msg}`, wt: path.join(amux.home, 'work', n, 'wt') };
}
/** Commits of its own, as the commit hook stamps them. */
function work(w, subject) {
  if (!fs.existsSync(w.wt)) git(repo, 'worktree', 'add', '-q', '--detach', w.wt, 'origin/main');
  fs.writeFileSync(path.join(w.wt, w.n + '.txt'), subject); git(w.wt, 'add', '.');
  git(w.wt, 'commit', '-qm', `${subject}\n\nAmux-Request: ${w.msg}\nAmux-Session: ${w.n}`);
  return git(w.wt, 'rev-parse', 'HEAD');
}
const land = w => { git(w.wt, 'pull', '-q', '--rebase', 'origin', 'main'); git(w.wt, 'push', '-q', 'origin', 'HEAD:main'); git(repo, 'fetch', '-q', 'origin'); };
const closeByHand = (msg, reason) => { const f = path.join(amux.home, 'requests-closed.json'); const d = fs.existsSync(f) ? JSON.parse(fs.readFileSync(f, 'utf8')) : {}; d[msg.slice(4)] = { reason, by: 'worker', at: 1 }; fs.writeFileSync(f, JSON.stringify(d)); };
const pipeline = async msg => ((await call('GET', '/api/pipelines?parts=asked')).body?.asked?.rows || []).find(r => r.id === msg);

try {
  const left = await scratch('clean up the tabs'), stays = await scratch('fix the header'), landed = await scratch('fix the icons'), moving = await scratch('fix the footer');
  const cancelled = await scratch('try a new header'), chore = await scratch('look into the logs'), asks = await scratch('pick a colour');
  left.sha = work(left, 'feat(tabs): one Host tab');
  fs.writeFileSync(path.join(left.wt, 'a'), 'an edit that was never committed');
  const logs = path.join(amux.home, 'logs', 'land'); fs.mkdirSync(logs, { recursive: true });
  fs.writeFileSync(path.join(logs, `20261225T204200Z-${left.n}-detached.log`), 'amux land: the gate failed: route completeness, /api/slow is not registered\n');
  work(landed, 'fix(icons): one icon per tab'); land(landed);
  // Finished the same way, and set to the hour an owner's finished terminal stays up.
  work(stays, 'fix(header): it stays'); land(stays);
  const stayFor = m => fs.writeFileSync(path.join(amux.home, 'sessions', stays.n + '.env'), env(stays.n).replace(/^AMUX_WORK_DONE_MINUTES=.*\n?/m, '').trimEnd() + `\nAMUX_WORK_DONE_MINUTES=${m}\n`);
  stayFor(60);
  moving.sha = work(moving, 'fix(footer): it stays');
  fs.mkdirSync(path.join(amux.home, 'land-pending'), { recursive: true });
  fs.writeFileSync(path.join(amux.home, 'land-pending', 'k-1-' + moving.n), [moving.wt, '', '/q', `001-${process.pid}`, 'origin', 'main', '1', moving.n].join('\n'));
  cancelled.sha = work(cancelled, 'feat(header): a new one'); closeByHand(cancelled.msg, 'not wanted');
  await call('POST', `/api/sessions/${asks.n}/send`, { text: 'say [ask]', record_history: true });
  // Archived: a scratch terminal is set and forget, so it wakes to land and for nothing else;
  // a named worker stays down (owner, 2026-12-26).
  const forgotten = await scratch('tidy the menu'), shelved = await scratch('read the old notes');
  const named = { n: 'named-shelved', msg: 'MSG-999999', wt: path.join(amux.root, 'named-wt') };
  work(forgotten, 'fix(menu): tidy'); work(named, 'fix(named): on its own');
  await call('POST', '/api/sessions', { name: named.n, dir: named.wt, provider: 'claude' });
  for (const w of [forgotten, shelved, named]) check(`archived: ${w.n} is archived`, (await call('POST', `/api/sessions/${w.n}/archive`)).status === 200 && asleep(w.n), env(w.n));

  // One worker, two checkouts: the one being landed must not hide the one left behind.
  const twice = await scratch('two things at once');
  work(twice, 'fix(first): being landed');
  const other = { ...twice, wt: twice.wt + '-other', n: twice.n };
  other.sha = work(other, 'fix(second): left behind');
  fs.writeFileSync(path.join(amux.home, 'land-pending', 'k-2-' + twice.n), [twice.wt, '', '/q', `002-${process.pid}`, 'origin', 'main', '1', twice.n].join('\n'));

  // The machine goes down with all of it.
  for (const e of amux.fakeLog().filter(e => e.event === 'launch')) { try { process.kill(e.pid, 'SIGKILL'); } catch { /* gone */ } }
  await amux.down(); await amux.up();

  check('left behind: the worker is started and told', await within(() => heard(left.n, 'is not released').length > 0, 120000), launched(left.n).length);
  await sleep(20000);
  const t = heard(left.n, 'is not released');
  check('left behind: once, with the request, what stopped it and the uncommitted file', t.length === 1 && ['/api/slow', left.msg, '1 changed file', 'amux unreleased'].every(p => told(left.n).includes(p)), told(left.n));
  check('left behind: its checkout is as it was', git(left.wt, 'rev-parse', 'HEAD') === left.sha && fs.readFileSync(path.join(left.wt, 'a'), 'utf8').startsWith('an edit'));
  const row = await pipeline(left.msg);
  check('left behind: Pipelines says stopped, why and what is next', row?.state === 'Stopped' && /\/api\/slow/.test(row.why) && /Next: /.test(row.why), row);
  const own = (await call('GET', '/api/requests/unreleased', undefined, { 'X-Amux-Session': left.n })).body;
  check('left behind: the worker can ask for it itself, and sees only its own', own?.measured && own.unreleased.length === 1 && own.unreleased[0].worker === left.n, own);
  check('left behind: it is not called done', !asleep(left.n));

  check('being landed: not told, not called done', heard(moving.n, 'is not released').length === 0 && !asleep(moving.n));
  check('two checkouts: told of the one left behind, not of the one being landed', await within(() => heard(twice.n, 'is not released').length > 0, 60000)
    && await within(() => told(twice.n).includes('fix(second)'), 10000) && !told(twice.n).includes('fix(first)'), told(twice.n));
  const drop = spawnSync(path.join(import.meta.dirname, '../../amux'), ['unreleased', 'drop', other.sha.slice(0, 9), 'not', 'wanted'], { encoding: 'utf8', env: { ...process.env, CC_HOME: amux.home, AMUX_HOME: amux.home, AMUX_API: amux.base, AMUX_URL: amux.base, AMUX_SESSION: twice.n } });
  check('two checkouts: its worker can drop one, and the commit stays', drop.status === 0 && git(other.wt, 'rev-parse', 'HEAD') === other.sha, { out: drop.stdout, err: drop.stderr });
  check('landed: it completes by itself, and says on what proof', await within(() => asleep(landed.n), 120000) && JSON.parse(fs.readFileSync(path.join(amux.home, 'sessions', landed.n + '.meta.json'), 'utf8')).completed?.requests?.[0]?.[0] === landed.msg, env(landed.n));
  await sleep(17000); // two more passes
  check('landed, inside its hour: it stays up', !asleep(stays.n), env(stays.n));
  stayFor(0);
  check('landed, and its time is up: it completes', await within(() => asleep(stays.n), 60000), env(stays.n));
  check('landed: its agent is gone', await within(() => ![...pids(landed.n)].some(alive), 30000));
  check('cancelled: not told to go on, and it completes', await within(() => asleep(cancelled.n), 60000) && heard(cancelled.n, 'is not released').length === 0, env(cancelled.n));

  check('a chore with no commit: told which request is open', await within(() => heard(chore.n, chore.msg).length > 0, 120000), heard(chore.n, ''));
  check('a chore with no commit: not called done meanwhile', !asleep(chore.n));
  closeByHand(chore.msg, 'read them: nothing wrong');
  check('a chore closed with its result completes', await within(() => asleep(chore.n), 120000), env(chore.n));

  check('archived scratch with work left: woken and told to land it', await within(() => heard(forgotten.n, 'is not released').length === 1, 120000) && !asleep(forgotten.n), env(forgotten.n));
  check('archived scratch with nothing to land: stays asleep', asleep(shelved.n) && launched(shelved.n).length === 1, launched(shelved.n));
  check('archived named worker with work left: stays asleep', asleep(named.n) && heard(named.n, 'is not released').length === 0, env(named.n));

  check('one that asked the owner something stays, and is not told to go on', !asleep(asks.n) && heard(asks.n, 'your work is not finished').length === 0, heard(asks.n, ''));

  // The stranded one goes on, lands, and only then completes.
  git(left.wt, 'checkout', '-q', '--', 'a'); land(left);
  check('left behind, then landed: it completes', await within(() => asleep(left.n), 150000), env(left.n));
  await call('POST', `/api/sessions/${left.n}/send`, { text: 'one more thing', record_history: true });
  check('a completed terminal wakes on a message', await within(() => amux.fakeLog().some(e => (e.text || '').includes('one more thing') || (e.argv || []).some(a => a.includes('one more thing')))) && !asleep(left.n));
} catch (e) { check('the scenario ran to its end', false, String(e && e.stack || e)); } finally { await amux.stop(); }
const failed = checks.filter(c => !c.ok).length;
console.log(JSON.stringify({ measured: checks.length > 0, n_considered: checks.length, failed, artifacts: amux.root }));
console.log('VERDICT:', checks.length && !failed ? 'PASS' : 'FAIL');
process.exit(checks.length && !failed ? 0 : 1);
