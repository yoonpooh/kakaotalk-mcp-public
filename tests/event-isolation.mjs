import assert from 'node:assert/strict';
import {mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {createEvents} from '../src/events.mjs';
const directory=mkdtempSync(join(tmpdir(),'kakao-isolation-'));
let messages=[],sent=[],account='1',afterPollFailure=false,failAtDelivery=false;
const failed=new Set(),folders=new Map([['a',['10:0']],['b',['20:0']]]),polls=[];
const run=async(name,args)=>{
 if(name==='kakao_status')return {account:{userId:account}};
 if(name==='kakao_read_messages')return {messages:[]};
 if(name==='kakao_list_chats'){
  if(failed.has(args.folder_id)||(args.folder_id==='a'&&afterPollFailure))throw Error('Folder unavailable');
  return {chats:folders.get(args.folder_id).map(room_id=>({room_id})),next_offset:null};
 }
 if(name==='kakao_poll_events'){
  if(args.cursor===undefined)return {account_id:account,cursor:String(messages.at(-1)?.log??100),messages:[]};
  polls.push(args.cursor);
  const page=messages.filter(m=>m.log>Number(args.cursor)).slice(0,200);
  if(failAtDelivery)afterPollFailure=true;
  return {account_id:account,cursor:String(page.at(-1)?.log??args.cursor),messages:page.map(({log,...m})=>m)};
 }
 throw Error('Unexpected operation');
};
const post=async(sub,event)=>{
 if(event.type==='verification')return {status:200,body:JSON.stringify({challenge:event.challenge})};
 sent.push({sub:sub.id,event});return {status:200};
};
const request=arguments_=>({name:'message.created',arguments:arguments_,delivery:{mode:'webhook',url:'https://example.com/webhook',secret:'whsec_'+Buffer.alloc(32,1).toString('base64')}});
const paramsA=request({folder_id:'a'}),paramsB=request({folder_id:'b'}),paramsC=request({room_id:'30:0'});
let service=createEvents(run,{directory,post});
const db=new DatabaseSync(join(directory,'events.sqlite3'));
const progress=id=>db.prepare('SELECT scan_cursor FROM subscriptions WHERE id=?').get(id).scan_cursor;
const add=(log,room,sender='2')=>messages.push({log,message_id:log+':0',room_id:room,sender_id:sender,text:'synthetic'});
const count=id=>sent.filter(item=>item.sub===id).length;
try{
 const a=await service.rpc('events/subscribe',paramsA),b=await service.rpc('events/subscribe',paramsB),c=await service.rpc('events/subscribe',paramsC);
 failed.add('a');
 for(let i=101;i<=550;i++)add(i,['10:0','20:0','30:0'][(i-101)%3]);
 for(let i=0;i<10;i++)await service.tick();
 assert.equal(progress(a.id),'100','failed folder retains its own cursor');
 assert.equal(progress(b.id),'550');assert.equal(progress(c.id),'550');
 assert.equal(count(a.id),0);assert.equal(count(b.id),150);assert.equal(count(c.id),150);
 assert(sent.every(item=>item.event.data.room_id===(item.sub===b.id?'20:0':'30:0')),'no cross-company delivery');
 const generation=db.prepare('SELECT generation FROM subscriptions WHERE id=?').get(a.id).generation;
 assert.equal((await service.rpc('events/subscribe',paramsA)).id,a.id,'renewal allowed during folder outage');
 assert.equal(progress(a.id),'100');assert.equal(db.prepare('SELECT generation FROM subscriptions WHERE id=?').get(a.id).generation,generation);
 service.close();service=createEvents(run,{directory,post});assert.equal(progress(a.id),'100','restart preserves stalled cursor');
 failed.delete('a');polls.length=0;
 for(let i=0;i<10;i++)await service.tick();
 assert.equal(progress(a.id),'550');assert.equal(count(a.id),150,'all cached backlog delivered after recovery');
 assert.equal(count(b.id),150);assert.equal(count(c.id),150,'healthy subscriptions do not replay');
 assert(polls.includes('100')&&polls.includes('300')&&polls.includes('500'),'recovery crosses worker page limit');
 for(let i=551;i<=575;i++)add(i,'10:0');
 add(576,'20:0');
 failAtDelivery=true;await service.tick();failAtDelivery=false;
 assert.equal(progress(a.id),'576','enqueue and cursor advance persist together');
 assert.equal(db.prepare('SELECT count(*) n FROM deliveries WHERE subscription_id=? AND delivered=0').get(a.id).n,25);
 assert.equal(db.prepare('SELECT sum(attempts) n FROM deliveries WHERE subscription_id=? AND delivered=0').get(a.id).n,0,'folder lookup failure does not spend webhook attempts');
 assert.equal(count(b.id),151,'blocked queue larger than global old limit cannot starve healthy delivery');
 for(let i=0;i<10;i++){add(577+i,'30:0');await service.tick();}
 assert.equal(count(c.id),160);assert.equal(count(a.id),150);
 assert.equal(db.prepare('SELECT sum(attempts) n FROM deliveries WHERE subscription_id=? AND delivered=0').get(a.id).n,0,'repeated lookup failures preserve retry budget');
 service.close();service=createEvents(run,{directory,post});afterPollFailure=false;
 await service.tick();await service.tick();
 assert.equal(count(a.id),175,'queued jobs survive restart and deliver after lookup recovery');
 assert.equal(new Set(sent.map(item=>item.sub+item.event.eventId)).size,sent.length,'no duplicates');
 await service.rpc('events/unsubscribe',paramsA);
 const replacement=await service.rpc('events/subscribe',paramsA);assert.equal(replacement.id,a.id);
 assert.equal(progress(a.id),'586','new lifetime seeds from current cache rather than old failed position');
 await service.tick();assert.equal(count(a.id),175,'new lifetime does not replay history');
 account='2';await service.tick();
 assert.equal(db.prepare('SELECT count(*) n FROM subscriptions WHERE account=?').get('1').n,0,'account switch removes old subscriptions');
 console.log('Isolation passed: two folders plus legacy room, 450-message backlog, pagination, healthy progress, exact delivery scope, outage renewal, restart, queued failure without attempt exhaustion, fair delivery, recovery dedupe, replacement baseline and account isolation.');
}finally{service.close();db.close();rmSync(directory,{recursive:true,force:true});}
