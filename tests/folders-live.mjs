import assert from 'node:assert/strict';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { fileURLToPath } from 'node:url';
const client=new Client({name:'folder-verification',version:'1.0.0'});
await client.connect(new StdioClientTransport({command:'node',args:[process.argv[2]||fileURLToPath(new URL('../dist/server.mjs',import.meta.url))]}));
const call=async(name,args={})=>{
 const result=await client.callTool({name,arguments:args},undefined,{timeout:120000});
 assert(!result.isError,result.content?.[0]?.text);
 return result.structuredContent||JSON.parse(result.content[0].text);
};
try {
 assert.equal((await client.listTools()).tools.length,9);
 const folders=(await call('kakao_list_folders')).folders;
 const report=[];
 for(const folder of folders){
  const chats=[]; let offset=0;
  do {
   const page=await call('kakao_list_chats',{folder_id:folder.folder_id,limit:200,offset});
   chats.push(...page.chats); offset=page.next_offset;
  } while(offset!==null);
  assert.equal(new Set(chats.map(c=>c.room_id.split(':')[0])).size,folder.cached_chat_count);
  const ids=new Set(chats.map(c=>c.room_id));
  const unread=await call('kakao_list_chats',{folder_id:folder.folder_id,unread_only:true,limit:200});
  assert(unread.chats.every(c=>ids.has(c.room_id)&&c.unread_count>0));
  const search=await call('kakao_search_messages',{folder_id:folder.folder_id,query:'확인',limit:5});
  assert(search.messages.every(m=>ids.has(m.room_id)));
  const after=await call('kakao_list_chats',{folder_id:folder.folder_id,limit:200});
  assert(after.chats.every(c=>chats.find(b=>b.room_id===c.room_id)?.unread_count===c.unread_count));
  report.push({name:folder.name,stored:folder.chat_count,cached:folder.cached_chat_count,listed:chats.length,scoped_search_results:search.messages.length});
 }
 console.log(JSON.stringify({version:client.getServerVersion().version,folders:report,unread_counts_unchanged:true},null,2));
} finally {await client.close()}
