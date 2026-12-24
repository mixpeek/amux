import { test, expect } from './fixtures';

// What the page receives is tested in integrations/browser_input.rs. This is
// what the Browser tab sends when the owner presses on the picture.
test('the picture takes a right click and keys held with shift', async ({ page }) => {
  const sent: any[] = [];
  await page.route('**/api/browser/routing/request', async route => {
    const { verb, body } = route.request().postDataJSON();
    if (verb === 'action' && body.action !== 'eval') sent.push(body);
    await route.fulfill({ contentType: 'application/json', body: JSON.stringify({ ok: true, running: true }) });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._bwViewportKey === 'function');
  await page.evaluate(() => {
    (window as any).switchView('browser');
    const img = document.getElementById('bw-img') as HTMLImageElement;
    img.src = 'data:image/svg+xml,' + encodeURIComponent('<svg xmlns="http://www.w3.org/2000/svg" width="400" height="200"/>');
    img.style.display = '';
    document.getElementById('bw-placeholder')!.style.display = 'none';
  });
  const img = page.locator('#bw-img');
  await expect(img).toBeVisible();
  const last = () => sent[sent.length - 1];

  await img.dispatchEvent('click', { clientX: 60, clientY: 200 });
  await expect.poll(() => last()?.action).toBe('click');
  expect(last().button).toBeUndefined();
  await img.dispatchEvent('contextmenu', { clientX: 60, clientY: 200, button: 2 });
  await expect.poll(() => last()?.button).toBe('right');

  await page.locator('#bw-viewport').focus();
  for (const [press, key] of [['Shift+Tab', 'shift+Tab'], ['Shift+ArrowRight', 'shift+ArrowRight'], ['Delete', 'Delete'], ['Home', 'Home']]) {
    await page.keyboard.press(press);
    await expect.poll(() => last()?.key, { message: press }).toBe(key);
  }
});
