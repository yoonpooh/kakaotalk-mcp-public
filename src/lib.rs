mod event_js;
pub mod event_webhook;
pub mod events;
pub mod staging;

pub mod message_batch;
pub mod sym_message_policy;

pub use events::{
    Clock, EventOptions, Events, Run, event_definitions, read_local_exclusions, recent_input_schema,
};
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}
