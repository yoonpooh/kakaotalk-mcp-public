import { mkdir, open, realpath, link, unlink, lstat } from 'node:fs/promises';
import { join } from 'node:path';
import { homedir } from 'node:os';
import { createHash, randomUUID } from 'node:crypto';
import { constants } from 'node:fs';
import { z } from 'zod';
import { RAW_LIMIT, base64Length } from './envelope.mjs';
const maximum=RAW_LIMIT;
export const stagingSchema=z.object({
 filename:z.string().min(1).max(160).regex(/^[^/\\\x00-\x1f]+$/).refine(n=>n!=='.'&&n!=='..').describe('File name, without directory components.'),
 content_base64:z.string().min(4).max(base64Length(maximum)).describe('Base64-encoded bytes of the file explicitly supplied for sending; maximum 7 MiB decoded so the whole request fits the tunnel size limit. Do not invent or reconstruct image bytes.'),
 sha256:z.string().regex(/^[a-f0-9]{64}$/).describe('SHA-256 digest of the original file bytes.'),
}).strict();
const tooLarge=()=>Object.assign(Error('Attachment exceeds the 7 MiB staging limit.'),{tooLarge:true});
async function matches(path,size,digest){
 const existing=await open(path,constants.O_RDONLY|constants.O_NOFOLLOW);
 try{const stat=await existing.stat();return stat.isFile()&&stat.size===size&&createHash('sha256').update(await existing.readFile()).digest('hex')===digest;}finally{await existing.close();}
}
export async function stageAttachment(raw,directory=join(homedir(),'.codex/plugins/data/kakaotalk/staged'),fs={open,link,unlink}) {
 const input=stagingSchema.parse(raw);
 // Same accepted language as the former grouped pattern, without its regexp stack overflow on multi-MiB input.
 if(input.content_base64.length%4!==0||!/^[A-Za-z0-9+/]*={0,2}$/.test(input.content_base64))throw Error('Invalid base64 file data.');
 // Reject an oversized decoded length before decoding or creating any file.
 if(input.content_base64.length/4*3-(input.content_base64.endsWith('==')?2:input.content_base64.endsWith('=')?1:0)>maximum)throw tooLarge();
 const bytes=Buffer.from(input.content_base64,'base64');
 if(!bytes.length||bytes.toString('base64')!==input.content_base64)throw Error('Invalid attachment size or encoding.');
 const digest=createHash('sha256').update(bytes).digest('hex');if(digest!==input.sha256)throw Error('Attachment checksum does not match.');
 await mkdir(directory,{recursive:true,mode:0o700});
 // Keep the original name as the basename: KakaoTalk shows it to the recipient. The digest directory keeps names apart.
 const root=join(await realpath(directory),digest);
 await mkdir(root,{mode:0o700}).catch(error=>{if(error.code!=='EEXIST')throw error;});
 if(!(await lstat(root)).isDirectory())throw Error('Unsafe staging directory.');
 const path=join(root,input.filename);
 // Publish only a complete private file through an exclusive link, so a retry never sees or replaces a partial final file.
 const temporary=join(root,'.'+randomUUID()+'.partial');
 const file=await fs.open(temporary,constants.O_WRONLY|constants.O_CREAT|constants.O_EXCL|constants.O_NOFOLLOW,0o600);
 try{
  try{await file.writeFile(bytes);await file.sync();}finally{await file.close();}
  try{await fs.link(temporary,path);}
  catch(error){if(error.code!=='EEXIST')throw error;if(!await matches(path,bytes.length,digest))throw Error('Existing staged file differs.');}
 }finally{await fs.unlink(temporary).catch(()=>{});}
 return {path,filename:input.filename,bytes:bytes.length,sha256:digest,sent:false};
}
