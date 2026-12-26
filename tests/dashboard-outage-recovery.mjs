// Execute shipped browser functions, with deterministic transport/storage seams.
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';
import * as overlay from '../crates/amux-dashboard/static/state/overlay.mjs';
const require = createRequire(import.meta.url);
const { parse } = require('espree');
const source = readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const ast = parse(source, {ecmaVersion: 'latest', range: true});
function code(name) {
  const node = ast.body.find(n => n.type === 'FunctionDeclaration' && n.id.name === name);
  assert.ok(node, 'shipped function exists: ' + name);
  return source.slice(...node.range);
}
function declaration(name) {
  const node = ast.body.find(n => n.type === 'VariableDeclaration' && n.declarations.some(d => d.id.name === name));
  assert.ok(node, 'shipped declaration exists: ' + name);
  return source.slice(...node.range);
}
function fixture(names = [], shared = {}) {
  const stored = shared.stored || new Map();
  const timers = new Map(); const timerDelays = new Map(); let tid = 0;
  const elements = new Map();
  const element = id => {
    if (!elements.has(id)) elements.set(id, {value: '', textContent: '', innerHTML: '', style: {}, scrollHeight: 0, setAttribute() {}, classList: {add() {}, remove() {}, toggle() {}, contains() {return false;}}});
    return elements.get(id);
  };
  const sandbox = { Response, AbortController, AbortSignal, DOMException, crypto: globalThis.crypto,
    console, Date, Promise, Set, Map, JSON, Math,
    location: {origin: 'https://amux.test'}, navigator: {locks: shared.locks || sharedStorage().locks},
    document: {getElementById: element},
    localStorage: {setItem(k,v) { stored.set(k,v); }, getItem(k) { return stored.get(k) ?? null; },
      removeItem(k) { stored.delete(k); }, key(i) { return [...stored.keys()][i] ?? null; }, get length() { return stored.size; }},
    setTimeout(fn, delay) { timers.set(++tid, fn); timerDelays.set(tid, delay); return tid; }, clearTimeout(id) { timers.delete(id); timerDelays.delete(id); },
    API: '', offlineQueue: [], drafts: [], online: true, _syncFlight: null, _syncRetryTimer: null, _syncBackoffMs: 0, _SYNC_MIN_MS: 2000, _SYNC_MAX_MS: 60000, _OUTBOX_STALLED_MS:600000,
    _interactionReplay:q => ({id:q.id}), _interactionAcknowledge:async () => {}, _interactionSet() {}, _upqList:async () => [], _uploadSyncPending:false, _dictSyncClips:async () => [], _dictPendingBadge:async () => {}, _dictPendingN:0, _dictAttentionN:0, _dictSyncPending:false, _dictPendingRows:[], _dictFlushing:0, _syncChecklist:[], _localWriteError: '', _syncBannerRequested: false, _syncBannerAuto: false, _syncChecklistAt: 0, _syncPillText: '', peekSession: null, _swOfflineNotice: null,
    // Chat tab (AMUX-5350): no chat open, every worker renders as a terminal.
    _chat: {name: null}, _chatShowing: () => false, _workerRenderer: () => 'terminal', _workersAsOfNote: () => '',
    window:{isSecureContext:true}, APP_VER:'test', _writeError: '', _outboxActive: new Set(), _bdSaveRequests: new Set(), consecutiveFailures: 0,
    // The real overlay module; device storage and the screen refresh are seams.
    AmuxState: {overlay}, Headers, URL, _outboxBig: new Map(), _OUTBOX_BIG: 65536, _readStore: {putBig: async () => {}, getBig: async () => undefined, dropBig: async () => {}}, _outboxSent() {}, _localIds: {}, _jrnlActiveId: null, _recorderUsed: () => false,
    _OUTBOX_NOW: /\/api\/never-queued/, _OUTBOX_SKIP: /\/api\/client-debug/, _OUTBOX_METHODS: {POST:1,PATCH:1,PUT:1,DELETE:1},
    _getDeviceName: () => 'test device', _authHeaders: h => h, _ownerMentionHeaders: (u, b, h) => h, esc: s => s, escJs: s => s, _icon: n => '<svg data-ic="' + n + '"></svg>', describeOp: q => q.url,
    showToast() {}, amuxTrack() {}, updateConnectionStatus() {}, fetchSessions() {}, fetchBoard() {},
    _loadCmdHistoryFromServer: () => Promise.resolve(), _peekMessagesBadge() {}, _outboxBoardAcknowledged() {},
    _waitForMessageReceipt: () => new Promise(() => {}),
    _origFetch: async () => new Response('{"id":"TASK-1"}', {status:200}),
    _apiErrText: async r => `${r.status}: ${await r.text()}`,
  };
  const ctx = vm.createContext(sandbox);
  // Load production dependencies too: replay must execute, not fail on a stale fixture.
  for (const name of ['_DELIVERY_STEAL_MS', '_LIFECYCLE_KEEP_MS', '_BLANK_SEND_KEEP_MS', '_OUTBOX_MAX_RELEASES', '_STORAGE_STEAL_MS', '_syncBannerShownAt', '_RECEIPT_TIMEOUT_MSG', '_geoFix', '_GEO_FIX_MAX_AGE_MS', '_OUTBOX_DECIDE_AFTER_MS', '_OUTBOX_STALE_SEND_MS', '_SYNC_STALL_MS', '_SYNC_LOCK_STEAL_MS', '_upqResetSinceOk', '_UPQ_DEAD_MS', '_UPQ_REPORT_EVERY_MS', '_upqEpisode', '_syncPhase', '_outboxOwned', '_outboxAckedMsgIds', '_OUTBOX_SETTLED_KEY']) vm.runInContext(declaration(name), ctx);
  for (const name of ['_outboxFindId', '_outboxBody', '_outboxKeepMs', '_outboxGivenId', '_outboxFileTaken', '_outboxGaveUp', '_outboxDeliveryLock', '_lifecyclePress', '_outboxBlankSend', '_outboxDropLifecycle', '_outboxSettleLifecycle', '_ageLabel', '_outboxStorageLock', '_syncSetPhase', '_syncLockRequest', '_upqTimeoutReport', '_upqReadOk', '_upqListBounded', '_syncBannerBeacon', '_sendContext', '_pendingStop', '_localStorageBytes', '_writeUserStorage', '_beaconGate', '_outboxDiagnostic', '_outboxAgeMs', '_outboxIsStalled', '_outboxAgeLabel', '_outboxNeedsAttention', '_localWriteNotice', '_localMessageRequest', '_validateMessageAcknowledgement', '_validateBoardAcknowledgement', '_readQueue', '_lockRequest', '_outboxLock', '_outboxSettledRead', '_outboxRestoreOwned', '_outboxOwnedMissing', '_mutateQueue', '_outboxViewsRefresh', '_outboxQueueable', '_outboxMessageId', '_outboxMessageProgress', '_outboxUncertainMessage', '_outboxConfirmMessage', '_queueOp', '_boundedMutationFetch', '_syncOneDraft', '_syncBackoffReset', '_scheduleSyncRetry', '_outboxNetworkError', '_clearSyncTransientToast', '_outboxPermanentRefusal', '_runSyncBanner', 'runSyncBanner', ...names, '_outboxIsMessage', '_outboxNeedsDecision', '_outboxMarkDecision', '_outboxServerAnswered', '_outboxBlockedMessageDecision', '_outboxRearmUnreached', '_outboxSettleDecisions']) vm.runInContext(code(name), ctx);
  return {ctx, stored, timers, timerDelays, element};
}
const patch = {method:'PATCH', body:'{"title":"saved","expect_rev":1}'};
async function enqueue(ctx) { assert.equal(await ctx._queueOp('/api/board/TASK-1', patch), true); }

test('queue is durable throughout replay, and simultaneous flushes share one delivery', async () => {
  const {ctx, stored} = fixture(); await enqueue(ctx);
  let finish; let calls = 0;
  ctx._origFetch = () => { calls++; return new Promise(resolve => { finish = resolve; }); };
  const first = ctx.runSyncBanner(); const second = ctx.runSyncBanner();
  assert.equal(first, second);
  await new Promise(setImmediate);
  assert.equal(JSON.parse(stored.get('amux_offline_queue')).length, 1);
  assert.equal(calls, 1);
  finish(new Response('{"id":"TASK-1"}', {status:200}));
  await first;
  assert.equal(JSON.parse(stored.get('amux_offline_queue')).length, 0);
});

test('500 and restart retain exact intent; a later acknowledged retry drains it', async () => {
  const first = fixture(); await enqueue(first.ctx);
  first.ctx._origFetch = async () => new Response('timed out waiting for connection', {status:500});
  await first.ctx.runSyncBanner();
  const bytes = first.stored.get('amux_offline_queue');
  assert.equal(JSON.parse(bytes)[0].options.body, patch.body);
  // A 500 is the server being busy: it waits quietly, costs no attempt, and
  // raises no write error (owner, 2026-12-25: sync "should just continue until it succeeds").
  assert.equal(first.ctx._writeError, '');
  assert.equal(JSON.parse(bytes)[0].attempts || 0, 0);
  assert.equal(first.element('sync-title-text').textContent, '0 synced, 1 waiting to send');
  const restarted = fixture(); restarted.ctx.offlineQueue = JSON.parse(bytes); restarted.stored.set('amux_offline_queue', bytes);
  await restarted.ctx.runSyncBanner();
  assert.equal(restarted.ctx.offlineQueue.length, 0);
});

test('a timeout ends replay without deleting intent and permits another attempt', async () => {
  const {ctx, timers} = fixture(); await enqueue(ctx);
  ctx._origFetch = (_url, options) => new Promise((_resolve, reject) => {
    options.signal.addEventListener('abort', () => reject(new DOMException('Timed out', 'AbortError')));
  });
  const first = ctx.runSyncBanner();
  await new Promise(setImmediate);
  // _queueOp scheduled the background retry first; fire only request timeout.
  [...timers.values()].at(-1)();
  await first;
  assert.equal(ctx.offlineQueue.length, 1);
  assert.equal(ctx._syncFlight, null);
  ctx._origFetch = async () => new Response('{"id":"TASK-1"}', {status:200});
  await ctx.runSyncBanner();
  assert.equal(ctx.offlineQueue.length, 0);
});

test('409 retains a visible blocked intent and automatic retries do not overwrite peer work', async () => {
  const {ctx} = fixture(); await enqueue(ctx); let calls = 0;
  ctx._origFetch = async () => { calls++; return new Response('rev conflict', {status:409}); };
  await ctx.runSyncBanner(); await ctx.runSyncBanner();
  assert.equal(calls, 1);
  assert.equal(ctx.offlineQueue[0].state, 'blocked');
  assert.match(ctx.offlineQueue[0].error, /rev conflict/);
});

test('an old Pause or Resume press leaves unsent, the newest recent one is sent (MSG-156279)', async () => {
  const {ctx} = fixture(); const sent = [];
  ctx.sessions = [{name:'a', lifecycle:'paused'}, {name:'b', lifecycle:'paused'}];
  const said = []; ctx.showToast = m => said.push(m);
  ctx._origFetch = async url => { sent.push(String(url)); return new Response('{}', {status:200}); };
  for (const [url, ageMin] of [['/api/workers/a/resume', 5037], ['/api/workers/b/pause', 5], ['/api/workers/b/resume', 1]]) {
    assert.equal(await ctx._queueOp(url, {method:'POST', body:'{}'}), true);
    const i = ctx.offlineQueue.findIndex(q => q.url === url);
    await ctx._mutateQueue(list => { list[i].timestamp = Date.now() - ageMin * 60000; });
  }
  await ctx.runSyncBanner();
  assert.deepEqual(sent.filter(u => /workers/.test(u)).map(u => u.replace(/^.*\/api/, '/api')), ['/api/workers/b/resume']);
  assert.equal(ctx.offlineQueue.length, 0);
  assert.match(said.join(' '), /Resume a from 3d 11h ago was never sent/);
});

test('full device storage refuses a new queue entry without false acceptance', async () => {
  const {ctx} = fixture();
  ctx.localStorage.setItem = () => { throw new DOMException('ENOSPC', 'QuotaExceededError'); };
  assert.equal(await ctx._queueOp('/api/board/TASK-1', patch), false);
  assert.equal(ctx.offlineQueue.length, 0);
  assert.match(ctx._writeError, /not safely queued/);
});

test('full device storage with an empty outbox frees a rebuildable cache and queues the change (2026-12-26 phone)', async () => {
  const {ctx, stored} = fixture();
  // The phone: 5.35 MB used, outbox empty, none of the four named caches present.
  const LIMIT = 4000;
  const used = () => [...stored].reduce((n, [k, v]) => n + 2 * (k.length + String(v).length), 0);
  stored.set('amux_drafts', JSON.stringify({w: 'what I typed'}));
  stored.set('amux_peek_prefetch_cache', 'x'.repeat(1500));
  stored.set('amux_sessions_cache', 'y'.repeat(200));
  const diags = [];
  ctx._outboxDiagnostic = (verdict, f) => diags.push({verdict, ...f});
  const real = ctx.localStorage.setItem;
  ctx.localStorage.setItem = (k, v) => {
    const prev = stored.get(k);
    stored.set(k, v);
    if (used() > LIMIT) { if (prev === undefined) stored.delete(k); else stored.set(k, prev); throw new DOMException('ENOSPC', 'QuotaExceededError'); }
  };
  assert.equal(await ctx._queueOp('/api/board/TASK-1', patch), true, 'the change is queued, not refused');
  assert.equal(ctx.offlineQueue.length, 1);
  assert.equal(stored.has('amux_peek_prefetch_cache'), false, 'the rebuildable cache went');
  assert.equal(stored.get('amux_drafts'), JSON.stringify({w: 'what I typed'}), 'a draft is never a candidate');
  assert.equal(stored.has('amux_sessions_cache'), true, 'the fleet list goes last, and was not needed');
  const d = diags.find(x => x.verdict === 'cache_reclaimed');
  assert.ok(d && d.swept, 'the sweep is logged');
  assert.match(d.largest_keys[0], /^amux_peek_prefetch_cache=/, 'and names the largest key');
  ctx.localStorage.setItem = real;
});

test('full queue preserves all older writes and refuses the new one', async () => {
  const {ctx, stored} = fixture();
  ctx.offlineQueue = Array.from({length:1000}, (_,id) => ({id, url:'/api/x/' + id}));
  stored.set('amux_offline_queue', JSON.stringify(ctx.offlineQueue));
  assert.equal(await ctx._queueOp('/api/board/TASK-1', patch), false);
  assert.equal(ctx.offlineQueue[0].id, 0);
  assert.equal(ctx.offlineQueue.length, 1000);
});

test('wrong-card acknowledgement retains the queued mutation', async () => {
  const {ctx} = fixture(); await enqueue(ctx);
  ctx._origFetch = async () => new Response('{"id":"OTHER-2"}', {status:200});
  await ctx.runSyncBanner();
  assert.equal(ctx.offlineQueue.length, 1);
  assert.match(ctx._writeError, /exact card/);
});

test('editor refuses loading/stale identity and pins its target across asynchronous gate confirmation', async () => {
  const {ctx, element} = fixture(['boardDetailSave']);
  Object.assign(ctx, {boardDetailId:'TASK-1', _boardDetailOpenGeneration:2, _bdHydrated:true,
    _bdLoadedIdentity:{id:'TASK-1',generation:1,rev:1}, _tagState:{bd:[]}, _boardDrafts:{},
    boardItems:[{id:'TASK-1',status:'todo'}], boardDetailStatus:'doing', _boardDraftsPersist() {},
    _bdAudit(kind, detail) {ctx.audit = {kind, detail};},
    _boardDetailIdentityDiscard() { ctx.discarded = true; }, updateBoardItem() { throw new Error('must not save'); }});
  element('bd-title').value = 'Old card content';
  assert.equal(await ctx.boardDetailSave(), false);
  assert.equal(ctx.audit.kind, 'card-save-refused');
  assert.equal(ctx.audit.detail.verdict, 'card_identity_unloaded');
  assert.equal(ctx.audit.detail.measured, true);
  ctx._bdLoadedIdentity.generation = 2;
  ctx._gateConfirm = async () => {ctx.boardDetailId='TASK-2'; ctx._boardDetailOpenGeneration++; return true;};
  assert.equal(await ctx.boardDetailSave(), false);
  assert.equal(ctx.discarded, true);
  assert.equal(ctx._boardDrafts['TASK-1'].title, 'Old card content');
  assert.equal(ctx._boardDrafts['TASK-2'], undefined);
});


test('message retry carries the same server deduplication ID as the first attempt', async () => {
  const {ctx} = fixture(['_outboxRequestOptions']);
  const first = ctx._outboxRequestOptions('/api/sessions/lane/send', {method:'POST', body:'{"text":"continue"}'});
  const id = JSON.parse(first.body).msg_id;
  assert.ok(id);
  assert.equal(await ctx._queueOp('/api/sessions/lane/send', first), true);
  assert.equal(JSON.parse(ctx.offlineQueue[0].options.body).msg_id, id);
  assert.equal(ctx._outboxRequestOptions('/api/sessions/lane/send', first), first);
});

test('editor keeps its draft on failed save and reports Saved only after acknowledgement', async () => {
  const {ctx, element} = fixture(['boardDetailSave']);
  Object.assign(ctx, {boardDetailId:'TASK-1', _boardDetailOpenGeneration:2, _bdHydrated:true,
    _bdLoadedIdentity:{id:'TASK-1',generation:2,rev:1}, _tagState:{bd:[]}, _boardDrafts:{},
    boardItems:[{id:'TASK-1',status:'todo'}], boardDetailStatus:'todo', _boardDraftsPersist() {},
    updateBoardItem: async () => false});
  element('bd-title').value = 'Retained draft';
  assert.equal(await ctx.boardDetailSave(), false);
  assert.match(element('bd-save-status').textContent, /Not saved/);
  assert.equal(ctx._boardDrafts['TASK-1'].title, 'Retained draft');
  ctx.updateBoardItem = async (id, body) => ({id, ...body, rev:2});
  await ctx.boardDetailSave();
  assert.equal(element('bd-save-status').textContent, 'Saved');
  assert.equal(ctx._boardDrafts['TASK-1'], undefined);
  assert.equal(ctx._bdLoadedIdentity.rev, 2);
});

test('connection status follows reads while pending write errors remain visible on their operations', () => {
  const {ctx, element} = fixture(['updateConnectionStatus', '_proxyLoginExpired']);
  const connection = element('connection');
  ctx.document.querySelectorAll = () => [connection];
  Object.assign(ctx, {_sessionLoadError:null, _boardReadError:'', _syncReadError:'',
    _liveSSE:true, _sseGraceUntil:0, _recordConnState() {}, _sessionReadNotice:() => ''});
  ctx.updateConnectionStatus(); assert.equal(connection.textContent, 'Live');
  ctx._writeError = '500: pool timeout';
  ctx.updateConnectionStatus(); assert.equal(connection.textContent, 'Live');
  assert.equal(ctx._writeError, '500: pool timeout', 'a live connection does not erase the failed write');
  ctx.offlineQueue = [{url:'/api/board/TASK-1',timestamp:Date.now(),error:ctx._writeError}];
  ctx.updateConnectionStatus(); assert.equal(connection.textContent, '1 pending');
  // Failed ops moved from the homepage banner to the status modal (07b42586,
  // The owner 2026-09-24). The error stays on the op the modal renders; the
  // banner stays hidden and empty.
  assert.equal(ctx.offlineQueue[0].error, '500: pool timeout', 'the failed operation retains its actionable error');
  assert.equal(element('offline-ops').innerHTML, '');
  ctx._writeError = ''; ctx.offlineQueue = []; ctx._boardReadError = '500';
  ctx.updateConnectionStatus(); assert.equal(connection.textContent, 'Sync error');
  ctx._boardReadError = ''; ctx._syncReadError = 'network_error';
  ctx.updateConnectionStatus(); assert.equal(connection.textContent, 'Sync error');
  ctx._sessionLoadError = {status:401};
  ctx.updateConnectionStatus(); assert.equal(connection.textContent, 'Access required');
  ctx._sessionLoadError = {status:0, reason:'network_error'};
  ctx.updateConnectionStatus(); assert.equal(connection.textContent, 'Sync error');
  ctx._sessionLoadError = {status:0, reason:'proxy_login'};
  ctx.updateConnectionStatus(); assert.equal(connection.textContent, 'Sign in again');
});

function sharedStorage() {
  const flights = new Map();
  // The Web Locks signature: request(name, [options,] callback).
  return {stored: new Map(), locks: {request(name, options, work) {
    if (typeof options === 'function') work = options;
    const flight = (flights.get(name) || Promise.resolve()).then(work);
    flights.set(name, flight.catch(() => {}));
    return flight;
  }}};
}

// Two Mac app windows are separate WebContent processes sharing localStorage
// through WebKit's storage process. With that process wedged (2026-10-28,
// outbox_upload_list_timeout after_reset=1 for hours) a write in one window
// had not reached the other, which then wrote its own copy over it. Each
// window here gets its own copy of storage; `propagate` is the storage process
// finally applying one window's write to the other's.
function laggedWindows() {
  const locks = sharedStorage().locks;
  const x = fixture([], {locks, stored: new Map()}), y = fixture([], {locks, stored: new Map()});
  const propagate = (from, to) => { for (const [k, v] of from.stored) to.stored.set(k, v); to.ctx.offlineQueue = to.ctx._readQueue(); };
  const beacons = [];
  for (const w of [x, y]) w.ctx.fetch = async (url, init) => { beacons.push(JSON.parse(init.body)); return new Response('{}'); };
  return {x, y, propagate, beacons};
}
const message = text => ({method:'POST', body:JSON.stringify({text, msg_id:'m-' + text})});

test('a sync pass that changes nothing does not rewrite the queue', async () => {
  const {x, y, propagate} = laggedWindows();
  assert.equal(await x.ctx._queueOp('/api/sessions/w/send', message('hello')), true);
  let writes = 0;
  const set = y.ctx.localStorage.setItem;
  y.ctx.localStorage.setItem = (k, v) => { writes++; set(k, v); };
  await y.ctx._mutateQueue(() => {});   // the first step of every sync pass
  assert.equal(writes, 0, 'an idle pass in a window that has not seen the message writes nothing');
  propagate(y, x);
  assert.equal(JSON.parse(x.stored.get('amux_offline_queue')).length, 1, 'the message is still queued');
});

test("a window's stale write that drops another window's message is repaired, and the message is delivered", async () => {
  const {x, y, propagate, beacons} = laggedWindows();
  assert.equal(await x.ctx._queueOp('/api/sessions/w/send', message('hello')), true);
  // Window y has not received it, makes a real change from its stale copy, and
  // that copy reaches window x.
  assert.equal(await y.ctx._queueOp('/api/board/TASK-1', patch), true);
  propagate(y, x);
  assert.deepEqual(x.ctx.offlineQueue.map(q => q.url), ['/api/board/TASK-1'], 'the stale write dropped the message');
  assert.ok(x.ctx._outboxOwnedMissing() === 1, 'the window that queued it knows it is missing');
  const posted = [];
  x.ctx._origFetch = async (url, init) => {
    posted.push(url.endsWith('/send') ? JSON.parse(init.body).msg_id : url);
    return new Response(url.endsWith('/send') ? '{"ok":true,"submitted":true}' : '{"id":"TASK-1"}', {status:200});
  };
  await x.ctx.runSyncBanner();
  assert.ok(posted.includes('m-hello'), 'the message is delivered: ' + JSON.stringify(posted));
  assert.equal(posted.filter(p => p === 'm-hello').length, 1, 'once');
  assert.equal(JSON.parse(x.stored.get('amux_offline_queue')).length, 0);
  assert.ok(beacons.some(b => b.verdict === 'outbox_entry_restored' && b.msg_id === 'm-hello' && b.message === 1), JSON.stringify(beacons));
});

test('an entry another window delivered is not put back', async () => {
  const shared = sharedStorage();
  const a = fixture([], shared), b = fixture([], shared);
  assert.equal(await a.ctx._queueOp('/api/sessions/w/send', message('hello')), true);
  b.ctx.offlineQueue = b.ctx._readQueue();
  let sends = 0;
  b.ctx._origFetch = async () => { sends++; return new Response('{"ok":true,"submitted":true}', {status:200}); };
  await b.ctx.runSyncBanner();
  assert.equal(sends, 1);
  await a.ctx._mutateQueue(() => {});
  assert.equal(JSON.parse(shared.stored.get('amux_offline_queue')).length, 0, 'the delivered message stays settled');
  assert.equal(a.ctx._outboxOwnedMissing(), 0);
  assert.equal(vm.runInContext('_outboxOwned.size', a.ctx), 0, 'the window that queued it lets it go');
});

test('concurrent tabs append without overwriting another tab and replay each intent once', async () => {
  const shared = sharedStorage();
  const a = fixture([], shared); const b = fixture([], shared);
  await Promise.all([a.ctx._queueOp('/api/board/TASK-1', patch), b.ctx._queueOp('/api/board/TASK-2', patch)]);
  assert.equal(JSON.parse(shared.stored.get('amux_offline_queue')).length, 2);
  const delivered = [];
  for (const {ctx} of [a,b]) ctx._origFetch = async url => {
    delivered.push(url);
    return new Response(JSON.stringify({id:url.split('/').pop()}), {status:200});
  };
  await Promise.all([a.ctx.runSyncBanner(), b.ctx.runSyncBanner()]);
  assert.deepEqual(delivered.sort(), ['/api/board/TASK-1','/api/board/TASK-2']);
  assert.equal(JSON.parse(shared.stored.get('amux_offline_queue')).length, 0);
});

test("acknowledging an in-flight write does not erase a different tab's new intent", async () => {
  const shared = sharedStorage(); const a = fixture([], shared); const b = fixture([], shared);
  await enqueue(a.ctx);
  let finish;
  a.ctx._origFetch = () => new Promise(resolve => { finish = resolve; });
  const flight = a.ctx.runSyncBanner(); await new Promise(setImmediate);
  await b.ctx._queueOp('/api/board/TASK-2', patch);
  finish(new Response('{"id":"TASK-1"}', {status:200}));
  await flight;
  const pending = JSON.parse(shared.stored.get('amux_offline_queue'));
  assert.equal(pending.length, 1); assert.equal(pending[0].url, '/api/board/TASK-2');
});

test('an acknowledgement preserves newer editor keystrokes and advances their expected revision', async () => {
  const {ctx, element} = fixture(['boardDetailSave']);
  let finish;
  Object.assign(ctx, {boardDetailId:'TASK-1', _boardDetailOpenGeneration:2, _bdHydrated:true,
    _bdLoadedIdentity:{id:'TASK-1',generation:2,rev:1}, _tagState:{bd:[]}, _boardDrafts:{},
    boardItems:[{id:'TASK-1',status:'todo'}], boardDetailStatus:'todo', _boardDraftsPersist() {},
    updateBoardItem: () => new Promise(resolve => { finish = resolve; })});
  element('bd-title').value = 'Submitted edit';
  const save = ctx.boardDetailSave();
  assert.equal(await ctx.boardDetailSave(), false, 'a second click cannot submit the same revision twice');
  element('bd-title').value = 'Later unsaved edit';
  finish({id:'TASK-1',rev:2}); await save;
  assert.equal(ctx._boardDrafts['TASK-1'].title, 'Later unsaved edit');
  assert.equal(ctx._boardDrafts['TASK-1'].expect_rev, 2);
  assert.match(element('bd-save-status').textContent, /newer changes not saved/);
});


test('ignored board fields cannot acknowledge or silently drain an edit', async () => {
  const {ctx} = fixture(); await enqueue(ctx);
  ctx._origFetch = async () => new Response('{"id":"TASK-1","ignored_fields":["gate"]}');
  await ctx.runSyncBanner();
  assert.equal(ctx.offlineQueue.length, 1);
  assert.equal(ctx.offlineQueue[0].state, 'blocked');
  assert.match(ctx._writeError, /ignored gate/);
});

test('a failed worker start retains the draft and a restart retries only unfinished steps', async () => {
  const {ctx, stored} = fixture();
  Object.assign(ctx, {render() {}, _applyYoloDefault:async () => {},
    saveDrafts() {stored.set('drafts', JSON.stringify(ctx.drafts));},
    removeDraft(name) {ctx.drafts = ctx.drafts.filter(d => d.name !== name);}});
  ctx.drafts = [{name:'fixture',dir:'/tmp/fixture',prompt:'one prompt'}];
  ctx._origFetch = async url => new Response(url.endsWith('/start') ? 'pool timeout' : '{}', {status:url.endsWith('/start') ? 500 : 200});
  await ctx.runSyncBanner();
  assert.equal(ctx.drafts.length, 1);
  assert.equal(ctx.drafts[0].synced_create, true);
  assert.match(ctx.drafts[0].error, /Start worker/);
  // Reconstruct exactly the persisted draft, as a page restart would.
  ctx.drafts = JSON.parse(stored.get('drafts'));
  const calls = []; let firstId;
  ctx._origFetch = async (url, options) => {
    calls.push(url);
    if (url.endsWith('/send')) { firstId = JSON.parse(options.body).msg_id; return new Response('lost response', {status:500}); }
    return new Response('{}');
  };
  await ctx.runSyncBanner();
  assert.equal(calls.some(url => url === '/api/sessions'), false);
  ctx.drafts = JSON.parse(stored.get('drafts'));
  ctx._origFetch = async (url, options) => {
    assert.ok(url.endsWith('/send'));
    assert.equal(JSON.parse(options.body).msg_id, firstId);
    return new Response('{}');
  };
  await ctx.runSyncBanner();
  assert.equal(ctx.drafts.length, 0);
  assert.equal(ctx._writeError, '');
});


test('a board poll during hydration cannot make stale controls look like user edits', async () => {
  const {ctx, element} = fixture(['_bdHydrate']);
  let finish;
  Object.assign(ctx, {boardDetailId:'TASK-1', _boardDetailOpenGeneration:2, _bdHydrated:false,
    _bdActiveDirty:false, _boardDrafts:{}, _tagState:{bd:[]},
    boardItems:[{id:'TASK-1', title:'Old snapshot', status:'todo'}],
    _bdReadSnapshot:() => new Promise(resolve => {finish = resolve;}),
    _bdDraftHasActiveEdits:() => false, _renderDetailStatusBtns() {}, _bdRenderHistory() {},
    _bdRenderStatusBanner() {}, _bdRenderMeta() {}, _bdDescFold() {}, _populateSessionSelect() {}, _bdConfigureGo() {},
    _beTagRenderChips() {}, _beTagInputUpdate() {}});
  element('bd-title').value = 'Old snapshot';
  const hydration = ctx._bdHydrate('TASK-1');
  const fresh = {id:'TASK-1', title:'Committed update', status:'todo', rev:2};
  ctx.boardItems = [fresh];
  finish(fresh);
  assert.equal(await hydration, true);
  assert.equal(element('bd-title').value, 'Committed update');
  assert.equal(ctx._bdLoadedIdentity.rev, 2);
});


test("unavailable storage coordination refuses a write instead of risking another tab's pending data", async () => {
  const {ctx, stored} = fixture();
  ctx.navigator.locks = undefined;
  assert.equal(await ctx._queueOp('/api/board/TASK-1', patch), false);
  assert.equal(stored.has('amux_offline_queue'), false);
  assert.match(ctx._writeError, /storage is unavailable/);
});


test('message receipt loss replays the same msg_id after reload; dedup receipt drains it', async () => {
  const first = fixture();
  const body = JSON.stringify({text:'one logical message', msg_id:'stable-message-id'});
  await first.ctx._queueOp('/api/sessions/owned/send', {method:'POST', body});
  let delivered;
  first.ctx._origFetch = async (_, opts) => { delivered = opts.body; throw new Error('receipt lost after delivery'); };
  await first.ctx.runSyncBanner();
  assert.equal(delivered, body);
  const second = fixture([], {stored:first.stored});
  second.ctx._origFetch = async (_, opts) => {
    assert.equal(opts.body, body);
    return new Response(JSON.stringify({ok:true,deduped:true}));
  };
  await second.ctx.runSyncBanner();
  assert.equal(JSON.parse(first.stored.get('amux_offline_queue')).length, 0);
});

test('ambiguous 200 checks acceptance and preserves ordering behind it across retries', async () => {
  const {ctx, stored} = fixture();
  for (const text of ['first','second']) await ctx._queueOp('/api/sessions/owned/send', {method:'POST',body:JSON.stringify({text,msg_id:text})});
  const calls = [];
  ctx._origFetch = async (url,opts) => { calls.push({url,method:opts.method}); return new Response(JSON.stringify({ok:true,submitted:false})); };
  await ctx.runSyncBanner();
  const saved = JSON.parse(stored.get('amux_offline_queue'));
  assert.equal(calls.length, 1);
  assert.equal(saved.length, 2);
  assert.equal(saved[0].state, 'pending');assert.equal(saved[0].delivery_uncertain,true);
  await ctx.runSyncBanner();
  assert.deepEqual(calls.map(r=>r.method),['POST','GET'],'only a receipt read may follow uncertain acceptance');
  // The receipt read carries the text (AMUX-4594), so the server can settle a
  // reservation no live send owns from the lane transcript instead of leaving it
  // uncertain forever. Still a GET for the SAME msg_id, and still nothing behind it.
  assert.equal(calls[1].url,'/api/sessions/owned/send?msg_id=first&text=first');
  assert.equal(JSON.parse(stored.get('amux_offline_queue')).length,2,'later message remains durable and unsubmitted');
});

test('server deferred and steering receipts acknowledge storage without claiming terminal submission', async () => {
  for (const [endpoint, receipt] of [['send',{ok:true,submitted:null,submission:'deferred'}], ['steer',{ok:true,id:'steer-123',deliverable:false}]]) {
    const {ctx,stored} = fixture();
    await ctx._queueOp('/api/sessions/owned/'+endpoint, {method:'POST',body:JSON.stringify({text:'queued server-side',msg_id:endpoint})});
    ctx._origFetch = async () => new Response(JSON.stringify(receipt));
    await ctx.runSyncBanner();
    assert.equal(JSON.parse(stored.get('amux_offline_queue')).length, 0);
  }
});

test('replay retries a durable message even while connectivity is believed offline', async () => {
  const {ctx, stored, timers} = fixture();
  await enqueue(ctx);
  ctx.online = false;
  const retry = [...timers.values()].at(-1);
  assert.ok(retry);
  retry();
  await ctx._syncFlight;
  assert.equal(ctx.offlineQueue.length, 0);
  assert.deepEqual(JSON.parse(stored.get('amux_offline_queue')), []);
  assert.equal(ctx._syncBackoffMs, 0, 'successful drain resets outage backoff');
});

test('a newly queued send stays quiet while a stuck send shows its waiting state', () => {
  // Waiting state lives in the status badge, never the homepage banner
  // (07b42586, the owner 2026-09-24: "it takes up too much real estate").
  const {ctx, element} = fixture(['updateConnectionStatus']);
  const badge = element('conn-status'); badge.id = 'conn-status';
  ctx.document.querySelectorAll = () => [badge];
  Object.assign(ctx, {_sessionLoadError:null, _boardReadError:'', _syncReadError:'',
    _liveSSE:true, _sseGraceUntil:0, _recordConnState() {}, _sessionReadNotice:() => '', _workersAsOfNote:() => ''});
  const classes = new Set();
  element('offline-banner').classList = {add: x=>classes.add(x), remove:x=>classes.delete(x)};
  ctx.offlineQueue = [{url:'/api/sessions/worker/send',timestamp:Date.now()}];
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, 'Live', 'a fresh send is ordinary delivery, not a waiting state');
  ctx.offlineQueue[0].timestamp -= 600001;
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, '1 pending', 'a stuck send shows in the badge');
  ctx.online = false;
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, '1 pending');
  assert.equal(classes.has('active'), false, 'the homepage banner never opens');
});


test('Send and Queue use durable local acceptance before any network attempt', async () => {
  const {ctx, stored} = fixture(['_isLocallyQueued', 'doSend', 'steerSession']);
  let direct = 0;
  ctx._origFetch = async () => { direct++; return new Response('{"ok":true,"submitted":true,"id":"server-steer"}'); };
  ctx.showSendingIndicator = () => {}; ctx._workWaking = () => {};
  ctx._stampSendTime = text => text;
  ctx._cloudEmail = ''; ctx._localMemberEmail = '';
  ctx.sessions = []; ctx.peekSession = null; ctx._steeringUpdateBadge = () => {}; ctx.render = () => {};
  ctx.fetch = async (url, options) => {
    assert.equal(await ctx._queueOp(url, options), true);
    return new Response('{"ok":true,"queued":true}', {status:202, headers:{'X-Amux-Outbox':'queued'}});
  };
  assert.equal(await ctx.doSend('worker', 'durable send'), 'queued');
  assert.equal(await ctx.steerSession('worker', 'durable steer'), true);
  assert.equal(direct, 0, 'neither mode may bypass the outbox');
  const saved = JSON.parse(stored.get('amux_offline_queue'));
  assert.equal(saved.length, 2);
  assert.ok(saved.every(q => JSON.parse(q.options.body).msg_id));
});

test('ordinary message acceptance and automatic retries do not open delivery progress', async () => {
  const {ctx, timers} = fixture();
  const toasts = []; ctx.showToast = value => toasts.push(value);
  assert.equal(await ctx._queueOp('/api/sessions/worker/send', {method:'POST', body:'{"text":"local intent"}'}), true);
  assert.deepEqual(toasts, []);
  let quiet;
  ctx.runSyncBanner = value => { quiet = value; };
  [...timers.values()].at(-1)();
  assert.equal(quiet, true, 'automatic replay must leave the progress banner closed');
});

test('composer pending notice is quiet for ordinary delivery, visible for a delayed or offline message', () => {
  const {ctx, element} = fixture(['_pendingSendsFor', '_updatePendingPill']);
  ctx.peekSession = 'worker';
  ctx.offlineQueue = [{url:'/api/sessions/worker/send',timestamp:Date.now(),options:{body:'{"text":"saved message"}'}}];
  ctx._updatePendingPill();
  assert.equal(element('peek-pending-pill').style.display, 'none');
  ctx.offlineQueue[0].error = 'temporary server refusal';
  ctx._updatePendingPill();
  assert.equal(element('peek-pending-pill').style.display, '');
  assert.match(element('peek-pending-pill').innerHTML, /message waiting/);
  delete ctx.offlineQueue[0].error;
  ctx.online = false;
  ctx._updatePendingPill();
  assert.match(element('peek-pending-pill').innerHTML, /saved offline/);
});

test('exact durable receipt drains local intent while the original POST remains unfinished', async () => {
  const {ctx,stored,timers}=fixture(['_waitForMessageReceipt']);
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:JSON.stringify({text:'already in native queue',msg_id:'receipt-race'})});
  let finish;let posts=0;let reads=0;
  ctx._origFetch=(url)=>{
    if(url.includes('?msg_id=')){reads++;return Promise.resolve(new Response(JSON.stringify({ok:true,accepted:true,msg_id:'receipt-race',id:'accepted-one'})));}
    posts++;return new Promise(resolve=>{finish=resolve;});
  };
  const replay=ctx.runSyncBanner();await new Promise(setImmediate);
  assert.ok(JSON.parse(stored.get('amux_offline_queue'))[0].attempted_at);
  [...timers.values()].at(-1)(); // the receipt delay, while POST stays held
  await replay;
  assert.equal(posts,1);assert.equal(reads,1);assert.equal(ctx.offlineQueue.length,0);
  finish(new Response('{"ok":true,"submitted":true}'));await new Promise(setImmediate);
});

test('an unaccepted or wrong-identity receipt never clears the local message',async()=>{
  for(const receipt of [{ok:true,accepted:false,msg_id:'wanted'},{ok:true,accepted:true,msg_id:'other',id:'not-ours'}]){
    const {ctx,timers}=fixture(['_waitForMessageReceipt']);
    await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"retain","msg_id":"wanted"}'});
    let finish;ctx._origFetch=url=>url.includes('?msg_id=')?Promise.resolve(new Response(JSON.stringify(receipt))):new Promise(resolve=>{finish=resolve});
    const replay=ctx.runSyncBanner();await new Promise(setImmediate);[...timers.values()].at(-1)();await new Promise(setImmediate);
    assert.equal(ctx.offlineQueue.length,1);
    finish(new Response('temporarily unavailable',{status:503}));await replay;
    assert.equal(ctx.offlineQueue.length,1);
  }
});

test('an attempted send is removed only after the reader confirms; an unattempted one at once',async()=>{
  const {ctx,stored}=fixture(['_outboxRemoveMessage']);ctx._peekMessagesRender=()=>{};
  const asked=[];let answer=false;ctx.showConfirm=async msg=>{asked.push(msg);return answer;};
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"retain","msg_id":"m1"}'});
  await ctx._mutateQueue(rows=>{rows[0].attempted_at=Date.now()});
  await ctx._outboxRemoveMessage(ctx.offlineQueue[0].id);
  assert.equal(JSON.parse(stored.get('amux_offline_queue')).length,1,'declining the confirmation keeps it');
  assert.match(asked[0],/may already be with worker/);
  answer=true;await ctx._outboxRemoveMessage(ctx.offlineQueue[0].id);assert.equal(ctx.offlineQueue.length,0);
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"fresh","msg_id":"m2"}'});
  asked.length=0;await ctx._outboxRemoveMessage(ctx.offlineQueue[0].id);
  assert.equal(ctx.offlineQueue.length,0);assert.equal(asked.length,0,'an unattempted message needs no confirmation');
});

test('a refused message waits for a decision and no longer holds later messages to the same worker',async()=>{
  const {ctx}=fixture();
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"refused","msg_id":"r1"}'});
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"later","msg_id":"r2"}'});
  const posts=[];
  ctx._origFetch=async (_url,init)=>{const id=JSON.parse(init.body).msg_id;posts.push(id);
    return id==='r1'?new Response('{"error":"nothing was pasted"}',{status:409}):new Response('{"ok":true,"submitted":true}');};
  await ctx.runSyncBanner(true);await ctx.runSyncBanner(true);
  const head=ctx.offlineQueue.find(q=>JSON.parse(q.options.body).msg_id==='r1');
  assert.equal(head.needs_decision,'refused');
  assert.ok(posts.includes('r2'),'the later message was delivered: '+posts.join(','));
  assert.equal(posts.filter(id=>id==='r1').length,1,'a refused message is not retried on its own');
  assert.equal(ctx.offlineQueue.length,1);
});

test('a message refused in an earlier session (owner, 2026-10-03) stops blocking the ones queued after it',async()=>{
  const {ctx}=fixture();
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"old refused","msg_id":"o1"}'});
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"note","msg_id":"o2"}'});
  // The shape a phone kept for two days: a refused head, blocked, from a build before these rules.
  await ctx._mutateQueue(rows=>{Object.assign(rows[0],{attempted_at:Date.now()-3600000,attempts:1,state:'blocked',
    error:'409: nothing was pasted'});});
  const posts=[];ctx._origFetch=async (_url,init)=>{posts.push(JSON.parse(init.body).msg_id);return new Response('{"ok":true,"submitted":true}');};
  await ctx.runSyncBanner(true);
  assert.deepEqual(posts,['o2'],'only the later note is sent; the refused head waits for the reader');
  assert.equal(ctx.offlineQueue.length,1);assert.equal(ctx.offlineQueue[0].needs_decision,'refused');
});

test('an unconfirmed message stops being checked after the bound and Retry resends the same msg_id once',async()=>{
  const {ctx}=fixture(['_outboxRetryNow']);ctx._peekMessagesRender=()=>{};
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"unsure","msg_id":"u1"}'});
  await ctx._mutateQueue(rows=>{Object.assign(rows[0],{attempted_at:Date.now(),delivery_uncertain:true,
    checking_since:Date.now()-vm.runInContext('_OUTBOX_DECIDE_AFTER_MS',ctx)-1000});});
  const reqs=[];ctx._origFetch=async (url,init)=>{reqs.push((init?.method||'GET')+' '+url);return new Response('{"ok":true,"submitted":true}');};
  await ctx.runSyncBanner(true);
  assert.equal(ctx.offlineQueue[0].needs_decision,'unconfirmed');assert.equal(reqs.length,0,'no further confirmation reads');
  await ctx._outboxRetryNow(ctx.offlineQueue[0].id);await ctx._syncFlight;
  const sends=reqs.filter(r=>r.startsWith('POST'));
  assert.equal(sends.length,1,reqs.join(' | '));
  assert.equal(ctx.offlineQueue.length,0);
});

test('new input during a replay starts next tick instead of waiting for outage backoff', async () => {
  const {ctx,timers,timerDelays}=fixture();
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"first","msg_id":"one"}'});
  let release;const posts=[];
  ctx._origFetch=(_url,init)=>{
    posts.push(JSON.parse(init.body).msg_id);
    return posts.length===1 ? new Promise(resolve=>release=resolve)
      : Promise.resolve(new Response('{"ok":true,"submitted":true}'));
  };
  const replay=ctx.runSyncBanner();await new Promise(setImmediate);
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:'{"text":"second","msg_id":"two"}'});
  assert.equal(ctx.runSyncBanner(),replay);
  release(new Response('{"ok":true,"submitted":true}'));await replay;
  assert.equal(timerDelays.get(ctx._syncRetryTimer),0);
  timers.get(ctx._syncRetryTimer)();await ctx._syncFlight;
  assert.deepEqual(posts,['one','two']);assert.equal(ctx.offlineQueue.length,0);
});

test('post-input terminal polling is lightweight, serial and bounded', async () => {
  const {ctx,timers,timerDelays}=fixture(['_peekPollInterval','_stopPeekPoll','_schedulePeekPoll','_peekKickFast','_refreshPeekSoon','_peekPollNow']);
  let now=1000;const refreshes=[];let requestMs=0;let duringRequest=null;
  Object.assign(ctx,{performance:{now:()=>now},peekSession:'lane',peekTimer:null,_peekUrgentUntil:0,_peekLastChangeMs:0,
    _peekPollGen:0,_peekPollActive:true,_peekPollSession:null,_peekPrevStatus:'active',_peekFullPending:false,_peekLastFullMs:900,_peekLastFullAttemptMs:900,_PEEK_HISTORY_REFRESH_MS:30000,
    _peekPollInFlight:false,_peekPollAgain:false,
    sessions:[{name:'lane',status:'waiting'}],_peekPollBeacon(){},_peekUpdateBranch(){},
    refreshPeek:async (live=false)=>{refreshes.push(live);if(!live){ctx._peekLastFullAttemptMs=now;return;}if(duringRequest)duringRequest();now+=requestMs;}});
  ctx._refreshPeekSoon();assert.equal(timerDelays.get(ctx.peekTimer),0);
  await timers.get(ctx.peekTimer)();assert.deepEqual(refreshes,[true]);
  assert.equal(timerDelays.get(ctx.peekTimer),100);
  now=3000;await timers.get(ctx.peekTimer)();assert.deepEqual(refreshes,[true,false,true]);
  assert.ok(timerDelays.get(ctx.peekTimer)>100);
  // AMUX-4802: the cadence is a PERIOD. The idle setting is 500ms since
  // 6efbc8fc, so a 200ms request waits 300, not 500. The request's duration
  // used to be added on top.
  now=20000;requestMs=200;await timers.get(ctx.peekTimer)();
  assert.equal(timerDelays.get(ctx.peekTimer),300);
  // A request slower than the period still leaves a gap: serial and bounded.
  now=40000;requestMs=5000;await timers.get(ctx.peekTimer)();
  assert.equal(timerDelays.get(ctx.peekTimer),40);
  // A caller asking for a tick WHILE one is in flight starts no second fetch.
  // It gets one more tick straight after, so nothing is dropped or reordered.
  now=60000;requestMs=0;const before=refreshes.length;
  duringRequest=()=>{assert.equal(ctx._peekPollInFlight,true);ctx._peekPollNow();};
  await timers.get(ctx.peekTimer)();duringRequest=null;
  assert.equal(refreshes.length,before+1,'no concurrent fetch was started');
  assert.equal(timerDelays.get(ctx.peekTimer),40);
  // Idle, with the loop waiting on its timer, the same call pulls the tick forward.
  await timers.get(ctx.peekTimer)();assert.ok(timerDelays.get(ctx.peekTimer)>40);
  ctx._peekPollNow();assert.equal(timerDelays.get(ctx.peekTimer),0);
  ctx.document.hidden=true;ctx._schedulePeekPoll();assert.equal(ctx.peekTimer,null);
});


test('distinct fast taps fire while synthetic click echoes remain suppressed', () => {
  const {ctx}=fixture(['_btnGestureStart','_btnFire','_btnTouchStart']);
  let now=1000;let calls=0;
  const button={closest:()=>button};
  Object.assign(ctx,{performance:{now:()=>now},_tapTrace:[],_tapTraceEv(){},_btnDbg(){},_btnTouchX:0,_btnTouchY:0});
  const event=type=>({type,target:button,currentTarget:button,detail:1});
  ctx._btnGestureStart(event('pointerdown'));ctx._btnFire(event('pointerup'),()=>calls++);
  ctx._btnFire(event('click'),()=>calls++);assert.equal(calls,1);
  now+=40;ctx._btnGestureStart(event('pointerdown'));ctx._btnFire(event('pointerup'),()=>calls++);
  ctx._btnFire(event('click'),()=>calls++);assert.equal(calls,2);
  now+=40;ctx._btnTouchStart({...event('touchstart'),touches:[{clientX:1,clientY:1}]});
  ctx._btnFire(event('touchend'),()=>calls++);ctx._btnFire(event('click'),()=>calls++);assert.equal(calls,3);
});


test('a dropped stream reads Live during the reconnect grace, then Polling', () => {
  // A server rebuild ends every stream; the pill must not flash a disconnect
  // while the first reconnect runs (3b8b7d63).
  const {ctx, element} = fixture(['updateConnectionStatus']);
  const badge = element('conn-status'); badge.id = 'conn-status';
  ctx.document.querySelectorAll = () => [badge];
  Object.assign(ctx, {_sessionLoadError:null, _boardReadError:'', _syncReadError:'', _liveSSE:false,
    _sseGraceUntil:Date.now() + 5000, _recordConnState() {}, _sessionReadNotice:() => '', _workersAsOfNote:() => '', online:true});
  ctx.offlineQueue = [];
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, 'Live', 'inside the grace a dropped stream still reads Live');
  ctx._sseGraceUntil = Date.now() - 1;
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, 'Polling', 'after the grace the true state shows');
  ctx._sseGraceUntil = Date.now() + 5000; ctx.online = false;
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, 'Offline', 'the grace never hides a real offline');
});

test('offline banner distinguishes blocked work from changes that will retry', () => {
  // The distinction now lives in the status badge (blocked wins: "N failed")
  // and the status modal; the homepage banner is always hidden (07b42586).
  const {ctx, element} = fixture(['updateConnectionStatus']);
  const badge = element('conn-status'); badge.id = 'conn-status';
  ctx.document.querySelectorAll = () => [badge];
  Object.assign(ctx, {_sessionLoadError:null, _boardReadError:'', _syncReadError:'',
    _liveSSE:false, _sseGraceUntil:0, _recordConnState() {}, _sessionReadNotice:() => '', _workersAsOfNote:() => '', online:false});
  ctx.offlineQueue = [{id:'blocked',state:'blocked',error:'409: revision conflict',url:'/api/board/TASK-1',timestamp:Date.now()}];
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, '1 failed');
  ctx.offlineQueue.push({id:'pending',url:'/api/board/TASK-2',timestamp:Date.now()});
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, '1 failed', 'a retryable op must not hide the one that needs review');
  ctx.online = true;
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, '1 failed');
  ctx.offlineQueue = [{id:'pending',url:'/api/board/TASK-2',timestamp:Date.now()}];
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, 'Polling', 'online: a fresh queued op is ordinary delivery');
  ctx.online = false;
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, '1 pending', 'offline: queued work reads as pending, not failed');
  ctx.online = true;
  ctx.offlineQueue = [{id:'stalled',url:'/api/board/TASK-2',timestamp:Date.now()-3*60*60*1000}];
  ctx.updateConnectionStatus();
  assert.equal(badge.textContent, '1 pending', 'a stalled op keeps the badge in its waiting state');
  assert.equal(element('offline-ops').innerHTML, '');
});

test('a stale failed-row dismiss cannot remove work another tab has resumed', async () => {
  const {ctx, stored} = fixture(['_dismissQueuedOp', '_clearBlockedOps']);
  const old = {id:'resumed',state:'blocked',url:'/api/board/TASK-1'};
  ctx.offlineQueue = [old];
  stored.set('amux_offline_queue',JSON.stringify([{...old,state:'pending'},{id:'still-blocked',state:'blocked',url:'/api/board/TASK-2'}]));
  const events=[];ctx.amuxTrack=(...args)=>events.push(args);
  await ctx._dismissQueuedOp('resumed');
  assert.deepEqual(JSON.parse(stored.get('amux_offline_queue')).map(q=>q.id),['resumed','still-blocked']);
  assert.equal(events[0][0],'outbox_dismiss_ignored');
  await ctx._clearBlockedOps();
  assert.deepEqual(JSON.parse(stored.get('amux_offline_queue')).map(q=>q.id),['resumed']);
});


test('uncertain message receipt never becomes a synced checkmark or deletes intent', async()=>{
  const {ctx,stored,element}=fixture();
  await ctx._queueOp('/api/sessions/worker/send',{method:'POST',body:JSON.stringify({text:'with @/tmp/evidence.txt',msg_id:'uncertain'})});
  ctx._origFetch=async()=>new Response(JSON.stringify({ok:false,submission:'uncertain'}),{status:409});
  await ctx.runSyncBanner();
  const rows=JSON.parse(stored.get('amux_offline_queue'));
  assert.equal(rows.length,1);assert.equal(rows[0].state,'pending');assert.equal(rows[0].delivery_uncertain,true);
  assert.equal(JSON.parse(rows[0].options.body).msg_id,'uncertain');
  assert.equal(element('sync-title-text').textContent,'0 synced, 1 awaiting confirmation');
  assert.doesNotMatch(element('sync-items').innerHTML,/sync-item done/);
});

test('steering rows survive reload and time passage without merging identical requests',async()=>{
  const {ctx,stored}=fixture(['_steerQueueFor']);
  for(const id of ['one','two'])await ctx._queueOp('/api/sessions/worker/steer',{method:'POST',body:JSON.stringify({text:'same text',msg_id:id})});
  await ctx._mutateQueue(q=>{for(const r of q)r.timestamp-=600000});
  const reloaded=fixture(['_steerQueueFor'],{stored});
  reloaded.ctx.offlineQueue=reloaded.ctx._readQueue();
  const rows=reloaded.ctx._steerQueueFor({name:'worker',steering:[]});
  assert.equal(rows.length,2);assert.ok(rows.every(r=>r.pending));assert.notEqual(rows[0].id,rows[1].id);
  await reloaded.ctx._mutateQueue(q=>q.splice(0,q.length));
  assert.equal(reloaded.ctx._steerQueueFor({name:'worker',steering:[]}).length,0,'delivered steering leaves no optimistic ghost');
});


test('quiet batches show individual receipts while one ordinary send stays quiet', async()=>{
  for(const count of [1,2]) {
    const {ctx,element}=fixture();let shown=false;
    element('sync-banner').classList.add=()=>{shown=true};
    for(let i=0;i<count;i++)await ctx._queueOp('/api/board/TASK-'+i,patch);
    ctx._origFetch=async url=>new Response(JSON.stringify({id:url.split('/').pop()}),{status:200});
    await ctx.runSyncBanner(true);
    // The checklist no longer opens on its own for any batch size (The owner
    // 2026-09-24: "keep it in the pending/live status at the top"); progress
    // is the connection pill, and a tap on it opens the list.
    assert.equal(shown,false);
    assert.equal(ctx.offlineQueue.length,0);
  }
});

test('offline board editing requires a complete versioned snapshot and never masks an HTTP refusal', async () => {
  const {ctx} = fixture(['_bdCompleteSnapshot', '_bdReadSnapshot']);
  const full = {id:'TASK-1', title:'Cached task', desc:'Keep this prose', status:'todo', rev:7,
    session:null, due:null, due_time:null, tags:[], gate:['Preserve evidence']};
  let cached = full, writes = 0, reads = 0;
  Object.assign(ctx, {online:false, _bdAudit() {}, _idb:{
    getIssue:async () => {reads++; return cached;}, putIssue:async () => {writes++;},
  }});
  assert.equal((await ctx._bdReadSnapshot('TASK-1')).rev, 7);
  for (const invalid of [{...full, id:'TASK-2'}, {...full, rev:null}, {...full, deleted:1},
    {...full, desc:undefined}, {...full, gate:null}, {...full, session:undefined}]) {
    cached = invalid;
    assert.equal(await ctx._bdReadSnapshot('TASK-1'), null);
  }
  cached = full; ctx.online = true;
  for (const status of [403,404,409,503]) {
    const before = reads;
    ctx.fetch = async () => new Response('{}', {status});
    assert.equal(await ctx._bdReadSnapshot('TASK-1'), null);
    assert.equal(reads, before, 'a server refusal must not fall back to a stale row');
  }
  ctx.fetch = async () => {throw new TypeError('Network unavailable');};
  assert.equal((await ctx._bdReadSnapshot('TASK-1')).desc, full.desc);
  ctx.fetch = async () => new Response(JSON.stringify({...full, rev:8}));
  assert.equal((await ctx._bdReadSnapshot('TASK-1')).rev, 8);
  assert.equal(writes, 1);
});

test('offline snapshot hydration cannot authorize a different card after navigation', async () => {
  const {ctx} = fixture(['_bdHydrate']);
  let resolve;
  Object.assign(ctx, {boardDetailId:'TASK-1', _boardDetailOpenGeneration:1,
    boardItems:[], _bdHydrated:false, _bdLoadedIdentity:null,
    _bdReadSnapshot:() => new Promise(done => {resolve=done;})});
  const pending = ctx._bdHydrate('TASK-1');
  ctx.boardDetailId='TASK-2'; ctx._boardDetailOpenGeneration=2;
  resolve({id:'TASK-1', rev:7});
  assert.equal(await pending, false);
  assert.equal(ctx._bdHydrated, false);
  assert.equal(ctx._bdLoadedIdentity, null);
});

test('file reconnect checks only a confirmed durable receipt and retains failed bytes for retry', async () => {
  const {ctx, element, timers} = fixture(['_syncOneUpload']);
  let rows = [{id:'file-1', name:'evidence.bin', surface:'directory', totalChunks:2}];
  let confirm; const refreshed=[];
  Object.assign(ctx, {_filesPath:'/folder', _explorePath:'/folder', loadFiles:path => refreshed.push('files:' + path), loadExplore:path => refreshed.push('explore:' + path),
    _upqList:async () => rows, _storedUploadFile:() => ({}), _uploadStorageError() {}, _upqRenderBadge() {},
    _upqRemove:async id => {rows = rows.filter(row => row.id !== id);},
    _runUpload:async f => {await new Promise(resolve => {confirm = resolve;}); f.error='Connection dropped';},
  });
  const replay = ctx.runSyncBanner(); await new Promise(setImmediate);
  assert.equal(rows.length, 1);
  assert.match(element('sync-items').innerHTML, /running/);
  assert.doesNotMatch(element('sync-items').innerHTML, /sync-item done/);
  confirm(); await replay;
  assert.equal(rows.length, 1);
  assert.equal(element('sync-title-text').textContent, '0 synced, 1 waiting to send');
  assert.ok(timers.size, 'an upload-only failure schedules an automatic retry');
  ctx._runUpload=async f => {f.path='/tmp/evidence.bin'; f.url='/api/upload/evidence.bin';};
  await ctx.runSyncBanner();
  assert.equal(rows.length, 0);
  assert.equal(element('sync-title-text').textContent, '1 synced');
  assert.equal(ctx._uploadSyncPending, false);
  assert.ok(refreshed.includes('files:/folder'));
  assert.ok(refreshed.includes('explore:/folder'));
});

test('browser offline does not retry writes or cover the editor with a failed sync banner', async () => {
  const {ctx, element} = fixture(); await enqueue(ctx);
  ctx.navigator.onLine=false;
  ctx._origFetch=async () => {assert.fail('no network attempts while the browser is explicitly offline');};
  await ctx.runSyncBanner();
  assert.equal(ctx.offlineQueue.length, 1);
  assert.equal(element('sync-items').innerHTML, '');
  ctx.navigator.onLine=true;
  ctx._origFetch=async () => new Response('{"id":"TASK-1"}');
  await ctx.runSyncBanner();
  assert.equal(ctx.offlineQueue.length, 0);
  assert.equal(element('sync-title-text').textContent, '1 synced');
});

test('reconnect retries retain completed file checkmarks without uploading those files twice', async () => {
  const {ctx, element} = fixture(); await enqueue(ctx);
  let uploads=[{id:'evidence',name:'evidence.txt'}], uploadsSent=0;
  let visible=false;
  element('sync-banner').classList={contains:() => visible, add() {visible=true;}, remove() {visible=false;}};
  Object.assign(ctx, {_upqList:async () => uploads, _upqRenderBadge() {},
    _syncOneUpload:async () => {uploadsSent++; uploads=[];},
    _origFetch:async () => new Response('unavailable',{status:503})});
  await ctx.runSyncBanner();
  assert.equal(element('sync-title-text').textContent,'1 synced, 1 waiting to send');
  ctx._origFetch=async () => new Response('{"id":"TASK-1"}');
  await ctx.runSyncBanner();
  assert.equal(element('sync-title-text').textContent,'2 synced');
  assert.equal(uploadsSent,1);
  assert.equal((element('sync-items').innerHTML.match(/sync-item done/g)||[]).length,2);
});

test('a queue entry removed in another tab cannot earn an acknowledgement checkmark', async () => {
  const {ctx, stored, element} = fixture(); await enqueue(ctx);
  ctx._outboxDeliveryLock=async (name, work) => {if(name.startsWith('amux-outbox-delivery:')) stored.set('amux_offline_queue','[]'); return work();};
  await ctx.runSyncBanner();
  assert.equal(element('sync-title-text').textContent,'0 synced, 1 skipped');
  assert.doesNotMatch(element('sync-items').innerHTML,/sync-item done/);
});

test('background history import never enters the user outbox or claims a failed migration completed', async () => {
  const {ctx} = fixture(['_loadCmdHistoryFromServer']);
  let status=503;
  Object.assign(ctx,{_cmdHistory:['retained local history'],_cmdHistoryServerLoaded:false,
    fetch:async (url,options) => {
      if(url.includes('/import')) {assert.equal(options._skipOutbox,true); return new Response('{}',{status});}
      return new Response('[]');
    }});
  await ctx._loadCmdHistoryFromServer(); assert.equal(ctx._cmdHistoryServerLoaded,false);
  status=200; await ctx._loadCmdHistoryFromServer(); assert.equal(ctx._cmdHistoryServerLoaded,true);
});

test('history migration never promotes a pending message to sent history before replay', async () => {
  const {ctx} = fixture(['_loadCmdHistoryFromServer']);
  await ctx._queueOp('/api/sessions/owned/steer',{method:'POST',body:JSON.stringify({text:'not delivered',msg_id:'pending'})});
  Object.assign(ctx,{_cmdHistory:[{text:'not delivered',session:'owned'}],_cmdHistoryServerLoaded:false,
    _msgNorm:x => x, _mergeUnechoed:() => ctx._cmdHistory, _peekReclassifyPrompts() {},
    fetch:async url => {assert.equal(url,'/api/history?limit=500'); return new Response('[]');}});
  await ctx._loadCmdHistoryFromServer();
  assert.equal(ctx._cmdHistory[0].text,'not delivered');
});

test('successful sync clears stale offline feedback without hiding unrelated failures', async () => {
  const {ctx, element} = fixture(); await enqueue(ctx);
  let visible=true, cancelled=false;
  Object.assign(ctx,{toastTimer:0});
  const toast=element('toast'); toast.textContent='Server unreachable — offline mode';
  toast.classList.remove=() => {visible=false;};
  toast.getAnimations=() => [{cancel() {cancelled=true;}}];
  await ctx.runSyncBanner();
  assert.equal(visible,false); assert.equal(cancelled,true);
  visible=true; toast.textContent='Upload failed: storage unavailable';
  ctx._clearSyncTransientToast(); assert.equal(visible,true);
});


test('repeated Stop clicks across tabs retain one durable intent and one replay', async () => {
  const shared = sharedStorage();
  const a = fixture([], shared), b = fixture([], shared);
  const url = '/api/sessions/tailspin/stop';
  await Promise.all([a.ctx._queueOp(url, {method:'POST'}), b.ctx._queueOp(url, {method:'POST'})]);
  assert.equal(JSON.parse(a.stored.get('amux_offline_queue')).length, 1);
  let calls = 0;
  a.ctx._origFetch = async () => {calls++; return new Response('{"ok":true,"message":"stopping"}', {status:202});};
  await a.ctx.runSyncBanner();
  assert.equal(calls, 1);
  assert.equal(a.ctx.offlineQueue.length, 0);
});

test('Stop deduplication preserves a later Stop after Start and separate worker intent', async () => {
  const {ctx} = fixture();
  for (const url of ['/api/sessions/a/stop', '/api/sessions/b/stop', '/api/sessions/a/stop', '/api/sessions/a/start', '/api/sessions/a/stop'])
    await ctx._queueOp(url, {method:'POST'});
  assert.deepEqual(Array.from(ctx.offlineQueue, q => q.url), ['/api/sessions/a/stop', '/api/sessions/b/stop', '/api/sessions/a/start', '/api/sessions/a/stop']);
});


test('local settings never probe the gateway-only billing route', async () => {
  const nodes = new Map(['settings-billing-section','settings-billing-info','settings-billing-sep'].map(id=>[id,{style:{display:''}}]));
  const calls=[];
  const ctx=vm.createContext({_cloudEmail:'',document:{getElementById:id=>nodes.get(id)},fetch:async url=>{calls.push(url);return {ok:true,json:async()=>({stripe_configured:false})};}});
  for(const name of ['_loadCloudPlan','loadBillingSection'])vm.runInContext(code(name),ctx);
  await ctx._loadCloudPlan();await ctx.loadBillingSection();
  assert.deepEqual(calls,[]);assert.equal(nodes.get('settings-billing-section').style.display,'none');
  ctx._cloudEmail='owner@example.test';
  await ctx._loadCloudPlan();await ctx.loadBillingSection();
  assert.deepEqual(calls,['/api/stripe/status','/api/stripe/status'],'managed accounts still load their billing capability');
});

test('identity arriving after settings opened refreshes billing without another click',async()=>{
  const calls=[];
  const ctx=vm.createContext({_cloudEmail:'',location:{hostname:'example.test'},document:{getElementById:id=>id==='settings-menu'?{classList:{contains:()=>true}}:null},
    fetch:async()=>({ok:true,status:200,json:async()=>({is_cloud:true,email:'owner@example.test',has_api_key:true})}),
    // _initIdentity calls these too (2aa72c6b6 added _cloudOfferInit); a missing
    // one throws inside its try and the billing refresh this test pins never runs.
    _applyIdentityToSettings(){},_cloudOfferInit(){},_applyMemberLimit(){},_hdrSave(){},loadTeamSection(){},_loadGatewayOrgs(){},
    _loadCloudPlan(){calls.push('plan')},loadBillingSection(){calls.push('billing')}});
  vm.runInContext(code('_initIdentity'),ctx);await ctx._initIdentity();
  assert.deepEqual(calls,['plan','billing']);assert.equal(ctx._cloudEmail,'owner@example.test');
});

// A lock stub with Web Locks' steal: a {steal:true} request is granted at once,
// and the request it took the lock from rejects with an AbortError while that
// holder's callback keeps running. That rejection is WebKit's "lock was stolen
// by another request" (owner, 2026-10-25).
function stealingLocks() {
  const holders = new Map();
  return {request(name, options, work) {
    if (typeof options === 'function') { work = options; options = {}; }
    return new Promise((resolve, reject) => {
      const grant = () => {
        const prev = holders.get(name);
        holders.set(name, {reject});
        Promise.resolve().then(() => work({name})).then(resolve, reject)
          .finally(() => { if (holders.get(name)?.reject === reject) holders.delete(name); });
        return prev;
      };
      if (options.steal) {
        const prev = grant();
        if (prev) { const e = new Error('Lock was stolen by another request'); e.name = 'AbortError'; prev.reject(e); }
      } else if (!holders.has(name)) grant();
      else reject(Object.assign(new Error('busy'), {name: 'TimeoutError'}));
    });
  }};
}

test('a lock stolen from a holder that already ran resolves with its own work, once, and says so', async () => {
  const locks = stealingLocks();
  const {ctx} = fixture([], {locks});
  const beacons = [];
  ctx.fetch = async (url, init) => { if (String(url).includes('client-debug')) beacons.push(JSON.parse(init.body)); return new Response('{}'); };
  let release; let runs = 0;
  const slow = () => { runs++; return new Promise(r => { release = r; }); };
  const holder = ctx._lockRequest('amux-outbox-delivery:m1', {}, slow);
  await new Promise(setImmediate);
  const stealer = ctx._lockRequest('amux-outbox-delivery:m1', {steal: true}, async () => 'stealer-done');
  assert.equal(await stealer, 'stealer-done');
  release('holder-done');
  assert.equal(await holder, 'holder-done', 'the stolen holder resolves with its own result, not "lock was stolen"');
  assert.equal(runs, 1, 'the holder\'s work is not run a second time');
  assert.ok(beacons.some(b => b.verdict === 'outbox_lock_stolen_while_held' && b.lock === 'amux-outbox-delivery'), JSON.stringify(beacons));
  // A request that never got the lock still rejects: only a granted one is resolved.
  const waiting = ctx._lockRequest('amux-outbox-delivery:m2', {}, () => new Promise(() => {}));
  await new Promise(setImmediate);
  await assert.rejects(ctx._lockRequest('amux-outbox-delivery:m2', {}, async () => 1), e => e.name === 'TimeoutError');
  void waiting;
});

// Web Locks with a queue, and WebKit's gap between granting a lock and calling
// its callback: a steal in that gap rejects a request whose work never ran
// (owner, 2026-10-25, "still" after the stolen-while-held fix).
function queuedStealingLocks() {
  const held = new Map(), queues = new Map();
  const next = name => { const q = queues.get(name) || []; if (!held.has(name) && q.length) q.shift()(); };
  return {request(name, options, work) {
    if (typeof options === 'function') { work = options; options = {}; }
    return new Promise((resolve, reject) => {
      const grant = () => {
        const me = {reject, ran: false};
        held.set(name, me);
        // The callback runs a macrotask after the grant: the gap a steal can land in.
        setImmediate(() => {
          if (held.get(name) !== me) return;
          me.ran = true;
          Promise.resolve().then(() => work({name})).then(resolve, reject)
            .finally(() => { if (held.get(name) === me) { held.delete(name); next(name); } });
        });
      };
      if (options.steal) {
        const prev = held.get(name);
        if (prev) { held.delete(name); const e = new Error('Lock was stolen by another request'); e.name = 'AbortError'; prev.reject(e); }
        grant();
      } else {
        options.signal?.addEventListener?.('abort', () => reject(Object.assign(new Error('timed out'), {name: 'TimeoutError'})));
        if (!queues.has(name)) queues.set(name, []);
        queues.get(name).push(grant); next(name);
      }
    });
  }};
}

test('a lock stolen before its work started waits its turn and runs once, instead of "lock was stolen"', async () => {
  const locks = queuedStealingLocks();
  const {ctx} = fixture([], {locks});
  const beacons = [];
  ctx.fetch = async (url, init) => { if (String(url).includes('client-debug')) beacons.push(JSON.parse(init.body)); return new Response('{}'); };
  const order = [];
  // Granted, then stolen by another shown window before its callback ran.
  const first = ctx._lockRequest('amux-outbox-replay', {steal: true}, async () => { order.push('first'); return 'first-done'; });
  const thief = ctx._lockRequest('amux-outbox-replay', {steal: true}, async () => { order.push('thief'); return 'thief-done'; });
  assert.equal(await thief, 'thief-done');
  assert.equal(await first, 'first-done', 'the request whose work never ran waits its turn rather than rejecting');
  assert.deepEqual(order, ['thief', 'first'], 'each work runs once, the robbed one after the thief');
  assert.ok(beacons.some(b => b.verdict === 'outbox_lock_stolen_before_run' && b.lock === 'amux-outbox-replay' && b.steal === 1), JSON.stringify(beacons));
});

test('a message delivery lock stolen before its work started yields: the thief delivers, the message goes once', async () => {
  // The replay retry above must not reach a message's delivery lock: the thief
  // is another window delivering that same message, and retrying sent it twice
  // (outbox-stalled-window red on f47ddbe29: 2 posts of one msg_id).
  const locks = queuedStealingLocks();
  const {ctx} = fixture([], {locks});
  ctx.fetch = async () => new Response('{}');
  const sends = [];
  const first = ctx._lockRequest('amux-outbox-delivery:q1', {steal: true}, async () => { sends.push('first'); return 'first-done'; })
    .then(v => v, e => e);
  const thief = ctx._lockRequest('amux-outbox-delivery:q1', {steal: true}, async () => { sends.push('thief'); return 'thief-done'; });
  assert.equal(await thief, 'thief-done');
  const robbed = await first;
  assert.equal(robbed && robbed.name, 'AbortError', 'the robbed delivery yields to the window that took it over');
  await new Promise(r => setImmediate(r));
  assert.deepEqual(sends, ['thief'], 'the message is delivered once');
});

// A WORKER DELETE NEVER WAITS IN THE OUTBOX (2026-11-16). Queued, it sat behind
// a replay that stalled across windows: 8 deletes of two workers from two
// browsers, none in the request log, and the workers came back.
function shippedSkipList(ctx) {
  for (const name of ['_OUTBOX_ANSWER_NOW_ROUTES', '_OUTBOX_SKIP', '_OUTBOX_ANSWER_NOW']) vm.runInContext(declaration(name), ctx);
}

test('the shipped skip list keeps worker deletes out of the outbox and nothing else of a worker', () => {
  const {ctx} = fixture();
  shippedSkipList(ctx);
  const post = {method: 'POST'};
  assert.equal(ctx._outboxQueueable('/api/sessions/test2/delete', post), false);
  assert.equal(ctx._outboxQueueable('https://amux.test/api/sessions/a%20b/delete?x=1', post), false);
  // Other worker actions, and a worker NAMED delete, stay queueable.
  assert.equal(ctx._outboxQueueable('/api/sessions/test2/stop', post), true);
  assert.equal(ctx._outboxQueueable('/api/sessions/delete/start', post), true);
  assert.equal(ctx._outboxQueueable('/api/sessions/delete-me/archive', post), true);
  assert.equal(ctx._outboxQueueable('/api/board/TASK-1', patch), true);
});

test('every route that answers now is also never queued: one list builds both (vision review of 29f1124ad A10)', () => {
  const {ctx} = fixture();
  shippedSkipList(ctx);
  const post = {method: 'POST'};
  const re = name => vm.runInContext(name, ctx);   // a const in the context is not a property of it
  for (const url of ['/api/boxes', '/api/boxes/b1/exec', '/api/inference/run', '/api/mdai/run', '/api/files/mdai/chat',
    '/api/email/approve/A1', '/api/email/reject/A1', '/api/sessions/w1/delete']) {
    assert.equal(re('_OUTBOX_ANSWER_NOW').test(url), true, 'answers now: ' + url);
    assert.equal(ctx._outboxQueueable(url, post), false, 'never queued: ' + url);
  }
  // Skip-only routes are not dropped from an old queue.
  assert.equal(re('_OUTBOX_ANSWER_NOW').test('/api/client-debug'), false);
  assert.equal(re('_OUTBOX_SKIP').test('/api/client-debug'), true);
  assert.equal(ctx._outboxQueueable('/api/boxesmith/x', post), true, 'a longer name is not a box route');
});

function apiCallFixture(fetchImpl) {
  const f = fixture(['apiCall', '_isLocallyQueued']);
  shippedSkipList(f.ctx);
  const toasts = []; const calls = [];
  Object.assign(f.ctx, {
    showToast: t => toasts.push(t), setOnline() {}, _warnIgnoredFields() {}, console: {...console, error() {}},
    fetch: async (url, init) => { calls.push(String(url)); return fetchImpl(url, init); },
  });
  return {...f, toasts, calls};
}

test('a delete pressed while this tab believes it is offline goes to the server, not the queue', async () => {
  const {ctx, calls} = apiCallFixture(async () => new Response('{"ok":true}', {status: 200}));
  vm.runInContext('online = false', ctx);
  const r = await ctx.apiCall('/api/sessions/test2/delete', {method: 'POST', headers: {'X-Amux-UI-Token': 't'}});
  assert.equal(r && r.status, 200, 'the server answered the delete');
  assert.deepEqual(calls, ['/api/sessions/test2/delete']);
  assert.equal(ctx._readQueue().length, 0, 'nothing waits in the outbox');
  // A queueable write under the same belief is still queued, untouched.
  assert.equal(await ctx.apiCall('/api/board/TASK-1', {...patch}), null);
  assert.deepEqual(calls, ['/api/sessions/test2/delete'], 'the board edit did not hit the network');
  assert.equal(ctx._readQueue().length, 1);
});

test('a delete the server cannot be reached for says so and is not queued', async () => {
  const {ctx, toasts} = apiCallFixture(async () => { throw new TypeError('Failed to fetch'); });
  assert.equal(await ctx.apiCall('/api/sessions/test2/delete', {method: 'POST'}), null);
  assert.equal(ctx._readQueue().length, 0, 'no delete waits to replay later');
  assert.ok(toasts.some(t => /^Not done: the server could not be reached/.test(t)), JSON.stringify(toasts));
});

test('worker deletes already queued are dropped at load and the count is reported', async () => {
  const {ctx} = fixture(['_outboxDropAnswerNow']);
  shippedSkipList(ctx);
  const beacons = [];
  ctx.fetch = async (url, init) => { if (String(url).includes('client-debug')) beacons.push(JSON.parse(init.body)); return new Response('{}'); };
  // Entries written before the skip list knew about deletes.
  await ctx._mutateQueue(q => { q.push(
    {id: 'd1', url: '/api/sessions/test2/delete', options: {method: 'POST'}, timestamp: Date.now()},
    {id: 'd2', url: '/api/sessions/test/delete', options: {method: 'POST'}, timestamp: Date.now()},
    {id: 'b1', url: '/api/board/TASK-1', options: {...patch}, timestamp: Date.now()}); });
  await ctx._outboxDropAnswerNow();
  assert.deepEqual(ctx._readQueue().map(q => q.id), ['b1']);
  assert.ok(beacons.some(b => b.verdict === 'answer_now_dropped' && b.dropped === 2 && b.n_considered === 3), JSON.stringify(beacons));
});

// Owner, 2026-12-25: "offline sync needs to feel like magic it should just
// continue until it succeeds". A phone that keeps failing with "Load failed"
// for a long outage never gives up, never shows a failure, and sends the
// change the first time the network answers.
test('a long outage of "Load failed" never gives up or shows failed, and the next answer drains it', async () => {
  const {ctx, element, timers} = fixture(); await enqueue(ctx);
  const said = [];
  ctx._outboxDiagnostic = (verdict, fields) => said.push({verdict, ...fields});
  ctx._origFetch = async () => { throw new TypeError('Load failed'); };
  for (let i = 0; i < 12; i++) await ctx.runSyncBanner();
  assert.equal(ctx.offlineQueue.length, 1);
  const q = ctx.offlineQueue[0];
  assert.equal(q.attempts || 0, 0, 'a dropped connection costs no attempt');
  assert.notEqual(q.state, 'blocked');
  assert.equal(ctx._writeError, '');
  assert.equal(element('sync-title-text').textContent, '0 synced, 1 waiting to send');
  assert.doesNotMatch(element('sync-items').innerHTML, /sync-item failed/);
  assert.match(element('sync-items').innerHTML, /sends when the connection is back/);
  assert.ok(timers.size, 'a retry is scheduled');
  assert.ok(said.some(d => d.verdict === 'outbox_waiting_for_connection' && d.misses >= 1), 'each waiting pass is logged');
  ctx._origFetch = async () => new Response('{"id":"TASK-1"}', {status:200});
  await ctx.runSyncBanner();
  assert.equal(ctx.offlineQueue.length, 0);
  assert.equal(element('sync-title-text').textContent, '1 synced');
});

test('a change that gave up on a dropped connection before this fix goes back in line and is sent', async () => {
  const {ctx, element} = fixture(); await enqueue(ctx);
  await ctx._mutateQueue(current => Object.assign(current[0], {state: 'blocked', attempts: 5, error: 'Gave up after 5 failed attempts', timestamp: Date.now()}));
  ctx._origFetch = async () => new Response('{"id":"TASK-1"}', {status:200});
  await ctx.runSyncBanner();
  assert.equal(ctx.offlineQueue.length, 0, 'the old give-up is re-armed and delivered');
  assert.equal(element('sync-title-text').textContent, '1 synced');
});

// Vision review of a5c1f1d7e (A4): a read of what waits on this device that
// fails was only in the console, and its rows vanished. It reaches the server
// log once per failure stretch, and the end of the stretch is said too.
test('a waiting-uploads read that fails is reported once per failure stretch, and its end too', async () => {
  const {ctx} = fixture(['_hereRows', '_hereRefresh']);
  vm.runInContext(declaration('_hereFailing'), ctx);
  const sent = [];
  let fail = true;
  Object.assign(ctx, {
    online: true, offlineQueue: [], drafts: [], _dictPendingRows: [], _durableAttachments: new Map(),
    _hereBusy: false, _hereOfflineSince: 0, _savedShown: 0, _ops: {mirror() {}},
    AmuxState: {hereRow: o => o, offlineRow: () => null, worthShowing: r => r},
    _recorderUsed: () => false,
    _upqList: async () => { if (fail) throw new Error('quota read failed'); return []; },
    _outboxDiagnostic: (verdict, fields) => sent.push(verdict + ':' + fields.queue),
    console: {...console, warn() {}},
  });
  vm.runInContext('var _hereBusy = false, _hereOfflineSince = 0, _savedShown = 0;', ctx);
  for (let i = 0; i < 3; i++) await ctx._hereRefresh();
  assert.deepEqual(sent, ['here_queue_unreadable:uploads'], 'one report for three failed reads');
  fail = false;
  await ctx._hereRefresh(); await ctx._hereRefresh();
  assert.deepEqual(sent, ['here_queue_unreadable:uploads', 'here_queue_readable_again:uploads']);
});
