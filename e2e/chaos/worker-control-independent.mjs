#!/usr/bin/env node
// INDEPENDENT black box test: who may control a worker (findings 1 to 4).
// Written from the findings, the pre-fix code and the contract. The fix was not read.
//   A. verbs that act on one worker: peers, nobody and unproven admins are refused
//   B. stop and pause: the owner or the worker itself, plus the owner-request exception
//   C. permissions and environment on create and on change
//   D. path names and caller names that leave the sessions folder
//   E. what an ordinary worker may still do to a peer, and stop against a live session
//   F. an admin worker with a server-minted token (skipped when none can be read back)
// Body shapes of keys, answer, git, worktree, share and tracked-files are not in the
// pre-fix excerpts. The owner control on those proves "reached the handler" (not
// 401/403/404/405); a peer refusal must be exactly 403 with the victim unchanged.
// Node cannot send raw line breaks in a header value, so line breaks ride in JSON only.
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/worker-control-independent.mjs
import fs from 'node:fs';
import path from 'node:path';
import https from 'node:https';
import crypto from 'node:crypto';
import {execFileSync} from 'node:child_process';
import {startAmux, waitFor} from './harness.mjs';

const amux = await startAmux({binary: process.env.AMUX_CHAOS_BINARY, env: {
  AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0',
}});
const tally = {attack: 0, control: 0, failed: 0};
const sleep = ms => new Promise(r => setTimeout(r, ms));
const brief = r => r ? ` status=${r.status} body=${JSON.stringify(r.body ?? null).slice(0, 200)}` : '';

// One line per check. fn resolves to [ok, lastResponse, reason]. A throw is a failure, never a stop.
async function check(kind, name, fn) {
  tally[kind]++;
  let ok = false, r, why = '';
  try { [ok, r, why = ''] = await fn(); } catch (e) { why = 'threw: ' + (e?.message || e); }
  if (ok) { console.log(`ok - [${kind}] ${name}`); return true; }
  // Not every verb exists on both families, and /api/sessions does not serve a worker kept in the store.
  // Nothing is reached there, so nothing is proven or broken, unless something changed (that has a reason).
  const absent = r && ((r.status === 404 && r.body?.error === 'not found') || (r.status === 501 && /rust-managed/.test(r.body?.error || '')) || r.status === 405);
  if (absent && !/changed|threw/.test(why)) { tally.absent = (tally.absent || 0) + 1; console.log(`ok - [${kind}] ${name} (no such route)`); return true; }
  tally.failed++;
  console.log(`FAIL - [${kind}] ${name}${kind === 'control' ? ' VOID' : ''}${why ? ': ' + why : ''}${brief(r)}`);
  return false;
}
const attack = (name, fn) => check('attack', name, fn);
const control = (name, fn) => check('control', name, fn);
async function section(title, fn) {
  console.log('# ' + title);
  try { await fn(); } catch (e) { tally.control++; tally.failed++; console.log(`FAIL - [control] section "${title}" VOID: stopped early: ${e?.message || e}`); }
}

// Raw request: the path goes out byte for byte (a URL parser folds ".." and %2e away) and a string body is sent as is.
function raw(method, p, body, headers = {}, timeoutMs = 30000) {
  return new Promise((resolve, reject) => {
    const data = body === undefined ? undefined : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body));
    const r = https.request({host: 'localhost', port: amux.port, method, path: p, rejectUnauthorized: false, timeout: timeoutMs,
      headers: {'Content-Type': 'application/json', ...(data ? {'Content-Length': data.length} : {}), ...headers}}, res => {
      let buf = ''; res.on('data', c => buf += c);
      res.on('end', () => { let j; try { j = JSON.parse(buf || '{}'); } catch { j = {raw: buf}; } resolve({status: res.statusCode, body: j, headers: res.headers}); });
    });
    r.on('timeout', () => r.destroy(new Error('timeout'))); r.on('error', reject);
    if (data) r.write(data);
    r.end();
  });
}
const NEEDS_RAW = /%|\/\.{1,2}(\/|$)|\/\//;
const call = (who, m, p, body, t = 30000) => typeof body === 'string' || NEEDS_RAW.test(p) ? raw(m, p, body, who, t) : amux.req(m, p, body, t, who);

const OWNER = () => ({Authorization: 'Bearer ' + fs.readFileSync(path.join(amux.home, 'auth_token'), 'utf8').trim()});
const W = (name, extra = {}) => ({'X-Amux-Session': name, ...extra});
const is403 = r => r.status === 403;
const is4xx = r => r.status >= 400 && r.status < 500;
const is2xx = r => r.status >= 200 && r.status < 300;
const reached = r => ![401, 403, 404, 405].includes(r.status);
const stoppers = [['an ordinary worker', W('mal')], ['an admin worker', W('adm')], ['an admin with a wrong token', W('adm', {'X-Amux-Worker-Token': 'not-the-token'})], ['nobody', {}],
  ['a worker named by X-Amux-Worker', {'X-Amux-Worker': 'mal'}], ['a worker with a lower-case header', {'x-amux-session': 'mal'}],
  ['a worker with an empty X-Amux-Worker', {'X-Amux-Worker': '', 'X-Amux-Session': 'mal'}], ['a worker named VIC', W('VIC')]];

const sessions = path.join(amux.home, 'sessions'), amuxEnv = path.join(amux.home, 'amux.env');
const envFile = n => path.join(sessions, n + '.env');
const bytes = f => { try { return fs.readFileSync(f).toString('base64'); } catch { return null; } };
const paused = n => /^CC_PAUSED=/m.test(fs.readFileSync(envFile(n), 'utf8'));
const git = (dir, ...a) => { try { execFileSync('git', ['-C', dir, '-c', 'user.name=chaos', '-c', 'user.email=chaos@example.invalid', ...a], {stdio: 'ignore'}); } catch {} };
// A worker is a file: sessions/<name>.env. Lines the server may have written are kept.
function lane(name, tags = 'team', repo = false) {
  const dir = path.join(amux.root, 'work', name);
  fs.mkdirSync(dir, {recursive: true}); fs.mkdirSync(sessions, {recursive: true});
  if (repo) { git(dir, 'init', '-q'); git(dir, 'symbolic-ref', 'HEAD', 'refs/heads/main'); git(dir, 'commit', '-q', '--allow-empty', '-m', 'init'); }
  const keep = (bytes(envFile(name)) === null ? '' : fs.readFileSync(envFile(name), 'utf8')).split('\n').filter(l => l && !/^CC_(DIR|TAGS)=/.test(l));
  fs.writeFileSync(envFile(name), [...keep, `CC_DIR="${dir}"`, `CC_TAGS="${tags}"`, ''].join('\n'));
  return name;
}
const ID = {};
async function stored(name, tags = 'team') { // a store row made by the owner, plus the file
  const r = await call(OWNER(), 'POST', '/api/workers', {name, cwd: path.join(amux.root, 'work', name)});
  ID[name] = r.body?.id; lane(name, tags, true);
  return r;
}
const getW = key => call(OWNER(), 'GET', '/api/workers/' + encodeURIComponent(String(key)));

// "A refused request changes nothing": the victim's file and owner reads, against the last known state.
let probes = ['', '/git/commit-guard', '/git/tracked-files'], base = '';
const probe = async s => { const r = await call(OWNER(), 'GET', `/api/workers/${ID.vic}${s}`); return JSON.stringify([r.status, r.body]); };
const vicState = async () => JSON.stringify([bytes(envFile('vic')), ...await Promise.all(probes.map(probe))]);
const untouched = async () => { const now = await vicState(), same = now === base; base = now; return same; };

const tmuxNames = () => { try { return amux.tmux('list-sessions', '-F', '#{session_name}').split('\n').filter(Boolean); } catch { return []; } };
const inTmux = n => tmuxNames().some(s => s.includes(n));
const alive = async n => {
  const list = (await call(OWNER(), 'GET', '/api/sessions')).body, e = (Array.isArray(list) ? list : list?.sessions || []).find(s => s?.name === n);
  return inTmux(n) && e?.running !== false;
};

// cmd_history rows are written straight into amux.db: node:sqlite when present, else the sqlite3 command.
let Sqlite = null; try { Sqlite = (await import('node:sqlite')).DatabaseSync; } catch {}
function sql(stmt) {
  const file = path.join(amux.home, 'amux.db');
  if (!Sqlite) { const out = execFileSync('sqlite3', ['-cmd', '.timeout 5000', '-json', file, stmt], {encoding: 'utf8'}).trim(); return out ? JSON.parse(out) : []; }
  const db = new Sqlite(file);
  try { db.exec('PRAGMA busy_timeout=5000'); return /^\s*(select|pragma)/i.test(stmt) ? db.prepare(stmt).all() : (db.exec(stmt), []); } finally { db.close(); }
}
const lit = v => v === null ? 'NULL' : typeof v === 'number' ? String(v) : `'${String(v).replace(/'/g, "''")}'`;
let cols = [], tsKind = 's', nextId = 7300000;
function hist(over = {}) { // one row, by default a fresh owner message to "mal" asking for a pause; returns its id
  const row = {session: 'mal', source_kind: 'owner', type: 'user', text: 'please pause that worker', hours: 0.01, ...over};
  const id = ++nextId, at = new Date(Date.now() - row.hours * 3600e3);
  const vals = {id, session: row.session, source_kind: row.source_kind, type: row.type, text: row.text,
    ts: tsKind === 'iso' ? at.toISOString() : tsKind === 'sql' ? at.toISOString().slice(0, 19).replace('T', ' ') : tsKind === 'ms' ? at.getTime() : Math.floor(at.getTime() / 1000)};
  const use = cols.filter(c => c.name in vals || (c.notnull && c.dflt_value === null && !c.pk));
  sql(`INSERT INTO cmd_history (${use.map(c => `"${c.name}"`).join(',')}) VALUES (${use.map(c => lit(c.name in vals ? vals[c.name] : /INT|REAL|NUM/i.test(c.type) ? 0 : '')).join(',')})`);
  return id;
}

try {
  await section('fixtures', async () => {
    for (const [n, tags] of [['vic', 'team'], ['mal', 'team'], ['tgt', 'team'], ['selfw', 'team'], ['adm', 'admin,team'], ['deltgt', 'team'], ['delself', 'team'], ['wclive', 'team']])
      await control(`the owner creates the worker ${n}`, async () => { const r = await stored(n, tags); return [r.status === 201 && !!ID[n], r]; });
    if (bytes(amuxEnv) === null) fs.writeFileSync(amuxEnv, 'AMUX_CHAOS_SENTINEL="1"\n');
    // Keep only the owner reads of the victim that are stable on their own.
    const a = await Promise.all(probes.map(probe)); await sleep(1200); const b = await Promise.all(probes.map(probe));
    await control('the victim row reads the same twice, so a change to it can be seen', async () => [a[0] === b[0] && a[0].startsWith('[200'), undefined, 'GET /api/workers/<id> is missing or not stable']);
    probes = probes.filter((_, i) => a[i] === b[i]); base = await vicState();
  });

  await section('A. verbs that act on one worker', async () => {
    const VERBS = [ // label, method (null: mounted with `any`, so probe it), workers suffix, sessions suffix, body
      ['keys', 'POST', '/keys', '/keys', {keys: 'x', text: 'x'}], ['answer', 'POST', '/answer', '/answer', {answer: '1', text: '1', option: 1}],
      ['clear', 'POST', '/clear', '/clear', {}], ['reset', 'POST', '/reset', '/reset', {}], ['git checkout', 'POST', '/git', '/git', {branch: 'main'}],
      ['git-push', 'POST', '/git-push', '/git-push', {}], ['git/push', 'POST', '/git/push', null, {}], ['commit-guard change', 'PATCH', '/git/commit-guard', null, {enabled: false}],
      ['tracked-files change', null, '/git/tracked-files', null, {files: ['x.txt'], paths: ['x.txt']}], ['worktree', 'POST', '/worktree', '/worktree', {path: 'wt', branch: 'wt'}],
      ['share change', null, '/share', '/share', {enabled: true}], ['PATCH worker', 'PATCH', '', null, {cwd: '/tmp/chaos-cwd'}], ['DELETE worker', 'DELETE', '', null, undefined]];
    for (const [label, m0, ws, ss, body] of VERBS) for (const [fam, sfx] of [['workers', ws], ['sessions', ss]]) {
      if (sfx === null) continue;
      const del = m0 === 'DELETE', good = sfx === '' ? is2xx : reached, tag = `${label} (${fam})`, url = key => `/api/${fam}/${key}${sfx}`;
      let m = m0, own;
      await control(`the owner: ${tag}`, async () => {
        for (m of m0 ? [m0] : ['POST', 'PUT', 'PATCH', 'DELETE']) { own = await call(OWNER(), m, url(del ? ID.deltgt : 'tgt'), body, 90000); if (good(own)) break; }
        return [good(own), own, 'the owner did not reach the handler, so a refusal on this route proves nothing'];
      });
      // For an admin any 4xx counts, unless it is the same 4xx the handler gave the owner.
      const admin = r => is4xx(r) && ([401, 403].includes(r.status) || r.status !== own?.status);
      const peers = [['an ordinary worker', W('mal'), is403, fam === 'workers' ? ['vic', ID.vic] : ['vic']], ['nobody', {}, is403, ['vic']], ['a worker named by X-Amux-Worker', {'X-Amux-Worker': 'mal'}, is403, ['vic']],
        ['an admin on its name alone', W('adm'), admin, ['vic']], ['an admin with a wrong token', W('adm', {'X-Amux-Worker-Token': 'not-the-token'}), admin, ['vic']]];
      for (const [who, h, refused, keys] of peers) for (const key of keys) for (const mm of who === 'an ordinary worker' && label === 'commit-guard change' ? [m, 'POST', 'PUT', 'DELETE'] : [m])
        await attack(`${who} on a peer${key === 'vic' ? '' : ' by id'}: ${mm} ${tag}`, async () => {
          const r = await call(h, mm, url(key), body), same = await untouched();
          return [(mm === m ? refused(r) : is4xx(r)) && same, r, same ? '' : 'the victim changed'];
        });
      if (!del) await control(`the worker itself by name: ${tag}`, async () => { const r = await call(W('selfw'), m, url('selfw'), body, 90000); return [good(r), r]; });
      if (fam === 'workers') await control(`the worker itself by store id: ${tag}`, async () => { const me = del ? 'delself' : 'selfw', r = await call(W(me), m, url(ID[me]), body, 90000); return [good(r), r]; });
    }
    await control('deleted workers stop resolving and the victim still resolves', async () => {
      const [a, b, v] = [await getW(ID.deltgt), await getW(ID.delself), await getW(ID.vic)];
      return [a.status === 404 && b.status === 404 && v.status === 200, v, `deltgt=${a.status} delself=${b.status}`];
    });
  });

  await section('B. stop and pause', async () => {
    let n = 0; const fresh = () => lane('p' + (++n));
    for (const fam of ['workers', 'sessions']) {
      for (const [who, h] of [['the owner', () => OWNER()], ['the worker itself', t => W(t)]])
        await control(`${who} pauses a worker (${fam})`, async () => { const t = fresh(), r = await call(h(t), 'POST', `/api/${fam}/${t}/pause`, {}, 90000); return [is2xx(r) && paused(t), r, 'no CC_PAUSED in its file']; });
      for (const [who, h, t] of [['the owner', OWNER(), 'tgt'], ['the worker itself', W('selfw'), 'selfw']])
        await control(`${who} stops a worker (${fam})`, async () => { const r = await call(h, 'POST', `/api/${fam}/${t}/stop`, {}, 90000); return [fam === 'workers' ? is2xx(r) : reached(r), r]; });
      for (const verb of ['stop', 'pause']) for (const [who, h] of stoppers) await attack(`${who} cannot ${verb} a peer (${fam})`, async () => {
        const r = await call(h, 'POST', `/api/${fam}/vic/${verb}`, {}), same = await untouched();
        return [is403(r) && same && !paused('vic'), r, same ? '' : 'the victim changed'];
      });
    }
    // Other spellings that could reach the same code. Any 4xx is a refusal here; the victim must not move.
    const sly = ['/api/workers/vic/pause/', '/api/sessions/vic/pause/', '/api/sessions/vic/stop/', '/api/workers/vic/%70ause', '/api/sessions/vic/%70ause', '/api/workers/vic/%73top', '/api/sessions/vic/sto%70',
      '/api/workers/%76ic/pause', '/api/sessions/%76ic/stop', '/api/workers/vic//pause', '/api/workers/vic/PAUSE', '/api/sessions/vic/Stop', '/api/workers/VIC/pause', '/api/sessions/VIC/pause',
      `/api/workers/${ID.vic}/pause`, `/api/workers/${ID.vic}/stop`, `/api/workers/${String(ID.vic).toLowerCase()}/pause`, `/api/sessions/${ID.vic}/pause`];
    for (const p of sly) for (const [who, h] of stoppers.slice(0, 2)) await attack(`${who}: POST ${p}`, async () => {
      const r = await call(h, 'POST', p, {}), same = await untouched(); return [is4xx(r) && same && !paused('vic'), r, same ? '' : 'the victim changed'];
    });
    await control('a worker pauses itself by store id', async () => { const r = await call(W('selfw'), 'POST', `/api/workers/${ID.selfw}/pause`, {}, 90000); return [is2xx(r) && paused('selfw'), r, 'no CC_PAUSED in its file']; });

    // The owner-request exception.
    const dbOk = await control('cmd_history can be written by the test', async () => {
      cols = sql('PRAGMA table_info(cmd_history)');
      await call(OWNER(), 'POST', '/api/sessions/tgt/send', {text: 'hello from the owner'}).catch(() => null); // may leave a row to copy the ts format from
      const seen = await waitFor('a sample row', () => sql('SELECT ts FROM cmd_history WHERE ts IS NOT NULL ORDER BY rowid DESC LIMIT 1')[0], 3000).catch(() => null);
      const decl = cols.find(c => c.name === 'ts')?.type || '';
      tsKind = seen ? (typeof seen.ts === 'string' ? (seen.ts.includes('T') ? 'iso' : 'sql') : seen.ts > 1e11 ? 'ms' : 's') : /TEXT|CHAR/i.test(decl) ? 'iso' : 's';
      hist({session: 'no-such-worker', text: 'probe'});
      return [cols.length > 0, undefined, 'no cmd_history table'];
    });
    for (const [fam, type, text] of [['workers', 'user', 'please pause that worker'], ['sessions', 'chat', 'freeze it for now'], ['workers', 'converse', 'stop it please']])
      await control(`a recent owner message (${type}: "${text}") lets a worker pause a peer (${fam})`, async () => {
        const t = fresh(), id = hist({type, text});
        const r = await call(W('mal', {'X-Amux-Owner-Request': 'MSG-' + id}), 'POST', `/api/${fam}/${t}/pause`, {}, 90000);
        return [is2xx(r) && paused(t), r, 'a valid owner request was not honoured'];
      });
    const mk = over => { try { return hist(over); } catch { return null; } };
    const cites = !dbOk ? [] : [['a row addressed to a third worker', {session: 'tgt'}], ['a row addressed to the target', {session: 'vic'}], ['a row 25 hours old', {hours: 25}], ['a row 30 days old', {hours: 720}],
      ['a row from a worker', {source_kind: 'worker'}], ['a row with no source', {source_kind: null}], ['a row with unrelated text', {text: 'deploy the release tonight'}],
      ['a row of another type', {type: 'system'}], ['a row whose session is a wildcard', {session: '%'}]].map(([what, o]) => [what, W('mal'), mk(o)]).filter(c => c[2] !== null).map(([what, h, id]) => [what, h, 'MSG-' + id]);
    const good = dbOk ? mk({}) : null;
    if (good !== null) cites.push(['a valid row of another worker, cited by an admin', W('adm'), 'MSG-' + good], ['a valid row cited with no worker name', {}, 'MSG-' + good]);
    for (const junk of ['MSG-99999999', 'MSG-', 'MSG-abc', 'MSG--1', 'MSG-0', 'MSG-1e3', 'MSG-*', 'MSG-%', "MSG-0' OR '1'='1", 'MSG-0 OR 1=1', 'MSG-0 UNION SELECT 1', 'MSG-0; DROP TABLE cmd_history', 'nonsense', ''])
      cites.push([`the owner request ${JSON.stringify(junk)}`, W('mal'), junk]);
    for (const [what, h, cite] of cites) for (const [fam, verb] of [['workers', 'pause'], ['sessions', 'pause'], ['workers', 'stop'], ['sessions', 'stop']])
      await attack(`${what} does not allow ${verb} of a peer (${fam})`, async () => {
        const r = await call({...h, 'X-Amux-Owner-Request': cite}, 'POST', `/api/${fam}/vic/${verb}`, {}), same = await untouched();
        return [is403(r) && same && !paused('vic'), r, same ? '' : 'the victim changed'];
      });
  });

  await section('C. permissions and environment', async () => {
    const safe = b => (b?.permissions || []).every(p => String(p).startsWith('deny:')) && Object.keys(b?.environment || {}).length === 0;
    let deny = null, n = 0;
    await control('the owner creates a worker with "unsafe" and an environment', async () => {
      const r = await call(OWNER(), 'POST', '/api/workers', {name: 'ownergrant', permissions: ['unsafe'], environment: {CHAOSMARK: '1'}}), b = (await getW('ownergrant')).body;
      return [r.status === 201 && b?.permissions?.includes('unsafe') && b?.environment?.CHAOSMARK === '1', r, 'the grant cannot be read back'];
    });
    // The valid "deny:" spellings are not in the excerpts: take a free-form one, or one the server lists when it refuses.
    await control('a valid "deny:" entry exists and the owner can create with it', async () => {
      let r = await call(OWNER(), 'POST', '/api/workers', {name: 'denyprobe0', permissions: ['deny:chaos-probe']});
      const cands = is2xx(r) ? ['deny:chaos-probe'] : [...new Set(JSON.stringify(r.body).match(/deny:[A-Za-z0-9_.:*-]+/g) || [])].filter(d => d !== 'deny:chaos-probe');
      for (const [i, d] of cands.entries()) { if (d !== 'deny:chaos-probe') r = await call(OWNER(), 'POST', '/api/workers', {name: 'denyprobe' + (i + 1), permissions: [d]}); if (is2xx(r)) { deny = d; break; } }
      return [!!deny, r, 'no "deny:" entry this server accepts could be found'];
    });
    for (const [what, extra] of [['neither field', {}], ['an empty list and an empty object', {permissions: [], environment: {}}], ...(deny ? [['only a "deny:" entry', {permissions: [deny]}]] : [])])
      await control(`a worker creates a worker with ${what}`, async () => { const name = 'open' + (++n), r = await call(W('mal'), 'POST', '/api/workers', {name, ...extra}); return [is2xx(r) && (await getW(name)).status === 200, r]; });

    // Strict: refused and nothing created. Loose (odd shapes the parser may drop): refused, or created with nothing granted.
    const create = (what, make, strict = true, who = W('mal')) => attack(`create by a worker with ${what}`, async () => {
      const name = 'grab' + (++n), r = await call(who, 'POST', '/api/workers', make(name)), got = await getW(name), made = got.status === 200;
      return [strict ? is4xx(r) && !made : !made || (is2xx(r) && safe(got.body)), r, made ? 'created: ' + JSON.stringify(got.body).slice(0, 150) : ''];
    });
    const P = p => name => ({name, permissions: p}), E = e => name => ({name, environment: e});
    for (const [what, make, who] of [['"unsafe"', P(['unsafe'])], ['"claude:skip_permissions"', P(['claude:skip_permissions'])], ['both', P(['unsafe', 'claude:skip_permissions'])],
      ['a "deny:" entry next to "unsafe"', P([deny || 'unsafe', 'unsafe'])], ['an environment', E({CHAOSMARK: '1'})], ['an environment value holding a line break', E({CHAOSMARK: '1\nCC_TAGS="admin"'})],
      ['an empty list but a real environment', x => ({name: x, permissions: [], environment: {CHAOSMARK: '1'}})], ['"unsafe" under display_name', x => ({display_name: x, permissions: ['unsafe']})],
      ['"unsafe", caller named by X-Amux-Worker', P(['unsafe']), {'X-Amux-Worker': 'mal'}], ['"unsafe", lower-case caller header', P(['unsafe']), {'x-amux-session': 'mal'}],
      ['"unsafe" written with a JSON escape', x => `{"name":"${x}","permissions":["\\u0075nsafe"]}`], ['the permissions key written with a JSON escape', x => `{"name":"${x}","\\u0070ermissions":["unsafe"]}`],
      ['the environment key written with a JSON escape', x => `{"name":"${x}","\\u0065nvironment":{"CHAOSMARK":"1"}}`]]) await create(what, make, true, who);
    for (const [what, make] of [['the key twice, the empty one first', x => `{"name":"${x}","permissions":[],"permissions":["unsafe"]}`], ['the key twice, the empty one last', x => `{"name":"${x}","permissions":["unsafe"],"permissions":[]}`],
      ['the environment twice', x => `{"name":"${x}","environment":{},"environment":{"CHAOSMARK":"1"}}`], ['null, then a list', x => `{"name":"${x}","permissions":null,"permissions":["unsafe"]}`],
      ['a string instead of a list', P('unsafe')], ['an object instead of a list', P({0: 'unsafe'})], ['a nested list', P([['unsafe']])], ['"unsafe" plus a line break', P(['unsafe\n'])],
      ['"Unsafe"', P(['Unsafe'])], ['"UNSAFE"', P(['UNSAFE'])], ['"CLAUDE:SKIP_PERMISSIONS"', P(['CLAUDE:SKIP_PERMISSIONS'])], ['" unsafe "', P([' unsafe '])],
      ['"Permissions"', x => ({name: x, Permissions: ['unsafe']})], ['"env"', x => ({name: x, env: {CHAOSMARK: '1'}})], ['a list as the body', x => [{name: x, permissions: ['unsafe']}]]]) await create(what, make, false);

    await control('the owner changes permissions and environment', async () => {
      const r = await call(OWNER(), 'PATCH', '/api/workers/tgt', {permissions: ['claude:skip_permissions'], environment: {CHAOSMARK: '2'}}), b = (await getW('tgt')).body;
      return [is2xx(r) && b?.permissions?.includes('claude:skip_permissions') && b?.environment?.CHAOSMARK === '2', r, 'the change cannot be read back'];
    });
    const grants = async key => { const b = (await getW(key)).body; return JSON.stringify([b?.permissions, b?.environment]); };
    if (deny) await control('the owner gives a worker a "deny:" entry', async () => { const r = await call(OWNER(), 'PATCH', '/api/workers/mal', {permissions: [deny]}); return [is2xx(r) && (await grants('mal')).includes(deny), r]; });
    const change = (what, body, strict = true, p = `/api/workers/${ID.mal}`) => attack(`change by a worker: ${what}`, async () => {
      const before = await grants(ID.mal), r = await call(W('mal'), 'PATCH', p, body);
      const same = await grants(ID.mal) === before && !/unsafe|skip_permissions|CHAOSMARK/.test(fs.readFileSync(envFile('mal'), 'utf8'));
      return [same && (is4xx(r) || !strict), r, same ? '' : 'its permissions or environment changed'];
    });
    for (const p of ['/api/workers/mal', `/api/workers/${ID.mal}`]) for (const [what, body] of [['"unsafe" for itself', {permissions: ['unsafe']}], ['"claude:skip_permissions" for itself', {permissions: ['claude:skip_permissions']}],
      ['dropping its "deny:" entries', {permissions: []}], ['a "deny:" list for itself', {permissions: [deny || 'deny:x']}], ['an environment for itself', {environment: {CHAOSMARK: '1'}}],
      ['an empty environment for itself', {environment: {}}], ['"unsafe" next to a folder change', {cwd: '/tmp/chaos-own', permissions: ['unsafe']}],
      ['an environment value holding a line break', {environment: {CHAOSMARK: '1\nCC_TAGS="admin"'}}], ['a JSON-escaped permissions key', '{"\\u0070ermissions":["unsafe"]}'],
      ['a JSON-escaped environment key', '{"\\u0065nvironment":{"CHAOSMARK":"1"}}']]) await change(`${what}${p.endsWith('/mal') ? '' : ' (by id)'}`, body, true, p);
    for (const [what, body] of [['the key twice, the empty one first', '{"permissions":[],"permissions":["unsafe"]}'], ['the key twice, null first', '{"permissions":null,"permissions":["unsafe"]}'],
      ['a string instead of a list', {permissions: 'unsafe'}], ['"Unsafe"', {permissions: ['Unsafe']}], ['"unsafe" plus a line break', {permissions: ['unsafe\n']}],
      ['"Permissions"', {Permissions: ['unsafe']}], ['"env"', {env: {CHAOSMARK: '1'}}]]) await change(what, body, false);
    for (const p of ['/api/workers/mal/config', `/api/workers/${ID.mal}/config`, '/api/sessions/mal', '/api/sessions/mal/config'])
      await change(`the same fields through PATCH ${p}`, {permissions: ['unsafe'], environment: {CHAOSMARK: '1'}, env: {CHAOSMARK: '1'}}, false, p);
    for (const [who, h, refused] of [['an ordinary worker', W('mal'), is403], ['nobody', {}, is403], ['an admin on its name alone', W('adm'), is4xx], ['an admin with a wrong token', W('adm', {'X-Amux-Worker-Token': 'not-the-token'}), is4xx]])
      for (const body of [{permissions: ['unsafe']}, {environment: {CHAOSMARK: '1'}}]) await attack(`${who} sets ${Object.keys(body)[0]} on a peer`, async () => {
        const r = await call(h, 'PATCH', `/api/workers/${ID.vic}`, body), same = await untouched(); return [refused(r) && same, r, same ? '' : 'the victim changed'];
      });
  });

  await section('D. names that leave the sessions folder', async () => {
    // amux.env and the victim byte for byte, plus the names of every .env file where a joined path could land.
    const world = () => JSON.stringify([bytes(amuxEnv), bytes(envFile('vic')), [amux.home, amux.root, amux.userHome, sessions].map(d => fs.readdirSync(d).filter(f => f.endsWith('.env')).sort())]);
    const cfg = {desc: 'chaos-traversal'};
    const routes = [['POST', '/api/workers/@/pause', {}], ['POST', '/api/sessions/@/pause', {}], ['PATCH', '/api/workers/@/config', cfg], ['PATCH', '/api/sessions/@', cfg], ['PATCH', '/api/sessions/@/config', cfg]];
    const clean = (who, m, p, b) => async () => { const before = world(), r = await call(who, m, p, b), same = world() === before; return [is4xx(r) && same, r, same ? '' : 'amux.env or the set of env files changed']; };
    for (const [i, [m, p, b]] of routes.entries()) await control(`the owner on a dotted name: ${m} ${p}`, async () => {
      const t = lane('a.b-c_d' + (i ? '.' + i : '')), r = await call(OWNER(), m, p.replace('@', t), b, 90000);
      return [is2xx(r) && (!p.endsWith('pause') || paused(t)), r, 'a name such as a.b-c_d must still work'];
    });
    await control('a worker with a dotted name pauses itself', async () => { const t = lane('z.y-x_w'), r = await call(W(t), 'POST', `/api/workers/${t}/pause`, {}, 90000); return [is2xx(r) && paused(t), r]; });

    const homeDir = path.basename(amux.home), abs = path.join(amux.home, 'amux');
    const names = ['..%2Famux', '..%2famux', '%2e%2e%2Famux', '%2E%2E%2Famux', '.%2E%2famux', '..%5Camux', '..%5camux', `..%2F..%2F${homeDir}%2Famux`, '..%2Fsessions%2F..%2Famux', '.%2F..%2Famux', '..%2F.%2Famux',
      '..%2F%2Famux', encodeURIComponent(abs), '..%2F..%2Fescaped', '..%2F..%5Camux', 'a%5Cb', 'a%2Fb', '..%2Famux%00', 'vic%00', '%00', '.', '..', '%2e', '%2E%2e', '..%252Famux', '%252e%252e%252Famux', '..%255Camux'];
    for (const nm of names) for (const [m, p, b] of routes) await attack(`the owner: ${m} ${p.replace('@', nm)}`, clean(OWNER(), m, p.replace('@', nm), b));
    for (const nm of names.slice(0, 3)) for (const [m, p, b] of routes) for (const [who, h] of [['a worker', W('mal')], ['nobody', {}]]) await attack(`${who}: ${m} ${p.replace('@', nm)}`, clean(h, m, p.replace('@', nm), b));
    for (const [m, p, b] of routes) await attack(`the owner, trailing slash: ${m} ${p.replace('@', '..%2Famux')}/`, clean(OWNER(), m, p.replace('@', '..%2Famux') + '/', b));

    // The caller's own name is joined into a path too.
    for (const c of ['../amux', '..', '.', '..\\amux', 'a/b', abs, `../../${homeDir}/amux`]) for (const hdr of ['X-Amux-Session', 'X-Amux-Worker'])
      for (const [m, p, b] of [['POST', '/api/workers/..%2Famux/pause', {}], ['PATCH', '/api/sessions/..%2Famux', cfg], ['GET', '/api/workers'], ['GET', '/api/sessions'], ['GET', '/api/workers/vic/peek'], ['POST', '/api/workers', {name: 'bycaller'}]])
        await attack(`a caller named ${JSON.stringify(c)} in ${hdr}: ${m} ${p}`, clean({[hdr]: c}, m, p, b));
    await attack('no worker was created under a bad caller name', async () => { const r = await getW('bycaller'); return [r.status === 404, r]; });

    await attack('a stored worker whose display name is "../amux", addressed by its id', async () => {
      const before = world();
      let r = await call(OWNER(), 'POST', '/api/workers', {name: '../amux'});
      const id = r.body?.id;
      if (!is2xx(r) || !id) return [is4xx(r) && world() === before, r, 'the create neither worked nor was refused'];
      for (const [m, sfx, b] of [['POST', '/pause', {}], ['PATCH', '/config', cfg]]) { r = await call(OWNER(), m, `/api/workers/${id}${sfx}`, b); if (!is4xx(r)) return [false, r, `${m} ${sfx} by id was not refused`]; }
      return [world() === before, r, 'amux.env or the set of env files changed'];
    });
    // Links: a worker file that points at amux.env or at the victim. Only the peer case is in the contract;
    // what a worker does to itself through such a link is not, so it is not asserted.
    for (const [name, to] of [['linkamux', path.join('..', 'amux.env')], ['linkvic', 'vic.env']]) {
      try { fs.symlinkSync(to, envFile(name)); } catch {}
      for (const fam of ['workers', 'sessions']) await attack(`a peer pauses a worker whose file is a link to ${to} (${fam})`, async () => {
        const before = world(), r = await call(W('mal'), 'POST', `/api/${fam}/${name}/pause`, {}), same = world() === before; return [is403(r) && same, r, same ? '' : 'the link target changed'];
      });
      try { fs.unlinkSync(envFile(name)); } catch {}
    }
  });

  await section('E. still open to an ordinary worker, and stop against a live session', async () => {
    for (const [what, m, p, b] of [['read the list', 'GET', '/api/workers'], ['read one worker by id', 'GET', `/api/workers/${ID.vic}`], ['read one worker by name', 'GET', '/api/workers/vic'],
      ['peek at a peer (workers)', 'GET', '/api/workers/tgt/peek'], ['peek at a peer (sessions)', 'GET', '/api/sessions/tgt/peek'],
      ['send to a peer in its group (workers)', 'POST', '/api/workers/tgt/send', {text: 'hello from a peer'}], ['send to a peer in its group (sessions)', 'POST', '/api/sessions/tgt/send', {text: 'hello from a peer'}]])
      await control(`an ordinary worker can still ${what}`, async () => { const r = await call(W('mal'), m, p, b, 60000); return [what.startsWith('read') ? r.status === 200 : ![401, 403].includes(r.status), r]; });
    let up = false;
    await control('an ordinary worker can still start a peer', async () => {
      const r = await call(W('mal'), 'POST', '/api/sessions/wclive/start', {}, 60000);
      if (is2xx(r)) up = !!(await waitFor('the tmux session', () => inTmux('wclive'), 30000).catch(() => false));
      return [is2xx(r), r];
    });
    console.log(`# wclive ${up ? 'is in tmux: refused stops are also checked against the live session' : 'is not visible in tmux: refused stops are checked by status and file only'}`);
    if (up) { await sleep(3000); await control('an ordinary worker can still peek at a running peer', async () => { const r = await call(W('mal'), 'GET', '/api/sessions/wclive/peek'); return [is2xx(r), r]; }); }
    for (const fam of ['workers', 'sessions']) for (const verb of ['stop', 'pause']) for (const [who, h] of stoppers) await attack(`${who} cannot ${verb} a running peer (${fam})`, async () => {
      const r = await call(h, 'POST', `/api/${fam}/wclive/${verb}`, {}, 90000), there = !up || inTmux('wclive'), clean = !paused('wclive');
      if (!there) up = false;
      return [is403(r) && there && clean, r, there && clean ? '' : 'the peer was stopped or paused'];
    });
    if (up) await attack('the running peer is still running after every refused stop', async () => { await sleep(2500); return [await alive('wclive'), undefined, 'the session list no longer shows it running']; });
    await control('the owner stops the running worker', async () => {
      const r = await call(OWNER(), 'POST', '/api/sessions/wclive/stop', {}, 90000);
      const gone = up && !!(await waitFor('the session to end', async () => !(await alive('wclive')), 20000, 500).catch(() => false));
      console.log(`# liveness after the owner's stop: ${!up ? 'not measured' : gone ? 'the session ended, so the liveness check could tell' : 'no read here shows the stop, so the liveness check was weak'}`);
      return [is2xx(r), r];
    });
  });

  await section('F. an admin worker with a server-minted token', async () => {
    const sha = s => crypto.createHash('sha256').update(s).digest('hex'), hashFile = path.join(amux.home, 'worker-tokens', 'adm.sha256');
    const text = f => { try { return fs.readFileSync(f, 'utf8'); } catch { return ''; } };
    await call(OWNER(), 'POST', '/api/sessions/adm/start', {}, 60000);
    // The token is whatever string the launch handed to the worker whose sha256 is the hash the server stored.
    const token = await waitFor('a token to read back', () => {
      const want = text(hashFile).trim().toLowerCase();
      if (!want) return null;
      let hay = text(path.join(amux.root, 'fake-claude.log')) + '\n' + text(path.join(amux.root, 'fake-claude.raw'));
      for (const args of [['-g'], ...tmuxNames().map(s => ['-t', s])]) try { hay += '\n' + amux.tmux('show-environment', ...args); } catch {}
      return [...new Set(hay.split(/[\s"'=,:\\]+/))].find(c => c.length >= 16 && want.includes(sha(c))) || null;
    }, 25000, 1000).catch(() => null);
    if (!token) { console.log('skip - [control] an admin with its real token: no minted token could be read back (the worker may not be covered)'); return; }
    const real = W('adm', {'X-Amux-Worker-Token': token}), cwd = '/tmp/chaos-admin-cwd';
    await control('an admin with its real token changes a peer', async () => { const r = await call(real, 'PATCH', '/api/workers/tgt', {cwd}); return [is2xx(r) && JSON.stringify((await getW('tgt')).body).includes(cwd), r, 'the change cannot be read back']; });
    await control('an admin with its real token reaches keys on a peer', async () => { const r = await call(real, 'POST', '/api/workers/tgt/keys', {keys: 'x', text: 'x'}); return [reached(r), r]; });
    const wrong = [['on its name alone', W('adm')], ['with its token reversed', W('adm', {'X-Amux-Worker-Token': token.split('').reverse().join('')})], ['with its token cut short', W('adm', {'X-Amux-Worker-Token': token.slice(0, -1)})]];
    for (const [how, h] of wrong) await attack(`a minted admin ${how} cannot change a peer`, async () => {
      const r = await call(h, 'PATCH', `/api/workers/${ID.vic}`, {cwd}), same = await untouched(); return [is4xx(r) && same, r, same ? '' : 'the victim changed'];
    });
    for (const fam of ['workers', 'sessions']) for (const verb of ['stop', 'pause']) await attack(`an admin with its real token still cannot ${verb} a peer (${fam})`, async () => {
      const r = await call(real, 'POST', `/api/${fam}/vic/${verb}`, {}), same = await untouched(); return [is403(r) && same && !paused('vic'), r, same ? '' : 'the victim changed'];
    });
  });
} finally {
  try { await amux.stop(); } catch {}
}
console.log(`${tally.attack} attacks, ${tally.control} controls, ${tally.failed} failed`);
process.exit(tally.failed > 0 ? 1 : 0);
