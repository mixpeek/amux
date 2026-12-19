import { test, expect } from './fixtures';
import { cleanup } from './teardown';

// Sidecars (owner, 2026-12-15): named terminals beside a worker, an accordion in its Sidecars tab.
// Each runs the worker's CLI in its folder on its own conversation and receives nothing. This drives
// the shipped tab against a real tmux pane: make one with a name, see its live terminal (the worker's
// own terminal and composer, in the accordion), press keys and type, rename it, stop it (its history stays), start it again, refuse another worker, delete it.
test('a worker\'s sidecars: named live terminals in an accordion, with history, that receive nothing', async ({ page }, info) => {
  test.setTimeout(180_000);
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = 'sc-' + Date.now().toString(36);
  const created = await page.request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp' } });
  expect(created.status()).toBe(201);
  const api = (p: string) => `/api/sessions/${name}/sidecars${p}`;
  try {
    await page.reload();
    await page.waitForFunction(n => typeof (window as any).openPeek === 'function'
      && (globalThis as any).eval('typeof sessions') !== 'undefined'
      && (globalThis as any).eval('sessions').some((s: any) => s.name === n), name, { timeout: 20000 });
    await page.evaluate(n => (window as any).openPeek(n), name);
    await page.evaluate(() => (window as any).setPeekTab('sidecars'));
    const panel = page.locator('#peek-sidecars-panel');
    await expect(panel).toBeVisible();
    await expect(panel.locator('.pages-empty-box')).toContainText('No sidecars yet');

    // New sidecar, named.
    await panel.getByRole('button', { name: 'New sidecar' }).click();
    await page.locator('#modal-backdrop.open input, .modal-overlay.active input').first().fill('review');
    await page.locator('#modal-backdrop.open #modal-btns button.primary, .modal-overlay.active button.primary').first().click();
    const item = panel.locator('.sc-item', { hasText: 'review' });
    await expect(item).toHaveCount(1, { timeout: 30000 });
    // THE OWNER'S REPORT (2026-12-16): six "reranker-q" sidecars from one
    // intent, five never started. The create answered only after the terminal
    // was up (minutes on a busy box), so the press looked dead and was
    // repeated. It answers at once now, the row says it is starting, and the
    // same name again within moments is the same sidecar.
    const again = await page.request.post(api(''), { headers: auth, data: { name: 'review' } });
    expect((await again.json()).existing, 'the same name again at once is the same sidecar').toBe(true);
    await expect(item).toHaveCount(1);
    await expect(item.locator('.sc-meta')).not.toContainText('stopped', { timeout: 60000 });
    // A test server refuses to start tmux sessions unless the run asks for it (serve-head.sh,
    // AMUX_E2E_TMUX_SPAWN=1, on a private tmux server). Without it, everything that needs no live
    // pane is still checked: the tab, the named row, rename, the refusal of another worker, delete.
    // The terminal starts in the background now: wait for the start to end
    // (running, or stopped with its reason) before deciding.
    let first: any = null;
    await expect.poll(async () => {
      first = await (await page.request.get(api(''), { headers: auth })).json();
      return first.sidecars.some((s: any) => s.starting);
    }, { timeout: 120_000 }).toBe(false);
    const live = first.sidecars.some((s: any) => s.running === true);
    if (!live) console.log('[sidecars spec] tmux spawns are off for this server: the live-terminal half is not run (set AMUX_E2E_TMUX_SPAWN=1)');
    if (live) {
    await expect(item).toHaveJSProperty('open', true);
    const term = item.locator('.sc-term');
    // Its own live terminal: the CLI drew something into it.
    await expect(term).not.toBeEmpty({ timeout: 60000 });
    await expect(term).not.toContainText('Starting', { timeout: 60000 });
    // The worker's CLI itself is running in it (Claude Code's own screen: sign-in or welcome in a
    // credential-free test home), not only the startup shell.
    await expect(term).toContainText(/Claude|Welcome|log ?in|Sign in|theme/i, { timeout: 90000 });
    await page.screenshot({ path: info.outputPath('sidecar-open.png') });
    const listed = await (await page.request.get(api(''), { headers: auth })).json();
    const scLive = listed.sidecars.find((s: any) => s.name === 'review');
    expect(scLive.running, 'its pane runs').toBe(true);
    expect(listed.sidecars).toHaveLength(1);

    // It is not a worker: the fleet does not list it.
    const fleet = await (await page.request.get('/api/sessions', { headers: auth })).json();
    const names = (Array.isArray(fleet) ? fleet : fleet.sessions || []).map((s: any) => s.name);
    expect(names.some((n: string) => n.includes('@sc-')), 'a sidecar is never in the fleet').toBe(false);

    // The same terminal as the worker's: painted in an .overlay-body by the same pipeline.
    await expect(term).toHaveClass(/overlay-body/);
    // Keys and typing reach its pane, through the worker view's own composer.
    const keys = await page.request.post(api(`/${scLive.id}/keys`), { headers: auth, data: { keys: ['Escape'] } });
    expect(keys.status()).toBe(200);
    expect((await page.request.post(api(`/${scLive.id}/keys`), { headers: auth, data: { keys: ['C-z'] } })).status(), 'only the terminal keys').toBe(400);
    const composer = item.locator('#peek-cmd-input');
    await composer.fill('hello from the sidecar spec');
    // As in the worker's terminal: Enter is a new line, Ctrl+Enter sends.
    await composer.press('Control+Enter');
    await expect(composer).toHaveValue('', { timeout: 15000 });

    }
    const sc = first.sidecars.find((s: any) => s.name === 'review');
    // Opened (a sidecar with no pane does not open by itself), it takes the composer.
    if (!(await item.evaluate((d: any) => d.open))) await item.locator('summary .sc-name').click();
    // The worker view's composer (dictation, chips and keys, history) is the one inside the open
    // sidecar, and goes back under the worker's terminal on another tab.
    await expect(item.locator('#peek-cmd-row')).toBeVisible();
    await expect(item.locator('#peek-cmd-row [onclick*="_dictOpenPopup"]')).toHaveCount(1);
    expect(await page.evaluate('_peekComposerTarget()'), 'it types to the sidecar').toBe(`${name}@sc-${sc.id}`);
    await page.evaluate(() => (window as any).setPeekTab('terminal'));
    await expect(page.locator('#peek-terminal-panel #peek-cmd-row')).toHaveCount(1);
    expect(await page.evaluate('_peekComposerTarget()'), 'back on the worker').toBe(name);
    await page.evaluate(() => (window as any).setPeekTab('sidecars'));
    await expect(item.locator('#peek-cmd-row')).toBeVisible();
    // The sidecar answers as a session: the routes the composer and terminal keys use.
    const key = encodeURIComponent(`${name}@sc-${sc.id}`);
    expect((await page.request.get(`/api/sessions/${key}/peek`, { headers: auth })).status()).toBe(200);
    expect((await page.request.post(`/api/sessions/${key}/keys`, { headers: auth, data: { keys: 'C-z' } })).status(), 'one key as a string, still only the terminal keys').toBe(400);
    expect((await page.request.post(`/api/sessions/${key}/steer`, { headers: auth, data: { text: 'x' } })).status(), 'not a worker').toBe(404);

    // Another worker cannot drive it; the worker itself can.
    const other = await page.request.get(api(''), { headers: { ...auth, 'X-Amux-Session': 'someone-else' } });
    expect(other.status()).toBe(403);
    expect((await page.request.get(api(''), { headers: { ...auth, 'X-Amux-Session': name } })).status()).toBe(200);

    // Rename.
    await item.locator('.sc-actions .pub-more').click();
    await page.locator('#pub-menu [data-act="rename"]').click();
    await page.locator('#modal-backdrop.open input, .modal-overlay.active input').first().fill('tests');
    await page.locator('#modal-backdrop.open #modal-btns button.primary, .modal-overlay.active button.primary').first().click();
    const renamed = panel.locator('.sc-item', { hasText: 'tests' });
    await expect(renamed).toHaveCount(1, { timeout: 20000 });

    if (live) {
    // Stop: its history stays readable; Start brings the pane back.
    await renamed.getByRole('button', { name: 'Stop' }).click();
    await expect(renamed.getByRole('button', { name: 'Start' })).toBeVisible({ timeout: 15000 });
    const hist = await (await page.request.get(api(`/${sc.id}/peek`), { headers: auth })).json();
    expect(hist.running).toBe(false);
    expect(hist.from).toBe('history');
    expect(String(hist.output).length, 'the stopped sidecar keeps what it showed').toBeGreaterThan(0);
    await renamed.getByRole('button', { name: 'Start' }).click();
    await expect(renamed.getByRole('button', { name: 'Stop' })).toBeVisible({ timeout: 30000 });
    }

    // Collapse and expand: an accordion.
    const was = await renamed.evaluate((d: any) => d.open);
    await renamed.locator('summary .sc-name').click();
    await expect(renamed).toHaveJSProperty('open', !was);
    await renamed.locator('summary .sc-name').click();
    await expect(renamed).toHaveJSProperty('open', was);
    if (!was) await renamed.locator('summary .sc-name').click();
    await expect(renamed).toHaveJSProperty('open', true);

    // A phone: 44 px targets, the composer inside, no sideways page.
    await page.setViewportSize({ width: 375, height: 812 });
    await expect(renamed.locator('.sc-term')).toBeVisible();
    await expect(renamed.locator('#peek-cmd-row')).toBeVisible();
    for (const b of await renamed.locator('.sc-actions .btn').all()) expect((await b.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
    await page.setViewportSize({ width: 1280, height: 800 });

    // Delete: asks first, then the sidecar and its history are gone.
    await renamed.locator('.sc-actions .pub-more').click();
    await page.locator('#pub-menu [data-act="delete"]').click();
    await page.locator('#modal-backdrop.open #modal-btns button', { hasText: 'Delete' }).click();
    await expect(panel.locator('.sc-item')).toHaveCount(0, { timeout: 15000 });
    expect((await (await page.request.get(api(''), { headers: auth })).json()).sidecars).toHaveLength(0);
  } finally {
    await cleanup('delete the test worker', () => page.request.delete(`/api/sessions/${name}`, { headers: auth }), info);
  }
});

// Search and delete (owner, MSG-155286: "make them searchable ... and
// deletable"). The list is served here, so it needs no terminal; the server's
// half (what a search reads, what a delete removes, across a restart) is
// e2e/chaos/messages-beside-restart.mjs.
test('sidecars: search by content, select several, delete after one question', async ({ page }, info) => {
  const W = 'sc-fixture';
  let list = [['a1b2c1', 'review'], ['a1b2c2', 'tests'], ['a1b2c3', 'notes'], ['a1b2c4', 'deploy check']]
    .map(([id, name]) => ({ id, name, created: 1797000000, provider: 'claude', running: false, has_history: true }));
  const deleted: string[] = [], asked: string[] = [];
  await page.route(/\/api\/sessions(\?.*)?$/, r => r.request().method() === 'GET'
    ? r.fulfill({ json: [{ name: W, dir: '/tmp', running: true, status: 'idle' }] }) : r.fallback());
  await page.route(/\/api\/sessions\/sc-fixture\/sidecars/, r => {
    const u = new URL(r.request().url()), id = u.pathname.split('/')[5];
    if (r.request().method() === 'DELETE') {
      if (id === 'a1b2c2' && !deleted.includes('refused')) { deleted.push('refused'); return r.fulfill({ status: 502, json: { error: 'its terminal did not stop, so it was kept; try again' } }); }
      deleted.push(id); list = list.filter(s => s.id !== id);
      return r.fulfill({ json: { ok: true } });
    }
    if (id) return r.fulfill({ json: { ok: true, running: false, from: 'history', output: 'old screen' } });
    const q = u.searchParams.get('q') || ''; asked.push(q);
    const hit: any = { queue: ['tests', { in: 'terminal', text: 'the queue is stuck' }], gamma: ['notes', { in: 'message', text: 'compare gamma rates' }] }[q];
    return r.fulfill({ json: { ok: true, measured: true, n_considered: list.length, converse: null,
      sidecars: !q ? list : hit ? list.filter(s => s.name === hit[0]).map(s => ({ ...s, match: hit[1] })) : [] } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && (0, eval)('sessions').length === 1);
  await page.evaluate(n => { (window as any).openPeek(n); (window as any).setPeekTab('sidecars'); }, W);
  const panel = page.locator('#peek-sidecars-panel');
  const rows = panel.locator('.sc-item');
  await expect(rows).toHaveCount(4);
  const phone = page.viewportSize()!.width <= 600;
  // One row of controls, in both of its states.
  const oneRow = async () => {
    const bars = await panel.locator('.sc-head:visible').all();
    expect(bars).toHaveLength(1);
    if (!phone) return;
    expect((await bars[0].boundingBox())!.height).toBeLessThanOrEqual(56);
    for (const b of await bars[0].locator('button:visible, input:visible').all()) expect((await b.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
  };
  await oneRow();
  await page.screenshot({ path: info.outputPath('sidecars-list.png') });

  const box = panel.getByRole('searchbox');
  await box.fill('queue');
  await expect(rows).toHaveCount(1);
  await expect(panel.locator('.sc-match')).toContainText('Terminal: the queue is stuck');
  await expect(page.locator('#peek-tab-sidecars-count'), 'a search narrows the list, not the count').toHaveText('4');
  await page.screenshot({ path: info.outputPath('sidecars-search.png') });
  await box.fill('gamma');
  await expect(panel.locator('.sc-match')).toContainText('Message: compare gamma rates');
  await page.evaluate(() => (window as any)._scLoad());   // a refresh keeps the search
  await expect(rows).toHaveCount(1);
  await box.fill('nowhere');
  await expect(panel.locator('.pages-empty-box')).toContainText('No sidecar matches');
  await box.fill('');
  await expect(rows).toHaveCount(4);
  expect(asked).toEqual(expect.arrayContaining(['queue', 'gamma', 'nowhere', '']));

  // Select: the bar takes the search row's place; nothing to delete yet.
  await panel.getByRole('button', { name: 'Select', exact: true }).click();
  await oneRow();
  const del = page.locator('#sc-seldelete');
  await expect(del).toBeDisabled();
  for (const n of ['review', 'tests']) await panel.getByRole('checkbox', { name: 'Select ' + n }).check();
  await page.evaluate(() => (window as any)._scLoad());   // nor does a refresh lose the selection
  await expect(panel.getByRole('checkbox', { name: 'Select tests' })).toBeChecked();
  await expect(page.locator('#sc-selcount')).toHaveText('2 selected');
  await expect(rows.first()).toHaveJSProperty('open', false);
  // A range measures the text itself; an ellipsis can hide under a rounded scrollWidth.
  expect(await rows.first().locator('.sc-name').evaluate(e => { const r = document.createRange(); r.selectNodeContents(e);
    return r.getBoundingClientRect().width <= e.getBoundingClientRect().width + 0.01; }), 'the name being picked is readable').toBe(true);
  await page.screenshot({ path: info.outputPath('sidecars-select.png') });
  await del.click();
  const ask = page.locator('#modal-backdrop.open');
  await expect(ask).toContainText('Delete 2 sidecars (review, tests)?');
  await expect(ask).toContainText('Their terminals stop, and the sidecars and their saved screens are removed.');
  await expect(ask).toContainText('sc-fixture and its own conversation are not touched. What you sent stays in its Messages.');
  await page.screenshot({ path: info.outputPath('sidecars-confirm.png') });
  await ask.getByRole('button', { name: 'Cancel' }).click();
  expect(deleted, 'Cancel deletes nothing').toEqual([]);
  await del.click();
  await ask.getByRole('button', { name: 'Delete' }).click();
  // One was refused: it stays, still selected, and the toast says why.
  await expect(page.locator('#toast')).toContainText('Deleted 1 sidecar; 1 not deleted: its terminal did not stop');
  await expect(rows).toHaveCount(3);
  await expect(page.locator('#sc-selcount')).toHaveText('1 selected');
  await del.click();
  await ask.getByRole('button', { name: 'Delete' }).click();
  await expect(rows).toHaveCount(2);
  expect(deleted).toEqual(['a1b2c1', 'refused', 'a1b2c2']);
  await expect(panel.getByRole('searchbox'), 'done: the search row is back').toBeVisible();

  // One, from its own menu.
  await rows.filter({ hasText: 'notes' }).locator('.pub-more').click();
  await page.locator('#pub-menu [data-act="delete"]').click();
  await expect(ask).toContainText('Delete notes?');
  await ask.getByRole('button', { name: 'Delete' }).click();
  await expect(rows).toHaveCount(1);
});

test('Messages names where a message beside the worker was sent, and shows it once', async ({ page }, info) => {
  const W = 'sc-fixture', t = Date.now() - 60000;
  const rows = [
    { id: 11, text: 'why is the queue stuck', type: 'sidecar', client_meta: { sidecar: 'review', sidecar_id: 'a1b2c1' } },
    { id: 12, text: 'how is the deploy', type: 'converse', client_meta: { converse: 'cv-1' } },
    { id: 13, text: 'is the page public', type: 'chat' },
  ].map((r, i) => ({ session: W, ts: t + i * 1000, origin: '', kind: 'chat', sender: 'owner', delivery: 'direct', ...r }));
  await page.route(/\/api\/sessions(\?.*)?$/, r => r.request().method() === 'GET'
    ? r.fulfill({ json: [{ name: W, dir: '/tmp', running: true, status: 'idle' }] }) : r.fallback());
  await page.route(/\/api\/history\?/, r => r.request().url().includes('counts=1')
    ? r.fulfill({ json: { all: 3, chat: 3 } }) : r.fulfill({ json: [...rows].reverse(), headers: { 'x-amux-total': '3' } }));
  // This device's own copies, as the composer leaves them: keyed by the lane.
  await page.addInitScript(([w, at]) => localStorage.setItem('amux_cmd_history', JSON.stringify([
    { text: 'why is the queue stuck', type: 'direct', session: w + '@sc-a1b2c1', time: at },
    { text: 'is the page public', type: 'direct', session: w + '@chat', time: at + 2000 }])), [W, t] as const);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && (0, eval)('sessions').length === 1);
  await page.evaluate(n => { (window as any).openPeek(n); (window as any).setPeekTab('messages'); (window as any)._peekMsgSetFilter('all'); }, W);
  const list = page.locator('#peek-messages-panel [data-msg-key]');
  await expect(list).toHaveCount(3);
  await expect(list.filter({ hasText: 'queue stuck' })).toContainText('Sidecar \u00b7 review');
  await expect(list.filter({ hasText: 'deploy' })).toContainText('Converse');
  await expect(list.filter({ hasText: 'page public' })).toContainText('Chat');
  await page.screenshot({ path: info.outputPath('messages-beside.png') });
  // The fleet-wide copy holds each once as well, and Up in a sidecar recalls what went to it.
  expect(await page.evaluate(() => (0, eval)('_cmdHistory').filter((e: any) => e.text === 'why is the queue stuck').length)).toBe(1);
  expect(await page.evaluate(w => (window as any)._cmdRecallBuild(w + '@sc-a1b2c1'), W)).toEqual(['why is the queue stuck']);
  expect(await page.evaluate(w => (window as any)._cmdRecallBuild(w + '@chat'), W)).toEqual(['is the page public']);
  expect(await page.evaluate(w => (window as any)._cmdRecallBuild(w), W), 'the worker\'s own recall is unchanged').toEqual([]);
});

// Owner, 2026-12-18, on a screenshot of Converse's sidecar: "sidecars should be terminal sidecars",
// and the answer "should be a link to the local notebook file". It was a plain list: no links, long
// paths cut at the edge, nothing to type in.
test('Converse\'s sidecar is a terminal: the same painting, links that open, and the composer', async ({ page }, info) => {
  const W = 'sc-fixture', FILE = '/Users/owner/Learn/Audio/Stoic philosophy/notebook.md';
  const sent: any[] = [], pressed: string[] = [], opened: string[] = [];
  let busy = false;
  const messages: any[] = [
    { role: 'user', text: '[08:20 PM] make me a notebook on Heraclitus' },
    { role: 'assistant', tools: ['Bash'], tool_calls: [{ id: 't1', name: 'Bash', args: '{"command":"gnb create Heraclitus"}', result: 'one\ntwo\nthree\nfour\nfive', done: true }],
      text: 'Your **notebook** is ready:\n\n' + FILE + '\n\nThe guide is [here](/Users/owner/Learn/Audio/Stoic%20philosophy/Companion%20dialogue.md), and `/Users/owner/Learn/Audio/Heraclitus/prompt-01.txt` is the prompt.\n' + 'a-long-unbroken-token'.repeat(12) },
  ];
  await page.route(/\/api\/sessions(\?.*)?$/, r => r.request().method() === 'GET'
    ? r.fulfill({ json: [{ name: W, dir: '/tmp', running: true, status: 'idle', provider: 'claude' }] }) : r.fallback());
  await page.route(/\/api\/sessions\/sc-fixture\/sidecars/, r => {
    const id = new URL(r.request().url()).pathname.split('/')[5];
    return r.fulfill({ json: id ? { ok: true, running: true, from: 'live', output: 'review screen' }
      : { ok: true, measured: true, n_considered: 1, converse: { key: W + '@converse', name: 'Converse', open: true },
        sidecars: [{ id: 'a1b2c1', name: 'review', created: 1797000000, provider: 'claude', running: true }] } });
  });
  await page.route(/\/api\/sessions\/sc-fixture(@|%40)converse\//, r => {
    const path = new URL(r.request().url()).pathname;
    if (path.endsWith('/chat/interrupt')) { pressed.push('interrupt'); busy = false; return r.fulfill({ json: { ok: true, interrupted: true } }); }
    if (path.endsWith('/send') && r.request().method() === 'POST') {
      const b = r.request().postDataJSON(); sent.push(b); busy = true;
      messages.push({ role: 'user', text: b.text });
      return r.fulfill({ json: { ok: true, msg_id: b.msg_id, submitted: true, submission: 'confirmed' } });
    }
    if (path.endsWith('/chat')) return r.fulfill({ json: { messages, busy, queue: [], streaming: busy ? { text: 'Reading the sou', tools: [] } : null } });
    return r.fulfill({ status: 404, json: { error: 'not a lane route: ' + path } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && (0, eval)('sessions').length === 1);
  await page.evaluate(n => { (window as any).openPeek(n); (window as any).setPeekTab('sidecars'); }, W);
  const row = page.locator('#peek-sidecars-panel .sc-converse'), term = row.locator('#sc-term-converse');
  await row.locator('summary .sc-name').click();
  await expect(term).toContainText('make me a notebook on Heraclitus');
  // The terminal's own component and its words: prompt, call, start of the result, answer.
  await expect(term).toHaveClass(/overlay-body/);
  await expect(term).toContainText('Bash(gnb create Heraclitus)');
  await expect(term).toContainText('+2 lines');
  await expect(term).not.toContainText('four');
  await expect(term).not.toContainText('08:20 PM');
  await expect(term).not.toContainText('**');
  await expect(term.locator('[data-msg-kind="unknown"]'), 'who asked is never unknown here').toHaveCount(0);
  // The local file is one link, spaces and all; so is a link with other words on it.
  const link = term.locator(`[data-path="${FILE}"]`).first();
  await expect(link).toHaveText(FILE);
  await expect(term.locator('[data-path$="Stoic philosophy/Companion dialogue.md"]')).toHaveText('here');
  await expect(term.locator('[data-path="/Users/owner/Learn/Audio/Heraclitus/prompt-01.txt"]')).toHaveCount(1);
  expect(await term.locator('[data-path$="Audio/Stoic"], [data-path="philosophy/notebook.md"]').count(), 'no half links').toBe(0);
  await page.evaluate(() => { (window as any).__opened = []; (window as any)._openLinkedPath = (a: any, e: any) => { e?.preventDefault?.(); (window as any).__opened.push(a.dataset.path); }; });
  await link.click();
  opened.push(...await page.evaluate(() => (window as any).__opened));
  expect(opened).toEqual([FILE]);
  // Nothing is cut off: the long token wraps inside the terminal.
  expect(await term.evaluate(e => e.scrollWidth <= e.clientWidth + 1), 'no sideways scroll').toBe(true);
  await page.screenshot({ path: info.outputPath('converse-terminal.png') });

  // The worker view's own composer types to it, and Esc stops the reply.
  await expect(row.locator('#peek-cmd-row')).toBeVisible();
  await expect.poll(() => page.evaluate('_peekComposerTarget()')).toBe(W + '@converse');
  await page.locator('#peek-cmd-input').fill('what is fragment 53');
  await page.locator('#peek-overlay .send-split-main').click();
  await expect.poll(() => sent.length).toBe(1);
  expect(sent[0].text).toContain('what is fragment 53');
  await expect(term).toContainText('Reading the sou');
  await expect(term).toContainText('Working');
  await page.evaluate(() => (window as any).peekQuickKeys('Escape'));
  await expect.poll(() => pressed).toEqual(['interrupt']);
  await expect(term).not.toContainText('Working');
  await page.screenshot({ path: info.outputPath('converse-terminal-typed.png') });

  // Opening another sidecar takes the composer there; Converse offers it back.
  await page.locator('.sc-item', { hasText: 'review' }).locator('summary .sc-name').click();
  await expect.poll(() => page.evaluate('_peekComposerTarget()')).toBe(W + '@sc-a1b2c1');
  await row.getByRole('button', { name: 'Type to Converse' }).click();
  await expect.poll(() => page.evaluate('_peekComposerTarget()')).toBe(W + '@converse');
  // A redraw of the list keeps it there, and the Terminal tab gives it back to the worker.
  await page.evaluate(() => (window as any)._scLoad());
  await page.waitForTimeout(300);   // the redraw's own toggle events
  await expect(row.locator('#peek-cmd-row')).toBeVisible();
  await page.evaluate(() => (window as any).setPeekTab('terminal'));
  expect(await page.evaluate('_peekComposerTarget()')).toBe(W);
  if (page.viewportSize()!.width <= 600) expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
});
