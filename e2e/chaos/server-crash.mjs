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
import path from 'node:path';
import { startAmux, waitFor } from './harness.mjs';

const checks = [];
const check = (name, ok, detail) => { checks.push({ name, ok: !!ok }); console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${ok ? '' : ' ' + JSON.stringify(detail ?? null).slice(0, 500)}`); };
const sleep = ms => new Promise(s => setTimeout(s, ms));
const amux = await startAmux({ binary: process.env.AMUX_CHAOS_BINARY, env: { AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0' } });
const own = path.join(amux.home, 'shims/rmux/tmux');
const t = (...a) => execFileSync(own, a, { env: amux.env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
const call = (m, p, b) => amux.req(m, p, b, 60000);
const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
const within = (what, f, ms = 45000) => waitFor(what, f, ms).then(() => true, () => false);
const launches = dir => amux.fakeLog().filter(e => e.event === 'launch' && fs.realpathSync(e.cwd) === fs.realpathSync(dir));
const got = text => amux.fakeLog().filter(e => (e.text || '').includes(text)).length;
const screen = n => t('capture-pane', '-p', '-S', '-500', '-t', n);
const count = () => Math.max(0, ...[...screen('counter').matchAll(/tick (\d+)/g)].map(m => +m[1]));
const ps = (pid, what) => execFileSync('ps', ['-o', what + '=', '-p', String(pid)], { encoding: 'utf8' }).trim();
const running = async n => (await call('GET', '/api/sessions/' + n)).body?.running === true;

/** The process that hosts a terminal: the agent's topmost parent below the system. */
const hostOf = pid => { let p = pid; for (let i = 0; i < 8 && +ps(p, 'ppid') > 1; i++) p = +ps(p, 'ppid'); return p; };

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
  check('each terminal has a process of its own, outside the server', new Set(hosts).size === names.length && hosts.every(h => +ps(h, 'ppid') === 1 && /rmux-host/.test(ps(h, 'command'))), hosts.map(h => ps(h, 'command')));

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

  // ── killed in the middle of delivering, again and again ──
  for (let i = 1; i <= 4; i++) {
    const words = `crash round ${i} words`;
    const sending = call('POST', '/api/sessions/crash-c/send', { text: words }).then(r => r.status, () => 'cut off');
    await sleep(60 * i); await amux.down(); const answer = await sending; await amux.up();
    await within('late delivery', () => got(words) > 0, 8000);
    await sleep(1500);
    check(`round ${i}: killed while delivering: not delivered twice, and not lost once accepted`, got(words) <= 1 && (answer !== 200 || got(words) === 1), { answer, delivered: got(words) });
    console.log(`     round ${i}: answered ${answer}, delivered ${got(words)} time(s)`);
  }
  same('after four more crashes');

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
}
const failed = checks.filter(c => !c.ok).length;
console.log(JSON.stringify({ measured: checks.length > 0, n_considered: checks.length, failed, artifacts: amux.root }));
console.log('VERDICT:', checks.length && !failed ? 'PASS' : 'FAIL');
process.exit(checks.length && !failed ? 0 : 1);
