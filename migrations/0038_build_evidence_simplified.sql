-- Build evidence, simplified (docs/REFACTOR.md D49). Everything dropped here is
-- derived and rebuilt by `sync_build_graph` / `sync_bazel_capture`.
--
-- The build no longer excludes a symbol relationship. Evidence of absence was
-- being inferred from absence of observation: directory ownership taken for
-- exclusive compilation, two observed endpoints taken for all units observed,
-- the topology as recorded now taken for the topology then. What remains is a
-- qualification: "the recorded topology gives no dependency path", walked and
-- marked, with the time of the record stated. The machinery that decided when
-- exclusion was safe (established / unestablished / insufficient /
-- contradictions / observed membership) is gone.

DROP VIEW resolved_symbol_edges;
DROP VIEW build_qualified;
DROP VIEW build_insufficient;
DROP VIEW build_contradictions;
DROP VIEW build_established;
DROP VIEW build_unestablished;
DROP VIEW build_edge_packages;
DROP VIEW build_cross_package_edges;
DROP VIEW build_observed_membership;

CREATE VIEW resolved_symbol_edges AS
    SELECT * FROM symbol_edges se
    WHERE se.to_id IS NOT NULL
      AND se.resolution NOT IN ('ambiguous-caller', 'ambiguous-target');

-- Relationships between files that directories place in two different
-- packages, where the recorded topology gives the first no dependency path to
-- the second. Directory ownership is not exclusive compilation and the
-- topology is the one recorded now: this is a mark, never a verdict.
CREATE VIEW build_qualified AS
    SELECT se.id AS edge_id, fo.package AS from_package, to_o.package AS to_package
    FROM symbol_edges se
    JOIN symbols fs ON fs.id = se.from_id
    JOIN build_file_owner fo ON fo.file_id = fs.file_id
    JOIN symbols ts ON ts.id = se.to_id
    JOIN build_file_owner to_o ON to_o.file_id = ts.file_id
                              AND to_o.repo_id = fo.repo_id AND to_o.system = fo.system
    WHERE se.to_id IS NOT NULL
      AND fo.package != to_o.package
      AND NOT EXISTS (
            SELECT 1 FROM build_reach r
            WHERE r.repo_id = fo.repo_id AND r.system = fo.system
              AND r.from_package = fo.package AND r.to_package = to_o.package);

-- A unit is what cargo names it: its unit file stem encodes profile, features
-- and dependencies. Role and features are no longer parsed out of it, so a
-- missing fingerprint cannot merge two units.
DROP TABLE build_inputs;
DROP TABLE build_units;
CREATE TABLE build_units (
    id            TEXT PRIMARY KEY NOT NULL,
    repo_id       TEXT NOT NULL REFERENCES repositories(id),
    system        TEXT NOT NULL,
    unit_key      TEXT NOT NULL,              -- package|configuration|unit
    package       TEXT NOT NULL,
    target        TEXT NOT NULL,              -- cargo's crate name
    configuration TEXT NOT NULL,              -- 'debug', 'x86_64-pc-windows-msvc/release'
    unit          TEXT NOT NULL,              -- cargo's unit file stem
    observed_at   TEXT NOT NULL,              -- when the compiler wrote the dep-info (event time)
    valid_from    TEXT NOT NULL,
    valid_to      TEXT
);
CREATE UNIQUE INDEX idx_build_units_open ON build_units(repo_id, system, unit_key) WHERE valid_to IS NULL;
CREATE TABLE build_inputs (
    id         TEXT PRIMARY KEY NOT NULL,
    repo_id    TEXT NOT NULL REFERENCES repositories(id),
    system     TEXT NOT NULL,
    unit_key   TEXT NOT NULL,
    package    TEXT NOT NULL,
    path       TEXT NOT NULL,                 -- repo-relative; may no longer exist, or have changed since
    valid_from TEXT NOT NULL,
    valid_to   TEXT
);
CREATE UNIQUE INDEX idx_build_inputs_open ON build_inputs(repo_id, system, unit_key, path) WHERE valid_to IS NULL;
CREATE INDEX idx_build_inputs_path ON build_inputs(repo_id, path) WHERE valid_to IS NULL;

-- Bazel: what a label names is only known when the capture says so. A label of
-- this repository that the capture does not describe is of unknown kind (a
-- source file, a generated file, or a target outside the capture's scope).
-- Captures accumulate: a later, narrower one does not say the rest is gone.
DROP INDEX idx_bazel_captures_open;
DROP TABLE bazel_relations;
CREATE TABLE bazel_relations (
    id            TEXT PRIMARY KEY NOT NULL,
    repo_id       TEXT NOT NULL REFERENCES repositories(id),
    from_label    TEXT NOT NULL,
    attribute     TEXT NOT NULL,
    to_label      TEXT NOT NULL,
    to_kind       TEXT NOT NULL,              -- target (captured) | external (@repo) | unknown
    to_path       TEXT,                       -- the file this label would be, when of unknown kind in a member attribute
    configuration TEXT,
    valid_from    TEXT NOT NULL,
    valid_to      TEXT
);
CREATE UNIQUE INDEX idx_bazel_relations_open
    ON bazel_relations(repo_id, from_label, attribute, to_label, COALESCE(configuration, '')) WHERE valid_to IS NULL;
CREATE INDEX idx_bazel_relations_path ON bazel_relations(repo_id, to_path) WHERE valid_to IS NULL;
CREATE INDEX idx_bazel_relations_to ON bazel_relations(repo_id, to_label) WHERE valid_to IS NULL;
