import {test, expect, Page, allowUnusedRoute} from './fixtures';
// Owner, 2026-12-25: "this should just be supported by the up down keyboard
// buttons". amux's floating Main/Agent switcher over the terminal is gone; the
// ↑ Up and ↓ Down chips send real arrow keys, which Claude Code uses to move
// through its own background agents.
const subs=[{id:'agent-one',conversation:'parent-a',description:'Check the imports',last_active:1,active:true}];
async function setup(page:Page) {
  await page.addInitScript(()=>localStorage.setItem('amux_walkthrough_done','1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/,r=>r.fulfill({json:[{name:'arrows',running:true,status:'idle',dir:'/tmp/arrows'}]}));
  await page.route('**/api/sessions/arrows/peek?*',r=>r.fulfill({json:{name:'arrows',live:'Main worker terminal output\n* Waiting for 1 background agent to finish',history:''}}));
  await page.goto('/');
  await page.waitForFunction(()=>typeof (window as any).openPeek==='function');
  await page.evaluate(()=>(window as any).openPeek('arrows'));
  await expect(page.locator('#peek-overlay')).toHaveCSS('opacity','1');
  await expect(page.locator('#peek-body')).toContainText('Main worker terminal output');
}
test('nothing floats over the terminal, and the Down chip sends the arrow key to the worker',async({page})=>{
  const listed:string[]=[], keys:any[]=[];
  await page.route('**/api/sessions/arrows/subagents*',r=>{listed.push(r.request().url());return r.fulfill({json:{session:'arrows',subagents:subs.map(s=>({...s,last_active:Date.now()/1000}))}});});
  allowUnusedRoute(page,'**/api/sessions/arrows/subagents*');   // matching nothing is the point
  await page.route('**/api/sessions/arrows/keys',r=>{keys.push(JSON.parse(r.request().postData()||'{}'));return r.fulfill({json:{ok:true,accepted:true}});});
  await setup(page);
  await page.waitForTimeout(1500);   // a few polls: the old switcher listed subagents on each
  await expect(page.locator('#peek-agent-nav')).toHaveCount(0);
  await expect(page.locator('.peek-output-controls')).toHaveCount(0);
  await expect(page.getByRole('navigation',{name:'Worker and subagent output'})).toHaveCount(0);
  expect(listed,'the terminal no longer lists subagents for a switcher').toEqual([]);
  const down=page.locator('#peek-chips .chip[data-chip-action="keys"]',{hasText:'Down'}).first();
  await expect(down).toHaveCount(1);
  await down.evaluate(el=>(el as HTMLElement).click());
  await expect.poll(()=>keys.map(k=>k.keys)).toEqual(['Down']);
});
