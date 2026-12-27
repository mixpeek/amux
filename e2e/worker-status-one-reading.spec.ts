// One client reading of a worker's status (implicit state machines inventory
// 2026-10-31, #1). The card badge, the status filter/groups and the board's
// is:working / is:waiting used to derive status separately and disagreed:
// - a stopped worker carrying a stale waiting/owner showed "Needs input" on
//   its card while the filter said stopped;
// - a paused worker that is still running filtered as working;
// - a worker whose status is only a guess (agent_state unknown) had no group,
//   so grouping the list threw.
import { test, expect } from './fixtures';

const base = { name: 'one-reading', provider: 'claude', model: 'claude-sonnet-5', running: true, status: 'idle', dir: '/tmp' };

test('the card badge, the filter group and the board predicates agree on every state', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [base] }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._workerStatus === 'function' && typeof (window as any).render === 'function');

  const cases = [
    // The three disagreements, each with what every reader must now say.
    { state: { status: 'waiting', waiting_reason: 'owner', running: false }, group: 'idle', label: 'idle · closed', not: 'needs you' },
    { state: { lifecycle: 'paused', running: true, status: 'active' }, group: 'needs_you', label: 'pause incomplete' },
    { state: { lifecycle: 'paused', running: false }, group: 'paused', label: 'paused' },
    { state: { agent_state: 'unknown', status: 'active' }, group: 'working', label: 'not confirmed' },
    // Controls: ordinary states keep their reading.
    { state: { status: 'active' }, group: 'working', label: 'working' },
    { state: { status: 'waiting', waiting_reason: 'owner' }, group: 'needs_you', label: '' },
    { state: { status: 'waiting', waiting_reason: 'rate_limit' }, group: 'working', label: 'usage limit', cls: 'rate-limited' },
    { state: { status: 'blocked', waiting_reason: 'permission_prompt' }, group: 'needs_you', label: 'permission' },
    { state: { status: 'idle' }, group: 'idle', label: 'idle' },
    { state: { status: 'rate_limited' }, group: 'working', label: 'usage limit' },
    { state: { status: 'error' }, group: 'needs_you', label: 'error' },
    // A scratch worker has one job, so at rest it is done; a named worker is idle.
    { state: { status: 'idle', work: true, work_ended_at: 1 }, group: 'done', label: 'done' },
    { state: { status: 'idle', work: true, work_ended_at: 1, landing: 1 }, group: 'working', label: 'landing' },
    { state: { status: '', running: false, work: true, last_activity: 1 }, group: 'done', label: 'done · closed' },
    { state: { status: '', running: false, start_failure: { at: 1, message: 'no memory' } }, group: 'needs_you', label: 'start failed', cls: 'blocked' },
    { state: { status: '', running: false, work: true, last_activity: 1, start_error: 'tmux timed out' }, group: 'needs_you', label: 'did not start', cls: 'blocked' },
  ];
  for (const c of cases) {
    const w = { ...base, ...c.state };
    const got = await page.evaluate(w => {
      eval('sessions=[' + JSON.stringify(w) + '];');
      const win = window as any;
      win.render();
      return {
        group: win._workerState(w),
        filterKey: win._sessStatusKey(w),
        attr: document.querySelector('#cards .card[data-session="one-reading"]')?.getAttribute('data-worker-status'),
        badge: win._workerExecutionBadge(w, {}, { inspect: false }).replace(/<[^>]*>/g, ' '),
        cls: (/status-badge ([\w-]+)/.exec(win._workerExecutionBadge(w, {}, { inspect: false })) || [])[1],
      };
    }, w);
    expect(got.group, JSON.stringify(c.state)).toBe(c.group);
    expect(got.filterKey, 'the filter reads the same group').toBe(c.group);
    if (c.label) expect(got.badge, JSON.stringify(c.state)).toContain(c.label);
    if (c.not) expect(got.badge).not.toContain(c.not);
    if ((c as any).cls) expect(got.cls, 'the colour says what the words say').toBe((c as any).cls);
    // Paused workers live in the paused section and scratch workers in Home, not in the card list.
    if ((c.state as any).lifecycle || (c.state as any).work) continue;
    expect(got.attr, 'the card carries the same group').toBe(c.group);
    const badge = page.locator('#cards .card[data-session="one-reading"] .status-badge').first();
    if (c.label) await expect(badge, JSON.stringify(c.state)).toContainText(c.label);
    if (c.not) await expect(badge).not.toContainText(c.not);
  }

  // Grouping the list by status with an unknown worker renders its group
  // instead of throwing.
  const errors: string[] = [];
  page.on('pageerror', e => errors.push(e.message));
  const grouped = await page.evaluate(w => {
    eval('sessions=[' + JSON.stringify(w) + ']; layoutMode = "group";');
    (window as any).render();
    return document.querySelectorAll('#cards .card[data-session="one-reading"]').length;
  }, { ...base, agent_state: 'unknown', status: 'active' }).catch(e => { errors.push(String(e)); return -1; });
  expect(errors, errors.join('\n')).toEqual([]);
  expect(grouped).toBe(1);
});

// Queue mode sends straight to a worker waiting at a question only on a fresh
// reading; a stale "waiting" keeps the message queued (#36).
test('queue mode trusts only a fresh waiting status', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [base] }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._waitingNow === 'function');
  const read = (ageMs: number, status: string) => page.evaluate(([ageMs, status]) => {
    // Freshness is when the WORKER LIST was read, never when the stream last
    // spoke: a ping every 10 s kept _lastDataTime fresh over a stale list.
    eval('sessions=[' + JSON.stringify({ name: 'one-reading', running: true, status }) + ']; _sessionsReadAt = Date.now() - ' + ageMs + '; _lastDataTime = Date.now();');
    return (window as any)._waitingNow('one-reading');
  }, [ageMs, status] as [number, string]);
  expect(await read(1000, 'waiting'), 'fresh waiting: send to answer it').toBe(true);
  expect(await read(30000, 'waiting'), 'stale waiting: keep it queued').toBe(false);
  expect(await read(1000, 'active'), 'not waiting').toBe(false);
});

// A filter saved under the old names still finds the same workers.
test('a saved status filter from before the five states is carried over', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._applyListView === 'function');
  const got = await page.evaluate(() => { (window as any)._applyListView({ statuses: ['waiting', 'blocked', 'rate_limited', 'stopped', 'nonsense'] }); return eval('[...filterStatuses].sort()'); });
  expect(got).toEqual(['idle', 'needs_you', 'working']);
});

// An acknowledged pause survives a stale snapshot until the server agrees (#31).
test('an acknowledged pause is not flipped back by an older snapshot', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [base] }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._applyLifecycleAcks === 'function');
  const got = await page.evaluate(() => {
    const w = window as any;
    const stale = () => [{ name: 'one-reading', lifecycle: 'active', running: true, status: 'active' }];
    eval('_lifecycleAck.set("one-reading", { lifecycle: "paused", at: Date.now(), running: false, status: "" })');
    const held = w._applyLifecycleAcks(stale())[0];
    const agreed = w._applyLifecycleAcks([{ name: 'one-reading', lifecycle: 'paused', running: false }])[0];
    const afterAgree = w._applyLifecycleAcks(stale())[0];
    eval('_lifecycleAck.set("one-reading", { lifecycle: "paused", at: Date.now() - 40000 })');
    const expired = w._applyLifecycleAcks(stale())[0];
    return { held: [held.lifecycle, held.running, w._workerStatus(held).group], agreed: agreed.lifecycle, afterAgree: afterAgree.lifecycle, expired: expired.lifecycle };
  });
  expect(got.held, 'the stale snapshot is overlaid').toEqual(['paused', false, 'stopped']);
  expect(got.agreed).toBe('paused');
  expect(got.afterAgree, 'once the server agreed, the overlay is gone').toBe('active');
  expect(got.expired, 'an overlay older than 30 s is dropped').toBe('active');
});

test('an idle worker shows no board activity whatever its older board reading says', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._workerHasLiveActivity === 'function');
  const live = await page.evaluate(() => {
    const f = (window as any)._workerHasLiveActivity;
    const stale = { measured: true, runtime_status: 'active', status: 'unlinked' };
    return [f({ running: true, status: 'idle', runtime_board: stale }), f({ running: true, status: 'active', runtime_board: stale }), f({ running: true, status: 'unattributed', runtime_board: stale })];
  });
  expect(live).toEqual([false, true, true]);
});
