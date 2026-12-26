/**
 * The platform lifecycle test's scoring (docs/design/platform-plan.md, "one repair shop").
 *
 * A step passes when every check in it passes. A check that needs a route the server does not have
 * is "not built", read from the server's own route table, so a feature that exists and is broken can
 * only come out as "fail". Not built never counts as a pass.
 */
import type { APIRequestContext } from '@playwright/test';

export type Verdict = 'pass' | 'fail' | 'not built';
export type Check = { name: string; needs?: string[]; run?: () => Promise<void> };
export type Step = { n: number; title: string; journey?: number; checks: Check[] };
export type Result = { n: number; title: string; journey?: number; verdict: Verdict; ms: number; checks: { name: string; verdict: Verdict; why?: string }[] };

export async function routeTable(request: APIRequestContext, headers: Record<string, string>): Promise<Set<string>> {
  const r = await request.get('/api/debug/routes', { headers });
  const body = await r.json();
  const rows: any[] = body.routes || [];
  if (!body.measured || rows.length < 100) throw new Error(`the route table was not read: ${r.status()} ${JSON.stringify(body).slice(0, 200)}`);
  return new Set(rows.flatMap((x) => (x.methods || []).map((m: string) => `${m} ${x.path}`)));
}

export async function runStep(step: Step, have: Set<string>): Promise<Result> {
  const t = Date.now();
  const checks: Result['checks'] = [];
  for (const c of step.checks) {
    const missing = (c.needs || []).filter((n) => !have.has(n) && !have.has(n.replace(/^\S+/, '*')));
    if (missing.length) { checks.push({ name: c.name, verdict: 'not built', why: missing.join(', ') }); continue; }
    // A route arrived and nobody wrote its check: that is a hole in this test, so it is red.
    if (!c.run) { checks.push({ name: c.name, verdict: 'fail', why: 'its route exists now; write this check' }); continue; }
    try { await c.run(); checks.push({ name: c.name, verdict: 'pass' }); }
    catch (e: any) { checks.push({ name: c.name, verdict: 'fail', why: String(e?.message || e).replace(/\u001b\[[0-9;]*m/g, '').slice(0, 600) }); }
  }
  const verdict: Verdict = checks.some((c) => c.verdict === 'fail') ? 'fail' : checks.some((c) => c.verdict === 'not built') ? 'not built' : 'pass';
  return { n: step.n, title: step.title, journey: step.journey, verdict, ms: Date.now() - t, checks };
}

const esc = (s: string) => s.replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]!));

export function page(results: Result[], commit: string): string {
  const passed = results.filter((r) => r.verdict === 'pass').length;
  const all = results.flatMap((r) => r.checks);
  return `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Platform lifecycle: ${passed} of ${results.length}</title>
<style>body{font:15px/1.5 system-ui;max-width:860px;margin:32px auto;padding:0 16px;color-scheme:light dark}section{border-top:1px solid #8884;padding:12px 0}h2{font-size:16px;margin:0}
b{display:inline-block;min-width:72px}.pass{color:#1a8f4c}.fail{color:#d33}.not{color:#888}small{color:#888;overflow-wrap:anywhere}</style>
<h1>${passed} of ${results.length} steps pass</h1><p>${all.filter((c) => c.verdict === 'pass').length} of ${all.length} checks pass. Server ${esc(commit)}.</p>
${results.map((r) => `<section><h2><b class="${r.verdict.split(' ')[0]}">${r.verdict}</b> ${r.n}. ${esc(r.title)}</h2>${r.checks.map((c) =>
    `<div><b class="${c.verdict.split(' ')[0]}">${c.verdict}</b> ${esc(c.name)}${c.why ? `<br><small>${esc(c.why)}</small>` : ''}</div>`).join('')}<small>${r.ms} ms</small></section>`).join('\n')}`;
}
