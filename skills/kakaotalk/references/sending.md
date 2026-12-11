# Sending

`send_message` is the default route for text, files and photos. Its description and the
server instructions state its inputs, ordering and limits; the server enforces the replay,
draft and participant rules. This file covers what the server cannot decide for you.

## Finding the send tool

Use these steps unless the user explicitly requests Computer Use.

1. Look up the direct send tool in the current catalog. Use its registered name and input
   schema. The tunnel registers `send_message`, local stdio registers `kakao_send_message`,
   and a connected app can expose an alias such as `kakaotalk_send_message`.
2. If no send tool is registered, or the request includes a file or photo and the schema has
   no `attachment_paths`, stop. Tell the user which one is missing. Do not stage bytes, call
   `prepare_message_send`, or switch to Computer Use.
3. Resolve the room and obtain any [attachment paths](#attachments). Call the direct tool
   once with a stable `request_id` and `user_authorized: true`. Supply the exact `text` if
   requested. With attachments, `text` is an optional caption. The server re-verifies the
   room and preserves any existing draft. After a timeout or interruption, inspect
   `get_message_send_status` or its registered alias with the same ID before reporting the outcome.

## Attachments

Pass paths in `attachment_paths` in the order the user gave.

- A file already on this Mac goes in `attachment_paths` as its absolute path.
- For a file outside this Mac, use the registered `prepare_chat_attachment` tool or its alias.
  Pass the actual bytes and their SHA-256, then use the returned path in `attachment_paths`.
  If you lack the bytes or a staging tool, stop and say so.
- Staging does not send anything. Do not report a file as sent until the send tool's result
  says so.

## Reporting a result

- `submitted` means one matching outgoing cache row appeared. It is not delivery or a read receipt.
- `not_submitted` means no submission action happened. A fresh, explicitly authorized
  request can retry it.
- `unknown` or a partial send: say which parts went out. Never retry it, under a new
  `request_id` or through Computer Use. Only a recorded user reconciliation unblocks it.
- A Sparekey `rate_limited` error carries a 30-second cooldown. Report it; do not retry the unlock.

## A title the cache does not list

1. Resolve one `room_id` with `list_chat_rooms` and the details the user gave, such as
   participants and recent activity. Ask if more than one room still fits.
2. Pass the user's exact title as `room_title_hint` with that `room_id`. Omit the hint when
   the title matches the cached name or the room is self chat.

## Computer Use sends, only when the user asks for one

This route is never a fallback. Do not start it because the send tool is missing, lacks
`attachment_paths`, returned an error, or left the result uncertain.
For a send explicitly requested through Computer Use, check for the prepared-send tools
and a verified executor. The direct send tool is optional for this route.

The orchestrating Codex host creates a dedicated Computer Use thread on this same Mac with
catalog model `gpt-6-luna` and reasoning `low`, and verifies the actual selection and
same-Mac access before claiming. Never invent a parameter or claim a service tier you
cannot see; a missing tier control does not block the send, but missing local CUA access
does. A cloud-only task cannot operate this Mac. Never use T3 as a substitute executor.
Inside that executor, continue in the same thread rather than spawning another.

1. Resolve an existing conversation and verify its participant identifiers, not a saved
   name, partial match or list position. Stop if it is ambiguous.
2. Call `prepare_message_send` once with a stable `request_id` and the user's original
   `authorization_id`. Reuse both across threads and restarts. The stored body is what gets
   sent. Add the `[AI발신]` label only when the user asks for it.
3. Call `begin_message_send` before any UI navigation. If it times out, inspect
   `get_message_send_status` with the same ID; never replay begin or reset the gate.
4. Operate only through Codex Computer Use. Never use AppleScript, shell UI automation or
   database writes. If a draft is present, stop rather than clear it. Fill only an empty
   composer, reread text and destination, then send once. A file picker's Open may itself
   send. Send a caption only when `text_step_required` is true. If `expires_at` passes before
   submission, stop.
5. Stop all UI actions, then call `record_message_send_result` with `ui_session_closed:true`.
   Record `submitted` only for one complete observed attempt, `not_submitted` only when no
   submission action happened, and `unknown` for anything else. A missing cache row alone is
   never `not_submitted`.

A busy gate means another or an abandoned executor must be reconciled. Age alone never
unlocks it, and never edit SQLite to clear it.

## Reconciling an unknown send

`reconcile_message_send(request_id, confirmation_id)` needs a receipt the operator records
from a real, explicit user statement. You cannot create one, and absence from the cache never
justifies one. Reconciliation is not permission to resend: a repeat needs a new explicit
request, a new `request_id`, and `repeat_of` set to the old canonical ID.
