const fs=require('fs'),{execFileSync}=require('child_process');
const P=require('./node_modules/@betteroffice/pptx-native/index.js').PptxDocument,b=fs.readFileSync('in.pptx');
const yrs=us=>Buffer.from(execFileSync('v/bin/python',['yrs_hub.py'],{input:us.map(u=>'u '+Buffer.from(u).toString('base64')).join('\n')+'\ns \n'}).toString().trim().split('\n').pop(),'base64');
const A=P.openCollaborative(b,101),W=P.openCollaborative(b,202);
const find=(d,q)=>d.searchTextJson(JSON.stringify({query:q}));
let h;try{h=JSON.parse(find(A,'Alpha'));console.log('hit',JSON.stringify(h).slice(0,400))}catch(e){console.log('search',e.message)}
const m=(Array.isArray(h)?h:h.matches||h.results)[0],m2=(x=>(Array.isArray(x)?x:x.matches||x.results)[0])(JSON.parse(find(W,'Beta')));
const ins=(d,m,t)=>d.insertTextJson(JSON.stringify({...m,storyId:m.storyId||m.story,offset:m.start??0,index:m.start??0,text:t}));
try{ins(A,m,'HUMAN ');ins(W,m2,'WORKER ')}catch(e){console.log('insert',e.message);process.exit()}
const s=yrs([A.encodeStateAsUpdate(),W.encodeStateAsUpdate()]);const L=P.openCollaborative(b,303);
try{L.applyUpdateJson(s);A.applyUpdateJson(s);W.applyUpdateJson(s);const c=d=>[find(d,'HUMAN Alpha'),find(d,'WORKER Beta')].join('|');console.log(c(L)===c(A)&&c(L)===c(W)&&/HUMAN Alpha/.test(JSON.stringify(c(L)))?'PASS pptx':'CHECK',c(L).slice(0,400))}catch(e){console.log('FAIL pptx',e.message)}
