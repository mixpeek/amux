// Apps > Design (apps-studio.js, api/page_studio.rs) and the gateway in an
// app's API tab (api/page_gateway.rs), used the way a person does: build a page
// from a template, change it on the canvas, publish it, open it at its public
// address, send its form, then limit and cache its API.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

const ok = async (r: any) => { expect(r.ok(), `${r.status()} ${await r.text()}`).toBe(true); return r.json(); };

test('a page is built, published and used, and its API is governed', async ({ page, request, browser }, testInfo) => {
  test.setTimeout(150_000);
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `spring-${testInfo.project.name}-${Date.now() % 100000}`.toLowerCase();
  const phone = page.viewportSize()!.width < 600;
  const box = page.locator('#apps-detail'), canvas = box.frameLocator('iframe.st-canvas'), modal = page.locator('#modal-backdrop');
  const shot = async (what: string) => testInfo.attach(what, { body: await page.screenshot(), contentType: 'image/png' });
  const noSideways = async (what: string) => expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), what).toBe(true);
  const studio = async () => ok(await request.get(`/api/pages/${name}/studio`, { headers: auth }));
  // The app exists first with a worker that runs nothing, so no model starts.
  await ok(await request.post('/api/pages', { headers: auth, data: { name, worker: 'studio-none' } }));
  try {
    await page.goto(`/#view=apps&app=${name}&tab=design`);
    await box.getByRole('button', { name: /^Menu/ }).click();
    await expect(canvas.locator('h1')).toHaveText('Your restaurant');
    await expect(canvas.getByText('Tomato soup')).toBeVisible();
    await noSideways('the editor');
    const stage = (await box.locator('.st-stage').boundingBox())!;
    expect(stage.height, 'the page keeps most of the room').toBeGreaterThan(phone ? 220 : 400);
    await expect(box.getByRole('button', { name: 'Publish', exact: true }), 'Publish is on screen without scrolling the bar').toBeInViewport({ ratio: 1 });
    await shot('design');

    // Type on the page itself.
    await canvas.locator('h1').click();
    await canvas.locator('h1').fill('Corner Table');
    await expect(box.locator('[data-p="props.title"]')).toHaveValue('Corner Table');
    await expect(box.locator('[data-st-note]')).toHaveText('Draft saved');
    expect((await studio()).published_rev, 'a draft is not published').toBe(1);
    const live = async () => (await ok(await request.get(`/api/pages/${name}`, { headers: auth }))).html as string;
    expect(await live()).not.toContain('Corner Table');

    // Add a form; undo and redo bring it out and back.
    await box.getByRole('button', { name: '‹ Sections' }).click();
    await box.getByRole('button', { name: 'Add a section', exact: true }).click();
    await shot('add a section');
    await modal.locator('[data-kind="form"]').click();
    await expect(canvas.locator('form')).toHaveCount(1);
    await box.getByRole('button', { name: 'Undo', exact: true }).click();
    await expect(canvas.locator('form')).toHaveCount(0);
    await box.getByRole('button', { name: 'Redo', exact: true }).click();
    await expect(canvas.locator('form')).toHaveCount(1);
    await expect(canvas.getByText('Send', { exact: true }), 'one button sends the form').toHaveCount(1);

    // A second page, and another look.
    await box.getByRole('tab', { name: 'Page', exact: true }).click();
    await box.getByRole('button', { name: 'Add a page' }).click();
    await page.locator('#modal-prompt-input').fill('Hours');
    await page.locator('#modal-prompt-input').press('Enter');
    await expect(canvas.locator('h1'), 'the first page left the canvas').toHaveCount(0);
    await expect(canvas.locator('h2')).toHaveText('Hours');
    await box.getByRole('tab', { name: 'Look' }).click();
    await box.locator('.st-theme', { hasText: 'Ink' }).click();
    await expect.poll(() => canvas.locator('body').evaluate(b => getComputedStyle(b).backgroundColor)).toBe('rgb(16, 17, 19)');
    await shot('look');
    if (phone) for (const b of await box.locator('.st .btn:visible').all()) expect((await b.boundingBox())!.height, 'touch target').toBeGreaterThanOrEqual(43);
    await box.getByRole('button', { name: 'Publish', exact: true }).click();
    await expect(box.locator('[data-st-note]')).toHaveText('Published');
    expect(await live()).toContain('Corner Table');

    // Inside amux the page reads its table through the page host.
    const inside = await page.context().newPage();
    await inside.goto(`/pages/${name}`);
    await expect(inside.frameLocator('iframe').getByText('Tomato soup')).toBeVisible();
    await inside.close();

    // At its public address: the list, the pages and the form work for a stranger.
    const made = await ok(await request.post('/api/page-links', { headers: auth, data: { kind: 'page', path: name, title: 'Corner Table' } }));
    const link = made.link || made;
    if (link.pending) await page.evaluate(id => (window as any)._pubAsPerson('approve', () => (window as any)._pubFetch('/' + id + '/approve', { method: 'POST' })), link.id);
    const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: page.viewportSize()! });
    try {
      const visitor = await context.newPage();
      await visitor.goto(new URL(`/pub/${link.id}/`, page.url()).href);
      await expect(visitor.getByText('Tomato soup')).toBeVisible();
      await testInfo.attach('public', { body: await visitor.screenshot({ fullPage: true }), contentType: 'image/png' });
      expect(await visitor.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'public page').toBe(true);
      await visitor.getByLabel('Name').fill('Jo');
      await visitor.getByLabel('Email').fill('jo@guest.test');
      await visitor.getByRole('button', { name: 'Send' }).click();
      await expect(visitor.locator('.note')).toHaveText('Thank you. We got it.');
      if (phone) await visitor.getByRole('button', { name: 'Menu', exact: true }).click();
      await visitor.locator('.top nav').getByRole('link', { name: 'Hours' }).click();
      await expect(visitor.locator('[data-page="hours"] h2')).toBeVisible();
      await expect(visitor.getByText('Tomato soup')).toBeHidden();
    } finally { await cleanup('close the visitor browser', () => context.close()); }
    const rows = await ok(await request.post(`/api/pages/${name}/sql`, { headers: auth, data: { sql: 'SELECT name, email FROM messages' } }));
    expect(rows.rows).toEqual([{ name: 'Jo', email: 'jo@guest.test' }]);

    // HTML written by hand is never replaced without a yes.
    await ok(await request.put(`/api/pages/${name}/html`, { headers: auth, data: { html: '<h1>By hand</h1>' } }));
    const now = await studio();
    expect(now.hand_edited).toBe(true);
    const over = await request.put(`/api/pages/${name}/studio`, { headers: auth, data: { doc: now.doc, rev: now.rev, publish: true } });
    expect([over.status(), await live()]).toEqual([409, '<h1>By hand</h1>']);

    // The API tab: the form came with a limit; add a cache to the list and see it answer.
    await box.getByRole('tab', { name: 'API', exact: true }).click();
    await expect(box.locator('tr', { hasText: 'Rate limit' })).toContainText('POST /studio/');
    if (!phone) await expect(page.locator('#page-title')).toContainText('API');
    await box.getByRole('button', { name: 'Add policy' }).click();
    await modal.locator('[data-gw="name"]').selectOption('proxy-cache');
    await modal.locator('[data-gw="f:cache_ttl"]').fill('120');
    await shot('add policy');
    await modal.getByRole('button', { name: 'Save' }).click();
    await expect(box.locator('tr', { hasText: 'Cache answers' })).toContainText('Every route');
    const list = (await ok(await request.get(`/api/page-api/${name}/routes`, { headers: auth }))).routes.find((r: any) => r.method === 'GET');
    const hit = async () => (await request.get(`/pages/${name}/api${list.path}`, { headers: auth })).headers()['x-cache-status'];
    expect([await hit(), await hit()]).toEqual(['Miss', 'Hit']);
    await box.getByRole('button', { name: `Try GET ${list.path}` }).click();
    await modal.getByRole('button', { name: 'Send' }).click();
    await expect(modal.locator('.ax-out')).toContainText('Tomato soup');
    await shot('try');
    await modal.getByRole('button', { name: 'Close' }).click();

    // A route answered by another service. A private address is refused, and says so nowhere the caller can read.
    await box.getByRole('button', { name: 'Add route' }).click();
    await modal.locator('[data-gw="path"]').fill('/away/*');
    await modal.locator('[data-gw="targets"]').fill('http://127.0.0.1:1/v1');
    await modal.getByRole('button', { name: 'Save' }).click();
    await expect(box.locator('tr', { hasText: '/away/*' }).first()).toContainText('Another service');
    const away = await request.get(`/pages/${name}/api/away/x`, { headers: auth });
    expect([away.status(), (await away.text()).includes('127.0.0.1')]).toEqual([502, false]);
    await noSideways('the API tab');
    await shot('api');
  } finally {
    await cleanup('trash fixture app', () => request.delete(`/api/pages/${name}`, { headers: auth }));
  }
});
