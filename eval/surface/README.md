# Agent surface: deterministic measurements (docs/REFACTOR.md D53)

No agent is involved. `measure.py` drives a real stdio MCP session on the agent surface against a clone of this
repository (HEAD 66c20cb plus nothing): `python measure.py <weaver binary> <clone> <scratch dir>`; output is `measurements.json`.

| | before (006ed24, 37 tools) | after (7 tools, agent surface) |
| --- | --- | --- |
| `tools/list` | 33,614 bytes | 11,147 bytes |
| server instructions | 1,502 bytes | 815 bytes |
| full surface (`--surface full`) | | 37 tools, 33,797 bytes (`record_observation` is longer than the tool it replaced) |

`discovery-before.txt` lists every tool's description, parameter count and schema bytes at 006ed24.

One call of each tool on this repository (Windows, release build, single runs; read as orders of magnitude):
the first sync of an empty database 11.1 s and a sync with nothing changed 1.0 s (proportional to the repository, D23/"Measured
costs"); `record_observation` 29 ms and 242 bytes; `query` 240-420 ms and 4-10 KB (up to five passages of at most 1,200
characters are most of the larger ones); `find_decisions_for_code` 55 ms and 0.3 KB; `focused_file_brief` 193 ms and 3.6 KB;
`inspect_change_against_decisions` for two files that the core of the system calls into, 538 ms and 15 KB (20 constraints
listed, 9 of them only by shared words; bounded by `limit`, default 50, so at most about 25 KB); `retract` with a note 29 ms.
