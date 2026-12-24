// Nothing recorded is lost to a server, a network or a reload (owner, 2026-12-24:
// "It should be local before I get sent to the amux server that way if the amux
// server gets disconnected, we still have the recording ... for dictation ... the
// record functionality, etc.").
//
// That day at 14:11 a deploy reloaded the page 26 s into a dictation on his
// iPhone. The audio had been kept, had to be sent by hand, failed once, and its
// words reached only the Dictation history. Each case here is one step of that.
import { test, expect, allowUnusedRoute } from './fixtures';
import { standInRecorder } from './stand-in-recorder';
import type { Page } from '@playwright/test';

const W = 'kept-worker';
type Server = { mode: 'ok' | 'down' | 'hang'; clips: string[] };

async function boot(page: Page, webkit: boolean): Promise<Server> {
  const server: Server = { mode: 'ok', clips: [] };
  allowUnusedRoute(page, /\/api\/dictate\?.*/);
  await page.route(/\/api\/dictate\?.*/, async (r) => {
    const mode = server.mode;
    if (mode === 'down') return r.abort('connectionrefused');
    if (mode === 'hang') { while (server.mode === 'hang') await new Promise(f => setTimeout(f, 100)); }
    server.clips.push(new URL(r.request().url()).searchParams.get('clip') || '');
    return r.fulfill({ json: { id: 1, text: 'ship the release tonight' } }).catch(() => {});
  });
  if (webkit) await standInRecorder(page);
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    (window as any).__standInRepeat = 300;   // over the 1.2 KB a take must have
    Object.defineProperty(MediaDevices.prototype, 'getUserMedia', { configurable: true, value: async () => {
      const ctx = new AudioContext(), osc = ctx.createOscillator(), dst = ctx.createMediaStreamDestination();
      osc.connect(dst); osc.start();
      return dst.stream;
    } });
  });
  await load(page);
  return server;
}
async function load(page: Page) {
  if (page.url() === 'about:blank') await page.goto('/'); else await page.reload();
  await page.waitForFunction(() => typeof (window as any)._dictStartRec === 'function' && typeof (window as any)._takesRecover === 'function');
}
const g = (page: Page, expr: string) => page.evaluate((e) => (globalThis as any).eval(e), expr);
const states = (page: Page) => page.evaluate(async () => (await (window as any)._dictOutbox()).map((x: any) => x.state));
const draft = (page: Page) => g(page, `_draftGet('${W}')`);
// As the composer does: the take is spoken for the worker that is open.
async function start(page: Page) {
  await g(page, `peekSession = '${W}'`);
  await page.evaluate(() => (window as any)._dictOpenPopup());
  await expect.poll(() => g(page, '_dictRecording')).toBe(true);
}
const saved = (page: Page) => page.evaluate(async () => { const w = globalThis as any; return (await w.eval('_recorderChunks')(w.eval('_dictTakeId'))).length; });

test('every second is on the device as it is spoken, and nothing is left once it is sent', async ({ page, browserName }) => {
  const server = await boot(page, browserName === 'webkit');
  await start(page);
  await expect.poll(() => saved(page), { timeout: 15000 }).toBeGreaterThanOrEqual(3);
  const seqs = await page.evaluate(async () => { const w = globalThis as any; return (await w.eval('_recorderChunks')(w.eval('_dictTakeId'))).map((c: any) => [c.seq, c.bytes.byteLength > 0]); });
  expect(seqs).toEqual(seqs.map((_: unknown, i: number) => [i, true]));
  await g(page, '_dictStopRec()');
  await expect.poll(() => states(page), { timeout: 20000 }).toEqual(['done']);
  expect(server.clips).toHaveLength(1);
  await expect.poll(() => page.evaluate(async () => (await (globalThis as any).eval('_recorderAll')()).length)).toBe(0);
});

test('seconds saved close together are all kept, whatever order the storage answers in', async ({ page, browserName }) => {
  await boot(page, browserName === 'webkit');
  const kept = await page.evaluate(async () => {
    const w = globalThis as any;
    w.eval('_takeBegin')('dict', 'tburst', 'audio/webm', { session: '' });
    for (let i = 0; i < 40; i++) w.eval('_takeSave')('tburst', new Blob([new Uint8Array(1000).fill(i)], { type: 'audio/webm' }));
    const ok = await w.eval('_takeSettled')('tburst');
    const rows = await w.eval('_recorderChunks')('tburst');
    await w.eval('_takeDrop')('tburst');
    return { ok, n: rows.length, inOrder: rows.every((c: any, i: number) => new Uint8Array(c.bytes)[0] === i) };
  });
  expect(kept).toEqual({ ok: true, n: 40, inOrder: true });
});

test('amux does not reload itself while a recording runs', async ({ page, browserName }) => {
  await boot(page, browserName === 'webkit');
  await start(page);
  await page.evaluate(() => { (window as any).__reloaded = 0; (globalThis as any).eval('_refreshWhenNotEditing')('version', () => { (window as any).__reloaded++; }); });
  expect(await g(page, '_editingNow()')).toBe('dictating');
  await page.waitForTimeout(3500);
  expect(await g(page, '__reloaded'), 'held while speaking').toBe(0);
  await g(page, '_dictStopRec()');
  await expect.poll(() => g(page, '__reloaded'), { timeout: 20000 }).toBe(1);
  expect(await states(page), 'and only after the words are in').toEqual(['done']);
});

test('a page lost mid-dictation sends it by itself, and the words are in that worker\'s message box', async ({ page, browserName }) => {
  const server = await boot(page, browserName === 'webkit');
  await start(page);
  await expect.poll(() => saved(page), { timeout: 15000 }).toBeGreaterThanOrEqual(3);
  await load(page);   // the reload the owner had
  await expect.poll(() => draft(page), { timeout: 30000 }).toBe('ship the release tonight');
  expect(server.clips, 'sent once').toHaveLength(1);
  await page.evaluate(() => (window as any)._takesRecover());
  expect(await states(page)).toEqual(['done']);
});

test('a server that is down: the pill says it is saved, and it sends by itself later', async ({ page, browserName }) => {
  const server = await boot(page, browserName === 'webkit');
  server.mode = 'down';
  await start(page);
  await page.waitForTimeout(2500);
  await g(page, '_dictStopRec()');
  await expect(page.locator('#dict-popup-status')).toContainText('Saved on this device', { timeout: 15000 });
  expect((await states(page))[0]).toMatch(/failed|offline/);
  // However long it stays down, the clip never needs a tap.
  await page.evaluate(async () => { const w = globalThis as any; await w.eval('_dictUpdate')((q: any[]) => q.map(x => Object.assign({}, x, { attempts: 40, last: 0 }))); });
  await g(page, `peekSession = ''`);
  server.mode = 'ok';
  await page.evaluate(() => (window as any)._dictFlushOffline());
  await expect.poll(() => draft(page), { timeout: 20000 }).toBe('ship the release tonight');
  expect(server.clips).toHaveLength(1);
});

test('a server that does not answer lets go of you, and the words still arrive once', async ({ page, browserName }) => {
  const server = await boot(page, browserName === 'webkit');
  await g(page, '_dictWaitMs = 1500');
  server.mode = 'hang';
  await start(page);
  await page.waitForTimeout(2500);
  await g(page, '_dictStopRec()');
  await expect(page.locator('#dict-popup-status')).toContainText('Saved on this device', { timeout: 15000 });
  await expect(page.locator('#dict-popup'), 'the pill closes').not.toHaveClass(/open/, { timeout: 15000 });
  await g(page, `peekSession = 'another-worker'`);
  server.mode = 'ok';
  await expect.poll(() => draft(page), { timeout: 20000 }).toBe('ship the release tonight');
  expect(await g(page, `_draftGet('another-worker')`), 'not in the box of the worker you moved to').toBe('');
});

test('a voice note amux cannot take is kept in Record; one cut off by a reload too', async ({ page, browserName }) => {
  const server = await boot(page, browserName === 'webkit');
  server.mode = 'down';
  await page.route(/\/api\/upload\/start/, (r) => r.abort('connectionrefused'));
  await page.route(/\/api\/recordings\/(sessions|upload)/, (r) => r.abort('connectionrefused'));
  const record = async () => {
    await page.evaluate(async () => { const w = window as any; w.switchView('messages'); if (!document.getElementById('cv-voice-main')) { const d = document.createElement('div'); d.id = 'cv-voice-main'; document.body.append(d); } });
    await page.evaluate(() => (globalThis as any).eval('_cvVoiceToggle')('main'));
    await expect.poll(() => g(page, '_editingNow()')).toBe('voice_note');
    await page.waitForTimeout(2600);
  };
  const recs = () => page.evaluate(async () => (await (globalThis as any).eval('_recorderAll')()).map((m: any) => ({ kind: m.kind, state: m.state, bytes: m.bytes > 0, recovered: !!m.recovered })));
  await record();
  await page.evaluate(() => (globalThis as any).eval('_cvVoiceToggle')('main'));
  await expect.poll(recs, { timeout: 15000 }).toEqual([{ kind: 'note', state: 'local', bytes: true, recovered: false }]);
  await expect(page.locator('#cv-voice-main')).toContainText('saved on this device');
  await record();
  await load(page);
  await expect.poll(async () => (await recs()).filter(r => r.recovered), { timeout: 20000 }).toEqual([{ kind: 'note', state: 'local', bytes: true, recovered: true }]);
});
