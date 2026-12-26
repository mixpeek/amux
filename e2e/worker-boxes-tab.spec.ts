// A WORKER'S BOXES (owner, 2026-12-21: "Add amux box to worker details tab but I
// see the box things that worker is responsible for (present and past)"). Box
// records and receipts are seeded in the shape scripts/amux-box.py writes.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';

function seed(home: string, tag: string) {
  const now = Math.floor(Date.now() / 1000), mine = `pw-wbox-${tag}`, other = `pw-wother-${tag}`, idle = `pw-widle-${tag}`;
  const dir = path.join(home, 'boxes');
  fs.mkdirSync(path.join(home, 'sessions'), { recursive: true });
  fs.mkdirSync(dir, { recursive: true });
  const files: string[] = [];
  const put = (f: string, text: string) => { fs.writeFileSync(f, text); files.push(f); };
  for (const w of [mine, other, idle]) put(path.join(home, 'sessions', `${w}.env`), 'CC_DIR=/tmp\n');
  const rec = (id: string, owner: string, o: any) => put(path.join(dir, `${id}.json`), JSON.stringify({ id, owner, machine: 'n2-standard-8', spot: true, zone: 'us-east1-b', ...o }));
  const ids = { live: `box-${mine}-aaaaaa`, ended: `box-${mine}-bbbbbb`, receipt: `box-${mine}-cccccc`, other: `box-${other}-dddddd` };
  rec(ids.live, mine, { goal: 'run the bench', state: 'running', created: now - 7200, expires: now + 5400, quote: { usd_hour: 0.5 } });
  const receipt = (id: string, owner: string, usd: number | null, ended: number) => ({ id, owner, goal: 'old bench', why: 'goal_met', machine: 'e2-standard-2', spot: true, hours: 1.5, usd, started: ended - 5400, ended, cleanup_errors: [] });
  rec(ids.ended, mine, { goal: 'label the articles', state: 'deleted', created: now - 90000, expires: now - 80000, quote: { usd_hour: 0.08 }, receipt: receipt(ids.ended, mine, 0.12, now - 86400) });
  rec(ids.other, other, { goal: 'not mine', state: 'running', created: now - 60, expires: now + 5400, quote: { usd_hour: 9 } });
  fs.appendFileSync(path.join(dir, 'receipts.jsonl'), [receipt(ids.ended, mine, 0.12, now - 86400), receipt(ids.receipt, mine, null, now - 5 * 86400)].map(x => JSON.stringify(x) + '\n').join(''));
  return { mine, other, idle, ids, files, dir };
}

test('a worker\'s Boxes tab shows the boxes it is responsible for, running and ended, and no one else\'s', async ({ page }, info) => {
  test.setTimeout(120_000);
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const s = seed(home, `${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.toLowerCase());
  const open = (w: string) => page.evaluate(async n => { await (window as any).fetchSessions(); (window as any).openPeek(n); (window as any).setPeekTab('boxes'); }, w);
  try {
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any)._peekBoxesLoad === 'function');
    await open(s.mine);
    const panel = page.locator('#peek-boxes-panel');
    const card = (id: string) => panel.locator(`.box-card[data-box="${id}"]`);
    await expect(card(s.ids.live)).toContainText('run the bench', { timeout: 30_000 });
    await expect(card(s.ids.ended)).toContainText('label the articles');
    await expect(card(s.ids.ended)).toContainText('Ended (goal_met) after 1.5 h, $0.12');
    await expect(card(s.ids.receipt), 'a receipt whose record is gone').toContainText('price unmeasured');
    await expect(panel.locator('.box-card')).toHaveCount(3);
    await expect(panel.locator('h3')).toHaveText(['Running 1', 'Ended 2']);
    await expect(panel.locator('.peek-boxes-head')).toContainText('1 running · 2 ended · $1.12 + 1 unpriced');
    await expect(page.locator('#peek-tab-boxes-count')).toHaveText('1');
    await expect(card(s.ids.ended).getByRole('button', { name: 'Stop' }), 'an ended box has no actions').toHaveCount(0);

    // Fits the screen: no sideways scroll, and the list scrolls to its end.
    const fit = await page.locator('#peek-boxes-body').evaluate(el => ({ side: el.scrollWidth - el.clientWidth, h: el.clientHeight }));
    expect(fit.side).toBeLessThanOrEqual(1);
    await card(s.ids.receipt).scrollIntoViewIfNeeded();
    await expect(card(s.ids.receipt)).toBeInViewport();
    await panel.locator('.peek-boxes-head').scrollIntoViewIfNeeded();
    const add = (await panel.getByRole('button', { name: '+ New box' }).boundingBox())!;
    if (info.project.name !== 'desktop') expect(add.height, '44 px touch target').toBeGreaterThanOrEqual(44);
    await page.screenshot({ path: info.outputPath('worker-boxes.png') });

    // New box is for this worker.
    await panel.getByRole('button', { name: '+ New box' }).click();
    await expect(page.locator('#box-f-owner')).toHaveValue(s.mine);
    await page.locator('#modal-btns').getByRole('button', { name: 'Cancel', exact: true }).click();
    await expect(page.locator('#box-f-owner')).toBeHidden();

    // A box that ends moves to Ended on the next read.
    const f = path.join(s.dir, `${s.ids.live}.json`), b = JSON.parse(fs.readFileSync(f, 'utf8'));
    fs.writeFileSync(f, JSON.stringify({ ...b, state: 'deleted' }));
    await page.evaluate(() => (window as any)._peekBoxesLoad());
    await expect(panel.locator('h3')).toHaveText(['Ended 3']);
    await expect(page.locator('#peek-tab-boxes-count')).toHaveText('');

    // Another worker shows its own, and one with none says so.
    await open(s.other);
    await expect(card(s.ids.other)).toContainText('not mine');
    await expect(panel.locator('.box-card')).toHaveCount(1);
    await open(s.idle);
    await expect(panel).toContainText('has not run a box yet');
    await expect(panel.locator('.box-card')).toHaveCount(0);
  } finally {
    for (const x of s.files) fs.rmSync(x, { force: true });
  }
});

test('Open on a worker\'s box shows it in the Boxes view, and Stop asks and refreshes this tab', async ({ page }, info) => {
  test.setTimeout(90_000);
  const home = String(info.project.metadata?.home || '');
  const s = seed(home, `act-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.toLowerCase());
  const open = () => page.evaluate(async n => { await (window as any).fetchSessions(); (window as any).openPeek(n); (window as any).setPeekTab('boxes'); }, s.mine);
  try {
    let downs = 0;
    await page.route(/\/api\/boxes\/[^/]+\/down$/, r => {
      downs++;
      const f = path.join(s.dir, `${s.ids.live}.json`);
      fs.writeFileSync(f, JSON.stringify({ ...JSON.parse(fs.readFileSync(f, 'utf8')), state: 'deleted' }));
      // Stopping a box is a background job (docs/design: ops): the answer is the job, here already finished.
      return r.fulfill({ json: { op: { id: 'op-' + s.ids.live, kind: 'box_down', title: 'Stop ' + s.ids.live, phase: 'applied', result: { receipt: 'amux box receipt: stopped by the test' }, created_at: Date.now(), updated_at: Date.now(), finished_at: Date.now() } } });
    });
    await page.route(/\/api\/boxes\/[^/]+\/ui$/, r => r.fulfill({ status: 424, json: { error: 'no tunnel in this test' } }));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any)._peekBoxesLoad === 'function');
    await open();
    const live = page.locator(`#peek-boxes-panel .box-card[data-box="${s.ids.live}"]`);
    await live.getByRole('button', { name: 'Open', exact: true }).click({ timeout: 30_000 });
    await expect(page.locator('#peek-overlay')).not.toHaveClass(/active/);
    await expect(page.locator('#box-ui')).toBeVisible();
    await expect(page.locator('#box-ui-id')).toHaveText(s.ids.live);
    await expect(page.locator('#box-ui-body')).toContainText('no tunnel in this test');

    await open();
    await live.getByRole('button', { name: 'Stop' }).click();
    await page.getByRole('button', { name: 'Stop box', exact: true }).click();
    await expect(page.locator('#peek-boxes-panel h3')).toHaveText(['Ended 3']);
    await expect(live).toContainText('stopped by the test');
    expect(downs).toBe(1);
  } finally {
    for (const x of s.files) fs.rmSync(x, { force: true });
  }
});
