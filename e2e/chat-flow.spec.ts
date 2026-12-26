// How a chat moves (owner, 2026-12-25: "optimize the chat ui, streaming too ...
// formatting, padding etc. look at how chatgpt/claude do it", and a chat whose
// last words were "Waiting on that query" with no answer after it).
import { test, expect, allowUnusedRoute } from './fixtures';

const NAME = 'chat-flow-fixture', KEY = NAME + '@chat';
const T0 = Math.floor(Date.now() / 1000) - 6000;
const RICH = '# Deploy status\n\nThe gate is **waiting for a slot**. Two pushes are ahead of it.\n\n## What is next\n\n1. The land finishes\n2. The builder picks it up, as `scripts/rust-auto-build.sh` does\n\n| push | place |\n|---|---|\n| ath-chat | 1 |\n| ath-dict2 | 3 |\n\n> A quoted line.\n\n```rust\nfn main() {\n    println!("ok");\n}\n```\n\nThat is all of it.';
const page1 = Array.from({ length: 60 }, (_, i) => ({ id: 101 + i, role: i % 2 ? 'assistant' : 'user', turn_id: 'n' + (i >> 1), ts: T0 + 3000 + i, text: i === 59 ? RICH : (i % 2 ? 'Answer ' : 'Question ') + i }));
const page0 = Array.from({ length: 10 }, (_, i) => ({ id: 1 + i, role: i % 2 ? 'assistant' : 'user', turn_id: 'o' + (i >> 1), ts: T0 + i, text: 'Old ' + i }));

async function open(page: any) {
  const warm: string[] = [];
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, (r: any) => r.fulfill({ json: [{ name: NAME, provider: 'claude', chat_companion: true, running: true, status: 'idle', dir: '/tmp' }] }));
  await page.route(/\/api\/sessions\/[^/]+\/chat\?/, (r: any) => r.fulfill({ json: /before=/.test(r.request().url())
    ? { messages: page0, has_more: false } : { messages: page1, has_more: true, cursor: 'e:0', busy: false, queued: 0 } }));
  // Held open, as a live stream is; a stream that ends reloads the history.
  await page.route(/\/api\/sessions\/[^/]+\/chat\/stream/, () => {});
  allowUnusedRoute(page, /\/chat\/warm$/);   // only the test that types asks for it
  await page.route(/\/chat\/warm$/, (r: any) => { warm.push(decodeURIComponent(new URL(r.request().url()).pathname)); return r.fulfill({ json: { ok: true, warm: 'starting' } }); });
  await page.goto('/');
  await expect.poll(() => page.evaluate(() => typeof (window as any)._chatRender)).toBe('function');
  await page.evaluate((n: string) => { const w = window as any; w.openPeek(n); w.setPeekTab('chat'); }, NAME);
  await expect(page.locator('#peek-body .chat-msg')).toHaveCount(60, { timeout: 15_000 });
  return warm;
}
const ev = (page: any, m: any) => page.evaluate(([k, m]: any) => (window as any)._chatOnEvent(k, m), [KEY, m]);

test('a reply keeps its place and rhythm from its first word to its last', async ({ page }, info) => {
  await open(page);
  await page.screenshot({ path: info.outputPath('rich.png') });
  const kept = await page.evaluateHandle(() => document.querySelectorAll('#peek-body .chat-msg')[59]);
  await ev(page, { type: 'user', turn_id: 'L', text: 'go', ts: Date.now() / 1000 });
  await page.evaluate(() => {
    const w = window as any; w.__seen = [];
    const tick = () => {
      const n = document.querySelector('.chat-live-md')?.textContent?.length || 0;
      if (n !== w.__seen.at(-1)) w.__seen.push(n);
      if (!w.__stop) requestAnimationFrame(tick);
    };
    tick();
  });
  await ev(page, { type: 'delta', turn_id: 'L', text: 'A burst of words that came at once. '.repeat(12) });
  await expect.poll(() => page.evaluate(() => document.querySelector('.chat-live-md')?.textContent?.trim().length)).toBe(36 * 12 - 1);
  const seen: number[] = await page.evaluate(() => { (window as any).__stop = true; return (window as any).__seen; });
  expect(seen.length, 'one burst is spread over several frames: ' + seen).toBeGreaterThan(3);

  await ev(page, { type: 'delta', turn_id: 'L', text: '\n\n## A heading\n\n- one\n- two\n\nLast words.' });
  await ev(page, { type: 'phase', turn_id: 'L', phase: 'answered' });
  await expect(page.locator('.chat-live-slot .chat-msg')).toHaveClass(/is-answered/);
  await expect(page.locator('.chat-live-slot .chat-stop'), 'nothing left to stop').toBeHidden();
  const live = await page.evaluate(() => (document.querySelector('.chat-live-md') as HTMLElement).getBoundingClientRect().height);
  const text = await page.evaluate(() => (0, eval)('_chat.streaming.text'));
  await ev(page, { type: 'done', turn_id: 'L', message: { role: 'assistant', turn_id: 'L', text, ts: Date.now() / 1000 } });
  const done = await page.locator('#peek-body .chat-assistant .chat-bubble').last().evaluate((e: HTMLElement) => e.getBoundingClientRect().height);
  expect(Math.abs(done - live), `streamed ${live}px, finished ${done}px`).toBeLessThanOrEqual(2);
  expect(await kept.evaluate((e: any) => document.contains(e)), 'an earlier message is not drawn again').toBe(true);
});

test('an answer that comes after the turn is shown, and says it is coming', async ({ page }, info) => {
  await open(page);
  await ev(page, { type: 'background', turns: ['n29'] });
  await expect(page.locator('#peek-body .chat-background')).toContainText('Still working in the background');
  await page.screenshot({ path: info.outputPath('waiting.png') });
  await ev(page, { type: 'followup', message: { role: 'assistant', turn_id: 'n29+2', follows: 'n29', text: 'The query finished: 42.' } });
  await ev(page, { type: 'background', turns: [] });
  await expect(page.locator('#peek-body .chat-msg').last()).toContainText('The query finished: 42.');
  await expect(page.locator('#peek-body .chat-background')).toHaveCount(0);
});

test('earlier messages load above without moving the page', async ({ page }) => {
  await open(page);
  await page.evaluate(() => { const b = document.getElementById('peek-body')!; b.dispatchEvent(new WheelEvent('wheel', { deltaY: -9000, bubbles: true })); b.scrollTop = 0; (0, eval)('_chat.onScroll()'); });
  await expect(page.locator('#peek-body .chat-msg')).toHaveCount(70);
  await expect(page.locator('#peek-body .chat-earlier')).toHaveCount(0);
  const y = await page.locator('#peek-body .chat-msg').nth(10).evaluate((e: HTMLElement) => e.getBoundingClientRect().top - document.getElementById('peek-body')!.getBoundingClientRect().top);
  expect(y, 'the message that was at the top is still near it').toBeGreaterThan(-20);
  expect(y).toBeLessThan(140);
});

test('an attached picture is shown, not its path', async ({ page }, info) => {
  await page.route(/\/api\/file\/raw/, (r: any) => r.fulfill({ contentType: 'image/svg+xml', body: '<svg xmlns="http://www.w3.org/2000/svg" width="320" height="180"><rect width="320" height="180" fill="#88a"/></svg>' }));
  await open(page);
  await ev(page, { type: 'user', turn_id: 'P', ts: Date.now() / 1000, text: 'What is this in the board? @/Users/o/.amux/uploads/bde025d5736c-image.png' });
  const mine = page.locator('#peek-body .chat-user').last();
  await expect(mine.locator('img.cv-thumb')).toBeVisible();
  await expect(mine.locator('.chat-bubble')).toHaveText('What is this in the board?');
  await page.screenshot({ path: info.outputPath('attached.png') });
  expect(await page.evaluate(() => (window as any)._chatTitle('What is this in the board? @/Users/o/.amux/uploads/bde02'))).toBe('What is this in the board?');
});

test('typing asks for the next turn once', async ({ page }) => {
  const warm = await open(page);
  await page.locator('#peek-cmd-input').click();
  await page.locator('#peek-cmd-input').pressSequentially('is it done');
  await expect.poll(() => warm.length).toBe(1);
  expect(warm[0]).toBe('/api/sessions/' + KEY + '/chat/warm');
});
