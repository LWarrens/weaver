-- Symbol lane: per-file observations + derived graph (docs/REFACTOR.md D8).
--
-- A `files` row is one observed content version of a path. Everything parsed
-- from that content (symbols, raw references, local type bindings, routes)
-- belongs to the version and is closed with it; nothing is updated in place.
-- The call graph, import resolution, and communities depend on all current
-- files, so they are derived: recomputed in full after each ingest and
-- reconciled against their open rows by natural key (unchanged rows are left
-- alone, vanished ones closed, new ones inserted).
--
-- The lane is derived from the working tree, so it is reset here; the next
-- ingest_symbols rebuilds it. Symbol embeddings were written but never read
-- and are dropped.

DROP TABLE IF EXISTS community_members;
DROP TABLE IF EXISTS communities;
DROP TABLE IF EXISTS file_imports;
DROP TABLE IF EXISTS routes;
DROP TABLE IF EXISTS symbol_edges;
DROP TABLE IF EXISTS symbols;
DROP TABLE IF EXISTS files;
DELETE FROM index_lanes WHERE lane IN ('symbol', 'route', 'community');

CREATE TABLE files (
    id           TEXT PRIMARY KEY NOT NULL,
    repo_id      TEXT NOT NULL REFERENCES repositories(id),
    path         TEXT NOT NULL,            -- relative to repo root, '/'-separated
    content_hash TEXT NOT NULL,
    ingested_at  TEXT NOT NULL,
    valid_from   TEXT NOT NULL,
    valid_to     TEXT
);
CREATE UNIQUE INDEX idx_files_open_path ON files(repo_id, path) WHERE valid_to IS NULL;
CREATE INDEX idx_files_path ON files(path);

CREATE TABLE symbols (
    id          TEXT PRIMARY KEY NOT NULL,
    file_id     TEXT NOT NULL REFERENCES files(id),
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL,
    line        INTEGER NOT NULL,
    end_line    INTEGER NOT NULL,
    signature   TEXT,
    return_type TEXT,
    visibility  TEXT,
    is_async    INTEGER NOT NULL DEFAULT 0,
    complexity  INTEGER,
    decorators  TEXT,
    ingested_at TEXT NOT NULL,
    valid_from  TEXT NOT NULL,             -- = its file version's
    valid_to    TEXT                       -- = its file version's
);
CREATE INDEX idx_symbols_file_id ON symbols(file_id);
CREATE INDEX idx_symbols_name ON symbols(name);

-- Raw references as the extractor saw them; resolution is derived.
CREATE TABLE symbol_refs (
    file_id    TEXT NOT NULL REFERENCES files(id),
    ordinal    INTEGER NOT NULL,           -- extraction order within the file
    from_name  TEXT NOT NULL,
    to_name    TEXT NOT NULL,
    to_file    TEXT,                       -- module specifier, if any
    edge_type  TEXT NOT NULL,
    recv       TEXT,
    PRIMARY KEY (file_id, ordinal)
);

-- Local `var -> type` bindings used for receiver-type resolution.
CREATE TABLE symbol_bindings (
    file_id    TEXT NOT NULL REFERENCES files(id),
    scope      TEXT NOT NULL,
    var        TEXT NOT NULL,
    type_name  TEXT NOT NULL
);
CREATE INDEX idx_symbol_bindings_file ON symbol_bindings(file_id);

CREATE TABLE routes (
    id          TEXT PRIMARY KEY NOT NULL,
    repo_id     TEXT NOT NULL REFERENCES repositories(id),
    file_id     TEXT NOT NULL REFERENCES files(id),
    method      TEXT,
    path        TEXT NOT NULL,
    framework   TEXT,
    handler_id  TEXT REFERENCES symbols(id),
    file_path   TEXT NOT NULL,
    line        INTEGER NOT NULL,
    confidence  REAL NOT NULL,
    resolution  TEXT NOT NULL,
    valid_from  TEXT NOT NULL,             -- = its file version's
    valid_to    TEXT
);
CREATE INDEX idx_routes_repo ON routes(repo_id);
CREATE INDEX idx_routes_file ON routes(file_id);

-- Derived.
CREATE TABLE symbol_edges (
    id          TEXT PRIMARY KEY NOT NULL,
    repo_id     TEXT NOT NULL REFERENCES repositories(id),
    from_id     TEXT NOT NULL REFERENCES symbols(id),
    to_id       TEXT REFERENCES symbols(id),   -- NULL when unresolved
    to_name     TEXT,
    edge_type   TEXT NOT NULL CHECK(edge_type IN
                  ('calls','imports','inherits','implements','uses_type','contains')),
    confidence  REAL NOT NULL,
    resolution  TEXT NOT NULL,
    valid_from  TEXT NOT NULL,
    valid_to    TEXT
);
CREATE INDEX idx_symbol_edges_from ON symbol_edges(from_id);
CREATE INDEX idx_symbol_edges_to ON symbol_edges(to_id);
CREATE INDEX idx_symbol_edges_repo ON symbol_edges(repo_id);

-- Derived.
CREATE TABLE file_imports (
    id            TEXT PRIMARY KEY NOT NULL,
    repo_id       TEXT NOT NULL REFERENCES repositories(id),
    from_file_id  TEXT NOT NULL REFERENCES files(id),
    imported_name TEXT NOT NULL,
    module_spec   TEXT,
    to_file_id    TEXT REFERENCES files(id),
    to_symbol_id  TEXT REFERENCES symbols(id),
    valid_from    TEXT NOT NULL,
    valid_to      TEXT
);
CREATE INDEX idx_file_imports_repo ON file_imports(repo_id);
CREATE INDEX idx_file_imports_from ON file_imports(from_file_id);

-- Derived. A community's identity is its member set.
CREATE TABLE communities (
    id          TEXT PRIMARY KEY NOT NULL,
    repo_id     TEXT NOT NULL REFERENCES repositories(id),
    label       TEXT,
    size        INTEGER NOT NULL,
    valid_from  TEXT NOT NULL,
    valid_to    TEXT
);
CREATE INDEX idx_communities_repo ON communities(repo_id);
CREATE TABLE community_members (
    community_id  TEXT NOT NULL REFERENCES communities(id),
    symbol_id     TEXT NOT NULL REFERENCES symbols(id),
    PRIMARY KEY (community_id, symbol_id)
);
