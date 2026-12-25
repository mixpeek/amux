#!/usr/bin/env node
// Terminal bench: measures the dashboard's top-level Terminal view (xterm.js
// over /api/terminal) against a running amux server, and probes the features
// people expect from a modern terminal (iTerm2, Ghostty, Warp, VS Code).
//
//   node scripts/terminal-bench.mjs --url https://localhost:19773 [--out bench.json] [--shots DIR]
//
// Point it at a THROWAWAY server (an e2e-style AMUX_HOME): it opens real local
// shells there. Every number is printed with what it measured over, so a run
// that could not measure something says so instead of printing zero.
// Results for 2026-12-25: docs/perf/terminal-hillclimb-2026-12-25.md.
import { chromium, devices } from '@playwright/test';
import fs from 'node:fs';
import path from 'node:path';

const arg = (k, d) => { const i = process.argv.indexOf('--' + k); return i > 0 ? process.argv[i + 1] : d; };
const URL_ = arg('url', 'https://localhost:19773');
const OUT = arg('out', '');
const SHOTS = arg('shots', '');
const ROUNDS = Number(arg('rounds', '25'));
const QUICK = process.argv.includes('--quick');   // timing only: echo, scrollback, heavy output, scroll
const GPU = process.argv.includes('--gpu');
const QUICK_DONE = Symbol('quick');   // a real GPU (Metal/ANGLE) instead of headless SwiftShader
const TRANSPORT = arg('transport', '');   // 'poll' forces the long-poll (localStorage amux_term_transport)

import os from 'node:os';
// The machine's load is recorded with the numbers: on a shared box it moves them.
const results = { url: URL_, at: new Date().toISOString(), load_start: os.loadavg()[0], desktop: {}, phone: {}, features: {} };

async function openTerminal(page) {
  await page.addInitScript((tr) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    if (tr) localStorage.setItem('amux_term_transport', tr); else localStorage.removeItem('amux_term_transport');
  }, TRANSPORT);
  await page.goto(URL_ + '/#view=terminal', { waitUntil: 'domcontentloaded', timeout: 300000 });
  await page.waitForSelector('#term-connect-btn', { state: 'visible', timeout: 60000 });
  await page.waitForFunction(() => typeof Terminal === 'function', null, { timeout: 30000 });
  await page.evaluate(() => { const h = document.getElementById('term-host'); if (h) h.value = ''; });
  const t0 = Date.now();
  await page.click('#term-connect-btn');
  // First frame: the shell's prompt has been drawn into xterm's buffer.
  await page.waitForFunction(() => {
    const t = typeof _term !== 'undefined' ? _term : null; if (!t) return false;
    const b = t.buffer.active;
    for (let i = 0; i < b.length; i++) { const l = b.getLine(i); if (l && l.translateToString(true).trim()) return true; }
    return false;
  }, null, { timeout: 30000 });
  return Date.now() - t0;
}

// Type into the shell the way a user does (through xterm's input path) and
// wait for a marker to come back from the PTY.
async function runCmd(page, cmd, marker, timeout = 120000) {
  return page.evaluate(async ({ cmd, marker, timeout }) => {
    const t = _term;
    const has = () => {
      const b = t.buffer.active;
      for (let i = Math.max(0, b.length - t.rows - 5); i < b.length; i++) {
        const l = b.getLine(i); if (l && l.translateToString(true).startsWith(marker)) return true;
      }
      return false;
    };
    const frames = []; let last = performance.now(); let raf = true;
    const tick = (now) => { frames.push(now - last); last = now; if (raf) requestAnimationFrame(tick); };
    requestAnimationFrame(tick);
    const t0 = performance.now();
    t.input(cmd + '\r', true);
    await new Promise((res, rej) => {
      const to = setTimeout(() => rej(new Error('timeout waiting for ' + marker)), timeout);
      const d = t.onWriteParsed(() => { if (has()) { clearTimeout(to); d.dispose(); res(); } });
    });
    const ms = performance.now() - t0;
    raf = false;
    frames.shift();
    const long = frames.filter(f => f > 50).length;
    const max = frames.length ? Math.max(...frames) : 0;
    const fps = frames.length ? 1000 / (frames.reduce((a, b) => a + b, 0) / frames.length) : 0;
    return { ms: Math.round(ms), frames: frames.length, fps: Math.round(fps), long_frames: long, max_frame_ms: Math.round(max) };
  }, { cmd, marker, timeout });
}

async function echoLatency(page, rounds) {
  return page.evaluate(async (rounds) => {
    const t = _term;
    const lat = [];
    for (let i = 0; i < rounds; i++) {
      const ch = String.fromCharCode(97 + (i % 26));
      const before = t.buffer.active.cursorX + ',' + t.buffer.active.cursorY;
      const t0 = performance.now();
      t.input(ch, true);
      await new Promise(res => { const d = t.onWriteParsed(() => {
        const now = t.buffer.active.cursorX + ',' + t.buffer.active.cursorY;
        if (now !== before) { d.dispose(); res(); } }); });
      lat.push(performance.now() - t0);
      await new Promise(r => setTimeout(r, 30));
    }
    t.input('\x15', true);   // ^U clears the typed line
    lat.sort((a, b) => a - b);
    const q = p => Math.round(lat[Math.min(lat.length - 1, Math.floor(p * lat.length))] * 10) / 10;
    return { n: lat.length, p50_ms: q(0.5), p95_ms: q(0.95), max_ms: q(1) };
  }, rounds);
}

// Burst typing: 300 characters fired as fast as xterm emits them (a fast
// typist, an autorepeat key, or a paste split by the IME). They must reach
// the shell IN ORDER.
async function burstOrder(page) {
  const sent = Array.from({ length: 300 }, (_, i) => String.fromCharCode(33 + (i * 7) % 90)).join('');
  const marker = 'BURST' + Date.now();
  const F = '/tmp/amux-bench-burst.' + Date.now();
  await page.evaluate(c => _term.input(c + '\r', true),
    'stty -echo; head -c 300 > ' + F + '; stty echo; echo ' + marker + ' $(shasum < ' + F + ' | cut -c1-12) $(wc -c < ' + F + '); rm -f ' + F);
  await page.waitForTimeout(600);
  const t0 = Date.now();
  await page.evaluate(s => { for (const ch of s) _term.input(ch, true); _term.input('\r', true); }, sent);
  await page.waitForFunction(m => { const b = _term.buffer.active;
    for (let i = 0; i < b.length; i++) if (b.getLine(i).translateToString(true).startsWith(m)) return true; return false; }, marker, { timeout: 300000 });
  const line = await page.evaluate((m) => { const b = _term.buffer.active;
    for (let i = b.length - 1; i >= 0; i--) { const s = b.getLine(i).translateToString(true); if (s.startsWith(m)) return s; } return ''; }, marker);
  const crypto = await import('node:crypto');
  const want = crypto.createHash('sha1').update(sent).digest('hex').slice(0, 12);
  const parts = line.trim().split(/\s+/);
  return { chars: sent.length, in_order: parts[1] === want, received_bytes: Number(parts[2] || 0), ms: Date.now() - t0 };
}

async function heapMb(page) {
  return page.evaluate(() => { if (window.gc) window.gc(); return performance.memory ? Math.round(performance.memory.usedJSHeapSize / 1048576 * 10) / 10 : null; });
}

async function scrollSmooth(page) {
  const box = await page.locator('#term-container').boundingBox();
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.evaluate(() => {
    window.__sf = []; let last = performance.now(); window.__sr = true;
    const tick = now => { window.__sf.push(now - last); last = now; if (window.__sr) requestAnimationFrame(tick); };
    requestAnimationFrame(tick);
  });
  const y0 = await page.evaluate(() => _term.buffer.active.viewportY);
  for (let i = 0; i < 40; i++) { await page.mouse.wheel(0, -240); await page.waitForTimeout(16); }
  await page.waitForTimeout(200);
  const y1 = await page.evaluate(() => _term.buffer.active.viewportY);
  const f = await page.evaluate(() => { window.__sr = false; const f = window.__sf; f.shift(); return f; });
  const fps = f.length ? 1000 / (f.reduce((a, b) => a + b, 0) / f.length) : 0;
  await page.evaluate(() => _term.scrollToBottom());
  return { lines_scrolled: y0 - y1, frames: f.length, fps: Math.round(fps), long_frames: f.filter(x => x > 50).length, max_frame_ms: Math.round(Math.max(0, ...f)) };
}

async function resizeCheck(page, ctx) {
  const out = [];
  for (const [w, h] of [[1280, 800], [900, 600], [1600, 1000]]) {
    await page.setViewportSize({ width: w, height: h });
    await page.waitForTimeout(700);
    const m = 'SZ_' + w;
    await runCmd(page, 'echo ' + m + ' $(stty size)', m);
    const r = await page.evaluate((m) => {
      const t = _term, b = t.buffer.active;
      let s = ''; for (let i = b.length - 1; i >= 0; i--) { s = b.getLine(i).translateToString(true); if (s.startsWith(m)) break; }
      const [rows, cols] = s.split(/\s+/).slice(1).map(Number);
      const el = document.querySelector('#term-container .xterm-screen');
      const cont = document.getElementById('term-container').getBoundingClientRect();
      return { xterm: t.cols + 'x' + t.rows, pty: cols + 'x' + rows, match: t.cols === cols && t.rows === rows,
        fills: !!el && el.getBoundingClientRect().bottom <= cont.bottom + 1 };
    }, m);
    out.push({ viewport: w + 'x' + h, ...r });
  }
  await page.setViewportSize({ width: 1280, height: 800 });
  return out;
}

async function features(page) {
  return page.evaluate(async () => {
    const t = _term;
    const core = t._core;
    const f = {};
    f.gl_renderer = (() => { try { const gl = document.createElement('canvas').getContext('webgl2'); const e = gl.getExtension('WEBGL_debug_renderer_info'); return gl.getParameter(e.UNMASKED_RENDERER_WEBGL); } catch (e) { return null; } })();
    f.renderer = (() => {
      const r = core && core._renderService && core._renderService._renderer && core._renderService._renderer.value;
      const n = r && r.constructor && r.constructor.name;
      if (document.querySelector('#term-container canvas')) return 'webgl/canvas (' + (n || '?') + ')';
      return 'dom (' + (n || '?') + ')';
    })();
    f.unicode_version = t.unicode && t.unicode.activeVersion;
    f.search_ui = !!document.getElementById('term-search');
    f.search_addon = typeof window.SearchAddon !== 'undefined';
    f.phone_key_bar = !!document.getElementById('term-keys');
    f.links_addon = typeof window.WebLinksAddon !== 'undefined';
    f.scrollback = t.options.scrollback;
    f.transport = (typeof _termWs !== 'undefined' && _termWs && _termWs.readyState === 1) ? 'websocket' : 'long-poll';
    f.font_size_control = !!document.getElementById('term-fontsize');
    f.bracketed_paste_supported = true; // xterm.js handles DECSET 2004
    return f;
  });
}

async function wideChars(page) {
  // An emoji and a CJK character each take two cells in every modern
  // terminal (Unicode 11+ widths); the cursor must land after both.
  const m = 'WIDE_' + Date.now();
  await runCmd(page, "printf '" + m + " \\360\\237\\232\\200|\\344\\270\\255|\\n'", m);
  return page.evaluate((m) => {
    const b = _term.buffer.active;
    for (let i = b.length - 1; i >= 0; i--) {
      const l = b.getLine(i); const s = l.translateToString(true);
      if (s.startsWith(m)) {
        const start = m.length + 1;
        const rocket = l.getCell(start); const bar = l.getCell(start + 2);
        return { rocket_width: rocket && rocket.getWidth(), bar_after_rocket: bar && bar.getChars() === '|' };
      }
    }
    return null;
  }, m);
}

async function searchProbe(page) {
  return page.evaluate(() => {
    if (typeof _termSearch === 'undefined' || !_termSearch) return { available: false };
    const found = _termSearch.findPrevious('SCROLL_9000', { caseSensitive: true });
    return { available: true, found };
  });
}

async function sshHonesty(page) {
  // Type a host and Connect: the status must not claim a host the shell never reached.
  if (await page.locator('#term-disconnect-btn').isVisible()) await page.click('#term-disconnect-btn');
  await page.fill('#term-host', 'nobody@amux-bench.invalid');
  await page.click('#term-connect-btn');
  await page.waitForTimeout(2500);
  return page.evaluate(() => {
    const b = _term.buffer.active; let txt = '';
    for (let i = 0; i < b.length; i++) txt += b.getLine(i).translateToString(true) + '\n';
    return { status: document.getElementById('term-status-text').textContent,
      ssh_ran: /ssh[^\n]*amux-bench\.invalid|Could not resolve hostname/.test(txt) };
  });
}

async function reloadReattach(page) {
  const m = 'KEEP_' + Date.now();
  await runCmd(page, 'export AMUX_BENCH_MARK=' + m + '; echo set', 'set');
  await page.reload({ waitUntil: 'domcontentloaded', timeout: 300000 });
  await page.waitForFunction(() => typeof Terminal === 'function', null, { timeout: 30000 });
  await page.waitForTimeout(2500);
  const st = await page.evaluate(() => ({ term: !!_term, id: (typeof _termId !== "undefined" ? _termId : null) || null }));
  if (!st.term || !st.id) return { reattached: false, note: 'reload left the view on Connect; the shell and its state were dropped' };
  const r = await runCmd(page, 'echo GOT_$AMUX_BENCH_MARK', 'GOT_' + m, 8000).catch(() => null);
  return { reattached: !!r };
}

(async () => {
  const browser = await chromium.launch(GPU
    ? { channel: 'chromium', args: ['--js-flags=--expose-gc', '--enable-precise-memory-info', '--enable-gpu', '--use-angle=metal', '--ignore-gpu-blocklist'] }
    : { args: ['--js-flags=--expose-gc', '--enable-precise-memory-info'] });
  results.gpu = GPU;
  try {
    // ── Desktop ──
    const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1280, height: 800 } });
    const page = await ctx.newPage();
    const d = results.desktop;
    d.first_frame_ms = await openTerminal(page);
    await page.waitForTimeout(800);
    d.echo = await echoLatency(page, QUICK ? 50 : ROUNDS);
    if (!QUICK) d.burst = await burstOrder(page);
    d.heap_before_mb = await heapMb(page);
    d.scrollback_10k = await runCmd(page, 'seq -f "SCROLL_%g" 1 10000; echo SEQ_DONE', 'SEQ_DONE');
    await page.waitForTimeout(500);
    d.heap_after_10k_mb = await heapMb(page);
    d.heavy_5mb = await runCmd(page, "yes 'the quick brown fox jumps over the lazy dog 0123456789 ABCDEFGHIJ' | head -c 5000000; echo; echo HEAVY_DONE", 'HEAVY_DONE', 300000);
    d.heavy_5mb.mb_per_s = Math.round(5000 / d.heavy_5mb.ms * 100) / 100;
    if (QUICK) { d.scroll = await scrollSmooth(page); results.features = await features(page); await ctx.close(); throw QUICK_DONE; }
    d.color_256 = await runCmd(page, 'for i in $(seq 0 255); do printf "\\e[48;5;${i}m  "; done; printf "\\e[0m\\n"; for i in $(seq 0 4 255); do printf "\\e[48;2;${i};80;$((255-i))m "; done; printf "\\e[0m\\nCOLOR_DONE\\n"', 'COLOR_DONE');
    await runCmd(page, 'seq -f "SCROLL_%g" 1 10000 | tail -n 10000 >/dev/null; seq -f "SCROLL_%g" 8990 9010; echo FIND_READY', 'FIND_READY');
    d.scroll = await scrollSmooth(page);
    d.resize = await resizeCheck(page, ctx);
    d.wide = await wideChars(page);
    d.search = await searchProbe(page);
    results.features = await features(page);
    if (SHOTS) { fs.mkdirSync(SHOTS, { recursive: true }); await page.screenshot({ path: path.join(SHOTS, 'terminal-desktop.png') }); }
    d.reload = await reloadReattach(page);
    d.ssh = await sshHonesty(page);
    await ctx.close();

    // ── Phone ──
    const pctx = await browser.newContext({ ...devices['iPhone 13'], ignoreHTTPSErrors: true, defaultBrowserType: undefined });
    const pp = await pctx.newPage();
    const p = results.phone;
    p.first_frame_ms = await openTerminal(pp);
    await pp.waitForTimeout(800);
    p.echo = await echoLatency(pp, 10);
    p.layout = await pp.evaluate(() => {
      const c = document.getElementById('term-container').getBoundingClientRect();
      const keys = document.getElementById('term-keys');
      return { viewport_h: innerHeight, term_h: Math.round(c.height), term_share: Math.round(c.height / innerHeight * 100) / 100,
        cols: _term.cols, rows: _term.rows, key_bar: !!keys && getComputedStyle(keys).display !== 'none',
        doc_overflow_x: document.documentElement.scrollWidth > innerWidth + 1 };
    });
    if (SHOTS) await pp.screenshot({ path: path.join(SHOTS, 'terminal-phone.png') });
    await pctx.close();
  } catch (e) {
    if (e !== QUICK_DONE) throw e;
  } finally {
    await browser.close();
  }
  results.load_end = os.loadavg()[0];
  const s = JSON.stringify(results, null, 2);
  console.log(s);
  if (OUT) fs.writeFileSync(OUT, s);
})().catch(e => { console.error(e); process.exit(1); });
