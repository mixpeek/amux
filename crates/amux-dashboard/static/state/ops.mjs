// Background operations on the page (server: api/ops.rs; design:
// docs/design/background-operations.md). One store of rows, fed by the `ops:all`
// room and GET /api/ops, and one way to draw them:
//   - the "In the background" part of the Notifications panel,
//   - the bell, which says that something is running or has failed,
//   - any element with data-op="<kind>:<key>", which shows that operation in place.
// A feature starts work with runOp() or a plain fetch and writes no poller.
export const opLive = op => !op.finished_at;

export function opKey(op) { return op.kind + ':' + op.key; }

export function opView(op, now = Date.now()) {
  const percent = op.total > 0 ? Math.max(0, Math.min(100, Math.floor((op.done || 0) / op.total * 100))) : null;
  const wait = Math.max(0, Math.ceil(((op.next_attempt_at || now) - now) / 1000));
  const said = {
    queued: 'Starting',
    running: [percent === null ? 'Running' : percent + '%', op.note, op.attempt > 1 ? 'try ' + op.attempt + ' of ' + op.max_attempts : ''].filter(Boolean).join(' · '),
    waiting: (wait ? 'Trying again in ' + (wait > 90 ? Math.round(wait / 60) + ' min' : wait + ' s') : 'Trying again') + (op.error ? ' · ' + op.error : ''),
    applied: op.note || 'Done',
    cancelled: op.note || 'Cancelled',
    failed: ['Failed: ' + (op.error || 'no reason given'), op.caution].filter(Boolean).join(' '),
  }[op.phase] || op.phase;
  return {percent, text:op.say || said, live:opLive(op), failed:op.phase === 'failed'};
}

export function createOps({storage, now = Date.now, onEnd = () => {}} = {}) {
  const SEEN = 'amux_ops_seen_at';
  const rows = new Map(), listeners = new Set(), waiters = new Map();
  let loaded = false, seenAt = 0;
  try { seenAt = Number(storage?.getItem(SEEN)) || 0; } catch (e) { console.warn('[ops] what was already looked at is not known; it shows as new', e); }
  const changed = () => { for (const l of listeners) l(); };
  function end(op) {
    for (const done of waiters.get(op.id) || []) done(op);
    waiters.delete(op.id);
  }
  function take(op, live) {
    const had = rows.get(op.id);
    // The room and a list read race: the newer row wins, and a tie is the same row.
    if (had && had.updated_at > op.updated_at) return false;
    rows.set(op.id, op);
    if (!opLive(op)) {
      end(op);
      // Told once. `live`: it came through the room, so it ended just now even
      // when this page never saw it running. A list read is history.
      if (had ? opLive(had) : live) onEnd(op);
    }
    return true;
  }
  return {
    put(op) { if (op?.id && take(op, true)) changed(); },
    load(list) {
      const here = new Set(list.map(op => op.id));
      for (const op of list) take(op, false);
      // Still going here and gone there: it ended and was cleared while this page slept.
      for (const [id, op] of rows) if (!op.local && opLive(op) && !here.has(id)) {
        rows.delete(id);
        end({...op, phase:'cancelled', note:'It ended while this page was away', finished_at:now()});
      }
      loaded = true;
      changed();
    },
    /** Everything waiting on this device, all at once: what is not in it is done. */
    mirror(list) {
      const next = new Map(list.map(op => [op.id, op]));
      const same = op => { const b = next.get(op.id); return b && ['phase','say','error','title','done','can_retry'].every(k => op[k] === b[k]); };
      const had = [...rows.values()].filter(op => op.local);
      if (had.length === next.size && had.every(same)) return;
      for (const op of had) rows.delete(op.id);
      for (const [id, op] of next) rows.set(id, op);
      changed();
    },
    get loaded() { return loaded; },
    get: id => rows.get(id),
    find(key) {
      let best;
      for (const op of rows.values()) if (opKey(op) === key && (!best || op.created_at >= best.created_at)) best = op;
      return best;
    },
    list() {
      return [...rows.values()].sort((a, b) => Number(!!b.float) - Number(!!a.float) || Number(opLive(b)) - Number(opLive(a)) || b.updated_at - a.updated_at);
    },
    // Moving now. What waits for a connection is not: a bar that never ends says nothing.
    running: () => [...rows.values()].filter(op => opLive(op) && !op.idle).length,
    waiting: () => [...rows.values()].filter(op => op.idle && !op.float).length,
    failures: () => [...rows.values()].filter(op => op.phase === 'failed' && op.finished_at > seenAt).sort((a, b) => b.finished_at - a.finished_at),
    unseen() { return this.failures().length; },
    seen() {
      seenAt = now();
      try { storage?.setItem(SEEN, String(seenAt)); } catch (e) { console.warn('[ops] looked at, but not remembered on this device', e); }
      changed();
    },
    wait(id) {
      const op = rows.get(id);
      if (op && !opLive(op)) return Promise.resolve(op);
      return new Promise(done => waiters.set(id, [...(waiters.get(id) || []), done]));
    },
    subscribe(l) { listeners.add(l); return () => listeners.delete(l); },
  };
}

/** Draws the store. `act(id, 'retry' | 'cancel')` asks the server. */
export function installOps(ops, {act, section, bell, icon = () => '', diagnostic = () => {}, max = 3, doneMs = 600000}) {
  const make = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text) e.textContent = text; return e; };
  const SHAPE = {applied:['check', 'ic-ok'], failed:['octagon-x', 'ic-err'], cancelled:['x', 'ic-dim'], waiting:['circle-alert', 'ic-warn']};
  function button(op, verb, label) {
    const b = make('button', 'btn btn-sm op-act', label);
    b.type = 'button';
    b.dataset.action = 'op-' + verb;
    b.dataset.interactionKind = 'command.op.' + verb;
    b.setAttribute('aria-label', label + ': ' + op.title);
    b.addEventListener('click', event => { event.stopPropagation(); act(op.id, verb); });
    return b;
  }
  function body(op, titled) {
    const v = opView(op);
    const row = make('div', 'op-row');
    row.dataset.opId = op.id;
    row.dataset.phase = op.phase;
    const main = make('div', 'op-main');
    if (titled) {
      const title = make(op.open ? 'a' : 'div', 'op-title', op.title);
      if (op.open) title.href = op.open;
      main.append(title);
    }
    const text = make('div', 'op-text');
    const shape = op.phase === 'waiting' && !op.error && op.local ? ['clock', 'ic-dim'] : SHAPE[op.phase];
    if (shape) { const i = make('span', 'op-icon'); i.innerHTML = icon(shape[0], shape[1]); text.append(i); }
    text.append(document.createTextNode(v.text));
    main.append(text);
    if (v.live && !op.idle) {
      const bar = make('progress');
      bar.setAttribute('aria-label', op.title);
      if (v.percent !== null) { bar.max = 100; bar.value = v.percent; }
      main.append(bar);
    }
    row.append(main);
    if (op.can_cancel) row.append(button(op, 'cancel', 'Cancel'));
    if (op.can_retry) row.append(button(op, 'retry', op.local && op.phase !== 'failed' ? 'Try now' : 'Retry'));
    if (op.can_clear) row.append(button(op, 'clear', 'Discard'));
    return row;
  }
  // Replacing a row on every progress tick would take the focus from its button
  // and drop a click in flight, so a row whose buttons are the same is updated.
  function put(host, op, titled) {
    const had = host.firstElementChild;
    const next = body(op, titled);
    const same = had && had.dataset.opId === op.id && [...had.querySelectorAll('.op-act')].map(b => b.dataset.action).join() === [...next.querySelectorAll('.op-act')].map(b => b.dataset.action).join();
    if (same) { had.dataset.phase = op.phase; had.querySelector('.op-main').replaceWith(next.querySelector('.op-main')); }
    else host.replaceChildren(next);
  }
  function inline(root = document) {
    // Only what names an operation, "<kind>:<key>". A button that used data-op for a word of its own (off, reset) was
    // emptied and hidden: nobody could change a person's access in Settings (2026-12-26).
    for (const el of root.querySelectorAll('[data-op*=":"]')) {
      const op = ops.find(el.dataset.op);
      // In place, only what a person still needs: going, or failed.
      if (op && (opLive(op) || op.phase === 'failed')) { el.hidden = false; put(el, op, false); }
      else { el.hidden = true; el.replaceChildren(); }
    }
  }
  // Three rows, then a button: on a phone a long list put Recent actions off the screen.
  let all = false;
  const more = make('button', 'btn btn-text op-more');
  more.type = 'button';
  more.dataset.action = 'op-show-all';
  more.addEventListener('click', event => { event.stopPropagation(); all = !all; render(); });
  function panel() {
    if (!section) return;
    const rows = ops.list().filter(op => opLive(op) || op.phase === 'failed' || Date.now() - op.finished_at < doneMs);
    const show = all ? rows : rows.slice(0, max);
    section.hidden = !show.length;
    more.hidden = rows.length <= max;
    more.textContent = all ? 'Show fewer' : 'Show all ' + rows.length;
    if (!more.isConnected) section.append(more);
    const list = section.querySelector('.op-list');
    const have = new Map([...list.children].map(e => [e.dataset.opHost, e]));
    list.replaceChildren(...show.map(op => {
      const host = have.get(op.id) || make('div', 'op-host');
      host.dataset.opHost = op.id;
      put(host, op, true);
      return host;
    }));
  }
  // No bell on screen: the newest failure nobody has seen floats instead, until
  // it is hidden. What is running only moves the bar at the top of the screen: a
  // card would cover the controls under it for as long as a download takes.
  const float = make('div');
  float.id = 'ops-float';
  float.setAttribute('role', 'status');
  float.hidden = true;
  const floatRow = make('div', 'op-host');
  const close = make('button', 'btn btn-sm op-close', '×');
  close.type = 'button';
  close.setAttribute('aria-label', 'Hide');
  let hidden = null;   // the lost connection, hidden until the next one
  close.addEventListener('click', () => { hidden = floatRow.firstElementChild?.dataset.opId; ops.seen(); });
  float.append(floatRow, close);
  document.body.append(float);
  function floating() {
    const away = !!bell && !bell.getClientRects().length;
    const op = away ? ops.failures()[0] || ops.list().find(o => o.float && o.id !== hidden) : null;
    document.body.toggleAttribute('data-ops-running', away && ops.running() > 0);
    float.hidden = !op;
    if (op) put(floatRow, op, true); else floatRow.replaceChildren();
  }
  // Fires when the bell is shown or hidden with its header.
  if (bell) new ResizeObserver(floating).observe(bell);
  function render() {
    // Moving nodes drops the focus in some engines: give it back.
    const focused = document.activeElement?.closest?.('.op-act');
    panel(); inline(); floating();
    if (focused?.isConnected && document.activeElement !== focused) focused.focus({preventScroll:true});
    if (bell) {
      const n = ops.running(), bad = ops.unseen(), kept = ops.waiting();
      bell.dataset.ops = bad ? 'failed' : n ? 'running' : '';
      bell.title = 'Notifications' + (n ? ', ' + n + ' running in the background' : '') + (kept ? ', ' + kept + ' waiting for a connection' : '') + (bad ? ', ' + bad + ' failed' : '');
    }
  }
  ops.subscribe(render);
  // A view drawn later gets its operation at once; a waiting one counts down.
  new MutationObserver(records => {
    for (const r of records) for (const node of r.addedNodes) {
      if (node.nodeType === 1 && (node.matches('[data-op]') || node.querySelector('[data-op]'))) { inline(node.parentElement || document); return; }
    }
  }).observe(document.body, {childList:true, subtree:true});
  setInterval(() => { if (!document.hidden && ops.list().some(op => op.phase === 'waiting')) render(); }, 1000);
  render();
  if (!section) diagnostic({verdict:'ops_panel_missing', measured:false, n_considered:0, why_unmeasured:'Notifications panel is missing'});
  return {render};
}
