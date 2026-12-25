// The signing page. No framework and nothing from another site. Text only ever
// reaches the page as text: there is no innerHTML here, because a title, a name or
// a message is whatever a sender typed.
const $ = (id) => document.getElementById(id);
const main = $('main'), topBar = $('top'), bar = $('bar');

function el(tag, props, ...kids) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k === 'class') n.className = v;
    else if (k.startsWith('on')) n.addEventListener(k.slice(2), v);
    else if (k in n && typeof v !== 'string') n[k] = v;
    else n.setAttribute(k, v === true ? '' : v);
  }
  for (const c of kids.flat()) if (c != null && c !== false) n.append(c);
  return n;
}
const say = (t) => { $('say').textContent = t; };
const show = (...kids) => { main.replaceChildren(...kids); };
const when = (t) => new Date(t * 1000).toLocaleDateString(undefined, { year: 'numeric', month: 'long', day: 'numeric' });

// The link's secret lives after the #. Take it out of the address bar, so it is not
// in the history, a screenshot or a shared tab; keep it for a reload of this tab.
let link = '', session = '', doc = null;
function takeLink() {
  const h = location.hash.slice(1);
  if (h && h !== 'check') {
    history.replaceState(null, '', location.pathname);
    try { sessionStorage.setItem('amux-sign', h); } catch { /* private browsing: a reload needs the email again */ }
    return h;
  }
  try { return sessionStorage.getItem('amux-sign') || ''; } catch { return ''; }
}

class Refused extends Error { constructor(message, code, status) { super(message); this.code = code; this.status = status; } }
async function api(path, body, method) {
  let r;
  try {
    r = await fetch('api/' + path, { method: method || 'POST', cache: 'no-store', credentials: 'omit',
      headers: Object.assign({ 'x-sign-link': link, 'x-sign-session': session }, body ? { 'content-type': 'application/json' } : {}), body: body ? JSON.stringify(body) : undefined });
  } catch { throw new Refused('You appear to be offline. Check your connection and try again.', 'offline', 0); }
  if (r.ok) return r;
  const d = await r.json().catch(() => ({}));
  throw new Refused(d.error || 'Something went wrong. Try again.', d.code || '', r.status);
}

/** Run something behind a button: no second click, and what went wrong beside it. */
async function busy(btn, box, work) {
  if (btn.disabled) return;
  btn.disabled = true;
  box.replaceChildren();
  try { return await work(); } catch (e) {
    box.replaceChildren(el('p', { class: 'err', role: 'alert' }, e.message));
    if (!(e instanceof Refused)) console.error('sign', e);
  } finally { btn.disabled = false; }
}

function dialog(title, ...kids) {
  const d = el('dialog', { 'aria-label': title }, el('h2', {}, title), ...kids);
  d.addEventListener('close', () => d.remove());
  document.body.append(d);
  d.showModal();
  return d;
}

function message(mark, title, ...kids) {
  topBar.hidden = bar.hidden = true;
  show(el('section', { class: 'card' }, el('div', { class: 'mark ' + mark[1], 'aria-hidden': 'true' }, mark[0]), el('h1', {}, title), ...kids));
  document.title = title;
}

// ── Who are you ────────────────────────────────────────────────────────────────

/** The code or passcode form. Calls done() with the opened document. */
function identity(info, done) {
  const err = el('div');
  const verify = (value, btn) => busy(btn, err, async () => {
    const d = await (await api('verify', { code: value })).json();
    session = d.session;
    done(d);
  });
  if (info.verify === 'passcode') {
    const input = el('input', { class: 'in', id: 'passcode', type: 'password', autocomplete: 'off', required: true });
    const go = el('button', { class: 'btn go' }, 'Open document');
    return el('form', { onsubmit: (e) => { e.preventDefault(); verify(input.value, go); } },
      el('label', { class: 'f', for: 'passcode' }, 'Passcode'), input, el('p', { class: 'dim' }, `${info.sender.name || info.sender.email} gave you this.`), err, el('div', { class: 'row' }, go));
  }
  const box = el('div');
  const send = async () => { await api('code'); ask(); };
  const start = el('button', { class: 'btn go', type: 'button', onclick: () => busy(start, err, send) }, 'Email me a code');
  box.append(el('p', { class: 'dim' }, `To open it, we'll send a 6-digit code to ${info.email_hint}.`), err, el('div', { class: 'row' }, start));
  function ask() {
    const input = el('input', { class: 'in code', id: 'code', inputmode: 'numeric', autocomplete: 'one-time-code', maxlength: '7', pattern: '[0-9 ]*', required: true });
    const go = el('button', { class: 'btn go' }, 'Continue');
    const again = el('button', { class: 'link', type: 'button', disabled: true }, 'Send a new code');
    let left = 30;
    const tick = () => { again.disabled = left > 0; again.textContent = left > 0 ? `Send a new code in ${left}s` : 'Send a new code'; if (left-- > 0 && again.isConnected !== false) setTimeout(tick, 1000); };
    again.addEventListener('click', () => busy(again, err, async () => { await api('code'); input.value = ''; input.focus(); left = 30; tick(); say('A new code was sent.'); }));
    input.addEventListener('input', () => { if (input.value.replace(/\D/g, '').length === 6) verify(input.value, go); });
    box.replaceChildren(el('form', { onsubmit: (e) => { e.preventDefault(); verify(input.value, go); } },
      el('label', { class: 'f', for: 'code' }, `Enter the code sent to ${info.email_hint}`), input, err, el('div', { class: 'row' }, go, again)));
    tick();
    input.focus();
  }
  return box;
}

let info = null;
async function start() {
  if (location.hash === '#check') return checkPage();
  link = takeLink();
  if (!link) return message(['?', 'idle'], 'Open the link from your email', el('p', { class: 'dim' }, 'This page opens a document someone sent you to sign. Use the button in the email.'), el('a', { class: 'btn', href: '#check', onclick: () => setTimeout(start) }, 'Check a signed PDF'));
  try { info = await (await api('open')).json(); } catch (e) {
    return message(['!', 'no'], 'This document can\u2019t be opened', el('p', {}, e.message), e.status === 0 || e.status >= 500 ? el('button', { class: 'btn go', onclick: start }, 'Try again') : null);
  }
  const from = info.sender.name || info.sender.email;
  document.title = info.title;
  const file = el('div', { class: 'doc-name' }, el('i', { 'aria-hidden': 'true' }), el('span', {}, info.title));
  const late = { waiting: ['It isn\u2019t your turn yet', `Someone else signs first. You'll get an email when it's your turn.`],
    declined: ['This document was declined', 'A signer declined, so it can\u2019t be signed.'], voided: ['This document was cancelled', `${from} cancelled it. You don't need to do anything.`],
    expired: ['This document expired', `Ask ${from} to send it again.`] }[info.state];
  if (late) return message(['\u2013', 'idle'], late[0], file, el('p', {}, late[1]), info.reason ? el('p', { class: 'quote' }, info.reason) : null);
  const title = info.state === 'sign' ? `${from} sent you a document to sign` : info.state === 'completed' ? 'Everyone has signed' : 'You have signed this document';
  show(el('section', { class: 'card' }, info.org ? el('p', { class: 'org' }, info.org) : null, el('h1', {}, title), file,
    info.message && info.state === 'sign' ? el('p', { class: 'quote' }, info.message) : null,
    info.expires_at && info.state === 'sign' ? el('p', { class: 'dim' }, `Please sign by ${when(info.expires_at)}.`) : null,
    identity(info, opened)));
}

// ── The document ───────────────────────────────────────────────────────────────

const NAMES = { signature: 'Sign here', initials: 'Initials', name: 'Full name', date: 'Date', title: 'Job title', company: 'Company', text: 'Type here', checkbox: 'Checkbox' };
const values = {};          // field id -> what will be sent
const adopted = {};         // 'signature' | 'initials' -> { png, words }
let nodes = {}, fullName = '';
const today = () => new Date().toLocaleDateString('en-US', { year: 'numeric', month: 'short', day: 'numeric' });
const labelOf = (f) => f.label || NAMES[f.kind];
const filled = (f) => f.kind === 'date' || (f.kind === 'checkbox' ? values[f.id] === true : values[f.id] != null);
const todo = () => doc.fields.filter((f) => f.required && !filled(f));

async function opened(d) {
  doc = d;
  fullName = fullName || d.name;
  doc.fields.sort((a, b) => a.page - b.page || a.y - b.y || a.x - b.x);
  for (const f of doc.fields) if (f.kind === 'name' && values[f.id] == null) values[f.id] = printable(fullName);
  await showDocument();
}

async function showDocument() {
  topBar.hidden = false;
  $('top-title').textContent = doc.title;
  $('top-sub').textContent = [doc.org, `From ${doc.sender.name || doc.sender.email}`].filter(Boolean).join(' \u00b7 ');
  const wrap = el('div', { class: 'pages' });
  show(el('p', { class: 'wait', role: 'status' }, 'Loading the document\u2026'));
  let bytes, pdf;
  try {
    bytes = await (await api('document', null, 'GET')).arrayBuffer();
    const copy = bytes.slice(0);
    const lib = await import('./pdf.mjs');
    lib.GlobalWorkerOptions.workerSrc = new URL('./pdf.worker.mjs', import.meta.url).href;
    pdf = await lib.getDocument({ data: copy, isEvalSupported: false, useSystemFonts: true, enableXfa: false }).promise;
  } catch (e) {
    console.error('sign: document not shown', e);
    return message(['!', 'no'], 'The document could not be shown', el('p', {}, e instanceof Refused ? e.message : 'Your browser could not draw this PDF. Try a newer browser.'), el('button', { class: 'btn go', onclick: showDocument }, 'Try again'));
  }
  const save = el('button', { class: 'link', type: 'button', onclick: () => {
    const a = el('a', { href: URL.createObjectURL(new Blob([bytes], { type: 'application/pdf' })), download: doc.title.replace(/[/\\:*?"<>|]/g, ' ') + (doc.state === 'completed' ? ' (signed)' : '') + '.pdf' });
    a.click(); setTimeout(() => URL.revokeObjectURL(a.href), 60000);
  } }, 'Download');
  $('top-acts').replaceChildren(save);
  nodes = {};
  const signing = doc.state === 'sign';
  const draw = new IntersectionObserver((seen) => { for (const s of seen) if (s.isIntersecting) { draw.unobserve(s.target); paint(pdf, s.target); } }, { rootMargin: '900px' });
  for (let i = 1; i <= pdf.numPages; i++) {
    // The server's own measure of the page is what fields are placed against.
    const [w, h] = doc.pages[i - 1] || await pdf.getPage(i).then((p) => { const v = p.getViewport({ scale: 1 }); return [v.width, v.height]; });
    const page = el('div', { class: 'page', role: 'group', 'aria-label': `Page ${i} of ${pdf.numPages}` }, el('canvas', { 'aria-hidden': 'true' }));
    page.dataset.n = i; page.dataset.w = w;
    page.style.aspectRatio = `${w} / ${h}`;
    if (signing) for (const f of doc.fields.filter((f) => f.page === i)) page.append(nodes[f.id] = fieldNode(f, w, h));
    wrap.append(page);
    draw.observe(page);
  }
  show(wrap);
  const fit = () => { for (const p of wrap.children) p.style.setProperty('--k', p.clientWidth / p.dataset.w); for (const f of doc.fields) if (nodes[f.id]) sizeText(f); };
  new ResizeObserver(fit).observe(wrap);
  fit();
  if (signing) {
    const no = el('button', { class: 'link', type: 'button', onclick: declineDialog }, 'Decline');
    $('top-acts').append(no);
    doc.fields.forEach(refresh);
    foot();
  } else {
    bar.hidden = true;
    $('top-sub').textContent = doc.state === 'completed' ? 'Signed by everyone' : 'You have signed. Waiting for the others.';
  }
}

async function paint(pdf, node) {
  try {
    const p = await pdf.getPage(+node.dataset.n);
    const wide = Math.min(2200, node.clientWidth * Math.min(3, Math.max(1.5, devicePixelRatio || 1)));
    const v = p.getViewport({ scale: wide / p.getViewport({ scale: 1 }).width });
    const c = node.querySelector('canvas');
    c.width = Math.round(v.width); c.height = Math.round(v.height);
    await p.render({ canvasContext: c.getContext('2d', { alpha: false }), viewport: v }).promise;
  } catch (e) { console.error('sign: page not drawn', node.dataset.n, e); node.append(el('p', { class: 'err' }, 'This page could not be drawn. Download the document to read it.')); }
}

const TICK = 'M3 12.5 9.2 18.5 21 5.5';
function fieldNode(f, w, h) {
  const n = el(f.kind === 'date' ? 'div' : 'button', { class: 'field', type: f.kind === 'date' ? null : 'button', onclick: f.kind === 'date' ? null : () => act(f) });
  const pc = (v, of) => (v / of * 100) + '%';
  Object.assign(n.style, { left: pc(f.x, w), top: pc(f.y, h), width: pc(f.w, w), height: pc(f.h, h) });
  return n;
}
function sizeText(f) {
  const n = nodes[f.id], k = parseFloat(n.parentNode.style.getPropertyValue('--k')) || 1;
  // As the finished document will draw it: up to 12 points, shrunk to fit.
  const base = Math.max(5, Math.min(12, f.h * 0.62)), words = n.textContent;
  const c = sizeText.c || (sizeText.c = document.createElement('canvas').getContext('2d'));
  c.font = '100px Inter, sans-serif';
  const fits = (f.w - 6) / Math.max(0.01, c.measureText(words).width / 100);
  n.style.fontSize = Math.max(4, Math.min(base, fits)) * k + 'px';
}
function refresh(f) {
  const n = nodes[f.id], v = values[f.id], done = filled(f);
  if (!n) return;
  n.className = 'field' + (f.kind === 'date' ? ' fixed' : '') + (done ? ' done' : '') + (f.required ? '' : ' opt') + (f.kind === 'checkbox' ? ' box' : '');
  const pic = typeof v === 'string' && v.startsWith('data:image/png') ? v : v && v.png;
  if (f.kind === 'checkbox') {
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg'), p = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    svg.setAttribute('viewBox', '0 0 24 24'); svg.setAttribute('aria-hidden', 'true');
    for (const [k, x] of Object.entries({ d: TICK, fill: 'none', stroke: 'currentColor', 'stroke-width': 3, 'stroke-linecap': 'round', 'stroke-linejoin': 'round' })) p.setAttribute(k, x);
    svg.append(p);
    n.replaceChildren(...(v === true ? [svg] : []));
    n.setAttribute('role', 'checkbox'); n.setAttribute('aria-checked', String(v === true));
  } else if (pic) n.replaceChildren(el('img', { src: pic, alt: '' }));
  else n.textContent = f.kind === 'date' ? today() : done ? v : labelOf(f);
  const state = f.kind === 'date' ? `, ${today()}, filled in for you` : done ? ', done. Change it' : f.required ? ', needed' : ', optional';
  n.setAttribute('aria-label', labelOf(f) + (f.kind === 'checkbox' ? (f.required ? ', needed' : '') : state));
  sizeText(f);
}
function put(f, v) { if (v == null || v === false) delete values[f.id]; else values[f.id] = v; refresh(f); foot(); }

/** What a tap on a field does. `next` moves on to the following one afterwards. */
function act(f, next) {
  const after = () => { if (next) goNext(); else nodes[f.id].focus(); };
  if (f.kind === 'checkbox') { put(f, values[f.id] === true ? null : true); return; }
  if (f.kind === 'signature' || f.kind === 'initials') {
    if (adopted[f.kind] && !values[f.id]) { put(f, adopted[f.kind]); after(); return; }
    signatureDialog(f, (png) => {
      const was = values[f.id];
      if (png) adopted[f.kind] = png;
      put(f, png);
      // Changing one changes the others that were the same.
      if (png && was) for (const g of doc.fields) if (g !== f && values[g.id] === was) put(g, png);
      after();
    });
    return;
  }
  const input = el('input', { class: 'in', id: 'value', maxlength: '500', autocomplete: { name: 'name', title: 'organization-title', company: 'organization' }[f.kind] || 'off' });
  const v = values[f.id];
  input.value = v ? v.text || v : '';
  const d = dialog(labelOf(f), el('form', { onsubmit: (e) => { e.preventDefault(); put(f, input.value.trim() ? printable(input.value.trim()) : null); d.close(); after(); } },
    el('label', { class: 'sr', for: 'value' }, labelOf(f)), input, el('div', { class: 'row' }, el('button', { class: 'btn go' }, 'Done'), el('button', { class: 'btn', type: 'button', onclick: () => d.close() }, 'Cancel'))));
  input.focus();
}

function goNext() {
  const f = todo()[0];
  for (const n of Object.values(nodes)) n.classList.remove('now');
  if (!f) { finishDialog(); return; }
  const n = nodes[f.id];
  n.classList.add('now');
  n.scrollIntoView({ block: 'center', behavior: matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth' });
  n.focus({ preventScroll: true });
  if (f.kind !== 'checkbox') act(f, false);
  say(`${labelOf(f)}, page ${f.page}`);
}
function foot() {
  const left = todo().length, need = doc.fields.filter((f) => f.required && f.kind !== 'date').length;
  bar.hidden = false;
  bar.replaceChildren(el('div', { class: 'left', role: 'status' }, el('b', {}, left ? `${need - left} of ${need} done` : 'Ready to finish'), el('span', {}, left ? 'Fill in the yellow boxes' : 'Check it over, then finish')),
    left ? el('button', { class: 'btn go', type: 'button', onclick: goNext }, need - left ? 'Next' : 'Start') : el('button', { class: 'btn go', type: 'button', onclick: finishDialog }, 'Finish'));
}

// ── Signature ──────────────────────────────────────────────────────────────────

const FACES = ['Caveat', 'Dancing Script', 'Homemade Apple'];
const INK = '#14235c';
const canvasOf = (w, h) => { const c = document.createElement('canvas'); c.width = w; c.height = h; return c; };

/** Cut a drawing down to its ink. Null when there is none. */
function trim(c) {
  const g = c.getContext('2d', { willReadFrequently: true }), { data } = g.getImageData(0, 0, c.width, c.height);
  let x0 = c.width, y0 = c.height, x1 = -1, y1 = -1;
  for (let y = 0; y < c.height; y++) for (let x = 0; x < c.width; x++) if (data[(y * c.width + x) * 4 + 3] > 24) { if (x < x0) x0 = x; if (x > x1) x1 = x; if (y < y0) y0 = y; if (y > y1) y1 = y; }
  if (x1 < 0 || (x1 - x0) * (y1 - y0) < 60) return null;
  const pad = 6, w = x1 - x0 + 1, h = y1 - y0 + 1, k = Math.min(1, 1100 / w, 400 / h);
  const out = canvasOf(Math.ceil(w * k) + pad * 2, Math.ceil(h * k) + pad * 2);
  out.getContext('2d').drawImage(c, x0, y0, w, h, pad, pad, w * k, h * k);
  return out.toDataURL('image/png');
}
function written(words, face, px, color) {
  const c = canvasOf(10, 10), font = `${px}px "${face}", cursive`;
  let g = c.getContext('2d'); g.font = font;
  c.width = Math.min(2300, Math.ceil(g.measureText(words).width) + px * 2); c.height = px * 3;
  g = c.getContext('2d', { willReadFrequently: true }); g.font = font; g.fillStyle = color; g.textBaseline = 'middle'; g.fillText(words, px, px * 1.5);
  return trim(c);
}
/** Words the finished document's font has no letters for travel with a picture of them. */
function printable(t) {
  if (!/[^\u0000-\u024f\u0300-\u052f\u1e00-\u1fff\u2000-\u206f\u20a0-\u20bf\u2100-\u214f]/.test(t)) return t;
  return { text: t, png: written(t, 'sans-serif', 48, '#171c29') };
}

function signatureDialog(f, done) {
  const initials = f.kind === 'initials', what = initials ? 'initials' : 'signature', name = (doc.name || '').trim();
  const words0 = initials ? name.split(/\s+/).map((w) => [...w][0] || '').join('').toUpperCase() : name;
  const err = el('div'), body = el('div');
  let make = () => null;
  const tabs = ['Draw', 'Type', 'Upload'].map((t) => el('button', { type: 'button', role: 'tab', onclick: () => pick(t) }, t));
  const go = el('button', { class: 'btn go', type: 'button', onclick: () => busy(go, err, async () => {
    const png = await make();
    if (!png) throw new Refused(`Add your ${what} first.`);
    d.close(); done(png);
  }) }, `Use this ${what}`);
  const clear = values[f.id] ? el('button', { class: 'btn', type: 'button', onclick: () => { d.close(); done(null); } }, 'Remove') : null;
  const d = dialog(`Your ${what}`, el('div', { class: 'tabs', role: 'tablist' }, tabs), body, err, el('div', { class: 'row' }, go, clear, el('button', { class: 'btn', type: 'button', onclick: () => d.close() }, 'Cancel')));
  function pick(t) {
    tabs.forEach((b) => b.setAttribute('aria-selected', String(b.textContent === t)));
    err.replaceChildren();
    ({ Draw: drawing, Type: typing, Upload: uploading })[t]();
  }
  function drawing() {
    const c = el('canvas', { 'aria-label': `Draw your ${what}` }), hint = el('span', { class: 'hint' }, 'Draw with your finger or mouse');
    body.replaceChildren(el('div', { class: 'pad' }, c, hint), el('button', { class: 'link', type: 'button', onclick: () => drawing() }, 'Clear'));
    const k = Math.max(2, devicePixelRatio || 1), box = c.getBoundingClientRect();
    c.width = box.width * k; c.height = box.height * k;
    const g = c.getContext('2d', { willReadFrequently: true });
    Object.assign(g, { strokeStyle: INK, fillStyle: INK, lineCap: 'round', lineJoin: 'round', lineWidth: 2.6 * k });
    let last = null, mid = null;
    const at = (e) => { const r = c.getBoundingClientRect(); return { x: (e.clientX - r.left) * k, y: (e.clientY - r.top) * k }; };
    c.addEventListener('pointerdown', (e) => { e.preventDefault(); c.setPointerCapture(e.pointerId); hint.hidden = true; last = mid = at(e); g.beginPath(); g.arc(last.x, last.y, 1.4 * k, 0, 7); g.fill(); });
    c.addEventListener('pointermove', (e) => {
      if (!last) return;
      for (const ev of e.getCoalescedEvents?.().length ? e.getCoalescedEvents() : [e]) {
        const p = at(ev), m = { x: (last.x + p.x) / 2, y: (last.y + p.y) / 2 };
        g.beginPath(); g.moveTo(mid.x, mid.y); g.quadraticCurveTo(last.x, last.y, m.x, m.y); g.stroke();
        last = p; mid = m;
      }
    });
    for (const t of ['pointerup', 'pointercancel']) c.addEventListener(t, () => { last = null; });
    make = () => trim(c);
  }
  function typing() {
    let face = FACES[0];
    const input = el('input', { class: 'in', id: 'typed', maxlength: '80', autocomplete: initials ? 'off' : 'name' });
    input.value = words0;
    const list = el('div', { class: 'styles', role: 'radiogroup', 'aria-label': 'Style' });
    const paintList = () => list.replaceChildren(...FACES.map((x) => { const b = el('button', { type: 'button', role: 'radio', 'aria-checked': String(x === face), 'aria-label': x, onclick: () => { face = x; paintList(); } }, input.value || ' '); b.style.fontFamily = `"${x}", cursive`; return b; }));
    input.addEventListener('input', paintList);
    paintList();
    body.replaceChildren(el('label', { class: 'f', for: 'typed' }, initials ? 'Your initials' : 'Your name'), input, list);
    make = async () => { const w = input.value.trim(); if (!w) return null; await document.fonts.load(`80px "${face}"`, w); return written(w, face, 110, INK); };
  }
  function uploading() {
    let png = null;
    const drop = el('div', { class: 'drop' });
    const file = el('input', { type: 'file', accept: 'image/*', id: 'pic', class: 'sr', onchange: async () => {
      if (!file.files[0]) return;
      err.replaceChildren();
      try {
        const b = await createImageBitmap(file.files[0]), k = Math.min(1, 1600 / Math.max(b.width, b.height)), c = canvasOf(Math.round(b.width * k), Math.round(b.height * k));
        const g = c.getContext('2d', { willReadFrequently: true }); g.drawImage(b, 0, 0, c.width, c.height);
        // Paper becomes clear, ink stays: a photo of a signature sits on the line.
        const im = g.getImageData(0, 0, c.width, c.height), px = im.data;
        for (let i = 0; i < px.length; i += 4) { const l = Math.min(px[i], px[i + 1], px[i + 2]); px[i + 3] = Math.min(px[i + 3], l > 175 ? 0 : l > 120 ? Math.round((175 - l) / 55 * 255) : 255); }
        g.putImageData(im, 0, 0);
        png = trim(c);
        if (!png) throw new Error('blank');
        drop.replaceChildren(el('img', { src: png, alt: `Your ${what}` }), choose);
      } catch { err.replaceChildren(el('p', { class: 'err', role: 'alert' }, 'That picture has no signature on light paper that we can read. Try another.')); }
    } });
    const choose = el('label', { class: 'btn', for: 'pic', tabindex: '0', onkeydown: (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); file.click(); } } }, 'Choose a picture');
    drop.append(el('p', { class: 'dim' }, `A photo of your ${what} on white paper works.`), choose);
    body.replaceChildren(file, drop);
    make = () => png;
  }
  pick('Draw');
}

// ── Finish ─────────────────────────────────────────────────────────────────────

function finishDialog() {
  const err = el('div');
  const name = el('input', { class: 'in', id: 'full', autocomplete: 'name', maxlength: '120', required: true });
  name.value = fullName;
  const agree = el('input', { type: 'checkbox', required: true });
  const go = el('button', { class: 'btn go' }, 'Sign and finish');
  const send = async () => {
    fullName = name.value.trim();
    const out = {};
    for (const f of doc.fields) if (f.kind !== 'date' && values[f.id] != null) out[f.id] = values[f.id];
    return (await api('submit', { name: fullName, consent: agree.checked, sha256: doc.sha256, tz_minutes: -new Date().getTimezoneOffset(), values: out })).json();
  };
  const d = dialog('Finish signing', el('form', { onsubmit: (e) => {
    e.preventDefault();
    busy(go, err, async () => {
      let r;
      try { r = await send(); } catch (x) {
        if (x.code !== 'session_ended') throw x;
        d.close();
        return again(finishDialog);
      }
      d.close();
      thanks(r);
    });
  } }, el('label', { class: 'f', for: 'full' }, 'Your full name'), name, el('p', { class: 'dim' }, `Signing as ${doc.email}`), el('label', { class: 'agree' }, agree, el('span', {}, doc.consent)), err,
  el('div', { class: 'row' }, go, el('button', { class: 'btn', type: 'button', onclick: () => d.close() }, 'Go back'))));
}

/** The hour ran out: prove who you are again and carry on with everything kept. */
function again(then) {
  const d = dialog('Confirm it\u2019s still you', el('p', { class: 'dim' }, 'An hour has passed. What you filled in is still here.'), identity(info, (x) => { doc.sha256 = x.sha256; d.close(); then(); }));
}

function thanks(r) {
  try { sessionStorage.removeItem('amux-sign'); } catch { /* nothing was kept */ }
  message(['\u2713', ''], 'You\u2019re done', el('p', {}, `You signed \u201c${doc.title}\u201d.`),
    el('p', { class: 'dim' }, r.mailed ? (r.everyone ? `Everyone has signed. The signed PDF is on its way to ${doc.email}.` : `When everyone has signed, the signed PDF will be emailed to ${doc.email}.`)
      : 'Open the same link later to download the signed PDF, once everyone has signed.'), el('p', { class: 'dim' }, 'You can close this page.'));
}

function declineDialog() {
  const err = el('div'), why = el('textarea', { class: 'in', id: 'why', maxlength: '1000', required: true });
  const go = el('button', { class: 'btn bad' }, 'Decline to sign');
  const d = dialog('Decline to sign?', el('form', { onsubmit: (e) => {
    e.preventDefault();
    busy(go, err, async () => {
      try { await api('decline', { reason: why.value }); } catch (x) { if (x.code !== 'session_ended') throw x; d.close(); return again(declineDialog); }
      d.close();
      message(['\u2013', 'idle'], 'You declined to sign', el('p', {}, `${doc.sender.name || doc.sender.email} has been told, with your reason.`));
    });
  } }, el('p', {}, 'Nobody will be able to sign this document after you decline.'), el('label', { class: 'f', for: 'why' }, 'Why? The sender will see this.'), why, err,
  el('div', { class: 'row' }, go, el('button', { class: 'btn', type: 'button', onclick: () => d.close() }, 'Go back'))));
  why.focus();
}

// ── Check a copy ───────────────────────────────────────────────────────────────

function checkPage() {
  topBar.hidden = bar.hidden = true;
  const out = el('div', { role: 'status' });
  const file = el('input', { type: 'file', accept: 'application/pdf,.pdf', class: 'in', id: 'copy', onchange: async () => {
    const f = file.files[0];
    if (!f) return;
    out.replaceChildren(el('p', { class: 'dim' }, 'Checking\u2026'));
    try {
      const sum = [...new Uint8Array(await crypto.subtle.digest('SHA-256', await f.arrayBuffer()))].map((b) => b.toString(16).padStart(2, '0')).join('');
      const r = await (await api('check', { sha256: sum })).json();
      out.replaceChildren(...(r.genuine
        ? [el('p', {}, el('b', {}, 'This is the signed document, unchanged.')), el('dl', { class: 'facts' }, el('dt', {}, 'Completed'), el('dd', {}, new Date(r.completed_at * 1000).toLocaleString()), el('dt', {}, 'Signers'), el('dd', {}, String(r.signers)), el('dt', {}, 'Document'), el('dd', {}, r.id))]
        : [el('p', { class: 'err' }, 'This file does not match any document completed here. It may have been changed, or signed somewhere else.')]));
    } catch (e) { out.replaceChildren(el('p', { class: 'err' }, e.message)); }
  } });
  show(el('section', { class: 'card' }, el('h1', {}, 'Check a signed PDF'), el('p', { class: 'dim' }, 'Find out whether a copy is exactly what was signed. The file stays on this device.'), el('label', { class: 'f', for: 'copy' }, 'Signed PDF'), file, out));
  document.title = 'Check a signed PDF';
}

addEventListener('beforeunload', (e) => { if (doc && doc.state === 'sign' && !bar.hidden && Object.keys(values).length > doc.fields.filter((f) => f.kind === 'name').length) e.preventDefault(); });
addEventListener('hashchange', () => { if (location.hash.length > 1) { session = ''; doc = null; start(); } });
start();
