// The Map tab: saved places, place search, directions and location history.
// app.js loads this file and map.css the first time the tab opens (_mapEnter),
// and shares its helpers (_icon, apiCall, _ctxMenuShow, showConfirm and so on).
// Everything it reads or writes goes through /api/map, the API `amux map` and
// workers use. Design: docs/design/maps.md.

// What this device keeps between visits. A full or blocked store costs a
// preference, so it is reported and the map carries on.
function _mapKeep(key, value) {
  try { if (value == null) localStorage.removeItem(key); else localStorage.setItem(key, typeof value === 'string' ? value : JSON.stringify(value)); }
  catch (e) { console.warn('[map] not kept on this device:', key, e); }
}
function _mapKept(key) {
  try { return JSON.parse(localStorage.getItem(key) || 'null'); }
  catch (e) { console.warn('[map] unreadable on this device:', key, e); return null; }
}
let _map = null;
let _mapPins = [];
let _mapTags = [];
let _mapSettings = { defaultZoom: 12, defaultLat: 40.7128, defaultLng: -74.0060, sidebarOpen: true, tagMode: 'or', sortBy: 'name' };
let _mapHasGoogle = false;            // the server can answer with Google places and photos
let _mapFilterTags = new Set();
let _mapSearchQ = '';
let _mapMarkers = {};
let _mapCluster = null;
let _mapUserLoc = null;  // {lat,lng} cached from _mapLocateMe, ref point for Nearest sort
let _mapDropMode = false;
let _mapMobileSidebarInited = false; // mobile: show the map (not the pin list) on first open
let _mapServerLoaded = false; // true once we've synced from the server — guards against empty overwrites
let _mapEditingPin = null;
let _mapEditingTag = null;
// Pins live in the server's database, one row each (map_store.rs, 2026-10-20):
// a pin is saved alone (PUT /api/map/pins/{id}) and the rest of the map
// (groups, settings, trials, lists, categories) through PUT /api/map/meta.
let _mapTagGroups = [];          // categories of groups: [{id, name}]
let _mapLists = [];              // saved filters: [{id, name, filter:{tags, status, q}}]
let _mapStatusFilter = new Set();
let _mapActiveList = '';
let _mapView = localStorage.getItem('amux_map_view') === 'table' ? 'table' : 'list';
let _mapSelected = new Set();
const _MAP_STATUS = { want: 'Want to go', been: 'Been', favorite: 'Favorite', closed: 'Closed' };

// STOPWATCH FOR TIME TRIALS (AMUX-6114; the owner, 2026-10-16: "add a stopwatch
// thing to the maps tab and that fulfills our time trial use case"). Elapsed
// time comes from timestamps, not a ticking counter, because iOS suspends the
// page with the screen off. Distance comes from the phone's GPS points
// (/api/map/location/points) inside the trial window: a fix worse than 50m or a
// gap over 60s between fixes is not counted, so a tunnel never invents meters.
// A running trial lives in localStorage so a reload or a reopened app resumes
// it; a finished one is saved in the map document (`trials`), and its route is
// the Location history view of its window.
let _mapTrials = [];
let _mapSwTick = null, _mapSwDistAt = 0, _mapSwDist = 0, _mapSwFixes = 0;
function _mapSwState() { try { return JSON.parse(localStorage.getItem('amux_map_sw') || 'null'); } catch (e) { return null; } }
function _mapSwSetState(v) { _mapKeep('amux_map_sw', v || null); }
function _mapSwFmt(sec) {
  sec = Math.max(0, Math.floor(sec));
  const h = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60), x = sec % 60;
  return (h ? h + ':' + String(m).padStart(2, '0') : String(m)) + ':' + String(x).padStart(2, '0');
}
function _mapSwPace(sec, m) { return m >= 50 ? _mapSwFmt(sec / (m / 1000)) + ' /km' : '\u2013 /km'; }
function _mapSwHav(a, b) {
  const r = 6371000, rad = Math.PI / 180, dl = (b.lat - a.lat) * rad, dn = (b.lon - a.lon) * rad;
  const h = Math.sin(dl / 2) ** 2 + Math.cos(a.lat * rad) * Math.cos(b.lat * rad) * Math.sin(dn / 2) ** 2;
  return 2 * r * Math.asin(Math.sqrt(h));
}
// Meters covered in [from, to] and the per-lap meters, from recorded fixes.
async function _mapSwDistance(from, to, laps) {
  const r = await fetch(API + '/api/map/location/points?from=' + Math.floor(from) + '&to=' + Math.ceil(to), { headers: _authHeaders() });
  if (!r.ok) throw new Error('location points ' + r.status);
  const pts = ((await r.json()).points || []).filter(p => p.lat != null && p.lon != null && !(p.h_acc > 50));
  const marks = (laps || []).slice().sort((a, b) => a - b), per = new Array(marks.length + 1).fill(0);
  let total = 0, prev = null;
  for (const p of pts) {
    if (prev && p.ts - prev.ts <= 60) {
      const d = _mapSwHav(prev, p); total += d;
      let k = 0; while (k < marks.length && p.ts > marks[k]) k++; per[k] += d;
    }
    prev = p;
  }
  return { total, per, fixes: pts.length };
}
function _mapSwToggle(open) {
  const el = document.getElementById('map-sw'); if (!el) return;
  const show = open === undefined ? el.hidden : !!open;
  el.hidden = !show;
  document.getElementById('map-sw-btn')?.setAttribute('aria-pressed', show ? 'true' : 'false');
  if (show) { _mapSwRender(); _mapSwRenderPast(); }
}
function _mapSwRender() {
  const st = _mapSwState(), now = Date.now() / 1000;
  const run = !!st;
  const q = id => document.getElementById(id);
  if (!q('map-sw')) return;
  q('map-sw-start').hidden = run; q('map-sw-lap').hidden = !run; q('map-sw-stop').hidden = !run;
  q('map-sw-time').textContent = _mapSwFmt(run ? now - st.start : 0);
  q('map-sw-dist').textContent = ((run ? _mapSwDist : 0) / 1000).toFixed(2) + ' km';
  q('map-sw-pace').textContent = run ? _mapSwPace(now - st.start, _mapSwDist) : '\u2013 /km';
  q('map-sw-gps').textContent = run ? (_mapSwFixes ? _mapSwFixes + ' GPS fixes so far' : 'Waiting for GPS from the amux app on your phone') : '';
  const laps = run ? st.laps : [];
  q('map-sw-laps').innerHTML = laps.map((t, i) => '<li>Lap ' + (i + 1) + ': ' + _mapSwFmt(t - (i ? laps[i - 1] : st.start)) + '</li>').join('');
  clearInterval(_mapSwTick); _mapSwTick = null;
  if (run && !q('map-sw').hidden) {
    _mapSwTick = setInterval(() => {
      if (document.getElementById('map-sw')?.hidden || !_mapSwState()) { clearInterval(_mapSwTick); _mapSwTick = null; return; }
      const s2 = _mapSwState(), t = Date.now() / 1000;
      document.getElementById('map-sw-time').textContent = _mapSwFmt(t - s2.start);
      document.getElementById('map-sw-pace').textContent = _mapSwPace(t - s2.start, _mapSwDist);
      if (t - _mapSwDistAt >= 10) { _mapSwDistAt = t; _mapSwDistance(s2.start, t, s2.laps).then(d => { _mapSwDist = d.total; _mapSwFixes = d.fixes; _mapSwRender(); }).catch(() => {}); }
    }, 1000);
  }
}
function _mapSwStart() {
  _mapSwSetState({ start: Date.now() / 1000, laps: [] });
  _mapSwDist = 0; _mapSwFixes = 0; _mapSwDistAt = 0;
  _mapSwRender();
}
function _mapSwLap() {
  const st = _mapSwState(); if (!st) return;
  st.laps.push(Date.now() / 1000); _mapSwSetState(st); _mapSwRender();
}
async function _mapSwStop() {
  const st = _mapSwState(); if (!st) return;
  const end = Date.now() / 1000;
  _mapSwSetState(null); clearInterval(_mapSwTick); _mapSwTick = null;
  let d = { total: _mapSwDist, per: [], fixes: _mapSwFixes };
  try { d = await _mapSwDistance(st.start, end, st.laps); } catch (e) { showToast('Saved without a fresh GPS distance: ' + (e.message || e)); }
  const marks = [st.start, ...st.laps, end];
  const splits = marks.slice(1).map((t, i) => ({ s: Math.round(t - marks[i]), m: Math.round(d.per[i] || 0) }));
  const trial = { id: 'trial_' + Math.round(st.start * 1000), start: st.start, end, duration_s: Math.round(end - st.start), distance_m: Math.round(d.total), fixes: d.fixes, splits };
  _mapTrials = [trial, ..._mapTrials].slice(0, 200);
  _mapSave();
  _mapSwDist = 0; _mapSwFixes = 0;
  _mapSwRender(); _mapSwRenderPast();
  showToast('Trial saved: ' + _mapSwFmt(trial.duration_s) + ', ' + (trial.distance_m / 1000).toFixed(2) + ' km');
}
function _mapSwRenderPast() {
  const el = document.getElementById('map-sw-past'); if (!el) return;
  if (!_mapTrials.length) { el.innerHTML = ''; return; }
  const row = t => {
    const best = (t.splits || []).filter(x => x.m >= 50).map(x => x.s / (x.m / 1000)).sort((a, b) => a - b)[0];
    return '<li><span>' + esc(new Date(t.start * 1000).toLocaleDateString()) + ' \u00b7 ' + _mapSwFmt(t.duration_s) + ' \u00b7 ' + (t.distance_m / 1000).toFixed(2) + ' km \u00b7 ' + _mapSwPace(t.duration_s, t.distance_m)
      + (best ? ' \u00b7 best split ' + _mapSwFmt(best) + ' /km' : '') + '</span>'
      + '<button type="button" class="btn" onclick="_mapSwRoute(\'' + escJs(t.id) + '\')">Route</button></li>';
  };
  el.innerHTML = '<h4>Past trials</h4><ol>' + _mapTrials.slice(0, 5).map(row).join('') + '</ol>';
}
// A trial's route is the Location history of its window, drawn by that view.
function _mapSwRoute(id) {
  const t = _mapTrials.find(x => x.id === id); if (!t) return;
  _locRange = { from: Math.floor(t.start), to: Math.ceil(t.end) };
  if (typeof _mapToggleSidebar === 'function' && !_mapSettings.sidebarOpen && window.innerWidth > 600) _mapToggleSidebar();
  _mapSidebarTab('history');
  _locLoad();
  // Leaflet must re-measure after the history pane changes the layout, or part
  // of the map paints grey on a phone.
  setTimeout(() => { if (_map) _map.invalidateSize(); }, 60);
}

// A map load replaces pins, tags and lists wholesale. Edits made while it is
// out are kept (2026-10-24: a pin dropped right after opening the map vanished
// when the server answer landed, and a tag added before it was never sent),
// and an older load never lands over a newer one.
let _mapLoadGen = 0, _mapLoadingGen = 0;
const _mapPinsEditedInLoad = new Map();   // id -> pin, put while a load was out
let _mapMetaUnsent = false;               // tags/lists changed before the first load
let _mapMetaSaving = null;                // the newest meta PUT, so a call that needs it stored can wait
function _mapKeepLocalEdits() {
  for (const pin of _mapPinsEditedInLoad.values()) {
    const i = _mapPins.findIndex(p => p.id === pin.id);
    if (i >= 0) _mapPins[i] = pin; else _mapPins.push(pin);
  }
  const kept = _mapPinsEditedInLoad.size;
  _mapPinsEditedInLoad.clear();
  return kept;
}
function _mapLoad() {
  // Load from localStorage immediately for instant render
  _mapPins = _mapKept('amux_map_pins') || _mapPins;
  _mapTags = _mapKept('amux_map_tags') || _mapTags;
  Object.assign(_mapSettings, _mapKept('amux_map_settings') || {});
  delete _mapSettings.googleMapsKey;   // the server sent it to every browser until 2026-12-26
  if (_mapPins.length || _mapTags.length) { _mapRenderTags(); _mapRenderPins(); _mapRenderMarkers(); }
  // Then fetch fresh from server
  const gen = _mapLoadingGen = ++_mapLoadGen;
  const localTags = _mapTags.slice();
  fetch(API + '/api/map').then(function(r) { return r.ok ? r.json() : null; }).then(function(data) {
    if (!data) return;
    if (gen !== _mapLoadGen) { _olderAnswerDropped('map'); return; }
    _mapLoadingGen = 0;
    var firstLoad = _mapPins.length === 0;
    // The server gives every pin its id and rev (map_store.rs).
    _mapPins = data.pins || [];
    const keptPins = _mapKeepLocalEdits();
    _mapTags = data.tags || [];
    if (_mapMetaUnsent) {   // tags made before the server answered: keep them, and send them below
      const ids = new Set(_mapTags.map(t => t.id));
      for (const t of localTags) if (!ids.has(t.id)) _mapTags.push(t);
    }
    if (keptPins || _mapMetaUnsent) {
      try { window._clientDebug?.('map-race', {verdict: 'map_edits_kept_over_load', measured: true, n_considered: keptPins, meta: _mapMetaUnsent ? 1 : 0}); } catch (e) { console.warn('[map] beacon not sent', e); }
    }
    _mapTagGroups = Array.isArray(data.tagGroups) ? data.tagGroups : [];
    _mapLists = Array.isArray(data.lists) ? data.lists : [];
    _mapTrials = Array.isArray(data.trials) ? data.trials : [];
    _mapSwRenderPast();
    // Whether the sidebar is open is this device's state, not the document's:
    // a phone starts with the map showing (see _mapInit). Taking the saved
    // value here without applying it left the setting saying "open" over a
    // closed sidebar, so the first tap on the open button did nothing.
    const sidebarHere = _mapSettings.sidebarOpen;
    _mapSettings = Object.assign(_mapSettings, data.settings || {});
    if (window.innerWidth <= 600 && _mapMobileSidebarInited) _mapSettings.sidebarOpen = sidebarHere;
    _mapApplySidebarState();
    _mapApplyBase();
    _mapHasGoogle = !!(data.places || {}).google;
    _mapServerLoaded = true; // safe to persist now that client mirrors server
    if (_mapMetaUnsent) { _mapMetaUnsent = false; _mapSave(); }
    // Cache for offline
    _mapKeep('amux_map_pins', _mapPins); _mapKeep('amux_map_tags', _mapTags); _mapKeep('amux_map_settings', _mapSettings);
    _mapRenderTags();
    _mapRenderStatus();
    _mapRenderLists();
    _mapRenderPins();
    _mapRenderMarkers();
    if (firstLoad && _map && _mapPins.length > 0 && !_mapLastView()) {
      var coords = _mapPins.filter(function(p) {
        return !isNaN(parseFloat(p.lat)) && !isNaN(parseFloat(p.lng));
      }).map(function(p) { return [parseFloat(p.lat), parseFloat(p.lng)]; });
      if (coords.length === 1) { _map.setView(coords[0], 14); }
      else if (coords.length > 1) { _map.fitBounds(coords, { padding: [40, 40], maxZoom: 15 }); }
    }
  }).catch(function() {
    if (gen === _mapLoadGen) { _mapLoadingGen = 0; _mapPinsEditedInLoad.clear(); }   // they are in _mapPins already
    // Already loaded from cache above; render if not done
    if (_mapPins.length || _mapTags.length) { _mapRenderTags(); _mapRenderPins(); _mapRenderMarkers(); }
  });
}

function _mapSave() {
  // Always cache locally for offline resilience
  _mapKeep('amux_map_pins', _mapPins); _mapKeep('amux_map_tags', _mapTags); _mapKeep('amux_map_settings', _mapSettings);
  // Don't push to the server until we've synced FROM it this session — prevents
  // an empty/stale client (e.g. fetch not finished) from wiping saved pins when
  // the map is merely panned or zoomed. The first load sends what was changed
  // meanwhile (_mapMetaUnsent).
  if (!_mapServerLoaded) { _mapMetaUnsent = true; return; }
  // Pins are saved one at a time (_mapPutPin); this writes the rest of the map.
  var meta = Object.assign({}, _mapSettings); delete meta.googleMapsKey;
  _mapMetaSaving = apiCall(API + '/api/map/meta', {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ tags: _mapTags, settings: meta, trials: _mapTrials, lists: _mapLists, tagGroups: _mapTagGroups })
  });
}

function _mapCacheLocal() {
  _mapKeep('amux_map_pins', _mapPins);
}


// Save one pin. It carries the rev it was loaded with, so an edit made on
// another device since then comes back as 409 with the current pin instead of
// being overwritten; the list then shows the server's copy.
async function _mapPutPin(pin) {
  if (_mapLoadingGen) _mapPinsEditedInLoad.set(pin.id, pin);   // the load in flight must not drop it
  var i = _mapPins.findIndex(function(p) { return p.id === pin.id; });
  if (i >= 0) _mapPins[i] = pin; else _mapPins.push(pin);
  _mapCacheLocal(); _mapRerender();
  var r = await apiCall(API + '/api/map/pins/' + encodeURIComponent(pin.id), {
    method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(pin),
    _onRefused: function(status, body) {
      if (status === 409 && body && body.pin) {
        var j = _mapPins.findIndex(function(p) { return p.id === pin.id; });
        if (j >= 0) _mapPins[j] = body.pin;
        _mapCacheLocal(); _mapRerender();
      }
    }
  });
  if (!r) return null;
  var d = await r.json().catch(function() { return null; });
  if (d && d.pin) {
    var k = _mapPins.findIndex(function(p) { return p.id === pin.id; });
    if (k >= 0) _mapPins[k] = d.pin;
    _mapCacheLocal(); _mapRerender();
    return d.pin;
  }
  return null;
}

async function _mapRemovePin(id) {
  _mapPins = _mapPins.filter(function(p) { return p.id !== id; });
  _mapSelected.delete(id);
  _mapCacheLocal(); _mapRerender();
  await apiCall(API + '/api/map/pins/' + encodeURIComponent(id), { method: 'DELETE' });
}

// One change for many pins (status, rating, add_tags, remove_tags, delete),
// then reload so every pin shows the server's copy.
async function _mapBulk(ids, op, value) {
  if (!ids.length) return;
  var r = await apiCall(API + '/api/map/pins/bulk', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ ids: ids, op: op, value: value })
  });
  if (r) {
    var d = await r.json().catch(function() { return {}; });
    showToast((op === 'delete' ? 'Deleted ' : 'Updated ') + (d.changed || 0) + ' pin' + (d.changed === 1 ? '' : 's'));
  }
  if (op === 'delete') ids.forEach(function(id) { _mapSelected.delete(id); });
  _mapLoad();
}


function _mapTagColor(tagId) {
  const tag = _mapTags.find(function(t) { return t.id === tagId; });
  return tag ? tag.color : '';
}

function _mapPinColor(pin) {
  if (!pin.tags || pin.tags.length === 0) return 'var(--dim)';
  return _mapTagColor(pin.tags[0]) || 'var(--dim)';
}

function _mapMakeIcon(pin) {
  // A closed place is grey; a favorite gets a gold outline.
  const color = pin.status === 'closed' ? 'color-mix(in srgb, var(--card) 52%, var(--term-text))' : _mapPinColor(pin);
  const stroke = pin.status === 'favorite' ? 'var(--yellow)' : 'var(--on-solid)';
  // Second tag (if any) colors the inner dot, so a Coffee+Girls pin reads as
  // two-tone instead of hiding its secondary tag (AMUX-1865 #3).
  const second = (pin.tags && pin.tags.length > 1) ? (_mapTagColor(pin.tags[1]) || '') : '';
  const inner = second
    ? '<circle cx="12" cy="12" r="5" fill="' + second + '" stroke="var(--on-solid)" stroke-width="1.5"/>'
    : '<circle cx="12" cy="12" r="4.5" fill="color-mix(in srgb, var(--on-solid) 55%, transparent)"/>';
  const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="24" height="32" viewBox="0 0 24 32">' +
    '<path d="M12 0C5.373 0 0 5.373 0 12c0 9 12 20 12 20s12-11 12-20C24 5.373 18.627 0 12 0z" fill="' + color + '" stroke="' + stroke + '" stroke-width="' + (pin.status === 'favorite' ? 2.5 : 1.5) + '"' + (pin.status === 'closed' ? ' opacity="0.6"' : '') + '/>' +
    inner +
  '</svg>';
  return L.divIcon({
    className: '',
    html: svg,
    iconSize: [24, 32],
    iconAnchor: [12, 32],
    popupAnchor: [0, -34]
  });
}

// With categories, a filter matches ANY selected group within a category and
// EVERY category at once (Korean BBQ or Ramen, and Date spots). Without
// categories the AND/OR switch decides. map_store::matches is the same rule
// on the server, for shared lists.
function _mapTagMatch(pt) {
  if (_mapFilterTags.size === 0) return true;
  const sel = Array.from(_mapFilterTags);
  if (_mapTagGroups.length) {
    const byCat = {};
    sel.forEach(function(t) { const tag = _mapTags.find(function(x) { return x.id === t; }); const c = (tag && tag.category) || ''; (byCat[c] = byCat[c] || []).push(t); });
    return Object.keys(byCat).every(function(c) { return byCat[c].some(function(t) { return pt.indexOf(t) !== -1; }); });
  }
  return _mapSettings.tagMode === 'and'
    ? sel.every(function(t) { return pt.indexOf(t) !== -1; })
    : pt.some(function(t) { return _mapFilterTags.has(t); });
}

function _mapVisiblePins() {
  return _mapPins.filter(function(pin) {
    if (!_mapTagMatch(pin.tags || [])) return false;
    if (_mapStatusFilter.size > 0 && !_mapStatusFilter.has(pin.status || '')) return false;
    if (_mapSearchQ) {
      const q = _mapSearchQ;
      const nameMatch = (pin.name||'').toLowerCase().includes(q);
      const descMatch = (pin.desc||'').toLowerCase().includes(q);
      const notesMatch = (pin.notes||'').toLowerCase().includes(q);
      const tagMatch = (pin.tags||[]).some(function(tid) {
        const tag = _mapTags.find(function(t) { return t.id === tid; });
        return tag && tag.name.toLowerCase().includes(q);
      });
      if (!nameMatch && !descMatch && !notesMatch && !tagMatch) return false;
    }
    return true;
  });
}

function _mapRenderTags() {
  const el = document.getElementById('map-tag-list');
  if (!el) return;
  const allActive = _mapFilterTags.size === 0;
  let html = '<button class="map-tag-chip' + (allActive ? ' all-active' : '') + '" onclick="_mapFilterByTag(null)">All</button>';
  const chip = function(tag) {
    const active = _mapFilterTags.has(tag.id);
    const chipStyle = '--tag:' + tag.color;   // its own colour is the dot; the words stay readable
    return '<button class="map-tag-chip' + (active ? ' tag-active' : '') + '" style="' + chipStyle + '" onclick="_mapFilterByTag(\x27' + tag.id + '\x27)" oncontextmenu="event.preventDefault();_mapEditTag(\x27' + tag.id + '\x27)" title="Right-click to edit">' + escHtml(tag.name) + '</button>';
  };
  if (_mapTagGroups.length) {
    // Grouped by category; a category label on each row.
    const cats = _mapTagGroups.concat([{ id: '', name: 'Other' }]);
    cats.forEach(function(c) {
      const tags = _mapTags.filter(function(t) { return (t.category || '') === c.id; });
      if (!tags.length) return;
      html += '<div class="map-tag-cat" data-category="' + escHtml(c.id) + '"><span class="map-tag-cat-name">' + escHtml(c.name) + '</span>' + tags.map(chip).join('') + '</div>';
    });
  } else {
    _mapTags.forEach(function(tag) { html += chip(tag); });
  }
  // AND/OR toggle — only meaningful (and only shown) with 2+ tags selected and
  // no categories (categories decide the rule themselves).
  if (_mapFilterTags.size >= 2 && !_mapTagGroups.length) {
    const andMode = _mapSettings.tagMode === 'and';
    html += '<button class="map-tag-chip map-tag-mode" onclick="_mapToggleTagMode()" title="' +
      (andMode ? 'Matching pins with ALL selected groups — click for ANY' : 'Matching pins with ANY selected group — click for ALL') +
      '">' + (andMode ? 'AND' : 'OR') + '</button>';
  }
  el.innerHTML = html;
}

function _mapToggleTagMode() {
  _mapSettings.tagMode = (_mapSettings.tagMode === 'and') ? 'or' : 'and';
  _mapKeep('amux_map_settings', _mapSettings);
  _mapSave();
  _mapRenderTags();
  _mapRenderPins();
  _mapRenderMarkers();
}

function _mapFilterByTag(tagId) {
  if (tagId === null) { _mapFilterTags.clear(); }
  else if (_mapFilterTags.has(tagId)) { _mapFilterTags.delete(tagId); }
  else { _mapFilterTags.add(tagId); }
  _mapRenderTags();
  _mapRenderPins();
  _mapRenderMarkers();
}


function _mapRenderPins() {
  const el = document.getElementById('map-pin-list');
  if (!el) return;
  _mapRenderSuggest();
  const sortSel = document.getElementById('map-sort');
  if (sortSel && sortSel.value !== _mapSettings.sortBy) sortSel.value = _mapSettings.sortBy;
  let visible = _mapVisiblePins();
  if (visible.length === 0) {
    el.innerHTML = '<div class="map-empty">' + (_mapPins.length === 0 ? 'Nothing saved yet.<br>Search for a place, or right-click the map to add a pin.' : 'None of your saved places match.') + '</div>';
    return;
  }
  // Sort (AMUX-1865 #5). Nearest measures from your located position if you've
  // hit "locate me", else from the current map center.
  const sortBy = _mapSettings.sortBy || 'name';
  let ref = null;
  if (sortBy === 'distance') {
    ref = _mapUserLoc || (_map ? { lat: _map.getCenter().lat, lng: _map.getCenter().lng } : null);
  }
  if (sortBy === 'name') {
    visible = visible.slice().sort(function(a,b){ return (a.name||'').localeCompare(b.name||''); });
  } else if (sortBy === 'recent') {
    visible = visible.slice().sort(function(a,b){ return (b.createdAt||0) - (a.createdAt||0); });
  } else if (sortBy === 'distance' && ref) {
    visible = visible.slice().sort(function(a,b){ return _mapDist(ref.lat,ref.lng,a.lat,a.lng) - _mapDist(ref.lat,ref.lng,b.lat,b.lng); });
  } else if (sortBy === 'rating') {
    visible = visible.slice().sort(function(a,b){ return (b.myRating||0) - (a.myRating||0) || (b.rating||0) - (a.rating||0) || (a.name||'').localeCompare(b.name||''); });
  } else if (sortBy === 'visited') {
    visible = visible.slice().sort(function(a,b){ return String((b.visits||{}).last||'').localeCompare(String((a.visits||{}).last||'')); });
  }
  _mapRenderBulkBar();
  if (_mapView === 'table') { el.innerHTML = _mapTableHtml(visible); return; }
  el.innerHTML = visible.map(function(pin) {
    const color = _mapPinColor(pin);
    const tagChips = (pin.tags||[]).map(function(tid) {
      const tag = _mapTags.find(function(t) { return t.id === tid; });
      return tag ? '<span class="map-pin-tag" style="--tag:' + tag.color + '">' + escHtml(tag.name) + '</span>' : '';
    }).join('');
    const preview = pin.desc || pin.notes || '';
    const hasNotes = !!(pin.notes);
    const thumb = _mapPinThumbUrl(pin, 120);
    const distLabel = (sortBy === 'distance' && ref) ? '<span class="map-pin-dist"> \u00B7 ' + _mapFmtDist(_mapDist(ref.lat,ref.lng,pin.lat,pin.lng)) + '</span>' : '';
    return '<div class="map-pin-item" data-pin="' + escHtml(pin.id) + '" onclick="_mapOpenPin(\x27' + pin.id + '\x27)">' +
      '<div class="map-pin-dot" style="background:' + color + '"></div>' +
      (thumb ? '<img class="map-pin-thumb" src="' + escHtml(thumb) + '" alt="" loading="lazy" onerror="this.remove()">' : '') +
      '<div class="map-pin-info">' +
        '<div class="map-pin-name">' + escHtml(pin.name||'Unnamed') + distLabel + (hasNotes ? (' <span class="map-dim">' + _icon('notebook-pen') + '</span>') : '') + '</div>' +
        _mapStatusLine(pin) +
        (tagChips ? '<div class="map-pin-tagrow">' + tagChips + '</div>' : '') +
        (preview ? '<div class="map-pin-desc">' + escHtml(preview.substring(0,80)) + (preview.length>80?'\u2026':'') + '</div>' : '') +
      '</div>' +
      '<button class="map-pin-edit-btn" onclick="event.stopPropagation();_mapOpenPinModal(\x27' + pin.id + ('\x27)" title="Edit" aria-label="Edit ' + escHtml(pin.name || 'pin') + '">' + _icon('pencil') + '</button>') +
    '</div>';
  }).join('');
}

// Base map styles. Every source here is keyless; Google tiles would need the
// Maps JS SDK and its key, so they are not offered as a raster layer.
const _MAP_BASES = {
  street: { label: 'Street', url: 'https://{s}.tile.openstreetmap.org/{z}/{x}/{y}.png', maxZoom: 19,
    attribution: '\u00a9 <a href="https://www.openstreetmap.org/copyright">OpenStreetMap</a>' },
  // The street tiles, recolored in map.css. CARTO's light and dark tiles were
  // here until 2026-12-26, by when each one read "API KEY REQUIRED".
  light: { label: 'Light', className: 'map-tiles-light', url: 'https://{s}.tile.openstreetmap.org/{z}/{x}/{y}.png', maxZoom: 19,
    attribution: '\u00a9 <a href="https://www.openstreetmap.org/copyright">OpenStreetMap</a>' },
  dark: { label: 'Dark', className: 'map-tiles-dark', url: 'https://{s}.tile.openstreetmap.org/{z}/{x}/{y}.png', maxZoom: 19,
    attribution: '\u00a9 <a href="https://www.openstreetmap.org/copyright">OpenStreetMap</a>' },
  satellite: { label: 'Satellite', url: 'https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{z}/{y}/{x}', maxZoom: 19,
    attribution: 'Tiles \u00a9 Esri, Maxar, Earthstar Geographics' },
  cycling: { label: 'Cycling', url: 'https://{s}.tile-cyclosm.openstreetmap.fr/cyclosm/{z}/{x}/{y}.png', maxZoom: 18,
    attribution: '\u00a9 <a href="https://www.openstreetmap.org/copyright">OpenStreetMap</a>, <a href="https://www.cyclosm.org">CyclOSM</a>' },
  terrain: { label: 'Terrain', url: 'https://{s}.tile.opentopomap.org/{z}/{x}/{y}.png', maxZoom: 17,
    attribution: '\u00a9 <a href="https://www.openstreetmap.org/copyright">OpenStreetMap</a>, SRTM \u00a9 <a href="https://opentopomap.org">OpenTopoMap</a>' },
};
let _mapBaseLayer = null;
let _mapBaseKey = '';








// "YOU ARE HERE" (owner, 2026-10-11: "there should be a clear pin on where
// i am"). Locate Me used to fly the map to the fix and draw nothing there.
// Now: a blue dot with a white ring and a pulse, inside a circle sized to the
// fix's accuracy, kept live with watchPosition while the Map tab is open and
// stopped when it closes. It starts on its own only if location is already
// allowed, so opening the map never pops a permission prompt.
let _mapMeMarker = null, _mapMeCircle = null, _mapMeWatch = null, _mapMeFlyNext = false;
function _mapMeShow(pos) {
  const lat = pos.coords.latitude, lng = pos.coords.longitude, acc = Math.round(pos.coords.accuracy || 0);
  _mapUserLoc = { lat: lat, lng: lng };
  if (!_map) return;
  const icon = L.divIcon({ className: 'map-me', html: '<span class="map-me-pulse"></span><span class="map-me-dot"></span>', iconSize: [22, 22], iconAnchor: [11, 11] });
  if (!_mapMeMarker) {
    _mapMeMarker = L.marker([lat, lng], { icon: icon, zIndexOffset: 10000, keyboard: false, title: 'You are here' })
      .bindTooltip('You are here', { direction: 'top', offset: [0, -10] }).addTo(_map);
    _mapMeCircle = L.circle([lat, lng], { radius: acc, color: 'color-mix(in srgb, var(--accent) 80%, var(--shade))', weight: 1, opacity: 0.5, fillColor: 'color-mix(in srgb, var(--accent) 80%, var(--shade))', fillOpacity: 0.12, interactive: false }).addTo(_map);
  } else {
    _mapMeMarker.setLatLng([lat, lng]);
    _mapMeCircle.setLatLng([lat, lng]).setRadius(acc);
  }
  _mapMeMarker.setTooltipContent('You are here' + (acc ? ' (within ' + _mapFmtDist(acc) + ')' : ''));
  if (_mapMeFlyNext) { _mapMeFlyNext = false; _map.flyTo([lat, lng], Math.max(_map.getZoom(), 15)); }
  if (_mapSettings.sortBy === 'distance') _mapRenderPins();  // re-rank around me
}
function _mapMeStart(fly) {
  if (!navigator.geolocation) { showToast('This browser has no location access.'); return; }
  if (fly) {
    _mapMeFlyNext = true;
    if (_mapUserLoc && _mapMeMarker && _map) { _mapMeFlyNext = false; _map.flyTo([_mapUserLoc.lat, _mapUserLoc.lng], Math.max(_map.getZoom(), 15)); }
  }
  if (_mapMeWatch !== null) return;
  _mapMeWatch = navigator.geolocation.watchPosition(_mapMeShow, function(err) {
    if (fly) showToast('Could not get your location' + (err && err.message ? ': ' + err.message : '') + '.');
    if (err && err.code === 1) _mapMeStop();   // permission denied: stop asking
  }, { enableHighAccuracy: true, maximumAge: 15000, timeout: 20000 });
}
function _mapMeStop() {
  if (_mapMeWatch !== null && navigator.geolocation) navigator.geolocation.clearWatch(_mapMeWatch);
  _mapMeWatch = null;
}
async function _mapMeAuto() {
  try {
    const st = navigator.permissions && await navigator.permissions.query({ name: 'geolocation' });
    if (st && st.state === 'granted') _mapMeStart(false);
  } catch (e) { console.warn('[map] location permission unknown', e); }
}
function _mapLocateMe() { _mapMeStart(true); }

// Haversine distance in meters (AMUX-1865 #5).
function _mapDist(lat1, lng1, lat2, lng2) {
  var toRad = Math.PI / 180;
  var dLat = (lat2 - lat1) * toRad, dLng = (lng2 - lng1) * toRad;
  var a = Math.sin(dLat/2)*Math.sin(dLat/2) +
    Math.cos(lat1*toRad)*Math.cos(lat2*toRad)*Math.sin(dLng/2)*Math.sin(dLng/2);
  return 6371000 * 2 * Math.atan2(Math.sqrt(a), Math.sqrt(1-a));
}

function _mapFmtDist(m) {
  if (!isFinite(m)) return '';
  var mi = m / 1609.344;
  return mi < 0.1 ? Math.round(m*3.281) + ' ft' : mi.toFixed(mi < 10 ? 1 : 0) + ' mi';
}

function _mapSetSort(v) {
  _mapSettings.sortBy = v;
  _mapKeep('amux_map_settings', _mapSettings);
  _mapSave();
  _mapRenderPins();
}

// ── Export / import (AMUX-1865 #6) — GeoJSON + CSV for backup/share/bulk-add ──
function _mapDownload(filename, text, mime) {
  var blob = new Blob([text], { type: mime || 'text/plain' });
  var url = URL.createObjectURL(blob);
  var a = document.createElement('a');
  a.href = url; a.download = filename;
  document.body.appendChild(a); a.click();
  setTimeout(function(){ document.body.removeChild(a); URL.revokeObjectURL(url); }, 100);
}

function _mapTagNames(pin) {
  return (pin.tags||[]).map(function(tid){ var t=_mapTags.find(function(x){return x.id===tid;}); return t?t.name:''; }).filter(Boolean);
}

function _mapExportGeoJSON() {
  var fc = { type: 'FeatureCollection', features: _mapPins.map(function(p){
    return { type: 'Feature',
      geometry: { type: 'Point', coordinates: [parseFloat(p.lng), parseFloat(p.lat)] },
      properties: { name: p.name||'', desc: p.desc||'', notes: p.notes||'', tags: _mapTagNames(p),
        rating: p.rating, priceLevel: p.priceLevel, placeId: p.placeId } };
  }) };
  _mapDownload('amux-map-' + Date.now() + '.geojson', JSON.stringify(fc, null, 2), 'application/geo+json');
}

function _mapExportCSV() {
  var q = function(s){ s = (s==null?'':String(s)); return '"' + s.replace(/"/g,'""') + '"'; };
  var rows = [['name','lat','lng','desc','notes','tags','rating','priceLevel'].join(',')];
  _mapPins.forEach(function(p){
    rows.push([q(p.name), p.lat, p.lng, q(p.desc||''), q(p.notes||''), q(_mapTagNames(p).join('; ')),
      (p.rating==null?'':p.rating), (p.priceLevel==null?'':p.priceLevel)].join(','));
  });
  _mapDownload('amux-map-' + Date.now() + '.csv', rows.join('\n'), 'text/csv');
}


// Minimal CSV row parser (handles quoted fields + escaped quotes).
function _mapParseCSV(text) {
  var lines = text.replace(/\r\n/g,'\n').replace(/\r/g,'\n').split('\n').filter(function(l){return l.length;});
  return lines.map(function(line){
    var out=[], cur='', inq=false;
    for (var i=0;i<line.length;i++){ var c=line[i];
      if (inq){ if(c==='"'){ if(line[i+1]==='"'){cur+='"';i++;} else inq=false; } else cur+=c; }
      else { if(c===','){out.push(cur);cur='';} else if(c==='"'){inq=true;} else cur+=c; }
    }
    out.push(cur); return out;
  });
}

function _mapTagIdsFromNames(names) {
  var ids = [];
  names.forEach(function(nm){ nm=(nm||'').trim(); if(!nm) return;
    var t=_mapTags.find(function(x){return x.name.toLowerCase()===nm.toLowerCase();});
    if (t) ids.push(t.id);
  });
  return ids;
}

function _mapImportFile(input) {
  var file = input.files && input.files[0]; if (!file) return;
  var reader = new FileReader();
  reader.onload = function(e){
    var text = e.target.result, incoming = [];
    try {
      if (/\.csv$/i.test(file.name)) {
        var rows = _mapParseCSV(text);
        var hdr = rows.shift().map(function(h){return h.trim().toLowerCase();});
        var ix = function(n){ return hdr.indexOf(n); };
        rows.forEach(function(r){
          var lat=parseFloat(r[ix('lat')]), lng=parseFloat(r[ix('lng')!==-1?ix('lng'):ix('lon')]);
          if (isNaN(lat)||isNaN(lng)) return;
          incoming.push({ name:(r[ix('name')]||'').trim(), lat:lat, lng:lng,
            desc:(ix('desc')!==-1?r[ix('desc')]:'')||'', notes:(ix('notes')!==-1?r[ix('notes')]:'')||'',
            tags:(ix('tags')!==-1?(r[ix('tags')]||'').split(/[;,]/):[]) });
        });
      } else {
        var gj = JSON.parse(text);
        var feats = gj.type==='FeatureCollection' ? gj.features : (gj.type==='Feature' ? [gj] : []);
        feats.forEach(function(f){
          if (!f.geometry || f.geometry.type!=='Point') return;
          var co=f.geometry.coordinates, p=f.properties||{};
          incoming.push({ name:(p.name||'').trim(), lat:co[1], lng:co[0], desc:p.desc||'', notes:p.notes||'',
            tags:Array.isArray(p.tags)?p.tags:[], rating:p.rating, priceLevel:p.priceLevel, placeId:p.placeId });
        });
      }
    } catch(err){ showToast('Import failed: ' + err.message); input.value=''; return; }
    // Dedup against existing pins by name + ~11m coord match
    var added=0, skipped=0;
    incoming.forEach(function(n){
      if (isNaN(n.lat)||isNaN(n.lng)) { skipped++; return; }
      var dup=_mapPins.some(function(p){ return (p.name||'').toLowerCase()===(n.name||'').toLowerCase() &&
        Math.abs(p.lat-n.lat)<1e-4 && Math.abs(p.lng-n.lng)<1e-4; });
      if (dup){ skipped++; return; }
      var pin={ id:'pin_'+Date.now()+'_'+added, name:n.name||'Imported pin', lat:n.lat, lng:n.lng,
        desc:n.desc||'', notes:n.notes||'', tags:_mapTagIdsFromNames(n.tags||[]), createdAt:Date.now() };
      if (typeof n.rating==='number') pin.rating=n.rating;
      if (typeof n.priceLevel==='number') pin.priceLevel=n.priceLevel;
      if (n.placeId) pin.placeId=n.placeId;
      _mapPutPin(pin); added++;
    });
    input.value='';
    showToast('Imported ' + added + ' pin' + (added===1?'':'s') + (skipped?(' · ' + skipped + ' skipped (dupe/invalid)'):''));
  };
  reader.readAsText(file);
}





function _mapOpenPinModal(id, latlng) {
  _mapEditingPin = id;
  const pin = id ? _mapPins.find(function(p) { return p.id === id; }) : null;
  document.getElementById('map-pin-modal-title').textContent = pin ? 'Edit Pin' : 'Add Pin';
  document.getElementById('map-pin-name').value = pin ? (pin.name||'') : '';
  document.getElementById('map-pin-desc').value = pin ? (pin.desc||'') : '';
  document.getElementById('map-pin-notes').value = pin ? (pin.notes||'') : '';
  document.getElementById('map-pin-thumb').value = pin ? (pin.thumbnail||'') : '';
  document.getElementById('map-pin-lat').value = pin ? pin.lat : (latlng ? latlng.lat.toFixed(6) : '');
  document.getElementById('map-pin-lng').value = pin ? pin.lng : (latlng ? latlng.lng.toFixed(6) : '');
  const hint = document.getElementById('map-pin-coords-hint');
  if (latlng) hint.textContent = 'Dropped at ' + latlng.lat.toFixed(5) + ', ' + latlng.lng.toFixed(5);
  else hint.textContent = '';
  const pinTags = pin ? (pin.tags||[]) : [];
  const tagsRow = document.getElementById('map-pin-tags-row');
  if (_mapTags.length === 0) {
    tagsRow.innerHTML = '<span class="map-dim">No groups yet. Add one under Saved.</span>';
  } else {
    tagsRow.innerHTML = _mapTags.map(function(tag) {
      const checked = pinTags.includes(tag.id);
      const labelStyle = checked
        ? 'background:' + tag.color + ';border-color:' + tag.color + ';color:var(--on-solid);'
        : 'border-color:' + tag.color + '88;color:var(--text);';
      return '<label class="map-tag-check' + (checked ? ' checked' : '') + '" style="' + labelStyle + '" onclick="_mapToggleTagCheck(this)">' +
        '<input type="checkbox" value="' + tag.id + '"' + (checked ? ' checked' : '') + '>' +
        '<span class="map-tag-swatch" data-color="' + tag.color + '" style="background:' + (checked ? 'color-mix(in srgb, var(--on-solid) 50%, transparent)' : tag.color) + '"></span>' +
        '<span>' + escHtml(tag.name) + '</span></label>';
    }).join('');
  }
  document.getElementById('map-pin-status').value = pin ? (pin.status || '') : '';
  document.getElementById('map-pin-rating').value = pin && pin.myRating ? String(pin.myRating) : '';
  document.getElementById('map-pin-event').value = pin && pin.eventAt ? String(pin.eventAt).slice(0, 16) : '';
  document.getElementById('map-pin-facts').innerHTML = pin ? _mapPinFactsHtml(pin) : '';
  document.getElementById('map-pin-place-row').style.display = pin ? '' : 'none';
  const hist = document.getElementById('map-pin-history'); hist.hidden = true; hist.innerHTML = '';
  document.getElementById('map-pin-delete-btn').hidden = !pin;
  const modal = document.getElementById('map-pin-modal');
  modal.style.display = 'flex';
  setTimeout(function() { document.getElementById('map-pin-name').focus(); }, 50);
}

function _mapToggleTagCheck(label) {
  const cb = label.querySelector('input');
  cb.checked = !cb.checked;
  label.classList.toggle('checked', cb.checked);
  const swatch = label.querySelector('.map-tag-swatch');
  const tagColor = swatch ? swatch.dataset.color : '';
  if (cb.checked) {
    label.style.background = tagColor;
    label.style.borderColor = tagColor;
    label.style.color = 'var(--on-solid)';
    if (swatch) swatch.style.background = 'color-mix(in srgb, var(--on-solid) 50%, transparent)';
  } else {
    label.style.background = '';
    label.style.borderColor = tagColor + '88';
    label.style.color = '';
    if (swatch) swatch.style.background = tagColor;
  }
}

function _mapClosePinModal() {
  document.getElementById('map-pin-modal').style.display = 'none';
  _mapEditingPin = null;
  window._mapPendingPlace = null;
  _mapExitDropMode();
}

function _mapSavePin() {
  const name = document.getElementById('map-pin-name').value.trim();
  const desc = document.getElementById('map-pin-desc').value.trim();
  const notes = document.getElementById('map-pin-notes').value.trim();
  const thumbnail = document.getElementById('map-pin-thumb').value.trim();
  const lat = parseFloat(document.getElementById('map-pin-lat').value);
  const lng = parseFloat(document.getElementById('map-pin-lng').value);
  if (!name) { document.getElementById('map-pin-name').focus(); return; }
  if (isNaN(lat) || isNaN(lng)) { showAlert('Please enter valid coordinates.'); return; }
  const tags = Array.from(document.querySelectorAll('#map-pin-tags-row input[type=checkbox]:checked')).map(function(cb) { return cb.value; });
  const status = document.getElementById('map-pin-status').value;
  const ratingV = document.getElementById('map-pin-rating').value;
  const eventAt = document.getElementById('map-pin-event').value;
  var pin;
  if (_mapEditingPin) {
    const old = _mapPins.find(function(p) { return p.id === _mapEditingPin; });
    if (!old) return;
    pin = Object.assign({}, old);
  } else {
    pin = { id: 'pin_'+Date.now(), createdAt: Date.now() };
    if (window._mapPendingPlace) { Object.assign(pin, window._mapPendingPlace); }
  }
  Object.assign(pin, { name: name, desc: desc, notes: notes, lat: lat, lng: lng, tags: tags, status: status,
    myRating: ratingV ? parseInt(ratingV, 10) : null, eventAt: eventAt });   // `rating` is Google's; keep it
  if (status && pin.statusSource) delete pin.statusSource;   // set by hand now
  if (thumbnail) pin.thumbnail = thumbnail; else delete pin.thumbnail;
  window._mapPendingPlace = null;
  _mapClosePinModal();
  _mapPutPin(pin);
}

async function _mapDeletePin() {
  if (!_mapEditingPin || !(await showConfirm('Delete this pin?', 'Delete', true))) return;
  const id = _mapEditingPin;
  _mapClosePinModal();
  _mapRemovePin(id);
}

function _mapAddTag() { _mapOpenTagModal(null); }
function _mapEditTag(id) { _mapOpenTagModal(id); }

function _mapOpenTagModal(id) {
  _mapEditingTag = id;
  const tag = id ? _mapTags.find(function(t) { return t.id === id; }) : null;
  document.getElementById('map-tag-modal-title').textContent = tag ? 'Edit Group' : 'New Group';
  document.getElementById('map-tag-name').value = tag ? tag.name : '';
  document.getElementById('map-tag-color').value = tag ? tag.color : '#' + Math.floor(Math.random()*0xffffff).toString(16).padStart(6,'0');
  const catSel = document.getElementById('map-tag-category');
  catSel.innerHTML = '<option value="">No category</option>' + _mapTagGroups.map(function(c) { return '<option value="' + escHtml(c.id) + '">' + escHtml(c.name) + '</option>'; }).join('');
  catSel.value = tag ? (tag.category || '') : '';
  document.getElementById('map-tag-category-new').value = '';
  document.getElementById('map-tag-delete-btn').hidden = !tag;
  document.getElementById('map-tag-modal').style.display = 'flex';
  setTimeout(function() { document.getElementById('map-tag-name').focus(); }, 50);
}

function _mapCloseTagModal() {
  document.getElementById('map-tag-modal').style.display = 'none';
  _mapEditingTag = null;
}

function _mapSaveTag() {
  const name = document.getElementById('map-tag-name').value.trim();
  const color = document.getElementById('map-tag-color').value;
  if (!name) { document.getElementById('map-tag-name').focus(); return; }
  // A new category typed in wins over the picker.
  var category = document.getElementById('map-tag-category').value;
  const newCat = document.getElementById('map-tag-category-new').value.trim();
  if (newCat) {
    const found = _mapTagGroups.find(function(c) { return c.name.toLowerCase() === newCat.toLowerCase(); });
    if (found) category = found.id;
    else { category = 'cat_' + Date.now(); _mapTagGroups.push({ id: category, name: newCat }); }
  }
  if (_mapEditingTag) {
    const tag = _mapTags.find(function(t) { return t.id === _mapEditingTag; });
    if (tag) { tag.name=name; tag.color=color; tag.category=category; }
  } else {
    _mapTags.push({ id: 'tag_'+Date.now(), name: name, color: color, category: category });
  }
  _mapSave(); _mapCloseTagModal(); _mapRenderTags(); _mapRenderPins(); _mapRenderMarkers();
}

async function _mapDeleteTag() {
  if (!_mapEditingTag || !(await showConfirm('Delete this group? It will be removed from all pins.', 'Delete', true))) return;
  const tagId = _mapEditingTag;
  const ids = _mapPins.filter(function(p) { return (p.tags||[]).indexOf(tagId) !== -1; }).map(function(p) { return p.id; });
  _mapTags = _mapTags.filter(function(t) { return t.id !== tagId; });
  _mapFilterTags.delete(tagId);
  _mapSave(); _mapCloseTagModal();
  if (ids.length) _mapBulk(ids, 'remove_tags', [tagId]); else _mapRerender();
}

// ── Map: status, lists, table + bulk edits, duplicates, places (2026-10-20) ──
function _mapStars(n) { return n ? (_icon('star', 'ic-fill')).repeat(n) + '<span class="map-stars-off">' + (_icon('star', 'ic-fill')).repeat(5 - n) + '</span>' : ''; }

// One line under a pin's name: status, your rating, visits, a closed warning.
function _mapStatusLine(pin) {
  const bits = [];
  if (pin.status && _MAP_STATUS[pin.status]) bits.push('<span class="map-status-pill map-status-' + pin.status + '">' + _MAP_STATUS[pin.status] + '</span>');
  if (pin.myRating) bits.push('<span class="map-stars" aria-label="' + pin.myRating + ' of 5">' + _mapStars(pin.myRating) + '</span>');
  const v = pin.visits || {};
  if (v.count) bits.push('<span class="map-visit-note">' + v.count + ' visit' + (v.count === 1 ? '' : 's') + (v.last ? ', last ' + escHtml(String(v.last).slice(0, 10)) : '') + '</span>');
  if (pin.place && pin.place.businessStatus === 'CLOSED_TEMPORARILY') bits.push('<span class="map-visit-note">temporarily closed</span>');
  return bits.length ? '<div class="map-pin-statusline">' + bits.join(' ') + '</div>' : '';
}

function _mapRenderStatus() {
  const el = document.getElementById('map-status-list');
  if (!el) return;
  const counts = {};
  _mapPins.forEach(function(p) { counts[p.status || ''] = (counts[p.status || ''] || 0) + 1; });
  el.innerHTML = Object.keys(_MAP_STATUS).map(function(k) {
    const on = _mapStatusFilter.has(k);
    return '<button type="button" class="map-tag-chip map-status-chip' + (on ? ' tag-active' : '') + '" data-status="' + k + '" aria-pressed="' + on + '" onclick="_mapToggleStatus(\x27' + k + '\x27)">' + _MAP_STATUS[k] + ' <span class="map-chip-n">' + (counts[k] || 0) + '</span></button>';
  }).join('');
}

function _mapToggleStatus(k) {
  if (_mapStatusFilter.has(k)) _mapStatusFilter.delete(k); else _mapStatusFilter.add(k);
  _mapActiveList = '';
  _mapRerender();
}

// Saved lists: a name for the groups, statuses and search selected now.
function _mapCurrentFilter() {
  return { tags: Array.from(_mapFilterTags), status: Array.from(_mapStatusFilter), q: _mapSearchQ || '' };
}

function _mapRenderLists() {
  const sel = document.getElementById('map-list-select');
  if (!sel) return;
  sel.innerHTML = '<option value="">All pins</option>' +
    _mapLists.map(function(l) { return '<option value="' + escHtml(l.id) + '">' + escHtml(l.name) + '</option>'; }).join('') +
    '<option value="__new">Save current filter as a list…</option>';
  sel.value = _mapActiveList || '';
  const bar = document.getElementById('map-list-bar');
  if (bar) bar.hidden = !_mapActiveList;
  const share = document.getElementById('map-list-share-status');
  if (share && !_mapActiveList) share.textContent = '';
}

function _mapListPick(v) {
  if (v === '__new') { _mapRenderLists(); return _mapOpenListModal(); }
  _mapActiveList = v;
  const l = _mapLists.find(function(x) { return x.id === v; });
  _mapFilterTags = new Set(l ? (l.filter.tags || []) : []);
  _mapStatusFilter = new Set(l ? (l.filter.status || []) : []);
  _mapSearchQ = l ? (l.filter.q || '') : '';
  _mapQuery = _mapSearchQ;
  _mapPanesSync();
  _mapRerender();
  if (v) _mapShareStatus(v);
}

function _mapOpenListModal() {
  document.getElementById('map-list-name').value = '';
  const f = _mapCurrentFilter();
  const parts = [];
  if (f.tags.length) parts.push(f.tags.map(function(t) { const x = _mapTags.find(function(y) { return y.id === t; }); return x ? x.name : t; }).join(', '));
  if (f.status.length) parts.push(f.status.map(function(k) { return _MAP_STATUS[k]; }).join(', '));
  if (f.q) parts.push('“' + f.q + '”');
  document.getElementById('map-list-summary').textContent = parts.length ? 'Saves: ' + parts.join(' · ') : 'Nothing is filtered, so this list will show every pin.';
  document.getElementById('map-list-modal').style.display = 'flex';
  setTimeout(function() { document.getElementById('map-list-name').focus(); }, 50);
}

function _mapSaveList() {
  const name = document.getElementById('map-list-name').value.trim();
  if (!name) { document.getElementById('map-list-name').focus(); return; }
  const l = { id: 'list_' + Date.now(), name: name, filter: _mapCurrentFilter() };
  _mapLists.push(l);
  _mapActiveList = l.id;
  _mapSave();
  _mapCloseModal('map-list-modal');
  _mapRenderLists();
  showToast('Saved list “' + name + '”');
}

async function _mapDeleteList() {
  const l = _mapLists.find(function(x) { return x.id === _mapActiveList; });
  if (!l || !(await showConfirm('Delete the list “' + l.name + '”? Its pins stay.', 'Delete', true))) return;
  apiCall(API + '/api/map/lists/' + encodeURIComponent(l.id) + '/share', { method: 'DELETE' });
  _mapLists = _mapLists.filter(function(x) { return x.id !== l.id; });
  _mapActiveList = '';
  _mapSave();
  _mapListPick('');
}

async function _mapShareStatus(id) {
  const el = document.getElementById('map-list-share-status');
  const btn = document.getElementById('map-list-share-btn');
  if (!el || !btn) return;
  const r = await fetch(API + '/api/map/lists/' + encodeURIComponent(id) + '/share').then(function(x) { return x.ok ? x.json() : null; }).catch(function() { return null; });
  if (id !== _mapActiveList) return;
  if (r && r.shared) {
    const url = location.origin + r.url;
    el.innerHTML = 'Shared: <a href="' + escHtml(url) + '" target="_blank" rel="noopener" id="map-list-share-link">' + escHtml(url) + '</a>';
    btn.textContent = 'Stop sharing';
    btn.dataset.shared = '1';
  } else {
    el.textContent = 'Not shared';
    btn.textContent = 'Share link';
    btn.dataset.shared = '';
  }
}

async function _mapShareToggle() {
  const id = _mapActiveList; if (!id) return;
  const btn = document.getElementById('map-list-share-btn');
  if (btn.dataset.shared) {
    await apiCall(API + '/api/map/lists/' + encodeURIComponent(id) + '/share', { method: 'DELETE' });
    showToast('Link turned off');
  } else {
    if (!(await showConfirm('Anyone with the link will see this list’s pins: names, descriptions, groups, status and rating. Notes and visits stay private. Create the link?'))) return;
    // A list saved a moment ago may still be on its way to the server; sharing
    // before it lands answers "no saved list" (CI, 2026-10-24).
    if (_mapMetaSaving) await Promise.resolve(_mapMetaSaving).catch(function() {});
    const r = await apiCall(API + '/api/map/lists/' + encodeURIComponent(id) + '/share', { method: 'POST' });
    const d = r ? await r.json().catch(function() { return null; }) : null;
    if (d && d.url) {
      const url = location.origin + d.url;
      try { await navigator.clipboard.writeText(url); showToast('Link copied'); } catch (e) { showToast('Link created'); }
    }
  }
  _mapShareStatus(id);
}

// Table view: every visible pin with a checkbox; the bar above edits the
// selected pins together.
function _mapToggleTable() {
  _mapView = _mapView === 'table' ? 'list' : 'table';
  _mapKeep('amux_map_view', _mapView);
  const b = document.getElementById('map-table-btn');
  if (b) b.setAttribute('aria-pressed', _mapView === 'table' ? 'true' : 'false');
  const sb = document.getElementById('map-sidebar');
  if (sb) sb.classList.toggle('map-sidebar-wide', _mapView === 'table');
  _mapRenderPins();
  if (_map) setTimeout(function() { _map.invalidateSize(); }, 310);
}

function _mapTableHtml(pins) {
  const all = pins.length > 0 && pins.every(function(p) { return _mapSelected.has(p.id); });
  return '<table class="map-table"><thead><tr>' +
    '<th><input type="checkbox" aria-label="Select all shown" ' + (all ? 'checked ' : '') + 'onclick="_mapSelectAll(this.checked)"></th>' +
    '<th>Name</th><th>Status</th><th>Rating</th><th>Groups</th><th>Last visit</th></tr></thead><tbody>' +
    pins.map(function(p) {
      const tags = (p.tags || []).map(function(t) { const x = _mapTags.find(function(y) { return y.id === t; }); return x ? '<span class="map-pin-tag" style="--tag:' + x.color + '">' + escHtml(x.name) + '</span>' : ''; }).join('');
      return '<tr data-pin="' + escHtml(p.id) + '"' + (_mapSelected.has(p.id) ? ' class="selected"' : '') + '>' +
        '<td><input type="checkbox" aria-label="Select ' + escHtml(p.name || '') + '" ' + (_mapSelected.has(p.id) ? 'checked ' : '') + 'onclick="_mapSelect(\x27' + p.id + '\x27,this.checked)"></td>' +
        '<td><a href="#" onclick="event.preventDefault();_mapOpenPin(\x27' + p.id + '\x27)">' + escHtml(p.name || 'Unnamed') + '</a></td>' +
        '<td>' + (p.status ? _MAP_STATUS[p.status] || p.status : '') + '</td>' +
        '<td class="map-stars">' + _mapStars(p.myRating || 0) + '</td>' +
        '<td>' + tags + '</td>' +
        '<td>' + escHtml(String((p.visits || {}).last || '').slice(0, 10)) + '</td></tr>';
    }).join('') + '</tbody></table>';
}

function _mapSelect(id, on) { if (on) _mapSelected.add(id); else _mapSelected.delete(id); _mapRenderPins(); }
function _mapSelectAll(on) {
  _mapVisiblePins().forEach(function(p) { if (on) _mapSelected.add(p.id); else _mapSelected.delete(p.id); });
  _mapRenderPins();
}

function _mapRenderBulkBar() {
  const bar = document.getElementById('map-bulk-bar');
  if (!bar) return;
  // Selections survive filtering, but only pins that still exist count.
  _mapSelected.forEach(function(id) { if (!_mapPins.some(function(p) { return p.id === id; })) _mapSelected.delete(id); });
  const n = _mapSelected.size;
  bar.hidden = _mapView !== 'table' || n === 0;
  if (bar.hidden) return;
  const tagOpts = _mapTags.map(function(t) { return '<option value="' + escHtml(t.id) + '">' + escHtml(t.name) + '</option>'; }).join('');
  bar.innerHTML = '<span class="map-bulk-n">' + n + ' selected</span>' +
    '<select class="input" aria-label="Set status" onchange="if(this.value){_mapBulkApply(\x27status\x27,this.value===\x27none\x27?\x27\x27:this.value)}"><option value="">Status…</option>' +
      Object.keys(_MAP_STATUS).map(function(k) { return '<option value="' + k + '">' + _MAP_STATUS[k] + '</option>'; }).join('') + '<option value="none">No status</option></select>' +
    '<select class="input" aria-label="Set rating" onchange="if(this.value){_mapBulkApply(\x27rating\x27,this.value===\x27none\x27?null:parseInt(this.value,10))}"><option value="">Rating…</option>' +
      [5,4,3,2,1].map(function(r) { return '<option value="' + r + '">' + r + (r === 1 ? ' star' : ' stars') + '</option>'; }).join('') + '<option value="none">No rating</option></select>' +
    '<select class="input" aria-label="Add group" onchange="if(this.value){_mapBulkApply(\x27add_tags\x27,[this.value])}"><option value="">Add group…</option>' + tagOpts + '</select>' +
    '<select class="input" aria-label="Remove group" onchange="if(this.value){_mapBulkApply(\x27remove_tags\x27,[this.value])}"><option value="">Remove group…</option>' + tagOpts + '</select>' +
    (n === 2 ? '<button type="button" class="btn" onclick="_mapMergeSelected()">Merge</button>' : '') +
    '<button type="button" class="btn danger" onclick="_mapBulkDelete()">Delete</button>' +
    '<button type="button" class="btn" onclick="_mapSelected.clear();_mapRenderPins()">Clear</button>';
}

function _mapBulkApply(op, value) { _mapBulk(Array.from(_mapSelected), op, value); }
async function _mapBulkDelete() {
  const n = _mapSelected.size;
  if (!n || !(await showConfirm('Delete ' + n + ' pin' + (n === 1 ? '' : 's') + '? Each one stays in the pin history.', 'Delete', true))) return;
  _mapBulk(Array.from(_mapSelected), 'delete');
}

async function _mapMerge(keep, drop) {
  const r = await apiCall(API + '/api/map/pins/merge', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ keep: keep, drop: drop }) });
  if (r) showToast('Merged');
  _mapSelected.delete(drop);
  _mapLoad();
  return !!r;
}

async function _mapMergeSelected() {
  const ids = Array.from(_mapSelected);
  if (ids.length !== 2) return;
  const a = _mapPins.find(function(p) { return p.id === ids[0]; }), b = _mapPins.find(function(p) { return p.id === ids[1]; });
  if (!a || !b || !(await showConfirm('Merge “' + b.name + '” into “' + a.name + '”? Groups and notes are combined.', 'Merge', false))) return;
  _mapMerge(a.id, b.id);
}

// Duplicates: pairs the server thinks are one place. Merge either way, or
// mark "not a duplicate" so the pair stops showing.
async function _mapOpenDuplicates() {
  const el = document.getElementById('map-dup-list');
  el.innerHTML = '<p class="ui-help">Checking…</p>';
  document.getElementById('map-dup-modal').style.display = 'flex';
  const d = await fetch(API + '/api/map/duplicates').then(function(r) { return r.ok ? r.json() : null; }).catch(function() { return null; });
  if (!d) { el.innerHTML = '<p class="ui-help">Could not check for duplicates.</p>'; return; }
  const ignored = new Set((_mapSettings.dupIgnored || []));
  const pairs = (d.pairs || []).filter(function(x) { return !ignored.has([x.a.id, x.b.id].sort().join('|')); });
  if (!pairs.length) { el.innerHTML = '<p class="ui-help">No likely duplicates among ' + (d.n_considered || 0) + ' pins.</p>'; return; }
  el.innerHTML = pairs.map(function(x) {
    const key = [x.a.id, x.b.id].sort().join('|');
    return '<div class="map-dup-pair" data-pair="' + escHtml(key) + '">' +
      '<div><b>' + escHtml(x.a.name || '') + '</b> and <b>' + escHtml(x.b.name || '') + '</b></div>' +
      '<div class="ui-help">' + escHtml(x.reason) + ', ' + Math.round(x.distance_m) + ' m apart</div>' +
      '<div class="map-dup-actions">' +
        '<button type="button" class="btn" onclick="_mapDupMerge(\x27' + x.a.id + '\x27,\x27' + x.b.id + '\x27)">Keep first</button>' +
        '<button type="button" class="btn" onclick="_mapDupMerge(\x27' + x.b.id + '\x27,\x27' + x.a.id + '\x27)">Keep second</button>' +
        '<button type="button" class="btn" onclick="_mapDupIgnore(\x27' + escHtml(key) + '\x27)">Not a duplicate</button>' +
      '</div></div>';
  }).join('');
}

async function _mapDupMerge(keep, drop) { if (await _mapMerge(keep, drop)) _mapOpenDuplicates(); }
function _mapDupIgnore(key) {
  _mapSettings.dupIgnored = (_mapSettings.dupIgnored || []).concat([key]);
  _mapSave();
  _mapOpenDuplicates();
}

function _mapCloseModal(id) { const m = document.getElementById(id); if (m) m.style.display = 'none'; }

// What the pin editor shows that you did not type: visits from location
// history and what Google last said about the place.
function _mapPinFactsHtml(pin) {
  const out = [];
  const v = pin.visits || {};
  if (v.count) out.push('Visited ' + v.count + ' time' + (v.count === 1 ? '' : 's') + (v.first ? ', first ' + escHtml(String(v.first).slice(0, 10)) : '') + (v.last ? ', last ' + escHtml(String(v.last).slice(0, 10)) : '') + ' (from location history)');
  const pl = pin.place;
  if (pl) {
    const st = pl.businessStatus === 'CLOSED_PERMANENTLY' ? 'Permanently closed' : pl.businessStatus === 'CLOSED_TEMPORARILY' ? 'Temporarily closed' : 'Open for business';
    out.push('Google: ' + st + (pl.rating ? ', ' + pl.rating + ' stars (' + (pl.ratingCount || 0) + ')' : '') + (pl.refreshedAt ? ', checked ' + escHtml(String(pl.refreshedAt).slice(0, 10)) : ''));
    if (pl.hours && pl.hours.length) out.push('<details><summary>Hours</summary>' + pl.hours.map(escHtml).join('<br>') + '</details>');
  } else if (pin.placeLink && pin.placeLink.status === 'no_match') {
    out.push('Google: no matching place found nearby');
  } else if (!pin.placeId) {
    out.push('Not linked to a Google place yet');
  }
  if (pin.calEventId) out.push('On your calendar (' + escHtml(pin.calEventId) + ')');
  return out.map(function(x) { return '<div>' + x + '</div>'; }).join('');
}

async function _mapPlaceCall(kind) {
  const id = _mapEditingPin; if (!id) return;
  const r = await apiCall(API + '/api/map/places/' + kind, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ ids: [id] }) });
  const d = r ? await r.json().catch(function() { return null; }) : null;
  if (d) showToast(kind === 'link' ? (d.linked ? 'Linked to Google' : 'No matching Google place nearby') : (d.refreshed ? 'Refreshed from Google' : 'Google did not answer'));
  await new Promise(function(res) { _mapLoadThen(res); });
  const pin = _mapPins.find(function(p) { return p.id === id; });
  if (pin && _mapEditingPin === id) document.getElementById('map-pin-facts').innerHTML = _mapPinFactsHtml(pin);
}
function _mapPlaceLink() { _mapPlaceCall('link'); }
function _mapPlaceRefresh() { _mapPlaceCall('refresh'); }

// Reload the map, then run cb.
function _mapLoadThen(cb) {
  const gen = _mapLoadingGen = ++_mapLoadGen;
  fetch(API + '/api/map').then(function(r) { return r.ok ? r.json() : null; }).then(function(d) {
    if (d && gen === _mapLoadGen) { _mapLoadingGen = 0; _mapPins = d.pins || []; _mapKeepLocalEdits(); _mapCacheLocal(); _mapRerender(); }
    cb();
  }).catch(function() { cb(); });
}

async function _mapPinHistory() {
  const id = _mapEditingPin; if (!id) return;
  const el = document.getElementById('map-pin-history');
  el.hidden = false; el.innerHTML = 'Loading…';
  const d = await fetch(API + '/api/map/pins/' + encodeURIComponent(id) + '/history').then(function(r) { return r.ok ? r.json() : null; }).catch(function() { return null; });
  if (!d) { el.textContent = 'Could not load the history.'; return; }
  el.innerHTML = (d.history || []).map(function(h) {
    const changed = [];
    if (h.before && h.after) Object.keys(Object.assign({}, h.before, h.after)).forEach(function(k) {
      if (JSON.stringify(h.before[k]) !== JSON.stringify(h.after[k])) changed.push(k);
    });
    return '<div class="map-hist-row"><span>' + escHtml(String(h.at).replace('T', ' ').slice(0, 16)) + '</span> <b>' + escHtml(h.action) + '</b> by ' + escHtml(h.actor) + (changed.length ? ': ' + escHtml(changed.join(', ')) : '') + '</div>';
  }).join('') || 'No changes recorded yet.';
}

// Link every unlinked pin to Google. Each pin is one billed Google request,
// so the count goes in the question.
async function _mapLinkAllPlaces() {
  const n = _mapPins.filter(function(p) { return !p.placeId && !(p.placeLink && p.placeLink.status === 'no_match'); }).length;
  if (!n) { showToast('Every pin is already linked or checked'); return; }
  if (!(await showConfirm('Look up ' + n + ' pin' + (n === 1 ? '' : 's') + ' on Google? Each is one Google Places request on your API key.'))) return;
  const r = await apiCall(API + '/api/map/places/link', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ limit: n }) });
  const d = r ? await r.json().catch(function() { return null; }) : null;
  if (d) showToast('Linked ' + d.linked + ', no match ' + d.no_match + (d.failed ? ', failed ' + d.failed : ''));
  _mapLoad();
}


// ── Map details: Location history (AMUX-5458, docs/design/location-history.md) ──
// Where the owner has been, recorded by the amux iPhone app and stored on this
// server (/api/map/location). Stops and trips are computed by the server; this
// tab draws one day (or a range) and lists it as a timeline. Inside the iPhone
// app a native bridge (`amuxLocation`) adds the tracking switch and status.
let _mapTab = localStorage.getItem('amux_map_tab') === 'history' ? 'history' : 'pins';
let _locDayStart = null;          // Date at local midnight of the shown day
let _locRange = null;             // {from, to} epoch seconds when a range is shown
let _locSegments = [];
let _locLayer = null;
let _locHighlight = null;
let _locLoading = 0;
// Colours follow the owner's mockup (2026-10-03): drive blue, walk green, bike orange.
const _LOC_MODE = {
  driving: {label: 'Driving', short: 'Drive', color: 'color-mix(in srgb, var(--accent) 87%, var(--shade))', icon: (_icon('car'))},
  walking: {label: 'Walking', short: 'Walk', color: 'color-mix(in srgb, var(--green) 87%, var(--bg))', icon: (_icon('footprints'))},
  cycling: {label: 'Cycling', short: 'Bike', color: 'var(--orange)', icon: (_icon('bike'))},
  running: {label: 'Running', short: 'Run', color: 'color-mix(in srgb, var(--red) 93%, var(--card))', icon: (_icon('footprints'))},
  train:   {label: 'Train', short: 'Train', color: 'var(--purple)', icon: (_icon('train-front'))},
  still:   {label: 'Stays', short: 'Stays', color: 'color-mix(in srgb, var(--yellow) 93%, var(--card))', icon: (_icon('map-pin'))},
  unknown: {label: 'Moving', short: 'Moving', color: 'var(--dim)', icon: '•'},
  stop:    {label: 'Stop', short: 'Stop', color: 'color-mix(in srgb, var(--yellow) 83%, var(--on-solid))', icon: (_icon('map-pin'))},
  // The server's "gap": two places with no fixes between them (the phone
  // stopped recording). Straight-line distance, drawn dashed, never a trip.
  gap:     {label: 'Moved, not recorded', short: 'Gap', color: 'var(--dim)', icon: (_icon('circle-help'))},
};
function _mapSidebarTab(tab) {
  _mapTab = tab === 'history' ? 'history' : 'pins';
  _mapKeep('amux_map_tab', _mapTab);
  if (!document.getElementById('map-pins-pane')) return;
  if (_mapPanel.kind !== 'home') _mapShow({ kind: 'home' });
  _mapPanesSync();
  if (typeof _navSoon === 'function') _navSoon();
  if (_mapTab === 'history') {
    _locNative('status');
    if (_locPane === 'day') _locShowDay(); else _locShowOverview();
  } else if (_map) {
    if (_locLayer) { _map.removeLayer(_locLayer); _locLayer = null; }
    _locHeatClear();
  }
}
function _locDateValue(d) {
  return d.getFullYear() + '-' + String(d.getMonth() + 1).padStart(2, '0') + '-' + String(d.getDate()).padStart(2, '0');
}
function _locSetDay(value) {
  let d;
  if (value) { const [y, m, dd] = value.split('-').map(Number); d = new Date(y, m - 1, dd); }
  else { d = new Date(); d.setHours(0, 0, 0, 0); }
  _locDayStart = d; _locRange = null;
  const input = document.getElementById('map-loc-date');
  if (input) input.value = _locDateValue(d);
  _locLoad();
}
function _locShift(days) {
  const d = new Date(_locDayStart || new Date());
  d.setDate(d.getDate() + days); d.setHours(0, 0, 0, 0);
  _locSetDay(_locDateValue(d));
}
function _locApplyRange() {
  const f = document.getElementById('map-loc-from')?.value, t = document.getElementById('map-loc-to')?.value;
  if (!f || !t) { showToast('Pick both dates for the range'); return; }
  const [fy, fm, fd] = f.split('-').map(Number), [ty, tm, td] = t.split('-').map(Number);
  const from = new Date(fy, fm - 1, fd).getTime() / 1000, to = new Date(ty, tm - 1, td + 1).getTime() / 1000;
  if (!(to > from)) { showToast('The range must end after it starts'); return; }
  _locRange = {from, to};
  _locLoad();
}
function _locWindow() {
  if (_locRange) return _locRange;
  const start = _locDayStart || new Date(new Date().setHours(0, 0, 0, 0));
  const end = new Date(start); end.setDate(end.getDate() + 1);
  return {from: start.getTime() / 1000, to: end.getTime() / 1000};
}
function _locFmtDur(s) {
  s = Math.max(0, Math.round(s || 0));
  const h = Math.floor(s / 3600), m = Math.round((s % 3600) / 60);
  return h ? h + ' h ' + m + ' min' : m + ' min';
}
// Miles where the reader's region uses them (US, UK, Liberia, Myanmar),
// kilometres elsewhere.
const _locMiles = (() => {
  try { return ['US', 'GB', 'LR', 'MM'].includes(new Intl.Locale(navigator.language || 'en-US').maximize().region); }
  catch (e) { return true; }
})();
function _locFmtDist(m) {
  if (!m) return '';
  if (_locMiles) {
    const mi = m / 1609.344;
    if (mi < 0.1) return Math.round(m * 3.28084).toLocaleString() + ' ft';
    return (mi >= 100 ? Math.round(mi).toLocaleString() : mi.toFixed(1)) + ' mi';
  }
  return m >= 1000 ? (m >= 100000 ? Math.round(m / 1000).toLocaleString() : (m / 1000).toFixed(1)) + ' km' : Math.round(m) + ' m';
}
function _locFmtTime(ts) {
  return new Date(ts * 1000).toLocaleTimeString([], {hour: 'numeric', minute: '2-digit'});
}
// A stop that began yesterday (an overnight stay) read "12:10 PM–12:41 PM ·
// 24 h 31 min" on 2026-10-04: times alone cannot say which day. Any edge not
// on the day being shown carries its date.
function _locFmtSpan(start, end) {
  const day = d => new Date(d * 1000).toDateString();
  const shown = _locRange ? null : (_locDayStart ? _locDayStart.toDateString() : null);
  const edge = ts => (shown && day(ts) !== shown) || (!shown && day(start) !== day(end))
    ? new Date(ts * 1000).toLocaleDateString([], {month: 'short', day: 'numeric'}) + ', ' + _locFmtTime(ts)
    : _locFmtTime(ts);
  return edge(start) + '–' + edge(end);
}
async function _locLoad() {
  const list = document.getElementById('map-loc-list');
  const summary = document.getElementById('map-loc-summary');
  if (!list) return;
  const {from, to} = _locWindow();
  const ticket = ++_locLoading;
  if (summary) summary.textContent = 'Loading…';
  try {
    const r = await fetch(API + '/api/map/location/timeline?from=' + from + '&to=' + to);
    const d = await r.json().catch(() => ({}));
    if (ticket !== _locLoading) return;   // a newer day was asked for
    if (!r.ok || d.measured !== true) throw new Error(d.why_unmeasured || d.error || ('HTTP ' + r.status));
    _locSegments = Array.isArray(d.segments) ? d.segments : [];
    _locRender(d);
    _locDraw(true);
  } catch (e) {
    if (ticket !== _locLoading) return;
    _locSegments = [];
    if (summary) summary.textContent = 'Could not load location history: ' + (e.message || e);
    list.innerHTML = '';
    _locDraw(false);
  }
}
function _locRender(d) {
  const list = document.getElementById('map-loc-list');
  const summary = document.getElementById('map-loc-summary');
  const trips = _locSegments.filter(s => s.kind === 'trip');
  const dist = trips.reduce((a, s) => a + (s.distance_m || 0), 0);
  const moving = trips.reduce((a, s) => a + (s.duration_s || 0), 0);
  const gapSegs = _locSegments.filter(s => s.kind === 'gap');
  const gaps = gapSegs.length;
  // Unrecorded moves still covered ground: say how much, straight-line.
  const gapDist = gapSegs.reduce((a, s) => a + (s.distance_m || 0), 0);
  if (summary) summary.textContent = (d.n_considered || _locSegments.length)
    ? d.n_considered + ' points · ' + trips.length + ' trip' + (trips.length === 1 ? '' : 's') + ' · ' + (_locFmtDist(dist) || (_locMiles ? '0 mi' : '0 km')) + ' · ' + _locFmtDur(moving) + ' moving'
      + (gaps ? ' · ' + gaps + ' move' + (gaps === 1 ? '' : 's') + ' not recorded' + (gapDist ? ' (~' + _locFmtDist(gapDist) + ')' : '') : '')
    : 'No points recorded' + (_locRange ? ' in this range.' : ' this day.');
  if (!_locSegments.length) {
    list.innerHTML = '<div class="map-loc-empty">' + _locEmptyHint() + '</div>';
    return;
  }
  list.innerHTML = _locSegments.map((s, i) => {
    const m = _LOC_MODE[s.kind === 'stop' || s.kind === 'gap' ? s.kind : (s.mode || 'unknown')] || _LOC_MODE.unknown;
    const title = s.kind === 'stop' ? 'Stop' : m.label + (s.mode_confidence === 'inferred' ? ' (inferred)' : '');
    // A move with nothing to time it has an instant, not a duration: "0 min"
    // there was a claim the data could not make (owner, 2026-10-05).
    const untimed = s.kind === 'gap' && s.duration_known === false;
    const meta = (untimed ? 'around ' + _locFmtTime(s.start) + ' · time not recorded' : _locFmtSpan(s.start, s.end) + ' · ' + _locFmtDur(s.duration_s))
      + (s.kind === 'stop' && s.end_inferred ? ' · departure not reported' : '')
      + (s.kind === 'trip' && s.distance_m ? ' · ' + _locFmtDist(s.distance_m) : '')
      + (s.kind === 'gap' && s.timed_by === 'motion' && s.mode ? ' · ' + s.mode + ' (motion sensor)' : '')
      + (s.kind === 'gap' && s.distance_m ? ' · ~' + _locFmtDist(s.distance_m) + ' apart, phone sent no GPS' : '');
    return '<button type="button" class="map-loc-row" data-loc-i="' + i + '" onclick="_locFocus(' + i + ')">'
      + '<span class="map-loc-dot" style="background:' + m.color + '"></span>'
      + '<span class="map-loc-row-main"><span class="map-loc-row-title">' + m.icon + ' ' + esc(title) + '</span>'
      + '<span class="map-loc-row-meta">' + esc(meta) + '</span></span></button>';
  }).join('');
}
function _locDraw(fit) {
  // Never builds the map: _mapInit draws the history itself once the Map view
  // opens (Leaflet in a hidden container measures 0x0).
  if (typeof L === 'undefined' || !_map) return;
  if (_locLayer) { _map.removeLayer(_locLayer); _locLayer = null; }
  if (_mapTab !== 'history' || !_locSegments.length) return;
  _locLayer = L.featureGroup().addTo(_map);
  _locSegments.forEach((s, i) => {
    if (s.kind === 'trip' && Array.isArray(s.path) && s.path.length > 1) {
      const m = _LOC_MODE[s.mode] || _LOC_MODE.unknown;
      L.polyline(s.path, {color: m.color, weight: 5, opacity: 0.85}).on('click', () => _locFocus(i)).addTo(_locLayer);
    } else if (s.kind === 'gap' && Array.isArray(s.from) && Array.isArray(s.to)) {
      L.polyline([s.from, s.to], {color: _LOC_MODE.gap.color, weight: 3, opacity: 0.8, dashArray: '6 8'})
        .bindTooltip('Not recorded · ' + _locFmtTime(s.start) + '–' + _locFmtTime(s.end)).on('click', () => _locFocus(i)).addTo(_locLayer);
    } else if (s.kind === 'stop') {
      L.circleMarker([s.lat, s.lon], {radius: 7, color: _LOC_MODE.stop.color, fillOpacity: 0.7, weight: 2})
        .bindTooltip('Stop · ' + _locFmtTime(s.start) + '–' + _locFmtTime(s.end)).on('click', () => _locFocus(i)).addTo(_locLayer);
    }
  });
  const first = _locSegments[0], last = _locSegments[_locSegments.length - 1];
  const at = (s, end) => s.kind === 'stop' ? [s.lat, s.lon] : (end ? s.to : s.from);
  if (at(first, false)) L.circleMarker(at(first, false), {radius: 6, color: 'var(--on-solid)', fillColor: 'var(--green)', fillOpacity: 1, weight: 2}).bindTooltip('Start').addTo(_locLayer);
  if (at(last, true)) L.circleMarker(at(last, true), {radius: 6, color: 'var(--on-solid)', fillColor: 'var(--red)', fillOpacity: 1, weight: 2}).bindTooltip('End').addTo(_locLayer);
  if (fit) { try { _map.fitBounds(_locLayer.getBounds(), {padding: [24, 24], maxZoom: 16}); } catch (e) { console.warn('[map] day not framed', e); } }
}
function _locFocus(i) {
  const s = _locSegments[i];
  if (!s || !_map) return;
  document.querySelectorAll('.map-loc-row').forEach(r => r.classList.toggle('active', Number(r.dataset.locI) === i));
  if (_locHighlight) { _map.removeLayer(_locHighlight); _locHighlight = null; }
  if (s.kind === 'trip' && Array.isArray(s.bbox)) {
    _map.fitBounds([[s.bbox[0], s.bbox[1]], [s.bbox[2], s.bbox[3]]], {padding: [30, 30], maxZoom: 17});
    if (Array.isArray(s.path)) _locHighlight = L.polyline(s.path, {color: 'var(--on-solid)', weight: 9, opacity: 0.35}).addTo(_map);
  } else if (s.kind === 'gap' && Array.isArray(s.from) && Array.isArray(s.to)) {
    _map.fitBounds([s.from, s.to], {padding: [30, 30], maxZoom: 17});
  } else if (s.kind === 'stop') {
    _map.setView([s.lat, s.lon], Math.max(_map.getZoom(), 16));
  }
  // On a phone the sidebar covers the map: get out of the way so the focus is seen.
  if (window.innerWidth <= 600 && _mapSettings.sidebarOpen) {
    _mapSettings.sidebarOpen = false;
    _mapApplySidebarState();
    setTimeout(function() { if (_map) _map.invalidateSize(); }, 310);
  }
}
// OVERVIEW (owner, 2026-10-03, with a mockup: "make the amux map location tab
// contents look more like this heat map view"). Mode switches filter both the
// distance totals and a per-mode heatmap; a period control; Top Places are
// ~5 km areas the server names once and caches. Every figure is from the
// server's cleaned view and the panel says how many points it measured.
let _locPane = 'overview';
let _locHeatLayer = null;
let _locLegend = null;
let _locOverviewTicket = 0;
let _locLastStats = null, _locLastHeat = null;
let _locPlacesAll = false;
let _locNamesRetry = 0;
const _LOC_PERIODS = {'7d': [7, 'the last 7 days'], '1m': [30, 'the last month'], '3m': [91, 'the last 3 months'], '1y': [365, 'the last year'], 'all': [3650, 'any period']};
let _locPeriodKey = (() => { try { const p = localStorage.getItem('amux_loc_period'); return _LOC_PERIODS[p] ? p : 'all'; } catch (e) { return 'all'; } })();
const _locModesOff = new Set((() => { try { return JSON.parse(localStorage.getItem('amux_loc_modes_off') || '[]'); } catch (e) { return []; } })());
function _locPeriodWindow() {
  const to = Math.ceil(Date.now() / 1000);
  return {from: to - _LOC_PERIODS[_locPeriodKey][0] * 86400, to};
}
function _locShowOverview() {
  _locPane = 'overview';
  const ov = document.getElementById('map-loc-overview'), day = document.getElementById('map-loc-daypane');
  if (ov) ov.hidden = false;
  if (day) day.hidden = true;
  if (_map && _locLayer) { _map.removeLayer(_locLayer); _locLayer = null; }
  _locOverview();
}
function _locShowDay() {
  _locPane = 'day';
  const ov = document.getElementById('map-loc-overview'), day = document.getElementById('map-loc-daypane');
  if (ov) ov.hidden = true;
  if (day) day.hidden = false;
  _locHeatClear();
  if (!_locDayStart) _locSetDay(''); else _locLoad();
}
function _locSetPeriod(p) {
  if (!_LOC_PERIODS[p]) return;
  _locPeriodKey = p;
  _mapKeep('amux_loc_period', p);
  _locOverview();
}
function _locToggleMode(mode) {
  if (_locModesOff.has(mode)) _locModesOff.delete(mode); else _locModesOff.add(mode);
  _mapKeep('amux_loc_modes_off', [..._locModesOff]);
  _locRenderOverview();
  _locHeatDraw();
}
function _locAllPlaces() { _locPlacesAll = !_locPlacesAll; _locRenderPlaces(); }
async function _locOverview() {
  const ticket = ++_locOverviewTicket;
  for (const b of document.querySelectorAll('#map-loc-seg button')) {
    const on = b.dataset.p === _locPeriodKey;
    b.classList.toggle('active', on); b.setAttribute('aria-checked', on ? 'true' : 'false');
  }
  const meas = document.getElementById('map-loc-measured');
  if (meas) meas.textContent = 'Loading…';
  const {from, to} = _locPeriodWindow();
  const tz = -new Date().getTimezoneOffset();
  const days = _LOC_PERIODS[_locPeriodKey][0];
  const cell = days <= 7 ? 40 : days <= 31 ? 60 : days <= 92 ? 90 : 140;
  try {
    const [rs, rh] = await Promise.all([
      fetch(API + '/api/map/location/stats?from=' + from + '&to=' + to + '&bucket=' + (days > 92 ? 'month' : 'day') + '&tz_offset_min=' + tz),
      fetch(API + '/api/map/location/heatmap?from=' + from + '&to=' + to + '&cell_m=' + cell),
    ]);
    const st = await rs.json().catch(() => ({})), hm = await rh.json().catch(() => ({}));
    if (ticket !== _locOverviewTicket) return;
    if (!rs.ok || st.measured !== true) throw new Error(st.why_unmeasured || st.error || ('HTTP ' + rs.status));
    _locLastStats = st;
    _locLastHeat = rh.ok && hm.measured === true ? hm : null;
    _locRenderOverview();
    _locHeatDraw();
    // Area names are resolved in the background; ask again for the ones pending.
    const pending = (st.areas || []).slice(0, 10).some(a => a.name_status === 'pending');
    if (pending && _locNamesRetry < 4) { _locNamesRetry++; setTimeout(() => { if (ticket === _locOverviewTicket && _locPane === 'overview' && _mapTab === 'history') _locOverview(); }, 6000); }
    else if (!pending) _locNamesRetry = 0;
  } catch (e) {
    if (ticket !== _locOverviewTicket) return;
    if (meas) meas.textContent = 'Could not load: ' + (e.message || e);
  }
}
// Modes shown: drive, walk and bike always; running, train and stays only when
// this period has them.
function _locModesShown() {
  const st = _locLastStats || {}, hm = _locLastHeat || {};
  const present = new Set([...Object.keys(st.totals || {}), ...Object.keys(hm.points_by_mode || {})]);
  return ['driving', 'walking', 'cycling', 'running', 'train', 'still'].filter(m => ['driving', 'walking', 'cycling'].includes(m) || present.has(m));
}
// Rewrite only when the markup changes, so a periodic refresh does not replace
// a control under the reader's finger.
function _locSetHTML(el, html) {
  if (el && el.dataset.markup !== html) { el.innerHTML = html; el.dataset.markup = html; }
}
function _locRenderOverview() {
  const st = _locLastStats;
  if (!st) return;
  const modesEl = document.getElementById('map-loc-modes'), dist = document.getElementById('map-loc-dist');
  const shown = _locModesShown();
  // Compact chips, three to a row, so the period, distances and places stay on
  // the first phone screen (The owner asked for conservative real estate). Each chip
  // is a 44 px switch; off reads as a hollow, muted chip.
  _locSetHTML(modesEl, shown.map(k => {
    const m = _LOC_MODE[k], on = !_locModesOff.has(k);
    return '<button type="button" role="switch" class="map-loc-mode-chip' + (on ? ' on' : '') + '" style="--mc:' + m.color + '" aria-checked="' + on + '"'
      + ' aria-label="Show ' + esc(m.label) + '" data-mode="' + k + '" onclick="_locToggleMode(\'' + k + '\')">'
      + '<span class="map-loc-mode-ico" aria-hidden="true">' + m.icon + '</span><span class="map-loc-mode-label">' + esc(m.short) + '</span></button>';
  }).join(''));
  const label = _LOC_PERIODS[_locPeriodKey][1];
  if (dist) {
    if (!st.n_considered) {
      _locSetHTML(dist, '<div class="map-loc-empty">Nothing recorded in ' + esc(label) + '.</div>');
    } else {
      const totals = st.totals || {};
      const rows = shown.filter(k => k !== 'still' && !_locModesOff.has(k)).map(k => {
        const m = _LOC_MODE[k], t = totals[k];
        return '<div class="map-loc-dist-row"><span class="map-loc-dist-label"><span class="map-loc-dot" style="background:' + m.color + '"></span>' + esc(m.short) + '</span>'
          + '<span class="map-loc-dist-val">' + (t && t.distance_m ? esc(_locFmtDist(t.distance_m)) : '<span class="map-loc-none">none</span>') + '</span></div>';
      });
      _locSetHTML(dist, rows.join('') || '<div class="map-loc-empty">Every mode is switched off.</div>');
    }
  }
  _locRenderPlaces();
  const meas = document.getElementById('map-loc-measured');
  if (meas) {
    const hm = _locLastHeat;
    meas.textContent = st.n_considered
      ? 'Measured from ' + st.n_considered.toLocaleString() + ' points over ' + (st.days_with_data || 0) + ' day' + (st.days_with_data === 1 ? '' : 's')
        + (hm && hm.truncated ? ' · heatmap shows the busiest areas' : '')
      : 'No points in ' + label + '.';
  }
}
function _locRenderPlaces() {
  const box = document.getElementById('map-loc-places'), more = document.getElementById('map-loc-allplaces');
  const st = _locLastStats;
  if (!box || !st) return;
  const areas = st.areas || [];
  if (!areas.length) {
    _locSetHTML(box, '<div class="map-loc-empty">' + (st.n_considered ? 'No stops long enough to count as a visit yet.' : 'No places in ' + esc(_LOC_PERIODS[_locPeriodKey][1]) + '.') + '</div>');
    if (more) more.hidden = true;
    return;
  }
  const list = _locPlacesAll ? areas : areas.slice(0, 5);
  _locSetHTML(box, '<div class="map-loc-card">' + list.map(a => {
    const name = a.name || (a.name_status === 'pending' ? 'Naming this area…' : a.lat.toFixed(3) + ', ' + a.lon.toFixed(3));
    return '<button type="button" class="map-loc-place" onclick="_locGoPlace(' + a.lat + ',' + a.lon + ')">'
      + '<span class="map-loc-pin" aria-hidden="true"><svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor"><path d="M12 2a7 7 0 0 0-7 7c0 5.2 7 13 7 13s7-7.8 7-13a7 7 0 0 0-7-7zm0 9.5A2.5 2.5 0 1 1 12 6.5a2.5 2.5 0 0 1 0 5z"/></svg></span>'
      + '<span class="map-loc-place-main"><span class="map-loc-place-name">' + esc(name) + '</span>'
      + '<span class="map-loc-place-meta">' + a.visits.toLocaleString() + ' visit' + (a.visits === 1 ? '' : 's') + '</span></span></button>';
  }).join('') + '</div>');
  if (more) {
    more.hidden = areas.length <= 5;
    more.firstChild.textContent = _locPlacesAll ? 'Fewer places ' : 'All Places (' + areas.length + ') ';
  }
}
function _locGoPlace(lat, lon) {
  if (!_map) return;
  _map.setView([lat, lon], Math.max(_map.getZoom(), 13));
  if (window.innerWidth <= 600 && _mapSettings.sidebarOpen) {
    _mapSettings.sidebarOpen = false;
    _mapApplySidebarState();
    setTimeout(function() { if (_map) _map.invalidateSize(); }, 310);
  }
}
function _locHeatClear() {
  if (_map && _locHeatLayer) _map.removeLayer(_locHeatLayer);
  if (_map && _locLegend) _map.removeControl(_locLegend);
  _locHeatLayer = null; _locLegend = null;
}
// One canvas dot per cell, coloured by mode; brighter and bigger where there
// was more activity. The legend lists only the modes switched on.
function _locHeatDraw() {
  _locHeatClear();
  if (typeof L === 'undefined' || !_map || _locPane !== 'overview' || _mapTab !== 'history') return;
  const d = _locLastHeat;
  const cells = (d && Array.isArray(d.cells) ? d.cells : []).filter(c => !_locModesOff.has(c[3] || 'still'));
  const max = {};
  for (const c of cells) { const m = c[3] || 'still'; max[m] = Math.max(max[m] || 1, c[2]); }
  const renderer = L.canvas({padding: 0.5});
  _locHeatLayer = L.featureGroup();
  // Stays first so travel draws on top.
  cells.sort((a, b) => (a[3] === 'still' ? -1 : 0) - (b[3] === 'still' ? -1 : 0) || a[2] - b[2]);
  for (const [lat, lon, n, mode] of cells) {
    const m = mode || 'still', k = Math.log(1 + n) / Math.log(1 + max[m]);
    L.circleMarker([lat, lon], {renderer, radius: 3 + 5 * k, stroke: false, fillColor: (_LOC_MODE[m] || _LOC_MODE.unknown).color,
      fillOpacity: 0.18 + 0.62 * k, interactive: false}).addTo(_locHeatLayer);
  }
  _locHeatLayer.addTo(_map);
  const modes = [...new Set(cells.map(c => c[3] || 'still'))];
  const order = ['driving', 'walking', 'cycling', 'running', 'still'];
  modes.sort((a, b) => order.indexOf(a) - order.indexOf(b));
  if (!modes.length) return;
  _locLegend = L.control({position: 'bottomleft'});
  _locLegend.onAdd = () => {
    const el = L.DomUtil.create('div', 'map-loc-legend');
    el.id = 'map-loc-legend';
    el.innerHTML = '<div class="map-loc-legend-ends"><span>Less activity</span><span>More activity</span></div>'
      + modes.map(m => { const c = (_LOC_MODE[m] || _LOC_MODE.unknown).color;
        return '<div class="map-loc-legend-row" title="' + esc((_LOC_MODE[m] || _LOC_MODE.unknown).label) + '"><span class="map-loc-dot" style="background:' + c + '"></span>'
          + '<span class="map-loc-legend-bar" style="background:linear-gradient(to right,' + c + '22,' + c + ')"></span></div>'; }).join('');
    return el;
  };
  _locLegend.addTo(_map);
}
// Through fetch, not a plain link: fetch carries the owner bearer the
// dashboard's auth wrapper adds, which a link navigation would not.
async function _locExport(format) {
  const {from, to} = _locWindow();
  showToast('Exporting raw points as ' + format.toUpperCase());
  try {
    const r = await fetch(API + '/api/map/location/export?from=' + from + '&to=' + to + '&format=' + encodeURIComponent(format));
    if (!r.ok) throw new Error('HTTP ' + r.status);
    const blob = await r.blob();
    const m = /filename="([^"]+)"/.exec(r.headers.get('content-disposition') || '');
    const rows = r.headers.get('x-amux-rows');
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url; a.download = m ? m[1] : 'amux-location.' + format;
    document.body.appendChild(a); a.click(); a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 10000);
    showToast('Exported ' + (rows || '0') + ' raw point' + (rows === '1' ? '' : 's') + (r.headers.get('x-amux-truncated') === '1' ? ' (truncated)' : ''));
  } catch (e) {
    showToast('Export failed: ' + (e.message || e));
  }
}
// Native bridge (iPhone app only). The app answers by calling
// window.__amuxNativeLocation(status) with {enabled, authorization, motion,
// precise, pending, mode, delivered, stored, motion_pending, last_upload, last_error}.
// Say what is actually missing. Inside an amux app build from before location
// history there is no bridge at all, so "turn it on in Settings" points at a
// switch that does not exist (owner, 2026-10-03, on build 6261).
function _locEmptyHint() {
  const inApp = /AmuxApp/.test(navigator.userAgent || '');
  if (_locNativeAvailable()) return 'Nothing recorded here yet. Open <b>Settings</b> below and tap <b>Turn on</b> under <b>This iPhone</b>, then allow location <b>Always</b> and Motion.';
  if (inApp) return 'This version of the amux app cannot record location history. Update it in <b>TestFlight</b> (1.1.4 or later), reopen it, then turn it on under <b>Settings</b> below.';
  return 'Nothing recorded here yet. Location history comes from the amux iPhone app: open Map &gt; Location history in the app and tap <b>Turn on</b>, then allow location <b>Always</b> and Motion.';
}
function _locNativeAvailable() {
  return !!(window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.amuxLocation);
}
function _locNative(op) {
  if (!_locNativeAvailable()) return;
  try { window.webkit.messageHandlers.amuxLocation.postMessage({op}); } catch (e) { console.warn('[map] the app did not take', op, e); }
}
let _locNativeLast = null;
window.__amuxNativeLocation = function(st) {
  if (st) _locNativeLast = st;
  const sum = document.getElementById('map-loc-settings-sum');
  if (sum && st) sum.textContent = '· This iPhone: recording ' + (st.enabled ? 'on' : 'off')
    + ((st.pending || 0) > 0 ? ' · ' + st.pending + ' waiting' : '');
  const box = document.getElementById('map-loc-native');
  if (!box || !st) return;
  box.hidden = false;
  const auth = {always: 'Always', whenInUse: 'While using the app only', denied: 'Denied in iOS Settings', restricted: 'Restricted', notDetermined: 'Not asked yet'}[st.authorization] || st.authorization || 'unknown';
  const last = st.last_upload ? new Date(st.last_upload * 1000).toLocaleString([], {hour: 'numeric', minute: '2-digit', month: 'short', day: 'numeric'}) : 'never';
  box.innerHTML = '<div class="map-loc-native-row"><b>This iPhone</b>'
    + '<button type="button" class="btn ' + (st.enabled ? '' : 'primary') + '" onclick="_locNative(\'' + (st.enabled ? 'disable' : 'enable') + '\')">'
    + (st.enabled ? 'Turn off' : 'Turn on') + '</button></div>'
    + '<div class="map-loc-native-meta">Recording: ' + (st.enabled ? 'on' : 'off') + ' · Location: ' + esc(auth)
    + (st.precise === false ? ' (approximate: turn on Precise Location)' : '')
    + ' · Motion: ' + esc(st.motion || 'unknown')
    + '<br>Fixes delivered / stored: ' + (st.delivered || 0) + ' / ' + (st.stored || 0)
    + ((st.delivered || 0) !== (st.stored || 0) ? ' <b>(' + ((st.delivered || 0) - (st.stored || 0)) + ' not stored)</b>' : '')
    + '<br>Waiting to upload: ' + (st.pending || 0) + ' · Last upload: ' + esc(last)
    + (st.last_error ? '<br>Last error: ' + esc(st.last_error) : '') + '</div>'
    + '<div class="map-loc-views" role="group" aria-label="Recording detail">'
    + '<button type="button" class="btn map-loc-view' + (st.mode !== 'saver' ? ' active' : '') + '" aria-pressed="' + (st.mode !== 'saver') + '" onclick="_locNative(\'full\')">Full detail</button>'
    + '<button type="button" class="btn map-loc-view' + (st.mode === 'saver' ? ' active' : '') + '" aria-pressed="' + (st.mode === 'saver') + '" onclick="_locNative(\'saver\')">Battery saver</button></div>'
    + '<div class="map-loc-native-meta">' + (st.mode === 'saver'
      ? 'Battery saver: only significant moves and stops, about 1 to 2% a day.'
      : 'Full detail: every fix, about one a second while moving (an estimate of 5 to 10% battery per hour moving).') + '</div>'
    + (st.enabled && (st.pending || 0) > 0 ? '<button type="button" class="btn" onclick="_locNative(\'upload\')">Upload now</button>' : '');
};

// ── The surface: one search box, one panel, one map ──────────────────────────
// The model is Google Maps', studied 2026-12-26 (docs/design/maps.md): one box
// that finds anything; one panel that shows one thing at a time (what you
// saved, results, a place, directions); the map beside it; map controls on the
// map. On a phone the panel is a sheet with three heights.
Object.assign(_LUCIDE, {
  bookmark: '<path d="m19 21-7-4-7 4V5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v16z"/>',
  minus: '<path d="M5 12h14"/>',
  'share-2': '<circle cx="18" cy="5" r="3"/><circle cx="6" cy="12" r="3"/><circle cx="18" cy="19" r="3"/><path d="m8.59 13.51 6.83 3.98"/><path d="m15.41 6.51-6.82 3.98"/>',
  'locate-fixed': '<path d="M2 12h3"/><path d="M19 12h3"/><path d="M12 2v3"/><path d="M12 19v3"/><circle cx="12" cy="12" r="7"/><circle cx="12" cy="12" r="3"/>',
  coffee: '<path d="M10 2v2"/><path d="M14 2v2"/><path d="M16 8a1 1 0 0 1 1 1v8a4 4 0 0 1-4 4H7a4 4 0 0 1-4-4V9a1 1 0 0 1 1-1h14a4 4 0 1 1 0 8h-1"/><path d="M6 2v2"/>',
  wine: '<path d="M8 22h8"/><path d="M7 10h10"/><path d="M12 15v7"/><path d="M12 15a5 5 0 0 0 5-5c0-2-.5-4-2-8H9c-1.5 4-2 6-2 8a5 5 0 0 0 5 5Z"/>',
  'shopping-cart': '<circle cx="8" cy="21" r="1"/><circle cx="19" cy="21" r="1"/><path d="M2.05 2.05h2l2.66 12.42a2 2 0 0 0 2 1.58h9.78a2 2 0 0 0 1.95-1.57l1.65-7.43H5.12"/>',
  ruler: '<path d="M21.3 15.3a2.4 2.4 0 0 1 0 3.4l-2.6 2.6a2.4 2.4 0 0 1-3.4 0L2.7 8.7a2.41 2.41 0 0 1 0-3.4l2.6-2.6a2.41 2.41 0 0 1 3.4 0Z"/><path d="m14.5 12.5 2-2"/><path d="m11.5 9.5 2-2"/><path d="m8.5 6.5 2-2"/><path d="m17.5 15.5 2-2"/>',
});

// What the panel shows. home: saved places or location history. results: a
// place search. place: one place, saved or not. dir: directions.
let _mapPanel = { kind: 'home' };
let _mapQuery = '';                 // the box as typed (_mapSearchQ is the filter)
let _mapOmniFocus = false;
let _mapNear = null;                // {name, lat, lng}: "Nearby" searches around this
let _mapFound = null;               // the last search: {q, items, near, error, loading}
const _mapSeen = new Map();         // key -> place shown this session, so Back and rows need no new request
let _mapFindGen = 0;
let _mapAuto = { q: '', items: null, timer: null };   // places offered when nothing saved matches
let _mapFoundLayer = null, _mapPlaceMarker = null, _mapDirLayer = null, _mapMeasureLayer = null;
let _mapMeasurePts = null;          // [[lat,lng]] while measuring
let _mapMoved = false;              // moved by hand since the last search
let _mapSnap = 'peek';              // phone sheet: peek | half | full
const _MAP_CATS = [['Restaurants', 'utensils'], ['Coffee', 'coffee'], ['Bars', 'wine'], ['Groceries', 'shopping-cart'], ['Hotels', 'hotel'],
  ['Things to do', 'landmark'], ['Parks', 'trees'], ['Shopping', 'shopping-bag'], ['Transit stations', 'train-front']];

const _mapPhone = () => window.innerWidth <= 600;
const _mapEl = id => document.getElementById(id);

function _mapMount() {
  const view = _mapEl('map-view');
  if (!view || _mapEl('map-container')) return;
  view.innerHTML = _MAP_HTML;
  const modals = document.createElement('div');
  modals.innerHTML = _MAP_MODALS;
  while (modals.firstElementChild) document.body.appendChild(modals.firstElementChild);   // Back closes a dialog on <body>
  const cats = _MAP_CATS.map(([label, icon]) => '<button type="button" class="map-chip" data-map="cat" data-arg="' + label + '">' + _icon(icon) + ' ' + label + '</button>').join('');
  view.querySelectorAll('.map-cats').forEach(el => { el.innerHTML = cats; });
  _mapEl('map-layers-bases').innerHTML = Object.keys(_MAP_BASES).map(k =>
    '<button type="button" role="radio" class="map-layer" data-map="base" data-arg="' + k + '" aria-checked="false">' + _MAP_BASES[k].label + '</button>').join('');
  view.addEventListener('click', _mapAct);
  const box = _mapEl('map-search');
  box.addEventListener('focus', () => { _mapOmniFocus = true; if (_mapPhone()) { if (_mapPanel.kind === 'home') _mapSetSnap('full'); } else if (!_mapSettings.sidebarOpen) _mapOpenPanel(); _mapRenderSuggest(); });
  // The blur of a tap on a suggestion comes before its click: keep the row until then.
  box.addEventListener('blur', () => setTimeout(() => { _mapOmniFocus = document.activeElement === box; _mapRenderSuggest(); }, 200));
  _mapSheetDrag(_mapEl('map-grab'));
  _mapPanesSync();
}

// A menu opened from the keyboard has no pointer to open at.
function _mapMenuAt(e) {
  if (e.clientX || e.clientY) return e;
  const r = e.target.getBoundingClientRect();
  return { clientX: r.left, clientY: r.bottom, target: e.target, preventDefault() {}, stopPropagation() { e.stopPropagation(); } };
}

// Everything the panel's buttons do, by data-map.
function _mapAct(e) {
  const b = e.target.closest('[data-map]');
  if (!b || b.disabled) return;
  const arg = b.dataset.arg || '';
  const act = {
    cat: () => _mapFind(arg), find: () => _mapFind(arg || _mapQuery), again: () => _mapFind(_mapFound ? _mapFound.q : _mapQuery, { here: true }),
    place: () => _mapOpenPlace(_mapSeen.get(arg)), pin: () => _mapOpenPin(arg), save: () => _mapSaveMenu(e, _mapSeen.get(arg)),
    filter: () => _mapFoundFilter(arg), base: () => _mapSetBase(arg), layers: () => _mapLayersToggle(),
    clear: () => _mapClear(), dir: () => _mapDirections(null, _mapPanel.place || null), me: () => _mapLocateMe(),
    zoomin: () => _map && _map.zoomIn(), zoomout: () => _map && _map.zoomOut(),
    directions: () => _mapDirections(null, _mapPanel.place), nearby: () => _mapNearby(_mapPanel.place), share: () => _mapSharePlace(_mapPanel.place),
    edit: () => _mapOpenPinModal(_mapPanel.place.pinId),
    status: () => { const p = _mapPinOf(_mapPanel.place); if (p) _mapPatchPin(p.id, { status: p.status === arg ? '' : arg }); },
    stars: () => { const p = _mapPinOf(_mapPanel.place); if (p) _mapPatchPin(p.id, { myRating: p.myRating === +arg ? null : +arg }); },
    copy: () => _copyTextWithToast(arg, 'Copied'),
    mode: () => _mapDirSet({ mode: arg }), swap: () => _mapDirSwap(), route: () => _mapDirPick(+arg), 'dir-pick': () => _mapDirChoose(arg),
    step: () => { const p = arg.split(',').map(Number); _mapGo(p[0], p[1], 17); },
  }[b.dataset.map];
  if (act) act();
}

// ── Panel ────────────────────────────────────────────────────────────────────
function _mapShow(panel) {
  _mapPanel = panel;
  _mapPanesSync();
  _mapRenderSuggest();
  if (panel.kind !== 'dir' && _mapDirLayer) { _mapDirLayer.remove(); _mapDirLayer = null; }
  if (panel.kind !== 'place' && _mapPlaceMarker) { _mapPlaceMarker.remove(); _mapPlaceMarker = null; }
  if ((panel.kind === 'home' || panel.kind === 'dir') && _mapFoundLayer) { _mapFoundLayer.remove(); _mapFoundLayer = null; }
  if (panel.kind !== 'home' && !_mapSettings.sidebarOpen) _mapOpenPanel();
  if (_mapPhone() && panel.kind !== 'home') _mapSetSnap('half');
  _mapAreaBtn();
  if (typeof _navSoon === 'function') _navSoon();
}

function _mapPanesSync() {
  const k = _mapPanel.kind, home = k === 'home';
  const show = { 'map-tabs': home, 'map-pins-pane': home && _mapTab === 'pins', 'map-history-pane': home && _mapTab === 'history',
    'map-results-pane': k === 'results', 'map-place-pane': k === 'place', 'map-dir-pane': k === 'dir' };
  for (const id in show) { const el = _mapEl(id); if (el) el.hidden = !show[id]; }
  for (const t of ['pins', 'history']) {
    const b = _mapEl('map-tab-' + t);
    if (b) { b.classList.toggle('active', _mapTab === t); b.setAttribute('aria-selected', _mapTab === t ? 'true' : 'false'); }
  }
  const box = _mapEl('map-search');
  if (box && document.activeElement !== box) {
    box.value = k === 'place' ? _mapPanel.place.name : k === 'results' ? _mapFound.q : k === 'dir' ? '' : _mapQuery;
    box.placeholder = _mapNear ? 'Search near ' + _mapNear.name : 'Search saved places and the map';
  }
  const x = _mapEl('map-search-clear');
  if (x) x.hidden = home && !_mapQuery && !_mapNear;
}

// The box's ×: whatever the panel shows closes, and so does the search.
function _mapClear() {
  const box = _mapEl('map-search');
  _mapQuery = ''; _mapSearchQ = ''; _mapNear = null; _mapFound = null;
  if (box) { box.blur(); box.value = ''; }
  _mapShow({ kind: 'home' });
  if (_mapPhone()) _mapSetSnap('peek');
  _mapRerender();
}

// Typing filters what you saved, at once and for free. A place search costs a
// request, so it runs when asked: Enter, its row, a category; or by itself
// after a pause when nothing saved matches.
function _mapSearch(q) {
  _mapQuery = q; _mapSearchQ = q.trim().toLowerCase();
  if (_mapPanel.kind !== 'home') _mapShow({ kind: 'home' });
  if (_mapTab !== 'pins') _mapSidebarTab('pins');
  _mapPanesSync();
  _mapRenderPins(); _mapRenderMarkers();
}

function _mapSearchKey(e) {
  if (e.key === 'Enter') { e.preventDefault(); if (e.target.value.trim()) { e.target.blur(); _mapFind(e.target.value.trim()); } }
  else if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); _mapClear(); }
}

function _mapRecents() { const r = _mapKept('amux_map_recent'); return Array.isArray(r) ? r : []; }

function _mapRenderSuggest() {
  const el = _mapEl('map-suggest');
  if (!el) return;
  // Only the list has suggestions. Leaving it drops the pending lookup, or Enter
  // would be followed by a second paid search for the same words.
  const q = _mapQuery.trim(), home = _mapPanel.kind === 'home';
  clearTimeout(_mapAuto.timer);
  let html = '';
  if (q && home) {
    html = '<button type="button" class="map-row map-row-find" data-map="find">' + _icon('search') + '<span class="map-row-main">Search the map for <b>' + escHtml(q) + '</b></span></button>';
    if (q.length >= 3 && !_mapVisiblePins().length) {
      if (_mapAuto.q === q && _mapAuto.items) html += _mapAuto.items.map(_mapPlaceRow).join('') + _mapAttribution(_mapAuto.items);
      else _mapAuto.timer = setTimeout(async () => {
        const items = await _mapFetchPlaces(q, { limit: 5 }).catch(() => null);
        if (!items || _mapQuery.trim() !== q || _mapPanel.kind !== 'home') return;
        _mapAuto = { q, items, timer: null };
        _mapRenderSuggest();
      }, 700);
    }
  } else if (home && _mapOmniFocus) {
    html = _mapRecents().map(r => '<button type="button" class="map-row" data-map="find" data-arg="' + escHtml(r) + '">' + _icon('clock') + '<span class="map-row-main">' + escHtml(r) + '</span></button>').join('');
  }
  if (el.innerHTML !== html) el.innerHTML = html;
  el.hidden = !html;
}

// ── Places ───────────────────────────────────────────────────────────────────
// One shape for a place, from a search result or a pin.
function _mapPlaceKey(p) { return p.pinId ? 'pin:' + p.pinId : p.placeId || [p.lat.toFixed(5), p.lng.toFixed(5), p.name].join(','); }
function _mapRemember(p) { _mapSeen.set(_mapPlaceKey(p), p); return p; }

function _mapPlaceOfResult(r) {
  return _mapRemember({ name: r.name || String(r.display_name || '').split(',')[0], lat: parseFloat(r.lat), lng: parseFloat(r.lon), address: r.display_name || '',
    placeId: r.place_id || '', source: r.source, type: r.type_label || String(r.type || '').replace(/_/g, ' '), rating: r.rating, ratingCount: r.rating_count,
    price: r.price_level, openNow: r.open_now, hours: r.hours, phone: r.phone, website: r.website, mapsUri: r.maps_uri, photoName: r.photo_name, businessStatus: r.business_status });
}

function _mapPlaceOfPin(pin) {
  const g = pin.place || {};
  return _mapRemember({ pinId: pin.id, name: pin.name || 'Unnamed', lat: +pin.lat, lng: +pin.lng, address: g.address || '', placeId: pin.placeId || '',
    source: g.id ? 'google' : '', type: g.type || '', rating: g.rating || pin.rating, ratingCount: g.ratingCount || pin.ratingCount, price: pin.priceLevel,
    hours: g.hours, phone: g.phone, website: g.website, mapsUri: g.mapsUri, photoName: pin.photoName, thumbnail: pin.thumbnail, businessStatus: g.businessStatus, checked: g.refreshedAt });
}

function _mapPinOf(p) {
  if (!p) return null;
  if (p.pinId) return _mapPins.find(x => x.id === p.pinId) || null;
  return (p.placeId && _mapPins.find(x => x.placeId === p.placeId))
    || _mapPins.find(x => (x.name || '').toLowerCase() === p.name.toLowerCase() && _mapDist(x.lat, x.lng, p.lat, p.lng) < 40) || null;
}

async function _mapFetchPlaces(q, opts) {
  const o = opts || {}, near = o.near, u = new URLSearchParams({ q, limit: o.limit || 20 });
  if (near) { u.set('lat', near.lat); u.set('lon', near.lng); u.set('radius', 1500); }
  else if (_map) {
    const c = _map.getCenter(), b = _map.getBounds();
    u.set('lat', c.lat); u.set('lon', c.lng); u.set('radius', Math.round(_mapDist(c.lat, c.lng, b.getNorth(), b.getEast())));
  }
  const r = await fetch(API + '/api/map/search?' + u);
  const d = await r.json().catch(() => null);
  if (!r.ok || !Array.isArray(d)) throw new Error((d && d.error) || 'Place search did not answer');
  return d.map(_mapPlaceOfResult).filter(p => isFinite(p.lat) && isFinite(p.lng));
}

async function _mapFind(q, opts) {
  q = String(q || '').trim();
  if (!q) return;
  const near = opts && opts.here ? null : _mapNear, gen = ++_mapFindGen;
  _mapFound = { q, near, items: [], filter: new Set(), loading: true };
  _mapQuery = q;
  _mapKeep('amux_map_recent', [q].concat(_mapRecents().filter(x => x.toLowerCase() !== q.toLowerCase())).slice(0, 6));
  _mapShow({ kind: 'results' });
  _mapRenderFound();
  let items = [], error = '';
  try { items = await _mapFetchPlaces(q, { near }); } catch (e) { error = e.message || String(e); }
  if (gen !== _mapFindGen || !_mapFound) return;
  Object.assign(_mapFound, { items, error, loading: false });
  _mapMoved = false;
  if (_mapPanel.kind !== 'results') return;
  _mapRenderFound(); _mapDrawFound();
  // "Search this area" keeps the view it asked about. Otherwise show the results.
  if (items.length && !(opts && opts.here)) _mapFit(items.map(p => [p.lat, p.lng]), 16);
  if (items.length === 1) _mapOpenPlace(items[0]);
}

const _MAP_FILTERS = { open: ['Open now', p => p.openNow === true], top: ['4.5 and up', p => p.rating >= 4.5],
  cheap: ['$ to $$', p => p.price != null && p.price <= 2], unsaved: ['Not saved', p => !_mapPinOf(p)] };
function _mapFoundFilter(k) { const f = _mapFound.filter; if (f.has(k)) f.delete(k); else f.add(k); _mapRenderFound(); _mapDrawFound(); }
function _mapFoundShown() { return _mapFound.items.filter(p => Array.from(_mapFound.filter).every(k => _MAP_FILTERS[k][1](p))); }

function _mapAttribution(items) {
  const s = items.length ? items[0].source : '';
  return s ? '<div class="map-attrib">' + (s === 'google' ? 'Places from Google' : 'Places from OpenStreetMap contributors') + '</div>' : '';
}

function _mapRenderFound() {
  const el = _mapEl('map-results-pane'), f = _mapFound;
  if (!el || !f) return;
  const shown = _mapFoundShown();
  // A filter that could match nothing here is not offered.
  const chips = Object.keys(_MAP_FILTERS).filter(k => f.filter.has(k) || f.items.some(_MAP_FILTERS[k][1])).map(k =>
    '<button type="button" class="map-chip" data-map="filter" data-arg="' + k + '" aria-pressed="' + f.filter.has(k) + '">' + _MAP_FILTERS[k][0] + '</button>').join('');
  el.innerHTML = '<div class="map-pane-hdr"><h3>' + escHtml(f.q) + '</h3><span class="map-dim">' + (f.loading ? 'Searching' : f.error ? '' : shown.length + (shown.length === 1 ? ' place' : ' places')) + (f.near ? ' near ' + escHtml(f.near.name) : '') + '</span></div>' +
    (chips && !f.loading ? '<div class="map-chips">' + chips + '</div>' : '') +
    '<div class="map-scroll">' + (f.error ? '<div class="map-empty">' + escHtml(f.error) + '.<br><button type="button" class="btn" data-map="again">Try again</button></div>'
      : f.loading ? '<div class="map-empty">Searching the map</div>'
      : shown.length ? shown.map(_mapPlaceRow).join('') + _mapAttribution(shown)
      : '<div class="map-empty">Nothing found. Move the map or try other words.</div>') + '</div>';
}

function _mapPlaceRow(p) {
  const key = escHtml(_mapPlaceKey(p)), pin = _mapPinOf(p);
  return '<div class="map-row map-row-place"><button type="button" class="map-row-open" data-map="place" data-arg="' + key + '">' +
    '<span class="map-row-ico">' + _icon(_mapTypeIcon(p.type)) + '</span><span class="map-row-main"><span class="map-row-name">' + escHtml(p.name) + '</span>' +
    _mapPlaceLine(p) + (p.address ? '<span class="map-dim map-row-addr">' + escHtml(p.address) + '</span>' : '') + _mapOpenHtml(p) + '</span></button>' +
    '<button type="button" class="map-ico-btn" data-map="save" data-arg="' + key + '" aria-pressed="' + !!pin + '" title="' + (pin ? 'Saved' : 'Save') + '" aria-label="' + (pin ? 'Saved: ' : 'Save ') + escHtml(p.name) + '">' + _icon('bookmark', pin ? 'ic-fill' : '') + '</button></div>';
}

function _mapTypeIcon(type) {
  const t = String(type || '').toLowerCase();
  const hit = [[/coffee|cafe|tea /, 'coffee'], [/\bbar\b|pub|wine|brew|club/, 'wine'], [/restaurant|food|bakery|pizza|deli|takeaway|diner/, 'utensils'], [/hotel|lodging|hostel|motel/, 'hotel'],
    [/park|garden|natural|beach/, 'trees'], [/grocer|supermarket/, 'shopping-cart'], [/store|shop|mall|market/, 'shopping-bag'], [/station|transit|subway|stop/, 'train-front'],
    [/museum|gallery|attraction|landmark|theat|librar|church/, 'landmark'], [/route|road|street|residential/, 'route']].find(x => x[0].test(t));
  return hit ? hit[1] : 'map-pin';
}

function _mapPlaceLine(p) {
  const bits = [];
  if (p.rating) bits.push('<span class="map-g-rating">' + Number(p.rating).toFixed(1) + ' ' + _icon('star', 'ic-fill') + '</span>' + (p.ratingCount ? ' <span class="map-dim">(' + Number(p.ratingCount).toLocaleString() + ')</span>' : ''));
  if (typeof p.price === 'number') bits.push(p.price ? '$'.repeat(p.price) : 'Free');
  if (p.type) bits.push(escHtml(p.type.charAt(0).toUpperCase() + p.type.slice(1)));
  return bits.length ? '<span class="map-row-line">' + bits.join(' · ') + '</span>' : '';
}

// ── Opening hours ────────────────────────────────────────────────────────────
// Google's weekday lines ("Monday: 9:00 AM – 5:00 PM, 6 – 10 PM") read against
// the clock here. A place in another time zone gets its hours, never a claim
// that it is open now.
const _MAP_DAYS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
function _mapHoursOf(hours, day) {
  const l = (hours || []).find(h => String(h).startsWith(_MAP_DAYS[day] + ':'));
  return l ? String(l).slice(_MAP_DAYS[day].length + 1).replace(/[\u202f\u2009\u00a0]/g, ' ').trim() : '';
}
function _mapRanges(text) {
  if (!text || /^closed$/i.test(text)) return [];
  if (/24 hours/i.test(text)) return [[0, 1440]];
  return text.split(',').map(part => {
    const ends = part.split(/[–—-]/).map(s => /(\d+)(?::(\d+))?\s*([ap]m)?/i.exec(s));
    if (ends.length !== 2 || !ends[0] || !ends[1] || !ends[1][3]) return null;
    const min = (m, half) => (+m[1] % 12) * 60 + +(m[2] || 0) + (/p/i.test(half) ? 720 : 0);
    const a = min(ends[0], ends[0][3] || ends[1][3]); let b = min(ends[1], ends[1][3]);
    if (b <= a) b += 1440;   // past midnight
    return [a, b];
  }).filter(Boolean);
}
function _mapClock(m) { m = ((m % 1440) + 1440) % 1440; const h = Math.floor(m / 60); return (h % 12 || 12) + (m % 60 ? ':' + String(m % 60).padStart(2, '0') : '') + (h < 12 ? ' AM' : ' PM'); }
function _mapOpenState(p, now) {
  now = now || new Date();
  if (p.businessStatus === 'CLOSED_PERMANENTLY') return { open: false, text: 'Permanently closed' };
  if (p.businessStatus === 'CLOSED_TEMPORARILY') return { open: false, text: 'Temporarily closed' };
  const here = Math.abs(p.lng / 15 + now.getTimezoneOffset() / 60) <= 2.5;
  if (!p.hours || !p.hours.length || !here) return typeof p.openNow === 'boolean' ? { open: p.openNow, text: p.openNow ? 'Open' : 'Closed' } : null;
  const day = now.getDay(), t = now.getHours() * 60 + now.getMinutes();
  const today = _mapRanges(_mapHoursOf(p.hours, day)), late = _mapRanges(_mapHoursOf(p.hours, (day + 6) % 7)).map(r => [r[0] - 1440, r[1] - 1440]);
  const on = late.concat(today).find(r => t >= r[0] && t < r[1]);
  // Google knows about holidays and the weekly lines do not: its answer wins.
  if (typeof p.openNow === 'boolean' && p.openNow !== !!on) return { open: p.openNow, text: p.openNow ? 'Open' : 'Closed' };
  if (on) return { open: true, text: 'Open', more: on[1] - on[0] >= 1440 ? '24 hours' : 'Closes ' + _mapClock(on[1]) };
  const next = today.find(r => r[0] > t);
  if (next) return { open: false, text: 'Closed', more: 'Opens ' + _mapClock(next[0]) };
  for (let i = 1; i < 8; i++) {
    const r = _mapRanges(_mapHoursOf(p.hours, (day + i) % 7))[0];
    if (r) return { open: false, text: 'Closed', more: 'Opens ' + _mapClock(r[0]) + (i === 1 ? ' tomorrow' : ' ' + _MAP_DAYS[(day + i) % 7]) };
  }
  return { open: false, text: 'Closed' };
}
function _mapOpenHtml(p) {
  const s = _mapOpenState(p);
  return s ? '<span class="map-row-line"><span class="map-open-' + (s.open ? 'yes' : 'no') + '">' + s.text + '</span>' + (s.more ? ' · ' + s.more : '') + '</span>' : '';
}

// ── Place page ───────────────────────────────────────────────────────────────
function _mapOpenPin(id) {
  const pin = _mapPins.find(p => p.id === id);
  if (pin) _mapOpenPlace(_mapPlaceOfPin(pin));
}

function _mapOpenPlace(p, opts) {
  if (!p) return;
  const pin = _mapPinOf(p);
  if (pin && !p.pinId) p = Object.assign({}, _mapPlaceOfPin(pin), Object.fromEntries(Object.entries(p).filter(([, v]) => v != null && v !== '')), { pinId: pin.id, name: pin.name || p.name });
  _mapShow({ kind: 'place', place: p });
  _mapRenderPlace();
  _mapMarkPlace();
  if (!(opts && opts.stay)) _mapGo(p.lat, p.lng, 16);
  document.querySelectorAll('.map-pin-item').forEach(el => el.classList.toggle('active', el.dataset.pin === p.pinId));
}

// The chosen place stands out over the other pins and clusters.
function _mapMarkPlace() {
  if (_mapPlaceMarker) { _mapPlaceMarker.remove(); _mapPlaceMarker = null; }
  if (!_map || _mapPanel.kind !== 'place') return;
  const p = _mapPanel.place;
  _mapPlaceMarker = L.marker([p.lat, p.lng], { zIndexOffset: 5000, keyboard: false, icon: L.divIcon({ className: 'map-chosen', html: '<svg viewBox="0 0 24 32" width="36" height="48" aria-hidden="true"><path d="M12 0C5.4 0 0 5.4 0 12c0 9 12 20 12 20s12-11 12-20C24 5.4 18.6 0 12 0z"/><circle cx="12" cy="12" r="4.5"/></svg>', iconSize: [36, 48], iconAnchor: [18, 48] }) })
    .bindTooltip(escHtml(p.name), { permanent: true, direction: 'right', offset: [14, -30], className: 'map-label' }).addTo(_map);
}

function _mapPhotoUrl(photoName, w) {
  return photoName && _mapHasGoogle ? _authUrl(API + '/api/map/photo?w=' + (w || 400) + '&name=' + encodeURIComponent(photoName)) : '';
}
// A pin's own `thumbnail` address when set (amux map set ID thumb=..., or the
// editor), else the linked Google place's photo.
function _mapPinThumbUrl(pin, w) {
  const t = String(pin.thumbnail || '').trim();
  return /^https?:\/\//i.test(t) ? t : _mapPhotoUrl(pin.photoName, w);
}
function _mapGmapsUrl(p) {
  return p.mapsUri || 'https://www.google.com/maps/search/?api=1&query=' + encodeURIComponent(p.placeId ? p.name : p.lat + ',' + p.lng) + (p.placeId ? '&query_place_id=' + encodeURIComponent(p.placeId) : '');
}

function _mapRenderPlace() {
  const el = _mapEl('map-place-pane');
  if (!el || _mapPanel.kind !== 'place') return;
  const p = _mapPanel.place, pin = _mapPinOf(p), img = _mapPinThumbUrl(p, 800);
  const top = el.querySelector('.map-scroll') ? el.querySelector('.map-scroll').scrollTop : 0;
  const web = /^https?:\/\//i.test(p.website || '') ? p.website : '', at = p.lat.toFixed(5) + ', ' + p.lng.toFixed(5);
  const action = (act, icon, label, primary) => '<button type="button" class="map-action' + (primary ? ' primary' : '') + '" data-map="' + act + '"' + (act === 'save' ? ' data-arg="' + escHtml(_mapPlaceKey(p)) + '"' : '') + '><span>' + _icon(icon) + '</span>' + label + '</button>';
  const fact = (icon, text, copy) => '<div class="map-fact">' + _icon(icon) + '<span class="map-fact-text">' + text + '</span>' +
    (copy ? '<button type="button" class="map-ico-btn" data-map="copy" data-arg="' + escHtml(copy) + '" title="Copy" aria-label="Copy ' + escHtml(copy) + '">' + _icon('copy') + '</button>' : '') + '</div>';
  _mapRemember(p);
  let mine = '';
  if (pin) {
    const v = pin.visits || {}, day = s => escHtml(String(s).slice(0, 10));
    const tags = (pin.tags || []).map(id => _mapTags.find(t => t.id === id)).filter(Boolean).map(t => '<span class="map-pin-tag" style="--tag:' + t.color + '">' + escHtml(t.name) + '</span>').join('');
    mine = '<section class="map-mine" aria-label="Your notes on this place"><div class="map-chips">' + Object.keys(_MAP_STATUS).map(k =>
        '<button type="button" class="map-chip" data-map="status" data-arg="' + k + '" aria-pressed="' + (pin.status === k) + '">' + _MAP_STATUS[k] + '</button>').join('') + '</div>' +
      '<div class="map-rate" role="group" aria-label="Your rating">' + [1, 2, 3, 4, 5].map(n => '<button type="button" data-map="stars" data-arg="' + n + '" aria-pressed="' + ((pin.myRating || 0) >= n) + '" aria-label="' + n + (n === 1 ? ' star' : ' stars') + '">' + _icon('star', (pin.myRating || 0) >= n ? 'ic-fill' : '') + '</button>').join('') + '<span class="map-dim">' + (pin.myRating ? 'Your rating' : 'Rate it') + '</span></div>' +
      (tags ? '<div class="map-pin-tagrow">' + tags + '</div>' : '') +
      (pin.desc && pin.desc !== p.address ? '<p>' + escHtml(pin.desc) + '</p>' : '') + (pin.notes ? '<p class="map-notes">' + escHtml(pin.notes) + '</p>' : '') +
      (v.count ? '<p class="map-dim">' + v.count + (v.count === 1 ? ' visit' : ' visits') + (v.last ? ', last ' + day(v.last) : '') + '</p>' : '') +
      (pin.eventAt ? '<p class="map-dim">' + _icon('calendar') + ' ' + escHtml(String(pin.eventAt).replace('T', ' ').slice(0, 16)) + '</p>' : '') + '</section>';
  }
  const st = _mapOpenState(p), today = _mapHoursOf(p.hours, new Date().getDay());
  const hours = st || today ? '<details class="map-fact map-hours"' + (p.hours && p.hours.length ? '' : ' data-only') + '><summary>' + _icon('clock') + '<span class="map-fact-text">' +
    (st ? '<span class="map-open-' + (st.open ? 'yes' : 'no') + '">' + st.text + '</span>' + (st.more ? ' · ' + st.more : '') : 'Today ' + escHtml(today)) + '</span></summary>' + (p.hours || []).map(h => '<div>' + escHtml(h) + '</div>').join('') + '</details>' : '';
  el.innerHTML = '<div class="map-scroll">' + (img ? '<img class="map-hero" src="' + escHtml(img) + '" alt="" onerror="this.remove()">' : '') +
    '<div class="map-place-hdr"><h2>' + escHtml(p.name) + '</h2>' + _mapPlaceLine(p) + '</div>' +
    '<div class="map-actions">' + action('directions', 'route', 'Directions', true) + (pin ? action('edit', 'pencil', 'Edit') : action('save', 'bookmark', 'Save')) +
      action('nearby', 'search', 'Nearby') + action('share', 'share-2', 'Share') + '</div>' + mine +
    '<div class="map-facts">' + (p.address ? fact('map-pin', escHtml(p.address), p.address) : '') + hours +
      (web ? fact('globe', '<a href="' + escHtml(web) + '" target="_blank" rel="noopener">' + escHtml(web.replace(/^https?:\/\/(www\.)?/i, '').split(/[/?#]/)[0]) + '</a>', web) : '') +
      (p.phone ? fact('phone', '<a href="tel:' + escHtml(p.phone.replace(/[^+\d]/g, '')) + '">' + escHtml(p.phone) + '</a>', p.phone) : '') +
      fact('circle-dot', at, at) + fact('external-link', '<a href="' + escHtml(_mapGmapsUrl(p)) + '" target="_blank" rel="noopener">Open in Google Maps</a>') + '</div>' +
    (p.checked ? '<div class="map-attrib">Places from Google, checked ' + escHtml(String(p.checked).slice(0, 10)) + '</div>' : p.source ? _mapAttribution([p]) : '') + '</div>';
  el.querySelector('.map-scroll').scrollTop = top;
}

function _mapSharePlace(p) { if (p) _copyTextWithToast(_mapGmapsUrl(p), 'Google Maps link copied'); }

function _mapNearby(p) {
  _mapNear = { name: p.name, lat: p.lat, lng: p.lng };
  _mapQuery = ''; _mapSearchQ = '';
  _mapShow({ kind: 'home' });
  _mapRerender();
  _mapEl('map-search').focus();
}

// Saving keeps what the search already returned, so the pin has its hours,
// phone and Google link without another paid lookup.
function _mapSaveMenu(e, p) {
  if (!p) return;
  const pin = _mapPinOf(p);
  if (pin) { _mapOpenPin(pin.id); return; }
  _ctxMenuShow(_mapMenuAt(e), [['want', 'flag', 'Want to go'], ['favorite', 'star', 'Favorite'], ['been', 'check', 'Been'], ['', 'bookmark', 'Save with no status']]
    .map(([k, icon, label]) => ({ key: 'save-' + (k || 'plain'), icon: _icon(icon), label, go: () => _mapSavePlace(p, k) })), 'map-save');
}
function _mapPinFrom(p, status) {
  const pin = { id: 'pin_' + Date.now(), name: p.name, desc: p.address || '', lat: p.lat, lng: p.lng, tags: [], status: status || '', createdAt: Date.now() };
  for (const [k, v] of [['rating', p.rating], ['ratingCount', p.ratingCount], ['priceLevel', p.price], ['placeId', p.source === 'google' && p.placeId], ['photoName', p.photoName]]) if (v || v === 0) pin[k] = v;
  if (pin.placeId) pin.place = { id: p.placeId, name: p.name, businessStatus: p.businessStatus || '', rating: p.rating, ratingCount: p.ratingCount, hours: p.hours || [],
    mapsUri: p.mapsUri, address: p.address, phone: p.phone, website: p.website, type: p.type, refreshedAt: new Date().toISOString().slice(0, 19) + 'Z' };
  return pin;
}
function _mapSavePlace(p, status) {
  const pin = _mapPinFrom(p, status);
  _mapPutPin(pin);
  showToast('Saved ' + p.name);
  if (_mapPanel.kind === 'place') _mapOpenPlace(p, { stay: true }); else if (_mapPanel.kind === 'results') _mapRenderFound();
}

// Two quick taps on one pin must not refuse each other: each write waits for
// the one before it, then sends the pin's newest rev.
const _mapPatching = new Map();
function _mapPatchPin(id, patch) {
  const i = _mapPins.findIndex(p => p.id === id);
  if (i < 0) return;
  const put = pin => { const n = Object.assign({}, pin, patch); if ('status' in patch) delete n.statusSource; return n; };
  _mapPins[i] = put(_mapPins[i]);
  _mapRerender();
  const next = (_mapPatching.get(id) || Promise.resolve()).then(() => { const cur = _mapPins.find(p => p.id === id); return cur && _mapPutPin(put(cur)); }).catch(() => null);
  _mapPatching.set(id, next);
  next.then(() => { if (_mapPatching.get(id) === next) _mapPatching.delete(id); });
}

// ── Directions ───────────────────────────────────────────────────────────────
const _MAP_MODES = { driving: ['car', 'Drive'], walking: ['footprints', 'Walk'], cycling: ['bike', 'Bike'] };
const _mapRoutes = new Map();       // from|to|mode -> answer, for this session
let _mapDirPlaces = [];             // places found for the end being typed

function _mapDirections(from, to) {
  const me = _mapUserLoc ? { name: 'Your location', lat: _mapUserLoc.lat, lng: _mapUserLoc.lng, me: true } : null;
  const end = p => p && { name: p.name, lat: p.lat, lng: p.lng, me: p.me };
  const a = end(from) || (to ? me : null), z = end(to), last = localStorage.getItem('amux_map_mode');
  _mapShow({ kind: 'dir', from: a, to: z, mode: _MAP_MODES[last] ? last : a && z && _mapDist(a.lat, a.lng, z.lat, z.lng) > 3000 ? 'driving' : 'walking', sel: 0, field: '', q: '' });
  _mapRenderDir();
  _mapDirRun();
  if (!_mapPanel.from || !_mapPanel.to) _mapEl(_mapPanel.from ? 'map-dir-to' : 'map-dir-from').focus();
}

function _mapDirSet(patch) {
  Object.assign(_mapPanel, patch, { sel: 0 });
  if (patch.mode) { _mapKeep('amux_map_mode', patch.mode); }
  _mapRenderDir(); _mapDirRun();
  if (typeof _navSoon === 'function') _navSoon();
}
function _mapDirSwap() { _mapDirSet({ from: _mapPanel.to, to: _mapPanel.from }); }
function _mapDirKey(d) { return [d.from.lat, d.from.lng, d.to.lat, d.to.lng, d.mode].join('|'); }

async function _mapDirRun() {
  const d = _mapPanel;
  if (d.kind !== 'dir' || !d.from || !d.to) { _mapDrawRoutes(); return; }
  const key = _mapDirKey(d);
  if (!_mapRoutes.has(key)) {
    let a;
    try {
      const r = await fetch(API + '/api/map/directions?mode=' + d.mode + '&from=' + d.from.lat + ',' + d.from.lng + '&to=' + d.to.lat + ',' + d.to.lng);
      a = await r.json();
      if (!r.ok) a = { error: a.error || 'Directions did not load' };
    } catch (e) { a = { error: 'Directions did not load' }; }
    if (!a.error) _mapRoutes.set(key, a); else d.error = a.error;
  } else d.error = '';
  if (_mapPanel !== d || !d.from || !d.to || _mapDirKey(d) !== key) return;
  if (_mapRoutes.has(key)) d.error = '';
  _mapRenderDirBody(); _mapDrawRoutes(true);
}

function _mapFmtMin(s) { const m = Math.max(1, Math.round(s / 60)); return m < 60 ? m + ' min' : Math.floor(m / 60) + ' hr' + (m % 60 ? ' ' + m % 60 + ' min' : ''); }

function _mapRenderDir() {
  const el = _mapEl('map-dir-pane'), d = _mapPanel;
  if (!el || d.kind !== 'dir') return;
  const end = (k, label, icon) => '<label class="map-dir-end">' + _icon(icon) + '<input class="input" id="map-dir-' + k + '" value="' + escHtml(d[k] ? d[k].name : '') + '" placeholder="' + label + '" aria-label="' + label + '" autocomplete="off" onfocus="_mapDirFocus(\x27' + k + '\x27,this)" oninput="_mapDirType(this.value)" onkeydown="_mapDirKeydown(event)"></label>';
  el.innerHTML = '<div class="map-modes" role="group" aria-label="How to travel">' + Object.keys(_MAP_MODES).map(m =>
      '<button type="button" class="map-chip" data-map="mode" data-arg="' + m + '" aria-pressed="' + (d.mode === m) + '">' + _icon(_MAP_MODES[m][0]) + ' ' + _MAP_MODES[m][1] + '</button>').join('') + '</div>' +
    '<div class="map-dir-ends"><div>' + end('from', 'Start: type, or click the map', 'circle-dot') + end('to', 'Destination: type, or click the map', 'map-pin') + '</div>' +
    '<button type="button" class="map-ico-btn" data-map="swap" title="Swap start and destination" aria-label="Swap start and destination">' + _icon('arrow-up-down') + '</button></div>' +
    '<div class="map-scroll" id="map-dir-body"></div>';
  _mapRenderDirBody();
}

function _mapDirFocus(k, input) { _mapPanel.field = k; _mapPanel.q = ''; _mapDirPlaces = []; input.select(); _mapRenderDirBody(); }
function _mapDirType(q) { _mapPanel.q = q.trim(); _mapDirPlaces = []; _mapRenderDirBody(); }
function _mapDirKeydown(e) {
  if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); _mapPanel.field = ''; e.target.blur(); _mapRenderDir(); }
  if (e.key !== 'Enter') return;
  e.preventDefault();
  const first = _mapEl('map-dir-body').querySelector('[data-map="dir-pick"]');
  if (first) first.click();
}

// What an end can be: where you are, something you saved, or a place search.
function _mapDirOptions(d) {
  const row = (arg, icon, label, sub) => '<button type="button" class="map-row" data-map="dir-pick" data-arg="' + escHtml(arg) + '">' + _icon(icon) + '<span class="map-row-main">' + label + (sub ? '<span class="map-dim map-row-addr">' + escHtml(sub) + '</span>' : '') + '</span></button>';
  const q = d.q.toLowerCase();
  const pins = _mapPins.filter(p => !q || (p.name || '').toLowerCase().includes(q)).slice(0, 6).map(p => _mapPlaceOfPin(p));
  return (q ? '' : row('me', 'locate-fixed', 'Your location')) + pins.map(p => row(_mapPlaceKey(p), 'bookmark', escHtml(p.name), p.address)).join('') +
    _mapDirPlaces.map(p => row(_mapPlaceKey(p), _mapTypeIcon(p.type), escHtml(p.name), p.address)).join('') +
    (q && !_mapDirPlaces.length ? row('search', 'search', 'Search the map for <b>' + escHtml(d.q) + '</b>') : '');
}

async function _mapDirChoose(arg) {
  const d = _mapPanel, k = d.field;
  if (!k) return;
  const set = p => { d.field = ''; d.q = ''; _mapDirSet({ [k]: p }); };
  if (arg === 'search') {
    const q = d.q;
    const got = await _mapFetchPlaces(q, { limit: 6 }).catch(e => { showToast(e.message); return []; });
    if (_mapPanel !== d || d.q !== q) return;
    if (!got.length) { showToast('Nothing found for ' + q); return; }
    _mapDirPlaces = got; _mapRenderDirBody();
  } else if (arg === 'me') {
    if (_mapUserLoc) { set({ name: 'Your location', lat: _mapUserLoc.lat, lng: _mapUserLoc.lng, me: true }); return; }
    if (!navigator.geolocation) { showToast('This browser has no location access.'); return; }
    navigator.geolocation.getCurrentPosition(pos => { _mapMeShow(pos); if (_mapPanel === d) { d.field = k; set({ name: 'Your location', lat: pos.coords.latitude, lng: pos.coords.longitude, me: true }); } },
      err => showToast('Could not get your location: ' + err.message), { enableHighAccuracy: true, timeout: 20000 });
  } else { const p = _mapSeen.get(arg); if (p) set({ name: p.name, lat: p.lat, lng: p.lng }); }
}

function _mapRenderDirBody() {
  const el = _mapEl('map-dir-body'), d = _mapPanel;
  if (!el || d.kind !== 'dir') return;
  if (d.field) { el.innerHTML = _mapDirOptions(d); return; }
  if (!d.from || !d.to) { el.innerHTML = '<div class="map-empty">Choose ' + (d.from ? 'a destination' : 'a starting point') + '.</div>'; return; }
  const a = _mapRoutes.get(_mapDirKey(d));
  const out = 'https://www.google.com/maps/dir/?api=1&origin=' + d.from.lat + ',' + d.from.lng + '&destination=' + d.to.lat + ',' + d.to.lng + '&travelmode=transit';
  const foot = '<div class="map-facts"><div class="map-fact">' + _icon('train-front') + '<span class="map-fact-text"><a href="' + out + '" target="_blank" rel="noopener">Transit and live traffic in Google Maps</a></span></div></div>';
  if (!a) { el.innerHTML = '<div class="map-empty">' + (d.error ? escHtml(d.error) + '.' : 'Finding routes') + '</div>' + (d.error ? foot : ''); return; }
  el.innerHTML = a.routes.map((r, i) => '<div class="map-route' + (i === d.sel ? ' on' : '') + '"><button type="button" class="map-row" data-map="route" data-arg="' + i + '" aria-pressed="' + (i === d.sel) + '">' + _icon(_MAP_MODES[d.mode][0]) +
      '<span class="map-row-main"><span class="map-row-name">' + (r.summary ? 'via ' + escHtml(r.summary) : 'Route ' + (i + 1)) + '</span><span class="map-dim">' + _mapFmtDist(r.distance_m) + '</span></span><b>' + _mapFmtMin(r.duration_s) + '</b></button>' +
      (i === d.sel ? '<details class="map-steps"><summary>Steps</summary><ol>' + r.steps.map(s => '<li><button type="button" data-map="step" data-arg="' + s.at.join(',') + '">' + escHtml(s.text) + (s.distance_m >= 1 ? ' <span class="map-dim">' + _mapFmtDist(s.distance_m) + '</span>' : '') + '</button></li>').join('') + '</ol></details>' : '') + '</div>').join('') +
    foot + '<div class="map-attrib">' + (d.mode === 'driving' ? 'Times do not include traffic. ' : '') + escHtml(a.attribution) + '. <a href="https://www.openstreetmap.org/fixthemap" target="_blank" rel="noopener">Fix the map</a></div>';
}

function _mapDirPick(i) { _mapPanel.sel = i; _mapRenderDirBody(); _mapDrawRoutes(); }

function _mapDrawRoutes(fit) {
  if (_mapDirLayer) { _mapDirLayer.remove(); _mapDirLayer = null; }
  const d = _mapPanel;
  if (!_map || d.kind !== 'dir') return;
  _mapDirLayer = L.featureGroup();
  const a = d.from && d.to ? _mapRoutes.get(_mapDirKey(d)) : null;
  if (a) {
    const order = a.routes.map((r, i) => i).sort((x, y) => (x === d.sel) - (y === d.sel));   // the chosen one on top
    for (const i of order) {
      const on = i === d.sel;
      const line = L.polyline(a.routes[i].path, { className: 'map-line' + (on ? ' on' : ''), weight: on ? 6 : 5, dashArray: d.mode === 'walking' && on ? '1 10' : null });
      if (!on) line.on('click', ev => { L.DomEvent.stop(ev); _mapDirPick(i); });
      line.bindTooltip(_mapFmtMin(a.routes[i].duration_s), { sticky: true }).addTo(_mapDirLayer);
    }
  }
  for (const [k, p] of [['from', d.from], ['to', d.to]]) if (p) L.circleMarker([p.lat, p.lng], { className: 'map-end map-end-' + k, radius: 7, weight: 3, interactive: false }).addTo(_mapDirLayer);
  _mapDirLayer.addTo(_map);
  if (fit && a) _mapFit(_mapDirLayer.getBounds(), 17);
}

// ── Map ──────────────────────────────────────────────────────────────────────
// The view this device last had, as Google keeps it. A device with none starts
// from the home view saved in the settings.
function _mapLastView() { const v = _mapKept('amux_map_viewport'); return v && isFinite(v.lat) && isFinite(v.lng) && isFinite(v.z) ? v : null; }

// app.js calls this each time the tab opens, once this file is in.
function _mapOpen() {
  _mapMount();
  _mapLoad();
  _mapInit();
  if (_mapSwState()) _mapSwToggle(true);
}

// Down to the bottom of the window, whatever banners sit above. map.css has a
// close guess for the first paint.
function _mapSize() {
  const view = _mapEl('map-view');
  if (!view || !view.getClientRects().length) return;
  const h = Math.max(320, Math.floor((window.innerHeight - view.getBoundingClientRect().top - window.scrollY) / _uiZoomFactor())) + 'px';
  if (view.style.height === h) return;
  view.style.height = h;
  if (_map) _map.invalidateSize();
}
window.addEventListener('resize', _mapSize);

function _mapInit() {
  if (!_mapEl('map-container')) return;
  // Leaflet loads on the first open. The panel does not need it, so only the
  // map itself waits, and it then draws whatever was opened meanwhile.
  const pending = typeof L === 'undefined';
  if (!pending) _mapCreate();
  if (_mapPhone() && !_mapMobileSidebarInited) { _mapMobileSidebarInited = true; _mapSettings.sidebarOpen = false; }
  _mapSize();
  _mapApplySidebarState();
  const tb = _mapEl('map-table-btn');
  if (tb) tb.setAttribute('aria-pressed', _mapView === 'table' ? 'true' : 'false');
  _mapEl('map-sidebar').classList.toggle('map-sidebar-wide', _mapView === 'table');
  _mapRerender();
  _mapMeAuto();
  // The tab may have been left on Location history: draw it now.
  if (_mapTab === 'history' && _mapPanel.kind === 'home') _mapSidebarTab('history');
  if (pending) _lazyLib('leaflet').then(() => {
    if (_map) return;
    _mapCreate();
    _mapRenderMarkers();
    _mapMeAuto();
    _locDraw(true);
    _locHeatDraw();
    _mapRedrawPanel();
  }, () => {});
}

// What the panel put on the map, drawn again (Leaflet arrived after it opened).
function _mapRedrawPanel() {
  const k = _mapPanel.kind;
  if (k === 'place') { _mapMarkPlace(); _mapGo(_mapPanel.place.lat, _mapPanel.place.lng, 16); }
  if (k === 'results') _mapDrawFound();
  if (k === 'dir') _mapDrawRoutes(true);
}

function _mapCreate() {
  if (_map) { setTimeout(() => _map.invalidateSize(), 50); return; }
  const v = _mapLastView();
  _map = L.map('map-container', { center: v ? [v.lat, v.lng] : [_mapSettings.defaultLat, _mapSettings.defaultLng], zoom: v ? v.z : _mapSettings.defaultZoom, zoomControl: false });
  L.control.scale({ position: 'bottomright' }).addTo(_map);
  _mapApplyBase();
  _map.on('click', e => {
    _mapLayersToggle(false);
    const at = { lat: e.latlng.lat, lng: e.latlng.wrap().lng };
    if (_mapMeasurePts) { _mapMeasurePts.push([at.lat, e.latlng.lng]); _mapDrawMeasure(); }
    else if (_mapDropMode) { _mapExitDropMode(); _mapOpenPinModal(null, at); }
    else _mapDirTake(_mapPoint(at));
  });
  _map.on('contextmenu', e => _mapPointMenu(e.originalEvent, { lat: e.latlng.lat, lng: e.latlng.wrap().lng }));
  _map.on('dragend zoomend', e => { if (e.type === 'dragend') { _mapMoved = true; _mapAreaBtn(); } });
  _map.on('moveend', () => { const c = _map.getCenter(); _mapKeep('amux_map_viewport', { lat: c.lat, lng: c.lng, z: _map.getZoom() }); });
}

// A click on the map or a pin while directions wait for an end fills that end.
function _mapDirTake(p) {
  const d = _mapPanel;
  if (d.kind !== 'dir' || !(d.field || !d.from || !d.to)) return false;
  const k = d.field || (d.from ? 'to' : 'from');
  d.field = '';
  _mapDirSet({ [k]: { name: p.name, lat: p.lat, lng: p.lng } });
  return true;
}

// Room for the phone's search box above and sheet below.
function _mapPad() {
  if (!_mapPhone()) return { paddingTopLeft: [50, 80], paddingBottomRight: [60, 50] };
  const sheet = _mapEl('map-sidebar'), h = _mapEl('map-view').clientHeight;
  return { paddingTopLeft: [36, 80], paddingBottomRight: [56, Math.min(sheet ? sheet.clientHeight : 0, h * 0.55) + 30] };
}
function _mapFit(pts, maxZoom) {
  if (!_map) return;
  const b = Array.isArray(pts) ? L.latLngBounds(pts) : pts;
  if (b.isValid()) _map.fitBounds(b, Object.assign({ maxZoom }, _mapPad()));
}
function _mapGo(lat, lng, zoom) { _mapFit([[lat, lng], [lat, lng]], _map ? Math.max(_map.getZoom(), zoom) : zoom); }

function _mapPoint(at) { return { name: at.lat.toFixed(5) + ', ' + at.lng.toFixed(5), lat: at.lat, lng: at.lng }; }

// Right-click, or press and hold: what Google's menu offers, for any point.
function _mapPointMenu(e, at) {
  const p = _mapPoint(at), item = (key, icon, label, go) => ({ key, icon: _icon(icon), label, go });
  _ctxMenuShow(e, [_ctxCopy('map-copy', p.name, p.name, 'Coordinates copied'), { sep: true },
    item('map-from', 'circle-dot', 'Directions from here', () => _mapDirections(p, _mapPanel.kind === 'dir' ? _mapPanel.to : null)),
    item('map-to', 'route', 'Directions to here', () => _mapDirections(_mapPanel.kind === 'dir' ? _mapPanel.from : null, p)), { sep: true },
    item('map-here', 'info', 'What\'s here?', () => _mapWhatsHere(at)), item('map-near', 'search', 'Search nearby', () => _mapNearby(p)),
    item('map-add', 'bookmark', 'Save a pin here', () => _mapOpenPinModal(null, at)), item('map-measure', 'ruler', 'Measure distance', () => _mapMeasure([at.lat, at.lng]))], 'map-point');
}

async function _mapWhatsHere(at) {
  const p = _mapPoint(at);
  _mapOpenPlace(Object.assign({}, p, { address: '', type: '' }), { stay: true });
  const open = _mapPanel;
  const d = await fetch(API + '/api/map/reverse?at=' + at.lat + ',' + at.lng).then(r => r.json()).catch(() => null);
  if (_mapPanel !== open) return;
  if (!d || !d.ok) { showToast('The address lookup did not answer'); return; }
  if (!d.place) { showToast('No address here'); return; }
  const got = _mapPlaceOfResult(d.place);
  _mapOpenPlace(Object.assign(got, { lat: at.lat, lng: at.lng }), { stay: true });
}

// ── Measure ──
function _mapMeasure(start) { _mapExitDropMode(); _mapMeasurePts = [start]; _mapDrawMeasure(); if (_mapPhone()) _mapSetSnap('peek'); }
function _mapMeasureEnd() { _mapMeasurePts = null; if (_mapMeasureLayer) { _mapMeasureLayer.remove(); _mapMeasureLayer = null; } _mapHint(''); }
function _mapDrawMeasure() {
  if (_mapMeasureLayer) _mapMeasureLayer.remove();
  const pts = _mapMeasurePts;
  _mapMeasureLayer = L.featureGroup([L.polyline(pts, { className: 'map-line on', weight: 3, interactive: false })].concat(pts.map(p => L.circleMarker(p, { className: 'map-end', radius: 5, weight: 2, interactive: false })))).addTo(_map);
  let m = 0;
  for (let i = 1; i < pts.length; i++) m += _mapDist(pts[i - 1][0], pts[i - 1][1], pts[i][0], pts[i][1]);
  _mapHint((pts.length > 1 ? '<b>' + _mapFmtDist(m) + '</b> · ' : '') + 'Click the map to measure <button type="button" class="btn btn-sm" onclick="_mapMeasureEnd()">Done</button>');
}
function _mapHint(html) { const h = _mapEl('map-drop-hint'); if (h) { h.innerHTML = html; h.hidden = !html; } }

function _mapToggleDropMode() { if (_mapDropMode) _mapExitDropMode(); else _mapEnterDropMode(); }
function _mapEnterDropMode() {
  _mapMeasureEnd();
  _mapDropMode = true;
  _mapEl('map-container').style.cursor = 'crosshair';
  _mapEl('map-drop-btn').setAttribute('aria-pressed', 'true');
  _mapHint('Click the map to place a pin <button type="button" class="btn btn-sm" onclick="_mapExitDropMode()">Cancel</button>');
  if (_mapPhone()) _mapSetSnap('peek');
}
function _mapExitDropMode() {
  if (!_mapDropMode) return;
  _mapDropMode = false;
  _mapEl('map-container').style.cursor = '';
  _mapEl('map-drop-btn').setAttribute('aria-pressed', 'false');
  _mapHint('');
}
document.addEventListener('keydown', e => { if (e.key === 'Escape') { _mapExitDropMode(); if (_mapMeasurePts) _mapMeasureEnd(); _mapLayersToggle(false); } });

// ── Layers ──
// Draw the saved base style. Called on init and again after the server's copy
// of the settings arrives, so another device's choice wins over a stale cache.
function _mapApplyBase() {
  const key = _MAP_BASES[_mapSettings.baseLayer] ? _mapSettings.baseLayer : 'street';
  document.querySelectorAll('#map-layers-bases [data-arg]').forEach(b => b.setAttribute('aria-checked', b.dataset.arg === key ? 'true' : 'false'));
  if (!_map || (_mapBaseLayer && _mapBaseKey === key)) return;
  if (_mapBaseLayer) _map.removeLayer(_mapBaseLayer);
  const b = _MAP_BASES[key];
  _mapBaseLayer = L.tileLayer(b.url, { attribution: b.attribution, maxZoom: b.maxZoom, className: b.className || '' }).addTo(_map);
  _mapBaseLayer.bringToBack();
  _mapBaseKey = key;
  if (_map.getZoom() > b.maxZoom) _map.setZoom(b.maxZoom);
}
function _mapSetBase(key) { if (!_MAP_BASES[key]) return; _mapSettings.baseLayer = key; _mapApplyBase(); _mapSave(); }
function _mapTogglePins() { _mapSettings.pinsHidden = !_mapSettings.pinsHidden; _mapRenderMarkers(); _mapSave(); }
function _mapLayersToggle(open) {
  const pop = _mapEl('map-layers-pop'), b = _mapEl('map-layers-btn');
  if (!pop) return;
  pop.hidden = open === undefined ? !pop.hidden : !open;
  b.setAttribute('aria-expanded', pop.hidden ? 'false' : 'true');
}

// ── Markers ──
function _mapRenderMarkers() {
  const box = _mapEl('map-pins-btn');
  if (box) box.checked = !_mapSettings.pinsHidden;
  if (!_map) return;
  // Pins overlap in a dense city: cluster them, or draw them plainly when the
  // plugin did not load.
  const cluster = typeof L.markerClusterGroup === 'function';
  if (cluster) {
    if (_mapCluster) _mapCluster.clearLayers();
    else _map.addLayer(_mapCluster = L.markerClusterGroup({ maxClusterRadius: 45, spiderfyOnMaxZoom: true, showCoverageOnHover: false }));
  } else Object.values(_mapMarkers).forEach(m => m.remove());
  _mapMarkers = {};
  if (_mapSettings.pinsHidden) return;
  for (const pin of _mapVisiblePins()) {
    if (isNaN(parseFloat(pin.lat)) || isNaN(parseFloat(pin.lng))) continue;
    const m = _mapMarkers[pin.id] = L.marker([pin.lat, pin.lng], { icon: _mapMakeIcon(pin), alt: pin.name || 'Pin' })
      .bindTooltip(escHtml(pin.name || 'Unnamed'), { direction: 'top', offset: [0, -30] }).on('click', () => { if (!_mapDirTake(_mapPlaceOfPin(pin))) _mapOpenPin(pin.id); });
    if (cluster) _mapCluster.addLayer(m); else m.addTo(_map);
  }
}

function _mapDrawFound() {
  if (_mapFoundLayer) { _mapFoundLayer.remove(); _mapFoundLayer = null; }
  if (!_map || !_mapFound || !_mapFound.items.length) return;
  _mapFoundLayer = L.layerGroup(_mapFoundShown().map(p => L.marker([p.lat, p.lng], { zIndexOffset: 1000, alt: p.name,
    icon: L.divIcon({ className: 'map-found', html: _icon(_mapTypeIcon(p.type)), iconSize: [28, 28], iconAnchor: [14, 14] }) })
    .bindTooltip(escHtml(p.name) + (p.rating ? ' · ' + Number(p.rating).toFixed(1) : ''), { direction: 'top', offset: [0, -14] }).on('click', () => _mapOpenPlace(p)))).addTo(_map);
}
function _mapAreaBtn() { const b = _mapEl('map-area-btn'); if (b) b.hidden = !(_mapPanel.kind === 'results' && _mapMoved && _mapFound && !_mapFound.loading); }

function _mapRerender() { _mapSize(); _mapRenderTags(); _mapRenderStatus(); _mapRenderLists(); _mapRenderPins(); _mapRenderMarkers(); if (_mapPanel.kind === 'place') { _mapPlaceFresh(); _mapRenderPlace(); } if (_mapPanel.kind === 'results') _mapRenderFound(); }

// The open place follows its pin: renamed, moved or refreshed elsewhere, it
// says so. A deleted pin's page closes.
function _mapPlaceFresh() {
  const p = _mapPanel.place;
  if (!p.pinId) return;
  const pin = _mapPins.find(x => x.id === p.pinId);
  if (pin) { const was = [p.lat, p.lng, p.name].join(); _mapPanel.place = Object.assign({}, p, Object.fromEntries(Object.entries(_mapPlaceOfPin(pin)).filter(([, v]) => v != null && v !== ''))); if ([+pin.lat, +pin.lng, pin.name].join() !== was) { _mapMarkPlace(); _mapPanesSync(); } }
  else if (_mapServerLoaded) _mapShow(_mapFound && _mapFound.items.length ? { kind: 'results' } : { kind: 'home' });
}

function _mapMoreMenu(e) {
  const item = (key, icon, label, go) => ({ key, icon: _icon(icon), label, go }), n = _mapPins.length;
  _ctxMenuShow(_mapMenuAt(e), [item('map-link', 'link', 'Link pins to Google places', _mapLinkAllPlaces), item('map-home', 'map-pin', 'Use this view on new devices', _mapSetDefaultView), { sep: true },
    item('map-geojson', 'external-link', 'Export GeoJSON (' + n + ')', _mapExportGeoJSON), item('map-csv', 'external-link', 'Export CSV (' + n + ')', _mapExportCSV),
    item('map-import', 'plus', 'Import GeoJSON or CSV', () => _mapEl('map-import-file').click())], 'map-more');
}
function _mapSetDefaultView() {
  if (!_map) return;
  const c = _map.getCenter();
  Object.assign(_mapSettings, { defaultLat: c.lat, defaultLng: c.lng, defaultZoom: _map.getZoom() });
  _mapSave();
  showToast('New devices will start from this view');
}

// ── Panel open and closed; the phone's sheet ─────────────────────────────────
function _mapToggleSidebar() {
  _mapSettings.sidebarOpen = !_mapSettings.sidebarOpen;
  if (_mapSettings.sidebarOpen) _mapSnap = 'full';
  _mapSave();
  _mapApplySidebarState();
}
function _mapOpenPanel() {   // for something to show, so it is not a preference to save
  _mapSettings.sidebarOpen = true;
  if (_mapSnap === 'peek') _mapSnap = 'half';
  _mapApplySidebarState();
}
function _mapSetSnap(s) { _mapSnap = s; _mapSettings.sidebarOpen = s !== 'peek'; _mapApplySidebarState(); }
function _mapApplySidebarState() {
  const side = _mapEl('map-sidebar'), view = _mapEl('map-view'), open = !!_mapSettings.sidebarOpen;
  if (!side) return;
  if (!open) _mapSnap = 'peek'; else if (_mapSnap === 'peek') _mapSnap = 'half';
  side.classList.toggle('hidden', !open);
  side.style.height = '';
  view.classList.toggle('sidebar-collapsed', !open);
  view.dataset.snap = _mapSnap;
  const b = _mapEl('map-open-btn'), g = _mapEl('map-grab');
  if (b) { b.innerHTML = _icon(open ? 'chevron-left' : 'chevron-right'); b.setAttribute('aria-expanded', open ? 'true' : 'false'); }
  if (g) g.setAttribute('aria-expanded', open ? 'true' : 'false');
  if (_map && !_mapPhone()) setTimeout(() => _map.invalidateSize(), 0);
}
function _mapSheetDrag(grab) {
  let y0 = 0, h0 = 0, moved = false;
  const side = _mapEl('map-sidebar'), view = _mapEl('map-view');
  grab.addEventListener('pointerdown', e => { y0 = e.clientY; h0 = side.clientHeight; moved = false; try { grab.setPointerCapture(e.pointerId); } catch (err) { console.warn('[map] sheet drag without capture', err); } side.style.transition = 'none'; });
  grab.addEventListener('pointermove', e => { if (!y0) return; if (Math.abs(e.clientY - y0) > 6) moved = true; if (moved) side.style.height = Math.max(60, Math.min(view.clientHeight - 60, h0 + y0 - e.clientY)) + 'px'; });
  const end = e => {
    if (!y0) return;
    const f = side.clientHeight / view.clientHeight; y0 = 0; side.style.transition = '';
    if (moved && e.type === 'pointerup') _mapSetSnap(f < 0.3 ? 'peek' : f < 0.7 ? 'half' : 'full'); else side.style.height = '';
  };
  grab.addEventListener('pointerup', end); grab.addEventListener('pointercancel', end);
  // A tap, or Enter from the keyboard, goes up a step and from the top back down.
  grab.addEventListener('click', () => { if (moved) { moved = false; return; } _mapSetSnap({ peek: 'half', half: 'full', full: 'peek' }[_mapSnap]); });
}

// ── Address: the layer below the tab (_navSubs.map in app.js) ────────────────
// pin:<id> · at:<lat>,<lng>,<name> · find:<words> · dir:<mode>:<end>:<end> · history
function _mapNavGet() {
  const p = _mapPanel, at = x => [+x.lat.toFixed(5), +x.lng.toFixed(5), encodeURIComponent(x.name)].join(',');
  if (p.kind === 'place') return p.place.pinId ? 'pin:' + p.place.pinId : 'at:' + at(p.place);
  if (p.kind === 'results') return 'find:' + encodeURIComponent(_mapFound.q);
  // Your own position stays out of the address, which people copy.
  if (p.kind === 'dir') return p.from && p.to && !p.from.me && !p.to.me ? 'dir:' + p.mode + ':' + at(p.from) + ':' + at(p.to) : 'dir';
  return _mapTab === 'history' ? 'history' : '';
}
function _mapNavSet(s) {
  s = String(s || '');
  if (s === _mapNavGet()) return;
  const at = x => { const [lat, lng, ...n] = x.split(','); return isFinite(lat) && isFinite(lng) ? { lat: +lat, lng: +lng, name: decodeURIComponent(n.join(',')) || lat + ', ' + lng } : null; };
  const [kind, ...rest] = s.split(':'), arg = rest.join(':');
  if (kind === 'pin') {
    if (_mapPins.some(p => p.id === arg)) { _mapOpenPin(arg); return; }
    if (!_mapServerLoaded) { _mapLoadThen(() => { if (_mapPins.some(p => p.id === arg)) _mapOpenPin(arg); }); return; }
  } else if (kind === 'at') {
    const p = at(arg);
    if (p) { _mapOpenPlace(Array.from(_mapSeen.values()).find(x => x.name === p.name && _mapDist(x.lat, x.lng, p.lat, p.lng) < 5) || p); return; }
  } else if (kind === 'find') {
    const q = decodeURIComponent(arg);
    if (_mapFound && _mapFound.q === q) { _mapShow({ kind: 'results' }); _mapRenderFound(); _mapDrawFound(); return; }
    // A reload does not buy the search again: the words are back in the box.
    _mapShow({ kind: 'home' }); _mapSearch(q); return;
  } else if (kind === 'dir') {
    const [mode, a, b] = rest;
    _mapDirections(a ? at(a) : null, b ? at(b) : null);
    if (_MAP_MODES[mode] && _mapPanel.mode !== mode) _mapDirSet({ mode });
    return;
  }
  _mapShow({ kind: 'home' });
  _mapSidebarTab(kind === 'history' ? 'history' : 'pins');
}
function _mapNavCrumbs(s) {
  if (!s) return [];
  const [kind, ...rest] = s.split(':'), arg = rest.join(':'), pin = kind === 'pin' && _mapPins.find(p => p.id === arg);
  const label = kind === 'pin' ? (pin ? pin.name : 'Saved place') : kind === 'at' ? decodeURIComponent(arg.split(',').slice(2).join(',')) : kind === 'find' ? decodeURIComponent(arg) : kind === 'dir' ? 'Directions' : 'Location history';
  return [{ label, sub: s }];
}

const _MAP_HTML = `
  <div class="map-omni" role="search">
    <span class="map-omni-ico">${_icon('search')}</span>
    <input type="search" id="map-search" placeholder="Search saved places and the map" aria-label="Search saved places and the map" autocomplete="off" enterkeyhint="search" oninput="_mapSearch(this.value)" onkeydown="_mapSearchKey(event)">
    <button type="button" class="map-ico-btn" id="map-search-clear" data-map="clear" title="Close" aria-label="Close" hidden>${_icon('x')}</button>
    <button type="button" class="map-ico-btn" id="map-dir-btn" data-map="dir" title="Directions" aria-label="Directions">${_icon('route')}</button>
  </div>
  <div class="map-sidebar" id="map-sidebar">
    <button type="button" class="map-grab" id="map-grab" aria-label="Resize the panel" aria-controls="map-sidebar"></button>
    <div class="map-cats map-cats-sheet"></div>
    <div class="map-tabs" id="map-tabs" role="tablist">
      <button type="button" class="map-tab active" id="map-tab-pins" role="tab" aria-selected="true" onclick="_mapSidebarTab('pins')">Saved</button>
      <button type="button" class="map-tab" id="map-tab-history" role="tab" aria-selected="false" onclick="_mapSidebarTab('history')">Location history</button>
    </div>
    <div class="map-pane" id="map-place-pane" hidden></div>
    <div class="map-pane" id="map-results-pane" hidden></div>
    <div class="map-pane" id="map-dir-pane" hidden></div>
    <div class="map-loc-pane" id="map-history-pane" hidden>
      <!-- Overview (The owner's mockup, 2026-10-03): mode switches that filter the
           stats and the heatmap, a period control, distance per mode, and the
           areas visited most. The day timeline is one tap away. -->
      <div class="map-loc-overview" id="map-loc-overview">
        <div class="map-loc-card map-loc-modes" id="map-loc-modes" role="group" aria-label="Travel modes"></div>
        <div class="map-loc-seg" id="map-loc-seg" role="radiogroup" aria-label="Period">
          <button type="button" role="radio" data-p="7d" onclick="_locSetPeriod('7d')">7D</button>
          <button type="button" role="radio" data-p="1m" onclick="_locSetPeriod('1m')">1M</button>
          <button type="button" role="radio" data-p="3m" onclick="_locSetPeriod('3m')">3M</button>
          <button type="button" role="radio" data-p="1y" onclick="_locSetPeriod('1y')">1Y</button>
          <button type="button" role="radio" data-p="all" onclick="_locSetPeriod('all')">All</button>
        </div>
        <div class="map-loc-card map-loc-dist" id="map-loc-dist"></div>
        <div class="map-loc-places-card">
          <div class="map-loc-card-hdr">Top Places</div>
          <div id="map-loc-places"></div>
          <button type="button" class="map-loc-card map-loc-more" id="map-loc-allplaces" onclick="_locAllPlaces()" hidden>All Places <span aria-hidden="true">&#x203A;</span></button>
        </div>
        <button type="button" class="map-loc-card map-loc-more" id="map-loc-open-day" onclick="_locShowDay()">Day by day <span aria-hidden="true">&#x203A;</span></button>
        <div class="map-loc-measured" id="map-loc-measured"></div>
      </div>
      <div class="map-loc-daypane" id="map-loc-daypane" hidden>
      <button type="button" class="map-loc-back" id="map-loc-back" onclick="_locShowOverview()">&#x2039; Overview</button>
      <div class="map-loc-day">
        <button type="button" class="btn map-loc-step" onclick="_locShift(-1)" aria-label="Previous day">&#x2039;</button>
        <input type="date" id="map-loc-date" class="input map-loc-date" onchange="_locSetDay(this.value)" aria-label="Day">
        <button type="button" class="btn map-loc-step" onclick="_locShift(1)" aria-label="Next day">&#x203A;</button>
        <button type="button" class="btn map-loc-today" onclick="_locSetDay('')">Today</button>
      </div>
      <details class="map-loc-range" id="map-loc-range">
        <summary>Date range</summary>
        <div class="map-loc-range-row">
          <input type="date" id="map-loc-from" class="input" aria-label="From">
          <input type="date" id="map-loc-to" class="input" aria-label="To">
          <button type="button" class="btn" onclick="_locApplyRange()">Show</button>
        </div>
      </details>
      <div class="map-loc-summary" id="map-loc-summary"></div>
      <div class="map-loc-list" id="map-loc-list"></div>
      </div>
      <!-- Recorder controls and export, collapsed at the bottom (owner, 2026-10-03:
           "be more conservative with real estate, accordion in the settings at the
           bottom"). The summary keeps the recording state visible while closed. -->
      <details class="map-loc-settings" id="map-loc-settings">
        <summary><span class="map-loc-settings-title">Settings</span> <span class="map-loc-settings-sum" id="map-loc-settings-sum"></span></summary>
        <div class="map-loc-native" id="map-loc-native" hidden></div>
        <div class="map-loc-export">
          <span>Raw export</span>
          <button type="button" class="btn" onclick="_locExport('geojson')">GeoJSON</button>
          <button type="button" class="btn" onclick="_locExport('gpx')">GPX</button>
          <button type="button" class="btn" onclick="_locExport('csv')">CSV</button>
        </div>
      </details>
    </div>
    <div class="map-pins-pane" id="map-pins-pane">
    <div class="map-suggest" id="map-suggest" hidden></div>
    <div class="map-pinbar" id="map-pinbar">
      <select id="map-list-select" class="map-sort-select map-list-select" onchange="_mapListPick(this.value)" title="Saved lists" aria-label="Saved lists"></select>
      <select id="map-sort" class="map-sort-select" onchange="_mapSetSort(this.value)" title="Sort" aria-label="Sort">
        <option value="name">A&#x2013;Z</option>
        <option value="distance">Nearest</option>
        <option value="recent">Newest</option>
        <option value="rating">Rating</option>
        <option value="visited">Last visit</option>
      </select>
      <button type="button" class="map-ico-btn" id="map-drop-btn" onclick="_mapToggleDropMode()" aria-pressed="false" title="Place a pin on the map" aria-label="Place a pin on the map">${_icon('plus')}</button>
      <button type="button" class="map-ico-btn" id="map-table-btn" onclick="_mapToggleTable()" aria-pressed="false" title="Table: select places and edit them together" aria-label="Table view">${_icon('list')}</button>
      <button type="button" class="map-ico-btn" id="map-dup-btn" onclick="_mapOpenDuplicates()" title="Find duplicate pins" aria-label="Find duplicate pins">${_icon('copy')}</button>
      <button type="button" class="map-ico-btn" id="map-more-btn" onclick="_mapMoreMenu(event)" title="More" aria-label="More">${_icon('ellipsis')}</button>
      <input type="file" id="map-import-file" accept=".geojson,.json,.csv" hidden onchange="_mapImportFile(this)">
    </div>
    <div class="map-filters">
      <div class="map-tag-chips map-status-chips" id="map-status-list" aria-label="Filter by status"></div>
      <div class="map-group-row"><div class="map-tag-chips" id="map-tag-list" aria-label="Filter by group"></div><button type="button" class="btn btn-sm" onclick="_mapAddTag()">+ Group</button></div>
    </div>
    <div class="map-list-bar" id="map-list-bar" hidden>
      <span id="map-list-share-status" class="map-list-share-status"></span>
      <button type="button" class="btn" id="map-list-share-btn" onclick="_mapShareToggle()">Share link</button>
      <button type="button" class="btn" onclick="_mapDeleteList()">Delete list</button>
    </div>
    <div class="map-bulk-bar" id="map-bulk-bar" hidden></div>
    <div id="map-pin-list" class="map-pin-list"></div>
    </div>
  </div>
  <div class="map-main">
    <div id="map-container"></div>
    <button type="button" class="map-open-btn" id="map-open-btn" onclick="_mapToggleSidebar()" title="Show or hide the panel" aria-label="Show or hide the panel" aria-controls="map-sidebar"></button>
    <div class="map-cats map-cats-top"></div>
    <button type="button" class="map-area-btn" id="map-area-btn" data-map="again" hidden>${_icon('search')} Search this area</button>
    <div class="map-drop-hint" id="map-drop-hint" role="status" hidden></div>
    <div class="map-ctl">
      <button type="button" class="map-ico-btn" id="map-sw-btn" onclick="_mapSwToggle()" aria-pressed="false" aria-controls="map-sw" title="Stopwatch: time, distance, pace and splits from your phone's GPS" aria-label="Stopwatch">${_icon('timer')}</button>
      <button type="button" class="map-ico-btn" data-map="me" title="Your location" aria-label="Your location">${_icon('locate-fixed')}</button>
      <button type="button" class="map-ico-btn map-zoom" data-map="zoomin" title="Zoom in" aria-label="Zoom in">${_icon('plus')}</button>
      <button type="button" class="map-ico-btn map-zoom" data-map="zoomout" title="Zoom out" aria-label="Zoom out">${_icon('minus')}</button>
    </div>
    <div class="map-layers-wrap">
      <button type="button" class="map-layers-btn" id="map-layers-btn" data-map="layers" aria-expanded="false" aria-controls="map-layers-pop">${_icon('layers')} <span>Layers</span></button>
      <div class="map-layers-pop" id="map-layers-pop" hidden>
        <div id="map-layers-bases" role="radiogroup" aria-label="Map style"></div>
        <label class="map-layers-pins"><input type="checkbox" id="map-pins-btn" onchange="_mapTogglePins()" checked> Saved places</label>
      </div>
    </div>
    <section class="map-sw" id="map-sw" hidden aria-label="Stopwatch">
      <div class="map-sw-time" id="map-sw-time" role="timer" aria-live="off">0:00</div>
      <div class="map-sw-stats"><span id="map-sw-dist">0.00 km</span><span id="map-sw-pace">&ndash; /km</span></div>
      <p class="ui-help map-sw-gps" id="map-sw-gps"></p>
      <div class="map-sw-btns">
        <button class="btn primary" id="map-sw-start" onclick="_mapSwStart()">Start</button>
        <button class="btn" id="map-sw-lap" onclick="_mapSwLap()" hidden>Lap</button>
        <button class="btn danger" id="map-sw-stop" onclick="_mapSwStop()" hidden>Stop</button>
      </div>
      <ol class="map-sw-laps" id="map-sw-laps"></ol>
      <div class="map-sw-past" id="map-sw-past"></div>
    </section>
  </div>
`;
const _MAP_MODALS = `
<div class="map-modal" id="map-pin-modal" onclick="if(event.target===this)_mapClosePinModal()">
  <div class="map-modal-box">
    <h3 class="map-modal-title" id="map-pin-modal-title">Add Pin</h3>
    <input id="map-pin-name" class="map-modal-input" placeholder="Name *" autocomplete="off">
    <textarea id="map-pin-desc" class="map-modal-textarea" placeholder="Short description (optional)" rows="2"></textarea>
    <div class="map-modal-label">Notes</div>
    <textarea id="map-pin-notes" class="map-modal-textarea" placeholder="Detailed notes, observations, links&#x2026;" rows="5"></textarea>
    <div class="map-modal-label">Thumbnail</div>
    <input id="map-pin-thumb" class="map-modal-input" type="url" placeholder="Image URL (optional; defaults to the Google place photo)" autocomplete="off">
    <div class="map-modal-label">Coordinates</div>
    <div class="map-modal-row">
      <input id="map-pin-lat" class="map-modal-input" placeholder="Latitude" type="number" step="any">
      <input id="map-pin-lng" class="map-modal-input" placeholder="Longitude" type="number" step="any">
    </div>
    <div class="map-modal-hint" id="map-pin-coords-hint"></div>
    <div class="map-modal-row">
      <label class="map-modal-field"><span class="map-modal-label">Status</span>
        <select id="map-pin-status" class="map-modal-input"><option value="">No status</option><option value="want">Want to go</option><option value="been">Been</option><option value="favorite">Favorite</option><option value="closed">Closed</option></select></label>
      <label class="map-modal-field"><span class="map-modal-label">Your rating</span>
        <select id="map-pin-rating" class="map-modal-input"><option value="">No rating</option><option value="5">5 stars</option><option value="4">4 stars</option><option value="3">3 stars</option><option value="2">2 stars</option><option value="1">1 star</option></select></label>
    </div>
    <label class="map-modal-field"><span class="map-modal-label">Date (optional, adds it to your calendar)</span>
      <input id="map-pin-event" class="map-modal-input" type="datetime-local"></label>
    <div class="map-modal-label">Groups</div>
    <div class="map-modal-tags-row" id="map-pin-tags-row"></div>
    <div class="map-pin-facts" id="map-pin-facts"></div>
    <div class="map-modal-row map-pin-place-row" id="map-pin-place-row">
      <button type="button" class="btn" onclick="_mapPlaceLink()" title="Find this pin's place on Google (one Google request)">Find on Google</button>
      <button type="button" class="btn" onclick="_mapPlaceRefresh()" title="Update hours, rating and open or closed from Google (one Google request)">Refresh from Google</button>
      <button type="button" class="btn" onclick="_mapPinHistory()">History</button>
    </div>
    <div class="map-pin-history" id="map-pin-history" hidden></div>
    <div class="map-modal-actions">
      <button class="btn" onclick="_mapClosePinModal()">Cancel</button>
      <button class="btn primary" onclick="_mapSavePin()">Save</button>
      <button class="btn map-btn-danger" id="map-pin-delete-btn" onclick="_mapDeletePin()" hidden>Delete</button>
    </div>
  </div>
</div>
<!-- Map: Add/Edit Tag Modal -->
<div class="map-modal" id="map-tag-modal" onclick="if(event.target===this)_mapCloseTagModal()">
  <div class="map-modal-box">
    <h3 class="map-modal-title" id="map-tag-modal-title">New Group</h3>
    <input id="map-tag-name" class="map-modal-input" placeholder="Group name *" autocomplete="off">
    <div class="map-tag-color-row">
      <label>Color:</label>
      <input type="color" id="map-tag-color" value="#436ee5"><!-- design-tokens: allow (input type=color needs hex) -->
      <span id="map-tag-color-preview" class="map-dim"></span>
    </div>
    <div class="map-modal-label">Category</div>
    <div class="map-modal-row">
      <select id="map-tag-category" class="map-modal-input" aria-label="Category"></select>
      <input id="map-tag-category-new" class="map-modal-input" placeholder="or a new category" autocomplete="off" aria-label="New category">
    </div>
    <div class="map-modal-hint">Categories such as Cuisine or Vibe: a filter matches any group within a category and every category at once.</div>
    <div class="map-modal-actions">
      <button class="btn" onclick="_mapCloseTagModal()">Cancel</button>
      <button class="btn primary" onclick="_mapSaveTag()">Save</button>
      <button class="btn map-btn-danger" id="map-tag-delete-btn" onclick="_mapDeleteTag()" hidden>Delete</button>
    </div>
  </div>
</div>

<!-- Map: possible duplicate pins -->
<div class="map-modal" id="map-dup-modal" onclick="if(event.target===this)_mapCloseModal('map-dup-modal')">
  <div class="map-modal-box">
    <h3 class="map-modal-title">Possible duplicates</h3>
    <div id="map-dup-list" class="map-dup-list"></div>
    <div class="map-modal-actions"><button type="button" class="btn" onclick="_mapCloseModal('map-dup-modal')">Close</button></div>
  </div>
</div>
<!-- Map: save the current filter as a list -->
<div class="map-modal" id="map-list-modal" onclick="if(event.target===this)_mapCloseModal('map-list-modal')">
  <div class="map-modal-box">
    <h3 class="map-modal-title">Save list</h3>
    <input id="map-list-name" class="map-modal-input" placeholder="List name, e.g. Coffee to try" autocomplete="off" onkeydown="if(event.key==='Enter')_mapSaveList()">
    <div class="map-modal-hint" id="map-list-summary"></div>
    <div class="map-modal-actions">
      <button type="button" class="btn primary" onclick="_mapSaveList()">Save</button>
      <button type="button" class="btn" onclick="_mapCloseModal('map-list-modal')">Cancel</button>
    </div>
  </div>
</div>
`;

_mapMount();
