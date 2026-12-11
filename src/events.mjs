import {batchData,publicMessage,quietMs} from './message-batch.mjs';
import { DatabaseSync } from 'node:sqlite';
import { mkdirSync, chmodSync, openSync, closeSync, readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { createHash, randomUUID } from 'node:crypto';
import { z } from 'zod';
import { callbackURL, signingKey, verifyCallback, postWebhook } from './event-webhook.mjs';
const roomId=z.string().regex(/^\d+:\d+$/);
const filters=z.object({room_id:roomId.optional(),folder_id:z.string().min(1).max(200).refine(value=>!value.includes('\0')).optional().describe('Custom folder ID from list_chat_folders. Membership refreshes dynamically; intersects room_id.'),exclude_room_ids:z.array(roomId).max(1000).default([]).transform(rooms=>[...new Set(rooms)].sort()),include_own:z.boolean().default(false)}).strict();
const localExclusionsSchema=z.object({exclude_room_ids:z.array(roomId).max(1000)}).strict();
export function readLocalExclusions(directory) {
 try {return new Set(localExclusionsSchema.parse(JSON.parse(readFileSync(join(directory,'event-exclusions.json'),'utf8'))).exclude_room_ids);}
 catch(error){if(error.code==='ENOENT')return new Set();throw new Error('Invalid local event exclusions configuration');}
}
const batchFilters=filters.extend({include_own:z.literal(true).default(true).describe('Ordinary own messages remain as mixed-batch context and always reset the quiet timer. Own-only batches and own AI items are suppressed.')});
const request=delivery=>z.discriminatedUnion('name',['message.created','message.batch'].map(name=>z.object({name:z.literal(name),arguments:(name==='message.batch'?batchFilters:filters).prefault({}),delivery,ttlMs:z.number().int().positive().nullable().optional(),cursor:z.string().nullable().optional(),_meta:z.record(z.string(),z.unknown()).optional()}).strict()));
const subscription=request(z.object({mode:z.literal('webhook'),url:z.string(),secret:z.string()}).strict());
// Unsubscribe identifies the subscription only; older callers still send the subscribe-shaped mode and secret.
const unsubscription=request(z.object({mode:z.literal('webhook').optional(),url:z.string(),secret:z.string().optional()}).strict());
const historyCursor=/^1\.(-?\d{1,16})\.(\d{1,16})\.([0-9a-f]{64})\.([0-9a-f]{16})$/;
export const recentSchema=z.object({limit:z.number().int().min(1).max(100).default(20),since:z.iso.datetime({offset:true}).optional(),before:z.string().max(160).regex(historyCursor).optional().describe('next_cursor from the previous page. Continues older events within that first page\'s since window.')});
export const eventDefinition={name:'message.created',description:'New messages observed in the connected Mac cache after subscription. Optional folder_id selects current custom-folder membership and intersects room_id. Folder changes apply to new observations and queued delivery checks, without replaying history. Missing or unreadable folders pause only matching subscriptions; no fallback to all chats. Recovery scans from each subscription cursor while messages remain cached. Own messages are excluded by default. Optional exclude_room_ids suppresses matching rooms before delivery and takes precedence over room_id. Detection pauses while the Mac or tunnel is offline; unsynced messages may be missing.',delivery:['webhook'],inputSchema:z.toJSONSchema(filters,{io:'input'}),payloadSchema:{type:'object',properties:Object.fromEntries(['message_id','room_id','room_name','sender_id','sent_at','text'].map(k=>[k,{type:'string'}]))}};
export const batchEventDefinition={name:'message.batch',description:'Per-room batches after five quiet minutes, extended by every ordinary or own AI message with no maximum age. Uses SYM short-chatter policy: suppress own-only batches and batches whose other senders only sent known short acknowledgements without questions or known attachments/mentions. Unknown metadata is retained. Own AI items are removed after extending the timer. Optional folder_id and room_id intersect; folder failures pause only affected subscriptions. Observed Mac cache only.',delivery:['webhook'],inputSchema:z.toJSONSchema(batchFilters,{io:'input'}),payloadSchema:{type:'object',properties:{room_id:{type:'string'},room_name:{type:'string'},message_ids:{type:'array',items:{type:'string'}},messages:{type:'array',items:eventDefinition.payloadSchema},count:{type:'integer'},quiet_ms:{const:quietMs},from_me:{type:'array',items:{type:'boolean'}},from_ai:{type:'array',items:{type:'boolean'}},from_me_count:{type:'integer'},others_count:{type:'integer'},from_ai_count:{type:'integer'}}}};
const retention=7*86400000;
export function createEvents(run,{directory=join(homedir(),'.codex/plugins/data/kakaotalk'),post=postWebhook,clock=Date.now}={}) {
 mkdirSync(directory,{recursive:true,mode:0o700}); chmodSync(directory,0o700);
 const file=join(directory,'events.sqlite3');closeSync(openSync(file,'a',0o600));chmodSync(file,0o600);
 const db=new DatabaseSync(file);
 db.exec(`CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY, account TEXT, cursor TEXT);
 CREATE TABLE IF NOT EXISTS subscriptions (id TEXT PRIMARY KEY, account TEXT, room TEXT, own INTEGER, callback_url TEXT, secret TEXT, expires INTEGER, baseline TEXT);
 CREATE TABLE IF NOT EXISTS deliveries (id TEXT PRIMARY KEY, subscription_id TEXT, account TEXT, payload TEXT, attempts INTEGER DEFAULT 0, next INTEGER, delivered INTEGER DEFAULT 0);
 CREATE UNIQUE INDEX IF NOT EXISTS deliveries_dedupe ON deliveries(subscription_id,id);`);
 // Additive migration preserves existing subscription IDs, filters and delivery state.
 const addColumn=(table,column,type)=>{if(!db.prepare(`PRAGMA table_info(${table})`).all().some(c=>c.name===column))db.exec(`ALTER TABLE ${table} ADD COLUMN ${column} ${type}`);};
 addColumn('subscriptions','folder','TEXT');
 addColumn('subscriptions','scan_cursor','TEXT');
 addColumn('subscriptions','event_name',"TEXT NOT NULL DEFAULT 'message.created'");
 db.exec('CREATE TABLE IF NOT EXISTS message_batches (subscription_id TEXT, generation TEXT, account TEXT, room TEXT, messages TEXT NOT NULL, last_observed INTEGER NOT NULL, PRIMARY KEY(subscription_id,room))');
 db.exec('UPDATE subscriptions SET scan_cursor=COALESCE((SELECT cursor FROM state WHERE id=1 AND state.account=subscriptions.account),baseline) WHERE scan_cursor IS NULL');
 addColumn('subscriptions','excluded_rooms',"TEXT NOT NULL DEFAULT '[]'");
 // NULL generation marks a lifetime that began before generations existed; it matches only its own NULL jobs.
 addColumn('subscriptions','generation','TEXT');addColumn('deliveries','generation','TEXT');addColumn('deliveries','created','INTEGER');addColumn('deliveries','seq','INTEGER');
 // Persist legacy insertion order once; later queue ordering must survive rowid changes.
 db.exec('UPDATE deliveries SET seq=rowid WHERE seq IS NULL');
 db.exec('CREATE INDEX IF NOT EXISTS deliveries_account_next ON deliveries(account,delivered,next,id)');
 const excludes=(sub,room)=>JSON.parse(sub.excluded_rooms).includes(room);
 const subscribing=new Map();
 let busy=false,closed=false;
 const ensureOpen=()=>{if(closed)throw Error('The event service is closed.');};
 const call=(op,params,signal)=>signal?run(op,params,{signal}):run(op,params);
 const identity=async signal=>String((await call('kakao_status',{},signal)).account.userId);
 const checkRoom=async(room,signal)=>{if(room)await call('kakao_read_messages',{room_id:room,limit:1},signal);};
 const folderRooms=async folder=>{
  if(!folder)return null;
  const rooms=new Set();let offset=0;
  do {
   const page=await run('kakao_list_chats',{folder_id:folder,limit:200,offset});
   if(!Array.isArray(page.chats))throw Error('Folder membership is unavailable.');
   for(const room of page.chats)rooms.add(roomId.parse(room.room_id));
   const next=page.next_offset;
   if(next===null)return rooms;
   if(!Number.isSafeInteger(next)||next<=offset)throw Error('Invalid folder membership pagination.');
   offset=next;
  }while(true);
 };
 const transaction=work=>{db.exec('BEGIN IMMEDIATE');try{const result=work();db.exec('COMMIT');return result;}catch(error){db.exec('ROLLBACK');throw error;}};
 const identify=p=>{const url=callbackURL(p.delivery.url);
  // Keep legacy IDs unchanged when the optional exclusion list is empty.
  const key=[p.name,p.arguments.room_id||null,p.arguments.include_own,url];if(p.arguments.exclude_room_ids.length)key.push(p.arguments.exclude_room_ids);if(p.arguments.folder_id)key.push({folder_id:p.arguments.folder_id});
  return {url,key:JSON.stringify(key),id:account=>'sub_'+createHash('sha256').update(JSON.stringify([account,...key])).digest('hex')};};
 const sweep=()=>transaction(()=>{const now=clock();
  db.prepare('DELETE FROM subscriptions WHERE expires<=?').run(now);
  db.prepare('DELETE FROM message_batches WHERE NOT EXISTS(SELECT 1 FROM subscriptions s WHERE s.id=message_batches.subscription_id AND s.account=message_batches.account AND s.generation IS message_batches.generation)').run();
  db.prepare('DELETE FROM deliveries WHERE delivered=0 AND NOT EXISTS(SELECT 1 FROM subscriptions s WHERE s.id=deliveries.subscription_id AND s.account=deliveries.account AND s.generation IS deliveries.generation)').run();
  // Pending rows of unknown age get one fixed grace from first sight; retries never move it.
  db.prepare('UPDATE deliveries SET created=? WHERE created IS NULL AND delivered=0').run(now);
  db.prepare('DELETE FROM deliveries WHERE delivered=0 AND created<? OR delivered=1 AND next<?').run(now-retention,now-retention);});
 // From these checks to the request's creation nothing yields, so no unsubscribe, expiry or close in this process interleaves; the write lock orders other connections.
 const start=(job,event)=>{
  const room=event.data.room_id,local=readLocalExclusions(directory);
  try{db.exec('BEGIN IMMEDIATE');}catch(error){if(error.errcode===5)return null;throw error;}
  try{
   const now=clock(),sub=db.prepare('SELECT * FROM subscriptions WHERE id=? AND account=? AND generation IS ? AND expires>?').get(job.subscription_id,job.account,job.generation,now);
   const live=sub&&db.prepare('SELECT 1 FROM deliveries WHERE id=? AND delivered=0 AND attempts<8 AND next<=? AND generation IS ?').get(job.id,now,job.generation);
   let started=null;
   if(live&&(local.has(room)||excludes(sub,room)))db.prepare('DELETE FROM deliveries WHERE id=? AND delivered=0').run(job.id);
   else if(live)started=post(sub,event);
   db.exec('COMMIT');return started;
  }catch(error){db.exec('ROLLBACK');throw error;}
 };
 // A request that started before its subscription ended still completed; keep it as history without reviving a retry.
 const delivered=job=>transaction(()=>{const now=clock();
  if(!db.prepare('UPDATE deliveries SET delivered=1,attempts=attempts+1,next=? WHERE id=? AND delivered=0 AND generation IS ?').run(now,job.id,job.generation).changes)db.prepare('INSERT OR IGNORE INTO deliveries(id,subscription_id,account,payload,attempts,next,delivered,generation,created,seq) VALUES(?,?,?,?,?,?,1,?,?,?)').run(job.id,job.subscription_id,job.account,job.payload,job.attempts+1,now,job.generation,job.created,job.seq);});
 const retry=job=>db.prepare('UPDATE deliveries SET attempts=attempts+1,next=? WHERE id=? AND delivered=0 AND generation IS ?').run(clock()+Math.min(3600000,5000*2**job.attempts),job.id,job.generation);
 return {
  async rpc(method,params={}) {
   ensureOpen();
   if(method==='events/list'){await identity();return {events:[eventDefinition,batchEventDefinition]};}
   if(method==='events/unsubscribe'){
    const {key,id}=identify(unsubscription.parse(params)),account=await identity();ensureOpen();
    transaction(()=>{db.prepare('DELETE FROM message_batches WHERE subscription_id=? AND account=?').run(id(account),account);db.prepare('DELETE FROM deliveries WHERE subscription_id=? AND account=? AND delivered=0').run(id(account),account);db.prepare('DELETE FROM subscriptions WHERE id=? AND account=?').run(id(account),account);});
    subscribing.delete(key);return {};
   }
   if(method!=='events/subscribe')throw Error('Unknown event method');
   const p=subscription.parse(params),{url,key,id:identifier}=identify(p);signingKey(p.delivery.secret);
   const token={};subscribing.set(key,token);
   const current=()=>{ensureOpen();if(subscribing.get(key)!==token)throw Error('A later subscribe or unsubscribe replaced this request.');};
   try {
    const account=await identity(),id=identifier(account);
    await checkRoom(p.arguments.room_id);
    if(!db.prepare('SELECT 1 FROM subscriptions WHERE id=? AND account=? AND expires>?').get(id,account,clock()))await folderRooms(p.arguments.folder_id);
    current();
    await verifyCallback({id,callback_url:url,secret:p.delivery.secret},post);
    if(await identity()!==account)throw Error('The connected account changed.');
    // Seed before subscribing so existing history is never replayed as new messages.
    const seed=await run('kakao_poll_events',{});
    if(String(seed.account_id)!==account)throw Error('The connected account changed.');
    current();
    const expires=transaction(()=>{
     const now=clock(),expires=now+Math.min(p.ttlMs??86400000,86400000),state=db.prepare('SELECT * FROM state WHERE id=1').get();
     if(!state||state.account!==account||!db.prepare('SELECT 1 FROM subscriptions WHERE account=? AND expires>?').get(account,now))db.prepare('INSERT OR REPLACE INTO state VALUES(1,?,?)').run(account,seed.cursor);
     // An active renewal keeps its lifetime: generation, baseline, cursor and queued jobs stay as they are.
     if(db.prepare('UPDATE subscriptions SET secret=?,expires=? WHERE id=? AND account=? AND expires>?').run(p.delivery.secret,expires,id,account,now).changes)return expires;
     db.prepare('DELETE FROM message_batches WHERE subscription_id=? AND account=?').run(id,account);
     db.prepare('DELETE FROM deliveries WHERE subscription_id=? AND account=? AND delivered=0').run(id,account);
     db.prepare('INSERT OR REPLACE INTO subscriptions (id,account,room,own,callback_url,secret,expires,baseline,excluded_rooms,generation,folder,scan_cursor,event_name) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)').run(id,account,p.arguments.room_id??null,p.arguments.include_own?1:0,url,p.delivery.secret,expires,seed.cursor,JSON.stringify(p.arguments.exclude_room_ids),randomUUID(),p.arguments.folder_id??null,seed.cursor,p.name);
     return expires;
    });
    return {id,refreshBefore:new Date(expires).toISOString(),cursor:null,truncated:p.cursor!=null};
   } finally {if(subscribing.get(key)===token)subscribing.delete(key);}
  },
  async recent(input,{signal}={}) {
   ensureOpen();signal?.throwIfAborted();
   const p=recentSchema.parse(input),account=await identity(signal);ensureOpen();
   const scope=createHash('sha256').update(account).digest('hex').slice(0,16);
   let since=p.since?Date.parse(p.since):clock()-86400000,before=[];
   if(p.before){const [,pinned,next,id,owner]=historyCursor.exec(p.before);
    if(owner!==scope||p.since&&since!==Number(pinned))throw Error('The history cursor belongs to another account or since.');
    since=Number(pinned);before=[Number(next),Number(next),id];}
   const rows=db.prepare(`SELECT id,payload,next FROM deliveries WHERE account=? AND delivered=1 AND next>=?${before.length?' AND (next<? OR next=? AND id<?)':''} ORDER BY next DESC,id DESC LIMIT ?`).all(account,since,...before,p.limit+1);
   const page=rows.slice(0,p.limit),events=[];
   // A cancelled call stops the scan instead of hiding events as unavailable rooms.
   for(const row of page){signal?.throwIfAborted();const e=JSON.parse(row.payload);try{await checkRoom(e.data.room_id,signal);events.push(e);}catch{}}
   signal?.throwIfAborted();
   if(rows.length<=p.limit)return {events,has_more:false};
   // The cursor follows the last scanned row, so a page whose events were all filtered still advances.
   const last=page.at(-1);return {events,has_more:true,next_cursor:`1.${since}.${last.next}.${last.id}.${scope}`};
  },
  async tick() {
   if(busy||closed)return;busy=true;
   try {
    sweep();
    const state=db.prepare('SELECT * FROM state WHERE id=1').get();if(!state)return;
    const subs=db.prepare('SELECT * FROM subscriptions WHERE expires>? AND account=?').all(clock(),state.account);
    if(!subs.length)return;
    const localExcluded=readLocalExclusions(directory),membership=new Map(),blockedFolders=new Set();
    for(const {folder} of subs){
     if(!folder||membership.has(folder)||blockedFolders.has(folder))continue;
     try{membership.set(folder,await folderRooms(folder));}catch{blockedFolders.add(folder);}
     if(closed)return;
    }
    const groups=new Map(),caughtUp=new Set();
    for(const sub of subs){
     if(blockedFolders.has(sub.folder))continue;
     const cursor=sub.scan_cursor;
     if(!groups.has(cursor))groups.set(cursor,[]);
     groups.get(cursor).push(sub);
    }
    for(const [cursor,group] of groups){
     let batch;
     try{batch=await run('kakao_poll_events',{cursor});}catch{if(closed)return;continue;}
     if(closed)return;
     if(String(batch.account_id)!==state.account){transaction(()=>{db.prepare('DELETE FROM deliveries WHERE account=? AND delivered=0').run(state.account);db.prepare('DELETE FROM subscriptions WHERE account=?').run(state.account);db.prepare('DELETE FROM message_batches WHERE account=?').run(state.account);});return;}
     transaction(()=>{
      if(db.prepare('SELECT account FROM state WHERE id=1').get()?.account!==state.account)return;
      const now=clock();
      let seq=db.prepare('SELECT ifnull(max(seq),0) AS n FROM deliveries').get().n;
      for(const sub of group){
       // A replaced, expired or concurrently advanced lifetime cannot consume this batch.
       if(!db.prepare('SELECT 1 FROM subscriptions WHERE id=? AND account=? AND generation IS ? AND scan_cursor=? AND expires>?').get(sub.id,state.account,sub.generation,cursor,now))continue;
       for(const m of batch.messages){
        if(BigInt(m.message_id.split(':')[0])<=BigInt(cursor)||BigInt(m.message_id.split(':')[0])<=BigInt(sub.baseline)||localExcluded.has(m.room_id)||excludes(sub,m.room_id)||sub.folder&&!membership.get(sub.folder).has(m.room_id)||sub.room&&sub.room!==m.room_id||!sub.own&&m.sender_id===state.account)continue;
        if(sub.event_name==='message.batch'){
         if(m.sender_id==='0'||m.type_code===0)continue;
         const pending=db.prepare('SELECT messages FROM message_batches WHERE subscription_id=? AND room=? AND generation IS ?').get(sub.id,m.room_id,sub.generation);
         const buffered=pending?JSON.parse(pending.messages):[];
         if(!buffered.some(previous=>previous.message_id===m.message_id))buffered.push(m);
         db.prepare('INSERT OR REPLACE INTO message_batches(subscription_id,generation,account,room,messages,last_observed) VALUES(?,?,?,?,?,?)').run(sub.id,sub.generation,state.account,m.room_id,JSON.stringify(buffered),now);
         continue;
        }
        const id=createHash('sha256').update(sub.id+':'+m.room_id+':'+m.message_id).digest('hex');
        const data=publicMessage(m);data.sent_at??=new Date(clock()).toISOString();
        const event={eventId:id,name:'message.created',timestamp:new Date().toISOString(),data,cursor:null};
        db.prepare('INSERT OR IGNORE INTO deliveries(id,subscription_id,account,payload,next,generation,created,seq) VALUES(?,?,?,?,?,?,?,?)').run(id,sub.id,state.account,JSON.stringify(event),now,sub.generation,now,++seq);
       }
       db.prepare('UPDATE subscriptions SET scan_cursor=? WHERE id=? AND generation IS ?').run(batch.cursor,sub.id,sub.generation);
       if(batch.has_more===false||batch.has_more===undefined&&batch.messages.length<200)caughtUp.add(sub.id);
      }
      // Keep the legacy cursor as an account high-water mark, never as a recovery cursor.
      const current=db.prepare('SELECT cursor FROM state WHERE id=1 AND account=?').get(state.account);
      if(current&&BigInt(batch.cursor)>BigInt(current.cursor))db.prepare('UPDATE state SET cursor=? WHERE id=1').run(batch.cursor);
     });
    }
    transaction(()=>{
     const now=clock();let seq=db.prepare('SELECT ifnull(max(seq),0) AS n FROM deliveries').get().n;
     const due=db.prepare('SELECT b.*,s.folder FROM message_batches b JOIN subscriptions s ON s.id=b.subscription_id AND s.account=b.account AND s.generation IS b.generation WHERE b.account=? AND s.expires>? AND b.last_observed<=?').all(state.account,now,now-quietMs);
     for(const batch of due){
      if(!caughtUp.has(batch.subscription_id)||blockedFolders.has(batch.folder))continue;
      const buffered=JSON.parse(batch.messages),data=batchData(state.account,buffered);
      if(data&&(!batch.folder||membership.get(batch.folder)?.has(batch.room))){
       const id=createHash('sha256').update(batch.subscription_id+':batch:'+batch.room+':'+buffered.map(message=>message.message_id).join(',')).digest('hex');
       const event={eventId:id,name:'message.batch',timestamp:new Date(now).toISOString(),data,cursor:null};
       db.prepare('INSERT OR IGNORE INTO deliveries(id,subscription_id,account,payload,next,generation,created,seq) VALUES(?,?,?,?,?,?,?,?)').run(id,batch.subscription_id,state.account,JSON.stringify(event),now,batch.generation,now,++seq);
      }
      db.prepare('DELETE FROM message_batches WHERE subscription_id=? AND room=? AND generation IS ?').run(batch.subscription_id,batch.room,batch.generation);
     }
    });
    const now=clock(),jobs=[];
    // Give each live subscription a delivery budget so a failed queue cannot occupy every slot.
    for(const sub of db.prepare('SELECT id,folder FROM subscriptions WHERE account=? AND expires>?').all(state.account,now)){
     if(blockedFolders.has(sub.folder))continue;
     jobs.push(...db.prepare('SELECT d.*,s.excluded_rooms,s.folder FROM deliveries d JOIN subscriptions s ON s.id=d.subscription_id AND s.account=d.account AND s.generation IS d.generation WHERE s.id=? AND d.account=? AND d.delivered=0 AND d.attempts<8 AND d.next<=? AND s.expires>? ORDER BY d.next,d.seq,d.id LIMIT 20').all(sub.id,state.account,now,now));
    }
    for(const job of jobs){
     let response;
     try {
      if(blockedFolders.has(job.folder))continue;
      const event=JSON.parse(job.payload),room=event.data.room_id;
      // Recheck persisted queued/retry jobs before any webhook is sent.
      if(readLocalExclusions(directory).has(room)||excludes(job,room)){db.prepare('DELETE FROM deliveries WHERE id=? AND delivered=0').run(job.id);continue;}
      await checkRoom(room);if(closed)return;
      if(job.folder){
       let rooms;
       try{rooms=await folderRooms(job.folder);}catch{if(closed)return;blockedFolders.add(job.folder);continue;}
       if(!rooms.has(room)){db.prepare('DELETE FROM deliveries WHERE id=? AND delivered=0').run(job.id);continue;}
      }
      if(closed)return;
      const account=await identity();if(closed)return;if(account!==state.account)break;
      const started=start(job,event);if(!started)continue;
      response=await started;if(closed)return;
     }catch{if(closed)return;retry(job);continue;}
     if(response?.status>=200&&response.status<300)delivered(job);else retry(job);
    }
   }finally{busy=false;}
  },
  close(){if(!closed){closed=true;db.close();}}
 };
}
