// Trim and share a screen recording (research/athena-vs-amux-2026-12-20.md
// item 12): the Video tab keeps a trimmed copy beside the original
// (POST /api/recordings/<id>/trim), plays it, restores the original, and
// Share link makes the file's public link through Apps (the file viewer's
// Make public), so the link is listed and revocable there.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';
import { useRecordingsDir } from './recordings-dir';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { spawnSync } from 'child_process';

declare function switchView(view: string): void;

const T0 = 1789426263000;

function makeVideo(): string | null {
  const out = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'amux-trim-e2e-')), 'src.mp4');
  const r = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-y', '-f', 'lavfi', '-i', 'testsrc=duration=6:size=320x240:rate=10',
    '-g', '5', '-pix_fmt', 'yuv420p', out]);
  return r.status === 0 && fs.existsSync(out) ? out : null;
}

async function seed(page: Page, project: string) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const { dir, token } = await useRecordingsDir(page);
  const src = makeVideo();
  test.skip(!src, 'ffmpeg is not installed here, so there is no video to trim');
  const id = `trim-${project}-${Date.now()}`.replace(/[^a-zA-Z0-9-]/g, '-').slice(0, 60);
  const up = await page.request.post(`/api/recordings/upload?id=${id}&started_at=${T0}&dur_ms=6000&tz_offset_min=0&source=mac-display`,
    { headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'video/mp4' }, data: fs.readFileSync(src!) });
  expect(up.status(), await up.text()).toBe(200);
  const v = await up.json();
  await page.waitForFunction(() => typeof (window as any)._recSelect === 'function');
  await page.evaluate(() => switchView('record'));
  await expect(page.locator('#record-view')).toBeVisible();
  await page.evaluate(async (rid) => { await (window as any)._recorderLoadServer(); (window as any)._recorderRender(); await (window as any)._recSelect(rid); }, id);
  await page.locator('#rec-detail .rec-tab[data-t="audio"]').click();
  await expect(page.locator('#rec-detail-body video#rec-audio')).toHaveCount(1);
  return { id, dir, token, file: path.join(dir, v.file) };
}

test('a screen recording trims to a kept copy, restores, and shares a link', async ({ page }, info) => {
  test.setTimeout(90_000);   // the trim encodes the video again
  const { id, token, file } = await seed(page, info.project.name);
  const auth = { Authorization: `Bearer ${token}` };
  try {
    const original = fs.readFileSync(file);
    const bar = page.locator('#rec-detail-body .rec-trim');
    await expect(bar).toBeVisible();
    await page.locator('#rec-trim-from').fill('0:01');
    await page.locator('#rec-trim-to').fill('0:04');
    // A range chosen but not trimmed shares nothing.
    const early: string[] = [];
    page.on('request', r => { if (r.method() === 'POST' && r.url().includes('/api/page-links')) early.push(r.url()); });
    await page.locator('#rec-share').click();
    await expect(page.locator('#rec-trim-note')).toContainText('Press Trim first');
    expect(early, 'no link is made for the untrimmed recording').toEqual([]);
    await page.locator('#rec-trim-go').click();
    await expect(bar.locator('.rec-trim-was')).toHaveText('Trimmed to 0:01 to 0:04', { timeout: 30_000 });
    await expect(page.locator('#rec-detail-body video#rec-audio')).toHaveAttribute('src', /\.trim\.mp4/);
    const one = await (await page.request.get(`/api/recordings/${id}`, { headers: auth })).json();
    expect(one.trim && one.trim.path, JSON.stringify(one)).toMatch(/\.trim\.mp4$/);
    expect(fs.existsSync(one.trim.path)).toBe(true);
    expect(fs.readFileSync(file).equals(original), 'the original is untouched').toBe(true);

    // Share: the trimmed copy's public link, through the file viewer's Make
    // public (POST /api/page-links kind=file). The e2e recordings folder sits
    // inside the test server's AMUX_HOME, which the server never publishes
    // (public_links::file_refused), so the link call is answered here; the
    // server side of a file link has its own tests.
    const asked: any[] = [];
    await page.route('**/api/page-links', async (route) => {
      const req = route.request();
      if (req.method() === 'GET') { await route.fulfill({ json: { links: [], public_url: null } }); return; }
      const body = req.postDataJSON();
      asked.push(body);
      await route.fulfill({ status: 201, json: { id: 'e2e-share', kind: 'file', file: body.path, pending: false, public: true,
        path: '/pub/e2e-share/', short_path: '/f/e2e-share' } });
    });
    await page.locator('#rec-share').click();
    await expect(page.locator('#modal-backdrop')).toHaveClass(/open/, { timeout: 20_000 });
    await expect(page.locator('#modal-msg')).toContainText('is now public');
    await expect(page.locator('#modal-msg')).toContainText('/f/e2e-share');
    expect(asked.length).toBe(1);
    expect(asked[0].kind).toBe('file');
    expect(asked[0].path, 'the trimmed copy is what is shared').toBe(one.trim.path);
    await page.locator('#modal-btns .btn').last().click();
    await page.unroute('**/api/page-links');

    // Restore: the copy goes, the original plays again.
    await page.locator('#rec-trim-restore').click();
    await expect(page.locator('#rec-trim-go')).toBeVisible({ timeout: 15_000 });
    await expect(page.locator('#rec-detail-body video#rec-audio')).not.toHaveAttribute('src', /\.trim\./);
    expect(fs.existsSync(one.trim.path)).toBe(false);
  } finally {
    await cleanup('restore the trimmed recording', () => page.request.post(`/api/recordings/${id}/trim`, { headers: auth, data: { restore: true } }), info);
  }
});

test('at 375px trim and share are one row under the video', async ({ page }, info) => {
  await page.setViewportSize({ width: 375, height: 760 });
  await seed(page, info.project.name + '-375');
  const bar = page.locator('#rec-detail-body .rec-trim');
  await expect(bar).toBeVisible();
  // Measure in one frame once the video knows its size: the player grows when
  // its metadata loads and moves everything under it.
  await page.waitForFunction(() => ((document.getElementById('rec-audio') as HTMLVideoElement | null)?.readyState || 0) >= 1);
  const m = await page.evaluate(() => {
    const r = (el: Element | null) => { const b = el!.getBoundingClientRect(); return { y: b.top, h: b.height }; };
    return { bar: r(document.querySelector('#rec-detail-body .rec-trim')),
      go: r(document.getElementById('rec-trim-go')), share: r(document.getElementById('rec-share')) };
  });
  expect(m.bar.h).toBeLessThanOrEqual(56);
  for (const [sel, b] of [['#rec-trim-go', m.go], ['#rec-share', m.share]] as const) {
    expect(b.h, sel).toBeGreaterThanOrEqual(44);
    expect(Math.abs(b.y + b.h / 2 - (m.bar.y + m.bar.h / 2)), sel + ' sits in the one row').toBeLessThan(4);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);
});
