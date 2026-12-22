//! Platform-free decisions of the helper, ported from src/direct-send.swift at kakaotalk-mcp 3c1d5eb.
//! Swift compares `String`s by canonical equivalence; `ceq` and friends keep that, while room anchors and the typed
//! draft still compare byte for byte exactly where the Swift helper did.
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

pub fn nfc(value: &str) -> String {
    value.nfc().collect()
}

/// Swift `String ==`: canonical equivalence.
pub fn ceq(a: &str, b: &str) -> bool {
    a == b || nfc(a) == nfc(b)
}

/// Swift `[String].sorted() == [String].sorted()`.
pub fn same_sorted(a: &[String], b: &[String]) -> bool {
    let sort = |v: &[String]| {
        let mut out: Vec<String> = v.iter().map(|s| nfc(s)).collect();
        out.sort();
        out
    };
    a.len() == b.len() && sort(a) == sort(b)
}

/// A scalar that would join the previous one into a single Swift `Character`.
fn extends_grapheme(c: char) -> bool {
    is_combining_mark(c)
        || matches!(c, '\u{200C}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}' | '\u{1F3FB}'..='\u{1F3FF}')
}

/// Swift `hasPrefix` then `dropFirst(prefix.count)`: the canonical remainder, refused when the prefix's last character
/// would absorb the next scalar (Swift sees a different Character there).
pub fn strip_prefix_c(value: &str, prefix: &str) -> Option<String> {
    let value = nfc(value);
    let rest = value.strip_prefix(&nfc(prefix))?;
    match rest.chars().next() {
        Some(c) if extends_grapheme(c) => None,
        _ => Some(rest.to_string()),
    }
}

pub fn has_prefix_c(value: &str, prefix: &str) -> bool {
    strip_prefix_c(value, prefix).is_some()
}

pub fn has_suffix_c(value: &str, suffix: &str) -> bool {
    nfc(value).ends_with(&nfc(suffix))
}

// Anchors match only byte for byte, so a differently normalized copy never counts as room evidence.
pub fn shows(texts: &[String], anchor: &str) -> bool {
    texts.iter().any(|t| t.as_bytes() == anchor.as_bytes())
}

// History identity needs two distinct anchors; participant identity needs any one.
pub fn anchors_shown(anchors: &[String], texts: &[String], needed: usize) -> bool {
    anchors
        .iter()
        .filter(|a| shows(texts, a))
        .map(|a| nfc(a))
        .collect::<HashSet<_>>()
        .len()
        >= needed
}

pub struct Tree<'a, N> {
    pub children: &'a dyn Fn(&N) -> Vec<N>,
    pub role: &'a dyn Fn(&N) -> String,
    pub identifier: &'a dyn Fn(&N) -> String,
    pub value: &'a dyn Fn(&N) -> String,
}

// The transcript is read from its newest row, one cell at a time, and stops once `enough` holds or when the check's
// limit passes (`alive`). Each cell costs several AX reads, and a large room can hold thousands of loaded rows.
pub fn transcript_texts<N>(
    window: &N,
    t: &Tree<N>,
    enough: &dyn Fn(&[String]) -> bool,
    alive: &dyn Fn() -> bool,
) -> Vec<String> {
    let controls = (t.children)(window);
    let tables: Vec<N> = controls
        .iter()
        .filter(|c| (t.role)(c) == "AXScrollArea")
        .flat_map(|c| (t.children)(c))
        .filter(|c| (t.role)(c) == "AXTable")
        .collect();
    let rows: Vec<N> = tables
        .iter()
        .flat_map(|table| (t.children)(table))
        .collect();
    let mut messages: Vec<String> = vec![];
    let mut current = false;
    'rows: for row in rows.iter().rev() {
        if !alive() {
            break;
        }
        if (t.role)(row) != "AXRow" {
            continue;
        }
        for cell in (t.children)(row) {
            if !alive() {
                break 'rows;
            }
            if (t.role)(&cell) != "AXCell" {
                continue;
            }
            let areas: Vec<N> = (t.children)(&cell)
                .into_iter()
                .filter(|a| (t.role)(a) == "AXTextArea")
                .collect();
            current = current || !areas.is_empty();
            messages.extend(areas.iter().map(|a| (t.value)(a)).filter(|v| !v.is_empty()));
        }
        if enough(&messages) {
            break;
        }
    }
    // The current layout answers alone, even while its message text is still empty.
    if current {
        return messages;
    }
    fn legacy<N>(node: &N, t: &Tree<N>, alive: &dyn Fn() -> bool, depth: usize) -> Vec<String> {
        if depth >= 12 || !alive() {
            return vec![];
        }
        if (t.role)(node) == "AXTextArea" {
            return [(t.value)(node)]
                .into_iter()
                .filter(|v| !v.is_empty())
                .collect();
        }
        (t.children)(node)
            .iter()
            .flat_map(|c| legacy(c, t, alive, depth + 1))
            .collect()
    }
    controls
        .iter()
        .filter(|c| (t.identifier)(c) == "_NS:29")
        .flat_map(|c| legacy(c, t, alive, 0))
        .collect()
}

pub fn require(condition: bool, code: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(code.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputObservation {
    Unreadable,
    Empty,
    Unchanged,
    Changed,
}

impl InputObservation {
    pub fn raw(self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::Empty => "empty",
            Self::Unchanged => "unchanged",
            Self::Changed => "changed",
        }
    }
}

pub fn observe_input(value: Option<&str>, expected: &str) -> InputObservation {
    match value {
        None => InputObservation::Unreadable,
        Some("") => InputObservation::Empty,
        Some(v) if ceq(v, expected) => InputObservation::Unchanged,
        Some(_) => InputObservation::Changed,
    }
}

pub fn output_line(value: &Map<String, Value>) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", Value::Object(value.clone()));
    let _ = out.flush();
}

/// `merging(other) { kept, _ in kept }`: keys of `other` only where absent.
pub fn merge_kept(mut base: Map<String, Value>, other: &Map<String, Value>) -> Map<String, Value> {
    for (k, v) in other {
        base.entry(k.clone()).or_insert_with(|| v.clone());
    }
    base
}

pub type Clock = Box<dyn Fn() -> f64 + Send + Sync>;
pub type Writer = Box<dyn Fn(Map<String, Value>) + Send + Sync>;

struct WatchState {
    deadline: Option<f64>,
    phase: String,
    part: Option<i64>,
    claimed: bool,
    answered: bool,
    search_stats: Option<BTreeMap<String, i64>>,
}

// Answers the worker within each phase's limit, however long an AX call blocks. A phase (preflight, then each
// submission) gets one response line: the helper's own, or the watchdog's identity_check_deadline once the limit
// passes. The helper claims a submission phase before touching the composer or pasteboard; a claimed phase is never
// answered by the watchdog, so its deadline line always means nothing was sent.
pub struct Watchdog {
    state: Mutex<WatchState>,
    clock: Clock,
    write: Writer,
}

impl Watchdog {
    pub fn new(clock: Clock, write: Writer) -> Watchdog {
        Watchdog {
            state: Mutex::new(WatchState {
                deadline: None,
                phase: String::new(),
                part: None,
                claimed: false,
                answered: false,
                search_stats: None,
            }),
            clock,
            write,
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, WatchState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn arm(&self, phase: &str, part: Option<i64>, seconds: f64) {
        let mut s = self.lock();
        s.deadline = Some((self.clock)() + seconds);
        s.phase = phase.to_string();
        s.part = part;
        s.claimed = false;
        s.answered = false;
        s.search_stats = None;
    }
    pub fn observe_search(&self, stats: BTreeMap<String, i64>) {
        self.lock().search_stats = Some(stats);
    }
    // Each entry point answers a passed limit itself, so neither waits for the watchdog thread's next tick.
    pub fn claim(&self) -> Result<(), String> {
        let mut s = self.lock();
        self.expire(&mut s);
        if s.answered {
            return Err("identity_check_deadline".into());
        }
        s.claimed = true;
        Ok(())
    }
    pub fn respond(&self, value: Map<String, Value>) {
        let mut s = self.lock();
        self.expire(&mut s);
        if !s.answered {
            self.answer(&mut s, value);
        }
    }
    fn answer(&self, s: &mut WatchState, mut response: Map<String, Value>) {
        s.answered = true;
        match &s.search_stats {
            Some(stats) => response.insert("search_stats".into(), json!(stats)),
            None => response.remove("search_stats"),
        };
        (self.write)(response);
    }
    pub fn check(&self) {
        let mut s = self.lock();
        self.expire(&mut s);
    }
    fn expire(&self, s: &mut WatchState) {
        let Some(deadline) = s.deadline else { return };
        if s.claimed || s.answered || (self.clock)() < deadline {
            return;
        }
        let mut value = json!({"submission_attempted": false, "error": "identity_check_deadline",
            "identity_check": {"phase": s.phase, "resolution": "identity_check_deadline"}});
        if let Some(part) = s.part {
            value["part"] = json!(part);
        }
        let Value::Object(map) = value else {
            unreachable!()
        };
        self.answer(s, map);
    }
    pub fn start(self: &std::sync::Arc<Self>) {
        let dog = self.clone();
        std::thread::spawn(move || {
            loop {
                dog.check();
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
    }
}

pub fn matches_room_identity(
    members: &[String],
    observed: &[String],
    anchors: &[String],
    texts: &[String],
) -> bool {
    if !same_sorted(members, observed) {
        return false;
    }
    anchors.is_empty() || anchors_shown(anchors, texts, 1)
}

pub fn matches_candidate_title(
    observed: &str,
    title: &str,
    members: Option<&[String]>,
    link_title: Option<&str>,
) -> bool {
    let Some(members) = members else {
        return ceq(observed, title) || link_title.is_some_and(|l| ceq(observed, l));
    };
    let parts: Vec<String> = observed.split(", ").map(str::to_string).collect();
    !members.is_empty()
        && members.iter().all(|m| !nfc(m).contains(", "))
        && same_sorted(&parts, members)
}

pub fn is_open_history_room(room_id: Option<&str>) -> bool {
    let Some(room_id) = room_id else { return false };
    if !is_room_id(room_id) {
        return false;
    }
    room_id
        .split(':')
        .next_back()
        .and_then(|l| l.parse::<i64>().ok())
        .is_some_and(|l| l > 0)
}

pub fn matches_search_row(value: &str, open_chat: bool, accepts: &dyn Fn(&str) -> bool) -> bool {
    // KakaoTalk decorates the search cell, not the window title.
    if accepts(value) {
        return true;
    }
    open_chat && strip_prefix_c(value, "오픈채팅, ").is_some_and(|rest| accepts(&rest))
}

pub fn validated_link_title(
    value: Option<&Value>,
    primary: &str,
    history_room_id: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(value) = value else { return Ok(None) };
    let invalid = || "invalid_room_identity_request".to_string();
    let alias = value.as_str().ok_or_else(invalid)?;
    // CharacterSet.whitespacesAndNewlines is Unicode White_Space, as is Rust's `trim`.
    if alias.is_empty()
        || ceq(alias, primary)
        || !ceq(alias, alias.trim())
        || !is_open_history_room(history_room_id)
    {
        return Err(invalid());
    }
    Ok(Some(alias.to_string()))
}

pub struct ChatSearch<N> {
    pub tables: usize,
    pub rows: usize,
    pub titled_rows: usize,
    pub matches: Vec<(N, String)>,
}

impl<N> ChatSearch<N> {
    pub fn new(controls: &[N], t: &Tree<N>, accepts: &dyn Fn(&str) -> bool) -> ChatSearch<N> {
        let lists: Vec<N> = controls
            .iter()
            .filter(|c| (t.role)(c) == "AXScrollArea")
            .flat_map(|c| (t.children)(c))
            .filter(|c| (t.role)(c) == "AXTable")
            .collect();
        let results: Vec<N> = lists
            .iter()
            .flat_map(|l| (t.children)(l))
            .filter(|r| (t.role)(r) == "AXRow")
            .collect();
        let mut search = ChatSearch {
            tables: lists.len(),
            rows: results.len(),
            titled_rows: 0,
            matches: vec![],
        };
        for row in results {
            let titles: Vec<String> = (t.children)(&row)
                .iter()
                .flat_map(|c| (t.children)(c))
                .filter(|n| (t.identifier)(n) == "_NS:40")
                .map(|n| (t.value)(&n))
                .filter(|v| !v.is_empty())
                .collect();
            if !titles.is_empty() {
                search.titled_rows += 1;
            }
            if let Some(title) = titles.into_iter().find(|v| accepts(v)) {
                search.matches.push((row, title));
            }
        }
        search
    }

    pub fn failure(&self, history: bool, polling: bool) -> Option<String> {
        // A duplicate observed even once is terminal. Empty or incomplete results may still load.
        if history && self.matches.len() > 1 {
            return Some(Identity::DuplicateTitle.raw().into());
        }
        if polling {
            return None;
        }
        let reason = if self.tables == 0 {
            "chat_search_structure_missing"
        } else if self.rows == 0 {
            "chat_search_timeout"
        } else if self.titled_rows == 0 {
            "chat_search_title_missing"
        } else if self.matches.is_empty() {
            "no_matching_chat_candidates"
        } else if self.matches.len() > 10 {
            "too_many_chat_candidates"
        } else {
            return None;
        };
        Some(reason.into())
    }

    pub fn stats(&self, polls: usize) -> BTreeMap<String, i64> {
        [
            ("polls", polls),
            ("tables", self.tables),
            ("rows", self.rows),
            ("titled_rows", self.titled_rows),
            ("matches", self.matches.len()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.min(10000) as i64))
        .collect()
    }
}

pub struct RoomEvidence {
    pub controls: Vec<String>,
    pub participants: Option<Vec<String>>,
    pub texts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Identity {
    Verified,
    ControlMissing,
    ControlAmbiguous,
    ParticipantsUnavailable,
    ParticipantsLoading,
    TranscriptLoading,
    SelfChatLoading,
    CountMismatch,
    ParticipantMismatch,
    AnchorMissing,
    DuplicateTitle,
}

impl Identity {
    pub fn raw(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::ControlMissing => "participant_control_missing",
            Self::ControlAmbiguous => "participant_control_ambiguous",
            Self::ParticipantsUnavailable => "participant_list_unavailable",
            Self::ParticipantsLoading => "participant_list_loading",
            Self::TranscriptLoading => "transcript_loading",
            Self::SelfChatLoading => "self_chat_window_loading",
            Self::CountMismatch => "participant_count_mismatch",
            Self::ParticipantMismatch => "participant_mismatch",
            Self::AnchorMissing => "anchor_missing",
            Self::DuplicateTitle => "duplicate_title_window",
        }
    }
    pub fn pending(self) -> bool {
        matches!(
            self,
            Self::ControlMissing
                | Self::ControlAmbiguous
                | Self::ParticipantsUnavailable
                | Self::ParticipantsLoading
                | Self::TranscriptLoading
                | Self::SelfChatLoading
        )
    }
}

pub fn classify_self_chat(
    has_participant_control: bool,
    composer_count: usize,
    send_button_count: usize,
) -> Identity {
    if has_participant_control {
        return Identity::CountMismatch;
    }
    if composer_count == 1 && send_button_count == 1 {
        Identity::Verified
    } else {
        Identity::SelfChatLoading
    }
}

pub fn self_chat_menu_items<T: Clone>(
    items: &[T],
    role: &dyn Fn(&T) -> String,
    title: &dyn Fn(&T) -> String,
) -> Vec<T> {
    items
        .iter()
        .filter(|i| role(i) == "AXMenuItem" && ceq(&title(i), "나와의 채팅"))
        .cloned()
        .collect()
}

pub fn participant_label(count: usize) -> String {
    format!("대화상대 {count}명")
}

pub fn classify(room: &RoomEvidence, members: &[String], anchors: &[String]) -> Identity {
    if room.controls.is_empty() {
        return Identity::ControlMissing;
    }
    let label = participant_label(members.len());
    if !room.controls.iter().any(|c| ceq(c, &label)) {
        return Identity::CountMismatch;
    }
    if room.controls.len() != 1 {
        return Identity::ControlAmbiguous;
    }
    let Some(names) = &room.participants else {
        return Identity::ParticipantsUnavailable;
    };
    if names.len() != members.len() {
        return Identity::ParticipantsLoading;
    }
    if !same_sorted(names, members) {
        return Identity::ParticipantMismatch;
    }
    if !anchors.is_empty() && room.texts.is_empty() {
        return Identity::TranscriptLoading;
    }
    if matches_room_identity(members, names, anchors, &room.texts) {
        Identity::Verified
    } else {
        Identity::AnchorMissing
    }
}

pub fn is_room_id(value: &str) -> bool {
    let parts: Vec<&str> = value.split(':').collect();
    parts.len() == 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars().count() <= 19
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<i64>().is_ok()
        })
}

pub fn participant_count(title: &str) -> Option<usize> {
    let rest = strip_prefix_c(title, "대화상대 ")?;
    let digits = rest.strip_suffix('명')?;
    if digits.is_empty()
        || digits.starts_with('0')
        || digits.len() > 6
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    digits.parse().ok()
}

// Rooms too large to list are matched by room-exclusive history in the loaded transcript: at least two texts no
// other cached chat holds. The participant button only shows a group window (three or more); its count changes as
// members join and leave, so it is never compared with the cache.
pub fn classify_by_history(room: &RoomEvidence, anchors: &[String]) -> Identity {
    if room.controls.is_empty() {
        return Identity::ControlMissing;
    }
    let count = if room.controls.len() == 1 {
        participant_count(&room.controls[0])
    } else {
        None
    };
    let Some(count) = count else {
        return Identity::ControlAmbiguous;
    };
    if count <= 2 {
        return Identity::CountMismatch;
    }
    if anchors.len() < 2 {
        return Identity::AnchorMissing;
    }
    if room.texts.is_empty() {
        return Identity::TranscriptLoading;
    }
    if anchors_shown(anchors, &room.texts, 2) {
        Identity::Verified
    } else {
        Identity::AnchorMissing
    }
}

// The cache holds one room with this title, so a second window with it means the app shows a room the cache does
// not know; no window can be verified by history then.
pub fn history_candidates<W: Clone>(
    windows: &[W],
    classify: &mut dyn FnMut(&W) -> Identity,
) -> Vec<(W, Identity)> {
    if windows.len() > 1 {
        return windows
            .iter()
            .map(|w| (w.clone(), Identity::DuplicateTitle))
            .collect();
    }
    windows.iter().map(|w| (w.clone(), classify(w))).collect()
}

#[derive(Debug)]
pub struct Settlement<W> {
    pub winner: Option<W>,
    pub verified: usize,
    pub rounds: usize,
    pub last: Vec<Identity>,
    pub expired: bool,
}

// Wall-clock budgets for room identity checks. One probe round can take 2 s or more (participant popover and
// transcript read per candidate window), so a budget only bounds extra rounds; it never cuts the rounds stability needs.
pub mod budget {
    pub const OPEN_WINDOW: f64 = 10.0; // a candidate window that was already open
    pub const OPENED_CHAT: f64 = 20.0; // after opening the chat from search or the self-chat profile menu
    pub const RECHECK: f64 = 10.0; // re-verification after submit authorization, before each submission
    pub const MINIMUM_ROUNDS: usize = 3;
    // Hard limits from the helper's start and from each recheck. native_send.py waits 90 s for preflight, 30 s for a
    // text submission and 40 s for a part, so a slow check reports identity_check_deadline before the worker gives up.
    pub const PREFLIGHT_LIMIT: f64 = 60.0;
    pub const RECHECK_LIMIT: f64 = 15.0;
}

// A cold-opened room can show its window before participants and transcript load. Accept one window only after
// two consecutive rounds with every sibling settled; a window verified in any round stays counted as a duplicate.
// The check gives up only after minimumRounds rounds, and never right after a round that newly verified a sole
// window, so a slow round cannot starve the confirming round. Two verified windows still stop at once.
pub fn settle_identity<W: PartialEq + Clone>(
    probe: &mut dyn FnMut() -> Vec<(W, Identity)>,
    minimum_rounds: usize,
    expired: &mut dyn FnMut() -> bool,
    retry: &mut dyn FnMut() -> bool,
) -> Settlement<W> {
    let mut verified: Vec<W> = vec![];
    let mut previous: Option<W> = None;
    let mut rounds = 0;
    let mut last: Vec<Identity> = vec![];
    loop {
        // No round starts past the hard limit, and evidence from a round that ended past it is too late; fail closed.
        if expired() {
            return Settlement {
                winner: None,
                verified: verified.len(),
                rounds,
                last,
                expired: true,
            };
        }
        let round = probe();
        let ids: Vec<Identity> = round.iter().map(|r| r.1).collect();
        last = ids.clone();
        rounds += 1;
        for (window, identity) in &round {
            if *identity == Identity::Verified && !verified.contains(window) {
                verified.push(window.clone());
            }
        }
        let sole = (verified.len() == 1
            && round.iter().all(|r| !r.1.pending())
            && round.iter().filter(|r| r.1 == Identity::Verified).count() == 1)
            .then(|| verified[0].clone());
        let stable = sole.is_some() && sole == previous;
        let duplicate = ids.contains(&Identity::DuplicateTitle);
        if expired() && verified.len() <= 1 && !duplicate {
            return Settlement {
                winner: None,
                verified: verified.len(),
                rounds,
                last: ids,
                expired: true,
            };
        }
        if stable || verified.len() > 1 || duplicate {
            let winner = if stable && !duplicate { sole } else { None };
            return Settlement {
                winner,
                verified: verified.len(),
                rounds,
                last: ids,
                expired: false,
            };
        }
        let confirming = sole.is_some();
        if !retry() && rounds >= minimum_rounds && !confirming {
            if expired() {
                return Settlement {
                    winner: None,
                    verified: verified.len(),
                    rounds,
                    last,
                    expired: true,
                };
            }
            let winner = if stable { sole } else { None };
            return Settlement {
                winner,
                verified: verified.len(),
                rounds,
                last: ids,
                expired: false,
            };
        }
        previous = sole;
    }
}

pub fn identity_resolution<W>(s: &Settlement<W>) -> &'static str {
    if s.winner.is_some() {
        return "verified";
    }
    if s.verified > 1 {
        return "multiple_verified_windows";
    }
    if s.last.contains(&Identity::DuplicateTitle) {
        return "duplicate_title_window";
    }
    if s.expired {
        return "identity_check_deadline";
    }
    if s.last.is_empty() {
        return "no_candidate_windows";
    }
    if s.last.iter().any(|i| i.pending()) {
        return "identity_loading_timeout";
    }
    // One window verified but did not verify again in the next round.
    if s.verified == 1 {
        "identity_unstable"
    } else {
        "identity_conflict"
    }
}

pub fn wait_for_send_button<B>(
    buttons: &mut dyn FnMut() -> Result<Vec<B>, String>,
    supports_press: &dyn Fn(&B) -> bool,
    is_enabled: &dyn Fn(&B) -> bool,
    retry: &mut dyn FnMut() -> bool,
) -> Result<B, String> {
    let mut error;
    loop {
        let mut current = buttons()?;
        if current.len() != 1 {
            error = "send_button_unavailable";
        } else if !supports_press(&current[0]) {
            error = "send_button_press_unsupported";
        } else if !is_enabled(&current[0]) {
            error = "send_button_disabled";
        } else {
            return Ok(current.remove(0));
        }
        if !retry() {
            return Err(error.into());
        }
    }
}

// After a screen unlock, KakaoTalk can expose its main window seconds after activation, or not at all until its
// Window > Friends menu item is pressed.
pub fn await_main_window<W>(
    find: &mut dyn FnMut() -> Option<W>,
    reopen: &mut dyn FnMut() -> Result<(), String>,
    show_friends: &mut dyn FnMut(),
    now: &dyn Fn() -> f64,
    wait: &mut dyn FnMut(f64),
) -> Result<W, String> {
    let start = now();
    let deadline = start + 8.0;
    let recovery_time = start + 5.0;
    if let Some(window) = find() {
        return Ok(window);
    }
    reopen()?;
    let mut attempted_recovery = false;
    loop {
        if let Some(window) = find() {
            return Ok(window);
        }
        let current = now();
        if current >= deadline {
            return Err("kakaotalk_main_window_unavailable".into());
        }
        if !attempted_recovery && current >= recovery_time {
            attempted_recovery = true;
            show_friends();
        }
        let remaining = deadline - now();
        if remaining > 0.0 {
            wait(remaining.min(0.1));
        }
    }
}

pub const WINDOW_FRIENDS_TITLES: [(&str, &str); 3] = [
    ("창", "친구"),
    ("Window", "Friends"),
    ("ウィンドウ", "カカとも"),
];
pub const EDIT_PASTE_TITLES: [(&str, &str); 3] = [
    ("편집", "붙여넣기"),
    ("Edit", "Paste"),
    ("編集", "ペースト"),
];

pub struct MenuAccess<'a, T> {
    pub children: &'a dyn Fn(&T) -> Vec<T>,
    pub role: &'a dyn Fn(&T) -> String,
    pub title: &'a dyn Fn(&T) -> String,
    pub enabled: &'a dyn Fn(&T) -> bool,
    pub supports_press: &'a dyn Fn(&T) -> bool,
}

// A localized menu > item pair, only when exactly one exists and it can be pressed. Titles from different
// locales never pair.
pub fn unique_menu_item<T: Clone>(
    menu_bar: &T,
    titles: &[(&str, &str)],
    m: &MenuAccess<T>,
) -> Option<T> {
    let mut matches: Vec<(T, T)> = vec![];
    for menu in (m.children)(menu_bar)
        .into_iter()
        .filter(|n| (m.role)(n) == "AXMenuBarItem")
    {
        let menu_title = (m.title)(&menu);
        let Some((_, wanted)) = titles.iter().find(|(k, _)| ceq(k, &menu_title)) else {
            continue;
        };
        let items: Vec<T> = (m.children)(&menu)
            .into_iter()
            .filter(|n| (m.role)(n) == "AXMenu")
            .flat_map(|n| (m.children)(&n))
            .filter(|n| (m.role)(n) == "AXMenuItem" && ceq(&(m.title)(n), wanted))
            .collect();
        for item in items {
            matches.push((menu.clone(), item));
        }
    }
    if matches.len() != 1 {
        return None;
    }
    let (menu, item) = matches.remove(0);
    ((m.enabled)(&menu) && (m.enabled)(&item) && (m.supports_press)(&item)).then_some(item)
}

pub fn window_friends_menu_item<T: Clone>(menu_bar: &T, m: &MenuAccess<T>) -> Option<T> {
    unique_menu_item(menu_bar, &WINDOW_FRIENDS_TITLES, m)
}

// KakaoTalk's "파일 전송" sheet after pasting file URLs: a cancel button, exactly one "N개 전송" button for the
// expected count, each expected filename shown once, and no caption field (that is the clipboard-image sheet).
pub fn file_sheet_problem(
    texts: &[String],
    buttons: &[String],
    caption_fields: usize,
    filenames: &[String],
) -> Option<&'static str> {
    let normalized: Vec<String> = texts.iter().map(|t| nfc(t)).collect();
    if caption_fields != 0 {
        return Some("attachment_sheet_unexpected_caption");
    }
    if buttons.iter().filter(|b| ceq(b, "취소")).count() != 1 {
        return Some("attachment_sheet_cancel_unavailable");
    }
    let sends: Vec<&String> = buttons
        .iter()
        .filter(|b| ceq(b, "전송") || has_suffix_c(b, "개 전송"))
        .collect();
    let expected = format!("{}개 전송", filenames.len());
    if !(sends.len() == 1 && ceq(sends[0], &expected)) {
        return Some("attachment_sheet_count_mismatch");
    }
    if !filenames
        .iter()
        .all(|name| normalized.iter().filter(|t| **t == nfc(name)).count() == 1)
    {
        return Some("attachment_sheet_filename_mismatch");
    }
    None
}

// KakaoTalk 26.10.0 asks this before closing a chat window with a running file upload or download; "확인" cancels it.
pub fn is_upload_close_prompt(texts: &[String], buttons: &[String]) -> bool {
    texts.iter().any(|t| ceq(t, "채팅방을 닫으시겠습니까?"))
        && same_sorted(buttons, &["취소".into(), "확인".into()])
}

// Attachment indices of each part: every attachment once, in order, in nonempty parts.
pub fn valid_attachment_parts(parts: &[Vec<i64>], count: usize) -> bool {
    parts.iter().all(|p| !p.is_empty()) && parts.iter().flatten().copied().eq(0..count as i64)
}
