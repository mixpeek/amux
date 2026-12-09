// A worker can be given a group that expires (owner, 2026-12-08: "make it so i
// can give an expiring group to a worker, i can say it expires in X"). The Edit
// groups dialog takes a deadline for the groups added in that edit, each chip
// shows its time left, and when the time is up the server takes the worker out
// of the group through the ordinary groups edit (runtime_jobs::group_expiry).
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

const chips = (page: Page) => page.locator('#eg-tag-wrap .be-tag-chip');

test('groups: a group given a deadline shows its time left, is stored, and only the owner can set one', async ({ page, request }, info) => {
  test.setTimeout(150_000);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).editField === 'function' && typeof (window as any).fetchSessions === 'function');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN);
  const ui = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const stamp = `${info.project.name}-${Date.now()}`;
  const name = `grpx-${stamp}`;
  const keep = `keep${Date.now()}`, temp = `temp${Date.now()}`, soon = `soon${Date.now()}`;
  expect((await request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp', start: false, tags: [keep] } })).status()).toBe(201);
  const infoOf = async () => (await request.get(`/api/sessions/${encodeURIComponent(name)}/info`, { headers: auth })).json();
  try {
    await expect.poll(() => page.evaluate(async (n) => {
      await (window as any).fetchSessions();
      return (0, eval)('sessions').some((s: any) => s.name === n);
    }, name), { timeout: 90_000 }).toBe(true);
    const open = () => page.evaluate((n) => {
      const s = (0, eval)('sessions').find((x: any) => x.name === n);
      (window as any).editField(n, 'tags', (s.tags || []).join(', '));
    }, name);

    // Add a group with a deadline: its chip says so, the existing one does not.
    await open();
    await expect(chips(page)).toHaveText([`${keep}×`]);
    await page.locator('#eg-tag-input').fill(temp);
    await page.locator('#eg-tag-input').press('Enter');
    await page.locator('#eg-expiry').selectOption('3600');
    await expect(chips(page).filter({ hasText: temp })).toContainText('expires in 1h');
    await expect(chips(page).filter({ hasText: keep })).not.toContainText('expires');
    const before = Math.floor(Date.now() / 1000);
    await page.locator('#edit-overlay button', { hasText: /^Save$/ }).click();
    await expect(page.locator('#edit-overlay')).not.toHaveClass(/active/);
    await expect(page.locator('#toast')).toContainText(`${temp} expires in 1h`);

    // The server stored both groups and only the new one's deadline.
    await expect.poll(async () => (await infoOf()).tags, { timeout: 15_000 }).toEqual([keep, temp]);
    const stored = (await infoOf()).tag_expires;
    expect(Object.keys(stored)).toEqual([temp]);
    expect(stored[temp]).toBeGreaterThanOrEqual(before + 3590);
    expect(stored[temp]).toBeLessThanOrEqual(before + 3700);

    // Reopening shows the stored deadline as time left.
    await open();
    await expect(chips(page).filter({ hasText: temp })).toContainText('expires in 1h');
    await page.locator('#edit-overlay button', { hasText: /^Cancel$/ }).click();

    // A deadline in the past is refused, not stored as "never".
    const past = await request.patch(`/api/sessions/${encodeURIComponent(name)}/config`, {
      headers: auth, data: { tags: [keep, temp, soon], tag_expires: { [soon]: before - 10 } } });
    expect(past.status()).toBe(400);
    expect((await past.json()).error).toContain('already in the past');

    // A worker cannot set its own deadlines (membership is the owner's).
    const asWorker = await request.patch(`/api/sessions/${encodeURIComponent(name)}/config`, {
      headers: { ...auth, 'X-Amux-Session': name }, data: { tag_expires: { [temp]: null } } });
    expect(asWorker.status()).toBe(403);

    // The minute sweep that takes an expired group away is registered. This
    // test server runs every internal loop inert (AMUX_ISOLATED=1, it shares
    // the host's tmux socket), so the sweep's own behaviour is pinned by
    // runtime_jobs::group_expiry's tests over a real sessions directory.
    const jobs = await (await request.get('/api/system-jobs', { headers: auth })).json();
    const job = jobs.jobs.find((x: any) => x.id === 'group-expiry');
    expect(job, 'group-expiry missing from /api/system-jobs').toBeTruthy();
    expect(job.spawned).toBeTruthy();
    expect(job.purpose).toContain('expires');
  } finally {
    await cleanup('delete fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(name)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': ui }, data: {} }));
  }
});
