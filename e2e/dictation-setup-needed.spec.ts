// 2026-12-24, the sandbox: Google refused its Gemini key, a proxy put an HTML page in place of the
// reason, and the page said "Unexpected token '<'" and sent one take 173 times. The Mac app also
// ignored every server but its first, so its takes there recorded nothing and said nothing.
// (owner: "There should've been clear errors everything should be self-serviceable")
import { test, expect, Page } from './fixtures';

const REFUSED = { error: "Gemini refused this server's API key, so recordings cannot be turned into text.", code: 'bad_key', setup: true,
  fix: 'Add a working Gemini key, or pick another engine, in Dictation settings.' };
const DICTATE = /\/api\/dictate\?.*/;
const ev = (page: Page, code: string) => page.evaluate(c => (globalThis as any).eval(c), code);

async function boot(page: Page, native = false) {
  await page.addInitScript(({ native }) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    (window as any)._asked = [];
    if (native) (window as any).webkit = { messageHandlers: { amuxDictation: { postMessage: (m: any) => (window as any)._asked.push(m.op) } } };
    (window as any)._mic = 0;
    Object.defineProperty(MediaDevices.prototype, 'getUserMedia', { configurable: true, value: async () => {
      (window as any)._mic++;
      const ctx = new AudioContext(); const osc = ctx.createOscillator(); const dest = ctx.createMediaStreamDestination();
      osc.connect(dest); osc.start(); return dest.stream;
    } });
  }, { native });
  await page.goto('/');
  await page.waitForFunction(() => (globalThis as any).eval('typeof _dictNeedsSetup') === 'function' && (globalThis as any).eval('typeof _idb') === 'object');
  await ev(page, '_dictFlushing = Date.now()');
}
const add = (page: Page) => page.evaluate(() => (globalThis as any).eval('_dictOutboxAdd')(new Blob([new Uint8Array(4000).fill(5)], { type: 'audio/webm' }), 'audio/webm', 4000));
const rows = (page: Page) => page.evaluate(async () => ((await (globalThis as any).eval('_idb').get('dict_pending')) || []).map((r: any) => ({ state: r.state, error: r.error })));

test('a refused key is said once, kept, fixed in settings, and the take then goes', async ({ page }) => {
  await boot(page);
  let keyOk = false, sent = 0;
  await page.route(DICTATE, r => { sent++; return keyOk ? r.fulfill({ json: { id: 1, text: 'hello there', engine: 'gemini' } }) : r.fulfill({ status: 424, json: REFUSED }); });
  await page.route('**/api/dictation/config', r => {
    if (r.request().method() === 'GET') return r.fulfill({ json: { configured: true, source: keyOk ? 'byo' : 'server', model: 'gemini-2.5-flash', local: false, local_model: '', engine: 'gemini',
      ...(keyOk ? {} : { key_error: 'Gemini refused the API key (GOOGLE_API_KEY)', key_code: 'bad_key' }) } });
    if (r.request().postDataJSON().key === 'bad') return r.fulfill({ status: 422, json: { error: 'Google refused this key. Copy it again from aistudio.google.com/apikey.', code: 'bad_key' } });
    keyOk = true;
    return r.fulfill({ json: { ok: true, configured: true, source: 'byo' } });
  });
  await page.route('**/api/transcription', r => r.fulfill({ json: { engine: 'auto', gemini: { configured: true, model: 'gemini-2.5-flash', source: 'server' }, openai: { configured: false, last: { measured: false } },
    dictate: { local: { available: false, why: 'no Whisper model' }, uses: { available: true, engine: 'gemini' } } } }));
  const id = await add(page);
  expect(await page.evaluate(i => (globalThis as any).eval('_dictTrySend')(i, true), id)).toBeNull();
  expect(await rows(page)).toEqual([{ state: 'setup', error: REFUSED.error + ' ' + REFUSED.fix }]);
  expect(await page.evaluate(async () => (await (globalThis as any).eval('_dictSyncClips')(false)).length), 'nothing retries it on its own').toBe(0);
  const html = await page.evaluate(async () => (globalThis as any).eval('_dictOutboxHTML')(await (globalThis as any).eval('_dictOutbox')()));
  expect(html).toContain('Waiting for setup');
  expect(html).toContain('_dictFixSetup()');

  await ev(page, '_dictFixSetup()');
  await expect(page.locator('#dict-key-refused')).toContainText('Nothing can transcribe: Gemini refused the API key');
  const key = page.locator('#dict-key-input');
  await expect(key).toBeInViewport();
  await key.fill('bad');
  await key.locator('xpath=following-sibling::button[1]').click();
  await expect(page.locator('#dict-key-note')).toContainText('Not saved. Google refused this key.');
  expect(sent).toBe(1);
  await key.fill('good');
  await key.locator('xpath=following-sibling::button[1]').click();
  await expect.poll(() => rows(page).then(r => r.map(x => x.state))).toEqual(['done']);
  await expect(page.locator('#dict-key-refused')).toHaveCount(0);
});

test('a recording this device could not store waits in the page and goes once the key works', async ({ page }) => {
  await boot(page);
  let keyOk = false;
  const clips: string[] = [];
  await page.route(DICTATE, r => { clips.push(new URL(r.request().url()).searchParams.get('clip')!);
    return keyOk ? r.fulfill({ json: { id: 3, text: 'kept in memory', engine: 'gemini' } }) : r.fulfill({ status: 424, json: REFUSED }); });
  const send = () => page.evaluate(() => (globalThis as any).eval('_dictSendDirect')(new Blob([new Uint8Array(4000).fill(5)], { type: 'audio/webm' }), 'audio/webm', 4000));
  expect(await send()).toBeNull();
  await expect(page.locator('#dict-popup-status')).toContainText('kept until you close this page');
  await ev(page, '_dictSendWaiting()');
  expect(await ev(page, '!!_dictUnsaved'), 'still refused, still kept').toBe(true);
  keyOk = true;
  await ev(page, '_dictSendWaiting()');
  await expect(page.locator('#toast')).toContainText('waiting recording is now text');
  expect(await ev(page, '_dictUnsaved')).toBeNull();
  expect(new Set(clips).size, 'one take, one clip id').toBe(1);
});

test('a proxy page in place of the answer is named, not shown as a parse error', async ({ page }) => {
  await boot(page);
  await page.route(DICTATE, r => r.fulfill({ status: 502, contentType: 'text/html', body: '<!DOCTYPE html><title>Bad gateway</title>' }));
  const id = await add(page);
  await page.evaluate(i => (globalThis as any).eval('_dictTrySend')(i, true), id);
  const [r] = await rows(page);
  expect(r.state).toBe('failed');
  expect(r.error).toBe('amux did not answer (HTTP 502 from the address in front of it)');
});

test('a Mac app that never answers this server hands the take to the page', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the Mac app is a desktop window');
  await boot(page, true);
  await ev(page, "_dictStuckMs = 1200; _dictNativeStart(_dictNativeBridge())");
  await expect.poll(() => page.evaluate(() => (window as any)._mic), { timeout: 10_000 }).toBeGreaterThan(0);
  expect(await page.evaluate(() => (window as any)._asked)).toEqual(['start', 'cancel']);
  expect(await ev(page, '_dictNativeBridge()'), 'the next take starts in the page').toBeNull();
  await ev(page, '_dictClosePopup(true)');
  // It answers after all: the app takes the next one.
  await ev(page, "_dictNativeEvent({ type: 'started', take: 'tlate', setup_ms: 9000 })");
  expect(await ev(page, '!!_dictNativeBridge()')).toBe(true);
});
