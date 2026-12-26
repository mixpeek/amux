// What a person changed and amux does not have yet, laid over what amux last said.
// A note written on a plane is in the list, opens, and can be edited again before
// any of it is sent. The outbox is the only record of the change: nothing here is
// stored, so what is shown and what will be sent cannot disagree.
const LOCAL = 'local-';
const hash = s => { let h = 5381; for (const c of s) h = (h * 33 ^ c.charCodeAt(0)) >>> 0; return h; };
const secs = q => Math.floor((q.timestamp || Date.now()) / 1000);
const flag = v => v === true ? 1 : v === false ? 0 : v;

/** Lists a person adds to. `number`: its ids are numbers, so a made-up one is too. */
export const LISTS = {
  '/api/journal': {row:(b, at) => ({text:'', starred:0, tags:'', place_name:'', prompt1:'', prompt2:'', prompt3:'', media:[], deleted:null, ...b, created:at, updated:at}), first:true},
  '/api/cal-events': {row:(b, at) => ({location:null, description:null, rrule:null, deleted:null, ...b, all_day:flag(b.all_day) || 0, created:at, updated:at})},
  '/api/saved-messages': {number:true, first:true, row:(b, at) => ({label:'', session:'', ...b, created:at}), filter:(row, p) => !p.get('session') || row.session === p.get('session')},
  '/api/dictation/dict': {number:true, row:(b, at) => ({...b, created:at})},
};
export const interactionOf = q => { const h = q.options?.headers || {}; const k = Object.keys(h).find(k => k.toLowerCase() === 'x-amux-interaction-id'); return k ? h[k] : q.id; };
export function parts(q, origin = 'http://x') {
  const url = new URL(q.url, origin);
  let body = null;
  try { body = JSON.parse(q.options?.body || 'null'); } catch (_) { body = null; /* not JSON (a file, a form): nothing to show over a read */ }
  return {path:url.pathname, method:(q.options?.method || 'GET').toUpperCase(), body};
}
/** The id a new item has until amux gives it one: the same wherever it is worked out. */
export function localId(path, interaction) {
  const list = LISTS[path];
  return !list ? null : list.number ? -(hash(interaction) + 1) : LOCAL + String(interaction).replace(/^int_/, '');
}
/** The made-up id a path is about, or null. Only directly under a list above: a worker
 *  named local-dev, or a note called worker-1, is not waiting for a name. */
export function madeId(path) {
  const list = Object.keys(LISTS).find(l => path.startsWith(l + '/'));
  const id = list && path.slice(list.length + 1).split('/')[0];
  return id && (LISTS[list].number ? /^-\d+$/ : /^local-[\w-]+$/).test(id) ? id : null;
}
/** That path with the id amux gave in place of the made-up one. */
export function withGivenId(path, ids) {
  const made = madeId(path);
  if (made === null || ids[made] === undefined) return path;
  const list = Object.keys(LISTS).find(l => path.startsWith(l + '/'));
  return list + '/' + encodeURIComponent(ids[made]) + path.slice(list.length + 1 + made.length);
}
/** What a create answers with while it waits. */
export function queuedReply(q) {
  const {path, method, body} = parts(q);
  const id = method === 'POST' ? localId(path, interactionOf(q)) : null;
  return id === null ? null : {...LISTS[path].row(body || {}, secs(q)), id};
}

/** Replay order for things that name each other: a rename waits for the note it renames. */
export function names(q) {
  const {path, body} = parts(q);
  if (path === '/api/file' || path.startsWith('/api/fs/')) return [body?.path, body?.dest, body?.new_name && sibling(body.path, body.new_name)].filter(Boolean).map(p => 'file:' + p);
  return [madeId(path) ?? path];
}
const sibling = (p, name) => p.slice(0, p.lastIndexOf('/') + 1) + name;

/** The outbox, with everything about `from` now about `to` (an id, or a file's path). */
export function renameIn(queue, from, to) {
  const deep = v => typeof v === 'string' ? (v === String(from) ? to : v) : typeof v === 'number' ? (v === from ? to : v)
    : Array.isArray(v) ? v.map(deep) : v && typeof v === 'object' ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, deep(x)])) : v;
  let n = 0;
  for (const q of queue) {
    const url = q.url.replace(/^([^?]*)/, p => p.split('/').map(s => s === encodeURIComponent(from) || s === String(from) ? encodeURIComponent(to) : s).join('/'));
    let body = q.options?.body;
    try { if (typeof body === 'string') { const b = JSON.parse(body), next = JSON.stringify(deep(b)); if (next !== JSON.stringify(b)) body = next; } } catch (_) { body = q.options.body; /* not JSON, so it names no id */ }
    if (url !== q.url || body !== q.options?.body) { q.url = url; q.options = {...q.options, body}; n++; }
  }
  return n;
}

// ── Files ────────────────────────────────────────────────────────────────────
/** The waiting file changes, in order: path -> {content, at} | {from} | {dir} | {gone}. */
export function fileChanges(queue) {
  const now = new Map();
  const move = (from, to) => {
    for (const [p, v] of [...now]) if (p.startsWith(from + '/')) { now.delete(p); now.set(to + p.slice(from.length), v); }
    const had = now.get(from);
    now.set(to, had && !had.gone ? had : {from}); now.set(from, {gone:true});
  };
  for (const q of queue) {
    const {path, method, body} = parts(q);
    if (!body?.path) continue;
    if (path === '/api/file' && method === 'PUT' && typeof body.content === 'string') now.set(body.path, {content:body.content, at:secs(q)});
    else if (path === '/api/fs/mkdir') now.set(body.path, {dir:true, at:secs(q)});
    else if (path === '/api/fs/delete') now.set(body.path, {gone:true});
    else if (path === '/api/fs/rename' && body.new_name) move(body.path, sibling(body.path, body.new_name));
    else if (path === '/api/fs/move' && body.dest) move(body.path, body.dest);
  }
  return now;
}
function overFolder(url, data, queue) {
  const asked = (url.searchParams.get('path') || '').replace(/\/$/, ''), real = (data?.path || asked).replace(/\/$/, '');
  const changes = [...fileChanges(queue)].map(([p, v]) => [p.startsWith(real + '/') ? p.slice(real.length + 1) : p.startsWith(asked + '/') ? p.slice(asked.length + 1) : null, v, p])
    .filter(([name]) => name && !name.includes('/'));
  if (!changes.length) return data;
  const base = data?.entries ? data : {path:real, parent:real.slice(0, real.lastIndexOf('/')) || '/', entries:[]};
  const by = new Map(base.entries.map(e => [e.name, e]));
  for (const [name, v] of changes) {
    if (v.gone) by.delete(name);
    else if (v.dir) by.has(name) || by.set(name, {name, type:'dir', size:0, modified:v.at, opened:null, waiting:true});
    else if (v.from) { const was = base.entries.find(e => e.name === v.from.split('/').pop()); by.set(name, {type:'file', size:0, modified:Date.now() / 1000, ...was, name, waiting:true}); }
    else by.set(name, {opened:null, ...by.get(name), name, type:'file', size:new TextEncoder().encode(v.content).length, modified:v.at, waiting:true});
  }
  return {...base, entries:[...by.values()]};
}
function overFile(url, data, queue) {
  const path = url.searchParams.get('path'), v = path && fileChanges(queue).get(path);
  if (!v || v.content === undefined) return data;
  const ext = (path.split('.').pop() || '').toLowerCase();
  return {is_csv:ext === 'csv', is_html:/^html?$/.test(ext), is_markdown:/^(md|markdown)$/.test(ext), truncated:false, etag:'', path, ...data, content:v.content, total_chars:v.content.length, error:undefined, waiting:true};
}

function overList(url, data, queue) {
  const list = LISTS[url.pathname];
  let rows = Array.isArray(data) ? [...data] : null;
  for (const q of queue) {
    const {path, method, body} = parts(q);
    if (path === url.pathname && method === 'POST') {
      const row = {...queuedReply(q), waiting:true};
      const known = [...url.searchParams.keys()].length;
      if (known && !(list.filter && list.filter(row, url.searchParams))) continue;
      rows ||= [];
      if (!rows.some(r => String(r.id) === String(row.id))) list.first ? rows.unshift(row) : rows.push(row);
    } else if (path.startsWith(url.pathname + '/') && rows) {
      const id = decodeURIComponent(path.slice(url.pathname.length + 1));
      const at = rows.findIndex(r => String(r.id) === id);
      if (at < 0) continue;
      if (method === 'DELETE') rows.splice(at, 1);
      else if (method === 'PATCH' && body) rows[at] = {...rows[at], ...body, ...('all_day' in body ? {all_day:flag(body.all_day)} : {}), id:rows[at].id, waiting:true};
    }
  }
  return rows || data;
}

const FOLDER = new Set(['/api/ls', '/api/fs/list']);
export const overlaid = path => path === '/api/file' || FOLDER.has(path) || !!LISTS[path];
/** `data` is what amux said, or null when there is no answer. Null back: nothing to show. */
export function overlay(href, data, queue) {
  const url = new URL(href, 'http://x');
  if (!queue.length || !overlaid(url.pathname)) return data;
  return url.pathname === '/api/file' ? overFile(url, data, queue) : FOLDER.has(url.pathname) ? overFolder(url, data, queue) : overList(url, data, queue);
}

/** Two saves of one file before it is sent are one save. Says whether it joined. */
export function joinSave(queue, entry, busy = () => false) {
  const e = parts(entry);
  if (e.path !== '/api/file' || e.method !== 'PUT' || !e.body?.path) return false;
  for (let i = queue.length - 1; i >= 0; i--) {
    const q = queue[i];
    if (!names(q).includes('file:' + e.body.path)) continue;
    const p = parts(q);
    if (p.path !== '/api/file' || p.method !== 'PUT' || q.state === 'blocked' || q.attempted_at || busy(q.id)) return false;
    // The first one knows which version was edited, and whether the file is new.
    q.options = {...q.options, body:JSON.stringify({...p.body, content:e.body.content})};
    q.timestamp = entry.timestamp;
    return true;
  }
  return false;
}

/** Another name for a file that is taken: note-2.md. For a file changed meanwhile, both are kept. */
export function freeName(path, n, when) {
  const m = /^(.*?)(\.[^./]+)?$/.exec(path.slice(path.lastIndexOf('/') + 1));
  return sibling(path, m[1] + (when ? ' (offline copy ' + when + (n > 2 ? ' ' + (n - 1) : '') + ')' : '-' + n) + (m[2] || ''));
}
