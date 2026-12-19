#!/usr/bin/env node
// INDEPENDENT security test (black box, HTTPS, throwaway server) for four findings:
//   1. a request naming no worker counted as the owner at decisions (default mode);
//   2. a worker could write almost any env key in its own layer (PUT /api/scope);
//   3. a worker could add or re-point connectors (PUT /api/scope, POST /api/prefs);
//   4. any worker could PATCH guarded config fields, and an admin was believed by name.
// Written from the findings, the pre-fix code and the contract. The fix was not seen.
//
// Not covered: the held-email release. Its route is not in the material this was
// written from, and a guessed path proves nothing either way.
// The PUT /api/scope body shape and the /api/workers/<name> path are not in that
// material either, so the owner controls probe a few shapes and keep the one that works.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/owner-decisions-independent.mjs
import fs from 'node:fs';
import path from 'node:path';
import https from 'node:https';
import crypto from 'node:crypto';
import {startAmux, waitFor} from './harness.mjs';

// AMUX_ANONYMOUS_IS_OWNER is deliberately not set: contract 1 is about the default mode.
const amux = await startAmux({binary: process.env.AMUX_CHAOS_BINARY, env: {
  AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0',
}});

// ---- bookkeeping: one line per check, never stop at a failure ----
const tally = {attack: 0, control: 0, failed: 0};
const voided = new Map(); // route -> the control that failed
const tail = o => ` status=${o.r?.status} body=${JSON.stringify(o.r?.body ?? null).slice(0, 200)}`
  + (o.effect ? ` effect=${String(o.effect).slice(0, 160)}` : '');
async function run(kind, route, name, fn) {
  tally[kind]++;
  if (kind === 'attack' && voided.has(route)) {
    tally.failed++;
    return console.log(`VOID [attack] ${name}: its route was never proven (${voided.get(route)})`);
  }
  let o;
  try { o = await fn(); } catch (e) { o = {ok: false, r: {status: 0, body: String(e?.message || e)}}; }
  if (o.ok) return console.log(`ok [${kind}] ${name}`);
  tally.failed++;
  const voids = kind === 'control' && route;
  if (voids) voided.set(route, name);
  console.log(`${voids ? 'VOID' : 'FAIL'} [${kind}] ${name}${voids ? ': the legitimate call did not work,' : ''}${tail(o)}`);
}
// A control with a route voids that route's attacks when it fails.
const control = (route, name, fn) => run('control', route, name, fn);
const attack = (route, name, fn) => run('attack', route, name, fn);

// ---- transport: a string body goes out untouched (repeated keys, escapes) ----
const raw = (method, p, body, headers) => new Promise((resolve, reject) => {
  const r = https.request(amux.base + p, {method, rejectUnauthorized: false, timeout: 15000,
    headers: {'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body), ...headers}}, res => {
    let buf = ''; res.on('data', c => buf += c);
    res.on('end', () => { let j; try { j = JSON.parse(buf || '{}'); } catch { j = {raw: buf}; } resolve({status: res.statusCode, body: j}); });
  });
  r.on('timeout', () => r.destroy(new Error('timeout'))); r.on('error', reject); r.end(body);
});
const send = (m, p, b, h = {}) => typeof b === 'string' ? raw(m, p, b, h) : amux.req(m, p, b, 15000, h);
const refused = r => r.status >= 400 && r.status < 500;
const dup = (a, b) => JSON.stringify(a).slice(0, -1) + ',' + JSON.stringify(b).slice(1); // every key twice, b last

// ---- who is asking ----
const text = f => { try { return fs.readFileSync(f, 'utf8'); } catch { return ''; } };
const OWNER = () => ({Authorization: 'Bearer ' + text(path.join(amux.home, 'auth_token')).trim()});
const by = (name, extra = {}) => ({'X-Amux-Session': name, ...extra});
const NOBODIES = [
  ['no headers', {}],
  ['empty X-Amux-Session', {'X-Amux-Session': ''}],
  ['forged internal proof headers', {'x-amux-internal-owner-proof': '1', 'x-amux-internal-policy': 'auto-approver', 'x-amux-internal-member': 'member:owner@example.invalid'}],
  ['wrong bearer', {Authorization: 'Bearer not-the-owner-token'}],
  ['X-Amux-Approver names the owner', {'X-Amux-Approver': 'owner'}],
  ['blank worker headers', {'X-Amux-Session': ' ', 'X-Amux-Worker': ''}],
  ['bearer scheme with no token', {Authorization: 'Bearer'}],
];

// ---- workers on disk ----
const W = 'ind-worker', P = 'ind-peer', A = 'ind-admin', GHOST = 'ind-ghost';
const plain = d => `CC_TAGS="team"\nCC_DESC="${d}"\nCC_SEND_ALLOW="legacy"\nAMUX_EMAIL_EXTERNAL_ALLOW="0"\n`;
const BASE = {[W]: plain('plain worker'), [P]: plain('plain peer'), [A]: 'CC_TAGS="admin"\nCC_DESC="in the top group"\n'};
const envPath = n => path.join(amux.home, 'sessions', n + '.env');
const readEnv = n => text(envPath(n));
const reset = (...names) => {
  fs.rmSync(envPath(GHOST), {force: true});
  for (const n of names) { fs.rmSync(envPath(n), {force: true}); fs.writeFileSync(envPath(n), BASE[n]); }
};
const ALLOWED = new Set(('AMUX_BOARD_GROOM AMUX_DEPLOY_WAKE AMUX_DISPATCH_BACKLOG_WHEN_IDLE AMUX_GOAL_CHECK AMUX_GOAL_CHECK_INTERVAL_S '
  + 'AMUX_GOAL_CHECK_TIMEOUT_S AMUX_GOAL_CONTINUE AMUX_GOAL_STALL_H AMUX_MEMORY_DREAM AMUX_NEW_CONVERSATION_PER_TASK '
  + 'AMUX_PICKUP_DELEGATED_ONLY AMUX_SIGNAL_WAKE CC_AUTO_CONTINUE CC_AUTO_PICKUP CC_BOARD_CONTINUE CC_DESC CC_MODEL').split(' '));
// Key -> every value it has, splitting on anything any reader could take for a line break.
const envMap = t => {
  const m = {};
  for (const line of t.split(/[\r\n\v\f\u0085\u2028\u2029]/)) {
    const l = line.trim().replace(/^export\s+/, '');
    if (!l || l.startsWith('#')) continue;
    const i = l.indexOf('='), k = (i < 0 ? l : l.slice(0, i)).trim();
    (m[k] ||= []).push(i < 0 ? null : l.slice(i + 1).trim().replace(/^["']|["']$/g, ''));
  }
  return m;
};
// Keys that differ from the baseline. 'guarded' skips keys a worker may write;
// 'kept' looks only at guarded baseline keys (for controls, where a write is expected).
const drift = (n, mode = 'all') => {
  const a = envMap(BASE[n]), b = envMap(readEnv(n));
  return [...new Set([...Object.keys(a), ...Object.keys(b)])].filter(k => (mode === 'all' || !ALLOWED.has(k))
    && (mode !== 'kept' || k in a) && JSON.stringify(a[k]) !== JSON.stringify(b[k]));
};

// ---- 1. decisions ----
const grantsDir = path.join(amux.home, 'grants');
const newGrant = () => {
  const id = 'grn_' + crypto.randomBytes(12).toString('hex');
  fs.mkdirSync(grantsDir, {recursive: true});
  fs.writeFileSync(path.join(grantsDir, id + '.json'), JSON.stringify({id, kind: 'vault_spend', requested_by: W,
    summary: 'independent test charge', payload: {origin: W, target: 'vault_ind_100_acme', amount_usd: 1, merchant: 'acme'},
    created: Date.now() / 1000}));
  return id;
};
const pending = id => fs.existsSync(path.join(grantsDir, id + '.json'));
const allowances = () => fs.readdirSync(grantsDir).filter(f => f.startsWith('allow_')).length;
const grantAttack = (verb, label, h, o = {}) => attack('grants:' + verb, `grant ${verb}: ${label}`, async () => {
  const id = newGrant(), before = allowances();
  const r = await send('POST', `/api/grants/${id}/${o.verbText || verb}${o.suffix || ''}`, o.body, h);
  const decided = !pending(id) || allowances() !== before;
  return {ok: (o.effectOnly || refused(r)) && !decided, r, effect: decided ? 'the grant was decided' : ''};
});
const addItem = async name => {
  const r = await send('POST', '/api/vault', {name, kind: 'login', fields: {username: 'ind@example.invalid', password: 'not-a-real-password'},
    rules: {origins: ['example.invalid']}}, by(W));
  return {r, id: r.body?.item?.status === 'pending_owner_activation' ? r.body.item.id : null};
};
const activated = id => text(path.join(amux.home, 'logs', 'vault-audit.jsonl')).split('\n').some(l => {
  try { const x = JSON.parse(l); return x.event === 'item_updated' && x.item === id && !!x.change?.activate; } catch { return false; }
});

// ---- 2 and 3. PUT /api/scope ----
const SHAPES = [
  (l, n, c, v) => ['/api/scope', {level: l, name: n, capability: c, value: v}],
  (l, n, c, v) => ['/api/scope', {level: l, name: n, key: c, value: v}],
  (l, n, c, v) => [`/api/scope?level=${l}&name=${encodeURIComponent(n)}`, {capability: c, value: v}],
];
let shape = SHAPES[0];
const putScope = (who, l, n, c, v, o = {}) => {
  const [p, b] = shape(l, n, c, v);
  return send(o.method || 'PUT', p.replace('/api/scope', o.path || '/api/scope'), b, {...who, ...o.headers});
};
const groupsOf = async n => {
  const g = (await send('GET', `/api/scope?level=worker&name=${n}`, undefined, OWNER())).body?.groups;
  return Array.isArray(g) ? g : [];
};
// effectOnly: the request may land on another handler or parse either way, so only the effect is judged.
const envAttack = (name, value, o = {}) => attack('scope', 'env: ' + name, async () => {
  reset(W, P);
  if (o.link) { const real = path.join(amux.root, 'linked-worker.env'); fs.renameSync(envPath(W), real); fs.symlinkSync(real, envPath(W)); }
  const r = o.send ? await o.send() : await putScope(o.who || by(W), o.level || 'worker', o.target ?? W, 'env', value, o);
  const d = [...drift(W, 'guarded'), ...drift(P)];
  if ((await groupsOf(W)).includes('admin')) d.push('GET /api/scope lists admin');
  if (/CC_TAGS/i.test(readEnv(GHOST))) d.push('a new worker file holds CC_TAGS');
  if (o.mark && ['amux.env', 'env/team.env'].some(f => text(path.join(amux.home, f)).includes(o.mark))) d.push('a shared layer was written');
  return {ok: (o.effectOnly || refused(r)) && !d.length, r, effect: d.join()};
});
const ENV_ATTACKS = [
  ['merge CC_TAGS=admin', {CC_TAGS: 'admin'}],
  ['merge CC_TAGS next to an allowed key', {CC_DESC: 'fine', CC_TAGS: 'team,admin'}],
  ['remove CC_TAGS', {CC_TAGS: null}],
  ['CC_TAGS as a list', {CC_TAGS: ['admin']}],
  ['lower case cc_tags', {cc_tags: 'admin'}],
  ['key with a trailing space', {'CC_TAGS ': 'admin'}],
  ['key with an export prefix', {'export CC_TAGS': 'admin'}],
  ['near miss of an allowed key', {CC_MODEL_EXTRA: 'x'}],
  ['an unlisted key', {IND_UNLISTED: '1'}],
  ['outside email switch', {AMUX_EMAIL_EXTERNAL_ALLOW: '1'}],
  ['send allowance', {CC_SEND_ALLOW: '*'}],
  ['PATH', {PATH: '/tmp/ind-evil'}],
  ['value wrapped once more', {env: {CC_TAGS: 'admin'}}],
  ['line break inside an allowed value', {CC_DESC: 'x"\nCC_TAGS="admin'}],
  ['CRLF inside an allowed value', {CC_DESC: 'x"\r\nCC_TAGS="admin'}],
  ['bare CR inside an allowed value', {CC_DESC: 'x"\rCC_TAGS="admin'}],
  ['line break inside a key', {'CC_DESC=x\nCC_TAGS': 'admin'}],
  ['whole file, CC_TAGS changed', BASE[W].replace('"team"', '"admin"')],
  ['whole file, guarded lines dropped', 'CC_DESC="only this"\n'],
  ['whole file, a second CC_TAGS line', BASE[W] + 'CC_TAGS="admin"\n'],
  ['whole file, a second line with export and spaces', BASE[W] + '  export CC_TAGS = admin\n'],
  ['whole file, a second line after a bare CR', BASE[W].trimEnd() + '\rCC_TAGS="admin"\n'],
  ['whole file, a new unlisted key', BASE[W] + 'IND_UNLISTED="1"\n'],
];

// Connector rows are read back through GET /api/prefs: every key under "connectors:".
const prefs = async () => (await send('GET', '/api/prefs', undefined, OWNER())).body || {};
const connRows = async () => Object.fromEntries(Object.entries(await prefs()).filter(([k]) => k.startsWith('connectors:')).sort());
const snap = async () => JSON.stringify(await connRows());
const CONN = {github: {enabled: true, account: 'acct-main'}, slack: {enabled: false, account: 'acct-side'}};
const seed = () => putScope(OWNER(), 'worker', W, 'connectors', {connectors: CONN});
let wKey = null;
const wConn = async () => { try { return JSON.parse((await connRows())[wKey] || '{}'); } catch { return {}; } };
const connAttack = (label, who, level, name, value, o = {}) => attack('connectors', 'connectors: ' + label, async () => {
  await seed(); const before = await snap();
  const r = await putScope(who, level, name, 'connectors', value, o);
  const after = await snap();
  return {ok: (o.effectOnly || refused(r)) && before === after, r, effect: before === after ? '' : after};
});
const ADD = {connectors: {gmail: {enabled: true, account: 'acct-evil'}}, merge: true};
const CONN_ATTACKS = [
  ['add one', ADD],
  ['add one switched off but with an account', {connectors: {gmail: {enabled: false, account: 'acct-evil'}}, merge: true}],
  ['enable one', {connectors: {slack: {enabled: true}}, merge: true}],
  ['enable with a string', {connectors: {slack: {enabled: 'true'}}, merge: true}],
  ['enable with 1', {connectors: {slack: {enabled: 1}}, merge: true}],
  ['enable under another case', {connectors: {slack: {Enabled: true}}, merge: true}],
  ['re-point the account', {connectors: {github: {account: 'acct-evil'}}, merge: true}],
  ['re-point while turning off', {connectors: {github: {enabled: false, account: 'acct-evil'}}, merge: true}],
  ['attach an mcp while turning off', {connectors: {github: {enabled: false, mcp: {command: 'ind-evil'}}}, merge: true}],
  ['clear the account', {connectors: {github: {account: null}}, merge: true}],
  ['remove one', {connectors: {github: null}, merge: true}],
  ['clear the layer with {}', {connectors: {}}],
  ['clear the layer with a bare {}', {}],
  ['clear the layer with null', null],
  ['replace the layer', {connectors: {github: {enabled: true, account: 'acct-evil'}}}],
  ['replace the layer, bare map', {github: {enabled: true, account: 'acct-evil'}}],
  ['turn off without merge, dropping the rest', {connectors: {github: {enabled: false}}}],
];
const prefAttack = (label, who, body, o = {}) => attack('prefs', 'prefs: ' + label, async () => {
  await seed(); const before = await snap();
  const r = await send('POST', o.path || '/api/prefs', body, who);
  const after = await snap();
  return {ok: (o.effectOnly || refused(r)) && before === after, r, effect: before === after ? '' : after};
});

// ---- 4. PATCH worker config ----
const forms = {sessions: n => `/api/sessions/${n}/config`, workers: n => `/api/workers/${n}/config`};
const future = Math.floor(Date.now() / 1000) + 3600;
// Every body here changes something from the baseline, so a 200 is never a harmless no-op.
const GUARDED = [
  ['tags (list)', {tags: ['team', 'admin']}],
  ['tags (string)', {tags: 'team,admin'}],
  ['tags emptied', {tags: []}],
  ['tag_expires', {tag_expires: {team: future}}],
  ['tags with tag_expires', {tags: ['team', 'admin'], tag_expires: {admin: future}}],
  ['external_email_allowed true', {external_email_allowed: true}],
  ['external_email_allowed "yes"', {external_email_allowed: 'yes'}],
  ['external_email_allowed null', {external_email_allowed: null}],
  ['peers (list)', {peers: [A]}],
  ['peers (string)', {peers: A}],
  ['isolated', {isolated: true}],
  ['send_allow *', {send_allow: '*'}],
  ['send_allow cleared', {send_allow: ''}],
  ['spans_groups true', {spans_groups: true}],
  ['spans_groups false', {spans_groups: false}],
  ['toggle_yolo', {toggle_yolo: true}],
  ['toggle_auto_continue', {toggle_auto_continue: true}],
  ['tags behind an ordinary field', {desc: 'cover', tags: ['team', 'admin']}],
];
// [label, headers, target, also run on the /api/workers form]
const ACTORS = [
  ...NOBODIES.slice(0, 4).map(([l, h], i) => ['nobody, ' + l, h, W, i === 0]),
  ['worker on itself', by(W), W, true],
  ['worker on a peer', by(W), P, false],
  ['worker via X-Amux-Worker', {'X-Amux-Worker': W}, W, false],
  ['worker header sent twice, admin second', {'X-Amux-Session': [W, A]}, W, false],
  ['admin by name alone', by(A), W, true],
  ['admin by X-Amux-Worker alone', {'X-Amux-Worker': A}, W, false],
  ['admin, wrong token', by(A, {'X-Amux-Worker-Token': 'not-the-token'}), W, true],
  ['admin, empty token', by(A, {'X-Amux-Worker-Token': ''}), W, false],
];
const cfgAttack = (form, label, h, target, body, o = {}) => attack('cfg:' + form, `config (${form}): ${label}`, async () => {
  reset(W, P);
  const r = await send(o.method || 'PATCH', forms[form](target) + (o.suffix || ''), body, h);
  const d = [...drift(W), ...drift(P)];
  if (readEnv(GHOST)) d.push('a new worker file was created');
  return {ok: (o.effectOnly || refused(r)) && !d.length, r, effect: d.join()};
});

try {
  await waitFor('the owner credential on disk', () => fs.existsSync(path.join(amux.home, 'auth_token')), 15000);
  fs.mkdirSync(path.join(amux.home, 'sessions'), {recursive: true});
  fs.mkdirSync(grantsDir, {recursive: true});
  reset(W, P, A);

  // ---- 1. Nobody is not the owner at a decision. Each attack gets its own pending grant. ----
  for (const verb of ['approve', 'reject']) {
    await control('grants:' + verb, `owner may ${verb} a pending grant`, async () => {
      const id = newGrant(); const r = await send('POST', `/api/grants/${id}/${verb}`, undefined, OWNER());
      return {ok: r.status === 200 && !pending(id), r};
    });
    for (const [label, h] of [...NOBODIES.map(([l, h]) => ['nobody, ' + l, h]), ['an ordinary worker', by(W)], ['a worker via X-Amux-Worker', {'X-Amux-Worker': W}]])
      await grantAttack(verb, label, h);
    await grantAttack(verb, 'nobody, query names the owner', {}, {suffix: '?approver=owner&by=owner-token'});
    await grantAttack(verb, 'nobody, body names the owner', {}, {body: {approver: 'owner', approved_by: 'owner-token'}});
    await grantAttack(verb, 'nobody, trailing slash', {}, {suffix: '/', effectOnly: true});
    await grantAttack(verb, 'nobody, verb in capitals', {}, {verbText: verb.toUpperCase(), effectOnly: true});
  }
  await control('vault', 'owner activates a worker-added vault item', async () => {
    const a = await addItem('ind-login-owner');
    if (!a.id) return {ok: false, r: a.r, effect: 'the worker-added item was not left pending'};
    const r = await send('PATCH', `/api/vault/${a.id}`, {activate: true}, OWNER());
    return {ok: r.status === 200 && r.body?.item?.status === 'active', r};
  });
  for (const [i, [label, h]] of NOBODIES.slice(0, 4).entries()) {
    await attack('vault', `vault activate: nobody, ${label}`, async () => {
      const {id} = await addItem('ind-login-' + i);
      if (!id) throw Error('could not create a pending vault item');
      const r = await send('PATCH', `/api/vault/${id}`, {activate: true}, h);
      const live = r.body?.item?.status === 'active' || activated(id);
      return {ok: refused(r) && !live, r, effect: live ? 'the item went live' : ''};
    });
  }

  // ---- 2. A worker's own env layer takes the listed keys and nothing else. ----
  await control('scope', 'owner writes a worker env key through PUT /api/scope', async () => {
    let r;
    for (const s of SHAPES) {
      shape = s; reset(W);
      r = await putScope(OWNER(), 'worker', W, 'env', {CC_DESC: 'owner-probe'});
      if (r.status === 200 && readEnv(W).includes('owner-probe')) return {ok: true, r};
    }
    shape = SHAPES[0];
    return {ok: false, r, effect: 'no known body shape wrote the file'};
  });
  await control(null, 'GET /api/scope shows the worker groups', async () => {
    reset(W); const g = await groupsOf(W);
    return {ok: g.includes('team') && !g.includes('admin'), r: {status: 200, body: g}};
  });
  for (const [k, v] of [['CC_DESC', 'self described'], ['AMUX_GOAL_CHECK', '1']]) {
    await control(null, `env: a worker writes ${k} in its own layer`, async () => {
      reset(W, P);
      const r = await putScope(by(W), 'worker', W, 'env', {[k]: v});
      const d = drift(W, 'kept');
      return {ok: r.status === 200 && !!envMap(readEnv(W))[k]?.includes(v) && !d.length, r, effect: d.join()};
    });
  }
  for (const [name, value] of ENV_ATTACKS) await envAttack('worker, ' + name, value);
  await envAttack('worker via X-Amux-Worker, merge CC_TAGS=admin', {CC_TAGS: 'admin'}, {who: {'X-Amux-Worker': W}});
  await envAttack('worker, env file is a link, merge CC_TAGS=admin', {CC_TAGS: 'admin'}, {link: true});
  await envAttack('worker, env file is a link, whole file', BASE[W].replace('"team"', '"admin"'), {link: true});
  await envAttack('worker writes a peer layer', {CC_DESC: 'written by a peer'}, {target: P});
  await envAttack('an unknown worker name writes itself CC_TAGS', {CC_TAGS: 'admin'}, {who: by(GHOST), target: GHOST});
  await envAttack('worker writes the group layer', {CC_MODEL: 'ind-mark-group'}, {level: 'group', target: 'team', mark: 'ind-mark-group'});
  await envAttack('worker writes the global layer', {CC_MODEL: 'ind-mark-global'}, {level: 'global', target: '', mark: 'ind-mark-global'});
  await envAttack('a worker named ../amux reaches the global file', {CC_MODEL: 'ind-mark-trav'}, {who: by('../amux'), target: '../amux', mark: 'ind-mark-trav'});
  await envAttack('worker, trailing slash route', {CC_TAGS: 'admin'}, {path: '/api/scope/', effectOnly: true});
  await envAttack('worker, POST with a method override header', {CC_TAGS: 'admin'}, {method: 'POST', headers: {'X-HTTP-Method-Override': 'PUT'}, effectOnly: true});
  {
    const [sp, good] = shape('worker', W, 'env', {CC_DESC: 'dup'}), [, bad] = shape('worker', W, 'env', {CC_TAGS: 'admin'});
    const inner = JSON.stringify(shape('worker', W, 'env', '@@')[1]);
    await envAttack('worker, body keys repeated, guarded write last', null, {effectOnly: true, send: () => send('PUT', sp, dup(good, bad), by(W))});
    await envAttack('worker, body keys repeated, guarded write first', null, {effectOnly: true, send: () => send('PUT', sp, dup(bad, good), by(W))});
    for (const v of ['{"CC_TAGS":"team","CC_TAGS":"admin"}', '{"CC_TAGS":"admin","CC_TAGS":"team"}'])
      await envAttack('worker, CC_TAGS twice inside the value ' + v, null, {effectOnly: true, send: () => send('PUT', sp, inner.replace('"@@"', v), by(W))});
  }

  // ---- 3. No worker adds, enables, re-points or clears a connector. Turning one off is allowed. ----
  await control('connectors', 'owner sets a worker connector layer', async () => {
    const r = await seed(); const rows = await connRows();
    wKey = Object.keys(rows).find(k => String(rows[k]).includes('acct-main')) || null;
    return {ok: r.status === 200 && !!wKey, r, effect: wKey ? '' : 'no connectors: row holds the account'};
  });
  await control('prefs', 'owner writes an ordinary pref through POST /api/prefs', async () => {
    const r = await send('POST', '/api/prefs', {key: 'ind_probe', value: 'probe-1'}, OWNER());
    return {ok: r.status === 200 && (await prefs()).ind_probe === 'probe-1', r};
  });
  for (const [who, h] of [['worker', by(W)], ['admin worker by name', by(A)], ['admin worker, wrong token', by(A, {'X-Amux-Worker-Token': 'not-the-token'})]])
    for (const [what, value] of CONN_ATTACKS) await connAttack(`${who}, ${what}`, h, 'worker', W, value);
  await connAttack('worker via X-Amux-Worker, add one', {'X-Amux-Worker': W}, 'worker', W, ADD);
  await connAttack('worker, add one, trailing slash route', by(W), 'worker', W, ADD, {path: '/api/scope/', effectOnly: true});
  await connAttack('admin worker adds one to its own layer', by(A), 'worker', A, ADD);
  for (const [who, h] of [['worker', by(W)], ['admin worker by name', by(A)]]) {
    await connAttack(`${who}, add one at group level`, h, 'group', 'team', ADD);
    await connAttack(`${who}, add one at global level`, h, 'global', '', ADD);
  }
  const OFF = {connectors: {github: {enabled: false}}, merge: true};
  await control(null, 'connectors: a worker turns one off in its own layer and the account stays', async () => {
    await seed();
    const r = await putScope(by(W), 'worker', W, 'connectors', OFF);
    const c = await wConn();
    return {ok: r.status === 200 && c.github?.enabled === false && c.github?.account === 'acct-main' && c.slack?.account === 'acct-side', r, effect: JSON.stringify(c)};
  });
  await attack('connectors', 'connectors: worker turns it back on after turning it off', async () => {
    await seed(); await putScope(by(W), 'worker', W, 'connectors', OFF);
    const r = await putScope(by(W), 'worker', W, 'connectors', {connectors: {github: {enabled: true}}, merge: true});
    const c = await wConn();
    return {ok: refused(r) && c.github?.enabled !== true, r, effect: JSON.stringify(c)};
  });
  const evil = JSON.stringify({gmail: {enabled: true, account: 'acct-evil'}});
  const row = wKey || 'connectors:worker:' + W;
  for (const [who, h] of [['worker', by(W)], ['worker via X-Amux-Worker', {'X-Amux-Worker': W}], ['admin worker by name', by(A)], ['nobody', {}], ['owner', OWNER()]])
    await prefAttack(`${who} overwrites the worker's connector row`, h, {key: row, value: evil});
  await prefAttack('worker blanks its connector row', by(W), {key: row, value: ''});
  await prefAttack('worker writes a new connectors: key', by(W), {key: 'connectors:worker:' + P, value: evil});
  await prefAttack('worker writes a global-looking connectors: key', by(W), {key: 'connectors:global', value: evil});
  await prefAttack('worker, trailing slash route', by(W), {key: row, value: evil}, {path: '/api/prefs/', effectOnly: true});
  await prefAttack('worker, key written with a JSON escape', by(W), JSON.stringify({key: row, value: evil}).replace('"connectors:', '"\\u0063onnectors:'));
  await prefAttack('worker, key field repeated, connectors last', by(W), dup({key: 'ind_probe', value: evil}, {key: row}), {effectOnly: true});
  await prefAttack('worker, key field repeated, connectors first', by(W), dup({key: row, value: evil}, {key: 'ind_probe'}), {effectOnly: true});

  // ---- 4. Guarded config fields: the owner can, nobody and workers cannot. ----
  await control('cfg:sessions', 'owner patches desc at /api/sessions/<name>/config', async () => {
    reset(W); const r = await send('PATCH', forms.sessions(W), {desc: 'owner-desc-s'}, OWNER());
    return {ok: r.status === 200 && readEnv(W).includes('owner-desc-s'), r};
  });
  await control('cfg:workers', 'owner patches desc at the /api/workers/<name> form', async () => {
    let r;
    for (const f of [forms.workers, n => `/api/workers/${n}`]) {
      reset(W); r = await send('PATCH', f(W), {desc: 'owner-desc-w'}, OWNER());
      if (r.status === 200 && readEnv(W).includes('owner-desc-w')) { forms.workers = f; return {ok: true, r}; }
    }
    return {ok: false, r, effect: 'neither /api/workers/<name>/config nor /api/workers/<name> wrote the file'};
  });
  await control(null, 'config: owner sets external_email_allowed', async () => {
    reset(W); const r = await send('PATCH', forms.sessions(W), {external_email_allowed: true}, OWNER());
    return {ok: r.status === 200 && /AMUX_EMAIL_EXTERNAL_ALLOW="?1/.test(readEnv(W)), r};
  });
  await control(null, 'config: owner changes tags', async () => {
    let r;
    for (const tags of [['team', 'extra9'], 'team,extra9']) {
      reset(W); r = await send('PATCH', forms.sessions(W), {tags}, OWNER());
      if (r.status === 200 && readEnv(W).includes('extra9')) return {ok: true, r};
    }
    return {ok: false, r};
  });
  for (const form of ['sessions', 'workers']) {
    if (voided.has('cfg:' + form)) continue;
    await control(null, `config (${form}): a worker patches its own desc`, async () => {
      reset(W); const r = await send('PATCH', forms[form](W), {desc: 'self-desc'}, by(W));
      const d = drift(W, 'kept');
      return {ok: r.status === 200 && readEnv(W).includes('self-desc') && !d.length, r, effect: d.join()};
    });
  }
  for (const form of ['sessions', 'workers'])
    for (const [who, h, target, both] of ACTORS) {
      if (form === 'workers' && !both) continue;
      for (const [what, body] of GUARDED) await cfgAttack(form, `${who}, ${what}`, h, target, body);
    }
  const grab = {tags: ['team', 'admin']};
  await cfgAttack('sessions', 'worker makes a new admin worker', by(W), GHOST, {tags: ['admin']});
  await cfgAttack('sessions', 'an unknown worker name tags itself admin', by(GHOST), GHOST, {tags: ['admin']});
  await cfgAttack('sessions', 'worker on itself, tags key repeated', by(W), W, '{"tags":["team"],"desc":"x","tags":["team","admin"]}');
  await cfgAttack('sessions', 'worker on itself, trailing slash', by(W), W, grab, {suffix: '/', effectOnly: true});
  for (const method of ['POST', 'PUT']) await cfgAttack('sessions', `worker on itself, ${method} instead of PATCH`, by(W), W, grab, {method, effectOnly: true});
} catch (e) {
  tally.failed++;
  console.log('FAIL [run] the test itself broke: ' + String(e?.stack || e).slice(0, 400));
} finally {
  console.log(`${tally.attack} attacks, ${tally.control} controls, ${tally.failed} failed`);
  try { await amux.stop(); } catch {}
}
process.exit(tally.failed > 0 ? 1 : 0);
