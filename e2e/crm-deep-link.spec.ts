// Owner, 12-10: "one-click links for everything I must do". A link to
// #view=crm&seq=SEQ-N opens that sequence's drawer with its Approve sequence
// control, from a fresh page load and from another tab of the dashboard;
// &person=PPL-N opens a person the same way.
import { test, expect, Page } from './fixtures';

const api = (page: Page, method: string, path: string, body?: any, worker?: string) => page.evaluate(async ([m, p, b, w]) => {
  const h: Record<string, string> = b ? { 'Content-Type': 'application/json' } : {};
  if (w) h['X-Amux-Session'] = w;
  const r = await fetch('/api/crm' + p, { method: m, headers: (window as any)._authHeaders(h), body: b ? JSON.stringify(b) : undefined });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}, [method, path, body, worker || ''] as const);

test('a #view=crm&seq= link opens that sequence with Approve sequence; &person= opens the person', async ({ page }, info) => {
  test.setTimeout(90_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  const seq = (await api(page, 'POST', '/sequences', { name: 'Deep link ' + R, steps: [{ day: 0, channel: 'email', action: 'email', template: 'Hi {first_name} ' + R }] }, 'crm-e2e-' + R)).body.id;
  expect(seq).toMatch(/^SEQ-\d+$/);
  const person = (await api(page, 'POST', '/contacts', { name: 'Deep ' + R, email: `deep.${R}@delta-${R}.io` })).body.id;
  expect((await api(page, 'POST', '/sequences/' + seq + '/enroll', { contact_ids: [person] }, 'crm-e2e-' + R)).status).toBe(200);

  // A fresh load of the link.
  await page.goto('/#view=crm&seq=' + seq);
  const drawer = page.locator('#crm-drawer');
  await expect(drawer).toContainText('Deep link ' + R, { timeout: 15_000 });
  await expect(drawer.locator('.seq-ap')).toBeVisible();

  // The same link from inside the dashboard (another tab first).
  await page.evaluate(() => { location.hash = '#view=board'; });
  await page.waitForTimeout(500);
  await page.evaluate((s) => { location.hash = '#view=crm&seq=' + s; }, seq);
  await expect(drawer).toContainText('Deep link ' + R, { timeout: 15_000 });

  await page.goto('/#view=crm&person=' + person);
  await expect(page.locator('#crm-drawer')).toContainText('Deep ' + R, { timeout: 15_000 });
});
