// The words of a meeting as they are said (owner, 2026-12-21, MSG-160399): the
// transcript panel, live and finished, "What did I miss?", and notes that know
// which lines are yours. The Mac app is stood in for by the two calls it makes
// (window._nativeRecorderStatus and window._nativeRecorderLive); the last test
// goes through the real server and its event stream. Speech, the recognizer and
// their timing are measured by desktop/test/livescribe-latency.py.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';
import { useRecordingsDir } from './recordings-dir';
import * as fs from 'fs';
import * as path from 'path';

declare function switchView(view: string): void;
const ID = 'live-words-1';
const phone = (page: Page) => (page.viewportSize()?.width || 1000) <= 600;
const lines = (page: Page) => page.locator('#recorder-live-text .rec-line');
type Seg = Record<string, unknown>;
let rev = 0;
const seg = (id: string, from: number, text: string, extra: Seg = {}): Seg =>
  ({ id, rev: ++rev, track: id.split('-')[0], from_ms: from, to_ms: from + 2000, text, final: true, ...extra });

// What GET .../live answers; a test changes it to say what a poll would see.
async function open(page: Page, state: { live: any }, id = ID) {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    (window as any).webkit = { messageHandlers: { amuxRecorder: { postMessage() {} } } };
  });
  await page.route(`**/api/recordings/sessions/${id}/live`, (r) => r.fulfill({ json: state.live }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._recorderInit === 'function');
  await page.evaluate(() => switchView('record'));
  await status(page, id, 'recording');
  await page.evaluate((i) => (window as any)._recSelect(i), id);
  await expect(page.locator('#recorder-live')).toBeVisible();
}
const status = (page: Page, id: string, state: string) =>
  page.evaluate(([i, s]) => (window as any)._nativeRecorderStatus({ id: i, state: s, tracks: ['mic', 'system'], elapsed_ms: 60_000, levels: {} }), [id, state]);
const app = (page: Page, segments: Seg[], id = ID) =>
  page.evaluate(([i, s]) => (window as any)._nativeRecorderLive({ id: i, segments: s, ended: {} }), [id, segments] as const);
const event = (page: Page, segments: Seg[], id = ID) =>
  page.evaluate(([i, s]) => (window as any)._recLiveOnEvent({ type: 'recording_live', id: i, segments: s }), [id, segments] as const);
const empty = () => ({ live: { ok: true, segments: [], errors: [], tracks: ['mic', 'system'], streaming: true, asks: [] } });

test('words fill one bubble in place, you on the right and them on the left', async ({ page }) => {
  await open(page, empty());
  await expect(page.locator('.rec-none')).toHaveText('Nothing said yet.');
  await app(page, [seg('system-0-1', 1000, 'the launch', { final: false })]);
  await expect(lines(page)).toHaveCount(1);
  await expect(page.locator('.rec-none')).toHaveCount(0);
  await lines(page).evaluate((e) => ((e as any).__same = true));
  await app(page, [seg('system-0-1', 1000, 'the launch moves to March', { final: false })]);
  await expect(lines(page).locator('.rec-line-body')).toHaveText('the launch moves to March');
  await expect(lines(page)).toHaveClass(/them partial/);
  await app(page, [seg('system-0-1', 1000, 'The launch moves to March.')]);
  // A late copy of the unsettled words, from the slower path.
  await event(page, [{ ...seg('system-0-1', 1000, 'the launch', { final: false }), rev: 1 }]);
  await app(page, [seg('mic-0-1', 5000, 'That works for me.')]);
  await expect(lines(page)).toHaveCount(2);
  expect(await lines(page).first().evaluate((e) => (e as any).__same), 'the same bubble, its text replaced').toBe(true);
  await expect(lines(page).first()).not.toHaveClass(/partial/);
  await expect(lines(page).first().locator('.rec-line-body')).toHaveText('The launch moves to March.');
  const [them, you] = [await lines(page).nth(0).boundingBox(), await lines(page).nth(1).boundingBox()];
  expect(you!.x + you!.width, 'you are on the right').toBeGreaterThan(them!.x + them!.width + 20);
  expect(you!.x).toBeGreaterThan(them!.x + 20);
  // A line that settles late still lands where it was said, and one that comes to nothing goes.
  await event(page, [seg('system-0-2', 3000, 'Is that fine?')]);
  await expect(lines(page).nth(1)).toContainText('Is that fine?');
  await event(page, [seg('system-0-2', 3000, '')]);
  await expect(lines(page)).toHaveCount(2);
});

test('the end stays in view until you scroll up, and one press returns to it', async ({ page }) => {
  await open(page, empty());
  const many = (a: number, b: number) => Array.from({ length: b - a }, (_, i) => seg(`system-0-${a + i}`, (a + i) * 4000, `Line number ${a + i} of a long meeting.`));
  await app(page, many(1, 40));
  const box = page.locator('#recorder-live-text');
  const gap = () => box.evaluate((e) => e.scrollHeight - e.scrollTop - e.clientHeight);
  expect(await gap()).toBeLessThanOrEqual(1);
  await expect(page.locator('.rec-jump')).toBeHidden();
  await box.evaluate((e) => { e.scrollTop = e.scrollHeight - e.clientHeight - 40; });
  await app(page, many(40, 42));
  await expect.poll(gap, 'forty pixels up still counts as the end').toBeLessThanOrEqual(1);
  await box.evaluate((e) => { e.scrollTop = 100; });
  await page.waitForTimeout(50);
  await app(page, many(42, 50));
  expect(await box.evaluate((e) => e.scrollTop), 'reading back is not interrupted').toBe(100);
  await page.locator('.rec-jump').click();
  await expect.poll(gap).toBeLessThanOrEqual(1);
  await expect(page.locator('.rec-jump')).toBeHidden();
});

test('a repeat of the call in your microphone is held back, hidden, and can be shown', async ({ page }) => {
  await open(page, empty());
  await app(page, [seg('system-0-1', 1000, 'please send me the measurements', { final: false })]);
  await app(page, [seg('mic-0-1', 1200, 'please send me the', { final: false })]);
  await expect(lines(page), 'nobody has said yet whether it is a repeat').toHaveCount(1);
  await event(page, [seg('system-0-1', 1000, 'Please send me the measurements today.', { echo: false }), seg('mic-0-1', 1200, 'Please send me the measurements today.', { echo: true })]);
  await expect(page.locator('#recorder-live-text .rec-line:visible')).toHaveCount(1);
  const show = page.locator('.rec-echo-btn');
  await expect(show).toHaveText('Show 1 repeat');
  await show.click();
  await expect(page.locator('#recorder-live-text .rec-line:visible')).toHaveCount(2);
  await expect(show).toHaveAttribute('aria-pressed', 'true');
  await expect(lines(page).nth(1)).toContainText('a repeat of the call');
  await show.click();
  await expect(page.locator('#recorder-live-text .rec-line:visible')).toHaveCount(1);
});

test('find and copy, one row of controls, and nothing wider than the screen', async ({ page }) => {
  await open(page, empty());
  await page.evaluate(() => { (window as any).__copied = ''; navigator.clipboard.writeText = async (t: string) => { (window as any).__copied = t; }; });
  await app(page, [seg('system-0-1', 1000, 'The pelican launch moves to the end of March because the review took a good deal longer than we planned.'), seg('mic-0-1', 65_000, 'That works for me.'),
    seg('mic-0-2', 70_000, 'the pelican', { echo: true }), seg('system-0-2', 72_000, 'and then', { final: false })]);
  const bar = page.locator('#recorder-live-words .rec-wbar');
  const b = (await bar.boundingBox())!;
  for (const c of await bar.locator('.btn:visible, .input').all()) {
    const x = (await c.boundingBox())!;
    expect(Math.abs(x.y + x.height / 2 - (b.y + b.height / 2)), 'one row').toBeLessThan(3);
    if (phone(page)) expect(x.height).toBeGreaterThanOrEqual(44);
  }
  if (phone(page)) expect(b.height).toBeLessThanOrEqual(56);
  expect(await page.locator('#record-view').evaluate((e) => e.scrollWidth - e.clientWidth)).toBeLessThanOrEqual(0);
  await page.locator('.rec-copy').click();
  await expect.poll(() => page.evaluate(() => (window as any).__copied)).toContain('[1:05] You: That works for me.');
  expect(await page.evaluate(() => (window as any).__copied)).not.toContain('You: the pelican');
  await page.screenshot({ path: test.info().outputPath('live-words.png') });
  await page.locator('#recorder-live-words .rec-tsearch').fill('pelican');
  await expect(page.locator('#recorder-live-text .rec-line:visible')).toHaveCount(1);
  await expect(bar.locator('.rec-hits')).toHaveText('1 found');
});

test('a page with no event stream sees the same words by asking', async ({ page }) => {
  const state = empty();
  await open(page, state);
  await event(page, [seg('system-0-1', 1000, 'gone by the next look')]);
  state.live.segments = [seg('system-0-2', 2000, 'Settled words.'), seg('mic-0-1', 5000, 'still talk', { final: false })];
  await page.evaluate(() => { for (const s of (window as any).eval('_recViews').live.segs.values()) s.at -= 10_000; return (0, eval)('_recorderLivePoll()'); });
  await expect(lines(page)).toHaveCount(2);
  await expect(lines(page).nth(0)).toContainText('Settled words.');
  await expect(lines(page).nth(1)).toHaveClass(/partial/);
  await expect(page.locator('#recorder-live-state')).toHaveText('Words show as they are said.');
});

test('"What did I miss?" answers with moments you can open, and one press asks once', async ({ page }) => {
  const state: any = empty();
  await open(page, state);
  await app(page, Array.from({ length: 40 }, (_, i) => seg(`system-0-${i + 1}`, i * 4000, `Line number ${i + 1} of the meeting.`)));
  let calls = 0, asked: any = null;
  let release = () => {};
  const held = new Promise<void>((r) => { release = r; });
  await page.route(`**/api/recordings/${ID}/ask`, async (r) => {
    calls++; asked = r.request().postDataJSON();
    await held;
    const ask = { mode: asked.mode, question: asked.question, answers: [{ text: 'The launch moved to March.', src: ['system-0-3'], at_ms: 8000 }] };
    state.live.asks.push(ask);   // the server keeps it, so a later poll has it too
    await r.fulfill({ json: { ok: true, ask } });
  });
  await expect(page.locator('#rec-side .rec-tab[data-s="ask"]'), 'open by itself while there is no summary').toHaveClass(/active/);
  const missed = page.locator('.rec-ask-quick button', { hasText: 'What did I miss?' });
  await missed.click();
  await expect(missed).toBeDisabled();
  await page.evaluate(() => (window as any)._recAsk('missed', ''));
  release();
  await expect(page.locator('.rec-asks li')).toContainText('The launch moved to March.');
  expect(calls).toBe(1);
  expect(asked.mode).toBe('missed');
  // A poll sent before the answer, answered after it, does not take it away.
  await page.evaluate(async (id) => {
    const w = window as any, real = w.fetch;
    w.fetch = async (u: any, o: any) => {
      if (!String(u).endsWith('/live')) return real(u, o);
      w.eval(`(_recAsks['${id}'] = _recAsks['${id}'] || []); _recAskN['${id}'] = (_recAskN['${id}'] || 0) + 1`);
      return new Response(JSON.stringify({ ok: true, segments: [], errors: [], tracks: ['mic', 'system'], streaming: true, asks: [] }), { status: 200 });
    };
    try { await w.eval('_recorderLivePoll()'); } finally { w.fetch = real; }
  }, ID);
  await expect(page.locator('.rec-asks li')).toContainText('The launch moved to March.');
  await page.locator('.rec-asks .rec-src').click();
  await expect(page.locator('.rec-line.at')).toContainText('Line number 3 of');
  await expect(page.locator('.rec-line.at')).toBeInViewport();
  await expect(page.locator('.rec-jump')).toBeVisible();
  await page.locator('#rec-ask-q').fill('Who owns the budget?');
  await page.locator('#rec-ask-q').press('Enter');
  await expect(page.locator('.rec-asks .rec-ask-one').first()).toContainText('Who owns the budget?');
  await expect(page.locator('#rec-ask-q')).toHaveValue('');
  expect(asked).toMatchObject({ mode: 'ask', question: 'Who owns the budget?' });
  if (phone(page)) for (const b of await page.locator('.rec-ask-quick button').all()) expect((await b.boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await page.screenshot({ path: test.info().outputPath('ask.png') });
});

function seedNotes(dir: string, id: string) {
  const base = `2026-12-21_10-00-00_${id}`;
  fs.writeFileSync(path.join(dir, `${base}.m4a`), Buffer.alloc(64));
  fs.writeFileSync(path.join(dir, `${base}.transcript.json`), JSON.stringify({ id, engine: 'apple-speech', segments: [
    { id: 'system-0-1', track: 'system', from_ms: 1000, to_ms: 4000, said: 'The launch moves to March.', text: 'Them: The launch moves to March.', echo: false },
    { id: 'mic-0-1', track: 'mic', from_ms: 1200, to_ms: 4200, said: 'The launch moves to March.', text: 'You: The launch moves to March.', echo: true },
    { id: 'mic-0-2', track: 'mic', from_ms: 9000, to_ms: 12_000, said: 'I will tell the design team.', text: 'You: I will tell the design team.', echo: false },
  ] }));
  fs.writeFileSync(path.join(dir, `${base}.md`), '---\nengine: apple-speech\n---\n[00:01] Them: The launch moves to March.\n');
  fs.writeFileSync(path.join(dir, `${base}.notes.md`), '# Launch\n\n- march\n');
  fs.writeFileSync(path.join(dir, `${base}.json`), JSON.stringify({
    kind: 'amux-recording', schema: 1, id, started_at: Date.now() - 3600_000, dur_ms: 60_000, tz_offset_min: 0, recorded_at_local: new Date().toISOString(),
    file: `${base}.m4a`, path: path.join(dir, `${base}.m4a`), bytes: 64, mime: 'audio/mp4', session: { chunk_kind: 'segment', tracks: ['mic', 'system'], track_files: {}, gaps: [], gap_ms: 0 },
    transcript: { status: 'done', engine: 'apple-speech', live: true, md: `${base}.md`, segments_file: `${base}.transcript.json`, words: 12, excerpt: '' },
    notes: { status: 'done', md: `${base}.notes.md`, title: 'Launch', summary: 'The launch moved.', key_points: [], decisions: [], action_items: [], blocks: [
      { id: 'b1', kind: 'heading', text: 'Launch', by: 'model', src: [], at_ms: null },
      { id: 'b2', kind: 'bullet', text: 'march', by: 'you', note_line: 0, src: [], at_ms: null },
      { id: 'b3', kind: 'bullet', text: 'The design team hears today', by: 'model', src: ['mic-0-2'], at_ms: 9000 }] },
    user_notes: 'march',
  }));
}

test('a filed meeting: the same bubbles, notes with your lines and theirs, and the moment behind each', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const { dir } = await useRecordingsDir(page);
  const id = 'rwords' + Date.now().toString(36);
  seedNotes(dir, id);
  try {
    await page.waitForFunction(() => typeof (window as any)._recorderInit === 'function');
    await page.evaluate(() => switchView('record'));
    await page.locator(`.recorder-item[data-rec-id="${id}"]`).click();
    await expect(page.locator('#rec-lines .rec-line:visible')).toHaveCount(2);
    await expect(page.locator('#rec-lines .rec-line.them .rec-line-body')).toHaveText('The launch moves to March.');
    await expect(page.locator('#rec-detail-body .rec-echo-btn')).toHaveText('Show 1 repeat');
    await page.screenshot({ path: test.info().outputPath('filed-transcript.png') });
    await page.locator('#rec-detail .rec-tab[data-t="notes"]').click();
    const [mine, theirs] = [page.locator('.rec-block.you .rec-block-text'), page.locator('.rec-block.model.bullet .rec-block-text')];
    await expect(mine).toHaveText('march');
    const ink = (l: typeof mine) => l.evaluate((e) => getComputedStyle(e).color);
    expect(await ink(mine)).not.toBe(await ink(theirs));
    await page.screenshot({ path: test.info().outputPath('notes-blocks.png') });
    await page.locator('.rec-block.model .rec-src').click();
    await expect(page.locator('#rec-lines .rec-line.at')).toContainText('I will tell the design team.');
    // Escape puts a line back and saves nothing.
    await page.locator('#rec-detail .rec-tab[data-t="notes"]').click();
    let saves = 0;
    await page.route(`**/api/recordings/${id}/edit`, async (r) => {
      saves++;
      const b = r.request().postDataJSON().block;
      await r.fulfill({ json: { ok: true, notes: { blocks: [{ id: b.id, kind: 'bullet', text: b.text, by: 'you', edited: true, orig: 'The design team hears today', src: ['mic-0-2'], at_ms: 9000 }] } } });
    });
    await theirs.click();
    await page.locator('.rec-block-input').fill('never mind');
    await page.locator('.rec-block-input').press('Escape');
    await expect(theirs).toHaveText('The design team hears today');
    await theirs.click();
    await page.locator('.rec-block-input').fill('I tell the design team today');
    await page.locator('.rec-block-input').press('Enter');
    await expect(page.locator('.rec-block.you .rec-block-text')).toHaveText('I tell the design team today');
    expect(saves).toBe(1);
  } finally {
    await cleanup('remove the seeded recording', () => fs.readdirSync(dir).filter((f) => f.includes(id)).forEach((f) => fs.rmSync(path.join(dir, f))), test.info());
  }
});

test('words posted to the server reach an open page over its event stream', async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    (window as any).webkit = { messageHandlers: { amuxRecorder: { postMessage() {} } } };
  });
  await page.goto('/');
  const { token, dir } = await useRecordingsDir(page);
  const h = { Authorization: `Bearer ${token}` };
  const id = 'rstream' + Date.now().toString(36) + (phone(page) ? 'p' : 'd');
  const started = Date.now() - 5000;
  try {
    const o = await page.request.post('/api/recordings/sessions', { headers: h, data: { id, started_at: started, mime: 'audio/aac', chunk_kind: 'segment', tracks: ['mic', 'system'] } });
    expect(o.status(), await o.text()).toBeLessThan(300);
    await page.waitForFunction(() => typeof (window as any)._recorderInit === 'function' && (0, eval)('_liveSSE') === true);
    await page.evaluate(() => switchView('record'));
    await status(page, id, 'recording');
    await page.evaluate((i) => (window as any)._recSelect(i), id);
    await page.waitForTimeout(1000);   // the first poll is over; the next is 16 s away
    const post = (segments: Seg[], covered = {}) => page.request.post(`/api/recordings/sessions/${id}/live`, { headers: h, data: { engine: 'apple-speech', sent_at: Date.now(), segments, covered } });
    const r = await post([seg('system-0-1', 1000, 'can you send', { final: false })]);
    expect(r.status(), await r.text()).toBe(200);
    await expect(lines(page)).toHaveClass(/partial/, { timeout: 3000 });
    await post([seg('system-0-1', 1000, 'Can you send me the measurements today?')], { system: [[0, 3000]] });
    await expect(lines(page).locator('.rec-line-body')).toHaveText('Can you send me the measurements today?', { timeout: 3000 });
    await post([seg('mic-0-1', 1200, 'can you send me the measurements today')]);
    await expect(page.locator('.rec-echo-btn')).toHaveText('Show 1 repeat', { timeout: 3000 });
    const polled = await (await page.request.get(`/api/recordings/sessions/${id}/live`, { headers: h })).json();
    expect(polled.segments.map((s: any) => [s.track, s.echo])).toEqual([['system', undefined], ['mic', true]]);
  } finally {
    await cleanup('remove the session folder', () => fs.rmSync(path.join(dir, '.sessions', id), { recursive: true, force: true }), test.info());
  }
});
