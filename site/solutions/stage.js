/* Solution-page workflow video: load only the clips this screen shows (the
   phone only below 701px), posters included. Reduced motion gets the poster
   and the controls instead of autoplay. Same rules as the homepage hero.
   Clips autoplay muted; "Sound on" unmutes the visible clip and plays it
   from the start, "Sound off" mutes it again. */
(function () {
  var reduced = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  var wide = window.matchMedia('(min-width: 701px)').matches;
  document.querySelectorAll('.sv').forEach(function (fig) {
    var shown = [];
    fig.querySelectorAll('video').forEach(function (v) {
      if (v.closest('.sv-browser') && !wide) return;
      shown.push(v);
      if (v.dataset.poster) v.poster = v.dataset.poster;
      v.src = v.getAttribute('data-src');
      if (reduced) { v.controls = true; v.preload = 'metadata'; return; }
      var p = v.play(); if (p && p.catch) p.catch(function () { v.controls = true; });
    });
    var btn = fig.querySelector('.sv-sound');
    if (!btn || !shown.length) return;
    var main = shown[0];   // the browser clip on a wide screen, else the phone
    btn.addEventListener('click', function () {
      var on = btn.getAttribute('aria-pressed') !== 'true';
      shown.forEach(function (v) { v.muted = true; });
      if (on) {
        main.muted = false;
        try { main.currentTime = 0; } catch (e) {}
        var p = main.play(); if (p && p.catch) p.catch(function () {});
      }
      btn.setAttribute('aria-pressed', on ? 'true' : 'false');
      btn.textContent = on ? 'Sound off' : 'Sound on';
    });
  });
})();
