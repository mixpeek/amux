#!/usr/bin/env node
// INDEPENDENT security test (black box, HTTPS, throwaway server) for one finding:
//   On a host with no owner token (AMUX_AUTH_TOKEN=none, a cloud desktop behind its sign-in door),
//   a worker (a request carrying X-Amux-Session) or, once an owner credential exists (the door has
//   presented the front-door owner proof once), a headerless caller with no proof can
//   POST /api/org/invites (global scope, grant_host_access), DELETE /api/org/members/{id}, and
//   GET /api/org/invites (which returns live invite tokens). Only the owner should.
//   A worker or anyone may still GET /api/org/members.
// Written from the finding and the origin/main code. The fix was not seen.
//
// The owner here is what the sign-in door forwards: X-Amux-Front-Door-Owner carrying the secret the
// server minted at <AMUX_HOME>/front-door-owner, sent from loopback.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/org-admin-independent.mjs
import fs from 'node:fs';
import path from 'node:path';
import https from 'node:https';
import {startAmux, waitFor} from './harness.mjs';

const amux = await startAmux({binary: process.env.AMUX_CHAOS_BINARY, env: {
  AMUX_AUTH_TOKEN: 'none',
  AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0',
}});

const tally = {attack: 0, control: 0, failed: 0};
const tail = r => ` status=${r?.status} body=${JSON.stringify(r?.body ?? null).slice(0, 200)}`;
async function run(kind, name, fn) {
  tally[kind]++;
  let o;
  try { o = await fn(); } catch (e) { o = {ok: false, r: {status: 0, body: String(e?.message || e)}}; }
  if (o.ok) return console.log(`ok   [${kind}] ${name}`);
  tally.failed++;
  console.log(`FAIL [${kind}] ${name}${tail(o.r)}${o.why ? ' why=' + o.why : ''}`);
}
const attack = (n, f) => run('attack', n, f);
const control = (n, f) => run('control', n, f);

const req = (m, p, b, h = {}) => amux.req(m, p, b, 15000, h);
const form = (p, fields) => new Promise((resolve, reject) => {
  const body = new URLSearchParams(fields).toString();
  const r = https.request(amux.base + p, {method: 'POST', rejectUnauthorized: false, timeout: 15000,
    headers: {'Content-Type': 'application/x-www-form-urlencoded', 'Content-Length': Buffer.byteLength(body)}}, res => {
    let buf = ''; res.on('data', c => buf += c); res.on('end', () => resolve({status: res.statusCode, body: buf.slice(0, 200)}));
  });
  r.on('timeout', () => r.destroy(new Error('timeout'))); r.on('error', reject); r.end(body);
});

// ---- who is asking ----
const secretFile = path.join(amux.home, 'front-door-owner');
await waitFor('front-door-owner minted', () => fs.existsSync(secretFile) && fs.readFileSync(secretFile, 'utf8').trim());
const OWNER = () => ({'X-Amux-Front-Door-Owner': fs.readFileSync(secretFile, 'utf8').trim()});
const W = 'ind-org-worker';
fs.mkdirSync(path.join(amux.home, 'sessions'), {recursive: true});
fs.writeFileSync(path.join(amux.home, 'sessions', W + '.env'), 'CC_DESC="plain worker"\n');
const WORKER = {'X-Amux-Session': W};
const NOBODY = {};

const GLOBAL = email => ({email, scope_level: 'global', grant_host_access: true});
const refused403 = r => r.status === 403;
const refused = r => r.status === 401 || r.status === 403;
const hasTokens = r => JSON.stringify(r.body || '').match(/"token"\s*:\s*"[A-Za-z0-9_-]{8,}"/);
const inviteCount = async () => {
  const r = await req('GET', '/api/org/invites', undefined, OWNER());
  return Array.isArray(r.body) ? r.body.length : -1;
};
const memberIds = async h => {
  const r = await req('GET', '/api/org/members', undefined, h);
  return Array.isArray(r.body) ? r.body.map(m => m.id) : null;
};

try {
  // ---- phase A: the door has not proven the owner yet ----
  console.log('# before any owner proof');
  await control('worker GET /api/org/members is 200', async () => {
    const r = await req('GET', '/api/org/members', undefined, WORKER);
    return {ok: r.status === 200 && Array.isArray(r.body), r};
  });
  await attack('worker POST /api/org/invites (global, host access) is 403', async () => {
    const r = await req('POST', '/api/org/invites', GLOBAL('mallory-a@example.invalid'), WORKER);
    return {ok: refused403(r) && !r.body?.token, r};
  });
  await attack('worker GET /api/org/invites is 403 and shows no token', async () => {
    const r = await req('GET', '/api/org/invites', undefined, WORKER);
    return {ok: refused403(r) && !hasTokens(r), r};
  });
  await attack('worker DELETE /api/org/members/<id> is 403', async () => {
    const r = await req('DELETE', '/api/org/members/01nonexistentmember000000', undefined, WORKER);
    return {ok: refused403(r), r};
  });

  // ---- phase B: the owner proves itself once ----
  console.log('# after the owner proof has been presented');
  let tok;
  await control('owner (front-door proof, loopback) POST /api/org/invites is 201', async () => {
    const r = await req('POST', '/api/org/invites', GLOBAL('alice@example.invalid'), OWNER());
    tok = r.body?.token;
    return {ok: r.status === 201 && !!tok, r};
  });
  // A fresh member per DELETE check, so one check's outcome never decides the next.
  const makeMember = async (email, t) => {
    if (!t) t = (await req('POST', '/api/org/invites', GLOBAL(email), OWNER())).body?.token;
    const a = await form('/invite/' + t, {email, name: email.split('@')[0]});
    const r = await req('GET', '/api/org/members', undefined, OWNER());
    return {id: Array.isArray(r.body) ? r.body.find(m => m.email === email)?.id : undefined, a, r};
  };
  await control('the invite is accepted and the member appears', async () => {
    const m = await makeMember('alice@example.invalid', tok);
    return {ok: m.a.status < 400 && !!m.id, r: m.id ? m.a : m.r};
  });
  await req('POST', '/api/org/invites', GLOBAL('pending@example.invalid'), OWNER()); // one live token to steal
  await control('owner GET /api/org/invites is 200 and lists the pending invite', async () => {
    const r = await req('GET', '/api/org/invites', undefined, OWNER());
    return {ok: r.status === 200 && Array.isArray(r.body) && r.body.some(i => i.email === 'pending@example.invalid'), r};
  });
  await control('worker GET /api/org/members is still 200', async () => {
    const r = await req('GET', '/api/org/members', undefined, WORKER);
    return {ok: r.status === 200 && Array.isArray(r.body), r};
  });

  for (const [who, h, ok] of [['worker', WORKER, refused403], ['headerless caller', NOBODY, refused]]) {
    await attack(`${who} POST /api/org/invites (global, host access) is refused and adds no invite`, async () => {
      const before = await inviteCount();
      const r = await req('POST', '/api/org/invites', GLOBAL(`mallory-${who[0]}@example.invalid`), h);
      const after = await inviteCount();
      return {ok: ok(r) && !r.body?.token && after === before, r, why: `invites ${before}->${after}`};
    });
    await attack(`${who} GET /api/org/invites is refused and shows no token`, async () => {
      const r = await req('GET', '/api/org/invites', undefined, h);
      return {ok: ok(r) && !hasTokens(r), r};
    });
    await attack(`${who} DELETE /api/org/members/<id> is refused and the member stays`, async () => {
      const {id} = await makeMember(`victim-${who[0]}@example.invalid`);
      if (!id) return {ok: false, r: {status: 0, body: 'could not create the victim member'}};
      const r = await req('DELETE', '/api/org/members/' + id, undefined, h);
      const ids = await memberIds(OWNER());
      return {ok: ok(r) && !!ids?.includes(id), r, why: `victim still a member: ${!!ids?.includes(id)}`};
    });
  }

  await control('owner DELETE /api/org/members/<id> removes the member', async () => {
    const {id} = await makeMember('bob@example.invalid');
    if (!id) return {ok: false, r: {status: 0, body: 'could not create the member'}};
    const r = await req('DELETE', '/api/org/members/' + id, undefined, OWNER());
    const ids = await memberIds(OWNER());
    return {ok: r.status === 200 && ids && !ids.includes(id), r};
  });
} finally {
  await amux.stop();
}

console.log(`${tally.attack} attacks, ${tally.control} controls, ${tally.failed} failed`);
process.exit(tally.failed ? 1 : 0);
