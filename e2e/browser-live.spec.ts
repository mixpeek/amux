import { test, expect } from './fixtures';

// Chrome's half is tested in api/browser_live.rs. This is the tab's: pictures
// arrive without polling, and the mouse and keys go out as presses.
test('the Browser tab shows the page live and sends the mouse and keys to it', async ({ page, hasTouch }, info) => {
  const phone = info.project.name !== 'desktop';
  const sent: any[] = [], polled: string[] = [];
  let socket: any, opened = 0;
  const control = { session: 'seller', taken_over: false, worker_active: false, refused: 0 };
  await page.route('**/api/browser/control*', r => r.fulfill({ contentType: 'application/json', body: JSON.stringify({ open: [{ session: 'seller', profile: 'shop' }], control }) }));
  await page.route('**/api/browser/routing/request', async route => {
    const { verb } = route.request().postDataJSON();
    polled.push(verb);
    await route.fulfill({ contentType: 'application/json', body: JSON.stringify({ ok: true, running: true, path: '/tmp/x.png', width: 800, height: 600, control }) });
  });
  const picture = (colour: string) => page.evaluate(async c => {
    const k = document.createElement('canvas'); k.width = 800; k.height = 600;
    const g = k.getContext('2d')!; g.fillStyle = c; g.fillRect(0, 0, 800, 600);
    return k.toDataURL('image/jpeg').split(',')[1];
  }, colour).then(b => Buffer.from(b, 'base64'));
  await page.routeWebSocket(/\/api\/browser\/live/, ws => {
    opened++; socket = ws;
    expect(new URL(ws.url()).searchParams.get('session')).toBe('seller');
    ws.onMessage(m => { sent.push(JSON.parse(String(m))); });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._bwStreamOpen === 'function');
  const red = await picture('#c00'), blue = await picture('#00c');
  await page.evaluate(() => (window as any).switchView('browser'));
  if (phone) await page.locator('#bw-watch').selectOption('seller');
  else await page.locator('#bw-tabs [data-session="seller"][role="tab"]').click();
  await expect.poll(() => opened).toBe(1);
  socket.send(JSON.stringify({ t: 'size', w: 800, h: 600 }));
  socket.send(red);
  await expect(page.locator('#bw-viewport')).toHaveAttribute('data-live', '');
  await expect.poll(() => sent.filter(m => m.t === 'ack').length).toBe(1);
  socket.send(blue);
  await expect.poll(() => sent.filter(m => m.t === 'ack').length).toBe(2);

  // Live means nothing is polled any more.
  const before = polled.length;
  await page.waitForTimeout(2200);
  expect(polled.length - before).toBeLessThanOrEqual(1);

  const img = page.locator('#bw-img'), box = (await img.boundingBox())!;
  expect(Math.abs(box.width / box.height - 800 / 600)).toBeLessThan(0.05);
  await page.screenshot({ path: info.outputPath('live.png') });
  const win = page.viewportSize()!;
  expect(box.y + box.height, 'the whole page is in the window').toBeLessThanOrEqual(win.height);
  if (phone) expect(box.width, 'as wide as the phone allows').toBeGreaterThan(win.width * 0.8);
  // It said how big to make the pictures: no wider than this window can show.
  const view = sent.find(m => m.t === 'view');
  expect(view.w).toBeGreaterThan(win.width * 0.5);
  expect(view.w).toBeLessThanOrEqual(win.width * 2);
  const inputs = () => sent.filter(m => !['ack', 'move', 'view'].includes(m.t));

  const px = box.width / 4, py = box.height / 4;
  if (hasTouch) await img.tap({ position: { x: px, y: py } });
  else await img.click({ position: { x: px, y: py } });
  await expect.poll(() => inputs().map(m => m.t)).toEqual(['down', 'up']);
  expect(Math.abs(inputs()[0].x - 200)).toBeLessThan(4);
  expect(Math.abs(inputs()[0].y - 150)).toBeLessThan(4);

  if (!phone) {
    sent.length = 0;
    await page.mouse.move(box.x + 50, box.y + 50);
    await page.mouse.down();
    await page.mouse.move(box.x + 150, box.y + 60, { steps: 4 });
    await page.mouse.up();
    await expect.poll(() => sent.filter(m => m.t === 'up').length).toBe(1);
    expect(sent.some(m => m.t === 'move')).toBe(true);
    await page.mouse.wheel(0, 300);
    await expect.poll(() => sent.filter(m => m.t === 'wheel').reduce((n, m) => n + m.dy, 0)).toBe(300);
  }

  sent.length = 0;
  await page.locator('#bw-viewport').focus();
  for (const k of ['h', 'Shift+A', 'Enter', 'Shift+Tab', 'Control+a', 'Control+k']) await page.keyboard.press(k);
  await expect.poll(() => sent.filter(m => m.t === 'key').map(m => m.key)).toEqual(['h', 'A', 'Enter', 'shift+Tab', 'mod+a']);
  await page.evaluate(() => {
    const d = new DataTransfer(); d.setData('text/plain', 'pasted words');
    document.getElementById('bw-viewport')!.dispatchEvent(new ClipboardEvent('paste', { clipboardData: d, bubbles: true, cancelable: true }));
  });
  if (info.project.name !== 'ios-safari') await expect.poll(() => sent.find(m => m.t === 'text')?.text).toBe('pasted words');

  // The socket goes: the pictures come back by themselves.
  const then = polled.length;
  await socket.close();
  await expect.poll(() => polled.length).toBeGreaterThan(then);
  await expect(page.locator('#bw-viewport')).not.toHaveAttribute('data-live', '');
});
