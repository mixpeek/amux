import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { launchChromium, sandboxRefusal } from './launch-chromium.mjs';

test('inside the Codex sandbox the browser is refused before it starts', async () => {
  assert.equal(sandboxRefusal({}), '');
  const was = process.env.CODEX_SANDBOX;
  process.env.CODEX_SANDBOX = 'seatbelt';
  // An executable that cannot exist: reaching the launch would say so instead.
  try { await assert.rejects(launchChromium({ executablePath: '/nonexistent' }), /browser_launch_refused_in_sandbox/); }
  finally { if (was === undefined) delete process.env.CODEX_SANDBOX; else process.env.CODEX_SANDBOX = was; }
});

test('every node test here starts its browser through launchChromium', () => {
  const dir = new URL('.', import.meta.url);
  const files = readdirSync(dir).filter((f) => f.endsWith('.test.mjs'));
  assert.ok(files.length > 3, 'the folder was read');
  const direct = files.filter((f) => f !== 'launch-chromium.test.mjs' && /chromium\.launch\(/.test(readFileSync(new URL(f, dir), 'utf8')));
  assert.deepEqual(direct, []);
});
