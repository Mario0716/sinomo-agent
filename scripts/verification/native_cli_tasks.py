#!/usr/bin/env python3
"""Exercise installed vendor CLIs against loopback model fixtures and Sinomo's originating workspace tools."""
import argparse
import base64
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import threading
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PROOF = "sinomo-delegation-file-proof"


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def json_response(self, response):
        body = json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        # Codex can try WebSockets before falling back to a Responses SSE stream.
        if self.path.split("?")[0].endswith("/accounts/check"):
            self.json_response({"accounts":[{"id":"fixture","workspace_backend_origin":"https://chatgpt.com",
                                            "account_routing_override":"NO_CONSTRAINT"}]})
        elif self.headers.get("Upgrade"):
            self.send_error(426)
        else:
            self.send_error(404)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        if self.path.endswith("/deviceauth/usercode"):
            return self.json_response({"device_auth_id":"fixture", "user_code":"TEST-1234", "interval":"1"})
        if self.path.endswith("/deviceauth/token"):
            return self.json_response({"authorization_code":"fixture", "code_challenge":"challenge", "code_verifier":"test"})
        if self.path == "/oauth/token":
            def segment(value):
                return base64.urlsafe_b64encode(json.dumps(value).encode()).rstrip(b"=").decode()
            claims = {"email":"fixture@example.test", "exp": int(time.time()) + 3600,
                      "https://api.openai.com/auth":{"chatgpt_plan_type":"plus","chatgpt_account_id":"fixture"}}
            token = ".".join([segment({"alg":"none","typ":"JWT"}), segment(claims), "Zml4dHVyZQ"])
            return self.json_response({"token_type":"Bearer","access_token":token,"id_token":token,
                                       "refresh_token":"loopback-test","expires_in":3600})
        request = json.loads(raw)
        if "count_tokens" in self.path:
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"input_tokens":64}')
            return
        data = json.dumps(request)
        # The proof is returned by the parent's read_file tool. It never appears in the task.
        read = PROOF in data
        self.server.calls.append((self.path, read))
        if self.path.endswith("/responses"):
            offered = request.get("tools", [])
            namespace = next((t for t in offered if t.get("name") == "sinomo"), {})
            names = {t.get("name") for t in offered}
            if ([t.get("name") for t in namespace.get("tools", [])] != ["read_file"]
                    or names != {"sinomo"}):
                self.server.errors.append(sorted(str(name) for name in names))
                self.send_error(400, "Unexpected Codex tools")
                return
            item = ({"type":"message","id":"answer","role":"assistant","phase":"final_answer",
                     "content":[{"type":"output_text","text":PROOF}]} if read else
                    {"type":"function_call","namespace":"sinomo","name":"read_file","call_id":"call_fixture",
                     "arguments":json.dumps({"path":"proof.txt"})})
            response_id = "response_final" if read else "response_tool"
            events = [{"type":"response.created","response":{"id":response_id}},
                      {"type":"response.output_item.done","item":item},
                      {"type":"response.completed","response":{"id":response_id,"status":"completed",
                        "usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}}]
            body = b"".join(b"data: "+json.dumps(e).encode()+b"\n\n" for e in events)
        elif "contents" in request:
            decl = {f["name"]: f for t in request.get("tools", []) for f in t.get("functionDeclarations", t.get("function_declarations", []))}
            name = "call_mcp_tool"
            args = {"ServerName":"sinomo", "ToolName":"read_file", "Arguments":{"path":"proof.txt"}}
            if not read and name not in decl:
                names = [n for n in decl if n.endswith("read_file")]
                if not names:
                    self.send_error(400, "Missing MCP tool")
                    self.server.errors.append(list(decl))
                    return
                name, args = names[0], {"path":"proof.txt"}
            part = {"text":PROOF} if read else {"functionCall":{"name":name,"args":args}}
            obj={"candidates":[{"content":{"role":"model","parts":[part]},"finishReason":"STOP"}],
                 "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":2,"totalTokenCount":12}}
            body = b"data: "+json.dumps(obj).encode()+b"\n\n"
        else:
            name=next((t["name"] for t in request.get("tools",[]) if t["name"].endswith("read_file")),None)
            if not read and not name:
                self.server.errors.append([t.get("name") for t in request.get("tools",[])])
                self.send_error(400,"Missing Claude MCP tool")
                return
            block=({"type":"text","text":PROOF} if read else
                   {"type":"tool_use","id":"toolu_fixture","name":name,"input":{"path":"proof.txt"}})
            msg={"id":"msg_fixture","type":"message","role":"assistant","model":request.get("model"),"content":[block],
                 "stop_reason":"end_turn" if read else "tool_use","stop_sequence":None,
                 "usage":{"input_tokens":10,"output_tokens":2}}
            events=[{"type":"message_start","message":{**msg,"content":[],"stop_reason":None}},
                    {"type":"content_block_start","index":0,"content_block":{**block,**({"text":""} if read else {"input":{}})}},
                    {"type":"content_block_delta","index":0,"delta":({"type":"text_delta","text":PROOF} if read else
                         {"type":"input_json_delta","partial_json":json.dumps(block["input"])})},
                    {"type":"content_block_stop","index":0},
                    {"type":"message_delta","delta":{"stop_reason":msg["stop_reason"],"stop_sequence":None},"usage":{"output_tokens":2}},
                    {"type":"message_stop"}]
            body=b"".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n".encode() for e in events) if request.get("stream") else json.dumps(msg).encode()
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream" if body.startswith((b"data:",b"event:")) else "application/json")
        self.send_header("Content-Length",str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class ParentAgent(BaseHTTPRequestHandler):
    """Ollama-compatible fixture that selects the delegate through the normal agent loop."""
    def log_message(self, *_):
        pass

    def do_POST(self):
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        if self.server.step == 0:
            call = {"action": "list"}
        elif self.server.step == 1:
            assert self.server.account.encode() in raw, "delegate account discovery did not reach the parent"
            call = {"action": "run", "account_id": self.server.account, "tools": ["read_file"],
                    "task": "Use the Sinomo read_file tool to read proof.txt and return its contents."}
        else:
            assert PROOF.encode() in raw, "delegate result did not reach the parent"
            call = None
        self.server.step += 1
        decision = {"response_mode": "answer" if call is None else "defer",
                    "text": PROOF if call is None else "",
                    "tool_calls": [] if call is None else [
                        {"tool": "delegate_provider_task", "input": call, "async": False, "summary": "Use the delegated agent"}],
                    "next_state": "listening" if call is None else "waiting"}
        content = json.dumps(decision)
        response = {"id": "fixture", "status": "completed", "model": "fixture",
                    "output": [{"type": "message", "role": "assistant",
                                "content": [{"type": "output_text", "text": content}]}],
                    "usage": {"input_tokens": 10, "output_tokens": 5}}
        streaming = json.loads(raw).get("stream")
        body = (b"data: " + json.dumps({"type": "response.output_text.delta", "delta": content}).encode()
                + b"\n\ndata: " + json.dumps({"type": "response.completed", "response": response}).encode()
                + b"\n\n") if streaming else json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream" if streaming else "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary",type=Path,default=Path("target/debug/sinomo"))
    parser.add_argument("--provider",choices=["agy","claude-code-agent","codex-agent"],required=True)
    opts=parser.parse_args()
    if not os.environ.get("SINOMO_VERIFY_NATIVE_NETNS"):
        os.execvpe("unshare",["unshare","-Urnm",sys.executable,__file__,*sys.argv[1:]],
                   {**os.environ,"SINOMO_VERIFY_NATIVE_NETNS":"1"})
    for args in (["link","set","lo","up"],["link","add","fixture0","type","dummy"],
                 ["addr","add","10.99.0.11/24","dev","fixture0"],["link","set","fixture0","up"]):
        subprocess.run(["ip",*args],check=True)
    binary=opts.binary.resolve()
    program={"agy":"agy","claude-code-agent":"claude","codex-agent":"codex"}[opts.provider]
    vendor=shutil.which(program)
    if not vendor:
        raise RuntimeError(f"Install {program} to run this verifier")
    with tempfile.TemporaryDirectory(prefix="sinomo-native-cli-") as tmp, ThreadingHTTPServer(("127.0.0.1",0),Model) as server:
        root=Path(tmp)
        base=f"http://127.0.0.1:{server.server_port}"
        server.calls,server.errors=[],[]
        threading.Thread(target=server.serve_forever,daemon=True).start()
        bin_dir=root/"bin"
        bin_dir.mkdir()
        wrapper=bin_dir/program
        # Point the vendor CLIs at local test endpoints. Codex completes its native
        # device login against the fixture issuer, which supplies synthetic credentials.
        wrapper.write_text(f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args=sys.argv[1:]
if args in (["auth","login"],["acp","--login"]): sys.exit(0)
if args==["auth","status","--json"]: print(json.dumps({{"loggedIn":True,"authMethod":"claude.ai","email":"fixture@example.test"}}));sys.exit(0)
if args[:1]==["--settings"]: sys.exit(1)
assert 'GEMINI_API_KEY' not in os.environ and 'ANTHROPIC_API_KEY' not in os.environ
if {program!r}=="codex":
    if "--device-auth" in args:
        args.extend(["--experimental_issuer", {base!r}])
    else:
        args.extend(["-c", 'openai_base_url="'+{base!r}+'/v1"', "-c", 'chatgpt_base_url="'+{base!r}+'"',
                     "-c", 'model="gpt-5.4"', "--disable", "enable_request_compression"])
elif {program!r}=="agy":
    index=args.index("--settings")+1
    settings=json.loads(args[index]);settings["modelProvider"]="gemini";args[index]=json.dumps(settings)
    os.environ.update(GEMINI_API_KEY="fixture",GOOGLE_GEMINI_BASE_URL={base!r})
else:
    os.environ.update(ANTHROPIC_API_KEY="fixture",ANTHROPIC_BASE_URL={base!r},CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1")
os.execv({vendor!r},[{vendor!r},*args])
""")
        wrapper.chmod(0o755)
        workspace=root/"workspace"
        workspace.mkdir()
        (workspace/"proof.txt").write_text(PROOF)
        env={**os.environ,"SINOMO_DATA_DIR":str(root/"data"),"PATH":str(bin_dir)+os.pathsep+os.environ["PATH"],"SINOMO_DISABLE_IROH":"1"}
        def run(*args,timeout=45):
            return subprocess.run([str(binary),*args],cwd=workspace,env=env,text=True,capture_output=True,timeout=timeout)
        subprocess.run([str(binary),"cluster","init","--name","delegate-fixture"],env=env,cwd=workspace,check=True,stdout=subprocess.DEVNULL)
        with socket.socket() as chooser:
            chooser.bind(("127.0.0.1",0))
            port=chooser.getsockname()[1]
        daemon=subprocess.Popen([str(binary),"daemon","run","--host","127.0.0.1","--port",str(port),"--no-port-fallback"],env=env,cwd=workspace,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        try:
            deadline=time.monotonic()+30
            while True:
                status=run("vault","list",timeout=6)
                if status.returncode==0:
                    break
                if daemon.poll() is not None or time.monotonic()>deadline:
                    raise RuntimeError("Fixture daemon failed to start: "+status.stderr)
                time.sleep(.25)
            login=run("providers","auth",opts.provider,"--account","fixture")
            assert login.returncode==0,login.stderr
            result=run("providers","delegate",opts.provider,"--account","fixture","--tools","read_file","--task",
                       "Use the Sinomo read_file tool to read proof.txt and return its contents.",timeout=65)
            assert result.returncode==0,(result.stderr,server.calls,server.errors)
            completed = json.loads(result.stdout)
            assert completed["text"].strip()==PROOF,(result.stdout,server.calls,server.errors)
            assert any(read for _,read in server.calls),server.calls
            if program == "codex":
                assert completed["usage"]["input_tokens"] > 0 and completed["usage"]["output_tokens"] > 0
            account = completed["account_id"]
            with ThreadingHTTPServer(("127.0.0.1", 11434), ParentAgent) as parent:
                parent.step, parent.account = 0, account
                threading.Thread(target=parent.serve_forever, daemon=True).start()
                try:
                    agent = run("agent", "run", "--provider", "ollama", "--model", "fixture",
                                "--prompt", "Ask the linked CLI agent to inspect proof.txt.", timeout=75)
                    assert agent.returncode == 0 and PROOF in agent.stdout, (agent.stderr, agent.stdout)
                    assert parent.step == 3, parent.step
                finally:
                    parent.shutdown()
            print(f"{program} executed a Sinomo tool read and returned the originating workspace's contents.")
        finally:
            daemon.terminate()
            try:
                daemon.wait(8)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
            server.shutdown()


if __name__=="__main__":
    main()
