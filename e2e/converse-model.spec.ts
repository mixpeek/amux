// Converse model picker and Test (owner, 2026-12-24: "make sure converse
// settings configurable i can change gpt realtime and test it").
//
// WHAT IS REAL: the dashboard, a registered worker, GET
// /api/converse/realtime-models on a server with no OPENAI_API_KEY (so it
// must fall back to the two known models and say why), PUT /api/scope writing
// the worker's env file, the knob reading it back, and the Test route
// answering "no key" honestly.
//
// WHAT IS STUBBED, and why: OpenAI. The config route is told OpenAI is
// available so the picker shows, the model list is replaced with an
// account's list, and the Test route answers once with a reply and once with
// OpenAI's out-of-credits refusal. Nothing leaves the machine.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';
import { cleanup as safeCleanup } from './teardown';

async function boot(page: Page, request: any, testInfo: any) {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any)._vxRender === 'function');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const uiToken = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const worker = `vxm-${testInfo.project.name}-${Date.now()}`;
  const created = await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } });
  expect(created.status(), 'create the worker').toBe(201);
  const cleanup = async () => {
    await safeCleanup('close peek', () => page.evaluate(() => (window as any).closePeek?.()));
    await safeCleanup('delete fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(worker)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiToken }, data: {} }));
  };
  return { auth, worker, cleanup };
}

test('Converse settings: pick the realtime model for this worker, it is saved on the server, and Test reports an answer or no credits in plain words', async ({ page, request }, testInfo) => {
  test.setTimeout(90_000);
  const { auth, worker, cleanup } = await boot(page, request, testInfo);
  await page.route('**/api/converse/config**', async r => {
    const d = await (await r.fetch()).json();
    d.engines.find((e: any) => e.id === 'openai').available = true;
    await r.fulfill({ json: d });
  });
  try {
    await page.evaluate(async () => { await (window as any).fetchSessions?.(); });
    await page.evaluate(name => (window as any).openPeek(name), worker);
    await page.locator('#peek-tab-converse').click();
    await page.locator('#vx-voice-btn').click();
    // The picker shows once the engine list says OpenAI; a loaded WebKit can take a while.
    const box = page.locator('#vx-model-box');
    await expect(box).toBeVisible({ timeout: 30_000 });

    // No key on this server: the two known models, and the reason.
    const model = page.locator('#vx-model');
    await expect.poll(() => model.locator('option').allTextContents(), { timeout: 30_000 }).toEqual(['gpt-live-1.2 (Live) (default)', 'gpt-realtime-2.1']);
    await expect(model).toHaveValue('gpt-live-1.2');
    await expect(page.locator('#vx-model-note')).toContainText('OPENAI_API_KEY is not set');
    await expect(page.locator('#vx-model-note')).toContainText('the default');

    // Choose it for this worker only: written to the worker's scope, read back by the knob.
    await page.locator('#vx-model-scope').selectOption('worker');
    await model.selectOption('gpt-realtime-2.1');
    await expect(page.locator('#vx-model-note')).toContainText('gpt-realtime-2.1 (set for this worker)');
    const scope = await request.get(`/api/scope?level=worker&name=${encodeURIComponent(worker)}`, { headers: auth });
    expect(JSON.stringify(await scope.json()), 'the worker scope names the key (values are never returned)').toContain('AMUX_CONVERSE_REALTIME_MODEL');
    const listed = await (await request.get(`/api/converse/realtime-models?worker=${encodeURIComponent(worker)}`, { headers: auth })).json();
    expect(listed.current).toMatchObject({ model: 'gpt-realtime-2.1', model_layer: 'worker' });

    // Test with no key: the real route says so.
    const result = page.locator('#vx-model-result');
    await page.locator('#vx-model-test').click();
    await expect(result).toContainText('has no API key on this server');

    // An account's list from OpenAI replaces the fallback.
    await page.route('**/api/converse/realtime-models**', r => r.fulfill({ json: {
      ok: true, measured: true, source: 'openai', age_s: 0, n_considered: 40,
      models: [{ id: 'gpt-live-1.2', live: true }, { id: 'gpt-realtime-2.1', live: false }, { id: 'gpt-realtime-mini', live: false }],
      transcribe_models: ['gpt-4o-mini-transcribe', 'gpt-4o-transcribe'],
      current: { model: 'gpt-realtime-2.1', model_layer: 'worker', model_listed: true, transcribe: 'gpt-4o-mini-transcribe', transcribe_layer: 'default' },
      defaults: { model: 'gpt-live-1.2', transcribe: 'gpt-4o-mini-transcribe' },
      keys: { model: 'AMUX_CONVERSE_REALTIME_MODEL', transcribe: 'AMUX_CONVERSE_TRANSCRIBE_MODEL' },
    } }));
    await page.evaluate(w => (window as any)._vxLoadModels(w, true), worker);
    await expect.poll(() => model.locator('option').count()).toBe(3);
    await expect(page.locator('#vx-model-note')).toContainText('3 realtime models from your OpenAI account');

    // Test: one answer, then OpenAI's out-of-credits refusal.
    const asked: any[] = [];
    let n = 0;
    await page.route('**/api/converse/realtime-test', async r => {
      asked.push(r.request().postDataJSON());
      n++;
      await r.fulfill({ json: n === 1
        ? { ok: true, outcome: 'answered', reply: 'OK', model: 'gpt-realtime-2.1', tested_model: 'gpt-realtime-2.1', ms: 1200, message: 'gpt-realtime-2.1 answered in 1.2 s.' }
        : { ok: false, outcome: 'refused', model: 'gpt-realtime-2.1', tested_model: 'gpt-realtime-2.1', ms: 900,
            reason: 'the reply failed: You exceeded your current quota, please check your plan and billing details. (insufficient_quota)',
            message: 'gpt-realtime-2.1 did not answer' } });
    });
    await page.locator('#vx-model-test').click();
    await expect(result).toHaveText('gpt-realtime-2.1 answered in 1.2 s.');
    await expect(result).toHaveClass(/vx-model-ok/);
    expect(asked[0]).toEqual({ model: 'gpt-realtime-2.1', worker });
    await page.locator('#vx-model-test').click();
    await expect(result).toContainText('OpenAI is out of credits. Add credits at platform.openai.com');
    await expect(result).toHaveClass(/vx-engine-err/);
    await page.screenshot({ path: testInfo.outputPath(`converse-model-${testInfo.project.name}.png`) });
  } finally {
    await cleanup();
  }
});
