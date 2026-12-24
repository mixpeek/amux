const fs=require('fs'),{execFileSync}=require('child_process'),Y=require('yjs');
const X=require('./node_modules/@betteroffice/xlsx-native/index.js').XlsxDocument,b=fs.readFileSync('in.xlsx');
const mk=()=>{const A=X.openCollaborative(b,101),W=X.openCollaborative(b,202);A.editCellJson(JSON.stringify({sheet:0,row:1,col:2,input:'70'}));W.editCellJson(JSON.stringify({sheet:0,row:2,col:2,input:'90'}));return[A.encodeStateAsUpdate(),W.encodeStateAsUpdate()]};
const via={
 direct:u=>u,
 yjs:us=>{const d=new Y.Doc();us.forEach(u=>Y.applyUpdate(d,u));return[Y.encodeStateAsUpdate(d)]},
 yjs_nogc:us=>{const d=new Y.Doc({gc:false});us.forEach(u=>Y.applyUpdate(d,u));return[Y.encodeStateAsUpdate(d)]},
 yjs_mergeUpdates:us=>[Y.mergeUpdates(us)],
 yrs:us=>[Buffer.from(execFileSync('v/bin/python',['yrs_hub.py'],{input:us.map(u=>'u '+Buffer.from(u).toString('base64')).join('\n')+'\ns \n'}).toString().trim().split('\n').pop(),'base64')],
};
for(const k in via){for(const n of [1,2]){const L=X.openCollaborative(b,303);try{const us=via[k](mk().slice(0,n));us.forEach(u=>L.applyUpdateJson(u));L.recalculateJson();const v=r=>JSON.parse(L.cellJson(JSON.stringify({sheet:0,row:r,col:2})));console.log(k,'updates='+n,'OK',JSON.stringify([1,2,3].map(v)).slice(0,230),'bytes',us.map(u=>u.length).join())}catch(e){console.log(k,'updates='+n,'FAIL',e.message||e)}}}
