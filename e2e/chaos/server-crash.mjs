// The amux server dies without warning; the terminals do not notice.
//
//   AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/server-crash.mjs
//
// Owner, 2026-12-25: "if amux server crashes, rmux is fine (since they're
// decoupled, the processes continue just like tmux)". `amux.down()` is SIGKILL to
// the server's whole process group, so nothing gets to tidy up. While it is down
// the agents run on, and every terminal can be read, typed into, attached to and
// started. When it is back it finds the same processes and starts nothing twice.
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { startAmux, waitFor } from './harness.mjs';

const checks = [];
const check = (name, ok, detail) => { checks.push({ name, ok: !!ok }); console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${ok ? '' : ' ' + JSON.stringify(detail ?? null).slice(0, 500)}`); };
const sleep = ms => new Promise(s => setTimeout(s, ms));
// A copy of its own, which the test can replace as a deploy does.
const bin = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'amux-chaos-bin-')), 'amux-server');
const deploy = when => { fs.copyFileSync(process.env.AMUX_CHAOS_BINARY, bin + '.new'); fs.chmodSync(bin + '.new', 0o755); fs.utimesSync(bin + '.new', when, when); fs.renameSync(bin + '.new', bin); };
deploy(1_700_000_000);
const amux = await startAmux({ binary: bin, env: { AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0', AMUX_ISOLATED_RUN: 'terminal-recovery' } });
const own = path.join(amux.home, 'shims/rmux/tmux');
const t = (...a) => execFileSync(own, a, { env: amux.env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
const call = (m, p, b) => amux.req(m, p, b, 60000);
// A finished process nobody has collected still answers a signal, and in a container the
// first process never collects any.
const alive = pid => { try { process.kill(pid, 0); } catch { return false; } try { return !/^Z/.test(execFileSync('ps', ['-o', 'stat=', '-p', String(pid)], { encoding: 'utf8' }).trim()); } catch { return false; } };
const within = (what, f, ms = 45000) => waitFor(what, f, ms).then(() => true, () => false);
const launches = dir => amux.fakeLog().filter(e => e.event === 'launch' && fs.realpathSync(e.cwd) === fs.realpathSync(dir));
const got = text => amux.fakeLog().filter(e => (e.text || '').includes(text)).length;
const screen = n => t('capture-pane', '-p', '-S', '-500', '-t', n);
const count = () => Math.max(0, ...[...screen('counter').matchAll(/tick (\d+)/g)].map(m => +m[1]));
const ps = (pid, what) => execFileSync('ps', ['-o', what + '=', '-p', String(pid)], { encoding: 'utf8' }).trim();
const running = async n => (await call('GET', '/api/sessions/' + n)).body?.running === true;

/** The process that hosts a terminal, among the agent's parents. */
const hostOf = pid => { let p = pid; for (let i = 0; i < 8 && p > 1; i++) { if (/rmux-host/.test(ps(p, 'command'))) return p; p = +ps(p, 'ppid'); } return 0; };

/** Attach as a person does, on a real pty, type a line, leave; what was shown. */
const attach = (name, words) => new Promise(res => {
  const py = `import os,pty,sys,time,select
pid,fd=pty.fork()
if pid==0: os.execv(sys.argv[1],[sys.argv[1],'attach','-t',sys.argv[2]])
out=b'';start=time.time();sent=left=False
while time.time()-start<7:
    if select.select([fd],[],[],0.2)[0]:
        try: d=os.read(fd,65536)
        except OSError: break
        if not d: break
        out+=d
    if not sent and time.time()-start>1.5: os.write(fd,sys.argv[3].encode()+b'\\r'); sent=True
    if not left and time.time()-start>4: os.write(fd,b'\\x02d'); left=True
sys.stdout.buffer.write(out)`;
  let out = '';
  const p = spawn('python3', ['-c', py, own, name, words], { env: { ...amux.env, TERM: 'xterm-256color' } });
  p.stdout.on('data', d => { out += d; }); p.on('exit', () => res(out));
});

const names = ['crash-a', 'crash-b', 'crash-c'];
const dir = n => path.join(amux.root, 'work-' + n);
try {
  check('the server uses rmux', fs.existsSync(own) && /rmux/.test(t('-V')), own);
  for (const n of names) {
    fs.mkdirSync(dir(n), { recursive: true });
    const r = await call('POST', '/api/sessions', { name: n, dir: dir(n), provider: 'claude', start: true });
    if (r.status >= 300) throw new Error('create ' + n + ': ' + JSON.stringify(r));
    if (!(await running(n))) await call('POST', `/api/sessions/${n}/start`, {});
  }
  t('new-session', '-d', '-s', 'counter', 'i=0; while :; do i=$((i+1)); echo "tick $i"; sleep 0.2; done');
  for (const n of names) check(`${n}: runs`, await within('up', async () => launches(dir(n)).some(e => alive(e.pid)) && await running(n)));
  const agent = Object.fromEntries(names.map(n => [n, launches(dir(n)).filter(e => alive(e.pid))[0]?.pid]));
  const began = Object.fromEntries(names.map(n => [n, launches(dir(n)).length]));
  const same = label => { for (const n of names) check(`${label}: ${n}: the same agent process`, alive(agent[n]) && launches(dir(n)).length === began[n], { alive: alive(agent[n]), launches: launches(dir(n)).length, began: began[n] }); };
  const hosts = names.map(n => hostOf(agent[n]));
  check('each terminal has a process of its own, outside the server', new Set(hosts).size === names.length && hosts.every(h => h > 1 && +ps(h, 'pgid') === h), hosts);

  // ── down ──
  const before = count();
  await amux.down();
  check('the server is gone', !(await amux.req('GET', '/health', undefined, 1500).then(() => true, () => false)));
  await sleep(3000);
  same('down');
  const later = count();
  check('down: a running command goes on printing', later >= before + 5, { before, later });
  const list = t('list-sessions', '-F', '#{session_name}').split('\n');
  check('down: every terminal is still listed', names.every(n => list.includes('amux-' + n)), list);
  t('send-keys', '-t', 'amux-crash-a', '-l', 'typed while down'); t('send-keys', '-t', 'amux-crash-a', 'Enter');
  check('down: what is typed reaches the agent, once', await within('typed', () => got('typed while down') > 0, 10000) && got('typed while down') === 1, got('typed while down'));
  const seen = await attach('amux-crash-b', 'attached while down');
  check('down: attach shows the terminal', seen.length > 200, seen.slice(0, 200));
  check('down: attach: what a person types arrives, once', await within('attached', () => got('attached while down') > 0, 10000) && got('attached while down') === 1, got('attached while down'));
  check('down: leaving attach leaves the agent running', alive(agent['crash-b']));
  t('new-session', '-d', '-s', 'born-down', 'echo born; sleep 600');
  check('down: a new terminal starts', await within('born', () => screen('born-down').includes('born'), 10000));

  // A deploy puts a new program in place of the one the terminals run.
  const real = fs.realpathSync(own), next = real + '.next';
  fs.copyFileSync(real, next); fs.chmodSync(next, 0o755); fs.renameSync(next, real);
  const swapped = count();
  await sleep(1500);
  same('program replaced');
  check('program replaced: a running terminal answers and goes on', count() > swapped, { swapped, now: count() });

  // ── back ──
  await amux.up();
  for (const n of names) check(`back: ${n}: shown running`, await within('running', () => running(n)));
  await sleep(3000);
  same('back');
  check('back: what happened while it was down can be read in amux', await within('peek', async () => { const r = (await call('GET', '/api/sessions/crash-a/peek?lines=2000')).body || {}; return [r.history, r.output, r.live].join('\n').includes('typed while down'); }));
  for (const n of names) {
    const words = `${n} after the crash`;
    await call('POST', `/api/sessions/${n}/send`, { text: words });
    const came = await within('sent', () => got(words) > 0);
    await sleep(700);
    check(`back: ${n}: a message arrives once`, came && got(words) === 1, got(words));
  }

  // ── killed in the middle of delivering, at one moment after another ──
  // From before the server has the message to after it is in: typed and not yet sent is
  // in there, whatever the machine's speed.
  const seen2 = {};
  // `null` waits until the words are on the screen, and kills it there and then.
  for (const [i, ms] of [60, 300, null, 800, null, 1500, null, null, 3000].entries()) {
    const words = `crash round ${i} words`;
    const sending = call('POST', '/api/sessions/crash-c/send', { text: words }).then(r => r.status, () => 'cut off');
    if (ms) await sleep(ms); else for (let t0 = Date.now(); Date.now() - t0 < 20000 && !screen('amux-crash-c').includes(words) && !got(words);) await sleep(1);
    const typed = screen('amux-crash-c').includes(words), had = got(words);
    await amux.down(); const answer = await sending; await amux.up();
    await within('late delivery', () => got(words) > 0, 15000);
    await sleep(1500);
    const state = had ? 'after it was in' : typed ? 'typed, not sent' : 'before it was typed';
    seen2[state] = (seen2[state] || 0) + 1;
    check(`killed ${ms ? ms + " ms into a send" : "as the words appeared"} (${state}): not twice, and not lost once accepted or typed`, got(words) <= 1 && (!(answer === 200 || typed || had) || got(words) === 1), { answer, typed, delivered: got(words) });
  }
  console.log('     the moments it was killed at: ' + JSON.stringify(seen2));
  same('after nine more crashes');

  // ── a deploy: every terminal goes on as the new program, under the same worker ──
  await amux.down(); deploy(1_700_000_100); await amux.up();
  const builds = () => t('list-sessions', '-F', '#{host_build}').split('\n').filter(Boolean);
  const was = builds();
  check('deploy: the running terminals name the program they began with', was.length >= names.length && was.every(Boolean), was);
  check('deploy: every terminal is on the new program', await within('updated', () => new Set(builds()).size === 1 && builds()[0] !== was[0], 150000), builds());
  same('deploy');
  const from = count(); await sleep(1500);
  check('deploy: a running command goes on printing', count() > from, { from, now: count() });
  for (const n of names) {
    const words = `${n} after the deploy`;
    await call('POST', `/api/sessions/${n}/send`, { text: words });
    const came = await within('sent', () => got(words) > 0);
    await sleep(700);
    check(`deploy: ${n}: a message arrives once`, came && got(words) === 1, got(words));
  }
  let state;
  check('deploy: amux says so', await within('said', async () => { state = (await call('GET', '/api/resources')).body?.terminals; return state?.measured && state.updating === 0 && state.current === state.total && !state.stopped; }, 90000), state);

  // ── and the other way: one terminal dies, the rest and the server do not ──
  process.kill(hosts[2], 'SIGKILL');
  const rest = count();
  await sleep(2000);
  check('one terminal killed: the others run on', alive(agent['crash-a']) && alive(agent['crash-b']) && count() > rest);
  check('one terminal killed: the server answers', (await amux.req('GET', '/health')).status === 200);
} catch (e) {
  check('the scenario ran to its end', false, String(e && e.stack || e));
} finally {
  try { execFileSync(own, ['kill-server'], { env: { ...amux.env, RMUX_CLOSE_FLEET: '1' }, stdio: 'ignore' }); } catch { /* none left */ }
  await amux.stop();
  fs.rmSync(path.dirname(bin), { recursive: true, force: true });
}
const failed = checks.filter(c => !c.ok).length;
console.log(JSON.stringify({ measured: checks.length > 0, n_considered: checks.length, failed, artifacts: amux.root }));
console.log('VERDICT:', checks.length && !failed ? 'PASS' : 'FAIL');
process.exit(checks.length && !failed ? 0 : 1);
