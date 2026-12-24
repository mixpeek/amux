// Saved turn starts in the worker's Turns dialog (api/turn_capture.rs). The
// server half has its own tests; this checks what a person sees: which turns
// can be reopened, why the others cannot, and that "Open a copy" posts once
// and lands in Files at the rebuilt folder.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

let done: (() => Promise<unknown>) | null = null;
// Making the worker may take 30s by itself on a busy machine.
test.setTimeout(90_000);
test.afterEach(async () => { const f = done; done = null; if (f) await cleanup('delete fixture worker', f); });

async function openTurns(page: Page, request: any, project: string, turns: unknown[]) {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  const auth = { Authorization: `Bearer ${await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN)}`, 'Content-Type': 'application/json' };
  const name = `starts-${project}-${Date.now()}`.replace(/[^a-zA-Z0-9-]/g, '-');
  expect((await request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp', start: false } })).status()).toBe(201);
  const ui = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  done = () => request.post(`/api/sessions/${name}/delete`, { headers: { ...auth, 'X-Amux-UI-Token': ui }, data: {} });
  await expect.poll(() => page.evaluate(async (n) => {
    await (window as any).fetchSessions();
    return (0, eval)('sessions').some((x: any) => x.name === n);
  }, name), { timeout: 30_000 }).toBe(true);
  await page.route(new RegExp(`/api/sessions/${name}/git\\?detail=1`), r => r.fulfill({ json: { branch: 'main', repo: '/tmp/repo', unpushed: 0, files_staged: [], files_unstaged: [], status: [] } }));
  await page.route(new RegExp(`/api/workers/${name}/checkpoints$`), r => r.fulfill({ json: { worker: name, enabled: false, key: 'AMUX_TURN_CHECKPOINTS', keep: 20, shared_with: [], items: [], measured: true, n_considered: 0 } }));
  await page.route(/\/api\/replay\/turns\?/, r => {
    expect(new URL(r.request().url()).searchParams.get('worker')).toBe(name);
    return r.fulfill({ json: { measured: true, n_considered: turns.length, turns } });
  });
  await page.evaluate((n) => { (window as any).openPeek(n); (window as any).setPeekTab('git'); }, name);
  await page.locator('#peek-git-turns-btn').click();
  return page.locator('#ckpt-starts');
}

const at = Math.floor(Date.now() / 1000) - 120;

test('a restorable turn opens as a copy in Files and another says why it cannot', async ({ page, request }, info) => {
  const starts = await openTurns(page, request, info.project.name, [
    { id: '01A2A8GOOD', started_at: at, restorable: true, why_not: null, shared_with: 1 },
    { id: '01A2A8LATE', started_at: at - 60, restorable: false, why_not: 'files read more than 30s from the start', shared_with: 0 },
  ]);
  await expect(starts.locator('.turn-start-row')).toHaveCount(2);
  await expect(starts.locator('.turn-start-row').first()).toContainText('shared with 1 other worker');
  await expect(starts.locator('.turn-start-row').nth(1)).toContainText('Cannot be reopened: files read more than 30s');
  await expect(starts.getByRole('button', { name: 'Open a copy' })).toHaveCount(1);
  if ((page.viewportSize()?.width || 1000) <= 600) {
    expect((await starts.getByRole('button').boundingBox())!.height).toBeGreaterThanOrEqual(44);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  }
  const posts: string[] = [];
  await page.route(/\/api\/replay\/turns\/[^/]+\/open/, r => { posts.push(new URL(r.request().url()).pathname); return r.fulfill({ json: { ok: true, dir: '/tmp' } }); });
  const listed = page.waitForRequest(r => /\/api\/(ls|fs|files|explore)/.test(r.url()) && decodeURIComponent(r.url()).includes('/tmp'));
  await starts.getByRole('button', { name: 'Open a copy' }).click();
  await listed;
  await expect(page.locator('#ckpt-dialog')).toHaveCount(0);
  expect(posts).toEqual(['/api/replay/turns/01A2A8GOOD/open']);
});

test('a refused open keeps the list and shows the server\'s reason', async ({ page, request }, info) => {
  const starts = await openTurns(page, request, info.project.name, [{ id: '01A2A8GOOD', started_at: at, restorable: true, why_not: null, shared_with: 0 }]);
  await page.route(/\/api\/replay\/turns\/[^/]+\/open/, r => r.fulfill({ status: 500, json: { ok: false, error: 'the base commit could not be read' } }));
  await starts.getByRole('button', { name: 'Open a copy' }).click();
  const why = starts.getByRole('alert');
  await expect(why).toHaveText('Could not open this turn: the base commit could not be read');
  // On top, not only in the page: as a toast it was painted under the dialog.
  expect(await why.evaluate(e => { const r = e.getBoundingClientRect(); return e.contains(document.elementFromPoint(r.left + 5, r.top + r.height / 2)); })).toBe(true);
  await expect(starts.getByRole('button', { name: 'Open a copy' })).toBeEnabled();
});
