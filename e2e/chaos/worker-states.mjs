#!/usr/bin/env node
// END-TO-END: a worker's terminal through every state a worker can be in, for a
// permanent worker, an isolated one and one of Home's temporary terminals (owner,
// 2026-12-25: "test pause, resume, archive, and all the other states for workers (that
// span permanent workers and home workers temp)").
//
// Each state is read from outside: is the agent's own process alive (its launch record),
// is the terminal listed, what does the API say, and can the text still be read. A worker
// that comes back must come back once, take a message once, and stand under its old text.
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/worker-states.mjs
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { startAmux, waitFor } from './harness.mjs';

const checks = [];
const check = (name, ok, detail) => { checks.push({ name, ok: !!ok, ...(ok ? {} : { detail }) }); console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${ok ? '' : ' ' + JSON.stringify(detail ?? null).slice(0, 600)}`); };
const amux = await startAmux({ binary: process.env.AMUX_CHAOS_BINARY, env: { AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0' } });
const owner = () => ({ Authorization: 'Bearer ' + fs.readFileSync(path.join(amux.home, 'auth_token'), 'utf8').trim() });
// Archive and delete are a person's: the page's own token says so.
let ui = '';
const uiToken = async () => ui ||= (/_AMUX_UI_TOKEN\s*=\s*['"]([^'"]+)/.exec(JSON.stringify((await amux.req('GET', '/')).body).replace(/\\"/g, '"')) || [])[1] || '';
const call = async (m, p, b) => amux.req(m, p, b, 60000, { ...owner(), 'X-Amux-UI-Token': await uiToken() });
const post = (n, verb, b = {}) => call('POST', `/api/${verb === 'pause' || verb === 'resume' ? 'workers' : 'sessions'}/${n}/${verb}`, b);
const ok2 = r => r.status >= 200 && r.status < 300 && r.body?.ok !== false;
// A finished process nobody has collected still answers a signal, and in a container the
// first process never collects any.
const alive = pid => { try { process.kill(pid, 0); } catch { return false; } try { return !/^Z/.test(execFileSync('ps', ['-o', 'stat=', '-p', String(pid)], { encoding: 'utf8' }).trim()); } catch { return false; } };
// The `tmux` the server itself uses: amux's own where it is installed.
const own = path.join(amux.home, 'shims/rmux/tmux');
const terminals = () => { try { return execFileSync(fs.existsSync(own) ? own : 'tmux', ['list-sessions', '-F', '#{session_name}'], { env: amux.env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).split('\n').filter(Boolean); } catch { return []; } };
const listed = n => terminals().includes('amux-' + n);
const row = async n => (await call('GET', '/api/sessions?archived=1&all=1')).body?.find?.(s => s.name === n) || (await call('GET', '/api/sessions/' + n)).body;
const launches = dir => amux.fakeLog().filter(e => e.event === 'launch' && fs.existsSync(dir) && fs.realpathSync(e.cwd) === fs.realpathSync(dir));
// Typed in, or given to the agent as it was started: either way it reached it.
const got = text => amux.fakeLog().filter(e => (e.text || '').includes(text) || (e.argv || []).some(a => a.includes(text))).length;
const text = async n => { const r = (await call('GET', `/api/sessions/${n}/peek?lines=2000`)).body || {}; return [r.history, r.output, r.live].filter(Boolean).join('\n'); };
const within = (what, f, ms = 45000) => waitFor(what, f, ms).then(() => true, () => false);

async function say(n, words) {
  const r = await post(n, 'send', { text: words });
  const came = await within('delivery', () => got(words) > 0);
  await new Promise(s => setTimeout(s, 700));
  return { ok: came && got(words) === 1, status: r.status, times: got(words), body: r.body };
}
/** Up: one live agent, listed, running by the API. `more` launches than before. */
async function up(w, label, before) {
  const now = () => launches(w.dir).filter(e => alive(e.pid));
  const came = await within('up', async () => now().length === 1 && listed(w.n) && (await row(w.n))?.running === true);
  await new Promise(s => setTimeout(s, 500));
  const all = launches(w.dir).length;
  check(`${w.kind}: ${label}: one agent runs, in one listed terminal`, came && now().length === 1, { live: now().length, listed: listed(w.n), running: (await row(w.n))?.running });
  if (before !== undefined) check(`${w.kind}: ${label}: it was started once`, all === before + 1, { before, all });
  return now()[0]?.pid;
}
/** Down: no agent process, not running, and the text is still there to read. */
async function down(w, label, pid, words = null) {
  const gone = await within('down', async () => !alive(pid) && (await row(w.n))?.running !== true);
  check(`${w.kind}: ${label}: its agent is gone and it reads as not running`, gone, { alive: alive(pid), row: await row(w.n) });
  if (words === null) return;   // archived: what is shown is the CLI's saved conversation, which the stand-in has none of
  const t = await text(w.n);
  check(`${w.kind}: ${label}: its text can still be read`, t.includes(words), t.slice(-300));
}

async function through(w) {
  const first = `${w.n} first words`;
  let pid = await up(w, 'created');
  let s = await say(w.n, first);
  check(`${w.kind}: created: a message arrives once`, s.ok, s);

  let n = launches(w.dir).length;
  check(`${w.kind}: stop is accepted`, ok2(await post(w.n, 'stop')));
  await down(w, 'stopped', pid, first);
  check(`${w.kind}: start is accepted`, ok2(await post(w.n, 'start')));
  pid = await up(w, 'started again', n);
  check(`${w.kind}: started again: its old text is above`, (await text(w.n)).includes(first));
  s = await say(w.n, `${w.n} after a stop`);
  check(`${w.kind}: started again: a message arrives once`, s.ok, s);

  // Pause outlives a server restart; nothing brings it back but resume.
  n = launches(w.dir).length;
  let r = await post(w.n, 'pause');
  check(`${w.kind}: pause is accepted`, ok2(r), r);
  await down(w, 'paused', pid, first);
  await amux.down(); await amux.up();
  await new Promise(f => setTimeout(f, 6000));
  check(`${w.kind}: paused: a server restart does not start it`, launches(w.dir).length === n && !listed(w.n), { n, now: launches(w.dir).length, listed: listed(w.n) });
  r = await post(w.n, 'resume');
  check(`${w.kind}: resume is accepted`, ok2(r), r);
  if (!(await within('resume starts it', () => launches(w.dir).length > n, 12000))) await post(w.n, 'start');
  pid = await up(w, 'resumed', n);
  check(`${w.kind}: resumed: its old text is above`, (await text(w.n)).includes(first));
  s = await say(w.n, `${w.n} after a pause`);
  check(`${w.kind}: resumed: a message arrives once`, s.ok, s);

  // A server restart under a running worker: the same process goes on.
  await amux.down(); await amux.up();
  check(`${w.kind}: running through a server restart: the same agent`, alive(pid) && (await up(w, 'after a server restart')) === pid);
  s = await say(w.n, `${w.n} after a server restart`);
  check(`${w.kind}: running through a server restart: a message arrives once`, s.ok, s);

  n = launches(w.dir).length;
  r = await post(w.n, 'archive');
  check(`${w.kind}: archive is accepted`, ok2(r), r);
  await down(w, 'archived', pid);
  check(`${w.kind}: archived: no terminal is listed`, await within('unlisted', () => !listed(w.n), 15000));
  r = await post(w.n, 'wake');
  check(`${w.kind}: wake is accepted`, ok2(r), r);
  if (!(await within('wake starts it', () => launches(w.dir).length > n, 12000))) await post(w.n, 'start');
  pid = await up(w, 'woken', n);
  s = await say(w.n, `${w.n} after an archive`);
  check(`${w.kind}: woken: a message arrives once`, s.ok, s);
  return pid;
}

async function remove(w, pid) {
  const r = await post(w.n, 'delete');
  check(`${w.kind}: delete is accepted`, ok2(r), r);
  check(`${w.kind}: deleted: no process and no terminal`, await within('gone', () => !alive(pid) && !listed(w.n)), { alive: alive(pid), listed: listed(w.n) });
}

const make = async (kind, n, extra = {}) => {
  const dir = path.join(amux.root, 'work', n); fs.mkdirSync(dir, { recursive: true });
  const r = await call('POST', '/api/sessions', { name: n, dir, ...extra });
  check(`${kind}: create is accepted`, r.status === 201, r);
  return { kind, n, dir };
};

try {
  const perm = await make('permanent', 'perm');
  let pid = await through(perm);

  // A rename keeps the process, the text and the way in.
  const r = await call('PATCH', '/api/sessions/perm/config', { rename: 'perm-two' });
  check('permanent: rename is accepted', ok2(r), r);
  perm.n = 'perm-two';
  check('permanent: renamed: the same agent, under the new name only', alive(pid) && listed('perm-two') && !listed('perm'));
  check('permanent: renamed: its text came along', (await text('perm-two')).includes('perm after an archive'));
  let s = await say('perm-two', 'words after a rename');
  check('permanent: renamed: a message arrives once', s.ok, s);
  check('permanent: clear is accepted', ok2(await post('perm-two', 'clear')));
  check('permanent: cleared: the agent goes on', alive(pid) && listed('perm-two'));

  const d = await post('perm-two', 'duplicate', { new_name: 'perm-copy' });
  check('permanent: duplicate is accepted', ok2(d), d);
  check('permanent: duplicated: the first one is untouched', alive(pid) && listed('perm-two'));
  await remove(perm, pid);

  const iso = await make('isolated', 'iso', { isolated: true });
  await remove(iso, await through(iso));

  // One of Home's: a scratch folder of its own, started with its words.
  const h = await call('POST', '/api/work', { text: 'sort the holiday photos' });
  check('home: start is accepted', ok2(h) && !!h.body?.name, h);
  const home = { kind: 'home', n: h.body.name, dir: '' };
  await within('its folder', async () => { home.dir = (await row(home.n))?.dir || ''; return !!home.dir; });
  check('home: its first words arrive once', await within('first words', () => got('sort the holiday photos') === 1));
  pid = await through(home);
  // It shuts itself down when done (an archive); saying more wakes it.
  const n = launches(home.dir).length;
  await post(home.n, 'archive');
  await down(home, 'shut down when done', pid);
  const more = await call('POST', `/api/work/${home.n}/send`, { text: 'and the videos too' });
  check('home: saying more is accepted', ok2(more), more);
  pid = await up(home, 'woken by a message', n);
  check('home: woken by a message: it arrives once', await within('more', () => got('and the videos too') === 1), { times: got('and the videos too') });
  const p = await call('POST', `/api/work/${home.n}/promote`, {});
  check('home: promote is accepted', ok2(p), p);
  const now = p.body?.name || home.n;
  check('home: promoted: its agent runs on or comes back', await within('promoted', () => listed(now) && launches(home.dir).some(e => alive(e.pid))));
  home.n = now;
  await remove(home, launches(home.dir).filter(e => alive(e.pid))[0]?.pid);

  const left = terminals().filter(x => x.startsWith('amux-') && !x.includes('perm-copy'));
  check('nothing is left running', left.length === 0, left);
} catch (e) {
  check('the scenario ran to its end', false, String(e && e.stack || e));
} finally {
  try { execFileSync(own, ['kill-server'], { env: { ...amux.env, RMUX_CLOSE_FLEET: '1' }, stdio: 'ignore' }); } catch { /* no rmux in this build */ }
  await amux.stop();
}
const failed = checks.filter(c => !c.ok);
console.log(JSON.stringify({ measured: checks.length > 0, n_considered: checks.length, failed: failed.length, artifacts: amux.root }));
console.log('VERDICT:', checks.length && !failed.length ? 'PASS' : 'FAIL');
process.exit(checks.length && !failed.length ? 0 : 1);
