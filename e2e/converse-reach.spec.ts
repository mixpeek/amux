// The owner, 2026-12-18: "converse in worker is still buggy ... test urself that it can access
// everything a worker can it can open sidecar review peek outputs everything".
// Every call below goes through POST /api/converse/{worker}/tool, the route a voice call uses, with
// nothing stubbed. The live-terminal half needs AMUX_E2E_TMUX_SPAWN=1 (a private tmux server).
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('the voice reads every part of its worker, and opens, types to, reads and stops a sidecar', async ({ page }, info) => {
  test.setTimeout(480_000);
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = 'cvr-' + Date.now().toString(36) + info.project.name[0];
  const w = encodeURIComponent(name);
  expect((await page.request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp' } })).status()).toBe(201);
  const conversation_id = 'cv-' + Math.random().toString(16).slice(2, 12);
  let n = 0;
  const say = async (tool: string, args: any = {}) => {
    const r = await page.request.post(`/api/converse/${w}/tool`, { headers: auth, timeout: 90_000,
      data: { name: tool, arguments: JSON.stringify(args), call_id: `c${++n}`, conversation_id } });
    expect(r.status(), `${tool} answers`).toBe(200);
    return r.json();
  };
  try {
    // The worker itself.
    expect((await say('worker_status')).ok).toBe(true);
    const own = await say('read_terminal', { lines: 40 });
    expect(own.ok, own.output).toBe(true);
    expect(own.output, 'no colour codes are read out').not.toContain('\\u001b');

    // What each tab of the worker view shows, read as the worker.
    const reads = {
      messages: `/api/history?session=${w}`, steering: `/api/sessions/${w}/steer`, outputs: `/api/sessions/${w}/artifacts`,
      'files written': `/api/sessions/${w}/files-written`, tasks: `/api/sessions/${w}/tasks`, memory: `/api/sessions/${w}/memory`,
      schedules: `/api/schedules?session=${w}`, outbound: `/api/outbound?session=${w}`, instructions: `/api/sessions/${w}/instructions`,
      'worker info': `/api/sessions/${w}/info`, peek: `/api/sessions/${w}/peek?lines=80`, stats: `/api/sessions/${w}/stats`,
      log: `/api/sessions/${w}/log`, transcripts: `/api/sessions/${w}/transcripts`, 'last reply': `/api/sessions/${w}/last-message`,
      git: `/api/sessions/${w}/git`, sidecars: `/api/sessions/${w}/sidecars`, files: '/api/ls?path=/tmp', apps: '/api/pages',
    };
    // A test server starts a worker's terminal only when the run asks for it
    // (AMUX_E2E_TMUX_SPAWN=1, a private tmux server), as the land gate does not.
    // Without one there is no log file to read, so that read is left out and said.
    const spawns = process.env.AMUX_E2E_TMUX_SPAWN === '1';
    if (!spawns) {
      delete (reads as any).log;
      console.log('[converse-reach] tmux spawns are off for this server: the worker log read and the live-terminal half are not run (set AMUX_E2E_TMUX_SPAWN=1)');
    } else {
      // A worker's log file appears a moment after it starts. On a busy machine its
      // shell setup can time out (up to 55 s seen), which leaves it stopped with no
      // log: one that is still down after a minute is started again.
      let downSince = Date.now();
      await expect.poll(async () => {
        const log = (await page.request.get(reads.log, { headers: auth })).status();
        if (log !== 200 && Date.now() - downSince > 60_000) {
          const me = await (await page.request.get(`/api/sessions/${w}`, { headers: auth })).json();
          if (!me.running) await page.request.post(`/api/sessions/${w}/start`, { headers: auth, timeout: 90_000 });
          downSince = Date.now();
        }
        return log;
      }, { timeout: 240_000, intervals: [1000, 3000] }).toBe(200);
    }
    const refused: string[] = [];
    for (const [what, path] of Object.entries(reads)) {
      const r = await say('amux_call', { method: 'GET', path });
      if (!r.ok) refused.push(`${what} ${path}: ${r.status} ${r.code} ${r.output.slice(0, 160)}`);
    }
    expect(refused, 'every read the worker has, the voice has').toEqual([]);

    // A result too long for voice is read on.
    const long = await say('amux_discover', {});
    expect(long.truncated, 'the route list is longer than one spoken part').toBe(true);
    expect(long.output).toContain('read_more part 2');
    const next = await say('read_more', {});
    expect(next.ok, next.output).toBe(true);
    expect(next.output).toContain('part 2');
    expect(next.output.slice(0, 80)).not.toBe(long.output.slice(0, 80));

    // Sidecars.
    expect((await say('worker_sidecar', { action: 'read' })).output, 'none yet, and it says so').toContain('open one first');
    const opened = await say('worker_sidecar', { action: 'open', name: 'Review' });
    expect(opened.ok, opened.output).toBe(true);
    let row: any;
    await expect.poll(async () => {
      row = JSON.parse((await say('worker_sidecar', { action: 'list' })).output).sidecars[0];
      return row.state;
    }, { timeout: 120_000 }).not.toBe('starting');
    expect(row.name).toBe('Review');
    // The Sidecars tab shows the one the voice opened.
    const tab = await (await page.request.get(`/api/sessions/${w}/sidecars`, { headers: auth })).json();
    expect(tab.sidecars.map((s: any) => s.name)).toEqual(['Review']);
    const wrong = await say('worker_sidecar', { action: 'read', name: 'nothing like it' });
    expect(wrong.ok).toBe(false);
    expect(wrong.output, 'a name that fits nothing is answered with the choices').toContain('Review');
    if (process.env.AMUX_E2E_TMUX_SPAWN === '1') {
      expect(row.state, 'spawns are on, so its terminal runs').toBe('running');
      await expect.poll(async () => (await say('worker_sidecar', { action: 'read', name: 'review' })).output, { timeout: 90_000 })
        .toMatch(/\[sidecar Review, running\][\s\S]*(Claude|Welcome|log ?in|Sign in|theme)/i);
      expect((await say('worker_sidecar', { action: 'keys', name: 'review', keys: 'Down' })).ok).toBe(true);
      expect((await say('worker_sidecar', { action: 'keys', name: 'review', keys: 'C-z' })).ok, 'only the terminal keys').toBe(false);
      const sent = await say('worker_sidecar', { action: 'send', name: 'review', text: 'look at the last change' });
      expect(sent.ok, sent.output).toBe(true);
      // Opened with its task in one call: typed once its prompt is drawn.
      const tasked = await say('worker_sidecar', { action: 'open', name: 'Checks', text: 'run the checks' });
      expect(tasked.ok, tasked.output).toBe(true);
      expect(tasked.output).toContain('"sent":true');
      const unclear = await say('worker_sidecar', { action: 'stop' });
      expect(unclear.ok, 'two sidecars and no name').toBe(false);
      expect(unclear.output).toContain('Checks');
      expect((await say('worker_sidecar', { action: 'stop', name: 'checks' })).ok).toBe(true);
      await expect.poll(async () => (await say('worker_sidecar', { action: 'read', name: 'checks' })).output).toContain('its last screen');
    }
  } finally {
    await cleanup('stop the sidecars', async () => {
      const list = await (await page.request.get(`/api/sessions/${w}/sidecars`, { headers: auth })).json();
      for (const s of list.sidecars || []) await page.request.delete(`/api/sessions/${w}/sidecars/${s.id}`, { headers: auth });
    });
    await cleanup('delete the worker', async () => {
      const ui = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
      await page.request.post(`/api/sessions/${w}/delete`, { headers: { ...auth, 'X-Amux-UI-Token': ui }, data: {} });
    });
  }
});
