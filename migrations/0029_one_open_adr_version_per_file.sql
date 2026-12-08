-- At most one open ADR document version per file, enforced by the database so
-- that no writer, in this process or another, can leave two (docs/REFACTOR.md
-- D21). Duplicates already stored are closed first, keeping the latest.

CREATE TEMP TABLE duplicate_docs AS
    SELECT id FROM (
        SELECT id, ROW_NUMBER() OVER (
            PARTITION BY repo_id, source_uri ORDER BY ingested_at DESC, id DESC
        ) AS n
        FROM adr_documents WHERE valid_to IS NULL
    ) WHERE n > 1;

CREATE TEMP TABLE duplicate_decisions AS
    SELECT id FROM decisions
    WHERE valid_to IS NULL AND adr_id IN (SELECT id FROM duplicate_docs);

CREATE TEMP TABLE duplicate_constraints AS
    SELECT id FROM constraints
    WHERE valid_to IS NULL AND decision_id IN (SELECT id FROM duplicate_decisions);

UPDATE claims SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL
      AND (subject_id IN (SELECT id FROM duplicate_decisions)
        OR subject_id IN (SELECT id FROM duplicate_constraints));
UPDATE temporal_edges SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL
      AND (source_id IN (SELECT id FROM duplicate_decisions)
        OR target_id IN (SELECT id FROM duplicate_decisions)
        OR source_id IN (SELECT id FROM duplicate_constraints)
        OR target_id IN (SELECT id FROM duplicate_constraints));
UPDATE decision_code_links SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL AND decision_id IN (SELECT id FROM duplicate_decisions);
UPDATE decision_git_links SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL AND decision_id IN (SELECT id FROM duplicate_decisions);
UPDATE constraints SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE id IN (SELECT id FROM duplicate_constraints);
UPDATE decisions SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE id IN (SELECT id FROM duplicate_decisions);
UPDATE adr_documents SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE id IN (SELECT id FROM duplicate_docs);

DROP TABLE duplicate_constraints;
DROP TABLE duplicate_decisions;
DROP TABLE duplicate_docs;

CREATE UNIQUE INDEX idx_adr_documents_open_file
    ON adr_documents(repo_id, source_uri) WHERE valid_to IS NULL;
