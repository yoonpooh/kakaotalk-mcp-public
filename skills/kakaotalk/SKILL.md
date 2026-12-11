---
name: kakaotalk
description: Read KakaoTalk chats and attachments, send messages, and receive new-message events.
---

# KakaoTalk

The tool descriptions and server instructions carry the mechanics. These are the judgment calls they leave to you.

- Start with `get_connection_status`. Keys stay in server memory; never ask for a password or print keys.
- Scope by client or category through `list_chat_folders` and its `folder_id`. If the folder is missing or ambiguous, say so; never silently widen to all chats.
- Resolve every person or room to a returned `room_id`. Never guess an ID or pick between ambiguous matches; ask.
- Names: an `unavailable` label is not a person's name, `display_members` may be incomplete, and a profile from another open link never stands in for this one.
- The database is a local cache. Report `cache_scope` and missing history plainly. To fill gaps for a read, never launch KakaoTalk, open chats, scroll or sync. A failed lookup is "unavailable", not "empty".
- `newer_than_last_seen` is local read-position evidence, not the sender's read receipt.
- Read surrounding messages before you interpret a request or a promise. Return only what the user's scope asks for.
- Send only on an explicit user request with a clear recipient and exact content; that request is enough, so skip a routine second confirmation. Report every `parts` entry. `submitted` is not delivery or a read receipt. Never resend an unknown or partial result, under a new ID or another route.
- Unless the user explicitly requests Computer Use, first find the registered direct send tool for text, files, or photos. If the tool is missing, or the request includes an attachment and the schema lacks `attachment_paths`, stop before staging or preparing a send. Tell the user which capability is missing. Follow [the direct send steps](references/sending.md#finding-the-send-tool).
- If the user names a room by a title `list_chat_rooms` does not show, follow [sending.md](references/sending.md#a-title-the-cache-does-not-list).
- Use [the prepared Computer Use workflow](references/sending.md#computer-use-sends-only-when-the-user-asks-for-one) only for a send the user explicitly asks to perform through Computer Use.
