"""Copy the artefacts of the document-first follow-up from the scratch directory, with local paths replaced."""
import json
import os
import sqlite3

HERE = os.path.dirname(os.path.abspath(__file__))
S = os.environ["EVAL_SCRATCH"]
W = os.environ["EVAL_WEAVER"]
SUBS = [(S, "@SCRATCH@"), (S.replace("/", "\\"), "@SCRATCH@"), (W, "@WEAVER@"), (W.replace("/", "\\"), "@WEAVER@")]
M = S + "/eval/mem"


def clean(t):
    for a, b in SUBS:
        t = t.replace(a, b)
    return t


def put(src, dst):
    if os.path.exists(src):
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        open(dst, "w", encoding="utf-8", newline="\n").write(clean(open(src, encoding="utf-8", errors="replace").read()))


def dump(db, dst):
    c = sqlite3.connect(db)
    c.row_factory = sqlite3.Row
    out = {t: [dict(r) for r in c.execute(f"select * from {t}")] for t in ("episodes", "decisions", "constraints")}
    open(dst, "w", encoding="utf-8", newline="\n").write(clean(json.dumps(out, indent=1, default=str)))


for n in ("M1-D", "M2-D", "M3-D"):
    for f in ("PROMPT.md", "answer.json", "wv.log"):
        put(f"{M}/sessions/{n}/{f}", f"{HERE}/sessions/{n}/{f}")
for f in ("author-D.md", "maint-D.md"):
    put(f"{M}/{f}", f"{HERE}/artefacts/{f}")
os.makedirs(HERE + "/artefacts", exist_ok=True)
dump(M + "/D-w-before-correction.db", HERE + "/artefacts/weaver-d-before-correction.json")
dump(M + "/D-w.db", HERE + "/artefacts/weaver-d-after-correction.json")
dump(M + "/E-w.db", HERE + "/artefacts/weaver-e-handoff-as-one-episode.json")
