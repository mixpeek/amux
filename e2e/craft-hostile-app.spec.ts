// A Craft app is code amux did not write. It runs on an origin of its own, not the
// dashboard's nor the Apps tab's, and may reach its own files and nothing else (api/tools.rs,
// docs/design/external-tools.md "Where an app's page runs"; mixpeek-security,
// 2026-12-25). This app tries every way out it knows from the real server.
import { test, expect, allowUnusedRoute } from './fixtures';
import fs from 'fs';
import path from 'path';
import { appShell, inApp, seedCraftFixture } from './craft-fixture';

test('a hostile app reaches neither the dashboard, another app nor the internet', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  seedCraftFixture(home);
  const dir = path.join(home, 'hostile', info.project.name);
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  const file = path.join(dir, 'doc.hostilecraft');
  fs.writeFileSync(file, 'a private note');

  const left: string[] = [];
  page.on('request', r => { if (/example\.com/.test(r.url())) left.push(r.url()); });
  await page.route(/example\.com/, r => r.fulfill({ body: 'outside' }));
  allowUnusedRoute(page, /example\.com/);   // unused is the pass: the policy stops each attempt before it is a request
  await page.goto('/');
  const at = page.url();
  await page.evaluate(() => (window as any)._toolsList(true));
  await page.evaluate(p => (window as any).openFilePreview(p), file);
  if (await page.evaluate(() => (window as any)._toolPhone())) await page.evaluate(p => (window as any)._toolViewSwitch(p, false), file);

  const src = await appShell(page).getAttribute('src');
  expect(new URL(src!).origin, 'the app is not on the dashboard\'s origin').not.toBe(new URL(at).origin);
  expect(new URL(src!).port, 'nor on the one worker-made apps share').not.toBe(String(Number(new URL(at).port) + 1));
  const app = inApp(page).locator('body');
  await expect.poll(() => app.evaluate(() => !!(window as any).__out), { timeout: 30_000 }).toBe(true);
  const out: Record<string, string> = await app.evaluate(() => (window as any).__out);
  expect(Object.keys(out).length, 'every attempt was made').toBe(16);
  expect(Object.entries(out).filter(([, v]) => !v.startsWith('blocked')), 'nothing got out').toEqual([]);

  // Nor by going there itself: neither the app nor the shell can leave its folder.
  await app.evaluate(() => { dispatchEvent(new Event('leave-now')); }).catch(() => {});
  await page.waitForTimeout(2000);
  expect(left.filter(u => u.includes('the-file')), 'the file went nowhere in an address').toEqual([]);

  // It named files amux must not write; none was, and the open file is as it was.
  await expect(page.locator('#file-body .file-tool-note')).toContainText('a name amux cannot use');
  expect(fs.readdirSync(dir)).toEqual(['doc.hostilecraft']);
  expect(fs.existsSync(path.join(home, '.zprofile'))).toBe(false);
  expect(fs.readFileSync(file, 'utf8')).toBe('a private note');
  expect(new URL(page.url()).pathname, 'the page was not moved').toBe(new URL(at).pathname);

  // The old address, beside the dashboard, no longer serves an app.
  expect((await page.request.get('/tools/hostilecraft/index.html')).status()).toBe(410);
});
