// Owner, 2026-11-28: closing "Describe what you want" kept the description but
// threw away the defaults and constraints. The form now remembers its last
// state (preset, every field, the save-as-preset choice, whether the section
// was open, the attachments) until a worker exists, and the title row has a
// Clear button. Owner, 2026-11-29: Clear takes every value out, the preset
// back to None and the groups emptied, including the open tab's group.
import { test, expect, Page, allowUnusedRoute } from './fixtures';

async function boot(page: Page, creates: any[]) {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    for (const k of ['amux_outcome_draft', 'amux_outcome_form', 'amux_outcome_defaults', 'amux_outcome_presets', 'amux_outcome_history']) localStorage.removeItem(k);
  });
  await page.route('**/api/sessions', async route => {
    if (route.request().method() !== 'POST') return route.fallback();
    creates.push(route.request().postDataJSON());
    return route.fulfill({ status: 201, contentType: 'application/json', body: '{"ok":true}' });
  });
  await page.route('**/api/outcome/plan', route => route.fulfill({ status: 500, contentType: 'application/json', body: '{"error":"no helper"}' }));
  const store: Record<string, string> = {
    outcome_presets: JSON.stringify([{ name: 'Team', group: 'team', dir: '/srv/team', provider: 'claude', model: '', isolated: false, constraints: 'Team rules.' }]),
  };
  await page.route('**/api/prefs**', async route => {
    if (route.request().method() === 'POST') {
      const b = route.request().postDataJSON();
      if (!/^outcome_/.test(b.key)) return route.fallback();
      store[b.key] = b.value;
      return route.fulfill({ status: 200, body: '{"ok":true}' });
    }
    const m = /key=(outcome_[a-z]+)/.exec(route.request().url());
    if (m) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ value: store[m[1]] ?? null }) });
    return route.fallback();
  });
  await page.route('**/api/upload/**', route => {
    const u = route.request().url();
    const json = /\/start$/.test(u) ? { id: 'e2e-up' } : /\/finish$/.test(u) ? { path: '/tmp/e2e-note.txt' } : { ok: true };
    return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(json) });
  });
  // These specs cover the one-worker start the describe flow falls back to when
  // the server has no workspace planner (404: a 5xx would mark the server down
  // for the outbox); e2e/new-worker-plan.spec.ts covers the plan.
  await page.route('**/api/workspace/plan', route => route.fulfill({ status: 404, contentType: 'application/json', body: '{"error":"no planner in this spec"}' }));
  allowUnusedRoute(page, '**/api/workspace/plan');   // only a start with no attachments asks the planner
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openOutcome === 'function');
}

async function open(page: Page) {
  await page.locator('#add-btn').click();
  await page.locator('#add-menu .card-menu-item', { hasText: 'New worker' }).click();
  await expect(page.locator('#outcome-text')).toBeVisible();
}

test('closing Describe what you want keeps its defaults and constraints, and Clear empties them', async ({ page }) => {
  test.setTimeout(90_000);
  const creates: any[] = [];
  await boot(page, creates);
  await open(page);

  // The Clear button sits on the title row, beside the dialog's Close.
  const clear = page.locator('#outcome-clear');
  await expect(clear).toBeVisible();
  await expect(clear).toHaveText('Clear');
  const [tb, rb] = [await page.locator('.outcome-title').boundingBox(), await clear.boundingBox()];
  expect(rb!.y).toBeGreaterThanOrEqual(tb!.y - 1);
  expect(rb!.y + rb!.height).toBeLessThanOrEqual(tb!.y + tb!.height + 1);

  await page.locator('#outcome-text').fill('Tidy up the release notes');
  await page.locator('.outcome-settings > summary').click();
  await page.locator('#outcome-group').fill('docs');
  await page.locator('#outcome-group').press('Enter');
  await page.locator('#outcome-dir').fill('/srv/notes');
  await page.locator('#outcome-model').fill('claude-sonnet-e2e');
  await page.locator('#outcome-constraints').fill('Only touch CHANGELOG.md.');
  await page.locator('#outcome-isolated').check();
  await page.locator('#outcome-save-preset').check();
  await page.locator('#outcome-preset-name').fill('Notes');
  await page.locator('#outcome-file').setInputFiles({ name: 'note.txt', mimeType: 'text/plain', buffer: Buffer.from('hi') });
  await expect(page.locator('#outcome-file-list .outcome-file')).toHaveCount(1);

  // Cancel, then open again: every field is as it was left.
  await page.locator('#modal-btns .btn', { hasText: 'Cancel' }).click();
  await expect(page.locator('#modal-backdrop')).not.toHaveClass(/open/);
  await open(page);
  await expect(page.locator('#outcome-text')).toHaveValue('Tidy up the release notes');
  await expect(page.locator('.outcome-settings')).toHaveAttribute('open', '');
  await expect(page.locator('#outcome-groups .oc-pill')).toHaveText(['docs×']);
  await expect(page.locator('#outcome-dir')).toHaveValue('/srv/notes');
  await expect(page.locator('#outcome-model')).toHaveValue('claude-sonnet-e2e');
  await expect(page.locator('#outcome-constraints')).toHaveValue('Only touch CHANGELOG.md.');
  await expect(page.locator('#outcome-isolated')).toBeChecked();
  await expect(page.locator('#outcome-save-preset')).toBeChecked();
  await expect(page.locator('#outcome-preset-name')).toHaveValue('Notes');
  await expect(page.locator('#outcome-file-list .outcome-file')).toHaveCount(1);
  await page.screenshot({ path: test.info().outputPath('reopened.png') });
  expect(creates).toHaveLength(0);

  // Clear, from a picked preset and with the open tab naming a group: every
  // value goes, the preset is None, and no group is left, the tab's included.
  await page.locator('#outcome-preset').selectOption('Team');
  await expect(page.locator('#outcome-groups .oc-pill')).toHaveText(['team×']);
  await page.evaluate(() => { (0, eval)("activeTag = 'tabgrp'"); });
  await clear.click();
  await expect(page.locator('#outcome-preset')).toHaveValue('');
  await expect(page.locator('#outcome-preset-delete')).toBeHidden();
  await expect(page.locator('#outcome-text')).toHaveValue('');
  await expect(page.locator('#outcome-text')).toBeFocused();
  await expect(page.locator('#outcome-file-list .outcome-file')).toHaveCount(0);
  await expect(page.locator('#outcome-groups .oc-pill')).toHaveCount(0);
  await expect(page.locator('#outcome-dir')).toHaveValue('');
  await expect(page.locator('#outcome-model')).toHaveValue('');
  await expect(page.locator('#outcome-constraints')).toHaveValue(/Do not spend money/);
  await expect(page.locator('#outcome-isolated')).not.toBeChecked();
  await expect(page.locator('#outcome-save-preset')).not.toBeChecked();
  await expect(page.locator('#outcome-preset-name')).toBeHidden();
  await expect(page.locator('#modal-backdrop')).toHaveClass(/open/);   // Clear does not close the dialog
  await page.screenshot({ path: test.info().outputPath('cleared.png') });
  expect(await page.evaluate(() => [localStorage.getItem('amux_outcome_draft'), localStorage.getItem('amux_outcome_form')])).toEqual([null, null]);

  await page.evaluate(() => { (0, eval)("activeTag = ''"); });
  // A started worker clears the remembered state: the next open is fresh.
  await page.locator('#outcome-text').fill('Write the launch post');
  await page.locator('#outcome-dir').fill('/srv/blog');
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => creates.length).toBe(1);
  expect(creates[0].dir).toBe('/srv/blog');
  await expect.poll(() => page.evaluate(() => localStorage.getItem('amux_outcome_form'))).toBeNull();
  await open(page);
  await expect(page.locator('#outcome-text')).toHaveValue('');
  await expect(page.locator('#outcome-dir')).toHaveValue('');
});

test('the remembered form survives a reload and a preset that has since been deleted', async ({ page }) => {
  const creates: any[] = [];
  await page.addInitScript(() => {
    // Written once, before the first load, so the reload below keeps it.
    if (!sessionStorage.getItem('seeded')) {
      sessionStorage.setItem('seeded', '1');
      localStorage.setItem('amux_outcome_form', JSON.stringify({ preset: 'Gone', group: 'ops', dir: '/srv/ops', provider: 'claude',
        model: '', isolated: false, constraints: 'Kept.', save_preset: false, preset_name: '', open: true }));
    }
  });
  await page.route('**/api/sessions', route => route.request().method() === 'POST'
    ? (creates.push(1), route.fulfill({ status: 201, body: '{"ok":true}' })) : route.fallback());
  // These specs cover the one-worker start the describe flow falls back to when
  // the server has no workspace planner (404: a 5xx would mark the server down
  // for the outbox); e2e/new-worker-plan.spec.ts covers the plan.
  await page.route('**/api/workspace/plan', route => route.fulfill({ status: 404, contentType: 'application/json', body: '{"error":"no planner in this spec"}' }));
  allowUnusedRoute(page, '**/api/workspace/plan');   // only a start with no attachments asks the planner
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openOutcome === 'function');
  await page.reload();
  await page.waitForFunction(() => typeof (window as any).openOutcome === 'function');
  await open(page);
  await expect(page.locator('#outcome-preset')).toHaveValue('');
  await expect(page.locator('#outcome-groups .oc-pill')).toHaveText(['ops×']);
  await expect(page.locator('#outcome-dir')).toHaveValue('/srv/ops');
  await expect(page.locator('#outcome-constraints')).toHaveValue('Kept.');
  await expect(page.locator('.outcome-settings')).toHaveAttribute('open', '');
  expect(creates).toHaveLength(0);
});
