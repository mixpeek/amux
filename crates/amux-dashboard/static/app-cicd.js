// An HTML App's git repository and releases, in the Apps tab (api/app_cicd.rs,
// docs/design/apps-cicd.md). Loaded by app.js (_appCicd) the first time the
// Apps list or this dialog needs it. Uses the dashboard's shared dialog,
// fields, toasts and API headers.
(function () {
  'use strict';
  const call = async (path, method, body) => {
    const r = await fetch('/api/app-cicd' + path, { method: method || 'GET', _skipOutbox: true, headers: _authHeaders({ 'Content-Type': 'application/json' }), body: body ? JSON.stringify(body) : undefined });
    let d = null;
    try { d = await r.json(); } catch (_) { /* the status below says what happened */ }
    if (!r.ok) throw new Error((d && d.error) || ('HTTP ' + r.status));
    return d;
  };
  // A change is the owner's: _pubAsPerson signs this page in once when it has only the bearer.
  const change = (path, method, body) => _pubAsPerson('app-repository', () => call(path, method, body));
  const at = (name) => '/' + encodeURIComponent(name);
  const short = (repo) => repo.replace(/^https:\/\/(github\.com\/)?/, '');
  const SAYS = { landed: 'Landed', unknown: 'Not known', live: 'Live', failed: 'Not released', rolled_back: 'Rolled back', interrupted: 'Interrupted', edited: 'Page edited meanwhile', active: 'Releasing' };

  function line(r) {
    const sha = (r.sha || '').slice(0, 7);
    const commit = r.commit_url ? '<a href="' + esc(r.commit_url) + '" target="_blank" rel="noopener">' + esc(sha) + '</a>' : esc(sha);
    return '<b>' + esc(SAYS[r.state] || r.state) + '</b> ' + commit + (r.subject ? ' ' + esc(r.subject) : '')
      + ' <span class="ui-help">' + esc(r.state === 'active' ? r.stage : timeAgo(r.finished_at || r.created_at)) + ' &middot; ' + esc(r.requested_by) + '</span>'
      + (r.error ? '<div class="ui-help">' + esc(r.error) + '</div>' : '');
  }

  // One line on each linked App's card: where it comes from and how its last release went.
  async function decorate() {
    let d;
    try { d = await call(''); } catch (e) { console.warn('app releases:', e); return; }
    for (const a of d.apps) {
      const text = document.querySelector(['#pages-list [data-page', '#apps-grid [data-pub'].map((s) => s + '="' + CSS.escape(a.app) + '"] .pub-card-text').join(','));
      if (!text || !a.link) continue;
      text.querySelector('[data-app-repo]')?.remove();
      const el = document.createElement('span');
      el.className = 'ui-help pub-card-meta';
      el.dataset.appRepo = a.app;
      const last = a.last;
      el.textContent = short(a.link.repo) + (last ? ' · ' + (SAYS[last.state] || last.state) + ' ' + (last.sha || '').slice(0, 7) + ' ' + timeAgo(last.finished_at || last.created_at) : ' · nothing released yet')
        + (a.edited_since ? ' · page edited since' : '');
      text.appendChild(el);
    }
  }

  const field = (key, label, value, help, hint) => '<label class="ui-field">' + label + '<input class="input" data-cicd="' + key + '" value="' + esc(value || '') + '" placeholder="' + esc(hint || '') + '" autocomplete="off" autocapitalize="off" spellcheck="false">'
    + (help ? '<span class="ui-help">' + help + '</span>' : '') + '</label>';

  async function open(name, typed, error) {
    let d, all;
    try { [d, all] = await Promise.all([call(at(name)), call('')]); } catch (e) { showToast('Could not read its repository: ' + e.message, true); return; }
    const l = typed || d.link || {};
    const workers = typed ? typed.workers : d.workers.join(', ');
    const html = (error ? '<div class="ui-error" role="alert">' + esc(error) + '</div>' : '')
      + (all.sandbox.kind ? '' : '<div class="ui-error">This server cannot release yet: ' + esc(all.sandbox.why) + '</div>')
      + field('repo', 'Repository', l.repo, '', 'https://github.com/owner/name')
      + field('branch', 'Branch', l.branch, 'Only commits already on it are released.', 'main')
      + field('checks', 'Checks', l.checks, 'Must pass before anything is released. Runs with no network and none of your files.', 'npm test')
      + field('build', 'Build (optional)', l.build)
      + (d.kind === 'port'
        ? field('start', 'Start', l.start, 'Serves 127.0.0.1, port $PORT. Keeps its files in $AMUX_APP_DATA. It has no way out to the network.', 'node server.js')
          + field('health', 'Health path', l.health, 'Must answer before and after the switch. If it fails, the last version goes back.', '/')
        : field('artifact', 'Page to serve', l.artifact, '', 'index.html')
          + field('health', 'Health check (optional)', l.health, 'Runs after the switch. If it fails, the last version goes back.'))
      + '<label><input type="checkbox" data-cicd="install"' + (l.install ? ' checked' : '') + '> Install npm packages from package-lock.json</label>'
      + field('workers', 'Workers that may land and release', workers, 'Names, separated by commas. They can push checked commits to the branch and release them. Only you can change this.')
      + '<label><input type="checkbox" data-cicd="release_on_land"' + (l.release_on_land ? ' checked' : '') + '> Release every land</label>'
      + (d.public ? '<div class="ui-help">This App has a public link: each release changes what people outside see.</div>' : '')
      + (d.link ? '<div><button type="button" class="btn" data-cicd-act="release">Release the newest commit</button> ' + (d.live ? '<button type="button" class="btn" data-cicd-act="rollback">Roll back</button> ' : '') + '<button type="button" class="btn" data-cicd-act="unlink">Unlink</button></div>' : '')
      + '<div data-cicd-releases>' + d.releases.slice(0, 5).map((r) => '<div>' + line(r) + '</div>').join('') + '</div>'
      + (d.lands.length ? '<b>Lands</b>' + d.lands.slice(0, 5).map((r) => '<div>' + line(r) + '</div>').join('') : '');
    const shown = showFormModal('Repository and releases: ' + name, html, d.link ? 'Save' : 'Link');
    const box = document.getElementById('modal-msg');
    box.querySelectorAll('[data-cicd-act]').forEach((b) => { b.onclick = () => act(name, b); });
    if (!await shown) return;
    const v = {};
    box.querySelectorAll('[data-cicd]').forEach((i) => { v[i.dataset.cicd] = i.type === 'checkbox' ? i.checked : i.value.trim(); });
    v.install = v.install ? 'npm' : '';
    try {
      await change(at(name), 'PUT', v);
      const want = v.workers.split(',').map((w) => w.trim()).filter(Boolean);
      for (const w of want.filter((x) => !d.workers.includes(x))) await change(at(name) + '/workers/' + encodeURIComponent(w), 'PUT');
      for (const w of d.workers.filter((x) => !want.includes(x))) await change(at(name) + '/workers/' + encodeURIComponent(w), 'DELETE');
      showToast('Saved: ' + name + ' comes from ' + short(v.repo));
      decorate();
    } catch (e) { open(name, v, 'Not saved: ' + e.message); }
  }

  async function act(name, button) {
    button.disabled = true;
    try {
      if (button.dataset.cicdAct === 'unlink') {
        await change(at(name), 'DELETE');
        _modalClose(false);
        document.querySelector('[data-app-repo="' + CSS.escape(name) + '"]')?.remove();
        showToast('Unlinked. ' + name + ' keeps serving its page.');
        return;
      }
      if (button.dataset.cicdAct === 'rollback') {
        await change(at(name) + '/rollback', 'POST', {});
        _modalClose(false);
        showToast('Rolled back. ' + name + ' serves the version before.');
        decorate();
        return;
      }
      const { id } = await change(at(name) + '/release', 'POST', {});
      const list = document.querySelector('[data-cicd-releases]');
      const row = document.createElement('div');
      list.prepend(row);
      // Until it ends, or the dialog closes: the release goes on without it.
      for (;;) {
        const r = await call(at(name) + '/releases/' + id);
        row.innerHTML = line(r);
        if (r.finished_at) { showToast(name + ': ' + (SAYS[r.state] || r.state), r.state !== 'live'); decorate(); break; }
        await new Promise((ok) => setTimeout(ok, 2000));
        if (!row.isConnected) break;
      }
    } catch (e) { showToast(({ unlink: 'Not unlinked: ', rollback: 'Not rolled back: ' }[button.dataset.cicdAct] || 'Not released: ') + e.message, true); }
    button.disabled = false;
  }

  window.AmuxAppCicd = { decorate, open };
})();
