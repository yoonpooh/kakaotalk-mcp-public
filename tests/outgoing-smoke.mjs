// Read-only against KakaoTalk; creates local plans but never claims or sends them.
import assert from 'node:assert/strict';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { fileURLToPath } from 'node:url';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { randomUUID } from 'node:crypto';
const roomId = process.argv[3];
assert(roomId, 'Pass server path and an explicitly selected room ID');
const c = new Client({ name: 'kakao-no-send-smoke', version: '1.0.0' });
const temp = await mkdtemp(join(tmpdir(), 'kakao-no-send-'));
const call = async (name, args = {}) => {
  const r = await c.callTool({name, arguments: args}, undefined, {timeout:120000});
  assert(!r.isError, r.content?.[0]?.text);
  return r.structuredContent || JSON.parse(r.content[0].text);
};
try {
  await c.connect(new StdioClientTransport({ command:'node', args:[process.argv[2] || fileURLToPath(new URL('../dist/server.mjs',import.meta.url))] }));
  assert.equal(c.getServerVersion().version, '0.2.0');
  const tools = (await c.listTools()).tools;
  assert.equal(tools.length, 9);
  assert.equal(tools.find(t=>t.name==='kakao_prepare_send').annotations.readOnlyHint,false);
  assert.equal(tools.find(t=>t.name==='kakao_begin_send').annotations.idempotentHint,false);
  assert.equal(tools.find(t=>t.name==='kakao_search_messages').annotations.readOnlyHint,true);
  const before = await call('kakao_read_messages',{room_id:roomId,limit:1});
  await call('kakao_search_messages',{room_id:roomId,query:'벽초지',limit:1});
  await writeFile(join(temp,'fixture.txt'),'Local preparation test only.');
  await writeFile(join(temp,'fixture.png'),Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a5ioAAAAASUVORK5CYII=','base64'));
  for (const kind of ['text','file','photo']) {
    const args = {request_id:'smoke-'+randomUUID(),room_id:roomId,kind,text:kind==='text'?'Local preparation test only.':''};
    if(kind!=='text') args.path = join(temp,kind==='file'?'fixture.txt':'fixture.png');
    const p = await call('kakao_prepare_send',args);
    assert.equal(p.state,'prepared'); assert.equal(p.sent,false);
    assert.equal(p.text.split('\n')[0],'[AI발신]');
    assert.deepEqual(await call('kakao_prepare_send',args),p);
    const check = await call('kakao_check_send',{request_id:args.request_id});
    assert.equal(check.delivery_verified,false);
  }
  const after = await call('kakao_read_messages',{room_id:roomId,limit:1});
  assert.equal(after.unread_count,before.unread_count);
  console.log(JSON.stringify({version:c.getServerVersion().version,tools:tools.map(t=>t.name),prepare_kinds:['text','file','photo'],ai_marker:true,search:true,unread_unchanged:true,ui_sends:0}));
} finally { await c.close(); await rm(temp,{recursive:true,force:true}); }
