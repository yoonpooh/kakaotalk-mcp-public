import sqlite3
import plistlib
import sys
import unittest
import tempfile
import io
from email.message import Message
from unittest.mock import patch, MagicMock
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'src'))
from worker import event_batch_context, run_query, pair, validate_media_url, MediaRedirect, date_conditions, save_attachment, downloadable, get_attachment


class Fixture:
    def __init__(self):
        self.db=sqlite3.connect(':memory:')
        self.db.row_factory=sqlite3.Row
        self.db.executescript("""
          CREATE TABLE NTChatContext(userId INTEGER);
          INSERT INTO NTChatContext VALUES(1);
          CREATE TABLE NTUser(userId INTEGER,linkId INTEGER,displayName TEXT,friendNickName TEXT,nickName TEXT);
          INSERT INTO NTUser VALUES(1,0,'나',NULL,NULL),(2,0,'테스트 친구',NULL,NULL),(3,0,'테스트 친구',NULL,NULL);
          CREATE TABLE NTChatRoom(chatId INTEGER,linkId INTEGER,chatName TEXT,directChatMemberUserId INTEGER,
            countOfNewMessage INTEGER,lastSeenLogId INTEGER,lastUpdatedAt INTEGER,activeMembersCount INTEGER);
          INSERT INTO NTChatRoom VALUES(9007199254740993,0,NULL,2,2,10,1791936000,2),(22,0,NULL,3,0,30,1791930000,2);
          CREATE TABLE NTChatFolder(folderId TEXT,name TEXT,chatIds BLOB,sortOrder INTEGER,type INTEGER,hidden INTEGER);
          CREATE TABLE NTOpenLink(linkId INTEGER PRIMARY KEY,linkName TEXT);
          ALTER TABLE NTChatRoom ADD COLUMN type INTEGER DEFAULT 0;
          ALTER TABLE NTChatRoom ADD COLUMN displayMemberIds BLOB;
          ALTER TABLE NTChatRoom ADD COLUMN opaque BLOB;
          UPDATE NTChatRoom SET opaque=x'ffa1';
          CREATE TABLE NTChatMessage(chatId INTEGER,logId INTEGER,msgId INTEGER,authorId INTEGER,type INTEGER,
            message TEXT,sentAt INTEGER,attachment TEXT);
          INSERT INTO NTChatMessage VALUES
            (9007199254740993,10,0,1,1,'old',1791896400,'{}'),
            (9007199254740993,11,0,2,1,'100% literal_ quote''',1791896401,'{}'),
            (9007199254740993,12,0,2,20,'',1791896402,'{"alt":"emoticon","url":"secret"}'),
            (22,30,0,3,1,'other chat',1791896403,'{}');
        """)
    def query(self,sql,values=()):
        return [{k:str(v) if v is not None else None for k,v in dict(row).items()}
                for row in self.db.execute(sql,values)]


class ToolTests(unittest.TestCase):
    def setUp(self): self.reader=Fixture()
    def tearDown(self): self.reader.db.close()
    def test_event_cursor_seeds_and_only_reads_newer_cached_messages(self):
        seed=run_query(self.reader,'kakao_poll_events',{})
        self.assertEqual(seed,{'account_id':'1','cursor':'30','messages':[]})
        batch=run_query(self.reader,'kakao_poll_events',{'cursor':'10'})
        self.assertEqual([m['message_id'] for m in batch['messages']],['11:0','12:0','30:0'])
        self.assertNotIn('secret',str(batch))
        self.assertEqual(batch['cursor'],'30')
        with self.assertRaises(ValueError):run_query(self.reader,'kakao_poll_events',{'cursor':'1 OR 1=1'})
    def test_event_batch_metadata_keeps_unknown_mentions_and_attachments(self):
        self.assertEqual(event_batch_context('1', '{}'), {'plain_text': True})
        self.assertEqual(event_batch_context('1', None), {'plain_text': True})
        for kind, raw in [('1', '{invalid'), ('1', '[]'), ('1', '{"mentions":[{"user_id":1}]}'),
                          ('1', '{"url":"private"}'), ('2', '{}'), ('20', '{}')]:
            self.assertEqual(event_batch_context(kind, raw), {'plain_text': False})
        self.reader.db.execute("UPDATE NTChatMessage SET attachment=? WHERE logId=11", ('{"url":"private"}',))
        batch = run_query(self.reader, 'kakao_poll_events', {'cursor':'10'})
        self.assertEqual(batch['has_more'], False)
        self.assertEqual(batch['messages'][0]['batch_context'], {'plain_text': False})
        self.assertNotIn('private', str(batch))
        self.assertEqual(batch['messages'][1]['batch_context'], {'plain_text': False})

    def test_find_chats_retains_ambiguous_names_and_large_ids(self):
        page=run_query(self.reader,'kakao_list_chats',{'query':'테스트 친구','limit':1})
        self.assertEqual(page['chats'][0]['room_id'],'9007199254740993:0')
        self.assertEqual(page['next_offset'],1)
        next_page=run_query(self.reader,'kakao_list_chats',{'query':'테스트 친구','limit':1,'offset':1})
        self.assertEqual(next_page['chats'][0]['room_id'],'22:0')
    def test_messages_unread_pagination_and_no_private_urls(self):
        args={'room_id':'9007199254740993:0','unread_only':True,'limit':1}
        first=run_query(self.reader,'kakao_read_messages',args)
        self.assertEqual(first['messages'][0]['type'],'emoticon')
        self.assertNotIn('secret',str(first))
        second=run_query(self.reader,'kakao_read_messages',{**args,'offset':first['next_offset']})
        self.assertEqual(second['messages'][0]['text'],"100% literal_ quote'")
        self.assertIsNone(second['next_offset'])
        self.assertEqual(second['unread_count'],2)
    def test_open_chat_read_keeps_fractional_seconds_and_missing_times(self):
        db = self.reader.db
        db.execute('UPDATE NTChatRoom SET linkId=7,lastUpdatedAt=0 WHERE chatId=22')
        db.execute("INSERT INTO NTOpenLink VALUES(7,'열린 모임')")
        db.executemany("INSERT INTO NTChatMessage VALUES(22,?,0,3,1,?,?,'{}')", [
            (29, 'fractional time', 1791896403.25),
            (32, 'zero time', 0),
            (33, 'missing time', None),
        ])
        args = {'room_id': '22:7'}
        result = run_query(self.reader, 'kakao_read_messages', args)
        self.assertEqual([(m['message_id'], m['sent_at']) for m in result['messages']], [
            ('29:0', '2026-10-13T22:00:03.250000+09:00'),
            ('30:0', '2026-10-13T22:00:03+09:00'),
            ('32:0', None),
            ('33:0', None),
        ])
        dated = run_query(self.reader, 'kakao_read_messages', {
            **args, 'since': '2026-10-13', 'until': '2026-10-13',
        })
        self.assertEqual([m['message_id'] for m in dated['messages']], ['29:0', '30:0'])
        chats = run_query(self.reader, 'kakao_list_chats', {'query': '열린 모임'})
        self.assertIsNone(chats['chats'][0]['last_updated_at'])

    def test_room_names_share_resolution_and_filter_before_pagination(self):
        db=self.reader.db
        db.execute("UPDATE NTChatRoom SET chatName='  ',directChatMemberUserId=0,linkId=7 WHERE chatId=22")
        db.execute("INSERT INTO NTOpenLink VALUES(7,'열린 모임')")
        page=run_query(self.reader,'kakao_list_chats',{'query':'열린 모임','limit':1})
        self.assertEqual(page['chats'][0]['name_source'],'open_link')
        self.assertIsNone(page['next_offset'])
        for name,args in [('kakao_read_messages',{'room_id':'22:7'}),('kakao_search_messages',{'query':'other chat'})]:
            message=run_query(self.reader,name,args)['messages'][0]
            self.assertEqual(message['room_name'],'열린 모임')
            self.assertEqual(message['sender'],'이름 미확인 사용자 (3)')  # Never substitute another link's identity.
        db.execute("UPDATE NTChatRoom SET chatName='내 제목' WHERE chatId=22")
        self.assertEqual(run_query(self.reader,'kakao_list_chats',{'query':'내 제목'})['chats'][0]['name_source'],'chat_name')
    def test_group_members_and_corrupt_missing_metadata(self):
        db=self.reader.db
        db.execute('UPDATE NTChatRoom SET directChatMemberUserId=0,displayMemberIds=? WHERE chatId=22', (plistlib.dumps([2,3,2],fmt=plistlib.FMT_BINARY),))
        item=run_query(self.reader,'kakao_list_chats',{'query':'테스트 친구, 테스트 친구'})['chats'][0]
        self.assertEqual(item['room_id'],'22:0')
        self.assertEqual(item['name_source'],'display_members')
        for blob in [b'bad plist',plistlib.dumps({'unexpected':2}),plistlib.dumps([True,'2',-1])]:
            db.execute('UPDATE NTChatRoom SET displayMemberIds=? WHERE chatId=22',(blob,))
            item=run_query(self.reader,'kakao_list_chats',{'query':'이름 미확인'})['chats'][0]
            self.assertEqual(item['name'],'이름 미확인 대화 (22:0)')
            self.assertEqual(item['name_source'],'unavailable')
    def test_blank_names_fall_back_and_system_sender_is_distinct(self):
        db=self.reader.db
        db.execute("UPDATE NTUser SET displayName='  ',friendNickName='',nickName='별명' WHERE userId=3")
        result=run_query(self.reader,'kakao_read_messages',{'room_id':'22:0'})['messages'][0]
        self.assertEqual((result['sender'],result['room_name']),('별명','별명'))
        db.execute('UPDATE NTChatMessage SET authorId=0 WHERE chatId=22')
        self.assertEqual(run_query(self.reader,'kakao_read_messages',{'room_id':'22:0'})['messages'][0]['sender'],'시스템')
        db.execute('UPDATE NTChatMessage SET authorId=99 WHERE chatId=22')
        self.assertEqual(run_query(self.reader,'kakao_read_messages',{'room_id':'22:0'})['messages'][0]['sender'],'이름 미확인 사용자 (99)')
    def test_custom_folders_filter_chats_and_search_without_leaking_other_rooms(self):
        db=self.reader.db
        for fid,ids,kind,order in [('client',[22,22,999],0,2),('empty',[],0,1),('system',[22],1,0)]:
            db.execute('INSERT INTO NTChatFolder VALUES(?,?,?,?,?,?)',(fid,'동일 이름',plistlib.dumps(ids,fmt=plistlib.FMT_BINARY),order,kind,0))
        listed=run_query(self.reader,'kakao_list_folders',{})['folders']
        self.assertEqual([f['folder_id'] for f in listed],['empty','client'])
        self.assertEqual((listed[1]['chat_count'],listed[1]['cached_chat_count']),(2,1))
        chats=run_query(self.reader,'kakao_list_chats',{'folder_id':'client','limit':1})
        self.assertEqual([c['room_id'] for c in chats['chats']],['22:0'])
        self.assertIsNone(chats['next_offset'])
        self.assertEqual(run_query(self.reader,'kakao_list_chats',{'folder_id':'client','unread_only':True})['chats'],[])
        self.assertEqual(run_query(self.reader,'kakao_list_chats',{'folder_id':'empty'})['chats'],[])
        self.assertEqual(run_query(self.reader,'kakao_search_messages',{'folder_id':'client','query':'other'})['messages'][0]['room_id'],'22:0')
        for args in [{'folder_id':'empty','query':'other'}, {'folder_id':'client','query':'literal'},
                     {'folder_id':'client','query':'other','room_id':'9007199254740993:0'}]:
            self.assertEqual(run_query(self.reader,'kakao_search_messages',args)['messages'],[])
        for fid in ['missing','system',"' OR 1=1 --",None]:
            with self.assertRaises(ValueError):run_query(self.reader,'kakao_list_chats',{'folder_id':fid})
    def test_corrupt_folder_membership_fails_instead_of_searching_all_chats(self):
        db=self.reader.db
        db.execute("INSERT INTO NTChatFolder VALUES('bad','bad',NULL,0,0,0)")
        for blob in [b'corrupt',plistlib.dumps(['22']),plistlib.dumps([True]),plistlib.dumps({'ids':[22]})]:
            db.execute('UPDATE NTChatFolder SET chatIds=?',(blob,))
            with self.assertRaises(ValueError):run_query(self.reader,'kakao_search_messages',{'folder_id':'bad','query':'other'})
    def test_literal_search_and_sql_injection(self):
        for query,count in [('100%',1),('_',1),("' OR 1=1 --",0)]:
            result=run_query(self.reader,'kakao_search_messages',{'query':query})
            self.assertEqual(len(result['messages']),count)
    def test_missing_room_is_error_and_dates_are_kst(self):
        with self.assertRaises(ValueError): run_query(self.reader,'kakao_read_messages',{'room_id':'99:0'})
        conditions,values=date_conditions({'since':'2026-10-14','until':'2026-10-14'})
        self.assertEqual(values[1]-values[0],86400)
        with self.assertRaises(ValueError): date_conditions({'since':'2026-10-15','until':'2026-10-14'})
    def test_invalid_ids_limits_and_urls(self):
        for value in ['1:0 OR 1=1','-1:0','9223372036854775808:0']:
            with self.assertRaises(ValueError): pair(value)
        with self.assertRaises(ValueError):run_query(self.reader,'kakao_list_chats',{'limit':False})
        for url in ['http://kakaocdn.net/a','https://kakaocdn.net.evil.com/a','https://127.0.0.1/a',
                    'https://user:pass@kakaocdn.net/a','https://kakaocdn.net:444/a']:
            with self.assertRaises(ValueError):validate_media_url(url)
        validate_media_url('https://dn.talk.kakao.net/photo')
        with self.assertRaises(ValueError):MediaRedirect().redirect_request(None,None,302,'',{},'http://localhost/')
    def test_unnamed_video_is_readable_and_downloadable(self):
        self.reader.db.execute("UPDATE NTChatMessage SET type=3,attachment=? WHERE chatId=22", ('{"url":"https://talk.kakaocdn.net/fixture.mp4","d":5000}',))
        message=run_query(self.reader,'kakao_read_messages',{'room_id':'22:0'})['messages'][0]
        self.assertEqual(message['type'],'video')
        self.assertTrue(message['attachment']['download_available'])
        self.assertNotIn('https://',str(message))
        with patch('worker.save_attachment',return_value={'path':'/private/video.mp4'}) as save:
            get_attachment(self.reader,{'room_id':'22:0','message_id':'30:0'})
            save.assert_called_once_with('https://talk.kakaocdn.net/fixture.mp4',None,photo=False,video=True)
        self.assertFalse(downloadable('3',{}))
        self.assertFalse(downloadable('20',{'url':'https://talk.kakaocdn.net/a'}))

    def test_video_download_extension_permissions_and_expired_response(self):
        for mime in ['video/mp4','application/octet-stream','text/html']:
            response=io.BytesIO(b'video fixture')
            response.headers=Message()
            response.headers['Content-Type']=mime
            opener=MagicMock()
            opener.open.return_value=response
            with tempfile.TemporaryDirectory() as temp, patch('worker.Path.home',return_value=Path(temp)), patch('worker.urllib.request.build_opener',return_value=opener):
                if mime=='text/html':
                    with self.assertRaisesRegex(ValueError,'expired'):
                        save_attachment('https://talk.kakaocdn.net/fixture.mp4',video=True)
                    self.assertEqual(list(Path(temp).rglob('attachment-*')),[])
                else:
                    result=save_attachment('https://talk.kakaocdn.net/fixture.mp4?private=secret',video=True)
                    path=Path(result['path'])
                    self.assertEqual(path.suffix,'.mp4')
                    self.assertEqual(path.read_bytes(),b'video fixture')
                    self.assertEqual(path.stat().st_mode & 0o777,0o600)
                    self.assertNotIn('secret',str(result))

    def test_file_download_preserves_bytes_and_contains_filename(self):
        content=b'%PDF-1.4\nfixture'
        response=io.BytesIO(content)
        response.headers=Message()
        response.headers['Content-Type']='application/pdf'
        opener=MagicMock()
        opener.open.return_value=response
        with tempfile.TemporaryDirectory() as temp, patch('worker.Path.home',return_value=Path(temp)), patch('worker.urllib.request.build_opener',return_value=opener):
            result=save_attachment('https://dn.talk.kakao.net/file','../../fixture.pdf')
            path=Path(result['path'])
            self.assertEqual(path.read_bytes(),content)
            self.assertTrue(path.name.endswith('-fixture.pdf'))
            self.assertEqual(path.stat().st_mode & 0o777,0o600)
            self.assertTrue(path.is_relative_to(Path(temp)/'.codex/plugins/data/kakaotalk/media'))
        self.assertTrue(downloadable('18',{'url':'https://dn.talk.kakao.net/f','name':'fixture.pdf'}))
        self.assertFalse(downloadable('1',{'url':'https://dn.talk.kakao.net/f','name':'link'}))


if __name__=='__main__': unittest.main()
