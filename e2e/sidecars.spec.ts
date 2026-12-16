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
