// The last Chat tab reply sits on the composer, with no blank band under it.
// Owner screenshot, 2026-12-22 (a worker's Chat tab on a phone): about 86px of
// nothing under the last reply. Two always-present slots, one for a reply being
// written and one for queued messages, each took the log's 16px flex gap while
// empty. No real worker is messaged: the session list and history are routed.
import { test, expect } from './fixtures';

const NAME = 'chat-gap-fixture';
const T0 = Math.floor(Date.now() / 1000) - 600;
const MSGS = [
  { role: 'user', text: 'Is the signature done?', turn_id: 'a', ts: T0 },
  { role: 'assistant', turn_id: 'a', ts: T0 + 20, duration_ms: 20000, text: 'Not yet. The signing land is still in line.' },
];

async function open(page: any, queued: number, queue: any[]) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, (r: any) => r.fulfill({ json: [{ name: NAME, provider: 'claude', chat_companion: true, running: true, status: 'active', dir: '/tmp' }] }));
  await page.route(/\/api\/sessions\/[^/]+\/chat\?/, (r: any) => r.fulfill({ json: { messages: MSGS, cursor: 'c1', busy: queued > 0, queued, queue } }));
  // Held open, as a live stream is; a stream that ends reloads the history.
  await page.route(/\/api\/sessions\/[^/]+\/chat\/stream/, () => {});
  await page.goto('/');
  await expect.poll(() => page.evaluate(() => typeof (window as any)._chatRender)).toBe('function');
  await page.evaluate((n: string) => { const w = window as any; w.openPeek(n); w.setPeekTab('chat'); }, NAME);
  await expect(page.locator('#peek-body.peek-chat .chat-log > .chat-msg')).toHaveCount(2, { timeout: 15_000 });
}

// The log's height below its last message, and that message's own height (so a
// hidden panel, where every box reads 0, cannot pass as "no gap").
function measure(page: any) {
  return page.evaluate(() => {
    const log = document.querySelector('#peek-body .chat-log') as HTMLElement;
    const msgs = log.querySelectorAll(':scope > .chat-msg');
    const last = (msgs[msgs.length - 1] as HTMLElement).getBoundingClientRect();
    const slot = document.querySelector('#peek-body .chat-queued-slot') as HTMLElement;
    return { below: Math.round(log.getBoundingClientRect().bottom - last.bottom), lastHeight: Math.round(last.height),
      slotHeight: Math.round(slot.getBoundingClientRect().height), slotText: slot.innerText };
  });
}

test('an idle chat leaves no blank band under its last reply', async ({ page }) => {
  await open(page, 0, []);
  const m = await measure(page);
  expect(m.lastHeight, 'the panel is drawn, so the measurement ran').toBeGreaterThan(0);
  expect(m.below, 'empty live and queued slots take no space').toBeLessThanOrEqual(1);
});

test('a queued message still shows under the last reply', async ({ page }) => {
  await open(page, 1, [{ text: 'And the e2e test?', origin: 'owner', msg_id: 'm-b' }]);
  const m = await measure(page);
  expect(m.slotHeight, 'the queued slot is drawn once it has content').toBeGreaterThan(0);
  expect(m.slotText).toContain('And the e2e test?');
});
