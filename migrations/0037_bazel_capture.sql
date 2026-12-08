-- What a captured native Bazel query says (docs/REFACTOR.md D48). Weaver does
-- not run Bazel: it reads the output of `bazel query --output=streamed_jsonproto`
-- (declared targets, membership and dependencies, configuration-blind) and,
-- optionally, `bazel cquery --output=jsonproto` (the same for a target under one
-- configuration, with that configuration's identity). Labels are kept as Bazel
-- states them; a target is not a Cargo package.

-- The capture the open rows came from: its content and when it was written.
CREATE TABLE bazel_captures (
    id          TEXT PRIMARY KEY NOT NULL,
    repo_id     TEXT NOT NULL REFERENCES repositories(id),
    query_hash  TEXT NOT NULL,
    cquery_hash TEXT,
    captured_at TEXT NOT NULL,                -- modification time of the query output (event time)
    valid_from  TEXT NOT NULL,
    valid_to    TEXT
);
CREATE UNIQUE INDEX idx_bazel_captures_open ON bazel_captures(repo_id) WHERE valid_to IS NULL;

CREATE TABLE bazel_targets (
    id         TEXT PRIMARY KEY NOT NULL,
    repo_id    TEXT NOT NULL REFERENCES repositories(id),
    label      TEXT NOT NULL,                 -- //absl/base:config
    rule_class TEXT NOT NULL,                 -- cc_library, cc_test, ...
    package    TEXT NOT NULL,                 -- absl/base
    valid_from TEXT NOT NULL,
    valid_to   TEXT
);
CREATE UNIQUE INDEX idx_bazel_targets_open ON bazel_targets(repo_id, label) WHERE valid_to IS NULL;

-- `from_label` names `to_label` in `attribute` (srcs, hdrs, textual_hdrs, data,
-- deps, implementation_deps). `to_path` is set when the label is a file of this
-- repository. `configuration` is NULL for what `query` declares (every branch
-- of a select()), and a configuration checksum for what `cquery` resolved.
CREATE TABLE bazel_relations (
    id            TEXT PRIMARY KEY NOT NULL,
    repo_id       TEXT NOT NULL REFERENCES repositories(id),
    from_label    TEXT NOT NULL,
    attribute     TEXT NOT NULL,
    to_label      TEXT NOT NULL,
    to_path       TEXT,
    configuration TEXT,
    valid_from    TEXT NOT NULL,
    valid_to      TEXT
);
CREATE UNIQUE INDEX idx_bazel_relations_open
    ON bazel_relations(repo_id, from_label, attribute, to_label, COALESCE(configuration, '')) WHERE valid_to IS NULL;
CREATE INDEX idx_bazel_relations_path ON bazel_relations(repo_id, to_path) WHERE valid_to IS NULL;
CREATE INDEX idx_bazel_relations_to ON bazel_relations(repo_id, to_label) WHERE valid_to IS NULL;

CREATE TABLE bazel_configurations (
    id         TEXT PRIMARY KEY NOT NULL,
    repo_id    TEXT NOT NULL REFERENCES repositories(id),
    checksum   TEXT NOT NULL,
    mnemonic   TEXT NOT NULL,                 -- x64_windows-fastbuild
    platform   TEXT NOT NULL,
    valid_from TEXT NOT NULL,
    valid_to   TEXT
);
CREATE UNIQUE INDEX idx_bazel_configurations_open ON bazel_configurations(repo_id, checksum) WHERE valid_to IS NULL;
