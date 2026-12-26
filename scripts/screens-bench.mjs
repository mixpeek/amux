#!/usr/bin/env node
// How smooth and how quick is Screens? (docs/design/screens.md, "Measuring")
//
//   node scripts/screens-bench.mjs --server https://localhost:18823 --token T \
//        [--host mac-bench] [--epoch MS] [--seconds 10] [--link lan|wifi|lte|thin|all] [--browser chrome|webkit]
//
// Opens the shipping viewer in a real browser against a running server and host
// (desktop/test/screens-host.swift, or a Linux server with AMUX_SCREENS_TEST=1)
// and prints one line a link. A link other than `lan` goes through a small
// proxy here that adds delay and a bit rate, because the browser's own
// throttling does not cover web sockets.
//
// refresh: what a blank page manages in this browser right now, the ceiling for
// `shown`. A Mac whose display is asleep gives about 14, and then only the
// numbers up to `ready` (decoded, waiting to be drawn) say anything.
// ms: from the picture being drawn on the far screen to being ready here, when
// --epoch gives the host's clock (screens-host prints it). gap95: 95% of the
// pictures came within this many ms of the one before; 16.7 is perfect at 60.
import net from 'node:net';
import path from 'node:path';
import { tmpdir } from 'node:os';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
const require = createRequire(import.meta.url);
const { chromium, webkit } = require('@playwright/test');

const arg = (k, d) => { const i = process.argv.indexOf('--' + k); return i < 0 ? d : process.argv[i + 1]; };
const server = new URL(arg('server', 'https://localhost:18823')), token = arg('token', ''), host = arg('host', 'mac-bench');
const seconds = Number(arg('seconds', 10)), epoch = Number(arg('epoch', 0)), which = arg('browser', 'chrome');
// One-way delay in ms, jitter in ms, and Mbit/s toward the viewer.
const LINKS = { lan: null, wifi: { ms: 4, jitter: 3, mbps: 60 }, lte: { ms: 25, jitter: 8, mbps: 12 }, thin: { ms: 60, jitter: 15, mbps: 2 } };

function proxy(link) {
  const pipe = (from, to, mbps) => {
    let free = 0, last = 0, held = 0;
    from.on('data', (b) => {
      const now = performance.now();
      free = Math.max(free, now) + (mbps ? b.length * 8 / (mbps * 1000) : 0);
      // TCP keeps the order, so nothing overtakes a late one.
      const due = last = Math.max(last, free + link.ms + Math.random() * link.jitter);
      held += b.length;
      if (held > 256 << 10) from.pause();
      setTimeout(() => { held -= b.length; if (held < 128 << 10) from.resume(); to.write(b); }, due - now);
    });
    from.on('close', () => to.destroy()); from.on('error', () => to.destroy());
  };
  return new Promise((ok) => {
    const s = net.createServer((a) => {
      const b = net.connect(Number(server.port), server.hostname);
      a.setNoDelay(true); b.setNoDelay(true);
      pipe(a, b, 0); pipe(b, a, link.mbps);
    }).listen(0, '127.0.0.1', () => ok(s));
  });
}
const mid = (l, p = .5) => (l.length ? l.slice().sort((a, b) => a - b)[Math.min(l.length - 1, Math.floor(l.length * p))] : NaN);

async function one(browser, name) {
  const link = LINKS[name], through = link ? await proxy(link) : null;
  const base = `${server.protocol}//localhost:${through ? through.address().port : server.port}`;
  const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1440, height: 900 }, deviceScaleFactor: Number(arg('dpr', 1)) });
  await context.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); window._screensBench = true; });
  const page = await context.newPage();
  await page.goto(`${base}/?_token=${token}`);
  await page.waitForFunction(() => typeof switchView === 'function' && typeof _screensEnter === 'function');
  const t0 = Date.now();
  await page.evaluate((h) => { _screens.want = h; switchView('screens'); }, host);
  await page.waitForFunction(() => document.querySelector('.scr-live[data-status=live]'), null, { timeout: 25000 });
  const first = Date.now() - t0;
  const rows = await page.evaluate(async (secs) => {
    const out = [], s = window.AmuxScreens.live, was = s.heard.bind(s);
    s.heard = (m) => { if (m.t === 'stats') out.push(m); was(m); };
    await new Promise((r) => setTimeout(r, secs * 1000));
    return out;
  }, seconds);
  if (process.argv.includes('--rows')) for (const r of rows) console.log(`  ready ${r.ready} came ${r.came} kbps asked ${r.kbps} rtt ${r.rtt} win ${r.win} queue ${r.late} ${r.w}x${r.h} apart95 ${r.apart95}`);
  // The first seconds are the Pilot finding the rate; both halves are told.
  const settled = rows.slice(Math.ceil(rows.length / 3)), of = (k) => settled.map((r) => r[k]);
  const line = { link: name, first_ms: first, ready: mid(of('ready')), apart95: mid(of('apart95')), refresh, shown: mid(of('fps')), ms: epoch ? Math.round(mid(of('epoch')) - epoch) : null, ms95: epoch ? Math.round(mid(of('epoch95'), .9) - epoch) : null,
    queue_ms: mid(of('late')), gap95: mid(of('gap95')), gap_max: Math.max(...of('gapMax')), encode: mid(of('encode')), decode: mid(of('decode')), paint95: mid(of('paint')), rtt: mid(of('rtt')), mbps: +(mid(of('kbps')) / 1000).toFixed(1), size: `${settled.at(-1)?.w}x${settled.at(-1)?.h}`, win: mid(of('win')) };
  console.log(JSON.stringify(line));
  if (arg('shot')) await page.screenshot({ path: arg('shot') });
  await context.close(); through?.close();
}
// An Intel Node on Apple silicon starts the Intel half of Chrome, and then this
// measures Rosetta: 13 pictures a second where the native one shows 60
// (2026-12-26). So Chrome is always started as an arm64 program there.
function nativeChrome() {
  if (process.platform !== 'darwin' || spawnSync('sysctl', ['-n', 'hw.optional.arm64']).stdout?.toString().trim() !== '1') return { channel: 'chrome' };
  const run = path.join(mkdtempSync(path.join(tmpdir(), 'screens-bench-')), 'chrome');
  writeFileSync(run, '#!/bin/sh\nexec /usr/bin/arch -arm64 "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" "$@"\n', { mode: 0o755 });
  return { executablePath: run };
}
const browser = which === 'webkit' ? await webkit.launch() : await chromium.launch({ ...nativeChrome(), args: ['--disable-renderer-backgrounding', ...(arg('chrome-args', '') ? arg('chrome-args').split(',') : [])] });
const blank = await browser.newPage();
const refresh = await blank.evaluate(() => new Promise((r) => { let n = 0; const t = performance.now(), f = () => (++n < 40 ? requestAnimationFrame(f) : r(Math.round(n * 1000 / (performance.now() - t)))); f(); }));
await blank.close();
const names = arg('link', 'lan') === 'all' ? Object.keys(LINKS) : arg('link', 'lan').split(',');
for (const n of names) await one(browser, n).catch((e) => { console.log(JSON.stringify({ link: n, error: String(e.message).split('\n')[0] })); process.exitCode = 1; });
await browser.close();
process.exit();
