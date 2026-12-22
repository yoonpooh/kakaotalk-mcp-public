//! The tool catalog the Node server published, captured from its tools/list in tunnel mode.
//! Stdio mode lists the same tools under their legacy `kakao_*` names, without the two tunnel-only tools.
use serde_json::{Value, json};
use std::sync::OnceLock;

pub const INSTRUCTIONS: &str = include_str!("catalog/instructions.txt");

pub fn server_info() -> Value {
    json!({"name": "kakaotalk", "title": "KakaoTalk", "version": "0.4.0",
        "description": "Read KakaoTalk chats and attachments, send messages, and receive new-message events."})
}

/// Legacy stdio name to tunnel name.
pub const NAMES: [(&str, &str); 14] = [
    ("kakao_reconcile_send", "reconcile_message_send"),
    ("kakao_send_message", "send_message"),
    ("kakao_status", "get_connection_status"),
    ("kakao_list_folders", "list_chat_folders"),
    ("kakao_list_chats", "list_chat_rooms"),
    ("kakao_read_messages", "list_chat_messages"),
    ("kakao_search_messages", "search_chat_messages"),
    ("kakao_get_attachment", "download_attachment"),
    ("kakao_get_message", "get_chat_message"),
    ("kakao_list_attachments", "list_message_attachments"),
    ("kakao_prepare_send", "prepare_message_send"),
    ("kakao_begin_send", "begin_message_send"),
    ("kakao_check_send", "get_message_send_status"),
    ("kakao_record_send", "record_message_send_result"),
];

/// Worker operations that only read the cache. Only these may start a replacement reader after a failure.
pub const PURE_READS: [&str; 9] = [
    "kakao_status",
    "kakao_list_folders",
    "kakao_list_chats",
    "kakao_read_messages",
    "kakao_search_messages",
    "kakao_poll_events",
    "kakao_check_send",
    "kakao_get_message",
    "kakao_list_attachments",
];

pub fn pure_read(op: &str) -> bool {
    PURE_READS.contains(&op)
}

/// The eight worker-backed tools registered by server.js under a mode-dependent name.
pub const WORKER_TOOLS: [&str; 8] = [
    "kakao_reconcile_send",
    "kakao_send_message",
    "kakao_prepare_send",
    "kakao_begin_send",
    "kakao_check_send",
    "kakao_record_send",
    "kakao_status",
    "kakao_list_folders",
];

pub const CHAT_TOOLS: [&str; 7] = [
    "list_chat_rooms",
    "list_chat_messages",
    "search_chat_messages",
    "get_chat_message",
    "list_message_attachments",
    "read_image",
    "download_attachment",
];

pub const STAGING_TOOL: &str = "prepare_chat_attachment";
pub const RECENT_EVENTS_TOOL: &str = "list_recent_events";

pub fn tunnel_name(name: &str) -> Option<&'static str> {
    NAMES
        .iter()
        .find(|(legacy, _)| *legacy == name)
        .map(|(_, public)| *public)
}

/// `publicName` in server.js. In tunnel mode an op without a tunnel name has no public name.
pub fn public_name(name: &str, tunnel: bool) -> Option<String> {
    if tunnel {
        tunnel_name(name).map(str::to_string)
    } else {
        Some(name.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Chat,
    Worker,
    Staging,
    RecentEvents,
}

pub struct Tool {
    /// Name in this mode's tools/list.
    pub name: String,
    /// Worker operation for worker tools, the common name for the rest.
    pub internal: String,
    pub kind: Kind,
    pub definition: Value,
}

fn captured() -> &'static Vec<Value> {
    static TOOLS: OnceLock<Vec<Value>> = OnceLock::new();
    TOOLS.get_or_init(|| {
        serde_json::from_str(include_str!("catalog/tools.json")).expect("valid captured catalog")
    })
}

pub struct Catalog {
    pub tools: Vec<Tool>,
}

impl Catalog {
    pub fn new(tunnel: bool) -> Self {
        let mut tools = Vec::new();
        for definition in captured() {
            let public = definition["name"].as_str().expect("tool name").to_string();
            let (internal, kind) = if CHAT_TOOLS.contains(&public.as_str()) {
                (public.clone(), Kind::Chat)
            } else if public == STAGING_TOOL {
                (public.clone(), Kind::Staging)
            } else if public == RECENT_EVENTS_TOOL {
                (public.clone(), Kind::RecentEvents)
            } else {
                let legacy = WORKER_TOOLS
                    .iter()
                    .find(|legacy| tunnel_name(legacy) == Some(public.as_str()))
                    .expect("captured worker tool has a legacy name");
                (legacy.to_string(), Kind::Worker)
            };
            if !tunnel && matches!(kind, Kind::Staging | Kind::RecentEvents) {
                continue;
            }
            let name = if tunnel || kind != Kind::Worker {
                public
            } else {
                internal.clone()
            };
            let mut definition = definition.clone();
            definition["name"] = Value::String(name.clone());
            tools.push(Tool {
                name,
                internal,
                kind,
                definition,
            });
        }
        Catalog { tools }
    }

    pub fn find(&self, name: &str) -> Option<&Tool> {
        self.tools.iter().find(|tool| tool.name == name)
    }

    pub fn list(&self) -> Value {
        Value::Array(
            self.tools
                .iter()
                .map(|tool| tool.definition.clone())
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_list_the_node_catalog() {
        let tunnel = Catalog::new(true);
        assert_eq!(tunnel.tools.len(), 17);
        assert!(tunnel.tools.iter().all(|t| !t.name.starts_with("kakao_")));
        let stdio = Catalog::new(false);
        let names: Vec<_> = stdio.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "list_chat_rooms",
                "list_chat_messages",
                "search_chat_messages",
                "get_chat_message",
                "list_message_attachments",
                "read_image",
                "download_attachment",
                "kakao_reconcile_send",
                "kakao_send_message",
                "kakao_prepare_send",
                "kakao_begin_send",
                "kakao_check_send",
                "kakao_record_send",
                "kakao_status",
                "kakao_list_folders"
            ]
        );
        assert_eq!(
            stdio.find("kakao_send_message").unwrap().definition["title"],
            "Send Message"
        );
        assert_eq!(
            tunnel.find("send_message").unwrap().internal,
            "kakao_send_message"
        );
    }
}
