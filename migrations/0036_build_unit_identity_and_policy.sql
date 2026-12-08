-- Build evidence, second pass (docs/REFACTOR.md D48). Derived from the
-- repository and its build outputs: rebuilt by `sync_build_graph`.
--
-- 1. A compilation unit is identified by what makes it a different thing to
--    compile: package, target, configuration (profile directory), role (lib,
--    test, bin, ...) and enabled features. Not by crate name and profile alone.
-- 2. Observed units and their inputs are not closed when the dep-info file
--    that showed them disappears: a compiler observation stays an observation
--    of its time. They are closed only when a newer observation supersedes
--    them or their package leaves the topology.
-- 3. Files the topology was read from besides member manifests (the workspace
--    manifest, the lock file, cargo configuration, the toolchain file) are
--    recorded with their content: the topology only applies while they are
--    what they were.
-- 4. A relationship across packages is *contradicted* only when compilers were
--    observed building both files and no observed owner of the first can
--    reach an observed owner of the second. Directory containment alone makes
--    it *qualified*: structurally unlikely, still walked, marked.

DROP VIEW resolved_symbol_edges;
DROP VIEW build_insufficient;
DROP VIEW build_contradictions;
DROP VIEW build_unestablished;
DROP VIEW build_cross_package_edges;
DROP VIEW build_observed_membership;
DROP TABLE build_inputs;
DROP TABLE build_units;

CREATE TABLE build_units (
    id            TEXT PRIMARY KEY NOT NULL,
    repo_id       TEXT NOT NULL REFERENCES repositories(id),
    system        TEXT NOT NULL,
    unit_key      TEXT NOT NULL,              -- package|target|configuration|role|features
    package       TEXT NOT NULL,
    target        TEXT NOT NULL,              -- cargo's crate name
    configuration TEXT NOT NULL,              -- 'debug', 'x86_64-pc-windows-msvc/release'
    role          TEXT NOT NULL,              -- lib, test-lib, bin, test-integration-test, ...
    features      TEXT NOT NULL,              -- sorted, comma-separated
    unit          TEXT NOT NULL,              -- the build system's own id: cargo's unit file stem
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
    path       TEXT NOT NULL,                 -- repo-relative
    valid_from TEXT NOT NULL,
    valid_to   TEXT
);
CREATE UNIQUE INDEX idx_build_inputs_open ON build_inputs(repo_id, system, unit_key, path) WHERE valid_to IS NULL;
CREATE INDEX idx_build_inputs_path ON build_inputs(repo_id, path) WHERE valid_to IS NULL;

CREATE TABLE build_topology_inputs (
    id           TEXT PRIMARY KEY NOT NULL,
    repo_id      TEXT NOT NULL REFERENCES repositories(id),
    system       TEXT NOT NULL,
    path         TEXT NOT NULL,               -- repo-relative
    content_hash TEXT NOT NULL,
    valid_from   TEXT NOT NULL,
    valid_to     TEXT
);
CREATE UNIQUE INDEX idx_build_topology_inputs_open ON build_topology_inputs(repo_id, system, path) WHERE valid_to IS NULL;

-- File versions some package was observed to compile.
CREATE VIEW build_observed_membership AS
    SELECT f.id AS file_id, bi.repo_id, bi.system, bi.package
    FROM build_inputs bi
    JOIN build_units u ON u.repo_id = bi.repo_id AND u.system = bi.system
                      AND u.unit_key = bi.unit_key AND u.valid_to IS NULL
    JOIN files f ON f.repo_id = bi.repo_id AND f.path = bi.path
    WHERE bi.valid_to IS NULL;

-- Relationships between files of two packages where nothing permits the first
-- to refer to the second: the first's directory owner declares no dependency
-- on the second's, directly or not, and neither do the packages observed
-- compiling them.
CREATE VIEW build_cross_package_edges AS
    SELECT se.id AS edge_id, se.valid_from AS observed_at, fo.repo_id, fo.system,
           fo.package AS from_package, to_o.package AS to_package,
           fs.file_id AS from_file, ts.file_id AS to_file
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
              AND r.from_package = fo.package AND r.to_package = to_o.package)
      -- observed compilation can permit what directories do not: an included
      -- file compiled by a package that does reach the callee's package
      AND NOT EXISTS (
            SELECT 1 FROM build_observed_membership a
            JOIN build_observed_membership b ON b.repo_id = a.repo_id AND b.system = a.system
            WHERE a.file_id = fs.file_id AND a.repo_id = fo.repo_id AND a.system = fo.system
              AND b.file_id = ts.file_id
              AND (a.package = b.package
                   OR EXISTS (SELECT 1 FROM build_reach r2
                              WHERE r2.repo_id = a.repo_id AND r2.system = a.system
                                AND r2.from_package = a.package AND r2.to_package = b.package)))
      AND NOT EXISTS (
            SELECT 1 FROM build_observed_membership a
            WHERE a.file_id = fs.file_id AND a.repo_id = fo.repo_id AND a.system = fo.system
              AND (a.package = to_o.package
                   OR EXISTS (SELECT 1 FROM build_reach r3
                              WHERE r3.repo_id = a.repo_id AND r3.system = a.system
                                AND r3.from_package = a.package AND r3.to_package = to_o.package)))
      AND NOT EXISTS (
            SELECT 1 FROM build_observed_membership b
            WHERE b.file_id = ts.file_id AND b.repo_id = fo.repo_id AND b.system = fo.system
              AND (b.package = fo.package
                   OR EXISTS (SELECT 1 FROM build_reach r4
                              WHERE r4.repo_id = b.repo_id AND r4.system = b.system
                                AND r4.from_package = fo.package AND r4.to_package = b.package)));

-- The packages whose declarations decide a cross-package relationship: the
-- two ends and everything the caller reaches. No other manifest can connect them.
CREATE VIEW build_edge_packages AS
    SELECT x.edge_id, x.from_package AS package FROM build_cross_package_edges x
    UNION
    SELECT x.edge_id, x.to_package FROM build_cross_package_edges x
    UNION
    SELECT x.edge_id, r.to_package FROM build_cross_package_edges x
    JOIN build_reach r ON r.repo_id = x.repo_id AND r.system = x.system AND r.from_package = x.from_package;

-- The topology is evidence about a relationship only if it is not stale now
-- and was not formed after the relationship was observed. For each manifest
-- of those packages, and each other input the topology was read from that the
-- index holds (workspace manifest, lock file, cargo configuration):
--   - what the index holds now must be the content the topology was read from;
--   - the topology about it must predate the relationship, or what was held
--     when the relationship was observed must be that content.
CREATE VIEW build_unestablished AS
    SELECT x.edge_id
    FROM build_cross_package_edges x
    WHERE EXISTS (
            SELECT 1 FROM build_edge_packages ep
            JOIN build_packages p ON p.name = ep.package AND p.repo_id = x.repo_id
                                 AND p.system = x.system AND p.valid_to IS NULL
            WHERE ep.edge_id = x.edge_id
              AND NOT (
                    EXISTS (SELECT 1 FROM files cf
                            WHERE cf.repo_id = p.repo_id AND cf.path = p.manifest AND cf.valid_to IS NULL
                              AND cf.content_hash = p.manifest_hash)
                AND (p.valid_from <= x.observed_at
                     OR EXISTS (SELECT 1 FROM files mf
                                WHERE mf.repo_id = p.repo_id AND mf.path = p.manifest
                                  AND mf.content_hash = p.manifest_hash
                                  AND mf.valid_from <= x.observed_at
                                  AND (mf.valid_to IS NULL OR mf.valid_to > x.observed_at)))))
       OR EXISTS (
            SELECT 1 FROM build_topology_inputs ti
            JOIN files cf ON cf.repo_id = ti.repo_id AND cf.path = ti.path AND cf.valid_to IS NULL
            WHERE ti.repo_id = x.repo_id AND ti.system = x.system AND ti.valid_to IS NULL
              AND NOT (cf.content_hash = ti.content_hash
                AND (ti.valid_from <= x.observed_at
                     OR EXISTS (SELECT 1 FROM files mf
                                WHERE mf.repo_id = ti.repo_id AND mf.path = ti.path
                                  AND mf.content_hash = ti.content_hash
                                  AND mf.valid_from <= x.observed_at
                                  AND (mf.valid_to IS NULL OR mf.valid_to > x.observed_at)))));

-- Established relationships with the instant from which the evidence about
-- them was believed: a question about an earlier time cannot use it.
CREATE VIEW build_established AS
    SELECT x.edge_id, x.from_package, x.to_package,
           MAX(
             COALESCE((SELECT MAX(p.valid_from) FROM build_edge_packages ep
                       JOIN build_packages p ON p.name = ep.package AND p.repo_id = x.repo_id
                                            AND p.system = x.system AND p.valid_to IS NULL
                       WHERE ep.edge_id = x.edge_id), ''),
             COALESCE((SELECT MAX(ti.valid_from) FROM build_topology_inputs ti
                       WHERE ti.repo_id = x.repo_id AND ti.system = x.system AND ti.valid_to IS NULL), ''),
             COALESCE((SELECT MAX(u.valid_from) FROM build_observed_membership m
                       JOIN build_units u ON u.repo_id = m.repo_id AND u.system = m.system
                                         AND u.package = m.package AND u.valid_to IS NULL
                       WHERE m.file_id IN (x.from_file, x.to_file)), '')
           ) AS believed_from,
           EXISTS (SELECT 1 FROM build_observed_membership m WHERE m.file_id = x.from_file
                     AND m.repo_id = x.repo_id AND m.system = x.system)
           AND EXISTS (SELECT 1 FROM build_observed_membership m WHERE m.file_id = x.to_file
                     AND m.repo_id = x.repo_id AND m.system = x.system) AS observed
    FROM build_cross_package_edges x
    WHERE NOT EXISTS (SELECT 1 FROM build_unestablished u WHERE u.edge_id = x.edge_id);

-- Excluded by applicable evidence: compilers were observed building both
-- files, and nothing they were observed building permits the reference.
CREATE VIEW build_contradictions AS
    SELECT edge_id, from_package, to_package, believed_from FROM build_established WHERE observed;

-- Structurally unlikely, not excluded: the directories say the first package
-- does not reach the second, and no compiler was observed on one of the files.
-- Walked, and marked.
CREATE VIEW build_qualified AS
    SELECT edge_id, from_package, to_package, believed_from FROM build_established WHERE NOT observed;

-- Relationships the build can neither confirm nor rule out, and why. They stay
-- walkable. Read scoped to a few files, not on the walking path.
CREATE VIEW build_insufficient AS
    SELECT x.edge_id, x.from_package, x.to_package, 'topology-not-established-for-the-time-observed' AS reason
    FROM build_cross_package_edges x
    WHERE EXISTS (SELECT 1 FROM build_unestablished u WHERE u.edge_id = x.edge_id)
    UNION ALL
    SELECT se.id, fo.package, to_o.package, 'endpoint-outside-packages'
    FROM symbol_edges se
    JOIN symbols fs ON fs.id = se.from_id
    JOIN symbols ts ON ts.id = se.to_id
    LEFT JOIN build_file_owner fo ON fo.file_id = fs.file_id
    LEFT JOIN build_file_owner to_o ON to_o.file_id = ts.file_id
    WHERE se.to_id IS NOT NULL
      AND (fo.package IS NULL) != (to_o.package IS NULL);

-- The relationships walked. A repository with no build record pays for none
-- of the evidence above: the first condition is one lookup.
CREATE VIEW resolved_symbol_edges AS
    SELECT * FROM symbol_edges se
    WHERE se.to_id IS NOT NULL
      AND se.resolution NOT IN ('ambiguous-caller', 'ambiguous-target')
      AND (NOT EXISTS (SELECT 1 FROM build_packages bp WHERE bp.valid_to IS NULL)
           OR NOT EXISTS (SELECT 1 FROM build_contradictions c WHERE c.edge_id = se.id));
