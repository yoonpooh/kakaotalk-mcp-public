import assert from 'node:assert/strict';
import {mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {createEvents} from '../src/events.mjs';
import {batchData,quietMs} from '../src/message-batch.mjs';
const message=(log,text='업무 자료를 보내 주세요',sender='2',room='10:0',plain=true)=>({log,message_id:log+':0',room_id:room,room_name:'synthetic',sender_id:sender,text,type_code:1,batch_context:{plain_text:plain}});
const request=(name='message.batch',args={folder_id:'a'})=>({name,arguments:args,delivery:{mode:'webhook',url:'https://example.com/webhook',secret:'whsec_'+Buffer.alloc(32,1).toString('base64')}});
async function scenario(test){
 const directory=mkdtempSync(join(tmpdir(),'kakao-batch-'));
 let now=1800000000000,account='1',rows=[],sent=[],failed=new Set(),postFails=false,onPoll=null;
 const db=new DatabaseSync(join(directory,'events.sqlite3'));
 const run=async(name,args)=>{
  if(name==='kakao_status')return {account:{userId:account}};
  if(name==='kakao_read_messages')return {messages:[]};
  if(name==='kakao_list_chats'){
   if(failed.has(args.folder_id))throw Error('Folder unavailable');
   return {chats:[{room_id:args.folder_id==='a'?'10:0':'20:0'}],next_offset:null};
  }
  if(name==='kakao_poll_events'){
   if(args.cursor===undefined)return {account_id:account,cursor:String(rows.at(-1)?.log??100),messages:[]};
   if(onPoll){const hook=onPoll;onPoll=null;await hook();}
   const page=rows.filter(m=>m.log>Number(args.cursor)).slice(0,200);
   return {account_id:account,cursor:String(page.at(-1)?.log??args.cursor),has_more:page.length===200,messages:page.map(({log,...m})=>m)};
  }
  throw Error('Unexpected operation');
 };
 const post=async(sub,event)=>{
  if(event.type==='verification')return {status:200,body:JSON.stringify({challenge:event.challenge})};
  if(postFails)return {status:503};
  sent.push({sub:sub.id,event});return {status:200};
 };
 const open=()=>createEvents(run,{directory,post,clock:()=>now});let service=open();
 const h={db,sent,failed,add:m=>rows.push(m),advance:ms=>now+=ms,tick:()=>service.tick(),subscribe:(...args)=>service.rpc('events/subscribe',...args),unsubscribe:(...args)=>service.rpc('events/unsubscribe',...args),restart:()=>{service.close();service=open();},setPostFails:value=>postFails=value,setAccount:value=>account=value,setOnPoll:hook=>onPoll=hook};
 try{await test(h);}finally{service.close();db.close();rmSync(directory,{recursive:true,force:true});}
}
for(const text of ['ㅋㅋ','ㅎㅎ','넵','네','확인','감사합니다','👍','👍🏽','네 !','ㅇㅋ','쌩큐','ok']){
 assert.equal(batchData('1',[message(101,text)]),null,text);
 assert.equal(batchData('1',[message(101,'본인 업무 설명','1'),message(102,text)]),null,text);
}
for(const text of ['수정해줘','확인부탁','다시보내','네?','네？','❓','ㅋㅋㅋㅋㅋㅋ','감사합니다!','[AI발신]\n업무 처리 요청'])assert(batchData('1',[message(101,text)]),text);
assert(batchData('1',[message(101,'네','2','10:0',false)]),'unknown metadata retained');
assert.equal(batchData('1',[message(101,'본인 내용','1')]),null);
const cleaned=batchData('1',[message(101),message(102,'[AI발신]\nprivate own AI','1'),message(103,'[AI발신]\n다른 사람 내용')]);
assert.deepEqual(cleaned.message_ids,['101:0','103:0']);assert.equal(cleaned.from_ai_count,1);assert(!JSON.stringify(cleaned).includes('private own AI'));
await scenario(async h=>{
 const immediate=await h.subscribe(request('message.created',{room_id:'10:0'}));
 const a=await h.subscribe(request()),b=await h.subscribe(request('message.batch',{folder_id:'b'}));
 await assert.rejects(h.subscribe(request('message.batch',{include_own:false})));
 h.add(message(101));await h.tick();assert.equal(h.sent.length,1);assert.equal(h.sent[0].sub,immediate.id);
 h.advance(120000);h.add(message(102,'다른 업체 업무','2','20:0'));await h.tick();
 h.advance(179999);await h.tick();assert.equal(h.sent.length,1,'nothing sends at 299999ms');
 h.advance(1);await h.tick();assert.equal(h.sent.length,2);assert.equal(h.sent[1].sub,a.id);
 h.advance(119999);await h.tick();assert.equal(h.sent.length,2);
 h.advance(1);await h.tick();assert.equal(h.sent.length,3);assert.equal(h.sent[2].sub,b.id);
 assert(h.sent.slice(1).every(item=>item.event.name==='message.batch'&&item.event.data.quiet_ms===quietMs));
 await h.tick();assert.equal(h.sent.length,3);
});
await scenario(async h=>{
 const sub=await h.subscribe(request());h.add(message(101));await h.tick();
 h.advance(240000);h.add(message(102,'본인 일반 답변','1'));await h.tick();
 h.advance(240000);h.add(message(103,'[AI발신]\nprivate own AI','1'));await h.tick();
 const before=h.db.prepare('SELECT last_observed FROM message_batches').get().last_observed;
 h.restart();await h.subscribe(request());assert.equal(h.db.prepare('SELECT last_observed FROM message_batches').get().last_observed,before,'renewal keeps quiet deadline');
 h.advance(299999);await h.tick();assert.equal(h.sent.length,0);
 h.advance(1);await h.tick();assert.equal(h.sent.length,1);assert.equal(h.sent[0].sub,sub.id);
 assert.deepEqual(h.sent[0].event.data.message_ids,['101:0','102:0']);assert(!JSON.stringify(h.sent).includes('private own AI'));
});
await scenario(async h=>{
 await h.subscribe(request());h.add(message(101));await h.tick();
 for(let i=102;i<120;i++){h.advance(240000);h.add(message(i,'계속되는 업무 대화'));await h.tick();}
 assert.equal(h.sent.length,0,'ongoing conversation has no maximum wait');
 h.advance(quietMs);await h.tick();assert.equal(h.sent.length,1);assert.equal(h.sent[0].event.data.count,19);
});
await scenario(async h=>{
 await h.subscribe(request());h.add(message(101));await h.tick();h.advance(quietMs);
 for(let i=102;i<=502;i++)h.add(message(i,'미처 읽지 못한 업무 내용'));
 await h.tick();assert.equal(h.sent.length,0,'no sealing before catching up through >200 messages');
 await h.tick();assert.equal(h.sent.length,0);await h.tick();assert.equal(h.sent.length,0);
 h.advance(quietMs);await h.tick();assert.equal(h.sent.length,1);assert.equal(h.sent[0].event.data.count,402);
});
await scenario(async h=>{
 const a=await h.subscribe(request()),b=await h.subscribe(request('message.batch',{folder_id:'b'}));
 h.add(message(101));h.add(message(102,'업체B 업무','2','20:0'));await h.tick();
 h.failed.add('a');h.advance(quietMs);await h.tick();assert.equal(h.sent.length,1);assert.equal(h.sent[0].sub,b.id);
 h.add(message(103,'업체A 추가 내용'));h.restart();await h.tick();assert.equal(h.sent.length,1);
 h.failed.delete('a');await h.tick();assert.equal(h.sent.length,1,'recovery first observes missing messages and restarts quiet wait');
 h.advance(quietMs);h.setPostFails(true);await h.tick();assert.equal(h.sent.length,1);
 const job=h.db.prepare('SELECT id FROM deliveries WHERE subscription_id=? AND delivered=0').get(a.id);
 assert(job);assert.equal(h.db.prepare('SELECT count(*) n FROM message_batches').get().n,0,'seal persisted before attempted delivery');
 h.restart();h.setPostFails(false);h.advance(6000);await h.tick();assert.equal(h.sent.length,2);
 assert.equal(h.sent[1].event.eventId,job.id,'retry identity preserved');assert.deepEqual(h.sent[1].event.data.message_ids,['101:0','103:0']);
 await h.tick();assert.equal(h.sent.length,2);
});
await scenario(async h=>{
 const sub=await h.subscribe(request());h.add(message(101));
 h.db.exec("CREATE TRIGGER abort_progress BEFORE UPDATE OF scan_cursor ON subscriptions BEGIN SELECT RAISE(ABORT,'synthetic failure'); END");
 await assert.rejects(h.tick(),/synthetic failure/);
 assert.equal(h.db.prepare('SELECT scan_cursor FROM subscriptions WHERE id=?').get(sub.id).scan_cursor,'100');
 assert.equal(h.db.prepare('SELECT count(*) n FROM message_batches').get().n,0,'failed enqueue rolls back buffer and progress together');
 h.db.exec('DROP TRIGGER abort_progress');await h.tick();h.advance(quietMs);
 h.db.exec("CREATE TRIGGER abort_seal BEFORE INSERT ON deliveries BEGIN SELECT RAISE(ABORT,'synthetic seal failure'); END");
 await assert.rejects(h.tick(),/synthetic seal failure/);
 assert.equal(h.db.prepare('SELECT count(*) n FROM message_batches').get().n,1,'failed seal keeps durable buffer');
 assert.equal(h.db.prepare('SELECT count(*) n FROM deliveries').get().n,0);
 h.db.exec('DROP TRIGGER abort_seal');h.restart();await h.tick();assert.equal(h.sent.length,1);await h.tick();assert.equal(h.sent.length,1);
});
await scenario(async h=>{
 await h.subscribe(request());h.add(message(101));await h.tick();
 h.add(message(102));h.setOnPoll(async()=>{await h.unsubscribe(request());await h.subscribe(request());});
 await h.tick();assert.equal(h.db.prepare('SELECT count(*) n FROM message_batches').get().n,0,'in-flight old lifetime cannot revive a replaced buffer');
 h.advance(quietMs);await h.tick();assert.equal(h.sent.length,0);
});
for(const variant of ['own','short','ownAI','system','unsubscribe','account','empty'])await scenario(async h=>{
 await h.subscribe(request());
 const m=message(101,variant==='short'?'네':variant==='ownAI'?'[AI발신]\n완료':'업무 내용',variant==='own'||variant==='ownAI'?'1':'2');
 if(variant==='system'){m.sender_id='0';m.type_code=0;}
 h.add(m);await h.tick();
 if(variant==='unsubscribe')await h.unsubscribe(request());
 if(variant==='account')h.setAccount('2');
 if(variant==='empty'){h.failed.add('a');await h.tick();await h.unsubscribe(request());}
 h.advance(quietMs);await h.tick();assert.equal(h.sent.length,0,variant);
});
console.log('Batch passed: exact SYM short-chatter boundaries, unknown metadata, five quiet minutes, independent rooms/companies, immediate compatibility, own/AI timer extension, no maximum wait, page catch-up, durable renewal/restart/seal/retry, failure isolation, suppression, unsubscribe and account switch.');
