// Converse tab, end to end (The owner 2026-10-11: "chat with your worker ... hands
// free ... a log of the interactions ... replay any ... an expiration", then
// "more realtime and it shouldnt interrupt the worker", and OpenAI Realtime as
// the default engine).
//
// WHAT IS REAL: the dashboard, a registered worker on this server, the
// Converse storage API (save, audio upload, list, read, delete, retention
// sweep), the real realtime-session mint route (this server has no
// OPENAI_API_KEY, so it must refuse and the tab must fall back), MediaRecorder
// recording a real MediaStream, and the replay player.
//
// WHAT IS STUBBED, and why:
// - Speech recognition, speech output and the microphone: a headless browser
//   cannot hear or speak. The mic is a real oscillator MediaStream.
// - The worker's chat companion (`<worker>@chat`): the golden servers do not
//   run model turns. Its /send answers with the server's acceptance shape and
//   its /chat/stream serves the real event shapes (`user`, `delta`, `done`
//   with seq/epoch), released in two steps so the test can see speech start
//   before the reply has finished arriving.
// - OpenAI: no request leaves the machine and nothing is spent. The mint
//   route, the WebRTC SDP POST to api.openai.com and RTCPeerConnection itself
//   are stubbed; the test plays the Realtime server events into the data
//   channel.
// The worker's own terminal send route is watched and must never be called.
import { test, expect, allowUnusedRoute } from './fixtures';
import type { Page, Route } from '@playwright/test';
import { cleanup as safeCleanup } from './teardown';

const REPLY_A = 'The deploy finished ten minutes ago.';
const REPLY_B = ' All checks are green and nothing is waiting on you.';
// Streamed as two deltas that join to exactly REPLY_A + REPLY_B.
const CHAT_ANSWER = 'It is refactoring the board drain loop; tests are green.';

async function installSpeechStubs(page: Page) {
  await page.addInitScript(() => {
    const w = window as any;
    w.__spoken = [];
    w.__spokenAt = [];
    w.__cancelled = 0;
    class FakeRecognition {
      continuous = false; interimResults = false; lang = '';
      onresult: any = null; onend: any = null; onerror: any = null; started = false; results: any[] = [];
      start() { if (this.started) throw new Error('already started'); this.started = true; this.results = []; w.__rec = this; }
      stop() { this.abort(); }
      abort() { if (!this.started) return; this.started = false; setTimeout(() => this.onend && this.onend(), 0); }
    }
    w.SpeechRecognition = FakeRecognition;
    w.webkitSpeechRecognition = FakeRecognition;
    // Results accumulate across a recognition session, as in a real browser.
    w.__say = (text: string) => {
      const r = w.__rec;
      if (!r || !r.started) return false;
      const res: any = [{ transcript: text, confidence: 0.95 }];
      res.isFinal = true;
      r.results.push(res);
      r.onresult({ resultIndex: r.results.length - 1, results: r.results });
      return true;
    };
    let current: any = null;
    const queue: any[] = [];
    const next = () => {
      if (current || !queue.length) return;
      const u = current = queue.shift();
      w.__spoken.push(u.text); w.__spokenAt.push(Date.now());
      u.onstart && u.onstart({});
      // __holdSpeech keeps an utterance going until it is cancelled, so a
      // barge-in can be tested against a voice that is still talking.
      if (!w.__holdSpeech) finish(u);
    };
    const finish = (u: any) => { u.__t = setTimeout(() => { if (current === u) current = null; u.onend && u.onend({}); next(); }, 600); };
    w.__releaseSpeech = () => { w.__holdSpeech = false; if (current) finish(current); };
    const synth = {
      speaking: false, pending: false, paused: false, onvoiceschanged: null,
      getVoices: () => [], addEventListener() {}, removeEventListener() {},
      cancel() { w.__cancelled++; queue.length = 0; const u = current; current = null; if (u) { clearTimeout(u.__t); u.onend && u.onend({}); } },
      speak(u: any) { queue.push(u); next(); },
    };
    Object.defineProperty(w, 'speechSynthesis', { value: synth, configurable: true });
    if (!w.SpeechSynthesisUtterance) w.SpeechSynthesisUtterance = class { text: string; constructor(t: string) { this.text = t; } };
    w.__tone = () => {
      const Ctx = w.AudioContext || w.webkitAudioContext;
      const ctx = new Ctx();
      const osc = ctx.createOscillator();
      osc.frequency.value = 220;
      const dest = ctx.createMediaStreamDestination();
      osc.connect(dest); osc.start();
      return dest.stream;
    };
    if (navigator.mediaDevices) {
      (navigator.mediaDevices as any).getUserMedia = async () => w.__tone();
      (navigator.mediaDevices as any).enumerateDevices = async () => [];
    }
  });
}

/** The worker's chat companion, with the real stream event shapes. */
function chatStub(page: Page, worker: string, opts: { reply: (text: string) => string[] }) {
  const state = { sends: [] as string[], terminal: 0, released: [] as any[], seq: 0, doneReleasedAt: 0, waiters: [] as (() => void)[] };
  const epoch = 'E2E' + Date.now();
  const push = (ev: any) => { state.seq++; state.released.push({ ...ev, seq: state.seq, epoch }); state.waiters.splice(0).forEach(f => f()); };
  const isChat = (u: URL, tail: string) => decodeURIComponent(u.pathname) === `/api/sessions/${worker}@converse/${tail}`;
  return {
    state,
    async install() {
      // The worker's own terminal: counted, and must stay at zero.
      const terminal = new RegExp(`/api/sessions/${worker}/send(\\?|$)`);
      await page.route(terminal, async (route: Route) => {
        state.terminal++;
        await route.fulfill({ status: 500, contentType: 'application/json', body: '{"error":"terminal send must not be used"}' });
      });
      // Zero hits is the assertion here, not a broken stub.
      allowUnusedRoute(page, terminal);
      await page.route(u => isChat(new URL(u), 'send'), async (route: Route) => {
        if (route.request().method() !== 'POST') {
          const id = new URL(route.request().url()).searchParams.get('msg_id') || '';
          await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ ok: true, accepted: true, msg_id: id, id: 'chat:' + id }) });
          return;
        }
        const body = JSON.parse(route.request().postData() || '{}');
        const fresh = !state.sends.includes(body.msg_id + ' ' + body.text);
        if (fresh) {
          state.sends.push(body.msg_id + ' ' + body.text);
          const turn = 't' + state.sends.length;
          const parts = opts.reply(String(body.text || ''));
          push({ type: 'user', turn_id: turn, text: body.text, msg_id: body.msg_id, origin: 'owner' });
          push({ type: 'delta', turn_id: turn, text: parts[0] });
          // The rest arrives later, so speech can be seen starting first.
          setTimeout(() => {
            for (const p of parts.slice(1)) push({ type: 'delta', turn_id: turn, text: p });
            push({ type: 'done', turn_id: turn, message: { role: 'assistant', text: parts.join(''), turn_id: turn } });
          }, 2500);
        }
        await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ ok: true, submitted: true, submission: 'confirmed', msg_id: body.msg_id }) });
      });
      await page.route(u => isChat(new URL(u), 'chat/stream'), async (route: Route) => {
        const after = new URL(route.request().url()).searchParams.get('after') || '';
        const from = after.startsWith(epoch + ':') ? Number(after.split(':')[1]) : 0;
        const pending = () => state.released.filter(e => e.seq > from);
        if (!pending().length) await new Promise<void>(res => { state.waiters.push(res); setTimeout(res, 1500); });
        const evs = pending();
        if (evs.some(e => e.type === 'done') && !state.doneReleasedAt) state.doneReleasedAt = Date.now();
        const body = [`data: ${JSON.stringify({ type: 'hello', cursor: `${epoch}:${state.seq}` })}\n\n`]
          .concat(evs.map(e => `id: ${epoch}:${e.seq}\ndata: ${JSON.stringify(e)}\n\n`)).join('');
        await route.fulfill({ status: 200, headers: { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' }, body }).catch(() => {});
      });
    },
  };
}

async function boot(page: Page, request: any, testInfo: any, tag: string) {
  await installSpeechStubs(page);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any)._vxRender === 'function');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const uiToken = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  expect(token, 'served bootstrap must provide the API token').toBeTruthy();
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const worker = `vx-${tag}-${testInfo.project.name}-${Date.now()}`;
  const created = await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } });
  expect(created.status(), 'create the worker').toBe(201);
  // Through e2e/teardown.ts: a teardown failure must never replace the
  // test's own error (AMUX-4737).
  const cleanup = async () => {
    await safeCleanup('close peek', () => page.evaluate(() => (window as any).closePeek?.()));
    await safeCleanup('delete fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(worker)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiToken }, data: {} }));
  };
  return { auth, worker, cleanup };
}

async function openConverse(page: Page, worker: string) {
  await page.evaluate(async () => { await (window as any).fetchSessions?.(); });
  await page.evaluate(name => (window as any).openPeek(name), worker);
  const tab = page.locator('#peek-tab-converse');
  await expect(tab).toBeVisible();
  await tab.click();
  const panel = page.locator('#peek-converse-panel');
  await expect(panel).toHaveClass(/active/);
  // No hero (owner, 2026-12-13: "too much real estate", "the big robot icon").
  await expect(panel.locator('#vx-call')).toBeVisible();
  await expect(panel.locator('.vx-avatar, .vx-hero, .vx-title')).toHaveCount(0);
  return panel;
}

test('Converse (browser fallback): streamed chat replies are spoken as they arrive, the worker is never interrupted, and the log replays, deletes and expires', async ({ page, request }, testInfo) => {
  test.setTimeout(150_000);
  const { auth, worker, cleanup } = await boot(page, request, testInfo, 'br');
  const conv = `/api/converse/${worker}/conversations`;
  const chat = chatStub(page, worker, { reply: () => [REPLY_A, REPLY_B] });
  await chat.install();
  try {
    // ── no OpenAI key on this server: the mint refuses, leaks nothing ────
    const cfg = await (await request.get(`/api/converse/config?worker=${worker}`, { headers: auth })).json();
    expect(cfg.measured).toBe(true);
    expect(cfg.retention_days).toBe(30);
    const oa = cfg.engines.find((e: any) => e.id === 'openai');
    expect(oa.available, 'this server has no OPENAI_API_KEY').toBe(false);
    expect(cfg.engines.some((e: any) => e.id === 'personaplex'), 'PersonaPlex is gone').toBe(false);
    const mint = await request.post(`/api/converse/${worker}/realtime-session`, { headers: auth });
    expect(mint.status()).toBe(503);
    const mintText = await mint.text();
    expect(JSON.parse(mintText).fallback).toBe('browser');
    expect(mintText).not.toMatch(/sk-[A-Za-z0-9]/);

    const panel = await openConverse(page, worker);
    await expect(panel.locator('#vx-retention-line')).toContainText('stored for 30 days');
    expect(await panel.locator('#vx-engine option[value="openai"]').evaluate(o => (o as HTMLOptionElement).disabled)).toBe(true);
    await expect(panel.locator('#vx-engine')).toHaveValue('browser');
    await expect(panel.locator('#vx-engine-note')).toContainText('works as this worker');

    // ── a hands-free conversation through the chat companion ─────────────
    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('End');
    await page.waitForFunction(() => (window as any).__rec?.started === true);
    const saidAt = Date.now();
    expect(await page.evaluate(() => (window as any).__say('Has the deploy finished?'))).toBe(true);
    await expect.poll(() => chat.state.sends.length, { message: 'the utterance must reach the chat companion', timeout: 10_000 }).toBe(1);
    expect(chat.state.sends[0]).toContain('Has the deploy finished?');
    const sendLatency = Date.now() - saidAt;
    // Speech starts on the first sentence, before the rest of the reply exists.
    await expect.poll(() => page.evaluate(() => (window as any).__spoken as string[]), { timeout: 10_000 }).toContain(REPLY_A);
    const firstSpokenAt: number = await page.evaluate(() => (window as any).__spokenAt[0]);
    await expect.poll(() => chat.state.doneReleasedAt, { timeout: 10_000 }).toBeGreaterThan(0);
    expect(firstSpokenAt, 'speech started before the full reply had arrived').toBeLessThan(chat.state.doneReleasedAt);
    await expect(page.locator('#vx-live')).toContainText(REPLY_B.trim(), { timeout: 10_000 });
    await expect.poll(() => page.evaluate(() => (window as any).__spoken as string[]), { timeout: 10_000 }).toContain(REPLY_B.trim());
    // Barge-in: talking over the voice stops it. The voice is held mid-sentence:
    // with each utterance ending on its own after 600ms, a slow poll on a busy CI
    // runner saw the reply start only after it had finished, so there was nothing
    // left to interrupt and nothing was cancelled (CI 40863746278).
    const cancelledBefore = await page.evaluate(() => (window as any).__cancelled as number);
    await page.evaluate(() => { (window as any).__holdSpeech = true; });
    await page.evaluate(() => (window as any).__say('And what about the tests?'));
    await expect.poll(() => chat.state.sends.length, { timeout: 10_000 }).toBe(2);
    await expect.poll(() => page.evaluate(() => (window as any).__spoken.length as number), { timeout: 10_000 }).toBeGreaterThan(2);
    await page.evaluate(() => (window as any).__say('Never mind.'));
    await expect.poll(() => page.evaluate(() => (window as any).__cancelled as number)).toBeGreaterThan(cancelledBefore);
    await page.evaluate(() => (window as any).__releaseSpeech());
    await page.waitForTimeout(3500);
    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');
    expect(chat.state.terminal, 'the worker terminal send path was never called').toBe(0);

    // ── the log: duration, expiry, latency ───────────────────────────────
    const row = panel.locator('.vx-row').first();
    await expect(row).toContainText('Has the deploy finished?', { timeout: 15_000 });
    await expect(row.locator('.vx-row-meta')).toContainText(/\d+s/);
    await expect(row.locator('.vx-row-exp')).toContainText('Expires in 30 days');
    const listed = await (await request.get(conv, { headers: auth })).json();
    expect(listed.measured).toBe(true);
    expect(listed.n).toBe(1);
    const rec = listed.conversations[0];
    expect(rec.engine).toBe('browser');
    const full = await (await request.get(`${conv}/${rec.id}`, { headers: auth })).json();
    const workerTurns = full.turns.filter((t: any) => t.role === 'worker');
    expect(workerTurns[0].text).toBe(REPLY_A + REPLY_B);
    expect(workerTurns[0].first_audio_ms, 'first-audio latency is recorded per reply').toBeGreaterThanOrEqual(0);
    expect(rec.latency.n).toBeGreaterThanOrEqual(1);
    console.log(`[converse] browser engine: utterance to chat send ${sendLatency}ms; first audio ${workerTurns.map((t: any) => t.first_audio_ms).join(', ')}ms; median ${rec.latency.median_ms}ms`);
    testInfo.annotations.push({ type: 'first_audio_ms', description: String(rec.latency.median_ms) });
    const canRecord = testInfo.project.name !== 'ios-safari'
      && await page.evaluate(() => typeof (window as any).MediaRecorder === 'function');
    if (!rec.audio) expect(canRecord, 'audio missing on a browser that records').toBe(false);
    if (canRecord) {
      expect(rec.audio.bytes).toBeGreaterThan(0);
      const audio = await request.get(`${conv}/${rec.id}/audio`, { headers: auth });
      expect(audio.status()).toBe(200);
      expect((await audio.body()).length).toBe(rec.audio.bytes);
    }

    // ── replay ──────────────────────────────────────────────────────────
    const player = panel.locator('#vx-player');
    await expect(player.locator('.vx-pexp')).toHaveText('Expires in 30 days');
    await expect(player.locator('.vx-pturn')).toHaveCount(full.turns.length);
    const workerTurn = player.locator('.vx-pturn', { hasText: REPLY_A }).first();
    await expect(workerTurn.locator('.vx-lat')).toContainText('first audio');
    const spokenBefore = (await page.evaluate(() => (window as any).__spoken as string[])).length;
    await page.locator('#vx-pplay').click();
    await expect(page.locator('#vx-pplay')).toHaveAttribute('aria-label', 'Pause');
    await workerTurn.click();
    await expect.poll(async () => (await page.evaluate(() => (window as any).__spoken as string[])).slice(spokenBefore).join(' '),
      { message: 'replay speaks the worker turn', timeout: 10_000 }).toContain('deploy finished');
    await page.locator('#vx-speed').click();
    await expect(page.locator('#vx-speed')).toContainText('1.25');
    await page.locator('#vx-pplay').click();
    await expect(page.locator('#vx-pplay')).toHaveAttribute('aria-label', 'Play');
    await player.getByRole('button', { name: 'Details' }).click();
    await expect(player.locator('.vx-pbody')).toContainText('First audio');

    // ── layout ───────────────────────────────────────────────────────────
    const geo = await page.evaluate(() => {
      const p = document.getElementById('peek-converse-panel')!;
      const box = (s: string) => { const r = document.querySelector(s)!.getBoundingClientRect(); return { w: r.width, h: r.height }; };
      return { overflow: p.scrollWidth - p.clientWidth, call: box('#vx-call'), play: box('.vx-row-play'), mute: box('#vx-mute') };
    });
    expect(geo.overflow, 'no horizontal overflow in the Converse panel').toBeLessThanOrEqual(1);
    for (const k of ['call', 'play', 'mute'] as const) {
      expect(geo[k].w, `${k} width`).toBeGreaterThanOrEqual(44);
      expect(geo[k].h, `${k} height`).toBeGreaterThanOrEqual(44);
    }

    // ── delete, then expiry ──────────────────────────────────────────────
    await row.locator('.vx-row-more').click();
    await row.getByRole('menuitem', { name: 'Delete' }).click();
    await row.getByRole('menuitem', { name: 'Tap again to delete' }).click();
    await expect(panel.locator('.vx-row')).toHaveCount(0, { timeout: 10_000 });
    expect((await request.get(`${conv}/${rec.id}`, { headers: auth })).status()).toBe(404);
    const oldId = `vx-old-${Date.now()}`;
    const old = await request.post(conv, { headers: auth, data: {
      id: oldId, title: 'Old chat', engine: 'browser', started_at: Date.now() - 40 * 86_400_000,
      turns: [{ role: 'user', text: 'hello from last month', t_ms: 0 }],
    } });
    expect(old.status()).toBe(200);
    const hidden = await (await request.get(conv, { headers: auth })).json();
    expect(hidden.conversations.map((c: any) => c.id)).not.toContain(oldId);
    expect(hidden.expired_pending_sweep).toBe(1);
    expect((await request.get(`${conv}/${oldId}`, { headers: auth })).status()).toBe(410);
    const swept = await (await request.post('/api/converse/sweep', { headers: auth })).json();
    expect(swept.measured).toBe(true);
    expect(swept.verdict).toBe('removed');
    const after = await (await request.get(conv, { headers: auth })).json();
    expect(after.n_considered).toBe(0);
  } finally {
    await cleanup();
  }
});

test('Converse (OpenAI Realtime): ask_worker goes to the chat companion, usage and latency are logged, and a failed mint falls back', async ({ page, request }, testInfo) => {
  test.setTimeout(120_000);
  // RTCPeerConnection, stubbed: the data channel opens once the answer is
  // set, and the test plays the Realtime server events into it.
  await page.addInitScript(() => {
    const w = window as any;
    w.__dcSent = [];
    class FakeDC {
      label: string; readyState = 'connecting'; onmessage: any = null; onopen: any = null;
      constructor(l: string) { this.label = l; w.__dc = this; }
      send(s: string) { w.__dcSent.push(JSON.parse(s)); }
      close() { this.readyState = 'closed'; }
    }
    class FakePC {
      ontrack: any = null; tracks: any[] = [];
      constructor() { w.__pc = this; }
      addTrack(t: any) { this.tracks.push(t); }
      addTransceiver() {}
      createDataChannel(l: string) { return new FakeDC(l); }
      async createOffer() { return { type: 'offer', sdp: 'v=0 e2e-offer' }; }
      async setLocalDescription() {}
      async setRemoteDescription(d: any) {
        w.__answer = d.sdp;
        setTimeout(() => {
          const st = w.__tone();
          this.ontrack && this.ontrack({ streams: [st], track: st.getAudioTracks()[0] });
          w.__dc.readyState = 'open';
          w.__dc.onopen && w.__dc.onopen({});
        }, 50);
      }
      close() {}
    }
    w.RTCPeerConnection = FakePC;
    w.__rt = (ev: any) => w.__dc.onmessage({ data: JSON.stringify(ev) });
  });
  const { auth, worker, cleanup } = await boot(page, request, testInfo, 'rt');
  const conv = `/api/converse/${worker}/conversations`;
  const chat = chatStub(page, worker, { reply: () => [CHAT_ANSWER] });
  await chat.install();
  let mintFails = true;
  // The worker's live state, as GET /context reports it. The ages differ
  // between reads on purpose: only a real change may reach the model.
  let ctxStatus = 'Status: idle, waiting for its next message, for 2 minutes.';
  const ctxReads: number[] = [];
  await page.route(`**/api/converse/${worker}/context`, r => {
    ctxReads.push(Date.now());
    const facts = { worker: `Worker: ${worker}`, status: ctxStatus, card: 'Current card: none in progress.' };
    const stable = { worker: facts.worker, status: ctxStatus.replace(/\b\d+ (seconds|minutes|hours|days)( ago)?/g, ''), card: facts.card };
    return r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ ok: true, measured: true, n_considered: 3, facts, stable, context: Object.values(facts).join('\n') }) });
  });
  const pageErrors: string[] = [];
  page.on('pageerror', e => pageErrors.push(String(e)));
  const sdp: { auth: string; type: string }[] = [];
  await page.route('**/api/converse/config*', r => r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
    measured: true, n_considered: 2, retention_days: 30, retention_source: 'default',
    engines: [{ id: 'openai', label: 'OpenAI Realtime', available: true, default: true, model: 'gpt-realtime-2.1', voice: 'marin', reason: 'stub' },
              { id: 'browser', label: 'Browser speech', available: true }] }) }));
  await page.route(`**/api/converse/${worker}/realtime-session`, r => mintFails
    ? r.fulfill({ status: 502, contentType: 'application/json', body: JSON.stringify({ ok: false, fallback: 'browser', reason: 'You have no credits remaining. Add credits to continue using the API.' }) })
    : r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
        ok: true, client_secret: 'ek_e2e_stub', expires_at: 0, model: 'gpt-realtime-2.1', voice: 'marin',
        calls_url: 'https://api.openai.com/v1/realtime/calls', tool: 'ask_worker' }) }));
  // A fulfilled response is still subject to CORS, as OpenAI's real one is.
  const cors = { 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': 'authorization, content-type', 'Access-Control-Allow-Methods': 'POST, OPTIONS' };
  await page.route('https://api.openai.com/**', async r => {
    if (r.request().method() === 'OPTIONS') { await r.fulfill({ status: 204, headers: cors }); return; }
    sdp.push({ auth: r.request().headers()['authorization'] || '', type: r.request().headers()['content-type'] || '' });
    await r.fulfill({ status: 201, headers: { ...cors, 'Content-Type': 'application/sdp' }, body: 'v=0 e2e-answer' });
  });
  try {
    const panel = await openConverse(page, worker);
    await expect(panel.locator('#vx-engine')).toHaveValue('openai');
    await expect(panel.locator('#vx-powered')).toContainText('OpenAI Realtime');

    // ── a failed mint falls back to browser speech ───────────────────────
    await page.locator('#vx-call').click();
    // A fallback is something that happened, so it is in the log, not the transcript.
    // OpenAI's own sentence becomes what to do (owner, 2026-12-23: "it just
    // says it doesn't work"), and the next call is warned before it starts.
    await expect(page.locator('#vx-log')).toContainText('OpenAI is out of credits. Add credits at platform.openai.com', { timeout: 10_000 });
    await expect(page.locator('#vx-log')).toContainText('Using browser speech for now');
    await expect(page.locator('#vx-live')).not.toContainText('Using browser speech');
    await expect(panel.locator('#vx-engine-note .vx-engine-err')).toContainText('Last call: OpenAI is out of credits');
    await expect(panel.locator('#vx-powered')).toContainText('Browser speech');
    await page.waitForFunction(() => (window as any).__rec?.started === true);
    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');

    // ── the Realtime session ─────────────────────────────────────────────
    mintFails = false;
    await page.locator('#vx-call').click();
    await page.waitForFunction(() => (window as any).__dc?.readyState === 'open', null, { timeout: 10_000 }).catch(async e => {
      console.log('[converse-debug]', JSON.stringify(sdp), pageErrors.join(' | '), await page.evaluate(() => { const v = (0, eval)('_vx'); return JSON.stringify({ active: v.active, ending: v.ending, engine: v.engine, state: v.state, id: v.id, peek: (0, eval)('peekSession'), lbl: document.getElementById('vx-call-lbl')?.textContent, turns: (v.turns || []).map((t: any) => t.text) }); }));
      throw e;
    });
    await expect(panel.locator('#vx-powered')).toContainText('OpenAI Realtime');
    // A call that connects clears the remembered failure.
    expect(await page.evaluate(() => (0, eval)('_vxLastError')('openai'))).toBeNull();
    expect(sdp[0], 'the SDP offer goes to OpenAI with the minted client secret').toEqual({ auth: 'Bearer ek_e2e_stub', type: 'application/sdp' });
    expect(await page.evaluate(() => (window as any).__answer)).toBe('v=0 e2e-answer');
    expect(await page.evaluate(() => (window as any).__rec?.started === true), 'browser recognition is off under Realtime').toBe(false);
    const rt = (ev: any) => page.evaluate(e => (window as any).__rt(e), ev);
    await rt({ type: 'input_audio_buffer.speech_started', item_id: 'i1' });
    await page.waitForTimeout(300);
    await rt({ type: 'input_audio_buffer.speech_stopped', item_id: 'i1' });
    await rt({ type: 'conversation.item.input_audio_transcription.completed', item_id: 'i1', transcript: 'What is the worker doing right now?' });
    await rt({ type: 'response.function_call_arguments.done', call_id: 'call_1', name: 'ask_worker', arguments: JSON.stringify({ request: 'What are you working on?' }) });
    await expect.poll(() => chat.state.sends.length, { message: 'ask_worker reaches the chat companion', timeout: 10_000 }).toBe(1);
    expect(chat.state.sends[0]).toContain('What are you working on?');
    expect(chat.state.sends[0], 'the chat hears the conversation it was asked from').toContain('Owner: What is the worker doing right now?');
    const sentNoCtx = async () => (await page.evaluate(() => (window as any).__dcSent as any[])).filter(e => !(e.item && e.item.role === 'system'));
    await expect.poll(async () => (await sentNoCtx()).map(e => e.type), { timeout: 10_000 })
      .toEqual(['conversation.item.create', 'response.create']);
    const out = (await sentNoCtx())[0];
    expect(out.item.type).toBe('function_call_output');
    expect(out.item.call_id).toBe('call_1');
    expect(JSON.parse(out.item.output).reply).toBe(CHAT_ANSWER);
    await page.waitForTimeout(250);
    await rt({ type: 'output_audio_buffer.started', response_id: 'r2' });
    await rt({ type: 'response.output_audio_transcript.delta', response_id: 'r2', item_id: 'o2', delta: 'It is refactoring the board drain loop' });
    await rt({ type: 'response.output_audio_transcript.done', response_id: 'r2', item_id: 'o2', transcript: 'It is refactoring the board drain loop, and the tests are green.' });
    await page.waitForTimeout(400);
    await rt({ type: 'output_audio_buffer.stopped', response_id: 'r2' });
    await rt({ type: 'response.done', response: { id: 'r2', output: [], usage: {
      input_token_details: { audio_tokens: 120, text_tokens: 800, cached_tokens: 0 }, output_token_details: { audio_tokens: 300, text_tokens: 40 } } } });
    await expect(page.locator('#vx-live')).toContainText('tests are green');

    // ── live context: the call is told what changed, and only that ──────
    await expect.poll(() => ctxReads.length, { message: 'the call reads the worker state when it starts', timeout: 10_000 }).toBeGreaterThan(0);
    const ctxItems = async () => (await page.evaluate(() => (window as any).__dcSent as any[])).filter(e => e.item && e.item.role === 'system');
    ctxStatus = 'Status: idle, waiting for its next message, for 7 minutes.';
    await page.evaluate(() => (0, eval)('_vxCtxPoll(_vx)'));
    await page.waitForTimeout(300);
    expect(await ctxItems(), 'an age ticking is not a change').toHaveLength(0);
    ctxStatus = 'Status: blocked on a permission or approval dialog, for 5 seconds.';
    await page.evaluate(() => (0, eval)('_vxCtxPoll(_vx)'));
    await expect.poll(async () => (await ctxItems()).length, { message: 'a status change reaches the model', timeout: 5_000 }).toBe(1);
    const upd = (await ctxItems())[0];
    expect(upd.type).toBe('conversation.item.create');
    expect(upd.item.content[0].text).toContain('[live update');
    expect(upd.item.content[0].text).toContain('blocked on a permission');
    expect(upd.item.content[0].text, 'only the changed fact is sent').not.toContain('Current card');
    const after = (await page.evaluate(() => (window as any).__dcSent as any[])).slice(-1)[0];
    expect(after.type, 'a live update asks for no reply').toBe('conversation.item.create');
    await expect(page.locator('#vx-log')).toContainText('Told the voice what changed: status');

    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');
    expect(chat.state.terminal, 'the worker terminal send path was never called').toBe(0);

    // Hanging up queues the FINAL save behind any mid-call one (_vxSave
    // serialises them), and it lands after the click resolves. Reading once
    // could see an earlier save with no usage yet (CI 2026-10-16, f3ad69cc4:
    // Expected 120, Received 0), so wait for the final record.
    let full: any = null;
    await expect.poll(async () => {
      const listed = await (await request.get(conv, { headers: auth })).json();
      const rec = listed.conversations.find((c: any) => c.engine === 'openai');
      if (!rec) return 'not logged yet';
      full = await (await request.get(`${conv}/${rec.id}`, { headers: auth })).json();
      return full.ended_at ? 'final' : 'mid-call save';
    }, { message: 'the Realtime conversation is logged with its final save', timeout: 15_000 }).toBe('final');
    expect(full.usage.input_audio_tokens).toBe(120);
    expect(full.usage.output_audio_tokens).toBe(300);
    expect(full.usage.audio_in_ms).toBeGreaterThan(0);
    expect(full.usage.audio_out_ms).toBeGreaterThan(0);
    expect(full.usage.tool_calls).toBe(1);
    const user = full.turns.find((t: any) => t.role === 'user');
    const ask = full.events.find((e: any) => e.kind === 'tool' && e.tool === 'ask_worker');
    expect(user, 'the transcribed question is in the transcript: ' + JSON.stringify(full.turns)).toBeTruthy();
    expect(ask, 'the ask_worker call is in the log: ' + JSON.stringify(full.events)).toBeTruthy();
    expect(user.t_ms).toBeLessThanOrEqual(ask.t_ms);
    expect(full.turns.every((t: any) => t.role !== 'system'), 'the transcript holds only what was said').toBe(true);
    const reply = full.turns.find((t: any) => t.role === 'worker');
    expect(reply.text).toContain('tests are green');
    expect(reply.first_audio_ms, 'Realtime first-audio latency recorded').toBeGreaterThanOrEqual(0);
    console.log(`[converse] realtime engine (stubbed transport, includes the ask_worker round trip): first audio ${reply.first_audio_ms}ms`);
    expect(full.events.some((e: any) => e.tool === 'ask_worker' && e.kind === 'result' && (e.detail || '').includes(CHAT_ANSWER))).toBe(true);
  } finally {
    await cleanup();
  }
});

// Owner, 2026-12-10: "integrate GPT live ... full duplex ... It should be able
// to interact with the worker and just everything around Amux, like full MCP
// ... worker bound ... mobile optimized".
//
// WHAT IS REAL: the dashboard, the worker, and POST /api/converse/<w>/tool on
// this server, which runs each tool AS the worker over its own loopback hop
// (a board card it creates is the worker's, not the owner's), refuses a
// boundary-guarded call, refuses an unknown tool, and keeps every full result
// in the conversation log. WHAT IS STUBBED: OpenAI (the mint, the SDP POST and
// RTCPeerConnection), as in the test above; the test plays the model's
// function calls into the data channel.
test('Converse (OpenAI Realtime): amux tools run as the worker end to end, barge-in cuts the voice, and a phone shows one row above and below', async ({ page, request }, testInfo) => {
  test.setTimeout(120_000);
  await page.addInitScript(() => {
    const w = window as any;
    w.__dcSent = [];
    class FakeDC {
      label: string; readyState = 'connecting'; onmessage: any = null; onopen: any = null;
      constructor(l: string) { this.label = l; w.__dc = this; }
      send(s: string) { w.__dcSent.push(JSON.parse(s)); }
      close() { this.readyState = 'closed'; }
    }
    class FakePC {
      ontrack: any = null; onconnectionstatechange: any = null; connectionState = 'new';
      constructor() { w.__pc = this; }
      addTrack() {}
      addTransceiver() {}
      createDataChannel(l: string) { return new FakeDC(l); }
      async createOffer() { return { type: 'offer', sdp: 'v=0 e2e-offer' }; }
      async setLocalDescription() {}
      async setRemoteDescription() {
        setTimeout(() => {
          const st = w.__tone();
          this.connectionState = 'connected';
          this.ontrack && this.ontrack({ streams: [st], track: st.getAudioTracks()[0] });
          w.__dc.readyState = 'open';
          w.__dc.onopen && w.__dc.onopen({});
        }, 50);
      }
      close() {}
    }
    w.RTCPeerConnection = FakePC;
    w.__rt = (ev: any) => w.__dc.onmessage({ data: JSON.stringify(ev) });
  });
  const { auth, worker, cleanup } = await boot(page, request, testInfo, 'tools');
  const conv = `/api/converse/${worker}/conversations`;
  const mints: any[] = [];
  await page.route('**/api/converse/config*', r => r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
    measured: true, n_considered: 2, retention_days: 30, retention_source: 'default',
    engines: [{ id: 'openai', label: 'OpenAI Realtime', available: true, default: true, model: 'gpt-realtime-2.1', voice: 'marin', reason: 'stub' },
              { id: 'browser', label: 'Browser speech', available: true }] }) }));
  await page.route(`**/api/converse/${worker}/realtime-session`, r => {
    mints.push(JSON.parse(r.request().postData() || '{}'));
    return r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
      ok: true, client_secret: 'ek_e2e_stub', expires_at: 0, model: 'gpt-realtime-2.1', voice: 'marin',
      calls_url: 'https://api.openai.com/v1/realtime/calls', tool: 'ask_worker',
      tools: ['ask_worker', 'tell_worker', 'amux_discover', 'amux_search', 'amux_call', 'amux_troubleshoot', 'amux_events'] }) });
  });
  const cors = { 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': 'authorization, content-type', 'Access-Control-Allow-Methods': 'POST, OPTIONS' };
  await page.route('https://api.openai.com/**', async r => {
    if (r.request().method() === 'OPTIONS') { await r.fulfill({ status: 204, headers: cors }); return; }
    await r.fulfill({ status: 201, headers: { ...cors, 'Content-Type': 'application/sdp' }, body: 'v=0 e2e-answer' });
  });
  const phone = (page.viewportSize()?.width || 1280) <= 600;
  const rt = (ev: any) => page.evaluate(e => (window as any).__rt(e), ev);
  const outputs = () => page.evaluate(() => ((window as any).__dcSent as any[]).filter(e => e.type === 'conversation.item.create' && e.item.type === 'function_call_output'));
  const call = async (callId: string, name: string, args: any) => {
    const resp = page.waitForResponse(r => r.url().includes(`/api/converse/${worker}/tool`) && r.request().method() === 'POST'
      && (r.request().postData() || '').includes(callId), { timeout: 30_000 });
    await rt({ type: 'response.function_call_arguments.done', call_id: callId, name, arguments: JSON.stringify(args) });
    const tool = await (await resp).json();
    await expect.poll(async () => (await outputs()).some(o => o.item.call_id === callId), { message: `${name} output reaches the model`, timeout: 10_000 }).toBe(true);
    const out = (await outputs()).find(o => o.item.call_id === callId);
    expect(out.item.output, 'the model hears exactly what the server returned for voice').toBe(tool.output);
    return tool;
  };
  try {
    const panel = await openConverse(page, worker);
    await page.locator('#vx-call').click();
    await page.waitForFunction(() => (window as any).__dc?.readyState === 'open', null, { timeout: 10_000 });
    expect(mints[0], 'the browser mints for WebRTC, naming the call so the server can log it').toEqual({ transport: 'webrtc', resume: '', conversation_id: expect.stringMatching(/^vx-/) });

    // ── layout: one row above the transcript, one below, on a phone ──────
    await expect(panel.locator('.vx-wrap')).toHaveClass(/vx-on/);
    await expect(page.locator('#vx-call')).toBeVisible();
    await expect(page.locator('#vx-mute')).toBeVisible();
    await expect(page.locator('#vx-live')).toBeVisible();
    if (phone) {
      for (const sel of ['.vx-side', '.vx-settings', '.vx-type', '.vx-foot', '.vx-top', '#vx-voice-btn']) {
        await expect(panel.locator(sel).first(), `${sel} is hidden in a call on a phone`).toBeHidden();
      }
      const live = (await page.locator('#vx-live').boundingBox())!;
      const ctl = (await page.locator('.vx-controls').boundingBox())!;
      const wave = (await page.locator('.vx-wave-row').boundingBox())!;
      expect(wave.y + wave.height, 'the clock row is the one row above').toBeLessThanOrEqual(live.y + 1);
      expect(ctl.y, 'the controls are the one row below').toBeGreaterThanOrEqual(live.y + live.height - 1);
      expect(ctl.height, 'one row of controls').toBeLessThanOrEqual(130);
      const callBox = (await page.locator('#vx-call').boundingBox())!;
      // Compact on purpose (owner, 2026-12-13: "too much real estate"); still a touch target.
      expect(callBox.width, 'the call control is a real touch target').toBeGreaterThanOrEqual(44);
      expect(callBox.width, 'and no longer oversized').toBeLessThanOrEqual(72);
      expect(live.x + live.width).toBeLessThanOrEqual((page.viewportSize()?.width || 375) + 1);
    } else {
      await expect(panel.locator('.vx-side')).toBeVisible();
      await expect(panel.locator('.vx-type'), 'desktop keeps the typing bar').toBeVisible();
    }

    // ── barge-in: the owner talking over the voice cuts it at once ────────
    await rt({ type: 'output_audio_buffer.started', response_id: 'r0' });
    expect(await page.evaluate(() => (window as any)._vx.remoteEl?.muted)).toBe(false);
    await rt({ type: 'input_audio_buffer.speech_started', item_id: 'u1' });
    expect(await page.evaluate(() => (window as any)._vx.remoteEl?.muted), 'speech over the reply mutes it locally').toBe(true);
    await rt({ type: 'output_audio_buffer.cleared', response_id: 'r0' });
    expect(await page.evaluate(() => (window as any)._vx.remoteEl?.muted), 'the next reply is audible').toBe(false);
    await rt({ type: 'input_audio_buffer.speech_stopped', item_id: 'u1' });
    await rt({ type: 'conversation.item.input_audio_transcription.completed', item_id: 'u1', transcript: 'File a card for the converse test and list my board.' });

    // ── amux as the worker: a card it files is the worker's ───────────────
    const title = `converse e2e card ${worker}`;
    const made = await call('call_board', 'amux_call', { method: 'POST', path: '/api/board', body: { title, session: worker, status: 'todo' } });
    expect(made.as).toBe(worker);
    expect(made.via).toBe(`converse:${worker}`);
    // A worker has a board only when its Board switch (or AMUX_BOARD_DEFAULT)
    // is on. Either answer proves the call ran AS the worker: with a board the
    // card is the worker's, and without one the worker's own refusal comes
    // back, which the owner's dashboard is never given.
    let cardId = '';
    if (made.ok) {
      cardId = JSON.parse(made.output).body.id;
      expect(cardId, made.output).toBeTruthy();
      const card = await (await request.get(`/api/board/${cardId}`, { headers: auth })).json();
      expect(card.creator, 'the call ran as the worker, not with the owner bearer').toBe(worker);
    } else {
      expect(made.code, made.output).toBe('board_off');
      expect(made.output).toContain(`'${worker}' has every board switch off`);
      const owner = await request.post('/api/board', { headers: auth, data: { title: title + ' (owner)', session: worker, status: 'todo' } });
      expect(owner.status(), 'the owner is not refused, so the refusal was the worker\'s').toBeLessThan(300);
      cardId = (await owner.json()).id;
    }

    // A read as the worker.
    const listed = await call('call_list', 'amux_call', { method: 'GET', path: `/api/sessions/${encodeURIComponent(worker)}` });
    expect(listed.ok, listed.output).toBe(true);
    expect(listed.output).toContain(worker);
    await page.screenshot({ path: testInfo.outputPath(`converse-call-${testInfo.project.name}.png`) });

    // ── refusals the model hears ─────────────────────────────────────────
    const boundary = await call('call_approve', 'amux_call', { method: 'POST', path: '/api/email/' + 'approve/e2e-not-real' });
    expect(boundary.refused).toBe(true);
    expect(boundary.code).toBe('boundary_refused');
    const unknown = await call('call_unknown', 'amux_format_disk', {});
    expect(unknown.code).toBe('converse_tool_unknown');
    // ── the LOG, apart from the transcript (owner, 2026-12-10 12:02) ──────
    // On a phone the log sits behind the Log control in the same row.
    if (phone) {
      await expect(page.locator('#vx-log')).toBeHidden();
      await page.locator('#vx-log-btn').click();
      await expect(page.locator('#vx-live')).toBeHidden();
      const btn = (await page.locator('#vx-log-btn').boundingBox())!;
      const end = (await page.locator('#vx-call').boundingBox())!;
      expect(Math.abs((btn.y + btn.height / 2) - (end.y + end.height / 2)), 'Log is in the one control row').toBeLessThan(30);
    }
    const log = page.locator('#vx-log');
    await expect(log).toBeVisible();
    const toolRow = log.locator('.vx-log-row', { hasText: 'POST /api/board' }).first();
    await expect(toolRow).toBeVisible();
    await expect(toolRow.locator('time')).toHaveText(/\d{1,2}:\d{2}:\d{2}/);
    const refusedRow = log.locator('.vx-log-refused', { hasText: 'boundary_refused' }).first();
    await expect(refusedRow).toBeVisible();
    await expect(refusedRow.locator('time')).toHaveText(/\d{1,2}:\d{2}:\d{2}/);
    await expect(log.locator('.vx-log-refused', { hasText: 'converse_tool_unknown' })).toHaveCount(1);

    // ── the worker's reach (owner, 2026-12-11 4:05pm, MSG-141697) ────────
    // Converse reaches what the worker may message, by the send path's own
    // check: a peer in its group yes, a worker outside its groups no.
    const R = Math.random().toString(36).slice(2, 7);
    const uiTok = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
    const grp = `e2e-reach-${R}`;
    expect((await request.patch(`/api/sessions/${encodeURIComponent(worker)}/config`, { headers: auth, data: { tags: [grp] } })).status()).toBeLessThan(300);
    const peer = `vx-peer-${R}`, outsider = `vx-out-${R}`;
    expect((await request.post('/api/sessions', { headers: auth, data: { name: peer, dir: '/tmp', start: false, tags: [grp] } })).status()).toBe(201);
    expect((await request.post('/api/sessions', { headers: auth, data: { name: outsider, dir: '/tmp', start: false, tags: [`e2e-elsewhere-${R}`] } })).status()).toBe(201);
    const out = await call('call_out', 'amux_session', { worker: outsider });
    expect(out.refused, out.output).toBe(true);
    expect(out.code).toBe('converse_reach_refused');
    expect(out.output).toContain('worker group boundary');
    const inReach = await call('call_peer', 'amux_session', { worker: peer });
    expect(inReach.code, 'a worker in its group is in reach: ' + inReach.output).not.toBe('converse_reach_refused');
    expect(inReach.refused).toBeFalsy();
    // The fixtures live in this test's throwaway home; deleted here when the
    // checks pass, discarded with the home when they do not.
    await safeCleanup('delete reach peer', () => request.post(`/api/sessions/${encodeURIComponent(peer)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiTok }, data: {} }));
    await safeCleanup('delete reach outsider', () => request.post(`/api/sessions/${encodeURIComponent(outsider)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiTok }, data: {} }));

    // ── several channels at once, logged as they happen (same ask) ───────
    // The model starts two calls in one reply: each is in the log the moment
    // it starts, before its arguments are done; both run; and the model is
    // asked to go on once, after the last answer.
    const sentBefore = (await page.evaluate(() => (window as any).__dcSent as any[])).length;
    await rt({ type: 'response.created', response: { id: 'r_par' } });
    await expect(log.locator('.vx-log-row', { hasText: 'Working out a reply' }).last()).toBeVisible();
    await rt({ type: 'response.output_item.added', item: { type: 'function_call', call_id: 'call_term', name: 'read_terminal' } });
    await rt({ type: 'response.output_item.added', item: { type: 'function_call', call_id: 'call_cards', name: 'worker_board' } });
    await rt({ type: 'response.function_call_arguments.delta', call_id: 'call_cards', delta: '{"action":' });
    const cardsRow = log.locator('.vx-log-row', { hasText: 'Calling worker_board' });
    await expect(cardsRow, 'a call is logged when it starts').toHaveCount(1);
    await expect(cardsRow.locator('.vx-log-run'), 'and shows as running').toBeVisible();
    await expect(cardsRow.locator('.vx-log-detail'), 'its arguments stream in').toContainText('"action":');
    const both = ['call_term', 'call_cards'].map(id => page.waitForResponse(r => r.url().includes(`/api/converse/${worker}/tool`)
      && (r.request().postData() || '').includes(id), { timeout: 30_000 }));
    await rt({ type: 'response.done', response: { status: 'completed', output: [
      { type: 'function_call', call_id: 'call_term', name: 'read_terminal', arguments: '{"lines":40}' },
      { type: 'function_call', call_id: 'call_cards', name: 'worker_board', arguments: '{"action":"list"}' },
    ] } });
    const [term, cards] = await Promise.all(both.map(async p => (await p).json()));
    expect([term.tool, cards.tool]).toEqual(['read_terminal', 'worker_board']);
    expect(cards.as, 'the board is used as the worker').toBe(worker);
    await expect.poll(async () => (await outputs()).filter(o => ['call_term', 'call_cards'].includes(o.item.call_id)).length, { timeout: 10_000 }).toBe(2);
    const after = (await page.evaluate(() => (window as any).__dcSent as any[])).slice(sentBefore)
      .filter(e => !(e.item && e.item.role === 'system'))   // a live update can land any time
      .map(e => e.type === 'conversation.item.create' ? 'output' : e.type);
    expect(after.filter(t => t === 'response.create'), 'one follow-up reply for two calls: ' + after.join(',')).toHaveLength(1);
    expect(after[after.length - 1], 'asked only after the last output').toBe('response.create');
    await expect(log.locator('.vx-log-row', { hasText: 'running together' })).toHaveCount(1);
    await expect(log.locator('.vx-log-row', { hasText: 'worker_board: board list' })).toHaveCount(1);
    await expect(log.locator('.vx-log-run'), 'every finished step stops running').toHaveCount(0);
    // ── an answer that beats the reply that asked for it ─────────────────
    // OpenAI refuses response.create while a reply is being made, so the result
    // was never spoken (2026-12-18). It is asked for once that reply is done.
    const creates = () => page.evaluate(() => ((window as any).__dcSent as any[]).filter(e => e.type === 'response.create').length);
    const before = await creates();
    await rt({ type: 'response.created', response: { id: 'r_fast' } });
    await call('call_fast', 'worker_status', {});
    expect(await creates(), 'not while the reply is still being made').toBe(before);
    await rt({ type: 'response.done', response: { status: 'completed', output: [{ type: 'function_call', call_id: 'call_fast', name: 'worker_status', arguments: '{}' }] } });
    await expect.poll(creates, { message: 'asked once it is done' }).toBe(before + 1);

    const transcriptText = await page.locator('#vx-live').evaluate(el => el.textContent || '');
    expect(transcriptText, 'no tool call in the transcript').not.toContain('/api/board');
    expect(transcriptText, 'no refusal in the transcript').not.toContain('Refused');
    expect(transcriptText).toContain('File a card for the converse test');
    await page.screenshot({ path: testInfo.outputPath(`converse-log-${testInfo.project.name}.png`) });
    if (phone) await page.locator('#vx-log-btn').click();

    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');
    let full: any = null;
    await expect.poll(async () => {
      const l = await (await request.get(conv, { headers: auth })).json();
      const rec = l.conversations.find((c: any) => c.engine === 'openai');
      if (!rec) return 'not logged';
      full = await (await request.get(`${conv}/${rec.id}`, { headers: auth })).json();
      return full.ended_at ? 'final' : 'mid';
    }, { timeout: 15_000 }).toBe('final');
    const ids = full.tool_calls.map((t: any) => t.call_id);
    expect(ids.slice(0, 6), `record ${full.id} keys ${Object.keys(full).join(',')}`).toEqual(['call_board', 'call_list', 'call_approve', 'call_unknown', 'call_out', 'call_peer']);
    expect(ids.slice(6).sort(), 'the two parallel calls and the fast one').toEqual(['call_cards', 'call_fast', 'call_term']);
    expect(full.tool_calls[1].result.status).toBe(200);
    expect(JSON.stringify(full.tool_calls[1].result)).toContain(worker);
    expect(full.usage.tool_calls).toBe(9);
    // The record keeps both: the transcript, and the log as `events`.
    expect(full.turns.every((t: any) => t.role !== 'system')).toBe(true);
    expect(full.turns.some((t: any) => t.text.includes('File a card for the converse test'))).toBe(true);
    const refusedEv = full.events.find((e: any) => e.kind === 'refused' && e.code === 'boundary_refused');
    expect(refusedEv, JSON.stringify(full.events)).toBeTruthy();
    expect(refusedEv.t_ms).toBeGreaterThan(0);
    expect(full.events.some((e: any) => e.kind === 'tool' && e.call_id === 'call_board' && (e.detail || '').includes('/api/board'))).toBe(true);
    expect(full.events.some((e: any) => ['result', 'error'].includes(e.kind) && e.call_id === 'call_board')).toBe(true);
    if (cardId) await safeCleanup('delete the e2e card', () => request.delete(`/api/board/${cardId}`, { headers: auth }));
  } finally {
    await cleanup();
  }
});

// Owner, 2026-12-13: per-worker settings with sensible defaults, each one
// changed and seen to stick; an idle call ends itself so the microphone is
// never left on; typing reaches the voice like typing into a terminal; and
// the log is searchable. REAL: the dashboard, the settings and search routes,
// the saved conversation. STUBBED: OpenAI (mint, SDP, RTCPeerConnection).
test('Converse: per-worker settings stick, an idle call ends itself, typing reaches the voice, and the log is searchable', async ({ page, request }, testInfo) => {
  test.setTimeout(120_000);
  await page.addInitScript(() => {
    const w = window as any;
    w.__dcSent = [];
    class FakeDC {
      label: string; readyState = 'connecting'; onmessage: any = null; onopen: any = null;
      constructor(l: string) { this.label = l; w.__dc = this; }
      send(s: string) { w.__dcSent.push(JSON.parse(s)); }
      close() { this.readyState = 'closed'; }
    }
    class FakePC {
      ontrack: any = null; onconnectionstatechange: any = null; connectionState = 'new';
      addTrack() {}
      addTransceiver() {}
      createDataChannel(l: string) { return new FakeDC(l); }
      async createOffer() { return { type: 'offer', sdp: 'v=0 e2e-offer' }; }
      async setLocalDescription() {}
      async setRemoteDescription() {
        setTimeout(() => {
          const st = w.__tone();
          this.connectionState = 'connected';
          this.ontrack && this.ontrack({ streams: [st], track: st.getAudioTracks()[0] });
          w.__dc.readyState = 'open';
          w.__dc.onopen && w.__dc.onopen({});
        }, 50);
      }
      close() {}
    }
    w.RTCPeerConnection = FakePC;
  });
  const { auth, worker, cleanup } = await boot(page, request, testInfo, 'cfg');
  const settingsUrl = `/api/converse/${worker}/settings`;
  // The engines answer after the settings: in that order the voice list used to stay the browser's.
  const settingsRead = page.waitForResponse(r => r.url().endsWith(settingsUrl)).then(r => r.finished());
  await page.route('**/api/converse/config*', async r => { await settingsRead; await r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
    measured: true, n_considered: 2, retention_days: 30, retention_source: 'default',
    engines: [{ id: 'openai', label: 'OpenAI Realtime', available: true, default: true, model: 'gpt-realtime-2.1', voice: 'marin', reason: 'stub' },
              { id: 'browser', label: 'Browser speech', available: true }] }) }); });
  await page.route(`**/api/converse/${worker}/realtime-session`, r => r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
    ok: true, client_secret: 'ek_e2e_stub', expires_at: 0, model: 'gpt-realtime-2.1', voice: 'marin',
    calls_url: 'https://api.openai.com/v1/realtime/calls', tools: ['ask_worker'] }) }));
  const cors = { 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': 'authorization, content-type', 'Access-Control-Allow-Methods': 'POST, OPTIONS' };
  await page.route('https://api.openai.com/**', async r => {
    if (r.request().method() === 'OPTIONS') { await r.fulfill({ status: 204, headers: cors }); return; }
    await r.fulfill({ status: 201, headers: { ...cors, 'Content-Type': 'application/sdp' }, body: 'v=0 e2e-answer' });
  });
  const phone = (page.viewportSize()?.width || 1280) <= 600;
  const get = async () => (await (await request.get(settingsUrl, { headers: auth })).json());
  try {
    // ── sensible defaults, before anything is set ────────────────────────
    const d0 = await get();
    expect(d0.settings).toEqual({ voice: 'marin', personality: 'default', idle_minutes: 5 });
    expect(d0.set).toEqual({ voice: false, personality: false, idle_minutes: false });
    expect(d0.options.voices).toContain('cedar');

    const panel = await openConverse(page, worker);
    await expect(panel.locator('#vx-settings'), 'settings start folded: the conversation gets the room').toBeHidden();
    await page.locator('#vx-voice-btn').click();
    await expect(panel.locator('#vx-settings')).toBeVisible();
    await expect(page.locator('#vx-idle')).toHaveValue('5');
    await expect(page.locator('#vx-voice')).toHaveValue('marin');
    await expect(page.locator('#vx-personality')).toHaveValue('default');
    await expect(panel.locator('#vx-settings #vx-retention-line'), 'retention lives in the settings').toContainText('30 days');

    // ── change every setting through the form; each one sticks ──────────
    const saved = (k: string) => page.waitForResponse(r => r.url().endsWith(settingsUrl) && r.request().method() === 'PUT' && (r.request().postData() || '').includes(k));
    let w8 = saved('voice'); await page.locator('#vx-voice').selectOption('cedar'); await w8;
    w8 = saved('personality'); await page.locator('#vx-personality').selectOption('casual'); await w8;
    w8 = saved('idle_minutes'); await page.locator('#vx-idle').selectOption('10'); await w8;
    const d1 = await get();
    expect(d1.settings).toEqual({ voice: 'cedar', personality: 'casual', idle_minutes: 10 });
    expect(d1.set).toEqual({ voice: true, personality: true, idle_minutes: true });
    // ...and the form shows them after a fresh render of another worker's view and back.
    await page.reload();
    const panel2 = await openConverse(page, worker);
    await page.locator('#vx-voice-btn').click();
    await expect(page.locator('#vx-voice')).toHaveValue('cedar');
    await expect(page.locator('#vx-personality')).toHaveValue('casual');
    await expect(page.locator('#vx-idle')).toHaveValue('10');
    // Bad values are refused with the reason; null returns to the default.
    const bad = await request.put(settingsUrl, { headers: auth, data: { voice: 'robot' } });
    expect(bad.status()).toBe(400);
    expect((await bad.json()).error).toContain('voice must be');
    expect((await (await request.put(settingsUrl, { headers: auth, data: { voice: null } })).json()).settings.voice).toBe('marin');
    expect((await request.get('/api/converse/some-other-worker-x/settings', { headers: auth }).then(r => r.json())).settings.personality,
      'one worker\'s settings are its own').toBe('default');

    // ── an idle call ends itself (the microphone is not left on) ─────────
    await request.put(settingsUrl, { headers: auth, data: { idle_minutes: 0.05 } });
    await page.evaluate(w => (0, eval)('_vxLoadSettings')(w), worker);
    await page.locator('#vx-call').click();
    await page.waitForFunction(() => (window as any).__dc?.readyState === 'open', null, { timeout: 10_000 });
    await expect(page.locator('#vx-log')).toContainText('Ends by itself after 3 seconds');
    await expect(page.locator('#vx-call-lbl'), 'the call ended on its own').toHaveText('Start', { timeout: 15_000 });
    expect(await page.evaluate(() => (0, eval)('_vx').active)).toBe(false);

    // ── typing reaches the voice, as typing into a terminal would ────────
    await request.put(settingsUrl, { headers: auth, data: { idle_minutes: 0 } });
    await page.evaluate(w => (0, eval)('_vxLoadSettings')(w), worker);
    await page.evaluate(() => { (window as any).__dcSent = []; });
    await page.locator('#vx-call').click();
    await page.waitForFunction(() => (window as any).__dc?.readyState === 'open', null, { timeout: 10_000 });
    if (phone) {
      await expect(page.locator('#vx-type-input'), 'on a phone the typing bar is behind Type').toBeHidden();
      await page.locator('#vx-type-btn').click();
      await expect(page.locator('.vx-controls'), 'it takes the controls row, so still one row below').toBeHidden();
    }
    const said = 'list my schedules and the purple elephant budget';
    await page.locator('#vx-type-input').fill(said);
    await page.locator('#vx-type-input').press('Enter');
    await expect.poll(async () => (await page.evaluate(() => (window as any).__dcSent as any[]))
      .filter(e => !(e.item && e.item.role === 'system')).map(e => e.type + ':' + (e.item?.content?.[0]?.text || '')), { timeout: 5_000 })
      .toEqual(['conversation.item.create:' + said, 'response.create:']);
    await expect(page.locator('#vx-live')).toContainText('purple elephant');
    if (phone) await page.locator('.vx-type-close').click();
    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');

    // ── the log is searchable: words in any order, from what was said ────
    await expect.poll(async () => {
      const r = await (await request.get(`/api/converse/search?worker=${worker}&q=elephant+purple`, { headers: auth })).json();
      return (r.results || []).length;
    }, { message: 'the saved conversation is found by search', timeout: 15_000 }).toBeGreaterThan(0);
    // A call where nobody spoke is not saved, so the searchable log line is
    // the one from the saved call ("Auto end is off for this worker").
    await expect.poll(async () => (await (await request.get(`/api/converse/search?worker=${worker}&q=auto+end+off`, { headers: auth })).json()).results?.[0]?.match?.where,
      { message: 'log events are searchable too', timeout: 10_000 }).toBe('event');
    await page.locator('#vx-search').fill('elephant purple');
    const hit = page.locator('.vx-row.vx-hit').first();
    await expect(hit).toContainText('purple elephant');
    await hit.locator('.vx-row-main').click();
    await expect(page.locator('#vx-player')).toContainText('purple elephant');
    await page.locator('#vx-search').fill('zzqx nothing here');
    await expect(page.locator('#vx-list')).toContainText('Nothing matches');
    await page.locator('#vx-search').fill('');
    await expect(page.locator('.vx-row.vx-hit')).toHaveCount(0);
    const all = await (await request.get('/api/converse/conversations', { headers: auth })).json();
    expect(all.conversations.some((c: any) => c.worker === worker), 'the all-workers list has this worker\'s runs').toBe(true);
    void panel2;
  } finally {
    await cleanup();
  }
});

// Owner, 2026-12-19: "For the converse service integrate gpt-live-1.2 the new
// voice model (this one has differences from the realtime model we used)".
//
// WHAT IS REAL: the dashboard, the worker, the tool route and the saved log.
// WHAT IS STUBBED: OpenAI (the session the server opens, and
// RTCPeerConnection), the microphone, camera and screen. Events have the shapes
// in OpenAI's Live guide: transcript fragments with start_ms and end_ms, no end
// of reply, and the tool model's events wrapped in response.event.
test('Converse (GPT-Live): the server opens the call, its tool model uses the worker tools, and the voice can be shown a camera or screen', async ({ page, request }, testInfo) => {
  test.setTimeout(120_000);
  await page.addInitScript(() => {
    const w = window as any;
    w.__dcSent = []; w.__pcs = []; w.__video = [];
    class FakeDC {
      readyState = 'connecting'; onmessage: any = null; onopen: any = null;
      constructor() { w.__dc = this; }
      send(s: string) { w.__dcSent.push(JSON.parse(s)); }
      close() { this.readyState = 'closed'; }
    }
    class FakePC {
      ontrack: any = null; onconnectionstatechange: any = null; connectionState = 'new'; iceGatheringState = 'gathering';
      localDescription: any = null; kinds: string[] = []; closed = false; ice: any = null;
      constructor() { w.__pcs.push(this); }
      addTrack() {}
      addTransceiver(k: string) { this.kinds.push(k); return { sender: { replaceTrack: async (t: any) => { w.__video.push(t ? t.kind : null); } } }; }
      addEventListener(_n: string, f: any) { this.ice = f; }
      createDataChannel() { return new FakeDC(); }
      async createOffer() { return { type: 'offer', sdp: 'v=0 early-offer' }; }
      async setLocalDescription(d: any) {
        this.localDescription = d;
        setTimeout(() => { this.iceGatheringState = 'complete'; this.localDescription = { type: 'offer', sdp: 'v=0 offer-with-candidates' }; this.ice && this.ice(); }, 60);
      }
      async setRemoteDescription(d: any) {
        w.__answer = d.sdp;
        setTimeout(() => {
          const st = w.__tone();
          this.connectionState = 'connected';
          this.ontrack && this.ontrack({ streams: [st], track: st.getAudioTracks()[0] });
          w.__dc.readyState = 'open';
          w.__dc.onopen && w.__dc.onopen({});
        }, 50);
      }
      close() { this.closed = true; }
    }
    w.RTCPeerConnection = FakePC;
    w.__rt = (ev: any) => w.__dc.onmessage({ data: JSON.stringify(ev) });
  });
  const { auth, worker, cleanup } = await boot(page, request, testInfo, 'live');
  // After boot: the speech stand-ins replace getUserMedia with a microphone only.
  await page.evaluate(() => {
    const w = window as any;
    const picture = () => { const c = document.createElement('canvas'); c.width = 64; c.height = 48; c.getContext('2d')!.fillRect(0, 0, 64, 48); return (c as any).captureStream(5); };
    const md = navigator.mediaDevices as any;
    const mic = md.getUserMedia;
    // On the prototype as well: WebKit does not keep an assignment on the instance.
    const stand = (name: string, f: any) => [md, Object.getPrototypeOf(md)].forEach(o => Object.defineProperty(o, name, { value: f, configurable: true, writable: true }));
    stand('getUserMedia', async (c: any) => { if (!c.video) return mic.call(md, c).catch(() => w.__tone()); if (w.__denyCamera) throw new DOMException('no', 'NotAllowedError'); return (w.__cam = picture()); });
    stand('getDisplayMedia', async () => (w.__screen = picture()));
  });
  const chat = chatStub(page, worker, { reply: () => [CHAT_ANSWER] });
  await chat.install();
  const asks: any[] = [];
  let refuse = false;
  await page.route('**/api/converse/config*', r => r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
    measured: true, n_considered: 2, retention_days: 30, retention_source: 'default',
    engines: [{ id: 'openai', label: 'OpenAI GPT-Live', api: 'live', available: true, default: true, model: 'gpt-live-1.2', native_model: 'gpt-realtime-2.1', voice: 'marin', reason: 'stub' },
              { id: 'browser', label: 'Browser speech', available: true }] }) }));
  await page.route(`**/api/converse/${worker}/realtime-session`, r => {
    asks.push(JSON.parse(r.request().postData() || '{}'));
    return r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(refuse
      ? { ok: true, api: 'realtime', client_secret: 'ek_e2e_stub', model: 'gpt-realtime-2.1', calls_url: 'https://api.openai.com/v1/realtime/calls', live_refused: 'gpt-live-1.2 refused (404): no such model' }
      : { ok: true, api: 'live', sdp: 'v=0 live-answer', session_id: 'live_e2e', model: 'gpt-live-1.2', voice: 'marin' }) });
  });
  const cors = { 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': 'authorization, content-type', 'Access-Control-Allow-Methods': 'POST, OPTIONS' };
  await page.route('https://api.openai.com/**', r => r.request().method() === 'OPTIONS' ? r.fulfill({ status: 204, headers: cors })
    : r.fulfill({ status: 201, headers: { ...cors, 'Content-Type': 'application/sdp' }, body: 'v=0 realtime-answer' }));
  const phone = (page.viewportSize()?.width || 1280) <= 600;
  const rt = (ev: any) => page.evaluate(e => (window as any).__rt(e), ev);
  const backend = (event: any) => rt({ type: 'response.event', delegation_id: 'd1', event });
  const sent = (type?: string) => page.evaluate(t => ((window as any).__dcSent as any[]).filter(e => !t || e.type === t), type);
  const share = page.locator('#vx-share');
  try {
    const panel = await openConverse(page, worker);
    await expect(panel.locator('#vx-powered')).toContainText('OpenAI GPT-Live (gpt-live-1.2)');
    await page.locator('#vx-call').click();
    await page.waitForFunction(() => (window as any).__dc?.readyState === 'open', null, { timeout: 10_000 });
    expect(asks[0], 'the page sends its finished offer to amux, which opens the call').toEqual({ transport: 'webrtc', resume: '', sdp: 'v=0 offer-with-candidates', conversation_id: expect.stringMatching(/^vx-/) });
    expect(await page.evaluate(() => (window as any).__answer)).toBe('v=0 live-answer');
    expect(await page.evaluate(() => (window as any).__pcs[0].kinds), 'the offer carries a video channel for sharing').toContain('video');
    await expect(share, 'nothing can be shown before the session starts').toBeHidden();
    await rt({ type: 'session.started', session: { id: 'live_e2e' } });
    await expect(share).toBeVisible();

    // ── full duplex: both sides grow at once and stay two lines ──────────
    await rt({ type: 'session.input_transcript.delta', delta: 'What is the worker', start_ms: 100, end_ms: 900 });
    await rt({ type: 'session.output_transcript.delta', delta: 'Let me', start_ms: 800, end_ms: 1000 });
    await rt({ type: 'session.input_transcript.delta', delta: ' doing right now?', start_ms: 950, end_ms: 1500 });
    await rt({ type: 'session.output_transcript.delta', delta: ' check.', start_ms: 1050, end_ms: 1300 });
    await expect(page.locator('#vx-live .vx-turn-user .vx-said')).toHaveText(['What is the worker doing right now?']);
    await expect(page.locator('#vx-live .vx-turn-worker .vx-said')).toHaveText(['Let me check.']);
    await rt({ type: 'session.output_transcript.delta', delta: 'Still here.', start_ms: 9000, end_ms: 9400 });
    await expect(page.locator('#vx-live .vx-turn-worker .vx-said'), 'a pause starts a new line').toHaveText(['Let me check.', 'Still here.']);

    // ── the tool model: one call runs on the server as the worker, the
    //    sidecar's answer comes later, and the model goes on once ──────────
    await rt({ type: 'session.delegation.created', delegation_id: 'd1', target: 'responses', response_id: 'r1' });
    await backend({ type: 'response.created', response: { id: 'r1' } });
    const tool = page.waitForResponse(r => r.url().includes(`/api/converse/${worker}/tool`), { timeout: 30_000 });
    await backend({ type: 'response.output_item.done', item: { id: 'f1', type: 'function_call', call_id: 'c_ask', name: 'ask_worker', arguments: JSON.stringify({ request: 'What are you working on?' }) } });
    await backend({ type: 'response.output_item.done', item: { id: 'f2', type: 'function_call', call_id: 'c_status', name: 'worker_status', arguments: '{}' } });
    const ran = await (await tool).json();
    await expect.poll(async () => (await sent('response.item.create')).filter(e => e.item.type === 'function_call_output').map(e => e.item.call_id).sort()).toEqual(['c_ask', 'c_status']);
    expect((await sent('response.item.create')).find(e => e.item.call_id === 'c_status').item.output, 'the model hears what the server returned').toBe(ran.output);
    expect(await sent('response.create'), 'not asked to go on while its reply is open').toHaveLength(0);
    await backend({ type: 'response.completed', response: { id: 'r1', status: 'completed', output: [], usage: { input_tokens: 900, output_tokens: 30, input_tokens_details: { cached_tokens: 0 } } } });
    await expect.poll(async () => (await sent('response.create')).length).toBe(1);
    await expect.poll(async () => (await sent('session.commentary.append')).map(e => e.content).join(), { message: 'the sidecar answer is spoken when it comes', timeout: 15_000 }).toContain(CHAT_ANSWER);
    expect(await sent('response.create'), 'two calls, one follow-up').toHaveLength(1);
    await expect(page.locator('#vx-live')).not.toContainText('worker_status');

    // ── show it something ────────────────────────────────────────────────
    const box = async (s: string) => (await page.locator(s).boundingBox())!;
    const rowOf = async () => { const a = await box('#vx-share'), b = await box('#vx-call'), c = await box('#vx-mute'); return [a, b, c].map(r => Math.round(r.y + r.height / 2)); };
    const ys = await rowOf();
    expect(Math.max(...ys) - Math.min(...ys), 'Show sits in the one row of controls').toBeLessThanOrEqual(10);
    const b = await box('#vx-share');
    expect(Math.min(b.width, b.height)).toBeGreaterThanOrEqual(44);
    if (phone) expect((await box('.vx-controls')).height).toBeLessThanOrEqual(130);
    await page.evaluate(() => { (window as any).__denyCamera = true; });
    await share.click();
    await page.locator('#modal-btns button', { hasText: 'Camera' }).click();
    await expect(page.locator('#vx-log'), 'a refused camera is said, and the call goes on').toContainText('permission was not given');
    await expect(share).toHaveAttribute('aria-pressed', 'false');
    await page.evaluate(() => { (window as any).__denyCamera = false; });
    await share.click();
    await page.locator('#modal-btns button', { hasText: 'Camera' }).click();
    await expect(page.locator('#vx-log'), 'sharing is in the log').toContainText('Sharing your camera with the voice');
    await expect(page.locator('#vx-share-lbl')).toHaveText('Stop');
    await expect(page.locator('#vx-share-video')).toBeVisible();
    await page.screenshot({ path: testInfo.outputPath(`converse-live-share-${testInfo.project.name}.png`) });
    expect((await sent('session.instructions.append')).pop().content).toContain('now sharing their camera');
    await share.click();
    await expect(page.locator('#vx-share-video')).toBeHidden();
    expect((await sent('session.instructions.append')).pop().content).toContain('you have no live view');
    expect(await page.evaluate(() => [(window as any).__video, (window as any).__cam.getTracks()[0].readyState]), 'the camera is off, not only hidden').toEqual([['video', null], 'ended']);
    await share.click();
    await page.locator('#modal-btns button', { hasText: 'A screen or window' }).click();
    await expect(page.locator('#vx-share-lbl')).toHaveText('Stop');

    // ── typing, then the bill and the close ──────────────────────────────
    if (phone) await page.locator('#vx-type-btn').click();
    await page.locator('#vx-type-input').fill('card AMUX-42');
    await page.locator('#vx-type-input').press('Enter');
    await expect.poll(async () => (await sent('session.thinking.append')).map(e => e.content).join()).toContain('typed "card AMUX-42"');
    expect((await sent('response.item.create')).some(e => e.item.content?.[0]?.text === 'card AMUX-42'), 'the tool model gets the exact text').toBe(true);
    if (phone) await page.locator('.vx-type-close').click();
    expect((await sent()).filter(e => e.type.startsWith('conversation.')), 'no Realtime event reaches a Live call').toHaveLength(0);
    await rt({ type: 'session.usage.updated', usage: { seconds: 42.5 } });
    await page.locator('#vx-call').click();
    await expect.poll(async () => (await sent('session.close')).length, { message: 'the session is closed, so billing stops' }).toBe(1);
    expect(await page.evaluate(() => (window as any).__screen.getTracks()[0].readyState), 'ending the call stops the screen').toBe('ended');
    await rt({ type: 'session.closed', reason: 'close_requested' });
    expect(await page.evaluate(() => (window as any).__pcs[0].closed)).toBe(true);
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');
    const conv = `/api/converse/${worker}/conversations`;
    let full: any = null;
    await expect.poll(async () => {
      const rec = (await (await request.get(conv, { headers: auth })).json()).conversations[0];
      full = rec && await (await request.get(`${conv}/${rec.id}`, { headers: auth })).json();
      return !!(full && full.ended_at);
    }, { timeout: 15_000 }).toBe(true);
    expect(full.usage.voice_ms).toBe(42500);
    expect(full.usage.video_ms).toBeGreaterThan(0);
    expect(full.usage.input_text_tokens).toBe(900);
    expect(full.turns.filter((t: any) => t.role === 'user').map((t: any) => t.text)).toEqual(['What is the worker doing right now?', 'card AMUX-42']);

    // ── OpenAI refuses the Live model: the call goes on with Realtime ────
    refuse = true;
    await page.locator('#vx-call').click();
    await page.waitForFunction(() => (window as any).__answer === 'v=0 realtime-answer' && (window as any).__dc.readyState === 'open', null, { timeout: 10_000 });
    if (phone) await page.locator('#vx-log-btn').click();
    await expect(page.locator('#vx-log')).toContainText('Using gpt-realtime-2.1 instead');
    await expect(share, 'Realtime cannot see, so Show is not offered').toBeHidden();
    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');
    expect(chat.state.terminal).toBe(0);
  } finally {
    await cleanup();
  }
});

// Land review F1 (2026-12-19): a Realtime call that dropped while the model was
// answering kept rtActive set through the reconnect, so the next question
// waited forever for an answer that died with the old connection.
test('Converse (OpenAI Realtime): closing a call clears an answer in flight', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._vxRtClose === 'function');
  const after = await page.evaluate(() => {
    const c: any = { rtActive: true, usage: {}, dc: { close() {} }, pc: { close() {} } };
    (window as any)._vxRtClose(c);
    return { rtActive: c.rtActive, pc: c.pc, dc: c.dc };
  });
  expect(after).toEqual({ rtActive: false, pc: null, dc: null });
});

// Owner, 2026-12-20: "In mobile I noticed in converse I have to press start
// then mute unmute to hear them". iOS starts a page's sound only inside a tap,
// and the worker's voice element was made and played after the mic prompt and
// the mint, outside the Start tap; a refused play() was dropped. Start now
// plays the element inside its own tap, and a play the phone still refuses
// asks for a tap, says so in the log, and plays on that tap.
// STUBBED: OpenAI (mint, SDP, RTCPeerConnection) and the media element's play().
test('Converse (OpenAI Realtime): the worker is heard from Start, and a voice the phone holds back plays on the next tap', async ({ page, request }, testInfo) => {
  test.setTimeout(90_000);
  await page.addInitScript(() => {
    const w = window as any;
    w.__plays = []; w.__blockPlay = true;
    const real = HTMLMediaElement.prototype.play;
    HTMLMediaElement.prototype.play = function (this: HTMLMediaElement) {
      const live = !!(this as any).srcObject;
      w.__plays.push({ live, gesture: !!(navigator as any).userActivation?.isActive, inDom: this.isConnected, el: this.tagName });
      if (live && w.__blockPlay) return Promise.reject(new DOMException('held back', 'NotAllowedError'));
      return real.call(this).catch(() => {});
    } as any;
    class FakeDC {
      label: string; readyState = 'connecting'; onmessage: any = null; onopen: any = null;
      constructor(l: string) { this.label = l; w.__dc = this; }
      send() {}
      close() { this.readyState = 'closed'; }
    }
    class FakePC {
      ontrack: any = null; onconnectionstatechange: any = null; connectionState = 'new';
      addTrack() {} addTransceiver() {}
      createDataChannel(l: string) { return new FakeDC(l); }
      async createOffer() { return { type: 'offer', sdp: 'v=0 e2e-offer' }; }
      async setLocalDescription() {}
      async setRemoteDescription() {
        setTimeout(() => {
          const st = w.__tone();
          this.connectionState = 'connected';
          this.ontrack && this.ontrack({ streams: [st], track: st.getAudioTracks()[0] });
          w.__dc.readyState = 'open'; w.__dc.onopen && w.__dc.onopen({});
        }, 50);
      }
      close() {}
    }
    w.RTCPeerConnection = FakePC;
  });
  const { worker, cleanup } = await boot(page, request, testInfo, 'heard');
  await page.route('**/api/converse/config*', r => r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
    measured: true, n_considered: 2, retention_days: 30, retention_source: 'default',
    engines: [{ id: 'openai', label: 'OpenAI Realtime', available: true, default: true, model: 'gpt-realtime-2.1', voice: 'marin', reason: 'stub' },
              { id: 'browser', label: 'Browser speech', available: true }] }) }));
  await page.route(`**/api/converse/${worker}/realtime-session`, r => r.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({
    ok: true, client_secret: 'ek_e2e_stub', expires_at: 0, model: 'gpt-realtime-2.1', voice: 'marin',
    calls_url: 'https://api.openai.com/v1/realtime/calls', tools: ['ask_worker'] }) }));
  const cors = { 'Access-Control-Allow-Origin': '*', 'Access-Control-Allow-Headers': 'authorization, content-type', 'Access-Control-Allow-Methods': 'POST, OPTIONS' };
  await page.route('https://api.openai.com/**', async r => {
    if (r.request().method() === 'OPTIONS') { await r.fulfill({ status: 204, headers: cors }); return; }
    await r.fulfill({ status: 201, headers: { ...cors, 'Content-Type': 'application/sdp' }, body: 'v=0 e2e-answer' });
  });
  const beacons: string[] = [];
  page.on('request', r => { if (r.url().includes('/api/client-debug')) beacons.push(r.postData() || ''); });
  const phone = (page.viewportSize()?.width || 1280) <= 600;
  try {
    await openConverse(page, worker);
    await page.locator('#vx-call').click();
    await page.waitForFunction(() => (window as any).__dc?.readyState === 'open', null, { timeout: 10_000 });
    const plays = await page.evaluate(() => (window as any).__plays);
    expect(plays[0], 'the voice element is played inside the Start tap, on the page').toMatchObject({ live: false, gesture: true, inDom: true, el: 'AUDIO' });
    expect(plays.some((p: any) => p.live), 'the worker\'s voice is played when it arrives').toBe(true);
    // The phone held it back: the owner is told to tap, and the tap plays it.
    if (phone) await page.locator('#vx-log-btn').click();
    await expect(page.locator('#vx-log')).toContainText('Tap anywhere to hear it');
    await expect.poll(() => beacons.some(b => b.includes('converse_remote_audio_blocked'))).toBe(true);
    await page.evaluate(() => { (window as any).__blockPlay = false; });
    const before = (await page.evaluate(() => (window as any).__plays)).length;
    await page.locator('#vx-log').click();
    await expect.poll(() => page.evaluate(n => (window as any).__plays.slice(n).some((p: any) => p.live), before)).toBe(true);
    await expect.poll(() => beacons.some(b => b.includes('converse_remote_audio_resumed'))).toBe(true);
    // Ending the call takes the element off the page.
    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');
    await expect(page.locator('body > audio[hidden]')).toHaveCount(0);
  } finally {
    await cleanup();
  }
});

// Owner, 2026-12-23: "converse does not work at all on mobile". The phone app's
// call reached OpenAI, which had no credits left, and the page went no further.
test('Converse: with no OpenAI credits the call carries on with the free voice, on a device with no speech recognition', async ({ page, request }, testInfo) => {
  test.setTimeout(90_000);
  const { worker, cleanup } = await boot(page, request, testInfo, 'nocred');
  // The iPhone app: its own call bridge, and no speech recognition in the page.
  // Speech is a tone the test turns on and off.
  const asApp = () => {
    const w = window as any;
    delete w.SpeechRecognition; delete w.webkitSpeechRecognition;
    w.__native = [];
    w.webkit = Object.assign(w.webkit || {}, { messageHandlers: Object.assign((w.webkit || {}).messageHandlers || {}, { amuxConverse: { postMessage: (m: any) => w.__native.push(m) } }) });
    // On the prototype: Safari can drop a property set on navigator.mediaDevices itself.
    MediaDevices.prototype.getUserMedia = async () => {
      const ctx = new AudioContext(), osc = ctx.createOscillator(), gain = ctx.createGain(), dest = ctx.createMediaStreamDestination();
      osc.frequency.value = 220; gain.gain.value = 0; osc.connect(gain); gain.connect(dest); osc.start();
      w.__talk = (on: boolean) => { gain.gain.value = on ? 0.4 : 0; };
      return dest.stream;
    };
    delete (navigator.mediaDevices as any).getUserMedia;
    // Playwright cannot read a Blob body in Safari, so the page keeps each clip it sends.
    w.__clips = [];
    const send = w.fetch;
    w.fetch = async (u: any, o: any) => {
      if (String(u).includes('/api/dictate?') && o && o.body) w.__clips.push(Array.from(new Uint8Array(await new Response(o.body).arrayBuffer())));
      return send(u, o);
    };
  };
  await page.evaluate(asApp);
  const chat = chatStub(page, worker, { reply: () => [REPLY_A, REPLY_B] });
  await chat.install();
  await page.route('**/api/converse/config**', async r => {
    const d = await (await r.fetch()).json();
    d.engines.find((e: any) => e.id === 'openai').available = true;
    await r.fulfill({ json: d });
  });
  const clips: { url: string }[] = [];
  await page.route('**/api/dictate?**', async r => {
    clips.push({ url: r.request().url() });
    await r.fulfill({ json: { id: 900000 + clips.length, text: clips.length === 1 ? 'what are you working on' : 'and what is next' } });
  });
  const dropped: string[] = [];
  await page.route('**/api/dictation/history/9*', async r => { dropped.push(r.request().method()); await r.fulfill({ json: { ok: true } }); });
  const say = async () => {
    await page.evaluate(() => (window as any).__talk(true)); await page.waitForTimeout(900);
    await page.evaluate(() => (window as any).__talk(false));
  };
  try {
    const panel = await openConverse(page, worker);
    // The menu is empty until /api/converse/config answers, and that answer sets
    // the choice from the saved one, so wait for it and choose as a person does.
    await expect(page.locator('#vx-engine option[value="openai"]:not([disabled])')).toHaveCount(1);
    await page.evaluate(() => { const s = document.getElementById('vx-engine') as HTMLSelectElement; s.value = 'openai'; s.dispatchEvent(new Event('change')); });
    await page.locator('#vx-call').click();
    await expect.poll(() => page.evaluate(() => (window as any).__native.map((m: any) => m.op))).toEqual(['start']);
    // What OpenAI answered on the owner's phone.
    await page.evaluate(() => (window as any)._nativeConverseStatus({ active: true, state: 'Reconnecting', turns: [],
      error: 'You have no credits remaining. Add credits to continue using the API at https://platform.openai.com/settings/organization/billing/.' }));
    await expect(panel).toContainText('this call uses the free voice');
    await expect(page.locator('#vx-log'), 'the log says it once').not.toContainText('OpenAI is out of credits');
    await expect.poll(() => page.evaluate(() => (window as any).__native.map((m: any) => m.op))).toEqual(['start', 'stop']);
    await expect(page.locator('#vx-call-lbl'), 'the same call goes on').toHaveText('End');
    await page.waitForFunction(() => typeof (window as any).__talk === 'function');
    await page.waitForTimeout(500);

    // Speak, stop, and the words reach the worker's chat; the answer is spoken.
    await say();
    await expect.poll(() => clips.length, { timeout: 10_000 }).toBe(1);
    const wav = Buffer.from(await page.evaluate(() => (window as any).__clips[0]));
    expect(wav.subarray(0, 4).toString()).toBe('RIFF');
    const secs = (wav.length - 44) / 32000;
    expect(secs, 'the clip holds what was said, with a little before it').toBeGreaterThan(0.9);
    expect(secs).toBeLessThan(4);
    await expect.poll(() => chat.state.sends.some(s => s.includes('what are you working on'))).toBe(true);
    await expect.poll(() => page.evaluate(() => (window as any).__spoken.join(' ')), { timeout: 15_000 }).toContain(REPLY_B.trim().slice(0, 20));
    await expect.poll(() => dropped, 'the clip leaves no second row in Dictation history').toEqual(['DELETE']);
    expect(chat.state.terminal, 'the worker is never interrupted').toBe(0);

    // Silence sends nothing, and End lets go.
    await page.waitForTimeout(1500);
    expect(clips.length).toBe(1);
    await page.locator('#vx-call').click();
    await expect(page.locator('#vx-call-lbl')).toHaveText('Start');

    // The next call does not go back to an account known to be empty.
    await page.locator('#vx-call').click();
    await page.waitForTimeout(800);
    expect(await page.evaluate(() => (window as any).__native.map((m: any) => m.op)), 'no second try at OpenAI').toEqual(['start', 'stop']);
    await say();
    await expect.poll(() => clips.length, { timeout: 10_000 }).toBe(2);
    await expect.poll(() => chat.state.sends.some(s => s.includes('and what is next'))).toBe(true);
    await page.locator('#vx-call').click();
  } finally {
    await cleanup();
  }
});
