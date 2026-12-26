#!/usr/bin/env node
// cdp - lightweight Chrome DevTools Protocol CLI
// Uses raw CDP over WebSocket, no Puppeteer dependency.
// Requires Node 22+ (built-in WebSocket).
//
// Per-tab persistent daemon: page commands go through a daemon that holds
// the CDP session open. Daemons auto-exit after 20min idle.
//
// Chrome's "Allow remote debugging?" modal fires once per NEW connection to the
// real Chrome, and Chrome offers no way to remember it. So every connection to
// the real Chrome goes through relay.mjs, which holds ONE approved connection
// for as long as Chrome runs and multiplexes every daemon and `list` over it:
// one click per Chrome launch instead of one per tab (owner, 2026-09-28).
// CDP_NO_RELAY=1 connects directly. amux saved profiles (AMUX_PROFILE/CDP_PORT)
// never show the modal and never use the relay.

import { readFileSync, writeFileSync, appendFileSync, unlinkSync, existsSync, mkdirSync, openSync, realpathSync } from 'fs';
import { fileURLToPath } from 'url';
import { homedir } from 'os';
import { basename, dirname, resolve } from 'path';
import { spawn, execFileSync, spawnSync } from 'child_process';
import net from 'net';
import { syncSite, siteOf, fingerprint, profilesIndex, coveringProfile, isSessionBound, log as syncLog } from './profile-sync.mjs';

const TIMEOUT = 15000;
const NAVIGATION_TIMEOUT = 30000;
const IDLE_TIMEOUT = 20 * 60 * 1000;
const DAEMON_CONNECT_RETRIES = 20;
const DAEMON_CONNECT_DELAY = 300;
const MIN_TARGET_PREFIX_LEN = 8;
const IS_WINDOWS = process.platform === 'win32';
if (!IS_WINDOWS) process.umask(0o077);
const RUNTIME_BASE = IS_WINDOWS
  ? resolve(homedir(), '.cache', 'cdp')
  : process.env.XDG_RUNTIME_DIR
    ? resolve(process.env.XDG_RUNTIME_DIR, 'cdp')
    : resolve(homedir(), '.cache', 'cdp');
// One cache/socket namespace per explicitly selected browser. `pages.json`
// used to be shared across every CDP_PORT, so `list` on profile C overwrote
// the targets that the next command for profiles A/B resolved against. That
// made the documented AMUX_PROFILE/CDP_PORT path single-browser in practice.
// Default Chrome keeps the historical path; only explicit multi-browser
// callers get a scoped directory.
const RUNTIME_SCOPE = process.env.CDP_PORT
  ? `port-${String(process.env.CDP_PORT).replace(/[^0-9]/g, '')}`
  : process.env.AMUX_PROFILE
    ? `amux-${process.env.AMUX_PROFILE.replace(/[^a-zA-Z0-9_.-]/g, '_')}`
    : '';
const RUNTIME_DIR = RUNTIME_SCOPE ? resolve(RUNTIME_BASE, RUNTIME_SCOPE) : RUNTIME_BASE;
try { mkdirSync(RUNTIME_DIR, { recursive: true, mode: 0o700 }); } catch {}
const PAGES_CACHE = resolve(RUNTIME_DIR, 'pages.json');
// The tabs a worker opened, so it can close them when it is done (GitHub #469:
// "a million chrome windows", nothing closed what workers left behind).
const WORKER = (process.env.AMUX_SESSION || '').replace(/[^a-zA-Z0-9_.@-]/g, '_');
const TABS_FILE = WORKER ? resolve(RUNTIME_DIR, `tabs-${WORKER}.json`) : '';
function workerTabs() {
  try { return JSON.parse(readFileSync(TABS_FILE, 'utf8')); } catch { return []; }
}
function saveWorkerTabs(ids) {
  if (TABS_FILE) writeFileSync(TABS_FILE, JSON.stringify(ids), { mode: 0o600 });
}
// The windows a worker's tabs opened in. A sign-in popup or a target=_blank
// tab is a NEW target the worker never recorded, so close-mine left "Login"
// and "Appian" windows open off-screen, where they looked like the owner's own
// sign-in (AF-1947). close-mine closes every page in these windows too.
const WINDOWS_FILE = WORKER ? resolve(RUNTIME_DIR, `windows-${WORKER}.json`) : '';
function workerWindows() {
  try { return JSON.parse(readFileSync(WINDOWS_FILE, 'utf8')); } catch { return []; }
}
function saveWorkerWindows(ids) {
  if (WINDOWS_FILE) writeFileSync(WINDOWS_FILE, JSON.stringify(ids), { mode: 0o600 });
}

// Which page targets close-mine closes: the tabs the worker opened, every
// page they opened in turn (openerId, followed to any depth), and every page
// in a window the worker's tabs opened. Pure, so it is tested without Chrome.
export function targetsToClose(pages, mine, windows = [], windowOf = {}) {
  const close = new Set(mine.filter(id => pages.some(p => p.targetId === id)));
  const wins = new Set(windows);
  for (const p of pages) if (wins.has(windowOf[p.targetId])) close.add(p.targetId);
  for (let grew = true; grew;) {
    grew = false;
    for (const p of pages) {
      if (!close.has(p.targetId) && p.openerId && close.has(p.openerId)) { close.add(p.targetId); grew = true; }
    }
  }
  return [...close];
}

// What `open` says when the page it loaded is a sign-in form. signed_in comes
// from THIS page, which just asked for a sign-in, never from a saved profile
// merely existing: "verdict=cdp_signin_page_saved_profile signed_in=true" was
// printed over Appian's Username/Password form because an "appiancloud"
// profile had been auto-saved from a signed-out tab (AF-1947). Where the login
// lives, if anywhere, is `amux browser where`'s answer, quoted as evidence.
export function signinReport(url, where) {
  const lines = [`[amux] verdict=cdp_signin_page signed_in=false: ${url} shows a sign-in page in the owner's Chrome.`];
  const out = (where && where.stdout || '').trim();
  if (out) lines.push(...out.split('\n').map(l => `[amux]   ${l}`));
  if (where && where.status === 0) lines.push(`[amux] A store above holds login cookies (names only, unproven). Copy and prove it: amux browser sync '${url}' --reason "<the owner's message>"`);
  else lines.push(`[amux] No profile proves a login here. Check ~/.amux/server.env for a login, then ask the owner to sign in where 'amux browser where' says.`);
  return lines.join('\n') + '\n';
}

// The daemon protocol's version, in its socket name. A tab daemon outlives
// the script it started from (20 min idle, forever on a busy tab), so a
// daemon from before the outbound hold would run writes unchecked. A new
// client never connects to an older daemon; it starts its own.
const DAEMON_PROTO = 'og1';

function sockPath(targetId) {
  return IS_WINDOWS
    ? `\\\\.\\pipe\\cdp-${DAEMON_PROTO}-${targetId}`
    : resolve(RUNTIME_DIR, `cdp-${DAEMON_PROTO}-${targetId}.sock`);
}

// DRIVE AN AMUX SAVED PROFILE (AMUX-3674).
//
// The owner, 2026-08-24: "i have saved profiles in amux browser — use those saved
// profiles to do chrome cdp." They were unreachable from here: this script
// finds its port through `DevToolsActivePort`, which Chrome writes only when
// launched with `--remote-debugging-port=0`. amux launches with an EXPLICIT
// port, so no such file exists in any amux profile dir (checked: zero under
// `~/.amux/playwright-auth`). The port was never on disk to be found.
//
// amux knows it — `GET /api/browser/status` returns `cdp_port` — so ask the
// thing that knows instead of hunting the filesystem for a file that is not
// written. `$(amux url)` rather than $AMUX_URL: a lane started before the
// 8822->8824 cutover carries a stale port in its process env and cannot rotate
// it (AMUX-3046).
//
// Env, not a flag, so every existing verb works unchanged:
//   AMUX_PROFILE=netsuite node cdp.mjs list
//   CDP_PORT=59100        node cdp.mjs shot <target>
function amuxCdpPort() {
  if (process.env.CDP_PORT) return Number(process.env.CDP_PORT);
  if (!process.env.AMUX_PROFILE) return null;
  const want = process.env.AMUX_PROFILE.trim();
  let base = '';
  try {
    base = execFileSync('amux', ['url'], { encoding: 'utf8', timeout: 5000 }).trim();
  } catch {
    base = (process.env.AMUX_URL || 'https://localhost:8824').trim();
  }
  // CDP ONLY WHEN A ROUTE CANNOT DO IT (owner, 2026-10-27: "i prefer using
  // amux browser and only cdp if we cannot accomplish"). amux withholds the
  // port unless you say why `amux browser route` cannot do this job, and the
  // port it then gives is a logged proxy, so the reason and every command you
  // send are on the worker's audit trail (`amux audit <worker>`).
  const reason = (process.env.AMUX_CDP_REASON || '').trim();
  if (reason.length < 12) {
    throw new Error(
      `AMUX_PROFILE=${want}: drive this browser with \`amux browser route\` (state, shot, action) first.\n` +
      `If a route cannot do the job, say why and run again:\n` +
      `  AMUX_CDP_REASON="<why the route cannot do it>" AMUX_PROFILE=${want} node cdp.mjs ...`);
  }
  let body;
  try {
    // -k: the server uses a self-signed cert, as every recipe in this repo does.
    body = execFileSync('curl', ['-sk', '--max-time', '5', '-G', `${base}/api/browser/status`,
                                 '--data-urlencode', `cdp_reason=${reason}`,
                                 '-H', `X-Amux-Session: ${process.env.AMUX_SESSION || ''}`],
                        { encoding: 'utf8' });
  } catch (e) {
    throw new Error(`AMUX_PROFILE=${want}: could not reach amux at ${base} (${e.message})`);
  }
  let st;
  try { st = JSON.parse(body); } catch { throw new Error(`AMUX_PROFILE=${want}: amux returned non-JSON: ${body.slice(0, 200)}`); }
  const browsers = Array.isArray(st.browsers) && st.browsers.length
    ? st.browsers
    : (st.running && st.cdp_port ? [st] : []);
  if (!browsers.length) {
    throw new Error(
      `AMUX_PROFILE=${want}: no amux browser is running. Start one:\n` +
      `  curl -sk -X POST -H 'Content-Type: application/json' -H "X-Amux-Session: $AMUX_SESSION" \\\n` +
      `       -d '{"profile":"${want}","url":"about:blank"}' ${base}/api/browser/start`);
  }
  const selected = browsers.find(b => b.profile === want);
  // NAME THE MISMATCH rather than driving the wrong profile. The server now
  // supports multiple simultaneous saved profiles; the legacy top-level
  // `profile`/`cdp_port` fields describe only one of them and therefore cannot
  // answer this lookup safely.
  if (!selected) {
    const available = browsers.map(b => b.profile || '(unnamed)').join(', ');
    throw new Error(
      `AMUX_PROFILE=${want}: no running browser matches that profile. ` +
      `Running profiles: ${available}. Refusing to drive a different saved login.`);
  }
  if (!selected.cdp_port) {
    throw new Error(`AMUX_PROFILE=${want}: the matching browser reported no cdp_port${st.cdp ? ` (${st.cdp})` : ''}`);
  }
  return Number(selected.cdp_port);
}

const RELAY_PORT = Number(process.env.CDP_RELAY_PORT || 9322);
const RELAY_SCRIPT = resolve(new URL('.', import.meta.url).pathname, 'relay.mjs');

function relayVersion() {
  try {
    const v = JSON.parse(execFileSync('curl', ['-s', '--max-time', '2', `http://127.0.0.1:${RELAY_PORT}/json/version`],
                                      { encoding: 'utf8' }));
    return v.Browser === 'amux-cdp-relay' ? v : null;
  } catch { return null; }
}

// The relay's websocket URL, starting the relay if it is not running. Null
// when it cannot start, and the caller then connects directly (one modal).
function relayWsUrl() {
  let v = relayVersion();
  if (!v) {
    const log = resolve(homedir(), '.cache', 'cdp', 'relay.log');
    let out = 'ignore';
    try { mkdirSync(resolve(homedir(), '.cache', 'cdp'), { recursive: true, mode: 0o700 }); out = openSync(log, 'a'); } catch {}
    const child = spawn(process.execPath, [RELAY_SCRIPT], {
      detached: true, stdio: ['ignore', out, out],
      env: { ...process.env, CDP_PORT: '', AMUX_PROFILE: '' },
    });
    child.unref();
    for (let i = 0; i < 30 && !v; i++) {
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 100);
      v = relayVersion();
    }
    if (!v) process.stderr.write(`cdp: relay did not start (see ${log}); connecting directly\n`);
  }
  return v ? v.webSocketDebuggerUrl : null;
}

function getWsUrl() {
  const port = amuxCdpPort();
  if (!port && process.env.CDP_NO_RELAY !== '1') {
    const viaRelay = relayWsUrl();
    if (viaRelay) return viaRelay;
  }
  return directWsUrl(port);
}

// The real Chrome's own endpoint (or an amux profile's). relay.mjs reads this
// through `cdp.mjs upstream-url`, so discovery lives in one place.
function directWsUrl(port = amuxCdpPort()) {
  if (port) {
    // The browser endpoint needs its PATH, not just the port: Chrome's browser
    // websocket is `/devtools/browser/<uuid>`, which only `/json/version`
    // knows. The DevToolsActivePort path below gets the same two pieces from a
    // file; this gets them over HTTP because amux launches with an explicit
    // port and Chrome writes no file in that case.
    let v;
    try {
      v = JSON.parse(execFileSync('curl', ['-s', '--max-time', '5',
                                           `http://127.0.0.1:${port}/json/version`],
                                  { encoding: 'utf8' }));
    } catch (e) {
      throw new Error(`amux browser CDP on port ${port} did not answer /json/version (${e.message})`);
    }
    if (!v.webSocketDebuggerUrl) throw new Error(`CDP on ${port} returned no webSocketDebuggerUrl`);
    return v.webSocketDebuggerUrl;
  }
  const home = homedir();
  // macOS: ~/Library/Application Support/<name>/DevToolsActivePort
  const macBrowsers = [
    'Google/Chrome', 'Google/Chrome Beta', 'Google/Chrome for Testing',
    'Chromium', 'BraveSoftware/Brave-Browser', 'Microsoft Edge',
  ];
  // Linux: ~/.config/<name>/DevToolsActivePort
  const linuxBrowsers = [
    'google-chrome', 'google-chrome-beta', 'chromium',
    'vivaldi', 'vivaldi-snapshot',
    'BraveSoftware/Brave-Browser', 'microsoft-edge',
  ];
  const candidates = [
    process.env.CDP_PORT_FILE,
    ...macBrowsers.flatMap(b => [
      resolve(home, 'Library/Application Support', b, 'DevToolsActivePort'),
      resolve(home, 'Library/Application Support', b, 'Default/DevToolsActivePort'),
    ]),
    ...linuxBrowsers.flatMap(b => [
      resolve(home, '.config', b, 'DevToolsActivePort'),
      resolve(home, '.config', b, 'Default/DevToolsActivePort'),
    ]),
    // Windows: ~/AppData/Local/<name>/User Data/DevToolsActivePort
    ...['Google/Chrome', 'BraveSoftware/Brave-Browser', 'Microsoft/Edge'].flatMap(b => [
      resolve(home, 'AppData/Local', b, 'User Data/DevToolsActivePort'),
      resolve(home, 'AppData/Local', b, 'User Data/Default/DevToolsActivePort'),
    ]),
  ].filter(Boolean);
  const portFile = candidates.find(p => existsSync(p));
  if (!portFile) throw new Error('No DevToolsActivePort found. Enable remote debugging at chrome://inspect/#remote-debugging');
  const lines = readFileSync(portFile, 'utf8').trim().split('\n');
  if (lines.length < 2 || !lines[0] || !lines[1]) throw new Error(`Invalid DevToolsActivePort file: ${portFile}`);
  return `ws://127.0.0.1:${lines[0]}${lines[1]}`;
}

const sleep = (ms) => new Promise(r => setTimeout(r, ms));


function resolvePrefix(prefix, candidates, noun = 'target', missingHint = '') {
  const upper = prefix.toUpperCase();
  const matches = candidates.filter(candidate => candidate.toUpperCase().startsWith(upper));
  if (matches.length === 0) {
    const hint = missingHint ? ` ${missingHint}` : '';
    throw new Error(`No ${noun} matching prefix "${prefix}".${hint}`);
  }
  if (matches.length > 1) {
    throw new Error(`Ambiguous prefix "${prefix}" — matches ${matches.length} ${noun}s. Use more characters.`);
  }
  return matches[0];
}

function getDisplayPrefixLength(targetIds) {
  if (targetIds.length === 0) return MIN_TARGET_PREFIX_LEN;
  const maxLen = Math.max(...targetIds.map(id => id.length));
  for (let len = MIN_TARGET_PREFIX_LEN; len <= maxLen; len++) {
    const prefixes = new Set(targetIds.map(id => id.slice(0, len).toUpperCase()));
    if (prefixes.size === targetIds.length) return len;
  }
  return maxLen;
}

// ---------------------------------------------------------------------------
// CDP WebSocket client
// ---------------------------------------------------------------------------

class CDP {
  #ws; #id = 0; #pending = new Map(); #eventHandlers = new Map(); #closeHandlers = [];

  async connect(wsUrl) {
    return new Promise((res, rej) => {
      this.#ws = new WebSocket(wsUrl);
      this.#ws.onopen = () => res();
      this.#ws.onerror = (e) => rej(new Error('WebSocket error: ' + (e.message || e.type)));
      this.#ws.onclose = () => this.#closeHandlers.forEach(h => h());
      this.#ws.onmessage = (ev) => {
        const msg = JSON.parse(ev.data);
        if (msg.id && this.#pending.has(msg.id)) {
          const { resolve, reject } = this.#pending.get(msg.id);
          this.#pending.delete(msg.id);
          if (msg.error) reject(new Error(msg.error.message));
          else resolve(msg.result);
        } else if (msg.method && this.#eventHandlers.has(msg.method)) {
          for (const handler of [...this.#eventHandlers.get(msg.method)]) {
            handler(msg.params || {}, msg);
          }
        }
      };
    });
  }

  send(method, params = {}, sessionId) {
    const id = ++this.#id;
    return new Promise((resolve, reject) => {
      this.#pending.set(id, { resolve, reject });
      const msg = { id, method, params };
      if (sessionId) msg.sessionId = sessionId;
      this.#ws.send(JSON.stringify(msg));
      setTimeout(() => {
        if (this.#pending.has(id)) {
          this.#pending.delete(id);
          reject(new Error(`Timeout: ${method}`));
        }
      }, TIMEOUT);
    });
  }

  onEvent(method, handler) {
    if (!this.#eventHandlers.has(method)) this.#eventHandlers.set(method, new Set());
    const handlers = this.#eventHandlers.get(method);
    handlers.add(handler);
    return () => {
      handlers.delete(handler);
      if (handlers.size === 0) this.#eventHandlers.delete(method);
    };
  }

  waitForEvent(method, timeout = TIMEOUT) {
    let settled = false;
    let off;
    let timer;
    const promise = new Promise((resolve, reject) => {
      off = this.onEvent(method, (params) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        off();
        resolve(params);
      });
      timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        off();
        reject(new Error(`Timeout waiting for event: ${method}`));
      }, timeout);
    });
    return {
      promise,
      cancel() {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        off?.();
      },
    };
  }

  onClose(handler) { this.#closeHandlers.push(handler); }
  close() { this.#ws.close(); }
}

// ---------------------------------------------------------------------------
// Command implementations — return strings, take (cdp, sessionId)
// ---------------------------------------------------------------------------

async function getPages(cdp) {
  const { targetInfos } = await cdp.send('Target.getTargets');
  return targetInfos.filter(t => t.type === 'page' && !t.url.startsWith('chrome://'));
}

// WHICH CHROME PROFILE THIS IS (amux-consulting-ops, 2026-12-23). Chrome shares
// ONE profile over its debugging connection, and a Chrome restart can come back
// sharing another: the amux.io sign-ins were there at 11:30 and gone at 12:24,
// and `list` said nothing. chrome://version is the only page that names the
// profile, so it is read once per Chrome launch, in a minimized window that is
// closed at once, and remembered. Never fails the command it runs beside.
const PROFILE_CACHE = resolve(RUNTIME_DIR, 'chrome-profile.json');
async function chromeProfileNote(cdp) {
  if (process.env.CDP_PORT || process.env.AMUX_PROFILE) return; // an amux profile: the caller named it
  let targetId = '';
  try {
    const { defaultBrowserContextId } = await cdp.send('Target.getBrowserContexts');
    const key = `${directWsUrl(null)} ${defaultBrowserContextId || ''}`;
    let was = null;
    try { was = JSON.parse(readFileSync(PROFILE_CACHE, 'utf8')); } catch {}
    let now = was;
    if (was?.key !== key) {
      ({ targetId } = await cdp.send('Target.createTarget', { url: 'chrome://version', newWindow: true, background: true }));
      try {
        const { windowId } = await cdp.send('Browser.getWindowForTarget', { targetId });
        await cdp.send('Browser.setWindowBounds', { windowId, bounds: { windowState: 'minimized' } });
      } catch {}
      const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
      let path = '';
      for (let i = 0; i < 20 && !path; i++) {
        const r = await cdp.send('Runtime.evaluate', { expression: `document.querySelector('#profile_path')?.textContent || ''`, returnByValue: true }, sessionId);
        path = String(r.result?.value || '').trim();
        if (!path) await sleep(150);
      }
      if (!path) throw new Error('chrome://version named no profile');
      let info = {};
      try { info = JSON.parse(readFileSync(resolve(dirname(path), 'Local State'), 'utf8')).profile?.info_cache?.[basename(path)] || {}; } catch {}
      now = { key, dir: basename(path), name: info.name || '', account: info.user_name || '', since: new Date().toISOString() };
      writeFileSync(PROFILE_CACHE, JSON.stringify(now), { mode: 0o600 });
    }
    const say = p => `"${p.name || p.dir}" (${p.dir}${p.account ? `, signed in as ${p.account}` : ''})`;
    process.stderr.write(`[amux] Chrome profile: ${say(now)}. Chrome shares only this one here; tabs and sign-ins of its other profiles are out of reach.\n`);
    if (was && was.dir !== now.dir) {
      process.stderr.write(`[amux] verdict=cdp_chrome_profile_changed: it was ${say(was)} until Chrome restarted. Sign-ins you used there are not here.\n`);
    }
  } catch (e) {
    process.stderr.write(`[amux] verdict=cdp_chrome_profile_unknown: ${e.message}\n`);
  } finally {
    if (targetId) await cdp.send('Target.closeTarget', { targetId }).catch(() => {});
  }
}

function formatPageList(pages) {
  const prefixLen = getDisplayPrefixLength(pages.map(p => p.targetId));
  return pages.map(p => {
    const id = p.targetId.slice(0, prefixLen).padEnd(prefixLen);
    const title = p.title.substring(0, 54).padEnd(54);
    return `${id}  ${title}  ${p.url}`;
  }).join('\n');
}

function shouldShowAxNode(node, compact = false) {
  const role = node.role?.value || '';
  const name = node.name?.value ?? '';
  const value = node.value?.value;
  if (compact && role === 'InlineTextBox') return false;
  return role !== 'none' && role !== 'generic' && !(name === '' && (value === '' || value == null));
}

function formatAxNode(node, depth) {
  const role = node.role?.value || '';
  const name = node.name?.value ?? '';
  const value = node.value?.value;
  const indent = '  '.repeat(Math.min(depth, 10));
  let line = `${indent}[${role}]`;
  if (name !== '') line += ` ${name}`;
  if (!(value === '' || value == null)) line += ` = ${JSON.stringify(value)}`;
  return line;
}

function orderedAxChildren(node, nodesById, childrenByParent) {
  const children = [];
  const seen = new Set();
  for (const childId of node.childIds || []) {
    const child = nodesById.get(childId);
    if (child && !seen.has(child.nodeId)) {
      seen.add(child.nodeId);
      children.push(child);
    }
  }
  for (const child of childrenByParent.get(node.nodeId) || []) {
    if (!seen.has(child.nodeId)) {
      seen.add(child.nodeId);
      children.push(child);
    }
  }
  return children;
}

async function snapshotStr(cdp, sid, compact = false) {
  const { nodes } = await cdp.send('Accessibility.getFullAXTree', {}, sid);
  const nodesById = new Map(nodes.map(node => [node.nodeId, node]));
  const childrenByParent = new Map();
  for (const node of nodes) {
    if (!node.parentId) continue;
    if (!childrenByParent.has(node.parentId)) childrenByParent.set(node.parentId, []);
    childrenByParent.get(node.parentId).push(node);
  }

  const lines = [];
  const visited = new Set();
  function visit(node, depth) {
    if (!node || visited.has(node.nodeId)) return;
    visited.add(node.nodeId);
    if (shouldShowAxNode(node, compact)) lines.push(formatAxNode(node, depth));
    for (const child of orderedAxChildren(node, nodesById, childrenByParent)) {
      visit(child, depth + 1);
    }
  }

  const roots = nodes.filter(node => !node.parentId || !nodesById.has(node.parentId));
  for (const root of roots) visit(root, 0);
  for (const node of nodes) visit(node, 0);

  return lines.join('\n');
}

async function evalStr(cdp, sid, expression) {
  await cdp.send('Runtime.enable', {}, sid);
  const result = await cdp.send('Runtime.evaluate', {
    expression, returnByValue: true, awaitPromise: true,
  }, sid);
  if (result.exceptionDetails) {
    throw new Error(result.exceptionDetails.text || result.exceptionDetails.exception?.description);
  }
  const val = result.result.value;
  return typeof val === 'object' ? JSON.stringify(val, null, 2) : String(val ?? '');
}

async function shotStr(cdp, sid, filePath, targetId) {
  // Get device scale factor so we can report coordinate mapping
  let dpr = 1;
  try {
    const metrics = await cdp.send('Page.getLayoutMetrics', {}, sid);
    dpr = metrics.visualViewport?.clientWidth
      ? metrics.cssVisualViewport?.clientWidth
        ? Math.round((metrics.visualViewport.clientWidth / metrics.cssVisualViewport.clientWidth) * 100) / 100
        : 1
      : 1;
    // Simpler: deviceScaleFactor is on the root Page metrics
    const { deviceScaleFactor } = await cdp.send('Emulation.getDeviceMetricsOverride', {}, sid).catch(() => ({}));
    if (deviceScaleFactor) dpr = deviceScaleFactor;
  } catch {}
  // Fallback: try to get DPR from JS
  if (dpr === 1) {
    try {
      const raw = await evalStr(cdp, sid, 'window.devicePixelRatio');
      const parsed = parseFloat(raw);
      if (parsed > 0) dpr = parsed;
    } catch {}
  }

  const { data } = await cdp.send('Page.captureScreenshot', { format: 'png' }, sid);
  const out = filePath || resolve(RUNTIME_DIR, `screenshot-${(targetId || 'unknown').slice(0, 8)}.png`);
  writeFileSync(out, Buffer.from(data, 'base64'));

  const lines = [out];
  lines.push(`Screenshot saved. Device pixel ratio (DPR): ${dpr}`);
  lines.push(`Coordinate mapping:`);
  lines.push(`  Screenshot pixels → CSS pixels (for CDP Input events): divide by ${dpr}`);
  lines.push(`  e.g. screenshot point (${Math.round(100 * dpr)}, ${Math.round(200 * dpr)}) → CSS (100, 200) → use clickxy <target> 100 200`);
  if (dpr !== 1) {
    lines.push(`  On this ${dpr}x display: CSS px = screenshot px / ${dpr} ≈ screenshot px × ${Math.round(100/dpr)/100}`);
  }
  return lines.join('\n');
}

async function htmlStr(cdp, sid, selector) {
  const expr = selector
    ? `document.querySelector(${JSON.stringify(selector)})?.outerHTML || 'Element not found'`
    : `document.documentElement.outerHTML`;
  return evalStr(cdp, sid, expr);
}

async function waitForDocumentReady(cdp, sid, timeoutMs = NAVIGATION_TIMEOUT) {
  const deadline = Date.now() + timeoutMs;
  let lastState = '';
  let lastError;
  while (Date.now() < deadline) {
    try {
      const state = await evalStr(cdp, sid, 'document.readyState');
      lastState = state;
      if (state === 'complete') return;
    } catch (e) {
      lastError = e;
    }
    await sleep(200);
  }

  if (lastState) {
    throw new Error(`Timed out waiting for navigation to finish (last readyState: ${lastState})`);
  }
  if (lastError) {
    throw new Error(`Timed out waiting for navigation to finish (${lastError.message})`);
  }
  throw new Error('Timed out waiting for navigation to finish');
}

async function navStr(cdp, sid, url) {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:')
      throw new Error(`Only http/https URLs allowed, got: ${url}`);
  } catch (e) {
    if (e.message.startsWith('Only')) throw e;
    throw new Error(`Invalid URL: ${url}`);
  }
  await cdp.send('Page.enable', {}, sid);
  const loadEvent = cdp.waitForEvent('Page.loadEventFired', NAVIGATION_TIMEOUT);
  let result;
  try {
    result = await cdp.send('Page.navigate', { url }, sid);
    if (result.errorText) throw new Error(result.errorText);
  } catch (e) {
    // Left waiting, its own timeout rejects with nobody listening 15 s later
    // and takes the tab's daemon down with it.
    loadEvent.cancel();
    throw e;
  }
  if (result.loaderId) {
    await loadEvent.promise;
  } else {
    loadEvent.cancel();
  }
  await waitForDocumentReady(cdp, sid, 5000);
  return `Navigated to ${url}`;
}

async function netStr(cdp, sid) {
  const raw = await evalStr(cdp, sid, `JSON.stringify(performance.getEntriesByType('resource').map(e => ({
    name: e.name.substring(0, 120), type: e.initiatorType,
    duration: Math.round(e.duration), size: e.transferSize
  })))`);
  return JSON.parse(raw).map(e =>
    `${String(e.duration).padStart(5)}ms  ${String(e.size || '?').padStart(8)}B  ${e.type.padEnd(8)}  ${e.name}`
  ).join('\n');
}

// Click element by CSS selector. A script click does not move focus, so a
// click on a text field (or the wrapper around a rich editor, as Slack's
// composer is) left focus where it was and the next `type` went nowhere.
// Focus the field the click was aimed at, and say which one.
export async function clickStr(cdp, sid, selector) {
  if (!selector) throw new Error('CSS selector required');
  const expr = `
    (function() {
      const el = document.querySelector(${JSON.stringify(selector)});
      if (!el) return { ok: false, error: 'Element not found: ' + ${JSON.stringify(selector)} };
      el.scrollIntoView({ block: 'center' });
      el.click();
      const editable = e => e && (e.isContentEditable || /^(INPUT|TEXTAREA)$/.test(e.tagName));
      let focused = null;
      if (!editable(document.activeElement)) {
        const field = editable(el) ? el : el.querySelector('[contenteditable="true"], textarea, input:not([type=hidden])');
        if (field) { field.focus(); if (document.activeElement === field) focused = field.tagName; }
      }
      return { ok: true, tag: el.tagName, text: el.textContent.trim().substring(0, 80), focused };
    })()
  `;
  const result = await evalStr(cdp, sid, expr);
  const r = JSON.parse(result);
  if (!r.ok) throw new Error(r.error);
  return `Clicked <${r.tag}> "${r.text}"` + (r.focused ? `; focused the <${r.focused}> field` : '');
}

// Click at CSS pixel coordinates using Input.dispatchMouseEvent
async function clickXyStr(cdp, sid, x, y) {
  const cx = parseFloat(x);
  const cy = parseFloat(y);
  if (isNaN(cx) || isNaN(cy)) throw new Error('x and y must be numbers (CSS pixels)');
  const base = { x: cx, y: cy, button: 'left', clickCount: 1, modifiers: 0 };
  await cdp.send('Input.dispatchMouseEvent', { ...base, type: 'mouseMoved' }, sid);
  await cdp.send('Input.dispatchMouseEvent', { ...base, type: 'mousePressed' }, sid);
  await sleep(50);
  await cdp.send('Input.dispatchMouseEvent', { ...base, type: 'mouseReleased' }, sid);
  return `Clicked at CSS (${cx}, ${cy})`;
}

// What has focus and how much it holds: the field `type` writes into.
const FOCUS_PROBE = `(() => {
  const a = document.activeElement;
  if (!a || a === document.body || a === document.documentElement) return { editable: false, tag: a ? a.tagName : null };
  if (a.tagName === 'IFRAME') return { frame: true, tag: 'IFRAME' };
  const field = /^(INPUT|TEXTAREA)$/.test(a.tagName);
  const v = field ? a.value : a.innerText;
  // A hash of the WHOLE value, so a same-length replacement anywhere reads as a change.
  let h = 5381;
  const t = v || '';
  for (let i = 0; i < t.length; i++) h = ((h * 33) ^ t.charCodeAt(i)) >>> 0;
  return { editable: field || a.isContentEditable, tag: a.tagName, len: t.length, hash: h };
})()`;

// Type text using Input.insertText (works in cross-origin iframes, unlike eval).
// insertText answers {} whether or not anything took the text, so `type`
// reported "Typed N characters" into a page whose focus was on <body>: on
// 12-14 a worker typed an owner-approved Slack message six times into a
// composer that read back empty (mxp-tailspin, OUT-25). It now refuses
// when nothing editable has focus, and fails when the focused field did not
// grow. Focus inside an iframe cannot be read from here and says so.
export async function typeStr(cdp, sid, text) {
  if (text == null || text === '') throw new Error('text required');
  const before = JSON.parse(await evalStr(cdp, sid, FOCUS_PROBE));
  if (!before.frame && !before.editable) {
    throw new Error(`nothing editable has focus (focus is on ${before.tag || 'nothing'}), so the text would go nowhere. `
      + 'Focus the field first: click <selector> on the field, or clickxy on it (verdict=cdp_type_no_focus)');
  }
  await cdp.send('Input.insertText', { text }, sid);
  if (before.frame) return `Typed ${text.length} characters into a frame (not verified: focus is inside an iframe)`;
  const after = JSON.parse(await evalStr(cdp, sid, FOCUS_PROBE));
  // Changed, not grown: typing over a selection can leave the length equal or shorter.
  if (!after.editable || (after.len === before.len && after.hash === before.hash)) {
    throw new Error(`typed ${text.length} characters but the focused <${before.tag}> did not take them `
      + `(length ${before.len} -> ${after.editable ? after.len : 'focus lost'}) (verdict=cdp_type_not_landed)`);
  }
  return `Typed ${text.length} characters into <${after.tag}> (length ${before.len} -> ${after.len})`;
}

// Load-more: repeatedly click a button/selector until it disappears
async function loadAllStr(cdp, sid, selector, intervalMs = 1500) {
  if (!selector) throw new Error('CSS selector required');
  let clicks = 0;
  const deadline = Date.now() + 5 * 60 * 1000; // 5-minute hard cap
  while (Date.now() < deadline) {
    const exists = await evalStr(cdp, sid,
      `!!document.querySelector(${JSON.stringify(selector)})`
    );
    if (exists !== 'true') break;
    const clickExpr = `
      (function() {
        const el = document.querySelector(${JSON.stringify(selector)});
        if (!el) return false;
        el.scrollIntoView({ block: 'center' });
        el.click();
        return true;
      })()
    `;
    const clicked = await evalStr(cdp, sid, clickExpr);
    if (clicked !== 'true') break;
    clicks++;
    await sleep(intervalMs);
  }
  return `Clicked "${selector}" ${clicks} time(s) until it disappeared`;
}

// Send a raw CDP command and return the result as JSON
// ---------------------------------------------------------------------------
// The outbound hold (owner, 12-11 via mxp-tailspin: "make sure responses go
// thru the amux outbound approval flow"). A worker posted to Slack as the owner
// through `cdp eval` (a fetch to chat.postMessage with the page's token) and
// nothing held it: the hold covered only the amux browser. Every command that
// can put words on a page now asks amux first, as the calling worker, with the
// page's URL: POST /api/outbound/check, the same gate the amux browser uses.
// On a site that messages people (app.slack.com, x.com, linkedin.com, ...) it
// passes only inside the window the owner's approval of an OUT-n opened for
// this worker. If amux cannot answer, the write is refused: the hold fails
// closed.
// ---------------------------------------------------------------------------

/// What the gate needs to judge a command, or null for one that cannot write.
export function outboundAction(cmd, args) {
  if (cmd === 'type') return { action: 'type', script: '' };
  if (cmd === 'eval') return { action: 'eval', script: String(args[0] || '') };
  // A click or an Enter may submit a website form (api/outbound_form.rs).
  if (cmd === 'click' || cmd === 'loadall') return { action: 'click', selector: String(args[0] || '') };
  if (cmd === 'nav' || cmd === 'navigate') return { action: 'navigate', to: String(args[0] || '') };
  if (cmd === 'clickxy') return { action: 'click', x: parseFloat(args[0]), y: parseFloat(args[1]) };
  if (cmd !== 'evalraw') return null;
  const method = String(args[0] || '');
  const params = String(args[1] || '');
  // First: an Enter that also carries text ("\r") is a submit, not typing.
  if (method === 'Input.dispatchKeyEvent' && /"Enter"|"\\r"|"windowsVirtualKeyCode"\s*:\s*13\b/.test(params)) return { action: 'key', key: 'Enter' };
  if (method === 'Page.navigate') { try { return { action: 'navigate', to: String(JSON.parse(params).url || '') }; } catch { return null; } }
  if (method === 'Input.insertText' || method.startsWith('DOM.set') || method === 'DOM.removeNode'
      || (method === 'Input.dispatchKeyEvent' && /"text"\s*:/.test(params))) {
    return { action: 'type', script: '' };
  }
  if (method === 'Input.dispatchMouseEvent' && /"mousePressed"/.test(params)) {
    try { const p = JSON.parse(params); return { action: 'click', x: p.x, y: p.y }; } catch { return null; }
  }
  if (method.startsWith('Runtime.') || method.startsWith('Network.') || method.startsWith('Fetch.')
      || method.startsWith('Page.addScript')) {
    return { action: 'eval', script: params || method };
  }
  return null;
}

function amuxBase() {
  try { return execFileSync('amux', ['url'], { encoding: 'utf8', timeout: 5000 }).trim(); }
  catch { return (process.env.AMUX_URL || 'https://localhost:8824').trim(); }
}

/// Null when amux lets `worker` run this command on `url`; else the refusal.
/// `probe` runs the server's form check in the page and returns its answer.
async function outboundRefusal(worker, url, gate, probe) {
  const first = outboundCheck(worker, url, gate);
  if (first.refused || !first.probe) return first.refused;
  let form;
  try { form = JSON.parse(await probe(first.probe)); } catch (e) { form = { form: false, error: String(e.message || e) }; }
  return outboundCheck(worker, url, { ...gate, form }).refused;
}

/// One POST /api/outbound/check: {refused, probe}.
function outboundCheck(worker, url, gate) {
  let status = '', body = '';
  try {
    const out = execFileSync('curl', ['-sk', '--max-time', '10', '-w', '\n%{http_code}', '-X', 'POST',
      '-H', 'Content-Type: application/json', '-H', `X-Amux-Session: ${worker}`,
      '--data-binary', '@-', `${amuxBase()}/api/outbound/check`],
      { encoding: 'utf8', timeout: 15000, input: JSON.stringify({ url, ...gate, via: 'cdp' }) });
    const nl = out.lastIndexOf('\n');
    body = out.slice(0, nl); status = out.slice(nl + 1).trim();
  } catch (e) {
    status = '000'; body = String(e.message || e);
  }
  if (status === '200') {
    try { return { refused: null, probe: JSON.parse(body).probe || null }; } catch { return { refused: null, probe: null }; }
  }
  // A click is checked only for the forms it may submit, so with no amux to ask
  // it goes through; typing and script stay refused.
  if (status !== '403' && status !== '409' && ['click', 'key', 'navigate'].includes(gate.action)) {
    process.stderr.write(`[amux] verdict=cdp_form_unchecked worker=${worker} http=${status}\n`);
    return { refused: null, probe: null };
  }
  let msg = `amux could not check the outbound hold (HTTP ${status}), so this write is refused`;
  try {
    const v = JSON.parse(body);
    if (v.code) msg = `${v.code}: ${v.error || ''}${v.next ? `\nNext: ${v.next}` : ''}`;
  } catch {}
  process.stderr.write(`[amux] verdict=cdp_outbound_refused worker=${worker} http=${status}\n`);
  return { refused: msg, probe: null };
}

async function evalRawStr(cdp, sid, method, paramsJson) {
  if (!method) throw new Error('CDP method required (e.g. "DOM.getDocument")');
  let params = {};
  if (paramsJson) {
    try { params = JSON.parse(paramsJson); }
    catch { throw new Error(`Invalid JSON params: ${paramsJson}`); }
  }
  const result = await cdp.send(method, params, sid);
  return JSON.stringify(result, null, 2);
}

// ---------------------------------------------------------------------------
// Per-tab daemon
// ---------------------------------------------------------------------------

// FOCUS EMULATION (2026-12-23). A worker's tab sits in a minimized window of
// the owner's Chrome (see `open`), and Chrome throttles a page that is not
// focused: a Google sign-in hung, a page rendered blank and buttons did
// nothing until `Emulation.setFocusEmulationEnabled {enabled:true}` was sent
// by hand. The daemon of a tab a worker opened sends it right after it attaches
// (see keepAwake), so every command there runs as if the page had focus. CDP_FOCUS_EMULATION=0
// turns it off. Each attach writes its verdict (cdp_focus_emulation_on, _off
// or _failed) to ~/.amux/logs/cdp-helper.log.
export async function emulateFocus(cdp, sid, env = process.env) {
  if (env.CDP_FOCUS_EMULATION === '0') return { verdict: 'cdp_focus_emulation_off' };
  try {
    await cdp.send('Emulation.setFocusEmulationEnabled', { enabled: true }, sid);
    return { verdict: 'cdp_focus_emulation_on' };
  } catch (e) {
    return { verdict: 'cdp_focus_emulation_failed', error: String(e && e.message || e) };
  }
}

function helperLog(obj) {
  const dir = resolve(homedir(), '.amux', 'logs');
  try { mkdirSync(dir, { recursive: true, mode: 0o700 }); } catch {}
  try { appendFileSync(resolve(dir, 'cdp-helper.log'), JSON.stringify({ at: new Date().toISOString(), ...obj }) + '\n'); } catch {}
}

async function runDaemon(targetId) {
  const sp = sockPath(targetId);

  const cdp = new CDP();
  try {
    await cdp.connect(getWsUrl());
  } catch (e) {
    process.stderr.write(`Daemon: cannot connect to Chrome: ${e.message}\n`);
    process.exit(1);
  }

  let sessionId;
  try {
    const res = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
    sessionId = res.sessionId;
  } catch (e) {
    process.stderr.write(`Daemon: attach failed: ${e.message}\n`);
    cdp.close();
    process.exit(1);
  }

  // Focus for the tabs a worker opened or navigates, never for a tab the owner
  // has open: told it has focus, a chat there would mark his messages read.
  let awake = false;
  async function keepAwake() {
    if (awake) return;
    awake = true;
    helperLog({ ...(await emulateFocus(cdp, sessionId)), target: targetId, session: process.env.AMUX_SESSION || '' });
  }
  if (workerTabs().includes(targetId)) await keepAwake();

  // SAVE LOGINS TO AN AMUX PROFILE (owner, 2026-09-28). When a worker drives
  // a site in the real Chrome, carry that site's logins into an amux saved
  // profile so the next worker reaches it natively: once if no profile covers
  // the site yet, and again whenever its login cookies change during this
  // session (The owner signed in, or handed over credentials). Runs after the
  // command has answered, and once more at shutdown. Off for amux profiles
  // themselves (they are already the native path) and with CDP_PROFILE_SYNC=0.
  const AUTO_SYNC = process.env.CDP_PROFILE_SYNC !== '0' && !process.env.CDP_PORT && !process.env.AMUX_PROFILE;
  const baselines = new Map();
  const lastSync = new Map();
  const boundNoted = new Set(), revokedNoted = new Set();
  let profCache = null, profCacheAt = 0, syncNote = '';
  const rotatingNoted = new Set();
  let syncChain = Promise.resolve();
  async function autoSync(tag) {
    if (!AUTO_SYNC) return;
    try {
      // The URL from the browser, not the page: Runtime.evaluate hangs on a
      // busy or dialog-blocked tab (2026-09-28, the amux dashboard tab timed
      // out twice and held its daemon's shutdown for 15s).
      const { targetInfo } = await cdp.send('Target.getTargetInfo', { targetId });
      let url;
      try { url = new URL(targetInfo.url); } catch { return; }
      if (!/^https?:$/.test(url.protocol)) return;
      const site = siteOf(url.hostname);
      if (!site) return;
      if (isSessionBound(site)) {
        if (!boundNoted.has(site)) {
          boundNoted.add(site);
          syncLog({ site, skipped: 'session_bound', verdict: 'cdp_sync_session_bound_skipped', tag, target: targetId });
        }
        return;
      }
      const { cookies } = await cdp.send('Storage.getCookies', {});
      const fp = fingerprint(cookies, site);
      if (!fp) {
        // A site we copied a login from has lost its login cookies: the site
        // signed this browser out. Say so, so a sync that kills the session it
        // copies announces itself instead of reading as a random logout.
        if (lastSync.has(site) && !revokedNoted.has(site)) {
          revokedNoted.add(site);
          syncLog({ site, verdict: 'session_revoked_after_sync', synced_at: new Date(lastSync.get(site)).toISOString(), tag, target: targetId });
          process.stderr.write(`[amux] WARN ${site} signed this browser out after its login was saved to an amux profile (verdict=session_revoked_after_sync)\n`);
        }
        return; // nothing login-shaped on this site
      }
      if (!baselines.has(site)) baselines.set(site, fp);
      if (Date.now() - (lastSync.get(site) || 0) < 60_000) return;
      if (!profCache || Date.now() - profCacheAt > 300_000) { profCache = profilesIndex(); profCacheAt = Date.now(); }
      const covered = coveringProfile(site, profCache);
      const changed = baselines.get(site) !== fp;
      if (covered && !changed) return;
      const reason = covered ? 'login changed during this CDP session' : 'no amux profile covered this site';
      const out = await syncSite(CDP, cdp, sessionId, { reason, list: profCache });
      lastSync.set(site, Date.now());
      baselines.set(site, fp);
      profCache = null;
      if (out.profile) {
        syncNote = `[amux] saved ${site} logins to amux profile '${out.profile}' (${out.cookies_landed}/${out.cookies_sent} cookies` +
          `${out.local_storage_set ? `, ${out.local_storage_set} localStorage keys` : ''}, ${reason}). ` +
          `Next time: AMUX_PROFILE=${out.profile}`;
      }
      if (out.verdict === 'cdp_sync_identity_mismatch_skipped') {
        syncNote = `[amux] ${out.sign_in_instead}`;
        process.stderr.write(`[amux] WARN ${site}: amux profile '${out.profile}' is signed in as another account; not overwritten (verdict=cdp_sync_identity_mismatch_skipped)\n`);
      } else if (out.sign_in_instead && !rotatingNoted.has(site)) {
        // Said once per site per daemon: the copy is refused every time, the advice need not repeat.
        rotatingNoted.add(site);
        syncNote = (syncNote ? syncNote + '\n' : '') + `[amux] ${out.sign_in_instead}`;
        process.stderr.write(`[amux] WARN ${site}: rotating session token not copied into an amux profile (verdict=cdp_sync_rotating_session_not_copied)\n`);
      }
    } catch (e) {
      syncLog({ error: e.message, tag, target: targetId });
    }
  }

  // Shutdown helpers
  let alive = true;
  function shutdown() {
    if (!alive) return;
    alive = false;
    server.close();
    if (!IS_WINDOWS) try { unlinkSync(sp); } catch {}
    const done = () => { cdp.close(); process.exit(0); };
    if (!AUTO_SYNC) return done();
    Promise.race([syncChain.then(() => autoSync('shutdown')), sleep(60_000)]).finally(done);
  }

  // Exit if target goes away or Chrome disconnects
  cdp.onEvent('Target.targetDestroyed', (params) => {
    if (params.targetId === targetId) shutdown();
  });
  cdp.onEvent('Target.detachedFromTarget', (params) => {
    if (params.sessionId === sessionId) shutdown();
  });
  cdp.onClose(() => shutdown());
  process.on('SIGTERM', shutdown);
  process.on('SIGINT', shutdown);

  // Idle timer
  let idleTimer = setTimeout(shutdown, IDLE_TIMEOUT);
  function resetIdle() {
    clearTimeout(idleTimer);
    idleTimer = setTimeout(shutdown, IDLE_TIMEOUT);
  }

  // Handle a command
  async function handleCommand({ cmd, args, worker }) {
    resetIdle();
    try {
      let result;
      const gate = outboundAction(cmd, args);
      if (gate) {
        const info = await cdp.send('Target.getTargetInfo', { targetId });
        const refused = await outboundRefusal(worker || 'unattributed-cdp', gate.to || info?.targetInfo?.url || '', gate,
          js => evalStr(cdp, sessionId, js));
        if (refused) return { ok: false, error: refused };
      }
      switch (cmd) {
        case 'list': {
          const pages = await getPages(cdp);
          result = formatPageList(pages);
          break;
        }
        case 'list_raw': {
          const pages = await getPages(cdp);
          result = JSON.stringify(pages);
          break;
        }
        case 'snap': case 'snapshot': result = await snapshotStr(cdp, sessionId, true); break;
        case 'eval': result = await evalStr(cdp, sessionId, args[0]); break;
        case 'shot': case 'screenshot': result = await shotStr(cdp, sessionId, args[0], targetId); break;
        case 'html': result = await htmlStr(cdp, sessionId, args[0]); break;
        case 'nav': case 'navigate': await keepAwake(); result = await navStr(cdp, sessionId, args[0]); break;
        case 'net': case 'network': result = await netStr(cdp, sessionId); break;
        case 'click': result = await clickStr(cdp, sessionId, args[0]); break;
        case 'clickxy': result = await clickXyStr(cdp, sessionId, args[0], args[1]); break;
        case 'type': result = await typeStr(cdp, sessionId, args[0]); break;
        case 'loadall': result = await loadAllStr(cdp, sessionId, args[0], args[1] ? parseInt(args[1]) : 1500); break;
        case 'evalraw': result = await evalRawStr(cdp, sessionId, args[0], args[1]); break;
        case 'save-profile': {
          await syncChain;
          const out = await syncSite(CDP, cdp, sessionId, { profile: args[0] || '', reason: 'explicit save-profile' });
          result = JSON.stringify(out, null, 2);
          break;
        }
        case 'stop': return { ok: true, result: '', stopAfter: true };
        default: return { ok: false, error: `Unknown command: ${cmd}` };
      }
      if (AUTO_SYNC && !['list', 'list_raw', 'save-profile'].includes(cmd)) {
        syncChain = syncChain.then(() => autoSync(cmd));
      }
      const note = syncNote;
      syncNote = '';
      return { ok: true, result: (result ?? '') + (note ? `\n${note}` : '') };
    } catch (e) {
      return { ok: false, error: e.message };
    }
  }

  // Unix socket server — NDJSON protocol
  // Wire format: each message is one JSON object followed by \n (newline-delimited JSON).
  // Request:  { "id": <number>, "cmd": "<command>", "args": ["arg1", "arg2", ...] }
  // Response: { "id": <number>, "ok": <boolean>, "result": "<string>" }
  //           or { "id": <number>, "ok": false, "error": "<message>" }
  const server = net.createServer((conn) => {
    let buf = '';
    conn.on('data', (chunk) => {
      buf += chunk.toString();
      const lines = buf.split('\n');
      buf = lines.pop(); // keep incomplete last line
      for (const line of lines) {
        if (!line.trim()) continue;
        let req;
        try {
          req = JSON.parse(line);
        } catch {
          conn.write(JSON.stringify({ ok: false, error: 'Invalid JSON request', id: null }) + '\n');
          continue;
        }
        handleCommand(req).then((res) => {
          const payload = JSON.stringify({ ...res, id: req.id }) + '\n';
          if (res.stopAfter) conn.end(payload, shutdown);
          else conn.write(payload);
        });
      }
    });
  });

  if (!IS_WINDOWS) try { unlinkSync(sp); } catch {}
  server.listen(sp);
}

// ---------------------------------------------------------------------------
// CLI ↔ daemon communication
// ---------------------------------------------------------------------------

function connectToSocket(sp) {
  return new Promise((resolve, reject) => {
    const conn = net.connect(sp);
    conn.on('connect', () => resolve(conn));
    conn.on('error', reject);
  });
}

async function getOrStartTabDaemon(targetId) {
  const sp = sockPath(targetId);
  // Try existing daemon
  try { return await connectToSocket(sp); } catch {}

  // Clean stale socket
  if (!IS_WINDOWS) try { unlinkSync(sp); } catch {}

  // Spawn daemon
  const child = spawn(process.execPath, [process.argv[1], '_daemon', targetId], {
    detached: true,
    stdio: 'ignore',
  });
  child.unref();

  // Wait for socket (includes time for user to click Allow)
  for (let i = 0; i < DAEMON_CONNECT_RETRIES; i++) {
    await sleep(DAEMON_CONNECT_DELAY);
    try { return await connectToSocket(sp); } catch {}
  }
  throw new Error('Daemon failed to start — did you click Allow in Chrome?');
}

function sendCommand(conn, req) {
  return new Promise((resolve, reject) => {
    let buf = '';
    let settled = false;

    const cleanup = () => {
      conn.off('data', onData);
      conn.off('error', onError);
      conn.off('end', onEnd);
      conn.off('close', onClose);
    };

    const onData = (chunk) => {
      buf += chunk.toString();
      const idx = buf.indexOf('\n');
      if (idx === -1) return;
      settled = true;
      cleanup();
      resolve(JSON.parse(buf.slice(0, idx)));
      conn.end();
    };

    const onError = (error) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(error);
    };

    const onEnd = () => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error('Connection closed before response'));
    };

    const onClose = () => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error('Connection closed before response'));
    };

    conn.on('data', onData);
    conn.on('error', onError);
    conn.on('end', onEnd);
    conn.on('close', onClose);
    req.id = 1;
    conn.write(JSON.stringify(req) + '\n');
  });
}

// ---------------------------------------------------------------------------
// Stop daemons
// ---------------------------------------------------------------------------

async function stopDaemons(targetPrefix) {
  if (!existsSync(PAGES_CACHE)) return;
  const pages = JSON.parse(readFileSync(PAGES_CACHE, 'utf8'));
  const targets = targetPrefix
    ? [resolvePrefix(targetPrefix, pages.map(p => p.targetId), 'target')]
    : pages.map(p => p.targetId);

  for (const targetId of targets) {
    const sp = sockPath(targetId);
    try {
      const conn = await connectToSocket(sp);
      await sendCommand(conn, { cmd: 'stop' });
    } catch {
      if (!IS_WINDOWS) try { unlinkSync(sp); } catch {}
    }
  }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

const USAGE = `cdp - lightweight Chrome DevTools Protocol CLI (no Puppeteer)

Usage: cdp <command> [args]

  list                              List open pages (shows unique target prefixes) and, on stderr,
                                    which Chrome profile they are in
  relay                             Status of the shared connection (one "Allow" per Chrome launch)
  save-profile <target> [profile]   Save the tab's site logins into an amux profile (appends to the
                                    profile already registered for the site). Done automatically
                                    when a site has no profile or its login changes; CDP_PROFILE_SYNC=0 stops it
  snap  <target>                    Accessibility tree snapshot
  eval  <target> <expr>             Evaluate JS expression
  shot  <target> [file]             Screenshot (default: screenshot-<target>.png in runtime dir); prints coordinate mapping
  html  <target> [selector]         Get HTML (full page or CSS selector)
  nav   <target> <url>              Navigate to URL and wait for load completion
  net   <target>                    Network performance entries
  click   <target> <selector>       Click an element by CSS selector
  clickxy <target> <x> <y>          Click at CSS pixel coordinates (see coordinate note below)
  type    <target> <text>           Type text at current focus via Input.insertText
                                    Works in cross-origin iframes unlike eval-based approaches
  loadall <target> <selector> [ms]  Repeatedly click a "load more" button until it disappears
                                    Optional interval in ms between clicks (default 1500)
  evalraw <target> <method> [json]  Send a raw CDP command; returns JSON result
                                    e.g. evalraw <t> "DOM.getDocument" '{}'
  open  [url] [--no-wait]           Open a new tab (default: about:blank) and wait for it to load
  close <target>                    Close a tab (Target.closeTarget)
  close-mine                        Close every tab this worker (AMUX_SESSION) opened
                                    Note: each new tab triggers a fresh "Allow debugging?" prompt
  stop  [target]                    Stop daemon(s)

Every tab this helper attaches to runs with focus emulation on, so a page in a
minimized window is not throttled; CDP_FOCUS_EMULATION=0 turns it off.

<target> is a unique targetId prefix from "cdp list". If a prefix is ambiguous,
use more characters.

COORDINATE SYSTEM
  shot captures the viewport at the device's native resolution.
  The screenshot image size = CSS pixels × DPR (device pixel ratio).
  For CDP Input events (clickxy, etc.) you need CSS pixels, not image pixels.

    CSS pixels = screenshot image pixels / DPR

  shot prints the DPR and an example conversion for the current page.
  Typical Retina (DPR=2): CSS px ≈ screenshot px × 0.5
  If your viewer rescales the image further, account for that scaling too.

EVAL SAFETY NOTE
  Avoid index-based DOM selection (querySelectorAll(...)[i]) across multiple
  eval calls when the list can change between calls (e.g. after clicking
  "Ignore" buttons on a feed — indices shift). Prefer stable selectors or
  collect all data in a single eval.

DAEMON IPC (for advanced use / scripting)
  Each tab runs a persistent daemon at Unix socket in the runtime dir (see below).
  Protocol: newline-delimited JSON (one JSON object per line, UTF-8).
    Request:  {"id":<number>, "cmd":"<command>", "args":["arg1","arg2",...]}
    Response: {"id":<number>, "ok":true,  "result":"<string>"}
           or {"id":<number>, "ok":false, "error":"<message>"}
  Commands mirror the CLI: snap, eval, shot, html, nav, net, click, clickxy,
  type, loadall, evalraw, stop. Use evalraw to send arbitrary CDP methods.
  The socket disappears after 20 min of inactivity or when the tab closes.
`;

// A worker reads and drives web pages in amux's browser, then on the computer.
// The owner, 2026-12-24: "Ideally no cdp just computer and browser use", and two
// days later a worker was still filling in a form here, because only the words of
// a skill said not to. So a worker is refused in the owner's own Chrome, unless it
// names the message in which the owner asked for it. Opening a tab, saving its
// sign-in into an amux profile and closing it stay: that is how a login is copied.
// amux's own browsers (CDP_PORT, AMUX_PROFILE) have their own reason and audit.
const DRIVES = new Set(['snap', 'snapshot', 'eval', 'shot', 'screenshot', 'html', 'nav', 'navigate',
  'net', 'network', 'click', 'clickxy', 'type', 'loadall', 'evalraw']);
export function ownersChromeRefusal(cmd, args = [], env = process.env) {
  if (!DRIVES.has(cmd) || !env.AMUX_SESSION || env.CDP_PORT || env.AMUX_PROFILE) return null;
  // `gnb auth` (skills/google-notebook.md) copies a sign-in this way.
  if (cmd === 'evalraw' && args[1] === 'Network.getAllCookies') return null;
  if (/\bMSG-\d+/.test(env.AMUX_CDP_REASON || '')) return null;
  return [
    `cdp ${cmd}: not run. Workers do not use the owner's Chrome for web pages (verdict=cdp_worker_refused).`,
    `  1. The browser:       amux browser route start '{"url":"https://..."}'   then: state, shot, action`,
    `  2. If it cannot:      amux browser route advance '{"reason":"what it could not do"}'   the same page on the computer`,
    '  Signed in only in the owner\'s Chrome?   amux browser sync <url> --reason "MSG-<id>: the owner says he is signed in"',
    '  The owner asked for their own Chrome?    AMUX_CDP_REASON="MSG-<id>: their words" before this command',
    '  Then close what you opened here:         amux cdp close-mine',
  ].join('\n');
}

const NEEDS_TARGET = new Set([
  'snap','snapshot','eval','shot','screenshot','html','nav','navigate',
  'net','network','click','clickxy','type','loadall','evalraw','save-profile',
]);

// Tell amux this browser is being driven (AMUX-4685).
//
// The activity reaper counts amux browser VERBS and closes a profile with none
// for AMUX_BROWSER_ACTIVITY_REAP_S (300 by default). Everything this file does
// goes straight to Chrome over raw CDP, which the server cannot see, so a
// browser under continuous use read as idle and was closed. Measured
// 2026-09-15: three kills while driving dashboard overlays, one mid-sweep with
// results half-collected.
//
// The reaper cannot learn this by looking. Chrome's HTTP endpoints expose no
// attachment state: verified with a debugger attached AND executing
// Runtime.evaluate, /json/list still reports webSocketDebuggerUrl on the driven
// target and /json/version carries version strings only, identical to detached.
// So the driver has to say so, and it says so HERE rather than in a doc,
// because a keepalive a caller must remember is one nobody sends.
//
// Best-effort and never fatal, deliberately: a keepalive that fails must not
// break the command it was protecting. No amux server, no AMUX_URL, a 404 on an
// older build, a slow reply - all of them fall through silently and the CDP
// command proceeds.
//
// NOT `fetch`, AND THAT IS THE WHOLE POINT. amux serves HTTPS with a SELF-SIGNED
// certificate (every documented call in CLAUDE.md is `curl -sk`), and Node's
// fetch rejects those: measured against the live server, it throws
// DEPTH_ZERO_SELF_SIGNED_CERT. Combined with the best-effort catch above, the
// first cut of this function was a silent no-op on every real amux server,
// indistinguishable from working. Caught by running it rather than reading it.
//
// `rejectUnauthorized: false` is scoped to THIS request, never
// NODE_TLS_REJECT_UNAUTHORIZED, which would disable verification for the whole
// process including anything a page command later talks to.
async function amuxKeepalive() {
  const base = process.env.AMUX_URL || process.env.AMUX_API;
  if (!base) return;
  const session = process.env.AMUX_SESSION || process.env.AMUX_WORKER || '';
  let url;
  try {
    url = new URL(`${base.replace(/\/+$/, '')}/api/browser/keepalive`);
  } catch {
    return; // a malformed AMUX_URL is not worth failing a browser command over
  }
  const mod = url.protocol === 'https:' ? await import('node:https') : await import('node:http');
  await new Promise(resolve => {
    let done = false;
    const finish = () => { if (!done) { done = true; resolve(); } };
    try {
      const req = mod.request(
        {
          hostname: url.hostname,
          port: url.port,
          path: url.pathname + url.search,
          method: 'POST',
          rejectUnauthorized: false,
          headers: { 'content-length': 0, ...(session ? { 'x-amux-session': session } : {}) },
        },
        res => { res.resume(); res.on('end', finish); res.on('error', finish); },
      );
      req.setTimeout(1500, () => { req.destroy(); finish(); });
      req.on('error', finish);
      req.end();
    } catch {
      finish();
    }
  });
}

async function main() {
  const [cmd, ...args] = process.argv.slice(2);

  // Daemon mode (internal)
  if (cmd === '_daemon') { await runDaemon(args[0]); return; }

  // For relay.mjs: the real Chrome's endpoint, never the relay's own.
  if (cmd === 'upstream-url') { console.log(directWsUrl(null)); return; }

  if (cmd === 'relay') {
    try {
      console.log(execFileSync('curl', ['-s', '--max-time', '2', `http://127.0.0.1:${RELAY_PORT}/status`], { encoding: 'utf8' }));
    } catch { console.log('relay not running (it starts on the next command that needs Chrome)'); }
    return;
  }

  const refusal = ownersChromeRefusal(cmd, args);
  if (DRIVES.has(cmd) && WORKER && !process.env.CDP_PORT && !process.env.AMUX_PROFILE) {
    helperLog({ verdict: refusal ? 'cdp_worker_refused' : 'cdp_worker_allowed', cmd, session: WORKER, reason: (process.env.AMUX_CDP_REASON || '').slice(0, 300) });
  }
  if (refusal) { console.error(refusal); process.exit(4); }

  // Every real command counts as driving. Placed after the daemon branch so the
  // long-lived daemon does not send one per poll, and before the help/usage
  // exits so a `help` invocation does not pretend a browser is in use.
  if (cmd && !['help', '--help', '-h'].includes(cmd)) await amuxKeepalive();

  if (!cmd || cmd === 'help' || cmd === '--help' || cmd === '-h') {
    console.log(USAGE); process.exit(0);
  }

  if (cmd === 'list' || cmd === 'ls') {
    const cdp = new CDP();
    await cdp.connect(getWsUrl());
    await chromeProfileNote(cdp);
    const pages = await getPages(cdp);
    cdp.close();
    writeFileSync(PAGES_CACHE, JSON.stringify(pages), { mode: 0o600 });
    console.log(formatPageList(pages));
    setTimeout(() => process.exit(0), 100);
    return;
  }

  // Open new tab
  if (cmd === 'open') {
    const noWait = args.includes('--no-wait');
    const url = args.filter(a => a !== '--no-wait')[0] || 'about:blank';
    const cdp = new CDP();
    await cdp.connect(getWsUrl());
    // A worker's tab goes in a new background window. A plain createTarget lands
    // in whichever window the owner last used, whatever Chrome profile that is, and
    // pulls it forward: a social-activities lookup opened inside his Work window
    // with the automation banner on top (2026-10-20). Run by hand (no
    // AMUX_SESSION) it still opens where you are looking.
    const worker = !!process.env.AMUX_SESSION;
    await chromeProfileNote(cdp);
    const { targetId } = await cdp.send('Target.createTarget', worker ? { url, newWindow: true, background: true } : { url });
    // OFF THE OWNER'S SCREEN (owner, 12-11: "worker clicks and typing never
    // land on the screen the owner is using"). The background window is minimized
    // at once, so it never sits in front of him; CDP input and screenshots
    // reach the page without the window being shown.
    let desktop = 'owner Chrome, active window';
    if (worker) {
      desktop = 'owner Chrome, background window';
      try {
        const { windowId } = await cdp.send('Browser.getWindowForTarget', { targetId });
        saveWorkerWindows([...new Set([...workerWindows(), windowId])]);
        await cdp.send('Browser.setWindowBounds', { windowId, bounds: { windowState: 'minimized' } });
        desktop = 'owner Chrome, minimized window';
      } catch (e) {
        process.stderr.write(`[amux] verdict=cdp_minimize_failed: ${e.message}\n`);
      }
      process.stderr.write(`[amux] desktop: ${desktop} (worker ${process.env.AMUX_SESSION})\n`);
    }
    // Refresh cache; new tab may not appear in getTargets immediately, so add it manually
    const pages = await getPages(cdp);
    if (!pages.some(p => p.targetId === targetId)) {
      pages.push({ targetId, title: url, url });
    }
    cdp.close();
    writeFileSync(PAGES_CACHE, JSON.stringify(pages), { mode: 0o600 });
    if (worker) saveWorkerTabs([...new Set([...workerTabs(), targetId])]);
    // `open` used to return before the page loaded, so every worker followed it
    // with a hand-written `sleep 6` to `sleep 9` (GitHub #469). It now returns
    // when the load event has fired, like `nav`.
    if (!noWait && url !== 'about:blank') {
      const started = Date.now();
      const conn = await getOrStartTabDaemon(targetId);
      // Bounded like `nav` (NAVIGATION_TIMEOUT): a subresource that never
      // completes holds the load event forever.
      const limit = Number(process.env.CDP_OPEN_LOAD_TIMEOUT_MS) || NAVIGATION_TIMEOUT;
      const r = await sendCommand(conn, { cmd: 'eval', args: [`new Promise(r => { if (document.readyState === 'complete') return r('complete'); addEventListener('load', () => r('complete'), { once: true }); setTimeout(() => r('timeout'), ${limit}); })`] });
      if (!r.ok || r.result !== 'complete') {
        const why = r.ok ? `did not finish loading within ${limit} ms (the tab is open; use it, or close it)` : `did not finish loading: ${r.error}`;
        console.error(`Opened new tab: ${targetId.slice(0, 8)}  ${url}, but it ${why}`);
        process.exitCode = 1;
        return;
      }
      console.log(`Opened new tab: ${targetId.slice(0, 8)}  ${url}  (loaded in ${Date.now() - started} ms)`);
      // A sign-in page in the owner's Chrome is often a site a saved amux
      // profile is already signed in to: say which, so a worker does not stop
      // and ask the owner for a password (2026-12-16: the Apple developer
      // portal was signed out here while the saved "apple" profile was in).
      //
      // Not only a password box: Slack's signed-out page asks for the
      // WORKSPACE ADDRESS ("Find your workspace", app.slack.com/workspace-
      // signin), so the field test missed it and three workers concluded
      // "Slack is signed out" and asked the owner, while the saved "ethan"
      // profile was signed in to Slack all along (owner, 2026-12-16). The
      // page also redirects there after load, so it is read again shortly.
      const SIGNIN_PROBE = `(() => { const u = location.href, t = document.title || '';
        return !!document.querySelector('input[type=password], input[autocomplete~=username], iframe[src*="signin" i], iframe[src*="idmsa" i], iframe[src*="login" i]')
          || /[/.](workspace-signin|signin|sign-in|login|log-in)([/?#.]|$)|accounts\\.google\\.com\\/(v3\\/)?signin/i.test(u)
          || /^(sign in|log in|find your workspace)\\b|\\b(sign in to|log in to)\\b/i.test(t); })()`;
      let login = await sendCommand(await getOrStartTabDaemon(targetId), { cmd: 'eval', args: [SIGNIN_PROBE] });
      if (!(login.ok && String(login.result) === 'true')) {
        await new Promise(r => setTimeout(r, 2500));
        login = await sendCommand(await getOrStartTabDaemon(targetId), { cmd: 'eval', args: [SIGNIN_PROBE] });
      }
      if (login.ok && String(login.result) === 'true') {
        const where = spawnSync('amux', ['browser', 'where', url], { encoding: 'utf8', timeout: 60000 });
        process.stderr.write(signinReport(url, where));
      }
    } else {
      console.log(`Opened new tab: ${targetId.slice(0, 8)}  ${url}`);
    }
    if (worker) process.stderr.write(`[amux] close the tabs you opened when you are done: amux cdp close-mine\n`);
    return;
  }

  // Close every tab this worker opened (GitHub #469).
  if (cmd === 'close-mine') {
    if (!WORKER) { console.error('close-mine needs AMUX_SESSION (the worker whose tabs to close)'); process.exit(1); }
    const mine = workerTabs();
    const windows = workerWindows();
    const cdp = new CDP();
    await cdp.connect(getWsUrl());
    // Every page, chrome:// ones included: a window the worker opened is closed whole.
    const pages = (await cdp.send('Target.getTargets')).targetInfos.filter(t => t.type === 'page');
    const windowOf = {};
    if (windows.length) {
      for (const p of pages) {
        try { windowOf[p.targetId] = (await cdp.send('Browser.getWindowForTarget', { targetId: p.targetId })).windowId; } catch {}
      }
    }
    const doomed = targetsToClose(pages, mine, windows, windowOf);
    let closed = 0;
    for (const id of doomed) {
      try { await cdp.send('Target.closeTarget', { targetId: id }); closed++; } catch {}
    }
    const opened = doomed.filter(id => mine.includes(id)).length;
    // A recorded window still answering after its pages closed holds tabs this
    // connection cannot see: name it rather than report it closed.
    await new Promise(r => setTimeout(r, 300));
    const left = [];
    for (const w of windows) {
      try { await cdp.send('Browser.getWindowBounds', { windowId: w }); left.push(w); } catch {}
    }
    const closedSet = new Set(doomed);
    writeFileSync(PAGES_CACHE, JSON.stringify((await getPages(cdp)).filter(p => !closedSet.has(p.targetId))), { mode: 0o600 });
    cdp.close();
    saveWorkerTabs([]);
    saveWorkerWindows(left);
    process.stderr.write(`[amux] verdict=cdp_tabs_closed worker=${WORKER} closed=${closed} recorded=${mine.length} opened_by_them=${closed - opened} windows_left=${left.length}\n`);
    if (left.length) process.stderr.write(`[amux] WARN ${left.length} window(s) this worker opened are still open and show no tab over CDP (verdict=cdp_worker_window_left): windowId ${left.join(', ')}\n`);
    console.log(`Closed ${closed} tab(s) ${WORKER} opened (${opened} recorded, ${closed - opened} popups or tabs they opened; ${mine.length - opened} were already gone)`);
    setTimeout(() => process.exit(0), 100);
    return;
  }

  // Close a tab (browser-level Target.closeTarget — window.close() can't close
  // tabs the page didn't open; needed so amux's live-backend /stop really closes
  // the tab it created)
  if (cmd === 'close') {
    const prefix = args[0];
    if (!prefix) { console.error('close needs a target'); process.exit(1); }
    const cdp = new CDP();
    await cdp.connect(getWsUrl());
    const pages = await getPages(cdp);
    const target = resolvePrefix(prefix, pages.map(p => p.targetId), 'target');
    await cdp.send('Target.closeTarget', { targetId: target });
    writeFileSync(PAGES_CACHE, JSON.stringify(pages.filter(p => p.targetId !== target)), { mode: 0o600 });
    cdp.close();
    if (WORKER) saveWorkerTabs(workerTabs().filter(id => id !== target));
    console.log(`Closed tab ${target.slice(0, 8)}`);
    return;
  }

  // Stop
  if (cmd === 'stop') {
    await stopDaemons(args[0]);
    return;
  }

  // Page commands — need target prefix
  if (!NEEDS_TARGET.has(cmd)) {
    console.error(`Unknown command: ${cmd}\n`);
    console.log(USAGE);
    process.exit(1);
  }

  const targetPrefix = args[0];
  if (!targetPrefix) {
    console.error('Error: target ID required. Run "cdp list" first.');
    process.exit(1);
  }

  // Resolve prefix → full targetId from pages cache
  if (!existsSync(PAGES_CACHE)) {
    console.error('No page list cached. Run "cdp list" first.');
    process.exit(1);
  }
  let pages = JSON.parse(readFileSync(PAGES_CACHE, 'utf8'));
  let targetId;
  try {
    targetId = resolvePrefix(targetPrefix, pages.map(p => p.targetId), 'target', 'Run "cdp list".');
  } catch (e) {
    if (!e.message.startsWith('No target')) throw e;
    // The page cache is one file every caller rewrites, so another worker's
    // `list` or `open` dropped a tab this caller had just opened and the next
    // call answered "No target matching prefix" (GitHub #469). Ask Chrome.
    const cdp = new CDP();
    await cdp.connect(getWsUrl());
    pages = await getPages(cdp);
    cdp.close();
    writeFileSync(PAGES_CACHE, JSON.stringify(pages), { mode: 0o600 });
    const ids = pages.map(p => p.targetId);
    if (!ids.some(id => id.toUpperCase().startsWith(targetPrefix.toUpperCase()))) {
      process.stderr.write(`[amux] verdict=cdp_tab_gone target=${targetPrefix}\n`);
      throw new Error(`Tab "${targetPrefix}" is not open in Chrome any more: it was closed, or Chrome discarded it. Open the page again with: amux cdp open <url>`);
    }
    process.stderr.write(`[amux] verdict=cdp_page_cache_refreshed target=${targetPrefix}\n`);
    targetId = resolvePrefix(targetPrefix, ids, 'target', 'Run "cdp list".');
  }

  const conn = await getOrStartTabDaemon(targetId);

  const cmdArgs = args.slice(1);

  if (cmd === 'eval') {
    const expr = cmdArgs.join(' ');
    if (!expr) { console.error('Error: expression required'); process.exit(1); }
    cmdArgs[0] = expr;
  } else if (cmd === 'type') {
    // Join all remaining args as text (allows spaces)
    const text = cmdArgs.join(' ');
    if (!text) { console.error('Error: text required'); process.exit(1); }
    cmdArgs[0] = text;
  } else if (cmd === 'evalraw') {
    // args: [method, ...jsonParts] — join json parts in case of spaces
    if (!cmdArgs[0]) { console.error('Error: CDP method required'); process.exit(1); }
    if (cmdArgs.length > 2) cmdArgs[1] = cmdArgs.slice(1).join(' ');
  }

  if ((cmd === 'nav' || cmd === 'navigate') && !cmdArgs[0]) {
    console.error('Error: URL required');
    process.exit(1);
  }

  // Who is asking, for the outbound hold: a daemon is shared by every worker
  // that drives this tab, so the identity travels with each command.
  const worker = (process.env.AMUX_SESSION || process.env.AMUX_WORKER || '').trim();
  const response = await sendCommand(conn, { cmd, args: cmdArgs, worker });

  if (response.ok) {
    if (response.result) console.log(response.result);
  } else {
    console.error('Error:', response.error);
    process.exitCode = 1;
  }
}

// Run only as a program, so a test can import outboundAction without
// starting a command.
// Real paths on both sides: `amux cdp` runs a snapshot under /var/folders,
// which macOS links to /private/var, and node reports the resolved one.
const isMain = (() => {
  try { return realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url)); }
  catch { return false; }
})();
if (isMain) {
  main().catch(e => { console.error(e.message); process.exit(1); });
}
