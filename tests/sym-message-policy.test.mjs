import assert from 'node:assert/strict';
import { test } from 'node:test';
import { messageBatchAudience, messageBatchPolicy } from '../src/sym-message-policy.mjs';

const owner = 'owner', other = 'other';
const source = (extra = {}, room_kind = 'group') => ({ source: { sender_id: other, mentions: [], ...extra }, room_kind });

test('room kinds share one policy and UUID owner mentions remain visible', () => {
  assert.deepEqual(messageBatchPolicy(owner, [source()]), { suppress: false, hasOwnerMention: false });
  assert.deepEqual(messageBatchPolicy(owner, [source({}, 'direct')]), { suppress: false, hasOwnerMention: false });
  assert.deepEqual(messageBatchPolicy(owner, [source({ mentions: [owner] })]), { suppress: false, hasOwnerMention: true });
});

test('missing audience fields derive from sources; unknown sources are never assumed to be the owner', () => {
  const messages = [source({ sender_id: owner, body: '<p>[AI발신]\n처리 완료</p>' }), source({ body: '업무 요청' }), { source: null }];
  assert.deepEqual(messageBatchAudience(owner, messages, { message_ids: ['a', 'b', 'c'] }), {
    from_me: [true, false, false], from_ai: [true, false, false], from_me_count: 1, from_ai_count: 1, others_count: 2,
  });
  assert.deepEqual(messageBatchAudience(owner, [], { message_ids: ['a', 'b'], from_me: [true, false], from_ai: [true, false] }), {
    from_me: [true, false], from_ai: [true, false], from_me_count: 1, from_ai_count: 1, others_count: 1,
  });
});

test('only owner-only batches drop; mixed senders and missing metadata pass', () => {
  assert.equal(messageBatchPolicy(owner, [source({ sender_id: owner })]).suppress, true);
  assert.equal(messageBatchPolicy(owner, [source({ sender_id: owner }), source()]).suppress, false);
  for (const messages of [[], [{ source: null }], [source({ sender_id: null })], [source({ mentions: null })], [source({}, 'direct')], [source({}, null)]]) {
    assert.deepEqual(messageBatchPolicy(owner, messages), { suppress: false, hasOwnerMention: false });
  }
});

test('short chatter is judged only on other senders and actual requests survive', () => {
  const message = body => source({ body, attachments: [] });
  for (const body of ['ㅋㅋ', 'ㅎㅎ', '넵', '네', '확인', '감사합니다', '👍', '👍🏽', '네 !', 'ㅇㅋ', '쌩큐', 'ok']) {
    assert.equal(messageBatchPolicy(owner, [message(body)]).suppress, true, body);
    assert.equal(messageBatchPolicy(owner, [source({ sender_id: owner, body: '중요한 요청', attachments: [] }), message(body)]).suppress, true, body);
  }
  for (const body of ['수정해줘', '확인부탁', '다시보내', '네?', '네？', '❓', 'ㅋㅋㅋㅋㅋㅋ', '감사합니다!', '[AI발신]\n업무 처리 요청']) {
    assert.equal(messageBatchPolicy(owner, [message(body)]).suppress, false, body);
  }
  for (const extra of [{ attachments: [{ name: 'fixture.txt' }] }, { mentions: [owner] }, { body: null }, { attachments: null }, { mentions: null }]) {
    assert.equal(messageBatchPolicy(owner, [source({ body: '네', attachments: [], ...extra })]).suppress, false);
  }
  assert.equal(messageBatchPolicy(owner, [source({ sender_id: owner, body: '네?', mentions: [owner], attachments: [{}] })]).suppress, true);
});
