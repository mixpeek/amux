// Runs in every page Studio publishes: pages by #/name, lists from tables, and
// forms. Inside amux the page has window.amux; at its public address it has its API.
(() => {
  const $ = (s, r = document) => [...r.querySelectorAll(s)];
  const pages = $('[data-page]'), top = document.querySelector('header.top');
  const show = (slug, scroll) => {
    const on = pages.find(p => p.dataset.page === slug) || pages[0];
    if (!on) return;
    pages.forEach(p => { p.hidden = p !== on; });
    $('.top nav a[href^="#/"]').forEach(a => { if (a.getAttribute('href') === '#/' + on.dataset.page) a.setAttribute('aria-current', 'page'); else a.removeAttribute('aria-current'); });
    if (top) top.classList.remove('open');
    if (scroll) window.scrollTo(0, 0);
  };
  const go = (hash, scroll) => {
    if (hash.startsWith('#/')) return show(decodeURIComponent(hash.slice(2)), scroll);
    const el = hash.length > 1 && document.getElementById(decodeURIComponent(hash.slice(1)));
    const page = el && el.closest('[data-page]');
    if (page && page.hidden) show(page.dataset.page);
    if (el) el.scrollIntoView(); else if (scroll) window.scrollTo(0, 0);
  };
  document.addEventListener('click', e => {
    if (e.target.closest('.menu')) return top.classList.toggle('open');
    const a = e.target.closest('a[href^="#"]');
    if (!a || e.metaKey || e.ctrlKey || e.shiftKey) return;
    e.preventDefault();
    const h = a.getAttribute('href');
    // A page inside amux has no address of its own to change.
    if (!window.amux) history.pushState(null, '', h);
    go(h, true);
  });
  if (!window.amux) addEventListener('popstate', () => go(location.hash || '#/', true));
  go(window.amux ? '#/' : location.hash || '#/', false);

  const api = async (id, init) => {
    const r = await fetch('api/studio/' + id, init), d = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(r.status === 429 ? 'Too many tries. Wait a minute and try again.' : 'That did not work. Try again.');
    return d;
  };
  const link = u => /^(https?:|mailto:|tel:|#|\/)/i.test(u || '') ? u : '';
  const el = (tag, cls, text) => { const n = document.createElement(tag); if (cls) n.className = cls; if (text !== undefined) n.textContent = text; return n; };
  const fill = async box => {
    let rows;
    try { rows = window.amux ? (await window.amux.sql(box.dataset.sql)).rows : (await api(box.dataset.rows)).data; }
    catch (e) { box.replaceChildren(el('p', '', 'This list could not be loaded.')); console.warn('studio list', e.message); return; }
    box.replaceChildren(...(rows.length ? rows.map(r => {
      const to = link(r.link), c = el(to ? 'a' : 'div', 'card');
      if (to) c.href = to;
      if (/^(https?:|data:image\/)/i.test(r.image || '')) { const i = el('img', 'pic'); i.src = r.image; i.alt = r.title || ''; i.loading = 'lazy'; c.append(i); }
      const t = el('div', 'card-top');
      if (r.title != null) t.append(el('h3', '', String(r.title)));
      if (r.note != null) t.append(el('b', '', String(r.note)));
      if (t.childNodes.length) c.append(t);
      if (r.text != null) c.append(el('p', '', String(r.text)));
      return c;
    }) : [el('p', '', box.dataset.empty)]));
  };
  const lists = $('[data-rows]');
  lists.forEach(fill);
  if (window.amux) window.amux.on('change', () => lists.forEach(fill));

  document.addEventListener('submit', async e => {
    const f = e.target.closest('form[data-form]');
    if (!f) return;
    e.preventDefault();
    const note = f.querySelector('.note'), b = f.querySelector('button'), body = Object.fromEntries(new FormData(f));
    b.disabled = true; note.textContent = '';
    try {
      const d = window.amux ? await window.amux.sql(f.dataset.sql, body)
        : await api(f.dataset.form, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
      if (d.changes === 0) throw new Error('Fill in the required fields.');
      f.reset(); note.textContent = f.dataset.thanks; if (window.amux) lists.forEach(fill);
    } catch (x) { note.textContent = x.message; }
    b.disabled = false;
  });
})();
