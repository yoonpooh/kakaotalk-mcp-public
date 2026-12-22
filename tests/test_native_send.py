import io
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'src'))
from native_send import send, recipient
from outgoing import execute
from send_journal import Journal
from test_tools import Fixture
from contextlib import contextmanager


class Helper:
    pid = 99999999
    def __init__(self, result):
        self.stdin = io.StringIO()
        self.stdout = io.StringIO(json.dumps(result) + '\n')
        self.waits = []
    def wait(self, timeout=None): self.waits.append(timeout)
    def poll(self): return 0


class DirectSendTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.env = patch.dict(os.environ, {'CUA_SEND_STATE_DIR': self.temp.name})
        self.env.start()
        self.reader = Fixture()
        self.reader.db.execute('UPDATE NTChatRoom SET displayMemberIds=? WHERE chatId=22', (plistlib.dumps([1, 3]),))
        self.reader.db.execute("UPDATE NTUser SET displayName='고유 친구' WHERE userId=3")
        self.args = dict(request_id='direct-test-001', room_id='22:0', text='승인한 내용', user_authorized=True)
        @contextmanager
        def fresh(): yield self.reader
        self.fresh = patch('native_send.fresh_reader', fresh)
        self.fresh.start()
        self.stop = patch("native_send.stop_helper", return_value=True)
        self.stop.start()
        self.access = patch('native_send.desktop_access', return_value=__import__('contextlib').nullcontext({}))
        self.access.start()
    def tearDown(self):
        self.access.stop()
        self.stop.stop()
        self.fresh.stop()
        self.env.stop()
        self.reader.db.close()
        self.temp.cleanup()
    def test_requires_authorization_and_full_unambiguous_members(self):
        with self.assertRaisesRegex(ValueError, 'authorization'):
            send(self.reader, {**self.args, 'user_authorized':False})
        self.assertEqual(recipient(self.reader, '22:0')['members'], ['고유 친구', '나'])
        self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=3 WHERE chatId=22')
        with self.assertRaisesRegex(ValueError, 'complete_cached_participants'):
            recipient(self.reader, '22:0')
    def test_member_replaced_after_preparation_never_reuses_the_plan(self):
        execute(self.reader, 'kakao_prepare_send', self.args)
        self.reader.db.execute('UPDATE NTChatRoom SET displayMemberIds=? WHERE chatId=22', (plistlib.dumps([1, 2]),))
        with patch('native_send.subprocess.Popen') as launch:
            with self.assertRaisesRegex(ValueError, 'conflict'):
                send(self.reader, self.args)
            launch.assert_not_called()
    def test_duplicate_and_payload_conflict_never_start_another_helper(self):
        helper = Helper({'error':'existing_draft_preserved', 'submission_attempted':False})
        with patch('native_send.subprocess.Popen', return_value=helper) as launch, patch('select.select', return_value=([helper.stdout], [], [])):
            self.assertEqual(send(self.reader, self.args)['state'], 'not_submitted')
            self.assertTrue(send(self.reader, self.args)['replayed'])
            self.assertEqual(launch.call_count, 1)
            with self.assertRaisesRegex(ValueError, 'conflict'):
                send(self.reader, {**self.args, 'text':'다른 내용'})
    def test_spawn_failure_is_not_submitted_and_never_replays(self):
        with patch('native_send.subprocess.Popen', side_effect=PermissionError('no helper')) as launch:
            first = send(self.reader, self.args)
            self.assertEqual(first['state'], 'not_submitted')
            self.assertFalse(first['desktop_busy'])
            self.assertEqual(first['error']['stage'], 'helper_spawn')
            self.assertEqual(send(self.reader, self.args)['state'], 'not_submitted')
            self.assertEqual(launch.call_count, 1)
    def test_existing_cua_claim_is_not_bypassed(self):
        plan = execute(self.reader, 'kakao_prepare_send', self.args)
        journal = Journal('kakaotalk')
        journal.begin(self.args['request_id'], plan['prepare_token'], plan['recipient_fingerprint'],
            {'thread_id':'test-cua-001','model':'gpt-6-luna','reasoning':'low','settings_verified':True,'same_mac_verified':True}, lambda _: 30)
        with patch('native_send.subprocess.Popen') as launch:
            self.assertEqual(send(self.reader, self.args)['state'], 'attempt_started')
            launch.assert_not_called()
    def test_helper_failure_keeps_its_stage_and_the_helper_may_restore_the_app(self):
        helper = Helper({'submission_attempted': False, 'error': 'identity_check_deadline',
                         'identity_check': {'phase': 'preflight', 'resolution': 'identity_check_deadline'}})
        with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
        self.assertEqual((result['state'], result['error']['stage'], result['error']['reason']), ('not_submitted', 'helper_preflight', 'identity_check_deadline'))
        self.assertEqual(helper.waits, [15])
    def test_text_result_past_the_wait_stays_unknown_and_the_helper_is_stopped_at_once(self):
        helper = Helper({'ready': True})
        def silent(timeout): raise subprocess.TimeoutExpired('direct-send', timeout, output=b'')
        helper.communicate = silent
        with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
        self.assertEqual((result['state'], result['error']['stage']), ('unknown', 'helper_result'))
        self.assertEqual(helper.waits, [])
    def test_not_submitted_answer_before_a_stuck_cleanup_is_kept(self):
        helper = Helper({'ready': True})
        line = {'submission_attempted': False, 'error': 'identity_check_deadline', 'identity_check': {'phase': 'recheck', 'resolution': 'identity_check_deadline'}}
        def stuck(timeout): raise subprocess.TimeoutExpired('direct-send', timeout, output=(json.dumps(line) + '\n').encode())
        helper.communicate = stuck
        with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
        self.assertEqual((result['state'], result['submission_attempted'], result['error']['reason']), ('not_submitted', False, 'identity_check_deadline'))
        self.assertEqual(helper.waits, [])
        unterminated = json.dumps({'submission_attempted': False, 'error': 'identity_check_deadline'}).encode()
        for output in (b'{"submission_attempted": true}\n', b'{"submission_att', None, unterminated):
            with self.subTest(output=output):
                def late(timeout): raise subprocess.TimeoutExpired('direct-send', timeout, output=output)
                helper = Helper({'ready': True})
                helper.communicate = late
                with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
                    # Distinct text, since each unknown blocks a repeat of the same content.
                    late_args = {**self.args, 'request_id': 'direct-late-%d' % len(output or b''), 'text': '승인한 내용 %d' % len(output or b'')}
                    self.assertEqual(send(self.reader, late_args)['state'], 'unknown')
    def test_success_is_confirmed_and_replayed_once(self):
        helper = Helper({'ready':True})
        def submitted(timeout):
            self.reader.db.execute("INSERT INTO NTChatMessage VALUES(22,31,0,1,1,?,0,'{}')", (self.args['text'],))
            return json.dumps({'submission_attempted':True,'action_ok':True,'input_cleared':True}), None
        helper.communicate = submitted
        with patch('native_send.subprocess.Popen', return_value=helper) as launch, patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
            self.assertEqual(result['state'], 'submitted')
            self.assertTrue(result['db_confirmed'])
            self.assertEqual(send(self.reader, self.args)['state'], 'submitted')
            self.assertEqual(launch.call_count, 1)

    def test_self_chat_uses_account_profile_instead_of_another_same_name(self):
        self.reader.db.execute('UPDATE NTChatRoom SET type=5,activeMembersCount=1,displayMemberIds=? WHERE chatId=22', (plistlib.dumps([]),))
        self.assertEqual(recipient(self.reader, '22:0'), {'title':'나','members':['나'],'self_chat':True})
    def unnamed_room(self):
        self.reader.db.execute("UPDATE NTChatRoom SET directChatMemberUserId=NULL,chatName=NULL,activeMembersCount=3,displayMemberIds=? WHERE chatId=22", (plistlib.dumps([3,2]),))
        self.reader.db.execute("UPDATE NTUser SET displayName='다른 친구' WHERE userId=2")

    def test_unnamed_room_routes_by_peer_names(self):
        self.unnamed_room()
        self.assertEqual(recipient(self.reader, '22:0')['candidate_members'], ['고유 친구', '다른 친구'])

    def test_send_locates_custom_title_with_exact_room_evidence(self):
        self.unnamed_room()
        helper = Helper({'submission_attempted':False, 'error':'dry_run_no_submission'})
        args = {**self.args, 'room_title_hint':'24'}
        with patch.object(helper.stdin, 'close'), patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, args)
        self.assertEqual(result['state'], 'not_submitted')
        self.assertEqual(result['error']['reason'], 'dry_run_no_submission')
        route = json.loads(helper.stdin.getvalue())
        self.assertEqual(route['room_id'], '22:0')
        self.assertEqual(route['title'], '24')
        self.assertEqual(route['members'], ['고유 친구', '나', '다른 친구'])
        self.assertEqual(route['identity_anchors'], ['other chat'])
        self.assertNotIn('candidate_members', route)

    def test_custom_title_without_exclusive_history_does_not_open_a_room(self):
        self.unnamed_room()
        self.reader.db.execute("UPDATE NTChatMessage SET message='shared history'")
        helper = Helper({'submission_attempted':False, 'error':'dry_run_no_submission'})
        with patch('native_send.subprocess.Popen', return_value=helper) as launch, patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, {**self.args, 'room_title_hint':'24'})
        self.assertEqual(result['state'], 'not_submitted')
        self.assertEqual(result['error']['reason'], 'ambiguous_room_identity')
        launch.assert_not_called()

    def test_custom_title_rejects_history_shared_by_two_cached_room_ids(self):
        self.unnamed_room()
        self.reader.db.execute("""INSERT INTO NTChatRoom
            SELECT chatId, 7, 'Another room', NULL, 0, lastSeenLogId, lastUpdatedAt,
                activeMembersCount, type, displayMemberIds, opaque
            FROM NTChatRoom WHERE chatId=22""")
        helper = Helper({'submission_attempted':False, 'error':'dry_run_no_submission'})
        with patch('native_send.subprocess.Popen', return_value=helper) as launch, patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, {**self.args, 'room_title_hint':'24'})
        self.assertEqual(result['state'], 'not_submitted')
        self.assertEqual(result['error']['reason'], 'ambiguous_room_identity')
        launch.assert_not_called()

    def test_unnamed_room_checks_named_room_with_same_members(self):
        self.unnamed_room()
        self.reader.db.execute("UPDATE NTChatRoom SET chatName='별도 이름',activeMembersCount=3,displayMemberIds=? WHERE chatId!=22", (plistlib.dumps([2,3]),))
        self.reader.db.execute("UPDATE NTChatMessage SET message='shared history'")
        with self.assertRaisesRegex(ValueError, 'ambiguous_room_identity'):
            recipient(self.reader, '22:0')

    def test_unnamed_room_requires_anchors_for_unreadable_peer_members(self):
        self.unnamed_room()
        self.reader.db.execute("UPDATE NTChatRoom SET chatName=NULL,directChatMemberUserId=NULL,activeMembersCount=3,displayMemberIds=NULL WHERE chatId!=22")
        self.reader.db.execute("UPDATE NTChatMessage SET message='shared history'")
        with self.assertRaisesRegex(ValueError, 'ambiguous_room_identity'):
            recipient(self.reader, '22:0')

    def test_unnamed_room_requires_anchors_for_incomplete_peer_members(self):
        self.unnamed_room()
        self.reader.db.execute("UPDATE NTChatRoom SET chatName='다른 표시명',activeMembersCount=3,displayMemberIds=? WHERE chatId!=22", (plistlib.dumps([2]),))
        self.assertIn('other chat', recipient(self.reader, '22:0')['identity_anchors'])

    def test_unnamed_room_rejects_separator_in_name(self):
        self.unnamed_room()
        self.reader.db.execute("UPDATE NTUser SET displayName='친구, 별명' WHERE userId=2")
        with self.assertRaisesRegex(ValueError, 'ambiguous_participant_name'):
            recipient(self.reader, '22:0')

    def test_recipient_name_collision_requires_room_exclusive_history(self):
        self.reader.db.execute("UPDATE NTChatRoom SET chatName='다른 방' WHERE chatId!=22")
        self.reader.db.execute("UPDATE NTUser SET displayName='고유 친구' WHERE userId=2")
        route = recipient(self.reader, '22:0')
        self.assertEqual(route['room_id'], '22:0')
        self.assertIn('other chat', route['identity_anchors'])
        self.reader.db.execute("UPDATE NTChatMessage SET message='shared room history'")
        with self.assertRaisesRegex(ValueError, 'ambiguous_room_identity'):
            recipient(self.reader, '22:0')
    def test_desktop_gate_blocks_direct_while_another_plan_runs(self):
        other = {**self.args, 'request_id':'other-cua-0001', 'text':'다른 내용'}
        plan = execute(self.reader, 'kakao_prepare_send', other)
        Journal('kakaotalk').begin(other['request_id'], plan['prepare_token'], plan['recipient_fingerprint'],
            {'thread_id':'other-cua-001','model':'gpt-6-luna','reasoning':'low','settings_verified':True,'same_mac_verified':True}, lambda _: 30)
        with patch('native_send.subprocess.Popen') as launch:
            result = send(self.reader, self.args)
            self.assertEqual(result['state'], 'not_submitted')
            self.assertTrue(result['desktop_busy'])
            self.assertFalse(result['desktop_gate_owned'])
            launch.assert_not_called()

    def test_timeout_stops_helper_and_never_replays(self):
        helper = Helper({'ready':True})
        with patch('native_send.subprocess.Popen', return_value=helper) as launch, patch('select.select', return_value=([], [], [])), patch('native_send.os.killpg') as stop:
            self.assertEqual(send(self.reader, self.args)['state'], 'not_submitted')
            self.assertEqual(send(self.reader, self.args)['state'], 'not_submitted')
            self.assertEqual(launch.call_count, 1)
            stop.assert_not_called()

    def duplicate_room(self):
        self.reader.db.execute('UPDATE NTChatRoom SET directChatMemberUserId=3,displayMemberIds=? WHERE chatId!=22', (plistlib.dumps([1,3]),))
        self.reader.db.execute("INSERT INTO NTChatMessage VALUES(22,40,0,3,1,'only target room anchor',0,'{}')")
        self.reader.db.execute("INSERT INTO NTChatMessage VALUES(9007199254740993,41,0,3,1,'only other room anchor',0,'{}')")

    def test_same_title_same_members_use_room_exclusive_history(self):
        self.duplicate_room()
        target = recipient(self.reader, '22:0')
        other = recipient(self.reader, '9007199254740993:0')
        self.assertEqual(target['room_id'], '22:0')
        self.assertEqual(target['member_ids'], ['1','3'])
        self.assertEqual(target['members'], other['members'])
        self.assertIn('only target room anchor', target['identity_anchors'])
        self.assertNotIn('only target room anchor', other['identity_anchors'])
        self.assertNotEqual(target['identity_anchors'], other['identity_anchors'])

    def test_shared_history_failure_is_durable_and_never_starts_helper(self):
        self.duplicate_room()
        self.reader.db.execute("UPDATE NTChatMessage SET message='same message in both rooms'")
        with patch('native_send.subprocess.Popen') as launch:
            result = send(self.reader, self.args)
            replay = send(self.reader, self.args)
            launch.assert_not_called()
        self.assertEqual(result['state'], 'not_submitted')
        self.assertFalse(result['submission_attempted'])
        status = execute(self.reader, 'kakao_check_send', self.args)
        self.assertEqual(status['failure']['reason'], 'ambiguous_room_identity')
        self.assertEqual(replay['error'], result['error'])
        self.assertTrue(replay['replayed'])

    def test_destination_freeze_failure_is_durable(self):
        with self.logs() as entries, patch('native_send.destination',side_effect=PermissionError('private failure')), patch('native_send.subprocess.Popen') as launch:
            result = send(self.reader, self.args)
            launch.assert_not_called()
        self.assertEqual(result['state'], 'not_submitted')
        status = execute(self.reader, 'kakao_check_send', self.args)
        self.assertEqual(status['native_observation']['trace_id'], entries[0]['trace_id'])
        self.assertEqual(entries[0]['trace_id'], entries[1]['trace_id'])
        self.assertEqual(status['failure']['code'], 'PermissionError')

    def test_prepare_cache_failure_is_queryable_and_cannot_be_replayed(self):
        with self.logs() as entries, patch('outgoing.baseline',side_effect=PermissionError('private failure')), patch('native_send.subprocess.Popen') as launch:
            result = send(self.reader, self.args)
            status = execute(self.reader, 'kakao_check_send', self.args)
            replay = send(self.reader, self.args)
            launch.assert_not_called()
        self.assertEqual(result['state'], 'not_submitted')
        self.assertEqual(status['native_observation']['trace_id'], entries[0]['trace_id'])
        self.assertEqual(entries[0]['trace_id'], entries[1]['trace_id'])
        self.assertEqual(status['failure']['code'], 'PermissionError')
        self.assertEqual(status['failure']['stage'], 'prepare_preflight')
        self.assertNotIn('private failure', json.dumps(status))
        self.assertTrue(replay['replayed'])
        with self.assertRaisesRegex(ValueError, 'conflict'):
            send(self.reader, {**self.args,'text':'different'})

    def test_preflight_failure_cannot_overwrite_a_concurrent_claim(self):
        def claim_then_fail(*_):
            journal = Journal('kakaotalk')
            plan = journal.inspect(self.args['request_id'])[0]
            with journal.open() as db:
                token = journal.token(journal.find(db, self.args['request_id']))
            journal.begin(self.args['request_id'], token, plan['recipient_fingerprint'],
                {'thread_id':'concurrent-direct-claim'}, lambda _: 30, direct=True)
            raise ValueError('ambiguous_room_identity')
        with patch('native_send.recipient',side_effect=claim_then_fail), patch('native_send.subprocess.Popen') as launch:
            result = send(self.reader, self.args)
            launch.assert_not_called()
        self.assertEqual(result['state'], 'attempt_started')
        self.assertTrue(result['desktop_busy'])
        self.assertEqual(Journal('kakaotalk').inspect(self.args['request_id'])[0]['state'], 'attempt_started')

    def test_helper_preflight_failure_reason_survives_status_query(self):
        helper = Helper({'submission_attempted':False,'error':'ambiguous_chat_candidates'})
        with patch('native_send.subprocess.Popen',return_value=helper), patch('select.select',return_value=([helper.stdout],[],[])):
            send(self.reader, self.args)
        status = execute(self.reader, 'kakao_check_send', self.args)
        self.assertEqual(status['state'], 'not_submitted')
        self.assertEqual(status['failure']['reason'], 'ambiguous_chat_candidates')

    def test_anchor_revalidated_against_all_peer_history(self):
        self.duplicate_room()
        target = recipient(self.reader, '22:0')
        self.reader.db.execute("INSERT INTO NTChatMessage VALUES(9007199254740993,42,0,3,1,'only target room anchor',0,'{}')")
        with self.assertRaisesRegex(ValueError, 'ambiguous_room_identity'):
            recipient(self.reader, '22:0', target['identity_anchors'])

    def test_new_direct_request_does_not_submit_old_prepared_ids(self):
        original = execute(self.reader, 'kakao_prepare_send', self.args)
        alias_args = {**self.args, 'request_id':'synthetic-preflight-alias'}
        alias = execute(self.reader, 'kakao_prepare_send', alias_args)
        self.assertEqual(original['request_id'], alias['request_id'])
        new_args = {**self.args, 'request_id':'synthetic-fresh-approval'}
        helper = Helper({'submission_attempted':False, 'error':'dry_run_no_submission'})
        with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout],[],[])):
            result = send(self.reader, new_args)
        self.assertEqual(result['request_id'], new_args['request_id'])
        self.assertEqual(result['state'], 'not_submitted')
        for identifier in (self.args['request_id'], alias_args['request_id']):
            old, _ = Journal('kakaotalk').inspect(identifier)
            self.assertEqual(old['state'], 'expired')
            self.assertFalse(old['may_begin'])
            with self.assertRaisesRegex(ValueError, 'attempt_not_prepared'):
                Journal('kakaotalk').begin(identifier, original['prepare_token'], original['recipient_fingerprint'], {'thread_id':'synthetic-old-executor'}, lambda _:30, direct=True)

    def test_new_id_cannot_bypass_a_claimed_unknown_intent(self):
        helper = Helper({'ready':True})
        def crash(timeout): raise PermissionError('after submission command')
        helper.communicate = crash
        with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout],[],[])):
            self.assertEqual(send(self.reader, self.args)['state'], 'unknown')
        with patch('native_send.subprocess.Popen') as launch:
            with self.assertRaisesRegex(ValueError, 'prior_attempt_uncertain'):
                send(self.reader, {**self.args, 'request_id':'synthetic-new-uncertain'})
            launch.assert_not_called()

    def test_own_account_is_identified_by_account_id_despite_same_name_contact(self):
        self.reader.db.execute("UPDATE NTUser SET displayName='나' WHERE userId=2")
        self.assertEqual(recipient(self.reader,'22:0')['member_ids'], ['1','3'])

    def test_permission_error_during_recipient_recheck_releases_gate_without_submit(self):
        helper = Helper({'ready':True})
        @contextmanager
        def denied(): raise PermissionError('snapshot denied'); yield
        calls = [0]
        @contextmanager
        def fresh():
            calls[0] += 1
            if calls[0] == 2: raise PermissionError('snapshot denied')
            yield self.reader
        with patch('native_send.fresh_reader',fresh), patch('native_send.subprocess.Popen',return_value=helper), patch('select.select',return_value=([helper.stdout],[],[])):
            result=send(self.reader,self.args)
        self.assertEqual(result['state'],'not_submitted')
        self.assertFalse(result['submission_attempted'])
        self.assertFalse(result['desktop_busy'])
        self.assertEqual(result['error']['stage'],'recipient_recheck')

    def test_permission_error_before_claim_is_recorded_without_owning_gate(self):
        @contextmanager
        def denied(): raise PermissionError('snapshot denied'); yield
        with patch('native_send.fresh_reader',denied), patch('native_send.subprocess.Popen') as launch:
            result=send(self.reader,self.args)
            launch.assert_not_called()
        self.assertEqual(result['state'],'not_submitted')
        self.assertFalse(result['desktop_busy'])
        self.assertEqual(result['error']['stage'],'recipient_revalidation')

    def test_denied_group_signal_uses_individual_process_cleanup(self):
        self.stop.stop()
        import subprocess
        from native_send import stop_helper
        child=subprocess.Popen(['/bin/sleep','30'],start_new_session=True)
        try:
            with patch('native_send.os.killpg',side_effect=PermissionError(1,'denied')):
                self.assertTrue(stop_helper(child))
            self.assertIsNotNone(child.poll())
        finally:
            if child.poll() is None: child.kill(); child.wait()

    def test_cleanup_failure_keeps_gate_if_live_helper_cannot_be_stopped(self):
        helper=Helper({'ready':True})
        with patch('native_send.subprocess.Popen',return_value=helper), patch('select.select',return_value=([],[],[])), patch('native_send.stop_helper',side_effect=PermissionError('cannot stop')):
            result=send(self.reader,self.args)
        self.assertTrue(result['reconciliation_required'])
        self.assertTrue(result['desktop_gate_owned'])
        self.assertEqual(result['state'],'attempt_started')

    def test_group_cleanup_permission_error_does_not_skip_record(self):
        helper=Helper({'ready':True})
        def submitted(timeout):
            self.reader.db.execute("INSERT INTO NTChatMessage VALUES(22,31,0,1,1,?,0,'{}')",(self.args['text'],))
            return json.dumps({'submission_attempted':True,'action_ok':True,'input_cleared':True}),None
        helper.communicate=submitted
        with patch('native_send.subprocess.Popen',return_value=helper), patch('select.select',return_value=([helper.stdout],[],[])):
            result=send(self.reader,self.args)
        self.assertEqual(result['state'],'submitted')
        self.assertFalse(result['desktop_gate_owned'])
        self.assertFalse(result['desktop_busy'])

    def test_confirmation_permission_error_is_unknown_but_gate_released(self):
        helper=Helper({'ready':True})
        helper.communicate=lambda timeout:(json.dumps({'submission_attempted':True,'action_ok':True,'input_cleared':True}),None)
        calls=[0]
        @contextmanager
        def fresh():
            calls[0]+=1
            if calls[0]==3:raise PermissionError('cache confirmation denied')
            yield self.reader
        with patch('native_send.subprocess.Popen',return_value=helper),patch('select.select',return_value=([helper.stdout],[],[])),patch('native_send.fresh_reader',fresh):
            result=send(self.reader,self.args)
        self.assertEqual(result['state'],'unknown')
        self.assertTrue(result['submission_attempted'])
        self.assertFalse(result['desktop_busy'])
        self.assertEqual(result['error']['stage'],'cache_confirmation')

    def test_preparation_permission_failure_has_explicit_no_effect(self):
        with patch('native_send.recipient',side_effect=PermissionError('read denied')),patch('native_send.subprocess.Popen') as launch:
            result=send(self.reader,self.args)
            launch.assert_not_called()
        self.assertEqual(result['state'],'not_submitted')
        self.assertEqual(result['effect'],'none')
        self.assertFalse(result['submission_attempted'])
        self.assertFalse(result['desktop_gate_owned'])

    def closed_unknown(self):
        helper = Helper({'ready':True})
        def failed(timeout): raise PermissionError('uncertain outcome')
        helper.communicate = failed
        with patch('native_send.subprocess.Popen',return_value=helper),patch('select.select',return_value=([helper.stdout],[],[])):
            self.assertEqual(send(self.reader,self.args)['state'],'unknown')
        journal = Journal('kakaotalk')
        _,payload = journal.inspect(self.args['request_id'])
        receipt = {'confirmation_id':'synthetic-user-confirm-001','request_id':self.args['request_id'],
                   **{key:str(payload[key]) for key in ('account_id','room_id','recipient_fingerprint','text_hash')},
                   'outcome':'not_submitted','source_reference':'synthetic explicit user followup',
                   'confirmed_at':'2026-11-09T19:46:00+09:00','user_quote':'not received', 'confirmed_by':'synthetic user'}
        folder = journal.root/'reconciliation-approvals'
        folder.mkdir(mode=0o700)
        path=folder/(receipt['confirmation_id']+'.json')
        path.write_text(json.dumps(receipt));path.chmod(0o600)
        return journal,receipt,path

    def test_user_reconcile_requires_operator_receipt_not_cache_absence(self):
        journal,receipt,path=self.closed_unknown()
        path.unlink()
        with self.assertRaisesRegex(ValueError,'operator_recorded_user_confirmation_required'):
            execute(self.reader,'kakao_reconcile_send',{'request_id':self.args['request_id'],'confirmation_id':receipt['confirmation_id']})
        self.assertEqual(journal.inspect(self.args['request_id'])[0]['state'],'unknown')

    def test_user_reconcile_is_audited_idempotent_and_requires_repeat_of_for_new_intent(self):
        journal,receipt,path=self.closed_unknown()
        args={'request_id':self.args['request_id'],'confirmation_id':receipt['confirmation_id']}
        with patch('native_send.subprocess.Popen') as launch:
            result=execute(self.reader,'kakao_reconcile_send',args)
            replay=execute(self.reader,'kakao_reconcile_send',args)
            launch.assert_not_called()
        self.assertEqual(result['state'],'not_submitted')
        self.assertFalse(result['sent'])
        self.assertTrue(replay['replayed'])
        status=execute(self.reader,'kakao_check_send',args)
        self.assertEqual(status['user_reconciliation']['previous_state'],'unknown')
        with journal.open() as db:
            audit=db.execute('SELECT * FROM user_reconciliations').fetchall()
            self.assertEqual(len(audit),1)
            self.assertEqual(json.loads(audit[0]['approval'])['user_quote'],'not received')
        with self.assertRaisesRegex(ValueError,'duplicate_content_requires'):
            execute(self.reader,'kakao_prepare_send',{**self.args,'request_id':'synthetic-new-without-repeat'})
        prepared=execute(self.reader,'kakao_prepare_send',{**self.args,'request_id':'synthetic-new-approved-repeat','repeat_of':self.args['request_id']})
        self.assertEqual(prepared['state'],'prepared')
        self.assertEqual(prepared['request_id'],'synthetic-new-approved-repeat')
        self.assertEqual(journal.inspect(self.args['request_id'])[0]['state'],'not_submitted')

    def test_user_reconcile_rejects_wrong_scope_and_world_readable_receipts(self):
        journal,receipt,path=self.closed_unknown()
        args={'request_id':self.args['request_id'],'confirmation_id':receipt['confirmation_id']}
        path.chmod(0o644)
        with self.assertRaisesRegex(ValueError,'unsafe_confirmation_file'):
            execute(self.reader,'kakao_reconcile_send',args)
        path.chmod(0o600)
        receipt['room_id']='999:0';path.write_text(json.dumps(receipt))
        with self.assertRaisesRegex(ValueError,'confirmation_scope_mismatch'):
            execute(self.reader,'kakao_reconcile_send',args)
        self.assertEqual(journal.inspect(self.args['request_id'])[0]['state'],'unknown')

    def test_user_reconcile_rejects_cache_matches_and_busy_gate(self):
        journal,receipt,path=self.closed_unknown()
        args={'request_id':self.args['request_id'],'confirmation_id':receipt['confirmation_id']}
        self.reader.db.execute("INSERT INTO NTChatMessage VALUES(22,31,0,1,1,?,0,'{}')",(self.args['text'],))
        with self.assertRaisesRegex(ValueError,'outgoing_candidates_require'):
            execute(self.reader,'kakao_reconcile_send',args)
        self.reader.db.execute('DELETE FROM NTChatMessage WHERE logId=31')
        with journal.open(write=True) as db:
            db.execute("UPDATE meta SET value='synthetic-active-owner' WHERE key='desktop_owner'")
        with self.assertRaisesRegex(ValueError,'desktop_busy'):
            execute(self.reader,'kakao_reconcile_send',args)
        self.assertEqual(journal.inspect(self.args['request_id'])[0]['state'],'unknown')

    def test_user_reconcile_cannot_reset_prepared_intent(self):
        journal,receipt,path=self.closed_unknown()
        with journal.open(write=True) as db:
            db.execute("UPDATE plans SET state='prepared' WHERE id=?",(journal.key(self.args['request_id']),))
        with self.assertRaisesRegex(ValueError,'only_closed_unknown'):
            execute(self.reader,'kakao_reconcile_send',{'request_id':self.args['request_id'],'confirmation_id':receipt['confirmation_id']})

    def test_new_explicit_direct_request_retries_not_submitted_without_prepare_or_repeat_of(self):
        first=Helper({'submission_attempted':False,'error':'chat_list_unavailable'})
        with patch('native_send.subprocess.Popen',return_value=first),patch('select.select',return_value=([first.stdout],[],[])):
            self.assertEqual(send(self.reader,self.args)['state'],'not_submitted')
        second=Helper({'submission_attempted':False,'error':'no_submit_test'})
        new={**self.args,'request_id':'synthetic-fresh-direct-retry'}
        with patch('native_send.subprocess.Popen',return_value=second) as launch,patch('select.select',return_value=([second.stdout],[],[])):
            result=send(self.reader,new)
        self.assertEqual(result['request_id'],new['request_id'])
        self.assertEqual(result['repeat_of'],self.args['request_id'])
        self.assertEqual(launch.call_count,1)
        self.assertEqual(Journal('kakaotalk').inspect(new['request_id'])[1]['repeat_of'],self.args['request_id'])

    def test_unknown_still_cannot_be_bypassed_by_new_explicit_direct_request(self):
        self.closed_unknown()
        with patch('native_send.subprocess.Popen') as launch:
            with self.assertRaisesRegex(ValueError,'prior_attempt_uncertain'):
                send(self.reader,{**self.args,'request_id':'synthetic-no-unknown-bypass'})
            launch.assert_not_called()

    def test_rate_limit_observes_status_without_unlock_retry(self):
        self.access.stop()
        from native_send import DesktopAccessError
        with patch('native_send.sparekey_call', side_effect=[{'state':'locked'}, {'state':'locked'},
                DesktopAccessError('sparekey_rate_limited', retry_after_seconds=30), {'state':'locked'}]) as helper, patch('native_send.subprocess.Popen') as launch:
            result = send(self.reader, self.args)
        self.assertEqual(result['state'], 'not_submitted')
        self.assertEqual(result['error']['retry_after_seconds'], 30)
        self.assertEqual(result['error']['desktop_state_after_error'], 'locked')
        self.assertEqual([c.args[0] for c in helper.call_args_list], ['status','probe','unlock','status'])
        launch.assert_not_called()

    def test_rate_limit_preserves_original_error_when_status_fails(self):
        self.access.stop()
        from native_send import DesktopAccessError
        with patch('native_send.sparekey_call', side_effect=[{'state':'locked'}, {'state':'locked'},
                DesktopAccessError('sparekey_rate_limited', retry_after_seconds=30), TimeoutError()]), patch('native_send.subprocess.Popen') as launch:
            result = send(self.reader, self.args)
        self.assertEqual(result['error']['reason'], 'sparekey_rate_limited')
        self.assertEqual(result['error']['retry_after_seconds'], 30)
        self.assertTrue(result['error']['status_check_failed'])
        launch.assert_not_called()

    def test_retained_input_is_unknown_without_proof_and_observation_survives(self):
        helper = Helper({'ready': True})
        helper.communicate = lambda timeout: (json.dumps({'submission_attempted': True, 'action_ok': True,
            'input_cleared': False, 'input_observation': 'unchanged'}), None)
        with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])), patch('native_send.time.sleep'):
            result = send(self.reader, self.args)
        self.assertEqual(result['state'], 'unknown')
        stored = Journal('kakaotalk').inspect(self.args['request_id'])[0]
        self.assertEqual(stored['native_observation']['input_observation'], 'unchanged')
        self.assertEqual(stored['failure']['reason'], 'submission_unconfirmed_do_not_resend')
        with patch('native_send.subprocess.Popen') as launch:
            with self.assertRaisesRegex(ValueError, 'prior_attempt_uncertain'):
                send(self.reader, {**self.args, 'request_id': 'synthetic-unknown-repeat', 'repeat_of': self.args['request_id']})
            launch.assert_not_called()

    def test_cache_confirmation_overrides_retained_input_observation(self):
        helper = Helper({'ready': True})
        def submitted(timeout):
            self.reader.db.execute("INSERT INTO NTChatMessage VALUES(22,31,0,1,1,?,0,'{}')", (self.args['text'],))
            return json.dumps({'submission_attempted': True, 'action_ok': True, 'input_cleared': False}), None
        helper.communicate = submitted
        with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
        self.assertEqual(result['state'], 'submitted')
        self.assertTrue(result['db_confirmed'])

    def test_preflight_missing_attempt_flag_is_still_not_submitted(self):
        helper = Helper({'error':'send_button_press_unsupported'})
        with patch('native_send.subprocess.Popen',return_value=helper), patch('select.select',return_value=([helper.stdout],[],[])):
            result = send(self.reader,self.args)
        self.assertEqual(result['state'],'not_submitted')
        self.assertFalse(result['submission_attempted'])

    def test_failed_action_before_submission_is_not_submitted(self):
        helper = Helper({'ready':True})
        helper.communicate = lambda timeout: (json.dumps({'submission_attempted':False, 'error':'send_button_disabled'}), None)
        with patch('native_send.subprocess.Popen',return_value=helper), patch('select.select',return_value=([helper.stdout],[],[])):
            self.assertEqual(send(self.reader,self.args)['state'],'not_submitted')

    def test_identity_diagnostics_are_saved_without_content(self):
        helper = Helper({'submission_attempted':False, 'error':'ambiguous_chat_window_identity',
            'identity_check': {'rounds':4, 'verified_windows':0, 'resolution':'identity_loading_timeout',
                               'candidate_states':['self_chat_window_loading', 'private'], 'text':'private'}})
        with patch('native_send.subprocess.Popen',return_value=helper), patch('select.select',return_value=([helper.stdout],[],[])):
            send(self.reader,self.args)
        stored = Journal('kakaotalk').inspect(self.args['request_id'])[0]['native_observation']
        self.assertEqual(stored['identity_check']['resolution'],'identity_loading_timeout')
        self.assertEqual(stored['identity_check']['candidate_states'], ['self_chat_window_loading'])
        self.assertNotIn('private', json.dumps(stored))

    def test_unstable_identity_recheck_is_recorded_as_not_submitted(self):
        helper = Helper({'ready':True})
        helper.communicate = lambda timeout: (json.dumps({'submission_attempted':False, 'error':'room_identity_changed',
            'identity_check': {'rounds':3, 'elapsed_ms':6300, 'verified_windows':1, 'resolution':'identity_unstable',
                               'candidate_states':['participant_mismatch']}}), None)
        with patch('native_send.subprocess.Popen',return_value=helper), patch('select.select',return_value=([helper.stdout],[],[])):
            result = send(self.reader,self.args)
        self.assertEqual(result['state'],'not_submitted')
        stored = Journal('kakaotalk').inspect(self.args['request_id'])[0]
        self.assertEqual(stored['failure']['reason'],'room_identity_changed')
        self.assertEqual(stored['native_observation']['identity_check']['resolution'],'identity_unstable')

    def test_desktop_access_unlocks_once_and_relocks_with_returned_token(self):
        self.access.stop()
        from native_send import desktop_access
        with patch('native_send.sparekey_call',side_effect=[{'state':'locked'},{'state':'locked'},{'state':'unlocked','lockToken':'synthetic-token'},{'state':'locked'}]) as helper:
            with desktop_access() as detail:
                self.assertTrue(detail['desktop_unlocked_for_send'])
            self.assertTrue(detail['desktop_restored_locked'])
        self.assertEqual(helper.call_args_list,[__import__('unittest').mock.call('status'),__import__('unittest').mock.call('probe'),__import__('unittest').mock.call('unlock'),__import__('unittest').mock.call('lock','--lock-token','synthetic-token')])

    def test_desktop_access_leaves_initially_unlocked_mac_untouched(self):
        self.access.stop()
        from native_send import desktop_access
        with patch('native_send.sparekey_call',return_value={'state':'unlocked'}) as helper:
            with desktop_access() as detail:self.assertFalse(detail['desktop_unlocked_for_send'])
        helper.assert_called_once_with('status')

    def test_unlock_failure_does_not_spawn_sender_and_releases_gate(self):
        self.access.stop()
        with patch('native_send.sparekey_call',side_effect=[{'state':'locked'},{'state':'locked'},ValueError('sparekey_unlock_not_confirmed')]) as helper,patch('native_send.subprocess.Popen') as launch:
            result=send(self.reader,self.args)
        self.assertEqual(result['state'],'not_submitted')
        self.assertFalse(result['submission_attempted'])
        self.assertFalse(result['desktop_busy'])
        self.assertEqual(result['error']['stage'],'desktop_access')
        self.assertEqual(helper.call_count,3)
        launch.assert_not_called()

    @contextmanager
    def logs(self):
        entries, stream = [], io.StringIO()
        with patch('sys.stderr', stream):
            yield entries
        entries.extend(json.loads(line) for line in stream.getvalue().splitlines())

    def submitted_helper(self, text=None):
        helper = Helper({'ready': True})
        def submitted(timeout):
            self.reader.db.execute("INSERT INTO NTChatMessage VALUES(22,31,0,1,1,?,0,'{}')", (text or self.args['text'],))
            return json.dumps({'submission_attempted': True, 'action_ok': True, 'input_cleared': True}), None
        helper.communicate = submitted
        return helper

    def test_trace_logs_carry_no_ids_text_paths_tokens_or_error_messages(self):
        self.access.stop()
        token, path = 'synthetic-lock-token-7f3a', '/private/var/synthetic-helper'
        unlock = [{'state': 'locked'}, {'state': 'locked'}, {'state': 'unlocked', 'lockToken': token},
                  RuntimeError('relock failed %s %s %s %s' % (path, token, self.args['room_id'], self.args['text']))]
        helper = Helper({'submission_attempted': False, 'error': 'no_matching_chat_candidates', 'title': self.args['text'],
                         'search_stats': {'polls': 3, 'matches': 0, 'title': self.args['text']}})
        with self.logs() as entries, patch('native_send.sparekey_call', side_effect=unlock), \
                patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
        self.assertEqual(result['state'], 'not_submitted')
        self.assertEqual([entry['event'] for entry in entries], ['desktop_restore_failure', 'direct_send_result'])
        stored = Journal('kakaotalk').inspect(self.args['request_id'])[0]['native_observation']
        self.assertEqual(stored['desktop_restore_error'], {'code': 'RuntimeError'})
        for entry in entries:
            self.assertRegex(entry.pop('ts'), r'^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$')
            line = json.dumps(entry, ensure_ascii=False)
            for secret in (self.args['request_id'], self.args['room_id'], self.args['text'], token, path, 'relock failed', self.temp.name):
                self.assertNotIn(secret, line)
        for secret in (token, path, 'relock failed', self.args['text']):
            self.assertNotIn(secret, json.dumps(stored, ensure_ascii=False))

    def test_success_with_restore_failure_stays_submitted_and_logs_the_restore_apart(self):
        self.access.stop()
        from native_send import DesktopAccessError
        unlock = [{'state': 'locked'}, {'state': 'locked'}, {'state': 'unlocked', 'lockToken': 'synthetic-token'},
                  DesktopAccessError('sparekey_lock_failed')]
        helper = self.submitted_helper()
        with self.logs() as entries, patch('native_send.sparekey_call', side_effect=unlock), \
                patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
        self.assertEqual((result['state'], result['db_confirmed'], result['error']), ('submitted', True, None))
        self.assertEqual(result['desktop_restore_error']['reason'], 'sparekey_lock_failed')
        failure, outcome = entries
        self.assertEqual((failure['event'], failure['stage'], failure['reason']), ('desktop_restore_failure', 'desktop_restore', 'sparekey_lock_failed'))
        self.assertEqual(outcome['event'], 'direct_send_result')
        self.assertEqual((outcome['state'], outcome['submission_attempted'], outcome['db_confirmed']), ('submitted', True, True))
        self.assertNotIn('error', outcome)
        self.assertEqual(outcome['restore'], {'unlocked_for_send': True, 'restored_locked': None,
                                              'error': {'code': 'DesktopAccessError', 'reason': 'sparekey_lock_failed'}})
        stored = Journal('kakaotalk').inspect(self.args['request_id'])[0]
        self.assertEqual(stored['state'], 'submitted')
        self.assertNotIn('failure', stored)
        self.assertEqual(stored['native_observation']['trace_id'], outcome['trace_id'])
        self.assertEqual(failure['trace_id'], outcome['trace_id'])
        self.assertEqual(stored['native_observation']['desktop_restore_error'], {'code': 'DesktopAccessError', 'reason': 'sparekey_lock_failed'})

    def test_no_match_summary_keeps_zero_match_search_counts(self):
        stats = {'polls': 20, 'tables': 1, 'rows': 4, 'titled_rows': 3, 'matches': 0}
        helper = Helper({'submission_attempted': False, 'error': 'no_matching_chat_candidates', 'search_stats': stats})
        with self.logs() as entries, patch('native_send.subprocess.Popen', return_value=helper), \
                patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
        self.assertEqual(result['state'], 'not_submitted')
        (outcome,) = entries
        self.assertEqual(outcome['event'], 'direct_send_result')
        self.assertEqual((outcome['state'], outcome['submission_attempted'], outcome['db_confirmed']), ('not_submitted', False, False))
        self.assertEqual(outcome['error'], {'code': 'helper_failure', 'stage': 'helper_preflight', 'reason': 'no_matching_chat_candidates'})
        self.assertEqual(outcome['search_stats'], stats)
        stored = Journal('kakaotalk').inspect(self.args['request_id'])[0]['native_observation']
        self.assertEqual((stored['search_stats'], stored['trace_id']), (stats, outcome['trace_id']))

    def test_each_request_has_its_own_trace_shared_by_nested_diagnostics(self):
        import native_send
        def denied_group_signal(process):
            native_send.diagnose(PermissionError(1, 'denied'), 'helper_group_cleanup')
            return True
        helper = Helper({'submission_attempted': False, 'error': 'no_matching_chat_candidates'})
        second = {**self.args, 'request_id': 'direct-test-002', 'text': '다른 승인 내용'}
        with self.logs() as entries, patch('native_send.stop_helper', side_effect=denied_group_signal):
            with patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
                send(self.reader, self.args)
            with patch('native_send.subprocess.Popen', side_effect=PermissionError('no helper')):
                send(self.reader, second)
        self.assertEqual([(entry['event'], entry.get('stage')) for entry in entries],
                         [('direct_send_failure', 'helper_group_cleanup'), ('direct_send_result', None),
                          ('direct_send_failure', 'helper_spawn'), ('direct_send_result', None)])
        first, later = {entry['trace_id'] for entry in entries[:2]}, {entry['trace_id'] for entry in entries[2:]}
        self.assertEqual((len(first), len(later)), (1, 1))
        self.assertNotEqual(first, later)
        for trace in first | later:
            self.assertRegex(trace, r'^[0-9a-f]{32}$')
        self.assertIsNone(native_send.SEND_TRACE_ID.get())
        self.assertEqual(Journal('kakaotalk').inspect(self.args['request_id'])[0]['native_observation']['trace_id'], first.pop())

    def test_logging_failure_never_changes_the_send(self):
        class Broken:
            def write(self, _): raise OSError('stderr closed')
            def flush(self): raise OSError('stderr closed')
        helper = self.submitted_helper()
        with patch('sys.stderr', Broken()), patch('native_send.result_log_fields', side_effect=RuntimeError('summary failed')), \
                patch('native_send.subprocess.Popen', return_value=helper), patch('select.select', return_value=([helper.stdout], [], [])):
            result = send(self.reader, self.args)
        self.assertEqual((result['state'], result['db_confirmed']), ('submitted', True))
