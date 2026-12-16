// The Models tab and /api/inference (owner, 2026-12-15): one API runs a model
// on the server (Ollama) or on a device (an open amux window, the "runner").
//
// The model LIBRARY is the only fake: the pinned transformers.js URL is routed
// to a tiny module whose pipeline() answers deterministically, so CI does not
// download 25 MB of weights. The runner's registration, the server handing it
// a job over SSE, the Web Worker, the answer coming back through
// /api/inference/runners/result and the tab are the shipping code against the
// harness server. Real weights on real devices: the hardware runs recorded in
// the commit that added this.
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
  return async () => [{ label: 'POSITIVE', score: 0.8 }, { label: 'NEGATIVE', score: 0.2 }];
}
`;

async function api(page: Page, path: string, body?: any): Promise<any> {
  return page.evaluate(async ([p, b]) => {
    const r = await fetch(p as string, b ? { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(b) } : undefined);
    const j = await r.json();
    j.http = r.status;
    return j;
  }, [path, body] as const);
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
}

test('Models: this window serves a classifier to the amux API', async ({ page }) => {
  await openModels(page);
  const me = await page.evaluate(() => (window as any)._mdlRunnerId());
  // The window registered itself as a runner.
  await expect.poll(async () => (await api(page, '/api/inference/targets')).targets.some((t: any) => t.id === me && t.available), { timeout: 20000 }).toBe(true);
  await expect(page.locator(`.mdl-target[data-mdl-target="${me}"]`)).toContainText('this device');

  // The API, by runner id and by kind.
  const byId = await api(page, '/api/inference/run', { target: me, task: 'classify', input: 'the heater is broken, negative vibes', labels: ['positive', 'negative'] });
  expect(byId.ok, JSON.stringify(byId)).toBe(true);
  expect(byId.output.label).toBe('negative');
  expect(byId.target).toBe(me);
  expect(byId.kind).toBe('browser');
  expect(byId.model).toBe('Xenova/mobilebert-uncased-mnli');
  const byKind = await api(page, '/api/inference/run', { target: 'browser', task: 'classify', input: 'positive day', labels: ['positive', 'negative'] });
  expect(byKind.ok).toBe(true);
  expect(byKind.output.label).toBe('positive');

  // A sentiment model with fixed labels.
  const sst = await api(page, '/api/inference/run', { target: me, model: 'Xenova/distilbert-base-uncased-finetuned-sst-2-english', task: 'classify', input: 'nice', labels: ['a', 'b'] });
  expect(sst.output.label).toBe('POSITIVE');

  // The tab's own Run goes through the same API.
  await page.evaluate(() => (window as any)._mdlLoadTargets());
  await page.locator('#mdl-target').selectOption(me);
  await page.locator('#mdl-input').fill('I feel neutral about it');
  await page.locator('#mdl-run').click();
  const row = page.locator(`.mdl-result[data-mdl-result-target="${me}"]`).first();
  await expect(row).toHaveAttribute('data-mdl-ok', '1');
  await expect(row.locator('.mdl-result-label')).toHaveText('neutral');
});

test('Models: errors say what to do', async ({ page }) => {
  await openModels(page);
  const none = await api(page, '/api/inference/run', { target: 'ios', task: 'classify', input: 'x', labels: ['a', 'b'] });
  expect(none.http).toBe(404);
  expect(none.error).toContain('Run models on this device');
  const oneLabel = await api(page, '/api/inference/run', { target: 'server', task: 'classify', input: 'x', labels: ['a'] });
  expect(oneLabel.http).toBe(400);
  const t = await api(page, '/api/inference/targets');
  const server = t.targets.find((x: any) => x.id === 'server');
  expect(server.runtime).toBe('ollama');
  // Without Ollama the server target says how to get it; with it, it lists models.
  if (!server.available) expect(server.why).toContain('ollama');
  else expect(Array.isArray(server.models)).toBe(true);
  // Turning the runner off takes this window out of the list.
  const me = await page.evaluate(() => (window as any)._mdlRunnerId());
  await expect.poll(async () => (await api(page, '/api/inference/targets')).targets.some((x: any) => x.id === me && x.available), { timeout: 20000 }).toBe(true);
  await page.locator('#mdl-runner').evaluate((cb: HTMLInputElement) => { cb.checked = false; cb.dispatchEvent(new Event('change')); });
  await expect.poll(async () => (await api(page, '/api/inference/targets')).targets.some((x: any) => x.id === me && x.available), { timeout: 20000 }).toBe(false);
});
