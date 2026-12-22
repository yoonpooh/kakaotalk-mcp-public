//! The live helper: the same stdin/stdout protocol as src/direct-send.swift. Every step that the Swift helper
//! verified is verified here in the same order; anything this port cannot verify fails closed with an error code.
use std::cell::{Cell, RefCell};
use std::io::BufRead;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::ffi::*;
use crate::logic::*;

static START: OnceLock<Instant> = OnceLock::new();

pub fn init_clock() {
    START.get_or_init(Instant::now);
}

/// Monotonic seconds since the helper started; the Swift helper's `Date()` deadlines, without wall-clock jumps.
pub fn now() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn sleep(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds));
}

fn ms(seconds: f64) -> i64 {
    (seconds * 1000.0) as i64
}

fn string(node: &Ax, name: &str) -> String {
    opt_string(node, name).unwrap_or_default()
}
fn opt_string(node: &Ax, name: &str) -> Option<String> {
    attr(node, name).and_then(|v| v.as_string())
}
fn role(node: &Ax) -> String {
    string(node, "AXRole")
}
fn identifier(node: &Ax) -> String {
    string(node, "AXIdentifier")
}
fn value(node: &Ax) -> String {
    string(node, "AXValue")
}
fn title(node: &Ax) -> String {
    string(node, "AXTitle")
}
fn as_element(value: Cf) -> Option<Ax> {
    value.is_ax_element().then_some(value)
}
fn children(node: &Ax) -> Vec<Ax> {
    attr(node, "AXChildren")
        .and_then(|v| v.array())
        .unwrap_or_default()
        .into_iter()
        .filter(Cf::is_ax_element)
        .collect()
}
fn descendants(node: &Ax) -> Vec<Ax> {
    fn walk(node: &Ax, depth: usize, out: &mut Vec<Ax>) {
        if depth >= 12 {
            return;
        }
        out.push(node.clone());
        for child in children(node) {
            walk(&child, depth + 1, out);
        }
    }
    let mut out = vec![];
    walk(node, 0, &mut out);
    out
}
fn supports_press(node: &Ax) -> bool {
    action_names(node).is_some_and(|names| names.iter().any(|n| n == "AXPress"))
}
fn enabled(node: &Ax) -> bool {
    attr(node, "AXEnabled").and_then(|v| v.as_bool()) == Some(true)
}
fn press(node: &Ax) -> bool {
    perform(node, "AXPress") == AX_SUCCESS
}
fn app_windows(root: &Ax) -> Vec<Ax> {
    attr(root, "AXWindows")
        .and_then(|v| v.array())
        .unwrap_or_default()
        .into_iter()
        .filter(Cf::is_ax_element)
        .collect()
}
fn ax_tree() -> Tree<'static, Ax> {
    Tree {
        children: &children,
        role: &role,
        identifier: &identifier,
        value: &value,
    }
}
fn menu_access(any_enabled: bool) -> MenuAccess<'static, Ax> {
    MenuAccess {
        children: &children,
        role: &role,
        title: &title,
        enabled: if any_enabled { &|_| true } else { &enabled },
        supports_press: &supports_press,
    }
}
fn menu_bar(root: &Ax) -> Option<Ax> {
    attr(root, "AXMenuBar")
        .and_then(as_element)
        .filter(|bar| role(bar) == "AXMenuBar")
}

/// Added over the Swift helper: input is never typed into a locked session.
fn require_unlocked() -> Result<(), String> {
    require(screen_locked() == Some(false), "screen_locked")
}

fn kakaotalk_app() -> Result<RunningApp, String> {
    require(process_trusted(), "accessibility_permission_required")?;
    require_unlocked()?;
    let mut apps = RunningApp::with_bundle_identifier("com.kakao.KakaoTalkMac");
    require(apps.len() == 1, "kakaotalk_not_running")?;
    Ok(apps.remove(0))
}

fn activate_main_window(app: &RunningApp, root: &Ax) -> Result<(Ax, Option<String>), String> {
    app.unhide();
    app.activate(1); // .activateAllWindows
    let show_friends: RefCell<Option<String>> = RefCell::new(None);
    let window = await_main_window(
        &mut || {
            app_windows(root)
                .into_iter()
                .find(|w| identifier(w) == "Main Window")
        },
        &mut || {
            std::process::Command::new("/usr/bin/open")
                .args(["-b", "com.kakao.KakaoTalkMac"])
                .status()
                .map(|_| ())
                .map_err(|_| "NSCocoaErrorDomain".to_string())
        },
        &mut || {
            let item =
                menu_bar(root).and_then(|bar| window_friends_menu_item(&bar, &menu_access(false)));
            *show_friends.borrow_mut() = Some(match item {
                None => "unavailable".into(),
                Some(item) => if press(&item) {
                    "pressed"
                } else {
                    "press_failed"
                }
                .into(),
            });
        },
        &now,
        &mut run_loop_wait,
    )?;
    Ok((window, show_friends.into_inner()))
}

pub fn main_window_preflight() -> ! {
    let started = now();
    let app = match kakaotalk_app() {
        Ok(app) => app,
        Err(error) => fail_preflight(error),
    };
    let initially_hidden = app.is_hidden();
    match activate_main_window(&app, &application_element(app.pid())) {
        Ok((_, show_friends)) => {
            let mut result = Map::new();
            result.insert("main_window".into(), json!("available"));
            result.insert("elapsed_ms".into(), json!(ms(now() - started)));
            if let Some(show) = show_friends {
                result.insert("show_friends".into(), json!(show));
            }
            output_line(&result);
            if initially_hidden {
                app.hide();
            }
            std::process::exit(0)
        }
        Err(error) => {
            if initially_hidden {
                app.hide();
            }
            fail_preflight(error)
        }
    }
}

fn fail_preflight(error: String) -> ! {
    let mut result = Map::new();
    result.insert("error".into(), json!(error));
    output_line(&result);
    std::process::exit(1)
}

fn read_line() -> Option<String> {
    let mut buf = vec![];
    if std::io::stdin().lock().read_until(b'\n', &mut buf).ok()? == 0 {
        return None;
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn string_array(value: Option<&Value>) -> Option<Vec<String>> {
    value?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// `as? Bool == true`, including Foundation's NSNumber 1.
fn is_true(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() == Some(1.0),
        _ => false,
    }
}

fn int_parts(value: Option<&Value>) -> Option<Vec<Vec<i64>>> {
    value?
        .as_array()?
        .iter()
        .map(|part| {
            part.as_array()?
                .iter()
                .map(|n| {
                    n.as_i64().or_else(|| {
                        n.as_f64()
                            .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15)
                            .map(|f| f as i64)
                    })
                })
                .collect()
        })
        .collect()
}

fn identity_check(fields: Value) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("identity_check".into(), fields);
    map
}

fn edit_search(app: &RunningApp, root: &Ax, field: &Ax, text: &str) -> Result<(), String> {
    require(
        set_attr(field, "AXFocused", cf_bool(true)) == AX_SUCCESS,
        "search_focus_failed",
    )?;
    let focused = attr(root, "AXFocusedUIElement").ok_or("search_focus_failed")?;
    require(
        &focused == field && frontmost_pid() == Some(app.pid()),
        "search_focus_failed",
    )?;
    let pid = app.pid();
    let key = |code: u16, flags: u64, text: Option<&str>| -> Result<(), String> {
        let (Some(down), Some(up)) = (KeyEvent::new(code, true), KeyEvent::new(code, false)) else {
            return Err("search_input_failed".into());
        };
        down.set_flags(flags);
        up.set_flags(flags);
        if let Some(text) = text {
            let units: Vec<u16> = text.encode_utf16().collect();
            down.set_text(&units);
            up.set_text(&units);
        }
        down.post_to_pid(pid);
        up.post_to_pid(pid);
        sleep(0.04);
        Ok(())
    };
    key(0, CG_FLAG_COMMAND, None)?;
    key(51, 0, None)?;
    if !text.is_empty() {
        key(0, 0, Some(text))?;
    }
    sleep(0.35);
    require(ceq(&value(field), text), "search_input_unverified")
}

// Close a chat window this run opened. While an attachment still uploads KakaoTalk answers the close button with
// a sheet whose "확인" cancels the upload; press "취소" instead and retry until the deadline, then leave the window
// open without a sheet so the upload finishes and the next send can still focus the room.
fn close_opened_chat(root: &Ax, window: &Ax, deadline: f64) {
    while let Some(close) = attr(window, "AXCloseButton").and_then(as_element) {
        press(&close);
        let shown = now() + 1.0;
        let mut prompt: Option<Ax>;
        loop {
            run_loop_wait(0.1);
            if !app_windows(root).contains(window) {
                return;
            }
            let own = children(window);
            prompt = app_windows(root)
                .into_iter()
                .chain(own.iter().cloned())
                .find(|sheet| {
                    role(sheet) == "AXSheet"
                        && (children(window).contains(sheet)
                            || attr(sheet, "AXParent").is_some_and(|p| &p == window))
                        && {
                            let nodes = descendants(sheet);
                            is_upload_close_prompt(
                                &nodes
                                    .iter()
                                    .filter(|n| role(n) == "AXStaticText")
                                    .map(value)
                                    .collect::<Vec<_>>(),
                                &nodes
                                    .iter()
                                    .filter(|n| role(n) == "AXButton")
                                    .map(title)
                                    .collect::<Vec<_>>(),
                            )
                        }
                });
            if prompt.is_some() || now() >= shown {
                break;
            }
        }
        let Some(prompt) = prompt else { return };
        let cancels: Vec<Ax> = descendants(&prompt)
            .into_iter()
            .filter(|n| role(n) == "AXButton" && ceq(&title(n), "취소"))
            .collect();
        if !(cancels.len() == 1 && press(&cancels[0]) && now() < deadline) {
            return;
        }
        run_loop_wait(1.5);
    }
}

/// What the helper restores after its response line: the search field it edited, chat windows it opened (only with an
/// empty composer), and the app's hidden state.
struct Restore {
    app: Rc<RunningApp>,
    root: Ax,
    original: Vec<Ax>,
    initially_hidden: bool,
    search: RefCell<Option<(Ax, String)>>,
}

impl Restore {
    fn clean_up(&self) {
        let search = self.search.borrow().clone();
        if let Some((field, text)) = search {
            let _ = edit_search(&self.app, &self.root, &field, &text);
        }
        let deadline = now() + 8.0;
        for window in app_windows(&self.root) {
            if self.original.contains(&window) {
                continue;
            }
            let inputs: Vec<Ax> = children(&window)
                .into_iter()
                .filter(|c| identifier(c) == "_NS:47")
                .flat_map(|c| children(&c))
                .filter(|c| identifier(c) == "_NS:51")
                .collect();
            if inputs.len() == 1 && opt_string(&inputs[0], "AXValue").as_deref() == Some("") {
                close_opened_chat(&self.root, &window, deadline);
            }
        }
        if self.initially_hidden {
            self.app.hide();
        }
    }
}

#[derive(Default)]
struct State {
    attempted: bool,
    part: Option<i64>,
    identity_check: Map<String, Value>,
    restore: Option<Rc<Restore>>,
}

impl State {
    fn clean_up(&self) {
        if let Some(restore) = &self.restore {
            restore.clean_up();
        }
    }
}

pub fn run_send() -> ! {
    let watchdog = Arc::new(Watchdog::new(Box::new(now), Box::new(|m| output_line(&m))));
    watchdog.start();
    let mut state = State::default();
    match send(&mut state, &watchdog) {
        Ok(()) => {
            state.clean_up();
            std::process::exit(0)
        }
        Err(error) => {
            let mut response = Map::new();
            response.insert("submission_attempted".into(), json!(state.attempted));
            response.insert("error".into(), json!(error));
            let mut response = merge_kept(response, &state.identity_check);
            if let Some(part) = state.part {
                response.insert("part".into(), json!(part));
            }
            watchdog.respond(response);
            state.clean_up();
            std::process::exit(1)
        }
    }
}

struct Room {
    app: Rc<RunningApp>,
    root: Ax,
    title: String,
    by_history: bool,
    self_chat: bool,
    expected: Vec<String>,
    candidate_members: Option<Vec<String>>,
    link_title: Option<String>,
    anchors: Vec<String>,
    check_deadline: Cell<f64>,
}

impl Room {
    fn windows(&self) -> Vec<Ax> {
        app_windows(&self.root)
    }
    fn composer_inputs(&self, window: &Ax) -> Vec<Ax> {
        children(window)
            .into_iter()
            .filter(|c| identifier(c) == "_NS:47")
            .flat_map(|c| children(&c))
            .filter(|c| role(c) == "AXTextArea" && identifier(c) == "_NS:51")
            .collect()
    }
    fn send_buttons(&self, window: &Ax) -> Vec<Ax> {
        children(window)
            .into_iter()
            .filter(|c| role(c) == "AXButton" && ceq(&title(c), "전송"))
            .collect()
    }
    fn is_focused(&self, window: &Ax) -> bool {
        attr(&self.root, "AXFocusedWindow").is_some_and(|w| &w == window)
    }
    fn is_candidate_title(&self, observed: &str) -> bool {
        matches_candidate_title(
            observed,
            &self.title,
            self.candidate_members.as_deref(),
            self.link_title.as_deref(),
        )
    }
    fn titled_windows(&self) -> Vec<Ax> {
        self.windows()
            .into_iter()
            .filter(|w| self.is_candidate_title(&title(w)))
            .collect()
    }
    fn main_window(&self) -> Result<Ax, String> {
        let (main, _) = activate_main_window(&self.app, &self.root)?;
        if attr(&main, "AXMinimized").and_then(|v| v.as_bool()) == Some(true) {
            set_attr(&main, "AXMinimized", cf_bool(false));
        }
        perform(&main, "AXRaise");
        Ok(main)
    }
    fn evidence(&self, window: &Ax) -> RoomEvidence {
        let controls: Vec<Ax> = children(window)
            .into_iter()
            .filter(|c| role(c) == "AXButton" && has_prefix_c(&title(c), "대화상대 "))
            .collect();
        let mut room = RoomEvidence {
            controls: controls.iter().map(title).collect(),
            participants: None,
            texts: vec![],
        };
        let alive = || now() < self.check_deadline.get();
        if self.by_history {
            if !(room.controls.len() == 1 && participant_count(&room.controls[0]).unwrap_or(0) > 2)
            {
                return room;
            }
            room.texts = transcript_texts(
                window,
                &ax_tree(),
                &|t| anchors_shown(&self.anchors, t, 2),
                &alive,
            );
            return room;
        }
        if !(room.controls.len() == 1
            && ceq(&room.controls[0], &participant_label(self.expected.len())))
        {
            return room;
        }
        let button = &controls[0];
        let popovers = || {
            descendants(button)
                .into_iter()
                .filter(|d| role(d) == "AXPopover")
                .collect::<Vec<_>>()
        };
        let mut found = popovers();
        if found.is_empty() {
            if !press(button) {
                return room;
            }
            sleep(0.2);
            found = popovers();
        }
        if found.len() != 1 {
            return room;
        }
        room.participants = Some(
            descendants(&found[0])
                .into_iter()
                .filter(|d| role(d) == "AXStaticText" && identifier(d) == "_NS:18")
                .map(|d| value(&d))
                .collect(),
        );
        press(button);
        if !self.anchors.is_empty() {
            room.texts = transcript_texts(
                window,
                &ax_tree(),
                &|t| anchors_shown(&self.anchors, t, 1),
                &alive,
            );
        }
        room
    }
    fn has_titled_window(
        &self,
        phase: &str,
        check: &mut Map<String, Value>,
    ) -> Result<bool, String> {
        let visible = self.titled_windows();
        if self.by_history && visible.len() > 1 {
            let duplicate = Identity::DuplicateTitle.raw();
            *check = identity_check(json!({"phase": phase, "resolution": duplicate, "rounds": 1,
                "candidate_states": visible.iter().take(100).map(|_| duplicate).collect::<Vec<_>>()}));
            return Err(duplicate.into());
        }
        Ok(!visible.is_empty())
    }
    fn candidates(&self) -> Vec<(Ax, Identity)> {
        if self.self_chat {
            return self
                .windows()
                .into_iter()
                .filter(|w| ceq(&title(w), &self.title))
                .map(|w| {
                    let has_control = children(&w)
                        .iter()
                        .any(|c| has_prefix_c(&title(c), "대화상대 "));
                    let identity = classify_self_chat(
                        has_control,
                        self.composer_inputs(&w).len(),
                        self.send_buttons(&w).len(),
                    );
                    (w, identity)
                })
                .collect();
        }
        let titled = self.titled_windows();
        if self.by_history {
            return history_candidates(&titled, &mut |w| {
                classify_by_history(&self.evidence(w), &self.anchors)
            });
        }
        titled
            .into_iter()
            .map(|w| {
                let identity = classify(&self.evidence(&w), &self.expected, &self.anchors);
                (w, identity)
            })
            .collect()
    }
    fn settle(
        &self,
        seconds: f64,
        phase: &str,
        deadline: f64,
        check: &mut Map<String, Value>,
    ) -> Settlement<Ax> {
        let started = now();
        let slowest = Cell::new(0.0f64);
        self.check_deadline.set(deadline);
        let result = settle_identity(
            &mut || {
                let round = now();
                let out = self.candidates();
                slowest.set(slowest.get().max(now() - round));
                out
            },
            budget::MINIMUM_ROUNDS,
            &mut || now() >= deadline,
            &mut || {
                run_loop_wait(0.25);
                now() - started < seconds
            },
        );
        let mut states: Vec<&str> = result.last.iter().map(|i| i.raw()).collect();
        states.sort();
        *check = identity_check(
            json!({"phase": phase, "rounds": result.rounds, "elapsed_ms": ms(now() - started),
            "slowest_round_ms": ms(slowest.get()), "verified_windows": result.verified,
            "candidate_states": states, "resolution": identity_resolution(&result)}),
        );
        result
    }
}

// A second window with a history-identified room's title ends the request; no later round or search may override it.
// A check that passed its hard limit ends it too, before the worker stops waiting.
fn refuse_terminal(settlement: Option<&Settlement<Ax>>) -> Result<(), String> {
    if settlement.is_some_and(|s| s.last.contains(&Identity::DuplicateTitle)) {
        return Err("duplicate_title_window".into());
    }
    if settlement.is_some_and(|s| s.expired) {
        return Err("identity_check_deadline".into());
    }
    Ok(())
}

pub fn backup_pasteboard(board: &Pasteboard) -> Vec<PasteboardItem> {
    board.items()
}

pub fn restore_pasteboard(board: &Pasteboard, backup: &[PasteboardItem]) -> bool {
    board.clear();
    backup.is_empty() || board.write_items(backup)
}

// Replace the pasteboard with these file URLs, one item each, and confirm it reads back exactly them in order.
pub fn write_file_urls(board: &Pasteboard, paths: &[String]) -> bool {
    board.clear();
    if !board.write_file_urls(paths) {
        return false;
    }
    let urls = board.read_file_urls();
    urls.len() == paths.len() && urls.iter().zip(paths).all(|(a, b)| ceq(a, b))
}

fn readable(path: &str) -> bool {
    let Ok(path) = std::ffi::CString::new(path) else {
        return false;
    };
    unsafe { libc::access(path.as_ptr(), libc::R_OK) == 0 }
}

fn send(st: &mut State, wd: &Watchdog) -> Result<(), String> {
    // Swift crashes on a closed stdin; this port answers it as an invalid request instead.
    let line = read_line().ok_or("invalid_room_identity_request")?;
    wd.arm("preflight", None, budget::PREFLIGHT_LIMIT);
    let preflight_deadline = now() + budget::PREFLIGHT_LIMIT;
    let args = match serde_json::from_str::<Value>(&line) {
        Ok(Value::Object(map)) => map,
        _ => return Err("NSCocoaErrorDomain".into()),
    };
    let invalid = "invalid_room_identity_request";
    let (Some(room_title), Some(text)) = (
        args.get("title").and_then(Value::as_str),
        args.get("text").and_then(Value::as_str),
    ) else {
        return Err(invalid.into());
    };
    let by_history = args.get("identity").and_then(Value::as_str) == Some("history");
    if by_history {
        let anchors = string_array(args.get("identity_anchors")).unwrap_or_default();
        let distinct: std::collections::HashSet<String> = anchors.iter().map(|a| nfc(a)).collect();
        require(
            !room_title.is_empty()
                && !args.contains_key("members")
                && !args.contains_key("candidate_members")
                && !args.contains_key("self_chat")
                && is_room_id(args.get("room_id").and_then(Value::as_str).unwrap_or(""))
                && distinct.len() >= 2
                && anchors.iter().all(|a| !a.is_empty()),
            invalid,
        )?;
    } else {
        require(
            !args.contains_key("identity") && string_array(args.get("members")).is_some(),
            invalid,
        )?;
    }
    let history_room_id = if by_history {
        args.get("room_id").and_then(Value::as_str)
    } else {
        None
    };
    let open_chat = is_open_history_room(history_room_id);
    let link_title = validated_link_title(args.get("link_title"), room_title, history_room_id)?;
    let mut expected = string_array(args.get("members")).unwrap_or_default();
    expected.sort_by_key(|m| nfc(m));
    let self_chat = is_true(args.get("self_chat"));
    let app = Rc::new(kakaotalk_app()?);
    let root = application_element(app.pid());
    let room = Room {
        app: app.clone(),
        root: root.clone(),
        title: room_title.to_string(),
        by_history,
        self_chat,
        expected: expected.clone(),
        candidate_members: string_array(args.get("candidate_members")),
        link_title,
        anchors: string_array(args.get("identity_anchors")).unwrap_or_default(),
        check_deadline: Cell::new(preflight_deadline),
    };
    let original = room.windows();
    let restore = Rc::new(Restore {
        app: app.clone(),
        root: root.clone(),
        original: original.clone(),
        initially_hidden: app.is_hidden(),
        search: RefCell::new(None),
    });
    st.restore = Some(restore.clone());

    if self_chat {
        require(
            expected.len() == 1 && ceq(&expected[0], room_title),
            "invalid_self_target",
        )?;
        let main = room.main_window()?;
        let friends = children(&main)
            .into_iter()
            .find(|c| identifier(c) == "friends")
            .ok_or("self_profile_unavailable")?;
        app.activate(0);
        press(&friends);
        sleep(0.3);
        if let Some(search) = children(&main)
            .into_iter()
            .find(|c| role(c) == "AXTextField" && identifier(c) == "_NS:57")
        {
            *restore.search.borrow_mut() = Some((search.clone(), value(&search)));
            edit_search(&app, &root, &search, room_title)?;
            edit_search(&app, &root, &search, "")?;
        }
        let outline = children(&main)
            .iter()
            .flat_map(children)
            .find(|c| role(c) == "AXOutline")
            .ok_or("self_profile_unavailable")?;
        let rows: Vec<Ax> = children(&outline)
            .into_iter()
            .filter(|r| role(r) == "AXRow")
            .collect();
        require(
            rows.len() >= 2
                && descendants(&rows[0])
                    .iter()
                    .any(|d| ceq(&value(d), "내 기본프로필")),
            "self_section_unverified",
        )?;
        let names: Vec<String> = descendants(&rows[1])
            .into_iter()
            .filter(|d| identifier(d) == "Display Name")
            .map(|d| value(&d))
            .collect();
        require(
            names.len() == expected.len() && names.iter().zip(&expected).all(|(a, b)| ceq(a, b)),
            "self_profile_mismatch",
        )?;
        let cells: Vec<Ax> = children(&rows[1])
            .into_iter()
            .filter(|c| role(c) == "AXCell")
            .collect();
        require(cells.len() == 1, "self_profile_cell_unverified")?;
        let cell = &cells[0];
        let profile_menus = || {
            descendants(cell)
                .into_iter()
                .filter(|d| role(d) == "AXMenu")
                .collect::<Vec<_>>()
        };
        require(profile_menus().is_empty(), "self_profile_menu_already_open")?;
        require(
            perform(cell, "AXShowMenu") == AX_SUCCESS,
            "self_profile_menu_unavailable",
        )?;
        let mut did_open = false;
        let opened = (|| -> Result<(), String> {
            let deadline = now() + 2.0;
            loop {
                let menus = profile_menus();
                require(menus.len() <= 1, "ambiguous_self_chat_action")?;
                let items = self_chat_menu_items(
                    &menus.iter().flat_map(children).collect::<Vec<_>>(),
                    &role,
                    &title,
                );
                require(items.len() <= 1, "ambiguous_self_chat_action")?;
                if let Some(action) = items.first()
                    && supports_press(action)
                    && enabled(action)
                {
                    require(press(action), "self_profile_open_failed")?;
                    did_open = true;
                    break;
                }
                run_loop_wait(0.1);
                if now() >= deadline {
                    break;
                }
            }
            require(did_open, "self_chat_action_unavailable")
        })();
        if !did_open {
            let menus = profile_menus();
            if menus.len() == 1 {
                perform(&menus[0], "AXCancel");
            }
        }
        opened?;
    }

    let mut settlement: Option<Settlement<Ax>> = None;
    if self_chat {
        settlement = Some(room.settle(
            budget::OPENED_CHAT,
            "self_chat",
            preflight_deadline,
            &mut st.identity_check,
        ));
    } else if room.has_titled_window("open_window", &mut st.identity_check)? {
        settlement = Some(room.settle(
            budget::OPEN_WINDOW,
            "open_window",
            preflight_deadline,
            &mut st.identity_check,
        ));
    }
    refuse_terminal(settlement.as_ref())?;
    let mut matches: Vec<Ax> = settlement
        .as_ref()
        .and_then(|s| s.winner.clone())
        .into_iter()
        .collect();
    if !self_chat && matches.is_empty() && settlement.as_ref().map_or(0, |s| s.verified) < 2 {
        // Titles locate candidates only. Participant and room-exclusive history must verify the winner.
        require(now() < preflight_deadline, "identity_check_deadline")?;
        let main = room.main_window()?;
        let chats = children(&main)
            .into_iter()
            .find(|c| identifier(c) == "chatrooms")
            .ok_or("chat_list_unavailable")?;
        app.activate(0);
        press(&chats);
        sleep(0.2);
        let search_field = || {
            children(&main)
                .into_iter()
                .find(|c| role(c) == "AXTextField" && identifier(c) == "_NS:20")
        };
        // Search only the chat tab. kmsg's generic resolver may search Friends and abort before our identity check.
        if search_field().is_none() {
            let button = children(&main)
                .into_iter()
                .find(|c| role(c) == "AXButton" && ceq(&string(c, "AXDescription"), "검색"))
                .ok_or("chat_search_unavailable")?;
            require(press(&button), "chat_search_unavailable")?;
        }
        let search = search_field().ok_or("chat_search_unavailable")?;
        *restore.search.borrow_mut() = Some((search.clone(), value(&search)));
        // A real edit event refreshes KakaoTalk results; AXValue alone does not.
        let query = room
            .candidate_members
            .as_ref()
            .and_then(|m| m.first())
            .map_or(room_title, String::as_str);
        edit_search(&app, &root, &search, query)?;
        let mut polls = 0usize;
        let matching_rows = |polls: &mut usize| -> Result<ChatSearch<Ax>, String> {
            require(now() < preflight_deadline, "identity_check_deadline")?;
            let scan = ChatSearch::new(&children(&main), &ax_tree(), &|v| {
                matches_search_row(v, open_chat, &|o| room.is_candidate_title(o))
            });
            *polls += 1;
            wd.observe_search(scan.stats(*polls));
            if let Some(failure) = scan.failure(by_history, true) {
                return Err(failure);
            }
            Ok(scan)
        };
        let mut scan = matching_rows(&mut polls)?;
        let mut stable = 0;
        while polls < 20 && stable < 2 {
            run_loop_wait(0.15);
            let previous = scan.matches.len();
            scan = matching_rows(&mut polls)?;
            stable = if previous > 0 && previous == scan.matches.len() {
                stable + 1
            } else {
                0
            };
        }
        if let Some(failure) = scan.failure(by_history, false) {
            return Err(failure);
        }
        let count = scan.matches.len();
        for index in 0..count {
            let rows = matching_rows(&mut polls)?.matches;
            require(rows.len() == count, "chat_list_changed")?;
            let (row, row_title) = rows[index].clone();
            require(
                perform(&main, "AXRaise") == AX_SUCCESS,
                "chat_list_raise_failed",
            )?;
            app.activate(0);
            run_loop_wait(0.1);
            let table = attr(&row, "AXParent")
                .and_then(as_element)
                .ok_or("chat_table_unavailable")?;
            require(role(&table) == "AXTable", "chat_table_unavailable")?;
            require(
                set_attr(&row, "AXSelected", cf_bool(true)) == AX_SUCCESS,
                "chat_selection_failed",
            )?;
            require(
                set_attr(&table, "AXFocused", cf_bool(true)) == AX_SUCCESS,
                "chat_list_focus_failed",
            )?;
            let (Some(focused), Some(focused_window)) = (
                attr(&root, "AXFocusedUIElement"),
                attr(&root, "AXFocusedWindow"),
            ) else {
                return Err("chat_list_focus_unverified".into());
            };
            let selected: Vec<Ax> = children(&table)
                .into_iter()
                .filter(|r| {
                    role(r) == "AXRow"
                        && attr(r, "AXSelected").and_then(|v| v.as_bool()) == Some(true)
                })
                .collect();
            require(
                focused == table
                    && focused_window == main
                    && selected.len() == 1
                    && selected[0] == row,
                "chat_selection_unverified",
            )?;
            let (Some(down), Some(up)) = (KeyEvent::new(36, true), KeyEvent::new(36, false)) else {
                return Err("chat_open_failed".into());
            };
            down.post_to_pid(app.pid());
            up.post_to_pid(app.pid());
            let mut loaded = false;
            for _ in 0..20 {
                require(now() < preflight_deadline, "identity_check_deadline")?;
                loaded = if by_history {
                    room.has_titled_window("opened_chat", &mut st.identity_check)?
                } else {
                    room.windows().iter().any(|w| ceq(&title(w), &row_title))
                };
                if loaded {
                    break;
                }
                run_loop_wait(0.1);
            }
            require(loaded, "chat_open_unverified")?;
        }
        settlement = Some(room.settle(
            budget::OPENED_CHAT,
            "opened_chat",
            preflight_deadline,
            &mut st.identity_check,
        ));
        refuse_terminal(settlement.as_ref())?;
        matches = settlement
            .as_ref()
            .and_then(|s| s.winner.clone())
            .into_iter()
            .collect();
    }
    require(matches.len() == 1, "ambiguous_chat_window_identity")?;
    let window = matches.remove(0);
    let opened = !original.contains(&window);
    if self_chat {
        require(room.is_focused(&window), "self_chat_not_focused")?;
    }
    if is_true(args.get("resolve_only")) {
        let response = json!({"resolved": true, "recipient_matches": true, "participant_count": expected.len(),
            "submission_attempted": false, "room_id": args.get("room_id").cloned().unwrap_or(json!("self")),
            "message_input_untouched": true});
        let Value::Object(response) = response else {
            unreachable!()
        };
        wd.respond(merge_kept(response, &st.identity_check));
        return Ok(());
    }

    let composer = || -> Result<Ax, String> {
        let inputs = room.composer_inputs(&window);
        require(inputs.len() == 1, "ambiguous_message_input")?;
        require(
            opt_string(&inputs[0], "AXValue").as_deref() == Some(""),
            "existing_draft_preserved",
        )?;
        Ok(inputs[0].clone())
    };
    composer()?;
    {
        let sends = room.send_buttons(&window);
        require(sends.len() == 1, "send_button_unavailable")?;
        require(supports_press(&sends[0]), "send_button_press_unsupported")?;
    }
    let attachments: Vec<Map<String, Value>> = match args.get("attachments") {
        Some(Value::Array(items)) if items.iter().all(Value::is_object) => items
            .iter()
            .filter_map(|v| v.as_object().cloned())
            .collect(),
        _ => vec![],
    };
    let parts = int_parts(args.get("parts")).unwrap_or_default();
    require(
        valid_attachment_parts(&parts, attachments.len()),
        "invalid_attachment_request",
    )?;
    // Paste may stay disabled until the pasteboard holds content, so availability is checked by title here.
    let paste_item = || {
        menu_bar(&root)
            .and_then(|bar| unique_menu_item(&bar, &EDIT_PASTE_TITLES, &menu_access(true)))
    };
    if !attachments.is_empty() {
        require(paste_item().is_some(), "paste_menu_unavailable")?;
    }
    let mut ready = Map::new();
    ready.insert("ready".into(), json!(true));
    ready.insert("recipient_matches".into(), json!(true));
    wd.respond(merge_kept(ready, &st.identity_check));

    // Re-verify the room before every submission. Slow rounds keep their confirming round until recheckLimit.
    let recheck = |check: &mut Map<String, Value>| -> Result<(), String> {
        let rechecked = room.settle(
            budget::RECHECK,
            "recheck",
            now() + budget::RECHECK_LIMIT,
            check,
        );
        refuse_terminal(Some(&rechecked))?;
        match &rechecked.winner {
            Some(verified) if *verified == window => {}
            _ => return Err("room_identity_changed".into()),
        }
        if self_chat {
            require(room.is_focused(&window), "self_chat_not_focused")?;
        }
        Ok(())
    };
    let focus_composer = || -> Result<Ax, String> {
        let input = composer()?;
        app.activate(0);
        perform(&window, "AXRaise");
        require(
            set_attr(&input, "AXFocused", cf_bool(true)) == AX_SUCCESS,
            "input_focus_failed",
        )?;
        run_loop_wait(0.1);
        Ok(input)
    };
    let verify_focus = |input: &Ax| -> Result<(), String> {
        require(
            frontmost_pid() == Some(app.pid()),
            "kakaotalk_not_foreground",
        )?;
        let focused = attr(&root, "AXFocusedUIElement").is_some_and(|f| &f == input);
        require(
            focused && room.is_focused(&window),
            "input_focus_unverified",
        )
    };
    // Every sheet on KakaoTalk windows, and those attached to the verified room window.
    type Sheets = (Vec<Ax>, Vec<Ax>);
    let sheets = || -> Sheets {
        let mut all: Vec<Ax> = vec![];
        for candidate in room.windows().into_iter().flat_map(|w| {
            let mut nodes = vec![w.clone()];
            nodes.extend(children(&w));
            nodes
        }) {
            if role(&candidate) == "AXSheet" && !all.contains(&candidate) {
                all.push(candidate);
            }
        }
        let attached = all
            .iter()
            .filter(|sheet| {
                children(&window).contains(sheet)
                    || attr(sheet, "AXParent").is_some_and(|p| p == window)
            })
            .cloned()
            .collect();
        (all, attached)
    };
    let wait_for_sheets = |seconds: f64, done: &dyn Fn(&Sheets) -> bool| {
        let deadline = now() + seconds;
        let mut current = sheets();
        while !done(&current) && now() < deadline {
            run_loop_wait(0.1);
            current = sheets();
        }
        current
    };
    let cancel = |sheet: &Ax| -> bool {
        let buttons: Vec<Ax> = descendants(sheet)
            .into_iter()
            .filter(|n| role(n) == "AXButton" && ceq(&title(n), "취소"))
            .collect();
        if !(buttons.len() == 1 && press(&buttons[0])) {
            return false;
        }
        wait_for_sheets(3.0, &|s| s.0.is_empty()).0.is_empty()
    };
    // One paste per part: its file URLs in order on the pasteboard, Edit > Paste, verify the sheet on this
    // window lists exactly those files, press "N개 전송". Several photos pasted together send as one bundle.
    let submit_attachments = |items: &[&Map<String, Value>],
                              attempted: &mut bool|
     -> Result<Map<String, Value>, String> {
        wd.claim()?;
        require_unlocked()?;
        let paths: Vec<String> = items
            .iter()
            .filter_map(|i| i.get("path").and_then(Value::as_str).map(str::to_string))
            .collect();
        let filenames: Vec<String> = items
            .iter()
            .filter_map(|i| {
                i.get("filename")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        require(
            paths.len() == items.len() && filenames.len() == items.len(),
            "invalid_attachment_request",
        )?;
        require(paths.iter().all(|p| readable(p)), "attachment_unreadable")?;
        require(sheets().0.is_empty(), "attachment_sheet_already_open")?;
        let input = focus_composer()?;
        verify_focus(&input)?;
        let board = Pasteboard::general();
        let backup = backup_pasteboard(&board);
        let mut restored: Option<bool> = None;
        let result = (|restored: &mut Option<bool>,
                       attempted: &mut bool|
         -> Result<Map<String, Value>, String> {
            require(write_file_urls(&board, &paths), "pasteboard_unverified")?;
            let written = board.change_count();
            let paste = paste_item()
                .filter(enabled)
                .ok_or("paste_menu_unavailable")?;
            verify_focus(&input)?;
            require(board.change_count() == written, "pasteboard_changed")?;
            // Each further file gives KakaoTalk a second more to build and to dismiss the sheet.
            let sheet_wait = 5.0 + (items.len() - 1) as f64;
            let pasted = press(&paste);
            let shown = wait_for_sheets(sheet_wait, &|s| !s.0.is_empty());
            if !(shown.0.len() == 1 && !shown.1.is_empty()) {
                if shown.0.len() == 1 {
                    cancel(&shown.0[0]);
                }
                if shown.0.is_empty() && opt_string(&input, "AXValue").as_deref() != Some("") {
                    return Err("attachment_paste_changed_input".into());
                }
                return Err(if shown.0.is_empty() {
                    if pasted {
                        "attachment_sheet_unavailable"
                    } else {
                        "paste_failed"
                    }
                } else if shown.0.len() > 1 {
                    "attachment_sheet_ambiguous"
                } else {
                    "attachment_sheet_wrong_window"
                }
                .into());
            }
            let sheet = shown.1[0].clone();
            let nodes = descendants(&sheet);
            let buttons: Vec<Ax> = nodes
                .iter()
                .filter(|n| role(n) == "AXButton")
                .cloned()
                .collect();
            let problem = file_sheet_problem(
                &nodes
                    .iter()
                    .filter(|n| role(n) == "AXStaticText")
                    .map(value)
                    .collect::<Vec<_>>(),
                &buttons.iter().map(title).collect::<Vec<_>>(),
                nodes
                    .iter()
                    .filter(|n| ["AXTextArea", "AXTextField"].contains(&role(n).as_str()))
                    .count(),
                &filenames,
            );
            let label = format!("{}개 전송", items.len());
            let sends: Vec<&Ax> = buttons.iter().filter(|b| ceq(&title(b), &label)).collect();
            if let Some(problem) = problem {
                return Err(if cancel(&sheet) {
                    problem
                } else {
                    "attachment_sheet_cancel_failed"
                }
                .into());
            }
            if !(sends.len() == 1 && supports_press(sends[0])) {
                return Err(if cancel(&sheet) {
                    "attachment_send_button_unavailable"
                } else {
                    "attachment_sheet_cancel_failed"
                }
                .into());
            }
            *attempted = true;
            // KakaoTalk returns kAXErrorCannotComplete here even when it sends; only the cache confirms the part.
            let action = press(sends[0]);
            let closed = wait_for_sheets(sheet_wait, &|s| s.0.is_empty())
                .0
                .is_empty();
            let back = restore_pasteboard(&board, &backup);
            *restored = Some(back);
            let Value::Object(out) = json!({"submission_attempted": true, "action_ok": action, "sheet_closed": closed,
                "pasteboard_restored": back, "submission_method": "paste_sheet"})
            else {
                unreachable!()
            };
            Ok(out)
        })(&mut restored, attempted);
        if restored.is_none() {
            restore_pasteboard(&board, &backup);
        }
        result
    };
    let submit_text = |attempted: &mut bool| -> Result<Map<String, Value>, String> {
        wd.claim()?;
        require_unlocked()?;
        let input = focus_composer()?;
        let verify_draft = || -> Result<(), String> {
            verify_focus(&input)?;
            let current = opt_string(&input, "AXValue");
            require(
                current.is_some_and(|v| v.as_bytes() == text.as_bytes()),
                "input_not_reflected",
            )
        };
        verify_focus(&input)?;
        require(
            opt_string(&input, "AXValue").as_deref() == Some(""),
            "existing_draft_preserved",
        )?;
        let typed = cf_str(text);
        require(
            set_attr(&input, "AXSelectedText", typed.ptr()) == AX_SUCCESS,
            "input_not_set",
        )?;
        let deadline = now() + 2.0;
        let send = wait_for_send_button(
            &mut || {
                verify_draft()?;
                Ok(room.send_buttons(&window))
            },
            &supports_press,
            &enabled,
            &mut || {
                let remaining = deadline - now();
                if remaining <= 0.0 {
                    return false;
                }
                run_loop_wait(remaining.min(0.1));
                true
            },
        )?;
        verify_draft()?;
        *attempted = true;
        let action = press(&send);
        let mut observation = observe_input(opt_string(&input, "AXValue").as_deref(), text);
        for _ in 0..20 {
            if observation == InputObservation::Empty {
                break;
            }
            run_loop_wait(0.1);
            observation = observe_input(opt_string(&input, "AXValue").as_deref(), text);
        }
        let Value::Object(out) = json!({"submission_attempted": true, "input_cleared": observation == InputObservation::Empty,
            "input_observation": observation.raw(), "action_ok": action, "submission_method": "accessibility_press"})
        else {
            unreachable!()
        };
        Ok(out)
    };

    if attachments.is_empty() {
        let command = read_line();
        wd.arm("recheck", None, budget::RECHECK_LIMIT);
        require(
            command.as_deref() == Some("submit"),
            "submission_not_authorized",
        )?;
        recheck(&mut st.identity_check)?;
        let result = submit_text(&mut st.attempted)?;
        let cleared = result.get("input_cleared") == Some(&json!(true));
        wd.respond(merge_kept(result, &st.identity_check));
        if opened
            && cleared
            && let Some(close) = attr(&window, "AXCloseButton").and_then(as_element)
        {
            press(&close);
        }
    } else {
        // Attachment parts in order, then the optional caption. The caller journals each part and sends
        // "submit <n>" only after confirming the previous one; end of input stops the session without submitting more.
        let total = parts.len() + usize::from(!text.is_empty());
        for index in 0..total {
            let Some(command) = read_line() else { break };
            wd.arm("recheck", Some(index as i64), budget::RECHECK_LIMIT);
            require(
                command == format!("submit {index}"),
                "submission_not_authorized",
            )?;
            st.part = Some(index as i64);
            st.attempted = false;
            recheck(&mut st.identity_check)?;
            let result = if index < parts.len() {
                let items: Vec<&Map<String, Value>> = parts[index]
                    .iter()
                    .map(|&i| &attachments[i as usize])
                    .collect();
                submit_attachments(&items, &mut st.attempted)?
            } else {
                submit_text(&mut st.attempted)?
            };
            let mut response = merge_kept(result, &st.identity_check);
            response.insert("part".into(), json!(index));
            wd.respond(response);
        }
    }
    Ok(())
}
