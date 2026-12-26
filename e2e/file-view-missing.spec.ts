import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// Owner, 2026-12-24 (phone screenshot): in mixpeek-research's view, a tap on
// `research/environments/2026-12-24-agents-compete-on-an-index.md` opened the
// file viewer and it stayed on "Loading..." for good. The worker's cwd was
// mixpeek/research, the path was relative to the repo root, and the file had
// not landed, so the join research/research/... named nothing.
//
// Two promises pinned here, through the real render pipeline (`_peekHtml`) and
// the real link click, against a temp git repo the e2e server reads:
//   1. A missing file shows a not-found message with the full path and every
//      other spelling tried, within a few seconds, never "Loading...".
//   2. A repo-relative path from a worker whose cwd is a subfolder opens the
//      repo-root file, and says which spelling it used.

let REPO = '';
let CWD = '';

test.beforeAll(() => {
  REPO = realpathSync(mkdtempSync(join(tmpdir(), 'amux-e2e-fileload-')));
  CWD = REPO + '/research';
  mkdirSync(CWD + '/environments', { recursive: true });
  writeFileSync(CWD + '/environments/landed.md', '# Landed note\n\nAgents compete on an index.\n');
  writeFileSync(CWD + '/README.md', 'research root\n');
  execFileSync('git', ['init', '-q', REPO]);
  execFileSync('git', ['-C', REPO, '-c', 'user.email=e2e@example.com', '-c', 'user.name=e2e', 'add', '-A']);
  execFileSync('git', ['-C', REPO, '-c', 'user.email=e2e@example.com', '-c', 'user.name=e2e', 'commit', '-qm', 'fixture']);
});
test.afterAll(() => { if (REPO) rmSync(REPO, { recursive: true, force: true }); });

async function openPeekAt(page: Page, cwd: string) {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function', { timeout: 20000 });
  await page.evaluate(() => (window as any).openPeek('e2e-probe'));
  await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
  // A top-level `let`, so it is set through eval (see peek-path-links.spec.ts).
  await page.evaluate((d) => eval('peekSessionDir = ' + JSON.stringify(d)), cwd);
}

async function clickPrinted(page: Page, printed: string) {
  const r = await page.evaluate((text) => {
    const body = document.getElementById('peek-body')!;
    body.innerHTML = (window as any)._peekHtml(text);
    const links = body.querySelectorAll('.file-link, .md-link');
    if (links.length) (links[0] as HTMLElement).click();
    return links.length;
  }, `Wrote ${printed} for review.\n`);
  expect(r, 'the render pipeline must have linked the printed path').toBeGreaterThan(0);
}

test('a missing file says not found with every path it tried, never "Loading..."', async ({ page }) => {
  await openPeekAt(page, CWD);
  // The owner's case: a repo-root-relative path that has not landed.
  await clickPrinted(page, 'research/environments/2026-12-24-agents-compete-on-an-index.md');
  const fail = page.locator('#file-body .file-view-failed');
  await expect(fail, 'the viewer must explain the missing file within a few seconds').toBeVisible({ timeout: 6000 });
  await expect(fail).toHaveAttribute('data-reason', 'not_found');
  await expect(page.locator('#file-body')).not.toHaveText('Loading...');
  await expect(fail).toContainText('This file is not on disk');
  await expect(fail).toContainText('HTTP 404');
  // Both readings are named: the join with the worker's folder and the one
  // against the repo root.
  const text = await fail.innerText();
  expect(text).toContain(CWD + '/research/environments/2026-12-24-agents-compete-on-an-index.md');
  expect(text).toContain(REPO + '/research/environments/2026-12-24-agents-compete-on-an-index.md');
  await expect(page.locator('#file-body .file-view-failed-tried li').first()).toBeVisible();
});

test('a repo-relative path from a subfolder worker opens the repo-root file and says so', async ({ page }) => {
  await openPeekAt(page, CWD);
  await clickPrinted(page, 'research/environments/landed.md');
  await expect(page.locator('#file-body')).toContainText('Agents compete on an index', { timeout: 8000 });
  await expect(page.locator('#file-subpath')).toHaveText(CWD + '/environments');
  const note = page.locator('#file-body .file-link-resolved-note');
  await expect(note).toBeVisible();
  await expect(note).toContainText(CWD + '/environments/landed.md');
});

test('a file read that never answers ends in a message, not "Loading..."', async ({ page }) => {
  await openPeekAt(page, CWD);
  // The server never answers the read: the request's own timeout must end it.
  await page.route('**/api/file?**', () => { /* never fulfilled */ });
  await page.evaluate((p) => (window as any).openFilePreview(p), CWD + '/README.md');
  const fail = page.locator('#file-body .file-view-failed');
  await expect(fail).toBeVisible({ timeout: 14000 });
  await expect(fail).toHaveAttribute('data-reason', /timeout|stalled/);
  await expect(fail).toContainText(CWD + '/README.md');
});

test('a network failure on the read ends in a message naming the path', async ({ page }) => {
  await openPeekAt(page, CWD);
  await page.route('**/api/file?**', (route) => route.abort('failed'));
  await page.evaluate((p) => (window as any).openFilePreview(p), CWD + '/README.md');
  const fail = page.locator('#file-body .file-view-failed');
  await expect(fail).toBeVisible({ timeout: 5000 });
  await expect(fail).toHaveAttribute('data-reason', 'network');
  await expect(fail).toContainText(CWD + '/README.md');
});
