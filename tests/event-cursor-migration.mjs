import assert from 'node:assert/strict';
import {mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {createEvents} from '../src/events.mjs';
const directory=mkdtempSync(join(tmpdir(),'kakao-cursor-migration-'));
const db=new DatabaseSync(join(directory,'events.sqlite3'));
const secret='whsec_'+Buffer.alloc(32,1).toString('base64');
const data=log=>({message_id:log+':0',room_id:'10:0',sender_id:'2',text:'synthetic'});
const payload=log=>JSON.stringify({eventId:'existing-'+log,name:'message.created',data:data(log)});
db.exec(`CREATE TABLE state(id INTEGER PRIMARY KEY,account TEXT,cursor TEXT);
 INSERT INTO state VALUES(1,'1','125');
 CREATE TABLE subscriptions(id TEXT PRIMARY KEY,account TEXT,room TEXT,own INTEGER,callback_url TEXT,secret TEXT,expires INTEGER,baseline TEXT);
 CREATE TABLE deliveries(id TEXT PRIMARY KEY,subscription_id TEXT,account TEXT,payload TEXT,attempts INTEGER DEFAULT 0,next INTEGER,delivered INTEGER DEFAULT 0);`);
db.prepare('INSERT INTO subscriptions VALUES(?,?,?,?,?,?,?,?)').run('legacy','1','10:0',0,'https://example.com/webhook',secret,Date.now()+86400000,'100');
db.prepare('INSERT INTO deliveries VALUES(?,?,?,?,?,?,?)').run('existing-101','legacy','1',payload(101),1,Date.now(),1);
db.prepare('INSERT INTO deliveries VALUES(?,?,?,?,?,?,?)').run('existing-124','legacy','1',payload(124),2,0,0);
const sent=[],scans=[];
const run=async(name,args)=>{
 if(name==='kakao_status')return {account:{userId:'1'}};
 if(name==='kakao_read_messages')return {messages:[]};
 if(name==='kakao_poll_events'){
  scans.push(args.cursor);
  return {account_id:'1',cursor:'126',messages:Number(args.cursor)<126?[data(126)]:[]};
 }
 throw Error('Unexpected operation');
};
const post=async(sub,event)=>{sent.push(event.data.message_id);return {status:200};};
let service=createEvents(run,{directory,post});
try{
 const migrated=db.prepare('SELECT * FROM subscriptions WHERE id=?').get('legacy');
 assert.equal(migrated.scan_cursor,'125','legacy progress comes from account cursor, never baseline');
 assert.equal(migrated.baseline,'100');assert.equal(migrated.generation,null);assert.equal(migrated.folder,null);
 assert.equal(db.prepare('SELECT attempts FROM deliveries WHERE id=?').get('existing-124').attempts,2);
 await service.tick();assert.deepEqual(scans,['125']);assert.deepEqual(sent,['124:0','126:0']);
 assert.equal(db.prepare('SELECT scan_cursor FROM subscriptions WHERE id=?').get('legacy').scan_cursor,'126');
 service.close();service=createEvents(run,{directory,post});
 await service.tick();assert.deepEqual(scans,['125','126']);assert.equal(sent.length,2,'migration and restart do not replay history or queued delivery');
 console.log('Cursor migration passed: legacy account progress, baseline and lifetime preservation, queued attempt preservation, backlog delivery, restart and no history replay.');
}finally{service.close();db.close();rmSync(directory,{recursive:true,force:true});}
