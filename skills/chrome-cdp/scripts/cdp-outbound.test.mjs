// node --test skills/chrome-cdp/scripts/cdp-outbound.test.mjs
//
// The outbound hold on `amux cdp` (owner, 12-11 via mxp-tubescience). Every
// command that can put words on a page asks POST /api/outbound/check first;
// outboundAction decides which commands those are and what the server sees.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { outboundAction } from './cdp.mjs';

test('typing and script are checked; reads and navigation are not', () => {
  assert.deepEqual(outboundAction('type', ['hi']), { action: 'type', script: '' });
  const post = "fetch('/api/chat.postMessage', {method:'POST'})";
  assert.deepEqual(outboundAction('eval', [post]), { action: 'eval', script: post });
  for (const cmd of ['list', 'snap', 'shot', 'html', 'nav', 'net']) {
    assert.equal(outboundAction(cmd, ['x']), null, cmd);
  }
});

test('evalraw: input and DOM writes read as typing, script as eval', () => {
  assert.equal(outboundAction('evalraw', ['Input.insertText', '{"text":"hi"}']).action, 'type');
  assert.equal(outboundAction('evalraw', ['Input.dispatchKeyEvent', '{"type":"keyDown","text":"h"}']).action, 'type');
  assert.equal(outboundAction('evalraw', ['Input.dispatchKeyEvent', '{"type":"keyDown","key":"Enter"}']), null);
  assert.equal(outboundAction('evalraw', ['DOM.setAttributeValue', '{}']).action, 'type');
  const ev = outboundAction('evalraw', ['Runtime.evaluate', '{"expression":"fetch(u,{method:\'POST\'})"}']);
  assert.equal(ev.action, 'eval');
  assert.match(ev.script, /fetch/);
  assert.equal(outboundAction('evalraw', ['DOM.getDocument', '{}']), null);
});
