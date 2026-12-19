#!/usr/bin/env node
// END-TO-END: only the owner applies an environment (POST /api/env/apply), and
// cloud/desktop/remote.py is still the owner through the sign-in door.
//
// A private amux, the real cloud/desktop/door.py and the real remote.py. The
// hop between them is a stand-in for Caddy that follows the Caddyfile
// bootstrap.sh writes: strip the client's copies of the door's headers, ask
// /_door/check, pass on what it returns, drop the sign-in. The Caddyfile itself
// is covered by cloud/desktop/test_caddy_member_header.sh.
//   a. remote.py load, signed in as the owner, applies a worker and its file;
//   b. the same sign-in naming a lane is refused, so is a wrong password;
//   c. straight at the server: no proof, a worker's name, and an admin worker's
//      name are refused, dry runs included;
//   d. a type a web page can send across sites is refused, the owner's included;
//   e. a file outside the declared folder, or in the amux home, is not written.
//
// Run twice: as a server with its own sign-in, and with amux's own sign-in off, as
// a cloud desktop runs, where the door is the only thing that shows the owner.
//
// Usage: AMUX_CHAOS_BINARY=<amux-server> node e2e/chaos/env-apply-through-door.mjs
import fs from 'node:fs';
import http from 'node:http';
import https from 'node:https';
import path from 'node:path';
import {spawn, execFileSync} from 'node:child_process';
import {startAmux, freePort, waitFor} from './harness.mjs';

const repo = path.resolve(path.dirname(new URL(import.meta.url).pathname), '../..');
for (const desktop of [false, true]) {
console.log(desktop ? '# as a cloud desktop' : '# as a server with its own sign-in');
const amux = await startAmux({binary: process.env.AMUX_CHAOS_BINARY, env: {
  ...(desktop ? {AMUX_AUTH_TOKEN: 'none'} : {}),
  RUST_LOG: 'info', AMUX_BOARD_DRIVE_SECS: '0', AMUX_AUTOFIX_SECS: '0', AMUX_MODEL_CATALOG_REFRESH_SECS: '0',
}});
const check = (name, ok, detail) => {
  if (!ok) throw Error(name + ': ' + JSON.stringify(detail));
  console.log('ok -', name);
};

// ---- the door -------------------------------------------------------------
const etc = fs.mkdtempSync(path.join(amux.root, 'door-'));
const PW = 'door-test-password';
const py = code => execFileSync('python3', ['-c', code], {encoding: 'utf8', cwd: path.join(repo, 'cloud/desktop')}).trim();
fs.writeFileSync(path.join(etc, 'users'), 'owner ' + py(`import door; print(door.scrypt_hash(${JSON.stringify(PW)}))`) + '\n');
fs.writeFileSync(path.join(etc, 'secret'), 'door-test-signing\n');
fs.writeFileSync(path.join(etc, 'members'), '');
const doorPort = await freePort();
const door = spawn('python3', [path.join(repo, 'cloud/desktop/door.py'), 'serve'], {stdio: 'ignore', env: {
  PATH: process.env.PATH, HOME: amux.userHome, DOOR_PORT: String(doorPort), DOOR_AMUX_URL: amux.base,
  DOOR_USERS: path.join(etc, 'users'), DOOR_SECRET: path.join(etc, 'secret'), DOOR_MEMBERS: path.join(etc, 'members'),
  DOOR_JOINED: path.join(etc, 'joined'), DOOR_FLEET_ENV: path.join(etc, 'fleet.env'), DOOR_ENTRY: path.join(etc, 'entry'),
  DOOR_UPDATE_STATUS: path.join(etc, 'status.json'), DOOR_TOTP: path.join(etc, 'totp'), DOOR_ACTIVITY: path.join(etc, 'activity.json'),
  DOOR_ALLOWLIST: path.join(etc, 'allowlist.json'),
  // On a desktop update.sh copies this throwaway server's own proof to the door.
  DOOR_OWNER_PROOF: path.join(amux.home, 'front-door-owner'),
}});

// ---- the hop Caddy makes ----------------------------------------------------
const STRIP = ['x-amux-member', 'x-amux-front-door-owner'];
const ask = headers => new Promise((res, rej) => http.get({port: doorPort, host: '127.0.0.1', path: '/_door/check', headers},
  r => { r.resume(); r.on('end', () => res(r)); }).on('error', rej));
const proxy = http.createServer((req, out) => {
  const parts = []; req.on('data', c => parts.push(c)); req.on('end', async () => {
    const h = {...req.headers}; for (const k of STRIP) delete h[k];
    const {'content-length': _n, ...forCheck} = h;
    const ok = await ask({...forCheck, 'x-forwarded-uri': req.url, 'x-forwarded-method': req.method}).catch(e => ({statusCode: 502, headers: {}, e}));
    if (ok.statusCode !== 200) { out.writeHead(ok.statusCode); out.end(); return; }
    const user = ok.headers['x-door-user'];
    if (ok.headers['x-amux-front-door-owner']) h['x-amux-front-door-owner'] = ok.headers['x-amux-front-door-owner'];
    if (h['x-amux-session']) h['x-amux-session'] = `${user}/${h['x-amux-session']}`;
    for (const k of ['x-amux-worker', 'x-amux-worker-token', 'authorization']) delete h[k];
    h.cookie = 'amux_member=' + (ok.headers['x-amux-member'] || '');
    const up = https.request(amux.base + req.url, {method: req.method, headers: h, rejectUnauthorized: false},
      r => { out.writeHead(r.statusCode, r.headers); r.pipe(out); });
    up.on('error', e => { out.writeHead(502); out.end(e.message); });
    up.end(Buffer.concat(parts));
  });
});
const proxyPort = await freePort();
await new Promise(r => proxy.listen(proxyPort, '127.0.0.1', r));
const front = `http://127.0.0.1:${proxyPort}`;
const basic = pw => 'Basic ' + Buffer.from('owner:' + pw).toString('base64');
const viaDoor = async (headers, body) => (await fetch(front + '/api/env/apply?dry_run=1', {method: 'POST',
  headers: {'content-type': 'application/json', ...headers}, body: JSON.stringify(body)})).status;

let passed = false;
try {
  await waitFor('the door', async () => (await ask({})).statusCode === 401);

  // a.
  const work = path.join(amux.root, 'work');
  const spec = path.join(amux.root, 'env.yaml');
  fs.writeFileSync(spec, JSON.stringify({version: 1, workers: [{name: 'seeded', dir: work, provider: 'claude'}],
    files: [{path: path.join(work, 'docs/a.md'), content: 'seeded'}]}));
  const run = await new Promise(res => {
    const p = spawn('python3', [path.join(repo, 'cloud/desktop/remote.py'), 'load', spec], {env: {PATH: process.env.PATH, HOME: amux.userHome,
      AMUX_REMOTE: front, AMUX_REMOTE_USER: 'owner', AMUX_REMOTE_PASS: PW, AMUX_SESSION: 'local-lane', AMUX_REMOTE_NO_START: '1'}});
    let o = ''; p.stdout.on('data', d => o += d); p.stderr.on('data', d => o += d); p.on('close', code => res({code, o}));
  });
  check('a: remote.py load passes through the door as the owner', run.code === 0 && /PASS {2}env apply/.test(run.o), run);
  check('a: its file and worker are there', fs.readFileSync(path.join(work, 'docs/a.md'), 'utf8') === 'seeded'
    && fs.existsSync(path.join(amux.home, 'sessions/seeded.env')), fs.readdirSync(amux.home));

  // b.
  check('b: the same sign-in naming a lane is refused', await viaDoor({authorization: basic(PW), 'x-amux-session': 'local-lane'}, {}) === 403);
  check('b: a wrong password is refused', await viaDoor({authorization: basic('wrong')}, {}) === 401);
  check("b: a client's own copy of the proof header is refused", await viaDoor({'x-amux-front-door-owner': 'forged'}, {}) === 401);

  // c.
  fs.writeFileSync(path.join(amux.home, 'sessions/boss.env'), 'CC_TAGS="admin"\n');
  for (const q of ['', '?dry_run=1']) {
    for (const [who, h] of [['nobody', {}], ['a worker', {'X-Amux-Session': 'seeded'}], ['an admin worker', {'X-Amux-Session': 'boss'}]]) {
      const r = await amux.req('POST', '/api/env/apply' + q, {workers: []}, 10000, h);
      check(`c: ${who}${q ? ', dry run' : ''}, is refused`, r.status === 403, r);
    }
  }

  // d, e.
  const OWNER = desktop ? {} : {Authorization: 'Bearer ' + fs.readFileSync(path.join(amux.home, 'auth_token'), 'utf8').trim()};
  // On a desktop the owner comes through the door, signed in.
  const asOwner = async (body, type = 'application/json') => {
    if (!desktop) return amux.req('POST', '/api/env/apply', body, 10000, {...OWNER, 'Content-Type': type});
    const r = await fetch(front + '/api/env/apply', {method: 'POST', headers: {authorization: basic(PW), 'content-type': type}, body: JSON.stringify(body)});
    return {status: r.status, body: await r.json().catch(() => ({}))};
  };
  const form = await asOwner({workers: []}, 'text/plain');
  check('d: a form type is refused', form.status === 415, form);
  const outside = path.join(amux.root, 'outside.txt'), inHome = path.join(amux.home, 'planted.txt');
  const r = await asOwner({workers: [{name: 'seeded', dir: amux.home}],
    files: [{path: outside, content: 'x'}, {path: inHome, content: 'x'}]});
  check('e: neither file is written, and both are reported', r.status === 200 && !fs.existsSync(outside) && !fs.existsSync(inHome)
    && r.body.report.filter(x => x.kind === 'file' && x.action === 'error').length === 2, r);
  passed = true;
} finally {
  door.kill(); proxy.close();
  await amux.stop();
  if (passed) fs.rmSync(amux.root, {recursive: true, force: true}); else console.error('kept', amux.root);
}
}
console.log('PASS env-apply-through-door');
