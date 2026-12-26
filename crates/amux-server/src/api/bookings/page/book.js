// The page a guest books on. Everything it shows comes from /pub/book/api and is
// written as text, never as markup.
(() => {
  'use strict';
  const app = document.getElementById('app'), q = new URLSearchParams(location.search);
  const inside = location.pathname.startsWith('/pub/book');   // else the page's own domain: /ada/30
  const parts = location.pathname.replace(/^\/pub\/book\/?/, '').split('/').filter(Boolean);
  if (!inside && parts.length === 2 && !['m', 'poll'].includes(parts[0])) parts.shift();
  const to = (host, slug) => (inside ? '/pub/book/' : host.front || '/') + slug;
  const h = (tag, props, ...kids) => {
    const e = document.createElement(tag);
    for (const [k, v] of Object.entries(props || {})) {
      if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
      else if (k in e && k !== 'list') e[k] = v; else if (v != null && v !== false) e.setAttribute(k, v);
    }
    for (const c of kids.flat()) if (c != null && c !== false) e.append(c);
    return e;
  };
  const api = async (path, body) => {
    let r;
    try { r = await fetch('/pub/book/api/' + path, body ? { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) } : {}); }
    catch (_) { throw new Error('No connection. Check your internet and try again.'); }
    const d = await r.json().catch(() => ({}));
    if (!r.ok) throw Object.assign(new Error(d.error || 'Something went wrong. Try again.'), { code: d.code });
    return d;
  };
  const show = (...k) => { app.replaceChildren(...k.flat()); };
  const fail = (e, again) => show(h('div', { className: 'card done' }, h('p', { role: 'alert' }, e.message), again && h('button', { onclick: again }, 'Try again')));
  let tz = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
  const f = (t, o) => new Intl.DateTimeFormat(undefined, { timeZone: tz, ...o }).format(new Date(t * 1000));
  const day = t => { const p = Object.fromEntries(new Intl.DateTimeFormat('en-US', { timeZone: tz, year: 'numeric', month: '2-digit', day: '2-digit' }).formatToParts(new Date(t * 1000)).map(x => [x.type, x.value])); return p.year + '-' + p.month + '-' + p.day; };
  const hour = t => f(t, { hour: 'numeric', minute: '2-digit' });
  const long = (a, b) => f(a, { weekday: 'long', month: 'long', day: 'numeric', year: 'numeric' }) + ', ' + hour(a) + ' to ' + hour(b);
  const mins = m => m % 60 ? (m > 60 ? Math.floor(m / 60) + ' hr ' : '') + (m % 60) + ' min' : m / 60 + ' hr';
  const where = (t, host) => {
    const online = { meet: 'Google Meet', link: 'Online' }[t.place];
    return online ? online + (host.invites ? ', link in your invitation' : '') : t.place === 'phone' ? 'Phone call' : t.place_detail || 'In person';
  };

  const side = (d, extra, back) => h('div', { className: 'side' }, back && h('button', { onclick: back, 'aria-label': 'Back' }, '←'),
    d.host.name && h('p', { className: 'dim' }, d.host.name), h('h1', {}, d.type.name),
    h('ul', {}, h('li', {}, mins(d.type.minutes)), h('li', {}, where(d.type, d.host)), d.type.seats > 1 && h('li', {}, 'Group event'), extra),
    d.type.about && h('p', { className: 'about dim' }, d.type.about));

  // Pick a day, then a time. `done(at)` gets the start.
  function picker(d, path, note, done) {
    const now = Date.now() / 1000;
    let month = null, times = [], sel = '', held = 0, busy = true, err = null, gen = 0;
    const start = (y, m) => Date.UTC(y, m, 1) / 1000;
    const load = async () => {
      const my = ++gen; busy = true; err = null; draw();
      try {
        const from = start(month.y, month.m) - 86400, r = await api('times/' + path + (path.includes('?') ? '&' : '?') + 'from=' + from + '&to=' + (start(month.y, month.m + 1) + 86400));
        if (my !== gen) return;
        times = r.times;
      } catch (e) { if (my !== gen) return; err = e; times = []; }
      busy = false; draw();
    };
    const go = n => { const x = new Date(Date.UTC(month.y, month.m + n, 1)); month = { y: x.getUTCFullYear(), m: x.getUTCMonth() }; sel = ''; held = 0; load(); };
    const draw = () => {
      const by = {}; for (const t of times) (by[day(t.at)] = by[day(t.at)] || []).push(t);
      const first = new Date(Date.UTC(month.y, month.m, 1)), n = new Date(Date.UTC(month.y, month.m + 1, 0)).getUTCDate(), today = day(now);
      const name = new Intl.DateTimeFormat(undefined, { timeZone: 'UTC', month: 'long', year: 'numeric' }).format(first);
      const cells = Array.from({ length: first.getUTCDay() }, () => h('i'));
      for (let i = 1; i <= n; i++) {
        const k = month.y + '-' + String(month.m + 1).padStart(2, '0') + '-' + String(i).padStart(2, '0'), on = !!by[k];
        cells.push(h('button', { className: 'd' + (on ? ' on' : '') + (k === today ? ' now' : ''), disabled: !on, 'aria-pressed': String(k === sel), 'data-day': k,
          'aria-label': new Intl.DateTimeFormat(undefined, { timeZone: 'UTC', weekday: 'long', month: 'long', day: 'numeric' }).format(new Date(k)) + (on ? ', times available' : ', no times'),
          onclick: () => { sel = k; held = 0; draw(); const t = app.querySelector('.times button'); if (t) t.focus(); } }, String(i)));
      }
      const zones = (Intl.supportedValuesOf ? Intl.supportedValuesOf('timeZone') : []); if (!zones.includes(tz)) zones.unshift(tz);
      const cal = h('div', {}, h('h2', {}, 'Pick a day and time'),
        h('div', { className: 'month' }, h('button', { 'aria-label': 'Previous month', disabled: first / 1000 <= now, onclick: () => go(-1) }, '‹'), h('b', {}, name), h('button', { 'aria-label': 'Next month', onclick: () => go(1) }, '›')),
        h('div', { className: 'grid' }, ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'].map(x => h('span', {}, x)), cells),
        h('p', { className: err ? 'err' : 'dim', role: 'status' }, busy ? 'Checking the calendar…' : err ? err.message : times.some(t => day(t.at).startsWith(month.y + '-' + String(month.m + 1).padStart(2, '0'))) ? '' : 'No times left this month. Try the next one.'),
        err && h('button', { onclick: load }, 'Try again'),
        h('label', { className: 'zone' }, 'Time zone', h('select', { onchange: e => { tz = e.target.value; sel = ''; draw(); } }, zones.map(z => h('option', { value: z, selected: z === tz }, z.replace(/_/g, ' '))))));
      const list = sel && by[sel] && h('div', {}, h('h2', {}, f(by[sel][0].at, { weekday: 'long', month: 'long', day: 'numeric' })), h('div', { className: 'times' }, by[sel].map(t => t.at === held
        ? h('div', { className: 'two' }, h('span', {}, hour(t.at)), h('button', { className: 'main', onclick: () => done(t.at) }, 'Next'))
        : h('button', { 'data-at': t.at, onclick: () => { held = t.at; draw(); app.querySelector('.two .main').focus(); } }, hour(t.at) + (d.type.seats > 1 ? ' · ' + t.seats + (t.seats === 1 ? ' seat' : ' seats') : '')))));
      show(h('div', { className: 'card book' }, side(d, note), h('div', { className: 'pick' + (list ? ' day' : '') }, cal, list)));
    };
    const d0 = new Date(); month = { y: d0.getFullYear(), m: d0.getMonth() };
    load();
  }

  async function book(slug) {
    const once = q.get('once') || '', path = encodeURIComponent(slug) + (once ? '?once=' + encodeURIComponent(once) : '');
    const d = await api('type/' + path);
    document.title = d.type.name + (d.host.name ? ' with ' + d.host.name : '');
    const pick = () => picker(d, path, null, form);
    function form(at) {
      const err = h('p', { className: 'err', role: 'alert' }), send = h('button', { className: 'main', type: 'submit' }, 'Book it');
      const field = (label, props, req) => h('label', {}, label + (req ? ' *' : ''), props);
      const name = h('input', { autocomplete: 'name', required: true, name: 'name', value: q.get('name') || '' }), email = h('input', { type: 'email', autocomplete: 'email', required: true, name: 'email', value: q.get('email') || '' });
      const guests = h('input', { name: 'guests', placeholder: 'Email addresses, separated by commas' });
      const asked = d.type.questions.map(x => x.kind === 'choice' ? h('select', { required: x.required }, h('option', { value: '' }, 'Choose…'), x.options.map(o => h('option', { value: o }, o))) : x.kind === 'text' ? h('textarea', { required: x.required }) : h('input', { type: x.kind === 'phone' ? 'tel' : 'text', required: x.required }));
      const submit = async e => {
        e.preventDefault(); err.textContent = ''; send.disabled = true; send.textContent = 'Booking…';
        try {
          const r = await api('book/' + encodeURIComponent(slug), { at, name: name.value, email: email.value, guests: guests.value.split(',').map(x => x.trim()).filter(Boolean), tz, answers: asked.map(a => a.value), once });
          if (r.then) { location.href = r.then; return; }
          done(d, r.booking, r.manage);
        } catch (x) {
          send.disabled = false; send.textContent = 'Book it'; err.textContent = x.message;
          if (x.code === 'taken') err.append(' ', h('button', { type: 'button', onclick: pick }, 'See other times'));
        }
      };
      show(h('div', { className: 'card book' }, side(d, h('li', {}, h('b', {}, long(at, at + d.type.minutes * 60)), h('br'), tz.replace(/_/g, ' ')), pick),
        h('form', { className: 'pick', onsubmit: submit }, h('div', { className: 'form' }, h('h2', {}, 'Your details'), field('Name', name, true), field('Email', email, true), d.type.guests && field('Bring guests', guests),
          d.type.questions.map((x, i) => field(x.label, asked[i], x.required)), err, send))));
      (name.value ? email : name).focus();
    }
    pick();
  }

  function done(d, b, manage) {
    show(h('div', { className: 'card done' }, h('h1', {}, "You're booked"), h('p', {}, b.event + (d.host.name ? ' with ' + d.host.name : '')), h('p', { className: 'when' }, long(b.starts, b.ends)), h('p', { className: 'dim' }, tz.replace(/_/g, ' ')),
      b.meet && h('p', {}, h('a', { href: b.meet }, 'Google Meet link')), !b.meet && b.place_detail && h('p', {}, b.place_detail),
      h('p', { className: 'dim' }, b.invited && d.host.invites ? 'A calendar invitation is on its way to ' + b.email + '.' : (b.place === 'meet' && !b.meet ? (d.host.name || 'Your host') + ' will send you the Google Meet link. ' : '') + 'Keep this page: it is your record of the booking.'),
      h('p', {}, h('a', { href: manage }, 'Change or cancel'))));
  }

  async function mine(key) {
    const d = await api('m/' + encodeURIComponent(key)), b = d.booking;
    document.title = b.event;
    if (b.status === 'canceled') return show(h('div', { className: 'card done' }, h('h1', {}, 'Canceled'), h('p', {}, b.event), h('p', { className: 'dim' }, long(b.starts, b.ends)), h('p', {}, h('a', { href: to(d.host, b.slug) }, 'Book another time'))));
    const err = h('p', { className: 'err', role: 'alert' }), why = h('textarea', { maxLength: 1000 }), over = b.starts * 1000 < Date.now();
    const cancel = h('form', { hidden: true, onsubmit: async e => { e.preventDefault(); try { await api('m/' + encodeURIComponent(key) + '/cancel', { reason: why.value }); await mine(key); } catch (x) { err.textContent = x.message; } } },
      h('label', {}, 'Reason (optional)', why), h('button', { className: 'main', type: 'submit' }, 'Cancel this meeting'));
    show(h('div', { className: 'card done' }, h('h1', {}, b.event), h('p', { className: 'when' }, long(b.starts, b.ends)), h('p', { className: 'dim' }, tz.replace(/_/g, ' ')), b.meet && h('p', {}, h('a', { href: b.meet }, 'Google Meet link')), err,
      over ? h('p', { className: 'dim' }, 'This meeting has started or is over.') : h('div', { className: 'row', style: 'justify-content:center' },
        h('button', { onclick: () => picker(d, encodeURIComponent(b.slug) + '?moving=' + encodeURIComponent(key), h('li', {}, 'Now: ' + long(b.starts, b.ends)), async at => { try { await api('m/' + encodeURIComponent(key) + '/move', { at }); await mine(key); } catch (x) { fail(x, () => run()); } }) }, 'Pick another time'),
        h('button', { onclick: () => { cancel.hidden = !cancel.hidden; } }, 'Cancel')), cancel));
  }

  async function home() {
    const d = await api('home');
    document.title = d.host.name ? 'Book time with ' + d.host.name : 'Book a time';
    show(h('div', { className: 'list' }, h('div', {}, h('h1', {}, d.host.name || 'Book a time'), h('p', { className: 'dim about' }, d.host.welcome)),
      d.types.length ? d.types.map(t => h('a', { className: 'card', href: to(d.host, t.slug) }, h('b', {}, t.name), h('div', { className: 'dim' }, mins(t.minutes) + ' · ' + where(t, d.host)))) : h('p', { className: 'dim' }, 'Nothing to book right now.')));
  }

  async function poll(id) {
    const d = await api('poll/' + encodeURIComponent(id)), p = d.poll, len = p.minutes * 60;
    document.title = p.name;
    const box = p.times.map(t => h('input', { type: 'checkbox', 'aria-label': long(t, t + len) })), err = h('p', { className: 'err', role: 'alert' });
    const name = h('input', { autocomplete: 'name', required: true, name: 'name' }), email = h('input', { type: 'email', autocomplete: 'email', required: true, name: 'email' });
    const n = t => d.votes.filter(v => v.times.includes(t)).length;
    show(h('form', { className: 'card pick', onsubmit: async e => { e.preventDefault(); try { await api('poll/' + encodeURIComponent(id), { name: name.value, email: email.value, times: p.times.filter((_, i) => box[i].checked) }); await poll(id); app.prepend(h('p', { className: 'wait', role: 'status' }, 'Thanks, your times are in.')); } catch (x) { err.textContent = x.message; } } },
      h('div', {}, h('h1', {}, p.name), p.about && h('p', { className: 'dim about' }, p.about), h('p', { className: 'dim' }, mins(p.minutes) + ' · times in ' + tz.replace(/_/g, ' ')),
        p.chosen ? h('p', { className: 'when' }, 'Chosen: ' + long(p.chosen, p.chosen + len)) : !p.open && h('p', {}, 'This poll is closed.')),
      h('table', {}, h('thead', {}, h('tr', {}, h('th', {}, 'Time'), h('th', {}, 'Votes'), p.open && h('th', {}, 'Works for you'))), h('tbody', {}, p.times.map((t, i) => h('tr', {}, h('td', {}, long(t, t + len)), h('td', {}, String(n(t))), p.open && h('td', { className: 'c' }, box[i]))))),
      p.open && h('div', { className: 'form' }, h('label', {}, 'Name *', name), h('label', {}, 'Email *', email), err, h('button', { className: 'main', type: 'submit' }, 'Send my times'))));
  }
  const run = () => (!parts.length ? home() : parts[0] === 'm' ? mine(decodeURIComponent(parts[1] || '')) : parts[0] === 'poll' ? poll(parts[1] || '') : book(decodeURIComponent(parts[0]))).catch(e => fail(e, e.code === 'not_found' || e.code === 'link_used' ? null : run));
  run();
})();
