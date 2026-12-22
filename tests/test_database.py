import hashlib
import ctypes as C
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
import os
import time
from database import FRAMEWORK, ROOT, Reader, SnapshotCache, snapshot, sweep_snapshots


class ProbeTests(unittest.TestCase):
    def test_numeric_id_recovery_and_not_found(self):
        for value, bound in [(0, 1), (12345, 20000), (99999, 100000)]:
            p = subprocess.run([str(ROOT/'recover_local_id'), str(bound)],
                               input=hashlib.sha512(str(value).encode()).digest(), capture_output=True)
            self.assertEqual(p.returncode, 0)
            self.assertEqual(int(p.stdout), value)
        p = subprocess.run([str(ROOT/'recover_local_id'), '10'],
                           input=hashlib.sha512(b'123').digest(), capture_output=True)
        self.assertEqual(p.returncode, 1)

    def test_snapshot_reads_wal_and_rejects_writes(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            source = base/'source.db'
            lib = C.CDLL(FRAMEWORK)
            db = C.c_void_p()
            lib.sqlite3_open.argtypes = [C.c_char_p, C.POINTER(C.c_void_p)]
            lib.sqlite3_key.argtypes = [C.c_void_p, C.c_char_p, C.c_int]
            lib.sqlite3_exec.argtypes = [C.c_void_p, C.c_char_p, C.c_void_p, C.c_void_p, C.c_void_p]
            lib.sqlite3_close.argtypes = [C.c_void_p]
            self.assertEqual(lib.sqlite3_open(str(source).encode(), C.byref(db)), 0)
            try:
                self.assertEqual(lib.sqlite3_key(db, b'fixture', 7), 0)
                for sql in [b'PRAGMA journal_mode=WAL', b'CREATE TABLE example (body TEXT)',
                            b"INSERT INTO example VALUES ('uncheckpointed')"]:
                    self.assertEqual(lib.sqlite3_exec(db, sql, None, None, None), 0)
                target = base/'copy'
                target.mkdir()
                copied = snapshot(source, target)
                reader = Reader(copied, 'fixture')
                try:
                    self.assertEqual(reader.query('SELECT * FROM example'), [{'body': 'uncheckpointed'}])
                    with self.assertRaisesRegex(RuntimeError, 'code 8'):
                        reader.query("DELETE FROM example")
                    self.assertEqual(reader.query('SELECT COUNT(*) AS n FROM example'), [{'n': '1'}])
                finally:
                    reader.close()
            finally:
                lib.sqlite3_close(db)

    def test_snapshot_rejects_concurrent_changes(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            source = base/'source'
            source.write_bytes(b'example')
            Path(str(source)+'-wal').write_bytes(b'wal')
            target = base/'copy'
            target.mkdir()
            with patch('database.fingerprint', side_effect=range(12)):
                with self.assertRaisesRegex(RuntimeError, 'changed'):
                    snapshot(source, target)

    def test_cache_reuses_snapshot_until_source_changes(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            source = base/'source.db'
            lib = C.CDLL(FRAMEWORK)
            db = C.c_void_p()
            lib.sqlite3_open.argtypes = [C.c_char_p, C.POINTER(C.c_void_p)]
            lib.sqlite3_key.argtypes = [C.c_void_p, C.c_char_p, C.c_int]
            lib.sqlite3_exec.argtypes = [C.c_void_p, C.c_char_p, C.c_void_p, C.c_void_p, C.c_void_p]
            lib.sqlite3_close.argtypes = [C.c_void_p]
            self.assertEqual(lib.sqlite3_open(str(source).encode(), C.byref(db)), 0)
            cache = SnapshotCache(base/'tmp')
            (base/'tmp').mkdir()
            try:
                self.assertEqual(lib.sqlite3_key(db, b'fixture', 7), 0)
                for sql in [b'PRAGMA journal_mode=WAL', b'CREATE TABLE example (body TEXT)',
                            b"INSERT INTO example VALUES ('first')"]:
                    self.assertEqual(lib.sqlite3_exec(db, sql, None, None, None), 0)
                first = cache.reader(source, 'fixture')
                self.assertIs(cache.reader(source, 'fixture'), first)
                self.assertEqual(len(list((base/'tmp').iterdir())), 1)
                time.sleep(0.01)
                self.assertEqual(lib.sqlite3_exec(db, b"INSERT INTO example VALUES ('second')", None, None, None), 0)
                second = cache.reader(source, 'fixture')
                self.assertIsNot(second, first)
                self.assertEqual(second.query('SELECT COUNT(*) AS n FROM example'), [{'n': '2'}])
                self.assertEqual(len(list((base/'tmp').iterdir())), 1)
                cache.close()
                self.assertEqual(list((base/'tmp').iterdir()), [])
            finally:
                cache.close()
                lib.sqlite3_close(db)

    def test_sweep_removes_only_abandoned_snapshot_folders(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            dead = subprocess.Popen(['true'])
            dead.wait()
            folders = {name: root/name for name in [
                f'kakaotalk-read-{dead.pid}-a', f'kakaotalk-read-{os.getpid()}-b',
                f'kakaotalk-read-{os.getppid()}-c', 'kakaotalk-read-oldlegacy', 'kakaotalk-read-newlegacy',
                'unrelated']}
            for folder in folders.values():
                folder.mkdir()
                (folder/'chat.db').write_bytes(b'x')
            old = time.time() - 7200
            os.utime(folders['kakaotalk-read-oldlegacy'], (old, old))
            sweep_snapshots(root)
            self.assertEqual(sorted(p.name for p in root.iterdir()), sorted([
                f'kakaotalk-read-{os.getpid()}-b', f'kakaotalk-read-{os.getppid()}-c',
                'kakaotalk-read-newlegacy', 'unrelated']))


if __name__ == '__main__':
    unittest.main()
