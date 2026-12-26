#!/usr/bin/env python3
"""The whole Mixpeek lifecycle through MCP alone, against the live server (owner,
2026-12-25: "do the full mixpeek lifecycle via mcp ... confirming everything").

Reads the `mixpeek` entry of ~/.amux/mcp.json, the one amux hands every worker,
and makes a namespace of its own with a 2 hour life and a $1 daily budget:
bucket, collection, three notes, batch, documents, retriever, three searches
whose words are not in the notes, then deletes it and waits for the 404. Exits 1
naming the step that failed. The batch took 337 s when written.

    python3 scripts/mixpeek-mcp-lifecycle.py [seconds to wait for the batch] [--keep]
"""
import json,os,sys,subprocess,time,urllib.request,urllib.error
KEY=subprocess.run(['bash','-c','set -a; . ~/.amux/amux.env 2>/dev/null; printf %s "$MIXPEEK_API_KEY"'],capture_output=True,text=True).stdout
C=json.load(open(os.path.expanduser('~/.amux/mcp.json')))['mcpServers']['mixpeek']
def rpc(m,p=None):
    h={'Content-Type':'application/json','Accept':'application/json, text/event-stream','User-Agent':'mcp-eval'}
    h.update({k:v.replace('${MIXPEEK_API_KEY}',KEY) for k,v in C['headers'].items()})
    try: b=urllib.request.urlopen(urllib.request.Request(C['url'],json.dumps({'jsonrpc':'2.0','id':1,'method':m,'params':p or {}}).encode(),h),timeout=60).read().decode()
    except urllib.error.HTTPError as e: return {'error':{'code':e.code,'message':e.read().decode()[:400]}}
    d=[l[5:] for l in b.splitlines() if l.startswith('data:')]; return json.loads(d[-1] if d else b)
def call(n,a):
    t=time.time(); r=rpc('tools/call',{'name':n,'arguments':a}); dt=time.time()-t
    if 'error' in r: return False,r['error'],dt
    x=r['result']; txt=''.join(c.get('text','') for c in x['content'])
    try: txt=json.loads(txt)
    except ValueError: pass
    return not x.get('isError'),txt,dt

WAIT=int(next((a for a in sys.argv[1:] if a.isdigit()),'600'))
tag='amux-mcp-eval-%d'%int(time.time()); fail=[]
def step(n,a,show=lambda r:'' ,must=True):
    ok,r,t=call(n,a); print('%-20s %-4s %5.1fs %5dB %s'%(n,'ok' if ok else 'FAIL',t,len(json.dumps(r)),show(r) if ok else json.dumps(r)[:700]),flush=True)
    if not ok and must: fail.append(n); raise SystemExit
    return r if ok else None
ns=None
try:
    r=step('create_namespace',{'namespace_name':tag,'description':'amux MCP lifecycle eval, safe to delete','ttl_seconds':7200,'spend_budget':{'daily_usd':1,'monthly_usd':2},'feature_extractors':[{'name':'text_extractor','version':'v1'}]},lambda r:r['namespace_id']); ns=r['namespace_id']
    b=step('create_bucket',{'namespace_id':ns,'bucket_name':'notes','bucket_schema':{'properties':{'text':{'type':'text','required':True},'topic':{'type':'string'}}}},lambda r:r['bucket_id'])['bucket_id']
    c=step('create_collection',{'namespace_id':ns,'collection_name':'notes-text','source':{'type':'bucket','bucket_ids':[b]},'feature_extractor':{'name':'text_extractor','version':'v1','input_mappings':{'text':'text'},'field_passthrough':[{'source_path':'topic'}]}},lambda r:r['collection_id'])['collection_id']
    D={'volcano':'Molten rock rises through the crust and erupts as lava and ash from the mountain.','bread':'Knead the flour, water and yeast, let the dough rise, then bake the loaf until golden.','orbit':'The satellite circles the planet every ninety minutes, falling around it without landing.'}
    ids={}
    for k,v in D.items():
        o=step('upload_object',{'namespace_id':ns,'bucket_identifier':b,'topic':k,'blobs':[{'property':'text','type':'text','data':v}]},lambda r:r.get('object_id','')+' '+k,must=False)
        if o is None:
            o=step('upload_object',{'namespace_id':ns,'bucket_identifier':b,'blobs':[{'property':'text','type':'text','data':v}]},lambda r:r.get('object_id','')+' '+k)
        ids[o['object_id']]=k
    t=step('trigger_collection',{'namespace_id':ns,'collection_identifier':c},lambda r:json.dumps(r)[:300]); bid=t.get('batch_id')
    t0=time.time(); st=None
    while time.time()-t0<WAIT:
        ok,g,_=call('get_batch',{'namespace_id':ns,'bucket_identifier':b,'batch_id':bid}); st=g.get('status') if ok else json.dumps(g)[:200]
        if str(st).upper() in('COMPLETED','FAILED','CANCELED','COMPLETED_WITH_ERRORS'): break
        time.sleep(5)
    if str(st).upper()!='COMPLETED': fail.append('batch')
    print('batch',bid,st,'after %.0fs'%(time.time()-t0),flush=True)
    d=step('list_documents',{'namespace_id':ns,'collection_identifier':c,'limit':10},lambda r:'%d docs'%len(r.get('results',r.get('documents',[])))); docs=d.get('results',d.get('documents',[]))
    if len(docs)!=3: fail.append('documents')
    col=step('get_collection',{'namespace_id':ns,'collection_identifier':c},lambda r:'vector_indexes '+json.dumps(r.get('vector_indexes'))[:500])
    uri=col['vector_indexes'][0]['feature_uri']
    ri=step('create_retriever',{'namespace_id':ns,'retriever_name':'find-notes','collection_identifiers':[c],'input_schema':{'query':{'type':'text','required':True}},'stages':[{'stage_name':'search','config':{'stage_id':'feature_search','parameters':{'searches':[{'feature_uri':uri,'query':{'input_mode':'text','value':'{{INPUT.query}}'},'top_k':10}],'final_top_k':3}}}]},lambda r:json.dumps(r)[:200])
    ri=(ri.get('retriever') or ri)['retriever_id']
    good=0
    for q,w in(('how do mountains explode','volcano'),('recipe for baking a loaf','bread'),('object going around the earth in space','orbit')):
        e=step('execute_retriever',{'namespace_id':ns,'retriever_id':ri,'inputs':{'query':q},'skip_cache':True},lambda r:'%d hits'%len(r.get('documents',[]))); x=e['documents']
        top=x[0] if x else {}; hit=D[w][:20] in json.dumps(top); good+=hit; print('   %r -> top is %s: %s (score %s)'%(q,w,hit,top.get('score')))
    print('RETRIEVAL',good,'of 3 correct')
    if good<3: fail.append('retrieval')
finally:
    print('failed:',fail)
    if ns and '--keep' not in sys.argv:
        r=step('delete_namespace',{'namespace_identifier':ns,'force':True},lambda r:json.dumps(r)[:200],must=False)
        # Only the server's own 404 counts: any other failure is not proof.
        gone=False
        for i in range(30):
            time.sleep(4); ok,g,_=call('get_namespace',{'namespace_identifier':ns})
            gone=not ok and isinstance(g,dict) and g.get('status')==404
            if gone: break
        print('namespace gone:',gone,json.dumps(g)[:160])
        if not gone: fail.append('delete')
    sys.exit(1 if fail else 0)
