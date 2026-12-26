// Craft > Scheduling: pages people book time on (api/bookings, docs/design/scheduling.md).
// Mounted by app.js (_craftBuiltin). Every section has an address: mount() is given it.
(function () {
  'use strict';
  const { h, btn, call, press, dialog, field, input, select, check, tabs, empty, copy, isPrivate } = window.AmuxKit;
  const A = '/api/bookings', DAYS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
  const COLORS = [['accent', 'Blue'], ['orange', 'Orange'], ['green', 'Green'], ['purple', 'Purple'], ['pink', 'Pink'], ['cyan', 'Cyan'], ['red', 'Red']];
  const PLACES = [['meet', 'Google Meet'], ['phone', 'Phone call'], ['place', 'In person'], ['link', 'Another link']];
  const SECTIONS = [['', 'Event types'], ['meetings', 'Meetings'], ['hours', 'Hours'], ['polls', 'Polls'], ['settings', 'Settings']];
  let el = null, nav = null, at = '', d = null, show = 'upcoming', gen = 0;
  const zones = () => (Intl.supportedValuesOf ? Intl.supportedValuesOf('timeZone') : ['UTC']);
  const zone = v => { const z = zones(); if (!z.includes(v)) z.unshift(v); return z.map(x => [x, x.replace(/_/g, ' ')]); };
  const fmt = (t, o) => new Date(t * 1000).toLocaleString(undefined, o);
  const when = (a, b) => fmt(a, { weekday: 'short', month: 'short', day: 'numeric' }) + ', ' + fmt(a, { hour: 'numeric', minute: '2-digit' }) + ' to ' + fmt(b, { hour: 'numeric', minute: '2-digit' });
  const mins = m => m % 60 ? (m > 60 ? Math.floor(m / 60) + ' hr ' : '') + m % 60 + ' min' : m / 60 + ' hr';
  const link = path => (d.base || location.origin) + path;
  const hm = m => String(Math.floor(m / 60)).padStart(2, '0') + ':' + String(m % 60).padStart(2, '0');
  const un = s => { const [a, b] = s.split(':'); return a * 60 + +b; };

  async function load() {
    const my = ++gen;
    try { const r = await call(A); if (my !== gen || !el) return; d = r; draw(); }
    catch (e) { if (my === gen && el) el.replaceChildren(empty('Scheduling could not load', e.message, btn('Try again', load))); }
  }
  const go = s => { at = s; nav(s); draw(); };
  function draw() {
    if (!el || !d) return;
    const body = { '': types, meetings, hours, polls, settings }[at] || types;
    el.replaceChildren(h('div', { class: 'ck-row' }, h('h1', {}, 'Scheduling'), h('span', { class: 'craft-gap' }), btn('', () => window.open(link(d.front.startsWith('/pub/') ? d.front : '/'), '_blank', 'noopener'), { icon: 'external-link', name: 'View your booking page' }), btn('New', () => edit(null), { icon: 'plus', cls: 'primary', name: 'New event type' })),
      tabs(SECTIONS, at, go, 'Scheduling section'), body());
  }

  function types() {
    if (!d.types.length) return empty('Let people book time with you', 'Make an event type, like a 30 minute call. People pick a free time and it goes on your calendar.', btn('New event type', () => edit(null), { cls: 'primary', icon: 'plus' }));
    return h('div', { class: 'ck-list' }, !d.settings.account && note(), isPrivate(link('/')) && away(), d.types.map(t => {
      const url = link(d.front + t.slug);
      return h('div', { class: 'ck-card ck-item' + (t.active ? '' : ' ck-off'), style: '--tone:var(--' + t.color + ')', 'data-type': t.slug },
        h('div', { class: 'ck-grow' }, h('b', {}, t.name), h('div', {}, [mins(t.minutes), (PLACES.find(p => p[0] === t.place) || [])[1], t.seats > 1 ? 'Group of ' + t.seats : 'One-on-one', t.unlisted && 'Unlisted'].filter(Boolean).join(' · ')), h('div', {}, url.replace(/^https:\/\//, ''))),
        h('div', { class: 'ck-row' }, h('button', { type: 'button', class: 'btn', role: 'switch', 'aria-checked': String(t.active), 'aria-label': t.name + ' takes bookings', onclick: press(async () => { await call(A + '/types/' + t.id, 'PATCH', { active: !t.active }); await load(); }) }, t.active ? 'On' : 'Off'),
          btn('Copy link', () => copy(url, 'Link copied'), { icon: 'link', disabled: !t.active }), btn('One-time link', press(() => once(t)), { name: 'One-time link for ' + t.name }), btn('Edit', () => edit(t), { icon: 'pencil' })));
    }));
  }
  const away = () => h('div', { class: 'ck-card ck-row' }, h('span', { class: 'ck-grow', style: 'flex-basis:220px' }, 'Only people on your own network can open these links. Add a domain to share them with anyone.'), btn('Add a domain', () => go('settings')));
  const note = () => h('div', { class: 'ck-card ck-row' }, h('span', { class: 'ck-grow', style: 'flex-basis:220px' }, 'Bookings are kept in amux only: guests get no invitation and no Google Meet link. Choose a Google account to put them on your calendar.'), btn('Choose a calendar', () => go('settings')));
  async function once(t) {
    const r = await call(A + '/types/' + t.id + '/link', 'POST', {}), url = link(r.path);
    dialog('One-time link', [h('p', {}, 'This link books “' + t.name + '” once, even while its page is off.'), h('code', { class: 'ck-code' }, url)], { extra: btn('Copy link', () => copy(url, 'Link copied'), { icon: 'copy', cls: 'primary' }) });
    load();
  }

  function edit(t) {
    const v = Object.assign({ name: '', slug: '', about: '', color: 'accent', place: d.settings.account ? 'meet' : 'phone', place_detail: '', schedule: '', minutes: 30, every: 30, before: 0, after: 0, notice: 240, days: 60, per_day: 0, seats: 1, guests: true, then: '', active: true, unlisted: false, questions: [{ label: 'Anything that will help prepare for our meeting?', kind: 'text', required: false, options: [] }] }, t || {});
    const n = (k, o) => input(v[k], Object.assign({ type: 'number', min: 0, inputmode: 'numeric' }, o));
    const f = { name: input(v.name, { required: true, name: 'name', placeholder: 'Intro call' }), slug: input(v.slug, { name: 'slug', placeholder: 'made from the name' }), about: h('textarea', { class: 'input', rows: 3, value: v.about }), color: select(v.color, COLORS), place: select(v.place, PLACES, { name: 'place' }), place_detail: input(v.place_detail),
      schedule: select(v.schedule, [['', 'Default hours'], ...d.schedules.map(s => [s.id, s.name])]), minutes: n('minutes', { min: 5, max: 720, required: true, name: 'minutes' }), every: n('every', { min: 5 }), before: n('before'), after: n('after'), notice: select(v.notice, opts(v.notice, [[0, 'None'], [60, '1 hour'], [240, '4 hours'], [720, '12 hours'], [1440, '1 day'], [2880, '2 days'], [10080, '1 week']], 'minutes')), days: n('days', { min: 1, max: 360 }), per_day: n('per_day'), seats: n('seats', { min: 1, max: 1000 }), then: input(v.then, { type: 'url', placeholder: 'https://' }) };
    const flags = { guests: check('Guests can bring others', v.guests), unlisted: check('Hide from my page, bookable by link', v.unlisted), active: check('Takes bookings', v.active) };
    const qs = h('div', { class: 'ck-list' }), ask = q => { const row = h('div', { class: 'ck-card ck-list' }, field('Question', input(q.label, { 'data-q': 'label' })), h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow' }, select(q.kind || 'line', [['line', 'Short answer'], ['text', 'Long answer'], ['phone', 'Phone number'], ['choice', 'Pick one']], { 'data-q': 'kind', 'aria-label': 'Kind of answer', onchange: e => { opt.hidden = e.target.value !== 'choice'; } })), check('Required', q.required), btn('', () => row.remove(), { icon: 'trash-2', name: 'Remove question' }))), opt = field('Choices, separated by commas', input((q.options || []).join(', '), { 'data-q': 'options' })); opt.hidden = q.kind !== 'choice'; row.append(opt); qs.append(row); };
    v.questions.forEach(ask);
    const del = t && btn('Delete', async () => { if (await window.showConfirm('Delete “' + t.name + '”? Meetings already booked stay.', 'Delete', true)) press(async () => { await call(A + '/types/' + t.id, 'DELETE'); box.close(); await load(); })(); }, { icon: 'trash-2', cls: 'danger' });
    const more = (title, ...k) => h('details', {}, h('summary', {}, title), k);
    const box = dialog(t ? 'Edit event type' : 'New event type', [field('Name', f.name), h('div', { class: 'ck-two' }, field('Length in minutes', f.minutes), field('Where', f.place)), field('Address, number or link', f.place_detail, 'Guests see an address on the page, and a number or link in their invitation.'), field('Hours', f.schedule), flags.active,
      more('Description and look', field('Description', f.about), h('div', { class: 'ck-two' }, field('Color', f.color), field('Link name', f.slug)), flags.unlisted),
      more('Limits and buffers', h('div', { class: 'ck-two' }, field('Start times every (minutes)', f.every), field('Least notice', f.notice), field('Free minutes before', f.before), field('Free minutes after', f.after), field('Days ahead', f.days), field('Most in a day', f.per_day, '0 for no limit'), field('Seats', f.seats, 'More than 1 makes it a group event'))),
      more('Questions for guests', flags.guests, qs, btn('Add a question', () => ask({ label: '' }), { icon: 'plus' })), more('After booking', field('Send guests to this page', f.then, 'Leave empty to show the confirmation'))],
    { wide: true, label: t ? 'Save' : 'Create', extra: del, save: async close => {
      const o = {}; for (const [k, x] of Object.entries(f)) o[k] = ['minutes', 'every', 'before', 'after', 'notice', 'days', 'per_day', 'seats'].includes(k) ? Number(x.value) : x.value.trim();
      for (const [k, x] of Object.entries(flags)) o[k] = x.querySelector('input').checked;
      const val = (r, k) => r.querySelector('[data-q=' + k + ']').value;
      o.questions = [...qs.children].map(r => ({ label: val(r, 'label').trim(), kind: val(r, 'kind'), required: r.querySelector('input[type=checkbox]').checked, options: val(r, 'options').split(',').map(x => x.trim()).filter(Boolean) })).filter(q => q.label);
      await call(A + '/types' + (t ? '/' + t.id : ''), t ? 'PATCH' : 'POST', o); close(); at = ''; nav(''); await load();
    } });
  }
  const opts = (v, list, unit) => list.some(x => x[0] === v) ? list : [[v, v + ' ' + unit], ...list];

  function meetings() {
    const box = h('div', { class: 'ck-list' }, h('p', { class: 'craft-note' }, 'Loading…'));
    const fill = async () => {
      try {
        const r = await call(A + '/meetings?show=' + show);
        box.replaceChildren(...(r.meetings.length ? r.meetings.map(row) : [empty('No ' + show + ' meetings', 'Meetings people book show up here.')]));
      } catch (e) { box.replaceChildren(empty('Meetings could not load', e.message, btn('Try again', fill))); }
    };
    const row = m => h('div', { class: 'ck-card ck-item', 'data-meeting': m.id }, h('div', { class: 'ck-grow' }, h('b', {}, m.name), h('div', {}, m.type_name + ' · ' + m.email + (m.guests.length ? ' and ' + m.guests.length + ' more' : '')), h('div', {}, when(m.starts, m.ends) + (m.moved_from ? ' (moved)' : '')), m.reason && h('div', {}, 'Reason: ' + m.reason),
      m.answers.filter(a => a[1]).map(a => h('div', {}, a[0] + ' ' + a[1])), m.calendar === 'failed' && h('div', { class: 'ck-err' }, 'Not on your calendar: ' + m.calendar_error), m.calendar === 'none' && show === 'upcoming' && h('div', {}, 'Not on a calendar. The guest got no invitation' + (m.meet ? '.' : ' and no video link.'))),
    h('div', { class: 'ck-row' }, (m.calendar === 'failed' || m.calendar === 'none' && show === 'upcoming' && d.settings.account) && btn(m.calendar === 'none' ? 'Put on calendar' : 'Try the calendar again', press(async () => { const r = await call(A + '/meetings/' + m.id + '/calendar', 'POST', {}); window.showToast(r.calendar === 'ok' ? 'On your calendar' : 'Still failing: ' + r.error); await fill(); })), m.meet && show === 'upcoming' && btn('Join', () => window.open(m.meet, '_blank', 'noopener'), { icon: 'video' }),
      show === 'upcoming' && btn('Cancel', () => { const why = h('textarea', { class: 'input', rows: 3 }); dialog('Cancel this meeting?', [h('p', {}, m.name + ', ' + when(m.starts, m.ends) + (m.calendar === 'ok' && d.settings.invite ? '. Google tells the guest.' : '. amux does not tell the guest, so let them know.')), field('Reason (optional)', why)], { label: 'Cancel meeting', save: async close => { await call(A + '/meetings/' + m.id + '/cancel', 'POST', { reason: why.value }); close(); await fill(); } }); })));
    fill();
    return h('div', { class: 'ck-list' }, tabs([['upcoming', 'Upcoming'], ['past', 'Past'], ['canceled', 'Canceled']], show, v => { show = v; draw(); }, 'Which meetings'), box);
  }

  function hours() {
    const list = d.schedules.length ? d.schedules : [];
    if (!list.length) return empty('No hours yet', 'Your first event type brings Monday to Friday, 9 to 5. You can change them here.', btn('New event type', () => edit(null), { cls: 'primary' }));
    return h('div', { class: 'ck-list' }, list.map(s => h('div', { class: 'ck-card ck-item' }, h('div', { class: 'ck-grow' }, h('b', {}, s.name + (s.default ? ' (default)' : '')), h('div', {}, s.tz.replace(/_/g, ' ')), s.weekly.map((x, i) => x.length ? h('div', {}, DAYS[i].slice(0, 3) + ' ' + x.map(p => hm(p[0]) + ' to ' + hm(p[1])).join(', ')) : null)), btn('Edit', () => editHours(s), { icon: 'pencil' }))), h('div', {}, btn('New hours', () => editHours(null), { icon: 'plus' })));
  }
  function editHours(s) {
    const v = JSON.parse(JSON.stringify(s || Object.assign({}, d.schedules.find(x => x.default) || d.schedules[0], { id: '', name: '', default: false, dates: {} })));
    const name = input(v.name, { required: true, placeholder: 'Mornings' }), tz = select(v.tz, zone(v.tz)), def = check('Use these by default', v.default);
    const spans = (list, label) => { const box = h('div', { class: 'ck-spans' }); const add = p => { const r = h('div', { class: 'ck-row' }, input(hm(p[0]), { type: 'time', step: 300, 'aria-label': label + ' from' }), 'to', input(p[1] === 1440 ? '23:59' : hm(p[1]), { type: 'time', step: 300, 'aria-label': label + ' to' }), btn('', () => { r.remove(); off(); }, { icon: 'x', name: 'Remove these hours' })); box.append(r); off(); }; const none = h('span', { class: 'craft-dim' }, 'Unavailable'), off = () => { if (box.querySelector('.ck-row')) none.remove(); else box.append(none); }; list.forEach(add); off();
      return { box, add: () => add([540, 1020]), get: () => [...box.querySelectorAll('.ck-row')].map(r => { const [a, b] = r.querySelectorAll('input'); return [un(a.value || '0:0'), b.value === '23:59' ? 1440 : un(b.value || '0:0')]; }) }; };
    const week = v.weekly.map((l, i) => spans(l, DAYS[i]));
    const dates = h('div', { class: 'ck-list' }), rows = new Map(), addDate = (day, l) => { if (rows.has(day)) return; const sp = spans(l, day), r = h('div', { class: 'ck-hours' }, h('b', {}, day.slice(5)), sp.box, h('div', { class: 'ck-row' }, btn('', sp.add, { icon: 'plus', name: 'Add hours on ' + day }), btn('', () => { rows.delete(day); r.remove(); }, { icon: 'trash-2', name: 'Remove ' + day }))); rows.set(day, sp); dates.append(r); };
    Object.entries(v.dates || {}).forEach(([k, l]) => addDate(k, l));
    const pick = input('', { type: 'date', 'aria-label': 'Date' });
    const box = dialog(s ? 'Edit hours' : 'New hours', [field('Name', name), field('Time zone', tz), h('h3', {}, 'Every week'), week.map((w, i) => h('div', { class: 'ck-hours' }, h('b', {}, DAYS[i].slice(0, 3)), w.box, btn('', w.add, { icon: 'plus', name: 'Add hours on ' + DAYS[i] }))), h('h3', {}, 'One date'), h('p', { class: 'craft-dim' }, 'A date here uses its own hours. Remove them all to take the day off.'), dates, h('div', { class: 'ck-row' }, pick, btn('Add date', () => { if (pick.value) addDate(pick.value, [[540, 1020]]); }, { icon: 'plus' })), !v.default && def],
      { wide: true, extra: s && !s.default && btn('Delete', press(async () => { await call(A + '/schedules/' + s.id, 'DELETE'); box.close(); await load(); }), { icon: 'trash-2', cls: 'danger' }), save: async close => {
        const o = { id: v.id, name: name.value.trim(), tz: tz.value, weekly: week.map(w => w.get()), dates: Object.fromEntries([...rows].map(([k, x]) => [k, x.get()])), default: v.default || def.querySelector('input').checked };
        await call(A + '/schedules' + (s ? '/' + s.id : ''), s ? 'PUT' : 'POST', o); close(); await load();
      } });
  }

  function polls() {
    if (!d.polls.length) return empty('Find a time that suits a group', 'Offer a few times, share the link, and pick the one with the most votes.', btn('New poll', newPoll, { cls: 'primary', icon: 'plus' }));
    return h('div', { class: 'ck-list' }, h('div', {}, btn('New poll', newPoll, { icon: 'plus' })), d.polls.map(({ poll: p, votes }) => h('div', { class: 'ck-card ck-list' }, h('div', { class: 'ck-row' }, h('b', { class: 'ck-grow' }, p.name + (p.chosen ? ', time chosen' : p.open ? '' : ', closed')), btn('Copy link', () => copy(link('/pub/book/poll/' + p.id), 'Link copied'), { icon: 'link' }),
      btn('', async () => { if (await window.showConfirm('Delete this poll and its votes?', 'Delete', true)) press(async () => { await call(A + '/polls/' + p.id, 'DELETE'); await load(); })(); }, { icon: 'trash-2', name: 'Delete ' + p.name })),
    window.AmuxKit.table(['Time', 'Votes', 'Who', ''], p.times.map(t => { const w = votes.filter(v => v.times.includes(t)); return [when(t, t + p.minutes * 60), String(w.length), w.map(v => v.name).join(', '), p.chosen === t ? 'Chosen' : p.open ? btn('Choose', press(async () => { await call(A + '/polls/' + p.id, 'PATCH', { chosen: t }); await load(); }), { cls: 'btn-sm' }) : '']; }), { num: [1] }))));
  }
  function newPoll() {
    const name = input('', { required: true, placeholder: 'Planning day' }), about = h('textarea', { class: 'input', rows: 2 }), len = input(60, { type: 'number', min: 5, max: 720 }), list = h('div', { class: 'ck-list' });
    const add = () => { const t = new Date(Date.now() + 86400000 * (list.children.length + 1)); t.setHours(10, 0, 0, 0); const r = h('div', { class: 'ck-row' }, input(new Date(t - t.getTimezoneOffset() * 60000).toISOString().slice(0, 16), { type: 'datetime-local', 'aria-label': 'Time' }), btn('', () => r.remove(), { icon: 'x', name: 'Remove this time' })); list.append(r); };
    add(); add(); add();
    dialog('New poll', [field('Name', name), field('Details (optional)', about), field('Length in minutes', len), h('h3', {}, 'Times to offer'), list, h('div', {}, btn('Add a time', add, { icon: 'plus' }))], { label: 'Create poll', save: async close => {
      const times = [...list.querySelectorAll('input')].map(i => Math.floor(new Date(i.value) / 1000)).filter(Boolean);
      const r = await call(A + '/polls', 'POST', { name: name.value.trim(), about: about.value, minutes: Number(len.value), times, tz: Intl.DateTimeFormat().resolvedOptions().timeZone }); close(); copy(link('/pub/book/poll/' + r.poll.id), 'Poll made and its link copied'); await load();
    } });
  }

  function settings() {
    const s = d.settings, granted = d.accounts.filter(a => a.calendar), name = input(s.name, { placeholder: 'Your name' }), welcome = h('textarea', { class: 'input', rows: 3, value: s.welcome });
    const account = select(s.account, [['', 'amux only'], ...granted.map(a => [a.account, a.account])]), invite = check('Google emails guests an invitation, and tells them about changes', s.invite);
    const domains = h('div', { class: 'ck-list' });
    window._domainsPanel(domains, { use: 'scheduling', changed: load });
    const boxes = granted.map(a => check(a.account, !s.check || s.check.includes(a.account)));
    return h('div', { class: 'ck-list' }, h('div', { class: 'ck-card ck-list' }, field('Name on your page', name), field('Welcome message', welcome), field('Put bookings on', account, granted.length ? '' : 'Connect a Google account in Connectors first.'), invite, granted.length ? h('b', {}, 'Events on these calendars make a time busy') : null, boxes, h('div', {}, btn('Save', press(async () => {
      const on = granted.filter((_, i) => boxes[i].querySelector('input').checked).map(a => a.account);
      await call(A + '/settings', 'PUT', { name: name.value.trim(), welcome: welcome.value, account: account.value, invite: invite.querySelector('input').checked, check: on.length === granted.length ? null : on }); window.showToast('Saved'); await load();
    }), { cls: 'primary' }))), h('div', { class: 'ck-card ck-list' }, h('h2', {}, 'Your own domain'), domains));
  }

  window.AmuxScheduling = { mount(root, path, go_) { el = root; nav = go_; at = SECTIONS.some(s => s[0] === path) ? path : ''; if (d) draw(); else el.replaceChildren(h('p', { class: 'craft-note' }, 'Loading…')); load(); }, leave() { el = null; gen++; },
    // Not over the Settings form: its answers are not saved until Save.
    refresh() { if (el && at !== 'settings') return load(); }, crumb: p => (SECTIONS.find(s => s[0] === p && p) || [])[1] };
})();
