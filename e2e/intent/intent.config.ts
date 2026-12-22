// The intent-first acceptance set (docs/design/intent-first.md): nine use
// cases, each at desktop width and at 375px.
//
// Two ways to run:
// - Isolated (default): one server per viewport on a throwaway AMUX_HOME
//   holding the seeded household (household.mjs), with a stand-in helper model
//   (helper-stub.mjs) and chat helper (fake-helper-chat.py). Deterministic.
//     AMUX_E2E_SERVER_BIN=<binary> npx playwright test -c e2e/intent/intent.config.ts
// - Live: AMUX_INTENT_URL=https://localhost:<port> runs the same specs against a
//   running amux (the household demo instance, real model, real helpers),
//   with longer waits. `scripts/intent-household.sh` starts that instance.
//
// Every spec asserts no outside send happened (GET /api/email/log).
import { defineConfig } from '@playwright/test';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { buildHousehold } from './household.mjs';

const LIVE = process.env.AMUX_INTENT_URL || '';
// The servers below inherit this process's env (Playwright merges webServer.env
// over it), and a worker lane running the specs carries its OWN board switches:
// AMUX_BOARD_FORCE_ADHERENCE=0 at process level turned every helper's board off,
// so a helper's `amux board add` was refused with board_off. An empty value
// still reads as off, so the keys are removed, the same ones `amux land` unsets.
for (const k of ['AMUX_BOARD_FORCE_ADHERENCE', 'AMUX_BOARD_DELEGATION', 'AMUX_BOARD_STEERS', 'CC_AUTO_PICKUP',
  'CC_AUTO_CONTINUE', 'CC_STANDING_ORDERS', 'CC_BOARD_CONTINUE', 'AMUX_COMMAND_LIFECYCLE', 'AMUX_DISPATCH_BACKLOG_WHEN_IDLE']) delete process.env[k];
const OFFSET = Number(process.env.AMUX_E2E_PORT_OFFSET || 0) || 0;
const TARGETS = [
  { name: 'desktop', port: 18923 + OFFSET, viewport: { width: 1280, height: 800 } },
  { name: 'mobile', port: 18933 + OFFSET, viewport: { width: 375, height: 667 } },
];
const BIN = process.env.AMUX_E2E_SERVER_BIN || path.join(os.homedir(), '.amux/rust-build-target/debug/amux-server');
const DASH = process.env.AMUX_DASHBOARD_DIR || path.resolve(__dirname, '../../crates/amux-dashboard/static');

// Playwright evaluates this file in the runner and again in every worker
// process; the runner's homes are handed down through the environment so the
// servers and the specs agree on one home per target.
const homes: Record<string, string> = JSON.parse(process.env.AMUX_INTENT_HOMES || '{}');
if (!LIVE && !Object.keys(homes).length) {
  for (const t of TARGETS) {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), `amux-intent-${t.name}-`));
    fs.mkdirSync(path.join(home, 'mailboxes'), { recursive: true });
    const hh = buildHousehold();
    fs.writeFileSync(path.join(home, 'mailboxes', 'household.json'), JSON.stringify(hh.mailbox, null, 1));
    fs.writeFileSync(path.join(home, 'household-events.json'), JSON.stringify(hh.events));
    fs.writeFileSync(path.join(home, 'server.env'), '');
    fs.mkdirSync(path.join(home, 'tmux'), { recursive: true });
    // amux creates no helpers (owner, 2026-11-16), so the ones the stand-in
    // router names exist from the start, and `personal` takes the rest.
    fs.mkdirSync(path.join(home, 'sessions'), { recursive: true });
    for (const name of ['family-helper', 'family-money', 'meal-planner', 'personal']) {
      const dir = path.join(home, 'chat', name);
      fs.mkdirSync(dir, { recursive: true });
      fs.writeFileSync(path.join(home, 'sessions', `${name}.env`), `CC_DIR="${dir}"\nCC_WORKER_TYPE="chat"\nCC_CREATOR="amux"\n`);
    }
    homes[t.name] = home;
  }
  process.env.AMUX_INTENT_HOMES = JSON.stringify(homes);
}

export default defineConfig({
  testDir: '.',
  testMatch: /uc\d.*\.spec\.ts$/,
  timeout: LIVE ? 900_000 : 240_000,
  expect: { timeout: LIVE ? 600_000 : 30_000 },
  fullyParallel: false,
  workers: LIVE ? 1 : 2,
  retries: 0,
  reporter: [['list'], ['json', { outputFile: path.join(os.tmpdir(), `amux-intent-report-${process.pid}.json`) }]],
  use: { ignoreHTTPSErrors: true, serviceWorkers: 'block', trace: 'retain-on-failure', screenshot: 'only-on-failure' },
  projects: TARGETS.map((t) => ({
    name: t.name,
    use: {
      baseURL: LIVE || `https://localhost:${t.port}`,
      viewport: t.viewport,
      ...(t.name === 'mobile' ? { isMobile: true, hasTouch: true, deviceScaleFactor: 2 } : {}),
    },
    metadata: { home: homes[t.name] || '' },
  })),
  webServer: LIVE
    ? undefined
    : TARGETS.map((t) => ({
        command: BIN,
        url: `https://localhost:${t.port}/health`,
        ignoreHTTPSErrors: true,
        reuseExistingServer: false,
        timeout: 120_000,
        stdout: 'ignore',
        stderr: 'pipe',
        env: {
          AMUX_HOME: homes[t.name],
          AMUX_RS_PORT: String(t.port),
          AMUX_RS_BIND: '127.0.0.1',
          AMUX_NO_SELF_ADOPT: '1',
          AMUX_DASHBOARD_DIR: DASH,
          AMUX_HELPER_CLI: path.join(__dirname, 'helper-stub.mjs'),
          AMUX_CHAT_CLAUDE_BIN: path.join(__dirname, 'fake-helper-chat.py'),
          // The stand-ins answer; no real model is reachable from this server.
          ANTHROPIC_API_KEY: '',
          AMUX_HELPER_MODEL: 'haiku',
          CLAUDE_CONFIG_DIR: path.join(homes[t.name], 'claude-config'),
          AMUX_VAULT_KEYSTORE: 'file',
          TMUX: '',
          TMUX_TMPDIR: path.join(homes[t.name], 'tmux'),
        },
      })),
});
