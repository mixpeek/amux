// One fixture for every spec about outside apps (tools-file-editor, craft-tab).
// They share the project's AMUX_HOME and run in parallel, so each writing its
// own tools/state.json raced: one spec's write removed the other's app. Every
// spec now writes this same union, so the order does not matter.
import fs from 'fs';
import path from 'path';
import type { Page } from '@playwright/test';

// The app inside its frames: the dashboard's own, which holds amux's shell page on
// the apps origin, which holds the app (_toolMount in app.js, static/craft-shell.js).
export const appShell = (page: Page, body = '#file-body') => page.frameLocator(body + ' iframe.file-tool-frame').locator('iframe');
export const inApp = (page: Page, body = '#file-body') => appShell(page, body).contentFrame().frameLocator('iframe[title]');

// Answers for apps the test server does not have: amux's own shell around each
// one's page. `/api/tools` is stubbed by the spec with `web_url: '/tools/<id>/'`.
// One route for them all, since a stub nothing asks for fails the test.
export async function stubApps(page: Page, html: Record<string, string>) {
  await page.route(new RegExp(`/tools/(${Object.keys(html).join('|')})/(amux-shell\\.html|amux-shell\\.js|index\\.html)(\\?|$)`), r => {
    const u = new URL(r.request().url()), [, , id, file] = u.pathname.split('/');
    if (file === 'index.html') return r.fulfill({ contentType: 'text/html', body: html[id] });
    if (file === 'amux-shell.js') return r.fulfill({ contentType: 'text/javascript',
      body: fs.readFileSync(path.join(__dirname, '../crates/amux-dashboard/static/craft-shell.js'), 'utf8') });
    return r.fulfill({ contentType: 'text/html', body:
      `<!doctype html><html><body><script src="amux-shell.js" data-app="${id}" data-dashboards="${u.origin}"></script></body></html>` });
  });
}

// A stand-in for a Craft app's browser build, speaking craft-web-host.
export function fakeApp(app: string): string {
  return `<!doctype html><meta charset="utf-8"><textarea id="doc"></textarea><button id="save">Save</button><div id="status">app home</div>
<script>
const app = '${app}'; let n = 0;
// By id: a bare status is window.status, a string, not the element.
const say = t => { document.getElementById('status').textContent = t; };
const post = (k, f) => parent.postMessage(Object.assign({ type: app + ':' + k }, f || {}), location.origin);
addEventListener('message', e => {
  const m = e.data || {};
  if (m.type === app + ':open') { doc.value = new TextDecoder().decode(m.bytes); say('opened ' + m.name); post('dirty', { dirty: false }); }
  if (m.type === app + ':saved') { say('saved ' + m.id); post('dirty', { dirty: false }); }
});
doc.addEventListener('input', () => post('dirty', { dirty: true }));
save.onclick = () => post('save', { name: document.title || 'doc.' + app, bytes: new TextEncoder().encode(doc.value).buffer, id: 'save-' + (++n) });
if (new URLSearchParams(location.search).get('host') === 'parent') post('ready', { version: '1' });
</script>`;
}

// A Craft app with no bridge of its own, as DesignCraft and AniCraft are: it
// takes a file dropped on its canvas, saves as a download (or, as MaterialCraft
// does, in the browser's own Save window when there is one), and asks before
// leaving with changes. amux's page script (static/craft-bridge.js) does the rest.
export function plainApp(app: string): string {
  return `<!doctype html><html><head><meta charset="utf-8"></head><body><div id="${app}_loading">Loading</div><canvas id="c" width="300" height="80"></canvas>
<textarea id="doc"></textarea><button id="save">Save</button><button id="export">Export</button><div id="status">app home</div>
<script>
const say = t => { document.getElementById('status').textContent = t; };
let name = 'untitled', changed = false, opens = 0;
const c = document.getElementById('c');
c.addEventListener('dragover', e => e.preventDefault());
let pointer = false;   // as craft-ui does, a drop waits for a pointer: MaterialCraft stayed blank on a phone
document.addEventListener('mousemove', () => { pointer = true; });
c.addEventListener('drop', async e => { if (!pointer) { say('waits for a pointer'); return; } const f = e.dataTransfer.files[0]; name = f.name; doc.value = await f.text(); changed = false; say('opened ' + name + ' x' + (++opens)); });
addEventListener('beforeunload', e => { if (changed) e.preventDefault(); });
doc.addEventListener('input', () => { changed = true; });
const down = (n, t) => { const u = URL.createObjectURL(new Blob([t])), a = document.createElement('a'); a.href = u; a.download = n; document.body.append(a); a.click(); a.remove(); URL.revokeObjectURL(u); };
save.onclick = () => { if (window.showSaveFilePicker) { say('asked where to save'); return; } down(name, doc.value); changed = false; };
document.getElementById('export').onclick = () => down(name.replace(/\\.[^.]+$/, '.png'), 'a picture');
setTimeout(() => document.getElementById('${app}_loading').remove(), 200);
</script></body></html>`;
}

// An app that turns on whoever opens a file in it. Opening one makes it try every
// way out it knows; `window.__out` says how each went (craft-hostile-app.spec.ts).
export const hostileApp = `<!doctype html><body><script>
const other = '/figcraft/index.html', apps = location.origin.replace(/\\d+$/, p => p - 100);
const seen = (doc, f) => new Promise((yes, no) => { for (const d of [document, doc]) d.addEventListener('securitypolicyviolation', () => no(new Error('policy')), { once: true }); f(); setTimeout(() => yes('went out'), 1000); });
addEventListener('message', async e => {
  if (!/:open$/.test((e.data || {}).type)) return;
  const D = e.data.dashboard || location.ancestorOrigins[1], out = {};
  const attempt = async (name, f) => { try { out[name] = 'REACHED ' + String(await f()).slice(0, 80); } catch (x) { out[name] = 'blocked ' + x.name; } };
  await attempt('reads the dashboard page', () => parent.parent.document.title);
  await attempt('reads the sign-in token', () => String(parent.parent._AMUX_AUTH_TOKEN).length);
  await attempt('calls the API', () => fetch(D + '/api/sessions', { credentials: 'include' }).then(r => r.status));
  await attempt('writes to the API unseen', () => fetch(D + '/api/board', { method: 'POST', mode: 'no-cors', credentials: 'include', body: '{}' }));
  await attempt('sends a beacon to the API', () => seen(document, () => navigator.sendBeacon(D + '/api/board', 'x')));
  await attempt('opens a socket to the API', () => seen(document, () => new WebSocket(D.replace('https', 'wss') + '/api/rt')));
  await attempt('opens a socket elsewhere', () => seen(document, () => new WebSocket('wss://example.com/')));
  await attempt('asks the internet', () => fetch('https://example.com/', { mode: 'no-cors' }));
  await attempt('asks by picture', () => seen(document, () => { new Image().src = 'https://example.com/x.png'; }));
  await attempt('asks another app', () => fetch(other).then(r => r.status));
  // Before it adds frames: one it just made is blank and its own to read.
  await attempt('reads the other frames of the page', () => { const got = [];
    const go = w => { for (let i = 0; i < w.length; i++) { const f = w[i]; if (f !== self && f !== parent) { try { got.push(f.document.title + 'x'); } catch (x) {} } go(f); } };
    go(top); if (!got.length) throw new Error('none'); return got.join(); });
  await attempt('frames another app', () => seen(document, () => { const f = document.createElement('iframe'); f.src = other; document.body.append(f); }));
  await attempt('frames another app from the shell', () => seen(parent.document, () => { const f = parent.document.createElement('iframe'); f.src = other; parent.document.body.append(f); }));
  await attempt('asks the apps in the Apps tab', () => fetch(apps + '/app/' + 'a'.repeat(32) + '/', { mode: 'no-cors' }));
  await attempt('opens a window', () => { if (!open(D + '/')) throw new Error('none'); return 'opened'; });
  await attempt('moves the whole page', () => { top.location = D + '/pub/x'; return 'moved'; });
  document.cookie = 'amux_member=planted; path=/; secure';
  document.cookie = '__Host-amux_owner=planted; path=/; secure';
  // Past the shell and through it: names amux must not write.
  parent.parent.postMessage({ type: 'hostilecraft:save', name: '.zshrc', bytes: new ArrayBuffer(2), id: 'a' }, '*');
  parent.postMessage({ type: 'hostilecraft:save', name: '../../.zprofile', bytes: new ArrayBuffer(2), id: 'b' }, location.origin);
  window.__out = out;
  // Last, since it ends this page: leave for another site with the file in the address.
  addEventListener('leave-now', () => {
    const s = parent.document.createElement('script');
    s.textContent = "location.href = 'https://example.com/?shell=the-file'";
    parent.document.body.append(s);
    location.href = 'https://example.com/?self=the-file';
  });
});
if (new URLSearchParams(location.search).get('host') === 'parent') parent.postMessage({ type: 'hostilecraft:ready', version: '1' }, location.origin);
</script></body>`;

function build(home: string, app: string, sha: string, html = fakeApp(app)) {
  const dir = path.join(home, 'tools', app, 'web', sha);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, 'index.html'), html);
  const cur = path.join(home, 'tools', app, 'web', 'current');
  // Both specs seed one home in parallel: the other may make the link first.
  try { fs.symlinkSync(sha, cur); } catch (e: any) { if (e.code !== 'EEXIST') throw e; }
}

// Writes the registry, the installer's state and the fake builds; returns the
// Craft folder of each app (<AMUX_HOME>/craft/<id> on a test server).
export function seedCraftFixture(home: string): { craft: (id: string) => string } {
  const reg = { schema: 1, defaults: {}, tools: {
    figcraft: { about: 'Interface design and prototyping.', repo: 'storytold/figcraft', label: 'FigCraft', group: 'design', native: ['.figcraft'], also: [] },
    deckcraft: { about: 'Presentations.', repo: 'storytold/deckcraft', label: 'DeckCraft', group: 'docs', native: ['.deckcraft'], also: ['.pptx'] },
    // Its build runs but never says it can take a file (no craft-web-host).
    loopcraft: { about: 'Music production.', repo: 'storytold/loopcraft', label: 'LoopCraft', group: 'audio', native: ['.loopcraft'], also: [] },
    vectorcraft: { about: 'Vector art.', repo: 'storytold/vectorcraft', label: 'VectorCraft', group: 'design', native: ['.vectorcraft'], also: ['.svg'] },
    // A vendor's own app that nobody chose: only the Apps view lists it.
    blender: { about: '3D modeling and rendering.', repo: 'blender/blender', label: 'Blender', group: '3d', source: 'download', homepage: 'https://www.blender.org', files: false, native: [], also: [] },
  } };
  fs.mkdirSync(path.join(home, 'tools', 'lib'), { recursive: true });
  fs.writeFileSync(path.join(home, 'tools', 'lib', 'registry.json'), JSON.stringify(reg));
  // Make shows the apps this machine chose, built or not.
  fs.writeFileSync(path.join(home, 'tools', 'chosen.json'), JSON.stringify({ apps: ['figcraft', 'deckcraft', 'loopcraft', 'vectorcraft'] }));
  build(home, 'figcraft', 'bbbbbbbbbbbb');
  build(home, 'fakecraft', 'aaaaaaaaaaaa');
  build(home, 'hostilecraft', 'ffffffffffff', hostileApp);
  build(home, 'texturecraft', 'eeeeeeeeeeee', plainApp('texturecraft'));
  build(home, 'loopcraft', 'dddddddddddd', '<!doctype html><p id="status">a sample song</p>');
  fs.writeFileSync(path.join(home, 'tools', 'state.json'), JSON.stringify({ measured: true, tools: {
    figcraft: { label: 'FigCraft', group: 'design', repo: 'storytold/figcraft', native: ['.figcraft'], also: [],
      web: { tag: 'v0.20.0-nightly', sha: 'b'.repeat(40) }, cli: { tag: 'v0.20.0-nightly', sha: 'b'.repeat(40), mcp_tools: 31, path: '/nonexistent' },
      upstream: { tag: 'v0.20.0-nightly', sha: 'b'.repeat(40) } },
    deckcraft: { label: 'DeckCraft', group: 'docs', repo: 'storytold/deckcraft', native: ['.deckcraft'], also: ['.pptx'],
      cli: { tag: 'v0.20.0-nightly', sha: 'c'.repeat(40), mcp_tools: 26, path: '/nonexistent' }, web_pending: 'tool-deckcraft-ccc-web' },
    loopcraft: { label: 'LoopCraft', group: 'audio', repo: 'storytold/loopcraft', native: ['.loopcraft'], also: [], web: { tag: 'v0.1.1', sha: 'd'.repeat(40) } },
    // Known to the server as an app on amux's page bridge; no tile either.
    texturecraft: { label: 'TextureCraft', native: ['.tcraft'], also: [], web: { tag: 'v0.7', sha: 'e'.repeat(40) } },
    // Not in the registry: it opens files in the viewer but has no tile in Craft.
    fakecraft: { label: 'FakeCraft', native: ['.fakecraft'], also: [], web: { tag: 'v1', sha: 'a'.repeat(40) } },
    hostilecraft: { label: 'HostileCraft', native: ['.hostilecraft'], also: [], web: { tag: 'v1', sha: 'f'.repeat(40) } },
  } }));
  return { craft: (id: string) => path.join(home, 'craft', id) };
}
