// Doron, 2026-11-28: "Like Apps, I want an Artifacts tab: one in each worker's
// detail view, and one top-level tab for all artifacts across workers. If I
// made a deck I can visually see the deck." A worker folder is seeded with a
// PDF, an HTML page and a deck the way a Bash script would leave them (no
// transcript names them), plus a note that must stay out, and a child worker
// in a subfolder whose PDF must be attributed to the child alone.
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

type Page = import('@playwright/test').Page;

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function', { timeout: 20000 });
}

const cardNames = (page: Page, root: string) => page.evaluate(r =>
  Array.from(document.querySelectorAll(r + ' .art-card .art-name')).map(e => e.textContent || '').sort(), root);

// A one-page PDF with a filled box, so its first page can be drawn on the card
// (pdf.js rebuilds the cross-reference table it is not given).
const PDF = '%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n'
  + '3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 400]/Contents 4 0 R>>endobj\n'
  + '4 0 obj<</Length 40>>stream\n1 0 0 rg 20 20 260 360 re f\nendstream endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n';

function seed() {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'amux-art-')));
  fs.mkdirSync(path.join(dir, 'builds', 'deck'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'node_modules', 'pkg'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'client'), { recursive: true });
  fs.writeFileSync(path.join(dir, 'builds', 'one-pager.pdf'), PDF);
  fs.writeFileSync(path.join(dir, 'builds', 'deck', 'index.html'),
    '<!doctype html><html><body style="background:#1d4ed8;color:#fff;font:64px sans-serif"><h1>Q4 deck</h1>'
    + '<script>document.title="ran"</script></body></html>');
  fs.writeFileSync(path.join(dir, 'builds', 'pitch-deck.pptx'), 'PK\u0003\u0004 not a real deck');
  fs.writeFileSync(path.join(dir, 'notes.md'), '# not an artifact');
  fs.writeFileSync(path.join(dir, 'node_modules', 'pkg', 'logo.png'), 'x');
  fs.writeFileSync(path.join(dir, 'client', 'brief.pdf'), '%PDF-1.4\n%%EOF\n');
  return dir;
}

async function setup(page: Page, info: import('@playwright/test').TestInfo, tag: string) {
  const dir = seed();
  await boot(page);
  const name = `e2e-art-${tag}-${info.project.name}-${Date.now()}`;
  const child = name + '-client';
  const api = (p: string, method: string, body?: any) => page.evaluate(async ([u, m, b]) => {
    const r = await fetch(u, { method: m, headers: { 'Content-Type': 'application/json' }, body: b ? JSON.stringify(b) : undefined });
    return r.status; }, [p, method, body] as const);
  expect(await api('/api/sessions', 'POST', { name, dir })).toBe(201);
  expect(await api('/api/sessions', 'POST', { name: child, dir: path.join(dir, 'client') })).toBe(201);
  // Raw teardown: each finally passes it to cleanup() itself, which is what the
  // e2e teardown ratchet can see (tests/e2e-teardown-ratchet.test.mjs).
  const teardown = async () => {
    await api('/api/sessions/' + encodeURIComponent(name), 'DELETE');
    await api('/api/sessions/' + encodeURIComponent(child), 'DELETE');
    fs.rmSync(dir, { recursive: true, force: true });
  };
  return { dir, name, child, teardown };
}

async function phoneChecks(page: Page, root: string) {
  if (page.viewportSize()!.width > 600) return;
  const bar = (await page.locator(root + ' .art-bar').boundingBox())!;
  expect(bar.height, 'one row of controls above the cards').toBeLessThan(88);
  for (const b of await page.locator(root + ' .art-seg button').all()) {
    const bb = await b.boundingBox();
    if (bb && bb.x < page.viewportSize()!.width) expect(bb.height, 'chip touch target').toBeGreaterThanOrEqual(44);
  }
  const card = (await page.locator(root + ' .art-card').first().boundingBox())!;
  expect(card.height, 'card touch target').toBeGreaterThanOrEqual(44);
  expect(card.x + card.width, 'cards fit the screen').toBeLessThanOrEqual(page.viewportSize()!.width);
  const overflow = await page.evaluate(r => { const s = document.querySelector(r + ' .art-scroll') as HTMLElement; return s.scrollWidth - s.clientWidth; }, root);
  expect(overflow, 'no sideways scroll in the grid').toBeLessThanOrEqual(1);
}

test('a worker\'s Artifacts tab shows the decks, PDFs and pages in its folder, and a click opens one', async ({ page }, info) => {
  const { dir, name, teardown } = await setup(page, info, 'w');
  try {
    await expect.poll(() => page.evaluate(async w => { await (window as any).fetchSessions(); return ((0, eval)('sessions') || []).some((s: any) => s.name === w); }, name), { timeout: 30000 }).toBe(true);
    await page.evaluate(w => (window as any).openPeek(w), name);
    await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
    const tab = page.locator('#peek-tab-artifacts');
    await tab.scrollIntoViewIfNeeded();
    await tab.click();
    await expect(page.locator('#peek-artifacts-panel')).toBeVisible();
    // The child worker's brief.pdf is the child's; the note and node_modules are not artifacts.
    await expect.poll(() => cardNames(page, '#art-peek'), { timeout: 20000 }).toEqual(['index.html', 'one-pager.pdf', 'pitch-deck.pptx']);
    await expect(page.locator('#art-peek .art-card').first().locator('.art-sub')).toContainText('edited');
    // The page's preview is a still picture: sandboxed with no tokens, never touched.
    const frame = page.locator('#art-peek .art-card[data-kind="page"] iframe.art-frame');
    await expect(frame).toHaveAttribute('sandbox', '');
    expect(await frame.evaluate(f => getComputedStyle(f).pointerEvents)).toBe('none');
    // The PDF's first page is drawn on its card.
    await expect(page.locator('#art-peek .art-card[data-kind="pdf"] canvas.art-pdf')).toBeVisible({ timeout: 20000 });
    // Type chips filter.
    await page.locator('#art-peek .art-seg button[data-kind="deck"]').click();
    await expect.poll(() => cardNames(page, '#art-peek')).toEqual(['pitch-deck.pptx']);
    await page.locator('#art-peek .art-seg button[data-kind="all"]').click();
    await expect.poll(() => cardNames(page, '#art-peek')).toHaveLength(3);
    await phoneChecks(page, '#art-peek');
    await page.screenshot({ path: info.outputPath('worker-artifacts.png') });

    await page.locator('#art-peek .art-card[data-kind="pdf"] .art-open').click();
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-overlay')).toHaveAttribute('data-path', path.join(dir, 'builds', 'one-pager.pdf'));
    await expect(page.locator('#file-overlay')).toBeVisible();
  } finally {
    await cleanup('delete the artifact test workers and their folder', teardown, info);
  }
});

test('the Outputs view, which has no tab of its own, shows every worker\'s artifacts, each under the deepest worker folder', async ({ page }, info) => {
  const { dir, name, child, teardown } = await setup(page, info, 'all');
  try {
    await page.evaluate(() => (window as any).switchView('artifacts'));
    await expect(page.locator('#artifacts-view')).toBeVisible();
    await expect(page.locator('#tab-artifacts')).toHaveCount(0);
    await expect(page.locator('#tab-files'), 'Files stands for it').toHaveClass(/active/);
    await page.evaluate(() => (window as any).toggleTabCustomizer());
    await expect(page.locator('#tab-customizer-menu [data-tab-id="files"]')).toHaveCount(1);
    await expect(page.locator('#tab-customizer-menu').locator('[data-tab-id="artifacts"], [data-tab-id="factories"]')).toHaveCount(0);
    await page.evaluate(() => (window as any).closeTabCustomizer());
    const card = (file: string) => page.locator(`#art-main .art-card[data-path="${path.join(dir, file)}"]`);
    await expect(card('builds/one-pager.pdf')).toBeVisible({ timeout: 20000 });
    await expect(card('builds/pitch-deck.pptx')).toBeVisible();
    await expect(card('builds/deck/index.html')).toBeVisible();
    await expect(card('notes.md')).toHaveCount(0);
    await expect(card('builds/one-pager.pdf').locator('.art-w')).toHaveText(name);
    // The parent's folder holds client/, but the child worker lives there.
    await expect(card('client/brief.pdf').locator('.art-w')).toHaveText(child);

    // The worker filter and the search narrow the grid.
    await page.locator('#art-main .art-worker').selectOption(child);
    await expect.poll(() => cardNames(page, '#art-main')).toEqual(['brief.pdf']);
    await page.locator('#art-main .art-worker').selectOption(name);
    await page.locator('#art-main .art-search').fill('pitch');
    await expect.poll(() => cardNames(page, '#art-main')).toEqual(['pitch-deck.pptx']);
    await page.locator('#art-main .art-search').fill('');
    await expect.poll(() => cardNames(page, '#art-main')).toHaveLength(3);
    await phoneChecks(page, '#art-main');
    await page.screenshot({ path: info.outputPath('all-artifacts.png') });

    await card('builds/deck/index.html').locator('.art-open').click();
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-overlay')).toHaveAttribute('data-path', path.join(dir, 'builds', 'deck', 'index.html'));

    // The reply says whether its walk ran, beside the list.
    const all = await page.evaluate(async () => (await fetch('/api/artifacts')).json());
    expect(all.measured).toBe(true);
    expect(all.folder_scan.entries).toBeGreaterThan(0);
  } finally {
    await cleanup('delete the artifact test workers and their folder', teardown, info);
  }
});
