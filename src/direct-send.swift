// Accessibility approach informed by channprj/kmsg (MIT); no kmsg source copied.
import AppKit
import ApplicationServices

func attr(_ node: AXUIElement, _ name: String) -> AnyObject? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(node, name as CFString, &value) == .success else { return nil }
    return value
}
func string(_ node: AXUIElement, _ name: String) -> String { attr(node, name) as? String ?? "" }
func children(_ node: AXUIElement) -> [AXUIElement] { attr(node, "AXChildren") as? [AXUIElement] ?? [] }
func descendants(_ node: AXUIElement, _ depth: Int = 0) -> [AXUIElement] {
    guard depth < 12 else { return [] }
    return [node] + children(node).flatMap { descendants($0, depth + 1) }
}
// Anchors match only byte for byte, so a differently normalized copy never counts as room evidence.
func shows(_ texts: [String], _ anchor: String) -> Bool { texts.contains { $0.utf8.elementsEqual(anchor.utf8) } }
// History identity needs two distinct anchors; participant identity needs any one.
func anchorsShown(_ anchors: [String], in texts: [String], needed: Int) -> Bool { Set(anchors.filter { shows(texts, $0) }).count >= needed }
// The transcript is read from its newest row, one cell at a time, and stops once `enough` holds or when the check's
// limit passes (`alive`). Each cell costs several AX reads, and a large room can hold thousands of loaded rows.
func transcriptTexts<Node>(_ window: Node, children: (Node) -> [Node], role: (Node) -> String,
                           identifier: (Node) -> String, value: (Node) -> String,
                           enough: ([String]) -> Bool = { _ in false }, alive: () -> Bool = { true }) -> [String] {
    let controls = children(window)
    let tables = controls.filter { role($0) == "AXScrollArea" }.flatMap(children).filter { role($0) == "AXTable" }
    var messages: [String] = []
    var current = false
    rows: for row in tables.flatMap(children).reversed() {
        guard alive() else { break }
        guard role(row) == "AXRow" else { continue }
        for cell in children(row) {
            guard alive() else { break rows }
            guard role(cell) == "AXCell" else { continue }
            let areas = children(cell).filter { role($0) == "AXTextArea" }
            current = current || !areas.isEmpty
            messages += areas.map(value).filter { !$0.isEmpty }
        }
        if enough(messages) { break }
    }
    // The current layout answers alone, even while its message text is still empty.
    if current { return messages }

    func legacyMessages(_ node: Node, depth: Int = 0) -> [String] {
        guard depth < 12, alive() else { return [] }
        if role(node) == "AXTextArea" { return [value(node)].filter { !$0.isEmpty } }
        return children(node).flatMap { legacyMessages($0, depth: depth + 1) }
    }
    return controls.filter { identifier($0) == "_NS:29" }.flatMap { legacyMessages($0) }
}
func require(_ condition: Bool, _ code: String) throws {
    if !condition { throw NSError(domain: code, code: 1) }
}
func supportsPress(_ node: AXUIElement) -> Bool {
    var names: CFArray?
    return AXUIElementCopyActionNames(node, &names) == .success && (names as? [String] ?? []).contains(kAXPressAction as String)
}
enum InputObservation: String {
    case unreadable, empty, unchanged, changed
}
func observeInput(_ value: String?, _ expected: String) -> InputObservation {
    guard let value else { return .unreadable }
    if value.isEmpty { return .empty }
    return value == expected ? .unchanged : .changed
}
func output(_ value: [String: Any]) {
    let data = try! JSONSerialization.data(withJSONObject: value)
    print(String(data: data, encoding: .utf8)!)
    fflush(stdout)
}
// Answers the worker within each phase's limit, however long an AX call blocks. A phase (preflight, then each
// submission) gets one response line: the helper's own, or the watchdog's identity_check_deadline once the limit
// passes. The helper claims a submission phase before touching the composer or pasteboard; a claimed phase is never
// answered by the watchdog, so its deadline line always means nothing was sent.
final class Watchdog {
    private let lock = NSLock()
    private var deadline: Date?
    private var phase = ""
    private var part: Int?
    private var claimed = false
    private var answered = false
    private var searchStats: [String: Int]?
    let clock: () -> Date
    init(clock: @escaping () -> Date = Date.init, write: @escaping ([String: Any]) -> Void = output) {
        self.clock = clock
        self.write = write
    }
    private let write: ([String: Any]) -> Void
    func arm(_ phase: String, part: Int? = nil, seconds: TimeInterval) {
        lock.lock(); defer { lock.unlock() }
        (deadline, self.phase, self.part, claimed, answered) = (clock().addingTimeInterval(seconds), phase, part, false, false)
        searchStats = nil
    }
    func observeSearch(_ stats: [String: Int]) {
        lock.lock(); defer { lock.unlock() }
        searchStats = stats
    }
    // Each entry point answers a passed limit itself, so neither waits for the watchdog thread's next tick.
    func claim() throws {
        lock.lock(); defer { lock.unlock() }
        expireLocked()
        if answered { throw NSError(domain: "identity_check_deadline", code: 1) }
        claimed = true
    }
    func respond(_ value: [String: Any]) {
        lock.lock(); defer { lock.unlock() }
        expireLocked()
        guard !answered else { return }
        answerLocked(value)
    }
    private func answerLocked(_ value: [String: Any]) {
        answered = true
        var response = value
        response["search_stats"] = searchStats
        write(response)
    }
    func check() {
        lock.lock(); defer { lock.unlock() }
        expireLocked()
    }
    private func expireLocked() {
        guard let deadline, !claimed, !answered, clock() >= deadline else { return }
        answerLocked(["submission_attempted": false, "error": "identity_check_deadline",
               "identity_check": ["phase": phase, "resolution": "identity_check_deadline"]].merging(part.map { ["part": $0] } ?? [:]) { _, new in new })
    }
    func start() { Thread.detachNewThread { while true { self.check(); Thread.sleep(forTimeInterval: 0.1) } } }
}
func matchesRoomIdentity(_ members: [String], _ observed: [String], _ anchors: [String], _ texts: [String]) -> Bool {
    guard members.sorted() == observed.sorted() else { return false }
    return anchors.isEmpty || anchorsShown(anchors, in: texts, needed: 1)
}
func matchesCandidateTitle(_ observed: String, _ title: String, _ members: [String]?, linkTitle: String? = nil) -> Bool {
    guard let members else { return observed == title || observed == linkTitle }
    return !members.isEmpty && members.allSatisfy { !$0.contains(", ") } && observed.components(separatedBy: ", ").sorted() == members.sorted()
}
func isOpenHistoryRoom(_ roomID: String?) -> Bool {
    guard let roomID, isRoomID(roomID), let link = roomID.split(separator: ":").last,
          let linkID = Int64(link) else { return false }
    return linkID > 0
}
func matchesSearchRow(_ value: String, openChat: Bool, accepts: (String) -> Bool) -> Bool {
    // KakaoTalk decorates the search cell, not the window title.
    if accepts(value) { return true }
    let prefix = "오픈채팅, "
    return openChat && value.hasPrefix(prefix) && accepts(String(value.dropFirst(prefix.count)))
}
func validatedLinkTitle(_ value: Any?, primary: String, historyRoomID: String?) throws -> String? {
    guard let value else { return nil }
    guard let alias = value as? String, !alias.isEmpty, alias != primary,
          alias == alias.trimmingCharacters(in: .whitespacesAndNewlines),
          isOpenHistoryRoom(historyRoomID) else { throw NSError(domain: "invalid_room_identity_request", code: 1) }
    return alias
}
struct ChatSearch<Node> {
    let tables: Int
    let rows: Int
    private(set) var titledRows = 0
    private(set) var matches: [(row: Node, title: String)] = []

    init(_ controls: [Node], children: (Node) -> [Node], role: (Node) -> String, identifier: (Node) -> String,
         value: (Node) -> String, accepts: (String) -> Bool) {
        let lists = controls.filter { role($0) == "AXScrollArea" }.flatMap(children).filter { role($0) == "AXTable" }
        let results = lists.flatMap(children).filter { role($0) == "AXRow" }
        tables = lists.count
        rows = results.count
        for row in results {
            let titles = children(row).flatMap(children).filter { identifier($0) == "_NS:40" }.map(value).filter { !$0.isEmpty }
            if !titles.isEmpty { titledRows += 1 }
            if let title = titles.first(where: accepts) { matches.append((row, title)) }
        }
    }

    func failure(history: Bool, polling: Bool = false) -> String? {
        // A duplicate observed even once is terminal. Empty or incomplete results may still load.
        if history && matches.count > 1 { return Identity.duplicateTitle.rawValue }
        if polling { return nil }
        if tables == 0 { return "chat_search_structure_missing" }
        if rows == 0 { return "chat_search_timeout" }
        if titledRows == 0 { return "chat_search_title_missing" }
        if matches.isEmpty { return "no_matching_chat_candidates" }
        return matches.count > 10 ? "too_many_chat_candidates" : nil
    }

    func stats(polls: Int) -> [String: Int] {
        ["polls": polls, "tables": tables, "rows": rows, "titled_rows": titledRows, "matches": matches.count]
            .mapValues { min($0, 10000) }
    }
}
struct RoomEvidence {
    var controls: [String]
    var participants: [String]?
    var texts: [String]
}
enum Identity: String {
    case verified
    case controlMissing = "participant_control_missing", controlAmbiguous = "participant_control_ambiguous"
    case participantsUnavailable = "participant_list_unavailable", participantsLoading = "participant_list_loading"
    case transcriptLoading = "transcript_loading"
    case selfChatLoading = "self_chat_window_loading"
    case countMismatch = "participant_count_mismatch", participantMismatch = "participant_mismatch", anchorMissing = "anchor_missing"
    case duplicateTitle = "duplicate_title_window"
    var pending: Bool { [.controlMissing, .controlAmbiguous, .participantsUnavailable, .participantsLoading, .transcriptLoading, .selfChatLoading].contains(self) }
}
func classifySelfChat(hasParticipantControl: Bool, composerCount: Int, sendButtonCount: Int) -> Identity {
    if hasParticipantControl { return .countMismatch }
    return composerCount == 1 && sendButtonCount == 1 ? .verified : .selfChatLoading
}
func selfChatMenuItems<T>(_ items: [T], role: (T) -> String, title: (T) -> String) -> [T] {
    items.filter { role($0) == "AXMenuItem" && title($0) == "나와의 채팅" }
}
func classify(_ room: RoomEvidence, _ members: [String], _ anchors: [String]) -> Identity {
    guard !room.controls.isEmpty else { return .controlMissing }
    guard room.controls.contains("대화상대 \(members.count)명") else { return .countMismatch }
    guard room.controls.count == 1 else { return .controlAmbiguous }
    guard let names = room.participants else { return .participantsUnavailable }
    guard names.count == members.count else { return .participantsLoading }
    guard names.sorted() == members.sorted() else { return .participantMismatch }
    guard anchors.isEmpty || !room.texts.isEmpty else { return .transcriptLoading }
    return matchesRoomIdentity(members, names, anchors, room.texts) ? .verified : .anchorMissing
}
func isRoomID(_ value: String) -> Bool {
    let parts = value.split(separator: ":", omittingEmptySubsequences: false)
    return parts.count == 2 && parts.allSatisfy { part in
        !part.isEmpty && part.count <= 19 && part.unicodeScalars.allSatisfy { (48...57).contains($0.value) } && Int64(part) != nil
    }
}
func participantCount(_ title: String) -> Int? {
    guard title.hasPrefix("대화상대 "), title.hasSuffix("명") else { return nil }
    let digits = title.dropFirst(5).dropLast()
    guard digits.first.map({ $0 != "0" }) == true, digits.count <= 6, digits.allSatisfy({ ("0"..."9").contains($0) }) else { return nil }
    return Int(digits)
}
// Rooms too large to list are matched by room-exclusive history in the loaded transcript: at least two texts no
// other cached chat holds. The participant button only shows a group window (three or more); its count changes as
// members join and leave, so it is never compared with the cache.
func classifyByHistory(_ room: RoomEvidence, _ anchors: [String]) -> Identity {
    guard !room.controls.isEmpty else { return .controlMissing }
    guard room.controls.count == 1, let count = participantCount(room.controls[0]) else { return .controlAmbiguous }
    guard count > 2 else { return .countMismatch }
    guard anchors.count >= 2 else { return .anchorMissing }
    guard !room.texts.isEmpty else { return .transcriptLoading }
    return anchorsShown(anchors, in: room.texts, needed: 2) ? .verified : .anchorMissing
}
// The cache holds one room with this title, so a second window with it means the app shows a room the cache does
// not know; no window can be verified by history then.
func historyCandidates<W>(_ windows: [W], classify: (W) -> Identity) -> [(W, Identity)] {
    windows.count > 1 ? windows.map { ($0, .duplicateTitle) } : windows.map { ($0, classify($0)) }
}
struct Settlement<W: Equatable> {
    var winner: W?
    var verified: Int
    var rounds: Int
    var last: [Identity]
    var expired = false
}
// Wall-clock budgets for room identity checks. One probe round can take 2 s or more (participant popover and
// transcript read per candidate window), so a budget only bounds extra rounds; it never cuts the rounds stability needs.
enum IdentityBudget {
    static let openWindow: TimeInterval = 10    // a candidate window that was already open
    static let openedChat: TimeInterval = 20    // after opening the chat from search or the self-chat profile menu
    static let recheck: TimeInterval = 10       // re-verification after submit authorization, before each submission
    static let minimumRounds = 3
    // Hard limits from the helper's start and from each recheck. native_send.py waits 90 s for preflight, 30 s for a
    // text submission and 40 s for a part, so a slow check reports identity_check_deadline before the worker gives up.
    static let preflightLimit: TimeInterval = 60
    static let recheckLimit: TimeInterval = 15
}
// A cold-opened room can show its window before participants and transcript load. Accept one window only after
// two consecutive rounds with every sibling settled; a window verified in any round stays counted as a duplicate.
// The check gives up only after minimumRounds rounds, and never right after a round that newly verified a sole
// window, so a slow round cannot starve the confirming round. Two verified windows still stop at once.
func settleIdentity<W: Equatable>(_ probe: () -> [(W, Identity)], minimumRounds: Int = IdentityBudget.minimumRounds,
                                  expired: () -> Bool = { false }, retry: () -> Bool) -> Settlement<W> {
    var verified: [W] = []
    var previous: W?
    var rounds = 0
    var last: [Identity] = []
    while true {
        // No round starts past the hard limit, and evidence from a round that ended past it is too late; fail closed.
        if expired() { return Settlement(winner: nil, verified: verified.count, rounds: rounds, last: last, expired: true) }
        let round = probe()
        last = round.map(\.1)
        rounds += 1
        for (window, identity) in round where identity == .verified && !verified.contains(window) { verified.append(window) }
        let sole = verified.count == 1 && round.allSatisfy({ !$0.1.pending }) && round.filter({ $0.1 == .verified }).count == 1 ? verified[0] : nil
        let stable = sole != nil && sole == previous
        let settled = { Settlement(winner: stable ? sole : nil, verified: verified.count, rounds: rounds, last: round.map(\.1)) }
        if expired() && verified.count <= 1 && !round.contains(where: { $0.1 == .duplicateTitle }) {
            return Settlement(winner: nil, verified: verified.count, rounds: rounds, last: round.map(\.1), expired: true)
        }
        if stable || verified.count > 1 || round.contains(where: { $0.1 == .duplicateTitle }) {
            return Settlement(winner: stable && !round.contains(where: { $0.1 == .duplicateTitle }) ? sole : nil,
                              verified: verified.count, rounds: rounds, last: round.map(\.1))
        }
        let confirming = sole != nil
        if !retry() && rounds >= minimumRounds && !confirming {
            return expired() ? Settlement(winner: nil, verified: verified.count, rounds: rounds, last: last, expired: true) : settled()
        }
        previous = sole
    }
}
func identityResolution<W>(_ settlement: Settlement<W>) -> String {
    if settlement.winner != nil { return "verified" }
    if settlement.verified > 1 { return "multiple_verified_windows" }
    if settlement.last.contains(.duplicateTitle) { return "duplicate_title_window" }
    if settlement.expired { return "identity_check_deadline" }
    if settlement.last.isEmpty { return "no_candidate_windows" }
    if settlement.last.contains(where: { $0.pending }) { return "identity_loading_timeout" }
    // One window verified but did not verify again in the next round.
    return settlement.verified == 1 ? "identity_unstable" : "identity_conflict"
}
func waitForSendButton<Button>(_ buttons: () throws -> [Button], supportsPress: (Button) -> Bool,
                               isEnabled: (Button) -> Bool, retry: () -> Bool) throws -> Button {
    var error: String
    repeat {
        let current = try buttons()
        if current.count != 1 {
            error = "send_button_unavailable"
        } else if !supportsPress(current[0]) {
            error = "send_button_press_unsupported"
        } else if !isEnabled(current[0]) {
            error = "send_button_disabled"
        } else {
            return current[0]
        }
    } while retry()
    throw NSError(domain: error, code: 1)
}
// After a screen unlock, KakaoTalk can expose its main window seconds after activation, or not at all until its
// Window > Friends menu item is pressed.
func awaitMainWindow<Window>(_ find: () -> Window?, reopen: () throws -> Void, showFriends: () -> Void,
                             now: () -> TimeInterval, wait: (TimeInterval) -> Void) throws -> Window {
    let start = now()
    let deadline = start + 8
    let recoveryTime = start + 5
    if let window = find() { return window }
    try reopen()
    var attemptedRecovery = false
    while true {
        if let window = find() { return window }
        let current = now()
        guard current < deadline else { throw NSError(domain: "kakaotalk_main_window_unavailable", code: 1) }
        if !attemptedRecovery && current >= recoveryTime {
            attemptedRecovery = true
            showFriends()
        }
        let remaining = deadline - now()
        if remaining > 0 { wait(min(remaining, 0.1)) }
    }
}
let windowFriendsTitles = ["창": "친구", "Window": "Friends", "ウィンドウ": "カカとも"]
let editPasteTitles = ["편집": "붙여넣기", "Edit": "Paste", "編集": "ペースト"]
// A localized menu > item pair, only when exactly one exists and it can be pressed. Titles from different
// locales never pair.
func uniqueMenuItem<T>(_ menuBar: T, _ titles: [String: String], children: (T) -> [T], role: (T) -> String, title: (T) -> String,
                       enabled: (T) -> Bool, supportsPress: (T) -> Bool) -> T? {
    let matches = children(menuBar).filter { role($0) == "AXMenuBarItem" }.flatMap { menu -> [(T, T)] in
        guard let wanted = titles[title(menu)] else { return [] }
        return children(menu).filter { role($0) == "AXMenu" }.flatMap(children)
            .filter { role($0) == "AXMenuItem" && title($0) == wanted }.map { (menu, $0) }
    }
    guard matches.count == 1, let (menu, item) = matches.first,
          enabled(menu), enabled(item), supportsPress(item) else { return nil }
    return item
}
func windowFriendsMenuItem<T>(_ menuBar: T, children: (T) -> [T], role: (T) -> String, title: (T) -> String,
                              enabled: (T) -> Bool, supportsPress: (T) -> Bool) -> T? {
    uniqueMenuItem(menuBar, windowFriendsTitles, children: children, role: role, title: title, enabled: enabled, supportsPress: supportsPress)
}
// KakaoTalk's "파일 전송" sheet after pasting file URLs: a cancel button, exactly one "N개 전송" button for the
// expected count, each expected filename shown once, and no caption field (that is the clipboard-image sheet).
func fileSheetProblem(texts: [String], buttons: [String], captionFields: Int, filenames: [String]) -> String? {
    let normalized = texts.map(\.precomposedStringWithCanonicalMapping)
    guard captionFields == 0 else { return "attachment_sheet_unexpected_caption" }
    guard buttons.filter({ $0 == "취소" }).count == 1 else { return "attachment_sheet_cancel_unavailable" }
    guard buttons.filter({ $0 == "전송" || $0.hasSuffix("개 전송") }) == ["\(filenames.count)개 전송"] else { return "attachment_sheet_count_mismatch" }
    guard filenames.allSatisfy({ name in normalized.filter { $0 == name.precomposedStringWithCanonicalMapping }.count == 1 }) else {
        return "attachment_sheet_filename_mismatch"
    }
    return nil
}
typealias PasteboardBackup = [[(NSPasteboard.PasteboardType, Data)]]
func backupPasteboard(_ board: NSPasteboard) -> PasteboardBackup {
    (board.pasteboardItems ?? []).map { item in item.types.compactMap { type in item.data(forType: type).map { (type, $0) } } }
}
func restorePasteboard(_ board: NSPasteboard, _ backup: PasteboardBackup) -> Bool {
    board.clearContents()
    let items = backup.map { entries -> NSPasteboardItem in
        let item = NSPasteboardItem()
        for (type, data) in entries { item.setData(data, forType: type) }
        return item
    }
    return items.isEmpty || board.writeObjects(items)
}
// KakaoTalk 26.10.0 asks this before closing a chat window with a running file upload or download; "확인" cancels it.
func isUploadClosePrompt(texts: [String], buttons: [String]) -> Bool {
    texts.contains("채팅방을 닫으시겠습니까?") && buttons.sorted() == ["취소", "확인"]
}
// Replace the pasteboard with these file URLs, one item each, and confirm it reads back exactly them in order.
func writeFileURLs(_ board: NSPasteboard, _ paths: [String]) -> Bool {
    board.clearContents()
    guard board.writeObjects(paths.map { NSURL(fileURLWithPath: $0) }) else { return false }
    let urls = board.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL] ?? []
    return urls.map(\.path) == paths
}
// Attachment indices of each part: every attachment once, in order, in nonempty parts.
func validAttachmentParts(_ parts: [[Int]], count: Int) -> Bool {
    parts.allSatisfy { !$0.isEmpty } && parts.flatMap { $0 } == Array(0..<count)
}
func appWindows(_ root: AXUIElement) -> [AXUIElement] { attr(root, "AXWindows") as? [AXUIElement] ?? [] }
func kakaoTalkApp() throws -> NSRunningApplication {
    try require(AXIsProcessTrusted(), "accessibility_permission_required")
    let apps = NSRunningApplication.runningApplications(withBundleIdentifier: "com.kakao.KakaoTalkMac")
    try require(apps.count == 1, "kakaotalk_not_running")
    return apps[0]
}
func activateMainWindow(_ app: NSRunningApplication, _ root: AXUIElement) throws -> (window: AXUIElement, showFriends: String?) {
    app.unhide()
    app.activate(options: [.activateAllWindows])
    var showFriends: String?
    let window = try awaitMainWindow({ appWindows(root).first { string($0, "AXIdentifier") == "Main Window" } }, reopen: {
        let reopen = Process()
        reopen.executableURL = URL(fileURLWithPath: "/usr/bin/open")
        reopen.arguments = ["-b", "com.kakao.KakaoTalkMac"]
        try reopen.run()
        reopen.waitUntilExit()
    }, showFriends: {
        guard let bar = attr(root, "AXMenuBar"), CFGetTypeID(bar) == AXUIElementGetTypeID(),
              string(bar as! AXUIElement, "AXRole") == "AXMenuBar",
              let item = windowFriendsMenuItem(bar as! AXUIElement, children: children, role: { string($0, "AXRole") },
                                               title: { string($0, "AXTitle") }, enabled: { attr($0, "AXEnabled") as? Bool == true },
                                               supportsPress: supportsPress) else {
            showFriends = "unavailable"
            return
        }
        showFriends = AXUIElementPerformAction(item, kAXPressAction as CFString) == .success ? "pressed" : "press_failed"
    }, now: { ProcessInfo.processInfo.systemUptime }, wait: { RunLoop.current.run(until: Date().addingTimeInterval($0)) })
    return (window, showFriends)
}

if CommandLine.arguments.contains("--main-window-preflight") {
    let started = ProcessInfo.processInfo.systemUptime
    do {
        let app = try kakaoTalkApp()
        let initiallyHidden = app.isHidden
        defer { if initiallyHidden { app.hide() } }
        let main = try activateMainWindow(app, AXUIElementCreateApplication(app.processIdentifier))
        var result: [String: Any] = ["main_window": "available", "elapsed_ms": Int((ProcessInfo.processInfo.systemUptime - started) * 1000)]
        result["show_friends"] = main.showFriends
        output(result)
    } catch {
        output(["error": (error as NSError).domain])
        exit(1)
    }
    exit(0)
}

if CommandLine.arguments.contains("--self-test") {
    func check(_ ok: Bool, _ label: String) {
        if !ok { print("FAIL: \(label)"); exit(1) }
    }
    func settle(_ script: [[(Int, Identity)]], rounds: Int = 8) -> Settlement<Int> {
        var round = 0
        return settleIdentity({ defer { round += 1 }; return script[min(round, script.count - 1)] }) { round < rounds }
    }
    check(observeInput(nil, "draft") == .unreadable, "missing input is not cleared")
    check(observeInput("", "draft") == .empty, "readable empty input is cleared")
    check(observeInput("draft", "draft") == .unchanged, "retained draft is observable, not proof of failed submission")
    check(observeInput("other", "draft") == .changed, "changed input is not cleared")
    let pair = ["me", "wife"]
    let control = ["대화상대 2명"]
    struct Element {
        var role: String
        var identifier = ""
        var value = ""
        var children: [Element] = []
    }
    func messages(_ elements: [Element]) -> [String] {
        transcriptTexts(Element(role: "AXWindow", children: elements), children: \.children, role: \.role,
                        identifier: \.identifier, value: \.value)
    }
    let composer = Element(role: "AXScrollArea", children: [Element(role: "AXTextArea", value: "room-A-only")])
    let messageCell = Element(role: "AXCell", children: [Element(role: "AXTextArea", value: "room-B-only")])
    let row = Element(role: "AXRow", children: [messageCell])
    let transcript = Element(role: "AXScrollArea", identifier: "_NS:32", children: [Element(role: "AXTable", children: [row])])
    let currentTexts = messages([composer, transcript])
    check(currentTexts == ["room-B-only"], "message cells expose transcript evidence without including the composer")
    check(classify(RoomEvidence(controls: control, participants: pair, texts: currentTexts), pair, ["room-A-only"]) == .anchorMissing,
          "a same-name window with the target anchor only in its draft cannot verify")
    check(classify(RoomEvidence(controls: control, participants: pair, texts: currentTexts), pair, ["room-B-only"]) == .verified,
          "matching message text in the current transcript layout verifies the window")
    let legacyTranscript = Element(role: "AXGroup", identifier: "_NS:29", children: [Element(role: "AXTextArea", value: "legacy message")])
    check(messages([composer, legacyTranscript]) == ["legacy message"], "legacy transcript evidence still works")
    check(classify(RoomEvidence(controls: [], participants: nil, texts: []), pair, []) == .controlMissing, "window chrome not loaded is pending")
    check(classify(RoomEvidence(controls: ["대화상대 3명"], participants: nil, texts: []), pair, []) == .countMismatch, "other participant count is a different room")
    check(classify(RoomEvidence(controls: control, participants: nil, texts: []), pair, []) == .participantsUnavailable, "participant popover not shown is pending")
    check(classify(RoomEvidence(controls: control, participants: ["me"], texts: []), pair, []) == .participantsLoading, "partial participant list is pending")
    check(classify(RoomEvidence(controls: control, participants: ["me", "other"], texts: []), pair, ["room-A-only"]) == .participantMismatch, "different participants are a different room")
    check(classify(RoomEvidence(controls: control, participants: ["wife", "me"], texts: []), pair, ["room-A-only"]) == .transcriptLoading, "empty transcript cannot reject a room needing anchors")
    check(classify(RoomEvidence(controls: control, participants: ["wife", "me"], texts: ["room-B-only"]), pair, ["room-A-only"]) == .anchorMissing, "loaded transcript without anchors is a different room")
    check(classify(RoomEvidence(controls: control, participants: ["wife", "me"], texts: ["room-A-only"]), pair, ["room-A-only"]) == .verified, "participants and room anchor verify")
    check(classify(RoomEvidence(controls: control, participants: ["wife", "me"], texts: []), pair, []) == .verified, "participants verify a room without peers")
    // Large open chats can lack a complete participant list.
    let large = ["room-B-only", "room-B-second"]
    let shortTitle = "달빛", linkTitle = "달빛 독서 모임"
    check((try? validatedLinkTitle(linkTitle, primary: shortTitle, historyRoomID: "77:5")) == linkTitle
          && (try? validatedLinkTitle(linkTitle, primary: shortTitle, historyRoomID: "77:0")) == nil
          && (try? validatedLinkTitle(linkTitle, primary: shortTitle, historyRoomID: nil)) == nil
          && (try? validatedLinkTitle(shortTitle.decomposedStringWithCanonicalMapping, primary: shortTitle, historyRoomID: "77:5")) == nil,
          "only a distinct open-chat title is allowed on a history request")
    func exactTitle(_ value: String) -> Bool { matchesCandidateTitle(value, shortTitle, nil, linkTitle: linkTitle) }
    check(exactTitle(linkTitle) && exactTitle(shortTitle) && exactTitle(linkTitle.decomposedStringWithCanonicalMapping),
          "exact cached open-link title is a history candidate")
    check(!exactTitle("달빛 독서") && !exactTitle(linkTitle + " 2") && !matchesCandidateTitle(linkTitle, shortTitle, nil),
          "no partial match or alias on a single-title request")
    let namedWindows = [shortTitle, linkTitle, "달빛 독서"].filter(exactTitle)
    check(historyCandidates(namedWindows) { _ in .verified }.map(\.1) == [.duplicateTitle, .duplicateTitle],
          "one window under each name is a duplicate")
    func search(_ names: [String?], historyRoomID: String? = "77:5") -> ChatSearch<Element> {
        let rows = names.map { name in
            Element(role: "AXRow", children: [Element(role: "AXCell", children: [
                Element(role: "AXStaticText", identifier: name == nil ? "_NS:99" : "_NS:40", value: name ?? shortTitle)
            ])])
        }
        let table = Element(role: "AXTable", children: rows)
        return ChatSearch([Element(role: "AXScrollArea", children: [table])], children: \.children, role: \.role,
                          identifier: \.identifier, value: \.value) {
            matchesSearchRow($0, openChat: isOpenHistoryRoom(historyRoomID), accepts: exactTitle)
        }
    }
    let decorated = "오픈채팅, " + shortTitle
    check(search([decorated], historyRoomID: nil).matches.isEmpty && search([decorated], historyRoomID: "77:0").matches.isEmpty,
          "ordinary chats do not accept the open chat prefix")
    check(search([decorated]).matches.count == 1 && search(["오픈채팅, " + linkTitle]).matches.count == 1,
          "open chat search accepts an exact title after the AX prefix")
    check(!exactTitle(decorated) && search(["오픈채팅, 달빛 독서", "오픈채팅, " + decorated, "오픈채팅,달빛"]).matches.isEmpty,
          "window titles stay exact and malformed or repeated search prefixes fail")
    check(search([decorated, shortTitle]).failure(history: true, polling: true) == "duplicate_title_window",
          "decorated and plain search rows cannot both identify one room")
    let onlyLink = search([linkTitle, "달빛 독서"])
    check(onlyLink.matches.map(\.title) == [linkTitle] && onlyLink.failure(history: true) == nil,
          "primary search can find a row by the exact open-link name")
    check(search([shortTitle, linkTitle]).failure(history: true, polling: true) == "duplicate_title_window"
          && search([]).failure(history: true, polling: true) == nil, "a duplicate stops polling, an empty result can still load")
    check(search(Array(repeating: shortTitle, count: 11)).failure(history: false) == "too_many_chat_candidates",
          "candidate overflow has a separate reason")
    let noTables = ChatSearch<Element>([], children: \.children, role: \.role, identifier: \.identifier, value: \.value, accepts: exactTitle)
    check(noTables.failure(history: true) == "chat_search_structure_missing" && search([]).failure(history: true) == "chat_search_timeout"
          && search([nil, ""]).failure(history: true) == "chat_search_title_missing"
          && search(["달빛 독서"]).failure(history: true) == "no_matching_chat_candidates",
          "no tables, no rows, missing title values and zero exact matches are distinct")
    check(onlyLink.stats(polls: 3) == ["polls": 3, "tables": 1, "rows": 2, "titled_rows": 2, "matches": 1],
          "search diagnostics contain only counts")
    let both = ["room-B-only", "room-B-second", "shared"]
    func byHistory(_ controls: [String], _ texts: [String], _ anchors: [String] = large) -> Identity {
        classifyByHistory(RoomEvidence(controls: controls, participants: nil, texts: texts), anchors)
    }
    check(byHistory(["대화상대 545명"], both) == .verified, "two room-exclusive texts verify a large room without its participant list")
    check(byHistory(["대화상대 546명"], both) == .verified && byHistory(["대화상대 544명"], both) == .verified,
          "members joining or leaving do not change a large room's identity")
    check(byHistory(["대화상대 545명"], currentTexts) == .anchorMissing, "one exclusive text alone never verifies")
    check(byHistory(["대화상대 545명"], ["room-B-only", "room-B-only"], ["room-B-only", "room-B-only"]) == .anchorMissing,
          "one text repeated is still one piece of evidence")
    check(byHistory(["대화상대 545명"], ["room-A-only", "shared"]) == .anchorMissing, "a same-title window without the room's history is a different room")
    check(byHistory(["대화상대 2명"], both) == .countMismatch, "a two-person window is never a large group room")
    check(byHistory(["대화상대 545명"], []) == .transcriptLoading, "an empty transcript cannot verify or reject a large room")
    check(byHistory([], both) == .controlMissing, "a window without a participant button is not yet a group room")
    check(byHistory(["대화상대 545명", "대화상대 3명"], both) == .controlAmbiguous && byHistory(["대화상대 0명"], both) == .controlAmbiguous
          && byHistory(["대화상대 5x명"], both) == .controlAmbiguous, "duplicate or malformed participant buttons never verify")
    check(byHistory(["대화상대 545명"], both, ["room-B-only"]) == .anchorMissing, "fewer than two exclusive texts never verify")
    check(isRoomID("77:5") && isRoomID("9007199254740993:0") && !isRoomID("garbage") && !isRoomID("77:") && !isRoomID("1:2:3")
          && !isRoomID(String(repeating: "1", count: 20) + ":0") && !isRoomID("1\u{FE0F}\u{20E3}:0")
          && !isRoomID(String(UInt64(Int64.max) + 1) + ":0") && isRoomID(String(Int64.max) + ":0"),
          "history requests carry a chatId:linkId room id")
    let duplicates = historyCandidates([1, 2]) { $0 == 2 ? Identity.verified : .anchorMissing }
    check(duplicates.allSatisfy { $0.1 == .duplicateTitle } && !Identity.duplicateTitle.pending
          && settle([duplicates]).winner == nil && identityResolution(settle([duplicates])) == "duplicate_title_window",
          "a second window with the room's title stops history verification even if one window shows the anchors")
    let vanishing = settle([duplicates, historyCandidates([1]) { _ in .verified }, historyCandidates([1]) { _ in .verified }])
    check(vanishing.winner == nil && vanishing.rounds == 1, "a duplicate title seen once stops the check even after the window closes")
    check(settle([historyCandidates([1]) { _ in .verified }, historyCandidates([1]) { _ in .verified }]).winner == 1,
          "the only titled window verified twice wins")
    // The first real send to a 482-member open chat ran out the worker's 90 s preflight wait with no diagnostics:
    // every identity round read the whole loaded transcript, and the round budget never bounded a round.
    var reads = 0
    let history = (0..<2000).map { Element(role: "AXRow", children: [Element(role: "AXCell", children: [Element(role: "AXTextArea", value: "row \($0)")])]) }
    let longTranscript = Element(role: "AXScrollArea", children: [Element(role: "AXTable", children: history)])
    // Every accessor counts: each one is an AX round trip in the real app.
    func loadedTexts(_ anchors: [String], rows: [Element] = history, members: Bool = false, alive: () -> Bool = { true }) -> [String] {
        reads = 0
        let window = Element(role: "AXWindow", children: [composer, Element(role: "AXScrollArea", children: [Element(role: "AXTable", children: rows)])])
        return transcriptTexts(window, children: { reads += 1; return $0.children }, role: { reads += 1; return $0.role },
                               identifier: \.identifier, value: { reads += 1; return $0.value },
                               enough: { anchorsShown(anchors, in: $0, needed: members ? 1 : 2) }, alive: alive)
    }
    let recent = loadedTexts(["row 1999", "row 1996"])
    check(recent.contains("row 1999") && recent.contains("row 1996") && reads < 40, "recent anchors are found from the newest rows without reading the whole transcript")
    // The worker picks anchors among recent texts of 8 to 200 characters, so short messages may follow them.
    check(classifyByHistory(RoomEvidence(controls: ["대화상대 482명"], participants: nil, texts: loadedTexts(["row 10", "row 20"])), ["row 10", "row 20"]) == .verified,
          "anchors behind many newer rows still verify within the limit")
    _ = loadedTexts(["row 10", "row 20"], alive: { false })
    check(reads < 10, "a check already past its limit reads no transcript rows")
    let cut = loadedTexts(["row 10", "row 20"], alive: { reads < 50 })
    check(!cut.contains("row 10") && reads <= 60, "a read past the check's limit stops")
    let wide = [Element(role: "AXRow", children: (0..<200).map { Element(role: "AXCell", children: [Element(role: "AXTextArea", value: "cell \($0)")]) })]
    _ = loadedTexts(["row 10", "row 20"], rows: wide, alive: { reads < 50 })
    check(reads <= 60, "a read stops inside a row once the check's limit passes")
    let emptyCurrent = Element(role: "AXScrollArea", children: [Element(role: "AXTable", children: [
        Element(role: "AXRow", children: [Element(role: "AXCell", children: [Element(role: "AXTextArea", value: "")])])])])
    check(messages([emptyCurrent, Element(role: "AXGroup", identifier: "_NS:29", children: [Element(role: "AXTextArea", value: "legacy message")])]).isEmpty,
          "a current transcript still loading its text never falls back to other nodes")
    // A same-participant sibling whose anchor sits deep in its history must still verify, so duplicates stay detected.
    check(classify(RoomEvidence(controls: control, participants: pair, texts: loadedTexts(["row 10"], members: true)), pair, ["row 10"]) == .verified,
          "participant identity reads the whole transcript until an anchor shows")
    // A differently normalized copy of an anchor in a newer row never ends the read early.
    let composed = "\u{D569}\u{C131} \u{CE74}\u{D398}", decomposed = composed.decomposedStringWithCanonicalMapping
    let respelled = history + [composed, "다른 고유 문구"].map { Element(role: "AXRow", children: [Element(role: "AXCell", children: [Element(role: "AXTextArea", value: $0)])]) }
        + [decomposed, "다른 고유 문구".decomposedStringWithCanonicalMapping].map { Element(role: "AXRow", children: [Element(role: "AXCell", children: [Element(role: "AXTextArea", value: $0)])]) }
    check(classifyByHistory(RoomEvidence(controls: ["대화상대 482명"], participants: nil, texts: loadedTexts([composed, "다른 고유 문구"], rows: respelled)),
                            [composed, "다른 고유 문구"]) == .verified
          && classify(RoomEvidence(controls: control, participants: pair, texts: loadedTexts([composed], rows: respelled, members: true)), pair, [composed]) == .verified,
          "early exit and the verdict compare anchors the same way")
    func timed(_ identity: Identity, round seconds: TimeInterval, limit: TimeInterval) -> Settlement<Int> {
        var clock: TimeInterval = 0
        return settleIdentity({ defer { clock += seconds }; return [(1, identity)] }, expired: { clock >= limit }) { clock < IdentityBudget.openWindow }
    }
    let unverified = timed(.anchorMissing, round: 35, limit: IdentityBudget.preflightLimit)
    check(unverified.winner == nil && unverified.rounds == 2 && identityResolution(unverified) == "identity_check_deadline",
          "slow rounds stop at the preflight limit with their own reason instead of running out the worker's wait")
    let pastLimit = timed(.verified, round: 40, limit: IdentityBudget.preflightLimit)
    check(pastLimit.winner == nil && identityResolution(pastLimit) == "identity_check_deadline", "a verification finished past the limit fails closed")
    var clock: TimeInterval = 0
    let noLateRound = settleIdentity({ defer { clock += 14.9 }; return [(1, Identity.verified)] }, expired: { clock >= IdentityBudget.recheckLimit }) {
        clock += 0.25
        return clock < IdentityBudget.recheck
    }
    check(noLateRound.winner == nil && noLateRound.rounds == 1 && identityResolution(noLateRound) == "identity_check_deadline",
          "no confirming round starts past the limit")
    clock = 0
    let lastWait = settleIdentity({ defer { clock += 4.8 }; return [(1, Identity.anchorMissing)] }, expired: { clock >= IdentityBudget.recheckLimit }) {
        clock += 0.25
        return clock < IdentityBudget.recheck
    }
    check(identityResolution(lastWait) == "identity_check_deadline", "a limit passed while waiting after the last round keeps its reason")
    let quick = timed(.verified, round: 7, limit: IdentityBudget.recheckLimit)
    check(quick.winner == 1 && quick.rounds == 2, "slow rounds within the limit still get their confirming round")
    // native_send.py waits 90 s for preflight, 30 s for a text submission and 40 s for a part; each limit leaves margin.
    check(IdentityBudget.preflightLimit <= 60 && IdentityBudget.recheckLimit <= 15, "identity limits end before the worker stops waiting")
    var now = Date(timeIntervalSince1970: 0)
    var lines: [[String: Any]] = []
    let dog = Watchdog(clock: { now }, write: { lines.append($0) })
    dog.arm("preflight", seconds: IdentityBudget.preflightLimit)
    let miss = search(["달빛 독서"])
    dog.observeSearch(miss.stats(polls: 20))
    dog.respond(["submission_attempted": false, "error": miss.failure(history: true)!])
    check(lines.count == 1 && lines[0]["error"] as? String == "no_matching_chat_candidates"
          && lines[0]["search_stats"] as? [String: Int] == miss.stats(polls: 20), "failed search reports its counts")
    lines = []
    dog.arm("preflight", seconds: IdentityBudget.preflightLimit)
    dog.observeSearch(onlyLink.stats(polls: 3))
    now += IdentityBudget.preflightLimit - 1; dog.check()
    check(lines.isEmpty, "the watchdog stays silent before the limit")
    now += 1; dog.check(); dog.check()
    dog.respond(["ready": true])
    check(lines.count == 1 && lines[0]["error"] as? String == "identity_check_deadline" && lines[0]["submission_attempted"] as? Bool == false
          && (lines[0]["identity_check"] as? [String: Any])?["phase"] as? String == "preflight" && (try? dog.claim()) == nil,
          "a check stuck past its limit gets one not-submitted deadline answer, and the helper can no longer answer or claim")
    check(lines[0]["search_stats"] as? [String: Int] == onlyLink.stats(polls: 3), "deadline keeps the last complete search observation")
    lines = []
    dog.arm("recheck", part: 2, seconds: IdentityBudget.recheckLimit)
    check((try? dog.claim()) != nil, "a submission claimed in time proceeds")
    now += 60; dog.check()
    dog.respond(["submission_attempted": true, "part": 2])
    check(lines.count == 1 && lines[0]["submission_attempted"] as? Bool == true, "a claimed submission is never answered by the watchdog")
    lines = []
    dog.arm("recheck", part: 3, seconds: IdentityBudget.recheckLimit)
    now += IdentityBudget.recheckLimit; dog.check()
    check(lines.count == 1 && lines[0]["part"] as? Int == 3 && lines[0]["submission_attempted"] as? Bool == false, "a recheck past its limit answers for its own part")
    lines = []
    lines = []
    dog.arm("recheck", part: 5, seconds: IdentityBudget.recheckLimit)
    now += IdentityBudget.recheckLimit + 0.05
    check((try? dog.claim()) == nil && lines.count == 1 && lines[0]["part"] as? Int == 5, "a claim just past the limit fails without waiting for the watchdog")
    lines = []
    dog.arm("preflight", seconds: IdentityBudget.preflightLimit)
    now += IdentityBudget.preflightLimit + 0.05
    dog.respond(["ready": true])
    check(lines.count == 1 && lines[0]["error"] as? String == "identity_check_deadline", "a ready answer just past the limit becomes the deadline answer")
    lines = []
    dog.arm("recheck", part: 4, seconds: IdentityBudget.recheckLimit)
    dog.respond(["submission_attempted": false, "error": "room_identity_changed", "part": 4])
    now += 60; dog.check()
    check(lines.count == 1 && lines[0]["error"] as? String == "room_identity_changed", "an answered phase stays answered")
    check(settle([[(1, .verified)]]).winner == 1, "warm window verifies")
    check(settle([[(1, .transcriptLoading)], [(1, .participantsUnavailable)], [(1, .verified)]]).winner == 1, "cold-loaded window verifies after its content loads")
    check(settle([[(1, .verified), (2, .anchorMissing)]]).winner == 1, "settled different-room sibling does not block")
    check(settle([[(1, .verified), (2, .participantsLoading)], [(1, .verified), (2, .transcriptLoading)], [(1, .verified), (2, .verified)]]).winner == nil, "slower duplicate window is still detected")
    check(settle([[(1, .verified), (2, .anchorMissing)], [(1, .anchorMissing), (2, .verified)], [(1, .verified), (2, .anchorMissing)]]).winner == nil, "windows verified in different rounds stay ambiguous")
    check(settle([[(1, .verified), (2, .transcriptLoading)]]).winner == nil, "unsettled sibling fails closed at the deadline")
    check(settle([[(1, .verified)], [(1, .anchorMissing)]]).winner == nil, "one-round verification is not enough")
    check(settle([[]]).winner == nil, "no candidate window fails")
    // A participant and transcript check can take more than two seconds.
    func slow(_ script: [[(Int, Identity)]], round seconds: TimeInterval, budget: TimeInterval) -> Settlement<Int> {
        var clock: TimeInterval = 0, round = 0
        return settleIdentity({ defer { round += 1; clock += seconds }; return script[min(round, script.count - 1)] }) { clock < budget }
    }
    let starved = slow([[(1, .verified)]], round: 2.1, budget: 2)
    check(starved.winner == 1 && starved.rounds == 2 && identityResolution(starved) == "verified",
          "a recheck whose first round outlasts the old budget still verifies the same window")
    let slowest = slow([[(1, .verified)]], round: 25, budget: IdentityBudget.recheck)
    check(slowest.winner == 1 && slowest.rounds == 2, "a round slower than the whole budget still gets its confirming round")
    let late = slow([[], [], [(1, .verified)]], round: 3, budget: 0)
    check(late.winner == 1 && late.rounds == 4, "a window first verified in the last guaranteed round gets one confirming round")
    let changed = slow([[(1, .verified)], [(1, .participantMismatch)]], round: 3, budget: 0)
    check(changed.winner == nil && changed.rounds == IdentityBudget.minimumRounds && identityResolution(changed) == "identity_unstable",
          "a window that stops verifying fails closed as unstable, not as a conflict")
    let flapping = slow([[(1, .verified)], [(1, .anchorMissing)]], round: 3, budget: 0)
    check(flapping.winner == nil && flapping.rounds <= IdentityBudget.minimumRounds + 1, "a flapping window never loops past the forced rounds")
    let twoWindows = slow([[(1, .verified), (2, .verified)]], round: 3, budget: 0)
    check(twoWindows.winner == nil && twoWindows.rounds == 1 && identityResolution(twoWindows) == "multiple_verified_windows",
          "two verified windows stop at once")
    let differentRoom = slow([[(1, .anchorMissing)]], round: 3, budget: 0)
    check(differentRoom.winner == nil && differentRoom.rounds == IdentityBudget.minimumRounds && identityResolution(differentRoom) == "identity_conflict",
          "a different-room window fails closed after the minimum rounds")
    check(identityResolution(slow([[(1, .transcriptLoading)]], round: 3, budget: 0)) == "identity_loading_timeout", "still-loading windows report a loading timeout")
    check(identityResolution(slow([[]], round: 3, budget: 0)) == "no_candidate_windows", "no window reports no candidates")
    check(IdentityBudget.openWindow >= 10 && IdentityBudget.recheck >= 10 && IdentityBudget.openedChat >= 20 && IdentityBudget.minimumRounds >= 3,
          "identity budgets stay generous")
    let selfReady = classifySelfChat(hasParticipantControl: false, composerCount: 1, sendButtonCount: 1)
    let selfLoading = classifySelfChat(hasParticipantControl: false, composerCount: 0, sendButtonCount: 0)
    let otherRoom = classifySelfChat(hasParticipantControl: true, composerCount: 1, sendButtonCount: 1)
    check(selfReady == .verified && selfLoading == .selfChatLoading && otherRoom == .countMismatch, "self-chat chrome is distinct from loading windows and rooms with participants")
    check(classifySelfChat(hasParticipantControl: false, composerCount: 2, sendButtonCount: 1) == .selfChatLoading, "ambiguous self-chat composer cannot verify")
    check(settle([[], [(1, selfLoading)], [(1, selfReady)]]).winner == 1, "self chat can open after the first sample")
    check(settle([[(1, selfReady), (2, otherRoom)]]).winner == 1, "same-title room with participant controls is not self chat")
    check(settle([[(1, selfReady), (2, selfReady)]]).winner == nil, "two self-like windows fail closed")
    check(settle([[(1, selfReady), (2, selfLoading)]]).winner == nil, "unsettled same-title window blocks self chat")
    let ownAction = (role: "AXMenuItem", title: "나와의 채팅")
    let otherActions = [(role: "AXMenuItem", title: "채팅하기"), (role: "AXStaticText", title: "나와의 채팅")]
    check(selfChatMenuItems(otherActions, role: { $0.role }, title: { $0.title }).isEmpty, "other chat actions must not be selected")
    check(selfChatMenuItems(otherActions + [ownAction], role: { $0.role }, title: { $0.title }).count == 1, "exact self-chat action is selected")
    check(selfChatMenuItems([ownAction, ownAction], role: { $0.role }, title: { $0.title }).count == 2, "duplicate actions remain distinguishable")
    var buttonPoll = 0
    let replacement = try? waitForSendButton({
        defer { buttonPoll += 1 }
        return [[1], [], [2, 3], [2]][min(buttonPoll, 3)]
    }, supportsPress: { _ in true }, isEnabled: { $0 != 1 }, retry: { buttonPoll < 4 })
    check(replacement == 2, "submit only to the fresh, uniquely enabled send button")
    let duplicate = try? waitForSendButton({ [1, 2] }, supportsPress: { _ in true },
                                           isEnabled: { _ in true }, retry: { false })
    check(duplicate == nil, "ambiguous send controls cannot submit")
    let disabled = try? waitForSendButton({ [1] }, supportsPress: { _ in true },
                                          isEnabled: { _ in false }, retry: { false })
    check(disabled == nil, "a button that never becomes enabled cannot submit")
    func lookup(appearsAt: TimeInterval?, afterShowFriends: TimeInterval? = nil, reopenDelay: TimeInterval = 0)
        -> (window: Int?, error: String?, clock: TimeInterval, reopens: Int, finds: Int, waits: [TimeInterval], showFriends: [TimeInterval]) {
        var clock: TimeInterval = 0, reopens = 0, finds = 0, waits: [TimeInterval] = [], showFriends: [TimeInterval] = []
        do {
            let window = try awaitMainWindow({ () -> Int? in
                finds += 1
                let shown = afterShowFriends.flatMap { delay in showFriends.first.map { clock >= $0 + delay } } == true
                return appearsAt.map { clock >= $0 } == true || shown ? 7 : nil
            }, reopen: { reopens += 1; clock += reopenDelay }, showFriends: { showFriends.append(clock) }, now: { clock },
               wait: { waits.append($0); clock += $0 })
            return (window, nil, clock, reopens, finds, waits, showFriends)
        } catch {
            return (nil, (error as NSError).domain, clock, reopens, finds, waits, showFriends)
        }
    }
    let ready = lookup(appearsAt: 0)
    check(ready.window == 7 && ready.reopens == 0 && ready.waits.isEmpty && ready.showFriends.isEmpty,
          "a visible main window returns without reopening, waiting or using the menu")
    let unlocked = lookup(appearsAt: 4)
    check(unlocked.window == 7 && unlocked.clock < 4.2, "a main window that appears 4s after activation is found")
    check(unlocked.reopens == 1 && unlocked.waits.allSatisfy { $0 > 0 && $0 <= 0.1 }, "the delayed lookup reopens once and re-queries every 100ms")
    check(unlocked.showFriends.isEmpty, "a main window recovered by reopening never presses Window > Friends")
    let menuOnly = lookup(appearsAt: nil, afterShowFriends: 0.5)
    check(menuOnly.window == 7 && menuOnly.reopens == 1, "a main window that only Window > Friends restores is found after the reopen")
    check(menuOnly.showFriends.count == 1 && menuOnly.showFriends[0] >= 5 && menuOnly.showFriends[0] < 5.2 && menuOnly.clock < 5.8,
          "Window > Friends is pressed once at 5s and the normal lookup then finds the window")
    let absent = lookup(appearsAt: nil)
    check(absent.error == "kakaotalk_main_window_unavailable" && absent.clock == 8, "an absent main window fails with the same code at the 8s deadline")
    check(absent.reopens == 1 && absent.finds == absent.waits.count + 2 && absent.finds < 90 && absent.waits.allSatisfy { $0 > 0 && $0 <= 0.1 }, "an absent main window neither busy-loops nor reopens repeatedly")
    check(absent.showFriends.count == 1, "an absent main window presses Window > Friends at most once")
    let slowReopen = lookup(appearsAt: nil, reopenDelay: 8)
    check(slowReopen.error == "kakaotalk_main_window_unavailable" && slowReopen.showFriends.isEmpty,
          "Window > Friends is not pressed after the lookup deadline")
    struct MenuNode {
        var role: String
        var title = ""
        var enabled = true
        var press = true
        var children: [MenuNode] = []
    }
    func menuBar(_ menus: [(String, [MenuNode])]) -> MenuNode {
        MenuNode(role: "AXMenuBar", children: menus.map { MenuNode(role: "AXMenuBarItem", title: $0.0, children: [MenuNode(role: "AXMenu", children: $0.1)]) })
    }
    func friendsItem(_ bar: MenuNode) -> String? {
        windowFriendsMenuItem(bar, children: \.children, role: \.role, title: \.title, enabled: \.enabled, supportsPress: \.press).map(\.title)
    }
    let item = { (title: String) in MenuNode(role: "AXMenuItem", title: title) }
    let siblings = [item("채팅"), item("최소화"), item("친구")]
    check(friendsItem(menuBar([("파일", [item("친구")]), ("창", siblings)])) == "친구", "the Korean Window > Friends item is selected")
    check(friendsItem(menuBar([("Window", [item("Chats"), item("Friends")])])) == "Friends", "the English Window > Friends item is selected")
    check(friendsItem(menuBar([("ウィンドウ", [item("カカとも")])])) == "カカとも", "the Japanese Window > Friends item is selected")
    check(friendsItem(menuBar([("창", [item("친구"), item("친구")])])) == nil, "duplicate Friends items are not pressed")
    check(friendsItem(menuBar([("창", [item("친구")]), ("Window", [item("Friends")])])) == nil, "Friends items in two Window menus are not pressed")
    check(friendsItem(menuBar([("Window", [item("친구")])])) == nil, "titles from different locales do not pair")
    check(friendsItem(MenuNode(role: "AXMenuBar", children: [MenuNode(role: "AXMenuItem", title: "창", children: [MenuNode(role: "AXMenu", children: [item("친구")])]),
                                                             MenuNode(role: "AXMenuBarItem", title: "창", children: [MenuNode(role: "AXGroup", children: [item("친구")])])])) == nil,
          "a Friends item outside the AXMenuBarItem > AXMenu path is not pressed")
    check(friendsItem(menuBar([("창", [MenuNode(role: "AXMenuItem", title: "친구", enabled: false)])])) == nil, "a disabled Friends item is not pressed")
    check(friendsItem(menuBar([("창", [MenuNode(role: "AXMenuItem", title: "친구", press: false)])])) == nil, "a Friends item without AXPress is not pressed")
    check(friendsItem(MenuNode(role: "AXMenuBar", children: [MenuNode(role: "AXMenuBarItem", title: "창", enabled: false,
                                                                      children: [MenuNode(role: "AXMenu", children: [item("친구")])])])) == nil,
          "a Friends item under a disabled Window menu is not pressed")
    check(friendsItem(menuBar([("창", [MenuNode(role: "AXButton", title: "친구")])])) == nil, "a Friends control that is not a menu item is not pressed")
    check(friendsItem(menuBar([("창", [item("채팅")])])) == nil, "a Window menu without Friends presses nothing")
    func pasteTitle(_ bar: MenuNode) -> String? {
        uniqueMenuItem(bar, editPasteTitles, children: \.children, role: \.role, title: \.title, enabled: \.enabled, supportsPress: \.press).map(\.title)
    }
    check(pasteTitle(menuBar([("편집", [item("실행 취소"), item("붙여넣기")])])) == "붙여넣기", "the Korean Edit > Paste item is selected")
    check(pasteTitle(menuBar([("Edit", [item("Paste")])])) == "Paste", "the English Edit > Paste item is selected")
    check(pasteTitle(menuBar([("편집", [item("붙여넣기")]), ("Edit", [item("Paste")])])) == nil, "Paste items in two Edit menus are not pressed")
    check(pasteTitle(menuBar([("창", [item("붙여넣기")])])) == nil, "a Paste item outside the Edit menu is not pressed")
    let sheetTexts = ["파일 전송", "report.pdf", "177.0bytes"]
    check(fileSheetProblem(texts: sheetTexts, buttons: ["취소", "1개 전송"], captionFields: 0, filenames: ["report.pdf"]) == nil,
          "a file sheet listing the expected file and count can be sent")
    check(fileSheetProblem(texts: ["사진".decomposedStringWithCanonicalMapping + ".png"], buttons: ["취소", "1개 전송"], captionFields: 0,
                           filenames: ["사진.png"]) == nil, "filenames compare in canonical form")
    check(fileSheetProblem(texts: sheetTexts, buttons: ["취소", "2개 전송"], captionFields: 0, filenames: ["report.pdf"]) == "attachment_sheet_count_mismatch",
          "a sheet with another file count is cancelled")
    check(fileSheetProblem(texts: ["클립보드 이미지 전송"], buttons: ["취소", "전송"], captionFields: 1, filenames: ["report.pdf"]) == "attachment_sheet_unexpected_caption",
          "the clipboard-image sheet is never used")
    check(fileSheetProblem(texts: ["파일 전송", "other.pdf"], buttons: ["취소", "1개 전송"], captionFields: 0, filenames: ["report.pdf"]) == "attachment_sheet_filename_mismatch",
          "a sheet listing another file is cancelled")
    check(fileSheetProblem(texts: ["report.pdf", "report.pdf"], buttons: ["취소", "1개 전송"], captionFields: 0, filenames: ["report.pdf"]) == "attachment_sheet_filename_mismatch",
          "a file listed twice is ambiguous")
    check(fileSheetProblem(texts: sheetTexts, buttons: ["1개 전송"], captionFields: 0, filenames: ["report.pdf"]) == "attachment_sheet_cancel_unavailable",
          "a sheet that cannot be cancelled is not used")
    check(fileSheetProblem(texts: sheetTexts, buttons: ["취소", "1개 전송", "1개 전송"], captionFields: 0, filenames: ["report.pdf"]) == "attachment_sheet_count_mismatch",
          "two send buttons are ambiguous")
    let photoNames = ["a.jpg", "b.jpg", "c.png"]
    check(fileSheetProblem(texts: ["파일 전송"] + photoNames, buttons: ["취소", "3개 전송"], captionFields: 0, filenames: photoNames) == nil,
          "a bundled sheet listing every photo once offers its N개 전송 button")
    check(fileSheetProblem(texts: ["파일 전송"] + photoNames, buttons: ["취소", "2개 전송"], captionFields: 0, filenames: photoNames) == "attachment_sheet_count_mismatch",
          "a bundled sheet with a short count is cancelled")
    check(fileSheetProblem(texts: ["파일 전송", "a.jpg", "b.jpg"], buttons: ["취소", "3개 전송"], captionFields: 0, filenames: photoNames) == "attachment_sheet_filename_mismatch",
          "a bundled sheet missing a photo is cancelled")
    check(validAttachmentParts([[0, 1], [2], [3]], count: 4) && validAttachmentParts([], count: 0),
          "attachment parts cover every attachment once in order")
    check(!validAttachmentParts([[1, 0]], count: 2) && !validAttachmentParts([[0], [], [1]], count: 2) && !validAttachmentParts([[0]], count: 2)
          && !validAttachmentParts([[0, 1], [1]], count: 2) && !validAttachmentParts([], count: 1),
          "reordered, empty, missing or repeated attachment parts are rejected")
    check(isUploadClosePrompt(texts: ["채팅방을 닫으시겠습니까?", "채팅방을 닫으면 파일 다운로드와 업로드가 취소됩니다."], buttons: ["취소", "확인"]),
          "the upload-cancel close prompt is recognised")
    check(!isUploadClosePrompt(texts: ["채팅방을 닫으시겠습니까?"], buttons: ["확인"]) && !isUploadClosePrompt(texts: ["파일 전송"], buttons: ["취소", "확인"]),
          "a prompt without its cancel button, or another sheet, is not treated as the close prompt")
    let board = NSPasteboard(name: NSPasteboard.Name("kakaotalk-mcp-self-test-" + UUID().uuidString))
    defer { board.releaseGlobally() }
    let custom = NSPasteboard.PasteboardType("com.example.kakaotalk-mcp.self-test")
    board.clearContents()
    let first = NSPasteboardItem(), second = NSPasteboardItem()
    first.setString("user clipboard", forType: .string)
    first.setData(Data([0, 1, 2]), forType: custom)
    second.setString("second item", forType: .string)
    check(board.writeObjects([first, second]), "self-test pasteboard is writable")
    let saved = backupPasteboard(board)
    board.clearContents()
    _ = board.writeObjects([NSURL(fileURLWithPath: "/tmp/kakaotalk-mcp-self-test.txt")])
    check(restorePasteboard(board, saved), "pasteboard restore writes the saved items")
    let items = board.pasteboardItems ?? []
    check(items.count == 2 && items[0].string(forType: .string) == "user clipboard" && items[0].data(forType: custom) == Data([0, 1, 2])
          && items[1].string(forType: .string) == "second item" && !(items[0].types.contains(.fileURL)),
          "pasteboard restore keeps every item and type and drops the pasted file URL")
    board.clearContents()
    check(restorePasteboard(board, backupPasteboard(board)) && (board.pasteboardItems ?? []).isEmpty, "an empty pasteboard restores empty")
    let bundle = ["/tmp/kakaotalk-mcp-self-test-2.jpg", "/tmp/kakaotalk-mcp-self-test-1.jpg", "/tmp/kakaotalk-mcp 사진 3.png"]
    check(writeFileURLs(board, bundle) && (board.pasteboardItems ?? []).count == 3, "several file URLs are written as one item each")
    check((board.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL] ?? []).map(\.path) == bundle,
          "several file URLs read back in paste order")
    check(writeFileURLs(board, [bundle[0]]) && (board.pasteboardItems ?? []).count == 1, "a later single-file write replaces the bundle")
    precondition(matchesCandidateTitle("C, A, B", "A, B, C", ["A", "B", "C"]))
    precondition(!matchesCandidateTitle("A, B, D", "A, B, C", ["A", "B", "C"]))
    precondition(!matchesCandidateTitle("A, B", "A, B, C", ["A", "B", "C"]))
    precondition(!matchesCandidateTitle("A, B, C", "A, B, C", ["A, B", "C"]))
    precondition(!matchesCandidateTitle("C, A, B", "A, B, C", nil))
    precondition(matchesRoomIdentity(["me", "wife"], ["wife", "me"], ["room-A-only"], ["room-A-only"]))
    precondition(!matchesRoomIdentity(["me", "wife"], ["me", "wife"], ["room-A-only"], ["room-B-only"]))
    check(!matchesRoomIdentity(pair, pair, ["room-A café"], ["room-A cafe\u{301}"]), "canonically equivalent text from another room is not the cached message")
    precondition(!matchesRoomIdentity(["me", "wife"], ["me", "other"], ["room-A-only"], ["room-A-only"]))
    precondition(matchesRoomIdentity(["me"], ["me"], [], []))
    print("Chat search: exact open-link aliases, duplicates, failure reasons and numeric diagnostics passed")
    print("Room identity: duplicate titles, identical participants, wrong room anchors, participant mismatch, cold-load and slow-round settling passed")
    print("Send button: delayed activation, replacement, ambiguity and timeout passed")
    print("Main window: immediate, delayed after unlock, Window > Friends fallback, ambiguous menu and absent-at-deadline lookup passed")
    print("Attachments: Edit > Paste lookup, single and bundled file sheet verification, part grouping, multi-URL pasteboard order and restore passed")
    exit(0)
}
var attempted = false
var part: Int?
// Window and search restoration run after the response line, so the worker's result wait never includes them; the
// worker lets the helper finish them before it stops the process.
var cleanups: [() -> Void] = []
let watchdog = Watchdog()
watchdog.start()
func cleanUp() { for cleanup in cleanups.reversed() { cleanup() } }
var identityCheck: [String: Any] = [:]
var opened = false
do {
    let data = readLine()!.data(using: .utf8)!
    watchdog.arm("preflight", seconds: IdentityBudget.preflightLimit)
    let preflightDeadline = Date().addingTimeInterval(IdentityBudget.preflightLimit)
    var checkDeadline = preflightDeadline
    let args = try JSONSerialization.jsonObject(with: data) as! [String: Any]
    guard let title = args["title"] as? String, let text = args["text"] as? String else { throw NSError(domain: "invalid_room_identity_request", code: 1) }
    let byHistory = args["identity"] as? String == "history"
    if byHistory {
        let anchors = args["identity_anchors"] as? [String] ?? []
        try require(!title.isEmpty && args["members"] == nil && args["candidate_members"] == nil && args["self_chat"] == nil
                    && isRoomID(args["room_id"] as? String ?? "") && Set(anchors).count >= 2 && anchors.allSatisfy { !$0.isEmpty },
                    "invalid_room_identity_request")
    } else {
        try require(args["identity"] == nil && args["members"] is [String], "invalid_room_identity_request")
    }
    let historyRoomID = byHistory ? args["room_id"] as? String : nil
    let openChat = isOpenHistoryRoom(historyRoomID)
    let linkTitle = try validatedLinkTitle(args["link_title"], primary: title, historyRoomID: historyRoomID)
    let expected = (args["members"] as? [String] ?? []).sorted()
    let candidateMembers = args["candidate_members"] as? [String]
    func isCandidateTitle(_ observed: String) -> Bool {
        matchesCandidateTitle(observed, title, candidateMembers, linkTitle: linkTitle)
    }
    let app = try kakaoTalkApp()
    let root = AXUIElementCreateApplication(app.processIdentifier)
    func windows() -> [AXUIElement] { appWindows(root) }
    func composerInputs(_ window: AXUIElement) -> [AXUIElement] {
        children(window).filter { string($0, "AXIdentifier") == "_NS:47" }.flatMap(children).filter {
            string($0, "AXRole") == "AXTextArea" && string($0, "AXIdentifier") == "_NS:51"
        }
    }
    func sendButtons(_ window: AXUIElement) -> [AXUIElement] {
        children(window).filter { string($0, "AXRole") == "AXButton" && string($0, "AXTitle") == "전송" }
    }
    func isFocused(_ window: AXUIElement) -> Bool {
        attr(root, "AXFocusedWindow").map { CFEqual($0, window) } ?? false
    }
    let initiallyHidden = app.isHidden
    func mainWindow() throws -> AXUIElement {
        let main = try activateMainWindow(app, root).window
        if attr(main, "AXMinimized") as? Bool == true {
            _ = AXUIElementSetAttributeValue(main, kAXMinimizedAttribute as CFString, kCFBooleanFalse)
        }
        _ = AXUIElementPerformAction(main, kAXRaiseAction as CFString)
        return main
    }
    let original = windows()
    // Close a chat window this run opened. While an attachment still uploads KakaoTalk answers the close button with
    // a sheet whose "확인" cancels the upload; press "취소" instead and retry until the deadline, then leave the window
    // open without a sheet so the upload finishes and the next send can still focus the room.
    func closeOpenedChat(_ window: AXUIElement, deadline: Date) {
        while let close = attr(window, "AXCloseButton") {
            _ = AXUIElementPerformAction(close as! AXUIElement, kAXPressAction as CFString)
            var prompt: AXUIElement?
            let shown = Date().addingTimeInterval(1)
            repeat {
                RunLoop.current.run(until: Date().addingTimeInterval(0.1))
                if !windows().contains(where: { CFEqual($0, window) }) { return }
                prompt = (windows() + children(window)).first { sheet in
                    string(sheet, "AXRole") == "AXSheet"
                        && (children(window).contains { CFEqual($0, sheet) } || (attr(sheet, "AXParent").map { CFEqual($0, window) } ?? false))
                        && isUploadClosePrompt(texts: descendants(sheet).filter { string($0, "AXRole") == "AXStaticText" }.map { string($0, "AXValue") },
                                               buttons: descendants(sheet).filter { string($0, "AXRole") == "AXButton" }.map { string($0, "AXTitle") })
                }
            } while prompt == nil && Date() < shown
            guard let prompt else { return }
            let cancels = descendants(prompt).filter { string($0, "AXRole") == "AXButton" && string($0, "AXTitle") == "취소" }
            guard cancels.count == 1, AXUIElementPerformAction(cancels[0], kAXPressAction as CFString) == .success, Date() < deadline else { return }
            RunLoop.current.run(until: Date().addingTimeInterval(1.5))
        }
    }
    cleanups.append {
        let deadline = Date().addingTimeInterval(8)
        for window in windows() where !original.contains(where: { CFEqual($0, window) }) {
            let inputs = children(window).filter { string($0, "AXIdentifier") == "_NS:47" }.flatMap { children($0) }.filter { string($0, "AXIdentifier") == "_NS:51" }
            if inputs.count == 1 && (attr(inputs[0], "AXValue") as? String) == "" {
                closeOpenedChat(window, deadline: deadline)
            }
        }
        if initiallyHidden { app.hide() }
    }
    var restoredSearch: (AXUIElement, String)?
    func editSearch(_ field: AXUIElement, _ value: String) throws {
        try require(AXUIElementSetAttributeValue(field, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success, "search_focus_failed")
        guard let focused = attr(root, "AXFocusedUIElement") else { throw NSError(domain: "search_focus_failed", code: 1) }
        try require(CFEqual(focused, field) && NSWorkspace.shared.frontmostApplication?.processIdentifier == app.processIdentifier, "search_focus_failed")
        func key(_ code: CGKeyCode, flags: CGEventFlags = [], text: String? = nil) throws {
            guard let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true),
                  let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) else { throw NSError(domain: "search_input_failed", code: 1) }
            down.flags = flags; up.flags = flags
            if let text {
                let unicode = Array(text.utf16)
                unicode.withUnsafeBufferPointer { buffer in
                    down.keyboardSetUnicodeString(stringLength: buffer.count, unicodeString: buffer.baseAddress!)
                    up.keyboardSetUnicodeString(stringLength: buffer.count, unicodeString: buffer.baseAddress!)
                }
            }
            down.postToPid(app.processIdentifier); up.postToPid(app.processIdentifier)
            Thread.sleep(forTimeInterval: 0.04)
        }
        try key(0, flags: .maskCommand)
        try key(51)
        if !value.isEmpty { try key(0, text: value) }
        Thread.sleep(forTimeInterval: 0.35)
        try require(string(field, "AXValue") == value, "search_input_unverified")
    }
    cleanups.append {
        if let (field, value) = restoredSearch { try? editSearch(field, value) }
    }
    let selfChat = args["self_chat"] as? Bool == true
    if selfChat {
        try require(expected.count == 1 && expected[0] == title, "invalid_self_target")
        let main = try mainWindow()
        guard let friends = children(main).first(where: { string($0, "AXIdentifier") == "friends" }) else {
            throw NSError(domain: "self_profile_unavailable", code: 1)
        }
        app.activate()
        _ = AXUIElementPerformAction(friends, kAXPressAction as CFString)
        Thread.sleep(forTimeInterval: 0.3)
        if let search = children(main).first(where: { string($0, "AXRole") == "AXTextField" && string($0, "AXIdentifier") == "_NS:57" }) {
            restoredSearch = (search, string(search, "AXValue"))
            try editSearch(search, title)
            try editSearch(search, "")
        }
        guard let outline = children(main).flatMap({ children($0) }).first(where: { string($0, "AXRole") == "AXOutline" }) else {
            throw NSError(domain: "self_profile_unavailable", code: 1)
        }
        let rows = children(outline).filter { string($0, "AXRole") == "AXRow" }
        try require(rows.count >= 2 && descendants(rows[0]).contains(where: { string($0, "AXValue") == "내 기본프로필" }), "self_section_unverified")
        let names = descendants(rows[1]).filter { string($0, "AXIdentifier") == "Display Name" }.map { string($0, "AXValue") }
        try require(names == expected, "self_profile_mismatch")
        let cells = children(rows[1]).filter { string($0, "AXRole") == "AXCell" }
        try require(cells.count == 1, "self_profile_cell_unverified")
        let cell = cells[0]
        func profileMenus() -> [AXUIElement] {
            descendants(cell).filter { string($0, "AXRole") == "AXMenu" }
        }
        try require(profileMenus().isEmpty, "self_profile_menu_already_open")
        try require(AXUIElementPerformAction(cell, "AXShowMenu" as CFString) == .success, "self_profile_menu_unavailable")
        var didOpen = false
        defer {
            if !didOpen {
                let menus = profileMenus()
                if menus.count == 1 { _ = AXUIElementPerformAction(menus[0], "AXCancel" as CFString) }
            }
        }
        let deadline = Date().addingTimeInterval(2)
        repeat {
            let menus = profileMenus()
            try require(menus.count <= 1, "ambiguous_self_chat_action")
            let items = selfChatMenuItems(menus.flatMap(children), role: { string($0, "AXRole") }, title: { string($0, "AXTitle") })
            try require(items.count <= 1, "ambiguous_self_chat_action")
            if let action = items.first, supportsPress(action), attr(action, "AXEnabled") as? Bool == true {
                try require(AXUIElementPerformAction(action, kAXPressAction as CFString) == .success, "self_profile_open_failed")
                didOpen = true
                break
            }
            RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        } while Date() < deadline
        try require(didOpen, "self_chat_action_unavailable")
    }
    let anchors = args["identity_anchors"] as? [String] ?? []
    func evidence(_ window: AXUIElement) -> RoomEvidence {
        let controls = children(window).filter { string($0, "AXRole") == "AXButton" && string($0, "AXTitle").hasPrefix("대화상대 ") }
        var room = RoomEvidence(controls: controls.map { string($0, "AXTitle") }, participants: nil, texts: [])
        if byHistory {
            guard room.controls.count == 1, (participantCount(room.controls[0]) ?? 0) > 2 else { return room }
            room.texts = transcriptTexts(window, children: children, role: { string($0, "AXRole") },
                                         identifier: { string($0, "AXIdentifier") }, value: { string($0, "AXValue") },
                                         enough: { anchorsShown(anchors, in: $0, needed: 2) },
                                         alive: { Date() < checkDeadline })
            return room
        }
        guard room.controls == ["대화상대 \(expected.count)명"] else { return room }
        let button = controls[0]
        var popovers = descendants(button).filter { string($0, "AXRole") == "AXPopover" }
        if popovers.isEmpty {
            guard AXUIElementPerformAction(button, kAXPressAction as CFString) == .success else { return room }
            Thread.sleep(forTimeInterval: 0.2)
            popovers = descendants(button).filter { string($0, "AXRole") == "AXPopover" }
        }
        guard popovers.count == 1 else { return room }
        room.participants = descendants(popovers[0]).filter { string($0, "AXRole") == "AXStaticText" && string($0, "AXIdentifier") == "_NS:18" }.map { string($0, "AXValue") }
        _ = AXUIElementPerformAction(button, kAXPressAction as CFString)
        if !anchors.isEmpty {
            room.texts = transcriptTexts(window, children: children, role: { string($0, "AXRole") },
                                         identifier: { string($0, "AXIdentifier") }, value: { string($0, "AXValue") },
                                         enough: { anchorsShown(anchors, in: $0, needed: 1) }, alive: { Date() < checkDeadline })
        }
        return room
    }
    func titledWindows() -> [AXUIElement] {
        windows().filter { isCandidateTitle(string($0, "AXTitle")) }
    }
    func hasTitledWindow(phase: String) throws -> Bool {
        let visible = titledWindows()
        if byHistory && visible.count > 1 {
            let duplicate = Identity.duplicateTitle.rawValue
            identityCheck = ["identity_check": ["phase": phase, "resolution": duplicate, "rounds": 1,
                                                "candidate_states": visible.prefix(100).map { _ in duplicate }]]
            throw NSError(domain: duplicate, code: 1)
        }
        return !visible.isEmpty
    }
    func candidates() -> [(AXUIElement, Identity)] {
        if selfChat {
            return windows().filter { string($0, "AXTitle") == title }.map { window in
                let hasParticipantControl = children(window).contains { string($0, "AXTitle").hasPrefix("대화상대 ") }
                return (window, classifySelfChat(hasParticipantControl: hasParticipantControl,
                                                composerCount: composerInputs(window).count,
                                                sendButtonCount: sendButtons(window).count))
            }
        }
        let titled = titledWindows()
        if byHistory { return historyCandidates(titled) { classifyByHistory(evidence($0), anchors) } }
        return titled.map { ($0, classify(evidence($0), expected, anchors)) }
    }
    func settle(_ seconds: TimeInterval, phase: String, until deadline: Date) -> Settlement<AXUIElement> {
        let started = Date()
        var slowest: TimeInterval = 0
        checkDeadline = deadline
        let result = settleIdentity({
            let round = Date()
            defer { slowest = max(slowest, Date().timeIntervalSince(round)) }
            return candidates()
        }, expired: { Date() >= deadline }) {
            RunLoop.current.run(until: Date().addingTimeInterval(0.25))
            return Date().timeIntervalSince(started) < seconds
        }
        identityCheck = ["identity_check": ["phase": phase, "rounds": result.rounds, "elapsed_ms": Int(Date().timeIntervalSince(started) * 1000),
                                            "slowest_round_ms": Int(slowest * 1000), "verified_windows": result.verified,
                                            "candidate_states": result.last.map(\.rawValue).sorted(), "resolution": identityResolution(result)]]
        return result
    }
    // A second window with a history-identified room's title ends the request; no later round or search may override it.
    // A check that passed its hard limit ends it too, before the worker stops waiting.
    func refuseTerminal(_ settlement: Settlement<AXUIElement>?) throws {
        if settlement?.last.contains(.duplicateTitle) == true { throw NSError(domain: "duplicate_title_window", code: 1) }
        if settlement?.expired == true { throw NSError(domain: "identity_check_deadline", code: 1) }
    }
    var settlement: Settlement<AXUIElement>?
    if selfChat {
        settlement = settle(IdentityBudget.openedChat, phase: "self_chat", until: preflightDeadline)
    } else if try hasTitledWindow(phase: "open_window") {
        settlement = settle(IdentityBudget.openWindow, phase: "open_window", until: preflightDeadline)
    }
    try refuseTerminal(settlement)
    var matches = settlement?.winner.map { [$0] } ?? []
    if !selfChat && matches.isEmpty && (settlement?.verified ?? 0) < 2 {
        // Titles locate candidates only. Participant and room-exclusive history must verify the winner.
        try require(Date() < preflightDeadline, "identity_check_deadline")
        let main = try mainWindow()
        guard let chats = children(main).first(where: { string($0, "AXIdentifier") == "chatrooms" }) else { throw NSError(domain: "chat_list_unavailable", code: 1) }
        app.activate()
        _ = AXUIElementPerformAction(chats, kAXPressAction as CFString)
        Thread.sleep(forTimeInterval: 0.2)
        // Search only the chat tab. kmsg's generic resolver may search Friends and abort before our identity check.
        if !children(main).contains(where: { string($0, "AXRole") == "AXTextField" && string($0, "AXIdentifier") == "_NS:20" }) {
            guard let search = children(main).first(where: { string($0, "AXRole") == "AXButton" && string($0, "AXDescription") == "검색" }) else { throw NSError(domain: "chat_search_unavailable", code: 1) }
            try require(AXUIElementPerformAction(search, kAXPressAction as CFString) == .success, "chat_search_unavailable")
        }
        guard let search = children(main).first(where: { string($0, "AXRole") == "AXTextField" && string($0, "AXIdentifier") == "_NS:20" }) else { throw NSError(domain: "chat_search_unavailable", code: 1) }
        restoredSearch = (search, string(search, "AXValue"))
        // A real edit event refreshes KakaoTalk results; AXValue alone does not.
        try editSearch(search, candidateMembers?.first ?? title)
        var polls = 0
        func matchingRows() throws -> ChatSearch<AXUIElement> {
            try require(Date() < preflightDeadline, "identity_check_deadline")
            let scan = ChatSearch(children(main), children: children, role: { string($0, "AXRole") },
                                  identifier: { string($0, "AXIdentifier") }, value: { string($0, "AXValue") }) {
                matchesSearchRow($0, openChat: openChat, accepts: isCandidateTitle)
            }
            polls += 1
            watchdog.observeSearch(scan.stats(polls: polls))
            if let failure = scan.failure(history: byHistory, polling: true) {
                throw NSError(domain: failure, code: 1)
            }
            return scan
        }
        var scan = try matchingRows()
        var stable = 0
        while polls < 20 && stable < 2 {
            RunLoop.current.run(until: Date().addingTimeInterval(0.15))
            let previous = scan.matches.count
            scan = try matchingRows()
            stable = previous > 0 && previous == scan.matches.count ? stable + 1 : 0
        }
        if let failure = scan.failure(history: byHistory) { throw NSError(domain: failure, code: 1) }
        let count = scan.matches.count
        for index in 0..<count {
            let rows = try matchingRows().matches
            try require(rows.count == count, "chat_list_changed")
            let (row, rowTitle) = rows[index]
            try require(AXUIElementPerformAction(main, kAXRaiseAction as CFString) == .success, "chat_list_raise_failed")
            app.activate()
            RunLoop.current.run(until: Date().addingTimeInterval(0.1))
            guard let parent = attr(row, "AXParent") else { throw NSError(domain: "chat_table_unavailable", code: 1) }
            let table = parent as! AXUIElement
            try require(string(table, "AXRole") == "AXTable", "chat_table_unavailable")
            try require(AXUIElementSetAttributeValue(row, "AXSelected" as CFString, kCFBooleanTrue) == .success, "chat_selection_failed")
            try require(AXUIElementSetAttributeValue(table, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success, "chat_list_focus_failed")
            guard let focused = attr(root, "AXFocusedUIElement"), let focusedWindow = attr(root, "AXFocusedWindow") else { throw NSError(domain: "chat_list_focus_unverified", code: 1) }
            let selected = children(table).filter { string($0, "AXRole") == "AXRow" && attr($0, "AXSelected") as? Bool == true }
            try require(CFEqual(focused, table) && CFEqual(focusedWindow, main) && selected.count == 1 && CFEqual(selected[0], row), "chat_selection_unverified")
            guard let down = CGEvent(keyboardEventSource: nil, virtualKey: 36, keyDown: true),
                  let up = CGEvent(keyboardEventSource: nil, virtualKey: 36, keyDown: false) else { throw NSError(domain: "chat_open_failed", code: 1) }
            down.postToPid(app.processIdentifier); up.postToPid(app.processIdentifier)
            var loaded = false
            for _ in 0..<20 {
                try require(Date() < preflightDeadline, "identity_check_deadline")
                if byHistory {
                    loaded = try hasTitledWindow(phase: "opened_chat")
                } else {
                    loaded = windows().contains { string($0, "AXTitle") == rowTitle }
                }
                if loaded { break }
                RunLoop.current.run(until: Date().addingTimeInterval(0.1))
            }
            try require(loaded, "chat_open_unverified")
        }
        settlement = settle(IdentityBudget.openedChat, phase: "opened_chat", until: preflightDeadline)
        try refuseTerminal(settlement)
        matches = settlement?.winner.map { [$0] } ?? []
    }
    try require(matches.count == 1, "ambiguous_chat_window_identity")
    let window = matches[0]
    opened = !original.contains(where: { CFEqual($0, window) })
    if selfChat { try require(isFocused(window), "self_chat_not_focused") }
    if args["resolve_only"] as? Bool == true {
        watchdog.respond(["resolved": true, "recipient_matches": true, "participant_count": expected.count, "submission_attempted": false, "room_id": args["room_id"] ?? "self", "message_input_untouched": true].merging(identityCheck) { kept, _ in kept })
    } else {
        func composer() throws -> AXUIElement {
            let inputs = composerInputs(window)
            try require(inputs.count == 1, "ambiguous_message_input")
            try require((attr(inputs[0], "AXValue") as? String) == "", "existing_draft_preserved")
            return inputs[0]
        }
        _ = try composer()
        do {
            let sends = sendButtons(window)
            try require(sends.count == 1, "send_button_unavailable")
            try require(supportsPress(sends[0]), "send_button_press_unsupported")
        }
        let attachments = args["attachments"] as? [[String: Any]] ?? []
        let attachmentParts = args["parts"] as? [[Int]] ?? []
        try require(validAttachmentParts(attachmentParts, count: attachments.count), "invalid_attachment_request")
        func pasteItem() -> AXUIElement? {
            guard let bar = attr(root, "AXMenuBar"), CFGetTypeID(bar) == AXUIElementGetTypeID(),
                  string(bar as! AXUIElement, "AXRole") == "AXMenuBar" else { return nil }
            // Paste may stay disabled until the pasteboard holds content, so availability is checked by title here.
            return uniqueMenuItem(bar as! AXUIElement, editPasteTitles, children: children, role: { string($0, "AXRole") },
                                  title: { string($0, "AXTitle") }, enabled: { _ in true }, supportsPress: supportsPress)
        }
        if !attachments.isEmpty { try require(pasteItem() != nil, "paste_menu_unavailable") }
        watchdog.respond(["ready": true, "recipient_matches": true].merging(identityCheck) { kept, _ in kept })
        // Re-verify the room before every submission. Slow rounds keep their confirming round until recheckLimit.
        func recheck() throws {
            let rechecked = settle(IdentityBudget.recheck, phase: "recheck", until: Date().addingTimeInterval(IdentityBudget.recheckLimit))
            try refuseTerminal(rechecked)
            guard let verified = rechecked.winner, CFEqual(verified, window) else {
                throw NSError(domain: "room_identity_changed", code: 1)
            }
            if selfChat { try require(isFocused(window), "self_chat_not_focused") }
        }
        func focusComposer() throws -> AXUIElement {
            let input = try composer()
            app.activate()
            _ = AXUIElementPerformAction(window, kAXRaiseAction as CFString)
            try require(AXUIElementSetAttributeValue(input, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success, "input_focus_failed")
            RunLoop.current.run(until: Date().addingTimeInterval(0.1))
            return input
        }
        func verifyFocus(_ input: AXUIElement) throws {
            try require(NSWorkspace.shared.frontmostApplication?.processIdentifier == app.processIdentifier, "kakaotalk_not_foreground")
            let focused = attr(root, "AXFocusedUIElement").map { CFEqual($0, input) } ?? false
            try require(focused && isFocused(window), "input_focus_unverified")
        }
        // Every sheet on KakaoTalk windows, and those attached to the verified room window.
        func sheets() -> (all: [AXUIElement], attached: [AXUIElement]) {
            var all: [AXUIElement] = []
            for candidate in windows().flatMap({ [$0] + children($0) }) where string(candidate, "AXRole") == "AXSheet" {
                if !all.contains(where: { CFEqual($0, candidate) }) { all.append(candidate) }
            }
            let attached = all.filter { sheet in
                children(window).contains { CFEqual($0, sheet) } || (attr(sheet, "AXParent").map { CFEqual($0, window) } ?? false)
            }
            return (all, attached)
        }
        func waitForSheets(_ seconds: TimeInterval, until done: ((all: [AXUIElement], attached: [AXUIElement])) -> Bool) -> (all: [AXUIElement], attached: [AXUIElement]) {
            let deadline = Date().addingTimeInterval(seconds)
            var current = sheets()
            while !done(current) && Date() < deadline {
                RunLoop.current.run(until: Date().addingTimeInterval(0.1))
                current = sheets()
            }
            return current
        }
        func cancel(_ sheet: AXUIElement) -> Bool {
            let buttons = descendants(sheet).filter { string($0, "AXRole") == "AXButton" && string($0, "AXTitle") == "취소" }
            guard buttons.count == 1, AXUIElementPerformAction(buttons[0], kAXPressAction as CFString) == .success else { return false }
            return waitForSheets(3) { $0.all.isEmpty }.all.isEmpty
        }
        // One paste per part: its file URLs in order on the pasteboard, Edit > Paste, verify the sheet on this
        // window lists exactly those files, press "N개 전송". Several photos pasted together send as one bundle.
        func submitAttachments(_ items: [[String: Any]]) throws -> [String: Any] {
            try watchdog.claim()
            let paths = items.compactMap { $0["path"] as? String }, filenames = items.compactMap { $0["filename"] as? String }
            try require(paths.count == items.count && filenames.count == items.count, "invalid_attachment_request")
            try require(paths.allSatisfy { FileManager.default.isReadableFile(atPath: $0) }, "attachment_unreadable")
            try require(sheets().all.isEmpty, "attachment_sheet_already_open")
            let input = try focusComposer()
            try verifyFocus(input)
            let board = NSPasteboard.general
            let backup = backupPasteboard(board)
            var restored: Bool?
            defer { if restored == nil { _ = restorePasteboard(board, backup) } }
            try require(writeFileURLs(board, paths), "pasteboard_unverified")
            let written = board.changeCount
            guard let paste = pasteItem(), attr(paste, "AXEnabled") as? Bool == true else { throw NSError(domain: "paste_menu_unavailable", code: 1) }
            try verifyFocus(input)
            try require(board.changeCount == written, "pasteboard_changed")
            // Each further file gives KakaoTalk a second more to build and to dismiss the sheet.
            let sheetWait = 5 + TimeInterval(items.count - 1)
            let pasted = AXUIElementPerformAction(paste, kAXPressAction as CFString)
            let shown = waitForSheets(sheetWait) { !$0.all.isEmpty }
            guard shown.all.count == 1, let sheet = shown.attached.first else {
                if shown.all.count == 1 { _ = cancel(shown.all[0]) }
                if shown.all.isEmpty && (attr(input, "AXValue") as? String) != "" { throw NSError(domain: "attachment_paste_changed_input", code: 1) }
                throw NSError(domain: shown.all.isEmpty ? (pasted == .success ? "attachment_sheet_unavailable" : "paste_failed") :
                                       shown.all.count > 1 ? "attachment_sheet_ambiguous" : "attachment_sheet_wrong_window", code: 1)
            }
            let nodes = descendants(sheet)
            let buttons = nodes.filter { string($0, "AXRole") == "AXButton" }
            let problem = fileSheetProblem(texts: nodes.filter { string($0, "AXRole") == "AXStaticText" }.map { string($0, "AXValue") },
                                           buttons: buttons.map { string($0, "AXTitle") },
                                           captionFields: nodes.filter { ["AXTextArea", "AXTextField"].contains(string($0, "AXRole")) }.count,
                                           filenames: filenames)
            let sends = buttons.filter { string($0, "AXTitle") == "\(items.count)개 전송" }
            if let problem {
                throw NSError(domain: cancel(sheet) ? problem : "attachment_sheet_cancel_failed", code: 1)
            }
            guard sends.count == 1, supportsPress(sends[0]) else {
                throw NSError(domain: cancel(sheet) ? "attachment_send_button_unavailable" : "attachment_sheet_cancel_failed", code: 1)
            }
            attempted = true
            // KakaoTalk returns kAXErrorCannotComplete here even when it sends; only the cache confirms the part.
            let action = AXUIElementPerformAction(sends[0], kAXPressAction as CFString)
            let closed = waitForSheets(sheetWait) { $0.all.isEmpty }.all.isEmpty
            restored = restorePasteboard(board, backup)
            return ["submission_attempted": true, "action_ok": action == .success, "sheet_closed": closed,
                    "pasteboard_restored": restored == true, "submission_method": "paste_sheet"]
        }
        func submitText() throws -> [String: Any] {
            try watchdog.claim()
            let input = try focusComposer()
            func verifyDraft() throws {
                try verifyFocus(input)
                let value = attr(input, "AXValue") as? String
                try require(value?.utf8.elementsEqual(text.utf8) == true, "input_not_reflected")
            }
            try verifyFocus(input)
            try require((attr(input, "AXValue") as? String) == "", "existing_draft_preserved")
            try require(AXUIElementSetAttributeValue(input, kAXSelectedTextAttribute as CFString, text as CFString) == .success, "input_not_set")
            let deadline = ProcessInfo.processInfo.systemUptime + 2
            let send = try waitForSendButton({
                try verifyDraft()
                return sendButtons(window)
            }, supportsPress: supportsPress, isEnabled: { attr($0, "AXEnabled") as? Bool == true }) {
                let remaining = deadline - ProcessInfo.processInfo.systemUptime
                guard remaining > 0 else { return false }
                RunLoop.current.run(until: Date().addingTimeInterval(min(remaining, 0.1)))
                return true
            }
            try verifyDraft()
            attempted = true
            let action = AXUIElementPerformAction(send, kAXPressAction as CFString)
            var observation = observeInput(attr(input, "AXValue") as? String, text)
            for _ in 0..<20 where observation != .empty {
                RunLoop.current.run(until: Date().addingTimeInterval(0.1))
                observation = observeInput(attr(input, "AXValue") as? String, text)
            }
            return ["submission_attempted": true, "input_cleared": observation == .empty, "input_observation": observation.rawValue,
                    "action_ok": action == .success, "submission_method": "accessibility_press"]
        }
        if attachments.isEmpty {
            let command = readLine()
            watchdog.arm("recheck", seconds: IdentityBudget.recheckLimit)
            try require(command == "submit", "submission_not_authorized")
            try recheck()
            let result = try submitText()
            watchdog.respond(result.merging(identityCheck) { kept, _ in kept })
            if opened && result["input_cleared"] as? Bool == true, let close = attr(window, "AXCloseButton") {
                _ = AXUIElementPerformAction(close as! AXUIElement, kAXPressAction as CFString)
            }
        } else {
            // Attachment parts in order, then the optional caption. The caller journals each part and sends
            // "submit <n>" only after confirming the previous one; end of input stops the session without submitting more.
            let total = attachmentParts.count + (text.isEmpty ? 0 : 1)
            for index in 0..<total {
                guard let command = readLine() else { break }
                watchdog.arm("recheck", part: index, seconds: IdentityBudget.recheckLimit)
                try require(command == "submit \(index)", "submission_not_authorized")
                part = index
                attempted = false
                try recheck()
                let result = index < attachmentParts.count ? try submitAttachments(attachmentParts[index].map { attachments[$0] }) : try submitText()
                watchdog.respond(result.merging(identityCheck) { kept, _ in kept }.merging(["part": index]) { _, new in new })
            }
        }
    }
} catch {
    watchdog.respond(["submission_attempted": attempted, "error": (error as NSError).domain].merging(identityCheck) { kept, _ in kept }
        .merging(part.map { ["part": $0] } ?? [:]) { _, new in new })
    cleanUp()
    exit(1)
}
cleanUp()
