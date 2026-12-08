-- Decision-to-code links are file level: nothing ever wrote the symbol column,
-- and reading it made every symbol look unlinked.
ALTER TABLE decision_code_links DROP COLUMN symbol;
