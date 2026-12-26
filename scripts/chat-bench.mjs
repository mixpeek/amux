#!/usr/bin/env node
// What a long chat costs the page, old dashboard against new, on one machine.
// usage: node scripts/chat-bench.mjs <old static dir> [new static dir]
//   git archive <rev> crates/amux-dashboard/static | tar x -C /tmp/old --strip-components=3
// Runs ABBA (old, new, new, old) on a 120-message chat and prints one JSON line a run:
//   event_ms  one stream event redrawn    send_ms / done_ms  a turn's first and last event
//   paints, chars_per_paint, biggest_jump  how bursts of 120 characters reach the page
// Provider and server time is not here: each reply carries its own (`timing`, chat_worker.rs).
import { createRequire } from 'node:module'; import fs from 'node:fs'; import http from 'node:http'; import path from 'node:path';
import { fileURLToPath } from 'node:url';
const R = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const { chromium } = createRequire(R + '/package.json')('playwright');
const [oldDir, newDir] = process.argv.slice(2);
if (!oldDir) { console.error('usage: chat-bench.mjs <old static dir> [new static dir]'); process.exit(2); }
const dirs = { old: oldDir, new: newDir || R + '/crates/amux-dashboard/static' };
const T0=1760000000, N=60;
const md=i=>`## Step ${i}\n\nThe gate is **waiting for a slot**. Two pushes are ahead of it, see \`crates/amux-server/src/api/chat_worker.rs\` and AMUX-${1000+i}.\n\n- first item with some words\n- second item with a [link](https://github.com/mixpeek/amux)\n\n| push | place |\n|---|---|\n| ath-chat | 1 |\n| ath-dict2 | 3 |\n\n\`\`\`rust\nfn main() {\n    println!("step ${i}");\n}\n\`\`\`\n\nThat is the whole step.`;
const msgs=[]; for(let i=0;i<N;i++){ msgs.push({id:i*2+1,role:'user',text:'Question '+i+' about the deploy',turn_id:'t'+i,ts:T0+i*60}); msgs.push({id:i*2+2,role:'assistant',text:md(i),turn_id:'t'+i,ts:T0+i*60+20,duration_ms:20000,tool_calls:[{id:'x'+i,name:'Bash',args:'{"command":"ls"}',result:'a\nb\n'.repeat(40),done:true}]}); }
const mime={'.js':'text/javascript','.css':'text/css','.html':'text/html','.json':'application/json','.svg':'image/svg+xml'};
const serve=d=>new Promise(ok=>{const s=http.createServer((q,r)=>{const u=new URL(q.url,'http://x').pathname; if(u.startsWith('/api/sessions')&&u.endsWith('/chat/stream')){r.writeHead(200,{'content-type':'text/event-stream'});r.write('data: {"type":"hello","cursor":"e:0"}\n\n');return;}
 if(u.endsWith('/chat')){r.writeHead(200,{'content-type':'application/json'});return r.end(JSON.stringify({messages:msgs,cursor:'e:0',busy:false,queued:0}));}
 if(u==='/api/sessions'){r.writeHead(200,{'content-type':'application/json'});return r.end(JSON.stringify([{name:'w1',provider:'claude',chat_companion:true,running:true,status:'idle',dir:'/tmp'}]));}
 if(u.startsWith('/api')){r.writeHead(200,{'content-type':'application/json'});return r.end('{}');}
 const f=path.join(d,u==='/'?'index.html':u); fs.readFile(f,(e,b)=>{r.writeHead(e?404:200,{'content-type':mime[path.extname(f)]||'application/octet-stream'});r.end(e?'':b);});}).listen(0,()=>ok(s));});
const b=await chromium.launch(); const out={old:[],new:[]};
for (const which of ['old','new','new','old']) {
  const s=await serve(dirs[which]); const c=await b.newContext({viewport:{width:1280,height:860},serviceWorkers:'block'}); const p=await c.newPage();
  await p.route(u=>!u.href.startsWith('http://localhost')&&!u.href.includes('jsdelivr'),r=>r.abort());
  await p.addInitScript(()=>localStorage.setItem('amux_walkthrough_done','1'));
  await p.goto(`http://localhost:${s.address().port}/`,{waitUntil:'domcontentloaded'});
  await p.waitForFunction(()=>typeof sessions!=='undefined'&&sessions.some(x=>x.name==='w1'),null,{timeout:30000});
  await p.evaluate(()=>{openPeek('w1');setPeekTab('chat');}); await p.waitForFunction(()=>document.querySelectorAll('#peek-body .chat-msg').length>=60,null,{timeout:20000}); await p.waitForTimeout(800);
  const r=await p.evaluate(async()=>{
    const med=a=>a.sort((x,y)=>x-y)[a.length>>1], t=f=>{const s=performance.now();f();document.body.offsetHeight;return performance.now()-s;};
    const ev=[]; for(let i=0;i<9;i++) ev.push(t(()=>_chatOnEvent('w1@chat',{type:'queued',waiting:i%2+1,queue:[{text:'q'+i}]})));
    _chatOnEvent('w1@chat',{type:'queued',waiting:0,queue:[]});
    const start=t(()=>_chatOnEvent('w1@chat',{type:'user',turn_id:'L',text:'go',ts:Date.now()/1000}));
    // Bursts of ~120 chars every 100 ms: what a page saw from the server.
    const text=('A paragraph of the answer with several words in it, enough to fill a line or two of the page. '.repeat(3)+'\n\n- one item\n- another item\n\n').repeat(6);
    const sizes=[]; let last=0,run=true; const frames=[]; let pf=performance.now();
    const loop=()=>{const n=(document.querySelector('.chat-live-md')||{}).textContent?.length||0; if(n!==last){sizes.push(n-last);last=n;} const q=performance.now();frames.push(q-pf);pf=q; if(run)requestAnimationFrame(loop);}; requestAnimationFrame(loop);
    for(let i=0;i<text.length;i+=120){_chatOnEvent('w1@chat',{type:'delta',turn_id:'L',text:text.slice(i,i+120)});await new Promise(r=>setTimeout(r,100));}
    await new Promise(r=>setTimeout(r,400)); run=false; const shown=last;
    const h0=document.getElementById('peek-body').scrollHeight;
    const done=t(()=>_chatOnEvent('w1@chat',{type:'done',turn_id:'L',message:{role:'assistant',text,turn_id:'L',ts:Date.now()/1000,duration_ms:5000}}));
    return {event_ms:+med(ev).toFixed(1),send_ms:+start.toFixed(1),done_ms:+done.toFixed(1),paints:sizes.length,chars_per_paint:med(sizes),biggest_jump:Math.max(...sizes),long_frames:frames.filter(x=>x>50).length,shift_at_done_px:document.getElementById('peek-body').scrollHeight-h0,shown};
  }); out[which].push(r); console.log(which,JSON.stringify(r));
  await c.close(); s.close();
}
await b.close();
