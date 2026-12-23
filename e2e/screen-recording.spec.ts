// Screen recording in the Record tab (owner, 2026-12-10): the browser engine
// records a screen with its sound and the microphone, uploads it, and the
// video lands in the configured folder and in the list.
//
// The screen is a canvas stream and the sounds are WebAudio tones, installed
// before the app loads. A real getDisplayMedia in headless Chromium either
// hangs (as recorder.spec.ts measured for getUserMedia) or, with
// --auto-select-desktop-capture-source, records the real screen of the Mac
// the suite runs on, which can hold a live call. Everything after
// getDisplayMedia is the shipped code: the Web Audio mix, MediaRecorder, the
// upload, the server's filing, the list and the player.
import { test, expect, Page } from './fixtures';
import { useRecordingsDir } from './recordings-dir';
import * as fs from 'fs';
import * as path from 'path';
import { execFileSync, spawnSync } from 'child_process';

declare function switchView(view: string): void;

// --mute-audio as in playwright.config.ts: this option replaces the config's args.
test.use({ launchOptions: { args: ['--autoplay-policy=no-user-gesture-required', ...(process.env.AMUX_E2E_AUDIO === '1' ? [] : ['--mute-audio'])] } });
test.skip(({ browserName }) => browserName !== 'chromium', 'MediaRecorder is only dependable in the Chromium build');

test.beforeEach(async ({ context }) => {
  await context.addInitScript(() => {
    const tone = async (hz: number) => {
      const ctx = new AudioContext();
      await ctx.resume().catch(() => {});
      const o = ctx.createOscillator();
      o.frequency.value = hz;
      const out = ctx.createMediaStreamDestination();
      o.connect(out);
      o.start();
      return out.stream;
    };
    (window as any).__screenAsked = null;
    navigator.mediaDevices.getUserMedia = async () => tone(440);
    navigator.mediaDevices.getDisplayMedia = async (opts?: any) => {
      (window as any).__screenAsked = opts || {};
      const c = document.createElement('canvas');
      c.width = 640; c.height = 360;
      const g = c.getContext('2d')!;
      let n = 0;
      setInterval(() => {
        g.fillStyle = `hsl(${(n * 7) % 360} 70% 50%)`;
        g.fillRect(0, 0, 640, 360);
        g.fillStyle = '#000';
        g.font = '32px sans-serif';
        g.fillText('screen ' + n++, 20, 60);
      }, 33);
      const v = (c as any).captureStream(30) as MediaStream;
      const a = await tone(880);
      return new MediaStream([...v.getVideoTracks(), ...a.getAudioTracks()]);
    };
  });
});

async function useTempFolder(page: Page): Promise<{ dir: string; token: string }> {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  return useRecordingsDir(page);
}

async function openRecord(page: Page) {
  await page.waitForFunction(() => typeof (window as any)._scrToggle === 'function');
  await page.evaluate(() => switchView('record'));
  await expect(page.locator('#record-view')).toBeVisible();
}

function ffprobe(file: string): any | null {
  try {
    return JSON.parse(execFileSync('ffprobe', ['-v', 'error', '-show_streams', '-show_format', '-of', 'json', file], { encoding: 'utf8' }));
  } catch {
    return null;
  }
}

function meanVolumeDb(file: string): number | null {
  // ffmpeg reports volumedetect on stderr, whatever its exit status.
  const out = spawnSync('ffmpeg', ['-hide_banner', '-nostats', '-i', file, '-map', '0:a', '-af', 'volumedetect', '-f', 'null', '-'], { encoding: 'utf8' });
  const m = /mean_volume: (-?[\d.]+) dB/.exec(String(out.stderr || ''));
  return m ? Number(m[1]) : null;
}

test('the browser records the screen with its sound and the mic, and the video lands in the folder and the list', async ({ page }) => {
  const { dir, token } = await useTempFolder(page);
  await openRecord(page);
  const recordings = async () => (await (await page.request.get('/api/recordings', { headers: { Authorization: `Bearer ${token}` } })).json()).recordings as any[];
  const before = new Set((await recordings()).map(r => r.id));
  const btn = page.locator('#rec-screen-btn');
  await expect(btn).toHaveText('Record screen');
  await expect(page.locator('#rec-screen')).toHaveAttribute('data-engine', 'browser');
  await expect(page.locator('.rec-screen-consent')).toHaveText("Recording a call may require everyone's consent where they are.");
  await expect(page.locator('#rec-screen-help')).toContainText('a browser on a Mac cannot hear other apps');

  await btn.click();
  await expect(btn).toHaveAttribute('aria-pressed', 'true');
  await expect(page.locator('#rec-screen-help')).toContainText('with its sound and your microphone');
  // The page asked for sound and kept amux's own tab out of the choices.
  const asked = await page.evaluate(() => (window as any).__screenAsked);
  expect(asked.audio).toBeTruthy();
  expect(asked.selfBrowserSurface).toBe('exclude');
  // One Stop, and nothing else to press.
  await expect(btn).toBeHidden();
  await expect(page.locator('#recorder-btn')).toBeHidden();
  await page.waitForTimeout(4000);
  await expect(page.locator('#recorder-elapsed')).not.toHaveText('0:00');
  await page.locator('#rec-stop').click();
  await expect(page.locator('#rec-screen-help')).toContainText('Saved ', { timeout: 30_000 });
  await expect(btn).toHaveAttribute('aria-pressed', 'false');

  const rows = await recordings();
  const v = rows.find(r => r.media === 'video' && !before.has(r.id));
  expect(v, JSON.stringify(rows)).toBeTruthy();
  expect(v.source).toBe('browser');
  expect(v.dur_ms).toBeGreaterThan(3000);
  expect(fs.existsSync(path.join(dir, v.file)), v.file).toBe(true);
  expect(fs.statSync(path.join(dir, v.file)).size).toBeGreaterThan(10_000);

  // In the list, under Screen, and it opens as a playable video.
  // A phone shows the saved recording opened; go back to the list first.
  await page.evaluate(() => (window as any)._recBack());
  await page.locator('#record-view .rec-seg[data-f="screen"]').click();
  const item = page.locator(`#recorder-list .recorder-item[data-rec-id="${v.id}"]`);
  await expect(item).toContainText('Screen recording');
  await item.click();
  await page.locator('#rec-detail .rec-tab[data-t="audio"]').click();
  await expect(page.locator('#rec-detail .rec-tab[data-t="audio"]')).toHaveText('Video');
  const video = page.locator('#rec-detail-body video#rec-audio');
  await expect(video).toHaveCount(1);
  await expect.poll(() => video.evaluate((el: HTMLVideoElement) => el.readyState), { timeout: 15_000 }).toBeGreaterThanOrEqual(1);
  expect(await video.evaluate((el: HTMLVideoElement) => el.videoWidth)).toBe(640);

  const probe = ffprobe(path.join(dir, v.file));
  test.skip(!probe, 'ffprobe is not installed here, so the file is checked by size and playback only');
  const streams = probe.streams as any[];
  const vs = streams.find(s => s.codec_type === 'video');
  const as = streams.find(s => s.codec_type === 'audio');
  expect(vs && vs.width, JSON.stringify(streams)).toBe(640);
  expect(as, JSON.stringify(streams)).toBeTruthy();
  expect(Number(probe.format.duration)).toBeGreaterThan(3);
  const mean = meanVolumeDb(path.join(dir, v.file));
  expect(mean, 'the mixed tones are audible').not.toBeNull();
  expect(mean!).toBeGreaterThan(-40);
  console.log(`[screen-recording] ${v.file} ${probe.format.duration}s video=${vs.codec_name} ${vs.width}x${vs.height} audio=${as.codec_name} mean=${mean}dB`);
});

test('a refused screen share records nothing and says why', async ({ page }) => {
  await useTempFolder(page);
  await page.evaluate(() => {
    navigator.mediaDevices.getDisplayMedia = async () => { throw new DOMException('denied', 'NotAllowedError'); };
  });
  await openRecord(page);
  await page.locator('#rec-screen-btn').click();
  await expect(page.locator('#rec-screen-help')).toContainText('Screen sharing was not allowed');
  await expect(page.locator('#rec-screen-btn')).toHaveAttribute('aria-pressed', 'false');
});

test('at 375px the screen controls are one row', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 667 });
  await useTempFolder(page);
  await openRecord(page);
  await expect(page.locator('#recorder-btn')).toHaveText('Record mic');
  const row = page.locator('#rec-screen .rec-screen-row');
  const box = (await row.boundingBox())!;
  expect(box.height).toBeLessThanOrEqual(56);
  for (const sel of ['#rec-screen-btn', '#rec-screen-state']) {
    const b = await page.locator(sel).boundingBox();
    if (!b || !b.height) continue;
    const mid = b.y + b.height / 2;
    expect(mid, sel).toBeGreaterThanOrEqual(box.y);
    expect(mid, sel).toBeLessThanOrEqual(box.y + box.height);
  }
  const btn = (await page.locator('#rec-screen-btn').boundingBox())!;
  expect(btn.height).toBeGreaterThanOrEqual(44);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
  await page.screenshot({ path: test.info().outputPath('record-375.png') });
});

// The Mac app and the iOS app drive their own recorders; the page only talks to
// them. These fake each bridge exactly as amux-screenrec.swift and
// ScreenRecorderBridge.swift answer, and check what the page sends and shows.
test('in the Mac app the tab offers screen, window and region, and sends the chosen window', async ({ page }) => {
  await page.addInitScript(() => {
    const sent: any[] = [];
    (window as any).__sent = sent;
    let st: any = { available: true, state: 'idle', mic_available: true, permission: true, pending_upload: 0 };
    const push = () => setTimeout(() => (window as any)._nativeScreenRecStatus && (window as any)._nativeScreenRecStatus(st), 0);
    (window as any).webkit = { messageHandlers: { amuxRecorder: { postMessage: (m: any) => {
      sent.push(m);
      if (m.op === 'screen_sources') setTimeout(() => (window as any)._nativeScreenSources({ permission: true, displays: [{ id: 1, name: 'Main display' }],
        windows: [{ id: 42, app: 'zoom.us', title: 'Zoom Meeting' }, { id: 43, app: 'Safari', title: 'Docs' }] }), 0);
      if (m.op === 'screen_start') { st = { ...st, state: 'recording', started_at: Date.now(), source: 'mac-window' }; push(); }
      if (m.op === 'screen_stop') { st = { ...st, state: 'idle', last_saved: { id: 'sx1', file: 'x.mp4', path: '/x.mp4' } }; push(); }
      if (m.op === 'screen_status') push();
    } } } };
  });
  await useTempFolder(page);
  await openRecord(page);
  await expect(page.locator('#rec-screen')).toHaveAttribute('data-engine', 'mac');
  await expect(page.locator('#rec-screen-help')).toContainText('amux leaves its own windows out');
  await page.locator('#rec-screen-mode').selectOption('window');
  await expect(page.locator('#rec-screen-window option')).toHaveCount(2);
  await page.locator('#rec-screen-window').selectOption('42');
  await page.locator('#rec-screen-btn').click();
  const start = await page.evaluate(() => (window as any).__sent.find((m: any) => m.op === 'screen_start'));
  expect(start).toMatchObject({ mode: 'window', window: 42, mic: true, system: true, include_amux: false });
  await expect(page.locator('#rec-stop')).toBeVisible();
  await expect(page.locator('#rec-screen-mode')).toBeDisabled();
  await page.locator('#rec-stop').click();
  await expect(page.locator('#rec-screen-btn')).toHaveText('Record screen');
});

test('in the iOS app the button opens the system recording sheet and shows queued uploads', async ({ page }) => {
  await page.addInitScript(() => {
    const sent: any[] = [];
    (window as any).__sent = sent;
    (window as any).webkit = { messageHandlers: { amuxScreenRecorder: { postMessage: (m: any) => {
      sent.push(m);
      setTimeout(() => (window as any)._iosScreenRecorderStatus({ available: true, state: 'idle', pending_uploads: 2, last_error: null }), 0);
    } } } };
  });
  await useTempFolder(page);
  await openRecord(page);
  await expect(page.locator('#rec-screen')).toHaveAttribute('data-engine', 'ios');
  await expect(page.locator('#rec-screen-mode')).toBeHidden();
  await expect(page.locator('#rec-screen-state')).toHaveText('2 waiting to upload');
  await page.locator('#rec-screen-btn').click();
  expect(await page.evaluate(() => (window as any).__sent.map((m: any) => m.op))).toContain('pick');
  await expect(page.locator('#rec-screen-help')).toContainText('iOS shows its red indicator');
});

// Owner, 2026-12-11 (screenshot from the iPhone app): a copy of the amux iOS
// app built before its screen recorder has no amuxScreenRecorder bridge, and
// the page told him, inside the amux app, to "use the amux app". It now says
// the app is out of date, and beacons screen_recorder_app_too_old once.
test('an amux iOS app too old to record the screen is told to update, not to use the amux app', async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'userAgent', { get: () => 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_7 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148 AmuxApp' });
    // beforeEach gives every page a fake screen share; this copy of the app's
    // web view has none, on the prototype or the instance.
    Object.defineProperty(MediaDevices.prototype, 'getDisplayMedia', { configurable: true, value: undefined });
    Object.defineProperty(navigator.mediaDevices, 'getDisplayMedia', { configurable: true, writable: true, value: undefined });
    (window as any).webkit = { messageHandlers: {} };
    (window as any).__beacons = [];
    const f = window.fetch.bind(window);
    window.fetch = (u: any, o: any) => {
      if (String(u).includes('/api/client-debug') && o && o.body) { try { (window as any).__beacons.push(JSON.parse(o.body)); } catch {} }
      return f(u, o);
    };
  });
  await useTempFolder(page);
  await openRecord(page);
  await expect(page.locator('#rec-screen')).toHaveAttribute('data-engine', 'none');
  await expect(page.locator('#rec-screen-help')).toContainText('from before screen recording');
  await expect(page.locator('#rec-screen-help')).not.toContainText('use the amux app');
  const told = () => page.evaluate(() => (window as any).__beacons.filter((b: any) => b.verdict === 'screen_recorder_app_too_old').length);
  await expect.poll(told).toBe(1);
  await page.locator('#rec-screen-btn').click({ force: true });
  await expect.poll(told).toBe(1);   // once per page, however often it renders
});
