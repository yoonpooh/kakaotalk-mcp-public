import {messageBatchPolicy} from './sym-message-policy.mjs';
export const quietMs=300000;
export const isAI=message=>/^\[AI발신\](?:\r?\n|$)/i.test((message.text||'').slice(0,1000).replace(/<[^>]*>/g,''));
export const publicMessage=({type_code,batch_context,...message})=>message;
export function batchData(owner,buffer){
 const messages=buffer.filter(message=>!(message.sender_id===owner&&isAI(message)));
 const policy=messageBatchPolicy(owner,messages.map(message=>({source:{sender_id:message.sender_id,body:message.text,
  mentions:message.batch_context?.plain_text===true?[]:null,attachments:message.batch_context?.plain_text===true?[]:null}})));
 if(!messages.length||policy.suppress)return null;
 const from_me=messages.map(message=>message.sender_id===owner),from_ai=messages.map(isAI);
 return {room_id:messages[0].room_id,room_name:messages.at(-1).room_name??'',message_ids:messages.map(message=>message.message_id),messages:messages.map(publicMessage),
  from_me,from_ai,from_me_count:from_me.filter(Boolean).length,others_count:from_me.filter(value=>!value).length,from_ai_count:from_ai.filter(Boolean).length,count:messages.length,quiet_ms:quietMs};
}
