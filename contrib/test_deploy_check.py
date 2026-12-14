import hashlib
import io
import json
from pathlib import Path
import shutil
import sqlite3
import sys
import tempfile
import unittest
from unittest.mock import patch

import deploy_check as check


class DeployCheckTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.data, self.stage, self.backup = root / 'data', root / 'staged', root / 'backup'
        self.rc = root / 'rc'
        for path in [self.stage, self.data / 'kernel', self.backup, self.rc]:
            path.mkdir(parents=True)
        self.kernel = self.data / 'kernel/kernel.db'
        for database, table in [(self.kernel, 'kernel_migrations'), (self.data / 'auth.db', 'credentials')]:
            db = sqlite3.connect(database)
            db.execute(f'CREATE TABLE {table} (name TEXT)')
            db.close()
            shutil.copyfile(database, self.backup / database.name)

        self.previous = self.backup / 'server.running'
        self.previous.write_text('old server')
        self.server = self.stage / 'kaijutsu-server'
        self.server.write_text("""#!/bin/sh
set -eu
test "$1 $2 $3" = "rc reseed --dir"
echo v2 > "$4/stance"
echo new > "$4/new"
""")
        self.server.chmod(0o755)
        (self.rc / 'stance').write_text('local')
        (self.stage / 'COMMIT').write_text('b' * 40 + '\n')
        (self.stage / 'kjc').write_text(f"""#!{sys.executable}
import json, pathlib, sys
args = sys.argv[1:]
assert args[:4] == ['--context', 'probe', 'kj', '--json']
stage = pathlib.Path(__file__).parent
if args[4:6] in (['system', 'quiesce'], ['system', 'resume']):
    reason = json.loads((stage / 'deployment.json').read_text())['hold']
    state = stage / 'system-status'
    status = json.loads(state.read_text())
    acquire = args[5] == 'quiesce'
    assert args[6:] == (['--if-running', '--reason', reason] if acquire else ['--if-reason', reason])
    if (stage / 'race').exists():
        status.update(quiesced=True, quiesce_reason='other', quiesced_by_caller=False)
        state.write_text(json.dumps(status))
        sys.exit(1)
    assert status['quiesced'] != acquire
    status.update(quiesced=acquire, quiesce_reason=reason if acquire else None, quiesced_by_caller=acquire)
    state.write_text(json.dumps(status))
    print(json.dumps(dict(quiesced=acquire, was_quiesced=not acquire)))
    sys.exit(0)
print(pathlib.Path(__file__).with_name('-'.join(args[4:])).read_text())
""")
        (self.stage / 'kjc').chmod(0o755)
        self.status = dict(quiesced=False, quiesce_reason=None, turns_in_flight=0, asks_pending=0)
        self.reply('system-status', self.status)
        self.probe = dict(id='123', kind='operation', context='probe', command='kj "system" "ps"')
        self.reply('system-ps', [self.probe])
        self.reply('context-info-console', dict(context_id='c' * 32, performer='d' * 32, label='console'))
        self.image = self.enterContext(patch.object(check, 'running_image', return_value=self.previous))

    def reply(self, name, value):
        (self.stage / name).write_text(json.dumps(value))

    def prepare(self):
        self.pin = check.prepare(self.stage, self.data, self.rc, 'probe', 'console', [])
        manifest = self.stage / 'deployment.json'
        self.assertEqual(self.pin, hashlib.sha256(manifest.read_bytes()).hexdigest())
        self.record = json.loads(manifest.read_text())
        with patch.object(check, 'running_image', return_value=None):
            self.backup_pin = check.verify(self.stage, self.pin, 'seal', self.backup)
        self.status.update(quiesced=True, quiesce_reason=self.record['hold'], quiesced_by_caller=True)
        self.reply('system-status', self.status)

    def cli(self, phase, *args):
        argv = ['deploy_check.py', phase, str(self.stage), *map(str, args)]
        with patch.object(sys, 'argv', argv), patch.object(sys, 'stdout', io.StringIO()) as out:
            check.main()
            return out.getvalue().strip()

    def test_operator_command_sequence(self):
        pin = self.cli('prepare', '--context', 'probe', '--data', self.data, '--rc', self.rc)
        self.cli('hold', pin)
        self.cli('before', pin)
        self.image.return_value = None
        sealed = self.cli('seal', pin, self.backup)
        self.assertRegex(sealed, '^[0-9a-f]{64}$')
        self.image.return_value = self.server
        (self.rc / 'new').write_text('new\n')
        self.cli('after', pin)
        self.cli('release', pin)
        self.assertFalse(json.loads((self.stage / 'system-status').read_text())['quiesced'])
        self.image.return_value = None
        self.cli('recover', pin, self.backup, sealed)
        with self.assertRaisesRegex(RuntimeError, 'installed'):
            self.cli('restored', pin, sealed, self.server)
        shutil.copyfile(self.previous, self.server)
        self.cli('restored', pin, sealed, self.server)
        Path(str(self.kernel) + '-wal').write_bytes(b'stale')
        with self.assertRaisesRegex(RuntimeError, 'restored'):
            self.cli('restored', pin, sealed, self.server)

    def test_before_and_after_restart(self):
        self.prepare()
        self.assertEqual(self.record['rc'], {'add': ['new'], 'differ': ['stance']})
        self.assertEqual((self.rc / 'stance').read_text(), 'local')
        self.assertFalse((self.rc / 'new').exists())
        check.verify(self.stage, self.pin, 'before')
        (self.rc / 'new').write_text('new\n')
        self.image.return_value = self.server
        check.verify(self.stage, self.pin, 'after')
        self.assertTrue(json.loads((self.stage / 'system-status').read_text())['quiesced'])

    def test_races_during_acquire_or_release_leave_other_holds_alone(self):
        pin = self.cli('prepare', '--context', 'probe', '--data', self.data, '--rc', self.rc)
        race = self.stage / 'race'
        race.touch()
        with self.assertRaisesRegex(RuntimeError, 'inspect'):
            self.cli('hold', pin)
        self.assertEqual(json.loads((self.stage / 'system-status').read_text())['quiesce_reason'], 'other')
        race.unlink()
        self.reply('system-status', self.status)
        self.cli('hold', pin)
        self.image.return_value = self.server
        (self.rc / 'new').write_text('new\n')
        race.touch()
        with self.assertRaisesRegex(RuntimeError, 'inspect'):
            self.cli('release', pin)
        self.assertEqual(json.loads((self.stage / 'system-status').read_text())['quiesce_reason'], 'other')

    def test_identical_reason_does_not_make_a_hold_ours(self):
        self.prepare()
        self.reply('system-status', {**self.status, 'quiesced_by_caller': False})
        with self.assertRaisesRegex(RuntimeError, 'hold'):
            self.cli('before', self.pin)

    def test_manifest_and_executables_are_pinned(self):
        self.prepare()
        for filename in ['kjc', 'kaijutsu-server', 'COMMIT', 'deployment.json']:
            with self.subTest(filename=filename):
                path = self.stage / filename
                before = path.read_bytes()
                path.write_bytes(before + b' ')
                with self.assertRaisesRegex(RuntimeError, 'changed'):
                    check.verify(self.stage, self.pin, 'before')
                path.write_bytes(before)

    def test_other_hold_or_pending_work_defers(self):
        for field, value in [('quiesced', True), ('turns_in_flight', 1), ('asks_pending', 1)]:
            self.reply('system-status', {**self.status, field: value})
            with self.assertRaises(RuntimeError):
                self.prepare()
        self.reply('system-status', self.status)
        self.prepare()
        self.reply('system-status', {**self.status, 'quiesce_reason': self.record['hold'] + '-elsewhere'})
        with self.assertRaisesRegex(RuntimeError, 'hold'):
            check.verify(self.stage, self.pin, 'before')
        self.reply('system-status', self.status)
        self.reply('system-ps', [self.probe, dict(kind='operation', context='probe',
            command='kj "wait" "--operation" "456" "--timeout" "300"')])
        with self.assertRaisesRegex(RuntimeError, 'operation'):
            check.verify(self.stage, self.pin, 'before')

    def test_unquoted_shell_syntax_never_enters_a_probe(self):
        with self.assertRaisesRegex(RuntimeError, 'label'):
            check.probe(self.stage, 'probe', "console';echo forged", None)

    def test_seal_rejects_missing_wal_and_recovery_rejects_altered_data(self):
        self.prepare()
        self.image.return_value = None
        wal = Path(str(self.kernel) + '-wal')
        wal.write_bytes(b'stopped WAL')
        with self.assertRaisesRegex(RuntimeError, 'backup'):
            check.verify(self.stage, self.pin, 'seal', self.backup)
        wal.unlink()
        db = sqlite3.connect(self.backup / 'auth.db')
        db.execute("INSERT INTO credentials VALUES ('other')")
        db.commit()
        db.close()
        with self.assertRaisesRegex(RuntimeError, 'backup'):
            check.verify(self.stage, self.pin, 'recover', self.backup, self.backup_pin)

    def test_failed_start_preserves_previous_binary_and_backup(self):
        self.prepare()
        with self.assertRaisesRegex(RuntimeError, 'image'):
            check.verify(self.stage, self.pin, 'after')
        self.image.return_value = None
        with self.assertRaisesRegex(RuntimeError, 'running'):
            check.verify(self.stage, self.pin, 'after')
        check.verify(self.stage, self.pin, 'recover', self.backup, self.backup_pin)
        self.assertEqual(self.previous.read_text(), 'old server')
        self.assertTrue(self.server.exists())
        self.previous.write_text('wrong version')
        with self.assertRaisesRegex(RuntimeError, 'image'):
            check.verify(self.stage, self.pin, 'recover', self.backup, self.backup_pin)

    def test_migration_in_uncheckpointed_wal_blocks_recovery(self):
        self.prepare()
        self.image.return_value = None
        db = sqlite3.connect(self.kernel)
        self.addCleanup(db.close)
        db.execute('PRAGMA journal_mode=WAL')
        db.execute("INSERT INTO kernel_migrations VALUES ('incompatible')")
        db.commit()
        with self.assertRaisesRegex(RuntimeError, 'schema'):
            check.verify(self.stage, self.pin, 'recover', self.backup, self.backup_pin)
        self.assertEqual(db.execute('SELECT count(*) FROM kernel_migrations').fetchone(), (1,))

    def test_changed_console_refuses_verification(self):
        self.prepare()
        (self.rc / 'new').write_text('new\n')
        self.image.return_value = self.server
        self.reply('context-info-console', dict(context_id='e' * 32, performer='d' * 32, label='console'))
        with self.assertRaisesRegex(RuntimeError, 'console'):
            check.verify(self.stage, self.pin, 'after')

    def test_missing_or_unplanned_rc_changes_stop_verification(self):
        self.prepare()
        self.image.return_value = self.server
        with self.assertRaisesRegex(RuntimeError, 'rc'):
            check.verify(self.stage, self.pin, 'after')
        (self.rc / 'new').write_text('different\n')
        with self.assertRaisesRegex(RuntimeError, 'rc'):
            check.verify(self.stage, self.pin, 'after')

    def test_changed_auth_schema_and_active_restart_block_recovery(self):
        self.prepare()
        with self.assertRaisesRegex(RuntimeError, 'stop'):
            check.verify(self.stage, self.pin, 'recover', self.backup, self.backup_pin)
        self.image.return_value = None
        db = sqlite3.connect(self.data / 'auth.db')
        db.execute('ALTER TABLE credentials ADD COLUMN active INTEGER')
        db.close()
        with self.assertRaisesRegex(RuntimeError, 'schema'):
            check.verify(self.stage, self.pin, 'recover', self.backup, self.backup_pin)


if __name__ == '__main__':
    unittest.main()
