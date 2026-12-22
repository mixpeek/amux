import { test, expect } from './fixtures';

// The worker's Chat tab in the chat look (owner, 2026-12-21): a reply is plain
// text across the pane, your message is a soft bubble, everything the
// reply did is one line. It is full width and types into the worker's own
// composer, the one the Terminal tab has (2026-12-22). The global Chat
// draws through the same renderer (chat-sessions.spec.ts).
const NAME = 'chat-look-fixture';
const T0 = Math.floor(Date.now() / 1000) - 600;
const MSGS = [
  { role: 'user', text: 'Why is the deploy waiting?', turn_id: 'a', ts: T0 },
  { role: 'assistant', turn_id: 'a', ts: T0 + 14, duration_ms: 13600, usage: { output_tokens: 180 }, cost_usd: 0.012, thinking: 'Check the gate first.',
    text: 'The gate is **waiting for a slot**. Two pushes are ahead of it:\n\n- `ath-chat`\n- `ath-dict2`\n\n| push | place |\n|---|---|\n| ath-chat | 1 |\n| ath-dict2 | 3 |',
    tool_calls: [{ id: 't1', name: 'Bash', args: '{"command":"amux land --status"}', result: 'place 1 of 9', done: true },
      { id: 't2', name: 'Bash', args: '{"command":"git log -1"}', result: 'abc', done: true },
      { id: 't3', name: 'Read', args: '{"file_path":"/tmp/land.log"}', result: 'missing', done: true, is_error: true }] },
  { role: 'user', text: 'And after that?', turn_id: 'b', ts: T0 + 60 },
  { role: 'assistant', turn_id: 'b', ts: T0 + 64, duration_ms: 4000, text: 'It deploys within a minute of passing CI.' },
];

async function open(page: any) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, (r: any) => r.fulfill({ json: [{ name: NAME, provider: 'claude', chat_companion: true, running: true, status: 'active', dir: '/tmp' }] }));
  await page.route(/\/api\/sessions\/[^/]+\/chat\?/, (r: any) => r.fulfill({ json: { messages: MSGS, cursor: 'c1', busy: false, queued: 0 } }));
  // Held open, as a live stream is. A stream that ends makes the page reconnect and
  // reload the history, which replaces the turn these tests build by hand.
  await page.route(/\/api\/sessions\/[^/]+\/chat\/stream/, () => {});
  await page.goto('/');
  await expect.poll(() => page.evaluate(() => typeof (window as any)._chatRender)).toBe('function');
  await page.evaluate((n: string) => { const w = window as any; w.openPeek(n); w.setPeekTab('chat'); }, NAME);
  await expect(page.locator('#peek-body.peek-chat .chat-msg')).toHaveCount(4, { timeout: 15_000 });
}

test('the worker Chat tab reads as a conversation', async ({ page }, info) => {
  await open(page);
  const reply = page.locator('#peek-body .chat-msg.chat-assistant').first();
  const mine = page.locator('#peek-body .chat-msg.chat-user').first();
  const look = (l: any) => l.locator('.chat-bubble').evaluate((e: HTMLElement) => { const s = getComputedStyle(e); return { bg: s.backgroundColor, border: s.borderTopWidth }; });
  expect(await look(reply), 'a reply has no box').toEqual({ bg: 'rgba(0, 0, 0, 0)', border: '0px' });
  expect((await look(mine)).bg, 'your message has one').not.toBe('rgba(0, 0, 0, 0)');

  // One line for the thinking and all three calls, closed until asked.
  const work = reply.locator('.chat-work');
  await expect(work).toHaveCount(1);
  await expect(work.locator('.chat-work-label')).toHaveText('Worked for 14s · ran 2 commands, read a file, 1 failed');
  // The body, not a card in it: each card is a <details> of its own, and in WebKit
  // the runner asks only the nearest one whether it is open.
  await expect(work.locator('.chat-work-body')).toBeHidden();
  await page.screenshot({ path: info.outputPath('look.png') });
  // Scrolled inside the chat panel first: WebKit's driver cannot scroll that panel itself, and
  // the chat's last layout pass after loading puts it back at the bottom once.
  await expect.poll(() => work.locator('summary').first().evaluate((e: HTMLElement) => {
    e.scrollIntoView({ block: 'center' });
    const r = e.getBoundingClientRect();
    return document.elementFromPoint(r.x + 8, r.y + r.height / 2)?.closest('summary') === e;
  })).toBe(true);
  const at = (await work.locator('summary').first().boundingBox())!;
  if (info.project.use.hasTouch) await page.touchscreen.tap(at.x + 8, at.y + at.height / 2);
  else await work.locator('summary').first().click();
  await expect(work.locator('.chat-tool')).toHaveCount(3);
  await expect(work.locator('.chat-tool').first()).toBeVisible();
  await expect(work).toContainText('Check the gate first.');
  await page.screenshot({ path: info.outputPath('look-open.png') });
  // A reply that used nothing has no work line.
  await expect(page.locator('#peek-body .chat-msg.chat-assistant').nth(1).locator('.chat-work')).toHaveCount(0);

  // Times and buttons: on hover with a mouse, always on a touch screen, and
  // always on the newest reply.
  const shown = (l: any) => l.locator('.chat-meta').evaluate((e: HTMLElement) => getComputedStyle(e).opacity);
  const mouse = await page.evaluate(() => matchMedia('(hover: hover) and (pointer: fine)').matches);
  expect(await shown(page.locator('#peek-body .chat-msg.chat-assistant').nth(1))).toBe('1');
  if (mouse) {
    await page.mouse.move(2, 2);
    await expect.poll(() => shown(reply)).toBe('0');
    await reply.locator('.chat-bubble').hover({ position: { x: 20, y: 60 } });
    await expect.poll(() => shown(reply)).toBe('1');
  } else expect(await shown(reply)).toBe('1');

  // Full width, and the Terminal tab's own composer (owner, 2026-12-22: "make
  // the chat full width and use the same input").
  const body = (await page.locator('#peek-body').boundingBox())!;
  const col = (await page.locator('#peek-body .chat-log').boundingBox())!;
  expect(col.width, 'the chat uses the whole pane').toBeGreaterThan(body.width - 48);
  const inChat = (await page.locator('#peek-cmd-row').boundingBox())!;
  await page.evaluate(() => (window as any).setPeekTab('terminal'));
  await expect(page.locator('#peek-overlay')).not.toHaveClass(/chat-look/);
  const inTerm = (await page.locator('#peek-cmd-row').boundingBox())!;
  expect(Math.abs(inChat.width - inTerm.width), 'one composer, one width').toBeLessThan(2);
  expect(Math.abs(inChat.x - inTerm.x), 'one composer, one place').toBeLessThan(2);
  // Nothing sits on the expand button (owner, 2026-12-22 screenshot).
  await page.locator('#peek-cmd-input').focus();
  if (mouse) {
    const hint = (await page.locator('#peek-keymode-hint').boundingBox())!;
    const grow = (await page.locator('#peek-input-expand').boundingBox())!;
    expect(hint.x + hint.width, 'the key hint sits left of the expand button').toBeLessThanOrEqual(grow.x);
  }
});

test('while it works, one line says what it is doing, and stays open if you opened it', async ({ page }, info) => {
  await open(page);
  await page.evaluate(() => {
    const w = window as any;
    _chat.messages.push({ role: 'user', text: 'Check the log', turn_id: 'live', ts: Date.now() / 1000 - 7 });
    _chat.streaming = w._chatNewTurn({ turn_id: 'live' }); w._chatRender();
    w._chatApply(_chat.streaming, { type: 'thinking', text: 'Look at the tail.' });
    w._chatApply(_chat.streaming, { type: 'tool_input', id: 'x', name: 'Bash', input: '{"command":"tail land.log"}' });
    _chat.streaming.phase = 'tool'; w._chatPaintLive();
  });
  const live = page.locator('#peek-body .chat-live-slot .chat-work');
  await expect(live.locator('.chat-work-label')).toHaveText('Bash tail land.log');
  await expect(live.locator('.chat-work-time')).toHaveText(/^\d+s$/);
  const t = await live.locator('.chat-work-time').innerText();
  await expect(live.locator('.chat-work-time'), 'the clock runs').not.toHaveText(t, { timeout: 4000 });
  await page.screenshot({ path: info.outputPath('live.png') });
  await live.locator('summary').first().click();
  await expect(live.locator('.chat-tool')).toBeVisible();
  // A re-render in the middle, then the end of the reply.
  await page.evaluate(() => { _chat.queued = 1; (window as any)._chatRender(); });
  await expect(live).toHaveJSProperty('open', true);
  await page.evaluate(() => {
    const w = window as any; _chat.queued = 0;
    _chat.messages.push({ role: 'assistant', turn_id: 'live', ts: Date.now() / 1000, duration_ms: 9000, text: 'Nothing wrong in it.', thinking: 'Look at the tail.',
      tool_calls: [{ id: 'x', name: 'Bash', args: '{"command":"tail land.log"}', result: 'ok', done: true }] });
    _chat.streaming = null; w._chatRender();
  });
  const done = page.locator('#peek-body .chat-work[data-turn="live"]');
  await expect(done.locator('.chat-work-label')).toHaveText('Worked for 9.0s · ran a command');
  await expect(done).toHaveJSProperty('open', true);
});
