// Craft > Scheduling end to end (docs/design/scheduling.md): the owner makes an event
// type, a stranger books it on the public page, and the meeting shows up, moves and is
// canceled. The guest is a browser of its own with no amux sign-in.
import { test, expect } from './fixtures';

async function open(page: any, section = '') {
  await page.goto('/');
  await page.evaluate((s: string) => { (window as any).switchView('craft'); (window as any)._craftGo('scheduling', s); }, section);
  await expect(page.locator('#craft-view .ck h1')).toHaveText('Scheduling');
}
async function pickFirst(guest: any) {
  const day = guest.locator('.d.on').first();
  const next = guest.getByRole('button', { name: 'Next month' });
  await expect(guest.locator('[role=status]')).not.toHaveText('Checking the calendar…');
  if (!(await day.count())) await next.click();
  await day.click();
  const time = guest.locator('.times button[data-at]').first(), at = await time.getAttribute('data-at');
  await time.click();
  await guest.getByRole('button', { name: 'Next', exact: true }).click();
  return at;
}

test('an event type is made, booked, moved and canceled', async ({ page, browser }, info) => {
  test.setTimeout(90_000);   // seven page loads across two browsers
  const name = 'Call ' + info.project.name + ' ' + Date.now().toString(36);
  await open(page);
  await page.getByRole('button', { name: 'New event type' }).first().click();
  const dlg = page.locator('.ck-dialog');
  await dlg.locator('[name=name]').fill(name);
  await dlg.locator('[name=place]').selectOption('phone');
  await dlg.getByRole('button', { name: 'Create' }).click();
  const card = page.locator('[data-type]', { hasText: name });
  await expect(card).toHaveCount(1);
  const slug = await card.getAttribute('data-type');
  await page.screenshot({ path: info.outputPath('scheduling.png') });

  const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: page.viewportSize()! });
  const guest = await ctx.newPage();
  const errors: string[] = [];
  guest.on('console', (m: any) => { if (m.type() === 'error') errors.push(m.text()); });
  await guest.goto(new URL('/pub/book/' + slug, page.url()).href);
  await expect(guest.locator('h1')).toHaveText(name);
  const at = await pickFirst(guest);
  // No screenshot of the guest page: WebKit adds a style to take one, and the page's policy refuses it.
  await guest.locator('[name=name]').fill('Ada Guest');
  await guest.locator('[name=email]').fill('ada@example.com');
  await guest.getByRole('button', { name: 'Book it' }).click();
  await expect(guest.locator('h1')).toHaveText("You're booked");
  expect(await guest.evaluate(() => document.documentElement.scrollWidth <= innerWidth), 'the page fits the screen').toBe(true);

  // The same time again is refused, whatever the page showed.
  const again = await guest.request.post(new URL('/pub/book/api/book/' + slug, page.url()).href, { data: { at: Number(at), name: 'Bob', email: 'bob@example.com', answers: [''] } });
  expect(again.status()).toBe(409);

  await open(page, 'meetings');
  const row = page.locator('[data-meeting]', { hasText: name });
  await expect(row).toContainText('Ada Guest');

  await guest.getByRole('link', { name: 'Change or cancel' }).click();
  await guest.getByRole('button', { name: 'Pick another time' }).click();
  await pickFirst(guest);
  await expect(guest.getByRole('button', { name: 'Pick another time' })).toBeVisible();
  await open(page, 'meetings');
  await expect(row).toContainText('(moved)');

  await guest.getByRole('button', { name: 'Cancel', exact: true }).click();
  await guest.getByRole('button', { name: 'Cancel this meeting' }).click();
  await expect(guest.locator('h1')).toHaveText('Canceled');
  await open(page, 'meetings');
  await expect(page.locator('#craft-view .ck')).not.toContainText('Loading…');
  await expect(row).toHaveCount(0);
  expect(errors).toEqual([]);
  await ctx.close();
});

test('hours change what can be booked, and a page that is off is closed', async ({ page }, info) => {
  await open(page);
  const made = await page.evaluate(async (n: string) => (await (window as any).AmuxKit.call('/api/bookings/types', 'POST', { name: n, place: 'phone', active: true, notice: 0 })).type, 'Hours ' + info.project.name + Date.now().toString(36));
  await open(page, 'hours');
  await page.locator('#craft-view .ck').getByRole('button', { name: 'Edit', exact: true }).first().click();
  await expect(page.locator('.ck-dialog .ck-hours')).not.toHaveCount(0);
  await page.screenshot({ path: info.outputPath('hours.png') });
  await page.keyboard.press('Escape');
  await expect(page.locator('.ck-dialog')).toHaveCount(0);
  await open(page);
  await page.locator(`[data-type="${made.slug}"] [role=switch]`).click();
  await expect(page.locator(`[data-type="${made.slug}"] [role=switch]`)).toHaveAttribute('aria-checked', 'false');
  expect((await page.request.get('/pub/book/api/type/' + made.slug)).status()).toBe(404);
});

test('with no calendar chosen, nobody is promised an invitation or a video link', async ({ page }, info) => {
  await open(page);
  const made = await page.evaluate(async (n: string) => (await (window as any).AmuxKit.call('/api/bookings/types', 'POST', { name: n, place: 'meet', active: true, notice: 0 })).type, 'Video ' + info.project.name + Date.now().toString(36));
  const guest = await page.context().newPage();
  await guest.goto(new URL('/pub/book/' + made.slug, page.url()).href);
  await expect(guest.locator('h1')).toHaveText(made.name);
  await expect(guest.locator('body')).toContainText('Google Meet');
  await expect(guest.locator('body')).not.toContainText('invitation');
  await pickFirst(guest);
  await guest.locator('[name=name]').fill('Ada Guest');
  await guest.locator('[name=email]').fill('ada@example.com');
  await guest.getByRole('button', { name: 'Book it' }).click();
  await expect(guest.locator('h1')).toHaveText("You're booked");
  await expect(guest.locator('body')).toContainText('will send you the Google Meet link');
  await open(page, 'meetings');
  await expect(page.locator('[data-meeting]', { hasText: made.name })).toContainText('The guest got no invitation and no video link.');
});
