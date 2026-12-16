// Markdown editor shortcuts (owner, 2026-12-05: "make it so that I can create
// shortcuts ... I can type in Today, and I press enter, and it puts in the
// date, like I have on the To-Do.md file in the vault"). The vault writes a
// day as [[2026-12-5]], so the built-in `today` puts in exactly that.
//
// Real file, real editor, real prefs store. The shortcut is offered at the
// caret; Enter takes it. A sentence that ends in the word is left alone once
// dismissed, and a shortcut made in the Shortcuts dialog works at once.
import { test, expect, Page, allowUnusedRoute } from './fixtures';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { mdxView } from './mdx-view';

function freshFile() {
  const dir = mkdtempSync(join(tmpdir(), 'amux-e2e-mdsc-'));
  const f = join(dir, 'To-Do.md');
  writeFileSync(f, '[[2026-12-3]]\n- [ ] @short-form-videos : security video\n');
  return f;
}

async function open(page: Page, f: string) {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [] }));
  allowUnusedRoute(page, /\/api\/sessions(?:\?.*)?$/);
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.removeItem('amux_mdx_mode'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openFilePreview === 'function');
  await page.evaluate(p => (window as any).openFilePreview(p), f);
  await expect(page.locator('#mdx')).toBeVisible();
  await mdxView(page, 'edit');
  await page.waitForFunction(() => Array.isArray((globalThis as any).eval('_mdxSc')));
}

const today = () => { const d = new Date(); return `[[${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}]]`; };

async function caretToTop(page: Page) {
  await page.locator('#file-edit-ta').evaluate((el: HTMLTextAreaElement) => { el.focus(); el.setSelectionRange(0, 0); });
}

test('typing today and pressing Enter puts in the date the vault uses', async ({ page }, info) => {
  await open(page, freshFile());
  await caretToTop(page);
  await page.keyboard.type('today');
  const offer = page.locator('.mdx-menu.mdx-sc');
  await expect(offer).toBeVisible();
  await expect(offer).toContainText(today());
  await page.screenshot({ path: info.outputPath('md-shortcut-offer.png') });
  await page.keyboard.press('Enter');
  await expect(offer).toHaveCount(0);
  const ta = page.locator('#file-edit-ta');
  await expect(ta).toHaveValue(new RegExp('^' + today().replace(/[[\]]/g, '\\$&') + '\\[\\[2026-12-3\\]\\]'));
  // The caret sits right after the date, and Enter did not also add a line.
  expect(await ta.evaluate((el: HTMLTextAreaElement) => el.selectionStart)).toBe(today().length);
  await page.keyboard.press('Enter');
  await expect(ta).toHaveValue(new RegExp('^' + today().replace(/[[\]]/g, '\\$&') + '\n\\[\\[2026'));
});

test('a sentence ending in the word is left alone: Esc dismisses, typing on closes it', async ({ page }) => {
  await open(page, freshFile());
  await caretToTop(page);
  await page.keyboard.type('due today');
  await expect(page.locator('.mdx-menu.mdx-sc')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.locator('.mdx-menu.mdx-sc')).toHaveCount(0);
  await page.keyboard.press('Enter');
  await expect(page.locator('#file-edit-ta')).toHaveValue(/^due today\n\[\[2026-12-3\]\]/);
  await page.keyboard.type('todayish');
  await expect(page.locator('.mdx-menu.mdx-sc')).toHaveCount(0);
});

test('a shortcut made in the Shortcuts dialog is saved and works at once', async ({ page }, info) => {
  const trig = ('sig' + info.project.name).replace(/[^a-z0-9]/gi, '').toLowerCase();
  const text = `Best, the owner ({ddd})`;
  await open(page, freshFile());
  await caretToTop(page);
  await page.locator('#mdx-tools [data-menu="insert"]').click();
  await page.locator('.mdx-menu [data-k="shortcuts"]').click();
  const dlg = page.locator('#modal-msg .mdx-sc-edit');
  await expect(dlg).toBeVisible();
  await expect(dlg.locator('.mdx-sc-trig').first()).toHaveValue('today');
  await dlg.locator('.mdx-sc-add').click();
  await dlg.locator('.mdx-sc-row:last-child .mdx-sc-trig').fill(trig);
  await dlg.locator('.mdx-sc-row:last-child .mdx-sc-text').fill(text);
  await page.screenshot({ path: info.outputPath('md-shortcuts-dialog.png') });
  const saved = page.waitForRequest(r => r.url().includes('/api/prefs') && r.method() === 'POST');
  await page.locator('#modal-btns .btn').filter({ hasText: 'Save shortcuts' }).click();
  const body = (await saved).postDataJSON();
  expect(body.key).toBe('md_shortcuts');
  const list = JSON.parse(body.value);
  expect(list.map((x: any) => x.trigger)).toEqual(['today', trig]);
  await expect(page.locator('#toast, .toast').filter({ hasText: /2 shortcuts saved/ }).first()).toBeVisible();

  await page.locator('#file-edit-ta').evaluate((el: HTMLTextAreaElement) => { el.focus(); el.setSelectionRange(0, 0); });
  await page.keyboard.type(trig);
  await expect(page.locator('.mdx-menu.mdx-sc')).toContainText('Best, the owner (');
  await page.keyboard.press('Tab');
  const wd = new Date().toLocaleString(undefined, { weekday: 'long' }).slice(0, 3);
  await expect(page.locator('#file-edit-ta')).toHaveValue(new RegExp(`^Best, the owner \\(${wd}\\)\\[\\[2026-12-3`));
});
