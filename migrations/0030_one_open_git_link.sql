-- At most one open link between a decision and a commit or pull request. The
-- earlier index also covered closed rows, so a link could never be superseded
-- by one with a stronger basis (docs/REFACTOR.md D22).
DROP INDEX IF EXISTS idx_dgl_unique;
CREATE UNIQUE INDEX idx_dgl_unique
    ON decision_git_links(decision_id, ref_type, ref_id, link_source)
    WHERE valid_to IS NULL;
