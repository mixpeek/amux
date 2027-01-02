/* "Share this page" on the industry pages. A link opened from a chat app opens
   in that app's own browser, whose share and copy-link options can keep the
   link it first opened: a visitor who clicked from property management to
   skilled nursing shared property management (Doron, 2026-12-07). This button
   always shares the page on screen, by its canonical address. */
(function () {
  function pageUrl() {
    var c = document.querySelector('link[rel="canonical"]');
    return (c && c.href) || location.href.split('#')[0];
  }
  function copied(btn, text) {
    var was = btn.textContent;
    btn.textContent = text;
    setTimeout(function () { btn.textContent = was; }, 2000);
  }
  document.addEventListener('click', function (e) {
    var btn = e.target.closest && e.target.closest('[data-share]');
    if (!btn) return;
    var url = pageUrl();
    var title = (document.querySelector('h1') || {}).textContent || document.title;
    if (navigator.share) {
      navigator.share({ title: document.title, text: title.trim(), url: url }).catch(function () {});
      return;
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(url).then(function () { copied(btn, 'Link copied'); }, function () { prompt('Copy this link', url); });
    } else {
      prompt('Copy this link', url);
    }
  });
})();
