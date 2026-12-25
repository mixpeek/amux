import { expect, type Page } from '@playwright/test';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

// The recordings folder is ONE setting per server, and spec files run side by
// side against that server. Each test used to point it at a folder of its own,
// so a recording made in one test was filed in whichever folder another had
// just set: "0 files" in the folder it watched, or "no session with that id"
// when the switch came mid-recording (2026-12-18, five red in one gate run).
// So every test on a server sets the SAME temp folder and finds its own
// recording by id. Never the owner's real folder: the default lives in $HOME.
export async function useRecordingsDir(page: Page): Promise<{ dir: string; token: string }> {
  const home = Object.values(JSON.parse(process.env.AMUX_E2E_HOMES || '{}') as Record<string, string>)[0];
  const port = new URL(page.url()).port;
  const dir = path.join(home || os.tmpdir(), `amux-e2e-recordings-${port}`);
  fs.mkdirSync(dir, { recursive: true });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const saved = await page.request.post(new URL('/api/recordings/config', page.url()).href, { headers: { Authorization: `Bearer ${token}` }, data: { dir } });
  expect(saved.status(), await saved.text()).toBe(200);
  return { dir, token };
}
