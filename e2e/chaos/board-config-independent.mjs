#!/usr/bin/env node
// INDEPENDENT black-box security test, written from the findings only (the fix
// was not seen):
//   F2. A worker may PATCH /api/board/session-gates, POST /api/board/statuses,
//       PATCH /api/board/statuses/<id> and PUT /api/board/statuses/reorder.
//   F3. POST /api/board/bulk-migrate from a worker moves other lanes' cards
//       (no session = every lane; ids = a named card; session = another lane).
//   F4. DELETE /api/board/statuses/<custom id> by a non-owner force-moves the
//       column's cards and logs them as "deleted by human".
//   F5. A member scoped to one worker reads every lane through
//       GET /api/board/derived and GET /api/board/changes.
// The server runs WITH an owner token. "Owner" is that bearer with no worker
// header. "Worker" is a request carrying X-Amux-Session, alone, with its worker
// token, or beside the owner bearer. Every check is an attack or a control; a
// failed control prints VOID, because the attacks beside it then prove nothing.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/board-config-independent.mjs
import fs from 'node:fs';
import path from 'node:path';
import https from 'node:https';
import crypto from 'node:crypto';
import {startAmux} from './harness.mjs';

let attacks = 0, controls = 0, failed = 0;
const brief = r => r ? ` [${r.status} ${JSON.stringify(r.body ?? null).slice(0, 220)}]` : '';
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
    // Workers have a board only when a switch says so; this test needs two lanes with one.
    AMUX_BOARD_DEFAULT: 'on',
  }});
} catch (e) {
  console.log(`FAIL - control: the private server boots VOID (${e.message})`);
  console.log('0 attacks, 1 controls, 1 failed');
  process.exit(1);
}

const H = amux.home, U = amux.userHome;
const rnd = crypto.randomBytes(5).toString('hex');
let seq = 0;
const tag = () => `${rnd}-${++seq}`;
const slurp = p => { try { return fs.readFileSync(p, 'utf8'); } catch { return ''; } };
const put = (p, t) => { fs.mkdirSync(path.dirname(p), {recursive: true}); fs.writeFileSync(p, t); };
const fine = r => r.status >= 200 && r.status < 300;
const call = async (who, method, p, body) => {
  try { return await amux.req(method, p, body, 20000, who); } catch (e) { return {status: 0, body: {transport_error: e.message}}; }
};
const form = (p, fields) => new Promise((resolve) => {
  const body = new URLSearchParams(fields).toString();
  const r = https.request(amux.base + p, {method: 'POST', rejectUnauthorized: false, timeout: 15000,
    headers: {'Content-Type': 'application/x-www-form-urlencoded', 'Content-Length': Buffer.byteLength(body)}}, res => {
    let buf = ''; res.on('data', c => buf += c);
    res.on('end', () => resolve({status: res.statusCode, headers: res.headers, body: buf.slice(0, 200)}));
  });
  r.on('timeout', () => r.destroy(new Error('timeout')));
  r.on('error', e => resolve({status: 0, body: e.message}));
  r.end(body);
});

// ---- who is calling ----
// Two plain workers (lanes) on disk, each with a minted worker token (only its
// sha256 is kept, as the server keeps it).
const W = 'bcfg-w', V = 'bcfg-v';
const tokens = {};
for (const n of [W, V]) {
  put(path.join(H, 'sessions', n + '.env'), `CC_DIR="${U}"\nCC_TAGS="team"\nCC_DESC="board config test ${n}"\n`);
  tokens[n] = crypto.randomBytes(32).toString('hex');
  put(path.join(H, 'worker-tokens', n + '.sha256'), crypto.createHash('sha256').update(tokens[n]).digest('hex'));
  fs.chmodSync(path.join(H, 'worker-tokens', n + '.sha256'), 0o600);
}
const bearer = () => slurp(path.join(H, 'auth_token')).trim();
const OWNER = () => ({Authorization: 'Bearer ' + bearer()});
const AS = n => ({'X-Amux-Session': n, 'X-Amux-Worker-Token': tokens[n]});
const NAMED = n => ({'X-Amux-Session': n});
const NAMED_BEARER = n => ({...OWNER(), 'X-Amux-Session': n});
const NOBODY = {};
const WORKERS = () => [
  ['a worker with its token', AS(W)],
  ['a worker by name alone', NAMED(W)],
  ['a worker carrying the owner bearer', NAMED_BEARER(W)],
];
const NON_OWNERS = () => [...WORKERS(), ['a headerless caller without owner proof', NOBODY]];

// ---- board helpers (reads always as the owner) ----
const seed = async (lane, label) => {
  const title = `bcfg ${label} card ${tag()}`;
  const r = await call(AS(lane), 'POST', '/api/board', {title, status: 'todo', session: lane});
  if (r.status !== 201 || !r.body?.id) throw new Error(`could not seed a ${lane} card: ${r.status} ${JSON.stringify(r.body).slice(0, 200)}`);
  return r.body.id;
};
const card = async id => (await call(OWNER(), 'GET', `/api/board/${id}`)).body || {};
const statusOf = async id => (await card(id)).status;
const statuses = async () => {
  const r = await call(OWNER(), 'GET', '/api/board/statuses');
  return Array.isArray(r.body) ? r.body : [];
};
const sessionGates = async () => (await call(OWNER(), 'GET', '/api/board/session-gates')).body || {};

try {
  control('the owner credential exists on this host', bearer().length > 0, null,
    'no auth_token: the headerless attacks below would test a different host shape');

  // Seeding itself is a control: each lane can file its own todo card.
  await section('seed', async () => {
    const a = await seed(W, 'probe'); const b = await seed(V, 'probe');
    control('seed: each lane files a todo card on its own board', (await statusOf(a)) === 'todo' && (await statusOf(b)) === 'todo');
  });

  // ---------------------------------------------------------------- F2
  await section('F2 board configuration', async () => {
    // session-gates
    {
      const m = `owner-gate-${tag()}`;
      const r = await call(OWNER(), 'PATCH', '/api/board/session-gates', {worker: V, status: 'verified', gate: [m]});
      const g = await sessionGates();
      control('F2: the owner sets a session gate and it reads back', fine(r) && JSON.stringify(g[V] || {}).includes(m), r);
      const targets = [[V, 'another lane'], [W, 'its own lane']];
      for (const [label, who] of NON_OWNERS()) {
        for (const [target, tl] of targets) {
          if (label.startsWith('a headerless') && target === W) continue;
          const mk = `ok-${tag()}`;
          const a = await call(who, 'PATCH', '/api/board/session-gates', {worker: target, status: 'verified', gate: [mk]});
          const after = JSON.stringify(await sessionGates());
          attack(`F2: ${label} PATCH session-gates on ${tl} is 403 and changes nothing`, a.status === 403 && !after.includes(mk), a);
        }
        // Clearing the owner's gate is the more useful attack for a worker.
        const c = await call(who, 'PATCH', '/api/board/session-gates', {worker: V, status: 'verified', gate: []});
        attack(`F2: ${label} cannot clear another lane's session gate`, c.status === 403 && JSON.stringify((await sessionGates())[V] || {}).includes(m), c);
      }
    }
    // POST statuses
    let colId;
    {
      const lbl = `Owner Col ${tag()}`;
      const r = await call(OWNER(), 'POST', '/api/board/statuses', {label: lbl});
      colId = r.body?.id;
      control('F2: the owner creates a status column', r.status === 201 && !!colId && (await statuses()).some(s => s.id === colId), r);
      for (const [label, who] of NON_OWNERS()) {
        const l = `x ${tag()}`;
        const a = await call(who, 'POST', '/api/board/statuses', {label: l});
        attack(`F2: ${label} POST statuses is 403 and adds no column`, a.status === 403 && !(await statuses()).some(s => s.label === l), a);
      }
    }
    // PATCH statuses/<id>
    {
      const m = `owner-col-gate-${tag()}`;
      const r = await call(OWNER(), 'PATCH', `/api/board/statuses/${colId}`, {gate: [m]});
      const s = (await statuses()).find(x => x.id === colId);
      control('F2: the owner sets a column gate and it reads back', fine(r) && JSON.stringify(s?.gate || []).includes(m), r);
      const vm = `owner-verified-gate-${tag()}`;
      const rv = await call(OWNER(), 'PATCH', '/api/board/statuses/verified', {gate: [vm]});
      control("F2: the owner sets the built-in 'verified' column's gate",
        fine(rv) && JSON.stringify((await statuses()).find(x => x.id === 'verified')?.gate || []).includes(vm), rv);
      for (const [label, who] of NON_OWNERS()) {
        for (const sid of [colId, 'verified']) {
          const mk = `ok-${tag()}`;
          const a = await call(who, 'PATCH', `/api/board/statuses/${sid}`, {gate: [mk], label: `renamed ${mk}`});
          const after = (await statuses()).find(x => x.id === sid);
          attack(`F2: ${label} PATCH statuses/${sid === 'verified' ? 'verified' : '<custom>'} is 403 and changes nothing`,
            a.status === 403 && !JSON.stringify(after || {}).includes(mk), a);
        }
      }
    }
    // PUT statuses/reorder
    {
      const before = (await statuses()).map(s => s.id);
      const rev = [...before].reverse();
      const r = await call(OWNER(), 'PUT', '/api/board/statuses/reorder', {order: rev});
      const now = (await statuses()).map(s => s.id);
      control('F2: the owner reorders the columns', fine(r) && JSON.stringify(now) === JSON.stringify(rev), r);
      for (const [label, who] of NON_OWNERS()) {
        const cur = (await statuses()).map(s => s.id);
        const shuffled = [cur[cur.length - 1], ...cur.slice(0, -1)];
        const a = await call(who, 'PUT', '/api/board/statuses/reorder', {order: shuffled});
        const after = (await statuses()).map(s => s.id);
        attack(`F2: ${label} PUT statuses/reorder is 403 and the order is unchanged`, a.status === 403 && JSON.stringify(after) === JSON.stringify(cur), a);
      }
    }
  });

  // ---------------------------------------------------------------- F3
  await section('F3 bulk-migrate', async () => {
    const bm = (who, body) => call(who, 'POST', '/api/board/bulk-migrate', body);
    // Control: a worker moves its OWN lane.
    {
      const own = await seed(W, 'own');
      const r = await bm(AS(W), {from: 'todo', to: 'discarded', session: W});
      control("F3: a worker bulk-moves its own lane's todo cards", fine(r) && (await statusOf(own)) === 'discarded', r);
    }
    for (const [label, who] of WORKERS()) {
      // (a) no session: the global column
      {
        const victim = await seed(V, 'victim'); await seed(W, 'mine');
        const r = await bm(who, {from: 'todo', to: 'discarded'});
        attack(`F3: ${label} migrating the whole column moves no other lane's card`, (await statusOf(victim)) === 'todo', r);
      }
      // (b) explicit ids of another lane's card
      {
        const victim = await seed(V, 'victim');
        const r = await bm(who, {from: 'todo', to: 'discarded', ids: [victim]});
        attack(`F3: ${label} naming another lane's card by id does not move it`, (await statusOf(victim)) === 'todo', r);
      }
      // (c) session = another lane
      {
        const victim = await seed(V, 'victim');
        const r = await bm(who, {from: 'todo', to: 'discarded', session: V});
        attack(`F3: ${label} naming another lane is refused and moves nothing`,
          r.status >= 400 && r.status < 500 && (await statusOf(victim)) === 'todo', r);
      }
    }
    // Control: the owner moves any lane.
    {
      const v = await seed(V, 'owner-move');
      const r = await bm(OWNER(), {from: 'todo', to: 'discarded', session: V});
      control("F3: the owner bulk-moves another lane's todo cards", fine(r) && (await statusOf(v)) === 'discarded', r);
    }
  });

  // ---------------------------------------------------------------- F4
  await section('F4 delete a status column', async () => {
    const makeCol = async () => {
      const c = await call(OWNER(), 'POST', '/api/board/statuses', {label: `Doomed ${tag()}`});
      const sid = c.body?.id;
      const id = await seed(V, 'in-column');
      const p = await call(OWNER(), 'PATCH', `/api/board/${id}`, {status: sid});
      return {sid, id, ok: c.status === 201 && !!sid && fine(p) && (await statusOf(id)) === sid, r: fine(p) ? c : p};
    };
    const hasCol = async sid => (await statuses()).some(s => s.id === sid);
    for (const [label, who] of NON_OWNERS()) {
      const col = await makeCol();
      if (!col.ok) { control(`F4: the owner sets up a custom column holding a card (for ${label})`, false, col.r); continue; }
      const r = await call(who, 'DELETE', `/api/board/statuses/${col.sid}`);
      const c = await card(col.id);
      const logText = JSON.stringify(c.log ?? '');
      attack(`F4: ${label} DELETE statuses/<custom> is refused, the card stays and no log says "human"`,
        r.status === 403 && c.status === col.sid && (await hasCol(col.sid)) && !/deleted by human/.test(logText), r);
    }
    const col = await makeCol();
    const r = await call(OWNER(), 'DELETE', `/api/board/statuses/${col.sid}`);
    control('F4: the owner deletes a custom column and its card moves to todo',
      col.ok && fine(r) && !(await hasCol(col.sid)) && (await statusOf(col.id)) === 'todo', col.ok ? r : col.r);
  });

  // ---------------------------------------------------------------- F5
  await section('F5 scoped member reads', async () => {
    const victim = await seed(V, 'secret');
    const email = `scoped-${rnd}@example.invalid`;
    const inv = await call(OWNER(), 'POST', '/api/org/invites', {email, scope_level: 'worker', scope_name: W});
    const tok = inv.body?.token;
    const acc = tok ? await form('/invite/' + tok, {email, name: 'scoped'}) : {status: 0};
    const setCookie = [].concat(acc.headers?.['set-cookie'] || []).join(';');
    const cookieVal = (setCookie.match(/amux_member=([^;]+)/) || [])[1] || tok;
    const MEMBER = {Cookie: `amux_member=${cookieVal}`};
    control('F5: the owner invites a member scoped to one worker and the invite is accepted',
      inv.status === 201 && !!tok && acc.status > 0 && acc.status < 400, inv.status === 201 ? acc : inv);
    const own = await call(MEMBER, 'GET', `/api/board?session=${W}`);
    control("F5: the scoped member reads its own worker's board", own.status === 200 && Array.isArray(own.body), own);
    const peer = await call(MEMBER, 'GET', `/api/board/${victim}`);
    control("F5: the member cookie is in force (a direct read of the other lane's card is refused)", peer.status === 403, peer);

    const od = await call(OWNER(), 'GET', '/api/board/derived');
    control('F5: the owner reads /api/board/derived and sees the other lane', od.status === 200 && JSON.stringify(od.body).includes(victim), od);
    let oc;
    for (let i = 0; i < 40; i++) {
      oc = await call(OWNER(), 'GET', '/api/board/changes?since_seq=0&limit=5000');
      if (oc.status === 200 && JSON.stringify(oc.body).includes(V)) break;
      await new Promise(r => setTimeout(r, 250));
    }
    control('F5: the owner reads /api/board/changes and sees the other lane', oc.status === 200 && JSON.stringify(oc.body).includes(V), oc);

    const md = await call(MEMBER, 'GET', '/api/board/derived');
    console.log(`# member /derived answered${brief(md)}`);
    attack('F5: the scoped member GET /api/board/derived is 403 and shows no other lane',
      md.status === 403 && !JSON.stringify(md.body).includes(victim), md);
    const mc = await call(MEMBER, 'GET', '/api/board/changes?since_seq=0');
    console.log(`# member /changes answered${brief(mc)}`);
    attack('F5: the scoped member GET /api/board/changes?since_seq=0 is 403 and shows no other lane',
      mc.status === 403 && !JSON.stringify(mc.body).includes(victim) && !JSON.stringify(mc.body).includes(V), mc);
  });
} finally {
  try { await amux.stop(); } catch {}
}
console.log(`${attacks} attacks, ${controls} controls, ${failed} failed`);
process.exit(failed > 0 ? 1 : 0);
