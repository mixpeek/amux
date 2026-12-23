// A meeting with its picture in the Record tab (MSG-160399): the player above
// the transcript, the line being said, seeking, captions and lanes; and the
// controls that add the screen to a recording the Mac app is making.
//
// The film is made here by ffmpeg (a test card and a tone) and written into
// the recordings folder the way the server files one. The Mac app is a fake
// bridge that answers as desktop/amux-recorder.swift does; the real one is
// desktop/test/recorder-video-e2e.py. No screen is recorded.
import { test, expect, Page } from './fixtures';
import { useRecordingsDir } from './recordings-dir';
import { spawnSync } from 'child_process';
import * as fs from 'fs';
import * as path from 'path';

declare function switchView(view: string): void;
test.use({ launchOptions: { args: ['--autoplay-policy=no-user-gesture-required', '--mute-audio'] } });
// WebKit refuses to launch with the autoplay flag, as in recorder-waveform.spec.ts.
test.skip(({ browserName }) => browserName !== 'chromium', 'the autoplay flag is Chromium only');

const phone = (page: Page) => (page.viewportSize()?.width || 1000) <= 600;
const SECS = 40;

/** A filed meeting whose picture starts at 0:05 and is off from 0:20 to 0:25. */
function seed(dir: string, id: string, webm: boolean): boolean {
  const base = `2026-12-21_10-00-00_${id}`, file = `${base}.${webm ? 'webm' : 'mp4'}`;
  const made = spawnSync('ffmpeg', ['-v', 'error', '-y', '-f', 'lavfi', '-i', `testsrc=size=640x360:rate=15:duration=${SECS}`, '-f', 'lavfi', '-i', `sine=frequency=300:duration=${SECS}`,
    ...(webm ? ['-c:v', 'libvpx', '-deadline', 'realtime', '-cpu-used', '8', '-g', '30', '-c:a', 'libopus'] : ['-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-g', '30', '-c:a', 'aac', '-movflags', '+faststart']),
    path.join(dir, file)]);
  if (made.status !== 0) return false;
  const segments = Array.from({ length: 13 }, (_, i) => ({ from_ms: i * 3000, to_ms: i * 3000 + 2500, text: `${i % 2 ? 'Them' : 'You'}: Line number ${i} about the plan for the week, said slowly enough to follow.` }));
  fs.writeFileSync(path.join(dir, `${base}.transcript.json`), JSON.stringify({ id, engine: 'test', segments }));
  fs.writeFileSync(path.join(dir, `${base}.json`), JSON.stringify({
    kind: 'amux-recording', schema: 1, id, started_at: Date.now() - 3600_000, dur_ms: SECS * 1000, tz_offset_min: 0, recorded_at_local: '2026-12-21T10:00:00',
    file, path: path.join(dir, file), bytes: fs.statSync(path.join(dir, file)).size, mime: webm ? 'video/webm' : 'video/mp4', media: 'video',
    session: { chunk_kind: 'segment', tracks: ['mic', 'system', 'video'], track_files: {}, gap_ms: 7000,
      gaps: [{ track: 'mic', at_ms: 1000, dur_ms: 2000, why: 'paused' }, { track: 'video', at_ms: 20_000, dur_ms: 5000, why: 'off' }],
      video: { chunks: 4, bytes: 1000, lost_chunks: 0, start_ms: 5000 } },
    transcript: { status: 'done', engine: 'test', segments_file: `${base}.transcript.json`, words: 100, excerpt: 'Line number 0' },
    meeting: { title: 'Weekly plan' } }));
  return true;
}

async function open(page: Page, webm: boolean) {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); });
  await page.goto('/');
  const { dir } = await useRecordingsDir(page);
  const id = 'rvid' + Date.now().toString(36) + Math.random().toString(36).slice(2, 5);
  test.skip(!seed(dir, id, webm), 'ffmpeg cannot make the test film here');
  await page.waitForFunction(() => typeof (window as any)._recorderInit === 'function');
  await page.evaluate(() => switchView('record'));
  await page.locator(`.recorder-item[data-rec-id="${id}"]`).click();
  return id;
}

test('a filmed meeting plays above its transcript, and the two follow each other', async ({ page, browserName }) => {
  const id = await open(page, browserName === 'chromium');
  const v = page.locator('#rec-player video');
  await expect(v).toBeVisible();
  await expect.poll(() => v.evaluate((e: HTMLVideoElement) => e.readyState), { timeout: 20_000 }).toBeGreaterThanOrEqual(1);
  const row = page.locator(`.recorder-item[data-rec-id="${id}"]`);
  await expect(row).toContainText('Weekly plan');
  const lines = page.locator('#rec-lines .rec-line'), now = page.locator('#rec-lines .rec-line.now');
  await expect(lines).toHaveCount(13);

  // A line plays from its moment, in place.
  await lines.nth(9).locator('.rec-line-at').click();
  await expect.poll(() => v.evaluate((e: HTMLVideoElement) => e.currentTime)).toBeGreaterThanOrEqual(26.9);
  await expect(now).toHaveCount(1);
  await expect(now).toContainText('Line number 9');
  await expect(page.locator('#rec-detail .rec-tab.active')).toHaveText('Transcript');
  await v.evaluate((e: HTMLVideoElement) => e.pause());

  // The film moves the mark, and the marked line is brought into view.
  const to = (s: number) => v.evaluate((e: HTMLVideoElement, t) => { e.currentTime = t; }, s);
  await to(37);
  await expect(now).toContainText('Line number 12');
  await expect(now).toHaveAttribute('aria-current', 'true');
  await expect(now).toBeInViewport();

  // Scrolling away stops the following; the button brings it back.
  await page.locator('#rec-lines').dispatchEvent('wheel');
  const follow = page.getByRole('button', { name: 'Follow along' });
  await expect(follow).toBeVisible();
  await follow.click();
  await expect(follow).toBeHidden();

  // No picture yet, and none for a while: said, with why.
  const note = page.locator('.rec-no-picture');
  await to(2);
  await expect(note).toHaveText('The screen was not added yet. The sound goes on.');
  await to(10);
  await expect(note).toBeHidden();
  await to(22);
  await expect(note).toHaveText('The screen was taken off. The sound goes on.');
  await page.screenshot({ path: test.info().outputPath('player.png') });

  // Captions are the transcript.
  const cues = await v.evaluate((e: HTMLVideoElement) => { const t = e.textTracks[0]; return [e.textTracks.length, t.kind, t.cues!.length, (t.cues![3] as VTTCue).text, t.cues![3].startTime]; });
  expect(cues).toEqual([1, 'captions', 13, 'Them: Line number 3 about the plan for the week, said slowly enough to follow.', 9]);

  // Two lanes; pressing one at three quarters goes there.
  await expect(page.locator('.rec-lane-who')).toHaveText(['You', 'Them']);
  const bar = page.locator('.rec-lane-bar').first(), box = (await bar.boundingBox())!;
  await bar.click({ position: { x: box.width * 0.75, y: box.height / 2 } });
  await expect.poll(() => v.evaluate((e: HTMLVideoElement) => e.currentTime)).toBeGreaterThan(29);

  // A refreshed transcript leaves the film alone.
  await v.evaluate((e: HTMLVideoElement) => { (e as any).__same = 1; });
  await page.evaluate(() => (window as any)._recRenderDetail());
  expect(await v.evaluate((e: HTMLVideoElement) => (e as any).__same)).toBe(1);

  // The sound's gaps are counted apart from the picture's.
  await page.locator('#rec-detail .rec-tab[data-t="details"]').click();
  await expect(page.locator('#rec-player')).toHaveCount(0);
  await expect(page.locator('.rec-details tr', { hasText: 'Gaps' })).toContainText('1 (0:02)');
  await expect(page.locator('.rec-details tr', { hasText: 'Without a picture' })).toContainText('2 (0:10)');
  if (phone(page)) expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
});

async function macApp(page: Page, video = true) {
  await page.addInitScript((video) => {
    const w = window as any, sent: any[] = (w.__sent = []);
    let st: any = { state: 'idle', system_audio_available: true, meeting: 'ask', pill: true, film: true, auto_stop: true, muted: [{ id: 'us.zoom.xos', name: 'Zoom' }], ...(video ? { video_available: true } : {}) };
    const push = () => setTimeout(() => w._nativeRecorderStatus?.(st), 0);
    w.__st = (p: any) => { st = { ...st, ...p }; push(); };
    w.webkit = { messageHandlers: { amuxRecorder: { postMessage: (m: any) => {
      sent.push(m);
      if (m.op === 'screen_status') { setTimeout(() => w._nativeScreenRecStatus?.({ available: true, state: 'idle', permission: true, pending_upload: 0 }), 0); return push(); }
      if (m.op === 'screen_sources') return void setTimeout(() => w._nativeScreenSources({ permission: true, displays: [], windows: [{ id: 42, app: 'zoom.us', title: 'Zoom Meeting' }, { id: 43, app: 'Safari', title: 'Docs' }] }), 0);
      if (m.op === 'start') st = { ...st, state: 'recording', id: 'n1', elapsed_ms: 4000, tracks: ['mic'], video: m.video ? { state: 'live', target: 'display 1' } : { state: 'off' } };
      if (m.op === 'stop') st = { ...st, state: 'idle', video: { state: 'off' } };
      if (m.op === 'video_add' || m.op === 'video_switch') st = { ...st, video: { state: 'live', target: m.mode === 'window' ? 'zoom.us: Zoom Meeting' : 'display 1' } };
      if (m.op === 'video_drop') st = { ...st, video: { state: 'off' } };
      if (m.op === 'settings') { if ('pill' in m) st.pill = m.pill; if ('film' in m) st.film = m.film; if ('auto_stop' in m) st.auto_stop = m.auto_stop; if (m.unmute) st.muted = []; }
      push();
    } } } };
    localStorage.setItem('amux_walkthrough_done', '1');
  }, video);
  await page.goto('/');
  await useRecordingsDir(page);
  await page.waitForFunction(() => typeof (window as any)._recorderInit === 'function');
  await page.evaluate(() => switchView('record'));
}
const sent = (page: Page, op: string) => page.evaluate(op => (window as any).__sent.filter((m: any) => m.op === op), op);

test('in the Mac app the screen joins the recording that is running, moves and leaves', async ({ page }) => {
  await macApp(page);
  const btn = page.locator('#rec-screen-btn'), status = page.locator('#recorder-status');
  await page.locator('#recorder-btn').click();
  // Record mic: both sides of a call, no picture (MSG-164011).
  const first = (await sent(page, 'start'))[0];
  expect(first.sources).toEqual(['mic', 'system']);
  expect(first.video).toBeUndefined();
  await expect(btn).toHaveText('Add screen');
  await btn.click();
  expect((await sent(page, 'video_add'))[0]).toMatchObject({ mode: 'display', include_amux: false });
  expect(await sent(page, 'screen_start')).toEqual([]);
  await expect(btn).toHaveText('Stop filming');
  await expect(btn).toHaveClass(/danger/);
  await expect(page.locator('#rec-screen-state')).toHaveText('● Filming');
  await expect(status).toContainText('Filming display 1.');
  await page.screenshot({ path: test.info().outputPath('filming.png') });
  // Another window: the same film goes on there.
  await page.locator('#rec-screen-mode').selectOption('window');
  await expect(page.locator('#rec-screen-window option')).toHaveCount(2);
  await page.locator('#rec-screen-window').selectOption('43');
  expect((await sent(page, 'video_switch')).pop()).toMatchObject({ mode: 'window', window: 43 });
  for (const [v, words] of [[{ state: 'hidden' }, 'Window minimized'], [{ state: 'lost', error: 'The recorded window closed.' }, 'No picture']] as const) {
    await page.evaluate(v => (window as any).__st({ video: v }), v);
    await expect(page.locator('#rec-screen-state')).toHaveText(words);
  }
  await expect(status).toContainText('The recorded window closed.');
  await expect(btn).toHaveText('Add screen');
  await page.evaluate(() => (window as any).__st({ video: { state: 'live' } }));
  await btn.click();
  expect(await sent(page, 'video_drop')).toHaveLength(1);
  await expect(btn).toHaveText('Add screen');
  if (phone(page)) {
    const row = (await page.locator('.rec-screen-row').boundingBox())!;
    expect(row.height).toBeLessThanOrEqual(56);
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
  }
  await page.locator('#rec-stop').click();
  await expect(btn).toHaveText('Record screen');
});

test('Record screen is one press: picture, microphone and the Mac\'s sound', async ({ page }) => {
  await macApp(page);
  const screen = page.locator('#rec-screen-btn'), mic = page.locator('#recorder-btn'), stop = page.locator('#rec-stop');
  await expect(screen).toHaveText('Record screen');
  await expect(mic).toHaveText('Record mic');
  await expect(stop).toBeHidden();
  await page.screenshot({ path: test.info().outputPath('idle.png') });
  await screen.click();
  expect(await sent(page, 'start')).toMatchObject([{ sources: ['mic', 'system'], video: { mode: 'display', camera: false } }]);
  expect(await sent(page, 'screen_start')).toEqual([]);
  await expect(mic).toBeHidden();
  await expect(stop).toBeVisible();
  await expect(screen).toHaveText('Stop filming');
  await page.screenshot({ path: test.info().outputPath('recording.png') });
  await stop.click();
  expect(await sent(page, 'stop')).toHaveLength(1);
  await expect(mic).toBeVisible();
  // A window has to be chosen first, and nothing starts until it is.
  await page.evaluate(() => { (window as any).eval("_scr.mode = 'window'; _scr.sources = {windows: []}; _scrRender()"); });
  await screen.click();
  await expect(page.locator('#rec-screen-help')).toContainText('Choose a window first.');
  expect(await sent(page, 'start')).toHaveLength(1);
});

test('the call settings say what the app has, and turning the Mac\'s sound off sticks', async ({ page }) => {
  await macApp(page);
  await page.locator('.recorder-settings summary').click();
  await expect(page.locator('#recorder-auto-stop')).toBeChecked();
  await expect(page.locator('#recorder-film')).toBeChecked();
  await page.locator('#recorder-film').uncheck();
  expect((await sent(page, 'settings')).pop()).toMatchObject({ film: false });
  await page.locator('#recorder-pill').uncheck();
  expect((await sent(page, 'settings')).pop()).toEqual({ op: 'settings', pill: false });
  await page.locator('#recorder-muted button').click();
  expect((await sent(page, 'settings')).pop()).toEqual({ op: 'settings', unmute: 'us.zoom.xos' });
  await expect(page.locator('#recorder-muted button')).toHaveCount(0);
  await page.locator('#recorder-system').uncheck();
  await page.locator('#recorder-btn').click();
  expect((await sent(page, 'start'))[0].sources).toEqual(['mic']);
});

test('an older Mac app records as before', async ({ page }) => {
  await macApp(page, false);
  await page.locator('#recorder-btn').click();
  expect((await sent(page, 'start'))[0].video).toBeUndefined();
  // It cannot add a picture to running sound, so it does not offer to.
  await expect(page.locator('#rec-screen-btn')).toBeHidden();
  await page.locator('#rec-stop').click();
  await page.locator('#rec-screen-btn').click();
  expect((await sent(page, 'screen_start'))[0]).toMatchObject({ mode: 'display', mic: true, system: true });
});
