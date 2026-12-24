// Dictation in the Mac app (owner, 2026-11-16: "Improve the dictation flow
// test it e2e and clean it up and keep iterating until its as clean as
// wisperflow"). The app recognizes on device and talks to the page through
// webkit.messageHandlers.amuxDictation (desktop/amux-dictation.swift); here a
// stand-in records what the page asks and answers as the app does. The real
// app, end to end with on-device speech, is desktop/test/dictation-e2e.py.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';

test.describe.configure({ mode: 'serial' });

async function settle(page: Page, opts: { mic?: boolean } = {}): Promise<void> {
  await page.addInitScript(({ mic }) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('dict_native_ok', '1');   // an app that has answered this server before
    (window as any)._asked = [];
    (window as any).webkit = { messageHandlers: { amuxDictation: { postMessage: (m: any) => (window as any)._asked.push(m) } } };
    if (mic) {
      (window as any)._micAsked = 0;
      Object.defineProperty(MediaDevices.prototype, 'getUserMedia', { configurable: true, value: async () => {
        (window as any)._micAsked++;
        const ctx = new AudioContext(); const osc = ctx.createOscillator(); const dest = ctx.createMediaStreamDestination();
        osc.connect(dest); osc.start(); return dest.stream;
      } });
    }
  }, { mic: !!opts.mic });
  // The shortcuts are one server-wide setting other specs change; these tests need the defaults.
  await page.route(/\/api\/prefs\?key=hotkeys$/, (r) => r.request().method() === 'GET' ? r.fulfill({ json: { key: 'hotkeys', value: null } }) : r.fallback());
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._dictNativeEvent === 'function' && typeof (window as any).switchView === 'function');
  await page.evaluate(() => (window as any)._hkLoad());
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
}

// The save carries ?clip=<take>&session=, so match the path, not the bare URL.
const DICTATE = /\/api\/dictate(\?|$)/;
const asked = (page: Page) => page.evaluate(() => (window as any)._asked.map((m: any) => m.op));
const app = (page: Page, ev: object) => page.evaluate(e => (window as any)._dictNativeEvent(e), ev);

async function box(page: Page, value: string, caret: number) {
  await page.evaluate(([v, c]) => {
    const t = document.createElement('textarea');
    t.id = 'dict-box';
    t.style.cssText = 'position:fixed;top:120px;left:40px;width:300px;height:80px;z-index:99999';
    document.body.appendChild(t);
    t.value = v as string; t.focus(); t.setSelectionRange(c as number, c as number);
  }, [value, caret]);
  return page.locator('#dict-box');
}

test('holding 🌐 dictates into the box you are in, and letting go puts the words at the caret', async ({ page }) => {
  await settle(page);
  const input = await box(page, 'Notes:  end', 7);
  let posted: any = null;
  await page.route(DICTATE, async route => {
    posted = route.request().postDataJSON();
    await route.fulfill({ json: { id: 7, text: 'ship the mixpeek-research plan', engine: 'apple', words: 4 } });
  });

  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', { wispr: false }))).toBe('ran');
  const pop = page.locator('#dict-popup');
  await expect(pop).toHaveClass(/open/);
  await expect(pop).toHaveClass(/dict-ptt/);
  await expect(pop).toHaveClass(/dict-floating/);
  await expect(pop.locator('.dict-popup-btns')).toBeHidden();          // letting go ends it
  await expect(page.locator('#dict-popup-status')).toBeHidden();       // no words while it listens
  expect(await asked(page)).toEqual(['start']);

  // The app's levels move the bars, newest on the right.
  for (const v of [0.2, 0.9, 0.5]) await app(page, { type: 'level', v });
  const scales = await page.$$eval('#dict-wave .dict-bar', bs => bs.map(b => (b as HTMLElement).style.transform));
  expect(scales.slice(-3)).toEqual(['scaleY(0.2)', 'scaleY(0.9)', 'scaleY(0.5)']);

  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Release'))).toBe('released');
  expect(await asked(page)).toEqual(['start', 'stop']);
  await expect(pop).toHaveClass(/dict-busy/);

  await app(page, { type: 'done', text: 'ship the mix peak research plan', audio: 'AAAA', mime: 'audio/mp4', ms: 2100, finish_ms: 90 });
  // The server's names pass wins; the text goes in at the caret.
  await expect(input).toHaveValue('Notes: ship the mixpeek-research plan end');
  expect(await input.evaluate((t: HTMLTextAreaElement) => t.selectionStart)).toBe('Notes: ship the mixpeek-research plan'.length);
  await expect(pop).not.toHaveClass(/open/);
  expect(posted).toMatchObject({ text: 'ship the mix peak research plan', engine: 'apple', audio: 'AAAA', mime: 'audio/mp4', dur_ms: 2100 });

  // A release with no held take is nothing.
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Release'))).toBe('release_ignored');
});

test('the text still goes in when the server cannot be reached, and a selection is replaced', async ({ page }) => {
  await settle(page);
  const input = await box(page, 'say WRONG here', 4);
  await input.evaluate((t: HTMLTextAreaElement) => t.setSelectionRange(4, 9));
  await page.route(DICTATE, route => route.fulfill({ status: 500, json: { error: 'down' } }));
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  // Each take is started (after the saved settings are read) before the app answers it.
  const starts = async () => (await asked(page)).filter(op => op === 'start').length;
  await expect.poll(starts).toBe(1);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Release'));
  await app(page, { type: 'done', text: 'right', ms: 900, finish_ms: 40 });
  await expect(input).toHaveValue('say right here');

  // Words dictated before a word get a space after them.
  await input.evaluate((t: HTMLTextAreaElement) => { t.value = 'world'; t.setSelectionRange(0, 0); });
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  await expect.poll(starts).toBe(2);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Release'));
  await app(page, { type: 'done', text: 'Hello', ms: 900, finish_ms: 40 });
  await expect(input).toHaveValue('Hello world');
});

test('Esc throws a take away, and the app is told', async ({ page }) => {
  await settle(page);
  const input = await box(page, 'x', 1);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  const pop = page.locator('#dict-popup');
  await expect(pop).toHaveClass(/open/);
  await expect(pop).not.toHaveClass(/dict-ptt/);
  await expect(pop.getByRole('button', { name: 'Done' })).toBeVisible();   // hands-free: ✕ and ✓
  await page.keyboard.press('Escape');
  await expect(pop).not.toHaveClass(/open/);
  expect(await asked(page)).toEqual(['start', 'cancel']);
  await expect(input).toHaveValue('x');
});

test('a take that fails says why in the pill, then the pill goes', async ({ page }) => {
  await settle(page);
  await box(page, '', 0);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  // The app answers a take it was asked to start: the page reads the saved
  // dictation settings first, so an error sent before that start was
  // overwritten by it and the pill never closed.
  await expect.poll(() => asked(page)).toContain('start');
  await app(page, { type: 'error', why: 'The microphone is off for amux.' });
  await expect(page.locator('#dict-popup-status')).toHaveText('The microphone is off for amux.');
  await expect(page.locator('#dict-popup')).not.toHaveClass(/open/, { timeout: 6000 });
});

test('with Wispr Flow running, holding 🌐 is left to it and amux says so once', async ({ page }) => {
  await settle(page);
  await box(page, '', 0);
  for (const _ of [1, 2]) expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', { wispr: true }))).toBe('left_to_wispr');
  expect(await asked(page)).toEqual([]);
  await expect(page.locator('.toast', { hasText: 'Wispr Flow' })).toHaveCount(1);
  // 🌐🌐 still dictates with amux.
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', { wispr: true }))).toBe('ran');
  await expect.poll(() => asked(page)).toEqual(['start']);
  await page.evaluate(() => (window as any)._dictClosePopup(true));
});

test('when the app cannot dictate on device, the page records the take itself', async ({ page }) => {
  test.skip(!(await page.evaluate(() => 'MediaRecorder' in window)), 'this browser has no MediaRecorder');
  await settle(page, { mic: true });
  await box(page, '', 0);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  await app(page, { type: 'unavailable', why: 'the on-device speech model is downloading' });
  await expect.poll(() => page.evaluate(() => (window as any)._micAsked)).toBe(1);
  await expect.poll(() => page.evaluate(() => (globalThis as any).eval('_dictRecording && !_dictNative'))).toBe(true);
  // And the next take does not ask the app again straight away.
  await page.evaluate(() => (window as any)._dictClosePopup(true));
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  expect(await asked(page)).toEqual(['start']);
  await page.evaluate(() => (window as any)._dictClosePopup(true));
});

// Owner, 2026-11-17: "when I press the button that was used to invoke the
// dictation, that should close the dictation". The app sends a double tap as
// "Globe" then "Globe Globe": the tail of a stopping double tap starts nothing.
test('🌐 again finishes a take, a single tap included, and does not start another', async ({ page }) => {
  await settle(page);
  await box(page, 'x', 1);
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}))).toBe('ran');
  expect(await asked(page)).toEqual(['start']);
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe', {}))).toBe('stopped');
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}))).toBe('stop_tap_tail');
  expect(await asked(page)).toEqual(['start', 'stop']);
});

// Owner, 2026-12-23: "double click the globe on Mac and it keeps the dictation
// thing open". With a lone 🌐 bound to dictate as well, the first tap of 🌐🌐
// started the take and its "Globe Globe" tail stopped it 30 ms later.
test('🌐🌐 keeps the take open when a lone 🌐 is bound to dictate too', async ({ page }) => {
  await settle(page);
  await box(page, 'x', 1);
  await page.evaluate(() => (globalThis as any).eval(
    "_hkList.push({ id: 'hk-test-globe', action: 'dictate', type: 'keys', trigger: 'Globe', enabled: true, remove: true, indicator: false })"));
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe', {}))).toBe('ran');
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}))).toBe('start_tap_tail');
  expect(await asked(page)).toEqual(['start']);
  await expect(page.locator('#dict-popup')).toHaveClass(/open/);
  await page.waitForTimeout(700);
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe', {}))).toBe('stopped');
  expect(await asked(page)).toEqual(['start', 'stop']);
});

test('a start the app refuses as busy clears the pill and says why', async ({ page }) => {
  await settle(page);
  await box(page, '', 0);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  await app(page, { type: 'busy' });
  await expect(page.locator('#dict-popup-status')).toHaveText('Dictation is already running here');
  expect(await page.evaluate(() => (globalThis as any).eval('_dictRecording'))).toBe(false);
});

// Owner, 2026-12-11: "Both windows must be able to dictate, each into its own
// composer" (AF-1802; it replaces 2026-11-17's one take per client). Two pages
// of one app: the second starts its own take and the first keeps recording;
// each stop and cancel names its own take, so neither ends the other's.
test('two pages each dictate at once, and each stop names its own take', async ({ page, context }) => {
  await settle(page);
  await box(page, 'x', 1);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  expect(await asked(page)).toEqual(['start']);
  const other = await context.newPage();
  await settle(other);
  await box(other, 'y', 1);
  await other.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  expect(await asked(other)).toEqual(['start']);
  await page.waitForTimeout(300);
  expect(await asked(page)).toEqual(['start']);   // the first take was not stopped
  const takeOf = (p: Page) => p.evaluate(() => (window as any)._asked.filter((m: any) => m.op === 'start')[0].take);
  const [a, b] = [await takeOf(page), await takeOf(other)];
  expect(a).not.toEqual(b);
  expect(await other.evaluate(() => (window as any)._hkNativeKey('Globe', {}))).toBe('stopped');
  const stops = await other.evaluate(() => (window as any)._asked.filter((m: any) => m.op === 'stop'));
  expect(stops.map((m: any) => m.take)).toEqual([b]);
  expect(await page.evaluate(() => (globalThis as any).eval('_dictRecording'))).toBe(true);
  await other.close();
});

// The dictionary overrides the transcript even when the save is slow: the app
// applies it and sends the result beside the words (MSG-155286).
test('a slow save still gives the dictionary its say, and the take says it came from the Mac app', async ({ page }) => {
  await settle(page);
  const input = await box(page, '', 0);
  let posted: any = null;
  await page.route(DICTATE, async route => {
    posted = route.request().postDataJSON();
    await new Promise(r => setTimeout(r, 3000));
    await route.fulfill({ json: { id: 10, text: 'use PyTorch', engine: 'apple', words: 2 } }).catch(() => {});
  });
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  await expect.poll(async () => (await asked(page)).filter(op => op === 'start').length).toBe(1);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Release'));
  await app(page, { type: 'done', text: 'use pie torch', corrected: 'use PyTorch', audio: 'AAAA', mime: 'audio/mp4', ms: 1800, finish_ms: 30 });
  await expect(input).toHaveValue('use PyTorch');
  // The server gets what was heard, so history can show both.
  expect(posted).toMatchObject({ text: 'use pie torch', source: 'mac_app' });
});

// THE OWNER'S REPORT (2026-12-16): Mac takes were missing from both Dictation
// tabs. The save was aborted at 1.5 s with the audio still uploading (101
// "Fetch is aborted"), so the composer got the words and the history never
// did. A slow save must not hold up the composer and must not be cut off.
test('a slow save still finishes: the words go in at once and the take is kept', async ({ page }) => {
  await settle(page);
  const input = await box(page, '', 0);
  let finished = 0, url = '', body: any = null;
  await page.route(DICTATE, async route => {
    url = route.request().url(); body = route.request().postDataJSON();
    await new Promise(r => setTimeout(r, 3000));
    finished++;
    await route.fulfill({ json: { id: 9, text: 'slow but kept', engine: 'apple', words: 3 } }).catch(() => {});
  });
  const verdicts: string[] = [];
  page.on('request', r => { if (r.url().includes('/api/dictation/events')) { try { verdicts.push(r.postDataJSON().verdict); } catch (e) { /* not json */ } } });
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  await expect.poll(async () => (await asked(page)).filter(op => op === 'start').length).toBe(1);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Release'));
  const t0 = Date.now();
  await app(page, { type: 'done', text: 'slow but kept', audio: 'AAAA', mime: 'audio/mp4', ms: 1800, finish_ms: 30 });
  await expect(input).toHaveValue('slow but kept');
  expect(Date.now() - t0, 'the composer waits at most about 1.5 s').toBeLessThan(2800);
  await expect.poll(() => finished, { timeout: 8000 }).toBe(1);
  expect(url).toMatch(/clip=n[A-Za-z0-9_-]+/);
  expect(body).toMatchObject({ text: 'slow but kept', audio: 'AAAA' });
  // The page heard the answer, so the request was not cancelled on its side.
  await expect.poll(() => verdicts.includes('dict_native_saved_late'), { timeout: 5000 }).toBe(true);
  expect(verdicts).not.toContain('dict_native_save_failed');
});

// THE OWNER'S REPORT (2026-12-16 1:59 PM: "when I do the dictate, it doesn't
// work anymore; it should be like what Athena has"). The chosen microphone
// (a USB one) was connected and sent only silence: every take had peak 0 and
// ended "Heard nothing". Athena falls back to a microphone that is there; here
// a take that hears only silence on the chosen one restarts on the Mac's
// default within ~1.6 s and says so, and the silent one is passed over.
test('a chosen microphone that sends only silence is swapped for the default mid-take, with a note', async ({ page }) => {
  await settle(page);
  await page.evaluate(() => localStorage.setItem('amux_dict_mic', 'ATR2500x-USB Microphone'));
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  const starts = () => page.evaluate(() => (window as any)._asked.filter((m: any) => m.op === 'start'));
  await expect.poll(async () => (await starts()).length).toBe(1);
  expect((await starts())[0].input).toBe('ATR2500x-USB Microphone');
  for (let i = 0; i < 10; i++) await app(page, { type: 'level', v: 0 });
  await expect.poll(async () => (await starts()).length, { timeout: 4000 }).toBe(2);
  const ops = await page.evaluate(() => (window as any)._asked.map((m: any) => m.op));
  expect(ops).toContain('cancel');
  expect((await starts())[1].input, 'the second take uses the default microphone').toBe('');
  await expect(page.locator('#toast')).toContainText('sending no sound');
  // The dropped take's late answer does not end the new one.
  const first = (await starts())[0].take;
  await app(page, { type: 'done', take: first, text: '', ms: 1700 });
  expect(await page.evaluate(() => !!(window as any).eval('_dictRecording'))).toBe(true);
  // A microphone that hears you is never swapped.
  await page.evaluate(() => (window as any)._dictClosePopup(true));
  await page.evaluate(() => { (window as any).eval('_dictMicSilent = null'); localStorage.setItem('amux_dict_mic', 'Studio Mic'); (window as any)._asked.length = 0; });
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  await expect.poll(async () => (await starts()).length).toBe(1);
  for (const v of [0.2, 0.5, 0.3, 0.4, 0.6, 0.2, 0.3]) await app(page, { type: 'level', v });
  await page.waitForTimeout(2200);
  expect((await starts()).length, 'a microphone that hears you stays').toBe(1);
});

// Land review (2026-12-16): a silent microphone plugged in again is used
// again, and the note says so rather than "keeps using the default".
test('a silent microphone plugged back in is used again, and the note says so', async ({ page }) => {
  await settle(page);
  await page.evaluate(() => { localStorage.setItem('amux_dict_mic', 'ATR2500x-USB Microphone'); (window as any).eval("_dictMicSilent = { name: 'ATR2500x-USB Microphone', at: Date.now() }"); });
  expect(await page.evaluate(() => (window as any).eval('_dictMic()')), 'passed over while silent').toBe('');
  await page.evaluate(() => (window as any)._dictMicsChanged({ added: ['ATR2500x-USB Microphone'], removed: [], inputs: ['ATR2500x-USB Microphone', 'MacBook Microphone'], default: 'MacBook Microphone' }));
  await expect(page.locator('#toast')).toContainText('ATR2500x-USB Microphone connected. Dictation uses it.');
  expect(await page.evaluate(() => (window as any).eval('_dictMic()'))).toBe('ATR2500x-USB Microphone');
});

// Owner, 2026-12-19: "make sure that we are saving things as they come in,
// ensuring that if there is some kind of offline disconnect, we have
// everything stored". A Mac take whose save fails goes to this device's
// outbox, words and audio, and is sent when the server answers again.
test('a Mac take whose save fails is kept on this device and sent later with its words', async ({ page }) => {
  await settle(page);
  const input = await box(page, '', 0);
  await page.route(DICTATE, route => route.fulfill({ status: 503, json: { error: 'down' } }));
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  await expect.poll(async () => (await asked(page)).filter(op => op === 'start').length).toBe(1);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Release'));
  await app(page, { type: 'done', text: 'kept while offline', audio: 'AAAA', mime: 'audio/mp4', ms: 1800, finish_ms: 30 });
  await expect(input).toHaveValue('kept while offline');
  const queued = () => page.evaluate(async () => (await (window as any)._dictOutbox()).map((x: any) => ({ id: x.id, heard: x.heard, state: x.state, bytes: x.blob && x.blob.size })));
  await expect.poll(async () => (await queued()).length, { timeout: 10000 }).toBe(1);
  const [q] = await queued();
  expect(q).toMatchObject({ heard: 'kept while offline', bytes: 3 });
  expect(q.id).toMatch(/^n/);

  await page.unroute(DICTATE);
  let url = '', body: any = null;
  await page.route(DICTATE, async route => {
    url = route.request().url(); body = route.request().postDataJSON();
    await route.fulfill({ json: { id: 11, text: 'kept while offline', engine: 'apple', words: 3 } });
  });
  await page.evaluate(id => (window as any)._dictTrySend(id, false), q.id);
  await expect.poll(() => body && body.text, { timeout: 10000 }).toBe('kept while offline');
  expect(body).toMatchObject({ audio: 'AAAA', engine: 'apple', source: 'mac_app' });
  expect(url, 'the same clip id: a save that did land is answered, not stored twice').toContain('clip=' + q.id);
  await expect.poll(async () => (await queued()).filter((x: any) => x.state !== 'done').length).toBe(0);
});

test('a Mac take with sound but no words on device goes to the server to transcribe', async ({ page }) => {
  await settle(page);
  let ctype = '', size = -1;
  await page.route(DICTATE, async route => {
    ctype = route.request().headers()['content-type'] || '';
    size = (route.request().postDataBuffer() || Buffer.alloc(0)).length;
    await route.fulfill({ json: { id: 12, text: 'the server heard it', engine: 'whisper', words: 4 } });
  });
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}));
  await expect.poll(async () => (await asked(page)).filter(op => op === 'start').length).toBe(1);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Release'));
  await app(page, { type: 'done', text: '', audio: 'AAAAAAAA', mime: 'audio/mp4', ms: 1800, finish_ms: 30 });
  await expect.poll(() => size, { timeout: 10000 }).toBe(6);
  expect(ctype, 'the audio alone, for the server to transcribe').toContain('audio/mp4');
});
