import {test,expect} from './fixtures';

declare const _chat:any;

// Owner, 2026-12-20, on a worker's Chat tab: "Worker Chat gets buggy it scrolls
// up for some reason and sometimes when im typing it'll reset the input to the
// left". The thread was rebuilt from scratch by things the reader never did: the
// 15 s re-sync repainted an unchanged conversation (closing any open tool card,
// so the page under the reader got shorter), a re-applied Chat tab re-mounted a
// chat whose stream was between reconnects (the body went to "Loading chat…" and
// back), and the composer's text was swapped for a stored draft. Each case below
// is one of those re-renders, run while the owner reads and types.
const NAME='chat-hold-fixture';
const MSGS=Array.from({length:30},(_,i)=>({role:i%2?'assistant':'user',text:`Message ${i}\n\n`+'A line of earlier conversation. '.repeat(14),
 turn_id:'t'+i,ts:1760000000+i,tools:i%2&&i>20?[{id:'tool'+i,name:'Bash',args:'{"command":"ls"}',result:'a\nb\nc\n'.repeat(30),done:true}]:undefined}));

async function open(page:any){
 await page.route(/\/api\/sessions(?:\?.*)?$/,(r:any)=>r.fulfill({json:[{name:NAME,provider:'claude',chat_companion:true,running:true,status:'active',dir:'/tmp'}]}));
 await page.route(/\/api\/sessions\/[^/]+\/chat\?/,(r:any)=>r.fulfill({json:{messages:MSGS,cursor:'c1',busy:false,queued:0}}));
 await page.route(/\/api\/sessions\/[^/]+\/chat\/stream/,(r:any)=>r.fulfill({status:200,headers:{'content-type':'text/event-stream'},body:': open\n\n'}));
 await page.goto('/');
 await expect.poll(()=>page.evaluate(()=>typeof (window as any)._chatRender)).toBe('function');
 await page.evaluate((n:string)=>{const w=window as any;w.openPeek(n);w.setPeekTab('chat');},NAME);
 await expect(page.locator('#peek-body.peek-chat .chat-msg').nth(20)).toBeVisible({timeout:15_000});
}
const view=(page:any)=>page.evaluate(()=>{const b=document.getElementById('peek-body')!;
 return {top:Math.round(b.scrollTop),gap:Math.round(b.scrollHeight-b.scrollTop-b.clientHeight)};});

test('a re-sync, a re-applied Chat tab and a stream reconnect keep the reader where they are',async({page})=>{
 await open(page);
 // The reader opens a tool card and scrolls up to read it.
 await page.evaluate(()=>{const d=document.querySelector('#peek-body .chat-tool') as HTMLDetailsElement|null;if(d){(d.closest('.chat-work') as HTMLDetailsElement).open=true;d.open=true;}});
 await page.evaluate(()=>{const b=document.getElementById('peek-body')!;b.dispatchEvent(new WheelEvent('wheel',{deltaY:-600,bubbles:true}));b.scrollTop=Math.max(0,b.scrollHeight-b.clientHeight-900);_chat.onScroll();});
 await expect.poll(()=>page.evaluate(()=>_chat.stick)).toBe(false);
 const before=await view(page);
 // 1. The poller's re-sync with nothing new.
 await page.evaluate(()=>(window as any)._chatRender());
 expect(await view(page),'an unchanged re-sync').toEqual(before);
 expect(await page.evaluate(()=>!!(document.querySelector('#peek-body .chat-tool') as HTMLDetailsElement|null)?.open),'the open tool card stays open').toBe(true);
 // 2. A server event that does re-render (queued count changes).
 await page.evaluate(()=>{_chat.queued=1;(window as any)._chatRender();});
 expect((await view(page)).top,'a real re-render keeps the scroll position').toBe(before.top);
 // 3. The stream is between reconnects and the tab is applied again (a fresh
 // sessions list does this).
 await page.evaluate((n:string)=>{const w=window as any;if(_chat.es){try{_chat.es.close();}catch(e){}}_chat.es=null;w.setPeekTab('chat');},NAME);
 await expect(page.locator('#peek-body .peek-loading')).toHaveCount(0);
 expect((await view(page)).top,'re-applying the Chat tab does not re-mount the chat').toBe(before.top);
});

test('a reader at the bottom stays at the bottom through a re-render',async({page})=>{
 await open(page);
 await page.evaluate(()=>(window as any)._chatJumpToLatest());
 await page.waitForTimeout(1200);
 await page.evaluate(()=>{_chat.queued=2;(window as any)._chatRender();});
 expect((await view(page)).gap).toBeLessThan(80);
});

test('typing in the chat composer keeps its text and caret through re-renders and list updates',async({page})=>{
 await open(page);
 const inp=page.locator('#peek-cmd-input');
 await inp.click();
 await inp.pressSequentially('hello there friend');
 // Caret in the middle, as when fixing a word.
 await page.evaluate(()=>{const t=document.getElementById('peek-cmd-input') as HTMLTextAreaElement;t.setSelectionRange(6,6);});
 const caret=()=>page.evaluate(()=>{const t=document.getElementById('peek-cmd-input') as HTMLTextAreaElement;
  return {v:t.value,s:t.selectionStart,e:t.selectionEnd,focused:document.activeElement===t};});
 const want={v:'hello there friend',s:6,e:6,focused:true};
 // A reply streams in.
 await page.evaluate(()=>{const w=window as any;_chat.streaming=w._chatNewTurn({turn_id:'live1'});_chat.streaming.text='Working on it';w._chatPaintLive();});
 expect(await caret(page),'a streamed paint').toEqual(want);
 // The stream ends and the thread re-renders.
 await page.evaluate(()=>{const w=window as any;_chat.streaming=null;_chat.queued=0;w._chatRender();});
 expect(await caret(page),'a full re-render').toEqual(want);
 // A fresh sessions list that briefly lacks the worker, then has it again.
 await page.evaluate((n:string)=>{const w=window as any;
  w.sessions=[];w._peekChatStateSync();
  w.sessions=[{name:n,provider:'claude',chat_companion:true,running:true,status:'active',dir:'/tmp'}];w._peekChatStateSync();},NAME);
 expect(await caret(page),'a list update without the worker').toEqual(want);
 // The draft another tab or a send receipt writes for this chat.
 await page.evaluate((n:string)=>(window as any)._draftSyncInputs(n+'@chat','hello there friend'),NAME);
 expect(await caret(page),'a draft sync with the same text').toEqual(want);
 // Any other code that rewrites the box mid-typing keeps the caret and says so.
 const beacons:string[]=[];
 page.on('request',(r:any)=>{if(r.url().includes('/api/client-debug'))beacons.push(r.postData()||'');});
 await inp.press('End');await inp.press('ArrowLeft');
 await page.evaluate(()=>{const t=document.getElementById('peek-cmd-input') as HTMLTextAreaElement;t.setSelectionRange(6,6);t.value='hello there friend, again';});
 expect(await caret(page),'a foreign write that keeps the text before the caret').toEqual({v:'hello there friend, again',s:6,e:6,focused:true});
 await expect.poll(()=>beacons.some(b=>b.includes('composer_rewritten_while_typing')),'the rewrite is reported').toBe(true);
});
