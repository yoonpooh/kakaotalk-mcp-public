import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
const directory=mkdtempSync(join(tmpdir(),'kakao-tunnel-test-'));
const bundle=join(directory,'dist','server.mjs');
const calls=join(directory,'mock-worker-calls.jsonl');
mkdirSync(join(directory,'dist'));
mkdirSync(join(directory,'src'));
copyFileSync(new URL('../dist/server.mjs',import.meta.url),bundle);
writeFileSync(join(directory,'src','worker.py'),`import json
from pathlib import Path
import sys

calls = Path(${JSON.stringify(calls)})
for line in sys.stdin:
    request = json.loads(line)
    with calls.open('a') as log:
        print(json.dumps(request), file=log)
    if request['name'] == 'kakao_send_message':
        print(json.dumps({'id': request['id'], 'result': {'state': 'submitted'}}), flush=True)
    else:
        print(json.dumps({'id': request['id'], 'error': 'Unexpected worker call'}), flush=True)
`);
// Isolate default event storage without touching the installed plugin database.
const preload='data:text/javascript,'+encodeURIComponent(`import os from 'node:os'; import {syncBuiltinESMExports} from 'node:module'; os.homedir=()=>${JSON.stringify(directory)}; syncBuiltinESMExports();`);
const child=spawn(process.execPath,['--import',preload,bundle,'--tunnel'],{
 env: {...process.env,KAKAOTALK_STATE_DIR:directory},
});
let id=0; const pending=new Map();
createInterface({input:child.stdout}).on('line',line=>{const r=JSON.parse(line);pending.get(r.id)?.(r);pending.delete(r.id)});
const call=(method,params={})=>new Promise(resolve=>{const key=++id;pending.set(key,resolve);child.stdin.write(JSON.stringify({jsonrpc:'2.0',id:key,method,params})+'\n')});
try {
 const discovery=await call('server/discover'); assert.equal(discovery.result.serverInfo.name,'kakaotalk');
 const result=await call('tools/list',{_meta:{'io.modelcontextprotocol/protocolVersion':'2026-07-28'}});
 assert.equal(result.result.resultType,'complete');
 const tools=result.result.tools;assert.equal(tools.length,17);assert.ok(tools.every(t=>!t.name.startsWith('kakao_')&&t.title));
 assert.ok(tools.some(t=>t.name==='get_connection_status'));assert.ok(tools.some(t=>t.name==='list_chat_messages'));
 assert.match(tools.find(t=>t.name==='prepare_message_send').description,/never opens an app or sends/);
 assert.match(tools.find(t=>t.name==='prepare_message_send').description,/If send_message is missing, .*stop before preparation/);
 assert.equal(tools.find(t=>t.name==='begin_message_send').annotations.idempotentHint,false);
 assert.equal(tools.find(t=>t.name==='send_message').annotations.readOnlyHint,false);
 assert.equal(tools.find(t=>t.name==='send_message').annotations.idempotentHint,true);
 assert.equal(tools.find(t=>t.name==='reconcile_message_send').annotations.readOnlyHint,false);
 const sendSchema=tools.find(t=>t.name==='send_message').inputSchema;
 assert.ok(sendSchema.properties.repeat_of);
 assert.equal(sendSchema.properties.room_title_hint.type,'string');
 assert.ok(!sendSchema.required.includes('room_title_hint'));
 assert.match(tools.find(t=>t.name==='send_message').description,/fresh explicitly authorized request_id/);
 assert.equal(sendSchema.properties.attachment_paths.type,'array');
 assert.equal(sendSchema.properties.attachment_paths.minItems,1);
 assert.equal(sendSchema.properties.attachment_paths.maxItems,10);
 assert.equal(sendSchema.properties.attachment_path,undefined);
 assert.ok(!sendSchema.required.includes('text'));
 assert.match(tools.find(t=>t.name==='prepare_chat_attachment').description,/send_message attachment_paths/);
 assert.match(discovery.result.instructions,/attachment_paths/);
 assert.doesNotMatch(discovery.result.instructions,/File\/photo sends use prepared plans/);
 const args={request_id:'mock-text-send-01',room_id:'1:0',text:'Synthetic text',user_authorized:true};
 const invoke=(name,args)=>call('tools/call',{name,arguments:args});
 // The prepared route still rejects a host that cannot declare a verified executor.
 const claim={request_id:args.request_id,prepare_token:'0'.repeat(64),recipient_fingerprint:'0'.repeat(64)};
 assert.equal((await invoke('begin_message_send',claim)).result.isError,true);
 assert.equal((await invoke('send_message',{...args,user_authorized:false})).result.isError,true);
 assert.equal((await invoke('send_message',{...args,room_title_hint:'   '})).result.isError,true);
 assert.equal(existsSync(calls),false);
 assert.deepEqual((await invoke('send_message',args)).result.structuredContent,{state:'submitted'});
 const hinted={...args,request_id:'mock-text-send-02',room_title_hint:'24'};
 assert.deepEqual((await invoke('send_message',hinted)).result.structuredContent,{state:'submitted'});
 const files={request_id:'mock-file-send-01',room_id:'1:0',attachment_paths:['/tmp/b.pdf','/tmp/a.png'],user_authorized:true};
 for(const rejected of [{...files,attachment_paths:[]},{...files,attachment_paths:Array(11).fill('/tmp/a.png')},
   {...files,attachment_paths:['relative.png']},{request_id:'mock-empty-send-1',room_id:'1:0',user_authorized:true},
   {...files,attachment_path:'/tmp/a.png',attachment_paths:undefined}])
  assert.equal((await invoke('send_message',rejected)).result.isError,true);
 assert.deepEqual((await invoke('send_message',files)).result.structuredContent,{state:'submitted'});
 const captioned={...files,request_id:'mock-file-send-02',text:'caption'};
 assert.deepEqual((await invoke('send_message',captioned)).result.structuredContent,{state:'submitted'});
 const dispatches=readFileSync(calls,'utf8').trim().split('\n').map(line=>JSON.parse(line));
 assert.deepEqual(dispatches.map(({name,args})=>({name,args})),[{name:'kakao_send_message',args},{name:'kakao_send_message',args:hinted},
  {name:'kakao_send_message',args:files},{name:'kakao_send_message',args:captioned}]);
 console.log('Tunnel discovery, tool catalog, titles and send limitations passed.');
} finally {child.stdin.end();child.kill();await new Promise(resolve=>child.once('close',resolve));rmSync(directory,{recursive:true,force:true});}
