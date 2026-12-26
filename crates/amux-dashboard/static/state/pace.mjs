// How often an open screen asks again (docs/design/live-views.md, "Data with no
// change signal"). Metrics, a folder on disk and a provider's usage have no write to
// hang an invalidate key on, so their screens ask on a timer. One rule sets the gap
// for all of them, from what the last answer cost and what this connection can carry.
//
//   base       what the screen wants on a good connection
//   unchanged  answers in a row that said "same as before": the gap widens to 4x
//   bytes      downloaded for the last answer that had news: it may use a set share
//              of the connection and no more
//   tookMs     how long the last answer took: the server gets 20 times that to rest,
//              so a 4 s report is asked for every 80 s and a 10 ms one as often as wanted
//   failures   in a row: doubles, up to five minutes
export const MAX_GAP = 5 * 60 * 1000;

/** 'off' (nobody is looking or there is no network), 'save', 'slow' or 'full'. */
export function linkOf({hidden = false, online = true, connection = null, rttMs = 0} = {}) {
  if (hidden || !online) return 'off';
  const kind = connection?.effectiveType || '';
  if (connection?.saveData || /2g$/.test(kind)) return 'save';
  // Safari and Firefox report no connection. A small answer that takes over a second does.
  if (kind === '3g' || connection?.type === 'cellular' || rttMs > 1000) return 'slow';
  return 'full';
}
// Bytes a minute one screen may spend on refreshing itself.
const BUDGET = {full: 6 * 1024 * 1024, slow: 600 * 1024, save: 120 * 1024};
const STRETCH = {full: 1, slow: 2, save: 4};

export function gapFor({base, link = 'full', unchanged = 0, bytes = 0, tookMs = 0, failures = 0, random = Math.random}) {
  if (link === 'off' || !base) return Infinity;
  let gap = base * STRETCH[link] * Math.min(4, 1 + unchanged / 5);
  gap = Math.max(gap, bytes / BUDGET[link] * 60000, tookMs * 20);
  if (failures) gap = Math.max(gap, Math.min(MAX_GAP, base * 2 ** Math.min(failures, 8)));
  // Up to a tenth late, so that many tabs do not ask in step.
  return Math.round(Math.min(gap, Math.max(MAX_GAP, base)) * (1 + random() * .1));
}

/**
 * Follows what a screen reads. `probe(url)` answers {ok, tag, bytes, tookMs}: the tag
 * names the content, and an unchanged one costs a few bytes (If-None-Match, 304).
 * `shown(url)`: the tag of what the page was last handed for it, when it was.
 */
export function createPacer({probe, shown = () => undefined, now = Date.now, random = Math.random}) {
  const seen = new Map();   // view -> {tags, unchanged, failures, bytes, tookMs, at}
  const of = name => { let s = seen.get(name); if (!s) seen.set(name, s = {tags: new Map(), unchanged: 0, failures: 0, bytes: 0, tookMs: 0, at: 0}); return s; };
  return {
    state: of,
    due: (name, base, link) => now() - of(name).at >= gapFor({...of(name), base, link, random: () => 0}),
    gap: (name, base, link) => gapFor({...of(name), base, link, random}),
    // Someone opened or touched the screen: it is asked at its full rate again.
    wake(name) { const s = of(name); s.unchanged = 0; s.failures = 0; },
    // The screen has just read this itself, so that is what it shows.
    shown(name) { const s = of(name); s.at = now(); },
    /** True when any of them says something new. The first look only takes note. */
    async changed(name, urls) {
      const s = of(name); s.at = now();
      // What the screen itself last read is what it shows, so a change between that read
      // and the first look is news too.
      for (const u of urls) if (!s.tags.has(u) && shown(u) !== undefined) s.tags.set(u, shown(u));
      const got = await Promise.all(urls.map(u => probe(u).catch(() => ({ok: false}))));
      s.at = now();
      if (got.some(g => !g.ok)) { s.failures++; if (got.every(g => !g.ok)) return false; } else s.failures = 0;
      let news = false, bytes = 0, took = 0;
      got.forEach((g, i) => {
        if (!g.ok) return;
        took = Math.max(took, g.tookMs || 0); bytes += g.bytes || 0;
        const had = s.tags.get(urls[i]);
        if (had !== undefined && had !== g.tag) news = true;
        s.tags.set(urls[i], g.tag);
      });
      // A screen that moved to another question keeps no tags of the old one.
      for (const u of [...s.tags.keys()]) if (!urls.includes(u)) s.tags.delete(u);
      s.tookMs = took; if (bytes) s.bytes = bytes;
      s.unchanged = news ? 0 : s.unchanged + 1;
      return news;
    },
  };
}
