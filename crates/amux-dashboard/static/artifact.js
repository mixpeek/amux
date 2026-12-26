// What a person can make in amux, and how each kind is shown anywhere: the
// dashboard's tabs, a chat answer, or inside an app (docs/design/artifact-embeds.md).
//
// The table below is the only list of kinds. The server reads this same text
// (api/artifact_address.rs), so it stays plain JSON between the two marks. A new
// Craft format goes in one `ext` list. `quiet` formats have a kind but are too
// common to list in the Artifacts tab. `view` is how the thing is drawn; `render`
// means the server draws a picture of it, and the icon stays when it cannot.
window.AMUX_ARTIFACT_KINDS = /*kinds*/{
  "deck": {"label": "Slides", "icon": "presentation", "view": "render", "ext": ["pptx", "ppt", "key", "pptm", "ppsx", "potx", "pps", "pot", "odp"]},
  "pdf": {"label": "PDF", "icon": "file-text", "view": "pdf", "ext": ["pdf"]},
  "page": {"label": "Web page", "icon": "globe", "view": "page", "ext": ["html", "htm"]},
  "doc": {"label": "Document", "icon": "notebook-pen", "view": "render", "ext": ["docx", "doc", "docm", "dotx", "odt", "rtf", "pages"]},
  "sheet": {"label": "Spreadsheet", "icon": "table-2", "view": "render", "ext": ["xlsx", "xls", "xlsm", "xlsb", "ods", "numbers"], "quiet": ["csv", "tsv"]},
  "image": {"label": "Image", "icon": "image", "view": "image", "ext": ["png", "jpg", "jpeg", "gif", "svg", "webp", "avif"], "quiet": ["bmp"]},
  "photo": {"label": "Image", "icon": "image", "view": "render", "ext": [], "quiet": ["heic", "heif", "tif", "tiff"]},
  "video": {"label": "Video", "icon": "film", "view": "video", "ext": ["mp4", "mov", "webm", "m4v"]},
  "audio": {"label": "Audio", "icon": "music", "view": "audio", "ext": ["wav", "mp3", "m4a", "flac", "ogg", "opus", "aac"]},
  "project": {"label": "Project", "icon": "layers", "view": "render", "ext": [
    "figcraft", "fig", "sketch", "xd", "vectorcraft", "ai", "designcraft", "idml", "indd", "anicraft", "fla",
    "ecproj", "ecprojx", "effectcraft", "lottie", "fcproj", "filmcraft", "deckcraft", "wordcraft", "gridcraft", "pdfcraft",
    "pcraft", "photocraft", "psd", "psb", "lightcraft", "dng", "cadcraft", "dxf", "dwg", "scraft", "scraftz", "soundcraft",
    "loopproj", "loopcraft", "mcraft", "materialcraft", "mcmat", "tcraft", "texturecraft", "excalidraw", "blend"]},
  "text": {"label": "Text", "icon": "file-text", "view": "text", "ext": [], "quiet": ["md", "txt"]},
  "archive": {"label": "File", "icon": "archive", "view": "none", "ext": [], "quiet": ["zip", "dmg", "epub"]},
  "signature": {"label": "Signature", "icon": "signature", "view": "pdf", "app": "signatures"},
  "booking": {"label": "Booking page", "icon": "calendar", "view": "facts", "app": "scheduling"},
  "chart": {"label": "Chart", "icon": "chart-column", "view": "chart", "app": "analytics"}
}/*end*/;
(function () {
  'use strict';
  const KINDS = window.AMUX_ARTIFACT_KINDS, BY_EXT = {};
  for (const [kind, k] of Object.entries(KINDS)) for (const e of (k.ext || []).concat(k.quiet || [])) BY_EXT[e] = kind;
  const extOf = p => { const m = /[^/]\.([a-z0-9]{1,16})$/i.exec(String(p || '')); return m ? m[1].toLowerCase() : ''; };
  const kindOf = p => BY_EXT[extOf(p)] || '';
  const esc = s => String(s == null ? '' : s).replace(/[&<>"']/g, c => '&#' + c.charCodeAt(0) + ';');

  // Where amux serves a file's bytes, or a picture of it, by its path.
  function fileSrc(path) {
    const v = (KINDS[kindOf(path)] || {}).view, q = '?path=' + encodeURIComponent(path);
    if (v === 'render') return '/api/file/preview-image' + q;
    // By its own path, so what the page links to beside it still loads.
    if (v === 'page') return '/api/file/raw-path' + String(path).split('/').map(encodeURIComponent).join('/');
    return v && v !== 'none' ? '/api/file/raw' + q : '';
  }

  // The host says where things come from. The dashboard asks amux; an app's page
  // asks its host, which answers only for what that app may show.
  //   get(address) -> description   src(url) -> url to load   icon(name) -> html
  //   pdfjs() -> the pdf.js library   open(description): go to the app that owns it
  const env = { get: () => Promise.reject(new Error('nothing to ask')), src: u => u, icon: () => '', pdfjs: null, open: null };
  const configure = o => Object.assign(env, o);

  // The small preview, as HTML, for grids that build their cards as text. PDFs
  // are drawn later by watch(). A page is a still picture: no script, no origin.
  const src = d => esc(env.src(d.src)), PDF_MAX = 25 * 1024 * 1024;
  function thumbHtml(d) {
    const k = KINDS[d.kind] || {}, icon = '<span class="art-ico" aria-hidden="true">' + env.icon(k.icon || 'file-text') + '</span><span class="art-ext">' + esc((d.ext || k.label || '').toUpperCase()) + '</span>';
    if (!d.src || (k.view === 'pdf' && d.size > PDF_MAX)) return icon;
    if (k.view === 'image') return icon + '<img loading="lazy" decoding="async" alt="" src="' + src(d) + '" onerror="this.remove()">';
    if (k.view === 'video') return icon + '<video preload="metadata" muted playsinline tabindex="-1" aria-hidden="true" src="' + src(d) + '#t=0.1"></video>';
    if (k.view === 'page') return icon + '<iframe class="art-frame" sandbox="" loading="lazy" tabindex="-1" aria-hidden="true" referrerpolicy="no-referrer" title="" ' + (d.html != null ? 'srcdoc="' + esc(d.html) + '"' : 'src="' + src(d) + '"') + '></iframe>';
    if (k.view === 'pdf') return icon + '<canvas class="art-pdf" data-src="' + src(d) + '" hidden></canvas>';
    return icon;
  }

  // First pages of PDFs, only for cards on screen and two at a time. One that
  // cannot be drawn keeps its icon.
  let seen = null, queue = [], busy = 0, fails = 0;
  async function drawPage(canvas, url, n, width) {
    const lib = await env.pdfjs(), doc = await lib.getDocument({ url, disableAutoFetch: true }).promise;
    try {
      const page = await doc.getPage(n), dpr = Math.min(window.devicePixelRatio || 1, 2), v = page.getViewport({ scale: width / page.getViewport({ scale: 1 }).width * dpr });
      canvas.width = Math.ceil(v.width); canvas.height = Math.ceil(v.height);
      await page.render({ canvasContext: canvas.getContext('2d'), viewport: v }).promise;
      canvas.hidden = false;
      return doc.numPages;
    } finally { doc.destroy(); }
  }
  function pump() {
    while (busy < 2 && queue.length) {
      const c = queue.shift();
      if (!c.isConnected) continue;
      busy++;
      drawPage(c, c.dataset.src, 1, c.parentElement.clientWidth || 240)
        .catch(e => { if (!fails++) console.info('[artifacts] verdict=pdf_thumb_icon_kept', String(e && e.message || e)); })
        .finally(() => { busy--; pump(); });
    }
  }
  function watch(root) {
    if (!env.pdfjs || !('IntersectionObserver' in window)) return;
    if (!seen) seen = new IntersectionObserver(list => {
      for (const e of list) if (e.isIntersecting) { seen.unobserve(e.target); queue.push(e.target.querySelector('canvas.art-pdf')); }
      queue = queue.filter(Boolean);
      pump();
    }, { rootMargin: '200px' });
    // The canvas is hidden until drawn, so its box is what is watched.
    root.querySelectorAll('canvas.art-pdf[hidden]').forEach(c => seen.observe(c.parentElement));
  }

  // ── One artifact in a page of your own ──────────────────────────────────
  const CSS = '.amux-art{font:inherit;color:var(--text,inherit);min-width:0}.amux-art *{box-sizing:border-box}'
    + '.amux-art-box{border:1px solid var(--border,currentColor);border-radius:var(--radius-lg,8px);overflow:hidden}'
    + '.amux-art .art-thumb{position:relative;aspect-ratio:4/3;overflow:hidden;display:flex;flex-direction:column;align-items:center;justify-content:center}'
    + '.amux-art .art-thumb img,.amux-art .art-thumb video{position:absolute;inset:0;width:100%;height:100%;object-fit:cover}'
    + '.amux-art .art-thumb canvas{position:absolute;top:0;left:0;width:100%}.amux-art canvas[hidden]{display:none}'
    + '.amux-art .art-frame{position:absolute;top:0;left:0;width:400%;height:400%;transform:scale(.25);transform-origin:0 0;border:0;pointer-events:none}'
    + '.amux-art-foot{display:flex;gap:8px;align-items:center;padding:8px 10px}.amux-art-name{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-weight:600}'
    + '.amux-art-sub{opacity:.7;font-size:.85em}.amux-art-body img,.amux-art-body video,.amux-art-body canvas{display:block;max-width:100%;margin:0 auto}'
    + '.amux-art-body canvas{width:100%}.amux-art-body audio{width:100%;padding:10px}.amux-art-body iframe{display:block;width:100%;height:70vh;border:0}'
    + '.amux-art-body pre{margin:0;padding:12px;white-space:pre-wrap;overflow-wrap:anywhere;max-height:70vh;overflow:auto}'
    + '.amux-art-facts{display:grid;grid-template-columns:auto 1fr;gap:6px 14px;margin:0;padding:12px}.amux-art-facts dt{opacity:.7}.amux-art-facts dd{margin:0;overflow-wrap:anywhere}'
    + '.amux-art-note{padding:12px;opacity:.8}.amux-art-chart{display:block;width:100%;height:auto}.amux-art-open{min-height:44px;display:inline-flex;align-items:center}';
  function style() {
    if (document.getElementById('amux-art-css')) return;
    const s = document.createElement('style');
    s.id = 'amux-art-css'; s.textContent = CSS; document.head.appendChild(s);
  }
  const el = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; };
  const facts = d => { const dl = el('dl', 'amux-art-facts'); for (const [k, v] of d.facts || []) dl.append(el('dt', '', k), el('dd', '', v)); return dl; };
  // Lines over time, one shade each. The numbers are in the facts under it.
  function lines(series) {
    const NS = 'http://www.w3.org/2000/svg', svg = document.createElementNS(NS, 'svg'), top = Math.max(1, ...series.flatMap(s => s.data));
    svg.setAttribute('viewBox', '0 0 600 200'); svg.setAttribute('class', 'amux-art-chart'); svg.setAttribute('role', 'img'); svg.setAttribute('aria-label', 'Chart: ' + series.map(s => s.name).join(', '));
    series.slice(0, 4).forEach((s, i) => {
      const p = document.createElementNS(NS, 'polyline'), n = Math.max(1, s.data.length - 1);
      p.setAttribute('points', s.data.map((v, x) => (10 + 580 * x / n) + ',' + (190 - 180 * v / top)).join(' '));
      p.setAttribute('fill', 'none'); p.setAttribute('stroke', 'currentColor'); p.setAttribute('stroke-width', '2.5'); p.setAttribute('stroke-opacity', String(1 - i * 0.22));
      svg.append(p);
    });
    return svg;
  }
  async function pdf(box, d, alive) {
    const url = env.src(d.src), lib = await env.pdfjs(), doc = await lib.getDocument({ url }).promise, MAX = 20;
    try {
      for (let n = 1; n <= Math.min(doc.numPages, MAX) && alive(); n++) {
        const page = await doc.getPage(n), c = el('canvas'), dpr = Math.min(window.devicePixelRatio || 1, 2);
        const v = page.getViewport({ scale: (box.clientWidth || 600) / page.getViewport({ scale: 1 }).width * dpr });
        c.width = Math.ceil(v.width); c.height = Math.ceil(v.height); box.append(c);
        await page.render({ canvasContext: c.getContext('2d'), viewport: v }).promise;
      }
      if (doc.numPages > MAX) box.append(el('p', 'amux-art-note', 'The first ' + MAX + ' of ' + doc.numPages + ' pages. Open it to see the rest.'));
    } finally { doc.destroy(); }
  }
  async function draw(box, d, alive) {
    const view = (KINDS[d.kind] || {}).view, none = why => box.append(el('p', 'amux-art-note', why));
    if (d.too_large) none('This file is too large to show here.');
    else if (['video', 'audio', 'page', 'text'].includes(view) && !d.src && d.html == null) none('There is no preview for this kind of file.');
    else if (view === 'image' || view === 'render') {
      const i = el('img'); i.alt = d.name;
      i.onerror = () => { i.remove(); none('There is no preview for this kind of file.'); };
      if (d.src) { i.src = env.src(d.src); box.append(i); } else none('There is no preview for this kind of file.');
    } else if (view === 'video' || view === 'audio') { const m = el(view); m.controls = true; m.preload = 'metadata'; m.playsInline = true; m.src = env.src(d.src); box.append(m); }
    else if (view === 'page') { const f = el('iframe'); f.setAttribute('sandbox', 'allow-scripts'); f.referrerPolicy = 'no-referrer'; f.title = d.name; if (d.html != null) f.srcdoc = d.html; else f.src = env.src(d.src); box.append(f); }
    else if (view === 'text') { const r = await fetch(env.src(d.src)); if (!r.ok) throw new Error('the file could not be read (HTTP ' + r.status + ')'); if (alive()) box.append(el('pre', '', (await r.text()).slice(0, 200000))); }
    else if (view === 'pdf' && d.src) await pdf(box, d, alive);
    else if (view === 'chart' && (d.series || []).length) box.append(lines(d.series));
    else if (!(d.facts || []).length) none('There is no preview for this kind of file.');
    if ((d.facts || []).length && alive()) box.append(facts(d));
  }
  // mount(element, address, { mode: 'card' | 'view' }) -> { ready, destroy }.
  // `ready` settles when it is drawn, with the description, or null when it
  // could not be shown; the reason is then on the screen.
  function mount(root, address, o) {
    style();
    let on = true, made = null;
    const mode = (o && o.mode) === 'card' ? 'card' : 'view', wrap = el('div', 'amux-art'), box = el('div', 'amux-art-box');
    wrap.dataset.address = address; box.append(el('p', 'amux-art-note', 'Loading…')); wrap.append(box); root.replaceChildren(wrap);
    const alive = () => on && wrap.isConnected;
    const ready = (async () => {
      try {
        const d = made = await env.get(address);
        if (d.path && !d.src) d.src = fileSrc(d.path);
        if (!alive()) return null;
        const body = el('div', mode === 'card' ? 'art-thumb' : 'amux-art-body'), foot = el('div', 'amux-art-foot'), name = el('div', 'amux-art-name', d.name);
        if (d.sub) name.append(el('div', 'amux-art-sub', d.sub));
        foot.append(name);
        if (env.open) { const b = el('button', 'btn amux-art-open', 'Open'); b.type = 'button'; b.setAttribute('aria-label', 'Open ' + d.name); b.onclick = () => env.open(d); foot.append(b); }
        else if (d.href) { const a = el('a', 'amux-art-open', 'Open'); a.href = d.href; a.target = '_blank'; a.rel = 'noopener'; a.setAttribute('aria-label', 'Open ' + d.name); foot.append(a); }
        box.replaceChildren(body, foot);
        if (mode === 'card') { body.innerHTML = thumbHtml(d); watch(box); } else await draw(body, d, alive);
        return d;
      } catch (e) {
        console.warn('[artifacts] verdict=artifact_not_shown', address, e);
        if (alive()) box.replaceChildren(el('p', 'amux-art-note', 'This could not be shown: ' + (e && e.message || e)));
        return null;
      }
    })();
    return { ready, destroy() { on = false; if (made && made.free) made.free(); wrap.remove(); } };
  }
  window.AmuxArtifact = { KINDS, kindOf, fileSrc, configure, thumbHtml, watch, mount };
})();
