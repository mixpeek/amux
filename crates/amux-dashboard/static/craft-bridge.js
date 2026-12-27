// The file bridge for a Craft app whose browser build has none of its own
// (docs/design/external-tools.md, "The page bridge"). The server puts this script
// first in the app's page (api/tools.rs) when the registry says
// `"bridge": "amux-page"`. It speaks craft-web-host for the app, using only what
// a person at the page could do: a file is dropped on the canvas, and what the
// app hands over as a download goes to amux instead.
//
//   <app>:open  -> the file is dropped on the app's canvas
//   a download  -> <app>:save
//   beforeunload (or the page API's own word) -> <app>:dirty
//
// An app that starts listening for messages itself has grown its own bridge; this
// one then stands aside, so the file is never opened twice.
(() => {
  const me = document.currentScript, app = me.dataset.app, native = (me.dataset.native || '').split(' ').filter(Boolean);
  if (window.parent === window || new URLSearchParams(location.search).get('host') !== 'parent') return;
  const post = (kind, fields, transfer) => parent.postMessage(Object.assign({ type: app + ':' + kind, by: 'amux-page' }, fields), location.origin, transfer || []);
  const ext = name => { const m = /(\.[^./]+)$/.exec(String(name || '').toLowerCase()); return m ? m[1] : ''; };
  const add = EventTarget.prototype.addEventListener;
  let own = false, dropOn = null, opened = '', ready = false, used = false, drew = false, dirty = false, seq = 0, alias = '';
  const leaving = [];

  // With the browser's own Save window an app would write a second copy somewhere
  // else, and amux would never hear of it. Without one, apps download (MaterialCraft).
  window.showSaveFilePicker = undefined;

  // MaterialCraft's Home window opens over the file and no key closes it. Its own
  // setting keeps it shut, so the app reads that setting as off here (registry
  // `start_dialog`: the setting's place, its text on and off, and a first copy).
  const start = me.dataset.startDialog && JSON.parse(me.dataset.startDialog);
  if (start) {
    const read = Storage.prototype.getItem;
    Storage.prototype.getItem = function (key) {
      const v = read.call(this, key);
      return key !== start.key ? v : v === null ? start.first : v.replace(start.on, start.off);
    };
  }

  EventTarget.prototype.addEventListener = function (type, fn, opts) {
    if (type === 'message' && this === window) own = true;
    if (type === 'beforeunload' && this === window && fn) leaving.push(fn);
    if (type === 'drop' && this instanceof HTMLCanvasElement) dropOn = this;
    return add.call(this, type, fn, opts);
  };

  // Ready: the app listens for drops and has drawn. Its loading text goes when it runs.
  const settle = () => {
    if (own) return;
    const loading = document.getElementById(app + '_loading');
    if (loading && /(could not|couldn.t|failed to) start/i.test(loading.textContent)) { post('failed', { error: loading.textContent.trim().slice(0, 200) }); return; }
    if (!dropOn || (loading && loading.isConnected)) { setTimeout(settle, 50); return; }
    // A few drawn frames more: an app takes no file while it is still laying out
    // its first screen (DesignCraft lost two drops made on its second frame).
    let frames = 0;
    const drawn = () => { if (++frames < 8) { requestAnimationFrame(drawn); return; } if (!own) { ready = true; post('ready', { version: '1' }); } };
    requestAnimationFrame(drawn);
  };
  // Said at once, so a slow start is not taken for an app that cannot take files.
  post('starting');
  settle();

  const drop = (name, bytes) => {
    const dt = new DataTransfer(), r = dropOn.getBoundingClientRect();
    dt.items.add(new File([bytes], name));
    const at = { bubbles: true, cancelable: true, clientX: r.left + r.width / 2, clientY: r.top + r.height / 2 };
    // The pointer first. The apps' shared UI library (craft-ui, `waiting_for_pointer`)
    // holds a dropped file until it knows where the pointer is, and on a phone, or
    // with the mouse outside the app, nothing had told it: MaterialCraft read the
    // file and stayed on its blank project.
    dropOn.dispatchEvent(new MouseEvent('mousemove', at));
    for (const type of ['dragenter', 'dragover', 'drop']) dropOn.dispatchEvent(new DragEvent(type, { ...at, dataTransfer: dt }));
  };
  add.call(window, 'message', ev => {
    if (own || !ready || ev.origin !== location.origin || ev.source !== parent) return;
    const m = ev.data || {};
    if (m.type !== app + ':open') return;
    // A second open is the same file changed on disk: start clean, so the app
    // does not keep the old copy in a tab or ask about it.
    if (opened) { leaving.length = 0; add.call(window, 'beforeunload', e => e.stopImmediatePropagation(), true); location.reload(); return; }
    opened = m.name; used = drew = false; alias = '';
    drop(m.name, m.bytes);
  });

  // A download is a save. The blob is kept when its address is made, since the
  // app may drop the address as soon as it has clicked.
  const blobs = new Map(), make = URL.createObjectURL;
  URL.createObjectURL = b => { const u = make.call(URL, b); if (b instanceof Blob) { blobs.set(u, b); setTimeout(() => blobs.delete(u), 60000); } return u; };
  const take = a => {
    const blob = !own && a.download && blobs.get(a.href);
    if (!blob) return false;
    let name = a.download;
    // An app that names its save after the project, not the file (registry
    // `own_save_name`: TextureCraft), means the open file by its first such name.
    if (me.dataset.ownSaveName !== undefined && opened && ext(name) === ext(opened)) {
      alias = alias || name;
      if (name === alias) name = opened;
    }
    const kept = native.includes(ext(name)) || ext(name) === ext(opened);
    blob.arrayBuffer().then(bytes => {
      if (kept) used = drew = false;
      post('save', { name, bytes, export: !kept, saveAs: false, id: 'page-' + (++seq) }, [bytes]);
    }).catch(e => post('failed', { error: 'the file could not be read: ' + e }));
    return true;
  };
  const click = HTMLAnchorElement.prototype.click;
  HTMLAnchorElement.prototype.click = function () { if (!take(this)) click.call(this); };
  add.call(document, 'click', e => { const a = e.target.closest && e.target.closest('a[download]'); if (a && take(a)) e.preventDefault(); }, true);

  // Unsaved work: what the app would ask about on leaving, once a person has
  // used it. TextureCraft asks about a file it has only opened, and PhotoCraft
  // about one it has just saved, since it cannot know a download arrived. An app
  // that never asks has changes once something is typed or dragged in it.
  for (const type of ['keydown', 'pointerdown', 'pointermove', 'paste']) {
    add.call(window, type, e => {
      if (!e.isTrusted) return;
      const save = type === 'keydown' && (e.metaKey || e.ctrlKey) && /^[so]$/i.test(e.key);
      if (type !== 'pointermove' && !save && !/^(Meta|Control|Shift|Alt)$/.test(e.key || '')) used = true;
      if (type === 'keydown' ? !e.metaKey && !e.ctrlKey && e.key.length === 1 : type === 'paste' || (type === 'pointermove' && e.buttons && e.target === dropOn)) drew = true;
    }, true);
  }
  const asks = () => {
    if (!used) return false;
    if (!leaving.length) return drew;
    const e = document.createEvent('BeforeUnloadEvent');
    e.initEvent('beforeunload', false, true);
    for (const fn of leaving) { try { (fn.handleEvent || fn).call(fn.handleEvent ? fn : window, e); } catch (err) { console.warn('[craft-bridge] leave check', err); } }
    return e.defaultPrevented;
  };
  setInterval(() => {
    if (own || !ready || document.hidden) return;
    const now = asks();
    if (now !== dirty) { dirty = now; post('dirty', { dirty }); }
  }, 700);
})();
