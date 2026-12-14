// Build crates/amux-dashboard/static/vendor/yjs.js: the Yjs CRDT for the
// browser, served by amux itself (offline-first, no CDN). The server side of
// the same documents is yrs (crates/amux-server/src/api/rt_y.rs); both speak
// Yjs update format v1. Loaded lazily by app.js (_yLib) the first time a
// feature joins a Yjs room. Exposes window.Y.
//
// Installs into a private temp dir (never the shared node_modules) and bundles
// with esbuild into one IIFE. Usage: node scripts/build-yjs.mjs
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { build } from 'esbuild';

const PKGS = { yjs: '13.6.27' };
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'amux-yjs-'));
fs.writeFileSync(path.join(tmp, 'package.json'), JSON.stringify({ private: true, dependencies: PKGS }));
execFileSync('npm', ['install', '--silent', '--no-audit', '--no-fund'], { cwd: tmp, stdio: 'inherit' });
const entry = path.join(tmp, 'entry.mjs');
fs.writeFileSync(entry, `import * as Y from 'yjs';\nwindow.Y = Y;\n`);
const out = new URL('../crates/amux-dashboard/static/vendor/yjs.js', import.meta.url).pathname;
await build({ entryPoints: [entry], bundle: true, format: 'iife', minify: true, target: 'es2020',
  outfile: out, nodePaths: [path.join(tmp, 'node_modules')], absWorkingDir: tmp,
  banner: { js: `/* amux vendor bundle: ${Object.entries(PKGS).map(([k, v]) => k + '@' + v).join(' ')} (scripts/build-yjs.mjs) */` } });
console.log('wrote', out, fs.statSync(out).size, 'bytes');
