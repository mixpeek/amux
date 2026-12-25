#!/usr/bin/env node
// END-TO-END: the amux server going away never touches a worker (owner, 2026-12-25:
// "Make sure rmux and amux server are decoupled so if amux server goes down, the
// processes like Claude Code in rmux continue").
//
// Each way a server goes: frozen, asked to stop (a deploy), killed, and on macOS its
// launchd job removed, which ends everything launchd counts as the server's. In each the
// agent must be the same process and must still take words typed into its terminal.
// After it, the server must find that agent and start no second one.
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/server-down-workers.mjs
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';
import { startAmux, waitFor } from './harness.mjs';

const checks = [];
const check = (name, ok, detail) => { checks.push({ name, ok: !!ok }); console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${ok ? '' : ' ' + JSON.stringify(detail ?? null).slice(0, 600)}`); };
const binary = process.env.AMUX_CHAOS_BINARY;
const amux = await startAmux({ binary, env: { RUST_LOG: 'info', AMUX_ISOLATED: '0', AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_GHOST_RESCUE_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0' } });
const sleep = ms => new Promise(r => setTimeout(r, ms));
const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
const within = (what, f, ms = 45000) => waitFor(what, f, ms).then(() => true, () => false);
const own = path.join(amux.home, 'shims/rmux/tmux');
const tmux = (...a) => execFileSync(fs.existsSync(own) ? own : 'tmux', a, { env: amux.env, encoding: 'utf8', timeout: 15000 });
const health = async () => { try { return (await amux.req('GET', '/health', undefined, 2000)).body; } catch { return null; } };
const launches = () => amux.fakeLog().filter(e => e.event === 'launch');
const got = text => amux.fakeLog().filter(e => (e.text || '').includes(text)).length;
const label = `io.amux.chaos.server-${process.pid}`, domain = `gui/${process.getuid()}`;

/** The worker's terminal, with the server out of the picture. */
async function worksAlone(how, pid) {
  check(`${how}: the agent is still running`, alive(pid));
  const words = `typed while the server is ${how}`;
  let error = '';
  try { tmux('send-keys', '-t', '=amux-keep:', '-l', words); await sleep(400); tmux('send-keys', '-t', '=amux-keep:', 'Enter'); } catch (e) { error = String(e.message); }
  check(`${how}: the agent takes words and works on them`, await within('words', () => got(words) === 1, 10000) && !error, { error, times: got(words) });
  let screen = '';
  try { screen = tmux('capture-pane', '-p', '-t', '=amux-keep:', '-S', '-'); } catch (e) { screen = String(e.message); }
  check(`${how}: its screen can be read`, screen.includes(words), screen.slice(-300));
}

/** The server is back: it has that same agent, and only it. */
async function found(how, pid) {
  check(`after ${how}: the server answers`, await within('health', async () => !!(await health())?.pid, 90000));
  // terminal-recovery looks every 15 s; a wrong "lost" would start a second agent by now.
  await sleep(20000);
  const running = await within('running', async () => (await amux.req('GET', '/api/sessions/keep')).body?.running === true, 15000);
  check(`after ${how}: it reads as running, and it is the same agent`, running && alive(pid) && launches().length === 1, { running, alive: alive(pid), launches: launches().length });
  const words = `sent after ${how}`;
  const r = await amux.req('POST', '/api/sessions/keep/send', { text: words });
  await within('delivery', () => got(words) > 0);
  await sleep(700);
  check(`after ${how}: a message arrives once`, got(words) === 1, { times: got(words), status: r.status, body: r.body });
}

let launched = false;
try {
  const dir = path.join(amux.root, 'work', 'keep'); fs.mkdirSync(dir, { recursive: true });
  // On macOS the server that starts the worker is itself a launchd job, as on a real Mac.
  if (process.platform === 'darwin') {
    await amux.down();
    const x = s => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
    const vars = Object.entries(amux.env).filter(([k]) => k !== '_' && !k.startsWith('XPC_')).map(([k, v]) => `<key>${x(k)}</key><string>${x(v)}</string>`).join('');
    const plist = path.join(amux.root, 'server.plist');
    fs.writeFileSync(plist, `<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict><key>Label</key><string>${label}</string><key>ProgramArguments</key><array><string>${x(fs.realpathSync(binary))}</string></array><key>EnvironmentVariables</key><dict>${vars}</dict><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>5</integer><key>StandardOutPath</key><string>${x(amux.serverLog)}</string><key>StandardErrorPath</key><string>${x(amux.serverLog)}</string></dict></plist>\n`, { mode: 0o600 });
    execFileSync('/bin/launchctl', ['bootstrap', domain, plist]);
    launched = true;
    check('the server runs as a launchd job', await within('health', async () => !!(await health())?.pid, 90000));
  }
  const created = await amux.req('POST', '/api/sessions', { name: 'keep', dir, start: false });
  check('create is accepted', created.status === 201, created);
  const started = await amux.req('POST', '/api/sessions/keep/start');
  check('start is accepted', started.status < 300, started);
  check('a worker runs', await within('launch', async () => launches().length === 1 && (await amux.req('GET', '/api/sessions/keep')).body?.running === true));
  const pid = launches()[0].pid;

  const frozen = (await health()).pid;
  process.kill(frozen, 'SIGSTOP');
  await worksAlone('frozen', pid);
  process.kill(frozen, 'SIGCONT');
  await found('frozen', pid);

  for (const [how, sig] of [['asked to stop', 'SIGTERM'], ['killed', 'SIGKILL']]) {
    const was = (await health()).pid;
    process.kill(was, sig);
    check(`${how}: the server is gone`, await within('gone', () => !alive(was), 40000));
    await worksAlone(how, pid);
    if (!launched) { await amux.down(); await amux.up(); }
    await found(how, pid);
  }

  if (launched) {
    const was = (await health()).pid;
    execFileSync('/bin/launchctl', ['bootout', `${domain}/${label}`]);
    launched = false;
    check('removed: the server is gone', await within('gone', () => !alive(was), 40000));
    await sleep(10000);
    await worksAlone('removed', pid);
    check('removed: the server was away all that time', !(await health()));
    await amux.up();
    await found('removed', pid);
  }
} catch (e) {
  check('the scenario ran to its end', false, String(e && e.stack || e));
} finally {
  if (launched) spawnSync('/bin/launchctl', ['bootout', `${domain}/${label}`]);
  try { execFileSync(own, ['kill-server'], { env: { ...amux.env, RMUX_CLOSE_FLEET: '1' }, stdio: 'ignore' }); } catch { /* no rmux in this build */ }
  await amux.stop();
}
const failed = checks.filter(c => !c.ok);
console.log(JSON.stringify({ measured: checks.length > 0, n_considered: checks.length, failed: failed.length, artifacts: amux.root }));
console.log('VERDICT:', checks.length && !failed.length ? 'PASS' : 'FAIL');
process.exit(checks.length && !failed.length ? 0 : 1);
