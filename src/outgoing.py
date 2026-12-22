"""Local send plans; UI delivery is performed by the skill through Computer Use."""
import hashlib
import json
import os
import plistlib
from dataclasses import dataclass
from pathlib import Path
import re
import sqlite3
import stat
import time
import unicodedata
from send_journal import Journal
from send_files import file_info, snapshot_file

MARKER = '[AI발신]'
LIMIT = 100 * 1024 * 1024


def validate_text(text):
    if not isinstance(text, str) or '\x00' in text or len(text) > 9900:
        raise ValueError('text must be a string without NUL, up to 9900 characters')


def labeled(text):
    validate_text(text)
    return text if text.split('\n', 1)[0] == MARKER else MARKER + '\n' + text


@dataclass(frozen=True)
class PlanPolicy:
    version: str
    label: bool

    @classmethod
    def resolve(cls, plan, args):
        if 'label' in args and type(args['label']) is not bool:
            raise ValueError('label must be a boolean when provided')
        if plan is None:
            return cls('exact-v2', args.get('label', False))
        stored = plan.get('policy', {'version': 'legacy-v1', 'label': True})
        if not isinstance(stored, dict):
            raise ValueError('Invalid stored plan policy')
        version = stored.get('version')
        label = stored.get('label', version == 'legacy-v1')
        if version not in ('legacy-v1', 'exact-v2') or type(label) is not bool or (version == 'legacy-v1' and not label):
            raise ValueError('Invalid stored plan policy')
        if 'label' in args and args['label'] != label:
            raise ValueError('request_id already belongs to a different label policy')
        return cls(version, label)

    def body(self, text):
        if self.version == 'legacy-v1':
            return labeled(text) if text else MARKER
        validate_text(text)
        if not self.label:
            return text
        if not text:
            raise ValueError('label=true requires a nonempty caption; captionless attachments have no text step')
        return labeled(text)

    def metadata(self):
        return {'version': self.version, 'label': self.label}


def account(reader):
    rows = reader.query('SELECT userId FROM NTChatContext LIMIT 1')
    if not rows:
        raise ValueError('No cached account')
    return rows[0]['userId']


def baseline(reader, chat):
    return reader.query('SELECT COALESCE(MAX(logId),0) AS id FROM NTChatMessage WHERE chatId=?', (chat,))[0]['id']


def listed_members(room):
    """Member ids the cache lists for a room, or None when the list is unreadable."""
    try:
        members = plistlib.loads(bytes.fromhex(room['member_ids'] or ''))
    except (ValueError, plistlib.InvalidFileException):
        return None
    if not isinstance(members, list) or any(type(m) is not int or m <= 0 for m in members):
        return None
    return members


def cached_members(reader, room):
    """Every member id including the account, or None when the cache does not list all of them."""
    members = listed_members(room)
    if members is None:
        return None
    ids = sorted(set(members + [int(account(reader))]))
    return ids if len(ids) == int(room['activeMembersCount']) else None


def group_room(room):
    """A readable group or open chat of three or more; never self chat or a direct chat, even without its profile."""
    return (room['type'] != '5' and room['direct_member'] in (None, '0') and int(room['activeMembersCount']) > 2
            and listed_members(room) is not None)


def history_identity(reader, room):
    """Group and open chats whose cache lists fewer members than the room has are identified by title and history."""
    return group_room(room) and len(set(listed_members(room) + [int(account(reader))])) < int(room['activeMembersCount'])


def history_titles(room):
    """The primary search term and, for a renamed open chat, its other exact window title."""
    title = unicodedata.normalize('NFC', room['display_name'])
    link = unicodedata.normalize('NFC', (room['linkName'] or '').strip())
    titles = {'title': title}
    if room['linkId'] != '0' and link and link != title:
        titles['link_title'] = link
    return titles


def destination(reader, room_id, identity=None):
    """The frozen recipient. Prepared plans and the CUA path keep the member snapshot; the native send passes
    'history' for rooms it verifies by title and room history, whose member counts change during a send."""
    from worker import get_room
    room = get_room(reader, room_id)
    if identity == 'history':
        return {'room_id': room_id, 'identity': 'history', **history_titles(room)}
    return {'room_id': room_id, 'member_ids': room.get('member_ids'),
            'member_count': room.get('activeMembersCount')}


def legacy_records(reader):
    path = Path.home() / '.codex/plugins/data/kakaotalk/outgoing.sqlite3'
    if not path.exists():
        return []
    records = []
    with sqlite3.connect(path.as_uri() + '?mode=ro', uri=True) as db:
        for row in db.execute('SELECT payload FROM plans'):
            plan = json.loads(row[0])
            if plan['account_id'] != account(reader):
                continue
            try:
                target = destination(reader, plan['room_id'])
            except ValueError:
                target = {'room_id': plan['room_id'], 'member_ids': None, 'member_count': None}
            records.append((plan['request_id'], {**plan, 'destination': target,
                            'baseline': plan['baseline_log_id'], 'text_step_required': bool(plan['text'])},
                            plan['state'], plan['created_at']))
    return records


def execute(reader, name, args):
    from worker import pair, attachment, media_name
    journal = Journal('kakaotalk', now=time.time)
    key = args.get('request_id')
    if name == 'kakao_prepare_send':
        # Import only on a requested mutation; ordinary cache/status reads never migrate state.
        journal.seed_legacy(legacy_records(reader))
        try:
            _, stored = journal.inspect(key)
        except ValueError:
            stored = None
        policy = PlanPolicy.resolve(stored, args)
        kind = args.get('kind', 'text')
        # 'files' is an ordered 2-10 file direct send; prepared Computer Use plans stay one file each.
        if kind not in ('text', 'file', 'photo') and not (kind == 'files' and args.get('_direct')):
            raise ValueError('invalid_send_kind')
        text = args.get('text', '')
        if not isinstance(text, str) or (kind == 'text' and not text.strip()) or (text and not text.strip()):
            raise ValueError('empty_or_whitespace_message')
        if kind == 'text' and args.get('path'):
            raise ValueError('text_send_cannot_include_file')
        target = destination(reader, args.get('room_id'))
        if kind == 'files':
            paths = args.get('paths')
            if not isinstance(paths, list) or not 2 <= len(paths) <= 10:
                raise ValueError('attachment_paths_requires_1_to_10_paths')
            files = {'files': [snapshot_file(path, 'file', journal.root) for path in paths]}
        else:
            files = {}
        file = snapshot_file(args.get('path'), kind, journal.root) if kind in ('file', 'photo') else None
        payload = {'account_id': account(reader), 'room_id': args['room_id'], 'destination': target,
                   'kind': kind, 'text': policy.body(text), 'policy': policy.metadata(), 'file': file, **files,
                   'text_step_required': bool(policy.body(text)), 'baseline': baseline(reader, pair(args['room_id'])[0])}
        return journal.prepare(key, args.get('authorization_id') or key, payload, args.get('repeat_of'), replace_unclaimed=args.get('_direct', False), retry_not_submitted=args.get('_direct', False))
    try:
        current, payload = journal.inspect(key)
    except ValueError:
        if name != 'kakao_check_send':
            raise
        legacy = next((record for record in legacy_records(reader) if record[0] == key), None)
        if not legacy:
            raise ValueError('unknown_request_id')
        _, payload, state, created = legacy
        current = {'request_id': key, 'state': state, 'legacy_plan': True,
                   'may_begin': False, 'delivery_verified': False, 'tool_sent_message': False}
    if payload.get('preparation_failed'):
        if name != 'kakao_check_send':
            raise ValueError('preparation_failed_never_begin')
        return {**current, 'text_matches':[], 'file_candidates':[], 'file_name_matches':[],
                'photo_candidates':[], 'truncated':False, 'ambiguous_text_candidates':False}
    if payload['account_id'] != account(reader):
        raise ValueError('active_account_changed_stop_this_send')
    if name == 'kakao_reconcile_send':
        candidates = execute(reader, 'kakao_check_send', {'request_id': key})
        if candidates['truncated'] or candidates['text_matches'] or candidates['file_candidates'] or candidates['photo_candidates']:
            raise ValueError('outgoing_candidates_require_manual_investigation')
        return journal.reconcile_user_confirmation(key, args.get('confirmation_id'))
    if name == 'kakao_begin_send':
        def revalidate(plan):
            if destination(reader, plan['room_id']) != plan['destination']:
                raise ValueError('recipient_changed_since_preparation')
            if plan.get('file') and file_info(plan['file']['path'], plan['kind']) != plan['file']:
                raise ValueError('attachment_changed_since_preparation')
            return baseline(reader, pair(plan['room_id'])[0])
        return journal.begin(key, args.get('prepare_token'), args.get('recipient_fingerprint'), args.get('executor'), revalidate)
    if name == 'kakao_record_send':
        return journal.record(key, args.get('prepare_token'), args.get('outcome'), args)
    if name != 'kakao_check_send':
        raise ValueError('unknown_outgoing_operation')
    rows = reader.query('''SELECT logId,msgId,type,message,attachment FROM NTChatMessage
        WHERE chatId=? AND authorId=? AND logId>? ORDER BY logId,msgId LIMIT 201''',
        (pair(payload['room_id'])[0], payload['account_id'], payload['baseline']))
    texts, files, photos, named_files = [], [], [], []
    for row in rows[:200]:
        mid = row['logId'] + ':' + row['msgId']
        matches_text = (journal.digest(row['message']) == payload['text_hash'] if 'text_hash' in payload else
                        bool(payload.get('text')) and row['message'] == payload['text'])
        if row['type'] == '1' and matches_text:
            texts.append(mid)
        if row['type'] == '18':
            files.append(mid)
            if payload.get('file') and media_name(attachment(row['attachment'])) == payload['file']['filename']:
                named_files.append(mid)
        if row['type'] in ('2', '27'):
            photos.append(mid)
    return {**current, 'text_matches': texts, 'file_candidates': files, 'file_name_matches': named_files, 'photo_candidates': photos,
            'truncated': len(rows) > 200, 'ambiguous_text_candidates': len(texts) > 1,
            'next_step': 'Cache candidates are not receipts or attachment identity proof. Inspect exact recipient/content and pending/failure UI. Never retry automatically.'}
