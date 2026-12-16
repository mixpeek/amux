// The Models tab and /api/inference (owner, 2026-12-15; redesigned
// 2026-12-16): add a model, say where it may run, and run it on the server
// (Ollama), an OpenAI-compatible endpoint, or a device (an open amux window,
// the "runner").
//
// The model LIBRARY is the only fake: the pinned transformers.js URL is routed
// to a tiny module whose pipeline() answers deterministically, so CI does not
// download weights. The registry, the runner's registration, the server
// handing it a job over SSE, the Web Worker, the answer coming back through
// /api/inference/runners/result, the server's normalizer and the tab are the
// shipping code against the harness server.
import { test, expect, Page } from './fixtures';

const LIB = 'https://cdn.jsdelivr.net/npm/@huggingface/transformers@4.3.2';
const FAKE_LIB = `
export const env = {};
export async function pipeline(task, model) {
  if (task === 'zero-shot-classification') {
    return async (text, labels) => {
      const hit = labels.find(l => text.toLowerCase().includes(l.toLowerCase())) || labels[labels.length - 1];
      const rest = labels.filter(l => l !== hit);
      return { sequence: text, labels: [hit, ...rest], scores: [0.9, ...rest.map(() => 0.1 / rest.length)] };
    };
  }
  if (task === 'feature-extraction') return async () => ({ data: new Float32Array([0.25, -0.5, 0.125]), dims: [1, 3] });
  if (task === 'text-generation') return async (t) => [{ generated_text: 'echo: ' + t }];
  return async () => [{ label: 'POSITIVE', score: 0.8 }, { label: 'NEGATIVE', score: 0.2 }];
}
`;

async function api(page: Page, path: string, body?: any, method?: string): Promise<any> {
  return page.evaluate(async ([p, b, m]) => {
    const init: RequestInit = b || m ? { method: (m as string) || 'POST', headers: { 'Content-Type': 'application/json' }, body: b ? JSON.stringify(b) : undefined } : {};
    const r = await fetch(p as string, init);
    const j = await r.json();
    j.http = r.status;
    return j;
  }, [path, body, method] as const);
}

async function openModels(page: Page) {
  await page.context().route(LIB, route => route.fulfill({ contentType: 'application/javascript', body: FAKE_LIB }));
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_models_runner', '1');
    localStorage.setItem('amux_model_runner_id', 'browser-e2e' + Math.random().toString(36).slice(2, 6));
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._mdlInit === 'function');
  await page.evaluate(() => (window as any).switchView('models'));
  await expect(page.locator('#models-view')).toBeVisible();
  const me: string = await page.evaluate(() => (window as any)._mdlRunnerId());
  await expect.poll(async () => (await api(page, '/api/inference/runtimes')).runtimes.some((t: any) => t.id === me && t.available), { timeout: 20000 }).toBe(true);
  await page.evaluate(() => (window as any)._mdlLoad());
  return me;
}

test('Models: a registered model runs on this device through the API and the tab', async ({ page }) => {
  const me = await openModels(page);
  await expect(page.locator(`.mdl-target[data-mdl-target="${me}"]`)).toContainText('this device');

  // The registry lists the seeded defaults, each with where it may run now.
  const reg = await api(page, '/api/inference/models');
  expect(reg.measured).toBe(true);
  const zs = reg.models.find((m: any) => m.id === 'mobilebert-zero-shot');
  expect(zs.source).toBe('hf');
  expect(zs.runtimes.some((r: any) => r.id === me && r.available)).toBe(true);
  await expect(page.locator('.mdl-card[data-mdl-model="mobilebert-zero-shot"]')).toContainText('MobileBERT zero-shot');

  // By model id, by kind, and the old shape with no model.
  const byModel = await api(page, '/api/inference/run', { model: 'mobilebert-zero-shot', target: me, input: 'the heater is broken, negative vibes', labels: ['positive', 'negative'] });
  expect(byModel.ok, JSON.stringify(byModel)).toBe(true);
  expect(byModel.output.label).toBe('negative');
  expect(byModel.output.scores.negative).toBe(0.9);
  expect([byModel.target, byModel.kind, byModel.model, byModel.model_id]).toEqual([me, 'browser', 'Xenova/mobilebert-uncased-mnli', 'mobilebert-zero-shot']);
  const old = await api(page, '/api/inference/run', { target: me, task: 'classify', input: 'positive day', labels: ['positive', 'negative'] });
  expect(old.ok, JSON.stringify(old)).toBe(true);
  expect(old.output.label).toBe('positive');
  // A sentiment model's raw pipeline array is normalized to {label, scores}.
  const sst = await api(page, '/api/inference/run', { model: 'Xenova/distilbert-base-uncased-finetuned-sst-2-english', target: me, input: 'nice' });
  expect(sst.output).toEqual({ label: 'POSITIVE', scores: { POSITIVE: 0.8, NEGATIVE: 0.2 } });
  // Embeddings.
  const emb = await api(page, '/api/inference/run', { model: 'minilm-embeddings', target: me, input: 'hello' });
  expect(emb.output.dims).toBe(3);

  // The tab's own Run: labels and scores visible, never "undefined".
  await page.locator('#mdl-model').selectOption('mobilebert-zero-shot');
  await page.locator('#mdl-target').selectOption(me);
  await page.locator('#mdl-input').fill('I feel neutral about it');
  await page.locator('#mdl-run').click();
  const row = page.locator(`.mdl-result[data-mdl-result-target="${me}"]`).first();
  await expect(row).toHaveAttribute('data-mdl-ok', '1');
  await expect(row.locator('.mdl-result-label')).toHaveText('neutral');
  await expect(row.locator('.mdl-score')).toHaveCount(3);
  await expect(page.locator('#mdl-status')).toHaveText('Done.');
  await expect(page.locator('#mdl-results')).not.toContainText('undefined');

  // Embeddings in the tab: the labels field hides, the result says dimensions.
  await page.locator('#mdl-model').selectOption('minilm-embeddings');
  await expect(page.locator('#mdl-labels')).toBeHidden();
  await page.locator('#mdl-run').click();
  await expect(page.locator('.mdl-result[data-mdl-kind="embed"]').first()).toContainText('3 dimensions');

  // The runner reports what it has downloaded after it ran.
  await expect.poll(async () => {
    const t = await api(page, '/api/inference/runtimes');
    return (t.runtimes.find((r: any) => r.id === me) || {}).registered?.find((m: any) => m.id === 'minilm-embeddings')?.installed;
  }).toBe(true);
});

test('Models: add a model, limit where it runs, use it, remove it', async ({ page }, info) => {
  const me = await openModels(page);
  const name = 'E2E sentiment ' + info.project.name;
  const ref = 'e2e/sentiment-' + info.project.name;

  // Add through the dialog.
  await page.locator('#mdl-add').click();
  await page.locator('#mdlf-name').fill(name);
  await page.locator('#mdlf-source').selectOption('hf');
  await page.locator('#mdlf-ref').fill(ref);
  await page.locator('#mdlf-tasks input[value="classify"]').check();
  await page.locator(`#mdlf-where input[value="${me}"]`).check();
  await page.locator('#modal-btns .btn.primary').click();
  const card = page.locator('.mdl-card', { hasText: name });
  await expect(card).toBeVisible();
  const id = await card.getAttribute('data-mdl-model');
  expect(id).toBeTruthy();
  await expect(card).toContainText('this device');

  // It runs where it may, and nowhere else: a kind the window also is, but
  // not the runner it was limited to, is refused.
  const ok = await api(page, '/api/inference/run', { model: id, input: 'good' });
  expect(ok.ok, JSON.stringify(ok)).toBe(true);
  expect(ok.target).toBe(me);
  const patched = await api(page, `/api/inference/models/${id}`, { runs_on: ['mac'] }, 'PATCH');
  expect(patched.ok, JSON.stringify(patched)).toBe(true);
  const refused = await api(page, '/api/inference/run', { model: id, target: me, input: 'good' });
  expect([refused.http, refused.code]).toEqual([403, 'not_allowed_here']);

  // Remove through the card, with the shared confirmation.
  await page.evaluate(() => (window as any)._mdlLoad());
  await card.locator('.btn.danger').click();
  await page.locator('#modal-btns .btn.danger').click();
  await expect(card).toHaveCount(0);
  const gone = await api(page, '/api/inference/run', { model: id, input: 'good' });
  expect([gone.http, gone.code]).toEqual([404, 'unknown_model']);
});

test('Models: errors say what to do', async ({ page }) => {
  const me = await openModels(page);
  const none = await api(page, '/api/inference/run', { target: 'ios', task: 'classify', input: 'x', labels: ['a', 'b'] });
  expect(none.http).toBe(404);
  expect(none.error).toContain('Run models on this device');
  const unknown = await api(page, '/api/inference/run', { model: 'no-such-model', input: 'x' });
  expect([unknown.http, unknown.code]).toEqual([404, 'unknown_model']);
  expect(unknown.error).toContain('Add model');
  const wrong = await api(page, '/api/inference/run', { model: 'mobilebert-zero-shot', target: 'server', input: 'x', labels: ['a', 'b'] });
  expect([wrong.http, wrong.code]).toEqual([400, 'wrong_runtime']);
  const oneLabel = await api(page, '/api/inference/run', { model: 'mobilebert-zero-shot', target: me, task: 'classify', input: 'x', labels: ['a'] });
  expect(oneLabel.http).toBe(400);
  const bad = await api(page, '/api/inference/models', { name: 'x', source: 'ollama', ref: 'tiny:1b', tasks: ['generate'], runs_on: ['mac'] });
  expect(bad.http).toBe(400);
  expect(bad.error).toContain('runs on server');
  const t = await api(page, '/api/inference/runtimes');
  const server = t.runtimes.find((x: any) => x.id === 'server');
  expect(server.runtime).toBe('ollama');
  // Without Ollama the server says how to get it; with it, it lists models.
  if (!server.available) expect(server.why).toContain('ollama');
  else expect(Array.isArray(server.models)).toBe(true);
  // Turning the runner off takes this window out of the list.
  await page.locator('#mdl-runner').evaluate((cb: HTMLInputElement) => { cb.checked = false; cb.dispatchEvent(new Event('change')); });
  await expect.poll(async () => (await api(page, '/api/inference/runtimes')).runtimes.some((x: any) => x.id === me && x.available), { timeout: 20000 }).toBe(false);
});

test('Models: one row of controls, nothing wider than the screen', async ({ page }) => {
  await openModels(page);
  const box = await page.evaluate(() => {
    const bar = document.querySelector('.mdl-bar')!.getBoundingClientRect();
    const centre = (sel: string) => { const r = document.querySelector(sel)!.getBoundingClientRect(); return r.top + r.height / 2; };
    const view = document.querySelector('#models-view .mdl-wrap') as HTMLElement;
    const add = document.querySelector('#mdl-add')!.getBoundingClientRect();
    return { barH: bar.height, top: bar.top, bottom: bar.bottom, add: centre('#mdl-add'), toggle: centre('.mdl-toggle'),
      overflow: view.scrollWidth - view.clientWidth, addH: add.height, addW: add.width, w: window.innerWidth };
  });
  expect(box.barH).toBeLessThanOrEqual(56);
  for (const c of [box.add, box.toggle]) expect(c > box.top && c < box.bottom).toBe(true);
  expect(box.overflow).toBeLessThanOrEqual(0);
  if (box.w <= 600) expect(Math.min(box.addH, box.addW)).toBeGreaterThanOrEqual(44);
  // Every action on a model card fits its card.
  const cardOverflow = await page.evaluate(() => [...document.querySelectorAll('.mdl-card')].map(c => c.scrollWidth - c.clientWidth));
  expect(Math.max(0, ...cardOverflow)).toBeLessThanOrEqual(0);
});

// Owner's Mac, 2026-12-16: the app's main window and a second window share a
// runner id, the server kept one stream per id, and the two ended each other's
// stream 3,907 times in an hour. Jobs sent in a gap were never answered.
test('Models: two windows of one app stay connected, and either one answers', async ({ page }) => {
  const connects: string[] = [];
  page.context().on('request', r => { if (r.url().includes('/inference/runners/connect')) connects.push(r.url()); });
  const me = await openModels(page);
  const second = await page.context().newPage();
  await second.goto('/');
  await second.waitForFunction(() => typeof (window as any)._mdlRunnerId === 'function');
  expect(await second.evaluate(() => (window as any)._mdlRunnerId())).toBe(me);
  await expect.poll(() => connects.length, { timeout: 20000 }).toBe(2);
  // EventSource reconnects 3 s after its stream ends, so a loop shows here.
  await page.waitForTimeout(8000);
  expect(connects.length, 'each window connects once').toBe(2);
  const run = () => api(page, '/api/inference/run', { model: 'distilbert-sentiment', target: me, input: 'good' });
  const both = await run();
  expect(both.ok, JSON.stringify(both)).toBe(true);
  // The newest window closes; the first one, never reconnected, answers.
  await second.close();
  const one = await run();
  expect(one.ok, JSON.stringify(one)).toBe(true);
  expect(one.output.label).toBe('POSITIVE');
  expect(connects.length).toBe(2);
});
