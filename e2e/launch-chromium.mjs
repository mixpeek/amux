// Chromium aborts at launch (SIGTRAP) inside Codex's macOS sandbox, and macOS
// files a crash report for every attempt: 15 in 9 seconds on 2026-12-21, from
// one `node --test e2e/*.test.mjs` in a Codex app thread. Say so before the
// launch instead. Codex sets CODEX_SANDBOX=seatbelt for what it sandboxes.
import { chromium } from 'playwright';

export function sandboxRefusal(env = process.env) {
  return env.CODEX_SANDBOX === 'seatbelt'
    ? 'browser_launch_refused_in_sandbox: Chromium cannot start inside the Codex sandbox; rerun this test outside it'
    : '';
}
export async function launchChromium(options = {}) {
  const why = sandboxRefusal();
  if (why) { console.error(why); throw new Error(why); }
  return chromium.launch(options);
}
