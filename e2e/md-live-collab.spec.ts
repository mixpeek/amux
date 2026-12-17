// Owner, 2026-12-14: Yjs is the merge layer for everything multiplayer, with
// realtime rooms as its transport and the server holding the merged doc
// (yrs, api/rt_y.rs). Shared markdown files are the first adopter: two people
// type into one file at once, the server writes the merged text to disk, a
// change made on disk by something else reaches both, and a client that drops
// offline and comes back keeps what it typed and gets what it missed.
import { test, expect } from './fixtures';
import type { Browser, Page } from '@playwright/test';
import { mkdtemp, writeFile, readFile, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { cleanup } from './teardown';

type Win = any;

async function client(browser: Browser) {
  const c = await browser.newContext();
  await c.addInitScript(() => { try { localStorage.setItem('amux_walkthrough_done', '1'); if (!localStorage.getItem('amux_cloud_offer')) localStorage.setItem('amux_cloud_offer', '{"dismissed":1}'); } catch {} });
  const p = await c.newPage();
  p.on('console', m => { if (/\[rt\]|error/i.test(m.text())) console.log('[page]', m.text().slice(0, 300)); });
  return { c, p };
}

async function openLive(p: Page, path: string) {
  await p.goto('/');
  await p.waitForFunction(() => typeof (window as Win).openFilePreview === 'function');
  await p.evaluate(f => (window as Win).openFilePreview(f), path);
  await p.waitForFunction(f => { const d = (window as Win).eval('typeof _fileData === "undefined" ? null : _fileData'); return !!d && d.path === f; }, path, { timeout: 15_000 });
  await p.evaluate(() => (window as Win)._mdxSetMode('edit', false));
  await p.waitForFunction(() => { const l = (window as Win).eval('_mdxLive'); return !!(l.h && l.h.isReady()); }, null, { timeout: 20_000 });
}

// An edit as the textarea sees one: text at a position, then an input event.
async function typeAt(p: Page, at: number | 'end', text: string) {
  await p.evaluate(({ at, text }) => {
    const ta = document.getElementById('file-edit-ta') as HTMLTextAreaElement;
    const i = at === 'end' ? ta.value.length : at;
    ta.focus();
    ta.setRangeText(text, i, i, 'end');
    ta.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: text }));
  }, { at, text });
}
const value = (p: Page) => p.evaluate(() => (document.getElementById('file-edit-ta') as HTMLTextAreaElement).value);

test('shared markdown: two people type at once, the file holds the merge, a disk change and a reconnect converge', async ({ browser }) => {
  test.setTimeout(120_000);
  const dir = await mkdtemp(join(tmpdir(), 'amux-md-live-'));
  const file = join(dir, 'plan.md');
  await writeFile(file, '# Plan\n\nfirst\n');
  const A = await client(browser), B = await client(browser);
  try {
    await openLive(A.p, file);
    await openLive(B.p, file);
    await expect(A.p.locator('#mdx-dirty')).toHaveText(/Live · 2 here/, { timeout: 10_000 });

    // Both type at the same moment, neither having seen the other.
    await Promise.all([typeAt(A.p, 'end', 'from A\n'), typeAt(B.p, 0, '<!-- B -->\n')]);
    const merged = '<!-- B -->\n# Plan\n\nfirst\nfrom A\n';
    await expect.poll(() => value(A.p), { timeout: 10_000 }).toBe(merged);
    await expect.poll(() => value(B.p), { timeout: 10_000 }).toBe(merged);
    await expect.poll(() => readFile(file, 'utf8'), { message: 'the server wrote the merged text to the file', timeout: 10_000 }).toBe(merged);
    // Nothing unsaved anywhere: the server saves, the tabs do not.
    await expect(A.p.locator('#mdx-dirty')).not.toHaveText('Unsaved');

    // Something else (a worker, an editor) writes the file: both tabs get it.
    await new Promise(r => setTimeout(r, 1100));   // a distinct mtime
    await writeFile(file, merged + 'from disk\n');
    await expect.poll(() => value(A.p), { timeout: 10_000 }).toBe(merged + 'from disk\n');
    await expect.poll(() => value(B.p), { timeout: 10_000 }).toBe(merged + 'from disk\n');

    // B drops off the network and keeps typing; A types meanwhile.
    await B.c.setOffline(true);
    await B.p.evaluate(() => { const w = window as Win; const r = w.eval('_rt'); if (r.ws) r.ws.close(); });
    await B.p.waitForFunction(() => !(window as Win).eval('_rt').open, null, { timeout: 10_000 });
    await typeAt(B.p, 0, 'offline B ');
    await typeAt(A.p, 'end', 'meanwhile A\n');
    await expect.poll(() => value(A.p), { timeout: 5_000 }).toBe(merged + 'from disk\nmeanwhile A\n');
    expect(await value(A.p), 'A has not seen the offline edit yet').not.toContain('offline B');

    // B comes back: it gets A's edit and A gets B's, once each.
    await B.c.setOffline(false);
    const final = 'offline B ' + merged + 'from disk\nmeanwhile A\n';
    await expect.poll(() => value(B.p), { timeout: 20_000 }).toBe(final);
    await expect.poll(() => value(A.p), { timeout: 20_000 }).toBe(final);
    await expect.poll(() => readFile(file, 'utf8'), { timeout: 10_000 }).toBe(final);
  } finally {
    await cleanup('close client A', () => A.c.close());
    await cleanup('close client B', () => B.c.close());
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

// A path this checkout lacks opens from git history (source:"git"). It has no
// file behind a room, so it must not go live: the empty room replaced its text
// with nothing (owner, 2026-12-16: a design doc linked by its repo path opened
// blank on a phone).
test('a markdown file shown from git history keeps its text and never joins a live room', async ({ page }) => {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._mdxLiveStart === 'function', null, { timeout: 30_000 });
  const r = await page.evaluate(async () => {
    const w = window as any;
    const data = { path: '/nowhere/on/disk/design.md', content: '# Kept\n\nfrom git', is_markdown: true, source: 'git' };
    await w._mdxLiveStart(data);
    const live = w.eval('_mdxLive');
    return { joined: !!live.h, path: live.path, content: data.content };
  });
  expect(r.joined).toBe(false);
  expect(r.path).toBeNull();
  expect(r.content).toContain('# Kept');
});

// 2026-12-17: typing in an open file was thrown away when a worker saved a
// change lower down, because the merge needed everything above it untouched.
test('a save made elsewhere while typing keeps both, on other lines and on the same one', async ({ browser }) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-md-live-'));
  const file = join(dir, 'plan.md');
  const src = '# Plan\n\nline one\nline two\nline three\nline four\n';
  await writeFile(file, src);
  const A = await client(browser);
  try {
    await openLive(A.p, file);
    // Their save and the typing land together, inside one save interval.
    await Promise.all([
      writeFile(file, src.replace('line two', 'line two (theirs)').replace('line four', 'line four (theirs)')),
      typeAt(A.p, 8, 'MINE '),
    ]);
    const both = '# Plan\n\nMINE line one\nline two (theirs)\nline three\nline four (theirs)\n';
    await expect.poll(() => readFile(file, 'utf8'), { timeout: 10_000 }).toBe(both);
    await expect.poll(() => value(A.p), { timeout: 10_000 }).toBe(both);
    await new Promise(r => setTimeout(r, 1100));
    await Promise.all([writeFile(file, both.replace('line three', 'line three, reworded')), typeAt(A.p, both.indexOf('line three'), 'MY ')]);
    await expect.poll(() => readFile(file, 'utf8'), { timeout: 10_000 }).toBe(both.replace('line three', 'MY line three, reworded'));
  } finally {
    await cleanup('close client A', () => A.c.close());
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('a file deleted while it is open live says so, and is not written back', async ({ browser }) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-md-live-'));
  const file = join(dir, 'plan.md');
  await writeFile(file, '# Plan\n');
  const A = await client(browser);
  try {
    await openLive(A.p, file);
    await rm(file);
    await expect(A.p.locator('#mdx-dirty')).toHaveText('Moved or deleted', { timeout: 12_000 });
    expect(await value(A.p), 'the text stays on screen').toBe('# Plan\n');
    await expect(readFile(file, 'utf8')).rejects.toThrow();
  } finally {
    await cleanup('close client A', () => A.c.close());
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

// 2026-12-17: every dropped connection (each server deploy is one) wrote an
// open markdown file twice over, and typing done while offline was lost if the
// file was closed or the page reloaded before the connection came back.
const drop = (p: Page) => p.evaluate(() => { const r = (window as Win).eval('_rt'); if (r.ws) r.ws.close(); if (r.es) r.es.onerror(); });
const live = (p: Page) => p.waitForFunction(() => { const l = (window as Win).eval('_mdxLive'); return !!(l.h && l.h.isReady()); }, null, { timeout: 30_000 });
for (const how of ['only watching', 'stays open', 'closes the file', 'reloads the page'] as const) {
  test(`a dropped connection neither doubles the file nor loses typing: ${how}`, async ({ browser }) => {
    test.setTimeout(120_000);
    const dir = await mkdtemp(join(tmpdir(), 'amux-md-live-'));
    const file = join(dir, 'plan.md');
    await writeFile(file, '# Plan\n\nbody\n');
    const A = await client(browser);
    try {
      await openLive(A.p, file);
      await typeAt(A.p, 'end', 'one\n');
      await expect.poll(() => readFile(file, 'utf8'), { timeout: 10_000 }).toBe('# Plan\n\nbody\none\n');
      await expect(A.p.locator('#mdx-dirty')).toHaveText('Live · saved', { timeout: 10_000 });
      if (how === 'only watching') {
        // Two drops with the network up, as two deploys.
        await drop(A.p); await live(A.p); await drop(A.p); await live(A.p);
        await new Promise(r => setTimeout(r, 1500));
        expect(await readFile(file, 'utf8')).toBe('# Plan\n\nbody\none\n');
        expect(await value(A.p)).toBe('# Plan\n\nbody\none\n');
        return;
      }
      await A.c.setOffline(true);
      await drop(A.p);
      await typeAt(A.p, 'end', 'two\n');
      await expect(A.p.locator('#mdx-dirty')).not.toContainText('Live');
      // Long enough for the page to queue it (autosave), with nothing to reach.
      await new Promise(r => setTimeout(r, 4000));
      if (how === 'closes the file') await A.p.evaluate(() => (window as Win).closeFilePreview());
      await A.c.setOffline(false);
      if (how === 'reloads the page') await A.p.reload();
      const want = '# Plan\n\nbody\none\ntwo\n';
      await expect.poll(() => readFile(file, 'utf8'), { timeout: 30_000 }).toBe(want);
      if (how === 'stays open') {
        await live(A.p);
        await typeAt(A.p, 'end', 'three\n');
        await expect.poll(() => readFile(file, 'utf8'), { timeout: 10_000 }).toBe(want + 'three\n');
      }
      await new Promise(r => setTimeout(r, 2000));
      expect((await readFile(file, 'utf8')).match(/# Plan/g)).toHaveLength(1);
    } finally {
      await cleanup('close client A', () => A.c.close());
      await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
    }
  });
}
