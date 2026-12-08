-- What the repository's build system declares it contains (docs/REFACTOR.md D46).
--
-- An observation of the build system's own metadata, rebuildable from the
-- repository and the tool: packages, the dependencies between them, and their
-- build targets. valid_from/valid_to are belief time, like every other lane.
-- Only the packages the workspace declares are recorded, and only dependencies
-- between them: what the repository can see of itself. Nothing is recorded
-- about outcomes or configurations.

CREATE TABLE build_packages (
    id         TEXT PRIMARY KEY NOT NULL,
    repo_id    TEXT NOT NULL REFERENCES repositories(id),
    system     TEXT NOT NULL,              -- 'cargo'
    name       TEXT NOT NULL,
    dir        TEXT NOT NULL,              -- repo-relative, '/'-separated; '' = the root
    manifest   TEXT NOT NULL,              -- repo-relative
    valid_from TEXT NOT NULL,
    valid_to   TEXT
);
CREATE UNIQUE INDEX idx_build_packages_open
    ON build_packages(repo_id, system, name) WHERE valid_to IS NULL;

-- `from_package` declares a dependency on `to_package`, whatever its kind
-- (normal, dev, build): a relationship the build allows is one it declares.
CREATE TABLE build_dependencies (
    id           TEXT PRIMARY KEY NOT NULL,
    repo_id      TEXT NOT NULL REFERENCES repositories(id),
    system       TEXT NOT NULL,
    from_package TEXT NOT NULL,
    to_package   TEXT NOT NULL,
    valid_from   TEXT NOT NULL,
    valid_to     TEXT
);
CREATE UNIQUE INDEX idx_build_dependencies_open
    ON build_dependencies(repo_id, system, from_package, to_package) WHERE valid_to IS NULL;

CREATE TABLE build_targets (
    id         TEXT PRIMARY KEY NOT NULL,
    repo_id    TEXT NOT NULL REFERENCES repositories(id),
    system     TEXT NOT NULL,
    package    TEXT NOT NULL,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL,              -- lib, bin, test, example, bench, custom-build, proc-macro
    root       TEXT NOT NULL,              -- repo-relative entry file
    valid_from TEXT NOT NULL,
    valid_to   TEXT
);
CREATE UNIQUE INDEX idx_build_targets_open
    ON build_targets(repo_id, system, package, kind, name) WHERE valid_to IS NULL;

-- Every package a package depends on, directly or not. Open rows only: the
-- topology as it is recorded now.
CREATE VIEW build_reach AS
    WITH RECURSIVE reach(repo_id, system, from_package, to_package) AS (
        SELECT repo_id, system, from_package, to_package
        FROM build_dependencies WHERE valid_to IS NULL
        UNION
        SELECT r.repo_id, r.system, r.from_package, d.to_package
        FROM reach r JOIN build_dependencies d
          ON d.repo_id = r.repo_id AND d.system = r.system
         AND d.from_package = r.to_package AND d.valid_to IS NULL
    )
    SELECT * FROM reach;

-- The package a file version belongs to: the one with the longest directory
-- above it. Only Rust sources, manifests and build scripts are attributed; a
-- Markdown or TypeScript file under a package directory is not part of the
-- package, so no package claims it.
CREATE VIEW build_file_owner AS
    SELECT f.id AS file_id, p.repo_id, p.system, p.name AS package
    FROM files f
    JOIN build_packages p
      ON p.repo_id = f.repo_id AND p.valid_to IS NULL
     AND (p.dir = '' OR substr(f.path, 1, length(p.dir) + 1) = p.dir || '/')
    WHERE (f.path LIKE '%.rs'
           OR f.path = 'Cargo.toml' OR f.path LIKE '%/Cargo.toml'
           OR f.path = 'Cargo.lock')
      AND NOT EXISTS (
            SELECT 1 FROM build_packages q
            WHERE q.repo_id = p.repo_id AND q.system = p.system AND q.valid_to IS NULL
              AND length(q.dir) > length(p.dir)
              AND substr(f.path, 1, length(q.dir) + 1) = q.dir || '/');

-- Symbol relationships from one package to another that the first does not
-- depend on, directly or not. The build does not let the one refer to the
-- other, so a name that matched across them matched by coincidence. Where
-- either file belongs to no recorded package, nothing is concluded.
CREATE VIEW build_contradictions AS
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

DROP VIEW resolved_symbol_edges;
CREATE VIEW resolved_symbol_edges AS
    SELECT * FROM symbol_edges se
    WHERE se.to_id IS NOT NULL
      AND se.resolution NOT IN ('ambiguous-caller', 'ambiguous-target')
      AND NOT EXISTS (SELECT 1 FROM build_contradictions c WHERE c.edge_id = se.id);
