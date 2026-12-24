const fs=require('fs'),{spawn}=require('child_process'),rl=require('readline');
const X=require('./node_modules/@betteroffice/xlsx-native/index.js').XlsxDocument,E=require('./node_modules/@betteroffice/docx-native/index.js').EditSession;
let bad=0;const ck=(n,ok,x='')=>{if(!ok)bad++;console.log(ok?'PASS':'FAIL',n,x)};
function hub(){const p=spawn('v/bin/python',['yrs_hub.py'],{stdio:['pipe','pipe','inherit']});const q=[];rl.createInterface({input:p.stdout}).on('line',l=>q.shift()(l));
 const ask=(c,b)=>new Promise(r=>{q.push(r);p.stdin.write(c+' '+Buffer.from(b).toString('base64')+'\n')});
 return{put:async u=>{const r=await ask('u',u);if(r!=='ok')throw Error(r)},get:async sv=>Buffer.from(await ask('s',sv||[]),'base64'),end:()=>p.stdin.end()}}
const cell=(d,r,c)=>{const j=JSON.parse(d.cellJson(JSON.stringify({sheet:0,row:r,col:c})));return JSON.stringify(j)};
const edit=(d,r,c,v)=>d.editCellJson(JSON.stringify({sheet:0,row:r,col:c,input:v}));
(async()=>{
 { const h=hub(),b=fs.readFileSync('in.docx'),S=new E(1);S.seed_from_docx(b);const seed=S.encode_diff(new Uint8Array([0]));await h.put(seed);
  const mk=async i=>{const s=new E(i);s.open_docx(b,false);s.apply_update(await h.get());return s};
  const A=await mk(101),W=await mk(202);const P=JSON.parse(A.paragraphs('body'));console.log('  paras:',JSON.stringify(P).slice(0,260));
  const id=p=>p.paraId||p.para_id||p.id;
  A.insert_text('body',id(P[0]),0,'HUMAN ');W.insert_text('body',id(P[1]),0,'WORKER ');
  await h.put(A.encode_diff(W.encode_state_vector()));await h.put(W.encode_diff(A.encode_state_vector()));
  A.apply_update(await h.get(A.encode_state_vector()));W.apply_update(await h.get(W.encode_state_vector()));const L=await mk(303);
  const t=s=>JSON.stringify(s.paragraphs('body'));
  ck('docx: human = worker = late joiner',t(A)===t(W)&&t(A)===t(L));
  ck('docx: both edits present',/HUMAN/.test(t(L)+L.search_text('HUMAN',true))&&L.search_text('WORKER Beta',true).length>4&&L.search_text('HUMAN Alpha',true).length>4,L.search_text('HUMAN Alpha',true).slice(0,120));
  h.end(); }
 console.log('failures',bad);
})().catch(e=>{console.log('ERROR',e);process.exit(1)});
