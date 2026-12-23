// A corrected dictation teaches the dictionary (owner, 2026-11-17: "if I have
// to change or modify or edit or retype a word, it should prompt me to ask if
// that change should be added to the dictionary"; 2026-12-12: do it the way
// Wispr Flow and Athena do). A real fix is learned at once and a toast says
// so with Undo; a rewrite or an everyday word is not learned. The dictionary
// API is stubbed so the test reads exactly what the page saves and removes.
import { test, expect, allowUnusedRoute } from './fixtures';
import type { Page } from '@playwright/test';

async function setup(page: Page, stub = true) {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.removeItem('amux_dict_declined'); });
  const posted: any[] = [];
  if (stub) await page.route('**/api/dictation/dict/*', async (route) => {
    posted.push({ deleted: route.request().url().split('/').pop() }); await route.fulfill({ json: { ok: true } });
  });
  // Only Undo deletes, and a test that learns nothing reads nothing.
  if (stub) { allowUnusedRoute(page, '**/api/dictation/dict/*'); allowUnusedRoute(page, '**/api/dictation/dict'); }
  if (stub) await page.route('**/api/dictation/dict', async (route) => {
    if (route.request().method() === 'POST') { posted.push(route.request().postDataJSON()); await route.fulfill({ json: { ok: true, id: 1 } }); }
    else await route.fulfill({ json: [] });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._dictWatchField === 'function');
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
  return posted;
}

// Dictated text lands in a field, then the person edits it as typing would.
async function dictateThenEdit(page: Page, dictated: string, edited: string) {
  await page.evaluate(([d, e]) => {
    document.getElementById('dict-fix-box')?.remove();
    const t = document.createElement('textarea');
    t.id = 'dict-fix-box';
    t.style.cssText = 'position:fixed;top:120px;left:40px;width:300px;height:80px;z-index:99999';
    document.body.appendChild(t);
    t.value = d; (window as any)._dictWatchField(t, d);
    t.value = e; t.dispatchEvent(new Event('input', { bubbles: true }));
    // Return settles the text.
    t.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
  }, [dictated, edited]);
}

test('the word pairs a correction yields', async ({ page }) => {
  await setup(page, false);  // pure function: no dictionary request to stub
  const c = (d: string, b: string, a: string) => page.evaluate(([d, b, a]) => (window as any)._dictCorrections(d, b, a), [d, b, a]);
  expect(await c('ping mix peak about pricing', 'ping mix peak about pricing', 'ping Mixpeek about pricing')).toEqual([{ from: 'mix peak', to: 'Mixpeek' }]);
  expect(await c('call alex', 'Hi, call alex.', 'Hi, call Alex.')).toEqual([{ from: 'alex', to: 'Alex' }]);
  expect(await c('send it now', 'send it now', 'send now'), 'a deletion is not a misheard word').toEqual([]);
  expect(await c('send it', 'send it', 'send it today'), 'an addition is not a misheard word').toEqual([]);
  expect(await c('hello there', 'typed words hello there', 'changed words hello there'), 'words the person typed are not offered').toEqual([]);
  expect(await c('send it please', 'send it please', 'typed words'), 'replacing the whole text is not a fix').toEqual([]);
  expect(await c('alex', 'alex', 'Alex'), 'a one-word dictation can be fixed').toEqual([{ from: 'alex', to: 'Alex' }]);
  const taught = (f: string, t: string) => page.evaluate(([f, t]) => (window as any)._dictTaught(f, t), [f, t]);
  expect(await taught('mix peak', 'Mixpeek'), 'a name that sounds alike').toBe(true);
  expect(await taught('alex', 'Alex'), 'a casing').toBe(true);
  expect(await taught('cooper netties', 'Kubernetes'), 'a term that sounds alike').toBe(true);
  expect(await taught('hours', 'ours'), 'an everyday word').toBe(false);
  expect(await taught('budget', 'Thursday'), 'a different word is a rewrite').toBe(false);
  expect(await taught('mixpeek', "Mixpeek's"), 'a possessive').toBe(false);
  expect(await taught('90%', '95%'), 'a number edit').toBe(false);
  expect(await taught('ninety', '90'), 'a number').toBe(false);
  expect(await taught('gpt four', 'GPT-4'), 'a term with a digit').toBe(true);
  const rew = (b: string, a: string) => page.evaluate(([b, a]) => (window as any)._dictRewritten(b, a), [b, a]);
  expect(await rew('ship the pricing page today', 'ship the pricing page tomorrow'), 'a one-word fix').toBe(false);
  expect(await rew('ship the pricing page today', 'I think we should wait on that'), "Wispr Flow's rewrite guard").toBe(true);
});

const learned = (page: Page) => page.locator('#dict-learned');

test('a pause or a space learns nothing; Return, Tab or leaving the field learns, with no question', async ({ page }) => {
  const posted = await setup(page);
  await page.evaluate(() => {
    const t = document.createElement('textarea');
    t.id = 'dict-fix-box';
    t.style.cssText = 'position:fixed;top:120px;left:40px;width:300px;height:80px;z-index:99999';
    document.body.appendChild(t);
    t.focus();
    t.value = 'ping mix peak about pricing'; (window as any)._dictWatchField(t, 'ping mix peak about pricing', '');
    t.value = 'ping Mixpe about pricing';
    t.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: 'e' }));
    t.value = 'ping Mixpeek  about pricing';
    t.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: ' ' }));
  });
  await page.waitForTimeout(3500);
  expect(posted, 'a half-typed word is never learned on a timer').toEqual([]);
  await page.locator('#dict-fix-box').press('Tab');
  await expect(learned(page)).toContainText('Mixpeek', { timeout: 3000 });
  await expect(page.locator('#modal-msg')).not.toBeVisible();
  expect(posted[0]).toEqual({ word: 'mix peak', correct: 'Mixpeek', learned: true });
  const box = await learned(page).boundingBox();
  const vw = page.viewportSize()!.width;
  expect(box!.x >= 0 && box!.x + box!.width <= vw, 'the toast fits the screen').toBe(true);
  await expect(learned(page)).toBeHidden({ timeout: 8000 });
});

test('after many undos it asks instead, and Add saves', async ({ page }) => {
  const posted = await setup(page);
  await page.evaluate(() => localStorage.setItem('amux_dict_learn_log', JSON.stringify([1, 1, 0, 1, 0, 1])));
  await dictateThenEdit(page, 'ping mix peak about pricing', 'ping Mixpeek about pricing');
  await expect(learned(page)).toContainText('Add Mixpeek to the dictionary?', { timeout: 6000 });
  expect(posted).toEqual([]);
  await learned(page).getByRole('button', { name: 'Add' }).click();
  await expect.poll(() => posted.length).toBe(1);
  expect(posted[0]).toEqual({ word: 'mix peak', correct: 'Mixpeek' });
});

test('Undo takes the word out, and it is not learned again', async ({ page }) => {
  const posted = await setup(page);
  await dictateThenEdit(page, 'ping mix peak about pricing', 'ping Mixpeek about pricing');
  await expect(learned(page)).toContainText('Mixpeek', { timeout: 6000 });
  await learned(page).getByRole('button', { name: 'Undo' }).click();
  await expect.poll(() => posted.length).toBe(2);
  expect(posted[1]).toEqual({ deleted: '1?never_learn=1' });   // and the server keeps it off the list
  await dictateThenEdit(page, 'ping mix peak about pricing', 'ping Mixpeek about pricing');
  await page.waitForTimeout(3500);
  expect(posted.length).toBe(2);
});

test('an everyday word or a plain deletion is not learned', async ({ page }) => {
  const posted = await setup(page);
  await dictateThenEdit(page, 'meet with hours team', 'meet with ours team');
  await dictateThenEdit(page, 'send it now please', 'send it please');
  await page.waitForTimeout(3500);
  await expect(learned(page)).toBeHidden();
  await expect(page.locator('#modal-msg')).not.toBeVisible();
  expect(posted).toEqual([]);
});

test('a word from an earlier dictation into the same field is still learned', async ({ page }) => {
  const posted = await setup(page);
  await page.evaluate(() => {
    const t = document.createElement('textarea');
    t.id = 'dict-fix-box';
    t.style.cssText = 'position:fixed;top:120px;left:40px;width:300px;height:80px;z-index:99999';
    document.body.appendChild(t);
    t.value = 'ping mix peak'; (window as any)._dictWatchField(t, 'ping mix peak');
    t.value = 'ping mix peak about pricing'; (window as any)._dictWatchField(t, 'about pricing');
    t.value = 'ping Mixpeek about pricing'; t.dispatchEvent(new Event('input', { bubbles: true }));
    t.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
  });
  await expect(learned(page)).toContainText('Mixpeek', { timeout: 6000 });
  expect(posted[0]).toEqual({ word: 'mix peak', correct: 'Mixpeek', learned: true });
});

test('a correction made just before a second dictation is still learned', async ({ page }) => {
  const posted = await setup(page);
  await page.evaluate(() => {
    const t = document.createElement('textarea');
    t.id = 'dict-fix-box';
    t.style.cssText = 'position:fixed;top:120px;left:40px;width:300px;height:80px;z-index:99999';
    document.body.appendChild(t);
    t.value = 'ping mix peak'; (window as any)._dictWatchField(t, 'ping mix peak', '');
    t.value = 'ping Mixpeek'; t.dispatchEvent(new Event('input', { bubbles: true }));
    // The second dictation lands well inside the 2.5 s pause.
    const before = t.value; t.value = before + ' about pricing'; (window as any)._dictWatchField(t, 'about pricing', before);
  });
  await expect(learned(page)).toContainText('Mixpeek', { timeout: 6000 });
  expect(posted[0]).toEqual({ word: 'mix peak', correct: 'Mixpeek', learned: true });
});

// Owner, 2026-12-16: "I don't see any kind of automatic dictionary adding".
// Fixing a name while also adding a sentence used to count as a rewrite and
// teach nothing (30 takes dropped, 2 words learned). Now the swap inside is
// learned, and a rewritten sentence still teaches nothing.
test('a fix inside a bigger edit is still learned; a rewritten sentence is not', async ({ page }) => {
  const posted = await setup(page);
  await dictateThenEdit(page, 'ping mix peak about the demo', 'ping Mixpeek about the demo and ask Garik for the signed contract by Friday');
  await expect(learned(page)).toContainText('Learned Mixpeek');
  expect(posted).toContainEqual({ word: 'mix peak', correct: 'Mixpeek', learned: true });
  const before = posted.length;
  await page.locator('#dict-learned').evaluate(e => e.remove());
  await dictateThenEdit(page, 'ship the pricing page today', 'I think we should wait on that one');
  await page.waitForTimeout(600);
  expect(posted.length, 'a rewritten sentence teaches nothing').toBe(before);
});

// The server's names pass fixed what the recognizer misheard: that is learned
// without the person touching the text, as Wispr Flow does with names.
test('a name the server corrected is learned with no edit at all', async ({ page }) => {
  const posted = await setup(page);
  await page.evaluate(() => (window as any)._dictLearnFromNames('send it to mix peak research now', 'send it to mixpeek-research now'));
  await expect(learned(page)).toContainText('Learned mixpeek-research');
  expect(posted).toContainEqual({ word: 'mix peak research', correct: 'mixpeek-research', learned: true });
});

// Land review F1/F2: a save slower than 1.5 s inserts the words as heard, and
// its corrected names are still learned when the answer lands.
test('a late save still teaches the names the server corrected', async ({ page }) => {
  const posted = await setup(page);
  await page.route(/\/api\/dictate(\?|$)/, async route => {
    await new Promise(r => setTimeout(r, 2500));
    await route.fulfill({ json: { id: 3, text: 'ping mixpeek-research today', engine: 'apple', words: 3 } }).catch(() => {});
  });
  await page.evaluate(() => (window as any)._dictNativeDone({ text: 'ping mix peak research today', audio: '', ms: 900 }, { take: 'tlate1' }));
  await expect.poll(() => posted.some((p: any) => p && p.word === 'mix peak research' && p.correct === 'mixpeek-research'), { timeout: 8000 }).toBe(true);
});

// Owner, 2026-12-22: no word learned in ten days. A tapped Send empties the box
// from code, so the fix was compared with an empty box, called a rewrite and
// dropped. The words the person left are what teaches.
test('a fix made before a tapped Send is learned, though Send empties the box', async ({ page }) => {
  const posted = await setup(page);
  await page.evaluate(() => {
    const t = document.createElement('textarea');
    t.id = 'dict-fix-box';
    t.style.cssText = 'position:fixed;top:120px;left:40px;width:300px;height:80px;z-index:99999';
    document.body.appendChild(t);
    t.focus();
    t.value = 'ping mix peak about pricing'; (window as any)._dictWatchField(t, 'ping mix peak about pricing', '');
  });
  await page.locator('#dict-fix-box').fill('ping Mixpeek about pricing');
  // As doSend does: no input event, then the box may or may not lose focus.
  await page.locator('#dict-fix-box').evaluate((t: HTMLTextAreaElement) => { t.value = ''; });
  await expect(learned(page)).toContainText('Learned Mixpeek', { timeout: 3000 });
  expect(posted).toEqual([{ word: 'mix peak', correct: 'Mixpeek', learned: true }]);
});

test("another worker's draft put in the box teaches nothing of its own", async ({ page }) => {
  const posted = await setup(page);
  await page.evaluate(() => {
    const t = document.createElement('textarea');
    t.id = 'dict-fix-box';
    document.body.appendChild(t);
    t.value = 'ping mix peak about pricing'; (window as any)._dictWatchField(t, 'ping mix peak about pricing', '');
    t.value = 'ping Mixtape about pricing';   // a draft restored from code, nothing typed
  });
  await page.waitForTimeout(1200);
  expect(posted).toEqual([]);
});
