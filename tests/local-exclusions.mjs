import assert from 'node:assert/strict';
import {DatabaseSync} from 'node:sqlite';
import {mkdtempSync,rmSync,writeFileSync,readFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {createEvents,readLocalExclusions} from '../src/events.mjs';
const directory=mkdtempSync(join(tmpdir(),'kakao-local-exclusions-'));
const config={exclude_room_ids:['101:201','102:202','103:203','104:204']};
const excluded=config.exclude_room_ids;
let cursor='100',messages=[],sent=[],changeDuringRead=false,service;
const save=()=>writeFileSync(join(directory,'event-exclusions.json'),JSON.stringify(config));
const run=async(name,args)=>{
 if(name==='kakao_status')return {account:{userId:'1'}};
 if(name==='kakao_poll_events')return {account_id:'1',cursor,messages:args.cursor?messages:[]};
 if(name==='kakao_read_messages'&&changeDuringRead){save();changeDuringRead=false;}
 return {messages:[]};
};
const post=async(sub,event)=>{if(event.type==='verification')return {status:200,body:JSON.stringify({challenge:event.challenge})};sent.push({sub:sub.id,event});return {status:200,body:''};};
const params={name:'message.created',arguments:{include_own:true},delivery:{mode:'webhook',url:'https://example.com/webhook',secret:'whsec_'+Buffer.alloc(32,1).toString('base64')}};
const msg=(id,room,sender='2')=>({message_id:`${id}:1`,room_id:room,sender_id:sender,text:'synthetic'});
try {
 assert.equal(readLocalExclusions(directory).size,0);save();
 assert.deepEqual([...readLocalExclusions(directory)],excluded);
 service=createEvents(run,{directory,post});
 const one=await service.rpc('events/subscribe',params);
 const two=await service.rpc('events/subscribe',{...params,arguments:{room_id:'10:0'}});
 const db=new DatabaseSync(join(directory,'events.sqlite3'));
 const before=db.prepare('SELECT id,room,own,excluded_rooms FROM subscriptions ORDER BY id').all();
 messages=[...excluded.map((r,i)=>msg(101+i,r)),msg(105,'10:0'),msg(106,'10:0','1'),msg(107,'11:0')];cursor='107';
 await service.tick();
 assert.deepEqual(sent.filter(x=>x.sub===one.id).map(x=>x.event.data.room_id),['10:0','10:0','11:0']);
 assert.equal(sent.filter(x=>x.sub===two.id).length,1);
 assert.equal(db.prepare('SELECT count(*) AS n FROM deliveries').get().n,4);
 // Previously queued retry jobs are dropped without invoking webhook.
 for(let i=0;i<excluded.length;i++)db.prepare('INSERT INTO deliveries(id,subscription_id,account,payload,attempts,next) VALUES(?,?,?,?,?,?)').run('retry'+i,one.id,'1',JSON.stringify({data:msg(108+i,excluded[i])}),2,0);
 const count=sent.length;messages=[];await service.tick();assert.equal(sent.length,count);
 assert.equal(db.prepare("SELECT count(*) AS n FROM deliveries WHERE id LIKE 'retry%'").get().n,0);
 assert.deepEqual(db.prepare('SELECT id,room,own,excluded_rooms FROM subscriptions ORDER BY id').all(),before);
 service.close();service=createEvents(run,{directory,post});
 messages=[msg(112,excluded[0]),msg(113,'10:0')];cursor='113';await service.tick();assert.equal(sent.length,count+2);
 // Atomic config changes take effect even during a single delivery attempt.
 writeFileSync(join(directory,'event-exclusions.json'),JSON.stringify({exclude_room_ids:[]}));
 messages=[msg(114,excluded[0])];cursor='114';changeDuringRead=true;await service.tick();assert.equal(sent.length,count+2);
 // Invalid config cannot silently turn off exclusions or advance the cursor.
 writeFileSync(join(directory,'event-exclusions.json'),'{invalid');messages=[msg(115,excluded[0])];cursor='115';
 await assert.rejects(service.tick(),/Invalid local/);assert.equal(db.prepare('SELECT cursor FROM state').get().cursor,'114');
 save();await service.tick();assert.equal(sent.length,count+2);
 db.close();console.log('Local exclusions: exact four IDs; prequeue and queued retry suppression; allowed rooms/own filter; unchanged subscriptions; restart persistence; hot reload during delivery; invalid config blocks delivery passed.');
}finally{service?.close();rmSync(directory,{recursive:true,force:true});}
