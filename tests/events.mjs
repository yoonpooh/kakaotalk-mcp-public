import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createEvents } from '../src/events.mjs';
const directory=mkdtempSync(join(tmpdir(),'kakao-events-test-'));
let account='1',cursor='100',messages=[],sent=[];
const run=async(name,args)=>name==='kakao_status'?{account:{userId:account}}:name==='kakao_poll_events'?{account_id:account,cursor,messages:args.cursor?messages:[]}:{messages:[]};
const post=async(sub,event)=>{if(event.type==='verification')return {status:200,body:JSON.stringify({challenge:event.challenge})};sent.push(event);return {status:200,body:''};};
const service=createEvents(run,{directory,post});
const params={name:'message.created',arguments:{room_id:'10:0'},delivery:{mode:'webhook',url:'https://example.com/webhook',secret:'whsec_'+Buffer.alloc(32,1).toString('base64')}};
try {
 const sub=await service.rpc('events/subscribe',params);assert.ok(sub.id.startsWith('sub_'));
 messages=[{message_id:'101:1',room_id:'10:0',sender_id:'2',text:'synthetic',sent_at:new Date().toISOString()},{message_id:'102:1',room_id:'10:0',sender_id:'1',text:'own'},{message_id:'103:1',room_id:'11:0',sender_id:'2',text:'other room'},{message_id:'99:1',room_id:'10:0',sender_id:'2',text:'old'}];cursor='103';
 await service.tick();assert.equal(sent.length,1);assert.equal(sent[0].data.text,'synthetic');
 await service.tick();assert.equal(sent.length,1);
 assert.equal((await service.recent({})).events.length,1);
 assert.ok(!JSON.stringify(await service.recent({})).includes('whsec_'));
 account='2';assert.equal((await service.recent({})).events.length,0);await service.tick();assert.equal(sent.length,1);
 await assert.rejects(service.rpc('events/subscribe',{...params,delivery:{...params.delivery,url:'http://localhost/'}}));
 console.log('Event filters, baseline, deduplication, delivery, account isolation and callback validation passed.');
} finally {service.close();rmSync(directory,{recursive:true,force:true});}
