"""Linux launcher embedded in sinomo-lm. Only the account home survives a turn."""
import contextlib
import fcntl
import ipaddress
import os
from pathlib import Path
import re
import selectors
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading

# Exact TLS origins used by the official login and model services.
HOSTS = (
    "accounts.google.com", "oauth2.googleapis.com", "www.googleapis.com",
    "cloudcode-pa.googleapis.com", "daily-cloudcode-pa.googleapis.com",
    "generativelanguage.googleapis.com", "antigravity.google", "antigravity.google.com",
)
BWRAP = "/usr/bin/bwrap"
SH = "/bin/sh"
SOCAT = "/usr/bin/socat"
ISOLATE = [BWRAP, "--unshare-user", "--unshare-all", "--disable-userns",
           "--assert-userns-disabled", "--cap-drop", "ALL", "--new-session", "--die-with-parent"]
AGENT = """---
name: sinomo-model
description: Return model responses and proposed Sinomo tool calls.
mainAgent: true
subagent: false
tools: []
inheritMcp: false
inheritCustomizations: false
excludeDefaultComponents: true
commandExecutionPolicy: "off"
---
Return workspace tool requests as response data. Sinomo executes them and supplies the results.
"""


def library_bindings(agy):
    # Run the distribution's ldd in a throwaway namespace. Only loader files
    # identified there are exposed to the actual provider, never a host tree.
    args = list(ISOLATE)
    for directory in ("/bin", "/usr/bin", "/lib", "/lib64", "/usr/lib", "/usr/lib64"):
        if os.path.isdir(directory):
            args += ["--ro-bind", directory, directory]
    args += ["--ro-bind", agy, "/app/agy", "--proc", "/proc", "--dev", "/dev",
             "--", "/usr/bin/ldd", SH, SOCAT, "/app/agy"]
    listing = subprocess.check_output(args, env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"},
                                      text=True, timeout=10)
    libraries = set()
    for line in listing.splitlines():
        if "=> not found" in line:
            raise RuntimeError("Missing agy runtime library: " + line.strip())
        for item in line.split():
            if item.startswith("/") and not item.endswith(":"):
                library = Path(item)
                if not re.fullmatch(r"[A-Za-z0-9_.+-]+\.so(?:\.[0-9]+)*", library.name):
                    raise RuntimeError("Unexpected loader dependency: " + item)
                if not any(library.resolve().is_relative_to(Path(root).resolve())
                           for root in ("/lib", "/lib64", "/usr/lib", "/usr/lib64")):
                    raise RuntimeError("Dependency outside system library roots: " + item)
                libraries.add(item)
    result = []
    for item in sorted(libraries):
        result += ["--ro-bind", item, item]
    return result


class Relay(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        # Never log payloads or credentials. The failed stream closes and the
        # CLI surfaces the provider's connection failure to Sinomo.
        pass

    def __init__(self, *args, **kwargs):
        self.slots = threading.BoundedSemaphore(16)
        super().__init__(*args, **kwargs)

    def process_request(self, request, address):
        if self.slots.acquire(blocking=False):
            try:
                super().process_request(request, address)
            except BaseException:
                self.slots.release()
                raise
        else:
            self.shutdown_request(request)

    def process_request_thread(self, request, address):
        try:
            super().process_request_thread(request, address)
        finally:
            self.slots.release()


class Forward(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(10)
        header = bytearray()
        # Read only through the end of the CONNECT header, leaving subsequent TLS
        # bytes on the socket. Never interpret guest input as a URL or shell command.
        while not header.endswith(b"\r\n\r\n") and len(header) < 8192:
            byte = self.request.recv(1)
            if not byte:
                return
            header.extend(byte)
        first = bytes(header).split(b"\r\n", 1)[0]
        match = re.fullmatch(rb"CONNECT ([a-z0-9.-]+):443 HTTP/1\.[01]", first)
        if not header.endswith(b"\r\n\r\n") or not match or match[1].decode() not in HOSTS:
            self.request.sendall(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
            return
        upstream = None
        for family, kind, proto, _, address in socket.getaddrinfo(
                match[1].decode(), 443, type=socket.SOCK_STREAM):
            if not ipaddress.ip_address(address[0]).is_global:
                continue
            try:
                upstream = socket.socket(family, kind, proto)
                upstream.settimeout(10)
                upstream.connect(address)
                break
            except OSError:
                upstream.close()
                upstream = None
        if upstream is None:
            return
        with upstream, selectors.DefaultSelector() as sel:
            self.request.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            upstream.settimeout(60)
            self.request.settimeout(60)
            sel.register(upstream, selectors.EVENT_READ, self.request)
            sel.register(self.request, selectors.EVENT_READ, upstream)
            while sel.get_map():
                for key, _ in sel.select():
                    chunk = key.fileobj.recv(65536)
                    if chunk:
                        key.data.sendall(chunk)
                    else:
                        sel.unregister(key.fileobj)
                        key.data.shutdown(socket.SHUT_WR)


def sandbox(agy, home, scratch, sock, args):
    hosts = scratch / "hosts"
    hosts.write_text("127.0.0.1 localhost\n")
    agent = scratch / "agent.md"
    agent.write_text(AGENT)
    cmd = ISOLATE + library_bindings(agy)
    for src, dst in [(agy, "/bin/agy"), (SH, "/bin/sh"), (SOCAT, "/bin/socat"),
                     (hosts, "/etc/hosts")]:
        cmd += ["--ro-bind", src, dst]
    for ca in ("/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt"):
        if Path(ca).is_file():
            cmd += ["--ro-bind", ca, "/etc/ssl/certs/ca-certificates.crt"]
            break
    else:
        raise RuntimeError("No system CA bundle for provider TLS")
    cmd += ["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
            "--tmpfs", "/work", "--chdir", "/work", "--bind", home, "/home/agent",
            "--ro-bind", agent, "/work/.agents/agents/sinomo-model.md"]
    # Use a guest-only global agent directory to make selection independent of
    # workspace trust. Do not follow account-created symlinks to build host paths.
    cmd += ["--tmpfs", "/home/agent/.gemini/config/agents",
            "--ro-bind", agent, "/home/agent/.gemini/config/agents/sinomo-model.md"]
    cmd += ["--ro-bind", sock, "/run/provider.sock", "--remount-ro", "/", "--", SH, "-ec",
            '/bin/socat TCP4-LISTEN:8123,bind=127.0.0.1,reuseaddr,fork UNIX-CONNECT:/run/provider.sock &\nexec "$@"',
            "sh", *args]
    return cmd


def observed_identity(cmd, env, sock_path):
    # The supported status line receives public session metadata. Return only the
    # signed-in email; do not persist the payload, which also contains local paths.
    import json
    import pty
    import select
    import time
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(sock_path))
        listener.listen(1)
        master, slave = pty.openpty()
        try:
            child = subprocess.Popen(cmd, env=env, stdin=slave, stdout=slave, stderr=slave)
            try:
                deadline = time.monotonic() + 10
                while child.poll() is None and time.monotonic() < deadline:
                    readable, _, _ = select.select([master, listener], [], [], 0.25)
                    if listener in readable:
                        conn, _ = listener.accept()
                        with conn:
                            raw = bytearray()
                            while len(raw) <= 131072:
                                remaining = deadline - time.monotonic()
                                if remaining <= 0:
                                    return 1
                                conn.settimeout(min(2, remaining))
                                chunk = conn.recv(8192)
                                if not chunk:
                                    break
                                raw.extend(chunk)
                            if len(raw) <= 131072:
                                try:
                                    payload = json.loads(raw)
                                except (ValueError, UnicodeError):
                                    return 1
                                email = payload.get("email") if isinstance(payload, dict) else None
                                if isinstance(email, str) and 0 < len(email) <= 320 and "@" in email and not any(c.isspace() or ord(c) < 32 for c in email):
                                    print(email, flush=True)
                                    return 0
                    if master in readable:
                        os.read(master, 8192)
                return 1
            finally:
                child.kill()
                child.wait()
        finally:
            os.close(master)
            os.close(slave)


def record_login(ready):
    import uuid
    pending = ready.with_suffix(".next")
    pending.write_text(uuid.uuid4().hex)
    os.replace(pending, ready)


def main():
    account, agy, operation, *args = sys.argv[1:]
    account = Path(account)
    home = account / "home"
    ready = account / "signed-in"
    os.umask(0o077)
    if operation == "login":
        home.mkdir(parents=True, exist_ok=True, mode=0o700)
    elif not ready.is_file():
        raise RuntimeError("Sign in to this Sinomo account with sinomo providers auth agy")
    with (account / "lock").open("a") as lock:
        # agy owns its profile, including token rotation. Never run concurrent
        # writers against the same account home.
        fcntl.flock(lock, fcntl.LOCK_EX)
        if operation == "link-generation":
            # Older successful logins used an empty Sinomo-owned marker.
            if ready.read_bytes() == b"":
                record_login(ready)
            return 0
        with tempfile.TemporaryDirectory(prefix="sinomo-agy-") as tmp, contextlib.ExitStack() as stack:
            scratch = Path(tmp)
            sock = scratch / "relay.sock"
            relay = stack.enter_context(Relay(str(sock), Forward))
            threading.Thread(target=relay.serve_forever, daemon=True).start()
            env = {"PATH": "/bin", "HOME": "/home/agent", "TERM": os.environ.get("TERM", "dumb"),
                   "LANG": "C", "HTTPS_PROXY": "http://127.0.0.1:8123",
                   "https_proxy": "http://127.0.0.1:8123", "AGY_CLI_FORCE_FILE_TOKEN_STORAGE": "1",
                   "ANTIGRAVITY_REMOTE_OOB_AUTH": "1", "DBUS_SESSION_BUS_ADDRESS": "disabled:"}
            if operation == "identity":
                import json
                sink = scratch / "identity.sock"
                settings = {"statusLine": {"type": "command", "command": "/bin/socat -u STDIN UNIX-CONNECT:/run/identity.sock"}}
                cmd = sandbox(agy, home, scratch, sock, ["/bin/agy", "--settings", json.dumps(settings)])
                idx = cmd.index("--remount-ro")
                cmd[idx:idx] = ["--ro-bind", str(sink), "/run/identity.sock"]
                return observed_identity(cmd, env, sink)
            if operation == "login":
                ready.unlink(missing_ok=True)
            code = subprocess.call(sandbox(agy, home, scratch, sock, ["/bin/agy", *args]), env=env)
            if code == 0 and operation == "login":
                record_login(ready)
            return code


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
        sys.exit(f"Antigravity isolation failed: {exc}")
