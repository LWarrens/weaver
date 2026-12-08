-- Commit history is not the working tree (docs/REFACTOR.md D7).
--
-- The commit lane used to replay each commit's symbol diff into `symbols`,
-- the working-tree table: it backdated valid_from to commit time, reopened
-- deleted files, and depended on replay order. A commit's symbol changes are
-- immutable observations of that commit, stored with it; their time is the
-- commit's source_time.
CREATE TABLE commit_symbol_changes (
    commit_id  TEXT NOT NULL REFERENCES commits(id),
    file_path  TEXT NOT NULL,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL,
    change     TEXT NOT NULL CHECK (change IN ('added', 'removed')),
    PRIMARY KEY (commit_id, file_path, name, kind, change)
);
CREATE INDEX idx_commit_symbol_changes_name ON commit_symbol_changes(name);

-- Reset the commit lane (derived from git) so the next sync_commits_from_git
-- records symbol changes for every commit and re-derives commit links. The
-- symbol rows the old replay wrote are reset with the symbol lane (0026).
DELETE FROM evidence_verifications WHERE anchor_id IN
    (SELECT id FROM evidence_anchors WHERE source_kind = 'commit');
DELETE FROM evidence_anchors WHERE source_kind = 'commit';
DELETE FROM decision_git_links WHERE ref_type = 'commit';
DELETE FROM commit_files;
DELETE FROM commits;
DELETE FROM index_lanes WHERE lane = 'commit';
