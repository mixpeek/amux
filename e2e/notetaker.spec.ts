// The meeting notetaker (owner, 2026-12-23, MSG-164643). Two halves: the script
// amux puts in a Google Meet page, run here against a page built like Meet's
// (sound decoded by the page and played through Web Audio, a voice mark that
// moves on the tile of whoever talks, a chat), and the Record tab's controls.
// A real Meet was driven by hand on 2026-12-23; the server's side of the call
// (api/notetaker.rs) has its unit tests there.
import { test, expect } from './fixtures';
import * as fs from 'fs';
import * as path from 'path';

declare function switchView(view: string): void;

const SCRIPT = fs.readFileSync(path.join(__dirname, '../crates/amux-server/src/api/notetaker_meet.js'), 'utf8');
const MEET = `<!doctype html><title>Meet</title><body>
<div id="lobby"><button onclick="lobby.remove(); asking.hidden = false">Ask to join</button></div>
<div id="asking" hidden>Asking to be let in</div>
<div id="call" hidden>
  <div data-participant-id="d/1"><i class="a"></i><span class="notranslate">frame_person</span><span class="notranslate">amux</span></div>
  <div data-participant-id="d/2"><i class="a"></i><span class="notranslate">Ann Lee</span></div>
  <div data-participant-id="d/3"><i class="a"></i><span class="notranslate">Bob Ray</span></div>
  <button aria-label="Leave call" onclick="call.remove(); document.body.append('You left the meeting')">call_end</button>
  <button aria-label="Chat with everyone" onclick="if (!document.querySelector('textarea')) { call.append(document.createElement('textarea')); }">chat</button>
  <button aria-label="Send a message" onclick="post(document.querySelector('textarea').value)">send</button>
</div>
<script>
let n = 0;
function post(t) { const m = document.createElement('div'); m.dataset.messageId = 'm' + (++n); m.innerText = t; call.append(m); }
function admit() { asking.remove(); call.hidden = false; const c = new AudioContext(), o = c.createOscillator(); window.gain = c.createGain(); gain.gain.value = 0; o.connect(gain); gain.connect(c.destination); o.start(); }
function talk(id) { clearInterval(window.t); gain.gain.value = id ? 0.3 : 0; if (id) window.t = setInterval(() => document.querySelector('[data-participant-id="' + id + '"] i').classList.toggle('b'), 100); }
</script></body>`;

test('Notetaker: in a call it records what is played, knows who spoke, obeys the chat and leaves', async ({ page, browserName }) => {
  test.skip(browserName === 'webkit', 'the server opens the call in Chrome only, and this WebKit has no MediaRecorder');
  test.setTimeout(60_000);
  await page.route('https://meet.google.com/**', r => r.fulfill({ contentType: 'text/html', body: MEET }));
  await page.addInitScript(SCRIPT);
  await page.goto('https://meet.google.com/abc-defg-hij');
  await page.mouse.click(400, 400);   // a page may start sound only after a click
  const step = () => page.evaluate(() => (window as any).__amuxNote.step().at);
  expect(await step()).toBe('lobby');
  expect(await step(), 'it knocks and waits').toBe('waiting');
  await page.evaluate(() => (window as any).admit());
  expect(await step()).toBe('in');
  expect(await page.evaluate(() => (window as any).__amuxNote.start())).toBe(true);
  expect(await page.evaluate(() => navigator.mediaDevices ? navigator.mediaDevices.getUserMedia({ audio: true }).then(() => 'open', e => e.name) : 'NotAllowedError'), 'it has no microphone').toBe('NotAllowedError');

  await page.evaluate(() => (window as any).talk('d/2')); await page.waitForTimeout(2500);
  await page.evaluate(() => (window as any).talk('')); await page.waitForTimeout(700);
  await page.evaluate(() => (window as any).talk('d/3')); await page.waitForTimeout(2500);
  let v = await page.evaluate(() => (window as any).__amuxNote.take(-1));
  expect(v.turns.map((t: any) => t[2])).toEqual(['Ann Lee', 'Bob Ray']);
  for (const t of v.turns) expect(t[1] - t[0]).toBeGreaterThan(1500);
  expect(v.others).toBe(2);
  expect(v.level, 'it hears what the page plays').toBeGreaterThan(0.05);
  expect(v.sound.b64.startsWith('GkXf'), 'the first piece opens a WebM file').toBe(true);
  // Unacknowledged sound is offered again; acknowledged sound is not.
  const again = await page.evaluate(() => (window as any).__amuxNote.take(-1));
  expect(again.sound.from).toBe(0);
  const next = await page.evaluate(a => (window as any).__amuxNote.take(a), v.sound.last);
  if (next.sound) expect(next.sound.from).toBe(v.sound.to);

  // The notice is no command; a line that is one, is.
  expect(await page.evaluate(() => { const N = (window as any).__amuxNote; N.openChat(); return N.say('Type /amux pause to pause'); })).toBe(true);
  expect((await page.evaluate(() => (window as any).__amuxNote.take(-1))).cmds).toEqual([]);
  await page.evaluate(() => (window as any).post('/amux pause'));
  expect((await page.evaluate(() => (window as any).__amuxNote.take(-1))).cmds).toEqual(['pause']);
  // A command is offered until the server says it heard it, so a lost answer loses no command.
  const asked = await page.evaluate(() => (window as any).__amuxNote.take(-1));
  expect(asked.cmds).toEqual(['pause']);
  expect((await page.evaluate(h => (window as any).__amuxNote.take(-1, h), asked.heard)).cmds).toEqual([]);
  const held = await page.evaluate(async () => { const N = (window as any).__amuxNote; N.pause(); const a = (await N.take(-1)).clock; await new Promise(r => setTimeout(r, 1200)); const b = await N.take(-1); N.resume(); return [a, b.clock, b.paused]; });
  expect(held[1], 'a pause takes no time in the recording').toBe(held[0]);
  expect(held[2]).toBe(true);

  await page.evaluate(() => (window as any).__amuxNote.stop());
  await page.evaluate(() => (window as any).__amuxNote.leave());
  expect(await step()).toBe('ended');
});

test('Notetaker: the Record tab sends one, shows what it is doing, and pauses or ends it', async ({ page }) => {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); });
  let rows: any[] = [];
  const sent: any[] = [], acts: string[] = [];
  const n = (o: any) => ({ id: '01NT', code: 'abc-defg-hij', title: '', state: 'waiting', say: 'Waiting for someone in the meeting to let it in', people: [], paused: false, updated_at: Date.now(), ...o });
  await page.route('**/api/recordings/notetaker**', async r => {
    const q = r.request(), at = new URL(q.url()).pathname.split('/notetaker')[1];
    if (q.method() === 'GET') return r.fulfill({ json: { notetakers: rows, account: 'notes@example.com' } });
    if (at) { acts.push(at); return r.fulfill({ json: { ok: true, notetaker: rows[0] } }); }
    sent.push(q.postDataJSON());
    if (!String(sent[sent.length - 1].url).includes('meet.google.com')) return r.fulfill({ status: 400, json: { ok: false, error: 'that is not a Google Meet link' } });
    rows = [n({})];
    await r.fulfill({ status: 202, json: { ok: true, notetaker: rows[0] } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._ntAsk === 'function');
  await page.evaluate(() => switchView('record'));
  const box = page.locator('#rec-notetakers');
  await expect(box).toBeHidden();
  const ask = async (url: string) => {
    await page.locator('#rec-join-btn').click();
    const input = page.getByPlaceholder('https://meet.google.com/abc-defg-hij');
    await input.fill(url); await input.press('Enter');
  };
  await ask('https://zoom.us/j/1');
  await expect(page.locator('#toast')).toContainText('not a Google Meet link');
  await ask('https://meet.google.com/abc-defg-hij');
  await expect(box).toContainText('Waiting for someone in the meeting');
  expect(sent[1]).toEqual({ url: 'https://meet.google.com/abc-defg-hij' });
  await expect(box.getByRole('button', { name: 'Pause' }), 'nothing to pause before it is in').toHaveCount(0);

  rows = [n({ state: 'recording', say: 'Recording', people: ['Ann Lee', 'Bob Ray'] })];
  await expect(box).toContainText('Recording · heard Ann Lee, Bob Ray');
  await box.getByRole('button', { name: 'Pause' }).click();
  await expect.poll(() => acts).toEqual(['/01NT/pause']);
  rows = [n({ state: 'recording', say: 'Paused', paused: true })];
  await expect(box.getByRole('button', { name: 'Resume' })).toBeVisible();
  await box.getByRole('button', { name: 'Leave' }).click();
  await expect.poll(() => acts).toEqual(['/01NT/pause', '/01NT/leave']);
  rows = [n({ state: 'done', say: 'It was asked to leave' })];
  await expect(box).toContainText('It was asked to leave');
  await expect(box.getByRole('button')).toHaveCount(0);
  const wide = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
  expect(wide, 'nothing pushes the page sideways').toBeLessThanOrEqual(0);
});

test('Notetaker: each line of the transcript is under the name of who said it', async ({ page }) => {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._recSide === 'function');
  const got = await page.evaluate(() => {
    const side = (window as any)._recSide, v = { two: false, them: '' };
    return [side(v, { track: 'system', who: 'Ann Lee', text: 'Ann Lee: we ship Friday', said: 'we ship Friday' }), side(v, { track: 'system', who: 'Bob Ray', text: 'fine' }), side({ two: true, them: '' }, { track: 'system', text: 'hello' })]
      .map((s: any) => [s.name, s.text]);
  });
  expect(got).toEqual([['Ann Lee', 'we ship Friday'], ['Bob Ray', 'fine'], ['Them', 'hello']]);
});
