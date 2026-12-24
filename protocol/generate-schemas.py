#!/usr/bin/env python3
"""Regenerate v1 parameter schemas and representative request fixtures.

Maintain these declarations alongside typed Rust handlers. The contract test
checks every fixture and all allowed/required parameter names against this file's
output. Additional semantic restrictions remain in the Rust handlers.
"""
import base64
import hashlib
import json
from pathlib import Path
ROOT = Path(__file__).resolve().parent / 'v1'
def obj(properties=None, required=()):
    return {'type':'object','additionalProperties':False,'properties':properties or {},'required':list(required)}
def arr(items, **kw):return {'type':'array','items':items,**kw}
def ref(name):return {'$ref':'#/$defs/'+name}
def uint(minimum=0):return {'type':'integer','minimum':minimum,'maximum':18446744073709551615}
UUID={'type':'string','format':'uuid','pattern':'^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'}
STRING={'type':'string'};BOOL={'type':'boolean'};TEXT={'type':'string','minLength':1}
OID=obj({'algorithm':{'const':'sha1'},'hex':{'type':'string','pattern':'^[0-9a-f]{40}$'}},['algorithm','hex'])
COMMIT=obj({'name':TEXT,'email':TEXT,'message':{'type':'string','maxLength':65536}},['name','email','message'])
AUTHOR=obj({'name':TEXT,'email':TEXT},['name','email'])
CHECKPOINT_COMMIT=obj(dict(COMMIT['properties'],author={'anyOf':[AUTHOR,{'type':'null'}]}),COMMIT['required'])
BINDING_PROPERTIES={'identity':TEXT,'mode':{'enum':['central','worker']},'binding_generation':uint(1),'object_format':{'const':'sha1'},'allowed_refs':arr(STRING),'allowed_targets':arr(STRING),'allowed_target_prefixes':arr({'type':'string','pattern':'^refs/heads/.+/$'}),'remote_url':{'type':['string','null']},'credential_profile':{'type':['string','null']},'allow_file_transport':BOOL,'feature_profile':{'enum':[None,'no_attributes_v1','lfs_v1']}}
binding=obj(BINDING_PROPERTIES,['identity','mode'])
fullbinding=obj(dict(BINDING_PROPERTIES,repository_id=ref('uuid')),['repository_id','identity','mode','binding_generation','object_format'])
defs={'uuid':UUID,'oid':OID,'commit':COMMIT,'checkpoint_commit':CHECKPOINT_COMMIT,'binding':binding,'replacement_binding':fullbinding,'empty':obj()}
ops={}
def add(name,schema):key=name.replace('.','_').replace('-','_');defs[key]=schema;ops[name]=key
for op in ['capabilities','service.metrics','doctor','repo.show']:add(op,obj())
ADMISSION_LIMITS=['max_child_waiters','max_connections','max_admitted_requests','max_read_requests','max_sync_requests','max_mutation_requests','max_heavy_operations']
add('service.limits',obj({name:uint() for name in ADMISSION_LIMITS}))
add('repo.register',{'oneOf':[ref('binding'),obj({'binding':ref('binding')},['binding'])]})
add('repo.binding-update',obj({'binding':ref('replacement_binding'),'reason':TEXT},['binding','reason']))
add('repo.sync',obj({'refs':arr(STRING)}))
add('repo.retain_ref',obj({'ref':{'type':'string','pattern':'^refs/heads/'}},['ref']))
add('repo.observation',obj({'refs':arr(STRING),'max_age_ms':{'type':'integer'}}))
add('submodules',obj({'commit':ref('oid')},['commit']))
add('inspect',obj({'oid':ref('oid')},['oid']))
tree_entry=obj({'encoding':{'enum':['utf8','hex']},'value':{'type':'string','minLength':1,'maxLength':8192}},['encoding','value'])
tree=obj({'oid':ref('oid'),'limit':uint(),'recursive':BOOL,'entry':tree_entry},['oid'])
tree['allOf']=[{'if':{'required':['entry']},'then':{'required':['limit'],'properties':{'limit':{'const':1}},'not':{'required':['recursive']}}}]
add('tree',tree)
add('diff',obj({'base':ref('oid'),'target':ref('oid'),'limit':uint()},['base','target']))
add('diff.patch',obj({'base':ref('oid'),'target':ref('oid'),'max_bytes':uint(1)},['base','target']))
patch_path={'oneOf':[{'type':'string','minLength':1,'maxLength':4096},obj({'encoding':{'const':'hex'},'value':{'type':'string','minLength':2,'maxLength':8192}},['encoding','value'])]}
add('diff.patch.paths',obj({'base':ref('oid'),'target':ref('oid'),'paths':arr(patch_path,maxItems=2048),'selection_sha256':{'type':'string','minLength':64,'maxLength':64},'max_bytes':{'type':'integer','minimum':1,'maximum':4194304}},['base','target','paths','selection_sha256']))
add('blob',obj({'commit':ref('oid'),'path':TEXT,'max_bytes':{'type':'integer','minimum':1,'maximum':1048576}},['commit','path','max_bytes']))
add('lfs.inventory',obj({'commit':ref('oid')},['commit']))
sha256={'type':'string','pattern':'^[0-9a-f]{64}$'}
defs['lfs_source']={'oneOf':[
    obj({'kind':{'const':'observation'},'observation_id':ref('uuid'),'ref':TEXT}, ['kind','observation_id','ref']),
    obj({'kind':{'const':'retention'},'retention_handle':ref('uuid')}, ['kind','retention_handle'])
]}
lfs_fetch={'commit':ref('oid'),'inventory_sha256':sha256,'source':ref('lfs_source')}
add('lfs.fetch',obj(lfs_fetch,lfs_fetch))
lfs_read=obj(dict(lfs_fetch,sha256=sha256,size=uint(),attempt_id=ref('uuid')),[*lfs_fetch,'sha256'])
lfs_read['allOf']=[{'if':{'required':['attempt_id']},'then':{'required':['size']}}]
add('lfs.read',lfs_read)
add('lfs.probe',obj())
add('contains',obj({'ancestor':ref('oid'),'descendant':ref('oid')},['ancestor','descendant']))
item={'oneOf':[obj({'operation':{'const':op},'params':ref(ops[op])},['operation','params']) for op in ['inspect','tree','diff','contains']]}
add('query.batch',obj({'items':arr(item,maxItems=100)},['items']))
add('workspace.create',obj({'base':ref('oid')},['base']))
add('workspace.inspect',obj({'workspace_id':ref('uuid')},['workspace_id']))
checks={'workspace_id':ref('uuid'),'expected_generation':uint(1),'expected_head':ref('oid'),'quiescent':{'const':True}}
add('workspace.checkpoint',obj(dict(checks,mode={'enum':['head','all']},commit={'anyOf':[ref('checkpoint_commit'),{'type':'null'}]}),checks))
add('workspace.retire',obj(checks,checks))
add('workspace.snapshot',obj(checks,checks))
add('artifact.export',obj({'source':ref('oid'),'base':ref('oid'),'retention_handle':ref('uuid'),'confirmed_prerequisites':arr(ref('oid')),'reference_only':BOOL,'caller_correlation':{}},['source','base','retention_handle']))
artifact_import=obj({'artifact_handle':ref('uuid'),'attempt_id':ref('uuid'),'base':ref('oid'),'source':ref('oid'),'task_ref':TEXT,'try_ref':{'anyOf':[TEXT,{'type':'null'}]}},['artifact_handle'])
artifact_import['allOf']=[{'if':{'anyOf':[{'required':[key]} for key in ('attempt_id','base','source','task_ref','try_ref')]},
    'then':{'required':['attempt_id','base','source','task_ref']}}]
add('artifact.import',artifact_import)
pin_fields=['parent_repository_id','parent_commit','modules_blob_oid','path','old_oid','child_repository_id','child_binding_generation','delivered_oid','delivery_receipt_id']
defs['pin_update']=obj({'parent_repository_id':ref('uuid'),'parent_commit':ref('oid'),'modules_blob_oid':ref('oid'),'path':{'type':'string','minLength':1,'maxLength':4096},'old_oid':ref('oid'),'child_repository_id':ref('uuid'),'child_binding_generation':uint(1),'delivered_oid':ref('oid'),'delivery_receipt_id':ref('uuid')},pin_fields)
add('candidate.create',obj({'base':ref('oid'),'sources':arr(obj({'oid':ref('oid'),'retention_handle':ref('uuid')},['oid','retention_handle']),maxItems=64),'commit':ref('commit'),'merge_profile':{'const':'git-ort-v1'},'supersedes':{'anyOf':[ref('uuid'),{'type':'null'}]},'pin_update':ref('pin_update')},['base','sources','commit']))
add('candidate.show',obj({'candidate_id':ref('uuid')},['candidate_id']))
publish_params = obj({
    'candidate_id': ref('uuid'),
    'source_ref': {'type': 'string', 'pattern': '^refs/heads/'},
    'expected_source': dict(ref('oid'), description='Exact commit expected on source_ref before publishing.'),
    'target': {'type': 'string', 'pattern': '^refs/heads/'},
    'expected_old': dict(ref('oid'), description='Exact old commit; forty zeroes requires the target branch to be absent.'),
    'update': {'enum': ['fast_forward', 'replace'], 'description': 'replace is limited to allowed_target_prefixes branches and swaps the branch under the exact expected_old lease.'},
}, ['target', 'expected_old'])
publish_params['oneOf'] = [
    {'required': ['candidate_id'], 'not': {'anyOf': [{'required': ['source_ref']}, {'required': ['expected_source']}]}},
    {'required': ['source_ref'], 'not': {'required': ['candidate_id']}},
]
add('publish', publish_params)
add('ref.delete',obj({'ref':{'type':'string','pattern':'^refs/heads/','description':'Branch under an allowed_target_prefixes namespace; exact allowed_targets and allowed_refs are never deletable.'},'expected_old':{'anyOf':[ref('oid'),{'type':'null'}],'description':'Exact old commit lease; null deletes whatever head is observed.'},'remote':dict(BOOL,description='Also delete the branch on the authoritative remote under the expected_old lease.')},['ref','expected_old','remote']))
add('operation.show',obj({'target_operation_id':ref('uuid')},['target_operation_id']))
target={'target_operation_id':ref('uuid'),'expected_generation':uint(1)}
add('operation.reconcile',obj(target,target))
evidence={'oneOf':[TEXT,{'type':'object','minProperties':1}]}
resolve=dict(target,disposition={'enum':['abandon','permit_new_operation']},reason=TEXT,old_publishers_stopped={'const':True},evidence=evidence)
add('operation.resolve',obj(resolve,resolve))
add('retention.inspect',obj({'handle_id':{'anyOf':[ref('uuid'),{'type':'null'}]},'after':{'anyOf':[ref('uuid'),{'type':'null'}]},'limit':uint(1)}))
retref=obj({'name':STRING,'oid':{'type':'string','pattern':'^[0-9a-f]{40}$'}},['name','oid'])
add('retention.release',obj({'handle_id':ref('uuid'),'expected_generation':uint(1),'refs':arr(retref),'reason':TEXT},['handle_id','expected_generation','refs','reason']))
add('repo.cache-evict',obj({'expected_storage_generation':uint(1),'reconstructible':{'const':True},'reason':TEXT},['expected_storage_generation','reconstructible','reason']))
add('maintenance',obj({'kind':{'enum':['indexes','repack','lfs',None]}}))
clear={'expected_incarnation':ref('uuid'),'reason':TEXT,'evidence':evidence,'old_environment_stopped':{'const':True}}
add('recovery.clear-fence',obj(clear,clear))
add('repo.retain_commit',{
    'type':'object','additionalProperties':False,'required':['repository_identity','commit'],
    'properties':{'repository_identity':TEXT,'commit':{'$ref':'request.schema.json#/$defs/object_id'},'ref':{'type':'string','pattern':'^refs/heads/'},'retention_handle':{'type':'string','format':'uuid'}},
    'oneOf':[{'required':[source],'not':{'required':[other]}} for source,other in [('ref','retention_handle'),('retention_handle','ref')]],
})
operations={'$schema':'https://json-schema.org/draft/2020-12/schema','title':'aq-git v1 operation parameters','$defs':defs}
(ROOT/'operations.schema.json').write_text(json.dumps(operations,indent=2)+'\n')
def write_request_schema():
    request=json.loads((ROOT/'request.schema.json').read_text())
    request['allOf']=[rule for rule in request['allOf'] if 'properties' not in rule.get('then',{}) or 'params' not in rule['then']['properties']]
    for op,key in ops.items():
        then={'properties':{'params':{'$ref':f'operations.schema.json#/$defs/{key}'}}}
        if defs[key].get('required') or 'oneOf' in defs[key]:then['required']=['params']
        if op in ('diff.patch.paths', 'submodules', 'lfs.inventory', 'lfs.fetch', 'lfs.read'):
            then['required'] += ['repository_id','expected_binding_generation']
            then['properties'].update(repository_id={'type':'string'},expected_binding_generation=uint(1))
        request['allOf'].append({'if':{'properties':{'operation':{'const':op}},'required':['operation']},'then':then})
    (ROOT/'request.schema.json').write_text(json.dumps(request,indent=2)+'\n')

write_request_schema()
# Literal deterministic fake IDs/OIDs; these are wire examples, not live resources.
uid='11111111-1111-4111-8111-111111111111';handle='22222222-2222-4222-8222-222222222222';operation='33333333-3333-4333-8333-333333333333'
oid={'algorithm':'sha1','hex':'a'*40};other={'algorithm':'sha1','hex':'b'*40};commit={'name':'Fixture','email':'fixture@example.test','message':'Explicit metadata'}
params={op:{} for op in ops}
params.update({'repo.register':{'binding':{'identity':'fixture','mode':'worker','binding_generation':1}},'repo.binding-update':{'binding':dict(identity='fixture',mode='worker',repository_id=uid,binding_generation=2,object_format='sha1'),'reason':'adopt caller generation'},'ref.delete':{'ref':'refs/heads/aq/'+handle,'expected_old':oid,'remote':True},'repo.retain_ref':{'ref':'refs/heads/main'},'inspect':{'oid':oid},'tree':{'oid':oid,'limit':100},'diff':{'base':oid,'target':other,'limit':100},'diff.patch':{'base':oid,'target':other,'max_bytes':4194304},'blob':{'commit':oid,'path':'.aq/research/output.json','max_bytes':1048576},'contains':{'ancestor':oid,'descendant':other},'query.batch':{'items':[{'operation':'contains','params':{'ancestor':oid,'descendant':other}}]},'workspace.create':{'base':oid},'workspace.inspect':{'workspace_id':handle},'workspace.checkpoint':{'workspace_id':handle,'expected_generation':1,'expected_head':oid,'quiescent':True,'mode':'all','commit':commit},'workspace.retire':{'workspace_id':handle,'expected_generation':2,'expected_head':oid,'quiescent':True},'artifact.export':{'source':other,'base':oid,'retention_handle':handle},'artifact.import':{'artifact_handle':handle},'candidate.create':{'base':oid,'sources':[{'oid':other,'retention_handle':handle}],'commit':commit},'candidate.show':{'candidate_id':handle},'publish':{'candidate_id':handle,'target':'refs/heads/main','expected_old':oid},'operation.show':{'target_operation_id':handle},'operation.reconcile':dict(target_operation_id=handle,expected_generation=1),'operation.resolve':dict(target_operation_id=handle,expected_generation=1,disposition='abandon',reason='old publisher stopped',old_publishers_stopped=True,evidence={'fixture':'process cleanup complete'}),'retention.release':dict(handle_id=handle,expected_generation=1,refs=[{'name':f'refs/aq-git/checkpoints/{handle}','oid':'a'*40}],reason='handoff acknowledged'),'repo.cache-evict':dict(expected_storage_generation=1,reconstructible=True,reason='rehydratable cache'),'recovery.clear-fence':dict(expected_incarnation=handle,reason='environment stopped',evidence={'fixture':'cleanup complete'},old_environment_stopped=True)})
params['submodules']={'commit':oid}
admission_limits=dict(zip(ADMISSION_LIMITS,[64,64,64,32,32,8,0]))
params['service.limits']=admission_limits
params['workspace.snapshot']={'workspace_id':handle,'expected_generation':1,'expected_head':oid,'quiescent':True}
sample_asset=b'fixture asset\n'
asset_sha=hashlib.sha256(sample_asset).hexdigest()
lfs_inventory=dict(repository_id=uid,binding_generation=1,commit=oid,tree=other,
    entries=[dict(path={'encoding':'utf8','value':'design/brand logo.bin'},mode='100644',blob_oid=other,sha256=asset_sha,size=len(sample_asset))],
    objects=[dict(sha256=asset_sha,size=len(sample_asset))],
    totals=dict(entries=1,unique_objects=1,unique_bytes=len(sample_asset)))
inventory_sha=hashlib.sha256(json.dumps(lfs_inventory,sort_keys=True,separators=(',',':')).encode()).hexdigest()
lfs_inventory['inventory_sha256']=inventory_sha
params['lfs.inventory']={'commit':oid}
params['lfs.fetch']=dict(commit=oid,inventory_sha256=inventory_sha,source={'kind':'observation','observation_id':handle,'ref':'refs/heads/main'})
params['lfs.read']=dict(params['lfs.fetch'],sha256=asset_sha)
params['repo.retain_commit']={'repository_identity':'child-project','commit':oid,'ref':'refs/heads/main'}
paths=['hello','unchanged']
selection_sha256=hashlib.sha256(b''.join(path.encode() + bytes(1) for path in sorted(paths))).hexdigest()
params['diff.patch.paths']=dict(params['diff.patch'],paths=paths,selection_sha256=selection_sha256)
mutations={'repo.register','repo.binding-update','repo.sync','repo.retain_ref','repo.retain_commit','ref.delete','repo.cache-evict','workspace.create','workspace.checkpoint','workspace.retire','workspace.snapshot','artifact.export','artifact.import','lfs.fetch','candidate.create','publish','operation.reconcile','operation.resolve','retention.release','maintenance','recovery.clear-fence'}
rootops={'lfs.probe','capabilities','service.metrics','service.limits','doctor','recovery.clear-fence'}
def example_request(op):
    envelope = dict(protocol_version=1, request_id=op+'-example', operation=op, params=params[op])
    if op not in rootops:
        envelope['repository_id'] = uid
    if op in mutations:
        envelope['operation_id'] = operation
        if op not in rootops:
            envelope['expected_binding_generation'] = 0 if op == 'repo.register' else 1
    if op in ('diff.patch.paths', 'submodules', 'lfs.inventory', 'lfs.fetch', 'lfs.read'):
        envelope['expected_binding_generation'] = 1
    return envelope

def write_request_examples():
    for op in ops:
        name = op.replace('.', '-')
        (ROOT/'examples'/f'{name}.request.json').write_text(json.dumps(example_request(op), indent=2)+'\n')

write_request_examples()
print(f'Generated schemas and {len(ops)} request examples')
# Representative decoded responses use the same deterministic fixture identities.
at='2026-10-30T00:00:00Z'
binding_result=dict(repository_id=uid,identity='fixture',mode='worker',binding_generation=1,object_format='sha1',allowed_refs=[],allowed_targets=[],remote_url=None,credential_profile=None,allow_file_transport=False,feature_profile=None)
observation=dict(observation_id=handle,binding_generation=1,refs={'refs/heads/main':'a'*40},started_at=at,completed_at=at,started_at_ms=1793318400000,completed_at_ms=1793318400000,covered_refs=['refs/heads/main'],last_refresh_error=None)
workspace=dict(workspace_id=handle,repository_id=uid,binding_generation=1,generation=1,base='a'*40,path=f'/runtime/workspaces/{handle}',lifecycle='active',allocating_operation=handle,last_checkpoint=None,retiring_operation=None,config_digest='c'*64)
retention=dict(version=1,id=handle,repository_id=uid,binding_generation=1,generation=1,resource='checkpoint',refs=[{'name':f'refs/aq-git/checkpoints/{handle}','oid':'a'*40}],state='active',dependencies=[],release_operation=None,release_reason=None)
manifest=dict(format_version=1,repository_id=uid,repository_identity='fixture',binding_generation=1,transfer_id=handle,object_format='sha1',base=oid,source=other,prerequisites=[],bundle_size=128,bundle_sha256='c'*64,producer_installation_id=operation,reference_only=False,caller_correlation={})
candidate=dict(candidate_id=handle,state='ready',base=oid,sources=[{'oid':other,'retention_handle':handle}],merge_profile='git-ort-v1',git_version='git version 2.43.0',commit=commit,supersedes=None,candidate=other,clean_prefix=other,conflict_step=None,conflicting_paths=[],conflict_paths_truncated=False,conflict_path_count=0,retention_handle=handle)
results={
 'submodules':dict(repository_id=uid,repository_identity='fixture',binding_generation=1,commit=oid,gitmodules_blob=other,entries=[dict(path='deps/shared',oid=other,name='shared',declaration=dict(path='deps/shared',url='../child.git'))]),
 'capabilities':dict(protocol_version=1,state_format_version=1,operations=list(ops),git={'checkpoint_author':True,'direct_submodules':'committed_declarations_v1','gitlink_protection':'authorized_pin_update_v1','historical_child_retention':'authorized_commit_v1','feature_profiles':['no_attributes_v1','lfs_v1'],'lfs':{'pointer_discovery':True,'smudge':False,'fetch':True,'read':'verified_raw_v1','push':True,'source_exchange':'verified_range_v1','source_inventory':'retained_revision_v1'}},limits=dict(diff_patch_bytes=4194304,diff_patch_max_paths=2048,diff_patch_path_bytes=65536,lfs_inventory_bytes=4194304,lfs_pointer_bytes=1024),performance_acceptance='not_certified'),
 'service.metrics':dict(git=dict(spawns=0,active=0,duration_micros=0,output_bytes=0,timeouts=0,output_limits=0),queries=dict(cache_bytes=0,cache_entries=0,object_exchanges=0)),
 'service.limits':admission_limits,
 'doctor':dict(state_format=1,inspected_operations=0,inspection_limit=1000,findings=[],process_incarnation=None),
 'repo.register':binding_result,'repo.show':binding_result,'repo.binding-update':dict(binding_result,binding_generation=2),
 'repo.sync':observation,'repo.observation':observation,
 'repo.retain_ref':dict(ref='refs/heads/main',head=oid,retention_handle=handle,synced_at_ms=1793318400000),
 'repo.retain_commit':dict(repository_id=uid,repository_identity='child-project',binding_generation=1,commit=oid,retention_handle=operation),
 'inspect':dict(oid=oid,tree=other,parents=[],author={'encoding':'utf8','value':'Fixture <fixture@example.test> 1700000000 +0000'},committer={'encoding':'utf8','value':'Fixture <fixture@example.test> 1700000000 +0000'},message={'encoding':'utf8','value':'Explicit metadata\n'}),
 'tree':dict(entries=[dict(mode='100644',type='blob',oid=other,path={'encoding':'utf8','value':'hello'})],truncated=False),
 'diff':dict(entries=[dict(status='M',path={'encoding':'utf8','value':'hello'})],truncated=False),
 'diff.patch':dict(format='git_diff_binary_full_index_v1',base=oid,target=other,size=169,sha256='09e8aa0c64a80fc5a0e33cf2310590e022a9e2a4efde0f7339ae9248d5928403',patch={'encoding':'base64','value':'ZGlmZiAtLWdpdCBhL2hlbGxvIGIvaGVsbG8KaW5kZXggYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYWFhYS4uYmJiYmJiYmJiYmJiYmJiYmJiYmJiYmJiYmJiYmJiYmJiYmJiYmJiYiAxMDA2NDQKLS0tIGEvaGVsbG8KKysrIGIvaGVsbG8KQEAgLTEgKzEgQEAKLW9uZQordHdvCg=='}),
 'blob':dict(oid=other,size=12,content_base64='eyJvayI6dHJ1ZX0K'),
 'lfs.inventory':lfs_inventory,
 'lfs.fetch':dict(repository_id=uid,binding_generation=1,commit=oid,inventory_sha256=inventory_sha,verified_objects=1,verified_bytes=len(sample_asset)),
 'lfs.read':dict(repository_id=uid,binding_generation=1,commit=oid,inventory_sha256=inventory_sha,sha256=asset_sha,size=len(sample_asset),encoding='raw'),
 'lfs.probe':dict(git_version='git version 2.56.0',git_lfs_version='git-lfs/3.6.1 (GitHub; linux amd64; go 1.23.3; git ea47a34b)',strict_pointer=True),
 'contains':dict(contains=False,semantics='strict_commit_ancestry_v1'),
 'query.batch':dict(items=[dict(ok=True,result=dict(contains=False,semantics='strict_commit_ancestry_v1'))]),
 'workspace.create':workspace,'workspace.inspect':dict(workspace=workspace,head=oid,clean=True,status_encoding='hex',status=''),
 'workspace.checkpoint':dict(workspace_id=handle,workspace_generation=2,source=other,retention_handle=handle,unchanged=False),
 'workspace.snapshot':dict(artifact_handle=operation,bundle=f'artifacts/{operation}/snapshot.bundle',workspace_id=handle,workspace_generation=1,base=oid,head=oid,snapshot=other,tree={'algorithm':'sha1','hex':'c'*40},ref='refs/aq-git/snapshot',prerequisites=[oid],bundle_size=256,bundle_sha256='e'*64),
 'workspace.retire':dict(workspace,lifecycle='retired',generation=3,retiring_operation=operation,last_checkpoint=handle),
 'artifact.export':dict(artifact_handle=handle,manifest=manifest,retention_handle=handle),
 'artifact.import':dict(receiver_installation_id=operation,repository_id=uid,binding_generation=1,transfer_id=handle,source=other,retention_handle=handle,manifest_digest='d'*64,accepted_at=at,retention_state='active',historical=False),
 'candidate.create':candidate,'candidate.show':candidate,
 'publish':dict(outcome='applied',target='refs/heads/main',old=oid,new=other,acknowledged_at=at),
 'ref.delete':dict(outcome='deleted',ref='refs/heads/aq/'+handle,old=oid,remote=dict(requested=True,outcome='deleted'),local=dict(outcome='deleted')),
 'operation.show':dict(version=1,id=handle,payload={'operation':'publish'},payload_hash='d'*64,generation=3,status='complete',result=dict(outcome='already_present',observed_target=other,observed_at=at,caused_by_this_operation=False),error=None,created_at_ms=1793318400000,phase='terminal',metadata={},created_at=at,updated_at=at),
 'operation.reconcile':dict(target_operation_id=handle,resolution=dict(outcome='already_present',observed_target=other,observed_at=at,caused_by_this_operation=False)),
 'operation.resolve':dict(target_operation_id=handle,resolution=dict(outcome='resolved',disposition='abandon',reason='old publishers stopped',evidence='fixture cleanup complete',resolved_at=at,historical_remote_effect='unknown')),
 'retention.inspect':dict(handles=[retention],next_after=None),'retention.release':dict(retention,state='released',generation=3,release_operation=operation,release_reason='handoff acknowledged'),
 'repo.cache-evict':dict(format_version=1,storage_generation=2,lifecycle='absent',operation_id=operation),
 'maintenance':dict(kind='indexes',pruned=False),
 'recovery.clear-fence':dict(cleared_incarnation=handle,local_cleanup_attested=True,remote_effects_resolved=False),
}
patch=base64.b64decode(results['diff.patch']['patch']['value'])
results['diff.patch.paths']=dict(results['diff.patch'],repository_id=uid,binding_generation=1,selection_sha256=selection_sha256,size=len(patch),sha256=hashlib.sha256(patch).hexdigest())
def write_response_examples():
    for op,result in results.items():
        response=dict(protocol_version=1,request_id=op+'-example',ok=True,result=result)
        if op in mutations:response.update(operation_id=operation,operation_state='complete')
        (ROOT/'examples'/f'{op.replace(".","-")}.response.json').write_text(json.dumps(response,indent=2)+'\n')

write_response_examples()
stream_header=dict(protocol_version=1,request_id='lfs.read-example',ok=True,result=results['lfs.read'])
(ROOT/'examples'/'lfs-read.stream').write_bytes(json.dumps(stream_header,separators=(',',':')).encode()+b'\n'+sample_asset)
errors=['unsupported_protocol','unsupported_feature','state_busy','state_incompatible','binding_conflict','idempotency_conflict','object_unavailable','observation_stale','prerequisite_missing','artifact_invalid','workspace_dirty','workspace_changed','conflicted','target_moved','operation_indeterminate','limit_exceeded','deadline_exceeded','overloaded','io_error','recovery_blocked','binding_in_use','retention_in_use','retention_released','not_found','not_a_file','too_large','invalid_path','lfs_pointer_invalid','lfs_pointer_inconsistent','lfs_scope_denied','lfs_inventory_mismatch','lfs_object_unavailable','lfs_object_corrupt','lfs_credentials_unavailable','lfs_grant_revoked','lfs_remote_denied','invalid_submodules']
error_dir=ROOT/'examples/errors';error_dir.mkdir(exist_ok=True)
for code in errors:
    retry='safe_same_operation' if code in ['overloaded','state_busy','io_error','state_io','deadline_exceeded'] else 'refresh_inputs' if code in ['binding_conflict','target_moved','workspace_changed','object_unavailable','observation_stale','prerequisite_missing','generation_conflict'] else 'reconcile_first' if code=='operation_indeterminate' else 'manual'
    response=dict(protocol_version=1,request_id='error-example',ok=False,error=dict(code=code,message=code.replace('_',' ').capitalize(),details={},retry=retry))
    (error_dir/f'{code}.json').write_text(json.dumps(response,indent=2)+'\n')

# Additional supported request forms.
for name, operation_name, parameters in [
    ('artifact-import-source-exchange', 'artifact.import', dict(artifact_handle=handle,attempt_id=uid,base=oid,source=other,task_ref='refs/heads/aq/task',try_ref='refs/heads/aq-try/'+uid)),
    ('workspace-checkpoint-author', 'workspace.checkpoint', dict(params['workspace.checkpoint'],commit=dict(commit,author={'name':'Task Author','email':'author@example.test'}))),
    ('repo-register-authenticated', 'repo.register', {'identity':'fixture','mode':'central','remote_url':'https://github.com/example/project.git','credential_profile':'github-project','allowed_refs':['refs/heads/main'],'allowed_targets':['refs/heads/main','refs/heads/new']}),
    ('repo-register-lfs', 'repo.register', {'identity':'fixture','mode':'central','remote_url':'https://github.com/example/project.git','allowed_refs':['refs/heads/main'],'allowed_targets':['refs/heads/main'],'feature_profile':'lfs_v1'}),
    ('publish-new-branch', 'publish', {'candidate_id':handle,'target':'refs/heads/new','expected_old':{'algorithm':'sha1','hex':'0'*40}}),
    # Pull-request head namespaces: create or replace refs/heads/aq/* under an exact lease.
    ('repo-register-target-prefixes', 'repo.register', {'identity':'fixture','mode':'central','remote_url':'https://github.com/example/project.git','credential_profile':'github-project','allowed_refs':['refs/heads/main'],'allowed_targets':['refs/heads/main'],'allowed_target_prefixes':['refs/heads/aq/']}),
    ('publish-replace-head', 'publish', {'candidate_id':handle,'target':'refs/heads/aq/'+handle,'expected_old':{'algorithm':'sha1','hex':'a'*40},'update':'replace'}),
    ('publish-branch', 'publish', {'source_ref':'refs/heads/aq/'+handle,'expected_source':other,'target':'refs/heads/aq/'+handle,'expected_old':{'algorithm':'sha1','hex':'0'*40}}),
]:
    request = dict(protocol_version=1, request_id=name+'-example', operation=operation_name, repository_id=uid, operation_id=operation, expected_binding_generation=0 if operation_name=='repo.register' else 1, params=parameters)
    (ROOT/'examples'/f'{name}.request.json').write_text(json.dumps(request, indent=2)+'\n')
for filename, code, message, details in [
    ('lfs-broken-pointer', 'lfs_pointer_invalid', 'Malformed LFS pointer: missing version header', {'path':{'encoding':'utf8','value':'design/broken.bin'},'blob_oid':other,'reason':'malformed_pointer'}),
    ('lfs-inconsistent-length', 'lfs_pointer_inconsistent', 'LFS pointers for the same SHA-256 declare conflicting byte lengths', {'sha256':'c'*64,'expected_size':1048576,'found_size':2048,'path':{'encoding':'utf8','value':'design/duplicate.bin'}}),
    ('lfs-unsupported-filter', 'unsupported_feature', "unsupported filter attribute 'filter=custom'", {'reason':'unsupported_filter','attribute':'filter','value':'custom','path':{'encoding':'utf8','value':'.gitattributes'}}),
    ('lfs-endpoint-override', 'unsupported_feature', 'Repository LFS endpoint override (.lfsconfig) is unsupported', {'reason':'endpoint_override','path':{'encoding':'utf8','value':'.lfsconfig'}}),
    ('lfs-invalid-path', 'invalid_path', 'Invalid repository tree path', {'path':{'encoding':'hex','value':'2e2e2f657363617065'},'reason':'invalid_path_component'}),
]:
    response = dict(protocol_version=1,request_id=filename+'-example',ok=False,error=dict(code=code,message=message,details=details,retry='manual'))
    (error_dir/f'{filename}.json').write_text(json.dumps(response,indent=2)+'\n')
for dispatched in (False, True):
    response = dict(protocol_version=1,request_id='remote-auth-example',ok=False,operation_id=operation,operation_state='pending' if dispatched else 'failed',error=dict(code='remote_auth_failed',message='Remote authentication or host verification failed',details={'remote_effect_unknown':True,'dispatched':True} if dispatched else None,retry='reconcile_first' if dispatched else 'manual'))
    (ROOT/'examples/errors'/f'remote-auth-{"dispatched" if dispatched else "preflight"}.json').write_text(json.dumps(response,indent=2)+'\n')

# The dedicated result contract can also be used by server-side binding checks.
submodule_declaration=obj({key:STRING for key in ['path','url','branch','update','ignore','shallow','fetchrecursesubmodules','recommendshallow','active']},['path','url'])
submodule_entry=obj({'path':TEXT,'oid':OID,'name':TEXT,'declaration':submodule_declaration},['path','oid','name','declaration'])
submodule_result=obj({'repository_id':UUID,'repository_identity':TEXT,'binding_generation':uint(1),'commit':OID,'gitmodules_blob':{'anyOf':[OID,{'type':'null'}]},'entries':arr(submodule_entry)},['repository_id','repository_identity','binding_generation','commit','gitmodules_blob','entries'])
submodule_result.update({'$schema':'https://json-schema.org/draft/2020-12/schema','title':'Direct committed submodule metadata'})
(ROOT/'submodules.schema.json').write_text(json.dumps(submodule_result,indent=2)+'\n')
error_path=error_dir/'invalid_submodules.json'
error=json.loads(error_path.read_text())
error['error']['details']={'path':'deps/shared','reason':'gitlink has no declaration'}
error_path.write_text(json.dumps(error,indent=2)+'\n')

# Protected gitlinks: an authorized pin update, its refusals, a stale
# publication comparison and the reconciliation of an uncertain publication.
child='44444444-4444-4444-8444-444444444444';receipt='55555555-5555-4555-8555-555555555555'
def hexoid(c):return {'algorithm':'sha1','hex':c*40}
def write_example(name,value):(ROOT/'examples'/name).write_text(json.dumps(value,indent=2)+'\n')
pin={'parent_repository_id':uid,'parent_commit':hexoid('a'),'modules_blob_oid':hexoid('b'),'path':'deps/shared','old_oid':hexoid('c'),'child_repository_id':child,'child_binding_generation':1,'delivered_oid':hexoid('d'),'delivery_receipt_id':receipt}
pin_request=dict(protocol_version=1,request_id='candidate-create-pin-update-example',operation='candidate.create',repository_id=uid,operation_id=operation,expected_binding_generation=1,params=dict(base=hexoid('a'),sources=[],commit=commit,pin_update=pin))
write_example('candidate-create-pin-update.request.json',pin_request)
untrusted_receipt='66666666-6666-4666-8666-666666666666'
write_example('candidate-create-pin-update-untrusted.request.json',dict(pin_request,request_id='candidate-create-pin-update-untrusted-example',operation_id='77777777-7777-4777-8777-777777777777',params=dict(pin_request['params'],pin_update=dict(pin,delivery_receipt_id=untrusted_receipt))))
pinned=dict(candidate_id=operation,state='ready',base=hexoid('a'),sources=[],merge_profile='git-ort-v1',git_version='git version 2.43.0',commit=commit,supersedes=None,candidate=hexoid('e'),clean_prefix=hexoid('e'),conflict_step=None,conflicting_paths=[],conflict_paths_truncated=False,conflict_path_count=0,retention_handle=operation,pin_update=pin)
write_example('candidate-create-pin-update.response.json',dict(protocol_version=1,request_id='candidate-create-pin-update-example',ok=True,operation_id=operation,operation_state='complete',result=pinned))
write_example('publish-pin-update-target-moved.response.json',dict(protocol_version=1,request_id='publish-pin-update-example',ok=True,operation_id=handle,operation_state='complete',result=dict(outcome='rejected',reason='target_moved',observed_target=hexoid('f'),observed_at=at,expected_old=hexoid('a'),divergent_pin=dict(path='deps/shared',expected_old=hexoid('c'),observed=hexoid('9'),delivered=hexoid('d')))))
write_example('operation-reconcile-pin-update.response.json',dict(protocol_version=1,request_id='operation-reconcile-pin-update-example',ok=True,operation_id=handle,operation_state='complete',result=dict(target_operation_id=operation,resolution=dict(outcome='already_present',observed_target=hexoid('e'),observed_at=at,caused_by_this_operation=False))))
for code,message,details,retry in [
    ('gitlink_protected','ordinary work cannot change submodule pins or .gitmodules metadata',{'commit':hexoid('e'),'path':'deps/shared','reason':'pin_moved','expected':hexoid('c'),'actual':hexoid('9')},'manual'),
    ('pin_conflict','the parent no longer records the expected old submodule pin',{'path':'deps/shared','expected_old':hexoid('c'),'actual':hexoid('9')},'refresh_inputs'),
    ('pin_update_denied','submodule pin update is not authorized by a trusted delivery receipt',{'reason':'receipt_untrusted'},'manual'),
]:
    write_example(f'errors/{code}.json',dict(protocol_version=1,request_id='error-example',ok=False,error=dict(code=code,message=message,details=details,retry=retry)))
