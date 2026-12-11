import assert from 'node:assert/strict';
import { mkdtemp,readFile,rm,symlink } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { basename, join } from 'node:path';
import { createHash } from 'node:crypto';
import { stageAttachment } from '../src/staging.mjs';
const dir=await mkdtemp(join(tmpdir(),'kakao-staging-'));
const data=Buffer.from('synthetic attachment'),args={filename:'test.txt',content_base64:data.toString('base64'),sha256:createHash('sha256').update(data).digest('hex')};
try{const result=await stageAttachment(args,dir);assert.deepEqual(await readFile(result.path),data);assert.equal(result.sent,false);assert.equal(basename(result.path),args.filename);assert.deepEqual(await stageAttachment(args,dir),result);
await assert.rejects(stageAttachment({...args,filename:'../secret'},dir));await assert.rejects(stageAttachment({...args,sha256:'0'.repeat(64)},dir));
await rm(result.path);await symlink('/etc/hosts',result.path);await assert.rejects(stageAttachment(args,dir));console.log('Attachment integrity, idempotency, traversal and symlink checks passed.');}finally{await rm(dir,{recursive:true,force:true});}
