"""Bounded attachment validation and private immutable-by-convention snapshots."""
import hashlib
import os
from pathlib import Path
import stat
import secrets

LIMIT = 100 * 1024 * 1024


def file_info(value, kind):
    if not isinstance(value, str) or not Path(value).is_absolute():
        raise ValueError('attachment_requires_absolute_local_path')
    path = Path(value).resolve(strict=True)
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as stream:
        before = os.fstat(stream.fileno())
        if not stat.S_ISREG(before.st_mode) or not 0 < before.st_size <= LIMIT:
            raise ValueError('attachment_must_be_regular_nonempty_at_most_100MiB')
        header = stream.read(16)
        photo = (header.startswith(b'\x89PNG\r\n\x1a\n') or header.startswith(b'\xff\xd8\xff') or
                 header[:6] in (b'GIF87a', b'GIF89a') or (header[:4] == b'RIFF' and header[8:12] == b'WEBP'))
        if kind == 'photo' and not photo:
            raise ValueError('unsupported_photo_signature_use_explicit_file_request')
        digest = hashlib.sha256(header)
        size = len(header)
        while True:
            chunk = stream.read(1024 * 1024)
            if not chunk:
                break
            size += len(chunk)
            if size > LIMIT:
                raise ValueError('attachment_exceeds_100MiB')
            digest.update(chunk)
        after = os.fstat(stream.fileno())
    if (before.st_size, before.st_mtime_ns, before.st_ino) != (after.st_size, after.st_mtime_ns, after.st_ino):
        raise ValueError('attachment_changed_during_validation')
    return {'path': str(path), 'filename': path.name, 'bytes': size, 'sha256': digest.hexdigest()}


def snapshot_file(value, kind, root):
    info = file_info(value, kind)
    if root.is_symlink():
        raise ValueError('unsafe_attachment_directory')
    directory = root.resolve() / 'attachments' / info['sha256']
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    if directory.is_symlink() or directory.parent.is_symlink():
        raise ValueError('unsafe_attachment_directory')
    filename = info['filename']
    if not filename or len(filename.encode()) > 240:
        raise ValueError('attachment_filename_too_long')
    target = directory / filename
    temporary = directory / ('.partial-' + secrets.token_hex(16))
    fd = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o400)
    try:
        with os.fdopen(fd, 'wb') as output:
            source_fd = os.open(Path(value).resolve(strict=True), os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
            with os.fdopen(source_fd, 'rb') as source:
                if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
                    raise ValueError('attachment_source_changed_type')
                size = 0
                while True:
                    chunk = source.read(1024 * 1024)
                    if not chunk:
                        break
                    size += len(chunk)
                    if size > LIMIT:
                        raise ValueError('attachment_changed_during_snapshot')
                    output.write(chunk)
                output.flush()
                os.fsync(output.fileno())
        checked = file_info(str(temporary), kind)
        if checked['sha256'] != info['sha256'] or checked['bytes'] != info['bytes']:
            raise ValueError('attachment_changed_during_snapshot')
        try:
            os.link(temporary, target)
        except FileExistsError:
            if target.is_symlink():
                raise ValueError('unsafe_attachment_snapshot')
            checked = file_info(str(target), kind)
            if checked['sha256'] != info['sha256'] or checked['bytes'] != info['bytes']:
                raise ValueError('attachment_snapshot_conflict')
        return {**info, 'path': str(target)}
    finally:
        temporary.unlink(missing_ok=True)
