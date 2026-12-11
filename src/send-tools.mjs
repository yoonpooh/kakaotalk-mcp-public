import {z} from 'zod';
const request=z.string().regex(/^[A-Za-z0-9_-]{8,100}$/);
const token=z.string().regex(/^[a-f0-9]{64}$/);
export const intentFields={
 request_id:request.describe('Stable identifier for one user send intent. Reuse after interruption; another ID cannot bypass deduplication.'),
 authorization_id:z.string().regex(/^[A-Za-z0-9_:-]{8,200}$/).optional().describe('Stable source user-message/request ID, shared across executor handoffs. Omit only for legacy clients; defaults to request_id. Never log private message text as an identifier.'),
 repeat_of:request.optional().describe('Only for a new explicit user request to deliberately repeat a known submitted/not-submitted attempt. Exact prior canonical request_id. Never bypass an unknown outcome.'),
};
export const roomTitleHint = z.string().min(1).max(100)
  .regex(/^[^\u0000-\u001f\u007f-\u009f\u2028\u2029]+$/)
  .refine(value => value === value.trim())
  .optional().describe('Exact KakaoTalk title supplied by the user when it differs from the list_chat_rooms name. Pass it with the independently resolved room_id. The window must show room-exclusive cached history, plus the full participant list when the cache has it, before submission. Omit for self chat.');
export const claimFields={
 request_id:request,
 prepare_token:token.describe('Exact opaque token from prepare_message_send; do not log it.'),
 recipient_fingerprint:token.describe('Exact recipient fingerprint from preparation; recheck actual UI participants before submission.'),
 executor:z.object({
  thread_id:z.string().regex(/^[A-Za-z0-9_:-]{8,200}$/),
  model:z.literal('gpt-6-luna'),reasoning:z.literal('low'),service_tier:z.string().min(1).max(80).optional(),
  settings_verified:z.literal(true),same_mac_verified:z.literal(true),
 }).describe('Host attestation after creating/verifying the dedicated same-Mac Codex CUA thread. The MCP cannot validate its actual model/settings or launch it. Do not fabricate support; omit service_tier when the host does not expose it.'),
};
export const recordFields={
 request_id:request,prepare_token:token,recipient_fingerprint:token,
 outcome:z.enum(['submitted','not_submitted','unknown']),
 ui_session_closed:z.literal(true).describe('Executor has stopped all UI actions and will not resume this attempt. Releases cooperative desktop gate.'),
 recipient_matches:z.boolean().optional(),content_matches:z.boolean().optional(),
 pending_or_failed:z.boolean().optional(),
 matching_attempts:z.number().int().min(0).max(100).optional().describe('Indistinguishable complete UI send attempts. submitted requires exactly one, with all requested text/attachments checked.'),
 submission_attempted:z.boolean().optional().describe('not_submitted requires false. Click timeout/uncertainty must be unknown, never false.'),
};
// Worker deadline per operation. A direct send allows Sparekey unlock, the 90 s helper preflight (chat opening and
// identity checks with 10 s and 20 s budgets plus slow rounds), one 30 s text submission and cache confirmation.
// Each attachment, and a caption sent after attachments, adds a recipient recheck, a 40 s helper part (10 s
// identity recheck, paste, sheet) and a 20 s cache confirmation. Consecutive photos go as one bundled part whose
// helper and confirmation windows grow by 5 s and 15 s per further photo, so the per-attachment slots still cover it.
export const BASE_TIMEOUT_MS=110000, SEND_TIMEOUT_MS=170000, PART_TIMEOUT_MS=65000;
export function operationTimeoutMs(name,args={}){
 if(name!=='kakao_send_message')return BASE_TIMEOUT_MS;
 const files=Array.isArray(args.attachment_paths)?args.attachment_paths.length:0;
 const parts=files?files+(args.text===undefined?0:1):0;
 return SEND_TIMEOUT_MS+PART_TIMEOUT_MS*parts;
}
export const sendDescriptions={
 prepare:'Prepare an immutable local text/file/photo intent for a Computer Use send the user explicitly asked for; never opens an app or sends. For a new direct send of text, files or photos, use send_message. If send_message is missing, report the connector catalog mismatch and stop before preparation. Prepared sends use a host-verified dedicated same-Mac Codex Computer Use thread gpt-6-luna / low. Preserve exact text; captionless attachments have no text step. Reuse request_id and source authorization_id across handoffs. Existing explicit user send authorization suffices when recipient/content are clear. Never auto-reply or retry an uncertain send. Follow this plugin sending skill.',
 begin:'Claim one durable attempt and the shared same-Mac desktop gate BEFORE any sending-session UI navigation. Revalidates frozen recipient, file and expiry; rejects duplicate claims across IDs/processes/plugins. Never opens an app or sends. Host must verify dedicated Codex CUA gpt-6-luna / low settings; schema attestations do not prove runtime settings.',
 status:'Read a send intent and cached outgoing candidates. Preparation/claim/cache matches are not delivery or read receipts. Never retries; inspect the exact UI and preserve drafts. A busy gate requires reconciliation, not reset.',
 record:'Record executor-observed UI outcome after stopping its UI session; releases its desktop gate, scrubs stored body/file paths, and keeps keyed deduplication tombstones. Does not send. submitted is not a recipient delivery/read receipt. Missing, mismatched or ambiguous evidence becomes unknown; never automatically retry.',
};
