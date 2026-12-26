/* amux.io live bars. <div class="ix-lanes" data-variant="lanes|sunrise|converge"> is decoration that follows the
   pointer. The interactive figures are site/ix/scenes.js. */
(function () {
  'use strict';
  var REDUCE = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
  var PAL = ['#0F4E55', '#125A61', '#1D6A71', '#2F8288', '#428E92', '#6DA9A8', '#98C0B9', '#C3D9D1', '#EEDCAC', '#F5DDA7', '#F6CB91', '#F5C387', '#F0A779', '#EA8F5F'];

  function el(tag, cls, text) { var e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; }
  function colorAt(f) { return PAL[Math.max(0, Math.min(PAL.length - 1, Math.round(f * (PAL.length - 1))))]; }

  /* lanes: the night shift as a field of bars; the line follows your pointer through the night. */
  function lanes(box) {
    var v = box.dataset.variant || 'lanes', n = 7, i, j, x, w, b;
    box.setAttribute('aria-hidden', 'true');
    for (i = 0; i < n; i++) {
      x = (v === 'converge' ? i * 4 : (i * 9) % 14) - 6;
      for (j = 0; j < 4 && x < 100; j++) {
        w = v === 'sunrise' ? 18 + ((i + j) * 7) % 20 : 14 + ((i * 3 + j * 5) % 26);
        b = el('i'); var mid = (x + w / 2) / 100;
        var f = v === 'sunrise' ? Math.min(1, mid * 0.6 + (i / n) * 0.6) : v === 'converge' ? Math.min(1, mid * 1.1) : mid;
        b.style.cssText = '--x:' + x + '%;--w:' + w + '%;--y:' + (6 + i * 13) + '%;--c:' + colorAt(f) + ';--d:' + (0.3 + (i % 3) * 0.3);
        b.title = ['Find the 500', 'Run the tests', 'Review PR 418', 'Backfill March', 'Draft release notes', 'Match bank lines', 'Rate-limit uploads', 'Answer review notes'][(i * 4 + j) % 8];
        box.appendChild(b); x += w + 3;
      }
    }
    var now = el('div', 'now'), lab = el('span', 't', '9:00 pm');
    box.appendChild(now); box.appendChild(lab);
    var hours = ['9', '10', '11', '12', '1', '2', '3', '4', '5', '6', '7'];
    function at(fr) {
      fr = Math.max(0, Math.min(1, fr)); box.style.setProperty('--now', (fr * 100) + '%');
      var hh = fr * 10, H = hours[Math.floor(hh)] || '7', m = Math.floor((hh % 1) * 60);
      lab.textContent = H + ':' + ('0' + m).slice(-2) + (Math.floor(hh) < 3 ? ' pm' : ' am');
      if (Math.floor(hh) === 3) lab.textContent = '12:' + ('0' + m).slice(-2) + ' am';
      [].forEach.call(box.querySelectorAll('i'), function (c) { c.style.setProperty('--px', (fr - 0.5) * 20); });
    }
    box.addEventListener('pointermove', function (e) { var r = box.getBoundingClientRect(); at((e.clientX - r.left) / r.width); });
    if (!REDUCE) { var k = 0.3, dir = 1; var iv = setInterval(function () { if (box.matches(':hover')) return; k += dir * 0.004; if (k > 0.95 || k < 0.05) dir = -dir; at(k); }, 60); }
    at(0.3);
  }

  function init() { [].forEach.call(document.querySelectorAll('.ix-lanes'), function (b) { if (!b.dataset.ready) { b.dataset.ready = '1'; lanes(b); } }); }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', init); else init();
})();
