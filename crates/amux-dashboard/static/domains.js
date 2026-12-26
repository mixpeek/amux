// Domains: the one list of addresses this amux answers on (api/domains, static_files/
// shared_domains.rs). Settings shows all of them, an app's included, and how this amux is
// reached; Scheduling, Analytics and Signatures show their own with the same panel, so a
// domain is set up the same way everywhere.
(function () {
  'use strict';
  const { h, btn, call, press, field, input, select, copy } = window.AmuxKit;
  const A = '/api/domains';
  const USES = { scheduling: 'Booking page', signatures: 'Signatures', analytics: 'Analytics', links: 'Everything shared with a link', app: 'App' };
  const SAMPLE = { scheduling: 'cal.example.com', signatures: 'sign.example.com', analytics: 'e.example.com', links: 'share.example.com', app: 'app.example.com' };
  const at = d => d.use === 'app' ? '/api/page-links/' + encodeURIComponent(d.app.id) + '/domains' : A;
  const STATE = { active: ['--green', 'Live'], asked: ['--orange', 'Waiting for you'], setup: ['--orange', 'Setting up'], dns: ['--orange', 'Add the DNS record'], certificate: ['--orange', 'Making its certificate'],
    unreachable: ['--red', 'Not reaching amux'], error: ['--red', 'Needs attention'], manual: ['--orange', 'Waiting for your proxy'] };
  const person = (what, method, path, body) => window._pubAsPerson('domain-' + what, () => call(path, method, body));

  // mount(el, { use, changed }): `use` shows only that kind; `changed` runs after a change.
  function mount(el, o) {
    o = o || {};
    let timer = 0, gen = 0, reached = null;
    const draw = async () => {
      const my = ++gen; clearTimeout(timer);
      let r;
      // The apps, APIs and sites a domain can open. Without them the rest still works.
      const apps = o.use ? Promise.resolve([]) : call('/api/page-links').then(x => (x.links || []).filter(l => !l.pending && (l.public || l.kind === 'endpoint')), e => { console.warn('[domains] verdict=apps_not_read', e); return []; });
      try { r = await call(A); r.apps = await apps; } catch (e) { if (my === gen) el.replaceChildren(h('p', { class: 'ck-err', role: 'alert' }, 'Domains could not load. ' + e.message), h('div', {}, btn('Try again', draw))); return; }
      if (my !== gen) return;
      const list = r.domains.filter(d => !o.use || d.use === o.use);
      // What is being typed is never drawn over.
      const adding = el.querySelector(':scope > form');
      if (!adding) el.replaceChildren(h('div', { class: 'ck-list', 'data-domains': '' }), form(r), ...(o.use ? [] : [reached = reached || connection()]));
      else if (![...adding.querySelectorAll('input')].some(i => i.value || i === document.activeElement)) adding.replaceWith(form(r));
      el.querySelector('[data-domains]').replaceChildren(...(list.length ? list.map(row) : [h('p', { class: 'craft-dim' }, o.use ? 'No domain yet. Links use this amux\'s own address.' : 'No domains yet. Links use this amux\'s own address.')]));
      // While one is on its way, look again, so "Live" shows up by itself.
      if (list.some(d => ['setup', 'dns', 'certificate', 'manual', 'unreachable'].includes(d.status))) timer = setTimeout(() => { if (el.isConnected && el.offsetParent) draw(); }, 8000);
    };
    const after = async said => { if (said) window.showToast(said); await draw(); if (o.changed) o.changed(); };
    const row = d => {
      const [tone, label] = STATE[d.status] || ['--dim', 'Checking'], app = d.use === 'app';
      const drop = async () => { if (await window.showConfirm(d.asked ? 'Decline ' + d.host + '?' : 'Remove ' + d.host + '? Links that use it stop working.', d.asked ? 'Decline' : 'Remove', true)) await press(async () => { await person('remove', 'DELETE', at(d) + '/' + encodeURIComponent(d.host)); await after(d.asked ? 'Declined' : 'Removed'); })(); };
      return h('div', { class: 'ck-card ck-list', 'data-domain': d.host },
        h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow', style: 'flex-basis:200px;overflow-wrap:anywhere' }, d.status === 'active' && d.use !== 'analytics' ? h('a', { href: d.url, target: '_blank', rel: 'noopener' }, h('b', {}, d.host + (d.name ? '/' + d.name : ''))) : h('b', {}, d.host + (d.name ? '/' + d.name : '')),
          h('div', { class: 'craft-dim' }, h('span', { style: 'color:var(' + tone + ')' }, label), o.use ? '' : ' · ' + (USES[d.use] || d.use) + (app ? ': ' + (d.app.title || d.app.id) : ''), d.asked ? ' · asked for by ' + d.added_by : '')),
          [
            d.asked ? btn('Add it', press(async () => { await (app ? person('approve', 'POST', at(d), { host: d.host }) : person('approve', 'POST', A + '/' + encodeURIComponent(d.host), {})); await after('Added'); }), { cls: 'primary', name: 'Add ' + d.host })
              : d.status !== 'active' && btn('Check now', press(async () => { await person('check', 'POST', at(d) + '/' + encodeURIComponent(d.host), app ? { verify: true } : {}); await after(); }), { name: 'Check ' + d.host + ' now' }),
            app && btn('Open app', () => { window.closeSettings && window.closeSettings(); location.hash = '#view=apps&app=' + encodeURIComponent(d.app.id); }, { name: 'Open the app ' + (d.app.title || d.app.id) }),
            btn(d.asked ? 'Decline' : 'Remove', drop, { cls: 'danger', name: (d.asked ? 'Decline ' : 'Remove ') + d.host })]),
        d.status !== 'active' && (d.records || []).length ? [h('p', { class: 'craft-dim' }, 'Add this record where ' + d.host.split('.').slice(-2).join('.') + '\'s DNS is managed. On Cloudflare, set it to DNS only.'),
          d.records.map(x => h('div', { class: 'ck-row' }, h('span', {}, x.type), h('code', { class: 'ck-grow', style: 'overflow-wrap:anywhere' }, x.name + ' → ' + x.value), btn('Copy name', () => copy(x.name), { name: 'Copy the record name' }), btn('Copy value', () => copy(x.value), { name: 'Copy what it points to' })))] : null,
        d.detail && d.status !== 'active' ? h('p', { class: 'craft-dim' }, d.detail) : null);
    };
    const form = r => {
      const host = input('', { name: 'host', required: true, placeholder: SAMPLE[o.use || 'scheduling'], autocapitalize: 'none', autocomplete: 'off', spellcheck: false, inputmode: 'url' });
      const name = input('', { name: 'name', placeholder: 'ada', autocapitalize: 'none', autocomplete: 'off', spellcheck: false }), named = field('Your name in the link (optional)', name, 'Links look like cal.example.com/ada/30');
      const turn = () => { named.hidden = use.value !== 'scheduling'; host.placeholder = SAMPLE[use.value.startsWith('app:') ? 'app' : use.value]; };
      const use = select(o.use || 'scheduling', ['scheduling', 'signatures', 'analytics', 'links'].map(k => [k, USES[k]]), { name: 'use', onchange: turn });
      if (r.apps.length) use.append(h('optgroup', { label: 'One app, API or site' }, r.apps.map(l => h('option', { value: 'app:' + l.id }, (l.title || l.id) + (l.kind === 'endpoint' ? ' (API)' : '')))));
      turn();
      const add = h('button', { type: 'submit', class: 'btn primary' }, 'Add domain'), err = h('p', { class: 'ck-err', role: 'alert' });
      return h('form', { class: 'ck-list', onsubmit: async e => {
        e.preventDefault(); err.textContent = ''; add.disabled = true;
        try { const to = use.value, typed = host.value.trim(), d = await (to.startsWith('app:') ? person('add', 'POST', at({ use: 'app', app: { id: to.slice(4) } }), { host: typed })
          : person('add', 'POST', A, { host: typed, use: to, name: to === 'scheduling' ? name.value.trim() : '' })); host.value = name.value = ''; add.focus(); await after(d.asked ? 'Asked for' : 'Domain added'); }
        catch (x) { console.warn('[domains] verdict=add_refused', x); err.textContent = x.message; }
        add.disabled = false;
      } }, h('div', { class: 'ck-two' }, field('Domain', host), o.use ? null : field('Opens', use)), named, err, h('div', {}, add),
        h('p', { class: 'craft-dim' }, (r.suffix ? 'A name ending in .' + r.suffix + ' needs nothing else. ' : '') + (r.service ? 'For a domain you own, amux shows the one DNS record to add and makes the certificate.' : 'This amux has no domain service. Set one up under Connection in Settings, Domains, or point your own proxy at its apps address and keep the Host header.')));
    };
    // How this amux is reached (domains_connection.rs). Read when it is opened: asking the tunnel takes a moment.
    const connection = () => {
      const C = A + '/connection', body = h('div', { class: 'ck-list' }), err = h('p', { class: 'ck-err', role: 'alert' });
      const send = async (what, change) => { err.textContent = ''; try { show(await person(what, 'POST', C, change)); return true; } catch (x) { console.warn('[domains] verdict=connection_refused', x); err.textContent = x.message; return false; } };
      const show = c => {
        const t = c.tunnel, quiet = { autocapitalize: 'none', autocomplete: 'off', spellcheck: false };
        const secret = (n, saved) => input('', Object.assign({ name: n, type: 'password', placeholder: saved ? 'Saved. Paste a new one to replace it' : '' }, quiet, { autocomplete: 'new-password' }));
        const address = input(c.address, Object.assign({ name: 'address', inputmode: 'url', placeholder: c.address_now || 'https://amux.example.com' }, quiet)), service = input(c.service, Object.assign({ name: 'service', inputmode: 'url', placeholder: 'https://domains.example.com' }, quiet));
        const key = secret('key', c.key), suffix = input(c.suffix, Object.assign({ name: 'suffix', placeholder: 'apps.example.com' }, quiet)), token = secret('tunnel_token', t.token);
        const save = h('button', { type: 'submit', class: 'btn primary' }, 'Save');
        body.replaceChildren(h('form', { class: 'ck-list', onsubmit: async e => {
          e.preventDefault(); save.disabled = true;
          const change = {};
          if (address.value.trim() !== (c.address || '')) change.address = address.value;
          if (service.value.trim() !== (c.service || '')) change.service = service.value;
          if (suffix.value.trim() !== (c.suffix || '')) change.suffix = suffix.value;
          if (key.value.trim()) change.key = key.value;
          if (await send('connection', change)) { window.showToast('Saved'); draw(); }
          save.disabled = false;
        } }, field('This amux\'s address', address, 'Used in links to anything that has no domain above.'),
          field('Domain service', service, 'Makes the DNS record and certificate for a domain. Leave it empty if you use your own proxy.'), h('div', { class: 'ck-two' }, field('Its key', key), field('Names it can make end in (optional)', suffix)), h('div', {}, save)),
        t.available ? h('div', { class: 'ck-list', 'data-tunnel': t.running ? 'on' : t.on ? 'starting' : 'off' }, h('h3', {}, 'Cloudflare Tunnel'),
          h('p', { class: 'craft-dim' }, 'For a computer the internet cannot reach, like a laptop. It opens only your public pages, and only while this computer is awake.'),
          h('p', {}, h('span', { style: 'color:var(' + (t.running ? '--green' : t.on ? '--orange' : '--dim') + ')' }, t.running ? 'Running' : t.on ? 'Starting' : 'Off')),
          field('Tunnel token', token, 'From Cloudflare: Zero Trust, Networks, Tunnels.'),
          h('div', { class: 'ck-row' }, btn(t.on ? 'Use this token' : 'Turn on', press(async () => { const v = token.value.trim(); if (t.on && !v) { err.textContent = 'Paste the new token first.'; return; } if (await send('tunnel', v ? { tunnel_token: v, tunnel: true } : { tunnel: true })) window.showToast('The tunnel is on'); }), { cls: t.on ? '' : 'primary', name: t.on ? 'Use this tunnel token' : 'Turn on the tunnel' }),
            t.on && btn('Turn off', press(async () => { if (await window.showConfirm('Turn off the tunnel? Every domain that uses it stops opening.', 'Turn off', true) && await send('tunnel', { tunnel: false })) window.showToast('The tunnel is off'); }), { cls: 'danger', name: 'Turn off the tunnel' }))) : '');
      };
      const load = async () => { body.replaceChildren(h('p', { class: 'craft-dim' }, 'Loading…')); try { show(await call(C)); } catch (x) { console.warn('[domains] verdict=connection_not_read', x); body.replaceChildren(h('p', { class: 'ck-err', role: 'alert' }, x.message), h('div', {}, btn('Try again', load))); } };
      return h('details', { 'data-connection': '', ontoggle: e => { if (e.target.open && !body.firstChild) load(); } }, h('summary', {}, 'Connection'), body, err);
    };
    el.replaceChildren(h('p', { class: 'craft-dim' }, 'Loading…'));
    return draw();
  }
  window.AmuxDomains = { mount };
})();
