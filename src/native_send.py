"""One-call text submission using the existing durable journal and desktop gate."""
from contextlib import contextmanager, ExitStack
from contextvars import ContextVar
from datetime import datetime, timezone
import json
import os
import signal
from pathlib import Path
import plistlib
import re
import subprocess
import tempfile
import time
import sys
import traceback
import unicodedata
import uuid

from outgoing import account, baseline, cached_members, destination, execute as outgoing, group_room, history_identity, history_titles, validate_text
from send_files import file_info
from send_journal import LOG_SAFE_WORD, Journal, file_hash, safe_restore_error, safe_search_stats
from send_parts import attachment_paths, expectation, match_part, part_expectation, part_indices, plan_parts

# Helper waits, sized for direct-send.swift IdentityBudget: up to 8 s main-window recovery, a 10 s check of an
# already-open window, search-opening up to 10 rows, a 20 s check after opening, and slow rounds past each budget.
PREFLIGHT_TIMEOUT = 90
# Submission: the 10 s identity recheck plus its slow rounds, 2 s send-button wait and 2 s input observation.
SUBMIT_RESULT_TIMEOUT = 30
# One attachment part in the helper: the 10 s identity recheck plus slow rounds, paste, up to 5 s for the
# "파일 전송" sheet and up to 5 s for it to close after the send button. Each further photo in a bundled part
# adds 1 s to each sheet wait in the helper; 5 s here leaves margin.
PART_RESULT_TIMEOUT = 40
PART_RESULT_FILE_TIMEOUT = 5
# A part is confirmed only by its cache row; slow uploads past this window stay unknown and are never resent.
# Each further photo in a bundled part uploads before the one bundle row appears.
ATTACHMENT_CONFIRM_TIMEOUT = 20
ATTACHMENT_CONFIRM_FILE_TIMEOUT = 15
ATTACHMENT_CONFIRM_POLL = 0.5
# Outcomes that later rows cannot turn into a confirmation.
FINAL_NOTES = ('multiple_matches', 'photos_sent_separately')
SEND_TRACE_ID = ContextVar('direct_send_trace', default=None)
PLAN_STATES = ('prepared', 'attempt_started', 'submitted', 'not_submitted', 'unknown', 'expired')


def part_timeouts(part):
    """Helper result and cache confirmation windows for one part, growing with the photos it bundles."""
    extra = max(len(part_indices(part)) - 1, 0)
    return PART_RESULT_TIMEOUT + PART_RESULT_FILE_TIMEOUT * extra, ATTACHMENT_CONFIRM_TIMEOUT + ATTACHMENT_CONFIRM_FILE_TIMEOUT * extra


@contextmanager
def fresh_reader():
    from worker import connection
    from database import Reader, snapshot
    source, key = connection()
    with tempfile.TemporaryDirectory(prefix='kakaotalk-send-check-') as folder:
        reader = Reader(snapshot(source, Path(folder)), key)
        try:
            yield reader
        finally:
            reader.close()


def validate_room_title_hint(value):
    if value is None:
        return None
    if (not isinstance(value, str) or not 1 <= len(value) <= 100 or value != value.strip()
            or any(unicodedata.category(c) == 'Cc' or c in '\u2028\u2029' for c in value)):
        raise ValueError('invalid_room_title_hint')
    return value


def exclusive_history(reader, chat_id, anchors=None):
    """Up to five recent texts of this chat that no other cached chat contains, or the still-exclusive given anchors."""
    candidates = anchors if anchors is not None else [row['message'] for row in reader.query(
        "SELECT message FROM NTChatMessage WHERE chatId=? AND type=1 AND length(message) BETWEEN 8 AND 200 ORDER BY logId DESC LIMIT 50", (chat_id,))]
    exclusive = []
    for text in candidates:
        if not reader.query('SELECT logId FROM NTChatMessage WHERE chatId=? AND type=1 AND message=? LIMIT 1', (chat_id, text)):
            continue
        if not reader.query('SELECT logId FROM NTChatMessage WHERE chatId<>? AND message=? LIMIT 1', (chat_id, text)):
            if text not in exclusive:
                exclusive.append(text)
        if len(exclusive) == 5:
            break
    return exclusive


def history_routing(reader, room, room_id, anchors, title_hint):
    """Route a room whose members cannot be listed by its unique title plus history no other cached chat holds."""
    from worker import room_rows
    if room['name_source'] not in ('chat_name', 'open_link'):
        raise ValueError('room_title_unverifiable')
    # Uniqueness is proven against cached titles, so an app-only title the cache cannot see is no evidence.
    titles = history_titles(room)
    if title_hint is not None and unicodedata.normalize('NFC', title_hint) != titles['title']:
        raise ValueError('room_title_hint_unsupported_for_large_room')
    # A custom display name can hide another room's open-link name.
    candidates = set(titles.values())
    for row in room_rows(reader):
        if row['chatId'] + ':' + row['linkId'] == room_id:
            continue
        if row['chatId'] == room['chatId']:
            raise ValueError('ambiguous_room_identity')
        if any(unicodedata.normalize('NFC', (row[field] or '').strip()) in candidates
               for field in ('display_name', 'chatName', 'linkName')):
            raise ValueError('ambiguous_room_title')
    exclusive = exclusive_history(reader, int(room['chatId']), anchors)
    if anchors is not None and exclusive != anchors:
        raise ValueError('ambiguous_room_identity')
    # One coincidental text is not proof; the helper must see two that no other cached chat holds.
    if len(exclusive) < 2:
        raise ValueError('room_identity_evidence_insufficient')
    return {**titles, 'room_id': room_id, 'identity': 'history', 'identity_anchors': exclusive}


def recipient(reader, room_id, anchors=None, title_hint=None, identity=None):
    """Routing evidence for the helper; identity keeps the verification mode chosen when the send started."""
    from worker import get_room, room_rows, USER_NAME
    room = get_room(reader, room_id)
    title = room['display_name']
    if room['type'] == '5':
        if title_hint is not None:
            raise ValueError('room_title_hint_unsupported_for_self_chat')
        if room['linkId'] != '0' or room['activeMembersCount'] != '1':
            raise ValueError('invalid_self_chat')
        users = reader.query(f'SELECT {USER_NAME} AS name FROM NTUser u WHERE u.userId=? AND u.linkId=0', (int(account(reader)),))
        if len(users) != 1 or not users[0]['name']:
            raise ValueError('self_profile_required')
        return {'title': users[0]['name'], 'members': [users[0]['name']], 'self_chat': True}
    if history_identity(reader, room) if identity is None else identity == 'history':
        if not group_room(room):
            raise ValueError('room_identity_changed')
        return history_routing(reader, room, room_id, anchors, title_hint)
    ids = cached_members(reader, room)
    if ids is None:
        raise ValueError('complete_cached_participants_required')
    names = []
    ambiguous_name = False
    for member in ids:
        users = reader.query(f'SELECT userId,{USER_NAME} AS name FROM NTUser u WHERE u.linkId=?', (int(room['linkId']),))
        matches = [u for u in users if u['userId'] == str(member)]
        if len(matches) != 1 or not matches[0]['name']:
            raise ValueError('participant_profile_required')
        name = matches[0]['name']
        if member != int(account(reader)) and sum(u['name'] == name for u in users) != 1:
            ambiguous_name = True
        names.append(name)
    unnamed = room['name_source'] == 'display_members'
    peers = []
    for row in room_rows(reader):
        if row['chatId'] + ':' + row['linkId'] == room_id:
            continue
        same_members = unnamed and row['linkId'] == room['linkId'] and row['activeMembersCount'] == room['activeMembersCount']
        if same_members:
            try:
                peer_members = plistlib.loads(bytes.fromhex(row['member_ids'] or ''))
                if isinstance(peer_members, list) and all(type(m) is int and m > 0 for m in peer_members):
                    peer_ids = sorted(set(peer_members + [int(account(reader))]))
                    if len(peer_ids) == int(row['activeMembersCount']):
                        same_members = peer_ids == ids
            except (ValueError, plistlib.InvalidFileException):
                pass
        shares_message_history = title_hint is not None and row['chatId'] == room['chatId']
        if row['display_name'] == title or same_members or shares_message_history or (ambiguous_name and row['linkId'] == room['linkId']):
            peers.append(row)
    routing = {'title': title_hint or title, 'members': sorted(names), 'room_id': room_id,
               'member_ids': [str(member) for member in ids]}
    if unnamed and title_hint is None:
        candidates = [name for member, name in zip(ids, names) if member != int(account(reader))]
        if not candidates or any(', ' in name for name in candidates):
            raise ValueError('ambiguous_participant_name')
        routing['candidate_members'] = sorted(candidates)
    if peers or ambiguous_name or title_hint is not None:
        chat_id = int(room['chatId'])
        peer_ids = sorted(set(int(peer['chatId']) for peer in peers))
        if chat_id in peer_ids:
            raise ValueError('ambiguous_room_identity')
        exclusive = exclusive_history(reader, chat_id, anchors)
        if not exclusive or (anchors is not None and exclusive != anchors):
            raise ValueError('ambiguous_room_identity')
        routing['identity_anchors'] = exclusive
    elif anchors:
        raise ValueError('room_identity_changed')
    return routing


def response(plan, **detail):
    state = plan['state']
    return {'request_id': plan['request_id'], 'state': state,
            'effect': 'submitted' if state == 'submitted' else 'none' if state in ('prepared', 'not_submitted', 'expired') else 'unknown',
            'submitted': True if state == 'submitted' else False if state in ('prepared', 'not_submitted', 'expired') else None,
            'delivery_verified': False, 'never_retry_automatically': True, **({'error': plan['failure']} if plan.get('failure') else {}), **({'repeat_of':plan['repeat_of']} if plan.get('repeat_of') else {}), **({'parts':plan['parts']} if plan.get('parts') else {}), **detail}


class DesktopAccessError(ValueError):
    def __init__(self, reason, **detail):
        super().__init__(reason)
        self.detail = detail


def sparekey_call(command, *arguments):
    import shutil
    binary = shutil.which('sparekey') or str(Path.home() / 'Library/Application Support/sparekey/bin/sparekey')
    result = subprocess.run([binary, command, *arguments, '--json'], capture_output=True, text=True, timeout=15)
    data = json.loads(result.stdout)
    if data.get('ok') is not True:
        code = (data.get('error') or {}).get('code') or 'unavailable'
        raise DesktopAccessError('sparekey_' + str(code), **({'retry_after_seconds': 30} if code == 'rate_limited' else {}))
    return data


@contextmanager
def desktop_access():
    status = sparekey_call('status')
    token = None
    detail = {'desktop_initial_state': status.get('state'), 'desktop_unlocked_for_send': False}
    if status.get('state') == 'locked':
        probe = sparekey_call('probe')
        if probe.get('state') == 'locked':
            try:
                probe = sparekey_call('unlock')
            except DesktopAccessError as error:
                if str(error) != 'sparekey_rate_limited':
                    raise
                # Observe only. Never retry a failed unlock or bypass its cooldown.
                try:
                    current = sparekey_call('status')
                    error.detail['desktop_state_after_error'] = current.get('state', 'unknown')
                except Exception:
                    error.detail['desktop_state_after_error'] = 'unknown'
                    error.detail['status_check_failed'] = True
                raise
        if probe.get('state') != 'unlocked':
            raise ValueError('mac_desktop_unlock_not_confirmed')
        token = probe.get('lockToken')
        detail['desktop_unlocked_for_send'] = True
    elif status.get('state') != 'unlocked':
        raise ValueError('mac_desktop_state_unavailable')
    try:
        yield detail
    finally:
        if token:
            restored = sparekey_call('lock', '--lock-token', token)
            detail['desktop_restored_locked'] = restored.get('state') == 'locked'


def log_best_effort(event, fields):
    try:
        line = json.dumps({'event': event, 'ts': datetime.now(timezone.utc).isoformat(timespec='milliseconds').replace('+00:00', 'Z'),
                           'trace_id': SEND_TRACE_ID.get(), **fields()})
        print(line, file=sys.stderr, flush=True)
    except Exception:
        pass


def loggable(detail):
    return {key: value for key, value in detail.items() if key in ('code', 'stage', 'errno', 'reason', 'retry_after_seconds')
            if type(value) in (bool, int, type(None)) or isinstance(value, str) and re.fullmatch(LOG_SAFE_WORD, value)}


def diagnose(error, stage, event='direct_send_failure'):
    detail = {'code': type(error).__name__, 'stage': stage, 'errno': getattr(error, 'errno', None)}
    if isinstance(error, ValueError) and re.fullmatch(r'[a-z][a-z0-9_]{0,99}', str(error)):
        detail['reason'] = str(error)
    if isinstance(error, DesktopAccessError):
        detail.update(error.detail)
    log_best_effort(event, lambda: {**loggable(detail),
                        'frames': [Path(frame.filename).name + ':' + str(frame.lineno) for frame in traceback.extract_tb(error.__traceback__)]})
    return detail


def result_log_fields(result):
    flag = lambda value: value if type(value) in (bool, type(None)) else None
    error = result.get('error') if isinstance(result.get('error'), dict) else {}
    fields = {'state': result.get('state') if result.get('state') in PLAN_STATES else 'unknown',
              'submission_attempted': flag(result.get('submission_attempted')),
              'db_confirmed': flag(result.get('db_confirmed')), 'replayed': result.get('replayed') is True}
    if error:
        fields['error'] = {key: error[key] for key in ('code', 'stage', 'reason')
                           if isinstance(error.get(key), str) and re.fullmatch(LOG_SAFE_WORD, error[key])}
    if 'desktop_unlocked_for_send' in result or 'desktop_restore_error' in result:
        fields['restore'] = {'unlocked_for_send': flag(result.get('desktop_unlocked_for_send')),
                             'restored_locked': flag(result.get('desktop_restored_locked'))}
        if isinstance(result.get('desktop_restore_error'), dict):
            fields['restore']['error'] = safe_restore_error(result['desktop_restore_error'])
    stats = safe_search_stats(result.get('search_stats'))
    if stats:
        fields['search_stats'] = stats
    return fields


def stop_helper(process):
    exited = process.poll() is not None
    # Snapshot owned descendants before termination so a denied group signal cannot orphan kmsg UI work.
    rows = subprocess.check_output(['/bin/ps', '-axo', 'pid=,ppid=,pgid='], text=True).splitlines()
    processes = [(int(pid), int(parent), int(group)) for pid, parent, group in (row.split() for row in rows)]
    children = {pid: parent for pid, parent, _ in processes}
    owned = {process.pid} | {pid for pid, _, group in processes if group == process.pid}
    if exited and not (owned & set(children)):
        return True
    while True:
        found = {pid for pid, parent in children.items() if parent in owned} - owned
        if not found:
            break
        owned.update(found)
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except PermissionError as failure:
        diagnose(failure, 'helper_group_cleanup')
        for pid in owned:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
    process.wait(timeout=5)
    # Any surviving non-zombie actor keeps the gate; never claim that a live UI session is closed.
    remaining = subprocess.check_output(['/bin/ps', '-axo', 'pid=,stat='], text=True).splitlines()
    return not any(int(pid) in owned and not status.startswith('Z') for pid, status in (row.split() for row in remaining))


def confirm_part(chat, account_id, watermark, expected, timeout):
    """Poll own rows sent after this part's watermark until they confirm it or can no longer do so."""
    deadline = time.monotonic() + timeout
    while True:
        with fresh_reader() as current:
            rows = current.query('SELECT logId,msgId,type,message,attachment FROM NTChatMessage WHERE chatId=? AND authorId=? AND logId>? ORDER BY logId,msgId LIMIT 51',
                                 (chat, account_id, watermark))
        if len(rows) > 50:
            return {'state': 'unknown', 'note': 'too_many_candidates'}
        outcome = match_part(expected, rows)
        if outcome['state'] == 'confirmed' or outcome.get('note') in FINAL_NOTES or time.monotonic() >= deadline:
            return outcome
        time.sleep(ATTACHMENT_CONFIRM_POLL)


def send(reader, args):
    scope = SEND_TRACE_ID.set(uuid.uuid4().hex)
    try:
        result = submit(reader, args)
        log_best_effort('direct_send_result', lambda: result_log_fields(result))
        return result
    finally:
        SEND_TRACE_ID.reset(scope)


def submit(reader, args):
    if args.get('user_authorized') is not True:
        raise ValueError('explicit_user_authorization_required')
    paths = attachment_paths(args)
    # With attachments the text is an optional caption sent last as its own message.
    text = '' if paths and args.get('text') is None else args.get('text')
    validate_text(text)
    if (not paths and not text.strip()) or (text and not text.strip()):
        raise ValueError('empty_or_whitespace_message')
    try:
        infos = [file_info(path, 'file') for path in paths]
    except OSError:
        raise ValueError('attachment_unreadable') from None
    kind = 'file' if len(infos) == 1 else 'files' if infos else 'text'
    files = {'file': infos[0]} if kind == 'file' else {'files': infos} if kind == 'files' else {}
    hint = validate_room_title_hint(args.get('room_title_hint'))
    journal = Journal('kakaotalk')
    try:
        prior, payload = journal.inspect(args['request_id'])
    except ValueError:
        prior, payload = None, None
    if payload and payload.get('preparation_failed'):
        if payload['room_id'] != args['room_id'] or payload['text_hash'] != journal.digest(text) or payload.get('file_hash') != file_hash(files):
            raise ValueError('request_id_content_or_authorization_conflict')
        return response(prior, replayed=True)
    try:
        plan = outgoing(reader, 'kakao_prepare_send', {**args, 'text': text, 'kind': kind, 'label': False, '_direct': True,
                                                       **({'path': paths[0]} if kind == 'file' else {'paths': paths} if kind == 'files' else {})})
    except Exception as failure:
        from worker import RoomNotFound
        if not isinstance(failure, (OSError, RuntimeError, RoomNotFound)) and str(failure) != 'No cached account':
            raise
        error = diagnose(failure, 'prepare_preflight')
        plan = journal.prepare(args['request_id'], args['request_id'],
            {'account_id': None, 'room_id': args['room_id'], 'destination': {'room_id':args['room_id'], 'unverified':True},
             'kind':kind, 'text':text, 'baseline':0, 'text_step_required':bool(text), **files,
             'policy':{'version':'exact-v2','label':False}, 'preparation_failed':True})
        if plan['state'] != 'prepared':
            return response(plan, replayed=True)
        recorded = journal.record(args['request_id'], plan['prepare_token'], 'not_submitted',
            {'ui_session_closed': True, 'recipient_fingerprint': plan['recipient_fingerprint'],
             'submission_attempted': False, 'native_observation': {'trace_id': SEND_TRACE_ID.get(), 'submission_attempted': False}},
            allow_prepared=True, cleanup=False, failure=error, prepared_only=True)
        return response(recorded, submission_attempted=False, desktop_gate_owned=recorded['desktop_gate_owned'], desktop_busy=recorded['desktop_busy'])
    if plan['state'] != 'prepared':
        return response(plan, replayed=True)
    journal = Journal('kakaotalk')
    try:
        expected = recipient(reader, args['room_id'], None, hint)
        identity = expected.get('identity', 'members')
        frozen = destination(reader, args['room_id'], identity)
        account_id = account(reader)
        snapshots = plan.get('files') or ([plan['file']] if plan.get('file') else [])
        expectations = [expectation(snapshot) for snapshot in snapshots]
        for snapshot in snapshots:
            # A reused snapshot keeps its old mtime; refresh it so no age-based cleanup removes it mid-send.
            os.utime(snapshot['path'])
    except Exception as failure:
        error = diagnose(failure, 'prepare_preflight')
        recorded = journal.record(args['request_id'], plan['prepare_token'], 'not_submitted',
            {'ui_session_closed': True, 'recipient_fingerprint': plan['recipient_fingerprint'],
             'submission_attempted': False, 'native_observation': {'trace_id': SEND_TRACE_ID.get(), 'submission_attempted': False}},
            allow_prepared=True, cleanup=False, failure=error, prepared_only=True)
        return response(recorded, submission_attempted=False, desktop_gate_owned=recorded['desktop_gate_owned'], desktop_busy=recorded['desktop_busy'], error=error)
    from worker import pair
    def revalidate(_):
        with fresh_reader() as current:
            if account(current) != account_id or destination(current, args['room_id'], identity) != frozen or recipient(current, args['room_id'], expected.get('identity_anchors'), hint, identity) != expected:
                raise ValueError('recipient_changed_since_preparation')
            return baseline(current, pair(args['room_id'])[0])
    process = None
    claimed = False
    attempted = False
    outcome = 'not_submitted'
    confirmed = False
    error = None
    action = {}
    access = ExitStack()
    stage = 'recipient_revalidation'
    closed = True
    answered = False
    parts = plan_parts(snapshots, expectations, text) if snapshots else None
    commanded = set()
    try:
        plan = journal.begin(args['request_id'], plan['prepare_token'], plan['recipient_fingerprint'],
                             {'thread_id': 'direct-text-' + args['request_id']}, revalidate, direct=True)
        claimed = True
        if parts:
            stage = 'part_journal'
            journal.progress(args['request_id'], plan['prepare_token'], parts)
        stage = 'desktop_access'
        action = access.enter_context(desktop_access())
        stage = 'helper_spawn'
        process = subprocess.Popen([str(Path(__file__).resolve().parents[1] / 'bin/direct-send')],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, start_new_session=True)
        stage = 'helper_preflight'
        closed = False
        items = [{'path': snapshot['path'], 'filename': snapshot['filename'], 'bytes': snapshot['bytes']} for snapshot in snapshots]
        # The helper pastes each part's attachments together and answers "submit <part>" with that part only.
        grouping = {'attachments': items, 'parts': [part_indices(part) for part in parts if part['kind'] != 'text']} if items else {}
        process.stdin.write(json.dumps({**expected, 'text': text, **grouping}, ensure_ascii=False) + '\n')
        process.stdin.flush()
        # Bound both chat opening and the handshake without replaying a partial helper.
        import select
        if not select.select([process.stdout], [], [], PREFLIGHT_TIMEOUT)[0]:
            raise TimeoutError('direct_send_preflight_timeout')
        ready = json.loads(process.stdout.readline())
        answered = True
        stats = safe_search_stats(ready.get('search_stats'))
        if stats:
            action['search_stats'] = stats
        if ready.get('ready') is not True:
            action.update({key: value for key, value in ready.items() if key in ('identity_check',)})
            # The helper cannot submit before this process writes the submit command.
            attempted = False
            error = ready.get('error')
            outcome = 'not_submitted' if attempted is False else 'unknown'
        elif parts:
            for number, part in enumerate(parts):
                stage = 'recipient_recheck'
                watermark = revalidate(None)
                stage = 'part_journal'
                part['state'] = 'attempting'
                journal.progress(args['request_id'], plan['prepare_token'], parts)
                stage = 'submit_command'
                commanded.add(number)
                answered = False
                process.stdin.write('submit %d\n' % number)
                process.stdin.flush()
                stage = 'helper_result'
                result_timeout, confirm_timeout = part_timeouts(part)
                if not select.select([process.stdout], [], [], result_timeout)[0]:
                    raise TimeoutError('direct_send_part_timeout')
                result = json.loads(process.stdout.readline())
                answered = True
                action.update({key: result[key] for key in ('identity_check',) if key in result})
                part.update({key: result[key] for key in ('action_ok', 'sheet_closed', 'pasteboard_restored') if key in result})
                error = result.get('error')
                if result.get('submission_attempted') is False:
                    part.update(state='failed', submission_attempted=False, note=error if isinstance(error, str) else 'not_submitted')
                    break
                if result.get('submission_attempted') is not True or result.get('part') != number:
                    part.update(state='unknown', note='helper_result_unclear')
                    break
                part['submission_attempted'] = True
                stage = 'cache_confirmation'
                part.update(confirm_part(pair(args['room_id'])[0], account_id, watermark,
                                         part_expectation(part, expectations, text), confirm_timeout))
                stage = 'part_journal'
                journal.progress(args['request_id'], plan['prepare_token'], parts)
                if part['state'] != 'confirmed':
                    break
        else:
            stage = 'recipient_recheck'
            watermark = revalidate(None)
            stage = 'submit_command'
            attempted = None
            outcome = 'unknown'
            answered = False
            process.stdin.write('submit\n')
            process.stdin.flush()
            stage = 'helper_result'
            try:
                stdout, _ = process.communicate(timeout=SUBMIT_RESULT_TIMEOUT)
            except subprocess.TimeoutExpired as late:
                # A not-submitted answer in time (the helper's or its watchdog's) stays true while the helper restores
                # the app: once written, the helper can no longer submit. Anything else stays unknown.
                line, complete, _ = (late.output or b'').partition(b'\n')
                try:
                    early = json.loads(line.decode('utf-8')) if complete else None
                except ValueError:
                    raise late from None
                if not isinstance(early, dict) or early.get('submission_attempted') is not False:
                    raise
                stdout = json.dumps(early)
            result = json.loads(stdout.strip())
            action.update({key:result.get(key) for key in ('action_ok','input_cleared','input_observation','identity_check')})
            attempted = result.get('submission_attempted')
            error = result.get('error')
            if attempted is False:
                outcome = 'not_submitted'
            elif attempted is True:
                stage = 'cache_confirmation'
                for _ in range(12):
                    with fresh_reader() as current:
                        rows = current.query('SELECT logId FROM NTChatMessage WHERE chatId=? AND authorId=? AND logId>? AND type=1 AND message=? LIMIT 2',
                                             (pair(args['room_id'])[0], account_id, watermark, args['text']))
                    if len(rows) == 1:
                        outcome, confirmed = 'submitted', True
                        break
                    if len(rows) > 1:
                        break
                    time.sleep(0.25)
                if not confirmed and not error:
                    error = 'submission_unconfirmed_do_not_resend'
    except Exception as failure:
        error = diagnose(failure, stage)
        outcome = 'not_submitted' if attempted is False else 'unknown'
    finally:
        if process and answered:
            # The helper answers before restoring windows and search; ending the command stream lets it finish them.
            # A helper that has not answered its last command may still act on it, so it gets no grace.
            try:
                process.stdin.close()
                process.wait(timeout=15)
            except (OSError, ValueError, subprocess.TimeoutExpired):
                pass
        if process:
            try:
                closed = stop_helper(process)
            except Exception as failure:
                error = diagnose(failure, 'helper_cleanup')
                closed = False
            for stream in (process.stdin, process.stdout):
                try:
                    stream.close()
                except OSError:
                    pass
        try:
            access.close()
        except Exception as failure:
            action['desktop_restore_error'] = diagnose(failure, 'desktop_restore', 'desktop_restore_failure')
    if parts:
        for number, part in enumerate(parts):
            if part['state'] == 'attempting':
                part['state'] = 'unknown' if number in commanded else 'pending'
        # Every part confirmed is submitted; an action that may have happened is unknown; none at all is not_submitted.
        if all(part['state'] == 'confirmed' for part in parts):
            outcome, confirmed, attempted = 'submitted', True, True
        elif any(part['state'] in ('confirmed', 'unknown') for part in parts):
            outcome, attempted = 'unknown', True if any(part.get('submission_attempted') for part in parts) else None
            error = error or 'submission_unconfirmed_do_not_resend'
        else:
            outcome, attempted = 'not_submitted', False
    if not closed:
        return response(plan, submission_attempted=attempted, error=error or {'code':'helper_still_running','stage':'helper_cleanup'},
                        desktop_gate_owned=True, desktop_busy=True, reconciliation_required=True)
    if isinstance(error, str):
        error = {'code':'helper_failure','stage':stage, **({'reason':error} if re.fullmatch(r'[a-z][a-z0-9_]{0,99}', error) else {})}
    recorded = journal.record(args['request_id'], plan['prepare_token'], outcome,
        {'ui_session_closed': True, 'recipient_fingerprint': plan['recipient_fingerprint'],
         'recipient_matches': confirmed, 'content_matches': confirmed, 'pending_or_failed': False,
         'matching_attempts': 1 if confirmed else 0, 'submission_attempted': attempted,
         'native_observation': {**action, 'submission_attempted': attempted, 'db_confirmed': confirmed, 'trace_id': SEND_TRACE_ID.get()}},
        allow_prepared=True, cleanup=False,
        failure=error, prepared_only=not claimed, parts=parts)
    return response(recorded, desktop_gate_owned=recorded['desktop_gate_owned'], desktop_busy=recorded['desktop_busy'], submission_attempted=attempted, db_confirmed=confirmed, error=error, **action)
