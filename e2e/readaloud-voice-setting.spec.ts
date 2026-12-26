// The default read-aloud voice is a setting (owner, 2026-12-23: "allow me to
// configure the default voice in settings"). Settings > Connect > Read aloud
// saves the server pref `tts_voice`; every read aloud sends it as voice_id, and
// "Server default" sends none. /api/tts and its voice list are stubbed so
// nothing is synthesized or billed.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

const VOICES = { voices: [
  { voice_id: 'AAAAAAAAAAAAAAAAAAA1', name: 'Steady', category: 'premade' },
  { voice_id: 'BBBBBBBBBBBBBBBBBBB2', name: 'Warm', category: 'premade' },
] };

test('the voice picked in Settings is the one read aloud asks for, on reload too', async ({ page }) => {
  const sent: any[] = [];
  await page.route('**/api/tts/voices', r => r.fulfill({ json: VOICES }));
  await page.route('**/api/tts', async r => {
    if (r.request().method() !== 'POST') return r.continue();
    sent.push(JSON.parse(r.request().postData() || '{}'));
    await r.fulfill({ json: { error: 'stubbed: no audio in this test' } });
  });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const reset = () => page.evaluate(() => fetch('/api/prefs', { method: 'POST',
    headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ key: 'tts_voice', value: '' }) }));
  await reset();

  try {
    await page.evaluate(() => { (window as any).toggleSettings(); (window as any)._settingsTab('integrations'); });
    const sel = page.locator('#readaloud-voice');
    await expect(sel.locator('option')).toHaveCount(3);
    await expect(sel).toHaveValue('');
    await sel.selectOption('BBBBBBBBBBBBBBBBBBB2');
    await expect.poll(() => page.evaluate(async () =>
      (await (await fetch('/api/prefs?key=tts_voice')).json()).value)).toBe('BBBBBBBBBBBBBBBBBBB2');

    // A fresh page reads the pref, shows it, and read aloud sends it. Settings puts its
    // address on the page a moment after it opens.
    await expect.poll(() => page.evaluate(() => location.hash)).toBe('#settings=integrations');
    await page.reload();
    await page.evaluate(() => (window as any)._ttsSpeak('hello there'));
    await expect.poll(() => sent.length).toBe(1);
    expect(sent[0].voice_id).toBe('BBBBBBBBBBBBBBBBBBB2');
    // Settings is a place with an address, so the reload is back on this pane.
    await expect(page.locator('#readaloud-voice')).toBeVisible();
    await expect(page.locator('#readaloud-voice')).toHaveValue('BBBBBBBBBBBBBBBBBBB2');

    // Server default sends no voice, so the server's own choice applies.
    await page.locator('#readaloud-voice').selectOption('');
    await expect.poll(() => page.evaluate(async () =>
      (await (await fetch('/api/prefs?key=tts_voice')).json()).value)).toBe('');
    await page.evaluate(() => (window as any)._ttsSpeak('hello again'));
    await expect.poll(() => sent.length).toBe(2);
    expect(sent[1].voice_id).toBeUndefined();
  } finally {
    await cleanup('put the voice setting back', reset);
  }
});
