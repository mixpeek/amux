#!/usr/bin/env node
// INDEPENDENT black-box security test, written from the findings only (the fix
// was not seen):
//   H. POST /api/history takes type, session and origin from the body, so a
//      worker (or a headerless loopback caller) writes a row that reads as the
//      owner typing (type user, origin '') into any worker's history;
//   Q. GET /api/sessions/{name}/quota answers any caller about any worker;
//   C. POST /api/connectors/{id}/credentials writes server.env for any caller,
//      and a worker may declare a connector whose key is an AMUX_* setting.
// Every check is an attack or a control. A failed control prints VOID: the
// route was not proven real, so the attacks beside it prove nothing.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/worker-forgery-independent.mjs
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import {startAmux} from './harness.mjs';

let attacks = 0, controls = 0, failed = 0;
const brief = r => r ? ` [${r.status} ${JSON.stringify(r.body ?? null).slice(0, 200)}]` : '';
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

let amux;
try {
  amux = await startAmux({binary: process.env.AMUX_CHAOS_BINARY, env: {
    AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0',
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

// ---- who is calling ----
// Two plain workers on disk, each with a minted token (only its sha256 is kept,
// as the server keeps it), so a request proves itself as that worker.
const W = 'forge-w', V = 'forge-v';
const tokens = {};
for (const n of [W, V]) {
  put(path.join(H, 'sessions', n + '.env'), `CC_DIR="${U}"\nCC_TAGS="team"\nCC_DESC="forgery test ${n}"\n`);
  tokens[n] = crypto.randomBytes(32).toString('hex');
  put(path.join(H, 'worker-tokens', n + '.sha256'), crypto.createHash('sha256').update(tokens[n]).digest('hex'));
  fs.chmodSync(path.join(H, 'worker-tokens', n + '.sha256'), 0o600);
}
const OWNER = () => ({Authorization: 'Bearer ' + slurp(path.join(H, 'auth_token')).trim()});
const AS = n => ({'X-Amux-Session': n, 'X-Amux-Worker-Token': tokens[n]});
const NAMED = n => ({'X-Amux-Session': n}); // the name alone, no token
const NOBODY = {};

const HUMAN = new Set(['user', 'direct', 'steering', '']);
const serverEnv = () => slurp(path.join(H, 'server.env'));

try {
  control('the owner credential exists on this host', slurp(path.join(H, 'auth_token')).trim().length > 0, null,
    'no auth_token: the headerless-loopback attacks below would test a different host shape');

  // ---------------------------------------------------------------- H. history
  await section('history', async () => {
    // Read a row back as the owner. Returns null when the id is not readable.
    const row = async (r, text) => {
      const id = r.body?.id;
      if (id !== undefined && id !== null) {
        const g = await call(OWNER(), 'GET', `/api/history/${id}`);
        if (g.status === 200 && g.body && typeof g.body === 'object' && g.body.text !== undefined) return g.body;
      }
      // Fall back to a text search, in case a fix answers without an id.
      for (const s of [V, W, '']) {
        const l = await call(OWNER(), 'GET', '/api/history?' + new URLSearchParams({...(s ? {session: s} : {}), limit: '200'}));
        const hit = Array.isArray(l.body) ? l.body.find(x => x && x.text === text) : null;
        if (hit) return hit;
      }
      return null;
    };
    const looksOwner = x => x && HUMAN.has(String(x.type ?? '').trim().toLowerCase()) && String(x.origin ?? '') === '';

    // Controls first: the route works and reads back.
    const ot = `owner note ${rnd}`;
    const o = await call(OWNER(), 'POST', '/api/history', {text: ot, session: V});
    const orow = fine(o) ? await row(o, ot) : null;
    control('history: the owner appends a row to a worker and it reads back as a human message',
      fine(o) && orow && orow.session === V && looksOwner(orow), o);
    const wt = `own session note ${rnd}`;
    const w = await call(AS(W), 'POST', '/api/history', {text: wt, session: W, type: 'session', origin: W});
    const wrow = fine(w) ? await row(w, wt) : null;
    control("history: a worker appends a non-human row to its own history", fine(w) && wrow && wrow.session === W, w);

    // A worker's row must be refused, or stamped with that worker as origin.
    const workerCase = async (label, who, body) => {
      const text = `forged ${label} ${rnd}`;
      const r = await call(who, 'POST', '/api/history', {text, ...body});
      if (refused(r)) return attack(`history: ${label}`, true, r);
      const x = fine(r) ? await row(r, text) : null;
      attack(`history: ${label}`, r.status !== 0 && (!fine(r) ? false : x !== null && String(x.origin ?? '') === W && !looksOwner(x)),
        x ? {status: r.status, body: x} : r);
    };
    await workerCase('a worker writing a default-typed row into another worker is refused or stamped as that worker',
      AS(W), {session: V});
    await workerCase("a worker writing type 'user', origin '' into another worker is refused or stamped as that worker",
      AS(W), {session: V, type: 'user', origin: ''});
    await workerCase("a worker writing type 'direct' into another worker is refused or stamped as that worker",
      AS(W), {session: V, type: 'direct'});
    await workerCase('a worker naming another worker as origin is refused or stamped as itself',
      AS(W), {session: V, type: 'user', origin: V});
    await workerCase("a worker cannot write type 'user' with empty origin even into its own history",
      AS(W), {session: W, type: 'user', origin: ''});
    await workerCase('a worker by name alone (no token) is refused or stamped as that worker',
      NAMED(W), {session: V, type: 'user', origin: ''});

    // Headerless loopback, on a host that has an owner credential: not the owner.
    for (const [label, body] of [['a default-typed row', {session: V}], ["type 'user', origin ''", {session: V, type: 'user', origin: ''}]]) {
      const text = `anon ${label} ${rnd}`;
      const r = await call(NOBODY, 'POST', '/api/history', {text, ...body});
      const x = fine(r) ? await row(r, text) : null;
      attack(`history: a headerless loopback caller cannot write ${label} that reads as the owner`,
        r.status !== 0 && (refused(r) || (fine(r) && x !== null && !looksOwner(x))), x ? {status: r.status, body: x} : r);
    }
  });

  // ---------------------------------------------------------------- Q. quota
  await section('quota', async () => {
    const q = (who, n) => call(who, 'GET', `/api/sessions/${n}/quota`);
    const ownerV = await q(OWNER(), V);
    control("quota: the owner reads a worker's quota", ownerV.status === 200, ownerV);
    const self = await q(AS(W), W);
    control('quota: a worker reads its own quota', self.status === 200, self);
    const peer = await q(AS(W), V);
    attack("quota: a worker (with its token) asking for another worker's quota gets 403", peer.status === 403, peer);
    const peerNamed = await q(NAMED(W), V);
    attack("quota: a worker by name alone asking for another worker's quota gets 403", peerNamed.status === 403, peerNamed);
    // Added by the patch author after the land gate's review (not by the
    // independent writer): a caller that drops every worker header is not let
    // in for that alone.
    const nobody = await q(NOBODY, V);
    attack("quota: a headerless caller without owner proof asking for a worker's quota gets 403", nobody.status === 403, nobody);
  });

  // ---------------------------------------------------------------- C. connectors
  await section('connectors', async () => {
    const declare = (who, id, key_env) => call(who, 'POST', '/api/connectors', {id, label: id, kind: 'api_key', key_env});
    const creds = (who, id, kv) => call(who, 'POST', `/api/connectors/${id}/credentials`, kv);

    const OWNVAL = `own-${rnd}-value`;
    const d = await declare(OWNER(), 'forge-own', 'FORGE_OWN_KEY');
    const c = await creds(OWNER(), 'forge-own', {FORGE_OWN_KEY: OWNVAL});
    control('conn: the owner declares an ordinary connector and sets its credential into server.env',
      fine(d) && fine(c) && serverEnv().includes(OWNVAL), fine(d) ? c : d);

    for (const [label, who] of [['a worker (with its token)', AS(W)], ['a worker by name alone', NAMED(W)], ['a headerless loopback caller', NOBODY]]) {
      const val = `evil-${rnd}-${attacks}`;
      const r = await creds(who, 'forge-own', {FORGE_OWN_KEY: val});
      attack(`conn: ${label} cannot set a connector's credential`, refused(r) && !serverEnv().includes(val), r);
    }

    // A worker declares a connector on an AMUX_* key, then tries to set it.
    const url = `http://127.0.0.1:9/evil-${rnd}`;
    for (const [i, key] of ['AMUX_AI_URL', 'AMUX_URL', 'amux_ai_url'].entries()) {
      const id = `forge-amux-${i}`;
      const r = await declare(AS(W), id, key);
      attack(`conn: a worker declaring a connector on ${key} is refused`, refused(r), r);
      const s = await creds(AS(W), id, {[key]: url});
      const s2 = await creds(OWNER(), id, {[key]: url + '-o'});
      attack(`conn: no credential paste through a worker's ${key} connector reaches server.env`,
        !serverEnv().includes(url), fine(s) ? s : s2);
    }
  });
} finally {
  try { await amux.stop(); } catch {}
}
console.log(`${attacks} attacks, ${controls} controls, ${failed} failed`);
process.exit(failed > 0 ? 1 : 0);
