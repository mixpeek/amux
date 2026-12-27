// Owner, 2026-11-30: "create a global tab for it called policies and have
// that be where they sit and they should be fully configurable". A rule made
// in the tab must change what the server does to a real request, for the
// caller it names and no one else, and the always-on rules must hold whatever
// the owner saves.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

type Page = import('@playwright/test').Page;

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._polLoad === 'function', { timeout: 20000 });
}
// A request from the page, optionally as a worker.
const call = (page: Page, method: string, path: string, body?: any, worker?: string) =>
  page.evaluate(async ([m, p, b, w]) => {
    const headers: Record<string, string> = { 'Content-Type': 'application/json' };
    if (w) headers['X-Amux-Session'] = w as string;
    const r = await fetch(p as string, { method: m as string, headers, body: b ? JSON.stringify(b) : undefined });
    let j: any = null; try { j = await r.json(); } catch (_) {}
    return { status: r.status, rule: j?.decision?.rule_id || null, error: j?.error || null };
  }, [method, path, body, worker] as const);

async function openTab(page: Page) {
  const tab = page.locator('#tab-policies');
  await tab.scrollIntoViewIfNeeded();
  await tab.click();
  await expect(page.locator('#policies-view')).toBeVisible();
  await expect(page.locator('#policies-body')).toContainText('Always on');
}
async function addRule(page: Page, f: { id: string; effect: string; why: string; principals?: string[]; primitives?: string[]; actions?: string[]; groups?: string }) {
  await page.getByRole('button', { name: '+ Rule' }).click();
  const box = page.locator('#modal-backdrop.open');
  await expect(box).toBeVisible();
  await box.locator('#pol-f-id').fill(f.id);
  await box.locator('#pol-f-effect').selectOption(f.effect);
  await box.locator('#pol-f-why').fill(f.why);
  for (const [field, vals] of [['principals', f.principals], ['primitives', f.primitives], ['actions', f.actions]] as const) {
    for (const v of vals || []) await box.locator(`.pol-checks[data-field="${field}"] input[value="${v}"]`).check();
  }
  if (f.groups) await box.locator('#pol-f-groups').fill(f.groups);
  await box.getByRole('button', { name: 'Add rule' }).click();
  await expect(page.locator(`.pol-rule[data-rule="${f.id}"]`)).toBeVisible();
}
async function save(page: Page) {
  await page.locator('#pol-save').click();
  await expect(page.locator('#pol-save')).toHaveText('Saved');
}

test('rules made in the Policies tab change what the server does, for whom they say', async ({ page }, info) => {
  await boot(page);
  const before = await page.evaluate(async () => (await (await fetch('/api/policy')).json()).policy);
  const stamp = `${info.project.name}-${Date.now()}`;
  const gtm = `e2e-pol-gtm-${stamp}`, other = `e2e-pol-eng-${stamp}`;
  expect((await call(page, 'POST', '/api/sessions', { name: gtm, dir: '/tmp', tags: ['gtm'] })).status).toBe(201);
  expect((await call(page, 'POST', '/api/sessions', { name: other, dir: '/tmp', tags: ['eng'] })).status).toBe(201);
  try {
    await openTab(page);
    // Every use case passes for the policy as installed.
    await expect(page.locator('.pol-case-sum')).toContainText(/(\d+) of \1 checks pass/, { timeout: 15000 });

    // 1. Only the owner changes schedules.
    await addRule(page, { id: 'no-worker-schedules', effect: 'deny', why: 'schedules are the owner\'s', principals: ['worker'], primitives: ['schedules'] });
    // 2. gtm may not delete board cards.
    await addRule(page, { id: 'gtm-no-card-delete', effect: 'deny', why: 'gtm keeps its history', groups: 'gtm', primitives: ['board'], actions: ['delete'] });
    await expect(page.locator('#pol-save')).toHaveText('Save');
    await expect(page.locator('.pol-rule[data-rule="gtm-no-card-delete"] .pol-sentence')).toHaveText('Refuse workers in gtm: delete on board');
    // The check runs on the unsaved draft too.
    await expect(page.locator('.pol-case-sum')).toContainText('for your unsaved changes', { timeout: 15000 });
    await save(page);
    await page.screenshot({ path: info.outputPath('policies.png'), fullPage: false });

    const sched = { title: 'e2e', command: 'true', schedule_expr: 'daily at 3am', kind: 'shell' };
    const w = await call(page, 'POST', '/api/schedules', sched, gtm);
    expect(w.status, 'a worker cannot create a schedule').toBe(403);
    expect(w.rule).toBe('no-worker-schedules');
    const o = await call(page, 'POST', '/api/schedules', { ...sched, title: 'e2e-owner-' + stamp });
    expect(o.rule, 'the owner is not covered by the rule').not.toBe('no-worker-schedules');
    expect(o.status).not.toBe(403);

    const d1 = await call(page, 'DELETE', '/api/board/E2E-NOPE-1', undefined, gtm);
    expect(d1.status, 'gtm cannot delete a card').toBe(403);
    expect(d1.rule).toBe('gtm-no-card-delete');
    const d2 = await call(page, 'DELETE', '/api/board/E2E-NOPE-1', undefined, other);
    // The board may refuse it for its own reasons (it is not this worker's
    // card); the policy must not.
    expect(d2.rule, 'a worker outside gtm is not covered').toBeNull();
    expect(d2.error).not.toBe('capability denied');

    // Switching a rule off (without deleting it) stops it applying.
    await page.locator('.pol-rule[data-rule="gtm-no-card-delete"] input[type=checkbox]').uncheck();
    await save(page);
    const d3 = await call(page, 'DELETE', '/api/board/E2E-NOPE-1', undefined, gtm);
    expect(d3.rule).toBeNull();
    expect(d3.error).not.toBe('capability denied');

    // No worker can rewrite the policy, whatever the rules say.
    const hijack = await call(page, 'PUT', '/api/policy', { version: 'x', default_effect: 'allow', rules: [] }, gtm);
    expect(hijack.status).toBe(403);
    expect(hijack.rule).toBe('builtin-policy-owner-only');

    // Try a request: the tab answers with the saved policy.
    await page.locator('#pol-try-who').selectOption('worker');
    await page.locator('#pol-try-prim').selectOption('schedules');
    await page.locator('#pol-try-action').selectOption('tool_use');
    await page.getByRole('button', { name: 'Check', exact: true }).last().click();
    await expect(page.locator('#pol-try-out')).toContainText('no-worker-schedules');
    // The tab keeps itself current; that never takes the question or its answer away.
    await page.evaluate(() => (window as any)._polRender());
    await expect(page.locator('#pol-try-out')).toContainText('no-worker-schedules');
    await expect(page.locator('#pol-try-prim')).toHaveValue('schedules');

    // Recently refused shows the refusals above.
    await page.locator('.pol-sec', { hasText: 'Recently refused' }).getByRole('button', { name: 'Refresh' }).click();
    await expect(page.locator('.pol-rec').first()).toContainText(gtm);

    // Deleting a rule removes it on save, and the worker can create schedules again.
    page.once('dialog', () => {});
    await page.locator('.pol-rule[data-rule="no-worker-schedules"]').getByRole('button', { name: 'Delete' }).click();
    await page.locator('#modal-backdrop.open').getByRole('button', { name: 'Delete' }).click();
    await save(page);
    expect((await call(page, 'POST', '/api/schedules', { ...sched, title: 'e2e-worker-' + stamp }, gtm)).rule).not.toBe('no-worker-schedules');
  } finally {
    await cleanup('restore the policy and delete the test workers', async () => {
      await call(page, 'PUT', '/api/policy', before);
      for (const n of [gtm, other]) await call(page, 'DELETE', '/api/sessions/' + encodeURIComponent(n));
      const all = await page.evaluate(async () => (await (await fetch('/api/schedules')).json()));
      for (const s of (Array.isArray(all) ? all : all.schedules || [])) if (String(s.title || '').includes(stamp)) await call(page, 'DELETE', '/api/schedules/' + s.id);
    }, info);
  }
});

test('on a phone the Policies bar is one row and the content keeps the screen', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'phone layout');
  await boot(page);
  await openTab(page);
  const bar = (await page.locator('.pol-bar:visible').boundingBox())!;
  expect(bar.height, 'one row of controls').toBeLessThanOrEqual(64);
  for (const b of await page.locator('.pol-bar:visible .btn:visible').all()) {
    const box = (await b.boundingBox())!;
    expect(Math.abs((box.y + box.height / 2) - (bar.y + bar.height / 2))).toBeLessThan(8);
    expect(box.height, 'touch target').toBeGreaterThanOrEqual(44);
  }
  const body = (await page.locator('#policies-body').boundingBox())!;
  expect(body.height, 'content keeps at least half the screen').toBeGreaterThan(page.viewportSize()!.height / 2);
  await page.screenshot({ path: info.outputPath('phone.png') });
});
