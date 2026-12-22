// Per-turn checkpoints in the worker's Worktree tab (api/turn_checkpoints.rs).
// The server side is covered by its own unit tests (temporary index, retention,
// restore and undo, killed-run leftovers); this spec checks what the person
// sees: the Turns control in the Worktree header, the list of recent turns, the
// confirmation before a restore, the POST it sends, the outcome toast, and the
// owner-only refusal a worker would get, shown as the server's own sentence.
// The worker's git info and its checkpoints are routed, so the spec runs against
// any server build.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

let NAME = '';
let fixture: { request: any; auth: any; ui: string } | null = null;
test.afterEach(async () => {
  if (!fixture) return;
  const f = fixture; fixture = null;
  await cleanup('delete fixture worker', () => f.request.post(`/api/sessions/${encodeURIComponent(NAME)}/delete`,
    { headers: { ...f.auth, 'X-Amux-UI-Token': f.ui }, data: {} }));
});

const now = () => Math.floor(Date.now() / 1000);

async function seed(page: Page, request: any, project: string) {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  const auth = { Authorization: `Bearer ${await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN)}`, 'Content-Type': 'application/json' };
  NAME = `ckpt-${project}-${Date.now()}`.replace(/[^a-zA-Z0-9-]/g, '-');
  expect((await request.post('/api/sessions', { headers: auth, data: { name: NAME, dir: '/tmp', start: false } })).status()).toBe(201);
  fixture = { request, auth, ui: await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string) };
  await expect.poll(() => page.evaluate(async (n) => {
    await (window as any).fetchSessions();
    return (0, eval)('sessions').some((x: any) => x.name === n);
  }, NAME), { timeout: 30_000 }).toBe(true);
  await page.route(new RegExp(`/api/sessions/${NAME}/git\\?detail=1`), r => r.fulfill({ json: {
    branch: 'main', repo: '/tmp/repo', unpushed: 0, files_staged: [], files_unstaged: [], status: [],
  } }));
  await page.route(new RegExp(`/api/sessions/${NAME}/tracked-files`), r => r.fulfill({ json: { files: [] } }));
  await page.route(new RegExp(`/api/workers/${NAME}/checkpoints$`), r => r.fulfill({ json: {
    worker: NAME, enabled: true, key: 'AMUX_TURN_CHECKPOINTS', keep: 20, repo: '/tmp/repo', shared_with: ['peer-lane'],
    measured: true, n_considered: 2,
    items: [
      { n: 2, sha: 'b'.repeat(40), at: now() - 60, label: 'turn', files_changed: 3 },
      { n: 1, sha: 'a'.repeat(40), at: now() - 3600, label: 'turn', files_changed: 1 },
    ],
  } }));
}

async function openWorktree(page: Page) {
  await page.evaluate((n) => { (window as any).openPeek(n); (window as any).setPeekTab('git'); }, NAME);
  await expect(page.locator('#peek-git-content')).toBeVisible();
}

test('Turns lists recent checkpoints and a restore asks first, then posts and reports', async ({ page, request }, info) => {
  await seed(page, request, info.project.name);
  const posts: string[] = [];
  await page.route(new RegExp(`/api/workers/${NAME}/checkpoints/\\d+/restore`), r => {
    posts.push(new URL(r.request().url()).pathname);
    return r.fulfill({ json: { ok: true, restored: 1, undo: 3, written: 2, deleted: 1 } });
  });
  await openWorktree(page);
  const btn = page.locator('#peek-git-turns-btn');
  await expect(btn).toBeVisible();
  await btn.click();
  const dlg = page.locator('#ckpt-dialog');
  await expect(dlg).toBeVisible();
  await expect(dlg.locator('.ckpt-row')).toHaveCount(2);
  await expect(dlg.locator('.ckpt-row').first()).toContainText('Turn 2');
  await expect(dlg.locator('.ckpt-row').first()).toContainText('3 files');
  await expect(dlg).toContainText('shared with peer-lane');

  // Cancel sends nothing.
  await dlg.locator('.ckpt-row').nth(1).getByRole('button', { name: 'Restore this turn' }).click();
  await expect(page.locator('#modal-backdrop')).toHaveClass(/open/);
  await expect(page.locator('#modal-msg')).toContainText('turn 1');
  await page.locator('#modal-btns').getByRole('button', { name: 'Cancel' }).click();
  expect(posts).toEqual([]);

  // Confirm sends one POST and says how to undo.
  await dlg.locator('.ckpt-row').nth(1).getByRole('button', { name: 'Restore this turn' }).click();
  await page.locator('#modal-btns').getByRole('button', { name: 'Restore turn 1' }).click();
  await expect(page.locator('#toast')).toContainText('Restored turn 1');
  await expect(page.locator('#toast')).toContainText('restore turn 3');
  expect(posts).toEqual([`/api/workers/${NAME}/checkpoints/1/restore`]);

  // On a phone the Worktree header stays one row and its controls are touch sized.
  if ((page.viewportSize()?.width || 1000) <= 600) {
    await page.locator('#ckpt-dialog .modal-close').click();
    const hdr = page.locator('#peek-git-content .git-panel-header');
    const box = await hdr.boundingBox();
    const b = await btn.boundingBox();
    expect(box && b && b.y >= box.y && b.y + b.height <= box.y + box.height + 1).toBeTruthy();
    expect(b!.height).toBeGreaterThanOrEqual(44);
    expect(box!.height).toBeLessThanOrEqual(72);
  }
});

test('a refused restore shows the server\'s reason', async ({ page, request }, info) => {
  await seed(page, request, info.project.name);
  await page.route(new RegExp(`/api/workers/${NAME}/checkpoints/\\d+/restore`), r => r.fulfill({ status: 403, json: {
    ok: false, code: 'checkpoint_restore_owner_only', error: 'a worker may not restore files: only the owner restores a checkpoint',
  } }));
  await openWorktree(page);
  await page.locator('#peek-git-turns-btn').click();
  await page.locator('#ckpt-dialog .ckpt-row').first().getByRole('button', { name: 'Restore this turn' }).click();
  await page.locator('#modal-btns').getByRole('button', { name: 'Restore turn 2' }).click();
  await expect(page.locator('#toast')).toContainText('only the owner restores');
});
