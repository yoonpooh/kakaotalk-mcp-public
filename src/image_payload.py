"""Common bounded image payload for remote MCP clients; never returns file paths."""
import base64, hashlib
MAX_IMAGE_BYTES = 7 * 1024 * 1024
class TooLarge(ValueError): pass

def image_payload(data, room_id, message_id, attachment_id):
    if len(data) > MAX_IMAGE_BYTES: raise TooLarge('Image exceeds 7 MiB')
    mime = ('image/png' if data.startswith(b'\x89PNG\r\n\x1a\n') else
            'image/jpeg' if data.startswith(b'\xff\xd8\xff') else
            'image/gif' if data.startswith((b'GIF87a', b'GIF89a')) else
            'image/webp' if data[:4] == b'RIFF' and data[8:12] == b'WEBP' else None)
    if not mime: raise ValueError('Unsupported image type; use PNG, JPEG, GIF or WebP')
    return {'image': base64.b64encode(data).decode(), 'mime_type': mime,
            'room_id': room_id, 'message_id': message_id, 'attachment_id': attachment_id,
            'size_bytes': len(data), 'sha256': hashlib.sha256(data).hexdigest()}
