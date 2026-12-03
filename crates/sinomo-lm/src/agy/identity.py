"""Read public session identity through the official CLI status-line hook."""
import json
import os
import pty
import select
import shlex
import signal
import socket
import subprocess
import sys
import time
from pathlib import Path


def identity(executable):
    path = Path.cwd() / "identity.sock"
    emit = "/usr/bin/socat -u STDIN " + shlex.quote("UNIX-CONNECT:" + str(path))
    settings = json.dumps({"statusLine": {"type": "command", "command": emit}})
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(path))
        listener.listen(1)
        master, slave = pty.openpty()
        try:
            cli = subprocess.Popen([executable, "--settings", settings], stdin=slave,
                                   stdout=slave, stderr=slave, start_new_session=True)
            try:
                deadline = time.monotonic() + 8
                while cli.poll() is None and time.monotonic() < deadline:
                    ready, _, _ = select.select([master, listener], [], [], 0.25)
                    if listener in ready:
                        connection, _ = listener.accept()
                        with connection:
                            payload = bytearray()
                            while len(payload) < 131072:
                                remaining = deadline - time.monotonic()
                                if remaining <= 0:
                                    return
                                connection.settimeout(min(remaining, 1))
                                chunk = connection.recv(8192)
                                if not chunk:
                                    value = json.loads(payload).get("email")
                                    if isinstance(value, str) and len(value) <= 320:
                                        print(value, flush=True)
                                    return
                                payload.extend(chunk)
                    if master in ready:
                        os.read(master, 8192)
            finally:
                try:
                    os.killpg(cli.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                cli.wait()
        finally:
            os.close(master)
            os.close(slave)


identity(sys.argv[1])
