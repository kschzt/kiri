#!/usr/bin/env python3
"""Compile on workers that share nothing with this machine, and lose them. On Linux, with Podman.

    workers_elsewhere.py WORKER SDK_BIN NATIVELINK

The service and its workers are in containers of another distribution, which has no Rust and no C
compiler, on a network of their own that is slow. The small workspace of remote_runs.py has to come
out as plain Cargo makes it, also when a worker, its line or the service is lost during a long
compile. NATIVELINK is the program that nativelink.sh fetches.
"""
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from remote_workspace import FILES, Workspace, crates, reasons, told

worker, sdk, nativelink = (Path(p).resolve(strict=True) for p in sys.argv[1:4])
DIGEST = 'sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c'
# A registry gives an address only so much for nothing.
PLACES = 'public.ecr.aws/docker/library/debian', 'mirror.gcr.io/library/debian'
NAME = f'kiri-{os.getpid()}'
NET = '10.89.77'
# How many seconds a loss may cost beside the limit of a compile.
MORE = 120


def podman(*args, **more):
    done = subprocess.run(['podman', *map(str, args)], capture_output=True, text=True, **more)
    assert done.returncode == 0, (args, done.stderr)
    return done.stdout.strip()


def image():
    for place in PLACES:
        pull = subprocess.run(['podman', 'pull', '-q', f'{place}@{DIGEST}'], capture_output=True, text=True)
        if pull.returncode == 0:
            return f'{place}@{DIGEST}'
        print(pull.stderr.strip(), file=sys.stderr)
    raise SystemExit('no registry has the image')


IMAGE = image()


def files(name, size):
    return {'filesystem': {'content_path': f'/data/{name}', 'temp_path': f'/data/{name}-tmp',
                           'eviction_policy': {'max_bytes': size}}}


def service():
    """The store and the scheduler."""
    here = [{'instance_name': 'main'}]
    of = lambda **what: [{**here[0], **what}]
    listen = lambda port: {'http': {'socket_address': f'0.0.0.0:{port}', 'tcp_nodelay': True}}
    return {
        'stores': [{'name': 'cas', **files('cas', 10**10)}, {'name': 'ac', **files('ac', 10**9)}],
        'schedulers': [{'name': 's', 'simple': {}}],
        'servers': [
            {'name': 'clients', 'listener': listen(50051), 'services': {
                'cas': of(cas_store='cas'), 'ac': of(ac_store='ac'), 'bytestream': of(cas_store='cas'),
                'execution': of(cas_store='cas', scheduler='s'),
                'capabilities': of(remote_execution={'scheduler': 's'})}},
            {'name': 'workers', 'listener': listen(50052), 'services': {'worker_api': {'scheduler': 's'}}}]}


def runs(at):
    """A worker of the service at this address."""
    store = lambda kind: {'name': kind, 'grpc': {
        'instance_name': 'main', 'endpoints': [{'address': f'grpc://{at}:50051'}], 'store_type': kind}}
    fast = {'fast_slow': {'fast': files('fast', 5 * 10**9), 'fast_direction': 'get', 'slow': {'ref_store': {'name': 'cas'}}}}
    return {
        'stores': [store('cas'), store('ac'), {'name': 'files', **fast}],
        'workers': [{'local': {
            'worker_api_endpoint': {'uri': f'grpc://{at}:50052'}, 'cas_fast_slow_store': 'files',
            'upload_action_result': {'ac_store': 'ac'}, 'work_directory': '/data/actions', 'platform_properties': {}}}],
        'servers': []}


class Machine:
    """A container with an address of its own."""
    def __init__(self, folder, name, number, config, *more):
        self.name, self.at = f'{NAME}-{name}', f'{NET}.{number}'
        settings = folder / f'{name}.json5'
        settings.write_text(json.dumps(config))
        self.start = ['run', '-d', '--name', self.name, '--network', NAME, '--ip', self.at, '--cgroups=disabled',
                      '-v', f'{nativelink}:/nativelink:ro', '-v', f'{settings}:/config.json5:ro', *more,
                      IMAGE, 'sh', '-c', 'while :; do /nativelink /config.json5; sleep 1; done']
        podman(*self.start)

    def network(self, *command):
        pid = podman('inspect', '-f', '{{.State.Pid}}', self.name)
        podman('unshare', 'nsenter', '-t', pid, '-n', 'env', f'PATH=/usr/sbin:/sbin:{os.environ["PATH"]}', *command)

    def slow(self, delay):
        """Whoever asks it waits this many milliseconds longer. Podman's own relay brings what comes from
        the client by the inner interface."""
        for device in ('eth0', 'lo'):
            self.network('tc', 'qdisc', 'replace', 'dev', device, 'root', 'netem', 'delay', f'{delay / 2}ms',
                         'limit', 100_000)

    def compiles(self, crate):
        """Whether it runs a compiler for this crate now."""
        look = f'grep -lsz -x "[{crate[0]}]{crate[1:]}" /proc/[0-9]*/cmdline'  # Not itself.
        done = subprocess.run(['podman', 'exec', self.name, 'sh', '-c', look], capture_output=True, text=True)
        return bool(done.stdout)

    def kill(self):
        podman('kill', self.name)

    def cut(self):
        self.network('ip', 'link', 'set', 'eth0', 'down')

    def restart(self):
        """Only the program, which forgets what it was doing and keeps its files."""
        program = 'for p in /proc/[0-9]*; do [ "$(readlink $p/exe)" != /nativelink ] || kill -9 ${p#/proc/}; done'
        podman('exec', self.name, 'sh', '-c', program)

    def renew(self):
        podman('rm', '-f', self.name)
        podman(*self.start)


def round_trip(port):
    """Milliseconds until the service answers a ping of HTTP/2."""
    with socket.create_connection(('127.0.0.1', port), 10) as s:
        s.sendall(b'PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n' + bytes([0, 0, 0, 4, 0, 0, 0, 0, 0]))
        s.recv(1 << 16)  # Now there is a line up to the service.
        start = time.monotonic()
        s.sendall(bytes([0, 0, 8, 6, 0, 0, 0, 0, 0]) + b'kirikiri')
        got = b''
        while b'kirikiri' not in got:
            more = s.recv(1 << 16)
            assert more, 'the service closes the line'
            got += more
        return (time.monotonic() - start) * 1000


def say(text):
    print(f'workers elsewhere: {text}', flush=True)


def main(top, folder):
    podman('network', 'create', '--subnet', f'{NET}.0/24', NAME)
    central = Machine(folder, 'service', 2, service(), '-p', '127.0.0.1::50051')
    port = int(podman('port', central.name, '50051').rsplit(':', 1)[1])
    first = Machine(folder, 'first', 3, runs(central.at))
    has = podman('exec', first.name, 'sh', '-c', 'command -v cc gcc clang ld rustc cargo || true')
    assert not has, f'the worker has {has}'
    ws = Workspace(top, worker, sdk, f'grpc://127.0.0.1:{port}', 'main')

    delays = (1, 20)
    try:
        central.slow(1)
    except AssertionError as e:
        say(f'NO DELAYS, as this kernel has none: {e}')
        delays = (0,)
    for delay in delays:
        for machine in (central, first):
            if delay:
                machine.slow(delay)
        took = min(round_trip(port) for _ in range(5))
        assert delay <= took < delay + 10, f'{took} ms: the delay is on another line'
        ws.renew()
        start = time.monotonic()
        ws.compare()
        say(f'{took:.0f} ms away: all as here in {time.monotonic() - start:.0f} s')
    if any(delays):
        central.slow(1)

    # The loss comes a second after the compile has begun, so a third of it is long enough.
    long = FILES['long/src/lib.rs']
    third = long.replace('30_000_000', '10_000_000')
    assert third != long

    def lose(what, machine, how, wanted, source=third):
        """Lose this machine in the middle of a long compile."""
        FILES['long/src/lib.rs'] = source
        only = ws.renewed(['long', 'after'])
        code, messages, plain, _ = ws.build(only=only)
        assert code == 0, messages
        # Machines differ, so this one says how long a compile may take on a worker.
        limit = max(60, round(3 * ws.took))
        lost = threading.Event()

        def watch():
            until = time.monotonic() + limit
            while time.monotonic() < until:
                if any(m.compiles('long') for m in on):
                    time.sleep(1)
                    how(machine or next(m for m in on if m.compiles('long')))
                    return lost.set()
                time.sleep(0.2)
        watcher = threading.Thread(target=watch)
        watcher.start()
        code, remote_messages, remote, rows = ws.build(remote=True, only=only, KIRI_REMOTE_TIMEOUT=str(limit))
        watcher.join()
        ran, line = crates(rows, 'library_remote'), told(remote_messages)
        assert lost.is_set(), 'nothing was lost'
        assert code == 0 and [l for l in remote_messages if l not in line] == messages, remote_messages
        assert remote == plain, reasons(rows)
        assert ran == wanted and ws.took < limit + MORE, (what, ran, ws.took, reasons(rows))
        say(f'{what}: {ws.took:.0f} s, there {sorted(ran)}, {[r[1] for r in reasons(rows)]}')

    on = [first]
    lose('the only worker killed', first, Machine.kill, set())
    first.renew()
    lose('the only worker cut off', first, Machine.cut, set())
    first.renew()
    # All of it here, so that the answer comes after a longer silence than a store may have.
    lose('the service restarted', central, Machine.restart, {'long', 'after'}, long)
    second = Machine(folder, 'second', 4, runs(central.at))
    on.append(second)
    lose('one of two workers killed', None, Machine.kill, {'long', 'after'})


with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as top, tempfile.TemporaryDirectory() as folder:
    try:
        main(Path(top).resolve(), Path(folder))
    except BaseException:
        for name in ('service', 'first', 'second'):
            log = subprocess.run(['podman', 'logs', '--tail', '40', f'{NAME}-{name}'], capture_output=True, text=True)
            print(name, log.stdout, log.stderr, file=sys.stderr)
        raise
    finally:
        for name in ('service', 'first', 'second'):
            subprocess.run(['podman', 'rm', '-f', '-v', '-i', f'{NAME}-{name}'], capture_output=True)
        subprocess.run(['podman', 'network', 'rm', '-f', NAME], capture_output=True)
