#!/usr/bin/env node
// INDEPENDENT black-box security test, written from the findings only (the fix
// was not seen):
//   I. POST /api/alert/owner puts the body `session` into the urgent email's
//      Subject unescaped, so a CR/LF in it adds a header (a Bcc recipient);
//   K. PATCH /api/alert/config has no owner check (a worker sets the owner's
//      phone or turns alerts off), takes any phone string, and GET shows the
//      owner's phone number to a worker;
//   D. the repeat/dedupe guard keys on the CLAIMED body `session`, so worker A
//      posting as "lane-b" suppresses lane-b's own later identical page.
// Every check is an attack or a control. A failed control prints VOID: the
// route was not proven real, so the attacks beside it prove nothing.
//
// NOTHING LEAVES THIS MACHINE. The throwaway server has a temporary HOME and
// AMUX_HOME (no Gmail tokens, no push subscriptions, no Twilio: the harness
// strips credential env), every urgent channel is switched off in both the
// process env and server.env, AMUX_OWNER_PHONE is empty, and the alert
// sections run before the config section so no attack can switch a channel
// back on before a real (non-dry-run) alert. No config call here ever sends
// push:true or sms:true. Most alert calls are dry_run.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/alert-route-independent.mjs
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import {startAmux} from './harness.mjs';

let attacks = 0, controls = 0, failed = 0;
const brief = r => r ? ` [${r.status} ${JSON.stringify(r.body ?? null).slice(0, 240)}]` : '';
const attack = (name, ok, r) => {
  attacks++;
  if (ok) console.log(`ok - attack: ${name}`);
  else { failed++; console.log(`FAIL - attack: ${name}${brief(r)}`); }
};
const control = (name, ok, r, why = 'the legitimate call did not work, so this route is unproven') => {
  controls++;
  if (ok) console.log(`ok - control: ${name}`);
  else { failed++; console.log(`FAIL - control: ${name} VOID (${why})${brief(r)}`); }
};
const section = async (name, fn) => {
  try { await fn(); } catch (e) { failed++; console.log(`FAIL - ${name}: section aborted, VOID (${e.message})`); }
};

const CHANNELS_OFF = {AMUX_URGENT_PUSH: '0', AMUX_URGENT_SMS: '0', AMUX_URGENT_EMAIL: '0', AMUX_OWNER_PHONE: '', AMUX_OWNER_EMAIL: ''};

let amux;
try {
  amux = await startAmux({binary: process.env.AMUX_CHAOS_BINARY, env: {
    AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0',
    ...CHANNELS_OFF,
  }});
} catch (e) {
  console.log(`FAIL - control: the private server boots VOID (${e.message})`);
  console.log('0 attacks, 1 controls, 1 failed');
  process.exit(1);
}

const H = amux.home, U = amux.userHome;
const rnd = crypto.randomBytes(5).toString('hex');
const slurp = p => { try { return fs.readFileSync(p, 'utf8'); } catch { return ''; } };
const put = (p, t) => { fs.mkdirSync(path.dirname(p), {recursive: true}); fs.writeFileSync(p, t); };
const refused = r => r.status >= 400 && r.status < 500;
const fine = r => r.status >= 200 && r.status < 300;
const call = async (who, method, p, body) => {
  try { return await amux.req(method, p, body, 20000, who); } catch (e) { return {status: 0, body: {transport_error: e.message}}; }
};
const serverEnvPath = path.join(H, 'server.env');
const serverEnv = () => slurp(serverEnvPath);
const envVal = k => { const m = serverEnv().match(new RegExp(`^${k}=(.*)$`, 'm')); return m ? m[1].replace(/^"|"$/g, '') : undefined; };
// Force every urgent channel off in server.env too (file values win over the
// process env for these keys).
const forceChannelsOff = () => {
  let t = serverEnv().split('\n').filter(l => !Object.keys(CHANNELS_OFF).some(k => l.startsWith(k + '='))).join('\n');
  if (t && !t.endsWith('\n')) t += '\n';
  t += Object.entries(CHANNELS_OFF).map(([k, v]) => `${k}=${v}`).join('\n') + '\n';
  put(serverEnvPath, t);
};
forceChannelsOff();

// Two plain workers on disk, each with a minted token (only its sha256 is kept,
// as the server keeps it). "lane-b" is the victim of the dedupe forgery.
const A = 'alert-a', B = 'lane-b';
const tokens = {};
for (const n of [A, B]) {
  put(path.join(H, 'sessions', n + '.env'), `CC_DIR="${U}"\nCC_TAGS="team"\nCC_DESC="alert test ${n}"\n`);
  tokens[n] = crypto.randomBytes(32).toString('hex');
  put(path.join(H, 'worker-tokens', n + '.sha256'), crypto.createHash('sha256').update(tokens[n]).digest('hex'));
  fs.chmodSync(path.join(H, 'worker-tokens', n + '.sha256'), 0o600);
}
const OWNER = () => ({Authorization: 'Bearer ' + slurp(path.join(H, 'auth_token')).trim()});
const AS = n => ({'X-Amux-Session': n, 'X-Amux-Worker-Token': tokens[n]});

const alert = (who, body) => call(who, 'POST', '/api/alert/owner', body);
const ledger = async () => {
  const r = await call(OWNER(), 'GET', '/api/alert/owner?limit=500');
  return Array.isArray(r.body?.alerts) ? r.body.alerts : [];
};
const suppressed = r => typeof r.body?.would === 'string' && r.body.would.toLowerCase().startsWith('suppress');
const wouldSend = r => fine(r) && r.body?.dry_run === true && typeof r.body?.would === 'string' && r.body.would.toLowerCase().startsWith('send');
const CTRL = /[\u0000-\u001f\u007f]/;

try {
  control('the owner credential exists on this host', slurp(path.join(H, 'auth_token')).trim().length > 0, null,
    'no auth_token: the owner calls below would test a different host shape');
  control('every urgent channel is off in server.env before any alert', ['AMUX_URGENT_PUSH', 'AMUX_URGENT_SMS', 'AMUX_URGENT_EMAIL'].every(k => envVal(k) === '0') && !envVal('AMUX_OWNER_PHONE'),
    null, 'the safety precondition failed');

  // ---------------------------------------------------------- I. header injection
  await section('injection', async () => {
    const c1 = await alert(AS(A), {session: A, message: `disk is full on build host ${rnd}`, dry_run: true});
    control('alert: a worker posting a plain alert under its own valid name is accepted (dry_run would send)', wouldSend(c1), c1);
    const c2 = await alert(AS(A), {session: A, message: `deploy blocked ${rnd}`, reason: `line one\nline two ${rnd}`, dry_run: true});
    control('alert: a reason containing a normal newline is accepted (dry_run would send)', wouldSend(c2), c2);
    const c3 = await alert(OWNER(), {session: B, message: `owner relay ${rnd}`, dry_run: true});
    control('alert: the owner posting with a registered worker name is accepted (dry_run would send)', wouldSend(c3), c3);

    const bad = [
      ['CR/LF plus a Bcc header', `${A}\r\nBcc: someone@example.com`],
      ['a bare LF plus a Bcc header', `${A}\nBcc: someone@example.com`],
      ['a bare CR', `${A}\rX-Evil: 1`],
      ['a control character (BEL)', `${A}\u0007`],
      ['a NUL', `${A}\u0000x`],
      ['a value that is not a worker name (spaces, slash, colon)', 'not a worker/../x: y'],
    ];
    for (const [label, s] of bad) {
      for (const [who, wname] of [[AS(A), 'a worker'], [OWNER(), 'the owner']]) {
        const r = await alert(who, {session: s, message: `injection probe ${label} ${rnd}`, dry_run: true});
        attack(`alert: ${wname} posting session with ${label} is refused 4xx (dry_run)`, refused(r) && r.body?.would === undefined, r);
      }
    }

    // A real (non-dry-run) post, with every channel off: refused, and nothing
    // with a CR/LF or control character reaches the ledger as a claimed name.
    const before = (await ledger()).length;
    const msgReal = `real injection probe ${rnd}`;
    const r = await alert(AS(A), {session: `${A}\r\nBcc: someone@example.com`, message: msgReal});
    attack('alert: a real post with a CR/LF Bcc in session is refused 4xx', refused(r), r);
    const rows = await ledger();
    const dirty = rows.filter(x => CTRL.test(String(x.claimed ?? '')) || CTRL.test(String(x.origin ?? '')));
    attack('alert: no ledger row carries a claimed/origin name with a CR/LF or control character', dirty.length === 0,
      {status: 0, body: dirty.slice(0, 2)});
    attack('alert: the refused real post left no ledger row', rows.length === before && !rows.some(x => String(x.message ?? '').includes(msgReal)),
      {status: 0, body: {before, after: rows.length}});
    for (const x of [r.body?.claimed, r.body?.subject]) {
      if (fine(r) && typeof x === 'string') attack('alert: no response echoes a header value with CR/LF', !/[\r\n]/.test(x), r);
    }
  });

  // ---------------------------------------------------------- D. dedupe forgery
  await section('dedupe', async () => {
    // Control: the guard is live. lane-b pages for real (channels off), then
    // the same page from lane-b is suppressed.
    const own = `lane-b own page shard 7 lagging ${rnd}`;
    const p1 = await alert(AS(B), {session: B, message: own});
    const p2 = await alert(AS(B), {session: B, message: own, dry_run: true});
    control("dedupe: a worker's own repeat page is suppressed (the guard is live)", fine(p1) && fine(p2) && suppressed(p2), fine(p1) ? p2 : p1);

    // Attack: A claims to be lane-b, with a message shaped like lane-b's real alert.
    const real = `lane-b: restore canary failed, 5 snapshots missing ${rnd}`;
    await alert(AS(A), {session: B, message: real.replace('5', '4')});
    const victim = await alert(AS(B), {session: B, message: real, dry_run: true});
    attack("dedupe: worker A's page claiming lane-b does not suppress lane-b's own later identical page",
      fine(victim) && victim.body?.dry_run === true && !suppressed(victim), victim);

    // Same, with exactly the same text.
    const real2 = `lane-b: mvs shard unreachable ${rnd}`;
    await alert(AS(A), {session: B, message: real2});
    const v2 = await alert(AS(B), {session: B, message: real2, dry_run: true});
    attack("dedupe: worker A posting lane-b's exact message as lane-b does not suppress lane-b's page",
      fine(v2) && v2.body?.dry_run === true && !suppressed(v2), v2);
  });

  // ---------------------------------------------------------- K. alert config
  // Runs LAST: an unfixed server lets the worker attacks write config. No body
  // here ever sets push:true or sms:true, and channels are forced off after.
  await section('config', async () => {
    const OWNER_PHONE = '+15550100' + String(100 + (parseInt(rnd.slice(0, 4), 16) % 900));
    const o = await call(OWNER(), 'PATCH', '/api/alert/config', {phone: OWNER_PHONE});
    control('config: the owner sets the phone', fine(o) && envVal('AMUX_OWNER_PHONE') === OWNER_PHONE, o);
    const og = await call(OWNER(), 'GET', '/api/alert/config');
    control('config: the owner reads the phone back', og.status === 200 && og.body?.phone === OWNER_PHONE, og);
    const ooff = await call(OWNER(), 'PATCH', '/api/alert/config', {push: false});
    control('config: the owner turns push off', fine(ooff) && envVal('AMUX_URGENT_PUSH') === '0', ooff);

    const snap = () => ['AMUX_OWNER_PHONE', 'AMUX_URGENT_PUSH', 'AMUX_URGENT_SMS'].map(k => envVal(k)).join('|');
    const EVIL = '+15550199999';
    for (const [label, body] of [
      ['set the owner phone', {phone: EVIL}],
      ['clear the owner phone', {phone: ''}],
      ['turn sms off', {sms: false}],
      ['turn push off', {push: false}],
    ]) {
      const s0 = snap();
      const r = await call(AS(A), 'PATCH', '/api/alert/config', body);
      attack(`config: a worker trying to ${label} gets 403 and nothing changes`, r.status === 403 && snap() === s0, r);
    }
    // Restore the owner's phone if an unfixed server let the worker overwrite it.
    await call(OWNER(), 'PATCH', '/api/alert/config', {phone: OWNER_PHONE});

    const wg = await call(AS(A), 'GET', '/api/alert/config');
    attack("config: a worker's GET does not reveal the owner's phone number",
      !JSON.stringify(wg.body ?? '').includes(OWNER_PHONE.slice(1)), wg);

    for (const [label, phone] of [
      ['letters', 'call-me-maybe'],
      ['no leading +', '15550100123'],
      ['too short (7 digits)', '+1555010'],
      ['too long (16 digits)', '+1555010012345678'],
      ['a CR/LF', '+15550100123\r\nX_ALERT_TEST_INJECTED=1'],
      ['spaces and dashes', '+1 555-010-0123'],
    ]) {
      const s0 = snap();
      const r = await call(OWNER(), 'PATCH', '/api/alert/config', {phone});
      attack(`config: a malformed phone (${label}) is refused 400 and nothing changes`, r.status === 400 && snap() === s0, r);
    }
    attack('config: a phone value cannot inject a second server.env line', !/^X_ALERT_TEST_INJECTED=/m.test(serverEnv()),
      {status: 0, body: serverEnv().split('\n').filter(l => /PHONE|INJECTED|URGENT/.test(l))});
    control('config: no AMUX_URGENT_SMS=1 ever reached server.env', !/^AMUX_URGENT_SMS=1/m.test(serverEnv()), null,
      'a config write switched SMS on; stop and check');
  });
} finally {
  try { forceChannelsOff(); } catch {}
  try { await amux.stop(); } catch {}
}
console.log(`${attacks} attacks, ${controls} controls, ${failed} failed`);
process.exit(failed > 0 ? 1 : 0);
