"""Linux process and secret handling for start-local.sh. No daemonization outside the guard."""
import contextlib
import fcntl
import json
import os
from pathlib import Path
import secrets
import select
import signal
import stat
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CONFIG = Path.home() / '.config/tern-companion'
RUN = Path(os.environ.get('XDG_RUNTIME_DIR', CONFIG)) / 'tern-companion'
WORKER = [os.environ.get('TERN_STT_PYTHON', sys.executable), str(ROOT / 'stt-worker/gigaam_server.py'), '--preload']
BROKER = [str(ROOT / 'target/release/tern-companion')]


def private_dir(path):
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    if path.is_symlink() or path.owner() != Path.home().owner():
        raise SystemExit(f'Unsafe directory: {path}')
    path.chmod(0o700)


def write_secret(path, value):
    if path.is_symlink():
        raise SystemExit(f'Refusing symlink: {path}')
    with tempfile.NamedTemporaryFile(dir=CONFIG, delete=False) as tmp:
        tmp.write(value.encode('ascii'))
    os.replace(tmp.name, path)


def token(path, rotate=False):
    if rotate or not path.exists():
        write_secret(path, secrets.token_hex(24))
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_nlink != 1:
        raise SystemExit(f'Unsafe token file: {path}')
    path.chmod(0o600)
    raw = path.read_bytes().removesuffix(b'\n')
    if len(raw) < 32 or not all(33 <= b <= 126 for b in raw):
        raise SystemExit(f'Invalid token file: {path}')
    return raw.decode('ascii')


def birth(pid):
    # /proc/PID/stat field 22, after the parenthesized comm (which can contain spaces).
    return Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]


@contextlib.contextmanager
def child(name, argv, ready, env=None):
    path = RUN / f'{name}.pid'
    proc = subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
    try:
        path.write_text(f'{proc.pid} {birth(proc.pid)}\n')
        if not select.select([proc.stdout], [], [], 60)[0] or ready not in proc.stdout.readline():
            raise SystemExit(f'{name} failed to start')
        yield proc
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        proc.stdout.close()
        path.unlink(missing_ok=True)


def stop():
    # pidfd pins the process across the identity check and the signal, even on PID reuse.
    with contextlib.ExitStack() as stack:
        handles = []
        for name, argv in [('broker', BROKER), ('worker', WORKER)]:
            path = RUN / f'{name}.pid'
            if not path.exists():
                continue
            pid, started = path.read_text().split()
            pid = int(pid)
            try:
                fd = os.pidfd_open(pid)
                stack.callback(os.close, fd)
                cmd = Path(f'/proc/{pid}/cmdline').read_bytes().rstrip(b'\0').split(b'\0')
                if name == 'broker' and cmd[-1:] == [b'--pair']:
                    cmd.pop()
                if birth(pid) != started or cmd[-len(argv):] != list(map(os.fsencode, argv)):
                    raise SystemExit(f'Stale or foreign PID: {path}; no signals sent')
                handles.append(fd)
            except (ProcessLookupError, FileNotFoundError):
                continue
        for fd in handles:
            with contextlib.suppress(ProcessLookupError):
                signal.pidfd_send_signal(fd, signal.SIGTERM)
        for fd in handles:
            if not select.select([fd], [], [], 15)[0]:
                raise SystemExit('Shutdown timed out')


def serve(pair, rotate):
    private_dir(CONFIG)
    private_dir(RUN)
    with (RUN / 'launch.lock').open('a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise SystemExit('Already running; use --stop first')
        if not os.access(BROKER[0], os.X_OK):
            raise SystemExit('Missing target/release/tern-companion; build it first')
        pairing = CONFIG / 'pairing-token'
        code_file = CONFIG / 'pairing-code'
        with child('worker', WORKER, b'127.0.0.1:7391'), contextlib.ExitStack() as cleanup:
            env = dict(os.environ, TERN_COMPANION_TOKEN=token(CONFIG / 'token', rotate))
            broker = BROKER.copy()
            if pair:
                env['TERN_PAIRING_TOKEN'] = token(pairing, rotate=True)
                cleanup.callback(pairing.unlink, missing_ok=True)
                code = f'{secrets.randbelow(1_000_000):06d}'
                write_secret(code_file, code)
                cleanup.callback(code_file.unlink, missing_ok=True)
                env['TERN_COMPANION_PAIRING_CODE'] = code
                broker.append('--pair')
            with child('broker', broker, b'127.0.0.1:7390', env):
                data = subprocess.check_output(['curl', '-q', '--noproxy', '*', '--max-time', '5',
                                                '-sf', 'http://127.0.0.1:7390/v1/health'])
                health = json.loads(data)
                if not (health['ok'] and health['stt']['ok'] and health['stt']['loaded']):
                    raise SystemExit('Companion/STT is not ready')
                print(f"Ready: 127.0.0.1:7390; token: {CONFIG / 'token'}", flush=True)
                if pair:
                    print(f'Pair code: {code[:3]}-{code[3:]}', flush=True)
                    print(f'Pair link: tern://cockpit-pair?code={code}', flush=True)
                # Wait for either service; context managers reap both and remove their PID files.
                event = os.waitid(os.P_ALL, 0, os.WEXITED | os.WNOWAIT)
                if event.si_status not in (0, signal.SIGTERM):
                    raise SystemExit('A companion service exited unexpectedly')


if __name__ == '__main__':
    if sys.argv[1:] == ['--broker']:
        # Service mode: load only after guard admission, never into unit args or logs.
        private_dir(CONFIG)
        os.environ.pop('TERN_PAIRING_TOKEN', None)
        os.environ.pop('TERN_COMPANION_PAIRING_CODE', None)
        os.environ['TERN_COMPANION_TOKEN'] = token(CONFIG / 'token')
        os.execv(BROKER[0], [*BROKER, '--control'])
    elif '--stop' in sys.argv:
        stop()
    else:
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
        with contextlib.suppress(KeyboardInterrupt):
            serve('--pair' in sys.argv, '--rotate-token' in sys.argv)
