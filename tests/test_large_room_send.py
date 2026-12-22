import json
import os
from pathlib import Path
import plistlib
import sys
import tempfile
import unicodedata
import unittest
from contextlib import contextmanager, nullcontext
from unittest.mock import patch
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'src'))
from native_send import recipient, send
from outgoing import execute
from send_journal import Journal
from test_attachment_send import Session, png
from test_tools import Fixture

ROOM = '77:5'
ANCHORS = ['합성 오픈채팅 첫 번째 고유 메시지', '합성 오픈채팅 두 번째 고유 메시지']


class LargeRoomSendTests(unittest.TestCase):
    """A 545-member open chat whose cache lists only a few display members."""
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.env = patch.dict(os.environ, {'CUA_SEND_STATE_DIR': self.temp.name + '/state'})
        self.env.start()
        self.reader = Fixture()
        db = self.reader.db
        db.execute("INSERT INTO NTOpenLink VALUES(5,'합성 오픈채팅')")
        db.execute('INSERT INTO NTChatRoom(chatId,linkId,chatName,directChatMemberUserId,countOfNewMessage,lastSeenLogId,lastUpdatedAt,activeMembersCount,displayMemberIds) '
                   'VALUES(77,5,NULL,NULL,0,52,1791939000,545,?)', (plistlib.dumps([3, 2, 4]),))
        db.executemany("INSERT INTO NTChatMessage VALUES(77,?,0,?,1,?,0,'{}')", [(50, 3, ANCHORS[0]), (51, 2, ANCHORS[1]), (52, 4, 'other chat')])
        @contextmanager
        def fresh(): yield self.reader
        self.patches = [patch('native_send.fresh_reader', fresh), patch('native_send.stop_helper', return_value=True),
                        patch('native_send.desktop_access', return_value=nullcontext({})),
                        patch('native_send.ATTACHMENT_CONFIRM_TIMEOUT', 0), patch('native_send.ATTACHMENT_CONFIRM_FILE_TIMEOUT', 0),
                        patch('select.select', side_effect=lambda r, w, x, t: (r, [], []))]
        for item in self.patches:
            item.start()
        self.photos = [png(64 + i, 48) for i in range(6)]
        self.paths = []
        for i, data in enumerate(self.photos):
            path = Path(self.temp.name) / ('%d.png' % i)
            path.write_bytes(data)
            self.paths.append(str(path))
        self.args = dict(request_id='large-room-0001', room_id=ROOM, attachment_paths=self.paths, user_authorized=True)
        self.log = 60
    def tearDown(self):
        for item in reversed(self.patches):
            item.stop()
        self.env.stop()
        self.reader.db.close()
        self.temp.cleanup()

    def deliver_bundle(self, number):
        self.log += 1
        attachment = {'sl': [len(d) for d in self.photos], 'mtl': ['image/png'] * 6, 'wl': [64 + i for i in range(6)], 'hl': [48] * 6}
        self.reader.db.execute('INSERT INTO NTChatMessage VALUES(77,?,0,1,27,?,0,?)', (self.log, '사진 6장', json.dumps(attachment)))
        return {'part': number, 'submission_attempted': True, 'sheet_closed': True}
    def run_send(self, scenario=None, args=None, on_request=None):
        session = Session(scenario or self.deliver_bundle)
        if on_request:
            # Runs after preparation and the journal claim, before the recheck that precedes each submission.
            inner = session.stdin
            class Input:
                def write(_, value):
                    if session.request is None:
                        on_request()
                    inner.write(value)
                def flush(_): pass
                def close(_): pass
            session.stdin = Input()
        with patch('native_send.subprocess.Popen', return_value=session) as launch:
            result = send(self.reader, args or self.args)
        return result, session, launch
    def assert_stopped_before_helper(self, reason):
        result, _, launch = self.run_send()
        launch.assert_not_called()
        self.assertEqual((result['state'], result['submission_attempted']), ('not_submitted', False))
        self.assertEqual(result['error']['reason'], reason)
        self.assertEqual(execute(self.reader, 'kakao_check_send', self.args)['failure']['reason'], reason)

    def test_six_photos_without_caption_reach_a_large_room_with_incomplete_member_cache(self):
        result, session, _ = self.run_send()
        self.assertEqual(result['state'], 'submitted')
        self.assertTrue(result['db_confirmed'])
        self.assertEqual(session.commands, ['submit 0'])
        self.assertEqual(session.request['parts'], [[0, 1, 2, 3, 4, 5]])
        self.assertEqual(session.request['text'], '')
        # The helper identifies the window by its unique title and room-exclusive history, never by member names or count.
        self.assertEqual(session.request['title'], '합성 오픈채팅')
        self.assertEqual(session.request['identity'], 'history')
        self.assertEqual(sorted(session.request['identity_anchors']), sorted(ANCHORS))
        for key in ('members', 'member_ids', 'candidate_members'):
            self.assertNotIn(key, session.request)
        replay, _, launch = self.run_send()
        self.assertTrue(replay['replayed'])
        launch.assert_not_called()

    def test_member_joins_and_leaves_during_the_send_do_not_stop_it(self):
        def churn(number):
            self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=546,displayMemberIds=? WHERE chatId=77', (plistlib.dumps([3, 5, 6]),))
            return self.deliver_bundle(number)
        def leave():
            self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=544,displayMemberIds=? WHERE chatId=77', (plistlib.dumps([2, 4]),))
        result, session, _ = self.run_send(churn, on_request=leave)
        self.assertEqual(result['state'], 'submitted')
        self.assertEqual(session.commands, ['submit 0'])

    def test_member_churn_keeps_duplicate_protection_across_request_ids(self):
        self.run_send(lambda number: {'part': number, 'submission_attempted': True})
        self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=546,displayMemberIds=? WHERE chatId=77', (plistlib.dumps([3, 5]),))
        with patch('native_send.subprocess.Popen') as launch:
            with self.assertRaisesRegex(ValueError, 'prior_attempt_uncertain'):
                send(self.reader, {**self.args, 'request_id': 'large-room-0002'})
            with self.assertRaisesRegex(ValueError, 'prior_attempt_uncertain'):
                execute(self.reader, 'kakao_prepare_send', {**self.args, 'request_id': 'large-room-cua-0', 'kind': 'files', 'paths': self.paths, '_direct': True})
            launch.assert_not_called()

    def test_decomposed_spelling_of_the_same_title_mid_send_does_not_stop_it(self):
        def respell():
            self.reader.db.execute('UPDATE NTOpenLink SET linkName=? WHERE linkId=5', (unicodedata.normalize('NFD', '합성 오픈채팅'),))
        result, session, _ = self.run_send(on_request=respell)
        self.assertEqual(result['state'], 'submitted')

    def test_same_title_room_stops_before_opening_any_window(self):
        self.reader.db.execute("UPDATE NTChatRoom SET chatName='합성 오픈채팅' WHERE chatId=22")
        self.assert_stopped_before_helper('ambiguous_room_title')

    def named_open_room(self):
        self.reader.db.execute("UPDATE NTChatRoom SET chatName='달빛', activeMembersCount=484, displayMemberIds=? WHERE chatId=77",
                               (plistlib.dumps(list(range(2, 22))),))
        self.reader.db.execute('UPDATE NTOpenLink SET linkName=? WHERE linkId=5',
                               (unicodedata.normalize('NFD', '달빛 독서 모임'),))

    def test_history_route_keeps_primary_title_and_exact_open_link(self):
        self.named_open_room()
        result, session, _ = self.run_send()
        self.assertEqual(result['state'], 'submitted')
        self.assertEqual(session.request['identity'], 'history')
        self.assertEqual(session.request['title'], '달빛')
        self.assertEqual(session.request.get('link_title'), '달빛 독서 모임')
        self.assertCountEqual(session.request['identity_anchors'], ANCHORS)

    def test_open_link_is_not_a_caller_supplied_search_term(self):
        self.named_open_room()
        with self.assertRaisesRegex(ValueError, 'room_title_hint_unsupported_for_large_room'):
            recipient(self.reader, ROOM, title_hint='달빛 독서 모임')
        self.reader.db.execute("UPDATE NTChatRoom SET chatName='달빛 독서 모임' WHERE chatId=77")
        self.assertNotIn('link_title', recipient(self.reader, ROOM))

    def test_hidden_link_title_on_other_room_blocks_primary_or_alias(self):
        self.named_open_room()
        self.reader.db.execute("UPDATE NTChatRoom SET chatName='가상 별명', linkId=6 WHERE chatId=22")
        self.reader.db.execute("INSERT INTO NTOpenLink VALUES(6,'교체 예정')")
        for title in ('달빛', '달빛 독서 모임'):
            with self.subTest(title=title):
                self.reader.db.execute('UPDATE NTOpenLink SET linkName=? WHERE linkId=6', (unicodedata.normalize('NFD', title),))
                with self.assertRaisesRegex(ValueError, 'ambiguous_room_title'):
                    recipient(self.reader, ROOM)

    def test_alias_colliding_with_other_display_name_stops_before_helper(self):
        self.named_open_room()
        self.reader.db.execute("UPDATE NTUser SET displayName='달빛 독서 모임' WHERE userId=3")
        self.assert_stopped_before_helper('ambiguous_room_title')

    def test_link_rename_under_unchanged_display_name_stops_before_submit(self):
        self.named_open_room()
        def rename():
            self.reader.db.execute("UPDATE NTOpenLink SET linkName='달빛 영화 모임' WHERE linkId=5")
        result, session, _ = self.run_send(on_request=rename)
        self.assertEqual(session.commands, [])
        self.assertEqual(result['state'], 'not_submitted')

    def test_new_alias_collision_stops_before_submit(self):
        self.named_open_room()
        def collide():
            self.reader.db.execute("UPDATE NTChatRoom SET chatName='달빛 독서 모임' WHERE chatId=22")
        result, session, _ = self.run_send(on_request=collide)
        self.assertEqual(session.commands, [])
        self.assertEqual(result['error']['reason'], 'ambiguous_room_title')

    def test_search_failure_keeps_only_bounded_numeric_stats_in_response_and_status(self):
        session = Session(self.deliver_bundle)
        stats = {'polls': 20, 'tables': 1, 'rows': 4, 'titled_rows': 3, 'matches': 0}
        session.lines = [json.dumps({'submission_attempted': False, 'error': 'no_matching_chat_candidates',
                                     'search_stats': {**stats, 'title': 'private', 'unknown': 42, 'elapsed_ms': True}})]
        with patch('native_send.subprocess.Popen', return_value=session):
            result = send(self.reader, self.args)
        self.assertEqual(session.commands, [])
        self.assertEqual((result['state'], result['submission_attempted']), ('not_submitted', False))
        self.assertEqual(result.get('search_stats'), stats)
        status = execute(self.reader, 'kakao_check_send', self.args)
        self.assertEqual(status['failure']['reason'], 'no_matching_chat_candidates')
        self.assertEqual(status['native_observation']['search_stats'], stats)

    def test_bad_search_counts_never_reach_status(self):
        session = Session(self.deliver_bundle)
        stats = {'polls': True, 'tables': -1, 'rows': 10001, 'titled_rows': 'private', 'matches': 1.5}
        session.lines = [json.dumps({'submission_attempted': False, 'error': 'chat_search_timeout', 'search_stats': stats})]
        with patch('native_send.subprocess.Popen', return_value=session):
            result = send(self.reader, self.args)
        self.assertNotIn('search_stats', result)
        self.assertNotIn('search_stats', execute(self.reader, 'kakao_check_send', self.args)['native_observation'])

    def test_room_without_exclusive_history_stops_before_opening_any_window(self):
        self.reader.db.execute("INSERT INTO NTChatMessage SELECT 22,logId+100,0,authorId,1,message,0,'{}' FROM NTChatMessage WHERE chatId=77")
        self.assert_stopped_before_helper('room_identity_evidence_insufficient')

    def test_unnamed_large_room_stops_before_opening_any_window(self):
        self.reader.db.execute('DELETE FROM NTOpenLink')
        self.assert_stopped_before_helper('room_title_unverifiable')

    def test_history_copied_to_another_room_after_preparation_stops_before_submit(self):
        def copy_history():
            self.reader.db.execute("INSERT INTO NTChatMessage SELECT 22,logId+100,0,authorId,1,message,0,'{}' FROM NTChatMessage WHERE chatId=77")
        result, session, _ = self.run_send(on_request=copy_history)
        self.assertEqual(session.commands, [])
        self.assertEqual(result['state'], 'not_submitted')
        self.assertEqual(result['parts'][0]['state'], 'pending')

    def test_wrong_room_window_reported_by_the_helper_is_not_submitted(self):
        session = Session(self.deliver_bundle)
        session.lines = [json.dumps({'submission_attempted': False, 'error': 'ambiguous_chat_window_identity',
                                     'identity_check': {'resolution': 'identity_conflict'}})]
        with patch('native_send.subprocess.Popen', return_value=session):
            result = send(self.reader, self.args)
        self.assertEqual(session.commands, [])
        self.assertEqual((result['state'], result['submission_attempted']), ('not_submitted', False))
        self.assertEqual(result['error']['reason'], 'ambiguous_chat_window_identity')

    def test_renamed_room_after_preparation_stops_before_submit(self):
        def rename():
            self.reader.db.execute("UPDATE NTOpenLink SET linkName='다른 이름' WHERE linkId=5")
        result, session, _ = self.run_send(on_request=rename)
        self.assertEqual(session.commands, [])
        self.assertEqual(result['state'], 'not_submitted')

    def test_direct_chat_with_incomplete_cache_keeps_full_participant_requirement(self):
        self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=3,displayMemberIds=? WHERE chatId=22', (plistlib.dumps([3]),))
        with self.assertRaisesRegex(ValueError, 'complete_cached_participants_required'):
            recipient(self.reader, '22:0')

    def test_small_group_with_complete_cache_keeps_participant_identity(self):
        self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=4,displayMemberIds=? WHERE chatId=77', (plistlib.dumps([2, 3, 4]),))
        self.reader.db.execute("INSERT INTO NTUser VALUES(1,5,'나',NULL,NULL),(2,5,'둘',NULL,NULL),(3,5,'셋',NULL,NULL),(4,5,'넷',NULL,NULL)")
        route = recipient(self.reader, ROOM)
        self.assertEqual(route['members'], ['나', '넷', '둘', '셋'])
        self.assertNotIn('identity', route)

    def mark_unknown(self, request_id):
        with Journal('kakaotalk').open(write=True) as db:
            db.execute("UPDATE plans SET state='unknown' WHERE id=?", ('kakaotalk:' + request_id,))

    def test_renamed_room_after_an_unknown_outcome_still_blocks_a_new_request(self):
        self.run_send(lambda number: {'part': number, 'submission_attempted': True})
        self.assertEqual(Journal('kakaotalk').inspect(self.args['request_id'])[0]['state'], 'unknown')
        self.reader.db.execute("UPDATE NTOpenLink SET linkName='바뀐 합성 이름' WHERE linkId=5")
        with self.assertRaisesRegex(ValueError, 'prior_attempt_uncertain'):
            self.run_send(args={**self.args, 'request_id': 'large-room-0002'})

    def legacy_plan(self, request_id, state, member_count, created=None):
        """A plan an older version wrote, fingerprinted with the member count it saw."""
        payload = {'account_id': '1', 'room_id': ROOM, 'kind': 'text', 'text': '승인한 내용', 'baseline': 52, 'text_step_required': True,
                   'destination': {'room_id': ROOM, 'member_ids': 'old', 'member_count': member_count},
                   'policy': {'version': 'exact-v2', 'label': False}}
        journal = Journal('kakaotalk')
        journal.seed_legacy([(request_id, payload, 'prepared' if state == 'prepared' else 'unknown', created or journal.now())])
        with journal.open(write=True) as db:
            db.execute('UPDATE plans SET state=? WHERE id=?', (state, 'kakaotalk:' + request_id))
    def text_args(self, request_id):
        return {**self.args, 'attachment_paths': None, 'request_id': request_id, 'text': '승인한 내용'}

    def test_unknown_recorded_with_member_counts_by_older_versions_still_blocks(self):
        self.legacy_plan('older-version-01', 'unknown', '545')
        with patch('native_send.subprocess.Popen') as launch:
            with self.assertRaisesRegex(ValueError, 'prior_attempt_uncertain'):
                send(self.reader, self.text_args('large-room-0003'))
            launch.assert_not_called()

    def test_older_prepared_id_cannot_start_beside_an_uncertain_copy(self):
        self.legacy_plan('older-version-02', 'unknown', '545')
        self.legacy_plan('older-version-03', 'prepared', '544')
        with patch('native_send.subprocess.Popen') as launch:
            with self.assertRaises(ValueError):
                send(self.reader, self.text_args('older-version-03'))
            launch.assert_not_called()
        self.assertEqual(Journal('kakaotalk').inspect('older-version-03')[0]['state'], 'prepared')

    def test_same_request_id_with_other_frozen_recipient_details_conflicts(self):
        self.legacy_plan('older-version-06', 'prepared', '545')
        with patch('native_send.subprocess.Popen') as launch:
            with self.assertRaisesRegex(ValueError, 'request_id_content_or_authorization_conflict'):
                send(self.reader, self.text_args('older-version-06'))
            launch.assert_not_called()

    def cua_begin(self, args, plan):
        executor = {'thread_id': 'large-room-cua-thread', 'model': 'gpt-6-luna', 'reasoning': 'low', 'settings_verified': True, 'same_mac_verified': True}
        return execute(self.reader, 'kakao_begin_send', {'request_id': args['request_id'], 'prepare_token': plan['prepare_token'],
                                                         'recipient_fingerprint': plan['recipient_fingerprint'], 'executor': executor})

    def test_cua_begin_keeps_its_member_snapshot_check_for_large_rooms(self):
        args = {**self.text_args('large-room-cua-1'), 'kind': 'text'}
        plan = execute(self.reader, 'kakao_prepare_send', args)
        self.reader.db.execute('UPDATE NTChatRoom SET displayMemberIds=? WHERE chatId=77', (plistlib.dumps([3, 5]),))
        with self.assertRaisesRegex(ValueError, 'recipient_changed_since_preparation'):
            self.cua_begin(args, plan)

    def test_prepared_plan_for_other_recipient_details_is_never_aliased(self):
        args = {**self.text_args('large-room-cua-3'), 'kind': 'text'}
        first = execute(self.reader, 'kakao_prepare_send', args)
        self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=546 WHERE chatId=77')
        again = {**args, 'request_id': 'large-room-cua-4'}
        second = execute(self.reader, 'kakao_prepare_send', again)
        self.assertEqual(second['request_id'], 'large-room-cua-4')
        self.assertNotEqual(first['recipient_fingerprint'], second['recipient_fingerprint'])
        self.assertEqual(execute(self.reader, 'kakao_prepare_send', again)['request_id'], 'large-room-cua-4')

    def test_member_list_longer_than_the_room_never_uses_history_identity(self):
        self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=3,displayMemberIds=? WHERE chatId=77', (plistlib.dumps([2, 3, 4]),))
        with self.assertRaisesRegex(ValueError, 'complete_cached_participants_required'):
            recipient(self.reader, ROOM)

    def test_cache_becoming_complete_mid_send_keeps_the_mode_chosen_at_start(self):
        self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=5,displayMemberIds=? WHERE chatId=77', (plistlib.dumps([3, 2]),))
        def complete():
            self.reader.db.execute('UPDATE NTChatRoom SET activeMembersCount=3 WHERE chatId=77')
        result, session, _ = self.run_send(on_request=complete)
        self.assertEqual(session.request['identity'], 'history')
        self.assertEqual(result['state'], 'submitted')

    def test_direct_chat_without_its_profile_never_uses_history_identity(self):
        self.reader.db.execute("UPDATE NTChatRoom SET chatName='합성 별칭',activeMembersCount=3,displayMemberIds=? WHERE chatId=22", (plistlib.dumps([3]),))
        self.reader.db.execute('DELETE FROM NTUser WHERE userId=3')
        with self.assertRaisesRegex(ValueError, 'complete_cached_participants_required'):
            recipient(self.reader, '22:0')

    def test_unreadable_member_list_never_uses_history_identity(self):
        self.reader.db.execute("UPDATE NTChatRoom SET displayMemberIds=x'00ff' WHERE chatId=77")
        self.assert_stopped_before_helper('complete_cached_participants_required')

    def test_decomposed_spelling_of_the_same_title_is_a_same_title_room(self):
        self.reader.db.execute('UPDATE NTChatRoom SET chatName=? WHERE chatId=22', (unicodedata.normalize('NFD', '합성 오픈채팅'),))
        self.assert_stopped_before_helper('ambiguous_room_title')

    def test_one_exclusive_text_is_not_enough_evidence(self):
        self.reader.db.execute("INSERT INTO NTChatMessage VALUES(22,140,0,3,1,?,0,'{}')", (ANCHORS[1],))
        self.assert_stopped_before_helper('room_identity_evidence_insufficient')

    def test_window_switch_before_the_caption_stops_without_resending(self):
        args = {**self.args, 'text': '합성 캡션'}
        def scenario(number):
            if number == 0:
                return self.deliver_bundle(0)
            return {'part': number, 'submission_attempted': False, 'error': 'room_identity_changed'}
        result, session, _ = self.run_send(scenario, args)
        self.assertEqual(session.commands, ['submit 0', 'submit 1'])
        self.assertEqual(result['state'], 'unknown')
        self.assertEqual([(p['kind'], p['state']) for p in result['parts']], [('photos', 'confirmed'), ('text', 'failed')])
        self.assertEqual(result['parts'][1]['note'], 'room_identity_changed')
        with self.assertRaisesRegex(ValueError, 'prior_attempt_uncertain'):
            self.run_send(scenario, {**args, 'request_id': 'large-room-0004'})

    def test_app_only_title_hint_is_not_accepted_for_history_identity(self):
        result, _, launch = self.run_send(args={**self.args, 'room_title_hint': '앱에서만 보이는 이름'})
        launch.assert_not_called()
        self.assertEqual((result['state'], result['error']['reason']), ('not_submitted', 'room_title_hint_unsupported_for_large_room'))

    def test_duplicate_title_window_before_submit_keeps_its_reason_in_the_journal(self):
        session = Session(self.deliver_bundle)
        check = {'resolution': 'duplicate_title_window', 'candidate_states': ['duplicate_title_window', 'duplicate_title_window'], 'rounds': 1}
        session.lines = [json.dumps({'submission_attempted': False, 'error': 'duplicate_title_window', 'identity_check': check})]
        with patch('native_send.subprocess.Popen', return_value=session):
            result = send(self.reader, self.args)
        self.assertEqual(session.commands, [])
        status = execute(self.reader, 'kakao_check_send', self.args)
        self.assertEqual((result['state'], status['failure']['reason']), ('not_submitted', 'duplicate_title_window'))
        stored = Journal('kakaotalk').inspect(self.args['request_id'])[1]['native_observation']['identity_check']
        self.assertEqual((stored['resolution'], stored['candidate_states']), ('duplicate_title_window', ['duplicate_title_window'] * 2))


    def test_preflight_limit_keeps_its_reason_phase_and_timings_in_the_journal(self):
        session = Session(self.deliver_bundle)
        check = {'resolution': 'identity_check_deadline', 'phase': 'opened_chat', 'candidate_states': ['anchor_missing'],
                 'rounds': 2, 'elapsed_ms': 70250, 'slowest_round_ms': 35100, 'verified_windows': 0}
        session.lines = [json.dumps({'submission_attempted': False, 'error': 'identity_check_deadline', 'identity_check': check})]
        with patch('native_send.subprocess.Popen', return_value=session):
            result = send(self.reader, self.args)
        self.assertEqual(session.commands, [])
        self.assertEqual((result['state'], result['submission_attempted']), ('not_submitted', False))
        self.assertEqual(execute(self.reader, 'kakao_check_send', self.args)['failure']['reason'], 'identity_check_deadline')
        stored = Journal('kakaotalk').inspect(self.args['request_id'])[1]['native_observation']['identity_check']
        self.assertEqual(stored, check)

    def test_recheck_limit_before_the_bundle_is_not_submitted_and_never_uncertain(self):
        check = {'resolution': 'identity_check_deadline', 'phase': 'recheck', 'rounds': 1, 'elapsed_ms': 20400}
        result, session, _ = self.run_send(lambda number: {'part': number, 'submission_attempted': False,
                                                           'error': 'identity_check_deadline', 'identity_check': check})
        self.assertEqual(session.commands, ['submit 0'])
        self.assertEqual((result['state'], result['parts'][0]['state'], result['parts'][0]['note']),
                         ('not_submitted', 'failed', 'identity_check_deadline'))
        # Nothing reached the room, so a later approved request is not blocked as uncertain.
        later, _, _ = self.run_send(args={**self.args, 'request_id': 'large-room-0005'})
        self.assertEqual(later['state'], 'submitted')


if __name__ == '__main__':
    unittest.main()
