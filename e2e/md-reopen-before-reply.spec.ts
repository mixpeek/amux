// A markdown file closed and opened again before the live room's first reply
// arrived: the late reply went into the new document too, so the text was there
// twice, and the server saved it twice over (nightly CI, file-view-bottom.spec.ts,
// 2026-12-19). The room's messages are held back here until both joins are sent.
import { test, expect } from './fixtures';
import { mkdtemp, writeFile, readFile, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { cleanup } from './teardown';

test('a file reopened before its live room answered holds its text once', async ({ page }) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-md-reopen-'));
  const file = join(dir, 'plan.md'), text = '# Plan\n\nfirst\nlast\n';
  await writeFile(file, text);
  const held: (() => void)[] = [];
  let holding = false, joins = 0;
  await page.routeWebSocket(/\/api\/rt(\?.*)?$/, ws => {
    const server = ws.connectToServer();
    ws.onMessage(m => { const j = JSON.parse(String(m)); if (j.t === 'join' && String(j.room).endsWith('plan.md')) joins++; server.send(m); });
    server.onMessage(m => { if (holding) held.push(() => ws.send(m)); else ws.send(m); });
  });
  try {
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).openFilePreview === 'function');
    // Connected first, on another file, so each join below goes out at once.
    await writeFile(join(dir, 'other.md'), '# Other\n');
    const open = (f: string) => page.evaluate(p => { (window as any).openFilePreview(p); }, f);
    const live = () => page.evaluate(() => { const l = (0, eval)('_mdxLive'); return l.h && l.h.isReady() ? l.path : ''; });
    await open(join(dir, 'other.md'));
    await expect.poll(live, { timeout: 20_000 }).toContain('other.md');
    holding = true;
    for (const n of [1, 2]) {
      await page.evaluate(() => (window as any).dismissFilePreview());
      await open(file);
      await expect.poll(() => joins, { timeout: 15_000 }).toBe(n);
    }
    // Both answers are on their way before either is delivered.
    await expect.poll(() => held.length).toBeGreaterThanOrEqual(6);
    holding = false;
    held.splice(0).forEach(f => f());
    await expect.poll(live, { timeout: 15_000 }).toContain('plan.md');
    await page.waitForTimeout(1500);   // the server writes a room to its file within a second
    expect.soft(await page.evaluate(() => (document.getElementById('file-edit-ta') as HTMLTextAreaElement).value), 'the editor').toBe(text);
    expect(await readFile(file, 'utf8'), 'the file on disk').toBe(text);
  } finally { await cleanup('remove temp folder', () => rm(dir, { recursive: true, force: true })); }
});
