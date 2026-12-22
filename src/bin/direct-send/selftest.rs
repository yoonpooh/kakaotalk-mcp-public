//! `--self-test`: every check of the Swift helper's self-test, in the same order and with the same labels, on mock
//! accessibility trees and a private, uniquely named pasteboard. It never touches KakaoTalk or the general pasteboard.
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::app::{backup_pasteboard, restore_pasteboard, write_file_urls};
use crate::ffi::Pasteboard;
use crate::logic::*;

macro_rules! check {
    ($ok:expr, $label:expr) => {
        if !$ok {
            return Err($label.to_string());
        }
    };
}

fn s(v: &str) -> String {
    v.to_string()
}
fn v(items: &[&str]) -> Vec<String> {
    items.iter().map(|i| i.to_string()).collect()
}
fn decomposed(v: &str) -> String {
    v.nfd().collect()
}

#[derive(Clone, Default)]
struct Element {
    role: String,
    identifier: String,
    value: String,
    children: Vec<Element>,
}

fn with(role: &str, children: Vec<Element>) -> Element {
    Element {
        role: role.into(),
        children,
        ..Default::default()
    }
}
fn text_area(value: &str) -> Element {
    Element {
        role: "AXTextArea".into(),
        value: value.into(),
        ..Default::default()
    }
}
fn message_row(value: &str) -> Element {
    with("AXRow", vec![with("AXCell", vec![text_area(value)])])
}

fn element_tree() -> Tree<'static, Element> {
    Tree {
        children: &|e: &Element| e.children.clone(),
        role: &|e: &Element| e.role.clone(),
        identifier: &|e: &Element| e.identifier.clone(),
        value: &|e: &Element| e.value.clone(),
    }
}

fn messages(elements: Vec<Element>) -> Vec<String> {
    transcript_texts(
        &with("AXWindow", elements),
        &element_tree(),
        &|_| false,
        &|| true,
    )
}

fn settle(script: &[Vec<(i32, Identity)>], rounds: usize) -> Settlement<i32> {
    let round = Cell::new(0usize);
    settle_identity(
        &mut || {
            let r = script[round.get().min(script.len() - 1)].clone();
            round.set(round.get() + 1);
            r
        },
        budget::MINIMUM_ROUNDS,
        &mut || false,
        &mut || round.get() < rounds,
    )
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!(),
    }
}

#[derive(Clone)]
struct MenuNode {
    role: String,
    title: String,
    enabled: bool,
    press: bool,
    children: Vec<MenuNode>,
}

fn node(role: &str, title: &str) -> MenuNode {
    MenuNode {
        role: role.into(),
        title: title.into(),
        enabled: true,
        press: true,
        children: vec![],
    }
}
fn item(title: &str) -> MenuNode {
    node("AXMenuItem", title)
}
fn menu_bar(menus: Vec<(&str, Vec<MenuNode>)>) -> MenuNode {
    let mut bar = node("AXMenuBar", "");
    bar.children = menus
        .into_iter()
        .map(|(title, items)| {
            let mut menu = node("AXMenu", "");
            menu.children = items;
            let mut bar_item = node("AXMenuBarItem", title);
            bar_item.children = vec![menu];
            bar_item
        })
        .collect();
    bar
}
fn menu_access() -> MenuAccess<'static, MenuNode> {
    MenuAccess {
        children: &|n: &MenuNode| n.children.clone(),
        role: &|n: &MenuNode| n.role.clone(),
        title: &|n: &MenuNode| n.title.clone(),
        enabled: &|n: &MenuNode| n.enabled,
        supports_press: &|n: &MenuNode| n.press,
    }
}
fn friends_item(bar: &MenuNode) -> Option<String> {
    window_friends_menu_item(bar, &menu_access()).map(|n| n.title)
}
fn paste_title(bar: &MenuNode) -> Option<String> {
    unique_menu_item(bar, &EDIT_PASTE_TITLES, &menu_access()).map(|n| n.title)
}

struct Lookup {
    window: Option<i32>,
    error: Option<String>,
    clock: f64,
    reopens: usize,
    finds: usize,
    waits: Vec<f64>,
    show_friends: Vec<f64>,
}

fn lookup(appears_at: Option<f64>, after_show_friends: Option<f64>, reopen_delay: f64) -> Lookup {
    let clock = Cell::new(0.0f64);
    let reopens = Cell::new(0usize);
    let finds = Cell::new(0usize);
    let waits = RefCell::new(vec![]);
    let show = RefCell::new(vec![]);
    let result = await_main_window(
        &mut || {
            finds.set(finds.get() + 1);
            let shown = after_show_friends
                .and_then(|d| show.borrow().first().map(|s: &f64| clock.get() >= s + d))
                == Some(true);
            (appears_at.is_some_and(|a| clock.get() >= a) || shown).then_some(7)
        },
        &mut || {
            reopens.set(reopens.get() + 1);
            clock.set(clock.get() + reopen_delay);
            Ok(())
        },
        &mut || show.borrow_mut().push(clock.get()),
        &|| clock.get(),
        &mut |w| {
            waits.borrow_mut().push(w);
            clock.set(clock.get() + w);
        },
    );
    Lookup {
        window: result.as_ref().ok().copied(),
        error: result.err(),
        clock: clock.get(),
        reopens: reopens.get(),
        finds: finds.get(),
        waits: waits.into_inner(),
        show_friends: show.into_inner(),
    }
}

pub fn run() -> Result<Vec<String>, String> {
    use Identity::*;
    check!(
        observe_input(None, "draft") == InputObservation::Unreadable,
        "missing input is not cleared"
    );
    check!(
        observe_input(Some(""), "draft") == InputObservation::Empty,
        "readable empty input is cleared"
    );
    check!(
        observe_input(Some("draft"), "draft") == InputObservation::Unchanged,
        "retained draft is observable, not proof of failed submission"
    );
    check!(
        observe_input(Some("other"), "draft") == InputObservation::Changed,
        "changed input is not cleared"
    );
    let pair = v(&["me", "wife"]);
    let control = v(&["대화상대 2명"]);
    let room =
        |controls: &[String], participants: Option<Vec<String>>, texts: Vec<String>| RoomEvidence {
            controls: controls.to_vec(),
            participants,
            texts,
        };
    let composer = with("AXScrollArea", vec![text_area("room-A-only")]);
    let message_cell = with("AXCell", vec![text_area("room-B-only")]);
    let row = with("AXRow", vec![message_cell]);
    let mut transcript = with("AXScrollArea", vec![with("AXTable", vec![row])]);
    transcript.identifier = s("_NS:32");
    let current_texts = messages(vec![composer.clone(), transcript]);
    check!(
        current_texts == v(&["room-B-only"]),
        "message cells expose transcript evidence without including the composer"
    );
    check!(
        classify(
            &room(&control, Some(pair.clone()), current_texts.clone()),
            &pair,
            &v(&["room-A-only"])
        ) == AnchorMissing,
        "a same-name window with the target anchor only in its draft cannot verify"
    );
    check!(
        classify(
            &room(&control, Some(pair.clone()), current_texts.clone()),
            &pair,
            &v(&["room-B-only"])
        ) == Verified,
        "matching message text in the current transcript layout verifies the window"
    );
    let mut legacy_transcript = with("AXGroup", vec![text_area("legacy message")]);
    legacy_transcript.identifier = s("_NS:29");
    check!(
        messages(vec![composer.clone(), legacy_transcript.clone()]) == v(&["legacy message"]),
        "legacy transcript evidence still works"
    );
    check!(
        classify(&room(&[], None, vec![]), &pair, &[]) == ControlMissing,
        "window chrome not loaded is pending"
    );
    check!(
        classify(&room(&v(&["대화상대 3명"]), None, vec![]), &pair, &[]) == CountMismatch,
        "other participant count is a different room"
    );
    check!(
        classify(&room(&control, None, vec![]), &pair, &[]) == ParticipantsUnavailable,
        "participant popover not shown is pending"
    );
    check!(
        classify(&room(&control, Some(v(&["me"])), vec![]), &pair, &[]) == ParticipantsLoading,
        "partial participant list is pending"
    );
    check!(
        classify(
            &room(&control, Some(v(&["me", "other"])), vec![]),
            &pair,
            &v(&["room-A-only"])
        ) == ParticipantMismatch,
        "different participants are a different room"
    );
    check!(
        classify(
            &room(&control, Some(v(&["wife", "me"])), vec![]),
            &pair,
            &v(&["room-A-only"])
        ) == TranscriptLoading,
        "empty transcript cannot reject a room needing anchors"
    );
    check!(
        classify(
            &room(&control, Some(v(&["wife", "me"])), v(&["room-B-only"])),
            &pair,
            &v(&["room-A-only"])
        ) == AnchorMissing,
        "loaded transcript without anchors is a different room"
    );
    check!(
        classify(
            &room(&control, Some(v(&["wife", "me"])), v(&["room-A-only"])),
            &pair,
            &v(&["room-A-only"])
        ) == Verified,
        "participants and room anchor verify"
    );
    check!(
        classify(
            &room(&control, Some(v(&["wife", "me"])), vec![]),
            &pair,
            &[]
        ) == Verified,
        "participants verify a room without peers"
    );
    // Large open chats can lack a complete participant list.
    let large = v(&["room-B-only", "room-B-second"]);
    let short_title = "달빛";
    let link_title = "달빛 독서 모임";
    let link = json!(link_title);
    check!(
        validated_link_title(Some(&link), short_title, Some("77:5"))
            .ok()
            .flatten()
            .as_deref()
            == Some(link_title)
            && validated_link_title(Some(&link), short_title, Some("77:0")).is_err()
            && validated_link_title(Some(&link), short_title, None).is_err()
            && validated_link_title(
                Some(&json!(decomposed(short_title))),
                short_title,
                Some("77:5")
            )
            .is_err(),
        "only a distinct open-chat title is allowed on a history request"
    );
    let exact_title =
        |value: &str| matches_candidate_title(value, short_title, None, Some(link_title));
    check!(
        exact_title(link_title) && exact_title(short_title) && exact_title(&decomposed(link_title)),
        "exact cached open-link title is a history candidate"
    );
    check!(
        !exact_title("달빛 독서")
            && !exact_title(&format!("{link_title} 2"))
            && !matches_candidate_title(link_title, short_title, None, None),
        "no partial match or alias on a single-title request"
    );
    let named_windows: Vec<&str> = [short_title, link_title, "달빛 독서"]
        .into_iter()
        .filter(|t| exact_title(t))
        .collect();
    check!(
        history_candidates(&named_windows, &mut |_| Verified)
            .iter()
            .map(|c| c.1)
            .collect::<Vec<_>>()
            == vec![DuplicateTitle, DuplicateTitle],
        "one window under each name is a duplicate"
    );
    let search = |names: &[Option<&str>], history_room_id: Option<&str>| -> ChatSearch<Element> {
        let rows = names
            .iter()
            .map(|name| {
                let label = Element {
                    role: s("AXStaticText"),
                    identifier: s(if name.is_none() { "_NS:99" } else { "_NS:40" }),
                    value: s(name.unwrap_or(short_title)),
                    children: vec![],
                };
                with("AXRow", vec![with("AXCell", vec![label])])
            })
            .collect();
        let table = with("AXTable", rows);
        let open = is_open_history_room(history_room_id);
        ChatSearch::new(
            &[with("AXScrollArea", vec![table])],
            &element_tree(),
            &|value| matches_search_row(value, open, &exact_title),
        )
    };
    let decorated = format!("오픈채팅, {short_title}");
    let link_decorated = format!("오픈채팅, {link_title}");
    let room_id = Some("77:5");
    check!(
        search(&[Some(&decorated)], None).matches.is_empty()
            && search(&[Some(&decorated)], Some("77:0")).matches.is_empty(),
        "ordinary chats do not accept the open chat prefix"
    );
    check!(
        search(&[Some(&decorated)], room_id).matches.len() == 1
            && search(&[Some(&link_decorated)], room_id).matches.len() == 1,
        "open chat search accepts an exact title after the AX prefix"
    );
    let twice = format!("오픈채팅, {decorated}");
    check!(
        !exact_title(&decorated)
            && search(
                &[
                    Some("오픈채팅, 달빛 독서"),
                    Some(&twice),
                    Some("오픈채팅,달빛")
                ],
                room_id
            )
            .matches
            .is_empty(),
        "window titles stay exact and malformed or repeated search prefixes fail"
    );
    check!(
        search(&[Some(&decorated), Some(short_title)], room_id)
            .failure(true, true)
            .as_deref()
            == Some("duplicate_title_window"),
        "decorated and plain search rows cannot both identify one room"
    );
    let only_link = search(&[Some(link_title), Some("달빛 독서")], room_id);
    check!(
        only_link
            .matches
            .iter()
            .map(|m| m.1.clone())
            .collect::<Vec<_>>()
            == v(&[link_title])
            && only_link.failure(true, false).is_none(),
        "primary search can find a row by the exact open-link name"
    );
    check!(
        search(&[Some(short_title), Some(link_title)], room_id)
            .failure(true, true)
            .as_deref()
            == Some("duplicate_title_window")
            && search(&[], room_id).failure(true, true).is_none(),
        "a duplicate stops polling, an empty result can still load"
    );
    check!(
        search(&[Some(short_title); 11], room_id)
            .failure(false, false)
            .as_deref()
            == Some("too_many_chat_candidates"),
        "candidate overflow has a separate reason"
    );
    let no_tables = ChatSearch::<Element>::new(&[], &element_tree(), &exact_title);
    check!(
        no_tables.failure(true, false).as_deref() == Some("chat_search_structure_missing")
            && search(&[], room_id).failure(true, false).as_deref() == Some("chat_search_timeout")
            && search(&[None, Some("")], room_id)
                .failure(true, false)
                .as_deref()
                == Some("chat_search_title_missing")
            && search(&[Some("달빛 독서")], room_id)
                .failure(true, false)
                .as_deref()
                == Some("no_matching_chat_candidates"),
        "no tables, no rows, missing title values and zero exact matches are distinct"
    );
    check!(
        json!(only_link.stats(3))
            == json!({"polls": 3, "tables": 1, "rows": 2, "titled_rows": 2, "matches": 1}),
        "search diagnostics contain only counts"
    );
    let both = v(&["room-B-only", "room-B-second", "shared"]);
    let by_history = |controls: &[&str], texts: &[String], anchors: &[String]| {
        classify_by_history(
            &RoomEvidence {
                controls: v(controls),
                participants: None,
                texts: texts.to_vec(),
            },
            anchors,
        )
    };
    check!(
        by_history(&["대화상대 545명"], &both, &large) == Verified,
        "two room-exclusive texts verify a large room without its participant list"
    );
    check!(
        by_history(&["대화상대 546명"], &both, &large) == Verified
            && by_history(&["대화상대 544명"], &both, &large) == Verified,
        "members joining or leaving do not change a large room's identity"
    );
    check!(
        by_history(&["대화상대 545명"], &current_texts, &large) == AnchorMissing,
        "one exclusive text alone never verifies"
    );
    check!(
        by_history(
            &["대화상대 545명"],
            &v(&["room-B-only", "room-B-only"]),
            &v(&["room-B-only", "room-B-only"])
        ) == AnchorMissing,
        "one text repeated is still one piece of evidence"
    );
    check!(
        by_history(&["대화상대 545명"], &v(&["room-A-only", "shared"]), &large) == AnchorMissing,
        "a same-title window without the room's history is a different room"
    );
    check!(
        by_history(&["대화상대 2명"], &both, &large) == CountMismatch,
        "a two-person window is never a large group room"
    );
    check!(
        by_history(&["대화상대 545명"], &[], &large) == TranscriptLoading,
        "an empty transcript cannot verify or reject a large room"
    );
    check!(
        by_history(&[], &both, &large) == ControlMissing,
        "a window without a participant button is not yet a group room"
    );
    check!(
        by_history(&["대화상대 545명", "대화상대 3명"], &both, &large) == ControlAmbiguous
            && by_history(&["대화상대 0명"], &both, &large) == ControlAmbiguous
            && by_history(&["대화상대 5x명"], &both, &large) == ControlAmbiguous,
        "duplicate or malformed participant buttons never verify"
    );
    check!(
        by_history(&["대화상대 545명"], &both, &v(&["room-B-only"])) == AnchorMissing,
        "fewer than two exclusive texts never verify"
    );
    check!(
        is_room_id("77:5")
            && is_room_id("9007199254740993:0")
            && !is_room_id("garbage")
            && !is_room_id("77:")
            && !is_room_id("1:2:3")
            && !is_room_id(&format!("{}:0", "1".repeat(20)))
            && !is_room_id("1\u{FE0F}\u{20E3}:0")
            && !is_room_id(&format!("{}:0", i64::MAX as u64 + 1))
            && is_room_id(&format!("{}:0", i64::MAX)),
        "history requests carry a chatId:linkId room id"
    );
    let duplicates = history_candidates(&[1, 2], &mut |w| {
        if *w == 2 { Verified } else { AnchorMissing }
    });
    check!(
        duplicates.iter().all(|d| d.1 == DuplicateTitle)
            && !DuplicateTitle.pending()
            && settle(std::slice::from_ref(&duplicates), 8)
                .winner
                .is_none()
            && identity_resolution(&settle(std::slice::from_ref(&duplicates), 8))
                == "duplicate_title_window",
        "a second window with the room's title stops history verification even if one window shows the anchors"
    );
    let one = history_candidates(&[1], &mut |_| Verified);
    let vanishing = settle(&[duplicates.clone(), one.clone(), one.clone()], 8);
    check!(
        vanishing.winner.is_none() && vanishing.rounds == 1,
        "a duplicate title seen once stops the check even after the window closes"
    );
    check!(
        settle(&[one.clone(), one.clone()], 8).winner == Some(1),
        "the only titled window verified twice wins"
    );
    // The first real send to a 482-member open chat ran out the worker's 90 s preflight wait with no diagnostics:
    // every identity round read the whole loaded transcript, and the round budget never bounded a round.
    let reads = Cell::new(0usize);
    let history: Vec<Element> = (0..2000)
        .map(|i| message_row(&format!("row {i}")))
        .collect();
    // Every accessor counts: each one is an AX round trip in the real app.
    let counted = Tree {
        children: &|e: &Element| {
            reads.set(reads.get() + 1);
            e.children.clone()
        },
        role: &|e: &Element| {
            reads.set(reads.get() + 1);
            e.role.clone()
        },
        identifier: &|e: &Element| e.identifier.clone(),
        value: &|e: &Element| {
            reads.set(reads.get() + 1);
            e.value.clone()
        },
    };
    let loaded_texts =
        |anchors: &[String], rows: &[Element], members: bool, alive: &dyn Fn() -> bool| {
            reads.set(0);
            let window = with(
                "AXWindow",
                vec![
                    composer.clone(),
                    with("AXScrollArea", vec![with("AXTable", rows.to_vec())]),
                ],
            );
            transcript_texts(
                &window,
                &counted,
                &|t| anchors_shown(anchors, t, if members { 1 } else { 2 }),
                alive,
            )
        };
    let recent = loaded_texts(&v(&["row 1999", "row 1996"]), &history, false, &|| true);
    check!(
        recent.contains(&s("row 1999")) && recent.contains(&s("row 1996")) && reads.get() < 40,
        "recent anchors are found from the newest rows without reading the whole transcript"
    );
    // The worker picks anchors among recent texts of 8 to 200 characters, so short messages may follow them.
    let old = v(&["row 10", "row 20"]);
    check!(
        classify_by_history(
            &RoomEvidence {
                controls: v(&["대화상대 482명"]),
                participants: None,
                texts: loaded_texts(&old, &history, false, &|| true)
            },
            &old
        ) == Verified,
        "anchors behind many newer rows still verify within the limit"
    );
    let _ = loaded_texts(&old, &history, false, &|| false);
    check!(
        reads.get() < 10,
        "a check already past its limit reads no transcript rows"
    );
    let cut = loaded_texts(&old, &history, false, &|| reads.get() < 50);
    check!(
        !cut.contains(&s("row 10")) && reads.get() <= 60,
        "a read past the check's limit stops"
    );
    let wide = vec![with(
        "AXRow",
        (0..200)
            .map(|i| with("AXCell", vec![text_area(&format!("cell {i}"))]))
            .collect(),
    )];
    let _ = loaded_texts(&old, &wide, false, &|| reads.get() < 50);
    check!(
        reads.get() <= 60,
        "a read stops inside a row once the check's limit passes"
    );
    let empty_current = with("AXScrollArea", vec![with("AXTable", vec![message_row("")])]);
    check!(
        messages(vec![empty_current, legacy_transcript.clone()]).is_empty(),
        "a current transcript still loading its text never falls back to other nodes"
    );
    // A same-participant sibling whose anchor sits deep in its history must still verify, so duplicates stay detected.
    check!(
        classify(
            &room(
                &control,
                Some(pair.clone()),
                loaded_texts(&v(&["row 10"]), &history, true, &|| true)
            ),
            &pair,
            &v(&["row 10"])
        ) == Verified,
        "participant identity reads the whole transcript until an anchor shows"
    );
    // A differently normalized copy of an anchor in a newer row never ends the read early.
    let composed = "\u{D569}\u{C131} \u{CE74}\u{D398}";
    let decomposed_anchor = decomposed(composed);
    let mut respelled = history.clone();
    respelled.extend([composed, "다른 고유 문구"].iter().map(|t| message_row(t)));
    respelled.extend(
        [decomposed_anchor.clone(), decomposed("다른 고유 문구")]
            .iter()
            .map(|t| message_row(t)),
    );
    let respelled_anchors = v(&[composed, "다른 고유 문구"]);
    check!(
        classify_by_history(
            &RoomEvidence {
                controls: v(&["대화상대 482명"]),
                participants: None,
                texts: loaded_texts(&respelled_anchors, &respelled, false, &|| true)
            },
            &respelled_anchors
        ) == Verified
            && classify(
                &room(
                    &control,
                    Some(pair.clone()),
                    loaded_texts(&v(&[composed]), &respelled, true, &|| true)
                ),
                &pair,
                &v(&[composed])
            ) == Verified,
        "early exit and the verdict compare anchors the same way"
    );
    let timed = |identity: Identity, seconds: f64, limit: f64| {
        let clock = Cell::new(0.0f64);
        settle_identity(
            &mut || {
                let r = vec![(1, identity)];
                clock.set(clock.get() + seconds);
                r
            },
            budget::MINIMUM_ROUNDS,
            &mut || clock.get() >= limit,
            &mut || clock.get() < budget::OPEN_WINDOW,
        )
    };
    let unverified = timed(AnchorMissing, 35.0, budget::PREFLIGHT_LIMIT);
    check!(
        unverified.winner.is_none()
            && unverified.rounds == 2
            && identity_resolution(&unverified) == "identity_check_deadline",
        "slow rounds stop at the preflight limit with their own reason instead of running out the worker's wait"
    );
    let past_limit = timed(Verified, 40.0, budget::PREFLIGHT_LIMIT);
    check!(
        past_limit.winner.is_none()
            && identity_resolution(&past_limit) == "identity_check_deadline",
        "a verification finished past the limit fails closed"
    );
    let clock = Cell::new(0.0f64);
    let no_late_round = settle_identity(
        &mut || {
            clock.set(clock.get() + 14.9);
            vec![(1, Verified)]
        },
        budget::MINIMUM_ROUNDS,
        &mut || clock.get() >= budget::RECHECK_LIMIT,
        &mut || {
            clock.set(clock.get() + 0.25);
            clock.get() < budget::RECHECK
        },
    );
    check!(
        no_late_round.winner.is_none()
            && no_late_round.rounds == 1
            && identity_resolution(&no_late_round) == "identity_check_deadline",
        "no confirming round starts past the limit"
    );
    clock.set(0.0);
    let last_wait = settle_identity(
        &mut || {
            clock.set(clock.get() + 4.8);
            vec![(1, AnchorMissing)]
        },
        budget::MINIMUM_ROUNDS,
        &mut || clock.get() >= budget::RECHECK_LIMIT,
        &mut || {
            clock.set(clock.get() + 0.25);
            clock.get() < budget::RECHECK
        },
    );
    check!(
        identity_resolution(&last_wait) == "identity_check_deadline",
        "a limit passed while waiting after the last round keeps its reason"
    );
    let quick = timed(Verified, 7.0, budget::RECHECK_LIMIT);
    check!(
        quick.winner == Some(1) && quick.rounds == 2,
        "slow rounds within the limit still get their confirming round"
    );
    // native_send.py waits 90 s for preflight, 30 s for a text submission and 40 s for a part; each limit leaves margin.
    check!(
        budget::PREFLIGHT_LIMIT <= 60.0 && budget::RECHECK_LIMIT <= 15.0,
        "identity limits end before the worker stops waiting"
    );

    let now = Arc::new(Mutex::new(0.0f64));
    let lines: Arc<Mutex<Vec<Map<String, Value>>>> = Arc::new(Mutex::new(vec![]));
    let dog = {
        let (now, lines) = (now.clone(), lines.clone());
        Watchdog::new(
            Box::new(move || *now.lock().unwrap()),
            Box::new(move |m| lines.lock().unwrap().push(m)),
        )
    };
    let advance = |by: f64| *now.lock().unwrap() += by;
    let take = || std::mem::take(&mut *lines.lock().unwrap());
    dog.arm("preflight", None, budget::PREFLIGHT_LIMIT);
    let miss = search(&[Some("달빛 독서")], room_id);
    dog.observe_search(miss.stats(20));
    dog.respond(obj(
        json!({"submission_attempted": false, "error": miss.failure(true, false).unwrap()}),
    ));
    let got = take();
    check!(
        got.len() == 1
            && got[0]["error"] == json!("no_matching_chat_candidates")
            && got[0]["search_stats"] == json!(miss.stats(20)),
        "failed search reports its counts"
    );
    dog.arm("preflight", None, budget::PREFLIGHT_LIMIT);
    dog.observe_search(only_link.stats(3));
    advance(budget::PREFLIGHT_LIMIT - 1.0);
    dog.check();
    check!(
        lines.lock().unwrap().is_empty(),
        "the watchdog stays silent before the limit"
    );
    advance(1.0);
    dog.check();
    dog.check();
    dog.respond(obj(json!({"ready": true})));
    let got = take();
    check!(
        got.len() == 1
            && got[0]["error"] == json!("identity_check_deadline")
            && got[0]["submission_attempted"] == json!(false)
            && got[0]["identity_check"]["phase"] == json!("preflight")
            && dog.claim().is_err(),
        "a check stuck past its limit gets one not-submitted deadline answer, and the helper can no longer answer or claim"
    );
    check!(
        got[0]["search_stats"] == json!(only_link.stats(3)),
        "deadline keeps the last complete search observation"
    );
    dog.arm("recheck", Some(2), budget::RECHECK_LIMIT);
    check!(dog.claim().is_ok(), "a submission claimed in time proceeds");
    advance(60.0);
    dog.check();
    dog.respond(obj(json!({"submission_attempted": true, "part": 2})));
    let got = take();
    check!(
        got.len() == 1 && got[0]["submission_attempted"] == json!(true),
        "a claimed submission is never answered by the watchdog"
    );
    dog.arm("recheck", Some(3), budget::RECHECK_LIMIT);
    advance(budget::RECHECK_LIMIT);
    dog.check();
    let got = take();
    check!(
        got.len() == 1
            && got[0]["part"] == json!(3)
            && got[0]["submission_attempted"] == json!(false),
        "a recheck past its limit answers for its own part"
    );
    dog.arm("recheck", Some(5), budget::RECHECK_LIMIT);
    advance(budget::RECHECK_LIMIT + 0.05);
    let claimed = dog.claim();
    let got = take();
    check!(
        claimed.is_err() && got.len() == 1 && got[0]["part"] == json!(5),
        "a claim just past the limit fails without waiting for the watchdog"
    );
    dog.arm("preflight", None, budget::PREFLIGHT_LIMIT);
    advance(budget::PREFLIGHT_LIMIT + 0.05);
    dog.respond(obj(json!({"ready": true})));
    let got = take();
    check!(
        got.len() == 1 && got[0]["error"] == json!("identity_check_deadline"),
        "a ready answer just past the limit becomes the deadline answer"
    );
    dog.arm("recheck", Some(4), budget::RECHECK_LIMIT);
    dog.respond(obj(
        json!({"submission_attempted": false, "error": "room_identity_changed", "part": 4}),
    ));
    advance(60.0);
    dog.check();
    let got = take();
    check!(
        got.len() == 1 && got[0]["error"] == json!("room_identity_changed"),
        "an answered phase stays answered"
    );

    check!(
        settle(&[vec![(1, Verified)]], 8).winner == Some(1),
        "warm window verifies"
    );
    check!(
        settle(
            &[
                vec![(1, TranscriptLoading)],
                vec![(1, ParticipantsUnavailable)],
                vec![(1, Verified)]
            ],
            8
        )
        .winner
            == Some(1),
        "cold-loaded window verifies after its content loads"
    );
    check!(
        settle(&[vec![(1, Verified), (2, AnchorMissing)]], 8).winner == Some(1),
        "settled different-room sibling does not block"
    );
    check!(
        settle(
            &[
                vec![(1, Verified), (2, ParticipantsLoading)],
                vec![(1, Verified), (2, TranscriptLoading)],
                vec![(1, Verified), (2, Verified)]
            ],
            8
        )
        .winner
        .is_none(),
        "slower duplicate window is still detected"
    );
    check!(
        settle(
            &[
                vec![(1, Verified), (2, AnchorMissing)],
                vec![(1, AnchorMissing), (2, Verified)],
                vec![(1, Verified), (2, AnchorMissing)]
            ],
            8
        )
        .winner
        .is_none(),
        "windows verified in different rounds stay ambiguous"
    );
    check!(
        settle(&[vec![(1, Verified), (2, TranscriptLoading)]], 8)
            .winner
            .is_none(),
        "unsettled sibling fails closed at the deadline"
    );
    check!(
        settle(&[vec![(1, Verified)], vec![(1, AnchorMissing)]], 8)
            .winner
            .is_none(),
        "one-round verification is not enough"
    );
    check!(
        settle(&[vec![]], 8).winner.is_none(),
        "no candidate window fails"
    );
    // A participant and transcript check can take more than two seconds.
    let slow = |script: &[Vec<(i32, Identity)>], seconds: f64, budget_seconds: f64| {
        let clock = Cell::new(0.0f64);
        let round = Cell::new(0usize);
        settle_identity(
            &mut || {
                let r = script[round.get().min(script.len() - 1)].clone();
                round.set(round.get() + 1);
                clock.set(clock.get() + seconds);
                r
            },
            budget::MINIMUM_ROUNDS,
            &mut || false,
            &mut || clock.get() < budget_seconds,
        )
    };
    let starved = slow(&[vec![(1, Verified)]], 2.1, 2.0);
    check!(
        starved.winner == Some(1)
            && starved.rounds == 2
            && identity_resolution(&starved) == "verified",
        "a recheck whose first round outlasts the old budget still verifies the same window"
    );
    let slowest = slow(&[vec![(1, Verified)]], 25.0, budget::RECHECK);
    check!(
        slowest.winner == Some(1) && slowest.rounds == 2,
        "a round slower than the whole budget still gets its confirming round"
    );
    let late = slow(&[vec![], vec![], vec![(1, Verified)]], 3.0, 0.0);
    check!(
        late.winner == Some(1) && late.rounds == 4,
        "a window first verified in the last guaranteed round gets one confirming round"
    );
    let changed = slow(
        &[vec![(1, Verified)], vec![(1, ParticipantMismatch)]],
        3.0,
        0.0,
    );
    check!(
        changed.winner.is_none()
            && changed.rounds == budget::MINIMUM_ROUNDS
            && identity_resolution(&changed) == "identity_unstable",
        "a window that stops verifying fails closed as unstable, not as a conflict"
    );
    let flapping = slow(&[vec![(1, Verified)], vec![(1, AnchorMissing)]], 3.0, 0.0);
    check!(
        flapping.winner.is_none() && flapping.rounds <= budget::MINIMUM_ROUNDS + 1,
        "a flapping window never loops past the forced rounds"
    );
    let two_windows = slow(&[vec![(1, Verified), (2, Verified)]], 3.0, 0.0);
    check!(
        two_windows.winner.is_none()
            && two_windows.rounds == 1
            && identity_resolution(&two_windows) == "multiple_verified_windows",
        "two verified windows stop at once"
    );
    let different_room = slow(&[vec![(1, AnchorMissing)]], 3.0, 0.0);
    check!(
        different_room.winner.is_none()
            && different_room.rounds == budget::MINIMUM_ROUNDS
            && identity_resolution(&different_room) == "identity_conflict",
        "a different-room window fails closed after the minimum rounds"
    );
    check!(
        identity_resolution(&slow(&[vec![(1, TranscriptLoading)]], 3.0, 0.0))
            == "identity_loading_timeout",
        "still-loading windows report a loading timeout"
    );
    check!(
        identity_resolution(&slow(&[vec![]], 3.0, 0.0)) == "no_candidate_windows",
        "no window reports no candidates"
    );
    check!(
        budget::OPEN_WINDOW >= 10.0
            && budget::RECHECK >= 10.0
            && budget::OPENED_CHAT >= 20.0
            && budget::MINIMUM_ROUNDS >= 3,
        "identity budgets stay generous"
    );
    let self_ready = classify_self_chat(false, 1, 1);
    let self_loading = classify_self_chat(false, 0, 0);
    let other_room = classify_self_chat(true, 1, 1);
    check!(
        self_ready == Verified && self_loading == SelfChatLoading && other_room == CountMismatch,
        "self-chat chrome is distinct from loading windows and rooms with participants"
    );
    check!(
        classify_self_chat(false, 2, 1) == SelfChatLoading,
        "ambiguous self-chat composer cannot verify"
    );
    check!(
        settle(&[vec![], vec![(1, self_loading)], vec![(1, self_ready)]], 8).winner == Some(1),
        "self chat can open after the first sample"
    );
    check!(
        settle(&[vec![(1, self_ready), (2, other_room)]], 8).winner == Some(1),
        "same-title room with participant controls is not self chat"
    );
    check!(
        settle(&[vec![(1, self_ready), (2, self_ready)]], 8)
            .winner
            .is_none(),
        "two self-like windows fail closed"
    );
    check!(
        settle(&[vec![(1, self_ready), (2, self_loading)]], 8)
            .winner
            .is_none(),
        "unsettled same-title window blocks self chat"
    );
    let own_action = (s("AXMenuItem"), s("나와의 채팅"));
    let other_actions = vec![
        (s("AXMenuItem"), s("채팅하기")),
        (s("AXStaticText"), s("나와의 채팅")),
    ];
    let action_role = |a: &(String, String)| a.0.clone();
    let action_title = |a: &(String, String)| a.1.clone();
    check!(
        self_chat_menu_items(&other_actions, &action_role, &action_title).is_empty(),
        "other chat actions must not be selected"
    );
    let mut with_own = other_actions.clone();
    with_own.push(own_action.clone());
    check!(
        self_chat_menu_items(&with_own, &action_role, &action_title).len() == 1,
        "exact self-chat action is selected"
    );
    check!(
        self_chat_menu_items(
            &[own_action.clone(), own_action],
            &action_role,
            &action_title
        )
        .len()
            == 2,
        "duplicate actions remain distinguishable"
    );
    let button_poll = Cell::new(0usize);
    let script = [vec![1], vec![], vec![2, 3], vec![2]];
    let replacement = wait_for_send_button(
        &mut || {
            let r = script[button_poll.get().min(3)].clone();
            button_poll.set(button_poll.get() + 1);
            Ok(r)
        },
        &|_| true,
        &|b| *b != 1,
        &mut || button_poll.get() < 4,
    );
    check!(
        replacement == Ok(2),
        "submit only to the fresh, uniquely enabled send button"
    );
    let duplicate =
        wait_for_send_button(&mut || Ok(vec![1, 2]), &|_| true, &|_| true, &mut || false);
    check!(duplicate.is_err(), "ambiguous send controls cannot submit");
    let disabled = wait_for_send_button(&mut || Ok(vec![1]), &|_| true, &|_| false, &mut || false);
    check!(
        disabled.is_err(),
        "a button that never becomes enabled cannot submit"
    );
    let ready = lookup(Some(0.0), None, 0.0);
    check!(
        ready.window == Some(7)
            && ready.reopens == 0
            && ready.waits.is_empty()
            && ready.show_friends.is_empty(),
        "a visible main window returns without reopening, waiting or using the menu"
    );
    let unlocked = lookup(Some(4.0), None, 0.0);
    check!(
        unlocked.window == Some(7) && unlocked.clock < 4.2,
        "a main window that appears 4s after activation is found"
    );
    check!(
        unlocked.reopens == 1 && unlocked.waits.iter().all(|w| *w > 0.0 && *w <= 0.1),
        "the delayed lookup reopens once and re-queries every 100ms"
    );
    check!(
        unlocked.show_friends.is_empty(),
        "a main window recovered by reopening never presses Window > Friends"
    );
    let menu_only = lookup(None, Some(0.5), 0.0);
    check!(
        menu_only.window == Some(7) && menu_only.reopens == 1,
        "a main window that only Window > Friends restores is found after the reopen"
    );
    check!(
        menu_only.show_friends.len() == 1
            && menu_only.show_friends[0] >= 5.0
            && menu_only.show_friends[0] < 5.2
            && menu_only.clock < 5.8,
        "Window > Friends is pressed once at 5s and the normal lookup then finds the window"
    );
    let absent = lookup(None, None, 0.0);
    check!(
        absent.error.as_deref() == Some("kakaotalk_main_window_unavailable") && absent.clock == 8.0,
        "an absent main window fails with the same code at the 8s deadline"
    );
    check!(
        absent.reopens == 1
            && absent.finds == absent.waits.len() + 2
            && absent.finds < 90
            && absent.waits.iter().all(|w| *w > 0.0 && *w <= 0.1),
        "an absent main window neither busy-loops nor reopens repeatedly"
    );
    check!(
        absent.show_friends.len() == 1,
        "an absent main window presses Window > Friends at most once"
    );
    let slow_reopen = lookup(None, None, 8.0);
    check!(
        slow_reopen.error.as_deref() == Some("kakaotalk_main_window_unavailable")
            && slow_reopen.show_friends.is_empty(),
        "Window > Friends is not pressed after the lookup deadline"
    );
    let siblings = vec![item("채팅"), item("최소화"), item("친구")];
    check!(
        friends_item(&menu_bar(vec![
            ("파일", vec![item("친구")]),
            ("창", siblings)
        ]))
        .as_deref()
            == Some("친구"),
        "the Korean Window > Friends item is selected"
    );
    check!(
        friends_item(&menu_bar(vec![(
            "Window",
            vec![item("Chats"), item("Friends")]
        )]))
        .as_deref()
            == Some("Friends"),
        "the English Window > Friends item is selected"
    );
    check!(
        friends_item(&menu_bar(vec![("ウィンドウ", vec![item("カカとも")])])).as_deref()
            == Some("カカとも"),
        "the Japanese Window > Friends item is selected"
    );
    check!(
        friends_item(&menu_bar(vec![("창", vec![item("친구"), item("친구")])])).is_none(),
        "duplicate Friends items are not pressed"
    );
    check!(
        friends_item(&menu_bar(vec![
            ("창", vec![item("친구")]),
            ("Window", vec![item("Friends")])
        ]))
        .is_none(),
        "Friends items in two Window menus are not pressed"
    );
    check!(
        friends_item(&menu_bar(vec![("Window", vec![item("친구")])])).is_none(),
        "titles from different locales do not pair"
    );
    let misplaced = {
        let mut wrong_role = node("AXMenuItem", "창");
        let mut menu = node("AXMenu", "");
        menu.children = vec![item("친구")];
        wrong_role.children = vec![menu];
        let mut wrong_container = node("AXMenuBarItem", "창");
        let mut group = node("AXGroup", "");
        group.children = vec![item("친구")];
        wrong_container.children = vec![group];
        let mut bar = node("AXMenuBar", "");
        bar.children = vec![wrong_role, wrong_container];
        bar
    };
    check!(
        friends_item(&misplaced).is_none(),
        "a Friends item outside the AXMenuBarItem > AXMenu path is not pressed"
    );
    let mut disabled_item = item("친구");
    disabled_item.enabled = false;
    check!(
        friends_item(&menu_bar(vec![("창", vec![disabled_item])])).is_none(),
        "a disabled Friends item is not pressed"
    );
    let mut no_press = item("친구");
    no_press.press = false;
    check!(
        friends_item(&menu_bar(vec![("창", vec![no_press])])).is_none(),
        "a Friends item without AXPress is not pressed"
    );
    let mut disabled_menu = menu_bar(vec![("창", vec![item("친구")])]);
    disabled_menu.children[0].enabled = false;
    check!(
        friends_item(&disabled_menu).is_none(),
        "a Friends item under a disabled Window menu is not pressed"
    );
    check!(
        friends_item(&menu_bar(vec![("창", vec![node("AXButton", "친구")])])).is_none(),
        "a Friends control that is not a menu item is not pressed"
    );
    check!(
        friends_item(&menu_bar(vec![("창", vec![item("채팅")])])).is_none(),
        "a Window menu without Friends presses nothing"
    );
    check!(
        paste_title(&menu_bar(vec![(
            "편집",
            vec![item("실행 취소"), item("붙여넣기")]
        )]))
        .as_deref()
            == Some("붙여넣기"),
        "the Korean Edit > Paste item is selected"
    );
    check!(
        paste_title(&menu_bar(vec![("Edit", vec![item("Paste")])])).as_deref() == Some("Paste"),
        "the English Edit > Paste item is selected"
    );
    check!(
        paste_title(&menu_bar(vec![
            ("편집", vec![item("붙여넣기")]),
            ("Edit", vec![item("Paste")])
        ]))
        .is_none(),
        "Paste items in two Edit menus are not pressed"
    );
    check!(
        paste_title(&menu_bar(vec![("창", vec![item("붙여넣기")])])).is_none(),
        "a Paste item outside the Edit menu is not pressed"
    );
    let sheet_texts = v(&["파일 전송", "report.pdf", "177.0bytes"]);
    let report = v(&["report.pdf"]);
    check!(
        file_sheet_problem(&sheet_texts, &v(&["취소", "1개 전송"]), 0, &report).is_none(),
        "a file sheet listing the expected file and count can be sent"
    );
    check!(
        file_sheet_problem(
            &[format!("{}.png", decomposed("사진"))],
            &v(&["취소", "1개 전송"]),
            0,
            &v(&["사진.png"])
        )
        .is_none(),
        "filenames compare in canonical form"
    );
    check!(
        file_sheet_problem(&sheet_texts, &v(&["취소", "2개 전송"]), 0, &report)
            == Some("attachment_sheet_count_mismatch"),
        "a sheet with another file count is cancelled"
    );
    check!(
        file_sheet_problem(
            &v(&["클립보드 이미지 전송"]),
            &v(&["취소", "전송"]),
            1,
            &report
        ) == Some("attachment_sheet_unexpected_caption"),
        "the clipboard-image sheet is never used"
    );
    check!(
        file_sheet_problem(
            &v(&["파일 전송", "other.pdf"]),
            &v(&["취소", "1개 전송"]),
            0,
            &report
        ) == Some("attachment_sheet_filename_mismatch"),
        "a sheet listing another file is cancelled"
    );
    check!(
        file_sheet_problem(
            &v(&["report.pdf", "report.pdf"]),
            &v(&["취소", "1개 전송"]),
            0,
            &report
        ) == Some("attachment_sheet_filename_mismatch"),
        "a file listed twice is ambiguous"
    );
    check!(
        file_sheet_problem(&sheet_texts, &v(&["1개 전송"]), 0, &report)
            == Some("attachment_sheet_cancel_unavailable"),
        "a sheet that cannot be cancelled is not used"
    );
    check!(
        file_sheet_problem(
            &sheet_texts,
            &v(&["취소", "1개 전송", "1개 전송"]),
            0,
            &report
        ) == Some("attachment_sheet_count_mismatch"),
        "two send buttons are ambiguous"
    );
    let photo_names = v(&["a.jpg", "b.jpg", "c.png"]);
    let mut photo_sheet = v(&["파일 전송"]);
    photo_sheet.extend(photo_names.clone());
    check!(
        file_sheet_problem(&photo_sheet, &v(&["취소", "3개 전송"]), 0, &photo_names).is_none(),
        "a bundled sheet listing every photo once offers its N개 전송 button"
    );
    check!(
        file_sheet_problem(&photo_sheet, &v(&["취소", "2개 전송"]), 0, &photo_names)
            == Some("attachment_sheet_count_mismatch"),
        "a bundled sheet with a short count is cancelled"
    );
    check!(
        file_sheet_problem(
            &v(&["파일 전송", "a.jpg", "b.jpg"]),
            &v(&["취소", "3개 전송"]),
            0,
            &photo_names
        ) == Some("attachment_sheet_filename_mismatch"),
        "a bundled sheet missing a photo is cancelled"
    );
    check!(
        valid_attachment_parts(&[vec![0, 1], vec![2], vec![3]], 4)
            && valid_attachment_parts(&[], 0),
        "attachment parts cover every attachment once in order"
    );
    check!(
        !valid_attachment_parts(&[vec![1, 0]], 2)
            && !valid_attachment_parts(&[vec![0], vec![], vec![1]], 2)
            && !valid_attachment_parts(&[vec![0]], 2)
            && !valid_attachment_parts(&[vec![0, 1], vec![1]], 2)
            && !valid_attachment_parts(&[], 1),
        "reordered, empty, missing or repeated attachment parts are rejected"
    );
    check!(
        is_upload_close_prompt(
            &v(&[
                "채팅방을 닫으시겠습니까?",
                "채팅방을 닫으면 파일 다운로드와 업로드가 취소됩니다."
            ]),
            &v(&["취소", "확인"])
        ),
        "the upload-cancel close prompt is recognised"
    );
    check!(
        !is_upload_close_prompt(&v(&["채팅방을 닫으시겠습니까?"]), &v(&["확인"]))
            && !is_upload_close_prompt(&v(&["파일 전송"]), &v(&["취소", "확인"])),
        "a prompt without its cancel button, or another sheet, is not treated as the close prompt"
    );
    pasteboard_checks()?;
    check!(
        matches_candidate_title("C, A, B", "A, B, C", Some(&v(&["A", "B", "C"])), None),
        "precondition: reordered member title"
    );
    check!(
        !matches_candidate_title("A, B, D", "A, B, C", Some(&v(&["A", "B", "C"])), None),
        "precondition: other member title"
    );
    check!(
        !matches_candidate_title("A, B", "A, B, C", Some(&v(&["A", "B", "C"])), None),
        "precondition: short member title"
    );
    check!(
        !matches_candidate_title("A, B, C", "A, B, C", Some(&v(&["A, B", "C"])), None),
        "precondition: member containing the separator"
    );
    check!(
        !matches_candidate_title("C, A, B", "A, B, C", None, None),
        "precondition: single-title request is exact"
    );
    check!(
        matches_room_identity(
            &pair,
            &v(&["wife", "me"]),
            &v(&["room-A-only"]),
            &v(&["room-A-only"])
        ),
        "precondition: room identity matches"
    );
    check!(
        !matches_room_identity(&pair, &pair, &v(&["room-A-only"]), &v(&["room-B-only"])),
        "precondition: wrong anchor"
    );
    check!(
        !matches_room_identity(
            &pair,
            &pair,
            &v(&["room-A café"]),
            &v(&["room-A cafe\u{301}"])
        ),
        "canonically equivalent text from another room is not the cached message"
    );
    check!(
        !matches_room_identity(
            &pair,
            &v(&["me", "other"]),
            &v(&["room-A-only"]),
            &v(&["room-A-only"])
        ),
        "precondition: participant mismatch"
    );
    check!(
        matches_room_identity(&v(&["me"]), &v(&["me"]), &[], &[]),
        "precondition: self room"
    );
    Ok(v(&[
        "Chat search: exact open-link aliases, duplicates, failure reasons and numeric diagnostics passed",
        "Room identity: duplicate titles, identical participants, wrong room anchors, participant mismatch, cold-load and slow-round settling passed",
        "Send button: delayed activation, replacement, ambiguity and timeout passed",
        "Main window: immediate, delayed after unlock, Window > Friends fallback, ambiguous menu and absent-at-deadline lookup passed",
        "Attachments: Edit > Paste lookup, single and bundled file sheet verification, part grouping, multi-URL pasteboard order and restore passed",
    ]))
}

/// The pasteboard checks run on a private pasteboard named for this run, released afterwards; the user's clipboard
/// (the general pasteboard) is never read or written.
fn pasteboard_checks() -> Result<(), String> {
    let unique = format!(
        "kakaotalk-mcp-self-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let board = Pasteboard::named(&unique);
    let result = (|| {
        const STRING: &str = "public.utf8-plain-text";
        const FILE_URL: &str = "public.file-url";
        let custom = "com.example.kakaotalk-mcp.self-test";
        board.clear();
        let first = vec![
            (s(STRING), b"user clipboard".to_vec()),
            (s(custom), vec![0, 1, 2]),
        ];
        let second = vec![(s(STRING), b"second item".to_vec())];
        check!(
            board.write_items(&[first, second]),
            "self-test pasteboard is writable"
        );
        let saved = backup_pasteboard(&board);
        board.clear();
        let _ = board.write_file_urls(&[s("/tmp/kakaotalk-mcp-self-test.txt")]);
        check!(
            restore_pasteboard(&board, &saved),
            "pasteboard restore writes the saved items"
        );
        let items = board.items();
        let data = |i: usize, kind: &str| {
            items
                .get(i)
                .and_then(|item| item.iter().find(|(k, _)| k == kind).map(|(_, d)| d.clone()))
        };
        check!(
            items.len() == 2
                && data(0, STRING).as_deref() == Some(b"user clipboard".as_slice())
                && data(0, custom) == Some(vec![0, 1, 2])
                && data(1, STRING).as_deref() == Some(b"second item".as_slice())
                && !items[0].iter().any(|(k, _)| k == FILE_URL),
            "pasteboard restore keeps every item and type and drops the pasted file URL"
        );
        board.clear();
        check!(
            restore_pasteboard(&board, &backup_pasteboard(&board)) && board.items().is_empty(),
            "an empty pasteboard restores empty"
        );
        let bundle = v(&[
            "/tmp/kakaotalk-mcp-self-test-2.jpg",
            "/tmp/kakaotalk-mcp-self-test-1.jpg",
            "/tmp/kakaotalk-mcp 사진 3.png",
        ]);
        check!(
            write_file_urls(&board, &bundle) && board.items().len() == 3,
            "several file URLs are written as one item each"
        );
        let read = board.read_file_urls();
        check!(
            read.len() == bundle.len() && read.iter().zip(&bundle).all(|(a, b)| ceq(a, b)),
            "several file URLs read back in paste order"
        );
        check!(
            write_file_urls(&board, &bundle[..1]) && board.items().len() == 1,
            "a later single-file write replaces the bundle"
        );
        Ok(())
    })();
    board.release_globally();
    result
}
