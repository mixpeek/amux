// The worker's folder bar names the git worktrees it works in (GitHub #549),
// each with its HEAD against main, and a file link that exists only in a
// worktree opens there. The list itself is built from tool calls and tested in
// api/worker_worktrees.rs; here the route is answered with one real folder.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import fs from 'node:fs';
import path from 'node:path';
import { scratchpadDir } from './scratchpad-dir';

test('the folder bar lists the worktrees, and a link into one opens', async ({ page, request }, info) => {
  test.setTimeout(90000);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  const [token, ui] = await page.evaluate(() => [(window as any)._AMUX_AUTH_TOKEN, (window as any)._AMUX_UI_TOKEN]);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const base = `${info.project.name}-${Date.now()}`.replace(/[^a-zA-Z0-9-]/g, '-');
  const root = path.join(await scratchpadDir(request, auth), base);
  const launch = path.join(root, 'launch'), tree = path.join(root, 'wt-one');
  fs.mkdirSync(launch, { recursive: true });
  fs.mkdirSync(path.join(tree, 'docs'), { recursive: true });
  fs.writeFileSync(path.join(tree, 'docs', 'only-here.md'), '# Only in the worktree\n');
  let list: any[] = [
    { path: tree, head: 'abc123def', branch: null, behind: 3, ahead: 1, changed_files: 2, tool_calls: 9 },
    { path: '/tmp/wt-two', head: null, branch: 'fix', behind: null, ahead: null, changed_files: null, tool_calls: 4 },
  ];
  await page.route('**/api/worker-worktrees?**', r => r.fulfill({ json: { ok: true, measured: true, n_considered: 13, worktrees: list } }));
  const name = `wtree-${base}`;
  expect((await request.post('/api/sessions', { headers: auth, data: { name, dir: launch, start: false } })).status()).toBe(201);
  try {
    // The list refreshes on its own; ask for it so a slow machine does not wait a poll.
    await page.waitForFunction(n => {
      const list = (0, eval)('typeof sessions !== "undefined" ? sessions : []');
      if (list.some((s: any) => s.name === n)) return true;
      (0, eval)('typeof fetchSessions === "function" && fetchSessions()');
      return false;
    }, name, { timeout: 45000, polling: 1000 });
    await page.evaluate(n => (window as any).openPeek(n), name);
    const chip = page.locator('#peek-dir-trees');
    await expect(chip).toHaveText('2 worktrees');
    const full = await page.evaluate(() => (window as any)._resolveLinkedPath('docs/only-here.md'));
    expect(fs.realpathSync(full)).toBe(fs.realpathSync(path.join(tree, 'docs', 'only-here.md')));
    const missing = await page.evaluate(() => (window as any)._resolveLinkedPath('docs/nowhere.md'));
    expect(missing).toBe(path.join(launch, 'docs/nowhere.md'));
    await chip.evaluate((el: HTMLElement) => el.click());
    const rows = page.locator('.peek-tree-row');
    await expect(rows).toHaveCount(2);
    await expect(rows.nth(0)).toContainText('detached · abc123def · 1 ahead, 3 behind main · 2 changed');
    await expect(rows.nth(1)).toContainText('fix · HEAD not read · not compared with main · changes not read');
    const box = (await page.locator('.peek-trees-pop').boundingBox())!, vw = page.viewportSize()!.width;
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(vw);
    expect((await rows.nth(0).boundingBox())!.height).toBeGreaterThanOrEqual(44);
    await page.screenshot({ path: info.outputPath('worktrees.png') });
    list = [];
    await page.evaluate(n => (window as any)._peekTreesLoad(n), name);
    await expect(chip).toBeHidden();
  } finally {
    await cleanup('delete fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(name)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': ui }, data: {} }));
    fs.rmSync(root, { recursive: true, force: true });
  }
});
