(function () {
  // Theme: the visitor picks system, light or dark. "system" follows the OS
  // and keeps following it. Runs synchronously in <head>, before first paint.
  var KEY = 'amux-theme';
  var root = document.documentElement;
  // A visitor who has not chosen starts in light, the brand's own ground
  // (amux-GTM brand/THESIS.md). A choice from the theme menu always wins.
  var DEFAULT_PREF = 'light';
  var mq = window.matchMedia ? window.matchMedia('(prefers-color-scheme: light)') : null;
  function getPref() {
    var v = null;
    try { v = localStorage.getItem(KEY); } catch (e) {}
    return v === 'light' || v === 'dark' || v === 'system' ? v : DEFAULT_PREF;
  }
  function resolve(pref) { return pref === 'system' ? (mq && mq.matches ? 'light' : 'dark') : pref; }
  function apply(pref) {
    var t = resolve(pref);
    root.setAttribute('data-theme', t);
    root.setAttribute('data-theme-pref', pref);
    root.style.colorScheme = t;
    var meta = document.querySelector('meta[name="theme-color"]');
    if (meta) meta.setAttribute('content', t === 'light' ? '#fcfbf8' : '#0e1617');
    var label = 'Theme: ' + pref + (pref === 'system' ? ' (' + t + ')' : '');
    document.querySelectorAll('.theme-btn').forEach(function (b) {
      b.setAttribute('aria-label', label); b.setAttribute('title', label);
    });
    document.querySelectorAll('[data-theme-set]').forEach(function (b) {
      b.setAttribute('aria-checked', b.getAttribute('data-theme-set') === pref ? 'true' : 'false');
    });
  }
  var pref = getPref();
  var theme = resolve(pref);
  apply(pref);

  // A/B tests. Each visitor is put at random into one variant of every running
  // test and stays there (localStorage). Markup marks a variant's elements with
  // data-ab="<test>:<variant>"; the other variants are hidden before first paint.
  // CSS can also branch on html[data-ab-<test>="<variant>"]. To start a test, add
  // it here; to end one, delete it here and keep the winning markup.
  // `python3 scripts/site-funnel.py --ab` compares goal rates per variant.
  var AB_TESTS = {
    // exp146: { variants: ['control', 'b'], pages: /^\/$/ },
  };
  var ab = {};
  try { ab = JSON.parse(localStorage.getItem('amux-ab') || '{}') || {}; } catch (e) {}
  var abHide = [];
  Object.keys(AB_TESTS).forEach(function (t) {
    var vs = AB_TESTS[t].variants;
    if (vs.indexOf(ab[t]) < 0) {
      var r = new Uint32Array(1);
      (window.crypto || window.msCrypto).getRandomValues(r);
      ab[t] = vs[r[0] % vs.length];
    }
    root.setAttribute('data-ab-' + t, ab[t]);
    vs.forEach(function (v) { if (v !== ab[t]) abHide.push('[data-ab="' + t + ':' + v + '"]'); });
  });
  Object.keys(ab).forEach(function (t) { if (!AB_TESTS[t]) delete ab[t]; });
  try { localStorage.setItem('amux-ab', JSON.stringify(ab)); } catch (e) {}
  if (abHide.length) {
    var abStyle = document.createElement('style');
    abStyle.textContent = abHide.join(',') + '{display:none!important}';
    document.head.appendChild(abStyle);
  }
  if (mq) {
    var onOs = function () { if (getPref() === 'system') apply('system'); };
    if (mq.addEventListener) mq.addEventListener('change', onOs); else if (mq.addListener) mq.addListener(onOs);
  }
  window.addEventListener('storage', function (e) { if (e.key === KEY) apply(getPref()); });

  document.addEventListener('DOMContentLoaded', function () {
    apply(getPref());
    document.querySelectorAll('.theme-pick').forEach(function (pick) {
      var btn = pick.querySelector('.theme-btn');
      var menu = pick.querySelector('.theme-menu');
      if (!btn || !menu) return;
      var items = Array.prototype.slice.call(menu.querySelectorAll('[data-theme-set]'));
      function open(focusItem) {
        menu.hidden = false; btn.setAttribute('aria-expanded', 'true');
        if (focusItem) (menu.querySelector('[aria-checked="true"]') || items[0]).focus();
      }
      function close(refocus) {
        if (menu.hidden) return;
        menu.hidden = true; btn.setAttribute('aria-expanded', 'false');
        if (refocus) btn.focus();
      }
      btn.addEventListener('click', function (e) {
        e.stopPropagation();
        if (menu.hidden) open(e.detail === 0); else close(false);
      });
      btn.addEventListener('keydown', function (e) {
        if (e.key === 'ArrowDown') { e.preventDefault(); open(true); }
      });
      items.forEach(function (it, i) {
        it.addEventListener('click', function () {
          var p = it.getAttribute('data-theme-set');
          try { localStorage.setItem(KEY, p); } catch (err) {}
          apply(p);
          if (window.posthog) posthog.capture('theme_set', { theme_pref: p, theme: resolve(p) });
          close(true);
        });
        it.addEventListener('keydown', function (e) {
          if (e.key === 'ArrowDown') { e.preventDefault(); items[(i + 1) % items.length].focus(); }
          else if (e.key === 'ArrowUp') { e.preventDefault(); items[(i - 1 + items.length) % items.length].focus(); }
          else if (e.key === 'Tab') { close(false); }
        });
      });
      document.addEventListener('click', function (e) { if (!pick.contains(e.target)) close(false); });
      document.addEventListener('keydown', function (e) { if (e.key === 'Escape') close(true); });
    });

    // Solutions menu (<details class="nav-drop">): the browser opens and closes
    // it; this keeps aria-expanded in step and closes it on Escape or a click
    // anywhere else, like the theme menu.
    document.querySelectorAll('.nav-drop').forEach(function (drop) {
      var sum = drop.querySelector('summary');
      if (!sum) return;
      function sync() { sum.setAttribute('aria-expanded', drop.open ? 'true' : 'false'); }
      sync();
      drop.addEventListener('toggle', sync);
      document.addEventListener('click', function (e) { if (drop.open && !drop.contains(e.target)) drop.open = false; });
      document.addEventListener('keydown', function (e) {
        if (e.key === 'Escape' && drop.open) { drop.open = false; sum.focus(); }
      });
    });
  });


  // GitHub star count, every place a page shows it: the header's #gh-stars
  // ("555", star drawn by nav.css) and any .gh-stars (the homepage's header and buttons, number
  // only). A cached count, else STARS_FALLBACK, shows at once; GitHub is asked
  // at most once an hour (the unauthenticated API allows 60 requests an hour
  // per IP) and its answer replaces whatever is shown. It used to fill only an
  // EMPTY #gh-stars and the homepage kept a baked 539 when its own uncached
  // fetch failed, so the counts read low or blank (2026-11-08: 539 shown, 555
  // real). Bump STARS_FALLBACK with scripts/site-header.mjs's STARS.
  var STARS_FALLBACK = 555;
  document.addEventListener('DOMContentLoaded', function () {
    var els = document.querySelectorAll('#gh-stars, .gh-stars');
    if (!els.length) return;
    function show(n) {
      if (!n) return;
      var txt = Number(n).toLocaleString('en-US');
      els.forEach(function (el) { el.textContent = txt; });  // the star is drawn by nav.css
    }
    var cached = null;
    try { cached = JSON.parse(localStorage.getItem('amux-gh-stars') || 'null'); } catch (e) { cached = null; }
    show(cached && cached.n > STARS_FALLBACK ? cached.n : STARS_FALLBACK);
    if (cached && Date.now() - cached.t < 3600000) return;
    fetch('https://api.github.com/repos/mixpeek/amux').then(function (r) { return r.json(); }).then(function (d) {
      if (!d.stargazers_count) return;
      try { localStorage.setItem('amux-gh-stars', JSON.stringify({ n: d.stargazers_count, t: Date.now() })); } catch (e) { /* private mode: still shown */ }
      show(d.stargazers_count);
    }).catch(function () { /* the cached or baked count stays */ });
  });

  // EXP-141: a copy button on the one-line install command (getting-started,
  // docs). Measured by the install_copy event; adds no new CTA.
  document.addEventListener('DOMContentLoaded', function () {
    if (!/^\/(guides\/getting-started|docs)\/$/.test(location.pathname)) return;
    document.querySelectorAll('pre > code').forEach(function (code) {
      var cmd = code.textContent.trim();
      if (cmd.indexOf('curl -fsSL https://amux.io/install.sh') !== 0 || cmd.indexOf('\n') !== -1) return;
      var pre = code.parentNode, wrap = document.createElement('div'), btn = document.createElement('button');
      wrap.className = 'copy-wrap';
      pre.parentNode.insertBefore(wrap, pre);
      wrap.appendChild(pre);
      btn.type = 'button'; btn.className = 'copy-btn'; btn.textContent = 'Copy';
      btn.setAttribute('aria-label', 'Copy install command');
      btn.addEventListener('click', function () {
        var done = function () {
          btn.textContent = 'Copied';
          setTimeout(function () { btn.textContent = 'Copy'; }, 1600);
        };
        if (navigator.clipboard) navigator.clipboard.writeText(cmd).then(done, function () {});
        if (window.posthog) posthog.capture('install_copy', { path: location.pathname });
      });
      wrap.appendChild(btn);
    });
  });

  // amux's own analytics (Craft > Analytics, project "amux.io"): views, clicks,
  // heatmaps and A/B tests, on the domain set in Settings > Domains. Only the real
  // site counts, and a page works the same when it does not load.
  if (/^(www\.)?amux\.io$/.test(location.hostname)) {
    var own = document.createElement('script');
    own.async = true;
    own.src = 'https://e.amux.io/a.js';
    own.setAttribute('data-key', 'amx_d24e1d260e7c7a83d1c9f8c09538bff5');
    own.setAttribute('data-mirror', 'posthog');   // cta_click and the rest count here too, from the one call
    document.head.appendChild(own);
  }

  // PostHog analytics — async, non-blocking
  !function(t,e){var o,n,p,r;e.__SV||(window.posthog=e,e._i=[],e.init=function(i,s,a){function g(t,e){var o=e.split(".");2==o.length&&(t=t[o[0]],e=o[1]),t[e]=function(){t.push([e].concat(Array.prototype.slice.call(arguments,0)))}}(p=t.createElement("script")).type="text/javascript",p.crossOrigin="anonymous",p.async=!0,p.src=s.api_host.replace(".i.posthog.com","-assets.i.posthog.com")+"/static/array.js",(r=t.getElementsByTagName("script")[0]).parentNode.insertBefore(p,r);var u=e;for(void 0!==a?u=e[a]=[]:a="posthog",u.people=u.people||[],u.toString=function(t){var e="posthog";return"posthog"!==a&&(e+="."+a),t||(e+=" (stub)"),e},u.people.toString=function(){return u.people.toString(1)+" (stub)"},o="init capture register register_once register_for_session unregister unregister_for_session getFeatureFlag getFeatureFlagPayload isFeatureEnabled reloadFeatureFlags updateEarlyAccessFeatureEnrollment getEarlyAccessFeatures on onFeatureFlags onSessionId getSurveys getActiveMatchingSurveys renderSurvey canRenderSurvey getNextSurveyStep identify setPersonProperties group resetGroups setPersonPropertiesForFlags resetPersonPropertiesForFlags setGroupPropertiesForFlags resetGroupPropertiesForFlags reset get_distinct_id getGroups get_session_id get_session_replay_url alias set_config startSessionRecording stopSessionRecording sessionRecordingStarted captureException loadToolbar get_property getSessionProperty createPersonProfile opt_in_capturing opt_out_capturing has_opted_in_capturing has_opted_out_capturing clear_opt_in_out_capturing debug getPageViewId captureTrackedMutations setTrackedMutations".split(" "),n=0;n<o.length;n++)g(u,o[n]);e._i.push([i,s,a])},e.__SV=1)}(document,window.posthog||[]);
  posthog.init('phc_Ckeacj8y8X8YiLkwHBcpBsJVSnsFKohch2vMv9sJYmE6', {
    api_host: 'https://us.i.posthog.com',
    person_profiles: 'identified_only',
    capture_pageview: true,
    capture_pageleave: true,
    enable_heatmaps: true,
  });
  posthog.register({ theme_preference: pref, theme: theme });

  // Funnel. The site has two goals, a GitHub star and a Cloud signup, and
  // every page is measured against them the same way: one `cta_click` event
  // per goal link, carrying the page, the spot on the page and the visitor's
  // traffic source. scripts/site-funnel.py reads these for the daily AEO run.
  function sourceOf(host, utm) {
    var s = (utm || '').toLowerCase(), h = (host || '').toLowerCase();
    if (/chatgpt|openai|perplexity|claude|gemini|copilot|phind|you\.com|grok|deepseek|mistral|kagi/.test(s + ' ' + h)) return 'ai';
    if (!h) return s ? 'campaign' : 'direct';
    if (h === location.hostname || /(^|\.)amux\.io$/.test(h)) return 'internal';
    if (/(^|\.)(google|bing|duckduckgo|yahoo|yandex|baidu|ecosia|brave|startpage|naver)\./.test(h)) return 'search';
    if (/github\.com$/.test(h)) return 'github';
    if (/reddit|t\.co$|x\.com$|twitter|linkedin|ycombinator|youtube|facebook|threads|bsky|mastodon|discord/.test(h)) return 'social';
    return 'referral';
  }
  var ref = '';
  try { ref = document.referrer ? new URL(document.referrer).hostname : ''; } catch (e) {}
  var utm = new URLSearchParams(location.search).get('utm_source') || '';
  var src = sourceOf(ref, utm);
  if (src !== 'internal') {
    var q = new URLSearchParams(location.search);
    posthog.register_once({ first_source: src, first_landing: location.pathname, first_referrer_host: ref || '$direct',
      first_utm_source: utm, first_utm_medium: q.get('utm_medium') || '', first_utm_campaign: q.get('utm_campaign') || '',
      first_utm_content: q.get('utm_content') || '', first_seen: new Date().toISOString().slice(0, 10) });
    posthog.register_for_session({ session_source: src, session_landing: location.pathname });
  }

  function goalOf(a) {
    var u;
    try { u = new URL(a.getAttribute('href'), location.href); } catch (e) { return null; }
    if (u.hostname === 'github.com' && /^\/mixpeek\/amux\/releases\/(tag|download)\/desktop-latest/.test(u.pathname)) return 'mac';
    if (u.hostname === 'github.com' && /^\/mixpeek\/amux(\/|$)/.test(u.pathname)) return 'github';
    if (u.hostname === location.hostname) {
      if (/^\/start\/(welcome|billing|delete)\//.test(u.pathname)) return null;
      if (/^\/start\/?$/.test(u.pathname)) return 'cloud';
      if (/^\/pricing\/?$/.test(u.pathname) || u.hash === '#get') return 'pricing';
      if (/^\/walkthrough\/?$/.test(u.pathname)) return 'walkthrough';
      if (/^\/concierge\/?$/.test(u.pathname)) return 'concierge_page';
      if (/^\/solutions\//.test(u.pathname) && a.closest('.nav-drop')) return 'solutions';
    }
    if (u.hostname === 'apps.apple.com') return 'ios';
    if (a.classList.contains('js-schedule') || u.hostname === 'cal.amux.io') return 'concierge';
    return null;
  }
  function spotOf(el) {
    var tagged = el.closest('[data-cta-loc]');
    if (tagged) return tagged.getAttribute('data-cta-loc');
    if (el.closest('.site-header')) return 'header';
    if (el.closest('footer')) return 'footer';
    var sec = el.closest('section[id], [id].hero, main [id]');
    return sec ? sec.id : 'body';
  }
  // A test is exposed on a page that matches its `pages` or carries its markup.
  // From then on every event this visitor sends carries ab_<test>.
  document.addEventListener('DOMContentLoaded', function () {
    Object.keys(AB_TESTS).forEach(function (t) {
      var cfg = AB_TESTS[t];
      if (!(cfg.pages && cfg.pages.test(location.pathname)) && !document.querySelector('[data-ab^="' + t + ':"]')) return;
      var props = {};
      props['ab_' + t] = ab[t];
      props['$feature/' + t] = ab[t];
      posthog.register(props);
      posthog.capture('ab_exposure', { experiment: t, variant: ab[t] });
    });
  });

  document.addEventListener('click', function (ev) {
    var a = ev.target.closest && ev.target.closest('a[href]');
    if (!a) return;
    var goal = goalOf(a);
    if (!goal) return;
    var plan = '';
    try { plan = new URL(a.href).searchParams.get('plan') || ''; } catch (e) {}
    posthog.capture('cta_click', {
      goal: goal, spot: spotOf(a), href: a.getAttribute('href'),
      label: (a.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 60), plan: plan
    }, { transport: 'sendBeacon' });
  }, true);

})();

// Content pages: a table of contents under the print, from the page's own h2s.
// Section indexes: a filter over the list.
(function () {
  document.addEventListener('DOMContentLoaded', function () {
    var rail = document.querySelector('main.has-rail .rail-in');
    var heads = rail ? [].slice.call(document.querySelectorAll('main.has-rail > h2')) : [];
    if (heads.length > 2) {
      var toc = document.createElement('nav'), used = {};
      toc.className = 'rail-toc';
      toc.setAttribute('aria-label', 'On this page');
      var b = document.createElement('b'); b.textContent = 'On this page'; toc.appendChild(b);
      var links = heads.map(function (h) {
        var id = h.id || h.textContent.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '').slice(0, 60) || 'section';
        while (used[id] || (!h.id && document.getElementById(id))) id += '-2';
        used[id] = 1; h.id = id;
        var a = document.createElement('a'); a.href = '#' + id; a.textContent = h.textContent; toc.appendChild(a);
        return a;
      });
      rail.appendChild(toc);
      if ('IntersectionObserver' in window) {
        var io = new IntersectionObserver(function (es) {
          es.forEach(function (e) {
            if (e.isIntersecting) links.forEach(function (a, i) { a.classList.toggle('on', heads[i] === e.target); });
          });
        }, { rootMargin: '-80px 0px -70% 0px' });
        heads.forEach(function (h) { io.observe(h); });
      }
    }
    var list = document.querySelector('main.idx > ul[style]');
    if (list && list.children.length > 12) {
      var box = document.createElement('div'), input = document.createElement('input'), n = document.createElement('span');
      box.className = 'idx-find'; input.type = 'search'; input.placeholder = 'Filter this list'; input.setAttribute('aria-label', 'Filter this list');
      n.setAttribute('role', 'status');
      box.appendChild(input); box.appendChild(n);
      list.parentNode.insertBefore(box, list);
      var items = [].slice.call(list.children);
      var run = function () {
        var words = input.value.toLowerCase().split(/\s+/).filter(Boolean), shown = 0;
        items.forEach(function (li) {
          var t = li.textContent.toLowerCase(), hit = words.every(function (w) { return t.indexOf(w) >= 0; });
          li.hidden = !hit; if (hit) shown++;
        });
        n.textContent = words.length ? shown + ' of ' + items.length : items.length + ' pages';
      };
      input.addEventListener('input', run); run();
    }
  });
  // A box that scrolls sideways can be reached and scrolled with the keyboard (WCAG 2.1.1). Only one that does is a stop.
  var stops = function () {
    [].slice.call(document.querySelectorAll('pre, table, .install-line > code, .diagram, .demo-card')).forEach(function (el) {
      var scrolls = (el.scrollWidth > el.clientWidth + 1 || el.scrollHeight > el.clientHeight + 1) && /auto|scroll/.test(getComputedStyle(el).overflowX + getComputedStyle(el).overflowY);
      if (scrolls && !el.hasAttribute('tabindex')) { el.tabIndex = 0; el.setAttribute('data-scroll-stop', ''); }
      else if (!scrolls && el.hasAttribute('data-scroll-stop')) { el.removeAttribute('tabindex'); el.removeAttribute('data-scroll-stop'); }
    });
  };
  var later; window.addEventListener('load', stops); window.addEventListener('resize', function () { clearTimeout(later); later = setTimeout(stops, 200); });
})();
