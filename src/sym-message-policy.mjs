const shortReply = /^(?:넵+|네+|넹+|넴+|예|웅+|응+|확인|확인했습니다|확인했어요|확인요|알겠습니다|알겠어요|알겠어|감사합니다|감사해요|감사|고맙습니다|고마워요?|쌩큐|땡큐|thanks?|thx|ok(?:ay)?|ㅇㅋ+|ㅇㅇ+|오케이|ㄱㅅ+|[ㅋㅎ]+|ㅠ+|ㅜ+|안녕하세요|좋아요|좋습니다|굿)[!.~]*$/iu;
const emojiOnly = /^(?:\p{Extended_Pictographic}|\p{Regional_Indicator}|\p{Emoji_Modifier}|\uFE0F|\u200D|[0-9#*]\uFE0F?\u20E3)+$/u;

function shortChatter(owner, source) {
  if (!source?.sender_id || typeof source.body !== 'string' || !Array.isArray(source.mentions) || !Array.isArray(source.attachments)) return false;
  if (source.attachments.length || source.mentions.includes(owner) || /[?？❓❔]/u.test(source.body)) return false;
  const text = source.body.replace(/<[^>]*>/g, '').replace(/&nbsp;/gi, ' ').replace(/\s/gu, '');
  return [...text].length <= 5 && (shortReply.test(text) || emojiOnly.test(text));
}

export function messageBatchAudience(owner, messages, payload) {
  if (!Array.isArray(payload.message_ids) || !payload.message_ids.length) return {};
  const fromMe = payload.message_ids.map((_id, index) => messages[index]?.source?.sender_id
    ? messages[index].source.sender_id === owner : payload.from_me?.[index] === true);
  const fromAI = payload.message_ids.map((_id, index) => typeof payload.from_ai?.[index] === 'boolean'
    ? payload.from_ai[index] : /^\[AI발신\](?:\r?\n|$)/i.test((messages[index]?.source?.body || '').slice(0, 1000).replace(/<[^>]*>/g, '')));
  return { from_me: fromMe, from_ai: fromAI, from_me_count: fromMe.filter(Boolean).length,
    others_count: fromMe.filter(value => !value).length, from_ai_count: fromAI.filter(Boolean).length };
}

export function messageBatchPolicy(owner, messages) {
  const others = messages.filter(({ source }) => source?.sender_id !== owner);
  const ownOnly = messages.length > 0 && others.length === 0;
  const suppress = ownOnly || others.length > 0 && others.every(({ source }) => shortChatter(owner, source));
  const hasOwnerMention = messages.some(({ source }) => Array.isArray(source?.mentions) && source.mentions.includes(owner));
  return { suppress, hasOwnerMention };
}
