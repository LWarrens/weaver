-- Naming an ADR in a commit or pull request relates the two (decision_git_links);
-- it was also stored as evidence on the decision's claim, where a vanished commit
-- read as the decision's own evidence drifting (docs/REFACTOR.md D40). The links
-- remain.
DELETE FROM evidence_verifications WHERE anchor_id IN
    (SELECT id FROM evidence_anchors WHERE source_kind IN ('commit', 'pr'));
DELETE FROM evidence_anchors WHERE source_kind IN ('commit', 'pr');

-- The traversal edge is named for what it records.
DROP VIEW graph_edges;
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
    SELECT id, 'refers_to', ref_id, ref_type, decision_id, 'decision',
           valid_from, valid_to, ingested_at, confidence, '[]'
    FROM decision_git_links
    UNION ALL
    SELECT p.id || ':' || c.id, 'includes', p.id, 'pr', c.id, 'commit',
           p.ingested_at, NULL, p.ingested_at, 1.0, '[]'
    FROM pull_requests p JOIN commits c ON c.repo_id = p.repo_id AND c.sha = p.merge_sha;
