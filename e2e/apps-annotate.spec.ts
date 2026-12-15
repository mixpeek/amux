// Annotate an app and send the notes to a worker (Apps redesign stage 2,
// owner 2026-12-14: "give users a clear way to annotate and send to the
// worker"). The real server, a real loopback app added in the UI; only the
// final POST to the worker is captured, so the test reads the exact message
// the worker would get without needing a running worker.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import * as http from 'http';
import type { AddressInfo } from 'net';

test('the owner pins two notes on an app, a reload keeps the draft, one send delivers both to a worker', async ({ page }, testInfo) => {
  const app = http.createServer((_req, res) => { res.writeHead(200, { 'Content-Type': 'text/html' }); res.end('<h1>pricing page</h1>'); });
  await new Promise<void>(r => app.listen(0, '127.0.0.1', () => r()));
  const port = (app.address() as AddressInfo).port;
  const tag = `ann ${testInfo.project.name} ${Date.now()}`;
  const modalBtn = (name: string) => page.locator('#modal-btns').getByRole('button', { name });
  const sent: { worker: string; body: any }[] = [];
  try {
    await page.goto('/');
    await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
    const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
    await page.goto('/?_token=' + encodeURIComponent(token));
    await page.waitForURL(/_fresh=1/, { timeout: 20000 });
    await page.route('**/api/sessions/*/send', async route => {
      const worker = decodeURIComponent(new URL(route.request().url()).pathname.split('/')[3]);
      sent.push({ worker, body: route.request().postDataJSON() });
      await route.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' });
    });
    await page.goto('/#view=apps');
    await page.getByRole('button', { name: 'Add app' }).click();
    await page.locator('#pub-new-target').fill(String(port));
    await page.locator('#pub-new-title').fill(tag);
    await modalBtn('Add').click();
    const card = page.locator('#pub-internal .pub-card', { hasText: tag });
    await card.click();
    await expect(page.frameLocator('.pub-app-frame').locator('h1')).toHaveText('pricing page');

    const annotate = page.locator('#pages-annotate');
    await expect(page.locator('#ann-panel'), 'no notes panel until you annotate').toBeHidden();
    await annotate.click();
    await expect(annotate).toHaveAttribute('aria-pressed', 'true');
    await expect(page.locator('#ann-send')).toBeDisabled();
    const layer = page.locator('#pages-frame .ann-layer');
    const box = (await layer.boundingBox())!;
    await layer.click({ position: { x: box.width * 0.25, y: box.height * 0.1 } });
    await page.locator('#ann-list textarea').nth(0).fill('Make the headline bigger');
    await layer.click({ position: { x: box.width * 0.5, y: box.height * 0.5 } });
    await page.locator('#ann-list textarea').nth(1).fill('Add a monthly/yearly toggle here');
    await expect(page.locator('.ann-pin')).toHaveText(['1', '2']);
    // The panel fits on screen with the frame: Send is reachable.
    await expect(page.locator('#ann-send')).toBeInViewport();

    // A reload loses nothing: the draft comes back for this app.
    await page.goto('/#view=apps');
    await page.reload();
    await page.locator('#pub-internal .pub-card', { hasText: tag }).click();
    await expect(annotate).toHaveText('Annotate (2)');
    await annotate.click();
    await expect(page.locator('#ann-list textarea').nth(0)).toHaveValue('Make the headline bigger');
    await expect(page.locator('#ann-list textarea').nth(1)).toHaveValue('Add a monthly/yearly toggle here');

    // Nobody built this app in a worker, so Send asks which worker gets it.
    await expect(page.locator('#ann-send')).toHaveText('Send 2 notes');
    await page.locator('#ann-send').click();
    await page.locator('#modal-prompt-input').fill('design-lane');
    await modalBtn('OK').click();
    await expect.poll(() => sent.length).toBe(1);
    expect(sent[0].worker).toBe('design-lane');
    const text: string = sent[0].body.text;
    expect(text).toContain(`Notes on the app "${tag}"`);
    expect(text).toMatch(/\/i\/[0-9a-f]{32}/);
    expect(text).toMatch(/1\. Make the headline bigger\n {3}\(page \/, 2[45](\.\d)?% across and (9|10)(\.\d)?% down a \d+x\d+ view\)/);
    expect(text).toContain('2. Add a monthly/yearly toggle here');
    expect(sent[0].body.msg_id).toMatch(/^triage-/);
    await expect(annotate).toHaveText('Annotate');
    await expect(page.locator('#ann-panel')).toBeHidden();
  } finally {
    await cleanup('close the loopback app', () => new Promise<void>(r => app.close(() => r())));
    await cleanup('remove the test app from Apps', async () => {
      await page.unroute('**/api/sessions/*/send');
      const links = await page.evaluate(() => (window as any)._pubFetch('').then((d: any) => d.links));
      for (const l of links.filter((l: any) => l.title === tag)) await page.evaluate(id => (window as any)._pubFetch('/' + id, { method: 'DELETE' }), l.id);
    });
  }
});
