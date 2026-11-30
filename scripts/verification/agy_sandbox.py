#!/usr/bin/env python3
"""Check the installed agy CLI against a local model fixture without using an account."""
import importlib.util
import json
from pathlib import Path
import shutil
import socketserver
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("agy_launcher", ROOT / "crates/sinomo-lm/src/agy/sandbox.py")
launcher = importlib.util.module_from_spec(spec)
spec.loader.exec_module(launcher)


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.names = [tool["name"] for entry in request.get("tools", [])
                             for tool in entry.get("functionDeclarations", [])]
        # Return a Sinomo tool request as model output, not a vendor function call.
        decision = json.dumps({"response_mode": "defer", "text": "",
                               "tool_calls": [{"tool": "read_file", "input": {"path": "a.txt"},
                                               "async": False, "summary": "Read a.txt"}],
                               "next_state": "waiting"})
        event = {"candidates": [{"content": {"role": "model", "parts": [{"text": decision}]},
                                 "finishReason": "STOP"}],
                 "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2, "totalTokenCount": 12}}
        body = b"data: " + json.dumps(event).encode() + b"\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def verify():
    agy = shutil.which("agy")
    if not agy:
        raise RuntimeError("install agy on the Linux test node")
    with tempfile.TemporaryDirectory() as tmp:
        scratch = Path(tmp)
        home = scratch / "account-home"
        home.mkdir()
        marker = scratch / "host-only"
        marker.write_text("outside guest")
        sock = scratch / "test.sock"
        env = {"HOME": "/home/agent", "PATH": "/bin", "GEMINI_API_KEY": "dummy",
               "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:8123"}
        with socketserver.ThreadingUnixStreamServer(str(sock), Fixture) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            def run(args, **kwargs):
                return subprocess.run(launcher.sandbox(agy, home, scratch, sock, args),
                                      env=env, capture_output=True, text=True, check=True, timeout=20, **kwargs)
            run(["/bin/sh", "-ec", 'test ! -e "$1"; test ! -e "$2"; test ! -S /var/run/docker.sock; '
                 'test ! -d /sys; test ! -d /usr/bin; test ! -e /home/agent/.gemini/antigravity-cli/antigravity-oauth-token; '
                 'echo kept > "$HOME/continuity"; echo transient > /work/transient', "sh", str(marker), str(ROOT)])
            run(["/bin/sh", "-ec", 'read -r value < "$HOME/continuity"; test "$value" = kept; test ! -e /work/transient'])
            result = run(["/bin/agy", "--agent", "sinomo-model", "--disable-slash-commands",
                          "--input-format", "stream-json", "--output-format", "stream-json",
                          "--settings", '{"modelProvider":"gemini","toolPermission":"strict"}',
                          "--print-timeout", "10s"],
                         input=json.dumps({"event": "user", "message": {"content": "Ask Sinomo to read a.txt."}}) + "\n")
            events = [json.loads(line) for line in result.stdout.splitlines()]
            terminal = events[-1]["result"]
            assert terminal["status"] == "SUCCESS"
            assert json.loads(terminal["response"])["tool_calls"][0]["tool"] == "read_file"
            assert terminal["usage"]["output_tokens"] == 2
            assert set(server.names) <= {"manage_task"}, server.names
            server.shutdown()
        with launcher.Relay(str(scratch / "proxy.sock"), launcher.Forward) as relay:
            threading.Thread(target=relay.serve_forever, daemon=True).start()
            cmd = launcher.sandbox(agy, home, scratch, scratch / "proxy.sock", [
                "/bin/sh", "-ec", r"printf 'CONNECT 127.0.0.1:443 HTTP/1.1\r\n\r\n' | /bin/socat - TCP:127.0.0.1:8123,retry=5,interval=0.05"])
            response = subprocess.run(cmd, env=env, capture_output=True, text=True, check=True, timeout=5)
            assert "403 Forbidden" in response.stdout
            relay.shutdown()
    print("Passed: host workspace hidden, private profile retained, fresh workspace, isolated agy turn, tool handoff, host-loopback proxy denial.")


if __name__ == "__main__":
    verify()
