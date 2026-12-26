// Settings > Voice picks a provider and a model for each use
// (owner, 2026-12-23: "We could also use models like 11 Labs, Gemini, GPT,
// etc., for dictation, for speech to text, and for converse, based off of which
// providers have which models available"). GET /api/transcription is stubbed
// here, so the picker is tested against a catalog with every state in it: a
// provider with models, one out of credits, one with no key, and a local model.
import { test, expect, Page } from './fixtures';

type Use = { provider: string; model: string; available: boolean; chain: { engine: string; model: string }[];
  chosen_unavailable?: string | null; why_unavailable?: string | null; own: boolean; choice: string };

function status(uses: Record<string, Use>) {
  return {
    engine: 'auto', setting: 'Settings > Voice', choices: ['auto', 'local', 'gemini', 'elevenlabs', 'openai'],
    gemini: { configured: true, source: 'server', model: 'gemini-2.5-flash' },
    dictate: { uses: { engine: 'gemini', available: true } }, recordings: { uses: { engine: 'gemini', available: true } },
    providers: [
      { id: 'local', label: 'Local model', configured: false, available: false, reason: 'no local engine on this server', models: [] },
      { id: 'gemini', label: 'Gemini', configured: true, available: true, default_model: 'gemini-2.5-flash',
        models: [{ id: 'gemini-2.5-flash', available: true, default: true }] },
      { id: 'elevenlabs', label: 'ElevenLabs', configured: true, available: true, default_model: 'scribe_v3',
        models: [{ id: 'scribe_v1', available: true, default: false }, { id: 'scribe_v2', available: true, default: false },
          { id: 'scribe_v3', available: true, default: true }] },
      { id: 'openai', label: 'OpenAI', configured: true, available: false, default_model: 'gpt-transcribe',
        reason: 'the OpenAI account is out of credits (seen in the last half hour; tried again after that)',
        models: [{ id: 'gpt-transcribe', available: false, default: true }, { id: 'whisper-1', available: false, default: false }] },
    ],
    uses,
    realtime: [{ id: 'gemini-live', label: 'Gemini Live', available: false, realtime: true, reason: 'not built yet' }],
  };
}

const auto = (): Use => ({ provider: 'auto', model: '', available: true, own: false, choice: 'auto',
  chain: [{ engine: 'gemini', model: 'gemini-2.5-flash' }, { engine: 'elevenlabs', model: 'scribe_v3' }] });

async function open(page: Page, posts: any[]) {
  const uses: Record<string, Use> = { dictate: auto(), recordings: auto(), converse: auto() };
  await page.route('**/api/transcription', async (route) => {
    const req = route.request();
    if (req.method() === 'POST') {
      const body = req.postDataJSON();
      posts.push(body);
      if (body.model === 'not-a-model') {
        await route.fulfill({ status: 400, contentType: 'application/json', body: JSON.stringify({ error: 'ElevenLabs does not offer not-a-model to this key' }) });
        return;
      }
      const model = body.model || (body.provider === 'elevenlabs' ? 'scribe_v3' : '');
      uses[body.use] = { provider: body.provider, model, available: true, own: true, choice: body.provider + (model ? ':' + model : ''),
        chain: [{ engine: body.provider, model }, { engine: 'gemini', model: 'gemini-2.5-flash' }],
        chosen_unavailable: body.provider === 'openai' ? 'the OpenAI account is out of credits' : null };
    }
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(status(uses)) });
  });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).toggleSettings === 'function');
  await page.evaluate(() => { (window as any).toggleSettings(); (window as any)._settingsTab('voice'); (document.getElementById('transcription-uses-fold') as HTMLDetailsElement).open = true; });
}

test('each use picks a provider and model; unavailable ones are disabled with the reason', async ({ page }) => {
  const posts: any[] = [];
  await open(page, posts);
  const dictate = page.locator('#transcription-use-dictate-provider');
  await dictate.scrollIntoViewIfNeeded();
  await expect(dictate).toBeVisible();
  await expect(dictate).toHaveValue('auto');
  for (const use of ['recordings', 'converse']) await expect(page.locator(`#transcription-use-${use}-provider`)).toBeAttached();
  // What Automatic runs, in order.
  await expect(page.locator('#transcription-use-dictate-status')).toHaveText('Runs Gemini gemini-2.5-flash, then ElevenLabs scribe_v3.');
  // A provider out of credits and one with no engine are offered disabled, and the list says why.
  await expect(dictate.locator('option[value="openai"]')).toHaveJSProperty('disabled', true);
  await expect(dictate.locator('option[value="openai"]')).toHaveText('OpenAI (unavailable)');
  await expect(dictate.locator('option[value="local"]')).toHaveJSProperty('disabled', true);
  await expect(dictate.locator('option[value="elevenlabs"]')).toHaveJSProperty('disabled', false);
  await expect(page.locator('.transcription-provider[data-provider="openai"]')).toContainText('the OpenAI account is out of credits');
  await expect(page.locator('.transcription-provider[data-provider="elevenlabs"]')).toContainText('scribe_v1, scribe_v2, scribe_v3');
  // Automatic has no model to pick.
  await expect(page.locator('#transcription-use-dictate-model')).toBeDisabled();

  // Pick ElevenLabs for Dictate: saved for that use only, at the provider's default.
  await dictate.selectOption('elevenlabs');
  await expect(page.getByText('Transcription for Dictate saved')).toBeVisible();
  expect(posts.at(-1)).toEqual({ use: 'dictate', provider: 'elevenlabs', model: '' });
  const model = page.locator('#transcription-use-dictate-model');
  await expect(model).toBeEnabled();
  await expect(model).toHaveValue('scribe_v3');
  await expect(model.locator('option')).toHaveText(['scribe_v1', 'scribe_v2', 'scribe_v3 (default)']);
  await expect(page.locator('#transcription-use-recordings-provider')).toHaveValue('auto');

  // Then a model.
  await model.selectOption('scribe_v1');
  await expect.poll(() => posts.at(-1)).toEqual({ use: 'dictate', provider: 'elevenlabs', model: 'scribe_v1' });
  await expect(page.locator('#transcription-use-dictate-status')).toHaveText('Runs ElevenLabs scribe_v1, then Gemini gemini-2.5-flash.');
});

test('a refused save says why, and a chosen engine that is out of credits says what runs instead', async ({ page }) => {
  const posts: any[] = [];
  await open(page, posts);
  const conv = page.locator('#transcription-use-converse-provider');
  await conv.scrollIntoViewIfNeeded();
  await conv.selectOption('elevenlabs');
  await expect.poll(() => posts.length).toBe(1);
  // The server refuses a model the provider does not offer; the toast carries its words.
  await page.evaluate(() => {
    const s = document.getElementById('transcription-use-converse-model') as HTMLSelectElement;
    s.insertAdjacentHTML('beforeend', '<option value="not-a-model">not-a-model</option>');
    s.value = 'not-a-model';
    s.dispatchEvent(new Event('change'));
  });
  await expect(page.getByText('Transcription not saved: ElevenLabs does not offer not-a-model to this key')).toBeVisible();
  // The setting as saved elsewhere (another device) shows its warning.
  await page.evaluate(async () => {
    const s = document.getElementById('transcription-use-recordings-provider') as HTMLSelectElement;
    const o = s.querySelector('option[value="openai"]') as HTMLOptionElement;
    o.disabled = false;
    s.value = 'openai';
    s.dispatchEvent(new Event('change'));
  });
  await expect(page.locator('.transcription-use[data-use="recordings"] .transcription-use-warn'))
    .toHaveText('the OpenAI account is out of credits. The next engine with a key is used.');
  // Nothing overflows the panel on a phone.
  const overflow = await page.locator('#transcription-uses').evaluate((el) => el.scrollWidth - el.clientWidth);
  expect(overflow).toBeLessThanOrEqual(1);
});
