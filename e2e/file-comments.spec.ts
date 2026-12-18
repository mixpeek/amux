// Comments on a file, sent to workers (owner, 2026-11-29: "highlight or drag a
// section and add a comment ... 'send to workers' only appears when I have the
// first comment ... sends it off to the corresponding workers. Some could be
// the same worker"). Real server, real workers, the real file viewer.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

async function signIn(page: Page) {
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  await page.goto('/?_token=' + encodeURIComponent(token));
  await page.waitForURL(/_fresh=1/, { timeout: 20000 });
}

async function makeWorker(page: Page, name: string) {
  const status = await page.evaluate(async n => (await fetch('/api/sessions', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ name: n, dir: '/tmp' }),
  })).status, name);
  expect(status).toBe(201);
  await page.waitForFunction(n => {
    const list = (0, eval)('typeof sessions !== "undefined" ? sessions : []');
    if (list.some((s: any) => s.name === n)) return true;
    (0, eval)('typeof fetchSessions === "function" && fetchSessions()');
    return false;
  }, name, { timeout: 45000, polling: 1000 });
}

// Select the words in the rendered file, as a drag would, and let the page see it.
async function select(page: Page, words: string) {
  await page.evaluate(w => {
    const root = document.getElementById('file-overlay')!;
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    for (let n = walker.nextNode(); n; n = walker.nextNode()) {
      const i = (n.textContent || '').indexOf(w);
      if (i < 0 || !(n.parentElement && n.parentElement.offsetParent)) continue;
      const r = document.createRange();
      r.setStart(n, i); r.setEnd(n, i + w.length);
      const sel = window.getSelection()!;
      sel.removeAllRanges(); sel.addRange(r);
      document.dispatchEvent(new MouseEvent('mouseup', { bubbles: true }));
      return;
    }
    throw new Error('not shown: ' + w);
  }, words);
}

async function comment(page: Page, words: string, text: string, worker: string) {
  await select(page, words);
  const pop = page.locator('#fv-ann-pop button');
  await expect(pop).toBeVisible({ timeout: 5000 });
  await pop.click();
  // This comment's form, not the last one's on its way out.
  await expect(page.locator('.fv-ann-quote')).toContainText(words);
  await page.locator('#fv-ann-text').fill(text);
  await page.locator('#fv-ann-worker').fill(worker);
  await page.locator('#modal-btns .btn.primary').click();
}

async function received(page: Page, worker: string): Promise<string[]> {
  return page.evaluate(async w => {
    const r = await fetch('/api/history?session=' + encodeURIComponent(w) + '&limit=50');
    return r.ok ? (await r.json()).map((m: any) => String(m.text || '')) : [];
  }, worker);
}

test('comments on a file go to their workers, one message each, once there is a comment', async ({ page }) => {
  test.setTimeout(120000);
  const dir = fs.mkdtempSync(path.join(os.homedir(), 'file-comments-'));
  const file = path.join(dir, 'plan.md');
  fs.writeFileSync(file, '# Plan\n\nAlpha paragraph about pricing.\n\nBeta paragraph about the launch date.\n');
  try {
    await signIn(page);
    const a = 'fc-a-' + Date.now(), b = 'fc-b-' + Date.now();
    await makeWorker(page, a);
    await makeWorker(page, b);
    await page.evaluate(p => (window as any).openFilePreview(p), file);
    await expect(page.locator('#file-overlay')).toContainText('Beta paragraph', { timeout: 15000 });
    // Nothing to send before the first comment.
    await expect(page.locator('#fv-ann-bar')).toBeHidden();

    await comment(page, 'Alpha paragraph', 'Show the price per seat', a);
    const bar = page.locator('#fv-ann-bar');
    await expect(bar).toBeVisible();
    await expect(bar).toContainText('1 comment');
    await expect(bar.getByRole('button', { name: 'Send to workers' })).toBeVisible();
    await comment(page, 'launch date', 'Move it to December', b);
    await comment(page, 'Beta paragraph', 'Say who signs off', a);
    await expect(bar).toContainText('3 comments');
    await expect(bar).toContainText('2 workers');

    // One row on a phone: the bar is a single control row, under 56px tall.
    const box = await bar.boundingBox();
    expect(box && box.height, 'one row of controls').toBeLessThanOrEqual(56 + 9);

    await bar.getByRole('button', { name: 'Send to workers' }).click();
    await expect(bar).toBeHidden({ timeout: 20000 });
    await expect.poll(async () => (await received(page, a)).filter(t => t.includes('Comments on')).length, { timeout: 30000 }).toBe(1);
    await expect.poll(async () => (await received(page, b)).filter(t => t.includes('Comments on')).length, { timeout: 30000 }).toBe(1);
    const toA = (await received(page, a)).find(t => t.includes('Comments on'))!;
    expect(toA).toContain('Show the price per seat');
    expect(toA).toContain('Say who signs off');
    expect(toA).toContain('Alpha paragraph');
    expect(toA).toContain(file);
    expect(toA, "a's message carries only a's comments").not.toContain('Move it to December');
    const toB = (await received(page, b)).find(t => t.includes('Comments on'))!;
    expect(toB).toContain('Move it to December');
    expect(toB).not.toContain('Show the price per seat');
    // Sent comments are gone from the file, also after a reopen.
    await page.evaluate(p => (window as any).openFilePreview(p), file);
    await expect(page.locator('#file-overlay')).toContainText('Beta paragraph', { timeout: 15000 });
    await expect(bar).toBeHidden();
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('a comment with no worker is kept and named, not sent', async ({ page }) => {
  test.setTimeout(90000);
  const dir = fs.mkdtempSync(path.join(os.homedir(), 'file-comments-'));
  const file = path.join(dir, 'notes.md');
  fs.writeFileSync(file, '# Notes\n\nGamma line to review.\n');
  try {
    await signIn(page);
    await page.evaluate(p => (window as any).openFilePreview(p), file);
    await expect(page.locator('#file-overlay')).toContainText('Gamma line', { timeout: 15000 });
    await comment(page, 'Gamma line', 'Is this still true?', '');
    const bar = page.locator('#fv-ann-bar');
    await expect(bar).toContainText('no worker picked');
    await bar.getByRole('button', { name: 'Send to workers' }).click();
    await expect(page.locator('.fv-ann-list')).toBeVisible();
    await expect(bar).toContainText('1 comment');
    // It survives a reload, kept in this browser until it is sent.
    await page.reload();
    await page.waitForFunction(() => typeof (window as any).openFilePreview === 'function', null, { timeout: 30000 });
    await page.evaluate(p => (window as any).openFilePreview(p), file);
    await expect(page.locator('#fv-ann-bar')).toContainText('1 comment', { timeout: 15000 });
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
