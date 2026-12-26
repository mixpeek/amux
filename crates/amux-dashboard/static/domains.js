// Domains: the one list of addresses this amux answers on (api/domains, static_files/
// shared_domains.rs). Settings shows all of them; Scheduling and Analytics show their own
// with the same panel, so a domain is set up the same way everywhere.
(function () {
  'use strict';
  const { h, btn, call, press, field, input, select, copy } = window.AmuxKit;
  const A = '/api/domains';
  const USES = { scheduling: 'Booking page', analytics: 'Analytics', app: 'App' };
  const STATE = { active: ['--green', 'Live'], asked: ['--orange', 'Waiting for you'], setup: ['--orange', 'Setting up'], dns: ['--orange', 'Add the DNS record'], certificate: ['--orange', 'Making its certificate'],
    unreachable: ['--red', 'Not reaching amux'], error: ['--red', 'Needs attention'], manual: ['--orange', 'Waiting for your proxy'] };
  const person = (what, method, path, body) => window._pubAsPerson('domain-' + what, () => call(A + path, method, body));

  // mount(el, { use, changed }): `use` shows only that kind; `changed` runs after a change.
  function mount(el, o) {
    o = o || {};
    let timer = 0, gen = 0;
    const draw = async () => {
      const my = ++gen; clearTimeout(timer);
      let r;
      try { r = await call(A); } catch (e) { if (my === gen) el.replaceChildren(h('p', { class: 'ck-err', role: 'alert' }, 'Domains could not load. ' + e.message), h('div', {}, btn('Try again', draw))); return; }
      if (my !== gen) return;
      const list = r.domains.filter(d => !o.use || d.use === o.use);
      // What is being typed is never drawn over.
      const typing = el.querySelector('form input') && [...el.querySelectorAll('form input')].some(i => i.value || i === document.activeElement);
      if (!typing || !el.querySelector('form')) el.replaceChildren(h('div', { class: 'ck-list', 'data-domains': '' }), form(r));
      el.querySelector('[data-domains]').replaceChildren(...(list.length ? list.map(row) : [h('p', { class: 'craft-dim' }, o.use ? 'No domain yet. Links use this amux\'s own address.' : 'No domains yet. Links use this amux\'s own address.')]));
      // While one is on its way, look again, so "Live" shows up by itself.
      if (list.some(d => ['setup', 'dns', 'certificate', 'manual', 'unreachable'].includes(d.status))) timer = setTimeout(() => { if (el.isConnected && el.offsetParent) draw(); }, 8000);
    };
    const after = async said => { if (said) window.showToast(said); await draw(); if (o.changed) o.changed(); };
    const row = d => {
      const [tone, label] = STATE[d.status] || ['--dim', 'Checking'], app = d.use === 'app';
      const drop = async () => { if (await window.showConfirm(d.asked ? 'Decline ' + d.host + '?' : 'Remove ' + d.host + '? Links that use it stop working.', d.asked ? 'Decline' : 'Remove', true)) await press(async () => { await person('remove', 'DELETE', '/' + encodeURIComponent(d.host)); await after(d.asked ? 'Declined' : 'Removed'); })(); };
      return h('div', { class: 'ck-card ck-list', 'data-domain': d.host },
        h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow', style: 'flex-basis:200px;overflow-wrap:anywhere' }, d.status === 'active' && d.use !== 'analytics' ? h('a', { href: d.url, target: '_blank', rel: 'noopener' }, h('b', {}, d.host + (d.name ? '/' + d.name : ''))) : h('b', {}, d.host + (d.name ? '/' + d.name : '')),
          h('div', { class: 'craft-dim' }, h('span', { style: 'color:var(' + tone + ')' }, label), o.use ? '' : ' · ' + (USES[d.use] || d.use) + (app && d.app.title ? ': ' + d.app.title : ''), d.asked ? ' · asked for by ' + d.added_by : '')),
          app ? btn('Manage', () => { window.closeSettings && window.closeSettings(); location.hash = '#view=apps&app=' + encodeURIComponent(d.app.id); }) : [
            d.asked ? btn('Add it', press(async () => { await person('approve', 'POST', '/' + encodeURIComponent(d.host), {}); await after('Added'); }), { cls: 'primary', name: 'Add ' + d.host })
              : d.status !== 'active' && btn('Check now', press(async () => { await person('check', 'POST', '/' + encodeURIComponent(d.host), {}); await after(); }), { name: 'Check ' + d.host + ' now' }),
            btn(d.asked ? 'Decline' : 'Remove', drop, { cls: 'danger', name: (d.asked ? 'Decline ' : 'Remove ') + d.host })]),
        d.status !== 'active' && d.records.length ? [h('p', { class: 'craft-dim' }, 'Add this record where ' + d.host.split('.').slice(-2).join('.') + '\'s DNS is managed. On Cloudflare, set it to DNS only.'),
          d.records.map(x => h('div', { class: 'ck-row' }, h('span', {}, x.type), h('code', { class: 'ck-grow', style: 'overflow-wrap:anywhere' }, x.name + ' → ' + x.value), btn('Copy name', () => copy(x.name), { name: 'Copy the record name' }), btn('Copy value', () => copy(x.value), { name: 'Copy what it points to' })))] : null,
        d.detail && d.status !== 'active' ? h('p', { class: 'craft-dim' }, d.detail) : null);
    };
    const form = r => {
      const host = input('', { name: 'host', required: true, placeholder: o.use === 'analytics' ? 'e.example.com' : 'cal.example.com', autocapitalize: 'none', autocomplete: 'off', spellcheck: false, inputmode: 'url' });
      const name = input('', { name: 'name', placeholder: 'ada', autocapitalize: 'none', autocomplete: 'off', spellcheck: false }), named = field('Your name in the link (optional)', name, 'Links look like cal.example.com/ada/30');
      const use = select(o.use || 'scheduling', [['scheduling', 'Booking page'], ['analytics', 'Analytics']], { name: 'use', onchange: () => { named.hidden = use.value !== 'scheduling'; } });
      named.hidden = use.value !== 'scheduling';
      const add = h('button', { type: 'submit', class: 'btn primary' }, 'Add domain'), err = h('p', { class: 'ck-err', role: 'alert' });
      return h('form', { class: 'ck-list', onsubmit: async e => {
        e.preventDefault(); err.textContent = ''; add.disabled = true;
        try { const d = await person('add', 'POST', '', { host: host.value.trim(), use: use.value, name: use.value === 'scheduling' ? name.value.trim() : '' }); host.value = name.value = ''; add.focus(); await after(d.asked ? 'Asked for' : 'Domain added'); }
        catch (x) { console.warn('[domains] verdict=add_refused', x); err.textContent = x.message; }
        add.disabled = false;
      } }, h('div', { class: 'ck-two' }, field('Domain', host), o.use ? null : field('Opens', use)), named, err, h('div', {}, add),
        h('p', { class: 'craft-dim' }, (r.suffix ? 'A name ending in .' + r.suffix + ' needs nothing else. ' : '') + (r.service ? 'For a domain you own, amux shows the one DNS record to add and makes the certificate.' : 'This amux has no domain service, so point your own proxy at its apps address and keep the Host header.') + (o.use ? '' : ' An app\'s domain is added on the app, in Apps.')));
    };
    el.replaceChildren(h('p', { class: 'craft-dim' }, 'Loading…'));
    return draw();
  }
  window.AmuxDomains = { mount };
})();
