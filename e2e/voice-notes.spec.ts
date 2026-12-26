// Voice notes in the Record tab (owner, 2026-12-23): a note records on the
// device with amux out of reach, survives a reload there, uploads once amux
// answers, and lands in the folder chosen in the tab. The folder is a plain
// folder, so each note opens in the file viewer and the folder opens in Files.
//
// "Out of reach" is page.route aborting the recordings API, the same refusal a
// dropped connection gives fetch. The microphone is the WebAudio tone
// recorder.spec.ts uses, for the reason given there. Chromium only, as there:
// the WebKit build Playwright ships cannot be relied on for MediaRecorder.
import { test, expect, Page } from './fixtures';
import * as fs from 'fs';
import * as path from 'path';
import { useRecordingsDir } from './recordings-dir';
import { cleanup } from './teardown';
import { startOwnServer } from './own-server';

declare const _recorderLive: { id: string } | null;
declare function _recorderChunks(id: string): Promise<unknown[]>;
declare function switchView(view: string): void;
declare const _filesPath: string;

// Chromium switches: WebKit exits at launch on --autoplay-policy, which failed
// the one test here that runs in every engine.
test.use({ launchOptions: [async ({ browserName }, use) => {
  await use(browserName === 'chromium' ? { args: ['--autoplay-policy=no-user-gesture-required', ...(process.env.AMUX_E2E_AUDIO === '1' ? [] : ['--mute-audio'])] } : {});
}, { scope: 'worker' }] });
test.beforeEach(async ({ context }) => {
  await context.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    navigator.mediaDevices.getUserMedia = async () => {
      const ctx = new AudioContext();
      await ctx.resume().catch(() => {});
      const tone = ctx.createOscillator();
      const out = ctx.createMediaStreamDestination();
      tone.connect(out);
      tone.start();
      return out.stream;
    };
  });
});

const AUDIO = /\.(m4a|mp4|webm|ogg|aac|wav)$/;
const ALL_RECORDINGS = /\/api\/recordings(\/|\?|$)/;
const UPLOADS = /\/api\/recordings\/(upload|sessions)/;

function audioFilesFor(dir: string, id: string): string[] {
  if (!fs.existsSync(dir)) return [];
  return fs.readdirSync(dir).filter((f) => f.includes(id) && AUDIO.test(f));
}

async function openRecord(page: Page) {
  await page.waitForFunction(() => typeof (window as any)._recorderInit === 'function');
  await page.evaluate(() => switchView('record'));
  await expect(page.locator('#record-view')).toBeVisible();
}

async function chunksOf(page: Page, id: string): Promise<number> {
  return page.evaluate(async (rid) => (await _recorderChunks(rid)).length, id);
}

async function recordNote(page: Page): Promise<string> {
  await page.locator('#recorder-btn').click();
  await expect(page.locator('#recorder-btn')).toHaveAttribute('aria-pressed', 'true');
  await expect.poll(() => page.evaluate(async () => (_recorderLive ? (await _recorderChunks(_recorderLive.id)).length : 0)), { timeout: 10_000 })
    .toBeGreaterThanOrEqual(2);
  const id = await page.evaluate(() => _recorderLive!.id);
  await page.locator('#rec-stop').click();
  await expect(page.locator('#recorder-btn')).toHaveAttribute('aria-pressed', 'false');
  return id;
}

/** amux becomes reachable: the browser's online event is what starts the upload. */
async function reconnect(page: Page, pattern: RegExp) {
  await page.unroute(pattern);
  await page.evaluate(() => window.dispatchEvent(new Event('online')));
}

test.describe('recording on the device', () => {
test.skip(({ browserName }) => browserName !== 'chromium', 'MediaRecorder is only dependable in the Chromium build');

test('a voice note made while amux is unreachable stays on this device through a reload, then uploads and the device copy goes', async ({ page }) => {
  await page.goto('/');
  const { dir } = await useRecordingsDir(page);
  await page.route(ALL_RECORDINGS, (r) => r.abort('internetdisconnected'));
  await openRecord(page);
  const id = await recordNote(page);
  const row = page.locator(`.recorder-item[data-rec-id="${id}"]`);
  await expect(row).toHaveAttribute('data-sync-state', 'local');
  await expect(row.locator('.recorder-sync')).toContainText('Saved on this device');
  expect(await chunksOf(page, id)).toBeGreaterThan(0);
  expect(audioFilesFor(dir, id)).toHaveLength(0);

  // The route stays blocked across the reload: the note is still here, still local.
  await page.reload();
  await openRecord(page);
  await expect(row).toHaveAttribute('data-sync-state', 'local');
  expect(await chunksOf(page, id)).toBeGreaterThan(0);
  expect(audioFilesFor(dir, id)).toHaveLength(0);

  await reconnect(page, ALL_RECORDINGS);
  await expect(row).toHaveAttribute('data-sync-state', 'synced', { timeout: 45_000 });
  await expect(row.locator('.recorder-sync')).toContainText('On the amux machine');
  expect(audioFilesFor(dir, id)).toHaveLength(1);
  // The device copy is dropped only because the server's sha256 matched it.
  expect(await chunksOf(page, id)).toBe(0);
});

test('changing the folder in the Record tab moves where the next note lands, and the note opens in the file viewer', async ({ page }) => {
  test.setTimeout(120_000);
  // The folder is one setting per server. Moving it on the shared one broke the recorder specs
  // running beside this, and their setup moved it back under this one.
  const own = await startOwnServer();
  try {
  await page.goto(own.url);
  const { dir } = await useRecordingsDir(page);
  const moved = path.join(dir, `moved-${Date.now().toString(36)}`);
  await page.route(UPLOADS, (r) => r.abort('internetdisconnected'));
  await openRecord(page);
  const id = await recordNote(page);
  const row = page.locator(`.recorder-item[data-rec-id="${id}"]`);
  await expect(row).toHaveAttribute('data-sync-state', 'local');

    await page.locator('.recorder-settings summary').click();
    await page.locator('#recorder-dir').fill(moved);
    await page.locator('.recorder-dir-row button').click();
    await expect(page.locator('#recorder-dir-help')).toContainText('Saved in amux settings');
    expect(fs.statSync(moved).isDirectory()).toBe(true);

    await reconnect(page, UPLOADS);
    await expect(row).toHaveAttribute('data-sync-state', 'synced', { timeout: 45_000 });
    expect(audioFilesFor(moved, id)).toHaveLength(1);
    expect(audioFilesFor(dir, id)).toHaveLength(0);

    // The note is a file in that folder: it opens in the normal file viewer.
    const more = row.locator('[data-rec-more]');
    await expect(more).toBeVisible({ timeout: 20_000 });
    await more.click();
    await page.locator('.explore-menu-popup [data-rec-open-file]').click();
    const overlay = page.locator('#file-overlay');
    await expect(overlay).toHaveClass(/active/);
    const opened = await overlay.getAttribute('data-path');
    // macOS may name the temp folder through /private; the tail is what identifies it.
    expect(opened).toMatch(new RegExp(`/${path.basename(moved)}/${audioFilesFor(moved, id)[0].replace(/\./g, '\\.')}$`));
    await page.evaluate(() => (window as any).closeFilePreview());

    // And the folder opens in Files.
    await page.evaluate(() => switchView('record'));
    await page.locator('#recorder-open-folder').click();
    await expect(page.locator('#files-view')).toBeVisible();
    await expect.poll(() => page.evaluate(() => String(_filesPath || ''))).toMatch(new RegExp(`/${path.basename(moved)}/?$`));
  } finally {
    await cleanup('stop the server of its own', () => own.stop());
  }
});
});

// The recording card's ⋯ is the Files view's own menu (_showFilesMenu) with
// the recording's items first. The recording is filed through the upload API
// so this runs in every engine, WebKit included.
test('a recording card opens the shared file menu, and Copy path gives the recording\'s absolute path', async ({ page }) => {
  await page.addInitScript(() => {
    (window as any).__copied = [];
    try {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: {
        writeText: async (t: string) => { (window as any).__copied.push(t); },
      } });
    } catch (e) { /* the fallback copy path still runs */ }
  });
  await page.goto('/');
  const { dir, token } = await useRecordingsDir(page);
  const id = `rmenu${Date.now().toString(36)}`;
  const now = Date.now();
  const q = new URLSearchParams({ id, started_at: String(now - 4000), ended_at: String(now), dur_ms: '4000',
    tz_offset_min: String(-new Date().getTimezoneOffset()), mime: 'audio/webm', device: 'e2e' });
  const up = await page.request.post(`/api/recordings/upload?${q}`, {
    headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'audio/webm' }, data: Buffer.from('voice note bytes for the menu test'),
  });
  expect(up.status(), await up.text()).toBe(200);
  const filed = await up.json();
  expect(path.isAbsolute(filed.path)).toBe(true);
  expect(audioFilesFor(dir, id)).toHaveLength(1);

  await openRecord(page);
  const row = page.locator(`.recorder-item[data-rec-id="${id}"]`);
  await expect(row).toBeVisible({ timeout: 20_000 });
  await expect(row.getByRole('button', { name: 'Play' })).toBeVisible();
  await row.locator('[data-rec-more]').click();
  const menu = page.locator('.explore-menu-popup');
  await expect(menu).toBeVisible();
  const items = (await menu.locator('.explore-menu-item').allTextContents()).map((t) => t.trim());
  for (const want of ['Open', 'Send to worker', 'Share link', 'Open folder', 'Copy folder path', 'Copy path', 'Copy link', 'Download']) {
    expect(items, `menu items: ${items.join(' | ')}`).toContain(want);
  }
  // Rename and delete would orphan the sidecar that names the file.
  expect(items).not.toContain('Rename');
  expect(items).not.toContain('Delete file');
  const box = await menu.boundingBox();
  const vp = page.viewportSize()!;
  expect(box!.x).toBeGreaterThanOrEqual(0);
  expect(box!.x + box!.width).toBeLessThanOrEqual(vp.width);

  await menu.locator('.explore-menu-item', { hasText: /^Copy path$/ }).click();
  await expect(menu).toHaveCount(0);
  await expect.poll(() => page.evaluate(() => (window as any).__copied as string[])).toEqual([filed.path]);
});
