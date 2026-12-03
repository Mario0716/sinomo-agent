#!/usr/bin/env python3
"""Synthetic vendor CLI for the daemon's native-login and MCP integration test."""
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys

args = sys.argv[1:]
claude = Path(sys.argv[0]).name == "claude"
codex = Path(sys.argv[0]).name == "codex"
home = Path.home()
login = home / "fixture-login"
assert not any(key in os.environ for key in ("ANTHROPIC_API_KEY", "GOOGLE_API_KEY",
                                             "CLAUDE_CODE_OAUTH_TOKEN", "OPENAI_API_KEY", "CODEX_API_KEY", "SINOMO_DATA_DIR"))
assert home.name == "home"
assert home.parent.parent.name == "accounts" or (
    home.parent.parent.name == "revisions" and home.parents[3].name == "accounts"
)
if claude:
    assert Path(os.environ["CLAUDE_CONFIG_DIR"]).parent == home
elif codex:
    assert Path(os.environ["CODEX_HOME"]) == home / ".codex"
    assert 'cli_auth_credentials_store="file"' in args
    if "--device-auth" in args:
        print("Open \x1b[94mhttps://example.test/login\x1b[0m and enter CODE-1234.", flush=True)
        import time
        for _ in range(200):
            if (home/"device-approved").is_file():
                break
            time.sleep(.05)
        else:
            sys.exit("Device approval timed out")
        login.write_text("signed in")
        sys.exit(0)
    assert "app-server" in args and "--stdio" in args
    for line in sys.stdin:
        q = json.loads(line)
        def emit(value):
            print(json.dumps(value), flush=True)
        def respond(value):
            emit({"id":q["id"],"result":value})
        def notify(method, **params):
            emit({"method":method,"params":{"threadId":"thread","turnId":"turn",**params}})
        def tool(i, name):
            emit({"id":i,"method":"item/tool/call","params":{"threadId":"thread","turnId":"turn",
                  "namespace":"sinomo","tool":name,"callId":str(i),"arguments":{}}})
        def finish(answer):
            notify("item/completed",item={"type":"agentMessage","phase":"final_answer","text":answer})
            notify("thread/tokenUsage/updated",tokenUsage={"total":{"inputTokens":4,"outputTokens":2}})
            notify("turn/completed",turn={"id":"turn","status":"completed"})
        method = q.get("method")
        if method == "initialize":
            respond({"userAgent":"fixture"})
        elif method == "initialized":
            pass
        elif method == "account/read":
            respond({"account":{"type":"chatgpt","email":"fixture@example.test"} if login.exists() else None,
                     "workspaceRouting":{"chatgptAccountId":login.read_text() if login.exists() else None}})
        elif method == "thread/start":
            p = q["params"]
            assert p["ephemeral"] and p["environments"] == [] and p["approvalPolicy"] == "never" and p["sandbox"] == "read-only"
            namespaces = p["dynamicTools"]
            assert not namespaces or [t["name"] for t in namespaces] == ["sinomo"]
            tools = [t["name"] for ns in namespaces for t in ns["tools"]]
            envs = ["local"] if (home/"attached-environment").exists() else []
            respond({"modelProvider":"openai","thread":{"id":"thread","environments":envs},"approvalPolicy":"never","sandbox":{"type":"readOnly"}})
        elif method == "mcpServerStatus/list":
            respond({"data":[],"nextCursor":None})
        elif method == "turn/start":
            assert q["params"]["environments"] == []
            task = q["params"]["input"][0]["text"]
            respond({"turn":{"id":"turn"}})
            if tools:
                assert tools == ["cluster_status"]
                tool(101, "other_tool")
            else:
                finish(task)
        elif q["id"] == 101:
            assert not q["result"]["success"]
            tool(102, "cluster_status")
        elif q["id"] == 102:
            assert q["result"]["success"]
            finish(task+" "+q["result"]["contentItems"][0]["text"])
        else:
            raise AssertionError("unexpected request")
    sys.exit(0)
else:
    assert os.environ["AGY_CLI_FORCE_FILE_TOKEN_STORAGE"] == "1"

if args in (["acp", "--login"], ["auth", "login"]):
    print("Open https://example.test/login and paste the confirmation code.", flush=True)
    assert input() == "fixture-code"
    login.write_text("signed in")
elif claude and args == ["auth", "status", "--json"]:
    print(json.dumps({"loggedIn": login.exists(), "authMethod": "claude.ai",
                      "email": "fixture@example.test"}))
elif args[:1] == ["--settings"]:
    emit = json.loads(args[1])["statusLine"]["command"]
    subprocess.run(emit, shell=True, input=b'{"email":"fixture@example.test"}', check=True)
else:
    assert login.exists()
    if claude:
        cfg = json.loads(Path(args[args.index("--mcp-config")+1]).read_text())["mcpServers"]["sinomo"]
        assert args[args.index("--tools")+1] == "" and "--strict-mcp-config" in args
    else:
        agent = args[args.index("--agent")+1]
        doc = (home/".gemini/config/agents"/(agent+".md")).read_text()
        fields = dict(line.strip().split(": ", 1) for line in doc.splitlines() if ": " in line)
        cfg = {key: json.loads(fields[key]) for key in ["command","args","env"]}
        print(json.dumps({"event":"init","init":{"agent":agent,"permission_mode":"request-review"}}),flush=True)
    task = json.loads(input())["message"]["content"]
    with subprocess.Popen([cfg["command"], *cfg["args"]], env={**os.environ, **cfg["env"]},
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as bridge:
        def rpc(method, params):
            bridge.stdin.write(json.dumps({"jsonrpc":"2.0","id":1,"method":method,"params":params})+"\n")
            bridge.stdin.flush()
            return json.loads(bridge.stdout.readline())["result"]
        assert rpc("initialize",{"protocolVersion":"2024-11-05"})["serverInfo"]["name"]=="sinomo"
        tools=rpc("tools/list",{})["tools"]
        if tools:
            assert [t["name"] for t in tools]==["cluster_status"]
            denied=rpc("tools/call",{"name":"other_tool","arguments":{}})
            assert denied["isError"]
            answer=rpc("tools/call",{"name":"cluster_status","arguments":{}})
            assert not answer["isError"]
            task += " " + answer["content"][0]["text"]
        bridge.stdin.close()
    result={"input_tokens":4,"output_tokens":2}
    print(json.dumps({"type":"result","subtype":"success","result":task,"usage":result} if claude else
                     {"event":"result","result":{"status":"SUCCESS","response":task,"usage":result}}),flush=True)
