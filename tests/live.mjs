import assert from 'node:assert/strict';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { fileURLToPath } from 'node:url';
const transport=new StdioClientTransport({command:'node',args:[process.argv[2]||fileURLToPath(new URL('../dist/server.mjs',import.meta.url))]});
const client=new Client({name:'kakaotalk-local-verification',version:'1.0.0'});
await client.connect(transport);
const call=async(name,args={})=>{
  const response=await client.callTool({name,arguments:args},undefined,{timeout:120000});
  assert(!response.isError,response.content?.[0]?.text);
  return response.structuredContent || JSON.parse(response.content[0].text);
};
try {
  const tools=await client.listTools();
  assert.equal(tools.tools.length,9);
  assert(tools.tools.every(t=>t.annotations.readOnlyHint));
  await call('kakao_status');
  const before=await call('kakao_list_chats',{query:'반용진'});
  assert.equal(before.chats.length,1);
  const room_id=before.chats[0].room_id;
  const result=await call('kakao_read_messages',{room_id,limit:2});
  assert.equal(result.messages.length,2);
  const next=await call('kakao_read_messages',{room_id,limit:2,offset:result.next_offset});
  assert(!next.messages.some(m=>result.messages.some(r=>r.message_id===m.message_id)));
  const sample=next.messages.find(m=>m.type==='text');
  assert(sample);
  const search=await call('kakao_search_messages',{room_id,query:sample.text});
  assert(search.messages.some(m=>m.message_id===sample.message_id));
  const photo=[...result.messages,...next.messages].find(m=>m.type==='photo');
  assert(photo);
  const file=await call('kakao_get_attachment',{room_id,message_id:photo.message_id});
  const after=await call('kakao_list_chats',{query:'반용진'});
  assert.equal(after.chats[0].unread_count,before.chats[0].unread_count);
  console.log(JSON.stringify({tools:tools.tools.map(t=>t.name),chat:'반용진',messages:result.messages.length+next.messages.length,
    search_passed:true,pagination_passed:true,photo_bytes:file.bytes,unread_before:before.chats[0].unread_count,
    unread_after:after.chats[0].unread_count},null,2));
} finally { await client.close(); }
