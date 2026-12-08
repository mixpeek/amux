// A message queued behind a running Chat tab reply shows its words, once.
// 2026-12-08, verifying "in worker chat make sure queueing/steering works" on
// the live dashboard: a second message sent mid-reply left the composer and
// showed only as "1 message queued" until its turn began. The server now sends
// the queue with every queue event (chat_worker.rs queue_view). No real worker
// is messaged: the stream events are applied in the page.
import { test, expect } from './fixtures';

async function boot(page: any) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._chatRender === 'function'
    && typeof (window as any)._chatOnEvent === 'function');
  await page.evaluate(() => {
    const g = globalThis as any;
    g.eval('_chatShowing = () => true');
    const chat = g.eval('_chat');
    chat.name = 'q-probe@chat';
    chat.cursor = '';
    chat.streaming = null;
    chat.messages = [{ role: 'user', text: 'first question', turn_id: 't1', msg_id: 'm-a', origin: 'owner', ts: 1 }];
    g.eval('offlineQueue').splice(0, Infinity);
    g._chatRender();
  });
}

function read(page: any) {
  return page.evaluate(() => ({
    queued: [...document.querySelectorAll('#peek-body .chat-queued-msg')].map(e => ({
      text: (e.querySelector('.chat-bubble') as HTMLElement).innerText,
      meta: (e.querySelector('.chat-meta') as HTMLElement).innerText.replace(/\s+/g, ' ').trim(),
    })),
    count: (document.querySelector('#peek-body .chat-queued') as HTMLElement | null)?.innerText || '',
    users: [...document.querySelectorAll('#peek-body .chat-msg.chat-user:not(.chat-queued-msg):not(.chat-pending) .chat-bubble')]
      .map(e => (e as HTMLElement).innerText),
    pending: document.querySelectorAll('#peek-body .chat-pending').length,
  }));
}

test('a queued Chat tab message shows its words until its turn starts, then once as sent', async ({ page }) => {
  await boot(page);
  const ev = (m: any) => page.evaluate((m: any) => (globalThis as any)._chatOnEvent('q-probe@chat', m), m);
  await ev({ type: 'user', turn_id: 't1', text: 'first question', msg_id: 'm-a', origin: 'owner', waiting: 0, queue: [] });
  // The second send, still in this device's outbox while the server's queue event arrives.
  await page.evaluate(() => (globalThis as any).eval('offlineQueue').push({ id: 'op-b', url: '/api/sessions/q-probe%40chat/send',
    timestamp: Date.now(), attempts: 1, attempted_at: Date.now(),
    options: { method: 'POST', body: JSON.stringify({ text: 'second question', msg_id: 'm-b' }) } }));
  await ev({ type: 'queued', ahead: 0, waiting: 1, busy: true, queue: [{ text: 'second question', origin: 'owner', msg_id: 'm-b' }] });
  let r = await read(page);
  expect(r.queued, 'the queued message is listed with its words').toEqual([
    { text: 'second question', meta: 'queued · answered after the current reply' }]);
  expect(r.count).toBe('1 message queued');
  expect(r.pending, 'the outbox copy of a queued message is not a second bubble').toBe(0);
  expect(r.users).toEqual(['first question']);

  // A full re-render (SSE-driven) keeps it.
  await page.evaluate(() => (globalThis as any)._chatRender());
  expect((await read(page)).queued.length).toBe(1);

  // Its turn starts: it moves from the queue into the conversation, once.
  await page.evaluate(() => (globalThis as any).eval('offlineQueue').splice(0, Infinity));
  await ev({ type: 'done', turn_id: 't1', message: { role: 'assistant', text: 'answer one', turn_id: 't1' } });
  await ev({ type: 'user', turn_id: 't2', text: 'second question', msg_id: 'm-b', origin: 'owner', waiting: 0, queue: [] });
  r = await read(page);
  expect(r.queued).toEqual([]);
  expect(r.count).toBe('');
  expect(r.users).toEqual(['first question', 'second question']);
});

test('a stopped chat drops its queued messages from view', async ({ page }) => {
  await boot(page);
  const ev = (m: any) => page.evaluate((m: any) => (globalThis as any)._chatOnEvent('q-probe@chat', m), m);
  await ev({ type: 'queued', ahead: 1, waiting: 2, busy: true, queue: [
    { text: 'one', origin: 'owner', msg_id: 'm-1' }, { text: 'two', origin: 'automation', msg_id: null }] });
  const r = await read(page);
  expect(r.queued.map((q: any) => q.text)).toEqual(['one', 'two']);
  expect(r.queued[1].meta, 'a message the owner did not send says who sent it').toContain('automation');
  await ev({ type: 'stopped', dropped_queued: 2 });
  expect((await read(page)).queued).toEqual([]);
});
