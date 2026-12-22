"""Read-only snapshots of the local KakaoTalk database. Keys never leave memory.

Derivation reference: silver-flight-group/kakaocli, commit
8b6ffcfdaebc592a735dc1a8bd5e50037e626406, KeyDerivation.swift.
No application launch, network calls, or writes to KakaoTalk's files.
"""
import base64
import ctypes as C
from datetime import datetime, timezone, timedelta
import errno
import hashlib
import json
import os
import plistlib
import re
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent / "bin"
LIBRARY = Path.home() / 'Library/Containers/com.kakao.KakaoTalkMac/Data/Library'
FRAMEWORK = '/Applications/KakaoTalk.app/Contents/Frameworks/SQLCipher.framework/SQLCipher'

_clonefile = getattr(C.CDLL(None, use_errno=True), 'clonefile', None)
if _clonefile is not None:
    _clonefile.argtypes = [C.c_char_p, C.c_char_p, C.c_int]
    _clonefile.restype = C.c_int


def derive(user_id, uuid):
    hashed = base64.b64encode(hashlib.sha1(uuid.encode()).digest()
                             + hashlib.sha256(uuid.encode()).digest()).decode()
    def stretch(password, salt):
        return hashlib.pbkdf2_hmac('sha256', password.encode(), salt.encode(),
                                   100000, 128).hex()
    name = stretch('.'.join(['.', 'F', str(user_id), 'A', 'F', uuid[::-1], '.', '|']),
                   hashed[::-1])[28:106]
    key = stretch('F'.join(['A', hashed, '|', 'F', uuid[:5], 'H',
                           str(user_id), '|', uuid[7:]])[::-1], uuid[int(len(uuid)*0.3):])
    return name, key


def identify():
    candidates, hashes = set(), set()
    for path in (LIBRARY / 'Preferences').glob('com.kakao.KakaoTalkMac*.plist'):
        with path.open('rb') as f:
            prefs = plistlib.load(f)
        candidates.update(int(x) for x in prefs.get('AlertKakaoIDsList', []) if str(x).isdigit())
        for field, value in prefs.items():
            if value and field.startswith(('DESIGNATEDFRIENDSREVISION:', 'DENYFILEEXTIONSIONREVISION:')):
                digest = field.split(':', 1)[1].lower()
                if re.fullmatch('[0-9a-f]{128}', digest) and digest != hashlib.sha512(b'0').hexdigest():
                    hashes.add(digest)
    raw = subprocess.check_output(['/usr/sbin/ioreg', '-rd1', '-c', 'IOPlatformExpertDevice'], text=True)
    match = re.search(r'"IOPlatformUUID" = "([^"]+)"', raw)
    if not match:
        raise RuntimeError('Device UUID unavailable')
    uuid = match.group(1)
    folder = LIBRARY / 'Application Support/com.kakao.KakaoTalkMac'
    for candidate in candidates:
        name, key = derive(candidate, uuid)
        if (folder / name).is_file():
            return folder / name, key
    for digest in sorted(hashes):
        print('Recovering local numeric account identifier (four workers, bounded search).', flush=True)
        result = subprocess.run([str(ROOT / 'recover_local_id'), '6000000000'],
                                input=bytes.fromhex(digest), capture_output=True, timeout=90)
        if result.returncode == 1:
            continue
        if result.returncode != 0 or not result.stdout.strip().isdigit():
            raise RuntimeError('Account identifier recovery failed')
        name, key = derive(int(result.stdout), uuid)
        if (folder / name).is_file():
            print('Account identifier validated against derived database filename.', flush=True)
            return folder / name, key
    raise RuntimeError('No account candidate matched the database filename')


def fingerprint(path):
    try:
        s = path.stat()
        return s.st_ino, s.st_size, s.st_mtime_ns
    except FileNotFoundError:
        return None


def _copy_snapshot_file(source, target):
    if _clonefile is not None:
        target.unlink(missing_ok=True)
        if _clonefile(os.fsencode(source), os.fsencode(target), 0) == 0:
            return
        error = C.get_errno()
        if error not in (errno.ENOTSUP, errno.EXDEV, errno.ENOSYS):
            raise OSError(error, os.strerror(error), source)
    shutil.copyfile(source, target)


def source_state(source):
    return [fingerprint(p) for p in (source, Path(str(source) + '-wal'))]


def snapshot(source, folder):
    # Check both files around each attempt because the app can write between clones.
    sources = [source, Path(str(source) + '-wal')]
    dest = folder / 'chat.db'
    for _ in range(3):
        before = source_state(source)
        if before[0] is None:
            raise FileNotFoundError('Local database is unavailable')
        for p, stat, suffix in zip(sources, before, ['', '-wal']):
            target = Path(str(dest) + suffix)
            if stat is not None:
                try:
                    _copy_snapshot_file(p, target)
                except FileNotFoundError:
                    break  # The WAL may disappear between stat and copy.
                target.chmod(0o600)
            elif target.exists():
                target.unlink()
        else:
            if before == source_state(source):
                return dest
    raise RuntimeError('Database changed during all snapshot attempts')


SNAPSHOT_PREFIX = 'kakaotalk-read-'
LEGACY_SNAPSHOT_AGE = 3600


def _pid_alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    return True


def sweep_snapshots(root):
    """Remove snapshot folders whose owning process is gone. Killed workers never run their cleanup."""
    now = time.time()
    for folder in Path(root).glob(SNAPSHOT_PREFIX + '*'):
        if not folder.is_dir() or folder.is_symlink():
            continue
        owner = re.fullmatch(re.escape(SNAPSHOT_PREFIX) + r'(\d+)-.+', folder.name)
        try:
            if owner:
                stale = int(owner.group(1)) != os.getpid() and not _pid_alive(int(owner.group(1)))
            else:
                # Older workers made one short-lived folder per call without an owner in the name.
                stale = now - folder.stat().st_mtime > LEGACY_SNAPSHOT_AGE
        except (OSError, ValueError):
            continue
        if stale:
            shutil.rmtree(folder, ignore_errors=True)


class SnapshotCache:
    """One private snapshot and open Reader per process, replaced only when the source files change.

    Opening the encrypted database derives the key with PBKDF2, which dominated CPU when every call reopened it.
    """

    def __init__(self, root=None):
        self.root = Path(root or tempfile.gettempdir())
        self.swept = False
        self.current = None

    def reader(self, source, key):
        state = source_state(source)
        if self.current is not None and self.current[:3] == (source, key, state):
            return self.current[4]
        self.close()
        if not self.swept:
            sweep_snapshots(self.root)
            self.swept = True
        folder = Path(tempfile.mkdtemp(prefix=f'{SNAPSHOT_PREFIX}{os.getpid()}-', dir=self.root))
        try:
            # State read before the snapshot is never newer than the copy, so a change forces a refresh.
            reader = Reader(snapshot(source, folder), key)
        except BaseException:
            shutil.rmtree(folder, ignore_errors=True)
            raise
        self.current = (source, key, state, folder, reader)
        return reader

    def close(self):
        current, self.current = self.current, None
        if current is not None:
            try:
                current[4].close()
            finally:
                shutil.rmtree(current[3], ignore_errors=True)


class Reader:
    def __init__(self, path, key):
        self.lib = C.CDLL(FRAMEWORK)
        self.db = C.c_void_p()
        self.callback_type = C.CFUNCTYPE(C.c_int, C.c_void_p, C.c_int,
                                        C.POINTER(C.c_char_p), C.POINTER(C.c_char_p))
        signatures = {
            'sqlite3_open_v2': ([C.c_char_p, C.POINTER(C.c_void_p), C.c_int, C.c_char_p], C.c_int),
            'sqlite3_key': ([C.c_void_p, C.c_void_p, C.c_int], C.c_int),
            'sqlite3_exec': ([C.c_void_p, C.c_char_p, self.callback_type, C.c_void_p, C.POINTER(C.c_char_p)], C.c_int),
            'sqlite3_db_readonly': ([C.c_void_p, C.c_char_p], C.c_int),
            'sqlite3_free': ([C.c_void_p], None),
            'sqlite3_close': ([C.c_void_p], C.c_int),
            'sqlite3_prepare_v2': ([C.c_void_p, C.c_char_p, C.c_int, C.POINTER(C.c_void_p), C.c_void_p], C.c_int),
            'sqlite3_bind_text': ([C.c_void_p, C.c_int, C.c_char_p, C.c_int, C.c_void_p], C.c_int),
            'sqlite3_bind_int64': ([C.c_void_p, C.c_int, C.c_int64], C.c_int),
            'sqlite3_step': ([C.c_void_p], C.c_int),
            'sqlite3_finalize': ([C.c_void_p], C.c_int),
            'sqlite3_column_count': ([C.c_void_p], C.c_int),
            'sqlite3_column_name': ([C.c_void_p, C.c_int], C.c_char_p),
            'sqlite3_column_text': ([C.c_void_p, C.c_int], C.c_void_p),
            'sqlite3_column_bytes': ([C.c_void_p, C.c_int], C.c_int),
        }
        for name, (args, result) in signatures.items():
            fn = getattr(self.lib, name)
            fn.argtypes, fn.restype = args, result
        if self.lib.sqlite3_open_v2(str(path).encode(), C.byref(self.db), 1, None):
            self.close()
            raise RuntimeError('Read-only database open failed')
        try:
            encoded = key.encode()
            if self.lib.sqlite3_key(self.db, encoded, len(encoded)):
                raise RuntimeError('Database key initialization failed')
            if self.lib.sqlite3_db_readonly(self.db, b'main') != 1:
                raise RuntimeError('Database must be opened read-only')
            self.query('PRAGMA query_only=ON')
            self.query('SELECT count(*) FROM sqlite_master')
        except BaseException:
            self.close()
            raise

    def query(self, sql, values=()):
        statement = C.c_void_p()
        result = self.lib.sqlite3_prepare_v2(self.db, sql.encode(), -1, C.byref(statement), None)
        if result:
            if statement:
                self.lib.sqlite3_finalize(statement)
            raise RuntimeError('SQLite prepare failed, code ' + str(result))
        try:
            for index, value in enumerate(values, 1):
                if isinstance(value, int):
                    result = self.lib.sqlite3_bind_int64(statement, index, value)
                elif isinstance(value, str):
                    encoded = value.encode()
                    result = self.lib.sqlite3_bind_text(statement, index, encoded, len(encoded), C.c_void_p(-1))
                else:
                    raise ValueError('Unsupported query parameter')
                if result:
                    raise RuntimeError('SQLite bind failed, code ' + str(result))
            names = [self.lib.sqlite3_column_name(statement, i).decode()
                     for i in range(self.lib.sqlite3_column_count(statement))]
            rows = []
            while True:
                result = self.lib.sqlite3_step(statement)
                if result == 101:
                    return rows
                if result != 100:
                    raise RuntimeError('SQLite read failed, code ' + str(result))
                fields = []
                for i in range(len(names)):
                    value = self.lib.sqlite3_column_text(statement, i)
                    size = self.lib.sqlite3_column_bytes(statement, i)
                    fields.append(C.string_at(value, size).decode() if value is not None else None)
                rows.append(dict(zip(names, fields)))
        finally:
            self.lib.sqlite3_finalize(statement)

    def close(self):
        if self.db:
            self.lib.sqlite3_close(self.db)
            self.db = C.c_void_p()

