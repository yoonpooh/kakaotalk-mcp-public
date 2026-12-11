import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'src'))
from outgoing import execute, labeled, file_info
from test_tools import Fixture


class OutgoingTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.home = Path(self.temp.name)
        self.patch = patch('outgoing.Path.home', return_value=self.home)
        self.patch.start()
        self.reader = Fixture()
        self.args = {'request_id': 'send-test-001', 'room_id': '22:0', 'text': '안녕\n두번째 줄', 'label':True}

    def tearDown(self):
        self.reader.db.close()
        self.patch.stop()
        self.temp.cleanup()

    def call(self, name, args=None):
        return execute(self.reader, 'kakao_' + name, self.args if args is None else args)

    def claim(self, plan):
        return {'request_id':self.args['request_id'], 'prepare_token':plan['prepare_token'],
                'recipient_fingerprint':plan['recipient_fingerprint'],
                'executor':{'model':'gpt-6-luna','reasoning':'low',
                            'thread_id':'synthetic-executor','same_mac_verified':True,'settings_verified':True}}

    def test_mandatory_marker_exact_first_line_and_no_double_prefix(self):
        for text in ['hello', '\nhello', '[AI발신] inline', '[AI발신]\r\nhello']:
            self.assertEqual(labeled(text).split('\n')[0], '[AI발신]')
        self.assertEqual(labeled('[AI발신]\nhello'), '[AI발신]\nhello')
        for text in [None, 'bad\x00', 'x' * 9901]:
            with self.assertRaises(ValueError): labeled(text)

    def test_prepare_and_claim_never_send_and_claim_is_persistent(self):
        before = list(self.reader.db.iterdump())
        first = self.call('prepare_send')
        again = self.call('prepare_send')
        self.assertEqual(first, again)
        self.assertEqual(first['text'], '[AI발신]\n안녕\n두번째 줄')
        self.assertFalse(first['sent'])
        key = self.claim(first)
        self.assertEqual(self.call('begin_send', key)['state'], 'attempt_started')
        with self.assertRaises(ValueError): self.call('begin_send', key)
        self.assertEqual(self.call('prepare_send')['state'], 'attempt_started')
        self.assertEqual(before, list(self.reader.db.iterdump()))
        self.assertEqual((self.home / '.codex/plugins/data/computer-use-send/journal.sqlite3').stat().st_mode & 0o777, 0o600)

    def test_conflicting_request_account_and_missing_room_fail(self):
        self.call('prepare_send')
        for changes in [{'text':'different'}, {'room_id':'9007199254740993:0'}, {'room_id':'88:0'}]:
            with self.assertRaises(ValueError): self.call('prepare_send', {**self.args, **changes})
        self.reader.db.execute('UPDATE NTChatContext SET userId=2')
        with self.assertRaises(ValueError): self.call('begin_send', {'request_id':self.args['request_id']})

    def test_changed_attachment_blocks_claim_and_standalone_marker(self):
        path = self.home / '한글 파일.pdf'
        path.write_bytes(b'%PDF-1.4 example')
        args = {**self.args, 'kind':'file', 'path':str(path), 'text':'', 'label':False}
        plan = self.call('prepare_send', args)
        self.assertEqual(plan['text'], '')
        self.assertEqual(plan['file']['filename'], path.name)
        path.write_bytes(b'changed')
        with self.assertRaises(ValueError): self.call('begin_send', {'request_id':self.args['request_id']})

    def test_attachment_validation_rejects_devices_fifos_empty_and_fake_photos(self):
        path = self.home / 'test.png'
        for content in [b'', b'not a png']:
            path.write_bytes(content)
            with self.assertRaises(ValueError): file_info(str(path), 'photo')
        path.write_bytes(b'\x89PNG\r\n\x1a\n' + b'fixture')
        self.assertEqual(file_info(str(path), 'photo')['bytes'], 15)
        with self.assertRaises(ValueError): file_info('relative.png', 'photo')
        fifo = self.home / 'fifo'
        os.mkfifo(fifo)
        with self.assertRaises(ValueError): file_info(str(fifo), 'file')
        with self.assertRaises(ValueError): file_info('/dev/null', 'file')
        with path.open('wb') as f: f.truncate(100 * 1024 * 1024 + 1)
        with self.assertRaises(ValueError): file_info(str(path), 'file')

    def test_check_filters_old_other_room_and_other_sender_without_claiming_delivery(self):
        plan = self.call('prepare_send')
        key = self.claim(plan)
        self.call('begin_send', key)
        for chat, log, author in [(22,29,1), (22,31,2), (9007199254740993,32,1), (22,33,1)]:
            self.reader.db.execute('INSERT INTO NTChatMessage VALUES(?,?,?,?,?,?,?,?)',
                (chat,log,0,author,1,plan['text'],1791896410,'{}'))
        result = self.call('check_send', key)
        self.assertEqual(result['text_matches'], ['33:0'])
        self.assertFalse(result['delivery_verified'])

    def test_file_and_photo_candidates_are_not_receipts(self):
        path = self.home / 'test.png'
        path.write_bytes(b'\x89PNG\r\n\x1a\nfixture')
        plan = self.call('prepare_send', {**self.args, 'kind':'photo', 'path':str(path), 'text':'', 'label':False})
        key = self.claim(plan)
        self.call('begin_send', key)
        for log, kind, data in [(31,2,{}), (32,18,{'name':'test.png'}), (33,18,{'name':'wrong.png'})]:
            self.reader.db.execute('INSERT INTO NTChatMessage VALUES(?,?,?,?,?,?,?,?)',
                (22,log,0,1,kind,'',1791896410,json.dumps(data)))
        result = self.call('check_send', key)
        self.assertEqual(result['photo_candidates'], ['31:0'])
        self.assertEqual(result['file_name_matches'], ['32:0'])
        self.assertFalse(result['delivery_verified'])

    def test_expired_plan_and_unknown_key_fail(self):
        with patch('outgoing.time.time', return_value=0): self.call('prepare_send')
        with self.assertRaises(ValueError): self.call('begin_send', {'request_id':self.args['request_id']})
        with self.assertRaises(ValueError): self.call('check_send', {'request_id':'not-found-123'})


if __name__ == '__main__': unittest.main()
