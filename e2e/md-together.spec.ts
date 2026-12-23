// Owner, 2026-12-23: people and workers edit one document together, live, and
// each sees who the others are and where. Two people in separate browsers (the
// owner and an invited member) and one worker editing through /api/doc, on a
// desktop and at 375px: everyone's text survives, each sees the others by
// name, undo takes back only your own edits, someone leaving takes their
// cursor with them, and a reload shows the same text everywhere.
import { test, expect } from './fixtures';
import type { APIRequestContext, Browser, BrowserContext, Page, TestInfo } from '@playwright/test';
import { createHash, randomBytes } from 'node:crypto';
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { cleanup } from './teardown';

type Win = any;
const SRC = '# Plan\n\nWe ship on Friday.\nThe team is ready.\n';

function sizeFor(info: TestInfo) {
  return info.project.name === 'desktop' ? { width: 1280, height: 800 } : { width: 375, height: 812 };
}

async function dismissTour(c: BrowserContext) {
  await c.addInitScript(() => { try { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_cloud_offer', '{"dismissed":1}'); } catch {} });
}

async function openLive(p: Page, path: string) {
  await p.goto('/');
  await p.waitForFunction(() => typeof (window as Win).openFilePreview === 'function');
  await p.evaluate(f => (window as Win).openFilePreview(f), path);
  await p.waitForFunction(f => { const d = (window as Win).eval('typeof _fileData === "undefined" ? null : _fileData'); return !!d && d.path === f; }, path, { timeout: 15_000 });
  await p.evaluate(() => (window as Win)._mdxSetMode('edit', false));
  await p.waitForFunction(() => (window as Win).eval('_mdxLiveOn()'), null, { timeout: 20_000 });
}
const value = (p: Page) => p.evaluate(() => (document.getElementById('file-edit-ta') as HTMLTextAreaElement).value);
// A caret where a person would click, then real keys.
async function caretAfter(p: Page, text: string) {
  await p.evaluate(t => {
    const ta = document.getElementById('file-edit-ta') as HTMLTextAreaElement, i = ta.value.indexOf(t) + t.length;
    ta.focus(); ta.setSelectionRange(i, i);
  }, text);
}
// Undo goes back a word at a time. Pressed past the first thing this page
// typed, it must stop there and not start on anyone else's.
async function undoAll(p: Page) { for (let i = 0; i < 8; i++) await p.evaluate(() => (window as Win)._mdxHistStep(-1)); }
const both = async (pages: Page[], want: string) => { for (const p of pages) await expect.poll(() => value(p), { timeout: 10_000 }).toBe(want); };
const names = (p: Page) => p.locator('#mdx-peers .mdx-pc').evaluateAll(els => els.map(e => (e as HTMLElement).dataset.name).sort());

async function twoPeople(browser: Browser, owner: Page, request: APIRequestContext, info: TestInfo) {
  const viewport = sizeFor(info);
  await owner.setViewportSize(viewport);
  await dismissTour(owner.context());
  await owner.goto('/');
  await owner.waitForFunction(() => typeof (window as Win).apiCall === 'function');
  const token = await owner.evaluate(() => (window as Win)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const email = `ann-${info.project.name}-${randomBytes(3).toString('hex')}@example.com`;
  const res = await request.post('/api/org/invites', { headers: auth, data: { email, scope_level: 'global', grant_host_access: true } });
  expect(res.status(), await res.text()).toBe(201);
  const invite = await res.json();
  const url = invite.url || invite.invite_url || invite.link;
  expect(url, JSON.stringify(invite)).toContain('/invite/');
  const c = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: 'block', viewport });
  await dismissTour(c);
  const ann = await c.newPage();
  await ann.goto(new URL(url).pathname);
  await ann.locator('#name').fill('Ann');
  await Promise.all([ann.waitForURL(u => u.pathname === '/'), ann.getByRole('button', { name: 'Join workspace' }).click()]);
  return { ann, annContext: c, auth, annName: email.split('@')[0] };
}

async function doc() {
  const dir = await realpath(await mkdtemp(join(tmpdir(), 'amux-md-together-')));
  const file = join(dir, 'plan.md');
  await writeFile(file, SRC);
  return { dir, file };
}

test('two people write one document: both texts stay, each sees the other by name, undo is your own, leaving takes the cursor', async ({ page: owner, browser, request }, info) => {
  test.setTimeout(120_000);
  const { dir, file } = await doc();
  const { ann, annContext, annName } = await twoPeople(browser, owner, request, info);
  try {
    await openLive(owner, file);
    await openLive(ann, file);
    await caretAfter(ann, 'ready');
    await ann.keyboard.type(' and rested');
    await caretAfter(owner, 'Friday');
    await owner.keyboard.type(' at noon');
    const merged = SRC.replace('ready', 'ready and rested').replace('Friday', 'Friday at noon');
    await both([owner, ann], merged);

    // Each sees the other, by the name the server gives, where they are.
    await expect.poll(() => names(owner)).toEqual([annName.slice(0, 24)]);
    await expect.poll(async () => (await names(ann)).length).toBe(1);
    await expect(owner.locator('#mdx-who')).toHaveAttribute('aria-label', new RegExp('Also here: ' + annName));
    const seen = await owner.evaluate(() => {
      const bar = document.querySelector('#mdx-peers .mdx-pc-bar')!.getBoundingClientRect();
      const tag = document.querySelector('#mdx-peers .mdx-pc-tag') as HTMLElement;
      const ta = document.getElementById('file-edit-ta')!.getBoundingClientRect();
      return { bar: { x: bar.x, y: bar.y, h: bar.height }, ta: { x: ta.x, y: ta.y, r: ta.right, b: ta.bottom }, tag: tag.textContent, wide: document.documentElement.scrollWidth <= innerWidth };
    });
    expect(seen.bar.h).toBeGreaterThan(8);
    expect(seen.bar.x).toBeGreaterThan(seen.ta.x);
    expect(seen.bar.x).toBeLessThan(seen.ta.r);
    expect(seen.bar.y).toBeGreaterThan(seen.ta.y);
    expect(seen.tag, 'an initial, so colour is not the only cue').toBe('A');
    expect(seen.wide, 'nothing makes the page wider than the screen').toBe(true);
    if (sizeFor(info).width === 375) {
      await expect(owner.locator('#mdx-peers .mdx-pc-name'), 'a name would cover the line above').toBeHidden();
    } else {
      await expect(owner.locator('#mdx-peers .mdx-pc')).toHaveClass(/idle/, { timeout: 5_000 });   // still: the name fades
      await ann.keyboard.press('ArrowLeft');
      await expect(owner.locator('#mdx-peers .mdx-pc')).not.toHaveClass(/idle/);                     // and returns
    }

    // The owner undoes, then types: Ann's words are not touched by either.
    await undoAll(owner);
    await both([owner, ann], SRC.replace('ready', 'ready and rested'));
    await caretAfter(owner, 'Friday');
    await owner.keyboard.type('!');
    const after = SRC.replace('ready', 'ready and rested').replace('Friday', 'Friday!');
    await both([owner, ann], after);
    await expect.poll(() => readFile(file, 'utf8'), { timeout: 10_000 }).toBe(after);

    // A reload shows the same text; leaving takes the cursor and the initial.
    await ann.reload();
    await openLive(ann, file);
    await both([owner, ann], after);
    await caretAfter(ann, '# Plan');
    await ann.keyboard.press('ArrowLeft');
    await expect.poll(async () => (await names(owner)).length).toBe(1);
    await annContext.close();
    await expect(owner.locator('#mdx-peers')).toHaveCount(0, { timeout: 10_000 });
    await expect(owner.locator('#mdx-who')).toBeHidden();
    expect(await value(owner)).toBe(after);
  } finally {
    await cleanup('close the second person', () => annContext.close());
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('two people and a worker write one document: all three stay, and the worker is seen as a worker', async ({ page: owner, browser, request }, info) => {
  test.setTimeout(120_000);
  const { dir, file } = await doc();
  const home = JSON.parse(process.env.AMUX_E2E_HOMES || '{}')[info.project.name] as string;
  const lane = `writer-${info.project.name}`, secret = randomBytes(24).toString('hex');
  // What a worker's launch leaves: the hash of its own token.
  await mkdir(join(home, 'worker-tokens'), { recursive: true });
  await writeFile(join(home, 'worker-tokens', `${lane}.sha256`), createHash('sha256').update(secret).digest('hex'));
  const { ann, annContext, auth } = await twoPeople(browser, owner, request, info);
  const worker = { ...auth, Authorization: '', 'X-Amux-Session': lane, 'X-Amux-Worker-Token': secret };
  try {
    await openLive(owner, file);
    await openLive(ann, file);
    const read = await (await request.get('/api/doc?path=' + encodeURIComponent(file), { headers: worker })).json();
    expect(read.content).toBe(SRC);
    // Both people type after the worker read, and it edits from what it read.
    await caretAfter(owner, 'Friday');
    await owner.keyboard.type(' at noon');
    await caretAfter(ann, '# Plan');
    await ann.keyboard.type(' B');
    const r = await request.post('/api/doc/edit', { headers: worker, data: { path: file, version: read.version, edits: [{ find: 'The team is ready.', replace: 'The team is ready. Tests pass.' }] } });
    expect(r.status(), await r.text()).toBe(200);
    expect(await r.json()).toMatchObject({ actor: 'worker:' + lane, proven_by: 'worker_token', open: true });
    const all = SRC.replace('# Plan', '# Plan B').replace('Friday', 'Friday at noon').replace('ready.', 'ready. Tests pass.');
    await both([owner, ann], all);
    await expect.poll(() => readFile(file, 'utf8')).toBe(all);
    for (const p of [owner, ann]) {
      await expect(p.locator(`#mdx-peers .mdx-pc.worker[data-name="${lane.slice(0, 24)}"]`)).toHaveCount(1);
      await expect(p.locator('#mdx-peers .mdx-pc.worker .mdx-pc-tag svg'), 'the worker icon').toHaveCount(1);
      await expect(p.locator('#mdx-who')).toHaveAttribute('title', new RegExp(lane + ' \\(worker\\)'));
    }
    // The owner's undo leaves the worker's and Ann's text; the worker's place goes away.
    await undoAll(owner);
    await both([owner, ann], all.replace(' at noon', ''));
    await expect(owner.locator('#mdx-peers .mdx-pc.worker')).toHaveCount(0, { timeout: 15_000 });

    // The owner corrects the worker, and the record can say so.
    await caretAfter(owner, 'Tests pass');
    await owner.keyboard.type(' twice');
    await expect.poll(async () => {
      const d = await (await request.get('/api/doc/edits?corrections=1&path=' + encodeURIComponent(file), { headers: auth })).json();
      return d.edits.map((e: any) => [e.person, e.worker, e.before, e.after]);
    }, { timeout: 20_000 }).toEqual([['owner', 'worker:' + lane, 'The team is ready. Tests pass.', 'The team is ready. Tests pass twice.']]);
  } finally {
    await cleanup('close the second person', () => annContext.close());
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
