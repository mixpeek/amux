// One groups field in the New worker form (owner, MSG-155286: it had two, and
// filling both sent only the first one's). Chips with autocomplete over the
// existing groups, a typed name makes a new one, and all of it works from the
// keyboard and on a phone. The create is answered here, so nothing launches.
import { test, expect, Page } from './fixtures';

const FLEET = [
  { name: 'zz-a', dir: '/tmp', running: false, status: '', tags: ['backend', 'ops'] },
  { name: 'zz-b', dir: '/tmp', running: false, status: '', tags: ['backend'] },
];
async function boot(page: Page) {
  const sent: any[] = [];
  await page.route(/\/api\/sessions(?:\?.*)?$/, async route => {
    if (route.request().method() !== 'POST') return route.fulfill({ json: FLEET });
    sent.push(route.request().postDataJSON());
    return route.fulfill({ status: 409, json: { error: 'exists' } });   // the form stays open
  });
  await page.route('**/api/groups', route => route.fulfill({ json: { groups: [
    { name: 'backend', workers: 2 }, { name: 'gtm', workers: 4 }, { name: 'ops', workers: 1 },
    ...Array.from({ length: 30 }, (_, i) => ({ name: 'team-' + i, workers: 1 }))] } }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openCreate === 'function' && (0, eval)('sessions').length === 2);
  return sent;
}
const chips = (page: Page) => page.locator('#create-tag-wrap .be-tag-chip');
const list = (page: Page) => page.locator('#create-tag-suggestions');
const submit = (page: Page) => page.evaluate(() => {
  (document.getElementById('create-name') as HTMLInputElement).value = 'zz-new';
  return (window as any).submitCreate();
});

test('pick, type, paste and remove groups; every one reaches the create', async ({ page }, info) => {
  const sent = await boot(page);
  await page.evaluate(() => (window as any).openCreate());
  const modal = page.locator('#create-overlay');
  await expect(modal.locator('label', { hasText: /^Groups?\b/ })).toHaveCount(1);
  const box = page.locator('#create-tag-input');
  await expect(list(page), 'closed until the field has the focus').toBeHidden();
  // Measured inside the form, which a click may scroll.
  const gap = () => page.evaluate(() => document.getElementById('create-prompt')!.getBoundingClientRect().y
    - document.getElementById('create-tag-wrap')!.getBoundingClientRect().y);
  const before = await gap();
  await box.click();
  await expect(list(page)).toBeVisible();
  expect(Math.abs((await gap()) - before), 'the open list floats; the form does not move').toBeLessThanOrEqual(1);
  // Opening it brings the list clear of the form's fixed Cancel / Create bar.
  const bottom = (await list(page).boundingBox())!, bar = (await modal.locator('.edit-actions').boundingBox())!;
  expect(bottom.y + bottom.height).toBeLessThanOrEqual(bar.y + 1);
  await page.screenshot({ path: info.outputPath('groups-open.png') });

  // Mouse or finger: an existing group, several in a row without reopening.
  await list(page).getByText('gtm').click();
  await expect(list(page)).toBeVisible();
  await list(page).getByText('ops').click();
  await expect(chips(page)).toHaveText(['gtm×', 'ops×']);
  // Autocomplete narrows; the arrows and Enter pick.
  await box.fill('back');
  await expect(list(page).locator('.be-tag-suggestion')).toHaveText([/^backend/, /new group/]);
  await box.press('ArrowDown');
  await box.press('Enter');
  await expect(chips(page)).toHaveText(['gtm×', 'ops×', 'backend×']);
  // A new group by name, and a pasted list.
  await box.fill('Brand New');
  await box.press('Enter');
  await box.fill('x1, x2');
  await box.press('Enter');
  await expect(chips(page)).toHaveCount(6);
  await page.screenshot({ path: info.outputPath('groups-chips.png') });
  // Backspace takes the last one off; its x takes any off.
  await box.press('Backspace');
  await expect(chips(page)).toHaveCount(5);
  await page.getByRole('button', { name: 'Remove ops' }).click();
  await expect(chips(page)).toHaveText(['gtm×', 'backend×', 'Brand New×', 'x1×']);
  // Escape closes the list, not the form.
  await expect(list(page)).toBeVisible();
  await box.press('Escape');
  await expect(list(page)).toBeHidden();
  await expect(modal).toHaveClass(/active/);
  // A background refresh of the fleet does not lose them.
  await page.evaluate(() => (window as any).fetchSessions());
  await expect(chips(page)).toHaveCount(4);
  // Text left in the box counts.
  await box.fill('late');
  await submit(page);
  expect(sent).toHaveLength(1);
  expect(sent[0].tags).toEqual(['gtm', 'backend', 'brand new', 'x1', 'late']);

  if (info.project.name !== 'desktop') {
    for (const b of await page.locator('#create-tag-wrap .be-tag-chip-remove').all()) {
      const r = (await b.boundingBox())!;
      expect(r.width).toBeGreaterThanOrEqual(44); expect(r.height).toBeGreaterThanOrEqual(44);
    }
  }
  expect(await page.locator('#create-overlay .edit-box').evaluate(e => e.scrollWidth <= e.clientWidth + 1), 'no sideways scroll').toBe(true);
});

test('the group in view is prefilled, a reopened form starts clean, no group sends none', async ({ page }) => {
  const sent = await boot(page);
  await page.evaluate(() => { (0, eval)("activeTag = 'ops'"); (window as any).openCreate(); });
  await expect(chips(page)).toHaveText(['ops×']);
  // A chat worker has no branch fields; its groups stay.
  await page.evaluate(() => (window as any)._selectWorkerType('chat'));
  await expect(page.locator('#create-groups-field')).toBeVisible();
  await expect(chips(page)).toHaveText(['ops×']);
  await submit(page);
  expect(sent[0].tags).toEqual(['ops']);
  await page.evaluate(() => { (window as any).closeCreate(); (0, eval)("activeTag = ''"); (window as any).openCreate(); });
  await expect(chips(page)).toHaveCount(0);
  await submit(page);
  expect(sent[1].tags).toBeUndefined();
});
