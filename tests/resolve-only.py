"""Open and identify exact cached rooms without editing message inputs or submitting."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'src'))
from native_send import fresh_reader, recipient, desktop_access
from send_journal import Journal

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('room_ids', nargs='+')
parser.add_argument('--output', required=True)
args = parser.parse_args()
journal = Journal('kakaotalk')
if journal.path.exists():
    with journal.open() as db:
        if db.execute("SELECT value FROM meta WHERE key='desktop_owner'").fetchone()[0]:
            raise SystemExit('Desktop gate busy; stop without UI actions.')
results = []
with fresh_reader() as reader:
    for room_id in args.room_ids:
        route = recipient(reader, room_id)
        with desktop_access():
            helper = subprocess.run([str(Path(__file__).resolve().parents[1] / 'bin/direct-send')],
                input=json.dumps({**route, 'text':'', 'resolve_only':True}) + '\n',
                capture_output=True, text=True, timeout=55)
        result = json.loads(helper.stdout)
        results.append({'requested_room_id':room_id, 'identity_anchor_count':len(route.get('identity_anchors',[])),
                        'helper_stdout':result})
        print(json.dumps(results[-1]), flush=True)
Path(args.output).write_text(json.dumps(results, indent=2) + '\n')
if not all(row['helper_stdout'].get('resolved') is True and
           row['helper_stdout'].get('message_input_untouched') is True and
           row['helper_stdout'].get('submission_attempted') is False for row in results):
    raise SystemExit(1)
