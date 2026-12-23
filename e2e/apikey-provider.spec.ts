// The first-run window's "or use an API key" box saves the key under its provider's name
// (MSG-157920: amux Cloud customers bring their own AI). It used to save every key as
// ANTHROPIC_API_KEY, so an OpenAI or Gemini key, which the cloud welcome email says works,
// went where no Codex or Gemini worker reads it while the toast said "ready".
//
// Real: the window, the save, server.env and its masked read-back. The keys are fake and kept
// short of a real key's length, so the secret scanner does not take them for real ones.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';
import { E2E_ANTHROPIC_KEY } from './test-env';

test.describe.configure({ mode: 'serial' });

const KEYS = [
  { key: 'sk-ant-e2e-fake-0001', env: 'ANTHROPIC_API_KEY', label: 'Anthropic' },
  { key: 'sk-e2e-fake-openai-0001', env: 'OPENAI_API_KEY', label: 'OpenAI' },
  { key: 'AIza-e2e-fake-0001', env: 'GEMINI_API_KEY', label: 'Gemini' },
];

async function auth(page: Page) {
  await page.waitForFunction(() => typeof (window as any)._AMUX_AUTH_TOKEN === 'string');
  const t = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  return t ? { Authorization: `Bearer ${t}` } : {};
}

async function openWindow(page: Page) {
  await page.evaluate(() => { (document.getElementById('apikey-setup-modal') as HTMLElement).style.display = 'flex'; });
  await expect(page.locator('#apikey-setup-input')).toBeVisible();
}

test('a pasted API key is saved under its own provider, and an unknown one is refused', async ({ page, request }, info) => {
  test.setTimeout(120_000);   // four saves and read-backs; a loaded gate host took over 30s
  await page.goto('/');
  const headers = await auth(page);
  const clear = Object.fromEntries(KEYS.map(k => [k.env, '']));
  await request.patch('/api/settings/env', { headers, data: clear });
  try {
    for (const k of KEYS) {
      await openWindow(page);
      await page.fill('#apikey-setup-input', k.key);
      await page.click('#apikey-setup-btn');
      await expect(page.locator('#apikey-setup-modal')).toBeHidden();
      await expect(page.getByText(`${k.label} API key saved. Workers can use it now.`)).toBeVisible();
      const env = await (await request.get('/api/settings/env', { headers })).json();
      expect(env[k.env], `${k.env} is set`).toMatch(/\*+.{4}$|^set$/);
      expect(env[k.env]).not.toContain(k.key);   // masked, never the value
      for (const other of KEYS.filter(o => o.env !== k.env && KEYS.indexOf(o) > KEYS.indexOf(k)))
        expect(env[other.env], `${other.env} untouched by the ${k.label} key`).toBe('');
    }
    await openWindow(page);
    await page.fill('#apikey-setup-input', 'gsk_e2eSomeOtherProviderKey0123');
    await page.click('#apikey-setup-btn');
    await expect(page.locator('#apikey-setup-err')).toHaveText(/Anthropic \(sk-ant-…\), OpenAI \(sk-…\) or Gemini \(AIza…\)/);
    await expect(page.locator('#apikey-setup-modal')).toBeVisible();
  } finally {
    // The project's server starts with a stand-in Anthropic key, and every later spec counts
    // on it: left cleared, the MDAI runs looked for a `claude` CLI the runner does not have
    // (nightly 51272568569).
    await cleanup('put the keys back as the suite starts', () => request.patch('/api/settings/env', { headers,
      data: { ...clear, ANTHROPIC_API_KEY: E2E_ANTHROPIC_KEY } }), info);
  }
});
