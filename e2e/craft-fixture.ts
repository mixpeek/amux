// One fixture for every spec about outside apps (tools-file-editor, craft-tab).
// They share the project's AMUX_HOME and run in parallel, so each writing its
// own tools/state.json raced: one spec's write removed the other's app. Every
// spec now writes this same union, so the order does not matter.
import fs from 'fs';
import path from 'path';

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
// takes a file dropped on its canvas, saves as a download, and asks before
// leaving with changes. amux's page script (static/craft-bridge.js) does the rest.
export function plainApp(app: string): string {
  return `<!doctype html><html><head><meta charset="utf-8"></head><body><div id="${app}_loading">Loading</div><canvas id="c" width="300" height="80"></canvas>
<textarea id="doc"></textarea><button id="save">Save</button><button id="export">Export</button><div id="status">app home</div>
<script>
const say = t => { document.getElementById('status').textContent = t; };
let name = 'untitled', changed = false, opens = 0;
const c = document.getElementById('c');
c.addEventListener('dragover', e => e.preventDefault());
c.addEventListener('drop', async e => { const f = e.dataTransfer.files[0]; name = f.name; doc.value = await f.text(); changed = false; say('opened ' + name + ' x' + (++opens)); });
addEventListener('beforeunload', e => { if (changed) e.preventDefault(); });
doc.addEventListener('input', () => { changed = true; });
const down = (n, t) => { const u = URL.createObjectURL(new Blob([t])), a = document.createElement('a'); a.href = u; a.download = n; document.body.append(a); a.click(); a.remove(); URL.revokeObjectURL(u); };
save.onclick = () => { down(name, doc.value); changed = false; };
document.getElementById('export').onclick = () => down(name.replace(/\\.[^.]+$/, '.png'), 'a picture');
setTimeout(() => document.getElementById('${app}_loading').remove(), 200);
</script></body></html>`;
}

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
  } }));
  return { craft: (id: string) => path.join(home, 'craft', id) };
}
