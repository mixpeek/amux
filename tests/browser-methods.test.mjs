// Browser methods: the registry, the ladder and the OpAgent adapter.
//
// The adapter fixtures were produced by OpAgent's own Python
// (opagent_single_model/model_interface_llama_cpp.py, build_prompt and
// parse_model_response) for the inputs below, so these tests fail if the port
// drifts from what the published model was trained to read and write.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import * as opagent from '../scripts/browser-agents/opagent-v1.mjs';
import { ladder, outboundHost, pickAgent, run } from '../scripts/browser-route-driver.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const fixture = (n) => readFileSync(join(here, 'fixtures', n), 'utf8');
const image = { w: 1280, h: 800 };

test('the OpAgent prompt is byte-identical to the published Python', () => {
  const prompt = opagent.buildPrompt({
    task: 'Find the price of the blue mug', image,
    history: [
      { tool: 'click', action: { kind: 'click', x: 640, y: 400 } },
      { tool: 'type', action: { kind: 'type', text: 'blue mug', enter: true, x: 320, y: 80 } },
    ],
  });
  assert.equal(prompt, fixture('opagent-v1-prompt.txt'));
});

test('the OpAgent parser agrees with the published Python on every case', () => {
  const replies = [
    '<think>open search</think><tool_call>{"name": "click", "arguments": {"coords": [500, 250]}}</tool_call>',
    '<think>t</think><tool_call>{"name": "type", "arguments": {"coords": [100, 50], "content": "mug", "press_enter_after": 1}}</tool_call>',
    '{"name": "scroll", "arguments": {"direction": "up", "distance": 450}}',
    '<tool_call>{"name": "answer", "arguments": {"content": "$12"}}</tool_call>',
    'garbage',
  ];
  const py = JSON.parse(fixture('opagent-v1-parse.json'));
  replies.forEach((r, i) => {
    const js = opagent.parse(r, { image });
    const [pyThink, pyCall] = py[i];
    assert.equal(js.think, pyThink, `think, case ${i}`);
    if (pyCall === null) { assert.ok(js.error, `case ${i} has no action`); return; }
    if (pyCall.action_type === 'answer') { assert.deepEqual(js.done, { answer: pyCall.content }); return; }
    const a = js.action;
    if ('x' in pyCall) { assert.equal(a.x, pyCall.x, `x, case ${i}`); assert.equal(a.y, pyCall.y, `y, case ${i}`); }
    if (pyCall.action_type === 'type') { assert.equal(a.kind, 'type'); assert.equal(a.text, pyCall.text); assert.equal(a.enter, pyCall.press_enter); }
    if (pyCall.action_type === 'scroll') { assert.equal(a.kind, 'scroll'); assert.equal(a.dy, pyCall.direction === 'up' ? -pyCall.distance : pyCall.distance); }
  });
});

test('the request is an OpenAI-compatible chat call carrying the screenshot', () => {
  const body = opagent.request({ task: 't', screenshot_b64: 'AAAA', image, history: [], agent: { model: 'OpAgent-32B-Q4', max_tokens: 64 } });
  assert.equal(body.model, 'OpAgent-32B-Q4');
  assert.equal(body.max_tokens, 64);
  const parts = body.messages[0].content;
  assert.equal(parts[0].type, 'text');
  assert.equal(parts[1].image_url.url, 'data:image/png;base64,AAAA');
});

test('an OpenAI response object parses the same as its text', () => {
  const text = '<tool_call>{"name": "go_back", "arguments": {}}</tool_call>';
  assert.deepEqual(opagent.parse({ choices: [{ message: { content: text } }] }, { image }).action, { kind: 'back' });
});

test('the ladder is browser then computer, and the computer is on unless the owner turned it off', () => {
  assert.deepEqual(ladder({ methods: {}, config: {} }), ['amux', 'cua'], 'never set means on');
  assert.deepEqual(ladder({ methods: {}, config: { allow_cua: null } }), ['amux', 'cua'], 'the server sends null for never set');
  assert.deepEqual(ladder({ methods: { ladder: ['amux', 'cua'] }, config: { allow_cua: true } }), ['amux', 'cua']);
  assert.deepEqual(ladder({ methods: {}, config: { allow_cua: false } }), ['amux'], "the owner's off is kept");
  assert.deepEqual(ladder({ methods: { ladder: ['amux', 'cdp', 'cua'] }, config: {} }), ['amux', 'cdp', 'cua'], "an owner's own ladder can still name cdp");
  assert.deepEqual(ladder({ methods: { ladder: ['amux', 'cua', 'nope', 'amux'] }, config: {} }), ['amux', 'cua'], 'unknown and repeated names drop');
});

// A stand-in amux server: the driver's own HTTP calls, no browser and no desktop.
async function withServer(answer, fn) {
  const calls = [];
  const server = createServer(async (req, res) => {
    let text = ''; for await (const c of req) text += c;
    const call = { path: req.url, body: text ? JSON.parse(text) : {} };
    calls.push(call);
    const [status, body] = answer(call) || [200, { ok: true }];
    res.statusCode = status; res.setHeader('Content-Type', 'application/json'); res.end(JSON.stringify(body));
  });
  await new Promise(r => server.listen(0, '127.0.0.1', r));
  const home = mkdtempSync(join(tmpdir(), 'amux-route-'));
  const ctx = (over = {}) => ({ base: `http://127.0.0.1:${server.address().port}`, home, session: 'two-surfaces', config: { native_profile: 'shop' }, methods: {}, ...over });
  try { return await fn({ ctx, calls, home }); } finally { await new Promise(r => server.close(r)); rmSync(home, { recursive: true, force: true }); }
}
const url = 'https://shop.example/cart';

test('advance opens the same page on the computer, with the same profile, and then there is nowhere further', async () => {
  await withServer(c => c.path === '/api/browser/start' ? [200, { ok: true, profile: 'shop' }] : null, async ({ ctx, calls }) => {
    const go = (verb, body) => run({ context: ctx(), verb, body });
    assert.equal((await go('start', { url, profile: 'shop' })).route.backend, 'amux');
    const moved = await go('advance', { reason: 'bot check' });
    assert.equal(moved.route.backend, 'cua', JSON.stringify(moved));
    assert.deepEqual(calls.find(c => c.path === '/api/computer/open').body, { url, profile: 'shop', session: 'two-surfaces' });
    assert.ok(moved.route.attempts.every(a => a.backend !== 'cdp'));
    assert.match((await go('advance', { reason: 'still blocked' })).error, /final configured route/);
  });
});

test("a computer the owner turned off, or outside the worker's scope, is not reached", async () => {
  const native = c => c.path === '/api/browser/start' ? [200, { ok: true, profile: 'shop' }] : null;
  await withServer(native, async ({ ctx, calls }) => {
    const off = { config: { native_profile: 'shop', allow_cua: false } };
    await run({ context: ctx(off), verb: 'start', body: { url } });
    assert.match((await run({ context: ctx(off), verb: 'advance', body: { reason: 'x' } })).error, /final configured route/);
    const denied = await run({ context: ctx({ cua_access: { allowed: false, reason: 'outside scope' } }), verb: 'advance', body: { reason: 'x' } });
    assert.equal(denied.status, 403);
    const other = await run({ context: ctx({ identity: 'a@example.test', cua_identity: 'b@example.test' }), verb: 'start', body: { url } });
    assert.equal(other.route.backend, 'amux');
    const mismatch = await run({ context: ctx({ cua_identity: 'b@example.test' }), verb: 'advance', body: { reason: 'x' } });
    assert.equal(mismatch.status, 403, 'another account is never substituted');
    assert.ok(!calls.some(c => c.path.startsWith('/api/computer/')));
  });
});

test('a browser that cannot start goes straight to the computer', async () => {
  await withServer(c => c.path === '/api/browser/start' ? [503, { error: 'Chrome did not start' }] : null, async ({ ctx }) => {
    const r = await run({ context: ctx(), verb: 'start', body: { url } });
    assert.deepEqual(r.route.attempts.map(a => [a.backend, a.verdict]), [['amux', 'failed'], ['cua', 'ready']]);
  });
});

test('looking leaves a route untouched, and a click marks it, so it no longer moves by itself', async () => {
  await withServer(c => c.path === '/api/browser/start' ? [200, { ok: true, profile: 'shop' }] : null, async ({ ctx }) => {
    const act = b => run({ context: ctx(), verb: 'action', body: b });
    await run({ context: ctx(), verb: 'start', body: { url } });
    assert.equal((await act({ action: 'scroll', dy: 300 })).route.touched, undefined);
    assert.equal((await act({ action: 'click', ref: 'e1' })).route.touched, true);
    assert.equal((await run({ context: ctx(), verb: 'state', body: {} })).route.touched, true, 'kept in the receipt');
    assert.equal((await run({ context: ctx(), verb: 'start', body: { url } })).route.touched, undefined, 'a new page starts clean');
  });
});

test('a route opened on cdp before it left the ladder advances to the computer', async () => {
  await withServer(() => null, async ({ ctx, home }) => {
    const dir = join(home, 'browser-routing', 'sessions'); mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, createHash('sha256').update('two-surfaces').digest('hex').slice(0, 24) + '.json'),
      JSON.stringify({ backend: 'cdp', profile: 'Profile 1', selected_profile: 'shop', url, cdp_port: 1, attempts: [] }));
    assert.equal((await run({ context: ctx(), verb: 'advance', body: { reason: 'x' } })).route.backend, 'cua');
  });
});

// The server answers these verbs itself while a route is on the amux browser
// (api/browser_routing.rs as_route_reply); this fixture holds both to one shape.
test('the driver gives the replies the server gives', async () => {
  for (const c of JSON.parse(fixture('route-parity.json'))) {
    await withServer(() => [c.status, c.browser], async ({ ctx }) => {
      const got = await run({ context: ctx({ running: c.route }), verb: 'state', body: {} });
      assert.deepEqual(JSON.parse(JSON.stringify(got)), c.reply, c.name);
    });
  }
});

test('a step the server already ran and saw fail is never run again', async () => {
  await withServer(c => c.path === '/api/browser/start' ? [200, { ok: true, profile: 'shop' }] : null, async ({ ctx, calls }) => {
    await run({ context: ctx(), verb: 'start', body: { url } });
    const r = await run({ context: ctx({ native_failed: { status: 504, error: 'timed out', payload: {} } }), verb: 'action', body: { action: 'click', ref: 'e1' } });
    assert.equal(r.status, 409);
    assert.equal(r.route.backend, 'cua', 'moved on');
    assert.ok(!calls.some(c => c.path === '/api/browser/action'), 'the click was not sent again');
  });
});

test('advance opens the page the browser is on now, not the one it started on', async () => {
  const now = 'https://shop.example/checkout?step=2';
  await withServer(c => c.path === '/api/browser/start' ? [200, { ok: true, profile: 'shop' }] : c.path === '/api/browser/action' ? [200, { ok: true, data: { result: now } }] : null, async ({ ctx, calls }) => {
    await run({ context: ctx(), verb: 'start', body: { url } });
    await run({ context: ctx(), verb: 'advance', body: { reason: 'x' } });
    assert.equal(calls.find(c => c.path === '/api/computer/open').body.url, now);
  });
});

test('an agent is chosen by name, refused when disabled, and the first enabled one is the default', () => {
  const ctx = { methods: { agents: [{ id: 'opagent', enabled: false }, { id: 'other', enabled: true }] } };
  assert.equal(pickAgent(ctx).id, 'other');
  assert.throws(() => pickAgent(ctx, 'opagent'), /disabled/);
  assert.throws(() => pickAgent(ctx, 'missing'), /no browser agent/);
  assert.throws(() => pickAgent({ methods: { agents: [{ id: 'opagent', enabled: false }] } }), /no browser agent is enabled/);
});

// A CDP or CUA write is checked with the server only on an outbound site
// (api/outbound.rs HOSTS, handed over as ctx.outbound_hosts).
test('the driver knows an outbound site the way the server does', () => {
  const ctx = { outbound_hosts: ['x.com', 'linkedin.com', 'app.slack.com'] };
  assert.equal(outboundHost(ctx, 'https://x.com/jane/status/9'), 'x.com');
  assert.equal(outboundHost(ctx, 'https://mobile.twitter.com/jane'), 'x.com');
  assert.equal(outboundHost(ctx, 'https://www.linkedin.com/in/jane'), 'linkedin.com');
  assert.equal(outboundHost(ctx, 'https://notx.com/'), null);
  assert.equal(outboundHost(ctx, 'https://slack.com/pricing'), null);
  assert.equal(outboundHost(ctx, 'not a url'), null);
  assert.equal(outboundHost({}, 'https://x.com/'), null, 'an old server sends no list; the server-side gate still holds the amux backend');
});
