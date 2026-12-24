// GPT speech to text for dictation, configured in the Dictation tab (owner,
// 2026-12-22: "set up GPT latest speech to text model for dictation", "This
// should all be configurable in the dictation tab", "The double click globe
// thing should work and be configurable in hotkeys", and the
// "CADefaultDeviceAggregate-89111-3 connected" toasts).
//
// The engine choice is one server value (POST /api/transcription), so writing
// it runs on desktop only; the layout and the Mac rows read stand-ins and run
// on every project.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';
import { cleanup } from './teardown';

async function settle(page: Page, mac = false): Promise<void> {
  await page.addInitScript((mac) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    (window as any)._macSent = [];
    if (mac) {
      // The Mac app's bridges: dictation and This Mac's settings.
      (window as any).webkit = { messageHandlers: {
        amuxDictation: { postMessage: () => {} },
        amuxSettings: { postMessage: (m: any) => (window as any)._macSent.push(m) },
      } };
    }
  }, mac);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any)._dictEngineSet === 'function');
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
}

// The shortcuts are one server-wide setting. A test that changed it switched 🌐🌐 off for the
// specs running beside it, so this page keeps its own copy.
async function ownHotkeys(page: Page): Promise<void> {
  let value: string | null = null;
  await page.route(/\/api\/prefs(\?key=hotkeys)?$/, (r) => {
    const q = r.request();
    if (q.method() === 'GET' && q.url().includes('key=hotkeys')) return r.fulfill({ json: { key: 'hotkeys', value } });
    if (q.method() === 'POST' && q.postDataJSON()?.key === 'hotkeys') { value = q.postDataJSON().value; return r.fulfill({ json: { ok: true } }); }
    return r.fallback();
  });
}

async function openSettings(page: Page) {
  await page.evaluate(() => { (window as any).openPeek('dict-worker'); (window as any).setPeekTab('dictation'); });
  await page.locator('#dict-open-settings').click();
  await expect(page.locator('#dictation-view')).toBeVisible();
  await expect(page.locator('#dict-engine')).toBeVisible();
}

const OPENAI_FAILING = {
  engine: 'openai', choices: ['auto', 'local', 'gemini', 'openai'],
  gemini: { configured: true, source: 'server', model: 'gemini-2.5-flash' },
  openai: { configured: true, model: 'gpt-transcribe', last: { measured: true, ok: false, at: 1, error: 'the OpenAI account is out of credits' } },
  dictate: { uses: { engine: 'openai', available: true, model: 'gpt-transcribe', fallback: { engine: 'gemini', available: true } }, local: { available: false, why: 'no whisper' } },
  recordings: { uses: { engine: 'gemini', available: true }, local: { available: false } },
};

// The Dictation tab sets the Dictate use's provider (api/stt.rs), a value
// transcription-settings.spec.ts also writes, and the two specs run at once on
// one server: this one answers /api/transcription itself, so it reads and
// writes only its own value.
test('the engine is chosen in the Dictation tab, and OpenAI is one of them', async ({ page }) => {
  let engine = 'auto';
  const posted: unknown[] = [];
  const state = () => ({ ...OPENAI_FAILING, engine,
    openai: { configured: true, model: 'gpt-transcribe' },
    dictate: { ...OPENAI_FAILING.dictate, uses: { ...OPENAI_FAILING.dictate.uses, engine: engine === 'auto' ? 'gemini' : engine } } });
  await page.route('**/api/transcription', async (r) => {
    if (r.request().method() === 'POST') {
      const body = r.request().postDataJSON();
      posted.push(body);
      engine = body.provider;
    }
    await r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(state()) });
  });
  await settle(page);
  await openSettings(page);
  const sel = page.locator('#dict-engine');
  await expect(sel.locator('option')).toHaveText(['Gemini', 'GPT (OpenAI)', 'ElevenLabs', 'Local model', 'Automatic']);
  await expect(sel).toHaveValue('auto');
  await sel.selectOption('openai');
  await expect.poll(() => posted).toEqual([{ use: 'dictate', provider: 'openai' }]);
  await expect(page.locator('#dict-engine')).toHaveValue('openai');
  await sel.selectOption('gemini');
  await expect.poll(() => posted.length).toBe(2);
  expect(posted[1]).toEqual({ use: 'dictate', provider: 'gemini' });
  await expect(page.locator('#dict-engine')).toHaveValue('gemini');
  // The Mac app sends the take to Gemini first too, and the row says so.
  await expect(page.locator('#dict-engine-mac')).toContainText('Gemini hears the take');
  // Settings > Connect > Transcription offers the same choice.
  await expect(page.locator('#transcription-engine option[value="openai"]')).toHaveCount(1);
});

test('a failing OpenAI key says why beside the engine, and the Mac line says OpenAI', async ({ page }) => {
  await page.route('**/api/transcription', (r) => r.request().method() === 'GET'
    ? r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(OPENAI_FAILING) }) : r.continue());
  await settle(page);
  await openSettings(page);
  await expect(page.locator('#dict-engine')).toHaveValue('openai');
  await expect(page.locator('#dict-engine-openai-error')).toHaveText('Last take fell back: the OpenAI account is out of credits');
  await expect(page.locator('#dict-engine-fallback')).toContainText('when OpenAI cannot answer');
  await expect(page.locator('#dict-engine-mac')).toContainText('OpenAI hears the take');
  // Fits the screen it is on: the picker never runs past the right edge.
  const vw = page.viewportSize()!.width;
  const box = (await page.locator('#dict-engine').boundingBox())!;
  expect(box.x + box.width).toBeLessThanOrEqual(vw);
});

test('CoreAudio aggregate devices never make a microphone toast', async ({ page }) => {
  await settle(page, true);
  await page.evaluate(() => (window as any)._dictMicsChanged({
    added: ['CADefaultDeviceAggregate-89111-3'], removed: ['CADefaultDeviceAggregate-89111-1'],
    inputs: ['MacBook Pro Microphone', 'CADefaultDeviceAggregate-89111-3'], default: 'MacBook Pro Microphone' }));
  await page.waitForTimeout(300);
  await expect(page.locator('#toast')).not.toContainText('Aggregate');
  // A real microphone among them is still announced, without the aggregate.
  await page.evaluate(() => (window as any)._dictMicsChanged({
    added: ['CADefaultDeviceAggregate-89111-4', 'Shure MV7'], removed: [],
    inputs: ['MacBook Pro Microphone', 'Shure MV7'], default: 'MacBook Pro Microphone' }));
  await expect(page.locator('#toast')).toContainText('Shure MV7 connected');
  await expect(page.locator('#toast')).not.toContainText('Aggregate');
});

test('in the Mac app, the Dictation tab has the keys for dictating in any app, and double tap is the Hotkeys rule', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'a Mac app tab; covered by desktop');
  await ownHotkeys(page);
  await settle(page, true);
  await page.evaluate(() => (window as any)._macSettingsState({ dictation: {
    holdKey: 'fn', holdKeys: [{ id: 'fn', label: 'fn (🌐)' }, { id: 'right-option', label: 'Right Option (⌥)' }],
    toggleChord: '', toggleShown: '', chordNote: '', muteOutput: false, fnOwner: '', doubleTap: true, macDictation: false, pressEnter: false } }));
  await openSettings(page);
  await expect(page.locator('#dict-mac-hold')).toHaveValue('fn');
  await expect(page.locator('#dict-mac-double')).toBeChecked();
  // The page told the app what the Hotkeys rule says at load.
  await expect.poll(() => page.evaluate(() => (window as any)._macSent.some((m: any) => m.action === 'dictation' && m.name === 'doubleTap'))).toBe(true);

  await page.evaluate(() => { (window as any)._macSent.length = 0; });
  // The switch hides its checkbox behind the track: click what a person clicks.
  await page.locator('label.theme-toggle:has(#dict-mac-double)').click();
  await expect(page.locator('#dict-mac-double')).not.toBeChecked();
  await expect.poll(() => page.evaluate(() => (window as any)._macSent.find((m: any) => m.name === 'doubleTap')?.value)).toBe(false);
  const rule = await page.evaluate(async () => JSON.parse((await (await fetch('/api/prefs?key=hotkeys', { headers: (window as any)._authHeaders() })).json()).value)
    .find((h: any) => h.id === 'hk-dictate-globe'));
  expect(rule).toMatchObject({ trigger: 'Globe Globe', enabled: false });

  await page.locator('label.theme-toggle:has(#dict-mac-enter)').click();
  await expect.poll(() => page.evaluate(() => (window as any)._macSent.find((m: any) => m.name === 'pressEnter')?.value)).toBe(true);

  // Choosing the hold key here goes to the app, as in Settings > This Mac.
  await page.locator('#dict-mac-hold').selectOption('right-option');
  await expect.poll(() => page.evaluate(() => (window as any)._macSent.some((m: any) => m.name === 'holdKey' && m.value === 'right-option'))).toBe(true);
});
