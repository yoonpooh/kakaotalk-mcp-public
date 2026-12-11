import test from 'node:test';
import assert from 'node:assert/strict';
import {registerChatTools} from '../src/chat-tools.mjs';

for(const service of ['kakaotalk','messages'])test(service+' cursor binding and malformed tokens preserve the read contract',async()=>{
 const tools=new Map();let calls=0;
 registerChatTools({registerTool:(name,_schema,run)=>tools.set(name,run)},{service,run:async()=>{calls++;return service==='kakaotalk'?{messages:[],next_offset:3}:{messages:[],next_before_id:'3'};}});
 const run=tools.get('list_chat_messages');
 const first=await run({room_id:'room',limit:2},{});
 assert.equal(first.structuredContent.has_more,true);
 const cursor=first.structuredContent.next_cursor;
 await run({room_id:'room',limit:2,cursor},{});
 assert.equal(calls,2);
 const mismatch=await run({room_id:'other',limit:2,cursor},{});
 assert.equal(mismatch.structuredContent.error.code,'invalid_cursor');
 const malformed=await run({room_id:'room',limit:2,cursor:Buffer.from('null').toString('base64url')},{});
 assert.equal(malformed.structuredContent.error.code,'invalid_cursor');
 assert.equal(calls,2);
});
