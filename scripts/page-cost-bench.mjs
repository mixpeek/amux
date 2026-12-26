#!/usr/bin/env node
// What the dashboard costs a browser, on the real fleet's data, for any copy of static/.
//
//   scripts/page-cost-bench.mjs [static dir] [--views home,sessions,board] [--sec 15] [--tabs]
//
// A local proxy serves the given static/ (default: this checkout's, slimmed as the server sends
// it only when the server serves it; here it is sent as written) and passes GET /api to the
// running amux server. Every write is answered 204 and goes nowhere, so a run changes nothing.
// Per view: requests and decoded bytes at load and while open, main-thread time, JS heap after a
// collection, and DOM nodes. --tabs opens six tabs in one browser, hides five, and also reports
// what coming back to one costs. Run two copies one after the other, not together: they compete.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import http2 from 'node:http2';
import https from 'node:https';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import zlib from 'node:zlib';
import { chromium } from 'playwright';

const args = process.argv.slice(2);
const opt = (name, dflt) => { const i = args.indexOf(name); return i < 0 ? dflt : args.splice(i, 2)[1]; };
const views = opt('--views', 'home,sessions,board').split(',');
const sec = Number(opt('--sec', '15'));
const tabs = args.includes('--tabs');
const here = path.dirname(fileURLToPath(import.meta.url));
const dir = path.resolve(args.find(a => !a.startsWith('--')) || path.join(here, '../crates/amux-dashboard/static'));
const live = process.env.AMUX_URL || execFileSync('amux', ['url'], { encoding: 'utf8' }).trim();
const TYPES = { js: 'text/javascript', mjs: 'text/javascript', css: 'text/css', html: 'text/html', json: 'application/json', svg: 'image/svg+xml', png: 'image/png', woff2: 'font/woff2', wasm: 'application/wasm' };

function serve() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'page-cost-'));
  const [key, cert] = ['key.pem', 'cert.pem'].map(f => path.join(tmp, f));
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-keyout', key, '-out', cert, '-days', '2', '-subj', '/CN=localhost'], { stdio: 'ignore' });
  const agent = new https.Agent({ keepAlive: true, rejectUnauthorized: false, maxSockets: 64 });
  const packed = new Map();
  const server = http2.createSecureServer({ key: fs.readFileSync(key), cert: fs.readFileSync(cert), allowHTTP1: true }, (q, r) => {
    const { pathname } = new URL(q.url, 'https://x');
    const file = path.join(dir, path.normalize(pathname));
    if (pathname !== '/' && !pathname.startsWith('/api') && fs.existsSync(file) && fs.statSync(file).isFile()) {
      if (!packed.has(file)) {
        const bytes = fs.readFileSync(file);
        packed.set(file, zlib.gzipSync(/\.(m?js|css|json)$/.test(file) ? bytes.toString().replaceAll('__AMUX_ASSET_VER__', 'bench') : bytes));
      }
      r.writeHead(200, { 'content-type': `${TYPES[file.split('.').pop()] || 'application/octet-stream'}; charset=utf-8`, 'content-encoding': 'gzip', 'cache-control': 'public, max-age=31536000, immutable' });
      r.end(packed.get(file));
      return;
    }
    if (q.method !== 'GET' && q.method !== 'HEAD') { q.resume(); r.writeHead(204); r.end(); return; }
    const headers = Object.fromEntries(Object.entries(q.headers).filter(([k]) => !k.startsWith(':') && k !== 'host'));
    const shell = !pathname.startsWith('/api');
    if (shell) headers['accept-encoding'] = 'identity';
    const up = https.request(live + q.url, { method: q.method, headers, agent }, s => {
      const h = Object.fromEntries(Object.entries(s.headers).filter(([k]) => !['connection', 'transfer-encoding', 'keep-alive', 'upgrade'].includes(k)));
      if (!shell) { r.writeHead(s.statusCode, h); s.pipe(r); return; }
      const parts = [];
      s.on('data', d => parts.push(d));
      s.on('end', () => { delete h['content-length']; r.writeHead(s.statusCode, h); r.end(Buffer.concat(parts).toString().replace(/\?v=[0-9a-f]{12}/g, '?v=bench')); });
    });
    up.on('error', () => { if (!r.headersSent) r.writeHead(502); r.end(); });
    r.on('close', () => up.destroy());
    up.end();
  });
  server.on('sessionError', () => {});   // a tab closing mid-stream
  return new Promise(ok => server.listen(0, '127.0.0.1', () => ok({ server, url: `https://localhost:${server.address().port}`, tmp })));
}

const { server, url, tmp } = await serve();
const browser = await chromium.launch({ args: ['--ignore-certificate-errors', '--js-flags=--expose-gc'] });
const MB = n => (n / 1e6).toFixed(1) + ' MB';
async function open(ctx, view) {
  const page = await ctx.newPage(), cdp = await ctx.newCDPSession(page), t = { view, page, n: 0, bytes: 0 };
  await cdp.send('Network.enable');
  cdp.on('Network.requestWillBeSent', () => t.n++);
  cdp.on('Network.dataReceived', e => { t.bytes += e.dataLength; });
  await cdp.send('Performance.enable');
  t.busy = async () => 1000 * (await cdp.send('Performance.getMetrics')).metrics.find(m => m.name === 'TaskDuration').value;
  t.size = () => page.evaluate(() => { gc(); gc(); return { heap: performance.memory.usedJSHeapSize, dom: document.querySelectorAll('*').length }; });
  await page.goto(`${url}/#view=${view}`, { waitUntil: 'domcontentloaded' });
  return t;
}
async function during(t, ms) {
  t.n = t.bytes = 0;
  const from = await t.busy();
  await t.page.waitForTimeout(ms);
  return { n: t.n, bytes: t.bytes, busy: await t.busy() - from };
}
try {
  console.log(`static ${dir}\nload ${os.loadavg()[0].toFixed(0)} on ${os.cpus().length} cores`);
  if (!tabs) for (const view of views) {
    const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1280, height: 800 } });
    const t = await open(ctx, view);
    await t.page.waitForTimeout(9000);
    const boot = { n: t.n, bytes: t.bytes }, run = await during(t, sec * 1000), size = await t.size();
    console.log(`${view}: load ${boot.n} requests ${MB(boot.bytes)} | open ${sec}s ${run.n} requests ${MB(run.bytes)} main thread ${run.busy.toFixed(0)} ms | heap ${MB(size.heap)} DOM ${size.dom}`);
    await ctx.close();
  } else {
    const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1280, height: 800 } });
    // Headless Chromium calls every tab visible, so the page is told.
    await ctx.addInitScript(() => {
      localStorage.setItem('amux_dormant_after_ms', '3000');
      let hidden = false;
      Object.defineProperty(document, 'hidden', { get: () => hidden });
      Object.defineProperty(document, 'visibilityState', { get: () => hidden ? 'hidden' : 'visible' });
      window.__hide = h => { hidden = h; document.dispatchEvent(new Event('visibilitychange')); };
    });
    const all = [];
    for (const v of ['home', 'sessions', 'board', 'messages', 'files', 'calendar']) all.push(await open(ctx, v));
    await all[0].page.waitForTimeout(5000);
    for (const t of all.slice(1)) await t.page.evaluate(() => window.__hide(true));
    await all[0].page.waitForTimeout(4500);
    const boot = all.reduce((a, t) => a + t.bytes, 0);
    const runs = await Promise.all(all.map(t => during(t, sec * 1000))), sizes = await Promise.all(all.map(t => t.size()));
    const sum = (rows, k) => rows.reduce((a, x) => a + x[k], 0);
    console.log(`6 tabs, 5 hidden: load ${MB(boot)} | ${sec}s ${sum(runs, 'n')} requests ${MB(sum(runs, 'bytes'))} main thread ${sum(runs, 'busy').toFixed(0)} ms | heap ${MB(sum(sizes, 'heap'))} DOM ${sum(sizes, 'dom')}`);
    const board = all[2], back = during(board, 3000);
    await board.page.evaluate(() => window.__hide(false));
    const b = await back;
    console.log(`back to Board: ${b.n} requests ${MB(b.bytes)} main thread ${b.busy.toFixed(0)} ms`);
  }
} finally {
  await browser.close();
  server.close();
  fs.rmSync(tmp, { recursive: true, force: true });
}
process.exit(0);
