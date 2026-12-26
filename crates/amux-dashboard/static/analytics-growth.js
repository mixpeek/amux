// The Analytics tab's second half: where people come from and what brought them
// (attribution, outreach, links, goals), who they are (groups), and how it went for them
// (recordings, errors, speed, surveys). analytics.js mounts these and hands them `x`.
(function () {
  'use strict';
  const { h, btn, press, dialog, field, input, select, check, empty, table, num, copy, call } = window.AmuxKit;
  const pct = (a, b) => b ? (100 * a / b).toFixed(1) + '%' : '0%', secs = s => Math.floor(s / 60) + 'm ' + Math.round(s % 60) + 's';
  const money = n => n ? num(Math.round(n * 100) / 100) : '', stat = (t, v, sub) => h('div', { class: 'ck-card ck-stat' }, h('span', { class: 'craft-dim' }, t), h('b', {}, v), sub && h('span', { class: 'craft-dim' }, sub));
  const link = (text, onclick) => h('button', { type: 'button', class: 'ck-link', onclick }, text);
  const meter = (n, top, inside) => h('div', { class: 'ck-meter' }, h('i', { style: 'width:' + (top ? 100 * n / top : 0) + '%' }), inside);
  const copyOf = v => JSON.parse(JSON.stringify(v));

  // ── Where people come from ──
  const MODELS = [['last', 'Last visit gets it'], ['first', 'First visit gets it'], ['linear', 'Shared evenly'], ['decay', 'More to recent visits'], ['position', 'Most to first and last']];
  const BY = [['channel', 'Channel'], ['source', 'Source'], ['campaign', 'Campaign'], ['content', 'Content'], ['page', 'Landing page']];
  let how = { model: 'last', by: 'channel', window: 90 };
  function channels(box, x) {
    const out = h('div', { class: 'ck-list' }), ask = () => x.fill(out, () => x.api('/attribution', 'POST', Object.assign({ days: x.days() }, how)), paint);
    const set = k => e => { how[k] = k === 'window' ? Number(e.target.value) : e.target.value; ask(); };
    const paint = r => {
      const top = Math.max(1, ...r.rows.map(l => l.people)), some = r.goals.length, wait = r.median_ms;
      return [x.partial(r), !some && h('div', { class: 'ck-card ck-row' }, h('span', { class: 'ck-grow' }, 'Add a goal, like a sign-up or a payment, to see what brings it.'), btn('Add a goal', () => editGoal(null, x, ask), { cls: 'primary', icon: 'plus' })),
        some ? h('div', { class: 'ck-stats' }, ...r.goals.map(g => stat(g.name, num(g.done), num(g.people) + (g.people === 1 ? ' person' : ' people') + (g.value ? ' · worth ' + money(g.value) : ''))), wait != null && stat('Usually takes', wait < 36e5 ? Math.round(wait / 6e4) + ' min' : wait < 864e5 ? (wait / 36e5).toFixed(1) + ' hr' : (wait / 864e5).toFixed(1) + ' days', 'from first visit to goal')) : null,
        r.rows.length ? h('div', { class: 'ck-card', 'data-credit': how.by }, table([BY.find(b => b[0] === how.by)[1], 'People', 'Visits', ...(some ? ['Goals', 'Rate', 'Value'] : [])], r.rows.map(l => [meter(l.people, top, h('span', {}, l.name)), num(l.people), num(l.visits), ...(some ? [num(Math.round(l.done * 10) / 10), l.rate == null ? '' : pct(l.rate, 1), money(l.value)] : [])]), { num: [1, 2, 3, 4, 5] })) : empty('No visits in this time', 'Pick more days.'),
        r.not_known ? h('p', { class: 'craft-dim' }, num(r.not_known) + ' of these goals came from somebody whose visit was not seen, such as a server event sent with an id the website never used.') : null,
        r.paths.length ? h('div', { class: 'ck-card' }, h('h2', {}, 'The way there'), table(['Channels, in order', 'Goals', 'Value'], r.paths.map(p => [p.path.join(' → '), num(p.n), money(p.value)]), { num: [1, 2] })) : null];
    };
    box.append(h('div', { class: 'ck-row ck-tools' }, h('div', {}, x.range(ask)), h('div', {}, select(how.by, BY, { 'aria-label': 'Split by', onchange: set('by') })), h('div', {}, select(how.model, MODELS, { 'aria-label': 'Who gets the credit', onchange: set('model') })), h('div', {}, select(how.window, [[7, 'Within 7 days'], [30, 'Within 30 days'], [90, 'Within 90 days']], { 'aria-label': 'How long before', onchange: set('window') })), btn('Goals', () => x.go('goals'), { icon: 'target' })), out);
    ask(); x.live(ask);
  }

  // ── What we sent, and what it brought ──
  function reach(box, x) {
    const out = h('div', { class: 'ck-list' }), ask = () => x.fill(out, () => x.api('/reach', 'POST', { days: x.days() }), r => {
      const seq = r.sequences, posts = r.posts, sum = (l, k) => l.reduce((a, v) => a + (v[k] || 0), 0), imp = m => { const v = m && (m.impressions ?? m.views ?? m.viewCount ?? m.reach); return v == null ? '' : num(Number(v)); };
      if (!seq.length && !posts.length) return empty('Nothing went out in this time', 'Sequences and social posts show up here with the visits they bring.');
      const name = v => h('div', {}, h('b', {}, v.name), h('div', { class: 'craft-dim' }, v.channels.join(', ')));
      return [h('div', { class: 'ck-stats' }, stat('Messages sent', num(sum(seq, 'sent'))), stat('Replied', num(sum(seq, 'replied'))), stat('Posts', num(posts.length)), stat('Came to the site', num(sum(seq, 'came') + sum(posts, 'came'))), stat('Reached a goal', num(sum(seq, 'done') + sum(posts, 'done')), r.goals ? '' : 'No goals yet')),
        seq.length ? h('div', { class: 'ck-card', 'data-reach': 'sequences' }, h('h2', {}, 'Outreach'), table(['Sequence', 'Sent', 'People', 'Replied', 'Booked', 'Visited', 'Goals', 'Value'], seq.flatMap(v => [[name(v), num(v.sent), num(v.people), num(v.replied) + ' · ' + pct(v.replied, v.people), num(v.booked), num(v.came) + ' · ' + pct(v.came, v.people), num(v.done), money(v.value)], ...(v.steps.length > 1 ? v.steps.map(s => [h('span', { class: 'craft-dim' }, 'Step ' + s.step), num(s.sent), num(s.people), '', '', num(s.came), num(s.done), money(s.value)]) : [])]), { num: [1, 2, 3, 4, 5, 6, 7] })) : null,
        posts.length ? h('div', { class: 'ck-card', 'data-reach': 'posts' }, h('h2', {}, 'Social posts'), table(['Post', 'Seen', 'Visited', 'Goals', 'Value'], posts.map(v => [h('div', {}, /^https?:/.test(v.url) ? h('a', { href: v.url, target: '_blank', rel: 'noopener' }, v.name || 'Post') : v.name || 'Post', h('div', { class: 'craft-dim' }, v.platform + ' · ' + v.account + ' · ' + x.stamp(v.at))), imp(v.metrics), v.tracked ? num(v.came) : h('span', { class: 'craft-dim', title: 'It has no link to one of your sites' }, 'no link'), num(v.done), money(v.value)]), { num: [1, 2, 3, 4] })) : null,
        h('p', { class: 'craft-dim' }, 'Links to your own sites are tracked by themselves in sequences, direct messages and posts. A visit counts when the page opens in a browser, so mail scanners are not counted. A visit is from the link sent to someone; it may be a colleague they forwarded it to.')];
    });
    box.append(h('div', { class: 'ck-row ck-tools' }, h('div', {}, x.range(ask))), out); ask(); x.live(ask);
  }

  function links(box, x) {
    const site = (x.p().site && 'https://' + x.p().site + '/') || '', url = input(site, { name: 'url', type: 'url', placeholder: 'https://example.com/pricing' }), src = input('', { name: 'source', placeholder: 'podcast' }), med = input('', { name: 'medium', placeholder: 'referral', list: 'ck-mediums' }), camp = input('', { name: 'campaign', placeholder: 'spring-launch' }), con = input('', { name: 'content', placeholder: 'episode-12' }), out = h('div', {});
    box.append(h('div', { class: 'ck-card ck-list' }, h('h2', {}, 'Make a tracked link'), h('p', { class: 'craft-dim' }, 'For an ad, a talk, a partner or a newsletter. Links in amux’s own emails, messages and posts are tracked without this.'), field('Page', url), h('div', { class: 'ck-two' }, field('Where it will be', src), field('Kind of place', med, 'email, social, cpc, referral, affiliate')), h('div', { class: 'ck-two' }, field('Campaign', camp), field('Version (optional)', con)), h('datalist', { id: 'ck-mediums' }, ['email', 'social', 'cpc', 'paid_social', 'referral', 'affiliate', 'display'].map(v => h('option', { value: v }))),
      h('div', {}, btn('Make the link', press(async () => { const r = await call('/api/analytics/links', 'POST', { url: url.value, source: src.value, medium: med.value, campaign: camp.value, content: con.value }); out.replaceChildren(h('div', { class: 'ck-list' }, h('code', { class: 'ck-code', 'data-link': '1' }, r.url), h('div', { class: 'ck-row' }, btn('Copy', () => copy(r.url), { icon: 'copy' }), h('span', { class: 'craft-dim' }, 'Visits will count as ' + r.channel)))); }), { cls: 'primary', icon: 'link' })), out));
  }

  function goals(box, x) {
    const draw = () => x.fill(box, () => x.api('/saved?kind=goal'), r => [h('div', { class: 'ck-row' }, btn('New goal', () => editGoal(null, x, draw), { icon: 'plus', cls: 'primary' })), ...(r.saved.length ? r.saved.map(s => h('div', { class: 'ck-card ck-item', 'data-goal': s.body.name }, h('div', { class: 'ck-grow' }, h('b', {}, s.body.name), h('div', {}, x.label(s.body.step.event) + (s.body.value_prop ? ' · worth its ' + s.body.value_prop : s.body.value ? ' · worth ' + num(s.body.value) : ''))), btn('Edit', () => editGoal(s, x, draw), { icon: 'pencil' }))) : [empty('Say what you want people to do', 'A sign-up, a payment, a booked call. Every channel, sequence and post is then measured by how many it brings.')])]);
    draw();
  }
  const remove = (s, x, box, done) => btn('Delete', async () => { if (await window.showConfirm('Delete “' + (s.body.name || s.body.key) + '”?', 'Delete', true)) press(async () => { await x.api('/saved/' + s.id, 'DELETE'); box().close(); done(); })(); }, { icon: 'trash-2', cls: 'danger' });
  const keep = (s, x, kind, body) => x.api('/saved' + (s ? '/' + s.id : ''), s ? 'PUT' : 'POST', { kind, body });
  function editGoal(s, x, done) {
    const g = copyOf(s ? s.body : { name: '', step: { event: '', filters: [] }, value: 0, value_prop: '' }); g.step.filters = g.step.filters || [];
    const name = input(g.name, { name: 'name', required: true, placeholder: 'Signed up' }), ev = input(g.step.event, { name: 'event', list: 'ck-events', required: true, placeholder: 'signed_up' }), val = input(g.value || '', { name: 'value', type: 'number', min: 0, step: 'any' }), prop = input(g.value_prop, { name: 'value_prop', list: 'ck-props', placeholder: 'amount' });
    const d = dialog(s ? 'Edit goal' : 'New goal', [field('Name', name), field('It counts when this event happens', ev), h('b', {}, 'Only when'), x.filters(g.step.filters, () => {}), h('div', { class: 'ck-two' }, field('Each is worth', val), field('Or read it from', prop, 'A property of the event, like an order’s amount')), ...x.lists()], { extra: s && remove(s, x, () => d, done), save: async close => { Object.assign(g, { name: name.value.trim(), value: Number(val.value) || 0, value_prop: prop.value.trim() }); g.step.event = ev.value.trim(); await keep(s, x, 'goal', g); close(); done(); } });
  }

  // ── Groups of people ──
  const KIND = [['did', 'Did'], ['did_not', 'Did not do'], ['is', 'Is']];
  const says = r => r.kind === 'is' ? r.filter.key + ' ' + (r.filter.op || 'is').replace('_', ' ') + ' ' + (r.filter.value || '') : (r.kind === 'did' ? 'did ' : 'did not do ') + r.step.event + (r.kind === 'did' && r.times > 1 ? ' ' + r.times + ' times' : '') + ' in ' + r.days + ' days';
  function groups(box, x) {
    const draw = () => x.fill(box, () => x.api('/saved?kind=cohort'), r => [h('div', { class: 'ck-row' }, btn('New group', () => editGroup(null, x, draw), { icon: 'plus', cls: 'primary' })), ...(r.saved.length ? r.saved.map(s => { const n = h('span', { class: 'craft-dim' }, '…'); x.api('/cohort', 'POST', s.body).then(c => { n.textContent = num(c.n) + (c.n === 1 ? ' person' : ' people'); }, e => { n.textContent = e.message; }); return h('div', { class: 'ck-card ck-item', 'data-group': s.body.name }, h('div', { class: 'ck-grow' }, h('b', {}, s.body.name), h('div', {}, [...s.body.rules.map(says), ...(s.body.people.length ? [num(s.body.people.length) + ' listed'] : [])].join(s.body.any ? ', or ' : ', and '))), n, btn('Edit', () => editGroup(s, x, draw), { icon: 'pencil' })); }) : [empty('Look at some people at a time', 'People who came back twice this week, or everyone on a plan. Use a group as a filter in any chart, or to choose who gets a flag.')])]);
    draw();
  }
  function editGroup(s, x, done) {
    const g = copyOf(s ? s.body : { name: '', any: false, rules: [{ kind: 'did', step: { event: '' }, times: 1, days: 30, filter: { key: '', op: 'is', value: '' } }], people: [] });
    const name = input(g.name, { name: 'name', required: true, placeholder: 'Active this week' }), who = h('textarea', { class: 'input', rows: 2, value: g.people.join('\n') }), rs = h('div', { class: 'ck-list' }), any = select(g.any ? '1' : '', [['', 'Every rule fits'], ['1', 'Any rule fits']], { 'aria-label': 'How the rules combine', onchange: e => { g.any = !!e.target.value; } }), n = h('span', { class: 'craft-dim', role: 'status' });
    const paint = () => rs.replaceChildren(...g.rules.map((r, i) => { r.step = r.step || { event: '' }; r.filter = r.filter || { key: '', op: 'is', value: '' }; return h('div', { class: 'ck-card ck-list' }, h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow' }, select(r.kind, KIND, { 'aria-label': 'Rule', onchange: e => { r.kind = e.target.value; paint(); } })), btn('', () => { g.rules.splice(i, 1); paint(); }, { icon: 'x', name: 'Remove rule' })),
      r.kind === 'is' ? x.filters([r.filter], () => {}, true) : [input(r.step.event, { list: 'ck-events', placeholder: 'Event', 'aria-label': 'Event', oninput: e => { r.step.event = e.target.value.trim(); } }), h('div', { class: 'ck-two' }, r.kind === 'did' && field('At least this many times', input(r.times || 1, { type: 'number', min: 1, oninput: e => { r.times = Number(e.target.value); } })), field('In the last days', input(r.days || 30, { type: 'number', min: 1, max: 3650, oninput: e => { r.days = Number(e.target.value); } })))]); }), btn('Add a rule', () => { g.rules.push({ kind: 'did', step: { event: '' }, times: 1, days: 30, filter: { key: '', op: 'is', value: '' } }); paint(); }, { icon: 'plus' }));
    paint();
    const read = () => Object.assign(g, { name: name.value.trim() || 'Untitled', people: who.value.split(/[\n,]+/).map(t => t.trim()).filter(Boolean) });
    const d = dialog(s ? 'Edit group' : 'New group', [field('Name', name), h('div', {}, any), rs, field('Always in it (optional)', who, 'Ids or emails, one a line'), h('div', { class: 'ck-row' }, btn('Count them', press(async () => { const c = await x.api('/cohort', 'POST', read()); n.textContent = num(c.n) + (c.n === 1 ? ' person fits now' : ' people fit now'); })), n), ...x.lists()], { wide: true, extra: s && remove(s, x, () => d, done), save: async close => { if (!name.value.trim()) throw new Error('Give the group a name.'); await keep(s, x, 'cohort', read()); close(); done(); } });
  }

  // ── Recordings ──
  let withWhat = '';
  const once = (() => { const got = {}; return (tag, at) => got[at] = got[at] || new Promise((ok, no) => { const e = document.createElement(tag); if (tag === 'link') { e.rel = 'stylesheet'; e.href = at; } else e.src = at; e.onload = ok; e.onerror = () => { delete got[at]; no(new Error('The player could not load.')); }; document.head.append(e); }); })();
  function replays(box, x, rec) {
    if (rec) return watch(box, x, rec);
    const out = h('div', { class: 'ck-list' }), ask = () => x.fill(out, () => x.api('/replays?with=' + withWhat), r => [!r.percent && h('div', { class: 'ck-card ck-row' }, h('span', { class: 'ck-grow' }, 'Recording is off for this project. What people type is never recorded.'), btn('Turn it on', press(async () => { await call('/api/analytics/' + x.p().id, 'PATCH', { replay: 100 }); ask(); }), { cls: 'primary' })),
      r.recordings.length ? h('div', { class: 'ck-card' }, table(['Visit', 'Person', 'Length', 'Pages', 'Clicks', 'Errors', 'Angry'], r.recordings.map(v => [link(x.stamp(v.first), () => x.go('recordings', v.session)), link(v.person.slice(0, 24), () => x.go('people', v.person)), secs((v.last - v.first) / 1000), num(v.views), num(v.clicks), v.errors ? num(v.errors) : '', v.angry ? num(v.angry) : '']), { num: [2, 3, 4, 5, 6] })) : empty('No recordings', r.percent ? 'One shows up a few seconds after a visit starts.' : 'Turn recording on to watch how people use your site.')]);
    box.append(h('div', { class: 'ck-row ck-tools' }, h('div', {}, select(withWhat, [['', 'All visits'], ['errors', 'With an error'], ['angry', 'With angry clicks']], { 'aria-label': 'Which visits', onchange: e => { withWhat = e.target.value; ask(); } }))), out); ask(); x.live(ask);
  }
  function watch(box, x, session) {
    x.fill(box, async () => { const [r] = await Promise.all([x.api('/replays/' + encodeURIComponent(session)), once('script', '/vendor/rrweb/player.js'), once('link', '/vendor/rrweb/player.css')]); return r; }, r => {
      const stage = h('div', { class: 'ck-replay', 'data-replay': session }), t0 = r.events[0] && r.events[0].timestamp;
      if (r.events.length < 2) return empty('Too short to play', 'The person left before the page was recorded.');
      let player = null;
      setTimeout(() => { if (!stage.isConnected) return; const W = Math.min(stage.clientWidth, 1100); const P = window.rrwebPlayer && (window.rrwebPlayer.default || window.rrwebPlayer.Player || window.rrwebPlayer); try { player = new P({ target: stage, props: { events: r.events, width: W, height: Math.round(W * 0.58), autoPlay: false, skipInactive: true, mouseTail: false } }); } catch (e) { console.warn('[analytics] verdict=replay_not_played', e); stage.replaceChildren(empty('This recording can’t be played', e.message)); } });
      const jump = ts => { if (player && t0) player.goto(Math.max(0, ts - t0 - 1000)); };
      return [r.partial && h('p', { class: 'ck-err' }, 'This visit is long. Only its first part is here.'), stage, h('div', { class: 'ck-card' }, h('h2', {}, 'What happened'), table(['When', 'What', 'Page'], r.did.map(e => [link(new Date(e.ts).toLocaleTimeString(), () => jump(e.ts)), x.label(e.event) + (e.text ? ': ' + e.text : e.error ? ': ' + e.error : ''), e.page || ''])))];
    });
  }

  // ── Errors and speed ──
  function errors(box, x) {
    const out = h('div', { class: 'ck-list' }), ask = () => x.fill(out, () => x.api('/errors', 'POST', { days: x.days() }), r => r.errors.length ? [x.partial(r), ...r.errors.map(e => h('div', { class: 'ck-card ck-item' + (e.state === 'fixed' ? ' ck-off' : ''), 'data-error': e.print }, h('div', { class: 'ck-grow' }, link(h('b', {}, e.type + ': ' + e.message), () => showError(e, x)), h('div', {}, num(e.people) + (e.people === 1 ? ' person' : ' people') + ' · ' + num(e.n) + ' times · last ' + x.stamp(e.last) + (e.state === 'back' ? ' · happened again after it was marked fixed' : ''))), btn(e.state === 'fixed' ? 'Open again' : 'Mark fixed', press(async () => { await x.api('/errors', 'PUT', { print: e.print, fixed: e.state !== 'fixed' }); ask(); }), { icon: 'check' })))] : empty('No errors', 'Errors on your pages show up here, grouped into problems.'));
    box.append(h('div', { class: 'ck-row ck-tools' }, h('div', {}, x.range(ask))), out); ask(); x.live(ask);
  }
  function showError(e, x) {
    const d = dialog(e.type, [h('p', {}, e.message), h('p', { class: 'craft-dim' }, 'First ' + x.stamp(e.first) + ' · last ' + x.stamp(e.last) + (e.browser ? ' · ' + e.browser : '')), table(['Page', 'Times'], e.pages.map(p => [p[0] || 'Not said', num(p[1])]), { num: [1] }), e.frames && e.frames.length ? h('code', { class: 'ck-code' }, e.frames.slice().reverse().map(f => (f.function || '?') + '  ' + (f.filename || '') + ':' + (f.lineno || '')).join('\n')) : h('p', { class: 'craft-dim' }, 'The browser did not say where.')], { wide: true, extra: e.session && btn('Watch the visit', () => { d.close(); x.go('recordings', e.session); }, { icon: 'play' }) });
  }
  const VITAL = [['LCP', 'Main content shows', v => (v / 1000).toFixed(1) + ' s'], ['INP', 'Answers a tap', v => Math.round(v) + ' ms'], ['CLS', 'Things that jump', v => v.toFixed(2)], ['FCP', 'First thing shows', v => (v / 1000).toFixed(1) + ' s'], ['TTFB', 'Server answers', v => Math.round(v) + ' ms']];
  function speed(box, x) {
    const word = { good: 'Good', fair: 'Needs work', poor: 'Poor' }, out = h('div', { class: 'ck-list' }), cell = (v, f) => v ? h('span', { class: 'ck-is-' + v.is }, f(v.p75) + ' · ' + word[v.is]) : '';
    const ask = () => x.fill(out, () => x.api('/vitals', 'POST', { days: x.days() }), r => r.measured ? [x.partial(r), h('div', { class: 'ck-stats' }, VITAL.map(([k, t, f]) => { const v = r.all[k]; return stat(t, v ? f(v.p75) : '–', v ? h('span', { class: 'ck-is-' + v.is }, word[v.is] + ' · ' + k) : k); })), h('div', { class: 'ck-card' }, table(['Page', 'Views', ...VITAL.slice(0, 3).map(v => v[0])], r.pages.map(p => [p.path, num(p.views), ...VITAL.slice(0, 3).map(([k, , f]) => cell(p.is[k], f))]), { num: [1, 2, 3, 4] })), h('p', { class: 'craft-dim' }, 'Three in four visits were this fast or faster, which is how Google judges a page.')] : empty('Not measured yet', 'Speed is sent when someone leaves a page.'));
    box.append(h('div', { class: 'ck-row ck-tools' }, h('div', {}, x.range(ask))), out); ask(); x.live(ask);
  }

  // ── Surveys ──
  const ASKS = [['rating', 'Rating, 0 to 10'], ['choice', 'One choice'], ['many', 'Many choices'], ['text', 'Their own words']];
  function surveys(box, x, rec) {
    if (rec) {
      x.fill(box, async () => { const [r, all] = await Promise.all([x.api('/survey/' + encodeURIComponent(rec), 'POST', { days: 365 }), x.api('/saved?kind=survey')]); r.saved = all.saved.find(s => s.id === rec); return r; }, r => [h('div', { class: 'ck-row' }, h('h2', { class: 'ck-grow' }, r.saved ? r.saved.body.name : 'Survey'), btn('All surveys', () => x.go('surveys'))), h('div', { class: 'ck-stats' }, stat('Asked', num(r.shown)), stat('Answered', num(r.sent), pct(r.sent, r.shown)), stat('Closed it', num(r.dismissed))),
        ...r.questions.map(q => { const l = Object.entries(q.tally).sort((a, b) => q.kind === 'rating' ? a[0] - b[0] : b[1] - a[1]), top = Math.max(1, ...l.map(v => v[1])); return h('div', { class: 'ck-card' }, h('h3', {}, q.ask), q.score != null && h('p', {}, h('b', {}, 'Score ' + Math.round(q.score)), h('span', { class: 'craft-dim' }, ' · 9 and 10, less 0 to 6 (Net Promoter)')), q.kind === 'text' ? table(['Answer', 'When'], q.words.map(w => [link(w.text, () => x.go('people', w.person)), x.stamp(w.ts)])) : table(['Answer', 'People'], l.map(v => [meter(v[1], top, h('span', {}, v[0])), num(v[1])]), { num: [1] })); })]);
      return;
    }
    const draw = () => x.fill(box, () => x.api('/saved?kind=survey'), r => [h('div', { class: 'ck-row' }, btn('New survey', () => editSurvey(null, x, draw), { icon: 'plus', cls: 'primary' })), ...(r.saved.length ? r.saved.map(s => h('div', { class: 'ck-card ck-item' + (s.body.on ? '' : ' ck-off'), 'data-survey': s.body.name }, h('div', { class: 'ck-grow' }, link(h('b', {}, s.body.name), () => x.go('surveys', s.id)), h('div', {}, s.body.questions.length + (s.body.questions.length === 1 ? ' question' : ' questions') + ' · ' + s.body.percent + '% of people' + (s.body.path ? ' on ' + s.body.path : ''))), h('div', { class: 'ck-row' }, h('button', { type: 'button', class: 'btn', role: 'switch', 'aria-checked': String(s.body.on), 'aria-label': s.body.name, onclick: press(async () => { await keep(s, x, 'survey', Object.assign({}, s.body, { on: !s.body.on })); draw(); }) }, s.body.on ? 'On' : 'Off'), btn('Edit', () => editSurvey(s, x, draw), { icon: 'pencil' })))) : [empty('Ask people while they are there', 'A short question on the page: how likely they are to recommend you, or what stopped them.')])]);
    draw();
  }
  function editSurvey(s, x, done) {
    const v = copyOf(s ? s.body : { name: '', on: false, questions: [{ kind: 'rating', ask: 'How likely are you to recommend us?', choices: [], low: 'Not likely', high: 'Very likely' }], thanks: '', path: '', after: '', delay: 5, percent: 100, device: '', wait_days: 30 });
    const t = (k, o) => input(v[k], Object.assign({ oninput: e => { v[k] = o && o.type === 'number' ? Number(e.target.value) : e.target.value; } }, o)), qs = h('div', { class: 'ck-list' });
    const paint = () => qs.replaceChildren(...v.questions.map((q, i) => h('div', { class: 'ck-card ck-list' }, h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow' }, select(q.kind, ASKS, { 'aria-label': 'Kind of answer', onchange: e => { q.kind = e.target.value; paint(); } })), v.questions.length > 1 && btn('', () => { v.questions.splice(i, 1); paint(); }, { icon: 'x', name: 'Remove question' })), input(q.ask, { placeholder: 'Question', 'aria-label': 'Question ' + (i + 1), oninput: e => { q.ask = e.target.value; } }),
      ['choice', 'many'].includes(q.kind) && h('textarea', { class: 'input', rows: 3, 'aria-label': 'Choices, one a line', placeholder: 'One choice a line', value: (q.choices || []).join('\n'), oninput: e => { q.choices = e.target.value.split('\n').map(c => c.trim()).filter(Boolean); } }), q.kind === 'rating' && h('div', { class: 'ck-two' }, input(q.low, { 'aria-label': 'Words at 0', placeholder: 'Words at 0', oninput: e => { q.low = e.target.value; } }), input(q.high, { 'aria-label': 'Words at 10', placeholder: 'Words at 10', oninput: e => { q.high = e.target.value; } })))), v.questions.length < 10 && btn('Add a question', () => { v.questions.push({ kind: 'text', ask: '', choices: [], low: '', high: '' }); paint(); }, { icon: 'plus' }));
    paint();
    const d = dialog(s ? 'Edit survey' : 'New survey', [field('Name', t('name', { name: 'name', required: true })), h('h3', {}, 'Questions'), qs, field('After they answer', t('thanks', { placeholder: 'Thank you.' })), h('h3', {}, 'Who is asked'), h('div', { class: 'ck-two' }, field('Percent of people', t('percent', { type: 'number', min: 0, max: 100, step: 'any' })), field('Seconds on the page first', t('delay', { type: 'number', min: 0, max: 600 }))), h('div', { class: 'ck-two' }, field('Only on pages with this in the address', t('path', { placeholder: '/pricing' })), field('Only after this event', t('after', { list: 'ck-events' }))), field('Days before asking the same person anything again', t('wait_days', { type: 'number', min: 0, max: 365 })), ...x.lists()], { wide: true, extra: s && remove(s, x, () => d, done), save: async close => { await keep(s, x, 'survey', v); close(); done(); } });
  }

  window.AmuxAnalyticsMore = { channels, reach, links, goals, groups, recordings: replays, errors, speed, surveys };
})();
