// One way to name and show anything made in amux (docs/design/artifact-embeds.md):
// the Artifacts tab lists Craft projects and the records of the built-in apps, and
// an app's page shows any of them by address, once its artifacts.json names it.
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

const PDF = '%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n'
  + '3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 400]/Contents 4 0 R>>endobj\n'
  + '4 0 obj<</Length 40>>stream\n1 0 0 rg 20 20 260 360 re f\nendstream endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n';
const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==', 'base64');

test('an app shows files and records by address, and only the ones it lists', async ({ page, request }, info) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'amux-embed-')));
  const file = (n: string, b: string | Buffer) => { fs.writeFileSync(path.join(dir, n), b); return 'file:' + path.join(dir, n); };
  const pdf = file('one pager.pdf', PDF), png = file('logo.png', PNG), secret = file('other.pdf', PDF);
  const site = file('site.html', '<h1>Site</h1><script>try { parent.parent.document.title; document.title = "reached" } catch (e) { document.body.append("walled off") }</script>');
  const made = await request.post('/api/bookings/types', { headers: auth, data: { name: 'Intro call ' + info.project.name, minutes: 20 } });
  expect(made.ok(), await made.text()).toBe(true);
  const type = (await made.json()).type.id, booking = 'scheduling:' + type;

  const name = `embed-${info.project.name}-${Date.now() % 100000}`.toLowerCase().replace(/[^a-z0-9-]/g, '-');
  const list = [pdf, png, site, booking];
  const html = `<!doctype html><title>Embeds</title><body>${[...list, secret].map((_, i) => `<div id="a${i}" style="width:300px"></div>`).join('')}
    <script>${JSON.stringify([...list, secret])}.forEach((a, i) => amux.artifact(document.getElementById('a' + i), a, { mode: i === 1 ? 'card' : 'view' }));</script></body>`;
  const created = await request.post('/api/pages', { headers: auth, data: { name, html, worker: 'pages-e2e-none' } });
  expect(created.status(), await created.text()).toBe(201);
  try {
    const got = await (await request.get(`/api/pages/${name}`, { headers: auth })).json();
    const folder = path.dirname(got.file);
    // Nothing is shown until the app's list names it.
    const refused = await request.get(`/api/pages/${name}/artifact?address=${encodeURIComponent(pdf)}`, { headers: auth });
    expect(refused.status()).toBe(403);
    fs.writeFileSync(path.join(folder, 'artifacts.json'), JSON.stringify(list));

    await page.goto(`/pages/${name}`);
    const f = page.frameLocator(`iframe[data-page="${name}"]`);
    await expect(f.locator('#a0 .amux-art-name')).toHaveText('one pager.pdf', { timeout: 20000 });
    await expect(f.locator('#a0 canvas')).toBeVisible({ timeout: 20000 });
    await expect.poll(() => f.locator('#a1 img').evaluate((i: HTMLImageElement) => i.naturalWidth)).toBe(1);
    await expect(f.frameLocator('#a2 iframe').locator('body')).toContainText('walled off');
    await expect(f.locator('#a3')).toContainText('20 minutes, off');
    await expect(f.locator('#a4')).toContainText('this app may not show');
    await page.screenshot({ path: info.outputPath('embeds.png') });
  } finally {
    await cleanup('remove the embed fixtures', async () => {
      await request.delete(`/api/pages/${name}`, { headers: auth });
      await request.delete(`/api/bookings/types/${type}`, { headers: auth });
      fs.rmSync(dir, { recursive: true, force: true });
    }, info);
  }
});

test('the Artifacts tab lists Craft projects under their own type and opens a booking page in place', async ({ page, request }, info) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const label = 'Listed call ' + info.project.name + ' ' + Date.now().toString(36);
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'amux-proj-'))), worker = `e2e-proj-${info.project.name}-${Date.now()}`;
  fs.writeFileSync(path.join(dir, 'launch cut.filmcraft'), '{}');
  const type = (await (await request.post('/api/bookings/types', { headers: auth, data: { name: label, minutes: 25 } })).json()).type.id;
  expect((await request.post('/api/sessions', { headers: auth, data: { name: worker, dir } })).status()).toBe(201);
  const project = (await (await request.post('/api/analytics', { headers: auth, data: { name: label } })).json()).project.id;
  const chart = await (await request.post(`/api/analytics/${project}/saved`, { headers: auth, data: { kind: 'insight', body: { name: 'Views ' + label, kind: 'trends', steps: [], filters: [], days: 7 } } })).json();
  try {
    await page.evaluate(() => (window as any).switchView('artifacts'));
    const grid = page.locator('#art-main'), film = grid.locator(`.art-card[data-path="${path.join(dir, 'launch cut.filmcraft')}"]`);
    const card = grid.locator(`.art-card[data-address="scheduling:${type}"]`);
    await expect(card).toBeVisible({ timeout: 20000 });
    await expect(film, 'All leaves projects to their own type').toHaveCount(0);
    await grid.locator('.art-seg button[data-kind="project"]').click();
    await expect(film).toBeVisible();
    await grid.locator('.art-seg button[data-kind="app"]').click();
    await card.locator('.art-open').click();
    const dlg = page.locator('.ck-dialog');
    await expect(dlg).toContainText('25 minutes');
    await page.screenshot({ path: info.outputPath('record.png') });
    await dlg.getByRole('button', { name: 'Open ' + label }).click();
    await expect(dlg).toHaveCount(0);
    await expect(page.locator('#craft-view .ck h1')).toHaveText('Scheduling');

    // A chart shows its numbers in place, and opens in the Analytics tab.
    await page.evaluate(() => (window as any).switchView('artifacts'));
    await grid.locator(`.art-card[data-address="analytics:${chart.id}"] .art-open`).click();
    await expect(dlg.locator('.amux-art-chart')).toBeVisible();
    await dlg.getByRole('button', { name: 'Open Views ' + label }).click();
    await expect(page.locator('#analytics-view')).toBeVisible();
  } finally {
    await cleanup('remove the listing fixtures', async () => {
      await request.delete(`/api/sessions/${worker}`, { headers: auth });
      await request.delete(`/api/analytics/${project}`, { headers: auth });
      await request.delete(`/api/bookings/types/${type}`, { headers: auth });
      fs.rmSync(dir, { recursive: true, force: true });
    }, info);
  }
});
