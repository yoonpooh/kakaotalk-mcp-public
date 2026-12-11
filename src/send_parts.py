"""Ordered parts of a direct attachment send and the cache evidence that confirms each one.

A part record is journaled before and after its submission:
  {'kind': 'file', 'index': 0, 'bytes': 177, 'sha256': '…', 'state': 'pending', 'message_id': None, 'evidence': None}
  {'kind': 'photos', 'indices': [1, 2], 'files': [{'bytes': 5120, 'sha256': '…'}, …], 'state': 'pending', …}
  {'kind': 'text', 'state': 'pending', 'message_id': None, 'evidence': None}
Two or more consecutive photos are pasted together and KakaoTalk sends them as one bundled photo message; any
other file, and a photo on its own, is pasted alone. KakaoTalk never bundles a file with a photo.
state moves pending → attempting → confirmed | failed | unknown. failed means the helper proved no submission
action happened for that part; unknown means an action may have happened without one matching cache item.

KakaoTalk 26.10.0 cache rows (own messages after the baseline logId):
  type 18  file     message=filename, attachment {name, size, cs=SHA-1 hex}
  type 2   photo    message='사진', attachment {s, mt, w, h}
  type 27  photos   message='사진 N장', attachment {sl, mtl, wl, hl} in paste order
  type 1   text     message=text
Each row expands into evidence items, one per sent file or text. A file or text part is confirmed by exactly one
matching item; a photos part only by exactly one type 27 row holding exactly its photos in paste order.
"""
import hashlib
import json
import struct
import unicodedata

MAX_ATTACHMENTS = 10
PHOTO_TYPES = {'png': ['image/png'], 'jpeg': ['image/jpg', 'image/jpeg'], 'gif': ['image/gif'], 'webp': ['image/webp']}


def attachment_paths(args):
    paths = args.get('attachment_paths')
    if paths is None:
        return []
    if not isinstance(paths, list) or not 1 <= len(paths) <= MAX_ATTACHMENTS:
        raise ValueError('attachment_paths_requires_1_to_10_paths')
    return paths


def plan_parts(snapshots, expectations, caption):
    """Files in order, each maximal run of two or more consecutive photos as one part, then the caption."""
    runs = []
    for index, expected in enumerate(expectations):
        if expected['photo'] and runs and expectations[runs[-1][-1]]['photo']:
            runs[-1].append(index)
        else:
            runs.append([index])
    parts = []
    for run in runs:
        state = {'state': 'pending', 'message_id': None, 'evidence': None}
        if len(run) == 1:
            parts.append({'kind': 'file', 'index': run[0], 'bytes': snapshots[run[0]]['bytes'], 'sha256': snapshots[run[0]]['sha256'], **state})
        else:
            parts.append({'kind': 'photos', 'indices': run,
                          'files': [{'bytes': snapshots[index]['bytes'], 'sha256': snapshots[index]['sha256']} for index in run], **state})
    if caption:
        parts.append({'kind': 'text', 'state': 'pending', 'message_id': None, 'evidence': None})
    return parts


def image_meta(header):
    """Format and pixel size from the first 64 KiB, or None when the bytes are not a known photo format."""
    if header.startswith(b'\x89PNG\r\n\x1a\n') and header[12:16] == b'IHDR':
        return 'png', struct.unpack('>II', header[16:24])
    if header[:6] in (b'GIF87a', b'GIF89a'):
        return 'gif', struct.unpack('<HH', header[6:10])
    if header[:4] == b'RIFF' and header[8:12] == b'WEBP':
        chunk = header[12:16]
        if chunk == b'VP8 ' and len(header) >= 30:
            width, height = struct.unpack('<HH', header[26:30])
            return 'webp', (width & 0x3fff, height & 0x3fff)
        if chunk == b'VP8L' and len(header) >= 25:
            bits = int.from_bytes(header[21:25], 'little')
            return 'webp', ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
        if chunk == b'VP8X' and len(header) >= 30:
            return 'webp', (int.from_bytes(header[24:27], 'little') + 1, int.from_bytes(header[27:30], 'little') + 1)
        return None
    if header.startswith(b'\xff\xd8'):
        offset = 2
        while offset + 9 <= len(header):
            if header[offset] != 0xff:
                return None
            marker = header[offset + 1]
            if marker in (0xd8, 0x01) or 0xd0 <= marker <= 0xd7:
                offset += 2
                continue
            length = struct.unpack('>H', header[offset + 2:offset + 4])[0]
            if marker in (0xc0, 0xc1, 0xc2, 0xc3, 0xc5, 0xc6, 0xc7, 0xc9, 0xca, 0xcb, 0xcd, 0xce, 0xcf):
                height, width = struct.unpack('>HH', header[offset + 5:offset + 9])
                return 'jpeg', (width, height)
            offset += 2 + length
    return None


def expectation(snapshot):
    """What the cache must show for one snapshot file, sent either as a file or as a photo."""
    digest = hashlib.sha1()
    with open(snapshot['path'], 'rb') as stream:
        header = stream.read(65536)
        digest.update(header)
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    meta = image_meta(header)
    photo = {'mt': PHOTO_TYPES[meta[0]], 'dims': sorted(meta[1])} if meta else None
    return {'kind': 'file', 'filename': unicodedata.normalize('NFC', snapshot['filename']),
            'bytes': snapshot['bytes'], 'sha1': digest.hexdigest(), 'photo': photo}


def number(value):
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def evidence_items(rows):
    items = []
    for row in rows:
        message_id = str(row['logId']) + ':' + str(row['msgId'])
        kind = str(row['type'])
        try:
            media = json.loads(row['attachment'] or '{}')
        except (TypeError, ValueError):
            media = {}
        if not isinstance(media, dict):
            media = {}
        if kind == '1':
            items.append({'message_id': message_id, 'kind': 'text', 'message': row['message']})
        elif kind == '18':
            items.append({'message_id': message_id, 'kind': 'file', 'name': media.get('name'),
                          'size': number(media.get('size')), 'cs': media.get('cs')})
        elif kind == '2':
            items.append({'message_id': message_id, 'kind': 'photo', 'size': number(media.get('s')),
                          'mt': media.get('mt'), 'w': number(media.get('w')), 'h': number(media.get('h'))})
        elif kind == '27':
            lists = [media.get(key) for key in ('sl', 'mtl', 'wl', 'hl')]
            if all(isinstance(value, list) for value in lists) and len({len(value) for value in lists}) == 1:
                for position, (size, mt, width, height) in enumerate(zip(*lists)):
                    items.append({'message_id': message_id, 'kind': 'photo', 'position': position,
                                  'size': number(size), 'mt': mt, 'w': number(width), 'h': number(height)})
            else:
                items.append({'message_id': message_id, 'kind': 'photo', 'unreadable': True})
        else:
            items.append({'message_id': message_id, 'kind': 'other'})
    return items


def matches(expected, item):
    if expected['kind'] == 'text':
        return item['kind'] == 'text' and item['message'] == expected['text']
    if item['kind'] == 'file':
        return (isinstance(item['name'], str) and unicodedata.normalize('NFC', item['name']) == expected['filename']
                and item['size'] == expected['bytes'] and isinstance(item['cs'], str) and item['cs'].lower() == expected['sha1'])
    photo = expected['photo']
    return (item['kind'] == 'photo' and photo is not None and not item.get('unreadable') and item['size'] == expected['bytes']
            and item['mt'] in photo['mt'] and None not in (item['w'], item['h']) and sorted((item['w'], item['h'])) == photo['dims'])


def part_indices(part):
    return part['indices'] if part['kind'] == 'photos' else [part['index']] if part['kind'] == 'file' else []


def part_expectation(part, expectations, text):
    if part['kind'] == 'photos':
        return {'kind': 'photos', 'photos': [expectations[index] for index in part['indices']]}
    return expectations[part['index']] if part['kind'] == 'file' else {'kind': 'text', 'text': text}


def match_bundle(photos, items):
    """Exactly one type 27 row with these photos at positions 0..N-1, and no other item matching any of them."""
    bundles = {}
    for item in items:
        if 'position' in item:
            bundles.setdefault(item['message_id'], []).append(item)
    found = [message_id for message_id, entries in bundles.items() if len(entries) == len(photos)
             and all(entry['position'] == position and matches(expected, entry) for position, (expected, entry) in enumerate(zip(photos, entries)))]
    if len(found) == 1:
        if any(item['message_id'] != found[0] and any(matches(expected, item) for expected in photos) for item in items):
            return {'state': 'unknown', 'note': 'multiple_matches'}
        return {'state': 'confirmed', 'message_id': found[0], 'evidence': 'photos'}
    if found:
        return {'state': 'unknown', 'note': 'multiple_matches'}
    # Every photo arrived but not as this bundle: the action may have sent them, so never resend; nor confirm,
    # because the one verified paste did not produce the bundle the request requires.
    if all(any(matches(expected, item) for item in items if 'position' not in item) for expected in photos):
        return {'state': 'unknown', 'note': 'photos_sent_separately'}
    return {'state': 'unknown', 'note': 'evidence_mismatch' if items else 'not_observed'}


def match_part(expected, rows):
    """Classify one part against own rows sent after its watermark. Only a single matching item confirms it."""
    items = evidence_items(rows)
    if expected['kind'] == 'photos':
        return match_bundle(expected['photos'], items)
    found = [item for item in items if matches(expected, item)]
    if len(found) == 1:
        return {'state': 'confirmed', 'message_id': found[0]['message_id'], 'evidence': found[0]['kind'],
                **({'position': found[0]['position']} if 'position' in found[0] else {})}
    if len(found) > 1:
        return {'state': 'unknown', 'note': 'multiple_matches'}
    return {'state': 'unknown', 'note': 'evidence_mismatch' if items else 'not_observed'}
