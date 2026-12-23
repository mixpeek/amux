// node --test skills/chrome-cdp/scripts/cdp-focus.test.mjs
//
// A worker's tab lives in a minimized window of the owner's Chrome, and Chrome
// throttles an unfocused page: a Google sign-in hung and buttons did nothing
// until focus emulation was turned on by hand (2026-12-23). Every tab daemon
// now turns it on when it attaches; CDP_FOCUS_EMULATION=0 opts out.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { emulateFocus } from './cdp.mjs';

function fake(fail = false) {
  const sent = [];
  return {
    sent,
    async send(method, params, sid) {
      sent.push({ method, params, sid });
      if (fail) throw new Error('not supported');
      return {};
    },
  };
}

test('focus emulation is turned on for the attached session by default', async () => {
  const c = fake();
  const r = await emulateFocus(c, 'sess-1', {});
  assert.equal(r.verdict, 'cdp_focus_emulation_on');
  assert.deepEqual(c.sent, [{ method: 'Emulation.setFocusEmulationEnabled', params: { enabled: true }, sid: 'sess-1' }]);
});

test('CDP_FOCUS_EMULATION=0 sends nothing and says so', async () => {
  const c = fake();
  const r = await emulateFocus(c, 'sess-1', { CDP_FOCUS_EMULATION: '0' });
  assert.equal(r.verdict, 'cdp_focus_emulation_off');
  assert.equal(c.sent.length, 0);
});

test('a browser that refuses the command reports failed instead of throwing', async () => {
  const r = await emulateFocus(fake(true), 'sess-1', {});
  assert.equal(r.verdict, 'cdp_focus_emulation_failed');
  assert.match(r.error, /not supported/);
});

test('the tab daemon calls it right after attaching', () => {
  const src = readFileSync(new URL('./cdp.mjs', import.meta.url), 'utf8');
  const daemon = src.slice(src.indexOf('async function runDaemon('), src.indexOf('async function autoSync('));
  assert.match(daemon, /Target\.attachToTarget[\s\S]*await emulateFocus\(cdp, sessionId\)/);
});
