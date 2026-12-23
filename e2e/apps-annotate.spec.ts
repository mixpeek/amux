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
  // The live connection, which says who this person is, answers only after the first note.
  let connect: () => void = () => {};
  const connected = new Promise<void>(r => { connect = r; });
  await page.routeWebSocket(/\/api\/rt(\?|$)/, async ws => { await connected; ws.connectToServer(); });
  try {
    await page.goto('/');
    await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
    const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
    await page.goto('/?_token=' + encodeURIComponent(token));
    await page.waitForURL(/_fresh=1/, { timeout: 20000 });
    await page.route('**/api/sessions/*/send', async route => {
      const worker = decodeURIComponent(new URL(route.request().url()).pathname.split('/')[3]);
      sent.push({ worker, body: route.request().postDataJSON() });
      // The first send is refused (a 403 is final; the outbox retries only an
      // outage), so the test sees the notes survive it.
      if (sent.length === 1) await route.fulfill({ status: 403, contentType: 'application/json', body: '{"error":"worker is paused"}' });
      else await route.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' });
    });
    await page.goto('/#view=apps');
    await page.getByRole('button', { name: 'Add a running app' }).click();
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
    // Pin the headline itself: the app's page names the element under the pin.
    const h1 = (await page.frameLocator('.pub-app-frame').locator('h1').boundingBox())!;
    await page.mouse.click(h1.x + 10, h1.y + h1.height / 2);
    await page.locator('#ann-list textarea').nth(0).fill('Make the headline bigger');
    await expect(page.locator('#ann-list .ann-where').nth(0)).toContainText('h1 · "pricing page"');
    connect();
    await expect.poll(() => page.evaluate(() => (0, eval)('!!(_ann && _ann.h && _ann.h.isReady())')), { timeout: 15000 }).toBe(true);
    // Drag to mark an area.
    await page.mouse.move(box.x + box.width * 0.4, box.y + box.height * 0.5);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width * 0.55, box.y + box.height * 0.6, { steps: 5 });
    await page.mouse.move(box.x + box.width * 0.7, box.y + box.height * 0.7, { steps: 5 });
    await page.mouse.up();
    await page.locator('#ann-list textarea').nth(1).fill('Add a monthly/yearly toggle here');
    await expect(page.locator('#ann-list .ann-where').nth(1)).toContainText('area');
    await expect(page.locator('.ann-pin')).toHaveText(['1', '2']);
    await expect(page.locator('.ann-area:not(.ann-drawing)')).toHaveCount(1);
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

    // A note for the whole page counts as one more.
    await page.locator('#ann-page-note').fill('Use our brand blue');
    // Nobody built this app in a worker, so Send asks which worker gets it.
    await expect(page.locator('#ann-send')).toHaveText('Send 3 notes');
    await page.locator('#ann-send').click();
    await page.locator('#modal-prompt-input').fill('design-lane');
    await modalBtn('OK').click();
    await expect.poll(() => sent.length).toBe(1);
    // It failed: both notes are still there, and sending again delivers them.
    await expect(page.locator('#ann-list textarea')).toHaveCount(2);
    await expect(page.locator('#ann-send')).toHaveText('Send 3 notes');
    await page.locator('#ann-send').click();
    await page.locator('#modal-prompt-input').fill('design-lane');
    await modalBtn('OK').click();
    await expect.poll(() => sent.length).toBe(2);
    sent.shift();
    expect(sent[0].worker).toBe('design-lane');
    const text: string = sent[0].body.text;
    expect(text).toContain(`Notes on the app "${tag}"`);
    expect(text).toMatch(/\/i\/[0-9a-f]{32}/);
    // One person wrote both, so neither note names a writer.
    expect(text).not.toContain('(from ');
    expect(text).toMatch(/1\. Make the headline bigger\n {3}\(on h1 "pricing page" \(\d+×\d+\), page \/, [\d.]+% across and [\d.]+% down a \d+x\d+ view\)/);
    expect(text).toMatch(/2\. Add a monthly\/yearly toggle here\n {3}\(.*page \/, an area (29|30|31)(\.\d)?% wide/);
    expect(text).toContain('For the whole page: Use our brand blue');
    expect(sent[0].body.msg_id).toMatch(/^annotate-/);
    await expect(annotate).toHaveText('Annotate');
    await expect(page.locator('#ann-panel')).toBeHidden();
    // Opened again: the notes are gone, and the send is on record.
    await annotate.click();
    await expect(page.locator('#ann-list textarea')).toHaveCount(0);
    await expect(page.locator('#ann-page-note')).toHaveValue('');
    await expect(page.locator('#ann-sent')).toContainText(/Sent today at .* 3 notes to design-lane · Delivered/);
    // Esc stops annotating.
    await page.keyboard.press('Escape');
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

// Stage 3 (owner, 2026-12-14: "realtime collaborative ... multiple users/workers
// collaborating"): two windows on one app share one set of notes through the
// doc:apps.<id> Yjs room, and each sees the other's pointer while annotating.
test('two people annotate one app together: shared notes, a live cursor, one send clears it for both', async ({ browser, baseURL }, testInfo) => {
  const app = http.createServer((_req, res) => { res.writeHead(200, { 'Content-Type': 'text/html' }); res.end('<h1>team page</h1>'); });
  await new Promise<void>(r => app.listen(0, '127.0.0.1', () => r()));
  const port = (app.address() as AddressInfo).port;
  const tag = `live ${testInfo.project.name} ${Date.now()}`;
  const ctxA = await browser.newContext({ ignoreHTTPSErrors: true, baseURL });
  const ctxB = await browser.newContext({ ignoreHTTPSErrors: true, baseURL });
  const sent: any[] = [];
  try {
    const signIn = async (p: import('@playwright/test').Page) => {
      await p.goto('/');
      await p.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
      const token = await p.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
      await p.goto('/?_token=' + encodeURIComponent(token));
      await p.waitForURL(/_fresh=1/, { timeout: 20000 });
    };
    const A = await ctxA.newPage(), B = await ctxB.newPage();
    await signIn(A); await signIn(B);
    await A.route('**/api/sessions/*/send', async route => { sent.push(route.request().postDataJSON()); await route.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' }); });
    await A.goto('/#view=apps');
    await A.getByRole('button', { name: 'Add a running app' }).click();
    await A.locator('#pub-new-target').fill(String(port));
    await A.locator('#pub-new-title').fill(tag);
    await A.locator('#modal-btns').getByRole('button', { name: 'Add' }).click();
    for (const p of [A, B]) {
      await p.goto('/#view=apps');
      await p.locator('#pub-internal .pub-card', { hasText: tag }).click();
      await expect(p.frameLocator('.pub-app-frame').locator('h1')).toHaveText('team page');
    }
    // Each sees the other is here.
    for (const p of [A, B]) await expect(p.locator('#pages-here')).toHaveText('1 here');

    await A.locator('#pages-annotate').click();
    await B.locator('#pages-annotate').click();
    const layerA = A.locator('#pages-frame .ann-layer');
    const box = (await layerA.boundingBox())!;
    await layerA.click({ position: { x: box.width * 0.3, y: box.height * 0.3 } });
    await A.locator('#ann-list textarea').nth(0).fill('Logo is blurry');
    // B sees A's note appear and its words as they are typed.
    await expect(B.locator('#ann-list textarea')).toHaveCount(1);
    await expect(B.locator('#ann-list textarea').nth(0)).toHaveValue('Logo is blurry');
    await expect(B.locator('.ann-pin')).toHaveText(['1']);
    // B adds to it; A sees B's edit.
    await B.locator('#ann-list textarea').nth(0).fill('Logo is blurry on retina');
    await expect(A.locator('#ann-list textarea').nth(0)).toHaveValue('Logo is blurry on retina');
    // B's pointer over the app shows in A, named.
    const layerB = B.locator('#pages-frame .ann-layer');
    const bb = (await layerB.boundingBox())!;
    await B.mouse.move(bb.x + bb.width * 0.6, bb.y + bb.height * 0.4);
    await B.mouse.move(bb.x + bb.width * 0.62, bb.y + bb.height * 0.42);
    await expect(A.locator('.ann-cursor b')).toHaveCount(1);
    await expect(A.locator('#ann-to')).toContainText('shared live');

    // A sends; the shared set empties for B too.
    await A.locator('#ann-send').click();
    await A.locator('#modal-prompt-input').fill('design-lane');
    await A.locator('#modal-btns').getByRole('button', { name: 'OK' }).click();
    await expect.poll(() => sent.length).toBe(1);
    expect(sent[0].text).toContain('1. Logo is blurry on retina');
    await expect(B.locator('#ann-list textarea')).toHaveCount(0);
  } finally {
    await cleanup('close the loopback app', () => new Promise<void>(r => app.close(() => r())));
    await cleanup('remove the test app from Apps', async () => {
      const p = ctxA.pages()[0];
      if (!p) return;
      const links = await p.evaluate(() => (window as any)._pubFetch('').then((d: any) => d.links));
      for (const l of links.filter((l: any) => l.title === tag)) await p.evaluate(id => (window as any)._pubFetch('/' + id, { method: 'DELETE' }), l.id);
    });
    await cleanup('close window A', () => ctxA.close());
    await cleanup('close window B', () => ctxB.close());
  }
});
