// "Make public" in a file's menus (owner, 2026-12-01): beside Share in the ⋯
// menu (Share stays: it sends the file itself), it makes the file's public link, the one Apps → Public files lists and
// turns off, copies it and shows it. From the right-click menu too. A second
// Make public on the same file gives the same link, never a second row.
// The page is a plain load (the bearer, no owner cookie), as the owner's own
// browser is: the link must still be live, not waiting for approval.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

// The short address, /f/<name> for a file (Apps redesign, 2026-12-14).
const pubId = (url: string) => (url.match(/\/f\/([0-9a-z-]+)/) || [])[1] || '';

async function rightClickPath(page: Page, p: string) {
  await page.evaluate(() => (window as any).openPeek('e2e-probe'));
  await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
  const n = await page.evaluate((fp) => {
    const body = document.getElementById('peek-body')!;
    body.innerHTML = (window as any)._peekHtml('see ' + fp + ' for details\n');
    const link = body.querySelector('.file-link, .md-link') as HTMLElement | null;
    if (!link) return 0;
    const r = link.getBoundingClientRect();
    link.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: r.left + 4, clientY: r.top + 4 }));
    return 1;
  }, p);
  expect(n, 'the path rendered as a link').toBe(1);
  await expect(page.locator('#file-ctx-menu')).toBeVisible();
}

test('Make public: a file\'s menus make its public link, copy it, and list it in Apps', async ({ page, context, playwright, browserName }, info) => {
  // A visible folder under HOME: amux never publishes hidden paths.
  const dir = fs.mkdtempSync(path.join(os.homedir(), 'makepublic-'));
  const file = path.join(dir, `report-${info.project.name}.html`);
  fs.writeFileSync(file, '<h1>made public</h1>');
  const anon = await playwright.request.newContext({ ignoreHTTPSErrors: true });
  const modalMsg = page.locator('#modal-msg');
  const modalBtn = (name: string) => page.locator('#modal-btns').getByRole('button', { name });
  let id = '';
  if (browserName === 'chromium') await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  try {
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).openFilePreview === 'function' && !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
    const base = new URL(page.url()).origin;

    // 1. The viewer's ⋯ menu: Make public, beside Share where the device can share.
    await page.evaluate(p => (window as any).openFilePreview(p), file);
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await page.locator('#file-menu-btn').click();
    await page.locator('#file-actions button', { hasText: 'Make public' }).click();
    await expect(modalMsg).toContainText('is now public', { timeout: 15000 });
    const text = (await modalMsg.textContent()) || '';
    const url = (text.match(/https?:\/\/\S+\/f\/[0-9a-z-]+/) || [])[0] || '';
    id = pubId(url);
    expect(id, 'the dialog shows the /f/ link: ' + text).not.toBe('');
    if (browserName === 'chromium') {
      expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(url);
      await expect(modalMsg).toContainText('on your clipboard');
    }
    await page.screenshot({ path: info.outputPath('make-public-dialog.png') });

    // Anyone with the link opens the file itself, signed out.
    // The /f/ link itself opens it for anyone, signed out (it forwards to /pub/<name>/).
    const opened = await anon.get(new URL('/f/' + id, base).toString());
    expect(opened.status()).toBe(200);
    expect(await opened.text()).toContain('<h1>made public</h1>');

    // Show in Apps: one row under Public files.
    await modalBtn('Show in Apps').click();
    const rows = page.locator('#pub-files .pub-file', { hasText: path.basename(file) });
    await expect(rows).toHaveCount(1, { timeout: 15000 });
    await expect(rows).not.toContainText('Waiting for your approval');
    await expect(rows.locator('.pub-url')).toHaveAttribute('href', new RegExp('/f/' + id + '$'));
    await page.screenshot({ path: info.outputPath('make-public-apps.png') });
    const vw = page.viewportSize()!.width;
    expect((await rows.boundingBox())!.width).toBeLessThanOrEqual(vw);

    // 2. The right-click menu, on the same file: the same link, still one row.
    await rightClickPath(page, file);
    const labels = (await page.locator('#file-ctx-menu .card-menu-item').allTextContents()).map(s => s.trim().replace(/^[^\w]+\s*/, ''));
    expect(labels).toContain('Make public');
    await page.locator('#file-ctx-menu .card-menu-item', { hasText: 'Make public' }).click();
    await expect(modalMsg).toContainText('was already public', { timeout: 15000 });
    await expect(modalMsg).toContainText('/f/' + id);
    await modalBtn('Cancel').or(modalBtn('Close')).first().click();
    const links = await page.evaluate(async () => ((await (window as any)._pubFetch('')).links || []));
    const mine = links.filter((l: any) => l.kind === 'file' && String(l.file).endsWith(path.basename(file)));
    expect(mine.map((l: any) => l.id)).toEqual([id]);
  } finally {
    if (id) await cleanup('turn off the public link', () => page.evaluate(i => (window as any)._pubFetch('/' + encodeURIComponent(i), { method: 'DELETE' }), id), info);
    await cleanup('dispose the anonymous request context', () => anon.dispose(), info);
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
