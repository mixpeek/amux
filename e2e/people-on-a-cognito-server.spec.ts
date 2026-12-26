import { test, expect, allowUnusedRoute } from './fixtures';

// Team settings on a server whose sign-in is its cloud's: api/org_people.rs and cloud/aws/server/people.py.
const people = [
  { email: 'boss@acme.example', owner: true, scope: '', how: 'company', state: 'active', added_by: '', added_at: 0 },
  { email: 'dana@broker.example', owner: false, scope: 'group:ops', how: 'password', state: 'invited', added_by: 'Boss', added_at: 1 },
  { email: 'left@broker.example', owner: false, scope: 'global', how: 'password', state: 'off', added_by: 'Boss', added_at: 1 },
];

async function open(page: any, answer: any) {
  const asked: any[] = [];
  await page.route('**/api/org/teams', (r: any) => r.fulfill({ json: [
    { id: 'team_global', name: 'Everyone', scope_level: 'global', scope_name: '' }, { id: 't1', name: 'Operations', scope_level: 'group', scope_name: 'ops' }, { id: 't2', name: 'One worker', scope_level: 'worker', scope_name: 'w' }] }));
  await page.route('**/api/usage/attribution**', (r: any) => r.fulfill({ json: { by_source: [], by_person: [{ person: 'member:dana@broker.example', name: 'dana', cost_usd: 12.4, background_usd: 0 }] } }));
  await page.route('**/api/org/people**', (r: any) => {
    if (r.request().method() === 'GET') return r.fulfill({ json: answer });
    asked.push([decodeURIComponent(new URL(r.request().url()).pathname), r.request().postDataJSON()]);
    return r.fulfill({ json: { ok: true, email: 'new@broker.example', how: 'emailed', days: 5 } });
  });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._peopleSection === 'function', { timeout: 20000 });
  await page.evaluate(() => { (window as any).toggleSettings(); return (window as any).loadTeamSection(); });
  return asked;
}

test('a person is invited by email, and turned off again', async ({ page }) => {
  const asked = await open(page, { ok: true, people, company_domains: ['acme.example'] });
  const list = page.locator('#settings-members-list');
  await expect(list.locator('.person-row')).toHaveCount(3);
  await expect(list).toContainText('Group: ops · password and authenticator · has not signed in yet · added by Boss · $12.40 in 30 days');
  await expect(list.locator('.person-row').first().locator('button')).toHaveCount(0);   // an owner is not changed here
  await expect(page.locator('#settings-team-invite')).toBeHidden();                     // a link lets nobody in on such a server
  const over = await list.evaluate((e: HTMLElement) => e.scrollWidth - e.clientWidth);
  expect(over).toBeLessThanOrEqual(1);

  // Background work draws itself wherever data-op names an operation, and these buttons are not that.
  await page.evaluate('_opsUi.render()');
  await expect(list.locator('[data-person="dana@broker.example"][data-op]')).toHaveText(['Change access', 'New password', 'Turn off']);
  await list.locator('[data-person="dana@broker.example"][data-op="off"]').click();
  await page.getByRole('button', { name: 'Turn off', exact: true }).last().click();
  await expect.poll(() => asked.map(a => a[0])).toEqual(['/api/org/people/dana@broker.example/off']);

  await page.locator('#settings-team-person').click();
  await expect(page.locator('#person-team option')).toHaveCount(3);                     // the prompt and two teams: a worker's team is not offered
  await page.locator('#person-email').fill('new@broker.example');
  await page.locator('#person-save').click();
  await expect(page.locator('#team-scope-error')).toHaveText('Choose a team');
  await page.locator('#person-team').selectOption('t1');
  await page.locator('#person-save').click();
  await expect(page.locator('.amux-workspace-dialog')).toContainText('Invite sent');
  await expect(page.locator('.amux-workspace-dialog'), 'whoever invites never sees a password').toContainText('Nobody here sees it');
  await expect(page.locator('.amux-workspace-dialog'), 'the server says how long, not the page').toContainText('within 5 days');
  expect(asked[1]).toEqual(['/api/org/people', { email: 'new@broker.example', team_id: 't1', grant_host_access: false }]);
  await page.locator('#person-done').click();
  await expect(page.locator('.amux-workspace-dialog')).toHaveCount(0);
  await expect(list.locator('.person-row').first(), 'back in Settings, with the list').toBeVisible();
});

test('any other server keeps its invitations', async ({ page }) => {
  await open(page, { available: false });
  allowUnusedRoute(page, '**/api/usage/attribution**');   // the list asks for spend after this test has its answer
  await expect(page.locator('#settings-team-invite')).toBeVisible();
  await expect(page.locator('#settings-team-person')).toBeHidden();
});
