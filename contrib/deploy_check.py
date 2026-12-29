#!/usr/bin/env python3
"""Check a staged Linux user-service deployment from outside Kaijutsu.

Acquire with hold, check before and after a restart, then use release.
Seal the stopped backup before installing. Check recovery while stopped. See contrib/deploy-check.md.
"""

import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import sqlite3
import subprocess
import sys
import tempfile


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(path):
    with path.open('rb') as file:
        return hashlib.file_digest(file, 'sha256').hexdigest()


def output(*args):
    return subprocess.check_output(args, text=True, timeout=30).strip()


def running_image():
    unit = 'kaijutsu-server.service'
    state = dict(line.split('=', 1) for line in output(
        'systemctl', '--user', 'show', '-p', 'ActiveState', '-p', 'MainPID', unit
    ).splitlines())
    pid = int(state['MainPID'])
    if state['ActiveState'] in ('inactive', 'failed') and pid == 0:
        return None
    require(state['ActiveState'] == 'active' and pid > 0, 'unit is changing state, retry when stable')
    return Path(f'/proc/{pid}/exe')


def schema(path, table, *, warn_missing_roles=False):
    # Read the WAL too. An immutable connection can miss a committed migration.
    with closing(sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True)) as db:
        db.execute('BEGIN')
        require(db.execute('PRAGMA quick_check').fetchall() == [('ok',)], f'{path} failed quick_check')
        definitions = db.execute('SELECT type, name, sql FROM sqlite_schema ORDER BY type, name').fetchall()
        require(any(row[:2] == ('table', table) for row in definitions), f'{path} missing {table}')
        if warn_missing_roles and not any(col[1].lower() == 'role' for col in db.execute('PRAGMA table_info(credentials)')):
            print('Warning: auth.db has no key roles (missing credentials.role). '
                  'Before upgrading, convert a copy with last-migrations. '
                  'After installation, keep the hold. Before kjc probes the new server, manually run '
                  'kaijutsu-server list-keys, set-key-role (user) for your console key and '
                  'enroll-agent-key for each verified bridge key. See docs/operating.md, '
                  '"A database too old to open" and "Agent key enrollment".', file=sys.stderr)
        migrations = []
        if table == 'kernel_migrations':
            migrations = db.execute('SELECT name FROM kernel_migrations ORDER BY name').fetchall()
        version = db.execute('PRAGMA user_version').fetchone()[0]
        return hashlib.sha256(json.dumps([version, definitions, migrations]).encode()).hexdigest()


def schemas(data, backup=False, *, warn_missing_roles=False):
    kernel = data if backup else data / 'kernel'
    return {'kernel': schema(kernel / 'kernel.db', 'kernel_migrations'),
            'auth': schema(data / 'auth.db', 'credentials', warn_missing_roles=warn_missing_roles)}


def buffers_schema(path):
    # buffers.db is absent until the first kernel that has it runs.
    return schema(path, 'file_buffers') if os.path.lexists(path) else None


def authority_check(server, data, rc):
    require(rc.is_dir(), f'rc directory missing at {rc}')
    proc = subprocess.run(
        [str(server), 'authority', 'check', '--data', str(data), '--rc', str(rc)],
        text=True,
        capture_output=True,
        timeout=30,
    )
    require(
        proc.returncode == 0,
        f'authority check failed (every non-internal character needs a valid authority.toml): '
        f'{(proc.stderr or proc.stdout).strip()}',
    )


def rc_changes(server, rc):
    require(rc.is_dir(), f'rc directory missing at {rc}')
    result = {'add': [], 'differ': []}
    with tempfile.TemporaryDirectory() as temp:
        output(server, 'rc', 'reseed', '--dir', temp)
        for source in sorted(Path(temp).rglob('*')):
            if not source.is_symlink() and source.is_dir():
                continue
            name = str(source.relative_to(temp))
            current = rc / name
            if not os.path.lexists(current):
                if not os.path.lexists(str(current) + '.keep'):
                    result['add'].append(name)
            elif source.is_symlink() or current.is_symlink():
                if not (source.is_symlink() and current.is_symlink() and source.readlink() == current.readlink()):
                    result['differ'].append(name)
            elif digest(source) != digest(current):
                result['differ'].append(name)
    return result


def kj(stage, context, *args, client='kjc'):
    return json.loads(output(stage / client, '--context', context, 'kj', '--json', *args))


# Across a wire version change the candidate kjc cannot bind to the running
# kernel. The operator then stages kjc.previous, built from the running
# revision, and the checks before the restart probe with it.
PREVIOUS_CLIENT = 'kjc.previous'


def probe(stage, context, console, hold, client='kjc'):
    require(re.fullmatch('[A-Za-z0-9_.-]+', console), 'unsupported console label')
    info = kj(stage, context, 'context', 'info', console, client=client)
    require(info['label'] == console and info['context_id'] and info['performer'], 'console identity missing')
    rows = kj(stage, context, 'system', 'ps', client=client)
    require(len(rows) == 1 and rows[0]['kind'] == 'operation' and rows[0]['context'] == context
            and rows[0]['command'] == 'kj "system" "ps"', 'unexpected operation, inspect kj system ps')
    status = kj(stage, context, 'system', 'status', client=client)
    require(status['quiesced'] is (hold is not None) and status['quiesce_reason'] == hold
            and (hold is None or status.get('quiesced_by_caller') is True),
            'unexpected hold, inspect kj system status')
    require(status['turns_in_flight'] == 0 and status['asks_pending'] == 0, 'pending turns or asks')
    return {key: info[key] for key in ('label', 'context_id', 'performer')}


def prepare(stage, data, rc, context, console, clients, migrate_as=None, previous_kjc=False):
    revision = (stage / 'COMMIT').read_text().strip()
    require(re.fullmatch('[0-9a-f]{40}', revision), 'COMMIT must name the full Git revision')
    files = {}
    before = PREVIOUS_CLIENT if previous_kjc else 'kjc'
    for name in ['COMMIT', 'kaijutsu-server', 'kjc', *([PREVIOUS_CLIENT] if previous_kjc else []), *clients]:
        path = stage / name
        require(name == path.name and path.is_file() and not path.is_symlink(), f'bad staged file {name}')
        require(name == 'COMMIT' or os.access(path, os.X_OK), f'{name} must be executable')
        files[name] = digest(path)
    image = running_image()
    require(image, 'service is not running')
    authority_check(stage / 'kaijutsu-server', data / 'kernel', rc)
    record = dict(revision=revision, files=files, previous=digest(image), data=str(data.resolve()), rc_root=str(rc.resolve()),
                  schemas=schemas(data, warn_missing_roles=True), buffers=buffers_schema(data / 'kernel/buffers.db'),
                  rc=rc_changes(stage / 'kaijutsu-server', rc),
                  context=context, console=probe(stage, context, console, None, before), before_client=before,
                  hold='deploy-' + secrets.token_hex(16))
    if migrate_as:
        record.update(migrate_as=migrate_as, schemas_after=migrated_schemas(stage, data, rc, migrate_as, record['schemas']))
    require(image == running_image(), 'service restarted during preparation')
    manifest = stage / 'deployment.json'
    with manifest.open('x') as out:
        json.dump(record, out, indent=2, sort_keys=True)
        out.write('\n')
    return digest(manifest)


# The probe runs with no network and none of the operator's environment.
ISOLATE = ('unshare', '-rn')


def migrated_schemas(stage, data, rc, root, expected, *, isolate=None):
    if isolate is None:
        isolate = ISOLATE
    # A candidate that migrates changes the schema the after and release
    # checks read. Predict it exactly: migrate a consistent copy of the live
    # databases with the staged candidate, then hash the copy. The live files
    # are only read. The kernel opens kernel.db; list-keys opens auth.db with
    # the initializer the server runs. The copied database can still name
    # absolute host paths (key files, watched paths), which the probe may read.
    with tempfile.TemporaryDirectory(dir=stage, prefix='migrate.') as temp:
        home = Path(temp).resolve()
        copy = home / 'data/kaijutsu'
        for path in (copy / 'kernel', home / 'config', home / 'config-root', home / 'state', home / 'cache', home / 'run'):
            path.mkdir(parents=True, mode=0o700)
        # The kj verb needs the root's grants. No other config is copied, so
        # the probe starts no MCP servers.
        grants = home / 'config-root/rc' / root / 'authority.toml'
        grants.parent.mkdir(parents=True, mode=0o700)
        if (rc / root / 'authority.toml').is_file():
            shutil.copyfile(rc / root / 'authority.toml', grants)
        for source, target in ((data / 'kernel/kernel.db', copy / 'kernel/kernel.db'), (data / 'auth.db', copy / 'auth.db')):
            with closing(sqlite3.connect(source.resolve().as_uri() + '?mode=ro', uri=True)) as live, \
                    closing(sqlite3.connect(target)) as out:
                live.backup(out)
        require(schemas(copy) == expected, 'schema changed while copying, prepare again')
        env = dict(HOME=str(home), PATH='/usr/bin:/bin', XDG_DATA_HOME=str(home / 'data'),
                   XDG_CONFIG_HOME=str(home / 'config'), XDG_STATE_HOME=str(home / 'state'),
                   XDG_CACHE_HOME=str(home / 'cache'), XDG_RUNTIME_DIR=str(home / 'run'))
        server = str(stage.resolve() / 'kaijutsu-server')
        with (stage / 'migrate.log').open('w') as log:
            for args, out in (((server, '--config-root', str(home / 'config-root'), 'kj', '--as', root, '--', 'system', 'status'), log),
                              ((server, 'list-keys'), subprocess.DEVNULL)):
                subprocess.run([*isolate, *args], env=env, cwd=home, stdin=subprocess.DEVNULL,
                               stdout=out, stderr=log, timeout=900, check=True)
        return schemas(copy)


def database_pin(data, backup=False):
    # The WAL carries committed changes. SQLite can regenerate the shared index.
    files = {}
    # buffers.db sits beside kernel.db and holds unsaved file text. A kernel
    # from before it existed has none, so it is pinned only where it exists.
    for name in ('kernel.db', 'buffers.db', 'auth.db'):
        root = data if backup or name == 'auth.db' else data / 'kernel'
        path = root / name
        if name == 'buffers.db' and not os.path.lexists(path):
            # Its sidecars still count: a WAL can hold committed rows.
            for suffix in ('-wal', '-journal'):
                side = root / (name + suffix)
                if os.path.lexists(side):
                    require(side.is_file() and not side.is_symlink(), f'invalid sidecar {side}')
                    files[side.name] = digest(side)
            continue
        require(path.is_file() and not path.is_symlink(), f'missing database or link at {path}')
        files[name] = digest(path)
        for suffix in ('-wal', '-journal'):
            side = root / (name + suffix)
            if os.path.lexists(side):
                require(side.is_file() and not side.is_symlink(), f'invalid sidecar {side}')
                files[side.name] = digest(side)
    return hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()


def verify(stage, pin, phase, backup=None, backup_pin=None, installed=None):
    raw = (stage / 'deployment.json').read_bytes()
    require(hashlib.sha256(raw).hexdigest() == pin, 'manifest changed')
    record = json.loads(raw)
    data = Path(record['data'])
    image = running_image()
    if phase == 'restored':
        require(image is None, 'stop the service before checking a restore')
        require(os.access(installed, os.X_OK) and digest(installed) == record['previous'], 'installed executable mismatch')
        require(database_pin(data) == backup_pin, 'restored database or sidecar mismatch')
        for shm in (data / 'kernel/kernel.db-shm', data / 'kernel/buffers.db-shm', data / 'auth.db-shm'):
            require(not os.path.lexists(shm), f'unexpected shared index {shm}')
        require(running_image() is None, 'service restarted during restore check')
        return
    if phase in ('seal', 'recover'):
        require(image is None, 'stop the service before checking the backup')
        require(digest(backup / 'server.running') == record['previous'], 'previous image mismatch')
        actual = database_pin(backup, backup=True)
        if phase == 'seal':
            require(actual == database_pin(data), 'stopped backup differs from the databases or sidecars')
        else:
            require(actual == backup_pin, 'backup content changed after sealing')
        require(schemas(backup, backup=True) == record['schemas'], 'backup schema mismatch')
        require(schemas(data) == record['schemas'], 'schema changed, a restore decision is required')
        # buffers.db: the backup must pass quick_check and keep the schema and
        # user_version recorded at prepare (none recorded: none in the
        # backup). The live file is compared only when one was recorded,
        # because a candidate that started may have created it.
        require(buffers_schema(backup / 'buffers.db') == record.get('buffers'), 'backup buffers.db mismatch')
        if record.get('buffers') is not None:
            require(buffers_schema(data / 'kernel/buffers.db') == record['buffers'], 'buffers.db schema changed, a restore decision is required')
        require(running_image() is None, 'service restarted during recovery check')
        return actual
    require(image, 'service is not running, inspect the journal and stopped backup')
    for name, expected in record['files'].items():
        path = stage / name
        require(not path.is_symlink() and digest(path) == expected, f'{name} changed')
        require(name == 'COMMIT' or os.access(path, os.X_OK), f'{name} must be executable')
    candidate = phase in ('after', 'release')
    expected = record['files']['kaijutsu-server'] if candidate else record['previous']
    require(digest(image) == expected, 'running image mismatch')
    # Only a schema prepare migrated a copy to may follow the candidate.
    expected_schemas = record.get('schemas_after', record['schemas']) if candidate else record['schemas']
    require(schemas(data) == expected_schemas, 'schema changed, review migrations before proceeding')
    expected_rc = record['rc']
    if candidate:
        expected_rc = {**expected_rc, 'add': []}
        authority_check(stage / 'kaijutsu-server', data / 'kernel', Path(record['rc_root']))
    require(rc_changes(stage / 'kaijutsu-server', Path(record['rc_root'])) == expected_rc,
            'unexpected rc differences, check the reseed report')
    hold = record['hold']
    client = 'kjc' if candidate else record.get('before_client', 'kjc')
    console = probe(stage, record['context'], record['console']['label'], None if phase == 'hold' else hold, client)
    require(console == record['console'], 'console identity changed')
    require(image == running_image(), 'service restarted during verification')
    if phase in ('hold', 'release'):
        acquire = phase == 'hold'
        args = ('quiesce', '--if-running', '--reason', hold) if acquire else ('resume', '--if-reason', hold)
        try:
            result = kj(stage, record['context'], 'system', *args, client=client)
        except (subprocess.SubprocessError, ValueError) as error:
            raise RuntimeError(f'{phase} failed or outcome unknown, inspect kj system status before retrying') from error
        require(result['quiesced'] is acquire and result['was_quiesced'] is not acquire,
                f'unexpected {phase} response, inspect kj system status')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest='phase', required=True)
    stage = modes.add_parser('prepare', help='record the idle service and candidate')
    stage.add_argument('stage', type=Path)
    stage.add_argument('--data', type=Path, required=True, help='directory containing auth.db and kernel/')
    stage.add_argument('--rc', type=Path, required=True, help='installed rc directory')
    stage.add_argument('--context', required=True, help='existing context label for kjc')
    stage.add_argument('--console', default='console', help='console label to verify')
    stage.add_argument('--client', action='append', default=[], help='additional staged executable, repeatable')
    stage.add_argument('--previous-kjc', action='store_true',
                       help=f'the candidate changes the wire version: stage {PREVIOUS_CLIENT}, a kjc that binds to '
                            'the running kernel; prepare, hold and before probe with it, after and release with kjc')
    stage.add_argument('--migrate-as', metavar='ROOT',
                       help='root character for migrating a copy of the databases with the candidate; '
                            'after and release then expect the migrated schema')
    for phase in ['hold', 'before', 'after', 'release', 'seal', 'recover', 'restored']:
        check = modes.add_parser(phase)
        check.add_argument('stage', type=Path)
        check.add_argument('pin', help='manifest SHA-256 printed by prepare')
        if phase in ('seal', 'recover'):
            check.add_argument('backup', type=Path)
        if phase in ('recover', 'restored'):
            check.add_argument('backup_pin', help='database digest printed by seal')
        if phase == 'restored':
            check.add_argument('installed', type=Path, help='server executable configured in the service unit')
    args = parser.parse_args()
    if args.phase == 'prepare':
        print(prepare(args.stage, args.data, args.rc, args.context, args.console, args.client, args.migrate_as,
                      args.previous_kjc))
    else:
        result = verify(args.stage, args.pin, args.phase, getattr(args, 'backup', None),
                        getattr(args, 'backup_pin', None), getattr(args, 'installed', None))
        if args.phase == 'seal':
            print(result)
        elif args.phase == 'recover':
            print('Backup verified. Schemas match. Review data-only migrations and intervening writes before rollback.')
        elif args.phase == 'restored':
            print('Restored database files and previous executable match. Verify config before starting.')
        elif args.phase == 'hold':
            print('Hold acquired. Run before to check for outstanding work.')
        elif args.phase == 'release':
            print('Hold released. Turns can start again.')
        else:
            print('Checks passed. The kernel remains quiesced.')


if __name__ == '__main__':
    try:
        main()
    except (OSError, RuntimeError, ValueError, KeyError, sqlite3.Error, subprocess.SubprocessError) as error:
        sys.exit(f'deploy check failed: {error}')
