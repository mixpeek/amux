// The Calls tab (api/calls.rs, docs/design/phone-calls.md): calls seeded
// through the API show newest first, a held call is approved from its row, the
// approved call reaches a fake bridge, the bridge's result lands, and the row's
// drawer shows the transcript. On a phone the filters stay one row.
import * as http from 'http';
import type { AddressInfo } from 'net';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

type Received = { call_id: string; result_token: string; instructions: string };

function startFakeBridge(received: Received[]): Promise<http.Server> {
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      let body = '';
      req.on('data', (c) => { body += c; });
      req.on('end', () => {
        if (req.method === 'POST' && req.url === '/calls') {
          received.push(JSON.parse(body));
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ provider_sid: 'CA-e2e' }));
        } else {
          res.writeHead(404);
          res.end();
        }
      });
    });
    server.listen(0, '127.0.0.1', () => resolve(server));
  });
}

test('Calls tab: list, approve a held call, read the transcript, one row on a phone', async ({ page, request }, testInfo) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const received: Received[] = [];
  const bridge = await startFakeBridge(received);
  const port = (bridge.address() as AddressInfo).port;
  const worker = `calls-e2e-${testInfo.project.name}-${Date.now() % 100000}`;
  const ids: string[] = [];
  try {
    const cred = await request.post('/api/connectors/phone/credentials', {
      headers: auth, data: { AMUX_CALL_BRIDGE_URL: `http://127.0.0.1:${port}` },
    });
    expect(cred.status(), await cred.text()).toBe(200);
    for (const goal of ['Book a table for two on Friday', 'Ask the pharmacy about the refill']) {
      const r = await request.post('/api/calls', {
        headers: { ...auth, 'X-Amux-Session': worker },
        data: { to: '+1 555 010 ' + String(2000 + ids.length), goal, context: 'Name: Owner' },
      });
      expect(r.status(), await r.text()).toBe(202);
      ids.push((await r.json()).id);
    }
    const [booking, pharmacy] = ids;

    await page.waitForFunction("typeof switchView === 'function' && typeof _callsLoad === 'function'");
    await page.evaluate("switchView('calls')");
    const row = (id: string) => page.locator(`#calls-list .calls-row[data-id="${id}"]`);
    await expect(row(booking)).toBeVisible();
    await expect(row(pharmacy)).toBeVisible();
    await expect(row(booking)).toContainText('Book a table for two on Friday');
    await expect(row(booking).locator('.cx-pill')).toHaveText('held');
    // Newest first.
    const order = await page.locator('#calls-list .calls-row').evaluateAll((els) => els.map((e) => (e as HTMLElement).dataset.id));
    expect(order.indexOf(pharmacy)).toBeLessThan(order.indexOf(booking));

    // The phone keeps one row of controls above the list.
    if (page.viewportSize()!.width <= 600) {
      const bar = (await page.locator('#calls-bar').boundingBox())!;
      expect(bar.height, 'the filter bar is one row').toBeLessThanOrEqual(64);
      for (const chip of await page.locator('#calls-bar .calls-chip').all()) {
        const b = await chip.boundingBox();
        if (!b) continue;
        const mid = b.y + b.height / 2;
        expect(mid).toBeGreaterThanOrEqual(bar.y);
        expect(mid).toBeLessThanOrEqual(bar.y + bar.height);
        expect(b.height, 'chips are touch targets').toBeGreaterThanOrEqual(44);
      }
      expect(await page.locator('#calls-bar').evaluate((e) => getComputedStyle(e).flexWrap)).toBe('nowrap');
      expect(await page.locator('#calls-bar').evaluate((e) => getComputedStyle(e).overflowX)).toBe('auto');
      const list = (await page.locator('#calls-list').boundingBox())!;
      expect(list.height, 'the list gets most of the screen').toBeGreaterThan(page.viewportSize()!.height * 0.5);
    }

    // Filter chips: one worker's calls.
    await page.locator(`#calls-filters .calls-chip[data-kind="worker"][data-v="${worker}"]`).click();
    await expect(page.locator('#calls-list .calls-row')).toHaveCount(2);

    // Approve from the row: the call reaches the fake bridge.
    await row(booking).locator('.calls-approve').click();
    await expect.poll(() => received.find((r) => r.call_id === booking) ? 1 : 0).toBe(1);
    const sent = received.find((r) => r.call_id === booking)!;
    expect(sent.instructions.startsWith('You are an AI assistant calling on behalf of ')).toBe(true);
    await expect(row(booking).locator('.cx-pill')).toHaveText('dialing');

    // The bridge reports back with this call's token.
    const result = await request.post(`/api/calls/${booking}/result`, {
      headers: { ...auth, 'X-Amux-Call-Token': sent.result_token },
      data: {
        status: 'completed', outcome: 'booked for Friday 7pm', summary: 'Table for two confirmed.', duration_s: 42,
        transcript: [
          { who: 'agent', text: 'Hi, this is an AI assistant calling on behalf of the owner.', t: 0.4 },
          { who: 'callee', text: 'Friday at seven works, see you then.', t: 5.1 },
        ],
      },
    });
    expect(result.status(), await result.text()).toBe(200);

    await page.evaluate('_callsLoad()');
    await expect(row(booking).locator('.cx-pill')).toHaveText('completed');
    await expect(row(booking)).toContainText('booked for Friday 7pm');
    await row(booking).click();
    const drawer = page.locator('#calls-drawer');
    await expect(drawer).toBeVisible();
    await expect(drawer.locator('.calls-turn')).toHaveCount(2);
    await expect(drawer).toContainText('Friday at seven works, see you then.');
    await expect(drawer).toContainText('Book a table for two on Friday');
    await expect(drawer).toContainText('Table for two confirmed.');
    await drawer.locator('.cx-x').click();
    await expect(drawer).toHaveCount(0);
  } finally {
    for (const id of ids) {
      await cleanup('decline a seeded call', () => request.post(`/api/calls/${id}/decline`, { headers: auth }), testInfo);
    }
    await cleanup('stop the fake bridge', () => new Promise<void>((r) => bridge.close(() => r())), testInfo);
  }
});

// A call that belongs to a worker, live (owner, 2026-12-23: "the calling should
// go into a worker and use a workers context"). This bridge has live state and
// pushes nothing, as amux's own does: the page follows what the server reads.
test('Calls: placed from a worker, followed live, answered and ended from the drawer', async ({ page, request }, testInfo) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction("typeof openPeek === 'function' && typeof _callsLoad === 'function'");
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const worker = `calls-live-${testInfo.project.name}-${Date.now() % 100000}`;
  const placed: any[] = [];
  const controls: any[] = [];
  let snap: any = { rev: 1, phase: 'dialing', transcript: [], question: null, result: null };
  const set = (next: any) => { snap = { ...snap, ...next, rev: snap.rev + 1 }; };
  const bridge = await new Promise<http.Server>((resolve) => {
    const server = http.createServer((req, res) => {
      let body = '';
      req.on('data', (c) => { body += c; });
      req.on('end', () => {
        const send = (v: unknown) => { res.writeHead(200, { 'Content-Type': 'application/json' }); res.end(JSON.stringify(v)); };
        if (req.method === 'POST' && req.url === '/calls') { placed.push(JSON.parse(body)); send({ provider_sid: 'CA-live' }); }
        else if (req.url!.endsWith('/control')) { controls.push(JSON.parse(body)); send({ ok: true }); }
        else setTimeout(() => send(snap), 60);
      });
    });
    server.listen(0, '127.0.0.1', () => resolve(server));
  });
  try {
    const cred = await request.post('/api/connectors/phone/credentials', {
      headers: auth, data: { AMUX_CALL_BRIDGE_URL: `http://127.0.0.1:${(bridge.address() as AddressInfo).port}` },
    });
    expect(cred.status(), await cred.text()).toBe(200);
    const made = await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp' } });
    expect(made.status(), await made.text()).toBe(201);

    // From the worker's own Calls tab the call is that worker's; nothing asks whose.
    await page.evaluate((w) => (window as any).openPeek(w), worker);
    await page.locator('#peek-tab-calls').scrollIntoViewIfNeeded();
    await page.locator('#peek-tab-calls').click();
    await expect(page.locator('#callsp-list')).toContainText('No calls yet');
    await page.locator('#callsp-bar .calls-new').click();
    await expect(page.locator('#calls-new-worker')).toHaveCount(0);
    await page.locator('#calls-new-to').fill('12');
    await page.locator('#calls-new-goal').fill('Book a table for two');
    await page.locator('#calls-new-context').fill('Friday around seven');
    await page.locator('#modal-btns .btn.primary').click();
    // A refused call gives the words back.
    await expect(page.locator('#calls-new-goal')).toHaveValue('Book a table for two');
    expect(placed).toHaveLength(0);
    await page.locator('#calls-new-to').fill('+1 212 555 0100');
    await page.locator('#modal-btns .btn.primary').click();
    await expect.poll(() => placed.length).toBe(1);
    expect(placed[0].worker).toBe(worker);
    expect(placed[0].instructions).toContain('Friday around seven');

    // The drawer opens on the new call and follows it.
    const drawer = page.locator('#calls-drawer');
    await expect(drawer.locator('.cx-pill')).toHaveText('dialing');
    await expect(drawer.locator('#calls-hangup')).toContainText('Cancel call');
    const talk = [
      { who: 'agent', text: "Hi, I'm an AI assistant calling for the owner.", t: 0.5 },
      { who: 'action', action: 'pressed', text: '1', t: 2 },
      { who: 'callee', text: 'We only have 8:30.', t: 6 },
      { who: 'action', action: 'asked', text: 'Is 8:30 ok?', qid: 'q1', to: 'owner', t: 8 },
    ];
    set({ phase: 'in_progress', transcript: talk, question: { id: 'q1', text: 'Is 8:30 ok?', to: 'owner' } });
    await expect(drawer.locator('.calls-ask')).toContainText('Is 8:30 ok?', { timeout: 15000 });
    await expect(drawer.locator('.cx-pill')).toHaveText('on the line');
    await expect(drawer.locator('.calls-act[data-action="pressed"]')).toContainText('Pressed 1');

    // A redraw does not take a half-typed answer.
    await drawer.locator('#calls-say').fill('Yes, 8:');
    set({ transcript: [...talk, { who: 'callee', text: 'Are you still there?', t: 12 }] });
    await expect(drawer).toContainText('Are you still there?', { timeout: 15000 });
    await expect(drawer.locator('#calls-say')).toHaveValue('Yes, 8:');
    await drawer.locator('#calls-say').fill('Yes, 8:30 works');
    if (process.env.CALLS_SHOTS) await page.screenshot({ path: `${process.env.CALLS_SHOTS}/live-${testInfo.project.name}.png` });

    // Every control is on screen and a finger's size on a phone.
    const vp = page.viewportSize()!;
    for (const b of await drawer.locator('.calls-live .btn, .calls-live .input').all()) {
      const box = (await b.boundingBox())!;
      expect(box.x + box.width).toBeLessThanOrEqual(vp.width + 1);
      expect(box.y + box.height).toBeLessThanOrEqual(vp.height + 1);
      if (vp.width <= 600) expect(box.height).toBeGreaterThanOrEqual(44);
    }
    await drawer.locator('.calls-say-row .btn').click();
    await expect.poll(() => controls.at(-1)).toMatchObject({ action: 'answer', qid: 'q1', text: 'Yes, 8:30 works' });
    await drawer.locator('#calls-transfer').click();
    await expect.poll(() => controls.at(-1)?.action).toBe('transfer');
    await drawer.locator('#calls-hangup').click();
    await expect.poll(() => controls.at(-1)?.action).toBe('hangup');

    set({ phase: 'ended', question: null, result: { status: 'completed', outcome: 'Booked 8:30', summary: '', duration_s: 42, transcript: talk } });
    await expect(drawer.locator('.cx-pill')).toHaveText('completed', { timeout: 15000 });
    await expect(drawer.locator('.calls-live')).toHaveCount(0);
    await expect(drawer).toContainText('Booked 8:30');
    await drawer.locator('.cx-x').click();
    await expect(page.locator('#callsp-list .calls-row')).toHaveCount(1);
    if (process.env.CALLS_SHOTS) await page.screenshot({ path: `${process.env.CALLS_SHOTS}/worker-${testInfo.project.name}.png` });
  } finally {
    if (!snap.result) set({ phase: 'ended', question: null, result: { status: 'canceled', transcript: [] } });
    await cleanup('delete the worker', () => request.delete(`/api/sessions/${worker}`, { headers: auth }), testInfo);
    await cleanup('stop the live bridge', () => new Promise<void>((r) => { bridge.close(() => r()); (bridge as any).closeAllConnections?.(); }), testInfo);
  }
});
