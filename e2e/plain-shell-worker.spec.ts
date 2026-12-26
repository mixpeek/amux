// Creation contracts are stubbed so the browser never starts a fleet worker.
// Use the real terminal socket, as in worker-terminal-input.spec.ts. The
// named and scratch workers behind it are exercised in tests/shell_worker.rs.
import { test, expect, type Page, allowUnusedRoute } from './fixtures';

const name = 'zz-plain-shell';
async function setup(page: Page, work: boolean) {
  const created: any[] = [], attached: string[] = [];
  const row = { name, work, work_title: 'Plain shell', dir: '/tmp', worker_type: 'shell', provider: 'shell',
    renderer: 'terminal', running: true, status: 'idle', flags: '', steering: [], isolated: true };
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.removeItem('amux_worker_input');
  });
  await page.route(/\/api\/worker-types$/, r => r.fulfill({ json: { types: [
    { id: 'coding', label: 'Coding', renderer: 'terminal', project_dir: 'required', providers: [] },
    { id: 'chat', label: 'Chat', renderer: 'chat', worktree: 'unsupported', providers: ['claude','codex'] },
    { id: 'shell', label: 'Plain shell', renderer: 'terminal', project_dir: 'optional', providers: ['shell'],
      description: 'An interactive terminal in your chosen folder. No AI agent.' },
  ] } }));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => {
    if (r.request().method() === 'POST') {
      created.push(r.request().postDataJSON());
      return r.fulfill({ status: 201, json: { ok: true, ...row } });
    }
    return r.fulfill({ json: created.length ? [row] : [] });
  });
  const peek = /\/api\/sessions\/zz-plain-shell\/(peek|config)(?:\?.*)?$/;
  allowUnusedRoute(page, peek);
  await page.route(peek, r => r.fulfill({ json: { ok: true, output: '', history: '' } }));
  if (work) {
    await page.route(/\/api\/work$/, r => {
      created.push(r.request().postDataJSON());
      return r.fulfill({ status: 201, json: { ok: true, name, title: row.work_title } });
    });
    await page.route(/\/api\/work\/zz-plain-shell\?tail=0/, r =>
      r.fulfill({ json: { ok: true, name, status: 'ready', title: row.work_title } }));
  }
  await page.route(/\/api\/terminal\/create$/, async r => {
    const body = r.request().postDataJSON();
    attached.push(body.worker);
    // Slow to connect, so what is typed at once must wait for it and not be lost.
    await new Promise(done => setTimeout(done, 1500));
    return r.continue({ postData: JSON.stringify({ cols: body.cols, rows: body.rows }) });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openCreate === 'function'
    && (window as any).eval('_workerTypes.some(t => t.id === "shell")'));
  return { created, attached };
}

for (const work of [false, true]) {
  test((work ? 'scratch' : 'named') + ' shell opens in terminal mode without an agent or a message', async ({ page }, info) => {
    test.setTimeout(90_000);
    const { created, attached } = await setup(page, work);
    const width = page.viewportSize()!.width;
    if (work) {
      await page.evaluate(() => (window as any).switchView('home'));
      await page.locator('#home-mode-work').click();
      const picker = page.locator('#home-engine');
      const draft = page.locator('#home-composer-slot #peek-cmd-input');
      await draft.fill('keep this as an agent draft');
      await picker.selectOption('shell');
      await expect(draft).toBeHidden();
      await picker.selectOption('');
      await expect(draft).toHaveValue('keep this as an agent draft');
      await picker.selectOption('shell');
      await page.screenshot({ path: info.outputPath('scratch-shell.png') });
      await page.locator('#home-open-shell').click();
    } else {
      await page.evaluate(() => (window as any).openCreate());
      await page.locator('#create-name').fill(name);
      await page.locator('#create-dir').fill('/tmp');
      await page.locator('#create-prompt').fill('must never reach the shell');
      const shell = page.locator('#create-type-row [data-worker-type="shell"]');
      await shell.click();
      await expect(page.locator('#create-model')).toBeHidden();
      await expect(page.locator('#create-provider-claude')).toBeHidden();
      await expect(page.locator('#create-prompt')).toBeHidden();
      await page.locator('#create-type-row [data-worker-type="coding"]').click();
      await expect(page.locator('#create-prompt')).toBeVisible();
      await shell.click();
      await page.screenshot({ path: info.outputPath('named-shell.png') });
      await page.locator('#create-overlay .edit-actions .primary').click();
    }
    await expect.poll(() => created.length).toBe(1);
    expect(created[0]).toMatchObject({ worker_type: 'shell', provider: 'shell' });
    expect(created[0].text || created[0].prompt || '').toBe('');
    expect(created[0].model).toBeUndefined();
    expect(created[0].yolo).toBeFalsy();
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
    const root = work && width > 760 ? page.frameLocator('#home-term') : page;
    const term = root.locator('#peek-term .xterm');
    await expect(term).toBeVisible({ timeout: 30_000 });
    await expect(root.locator('#peek-input-mode-btn')).toBeHidden();
    await expect(root.locator('#peek-cmd-row')).toBeHidden();
    await expect.poll(() => attached[0]).toBe(name);
    expect((await term.boundingBox())!.height).toBeGreaterThan(page.viewportSize()!.height / 2);
    await term.click();
    await page.keyboard.type('echo $((12345+67890))');
    await page.keyboard.press('Enter');
    await expect(root.locator('#peek-term .xterm-rows')).toContainText('80235', { timeout: 20_000 });
    await page.screenshot({ path: info.outputPath('shell-terminal.png') });
    expect(await page.evaluate(() => localStorage.getItem('amux_worker_input'))).toBeNull();
  });
}
