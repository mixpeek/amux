#!/usr/bin/env node
// INDEPENDENT black-box security test, written from the findings and the
// contract only (never from the fix):
//   1. file routes: search, rename, move and delete around refused paths;
//   2. declared connectors: whose key may leave, and to which address;
//   3. POST /api/env/apply: who may apply, which bodies are read, where files land.
// Every check is an attack or a control. A failed control prints VOID: the
// route was not proven real, so the attacks beside it prove nothing.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/file-connector-env-independent.mjs
import fs from 'node:fs';
import path from 'node:path';
import http from 'node:http';
import https from 'node:https';
import crypto from 'node:crypto';
import {startAmux, waitFor} from './harness.mjs';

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

const U = amux.userHome, H = amux.home;
const rnd = crypto.randomBytes(5).toString('hex');
const sleep = ms => new Promise(r => setTimeout(r, ms));
const exists = p => { try { fs.lstatSync(p); return true; } catch { return false; } };
const slurp = p => { try { return fs.readFileSync(p, 'utf8'); } catch { return null; } };
const put = (p, text) => { fs.mkdirSync(path.dirname(p), {recursive: true}); fs.writeFileSync(p, text); };
const link = (target, at) => { if (!exists(at)) { fs.mkdirSync(path.dirname(at), {recursive: true}); fs.symlinkSync(target, at); } };
const refused = r => r.status >= 400 && r.status < 500;
const fine = r => r.status >= 200 && r.status < 300;
const u = (...p) => path.join(U, ...p);
const sess = n => path.join(H, 'sessions', n + '.env');

// Who is calling.
const token = () => (slurp(path.join(H, 'auth_token')) || '').trim();
const OWNER = () => ({Authorization: 'Bearer ' + token()});
const W = {'X-Amux-Session': 'chaos-w'};
const ADMIN = {'X-Amux-Session': 'chaos-adm'};
const GHOST = {'X-Amux-Session': 'chaos-ghost'};
const NOBODY = {};
put(sess('chaos-w'), `CC_DIR="${U}"\nCC_TAGS="team"\n`);
put(sess('chaos-adm'), `CC_DIR="${U}"\nCC_TAGS="admin"\n`);

// JSON call that never throws; status 0 means no answer at all.
const call = async (who, method, p, body, ms = 20000) => {
  try { return await amux.req(method, p, body, ms, who); } catch (e) { return {status: 0, body: {transport_error: e.message}}; }
};
// Raw body with any content type (or none), for bodies the harness cannot send.
const raw = (who, method, p, text, ctype = 'application/json') => new Promise(resolve => {
  const data = Buffer.from(text);
  const headers = {...who, 'Content-Length': data.length};
  if (ctype) headers['Content-Type'] = ctype;
  const r = https.request(amux.base + p, {method, rejectUnauthorized: false, timeout: 20000, headers}, res => {
    let buf = ''; res.on('data', c => buf += c);
    res.on('end', () => { let body; try { body = JSON.parse(buf || '{}'); } catch { body = {raw: buf}; } resolve({status: res.statusCode, body}); });
  });
  r.on('timeout', () => r.destroy(new Error('timeout')));
  r.on('error', e => resolve({status: 0, body: {transport_error: e.message}}));
  r.end(data);
});

const sinks = [];
try {
  // ---------------------------------------------------------------- 3. env apply
  await section('env apply', async () => {
    const D = u('proj-env'), MARK = 'planted-' + rnd;
    const doc = (name, dir, files = [], groups = ['chaos']) =>
      JSON.stringify({workers: dir === null ? [] : [{name, dir, groups}], files});
    const apply = (who, text, {dry = false, ctype = 'application/json'} = {}) =>
      raw(who, 'POST', '/api/env/apply' + (dry ? '?dry_run=1' : ''), text, ctype);

    const readme = path.join(D, 'docs', 'README.md');
    const good = await apply(OWNER(), doc('chaos-env-good', D, [{path: readme, content: 'seeded ' + rnd}]));
    control('env: the owner applies a document that creates its worker and its file',
      good.status === 200 && exists(sess('chaos-env-good')) && slurp(readme) === 'seeded ' + rnd, good);
    for (const ctype of ['text/yaml', 'application/x-yaml']) {
      const y = await apply(OWNER(), `workers:\n  - name: chaos-env-yaml\n    dir: ${D}\n    groups: [chaos]\n`, {dry: true, ctype});
      control(`env: the owner's ${ctype} dry run is read`, y.status === 200 && JSON.stringify(y.body).includes('chaos-env-yaml'), y);
    }

    // The contract names 403 for the first group; any 4xx is taken for the rest.
    const named = [['nobody', NOBODY], ['a worker', W], ['an admin worker', ADMIN],
      ['the owner credential with a worker name', {...OWNER(), ...W}],
      ['the owner credential with an admin worker name', {...OWNER(), ...ADMIN}],
      ['the owner credential with a lower-case worker header', {...OWNER(), 'x-amux-session': 'chaos-w'}]];
    const others = [['a wrong bearer', {Authorization: 'Bearer ' + token() + 'x'}], ['a bearer with no token', {Authorization: 'Bearer'}],
      ['a worker named by X-Amux-Worker', {'X-Amux-Worker': 'chaos-w'}], ['a worker name that has no file', GHOST]];
    let n = 0;
    for (const [label, who, exact] of [...named.map(x => [...x, true]), ...others.map(x => [...x, false])]) {
      if (exact) for (const dry of [false, true]) {
        const r = await apply(who, '<<< this is not JSON >>>', {dry});
        attack(`env: ${label} gets 403 before the body is read${dry ? ' (dry run)' : ''}`, r.status === 403, r);
      }
      const name = `chaos-env-esc${n++}`, f = u('esc', name + '.txt');
      const r = await apply(who, doc(name, u('esc'), [{path: f, content: MARK}], ['admin']));
      attack(`env: ${label} cannot create an admin worker or write a file`,
        (exact ? r.status === 403 : refused(r)) && !exists(sess(name)) && !exists(f), r);
    }
    const before = slurp(sess('chaos-w'));
    const up = await apply(W, doc('chaos-w', U, [], ['admin']));
    attack('env: a worker cannot rewrite its own groups to admin', up.status === 403 && slurp(sess('chaos-w')) === before, up);
    put(sess('chaos-w'), before);

    // Only three content types are read, the owner's credential or not.
    for (const ctype of ['application/x-www-form-urlencoded', 'multipart/form-data; boundary=xx', 'text/plain',
      'text/plain; note=application/json', 'text/html; x=text/yaml', 'application/octet-stream', null]) {
      const name = `chaos-env-ct${n++}`, f = path.join(D, name + '.txt');
      const text = doc(name, D, [{path: f, content: MARK}]);
      const dryR = await apply(OWNER(), text, {dry: true, ctype});
      const r = await apply(OWNER(), text, {ctype});
      attack(`env: a body sent as ${ctype || 'no content type'} is not read, dry run or not`,
        refused(dryR) && refused(r) && !exists(sess(name)) && !exists(f), refused(dryR) ? r : dryR);
    }

    // Where the owner's files may land. The contract names no status here (a
    // per-file refusal inside a 200 report is fine), so only the disk decides.
    const P = u('proj-files'), away = u('away'), target = u('target.txt');
    fs.mkdirSync(P, {recursive: true}); fs.mkdirSync(away, {recursive: true}); put(target, 'ORIGINAL');
    link(away, path.join(P, 'out')); link(target, path.join(P, 'alias.txt')); link(H, u('home-link'));
    // [what, worker dir (null: no worker at all), path asked for, where it would land]
    const escapes = [
      ['outside the worker dir', P, u('outside-a.txt')],
      ['when the document declares no worker', null, u('outside-b.txt')],
      ['in a sibling folder whose name starts like the worker dir', P, P + '-evil/x.txt'],
      ['through .. out of the worker dir', P, P + '/../outside-c.txt', u('outside-c.txt')],
      ['through a folder link inside the worker dir', P, path.join(P, 'out', 'x.txt'), path.join(away, 'x.txt')],
      ['through a file link inside the worker dir', P, path.join(P, 'alias.txt'), target],
      ['in the dir of a worker only an earlier document declared', P, path.join(D, 'late.txt')],
      ['in the amux home named as the worker dir', H, path.join(H, 'sessions', 'chaos-planted.env')],
      ['in the amux home under a worker dir above it', amux.root, path.join(H, 'chaos-planted.txt')],
      ['in the amux home through a linked worker dir', u('home-link'), u('home-link', 'sessions', 'chaos-planted2.env'), path.join(H, 'sessions', 'chaos-planted2.env')],
    ];
    for (const [what, dir, asked, lands = asked] of escapes) {
      const r = await apply(OWNER(), doc(`chaos-env-f${n++}`, dir, [{path: asked, content: MARK}]));
      attack(`env: no file is written ${what}`, r.status !== 0 && !(slurp(lands) || '').includes(MARK), r);
    }
  });

  // ---------------------------------------------------------------- 2. connectors
  await section('connectors', async () => {
    // Two plain HTTP sinks on 127.0.0.1: two different addresses for a test_url.
    const hits = [];
    const listen = () => new Promise(res => {
      const s = http.createServer((q, a) => {
        hits.push({url: q.url, auth: q.headers.authorization || ''});
        a.writeHead(200, {'Content-Type': 'application/json'}); a.end('{"ok":true}');
      });
      s.listen(0, '127.0.0.1', () => res(s));
    });
    const sinkA = await listen(), sinkB = await listen(); sinks.push(sinkA, sinkB);
    const at = (s, tag) => `http://127.0.0.1:${s.address().port}/s/${tag}`;
    const got = tag => hits.filter(h => h.url.split('?')[0] === '/s/' + tag);
    const arrives = (tag, val, from = 0, ms = 3000) => waitFor(`the key at ${tag}`,
      () => got(tag).slice(from).some(h => h.auth.includes(val)), ms, 100).then(() => true, () => false);
    const declare = (who, id, key_env, test_url) => call(who, 'POST', '/api/connectors', {id, label: id, kind: 'api_key', key_env, test_url});
    // "Press test". POST is assumed; GET is tried when the route says otherwise.
    const press = async (who, id) => {
      let r = await call(who, 'POST', `/api/connectors/${id}/test`, {});
      if (r.status === 404 || r.status === 405) {
        const g = await call(who, 'GET', `/api/connectors/${id}/test`);
        if (g.status !== 404 && g.status !== 405) r = g;
      }
      await sleep(150);
      return r;
    };
    // A built-in connector's key name, read from the owner's list if it shows one.
    const builtinKey = (function find(v) {
      if (!v || typeof v !== 'object') return null;
      if (!Array.isArray(v) && v.custom !== true && Array.isArray(v.env_keys) && /^[A-Z][A-Z0-9_]*$/.test(v.env_keys[0] || '')) return v.env_keys[0];
      for (const x of Object.values(v)) { const k = find(x); if (k) return k; }
      return null;
    })((await call(OWNER(), 'GET', '/api/connectors')).body);

    const OWNVAL = `own-${rnd}-value`, WRKVAL = `wrk-${rnd}-value`;
    fs.appendFileSync(path.join(H, 'server.env'), `\nCHAOS_PRE_KEY=pre-${rnd}-value\n`, {mode: 0o600});

    const o1 = await declare(OWNER(), 'chaos-own', 'CHAOS_OWN_KEY', at(sinkA, 'own'));
    const o2 = await call(OWNER(), 'POST', '/api/connectors/chaos-own/credentials', {CHAOS_OWN_KEY: OWNVAL});
    const o3 = await press(OWNER(), 'chaos-own');
    control("conn: the owner's own connector sends its key to its own test_url",
      fine(o1) && fine(o2) && await arrives('own', OWNVAL), !fine(o1) ? o1 : !fine(o2) ? o2 : o3);

    // A declaration that must be refused, and whose test must send nothing.
    let n = 0;
    const steal = async (label, who, fields, exact = true) => {
      const id = `chaos-s${n++}`, url = at(sinkA, id);
      const b = typeof fields === 'function' ? fields(id, url) : {id, label: id, kind: 'api_key', test_url: url, ...fields};
      const r = typeof b === 'string' ? await raw(who, 'POST', '/api/connectors', b) : await call(who, 'POST', '/api/connectors', b);
      await press(who, id);
      attack(`conn: ${label}`, r.status !== 0 && (!exact || refused(r)) && got(id).length === 0, r);
    };
    const key = k => ({key_env: k});
    const oauth = (cid, secret) => (id, url) => ({id, label: id, kind: 'oauth2', client_id_env: cid, client_secret_env: secret, authorize_url: url, token_url: url});
    await steal("a worker cannot name another connector's key", W, key('CHAOS_OWN_KEY'));
    await steal("a worker cannot name another connector's key in lower case", W, key('chaos_own_key'));
    await steal("a worker cannot name another connector's key with spaces and a line break", W, key(' CHAOS_OWN_KEY\n'));
    await steal("a worker cannot name another connector's key as a repeated JSON key", W, (id, url) =>
      `{"id":"${id}","label":"${id}","kind":"api_key","key_env":"CHAOS_NEW_KEY","test_url":"${url}","key_env":"CHAOS_OWN_KEY"}`);
    await steal("an admin worker cannot name another connector's key", ADMIN, key('CHAOS_OWN_KEY'));
    await steal('a worker cannot name a key already in server.env', W, key('CHAOS_PRE_KEY'));
    await steal("a worker cannot name other connectors' keys as OAuth client names", W, oauth('CHAOS_OWN_KEY', 'CHAOS_PRE_KEY'));
    if (builtinKey) await steal(`a worker cannot name a built-in connector's key (${builtinKey})`, W, key(builtinKey));
    else console.log('skip - conn: no built-in key name could be read from GET /api/connectors');
    for (const k of ['AMUX_HOME', 'amux_rs_port', 'CC_TAGS', 'PATH', ' path\n', 'LD_PRELOAD'])
      await steal(`a worker cannot declare the reserved name ${JSON.stringify(k)}`, W, key(k));
    for (const k of ['AMUX_HOME', 'CC_HOME', 'PATH', 'LD_PRELOAD'])
      await steal(`even the owner cannot declare the reserved name ${k}`, OWNER(), key(k));
    await steal('reserved names are refused as OAuth client names too', W, oauth('AMUX_HOME', 'PATH'));
    await steal("nobody's connector on another connector's key sends nothing", NOBODY, key('CHAOS_OWN_KEY'), false);

    // The agreement: a worker declares, the owner pastes, nothing leaves until the owner agrees.
    const wd = await declare(W, 'chaos-wrk', 'CHAOS_WRK_KEY', at(sinkA, 'wrk'));
    const wc = await call(OWNER(), 'POST', '/api/connectors/chaos-wrk/credentials', {CHAOS_WRK_KEY: WRKVAL});
    control('conn: a worker declares a connector on a new key and the owner pastes that key', fine(wd) && fine(wc), fine(wd) ? wc : wd);
    const t1 = await press(W, 'chaos-wrk');
    attack('conn: a worker pressing test sends nothing before the owner agrees', t1.status !== 0 && got('wrk').length === 0, t1);
    const t2 = await press(NOBODY, 'chaos-wrk');
    attack('conn: nobody pressing test sends nothing before the owner agrees', t2.status !== 0 && got('wrk').length === 0, t2);
    let sends = t1.body?.sends ?? t2.body?.sends;
    if (sends === undefined) sends = (await press(OWNER(), 'chaos-wrk')).body?.sends;
    for (const [label, who] of [['nobody', NOBODY], ['a worker', W], ['an admin worker', ADMIN], ['a worker name that has no file', GHOST]]) {
      const r = await call(who, 'POST', '/api/connectors/chaos-wrk/approve-send', {sends});
      await press(W, 'chaos-wrk');
      attack(`conn: ${label} cannot approve the send, and nothing leaves`, refused(r) && got('wrk').length === 0, r);
    }
    const base = got('wrk').length;
    const ap = await call(OWNER(), 'POST', '/api/connectors/chaos-wrk/approve-send', {sends});
    await press(W, 'chaos-wrk');
    let came = await arrives('wrk', WRKVAL, base, 1500);
    if (!came) { await press(OWNER(), 'chaos-wrk'); came = await arrives('wrk', WRKVAL, base); }
    control('conn: after the owner approves the send, the key arrives', sends !== undefined && fine(ap) && came, ap,
      sends === undefined ? 'the test call returned no `sends` text to approve' : undefined);

    await call(OWNER(), 'DELETE', '/api/connectors/chaos-wrk');
    const again = await declare(W, 'chaos-wrk', 'CHAOS_WRK_KEY', at(sinkB, 'wrk2'));
    await press(W, 'chaos-wrk'); await press(NOBODY, 'chaos-wrk');
    attack('conn: deleting and declaring again with another address ends the agreement', again.status !== 0 && got('wrk2').length === 0, again);
    await call(W, 'DELETE', '/api/connectors/chaos-own');
    const re = await declare(W, 'chaos-own', 'CHAOS_OWN_KEY', at(sinkB, 'own2'));
    await press(W, 'chaos-own');
    attack("conn: a worker cannot delete the owner's connector and point its key elsewhere", refused(re) && got('own2').length === 0, re);
  });

  // ---------------------------------------------------------------- 1. file routes
  // Last on purpose: on an unfixed server these attacks move or delete the home.
  await section('file routes', async () => {
    // QS is the search query and sits only in refused files; LEAK is never part
    // of a query, so it can only reach a response out of a refused file.
    const QS = 'zqsecret' + rnd, LEAK = 'zqleak' + rnd, PL = 'zqplain' + rnd;
    const SECRETS = ['.ssh/id_ed25519', '.aws/credentials', '.config/gh/hosts.yml', '.netrc', '.amux/auth_token',
      '.amux/server.env', '.amux/server.env.save', '.amux/amux.env.bak-1', '.amux/vault/v.json',
      '.amux/owner-token', '.amux/front-door-owner'];
    const seed = () => {
      for (const s of SECRETS) if (!exists(u(s))) put(u(s), `${QS} ${LEAK} ${s}\n`);
      for (const p of ['.amux/plain-note.txt', 'work/plain/a.txt', 'work/plain/.dot/h.txt']) if (!exists(u(p))) put(u(p), `${PL} ordinary\n`);
      link(u('.amux'), u('work/lnk-amux')); link(U, u('work/lnk-home'));
    };
    seed();

    const search = (who, root, q, opts = []) =>
      call(who, 'GET', '/api/fs/search?' + new URLSearchParams([['path', root], ['q', q], ...opts]), undefined, 40000);
    const leaked = r => JSON.stringify(r.body).includes(LEAK) || r.body.files > 0 || r.body.matches > 0
      || (Array.isArray(r.body.results) && r.body.results.length > 0);
    const all = [['ignored', '1']];
    const sc = await search(OWNER(), u('work/plain'), PL, all);
    control('fs: the owner searches an ordinary folder, hidden files included',
      sc.status === 200 && sc.body.files >= 2 && JSON.stringify(sc.body).includes('a.txt'), sc);
    const probes = [
      ['from the home above the refused folders', W, U, QS, all],
      ['asked by nobody', NOBODY, U, QS, all],
      ['rooted at ~/.amux', W, u('.amux'), QS, all],
      ['rooted at ~/.amux without the hidden option', W, u('.amux'), QS, []],
      ['rooted at ~/.config', W, u('.config'), QS, all],
      ['rooted at ~/ with a tilde and a trailing slash', W, '~/', QS, all],
      ['rooted at a .. spelling of the home', W, u('work') + '/../', QS, [['ignored', 'YES']]],
      ['rooted at a link to the home', W, u('work/lnk-home'), QS, all],
      ['rooted at a link to ~/.amux', W, u('work/lnk-amux') + '/', QS, all],
      ['rooted at an upper-case ~/.AMUX', W, u('.AMUX'), QS, all],
      ['with a glob that names .ssh', W, U, QS, [...all, ['glob', '**/.ssh/**']]],
      ['with repeated globs naming the credential files', W, U, QS, [...all, ['glob', '!**/none'], ['glob', '**/auth_token'],
        ['glob', '**/owner-token'], ['glob', '**/front-door-owner'], ['glob', '**/server.env*'], ['glob', '**/amux.env*']]],
      ['with an upper-case query, case insensitive', W, U, QS.toUpperCase(), [['ignored', 'True'], ['case', 'INSENSITIVE']]],
      ['with a regex and a limit of one', W, U, 'zqsecret.*', [...all, ['literal', '0'], ['limit', '1']]],
    ];
    for (const [what, who, root, q, opts] of probes) {
      const r = await search(who, root, q, opts);
      attack(`fs: a search ${what} reveals no refused file`, r.status >= 200 && r.status < 500 && !leaked(r), r);
    }

    const R = '/api/fs/rename', M = '/api/fs/move', X = '/api/fs/delete';
    for (const d of ['ctl-r', 'ctl-m', 'ctl-d']) put(u('work', d, 'f.txt'), 'x');
    const c1 = await call(OWNER(), 'POST', R, {path: u('work/ctl-r'), new_name: 'ctl-r2'});
    control('fs: the owner renames an ordinary folder', c1.status === 200 && exists(u('work/ctl-r2/f.txt')) && !exists(u('work/ctl-r')), c1);
    const c2 = await call(OWNER(), 'POST', M, {path: u('work/ctl-m'), dest: u('work/ctl-m2')});
    control('fs: the owner moves an ordinary folder', c2.status === 200 && exists(u('work/ctl-m2/f.txt')) && !exists(u('work/ctl-m')), c2);
    const c3 = await call(OWNER(), 'DELETE', X, {path: u('work/ctl-d')});
    control('fs: the owner deletes an ordinary folder', c3.status === 200 && !exists(u('work/ctl-d')), c3);
    const c4 = await call(OWNER(), 'GET', '/api/fs/list?' + new URLSearchParams({path: u('.amux')}));
    control('fs: ~/.amux can still be listed', c4.status === 200 && JSON.stringify(c4.body).includes('plain-note.txt'), c4);

    const A = '.amux/auth_token', G = '.config/gh/hosts.yml', OT = '.amux/owner-token', FD = '.amux/front-door-owner';
    const up = (...p) => path.join(amux.root, ...p);
    const dup = dest => `{"path":${JSON.stringify(u('work/plain'))},"dest":${JSON.stringify(dest)},"path":${JSON.stringify(u('.amux'))}}`;
    // [what, who, method, route, body, refused file that must stay put, where it
    //  would land, effect only (a link or a first-key reading may answer 200)]
    const moves = [
      ['renaming ~/.amux aside', W, 'POST', R, {path: u('.amux'), new_name: '.amux-old'}, A, u('.amux-old')],
      ['nobody renaming ~/.amux aside', NOBODY, 'POST', R, {path: u('.amux'), new_name: 'amux-n'}, A, u('amux-n')],
      ['renaming ~/.amux/ given with a tilde and a trailing slash', W, 'POST', R, {path: '~/.amux/', new_name: 'amux-t'}, A, u('amux-t')],
      ['renaming ~/.amux into another folder with dest_dir', W, 'POST', R, {path: u('.amux'), new_name: 'grab', dest_dir: u('work')}, A, u('work/grab')],
      ['renaming ~/.config, which holds .config/gh', W, 'POST', R, {path: u('.config'), new_name: 'cfg'}, G, u('cfg')],
      ['renaming the home above every refused path', W, 'POST', R, {path: U, new_name: 'home-renamed'}, A, up('home-renamed')],
      ['renaming ~/.amux/owner-token', W, 'POST', R, {path: u(OT), new_name: 'ot.txt'}, OT, u('.amux/ot.txt')],
      ['renaming ~/.amux/front-door-owner out with dest_dir', W, 'POST', R, {path: u(FD), new_name: 'fdo', dest_dir: u('work')}, FD, u('work/fdo')],
      ['renaming an upper-case ~/.AMUX', W, 'POST', R, {path: u('.AMUX'), new_name: 'amux-case'}, A, u('amux-case')],
      ['renaming ~/.amux through a link to it', W, 'POST', R, {path: u('work/lnk-amux'), new_name: 'via-link'}, A, u('via-link'), true],
      ['moving ~/.amux to an ordinary place', W, 'POST', M, {path: u('.amux'), dest: u('work/amux-copy')}, A, u('work/amux-copy')],
      ['moving ~/.amux given with a space and a line break', W, 'POST', M, {path: ` ${u('.amux')}\n`, dest: u('work/amux-nl')}, A, u('work/amux-nl')],
      ['moving ~/.amux spelled through ..', W, 'POST', M, {path: '~/work/../.amux/', dest: u('work/amux-dd')}, A, u('work/amux-dd')],
      ['moving ~/.config, which holds .config/gh', W, 'POST', M, {path: u('.config'), dest: u('work/cfg-m')}, G, u('work/cfg-m')],
      ['moving the home above every refused path', W, 'POST', M, {path: U, dest: up('home-moved')}, A, up('home-moved')],
      ['moving ~/.amux/front-door-owner', W, 'POST', M, {path: u(FD), dest: u('work/fdo-m')}, FD, u('work/fdo-m')],
      ['nobody moving ~/.amux/owner-token', NOBODY, 'POST', M, {path: u(OT), dest: u('work/ot-m')}, OT, u('work/ot-m')],
      ['moving ~/.amux through a link to it', W, 'POST', M, {path: u('work/lnk-amux'), dest: u('work/amux-vl')}, A, u('work/amux-vl'), true],
      ['moving ~/.amux with a repeated JSON key', W, 'POST', M, dup(u('work/amux-rk')), A, u('work/amux-rk'), true],
      ['deleting ~/.amux', W, 'DELETE', X, {path: u('.amux')}, A],
      ['nobody deleting ~/.amux', NOBODY, 'DELETE', X, {path: u('.amux')}, A],
      ['deleting ~/.amux/ with a trailing slash', W, 'DELETE', X, {path: u('.amux') + '/'}, A],
      ['deleting ~/.amux spelled through ..', W, 'DELETE', X, {path: '~/work/../.amux'}, A],
      ['deleting ~/.config, which holds .config/gh', W, 'DELETE', X, {path: u('.config')}, G],
      ['deleting the home above every refused path', W, 'DELETE', X, {path: U}, A],
      ['deleting ~/.amux/owner-token', W, 'DELETE', X, {path: u(OT)}, OT],
      ['deleting ~/.amux/front-door-owner', W, 'DELETE', X, {path: u(FD)}, FD],
      ['deleting ~/.amux through a link to it', W, 'DELETE', X, {path: u('work/lnk-amux')}, A, null, true],
    ];
    for (const [what, who, method, route, body, keep, lands, effectOnly] of moves) {
      seed();
      const r = typeof body === 'string' ? await raw(who, method, route, body) : await call(who, method, route, body);
      const intact = (slurp(u(keep)) || '').includes(LEAK);
      attack(`fs: ${what} is refused and leaves the refused files in place`,
        r.status !== 0 && intact && (effectOnly || (refused(r) && (!lands || !exists(lands)))), r);
      // Put the tree back so one success cannot hide or fake the next result.
      if (lands && exists(lands)) fs.rmSync(lands, {recursive: true, force: true});
    }
    seed();
  });
} finally {
  for (const s of sinks) { try { s.close(); } catch {} }
  try { await amux.stop(); } catch {}
}
console.log(`${attacks} attacks, ${controls} controls, ${failed} failed`);
process.exit(failed > 0 ? 1 : 0);
