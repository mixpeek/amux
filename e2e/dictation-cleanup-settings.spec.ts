// Dictation cleanup settings and target context (research 2026-12-20, section 3:
// context-aware cleanup, final pass, snippets, language, formatting switches,
// never-learn, file transcription, dictionary export and import).
// The settings endpoint is answered by the page's own stand-in, so each project
// has its own copy and none of them changes the shared server's settings.
import { test, expect } from './fixtures';
import type { Page, Route } from '@playwright/test';

const DEFAULTS = {
  mic: '', context: '', workers: true, contacts: false, language: 'en',
  formatting: { filler_words: true, spoken_punctuation: false, numerals: false, profanity: false },
  context_kinds: { app: true, window_title: true, document: false, url: false, surrounding: false, selection: false },
  final_pass: 'off', snippets: [] as { trigger: string; text: string }[], never_learn: [] as string[],
};

type Seen = { puts: any[]; dictate: any[]; dictateHeaders: Record<string, string>[] };

async function settle(page: Page, initial: Partial<typeof DEFAULTS> = {}, dictate = false): Promise<Seen> {
  const seen: Seen = { puts: [], dictate: [], dictateHeaders: [] };
  let settings: any = JSON.parse(JSON.stringify({ ...DEFAULTS, ...initial }));
  await page.route('**/api/dictation/settings', async (route: Route) => {
    if (route.request().method() === 'PUT') {
      const patch = route.request().postDataJSON();
      seen.puts.push(patch);
      for (const [k, v] of Object.entries(patch)) {
        settings[k] = v && typeof v === 'object' && !Array.isArray(v) ? { ...(settings[k] || {}), ...(v as object) } : v;
      }
      settings.never_learn = (settings.never_learn || []).map((s: string) => s.trim()).filter(Boolean);
      await route.fulfill({ json: { ok: true, settings } });
      return;
    }
    await route.fulfill({ json: { settings, sources: { workers: 0, dictionary: 0, contacts: 0 }, measured: true } });
  });
  if (dictate) await page.route('**/api/dictate*', async (route: Route) => {
    const req = route.request();
    seen.dictateHeaders.push(req.headers());
    const ct = req.headers()['content-type'] || '';
    seen.dictate.push(ct.includes('json') ? req.postDataJSON() : { raw: true, url: req.url() });
    await route.fulfill({ json: { id: 1, text: 'hello there', words: 2, engine: 'apple', secs: 0.1 } });
  });
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    (window as any)._asked = [];
    (window as any).webkit = { messageHandlers: { amuxDictation: { postMessage: (m: any) => (window as any)._asked.push(m) } } };
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._dictSettingsSave === 'function' && typeof (window as any).switchView === 'function');
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
  return seen;
}

const triggers = (page: Page) => page.locator('.dict-snip-trigger').evaluateAll(els => els.map(e => (e as HTMLInputElement).value));

async function openSettings(page: Page) {
  await page.evaluate(() => (window as any)._dictOpenSettings('settings-dictation-section'));
  await expect(page.locator('#dict-lang')).toBeVisible();
}

test('language, formatting, context, final pass and never-learn save to the server', async ({ page }) => {
  const seen = await settle(page);
  await openSettings(page);
  await expect(page.locator('#dict-lang')).toHaveValue('en');
  await expect(page.locator('#dict-formatting-filler_words')).toBeChecked();
  await expect(page.locator('#dict-context_kinds-app')).toBeChecked();
  await expect(page.locator('#dict-context_kinds-surrounding')).not.toBeChecked();
  await expect(page.locator('#dict-final-pass')).toHaveValue('off');

  await page.locator('#dict-lang').selectOption('auto');
  await expect.poll(() => seen.puts.some(p => p.language === 'auto')).toBe(true);
  await page.locator('#dict-formatting-numerals').check();
  // A nested switch goes with its siblings, so none of them is reset.
  await expect.poll(() => seen.puts.find(p => p.formatting && p.formatting.numerals)?.formatting).toMatchObject({ numerals: true, filler_words: true });
  await page.locator('#dict-context_kinds-surrounding').check();
  await expect.poll(() => seen.puts.find(p => p.context_kinds && p.context_kinds.surrounding)?.context_kinds).toMatchObject({ surrounding: true, app: true });
  await page.locator('#dict-final-pass').selectOption('auto');
  await expect.poll(() => seen.puts.some(p => p.final_pass === 'auto')).toBe(true);
  await page.locator('#dict-never').fill('gonna\nwanna');
  await page.locator('#dict-never-save').click();
  await expect.poll(() => seen.puts.filter(p => Array.isArray(p.never_learn)).at(-1)?.never_learn).toEqual(['gonna', 'wanna']);

  // After a re-render, the controls show what the server holds.
  await page.evaluate(() => (window as any)._dictRenderSettings());
  await expect(page.locator('#dict-lang')).toHaveValue('auto');
  await expect(page.locator('#dict-context_kinds-surrounding')).toBeChecked();
  await expect(page.locator('#dict-never')).toHaveValue('gonna\nwanna');
});

test('styles per kind of app and the repository-name source save to the server', async ({ page }, info) => {
  const seen = await settle(page, { styles: { personal: 'casual', work: 'casual', email: 'formal', code: 'formal', other: 'formal' }, repos: true } as any);
  await openSettings(page);
  for (const [kind, want] of [['personal', 'casual'], ['work', 'casual'], ['email', 'formal'], ['code', 'formal'], ['other', 'formal']])
    await expect(page.locator('#dict-style-' + kind)).toHaveValue(want);
  await expect(page.locator('#dict-src-repos')).toBeChecked();
  await page.locator('#dict-style-personal').selectOption('very_casual');
  // A style goes with its siblings, so none of them is reset.
  await expect.poll(() => seen.puts.find(p => p.styles && p.styles.personal === 'very_casual')?.styles)
    .toEqual({ personal: 'very_casual', work: 'casual', email: 'formal', code: 'formal', other: 'formal' });
  await page.locator('#dict-src-repos').uncheck();
  await expect.poll(() => seen.puts.some(p => p.repos === false)).toBe(true);
  // A repaint shows what the server answered, once that answer is in.
  await expect.poll(async () => {
    await page.evaluate(() => (window as any)._dictRenderSettings());
    return page.locator('#dict-src-repos').isChecked();
  }).toBe(false);
  await expect(page.locator('#dict-style-personal')).toHaveValue('very_casual');
  if (info.project.name !== 'desktop') {
    // On a phone each style picker is a full-height control inside the screen.
    const box = await page.locator('#dict-style-email').boundingBox();
    expect(box!.height).toBeGreaterThanOrEqual(44);
    expect(box!.x + box!.width).toBeLessThanOrEqual(page.viewportSize()!.width + 1);
  }
});

test('snippets are added, kept through a re-render while unsaved, and saved', async ({ page }) => {
  const seen = await settle(page, { snippets: [{ trigger: 'my sig', text: 'Ethan' }] });
  await openSettings(page);
  await expect.poll(() => triggers(page)).toEqual(['my sig']);
  await page.locator('.dict-set-actions').getByRole('button', { name: 'Add snippet' }).click();
  await page.locator('.dict-snip-trigger').nth(1).fill('booking link');
  await page.locator('.dict-snip-text').nth(1).fill('https://mixpeek.com/demo');
  // A background repaint must not wipe a snippet being typed.
  await page.evaluate(() => (window as any)._dictRenderSettings());
  await expect.poll(() => triggers(page)).toEqual(['my sig', 'booking link']);
  await page.locator('#dict-snips-save').click();
  await expect.poll(() => seen.puts.filter(p => p.snippets).at(-1)?.snippets).toEqual([
    { trigger: 'my sig', text: 'Ethan' }, { trigger: 'booking link', text: 'https://mixpeek.com/demo' }]);
  await page.locator('.dict-snip-del').first().click();
  await page.locator('#dict-snips-save').click();
  await expect.poll(() => seen.puts.filter(p => p.snippets).at(-1)?.snippets).toEqual([{ trigger: 'booking link', text: 'https://mixpeek.com/demo' }]);
});

test('a take sends only the context kinds that are switched on, and the language reaches the Mac app', async ({ page }) => {
  const seen = await settle(page, { language: 'es' }, true);
  await page.evaluate(() => (window as any)._dictSettingsLoad());
  await page.evaluate(() => { (window as any).openPeek('dict-ctx-worker'); });
  await page.locator('#peek-cmd-input').fill('Status so far: the pricing page');

  const take = async () => {
    await page.evaluate(() => (window as any)._dictStartRec());
    await expect.poll(() => page.evaluate(() => (window as any)._asked.filter((m: any) => m.op === 'start').length)).toBeGreaterThan(0);
    const id = await page.evaluate(() => (window as any)._dictNative && (window as any)._dictNative.take);
    const before = seen.dictate.length;
    await page.evaluate((t) => (window as any)._dictNativeEvent({ type: 'done', take: t, text: 'is live', ms: 1200 }), id);
    await expect.poll(() => seen.dictate.length).toBeGreaterThan(before);
    return seen.dictate[seen.dictate.length - 1];
  };

  const off = await take();
  const first = await page.evaluate(() => (window as any)._asked.find((m: any) => m.op === 'start'));
  expect(first.lang).toBe('es');
  expect(off.context).toEqual({ app: 'amux', window_title: 'worker dict-ctx-worker' });

  await page.evaluate(() => (window as any)._dictSettingsSave({ context_kinds: { app: false, window_title: false, surrounding: true } }));
  await page.locator('#peek-cmd-input').fill('Status so far: the pricing page');
  const on = await take();
  expect(on.context).toEqual({ before: 'Status so far: the pricing page', after: '' });

  // Selection on and the text around the cursor off: nothing of the field goes,
  // since nothing is selected, and never the text before the cursor.
  await page.evaluate(() => (window as any)._dictSettingsSave({ context_kinds: { surrounding: false, selection: true } }));
  await page.locator('#peek-cmd-input').fill('Status so far: the pricing page');
  const sel = await take();
  expect(sel.context).toBeUndefined();
  await page.evaluate(() => (window as any).closePeek());
});

test('a recorded take sends its context as a header, and an audio file is transcribed into history', async ({ page }) => {
  const seen = await settle(page, {}, true);
  expect(await page.evaluate(() => (window as any)._dictCtxHeader({ app: 'amux', before: 'é' }))).toEqual({
    'X-Amux-Dictation-Context': Buffer.from(JSON.stringify({ app: 'amux', before: 'é' })).toString('base64') });
  expect(await page.evaluate(() => (window as any)._dictCtxHeader(null))).toEqual({});

  await page.evaluate(() => (window as any).switchView('dictation'));
  await page.locator('#dict-file-input').setInputFiles({ name: 'memo.m4a', mimeType: 'audio/mp4', buffer: Buffer.from('not-really-audio') });
  await expect.poll(() => seen.dictate.find(d => d.raw)?.url || '').toContain('source=file');
  await expect(page.locator('.toast, #toast').filter({ hasText: 'memo.m4a' }).first()).toBeVisible();
});

test('the dictionary exports to a file and imports one', async ({ page }) => {
  const seen = await settle(page);
  const file = { kind: 'amux-dictation', version: 1, dictionary: [{ word: 'mix peek', correct: 'Mixpeek' }], snippets: [], never_learn: [] };
  let imported: any = null;
  await page.route('**/api/dictation/dict/export', route => route.fulfill({ json: file }));
  await page.route('**/api/dictation/dict/import', async route => {
    imported = route.request().postDataJSON();
    await route.fulfill({ json: { ok: true, added: 1, already: 0, snippets: 0, never_learn: 0 } });
  });
  await page.evaluate(() => (window as any)._dictOpenSettings('settings-dictionary-section'));
  const download = page.waitForEvent('download');
  await page.locator('#dict-dict-body').getByRole('button', { name: 'Export' }).click();
  expect((await download).suggestedFilename()).toBe('amux-dictionary.json');
  await page.locator('#dict-import-input').setInputFiles({ name: 'd.json', mimeType: 'application/json', buffer: Buffer.from(JSON.stringify(file)) });
  await expect.poll(() => imported).toEqual(file);
  await expect(page.locator('.toast, #toast').filter({ hasText: 'Imported 1 new word' }).first()).toBeVisible();
  expect(seen.puts).toEqual([]);
});

test('on a phone the new controls are at least 44 px and the snippet row fits 375 px', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'phone layout');
  await settle(page, { snippets: [{ trigger: 'my sig', text: 'Ethan' }] });
  await openSettings(page);
  for (const [part, sel] of [['dictation-history-section', '#dict-file-btn'], ['settings-dictation-section', '.dict-snip-del']]) {
    await page.evaluate(p => (window as any)._dictTabShow(p), part);
    const box = await page.locator(sel).first().boundingBox();
    if (!box) continue;
    expect(box.height, sel).toBeGreaterThanOrEqual(44);
  }
  const row = await page.locator('.dict-snip-row').first().boundingBox();
  const vw = page.viewportSize()!.width;
  expect(row!.x + row!.width).toBeLessThanOrEqual(vw + 1);
});
