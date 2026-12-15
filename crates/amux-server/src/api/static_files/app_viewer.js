// Served at /app/<id>/.amux-viewer.js, or /.amux-viewer.js on an app's own
// port (app_ports.rs), and added to every HTML page on the apps origin
// (apps_origin.rs). Inside the amux viewer it keeps the app in the
// viewer: a link, form or window.open aimed at another page of the same app
// navigates the frame instead of opening a tab, and each page tells the viewer
// where it is, so the viewer can show the path and go back. Outside a frame it
// does nothing. Links to other sites are left as the app wrote them.
(function () {
  if (window.top === window || window.__amuxViewer) return;
  window.__amuxViewer = 1;
  // Under /app/<id>/ the app is that prefix; on a port of its own it is the
  // whole origin, which this script's own address says.
  var self = document.currentScript && document.currentScript.getAttribute('src');
  var m = self === '/.amux-viewer.js' ? null : location.pathname.match(/^\/app\/[a-z0-9-]{3,64}(?=\/|$)/);
  if (!m && self !== '/.amux-viewer.js') return;
  var prefix = m ? m[0] + '/' : '/';
  var parentOrigin = (location.ancestorOrigins && location.ancestorOrigins[0]) || '*';
  function inside(href) {
    try {
      var u = new URL(href, location.href);
      return u.protocol === location.protocol && u.host === location.host && u.pathname.indexOf(prefix) === 0 ? u : null;
    } catch (e) { return null; }
  }
  function tell() {
    var at = location.pathname.slice(prefix.length - 1) + location.search + location.hash;
    try { parent.postMessage({ amux_app_nav: 1, at: at, title: document.title || '' }, parentOrigin); } catch (e) {}
  }
  document.addEventListener('click', function (e) {
    if (e.defaultPrevented || e.button !== 0) return;
    var a = e.target && e.target.closest ? e.target.closest('a[href]') : null;
    if (!a || a.hasAttribute('download')) return;
    var t = (a.getAttribute('target') || '').toLowerCase();
    if (!t || t === '_self') return;
    var u = inside(a.href);
    if (!u) return;
    e.preventDefault();
    location.assign(u.href);
  }, true);
  document.addEventListener('submit', function (e) {
    var f = e.target;
    if (f && f.target && f.target !== '_self' && inside(f.action || location.href)) f.target = '_self';
  }, true);
  var open = window.open;
  window.open = function (url, name, features) {
    var u = url ? inside(String(url)) : null;
    if (u) { location.assign(u.href); return window; }
    return open.apply(window, arguments);
  };
  ['pushState', 'replaceState'].forEach(function (k) {
    var f = history[k];
    history[k] = function () { var r = f.apply(history, arguments); tell(); return r; };
  });
  // Annotate (Apps tab): the viewer asks which element sits at a point of the
  // view, so a note says "a.cta Book a demo" rather than only a position.
  // Only the frame's parent is answered, with a description, never content
  // beyond a short visible label.
  window.addEventListener('message', function (e) {
    var d = e.data;
    if (e.source !== parent || !d || d.amux_ann_probe !== 1) return;
    if (parentOrigin !== '*' && e.origin !== parentOrigin) return;
    var el = document.elementFromPoint(d.x * innerWidth, d.y * innerHeight);
    var out = { amux_ann_hit: 1, id: String(d.id || '') };
    if (el && el !== document.documentElement && el !== document.body) {
      var t = el.tagName.toLowerCase();
      if (el.id) t += '#' + el.id;
      var cls = (typeof el.className === 'string' ? el.className : '').trim().split(/\s+/).filter(Boolean).slice(0, 2);
      if (cls.length) t += '.' + cls.join('.');
      var label = (el.getAttribute('aria-label') || el.innerText || el.getAttribute('alt') || el.getAttribute('placeholder') || '').replace(/\s+/g, ' ').trim();
      var r = el.getBoundingClientRect();
      out.el = t;
      out.label = label.length > 60 ? label.slice(0, 60) + '…' : label;
      out.size = Math.round(r.width) + '×' + Math.round(r.height);
    }
    try { parent.postMessage(out, parentOrigin); } catch (err) {}
  });
  window.addEventListener('popstate', tell);
  window.addEventListener('hashchange', tell);
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', tell); else tell();
})();
