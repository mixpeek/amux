// The owner, 2026-12-18: "These times arent right", over Pending operations reading
// "5037m ago" beside Resume presses that were 3.5 days old and still armed.
import {test, expect} from './fixtures';

const MIN = 60_000, HOUR = 60 * MIN, DAY = 24 * HOUR;
const press = (id: string, worker: string, action: string, age: number, extra = {}) => ({
  id, url: `/api/workers/${worker}/${action}`, options: {method: 'POST', headers: {}}, timestamp: Date.now() - age,
  state: 'blocked', attempts: 5, error: 'Gave up after 5 failed attempts', ...extra});

async function open(page: any, queue: any[]) {
  await page.addInitScript((q: any[]) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    if (!localStorage.getItem('seeded')) { localStorage.setItem('seeded', '1'); localStorage.setItem('amux_offline_queue', JSON.stringify(q)); }
  }, queue);
  await page.goto('/', {waitUntil: 'domcontentloaded'});
  await page.waitForFunction(() => typeof (window as any).showConnHistory === 'function');
}

test('an age reads in days and hours once minutes stop making sense', async ({page}) => {
  await open(page, []);
  const ages = await page.evaluate(([m, h, d]) => [20_000, 5 * m, 211 * m, 2 * h, 5037 * m, 4 * d].map(a => (window as any)._agoLabel(a)), [MIN, HOUR, DAY]);
  expect(ages).toEqual(['just now', '5m ago', '3h 31m ago', '2h ago', '3d 11h ago', '4d ago']);
});

test('the pending list shows that age, names the press, and fits a phone', async ({page}) => {
  await open(page, [
    {id: 'note', url: '/api/notes/plan', options: {method: 'POST', headers: {}, body: '{}'}, timestamp: Date.now() - 5037 * MIN, state: 'blocked', error: 'Refused'},
    press('fresh', 'gtm-engine', 'resume', 5 * MIN)]);
  await page.evaluate(() => (window as any).showConnHistory());
  const modal = page.locator('#conn-hist-modal');
  await expect(modal).toContainText('3d 11h ago');
  await expect(modal).toContainText('Resume gtm-engine');
  await expect(modal).toContainText('5m ago');
  await expect(modal).not.toContainText('5037m');
  const over = await modal.locator('.conn-hist-box').evaluate(e => e.scrollWidth - e.clientWidth);
  expect(over).toBeLessThanOrEqual(1);
});

test('old and replaced presses leave the list without being sent', async ({page}) => {
  const sent: string[] = [];
  page.on('request', r => { if (/\/api\/workers\/[^/]+\/(pause|resume)$/.test(new URL(r.url()).pathname)) sent.push(r.url()); });
  await open(page, [
    press('a', 'short-form-videos', 'resume', 5037 * MIN),
    press('b', 'short-form-videos', 'resume', 5034 * MIN, {state: 'pending', attempts: 0, error: ''}),
    press('c', 'gtm-engine', 'resume', 10 * MIN),
    press('d', 'gtm-engine', 'pause', 5 * MIN)]);
  const ids = () => page.evaluate(() => JSON.parse(localStorage.getItem('amux_offline_queue') || '[]').map((q: any) => q.id));
  await expect.poll(ids, {timeout: 15_000}).toEqual(['d']);
  expect(sent).toEqual([]);
});

test('Retry now sends a recent press and never an old one', async ({page}) => {
  const sent: string[] = [];
  await page.route('**/api/workers/*/*', route => { sent.push(new URL(route.request().url()).pathname); return route.fulfill({json: {ok: true, lifecycle: 'active'}}); });
  await open(page, [press('old', 'gtm-engine', 'resume', 3 * DAY), press('new', 'mixpeek-ops-server', 'resume', 5 * MIN)]);
  await page.evaluate(() => (window as any).forceRetry());
  await expect.poll(() => sent).toContain('/api/workers/mixpeek-ops-server/resume');
  await expect.poll(() => page.evaluate(() => JSON.parse(localStorage.getItem('amux_offline_queue') || '[]').length)).toBe(0);
  expect(sent).not.toContain('/api/workers/gtm-engine/resume');
});
