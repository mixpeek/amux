// The Models tab drew "Done." over two results reading "undefined" (owner's
// screenshot, 2026-12-16). Cause: POST /api/inference/run went through the
// global offline outbox. A first run on a device downloads the model and
// outlives the outbox's 15 s bound, so the page aborted it, queued it, and
// handed the tab the outbox's synthetic {ok:true,queued:true}; the renderer
// then printed String(JSON.stringify(undefined)).
//
// This executes the SHIPPED functions from app.js: the outbox's queue
// predicate, the outbox's own synthetic response, and the tab's result view
// and renderer, fed the shapes every runtime really sends.
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';
const require = createRequire(import.meta.url);
const { parse } = require('espree');
const source = readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const ast = parse(source, { ecmaVersion: 'latest', range: true });
const fn = name => {
  const node = ast.body.find(n => n.type === 'FunctionDeclaration' && n.id.name === name);
  assert.ok(node, 'shipped function exists: ' + name);
  return source.slice(...node.range);
};
const decl = name => {
  const node = ast.body.find(n => n.type === 'VariableDeclaration' && n.declarations.some(d => d.id.name === name));
  assert.ok(node, 'shipped declaration exists: ' + name);
  return source.slice(...node.range);
};

function context() {
  const elements = new Map();
  const tracked = [];
  const ctx = vm.createContext({
    Response, JSON, Math, Object, Array, Number, String, console,
    location: { origin: 'https://amux.test' },
    esc: s => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/"/g, '&quot;'),
    amuxTrack: (kind, data) => tracked.push({ kind, ...data }),
    document: { getElementById: id => { if (!elements.has(id)) elements.set(id, { innerHTML: '', textContent: '' }); return elements.get(id); } },
  });
  for (const n of ['_OUTBOX_ANSWER_NOW_ROUTES', '_OUTBOX_NOW', '_OUTBOX_SKIP', '_OUTBOX_METHODS', '_OUTBOX_ANSWER_NOW', '_mdl']) vm.runInContext(decl(n), ctx);
  for (const n of ['_outboxQueueable', '_outboxAccepted', '_mdlResultView', '_mdlRenderResults']) vm.runInContext(fn(n), ctx);
  // `const` declarations live in the context's script scope, not on its global.
  return { ctx, elements, tracked };
}

test('a model run never waits in the offline outbox', () => {
  const { ctx } = context();
  const post = { method: 'POST', body: '{}' };
  for (const p of ['/api/inference/run', '/api/inference/runners/result', '/api/inference/ollama/pull', '/api/inference/models', '/api/inference/models/x/install']) {
    assert.equal(ctx._outboxQueueable(p, post), false, p + ' must reach the server or fail, never be queued');
    assert.ok(vm.runInContext('_OUTBOX_ANSWER_NOW', ctx).test(p), p + ' queued by an older page is dropped at load');
  }
  assert.equal(ctx._outboxQueueable('/api/inference/models/x', { method: 'DELETE' }), false);
  // The predicate still queues what it should: the change is scoped.
  assert.equal(ctx._outboxQueueable('/api/board/TASK-1', { method: 'PATCH', body: '{}' }), true);
});

test("the outbox's queued placeholder is shown as a failure, never as a result", async () => {
  const { ctx } = context();
  const placeholder = await ctx._outboxAccepted().json();
  assert.equal(placeholder.ok, true, 'the placeholder says ok, which is what fooled the old renderer');
  const v = ctx._mdlResultView(placeholder);
  assert.equal(v.ok, false);
  assert.equal(v.unusable, true);
  assert.doesNotMatch(v.headline, /undefined/);
  // Marked as queued by _mdlJson (it reads X-Amux-Outbox), it says what happened.
  const q = ctx._mdlResultView({ ...placeholder, ok: false, queued: true });
  assert.match(q.headline, /never reached the server/);
});

test('every runtime shape renders visible labels and scores', () => {
  const { ctx, elements, tracked } = context();
  const meta = { target: 'mac-n2t3u8gd', kind: 'mac', model: 'Xenova/mobilebert-uncased-mnli', latency_ms: 812 };
  const cases = [
    // The server's normalized reply from a device runner.
    [{ ok: true, ...meta, output: { label: 'negative', scores: { negative: 0.912, positive: 0.05, neutral: 0.038 } } }, 'label', 'negative'],
    // The raw zero-shot pipeline shape an older server passed straight through.
    [{ ok: true, ...meta, output: { sequence: 's', labels: ['negative', 'positive'], scores: [0.9, 0.1] } }, 'label', 'negative'],
    // The raw text-classification pipeline shape.
    [{ ok: true, ...meta, output: [{ label: 'NEGATIVE', score: 0.2 }, { label: 'POSITIVE', score: 0.8 }] }, 'label', 'POSITIVE'],
    // Ollama's classify answer (no scores).
    [{ ok: true, target: 'server', kind: 'server', model: 'smollm2:135m', output: { label: 'neutral' } }, 'label', 'neutral'],
    [{ ok: true, target: 'server', output: { text: 'Hello there' } }, 'text', 'Hello there'],
    [{ ok: true, target: 'browser-1', output: { embedding: [0.1, -0.2, 0.3], dims: 3 } }, 'embed', '3 dimensions'],
  ];
  for (const [r, kind, headline] of cases) {
    const v = ctx._mdlResultView(r);
    assert.equal(v.ok, true, JSON.stringify(r));
    assert.equal(v.kind, kind);
    assert.equal(v.headline, headline);
  }
  vm.runInContext('_mdl', ctx).results = cases.map(c => c[0]).concat([{ ok: true, target: 'mac-n2t3u8gd' }]);
  ctx._mdlRenderResults();
  const html = elements.get('mdl-results').innerHTML;
  assert.doesNotMatch(html, /undefined/, 'no result reads "undefined"');
  assert.match(html, /mdl-result-label">negative</);
  assert.match(html, /mdl-score-l">positive<\/span>.*mdl-score-v">0.05</s, 'scores are visible beside their labels');
  assert.match(html, /\[0\.100, -0\.200, 0\.300\]/, 'an embedding shows a preview');
  // The answer with no output fails visibly and says so in the log, once.
  assert.match(html, /data-mdl-ok="0"[^>]*>.*without a usable result/s);
  assert.deepEqual(tracked.map(t => t.kind), ['model_result_unusable']);
  ctx._mdlRenderResults();
  assert.equal(tracked.length, 1, 'a re-render does not report the same result twice');
});
