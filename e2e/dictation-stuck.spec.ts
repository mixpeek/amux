// "dictation sometimes gets stuck" (owner, 2026-12-10, AF-1783). A window the
// Mac app opens with window.open shares its opener's WebKit configuration, so
// the app's dictation handler answered as the NEWEST window whichever page
// asked: the started event, the levels, 🌐 to stop it and the text all went
// to that window, and the page that started the take recorded forever.
// Measured 18:03:36Z: take tmxhv8hpab8dr started in one page, and its
// dict_native_started and dict_native_done arrived carrying the other page's
// old take id, tmxhv6zi0d9f1.
//
// Here two pages of one context stand in for the two windows, and a stand-in
// app sends every answer to the second page, as the app did.
import { test, expect, allowUnusedRoute } from './fixtures';
import { standInRecorder } from './stand-in-recorder';
import type { Page } from '@playwright/test';

async function settle(page: Page): Promise<void> {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('dict_native_ok', '1');
    (window as any)._asked = [];
    (window as any)._beacons = [];
    (window as any).webkit = { messageHandlers: { amuxDictation: { postMessage: (m: any) => (window as any)._asked.push(m) } } };
    const f = window.fetch.bind(window);
    window.fetch = (u: any, o: any) => {
      if (String(u).includes('/api/dictation/events') && o && o.body) { try { (window as any)._beacons.push(JSON.parse(o.body)); } catch {} }
      return f(u, o);
    };
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._dictNativeEvent === 'function' && typeof (window as any).switchView === 'function');
  await page.evaluate(() => (window as any)._hkLoad());
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
}

async function box(page: Page, value: string) {
  await page.evaluate((v) => {
    const t = document.createElement('textarea');
    t.id = 'dict-box';
    t.style.cssText = 'position:fixed;top:120px;left:40px;width:300px;height:80px;z-index:99999';
    document.body.appendChild(t);
    t.value = v; t.focus(); t.setSelectionRange(v.length, v.length);
  }, value);
  return page.locator('#dict-box');
}

const asked = (page: Page) => page.evaluate(() => (window as any)._asked.map((m: any) => m.op));
const app = (page: Page, ev: object) => page.evaluate(e => (window as any)._dictNativeEvent(e), ev);
const verdicts = (page: Page) => page.evaluate(() => (window as any)._beacons.map((b: any) => b.verdict));
const recording = (page: Page) => page.evaluate(() => (globalThis as any).eval('_dictRecording || !!_dictNative'));

test('the app answering the wrong window still finishes the take in the page that started it', async ({ page, context }) => {
  await route(page);
  await settle(page);
  const here = await box(page, 'A:');
  const other = await context.newPage();
  await route(other);
  await settle(other);
  const there = await box(other, 'B:');

  // 🌐🌐 in the first window starts one take, in that page only.
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}))).toBe('ran');
  expect(await asked(page)).toEqual(['start']);
  expect(await asked(other)).toEqual([]);

  // The app (old build: no take id on its answers) sends them to the newest
  // window, and the stopping 🌐 too, with the tail of its double tap.
  await app(other, { type: 'started', setup_ms: 400 });
  for (const v of [0.3, 0.8]) await app(other, { type: 'level', v });
  const stop = await other.evaluate(() => (window as any)._hkNativeKey('Globe', {}));
  await page.waitForTimeout(150);
  const tail = await other.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  await app(other, { type: 'done', text: 'hello there', audio: '', mime: 'audio/mp4', ms: 2000, finish_ms: 90 });

  // The page that started the take finishes it: no pill left recording.
  await expect.poll(() => recording(page), { message: 'the first window is still recording (the stuck pill)' }).toBe(false);
  await expect(page.locator('#dict-popup')).not.toHaveClass(/open/);
  await expect(here).toHaveValue('A: hello there');
  await expect(there).toHaveValue('B:');
  expect(await recording(other)).toBe(false);
  expect([stop, tail]).toEqual(['relayed', 'stop_tap_tail']);
  expect(await asked(page)).toEqual(['start', 'stop']);
  expect(await asked(other)).toEqual([]);
  await expect.poll(() => verdicts(other)).toContain('dict_native_event_rerouted');
  await expect.poll(() => verdicts(page)).toContain('dict_native_done');
  await other.close();
});

test('an answer tagged for another take is passed on, and one for this take is kept', async ({ page, context }) => {
  await route(page);
  await settle(page);
  const here = await box(page, '');
  const other = await context.newPage();
  await route(other);
  await settle(other);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  const take = await page.evaluate(() => (window as any)._asked[0].take);
  expect(take, 'the start names its take, for the app to echo').toMatch(/^t/);
  // A new app build tags each answer with the take; a stale page holding
  // nothing passes it on, and the owner takes it.
  await app(other, { type: 'started', take, setup_ms: 300 });
  await page.evaluate(() => (window as any)._dictStopRec());
  await app(other, { type: 'done', take, text: 'tagged words', audio: '', ms: 900, finish_ms: 40 });
  await expect(here).toHaveValue('tagged words');
  // An answer for a take this page does not hold is not used here.
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  await app(page, { type: 'done', take: 'tSOMEONE_ELSE', text: 'not mine', audio: '', ms: 900 });
  await expect(here).toHaveValue('tagged words');
  expect(await recording(page)).toBe(true);
  await page.evaluate(() => (window as any)._dictClosePopup(true));
  await other.close();
});

test('a take the app stops answering about ends itself and says dict_take_stuck', async ({ page }) => {
  await route(page);
  await settle(page);
  await box(page, 'x');
  await page.evaluate(() => { (globalThis as any).eval('_dictStuckMs = 1200'); });
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  const pop = page.locator('#dict-popup');
  await expect(pop).toHaveClass(/open/);
  // Nothing comes back from the app: no started, no levels.
  await expect(page.locator('#dict-popup-status')).toHaveText(/stopped answering/, { timeout: 6000 });
  expect(await recording(page)).toBe(false);
  expect(await asked(page)).toEqual(['start', 'cancel']);
  const stuck = await page.evaluate(() => (window as any)._beacons.find((b: any) => b.verdict === 'dict_take_stuck'));
  expect(stuck).toMatchObject({ path: 'native', reason: 'native_never_started', stopped: false });
  expect(stuck.ms).toBeGreaterThanOrEqual(1200);
  expect(stuck.take).toMatch(/^t/);
  expect(stuck.tab).toBeTruthy();
  await expect(pop).not.toHaveClass(/open/, { timeout: 6000 });

  // A take stopped and never given its text ends the same way.
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  await app(page, { type: 'started', setup_ms: 300 });
  await page.evaluate(() => (window as any)._hkNativeKey('Globe', {}));
  await expect.poll(() => page.evaluate(() => (window as any)._beacons.filter((b: any) => b.verdict === 'dict_take_stuck').map((b: any) => b.reason)),
    { timeout: 6000 }).toEqual(['native_never_started', 'native_never_finished']);
  await expect(page.locator('#dict-popup-status')).toHaveText(/never sent the text/);
});

test('a take the app keeps answering about is not ended by the watchdog', async ({ page }) => {
  await route(page);
  await settle(page);
  const input = await box(page, '');
  await page.evaluate(() => { (globalThis as any).eval('_dictStuckMs = 1200'); });
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  await app(page, { type: 'started', setup_ms: 300 });
  for (let i = 0; i < 12; i++) { await app(page, { type: 'level', v: 0 }); await page.waitForTimeout(250); }
  expect(await recording(page)).toBe(true);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe', {}));
  await app(page, { type: 'done', text: 'still here', audio: '', ms: 3000, finish_ms: 50 });
  await expect(input).toHaveValue('still here');
  expect(await verdicts(page)).not.toContain('dict_take_stuck');
});

// The phone PWA has no 🌐 and no app bridge: each tab records its own take
// with MediaRecorder. Two tabs tapping dictate each keep their own take
// (owner, 2026-12-11: "Both windows must be able to dictate, each into its
// own composer", AF-1802), and each closes its own without touching the other.
test('two tabs tapping dictate in a browser each keep their own take, none stuck', async ({ page, context }) => {
  await micStub(page);
  await route(page);
  await settle2(page);
  const other = await context.newPage();
  await micStub(other);
  await route(other);
  await settle2(other);
  await page.evaluate(() => (window as any)._dictOpenPopup());
  await expect.poll(() => recording(page)).toBe(true);
  await other.evaluate(() => (window as any)._dictOpenPopup());
  await expect.poll(() => recording(other)).toBe(true);
  await page.waitForTimeout(500);
  expect(await recording(page)).toBe(true);   // the first tab's take was not stopped
  expect(await verdicts(page)).not.toContain('dict_stopped_for_other_tab');
  await other.evaluate(() => (window as any)._dictClosePopup(true));
  await expect.poll(() => recording(other)).toBe(false);
  expect(await recording(page)).toBe(true);
  await page.evaluate(() => (window as any)._dictClosePopup(true));
  await expect.poll(() => recording(page)).toBe(false);
  await other.close();
});

async function route(page: Page) {
  await page.route('**/api/dictate', r => r.fulfill({ json: { error: 'offline in this test' } }));
  allowUnusedRoute(page, '**/api/dictate');   // a stuck take never reaches the names pass
}
async function micStub(page: Page) {
  await standInRecorder(page);
  await page.addInitScript(() => {
    Object.defineProperty(MediaDevices.prototype, 'getUserMedia', { configurable: true, value: async () => {
      const ctx = new AudioContext(); const osc = ctx.createOscillator(); const dest = ctx.createMediaStreamDestination();
      osc.connect(dest); osc.start(); return dest.stream;
    } });
  });
}
async function settle2(page: Page) {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('dict_native_ok', '1');
    (window as any)._beacons = [];
    const f = window.fetch.bind(window);
    window.fetch = (u: any, o: any) => {
      if (String(u).includes('/api/dictation/events') && o && o.body) { try { (window as any)._beacons.push(JSON.parse(o.body)); } catch {} }
      return f(u, o);
    };
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._dictOpenPopup === 'function' && typeof (window as any).switchView === 'function');
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
}
