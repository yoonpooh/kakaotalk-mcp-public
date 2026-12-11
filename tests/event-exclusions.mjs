import assert from 'node:assert/strict';
import { DatabaseSync } from 'node:sqlite';
import { createHash } from 'node:crypto';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createEvents, eventDefinition } from '../src/events.mjs';
const excluded=['101:201','102:202','103:203','104:204'];
const directory=mkdtempSync(join(tmpdir(),'kakao-exclusions-'));
let cursor='100',messages=[],sent=[],service;
const run=async(name,args)=>name==='kakao_status'?{account:{userId:'1'}}:name==='kakao_poll_events'?{account_id:'1',cursor,messages:args.cursor?messages:[]}:{messages:[]};
const post=async(sub,event)=>{if(event.type==='verification')return {status:200,body:JSON.stringify({challenge:event.challenge})};sent.push({sub:sub.id,event});return {status:200,body:''};};
const params={name:'message.created',arguments:{},delivery:{mode:'webhook',url:'https://example.com/webhook',secret:'whsec_'+Buffer.alloc(32,1).toString('base64')}};
const make=(id,room,sender='2')=>({message_id:`${id}:1`,room_id:room,sender_id:sender,text:'synthetic'});
try {
 // Start with the exact legacy schema and a real legacy subscription ID.
 const db=new DatabaseSync(join(directory,'events.sqlite3'));
 db.exec('CREATE TABLE subscriptions (id TEXT PRIMARY KEY, account TEXT, room TEXT, own INTEGER, callback_url TEXT, secret TEXT, expires INTEGER, baseline TEXT)');
 const legacyId='sub_'+createHash('sha256').update(JSON.stringify(['1','message.created',null,false,params.delivery.url])).digest('hex');
 db.prepare('INSERT INTO subscriptions VALUES(?,?,?,?,?,?,?,?)').run(legacyId,'1',null,0,params.delivery.url,params.delivery.secret,Date.now()+86400000,'100');
 service=createEvents(run,{directory,post});
 assert.equal(db.prepare('SELECT excluded_rooms FROM subscriptions WHERE id=?').get(legacyId).excluded_rooms,'[]');
 assert.equal((await service.rpc('events/subscribe',params)).id,legacyId);
 assert.equal((await service.rpc('events/subscribe',{name:params.name,delivery:params.delivery})).id,legacyId);
 assert.equal((await service.rpc('events/subscribe',{...params,arguments:{exclude_room_ids:[]}})).id,legacyId);
 assert.ok(eventDefinition.inputSchema.properties.exclude_room_ids);
 for(const list of [[123],['invalid'],['101'],Array(1001).fill('10:0')])await assert.rejects(service.rpc('events/subscribe',{...params,arguments:{exclude_room_ids:list}}));
 const filtered={...params,arguments:{exclude_room_ids:excluded}};
 const sub=await service.rpc('events/subscribe',filtered);
 assert.notEqual(sub.id,legacyId);
 assert.equal((await service.rpc('events/subscribe',{...filtered,arguments:{exclude_room_ids:[...excluded].reverse().concat(excluded[0])}})).id,sub.id);
 assert.equal(db.prepare('SELECT count(*) AS n FROM subscriptions').get().n,2);
 messages=[...excluded.map((r,i)=>make(101+i,r)),make(105,'10:0'),make(106,'10:0','1')];cursor='106';
 await service.tick();
 assert.equal(sent.filter(x=>x.sub===legacyId).length,5); // Other subscription preserved.
 assert.deepEqual(sent.filter(x=>x.sub===sub.id).map(x=>x.event.data.room_id),['10:0']);
 assert.equal(db.prepare('SELECT count(*) AS n FROM deliveries WHERE subscription_id=?').get(sub.id).n,1); // Exclusions never queued.
 // An old/retry job must also be suppressed before posting.
 db.prepare('INSERT INTO deliveries(id,subscription_id,account,payload,next) VALUES(?,?,?,?,?)').run('retry',sub.id,'1',JSON.stringify({data:make(107,excluded[0])}),0);
 messages=[];await service.tick();assert.equal(db.prepare("SELECT count(*) AS n FROM deliveries WHERE id='retry'").get().n,0);
 // Restart keeps the list; room inclusion intersects, exclusion wins; own inclusion still works.
 service.close();service=createEvents(run,{directory,post});
 const own=await service.rpc('events/subscribe',{...filtered,arguments:{exclude_room_ids:excluded,room_id:'10:0',include_own:true}});
 const overlap=await service.rpc('events/subscribe',{...filtered,arguments:{exclude_room_ids:excluded,room_id:excluded[0],include_own:true}});
 sent=[];messages=[make(107,'10:0','1'),make(108,'11:0'),make(109,excluded[0],'1'),make(110,'10:0')];cursor='110';await service.tick();
 assert.deepEqual(sent.filter(x=>x.sub===own.id).map(x=>x.event.data.message_id),['107:1','110:1']);
 assert.equal(sent.filter(x=>x.sub===overlap.id).length,0);
 assert.deepEqual(sent.filter(x=>x.sub===sub.id).map(x=>x.event.data.message_id),['108:1','110:1']);
 const count=sent.length;await service.tick();assert.equal(sent.length,count);
 await service.rpc('events/unsubscribe',{...filtered,arguments:{exclude_room_ids:[...excluded].reverse()}});
 assert.equal(db.prepare('SELECT count(*) AS n FROM subscriptions WHERE id=?').get(sub.id).n,0);
 assert.equal(db.prepare('SELECT count(*) AS n FROM subscriptions WHERE id=?').get(legacyId).n,1);
 db.close();console.log('Exclusions: four exact IDs, migration, legacy IDs/defaults, schema validation, canonical identity, prequeue/retry filtering, restart persistence, include/own precedence, isolation and unsubscribe passed.');
} finally {service?.close();rmSync(directory,{recursive:true,force:true});}
