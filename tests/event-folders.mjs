import assert from 'node:assert/strict';
import {mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {createEvents,eventDefinition} from '../src/events.mjs';
const directory=mkdtempSync(join(tmpdir(),'kakao-folder-events-'));
let cursor='100',messages=[],sent=[],verification=0,fail=false,failPost=false,removeBeforeDelivery=false;
let folders=new Map([['company',['10:0','11:0','12:0']],['empty',[]]]);
const params={name:'message.created',arguments:{folder_id:'company'},delivery:{mode:'webhook',url:'https://example.com/webhook',secret:'whsec_'+Buffer.alloc(32,1).toString('base64')}};
const run=async(name,args)=>{
 if(name==='kakao_status')return {account:{userId:'1'}};
 if(name==='kakao_poll_events')return {account_id:'1',cursor,messages:args.cursor?messages:[]};
 if(name==='kakao_read_messages'){
  if(removeBeforeDelivery){folders.set('company',[]);removeBeforeDelivery=false;}
  return {messages:[]};
 }
 if(name==='kakao_list_chats'){
  if(fail||!folders.has(args.folder_id))throw Error('Folder unavailable');
  const ids=folders.get(args.folder_id),end=args.offset+2;
  return {chats:ids.slice(args.offset,end).map(room_id=>({room_id})),next_offset:end<ids.length?end:null};
 }
 throw Error('Unexpected worker operation');
};
const post=async(sub,event)=>{
 if(event.type==='verification'){verification++;return {status:200,body:JSON.stringify({challenge:event.challenge})};}
 if(failPost)return {status:503};
 sent.push({sub:sub.id,event});return {status:200};
};
let service=createEvents(run,{directory,post});
const db=new DatabaseSync(join(directory,'events.sqlite3'));
const message=(id,room='10:0',sender='2')=>({message_id:id+':0',room_id:room,sender_id:sender,text:'synthetic'});
const poll=async list=>{messages=list;cursor=String(Math.max(Number(cursor),...list.map(m=>Number(m.message_id.split(':')[0]))));await service.tick();};
try{
 assert(eventDefinition.inputSchema.properties.folder_id);
 for(const folder_id of ['',null,123,'x'.repeat(201),'x\0y'])await assert.rejects(service.rpc('events/subscribe',{...params,arguments:{folder_id}}));
 await assert.rejects(service.rpc('events/subscribe',{...params,arguments:{folder_id:'missing'}}));
 assert.equal(verification,0);
 const sub=await service.rpc('events/subscribe',params);
 await poll([message(101),message(102,'12:0'),message(103,'99:0'),message(104,'10:0','1'),message(99)]);
 assert.equal(sent.length,2,'folder pagination, own/default and baseline filtering');
 await service.tick();assert.equal(sent.length,2,'duplicate polls');
 const baseline=db.prepare('SELECT baseline,generation FROM subscriptions WHERE id=?').get(sub.id);
 assert.equal((await service.rpc('events/subscribe',params)).id,sub.id);
 assert.deepEqual(db.prepare('SELECT baseline,generation FROM subscriptions WHERE id=?').get(sub.id),baseline);
 folders.set('company',['20:0']);
 await poll([message(105),message(106,'20:0')]);
 assert.equal(sent.at(-1).event.data.room_id,'20:0');assert.equal(sent.length,3,'added and removed rooms');
 const before=db.prepare('SELECT scan_cursor FROM subscriptions WHERE id=?').get(sub.id).scan_cursor;
 fail=true;messages=[message(107,'20:0')];cursor='107';
 await service.tick();assert.equal(db.prepare('SELECT scan_cursor FROM subscriptions WHERE id=?').get(sub.id).scan_cursor,before);
 assert.equal(sent.length,3,'failure never widens scope or advances cursor');
 fail=false;await service.tick();assert.equal(sent.length,4,'recovery retains unread batch');
 folders.delete('company');await service.tick();assert.equal(sent.length,4);
 folders.set('company',[]);await poll([message(108,'20:0')]);assert.equal(sent.length,4,'empty folder');
 folders.set('company',['20:0']);removeBeforeDelivery=true;
 await poll([message(109,'20:0')]);assert.equal(sent.length,4,'membership rechecked after enqueue');
 folders.set('company',['20:0']);failPost=true;await poll([message(110,'20:0')]);
 assert.equal(db.prepare('SELECT count(*) n FROM deliveries WHERE delivered=0').get().n,1);
 service.close();service=createEvents(run,{directory,post});
 folders.set('company',[]);failPost=false;db.prepare('UPDATE deliveries SET next=0 WHERE delivered=0').run();
 await poll([]);assert.equal(sent.length,4,'persisted retry removed after room leaves folder');
 assert.equal(db.prepare('SELECT count(*) n FROM deliveries WHERE delivered=0').get().n,0);
 folders.set('company',['20:0']);
 await service.rpc('events/unsubscribe',params);
 await service.rpc('events/subscribe',{...params,arguments:{folder_id:'company',room_id:'20:0',include_own:true,exclude_room_ids:['20:0']}});
 await poll([message(111,'20:0','1')]);assert.equal(sent.length,4,'exclusions take precedence');
 await service.rpc('events/unsubscribe',{...params,arguments:{folder_id:'company',room_id:'20:0',include_own:true,exclude_room_ids:['20:0']}});
 await service.rpc('events/subscribe',{...params,arguments:{folder_id:'company',room_id:'20:0',include_own:true}});
 await poll([message(112,'20:0','1'),message(113)]);assert.equal(sent.length,5,'own allowed and room intersection');
 await service.rpc('events/subscribe',{...params,arguments:{folder_id:'empty'}});
 const ownSub=db.prepare('SELECT id FROM subscriptions WHERE folder=?').get('company').id;
 assert.notEqual(ownSub,db.prepare('SELECT id FROM subscriptions WHERE folder=?').get('empty').id,'folder identity separated');
 await service.rpc('events/unsubscribe',{...params,arguments:{folder_id:'company',room_id:'20:0',include_own:true}});
 await poll([message(114,'20:0')]);assert.equal(sent.length,5,'unsubscribe exact scoped identity');
 console.log('Folder events passed: schema, validation, pagination, dynamic membership, own messages, intersection, exclusions, baseline, dedupe, renewal, fail-closed recovery, queued recheck, restart/retry and unsubscribe.');
}finally{service.close();db.close();rmSync(directory,{recursive:true,force:true});}
