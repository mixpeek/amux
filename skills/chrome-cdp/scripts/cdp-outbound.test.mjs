// node --test skills/chrome-cdp/scripts/cdp-outbound.test.mjs
//
// The outbound hold on `amux cdp` (owner, 12-11 via mxp-tailspin). Every
// command that can put words on a page asks POST /api/outbound/check first;
// outboundAction decides which commands those are and what the server sees.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { outboundAction } from './cdp.mjs';

test('typing and script are checked; reads and navigation are not', () => {
  assert.deepEqual(outboundAction('type', ['hi']), { action: 'type', script: '' });
  const post = "fetch('/api/chat.postMessage', {method:'POST'})";
  assert.deepEqual(outboundAction('eval', [post]), { action: 'eval', script: post });
  for (const cmd of ['list', 'snap', 'shot', 'html', 'net']) {
    assert.equal(outboundAction(cmd, ['x']), null, cmd);
  }
});

test('a click or an Enter is checked for the form it may submit', () => {
  assert.deepEqual(outboundAction('click', ['#send']), { action: 'click', selector: '#send' });
  assert.deepEqual(outboundAction('clickxy', ['10', '20']), { action: 'click', x: 10, y: 20 });
  assert.deepEqual(outboundAction('evalraw', ['Input.dispatchKeyEvent', '{"type":"keyDown","key":"Enter"}']), { action: 'key', key: 'Enter' });
  assert.deepEqual(outboundAction('evalraw', ['Input.dispatchKeyEvent', '{"type":"keyDown","key":"Enter","text":"\\r"}']), { action: 'key', key: 'Enter' }, 'an Enter with text is not typing');
  assert.deepEqual(outboundAction('loadall', ['button[type=submit]']), { action: 'click', selector: 'button[type=submit]' });
  assert.deepEqual(outboundAction('nav', ['https://a.test/']), { action: 'navigate', to: 'https://a.test/' });
  assert.deepEqual(outboundAction('evalraw', ['Input.dispatchMouseEvent', '{"type":"mousePressed","x":1,"y":2}']), { action: 'click', x: 1, y: 2 });
  assert.equal(outboundAction('evalraw', ['Input.dispatchMouseEvent', '{"type":"mouseMoved","x":1,"y":2}']), null);
});

test('evalraw: input and DOM writes read as typing, script as eval', () => {
  assert.equal(outboundAction('evalraw', ['Input.insertText', '{"text":"hi"}']).action, 'type');
  assert.equal(outboundAction('evalraw', ['Input.dispatchKeyEvent', '{"type":"keyDown","text":"h"}']).action, 'type');
  assert.equal(outboundAction('evalraw', ['Input.dispatchKeyEvent', '{"type":"keyDown","key":"Tab"}']), null);
  assert.equal(outboundAction('evalraw', ['DOM.setAttributeValue', '{}']).action, 'type');
  const ev = outboundAction('evalraw', ['Runtime.evaluate', '{"expression":"fetch(u,{method:\'POST\'})"}']);
  assert.equal(ev.action, 'eval');
  assert.match(ev.script, /fetch/);
  assert.equal(outboundAction('evalraw', ['DOM.getDocument', '{}']), null);
});
