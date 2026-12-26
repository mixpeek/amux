// Owner, 2026-12-25: "Reverse engineer Attio's CRM and bake it into amux CRM.
// Do the same with Apollo for sequencing", and a CRM that collects by itself.
// Real server, driven through the page: a list made and worked as a board, a
// field added and set on a person, a filter saved as a view, an A/B text and a
// rule on a sequence filled from that list, one person paused, and the sources.
import { test, expect, Page } from './fixtures';

const api = (page: Page, method: string, path: string, body?: any) => page.evaluate(async ([m, p, b]) => {
  const r = await fetch('/api/crm' + p, { method: m, headers: (window as any)._authHeaders(b ? { 'Content-Type': 'application/json' } : {}), body: b ? JSON.stringify(b) : undefined });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}, [method, path, body] as const);

async function crmView(page: Page, label: string) {
  if (!(await page.locator('#crm-view').isVisible())) await page.locator('#tab-crm').click();
  const item = page.locator('#crm-nav .crm-nav-item:visible, #crm-chips .crm-vchip:visible').filter({ hasText: label }).first();
  await item.click();
  await expect(item).toHaveClass(/\bon\b/);
}
const wide = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);

test('a list is a board, a field is a column, a filter is a view', async ({ page }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + Math.random().toString(36).slice(2, 6);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  const ids: string[] = [];
  for (const n of ['Ada', 'Bo']) ids.push((await api(page, 'POST', '/contacts', { name: `${n} ${R}`, email: `${n}.${R}@x${R}.io` })).body.id);

  // Make the list in the page, with stages.
  await crmView(page, 'Lists');
  await page.getByLabel('List or view').selectOption('new-list');
  await page.getByLabel('List name (Design partners)').fill('Partners ' + R);
  await page.getByLabel('Stages, comma separated').fill('Asked, Agreed');
  await page.locator('#crm-drawer').getByRole('button', { name: 'Add', exact: true }).click();
  await expect(page.getByText('This list is empty.')).toBeVisible();
  const list = (await api(page, 'GET', '/lists')).body.find((l: any) => l.name === 'Partners ' + R).id;
  expect((await api(page, 'POST', `/lists/${list}/entries`, { record_ids: ids })).body.added.length).toBe(2);
  await page.evaluate('_crmLoad()');

  // Both start at the first stage; move one, and the server has it.
  const col = (c: string) => page.locator(`.crm-bcol[data-c="${c}"]`);
  await expect(col('Asked').locator('.crm-bcard')).toHaveCount(2);
  await page.getByLabel('Move Ada ' + R).selectOption('Agreed');
  await expect(col('Agreed').locator('.crm-bcard')).toHaveCount(1);
  await expect(col('Asked').locator('.crm-bcard')).toHaveCount(1);
  await page.screenshot({ path: info.outputPath('board.png') });
  expect(await wide(page)).toBeLessThanOrEqual(1);

  // A field added here is a column; set on the person, it shows in the table.
  await page.getByRole('button', { name: 'Table', exact: true }).click();
  await page.getByRole('button', { name: 'Fields', exact: true }).click();
  await page.getByRole('button', { name: '+ New field' }).click();
  await page.getByLabel('Field name').fill('Tier ' + R);
  await page.locator('#crm-new-target').selectOption('person');
  await page.locator('#crm-new-type').selectOption('select');
  await page.getByLabel('Options, comma separated').fill('Gold, Silver');
  await page.locator('#crm-drawer').getByRole('button', { name: 'Add', exact: true }).click();
  await expect(page.locator('#crm-drawer')).toHaveCount(0);
  await page.locator('.crm-grid tbody tr', { hasText: 'Ada ' + R }).getByRole('button').click();
  const rec = page.locator('#crm-drawer');
  await rec.getByLabel('Tier ' + R).selectOption('Gold');
  await expect(rec.getByText(/^set by you/).first()).toBeVisible();
  await expect(rec.getByText('No connection')).toBeVisible();
  await expect(rec.getByRole('button', { name: 'Partners ' + R, exact: true })).toBeVisible();
  await rec.getByRole('button', { name: 'Close' }).click();
  const slug = ('tier ' + R).toLowerCase().replace(/[^a-z0-9]+/g, '_');
  await api(page, 'POST', '/views', { name: 'x' + R, target: list, query: { columns: [slug] } });

  // Filter to Gold, save it, and it is a view.
  await page.getByRole('button', { name: /^Filter/ }).click();
  await page.getByRole('button', { name: '+ Add condition' }).click();
  await page.getByLabel('Field', { exact: true }).selectOption(slug);
  await expect(page.locator('.crm-grid tbody tr')).toHaveCount(1);
  await expect(page.locator('.crm-grid tbody tr')).toContainText('Ada ' + R);
  await page.screenshot({ path: info.outputPath('table.png') });
  // Save and + New stay on the screen with a filter on.
  for (const b of [page.locator('#crm-list').getByRole('button', { name: 'Save as view' }), ...(info.project.name === 'desktop' ? [page.locator('.crm-new')] : [])]) await expect(b).toBeInViewport({ ratio: 1 });
  expect(await wide(page)).toBeLessThanOrEqual(1);
  await page.locator('#crm-list').getByRole('button', { name: 'Save as view' }).click();
  await page.locator('#modal-prompt-input').fill('Gold ' + R);
  await page.locator('#modal-prompt-input').press('Enter');
  await expect(page.getByLabel('List or view').locator('option:checked')).toHaveText('Gold ' + R);
  const v = (await api(page, 'GET', '/views')).body.find((x: any) => x.name === 'Gold ' + R);
  expect((await api(page, 'POST', '/query', { view: v.id })).body.total).toBe(1);

  // Sources: each says what it does, and the owner's switch holds.
  await crmView(page, 'Sources');
  const cal = page.locator('.crm-source[data-source="calendar"]');
  await cal.getByLabel('Collect').uncheck();
  await expect(cal.locator('.cx-pill')).toHaveText('Off');
  await page.screenshot({ path: info.outputPath('sources.png') });
  expect(await wide(page)).toBeLessThanOrEqual(1);
  await cal.getByLabel('Collect').check();
  await expect(cal.locator('.cx-pill')).not.toHaveText('Off');
});

test('a sequence tests two texts, holds colleagues, and pauses one person', async ({ page }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + Math.random().toString(36).slice(2, 6);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  const ids: string[] = [];
  for (const n of ['Ada', 'Bo']) ids.push((await api(page, 'POST', '/contacts', { name: `${n} ${R}`, email: `${n}@${n}${R}.io` })).body.id);
  const list = (await api(page, 'POST', '/lists', { name: 'Audience ' + R, object: 'person', stages: ['New'] })).body.id;
  await api(page, 'POST', `/lists/${list}/entries`, { record_ids: ids });
  const seq = (await api(page, 'POST', '/sequences', { name: 'Test ' + R, steps: [{ day: 0, channel: 'email', action: 'email', template: 'Subject: One\n\nHi {first_name}, at {company|your team}.' }] })).body.id;

  await crmView(page, 'Sequences');
  await page.locator(`.crm-seq[data-id="${seq}"]`).click();
  const rec = page.locator('#crm-drawer');
  await rec.getByRole('tab', { name: 'Steps' }).click();
  await rec.locator('.crm-sstep-row').click();
  await rec.getByRole('button', { name: 'A/B test this email' }).click();
  await rec.getByLabel('Text new').fill('Subject: Two\n\nHello {first_name}.');
  await rec.locator('#crm-seq-save').click();
  await expect(rec.locator('#crm-seq-save')).toHaveText('Steps saved');
  expect((await api(page, 'GET', '/sequences/' + seq)).body.steps[0].variants[0].key).toBe('B');
  await expect(rec.locator('.crm-sstep-row')).toContainText('2 texts');
  await page.screenshot({ path: info.outputPath('variants.png') });

  await rec.getByRole('tab', { name: 'Settings' }).click();
  await rec.getByLabel('When a colleague replies').selectOption('pause');
  await expect(rec.getByLabel('For how many days')).toHaveValue('30');

  // Enroll the list: each text goes to one of the two.
  await rec.getByRole('tab', { name: 'People' }).click();
  await rec.getByLabel('List or view to enroll from').selectOption(list);
  await rec.getByRole('button', { name: 'Preview and add' }).click();
  await page.getByRole('button', { name: 'Enroll 2' }).click();
  await expect(rec.locator('.crm-sperson')).toHaveCount(2);
  const prog = (await api(page, 'GET', `/sequences/${seq}/progress`)).body.people;
  expect(prog.map((p: any) => p.steps['1'].variant).sort()).toEqual(['A', 'B']);

  await rec.locator('.crm-sperson', { hasText: 'Ada' }).click();
  await expect(rec.getByText(/^Text [AB] of the A\/B test$/)).toBeVisible();
  await rec.getByRole('button', { name: 'Pause them' }).click();
  await page.locator('#modal-prompt-input').press('Enter');
  await expect(rec.getByText('Paused until resumed')).toBeVisible();
  await expect(rec.locator('.crm-swho .cx-pill')).toHaveText('paused');
  await page.screenshot({ path: info.outputPath('paused.png') });
  await rec.getByRole('button', { name: 'Resume', exact: true }).click();
  await expect(rec.getByRole('button', { name: 'Pause them' })).toBeVisible();
  await rec.getByRole('button', { name: 'Back to the sequence' }).click();
  await rec.getByRole('tab', { name: 'Results' }).click();
  await expect(rec.getByText('A/B test, step 1')).toBeVisible();
  await expect(rec.getByText(/^Too early:/)).toBeVisible();
  expect(await wide(page)).toBeLessThanOrEqual(1);
});
