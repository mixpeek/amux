import { spawn } from 'child_process';
import * as fs from 'fs';
import * as https from 'https';
import * as net from 'net';
import * as os from 'os';
import * as path from 'path';

/**
 * A second amux server for one test, with a home of its own.
 *
 * Every spec of a project shares one server, so a test that changes a setting
 * of the whole server changes it under the specs running beside it. The test
 * that moves the recordings folder did that: about one gate run in three, a
 * recording made elsewhere never synced, or that test's own never did, and it
 * read as "recorder.spec is flaky" (2026-12-25). Such a test starts its own.
 *
 * It is the same binary and environment as the project's server, which
 * playwright.config.ts hands to its workers in AMUX_E2E_SERVER_ENV.
 */
export async function startOwnServer(): Promise<{ url: string; home: string; stop: () => Promise<void> }> {
  const base = JSON.parse(process.env.AMUX_E2E_SERVER_ENV || '{}') as Record<string, string>;
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'amux-e2e-own-'));
  const port = await freePort();
  const p = spawn('bash', [path.join(__dirname, 'serve-head.sh')], {
    env: { ...process.env, ...base, AMUX_HOME: home, AMUX_RS_PORT: String(port), CLAUDE_CONFIG_DIR: path.join(home, 'claude-config') } as NodeJS.ProcessEnv,
    stdio: ['ignore', 'pipe', 'pipe'],
    detached: true,
  });
  let said = '';
  for (const s of [p.stdout, p.stderr]) s.on('data', (d) => { said = (said + d).slice(-4000); });
  const stop = async () => {
    const gone = new Promise<void>((r) => (p.exitCode !== null || p.signalCode ? r() : p.once('exit', () => r())));
    try { process.kill(-p.pid!, 'SIGTERM'); } catch { /* already gone */ }
    const forced = setTimeout(() => { try { process.kill(-p.pid!, 'SIGKILL'); } catch { /* already gone */ } }, 5000);
    await gone;
    clearTimeout(forced);
    fs.rmSync(home, { recursive: true, force: true });
  };
  const url = `https://localhost:${port}`;
  for (let i = 0; i < 300; i++) {
    if (await healthy(url)) return { url, home, stop };
    if (p.exitCode !== null) break;
    await new Promise((r) => setTimeout(r, 200));
  }
  await stop();
  throw new Error(`a server of the test's own did not start on ${port}:\n${said}`);
}

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const s = net.createServer();
    s.once('error', reject);
    s.listen(0, '127.0.0.1', () => { const { port } = s.address() as net.AddressInfo; s.close(() => resolve(port)); });
  });
}

function healthy(url: string): Promise<boolean> {
  return new Promise((resolve) => {
    const r = https.get(`${url}/health`, { rejectUnauthorized: false, timeout: 2000 }, (res) => { res.resume(); resolve(res.statusCode === 200); });
    r.on('error', () => resolve(false));
    r.on('timeout', () => { r.destroy(); resolve(false); });
  });
}
