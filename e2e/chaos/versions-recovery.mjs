#!/usr/bin/env node
// Universal versioning, recovery (docs/design/universal-versioning.md): saves
// interrupted by a real SIGKILL leave a history whose every listed version
// still reads back; a blob a killed writer left with no row is swept; a row
// whose blob went missing is named on invariants and healed by the same bytes.
// The exact blob/row boundary is killed in api::versions::tests
// (sigkill_between_blob_and_row_leaves_an_orphan_the_sweep_removes).
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';
import { startAmux, waitFor } from './harness.mjs';
const checks = [];
const check = (name, ok, detail) => { checks.push({ name, ok: !!ok, detail }); if (!ok) throw new Error(name + ': ' + JSON.stringify(detail)); };
const amux = await startAmux({ binary: process.env.AMUX_CHAOS_BINARY,
  env: { AMUX_ISOLATED: '0', AMUX_VERSIONS_ORPHAN_GRACE_S: '0' } });
const objects = () => path.join(amux.home, 'objects');
const blob = sha => path.join(objects(), sha.slice(0, 2), sha + '.gz');
const versions = async f => (await amux.req('GET', '/api/versions?path=' + encodeURIComponent(f))).body;
const invariant = async () => {
  const r = await amux.req('GET', '/api/health/invariants?id=versions.rows_have_blobs', undefined, 60000);
  return (r.body?.results || [])[0] || { status: r.status, body: r.body };
};
const swept = () => [...fs.readFileSync(amux.serverLog, 'utf8').matchAll(/verdict="version_orphans_swept"/g)].length;
try {
  const f = path.join(amux.root, 'plan.md');
  fs.writeFileSync(f, 'v0\n');
  check('first save', (await amux.req('PUT', '/api/file', { path: f, content: 'v1\n' })).status === 200);

  // Saves in flight when the server is SIGKILLed.
  const flight = Array.from({ length: 12 }, (_, i) => amux.req('PUT', '/api/file', { path: f, content: `burst ${i}\n` }, 5000).catch(e => ({ error: String(e) })));
  await new Promise(r => setTimeout(r, 40));
  await amux.down();
  await Promise.all(flight);
  await amux.up();

  const v = await versions(f);
  check('history answers after the kill', v && v.measured === true && v.versions.length >= 2, v);
  for (const row of v.versions.filter(x => x.stored)) {
    const c = await amux.req('GET', `/api/versions/content?path=${encodeURIComponent(f)}&id=${row.id}`);
    check(`version ${row.seq} reads back`, c.status === 200, { status: c.status, row });
  }
  check('no listed version lost its blob', (await invariant()).status === 'pass', await invariant());

  // A blob a writer killed before its row (and a stale temp) is swept.
  const orphanSha = 'f'.repeat(64);
  fs.mkdirSync(path.dirname(blob(orphanSha)), { recursive: true });
  fs.writeFileSync(blob(orphanSha), zlib.gzipSync('never indexed'));
  const tmp = blob(orphanSha).replace('.gz', '.tmp-1-1');
  fs.writeFileSync(tmp, 'half');
  const before = swept();
  const run = await amux.req('POST', '/api/system-jobs/versions-sweep/run', {});
  check('sweep job runs on demand', run.status >= 200 && run.status < 300, run);
  await waitFor('sweep logged', async () => swept() > before, 30000);
  check('the orphan blob is gone', !fs.existsSync(blob(orphanSha)));
  check('the stale temp is gone', !fs.existsSync(tmp));
  // A fresh save, so the newest version is the file's current bytes.
  check('final save', (await amux.req('PUT', '/api/file', { path: f, content: 'final\n' })).status === 200);
  const newest = (await versions(f)).versions.find(x => x.stored && !x.deleted);
  check('a named blob survives the sweep', fs.existsSync(blob(newest.sha256)), newest);

  // A row whose blob vanished is named, then healed by saving the same bytes.
  fs.rmSync(blob(newest.sha256));
  const gone = await invariant();
  check('a missing blob fails the invariant', gone.status === 'fail' && gone.evidence?.missing === 1, gone);
  const current = fs.readFileSync(f, 'utf8');
  check('same-bytes save accepted', (await amux.req('PUT', '/api/file', { path: f, content: current })).status === 200);
  await waitFor('blob healed', async () => fs.existsSync(blob(newest.sha256)), 15000);
  check('the invariant passes again', (await invariant()).status === 'pass', await invariant());
} catch (e) { checks.push({ name: 'scenario completed', ok: false, detail: String(e.stack || e) }); console.error(fs.readFileSync(amux.serverLog, 'utf8').slice(-6000)); }
finally { await amux.stop(); }
const receipt = { measured: checks.length > 0, n_considered: checks.length, failed: checks.filter(c => !c.ok).length, artifacts: amux.root, checks };
console.log(JSON.stringify(receipt, null, 2)); process.exit(receipt.failed ? 1 : 0);
