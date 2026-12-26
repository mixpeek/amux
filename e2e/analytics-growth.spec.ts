// Analytics, the growth half (docs/design/analytics.md): a visitor comes by a tracked link,
// meets an error, answers a survey, is recorded with what they typed hidden, and signs up.
// The owner then sees the channel, the group, the error, the recording and the answers.
import http from 'node:http';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a tracked visit is followed from its link to the goal', async ({ page, browser }, info) => {
  test.setTimeout(150_000);
  const at = async (s: string) => {
    await page.goto('/');
    await page.evaluate((s: string) => { (window as any).switchView('analytics'); return (window as any)._analyticsEnter(s); }, s);
    await expect(page.locator('#analytics-view .ck h1')).toHaveText('Analytics');
  };
  const call = (path: string, method = 'GET', body?: unknown) => page.evaluate(([p, m, b]) => (window as any).AmuxKit.call('/api/analytics' + p, m, b || undefined), [path, method, body] as any);
  await at('');
  const p = (await call('', 'POST', { name: 'Growth ' + info.project.name + Date.now().toString(36), tz: 'UTC' })).project;
  await page.evaluate((id: string) => localStorage.setItem('amux_analytics_project', id), p.id);
  await call('/' + p.id, 'PATCH', { replay: 100 });
  await call(`/${p.id}/saved`, 'POST', { kind: 'survey', body: { name: 'Why', on: true, percent: 100, questions: [{ kind: 'rating', ask: 'How likely are you to recommend us?', low: 'Not', high: 'Very' }, { kind: 'text', ask: 'Why?' }] } });

  const amux = new URL(page.url()).origin, phone = page.viewportSize()!.width < 600;
  const shop = http.createServer((_q, r) => { r.setHeader('content-type', 'text/html'); r.end(`<!doctype html><meta name="viewport" content="width=device-width"><title>Shop</title><h1>Shop</h1><input id="card" aria-label="Card"><button id="bad" onclick="null.x">Broken</button><button id="buy" onclick="amux.capture('paid',{amount:40})">Pay</button><script src="${amux}/pub/t/a.js" data-key="${p.key}"></script>`); });
  await new Promise<void>((r) => shop.listen(0, '127.0.0.1', () => r()));
  const home = `http://localhost:${(shop.address() as any).port}`;
  const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: page.viewportSize()!, userAgent: 'Mozilla/5.0 (Macintosh) AppleWebKit/537.36 Chrome/140.0 Safari/537.36' });
  try {
    const { url } = await call('/links', 'POST', { url: home + '/', source: 'podcast', medium: 'referral', campaign: 'spring' });
    expect(url).toMatch(/utm_campaign=spring.*&amx=[a-z0-9]+$/i);
    const site = await ctx.newPage(), film: string[] = [];
    site.on('request', (r) => { if (r.url().endsWith('/pub/t/s/')) film.push(r.url()); });
    await site.goto(url);
    await site.waitForFunction(() => !!(window as any).rrwebRecord, null, { timeout: 20_000 });
    await site.fill('#card', 'SECRET4242');
    await site.click('#bad');
    const ask = site.getByRole('form', { name: 'Why' });
    await ask.getByRole('button', { name: '10', exact: true }).click();
    await ask.getByRole('textbox').fill('It saved me a day');
    await ask.getByRole('button', { name: 'Send' }).click();
    await site.click('#buy');
    await expect.poll(() => film.length, { timeout: 20_000 }).toBeGreaterThan(0);
    await expect.poll(async () => (await call(`/${p.id}/meta`)).events.map((e: any) => e.name), { timeout: 20_000 }).toEqual(expect.arrayContaining(['paid', '$exception', 'survey sent']));

    await at('goals');
    await page.getByRole('button', { name: 'New goal' }).click();
    const d = page.locator('.ck-dialog');
    await d.locator('[name=name]').fill('Paid');
    await d.locator('[name=event]').fill('paid');
    await d.locator('[name=value_prop]').fill('amount');
    await d.getByRole('button', { name: 'Save' }).click();
    await expect(page.locator('[data-goal="Paid"]')).toBeVisible();

    await at('channels');
    const credit = page.locator('[data-credit] tbody tr', { hasText: 'Referral' });
    await expect(credit).toContainText('40');
    await page.getByLabel('Split by').selectOption('campaign');
    await expect(page.locator('[data-credit="campaign"] tbody tr', { hasText: 'spring' })).toContainText('100.0%');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'nothing pushes the page sideways').toBe(true);
    // One picker on a phone, two rows of tabs on a desktop.
    await expect(page.locator('.ck-sections select')).toHaveCount(phone ? 1 : 0);
    await expect(page.locator('.ck-sections .ck-tabs')).toHaveCount(phone ? 0 : 2);
    expect(await page.locator('.ck-tools').evaluate((e) => e.getBoundingClientRect().height)).toBeLessThan(phone ? 64 : 120);
    await page.screenshot({ path: info.outputPath('channels.png'), fullPage: true });

    await at('groups');
    await page.getByRole('button', { name: 'New group' }).click();
    await d.locator('[name=name]').fill('Payers');
    await d.getByLabel('Event', { exact: true }).fill('paid');
    await d.getByRole('button', { name: 'Count them' }).click();
    await expect(d.locator('[role=status]')).toHaveText('1 person fits now');
    await d.getByRole('button', { name: 'Save' }).click();
    await expect(page.locator('[data-group="Payers"]')).toContainText('1 person');

    await at('errors');
    const err = page.locator('[data-error]').first();
    await expect(err).toContainText('TypeError');
    await err.getByRole('button', { name: 'Mark fixed' }).click();
    await expect(page.locator('[data-error]').first().getByRole('button', { name: 'Open again' })).toBeVisible();

    await at('surveys');
    await page.locator('[data-survey="Why"] .ck-link').click();
    await expect(page.locator('#analytics-view')).toContainText('It saved me a day');
    await expect(page.locator('#analytics-view')).toContainText('Score 100');

    await at('recordings');
    await page.locator('#analytics-view tbody .ck-link').first().click();
    await expect(page.locator('[data-replay] iframe')).toBeAttached({ timeout: 20_000 });
    await expect(page.locator('#analytics-view')).toContainText('What happened');
    const tape = await page.evaluate(async (id: string) => { const K = (window as any).AmuxKit, l = await K.call(`/api/analytics/${id}/replays`); return JSON.stringify(await K.call(`/api/analytics/${id}/replays/${l.recordings[0].session}`)); }, p.id);
    expect(tape, 'what was typed never leaves the page').not.toContain('SECRET4242');
    expect(tape).toContain('**********');
    await page.screenshot({ path: info.outputPath('recording.png'), fullPage: true });

    for (const s of ['reach', 'speed', 'links']) {
      await at(s);
      await expect(page.locator('#analytics-view'), s).not.toContainText('That did not load');
    }
  } finally {
    await cleanup('close the visitor and the test site', async () => { await ctx.close(); shop.close(); }, info);
  }
});
