// Studio: the Design tab of an app (api/page_studio.rs). The page is a document
// of sections; the server draws it, both for the canvas here and for the page
// people see, and its kit says which sections, fields and themes there are.
// Loaded by apps-manage.js the first time a Design tab opens.
window.AmuxStudio = (() => {
  const enc = encodeURIComponent;
  const DEVICES = [['desktop', 'Computer', ''], ['tablet', 'Tablet', '820px'], ['phone', 'Phone', '390px']];
  const PANELS = [['sections', 'Sections'], ['look', 'Look'], ['page', 'Page']];
  let kit = null;
  const id = () => 's' + Array.from(crypto.getRandomValues(new Uint8Array(6)), b => (b % 36).toString(36)).join('') + (Date.now() % 1296).toString(36);
  const copy = x => JSON.parse(JSON.stringify(x));
  const at = (o, path) => path.split('.').reduce((v, k) => (v == null ? undefined : v[k]), o);
  const put = (o, path, val) => { const k = path.split('.'), last = k.pop(); let v = o; for (const p of k) v = v[p] = v[p] == null ? {} : v[p]; v[last] = val; };
  const kind = t => kit.sections.find(x => x.type === t) || { title: t, fields: [] };

  async function call(method, path, body) {
    const r = await fetch(API + path, { method, _skipOutbox: true, headers: _authHeaders({ 'Content-Type': 'application/json' }), body: body === undefined ? undefined : JSON.stringify(body) });
    let d = null;
    try { d = await r.json(); } catch (e) { console.warn('[studio] reply is not JSON', path, r.status, e.message); }
    if (!r.ok) throw Object.assign(new Error((d && (d.error || d.detail)) || 'HTTP ' + r.status), { status: r.status });
    return d;
  }
  const loadKit = async () => kit || (kit = await call('GET', '/api/page-studio'));

  // ── Pictures: kept inside the page, so it stays one file that works anywhere ──
  async function picture(file) {
    const raw = () => new Promise((ok, no) => { const f = new FileReader(); f.onload = () => ok(f.result); f.onerror = () => no(new Error('the file could not be read')); f.readAsDataURL(file); });
    if (!/^image\//.test(file.type)) throw new Error('choose a picture');
    if (file.type === 'image/svg+xml' || file.size < 200000) return raw();
    const b = await createImageBitmap(file), k = Math.min(1, 1600 / Math.max(b.width, b.height)), c = document.createElement('canvas');
    c.width = Math.round(b.width * k); c.height = Math.round(b.height * k);
    const g = c.getContext('2d');
    if (file.type === 'image/png') { g.drawImage(b, 0, 0, c.width, c.height); const p = c.toDataURL('image/png'); if (p.length < 1500000) return p; }
    g.fillStyle = '#ffffff'; g.fillRect(0, 0, c.width, c.height); g.drawImage(b, 0, 0, c.width, c.height);
    return c.toDataURL('image/jpeg', 0.84);
  }

  const btn = (what, label, o = {}) => '<button type="button" class="btn' + (o.cls ? ' ' + o.cls : '') + '" data-st="' + what + '"' + (o.arg !== undefined ? ' data-arg="' + esc(String(o.arg)) + '"' : '')
    + (o.label ? ' aria-label="' + esc(o.label) + '"' : '') + (o.off ? ' disabled' : '') + (o.on !== undefined ? ' aria-pressed="' + o.on + '"' : '') + '>' + label + '</button>';

  function mount(root, name) {
    const st = { name, doc: null, rev: 0, pub: 0, hand: false, tables: [], page: '', sel: '', panel: 'sections', device: 'desktop', undo: [], redo: [], dirty: false, saving: null, y: 0, gen: 0, last: '', lastAt: 0, gone: false, note: '' };
    let drawT = 0, saveT = 0, pollT = 0, frame = null;
    const base = '/api/pages/' + enc(name);
    const page = () => st.doc.pages.find(p => p.slug === st.page) || st.doc.pages[0];
    const find = sid => { for (const p of st.doc.pages) { const i = p.sections.findIndex(s => s.id === sid); if (i >= 0) return { list: p.sections, i, sec: p.sections[i], page: p }; } return null; };
    const say = t => { st.note = t; const n = root.querySelector('[data-st-note]'); if (n) n.textContent = t; };
    const take = d => { st.doc = d.doc; st.rev = d.rev; st.pub = d.published_rev; st.hand = d.hand_edited; st.tables = d.tables; };

    // ── Changing the document ──
    // `what` groups typing in one field into one undo step.
    function change(what, fn, quiet) {
      const now = Date.now();
      if (what !== st.last || now - st.lastAt > 1200 || !what) { st.undo.push(JSON.stringify(st.doc)); if (st.undo.length > 60) st.undo.shift(); }
      st.last = what; st.lastAt = now; st.redo = [];
      fn(st.doc);
      touched(quiet);
    }
    function touched(quiet) {
      st.dirty = true; st.gen++;
      say('Editing');
      buttons();
      if (!quiet) { clearTimeout(drawT); drawT = setTimeout(canvas, 180); }
      clearTimeout(saveT); saveT = setTimeout(() => save(false).catch(() => {}), 1200);
    }
    function step(from, to) {
      if (!st[from].length) return;
      st[to].push(JSON.stringify(st.doc)); st.doc = JSON.parse(st[from].pop()); st.last = '';
      if (st.sel && !st.sel.startsWith('_') && !find(st.sel)) st.sel = '';
      touched(); panel(); pagesMenu();
    }

    // One save at a time: the next one sends whatever is newest by then.
    async function save(publish, replace) {
      clearTimeout(saveT);
      while (st.saving) await st.saving.catch(() => {});
      if (!st.dirty && !publish) return;
      const gen = st.gen;
      say(publish ? 'Publishing' : 'Saving');
      st.saving = call('PUT', base + '/studio', { doc: st.doc, rev: st.rev, publish: !!publish, replace: !!replace });
      try {
        const d = await st.saving;
        st.rev = d.rev; st.pub = d.published_rev; st.hand = d.hand_edited; st.tables = d.tables;
        if (gen === st.gen) { st.dirty = false; say(st.pub === st.rev ? 'Published' : 'Draft saved'); } else saveT = setTimeout(() => save(false).catch(() => {}), 400);
        buttons();
      } catch (e) {
        say(e.status === 409 && !publish ? 'Not saved: changed elsewhere' : 'Not saved');
        if (e.status === 409 && !publish && !st.gone && await showConfirm('This page was changed by someone else while you were editing. Load their version? Your unsaved changes are dropped.', 'Load theirs')) { await reload(); }
        else if (e.status !== 409 || publish) showToast('Not saved: ' + e.message);
        throw e;
      } finally { st.saving = null; }
    }
    async function reload() {
      take(await call('GET', base + '/studio'));
      st.undo = []; st.redo = []; st.dirty = false; if (st.sel && !st.sel.startsWith('_') && !find(st.sel)) st.sel = '';
      if (!st.doc.pages.some(p => p.slug === st.page)) st.page = st.doc.pages[0].slug;
      panel(); pagesMenu(); buttons(); say(st.pub === st.rev ? 'Published' : 'Draft saved'); return canvas();
    }

    // ── Canvas ──
    async function canvas() {
      const gen = st.gen;
      let d;
      try { d = await call('POST', base + '/studio/render', { doc: st.doc, page: st.page }); }
      catch (e) { say('Not drawn: ' + e.message); return; }
      if (st.gone || gen !== st.gen) return;
      st.doc = d.doc; st.page = d.page;
      if (frame) frame.srcdoc = d.html;
    }
    const post = m => { if (frame && frame.contentWindow) frame.contentWindow.postMessage(Object.assign({ studio: 1 }, m), '*'); };
    function heard(e) {
      if (!frame || e.source !== frame.contentWindow || !e.data || !e.data.studio) return;
      const m = e.data;
      if (m.op === 'ready') { post({ op: 'scroll', y: st.y }); if (st.sel) post({ op: 'pick', sid: st.sel }); }
      else if (m.op === 'scroll') st.y = m.y;
      else if (m.op === 'select') { st.sel = m.sid; st.panel = 'sections'; panel(); }
      else if (m.op === 'undo') step(m.redo ? 'redo' : 'undo', m.redo ? 'undo' : 'redo');
      else if (m.op === 'do') act[m.what] && act[m.what](m.sid);
      else if (m.op === 'text') {
        const o = m.sid === '_header' ? st.doc.header : m.sid === '_footer' ? st.doc.footer : (find(m.sid) || {}).sec && find(m.sid).sec.props;
        if (!o) return;
        change('text:' + m.sid + m.field, () => put(o, m.field, m.value), true);
        const i = root.querySelector('[data-p="' + CSS.escape((m.sid.startsWith('_') ? '' : 'props.') + m.field) + '"]');
        if (i) i.value = m.value;
      }
    }

    // ── Panel ──
    function field(f, path, val, o) {
      const p = path + f.key, v = val == null ? '' : val, attr = ' data-p="' + esc(p) + '" aria-label="' + esc(f.label) + '"';
      const wrap = inner => '<label class="ui-field">' + esc(f.label) + inner + '</label>';
      const sel = list => wrap('<select class="input"' + attr + '>' + list.map(([k, l]) => '<option value="' + esc(k) + '"' + (String(k) === String(v) ? ' selected' : '') + '>' + esc(l) + '</option>').join('') + '</select>');
      const cols = () => ((st.tables.find(t => t.name === (o || {}).table) || {}).columns || []);
      switch (f.type) {
        case 'area': case 'code': return wrap('<textarea class="input' + (f.type === 'code' ? ' ax-sql' : '') + '" rows="' + (f.type === 'code' ? 10 : 3) + '"' + attr + (f.type === 'code' ? ' spellcheck="false"' : '') + '>' + esc(v) + '</textarea>');
        case 'bool': return '<label class="ax-check"><input type="checkbox"' + attr + (v === true ? ' checked' : '') + '> ' + esc(f.label) + '</label>';
        case 'number': return wrap('<input class="input" type="number" min="1"' + attr + ' value="' + esc(String(v)) + '">');
        case 'select': return sel(f.options);
        case 'table': return st.tables.length ? sel([['', 'Choose a table'], ...st.tables.map(t => [t.name, t.name])]) : '<p class="ui-help">This app has no tables yet. A form makes one, or ask the worker.</p>';
        case 'column': return cols().length ? sel([['', 'Nothing'], ...cols().map(c => [c, c])]) : '';
        case 'newtable': return wrap('<input class="input" list="st-tables"' + attr + ' value="' + esc(v) + '" autocapitalize="off" spellcheck="false"><datalist id="st-tables">' + st.tables.map(t => '<option value="' + esc(t.name) + '">').join('') + '</datalist>');
        case 'image': return '<div class="ui-field">' + esc(f.label) + '<div class="ax-line">' + (v ? '<img class="st-thumb" src="' + esc(v) + '" alt="">' : '')
          + '<input class="input ax-grow"' + attr + ' value="' + (String(v).startsWith('data:') ? '' : esc(v)) + '" placeholder="' + (String(v).startsWith('data:') ? 'Uploaded picture' : 'https://') + '" autocapitalize="off">'
          + btn('upload', 'Upload', { arg: p, label: 'Upload: ' + f.label }) + (v ? btn('noimage', 'Remove', { arg: p, label: 'Remove: ' + f.label }) : '') + '</div></div>';
        case 'items': {
          const items = Array.isArray(val) ? val : [];
          return '<div class="ui-field">' + esc(f.label) + items.map((x, i) => {
            const title = x.title || x.label || x.name || x.value || x.alt || x.text || f.item + ' ' + (i + 1), here = p + '.' + i;
            return '<details class="st-item"' + (st.open === here ? ' open' : '') + ' data-open="' + esc(here) + '"><summary>' + esc(String(title).slice(0, 60)) + '</summary><div class="st-fields">' + f.fields.map(g => field(g, here + '.', x[g.key], x)).join('')
              + '<div class="ax-line">' + btn('iup', '&uarr;', { arg: here, label: 'Move up', off: !i }) + btn('idown', '&darr;', { arg: here, label: 'Move down', off: i === items.length - 1 }) + btn('idel', 'Delete', { arg: here, cls: 'danger', label: 'Delete ' + title }) + '</div></div></details>';
          }).join('') + btn('iadd', 'Add ' + esc(f.item.toLowerCase()), { arg: p }) + '</div>';
        }
        default: return wrap('<input class="input"' + attr + ' value="' + esc(v) + '"' + (f.type === 'link' ? ' placeholder="https://, #name or #/page" autocapitalize="off"' : '') + '>');
      }
    }
    const fields = (list, path, o) => '<div class="st-fields">' + list.map(f => field(f, path, (o || {})[f.key], o)).join('') + '</div>';
    function panel() {
      const box = root.querySelector('[data-st-panel]');
      if (!box) return;
      root.querySelectorAll('[data-st="panel"]').forEach(b => { const on = b.dataset.arg === st.panel; b.classList.toggle('active', on); b.setAttribute('aria-selected', on); });
      box.innerHTML = st.panel === 'look' ? look() : st.panel === 'page' ? settings() : st.sel ? inspector() : outline();
      box.scrollTop = 0;
    }
    function outline() {
      const row = (sid, title, sub, own) => '<div class="st-row' + (own ? '' : ' is-fixed') + '"><button type="button" class="st-pick" data-st="pick" data-arg="' + sid + '"><b>' + esc(title) + '</b><span class="ui-help">' + esc(sub) + '</span></button>'
        + (own ? btn('up', '&uarr;', { arg: sid, label: 'Move ' + title + ' up' }) + btn('down', '&darr;', { arg: sid, label: 'Move ' + title + ' down' }) : '') + '</div>';
      return '<div class="st-rows">' + row('_header', 'Header', st.doc.header && st.doc.header.show ? 'Shown' : 'Not shown')
        + page().sections.map(s => row(s.id, kind(s.type).title, String(s.props.title || s.props.text || '').slice(0, 60), true)).join('')
        + row('_footer', 'Footer', st.doc.footer && st.doc.footer.show ? 'Shown' : 'Not shown') + '</div>' + btn('add', 'Add a section', { cls: 'primary', arg: '' });
    }
    function inspector() {
      const own = !st.sel.startsWith('_'), f = own && find(st.sel);
      if (own && !f) { st.sel = ''; return outline(); }
      const back = '<div class="ax-line">' + btn('unpick', '&lsaquo; Sections') + '<b class="ax-grow">' + esc(own ? kind(f.sec.type).title : st.sel === '_header' ? 'Header' : 'Footer') + '</b></div>';
      if (!own) { const k = st.sel.slice(1); return back + fields(kit[k], '', st.doc[k]); }
      return back + '<p class="ui-help">' + esc(kind(f.sec.type).help) + '</p>' + btn('ask', 'Ask the worker to change it', { arg: st.sel }) + fields(kind(f.sec.type).fields, 'props.', f.sec.props)
        + '<details class="st-item"' + (st.open === 'style' ? ' open' : '') + ' data-open="style"><summary>Background, room and visibility</summary>' + fields(kit.style, 'style.', f.sec.style) + '</details>'
        + '<div class="ax-line">' + btn('copy', 'Duplicate', { arg: st.sel }) + btn('remove', 'Delete', { arg: st.sel, cls: 'danger' }) + '</div>';
    }
    function look() {
      const t = st.doc.theme || {}, same = k => ['bg', 'text', 'accent', 'surface'].every(c => String(t[c]).toLowerCase() === k[c].toLowerCase()) && t.heading === k.heading;
      const color = (k, l) => '<label class="ax-check"><input type="color" data-p="theme.' + k + '" value="' + esc(/^#[0-9a-f]{6}$/i.test(t[k]) ? t[k] : kit.themes[0][k]) + '" aria-label="' + l + '"> ' + l + '</label>';
      const font = (k, l) => field({ key: k, label: l, type: 'select', options: kit.fonts }, 'theme.', t[k]);
      return '<div class="st-themes">' + kit.themes.map((k, i) => '<button type="button" class="st-theme" data-st="theme" data-arg="' + i + '" aria-pressed="' + same(k) + '"><svg viewBox="0 0 60 24" aria-hidden="true"><rect width="60" height="24" fill="' + k.bg + '"/><rect x="6" y="7" width="22" height="3" fill="' + k.text + '"/><rect x="6" y="14" width="14" height="3" fill="' + k.text + '" opacity=".6"/><rect x="38" y="7" width="16" height="10" rx="' + Math.min(5, k.radius / 3) + '" fill="' + k.accent + '"/></svg>' + esc(k.name) + '</button>').join('') + '</div>'
        + '<div class="st-fields">' + color('bg', 'Page') + color('text', 'Text') + color('accent', 'Accent') + color('surface', 'Soft background') + font('heading', 'Headings') + font('body', 'Text')
        + field({ key: 'radius', label: 'Corners', type: 'select', options: [['0', 'Square'], ['4', 'Slight'], ['8', 'Rounded'], ['16', 'Very round'], ['28', 'Pill']] }, 'theme.', t.radius) + '</div>';
    }
    function settings() {
      const p = page(), i = st.doc.pages.indexOf(p);
      return '<div class="st-fields"><b>This page</b>' + field({ key: 'title', label: 'Name in the menu' }, 'page.', p.title) + field({ key: 'slug', label: 'Address, after #/' }, 'page.', p.slug)
        + field({ key: 'hidden', label: 'Leave it out of the menu', type: 'bool' }, 'page.', p.hidden === true) + '<div class="ax-line">' + btn('pup', 'Move earlier', { off: !i }) + btn('newpage', 'Add a page') + btn('delpage', 'Delete page', { cls: 'danger', off: st.doc.pages.length < 2 }) + '</div>'
        + '<b>Search and previews</b>' + kit.site.map(f => field(f, 'site.', (st.doc.site || {})[f.key])).join('') + '</div>';
    }
    function pagesMenu() {
      const el = root.querySelector('[data-st-pages]');
      if (el) el.innerHTML = st.doc.pages.map(p => '<option value="' + esc(p.slug) + '"' + (p.slug === st.page ? ' selected' : '') + '>' + esc(p.title) + '</option>').join('');
    }
    function buttons() {
      const set = (k, off) => { const b = root.querySelector('[data-st="' + k + '"]'); if (b) b.disabled = off; };
      set('undo', !st.undo.length); set('redo', !st.redo.length); set('publish', !st.dirty && st.pub === st.rev && !st.hand);
    }

    // ── Actions ──
    const select = (sid, show) => { st.sel = sid; panel(); post({ op: 'pick', sid, show }); };
    const move = (sid, by) => { const f = find(sid); if (!f || !f.list[f.i + by]) return; change('', () => { f.list.splice(f.i, 1); f.list.splice(f.i + by, 0, f.sec); }); panel(); };
    const item = arg => { const k = arg.split('.'), i = +k.pop(), p = k.join('.'); return { p, i, list: at(find(st.sel).sec, p) }; };
    const target = p => { // the object a field's path starts from
      if (p.startsWith('theme.') || p.startsWith('site.')) return [st.doc, p];
      if (p.startsWith('page.')) return [page(), p.slice(5)];
      if (st.sel.startsWith('_')) { const k = st.sel.slice(1); if (!st.doc[k]) st.doc[k] = {}; return [st.doc[k], p]; }
      return [(find(st.sel) || {}).sec, p];
    };
    const act = {
      undo: () => step('undo', 'redo'), redo: () => step('redo', 'undo'),
      panel: k => { st.panel = k; panel(); }, pick: sid => select(sid, true), unpick: () => select(''),
      up: sid => move(sid, -1), down: sid => move(sid, 1),
      copy: sid => { const f = find(sid); if (!f) return; const n = copy(f.sec); n.id = id(); if (n.style) delete n.style.anchor; change('', () => f.list.splice(f.i + 1, 0, n)); select(n.id); },
      remove: sid => { const f = find(sid); if (!f) return; change('', () => f.list.splice(f.i, 1)); select(''); },
      async add(after) {
        const groups = [...new Set(kit.sections.map(s => s.group))];
        const shown = showFormModal('Add a section', groups.map(g => '<b>' + esc(g) + '</b><div class="st-kinds">' + kit.sections.filter(s => s.group === g).map(s => '<button type="button" class="st-kind" data-kind="' + s.type + '"><b>' + esc(s.title) + '</b><span class="ui-help">' + esc(s.help) + '</span></button>').join('') + '</div>').join(''), 'Close');
        let type = '';
        document.getElementById('modal-msg').querySelectorAll('[data-kind]').forEach(b => { b.onclick = () => { type = b.dataset.kind; _modalClose(true); }; });
        await shown;
        if (!type) return;
        const f = after && find(after), list = f ? f.list : page().sections, n = { id: id(), type, props: copy(kind(type).defaults), style: {} };
        if (type === 'collection' && st.tables.length) guess(n.props, st.tables[0].name);
        change('', () => list.splice(f ? f.i + 1 : after === '_header' ? 0 : list.length, 0, n));
        st.panel = 'sections'; select(n.id, true); st.y = f || after === '_header' ? st.y : 1e6;
      },
      iadd: p => { const sec = find(st.sel).sec, f = kind(sec.type).fields.find(x => 'props.' + x.key === p), n = {}; if (sec.type === 'form') Object.assign(n, { label: 'New field', name: 'field_' + ((at(sec, p) || []).length + 1), kind: 'text' }); else if (f.fields.some(x => x.key === 'title')) n.title = 'New ' + f.item.toLowerCase();
        change('', () => { if (!at(sec, p)) put(sec, p, []); at(sec, p).push(n); }); st.open = p + '.' + (at(sec, p).length - 1); panel(); },
      iup: a => { const { p, i, list } = item(a); change('', () => list.splice(i - 1, 0, list.splice(i, 1)[0])); st.open = p + '.' + (i - 1); panel(); },
      idown: a => { const { p, i, list } = item(a); change('', () => list.splice(i + 1, 0, list.splice(i, 1)[0])); st.open = p + '.' + (i + 1); panel(); },
      idel: a => { const { i, list } = item(a); change('', () => list.splice(i, 1)); st.open = ''; panel(); },
      upload: p => {
        const f = document.createElement('input'); f.type = 'file'; f.accept = 'image/*';
        const [o, key] = target(p);
        f.onchange = async () => { if (!f.files[0]) return; try { const d = await picture(f.files[0]); change('', () => put(o, key, d)); panel(); } catch (e) { showToast('Not added: ' + e.message); } };
        f.click();
      },
      noimage: p => { const [o, key] = target(p); change('', () => put(o, key, '')); panel(); },
      theme: i => { change('', d => { const t = Object.assign({}, kit.themes[+i]); delete t.name; d.theme = t; }); panel(); },
      async newpage() {
        const title = await showPrompt('Name of the new page', 'e.g. About');
        if (!title) return;
        const p = { title, slug: '', sections: [{ id: id(), type: 'text', props: Object.assign(copy(kind('text').defaults), { title }), style: {} }] };
        change('', d => { d.pages.push(p); if (!d.header) d.header = {}; d.header.show = true; });
        clearTimeout(drawT); await canvas(); st.page = st.doc.pages[st.doc.pages.length - 1].slug; st.sel = ''; st.y = 0; pagesMenu(); panel(); await canvas();
      },
      async delpage() {
        const p = page();
        if (st.doc.pages.length < 2 || !await showConfirm('Delete the page ' + p.title + ' and its sections? Undo brings it back.', 'Delete', true)) return;
        change('', d => d.pages.splice(d.pages.indexOf(p), 1)); st.page = st.doc.pages[0].slug; st.sel = ''; pagesMenu(); panel();
      },
      pup: () => { const p = page(), i = st.doc.pages.indexOf(p); if (i) change('', d => { d.pages.splice(i, 1); d.pages.splice(i - 1, 0, p); }); pagesMenu(); panel(); },
      device: k => { st.device = k; root.querySelectorAll('[data-st="device"]').forEach(b => b.setAttribute('aria-pressed', b.dataset.arg === k)); frame.style.maxWidth = DEVICES.find(d => d[0] === k)[2] || ''; },
      async publish() {
        let replace = false;
        if (st.hand) {
          if (!await showConfirm('This page\'s HTML was written by hand or by the worker. Publishing replaces it. The current one is kept in Versions.', 'Replace and publish')) return;
          // Only the hand-written HTML is being replaced, not someone's newer draft.
          const d = await call('GET', base + '/studio');
          if (d.rev !== st.rev && !st.saving) throw new Error('someone else changed this page. Open it again first');
          replace = true;
        }
        await save(true, replace); panel(); showToast('Published');
      },
      async ask(sid) {
        const f = find(sid), what = await showPrompt('What should change in this section?', 'e.g. Make it shorter and friendlier');
        if (!what || !f) return;
        await save(false);
        await call('POST', base + '/ask', { kind: 'studio', text: what + '\n\nThis is about section ' + sid + ' (' + kind(f.sec.type).title + ') on the page "' + f.page.title + '". Read the page with GET $AMUX_URL' + base + '/studio, change only that section in doc, and save a draft with PUT to the same address: {doc, rev}. The owner publishes it. Section types and fields: GET $AMUX_URL/api/page-studio.' });
        showToast('Sent to the worker. Its draft shows here.');
      },
      async start(t) {
        if (st.hand && !await showConfirm('This app already has a page written by hand. Studio starts a draft beside it; the page stays as it is until you publish.', 'Start a draft')) return;
        take(await call('PUT', base + '/studio', { template: t, rev: st.rev, publish: !st.hand }));
        st.page = st.doc.pages[0].slug; shell();
      },
    };
    // A first guess at which column is which, for a list someone just added.
    function guess(p, table) {
      const cols = ((st.tables.find(t => t.name === table) || {}).columns || []).filter(c => c !== 'id'), first = (...n) => cols.find(c => n.includes(c.toLowerCase())) || '';
      Object.assign(p, { table, map_title: first('title', 'name', 'label', 'subject') || cols[0] || '', map_text: first('text', 'description', 'summary', 'body', 'message'), map_note: first('price', 'date', 'status'), map_image: first('image', 'photo', 'picture', 'image_url'), map_link: first('link', 'url', 'href'), order: first('created_at', 'position', 'date') });
    }

    async function run(el) {
      const f = act[el.dataset.st];
      if (!f) return;
      try { await f(el.dataset.arg); } catch (e) { if (e.status !== 409) showToast('Not done: ' + e.message); else say(e.message); }
    }
    root.onclick = e => { const el = e.target.closest('[data-st]'); if (el && root.contains(el) && el.tagName === 'BUTTON') { e.stopPropagation(); run(el); } };
    root.addEventListener('toggle', e => { const d = e.target.dataset && e.target.dataset.open; if (d) st.open = e.target.open ? d : st.open === d ? '' : st.open; }, true);
    root.oninput = e => {
      const p = e.target.dataset && e.target.dataset.p;
      if (!p || e.target.tagName === 'SELECT' || p === 'page.slug') return;
      const [o, key] = target(p), v = e.target.type === 'checkbox' ? e.target.checked : e.target.type === 'number' ? (e.target.value ? +e.target.value : null) : e.target.value;
      if (o) change('field:' + st.sel + p, () => put(o, key, v));
      if (p === 'page.title') pagesMenu();
    };
    root.onchange = e => {
      if (e.target.matches('[data-st-pages]')) { st.page = e.target.value; st.sel = ''; st.y = 0; panel(); st.gen++; canvas(); return; }
      const p = e.target.dataset && e.target.dataset.p;
      if (!p || (e.target.tagName !== 'SELECT' && p !== 'page.slug')) return;
      const [o, key] = target(p);
      if (p === 'page.slug') { change('', () => { o.slug = e.target.value; st.page = ''; }); const i = st.doc.pages.indexOf(o); clearTimeout(drawT); canvas().then(() => { st.page = (st.doc.pages[i] || st.doc.pages[0]).slug; pagesMenu(); panel(); st.gen++; return canvas(); }); return; }
      change('', () => { if (p === 'props.table' && find(st.sel).sec.type === 'collection') guess(o.props, e.target.value); else put(o, key, e.target.value); });
      if (p === 'props.table') panel();
    };

    function shell() {
      root.innerHTML = '<div class="st"><div class="st-top"><div class="st-tools"><select class="input" data-st-pages aria-label="Page being edited"></select>' + DEVICES.map(([k, l]) => btn('device', l, { arg: k, on: k === st.device, label: 'Show as on a ' + l.toLowerCase() })).join('')
        + btn('undo', 'Undo') + btn('redo', 'Redo') + '</div><span class="ui-help st-note" data-st-note role="status"></span>' + btn('publish', 'Publish', { cls: 'primary' }) + '</div>'
        + '<div class="st-main"><div class="st-side"><div class="ax-tabs" role="tablist" aria-label="Design">' + PANELS.map(([k, l]) => '<button type="button" role="tab" data-st="panel" data-arg="' + k + '">' + l + '</button>').join('') + '</div><div class="st-panel" data-st-panel></div></div>'
        + '<div class="st-stage"><iframe class="st-canvas" title="The page being edited" sandbox="allow-scripts"></iframe></div></div></div>';
      frame = root.querySelector('iframe');
      pagesMenu(); panel(); buttons(); say(st.hand ? 'A draft: the live page was written by hand' : st.pub === st.rev ? 'Published' : 'Draft saved'); canvas();
      clearInterval(pollT);
      // The worker edits the same document: show its version when nothing here is unsaved.
      pollT = setInterval(async () => {
        if (st.gone || st.dirty || st.saving || !root.offsetParent || document.hidden) return;
        try { const d = await call('GET', base + '/studio'); if (!st.dirty && !st.saving && !st.gone && d.exists && d.rev !== st.rev) { await reload(); showToast('This page was changed. Showing the new version.'); } } catch (e) { console.warn('[studio] check for changes failed, next in 5 s', e.message); }
      }, 5000);
    }
    function choose() {
      root.innerHTML = '<div class="st-start"><h3>Start from</h3><p class="ui-help">' + (st.hand ? 'This app\'s page was written by hand and stays as it is until you publish a design.' : 'Pick one, then click anything on the page to change it.') + '</p><div class="st-kinds">'
        + kit.templates.map(t => '<button type="button" class="st-kind" data-st="start" data-arg="' + t.id + '"><b>' + esc(t.title) + '</b><span class="ui-help">' + esc(t.help) + '</span></button>').join('') + '</div></div>';
    }
    window.addEventListener('message', heard);
    const unload = e => { if (st.dirty) e.preventDefault(); };
    window.addEventListener('beforeunload', unload);
    (async () => {
      root.innerHTML = '<div class="ui-help">Loading…</div>';
      try { await loadKit(); take(await call('GET', base + '/studio')); } catch (e) { root.innerHTML = '<div class="ui-error">Could not be opened: ' + esc(e.message) + '</div>'; return; }
      if (st.gone) return;
      if (!st.doc) return choose();
      st.page = st.doc.pages[0].slug; shell();
    })();
    return {
      leave() {
        if (st.gone) return;
        if (st.dirty) save(false).catch(() => {});
        st.gone = true; clearTimeout(drawT); clearInterval(pollT);
        window.removeEventListener('message', heard); window.removeEventListener('beforeunload', unload);
        root.onclick = root.oninput = root.onchange = null;
      },
    };
  }

  // Apps > Build a page: a new app that opens on its Design tab.
  async function create(open) {
    await loadKit();
    const ok = await showFormModal('Build a page', '<label class="ui-field">Name<input id="st-new-name" class="input" placeholder="e.g. spring-launch" autocomplete="off" autocapitalize="off" spellcheck="false"><span class="ui-help">Lowercase letters, digits and dashes. Only you can open it until you make it public.</span></label>'
      + '<label class="ui-field">Start from<select id="st-new-from" class="input">' + kit.templates.map(t => '<option value="' + t.id + '"' + (t.id === 'landing' ? ' selected' : '') + '>' + esc(t.title + ': ' + t.help) + '</option>').join('') + '</select></label>', 'Create');
    if (!ok) return;
    const name = document.getElementById('st-new-name').value.trim().toLowerCase(), template = document.getElementById('st-new-from').value;
    if (!name) { showToast('Not created: a page needs a name.'); return; }
    await call('POST', '/api/pages', { name, instructions: 'A page made in Studio (Apps > Design). Change it through its sections.' });
    await call('PUT', '/api/pages/' + enc(name) + '/studio', { template, rev: 0, publish: true });
    return open(name, 'design');
  }
  return { mount, create };
})();
