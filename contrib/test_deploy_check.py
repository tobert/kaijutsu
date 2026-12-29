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
        self.server.write_text(f"""#!/bin/sh
set -eu
isolated() {{
  test -z "${{DEPLOY_CHECK_SECRET:-}}"
  test "$HOME" != "{Path.home()}"
  test "$PWD" = "$HOME"
  for dir in "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"; do
    case "$dir" in "$HOME"/*) ;; *) exit 9 ;; esac
  done
}}
migrate() {{
  {sys.executable} -c 'import os, sys, sqlite3; db = sqlite3.connect(os.environ["XDG_DATA_HOME"] + "/kaijutsu/" + sys.argv[1]); db.execute(f"ALTER TABLE {{sys.argv[2]}} ADD COLUMN {{sys.argv[3]}} INTEGER"); db.commit()' "$@"
}}
if [ "$1" = --config-root ]; then
  # The migration probe: an isolated environment and a copy of the databases.
  test "$3 $4 $5 $6 $7 $8" = "kj --as console -- system status"
  test "$(cd "$2" && find . ! -type d)" = ./rc/console/authority.toml
  isolated
  migrate kernel/kernel.db kernel_migrations applied
  exit 0
fi
if [ "$1" = list-keys ]; then
  isolated
  migrate auth.db credentials probed
  exit 0
fi
if [ "$1 $2" = "authority check" ]; then
  exit 0
fi
test "$1 $2 $3" = "rc reseed --dir"
echo v2 > "$4/stance"
echo new > "$4/new"
""")
        self.server.chmod(0o755)
        (self.rc / 'stance').write_text('local')
        (self.rc / 'console').mkdir()
        (self.rc / 'console/authority.toml').write_text('version = 1')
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
        self.err = self.enterContext(patch.object(sys, 'stderr', io.StringIO()))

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

    def test_prepare_warns_about_missing_key_roles_without_changing_the_pin(self):
        db = sqlite3.connect(self.data / 'auth.db')
        db.execute("INSERT INTO credentials VALUES ('private-key-label')")
        db.commit()
        db.close()
        before = check.database_pin(self.data)
        pin = self.cli('prepare', '--context', 'probe', '--data', self.data, '--rc', self.rc)
        self.assertEqual(pin, check.digest(self.stage / 'deployment.json'))
        warning = self.err.getvalue()
        for step in ('credentials.role', 'last-migrations', 'set-key-role', 'enroll-agent-key', 'kjc'):
            self.assertIn(step, warning)
        self.assertNotIn('private-key-label', warning)
        self.assertEqual(check.database_pin(self.data), before)
        self.cli('hold', pin)
        self.assertEqual(self.err.getvalue(), warning)

    def test_prepare_recognizes_a_role_column_in_the_wal_even_if_every_role_is_unknown(self):
        db = sqlite3.connect(self.data / 'auth.db')
        self.addCleanup(db.close)
        db.execute('PRAGMA journal_mode=WAL')
        db.execute("ALTER TABLE credentials ADD COLUMN role TEXT NOT NULL DEFAULT 'unknown'")
        db.execute("INSERT INTO credentials (name) VALUES ('example')")
        db.commit()
        self.cli('prepare', '--context', 'probe', '--data', self.data, '--rc', self.rc)
        self.assertEqual(self.err.getvalue(), '')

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

    def test_a_wire_change_probes_each_kernel_with_its_own_client(self):
        # Across a wire version change each client binds only to its own kernel.
        fake = self.stage / 'fake-kjc'
        (self.stage / 'kjc').rename(fake)
        restarted = self.stage / 'new-kernel'
        for name, binds in (('kjc', '&&'), ('kjc.previous', '||')):
            client = self.stage / name
            client.write_text(f"#!/bin/sh\n[ -e '{restarted}' ] {binds} exec '{fake}' \"$@\"\n"
                              "echo 'wire version mismatch' >&2\nexit 1\n")
            client.chmod(0o755)
        with self.assertRaises(check.subprocess.CalledProcessError):
            self.cli('prepare', '--context', 'probe', '--data', self.data, '--rc', self.rc)
        pin = self.cli('prepare', '--context', 'probe', '--data', self.data, '--rc', self.rc, '--previous-kjc')
        self.assertIn('kjc.previous', json.loads((self.stage / 'deployment.json').read_text())['files'])
        self.cli('hold', pin)
        self.cli('before', pin)
        previous = self.stage / 'kjc.previous'
        script = previous.read_bytes()
        previous.write_bytes(script + b'\n')
        with self.assertRaisesRegex(RuntimeError, 'kjc.previous changed'):
            self.cli('before', pin)
        previous.write_bytes(script)
        self.image.return_value = None
        self.cli('seal', pin, self.backup)
        restarted.touch()
        self.image.return_value = self.server
        (self.rc / 'new').write_text('new\n')
        self.cli('after', pin)
        self.cli('release', pin)
        self.assertFalse(json.loads((self.stage / 'system-status').read_text())['quiesced'])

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

    def make_buffers(self, path, version=1):
        db = sqlite3.connect(path)
        db.execute('CREATE TABLE file_buffers (path TEXT)')
        db.execute(f'PRAGMA user_version = {version}')
        db.commit()
        db.close()

    def test_buffers_db_must_be_backed_up_with_kernel_db_when_it_exists(self):
        self.make_buffers(self.data / 'kernel/buffers.db')
        with self.assertRaisesRegex(RuntimeError, 'backup'):
            self.prepare()

    def test_buffers_db_is_pinned_and_its_schema_and_version_recorded(self):
        self.make_buffers(self.data / 'kernel/buffers.db')
        shutil.copyfile(self.data / 'kernel/buffers.db', self.backup / 'buffers.db')
        self.prepare()
        self.assertIsNotNone(self.record['buffers'])
        self.image.return_value = None
        with sqlite3.connect(self.backup / 'buffers.db') as db:
            db.execute("INSERT INTO file_buffers VALUES ('/work/unsaved')")
        with self.assertRaisesRegex(RuntimeError, 'backup'):
            check.verify(self.stage, self.pin, 'recover', self.backup, self.backup_pin)
        # Rows are pinned by content; the recorded schema and user_version are
        # checked on their own.
        newer = self.backup / 'newer.db'
        self.make_buffers(newer, version=2)
        self.assertNotEqual(check.buffers_schema(newer), self.record['buffers'])
        corrupt = self.backup / 'corrupt.db'
        corrupt.write_bytes(b'not a database ' * 20)
        with self.assertRaises((RuntimeError, sqlite3.DatabaseError)):
            check.buffers_schema(corrupt)
        self.assertIsNone(check.buffers_schema(self.backup / 'absent.db'))

    def test_a_backup_buffers_db_must_match_the_schema_recorded_at_prepare(self):
        self.prepare()
        self.image.return_value = None
        self.make_buffers(self.backup / 'buffers.db')
        with self.assertRaisesRegex(RuntimeError, 'backup'):
            check.verify(self.stage, self.pin, 'recover', self.backup, self.backup_pin)

    def test_orphan_buffers_db_sidecars_are_pinned_without_the_main_file(self):
        plain = check.database_pin(self.data)
        (self.data / 'kernel/buffers.db-wal').write_bytes(b'committed rows')
        self.assertNotEqual(check.database_pin(self.data), plain)
        (self.data / 'kernel/buffers.db-wal').unlink()
        (self.data / 'kernel/buffers.db-journal').write_bytes(b'rollback')
        self.assertNotEqual(check.database_pin(self.data), plain)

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

    def migrate_live(self, column='applied', auth='probed'):
        for path, table, name in ((self.kernel, 'kernel_migrations', column), (self.data / 'auth.db', 'credentials', auth)):
            if name:
                db = sqlite3.connect(path)
                db.execute(f'ALTER TABLE {table} ADD COLUMN {name} INTEGER')
                db.commit()
                db.close()

    def test_a_migrated_copy_sets_the_schema_after_and_release_expect(self):
        self.enterContext(patch.object(check, 'ISOLATE', ()))
        self.enterContext(patch.dict('os.environ', DEPLOY_CHECK_SECRET='leaked'))
        live = check.database_pin(self.data)
        pin = self.cli('prepare', '--context', 'probe', '--data', self.data, '--rc', self.rc, '--migrate-as', 'console')
        record = json.loads((self.stage / 'deployment.json').read_text())
        self.assertEqual(check.database_pin(self.data), live, 'the probe wrote the live databases')
        for name in ('kernel', 'auth'):
            self.assertNotEqual(record['schemas_after'][name], record['schemas'][name], f'{name} was not migrated')
        self.assertEqual(list(self.stage.glob('migrate.*/')), [], 'the copy outlived prepare')
        self.cli('hold', pin)
        self.cli('before', pin)
        self.image.return_value = self.server
        (self.rc / 'new').write_text('new\n')
        with self.assertRaisesRegex(RuntimeError, 'schema'):
            self.cli('after', pin)
        self.migrate_live(auth=None)
        with self.assertRaisesRegex(RuntimeError, 'schema'):
            self.cli('after', pin)
        self.migrate_live(column=None)
        self.reply('context-info-console', dict(context_id='e' * 32, performer='d' * 32, label='console'))
        with self.assertRaisesRegex(RuntimeError, 'console'):
            self.cli('after', pin)
        self.reply('context-info-console', dict(context_id='c' * 32, performer='d' * 32, label='console'))
        self.cli('after', pin)
        self.cli('release', pin)
        self.assertFalse(json.loads((self.stage / 'system-status').read_text())['quiesced'])

    def test_backups_and_recovery_keep_the_schema_before_the_restart(self):
        self.enterContext(patch.object(check, 'ISOLATE', ()))
        pin = self.cli('prepare', '--context', 'probe', '--data', self.data, '--rc', self.rc, '--migrate-as', 'console')
        self.image.return_value = None
        sealed = self.cli('seal', pin, self.backup)
        self.cli('recover', pin, self.backup, sealed)
        self.migrate_live()
        with self.assertRaisesRegex(RuntimeError, 'schema'):
            self.cli('recover', pin, self.backup, sealed)

    def test_platform_isolation_wraps_both_probes(self):
        with patch.object(check.subprocess, 'run') as run:
            check.migrated_schemas(self.stage, self.data, self.rc, 'console', check.schemas(self.data), isolate=('sandbox', '-n'))
        self.assertEqual([call.args[0][:2] for call in run.call_args_list], [['sandbox', '-n']] * 2)

    def test_the_probe_runs_in_a_private_network_namespace(self):
        self.assertEqual(check.ISOLATE, ('unshare', '-rn'))

    def unplanned_migration_stops_after(self, migrate_as, column):
        self.enterContext(patch.object(check, 'ISOLATE', ()))
        pin = check.prepare(self.stage, self.data, self.rc, 'probe', 'console', [], migrate_as)
        hold = json.loads((self.stage / 'deployment.json').read_text())['hold']
        self.reply('system-status', {**self.status, 'quiesced': True, 'quiesce_reason': hold, 'quiesced_by_caller': True})
        self.image.return_value = self.server
        (self.rc / 'new').write_text('new\n')
        self.migrate_live(column)
        with self.assertRaisesRegex(RuntimeError, 'schema'):
            check.verify(self.stage, pin, 'after')

    def test_without_a_probe_any_migration_stops_after(self):
        self.unplanned_migration_stops_after(None, 'applied')

    def test_a_migration_other_than_the_probed_one_stops_after(self):
        self.unplanned_migration_stops_after('console', 'other')

    def test_a_copy_that_differs_from_the_recorded_schema_is_refused(self):
        self.enterContext(patch.object(check, 'ISOLATE', ()))
        recorded = check.schemas(self.data)
        self.migrate_live()
        with self.assertRaisesRegex(RuntimeError, 'copying'):
            check.migrated_schemas(self.stage, self.data, self.rc, 'console', recorded)

    def test_a_failed_migration_probe_fails_prepare(self):
        self.enterContext(patch.object(check, 'ISOLATE', ()))
        with self.assertRaises(check.subprocess.CalledProcessError):
            check.prepare(self.stage, self.data, self.rc, 'probe', 'console', [], 'not-the-root')
        self.assertIn('credentials.role', self.err.getvalue())
        self.assertFalse((self.stage / 'deployment.json').exists())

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

    def test_prepare_refuses_when_authority_check_fails(self):
        self.server.write_text("""#!/bin/sh
set -eu
if [ "$1 $2" = "authority check" ]; then
  echo "character 'coder': missing rc/coder/authority.toml" >&2
  exit 1
fi
test "$1 $2 $3" = "rc reseed --dir"
echo v2 > "$4/stance"
echo new > "$4/new"
""")
        self.server.chmod(0o755)
        with self.assertRaisesRegex(RuntimeError, 'authority'):
            check.prepare(self.stage, self.data, self.rc, 'probe', 'console', [])
        self.assertFalse((self.stage / 'deployment.json').exists())


if __name__ == '__main__':
    unittest.main()
