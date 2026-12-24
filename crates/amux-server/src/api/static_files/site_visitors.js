// Usage events and questions for a site amux serves on its own hostname (domains.rs visitors). Load with
//   <script src="/_amux/demo.js" defer></script>
// Events: a page view on load, a click on any element with data-track="<label>", and
// amuxDemo.track(type, target, value) from page code. Batched, sent with sendBeacon.
// Asks: const answer = await amuxDemo.ask("question") resolves with the worker's text,
// or rejects with an Error whose message says why (off, busy, timeout).
// Nothing identifies a person: a random visit id per tab, the page path and the label.
(() => {
  const visit = (crypto.randomUUID ? crypto.randomUUID() : String(Math.random()).slice(2)).slice(0, 36);
  const queue = [];
  let timer = 0;
  const page = () => location.pathname;

  function flush() {
    timer = 0;
    if (!queue.length) return;
    const body = JSON.stringify(queue.splice(0, 50));
    const blob = new Blob([body], { type: 'text/plain' });
    if (!(navigator.sendBeacon && navigator.sendBeacon('/_amux/e', blob))) {
      fetch('/_amux/e', { method: 'POST', body, headers: { 'Content-Type': 'application/json' }, keepalive: true }).catch(() => {});
    }
  }

  function track(type, target, value) {
    queue.push({ type: String(type).slice(0, 32), page: page(), target: target ? String(target).slice(0, 120) : '',
      value: typeof value === 'number' ? value : undefined, visit, t: Date.now() });
    if (queue.length >= 20) flush(); else if (!timer) timer = setTimeout(flush, 3000);
  }

  async function ask(text, { timeoutMs = 120000 } = {}) {
    const r = await fetch('/_amux/ask', { method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ text: String(text).slice(0, 4000), page: page() }) });
    if (r.status === 404) throw new Error('off');
    if (r.status === 429) throw new Error('busy');
    if (!r.ok) throw new Error('error ' + r.status);
    const { ask_id } = await r.json();
    track('ask', 'question');
    const end = Date.now() + timeoutMs;
    for (let wait = 1500; Date.now() < end; wait = Math.min(wait * 1.4, 6000)) {
      await new Promise(res => setTimeout(res, wait));
      const a = await fetch('/_amux/answer/' + encodeURIComponent(ask_id));
      if (a.status === 200) return (await a.json()).text;
      if (a.status !== 202) throw new Error('error ' + a.status);
    }
    throw new Error('timeout');
  }

  document.addEventListener('click', e => {
    const el = e.target.closest && e.target.closest('[data-track]');
    if (el) track('click', el.getAttribute('data-track'));
  }, true);
  addEventListener('pagehide', flush);
  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'hidden') flush(); });
  track('view');
  window.amuxDemo = { track, ask };
})();
