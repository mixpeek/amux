// Owner, 2026-12-24: "If I cmd k and open a window inside home -> worker view it
// opens it inside that home worker view." Home's worker view is the dashboard
// itself in an iframe (?peekEmbed=<worker>). With focus in that frame, Cmd-K
// opened the frame's own palette, so a tab, file or card picked there opened
// inside the frame. The frame now hands Cmd-K to the page around it
// (app.js _cmdkParent), and what is picked opens on the page.
import { test, expect } from './fixtures';

test('Cmd-K inside an embedded worker frame opens the page palette, and a pick opens on the page', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction("typeof openCmdk === 'function' && typeof switchView === 'function'");
  await page.evaluate(() => {
    const f = document.createElement('iframe');
    f.id = 'probe-worker-frame';
    f.src = '/?peekEmbed=probe-worker&peekWork=Probe';
    f.style.cssText = 'position:fixed;left:0;top:0;width:600px;height:400px;z-index:99999';
    document.body.appendChild(f);
  });
  const frame = page.frameLocator('#probe-worker-frame');
  const fh = await (await page.$('#probe-worker-frame'))!.contentFrame();
  await fh!.waitForFunction("typeof openCmdk === 'function' && window._peekEmbed === 'probe-worker'");
  await frame.locator('body').click({ position: { x: 5, y: 395 } });
  await page.keyboard.press('ControlOrMeta+k');
  await expect(page.locator('#cmdk-overlay.active')).toBeVisible();
  await expect(frame.locator('#cmdk-overlay.active')).toHaveCount(0);
  // A tab picked there opens on the page, not in the frame.
  await page.locator('#cmdk-input').fill('Calendar');
  await page.keyboard.press('Enter');
  await expect.poll(() => page.evaluate('activeView')).toBe('calendar');
  expect(await fh!.evaluate('activeView')).not.toBe('calendar');
});
