-- Build evidence is judged at the time a relationship was observed, and is
-- distinguished by what it is (docs/REFACTOR.md D47).
--
-- 1. A package row remembers the content of the manifest it was read from. A
--    symbol relationship is ruled out by the build only when the manifests
--    Weaver held when the relationship was observed are the ones the topology
--    was read from. Otherwise the build evidence is insufficient: it says
--    nothing, and the relationship stays walkable.
-- 2. Observed compiler inputs: the files a compilation unit read, from the
--    dep-info rustc left in the target directory. Containment in a package
--    directory is ownership; this is observed membership, with the unit's
--    configuration and when it was observed.

ALTER TABLE build_packages ADD COLUMN manifest_hash TEXT;   -- sha256 of the manifest as read; NULL when unread

-- One compilation unit as last built: the newest dep-info per (target, configuration).
CREATE TABLE build_units (
    id          TEXT PRIMARY KEY NOT NULL,
    repo_id     TEXT NOT NULL REFERENCES repositories(id),
    system      TEXT NOT NULL,
    package     TEXT NOT NULL,
    target      TEXT NOT NULL,                -- what was built: cargo's crate name (lib and test units of one target share it)
    configuration TEXT NOT NULL,              -- where the build system kept it apart: cargo 'debug', 'x86_64-pc-windows-msvc/release'
    unit        TEXT NOT NULL,                -- the build system's own id for the built thing: cargo's unit file stem
    observed_at TEXT NOT NULL,                -- when the compiler wrote it (event time)
    valid_from  TEXT NOT NULL,
    valid_to    TEXT
);
CREATE UNIQUE INDEX idx_build_units_open
    ON build_units(repo_id, system, package, target, configuration) WHERE valid_to IS NULL;

CREATE TABLE build_inputs (
    id         TEXT PRIMARY KEY NOT NULL,
    repo_id    TEXT NOT NULL REFERENCES repositories(id),
    system     TEXT NOT NULL,
    package    TEXT NOT NULL,
    target     TEXT NOT NULL,
    configuration TEXT NOT NULL,
    path       TEXT NOT NULL,                 -- repo-relative
    valid_from TEXT NOT NULL,
    valid_to   TEXT
);
CREATE UNIQUE INDEX idx_build_inputs_open
    ON build_inputs(repo_id, system, package, target, configuration, path) WHERE valid_to IS NULL;
CREATE INDEX idx_build_inputs_path ON build_inputs(repo_id, path) WHERE valid_to IS NULL;

DROP VIEW resolved_symbol_edges;
DROP VIEW build_contradictions;

-- Files some package was observed to compile, per version of the file.
CREATE VIEW build_observed_membership AS
    SELECT f.id AS file_id, bi.repo_id, bi.system, bi.package
    FROM build_inputs bi
    JOIN files f ON f.repo_id = bi.repo_id AND f.path = bi.path
    WHERE bi.valid_to IS NULL;

-- Symbol relationships between files of two different packages, the first not
-- declaring a dependency on the second, directly or not. Candidates for
-- contradiction; whether the evidence suffices is judged below.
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
              AND r.from_package = fo.package AND r.to_package = to_o.package);

-- The topology is evidence about a relationship only if it is not stale now and
-- was not formed after the relationship was observed. It depends on the
-- manifests of the caller, the callee and everything the caller reaches: no
-- other package could connect them. For each of those manifests:
--   - the file Weaver holds now must be the content the topology was read from
--     (else the record is stale, or the manifest was never ingested), and
--   - the topology about it must predate the relationship, or the manifest
--     Weaver held when the relationship was observed must be that content.
CREATE VIEW build_unestablished AS
    SELECT x.edge_id
    FROM build_cross_package_edges x
    WHERE EXISTS (
            SELECT 1 FROM build_packages p
            WHERE p.repo_id = x.repo_id AND p.system = x.system AND p.valid_to IS NULL
              AND (p.name IN (x.from_package, x.to_package)
                   OR p.name IN (SELECT r.to_package FROM build_reach r
                                 WHERE r.repo_id = x.repo_id AND r.system = x.system
                                   AND r.from_package = x.from_package))
              AND NOT (
                    EXISTS (SELECT 1 FROM files cf
                            WHERE cf.repo_id = p.repo_id AND cf.path = p.manifest AND cf.valid_to IS NULL
                              AND cf.content_hash = p.manifest_hash)
                AND (p.valid_from <= x.observed_at
                     OR EXISTS (SELECT 1 FROM files mf
                                WHERE mf.repo_id = p.repo_id AND mf.path = p.manifest
                                  AND mf.content_hash = p.manifest_hash
                                  AND mf.valid_from <= x.observed_at
                                  AND (mf.valid_to IS NULL OR mf.valid_to > x.observed_at)))));

-- A relationship the build rules out, on evidence that holds for the moment
-- the relationship was observed, between files only their own package compiled.
CREATE VIEW build_contradictions AS
    SELECT x.edge_id, x.from_package, x.to_package
    FROM build_cross_package_edges x
    WHERE NOT EXISTS (SELECT 1 FROM build_unestablished u WHERE u.edge_id = x.edge_id)
      AND NOT EXISTS (
            SELECT 1 FROM build_observed_membership m
            WHERE m.repo_id = x.repo_id AND m.system = x.system
              AND ((m.file_id = x.from_file AND m.package != x.from_package)
                OR (m.file_id = x.to_file AND m.package != x.to_package)));

-- Relationships the build neither confirms nor rules out, and why. These stay
-- walkable. Read scoped to a few files, not on the walking path.
CREATE VIEW build_insufficient AS
    SELECT x.edge_id, x.from_package, x.to_package, 'topology-not-established-for-the-time-observed' AS reason
    FROM build_cross_package_edges x
    WHERE EXISTS (SELECT 1 FROM build_unestablished u WHERE u.edge_id = x.edge_id)
    UNION ALL
    SELECT x.edge_id, x.from_package, x.to_package, 'file-compiled-by-another-package'
    FROM build_cross_package_edges x
    WHERE EXISTS (
            SELECT 1 FROM build_observed_membership m
            WHERE m.repo_id = x.repo_id AND m.system = x.system
              AND ((m.file_id = x.from_file AND m.package != x.from_package)
                OR (m.file_id = x.to_file AND m.package != x.to_package)))
    UNION ALL
    SELECT se.id, fo.package, to_o.package, 'endpoint-outside-packages'
    FROM symbol_edges se
    JOIN symbols fs ON fs.id = se.from_id
    JOIN symbols ts ON ts.id = se.to_id
    LEFT JOIN build_file_owner fo ON fo.file_id = fs.file_id
    LEFT JOIN build_file_owner to_o ON to_o.file_id = ts.file_id
    WHERE se.to_id IS NOT NULL
      AND (fo.package IS NULL) != (to_o.package IS NULL);

CREATE VIEW resolved_symbol_edges AS
    SELECT * FROM symbol_edges se
    WHERE se.to_id IS NOT NULL
      AND se.resolution NOT IN ('ambiguous-caller', 'ambiguous-target')
      AND NOT EXISTS (SELECT 1 FROM build_contradictions c WHERE c.edge_id = se.id);
