# KakaoTalk MCP

Read KakaoTalk chats and attachments, send messages, and receive new-message events.

Unofficial personal integration for the KakaoTalk cache on a signed-in Mac. `bin/kakaotalk-mcp` serves the MCP protocol, events and attachment staging in Rust. `src/worker.py` is the Python worker it drives over JSON lines. `bin/direct-send` is the Rust Accessibility helper behind `send_message`. The tool descriptions and server instructions in `src/` are the agent-facing contract. `skills/kakaotalk` adds the judgment calls they cannot carry.

## Setup

Requires macOS, Rust (edition 2024), Python 3, Xcode command-line tools, signed-in KakaoTalk with its bundled SQLCipher framework, and Accessibility permission for `bin/direct-send`.

```sh
scripts/build-rust.sh  # update the existing server and helper
# For development checks with Node.js 24+
npm ci
npm run check   # build, every test suite, the repo lint and the helper self-test
```

Copy `mcp.example.json` into your MCP client configuration and replace the example path. For a local Codex plugin, save it as `.mcp.json`. `bin/kakaotalk-mcp --tunnel` serves the cloud tool names. Room exclusions for events go in `event-exclusions.json` in the plugin data directory; start from `event-exclusions.example.json`.

## Private data

The repository holds source and synthetic tests only. Keep credentials, MCP configuration, databases, message contents, logs, room IDs and tunnel identifiers out of Git. `npm run test:lint` rejects real room IDs and runtime files. While developing, never send a real message or read live KakaoTalk data.

## Attribution

Key derivation and database layout were studied from [kakaocli](https://github.com/silver-flight-group/kakaocli/tree/8b6ffcfdaebc592a735dc1a8bd5e50037e626406), which credits [blluv's research](https://gist.github.com/blluv/8418e3ef4f4aa86004657ea524f2de14). The Accessibility approach follows the prior art in [channprj/kmsg](https://github.com/channprj/kmsg/tree/54cbff790b409214735ef365a621d791034fe500) (MIT, Copyright 2026 Park Hee Chan). The production sender does not call kmsg, and no source was copied. The reader, recovery helper and integration were written locally. Dependencies keep their own licenses. KakaoTalk is a third-party trademark.
