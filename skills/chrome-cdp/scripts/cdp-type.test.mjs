// node --test skills/chrome-cdp/scripts/cdp-type.test.mjs
//
// `amux cdp type` said "Typed N characters" while the page's focus was on
// <body>, so an owner-approved Slack message read back empty six times
// (mxp-tubescience, OUT-25, 12-14). A fake connection stands in for the page:
// it answers the focus probe from `focus`, and Input.insertText grows the
// focused field only when one is editable and `takes` is true.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { typeStr } from './cdp.mjs';

// The probe's hash of the whole value (same djb2-xor as FOCUS_PROBE in cdp.mjs).
const hashOf = t => { let h = 5381; for (let i = 0; i < t.length; i++) h = ((h * 33) ^ t.charCodeAt(i)) >>> 0; return h; };

function page({ tag = 'DIV', editable = true, len = 0, frame = false, takes = true, selected = 0, atStart = false }) {
  const focus = { tag, editable, len, frame, text: 'x'.repeat(len) };
  const sent = [];
  return {
    sent,
    async send(method, params) {
      sent.push(method);
      if (method === 'Runtime.enable') return {};
      if (method === 'Runtime.evaluate') {
        const v = focus.frame ? { frame: true, tag: 'IFRAME' }
          : focus.editable ? { editable: true, tag: focus.tag, len: focus.len, hash: hashOf(focus.text) } : { editable: false, tag: focus.tag };
        return { result: { value: v } };
      }
      if (method === 'Input.insertText') {
        if (focus.editable && takes) {
          // A selection of `selected` characters is replaced by the typed text.
          focus.text = atStart ? params.text + focus.text.slice(selected)
            : focus.text.slice(0, focus.text.length - selected) + params.text;
          focus.len = focus.text.length;
        }
        return {};
      }
      throw new Error('unexpected ' + method);
    },
  };
}

test('text that lands in the focused field is reported with the length change', async () => {
  const p = page({ tag: 'DIV', len: 3 });
  const out = await typeStr(p, 's', 'hello');
  assert.match(out, /Typed 5 characters into <DIV> \(length 3 -> 8\)/);
});

test('nothing editable has focus: refused before anything is typed', async () => {
  const p = page({ tag: 'BODY', editable: false });
  await assert.rejects(typeStr(p, 's', 'hello'), /nothing editable has focus \(focus is on BODY\).*cdp_type_no_focus/);
  assert.ok(!p.sent.includes('Input.insertText'), 'no text was sent');
});

test('a field that does not take the text fails instead of reporting success', async () => {
  const p = page({ tag: 'DIV', len: 0, takes: false });
  await assert.rejects(typeStr(p, 's', 'hello'), /did not take them \(length 0 -> 0\).*cdp_type_not_landed/);
});

test('focus inside an iframe types and says it could not verify', async () => {
  const p = page({ frame: true });
  const out = await typeStr(p, 's', 'hi');
  assert.match(out, /into a frame \(not verified/);
});

test('typing over a selection that leaves the length equal still counts as landed', async () => {
  const p = page({ tag: 'DIV', len: 10, selected: 5 });
  const out = await typeStr(p, 's', 'hello');
  assert.match(out, /Typed 5 characters into <DIV> \(length 10 -> 10\)/);
});

// Land review, 12-16: the probe compared only the last 4000 characters, so a
// same-length replacement early in a long field read as "did not land".
test('a same-length replacement at the start of a long field counts as landed', async () => {
  const p = page({ tag: 'DIV', len: 6000, selected: 5, atStart: true });
  const out = await typeStr(p, 's', 'hello');
  assert.match(out, /Typed 5 characters into <DIV> \(length 6000 -> 6000\)/);
});
