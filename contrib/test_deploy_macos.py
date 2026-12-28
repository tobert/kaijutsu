#!/usr/bin/env python3
"""Disposable tests for the macOS cutover driver in contrib/deploy-macos.py."""

import builtins
import importlib.util
import io
import json
from pathlib import Path
import plistlib
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('deploy_macos', Path(__file__).with_name('deploy-macos.py'))
mac = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mac)
OLD_PID, NEW_PID = 4242, 5252


class LaunchAgentTests(unittest.TestCase):
    def test_listener_must_belong_to_agent(self):
        binary = Path('/work/bin/kaijutsu-server')
        job = f'\tstate = running\n\tprogram = {binary}\n\tpid = 123\n'
        with patch.object(mac, 'output', side_effect=[job, '456']):
            with self.assertRaisesRegex(RuntimeError, 'listener'):
                mac.service_pid(binary)

    def test_restart_loop_stops_only_new_job(self):
        job = 'path = /work/job.plist\n\truns = 2\n'
        with patch.object(mac, 'output', return_value=job), patch.object(mac.time, 'sleep'), \
                patch.object(subprocess, 'run') as run:
            with self.assertRaisesRegex(RuntimeError, 'restarted'):
                mac.start(Path('/work/job.plist'))
            self.assertEqual(run.call_args.args[0], ['/bin/launchctl', 'bootout', mac.SERVICE])

    def test_stop_waits_for_unregister(self):
        replies = [subprocess.CompletedProcess([], code) for code in (0, 0, 113, 1)]
        with patch.object(mac.os, 'kill', side_effect=ProcessLookupError), patch.object(mac.time, 'sleep') as sleep, \
                patch.object(subprocess, 'run', side_effect=replies):
            mac.stop(123)
            sleep.assert_called_once()


class CutoverTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.stage, self.home = root / 'staged', root / 'home'
        self.installed = self.home / 'bin/kaijutsu-server'
        plist = plistlib.dumps(dict(Label='local.kaijutsu-server', ProgramArguments=[
            str(self.installed), '--port', '2222'])).decode()
        files = [(self.stage / 'kaijutsu-server', 'candidate server\n'),
                 (self.installed, 'installed server\n'), (self.stage / 'kjc', '#!/bin/sh\n'),
                 (self.stage / 'COMMIT', 'a' * 40 + '\n'),
                 (self.home / '.config/kaijutsu/config/kernel/gate.toml', '[global]\n'),
                 (self.home / 'Library/LaunchAgents/local.kaijutsu-server.plist', plist),
                 (self.home / '.config/kaijutsu/config/rc/stance', 'local\n')]
        for path, text in files:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
            path.chmod(0o755)
        self.stage.chmod(0o700)
        (self.home / '.local/share/kaijutsu/kernel').mkdir(parents=True)
        for name, table in [('kernel/kernel.db', 'kernel_migrations'), ('auth.db', 'credentials')]:
            db = sqlite3.connect(self.home / '.local/share/kaijutsu' / name)
            db.execute(f'CREATE TABLE {table} (name TEXT)')
            db.close()
        self.module = mac
        self.enterContext(patch.object(mac, 'verify_data'))
        self.out = self.enterContext(patch.object(sys, 'stdout', io.StringIO()))
        self.err = self.enterContext(patch.object(sys, 'stderr', io.StringIO()))
        self.events, self.gate_bad, self.deploy = [], False, True
        self.status = dict(quiesced=False, quiesce_reason=None, quiesced_by_caller=False, turns_in_flight=0, asks_pending=0)
        def record(name, result=None):
            def call(*args):
                self.events.append((name, args))
                return result() if callable(result) else result
            return call
        for name, result in [('service_pid', lambda: NEW_PID if 'start' in [k for k, _ in self.events] else OLD_PID),
                             ('stop', None), ('start', NEW_PID), ('reseed', None)]:
            self.enterContext(patch.object(self.module, name, record(name, result)))
        self.enterContext(patch.object(self.module.check, 'kj', self.kj))
        self.enterContext(patch.object(self.module.check, 'rc_changes',
                                       lambda *args, **kwargs: dict(add=[], differ=[])))
        self.enterContext(patch.object(self.module.check, 'authority_check',
                                       lambda *args, **kwargs: None))
        self.enterContext(patch.object(builtins, 'input', record('input', 'deploy')))
        for name in ('run', 'check_output', 'Popen'):
            self.enterContext(patch.object(subprocess, name, side_effect=AssertionError(name)))

    def cutover(self):
        return self.module.cutover(self.stage, self.home, 'probe', 'console', None, self.deploy)

    def calls(self, prefix):
        return [index for index, (kind, args) in enumerate(self.events)
                if kind == 'kj' and args[:len(prefix)] == prefix]

    def kj(self, stage, context, *args, client='kjc'):
        self.assertEqual(client, 'kjc')
        self.events.append(('kj', args))
        if args[:2] == ('context', 'info'):
            return dict(label=args[2], context_id='c' * 32, performer='d' * 32)
        if args[:2] == ('system', 'ps'):
            return [dict(id='1', kind='operation', context='probe', command='kj "system" "ps"')]
        if args[:2] == ('system', 'status'):
            return dict(self.status)
        if args[:2] == ('system', 'quiesce'):
            self.status.update(quiesced=True, quiesced_by_caller=True,
                               quiesce_reason=args[args.index('--reason') + 1])
            return dict(quiesced=True, was_quiesced=False)
        if args[:2] == ('system', 'resume'):
            self.status.update(quiesced=False, quiesce_reason=None, quiesced_by_caller=False)
            return dict(quiesced=False, was_quiesced=True)
        if args[:2] == ('gate', 'check'):
            return dict(path='/config/kernel/gate.toml', valid=True, guardian_warnings=[])
        if args[:2] == ('gate', 'status'):
            guardian = 'judge-two' if self.gate_bad and 'start' in [k for k, _ in self.events] else 'judge-one'
            return dict(gate_toml_ok=True, gate_toml_error=None,
                        guardians=[dict(name=guardian, model='base/model', characters=['probe'], contexts=['probe'])],
                        contexts=[dict(label='probe', short_id='1234abcd', performer='d' * 32,
                                       guardian=guardian, source='context', status='ok')])
        raise AssertionError(f'unexpected kj {args}')

    def test_preview_warns_before_an_old_auth_database_stops_the_rehearsal(self):
        with patch.object(mac.check, 'migrated_schemas', side_effect=RuntimeError('old schema')):
            with self.assertRaisesRegex(RuntimeError, 'old schema'):
                mac.cutover(self.stage, self.home, 'probe', 'console', 'console', False)
        self.assertIn('credentials.role', self.err.getvalue())
        self.assertFalse(self.calls(('system', 'quiesce')))

    def test_preview_then_deploy_orders_the_cutover(self):
        self.deploy = False
        self.cutover()
        self.assertIn('set-key-role', self.err.getvalue())
        self.assertIn('enroll-agent-key', self.err.getvalue())
        self.assertEqual(json.loads(self.out.getvalue())['revision'], 'a' * 40)
        self.assertFalse({'stop', 'start', 'reseed', 'input'} & {k for k, _ in self.events})
        self.assertFalse(self.calls(('system', 'quiesce')) or self.calls(('system', 'resume')))
        self.assertEqual(self.installed.read_text(), 'installed server\n')
        self.events.clear()
        self.deploy = True
        self.cutover()
        names = [kind for kind, _ in self.events]
        stop, reseed, start = names.index('stop'), names.index('reseed'), names.index('start')
        gates, quiesce, resume = self.calls(('gate', 'status')), self.calls(('system', 'quiesce'))[0], self.calls(('system', 'resume'))[0]
        order = [gates[0], names.index('input'), quiesce, stop, reseed, start, gates[-1], resume]
        self.assertEqual(order, sorted(order))
        self.assertEqual((self.events[stop][1], self.events[start][1], self.events[reseed][1][:2]),
                         ((OLD_PID,), (self.home / 'Library/LaunchAgents/local.kaijutsu-server.plist',),
                          (self.stage / 'kaijutsu-server', self.home / '.config/kaijutsu/config/rc')))
        self.assertEqual(self.events[resume][1][-1], self.events[quiesce][1][-1])
        self.assertEqual(self.installed.read_bytes(), (self.stage / 'kaijutsu-server').read_bytes())

        backup = self.stage / 'backup'
        self.assertEqual((backup / 'server.running').read_text(), 'installed server\n')
        self.assertEqual((backup / 'database.sha256').read_text().strip(), mac.check.database_pin(backup, backup=True))

    def test_changed_guardian_leaves_hold_in_place(self):
        self.gate_bad = True
        with self.assertRaisesRegex(RuntimeError, 'guardian'):
            self.cutover()
        self.assertIn('start', [kind for kind, _ in self.events])
        self.assertEqual((self.status['quiesced'], self.calls(('system', 'resume'))), (True, []))

    def test_busy_service_or_foreign_hold_refused(self):
        idle = self.status.copy()
        for state in [dict(turns_in_flight=1), dict(asks_pending=1),
                      dict(quiesced=True, quiesce_reason='someone-else', quiesced_by_caller=False)]:
            with self.subTest(state=state):
                self.status = idle | state
                with self.assertRaises(RuntimeError):
                    self.cutover()
                self.assertEqual(({'stop', 'start'} & {kind for kind, _ in self.events}, self.calls(('system', 'resume'))), (set(), []))

    def test_refuses_when_authority_check_fails(self):
        with patch.object(self.module.check, 'authority_check', create=True, side_effect=RuntimeError('authority check failed')):
            with self.assertRaisesRegex(RuntimeError, 'authority'):
                self.cutover()
        self.assertEqual(({'stop', 'start'} & {kind for kind, _ in self.events}, self.calls(('system', 'resume'))), (set(), []))


if __name__ == '__main__':
    unittest.main()
