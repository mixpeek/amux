// Worker names in messages are links (owner, 2026-12-10: "anytime a worker
// references another worker by name, that name is a link"). One helper,
// _linkifyWorkerNames, runs on a Messages post and on a row of a worker's
// Messages tab. `@name` always links; a bare name links only when it has a -,
// _ or digit, so a worker called `amux` leaves the word "amux" alone. Names in
// a path, in a code block and in an existing link stay text. A click opens the
// worker. Each rule below has its own assertion, so breaking one names it.
import { test, expect, Page } from './fixtures';

const ME = { email: 'owner', key: 'person:owner', kind: 'person', name: 'owner', scope_level: 'global', scope_name: '' };
const LIST = { measured: true, n_considered: 1, me: ME,
  channels: [{ conv: 'g:amux', name: 'amux', unread: 0, mentions: 0, last_ts: 0 }],
  people: [{ conv: 'p:owner|owner', email: 'owner', name: 'owner', me: true, online: true, unread: 0, mentions: 0 }],
  workers: [] };
const SESSIONS = [
  { name: 'amux-trial-sync', running: true, status: 'idle', dir: '/tmp/wk-a' },
  { name: 'amux', running: true, status: 'idle', dir: '/tmp/wk-b' },
];
const BODY = [
  'ready: tell amux-trial-sync the branch is pushed, cc `amux-trial-sync`.',
  'Ask @amux about it; amux the word stays text.',
  'see /Users/x/.worktrees/amux-trial-sync/notes and amux-trial-sync.md',
  '```',
  'amux send amux-trial-sync "hi"',
  '```',
].join('\n');

async function setup(page: Page) {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: SESSIONS }));
  await page.route(/\/api\/conversations(\?.*)?$/, r => r.fulfill({ json: LIST }));
  await page.route(/\/api\/conversations\/[^/]+\/posts(\?.*)?$/, r => r.fulfill({ json: {
    measured: true, n_considered: 1, people: [ME], workers: [], mentionable_workers: [], typing: [],
    posts: [{ id: 1, conv: 'g:amux', author_key: 'worker:amux-name-links', author_name: 'amux-name-links', body: BODY,
      mentions: ['worker:amux'], deliveries: [], ts: Date.now() }] } }));
  await page.route(/\/api\/conversations\/[^/]+\/(read|typing)$/, r => r.fulfill({ json: { ok: true } }));
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.removeItem('amux_cv_sel'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._cvSelect === 'function'
    && (0, eval)('typeof sessions !== "undefined" && sessions.some(s => s.name === "amux-trial-sync")'));
  await page.evaluate(() => (window as any).switchView('messages'));
  await page.evaluate(() => (0, eval)("_cvSelect('g:amux')"));
}

test('worker names in a Messages post are links, and only the right ones', async ({ page }) => {
  await setup(page);
  const body = page.locator('.cv-post-body').first();
  await expect(body).toBeVisible();
  const links = body.locator('a.wk-name-link');
  // Bare name in prose and inside inline code: both link.
  await expect(body.locator('p > a.wk-name-link[data-worker="amux-trial-sync"]'), 'a bare distinctive name in prose').toHaveCount(1);
  await expect(body.locator('code a.wk-name-link[data-worker="amux-trial-sync"]'), 'a name in inline code').toHaveCount(1);
  // @name links even for a plain-word name.
  await expect(body.locator('a.wk-name-link[data-worker="amux"]'), '@amux links').toHaveText('@amux');
  // Exactly those three: the bare word "amux", the path, the .md file and the code block stay text.
  await expect(links, 'no link from a plain word, a path, a filename or a code block').toHaveCount(3);
  await expect(body.locator('pre a')).toHaveCount(0);
  // The link carries the status dot and opens the worker on a plain click.
  const first = body.locator('p > a.wk-name-link[data-worker="amux-trial-sync"]');
  await expect(first.locator('.md-worker-dot')).toHaveCount(1);
  await page.evaluate(() => { (window as any).__opened = []; (window as any).openPeek = (n: string) => (window as any).__opened.push(n); });
  await first.click();
  await expect.poll(() => page.evaluate(() => (window as any).__opened)).toEqual(['amux-trial-sync']);
});

test('a worker name in a Messages-tab row is a link, and its click does not reach the row', async ({ page }) => {
  await setup(page);
  // The real row builder every Messages list uses (_cmdHistItemHTML), into a host on the page.
  await page.evaluate(() => {
    const host = document.createElement('div');
    host.id = 'wk-row-host';
    host.innerHTML = (0, eval)("_cmdHistItemHTML({ text: 'ping amux-trial-sync about SCHED-1', session: 'amux', time: Date.now(), ts: Date.now() })");
    document.body.prepend(host);
    (window as any).__opened = []; (window as any).__picked = [];
    (window as any).openPeek = (n: string) => (window as any).__opened.push(n);
    (window as any)._pickCmdHistory = (t: string) => (window as any).__picked.push(t);
  });
  const link = page.locator('#wk-row-host .msg-body a.wk-name-link[data-worker="amux-trial-sync"]');
  await expect(link).toHaveCount(1);
  await expect(page.locator('#wk-row-host .msg-body a', { hasText: 'SCHED-1' }), 'the schedule link still renders').toHaveCount(1);
  await link.click();
  await expect.poll(() => page.evaluate(() => (window as any).__opened)).toEqual(['amux-trial-sync']);
  expect(await page.evaluate(() => (window as any).__picked), 'the row did not also insert the text').toEqual([]);
});

// The owner read a reply naming tv-qr-web-plans in a worker's own view and it
// was not a link (2026-12-10): a worker's words reach people through its
// terminal view and its Chat tab as much as through Messages.
test('a worker name in a worker\'s terminal view is a link that opens that worker', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [
    { name: 'wk-peek-a', running: true, status: 'idle', dir: '/tmp/wk-peek-a' }, ...SESSIONS] }));
  await page.route(/\/api\/sessions\/wk-peek-a\/peek\?/, r => r.fulfill({ json: { name: 'wk-peek-a',
    live: '⏺ Ready: tell amux-trial-sync, and see /tmp/amux-trial-sync/x\n', history: '' } }));
  await page.route(/\/api\/sessions\/wk-peek-a\/subagents$/, r => r.fulfill({ json: { session: 'wk-peek-a', subagents: [] } }));
  await page.goto('/', { waitUntil: 'domcontentloaded' });
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function'
    && (0, eval)('typeof sessions !== "undefined" && sessions.some(s => s.name === "amux-trial-sync")'));
  await page.evaluate(() => (window as any).openPeek('wk-peek-a'));
  const link = page.locator('#peek-body a.wk-name-link[data-worker="amux-trial-sync"]');
  await expect(link, 'the name in the terminal text links, the one in the path does not').toHaveCount(1);
  await page.evaluate(() => { (window as any).__opened = []; (window as any).openPeek = (n: string) => (window as any).__opened.push(n); });
  await link.click();
  await expect.poll(() => page.evaluate(() => (window as any).__opened)).toEqual(['amux-trial-sync']);
});

test('a worker name in a Chat reply is a link that opens that worker', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [
    { name: 'wk-chat-a', provider: 'codex', chat_companion: true, running: false, dir: '/tmp/wk-chat-a' }, ...SESSIONS] }));
  await page.goto('/?peekEmbed=wk-chat-a&peekTab=chat');
  await expect(page.locator('#peek-overlay')).toBeVisible();
  await page.waitForFunction(() => typeof (window as any)._chatRender === 'function'
    && (0, eval)('typeof sessions !== "undefined" && sessions.some(s => s.name === "amux-trial-sync")'));
  await page.evaluate(() => {
    const w = window as any;
    w._chatUnmount();
    (0, eval)("_chat.name = 'wk-chat-a@chat'; _chat.streaming = null; _chat.messages = [{ role: 'assistant', text: 'Ask **amux-trial-sync** or @amux; amux stays a word.', ts: Date.now() / 1000 }]");
    document.getElementById('peek-body')!.classList.add('peek-chat');
    w._chatRender();
    w.__opened = []; w.openPeek = (n: string) => w.__opened.push(n);
  });
  const bubble = page.locator('.chat-bubble').last();
  await expect(bubble.locator('a.wk-name-link')).toHaveCount(2);
  await expect(bubble.locator('a.wk-name-link[data-worker="amux"]')).toHaveText('@amux');
  await bubble.locator('a.wk-name-link[data-worker="amux-trial-sync"]').click();
  await expect.poll(() => page.evaluate(() => (window as any).__opened)).toEqual(['amux-trial-sync']);
});
