#!/usr/bin/env python3
"""Build and check an upgrade of the local macOS LaunchAgent. Preview by default."""

import argparse
import json
import os
from pathlib import Path
import plistlib
import re
import secrets
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

if sys.version_info < (3, 11):
    sys.exit('Use Python 3.11 or newer for the macOS deployment checks.')

import tomllib
import deploy_check as check
from deploy_check import digest, output, require

LABEL = 'local.kaijutsu-server'
DOMAIN = f'gui/{os.getuid()}'
SERVICE = f'{DOMAIN}/{LABEL}'
LISTEN = ('/usr/sbin/lsof', '-nP', '-t', '-iTCP:2222', '-sTCP:LISTEN')
SANDBOX = ('/usr/bin/sandbox-exec', '-p', '(version 1)(allow default)(deny network*)')


def service_pid(binary):
    text = output('/bin/launchctl', 'print', SERVICE)
    match = re.search(r'^\s*pid = (\d+)$', text, re.M)
    require(match and 'state = running' in text and f'program = {binary}\n' in text, 'unexpected LaunchAgent')
    pid = match[1]
    require(set(output(*LISTEN).splitlines()) == {pid}, 'unexpected listener on port 2222')
    require(output('/usr/sbin/lsof', '-a', '-p', pid, '-d', 'txt', '-t', binary) == pid, 'running image changed')
    return int(pid)


def verify_data(pid, data):
    for path in (data / 'kernel/kernel.db', data / 'auth.db'):
        require(not path.is_symlink() and output('/usr/sbin/lsof', '-a', '-p', str(pid), '-t', path) == str(pid),
                f'LaunchAgent does not have {path} open')


def stop(pid):
    subprocess.run(['/bin/launchctl', 'bootout', SERVICE], check=True)
    for _ in range(60):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            if subprocess.run(['/bin/launchctl', 'print', SERVICE], capture_output=True).returncode:
                require(subprocess.run(LISTEN, capture_output=True).returncode == 1, 'port still occupied')
                return
        time.sleep(0.5)
    raise RuntimeError('LaunchAgent did not stop and unregister within 30 seconds')


def start(plist):
    subprocess.run(['/bin/launchctl', 'bootstrap', DOMAIN, plist], check=True)
    deadline = time.monotonic() + 900
    while time.monotonic() < deadline:
        job = output('/bin/launchctl', 'print', SERVICE)
        runs = re.search(r'^\s*runs = (\d+)$', job, re.M)
        require(f'path = {plist}\n' in job, 'unexpected LaunchAgent path')
        if runs and int(runs[1]) > 1:
            subprocess.run(['/bin/launchctl', 'bootout', SERVICE], check=True)
            raise RuntimeError('candidate restarted during startup; stopped the job, inspect the log')
        if subprocess.run(LISTEN, capture_output=True).returncode == 0:
            return service_pid(Path(plistlib.loads(plist.read_bytes())['ProgramArguments'][0]))
        time.sleep(0.5)
    raise RuntimeError('no listener after 15 minutes; inspect the LaunchAgent log')


def layout(home, plist, binary):
    job = plistlib.loads(plist.read_bytes())
    require(job['Label'] == LABEL and job['ProgramArguments'] == [str(binary), '--port', '2222']
            and 'Program' not in job, 'expected the default install-launchd.sh job on port 2222')
    env = job.get('EnvironmentVariables', {})
    require(not set(env) - {'PATH', 'RUST_LOG', 'XDG_DATA_HOME', 'XDG_CONFIG_HOME'}, 'unexpected job environment')
    data = Path(env.get('XDG_DATA_HOME', home / '.local/share')) / 'kaijutsu'
    config = Path(env.get('XDG_CONFIG_HOME', home / '.config')) / 'kaijutsu/config'
    require(data.is_absolute() and config.is_absolute() and not data.resolve().is_relative_to(config.resolve()),
            'invalid data/config layout')
    mounts = config / 'mounts.toml'
    require(not mounts.exists() or not tomllib.loads(mounts.read_text()).get('mounts'), 'custom config mounts unsupported')
    require(all(p.is_dir() and not p.is_symlink() for p in (config, config / 'rc', config / 'kernel', data / 'kernel')),
            'missing or redirected config, rc or kernel directory')
    return data, config


def reseed(server, rc, backup):
    with (backup / 'reseed.log').open('x') as log:
        subprocess.run([server, 'rc', 'reseed', '--dir', rc], stdout=log, stderr=subprocess.STDOUT, check=True)


def cutover(stage, home, context, console, migrate_as, deploy):
    binary = home / 'bin/kaijutsu-server'
    plist = home / f'Library/LaunchAgents/{LABEL}.plist'
    data, config = layout(home, plist, binary)
    rc, server = config / 'rc', stage / 'kaijutsu-server'
    require(not stage.stat().st_mode & 0o077, 'stage must be private')
    require(all(p.is_file() and not p.is_symlink() and os.access(p, os.X_OK)
                for p in (binary, server, stage / 'kjc')), 'missing or redirected executable')
    pid = service_pid(binary)
    verify_data(pid, data)
    require(not stage.resolve().is_relative_to(config.resolve()), 'stage overlaps configuration')
    require(not any(p.is_symlink() and p.is_dir() for p in rc.rglob('*')), 'redirected rc directory')
    paths = [*data.glob('auth.db*'), *(data / 'kernel').glob('kernel.db*'), *config.rglob('*')]
    needed = sum(p.lstat().st_size for p in paths) + binary.stat().st_size + 2**26
    require(shutil.disk_usage(stage).free > needed, 'insufficient space for backup')

    def pins():
        return {p.name: digest(p) for p in (server, stage / 'kjc', stage / 'COMMIT', plist, config / 'kernel/gate.toml')}

    def identity(reason):
        owner = check.probe(stage, context, console, reason)
        require(check.kj(stage, context, 'gate', 'check')['valid'], 'invalid gate configuration')
        gate = check.kj(stage, context, 'gate', 'status')
        require(gate['gate_toml_ok'], 'gate status failed')
        return owner, gate['guardians']

    files, previous = pins(), digest(binary)
    before = check.schemas(data, warn_missing_roles=True)
    check.authority_check(server, data / 'kernel', rc)
    live = identity(None)
    changes = check.rc_changes(server, rc)
    expected = check.migrated_schemas(stage, data, rc, migrate_as, before, isolate=SANDBOX) if migrate_as else before
    plan = dict(revision=(stage / 'COMMIT').read_text().strip(), files=files, previous=previous,
                schemas=before, schemas_after=expected, rc=changes)
    print(json.dumps(plan, indent=2))
    if not deploy:
        return
    require(input('Type deploy to stop the service and install this build: ') == 'deploy', 'canceled')
    reason = 'deploy-' + secrets.token_hex(16)
    backup = stage / 'backup'
    backup.mkdir(mode=0o700)
    (stage / 'plan.json').write_text(json.dumps(dict(plan, hold=reason), indent=2))
    print(f'Recovery: {backup}\nHold: {reason}', flush=True)
    with tempfile.TemporaryDirectory(dir=binary.parent) as temp:
        candidate = Path(temp) / binary.name
        shutil.copy2(server, candidate)
        shutil.copy2(binary, backup / 'server.running')
        shutil.copy2(plist, backup / plist.name)
        require(digest(candidate) == files[server.name] and digest(backup / 'server.running') == previous
                and digest(backup / plist.name) == files[plist.name], 'staged copy changed')
        require(pins() == files and check.rc_changes(server, rc) == changes and identity(None) == live, 'plan changed')
        held = check.kj(stage, context, 'system', 'quiesce', '--if-running', '--reason', reason)
        require(held['quiesced'] and not held['was_quiesced'], 'could not acquire hold')
        require(identity(reason) == live and service_pid(binary) == pid and digest(binary) == previous, 'service changed')
        stop(pid)
        seal = check.database_pin(data)
        for db in (data / 'kernel/kernel.db', data / 'auth.db'):
            for suffix in ('', '-wal', '-journal'):
                path = db.with_name(db.name + suffix)
                if path.exists():
                    shutil.copy2(path, backup / path.name)
        shutil.copytree(config, backup / 'config', symlinks=True)
        require(seal == check.database_pin(backup, backup=True) == check.database_pin(data), 'database copy mismatch')
        require(check.schemas(backup, backup=True) == before, 'stopped schema changed')
        (backup / 'database.sha256').write_text(seal + '\n')
        require(pins() == files and check.rc_changes(server, rc) == changes, 'plan changed while stopping')
        reseed(server, rc, backup)
        require(check.rc_changes(server, rc) == dict(changes, add=[]), 'unexpected rc changes; inspect reseed.log')
        check.authority_check(server, data / 'kernel', rc)
        require(digest(candidate) == files[server.name] and pins() == files, 'candidate or configuration changed')
        candidate.replace(binary)
    new_pid = start(plist)
    require(new_pid != pid and digest(binary) == files[server.name], 'unexpected installed image')
    verify_data(new_pid, data)
    require(check.schemas(data) == expected, 'unexpected migration; inspect databases before resuming')
    require(pins() == files and identity(reason) == live and service_pid(binary) == new_pid, 'service or guardians changed')
    result = check.kj(stage, context, 'system', 'resume', '--if-reason', reason)
    require(result['was_quiesced'] and not result['quiesced'], 'check hold ownership')
    print(f'Verified and resumed {plan["revision"]} (PID {new_pid})')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--context', required=True, help='existing context label for kjc')
    parser.add_argument('--console', default='console', help='console label to verify')
    parser.add_argument('--migrate-as', metavar='ROOT', help='test migrations on a copy as this root character (required for --deploy)')
    parser.add_argument('--deploy', action='store_true', help='prompt before installing; otherwise only build and preview')
    args = parser.parse_args()
    require(sys.platform == 'darwin' and os.getuid() != 0, 'run as the macOS LaunchAgent owner')
    if args.deploy:
        require(sys.stdin.isatty(), 'deploy from a separate terminal')
        require(args.migrate_as, 'supply --migrate-as ROOT to check both schema migrations before stopping')
    root = Path(__file__).resolve().parents[1]
    revision = output('git', '-C', root, 'rev-parse', 'HEAD')
    require(not output('git', '-C', root, 'status', '--porcelain'), 'build from a clean checkout')
    os.umask(0o077)
    stage = Path(tempfile.mkdtemp(prefix='deployment-', dir=Path.home()))
    print(f'Stage: {stage}', flush=True)
    with tempfile.TemporaryDirectory(dir=stage) as target:
        subprocess.run(['cargo', 'build', '--locked', '--release', '--target-dir', target,
                        '-p', 'kaijutsu-server', '-p', 'kaijutsu-cli', '--bin', 'kaijutsu-server', '--bin', 'kjc'],
                       cwd=root, check=True)
        for name in ('kaijutsu-server', 'kjc'):
            shutil.copy2(Path(target) / 'release' / name, stage / name)
    require(output('git', '-C', root, 'rev-parse', 'HEAD') == revision and
            not output('git', '-C', root, 'status', '--porcelain'), 'checkout changed during build')
    (stage / 'COMMIT').write_text(revision + '\n')
    cutover(stage, Path.home(), args.context, args.console, args.migrate_as, args.deploy)


if __name__ == '__main__':
    try:
        main()
    except (EOFError, OSError, RuntimeError, ValueError, KeyError, sqlite3.Error, subprocess.SubprocessError) as error:
        sys.exit(f'Upgrade stopped: {error}. Inspect the LaunchAgent and kj system status before retrying.')
