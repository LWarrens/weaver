-- One stored representation per relation (docs/REFACTOR.md D4, D5).
--
-- defines (ADR -> decision) and imposes (decision -> constraint) are the
-- decisions.adr_id / constraints.decision_id foreign keys; evidences (commit|PR
-- -> decision) is decision_git_links; includes (PR -> commit) is
-- pull_requests.merge_sha. The edge copies are no longer written or read.
DELETE FROM temporal_edges WHERE edge_type IN ('defines', 'imposes', 'evidences', 'includes');

-- Before 0023, supersession closed the superseded ADR's document and every
-- later sync re-inserted it, leaving its old decisions open. Close them, with
-- what hangs off them. Nothing is deleted: stored history, retractions, and
-- what episodes and pull requests contributed to ADR decisions all survive.
CREATE TEMP TABLE leaked_decisions AS
    SELECT d.id, a.valid_to AS closed_at
    FROM decisions d JOIN adr_documents a ON a.id = d.adr_id
    WHERE d.valid_to IS NULL AND a.valid_to IS NOT NULL;
CREATE TEMP TABLE leaked_constraints AS
    SELECT c.id, l.closed_at
    FROM constraints c JOIN leaked_decisions l ON l.id = c.decision_id
    WHERE c.valid_to IS NULL;
CREATE TEMP TABLE leaked AS
    SELECT id, closed_at FROM leaked_decisions
    UNION ALL SELECT id, closed_at FROM leaked_constraints;

UPDATE claims SET valid_to = (SELECT closed_at FROM leaked WHERE leaked.id = claims.subject_id)
    WHERE valid_to IS NULL AND subject_id IN (SELECT id FROM leaked);
UPDATE temporal_edges SET valid_to = (
        SELECT MIN(closed_at) FROM leaked
        WHERE leaked.id IN (temporal_edges.source_id, temporal_edges.target_id))
    WHERE valid_to IS NULL
      AND (source_id IN (SELECT id FROM leaked) OR target_id IN (SELECT id FROM leaked));
UPDATE decision_code_links SET valid_to =
        (SELECT closed_at FROM leaked WHERE leaked.id = decision_code_links.decision_id)
    WHERE valid_to IS NULL AND decision_id IN (SELECT id FROM leaked);
UPDATE decision_git_links SET valid_to =
        (SELECT closed_at FROM leaked WHERE leaked.id = decision_git_links.decision_id)
    WHERE valid_to IS NULL AND decision_id IN (SELECT id FROM leaked);
UPDATE constraints SET valid_to =
        (SELECT closed_at FROM leaked WHERE leaked.id = constraints.id)
    WHERE id IN (SELECT id FROM leaked_constraints);
UPDATE decisions SET valid_to =
        (SELECT closed_at FROM leaked WHERE leaked.id = decisions.id)
    WHERE id IN (SELECT id FROM leaked_decisions);

DROP TABLE leaked;
DROP TABLE leaked_constraints;
DROP TABLE leaked_decisions;

-- An episode used to be merged by writing its constraints, file links and
-- entity mentions into the decision it resembled, whoever owned that. Move each
-- to a decision its own episode owns (D22, D38), only where the row says which
-- episode that was: a constraint's source_uri, a mention's evidence, and for a
-- file link the ingest instant it shares with exactly the episode that wrote it.
CREATE TEMP TABLE contributions AS
    SELECT c.decision_id AS holder, substr(c.source_uri, 9) AS episode_id
    FROM constraints c WHERE c.valid_to IS NULL AND c.source_uri LIKE 'episode:%'
    UNION
    SELECT e.target_id, e.source_id
    FROM temporal_edges e
    WHERE e.edge_type = 'supports' AND e.valid_to IS NULL
      AND (EXISTS (SELECT 1 FROM decision_code_links l JOIN episodes w ON w.id = e.source_id
                   WHERE l.decision_id = e.target_id AND l.valid_to IS NULL
                     AND l.link_source = 'inferred' AND l.ingested_at = w.ingested_at)
        OR EXISTS (SELECT 1 FROM temporal_edges m
                   WHERE m.source_id = e.target_id AND m.edge_type = 'mentions'
                     AND m.valid_to IS NULL AND instr(m.evidence_refs, e.source_id) > 0));

CREATE TEMP TABLE adopted AS
    SELECT c.holder, c.episode_id, lower(hex(randomblob(16))) AS raw
    FROM contributions c
    JOIN decisions d ON d.id = c.holder
    JOIN episodes ep ON ep.id = c.episode_id
    WHERE d.valid_to IS NULL AND d.episode_id IS NOT ep.id;
-- Hyphenated, the form every stored id takes.
UPDATE adopted SET raw = substr(raw, 1, 8) || '-' || substr(raw, 9, 4) || '-' ||
    substr(raw, 13, 4) || '-' || substr(raw, 17, 4) || '-' || substr(raw, 21);

INSERT INTO decisions
    (id, title, adr_id, episode_id, text, source_uri, valid_from, ingested_at,
     source_time, confidence, evidence_refs)
    SELECT a.raw, d.title, NULL, a.episode_id, d.text, 'episode:' || a.episode_id,
           d.valid_from, d.ingested_at, ep.occurred_at, d.confidence, '[]'
    FROM adopted a
    JOIN decisions d ON d.id = a.holder
    JOIN episodes ep ON ep.id = a.episode_id;

UPDATE constraints SET decision_id = (
        SELECT a.raw FROM adopted a
        WHERE a.holder = constraints.decision_id
          AND 'episode:' || a.episode_id = constraints.source_uri)
    WHERE valid_to IS NULL AND EXISTS (
        SELECT 1 FROM adopted a
        WHERE a.holder = constraints.decision_id
          AND 'episode:' || a.episode_id = constraints.source_uri);
UPDATE decision_code_links SET decision_id = (
        SELECT a.raw FROM adopted a JOIN episodes w ON w.id = a.episode_id
        WHERE a.holder = decision_code_links.decision_id
          AND w.ingested_at = decision_code_links.ingested_at)
    WHERE valid_to IS NULL AND link_source = 'inferred' AND EXISTS (
        SELECT 1 FROM adopted a JOIN episodes w ON w.id = a.episode_id
        WHERE a.holder = decision_code_links.decision_id
          AND w.ingested_at = decision_code_links.ingested_at);
-- A file link whose writer cannot be established stays where it is and says so,
-- rather than being given to a likely episode. ADR sync never wrote 'inferred',
-- so on a document's decision every remaining one is such a link; on an
-- episode's decision, one not written when that episode was.
UPDATE decision_code_links SET link_source = 'unattributed'
    WHERE valid_to IS NULL AND link_source = 'inferred' AND EXISTS (
        SELECT 1 FROM decisions d LEFT JOIN episodes owner ON owner.id = d.episode_id
        WHERE d.id = decision_code_links.decision_id
          AND (d.adr_id IS NOT NULL OR owner.ingested_at IS NOT decision_code_links.ingested_at));
UPDATE temporal_edges SET source_id = (
        SELECT a.raw FROM adopted a
        WHERE a.holder = temporal_edges.source_id
          AND instr(temporal_edges.evidence_refs, a.episode_id) > 0)
    WHERE edge_type = 'mentions' AND valid_to IS NULL AND EXISTS (
        SELECT 1 FROM adopted a
        WHERE a.holder = temporal_edges.source_id
          AND instr(temporal_edges.evidence_refs, a.episode_id) > 0);

DROP TABLE adopted;
DROP TABLE contributions;

-- The single traversal surface (ADR-0007): every typed relation, each read
-- from the one place it is stored. impact_of and query's graph expansion read
-- this view, never the underlying tables.
CREATE VIEW graph_edges AS
    SELECT id, edge_type, source_id, source_type, target_id, target_type,
           valid_from, valid_to, ingested_at, confidence, evidence_refs
    FROM temporal_edges
    UNION ALL
    SELECT id, 'defines', adr_id, 'adr_document', id, 'decision',
           valid_from, valid_to, ingested_at, 1.0, '[]'
    FROM decisions WHERE adr_id IS NOT NULL
    UNION ALL
    SELECT id, 'imposes', decision_id, 'decision', id, 'constraint',
           valid_from, valid_to, ingested_at, confidence, '[]'
    FROM constraints
    UNION ALL
    SELECT id, 'evidences', ref_id, ref_type, decision_id, 'decision',
           valid_from, valid_to, ingested_at, confidence, '[]'
    FROM decision_git_links
    UNION ALL
    SELECT p.id || ':' || c.id, 'includes', p.id, 'pr', c.id, 'commit',
           p.ingested_at, NULL, p.ingested_at, 1.0, '[]'
    FROM pull_requests p JOIN commits c ON c.repo_id = p.repo_id AND c.sha = p.merge_sha;
