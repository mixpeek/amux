// One dictation in the Mac app (owner, 2026-12-24: "there's still a mixup ...
// when I do the dictation button it opens this"): with the app's bar offered
// (webkit.messageHandlers.amuxDictBar), every way in asks the bar, the page's
// pill stays shut, and the words the app hands back go in at the caret. The real
// app is desktop/test/dictbar-amux-e2e.py.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';

async function settle(page: Page, bar = true) {
  await page.addInitScript((withBar) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    (window as any)._bar = []; (window as any)._own = [];
    const messageHandlers: any = { amuxDictation: { postMessage: (m: any) => (window as any)._own.push(m.op) } };
    if (withBar) messageHandlers.amuxDictBar = { postMessage: (m: any) => (window as any)._bar.push(m) };
    (window as any).webkit = { messageHandlers };
  }, bar);
  await page.route(/\/api\/prefs\?key=hotkeys$/, (r) => r.request().method() === 'GET' ? r.fulfill({ json: { key: 'hotkeys', value: null } }) : r.fallback());
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._dictBarInsert === 'function' && typeof (window as any)._hkNativeKey === 'function');
  await page.evaluate(() => (window as any)._hkLoad());
  await page.evaluate(() => {
    for (const [id, top] of [['one', 120], ['two', 220]] as const) {
      const t = document.createElement('textarea');
      t.id = id; t.style.cssText = `position:fixed;top:${top}px;left:20px;width:300px;height:80px;z-index:99999`;
      document.body.appendChild(t);
    }
  });
}
const put = (page: Page, id: string, value: string, at: number, end = at) => page.evaluate(([id, v, a, b]) => {
  const t = document.getElementById(id as string) as HTMLTextAreaElement;
  t.value = v as string; t.focus(); t.setSelectionRange(a as number, b as number);
}, [id, value, at, end]);
const say = (page: Page, text: string) => page.evaluate(t => (window as any)._dictBarInsert(t), text);

test('every way to dictate asks the bar, and the page opens no pill of its own', async ({ page }) => {
  await settle(page);
  await put(page, 'one', 'Notes: ', 7);
  expect(await page.evaluate(() => (window as any)._hkNativeKey('Globe Hold', {}))).toBe('ran');
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  await page.evaluate(() => (window as any)._dictOpenPopup());
  const asked = await page.evaluate(() => (window as any)._bar);
  expect(asked.map((m: any) => [m.op, m.hold])).toEqual([['start', true], ['start', false], ['start', false]]);
  expect(Array.isArray(asked[0].hints)).toBe(true);
  expect(asked[0].context.app).toBe('amux');
  expect(await page.evaluate(() => (window as any)._own)).toEqual([]);
  await expect(page.locator('#dict-popup')).not.toHaveClass(/open/);
});

test('the words go in at the caret of the box that has it now, and replace a selection', async ({ page }) => {
  await settle(page);
  await put(page, 'one', 'First: ', 7);
  await page.evaluate(() => (window as any)._dictOpenPopup());
  await put(page, 'two', 'Ship  now', 5);
  expect(await say(page, 'the page')).toBe('typed');
  await expect(page.locator('#two')).toHaveValue('Ship the page now');
  await expect(page.locator('#one')).toHaveValue('First: ');
  await put(page, 'two', 'Ship it now', 5, 7);
  expect(await say(page, 'the page')).toBe('typed');
  await expect(page.locator('#two')).toHaveValue('Ship the page now');
});

test('no caret goes back to the last box; an editor takes the words; a password box and a terminal are left to paste', async ({ page }) => {
  await settle(page);
  await put(page, 'one', 'Last: ', 6);
  await page.evaluate(() => (document.activeElement as HTMLElement).blur());
  await page.evaluate(() => (window as any)._dictBarAim());
  await expect(page.locator('#one')).toBeFocused();
  await page.evaluate(() => {
    const d = document.createElement('div'); d.id = 'ed'; d.contentEditable = 'true'; d.textContent = 'Edit';
    d.style.cssText = 'position:fixed;top:320px;left:20px;width:300px;z-index:99999';
    document.body.appendChild(d); d.focus();
    getSelection()!.collapse(d.firstChild, 4);
  });
  expect(await say(page, 'this')).toBe('typed');
  await expect(page.locator('#ed')).toHaveText('Edit this');
  for (const html of ['<input type="password">', '<div class="xterm"><textarea></textarea></div>']) {
    await page.evaluate(h => { const d = document.createElement('div'); d.innerHTML = h; d.style.cssText = 'position:fixed;top:0;left:0;z-index:99999'; document.body.appendChild(d); (d.querySelector('input,textarea') as HTMLElement).focus(); }, html);
    expect(await say(page, 'secret')).toBe('paste');
  }
});

test('an app from before this keeps the page\'s own recorder', async ({ page }) => {
  await settle(page, false);
  await put(page, 'one', '', 0);
  await page.evaluate(() => (window as any)._hkNativeKey('Globe Globe', {}));
  await expect(page.locator('#dict-popup')).toHaveClass(/open/);
  expect(await page.evaluate(() => (window as any)._own)).toEqual(['start']);
});
