"""Deterministic measurements of the agent surface: discovery size, and the size and time of one
call of each tool, on a clone of this repository. No agent is involved.

usage: python measure.py <weaver binary> <repository to index (a git checkout)> <scratch dir>

The repository is indexed into a fresh database in <scratch dir>; every call goes through a real
stdio MCP session on the agent surface. Times are wall-clock for one call on the machine that ran
it; sizes are the bytes of the JSON text the tool returned. Single runs: read as orders of magnitude.
"""
import json
import os
import subprocess
import sys
import time

binary, repo, scratch = sys.argv[1:4]
os.makedirs(scratch, exist_ok=True)
db = os.path.join(scratch, "measure.db")
for suffix in ("", "-wal", "-shm"):
    if os.path.exists(db + suffix):
        os.remove(db + suffix)

env = {k: v for k, v in os.environ.items() if not k.startswith("WEAVER_")}
p = subprocess.Popen([binary, "--db", db, "--surface", "agent"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                     stderr=subprocess.DEVNULL, text=True, encoding="utf-8", bufsize=1, env=env)
n = 0


def rpc(method, params=None, notify=False):
    global n
    msg = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        msg["params"] = params
    if not notify:
        n += 1
        msg["id"] = n
    p.stdin.write(json.dumps(msg) + "\n")
    p.stdin.flush()
    if notify:
        return None
    while True:
        r = json.loads(p.stdout.readline())
        if r.get("id") == msg["id"]:
            return r


init = rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                          "clientInfo": {"name": "measure", "version": "0"}})["result"]
rpc("notifications/initialized", {}, notify=True)
tools = rpc("tools/list", {})["result"]["tools"]
out = {"discovery": {"tools": len(tools), "tools_list_bytes": len(json.dumps(tools)),
                     "instructions_bytes": len(init.get("instructions", ""))}, "calls": []}


def call(label, tool, args):
    args = dict(args, repo_path=repo)
    t = time.perf_counter()
    r = rpc("tools/call", {"name": tool, "arguments": args})
    ms = round((time.perf_counter() - t) * 1000)
    if r.get("error"):
        out["calls"].append({"label": label, "tool": tool, "ms": ms, "error": r["error"]["message"][:120]})
        return None
    text = r["result"]["content"][0]["text"]
    out["calls"].append({"label": label, "tool": tool, "ms": ms, "bytes": len(text.encode("utf-8"))})
    return json.loads(text)


call("first sync (empty database)", "sync_incremental", {})
call("sync, nothing changed", "sync_incremental", {})
rec = call("record a 400-byte observation", "record_observation", {
    "content": "Measured on the cold path: the retraction note is written in the same transaction as the closing, "
               "so a refused note leaves the decision open. Checked with a trigger that aborts inserts of "
               "retraction episodes. Not checked: a crash between the statements, which a transaction covers by construction. "
               "Follow-up: none needed unless the note moves to its own table. " * 1})
for q in ("retraction transaction note", "no-op sync cost", "build topology never excludes", "why are decisions closed not deleted"):
    call(f"query: {q}", "query", {"query": q})
call("find_decisions_for_code (src/tools/retract.rs)", "find_decisions_for_code", {"target": {"file": "src/tools/retract.rs"}})
call("focused_file_brief (src/tools/retract.rs)", "focused_file_brief", {"file": "src/tools/retract.rs"})
call("inspect_change (2 files)", "inspect_change_against_decisions",
     {"files": ["src/tools/retract.rs", "src/storage/sqlite/tool_support.rs"]})
if rec:
    ep = rec["answer"].replace("Stored episode ", "").strip()
    call("retract the observation with a note", "retract", {"entity_type": "episode", "entity_id": ep,
                                                           "reason": "measurement", "replacement": "Measurement only."})
p.kill()
print(json.dumps(out, indent=1))
