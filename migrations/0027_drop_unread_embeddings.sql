-- Embeddings that nothing reads (docs/REFACTOR.md D11). Semantic retrieval
-- ranks decisions (query, explain_answer, propose_links) and commits
-- (propose_links); constraint, episode, pull-request and entity-node vectors
-- were written at ingest time (one provider call each) and never compared.
ALTER TABLE constraints   DROP COLUMN embedding;
ALTER TABLE episodes      DROP COLUMN embedding;
ALTER TABLE pull_requests DROP COLUMN embedding;
ALTER TABLE entity_nodes  DROP COLUMN embedding;
