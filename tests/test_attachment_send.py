import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import struct
import sys
import tempfile
import unicodedata
import unittest
from contextlib import contextmanager, nullcontext
from unittest.mock import patch
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'src'))
import native_send
from native_send import part_timeouts, send
from outgoing import execute
from send_journal import Journal
from send_parts import attachment_paths, expectation, image_meta, match_part, part_expectation, plan_parts
from test_tools import Fixture


def png(width, height):
    return b'\x89PNG\r\n\x1a\n' + struct.pack('>I', 13) + b'IHDR' + struct.pack('>II', width, height) + bytes(40)


def jpeg(width, height):
    app0 = b'\xff\xe0' + struct.pack('>H', 16) + b'JFIF\x00' + bytes(9)
    sof = b'\xff\xc0' + struct.pack('>HBHH', 17, 8, height, width) + bytes(12)
    return b'\xff\xd8' + app0 + sof + bytes(20)


def row(log, kind, message, attachment):
    return {'logId': str(log), 'msgId': '0', 'type': str(kind), 'message': message, 'attachment': json.dumps(attachment)}


class EvidenceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
    def tearDown(self):
        self.temp.cleanup()
    def expect(self, name, data):
        path = Path(self.temp.name) / name
        path.write_bytes(data)
        return expectation({'path': str(path), 'filename': name, 'bytes': len(data)})

    def test_image_formats_report_pixel_size(self):
        self.assertEqual(image_meta(png(64, 48)), ('png', (64, 48)))
        self.assertEqual(image_meta(jpeg(4000, 3000)), ('jpeg', (4000, 3000)))
        self.assertEqual(image_meta(b'GIF89a' + struct.pack('<HH', 10, 20) + bytes(8)), ('gif', (10, 20)))
        vp8x = b'RIFF' + bytes(4) + b'WEBPVP8X' + bytes(8) + (99).to_bytes(3, 'little') + (49).to_bytes(3, 'little')
        self.assertEqual(image_meta(vp8x), ('webp', (100, 50)))
        self.assertIsNone(image_meta(b'plain text file'))

    def test_single_photo_row_type_2(self):
        data = png(64, 64)
        expected = self.expect('a.png', data)
        rows = [row(31, 2, '사진', {'s': len(data), 'mt': 'image/png', 'w': 64, 'h': 64})]
        self.assertEqual(match_part(expected, rows), {'state': 'confirmed', 'message_id': '31:0', 'evidence': 'photo'})
        for wrong in ({'s': len(data) + 1, 'mt': 'image/png', 'w': 64, 'h': 64}, {'s': len(data), 'mt': 'image/jpg', 'w': 64, 'h': 64},
                      {'s': len(data), 'mt': 'image/png', 'w': 32, 'h': 64}):
            self.assertEqual(match_part(expected, [row(31, 2, '사진', wrong)]), {'state': 'unknown', 'note': 'evidence_mismatch'})

    def test_rotated_photo_dimensions_still_match(self):
        data = jpeg(4000, 3000)
        expected = self.expect('b.jpg', data)
        rows = [row(31, 2, '사진', {'s': len(data), 'mt': 'image/jpg', 'w': 3000, 'h': 4000})]
        self.assertEqual(match_part(expected, rows)['state'], 'confirmed')

    def test_file_row_type_18_matches_name_size_and_sha1(self):
        data = b'synthetic notes\n'
        expected = self.expect('노트.txt', data)
        attachment = {'name': unicodedata.normalize('NFD', '노트.txt'), 'size': len(data), 'cs': hashlib.sha1(data).hexdigest().upper()}
        self.assertEqual(match_part(expected, [row(32, 18, '노트.txt', attachment)]),
                         {'state': 'confirmed', 'message_id': '32:0', 'evidence': 'file'})
        self.assertEqual(match_part(expected, [row(32, 18, '노트.txt', {**attachment, 'cs': '0' * 40})])['state'], 'unknown')
        self.assertEqual(match_part(expected, [row(32, 18, '다른.txt', {**attachment, 'name': '다른.txt'})])['state'], 'unknown')

    def test_bundled_photos_row_type_27_expands_in_paste_order(self):
        first, second = jpeg(64, 64), jpeg(4000, 3000)
        bundle = row(33, 27, '사진 2장', {'sl': [len(first), len(second)], 'mtl': ['image/jpg', 'image/jpg'], 'wl': [64, 4000], 'hl': [64, 3000]})
        self.assertEqual(match_part(self.expect('1.jpg', first), [bundle]),
                         {'state': 'confirmed', 'message_id': '33:0', 'evidence': 'photo', 'position': 0})
        self.assertEqual(match_part(self.expect('2.jpg', second), [bundle])['position'], 1)
        broken = row(33, 27, '사진 2장', {'sl': [len(first)], 'mtl': ['image/jpg', 'image/jpg'], 'wl': [64], 'hl': [64]})
        self.assertEqual(match_part(self.expect('1.jpg', first), [broken]), {'state': 'unknown', 'note': 'evidence_mismatch'})

    def test_mixed_photo_and_file_rows_map_to_their_own_parts(self):
        photo, text = png(8, 8), b'notes'
        rows = [row(34, 2, '사진', {'s': len(photo), 'mt': 'image/png', 'w': 8, 'h': 8}),
                row(35, 18, 'n.txt', {'name': 'n.txt', 'size': len(text), 'cs': hashlib.sha1(text).hexdigest()})]
        self.assertEqual(match_part(self.expect('p.png', photo), rows)['message_id'], '34:0')
        self.assertEqual(match_part(self.expect('n.txt', text), rows)['message_id'], '35:0')

    def test_two_matching_items_or_no_rows_never_confirm(self):
        data = png(8, 8)
        expected = self.expect('p.png', data)
        same = {'s': len(data), 'mt': 'image/png', 'w': 8, 'h': 8}
        self.assertEqual(match_part(expected, [row(31, 2, '사진', same), row(32, 2, '사진', same)]), {'state': 'unknown', 'note': 'multiple_matches'})
        self.assertEqual(match_part(expected, []), {'state': 'unknown', 'note': 'not_observed'})
        self.assertEqual(match_part({'kind': 'text', 'text': 'caption'}, [row(31, 1, 'caption', {})])['evidence'], 'text')

    def bundle_rows(self, log, photos, order=None):
        order = list(range(len(photos))) if order is None else order
        return row(log, 27, '사진 %d장' % len(order), {'sl': [len(photos[i]) for i in order], 'mtl': ['image/jpg'] * len(order),
                                                       'wl': [64 + i for i in order], 'hl': [48] * len(order)})
    def photos_part(self, count):
        photos = [jpeg(64 + i, 48) + bytes(i) for i in range(count)]
        expected = {'kind': 'photos', 'photos': [self.expect('%d.jpg' % i, data) for i, data in enumerate(photos)]}
        return photos, expected

    def test_consecutive_photos_plan_as_one_part_and_others_stay_alone(self):
        names = [('a.jpg', jpeg(64, 48)), ('b.png', png(8, 8)), ('c.txt', b'notes'), ('d.jpg', jpeg(10, 10))]
        snapshots = [{'path': str(Path(self.temp.name) / name), 'filename': name, 'bytes': len(data), 'sha256': hashlib.sha256(data).hexdigest()}
                     for name, data in names]
        expectations = [self.expect(name, data) for name, data in names]
        parts = plan_parts(snapshots, expectations, 'caption')
        self.assertEqual([(p['kind'], p.get('indices', p.get('index'))) for p in parts], [('photos', [0, 1]), ('file', 2), ('file', 3), ('text', None)])
        self.assertEqual(parts[0]['files'], [{'bytes': s['bytes'], 'sha256': s['sha256']} for s in snapshots[:2]])
        self.assertEqual(part_expectation(parts[0], expectations, 'caption'), {'kind': 'photos', 'photos': expectations[:2]})
        self.assertEqual([p['kind'] for p in plan_parts(snapshots[2:], expectations[2:], '')], ['file', 'file'])
        self.assertEqual([p.get('indices') for p in plan_parts(snapshots[:2] + snapshots[3:], expectations[:2] + expectations[3:], '')], [[0, 1, 2]])

    def test_bundled_part_confirms_only_from_one_type_27_row_in_order(self):
        photos, expected = self.photos_part(3)
        self.assertEqual(match_part(expected, [self.bundle_rows(40, photos)]), {'state': 'confirmed', 'message_id': '40:0', 'evidence': 'photos'})

    def test_bundled_part_failures_stay_unknown(self):
        photos, expected = self.photos_part(2)
        separate = [row(50 + i, 2, '사진', {'s': len(data), 'mt': 'image/jpg', 'w': 64 + i, 'h': 48}) for i, data in enumerate(photos)]
        self.assertEqual(match_part(expected, separate), {'state': 'unknown', 'note': 'photos_sent_separately'})
        self.assertEqual(match_part(expected, separate[:1]), {'state': 'unknown', 'note': 'evidence_mismatch'})
        self.assertEqual(match_part(expected, [self.bundle_rows(40, photos, [0])]), {'state': 'unknown', 'note': 'evidence_mismatch'})
        self.assertEqual(match_part(expected, [self.bundle_rows(40, photos, [1, 0])]), {'state': 'unknown', 'note': 'evidence_mismatch'})
        resized = json.loads(self.bundle_rows(40, photos)['attachment'])
        resized['sl'][1] += 1
        self.assertEqual(match_part(expected, [row(40, 27, '사진 2장', resized)]), {'state': 'unknown', 'note': 'evidence_mismatch'})
        self.assertEqual(match_part(expected, [self.bundle_rows(40, photos), self.bundle_rows(41, photos)]), {'state': 'unknown', 'note': 'multiple_matches'})
        self.assertEqual(match_part(expected, [self.bundle_rows(40, photos), separate[0]]), {'state': 'unknown', 'note': 'multiple_matches'})
        self.assertEqual(match_part(expected, [self.bundle_rows(40, photos + [jpeg(99, 48)])]), {'state': 'unknown', 'note': 'evidence_mismatch'})
        self.assertEqual(match_part(expected, []), {'state': 'unknown', 'note': 'not_observed'})

    def test_bundled_part_waits_fit_the_per_attachment_tool_deadline(self):
        source = (Path(__file__).resolve().parents[1] / 'src/send-tools.mjs').read_text()
        per_attachment = int(re.search(r'PART_TIMEOUT_MS=(\d+)', source).group(1)) / 1000
        self.assertEqual(part_timeouts({'kind': 'file', 'index': 0}), (40, 20))
        for count in range(2, 11):
            result, confirm = part_timeouts({'kind': 'photos', 'indices': list(range(count))})
            self.assertGreater(result, 40)
            self.assertGreater(confirm, 20)
            # A part's recipient recheck takes a few seconds; the tool budget grants one per-attachment slot per photo.
            self.assertLessEqual(result + confirm + 5, per_attachment * count)

    def test_attachment_paths_accept_only_1_to_10(self):
        self.assertEqual(attachment_paths({}), [])
        self.assertEqual(attachment_paths({'attachment_paths': ['/a']}), ['/a'])
        for value in ([], ['/a'] * 11, '/a'):
            with self.assertRaisesRegex(ValueError, 'attachment_paths_requires_1_to_10_paths'):
                attachment_paths({'attachment_paths': value})


class Session:
    """Scripted direct-send helper: answers each 'submit <n>' through a scenario callback."""
    pid = 99999999
    def __init__(self, scenario):
        self.scenario, self.commands, self.lines, self.request = scenario, [], [json.dumps({'ready': True})], None
        session = self
        class Input:
            def write(self, value):
                if session.request is None:
                    session.request = json.loads(value)
                    return
                command = value.strip()
                session.commands.append(command)
                result = session.scenario(int(command.split()[1]))
                if result is not None:
                    session.lines.append(json.dumps(result))
            def flush(self): pass
            def close(self): pass
        class Output:
            def readline(self): return session.lines.pop(0) + '\n' if session.lines else ''
            def close(self): pass
        self.stdin, self.stdout = Input(), Output()
    def wait(self, timeout=None): return 0
    def poll(self): return 0


class AttachmentSendTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.env = patch.dict(os.environ, {'CUA_SEND_STATE_DIR': self.temp.name + '/state'})
        self.env.start()
        self.reader = Fixture()
        self.reader.db.execute('UPDATE NTChatRoom SET displayMemberIds=? WHERE chatId=22', (plistlib.dumps([1, 3]),))
        self.reader.db.execute("UPDATE NTUser SET displayName='고유 친구' WHERE userId=3")
        @contextmanager
        def fresh(): yield self.reader
        self.patches = [patch('native_send.fresh_reader', fresh), patch('native_send.stop_helper', return_value=True),
                        patch('native_send.desktop_access', return_value=nullcontext({})),
                        patch('native_send.ATTACHMENT_CONFIRM_TIMEOUT', 0), patch('native_send.ATTACHMENT_CONFIRM_FILE_TIMEOUT', 0),
                        patch('select.select', side_effect=lambda r, w, x, t: (r, [], []))]
        for item in self.patches:
            item.start()
        self.photo = png(64, 48)
        self.notes = b'synthetic notes'
        self.paths = [self.file('photo.png', self.photo), self.file('notes.txt', self.notes)]
        self.args = dict(request_id='attach-test-0001', room_id='22:0', attachment_paths=self.paths, text='caption', user_authorized=True)
        self.log = 30
    def tearDown(self):
        for item in reversed(self.patches):
            item.stop()
        self.env.stop()
        self.reader.db.close()
        self.temp.cleanup()
    def file(self, name, data):
        path = Path(self.temp.name) / name
        path.write_bytes(data)
        return str(path)
    def insert(self, kind, message, attachment):
        self.log += 1
        self.reader.db.execute('INSERT INTO NTChatMessage VALUES(22,?,0,1,?,?,0,?)', (self.log, kind, message, json.dumps(attachment)))
    def deliver(self, number, content=None):
        content = number if content is None else content
        if content == 0:
            self.insert(2, '사진', {'s': len(self.photo), 'mt': 'image/png', 'w': 64, 'h': 48})
        elif content == 1:
            self.insert(18, 'notes.txt', {'name': 'notes.txt', 'size': len(self.notes), 'cs': hashlib.sha1(self.notes).hexdigest()})
        else:
            self.insert(1, 'caption', {})
        return {'part': number, 'submission_attempted': True, 'action_ok': False, 'sheet_closed': True, 'pasteboard_restored': True}
    def run_send(self, scenario, args=None):
        session = Session(scenario)
        with patch('native_send.subprocess.Popen', return_value=session) as launch:
            result = send(self.reader, args or self.args)
        return result, session, launch

    def test_files_then_caption_are_each_journaled_and_confirmed_in_order(self):
        before = []
        def scenario(number):
            before.append(Journal('kakaotalk').inspect(self.args['request_id'])[0]['parts'][number]['state'])
            return self.deliver(number)
        result, session, _ = self.run_send(scenario)
        self.assertEqual(result['state'], 'submitted')
        self.assertTrue(result['db_confirmed'])
        self.assertEqual(session.commands, ['submit 0', 'submit 1', 'submit 2'])
        self.assertEqual(before, ['attempting'] * 3)
        self.assertEqual([(p['kind'], p['state'], p['evidence'], p['message_id']) for p in result['parts']],
                         [('file', 'confirmed', 'photo', '31:0'), ('file', 'confirmed', 'file', '32:0'), ('text', 'confirmed', 'text', '33:0')])
        self.assertEqual([item['filename'] for item in session.request['attachments']], ['photo.png', 'notes.txt'])
        self.assertEqual(session.request['parts'], [[0], [1]])
        self.assertEqual(session.request['text'], 'caption')
        stored = Journal('kakaotalk').inspect(self.args['request_id'])
        self.assertEqual(stored[0]['parts'], result['parts'])
        self.assertNotIn('notes.txt', json.dumps(stored))
        self.assertNotIn(self.temp.name, json.dumps(stored))
        replay, _, launch = self.run_send(scenario)
        self.assertTrue(replay['replayed'])
        self.assertEqual(replay['parts'], result['parts'])
        launch.assert_not_called()

    def photo_args(self, request_id):
        self.second = png(32, 24)
        paths = [self.paths[0], self.file('second.png', self.second), self.paths[1]]
        return {**self.args, 'request_id': request_id, 'attachment_paths': paths}

    def test_consecutive_photos_go_as_one_bundled_part(self):
        args = self.photo_args('attach-bundle-01')
        timeouts = []
        def scenario(number):
            if number == 0:
                self.insert(27, '사진 2장', {'sl': [len(self.photo), len(self.second)], 'mtl': ['image/png'] * 2, 'wl': [64, 32], 'hl': [48, 24]})
                return {'part': 0, 'submission_attempted': True, 'sheet_closed': True}
            return self.deliver(number, number)
        with patch('native_send.confirm_part', wraps=native_send.confirm_part) as confirm:
            result, session, _ = self.run_send(scenario, args)
            timeouts = [call.args[4] for call in confirm.call_args_list]
        self.assertEqual(result['state'], 'submitted')
        self.assertEqual(session.commands, ['submit 0', 'submit 1', 'submit 2'])
        self.assertEqual(session.request['parts'], [[0, 1], [2]])
        self.assertEqual([item['filename'] for item in session.request['attachments']], ['photo.png', 'second.png', 'notes.txt'])
        self.assertEqual(timeouts, [native_send.ATTACHMENT_CONFIRM_FILE_TIMEOUT, 0, 0])
        bundle = result['parts'][0]
        self.assertEqual((bundle['kind'], bundle['state'], bundle['evidence'], bundle['message_id'], bundle['indices']), ('photos', 'confirmed', 'photos', '31:0', [0, 1]))
        self.assertEqual(bundle['files'], [{'bytes': len(data), 'sha256': hashlib.sha256(data).hexdigest()} for data in (self.photo, self.second)])
        self.assertEqual([(p['kind'], p['state']) for p in result['parts'][1:]], [('file', 'confirmed'), ('text', 'confirmed')])
        stored = Journal('kakaotalk').inspect(args['request_id'])
        self.assertEqual(stored[0]['parts'], result['parts'])
        self.assertEqual(stored[1]['file_hash'], [hashlib.sha256(data).hexdigest() for data in (self.photo, self.second, self.notes)])
        replay, _, launch = self.run_send(scenario, args)
        self.assertTrue(replay['replayed'])
        launch.assert_not_called()
        with self.assertRaisesRegex(ValueError, 'conflict'):
            send(self.reader, {**args, 'attachment_paths': [args['attachment_paths'][i] for i in (1, 0, 2)]})

    def test_photos_sent_separately_stop_as_unknown_without_resending(self):
        args = self.photo_args('attach-bundle-02')
        def scenario(number):
            self.insert(2, '사진', {'s': len(self.photo), 'mt': 'image/png', 'w': 64, 'h': 48})
            self.insert(2, '사진', {'s': len(self.second), 'mt': 'image/png', 'w': 32, 'h': 24})
            return {'part': number, 'submission_attempted': True, 'sheet_closed': True}
        result, session, _ = self.run_send(scenario, args)
        self.assertEqual(session.commands, ['submit 0'])
        self.assertEqual(result['state'], 'unknown')
        self.assertEqual([p['state'] for p in result['parts']], ['unknown', 'pending', 'pending'])
        self.assertEqual(result['parts'][0]['note'], 'photos_sent_separately')
        self.assertEqual(result['error']['reason'], 'submission_unconfirmed_do_not_resend')

    def test_send_stops_at_first_unconfirmed_part_and_never_resubmits(self):
        def scenario(number):
            return self.deliver(0) if number == 0 else {'part': number, 'submission_attempted': True, 'sheet_closed': True}
        result, session, _ = self.run_send(scenario)
        self.assertEqual(session.commands, ['submit 0', 'submit 1'])
        self.assertEqual(result['state'], 'unknown')
        self.assertEqual([p['state'] for p in result['parts']], ['confirmed', 'unknown', 'pending'])
        self.assertEqual(result['parts'][1]['note'], 'not_observed')
        self.assertEqual(result['error']['reason'], 'submission_unconfirmed_do_not_resend')
        replay, _, launch = self.run_send(scenario)
        self.assertEqual(replay['state'], 'unknown')
        with self.assertRaisesRegex(ValueError, 'prior_attempt_uncertain'):
            self.run_send(scenario, {**self.args, 'request_id': 'attach-test-0002'})
        launch.assert_not_called()

    def test_rejected_first_sheet_is_not_submitted(self):
        result, session, _ = self.run_send(lambda number: {'part': number, 'submission_attempted': False, 'error': 'attachment_sheet_filename_mismatch'})
        self.assertEqual(session.commands, ['submit 0'])
        self.assertEqual(result['state'], 'not_submitted')
        self.assertEqual(result['effect'], 'none')
        self.assertFalse(result['submission_attempted'])
        self.assertEqual([p['state'] for p in result['parts']], ['failed', 'pending', 'pending'])
        self.assertEqual(result['parts'][0]['note'], 'attachment_sheet_filename_mismatch')

    def test_rejected_later_sheet_after_a_confirmed_part_stays_unknown(self):
        def scenario(number):
            return self.deliver(0) if number == 0 else {'part': number, 'submission_attempted': False, 'error': 'attachment_sheet_count_mismatch'}
        result, _, _ = self.run_send(scenario)
        self.assertEqual(result['state'], 'unknown')
        self.assertEqual([p['state'] for p in result['parts']], ['confirmed', 'failed', 'pending'])

    def test_helper_lost_mid_part_is_unknown(self):
        result, session, _ = self.run_send(lambda number: None)
        self.assertEqual(session.commands, ['submit 0'])
        self.assertEqual(result['state'], 'unknown')
        self.assertIsNone(result['submission_attempted'])
        self.assertEqual([p['state'] for p in result['parts']], ['unknown', 'pending', 'pending'])

    def test_single_file_plan_binds_its_digest_and_multi_file_order_matters(self):
        single = {**self.args, 'request_id': 'attach-single-01', 'attachment_paths': self.paths[:1]}
        self.run_send(lambda number: self.deliver(number, 0 if number == 0 else 2), single)
        payload = Journal('kakaotalk').inspect(single['request_id'])[1]
        self.assertEqual((payload['kind'], payload['file_hash']), ('file', hashlib.sha256(self.photo).hexdigest()))
        self.run_send(lambda number: {'part': number, 'submission_attempted': False, 'error': 'no_submit_test'})
        payload = Journal('kakaotalk').inspect(self.args['request_id'])[1]
        self.assertEqual((payload['kind'], payload['file_hash']), ('files', [hashlib.sha256(self.photo).hexdigest(), hashlib.sha256(self.notes).hexdigest()]))
        with self.assertRaisesRegex(ValueError, 'conflict'):
            send(self.reader, {**self.args, 'attachment_paths': list(reversed(self.paths))})

    def test_invalid_attachments_fail_before_any_journal_or_helper(self):
        with patch('native_send.subprocess.Popen') as launch:
            for paths, reason in ((['relative.txt'], 'absolute'), ([self.temp.name + '/missing.txt'], 'attachment_unreadable'),
                                  ([self.paths[0]] * 11, 'attachment_paths_requires_1_to_10_paths')):
                with self.assertRaisesRegex(ValueError, reason):
                    send(self.reader, {**self.args, 'attachment_paths': paths})
            with self.assertRaisesRegex(ValueError, 'empty_or_whitespace'):
                send(self.reader, {**self.args, 'text': '   '})
            launch.assert_not_called()
        with self.assertRaisesRegex(ValueError, 'unknown_request_id'):
            Journal('kakaotalk').inspect(self.args['request_id'])

    def test_status_counts_bundled_photo_rows_as_photo_candidates(self):
        self.run_send(lambda number: {'part': number, 'submission_attempted': False, 'error': 'no_submit_test'})
        self.insert(27, '사진 2장', {'sl': [1, 2], 'mtl': ['image/jpg'] * 2, 'wl': [1, 1], 'hl': [1, 1]})
        status = execute(self.reader, 'kakao_check_send', {'request_id': self.args['request_id']})
        self.assertEqual(status['photo_candidates'], ['31:0'])


if __name__ == '__main__':
    unittest.main()
