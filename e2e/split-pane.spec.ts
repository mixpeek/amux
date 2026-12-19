// Split is a new pane with a tab of its own (owner, 2026-10-29: "lets
// deprecate split view entirely, i like the split button but i onyl like it
// because it creates a split pane with aen entirely new tab. that should take
// the place of any split view. light when i right click a file"). In the Mac
// app every split asks its pane bridge (webkit.messageHandlers.amuxPane) for a
// new pane; here a stand-in bridge records what it is asked. The in-page split
// never opens, even for a worker that had it open before.
import { test, expect, Page, allowUnusedRoute } from './fixtures';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const DIR = mkdtempSync(join(tmpdir(), 'amux-e2e-splitpane-'));
const FILE = join(DIR, 'plan.md');
writeFileSync(FILE, '# Plan\n');
const W = 'split-pane-w';

async function boot(page: Page, bridge: boolean) {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ name: W, running: true, status: 'idle', dir: DIR }] }));
  await page.route(/\/api\/sessions\/split-pane-w\/peek\?/, r => r.fulfill({ json: { name: W, live: 'see ' + FILE + ' for it\n', history: '' } }));
  await page.route(/\/api\/sessions\/split-pane-w\/subagents$/, r => r.fulfill({ json: { session: W, subagents: [] } }));
  await page.addInitScript(([on, w]) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    // A worker that had the old split open, Files beside the terminal.
    localStorage.setItem('amux_peek_views', JSON.stringify({ [w as string]: { tab: 'terminal', split: true, splitView: 'files' } }));
    (window as any).__splits = [];
    if (on) (window as any).webkit = { messageHandlers: { amuxPane: { postMessage: (m: any) => (window as any).__splits.push(m) } } };
  }, [bridge, W]);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  // Which call closed the worker, for a failure that says it was closed.
  await page.evaluate(() => {
    const w = window as any, close = w.closePeek;
    w.closePeek = function () { w.__closedBy = String(new Error().stack).slice(0, 900); return close.apply(this, arguments); };
  });
  await page.evaluate(n => (window as any).openPeek(n), W);
  await expect(page.locator('#peek-overlay')).toHaveCSS('opacity', '1');
}
const splits = (page: Page) => page.evaluate(() => (window as any).__splits as any[]);

test('in the Mac app, Split opens this page again in a new pane', async ({ page }) => {
  await boot(page, true);
  const btn = page.locator('#peek-split-toggle');
  await expect(btn).toBeVisible();
  // Red twice on CI with the button hidden again after this point, and never
  // here: say what hid it, since "not visible" does not.
  await btn.click({ timeout: 15_000 }).catch(async e => {
    const why = await page.evaluate(() => {
      const hid: string[] = [];
      for (let el = document.getElementById('peek-split-toggle'); el; el = el.parentElement) {
        const c = getComputedStyle(el), r = el.getBoundingClientRect();
        if (c.display === 'none' || c.visibility === 'hidden' || !r.width || !r.height) hid.push(`${el.id || el.className || el.tagName} ${c.display}/${c.visibility} ${Math.round(r.width)}x${Math.round(r.height)}`);
      }
      return JSON.stringify({ hid, overlay: document.getElementById('peek-overlay')?.className, body: document.body.className, hash: location.hash, closedBy: (window as any).__closedBy,
        view: (0, eval)('activeView'), worker: (0, eval)('peekSession'), workers: (0, eval)('sessions.map(s => s.name)') });
    });
    throw new Error('Split was hidden: ' + why + '\n' + e);
  });
  const s = await splits(page);
  expect(s.length).toBe(1);
  expect(s[0].op).toBe('split');
  expect(new URL(s[0].url).hash).toContain('peek=' + W);
  await expect(page.locator('#peek-split-wrap')).not.toHaveClass(/split-active/);
});

test('in the Mac app, a file opens in a new pane from its right-click menu', async ({ page }) => {
  await boot(page, true);
  const n = await page.evaluate(p => {
    const body = document.getElementById('peek-body')!;
    body.innerHTML = (window as any)._peekHtml('see ' + p + ' for it\n');
    const link = body.querySelector('.file-link, .md-link') as HTMLElement;
    const r = link.getBoundingClientRect();
    link.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: r.left + 4, clientY: r.top + 4 }));
    return 1;
  }, FILE);
  expect(n).toBe(1);
  await page.locator('#file-ctx-menu .card-menu-item', { hasText: 'Open in split pane' }).click();
  await expect.poll(() => splits(page).then(s => s.length)).toBe(1);
  const s = await splits(page);
  expect(decodeURIComponent(new URL(s[0].url).hash)).toBe('#path=' + FILE);
  await expect(page.locator('#peek-split-wrap')).not.toHaveClass(/split-active/);
});

test('in the Mac app, File browser opens the worker folder in a new pane', async ({ page }) => {
  await boot(page, true);
  await page.evaluate(() => (window as any)._peekFileBrowser());
  const s = await splits(page);
  expect(s.length).toBe(1);
  expect(decodeURIComponent(new URL(s[0].url).hash)).toBe('#path=' + DIR);
});

test('a browser shows no Split button and never opens the old split, even a remembered one', async ({ page }) => {
  await boot(page, false);
  await expect(page.locator('#peek-split-toggle')).toBeHidden();
  await page.waitForTimeout(600);
  await expect(page.locator('#peek-split-wrap')).not.toHaveClass(/split-active/);
  // The old entry points do nothing to the page's own layout.
  await page.evaluate(() => (window as any)._peekSplitOpen('files'));
  await expect(page.locator('#peek-split-wrap')).not.toHaveClass(/split-active/);
  // The beacon is fire-and-forget, so it can land after this read (nightly 41288385907).
  await expect.poll(() => page.evaluate(async () => {
    const r = await (await fetch('/api/client-debug?kind=split')).json();
    return (r.beacons || []).some((b: any) => b.body && b.body.verdict === 'split_view_retired');
  }), { message: 'the refusal is beaconed', timeout: 10_000 }).toBe(true);
});

// Owner, 2026-12-10 ("Sometimes split by pane is not visible here"): Claude Code
// wrapped a long path onto an indented second line and the head linked alone as
// a folder, so the menu had no split. The two lines are ONE file link now: the
// peek draws each line in its own span, so it is one anchor per line, every one
// naming the joined file.
test('wrapped path: a path wrapped onto an indented line is one link with a split item', async ({ page }) => {
  await boot(page, true);
  const head = DIR + '/customers/tubescience/stratrat/';
  const got = await page.evaluate(h => {
    const body = document.getElementById('peek-body')!;
    body.innerHTML = (window as any)._peekHtml('  Saved to\n  ' + h + '\n  BACKEND-GAP-2026-12-10.md\n');
    const links = [...body.querySelectorAll('.file-link, .md-link')] as HTMLElement[];
    const link = links[0];   // the head, which used to link alone as the folder
    const r = link.getBoundingClientRect();
    link.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: r.left + 4, clientY: r.top + 4 }));
    return {
      paths: [...new Set(links.map(l => l.dataset.path))],
      dirs: links.filter(l => l.hasAttribute('data-dir')).length,
      text: links.map(l => l.textContent).join('|'),
    };
  }, head);
  expect(got.paths).toEqual([head + 'BACKEND-GAP-2026-12-10.md']);
  expect(got.dirs).toBe(0);
  expect(got.text.replace(/\|\s*/g, '')).toBe(head + 'BACKEND-GAP-2026-12-10.md');
  await expect(page.locator('#file-ctx-menu .card-menu-item', { hasText: 'Open in split pane' })).toBeVisible();
});

// Owner, 2026-12-10 ("Split isnt even working"): the split waited 12-15 s on a
// server lookup, so it was clicked twice and opened two panes.
test('split dedupe: an absolute path splits at once, and a re-click within the window does not split again', async ({ page }) => {
  await boot(page, true);
  // A lookup that never answers: an absolute path must not wait on it.
  await page.route(/\/api\/fs\/resolve/, () => {});
  allowUnusedRoute(page, /\/api\/fs\/resolve/);   // the point: an absolute path never asks
  const splitVia = () => page.evaluate(p => {
    const body = document.getElementById('peek-body')!;
    body.innerHTML = (window as any)._peekHtml('see ' + p + ' for it\n');
    const link = body.querySelector('.file-link, .md-link') as HTMLElement;
    const r = link.getBoundingClientRect();
    link.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: r.left + 4, clientY: r.top + 4 }));
    (document.querySelector('#file-ctx-menu [data-act="split"]') as HTMLElement).click();
    return (window as any).__splits.length;
  }, FILE);
  // Posted inside the click itself: no await on any lookup.
  expect(await splitVia(), 'the split was posted at once').toBe(1);
  expect(await splitVia(), 'the re-click within the window opened a second pane').toBe(1);
  await page.waitForTimeout(300);
  const s = await splits(page);
  expect(s.length).toBe(1);
  expect(s[0].op).toBe('split');
  expect(decodeURIComponent(new URL(s[0].url).hash)).toBe('#path=' + FILE);
  await expect.poll(() => page.evaluate(async () => {
    const r = await (await fetch('/api/client-debug?kind=split')).json();
    return (r.beacons || []).some((b: any) => b.body && b.body.verdict === 'split_path_resolved' && typeof b.body.resolve_ms === 'number');
  }), { message: 'the wait is beaconed', timeout: 10_000 }).toBe(true);
});
