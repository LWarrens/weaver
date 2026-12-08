-- Lead synthesis used to record unreviewed model output as decisions, which
-- ADR-0008 forbids: they were retrieved and enforced like authored ones. Close
-- them, with what hangs off them. The episodes keep the text (docs/REFACTOR.md
-- D24).
CREATE TEMP TABLE synthetic_decisions AS
    SELECT d.id FROM decisions d JOIN episodes e ON e.id = d.episode_id
    WHERE d.valid_to IS NULL AND e.source = 'synthetic:llm';
CREATE TEMP TABLE synthetic_rows AS
    SELECT id FROM synthetic_decisions
    UNION ALL SELECT id FROM constraints
        WHERE decision_id IN (SELECT id FROM synthetic_decisions);

UPDATE claims SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL AND subject_id IN (SELECT id FROM synthetic_rows);
UPDATE temporal_edges SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL AND (
        source_id IN (SELECT id FROM synthetic_rows)
        OR target_id IN (SELECT id FROM synthetic_rows)
        -- facts a second model pass extracted from the same lead text
        OR (source_type = 'fact_subject' AND EXISTS (
            SELECT 1 FROM episodes e
            WHERE e.source = 'synthetic:llm' AND instr(temporal_edges.evidence_refs, e.id) > 0)));
UPDATE decision_code_links SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL AND decision_id IN (SELECT id FROM synthetic_decisions);
UPDATE decision_git_links SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL AND decision_id IN (SELECT id FROM synthetic_decisions);
UPDATE constraints SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE valid_to IS NULL AND decision_id IN (SELECT id FROM synthetic_decisions);
UPDATE decisions SET valid_to = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
    WHERE id IN (SELECT id FROM synthetic_decisions);

DROP TABLE synthetic_rows;
DROP TABLE synthetic_decisions;
