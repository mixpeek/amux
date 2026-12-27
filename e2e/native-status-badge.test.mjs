import {test} from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
const source=fs.readFileSync('crates/amux-dashboard/static/app.js','utf8');
// The badge reads the one client status function, _workerStatus.
const code=source.match(/^function _workStarting\(.*$/m)[0]+'\n'
 +source.slice(source.indexOf('function _workerStatus('),source.indexOf('function _sessStatusKey('))
 +source.slice(source.indexOf('const _LAND_STEPS = ['),source.indexOf('function _homeGroupedHtml('))   // the marks for how far its change has got
 +source.slice(source.indexOf('const _workerLifecyclePending ='),source.indexOf('function updatePeekStatus()'));
function badge(worker) {
 const ctx=vm.createContext({esc:String,escJs:String,_icon:n=>`<svg data-ic="${n}"></svg>`,_agentsChip:()=>'',_waitingTitle:()=>'',_waitingLabel:()=> 'needs input',_idleMovedTitle:()=>'',_idleMovedSuffix:()=>''});
 vm.runInContext(code,ctx);
 return ctx._workerExecutionBadge({name:'test-worker',...worker},{});
}
test('lifecycle overrides provider state and incomplete pause stays visible',()=>{
 assert.match(badge({lifecycle:'paused',running:false,status:'active'}),/>paused</);
 assert.match(badge({lifecycle:'paused',running:true,status:'active'}),/needs you · pause incomplete/);
 assert.match(badge({running:false,status:'active'}),/>idle · closed</);
});
test('a Work terminal reads starting until it runs, and stops saying so once a start has failed',()=>{
 assert.match(badge({work:true,running:false}),/>working · starting</);
 assert.doesNotMatch(badge({work:true,running:false,start_error:'tmux timed out'}),/>working · starting</);
 assert.doesNotMatch(badge({work:true,running:false,archived:true}),/>working · starting</);
 const now=Date.now()/1000;
 assert.match(badge({work:true,running:false,last_activity:now-5}),/>working · starting</);
 assert.doesNotMatch(badge({work:true,running:false,last_activity:now-600}),/>working · starting</);   // it died
});
test('every observed runtime state exposes inspectable status evidence',()=>{
 for(const status of ['active','idle','waiting','blocked','error','rate_limited']) {
   const html=badge({running:true,status});
   // The pill itself is the button (2026-09-27): no separate ⓘ.
   assert.match(html,/^<button type="button" class="status-badge/);
   assert.match(html,/_openStatusDetail\('test-worker'\)/);
   assert.doesNotMatch(html,/ⓘ/);
 }
});
test('the Enter chip sends the suggestion if one is showing, else presses Enter',()=>{
 const calls=[];const ctx=vm.createContext({peekSession:'pk',peekQuickKeys:k=>calls.push(['peek-key',k]),doKeys:(n,k)=>calls.push([n,k]),_submitSuggestion:(n,isPeek,fb)=>calls.push(['suggest',n,isPeek,fb])});
 vm.runInContext(source.slice(source.indexOf('function _chipAction('),source.indexOf('function renderChips(')),ctx);
 ctx._chipAction({action:'keys',value:'Enter'},'raw',false);
 ctx._chipAction({action:'keys',value:'Enter'},'',true);
 ctx._chipAction({action:'keys',value:'Up'},'raw',false);
 assert.deepEqual(calls,[['suggest','raw',false,'Enter'],['suggest','pk',true,'Enter'],['raw','Up']]);
});
for (const isolated of [true,false]) test(`empty Send on a${isolated?'n isolated':' normal'} lane asks the server for the suggestion before any bare Enter`,async()=>{
 const run=async reply=>{
  const calls=[];const ctx=vm.createContext({sessions:[{name:'raw',isolated}],API:'',APP_VER:'t',_gridPanes:{},_workerRenderer:()=>'terminal',_peekShowsTerminal:()=>true,
   showSendingIndicator(){},showToast:m=>calls.push('toast:'+m),amuxTrack(){},_refreshPeekSoon(){},setTimeout(){},
   peekQuickKeys:async k=>{calls.push('peek:'+k);return {accepted:true,effect:'unverified'};},
   doKeys:async(n,k)=>{calls.push(n+':'+k);return {accepted:true,effect:'unverified'};},
   fetch:async(url,o)=>{calls.push('POST '+url+' '+o.body);return {status:200,json:async()=>reply};}});
  vm.runInContext(source.slice(source.indexOf('async function _submitSuggestion('),source.indexOf('function _showSteerPrompt(')),ctx);
  await ctx._submitSuggestion('raw',false);
  return calls;
 };
 const sent=await run({ok:true,message:'sent'});
 assert.deepEqual(sent.slice(0,2),['POST /api/sessions/raw/send {"text":""}','toast:Sent suggestion']);
 assert.ok(!sent.includes('raw:Enter'),'a submitted suggestion must not also press Enter');
 const none=await run({ok:true,submission:'no_effect',message:'no suggestion found'});
 assert.deepEqual(none.slice(0,2),['POST /api/sessions/raw/send {"text":""}','raw:Enter']);
});
test('the worker-details header pill is the status-evidence button, with no separate info icon',()=>{
 const ctx=vm.createContext({esc:String,escJs:String,_icon:n=>`<svg data-ic="${n}"></svg>`,_agentsChip:()=>'',_waitingTitle:()=>'',_waitingLabel:()=> 'needs input',_idleMovedTitle:()=>'',_idleMovedSuffix:()=>''});
 vm.runInContext(code,ctx);
 const header=ctx._workerExecutionBadge({name:'test-worker',running:true,status:'idle'},{},{inspect:false});
 assert.doesNotMatch(header,/ⓘ/);
 assert.doesNotMatch(badge({running:true,status:'idle'}),/ⓘ/);
 assert.match(badge({running:true,status:'idle'}),/^<button type="button" class="status-badge idle"[^>]*_openStatusDetail[^>]*>idle<\/button>/);
 const peek=source.slice(source.indexOf('function updatePeekStatus()'),source.indexOf('function shellWords('));
 assert.match(peek,/_workerExecutionBadge\(s, runtimeBoard, \{ inspect: false \}\)/);
 assert.match(peek,/el\.onclick = \(\) => _openStatusDetail\(s\.name\)/);
 assert.match(peek,/el\.setAttribute\('role', 'button'\)/);
});

test('an idle worker whose change is on its way says how far it has got',()=>{
 const html=badge({running:true,status:'idle',landing:1,landing_step:{step:'in_line',place:3}});
 assert.match(html,/>working · landing</);
 assert.match(html,/aria-label="Step 2 of 3: checks, line, merge"/);
 assert.match(html,/In line to merge, 2 ahead/);
 assert.ok(html.indexOf('worker-journey')>html.indexOf('</button>'),'beside the pill, never inside it');
 assert.doesNotMatch(badge({running:true,status:'idle'}),/worker-journey/);
});
