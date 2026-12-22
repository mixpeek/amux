#!/usr/bin/env node
// What the owner sends beside a worker (a sidecar, a Converse conversation, its
// Chat tab) is in that worker's Messages history ONCE: across a repeated send,
// a conversation saved again, and a real SIGKILL and restart between the two.
// Deleting sidecars, several at once, stops their terminals, removes only them,
// and they stay gone after a restart; the worker and what was sent stay. What
// the owner cleared from the header is kept too. A fake agent on a private tmux
// server takes the sends: no model, no live worker.
import fs from 'node:fs';
import path from 'node:path';
import { startAmux, waitFor } from './harness.mjs';
const checks = [];
const check = (name, ok, detail) => { checks.push({ name, ok: !!ok, detail }); if (!ok) throw new Error(name + ': ' + JSON.stringify(detail)); };
const amux = await startAmux({ binary: process.env.AMUX_CHAOS_BINARY, env: { AMUX_ISOLATED: '0' } });
const W = 'beside';
// The owner's credential, as the dashboard sends it on every call.
const OWNER = { Authorization: 'Bearer ' + fs.readFileSync(path.join(amux.home, 'auth_token'), 'utf8').trim() };
const history = async (q = '') => (await amux.req('GET', `/api/history?session=${W}&limit=200${q}`)).body;
const texts = rows => rows.map(r => r.text).sort();
const sidecars = async (q = '') => (await amux.req('GET', `/api/sessions/${W}/sidecars${q}`)).body;
const typed = t => amux.fakeLog().filter(l => l.text === t).length;
try {
  check('worker created', (await amux.req('POST', '/api/sessions', { name: W, dir: amux.root, start: false })).status === 201);

  // ---- sidecars -----------------------------------------------------------
  const ids = {};
  for (const name of ['review', 'tests', 'notes']) {
    const r = await amux.req('POST', `/api/sessions/${W}/sidecars`, { name });
    check('sidecar made: ' + name, r.status === 201, r);
    ids[name] = r.body.sidecar.id;
  }
  await waitFor('their terminals run', async () => (await sidecars()).sidecars.every(s => s.running === true), 90000);
  await waitFor('the agent is up in each', () => amux.fakeLog().filter(l => l.event === 'launch').length >= 3, 60000);
  await new Promise(r => setTimeout(r, 1500));
  const key = encodeURIComponent(`${W}@sc-${ids.review}`);
  const send = { text: 'why is the queue stuck', msg_id: 'm-review-1', record_history: true, client_meta: { device: 'Mac' } };
  const first = await amux.req('POST', `/api/sessions/${key}/send`, send);
  check('a sidecar takes a send through the composer route', first.status === 200 && /^MSG-\d+$/.test(first.body.id), first);
  const repeat = await amux.req('POST', `/api/sessions/${key}/send`, send);
  check('the same send repeated is answered from its receipt', repeat.status === 200 && repeat.body.deduped === true && repeat.body.id === first.body.id, repeat.body);
  check('its own route records too', (await amux.req('POST', `/api/sessions/${W}/sidecars/${ids.tests}/send`, { text: 'run the suite' })).status === 200);
  await waitFor('both lines reached their agents', () => typed('why is the queue stuck') && typed('run the suite'), 20000);
  check('typed once', typed('why is the queue stuck') === 1, amux.fakeLog());
  let rows = await history();
  check('each is in the worker\'s Messages once', JSON.stringify(texts(rows)) === JSON.stringify(['run the suite', 'why is the queue stuck']), rows);
  const row = rows.find(r => r.text.startsWith('why'));
  check('labelled with its sidecar, as the owner\'s', row.kind === 'chat' && row.type === 'sidecar' && row.client_meta.sidecar === 'review'
    && row.client_meta.device === 'Mac' && row.sender === 'owner' && row.author_key === 'person:owner', row);
  const noReply = (await amux.req('GET', `/api/history/${row.id}/reply`)).body;
  check('its reply is said to be on its screen, not read from the worker', noReply.measured === false && /review/.test(noReply.why_unmeasured), noReply);

  // ---- search -------------------------------------------------------------
  const found = async q => (await sidecars('?q=' + encodeURIComponent(q))).sidecars.map(s => s.name + ':' + s.match.in).sort();
  check('search by name', JSON.stringify(await found('NOTES')) === '["notes:name"]', await found('NOTES'));
  check('search by message', (await found('queue stuck')).includes('review:message'), await found('queue stuck'));
  check('every word must match', (await found('notes queue')).length === 0, await found('notes queue'));
  const none = await sidecars('?q=zzz');
  check('no match still says how many were searched', none.sidecars.length === 0 && none.n_considered === 3 && none.measured === true, none);

  // ---- converse -----------------------------------------------------------
  const t0 = Date.now() - 60000;
  const conv = { id: 'cv-restart-1', engine: 'openai', started_at: t0, rev: 1,
    turns: [{ role: 'user', text: 'how is the deploy', t_ms: 1000 }, { role: 'worker', text: 'It finished.', t_ms: 3000 }, { role: 'user', text: 'yes', t_ms: 5000 }] };
  const save = b => amux.req('POST', `/api/converse/${W}/conversations`, b);
  check('conversation saved', (await save(conv)).status === 200);
  await save({ ...conv, rev: 2 });
  rows = await history('&kind=chat');
  check('what was said is in Messages once, and not the voice\'s words', JSON.stringify(texts(rows)) === JSON.stringify(['how is the deploy', 'run the suite', 'why is the queue stuck', 'yes']), texts(rows));
  const said = rows.find(r => r.text === 'how is the deploy');
  check('at the time it was said, as Converse', said.type === 'converse' && said.ts === t0 + 1000 && said.sender === 'owner', said);
  check('its answer is the voice\'s next turn', (await amux.req('GET', `/api/history/${said.id}/reply`)).body.text === 'It finished.');

  // The browser engine sends each utterance to the Converse lane, which records it.
  const b0 = Date.now();
  // A companion lane takes only the owner's words, proven by the bearer the page sends.
  const lane = await amux.req('POST', `/api/sessions/${encodeURIComponent(W + '@converse')}/send`, { text: 'what is left\n\n(Voice conversation)', msg_id: 'm-voice-1' }, 30000, OWNER);
  check('the Converse lane took it', lane.status === 200, lane);
  const heard = { id: 'cv-browser-1', engine: 'browser', started_at: b0 - 2000, rev: 1, turns: [{ role: 'user', text: 'what is left', t_ms: 1500 }] };
  await save(heard);
  await save({ ...heard, rev: 2, ended_at: Date.now(), turns: [...heard.turns, { role: 'user', text: 'never sent', t_ms: 1900 }] });
  const voice = texts(await history()).filter(t => /what is left|never sent/.test(t));
  check('an utterance already sent lands once, one cut off at the end still lands', JSON.stringify(voice) === JSON.stringify(['never sent', 'what is left\n\n(Voice conversation)']), voice);

  // ---- chat tab -----------------------------------------------------------
  const chat = { text: 'is the page public', msg_id: 'm-chat-1' };
  const chatKey = encodeURIComponent(W + '@chat');
  // The Chat tab takes only the owner's words, and the owner is a proven fact
  // (the bearer the dashboard sends), never a missing session header.
  const anon = await amux.req('POST', `/api/sessions/${chatKey}/send`, { text: 'not the owner', msg_id: 'm-chat-anon' });
  check('a send with no owner proof is refused', anon.status === 403 && anon.body.code === 'chat_owner_only', anon);
  check('the Chat tab took it', (await amux.req('POST', `/api/sessions/${chatKey}/send`, chat, 30000, OWNER)).status === 200);
  await amux.req('POST', `/api/sessions/${chatKey}/send`, chat, 30000, OWNER);
  check('a Chat tab message is recorded once', texts(await history()).filter(t => t === chat.text).length === 1);

  // ---- SIGKILL ------------------------------------------------------------
  const cleared = JSON.stringify({ 'limit:a': 1, feed: 2 });
  await amux.req('POST', '/api/prefs', { key: 'header_cleared', value: cleared });
  const before = texts(await history());
  await amux.down(); await amux.up();
  check('Messages after a restart', JSON.stringify(texts(await history())) === JSON.stringify(before), texts(await history()));
  check('what was cleared from the header is kept', (await amux.req('GET', '/api/prefs?key=header_cleared')).body.value === cleared);
  await amux.req('POST', `/api/sessions/${key}/send`, send);
  await save({ ...conv, rev: 3, ended_at: Date.now(), turns: [...conv.turns, { role: 'user', text: 'and the tests', t_ms: 9000 }] });
  const after = texts(await history());
  check('a repeat and a later save add only what is new', JSON.stringify(after) === JSON.stringify([...before, 'and the tests'].sort()), after);
  check('nor was it typed again', typed(send.text) === 1);

  // ---- delete -------------------------------------------------------------
  const panes = () => amux.tmux('list-sessions', '-F', '#{session_name}').split('\n').filter(Boolean);
  check('sidecar terminals outlive the server', panes().filter(p => p.includes('sc-')).length === 3, panes());
  const gone = await Promise.all([ids.review, ids.tests].map(id => amux.req('DELETE', `/api/sessions/${W}/sidecars/${id}`)));
  check('two deleted at once', gone.every(r => r.status === 200), gone);
  check('only they left the list', JSON.stringify((await sidecars()).sidecars.map(s => s.name)) === '["notes"]', await sidecars());
  check('their terminals stopped, the other\'s did not', panes().filter(p => p.includes('sc-')).length === 1 && panes().some(p => p.includes(ids.notes)), panes());
  check('their saved screens are gone', !fs.existsSync(`${amux.home}/sidecars/${W}/${ids.review}.txt`));
  check('deleting again says there is none', (await amux.req('DELETE', `/api/sessions/${W}/sidecars/${ids.review}`)).status === 404);
  await amux.down(); await amux.up();
  check('they stay deleted after a restart', JSON.stringify((await sidecars()).sidecars.map(s => s.name)) === '["notes"]');
  check('what was sent to them stays in Messages', JSON.stringify(texts(await history())) === JSON.stringify(after));
  check('the worker is untouched', (await amux.req('GET', '/api/sessions')).body.some(s => s.name === W));
  const log = fs.readFileSync(amux.serverLog, 'utf8');
  for (const v of ['beside_message_recorded', 'sidecar_deleted']) check('the log says ' + v, log.includes(v));
} catch (e) { checks.push({ name: 'scenario completed', ok: false, detail: String(e.stack || e) }); console.error(fs.readFileSync(amux.serverLog, 'utf8').slice(-6000)); }
finally { await amux.stop(); }
const receipt = { measured: checks.length > 0, n_considered: checks.length, failed: checks.filter(c => !c.ok).length, artifacts: amux.root, checks: checks.map(c => c.ok ? { name: c.name, ok: true } : c) };
console.log(JSON.stringify(receipt, null, 2)); process.exit(receipt.failed ? 1 : 0);
