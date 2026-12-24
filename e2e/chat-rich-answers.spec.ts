import { test, expect, allowUnusedRoute } from './fixtures';

// RICH ANSWERS (owner, 2026-12-23: "the same kind of rich output as chatgpt ...
// for any sort of chat ux in amux"). docs/design/chat-rich-answers.md.
const NAME = 'rich-fixture';
const T0 = Math.floor(Date.now() / 1000) - 600;
const ANSWER = 'It is [Frontline](https://example.com/f), from [canvas/apps](https://github.com/x/y) after [the thread](https://mail.google.com/mail/u/0/#inbox/1).\n\n'
  + '| Project | What happened |\n|---|---|\n| Mineral survey | Prototype built, "18,300" tiles |\n| Proposal | Drafted |\n\n'
  + '```python\ndef go(n):\n    return "x" * n\n```\n\n'
  + 'Walkthrough: [primer.mp4](/tmp/out/primer.mp4), and the code is in [main.rs](/tmp/out/main.rs).';

async function open(page: any, text = ANSWER) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, (r: any) => r.fulfill({ json: [{ name: NAME, provider: 'claude', chat_companion: true, running: true, status: 'active', dir: '/tmp' }] }));
  await page.route(/\/api\/sessions\/[^/]+\/chat\?/, (r: any) => r.fulfill({ json: { messages: [
    { role: 'user', text: 'what is it?', turn_id: 'a', ts: T0 }, { role: 'assistant', turn_id: 'a', ts: T0 + 9, text }], cursor: 'c1', busy: false, queued: 0 } }));
  await page.route(/\/api\/sessions\/[^/]+\/chat\/stream/, () => {});
  await page.goto('/');
  await expect.poll(() => page.evaluate(() => typeof (window as any)._richHtml)).toBe('function');
  await page.evaluate((n: string) => { const w = window as any; w.openPeek(n); w.setPeekTab('chat'); }, NAME);
  await expect(page.locator('#peek-body.peek-chat .chat-msg')).toHaveCount(2, { timeout: 15_000 });
  return page.locator('#peek-body .chat-msg.chat-assistant');
}

test('an answer shows sources, a table, code and the file it hands over', async ({ page }, info) => {
  const a = await open(page);
  await expect(a.locator('a[href*="github.com"] svg.rich-src')).toHaveCount(1);
  await expect(a.locator('a[href*="mail.google.com"] img.rich-src')).toHaveAttribute('src', '/connectors/google-gmail.png');
  await expect(a.locator('a[href*="example.com"] .rich-src'), 'an unknown site gets no icon, and no request for one').toHaveCount(0);
  await expect(a.locator('.chat-code-lang')).toHaveText('Python');
  await expect.poll(() => page.evaluate(() => !!(window as any).hljs)).toBe(true);
  await expect(a.locator('.rich-file'), 'the video is a card; source code is not').toHaveCount(1);
  await expect(a.locator('.rich-file-n')).toHaveText('primer.mp4');
  await expect(a.locator('.rich-file-k')).toHaveText('Video · MP4');
  await page.screenshot({ path: info.outputPath('rich.png') });

  // Nothing pushes the page sideways, and a thumb can hit every control on a phone.
  expect(await page.locator('#peek-body').evaluate(e => e.scrollWidth - e.clientWidth)).toBeLessThanOrEqual(1);
  if (page.viewportSize()!.width <= 600) for (const b of await a.locator('.rich-btn, .rich-file .btn, .chat-code-copy').all()) {
    const h = await b.evaluate((e: HTMLElement) => Math.min(e.offsetHeight, e.offsetWidth));
    expect(h).toBeGreaterThanOrEqual(44);
  }

  const opened = page.evaluate(() => new Promise(r => { (window as any).openFilePreview = (p: string) => r(p); }));
  await a.locator('.rich-file .btn').first().click();
  expect(await opened).toBe('/tmp/out/primer.mp4');
  await a.locator('.rich-file-more').click();
  await expect(page.locator('#file-ctx-menu [data-act="copy"]')).toBeVisible();
  await page.keyboard.press('Escape');
});

test('a table copies, opens full screen and downloads as CSV', async ({ page }, info) => {
  const a = await open(page);
  await page.evaluate(() => {
    (window as any)._got = [];
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: {
      write: async (items: any[]) => { (window as any)._got.push(await (await items[0].getType('text/plain')).text()); }, writeText: async (t: string) => { (window as any)._got.push(t); } } });
  });
  if (await page.evaluate(() => matchMedia('(hover: hover)').matches)) await a.locator('.rich-table').hover();   // a touch screen always shows the buttons
  await a.getByRole('button', { name: 'Copy table' }).click();
  await expect.poll(() => page.evaluate(() => (window as any)._got[0])).toBe('Project\tWhat happened\nMineral survey\tPrototype built, "18,300" tiles\nProposal\tDrafted');
  await a.getByRole('button', { name: 'Expand table' }).click();
  await expect(page.locator('#rich-full td')).toHaveCount(4);
  await page.screenshot({ path: info.outputPath('table.png') });
  const [dl] = await Promise.all([page.waitForEvent('download'), page.getByRole('button', { name: 'Download CSV' }).click()]);
  expect(dl.suggestedFilename()).toBe('table.csv');
  await page.keyboard.press('Escape');
  await expect(page.locator('#rich-full')).toHaveCount(0);
  await expect(page.locator('#peek-overlay'), 'Escape closed the table, not the worker').toBeVisible();
});

test('the same layer draws Messages, Home and Ask; many files stay a list; a script never runs', async ({ page }) => {
  await open(page);
  const has = await page.evaluate((md: string) => {
    const w = window as any, n = (h: string) => { const d = document.createElement('div'); d.innerHTML = h; return ['.rich-table', '.chat-code', '.rich-file', '.rich-src'].map(q => d.querySelectorAll(q).length); };
    const ask = w._askFormat(md);
    return { post: n(w._cvBodyHtml({ body: md, author_key: 'worker:x', mentions: [] })), mine: n(w._cvBodyHtml({ body: md, author_key: 'person:owner', mentions: [] })),
      home: n(w._homeAnswerHtml(md)), ask: n(typeof ask === 'string' ? ask : ask.outerHTML) };
  }, ANSWER);
  expect(has.post).toEqual([1, 1, 1, 2]);
  expect(has.mine, 'your own post has no card').toEqual([1, 1, 0, 2]);
  expect(has.home).toEqual([1, 1, 1, 2]);
  expect(has.ask.slice(0, 2)).toEqual([1, 1]);
  // A picture is drawn in place; the PDF beside it still gets its card. A link to a page of amux stays one.
  const mixed = await page.evaluate(() => {
    const d = document.createElement('div');
    d.innerHTML = (window as any)._cvBodyHtml({ body: '[shot.png](/tmp/out/shot.png) and [notes.pdf](/tmp/out/notes.pdf), [stats](/api/logs/stats)', author_key: 'worker:x', mentions: [] });
    return { cards: [...d.querySelectorAll('.rich-file-n')].map(e => e.textContent), file: d.querySelector('[data-path$="notes.pdf"], [data-file$="notes.pdf"]') !== null, page: d.querySelector('a[href="/api/logs/stats"]') !== null };
  });
  expect(mixed).toEqual({ cards: ['notes.pdf'], file: true, page: true });
  const odd = await page.evaluate(() => {
    const w = window as any, d = document.createElement('div');
    d.innerHTML = w._chatMarkdown([1, 2, 3, 4, 5].map(i => `[f${i}.pdf](/tmp/f${i}.pdf)`).join(' '), { files: true });
    const cards = d.querySelectorAll('.rich-file').length;
    d.innerHTML = w._chatMarkdown('```html\n<img src=x onerror="window._pwned=1">\n```\n\n[a<img src=x onerror="window._pwned=1">.pdf](/tmp/a.pdf)', { files: true });
    return { cards, handlers: d.querySelectorAll('[onerror]').length, code: d.querySelector('pre')!.textContent };
  });
  expect(odd.cards).toBe(0);
  expect(odd.handlers).toBe(0);
  expect(odd.code).toContain('<img src=x');
  expect(await page.evaluate(() => (window as any)._pwned)).toBeUndefined();
  allowUnusedRoute(page, /\/api\/sessions\/[^/]+\/chat\/stream/);
});
