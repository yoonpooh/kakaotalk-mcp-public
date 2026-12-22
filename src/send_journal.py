"""Local intent journal and cooperative desktop gate. Never operates an app or sends.

The schema is shared with Messages. SQLite serializes independent processes;
the persistent gate intentionally survives a crashed executor without an auto lease.
CUA and executor-setting attestations still belong to the trusted Codex host.
"""
from contextlib import contextmanager
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import sqlite3
import stat
import time

REQUIREMENTS = {'model': 'gpt-6-luna', 'reasoning': 'low',
                'transport': 'codex_computer_use', 'same_mac_required': True,
                'settings_verified_by': 'host', 'server_launches_executor': False}
ACTIVE = ('attempt_started', 'unknown')
TTL = 900


def identifier(value):
    if not isinstance(value, str) or not re.fullmatch(r'[A-Za-z0-9_:-]{8,200}', value):
        raise ValueError('invalid_request_identifier')
    return value


def compact(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(',', ':'))


def file_hash(payload):
    # One file keeps the single-file plan's plain digest; an ordered multi-file send binds the digest list.
    if payload.get('files'):
        return [file['sha256'] for file in payload['files']]
    return (payload.get('file') or {}).get('sha256')


PART_STATES = ('pending', 'attempting', 'confirmed', 'failed', 'unknown')


def safe_search_stats(stats):
    if not isinstance(stats, dict):
        return {}
    return {key: value for key, value in stats.items()
            if key in ('polls', 'tables', 'rows', 'titled_rows', 'matches')
            and type(value) is int and 0 <= value <= 10000}


LOG_SAFE_WORD = r'[A-Za-z][A-Za-z0-9_]{0,99}'


def safe_restore_error(detail):
    return {key: detail[key] for key, pattern in (('code', LOG_SAFE_WORD), ('reason', r'[a-z][a-z0-9_]{0,99}'))
            if isinstance(detail.get(key), str) and re.fullmatch(pattern, detail[key])}


def sized_digest(source):
    fields = {}
    if type(source.get('bytes')) is int and source['bytes'] >= 0:
        fields['bytes'] = source['bytes']
    if isinstance(source.get('sha256'), str) and re.fullmatch(r'[a-f0-9]{64}', source['sha256']):
        fields['sha256'] = source['sha256']
    return fields


def safe_parts(parts):
    """Bounded part metadata only: no paths, filenames or message text."""
    safe = []
    for part in parts[:11]:
        entry = {'kind': part.get('kind') if part.get('kind') in ('file', 'photos', 'text') else 'unknown',
                 'state': part.get('state') if part.get('state') in PART_STATES else 'unknown'}
        for key in ('index', 'position'):
            if type(part.get(key)) is int and part[key] >= 0:
                entry[key] = part[key]
        entry.update(sized_digest(part))
        # A bundled photos part names the attachment indices it covers and each file's size and digest.
        if isinstance(part.get('indices'), list) and all(type(index) is int and index >= 0 for index in part['indices']):
            entry['indices'] = part['indices'][:10]
        if isinstance(part.get('files'), list):
            entry['files'] = [sized_digest(file) for file in part['files'][:10] if isinstance(file, dict)]
        message_id = part.get('message_id')
        entry['message_id'] = message_id if isinstance(message_id, str) and re.fullmatch(r'\d{1,19}:\d{1,19}', message_id) else None
        entry['evidence'] = part.get('evidence') if part.get('evidence') in ('file', 'photo', 'photos', 'text') else None
        if isinstance(part.get('note'), str) and re.fullmatch(r'[a-z][a-z0-9_]{0,99}', part['note']):
            entry['note'] = part['note']
        for key in ('submission_attempted', 'action_ok', 'sheet_closed', 'pasteboard_restored'):
            if key in part and type(part[key]) in (bool, type(None)):
                entry[key] = part[key]
        safe.append(entry)
    return safe


class Journal:
    def __init__(self, app, directory=None, now=time.time):
        self.app = app
        self.root = Path(directory or os.environ.get('CUA_SEND_STATE_DIR') or
                         Path.home() / '.codex/plugins/data/computer-use-send')
        self.path = self.root / 'journal.sqlite3'
        self.now = now

    @contextmanager
    def open(self, write=False):
        if write:
            self.root.mkdir(parents=True, exist_ok=True, mode=0o700)
            if self.root.is_symlink():
                raise ValueError('unsafe_journal_directory')
            self.root.chmod(0o700)
            fd = os.open(self.path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
            try:
                if not stat.S_ISREG(os.fstat(fd).st_mode):
                    raise ValueError('unsafe_journal_file')
                os.fchmod(fd, 0o600)
            finally:
                os.close(fd)
            db = sqlite3.connect(self.path, timeout=5)
            db.execute('PRAGMA secure_delete=ON')
        else:
            if not self.path.exists():
                raise ValueError('unknown_request_id')
            db = sqlite3.connect(self.path.as_uri() + '?mode=ro', uri=True, timeout=5)
        db.row_factory = sqlite3.Row
        try:
            if write:
                db.executescript('''CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY,value TEXT NOT NULL);
                  CREATE TABLE IF NOT EXISTS plans (
                    id TEXT PRIMARY KEY,app TEXT NOT NULL,fingerprint TEXT NOT NULL,
                    authorization TEXT NOT NULL,payload TEXT NOT NULL,state TEXT NOT NULL,
                    created REAL NOT NULL,expires REAL NOT NULL,executor TEXT);
                  CREATE TABLE IF NOT EXISTS aliases (id TEXT PRIMARY KEY,plan_id TEXT NOT NULL);
                  CREATE TABLE IF NOT EXISTS native_claims (id TEXT PRIMARY KEY,fingerprint TEXT NOT NULL);
                  CREATE INDEX IF NOT EXISTS plan_fingerprint ON plans(app,fingerprint);
                  CREATE INDEX IF NOT EXISTS plan_authorization ON plans(app,authorization);''')
                db.execute('BEGIN IMMEDIATE')
                db.execute("INSERT OR IGNORE INTO meta VALUES ('salt',?)", (secrets.token_hex(32),))
                db.execute("INSERT OR IGNORE INTO meta VALUES ('desktop_owner','')")
            self.salt = bytes.fromhex(db.execute("SELECT value FROM meta WHERE key='salt'").fetchone()[0])
            yield db
            if write:
                db.commit()
        finally:
            db.close()

    def digest(self, value):
        return hmac.new(self.salt, compact(value).encode(), hashlib.sha256).hexdigest()

    def key(self, request_id):
        return self.app + ':' + identifier(request_id)

    def find(self, db, request_id):
        key = self.key(request_id)
        row = db.execute('SELECT * FROM plans WHERE id=?', (key,)).fetchone()
        if row is None:
            row = db.execute('SELECT p.* FROM aliases a JOIN plans p ON p.id=a.plan_id WHERE a.id=?', (key,)).fetchone()
        if row is None:
            raise ValueError('unknown_request_id')
        return row

    def token(self, row):
        return self.digest(['prepare_token', row['id'], row['fingerprint'], row['created']])

    def check_token(self, row, value):
        if not isinstance(value, str) or not hmac.compare_digest(self.token(row), value):
            raise ValueError('invalid_prepare_token')

    def scrub(self, payload):
        # Keep only pseudonymous query anchors and keyed fingerprints for recovery.
        return {k: payload[k] for k in ('account_id', 'room_id', 'kind', 'baseline',
                                       'recipient_fingerprint', 'text_hash', 'file_hash', 'policy', 'text_step_required', 'repeat_of', 'failure', 'preparation_failed', 'native_observation', 'parts') if k in payload}

    def maintain(self, db):
        for row in db.execute("SELECT * FROM plans WHERE (state='prepared' AND expires<?) OR (state='attempt_started' AND created<?)",
                              (self.now(), self.now() - 86400)).fetchall():
            state = 'expired' if row['state'] == 'prepared' else 'unknown'
            db.execute('UPDATE plans SET state=?,payload=? WHERE id=?',
                       (state, compact(self.scrub(json.loads(row['payload']))), row['id']))
        # An abandoned/unknown gate is never automatically released by age or restart.

    def cleanup_files(self, db):
        referenced = set()
        for row in db.execute("SELECT payload FROM plans WHERE state IN ('prepared','attempt_started')"):
            payload = json.loads(row[0])
            for file in [payload.get('file')] + (payload.get('files') or []):
                if file:
                    referenced.add(file['path'])
        directory = self.root / 'attachments'
        if directory.is_symlink():
            raise ValueError('unsafe_attachment_directory')
        directory = directory.resolve()
        if directory.exists():
            for folder in directory.iterdir():
                if folder.is_symlink() or not folder.is_dir():
                    continue
                for path in folder.iterdir():
                    if not path.is_symlink() and path.is_file() and str(path) not in referenced and self.now() - path.stat().st_mtime > TTL:
                        path.unlink()
                if not any(folder.iterdir()):
                    folder.rmdir()

    def view(self, db, row, include_token=False):
        payload = json.loads(row['payload'])
        owner = db.execute("SELECT value FROM meta WHERE key='desktop_owner'").fetchone()[0]
        state = 'expired' if row['state'] == 'prepared' and self.now() > row['expires'] else row['state']
        result = {**payload, 'request_id': row['id'].split(':', 1)[1], 'state': state,
                  'created_at': row['created'], 'expires_at': row['expires'],
                  'may_begin': state == 'prepared', 'desktop_gate_owned': owner == row['id'],
                  'desktop_busy': bool(owner), 'sent': False if state == 'prepared' else None,
                  'tool_sent_message': False, 'delivery_verified': False, 'recipient_read': None,
                  'execution_requirements': REQUIREMENTS,
                  'next_step': 'Only the host-created dedicated same-Mac Codex CUA executor may claim once. '
                    'Preserve drafts. Never resend an uncertain attempt. Record the UI outcome and close the executor.'}
        if db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='user_reconciliations'").fetchone():
            audit = db.execute('SELECT confirmation_id,previous_state,new_state,recorded_at FROM user_reconciliations WHERE plan_id=?', (row['id'],)).fetchone()
            if audit:
                result['user_reconciliation'] = dict(audit)
                result['resolution_basis'] = 'operator_recorded_explicit_user_confirmation'
                result['sent'] = False
                result['next_step'] = 'User-confirmed not submitted. Never resubmit this ID. A new explicitly authorized request needs a new request_id and repeat_of pointing to this canonical ID.'
        if include_token:
            result['prepare_token'] = self.token(row)
        return result

    def reconcile_user_confirmation(self, request_id, confirmation_id):
        identifier(confirmation_id)
        if not re.fullmatch(r'[A-Za-z0-9_-]{8,100}', confirmation_id):
            raise ValueError('invalid_confirmation_id')
        path = self.root / 'reconciliation-approvals' / (confirmation_id + '.json')
        if path.parent.is_symlink():
            raise ValueError('unsafe_confirmation_directory')
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        except FileNotFoundError:
            raise ValueError('operator_recorded_user_confirmation_required')
        with os.fdopen(fd) as source:
            info = os.fstat(source.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077 or info.st_size > 8192:
                raise ValueError('unsafe_confirmation_file')
            approval = json.load(source)
        required = ('confirmation_id', 'request_id', 'account_id', 'room_id', 'recipient_fingerprint',
                    'text_hash', 'source_reference', 'confirmed_at', 'user_quote', 'confirmed_by')
        if not isinstance(approval, dict) or any(not isinstance(approval.get(key), str) or not approval[key].strip() for key in required):
            raise ValueError('invalid_user_confirmation')
        if approval.get('outcome') != 'not_submitted' or approval['confirmation_id'] != confirmation_id or approval['request_id'] != request_id:
            raise ValueError('confirmation_scope_mismatch')
        with self.open(write=True) as db:
            row = self.find(db, request_id)
            if row['id'] != self.key(request_id):
                raise ValueError('canonical_request_id_required')
            payload = json.loads(row['payload'])
            if any(approval[key] != str(payload.get(key)) for key in ('account_id', 'room_id', 'recipient_fingerprint', 'text_hash')):
                raise ValueError('confirmation_scope_mismatch')
            if db.execute("SELECT value FROM meta WHERE key='desktop_owner'").fetchone()[0]:
                raise ValueError('desktop_busy_reconcile_existing_executor')
            db.execute("""CREATE TABLE IF NOT EXISTS user_reconciliations (
                confirmation_id TEXT PRIMARY KEY, plan_id TEXT NOT NULL UNIQUE,
                approval TEXT NOT NULL, previous_state TEXT NOT NULL, new_state TEXT NOT NULL,
                recorded_at REAL NOT NULL)""")
            previous = db.execute('SELECT * FROM user_reconciliations WHERE confirmation_id=? OR plan_id=?', (confirmation_id, row['id'])).fetchone()
            if previous:
                if previous['confirmation_id'] != confirmation_id or previous['plan_id'] != row['id'] or previous['approval'] != compact(approval) or row['state'] != 'not_submitted':
                    raise ValueError('reconciliation_conflict')
            else:
                if row['state'] != 'unknown':
                    raise ValueError('only_closed_unknown_can_be_reconciled')
                db.execute('INSERT INTO user_reconciliations VALUES(?,?,?,?,?,?)',
                           (confirmation_id, row['id'], compact(approval), row['state'], 'not_submitted', self.now()))
                db.execute("UPDATE plans SET state='not_submitted' WHERE id=?", (row['id'],))
            result = self.view(db, self.find(db, request_id))
            result['effect'] = 'none'
            result['replayed'] = previous is not None
            return result

    def prepare(self, request_id, authorization_id, payload, repeat_of=None, *, replace_unclaimed=False, retry_not_submitted=False):
        key = self.key(request_id)
        authorization_id = identifier(authorization_id)
        with self.open(write=True) as db:
            self.maintain(db)
            if db.execute('SELECT 1 FROM native_claims WHERE id=?', (key,)).fetchone():
                raise ValueError('native_attempt_owned_never_fallback_to_cua')
            payload = dict(payload)
            payload['recipient_fingerprint'] = self.digest([self.app, payload['account_id'], payload['destination']])
            payload['text_hash'] = self.digest(payload['text'])
            payload['file_hash'] = file_hash(payload)
            fingerprint = self.digest([payload['recipient_fingerprint'], payload['kind'],
                                       payload['text_hash'], payload['file_hash']])
            auth = self.digest(authorization_id)
            try:
                old = self.find(db, request_id)
            except ValueError:
                old = None
            if old:
                if old['fingerprint'] != fingerprint:
                    raise ValueError('request_id_content_or_authorization_conflict')
                return self.view(db, old, True)
            old_auth = db.execute('SELECT * FROM plans WHERE app=? AND authorization=? LIMIT 1', (self.app, auth)).fetchone()
            if old_auth and old_auth['fingerprint'] != fingerprint:
                raise ValueError('authorization_already_bound_to_other_content')
            if old_auth and old_auth['state'] != 'expired':
                db.execute('INSERT INTO aliases VALUES (?,?)', (key, old_auth['id']))
                return self.view(db, old_auth, True)
            self.refuse_beside_uncertain(db, payload)
            prior = db.execute("SELECT * FROM plans WHERE app=? AND fingerprint=? AND state!='expired' ORDER BY CASE WHEN state IN ('attempt_started','unknown') THEN 0 WHEN state='prepared' THEN 1 ELSE 2 END,created DESC,id DESC LIMIT 1",
                               (self.app, fingerprint)).fetchone()
            if prior:
                if prior['state'] in ACTIVE:
                    raise ValueError('prior_attempt_uncertain_do_not_resend')
                if prior['state'] == 'prepared':
                    if replace_unclaimed and prior['executor'] is None:
                        if db.execute("SELECT 1 FROM plans WHERE app=? AND fingerprint=? AND state IN ('submitted','attempt_started','unknown')", (self.app, fingerprint)).fetchone():
                            raise ValueError('prior_attempt_uncertain_do_not_resend')
                        # A new explicit direct intent invalidates unclaimed plans, never submits their IDs.
                        for unclaimed in db.execute("SELECT id,payload FROM plans WHERE app=? AND fingerprint=? AND state='prepared' AND executor IS NULL", (self.app, fingerprint)).fetchall():
                            db.execute("UPDATE plans SET state='expired',payload=? WHERE id=?", (compact(self.scrub(json.loads(unclaimed['payload']))), unclaimed['id']))
                        prior = None
                    else:
                        db.execute('INSERT INTO aliases VALUES (?,?)', (key, prior['id']))
                        return self.view(db, prior, True)
                if prior and prior['state'] == 'not_submitted' and retry_not_submitted and not repeat_of:
                    repeat_of = prior['id'].split(':', 1)[1]
                if prior and repeat_of:
                    payload['repeat_of'] = repeat_of
                if prior and (not repeat_of or self.key(repeat_of) != prior['id'] or auth == prior['authorization']):
                    raise ValueError('duplicate_content_requires_new_explicit_request_and_repeat_of')
            elif repeat_of:
                raise ValueError('repeat_of_does_not_match_prior_attempt')
            now = self.now()
            db.execute('INSERT INTO plans VALUES (?,?,?,?,?,?,?,?,NULL)',
                       (key, self.app, fingerprint, auth, compact(payload), 'prepared', now, now + TTL))
            self.cleanup_files(db)
            return self.view(db, self.find(db, request_id), True)

    def refuse_beside_uncertain(self, db, payload, own_id=None):
        """Stop when this content may already be in this room: an uncertain plan for the same account, room and
        content blocks even when member churn froze it under another recipient fingerprint."""
        content = ('account_id', 'room_id', 'kind', 'text_hash', 'file_hash')
        for row in db.execute("SELECT id,payload FROM plans WHERE app=? AND state IN ('attempt_started','unknown')", (self.app,)):
            stored = json.loads(row['payload'])
            if row['id'] != own_id and all(stored.get(key) == payload.get(key) for key in content):
                raise ValueError('prior_attempt_uncertain_do_not_resend')

    def claim_native(self, request_id, fingerprint):
        with self.open(write=True) as db:
            key = self.key(request_id)
            if db.execute('SELECT 1 FROM plans WHERE id=? UNION ALL SELECT 1 FROM aliases WHERE id=?', (key, key)).fetchone():
                raise ValueError('cua_intent_owned_never_fallback_to_native')
            old = db.execute('SELECT fingerprint FROM native_claims WHERE id=?', (key,)).fetchone()
            fingerprint = self.digest(fingerprint)
            if old:
                if old['fingerprint'] != fingerprint:
                    raise ValueError('request_id_payload_conflict')
                return False
            db.execute('INSERT INTO native_claims VALUES(?,?)', (key, fingerprint))
            return True

    def owns_native(self, request_id):
        if not self.path.exists():
            return False
        with self.open() as db:
            if not db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='native_claims'").fetchone():
                return False
            return bool(db.execute('SELECT 1 FROM native_claims WHERE id=?', (self.key(request_id),)).fetchone())

    def seed_legacy(self, records):
        """Read-only legacy source import; never resets a previous claim or rewrites it.

        Historic begun plans are uncertain tombstones, not new executable attempts.
        Rollout must wait for existing legacy UI executors to stop before installation.
        """
        if not records:
            return
        with self.open(write=True) as db:
            for request_id, payload, state, created in records:
                key = self.key(request_id)
                if db.execute('SELECT 1 FROM plans WHERE id=?', (key,)).fetchone():
                    continue
                payload = dict(payload)
                payload['recipient_fingerprint'] = self.digest([self.app, payload['account_id'], payload['destination']])
                payload['text_hash'] = self.digest(payload['text'])
                payload['file_hash'] = file_hash(payload)
                fingerprint = self.digest([payload['recipient_fingerprint'], payload['kind'], payload['text_hash'], payload['file_hash']])
                state = 'prepared' if state == 'prepared' else 'unknown'
                if state == 'unknown':
                    payload = self.scrub(payload)
                db.execute('INSERT INTO plans VALUES (?,?,?,?,?,?,?,?,NULL)',
                           (key, self.app, fingerprint, self.digest(request_id), compact(payload), state, created, created + TTL))
            self.maintain(db)

    def inspect(self, request_id):
        with self.open() as db:
            row = self.find(db, request_id)
            return self.view(db, row), json.loads(row['payload'])

    def begin(self, request_id, prepare_token, recipient_fingerprint, executor, revalidate, *, direct=False):
        if not direct and (not isinstance(executor, dict) or any(executor.get(k) != REQUIREMENTS[k] for k in ('model', 'reasoning'))):
            raise ValueError('host_must_verify_luna_low_executor')
        identifier(executor.get('thread_id'))
        if not direct and (executor.get('same_mac_verified') is not True or executor.get('settings_verified') is not True):
            raise ValueError('host_must_verify_executor_settings_and_same_mac')
        with self.open(write=True) as db:
            self.maintain(db)
            if db.execute('SELECT 1 FROM native_claims WHERE id=?', (self.key(request_id),)).fetchone():
                raise ValueError('native_attempt_owned_never_fallback_to_cua')
            row = self.find(db, request_id)
            self.check_token(row, prepare_token)
            if row['state'] != 'prepared':
                raise ValueError('attempt_not_prepared_never_replay_begin')
            payload = json.loads(row['payload'])
            if recipient_fingerprint != payload['recipient_fingerprint']:
                raise ValueError('recipient_fingerprint_mismatch')
            self.refuse_beside_uncertain(db, payload, row['id'])
            if db.execute("SELECT value FROM meta WHERE key='desktop_owner'").fetchone()[0]:
                raise ValueError('desktop_busy_reconcile_existing_executor')
            # Validation and the durable claim share the SQLite transaction.
            payload['baseline'] = revalidate(payload)
            db.execute("UPDATE plans SET state='attempt_started',payload=?,executor=? WHERE id=?",
                       (compact(payload), self.digest(executor['thread_id']), row['id']))
            db.execute("UPDATE meta SET value=? WHERE key='desktop_owner'", (row['id'],))
            return self.view(db, self.find(db, request_id), True)

    def progress(self, request_id, prepare_token, parts):
        """Persist ordered part states of the active attempt immediately before and after each submission."""
        with self.open(write=True) as db:
            row = self.find(db, request_id)
            self.check_token(row, prepare_token)
            if row['state'] != 'attempt_started':
                raise ValueError('no_active_attempt_to_record')
            payload = json.loads(row['payload'])
            payload['parts'] = safe_parts(parts)
            db.execute('UPDATE plans SET payload=? WHERE id=?', (compact(payload), row['id']))

    def record(self, request_id, prepare_token, outcome, evidence, *, allow_prepared=False, cleanup=True, failure=None, prepared_only=False, parts=None):
        if outcome not in ('submitted', 'not_submitted', 'unknown') or evidence.get('ui_session_closed') is not True:
            raise ValueError('stop_and_close_ui_executor_before_recording_outcome')
        with self.open(write=True) as db:
            row = self.find(db, request_id)
            self.check_token(row, prepare_token)
            payload = json.loads(row['payload'])
            preflight = allow_prepared and row['state'] == 'prepared' and row['executor'] is None and outcome == 'not_submitted' and evidence.get('submission_attempted') is False
            if prepared_only and not preflight:
                return self.view(db, row)
            if row['state'] not in ACTIVE and not preflight:
                raise ValueError('no_active_attempt_to_record')
            if evidence.get('recipient_fingerprint') != payload['recipient_fingerprint']:
                raise ValueError('recipient_fingerprint_mismatch')
            # A caller report is not an authenticated receipt. Missing/ambiguous UI proof stays unknown.
            if outcome == 'submitted' and not (evidence.get('recipient_matches') is True and
                    evidence.get('content_matches') is True and evidence.get('pending_or_failed') is False and
                    evidence.get('matching_attempts') == 1):
                outcome = 'unknown'
            if outcome == 'not_submitted' and evidence.get('submission_attempted') is not False:
                outcome = 'unknown'
            if failure is not None:
                payload['failure'] = failure
            if parts is not None:
                payload['parts'] = safe_parts(parts)
            observation = evidence.get('native_observation')
            if isinstance(observation, dict):
                # Persist only bounded metadata; never message text, titles, or lock tokens.
                safe = {key: value for key, value in observation.items()
                        if key in ('submission_attempted', 'db_confirmed', 'action_ok', 'input_cleared',
                                   'desktop_unlocked_for_send', 'desktop_restored_locked') and type(value) in (bool, type(None))}
                if observation.get('input_observation') in ('empty', 'unchanged', 'changed', 'unreadable'):
                    safe['input_observation'] = observation['input_observation']
                stats = safe_search_stats(observation.get('search_stats'))
                if stats:
                    safe['search_stats'] = stats
                if isinstance(observation.get('trace_id'), str) and re.fullmatch(r'[0-9a-f]{32}', observation['trace_id']):
                    safe['trace_id'] = observation['trace_id']
                if isinstance(observation.get('desktop_restore_error'), dict):
                    safe['desktop_restore_error'] = safe_restore_error(observation['desktop_restore_error'])
                diagnostics = observation.get('identity_check')
                if isinstance(diagnostics, dict):
                    safe['identity_check'] = {key: value for key, value in diagnostics.items()
                        if key in ('rounds', 'verified_windows') and type(value) is int and 0 <= value <= 10000
                        or key in ('elapsed_ms', 'slowest_round_ms') and type(value) is int and 0 <= value <= 600000}
                if isinstance(diagnostics, dict) and diagnostics.get('resolution') in ('verified', 'multiple_verified_windows', 'no_candidate_windows', 'identity_loading_timeout', 'identity_unstable', 'identity_conflict', 'duplicate_title_window', 'identity_check_deadline'):
                    safe['identity_check']['resolution'] = diagnostics['resolution']
                if isinstance(diagnostics, dict) and diagnostics.get('phase') in ('preflight', 'open_window', 'opened_chat', 'self_chat', 'recheck'):
                    safe['identity_check']['phase'] = diagnostics['phase']
                if isinstance(diagnostics, dict) and isinstance(diagnostics.get('candidate_states'), list):
                    allowed = {'verified', 'participant_control_missing', 'participant_control_ambiguous',
                               'participant_list_unavailable', 'participant_list_loading', 'transcript_loading', 'self_chat_window_loading',
                               'participant_count_mismatch', 'participant_mismatch', 'anchor_missing', 'duplicate_title_window'}
                    safe['identity_check']['candidate_states'] = [value for value in diagnostics['candidate_states'][:100]
                        if isinstance(value, str) and value in allowed]
                payload['native_observation'] = safe
            db.execute('UPDATE plans SET state=?,payload=? WHERE id=?',
                       (outcome, compact(self.scrub(payload)), row['id']))
            db.execute("UPDATE meta SET value='' WHERE key='desktop_owner' AND value=?", (row['id'],))
            if cleanup:
                self.cleanup_files(db)
            result = self.view(db, self.find(db, request_id))
            result['ui_outcome_reported'] = outcome
            result['next_step'] = 'UI executor closed. Submitted is an executor observation, not a delivery/read receipt. Never automatically repeat unknown outcomes.'
            return result
