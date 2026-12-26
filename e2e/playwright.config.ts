// Playwright golden-scenario harness (RR-0025, Invariants 44/45/46).
//
// Boots the RUST server against a throwaway AMUX_HOME so every run starts
// from a deterministic state — the Python gate-contract suite was green for
// weeks on ambient machine state and red the moment CI ran it clean; this
// harness builds its own world instead.
import { defineConfig, devices } from '@playwright/test';
import * as path from 'path';
import * as fs from 'fs';
import * as os from 'os';
import { spawn } from 'child_process';
import { E2E_ANTHROPIC_KEY, geminiStubPort } from './test-env';
import { reapStaleTmp } from './tmp-reap';

// A NODE THAT DROPS GOOD CONNECTIONS (2026-12-18). Node 22.24.0 destroys a new
// agent socket that already holds unread bytes (`onSocketNT` in _http_client).
// Playwright's API client hands its `localhost` sockets over when TCP connects,
// so TLS handshake bytes count as unread and `request.post` fails with "socket
// hang up" before anything reaches the server. Measured on Linux with the CI
// binary: 9 of 1,500 requests failed on 22.24.0 and 0 of 3,000 on 22.23.5.
// CI pins 22.23.5; a run on an affected Node says so here.
const [nodeMajor, nodeMinor] = process.versions.node.split('.').map(Number);
if (nodeMajor === 22 && nodeMinor >= 24 && process.env.TEST_WORKER_INDEX === undefined) {
  console.warn(`[e2e] verdict=e2e_node_drops_connections node=${process.version}: a "socket hang up" from request.* in this run can be Node's, not the server's. Use Node 22.23.5.`);
}

// CI: AMUX_E2E_PLAN names a shard plan from scripts/e2e-plan.mjs. Unset (any
// local run) means every project runs every spec, exactly as before.
const SHARD_PLAN: { current: number; total: number; projects: Record<string, string[]> } | null =
  process.env.AMUX_E2E_PLAN ? JSON.parse(fs.readFileSync(process.env.AMUX_E2E_PLAN, 'utf8')) : null;

// PULL REQUESTS ONLY: scripts/ci-affected.mjs selects the spec files a change
// can affect. AMUX_E2E_SPECS (JSON list, relative to e2e/) scopes desktop and
// mobile; AMUX_E2E_IOS_SPECS scopes ios-safari. Unset or empty means every
// spec, which is every push to main and every local run. The same variables
// reach the shard planner's --list and the e2e verdict's expected population,
// so planning, execution and the "every planned test ran" check agree on one
// selection, and the banner below names it on every run.
const parseSpecList = (v: string | undefined): string[] | null => (v && v.trim() ? JSON.parse(v) : null);
const SPEC_SELECTION: Record<string, string[] | null> = {
  desktop: parseSpecList(process.env.AMUX_E2E_SPECS),
  mobile: parseSpecList(process.env.AMUX_E2E_SPECS),
  'ios-safari': parseSpecList(process.env.AMUX_E2E_IOS_SPECS),
};
const fileMatchers = (files: string[]): RegExp[] =>
  files.map((f) => new RegExp('^' + path.join(__dirname, f).replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '$'))
    .concat(files.length ? [] : [/^$/]);

// ONE SERVER AND ONE AMUX_HOME PER PROJECT — not one shared by all of them
// (AF-46, measured 2026-08-13).
//
// Projects multiply every spec file: with three of them, settings.spec.ts runs
// three times CONCURRENTLY. That file POSTs global server state (/api/prefs,
// /api/settings/*) and then asserts the UI reflects the value IT just wrote, so
// against a shared store the three copies overwrite each other and whichever
// loses reports a product bug. Under the shared-server config the failures were
// real, repeatable in aggregate and different every run (7 tests one run, 3 the
// next); run alone against the SAME WebKit target the same file passed 27/27.
//
// The tempting reading is "WebKit is flaky" and the tempting fix is a retry or
// a skip — which would have bought green by deleting the signal. The defect is
// that the harness had no isolation boundary between projects at all, and it
// would have come back the moment anyone added a fourth project or a fourth
// state-mutating spec. A port and a home each is the boundary; adding a target
// below now costs nothing and races nothing.
// The ports are fixed, and every lane on one machine runs this suite against
// the same three. A second concurrent run fails "is already used", or worse,
// a test reaches the other lane's server. AMUX_E2E_PORT_OFFSET moves all
// three (e.g. 1000 -> 19823/19833/19843).
const PORT_OFFSET = Number(process.env.AMUX_E2E_PORT_OFFSET || 0) || 0;
const TARGETS = [
  { name: 'desktop', port: 18823 + PORT_OFFSET, use: { viewport: { width: 1280, height: 800 } } },
  // Mobile is a first-class target (amux is mobile-first): 375px must
  // render without overflow.
  { name: 'mobile', port: 18833 + PORT_OFFSET, use: { viewport: { width: 375, height: 667 } } },
  // iOS SAFARI IS ITS OWN TARGET, not a viewport (AMUX tab-customizer, 2026-08-13).
  // A bottom-sheet fix passed desktop+mobile Chromium at 375px while the owner still
  // could not see the menu on his phone — Chromium at a phone WIDTH is not Safari
  // on a phone. WebKit differs on exactly what this UI depends on: position:fixed
  // inside a transformed ancestor, env(safe-area-inset-*), and dvh/vh behaviour.
  //
  // It runs the WHOLE suite. It briefly did not: a `testMatch` narrowed it to
  // four layout specs because the cross-project races above were misread as
  // iOS-specific reds. That scoping was honest about what it covered and still
  // wrong in effect — a new mobile spec would silently never reach iOS, which
  // is the one target that motivated the project. Isolation removed the reason
  // for it, so the list is gone; do not reintroduce one to quiet a red.
  { name: 'ios-safari', port: 18843 + PORT_OFFSET, use: { ...devices['iPhone 15'] } },
];

// The broad suite exercises dashboard/runtime behaviour, not a real Anthropic
// credential. A clean CI home has no key, which makes the product correctly
// show the self-hosted setup banner. On narrow viewports that banner covers the
// terminal toolbar, so one missing external prerequisite turns every later
// click test into a 30s pointer-interception timeout. `/api/identity`
// intentionally ignores process-injected keys, so seed an obviously non-secret
// value in each isolated project's durable server.env: the exact configuration
// surface the product checks, so specs run in the configured-install state
// they actually assume.

// One temp home per TARGET, created eagerly so each server and its tests agree.
// Reap what earlier (usually interrupted) runs left behind before minting more
// — see e2e/tmp-reap.ts. First real run on this box took 5,079 dirs / 2.58 GB.
//
// BOTH ROOTS on macOS. `os.tmpdir()` is the per-user `/var/folders/.../T`, but
// a run whose TMPDIR was forced to `/tmp` (the lifecycle harness does exactly
// that, because the long per-user path overflows the Unix socket limit) leaves
// its homes in `/private/tmp` instead, where a reaper watching only
// `os.tmpdir()` never sees them. Measured: 5,079 in one root and 349 in the
// other, from the same prefix.
for (const root of new Set([os.tmpdir(), ...(process.platform === 'darwin' ? ['/tmp'] : [])])) {
  reapStaleTmp(root, 'amux-e2e-');
}
// Playwright loads this file again in every worker process, and a second
// mkdtemp there named a home no server uses. The runner makes the homes once
// and hands them to its workers in AMUX_E2E_HOMES, which they inherit.
const inheritedHomes = !!process.env.AMUX_E2E_HOMES;
const homes: Record<string, string> = inheritedHomes
  ? JSON.parse(process.env.AMUX_E2E_HOMES)
  : Object.fromEntries(
    TARGETS.map((t) => [t.name, fs.mkdtempSync(path.join(os.tmpdir(), `amux-e2e-${t.name}-`))]),
  );
process.env.AMUX_E2E_HOMES = JSON.stringify(homes);
// The homes go when this run ends, however it ends: a process of its own waits for that
// (scripts/gate-leftovers.py). AMUX_E2E_KEEP=1 keeps them to read afterwards.
if (!inheritedHomes && process.env.AMUX_E2E_KEEP !== '1') {
  const names = Object.values(homes).flatMap((h) => [path.basename(h), `${path.basename(h)}-user`]);
  const keeper = spawn('python3', [path.join(__dirname, '..', 'scripts', 'gate-leftovers.py'), 'run', String(process.pid), ...names], { detached: true, stdio: 'ignore' });
  keeper.on('error', (e) => console.log(`[e2e] this run's temp homes will be left behind: ${e.message} (verdict=gate_leftovers_not_started)`));
  keeper.unref();
}
// Seeded once, by the runner: a worker rewriting server.env would undo what a
// running spec wrote there.
for (const home of inheritedHomes ? [] : Object.values(homes)) {
  fs.writeFileSync(
    path.join(home, 'server.env'),
    `ANTHROPIC_API_KEY=${E2E_ANTHROPIC_KEY}\n`,
    { mode: 0o600 },
  );
  // Each server's scratchpad lives in its own temp home. The default,
  // ~/Vault/Scratchpad under the REAL $HOME, collected 150 test notes in the
  // owner's folder before this (2026-10-18). e2e/scratchpad-dir.ts refuses
  // to run a scratchpad test against the real folder.
  fs.mkdirSync(path.join(home, 'scratchpad'), { recursive: true });
  fs.writeFileSync(path.join(home, 'scratchpad.json'), JSON.stringify({ retain_days: 0, dir: path.join(home, 'scratchpad') }));
}
console.log(
  '[e2e] provider prerequisite: seeded each isolated server.env with a non-secret test key; ' +
    'missing-key setup UI is outside this broad suite.',
);

// SAY OUT LOUD WHAT EACH TARGET ACTUALLY COVERS, every run.
//
// The failure this exists to catch is not a red test — it is a GREEN one that
// covered less than its name promised. ios-safari carried a `testMatch` listing
// four spec files, so "ios-safari ✓" meant four files while reading, to anyone
// scanning CI, like iOS was covered. Nothing in the output distinguished those
// two states, and the narrowing was invisible in exactly the place people look.
//
// So a scoped target now announces itself on every run and names the count. A
// future narrowing cannot be silent, which is the property that was missing —
// not a rule telling the next person to remember (CLAUDE.md: a fix owes a
// signal, or the next instance is just as invisible as this one was).
// WHICH TARGETS THIS INVOCATION ACTUALLY RUNS (AMUX-3605).
//
// The loop below described the CONFIG, not the RUN, so `--project=desktop`
// printed "target ios-safari: full suite" while running zero iOS tests. That is
// the same defect this banner was written to catch, one level up: a line that
// reads as coverage on a run that had none. Measured on this file: a
// `--project=ios-safari` run announced all three targets.
//
// Read off process.argv because Playwright applies --project AFTER evaluating
// this file, so the config object cannot know. Both spellings, since
// `--project=x` and `--project x` are equally common.
const selected: string[] = (() => {
  const out: string[] = [];
  const argv = process.argv;
  for (let i = 0; i < argv.length; i++) {
    if (argv[i].startsWith('--project=')) out.push(argv[i].slice('--project='.length));
    else if (argv[i] === '--project' && argv[i + 1]) out.push(argv[i + 1]);
  }
  return out;
})();

for (const t of TARGETS) {
  const scoped = (t as { testMatch?: unknown }).testMatch;
  const prSelection = SPEC_SELECTION[t.name];
  const running = selected.length === 0 || selected.includes(t.name);
  const what = scoped
    ? `SCOPED to ${String(scoped)} — it does NOT run the full suite`
    : prSelection
      ? `SCOPED by the PR selection (scripts/ci-affected.mjs) to ${prSelection.length} spec file(s); it does NOT run the full suite, which runs on every push to main`
      : 'full suite';
  console.log(
    running
      ? `[e2e] target ${t.name}: ${what}.`
      : `[e2e] target ${t.name}: NOT RUN by this invocation (--project=${selected.join(',')}) — ${what} when it does run.`,
  );
}
if (selected.length && !selected.includes('ios-safari')) {
  // Named explicitly because ios-safari is the target that exists to catch what
  // the other two structurally cannot: a bottom-sheet fix passed desktop+mobile
  // Chromium at 375px while the menu was still invisible on a real phone.
  // Omitting it is legitimate for a quick loop and must not be silent.
  console.log(
    '[e2e] NOTE: ios-safari is omitted from this run. It is the only WebKit target, and ' +
      'Chromium at a phone width is not Safari on a phone — a green run here says nothing ' +
      'about position:fixed in a transformed ancestor, env(safe-area-inset-*), or dvh.',
  );
}

// WHAT THE MACHINE WAS DOING, on every run (AMUX-3605 + AMUX-3646).
//
// AMUX-3605 reported `browserType.launch: Timeout 180000ms exceeded` for
// ios-safari on every dev-machine run. It does not reproduce: WebKit launches
// here in 451ms, and playwright 1.62.1 wants webkit-2336 which is installed, so
// the card's own revision hypothesis is dead. The cause is unknown and the
// reason it is unknown is that a launch timeout records nothing about the host.
//
// This box compiles and tests amux continuously — 28 cores routinely carrying a
// load average in the thirties (AMUX-3646) — and a 180s launch budget is not
// obviously safe under that. Stated as a candidate, not a conclusion: printing
// the number every run is what makes the NEXT report decidable instead of
// another round of hypotheses.
console.log(
  `[e2e] host: load ${os.loadavg().map((n) => n.toFixed(2)).join(' / ')} on ${os.cpus().length} cores. ` +
    'If a browser launch times out, this line is the first thing to check.',
);

// Every project's pages start with the walkthrough and the Cloud offer off,
// including specs that import test from @playwright/test rather than
// ./fixtures. A project whose storageState lost either key fails here, at
// config load, rather than as a phone-width test that finds the server-wide
// offer already spent (AF-1327).
function checkSeeded<P extends { name: string; use?: { storageState?: unknown } }>(p: P): P {
  const st = p.use?.storageState as { origins?: { localStorage?: { name: string }[] }[] } | undefined;
  const keys = new Set((st?.origins || []).flatMap(o => (o.localStorage || []).map(e => e.name)));
  const missing = ['amux_walkthrough_done', 'amux_cloud_offer'].filter(k => !keys.has(k));
  if (missing.length) throw new Error(`e2e project ${p.name} has no storageState seed for ${missing.join(', ')}`);
  return p;
}

const config = defineConfig({
  testDir: '.',
  globalTeardown: path.join(__dirname, 'global-teardown.ts'),
  reporter: process.env.AMUX_E2E_EVIDENCE_DIR
    ? [['line'], ['./ci-evidence-reporter.mjs']] : undefined,
  // Real providers and peer coordination require the dedicated lifecycle lab.
  // *.test.mjs are node:test suites. Playwright's default match loaded them,
  // printed their `not ok` lines and counted nothing, so three of them were
  // red for a week inside green shards. They run as their own gated step
  // ("Dashboard client unit tests" in rust.yml).
  // e2e/intent has its own config (intent.config.ts: stand-in model, seeded household).
  testIgnore: ['**/lifecycle/live-*.spec.ts', '**/*.test.mjs', '**/intent/**'],
  // A LOADED HOST IS NOT A BROKEN PAGE. The land gate's machine runs eight lands at
  // once, and on 2026-12-26 between 3 and 16 tests of unrelated features failed in
  // each land there, nearly all on the 30 s test budget or the 5 s default of one
  // expect(), a different set each time; three lands of one lane were refused by
  // them. Larger budgets cost a passing test nothing and hide no wrong answer: the
  // assertion still runs and still fails (AMUX-4983 below, which gave ios-safari 90 s).
  timeout: 90_000,
  expect: { timeout: 20_000 },
  retries: 0,
  use: {
    // AMUX-4984. A failure used to leave NOTHING but its error string, so an
    // unexplained red could only be reasoned about. Two of them this week were
    // diagnosed by re-deriving the code path and one of those derivations was
    // WRONG — a probe built from it failed to reproduce the failure it was
    // supposed to explain.
    //
    // rust.yml already has a step named "Upload traces" pointing at
    // test-results/. It was uploading nothing of the sort, because nothing
    // here ever produced a trace. The step promised an artifact the config
    // could not give it.
    //
    // Screenshot is global: it costs nothing on a passing run, since it is
    // only taken when a test fails.
    screenshot: 'only-on-failure',
    ignoreHTTPSErrors: true, // self-signed cert is the product behavior
    // SERVICE WORKERS OFF BY DEFAULT — opt-OUT, not opt-in (AMUX-3057 class).
    //
    // sw.js reloads the page on `controllerchange` the moment a freshly
    // registered worker claims the client, which on the clean profile each
    // project gets lands mid-`page.evaluate` and throws "Execution context was
    // destroyed, most likely because of a navigation". It also swallows
    // page.route stubs, since a request passing through the worker's fetch
    // handler is invisible to them.
    //
    // This was fixed three times per-spec (tab-customizer, system-jobs,
    // peek-tab-menu-anchor) and then omitted from the next three specs I wrote,
    // which is how it reached CI. A per-file convention that must be REMEMBERED
    // is the thing that failed; the default has to carry it. sw-offline-notice.spec.ts
    // — the one spec that actually tests the worker — opts back in with
    // test.use({ serviceWorkers: 'allow' }).
    serviceWorkers: 'block',
  },
  projects: TARGETS.map((t) => ({
    // A duration-balanced shard plan (scripts/e2e-plan.mjs) gives each project
    // the exact files this shard runs; a project with none matches nothing.
    // The plan is computed from a --list taken under the same PR selection,
    // so when both are present the plan is already inside the selection.
    ...(SHARD_PLAN
      ? { testMatch: fileMatchers(SHARD_PLAN.projects[t.name] || []) }
      : SPEC_SELECTION[t.name]
        ? { testMatch: fileMatchers(SPEC_SELECTION[t.name] as string[]) }
        : {}),
    name: t.name,
    // The project's throwaway AMUX_HOME, for a spec that puts a fixture file
    // where its server reads it (email-approval-scope.spec.ts).
    metadata: { home: homes[t.name] },
    use: {
      ...t.use,
      baseURL: `https://localhost:${t.port}`,
      // Full trace for ios-safari only. `retain-on-failure` records every test
      // and discards the passes, so it is the one setting here with a real
      // per-test cost, scoped to where the failures actually are (4 of the 5
      // specs AMUX-4967 catalogued were ios-safari). Widening it to the others
      // is a one-line change if a desktop failure ever needs it.
      ...(t.name === 'ios-safari' ? { trace: 'retain-on-failure' as const } : {}),
      // NO SOUND FROM A TEST BROWSER (owner, 2026-12-17: "what are these deep
      // beep sounds i hear from my mac speakers"). converse.spec.ts fakes a
      // call's remote voice with a 220 Hz tone, and the dashboard plays call
      // audio as it should, so every run hummed through the owner's speakers,
      // several times a day from land gates. Chromium is muted at launch, which
      // leaves every element's `muted` as the app set it (converse.spec checks
      // it); WebKit has no such flag, so fixtures.ts zeroes media volume there.
      // AMUX_E2E_AUDIO=1 lets a person hear a run on purpose.
      ...(t.name !== 'ios-safari' && process.env.AMUX_E2E_AUDIO !== '1'
        ? { launchOptions: { args: ['--mute-audio'] } } : {}),
      // WALKTHROUGH OFF BY DEFAULT — opt-OUT, like serviceWorkers above and for
      // the same reason (AMUX-4986/4987). `_wtMaybeStart` opens it 1500ms after
      // load when `sessions.length === 0`, which is the NORMAL state of every CI
      // project's isolated server, and `#wt-tooltip` then eats the click until
      // the budget is gone. 38 of 75 specs do not set this key themselves.
      // A spec that TESTS the walkthrough clears the key in its own
      // addInitScript.
      storageState: {
        cookies: [],
        origins: [{
          origin: `https://localhost:${t.port}`,
          // amux_cloud_offer: the self-hosted Cloud offer stays off too (fixtures.ts).
          // ios-safari once started empty here (measured 2026-10-23, read then as
          // "WebKit ignores this localStorage"). The cause was its project override
          // below replacing this whole `use`; WebKit applies the seed (AF-1327,
          // run 44894280415: a raw @playwright/test page on ios-safari spent the
          // phone trigger under cloud-offer.spec.ts). checkSeeded() below fails
          // the config if a project loses it again.
          // amux_peek_tabs_row: most specs drive a worker by its own tab row, which the
          // side tree otherwise replaces; page-system.spec.ts clears it to test that.
          localStorage: [{ name: 'amux_walkthrough_done', value: '1' }, { name: 'amux_cloud_offer', value: '{"dismissed":1}' }, { name: 'amux_peek_tabs_row', value: 'show' }],
        }],
      },
    },
    // AMUX-4983. ios-safari alone gets a larger budget, because the thing it
    // spends it on is not the test.
    //
    // Measured 2026-09-23: with the server up and webkit warm, the test that
    // failed CI runs in 2.4-2.6s, five times out of five (--repeat-each=5,
    // one server start). The failure is never an assertion — it is
    // "Test timeout of 30000ms exceeded while setting up \"page\"", i.e. the
    // 30s TEST budget consumed by a COLD page/browser launch before any test
    // code runs. Reproduced 1 in 3 locally on identical bytes.
    //
    // So the margin here is enormous rather than generous: a warm run uses 3%
    // of 90s. It cannot hide a slow test; it only stops a cold launch from
    // being charged to the first test that happens to draw it. That matters
    // beyond this spec — a setup timeout lands on whichever test went first,
    // so the spec NAME in such a failure is noise, which is how AMUX-4967
    // ended up cataloguing five unrelated "flaky specs" and was discarded.
    //
    // retries stays 0 on purpose. A retry would also paper over this, and
    // would additionally hide a genuinely failing assertion; a bigger budget
    // cannot, because the assertion still runs and still fails.
    //
    // This is the cheapest of the three options on the card. If it recurs,
    // the next step is instrumenting the launch itself — the config already
    // prints host load every run for exactly that reason (AMUX-3605/3646,
    // load averages in the thirties on 28 cores).
    // Every project has that budget now (`timeout` above).
  })).map(checkSeeded),
  // Only the servers this run uses: `--project=desktop` started all three.
  webServer: TARGETS.filter((t) => !selected.length || selected.includes(t.name)).map((t) => ({
    // Builds from COMMITTED HEAD, not this shared working tree — a peer
    // mid-edit used to fail runs with a Rust error against JS-only changes,
    // and a red run caused by a stranger's half-saved file is
    // indistinguishable from one caused by your own patch (AMUX-2924).
    // Uncommitted rust changes are announced by name every run;
    // AMUX_E2E_WORKING_TREE=1 opts back in to testing the tree.
    command: `bash ${path.join(__dirname, 'serve-head.sh')}`,
    url: `https://localhost:${t.port}/health`,
    ignoreHTTPSErrors: true,
    reuseExistingServer: false,
    // PIPE, not the default 'ignore'. serve-head.sh prints which uncommitted
    // rust changes are NOT under test, and that notice is the only thing
    // standing between "builds from HEAD" and a developer silently testing
    // code they did not write. A warning nobody can see is not a warning —
    // the default would have swallowed it whole (AMUX-2924).
    stdout: 'pipe',
    stderr: 'pipe',
    // 10 min, not 3: the HEAD-worktree build now uses its OWN target dir
    // (AMUX-2961 — sharing the fleet's dir let worktree dep-info poison repo
    // builds into silent no-ops), so its FIRST local build is fully cold.
    // Later runs are cached; CI skips the worktree entirely via
    // AMUX_E2E_WORKING_TREE=1.
    timeout: 600_000,
    env: {
      AMUX_HOME: homes[t.name],
      AMUX_RS_PORT: String(t.port),
      // A closed port: no spec may download a model, and background-ops.spec.ts needs one that fails.
      AMUX_OLLAMA_URL: 'http://127.0.0.1:9',
      // The broad suite tests the fleet screen. A fresh server would open a new
      // person's intent Home instead; that has its own set (e2e/intent).
      AMUX_HOME_DEFAULT: 'fleet',
      // A browser test necessarily connects over loopback, which the server
      // deliberately auth-bypasses (Python parity). Without this, every
      // "rejects a bad token" assertion is a check that cannot pass — it was
      // read as an auth regression on 2026-08-09 when the code was correct.
      AMUX_RS_NO_LOOPBACK_BYPASS: '1',
      // Saving a skill writes <CLAUDE_CONFIG_DIR>/commands/<name>.md (AA-40).
      // Without this the e2e server would write into the developer's real
      // ~/.claude/commands, because the server runs with the real $HOME.
      CLAUDE_CONFIG_DIR: path.join(homes[t.name], 'claude-config'),
      // The vault's master key goes to a 0600 file in the throwaway home, never
      // into the developer's login Keychain (vault_secrets.rs keystore_is_file).
      AMUX_VAULT_KEYSTORE: 'file',
      // Every Gemini call (Dictate, Recordings) goes to a local stub port, never
      // the real billed API; a spec that needs an answer listens there
      // (e2e/transcription-settings.spec.ts). Nothing listening is a failure.
      AMUX_GEMINI_BASE: `http://127.0.0.1:${geminiStubPort(t.port)}`,
      // The other speech-to-text providers (api/stt.rs) go to the same stub
      // port, so a fallback from Gemini never reaches a billed API either.
      AMUX_OPENAI_BASE: `http://127.0.0.1:${geminiStubPort(t.port)}/v1`,
      AMUX_ELEVENLABS_BASE: `http://127.0.0.1:${geminiStubPort(t.port)}`,
      // An app's own port (static_files/app_ports.rs) comes from the gap
      // between this target and the next (10 apart). The default, the 32 after
      // the apps port, runs into the next target's server.
      AMUX_APP_PORTS: `${t.port + 2}-${t.port + 9}`,
      // The CRM's address check asks DNS for a recipient's mail server before
      // a first cold email (api/crm_close.rs). Specs use made-up domains, so
      // the lookup is off here and the check reports measured: false.
      AMUX_CRM_MX_CHECK: '0',
      // A chat turn (the Chat tab, a chat worker) runs this fake provider, so a
      // spec can watch a real streamed reply without a model or an account.
      AMUX_CHAT_CLAUDE_BIN: path.join(__dirname, 'fixtures/fake-claude-stream.py'),
      // A busy test host must not refuse a spec's Start for memory.
      AMUX_START_MEM_GATE: '0',
    },
  })),
});
// For a test that starts a server of its own (e2e/own-server.ts); workers inherit it.
const first = [config.webServer].flat()[0];
if (first && !process.env.AMUX_E2E_SERVER_ENV) process.env.AMUX_E2E_SERVER_ENV = JSON.stringify(first.env);
export default config;
