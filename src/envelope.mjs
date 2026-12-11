// The hosted tunnel accepts a serialized request or response envelope only below 10,485,760 bytes.
export const ENVELOPE_LIMIT=10485760;
// Hosted outer metadata and its serializer are not observable here; this reserve is an assumption, not a measurement.
export const OUTER_RESERVE=262144;
export const RAW_LIMIT=7*1024*1024;
export const MAX_ID_BYTES=4096,MAX_META_BYTES=65536;
export const base64Length=bytes=>Math.ceil(bytes/3)*4;
// Bytes after embedding a frame as a JSON string with HTML-safe escaping. This also bounds embedding it as a nested object.
export function modeledBytes(text){
 let extra=2;
 for(let i=0;i<text.length;i++){
  const c=text.charCodeAt(i);
  if(c===34||c===92)extra+=1;else if(c===60||c===62||c===38)extra+=5;else if(c===0x2028||c===0x2029)extra+=3;
 }
 return Buffer.byteLength(text)+extra;
}
export const withinBudget=text=>modeledBytes(text)+OUTER_RESERVE<ENVELOPE_LIMIT;
// Bound what a reply can reflect before the SDK handles a request.
export function boundRequest(message){
 if(message?.method===undefined||message.id===undefined)return null;
 if(typeof message.id==='string'&&Buffer.byteLength(message.id)>MAX_ID_BYTES)return {jsonrpc:'2.0',id:null,error:{code:-32600,message:'Request id exceeds the local size bound.'}};
 const meta=message.params?._meta;
 if(meta!==undefined&&Buffer.byteLength(JSON.stringify(meta))>MAX_META_BYTES)return {jsonrpc:'2.0',id:message.id,error:{code:-32600,message:'Request metadata exceeds the local size bound.'}};
 return null;
}
// Replace a final response that would not fit. Content is never truncated.
export function fitResponse(message,text,detail){
 if(message?.id===undefined||withinBudget(JSON.stringify(message)))return message;
 const error={code:'too_large',retryable:false,stage:'response',...detail},result=message.result;
 const replacement=Array.isArray(result?.content)
  ?{jsonrpc:'2.0',id:message.id,result:{...(result.resultType?{resultType:result.resultType}:{}),content:[{type:'text',text}],structuredContent:{error},isError:true}}
  :{jsonrpc:'2.0',id:message.id,error:{code:-32603,message:text,data:error}};
 return withinBudget(JSON.stringify(replacement))?replacement:{jsonrpc:'2.0',id:null,error:{code:-32603,message:'Response exceeds the tunnel size budget.'}};
}
