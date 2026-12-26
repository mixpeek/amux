// Runs only in Studio's canvas: picks sections, edits text in place, and tells
// the editor (apps-studio.js) what the person did. It changes nothing itself.
(() => {
  const say = (op, d) => parent.postMessage(Object.assign({ studio: 1, op }, d), '*');
  const bar = document.createElement('div');
  bar.className = 'st-bar'; bar.hidden = true;
  let on = null;
  const place = () => {
    if (!on || !on.isConnected) { bar.hidden = true; return; }
    const r = on.getBoundingClientRect(), own = !on.dataset.sid.startsWith('_');
    bar.hidden = false;
    bar.querySelectorAll('[data-own]').forEach(b => { b.hidden = !own; });
    bar.style.top = Math.max(6, Math.min(r.top + 6, innerHeight - 50)) + 'px';
  };
  const pick = (sid, quiet) => {
    document.querySelectorAll('.st-on').forEach(e => e.classList.remove('st-on'));
    on = sid ? document.querySelector('[data-sid="' + sid + '"]') : null;
    if (on) on.classList.add('st-on');
    place();
    if (!quiet) say('select', { sid });
  };
  bar.innerHTML = [['up', 'Move up', '\u2191', 1], ['down', 'Move down', '\u2193', 1], ['copy', 'Duplicate', 'Duplicate', 1], ['add', 'Add a section below', 'Add below', 0], ['remove', 'Delete', 'Delete', 1]]
    .map(([a, l, t, own]) => '<button type="button" data-do="' + a + '" aria-label="' + l + '"' + (own ? ' data-own' : '') + '>' + t + '</button>').join('');
  document.body.append(bar);
  bar.addEventListener('click', e => { const b = e.target.closest('[data-do]'); e.stopPropagation(); if (b && on) say('do', { what: b.dataset.do, sid: on.dataset.sid }); });
  document.addEventListener('click', e => {
    if (e.target.closest('.st-bar')) return;
    if (e.target.closest('a,button,label')) e.preventDefault();
    const s = e.target.closest('[data-sid]');
    if (s && s !== on) pick(s.dataset.sid);
  }, true);
  document.addEventListener('submit', e => e.preventDefault(), true);
  document.querySelectorAll('[data-f]').forEach(n => {
    n.contentEditable = 'plaintext-only';
    if (n.contentEditable !== 'plaintext-only') n.contentEditable = 'true';
    n.spellcheck = true;
    n.addEventListener('input', () => say('text', { sid: n.closest('[data-sid]').dataset.sid, field: n.dataset.f, value: n.innerText.replace(/\n$/, '') }));
    n.addEventListener('keydown', e => { if (e.key === 'Escape') n.blur(); e.stopPropagation(); });
  });
  document.addEventListener('keydown', e => {
    if (!(e.metaKey || e.ctrlKey) || e.key.toLowerCase() !== 'z') return;
    e.preventDefault(); say('undo', { redo: e.shiftKey });
  });
  addEventListener('scroll', () => { place(); say('scroll', { y: scrollY }); }, { passive: true });
  addEventListener('resize', place);
  addEventListener('message', e => {
    if (e.source !== parent || !e.data || !e.data.studio) return;
    if (e.data.op === 'pick') { pick(e.data.sid, true); if (on && e.data.show) on.scrollIntoView({ block: 'center' }); }
    if (e.data.op === 'scroll') scrollTo({ top: e.data.y, behavior: 'instant' });
  });
  say('ready', {});
})();
