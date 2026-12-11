import assert from 'node:assert/strict';
import {createReadServer} from '../src/grok-http.mjs';
let account='fixture',calls=[];
const credential={token:'a'.repeat(64),accountId:account,expiresAt:'2099-01-01T00:00:00Z'};
const client={listTools:async()=>({tools:['kakao_status','kakao_list_folders','kakao_list_chats','kakao_read_messages','kakao_search_messages','kakao_prepare_send'].map(name=>({name,description:name,inputSchema:{type:'object'}}))}),callTool:async p=>{calls.push(p.name);return {content:[],structuredContent:{account:{userId:account}}};}};
const server=createReadServer({client,credential});await new Promise(r=>server.listen(0,'127.0.0.1',r));
const base='http://127.0.0.1:'+server.address().port;
const rpc=(method,params={},headers={})=>fetch(base+'/kakaotalk/mcp',{method:'POST',headers:{Authorization:'Bearer '+credential.token,Accept:'application/json, text/event-stream','Content-Type':'application/json',...headers},body:JSON.stringify({jsonrpc:'2.0',id:1,method,params})});
try {
 assert.equal((await rpc('tools/list',{}, {Authorization:'Bearer wrong'})).status,401);
 assert.equal(calls.length,0);
 assert.equal((await rpc('tools/list',{}, {Origin:'https://evil.example'})).status,403);
 const listed=await (await rpc('tools/list')).json();assert.equal(listed.result.tools.length,5);assert.ok(listed.result.tools.every(t=>t.annotations.readOnlyHint));
 const search=await (await rpc('tools/call',{name:'search_chat_messages',arguments:{query:'fixture'}})).json();assert.ok(!search.result.isError);assert.equal(calls.at(-1),'kakao_search_messages');
 const before=calls.length;const denied=await (await rpc('tools/call',{name:'kakao_prepare_send',arguments:{}})).json();assert.ok(denied.result.isError);assert.equal(calls.length,before);
 account='other';const changed=await (await rpc('tools/call',{name:'list_chat_rooms',arguments:{}})).json();assert.ok(changed.result.isError);assert.equal(calls.at(-1),'kakao_status');
 credential.expiresAt='2000-01-01T00:00:00Z';assert.equal((await rpc('tools/list')).status,401);
 console.log('PASS: auth, origin, read-only catalog/search, blocked writes, account pin, expiry');
} finally {await new Promise(r=>server.close(r));}
