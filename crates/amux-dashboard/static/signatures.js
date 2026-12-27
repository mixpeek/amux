// Signatures: send a PDF to people and have them sign it (owner, 2026-12-24:
// "a full signature experience something that an enterprise would use").
//
// Lives in the Craft tab as one of its kinds. app.js loads this file the first time
// it opens and calls AmuxSignatures.mount(body, bar, { back }). The server is
// crates/amux-server/src/api/signatures/; the page signers see is /pub/sign there.
//
// Screens: the list, a draft in three steps (People, Fields, Send), and a document
// that was sent. Everything a person typed is put on the page as text, never markup.
(function () {
  'use strict';
  const API = (typeof window.API === 'string' ? window.API : '') + '/api/signatures';
  const S = { body: null, bar: null, back: null, on: false, screen: 'list', docs: null, q: '', show: 'all', doc: null, step: 'people', config: null, templates: null, timer: 0, tool: '', who: '', picked: '', bytes: null, gen: 0 };

  function el(tag, props, ...kids) {
    const n = document.createElement(tag);
    for (const [k, v] of Object.entries(props || {})) {
      if (v == null || v === false) continue;
      if (k === 'class') n.className = v;
      else if (k === 'data') Object.assign(n.dataset, v);
      else if (k.startsWith('on')) n.addEventListener(k.slice(2), v);
      else if (k in n && typeof v !== 'string') n[k] = v;
      else n.setAttribute(k, v === true ? '' : v);
    }
    for (const c of kids.flat(3)) if (c != null && c !== false) n.append(c);
    return n;
  }
  const icon = (name, cls) => { const t = document.createElement('template'); t.innerHTML = window._icon(name, cls); return t.content.firstChild; };
  const btn = (label, ic, onclick, cls) => el('button', { type: 'button', class: 'btn ' + (cls || ''), onclick }, ic ? icon(ic) : null, label);
  const iconBtn = (label, ic, onclick, cls) => el('button', { type: 'button', class: 'btn craft-icon-btn ' + (cls || ''), 'aria-label': label, title: label, onclick }, icon(ic));
  const toast = (t) => window.showToast(t);
  const when = (t) => t ? new Date(t * 1000).toLocaleString(undefined, { month: 'short', day: 'numeric', year: 'numeric', hour: 'numeric', minute: '2-digit' }) : '';
  const day = (t) => t ? new Date(t * 1000).toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' }) : '';
  const plural = (n, one, many) => n + ' ' + (n === 1 ? one : many || one + 's');

  async function api(path, opts) {
    const o = Object.assign({ cache: 'no-store' }, opts || {});
    o.headers = window._authHeaders(Object.assign(o.json !== undefined ? { 'Content-Type': 'application/json' } : {}, o.headers || {}));
    if (o.json !== undefined) { o.body = JSON.stringify(o.json); delete o.json; o.method = o.method || 'POST'; }
    let r;
    try { r = await fetch(API + path, o); } catch { throw new Error('amux could not be reached. Check the connection and try again.'); }
    if (o.raw && r.ok) return r;
    const d = await r.json().catch(() => ({}));
    if (!r.ok) { const e = new Error(d.error || 'HTTP ' + r.status); e.code = d.code; throw e; }
    return d;
  }
  /** Run something behind a button: one at a time, and say what went wrong. */
  async function run(b, work) {
    if (b && b.disabled) return undefined;
    if (b) b.disabled = true;
    try { return await work(); } catch (e) { console.warn('[signatures]', e); toast(e.message); return undefined; } finally { if (b) b.disabled = false; }
  }

  // ── Moving around ────────────────────────────────────────────────────────────

  function mount(body, bar, opts) {
    const here = S.on;   // coming back to a tab that was left open keeps its edits
    Object.assign(S, { body, bar, back: opts.back, on: true });
    body.classList.add('sig');
    if (opts.open) return open(opts.open);
    return S.doc && S.screen !== 'list' ? (here ? render() : open(S.doc.id)) : goList();
  }
  function leave() {
    S.on = false;
    clearInterval(S.timer);
    if (S.body) S.body.classList.remove('sig');
    saveNow().catch((e) => toast('The last change was not saved: ' + e.message));
  }
  function every(ms, f) { clearInterval(S.timer); S.timer = setInterval(() => { if (S.on && !document.hidden && S.body.offsetParent) f(); }, ms); }
  function put(...kids) { S.body.replaceChildren(...kids.flat().filter(Boolean)); }
  function putBar(...kids) { S.bar.replaceChildren(...kids.flat().filter(Boolean)); }
  function top() { document.scrollingElement.scrollTop = 0; }

  async function goList() {
    const gen = ++S.gen;
    S.screen = 'list'; S.doc = null; S.bytes = null;
    render(); top();
    const load = async () => {
      try {
        const d = await api('');
        if (gen !== S.gen) return;
        const next = JSON.stringify(d);
        if (next === S.last && S.docs) return;
        S.last = next; S.docs = d.documents; S.unreadable = d.unreadable; S.err = '';
      } catch (e) { if (gen !== S.gen) return; S.err = e.message; }
      drawList();
    };
    await load();
    every(8000, load);
    if (!S.config) { try { S.config = await api('/config'); } catch (e) { console.warn('[signatures] settings not read', e); } if (gen === S.gen) drawList(); }
  }
  async function open(id) {
    const gen = ++S.gen;
    clearInterval(S.timer);
    S.screen = 'doc'; S.bytes = null; S.picked = ''; S.tool = '';
    put(el('div', { class: 'craft-note' }, 'Opening…'));
    try { S.doc = await api('/' + id); } catch (e) { toast(e.message); return goList(); }
    if (gen !== S.gen) return;
    if (S.doc.status === 'draft') S.step = S.doc.signers.length && S.doc.fields.length ? 'send' : S.doc.signers.some((s) => s.email) ? 'fields' : 'people';
    render(); top();
    if (S.doc.status !== 'draft') every(5000, async () => {
      const d = await api('/' + id).catch(() => null);
      if (d && gen === S.gen && JSON.stringify(d) !== JSON.stringify(S.doc)) { S.doc = d; render(); }
    });
  }
  function render() {
    if (!S.on) return;
    if (S.screen === 'list') { listBar(); drawList(); }
    else if (S.doc.status === 'draft') { draftBar(); ({ people: drawPeople, fields: drawFields, send: drawSend })[S.step](); }
    else { sentBar(); drawSent(); }
  }

  // ── The list ─────────────────────────────────────────────────────────────────

  const TAG = { draft: ['Draft', 'dim'], sent: ['Waiting', 'orange'], finishing: ['Finishing', 'orange'], completed: ['Completed', 'green'], declined: ['Declined', 'red'], voided: ['Cancelled', 'dim'], expired: ['Expired', 'red'] };
  const SHOW = [['all', 'All'], ['waiting', 'Waiting'], ['draft', 'Drafts'], ['completed', 'Completed'], ['ended', 'Ended']];
  const inShow = (d) => ({ all: true, waiting: d.status === 'sent' || d.status === 'finishing', draft: d.status === 'draft', completed: d.status === 'completed', ended: ['declined', 'voided', 'expired'].includes(d.status) })[S.show];
  const tag = (s) => el('span', { class: 'sig-tag sig-' + TAG[s][1] }, TAG[s][0]);

  function listBar() {
    const q = el('input', { class: 'input craft-q', type: 'search', placeholder: 'Find a document', 'aria-label': 'Find a document', autocomplete: 'off', oninput: () => { S.q = q.value; drawList(); } });
    q.value = S.q;
    const show = el('select', { class: 'input sig-show', 'aria-label': 'Show', onchange: () => { S.show = show.value; drawList(); } }, SHOW.map(([v, t]) => el('option', { value: v, selected: S.show === v }, t)));
    putBar(iconBtn('Back to Craft', 'arrow-left', () => { leave(); S.back(); }), btn('New document', 'plus', newDialog, 'primary craft-new'), el('span', { class: 'craft-gap' }), q, show, iconBtn('Signatures settings', 'settings', () => settings()));
  }

  function drawList() {
    if (!S.on || S.screen !== 'list') return;
    const head = el('div', { class: 'craft-head' }, el('span', { class: 'craft-ico craft-t-accent craft-ico-lg', 'aria-hidden': 'true' }, icon('signature')),
      el('div', { class: 'craft-head-text' }, el('h1', { class: 'craft-h1' }, 'Signatures'), el('div', { class: 'craft-dim' }, 'Send documents and get them signed, with a sealed copy and a full record.')));
    if (S.err && !S.docs) return put(head, el('div', { class: 'craft-note' }, S.err, ' ', btn('Try again', '', goList)));
    if (!S.docs) return put(head, el('div', { class: 'craft-note' }, 'Loading…'));
    const needs = setupNote();
    if (!S.docs.length && !(S.unreadable || []).length) {
      return put(head, needs, dropZone(), el('ol', { class: 'sig-how' }, [['Add people', 'Who signs, in which order, and who gets a copy.'], ['Place fields', 'Signature, date, name and more, right on the page.'], ['Send', 'Each person gets a private link and proves who they are.'], ['Done', 'Everyone gets the signed PDF, sealed, with a certificate.']]
        .map(([a, b]) => el('li', {}, el('b', {}, a), el('span', { class: 'craft-dim' }, b)))));
    }
    const q = S.q.trim().toLowerCase();
    const rows = S.docs.filter((d) => inShow(d) && (!q || [d.title, ...d.signers.flatMap((s) => [s.name, s.email])].some((x) => x.toLowerCase().includes(q))));
    const list = el('div', { class: 'sig-list' }, rows.map((d) => {
      const signed = d.signers.filter((s) => s.state === 'signed').length;
      const names = d.signers.map((s) => s.name || s.email).filter(Boolean).join(', ');
      return el('button', { type: 'button', class: 'sig-row', onclick: () => open(d.id) },
        el('span', { class: 'sig-row-main' }, el('b', {}, d.title || 'Untitled'), el('span', { class: 'craft-dim' }, names || 'Nobody added yet')),
        el('span', { class: 'sig-row-side' }, tag(d.status), el('span', { class: 'craft-dim' }, d.status === 'sent' ? `${signed} of ${d.signers.length} signed` : day(d.finished_at || d.updated_at))));
    }));
    put(head, needs, (S.unreadable || []).length ? el('p', { class: 'sig-alert' }, icon('circle-alert', 'ic-err'), plural(S.unreadable.length, 'document') + ' changed outside amux and can’t be trusted: ' + S.unreadable.join(', ')) : null,
      rows.length ? list : el('div', { class: 'craft-note' }, q ? `No document matches “${S.q.trim()}”.` : 'Nothing here.'));
  }

  /** What stands between this amux and someone outside signing, if anything. */
  function setupNote() {
    const c = S.config;
    if (!c) return null;
    const why = !c.accounts.length ? 'This amux has no email account yet, so you would copy each link and give each signer a passcode.'
      : c.reach === 'none' ? 'Signatures doesn’t know the web address signers should open.'
      : c.reach === 'private' ? `Signing links use ${c.url.replace(/^https?:\/\//, '')}, which only your own network can open. People outside it need a public address.` : '';
    return why ? el('div', { class: 'sig-alert sig-info' }, icon('info'), el('span', {}, why), btn('Set up', '', () => settings(), 'owner-only')) : null;
  }

  // ── Starting a document ──────────────────────────────────────────────────────

  function pickFile(then) {
    const i = el('input', { type: 'file', accept: 'application/pdf,.pdf', hidden: true, onchange: () => { if (i.files[0]) then(i.files[0]); i.remove(); } });
    document.body.append(i);
    i.click();
  }
  async function upload(file, zone) {
    if (!/\.pdf$/i.test(file.name) && file.type !== 'application/pdf') { toast('Signatures takes PDFs. Export or print “' + file.name + '” to PDF first.'); return; }
    if (zone) zone.classList.add('sig-busy');
    try {
      const d = await api('?name=' + encodeURIComponent(file.name), { method: 'POST', body: file, headers: { 'Content-Type': 'application/pdf' } });
      await open(d.id);
    } catch (e) { toast(e.message); } finally { if (zone) zone.classList.remove('sig-busy'); }
  }
  function dropZone(done) {
    const z = el('div', { class: 'sig-drop' }, icon('file-text'), el('b', {}, 'Drop a PDF here'), el('span', { class: 'craft-dim' }, 'Up to 25 MB'), btn('Choose a PDF', 'upload', () => pickFile((f) => { if (done) done(); upload(f, z); }), 'primary'));
    z.addEventListener('dragover', (e) => { e.preventDefault(); z.classList.add('sig-over'); });
    z.addEventListener('dragleave', () => z.classList.remove('sig-over'));
    z.addEventListener('drop', (e) => { e.preventDefault(); e.stopPropagation(); z.classList.remove('sig-over'); if (e.dataTransfer.files[0]) { if (done) done(); upload(e.dataTransfer.files[0], z); } });
    return z;
  }
  async function newDialog() {
    const list = el('div', { class: 'sig-list' }, el('div', { class: 'craft-dim' }, 'Loading templates…'));
    const d = sheet('New document', dropZone(() => d.close()), el('h4', {}, 'Or start from a template'), list);
    const t = await api('/templates').catch((e) => ({ err: e.message, templates: [] }));
    const none = t.err || 'No templates yet. Open a document and choose Save as template to reuse its fields.';
    const show = () => list.replaceChildren(...(t.templates.length ? t.templates.map((x) => el('div', { class: 'sig-row sig-static' },
      el('span', { class: 'sig-row-main' }, el('b', {}, x.name), el('span', { class: 'craft-dim' }, `${plural(x.pages, 'page')} · ${x.roles.join(', ')}`)),
      el('span', { class: 'sig-row-acts' }, btn('Use', '', (e) => run(e.currentTarget, async () => { const n = await api('', { json: { template: x.id } }); d.close(); await open(n.id); })),
        iconBtn('Delete ' + x.name, 'trash-2', async () => {
          d.close();
          if (await window.showConfirm(`Delete the template “${x.name}”? Documents made from it stay.`, 'Delete', true)) await run(null, () => api('/templates/' + x.id, { method: 'DELETE' }));
          newDialog();
        })))) : [el('div', { class: 'craft-dim' }, none)]));
    show();
  }

  /** The shared dialog (app.js _dialogFrame): Escape, Back, a click outside and Close all end it. */
  function sheet(title, ...kids) {
    const was = document.activeElement;
    const x = el('button', { type: 'button', class: 'modal-close', 'aria-label': 'Close', onclick: () => d.close() }, icon('x'));
    const d = el('div', { class: 'modal-overlay active sig-sheet-overlay' },
      el('div', { class: 'modal sig-sheet', role: 'dialog', 'aria-modal': 'true', 'aria-label': title },
        el('header', { class: 'modal-header' }, el('h3', {}, title), x), el('div', { class: 'modal-body' }, ...kids)));
    d.close = () => { d.remove(); if (was && was.focus) was.focus(); };
    d.addEventListener('click', (e) => { if (e.target === d) d.close(); });
    document.body.append(d);
    x.focus();
    return d;
  }

  // ── A draft ──────────────────────────────────────────────────────────────────

  const KINDS = [['signature', 'Signature', 'signature', 170, 44], ['initials', 'Initials', 'pen-tool', 70, 36], ['date', 'Date signed', 'calendar', 90, 20], ['name', 'Full name', 'user', 150, 20],
    ['title', 'Job title', 'briefcase', 150, 20], ['company', 'Company', 'building-2', 150, 20], ['text', 'Text', 'type', 160, 20], ['checkbox', 'Checkbox', 'square-check', 16, 16]];
  const KIND = Object.fromEntries(KINDS.map((k) => [k[0], k]));
  const HUES = ['accent', 'green', 'orange', 'purple', 'cyan', 'pink', 'yellow', 'red'];
  const hue = (id) => HUES[Math.max(0, S.doc.signers.findIndex((s) => s.id === id)) % HUES.length];
  const nameOf = (s) => s.name || s.role || 'Signer ' + (S.doc.signers.indexOf(s) + 1);

  // Saves are queued and sent one at a time, newest values together.
  let waiting = null, saving = null, saveTimer = 0;
  function change(patch) {
    waiting = Object.assign(waiting || {}, patch);
    state('Saving…');
    clearTimeout(saveTimer);
    saveTimer = setTimeout(() => saveNow().catch(() => {}), 500);
  }
  async function saveNow() {
    clearTimeout(saveTimer);
    if (saving) await saving.catch(() => {});
    if (!waiting || !S.doc) return;
    const patch = waiting, id = S.doc.id;
    waiting = null;
    saving = api('/' + id, { method: 'PATCH', json: patch });
    try { await saving; state('Saved'); } catch (e) { waiting = Object.assign(patch, waiting || {}); state('Not saved: ' + e.message, true); throw e; } finally { saving = null; }
  }
  function state(t, bad) { const n = document.getElementById('sig-state'); if (n) { n.textContent = t; n.classList.toggle('sig-bad', !!bad); } }
  const signersOut = () => S.doc.signers.map((s) => Object.assign({ id: s.id, name: s.name, email: s.email, role: s.role, verify: s.verify }, s.newPasscode ? { passcode: s.newPasscode } : {}));
  const putSigners = () => change({ signers: signersOut() });
  const putFields = () => change({ fields: S.doc.fields });

  function draftBar() {
    const steps = [['people', 'People'], ['fields', 'Fields'], ['send', 'Send']];
    putBar(iconBtn('Back to documents', 'arrow-left', () => run(null, async () => { await saveNow(); await goList(); })),
      el('span', { class: 'art-seg sig-steps', role: 'group', 'aria-label': 'Steps' }, steps.map(([k, t], i) => el('button', { type: 'button', 'aria-pressed': String(S.step === k), onclick: () => go(k) }, el('span', { class: 'sig-num' }, String(i + 1)), t))),
      el('span', { class: 'craft-gap' }), el('span', { id: 'sig-state', class: 'craft-dim', role: 'status' }, waiting || saving ? 'Saving…' : 'Saved'),
      iconBtn('More', 'ellipsis', (e) => menu(e.currentTarget, [['Save as template', 'layers', saveTemplate], ['Delete draft', 'trash-2', removeDraft]])));
  }
  function go(step) { S.step = step; S.picked = ''; S.tool = ''; render(); top(); }

  function menu(at, items) {
    const d = el('dialog', { class: 'sig-menu', 'aria-label': 'More' }, items.map(([t, ic, f]) => el('button', { type: 'button', onclick: () => { d.close(); f(); } }, icon(ic), t)));
    d.addEventListener('close', () => { d.remove(); });
    d.addEventListener('click', (e) => { if (e.target === d) d.close(); });
    document.body.append(d);
    d.showModal();   // lint-components: menu
    const r = at.getBoundingClientRect(), m = d.getBoundingClientRect();
    d.style.left = Math.max(8, Math.min(r.right - m.width, innerWidth - m.width - 8)) + 'px';
    d.style.top = Math.min(r.bottom + 4, innerHeight - m.height - 8) + 'px';
  }
  async function saveTemplate() {
    const name = await window.showPrompt('Name this template. It keeps the PDF, the roles and the fields, and no people.', 'Mutual NDA', S.doc.title);
    if (name) await run(null, async () => { await saveNow(); await api(`/${S.doc.id}/template`, { json: { name } }); toast('Saved. Find it under New document.'); });
  }
  async function removeDraft() {
    if (!await window.showConfirm(`Delete the draft “${S.doc.title}”?`, 'Delete', true)) return;
    waiting = null;
    await run(null, async () => { await api('/' + S.doc.id, { method: 'DELETE' }); await goList(); });
  }

  // Named by its label alone: a screen reader says the note after it.
  const field = (label, input, note) => {
    if ('value' in input) { input.setAttribute('aria-label', label); if (note) input.setAttribute('aria-description', note); }
    return el('label', { class: 'sig-f' }, el('span', {}, label), input, note ? el('small', { class: 'craft-dim' }, note) : null);
  };
  const text = (value, on, props) => { const i = el('input', Object.assign({ class: 'input', autocomplete: 'off' }, props || {})); i.value = value || ''; i.addEventListener('input', () => on(i.value)); return i; };
  const pick = (value, opts, on, props) => { const s = el('select', Object.assign({ class: 'input' }, props || {}), opts.map(([v, t]) => el('option', { value: v, selected: String(v) === String(value) }, t))); s.addEventListener('change', () => on(s.value)); return s; };
  const next = (label, step) => el('div', { class: 'sig-next' }, btn(label, '', () => go(step), 'primary'));

  function addSigner(s) {
    let n = 1;
    while (S.doc.signers.some((x) => x.id === String(n))) n++;
    S.doc.signers.push(Object.assign({ id: String(n), name: '', email: '', role: '', verify: S.config && !S.config.accounts.length ? 'passcode' : 'email', state: 'waiting' }, s || {}));
    putSigners();
  }
  function drawPeople() {
    const d = S.doc;
    if (!d.signers.length) addSigner();
    const me = d.sender.email && !d.signers.some((s) => s.email.toLowerCase() === d.sender.email.toLowerCase());
    const move = (i, by) => { const [s] = d.signers.splice(i, 1); d.signers.splice(i + by, 0, s); putSigners(); drawPeople(); };
    const cards = d.signers.map((s, i) => el('section', { class: 'sig-card sig-c-' + hue(s.id), 'aria-label': 'Signer ' + (i + 1) },
      el('div', { class: 'sig-card-head' }, el('span', { class: 'sig-badge' }, d.in_order ? String(i + 1) : ''), el('b', {}, 'Signer ' + (i + 1)), el('span', { class: 'craft-gap' }),
        d.in_order && d.signers.length > 1 ? [iconBtn('Move up', 'arrow-up', () => move(i, -1), i ? '' : 'sig-off'), iconBtn('Move down', 'arrow-down', () => move(i, 1), i < d.signers.length - 1 ? '' : 'sig-off')] : null,
        d.signers.length > 1 ? iconBtn('Remove signer ' + (i + 1), 'trash-2', () => { d.signers.splice(i, 1); d.fields = d.fields.filter((f) => f.signer !== s.id); putSigners(); drawPeople(); }) : null),
      el('div', { class: 'sig-grid' }, field('Name', text(s.name, (v) => { s.name = v; putSigners(); })), field('Email', text(s.email, (v) => { s.email = v.trim(); putSigners(); }, { type: 'email', inputmode: 'email' })),
        field('Role (optional)', text(s.role, (v) => { s.role = v; putSigners(); }, { placeholder: 'Customer, witness…' })),
        field('Proves who they are with', pick(s.verify, [['email', 'A code sent to their email'], ['passcode', 'A passcode you give them']], (v) => { s.verify = v; putSigners(); drawPeople(); })),
        s.verify === 'passcode' ? field('Passcode', text(s.newPasscode, (v) => { s.newPasscode = v; if (v.length >= 6 || !v) putSigners(); }, { placeholder: s.has_passcode ? 'Set. Type to replace it' : 'At least 6 characters' }), 'Tell them another way, such as by phone. It is stored so that nobody can read it back.') : null)));
    const cc = text(d.cc.map((p) => p.email).join(', '), (v) => { d.cc = v.split(/[,;\s]+/).filter(Boolean).map((email) => ({ name: '', email })); change({ cc: d.cc }); }, { placeholder: 'legal@example.com, finance@example.com' });
    put(el('div', { class: 'sig-form' }, el('div', { class: 'sig-title' }, field('Document title', text(d.title, (v) => { d.title = v; change({ title: v }); }, { maxlength: '200' })), el('span', { class: 'craft-dim' }, `${d.source_name} · ${plural(d.pages.length, 'page')}`)),
      el('h2', {}, 'Who signs?'), d.signers.length > 1 ? el('label', { class: 'sig-check' }, el('input', { type: 'checkbox', checked: d.in_order, onchange: (e) => { d.in_order = e.target.checked; change({ in_order: d.in_order }); drawPeople(); } }), el('span', {}, 'One after another, in this order')) : null,
      cards, el('div', { class: 'sig-row-btns' }, btn('Add signer', 'plus', () => { addSigner(); drawPeople(); S.body.querySelectorAll('.sig-card')[d.signers.length - 1].querySelector('input').focus(); }),
        me ? btn('Add me', 'user', () => { const blank = d.signers.find((s) => !s.name && !s.email); if (blank) { Object.assign(blank, { name: d.sender.name, email: d.sender.email }); putSigners(); } else addSigner({ name: d.sender.name, email: d.sender.email }); drawPeople(); }) : null),
      el('h2', {}, 'Who else gets the signed copy?'), field('Email addresses (optional)', cc), next('Next: place fields', 'fields')));
  }

  // Fields on the page. Positions are points from the page's top-left corner, as the
  // server stores and draws them; on screen they are percentages of the page.
  async function pdfOf(which) {
    const gen = S.gen, id = S.doc.id;
    if (!S.bytes || S.bytes.which !== which || S.bytes.id !== id) {
      const buf = await (await api(`/${id}/${which}`, { raw: true })).arrayBuffer();
      if (gen !== S.gen) return null;
      S.bytes = { id, which, buf };
    }
    const lib = await import('/vendor/pdfjs/pdf.min.mjs');
    lib.GlobalWorkerOptions.workerSrc = '/vendor/pdfjs/pdf.worker.min.mjs';
    return lib.getDocument({ data: S.bytes.buf.slice(0), isEvalSupported: false, useSystemFonts: true }).promise;
  }
  /** Draw a PDF into `into`, each page as it comes near the screen. */
  async function pages(into, which, each) {
    into.replaceChildren(el('div', { class: 'craft-note', role: 'status' }, 'Loading the document…'));
    let pdf;
    try { pdf = await pdfOf(which); } catch (e) { console.warn('[signatures] document not drawn', e); into.replaceChildren(el('div', { class: 'craft-note' }, 'The document could not be shown: ' + e.message)); return; }
    if (!pdf || !into.isConnected) return;
    const near = new IntersectionObserver((seen) => { for (const s of seen) if (s.isIntersecting) { near.unobserve(s.target); paint(pdf, s.target); } }, { rootMargin: '800px' });
    const all = [];
    for (let i = 1; i <= pdf.numPages; i++) {
      const [w, h] = S.doc.pages[i - 1] || [612, 792];
      const p = el('div', { class: 'sig-page', role: 'group', 'aria-label': `Page ${i} of ${pdf.numPages}`, data: { n: i } }, el('canvas', { 'aria-hidden': 'true' }));
      p.style.aspectRatio = `${w} / ${h}`;
      if (each) each(p, i, w, h);
      near.observe(p);
      all.push(p);
    }
    into.replaceChildren(...all);
  }
  async function paint(pdf, node) {
    try {
      const p = await pdf.getPage(+node.dataset.n), wide = Math.min(2000, node.clientWidth * Math.max(1.5, devicePixelRatio || 1));
      const v = p.getViewport({ scale: wide / p.getViewport({ scale: 1 }).width }), c = node.querySelector('canvas');
      c.width = Math.round(v.width); c.height = Math.round(v.height);
      await p.render({ canvasContext: c.getContext('2d', { alpha: false }), viewport: v }).promise;
    } catch (e) { console.warn('[signatures] page not drawn', node.dataset.n, e); }
  }

  function drawFields() {
    const d = S.doc;
    if (!d.signers.length) { go('people'); return; }
    if (!d.signers.some((s) => s.id === S.who)) S.who = d.signers[0].id;
    const side = el('div', { class: 'sig-side' }), view = el('div', { class: 'sig-pages' });
    put(el('div', { class: 'sig-editor' }, side, view));
    side.replaceChildren(palette());
    pages(view, 'source', (node, n, w, h) => {
      Object.assign(node.dataset, { w, h });
      node.addEventListener('click', (e) => {
        if (e.target.closest('.sig-field')) return;
        if (!S.tool) { select(''); return; }
        const r = node.getBoundingClientRect();
        place(S.tool, n, (e.clientX - r.left) / r.width * w, (e.clientY - r.top) / r.height * h);
      });
      node.addEventListener('dragover', (e) => { if (e.dataTransfer.types.includes('text/x-sig')) e.preventDefault(); });
      node.addEventListener('drop', (e) => { const k = e.dataTransfer.getData('text/x-sig'); if (!KIND[k]) return; e.preventDefault(); const r = node.getBoundingClientRect(); place(k, n, (e.clientX - r.left) / r.width * w, (e.clientY - r.top) / r.height * h); });
      for (const f of d.fields.filter((f) => f.page === n)) node.append(fieldNode(f));
    });
  }
  function palette() {
    const d = S.doc, f = d.fields.find((x) => x.id === S.picked), box = el('div', { class: 'sig-tools' + (f ? ' sig-editing' : '') });
    const people = (value, on) => pick(value, d.signers.map((s) => [s.id, nameOf(s)]), on, {});
    if (f) {
      const s = d.signers.find((x) => x.id === f.signer);
      box.append(el('div', { class: 'sig-tools-head sig-c-' + hue(f.signer) }, el('span', { class: 'sig-badge' }), el('b', {}, KIND[f.kind][1]), el('span', { class: 'craft-gap' }), iconBtn('Remove field', 'trash-2', () => drop(f)), iconBtn('Done', 'check', () => select(''))),
        el('div', { class: 'sig-grid' }, field('For', people(f.signer, (v) => { f.signer = v; S.who = v; putFields(); redraw(f); refreshSide(); })),
          f.kind === 'date' || f.kind === 'signature' ? null : field('Label', text(f.label, (v) => { f.label = v; putFields(); redraw(f); }, { placeholder: KIND[f.kind][1], maxlength: '100' }))),
        f.kind === 'date' ? el('p', { class: 'craft-dim' }, 'Filled in with the day they sign.') : el('label', { class: 'sig-check' }, el('input', { type: 'checkbox', checked: f.required, onchange: (e) => { f.required = e.target.checked; putFields(); redraw(f); } }), el('span', {}, nameOf(s) + ' must fill this in')));
      return box;
    }
    box.append(el('div', { class: 'sig-who sig-c-' + hue(S.who) }, el('span', { class: 'sig-badge' }), field('Fields for', people(S.who, (v) => { S.who = v; refreshSide(); }))),
      el('div', { class: 'sig-kinds', role: 'group', 'aria-label': 'Field to place' }, KINDS.map(([k, t, ic]) => {
        const b = el('button', { type: 'button', class: 'sig-kind', draggable: true, 'aria-pressed': String(S.tool === k), onclick: () => { S.tool = S.tool === k ? '' : k; refreshSide(); } }, icon(ic), t);
        b.addEventListener('dragstart', (e) => { e.dataTransfer.setData('text/x-sig', k); e.dataTransfer.effectAllowed = 'copy'; });
        return b;
      })),
      el('p', { class: 'craft-dim sig-hint', role: 'status' }, S.tool ? `Now ${matchMedia('(pointer: coarse)').matches ? 'tap' : 'click'} the page where the ${KIND[S.tool][1].toLowerCase()} goes.` : missing() || 'Every signer has a signature field.'),
      el('div', { class: 'sig-next' }, btn('Next: review and send', '', () => go('send'), missing() ? '' : 'primary')));
    return box;
  }
  function missing() {
    const no = S.doc.signers.filter((s) => !S.doc.fields.some((f) => f.signer === s.id && f.kind === 'signature' && f.required));
    return no.length ? `Pick Signature, then the page, for ${no.map(nameOf).join(', ')}.` : '';
  }
  function refreshSide() { const s = S.body.querySelector('.sig-side'); if (s) s.replaceChildren(palette()); S.body.classList.toggle('sig-placing', !!S.tool); }
  const nodeOf = (f) => S.body.querySelector(`.sig-field[data-id="${f.id}"]`);
  function redraw(f) { const n = nodeOf(f), p = S.body.querySelector(`.sig-page[data-n="${f.page}"]`); const m = fieldNode(f); if (n) n.replaceWith(m); else if (p) p.append(m); return m; }
  function select(id) {
    const was = S.picked;
    S.picked = id; if (id) S.tool = '';
    for (const x of [was, id]) { const f = S.doc.fields.find((y) => y.id === x); if (f) redraw(f); }
    refreshSide();
  }
  function drop(f) { S.doc.fields = S.doc.fields.filter((x) => x !== f); nodeOf(f)?.remove(); S.picked = ''; putFields(); refreshSide(); }
  const clamp = (f) => {
    const [w, h] = S.doc.pages[f.page - 1];
    f.w = Math.min(Math.max(f.w, 10), w); f.h = Math.min(Math.max(f.h, 10), h);
    f.x = Math.round(Math.min(Math.max(f.x, 0), w - f.w) * 10) / 10; f.y = Math.round(Math.min(Math.max(f.y, 0), h - f.h) * 10) / 10;
    return f;
  };
  function place(kind, page, x, y) {
    const [, , , w, h] = KIND[kind];
    const f = clamp({ id: 'f' + Date.now().toString(36) + Math.floor(Math.random() * 1296).toString(36), kind, signer: S.who, page, x: x - w / 2, y: y - h / 2, w, h, required: true, label: '' });
    S.doc.fields.push(f);
    putFields();
    select(f.id);
    nodeOf(f).focus({ preventScroll: true });
  }
  function fieldNode(f) {
    const [w, h] = S.doc.pages[f.page - 1], s = S.doc.signers.find((x) => x.id === f.signer), k = KIND[f.kind], on = S.picked === f.id;
    const n = el('div', { class: `sig-field sig-c-${hue(f.signer)}${on ? ' sig-on' : ''}${f.required || f.kind === 'date' ? '' : ' sig-opt'}`, tabindex: '0', role: 'button', 'aria-pressed': String(on), 'aria-label': `${f.label || k[1]} for ${nameOf(s)}, page ${f.page}. Arrow keys move it, Delete removes it.`, data: { id: f.id } },
      icon(k[2]), f.kind === 'checkbox' ? null : el('span', {}, f.label || k[1]), on ? el('i', { class: 'sig-grab', 'aria-hidden': 'true' }) : null);
    const lay = () => { const pc = (v, of) => v / of * 100 + '%'; Object.assign(n.style, { left: pc(f.x, w), top: pc(f.y, h), width: pc(f.w, w), height: pc(f.h, h) }); };
    lay();
    n.addEventListener('pointerdown', (e) => {
      if (e.button) return;
      const page = n.parentNode.getBoundingClientRect(), kx = w / page.width, ky = h / page.height, from = { x: e.clientX, y: e.clientY, f: { ...f } }, size = e.target.classList.contains('sig-grab');
      let moved = false;
      n.setPointerCapture(e.pointerId);
      const move = (m) => {
        const dx = (m.clientX - from.x) * kx, dy = (m.clientY - from.y) * ky;
        if (!moved && Math.hypot(m.clientX - from.x, m.clientY - from.y) < 4) return;
        moved = true;
        if (size) Object.assign(f, { w: from.f.w + dx, h: from.f.h + dy }); else Object.assign(f, { x: from.f.x + dx, y: from.f.y + dy });
        clamp(f); lay();
      };
      const up = () => { n.removeEventListener('pointermove', move); if (moved) putFields(); if (S.picked !== f.id) { select(f.id); nodeOf(f).focus({ preventScroll: true }); } };
      n.addEventListener('pointermove', move);
      n.addEventListener('pointerup', up, { once: true });
      n.addEventListener('pointercancel', up, { once: true });
    });
    n.addEventListener('keydown', (e) => {
      const by = e.shiftKey ? 10 : 1, d = { ArrowLeft: [-by, 0], ArrowRight: [by, 0], ArrowUp: [0, -by], ArrowDown: [0, by] }[e.key];
      if (d) { e.preventDefault(); f.x += d[0]; f.y += d[1]; clamp(f); lay(); putFields(); }
      else if (e.key === 'Delete' || e.key === 'Backspace') { e.preventDefault(); drop(f); }
      else if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); select(f.id); nodeOf(f).focus({ preventScroll: true }); }
      else if (e.key === 'Escape' && S.picked) { e.stopPropagation(); select(''); }
    });
    return n;
  }

  function drawSend() {
    const d = S.doc, c = S.config || { accounts: [], reach: 'public' };
    const todo = [];
    if (!d.title.trim()) todo.push(['Give the document a title', 'people']);
    for (const s of d.signers) {
      if (!s.name || !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(s.email)) todo.push([`${nameOf(s)} needs a name and an email address`, 'people']);
      if (s.verify === 'passcode' && !s.has_passcode && !(s.newPasscode || '').trim()) todo.push([`${nameOf(s)} needs a passcode`, 'people']);
      if (!d.fields.some((f) => f.signer === s.id && f.kind === 'signature' && f.required)) todo.push([`Place a signature field for ${nameOf(s)}`, 'fields']);
    }
    const noFrom = c.accounts.length && !d.sender.email;
    const msg = el('textarea', { class: 'input', rows: 3, maxlength: '2000', placeholder: 'Anything they should know before they sign' });
    msg.value = d.message; msg.addEventListener('input', () => { d.message = msg.value; change({ message: msg.value }); });
    const sender = (patch) => { Object.assign(d.sender, patch); change({ sender: d.sender }); };
    const send = btn(d.signers.length === 1 ? 'Send to ' + nameOf(d.signers[0]) : `Send to ${d.signers.length} people`, 'send', () => run(send, async () => {
      if (c.reach === 'private' && !await window.showConfirm(`Links will use ${c.url.replace(/^https?:\/\//, '')}. Only people on your own network can open that. Send anyway?`, 'Send anyway')) return;
      await saveNow();
      const r = await api(`/${d.id}/send`, { method: 'POST' });
      toast(r.mailed ? 'Sent' : 'Ready to sign. Copy each link and send it yourself.');
      await open(d.id);
    }), 'primary');
    send.disabled = todo.length > 0 || !!noFrom;
    put(el('div', { class: 'sig-form' }, el('h1', { class: 'craft-h1' }, d.title || 'Untitled'),
      todo.length ? el('section', { class: 'sig-card' }, el('b', {}, 'Before you send'), todo.map(([t, at]) => el('button', { type: 'button', class: 'sig-todo', onclick: () => go(at) }, icon('circle-alert', 'ic-warn'), el('span', {}, t), el('span', { class: 'sig-fix' }, 'Fix')))) : null,
      setupNote(),
      el('section', { class: 'sig-card' }, el('b', {}, d.in_order && d.signers.length > 1 ? 'Signing order' : 'Signers'), el('ol', { class: 'sig-flow' }, d.signers.map((s) => el('li', { class: 'sig-c-' + hue(s.id) }, el('span', { class: 'sig-badge' }), el('span', { class: 'sig-row-main' }, el('b', {}, nameOf(s)), el('span', { class: 'craft-dim' }, [s.email, s.verify === 'email' ? 'email code' : 'passcode', plural(d.fields.filter((f) => f.signer === s.id).length, 'field')].filter(Boolean).join(' · ')))))),
        d.cc.length ? el('p', { class: 'craft-dim' }, 'Signed copy to ' + d.cc.map((p) => p.email).join(', ')) : null),
      el('section', { class: 'sig-card' }, el('div', { class: 'sig-grid' }, field('From', text(d.sender.name, (v) => sender({ name: v }), { placeholder: 'Your name', autocomplete: 'name' })),
        field(c.accounts.length ? 'Sent from' : 'Your email', c.accounts.length ? pick(d.sender.email, [...(d.sender.email ? [] : [['', 'Choose an address']]), ...[...new Set([d.sender.email, ...c.accounts].filter(Boolean))].map((a) => [a, a])], (v) => { sender({ email: v }); drawSend(); }) : text(d.sender.email, (v) => sender({ email: v.trim() }), { type: 'email' })),
        field('Remind them', pick(d.remind_days, [[0, 'Never'], [1, 'Every day'], [2, 'Every 2 days'], [3, 'Every 3 days'], [7, 'Every week'], ...([0, 1, 2, 3, 7].includes(d.remind_days) ? [] : [[d.remind_days, `Every ${d.remind_days} days`]])], (v) => { d.remind_days = +v; change({ remind_days: +v }); })),
        field('Expires', pick(d.expire_days, [[7, 'After 7 days'], [14, 'After 14 days'], [30, 'After 30 days'], [90, 'After 90 days'], [0, 'Never'], ...([7, 14, 30, 90, 0].includes(d.expire_days) ? [] : [[d.expire_days, `After ${d.expire_days} days`]])], (v) => { d.expire_days = +v; change({ expire_days: +v }); }))),
        field('Message (optional)', msg)),
      noFrom ? el('p', { class: 'craft-dim sig-right' }, 'Choose the address it is sent from.') : null, el('div', { class: 'sig-next' }, send)));
  }

  // ── After sending ────────────────────────────────────────────────────────────

  const TOLD = { waiting: 'Waiting for their turn', sent: 'Sent', opened: 'Opened', signed: 'Signed', declined: 'Declined' };
  async function save(path, name) {
    const b = await (await api(path, { raw: true })).blob();
    const a = el('a', { href: URL.createObjectURL(b), download: name });
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 60000);
  }
  const fileName = (what, ext) => `${S.doc.title.replace(/[/\\:*?"<>|]/g, ' ')} (${what}).${ext}`;
  function sentBar() {
    const d = S.doc, id = d.id, more = [
      ['Copy as a new draft', 'copy', () => run(null, async () => open((await api(`/${id}/copy`, { method: 'POST' })).id))],
      ['Save as template', 'layers', saveTemplate],
      ['Download the original', 'download', () => run(null, () => save(`/${id}/source`, d.source_name))],
      ['Download the record', 'shield-check', () => run(null, () => save(`/${id}/audit`, fileName('record', 'json')))]];
    if (d.status === 'sent') more.push(['Cancel this document', 'ban', cancel]);
    putBar(iconBtn('Back to documents', 'arrow-left', goList), el('span', { class: 'craft-gap' }),
      d.status === 'sent' ? btn('Remind', 'bell', (e) => run(e.currentTarget, () => remind('')), 'primary') : null,
      d.finished ? btn('Signed PDF', 'download', (e) => run(e.currentTarget, () => save(`/${id}/finished`, fileName('signed', 'pdf'))), 'primary') : null,
      iconBtn('More', 'ellipsis', (e) => menu(e.currentTarget, more)));
  }
  async function remind(signer) {
    const r = await api(`/${S.doc.id}/remind`, { json: { signer } });
    toast(r.reminded === 1 ? 'Reminder sent' : `${r.reminded} reminders sent`);
  }
  async function cancel() {
    const why = await window.showPrompt('Cancel this document? Nobody will be able to sign it. Say why, and the people you sent it to will see it.', 'Reason (optional)');
    if (why == null) return;
    await run(null, async () => { await api(`/${S.doc.id}/void`, { json: { reason: why } }); await open(S.doc.id); });
  }
  async function copyLink(s) {
    const r = await api(`/${S.doc.id}/signers/${s.id}/link`, { method: 'POST' });
    // Safari refuses the clipboard once the click has waited for the server.
    try { await navigator.clipboard.writeText(r.url); } catch {
      const i = text(r.url, () => {}, { readonly: true, 'aria-label': 'Link' });
      sheet(`${s.name}’s link`, el('p', { class: 'craft-dim' }, 'Copy it and send it to them. It is theirs alone.'), i, el('div', { class: 'sig-next' }, btn('Copy', 'copy', (e) => run(e.currentTarget, async () => { i.select(); await navigator.clipboard.writeText(r.url); toast('Copied'); }), 'primary')));
      i.select();
      return;
    }
    toast(r.reach === 'private' ? 'Copied. Only people on your own network can open it.' : `Copied ${s.name}’s link. It is theirs alone.`);
  }
  function changeSigner(s) {
    const e = { name: s.name, email: s.email, verify: s.verify, passcode: '' };
    const pass = field('New passcode', text('', (v) => { e.passcode = v; }, { placeholder: s.has_passcode ? 'Leave empty to keep it' : 'At least 6 characters' }));
    pass.hidden = s.verify !== 'passcode';
    const go = btn('Save and send a new link', 'send', () => run(go, async () => { await api(`/${S.doc.id}/signers/${s.id}`, { json: e }); d.close(); toast('Their old link no longer works.'); await open(S.doc.id); }), 'primary');
    const d = sheet('Change ' + s.name, el('p', { class: 'craft-dim' }, 'Fix a wrong name or address, or replace a link that went to the wrong person. Their old link stops working at once.'),
      el('div', { class: 'sig-grid' }, field('Name', text(e.name, (v) => { e.name = v; })), field('Email', text(e.email, (v) => { e.email = v.trim(); }, { type: 'email' })),
        field('Proves who they are with', pick(e.verify, [['email', 'A code sent to their email'], ['passcode', 'A passcode you give them']], (v) => { e.verify = v; pass.hidden = v !== 'passcode'; })), pass), el('div', { class: 'sig-next' }, go));
  }

  const SAY = {
    created: () => 'Draft created', sent: () => 'Sent for signature', emailed: (e) => `${{ invite: 'Invitation', reminder: 'Reminder', completed: 'Signed copy', declined: 'Notice', voided: 'Notice', expired: 'Notice' }[e.detail.email]} emailed to ${e.detail.to}`,
    email_failed: (e) => `Email to ${e.detail.to} could not be delivered: ${e.detail.error}`, opened: (e, n) => `${n} opened the link`, code_sent: (e, n) => `A code was emailed to ${n}`, verified: (e, n) => `${n} proved who they are`, wrong_code: (e, n) => `Wrong code entered on ${n}’s link`,
    signed: (e, n) => `${n} signed`, declined: (e, n) => `${n} declined: ${e.detail.reason}`, voided: (e) => 'Cancelled' + (e.detail.reason ? ': ' + e.detail.reason : ''), reminded: (e, n) => (e.detail.automatic ? 'Automatic reminder to ' : 'Reminder to ') + n,
    changed: (e) => `Signer changed from ${e.detail.from.email} to ${e.detail.to.email}`, new_link: (e, n) => `${n} got a new link`, link_copied: (e, n) => `${n}’s link was copied`, completed: () => 'Completed and sealed', expired: () => 'Expired' };

  function drawSent() {
    const d = S.doc, signed = d.signers.filter((s) => s.state === 'signed').length;
    const about = { sent: `${signed} of ${d.signers.length} signed` + (d.expires_at ? ` · expires ${day(d.expires_at)}` : ''), finishing: 'Everyone has signed. The sealed PDF is being made.', completed: 'Completed ' + when(d.finished_at), declined: d.reason, voided: d.reason || 'Cancelled ' + when(d.finished_at), expired: 'Expired ' + when(d.finished_at) }[d.status];
    const live = d.status === 'sent';
    const people = d.signers.map((s) => el('section', { class: 'sig-card sig-person sig-s-' + s.state }, el('span', { class: 'sig-badge', 'aria-hidden': 'true' }, s.state === 'signed' ? icon('check') : s.state === 'declined' ? icon('x') : String(d.signers.indexOf(s) + 1)),
      el('div', { class: 'sig-row-main' }, el('b', {}, s.name), el('span', { class: 'craft-dim' }, [s.email, s.role].filter(Boolean).join(' · ')),
        el('span', { class: 'craft-dim' }, s.state === 'signed' ? `Signed ${when(s.signed_at)}` + (s.signed_name && s.signed_name !== s.name ? ` as ${s.signed_name}` : '') : TOLD[s.state] + (s.state === 'opened' ? ' ' + when(s.opened_at) : s.state === 'sent' ? ' ' + when(s.invited_at) : ''))),
      live && s.state !== 'signed' ? el('div', { class: 'sig-row-acts' }, ['sent', 'opened'].includes(s.state) ? iconBtn('Remind ' + s.name, 'bell', (e) => run(e.currentTarget, () => remind(s.id))) : null,
        iconBtn(`Copy ${s.name}’s link`, 'link', (e) => run(e.currentTarget, () => copyLink(s))), iconBtn('Change ' + s.name, 'pencil', () => changeSigner(s))) : null));
    const seal = d.seal ? el('section', { class: 'sig-card' }, el('div', { class: 'sig-card-head' }, icon('shield-check', 'ic-ok'), el('b', {}, 'Sealed')),
      el('dl', { class: 'sig-facts' }, el('dt', {}, 'File SHA-256'), el('dd', {}, d.finished), el('dt', {}, 'Seal certificate'), el('dd', {}, d.seal.certificate), el('dt', {}, 'Trusted time'), el('dd', {}, d.seal.timestamp ? when(Date.parse(d.seal.timestamp) / 1000) : 'None' + (d.seal.timestamp_error ? ': ' + d.seal.timestamp_error : ''))),
      el('p', { class: 'craft-dim' }, 'Any change to the file breaks the seal. A PDF reader shows it in its signature panel.')) : null;
    const box = S.body.querySelector('.sig-pages'), which = d.finished ? 'finished' : 'source', keep = box && box.dataset.of === d.id + which;
    const view = keep ? box : el('div', { class: 'sig-pages sig-read', data: { of: d.id + which } });
    const names = (id) => (d.signers.find((s) => s.id === id) || {}).name || 'A signer';
    put(el('div', { class: 'sig-sent' }, el('div', { class: 'sig-form' }, el('div', { class: 'sig-doc-head' }, el('h1', { class: 'craft-h1' }, d.title), tag(d.status)), el('p', { class: 'craft-dim' }, about),
      d.mail_problems.map((m) => el('p', { class: 'sig-alert' }, icon('circle-alert', 'ic-err'), el('span', {}, `Email to ${m.to} did not go: ${m.error}. ${m.gave_up ? 'amux stopped trying.' : 'amux will try again.'}`))),
      d.history_whole ? null : el('p', { class: 'sig-alert' }, icon('circle-alert', 'ic-err'), 'This document’s history was changed outside amux. Don’t rely on it.'),
      people, d.cc.length ? el('p', { class: 'craft-dim' }, (d.status === 'completed' ? 'Copy sent to ' : 'Copy goes to ') + d.cc.map((p) => p.email).join(', ')) : null, seal,
      el('details', { class: 'sig-card sig-history', open: S.histOpen !== false, ontoggle: (e) => { S.histOpen = e.target.open; } }, el('summary', {}, 'History'), el('ol', {}, d.history.slice().reverse().map((e) => el('li', {}, el('span', {}, (SAY[e.kind] || (() => e.kind))(e, names(e.signer))), el('span', { class: 'craft-dim' }, [when(e.at), e.signer && !['emailed', 'reminded'].includes(e.kind) ? '' : e.actor === 'amux' ? '' : e.actor, e.ip].filter(Boolean).join(' · '))))))), view));
    if (!keep) pages(view, which);
  }

  // ── Settings ─────────────────────────────────────────────────────────────────

  async function settings() {
    const c = await run(null, () => api('/config'));
    if (!c) return;
    S.config = c;
    const v = { ...c.settings, smtp_password: '' };
    const input = (k, props) => text(v[k], (x) => { v[k] = x; }, props);
    const out = () => { const o = { ...v }; if (!o.smtp_password) delete o.smtp_password; return o; };
    const smtp = el('details', { class: 'sig-more', open: !!c.settings.smtp_host || !c.accounts.length }, el('summary', {}, 'Send through your own mail server'), el('div', { class: 'sig-grid' },
      field('Server', input('smtp_host', { placeholder: 'smtp.example.com' })), field('Port', input('smtp_port', { placeholder: '587', inputmode: 'numeric' })), field('User name', input('smtp_user', { autocomplete: 'off' })),
      field('Password', text('', (x) => { v.smtp_password = x; }, { type: 'password', autocomplete: 'new-password', placeholder: c.settings.smtp_password ? 'Saved. Type to replace it' : '' })), field('Send as', input('smtp_from', { type: 'email', placeholder: 'contracts@example.com' }))));
    const saveIt = async () => { S.config = await api('/config', { method: 'PUT', json: out() }); render(); };
    const test = btn('Save and send me a test', 'mail', () => run(test, async () => { await saveIt(); const r = await api('/config/test', { method: 'POST' }); toast('Sent to ' + r.sent_to); }));
    const ok = btn('Save', 'check', () => run(ok, async () => { await saveIt(); d.close(); toast('Saved'); }), 'primary');
    const domains = el('div', { class: 'ck ck-list' });
    window._domainsPanel(domains, { use: 'signatures' });
    const d = sheet('Signatures settings', el('div', { class: 'sig-grid' }, field('Your organization', input('org', { placeholder: 'Contoso, Inc.' }), 'Shown to signers and on the certificate.'), field('Your name', input('sender', { placeholder: 'Ada Lovelace', autocomplete: 'name' })),
      field('Signing address', input('url', { type: 'url', placeholder: c.url || 'https://sign.example.com', inputmode: 'url' }), c.reach === 'private' ? 'Now: an address only your network can open. Point a public address at this amux (only /pub/sign has to be open) and put it here.' : c.reach === 'none' ? 'Where signers open their links. Only /pub/sign has to be open to them.' : `Now: ${c.url}`),
      field('Send email from', c.accounts.length ? pick(v.from, [...(c.accounts.length > 1 || !v.from ? [['', c.accounts.length > 1 ? 'Choose each time' : c.accounts[0]]] : []), ...(c.accounts.length > 1 || v.from ? c.accounts.map((a) => [a, a]) : [])], (x) => { v.from = x; }) : el('span', { class: 'craft-dim' }, 'No account yet. Connect Gmail in Connectors, or fill in your mail server below.')),
      field('Trusted time on the seal', pick(v.timestamp === 'off' ? 'off' : '', [['', 'On'], ['off', 'Off']], (x) => { v.timestamp = x === 'off' ? 'off' : (c.settings.timestamp === 'off' ? '' : c.settings.timestamp); }), 'A timestamp service signs the time. It sees a checksum, never the document.')), el('h3', {}, 'Your own domain'), domains, smtp,
    el('p', { class: 'craft-dim sig-seal' }, c.seal.error ? 'The seal can’t be used: ' + c.seal.error : `Documents are sealed with ${c.seal.own_certificate ? 'your own certificate' : 'this amux’s own certificate'}. SHA-256 ${c.seal.certificate_sha256}`), el('div', { class: 'sig-next' }, test, ok));
  }

  window.AmuxSignatures = { mount, leave };
})();
