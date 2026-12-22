#!/bin/sh
# Hands one synthetic events.sqlite3 from the Node service (kakaotalk-mcp edcc693) to the Rust port and back.
# Usage: scripts/compat_node.sh /path/to/kakaotalk-mcp
# Needs node and the repo's node_modules. Uses only temporary directories, mock workers and mock webhooks.
set -eu
repo=$1
here=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/js/src" "$work/store"
for f in events.mjs event-webhook.mjs message-batch.mjs sym-message-policy.mjs; do
  git -C "$repo" show "edcc693:src/$f" > "$work/js/src/$f"
done
ln -s "$repo/node_modules" "$work/js/node_modules"
echo '{"type":"module"}' > "$work/js/package.json"
cat > "$work/js/compat.mjs" <<'JS'
import {readFileSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {createEvents} from './src/events.mjs';
const [phase,directory]=process.argv.slice(2);
const secret='whsec_'+Buffer.alloc(32,1).toString('base64');
const request=(name,args)=>({name,arguments:args,delivery:{mode:'webhook',url:'https://example.com/webhook',secret}});
const messages=[101,102].map(log=>({message_id:log+':0',room_id:'10:0',room_name:'synthetic',sender_id:'2',text:'업무 자료를 보내 주세요',type_code:1,batch_context:{plain_text:true}}));
const run=async(name,args)=>name==='kakao_status'?{account:{userId:'1'}}:name==='kakao_list_chats'?{chats:[{room_id:'10:0'}],next_offset:null}:name==='kakao_poll_events'?{account_id:'1',cursor:args.cursor?'103':'100',has_more:false,messages:args.cursor?messages:[]}:{messages:[]};
const sent=[];
const post=fail=>async(sub,event)=>{if(event.type==='verification')return {status:200,body:JSON.stringify({challenge:event.challenge})};if(fail(event))return {status:503};sent.push(event.eventId);return {status:200};};
if(phase==='write'){
 const now=Date.now();
 const service=createEvents(run,{directory,post:post(e=>e.data.message_id==='102:0'),clock:()=>now});
 const created=await service.rpc('events/subscribe',request('message.created',{room_id:'10:0'}));
 const batch=await service.rpc('events/subscribe',request('message.batch',{folder_id:'a'}));
 await service.tick();
 const recent=(await service.recent({})).events.map(e=>e.eventId);
 service.close();
 const {DatabaseSync}=await import('node:sqlite');const db=new DatabaseSync(join(directory,'events.sqlite3'));
 const pending=db.prepare('SELECT id FROM deliveries WHERE delivered=0').all().map(r=>r.id);db.close();
 if(sent.length!==1||pending.length!==1)throw Error('unexpected Node setup '+JSON.stringify({sent,pending}));
 writeFileSync(join(directory,'node.json'),JSON.stringify({now,ids:{created:created.id,batch:batch.id},delivered:recent,pending:pending[0],messages}));
}else{
 const rust=JSON.parse(readFileSync(join(directory,'rust.json'),'utf8'));
 const service=createEvents(run,{directory,post:post(()=>false),clock:()=>rust.now+1000});
 const recent=(await service.recent({since:new Date(rust.now-86400000).toISOString()})).events.map(e=>e.eventId);
 for(const id of rust.sent)if(!recent.includes(id))throw Error('Node cannot read Rust delivery '+id);
 await service.tick();service.close();
 if(sent.length)throw Error('Node replayed after Rust: '+sent.join());
 console.log(`Node read ${recent.length} delivered events including ${rust.sent.length} written by Rust, and sent nothing again.`);
}
JS
node "$work/js/compat.mjs" write "$work/store"
KT_EVENTS_COMPAT_DIR="$work/store" cargo test --offline --manifest-path "$here/Cargo.toml" --test compat_node -- --ignored --exact continues_a_store_written_by_node
node "$work/js/compat.mjs" read "$work/store"
