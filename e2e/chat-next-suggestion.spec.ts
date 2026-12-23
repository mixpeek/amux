import {test,expect} from './fixtures';

declare const _chat:any;

// Chat suggests the next message (owner, 2026-12-23: "chat should have a
// suggested next thing ... reliant on whatever the native model ... is").
// The server stores the provider's suggestion on the reply as `suggestions`
// (chat_stream.rs); this pins what the owner sees: chips under the newest
// reply, a tap or Tab fills the message box and never sends, typing hides
// them, and a running turn or a failed reply shows none.
const BASE=[
 {role:'user',text:'What is 2+2?',turn_id:'t1',ts:1760000000},
 {role:'assistant',text:'4.',turn_id:'t1',ts:1760000001,suggestions:['And 3+3?','Explain why']},
];

test('a reply\'s suggested next message fills the box on tap or Tab and hides while typing',async({page})=>{
 await page.route(/\/api\/sessions(?:\?.*)?$/,r=>r.request().method()==='GET'
  ?r.fulfill({json:[{name:'chat-sg-fixture',provider:'claude',chat_companion:true,running:false,dir:'/tmp'}]}):r.fallback());
 await page.addInitScript(()=>localStorage.setItem('amux_walkthrough_done','1'));
 await page.goto('/');
 await expect.poll(()=>page.evaluate(()=>typeof (window as any)._chatUseSuggestion)).toBe('function');
 await page.evaluate(()=>{const w=window as any;w.__sent=[];w.eval('doSend = async (s, t) => { globalThis.__sent.push([s, t]); return "sent"; }');w.openPeek('chat-sg-fixture');w.setPeekTab('chat');});
 await expect(page.locator('#peek-overlay')).toBeVisible();
 const render=(msgs:any[],busy=false)=>page.evaluate(({msgs,busy})=>{
  const w=window as any;w._chatUnmount();_chat.name=(typeof w._peekChatTarget==='function'&&w._peekChatTarget())||'chat-sg-fixture@chat';
  _chat.messages=msgs;_chat.streaming=null;_chat.busy=busy;_chat.queue=[];
  document.getElementById('peek-body')!.classList.add('peek-chat');w._chatRender();
 },{msgs,busy});
 const inp=page.locator('#peek-cmd-input');
 const row=page.locator('#peek-body .chat-suggest');
 const chips=row.locator('.chat-suggest-chip');
 await inp.fill('');
 await render(BASE);

 // Both suggestions, under the newest reply.
 await expect(chips).toHaveText(['And 3+3?','Explain why']);
 await page.screenshot({path:test.info().outputPath('chat-next-suggestion.png')});
 expect(await page.evaluate(()=>{const r=document.querySelector('#peek-body .chat-suggest');return !!r&&r.previousElementSibling?.classList.contains('chat-queued-slot');})).toBe(true);

 // Tap fills the box, sends nothing, and the chips step aside for the text.
 await chips.first().click();
 await expect(inp).toHaveValue('And 3+3?');
 await expect(row).toBeHidden();
 expect(await page.evaluate(()=>(window as any).__sent)).toEqual([]);

 // Emptying the box brings them back; typing hides them again.
 await inp.fill('');
 await expect(row).toBeVisible();
 await inp.fill('my own words');
 await expect(row).toBeHidden();

 // Tab in an empty box takes the first one.
 await inp.fill('');
 await inp.focus();
 await page.keyboard.press('Tab');
 await expect(inp).toHaveValue('And 3+3?');
 // The caret lands after the text, ready to edit or send.
 expect(await inp.evaluate((e:any)=>[e.selectionStart,e.selectionEnd])).toEqual([8,8]);
 expect(await page.evaluate(()=>(window as any).__sent)).toEqual([]);

 // A re-render with text in the box keeps them hidden.
 await render(BASE);
 await expect(row).toBeHidden();
 await inp.fill('');

 // A running turn, a failed reply, or a reply with none: no chips.
 await render(BASE,true);
 await expect(row).toHaveCount(0);
 await render([BASE[0],{...BASE[1],error:'provider failed'}]);
 await expect(row).toHaveCount(0);
 await render([BASE[0],{...BASE[1],suggestions:[]}]);
 await expect(row).toHaveCount(0);
 // Only the newest reply's: an older reply's suggestion is spent.
 await render([...BASE,{role:'user',text:'ok',turn_id:'t2',ts:1760000002},{role:'assistant',text:'fine',turn_id:'t2',ts:1760000003}]);
 await expect(row).toHaveCount(0);
});
