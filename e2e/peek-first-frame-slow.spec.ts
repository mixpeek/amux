import { test, expect } from './fixtures';

// A worker this device has never shown, whose first peek request fails. If the
// server's event stream spoke in the last 25 s, the server is up and only that
// request was slow: the view says so instead of "unreachable" (owner, 12-05:
// "This keeps happening fix it"). With the stream silent it still says
// unreachable. Both write a first-frame-missing beacon with their verdict.
for (const alive of [true, false]) {
  test(`a failed first peek says ${alive ? 'busy, not unreachable, while the server is up' : 'unreachable when the server is silent'}`, async ({ page }, info) => {
    const name = `slowpeek-${alive ? 'up' : 'down'}`;
    const beacons: any[] = [];
    await page.route('**/api/client-debug', route => {
      const d = route.request().postDataJSON();
      if (d?.kind === 'peek-poll' && d?.action === 'first-frame-missing') beacons.push(d);
      return route.fulfill({ json: { ok: true } });
    });
    await page.route(`**/api/sessions/${name}/peek*`, route => route.abort('connectionrefused'));
    // The event stream is held so only the test sets when the server last spoke.
    await page.route('**/api/events*', route => route.abort('connectionrefused'));
    // A worker list that arrives is the server speaking too, and on a busy
    // machine one landed after the test had set the silence.
    if (!alive) await page.route(/\/api\/sessions(?:\?.*)?$/, route => route.abort('connectionrefused'));
    await page.goto('/');
    await page.evaluate(({ name, alive }) => {
      (0, eval)(`sessions.push({name:${JSON.stringify(name)},dir:'/tmp/slowpeek',status:'idle',running:true})`);
      // The event stream's last word: now, or a minute ago.
      (0, eval)(`_lastDataTime = Date.now() - ${alive ? 1000 : 60000}`);
      (window as any).openPeek(name);
    }, { name, alive });
    const body = page.locator('#peek-body');
    if (alive) {
      await expect(body).toContainText('The server is up but slow to send it');
      await expect(body).not.toContainText('unreachable');
      await expect(page.locator('#peek-status')).toContainText('server is busy');
    } else {
      await expect(body).toContainText('The server is unreachable and retrying');
    }
    await expect.poll(() => JSON.stringify(beacons)).toContain(alive ? 'peek_slow_server_alive' : 'peek_server_unreachable');
    await page.screenshot({ path: info.outputPath(`peek-first-frame-${alive ? 'busy' : 'down'}.png`) });
  });
}
