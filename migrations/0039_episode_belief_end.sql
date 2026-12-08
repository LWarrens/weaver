-- An episode is an observation that was recorded at a time; retracting it ends it in belief
-- time like every other versioned row. Before this, retracting an episode closed what it
-- produced (decisions, constraints) and left the episode itself unmarked, so a search of its
-- content could not tell a retracted observation from a current one.
ALTER TABLE episodes ADD COLUMN valid_to TEXT;
