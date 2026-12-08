-- Supersession is stated by ADR documents (supersedes / superseded_by) and is
-- derived on read (domain::entities::supersession_pairs). The edge table was a
-- second, version-UUID-keyed copy that went stale on every ADR re-sync.
DROP TABLE IF EXISTS supersession_edges;
