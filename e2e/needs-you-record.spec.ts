// Owner, 2026-12-20: a needs-you card must be decidable by someone with no
// context. The card shows who the message goes to, how, and how it starts,
// read from the held record (api/needs_you_record.rs), in the card detail and
// in the triage panel. Reading it leaves the message held.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a held message shows its recipient and opening lines on the card, at phone width', async ({ page, request }, info) => {
  const W = `rec-${info.project.name}-${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.setViewportSize({ width: 375, height: 800 });
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  expect((await request.post('/api/sessions', { headers: auth, data: { name: W, dir: '/tmp', start: false } })).status()).toBe(201);
  const held = await request.post('/api/outbound', {
    headers: { ...auth, 'X-Amux-Session': W },
    data: { channel: 'linkedin', action: 'dm', to: 'Record Reader', target_url: 'https://www.linkedin.com/in/record-reader',
      text: 'Hi, this is the opening line the owner reads first.', reason: 'they asked for a walkthrough' },
  });
  expect(held.ok(), await held.text()).toBeTruthy();
  const id = (await held.json()).id as string;
  try {
    let card = '';
    await expect.poll(async () => {
      const rows = await (await request.get('/api/board?status=needsyou&slim=0', { headers: auth })).json();
      card = rows.find((r: any) => String(r.desc || '').includes(`outbound:${id} `))?.id || '';
      return card;
    }).not.toBe('');
    const detail = await (await request.get(`/api/board/${card}`, { headers: auth })).json();
    expect(detail.owner_record.fields.find((f: any) => f.label === 'To').value).toBe('Record Reader');

    await page.evaluate(c => (window as any).openBoardDetail(c), card);
    const box = page.locator('#bd-owner-record');
    await expect(box).toBeVisible();
    await expect(box).toContainText('Record Reader');
    await expect(box).toContainText('linkedin dm');
    await expect(box.locator('pre')).toContainText('the opening line the owner reads first');
    // It comes before the card's own text, and stays inside the screen.
    const b = (await box.boundingBox())!;
    const d = (await page.locator('#bd-description-card').boundingBox())!;
    expect(b.y).toBeLessThan(d.y);
    expect(b.x + b.width).toBeLessThanOrEqual(376);
    await page.screenshot({ path: info.outputPath('needs-you-record-375.png') });
    // Hidden with the other tabs, back with Details.
    await page.evaluate(() => (window as any).boardDetailTab('files'));
    await expect(box).toBeHidden();
    await page.evaluate(() => (window as any).boardDetailTab('preview'));
    await expect(box).toBeVisible();

    const after = await (await request.get(`/api/outbound/${id}`, { headers: auth })).json();
    expect(after.state, 'reading a card decides nothing').toBe('held');
  } finally {
    await cleanup('reject the seeded outbound request', () => request.post(`/api/outbound/${id}/reject`, { headers: auth, data: {} }), info);
    await cleanup('delete the record worker', () => request.post(`/api/sessions/${encodeURIComponent(W)}/delete`, { headers: auth, data: {} }), info);
  }
});

test('the triage panel shows the record, and says when a field is missing', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.setViewportSize({ width: 375, height: 800 });
  const queue = [{ key: 'card:RC-1', kind: 'card', card: 'RC-1', title: 'Buy a phone line', worker: 'rec', status: 'needsyou',
    ask_type: 'budget', question: 'Buy a phone line?', unblocks: '', category: 'money', rank: 0, since: Math.floor(Date.now() / 1000), context: 'worker text', chips: [] }];
  await page.route('**/api/needs-input', r => r.fulfill({ json: { items: queue, count: 1, snoozed: [], measured: true, n_considered: 1 } }));
  // Seven messages in a batch: five shown, the other two folded. Two options: two buttons.
  const messages = Array.from({ length: 7 }, (_, n) => ({ id: `TCH-${n}`, to: `Person ${n}`, channel: 'linkedin dm', opening: `Hello ${n}` }));
  await page.route('**/api/board/RC-1', r => r.fulfill({ json: { id: 'RC-1', status: 'needsyou', owner_record: { kind: 'money', total: 7, messages,
    options: ['Tello, $5 a month', 'Mint, $15 a month'],
    fields: [{ label: 'Amount', value: null, missing: 'the request does not state an amount' }, { label: 'For', value: 'Buy a phone line?' }] } } }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openNeedsInput === 'function');
  await page.evaluate(async () => { await (window as any)._niFetch(); await (window as any).openNeedsInput(); });
  // The mocked worker is not running, so the card sits behind "Show 1 more".
  await page.locator('#ni-older-toggle').click();
  const rec = page.locator('#ni-body .owner-record');
  await expect(rec).toContainText('Missing: the request does not state an amount');
  const b = (await rec.boundingBox())!;
  expect(b.x + b.width).toBeLessThanOrEqual(376);
  const body = page.locator('#ni-body');
  await expect(body.locator('.or-option')).toHaveCount(2);
  const o = (await body.locator('.or-options').boundingBox())!;
  expect(o.x + o.width).toBeLessThanOrEqual(376);
  await expect(body.locator('details.or-rest summary')).toHaveText('The other 2 messages');
  await expect(body.getByText('Hello 6')).toBeHidden();
  await body.locator('details.or-rest summary').click();
  await expect(body.getByText('Hello 6')).toBeVisible();
  await page.screenshot({ path: test.info().outputPath('needs-you-triage-375.png') });
});
