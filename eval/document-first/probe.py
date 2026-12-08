"""Retrieval completeness and context cost of `query` for the knowledge items of the memory scenario.

usage: python probe.py <weaver.db> <repo_path> <label>
env:   EVAL_WEAVER (checkout with a release build), EVAL_SCRATCH (for the stdio wrapper copy)

The questions and the phrases that count as "the knowledge was returned" were fixed before the
second memory database existed (probes.json). A hit is a returned decision, constraint or passage
whose text contains one of the item's phrases (case-insensitive). Context cost is the bytes of the
whole JSON response. `decision_hit` / `passage_hit` separate what the structured rows give from what
the new passage retrieval gives, so the effect of the retrieval fix is visible in one run.
"""
import json
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
db, repo, label = sys.argv[1:4]
W = os.environ["EVAL_WEAVER"]
S = os.environ["EVAL_SCRATCH"]
probes = json.load(open(HERE + "/probes.json", encoding="utf-8"))


def query(q):
    env = dict(os.environ, WV_BIN=W + "/target/release/weaver.exe", WV_DB=db, WV_REPO=repo, WV_LOG=HERE + "/probe-calls.log")
    out = subprocess.run([sys.executable, S + "/eval/wv.py", "query", json.dumps({"query": q, "verify": "skip"})],
                         capture_output=True, text=True, encoding="utf-8", env=env).stdout
    return out


rows = []
for p in probes:
    raw = query(p["question"])
    d = json.loads(raw)
    phrases = [x.lower() for x in p["phrases"]]
    hit = lambda text: any(x in text.lower() for x in phrases)
    dec = any(hit(x.get("text", "") + " " + x.get("title", "")) for x in d.get("decisions", [])) or \
        any(hit(x.get("text", "")) for x in d.get("constraints", []))
    pas = any(hit(x["text"]) for x in d.get("passages", []))
    rows.append({"item": p["item"], "decision_hit": dec, "passage_hit": pas, "bytes": len(raw.encode("utf-8")),
                 "passages": len(d.get("passages", [])), "passage_bytes": sum(len(x["text"].encode("utf-8")) for x in d.get("passages", []))})
print(json.dumps({"label": label, "rows": rows,
                  "found_by_decisions": sum(r["decision_hit"] for r in rows),
                  "found_by_passages": sum(r["passage_hit"] for r in rows),
                  "found_by_either": sum(r["decision_hit"] or r["passage_hit"] for r in rows),
                  "of": len(rows), "mean_bytes": sum(r["bytes"] for r in rows) // len(rows)}, indent=1))
