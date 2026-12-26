// New worker is one flow (owner, 2026-12-24: "new worker -> workflow
// wizard/describe what u want it should be the same flow"): the + menu's New
// worker opens the describe dialog, the request is planned into amux
// primitives (POST /api/workspace/plan, docs/spec/workspace-organization.md),
// the plan renders in the shared dialog, and Apply makes each piece through
// the endpoint that already makes it. The planner is stubbed here and every
// write is answered by the page, so nothing real is created.
import { test, expect, allowUnusedRoute } from './fixtures';
import type { Page } from '@playwright/test';

const PLAN = {
  decision: 'plan', measured: true, n_considered: 0, fresh: false, via: 'stub',
  summary: 'A GTM group: research and inbox lanes, with outbound held for you.',
  question: '', send: null,
  workers: [
    { name: 'gtm-research', kind: 'worker', desc: 'Weekly prospect research', dir: '', groups: ['gtm'], worker_type: 'chat', prompt: 'Research prospects weekly.', goal: '', goal_check: '' },
    { name: 'gtm-inbox', kind: 'worker', desc: 'Daily inbox triage and drafts', dir: '', groups: ['gtm'], worker_type: 'chat', prompt: 'Triage the inbox daily.', goal: '', goal_check: '' },
    { name: 'icp-report', kind: 'work', desc: '', dir: '', groups: [], worker_type: 'chat', prompt: 'Write the ICP report once.', goal: '', goal_check: '' },
  ],
  groups: [{ name: 'gtm', purpose: 'Go to market', open: true, members: 2 }],
  schedules: [
    { worker: 'gtm-research', title: 'Weekly research', kind: 'tmux', schedule_expr: 'weekly on Monday at 09:00', once: '', when: '', until: '', command: 'Run the weekly research.', fires_per_day: 0.14, needs_when: false },
    { worker: 'gtm-inbox', title: 'Inbox sweep', kind: 'tmux', schedule_expr: 'every 1h', once: '', when: 'test -s ~/.amux/inbox-new', until: '', command: 'Triage new mail.', fires_per_day: 24, needs_when: false },
    { worker: '', title: 'Backup check', kind: 'shell', schedule_expr: 'daily at 03:00', once: '', when: '', until: '14d', max_runs: 14, command: '~/bin/check-backup.sh', fires_per_day: 1, needs_when: false },
  ],
  cards: [{ worker: 'gtm-research', title: 'Define the ICP', type: 'research', status: 'todo', ask_type: '' }],
  held_for_owner: [{ what: 'Outbound email drafts', why: 'They go to people outside the company', ask_type: 'customer_outbound' }],
  rules: ['WS-2', 'WS-7', 'WS-20'],
  corrections: [{ rule: 'WS-11', what: '"Inbox sweep" gate kept', fixed: true }],
};

async function boot(page: Page, plan: any) {
  const calls: { url: string; method: string; body: any }[] = [];
  const plans: any[] = [];
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.removeItem('amux_outcome_draft');
    localStorage.removeItem('amux_outcome_form');
  });
  await page.route('**/api/workspace/plan', async route => {
    plans.push(route.request().postDataJSON());
    return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(plan) });
  });
  const answer = (pattern: RegExp, methods: string[]) => page.route(pattern, async route => {
    const req = route.request();
    if (!methods.includes(req.method())) return route.fallback();
    calls.push({ url: new URL(req.url()).pathname, method: req.method(), body: req.postDataJSON() });
    return route.fulfill({ status: 201, contentType: 'application/json', body: '{"ok":true,"id":"X-1"}' });
  });
  await answer(/\/api\/sessions$/, ['POST']);
  await answer(/\/api\/work$/, ['POST']);
  await answer(/\/api\/schedules$/, ['POST']);
  await answer(/\/api\/board$/, ['POST']);
  await answer(/\/api\/scope$/, ['PUT']);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._wsApply === 'function');
  return { calls, plans };
}

async function describe(page: Page, text: string) {
  await page.locator('#add-btn').click();
  await page.locator('#add-menu .card-menu-item', { hasText: 'New worker' }).click();
  await expect(page.locator('#outcome-text')).toBeVisible();
  // The other ways in live inside the same flow.
  await expect(page.locator('#modal-msg [data-nw-tab="guide"]')).toBeVisible();
  await expect(page.locator('#modal-msg [data-nw-tab="form"]')).toBeVisible();
  await page.locator('#outcome-text').fill(text);
  await page.locator('#modal-btns .btn.primary', { hasText: 'Plan it' }).click();
}

test('New worker opens the describe flow, renders the plan and Apply calls each endpoint', async ({ page }) => {
  const { calls, plans } = await boot(page, PLAN);
  await describe(page, 'Run my GTM: weekly research, daily inbox triage, outbound drafts held for me');
  await expect(page.locator('#ws-plan')).toBeVisible();
  expect(plans[0].text).toContain('Run my GTM');
  expect(calls, 'nothing is made before Apply').toEqual([]);

  await expect(page.locator('.ws-worker')).toHaveCount(3);
  await expect(page.locator('.ws-worker[data-kind="work"]')).toHaveCount(1);
  await expect(page.locator('.ws-worker[data-kind="work"]')).toContainText('Home Work');
  await expect(page.locator('.ws-group[data-open="1"]')).toContainText('gtm');
  await expect(page.locator('.ws-schedule[data-kind="shell"]')).toContainText('Shell, no model');
  await expect(page.locator('.ws-schedule', { hasText: 'Inbox sweep' })).toContainText('only when');
  await expect(page.locator('.ws-card')).toContainText('Define the ICP');
  await expect(page.locator('.ws-held')).toContainText('Outbound email drafts');
  await expect(page.locator('#ws-plan')).toContainText('WS-20');
  await expect(page.locator('#ws-full-form'), 'a plan of several pieces is applied whole').toHaveCount(0);
  const fit = await page.evaluate(() => ({ r: document.getElementById('ws-plan')!.getBoundingClientRect().right, vw: innerWidth }));
  expect(fit.r).toBeLessThanOrEqual(fit.vw);
  await page.screenshot({ path: test.info().outputPath('new-worker-plan.png') });

  await page.locator('#modal-btns .btn.primary', { hasText: 'Apply' }).click();
  await expect.poll(() => calls.length).toBe(8);
  const by = (p: string) => calls.filter(c => c.url === p);
  expect(by('/api/work').map(c => c.body.text)).toEqual(['Write the ICP report once.']);
  const made = by('/api/sessions').map(c => c.body);
  expect(made.map(b => b.name)).toEqual(['gtm-research', 'gtm-inbox']);
  expect(made[0].tags).toEqual(['gtm']);
  expect(made[0].retire_when_done, 'a permanent lane does not retire').toBeUndefined();
  expect(made[1].prompt).toContain('Outbound email drafts');
  expect(by('/api/scope').map(c => c.body)).toEqual([{ level: 'group', name: 'gtm', capability: 'env', value: { AMUX_GROUP_OPEN_INBOUND: '1' } }]);
  const sched = by('/api/schedules').map(c => c.body);
  expect(sched[0]).toMatchObject({ title: 'Weekly research', session: 'gtm-research', kind: 'tmux', schedule_expr: 'weekly on Monday at 09:00' });
  expect(sched[1]).toMatchObject({ session: 'gtm-inbox', when: 'test -s ~/.amux/inbox-new' });
  expect(sched[2]).toMatchObject({ kind: 'shell', until: '14d', max_runs: 14 });
  expect(sched[2].when).toBeUndefined();
  expect(sched[2].session).toBeUndefined();
  expect(by('/api/board').map(c => c.body)).toEqual([{ title: 'Define the ICP', type: 'research', session: 'gtm-research', status: 'todo' }]);
});

test('a plan of one plain worker opens in the full form, and an ask asks before planning again', async ({ page }) => {
  const one = { ...PLAN, workers: [PLAN.workers[0]], groups: [], schedules: [], cards: [], held_for_owner: [] };
  const { calls } = await boot(page, one);
  // Neither path here applies a plan: these stubs only keep a mistake from writing.
  for (const never of [/\/api\/work$/, /\/api\/board$/, /\/api\/scope$/, /\/api\/schedules$/]) allowUnusedRoute(page, never);
  await describe(page, 'One worker for prospect research');
  await page.locator('#ws-full-form').click();
  await expect(page.locator('#create-overlay')).toHaveClass(/active/);
  await expect(page.locator('#create-name')).toHaveValue('gtm-research');
  await expect(page.locator('#create-prompt')).toHaveValue('Research prospects weekly.');
  expect(calls).toEqual([]);
  await page.evaluate(() => (window as any).closeCreate());

  const ask = { decision: 'ask', question: 'How much may it spend?', workers: [], groups: [], schedules: [], cards: [], held_for_owner: [], rules: ['WS-21'], corrections: [] };
  await page.unroute('**/api/workspace/plan');
  const asked: any[] = [];
  await page.route('**/api/workspace/plan', async route => {
    asked.push(route.request().postDataJSON());
    return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(asked.length === 1 ? ask : one) });
  });
  await describe(page, 'Spend money on ads');
  await expect(page.locator('#modal-msg')).toContainText('How much may it spend?');
  await page.locator('#modal-prompt-input').fill('$100 at most');
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => asked.length).toBe(2);
  expect(asked[1].text).toContain('How much may it spend? $100 at most');
  await expect(page.locator('#ws-plan')).toBeVisible();
  expect(calls).toEqual([]);
});
