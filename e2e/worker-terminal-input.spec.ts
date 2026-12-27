// Typing straight into a worker's terminal (owner, 2026-12-25: "make it easy to
// type into the input via worker as if ur typing into term, so for example
// typing / does all the model native stuff").
//
// The e2e server's home is a throwaway with no workers, so the worker is a
// stub and its terminal is a real shell on that server: the page asks for
// {worker}, the route asks the server for a shell, and every key, resize and
// byte after that goes over the real socket. A real worker's terminal is
// crates/amux-server/tests/worker_terminal.rs.
import { test, expect, type Page } from './fixtures';

const A = 'wt-alpha', B = 'wt-beta';
declare const _wt: any;
test.describe.configure({ timeout: 90_000 });

async function boot(page: Page, opts: { running?: boolean; on?: boolean; url?: string } = {}) {
  const asked: any[] = [], released: string[] = [], keys: string[] = [];
  const state = { running: opts.running !== false };
  await page.addInitScript(([on, names]) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    if (on && !sessionStorage.getItem('wt-seeded')) {
      sessionStorage.setItem('wt-seeded', '1');
      for (const n of names) localStorage.setItem('amux_worker_input:' + n, 'terminal');
    }
  }, [!!opts.on, [A, B]] as const);
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [A, B].map(name => (
    { name, dir: '/tmp/wt', running: state.running, status: 'idle', renderer: 'terminal', flags: '', steering: [] })) }));
  await page.route(/\/api\/sessions\/wt-[a-z]+\/peek\?/, r => r.fulfill({ json: {
    name: r.request().url().match(/sessions\/(wt-[a-z]+)/)![1], output: 'DRAWN-OUTPUT', history: '', pane_cols: 100 } }));
  await page.route(/\/api\/terminal\/create$/, async r => {
    const body = r.request().postDataJSON();
    asked.push(body);
    if (!state.running) return r.fulfill({ status: 409, json: { error: body.worker + ' has no running terminal', reason: 'not_running' } });
    return r.continue({ postData: JSON.stringify({ cols: body.cols, rows: body.rows }) });
  });
  page.on('request', q => {
    if (q.method() === 'DELETE' && /\/api\/terminal\/pty-/.test(q.url())) released.push(q.url().split('/').pop()!);
    if (/\/keys$|\/send$/.test(q.url())) keys.push(q.url());
  });
  await page.goto(opts.url || '/');
  await page.waitForFunction(n => typeof (window as any).openPeek === 'function'
    && (globalThis as any).eval('sessions').some((s: any) => s.name === n), A);
  return { asked, released, keys, state };
}
const open = (page: Page, name: string) => page.evaluate(n => (window as any).openPeek(n), name);
const live = (page: Page, name: string) => page.waitForFunction(n => _wt.name === n && _wt.state === 'open' && _wt.id, name, { timeout: 30_000 });
const text = (page: Page) => page.evaluate(() => {
  const b = _wt.term.buffer.active; let out = '';
  for (let i = 0; i < b.length; i++) out += b.getLine(i).translateToString(true) + '\n';
  return out;
});
const phone = (page: Page) => page.viewportSize()!.width <= 600;
async function switchInput(page: Page) {
  if (!phone(page)) { await page.locator('#peek-input-mode-btn').click(); return; }
  await expect(page.locator('#peek-input-mode-btn'), 'a phone keeps its toolbar; the menu has the switch').toBeHidden();
  await page.locator('#peek-worker-menu-btn').click();
  await page.locator('#peek-input-mode-item').click();
}

test('the message box is the default, and one switch each way', async ({ page }, info) => {
  const probe = await boot(page);
  await open(page, A);
  await expect(page.locator('#peek-cmd-input')).toBeVisible();
  await expect(page.locator('#peek-body')).toContainText('DRAWN-OUTPUT');
  expect(probe.asked, 'nobody attaches to a worker by looking at it').toEqual([]);
  await switchInput(page);
  await live(page, A);
  await expect(page.locator('#peek-term .xterm')).toBeVisible();
  await expect(page.locator('#peek-cmd-row')).toBeHidden();
  await expect(page.locator('#peek-body')).toBeHidden();
  expect(probe.asked[0].worker).toBe(A);
  await page.screenshot({ path: info.outputPath('worker-terminal.png') });
  const id = await page.evaluate('_wt.id');
  await switchInput(page);
  await expect(page.locator('#peek-cmd-input')).toBeVisible();
  await expect(page.locator('#peek-body')).toContainText('DRAWN-OUTPUT');
  await expect.poll(() => probe.released, 'the worker is let go').toContain(id);
});

test('the terminal switch is per worker: turning it on for one leaves the others on the message box', async ({ page }) => {
  await boot(page);
  await open(page, A);
  await switchInput(page);
  await live(page, A);
  await open(page, B);
  await expect(page.locator('#peek-cmd-input'), 'the other worker keeps the message box').toBeVisible();
  await expect(page.locator('#peek-term .xterm')).toBeHidden();
  await open(page, A);
  await live(page, A);
  expect(await page.evaluate(() => [localStorage.getItem('amux_worker_input:wt-alpha'), localStorage.getItem('amux_worker_input:wt-beta')]))
    .toEqual(['terminal', null]);
});

test('every key goes to the terminal: /, Tab, Esc, Ctrl+B, Shift+Enter', async ({ page }) => {
  const probe = await boot(page, { on: true });
  await open(page, A);
  await live(page, A);
  await page.locator('#peek-term .xterm').click();
  await page.keyboard.type('stty raw -echo; echo READY; cat -v');
  await page.keyboard.press('Enter');
  await expect.poll(() => text(page), { timeout: 20_000 }).toMatch(/^READY/m);
  await page.keyboard.type('/mo');
  for (const k of ['ArrowUp', 'Escape', 'Control+b', 'Control+a', 'Shift+Tab']) await page.keyboard.press(k);
  await page.keyboard.type('Z');
  await expect.poll(() => text(page)).toContain('/mo^[[A^[^B^A^[[ZZ');
  await expect(page.locator('#peek-overlay'), 'Esc went to the CLI; the view stays').toBeVisible();
  // Enter submits (^M); Shift+Enter is a new line (a bare line feed).
  await page.keyboard.type('one'); await page.keyboard.press('Shift+Enter');
  await page.keyboard.type('two'); await page.keyboard.press('Enter');
  await expect.poll(() => text(page)).toMatch(/one\n\s*two\^M/);
  expect(probe.keys, 'nothing went through the message box or the key chips').toEqual([]);
});

test('switching workers, tabs and closing moves the terminal with them', async ({ page }) => {
  const probe = await boot(page, { on: true });
  await open(page, A); await live(page, A);
  const a = await page.evaluate('_wt.id');
  await open(page, B); await live(page, B);
  await expect.poll(() => probe.released).toContain(a);
  const b = await page.evaluate('_wt.id');
  await page.evaluate(() => (window as any).setPeekTab('messages'));
  await expect.poll(() => probe.released, 'another tab lets go').toContain(b);
  await page.evaluate(() => (window as any).setPeekTab('terminal'));
  await live(page, B);
  const c = await page.evaluate('_wt.id');
  await page.evaluate(() => (window as any).closePeek());
  await expect.poll(() => probe.released, 'closing lets go').toContain(c);
  expect(probe.asked.map(x => x.worker)).toEqual([A, B, B]);
});

test('a dropped socket reconnects; a stopped worker says so and comes back', async ({ page }) => {
  const probe = await boot(page, { on: true });
  await open(page, A); await live(page, A);
  const first = await page.evaluate('_wt.id');
  await page.evaluate(() => _wt.ws.close());
  await page.waitForFunction(f => _wt.state === 'open' && _wt.id && _wt.id !== f, first, { timeout: 20_000 });
  probe.state.running = false;
  await page.evaluate(() => (globalThis as any).eval('fetchSessions()'));
  await page.evaluate(() => _wt.ws.close());
  await expect(page.locator('#peek-term')).toContainText('This worker is stopped.', { timeout: 20_000 });
  await expect(page.getByRole('button', { name: 'Start worker' })).toBeVisible();
  probe.state.running = true;
  await page.evaluate(() => (globalThis as any).eval('fetchSessions()'));
  await live(page, A);
});

test('Find searches the terminal', async ({ page }) => {
  await boot(page, { on: true });
  await open(page, A); await live(page, A);
  await page.evaluate(() => _wt.send('seq -f "ROW_%g" 1 400; echo SEQ_\'\'END\r'));
  await expect.poll(() => text(page), { timeout: 20_000 }).toMatch(/^SEQ_END/m);
  await page.locator('#peek-find-toggle').click();
  await page.locator('#peek-search').fill('ROW_37');
  await expect(page.locator('#peek-search-count')).toHaveText(/\/11$/);
});

test('a dropped file is uploaded and its path typed', async ({ page }) => {
  await boot(page, { on: true });
  await open(page, A); await live(page, A);
  await page.evaluate(() => {
    const dt = new DataTransfer();
    dt.items.add(new File(['hello'], 'wt drop.txt', { type: 'text/plain' }));
    document.getElementById('peek-term')!.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: dt }));
  });
  await expect.poll(async () => (await text(page)).replace(/\n/g, ''), { timeout: 20_000 }).toMatch(/\/\S*drop\.txt/);
  await expect(page.locator('#peek-attach-bar .peek-attach-chip')).toHaveCount(0);
});

test('a Workspace tile is the same view with the same choice', async ({ page }) => {
  await boot(page, { on: true, url: '/?peekEmbed=' + A });
  await live(page, A);
  await expect(page.locator('#peek-term .xterm')).toBeVisible();
  await page.evaluate(n => { localStorage.removeItem('amux_worker_input:' + n);
    window.dispatchEvent(new StorageEvent('storage', { key: 'amux_worker_input:' + n })); }, A);
  await expect(page.locator('#peek-cmd-input'), 'a change in another window reaches this one').toBeVisible();
});

test('the terminal keeps the screen, and a phone has its missing keys', async ({ page }, info) => {
  await boot(page, { on: true });
  await open(page, A); await live(page, A);
  // The grid refits 80 ms after its box changes, and the box settles as the view
  // opens: wait until neither has moved for half a second, then measure.
  await page.waitForFunction(() => {
    const w = window as any, h = (q: string) => document.querySelector(q)!.getBoundingClientRect().bottom;
    const sig = h('#peek-term') + '|' + h('#peek-term .xterm-screen');
    if (w._wtSig !== sig) { w._wtSig = sig; w._wtSigAt = performance.now(); }
    return performance.now() - w._wtSigAt > 500;
  });
  const m = await page.evaluate(() => {
    const box = (id: string) => document.querySelector(id)!.getBoundingClientRect();
    const term = box('#peek-term'), rows = box('#peek-term .xterm-screen'), keys = box('#peek-term-keys');
    return { term_h: term.height, term_bottom: term.bottom, rows_bottom: rows.bottom, keys_h: keys.height, inner_h: innerHeight,
      over: document.documentElement.scrollWidth > innerWidth + 1 };
  });
  await page.screenshot({ path: info.outputPath('worker-terminal-space.png') });
  expect(m.rows_bottom, JSON.stringify(m)).toBeLessThanOrEqual(m.term_bottom + 1);
  expect(m.over, JSON.stringify(m)).toBe(false);
  expect(m.term_h / m.inner_h, JSON.stringify(m)).toBeGreaterThanOrEqual(0.5);
  if (!phone(page)) { expect(m.keys_h).toBe(0); return; }
  expect(m.keys_h, 'one row of keys: ' + JSON.stringify(m)).toBeGreaterThan(40);
  expect(m.keys_h, JSON.stringify(m)).toBeLessThan(60);
  await page.evaluate(() => _wt.send('stty raw -echo; echo READY; cat -v\r'));
  await expect.poll(() => text(page), { timeout: 20_000 }).toMatch(/^READY/m);
  for (const n of ['Slash', 'Shift Tab', 'Escape']) await page.locator('#peek-term-keys').getByRole('button', { name: n, exact: true }).click();
  await expect.poll(() => text(page)).toContain('/^[[Z^[');
});
