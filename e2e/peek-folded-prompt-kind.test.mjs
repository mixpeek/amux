// A prompt Claude Code folds on redraw ("… +5 lines") keeps its sender. The owner,
// 2026-12-12 1:00 PM: a queued message read Human in peek and Unclassified
// after `amux attach` redrew the pane at another width.
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { test } from 'node:test';
const app = readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const fn = name => {
  const i = app.indexOf('function ' + name + '('); let d = 0;
  for (let k = app.indexOf('{', i); k < app.length; k++) { if (app[k] === '{') d++; else if (app[k] === '}' && --d === 0) return app.slice(i, k + 1); }
};
const norm = new Function('_peekGeminiPrompts', fn('_peekPromptNormalized') + '\nreturn _peekPromptNormalized;')(() => false);
const sent = 'More context: What their bug reports say\n\n  - Learning on a timer learns half-typed words. TypeWhisper hit this and now learns only on Return, Tab or a focus change.\n  - Everyday-word swaps: OpenWhispr learned "what" from an edit of "why" before it added a common-word list.\n  - Numbers: TypeWhisper offered "90%"';

test('the fold marker is dropped, so the drawn part is a prefix of the sent message', () => {
  const drawn = '❯ More context: What their bug reports say\n\n  - Learning on a timer learns half-typed words. TypeWhisper hit this and now\nlearns only on Return, Tab or a focus change.\n  - Everyday-word swaps: OpenWhispr learned "what" from an edit of "why"\n… +5 lines';
  assert.ok(norm(sent).startsWith(norm(drawn)), norm(drawn));
  assert.ok(!norm(drawn).includes('+5 lines'));
});
test('the expand hint after the marker goes too, and text that only mentions lines stays', () => {
  assert.equal(norm('❯ read the log … +12 lines (ctrl+o to expand)'), 'read the log');
  assert.equal(norm('❯ add 5 lines to the file'), 'add 5 lines to the file');
});
