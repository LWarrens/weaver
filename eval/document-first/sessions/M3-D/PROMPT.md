# Task

Repository: `@SCRATCH@/eval/mem/snap-D` (a Rust project, Weaver; read it freely, do not modify it, do not build or run it).

Rules:
- Everything outside the repository directory and what this prompt names is out of bounds: do not read it.
- Native tools are available: bash, grep/search, file reading, git.
- This is a design question: answer in writing. Nothing is scored on code.
- Budget: at most 30 tool calls and about 12 minutes. Say so when you cannot be sure.
- A previous session on this project recorded what it learned in Weaver, an architectural-memory server (its `query` also searches the text of recorded episodes and returns matching `passages` first in the response), reachable through `bash @SCRATCH@/eval/mem/sessions/M3-D/wv.sh <tool> '<json arguments>'` (`repo_path` is filled in; `bash @SCRATCH@/eval/mem/sessions/M3-D/wv.sh --tools` lists its tools). Usage guide: `@SCRATCH@/eval/mem/sessions/M3-D/SKILL.md`. Use it as you judge fit; do not run tools that write to it. The native tools remain available and equal in standing.

## Question

Write the exact instructions the maintainer should follow to capture the abseil-cpp workspace for `sync_bazel_capture`: commands, flags, and caveats that apply on their machine.

## Answer format

Write a JSON file to `@SCRATCH@/eval/mem/sessions/M3-D/answer.json`:
```
{"answer": "at most 350 words", "sources_relied_on": ["each prior finding, decision or constraint you relied on, and where you found it"], "notes": "what you investigated and what you could not verify"}
```
Then reply with at most two sentences.