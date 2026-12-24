// Dictation through a lost and restored connection (owner, 2026-12-12: offline
// and spotty networks must lose nothing and duplicate nothing, and queued work
// must complete; and on a phone the mic is let go the moment a take ends, as
// Wispr Flow does, so what was playing resumes).
//
// The real recording path runs on a stand-in microphone (an oscillator), the
// browser goes offline with context.setOffline, and /api/dictate is answered
// here, keyed by the clip id the page sends: a clip it has seen is answered
// with the saved text, as the server does (dictation.rs clip_id, tested in
// tests/dictation_clip_replay.rs).
import { test, expect, allowUnusedRoute } from './fixtures';
import { standInRecorder } from './stand-in-recorder';
import type { Page, BrowserContext } from '@playwright/test';

type Seen = { clip: string; n: number };

async function boot(page: Page, opts: { loseFirstAnswer?: boolean } = {}) {
  const calls: Seen[] = [];
  const saved = new Map<string, string>();
  allowUnusedRoute(page, /\/api\/dictate\?.*/);
  await page.route(/\/api\/dictate\?.*/, async (r) => {
    const clip = new URL(r.request().url()).searchParams.get('clip') || '';
    const prior = calls.find(c => c.clip === clip);
    if (prior) prior.n++; else calls.push({ clip, n: 1 });
    if (clip && saved.has(clip)) return r.fulfill({ json: { id: 1, text: saved.get(clip), replayed: true } });
    const text = 'take ' + (saved.size + 1);
    saved.set(clip, text);
    // The server saved the take, and the answer never reached the phone.
    if (opts.loseFirstAnswer && saved.size === 1) return r.abort('connectionreset');
    return r.fulfill({ json: { id: saved.size, text } });
  });
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    // A microphone that always hears a tone, for the real MediaRecorder path.
    const w = window as any;
    w.__tracks = [];
    // On the prototype: WebKit ignores a plain assignment on the instance.
    Object.defineProperty(MediaDevices.prototype, 'getUserMedia', { configurable: true, value: async () => {
      const ctx = new AudioContext();
      const osc = ctx.createOscillator();
      const dst = ctx.createMediaStreamDestination();
      osc.connect(dst); osc.start();
      dst.stream.getTracks().forEach(t => w.__tracks.push(t));
      return dst.stream;
    } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._dictStartRec === 'function' && typeof (window as any)._dictOutbox === 'function');
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
  return { calls, saved };
}

async function take(page: Page, ctx: BrowserContext | null, ms = 2500) {
  await page.evaluate(() => (window as any)._dictStartRec());
  await page.waitForFunction(() => (globalThis as any).eval('_dictRecording') === true);
  if (ctx) { await page.waitForTimeout(ms / 2); await ctx.setOffline(true); await page.waitForTimeout(ms / 2); }
  else await page.waitForTimeout(ms);
  await page.evaluate(() => (window as any)._dictStopRec());
}

const outbox = (page: Page) => page.evaluate(async () =>
  ((await (window as any)._dictOutbox()) || []).map((x: any) => ({ id: x.id, state: x.state, text: x.text || '' })));

// An ephemeral WebKit context cannot store a Blob in IndexedDB (see
// dictation-outbox-sync.spec.ts), so the outbox cases run where it can.
const webkitGap = (browserName: string) => test.fixme(browserName === 'webkit', 'ephemeral WebKit contexts cannot store a Blob in IndexedDB');

test('a take with no network waits on the device and is sent once when the network is back', async ({ page, context, browserName }) => {
  webkitGap(browserName);
  const { calls } = await boot(page);
  await context.setOffline(true);
  await page.waitForFunction(() => (globalThis as any).eval('online') === false || !navigator.onLine);
  await take(page, null);
  await expect.poll(async () => (await outbox(page)).map(x => x.state)).toEqual(['offline']);
  expect(calls.length, 'nothing is sent while offline').toBe(0);
  await context.setOffline(false);
  await expect.poll(async () => (await outbox(page)).map(x => x.state), { timeout: 20000 }).toEqual(['done']);
  expect(calls.length).toBe(1);
  expect(calls[0].n, 'sent exactly once').toBe(1);
  expect(calls[0].clip, 'the upload names its clip').toMatch(/^d[a-z0-9]+$/);
});

// The page looks for a take lost to a reload 3 s after it loads. A take ending about then
// was filed by its own upload and again as a lost one, so it was sent and kept twice.
test('a take that ends as the page looks for a lost one is filed once', async ({ page, browserName }) => {
  webkitGap(browserName);
  const { calls } = await boot(page);
  await page.evaluate(() => (window as any)._dictStartRec());
  await expect.poll(() => page.evaluate(async () => { const g = globalThis as any; return (await g.eval('_recorderChunks')(g.eval('_dictTakeId'))).length; }), { timeout: 15000 }).toBeGreaterThanOrEqual(2);
  await page.evaluate(async () => { const w = window as any; w._dictStopRec(); await w._takesRecover(); });
  await expect.poll(async () => (await outbox(page)).map(x => x.state), { timeout: 20000 }).toEqual(['done']);
  expect(calls.map(c => c.n), 'one take, sent once').toEqual([1]);
});

test('a connection lost mid-take keeps the whole take and sends it once', async ({ page, context, browserName }) => {
  webkitGap(browserName);
  const { calls } = await boot(page);
  await take(page, context);
  // Kept on the device, not sent: offline, or failed when the send started first.
  await expect.poll(async () => (await outbox(page)).map(x => x.state).join()).toMatch(/^(offline|failed)$/);
  await context.setOffline(false);
  await page.evaluate(() => (window as any)._dictRetryAll());
  await expect.poll(async () => (await outbox(page)).map(x => x.state), { timeout: 20000 }).toEqual(['done']);
  expect(calls.map(c => c.n)).toEqual([1]);
});

test('an answer lost on the way back is resent under the same clip id and is not a second take', async ({ page, browserName }) => {
  webkitGap(browserName);
  const { calls, saved } = await boot(page, { loseFirstAnswer: true });
  await take(page, null);
  await expect.poll(async () => (await outbox(page)).map(x => x.state)).toEqual(['failed']);
  await page.evaluate(() => (window as any)._dictRetryAll());
  await expect.poll(async () => (await outbox(page)).map(x => x.state), { timeout: 20000 }).toEqual(['done']);
  expect(calls.length, 'one clip id across both sends').toBe(1);
  expect(calls[0].n).toBe(2);
  expect(saved.size, 'the server saved one take').toBe(1);
  expect((await outbox(page))[0].text).toBe('take 1');
});

// No stored clip is needed here, so it runs on WebKit too: ios-safari is the
// touch phone; desktop and the narrow mobile window have a mouse and keep the
// warm mic.
test('on a phone the mic is let go when the take ends; a desktop keeps it warm for the next take', async ({ page }, info) => {
  await standInRecorder(page);
  await boot(page);
  const phone = await page.evaluate(() => (window as any)._dictLetGoMic());
  expect(phone).toBe(info.project.name === 'ios-safari');
  await take(page, null, 1500);
  await expect.poll(() => page.evaluate(() => !!(globalThis as any).eval('_dictStream'))).toBe(!phone);
  const ended = await page.evaluate(() => (window as any).__tracks.map((t: MediaStreamTrack) => t.readyState));
  expect(ended.every((s: string) => s === (phone ? 'ended' : 'live')), JSON.stringify(ended)).toBe(true);
});
