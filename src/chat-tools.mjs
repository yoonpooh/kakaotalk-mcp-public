import {z} from 'zod';

const id=z.string().min(1).max(512).describe('Exact identifier returned by this connection; never infer it.');
const limit=z.number().int().min(1).max(100).default(50);
const cursor=z.string().min(1).max(4096).optional().describe('Opaque next_cursor returned for this exact tool and filters.');
export const attachmentFields={room_id:id,message_id:id,attachment_id:id};
const page={limit,cursor};
const filters={folder_id:z.string().min(1).max(200).optional().describe('KakaoTalk only; Messages returns unsupported_filter.'),unread_only:z.boolean().optional().describe('KakaoTalk only; Messages returns unsupported_filter.'),since:z.iso.date().optional().describe('KakaoTalk only: inclusive KST date.'),until:z.iso.date().optional().describe('KakaoTalk only: inclusive KST date.')};
const selected={room_id:id,message_id:id};
const textResult=result=>({content:[{type:'text',text:JSON.stringify(result)}],structuredContent:result});
const scope='Only messages and attachments available to the connected Mac. Unsynced history may be missing.';
const definitions=[
 ['list_chat_rooms','List Chat Rooms','List cached conversations. Continue next_cursor until has_more is false.',{...page,folder_id:filters.folder_id,unread_only:filters.unread_only,query:z.string().min(1).max(200).optional()}],
 ['list_chat_messages','List Chat Messages','Read cached messages in a selected room, newest first. Continue next_cursor until has_more is false.',{...page,...filters,room_id:id}],
 ['search_chat_messages','Search Chat Messages','Search cached message text literally. Continue next_cursor even after an empty page while has_more is true.',{...page,...filters,room_id:id.optional(),query:z.string().min(1).max(200)}],
 ['get_chat_message','Get Chat Message','Read one exact cached message in its selected room.',selected],
 ['list_message_attachments','List Message Attachments','List attachment IDs belonging to one exact message. Use read_image for visual analysis; a local path alone is not an image input.',selected],
 ['read_image','Read Image','Return actual PNG, JPEG, GIF or WebP image bytes as MCP image content for AI vision, up to 7 MiB. Never infer contents from nearby text. Uses already-downloaded Messages files or downloads the selected Kakao photo. Client vision/display support must be verified separately.',attachmentFields],
 ['download_attachment','Download Attachment','Return a private Mac path and metadata for one selected attachment, up to 100 MiB. This does not attach the file to a cloud chat. Use read_image for AI vision.',attachmentFields],
];
export const commonNames=new Set(definitions.map(([name])=>name));
export function registerChatTools(server,{service,run}){
 const binding=(name,p)=>JSON.stringify([service,name,p.room_id??null,p.query??null,p.folder_id??null,p.unread_only??null,p.since??null,p.until??null]);
 function decode(name,p){
  if(!p.cursor)return service==='kakaotalk'||name==='list_chat_rooms'?0:null;
  let token;
  try{token=JSON.parse(Buffer.from(p.cursor,'base64url').toString());}catch{throw new Error('invalid_cursor');}
  if(!token||typeof token!=='object'||token.binding!==binding(name,p)||!(Number.isSafeInteger(token.value)&&token.value>=0||typeof token.value==='string'&&/^\d+$/.test(token.value)))throw new Error('invalid_cursor');
  return token.value;
 }
 const encode=(name,p,value)=>value===null||value===undefined?null:Buffer.from(JSON.stringify({binding:binding(name,p),value})).toString('base64url');
 function message(m){
  return {message_id:m.message_id,room_ids:m.room_ids??[m.room_id],text:m.text??null,
   body_unavailable:m.body_unavailable??false,sent_at:m.sent_at??null,is_from_me:m.is_from_me??false,
   sender:m.sender??null,attachments:service==='messages'?(m.attachments??[]):
    m.attachment?.download_available?[{attachment_id:'0',name:m.attachment.name??null,mime_type:null,size_bytes:null}]:[],
   details:service==='kakaotalk'?{room_name:m.room_name,type:m.type,newer_than_last_seen:m.newer_than_last_seen}:{service:m.service}};
 }
 async function execute(name,p,signal){
  const kakao=service==='kakaotalk';
  if(!kakao&&Object.keys(filters).some(key=>p[key]!==undefined))throw new Error('unsupported_filter');
  if(['read_image','download_attachment','list_message_attachments'].includes(name)){
   const op=kakao?{read_image:'kakao_read_image',download_attachment:'kakao_get_attachment',list_message_attachments:'kakao_list_attachments'}[name]:{read_image:'image',download_attachment:'download',list_message_attachments:'attachments'}[name];
   const r=await run(op,p,{signal});
   if(name==='list_message_attachments')return r;
   if(name==='download_attachment')return {room_id:p.room_id,message_id:p.message_id,attachment_id:p.attachment_id,
    path:r.path,filename:r.filename,mime_type:r.mime_type,size_bytes:r.bytes,sha256:r.sha256,location:'connected_mac'};
   const {image,...metadata}=r;
   return {content:[{type:'text',text:JSON.stringify(metadata)},{type:'image',data:image,mimeType:r.mime_type}],structuredContent:metadata};
  }
  if(name==='get_chat_message'){
   const r=await run(kakao?'kakao_get_message':'get',{...p,limit:1},{signal});
   if(r.messages.length!==1)throw new Error('message_not_found');
   return {message:message(r.messages[0]),cache_scope:scope};
  }
  const value=decode(name,p),params={...p};delete params.cursor;
  if(kakao||name==='list_chat_rooms')params.offset=Number(value);else if(value!==null)params.before_id=String(value);
  const op=kakao?{list_chat_rooms:'kakao_list_chats',list_chat_messages:'kakao_read_messages',search_chat_messages:'kakao_search_messages'}[name]:{list_chat_rooms:'rooms',list_chat_messages:'messages',search_chat_messages:'search'}[name];
  const r=await run(op,params,{signal});
  const next=kakao?r.next_offset:name==='list_chat_rooms'?(r.has_more?params.offset+params.limit:null):r.next_before_id;
  if(name==='list_chat_rooms')return {rooms:(r.chats??r.rooms).map(c=>({room_id:c.room_id,name:c.name,last_message_at:c.last_message_at??c.last_updated_at??null,
   details:kakao?{name_source:c.name_source,unread_count:c.unread_count,member_count:c.member_count}:{participants:c.participants,service:c.service}})),has_more:next!==null&&next!==undefined,next_cursor:encode(name,p,next),cache_scope:scope};
  return {messages:r.messages.map(message),has_more:next!==null&&next!==undefined,next_cursor:encode(name,p,next),cache_scope:scope,
   scanned:r.scanned??r.messages.length,unreadable_bodies:r.unreadable_bodies??0};
 }
 for(const [name,title,description,inputSchema] of definitions)server.registerTool(name,{title,description,inputSchema,
  annotations:{readOnlyHint:true,destructiveHint:false,idempotentHint:true,openWorldHint:service==='kakaotalk'&&['read_image','download_attachment'].includes(name)}},async(p,extra)=>{
   try{const result=await execute(name,p,extra?.signal);return result.content?result:textResult(result);}
   catch(error){const code=error?.detail?.code??(['invalid_cursor','message_not_found','unsupported_filter'].includes(error.message)?error.message:'attachment_or_read_failed');
    return {isError:true,...textResult({error:{code,retryable:error?.detail?.retryable??false},message:'Read failed (unsupported_filter means this service does not provide that filter). Check exact room/message/attachment IDs, availability, supported image format and size. No messages were sent or marked read.'})};}
  });
}
