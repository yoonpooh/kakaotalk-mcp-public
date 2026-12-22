"""Private stdio worker: cached reads, downloads and local outgoing plans."""
import atexit
import contextlib
from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
import plistlib
from pathlib import Path
import re
import sys
import tempfile
import urllib.parse
import urllib.request

from image_payload import image_payload, MAX_IMAGE_BYTES, TooLarge
from database import LIBRARY, SnapshotCache, identify

KST = timezone(timedelta(hours=9))
SCOPE = 'Only messages cached on this Mac. Unsynced or older history may be missing.'
USER_NAME = "COALESCE(NULLIF(TRIM(u.displayName),''),NULLIF(TRIM(u.friendNickName),''),NULLIF(TRIM(u.nickName),''))"
JOIN = 'FROM NTChatRoom r LEFT JOIN NTUser u ON u.userId=r.directChatMemberUserId AND u.linkId=r.linkId LEFT JOIN NTOpenLink o ON o.linkId=r.linkId AND r.linkId<>0'
identity = None
identity_hashes = None
snapshots = SnapshotCache()
atexit.register(snapshots.close)


class RoomNotFound(ValueError):
    pass


def active_hashes():
    import plistlib
    values = set()
    for path in (LIBRARY/'Preferences').glob('com.kakao.KakaoTalkMac*.plist'):
        with path.open('rb') as f:
            prefs = plistlib.load(f)
        values.update(k for k, v in prefs.items() if v and k.startswith(('DESIGNATEDFRIENDSREVISION:', 'DENYFILEEXTIONSIONREVISION:')))
    return values


def connection():
    global identity, identity_hashes
    current = active_hashes()
    if not current:
        raise ValueError('Local account is unavailable. Sign in through KakaoTalk yourself first.')
    if identity is None or current != identity_hashes:
        identity = None
        with contextlib.redirect_stdout(sys.stderr):
            identity = identify()
        identity_hashes = current
    return identity


def pair(value):
    if not isinstance(value, str) or not re.fullmatch(r'\d{1,19}:\d{1,19}', value):
        raise ValueError('Use the ID returned by the list/read tool.')
    numbers = tuple(map(int, value.split(':')))
    if any(x > 9223372036854775807 for x in numbers):
        raise ValueError('ID is out of range')
    return numbers


def read_room_pair(value):
    if isinstance(value, str) and re.fullmatch(r'-[1-9][0-9]{0,18}:(0|[1-9][0-9]{0,18})', value):
        chat_id, link_id = map(int, value.split(':'))
        if chat_id < -(2**63) or link_id >= 2**63:
            raise ValueError('ID is out of range')
        return chat_id, link_id
    return pair(value)


def timestamp(value):
    seconds = float(value) if value else 0
    return datetime.fromtimestamp(seconds, KST).isoformat() if seconds > 0 else None


def pagination(args):
    limit, offset = args.get('limit', 50), args.get('offset', 0)
    if type(limit) is not int or not 1 <= limit <= 200 or type(offset) is not int or not 0 <= offset <= 1000000:
        raise ValueError('Invalid pagination')
    return limit, offset


def text_query(args, required=False):
    value = args.get('query')
    if value is None and not required:
        return None
    if not isinstance(value, str) or not value.strip() or len(value)>200 or '\x00' in value:
        raise ValueError('query must contain 1–200 characters')
    return value


def date_conditions(args):
    conditions, values = [], []
    days = {}
    for key, operator in [('since', '>='), ('until', '<')]:
        if key not in args:
            continue
        if not isinstance(args[key], str) or not re.fullmatch(r'\d{4}-\d{2}-\d{2}', args[key]):
            raise ValueError('Dates must be YYYY-MM-DD in Asia/Seoul')
        day = datetime.strptime(args[key], '%Y-%m-%d').replace(tzinfo=KST)
        days[key] = day
        conditions.append('m.sentAt '+operator+' ?')
        values.append(int((day + timedelta(days=1) if key=='until' else day).timestamp()))
    if 'since' in days and 'until' in days and days['since']>days['until']:
        raise ValueError('since must not be after until')
    return conditions, values


def folders(reader):
    rows = reader.query("SELECT folderId,name,sortOrder,hidden,hex(chatIds) AS ids FROM NTChatFolder WHERE type=0 ORDER BY sortOrder,folderId")
    for row in rows:
        try:
            ids = plistlib.loads(bytes.fromhex(row['ids'])) if row['ids'] else []
            if not isinstance(ids,list) or any(type(i) is not int or not 0 < i <= 9223372036854775807 for i in ids):
                raise ValueError('Invalid chat IDs')
        except (ValueError, TypeError, OverflowError, plistlib.InvalidFileException) as error:
            raise ValueError('Cached folder membership could not be decoded') from error
        row['chat_ids'] = list(dict.fromkeys(ids))
    return rows


def folder_condition(reader, args):
    folder_id = args.get('folder_id')
    if not isinstance(folder_id,str) or not folder_id or len(folder_id)>200 or '\x00' in folder_id:
        raise ValueError('Use a folder_id returned by kakao_list_folders')
    matches = [f for f in folders(reader) if f['folderId']==folder_id]
    if len(matches)!=1:
        raise ValueError('Custom folder not found in the local cache')
    ids = matches[0]['chat_ids']
    # Validated integers avoid SQLite's bound-parameter limit for large folders.
    return 'r.chatId IN ('+','.join(str(i) for i in ids)+')' if ids else '0'


def room_rows(reader, where='', values=(), limit=None, offset=0):
    page = ' LIMIT ? OFFSET ?' if limit is not None else ''
    values = [*values, limit, offset] if limit is not None else values
    rows = reader.query(f'''SELECT r.type,r.chatId,r.linkId,r.countOfNewMessage,r.lastSeenLogId,
        r.lastUpdatedAt,r.activeMembersCount,r.chatName,o.linkName,{USER_NAME} AS direct_name,r.directChatMemberUserId AS direct_member,
        hex(r.displayMemberIds) AS member_ids {JOIN} {where}
        ORDER BY r.lastUpdatedAt DESC,r.chatId DESC,r.linkId DESC{page}''', values)
    for row in rows:
        if row['type'] == '5':
            row['display_name'], row['name_source'] = '나와의 채팅', 'self_chat'
            continue
        for field, source in [('chatName','chat_name'),('linkName','open_link'),('direct_name','direct_user')]:
            if row[field] and row[field].strip():
                row['display_name'], row['name_source'] = row[field].strip(), source
                break
        else:
            try:
                ids = plistlib.loads(bytes.fromhex(row['member_ids'] or ''))
            except (ValueError, TypeError, OverflowError, plistlib.InvalidFileException):
                ids = []
            # shortcut: only cached display members are used; sync is never triggered to fill gaps.
            ids = list(dict.fromkeys(i for i in ids if type(i) is int and 0 < i <= 9223372036854775807)) if isinstance(ids,list) else []
            names = []
            for member_id in ids:
                users = reader.query(f'SELECT {USER_NAME} AS name FROM NTUser u WHERE u.userId=? AND u.linkId=?', (member_id,int(row['linkId'])))
                if users and users[0]['name']:
                    names.append(users[0]['name'])
            row['display_name'] = ', '.join(names) if names else '이름 미확인 대화 ('+row['chatId']+':'+row['linkId']+')'
            row['name_source'] = 'display_members' if names else 'unavailable'
    return rows


def get_room(reader, room_id, *, parse_id=pair):
    rows = room_rows(reader, 'WHERE r.chatId=? AND r.linkId=?', parse_id(room_id))
    if len(rows)!=1:
        raise RoomNotFound('Room not found or ambiguous in the local cache')
    return rows[0]


def attachment(raw):
    try:
        value = json.loads(raw or '{}')
        return value if isinstance(value, dict) else {}
    except (ValueError, TypeError):
        return {}


def media_name(media):
    return next((media[k] for k in ['name','fileName','filename'] if isinstance(media.get(k),str) and media[k]),None)


def downloadable(kind,media):
    return bool(isinstance(media.get('url'),str) and media['url'] and
                (str(kind) in ['2','3'] or (str(kind) not in ['1','20'] and media_name(media))))


def event_batch_context(kind, raw):
    # Unknown nonempty metadata may contain mentions or attachments; retain its message.
    try:
        metadata = json.loads(raw) if raw else {}
    except (ValueError, TypeError):
        metadata = None
    return {'plain_text': str(kind) == '1' and isinstance(metadata, dict) and not metadata}


def run_query(reader, name, args):
    if name == 'kakao_poll_events':
        profile = run_query(reader, 'kakao_status', {})['account']
        maximum = reader.query('SELECT COALESCE(MAX(logId),0) AS id FROM NTChatMessage')[0]['id']
        cursor = args.get('cursor')
        if cursor is None:
            return {'account_id': profile['userId'], 'cursor': maximum, 'messages': []}
        if not isinstance(cursor,str) or not cursor.isdigit() or int(cursor)>9223372036854775807:
            raise ValueError('Invalid event cursor')
        rows = reader.query('SELECT chatId,logId,msgId,authorId,sentAt,type,message,attachment FROM NTChatMessage WHERE logId>? ORDER BY logId,msgId LIMIT 200', (int(cursor),))
        messages=[]
        for row in rows:
            rooms=room_rows(reader,'WHERE r.chatId=?',(int(row['chatId']),))
            if len(rooms)!=1:
                continue
            room=rooms[0]
            messages.append({'message_id':row['logId']+':'+row['msgId'], 'room_id':row['chatId']+':'+room['linkId'],
                'room_name':room['display_name'],'sender_id':row['authorId'],'sent_at':timestamp(row['sentAt']),
                'text':(row['message'] or '')[:2000], 'type_code':int(row['type']),
                'batch_context': event_batch_context(row['type'], row['attachment'])})
        return {'account_id':profile['userId'],'cursor':rows[-1]['logId'] if rows else cursor,'messages':messages,'has_more':len(rows)==200}
    if name == 'kakao_list_folders':
        cached = {int(r['chatId']) for r in reader.query('SELECT chatId FROM NTChatRoom')}
        return {'folders': [{'folder_id': f['folderId'], 'name': f['name'],
                'sort_order': int(f['sortOrder']), 'hidden': f['hidden']=='1',
                'chat_count': len(f['chat_ids']), 'cached_chat_count': sum(i in cached for i in f['chat_ids'])}
                for f in folders(reader)], 'scope': 'Custom chat folders only; built-in tabs are excluded.', 'cache_scope': SCOPE}
    if name == 'kakao_status':
        profile = reader.query('''SELECT c.userId, COALESCE(u.displayName,u.nickName) AS name
            FROM NTChatContext c LEFT JOIN NTUser u ON c.userId=u.userId AND u.linkId=0 LIMIT 1''')
        if not profile:
            raise ValueError('Account is missing from the local cache')
        return {'account': profile[0], 'available': True, 'read_only': True, 'cache_scope': SCOPE}
    if name == 'kakao_list_chats':
        limit, offset = pagination(args)
        conditions, values = [], []
        query = text_query(args)
        if 'folder_id' in args:
            conditions.append(folder_condition(reader, args))
        if args.get('unread_only'):
            conditions.append('r.countOfNewMessage>0')
        where = 'WHERE '+' AND '.join(conditions) if conditions else ''
        if query:
            rows = room_rows(reader, where, values)
            rows = [r for r in rows if query.casefold() in r['display_name'].casefold()]
            rows = rows[offset:offset+limit+1]
        else:
            rows = room_rows(reader, where, values, limit=limit+1, offset=offset)
        items = [{'room_id': r['chatId']+':'+r['linkId'], 'name': r['display_name'], 'name_source': r['name_source'],
                  'unread_count': int(r['countOfNewMessage']), 'member_count': int(r['activeMembersCount']),
                  'last_updated_at': timestamp(r['lastUpdatedAt'])} for r in rows[:limit]]
        return {'chats': items, 'next_offset': offset+limit if len(rows)>limit else None, 'cache_scope': SCOPE}
    if name not in ['kakao_read_messages','kakao_search_messages','kakao_get_message']:
        raise ValueError('Unknown read operation')
    limit, offset = pagination(args)
    conditions, values = date_conditions(args)
    if 'folder_id' in args:
        conditions.append(folder_condition(reader, args))
    room = None
    if args.get('room_id'):
        parse_id = read_room_pair if name == 'kakao_read_messages' else pair
        room = get_room(reader, args['room_id'], parse_id=parse_id)
        conditions.append('m.chatId=? AND r.linkId=?')
        values.extend((int(room['chatId']), int(room['linkId'])))
    elif name == 'kakao_read_messages':
        raise ValueError('room_id is required')
    if name == 'kakao_search_messages':
        conditions.append('instr(lower(m.message),lower(?))>0')
        values.append(text_query(args, required=True))
    if args.get('unread_only'):
        conditions.append('m.logId>r.lastSeenLogId AND m.authorId<>(SELECT userId FROM NTChatContext LIMIT 1)')
    if name == 'kakao_get_message':
        log_id, msg_id = pair(args['message_id'])
        conditions.append('m.logId=? AND m.msgId=?')
        values.extend([log_id, msg_id])
    where = 'WHERE '+' AND '.join(conditions) if conditions else ''
    rows = reader.query(f'''SELECT m.chatId,m.logId,m.msgId,m.authorId,m.type,m.message,m.sentAt,m.attachment,
        r.linkId,r.lastSeenLogId,
        {USER_NAME.replace('u.', 'sender.')} AS sender_name,
        (m.authorId=(SELECT userId FROM NTChatContext LIMIT 1)) AS from_me
        FROM NTChatMessage m JOIN NTChatRoom r ON m.chatId=r.chatId
        LEFT JOIN NTUser sender ON sender.userId=m.authorId AND sender.linkId=r.linkId
        {where} ORDER BY m.sentAt DESC,m.logId DESC,m.msgId DESC,r.linkId DESC LIMIT ? OFFSET ?''',values+[limit+1,offset])
    items=[]
    rooms = {args['room_id']: room} if room else {}
    for row in rows[:limit]:
        room_id = row['chatId']+':'+row['linkId']
        if room_id not in rooms:
            rooms[room_id] = get_room(reader, room_id)
        media = attachment(row['attachment'])
        kind = {'1':'text','2':'photo','3':'video','20':'emoticon'}.get(row['type'],'other')
        if kind=='other' and downloadable(row['type'],media):
            kind='file'
        items.append({'message_id': row['logId']+':'+row['msgId'],
                      'room_id': room_id, 'room_name': rooms[room_id]['display_name'],
                      'room_name_source': rooms[room_id]['name_source'],
                      'sender': '시스템' if row['authorId']=='0' else '나' if row['from_me']=='1' else row['sender_name'] or '이름 미확인 사용자 ('+row['authorId']+')',
                      'sender_id': row['authorId'], 'sent_at': timestamp(row['sentAt']),
                      'is_from_me': row['from_me']=='1', 'type': kind, 'type_code': int(row['type']), 'text': row['message'] or '',
                      'newer_than_last_seen': int(row['logId'])>int(row['lastSeenLogId']),
                      'attachment': {'name': media_name(media), 'alt': media.get('alt'),
                                     'download_available': downloadable(row['type'],media)}})
    result={'messages':items, 'next_offset': offset+limit if len(rows)>limit else None,
            'order':'newest_first','cache_scope':SCOPE}
    if room:
        result['unread_count']=int(room['countOfNewMessage'])
    return result


def validate_media_url(url):
    p=urllib.parse.urlparse(url or '')
    host=p.hostname or ''
    if p.scheme!='https' or p.username or p.password or p.port not in (None,443) or not any(
            host==d or host.endswith('.'+d) for d in ['kakaocdn.net','kakao.net']):
        raise ValueError('Attachment URL is not a supported Kakao media CDN')


class MediaRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        validate_media_url(newurl)
        return super().redirect_request(req,fp,code,msg,headers,newurl)


def save_attachment(url, original_name=None, photo=False, video=False, max_bytes=100*1024*1024):
    validate_media_url(url)
    opener=urllib.request.build_opener(MediaRedirect())
    folder=Path.home()/'.codex/plugins/data/kakaotalk/media'
    folder.mkdir(parents=True,exist_ok=True,mode=0o700)
    folder.chmod(0o700)
    dest=None
    try:
        with opener.open(url,timeout=20) as response:
            mime=response.headers.get_content_type()
            extensions={'image/jpeg':'.jpg','image/png':'.png','image/gif':'.gif','image/webp':'.webp'}
            if photo and mime not in extensions:
                raise ValueError('Photo format unsupported or the attachment has expired')
            if video and mime not in ('video/mp4','video/quicktime','video/webm','application/octet-stream'):
                raise ValueError('Video format unsupported or the attachment has expired')
            if video and not original_name:
                extension=Path(urllib.parse.urlparse(url).path).suffix.lower()
                original_name='video'+(extension if extension in ('.mp4','.mov','.webm','.m4v') else {'video/quicktime':'.mov','video/webm':'.webm'}.get(mime,'.mp4'))
            name=re.split(r'[/\\]',original_name or 'attachment')[-1]
            name=re.sub(r'[\x00-\x1f\x7f]', '_', name).strip('. ')[:160] or 'attachment'
            suffix=extensions[mime] if photo else '-'+name
            size=0
            digest=hashlib.sha256()
            with tempfile.NamedTemporaryFile(prefix='attachment-',suffix=suffix,dir=folder,delete=False) as f:
                dest=Path(f.name)
                while True:
                    chunk=response.read(1024*1024)
                    if not chunk:break
                    size+=len(chunk)
                    if size>max_bytes:
                        raise TooLarge('Attachment exceeds the requested size limit')
                    f.write(chunk)
                    digest.update(chunk)
        return {'path':str(dest),'filename':name,'mime_type':mime,'bytes':size,'sha256':digest.hexdigest()}
    except BaseException:
        if dest is not None:dest.unlink(missing_ok=True)
        raise


def selected_attachment(reader,args):
    room=get_room(reader,args['room_id'])
    log_id,msg_id=pair(args['message_id'])
    rows=reader.query('SELECT type,attachment FROM NTChatMessage WHERE chatId=? AND logId=? AND msgId=?',
                      (int(room['chatId']),log_id,msg_id))
    if len(rows)!=1:
        raise ValueError('Selected message is not cached')
    media=attachment(rows[0]['attachment'])
    if not downloadable(rows[0]['type'],media):
        raise ValueError('This message has no supported photo, video or file download')
    if args.get('attachment_id', '0') != '0':
        raise ValueError('Attachment not found')
    return rows[0]['type'], media


def list_attachments(reader,args):
    # Single downloadable attachment supported by the existing Kakao cache reader.
    result=run_query(reader,'kakao_get_message',{**args,'limit':1})
    if not result['messages']: raise ValueError('Selected message is not cached')
    message=result['messages'][0]
    media=message['attachment']
    return {'room_id':args['room_id'],'message_id':args['message_id'],'attachments':
        [{'attachment_id':'0','name':media['name'],'mime_type':None,'size_bytes':None,
          'kind':message['type'],'available':True}] if media['download_available'] else []}


def get_attachment(reader,args):
    kind,media=selected_attachment(reader,args)
    result=save_attachment(media['url'],media_name(media),photo=kind=='2',video=kind=='3')
    return {**result,'room_id':args['room_id'],'message_id':args['message_id']}


def read_image(reader,args):
    kind,media=selected_attachment(reader,args)
    if kind != '2': raise ValueError('Selected attachment is not a supported image')
    result=save_attachment(media['url'],media_name(media),photo=True,max_bytes=MAX_IMAGE_BYTES)
    path=Path(result['path'])
    try:
        return image_payload(path.read_bytes(),args['room_id'],args['message_id'],args['attachment_id'])
    finally:
        path.unlink(missing_ok=True)


def execute(name,args):
    source,key=connection()
    reader=snapshots.reader(source,key)
    try:
        if name == 'kakao_send_message':
            from native_send import send
            return send(reader, args)
        if name in ('kakao_prepare_send', 'kakao_begin_send', 'kakao_check_send', 'kakao_record_send', 'kakao_reconcile_send'):
            from outgoing import execute as outgoing
            return outgoing(reader, name, args)
        if name=='kakao_list_attachments': return list_attachments(reader,args)
        if name=='kakao_read_image': return read_image(reader,args)
        return get_attachment(reader,args) if name=='kakao_get_attachment' else run_query(reader,name,args)
    except (RuntimeError, OSError):
        # A failed read may mean the private copy itself broke, so the next call starts from a fresh one.
        snapshots.close()
        raise


def main():
    for line in sys.stdin:
        request={}
        try:
            request=json.loads(line)
            if not isinstance(request,dict) or not isinstance(request.get('args',{}),dict):
                raise ValueError('Invalid request')
            result=execute(request['name'],request.get('args',{}))
            response={'id':request.get('id'),'result':result}
        except Exception as error:
            # Never expose database keys, private attachment URLs, or raw subprocess output.
            message=str(error) if isinstance(error,(ValueError,RuntimeError)) else type(error).__name__+': local read unavailable'
            response={'id':request.get('id') if isinstance(request,dict) else None,'error':message}
            if isinstance(error,TooLarge): response['code']='too_large'
        print(json.dumps(response,ensure_ascii=False),flush=True)


if __name__=='__main__':
    sys.modules['worker'] = sys.modules[__name__]
    main()
