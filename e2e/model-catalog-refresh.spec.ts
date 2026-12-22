// Owner, 2026-12-22: "Why hasn't opus 5.6 been added to the model drop down
// automatically? ... model list should always be pulling from live list across
// providers." The dashboard loaded /api/models once per page, so a PWA left
// open for days never offered a model released after it loaded. A list older
// than ten minutes is now fetched again on the next open, and a failed refresh
// keeps the list already on screen.
import { test, expect } from './fixtures';

const catalog = (ids: string[]) => ({
  measured: true, n_considered: ids.length, why_unmeasured: null,
  models: ids.map(id => ({ id, provider: 'claude', model_type: 'opus', worker_selectable: true })),
});

test('a model released after the page loaded appears once the list is ten minutes old', async ({ page }) => {
  let serve: 'first' | 'second' | 'fail' = 'first';
  let calls = 0;
  await page.route('**/api/models', route => {
    calls++;
    if (serve === 'fail') return route.fulfill({ status: 503, body: 'down' });
    return route.fulfill({ json: catalog(serve === 'first' ? ['claude-opus-e2e-1'] : ['claude-opus-e2e-1', 'claude-opus-e2e-2']) });
  });
  await page.goto('/');
  const ids = () => page.evaluate('_loadModelCatalog().then(m => m.map(x => x.id))') as Promise<string[]>;

  expect(await ids()).toEqual(['claude-opus-e2e-1']);
  const afterFirst = calls;

  // Inside ten minutes the loaded list is reused: no new request.
  serve = 'second';
  expect(await ids()).toEqual(['claude-opus-e2e-1']);
  expect(calls).toBe(afterFirst);

  // Older than ten minutes: fetched again, and the new model is offered.
  await page.evaluate('_modelCatalogAt = Date.now() - 11 * 60 * 1000');
  expect(await ids()).toEqual(['claude-opus-e2e-1', 'claude-opus-e2e-2']);
  expect(calls).toBe(afterFirst + 1);

  // A refresh that fails keeps the list already loaded instead of emptying the picker.
  serve = 'fail';
  await page.evaluate('_modelCatalogAt = Date.now() - 11 * 60 * 1000');
  expect(await ids()).toEqual(['claude-opus-e2e-1', 'claude-opus-e2e-2']);
});
