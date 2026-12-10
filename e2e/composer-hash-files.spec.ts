// # in a worker composer lists recently opened files (AF-1779, owner request
// MSG-138841: "typing # opens a lookup of files relevant to the current
// worker ... the files I opened recently, both amux-wide and in this worker,
// with this worker's ranked first"). The list reads amux_files_recent, the
// Files view's Recent store, which now tags an entry with the worker it was
// opened from. Picking a file inserts `@/abs/path`, the form the composer
// already appends for attachments.
//
// Trigger: # at the start or after whitespace, with no whitespace or # before
// the caret. A heading `# Title` and `issue#12` must not open it.
import { test, expect, Page } from './fixtures';

const ME = 'hf-me', OTHER = 'hf-other';
const workers = [
  { name: ME, provider: 'claude', running: true, status: 'idle', dir: '/tmp' },
  { name: OTHER, provider: 'claude', running: true, status: 'idle', dir: '/tmp' },
];
const t = Date.now();
// Newest first, as _filesRecentAdd writes them.
const RECENT = [
  { path: '/repo/other/zeta.md', type: 'file', at: t - 1000, worker: OTHER },
  { path: '/repo/a/alpha.ts', type: 'file', at: t - 2000, worker: ME },
  { path: '/repo/b/beta.rs', type: 'file', at: t - 3000 },
  { path: '/repo/a', type: 'dir', at: t - 3500, worker: ME },
  { path: '/repo/a/gamma.py', type: 'file', at: t - 4000, worker: ME },
  { path: '/repo/other/delta.json', type: 'file', at: t - 5000, worker: OTHER },
];

async function boot(page: Page) {
  await page.addInitScript((recent) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_files_recent', JSON.stringify(recent));
  }, RECENT);
  // The session poll would replace the two fake workers with the test server's real (empty) list.
  await page.route(/\/api\/sessions(?:\?.*)?$/, (r) => r.fulfill({ json: workers }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any)._hashQuery === 'function');
}

async function peek(page: Page, worker: string) {
  await page.evaluate(([w, name]) => {
    (0, eval)('sessions=' + JSON.stringify(w) + '; render();');
    (window as any).openPeek(name);
    (window as any)._stopPeekPoll();
  }, [workers, worker] as const);
  const inp = page.locator('#peek-cmd-input');
  await expect(inp).toBeVisible();
  await inp.fill('');
  return inp;
}

const rowPaths = (page: Page) =>
  page.locator('#slash-ac-list .hash-item').evaluateAll(els => els.map(e => (e as HTMLElement).dataset.path || ''));

test('# lists recent files with this worker\'s first, and typing filters', async ({ page }, info) => {
  await boot(page);
  const inp = await peek(page, ME);
  await inp.pressSequentially('#');
  const list = page.locator('#slash-ac-list');
  await expect(list).toHaveClass(/open/);
  // This worker's files (newest first), then everything else (newest first). No folders.
  expect(await rowPaths(page)).toEqual(['/repo/a/alpha.ts', '/repo/a/gamma.py', '/repo/other/zeta.md', '/repo/b/beta.rs', '/repo/other/delta.json']);
  await expect(list.locator('.hash-mine')).toHaveCount(2);
  await expect(list.locator('.ac-section')).toHaveText(['Opened in hf-me', 'Opened elsewhere']);

  if (info.project.name === 'mobile') {
    // Fits the 375px screen and every row is a 44px touch target.
    const box = await list.boundingBox();
    expect(box!.x).toBeGreaterThanOrEqual(0);
    expect(box!.x + box!.width).toBeLessThanOrEqual(375 + 0.5);
    for (const h of await list.locator('.hash-item').evaluateAll(els => els.map(e => e.getBoundingClientRect().height)))
      expect(h).toBeGreaterThanOrEqual(44);
    const shot = process.env.HASH_SHOT;
    if (shot) await page.screenshot({ path: shot });
  }

  await inp.pressSequentially('gam');
  expect(await rowPaths(page)).toEqual(['/repo/a/gamma.py']);
  await inp.press('Backspace'); await inp.press('Backspace'); await inp.press('Backspace');
  await inp.pressSequentially('other');   // no file NAME matches: the folder path does
  expect(await rowPaths(page)).toEqual(['/repo/other/zeta.md', '/repo/other/delta.json']);
  await inp.pressSequentially('qqq');
  await expect(list).not.toHaveClass(/open/);
});

test('the other worker sees its own files first', async ({ page }) => {
  await boot(page);
  const inp = await peek(page, OTHER);
  await inp.pressSequentially('#');
  expect(await rowPaths(page)).toEqual(['/repo/other/zeta.md', '/repo/other/delta.json', '/repo/a/alpha.ts', '/repo/b/beta.rs', '/repo/a/gamma.py']);
});

test('arrow + Enter and a tap insert the file reference', async ({ page }) => {
  await boot(page);
  const inp = await peek(page, ME);
  await inp.pressSequentially('look at #ga');
  await inp.press('ArrowDown');
  await inp.press('Enter');
  await expect(inp).toHaveValue('look at @/repo/a/gamma.py ');
  await expect(page.locator('#slash-ac-list')).not.toHaveClass(/open/);

  await inp.pressSequentially('and #be');
  await page.locator('#slash-ac-list .hash-item', { hasText: 'beta.rs' }).click();
  await expect(inp).toHaveValue('look at @/repo/a/gamma.py and @/repo/b/beta.rs ');
  // The @ worker list still works beside it.
  await inp.pressSequentially('@hf-o');
  await expect(page.locator('#slash-ac-list .at-item:not(.hash-item)')).toHaveCount(1);
});

test('a heading, a # inside a word and ## do not open the file list', async ({ page }) => {
  await boot(page);
  const inp = await peek(page, ME);
  const list = page.locator('#slash-ac-list');
  // Each text's word after the # would match a recent file if it triggered.
  for (const typed of ['# alpha', 'issue#alpha', '## alpha', 'a #alpha c']) {
    await inp.fill('');
    await inp.pressSequentially(typed);
    await expect(list, typed).not.toHaveClass(/open/);
  }
  // Control: the same composer opens on a bare # after a space.
  await inp.fill('');
  await inp.pressSequentially('see #');
  await expect(list).toHaveClass(/open/);
});

test('a file opened from a worker is recorded as that worker\'s', async ({ page }) => {
  await boot(page);
  await page.route(/\/api\/fs\/opened$/, r => r.fulfill({ json: { ok: true } }));
  await peek(page, OTHER);
  await page.evaluate(() => (window as any)._feRecordOpen('/repo/new/opened-here.md'));
  const stored = await page.evaluate(() => JSON.parse(localStorage.getItem('amux_files_recent') || '[]'));
  expect(stored[0]).toMatchObject({ path: '/repo/new/opened-here.md', type: 'file', worker: OTHER });
  expect(stored.length).toBe(RECENT.length + 1);
});

test('the card composer offers the same list, ranked for its worker', async ({ page }, info) => {
  test.skip(info.project.name === 'mobile', 'cards render collapsed on the phone; the peek composer is the phone path');
  await boot(page);
  await page.evaluate((w) => { (0, eval)('sessions=' + JSON.stringify(w) + '; render();'); }, workers);
  const inp = page.locator('#input-' + OTHER);
  if (!(await inp.isVisible())) await page.evaluate((n) => (window as any).toggle(n), OTHER);
  await expect(inp).toBeVisible();
  await inp.pressSequentially('#');
  const paths = await page.locator('#card-ac-' + OTHER + ' .hash-item').evaluateAll(els => els.map(e => (e as HTMLElement).dataset.path));
  expect(paths.slice(0, 2)).toEqual(['/repo/other/zeta.md', '/repo/other/delta.json']);
  await inp.press('ArrowDown');
  await inp.press('Enter');
  await expect(inp).toHaveValue('@/repo/other/zeta.md ');
});

test('the trigger rule: # at the start or after whitespace, then no space or # before the caret', async ({ page }) => {
  await boot(page);
  const cases: [string, string | null][] = [
    ['#', ''], ['#alp', 'alp'], ['see #src/a', 'src/a'], ['line one\n#x', 'x'], ['tab\t#x', 'x'],
    ['# Title', null], ['# ', null], ['issue#12', null], ['a#b', null], ['## x', null], ['##', null], ['#a b', null], ['no hash', null],
  ];
  const got = await page.evaluate((cs) => cs.map(([v]) => {
    const r = (window as any)._hashQuery({ value: v, selectionStart: v.length });
    return r ? r.q : null;
  }), cases);
  expect(got).toEqual(cases.map(([, q]) => q));
});
