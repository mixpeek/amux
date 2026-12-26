// The owner, 2026-12-24: "In worker details when I click files or open file dir
// the tabs go away, make sure when I click every tab in workers (like board,
// converse, etc.) the tab remains test each one e2e we should have a consistent ux".
//
// Files, the directory path and every "open this worker's folder" closed the
// worker and switched to the global Files view, so the worker's tab row was
// gone. They now open in the worker's own Files tab (app.js _peekFilesMount),
// and a file opened while a worker is shown sits below its tab row
// (_fileOverlayPlace). This spec clicks EVERY tab the tab row has, read from
// the DOM so a new tab is covered without editing this file, then the
// navigations inside the tabs, and each time asks two things: the tab row is on
// screen and not covered, and the tab that should be chosen is marked active.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import type { Page } from '@playwright/test';

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any).setPeekTab === 'function', { timeout: 20000 });
}

// The tab row is visible, the chosen tab carries .active, and a point on the
// chosen tab belongs to the tab row: an overlay drawn over the row fails here
// even while the row itself still reports visible.
async function expectTabRowHolds(page: Page, tab: string, what: string) {
  const row = page.locator('#peek-overlay .peek-tabs');
  await expect(row, what + ': the worker tab row is visible').toBeVisible();
  await expect(page.locator('#peek-tab-' + tab), what + ': ' + tab + ' is the active tab').toHaveClass(/(^|\s)active(\s|$)/);
  await expect.poll(() => page.evaluate(id => {
    const b = document.getElementById('peek-tab-' + id);
    if (!b || !b.getClientRects().length) return 'tab not drawn';
    b.scrollIntoView({ block: 'nearest', inline: 'center', behavior: 'instant' as ScrollBehavior });
    const r = b.getBoundingClientRect();
    if (r.bottom <= 0 || r.top >= innerHeight) return 'tab off screen at y=' + Math.round(r.top);
    const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    if (!hit) return 'nothing at the tab';
    if (hit.closest('.peek-tabs')) return 'ok';
    const fo = document.getElementById('file-overlay');
    return 'covered by ' + (hit.id || hit.className || hit.tagName)
      + (fo ? ' (file viewer: ' + fo.className + ', top ' + getComputedStyle(fo).top + ')' : '')
      + ' (card: ' + (document.getElementById('board-detail-overlay')?.className || '') + ', top '
      + getComputedStyle(document.getElementById('board-detail-overlay')!).top + ')'
      + ' (worker: ' + (document.getElementById('peek-overlay')?.className || '') + ')';
  }, tab), { message: what + ': nothing covers the tab row', timeout: 10000 }).toBe('ok');
  await expect(page.locator('#peek-overlay'), what + ': the worker is still open').toBeVisible();
}

test('every worker tab, and every navigation inside one, keeps the worker tab row', async ({ page }, info) => {
  test.setTimeout(240000);
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'amux-wtabs-')));
  fs.mkdirSync(path.join(dir, 'sub'));
  fs.writeFileSync(path.join(dir, 'sub', 'inner.md'), '# inner\n');
  fs.writeFileSync(path.join(dir, 'note.md'), '# A note\n\nhello\n');
  await boot(page);
  const name = `e2e-wtabs-${info.project.name}-${Date.now()}`;
  const api = (p: string, method: string, body?: any) => page.evaluate(async ([u, m, b]) => {
    const r = await fetch(u, { method: m, headers: { 'Content-Type': 'application/json' }, body: b ? JSON.stringify(b) : undefined });
    let j: any = null; try { j = await r.json(); } catch (e) { j = null; }
    return { status: r.status, body: j }; }, [p, method, body] as const);
  expect((await api('/api/sessions', 'POST', { name, dir })).status).toBe(201);
  const card = await api('/api/board', 'POST', { title: 'Worker tabs stay card ' + name, session: name, status: 'todo' });
  expect([200, 201], 'the board card was filed').toContain(card.status);
  const cardId = card.body && card.body.id;
  try {
    await expect.poll(() => page.evaluate(async w => { await (window as any).fetchSessions(); return ((0, eval)('sessions') || []).some((s: any) => s.name === w); }, name), { timeout: 30000 }).toBe(true);
    await page.evaluate(w => (window as any).openPeek(w), name);
    await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
    await expect.poll(() => page.evaluate(() => (0, eval)('peekSessionDir'))).toBe(dir);

    // Every tab, including the ones a layout hides by default (Dictation,
    // Commits, Worktree): this checks the tabs, not one person's layout.
    await page.evaluate(() => { (0, eval)('peekHiddenTabs').clear(); (window as any)._applyPeekTabVisibility(); });
    const tabs: string[] = await page.evaluate(() => [...document.querySelectorAll('#peek-overlay .peek-tabs button.peek-tab[id^="peek-tab-"]')]
      .filter(b => b.getClientRects().length && getComputedStyle(b).display !== 'none')
      .map(b => b.id.slice('peek-tab-'.length)));
    expect(tabs.length, 'the tab row lists tabs; an empty list would make this test pass on nothing').toBeGreaterThan(5);
    expect(tabs, 'Files and Board are among them').toEqual(expect.arrayContaining(['terminal', 'files', 'issues']));
    for (const tab of tabs) {
      await page.locator('#peek-tab-' + tab).click();
      await expectTabRowHolds(page, tab, 'click ' + tab);
    }

    // Files opens the worker's folder inside the worker, under its tabs.
    await page.locator('#peek-tab-terminal').click();
    await page.locator('#peek-tab-files').click();
    await expectTabRowHolds(page, 'files', 'Files tab');
    await expect(page.locator('#peek-files-panel #files-view'), 'the Files view is inside the worker').toBeVisible();
    await expect.poll(() => page.evaluate(() => [(0, eval)('_filesPath'), (0, eval)('_exploreSession')])).toEqual([dir, name]);

    // Open a folder in it.
    await page.locator('#files-body .fe-row[data-path="' + path.join(dir, 'sub') + '"]').click();
    await expect.poll(() => page.evaluate(() => (0, eval)('_filesPath'))).toBe(path.join(dir, 'sub'));
    await expectTabRowHolds(page, 'files', 'open a folder');
    await page.evaluate(d => (window as any).loadFiles(d), dir);

    // Open a file in it: the drawer on a desktop, the viewer on a phone (a tap
    // on a touch screen, a double-click with a mouse on a narrow window).
    const noteRow = page.locator('#files-body .fe-row[data-path="' + path.join(dir, 'note.md') + '"]');
    const narrow = (page.viewportSize()?.width || 0) <= 600;
    const touch = await page.evaluate(() => (window as any)._feTouchDevice());
    if (narrow && !touch) await noteRow.dblclick(); else await noteRow.click();
    if (narrow) await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    else await expect(page.locator('#fe-drawer')).toBeVisible();
    // The file viewer takes the whole window, over the worker's header and tabs,
    // on a phone and on a desktop (owner, 2026-12-26: "file view should not have
    // this on mobile"; on the Mac app: "the red part shouldnt be visible when a
    // file is open"). Closing it shows the worker's Files tab again.
    const coversWorker = async () => {
      await expect(page.locator('#file-overlay')).not.toHaveClass(/under-peek-tabs/);
      await expect.poll(() => page.evaluate(() => ['.peek-tabs', '.peek-header'].map(sel => {
        const r = document.querySelector('#peek-overlay ' + sel)?.getBoundingClientRect();
        const hit = r && r.height ? document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2) : null;
        return sel + ':' + (!r || !r.height ? 'not drawn' : hit && hit.closest('#file-overlay') ? 'covered' : 'visible');
      }).join(' ')), { message: 'the file covers the worker header and tabs' }).toMatch(/^\.peek-tabs:(covered|not drawn) \.peek-header:(covered|not drawn)$/);
    };
    if (narrow) {
      await expect(page.locator('#file-overlay')).not.toHaveClass(/under-peek-tabs/);
      await expect.poll(() => page.evaluate(() => ['.peek-tabs', '.peek-header'].map(sel => {
        const r = document.querySelector('#peek-overlay ' + sel)?.getBoundingClientRect();
        const hit = r && r.height ? document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2) : null;
        return sel + ':' + (!r || !r.height ? 'not drawn' : hit && hit.closest('#file-overlay') ? 'covered' : 'visible');
      }).join(' ')), { message: 'the file covers the worker header and tabs on a phone' }).toMatch(/^\.peek-tabs:(covered|not drawn) \.peek-header:(covered|not drawn)$/);
      await page.screenshot({ path: info.outputPath('files-open-file.png') });
      await page.evaluate(() => (window as any).closeFilePreview());
    }
    await expectTabRowHolds(page, 'files', 'open a file');
    if (!narrow) await page.screenshot({ path: info.outputPath('files-open-file.png') });
    // The full viewer, opened from the drawer, covers the worker too.
    if (!narrow) {
      await page.locator('#fe-drawer-open').click();
      await expect(page.locator('#file-overlay')).toHaveClass(/active/);
      await coversWorker();
      await page.evaluate(() => (window as any).closeFilePreview());
      await expectTabRowHolds(page, 'files', 'the viewer closed');
    }
    // Another tab closes the file drawer and shows that tab (a viewer covers
    // the tabs and was closed above).
    await page.locator('#peek-tab-messages').click();
    await expect(page.locator('#file-overlay')).not.toHaveClass(/(^|\s)active(\s|$)/);
    await expectTabRowHolds(page, 'messages', 'a tab chosen over an open file');

    // The directory path under the tabs opens the folder in the Files tab.
    await page.locator('#peek-tab-terminal').click();
    await page.evaluate(w => (window as any)._browseWorkerFiles(w, 'peek-directory'), name);
    await expectTabRowHolds(page, 'files', 'the directory path');
    await page.screenshot({ path: info.outputPath('files-dir-' + (page.viewportSize()?.width || 0) + '.png') });

    // Back in the Files view returns to the tab it came from, not out of the worker.
    await page.evaluate(() => (window as any).closeExplore());
    await expectTabRowHolds(page, 'terminal', 'Back from Files');

    // A folder link (an output folder, a folder in its chat) opens in the Files tab.
    await page.locator('#peek-tab-messages').click();
    await page.evaluate(([d, w]) => (window as any).openExplore(d, w), [path.join(dir, 'sub'), name]);
    await expectTabRowHolds(page, 'files', 'a folder link of this worker');
    await expect.poll(() => page.evaluate(() => (0, eval)('_filesPath'))).toBe(path.join(dir, 'sub'));

    // A file link opened from any tab sits below the tab row.
    await page.locator('#peek-tab-transcript').click();
    await page.evaluate(p => (window as any).openFilePreview(p), path.join(dir, 'note.md'));
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await coversWorker();
    await page.evaluate(() => (window as any).closeFilePreview());
    await expectTabRowHolds(page, 'transcript', 'a file link closed');

    // A board card opened from the Board tab.
    await page.locator('#peek-tab-issues').click();
    const cardEl = page.locator('#peek-issues-panel').getByText('Worker tabs stay card ' + name).first();
    await expect(cardEl).toBeVisible({ timeout: 20000 });
    await cardEl.click();
    await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/);
    await expectTabRowHolds(page, 'issues', 'open a board card');
    // Its Back returns to the Board tab; another tab closes the card.
    await page.evaluate(() => (window as any).closeBoardDetail());
    await expectTabRowHolds(page, 'issues', 'Back from a board card');
    await cardEl.click();
    await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/);
    await page.locator('#peek-tab-terminal').click();
    await expect(page.locator('#board-detail-overlay')).not.toHaveClass(/(^|\s)active(\s|$)/);
    await expectTabRowHolds(page, 'terminal', 'a tab chosen over an open card');

    // The worker card menu's Browse files opens the worker on its Files tab.
    await page.evaluate(() => (window as any).closePeek());
    await page.evaluate(w => (window as any)._browseWorkerFiles(w, 'worker-menu'), name);
    await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
    await expectTabRowHolds(page, 'files', 'Browse files from the worker menu');
    await page.evaluate(() => (window as any).closePeek());
    await expect(page.locator('#files-view'), 'closing the worker puts the Files view back on its page, hidden').toBeHidden();
  } finally {
    await cleanup('delete the test worker', () => api('/api/sessions/' + encodeURIComponent(name), 'DELETE'), info);
    if (cardId) await cleanup('delete the test card', () => api('/api/board/' + encodeURIComponent(cardId), 'DELETE'), info);
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
