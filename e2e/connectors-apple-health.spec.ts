// Apple Health as a connector (AMUX-8650): the card in the Connectors tab says
// how to connect (the iPhone app pushes; there is nothing to paste), when the
// phone last uploaded, which kinds of data sync, and who may read it.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';

test('the Apple Health connector shows its device status and who may read it', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  fs.mkdirSync(path.join(home, 'health'), { recursive: true });
  const now = Date.now() / 1000;
  fs.writeFileSync(path.join(home, 'health', 'status.json'), JSON.stringify({
    last_upload: now - 120, last_device: 'iphone-test', total: 42,
    types: [{ type: 'StepCount', n: 30 }, { type: 'Workout', n: 2 }, { type: 'SleepAnalysis', n: 10 }],
  }));

  await page.goto('/');
  await page.evaluate(() => (window as any).switchView('connectors'));
  // _connectorsData is a top-level let: a global name, not a window property.
  const data = "((typeof _connectorsData !== 'undefined' && _connectorsData) || {}).connectors || []";
  await page.waitForFunction(`(${data}).some(c => c.id === 'apple-health')`);
  const row = await page.evaluate(`(${data}).find(c => c.id === 'apple-health')`) as any;
  expect(row.auth).toBe('device');
  expect(row.status).toBe('connected');

  await page.evaluate(() => (window as any)._connOpen('apple-health'));
  const drawer = page.locator('#cx-drawer');
  await expect(drawer).toContainText('Apple Health');
  await expect(drawer.locator('[data-test=device-last]')).toContainText('Last upload 2m ago from iphone-test, 42 samples stored');
  await expect(drawer.locator('[data-test=device-types]')).toContainText('StepCount (30)');
  await expect(drawer.locator('[data-test=device-types]')).toContainText('Workout (2)');
  await expect(drawer).toContainText('only gainz');
  await expect(drawer).toContainText('Settings > Apple Health');

  // Nothing to paste: the Configuration tab says so instead of a key form.
  await page.evaluate(() => (window as any)._connTab('config'));
  await expect(drawer).toContainText('Nothing to paste here');
  await expect(drawer.locator('input.conn-input')).toHaveCount(0);
});
