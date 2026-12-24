// Real-browser acceptance: HTTP assertions, screenshots, persistent storage,
// isolated profiles, deliberate transport failures, and no replay of mutations.
import assert from 'node:assert/strict';
import {createServer} from 'node:http';
import {mkdtempSync,mkdirSync,writeFileSync,readFileSync,existsSync,copyFileSync} from 'node:fs';
import {join,resolve} from 'node:path';
import {tmpdir} from 'node:os';
import {createHash} from 'node:crypto';
import {chromium} from 'playwright';
import {run,api} from '../scripts/browser-route-driver.mjs';
const base=process.env.AMUX_ROUTING_E2E_BASE;
const home=process.env.AMUX_ROUTING_E2E_HOME;
assert(base&&home,'point at an isolated candidate server and its AMUX_HOME');
const evidence=resolve(process.env.AMUX_ROUTING_EVIDENCE||'work/browser-routing-evidence');mkdirSync(evidence,{recursive:true});
const session='routing-e2e';const profile='routing-proof';const chrome=process.env.AMUX_ROUTING_CHROME||'/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const checks=[];const prove=(label,condition)=>{assert(condition,label);checks.push(label);console.log('PASS '+label);};
let counter=0;const submissions=[];const token='route-test-session-'+Date.now();
const site=createServer((req,res)=>{
  if(req.url==='/prove'){let body='';req.on('data',c=>body+=c);req.on('end',()=>{submissions.push(body);counter++;res.end('confirmed');});return;}
  res.setHeader('Content-Type','text/html');
  const logged=(req.headers.cookie||'').includes('route_session='+token);
  if(req.url==='/seed')res.setHeader('Set-Cookie',`route_session=${token}; Path=/; HttpOnly; Max-Age=86400; SameSite=Lax`);
  res.end(`<title>Browser routing proof</title><h1>${req.url==='/seed'||logged?'Authenticated route proof':'Logged out'}</h1><p id="count">${counter}</p><input id="proof" aria-label="Proof" value=""><button id="submit" onclick="fetch('/prove',{method:'POST',body:document.querySelector('#proof').value}).then(()=>document.querySelector('#count').textContent='confirmed')">Submit proof</button>`);
});await new Promise(r=>site.listen(0,(/^(127\.|localhost$|::1$|$)/.test(process.env.AMUX_ROUTING_FIXTURE_HOST||'')?'127.0.0.1':'0.0.0.0'),r));
const host=process.env.AMUX_ROUTING_FIXTURE_HOST||'127.0.0.1';const siteUrl=`http://${host}:${site.address().port}`;
const source=mkdtempSync(join(tmpdir(),'amux-route-source-'));
const profileDir=join(home,'playwright-auth','profiles',profile);mkdirSync(profileDir,{recursive:true});
const fixture=await chromium.launchPersistentContext(source,{executablePath:chrome,headless:true,ignoreDefaultArgs:['--use-mock-keychain']});
let page=fixture.pages()[0];await page.goto(siteUrl+'/seed');await page.evaluate(async()=>{localStorage.setItem('route-local','persisted');await new Promise((r,j)=>{const q=indexedDB.open('route-auth',1);q.onupgradeneeded=()=>q.result.createObjectStore('tokens');q.onsuccess=()=>{const tx=q.result.transaction('tokens','readwrite');tx.objectStore('tokens').put('persisted','marker');tx.oncomplete=r;tx.onerror=j;};});});
const cookies=await fixture.cookies();await fixture.close();
writeFileSync(join(profileDir,'cookies.json'),JSON.stringify(cookies),{mode:0o600});writeFileSync(join(profileDir,'state.json'),JSON.stringify({cookies,origins:[]}),{mode:0o600});
const primary={native_profile:profile,chrome_profile:'Default',cua_profile:profile,allow_cua:false};
const ctx={base,home,session,config:primary,methods:{ladder:['amux','cdp','cua']},chrome_root:source,chrome_binary:chrome};
const request=(verb,body={},context=ctx)=>run({context,verb,body});
const poll=async(fn)=>{const end=Date.now()+10000;let v;do{v=await fn();if(v)return v;await new Promise(r=>setTimeout(r,100));}while(Date.now()<end);throw Error('condition did not become true');};
const getText=async context=>{const d=await request('state',{},context);return JSON.stringify(d.data||d);};
async function interact(context,label){
  await poll(async()=> (await getText(context)).includes('Authenticated route proof'));
  await request('action',{action:'click',selector:'#proof'},context);
  const t=await request('action',{action:'type',text:label},context);prove(label+' type sent',!t.error);
  const clicked=await request('action',{action:'click',selector:'#submit'},context);prove(label+' click sent',!clicked.error);
  await poll(async()=>submissions.includes(label));prove(label+' server received exact proof',submissions.includes(label));
  const shot=await request('screenshot',{},context);prove(label+' real PNG',existsSync(shot.path)&&readFileSync(shot.path).subarray(0,8).equals(Buffer.from([137,80,78,71,13,10,26,10])));copyFileSync(shot.path,join(evidence,label+'.png'));
}
let proxy;
try {
  await poll(async()=>{try {return (await api(base,'/health')).status==='ok';}catch{return false;}});
  const native=await request('start',{url:siteUrl+'/protected',profile});writeFileSync(join(evidence,'native-start.json'),JSON.stringify(native,null,2));prove('native route launched',native.route?.backend==='amux');
  await interact(ctx,'native');prove('cookie import consumed once',existsSync(join(profileDir,'import-receipt.json'))&&!existsSync(join(profileDir,'cookies.json'))&&!existsSync(join(profileDir,'state.json')));
  await request('stop');const restarted=await request('start',{url:siteUrl+'/protected',profile,cdp_reason:'routing e2e reads the restarted cookie jar'});prove('native route restarted',restarted.route?.backend==='amux');writeFileSync(join(evidence,'restart-state.json'),JSON.stringify(await request('state'),null,2));const nb=await chromium.connectOverCDP(`http://127.0.0.1:${restarted.cdp_port}`);const jar=await nb.contexts()[0].cookies();console.log('Restart cookie:',jar.map(c=>({name:c.name,domain:c.domain,matches:c.value===token,length:c.value.length,fixtureSuffix:c.value.startsWith("route-test-session-")?c.value.slice(-13):"not-fixture"})));await nb.close();await poll(async()=> (await getText(ctx)).includes('Authenticated route proof'));prove('native login survives process restart',true);await request('stop');
  let failActions=false;
  proxy=createServer(async(req,res)=>{
    if(req.url.startsWith('/api/browser/start')||(failActions&&req.url.startsWith('/api/browser/action'))){res.statusCode=503;res.setHeader('Content-Type','application/json');res.end(JSON.stringify({error:'deliberate native transport fault'}));return;}
    let body='';for await(const c of req)body+=c;
    try {const d=await api(base,req.url,req.method,body?JSON.parse(body):undefined,req.headers['x-amux-session']);res.setHeader('Content-Type','application/json');res.end(JSON.stringify(d));}catch(e){res.statusCode=e.status||502;res.end(JSON.stringify({error:e.message}));}
  });await new Promise(r=>proxy.listen(0,'127.0.0.1',r));
  const cdCtx={...ctx,session:'routing-e2e-cdp',base:`http://127.0.0.1:${proxy.address().port}`};
  const cd=await request('start',{url:siteUrl+'/protected',profile},cdCtx);prove('forced native failure reaches real CDP',cd.route?.backend==='cdp'&&cd.route.attempts[0].verdict==='failed');
  await interact(cdCtx,'cdp');
  const storage=await request('action',{action:'eval',script:`(async()=>({ls:localStorage.getItem('route-local'),idb:await new Promise(r=>{const q=indexedDB.open('route-auth');q.onsuccess=()=>{const x=q.result.transaction('tokens').objectStore('tokens').get('marker');x.onsuccess=()=>r(x.result)}})}))()`},cdCtx);prove('full Chrome snapshot preserves localStorage and IndexedDB',storage.data?.result?.ls==='persisted'&&storage.data?.result?.idb==='persisted');
  const identityRefused=await request('start',{url:siteUrl+'/protected',profile},{...cdCtx,session:'routing-e2e-mismatch',identity:'personal@example.test',chrome_identity:'work@example.test',config:{...primary,allow_cua:true}});prove('fallback refuses a different account identity',identityRefused.status===403&&!identityRefused.attempts.some(a=>a.backend==='cua'));
  const second={...cdCtx,session:'routing-e2e-cdp-two'};const tab2=await request('start',{url:siteUrl+'/protected',profile},second);prove('two workers have distinct CDP tabs',tab2.route?.target!==cd.route?.target);
  const secondStopped=await request('stop',{},second);
  const receiptFor=lane=>join(home,'browser-routing','sessions',createHash('sha256').update(lane).digest('hex').slice(0,24)+'.json');
  prove('fresh CDP start does not inherit prior native ownership and stop removes its receipt',tab2.route.native_started===false&&!secondStopped.error&&!existsSync(receiptFor(second.session)));
  const crashed={...cdCtx,session:'routing-e2e-crashed-cleanup'};const crashedRoute=await request('start',{url:siteUrl+'/protected',profile},crashed);
  const oldTarget=cd.route.target;
  const replaced=await request('start',{url:siteUrl+'/protected',profile},cdCtx);
  const replacementTabs=await api(`http://127.0.0.1:${replaced.route.cdp_port}`,'/json/list');
  writeFileSync(join(evidence,'replacement.json'),JSON.stringify({old:cd.route,peer:crashedRoute.route,replaced,tabs:replacementTabs},null,2));
  prove('replacement closes only the previous owned CDP tab',!replacementTabs.some(t=>t.id===oldTarget)&&replacementTabs.some(t=>t.id===replaced.route.target)&&replacementTabs.some(t=>t.id===crashedRoute.route.target)&&replaced.cleanup_events.some(e=>e.verdict==='owned_route_replaced'));
  // Kill only the fixture's isolated Chrome, then reopen from durable storage.
  const crashBrowser=await chromium.connectOverCDP(`http://127.0.0.1:${cd.route.cdp_port}`);
  const crashSession=await crashBrowser.newBrowserCDPSession();
  const command=await crashSession.send('Browser.getBrowserCommandLine');
  assert(command.arguments.includes('--user-data-dir='+cd.route.user_data_dir));
  const processes=await crashSession.send('SystemInfo.getProcessInfo');
  const browserPid=processes.processInfo.find(p=>p.type==='browser').id;
  await crashBrowser.close();process.kill(browserPid,'SIGKILL');
  await poll(async()=>{try{process.kill(browserPid,0);return false;}catch{return true;}});
  const recovered=await request('start',{url:siteUrl+'/protected',profile},cdCtx);
  prove('CDP reopens after a real SIGKILL',recovered.route?.backend==='cdp'&&!recovered.error);
  const crashedStop=await request('stop',{},crashed);
  prove('stop retires an already-gone owned CDP target after SIGKILL',!crashedStop.error&&crashedStop.cleanup_verdict==='owned_cdp_already_closed'&&!existsSync(receiptFor(crashed.session)));
  await poll(async()=> (await getText(cdCtx)).includes('Authenticated route proof'));
  // GitHub #468: `action {"action":"navigate"}` goes to the URL instead of answering "unknown action".
  const navAction=await request('action',{action:'navigate',url:siteUrl+'/protected'},cdCtx);
  prove('a navigate action on the route goes to the URL',!navAction.error&&navAction.url===siteUrl+'/protected');
  const unknown=await request('action',{action:'dance'},cdCtx);
  prove('an unknown route action is refused',!!unknown.error);
  // GitHub #466: a closed route browser reopens on the next verb instead of
  // answering 409 to every verb; status says it is closed; an action is not replayed.
  const killRoute=async(port)=>{const b=await chromium.connectOverCDP(`http://127.0.0.1:${port}`);const s=await b.newBrowserCDPSession();const pid=(await s.send('SystemInfo.getProcessInfo')).processInfo.find(p=>p.type==='browser').id;await b.close();process.kill(pid,'SIGKILL');await poll(async()=>{try{process.kill(pid,0);return false;}catch{return true;}});};
  await killRoute(JSON.parse(readFileSync(receiptFor(cdCtx.session))).cdp_port);
  const closedStatus=await request('status',{},cdCtx);
  prove('status on a closed route says it is closed, with no 409',!closedStatus.error&&closedStatus.running===false&&closedStatus.closed===true);
  const reopenedState=await request('state',{},cdCtx);
  prove('the next verb on a closed route reopens it and answers',!reopenedState.error&&reopenedState.route?.backend==='cdp'&&reopenedState.cleanup_events?.some(e=>e.verdict==='browser_route_reopened'));
  await killRoute(JSON.parse(readFileSync(receiptFor(cdCtx.session))).cdp_port);
  const sentBefore=submissions.length;
  const blindAction=await request('action',{action:'click',selector:'#submit'},cdCtx);
  prove('an action on a closed route reopens it but is not run',blindAction.status===409&&/action was not run/.test(blindAction.error)&&blindAction.cleanup_events?.some(e=>e.verdict==='browser_route_reopened')&&submissions.length===sentBefore);
  await poll(async()=> (await getText(cdCtx)).includes('Authenticated route proof'));
  const unknownCtx={...cdCtx,session:'routing-e2e-unknown-cleanup'};
  const unavailable=createServer((_q,s)=>{s.statusCode=503;s.setHeader('Content-Type','application/json');s.end(JSON.stringify({error:'unmeasured CDP fixture failure'}));});
  await new Promise(r=>unavailable.listen(0,'127.0.0.1',r));
  writeFileSync(receiptFor(unknownCtx.session),JSON.stringify({...recovered.route,cdp_port:unavailable.address().port,native_started:false,previous_routes:[]}));
  const unknownStop=await request('stop',{},unknownCtx);
  prove('cleanup preserves its receipt for an unmeasured CDP failure',unknownStop.status===503&&existsSync(receiptFor(unknownCtx.session)));
  const unknownStart=await request('start',{url:siteUrl+'/protected',profile},unknownCtx);
  prove('replacement cannot overwrite a route whose cleanup is unmeasured',unknownStart.status===503&&existsSync(receiptFor(unknownCtx.session))&&JSON.parse(readFileSync(receiptFor(unknownCtx.session))).cdp_port===unavailable.address().port);
  await new Promise(r=>unavailable.close(r));
  const knownClosed=await request('stop',{},unknownCtx);
  prove('cleanup retires the receipt only after the local port is known closed',!knownClosed.error&&!existsSync(receiptFor(unknownCtx.session)));
  let cleanupStatus=403;
  const nativeCleanup=createServer((_q,res)=>{res.statusCode=cleanupStatus;res.setHeader('Content-Type','application/json');res.end(JSON.stringify({error:'native cleanup classification fixture',...(cleanupStatus===409?{code:'browser_stop_ownership_changed'}:{})}));});
  await new Promise(r=>nativeCleanup.listen(0,'127.0.0.1',r));
  const deniedCtx={...ctx,session:'routing-e2e-denied-cleanup',base:`http://127.0.0.1:${nativeCleanup.address().port}`};
  writeFileSync(receiptFor(deniedCtx.session),JSON.stringify({backend:'amux',profile,selected_profile:profile,identity:'old@example.test',native_started:true,previous_routes:[]}));
  const deniedCleanup=await request('stop',{},deniedCtx);
  prove('a genuine Native cleanup scope refusal retains the receipt',deniedCleanup.status===403&&existsSync(receiptFor(deniedCtx.session)));
  cleanupStatus=409;const releasedNative=await request('stop',{},deniedCtx);
  prove('confirmed Native ownership change retires only the owned receipt',!releasedNative.error&&!existsSync(receiptFor(deniedCtx.session)));
  await new Promise(r=>nativeCleanup.close(r));
  const identityCtx={...cdCtx,session:'routing-e2e-replacement-identity',identity:'old@example.test',chrome_identity:'old@example.test'};
  await request('start',{url:siteUrl+'/protected',profile},identityCtx);
  identityCtx.identity='new@example.test';identityCtx.chrome_identity='new@example.test';
  const newIdentity=await request('start',{url:siteUrl+'/protected',profile},identityCtx);
  prove('replacement preserves the newly selected identity after old cleanup',!newIdentity.error&&newIdentity.route.identity==='new@example.test');
  await request('stop',{},identityCtx);
  const persistent=await request('action',{action:'eval',script:'localStorage.getItem("route-local")'},cdCtx);
  prove('CDP authentication and storage survive SIGKILL',persistent.data?.result==='persisted');
  const native2=await request('start',{url:siteUrl+'/protected',profile,cdp_reason:'routing e2e opens an owner tab beside the route'},ctx);prove('native opened for no-replay test',native2.route?.backend==='amux');
  const busyCtx={...ctx,session:'routing-e2e-busy'};const joinCtx={...ctx,session:'routing-e2e-joiner'};const ownerExtra=await (await fetch(`http://127.0.0.1:${native2.cdp_port}/json/new?${encodeURIComponent(siteUrl+'/owner-extra')}`,{method:'PUT'})).json();const joined=await request('start',{url:siteUrl+'/protected',profile},joinCtx);prove('occupied native profile is joined in a tab of its own, not dropped to CDP',joined.route?.backend==='amux'&&joined.route.joined===true&&joined.route.attempts[0].verdict==='joined');await poll(async()=> (await getText(joinCtx)).includes('Authenticated route proof'));const joinTabs=async()=>(await (await fetch(`http://127.0.0.1:${native2.cdp_port}/json/list`)).json()).filter(t=>t.type==='page');const beforeStop=await joinTabs();prove('the joiner drove its own tab, not the owner\'s unbound one',beforeStop.some(t=>t.id===joined.target&&t.url.includes('/protected'))&&beforeStop.some(t=>t.id===ownerExtra.id&&t.url.includes('/owner-extra')),{joined:joined.target,tabs:beforeStop.map(t=>[t.id.slice(0,8),t.url])});const joinStop=await request('stop',{},joinCtx);const afterStop=await joinTabs();prove('a joiner stop closes its own tab and leaves the owner\'s tabs open',!afterStop.some(t=>t.id===joined.target)&&afterStop.some(t=>t.id===ownerExtra.id&&t.url.includes('/owner-extra')),{tabs:afterStop.map(t=>[t.id.slice(0,8),t.url])});prove('a joiner stop closes only its own tab',joinStop.joined===true&&joinStop.browser_left_running===true&&(await api(base,'/api/browser/status')).browsers.some(b=>b.profile===profile&&b.pid===native2.pid));const busy=await request('start',{url:siteUrl+'/protected',profile,join:false},busyCtx);prove('with join:false an occupied native profile uses an independent CDP copy',busy.route?.backend==='cdp'&&busy.route.attempts[0].status===409);await poll(async()=> (await getText(busyCtx)).includes('Authenticated route proof'));const current=await api(base,'/api/browser/status');prove('busy fallback preserves the original native process',current.browsers.some(b=>b.profile===profile&&b.pid===native2.pid));await request('stop',{},busyCtx);
  // Route receipt is native, but the proxy now faults action after submission.
  failActions=true;const handoffCtx={...ctx,base:cdCtx.base};const before=counter;
  const failed=await request('action',{action:'click',selector:'#submit'},handoffCtx);prove('uncertain action changes route without replay',failed.status===409&&failed.route?.backend==='cdp'&&counter===before);
  await api(base,'/api/browser/stop','POST',{profile,session},session);
  if(process.env.AMUX_ROUTING_CUA==='1') {
    const cuaCtx={...ctx,session:'routing-e2e-cua',base:cdCtx.base,config:{...primary,chrome_profile:'',allow_cua:true}};
    const cu=await request('start',{url:siteUrl+'/protected',profile},cuaCtx);writeFileSync(join(evidence,'cua-start.json'),JSON.stringify(cu,null,2));prove('two forced failures reach real CUA',cu.route?.backend==='cua'&&cu.route.attempts.filter(a=>a.verdict==='failed').length===2);
    const shot=await request('screenshot',{},cuaCtx);prove('CUA actual desktop screenshot',existsSync(shot.path));copyFileSync(shot.path,join(evidence,'cua-before.png'));
    // Observe Chromium through its relay only to identify pixel geometry. All
    // interactions below are the computer-server's native desktop input APIs.
    await poll(async()=>{const b=await request('screenshot',{},cuaCtx);return b.path;});
    const status=await api(base,'/api/computer/status');const sandbox=status.sandboxes.find(b=>b.lane===cuaCtx.session);const port=sandbox.chromium_devtools_port;
    const browser=await chromium.connectOverCDP(`http://127.0.0.1:${port}`);const p=browser.contexts()[0].pages().find(p=>p.url().startsWith(siteUrl));await p.waitForSelector('h1');prove('CUA transferred login accepted by real site',(await p.locator('h1').innerText())==='Authenticated route proof');
    const input=await p.locator('#proof').boundingBox();const button=await p.locator('#submit').boundingBox();const offset=await p.evaluate(()=>({x:screenX+(outerWidth-innerWidth)/2,y:screenY+outerHeight-innerHeight}));
    writeFileSync(join(evidence,'cua-geometry.json'),JSON.stringify({input,button,offset},null,2));
    const click=r=>request('action',{action:'click',x:r.x+r.width/2+offset.x,y:r.y+r.height/2+offset.y},cuaCtx);
    await click(input);await request('action',{action:'type',text:'cua'},cuaCtx);await click(button);await poll(async()=>submissions.includes('cua'));prove('CUA OS click/type reached HTTP server',submissions.includes('cua'));
    const after=await request('screenshot',{},cuaCtx);copyFileSync(after.path,join(evidence,'cua.png'));await browser.close();await request('stop',{},cuaCtx);
  }
  writeFileSync(join(evidence,'result.json'),JSON.stringify({verdict:'PASS',measured:true,n_considered:checks.length,checks,submissions,cua_tested:process.env.AMUX_ROUTING_CUA==='1'},null,2));console.log(`VERDICT: PASS (${checks.length} checks)`);
} catch(e) {writeFileSync(join(evidence,'result.json'),JSON.stringify({verdict:'FAIL',measured:true,n_considered:checks.length,checks,error:e.stack},null,2));throw e;}
finally {await request('stop',{}, {...ctx,session:'routing-e2e-cdp-two'}).catch(()=>{});await request('stop',{}, {...ctx,session:'routing-e2e-crashed-cleanup'}).catch(()=>{});await request('stop',{}, {...ctx,session:'routing-e2e-cua'}).catch(()=>{});await request('stop',{}, {...ctx,session:'routing-e2e-cdp'}).catch(()=>{});await request('stop',{},ctx).catch(()=>{});site.close();proxy?.close();await api(base,'/api/browser/stop','POST',{profile,session},session).catch(()=>{});}
